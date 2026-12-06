//! A jam's time (RFC 0014 phase 3): the session clock, scheduled transport,
//! and a bridge keeping the authority's beat.
//!
//! Every daemon's session clock is its engine's sample clock
//! (`crate::clock::SessionClock`). A bridge estimates the authority's from
//! `clock.ping` exchanges on its link, so it can map the authority's
//! session time to its own samples.
//!
//! Once bridges follow, the authority schedules transport changes instead
//! of applying them at once: play from stopped, and stop, at `D` from now
//! (`jam.delay`); play while playing (a restart), locate while playing, and
//! tempo changes while playing at the first bar line at least `D` ahead.
//! The op that carries the change says when (`ReplicaTiming`), on the
//! authority's clock, with the beat clock from then (`BeatGrid`), and
//! every replica's engine applies it at that sample (timed commands), so
//! all start on the same downbeat. A change that reaches a bridge too late
//! (a slow link, a reconnect) and joining while playing jump onto the
//! authority's beat at the next bar line instead.
//!
//! Audio clocks drift apart by tens of ppm, so a bridge compares when each
//! beat fired with when the authority's beat clock says it should have and
//! trims how fast its sequencer runs, by at most 0.05% (`Command::Rate`);
//! an error over 50 ms (a laptop waking) jumps instead.

use super::*;
use crate::clock::{ClockSync, Exchange, SessionClock};
use fours_engine::Timed;

/// The playout delay `D` until `jam.delay` sets another.
pub const DEFAULT_DELAY: f64 = 0.040;
/// The most `jam.delay` takes, in seconds.
const MAX_DELAY: f64 = 0.5;
/// The most a bridge speeds up or slows down its sequencer.
const MAX_RATE: f64 = 5e-4;
/// Seconds of phase error a bridge corrects by 0.05% (larger ones by the
/// most).
const SLEW_SECS: f64 = 2.0;
/// A phase error over this jumps instead of slewing.
const RELOCATE: f64 = 0.050;
/// How far ahead a bridge schedules a jump onto the authority's beat (it
/// must reach the engine before then).
const JUMP_AHEAD: f64 = 0.1;

pub(crate) struct Timing {
    pub clock: Arc<SessionClock>,
    timed: Producer<Timed>,
    /// `D`, in seconds.
    pub delay: f64,
    /// The authority's beat clock (on an authority, its own).
    pub grid: BeatGrid,
    /// The authority's latest scheduled transport change: later ones come
    /// after it, so they reach the engine in order.
    last_at: f64,
    /// The transport or tempo change of the request being handled, for its
    /// op.
    op: Option<ReplicaTiming>,
    /// The engine's free LFO anchors, by (modulator slot, LFO), in local
    /// samples.
    lfos: BTreeMap<(u8, u8), (f64, f64, f64)>,
    /// A bridge's exchanges with the authority's clock.
    sync: ClockSync,
    /// The song beat at a bridge engine's tick 0 since it last started.
    beat0: Option<f64>,
    rate: f64,
    phase: Option<f64>,
    relocations: u32,
    late_changes: u32,
    /// The local session time of the song's tick 0 at the tempo now, from
    /// the engine's last step (none while stopped).
    song_zero: Option<f64>,
    /// When the engine started, in local session time, while it plays.
    started: Option<f64>,
    /// A bridge applying a timed tempo change sends it for this local
    /// session time (`set_param`), or late, then sets the beat clock.
    tempo_at: Option<f64>,
    tempo_late: bool,
}

impl Timing {
    pub fn new(clock: Arc<SessionClock>, timed: Producer<Timed>) -> Self {
        Self {
            clock,
            timed,
            delay: DEFAULT_DELAY,
            grid: BeatGrid::default(),
            last_at: 0.0,
            op: None,
            lfos: BTreeMap::new(),
            sync: ClockSync::default(),
            beat0: None,
            rate: 1.0,
            phase: None,
            relocations: 0,
            late_changes: 0,
            song_zero: None,
            started: None,
            tempo_at: None,
            tempo_late: false,
        }
    }
}

impl Core {
    pub fn session_clock(&self) -> Arc<SessionClock> {
        self.timing.clock.clone()
    }

    /// Send a command for local session time `t` (now, if that has passed).
    /// False if the engine's queue was full (it went untimed).
    pub(super) fn send_at(&mut self, t: f64, cmd: Command) -> bool {
        let at = self.timing.clock.sample(t);
        match self.timing.timed.push(Timed { at, cmd }) {
            Ok(()) => true,
            Err(rtrb::PushError::Full(t)) => {
                tracing::warn!("engine timed queue full; {:?} goes now", t.cmd);
                self.commands.push(t.cmd).is_ok()
            }
        }
    }

    /// An authority with bridges schedules its transport (see the module).
    pub(super) fn jam_scheduled(&self) -> bool {
        self.replica.role == Role::Authority && self.replica.replicating
    }

    /// The authority's session time minus this daemon's (0 on an
    /// authority; none on a bridge before its first exchange).
    pub(super) fn clock_offset(&self) -> Option<f64> {
        match self.replica.role {
            Role::Authority => Some(0.0),
            Role::Bridge => self.timing.sync.estimate(self.timing.clock.now(), self.timing.clock.shift()).map(|e| e.0),
        }
    }

    /// The local session time of the authority's `t`.
    fn local_time(&self, t: f64) -> Option<f64> {
        self.clock_offset().map(|o| t - o)
    }

    fn tempo(&self) -> f64 {
        self.params.iter().find(|p| p.info.path == "transport.tempo").map_or(120.0, |p| p.value).clamp(20.0, 300.0)
    }

    /// When the last transport change queued in the engine takes effect,
    /// if that is still ahead: a later one must not run before it.
    fn queued_transport(&self) -> Option<f64> {
        let now = self.timing.clock.now();
        (self.timing.last_at > now).then_some(self.timing.last_at)
    }

    /// An authority with bridges: when a transport change takes effect,
    /// in its session time (`bar`: on a bar line, when playing).
    fn schedule_at(&mut self, bar: bool) -> f64 {
        let mut t = (self.timing.clock.now() + self.timing.delay).max(self.timing.last_at);
        if bar && self.playing {
            t = self.timing.grid.next_bar(t);
        }
        self.timing.last_at = t;
        t
    }

    // ---- the transport on an authority -------------------------------------

    /// Start the engine (`Command::Play`), at once or as the jam schedules
    /// it, and set the beat clock it starts.
    pub(super) fn start_engine(&mut self, count_in: u32) {
        // The engine counts in whole bars.
        let bars = (count_in as u64).div_ceil(TICKS_PER_BAR as u64) * TICKS_PER_BAR as u64;
        let beat = (self.locate as f64 - bars as f64) / PPQ as f64;
        let cmd = Command::Play { count_in };
        let sent = if self.jam_scheduled() {
            let at = self.schedule_at(true);
            let grid = BeatGrid { from: at, beat, tempo: self.tempo(), shift: 0.0, bar: beat };
            self.timing.grid = grid;
            self.timing.op = Some(ReplicaTiming { at, count_in, grid });
            self.send_at(at, cmd)
        } else {
            // The engine reports where its beat clock is anchored.
            self.timing.grid.shift = 0.0;
            self.timing.grid.bar = beat;
            self.commands.push(cmd).is_ok()
        };
        // Wait for the engine's confirmation only if the command got there.
        if sent {
            self.starting += 1;
        } else {
            tracing::warn!("engine command queue full; dropped Play");
        }
    }

    pub(super) fn stop_engine(&mut self) {
        if self.jam_scheduled() {
            let at = self.schedule_at(false);
            self.timing.op = Some(ReplicaTiming { at, count_in: 0, grid: self.timing.grid });
            self.send_at(at, Command::Stop);
        } else {
            self.send(Command::Stop);
        }
    }

    pub(super) fn locate_engine(&mut self, tick: u32) {
        if self.jam_scheduled() && self.playing {
            let at = self.schedule_at(true);
            let mut grid = self.timing.grid;
            grid.shift = tick as f64 - grid.beat_at(at) * PPQ as f64;
            self.timing.grid = grid;
            self.timing.op = Some(ReplicaTiming { at, count_in: 0, grid });
            self.send_at(at, Command::Locate { tick });
        } else {
            if self.playing {
                let now = self.timing.clock.now();
                self.timing.grid.shift = tick as f64 - self.timing.grid.beat_at(now) * PPQ as f64;
            }
            // After a transport change still queued (a stop), not before it.
            match self.queued_transport() {
                Some(t) => {
                    self.send_at(t, Command::Locate { tick });
                }
                None => self.send(Command::Locate { tick }),
            }
        }
    }

    /// Send a tempo change: as the jam schedules it, or (a bridge) when
    /// its op said.
    pub(super) fn send_tempo(&mut self, target: ParamTarget, value: f32) {
        let cmd = Command::SetParam { target, value };
        if let Some(t) = self.timing.tempo_at {
            self.send_at(t, cmd);
        } else if self.jam_scheduled() {
            let at = if self.playing { self.schedule_at(true) } else { self.timing.clock.now() };
            let g = self.timing.grid;
            let grid = BeatGrid { from: at, beat: g.beat_at(at), tempo: (value as f64).clamp(20.0, 300.0), ..g };
            self.timing.grid = grid;
            self.timing.op = Some(ReplicaTiming { at, count_in: 0, grid });
            if self.playing {
                self.send_at(at, cmd);
            } else {
                self.send(cmd);
            }
        } else {
            self.send(cmd);
        }
    }

    /// The timing of the request just journaled, for its op.
    pub(super) fn take_op_timing(&mut self) -> Option<ReplicaTiming> {
        self.timing.op.take()
    }

    /// The authority's clocks for a snapshot.
    pub(super) fn replica_clock(&self) -> ReplicaClock {
        let sr = self.sample_rate as f64;
        let lfos = self
            .timing
            .lfos
            .iter()
            .filter_map(|((slot, lfo), (from, cycles, hz))| {
                let d = self.devices.iter().find(|d| d.kind.kind() == DeviceKind::Modulator && d.slot == *slot)?;
                // A synced LFO follows the beat clock: its old anchor is stale.
                let sync = format!("{}.{}.sync", d.id, lfo + 1);
                if self.params.iter().find(|p| p.info.path == sync).is_some_and(|p| p.value >= 0.5) {
                    return None;
                }
                Some(LfoAnchor { device: d.id.clone(), lfo: *lfo, from: from / sr, cycles: *cycles, hz: *hz })
            })
            .collect();
        ReplicaClock { grid: self.timing.grid, lfos, delay_ms: self.timing.delay * 1000.0 }
    }

    /// A modulator device went: its LFOs' anchors with it (a device that
    /// takes the slot starts afresh).
    pub(super) fn forget_lfo_anchors(&mut self, slot: u8) {
        self.timing.lfos.retain(|(s, _), _| *s != slot);
    }

    /// `jam.delay`.
    pub(super) fn set_jam_delay(&mut self, ms: f64) -> Result<ReplicaInfo, RpcError> {
        if !ms.is_finite() || !(0.0..=MAX_DELAY * 1000.0).contains(&ms) {
            return Err(RpcError::invalid(format!("the delay is 0..{} ms", MAX_DELAY * 1000.0)));
        }
        if self.replica.role == Role::Bridge {
            return Err(RpcError::failed("this daemon is a bridge: set the delay on the authority"));
        }
        self.timing.delay = (ms * 1000.0).round() / 1e6;
        Ok(self.replica_info())
    }

    // ---- feedback ------------------------------------------------------------

    /// The engine's anchors and starts, and on a bridge each beat's phase.
    pub(super) fn timing_feedback(&mut self, fb: &Feedback) {
        let sr = self.sample_rate as f64;
        match *fb {
            Feedback::BeatAnchor { from, beat, tempo } if self.replica.role == Role::Authority => {
                // A report older than a change already scheduled is stale.
                let from = from / sr;
                if from >= self.timing.grid.from - 0.001 {
                    let g = self.timing.grid;
                    self.timing.grid = BeatGrid { from, beat, tempo: tempo as f64, ..g };
                }
            }
            Feedback::LfoAnchor { slot, lfo, from, cycles, hz } => {
                self.timing.lfos.insert((slot, lfo), (from, cycles, hz));
            }
            Feedback::Started { time } => self.timing.started = Some(time),
            Feedback::Stopped { .. } => {
                self.timing.started = None;
                self.timing.song_zero = None;
            }
            Feedback::Step { tick, pos, time } => {
                self.timing.song_zero = Some(time - pos as f64 * 60.0 / (self.tempo() * PPQ as f64));
                if self.replica.role == Role::Bridge && tick % PPQ as u64 == 0 {
                    self.keep_beat(tick, time);
                }
            }
            _ => {}
        }
    }

    /// A bridge's beat `tick` fired at local `time`: trim its rate toward
    /// the authority's beat, or jump to it.
    fn keep_beat(&mut self, tick: u64, time: f64) {
        let (Some(beat0), Some(offset)) = (self.timing.beat0, self.clock_offset()) else { return };
        if !self.playing || self.starting > 0 {
            return;
        }
        let g = self.timing.grid;
        let at = time + offset;
        // The grid holds from its change on.
        if at < g.from - 0.001 {
            return;
        }
        let error = at - g.time_of(beat0 + tick as f64 / PPQ as f64);
        self.timing.phase = Some(error);
        if error.abs() > RELOCATE {
            tracing::info!("jam: {:.1} ms off the authority's beat; jumping to it", error * 1000.0);
            self.jump_to_beat("jam");
            return;
        }
        let rate = 1.0 + (error / SLEW_SECS).clamp(-MAX_RATE, MAX_RATE);
        if (rate - self.timing.rate).abs() > 1e-6 {
            self.timing.rate = rate;
            self.send(Command::Rate { rate });
        }
    }

    // ---- a bridge ------------------------------------------------------------

    /// A `clock.ping` exchange with the authority, whose clock had moved
    /// `remote_shift` in all after `moves` moves (`ClockInfo::shift`).
    pub fn clock_exchange(&mut self, x: Exchange, remote_shift: f64, moves: u64) {
        let shifts = crate::clock::Shifts { local: self.timing.clock.shift(), remote: remote_shift, moves };
        self.timing.sync.add(x, shifts);
    }

    /// An authority: its clock moved at once; its bridges hear of it.
    pub fn clock_shifted(&mut self, shift: f64, moves: u64) {
        if self.replica.role == Role::Authority {
            self.emit("engine", Event::ClockShift { shift, moves });
        }
    }

    /// A bridge: the authority's clock moved at once (`Event::ClockShift`).
    pub fn clock_remote_shift(&mut self, shift: f64, moves: u64) {
        self.timing.sync.set_remote(shift, moves);
    }

    /// A bridge's link connected (again): its exchanges so far may be with
    /// another authority process. The beat it keeps stays until the
    /// follow's answer says otherwise.
    pub fn clock_new_link(&mut self) {
        self.timing.sync.clear();
    }

    /// Forget the authority's clock (leaving a jam, or another authority).
    pub(super) fn clock_reset(&mut self) {
        // A bridge's beat clock is on the authority's clock: put it on this
        // one while the offset is known (one that leaves goes on with it;
        // the engine's later anchors are newer than it). With no estimate,
        // the engine's next anchor sets it.
        if self.replica.role == Role::Bridge {
            match self.clock_offset() {
                Some(offset) => self.timing.grid.from -= offset,
                None => self.timing.grid.from = 0.0,
            }
        }
        self.timing.sync.clear();
        self.timing.beat0 = None;
        self.timing.phase = None;
        // A transport change still queued in the engine stays the last
        // one: a change after it must not overtake it.
        if self.timing.last_at <= self.timing.clock.now() {
            self.timing.last_at = 0.0;
        }
        if self.timing.rate != 1.0 {
            self.timing.rate = 1.0;
            self.send(Command::Rate { rate: 1.0 });
        }
    }

    /// `clock.ping`, answered at session time `now`.
    pub fn clock_info(&self, sent: Option<f64>, now: f64) -> ClockInfo {
        let t = &self.timing;
        let estimate = (self.replica.role == Role::Bridge).then(|| t.sync.estimate(now, t.clock.shift())).flatten();
        let offset = self.clock_offset();
        ClockInfo {
            sent,
            now,
            sample_rate: self.sample_rate,
            epoch_unix: t.clock.epoch_unix(),
            role: self.replica.role,
            offset_ms: estimate.map(|e| e.0 * 1000.0),
            rtt_ms: estimate.map(|e| e.1 * 1000.0),
            exchanges: t.sync.len() as u32,
            rate_ppm: (t.rate - 1.0) * 1e6,
            phase_ms: t.phase.map(|p| p * 1000.0),
            relocations: t.relocations,
            started: t.started,
            started_authority: t.started.zip(offset).map(|(s, o)| s + o),
            perf_events: self.perf_counts().0,
            perf_late: self.perf_counts().1,
            last_perf: self.perf_last(),
            last_param: self.perf_last_param(),
            held: self.held_notes(None),
            song_zero: t.song_zero.zip(offset).map(|(z, o)| z + o),
            late_changes: t.late_changes,
            shift: t.clock.shift(),
            moves: t.clock.moves(),
        }
    }

    /// A snapshot's clocks: the beat clock and free LFO phases, mapped to
    /// this engine's samples, then the transport.
    pub(super) fn bridge_snapshot_clock(&mut self, clock: Option<ReplicaClock>, playing: bool, relocated: bool, origin: &str) {
        let sr = self.sample_rate as f64;
        if let Some(clock) = clock {
            self.timing.grid = clock.grid;
            if let Some(offset) = self.clock_offset() {
                let g = clock.grid;
                self.send(Command::BeatAnchor { from: (g.from - offset) * sr, beat: g.beat });
                for a in clock.lfos {
                    let Some(d) = self.devices.iter().find(|d| d.id == a.device) else { continue };
                    let slot = d.slot;
                    self.send(Command::LfoAnchor { slot, lfo: a.lfo, from: (a.from - offset) * sr, cycles: a.cycles, hz: a.hz });
                }
            }
        }
        // Already on the authority's beat (a resync while playing): play on.
        let in_phase = self.playing && self.timing.beat0.is_some() && self.timing.phase.is_some_and(|p| p.abs() < RELOCATE);
        if !playing {
            self.bridge_stop(None, origin);
        } else if !in_phase || relocated {
            self.jump_to_beat(origin);
        }
    }

    /// Before an op's keys are set: its beat clock, and when its tempo
    /// change (if any) takes effect here.
    pub(super) fn timing_from_op(&mut self, t: &ReplicaTiming, tempo: bool) {
        self.timing.grid = t.grid;
        if tempo {
            let now = self.timing.clock.now();
            self.timing.tempo_at = self.local_time(t.at).filter(|x| *x > now + 0.005);
            self.timing.tempo_late = self.timing.tempo_at.is_none();
        }
    }

    /// After an op's keys are set: a tempo change that came too late puts
    /// the beat clock where the authority's is.
    pub(super) fn timing_applied(&mut self) {
        self.timing.tempo_at = None;
        if std::mem::take(&mut self.timing.tempo_late)
            && let Some(offset) = self.clock_offset()
        {
            let g = self.timing.grid;
            let sr = self.sample_rate as f64;
            self.send(Command::BeatAnchor { from: (g.from - offset) * sr, beat: g.beat });
        }
    }

    /// Apply an op's transport: `playing` and `locate` as it changed them,
    /// at its timing.
    pub(super) fn bridge_transport(
        &mut self,
        timing: Option<ReplicaTiming>,
        playing: Option<bool>,
        locate: Option<u32>,
        origin: &str,
    ) {
        let now = self.timing.clock.now();
        // When it takes effect here; none if that has passed (or is too
        // close to reach the engine in time).
        // Never before a transport change already queued (a jump onto the
        // beat): the engine applies timed commands in time order.
        let ahead = timing.and_then(|t| self.local_time(t.at)).filter(|t| *t > now + 0.005).map(|t| t.max(self.timing.last_at));
        if timing.is_some() && ahead.is_none() {
            self.timing.late_changes += 1;
        }
        if let Some(tick) = locate {
            self.locate = tick;
            self.emit(origin, Event::Located { tick });
            if self.playing && playing != Some(false) && playing != Some(true) {
                match ahead {
                    Some(t) => {
                        self.timing.last_at = t;
                        self.send_at(t, Command::Locate { tick });
                    }
                    None => self.jump_to_beat(origin),
                }
            } else if playing.is_none() {
                // After a stop still queued, not before it (the engine
                // would jump while it plays on).
                match self.queued_transport() {
                    Some(t) => {
                        self.send_at(t, Command::Locate { tick });
                    }
                    None => self.send(Command::Locate { tick }),
                }
            }
        }
        match playing {
            Some(true) => match (ahead, timing) {
                (Some(t), Some(tm)) => {
                    self.timing.last_at = t;
                    let tick = self.locate;
                    self.send_at(t, Command::Locate { tick });
                    if self.send_at(t, Command::Play { count_in: tm.count_in }) {
                        self.starting += 1;
                    }
                    self.timing.beat0 = Some(tick as f64 / PPQ as f64);
                    self.start_state(origin);
                }
                _ => self.jump_to_beat(origin),
            },
            Some(false) => self.bridge_stop(ahead, origin),
            None => {}
        }
    }

    fn bridge_stop(&mut self, at: Option<f64>, origin: &str) {
        match at.or(self.queued_transport()) {
            Some(t) => {
                self.timing.last_at = t;
                self.send_at(t, Command::Stop);
            }
            None => self.send(Command::Stop),
        }
        self.timing.beat0 = None;
        self.stop_state(origin);
    }

    /// Start playing in phase with the authority: at its first bar line far
    /// enough ahead, from the song position it will be at then.
    fn jump_to_beat(&mut self, origin: &str) {
        let Some(offset) = self.clock_offset() else {
            tracing::warn!("jam: no clock estimate yet; starting at once");
            let tick = self.locate;
            self.send(Command::Locate { tick });
            if self.commands.push(Command::Play { count_in: 0 }).is_ok() {
                self.starting += 1;
            }
            self.start_state(origin);
            return;
        };
        let g = self.timing.grid;
        let at = g.next_bar(self.timing.clock.now() + offset + JUMP_AHEAD);
        let beat = g.beat_at(at);
        let song = (beat * PPQ as f64 + g.shift).round();
        // Bar lines run through a count-in (the song tick before the start
        // position): a bar line there starts the rest of the count-in, so
        // the song's start lands with the authority's.
        let count_in = (self.locate as f64 - song).max(0.0) as u32;
        let mut tick = if count_in > 0 { self.locate as u64 } else { song.max(0.0) as u64 };
        if count_in == 0
            && let Some((start, end)) = self.song_loop().map(|(s, e)| (s as u64, e as u64))
            && end > start
            && tick >= end
        {
            tick = start + (tick - start) % (end - start);
        }
        let t = at - offset;
        self.timing.last_at = self.timing.last_at.max(t);
        let sr = self.sample_rate as f64;
        self.send_at(t, Command::Locate { tick: tick.min(u32::MAX as u64) as u32 });
        if self.send_at(t, Command::Play { count_in }) {
            self.starting += 1;
        }
        // The beat clock goes on through loops; the song position wraps.
        // (The engine now starts from there; the next play locates first.)
        self.send_at(t, Command::BeatAnchor { from: (t * sr).round(), beat });
        // The song beat at the engine's tick 0, after any count-in.
        self.timing.beat0 = Some(beat + count_in as f64 / PPQ as f64);
        self.timing.relocations += 1;
        self.start_state(origin);
    }
}
