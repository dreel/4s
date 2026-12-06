//! The daemon core: authoritative state, request handling, and event fan-out.
//!
//! All mutations go through `Core` (behind one mutex). Each mutation updates
//! state, forwards `Command`s to the real-time engine, and emits an event so
//! every client (UI, CLI, controllers) stays in sync regardless of origin.
//!
//! State is a graph: instruments (each in an engine slot), mixer channels,
//! and routes from instrument outputs to channels. The parameter registry is
//! rebuilt from the graph whenever it changes. Seats and MIDI input routing
//! live in `seats.rs`.

mod blobs;
mod clips;
mod devices;
mod grid;
mod lanes;
mod perf;
pub use blobs::{DEFAULT_BLOB_CACHE_MB, mb};
pub use perf::Up;
pub(crate) mod preview;
pub(crate) mod record;
pub(crate) mod replica;
mod samples;
mod seats;
mod sources;
mod song;
mod timing;

use crate::controller::{BlockInput, BlockMap, Controller, decode_block};
use crate::hardware::{self, Hardware};
use crate::journal::{self, Doc, History, Journal};
use crate::midi::{Midi, MidiMessage, list_ports};
use clips::{ClipSets, TrackState};
use devices::{DeviceSets, DeviceState};
use samples::SampleState;
use record::{LiveTake, RecordSettings};
use seats::{ClientState, Held, InputEffect, Pickup, SeatState, check_seat_config};
use fours_engine::instrument::{self, MAX_OUTPUTS};
use fours_engine::offline::{RenderClip, RenderEffect, RenderInstrument, RenderSpec};
use fours_engine::params::{self, CHANNEL_PARAMS, NUM_GLOBALS};
use fours_engine::{Command, Feedback, ParamTarget, RETURN_CAPACITY};
use fours_protocol::*;
use rtrb::Producer;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;

pub type Shared = Arc<Mutex<Core>>;

#[derive(Debug)]
pub struct RpcError {
    pub code: i32,
    pub message: String,
}

impl RpcError {
    pub fn invalid(msg: impl Into<String>) -> Self {
        Self { code: -32602, message: msg.into() }
    }
    pub fn failed(msg: impl Into<String>) -> Self {
        Self { code: -32000, message: msg.into() }
    }
    /// A bridge forwarded a request and lost the answer (a timeout, the
    /// link gone): it may or may not have been applied.
    pub fn unanswered(msg: impl Into<String>) -> Self {
        Self { code: UNANSWERED, message: msg.into() }
    }
}

/// The code of `RpcError::unanswered`.
pub const UNANSWERED: i32 = -32002;

type RpcResult = Result<Value, RpcError>;

fn ok<T: serde::Serialize>(v: T) -> RpcResult {
    Ok(serde_json::to_value(v).expect("result serializes"))
}

/// Commands an instrument add may need (add, params, routes, pattern), with
/// headroom; checked before any structural change so pushes cannot fail
/// halfway.
const ADD_COMMANDS: usize = 96;

struct InstrumentState {
    id: String,
    kind: InstrumentType,
    name: String,
    slot: u8,
    outputs: Vec<OutputInfo>,
}

struct ParamEntry {
    info: ParamInfo,
    target: ParamTarget,
    value: f64,
}

/// Default memory budget of the decoded-sample cache, in MB (RFC 0011).
pub const DEFAULT_SAMPLE_CACHE_MB: usize = 512;

pub struct Core {
    params: Vec<ParamEntry>,
    index: HashMap<String, usize>,
    /// Parameter registry index by engine target (for the engine's reports).
    by_target: HashMap<ParamTarget, usize>,
    /// Who the request being handled is from (a take records only its
    /// recorder's knob moves); `None` outside a request (e.g. pitch bend).
    acting: Option<String>,
    /// Where modulation and automation have parameters (RFC 0010), as last
    /// reported, and the report being gathered.
    moving: BTreeMap<String, f64>,
    moving_next: BTreeMap<String, f64>,
    instruments: Vec<InstrumentState>,
    channels: Vec<ChannelInfo>,
    routes: BTreeMap<String, u32>,
    /// Each instrument's track: clip pool, selection, arrangement, and
    /// launched clip (RFC 0008, RFC 0009).
    tracks: HashMap<String, TrackState>,
    /// Entries of the engine's clip table in use.
    clip_used: [bool; MAX_CLIPS],
    /// Audio effects (RFC 0010), in creation order.
    devices: Vec<DeviceState>,
    /// Insert chains: channel number (0 = the master) -> effect ids in
    /// order. Empty chains are absent.
    chains: BTreeMap<u32, Vec<String>>,
    /// Effect slots of the engine in use.
    effect_used: [bool; MAX_EFFECTS],
    /// Samplers' samples by instrument id and pad (1..16).
    samples: HashMap<String, BTreeMap<u32, SampleState>>,
    /// Decoded audio files, by content, within a memory budget (RFC 0011).
    sources: sources::SourceCache,
    /// Uploads (`sample.upload`) in progress or done, by id.
    uploads: HashMap<String, samples::Upload>,
    /// Sample files by content: a bridge's blob cache, and hashes of files
    /// (RFC 0014 phase 5).
    blobs: blobs::Blobs,
    /// The engine holds an audition (`sample.play`), to be handed back.
    previewing: bool,
    /// Counts uploads as they start (the oldest goes first).
    upload_clock: u64,
    /// Modulator slots of the engine in use.
    mod_used: [bool; MAX_MODULATORS],
    /// Modulation routes, in the order they were made (the engine's route
    /// table by index).
    mod_routes: Vec<ModRoute>,
    /// The route table as last sent to the engine (bases aside), so only
    /// changed entries are sent.
    routes_sent: [Option<fours_engine::ModRoute>; MAX_MOD_ROUTES],
    /// Where play starts from (`transport.locate`).
    locate: u32,
    /// The song tick of the last step, while playing.
    song_pos: Option<u32>,
    slot_used: [bool; MAX_INSTRUMENTS],
    /// Removed instruments not yet handed back by the audio thread.
    in_flight: usize,
    sample_rate: u32,
    playing: bool,
    /// Engine tick (from play, after any count-in) of the last playhead
    /// step.
    play_tick: u64,
    /// `Play`s sent that the engine has not confirmed yet: until it has
    /// confirmed the last one, steps and live notes count from an earlier
    /// start.
    starting: u32,
    /// Recording settings and the take in progress (RFC 0008).
    record: RecordSettings,
    take: Option<LiveTake>,
    /// A journaled request is being handled: changes made now are part of
    /// its entry (see `journaled`).
    in_request: bool,
    /// Preview mode (RFC 0015): the edits held back, and whether one is
    /// being made now (its moves are not sent as performance).
    preview: Option<preview::Preview>,
    previewing_edit: bool,
    /// Open undo groups (`history.group_begin`) by connection (`conn:<id>`).
    groups: HashMap<String, UndoGroup>,
    controller: Controller,
    /// The controller state last sent to clients.
    controller_sent: Option<ControllerState>,
    block_map: BlockMap,
    midi: Midi,
    midi_tx: Sender<MidiMessage>,
    /// This machine's port -> logical device names.
    hardware: Hardware,
    seats: BTreeMap<String, SeatState>,
    /// Connected clients by holder key (`conn:<id>`).
    clients: HashMap<String, ClientState>,
    /// Seat the host's own MIDI devices use (see `refresh_host_seat`).
    host_seat: String,
    /// The OS user running the daemon: the user of clients that do not
    /// name one, and of MIDI input; its seat is the host seat by default.
    host_user: String,
    seat_clock: u64,
    /// Held notes and who holds them: a client connection (`conn:<id>`), a
    /// device (`midi:<device>`), or a device fed through `midi.input`
    /// (`input:conn:<id>:<device>`). Only the holder's note-off releases a
    /// note; a holder that goes away releases its notes.
    held: Vec<Held>,
    /// Knob pickup state by `seat/device/control`.
    pickups: HashMap<String, Pickup>,
    project: ProjectInfo,
    pub audio: AudioStatus,
    seq: u64,
    events: broadcast::Sender<Arc<EventEnvelope>>,
    commands: Producer<Command>,
    data_dir: PathBuf,
    meters_silent: bool,
    journal: Journal,
    history: History,
    /// Where the current history segment starts (daemon start, or the last
    /// project new/load/import): the journal seq and the project then.
    segment_seq: u64,
    segment_base: ProjectFile,
    /// This daemon's place in a jam (RFC 0014, `replica.rs`).
    replica: replica::Replica,
    /// The session clock and the jam's time (`timing.rs`).
    timing: timing::Timing,
    perf: perf::Perf,
    /// The MIDI message being handled: when its driver got it.
    midi_at: Option<f64>,
}

/// An open `history.group_begin` on one connection.
struct UndoGroup {
    /// Unique per begin (`conn:<id>@<seq>`), so a later group never joins
    /// an earlier group's step.
    id: String,
    /// The user it was begun as; only that user's edits join it.
    user: String,
    label: String,
}

impl Core {
    /// The decoded-sample cache's memory budget (`--sample-cache-mb`).
    pub fn set_sample_cache_mb(&mut self, mb: usize) {
        self.sources = sources::SourceCache::new(mb << 20, self.sample_rate);
    }

    pub fn new(
        commands: Producer<Command>,
        midi_tx: Sender<MidiMessage>,
        data_dir: PathBuf,
        audio: AudioStatus,
        journal_dir: Option<PathBuf>,
        host_user: String,
        timed: Producer<fours_engine::Timed>,
        clock: Arc<crate::clock::SessionClock>,
    ) -> Self {
        let block_map = BlockMap::load_or_create(&data_dir.join("livid-block.json"));
        // Uploads left unfinished by a daemon that stopped.
        std::fs::remove_dir_all(data_dir.join("uploads")).ok();
        let hardware = Hardware::load(&data_dir.join(hardware::FILE));
        let (events, _) = broadcast::channel(4096);
        let mut core = Self {
            params: Vec::new(),
            index: HashMap::new(),
            by_target: HashMap::new(),
            acting: None,
            moving: BTreeMap::new(),
            moving_next: BTreeMap::new(),
            instruments: Vec::new(),
            channels: Vec::new(),
            routes: BTreeMap::new(),
            tracks: HashMap::new(),
            clip_used: [false; MAX_CLIPS],
            devices: Vec::new(),
            chains: BTreeMap::new(),
            effect_used: [false; MAX_EFFECTS],
            samples: HashMap::new(),
            sources: sources::SourceCache::new(DEFAULT_SAMPLE_CACHE_MB << 20, audio.sample_rate),
            uploads: HashMap::new(),
            blobs: blobs::Blobs::new(&data_dir),
            previewing: false,
            upload_clock: 0,
            mod_used: [false; MAX_MODULATORS],
            mod_routes: Vec::new(),
            routes_sent: [None; MAX_MOD_ROUTES],
            locate: 0,
            song_pos: None,
            slot_used: [false; MAX_INSTRUMENTS],
            in_flight: 0,
            sample_rate: audio.sample_rate,
            playing: false,
            play_tick: 0,
            starting: 0,
            record: RecordSettings::default(),
            take: None,
            in_request: false,
            preview: None,
            previewing_edit: false,
            groups: HashMap::new(),
            controller: Controller::default(),
            controller_sent: None,
            block_map,
            midi: Midi::default(),
            midi_tx,
            hardware,
            seats: BTreeMap::new(),
            clients: HashMap::new(),
            host_seat: String::new(),
            host_user,
            seat_clock: 0,
            held: Vec::new(),
            pickups: HashMap::new(),
            project: ProjectInfo { path: None, dirty: false },
            audio,
            seq: 0,
            events,
            commands,
            data_dir,
            meters_silent: false,
            journal: Journal::new(journal_dir),
            history: History::default(),
            segment_seq: 0,
            segment_base: default_project(),
            replica: replica::Replica::new(),
            timing: timing::Timing::new(clock, timed),
            perf: perf::Perf::default(),
            midi_at: None,
        };
        core.rebuild_params();
        core.apply_project_file(&default_project(), "engine").expect("default project applies");
        core.start_segment();
        core
    }

    /// Start a history segment at the current state (see `journal.export`).
    fn start_segment(&mut self) {
        let base = self.with_shared(|c| c.to_project_file());
        self.start_segment_at(base);
    }

    /// Start a history segment at `base`, the shared state (a snapshot
    /// just loaded, before a preview's held values show again).
    fn start_segment_at(&mut self, base: ProjectFile) {
        self.segment_seq = self.journal.seq();
        self.segment_base = base;
        self.journal.push_segment(&self.segment_base, unix_time());
    }

    fn journal_export(&self) -> Result<Recording, RpcError> {
        let entries = self.journal.since(self.segment_seq).ok_or_else(|| {
            RpcError::failed(
                "the start of this session is no longer in memory (over 100000 entries); \
                 replay the journal file under <data-dir>/journal instead",
            )
        })?;
        Ok(Recording {
            format_version: RECORDING_FORMAT_VERSION,
            base: self.segment_base.clone(),
            entries,
            digest: journal::digest(&self.doc()),
        })
    }

    // ---- infrastructure ----------------------------------------------------

    /// Subscribe to events. Returns the receiver and the current seq; nothing
    /// is missed because both are taken under the core lock.
    pub fn subscribe(&self) -> (broadcast::Receiver<Arc<EventEnvelope>>, u64) {
        (self.events.subscribe(), self.seq)
    }

    fn emit(&mut self, origin: &str, event: Event) {
        self.seq += 1;
        let _ = self.events.send(Arc::new(EventEnvelope { seq: self.seq, origin: origin.to_string(), event }));
    }

    fn send(&mut self, cmd: Command) {
        if let Err(rtrb::PushError::Full(cmd)) = self.commands.push(cmd) {
            tracing::warn!("engine command queue full; dropped {cmd:?}");
        }
    }

    /// Fail before a structural change if the command queue could fill up
    /// partway through it.
    fn ensure_room(&self, commands: usize) -> Result<(), RpcError> {
        if self.commands.slots() < commands {
            return Err(RpcError::failed("the audio engine is busy (command queue full); try again"));
        }
        Ok(())
    }

    fn mark_dirty(&mut self, origin: &str) {
        if !self.project.dirty {
            self.project.dirty = true;
            let info = self.project.clone();
            self.emit(origin, Event::Project { info });
        }
    }

    fn global(&self, index: usize) -> f64 {
        self.params[index].value
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// An instrument handed back by the audio thread has been dropped.
    pub fn instrument_returned(&mut self) {
        self.in_flight = self.in_flight.saturating_sub(1);
    }

    // ---- graph -------------------------------------------------------------

    fn graph(&self) -> Graph {
        Graph {
            instruments: self.instruments.iter().map(|i| self.instrument_info(i)).collect(),
            channels: self.channels.clone(),
            routes: self.routes.clone(),
            devices: self.device_infos(),
            mod_routes: self.mod_routes.clone(),
        }
    }

    fn instrument_info(&self, i: &InstrumentState) -> InstrumentInfo {
        InstrumentInfo { id: i.id.clone(), kind: i.kind, name: i.name.clone(), outputs: i.outputs.clone(), layout: i.kind.layout() }
    }

    fn graph_changed(&mut self, origin: &str) {
        self.rebuild_params();
        // Routes whose source or target went with the change go too, and
        // so do lanes.
        self.prune_routes();
        self.refresh_lanes(origin);
        let graph = self.graph();
        self.emit(origin, Event::Graph { graph });
        self.mark_dirty(origin);
    }

    /// Rebuild the parameter registry from the graph, keeping values by path.
    /// New entries take their defaults.
    fn rebuild_params(&mut self) {
        let old: HashMap<String, f64> = self.params.drain(..).map(|p| (p.info.path, p.value)).collect();
        let mut entries: Vec<(ParamInfo, ParamTarget)> = Vec::new();
        for (i, info) in params::globals().into_iter().enumerate() {
            entries.push((info, ParamTarget::Global(i)));
        }
        for c in &self.channels {
            for (i, info) in params::channel(c.n, &c.name).into_iter().enumerate() {
                entries.push((info, ParamTarget::Channel { ch: (c.n - 1) as u8, index: i as u8 }));
            }
        }
        // A send from every track channel to every return (RFC 0010).
        for c in self.channels.iter().filter(|c| c.kind == ChannelKind::Track) {
            for r in self.channels.iter().filter(|c| c.kind == ChannelKind::Return) {
                let info = params::cont(format!("mixer.{}.send.{}", c.n, r.n), format!("{} Send {}", c.name, r.name), 0.0, 1.0, 0.0, None);
                entries.push((info, ParamTarget::Send { ch: (c.n - 1) as u8, ret: (r.n - 1) as u8 }));
            }
        }
        for inst in &self.instruments {
            for (i, info) in instrument::params(inst.kind, &inst.id).into_iter().enumerate() {
                entries.push((info, ParamTarget::Instrument { slot: inst.slot, index: i as u16 }));
            }
        }
        for d in &self.devices {
            for (i, info) in fours_engine::device_params(d.kind, &d.id).into_iter().enumerate() {
                entries.push((info, Self::device_target(d, i)));
            }
        }
        self.params = entries
            .into_iter()
            .map(|(info, target)| {
                let value = old.get(&info.path).copied().unwrap_or(info.default);
                ParamEntry { info, target, value }
            })
            .collect();
        self.index = self.params.iter().enumerate().map(|(i, p)| (p.info.path.clone(), i)).collect();
        self.by_target = self.params.iter().enumerate().map(|(i, p)| (p.target, i)).collect();
        // A report in flight may name slots the change gave to others, and
        // parameters that went are not moving.
        self.moving_next.clear();
        let (index, before) = (&self.index, self.moving.len());
        self.moving.retain(|path, _| index.contains_key(path));
        if self.moving.len() != before {
            self.emit("engine", Event::Moving { params: self.moving.clone() });
        }
    }

    fn find_instrument(&self, id: &str) -> Result<&InstrumentState, RpcError> {
        self.instruments.iter().find(|i| i.id == id).ok_or_else(|| {
            RpcError::invalid(format!("no instrument '{id}' (instruments: {})", self.instrument_ids()))
        })
    }

    fn instrument_ids(&self) -> String {
        if self.instruments.is_empty() {
            return "none".into();
        }
        self.instruments.iter().map(|i| format!("{} ({})", i.id, i.kind.id())).collect::<Vec<_>>().join(", ")
    }

    /// Resolve an instrument of `kind`: the given id, or the first of that
    /// type in creation order.
    fn resolve(&self, id: Option<&str>, kind: InstrumentType) -> Result<String, RpcError> {
        match id {
            Some(id) => {
                let inst = self.find_instrument(id)?;
                if inst.kind != kind {
                    return Err(RpcError::invalid(format!(
                        "instrument '{id}' is a {}, not a {}",
                        inst.kind.id(),
                        kind.id()
                    )));
                }
                Ok(inst.id.clone())
            }
            None => self.instruments.iter().find(|i| i.kind == kind).map(|i| i.id.clone()).ok_or_else(|| {
                RpcError::invalid(format!(
                    "no {} instrument; pass `instrument` (instruments: {})",
                    kind.id(),
                    self.instrument_ids()
                ))
            }),
        }
    }

    fn slot_of(&self, id: &str) -> Option<u8> {
        self.instruments.iter().find(|i| i.id == id).map(|i| i.slot)
    }

    /// Engine slot of an instrument id, or an error naming the instruments.
    fn slot(&self, id: &str) -> Result<u8, RpcError> {
        self.slot_of(id).ok_or_else(|| {
            RpcError::invalid(format!("no instrument '{id}' (instruments: {})", self.instrument_ids()))
        })
    }

    fn free_id(&self, kind: InstrumentType) -> String {
        let base = kind.default_id();
        let taken = |id: &str| self.id_taken(id);
        if !taken(base) {
            return base.to_string();
        }
        (2..).map(|n| format!("{base}{n}")).find(|id| !taken(id)).unwrap()
    }

    pub fn instrument_add(&mut self, p: InstrumentAddParams, origin: &str) -> Result<InstrumentInfo, RpcError> {
        let auto_id = p.id.is_none();
        let id = match p.id {
            Some(id) => id,
            None => self.free_id(p.kind),
        };
        validate_instrument_id(&id).map_err(RpcError::invalid)?;
        if self.id_taken(&id) {
            return Err(RpcError::invalid(format!("'{id}' is already an instrument or device id")));
        }
        let slot = self.slot_used.iter().position(|u| !u).ok_or_else(|| {
            RpcError::invalid(format!("at most {MAX_INSTRUMENTS} instruments"))
        })? as u8;
        if p.no_channel && p.channel.is_some() {
            return Err(RpcError::invalid("pass `channel` or `no_channel`, not both"));
        }
        let channel = if p.no_channel {
            None
        } else if let Some(n) = p.channel {
            if !self.channels.iter().any(|c| c.n == n) {
                return Err(RpcError::invalid(format!("no channel {n}")));
            }
            if self.is_return(n) {
                return Err(RpcError::invalid(format!("channel {n} is a return bus: sends feed it, not instruments")));
            }
            Some(n)
        } else if let Some(n) = self.first_empty_channel() {
            Some(n)
        } else {
            if self.channels.len() >= MAX_CHANNELS {
                return Err(RpcError::invalid(format!("at most {MAX_CHANNELS} channels")));
            }
            None
        };
        self.ensure_room(ADD_COMMANDS)?;
        if self.free_clips() == 0 {
            return Err(RpcError::failed(format!("at most {MAX_CLIPS} clips in a project; delete some first")));
        }

        let name = check_name(p.name)?.unwrap_or_else(|| match id.strip_prefix(p.kind.default_id()) {
            Some(n) if auto_id && !n.is_empty() => format!("{} {n}", p.kind.label()),
            _ => p.kind.label().to_string(),
        });
        self.add_instrument_unchecked(&id, p.kind, &name, slot);
        let route_to = match (p.no_channel, channel) {
            (true, _) => None,
            (false, Some(n)) => Some(n),
            (false, None) => Some(self.add_channel_unchecked(&name)),
        };
        if let Some(n) = route_to {
            self.set_route_unchecked(&id, 0, Some(n));
        }
        self.graph_changed(origin);
        self.push_instrument_params(&id);
        self.refresh_controller(origin, true);
        let inst = self.find_instrument(&id)?;
        Ok(self.instrument_info(inst))
    }

    fn add_instrument_unchecked(&mut self, id: &str, kind: InstrumentType, name: &str, slot: u8) {
        let instrument = instrument::make(kind, self.sample_rate as f32, id);
        self.send(Command::AddInstrument { slot, instrument });
        self.slot_used[slot as usize] = true;
        self.instruments.push(InstrumentState {
            id: id.to_string(),
            kind,
            name: name.to_string(),
            slot,
            outputs: instrument::outputs(kind, id, name),
        });
        self.add_track_unchecked(id, kind);
    }

    /// Send every parameter of an instrument to the engine.
    fn push_instrument_params(&mut self, id: &str) {
        let Some(slot) = self.slot_of(id) else { return };
        let cmds: Vec<Command> = self
            .params
            .iter()
            .filter(|p| matches!(p.target, ParamTarget::Instrument { slot: s, .. } if s == slot))
            .map(|p| Command::SetParam { target: p.target, value: p.value as f32 })
            .collect();
        for c in cmds {
            self.send(c);
        }
    }

    pub fn instrument_remove(&mut self, p: InstrumentRemoveParams, origin: &str) -> Result<Graph, RpcError> {
        let pos = self.instruments.iter().position(|i| i.id == p.id).ok_or_else(|| {
            RpcError::invalid(format!("no instrument '{}' (instruments: {})", p.id, self.instrument_ids()))
        })?;
        if self.in_flight >= RETURN_CAPACITY {
            return Err(RpcError::failed(format!(
                "{} removed instruments are still waiting to be returned by the audio engine",
                self.in_flight
            )));
        }
        // The removal, plus deactivating every channel it may leave empty
        // (and their inserts).
        let fed: Vec<u32> = if p.keep_channels {
            Vec::new()
        } else {
            self.instruments[pos].outputs.iter().filter_map(|o| self.routes.get(&o.source).copied()).collect()
        };
        self.check_teardown(&fed, 1 + self.instruments[pos].outputs.len())?;
        let fed = self.teardown_instrument(pos, origin);
        if !p.keep_channels {
            for n in fed {
                if !self.routes.values().any(|c| *c == n) && self.channels.iter().any(|c| c.n == n) {
                    self.remove_channel_unchecked(n, origin);
                }
            }
        }
        self.graph_changed(origin);
        self.refresh_controller(origin, true);
        Ok(self.graph())
    }

    /// Remove an instrument from the engine and the graph (its routes
    /// included). Notes held on it are forgotten, and seats focused on it
    /// fall back to the first instrument. Returns the channels its outputs
    /// fed. The caller checks queue room and `in_flight` first, and emits
    /// `graph`.
    fn teardown_instrument(&mut self, pos: usize, origin: &str) -> Vec<u32> {
        let inst = self.instruments.remove(pos);
        self.send(Command::RemoveInstrument { slot: inst.slot });
        self.slot_used[inst.slot as usize] = false;
        self.in_flight += 1;
        self.remove_track(&inst.id);
        // Its samples left with it (inside the instrument the engine hands
        // back).
        self.samples.remove(&inst.id);
        // However it goes (removal, undo, redo), a take into it ends.
        if self.take.as_ref().is_some_and(|t| t.instrument == inst.id) {
            self.drop_take(origin);
        }
        let fed: Vec<u32> = inst.outputs.iter().filter_map(|o| self.routes.remove(&o.source)).collect();
        self.held.retain(|h| h.slot != inst.slot);
        // A seat focused on it keeps the id: while it is gone the focus is
        // the first instrument, and an undo that brings it back (focus is
        // not undoable state) focuses it again.
        let refocused = self.seats.values().any(|s| s.config.focus.as_deref() == Some(inst.id.as_str()));
        if refocused {
            self.seats_changed(origin, true);
        }
        fed
    }

    /// The first channel, in display order, that nothing is routed to.
    fn first_empty_channel(&self) -> Option<u32> {
        self.channels.iter().filter(|c| c.kind == ChannelKind::Track).map(|c| c.n).find(|n| !self.routes.values().any(|r| r == n))
    }

    /// Lowest free channel number, activated in the engine at defaults.
    fn add_channel_unchecked(&mut self, name: &str) -> u32 {
        let n = (1..=MAX_CHANNELS as u32).find(|n| !self.channels.iter().any(|c| c.n == *n)).unwrap();
        self.activate_channel(ChannelInfo { n, name: name.to_string(), kind: ChannelKind::Track });
        n
    }

    /// Activate a channel in the engine (at its defaults, a return if it is
    /// one) and add it to the graph.
    fn activate_channel(&mut self, c: ChannelInfo) {
        let ch = (c.n - 1) as u8;
        self.send(Command::SetChannelActive { ch, active: true });
        if c.kind == ChannelKind::Return {
            self.send(Command::SetChannelReturn { ch, ret: true });
        }
        self.channels.push(c);
    }

    fn remove_channel_unchecked(&mut self, n: u32, origin: &str) {
        // Its inserts go with it, and sidechains it keyed go back to their
        // compressors' own inputs (a later channel taking its number does
        // not key them).
        self.teardown_chain(n);
        let keyed: Vec<String> = self
            .devices
            .iter()
            .filter(|d| d.kind == DeviceType::Compressor)
            .map(|d| format!("{}.sidechain", d.id))
            .filter(|p| self.index.get(p).is_some_and(|i| self.params[*i].value == n as f64))
            .collect();
        for p in keyed {
            let _ = self.set_param(&p, 0.0, origin);
        }
        let sources: Vec<String> = self.routes.iter().filter(|(_, c)| **c == n).map(|(s, _)| s.clone()).collect();
        for s in sources {
            if let Some((id, o)) = self.find_source(&s) {
                self.set_route_unchecked(&id, o, None);
            }
        }
        self.send(Command::SetChannelActive { ch: (n - 1) as u8, active: false });
        self.channels.retain(|c| c.n != n);
    }

    pub fn channel_add(&mut self, name: Option<String>, kind: Option<ChannelKind>, origin: &str) -> Result<ChannelInfo, RpcError> {
        if self.channels.len() >= MAX_CHANNELS {
            return Err(RpcError::invalid(format!("at most {MAX_CHANNELS} channels")));
        }
        self.ensure_room(3 + MAX_CHANNELS)?;
        let kind = kind.unwrap_or_default();
        let n = (1..=MAX_CHANNELS as u32).find(|n| !self.channels.iter().any(|c| c.n == *n)).unwrap();
        let default = if kind == ChannelKind::Return { format!("Return {n}") } else { format!("Ch {n}") };
        let name = check_name(name)?.unwrap_or(default);
        let info = ChannelInfo { n, name, kind };
        self.activate_channel(info.clone());
        self.graph_changed(origin);
        Ok(info)
    }

    pub(super) fn is_return(&self, n: u32) -> bool {
        self.channels.iter().any(|c| c.n == n && c.kind == ChannelKind::Return)
    }

    fn check_channel(&self, n: u32) -> Result<(), RpcError> {
        if !self.channels.iter().any(|c| c.n == n) {
            let have: Vec<String> = self.channels.iter().map(|c| c.n.to_string()).collect();
            return Err(RpcError::invalid(format!("no channel {n} (channels: {})", have.join(", "))));
        }
        Ok(())
    }

    pub fn channel_remove(&mut self, n: u32, origin: &str) -> Result<Graph, RpcError> {
        self.check_channel(n)?;
        self.check_teardown(&[n], MAX_OUTPUTS * MAX_INSTRUMENTS + 2)?;
        self.remove_channel_unchecked(n, origin);
        self.graph_changed(origin);
        Ok(self.graph())
    }

    pub fn channel_rename(&mut self, n: u32, name: String, origin: &str) -> Result<ChannelInfo, RpcError> {
        self.check_channel(n)?;
        let name = check_name(Some(name))?.unwrap_or_default();
        let c = self.channels.iter_mut().find(|c| c.n == n).unwrap();
        c.name = name;
        let info = c.clone();
        self.graph_changed(origin);
        Ok(info)
    }

    /// (instrument id, output index) for a source name.
    fn find_source(&self, source: &str) -> Option<(String, usize)> {
        self.instruments.iter().find_map(|i| {
            i.outputs.iter().position(|o| o.source == source).map(|o| (i.id.clone(), o))
        })
    }

    fn set_route_unchecked(&mut self, id: &str, output: usize, channel: Option<u32>) {
        let Some(inst) = self.instruments.iter().find(|i| i.id == id) else { return };
        let (slot, source) = (inst.slot, inst.outputs[output].source.clone());
        self.send(Command::SetRoute {
            slot,
            output: output as u8,
            channel: channel.map(|n| (n - 1) as u8),
        });
        match channel {
            Some(n) => self.routes.insert(source, n),
            None => self.routes.remove(&source),
        };
    }

    pub fn route_set(&mut self, p: RouteSetParams, origin: &str) -> Result<Graph, RpcError> {
        let (id, output) = self.find_source(&p.source).ok_or_else(|| {
            let all: Vec<String> =
                self.instruments.iter().flat_map(|i| i.outputs.iter().map(|o| o.source.clone())).collect();
            RpcError::invalid(format!("no output '{}' (sources: {})", p.source, all.join(", ")))
        })?;
        if let Some(n) = p.channel {
            self.check_channel(n)?;
            if self.is_return(n) {
                return Err(RpcError::invalid(format!("channel {n} is a return bus: sends feed it, not instruments")));
            }
        }
        // With `swap`, whatever else feeds the target channel takes this
        // source's old place. If it had none, they stay and share the channel,
        // so nothing goes silent.
        let old = self.routes.get(&p.source).copied();
        let displaced: Vec<(String, usize)> = match p.channel {
            Some(n) if p.swap && old.is_some() => self
                .routes
                .iter()
                .filter(|(s, c)| **c == n && **s != p.source)
                .filter_map(|(s, _)| self.find_source(s))
                .collect(),
            _ => Vec::new(),
        };
        self.ensure_room(2 * (1 + displaced.len()))?;
        for (did, doutput) in &displaced {
            self.set_route_unchecked(did, *doutput, old);
        }
        self.set_route_unchecked(&id, output, p.channel);
        self.graph_changed(origin);
        Ok(self.graph())
    }

    pub fn channel_move(&mut self, p: ChannelMoveParams, origin: &str) -> Result<Graph, RpcError> {
        self.check_channel(p.n)?;
        let len = self.channels.len() as u32;
        if p.position < 1 || p.position > len {
            return Err(RpcError::invalid(format!("position must be 1..={len}")));
        }
        let from = self.channels.iter().position(|c| c.n == p.n).unwrap();
        let c = self.channels.remove(from);
        self.channels.insert(p.position as usize - 1, c);
        self.graph_changed(origin);
        Ok(self.graph())
    }

    fn instrument_types(&self) -> InstrumentTypesResult {
        InstrumentTypesResult {
            types: InstrumentType::ALL
                .iter()
                .map(|k| InstrumentTypeInfo {
                    kind: *k,
                    label: k.label().to_string(),
                    default_id: k.default_id().to_string(),
                    outputs: instrument::outputs(*k, k.default_id(), k.label()),
                    params: instrument::params(*k, k.default_id()),
                    knob_pages: instrument::knob_pages(*k, k.default_id()),
                    layout: k.layout(),
                })
                .collect(),
        }
    }

    // ---- snapshot ----------------------------------------------------------

    /// Recompute controller LEDs, push changes to hardware, and emit an event
    /// if anything visible changed.
    fn refresh_controller(&mut self, origin: &str, force_event: bool) {
        let pages = Controller::num_pages(self.grid_length());
        if self.controller.page >= pages {
            self.controller.page = pages - 1;
        }
        let leds = self.grid_leds();
        let diff = self.controller.set_leds(leds);
        for (r, c, v) in &diff {
            let msg = self.block_map.led_message(*r, *c, *v);
            self.midi.send_block(&msg);
        }
        // Anything clients show (the clip the grid edits, its rows, its
        // length), not only the LEDs.
        let state = self.controller_state();
        if force_event || self.controller_sent.as_ref() != Some(&state) {
            self.controller_sent = Some(state.clone());
            self.emit(origin, Event::Controller { state });
        }
    }

    fn controller_state(&self) -> ControllerState {
        let c = &self.controller;
        let (pages, page) = self.seat_page(&self.host_seat);
        ControllerState {
            seat: self.host_seat.clone(),
            focus: self.seat_focus(&self.host_seat),
            knob_page: page.as_ref().map(|p| p.id.clone()),
            knob_pages: pages.iter().map(|p| p.id.clone()).collect(),
            knob_params: page.map(|p| p.params).unwrap_or_default(),
            grid: c.grid,
            clip: self.grid_target(&self.host_seat).filter(|_| c.grid == GridMode::Steps).map(|(_, n)| n),
            rows: self.grid_rows(&self.host_seat),
            page: c.page,
            length: self.grid_length(),
            base_note: c.base_note,
            follow: c.follow,
            leds: c.leds.iter().map(|r| r.to_vec()).collect(),
            device: c.device.clone(),
        }
    }

    /// The drum pattern a seat's grid edits: its focus, if a drum machine.
    fn drum_focus(&self, seat: &str) -> Option<String> {
        let f = self.seat_focus(seat)?;
        self.is_drums(&f).then_some(f)
    }

    /// Re-send every LED (after a device connects).
    fn push_all_leds(&mut self) {
        for r in 0..crate::controller::GRID {
            for c in 0..crate::controller::GRID {
                let msg = self.block_map.led_message(r, c, self.controller.leds[r][c]);
                self.midi.send_block(&msg);
            }
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            seq: self.seq,
            transport: self.transport_state(),
            record: self.record_state(),
            params: self.params.iter().map(|p| (p.info.path.clone(), p.value)).collect(),
            graph: self.graph(),
            patterns: self
                .instruments
                .iter()
                .map(|i| InstrumentPattern { instrument: i.id.clone(), pattern: self.pattern_data(&i.id) })
                .collect(),
            tracks: self.instruments.iter().map(|i| self.track_info(&i.id)).collect(),
            clips: self
                .instruments
                .iter()
                .flat_map(|i| self.track(&i.id).clips.keys().map(|n| self.clip(&i.id, *n)))
                .collect(),
            controller: self.controller_state(),
            midi: self.midi.connections(),
            seats: self.seats_state(),
            project: self.project.clone(),
            audio: self.audio.clone(),
            samplers: self.sampler_infos(),
            moving: self.moving.clone(),
        }
    }

    /// The step view of an instrument's clip.
    fn pattern_data(&self, id: &str) -> PatternData {
        if self.is_drums(id) {
            PatternData::Drums { tracks: self.track_patterns(id, None) }
        } else {
            PatternData::Notes { steps: self.note_view(id).to_vec() }
        }
    }

    fn track_patterns(&self, id: &str, voice: Option<Voice>) -> Vec<TrackPattern> {
        let d = self.drums(id);
        Voice::ALL
            .iter()
            .filter(|v| voice.is_none_or(|x| x == **v))
            .map(|v| TrackPattern { voice: *v, steps: d[v.index()].to_vec() })
            .collect()
    }

    fn pattern_result(&self, id: &str, voice: Option<Voice>) -> PatternResult {
        PatternResult { instrument: id.to_string(), length: self.steps_len(id), tracks: self.track_patterns(id, voice) }
    }

    /// Everything an offline render needs, copied out of the core.
    pub fn render_spec(&self) -> RenderSpec {
        let mut globals = [0.0f32; NUM_GLOBALS];
        for p in &self.params {
            if let ParamTarget::Global(i) = p.target {
                globals[i] = p.value as f32;
            }
        }
        let channels = self
            .channels
            .iter()
            .map(|c| {
                let mut values = [0.0f32; CHANNEL_PARAMS];
                for p in &self.params {
                    if let ParamTarget::Channel { ch, index } = p.target
                        && ch as u32 == c.n - 1
                    {
                        values[index as usize] = p.value as f32;
                    }
                }
                ((c.n - 1) as u8, values)
            })
            .collect();
        let instruments = self
            .instruments
            .iter()
            .map(|i| {
                let params = self
                    .params
                    .iter()
                    .filter(|p| matches!(p.target, ParamTarget::Instrument { slot, .. } if slot == i.slot))
                    .map(|p| p.value as f32)
                    .collect();
                let routes = i.outputs.iter().map(|o| self.routes.get(&o.source).map(|n| (n - 1) as u8)).collect();
                let t = self.track(&i.id);
                let placements = t
                    .placements
                    .iter()
                    .map(|p| fours_engine::Placement {
                        start: p.start,
                        length: p.length,
                        offset: p.offset,
                        clip: t.clips[&p.clip].engine,
                    })
                    .collect();
                let launched = t.launched.map(|n| t.clips[&n].engine);
                let samples = self
                    .samples
                    .get(&i.id)
                    .map(|pads| pads.iter().map(|(n, s)| ((*n - 1) as u8, s.data.clone())).collect())
                    .unwrap_or_default();
                RenderInstrument { id: i.id.clone(), kind: i.kind, params, routes, launched, placements, samples }
            })
            .collect();
        // The clips keep their indexes in the engine's table.
        let clips = self
            .tracks
            .values()
            .flat_map(|t| t.clips.values())
            .map(|c| RenderClip { index: c.engine, length: c.length, events: c.events.clone(), lanes: self.render_lanes(c) })
            .collect();
        let device_params = |d: &DeviceState| -> RenderEffect {
            let own = Self::device_target(d, 0);
            RenderEffect {
                slot: d.slot,
                kind: d.kind,
                params: self
                    .params
                    .iter()
                    .filter(|p| match (p.target, own) {
                        (ParamTarget::Effect { slot: a, .. }, ParamTarget::Effect { slot: b, .. }) => a == b,
                        (ParamTarget::Modulator { slot: a, .. }, ParamTarget::Modulator { slot: b, .. }) => a == b,
                        _ => false,
                    })
                    .map(|p| p.value as f32)
                    .collect(),
            }
        };
        let modulators = self.devices.iter().filter(|d| d.kind.kind() == DeviceKind::Modulator).map(device_params).collect();
        let routes = self.engine_routes();
        let effects = self
            .devices
            .iter()
            .filter(|d| d.kind.kind() == DeviceKind::AudioEffect)
            .map(|d| RenderEffect {
                slot: d.slot,
                kind: d.kind,
                params: self
                    .params
                    .iter()
                    .filter(|p| matches!(p.target, ParamTarget::Effect { slot, .. } if slot == d.slot))
                    .map(|p| p.value as f32)
                    .collect(),
            })
            .collect();
        let chains = self
            .chains
            .iter()
            .map(|(n, ids)| {
                let ch = if *n == MASTER { fours_engine::MASTER_CHAIN } else { (*n - 1) as u8 };
                (ch, ids.iter().filter_map(|id| self.devices.iter().find(|d| &d.id == id).map(|d| d.slot)).collect())
            })
            .collect();
        let returns = self.channels.iter().filter(|c| c.kind == ChannelKind::Return).map(|c| (c.n - 1) as u8).collect();
        let sends = self
            .params
            .iter()
            .filter_map(|p| match p.target {
                ParamTarget::Send { ch, ret } if p.value > 0.0 => Some((ch, ret, p.value as f32)),
                _ => None,
            })
            .collect();
        RenderSpec { globals, channels, instruments, clips, effects, chains, returns, sends, modulators, routes, start: self.locate }
    }

    // ---- parameters --------------------------------------------------------

    fn param_id(&self, path: &str) -> Result<usize, RpcError> {
        self.index.get(path).copied().ok_or_else(|| {
            RpcError::invalid(format!("unknown parameter '{path}' (see param.list)"))
        })
    }

    /// Set a parameter from a hand (a request, a CC, a controller knob),
    /// which a take records into a lane; undo and loads use `set_param`.
    /// In a jam, a player's move (a CC, a knob, a `param` event) is
    /// performance too (`perf_param`).
    pub fn set_param_by_hand(&mut self, path: &str, value: f64, origin: &str) -> Result<ParamValue, RpcError> {
        // A bridge's player moving the tempo (a mapped CC or knob): it is
        // never shown first (it moves the beat grid, which the authority
        // times), so it only goes up, as the `param.set` it amounts to.
        if path == "transport.tempo" && self.replica_capturing() {
            let id = self.param_id(path)?;
            if !value.is_finite() {
                return Err(RpcError::invalid("value must be a finite number"));
            }
            let value = self.params[id].info.clamp(value);
            self.replica_capture(Request::ParamSet(ParamSetParams { path: path.to_string(), value, gesture: None }));
            // The answer is the value still shown (on purpose: the tempo
            // changes here when the authority's op arrives).
            return Ok(ParamValue { path: path.to_string(), value: self.params[id].value, moving: None });
        }
        let before = self.param_id(path).ok().map(|id| self.params[id].value);
        let set = self.set_param(path, value, origin)?;
        // On a bridge, a move the jam does not take as performance is an
        // edit it shows first (`replica_predict`).
        if !self.perf_player_shared() {
            self.replica_capture(Request::ParamSet(ParamSetParams { path: path.to_string(), value: set.value, gesture: None }));
        }
        self.record_move(path, set.value);
        // A value that did not change is no move: it neither sends an
        // event nor keeps a gesture going.
        if before != Some(set.value) {
            self.perf_param(path, set.value);
        }
        Ok(set)
    }

    pub fn set_param(&mut self, path: &str, value: f64, origin: &str) -> Result<ParamValue, RpcError> {
        let id = self.param_id(path)?;
        if !value.is_finite() {
            return Err(RpcError::invalid("value must be a finite number"));
        }
        let value = self.params[id].info.clamp(value);
        if self.params[id].value != value {
            self.params[id].value = value;
            let target = self.params[id].target;
            if path == "transport.tempo" {
                self.send_tempo(target, value as f32);
            } else if !self.perf_applying() {
                // (Another player's move has its engine command queued.)
                self.send(Command::SetParam { target, value: value as f32 });
            }
            self.emit(origin, Event::ParamChanged { path: path.to_string(), value });
            self.mark_dirty(origin);
        }
        Ok(ParamValue { path: path.to_string(), value, moving: self.moving.get(path).copied() })
    }

    // ---- transport ---------------------------------------------------------

    fn transport_state(&self) -> TransportState {
        let tick = self.song_pos.filter(|_| self.playing);
        TransportState {
            playing: self.playing,
            step: tick.map(|t| t / TICKS_PER_STEP),
            tick,
            start: self.locate,
            clips: self.playheads(),
        }
    }

    fn play(&mut self, origin: &str) -> TransportState {
        self.start(origin, 0)
    }

    /// Play from tick 0 after `count_in` ticks of metronome.
    fn start(&mut self, origin: &str, count_in: u32) -> TransportState {
        self.start_engine(count_in);
        self.start_state(origin);
        self.transport_state()
    }

    /// The core's side of a start (the engine's is `start_engine`).
    fn start_state(&mut self, origin: &str) {
        self.play_tick = 0;
        self.song_pos = None;
        // Launched clips start with the song; waiting switches land.
        self.settle_launches(origin);
        if !self.playing {
            self.playing = true;
            self.emit(origin, Event::Transport { playing: true });
        }
    }

    /// Every track plays what it was asked to from the song's start (on
    /// play and stop, as the engine does).
    fn settle_launches(&mut self, origin: &str) {
        let ids: Vec<String> = self.instruments.iter().map(|i| i.id.clone()).collect();
        for id in ids {
            let t = self.tracks.get_mut(&id).expect("every instrument has a track");
            t.restart = false;
            let now = t.launched.map(|n| (n, 0));
            if t.playing != now {
                let was_pending = t.launched != t.playing.map(|p| p.0);
                t.playing = now;
                if was_pending && self.playing {
                    let track = self.track_info(&id);
                    self.emit(origin, Event::Track { track });
                }
            }
        }
    }

    fn stop(&mut self, origin: &str) -> TransportState {
        self.stop_engine();
        self.stop_state(origin);
        self.transport_state()
    }

    /// The core's side of a stop (the engine's is `stop_engine`).
    fn stop_state(&mut self, origin: &str) {
        // Stopping ends a take, keeping what was played.
        if self.take.is_some() {
            self.end_take();
            self.record_changed(origin);
        }
        self.settle_launches(origin);
        if self.playing {
            self.playing = false;
            self.song_pos = None;
            self.emit(origin, Event::Transport { playing: false });
            self.refresh_controller(origin, false);
        }
    }

    // ---- held notes ----------------------------------------------------------

    /// Start a held note (like a key down) on an instrument (default: the
    /// caller's seat focus). `holder` releases it with `note_off`.
    fn note_on(&mut self, id: Option<&str>, note: u8, velocity: f32, holder: &str) -> Result<(), RpcError> {
        if note > 127 {
            return Err(RpcError::invalid("note must be 0..127"));
        }
        let id = match id {
            Some(id) => self.find_instrument(id)?.id.clone(),
            None => self.default_instrument(holder)?,
        };
        let slot = self.slot(&id)?;
        self.hold_note(holder, seats::input_key(0, note), slot, note, velocity)
    }

    /// Release a held note, if `holder` is holding it (on `id` only, if
    /// given). Without an instrument it goes to wherever the holder started
    /// that note (not re-resolved, so changing focus in between cannot leave
    /// it stuck).
    fn note_off(&mut self, id: Option<&str>, note: u8, holder: &str) -> Result<(), RpcError> {
        let slot = id.map(|id| self.slot(id)).transpose()?;
        // Never record a release the engine did not get.
        let releases = self.held.iter().filter(|h| h.holder == holder && h.key == seats::input_key(0, note)).count();
        self.ensure_room(releases.max(1))?;
        self.release_note(holder, seats::input_key(0, note), slot);
        Ok(())
    }

    // ---- controller --------------------------------------------------------

    fn controller_mode(&mut self, p: ControllerModeParams, origin: &str) -> Result<ControllerState, RpcError> {
        if p.base_note.is_some_and(|n| n > 120) {
            return Err(RpcError::invalid("base_note must be 0..120 (8 rows up from it)"));
        }
        if let Some(f) = p.follow {
            self.controller.follow = f;
        }
        if let Some(g) = p.grid.filter(|g| *g != self.controller.grid) {
            // Launch mode is one page; the step page comes back after it.
            let c = &mut self.controller;
            if g == GridMode::Launch {
                c.steps_page = c.page;
                c.page = 0;
            } else {
                c.page = c.steps_page;
            }
            c.grid = g;
        }
        if let Some(n) = p.base_note {
            self.controller.base_note = n;
        }
        if let Some(page) = p.page {
            self.controller.page = page.min(Controller::num_pages(self.grid_length()) - 1);
            // Manually choosing a page while playing implies not following.
            if p.follow.is_none() && self.playing {
                self.controller.follow = false;
            }
        }
        self.mark_dirty(origin);
        self.refresh_controller(origin, true);
        Ok(self.controller_state())
    }

    /// Handle a raw message from a connected MIDI device. It plays in the
    /// host seat, and is handled (and journaled, RFC 0006) as `midi.input`
    /// from the host user, with the port (`midi:<port>`) as origin and the
    /// device (`midi:<device>`) holding the notes it plays. Input that can
    /// do nothing (clock, active sensing, a pad release) stops here.
    pub fn handle_midi(&mut self, msg: MidiMessage) {
        let origin = format!("midi:{}", msg.port);
        self.emit(&origin, Event::MidiIn { port: msg.port.clone(), data: msg.data.clone() });
        let Some(c) = self.midi.connection(&msg.port) else { return };
        let (device, profile, model, role) = (c.device.clone(), c.profile, c.model.clone(), c.role.clone());
        // Pitch bend is a gesture, not an edit: it plays at once and is not
        // journaled (nor, in a jam, sent to the others yet: see the backlog).
        if profile == DeviceProfile::Generic && msg.data.len() >= 3 && msg.data[0] & 0xf0 == 0xe0 {
            let seat = self.host_seat.clone();
            let model = model.as_deref().zip(role.as_deref());
            self.device_input(&seat, &device, profile, model, &format!("midi:{device}"), &msg.data, &origin);
            return;
        }
        let p = MidiInputParams {
            device: device.clone(),
            data: msg.data,
            seat: Some(self.host_seat.clone()),
            profile: Some(profile),
            model,
            role,
        };
        let client = format!("midi:{device}");
        if self.input_effect(&p, &client) == InputEffect::None {
            return;
        }
        // Its notes are stamped when the driver got them (`midi_input`).
        self.midi_at = Some(self.timing.clock.at(msg.at));
        let user = self.host_user.clone();
        let _ = self.handle(Request::MidiInput(p), &origin, &client, Some(&user));
        self.midi_at = None;
    }

    // ---- midi --------------------------------------------------------------

    fn midi_ports(&self) -> MidiPortsResult {
        let (inputs, outputs) = list_ports();
        MidiPortsResult {
            inputs,
            outputs,
            connections: self.midi.connections(),
            devices: self.hardware.devices(),
            seat: self.host_seat.clone(),
            pinned_seat: self.hardware.pinned_seat().map(str::to_string),
        }
    }

    fn midi_changed(&mut self, origin: &str) {
        // Release notes held by devices that went away.
        let holders: Vec<String> = self.midi.connections().into_iter().map(|c| format!("midi:{}", c.device)).collect();
        self.release_held_where(|h| h.starts_with("midi:") && !holders.iter().any(|x| x == h));
        self.controller.device = self.midi.block_name();
        let connections = self.midi.connections();
        self.emit(origin, Event::Midi { connections });
        // Which devices use a default layout depends on what is connected.
        let state = self.seats_state();
        self.emit(origin, Event::Seats { state });
        self.push_all_leds();
        self.refresh_controller(origin, true);
    }

    pub fn midi_connect(&mut self, p: MidiConnectParams, origin: &str) -> Result<MidiPortsResult, RpcError> {
        let port = Midi::find_input(&p.input).map_err(|e| RpcError::failed(e.to_string()))?;
        if self.midi.is_connected(&port) {
            return Err(RpcError::failed(format!("'{port}' is already connected")));
        }
        // A name held by a port that is not here any more moves to this one
        // (a replacement keyboard keeps `keys`), once the connect succeeds.
        let replaces = p
            .name
            .as_deref()
            .and_then(|n| self.hardware.port_named(n))
            .filter(|old| *old != port && !list_ports().0.contains(old));
        let r = self
            .hardware
            .resolve(&port, p.name.as_deref(), p.profile, replaces.as_deref())
            .map_err(RpcError::invalid)?;
        if self.midi.by_device(&r.name).is_some() {
            return Err(RpcError::invalid(format!("a connected device is already named '{}'", r.name)));
        }
        self.midi
            .connect(&port, p.output.as_deref(), &r, self.midi_tx.clone())
            .map_err(|e| RpcError::failed(e.to_string()))?;
        if let Some(old) = &replaces {
            self.hardware.forget(old);
        }
        self.hardware.connected(&port, &r);
        self.midi_changed(origin);
        Ok(self.midi_ports())
    }

    fn midi_disconnect(&mut self, input: &str, origin: &str) -> Result<MidiPortsResult, RpcError> {
        let port = self.midi.disconnect(input).map_err(|e| RpcError::failed(e.to_string()))?;
        self.hardware.disconnected(&port);
        self.midi_changed(origin);
        Ok(self.midi_ports())
    }

    fn midi_rename(&mut self, p: MidiRenameParams, origin: &str) -> Result<MidiPortsResult, RpcError> {
        let port = self
            .midi
            .connected_port(&p.device)
            .or_else(|| self.hardware.port_named(&p.device))
            .or_else(|| self.hardware.get(&p.device).map(|_| p.device.clone()))
            .ok_or_else(|| RpcError::invalid(format!("no device '{}' (connect it first)", p.device)))?;
        if self.midi.by_device(&p.name).is_some_and(|c| c.input != port) {
            return Err(RpcError::invalid(format!("a connected device is already named '{}'", p.name)));
        }
        let old = self.midi.connection(&port).map(|c| c.device.clone());
        self.hardware.rename(&port, &p.name).map_err(RpcError::invalid)?;
        self.midi.rename(&port, &p.name);
        // Notes the device holds keep sounding under its new name, whether
        // it plays here or through `midi.input`.
        if let Some(old) = old {
            let (from, to) = (format!("midi:{old}"), format!("midi:{}", p.name));
            let (suffix, new_suffix) = (format!(":{old}"), format!(":{}", p.name));
            for h in self.held.iter_mut() {
                if h.holder == from {
                    h.holder = to.clone();
                } else if h.holder.starts_with("input:") && h.holder.ends_with(&suffix) {
                    h.holder = format!("{}{new_suffix}", &h.holder[..h.holder.len() - suffix.len()]);
                }
            }
        }
        self.midi_changed(origin);
        Ok(self.midi_ports())
    }

    fn midi_set_seat(&mut self, seat: Option<String>, origin: &str) -> Result<MidiPortsResult, RpcError> {
        if let Some(s) = &seat {
            self.check_seat(s)?;
        }
        self.hardware.set_seat(seat);
        self.seats_changed(origin, false);
        Ok(self.midi_ports())
    }

    /// Raw input from a logical device, sent over RPC (a bridge, a script).
    fn midi_input(&mut self, p: MidiInputParams, origin: &str, client: &str) -> Result<(), RpcError> {
        validate_name("device", &p.device).map_err(RpcError::invalid)?;
        if p.data.is_empty() || p.data[0] < 0x80 || p.data[1..].iter().any(|b| *b >= 0x80) {
            return Err(RpcError::invalid(
                "data must be one MIDI message: a status byte (0x80..0xFF), then data bytes (0..0x7F)",
            ));
        }
        let profile = self.input_profile(&p);
        let model = self.input_model(&p);
        let model = model.as_ref().map(|(m, r)| (m.as_str(), r.as_str()));
        let seat = match p.seat {
            Some(s) => {
                self.check_seat(&s)?;
                s
            }
            None => self.client_seat(client).unwrap_or_else(|| self.host_seat.clone()),
        };
        // From a device on this machine (`handle_midi`): it already emitted
        // `midi_in`, and the device itself holds its notes.
        let local = format!("midi:{}", p.device);
        let holder = if client == local {
            local
        } else {
            self.emit(origin, Event::MidiIn { port: p.device.clone(), data: p.data.clone() });
            format!("input:{client}:{}", p.device)
        };
        // A player's notes: stamped (a device here: when its driver got
        // them) and sent to the jam.
        let at = self.midi_at.take().unwrap_or_else(|| self.timing.clock.now());
        let user = match self.clients.get(client).and_then(|c| c.user.clone()) {
            Some(u) => u,
            None => self.host_user.clone(),
        };
        self.perf_begin(at, &user, &seat, &p.device);
        self.device_input(&seat, &p.device, profile, model, &holder, &p.data, origin);
        self.perf_end();
        Ok(())
    }

    fn input_profile(&self, p: &MidiInputParams) -> DeviceProfile {
        p.profile.or_else(|| self.midi.by_device(&p.device).map(|c| c.profile)).unwrap_or_default()
    }

    /// The (model, port role) whose layout applies to `p`: its own, else
    /// the connected device's.
    fn input_model(&self, p: &MidiInputParams) -> Option<(String, String)> {
        p.model.clone().zip(p.role.clone()).or_else(|| {
            let c = self.midi.by_device(&p.device)?;
            c.model.clone().zip(c.role.clone())
        })
    }

    /// For the hotplug scan: the connected input ports, or None when the
    /// scan has nothing to do (auto-connect off and nothing connected).
    pub fn midi_scan_start(&self, auto: bool) -> Option<Vec<String>> {
        let connected = self.midi.connected_inputs();
        (auto || !connected.is_empty()).then_some(connected)
    }

    /// Hotplug, given the input ports present (`list_ports`, called without
    /// the core lock) and the ports connected when they were listed: drop
    /// vanished ports and, if `auto`, connect a Livid Block that appeared,
    /// and any port connected before.
    pub fn midi_autoconnect(&mut self, inputs: &[String], listed_with: &[String], auto: bool) {
        let mut changed = self.midi.prune(inputs, listed_with);
        if changed {
            tracing::info!("MIDI device disconnected");
        }
        if auto {
            let mut want: Vec<String> = self.hardware.auto_ports();
            // Ports of known models (a Block, an MPK mini IV, ...), unless
            // disconnected by hand.
            want.extend(
                inputs
                    .iter()
                    .filter(|n| hardware::known_model_port(n) && !self.hardware.hand_disconnected(n))
                    .cloned(),
            );
            for port in want {
                if !inputs.contains(&port) || self.midi.is_connected(&port) {
                    continue;
                }
                let Ok(r) = self.hardware.resolve(&port, None, None, None) else { continue };
                if self.midi.by_device(&r.name).is_some() {
                    continue;
                }
                match self.midi.connect(&port, None, &r, self.midi_tx.clone()) {
                    Ok(c) => {
                        self.hardware.connected(&port, &r);
                        tracing::info!("auto-connected {} as {} ({:?}, output: {:?})", c.input, c.device, c.profile, c.output);
                        changed = true;
                    }
                    Err(e) => tracing::warn!("auto-connect {port} failed: {e}"),
                }
            }
        }
        if changed {
            self.midi_changed("engine");
        }
    }

    // ---- engine feedback ---------------------------------------------------

    pub fn handle_feedback(&mut self, fb: Feedback) {
        self.timing_feedback(&fb);
        match fb {
            Feedback::Step { tick, pos, time } => {
                if !self.playing || self.starting > 0 {
                    return;
                }
                self.play_tick = tick;
                self.song_pos = Some(pos as u32);
                self.record_step(tick, pos);
                if self.controller.follow
                    && let Some(at) = self.grid_playhead()
                {
                    self.controller.page = at / crate::controller::GRID as u32;
                }
                let clips = self.playheads();
                self.emit("engine", Event::Playhead { step: pos as u32 / TICKS_PER_STEP, tick: pos as u32, time, clips });
                self.refresh_controller("engine", false);
            }
            Feedback::Launched { slot, clip, tick, pos, .. } => self.launched(slot, clip, tick, pos),
            Feedback::Trigger { slot, voice, note, velocity, time, .. } => {
                if let Some(inst) = self.instruments.iter().find(|i| i.slot == slot) {
                    let instrument = inst.id.clone();
                    let voice = voice.and_then(|v| Voice::from_index(v as usize));
                    self.emit("engine", Event::Trigger { instrument, voice, note, velocity, time });
                }
            }
            Feedback::Live { slot, note, velocity, on, gate, tick, pos, time, from } => {
                if let Some(from) = from {
                    self.perf_played(from, time);
                }
                if let (Some(tick), Some(pos), 0) = (tick, pos, self.starting) {
                    self.record_note(slot, note, velocity, on, gate, tick, pos);
                }
            }
            Feedback::Started { .. } => self.starting = self.starting.saturating_sub(1),
            // Playing without a loop stops at the song's end, unless
            // recording (which can go on past it, making the song longer).
            Feedback::SongEnd { .. } => {
                // At once, on every replica (each engine reaches the end on
                // its own): not scheduled like a stop someone asked for.
                if self.playing && self.starting == 0 && self.take.is_none() {
                    self.send(Command::Stop);
                    self.stop_state("engine");
                }
            }
            Feedback::Stopped { .. } | Feedback::BeatAnchor { .. } | Feedback::LfoAnchor { .. } => {}
            Feedback::Moved { target, value } => {
                if let Some(p) = self.by_target.get(&target).map(|i| &self.params[*i]) {
                    self.moving_next.insert(p.info.path.clone(), (value as f64 * 1e6).round() / 1e6);
                }
            }
            Feedback::MovedDone => {
                let now = std::mem::take(&mut self.moving_next);
                if now != self.moving {
                    self.moving = now;
                    self.emit("engine", Event::Moving { params: self.moving.clone() });
                }
            }
            Feedback::Meters { channels, master, effects } => {
                let levels: Vec<ChannelLevel> = self
                    .channels
                    .iter()
                    .map(|c| {
                        let [left, right] = channels[(c.n - 1) as usize];
                        ChannelLevel { channel: c.n, left, right }
                    })
                    .collect();
                let reduction: BTreeMap<String, f32> = self
                    .devices
                    .iter()
                    .filter(|d| d.kind == DeviceType::Compressor)
                    .map(|d| (d.id.clone(), effects[d.slot as usize]))
                    .collect();
                let silent = levels.iter().all(|l| l.left < 1e-5 && l.right < 1e-5)
                    && master.iter().all(|x| *x < 1e-5)
                    && reduction.values().all(|r| *r < 0.01);
                if silent && self.meters_silent {
                    return;
                }
                self.meters_silent = silent;
                self.emit("engine", Event::Meters { channels: levels, master: master.to_vec(), reduction });
            }
        }
    }

    // ---- projects ----------------------------------------------------------

    fn projects_dir(&self) -> PathBuf {
        self.data_dir.join("projects")
    }

    /// Resolve a user-supplied project path to an engine-side bundle dir.
    pub fn resolve_project_path(&self, p: &str) -> PathBuf {
        let mut path = PathBuf::from(p);
        if path.extension().and_then(|e| e.to_str()) != Some(PROJECT_EXTENSION) {
            let mut s = path.into_os_string();
            s.push(format!(".{PROJECT_EXTENSION}"));
            path = PathBuf::from(s);
        }
        if path.is_relative() { self.projects_dir().join(path) } else { path }
    }

    pub fn resolve_data_path(&self, p: &str) -> PathBuf {
        let path = PathBuf::from(p);
        if path.is_relative() { self.data_dir.join(path) } else { path }
    }

    fn to_project_file(&self) -> ProjectFile {
        let tracks = self
            .instruments
            .iter()
            .filter_map(|i| {
                let t = self.track(&i.id);
                let clips: BTreeMap<u32, ProjectClip> =
                    t.clips.iter().map(|(n, c)| (*n, clips::project_entry(i.kind, *n, c))).collect();
                // A new instrument's track (one empty clip) is left out.
                let untouched = t.selected == 1
                    && t.placements.is_empty()
                    && t.launched.is_none()
                    && clips.len() == 1
                    && clips.get(&1).is_some_and(|c| *c == ProjectClip::default());
                (!untouched).then(|| {
                    let track =
                        ProjectTrack { selected: t.selected, clips, arrangement: t.placements.clone(), launched: t.launched };
                    (i.id.clone(), track)
                })
            })
            .collect();
        ProjectFile {
            format_version: PROJECT_FORMAT_VERSION,
            instruments: self
                .instruments
                .iter()
                .map(|i| ProjectInstrument { id: i.id.clone(), kind: i.kind, name: i.name.clone() })
                .collect(),
            channels: self.channels.clone(),
            routes: self.routes.clone(),
            devices: self
                .device_infos()
                .into_iter()
                .map(|d| ProjectDevice { id: d.id, kind: d.kind, name: d.name, channel: d.channel })
                .collect(),
            mod_routes: self.mod_routes.clone(),
            samples: self.project_samples(),
            params: self.params.iter().map(|p| (p.info.path.clone(), p.value)).collect(),
            tracks,
            controller: ProjectController { follow: self.controller.follow },
            // Seats with nothing set are left out; they come back by
            // themselves for whoever uses the project.
            seats: self
                .seats
                .iter()
                .filter(|(_, s)| s.saved && s.config != SeatConfig::default())
                .map(|(n, s)| (n.clone(), s.config.clone()))
                .collect(),
        }
    }

    /// Check a project file can be applied in full; nothing changes on error.
    fn validate_project(&self, file: &ProjectFile) -> Result<(), RpcError> {
        if file.instruments.len() > MAX_INSTRUMENTS {
            return Err(RpcError::invalid(format!("project has more than {MAX_INSTRUMENTS} instruments")));
        }
        if file.channels.len() > MAX_CHANNELS {
            return Err(RpcError::invalid(format!("project has more than {MAX_CHANNELS} channels")));
        }
        let mut ids = std::collections::HashSet::new();
        for i in &file.instruments {
            validate_instrument_id(&i.id).map_err(RpcError::invalid)?;
            if !ids.insert(&i.id) {
                return Err(RpcError::invalid(format!("duplicate instrument id '{}'", i.id)));
            }
        }
        for i in &file.instruments {
            check_name(Some(i.name.clone()))?;
        }
        if file.devices.iter().filter(|d| d.kind.kind() == DeviceKind::AudioEffect).count() > MAX_EFFECTS {
            return Err(RpcError::invalid(format!("project has more than {MAX_EFFECTS} effects")));
        }
        let mut per_chain: BTreeMap<u32, usize> = BTreeMap::new();
        for d in &file.devices {
            validate_instrument_id(&d.id).map_err(RpcError::invalid)?;
            if !ids.insert(&d.id) {
                return Err(RpcError::invalid(format!("duplicate instrument or device id '{}'", d.id)));
            }
            check_name(Some(d.name.clone()))?;
            match (d.kind.kind() == DeviceKind::Modulator, d.channel) {
                (true, None) => {}
                (false, Some(ch)) => {
                    if ch != MASTER && !file.channels.iter().any(|c| c.n == ch) {
                        return Err(RpcError::invalid(format!("device '{}' is on channel {ch}, which is not in the project", d.id)));
                    }
                    let n = per_chain.entry(ch).or_default();
                    *n += 1;
                    if *n > MAX_INSERTS {
                        return Err(RpcError::invalid(format!("at most {MAX_INSERTS} inserts on a channel")));
                    }
                }
                (true, Some(_)) => return Err(RpcError::invalid(format!("modulator '{}' cannot be on a channel", d.id))),
                (false, None) => return Err(RpcError::invalid(format!("effect '{}' needs a channel", d.id))),
            }
        }
        if file.devices.iter().filter(|d| d.kind.kind() == DeviceKind::Modulator).count() > MAX_MODULATORS {
            return Err(RpcError::invalid(format!("project has more than {MAX_MODULATORS} modulators")));
        }
        for (name, seat) in &file.seats {
            validate_name("seat", name).map_err(RpcError::invalid)?;
            check_seat_config(seat).map_err(|e| RpcError::invalid(format!("seat '{name}': {}", e.message)))?;
        }
        let mut ns = std::collections::HashSet::new();
        for c in &file.channels {
            check_name(Some(c.name.clone()))?;
            if c.n == 0 || c.n as usize > MAX_CHANNELS || !ns.insert(c.n) {
                return Err(RpcError::invalid(format!("invalid or duplicate channel number {}", c.n)));
            }
        }
        if self.in_flight + self.instruments.len() + self.devices.len() > RETURN_CAPACITY {
            return Err(RpcError::failed(format!(
                "{} removed instruments are still waiting to be returned by the audio engine",
                self.in_flight
            )));
        }
        // Exactly what `apply_project_file` sends: teardown, channels and
        // their parameters, instruments with their parameters and patterns,
        // routes, and globals.
        let instrument_params: usize =
            file.instruments.iter().map(|i| instrument::params(i.kind, &i.id).len()).sum();
        let mut clip_count = 0;
        let mut track_commands = 0;
        for i in &file.instruments {
            match file.tracks.get(&i.id).map(|t| clips::load_track(i.kind, t)) {
                Some(Ok(t)) => {
                    clip_count += t.clips.len();
                    track_commands += t.clips.iter().map(|c| c.3.len() + 3 + if c.4.is_empty() { 0 } else { lanes::lane_commands(&c.4) }).sum::<usize>() + t.placements.len() + 2;
                }
                // Loaded as an empty track (with a warning).
                _ => {
                    clip_count += 1;
                    track_commands += 3;
                }
            }
        }
        if clip_count > MAX_CLIPS {
            return Err(RpcError::invalid(format!("project has more than {MAX_CLIPS} clips")));
        }
        let effect_params: usize = file.devices.iter().map(|d| fours_engine::device_params(d.kind, &d.id).len()).sum();
        let samples: usize = file.samples.values().map(BTreeMap::len).sum();
        let needed = self.instruments.len()
            + self.devices.len() * 2
            + self.chains.len()
            + file.devices.len() * 2
            + effect_params
            + samples
            + 2 * MAX_MOD_ROUTES
            + MAX_CHANNELS
            + self.channels.len()
            + file.channels.len() * (1 + CHANNEL_PARAMS)
            + file.instruments.len() * 2
            + track_commands
            + instrument_params
            + file.routes.len()
            + NUM_GLOBALS;
        self.ensure_room(needed)
    }

    /// Replace all state from a project file and resync the engine. All or
    /// nothing: the file is validated before anything changes.
    fn apply_project_file(&mut self, file: &ProjectFile, origin: &str) -> Result<Vec<String>, RpcError> {
        self.validate_project(file)?;
        let mut warnings = Vec::new();

        // Tear down.
        for inst in std::mem::take(&mut self.instruments) {
            self.send(Command::RemoveInstrument { slot: inst.slot });
            self.in_flight += 1;
        }
        for n in self.chains.keys().copied().collect::<Vec<_>>() {
            self.set_chain_unchecked(n, Vec::new());
        }
        self.mod_routes.clear();
        for i in 0..MAX_MOD_ROUTES {
            self.send(Command::SetModRoute { index: i as u8, route: None });
        }
        self.routes_sent = [None; MAX_MOD_ROUTES];
        for d in std::mem::take(&mut self.devices) {
            if d.kind.kind() == DeviceKind::Modulator {
                self.send(Command::RemoveModulator { slot: d.slot });
            } else {
                self.send(Command::RemoveEffect { slot: d.slot });
            }
            self.in_flight += 1;
        }
        self.effect_used = [false; MAX_EFFECTS];
        self.mod_used = [false; MAX_MODULATORS];
        self.samples.clear();
        for c in std::mem::take(&mut self.channels) {
            self.send(Command::SetChannelActive { ch: (c.n - 1) as u8, active: false });
        }
        self.slot_used = [false; MAX_INSTRUMENTS];
        self.drop_take(origin);
        self.held.clear();
        self.pickups.clear();
        self.routes.clear();
        self.tracks.clear();
        self.clip_used = [false; MAX_CLIPS];
        self.params.clear();

        // Build.
        for c in &file.channels {
            self.activate_channel(ChannelInfo { n: c.n, name: c.name.trim().to_string(), kind: c.kind });
        }
        for (slot, i) in file.instruments.iter().enumerate() {
            self.add_instrument_unchecked(&i.id, i.kind, i.name.trim(), slot as u8);
        }
        let mut chains: BTreeMap<u32, Vec<String>> = BTreeMap::new();
        for d in &file.devices {
            self.add_device_unchecked(&d.id, d.kind, d.name.trim());
            if let Some(n) = d.channel {
                chains.entry(n).or_default().push(d.id.clone());
            }
        }
        for (source, n) in &file.routes {
            match (self.find_source(source), self.channels.iter().any(|c| c.n == *n && c.kind == ChannelKind::Track)) {
                (Some((id, o)), true) => self.set_route_unchecked(&id, o, Some(*n)),
                _ => warnings.push(format!("ignored route {source} -> {n}")),
            }
        }
        self.rebuild_params();
        for (path, v) in &file.params {
            match self.index.get(path) {
                Some(id) => self.params[*id].value = self.params[*id].info.clamp(*v),
                None => warnings.push(format!("ignored unknown parameter '{path}'")),
            }
        }
        let cmds: Vec<Command> =
            self.params.iter().map(|p| Command::SetParam { target: p.target, value: p.value as f32 }).collect();
        for c in cmds {
            self.send(c);
        }
        for (n, ids) in chains {
            self.set_chain_unchecked(n, ids);
        }
        // Samples: a file that is missing or unreadable leaves its pad empty.
        for (id, pads) in &file.samples {
            if !self.instruments.iter().any(|i| &i.id == id && i.kind == InstrumentType::Sampler) {
                warnings.push(format!("ignored the samples of '{id}' (no such sampler)"));
                continue;
            }
            for (pad, entry) in pads {
                if !(1..=SAMPLER_PADS).contains(pad) {
                    warnings.push(format!("{id}: no pad {pad}"));
                    continue;
                }
                let path = self.resolve_data_path(entry.path());
                let (start, end, origin, hash) = match entry {
                    ProjectSample::Path(_) => (None, None, None, None),
                    ProjectSample::Region(r) => (r.start, r.end, r.origin.clone(), r.hash.clone()),
                };
                match self.shared_sample(&path, hash.as_deref(), (start, end), origin) {
                    Ok(s) => self.set_sample_unchecked(id, *pad, Some(s)),
                    Err(e) => warnings.push(format!("{id} pad {pad}: {}", e.message)),
                }
            }
        }
        // Routes after the parameters: each starts from its target's value.
        for r in &file.mod_routes {
            let ok = self.mod_routes.len() < MAX_MOD_ROUTES && !self.mod_routes.iter().any(|q| q.source == r.source && q.target == r.target);
            if ok && r.depth.is_finite() && (-1.0..=1.0).contains(&r.depth) {
                self.mod_routes.push(r.clone());
            } else {
                warnings.push(format!("ignored the modulation route {} -> {}", r.source, r.target));
            }
        }
        let before = self.mod_routes.len();
        self.sync_routes();
        self.prune_routes();
        if self.mod_routes.len() < before {
            warnings.push("ignored modulation routes whose source or target is not in the project".into());
        }
        for id in file.tracks.keys() {
            if !self.tracks.contains_key(id) {
                warnings.push(format!("ignored the track of '{id}' (no such instrument)"));
            }
        }
        for i in &file.instruments {
            match file.tracks.get(&i.id).map(|t| clips::load_track(i.kind, t)) {
                None => {}
                Some(Ok(t)) => {
                    if let Err(e) = self.load_track(&i.id, t, &mut warnings) {
                        warnings.push(format!("{}: {}", i.id, e.message));
                    }
                }
                Some(Err(e)) => warnings.push(format!("{}: {e}", i.id)),
            }
        }
        self.locate = 0;
        self.send(Command::Locate { tick: 0 });

        self.controller.follow = file.controller.follow;
        self.controller.page = 0;
        self.controller.steps_page = 0;

        // Seats: the project's, plus session-only seats someone sits in.
        let occupied: Vec<String> = self.clients.values().filter_map(|c| c.seat.clone()).collect();
        self.seats.retain(|n, s| !s.saved && occupied.contains(n) && !file.seats.contains_key(n));
        for (name, config) in &file.seats {
            self.seats.insert(name.clone(), SeatState { config: config.clone(), saved: true, learning: None });
        }
        // Settle the host seat for this project first: re-seating looks at it.
        self.refresh_host_seat();
        self.reseat_clients();
        self.refresh_host_seat();
        self.emit(origin, Event::Reset);
        let state = self.seats_state();
        self.emit(origin, Event::Seats { state });
        self.refresh_controller(origin, true);
        Ok(warnings)
    }

    pub fn project_new(&mut self, origin: &str) -> Result<ProjectInfo, RpcError> {
        self.apply_project_file(&default_project(), origin)?;
        self.start_segment();
        self.project = ProjectInfo { path: None, dirty: false };
        let info = self.project.clone();
        self.emit(origin, Event::Project { info: info.clone() });
        Ok(info)
    }

    pub fn project_save(&mut self, path: Option<String>, origin: &str) -> Result<ProjectInfo, RpcError> {
        let bundle = match path {
            Some(p) => self.resolve_project_path(&p),
            None => PathBuf::from(
                self.project.path.clone().ok_or_else(|| RpcError::invalid("no current project path; pass a path"))?,
            ),
        };
        std::fs::create_dir_all(&bundle).map_err(|e| RpcError::failed(format!("create {}: {e}", bundle.display())))?;
        // In preview, the shared state (the held edits are not the
        // project's until they are sent).
        let mut project = self.with_shared(|c| c.to_project_file());
        // Samples go inside the bundle, so it moves between machines whole.
        self.bundle_samples(&bundle, &mut project)?;
        let json = project_to_json(&project);
        let file = bundle.join(PROJECT_FILE_NAME);
        std::fs::write(&file, json).map_err(|e| RpcError::failed(format!("write {}: {e}", file.display())))?;

        self.project = ProjectInfo { path: Some(bundle.to_string_lossy().into_owned()), dirty: false };
        let info = self.project.clone();
        self.emit(origin, Event::Project { info: info.clone() });
        Ok(info)
    }

    pub fn project_load(&mut self, path: &str, origin: &str) -> Result<ProjectInfo, RpcError> {
        let bundle = self.resolve_project_path(path);
        let file = bundle.join(PROJECT_FILE_NAME);
        let json = std::fs::read_to_string(&file)
            .map_err(|e| RpcError::failed(format!("read {}: {e}", file.display())))?;
        let mut project = parse_project(&json).map_err(|e| RpcError::failed(format!("{}: {e}", file.display())))?;
        samples::resolve_samples(&bundle, &mut project);
        for w in self.apply_project_file(&project, origin)? {
            tracing::warn!("{}: {w}", file.display());
        }
        self.start_segment();
        self.project = ProjectInfo { path: Some(bundle.to_string_lossy().into_owned()), dirty: false };
        let info = self.project.clone();
        self.emit(origin, Event::Project { info: info.clone() });
        Ok(info)
    }

    /// Load a project sent inline. It is unsaved: no bundle path, dirty.
    pub fn project_import(&mut self, file: &ProjectFile, origin: &str) -> Result<ProjectInfo, RpcError> {
        for w in self.apply_project_file(file, origin)? {
            tracing::warn!("project.import: {w}");
        }
        self.start_segment();
        self.project = ProjectInfo { path: None, dirty: true };
        let info = self.project.clone();
        self.emit(origin, Event::Project { info: info.clone() });
        Ok(info)
    }

    fn project_list(&self) -> ProjectListResult {
        let mut projects: Vec<String> = std::fs::read_dir(self.projects_dir())
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .map(|e| e.path())
                    .filter(|p| p.extension().and_then(|e| e.to_str()) == Some(PROJECT_EXTENSION))
                    .filter(|p| p.join(PROJECT_FILE_NAME).exists())
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        projects.sort();
        ProjectListResult { projects }
    }

    // ---- journal and undo ----------------------------------------------------

    /// The undoable state as flat keys (see `journal`): params and steps that
    /// differ from their defaults, instruments, channels and their order, and
    /// routes. Transport, MIDI connections, and the controller view are not
    /// in it.
    fn doc(&self) -> Doc {
        let mut d = Doc::new();
        // The metronome is a performance setting, saved but not undone.
        for p in self.params.iter().filter(|p| !p.info.path.starts_with("metronome.")) {
            if p.value != p.info.default {
                d.insert(format!("param:{}", p.info.path), json!(p.value));
            }
        }
        for i in &self.instruments {
            d.insert(format!("instrument:{}", i.id), json!({ "type": i.kind.id(), "name": i.name }));
        }
        self.clip_doc(&mut d);
        self.device_doc(&mut d);
        self.sample_doc(&mut d);
        for c in &self.channels {
            d.insert(format!("channel:{}", c.n), json!(c.name));
            // The kind, for every channel: an undo can tell a reused number.
            d.insert(format!("return:{}", c.n), json!(c.kind == ChannelKind::Return));
        }
        d.insert("channels:order".into(), json!(self.channels.iter().map(|c| c.n).collect::<Vec<_>>()));
        for (source, n) in &self.routes {
            d.insert(format!("route:{source}"), json!(n));
        }
        // What undo restores of a seat (RFC 0007): its bindings, CC maps,
        // and knobs. Its focus and knob page are where the performer is
        // (selecting a tab moves them), saved with the project but not
        // undo steps.
        for (name, seat) in &self.seats {
            let config = SeatConfig { focus: None, knob_page: None, ..seat.config.clone() };
            if seat.saved && config != SeatConfig::default() {
                d.insert(format!("seat:{name}"), json!(config));
            }
        }
        d
    }

    fn journal_context(&self, client: &str) -> JournalContext {
        JournalContext {
            playing: self.playing,
            step: self.song_pos.filter(|_| self.playing).map(|t| t / TICKS_PER_STEP),
            page: self.controller.page,
            seat: self.client_seat(client),
        }
    }

    fn journal_push(&mut self, entry: JournalEntry, origin: &str) {
        self.emit(origin, Event::Journal { entry: entry.clone() });
        self.replica_entry(&entry, origin);
        self.journal.push(entry);
    }

    fn emit_history(&mut self, user: &str, origin: &str) {
        let s = self.history.summary(user);
        self.emit(
            origin,
            Event::History {
                user: user.to_string(),
                undo_label: s.undo_label,
                redo_label: s.redo_label,
                undo_count: s.undo_count,
                redo_count: s.redo_count,
            },
        );
    }

    /// Undo (or redo) the user's last step, leaving keys another user
    /// changed since. Journaled as its own entry that `reverts` the step.
    fn history_step(
        &mut self,
        user: &str,
        origin: &str,
        client: &str,
        redo: bool,
    ) -> Result<HistoryStepResult, RpcError> {
        let Some(plan) = self.history.plan(user, redo) else {
            return Ok(HistoryStepResult {
                label: None,
                changed: Vec::new(),
                skipped: Vec::new(),
                history: self.history.info(user),
            });
        };
        let context = self.journal_context(client);
        let shared = self.preview_shared_in();
        let before = self.doc();
        let mut skipped = plan.skipped;
        let applied = self.apply_sets(&plan.sets, origin);
        let mut changes = journal::diff(&before, &self.doc());
        self.preview_absorb(&mut changes, user, origin);
        if shared {
            self.preview_shared_out();
        }
        let method = if redo { "history.redo" } else { "history.undo" };
        let entry = |seq: u64, changes: Vec<Change>, error: Option<String>| JournalEntry {
            seq,
            time: unix_time(),
            user: user.to_string(),
            origin: origin.to_string(),
            method: method.to_string(),
            params: json!({}),
            context: context.clone(),
            changes,
            reverts: Some(plan.seq),
            error,
        };
        let more = match applied {
            Ok(more) => more,
            Err(e) => {
                // A limit was hit before anything changed: journal the failure
                // and leave the stacks as they were.
                let seq = self.journal.next_seq();
                let failed = entry(seq, changes, Some(e.message.clone()));
                self.journal_push(failed, origin);
                return Err(e);
            }
        };
        skipped.extend(more);
        let changed = changes.iter().map(|c| c.key.clone()).collect();
        let seq = self.journal.next_seq();
        self.history.finish(user, redo, seq, changes.clone());
        self.emit_history(user, origin);
        let done = entry(seq, changes, None);
        self.journal_push(done, origin);
        Ok(HistoryStepResult { label: Some(plan.label), changed, skipped, history: self.history.info(user) })
    }

    /// The undo group a connection's edits as `user` join, if it has one
    /// open: its id and label.
    fn group_of<'a>(groups: &'a HashMap<String, UndoGroup>, client: &str, user: &str) -> Option<(&'a str, &'a str)> {
        groups.get(client).filter(|g| g.user == user).map(|g| (g.id.as_str(), g.label.as_str()))
    }

    /// Whether a connection has an undo group open (the server ends it when
    /// the connection goes).
    pub fn has_group(&self, client: &str) -> bool {
        self.groups.contains_key(client)
    }

    /// `history.group_begin` / `history.group_end`: open or close this
    /// connection's undo group. Journaled (with no changes), so a replay
    /// groups the same edits.
    fn history_group(
        &mut self,
        req: Request,
        origin: &str,
        client: &str,
        user: &str,
    ) -> Result<HistoryGroupResult, RpcError> {
        let context = self.journal_context(client);
        let method = req.method();
        let params = serde_json::to_value(&req).ok().and_then(|mut v| v.get_mut("params").map(Value::take));
        let seq = self.journal.next_seq();
        let result = match req {
            Request::HistoryGroupBegin(p) => {
                let label = p.label.trim().to_string();
                if label.is_empty() {
                    Err(RpcError::invalid("an undo group needs a label"))
                } else if let Some(g) = self.groups.get(client) {
                    Err(RpcError::failed(format!("an undo group is already open on this connection: '{}'", g.label)))
                } else {
                    let id = format!("{client}@{seq}");
                    self.groups.insert(client.to_string(), UndoGroup { id, user: user.to_string(), label: label.clone() });
                    Ok(HistoryGroupResult { label: Some(label), changed: Vec::new() })
                }
            }
            _ => Ok(match self.groups.remove(client) {
                Some(g) => HistoryGroupResult { changed: self.history.group_keys(&g.user, &g.id), label: Some(g.label) },
                None => HistoryGroupResult { label: None, changed: Vec::new() },
            }),
        };
        let entry = JournalEntry {
            seq,
            time: unix_time(),
            user: user.to_string(),
            origin: origin.to_string(),
            method: method.to_string(),
            params: params.unwrap_or(Value::Null),
            context,
            changes: Vec::new(),
            reverts: None,
            error: result.as_ref().err().map(|e| e.message.clone()),
        };
        self.journal_push(entry, origin);
        result
    }

    /// Set doc keys to the given values (`null`: absent, or the default for
    /// params and steps), in an order that keeps the graph valid: channels
    /// and instruments are created first, then order, routes, params, and
    /// steps are restored, then instruments and channels are removed. Every
    /// limit is checked before anything changes, so an error means nothing
    /// changed. Returns keys that could not be set (e.g. a channel that still
    /// has other sources is not removed).
    fn apply_sets(&mut self, sets: &[(String, Value)], origin: &str) -> Result<Vec<String>, RpcError> {
        let mut channels: Vec<(u32, Option<String>)> = Vec::new();
        // Channels that come back as returns, and every channel whose
        // `return:` key the sets name (true or null).
        let mut returns: Vec<u32> = Vec::new();
        let mut kinds_named: Vec<u32> = Vec::new();
        let mut instruments: Vec<(String, Option<(InstrumentType, String)>)> = Vec::new();
        let mut order: Option<Vec<u32>> = None;
        let mut routes: Vec<(String, Option<u32>)> = Vec::new();
        let mut params: Vec<(String, Option<f64>)> = Vec::new();
        let mut clip_sets = ClipSets::default();
        let mut device_sets = DeviceSets::default();
        let mut sample_sets: Vec<(String, u32, Value)> = Vec::new();
        let mut seats: Vec<(String, SeatConfig)> = Vec::new();
        let mut skipped = Vec::new();
        for (key, v) in sets {
            let Some((kind, rest)) = key.split_once(':') else { continue };
            let parsed = match kind {
                "channel" => rest.parse().ok().map(|n| channels.push((n, v.as_str().map(String::from)))),
                // A channel's kind cannot change, so only a channel that
                // comes back needs it.
                "return" => rest.parse().ok().map(|n| {
                    kinds_named.push(n);
                    if v.as_bool() == Some(true) {
                        returns.push(n)
                    }
                }),
                "instrument" => {
                    let inst = v.get("type").and_then(Value::as_str).and_then(InstrumentType::parse);
                    let name = v.get("name").and_then(Value::as_str).unwrap_or(rest).to_string();
                    match (v.is_null(), inst) {
                        (true, _) => Some(instruments.push((rest.to_string(), None))),
                        (false, Some(k)) => Some(instruments.push((rest.to_string(), Some((k, name))))),
                        (false, None) => None,
                    }
                }
                "channels" => serde_json::from_value(v.clone()).ok().map(|o| order = Some(o)),
                "route" => Some(routes.push((rest.to_string(), v.as_u64().map(|n| n as u32)))),
                "param" => Some(params.push((rest.to_string(), v.as_f64()))),
                "clip" | "event" | "selected" | "place" | "launched" | "lane" => clip_sets.parse(kind, rest, v),
                "device" | "chain" | "mod" => device_sets.parse(kind, rest, v),
                "sample" => rest.rsplit_once('.').and_then(|(id, pad)| {
                    let pad = pad.parse().ok()?;
                    sample_sets.push((id.to_string(), pad, v.clone()));
                    Some(())
                }),
                "seat" => match v {
                    Value::Null => Some(seats.push((rest.to_string(), SeatConfig::default()))),
                    v => serde_json::from_value(v.clone()).ok().map(|c| seats.push((rest.to_string(), c))),
                },
                _ => None,
            };
            if parsed.is_none() {
                skipped.push(key.clone());
            }
        }

        // Nothing that belongs to an instrument being removed needs restoring.
        let removing: Vec<String> = instruments
            .iter()
            .filter(|(id, v)| v.is_none() && self.instruments.iter().any(|i| &i.id == id))
            .map(|(id, _)| id.clone())
            .collect();
        let removing_devices: Vec<&String> = device_sets.devices.iter().filter(|(_, v)| v.is_none()).map(|(id, _)| id).collect();
        let owned = |key: &str| {
            removing.iter().chain(removing_devices.iter().copied()).any(|id| key == id || key.starts_with(&format!("{id}.")))
        };
        routes.retain(|(s, _)| !owned(s));
        params.retain(|(p, _)| !owned(p));
        clip_sets.retain_not(&removing);
        let adding: Vec<&(String, Option<(InstrumentType, String)>)> = instruments
            .iter()
            .filter(|(id, v)| v.is_some() && !self.instruments.iter().any(|i| &i.id == id))
            .collect();
        let free = self.slot_used.iter().filter(|u| !**u).count();
        if adding.len() > free {
            return Err(RpcError::failed(format!("at most {MAX_INSTRUMENTS} instruments")));
        }
        // Each instrument it makes has a clip, and so does each clip it
        // brings back.
        let new_clips = clip_sets
            .clips
            .iter()
            .filter(|((id, n), v)| v.is_some() && !self.tracks.get(id).is_some_and(|t| t.clips.contains_key(n)))
            .count();
        if adding.len() + new_clips > self.free_clips() {
            return Err(RpcError::failed(format!("at most {MAX_CLIPS} clips in a project")));
        }
        // Channels it removes take their inserts; devices it makes may be
        // torn down again (`apply_device_sets`).
        let channel_inserts: usize =
            channels.iter().filter(|(_, v)| v.is_none()).map(|(n, _)| self.inserts_on(*n)).sum();
        let made_devices = device_sets.devices.iter().filter(|(_, v)| v.is_some()).count();
        let teardowns = removing.len() + removing_devices.len() + channel_inserts + made_devices;
        if self.in_flight + teardowns > RETURN_CAPACITY {
            return Err(RpcError::failed(format!(
                "{} removed instruments or devices are still waiting to be returned by the audio engine",
                self.in_flight
            )));
        }
        let new_channels = channels.iter().filter(|(n, v)| v.is_some() && !self.channels.iter().any(|c| c.n == *n));
        if self.channels.len() + new_channels.count() > MAX_CHANNELS {
            return Err(RpcError::failed(format!("at most {MAX_CHANNELS} channels")));
        }
        self.ensure_room(
            adding.len() * ADD_COMMANDS
                + removing.len() * (1 + MAX_OUTPUTS)
                + channels.len()
                + routes.len()
                + params.len()
                + clip_sets.commands()
                + device_sets.devices.len() * ADD_COMMANDS
                + (channel_inserts + made_devices) * 2
                // Routes it adds or removes, and those a removal prunes.
                + if device_sets.routes.is_empty() { 0 } else { MAX_MOD_ROUTES }
                + self.route_commands()
                + device_sets.chains.len() * 2,
        )?;

        let mut graph = false;
        let mut reused: Vec<u32> = Vec::new();
        for (n, name) in &channels {
            let Some(name) = name else { continue };
            // A channel number someone reused for the other kind since: it
            // keeps its kind, and the undo says so.
            let want = if returns.contains(n) { ChannelKind::Return } else { ChannelKind::Track };
            if kinds_named.contains(n) && self.channels.iter().any(|c| c.n == *n && c.kind != want) {
                skipped.push(format!("channel:{n}"));
                reused.push(*n);
                continue;
            }
            match self.channels.iter_mut().find(|c| c.n == *n) {
                Some(c) => c.name = name.clone(),
                None => {
                    let kind = if returns.contains(n) { ChannelKind::Return } else { ChannelKind::Track };
                    self.activate_channel(ChannelInfo { n: *n, name: name.clone(), kind });
                }
            }
            graph = true;
        }
        let mut added = Vec::new();
        // Instruments whose id a device took since: they (and their
        // parameters) cannot come back.
        let mut blocked: Vec<String> = Vec::new();
        for (id, v) in &instruments {
            let Some((kind, name)) = v else { continue };
            if self.devices.iter().any(|d| &d.id == id) {
                skipped.push(format!("instrument:{id}"));
                blocked.push(id.clone());
                continue;
            }
            if let Some(i) = self.instruments.iter_mut().find(|i| &i.id == id) {
                i.name = name.clone();
                i.outputs = instrument::outputs(i.kind, id, name);
            } else {
                let slot = self.slot_used.iter().position(|u| !u).unwrap() as u8;
                self.add_instrument_unchecked(id, *kind, name, slot);
                added.push(id.clone());
            }
            graph = true;
        }
        if let Some(order) = order {
            let mut rest = std::mem::take(&mut self.channels);
            for n in order {
                if let Some(pos) = rest.iter().position(|c| c.n == n) {
                    self.channels.push(rest.remove(pos));
                }
            }
            self.channels.extend(rest);
            graph = true;
        }
        if graph {
            self.rebuild_params();
            for id in &added {
                self.push_instrument_params(id);
            }
        }
        // Devices after channels (their chains need them), before the
        // parameters (theirs among them).
        let route_sets = std::mem::take(&mut device_sets.routes);
        let device_change = !device_sets.devices.is_empty() || !device_sets.chains.is_empty();
        skipped.extend(self.apply_device_sets(device_sets));
        graph |= device_change;
        for (source, n) in routes {
            match (self.find_source(&source), n) {
                (Some((id, o)), Some(n)) if self.channels.iter().any(|c| c.n == n && c.kind == ChannelKind::Track) => {
                    self.set_route_unchecked(&id, o, Some(n))
                }
                (Some((id, o)), None) => self.set_route_unchecked(&id, o, None),
                _ => {
                    skipped.push(format!("route:{source}"));
                    continue;
                }
            }
            graph = true;
        }
        for (path, v) in params {
            // A channel number reused for the other kind keeps its own
            // parameters.
            let reused_channel = reused.iter().any(|n| path.starts_with(&format!("mixer.{n}.")));
            if reused_channel || blocked.iter().any(|id| path.starts_with(&format!("{id}."))) {
                skipped.push(format!("param:{path}"));
                continue;
            }
            match self.index.get(&path) {
                Some(&i) => {
                    let value = v.unwrap_or(self.params[i].info.default);
                    if self.set_param(&path, value, origin).is_err() {
                        skipped.push(format!("param:{path}"));
                    }
                }
                None => skipped.push(format!("param:{path}")),
            }
        }
        skipped.extend(self.apply_clip_sets(clip_sets, &added, origin));
        sample_sets.retain(|(id, _, _)| !removing.contains(id));
        if !sample_sets.is_empty() {
            self.ensure_room(sample_sets.len())?;
            skipped.extend(self.apply_sample_sets(sample_sets, origin));
        }
        if !route_sets.is_empty() {
            skipped.extend(self.apply_route_sets(route_sets));
            graph = true;
        }
        if !seats.is_empty() {
            for (name, config) in seats {
                // A session-only seat of the same name is someone else's:
                // it does not become a saved seat.
                if self.seats.get(&name).is_some_and(|s| !s.saved) {
                    skipped.push(format!("seat:{name}"));
                    continue;
                }
                let seat = self.seats.entry(name).or_insert(SeatState {
                    config: SeatConfig::default(),
                    saved: true,
                    learning: None,
                });
                let (focus, knob_page) = (seat.config.focus.take(), seat.config.knob_page.take());
                seat.config = SeatConfig { focus, knob_page, ..config };
            }
            self.seats_changed(origin, true);
        }
        for id in &removing {
            if let Some(pos) = self.instruments.iter().position(|i| &i.id == id) {
                self.teardown_instrument(pos, origin);
                graph = true;
            }
        }
        for (n, name) in &channels {
            if name.is_some() || !self.channels.iter().any(|c| c.n == *n) {
                continue;
            }
            // Someone routed to it or put an effect on it since: it stays.
            if self.routes.values().any(|c| c == n) || self.inserts_on(*n) > 0 {
                skipped.push(format!("channel:{n}"));
            } else {
                self.remove_channel_unchecked(*n, origin);
                graph = true;
            }
        }
        if graph {
            self.graph_changed(origin);
            self.refresh_controller(origin, true);
        }
        Ok(skipped)
    }

    // ---- dispatch ----------------------------------------------------------

    /// Handle a request and journal it. Connection-level methods (hello,
    /// subscribe, render) are handled by the server before reaching here.
    /// `origin` names the client in events; `client` identifies this
    /// connection (`conn:<id>`) and holds the notes it starts; `user` owns
    /// the change in the undo history (None: the host user).
    pub fn handle(&mut self, req: Request, origin: &str, client: &str, user: Option<&str>) -> RpcResult {
        // Preview mode (RFC 0015): this daemon's clients' edits are held.
        match self.preview_route(&req, client) {
            preview::PreviewRoute::Pass => {}
            preview::PreviewRoute::Hold => {
                let user = user.map(str::to_string).unwrap_or_else(|| self.host_user.clone());
                return self.preview_edit(req, origin, client, &user);
            }
            preview::PreviewRoute::Refuse(why) => return Err(RpcError::failed(why)),
        }
        // A bridge's edits are the authority's to make (the server sends
        // them there); this stops the rest, e.g. MIDI that edits.
        if self.replica.role == Role::Bridge {
            match self.bridge_route(&req, client) {
                replica::Route::Local => {}
                replica::Route::Predict => {
                    let user = user.map(str::to_string).unwrap_or_else(|| self.host_user.clone());
                    return self.replica_predict(req, origin, client, &user, None);
                }
                replica::Route::Refuse(why) => return Err(RpcError::failed(why)),
                replica::Route::Forward | replica::Route::Upload => {
                    return Err(RpcError::failed("this daemon is a bridge in a jam: its authority makes this change"));
                }
            }
        }
        let user = user.unwrap_or(&self.host_user).to_string();
        let acting = self.acting.replace(user.clone());
        let result = self.handle_as(req, origin, client, user);
        self.acting = acting;
        result
    }

    fn handle_as(&mut self, req: Request, origin: &str, client: &str, user: String) -> RpcResult {
        match &req {
            // An undo or redo on a connection with an open group ends the
            // group first, so undo takes back the whole group.
            Request::HistoryUndo(_) | Request::HistoryRedo(_) => {
                if self.groups.contains_key(client) {
                    self.history_group(Request::HistoryGroupEnd(Empty {}), origin, client, &user)?;
                }
                let redo = matches!(req, Request::HistoryRedo(_));
                return ok(self.history_step(&user, origin, client, redo)?);
            }
            Request::HistoryGet(_) => {
                let mut info = self.history.info(&user);
                info.group = self.groups.get(client).map(|g| g.label.clone());
                return ok(info);
            }
            Request::HistoryGroupBegin(_) | Request::HistoryGroupEnd(_) => {
                return ok(self.history_group(req, origin, client, &user)?);
            }
            Request::JournalGet(p) => return ok(JournalGetResult { entries: self.journal.get(p) }),
            Request::JournalExport(_) => return ok(self.journal_export()?),
            _ => {}
        }
        let inert = matches!(&req, Request::MidiInput(p) if self.input_effect(p, client) == InputEffect::None);
        if read_only(&req) || inert {
            return self.dispatch(req, origin, client, &user);
        }
        // A transport request that ends or restarts a take writes it first,
        // as its own entry before the request's. An invalid one changes
        // nothing (it fails, journaled, below).
        if !matches!(&req, Request::TransportRecord(p) if RecordSettings::default().update(p).is_err()) {
            self.settle_take(&req, origin, client);
        }
        // A layout is journaled with the ports it applies (see
        // `SeatApplyLayoutParams`).
        let mut failed: Option<RpcError> = None;
        let req = match req {
            Request::SeatApplyLayout(mut p) if p.model.is_none() => {
                if let Some((model, ports)) = self.layout_ports(&p.device) {
                    (p.model, p.ports) = (Some(model), ports);
                }
                Request::SeatApplyLayout(p)
            }
            // A load of an upload is journaled as the load of the file it
            // was stored as, so the journal holds no audio and a replay
            // needs no upload.
            Request::SamplerLoad(mut p) if p.upload.is_some() && p.path.is_none() => {
                match self.uploaded(p.upload.as_deref().unwrap_or_default()) {
                    Ok(path) => (p.path, p.upload) = (Some(path.to_string_lossy().into_owned()), None),
                    Err(e) => failed = Some(e),
                }
                Request::SamplerLoad(p)
            }
            // A launch is journaled with the clip it resolves to, so a replay
            // launches the same clip whatever its focus (RFC 0009).
            Request::ClipLaunch(p) => Request::ClipLaunch(self.launch_resolved(p, client)),
            req => req,
        };
        let method = req.method();
        let params = serde_json::to_value(&req).ok().and_then(|mut v| v.get_mut("params").map(Value::take));
        let params = params.unwrap_or(Value::Null);
        // A project load or new replaces everything and starts a fresh history.
        let fresh = matches!(req, Request::ProjectNew(_) | Request::ProjectLoad(_) | Request::ProjectImport(_));
        let context = self.journal_context(client);
        let changes_doc = !fresh && self.changes_doc(&req, client);
        // In preview, the request runs on the shared state (RFC 0015).
        let shared = changes_doc && self.preview_shared_in();
        let before = changes_doc.then(|| self.doc());
        // Taken first, so a segment this request starts begins after it.
        let seq = self.journal.next_seq();
        self.in_request = before.is_some();
        // A new project: a preview of the old one ends with it (RFC 0015),
        // or stays if the request fails.
        let previewed = if fresh { self.preview.take() } else { None };
        let result = match failed {
            Some(e) => Err(e),
            None => self.dispatch(req, origin, client, &user),
        };
        self.in_request = false;
        let mut changes = before.map(|b| journal::diff(&b, &self.doc())).unwrap_or_default();
        // In preview, another player's change to a held key: its shared
        // value is what changed (the held one keeps showing).
        self.preview_absorb(&mut changes, &user, origin);
        if shared {
            self.preview_shared_out();
        }
        if let Some(p) = previewed {
            self.preview = Some(p);
            if result.is_ok() {
                self.preview_drop(origin);
            }
        }
        if fresh && result.is_ok() {
            for u in self.history.clear() {
                self.emit_history(&u, origin);
            }
        } else if !changes.is_empty() {
            let was = self.history.summary(&user);
            let group = Self::group_of(&self.groups, client, &user);
            self.history.record(&user, seq, journal::label(method, &params, &changes), &changes, group);
            if self.history.summary(&user) != was {
                self.emit_history(&user, origin);
            }
        }
        let error = result.as_ref().err().map(|e| e.message.clone());
        let entry = JournalEntry {
            seq,
            time: unix_time(),
            user,
            origin: origin.to_string(),
            method: method.to_string(),
            params,
            context,
            changes,
            reverts: None,
            error,
        };
        self.journal_push(entry, origin);
        result
    }

    /// A launch with the clip it resolves to for `client` (its focus).
    pub(super) fn launch_resolved(&self, mut p: ClipLaunchParams, client: &str) -> ClipLaunchParams {
        if let Ok(id) = self.clip_target(p.instrument.as_deref(), client)
            && let Ok(n) = self.clip_id(&id, p.clip)
        {
            (p.instrument, p.clip) = (Some(id), Some(n));
        }
        p
    }

    /// Journal a change the daemon makes on a user's behalf outside a
    /// request (a recorded take), as one undo step. Inside a journaled
    /// request the change is part of the request's entry instead.
    fn journaled<T>(
        &mut self,
        user: &str,
        client: &str,
        origin: &str,
        method: &str,
        params: Value,
        f: impl FnOnce(&mut Self) -> Result<T, RpcError>,
    ) -> Result<T, RpcError> {
        if self.in_request {
            return f(self);
        }
        let context = self.journal_context(client);
        let shared = self.preview_shared_in();
        let before = self.doc();
        let result = f(self);
        let mut changes = journal::diff(&before, &self.doc());
        self.preview_absorb(&mut changes, user, origin);
        if shared {
            self.preview_shared_out();
        }
        let seq = self.journal.next_seq();
        if !changes.is_empty() {
            let was = self.history.summary(user);
            let group = Self::group_of(&self.groups, client, user);
            self.history.record(user, seq, journal::label(method, &params, &changes), &changes, group);
            if self.history.summary(user) != was {
                self.emit_history(user, origin);
            }
        }
        let entry = JournalEntry {
            seq,
            time: unix_time(),
            user: user.to_string(),
            origin: origin.to_string(),
            method: method.to_string(),
            params,
            context,
            changes,
            reverts: None,
            error: result.as_ref().err().map(|e| e.message.clone()),
        };
        self.journal_push(entry, origin);
        result
    }

    fn dispatch(&mut self, req: Request, origin: &str, client: &str, user: &str) -> RpcResult {
        let drum = |c: &Self, id: &Option<String>| c.resolve(id.as_deref(), InstrumentType::Tr808);
        let req = match self.handle_seat(req, origin, client) {
            Ok(r) => return r,
            Err(req) => req,
        };
        let req = match self.handle_clip(req, origin, client) {
            Ok(r) => return r,
            Err(req) => req,
        };
        let req = match self.handle_song(req, origin, client) {
            Ok(r) => return r,
            Err(req) => req,
        };
        let req = match self.handle_step(req, origin, client) {
            Ok(r) => return r,
            Err(req) => req,
        };
        let req = match self.handle_device(req, origin) {
            Ok(r) => return r,
            Err(req) => req,
        };
        let req = match self.handle_sampler(req, origin) {
            Ok(r) => return r,
            Err(req) => req,
        };
        match req {
            Request::StateGet(_) => ok(self.snapshot()),
            Request::ParamList(p) => {
                let params = self
                    .params
                    .iter()
                    .map(|e| &e.info)
                    .filter(|i| p.prefix.as_ref().is_none_or(|pre| i.path.starts_with(pre.as_str())))
                    .cloned()
                    .collect();
                ok(ParamListResult { params })
            }
            Request::ParamGet(p) => {
                let id = self.param_id(&p.path)?;
                let moving = self.moving.get(&p.path).copied();
                ok(ParamValue { path: p.path, value: self.params[id].value, moving })
            }
            // A knob being turned: performance in a jam (`perf_event`).
            // (Not the tempo: an edit, timed by the authority.)
            Request::ParamSet(p) if p.gesture == Some(true) && p.path != "transport.tempo" => {
                let ev = PerfEvent {
                    t: None,
                    user: None,
                    seat: None,
                    device: Some(origin.to_string()),
                    kind: PerfKind::Param,
                    data: PerfData { path: Some(p.path.clone()), value: Some(p.value), ..Default::default() },
                };
                self.perf_event(ev, origin, client, Some(user))?;
                let id = self.param_id(&p.path)?;
                let moving = self.moving.get(&p.path).copied();
                ok(ParamValue { path: p.path, value: self.params[id].value, moving })
            }
            Request::ParamSet(p) => ok(self.set_param_by_hand(&p.path, p.value, origin)?),
            Request::TransportPlay(_) => ok(self.play(origin)),
            Request::TransportStop(_) => ok(self.stop(origin)),
            Request::TransportRecord(p) => ok(self.transport_record(p, origin, client, user)?),
            Request::Batch(p) => {
                let mut results = Vec::new();
                for (i, v) in p.requests.into_iter().enumerate() {
                    let method = v.get("method").and_then(Value::as_str).unwrap_or_default().to_string();
                    let req = parse_request(&method, v.get("params").cloned())
                        .map_err(|e| RpcError::invalid(format!("batch request {}: {e}", i + 1)))?;
                    if !batchable(&req) {
                        return Err(RpcError::invalid(format!("batch request {}: '{method}' cannot be in a batch", i + 1)));
                    }
                    let r = self.dispatch(req, origin, client, user);
                    results.push(r.map_err(|e| RpcError { message: format!("batch request {} ({method}): {}", i + 1, e.message), ..e })?);
                }
                ok(BatchResult { results })
            }
            Request::InstrumentTypes(_) => ok(self.instrument_types()),
            Request::InstrumentList(_) => ok(InstrumentListResult { instruments: self.graph().instruments }),
            Request::InstrumentAdd(p) => ok(self.instrument_add(p, origin)?),
            Request::InstrumentRemove(p) => ok(self.instrument_remove(p, origin)?),
            Request::ChannelAdd(p) => ok(self.channel_add(p.name, p.kind, origin)?),
            Request::ChannelRemove(p) => ok(self.channel_remove(p.n, origin)?),
            Request::ChannelRename(p) => ok(self.channel_rename(p.n, p.name, origin)?),
            Request::ChannelMove(p) => ok(self.channel_move(p, origin)?),
            Request::RouteSet(p) => ok(self.route_set(p, origin)?),
            Request::PatternGet(p) => {
                let id = drum(self, &p.instrument)?;
                ok(self.pattern_result(&id, p.voice))
            }
            Request::PatternSet(p) => {
                let id = drum(self, &p.instrument)?;
                ok(self.set_track(&id, p.voice, &p.steps, origin)?)
            }
            Request::PatternSetStep(p) => {
                let id = drum(self, &p.instrument)?;
                ok(self.set_step(&id, p.voice, p.step, p.level, origin)?)
            }
            Request::PatternToggleStep(p) => {
                let id = drum(self, &p.instrument)?;
                Self::check_step(p.step)?;
                let cur = self.drums(&id)[p.voice.index()][p.step as usize];
                let next = if cur == STEP_OFF { STEP_ON } else { STEP_OFF };
                ok(self.set_step(&id, p.voice, p.step, next, origin)?)
            }
            Request::PatternClear(p) => {
                let id = drum(self, &p.instrument)?;
                for v in Voice::ALL {
                    if p.voice.is_none_or(|x| x == v) {
                        self.set_track(&id, v, &[], origin)?;
                    }
                }
                ok(self.pattern_result(&id, p.voice))
            }
            Request::PatternGetNotes(p) => {
                let id = self.resolve(p.instrument.as_deref(), InstrumentType::Tb303)?;
                ok(self.notes_result(&id))
            }
            Request::PatternSetNotes(p) => {
                let id = self.resolve(p.instrument.as_deref(), InstrumentType::Tb303)?;
                ok(self.set_notes(&id, &p.steps, origin)?)
            }
            Request::PatternSetNote(p) => {
                let id = self.resolve(p.instrument.as_deref(), InstrumentType::Tb303)?;
                Self::check_step(p.step)?;
                let mut steps = self.notes_result(&id).steps;
                steps[p.step as usize] = p.note;
                ok(self.set_notes(&id, &steps, origin)?)
            }
            Request::VoiceTrigger(p) => {
                let velocity = p.velocity.unwrap_or(1.0).clamp(0.0, 1.0);
                let (id, note) = match (p.voice, p.note) {
                    (Some(voice), None) => {
                        // The focus if it is a drum machine, else the first one.
                        let focus = self.client_seat(client).or(Some(self.host_seat.clone()));
                        let id = match (&p.instrument, focus.and_then(|s| self.drum_focus(&s))) {
                            (None, Some(f)) => f,
                            _ => drum(self, &p.instrument)?,
                        };
                        (id, voice.gm_note())
                    }
                    (None, Some(note)) => {
                        if note > 127 {
                            return Err(RpcError::invalid("note must be 0..127"));
                        }
                        let id = match &p.instrument {
                            Some(id) => self.find_instrument(id)?.id.clone(),
                            None => self.default_instrument(client)?,
                        };
                        (id, note)
                    }
                    _ => return Err(RpcError::invalid("pass exactly one of `voice` (drums) or `note` (notes)")),
                };
                let slot = self.slot(&id)?;
                self.ensure_room(1)?;
                self.send(Command::NoteOn { slot, note, velocity, gate: true });
                ok(Empty {})
            }
            Request::VoiceNoteOn(p) => {
                self.note_on(p.instrument.as_deref(), p.note, p.velocity.unwrap_or(1.0), client)?;
                ok(Empty {})
            }
            Request::VoiceNoteOff(p) => {
                self.note_off(p.instrument.as_deref(), p.note, client)?;
                ok(Empty {})
            }
            Request::ControllerGet(_) => ok(self.controller_state()),
            Request::ControllerPress(p) => {
                let seat = self.host_seat.clone();
                match p.pressed {
                    Some(pressed) => self.controller_pad(&seat, p.row, p.col, pressed, origin)?,
                    None => {
                        self.controller_pad(&seat, p.row, p.col, true, origin)?;
                        self.controller_pad(&seat, p.row, p.col, false, origin)?;
                    }
                }
                ok(self.controller_state())
            }
            Request::ControllerKnob(p) => {
                if p.index as usize >= crate::controller::GRID {
                    return Err(RpcError::invalid("knob index must be 0..7"));
                }
                let seat = self.host_seat.clone();
                self.page_knob(&seat, p.index as usize, p.value, None, origin)?;
                ok(self.controller_state())
            }
            Request::ControllerSetMode(p) => ok(self.controller_mode(p, origin)?),
            Request::MidiPorts(_) => ok(self.midi_ports()),
            Request::MidiConnect(p) => ok(self.midi_connect(p, origin)?),
            Request::MidiDisconnect(p) => ok(self.midi_disconnect(&p.input, origin)?),
            Request::MidiRename(p) => ok(self.midi_rename(p, origin)?),
            Request::MidiSetSeat(p) => ok(self.midi_set_seat(p.seat, origin)?),
            Request::MidiInput(p) => {
                self.midi_input(p, origin, client)?;
                ok(Empty {})
            }
            Request::MidiModels(_) => ok(MidiModelsResult { models: crate::models::all().to_vec() }),
            Request::ProjectNew(_) => ok(self.project_new(origin)?),
            Request::ProjectSave(p) => ok(self.project_save(p.path, origin)?),
            Request::ProjectLoad(p) => ok(self.project_load(&p.path, origin)?),
            Request::ProjectImport(p) => ok(self.project_import(&p.file, origin)?),
            Request::ProjectList(_) => ok(self.project_list()),
            Request::EngineStatus(_) => ok(self.audio.clone()),
            Request::Hello(_)
            | Request::EventsSubscribe(_)
            | Request::EventsUnsubscribe(_)
            | Request::RenderOffline(_)
            | Request::SampleAnalyze(_)
            | Request::DaemonInfo(_)
            | Request::DaemonShutdown(_)
            | Request::ReplicaStatus(_)
            | Request::ReplicaJoin(_)
            | Request::ReplicaLeave(_)
            | Request::ReplicaResync(_)
            | Request::ReplicaHold(_)
            | Request::ReplicaFollow(_)
            | Request::ReplicaSubmit(_)
            | Request::ReplicaPing(_)
            | Request::SessionPeers(_) => Err(RpcError::failed("handled by connection")),
            Request::ClockPing(p) => ok(self.clock_info(p.sent, self.timing.clock.now())),
            Request::PerfEvent(p) => ok(self.perf_event(p, origin, client, Some(user))?),
            Request::JamDelay(p) => ok(self.set_jam_delay(p.ms)?),
            Request::PreviewBegin(_) => ok(self.preview_begin(user, origin)?),
            Request::PreviewStatus(_) => ok(self.preview_info()),
            Request::PreviewCancel(_) => ok(self.preview_cancel(origin)?),
            // (A bridge's send is the server's: it waits for its op.)
            Request::PreviewCommit(_) => ok(self.preview_commit_here(origin, client, user)?),
            Request::PreviewApply(p) => ok(self.preview_apply(p, origin)?),
            Request::HistoryUndo(_)
            | Request::HistoryRedo(_)
            | Request::HistoryGet(_)
            | Request::HistoryGroupBegin(_)
            | Request::HistoryGroupEnd(_)
            | Request::JournalGet(_)
            | Request::JournalExport(_) => {
                Err(RpcError::failed("handled by Core::handle"))
            }
            Request::SeatList(_)
            | Request::SeatClaim(_)
            | Request::SeatCreate(_)
            | Request::SeatLeave(_)
            | Request::SeatRemove(_)
            | Request::SeatFocus(_)
            | Request::SeatPage(_)
            | Request::SeatBind(_)
            | Request::SeatUnbind(_)
            | Request::SeatMapCc(_)
            | Request::SeatUnmapCc(_)
            | Request::SeatLearnCc(_)
            | Request::SeatFollowKnobs(_)
            | Request::SeatApplyLayout(_) => unreachable!("handled by handle_seat"),
            Request::SongGet(_)
            | Request::SongPlace(_)
            | Request::SongRemove(_)
            | Request::SongMove(_)
            | Request::SongBack(_)
            | Request::TransportLocate(_) => unreachable!("handled by handle_song"),
            Request::StepGet(_) | Request::StepSet(_) => unreachable!("handled by handle_step"),
            Request::DeviceTypes(_)
            | Request::DeviceList(_)
            | Request::DeviceAdd(_)
            | Request::DeviceRemove(_)
            | Request::DeviceMove(_)
            | Request::ModRoute(_)
            | Request::ModUnroute(_) => unreachable!("handled by handle_device"),
            Request::SamplerGet(_)
            | Request::SamplerLoad(_)
            | Request::SampleUpload(_)
            | Request::BlobGet(_)
            | Request::SampleInfo(_)
            | Request::SamplePeaks(_)
            | Request::SamplePlay(_)
            | Request::SampleStop(_)
            | Request::SamplerClear(_) => {
                unreachable!("handled by handle_sampler")
            }
            Request::ClipNew(_)
            | Request::ClipDuplicate(_)
            | Request::ClipRename(_)
            | Request::ClipDelete(_)
            | Request::ClipSelect(_)
            | Request::ClipLaunch(_)
            | Request::ClipGet(_)
            | Request::ClipSet(_)
            | Request::ClipAdd(_)
            | Request::ClipRemove(_)
            | Request::ClipUpdate(_)
            | Request::ClipLength(_)
            | Request::ClipClear(_)
            | Request::ClipQuantize(_)
            | Request::ClipLaneSet(_)
            | Request::ClipLaneRemove(_) => unreachable!("handled by handle_clip"),
        }
    }
}

/// Requests a `batch` can hold (`Method::batchable`), except a sampler
/// load of an upload: `handle` journals that as the load of the stored
/// file, and a batch's requests do not go through `handle`.
fn batchable(req: &Request) -> bool {
    req.kind().batchable() && !matches!(req, Request::SamplerLoad(p) if p.upload.is_some())
}

/// Requests that cannot change state, so are not journaled
/// (`Method::read_only`).
fn read_only(req: &Request) -> bool {
    req.kind().read_only()
}

impl Core {
    /// Whether a journaled request can change the doc (`Core::doc`). Those
    /// that cannot (performance, transport, connections) skip building it
    /// twice, which matters for a stream of notes from a keyboard.
    fn changes_doc(&self, req: &Request, client: &str) -> bool {
        match req {
            // Notes only play; mapped CCs set parameters, and a Block's pads
            // and knobs edit steps and parameters.
            Request::MidiInput(p) => self.input_effect(p, client) == InputEffect::Edits,
            _ => !matches!(
                req,
                Request::TransportPlay(_)
                    | Request::TransportStop(_)
                    | Request::TransportRecord(_)
                    | Request::TransportLocate(_)
                    // Launching is saved but not undone (RFC 0009).
                    | Request::ClipLaunch(_)
                    | Request::SongBack(_)
                    | Request::VoiceTrigger(_)
                    | Request::VoiceNoteOn(_)
                    | Request::VoiceNoteOff(_)
                    | Request::ControllerSetMode(_)
                    | Request::MidiConnect(_)
                    | Request::MidiDisconnect(_)
                    | Request::MidiRename(_)
                    | Request::MidiSetSeat(_)
                    | Request::SeatClaim(_)
                    | Request::SeatLeave(_)
                    | Request::ProjectSave(_)
            ),
        }
    }
}

fn unix_time() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// Trim a display name; an empty one is an error.
fn check_name(name: Option<String>) -> Result<Option<String>, RpcError> {
    match name {
        Some(n) if n.trim().is_empty() => Err(RpcError::invalid("name must not be empty")),
        Some(n) => Ok(Some(n.trim().to_string())),
        None => Ok(None),
    }
}

/// A new project: one `tr808` (`drums`) on channel 1, "Drums", with its
/// first clip launched, so play loops it (RFC 0009).
fn default_project() -> ProjectFile {
    let drums = ProjectTrack {
        selected: 1,
        clips: BTreeMap::from([(1, ProjectClip::default())]),
        arrangement: Vec::new(),
        launched: Some(1),
    };
    ProjectFile {
        format_version: PROJECT_FORMAT_VERSION,
        instruments: vec![ProjectInstrument { id: "drums".into(), kind: InstrumentType::Tr808, name: "Drums".into() }],
        channels: vec![ChannelInfo { n: 1, name: "Drums".into(), kind: ChannelKind::Track }],
        routes: BTreeMap::from([("drums".to_string(), 1)]),
        devices: Vec::new(),
        mod_routes: Vec::new(),
        samples: BTreeMap::new(),
        params: BTreeMap::new(),
        tracks: BTreeMap::from([("drums".to_string(), drums)]),
        controller: ProjectController { follow: true },
        seats: BTreeMap::new(),
    }
}

/// Check a device model's layout as a seat config (the models' test).
#[cfg(test)]
pub fn check_layout(c: &SeatConfig) -> Result<(), RpcError> {
    check_seat_config(c)
}

/// Used by tests and the server for a JSON error body.
pub fn error_json(code: i32, message: &str) -> Value {
    json!({ "code": code, "message": message })
}
