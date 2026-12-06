//! Real-time wrapper: the audio thread owns an `RtEngine` and talks to the
//! control side only through lock-free SPSC ring buffers.

use crate::engine::{Command, Engine, Feedback, MAX_TIMED, Returned, Timed};
use rtrb::{Consumer, Producer, RingBuffer};

/// Capacity of the ring that hands removed instruments and effects back to
/// the control side. The control side never has more than this many in flight (see
/// `Core`), so the audio thread's push always has room.
pub const RETURN_CAPACITY: usize = 4 * fours_protocol::MAX_INSTRUMENTS + 2 * fours_protocol::MAX_EFFECTS;

/// Capacity of the command ring.
pub const COMMAND_CAPACITY: usize = fours_protocol::MAX_CLIPS * fours_protocol::MAX_EVENTS
    + fours_protocol::MAX_INSTRUMENTS * fours_protocol::MAX_PLACEMENTS
    + fours_protocol::MAX_CLIPS * fours_protocol::MAX_LANES * (fours_protocol::MAX_LANE_POINTS + 1)
    + 8192;

pub struct RtEngine {
    engine: Engine,
    commands: Consumer<Command>,
    timed: Consumer<Timed>,
    feedback: Producer<Feedback>,
    returns: Producer<Returned>,
}

/// Control-side ends of the queues.
pub struct EngineLink {
    pub commands: Producer<Command>,
    /// Commands for a session sample (RFC 0014): applied at that frame.
    pub timed: Producer<Timed>,
    pub feedback: Consumer<Feedback>,
    /// Removed instruments and effects, to be dropped off the audio thread.
    pub returns: Consumer<Returned>,
}

impl RtEngine {
    pub fn new(engine: Engine) -> (RtEngine, EngineLink) {
        // Room for a whole project load: every clip full (`MAX_CLIPS *
        // MAX_EVENTS` events), every arrangement full, and parameters.
        let (cp, cc) = RingBuffer::new(COMMAND_CAPACITY);
        let (tp, tc) = RingBuffer::new(MAX_TIMED);
        let (fp, fc) = RingBuffer::new(8192);
        let (rp, rc) = RingBuffer::new(RETURN_CAPACITY);
        (
            RtEngine { engine, commands: cc, timed: tc, feedback: fp, returns: rp },
            EngineLink { commands: cp, timed: tp, feedback: fc, returns: rc },
        )
    }

    pub fn sample_rate(&self) -> u32 {
        self.engine.sample_rate()
    }

    /// The engine's session sample clock: what it has rendered so far.
    pub fn session_sample(&self) -> u64 {
        self.engine.session_sample()
    }

    /// The session sample of the next frame `process` hands out.
    pub fn handed_out(&self) -> u64 {
        self.engine.handed_out()
    }

    /// How long rendered audio takes to reach the listener (from the audio
    /// backend's timestamps); recording places live notes by it.
    pub fn set_output_latency(&mut self, secs: f64) {
        self.engine.set_output_latency(secs);
    }

    /// Apply pending commands (timed ones wait for their frame), then
    /// render. Call from the audio callback.
    pub fn process(&mut self, out: &mut [f32], channels: usize) {
        let fb = &mut self.feedback;
        let mut emit = |f: Feedback| {
            // Dropping feedback when the control side is behind is fine;
            // audio must never wait.
            let _ = fb.push(f);
        };
        let returns = &mut self.returns;
        let mut hand_back = |old: Returned| {
            if let Err(rtrb::PushError::Full(old)) = returns.push(old) {
                // Cannot happen while the control side keeps its in-flight
                // budget (which must count timed commands that hand things
                // back, once anything sends them live). Never free on the
                // audio thread: leak instead.
                std::mem::forget(old);
            }
        };
        while let Ok(cmd) = self.commands.pop() {
            if let Some(old) = self.engine.apply(cmd, &mut emit) {
                hand_back(old);
            }
        }
        while let Ok(t) = self.timed.pop() {
            if let Some(old) = self.engine.schedule(t.at, t.cmd, &mut emit) {
                hand_back(old);
            }
        }
        self.engine.render(out, channels, &mut emit);
        while let Some(old) = self.engine.take_returned() {
            hand_back(old);
        }
    }
}
