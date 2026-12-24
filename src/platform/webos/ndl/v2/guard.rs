//! Skips ahead when the decoder falls behind for good.
//!
//! NDL queues compressed pictures without limit inside this process and reports an empty render
//! buffer while it does, so the only sign is resident memory climbing by the bytes that wait.
//! Past [`TRIP_BYTES`] and [`TRIP_LAG`] the feed stops until the decoder has caught up, then
//! restarts on a fresh keyframe. The audio plane is never touched.
//!
//! Resident memory also grows when the menu opens or something leaks. A backlog can grow no faster
//! than the stream feeds it, and no decoder falls behind below [`MIN_RATE`], so neither is one.
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Set by the guard, taken by the stream loop, which owns the client handle.
static KEYFRAME_WANTED: AtomicBool = AtomicBool::new(false);

pub(crate) fn take_keyframe_request() -> bool {
    KEYFRAME_WANTED.swap(false, Ordering::Relaxed)
}

/// Healthy streams were seen to settle up to ~17 MB above their first seconds.
const TRIP_BYTES: u64 = 28 << 20;
const TRIP_LAG: Duration = Duration::from_millis(1200);
/// Bytes per second (40 Mbps). The slowest stream measured still showed every frame at 63 Mbps.
const MIN_RATE: f64 = 5e6;
/// Growth per sample put down to a leak: ~58 MB an hour. The slowest backlog seen grew 15x faster.
const LEAK: u64 = 4 << 10;
const SETTLE: Duration = Duration::from_secs(4);
const SAMPLE: Duration = Duration::from_millis(250);
/// Consecutive samples past the trip point.
const STREAK: u32 = 6;
const MAX_DRAIN: Duration = Duration::from_secs(6);
const KEYFRAME_RETRY: Duration = Duration::from_millis(200);

enum State {
    /// Learning the healthy level.
    Settling {
        until: Instant,
        low: u64,
    },
    Watching {
        base: u64,
        last: u64,
        streak: u32,
    },
    Draining {
        until: Instant,
    },
    AwaitKeyframe {
        asked: Instant,
    },
}

pub(super) struct BacklogGuard {
    state: State,
    sampled: Instant,
    /// Fed bytes since `sampled`, folded into `rate`.
    bytes: u64,
    /// Bytes per second.
    rate: f64,
}

impl BacklogGuard {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            state: Self::settling(now),
            sampled: now,
            bytes: 0,
            rate: 0.0,
        }
    }

    fn settling(now: Instant) -> State {
        State::Settling {
            until: now + SETTLE,
            low: u64::MAX,
        }
    }

    /// Whether this access unit goes to the decoder. `rss` is only called when a sample is due.
    pub(super) fn admit(
        &mut self,
        now: Instant,
        au_len: usize,
        keyframe: bool,
        rss: impl FnOnce() -> Option<u64>,
    ) -> bool {
        match self.state {
            State::Draining { until } if now < until => return false,
            State::Draining { .. } => {
                KEYFRAME_WANTED.store(true, Ordering::Relaxed);
                self.state = State::AwaitKeyframe { asked: now };
                return false;
            }
            State::AwaitKeyframe { asked } if !keyframe => {
                if now - asked > KEYFRAME_RETRY {
                    KEYFRAME_WANTED.store(true, Ordering::Relaxed);
                    self.state = State::AwaitKeyframe { asked: now };
                }
                return false;
            }
            State::AwaitKeyframe { .. } => {
                tracing::info!("decoder backlog: caught up, resuming on a keyframe");
                self.state = Self::settling(now);
                self.sampled = now;
                self.bytes = 0;
            }
            State::Settling { .. } | State::Watching { .. } => {}
        }
        self.bytes += au_len as u64;
        let span = now - self.sampled;
        if span < SAMPLE {
            return true;
        }
        let inst = self.bytes as f64 / span.as_secs_f64();
        self.rate = if self.rate == 0.0 {
            inst
        } else {
            self.rate * 0.8 + inst * 0.2
        };
        self.sampled = now;
        let fed = std::mem::take(&mut self.bytes);
        let Some(rss) = rss() else { return true };
        match &mut self.state {
            State::Settling { until, low } => {
                *low = rss.min(*low);
                if now >= *until {
                    self.state = State::Watching {
                        base: *low,
                        last: rss,
                        streak: 0,
                    };
                }
            }
            State::Watching { base, last, streak } => {
                // A quarter over covers allocator overhead.
                let foreign = rss.saturating_sub(*last).saturating_sub(fed + fed / 4);
                *last = rss;
                *base = rss.min(*base + foreign + LEAK);
                let over = rss - *base;
                let lag = over as f64 / self.rate.max(1.0);
                *streak = if self.rate > MIN_RATE && over > TRIP_BYTES && lag > TRIP_LAG.as_secs_f64() {
                    *streak + 1
                } else {
                    0
                };
                if *streak >= STREAK {
                    let drain = Duration::from_secs_f64(lag.min(MAX_DRAIN.as_secs_f64()));
                    tracing::warn!(
                        "decoder backlog: ~{} MB (~{:.1} s) queued, skipping ahead",
                        over >> 20,
                        lag
                    );
                    self.state = State::Draining { until: now + drain };
                    return false;
                }
            }
            State::Draining { .. } | State::AwaitKeyframe { .. } => {}
        }
        true
    }
}

/// Whether an Annex-B HEVC access unit holds an IRAP picture. Stops at the first slice.
pub(super) fn hevc_keyframe(au: &[u8]) -> bool {
    let mut i = 0;
    while i + 3 < au.len() {
        if au[i] == 0 && au[i + 1] == 0 && au[i + 2] == 1 {
            let kind = (au[i + 3] >> 1) & 0x3f;
            if kind < 32 {
                return (16..=23).contains(&kind);
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    const MB: u64 = 1 << 20;

    /// Feeds 120 fps for `secs` at `au` bytes with RSS from `f(t)`; returns the refused count.
    fn run(g: &mut BacklogGuard, t0: Instant, from: f64, secs: f64, key: bool, f: impl Fn(f64) -> u64) -> u32 {
        run_at(g, t0, from, secs, key, 120_000, f)
    }

    fn run_at(
        g: &mut BacklogGuard,
        t0: Instant,
        from: f64,
        secs: f64,
        key: bool,
        au: usize,
        f: impl Fn(f64) -> u64,
    ) -> u32 {
        let n = (secs * 120.0) as u32;
        (0..n)
            .filter(|i| {
                let t = from + f64::from(*i) / 120.0;
                !g.admit(t0 + Duration::from_secs_f64(t), au, key, || Some(f(t)))
            })
            .count() as u32
    }

    #[test]
    fn a_level_or_settling_stream_is_never_cut() {
        let t0 = Instant::now();
        let mut g = BacklogGuard::new(t0);
        // The worst healthy climb seen: +17 MB, then flat.
        assert_eq!(
            run(&mut g, t0, 0.0, 120.0, false, |t| 72 * MB
                + ((t * 1.0).min(17.0) * MB as f64) as u64),
            0
        );
    }

    #[test]
    fn a_menu_or_a_leak_is_not_a_backlog() {
        // 4 Mbps (a still menu), 60 Mbps, 110 Mbps.
        for au in [4_200, 62_500, 115_000] {
            let t0 = Instant::now();
            let mut g = BacklogGuard::new(t0);
            // +60 MB within half a second at 20 s.
            let menu = |t: f64| 80 * MB + ((t - 20.0).clamp(0.0, 0.5) * 120.0 * MB as f64) as u64;
            assert_eq!(run_at(&mut g, t0, 0.0, 60.0, false, au, menu), 0, "menu at {au}");
            let t0 = Instant::now();
            let mut g = BacklogGuard::new(t0);
            // 50 MB an hour.
            let leak = |t: f64| 80 * MB + (t / 3600.0 * 50.0 * MB as f64) as u64;
            assert_eq!(run_at(&mut g, t0, 0.0, 7200.0, false, au, leak), 0, "leak at {au}");
        }
    }

    #[test]
    fn a_backlog_is_still_caught_after_a_menu_opened() {
        let t0 = Instant::now();
        let mut g = BacklogGuard::new(t0);
        let f = |t: f64| {
            let menu = if t > 20.0 { 40.0 } else { 0.0 };
            80 * MB + ((menu + (t - 30.0).max(0.0) * 1.4) * MB as f64) as u64
        };
        assert_eq!(run(&mut g, t0, 0.0, 40.0, false, f), 0);
        assert!(run(&mut g, t0, 40.0, 30.0, false, f) > 0);
    }

    #[test]
    fn a_growing_backlog_drains_then_resumes_only_on_a_keyframe() {
        let t0 = Instant::now();
        let mut g = BacklogGuard::new(t0);
        assert!(run(&mut g, t0, 0.0, 60.0, false, |t| 80 * MB + (t * 1.4 * MB as f64) as u64) > 0);
        assert!(!g.admit(t0 + Duration::from_secs_f64(60.1), 100, false, || None));
        assert!(take_keyframe_request());
        assert!(g.admit(t0 + Duration::from_secs_f64(60.2), 100, true, || None));
        assert!(g.admit(t0 + Duration::from_secs_f64(60.3), 100, false, || None));
    }

    #[test]
    fn keyframes_are_read_past_parameter_sets() {
        assert!(hevc_keyframe(&[
            0, 0, 0, 1, 0x40, 1, 9, 0, 0, 1, 0x42, 1, 0, 0, 1, 0x26, 1, 7
        ]));
        assert!(!hevc_keyframe(&[0, 0, 0, 1, 0x46, 1, 9, 0, 0, 1, 0x02, 1, 7]));
    }
}
