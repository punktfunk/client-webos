//! NDL `DirectMedia` **v2** (webOS 5+): `NDL_DirectMediaLoad` + `NDL_DirectVideoPlay(buffer, size, pts)`,
//! render-buffer query, flush, and HDR metadata. The path every working TV takes.
//!
//! Never calls `NDL_DirectVideoSetArea` (stutters above 1080p); v2 sizes its own punch-through plane
//! (v1 can't; see [`super::v1`]). Handle and video feed here; [`load`] holds pipeline prerequisites,
//! [`plane`] holds the audio pace reference.

use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;

use punktfunk_core::reanchor::DecoderClass;

use crate::core::media::{AudioPlane, FeedFlags, MediaClock, VideoSink, VideoSinkCaps};

use super::{arm_load, ffi, lock_ffi, mark_frame_fed_logged, NdlCodec, LOAD_COMPLETED};

mod input;
mod load;
mod plane;
mod shape;

#[cfg(test)]
pub use plane::OPUS_51_SILENCE;
pub use plane::{silence, OPUS_51_LAYOUT};

use plane::PLANE_CONFIRM_GRACE;

/// How long every frame must be refused before the pipeline counts as gone. A re-anchor after
/// loss has its frames back within a round trip; a plane the TV took for itself does not come
/// back while it holds it. Generous on purpose — a panel sitting over the stream for a moment
/// must cost the picture, never the session.
const DEAD_AFTER_REFUSED: Duration = Duration::from_secs(10);

/// How long the pipeline has been refusing every frame it was offered: the span from the
/// streak's first refusal to its latest, as ns-since-load (0 = frames are landing).
///
/// NDL only latches [`super::FATAL`] for the one state measured to kill a load, and deliberately
/// refuses to read an unmapped state as fatal. A pipeline whose resources the TV reclaimed can
/// therefore die with no callback anyone can name, and the feeds are then the only evidence.
///
/// First to LATEST refusal, not first refusal to now: only an attempt is evidence. After a
/// refusal the stage holds and feeds nothing until a reanchor, and an idle host sends nothing at
/// all, so time since the first refusal also counts stretches where nothing was tried — a static
/// desktop held for ten seconds then ended a healthy session on its next frame, before NDL had
/// seen it. A pipeline that is really gone keeps refusing the reanchors the hold asks for.
#[derive(Default)]
struct RefusalStreak {
    first: AtomicU64,
    last: AtomicU64,
}

impl RefusalStreak {
    /// Records a landed feed: the streak ends. Called on the feeding thread only.
    fn clear(&self) {
        self.first.store(0, Ordering::Relaxed);
        self.last.store(0, Ordering::Relaxed);
    }

    /// Records a refused feed at `now_ns` (ns since load). Called on the feeding thread only.
    fn refused(&self, now_ns: u64) {
        // `max(1)` so a refusal in the first ns of a load still reads as a streak.
        let now_ns = now_ns.max(1);
        let _ = self
            .first
            .compare_exchange(0, now_ns, Ordering::Relaxed, Ordering::Relaxed);
        self.last.store(now_ns, Ordering::Relaxed);
    }

    /// NDL refused the latest frame it was handed.
    fn running(&self) -> bool {
        self.first.load(Ordering::Relaxed) != 0
    }

    /// How long every attempted feed has failed for; zero while any is landing.
    fn span(&self) -> Duration {
        match self.first.load(Ordering::Relaxed) {
            0 => Duration::ZERO,
            first => Duration::from_nanos(self.last.load(Ordering::Relaxed).saturating_sub(first)),
        }
    }
}

/// One loaded NDL v2 video decode session. Dropping unloads it (not `NDL_DirectMediaQuit`).
pub struct NdlVideo {
    fns: &'static ffi::V2,
    /// PTS ms since load (NDL clock). Stamped at `NDL_DirectMediaLoad` CALL, not after wait.
    ///
    /// ⚠ Shares zero with [`Self::prime_audio`]'s stamps (both count from load CALL). Post-wait
    /// stamping put the prime a whole load duration ahead, forcing every consumer to correct for
    /// the gap: metronome cached the base, offload floored load-duration packets to one stamp,
    /// `plane_lead` reported gap instead of depth. One origin removes all three.
    load_instant: Instant,
    /// Audio plane for this session (picture paces against it). Fixed for session life.
    audio: bool,
    /// Whether the pipeline is still taking frames — see [`RefusalStreak`].
    refused: RefusalStreak,
    /// Highest audio stamp fed (ms); shared by [`Self::play_audio`] and clock plane to prevent
    /// backward timestamps (NDL reads rewind as seek, mutes session). A floor (never driver):
    /// each feeder targets player clock plus its own lead — the prime's `PRIME_LEAD` packets, the
    /// real stream's [`PLANE_LEAD_MS`].
    last_audio_pts_ms: AtomicI64,
    /// Extra depth on REAL stream stamps (on top of [`PLANE_LEAD_MS`]) when Smoothness buffer
    /// moves picture later. See [`Self::set_plane_extra_lead_ms`].
    extra_lead_ms: AtomicI64,
    /// VIDEO feed gate: false while held for load, latched once (steady-state costs one load).
    /// Not "NDL confirmed load" — [`Self::ensure_loaded`] latches it when frames must flow.
    /// For pipeline state (not this gate), use [`Self::plane_ready`]: feeding audio plane
    /// early costs the session its audio permanently.
    feed_unblocked: AtomicBool,
    /// Log deadline (player-clock ms) for unconfirmed plane, stamped on first accepted frame.
    /// `i64::MAX` before that, spent once. See [`PLANE_CONFIRM_GRACE`].
    plane_check_ms: AtomicI64,
    /// Load confirmed plane within budget (safe for session's sole audio). See
    /// [`AudioPlane::accepts_stream`]. Unconfirmed plane still worth feeding (produces pacing,
    /// confirmation on ingest-gated sets), but cannot be sole audio path (no route re-pick once
    /// running).
    plane_proven: bool,
    /// Channels the plane was loaded with: 2, or 6 in [`OPUS_51_LAYOUT`]. Fixed for the handle.
    plane_channels: u8,
    /// HDR metadata arriving before plane ingests first frame. `NDL_DirectVideoSetHDRInfo`
    /// succeeds on non-ingesting pipeline but does nothing — panel stays dark, host sends once
    /// on change. Observed on CX as all-black launch (reconnect fixed).
    ///
    /// Gate is first ACCEPTED frame (not LOADCOMPLETED): load callback ≠ ingesting pipeline.
    pending_hdr: Mutex<Option<ffi::HdrInfo>>,
    /// Last HDR metadata handed to `NDL_DirectVideoSetHDRInfo` (dedup unchanged calls).
    ///
    /// Host re-sends packet unchanged (3x in 10 ms at start). Each call re-enters panel HDR mode —
    /// on CX, drops 1440p120 out of high-rate, blacks the stream. (Latent until metadata
    /// deferred; repeats used to hit non-ingesting pipeline.)
    applied_hdr: Mutex<Option<ffi::HdrInfo>>,
    /// AV1 holds each frame to its stamp (HEVC ignores it).
    codec: NdlCodec,
    /// The player's queue ahead of the decoder: each feed waits for room in it.
    input: input::InputQueue,
    /// The stream's frame rate in millihertz, `0` where the load knows none. See [`shape`].
    rate_mhz: u32,
    /// The picture as [`shape`] hands it to the player. Taken under the FFI lock.
    shaped: Mutex<Vec<u8>>,
}

impl NdlVideo {
    /// Nanoseconds since load (NDL PTS domain). Sink anchors host PTS here (`session::timeline::Pacing`).
    pub(crate) fn elapsed_ns(&self) -> u64 {
        self.load_instant.elapsed().as_nanos() as u64
    }
    /// Feed one access unit at `pts_ns` (ns since load, truncated to ms for NDL).
    /// Pass mapped base (`session::timeline::Pacing`), not raw `elapsed_ns()`,
    /// to sync video and offloaded audio.
    pub fn play(&self, au: &[u8], pts_ns: u64) -> Result<()> {
        self.ensure_loaded()?;
        // Ahead of the FFI lock, which the audio feed shares.
        self.input.wait_for_room();
        let pts_ms = (pts_ns / 1_000_000) as i64;
        let first_frame = {
            let _ffi = lock_ffi();
            let mut shaped = self.shaped.lock().unwrap();
            let au = shape::shape(self.codec, self.rate_mhz, au, &mut shaped);
            let fed = self.input.feed(au.len(), || self.fns.video_play(au, pts_ms));
            // The clock is read only on a refusal: this runs under the FFI lock every frame.
            match &fed {
                Ok(()) => self.refused.clear(),
                Err(_) => {
                    self.refused.refused(self.elapsed_ns());
                    super::note_refused();
                }
            }
            fed?;
            mark_frame_fed_logged("NDL", self.load_instant)
        };
        // Outside the FFI guard — `replay_pending_hdr` takes it again, and it isn't reentrant.
        if first_frame {
            self.replay_pending_hdr();
            // Start grace timer for unconfirmed plane.
            if self.audio && !LOAD_COMPLETED.fired() {
                let now_ms = (self.elapsed_ns() / 1_000_000) as i64;
                self.plane_check_ms
                    .store(now_ms + PLANE_CONFIRM_GRACE.as_millis() as i64, Ordering::Relaxed);
            }
        }
        Ok(())
    }
    /// Buffered frames in NDL (None if query fails). Rising = decoder lagging;
    /// flat near-zero with stutter = upstream problem.
    pub fn render_buffer_length(&self) -> Option<i32> {
        let _ffi = lock_ffi();
        self.fns.render_buffer_length()
    }

    pub fn flush(&self) -> Result<()> {
        // Never pre-LOADCOMPLETED with a plane: flush silently kills it (see NotReady), and the
        // feed-anyway latch does not make it safe. Sink's loss path flushes before play, so the
        // guard lives here. A video-only load has a buffer once its feed is unblocked.
        let ready = LOAD_COMPLETED.fired() || (!self.audio && self.feed_unblocked.load(Ordering::Relaxed));
        // The stage flushes after `refuse_missed` too, where NDL refused nothing and a flush would
        // only cost the audio plane.
        if !ready || !self.refused.running() {
            return Ok(());
        }
        let _ffi = lock_ffi();
        self.fns.flush_render_buffer()
    }
}

impl Drop for NdlVideo {
    fn drop(&mut self) {
        // Re-arm so `playing()` stops reporting the load being torn down here.
        arm_load();
        self.fns.unload();
    }
}

impl MediaClock for NdlVideo {
    fn now_ns(&self) -> u64 {
        self.elapsed_ns()
    }
}

/// The stream's decoder: a load behind the `Arc` its audio plane shares (NDL has no per-plane
/// context). Plane threads hold the load alive; the process-global unload in `Drop` can't run
/// during their FFI calls.
pub struct NdlSink(pub Arc<NdlVideo>);

impl VideoSink for NdlSink {
    fn name(&self) -> &'static str {
        "NDL v2"
    }

    /// NDL paces the picture on its audio plane and shows every picture it decodes, so it takes
    /// no refresh wave. AV1 holds each frame to its stamp.
    fn caps(&self) -> VideoSinkCaps {
        VideoSinkCaps {
            pts: true,
            partial_au: false,
            flush: true,
            intra_only: false,
            holds_pts: self.0.codec == NdlCodec::Av1,
            plane_paced: true,
            decoder_class: DecoderClass::Strict,
            wave_heals: false,
        }
    }

    fn feed(&self, au: &[u8], pts_ns: u64, _flags: FeedFlags) -> Result<()> {
        super::refuse_missed(self.0.codec, au)?;
        self.0.play(au, pts_ns)
    }

    fn flush(&self) -> Result<()> {
        self.0.flush()
    }

    fn queue_depth(&self) -> Option<u32> {
        self.0.render_buffer_length().and_then(|d| u32::try_from(d).ok())
    }

    fn set_color(
        &self,
        meta: Option<&punktfunk_core::quic::HdrMeta>,
        color: punktfunk_core::quic::ColorInfo,
    ) -> Result<()> {
        self.0.set_color_info(meta, color)
    }

    fn clock(&self) -> Option<&dyn MediaClock> {
        Some(self.0.as_ref())
    }

    fn audio_plane(&self) -> Option<Arc<dyn AudioPlane>> {
        self.0
            .has_audio_plane()
            .then(|| Arc::clone(&self.0) as Arc<dyn AudioPlane>)
    }

    /// The named fatal state, or a pipeline that has taken nothing for [`DEAD_AFTER_REFUSED`]:
    /// a reclaimed plane can refuse every frame without ever reporting a state anyone can name,
    /// and the session must end rather than sit on a picture that cannot come back.
    ///
    /// Never in the background, where the TV hands the decoder to the app on screen: the return
    /// reloads it (`Connected::back_in_front`).
    fn is_dead(&self) -> bool {
        if super::in_background() {
            return false;
        }
        let refused = self.0.refused.span();
        if refused > DEAD_AFTER_REFUSED {
            tracing::error!("NDL refused every frame for {refused:?} — the pipeline is gone");
            return true;
        }
        super::fatal()
    }
}

#[cfg(test)]
mod refusal_tests {
    use std::time::Duration;

    use super::{RefusalStreak, DEAD_AFTER_REFUSED};

    const S: u64 = 1_000_000_000;

    /// A streak spans its first refusal to its latest, and one accepted frame ends it.
    #[test]
    fn only_an_unbroken_streak_ages() {
        let streak = RefusalStreak::default();
        assert_eq!(streak.span(), Duration::ZERO, "nothing fed yet is not a refusal");
        streak.refused(S);
        streak.refused(5 * S);
        assert_eq!(streak.span().as_secs(), 4, "first to latest refusal");
        streak.refused(11 * S);
        assert!(
            streak.span() <= DEAD_AFTER_REFUSED,
            "the ceiling itself is not yet dead"
        );
        streak.refused(12 * S);
        assert!(streak.span() > DEAD_AFTER_REFUSED);
        assert!(streak.running());
        streak.clear();
        assert!(!streak.running());
        assert_eq!(streak.span(), Duration::ZERO, "one accepted frame clears it");
        streak.refused(31 * S);
        assert!(streak.span() < DEAD_AFTER_REFUSED, "a fresh streak starts over");
    }

    /// Time with no feed attempt is not evidence: one refusal, then a long hold or an idle host,
    /// is a streak of one frame however long ago it was.
    #[test]
    fn idle_time_is_not_a_refusal() {
        let streak = RefusalStreak::default();
        streak.refused(S);
        assert_eq!(streak.span(), Duration::ZERO);
        streak.refused(30 * S);
        assert!(
            streak.span() > DEAD_AFTER_REFUSED,
            "the next attempt refused too: now it is evidence"
        );
    }
}
