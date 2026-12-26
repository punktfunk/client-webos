//! Notices when the decoder falls behind for good, for the stream's on-screen notice.
//!
//! NDL queues compressed pictures without limit on this process's heap and no call reports them, so
//! the only sign is the heap growing by the bytes that wait. Nothing here touches the feed: skipping
//! ahead only starts the same climb again.
//!
//! `held` is the heap in use, not resident memory: freed pages stay resident, which hides most of
//! every backlog after the first.
//!
//! The heap also grows when a menu opens or something leaks. A menu grows it once, by a lot; what
//! grows by a lot in the next sample too is a backlog.
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

static BEHIND: AtomicBool = AtomicBool::new(false);

/// Whether the decoder has fallen behind since it was loaded.
pub(crate) fn decoder_fell_behind() -> bool {
    BEHIND.load(Ordering::Relaxed)
}

/// Healthy 4K120 streams stayed within 1 MB of their base.
const TRIP_BYTES: u64 = 14 << 20;
/// Seconds of stream.
const TRIP_LAG: f64 = 0.7;
/// Bytes per second (40 Mbps). The slowest stream measured still showed every frame at 63 Mbps.
const MIN_RATE: f64 = 5e6;
/// Growth per sample put down to a leak: ~58 MB an hour. The slowest backlog seen grew 15x faster.
const LEAK: u64 = 16 << 10;
const SETTLE: Duration = Duration::from_secs(4);
/// Reading the heap costs the feed thread ~0.7 ms.
const SAMPLE: Duration = Duration::from_secs(1);

pub(super) struct BacklogWatch {
    settled_at: Instant,
    sampled: Instant,
    /// Fed bytes since `sampled`, folded into `rate`.
    bytes: u64,
    /// Bytes per second.
    rate: f64,
    /// The healthy level, and the last reading.
    base: u64,
    last: u64,
    /// The last sample grew by more than half of what was fed.
    jumped: bool,
    /// What it grew by, until the next sample tells a menu from a backlog.
    unsure: u64,
    /// The last sample was past the trip point; the next one confirms it.
    suspect: bool,
}

impl BacklogWatch {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            settled_at: now + SETTLE,
            sampled: now,
            bytes: 0,
            rate: 0.0,
            base: u64::MAX,
            last: u64::MAX,
            jumped: false,
            unsure: 0,
            suspect: false,
        }
    }

    /// Counts one access unit NDL took. `held` is only called when a sample is due, and never again
    /// once the decoder fell behind.
    pub(super) fn note_fed(&mut self, now: Instant, au_len: usize, held: impl FnOnce() -> u64) {
        self.bytes += au_len as u64;
        let span = now - self.sampled;
        if span < SAMPLE || decoder_fell_behind() {
            return;
        }
        self.sampled = now;
        let fed = std::mem::take(&mut self.bytes);
        let inst = fed as f64 / span.as_secs_f64();
        self.rate = if self.rate == 0.0 {
            inst
        } else {
            self.rate * 0.6 + inst * 0.4
        };
        if self.sample(now, fed, held()) {
            BEHIND.store(true, Ordering::Relaxed);
            let queued_mb = (self.last - self.base) >> 20;
            let mbps = self.rate * 8.0 / 1e6;
            tracing::warn!("decoder fell behind: ~{queued_mb} MB queued at {mbps:.0} Mbps");
        }
    }

    /// Whether the decoder is behind for good, from `held` bytes after `fed` more went in.
    fn sample(&mut self, now: Instant, fed: u64, held: u64) -> bool {
        let grown = held.saturating_sub(self.last);
        self.last = held;
        if now < self.settled_at {
            self.base = held;
            return false;
        }
        let jumped = grown > fed / 2;
        // A jump that ended after one sample was something else's memory: it joins the base.
        let foreign = if jumped { 0 } else { self.unsure };
        self.unsure = if jumped && !self.jumped { grown } else { 0 };
        self.jumped = jumped;
        self.base = held.min(self.base.saturating_add(foreign + LEAK));
        let over = held - self.base;
        let past = self.rate > MIN_RATE && over > TRIP_BYTES && over as f64 / self.rate > TRIP_LAG;
        std::mem::replace(&mut self.suspect, past) && past
    }
}

/// The next load, of any codec, starts level.
impl Drop for BacklogWatch {
    fn drop(&mut self) {
        BEHIND.store(false, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MB: f64 = (1 << 20) as f64;

    /// Samples once a second at `mbps` with `f(t)` MB held; the second it is found behind.
    fn behind_at(mbps: f64, secs: u32, f: impl Fn(f64) -> f64) -> Option<u32> {
        let t0 = Instant::now();
        let mut w = BacklogWatch::new(t0);
        w.rate = mbps * 1e6 / 8.0;
        let fed = w.rate as u64;
        (1..=secs).find(|s| w.sample(t0 + SAMPLE * *s, fed, (f(f64::from(*s)) * MB) as u64))
    }

    #[test]
    fn a_short_burst_is_not_a_backlog() {
        // 20 MB arrives over two samples after a network stall, and is shown at once.
        let burst = |t: f64| {
            if (60.0..62.0).contains(&t) {
                (t - 59.0) * 10.0
            } else {
                0.0
            }
        };
        assert_eq!(behind_at(170.0, 300, |t| 72.0 + burst(t)), None);
    }

    #[test]
    fn a_menu_or_a_leak_is_not_a_backlog() {
        for mbps in [4.0, 60.0, 110.0, 250.0] {
            let menu = |t: f64| if t > 20.0 { 140.0 } else { 80.0 };
            assert_eq!(behind_at(mbps, 60, menu), None, "menu at {mbps}");
            let leak = |t: f64| 80.0 + t / 3600.0 * 50.0;
            assert_eq!(behind_at(mbps, 7200, leak), None, "leak at {mbps}");
        }
    }

    /// The start of a stream takes memory of its own, which the lowest reading would leave out.
    #[test]
    fn what_the_start_took_is_not_a_backlog() {
        assert_eq!(behind_at(170.0, 600, |t| 60.0 + t.min(3.0) * 15.0), None);
    }

    /// The G6 on P1 gains 1.4 MB/s; here from 30 s, after a menu took 40 MB.
    #[test]
    fn a_slow_backlog_is_found() {
        let held = |t: f64| 80.0 + if t > 20.0 { 40.0 } else { 0.0 } + (t - 30.0).max(0.0) * 1.4;
        let at = behind_at(170.0, 200, held).unwrap();
        assert!((40..45).contains(&at), "{at}");
    }

    /// A decoder that takes a third of the stream grows the heap by more than half of it, every
    /// sample, from the first picture or from later on.
    #[test]
    fn a_decoder_far_too_slow_is_found() {
        for (from, by) in [(0.0, 8), (30.0, 35)] {
            for mbps in [50.0, 170.0] {
                let gain = mbps / 8.0 * 1e6 / MB * 2.0 / 3.0;
                let at = behind_at(mbps, 60, |t| 80.0 + (t - from).max(0.0) * gain).unwrap();
                assert!(at <= by, "{at} at {mbps} from {from}");
            }
        }
    }
}
