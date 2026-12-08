//! What the stage does when a picture cannot be trusted: which access units reach the decoder
//! after a loss, and the play-error policy. The freeze, the acknowledgements and every ask are
//! core's (`NativeClient::recovery_on_au`); this decides only what NDL is fed.
//!
//! Separated from the feed path so the ~20 lines that actually stamp and submit a picture can be
//! read against the reference implementation without paging through recovery.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use punktfunk_core::reanchor::{AuAdmission, DecoderClass, Resume};

use crate::core::media::{NotReady, VideoSink, VideoSinkCaps};
use crate::session::timeline::ms;
use crate::session::StreamStats;

use super::{FrameFlags, SinkResult};

/// What [`Recovery::gate`] decided about this frame.
pub(super) enum HoldGate {
    /// Feed it.
    Feed,
    /// Feed it across a hole in the stream: a loss ends here. The timeline just jumped, so the
    /// caller re-anchors its mapping before feeding.
    Resume,
    /// Keep it off the decoder, and report this instead.
    Skip(SinkResult),
}

/// Which access units NDL takes after a loss, and how long the picture stood still for it.
pub(super) struct Recovery {
    stats: Arc<StreamStats>,
    /// Core's receiver rule. NDL shows every picture it decodes, so a withheld AU is the only
    /// freeze there is: the punch-through plane keeps the last picture fed.
    rule: AuAdmission,
    class: DecoderClass,
    /// The AU whose later pieces are withheld with its head.
    skipping: Option<u32>,
    /// NDL refused an AU: the ones behind it may name it, so the next head counts as a gap.
    decoder_lost: bool,
    /// `Some` for exactly as long as AUs are withheld.
    hold_started: Option<Instant>,
    /// Holds BEGUN and total time held, both session totals the heartbeat differences. The live
    /// `holding` flag is a snapshot and cannot see a hold that started and ended between two
    /// heartbeats — which is exactly the shape a stutter report is about.
    holds: u64,
    held: Duration,
}

impl Recovery {
    pub(super) fn new(stats: Arc<StreamStats>, class: DecoderClass) -> Self {
        // The stats outlive a decoder reload; a hold the old stage never lifted is not this one's.
        stats.holding.store(false, Ordering::Relaxed);
        Self {
            stats,
            rule: AuAdmission::default(),
            class,
            skipping: None,
            decoder_lost: false,
            hold_started: None,
            holds: 0,
            held: Duration::ZERO,
        }
    }

    pub(super) fn holding(&self) -> bool {
        self.hold_started.is_some()
    }

    fn begin_hold(&mut self) {
        self.stats.holding.store(true, Ordering::Relaxed);
        if self.hold_started.is_none() {
            self.hold_started = Some(Instant::now());
            self.holds += 1;
        }
    }

    pub(super) fn hold_totals(&self) -> (u64, Duration) {
        // A hold still running counts its time so far, or a long one would read as zero until it
        // lifted.
        let running = self.hold_started.map_or(Duration::ZERO, |t| t.elapsed());
        (self.holds, self.held + running)
    }

    /// Run before every feed. A loss withholds each AU until one the decoder can restart on: an
    /// IDR, the host's anchor, or the start of a refresh wave on a decoder a wave heals. The wave
    /// then overwrites the damage frame by frame, in view. No flush on the way in: NDL's queue
    /// holds good frames, and a flush costs the audio plane (docs/NOTES.md § "NDL's audio plane").
    pub(super) fn gate(&mut self, flags: &FrameFlags) -> HoldGate {
        if !flags.head {
            return if self.skipping == Some(flags.index) {
                HoldGate::Skip(SinkResult::Held)
            } else {
                HoldGate::Feed
            };
        }
        let gap = flags.gap.max(u32::from(std::mem::take(&mut self.decoder_lost)));
        let step = self.rule.note(flags.index, gap, flags.wire, self.class, None);
        self.skipping = step.withhold.then_some(flags.index);
        if step.withhold {
            if !self.holding() {
                tracing::warn!("loss (frame {}) — freezing", flags.index);
            }
            self.begin_hold();
            return HoldGate::Skip(if step.ask_keyframe {
                SinkResult::NeedKeyframe
            } else {
                SinkResult::Held
            });
        }
        if let Some(started) = self.hold_started.take() {
            let held = started.elapsed();
            tracing::info!(
                "resuming on {} after {:.0}ms, {} frame(s) withheld (frame {})",
                match step.ended.map(|e| e.by) {
                    Some(Resume::Idr) => "an IDR",
                    Some(Resume::Anchor) => "the anchor",
                    Some(Resume::WaveStart) => "a refresh wave",
                    Some(Resume::Concealed) | None => "a decodable frame",
                },
                held.as_secs_f32() * 1000.0,
                step.ended.map_or(0, |e| e.withheld),
                flags.index,
            );
            self.stats.holding.store(false, Ordering::Relaxed);
            self.held += held;
        }
        if gap > 0 || step.ended.is_some() {
            HoldGate::Resume
        } else {
            HoldGate::Feed
        }
    }

    /// NDL refused `flags`' AU. The caller asks for a keyframe; core spaces the asks.
    pub(super) fn on_play_error(
        &mut self,
        e: &anyhow::Error,
        flags: &FrameFlags,
        base_ns: u64,
        sink: &dyn VideoSink,
        caps: VideoSinkCaps,
    ) {
        tracing::warn!(
            "{} error (frame {}, pts {:.2}ms): {e:#}",
            sink.name(),
            flags.index,
            ms(base_ns),
        );
        // A frame refused because the pipeline hasn't finished loading is NOT a decode error, and
        // gets neither loss response.
        //
        // No flush: against a not-yet-loaded pipeline it silently kills the audio plane for the
        // session (video recovers, audio never does — observed on CX), and nothing is queued in
        // NDL to discard anyway.
        //
        // No hold: at frame 0 there is no last-good picture to freeze on, and withholding skips
        // `play`, the only caller of the feed-anyway escape. The next frame retries.
        //
        // A real decode error loses this AU to the decoder: the frames behind it are withheld
        // like the ones behind a network loss, until one it can restart on.
        if e.downcast_ref::<NotReady>().is_none() {
            if caps.flush {
                let _ = sink.flush();
            }
            self.decoder_lost = true;
            self.begin_hold();
        }
    }
}
