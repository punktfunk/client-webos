//! Notices when the decoder falls behind for good, for the stream's on-screen warning.
//!
//! NDL queues compressed pictures without limit on this process's heap and reports an empty render
//! buffer while it does, so the only sign is the heap growing by the bytes that wait. Nothing here
//! touches the feed: skipping ahead only starts the same climb again.
//!
//! `held` is the heap in use, not resident memory: freed pages stay resident, which hides most of
//! every backlog after the first.
//!
//! The heap also grows when the menu opens or something leaks. Neither is a backlog: that grows by
//! less than half of what is fed (the slowest TV known still decodes 85 of 120 pictures), and not at
//! all below [`MIN_RATE`].
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

static BEHIND: AtomicBool = AtomicBool::new(false);

/// Whether the picture trails the stream right now.
pub(crate) fn decoder_behind() -> bool {
    BEHIND.load(Ordering::Relaxed)
}

/// Healthy 4K120 streams stayed within 1 MB of their base.
const TRIP_BYTES: u64 = 14 << 20;
/// Seconds. Over the 0.5 s one sample can add before it counts as foreign.
const TRIP_LAG: f64 = 0.7;
/// Caught up again once this little is left.
const CLEAR_BYTES: u64 = 7 << 20;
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
            suspect: false,
        }
    }

    /// Counts one fed access unit. `held` is only called when a sample is due.
    pub(super) fn note_fed(&mut self, now: Instant, au_len: usize, held: impl FnOnce() -> u64) {
        self.bytes += au_len as u64;
        let span = now - self.sampled;
        if span < SAMPLE {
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
        let behind = decoder_behind();
        let now_behind = self.sample(now, fed, held(), behind);
        if now_behind != behind {
            BEHIND.store(now_behind, Ordering::Relaxed);
            let queued_mb = self.last.saturating_sub(self.base) >> 20;
            if now_behind {
                let mbps = self.rate * 8.0 / 1e6;
                tracing::warn!("decoder fell behind: ~{queued_mb} MB queued at {mbps:.0} Mbps");
            } else {
                tracing::info!("decoder caught up: ~{queued_mb} MB queued");
            }
        }
    }

    fn sample(&mut self, now: Instant, fed: u64, held: u64, behind: bool) -> bool {
        let grown = held.saturating_sub(self.last);
        let foreign = if grown > fed / 2 { grown } else { 0 };
        self.last = held;
        if now < self.settled_at {
            self.base = held.min(self.base);
            return false;
        }
        self.base = held.min(self.base.saturating_add(foreign + LEAK));
        let over = held - self.base;
        if behind {
            return over > CLEAR_BYTES;
        }
        let past = self.rate > MIN_RATE && over > TRIP_BYTES && over as f64 / self.rate > TRIP_LAG;
        std::mem::replace(&mut self.suspect, past) && past
    }
}

/// The next stream, of any codec, starts level.
impl Drop for BacklogWatch {
    fn drop(&mut self) {
        BEHIND.store(false, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MB: f64 = (1 << 20) as f64;

    /// Samples once a second at `mbps` with `f(t)` MB held; returns the seconds spent behind.
    fn behind_at(mbps: f64, secs: u32, f: impl Fn(f64) -> f64) -> Vec<u32> {
        let t0 = Instant::now();
        let mut w = BacklogWatch::new(t0);
        w.rate = mbps * 1e6 / 8.0;
        let mut behind = false;
        (1..=secs)
            .filter(|s| {
                let held = (f(f64::from(*s)) * MB) as u64;
                behind = w.sample(t0 + SAMPLE * *s, w.rate as u64, held, behind);
                behind
            })
            .collect()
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
        assert!(behind_at(170.0, 300, |t| 72.0 + burst(t)).is_empty());
    }

    #[test]
    fn a_menu_or_a_leak_is_not_a_backlog() {
        for mbps in [4.0, 60.0, 110.0, 250.0] {
            let menu = |t: f64| if t > 20.0 { 140.0 } else { 80.0 };
            assert!(behind_at(mbps, 60, menu).is_empty(), "menu at {mbps}");
            let leak = |t: f64| 80.0 + t / 3600.0 * 50.0;
            assert!(behind_at(mbps, 7200, leak).is_empty(), "leak at {mbps}");
        }
    }

    /// The G6 on P1 gains 1.4 MB/s; here from 30 s to 90 s, after a menu took 40 MB, then it drains.
    #[test]
    fn a_backlog_lasts_until_it_has_drained() {
        let held = |t: f64| {
            let menu = if t > 20.0 { 40.0 } else { 0.0 };
            let queued = (t.min(90.0) - 30.0).max(0.0) * 1.4 - (t - 90.0).max(0.0) * 10.0;
            80.0 + menu + queued.max(0.0)
        };
        let behind = behind_at(170.0, 200, held);
        let (first, last) = (behind[0], behind[behind.len() - 1]);
        assert!((40..45).contains(&first), "{first}");
        assert!((95..99).contains(&last), "{last}");
        assert_eq!(behind.len() as u32, last - first + 1, "one unbroken spell");
    }
}
