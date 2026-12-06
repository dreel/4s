//! Jamming, phase 2 (RFC 0014): an authority and its bridges.
//!
//! Every daemon is the authority of its own project until it joins
//! another (`replica.join`); then it is a bridge. The authority sends each
//! journal entry to its bridges as a `replica_op`: the keys it changed in
//! the replicated state (`replica_doc`: the undo doc, the metronome, and
//! the transport). Bridges set those keys (as undo does); they never run
//! the request. A bridge's own clients' edits go to the authority
//! (`replica.submit`, see `crates/daemon/src/link.rs`) and come back as
//! ops: correct, but as slow as the round trip (structural ones still are).
//!
//! Phase 4: an edit a bridge can predict (`Route::Predict`: set-like
//! ops, and its own MIDI and controller input) runs here first, against
//! the state it shows, and goes up as the absolute request it amounts to
//! (a toggle as a set). Its keys stay in the bridge's overlay until the
//! authority's op for it arrives (or its answer, if it made no op); the
//! bridge keeps the authority's state apart (`confirmed`), and shows that
//! again for keys no later edit of its own still holds. Where the two
//! differ it rolls back, journaled (`replica.rollback`) and as an event.
//!
//! Every 2 s the authority sends the hash of the replicated state at its
//! last op (`replica_hash`). Bridges keep the hashes they had at their
//! recent ops, so the check works however busy the jam is; a mismatch, or a
//! gap in the ops, makes the bridge follow again for a snapshot.

use super::*;
use std::collections::{HashSet, VecDeque};

/// Ops an authority keeps for bridges that reconnect.
const OPS_KEPT: usize = 4096;
/// Answers to bridge requests kept, so a request sent again runs once.
const DONE_KEPT: usize = 1024;
/// Hashes a bridge keeps of its recent ops, to check the authority's.
const HASHES_KEPT: usize = 256;
/// Snapshots in a row that still disagree before a bridge stops taking
/// more until the next op.
const MISMATCHES_TRIED: u32 = 3;

pub(crate) struct Replica {
    pub role: Role,
    /// This authority's run: ops from another do not follow on.
    epoch: String,
    /// Bridges have followed: every journal entry is diffed and sent.
    pub replicating: bool,
    /// The replicated state as of the last op sent.
    sent: Doc,
    /// The last op's seq: sent (authority) or applied (bridge).
    seq: u64,
    ops: VecDeque<ReplicaOp>,
    /// The op id of the bridge request being handled.
    current_op: Option<String>,
    done: HashMap<String, ReplicaSubmitResult>,
    done_order: VecDeque<String>,
    /// A bridge: the epoch it follows, and its hash at each recent op.
    followed: Option<String>,
    hashes: VecDeque<(u64, String)>,
    checked: Option<(u64, bool)>,
    resyncs: u32,
    snapshots: u32,
    mismatches: u32,
    /// A bridge (phase 4): the authority's replicated state as its ops
    /// left it, without this bridge's own edits in flight; the hashes are
    /// of this.
    confirmed: Doc,
    /// Who last set each confirmed key: user and op seq.
    by: HashMap<String, (String, u64)>,
    /// This bridge's own edits it shows before the authority ordered them,
    /// oldest first.
    overlay: VecDeque<Predicted>,
    submitter: Option<crate::link::Submitter>,
    /// While input is predicted: the absolute requests it amounts to.
    capture: Option<Vec<Request>>,
    ids: u64,
    id_prefix: String,
    predicted: u64,
    rollbacks: u32,
    /// An authority: how many times the project was replaced this epoch
    /// (a new, loaded, or imported one). A bridge: the epoch and count of
    /// the project it last loaded (a preview of another ends, RFC 0015).
    project: u64,
    loaded: Option<(String, u64)>,
}

/// An edit a bridge shows before the authority ordered it.
struct Predicted {
    id: String,
    method: String,
    user: String,
    origin: String,
    /// The keys it changed here, and their values.
    sets: Vec<(String, Value)>,
    /// The authority's seq when it answered (the op is in by then).
    answer: Option<u64>,
}

impl Replica {
    pub fn new() -> Self {
        Self {
            role: Role::Authority,
            epoch: new_epoch(),
            replicating: false,
            sent: Doc::new(),
            seq: 0,
            ops: VecDeque::new(),
            current_op: None,
            done: HashMap::new(),
            done_order: VecDeque::new(),
            followed: None,
            hashes: VecDeque::new(),
            checked: None,
            resyncs: 0,
            snapshots: 0,
            mismatches: 0,
            confirmed: Doc::new(),
            by: HashMap::new(),
            overlay: VecDeque::new(),
            submitter: None,
            capture: None,
            ids: 0,
            id_prefix: String::new(),
            predicted: 0,
            rollbacks: 0,
            project: 0,
            loaded: None,
        }
    }
}

fn new_epoch() -> String {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    format!("{:x}-{:x}", std::process::id(), nanos)
}

/// The hash bridges and their authority compare: the replicated state,
/// samples too (each names its file's SHA-256, phase 5: a bridge's pad
/// waiting for its blob has the same value as the authority's).
fn hash_of(doc: &Doc) -> String {
    journal::digest(doc)
}

/// Where a bridge handles a request from one of its clients.
pub enum Route {
    /// Here: reads of the replicated state, this machine's MIDI and
    /// performance, saving a copy.
    Local,
    /// At the authority (`replica.submit`), answered when its op is here.
    Forward,
    /// Here first, then at the authority (phase 4): answered at once.
    Predict,
    /// A sampler load of a file here: its bytes go to the authority first
    /// (`sample.upload`, hash checked), then the load (phase 5).
    Upload,
    Refuse(String),
}

/// Edits whose result is a function of the state shown and the request:
/// a bridge shows them before the authority orders them. Toggles and
/// controller presses go up as the sets they amount to.
fn predictable(m: Method) -> bool {
    use Method::*;
    matches!(
        m,
        ParamSet
            | PatternSet
            | PatternSetStep
            | PatternToggleStep
            | PatternSetNote
            | PatternSetNotes
            | StepSet
            | ClipSet
            | ClipAdd
            | ClipRemove
            | ClipUpdate
            | ClipLaneSet
            | ClipLaneRemove
            | ClipLaunch
            | SongBack
            | ControllerPress
            | ControllerKnob
    )
}

/// Keys an edit shown first can hold (the transport and the jam's own
/// settings come only from the authority).
pub(super) fn overlaid(key: &str) -> bool {
    !(key.starts_with("transport:") || key.starts_with("jam:") || key == "param:transport.tempo")
}

/// Methods a bridge's client cannot have the authority run for it: the
/// connection's own, and the jam's.
pub fn connection_level(m: Method) -> bool {
    use Method::*;
    matches!(
        m,
        Hello
            | EventsSubscribe
            | EventsUnsubscribe
            | RenderOffline
            | SampleAnalyze
            | DaemonInfo
            | DaemonShutdown
            | ReplicaStatus
            | ReplicaJoin
            | ReplicaLeave
            | ReplicaResync
            | ReplicaHold
            | ReplicaFollow
            | ReplicaSubmit
            | ReplicaPing
            | SessionPeers
    )
}

impl Core {
    pub fn role(&self) -> Role {
        self.replica.role
    }

    pub fn host_user(&self) -> &str {
        &self.host_user
    }

    /// The state bridges replicate: the undo doc, plus the metronome and
    /// the transport.
    pub(crate) fn replica_doc(&self) -> Doc {
        let mut d = self.doc();
        for p in self.params.iter().filter(|p| p.info.path.starts_with("metronome.")) {
            if p.value != p.info.default {
                d.insert(format!("param:{}", p.info.path), json!(p.value));
            }
        }
        d.insert("transport:playing".into(), json!(self.playing));
        if self.locate != 0 {
            d.insert("transport:locate".into(), json!(self.locate));
        }
        if self.timing.delay != timing::DEFAULT_DELAY {
            d.insert("jam:delay".into(), json!(self.timing.delay * 1000.0));
        }
        d
    }

    pub fn replica_info(&self) -> ReplicaInfo {
        let r = &self.replica;
        ReplicaInfo {
            role: r.role,
            url: None,
            connected: r.role == Role::Authority,
            seq: if r.role == Role::Authority && !r.replicating { self.journal.seq() } else { r.seq },
            hash: if r.role == Role::Bridge && r.snapshots > 0 { hash_of(&self.checked_doc()) } else { hash_of(&self.shared_doc()) },
            checked: r.checked.map(|c| c.0),
            agree: r.checked.map(|c| c.1),
            pending: 0,
            overlay: r.overlay.len() as u32,
            predicted: r.predicted,
            rollbacks: r.rollbacks,
            resyncs: r.resyncs,
            peers: 0,
            error: None,
            delay_ms: self.timing.delay * 1000.0,
            held: false,
            blobs_wanted: self.blobs.wanted.len() as u32,
        }
    }

    /// The last op's seq: what a bridge waits for before answering.
    pub fn replica_seq(&self) -> u64 {
        self.replica.seq
    }

    // ---- the authority -----------------------------------------------------

    /// After a journal entry: send what it changed to the bridges.
    pub(super) fn replica_entry(&mut self, entry: &JournalEntry, origin: &str) {
        let timing = self.take_op_timing();
        let r = &self.replica;
        if r.role != Role::Authority || !r.replicating {
            return;
        }
        // Notes only play (performance is phase 3): skipped without
        // building the doc, which matters for a stream of notes. Notes a
        // take records reach clips when the take is written, as an entry
        // of its own.
        if matches!(entry.method.as_str(), "voice.note_on" | "voice.note_off" | "voice.trigger" | "perf.event") {
            return;
        }
        let fresh = matches!(entry.method.as_str(), "project.new" | "project.load" | "project.import") && entry.error.is_none();
        let now = self.shared_doc();
        let changes = if fresh { Vec::new() } else { journal::diff(&self.replica.sent, &now) };
        // A timed change goes even with no keys (a restart while playing).
        if changes.is_empty() && !fresh && timing.is_none() {
            return;
        }
        // A moving knob's op waits for the gesture's end (`perf_tick`).
        if !fresh && timing.is_none() && changes.iter().all(|c| self.perf_gesture_key(&c.key)) {
            return;
        }
        if fresh {
            self.replica.project += 1;
        }
        let op = ReplicaOp {
            seq: entry.seq,
            prev: self.replica.seq,
            op: self.replica.current_op.clone(),
            user: entry.user.clone(),
            origin: entry.origin.clone(),
            method: entry.method.clone(),
            changes,
            resync: fresh,
            timing,
        };
        self.replica_send(op, now, origin);
    }

    /// A knob gesture ended: what the ops held back changed, as one op
    /// (the seq of the last entry; with no newer entry an op carried it).
    pub(super) fn replica_flush(&mut self, user: String) {
        let r = &self.replica;
        if r.role != Role::Authority || !r.replicating {
            return;
        }
        let seq = self.journal.seq();
        if seq <= self.replica.seq {
            return;
        }
        let now = self.shared_doc();
        let changes = journal::diff(&self.replica.sent, &now);
        if changes.is_empty() {
            return;
        }
        let op = ReplicaOp {
            seq,
            prev: self.replica.seq,
            op: None,
            user,
            origin: "perf".into(),
            method: "param.set".into(),
            changes,
            resync: false,
            timing: None,
        };
        self.replica_send(op, now, "perf");
    }

    fn replica_send(&mut self, op: ReplicaOp, now: Doc, origin: &str) {
        self.replica.sent = now;
        self.replica.seq = op.seq;
        if self.replica.ops.len() == OPS_KEPT {
            self.replica.ops.pop_front();
        }
        self.replica.ops.push_back(op.clone());
        self.emit(origin, Event::ReplicaOp { op });
    }

    /// `replica.follow`: a snapshot, or the ops since the bridge's last.
    /// Taken under the lock with the subscription, so nothing falls
    /// between them.
    pub fn replica_follow(&mut self, p: &ReplicaFollowParams, peers: Vec<Peer>, follower: u64) -> Result<ReplicaFollowResult, RpcError> {
        if self.replica.role != Role::Authority {
            return Err(RpcError::failed("this daemon is a bridge: follow its authority instead"));
        }
        self.replica_start();
        let r = &self.replica;
        let epoch = r.epoch.clone();
        let ops = match (p.epoch.as_deref(), p.since) {
            (Some(e), Some(since)) if e == epoch && since == r.seq => Some(Vec::new()),
            (Some(e), Some(since)) if e == epoch => r.ops.iter().position(|o| o.prev == since).and_then(|i| {
                let ops: Vec<ReplicaOp> = r.ops.iter().skip(i).cloned().collect();
                (!ops.iter().any(|o| o.resync)).then_some(ops)
            }),
            _ => None,
        };
        let now = self.shared_doc();
        let (snapshot, hash) = match ops {
            Some(_) => (None, hash_of(&self.replica.sent)),
            None => (
                Some(ReplicaSnapshot {
                    // In preview, the shared state (RFC 0015).
                    project: self.with_shared(|c| c.to_project_file()),
                    playing: self.playing,
                    locate: self.locate,
                    clock: Some(self.replica_clock()),
                    peers,
                    generation: self.replica.project,
                }),
                hash_of(&now),
            ),
        };
        let held = self.held_notes(Some(follower));
        Ok(ReplicaFollowResult { epoch, seq: self.replica.seq, hash, snapshot, ops: ops.unwrap_or_default(), held, events: self.seq })
    }

    /// Start sending ops (the first follow or bridged request).
    fn replica_start(&mut self) {
        if !self.replica.replicating {
            self.replica.replicating = true;
            self.replica.sent = self.shared_doc();
            self.replica.seq = self.journal.seq();
        }
    }

    /// Every 2 s while bridges follow: the hash at the last op. Skipped
    /// while the state has moved on without an op (the next one carries
    /// it).
    pub fn replica_tick(&mut self) {
        if self.replica.role != Role::Authority || !self.replica.replicating {
            return;
        }
        if self.shared_doc() != self.replica.sent {
            return;
        }
        let (seq, hash) = (self.replica.seq, hash_of(&self.replica.sent));
        self.emit("engine", Event::ReplicaHash { seq, hash });
    }

    /// The answer already given to a bridge request sent again.
    pub fn replica_done(&self, op: &str) -> Option<ReplicaSubmitResult> {
        self.replica.done.get(op).cloned()
    }

    /// Run a request a bridge forwards for one of its clients, as that
    /// client (`client`: `bridge:<conn>/<its conn>`) and user, seated as
    /// it asked (or by its user). Its ops carry the op id.
    pub fn replica_submit(&mut self, p: ReplicaSubmitParams, client: &str, origin: &str) -> ReplicaSubmitResult {
        // Only a request that ran is kept by its op id: one refused before
        // can be fixed and sent again with the same id.
        let mut ran = false;
        let result = (|| {
            if self.replica.role != Role::Authority {
                return Err(RpcError::failed("this daemon is a bridge, not an authority"));
            }
            let user = p.user.trim();
            if user.is_empty() {
                return Err(RpcError::invalid("a bridged request names its user"));
            }
            if p.close {
                ran = true;
                self.bridged_gone(client);
                return Ok(json!({}));
            }
            let v = p.request.clone().unwrap_or(Value::Null);
            let method = v.get("method").and_then(Value::as_str).unwrap_or_default().to_string();
            let req = parse_request(&method, v.get("params").cloned()).map_err(RpcError::invalid)?;
            if connection_level(req.kind()) {
                return Err(RpcError::invalid(format!("'{method}' is not run for a bridge's client")));
            }
            self.replica_start();
            self.bridged_hello(client, origin, user, p.seat.clone());
            self.replica.current_op = Some(p.op.clone());
            ran = true;
            let r = self.handle(req, origin, client, Some(user));
            self.replica.current_op = None;
            r
        })();
        let (result, error) = match result {
            Ok(v) => (Some(v), None),
            Err(e) => (None, Some(ReplicaError { code: e.code, message: e.message })),
        };
        let done = ReplicaSubmitResult { seq: self.replica.seq, result, error };
        if !ran {
            return done;
        }
        if self.replica.done_order.len() == DONE_KEPT
            && let Some(old) = self.replica.done_order.pop_front()
        {
            self.replica.done.remove(&old);
        }
        self.replica.done_order.push_back(p.op.clone());
        self.replica.done.insert(p.op, done.clone());
        done
    }

    /// Seat a bridge's client the first time it sends something: as its
    /// user, in the seat it asked for if this project has it, else by user.
    pub(super) fn bridged_hello(&mut self, client: &str, label: &str, user: &str, seat: Option<String>) {
        if self.clients.contains_key(client) {
            return;
        }
        let seat = seat.filter(|s| self.seats.contains_key(s));
        let _ = self.client_hello(client, label, Some(user.to_string()), seat, true, false, label);
    }

    /// A bridge's client went away: its undo group ends and it leaves its
    /// seat, as for a connection.
    pub fn bridged_gone(&mut self, client: &str) {
        if self.has_group(client) {
            let user = self.clients.get(client).and_then(|c| c.user.clone());
            let _ = self.handle(Request::HistoryGroupEnd(Empty {}), "bridge", client, user.as_deref());
        }
        self.client_gone(client);
    }

    /// Every client a bridge connection brought (`bridge:<conn>/`).
    pub fn bridged_clients(&self, prefix: &str) -> Vec<String> {
        let mut v: Vec<String> = self.clients.keys().filter(|k| k.starts_with(prefix)).cloned().collect();
        v.sort();
        v
    }

    /// Where a bridge's clients sit: `user@seat`.
    pub fn bridged_seats(&self, prefix: &str) -> Vec<String> {
        self.bridged_clients(prefix)
            .iter()
            .filter_map(|k| self.clients.get(k))
            .map(|c| format!("{}@{}", c.user.as_deref().unwrap_or("?"), c.seat.as_deref().unwrap_or("-")))
            .collect()
    }

    // ---- a bridge ----------------------------------------------------------

    /// Join a jam: this daemon becomes a bridge (its project is replaced
    /// by the authority's snapshot when the link is up).
    pub fn replica_become_bridge(&mut self, force: bool) -> Result<(), RpcError> {
        if self.replica.role == Role::Bridge {
            return Err(RpcError::failed("already in a jam: `4s jam leave` first"));
        }
        if self.project.dirty && !force {
            return Err(RpcError::failed(
                "this project has unsaved changes, and joining replaces it: save it, or join with --force",
            ));
        }
        if self.take.is_some() {
            return Err(RpcError::failed("a take is recording: stop it first"));
        }
        self.clock_reset();
        self.perf_reset();
        let r = &mut self.replica;
        r.role = Role::Bridge;
        r.seq = 0;
        r.replicating = false;
        r.followed = None;
        r.hashes.clear();
        r.checked = None;
        r.resyncs = 0;
        r.snapshots = 0;
        r.mismatches = 0;
        r.ops.clear();
        r.confirmed.clear();
        r.by.clear();
        r.overlay.clear();
        r.ids = 0;
        r.id_prefix = new_epoch();
        r.predicted = 0;
        r.rollbacks = 0;
        Ok(())
    }

    /// Leave a jam: back to the authority of the state it has, in a run of
    /// its own.
    pub fn replica_become_authority(&mut self) {
        self.clock_reset();
        self.set_perf_up(None);
        self.set_link_up(false);
        self.perf_reset();
        let r = &mut self.replica;
        r.role = Role::Authority;
        r.epoch = new_epoch();
        r.replicating = false;
        r.followed = None;
        r.hashes.clear();
        r.checked = None;
        r.ops.clear();
        r.done.clear();
        r.done_order.clear();
        // What it shows is its own now, edits in flight included.
        r.confirmed.clear();
        r.by.clear();
        r.overlay.clear();
    }

    /// Where a bridge handles one of its client's requests.
    pub fn bridge_route(&self, req: &Request, client: &str) -> Route {
        use Method::*;
        match req {
            // Seats are the authority's: a CC learned here would map it here only.
            Request::MidiInput(p) if self.input_learns(p, client) => {
                return Route::Refuse(
                    "this daemon is a bridge: MIDI learn does not reach the authority yet; map the CC with `4s cc map`"
                        .into(),
                );
            }
            // Resolved against the seats here, shown at once, and sent on as
            // the edits it made.
            Request::MidiInput(p) => {
                return match self.input_effect(p, client) {
                    InputEffect::Edits if self.can_predict() => Route::Predict,
                    InputEffect::Edits => Route::Refuse(
                        "this daemon is a bridge that has not caught up with its authority yet: MIDI that edits \
                         waits until it has"
                            .into(),
                    ),
                    _ => Route::Local,
                };
            }
            // A knob being turned plays here and goes up as performance
            // (with the link down, or before a clock estimate, it is a
            // plain edit shown first: `replica_predict` drops the flag).
            Request::ParamSet(p) if p.gesture == Some(true) && p.path != "transport.tempo" && self.perf_moves_shared() => {
                return Route::Local;
            }
            // The tempo moves the jam's beat grid: the authority times it
            // (shown first, the bridge's engine would change tempo early).
            Request::ParamSet(p) if p.path == "transport.tempo" => return Route::Forward,
            // A file here (a path on this host, or an upload to it): sent to
            // the authority first, then loaded there (phase 5).
            Request::SamplerLoad(_) => return Route::Upload,
            _ => {}
        }
        match req.kind() {
            // History is the authority's, and so are the seats people sit in.
            HistoryGet | SeatList => Route::Forward,
            m if m.read_only() => Route::Local,
            m if predictable(m) && self.can_predict() => Route::Predict,
            // Performance (phase 3), this machine's MIDI, and a copy saved here.
            VoiceTrigger | VoiceNoteOn | VoiceNoteOff | PerfEvent | MidiConnect | MidiDisconnect | MidiRename | MidiSetSeat
            | ControllerSetMode | ProjectSave => Route::Local,
            ProjectLoad => Route::Refuse(
                "this daemon is a bridge: it plays the authority's project (load it there, or `4s jam leave` first)".into(),
            ),
            TransportRecord => Route::Refuse("this daemon is a bridge: record on the authority for now".into()),
            _ => Route::Forward,
        }
    }

    /// Where the link resumes: the epoch and last op, if it followed.
    pub fn replica_resume(&self) -> ReplicaFollowParams {
        let r = &self.replica;
        ReplicaFollowParams { epoch: r.followed.clone(), since: r.followed.as_ref().map(|_| r.seq) }
    }

    /// Forget where the link was, so it follows for a snapshot.
    pub fn replica_forget(&mut self) {
        self.replica.followed = None;
    }

    /// Apply what `replica.follow` answered. False: the ops do not follow on
    /// (follow again for a snapshot).
    pub fn replica_caught_up(&mut self, r: ReplicaFollowResult, origin: &str) -> bool {
        if self.replica.role != Role::Bridge {
            return true;
        }
        let caught = match r.snapshot {
            Some(snap) => {
                // Another project than the one this bridge had (replaced
                // while its link was down, or a restarted authority): a
                // preview of the old one ends with nothing kept.
                let this = (r.epoch.clone(), snap.generation);
                if self.replica.loaded.as_ref().is_some_and(|l| *l != this) {
                    self.preview_drop(origin);
                }
                self.replica.loaded = Some(this);
                self.replica_load(snap, r.seq, &r.hash, origin);
                self.replica.followed = Some(r.epoch);
                true
            }
            None => {
                if self.replica.followed.as_deref() != Some(r.epoch.as_str()) {
                    return false;
                }
                r.ops.iter().all(|op| self.replica_apply(op, origin))
            }
        };
        if caught {
            self.perf_hold_exactly(r.held);
        }
        caught
    }

    fn replica_load(&mut self, snap: ReplicaSnapshot, seq: u64, hash: &str, origin: &str) {
        // Keys down here stay down (the follow result says what to hold
        // for the others).
        let local = self.local_held();
        match self.apply_project_file(&snap.project, origin) {
            Ok(warnings) => {
                for w in warnings {
                    tracing::warn!("jam snapshot: {w}");
                }
            }
            Err(e) => tracing::error!("jam snapshot did not apply: {}", e.message),
        }
        let relocated = snap.locate != self.locate;
        if relocated {
            self.send(Command::Locate { tick: snap.locate });
            self.locate = snap.locate;
            self.emit(origin, Event::Located { tick: snap.locate });
        }
        if let Some(c) = &snap.clock {
            self.timing.delay = c.delay_ms / 1000.0;
        }
        self.bridge_snapshot_clock(snap.clock, snap.playing, relocated, origin);
        self.hold_again(local);
        for u in self.history.clear() {
            self.emit_history(&u, origin);
        }
        // The state is the snapshot's here: a preview's held values show
        // again below (`with_shared` would put its old shared values and
        // its held ones over the new state).
        let base = self.to_project_file();
        self.start_segment_at(base);
        self.project = ProjectInfo { path: None, dirty: false };
        let info = self.project.clone();
        self.emit(origin, Event::Project { info });
        let r = &mut self.replica;
        r.seq = seq;
        r.hashes.clear();
        if r.snapshots > 0 {
            r.resyncs += 1;
        }
        r.snapshots += 1;
        self.replica.confirmed = self.replica_doc();
        self.replica.by.clear();
        let mine = hash_of(&self.replica.confirmed);
        if mine != hash {
            tracing::warn!("jam snapshot at {seq}: hash {mine}, the authority's {hash}");
        }
        self.replica.hashes.push_back((seq, mine));
        // This bridge's edits in flight show again on top (the authority
        // may have them in already: their answers settle that).
        let sets: Vec<(String, Value)> = self.replica.overlay.iter().flat_map(|p| p.sets.iter().cloned()).collect();
        if !sets.is_empty() {
            let _ = self.apply_sets(&sets, origin);
        }
        // So does a preview's held edits (RFC 0015), flagged where the
        // shared value moved.
        if self.previewing() {
            for k in self.preview_keys() {
                let v = self.replica.confirmed.get(&k).cloned().unwrap_or(Value::Null);
                self.preview_shared(&k, &v, None);
            }
            self.preview_show_again(origin);
        }
        self.replica_settle_answered(origin);
        let context = self.journal_context("");
        let entry_seq = self.journal.next_seq();
        self.journal_push(
            JournalEntry {
                seq: entry_seq,
                time: unix_time(),
                user: self.host_user.clone(),
                origin: origin.to_string(),
                method: "replica.snapshot".into(),
                params: json!({ "seq": seq }),
                context,
                changes: Vec::new(),
                reverts: None,
                error: None,
            },
            origin,
        );
    }

    /// Apply one op from the authority by key. False: it does not follow
    /// on from the last (a gap, or the authority replaced its project).
    pub fn replica_apply(&mut self, op: &ReplicaOp, origin: &str) -> bool {
        if self.replica.role != Role::Bridge {
            return true;
        }
        if op.seq <= self.replica.seq {
            return true;
        }
        if op.resync {
            // A new project: a preview of the old one ends (RFC 0015).
            self.preview_drop(origin);
            return false;
        }
        if op.prev != self.replica.seq {
            return false;
        }
        let before = self.doc();
        let (mut playing, mut locate, mut tempo) = (None, None, false);
        let mut sets = Vec::new();
        // The authority's state takes every key; what shows here keeps
        // this bridge's edits in flight on top.
        let held = self.held_keys();
        let mut previewed = Vec::new();
        for c in &op.changes {
            let r = &mut self.replica;
            if c.after.is_null() {
                r.confirmed.remove(&c.key);
            } else {
                r.confirmed.insert(c.key.clone(), c.after.clone());
            }
            r.by.insert(c.key.clone(), (op.user.clone(), op.seq));
            match c.key.as_str() {
                "transport:playing" => playing = c.after.as_bool(),
                "transport:locate" => locate = Some(c.after.as_u64().unwrap_or(0) as u32),
                "jam:delay" => self.timing.delay = c.after.as_f64().map_or(timing::DEFAULT_DELAY, |ms| ms / 1000.0),
                // A knob in a gesture here: its moves bring it there.
                k if self.perf_keeps_key(k) => {}
                k if held.contains(k) => {
                    if self.preview_holds(k) {
                        previewed.push((c.key.clone(), c.after.clone()));
                        // A held clip's length or name whose clip was
                        // removed: it goes here too (flagged, not kept).
                        if k.starts_with("clip:") && c.after.is_null() {
                            sets.push((c.key.clone(), Value::Null));
                        }
                    }
                }
                k => {
                    tempo |= k == "param:transport.tempo";
                    sets.push((c.key.clone(), c.after.clone()));
                }
            }
        }
        // A play while playing restarts: its op has the time and no keys.
        if playing.is_none() && self.playing && op.timing.is_some() && matches!(op.method.as_str(), "transport.play" | "transport.record") {
            playing = Some(true);
        }
        // So does a locate to where the song last located: it jumps there
        // again, at its time.
        if locate.is_none() && self.playing && op.timing.is_some() && op.method == "transport.locate" {
            locate = Some(self.locate);
        }
        if let Some(t) = op.timing {
            self.timing_from_op(&t, tempo);
        }
        // Preview (RFC 0015): a held key keeps showing the player's value;
        // the shared one goes under it, flagged.
        if !previewed.is_empty() {
            for (k, v) in &previewed {
                self.preview_shared(k, v, Some(&op.user));
            }
            self.preview_emit(origin);
        }
        match self.apply_sets(&sets, origin) {
            Ok(skipped) if !skipped.is_empty() => tracing::warn!("jam op {}: could not set {}", op.seq, skipped.join(", ")),
            Ok(_) => {}
            Err(e) => tracing::warn!("jam op {}: {}", op.seq, e.message),
        }
        self.timing_applied();
        if playing == Some(false) && !self.playing {
            playing = None;
        }
        self.bridge_transport(op.timing, playing, locate, origin);
        self.replica.seq = op.seq;
        // Our own edit, ordered: it leaves the overlay (and the others the
        // authority answered by now).
        if let Some(i) = op.op.as_ref().and_then(|id| self.replica.overlay.iter().position(|p| &p.id == id)) {
            let p = self.replica.overlay.remove(i).expect("found");
            self.replica_settle(p, None, origin);
        }
        self.replica_settle_answered(origin);
        let changes = journal::diff(&before, &self.doc());
        if !changes.is_empty() {
            self.mark_dirty(origin);
        }
        let context = self.journal_context("");
        let seq = self.journal.next_seq();
        self.journal_push(
            JournalEntry {
                seq,
                time: unix_time(),
                user: op.user.clone(),
                origin: op.origin.clone(),
                method: op.method.clone(),
                params: json!({ "replica": op.seq }),
                context,
                changes,
                reverts: None,
                error: None,
            },
            origin,
        );
        let r = &mut self.replica;
        r.seq = op.seq;
        r.mismatches = 0;
        if r.hashes.len() == HASHES_KEPT {
            r.hashes.pop_front();
        }
        let mine = hash_of(&self.checked_doc());
        self.replica.hashes.push_back((op.seq, mine));
        true
    }

    // ---- a bridge's own edits, shown first (phase 4) --------------------------

    pub fn set_submitter(&mut self, s: Option<crate::link::Submitter>) {
        self.replica.submitter = s;
    }

    /// A bridge that has the jam's state shows its edits first.
    fn can_predict(&self) -> bool {
        self.replica.role == Role::Bridge && self.replica.snapshots > 0 && self.replica.submitter.is_some()
    }

    /// Whether input is being predicted (its edits are captured).
    pub(super) fn replica_capturing(&self) -> bool {
        self.replica.capture.is_some()
    }

    /// While input is predicted: the request an edit it made amounts to.
    pub(super) fn replica_capture(&mut self, r: Request) {
        if let Some(c) = &mut self.replica.capture {
            c.push(r);
        }
    }

    /// What a bridge's hash covers: the state it shows, with the keys its
    /// own edits in flight hold put back to the authority's values. So
    /// anything else it shows that the authority does not have (a set
    /// that failed here, a move that never went up) is a mismatch, and a
    /// snapshot puts it right.
    fn checked_doc(&self) -> Doc {
        let mut d = self.replica_doc();
        for k in self.held_keys() {
            match self.replica.confirmed.get(&k) {
                Some(v) => d.insert(k, v.clone()),
                None => d.remove(&k),
            };
        }
        d
    }

    /// Keys shown here that are not the authority's: edits in flight, and
    /// a preview's held edits (RFC 0015).
    fn held_keys(&self) -> HashSet<String> {
        let mut keys = self.overlay_keys(0);
        keys.extend(self.preview_keys());
        keys
    }

    /// An authority's shared state: what it replicates and hashes (in
    /// preview, held keys show their shared values).
    pub(super) fn shared_doc(&self) -> Doc {
        let mut d = self.replica_doc();
        self.preview_mask(&mut d);
        d
    }

    /// A bridge has had a snapshot (it can show edits first, or preview).
    pub(super) fn replica_caught_up_once(&self) -> bool {
        self.replica.snapshots > 0
    }

    pub(super) fn replica_capture_begin(&mut self) {
        self.replica.capture = Some(Vec::new());
    }

    pub(super) fn replica_capture_take(&mut self) -> Vec<Request> {
        self.replica.capture.take().unwrap_or_default()
    }

    /// Keys this bridge's edits in flight hold, from the `from`th on.
    fn overlay_keys(&self, from: usize) -> HashSet<String> {
        self.replica.overlay.iter().skip(from).flat_map(|p| p.sets.iter().map(|(k, _)| k.clone())).collect()
    }

    /// Run an edit here against the state shown, and send it on as the
    /// absolute request(s) it amounts to; answered at once. A refusal here
    /// sends nothing.
    pub fn replica_predict(&mut self, req: Request, origin: &str, client: &str, user: &str, seat: Option<String>) -> RpcResult {
        let req = match req {
            Request::ClipLaunch(p) => Request::ClipLaunch(self.launch_resolved(p, client)),
            // A gesture that cannot go up as performance now: an edit.
            Request::ParamSet(p) => Request::ParamSet(ParamSetParams { gesture: None, ..p }),
            r => r,
        };
        let sent = req.clone();
        let before = self.replica_doc();
        let acting = self.acting.replace(user.to_string());
        self.replica.capture = Some(Vec::new());
        // Changes inside count as this request's (none journaled apart).
        self.in_request = true;
        let result = self.dispatch(req, origin, client, user);
        self.in_request = false;
        let captured = self.replica.capture.take().unwrap_or_default();
        self.acting = acting;
        let result = result?;
        let sets: Vec<(String, Value)> = journal::diff(&before, &self.replica_doc())
            .into_iter()
            .filter(|c| overlaid(&c.key))
            .map(|c| (c.key, c.after))
            .collect();
        let requests = match sent {
            // What the player saw: the step as it is now.
            Request::PatternToggleStep(_) => match serde_json::from_value::<StepResult>(result.clone()) {
                Ok(r) => vec![Request::PatternSetStep(SetStepParams {
                    instrument: Some(r.instrument),
                    voice: r.voice,
                    step: r.step,
                    level: r.level,
                })],
                Err(_) => Vec::new(),
            },
            // (Only the edits it made. A knob moved as performance goes up
            // as a `perf.event`: with no request, its changed keys are
            // not held here.)
            Request::ControllerPress(_) | Request::ControllerKnob(_) | Request::MidiInput(_) => captured,
            r => vec![r],
        };
        if !sets.is_empty() || !requests.is_empty() {
            self.mark_dirty(origin);
        }
        let n = requests.len();
        for (i, r) in requests.into_iter().enumerate() {
            self.replica.ids += 1;
            let id = format!("{}:p{}", self.replica.id_prefix, self.replica.ids);
            let method = r.method().to_string();
            let request = serde_json::to_value(&r).ok();
            self.replica.overlay.push_back(Predicted {
                id: id.clone(),
                method,
                user: user.to_string(),
                origin: origin.to_string(),
                // The last request holds what they all changed.
                sets: if i + 1 == n { sets.clone() } else { Vec::new() },
                answer: None,
            });
            self.replica.predicted += 1;
            if let Some(s) = &self.replica.submitter {
                s.send(ReplicaSubmitParams {
                    op: id,
                    client: client.to_string(),
                    origin: origin.to_string(),
                    user: user.to_string(),
                    seat: seat.clone(),
                    request,
                    close: false,
                });
            }
        }
        Ok(result)
    }

    /// The authority answered an edit shown here: a refusal rolls it back
    /// now; else it settles once its op (or the seq it answered at) is in.
    pub fn replica_answered(&mut self, id: &str, r: Result<ReplicaSubmitResult, RpcError>, origin: &str) {
        let Some(i) = self.replica.overlay.iter().position(|p| p.id == id) else { return };
        let error = match r {
            Err(e) => Some(e.message),
            Ok(r) => match r.error {
                Some(e) => Some(e.message),
                None => {
                    self.replica.overlay[i].answer = Some(r.seq);
                    None
                }
            },
        };
        if error.is_some() {
            let p = self.replica.overlay.remove(i).expect("found");
            self.replica_settle(p, error, origin);
        } else {
            self.replica_settle_answered(origin);
        }
    }

    /// Edits answered at a seq this bridge has reached (one that changed
    /// nothing there makes no op of its own).
    fn replica_settle_answered(&mut self, origin: &str) {
        while let Some(i) = self.replica.overlay.iter().position(|p| p.answer.is_some_and(|s| s <= self.replica.seq)) {
            let p = self.replica.overlay.remove(i).expect("found");
            self.replica_settle(p, None, origin);
        }
    }

    /// An edit left the overlay: its keys show the authority's values
    /// again, unless a later edit of ours still holds them. Where those
    /// differ from what it predicted, that is a rollback.
    fn replica_settle(&mut self, p: Predicted, error: Option<String>, origin: &str) {
        let later = self.held_keys();
        let shown = self.replica_doc();
        let mut fix = Vec::new();
        let mut keys = Vec::new();
        for (k, predicted) in &p.sets {
            if later.contains(k) || self.perf_keeps_key(k) {
                continue;
            }
            let now = self.replica.confirmed.get(k).cloned().unwrap_or(Value::Null);
            if shown.get(k).cloned().unwrap_or(Value::Null) != now {
                fix.push((k.clone(), now.clone()));
            }
            if *predicted != now {
                let by = self.replica.by.get(k).cloned();
                keys.push(RolledBack {
                    key: k.clone(),
                    predicted: predicted.clone(),
                    now,
                    by: by.as_ref().map(|b| b.0.clone()),
                    seq: by.map(|b| b.1),
                });
            }
        }
        let before = self.doc();
        if !fix.is_empty() {
            match self.apply_sets(&fix, origin) {
                Ok(skipped) if !skipped.is_empty() => tracing::warn!("jam rollback of {}: could not set {}", p.id, skipped.join(", ")),
                Ok(_) => {}
                Err(e) => tracing::warn!("jam rollback of {}: {}", p.id, e.message),
            }
        }
        if keys.is_empty() && error.is_none() {
            return;
        }
        self.replica.rollbacks += 1;
        let rollback = Rollback { op: p.id, method: p.method, user: p.user.clone(), error: error.clone(), keys };
        let changes = journal::diff(&before, &self.doc());
        let context = self.journal_context("");
        let seq = self.journal.next_seq();
        self.journal_push(
            JournalEntry {
                seq,
                time: unix_time(),
                user: p.user,
                origin: p.origin,
                method: "replica.rollback".into(),
                params: serde_json::to_value(&rollback).unwrap_or(Value::Null),
                context,
                changes,
                reverts: None,
                error,
            },
            origin,
        );
        self.emit(origin, Event::Rollback { rollback });
    }

    /// The authority's hash at a seq. True: follow again for a snapshot
    /// (this bridge had another state there).
    pub fn replica_check(&mut self, seq: u64, hash: &str) -> bool {
        let r = &mut self.replica;
        if r.role != Role::Bridge {
            return false;
        }
        let Some((_, mine)) = r.hashes.iter().find(|(s, _)| *s == seq) else { return false };
        let agree = mine == hash;
        r.checked = Some((seq, agree));
        if agree {
            return false;
        }
        tracing::warn!("jam: at {seq} this bridge has hash {mine}, the authority {hash}");
        r.mismatches += 1;
        if r.mismatches > MISMATCHES_TRIED {
            if r.mismatches == MISMATCHES_TRIED + 1 {
                tracing::error!("jam: still different after {MISMATCHES_TRIED} snapshots; waiting for the next op");
            }
            return false;
        }
        true
    }
}
