//! Modulators (RFC 0010): devices whose outputs move parameters through
//! modulation routes. A modulator is built on the control side, handed to
//! the audio thread, and dropped back on the control side, as instruments
//! and effects are. `advance` must not allocate.

use crate::params::{cont, toggle};
use fours_protocol::{DeviceType, KnobPage, ParamInfo, ParamKind};
use std::f32::consts::TAU;

/// What a modulator may follow: the tempo, a beat clock that runs from
/// play (synced LFOs follow it), and the session clock (free LFOs do).
/// Both are functions of the session time, so every replica's modulators
/// agree whenever they started (RFC 0014).
#[derive(Clone, Copy, Debug)]
pub struct ModContext {
    pub sr: f32,
    pub tempo: f32,
    /// Beats since the song's tick 0 at the start of this block.
    pub beat: f64,
    /// The session sample this block starts at.
    pub session: u64,
}

pub trait Modulator: Send {
    fn set_param(&mut self, index: usize, value: f32);
    /// Advance to a block of `frames` frames starting at `ctx.session`;
    /// outputs then hold this block's values (taken at its start).
    fn advance(&mut self, frames: usize, ctx: &ModContext);
    /// Output `k` (0-based), -1..1.
    fn output(&self, k: usize) -> f32;
    /// Where output `k`'s free-running phase is anchored to the session
    /// clock, if it has one: `(from, cycles, hz)` (see `Lfo::anchor`). A
    /// jam's snapshot carries it (RFC 0014).
    fn anchor(&self, _k: usize) -> Option<(f64, f64, f64)> {
        None
    }
    /// Anchor output `k` (a replica joining a jam).
    fn set_anchor(&mut self, _k: usize, _anchor: (f64, f64, f64)) {}
}

/// LFOs in an `lfo` device.
pub const LFOS: usize = 4;
/// Parameters per LFO: shape, sync, rate, division, phase.
const LFO_PARAMS: usize = 5;

/// LFO shapes: sine, triangle, saw up, saw down, square, sample and hold.
pub const SHAPES: usize = 6;

/// Synced LFO periods, in beats: 1/16, 1/8, 1/4, 1/2, a bar, two bars,
/// four bars.
pub const PERIODS: [f64; 7] = [0.25, 0.5, 1.0, 2.0, 4.0, 8.0, 16.0];

/// Parameters of a modulator with id `id`, in index order.
pub fn params(kind: DeviceType, id: &str) -> Vec<ParamInfo> {
    debug_assert_eq!(kind, DeviceType::Lfo);
    let int = |path: String, label: String, max: i32, default: f64| ParamInfo {
        path,
        label,
        kind: ParamKind::Integer { min: 0, max },
        default,
        unit: None,
    };
    (1..=LFOS)
        .flat_map(|k| {
            let mut sync = toggle(format!("{id}.{k}.sync"), format!("LFO {k} Sync"));
            sync.default = 1.0;
            [
                int(format!("{id}.{k}.shape"), format!("LFO {k} Shape"), SHAPES as i32 - 1, 0.0),
                sync,
                cont(format!("{id}.{k}.rate"), format!("LFO {k} Rate"), 0.0, 1.0, 0.5, None),
                int(format!("{id}.{k}.division"), format!("LFO {k} Division"), PERIODS.len() as i32 - 1, 4.0),
                cont(format!("{id}.{k}.phase"), format!("LFO {k} Phase"), 0.0, 1.0, 0.0, None),
            ]
        })
        .collect()
}

/// A knob page per LFO.
pub fn knob_pages(kind: DeviceType, id: &str) -> Vec<KnobPage> {
    let p = params(kind, id);
    (0..LFOS)
        .map(|k| KnobPage {
            id: format!("lfo{}", k + 1),
            label: format!("LFO {}", k + 1),
            params: p[k * LFO_PARAMS..(k + 1) * LFO_PARAMS].iter().map(|x| x.path.clone()).collect(),
        })
        .collect()
}

/// Its outputs' names, `<id>.1` ...
pub fn outputs(kind: DeviceType, id: &str) -> Vec<String> {
    debug_assert_eq!(kind, DeviceType::Lfo);
    (1..=LFOS).map(|k| format!("{id}.{k}")).collect()
}

pub fn make(kind: DeviceType) -> Box<dyn Modulator> {
    debug_assert_eq!(kind, DeviceType::Lfo);
    let mut m = Box::new(LfoBank::default());
    for (i, p) in params(kind, "x").iter().enumerate() {
        m.set_param(i, p.default as f32);
    }
    m
}

#[derive(Clone, Copy, Default)]
struct Lfo {
    shape: u8,
    sync: bool,
    rate: f32,
    division: usize,
    phase: f32,
    /// A free LFO's cycles (not wrapped) are `cycles + hz * (s - from) /
    /// sr` at session sample `s`: `(from, cycles, hz)`. It starts at 0 at
    /// session sample 0 and moves only when the rate changes, keeping the
    /// phase continuous. `from` may be before this engine's sample 0 (an
    /// anchor a jam's authority set before this replica started).
    anchor: Option<(f64, f64, f64)>,
    out: f32,
}

/// Four LFOs.
#[derive(Default)]
pub struct LfoBank {
    lfos: [Lfo; LFOS],
}

/// A sample-and-hold value, -1..1, for cycle `cycle` of LFO `k`: the same
/// for that cycle on every replica, whatever came before (RFC 0014).
fn held(k: usize, cycle: i64) -> f32 {
    let h = crate::dsp::mix64(crate::dsp::mix64(0x5a4d_0000 + k as u64) ^ cycle as u64);
    (h >> 40) as f32 / (1u64 << 24) as f32 * 2.0 - 1.0
}

fn wave(shape: u8, x: f32) -> f32 {
    match shape {
        1 => 1.0 - 4.0 * (x - 0.5).abs(),
        2 => 2.0 * x - 1.0,
        3 => 1.0 - 2.0 * x,
        4 => {
            if x < 0.5 {
                1.0
            } else {
                -1.0
            }
        }
        _ => (TAU * x).sin(),
    }
}

impl Modulator for LfoBank {
    fn set_param(&mut self, index: usize, value: f32) {
        let Some(l) = self.lfos.get_mut(index / LFO_PARAMS) else { return };
        match index % LFO_PARAMS {
            0 => l.shape = value.round().clamp(0.0, (SHAPES - 1) as f32) as u8,
            1 => l.sync = value >= 0.5,
            2 => l.rate = value.clamp(0.0, 1.0),
            3 => l.division = (value.round().max(0.0) as usize).min(PERIODS.len() - 1),
            _ => l.phase = value.clamp(0.0, 1.0),
        }
    }

    fn advance(&mut self, _frames: usize, ctx: &ModContext) {
        for (k, l) in self.lfos.iter_mut().enumerate() {
            // Cycles so far: from the beat clock when synced, else from the
            // session clock.
            let cycles = if l.sync {
                ctx.beat / PERIODS[l.division]
            } else {
                // 0.01 Hz .. 20 Hz.
                let hz = 0.01 * 2000f64.powf(l.rate as f64);
                let at = |(from, cycles, hz): (f64, f64, f64)| cycles + hz * (ctx.session as f64 - from) / ctx.sr as f64;
                let anchor = match l.anchor {
                    Some(a) if a.2 != hz => (ctx.session as f64, at(a), hz),
                    Some(a) => a,
                    None => (0.0, 0.0, hz),
                };
                l.anchor = Some(anchor);
                at(anchor)
            };
            let t = cycles + l.phase as f64;
            l.out = if l.shape == 5 { held(k, t.floor() as i64) } else { wave(l.shape, t.rem_euclid(1.0) as f32) };
        }
    }

    fn output(&self, k: usize) -> f32 {
        self.lfos.get(k).map_or(0.0, |l| l.out)
    }

    fn anchor(&self, k: usize) -> Option<(f64, f64, f64)> {
        self.lfos.get(k).filter(|l| !l.sync).and_then(|l| l.anchor)
    }

    fn set_anchor(&mut self, k: usize, anchor: (f64, f64, f64)) {
        if let Some(l) = self.lfos.get_mut(k) {
            l.anchor = Some(anchor);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(beat: f64, session: u64) -> ModContext {
        ModContext { sr: 1000.0, tempo: 120.0, beat, session }
    }

    /// A synced sine LFO at one bar starts at 0, peaks a beat in, and is
    /// back at 0 half a bar in.
    #[test]
    fn synced_lfo_follows_the_beat_clock() {
        let mut m = make(DeviceType::Lfo);
        let mut at = |beat: f64| {
            m.advance(1, &ctx(beat, 0));
            m.output(0)
        };
        assert!(at(0.0).abs() < 1e-5);
        assert!((at(1.0) - 1.0).abs() < 1e-5);
        assert!(at(2.0).abs() < 1e-4);
        assert!((at(3.0) + 1.0).abs() < 1e-5);
    }

    /// Sample and hold takes a new value once a cycle, free or synced, and
    /// the value for a cycle is the same whatever came before it.
    #[test]
    fn sample_and_hold_changes_once_a_cycle() {
        let mut m = make(DeviceType::Lfo);
        m.set_param(0, 5.0); // shape: sample and hold
        m.set_param(1, 0.0); // free
        m.set_param(2, 0.0); // 0.01 Hz: one cycle per 100 s
        m.advance(1, &ctx(0.0, 0));
        let first = m.output(0);
        assert!(first != 0.0, "the first block samples");
        m.advance(1, &ctx(0.0, 1000));
        assert_eq!(m.output(0), first, "held within the cycle");
        m.advance(1, &ctx(0.0, 100_500));
        let second = m.output(0);
        assert!(second != first, "a new value the next cycle");
        // Another bank that only starts in the second cycle has its value.
        let mut late = make(DeviceType::Lfo);
        late.set_param(0, 5.0);
        late.set_param(1, 0.0);
        late.set_param(2, 0.0);
        late.advance(1, &ctx(0.0, 150_000));
        assert_eq!(late.output(0), second);
        // Synced: one value per period, from the first one.
        let mut s = make(DeviceType::Lfo);
        s.set_param(0, 5.0);
        s.advance(1, &ctx(0.5, 0));
        let a = s.output(0);
        assert!(a != 0.0);
        s.advance(1, &ctx(3.9, 0));
        assert_eq!(s.output(0), a);
        s.advance(1, &ctx(4.1, 0));
        assert!(s.output(0) != a);
        // The four LFOs draw different values.
        s.set_param(LFO_PARAMS, 5.0);
        s.advance(1, &ctx(4.1, 0));
        assert!(s.output(1) != s.output(0));
    }

    /// A free LFO's phase is a function of the session clock: one that ran
    /// from the start and one made later agree. A rate change keeps the
    /// phase where it was and goes on from there.
    #[test]
    fn free_lfo_phase_follows_the_session_clock() {
        let free = |rate: f32| {
            let mut m = make(DeviceType::Lfo);
            m.set_param(1, 0.0);
            m.set_param(2, rate);
            m
        };
        let mut early = free(0.5);
        for i in 0..1000u64 {
            early.advance(37, &ctx(0.0, i * 37));
        }
        let mut late = free(0.5);
        late.advance(64, &ctx(0.0, 999 * 37));
        assert_eq!(early.output(0), late.output(0));
        // A faster rate from here: no jump at the change.
        let before = early.output(0);
        early.set_param(2, 0.6);
        early.advance(1, &ctx(0.0, 999 * 37));
        assert_eq!(early.output(0), before);
        early.advance(1, &ctx(0.0, 999 * 37 + 5));
        assert!(early.output(0) != before);
    }

    /// Every shape stays in -1..1.
    #[test]
    fn shapes_stay_in_range() {
        for shape in 0..SHAPES {
            let mut m = make(DeviceType::Lfo);
            m.set_param(0, shape as f32);
            for i in 0..200 {
                m.advance(64, &ModContext { sr: 48000.0, tempo: 120.0, beat: i as f64 * 0.07, session: i * 64 });
                assert!(m.output(0).abs() <= 1.0, "shape {shape}");
            }
        }
    }
}
