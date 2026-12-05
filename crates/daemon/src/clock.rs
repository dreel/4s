//! The session clock (RFC 0014): this daemon's engine sample clock as
//! seconds, readable from any thread.
//!
//! The audio thread stamps, at each callback, the session sample it is
//! about to hand out and the instant it does. A callback can run late,
//! never early, so the clock keeps the earliest line through the stamps
//! (`base`: the instant of session sample 0), letting it move later only
//! slowly (an audio clock a little slower than the system's), or at once
//! after a gap of over 20 ms (a machine that slept). Reading it is
//! lock-free.
//!
//! A bridge also estimates its offset to the authority's session clock
//! (`ClockSync`, fed by `clock.ping` exchanges on the link): authority
//! time = local time + offset.

use std::collections::VecDeque;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

fn start() -> Instant {
    static START: OnceLock<Instant> = OnceLock::new();
    *START.get_or_init(Instant::now)
}

fn nanos(at: Instant) -> i64 {
    at.saturating_duration_since(start()).as_nanos() as i64
}

/// How fast `base` may move later, per nanosecond: an audio clock up to
/// 0.01% slower than the system clock is followed.
const SLEW: f64 = 1e-4;
/// A callback this much later than the line is a jump (the device or the
/// machine stopped for a while: samples were lost), not lateness: the line
/// moves to it.
const JUMP: i64 = 20_000_000;

pub struct SessionClock {
    sr: f64,
    /// Nanoseconds (since `start`) at session sample 0.
    base: AtomicI64,
    /// When the last stamp was taken.
    last: AtomicI64,
    stamped: AtomicBool,
}

impl SessionClock {
    pub fn new(sample_rate: u32) -> Self {
        start();
        Self { sr: sample_rate as f64, base: AtomicI64::new(0), last: AtomicI64::new(0), stamped: AtomicBool::new(false) }
    }

    /// From the audio thread: session sample `sample` is handed out at `at`.
    /// No locks, no allocation.
    pub fn stamp(&self, sample: u64, at: Instant) {
        let now = nanos(at);
        let measured = now - (sample as f64 * 1e9 / self.sr) as i64;
        if !self.stamped.load(Ordering::Relaxed) {
            self.base.store(measured, Ordering::Relaxed);
            self.stamped.store(true, Ordering::Release);
        } else {
            let old = self.base.load(Ordering::Relaxed);
            let since = (now - self.last.load(Ordering::Relaxed)).max(0);
            let later = old + (since as f64 * SLEW) as i64;
            let base = if measured > later + JUMP { measured } else { measured.min(later) };
            self.base.store(base, Ordering::Relaxed);
        }
        self.last.store(now, Ordering::Relaxed);
    }

    /// Session time at `at`, in seconds.
    pub fn at(&self, at: Instant) -> f64 {
        (nanos(at) - self.base.load(Ordering::Relaxed)) as f64 / 1e9
    }

    /// Session time now, in seconds.
    pub fn now(&self) -> f64 {
        self.at(Instant::now())
    }

    /// The session sample at session time `t` (rounded to the nearest).
    pub fn sample(&self, t: f64) -> u64 {
        (t * self.sr).round().max(0.0) as u64
    }

    /// The Unix time of session time 0 (tests compare it across daemons on
    /// one machine).
    pub fn epoch_unix(&self) -> f64 {
        let unix = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
        unix - self.now()
    }
}

/// One `clock.ping` exchange, in seconds: local send, the authority's time
/// when it answered, local receive.
#[derive(Clone, Copy, Debug)]
pub struct Exchange {
    pub sent: f64,
    pub remote: f64,
    pub received: f64,
}

impl Exchange {
    pub fn rtt(&self) -> f64 {
        self.received - self.sent
    }
    pub fn offset(&self) -> f64 {
        self.remote - (self.sent + self.received) / 2.0
    }
}

/// A bridge's estimate of the authority's clock, from the exchanges of the
/// last minute with the lowest RTTs (their legs were the least delayed, so
/// the most even): the best one's offset, or, once the good ones span ten
/// seconds, a line through them (audio clocks drift apart by tens of ppm,
/// a millisecond in under a minute).
#[derive(Default)]
pub struct ClockSync {
    samples: VecDeque<Exchange>,
}

/// Exchanges kept: the last minute's.
const KEEP_SECS: f64 = 60.0;
/// Exchanges within this much of the best RTT count as good.
const GOOD_RTT: f64 = 0.0005;

impl ClockSync {
    pub fn add(&mut self, x: Exchange) {
        if x.rtt() < 0.0 {
            return;
        }
        self.samples.push_back(x);
        while self.samples.front().is_some_and(|s| x.received - s.received > KEEP_SECS) {
            self.samples.pop_front();
        }
    }

    pub fn clear(&mut self) {
        self.samples.clear();
    }

    pub fn len(&self) -> usize {
        self.samples.len()
    }

    /// The offset at local time `now`, and the best RTT.
    pub fn estimate(&self, now: f64) -> Option<(f64, f64)> {
        let best = self.samples.iter().min_by(|a, b| a.rtt().total_cmp(&b.rtt()))?;
        let good: Vec<&Exchange> = self.samples.iter().filter(|x| x.rtt() <= best.rtt() + GOOD_RTT).collect();
        let t = |x: &Exchange| (x.sent + x.received) / 2.0;
        let span = good.iter().map(|x| t(x)).fold(f64::NEG_INFINITY, f64::max) - good.iter().map(|x| t(x)).fold(f64::INFINITY, f64::min);
        if good.len() < 3 || span < 10.0 {
            return Some((best.offset(), best.rtt()));
        }
        let n = good.len() as f64;
        let mt = good.iter().map(|x| t(x)).sum::<f64>() / n;
        let mo = good.iter().map(|x| x.offset()).sum::<f64>() / n;
        let cov: f64 = good.iter().map(|x| (t(x) - mt) * (x.offset() - mo)).sum();
        let var: f64 = good.iter().map(|x| (t(x) - mt).powi(2)).sum();
        // Drift is tens of ppm; more is noise.
        let slope = (cov / var).clamp(-2e-4, 2e-4);
        Some((mo + slope * (now - mt), best.rtt()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Exchanges every second for a minute with a remote clock 3 s ahead
    /// and 50 ppm fast, over legs of 10 ms plus up to 20 ms of queueing
    /// each (drawn independently, so most exchanges are uneven). The
    /// estimate follows the drift (3 ms over the minute) to within half a
    /// millisecond.
    #[test]
    fn the_estimate_follows_drift_through_jitter() {
        let remote = |t: f64| 3.0 + t * (1.0 + 50e-6);
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut jitter = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            // Queueing: most packets near the minimum, some much later.
            0.010 + 0.020 * ((seed >> 11) as f64 / (1u64 << 53) as f64).powi(4)
        };
        let mut sync = ClockSync::default();
        for i in 0..60 {
            let sent = i as f64;
            let at = sent + jitter();
            let received = at + jitter();
            sync.add(Exchange { sent, remote: remote(at), received });
        }
        let now = 60.0;
        let (offset, rtt) = sync.estimate(now).unwrap();
        let err = (offset - (remote(now) - now)).abs();
        assert!(err < 0.0005, "offset off by {:.3} ms (best rtt {:.3} ms)", err * 1e3, rtt * 1e3);
    }
}
