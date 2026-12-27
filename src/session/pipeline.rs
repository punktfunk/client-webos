//! Assembling one session's media pipeline: which sinks this TV gets, which stages sit above
//! them, and the threads that drive the whole thing.
//!
//! Everything backend-specific about a session is decided here, once. `connect` runs the handshake
//! and hands the result over; the pumps and stages above are written against `core::media`'s
//! traits and never learn which decoder or which audio route they got.
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{Context, Result};
use punktfunk_core::client::NativeClient;
use punktfunk_core::session::Frame;

use crate::core::media::{AudioPlane, AudioSink, VideoSink};
use crate::core::model::AudioRoutePref;
use crate::platform::webos::device::{self, NdlGeneration};
use crate::platform::webos::ndl::v1::NdlV1Video;
use crate::platform::webos::ndl::{join_thread, NdlCodec, NdlSink, NdlVideo};
use crate::session::audio::AudioStage;
use crate::session::connect::ConnectParams;
use crate::session::poc_bridge::PocBridge;
use crate::session::pump::{spawn_audio_feed, AudioFeed, Reformat, VideoPump};
use crate::session::stage::{SinkConfig, VideoStage};
use crate::session::StreamStats;

/// What every load of a session takes from the user's settings.
#[derive(Clone, Copy)]
pub(super) struct MediaParams {
    pub audio_route: AudioRoutePref,
    pub present_priority: pf_client_core::trust::PresentPriority,
    pub display_hdr: punktfunk_core::quic::HdrMeta,
}

impl MediaParams {
    pub(super) fn of(params: &ConnectParams) -> Self {
        Self {
            audio_route: params.audio_route,
            present_priority: params.present_priority,
            display_hdr: params.display_hdr,
        }
    }
}

/// The threads driving one load of a session's pipeline. Dropping this does NOT stop them —
/// [`Self::join`] does, and waits them out.
pub struct MediaPipeline {
    video_thread: std::thread::JoinHandle<()>,
    /// The audio pump, on the routes that own their sink. `None` on the software route, where the
    /// SDL device belongs to whichever thread initialised SDL and the loop spawns it instead.
    audio_thread: Option<std::thread::JoinHandle<()>>,
    /// The audio plane's keep-alive, on every V2 load that got a plane. `None` only when the load
    /// has no plane at all (V1, or a rejected audio load).
    clock_thread: Option<std::thread::JoinHandle<()>>,
    /// This load's own stop, so a reload ends these threads and not the session.
    stop: Arc<AtomicBool>,
    /// The frame the video pump ended on: it opens a format or a picture size this load does not
    /// decode.
    reformat: Arc<Mutex<Option<Frame>>>,
    /// NDL's unload count once this load was up, so a reload waits for this load's own unload.
    unloads_at_load: u64,
}

impl MediaPipeline {
    /// Load the decoder, pick the audio route, and start every thread the session needs.
    ///
    /// Unwinds itself on failure: a thread already started is stopped and joined before the error
    /// returns, because a detached thread still feeding NDL would outlive the error the caller
    /// sees and race the `ndl::quit()` that follows it.
    ///
    /// Returns the pipeline and the route it settled on. `first` is the frame the video pump
    /// feeds before it pulls any.
    pub(super) fn build(
        params: &MediaParams,
        client: &Arc<NativeClient>,
        stats: &Arc<StreamStats>,
        first: Option<Frame>,
    ) -> Result<(Self, AudioRoutePref)> {
        let stop = &Arc::new(AtomicBool::new(false));
        let (player, is_hdr) = load_player(client, params)?;
        let unloads_at_load = crate::platform::webos::ndl::unload_count();
        // The prime rides any plane; the real stream only a proven one. Route is locked once running.
        let plane = player.audio_plane();
        let proven = plane.as_ref().is_some_and(|p| p.accepts_stream());
        let route = resolve_route(params.audio_route, proven);
        // Set before plane threads start. Only for streams riding the plane: the prime carries no
        // sound to hold in sync.
        let extra_lead_ms = super::timeline::smooth_cushion_ms(client.mode().refresh_hz, params.present_priority);
        if route.on_ndl_plane() && extra_lead_ms > 0 {
            if let Some(p) = plane.as_ref() {
                tracing::info!("audio plane holds {extra_lead_ms}ms extra to match the smoothness buffer");
                p.set_extra_lead_ms(extra_lead_ms);
            }
        }
        tracing::info!(
            "audio path: {} on {} (host resolved {} channel(s))",
            audio_path_label(params.audio_route, route, plane.is_some(), proven),
            player.name(),
            client.audio_channels,
        );
        let reformat = Arc::new(Mutex::new(None));
        let video_thread = spawn_video_thread(
            client,
            player,
            first,
            &reformat,
            stop,
            stats,
            is_hdr,
            params.present_priority,
            route,
        )?;
        // Failing here after the video thread is already up would otherwise detach it.
        let (audio_thread, clock_thread) = match spawn_plane_threads(client, plane, stop, route) {
            Ok(handles) => handles,
            Err(e) => {
                stop.store(true, Ordering::Relaxed);
                join_thread(video_thread, "video");
                return Err(e);
            }
        };
        Ok((
            Self {
                video_thread,
                audio_thread,
                clock_thread,
                stop: stop.clone(),
                reformat,
                unloads_at_load,
            },
            route,
        ))
    }

    /// The frame that opens the stream's new format or size, once the video pump has ended on it.
    pub fn take_reformat(&self) -> Option<Frame> {
        if !self.video_thread.is_finished() {
            return None;
        }
        self.reformat.lock().unwrap_or_else(PoisonError::into_inner).take()
    }

    /// NDL no longer holds this load: it reported a fatal state, or the TV unloaded it for another
    /// app.
    pub fn lost(&self) -> bool {
        crate::platform::webos::ndl::fatal() || crate::platform::webos::ndl::unload_count() != self.unloads_at_load
    }

    /// A load decodes one format at one size: this one unloads and settles, NDL quits, and a load
    /// for what `first` opens takes over from that frame. Without one it is the same format again,
    /// and the new decoder waits for a keyframe. The session, and the SDL audio, stay up.
    pub(super) fn rebuild(
        self,
        first: Option<Frame>,
        params: &MediaParams,
        client: &Arc<NativeClient>,
        stats: &Arc<StreamStats>,
    ) -> Result<(Self, AudioRoutePref)> {
        let unloads = self.unloads_at_load;
        anyhow::ensure!(self.join(), "a decode thread outlived its join");
        crate::platform::webos::ndl::settle_before_retry(unloads);
        // As on a reconnect: a warm NDL breaks the next load, and the plane can keep its last picture.
        crate::platform::webos::ndl::quit();
        if first.is_none() {
            crate::platform::webos::ndl::note_missed();
        }
        Self::build(params, client, stats, first)
    }

    /// Wait the threads out, bounded. `false` means one is still running — it may still be inside
    /// an NDL call, so the caller must skip `ndl::quit()`, and these three are the threads that
    /// touch NDL, so a wedge also refuses new loads until it finishes.
    pub fn join(self) -> bool {
        self.stop.store(true, Ordering::Relaxed);
        let mut clean = join_thread(self.video_thread, "video");
        if let Some(audio) = self.audio_thread {
            clean &= join_thread(audio, "audio");
        }
        if let Some(clock) = self.clock_thread {
            clean &= join_thread(clock, "clock");
        }
        clean
    }
}

/// Downgrades the requested route to what the load proved. Software is the default and only
/// route with known-good pacing: NDL paces against a fed plane, which inherits network jitter
/// (a plane left on its prime has none). Plane routes are kept selectable for comparison but
/// unproven. `has_plane` is the proven plane, not the requested one — see the call site.
fn resolve_route(pref: AudioRoutePref, has_plane: bool) -> AudioRoutePref {
    // The plane was loaded at the session's own width (stereo or 5.1), so only proof decides.
    match pref {
        AudioRoutePref::NdlOpus if has_plane => AudioRoutePref::NdlOpus,
        AudioRoutePref::Software | AudioRoutePref::NdlOpus => AudioRoutePref::Software,
    }
}

/// How long the V2 load waits for LOADCOMPLETED before starting unconfirmed. Only offload needs
/// proof — the clock plane carries the prime through an unconfirmed load, but a wrong audio route
/// is silent forever. Issue #188: some sets report the callback only after the first video frame;
/// extra waiting during load just adds black screen.
fn plane_budget(pref: AudioRoutePref) -> std::time::Duration {
    match pref {
        AudioRoutePref::NdlOpus => crate::platform::webos::ndl::AUDIO_PROVE_BUDGET,
        AudioRoutePref::Software => crate::platform::webos::ndl::AUDIO_PRIME_BUDGET,
    }
}

/// Opens the decoder for the stream's live format and hands it the colorimetry.
///
/// Returns the player and whether HDR mastering metadata is being applied — the answer the
/// video pump needs to know whether to forward per-content metadata at all.
fn load_player(client: &NativeClient, params: &MediaParams) -> Result<(Box<dyn VideoSink>, bool)> {
    let panel = params.display_hdr;
    let resolved_mode = client.picture_mode();
    let fps = resolved_mode.refresh_hz.max(1);
    let format = client.video_format();
    let codec = NdlCodec::from_codec(format.codec)
        .with_context(|| format!("unsupported codec 0x{:02x}", format.codec.bit()))?;
    let app_id = crate::platform::webos::ndl::app_id();
    let (width, height) = (resolved_mode.width as i32, resolved_mode.height as i32);
    let player: Box<dyn VideoSink> = match device::ndl_generation() {
        NdlGeneration::V2 => Box::new(NdlSink(Arc::new(
            // V2 loads ask for a plane to enable NDL pacing (docs/NOTES.md).
            NdlVideo::load(
                &app_id,
                width,
                height,
                codec,
                Some(plane_budget(params.audio_route)),
                // Offload loads the plane at the session's width; a prime-only plane rides stereo.
                if params.audio_route == AudioRoutePref::NdlOpus {
                    client.audio_channels
                } else {
                    2
                },
                resolved_mode.millihz(),
            )
            .context("NDL load")?,
        ))),
        NdlGeneration::V1 => Box::new(NdlV1Video::load(&app_id, width, height, codec).context("NDL v1 load")?),
    };
    tracing::info!(
        "{} loaded ({codec:?} {}x{}@{fps}fps)",
        player.name(),
        resolved_mode.width,
        resolved_mode.height,
    );

    // `NdlHdrInfo` is ST 2086 units, the same for HEVC and AV1 host metadata.
    let host_hdr = format.color.is_hdr();
    let is_hdr = host_hdr && codec.carries_hdr();
    // What the host signalled in `Welcome`, before the SDR colorimetry fix below acts on it.
    tracing::info!(
        "host colour info: hdr={host_hdr} apply_hdr={is_hdr} codec={codec:?} transfer={} primaries={} matrix={}",
        format.color.transfer,
        format.color.primaries,
        format.color.matrix,
    );
    // Colorimetry with mastering only on HDR streams: `NDL_DirectVideoSetHDRInfo` emits infoframes
    // on any call, and forcing HDR for SDR caused black 1440p120 on CX.
    if let Err(e) = player.set_color(is_hdr.then_some(panel).as_ref(), format.color) {
        tracing::warn!("NDL colour metadata failed: {e:#}");
    }
    Ok((player, is_hdr))
}

/// Why this session's audio ended up on the route it did. "Software Opus" is correct on three
/// different failure modes, all looking identical — logging the reason is essential for debugging.
/// `pref` distinguishes a downgrade (which narrowed channels per `max_channels` clamp before plane
/// proof) from a never-wanted route; downgrade merits explicit mention.
fn audio_path_label(pref: AudioRoutePref, route: AudioRoutePref, has_plane: bool, proven: bool) -> &'static str {
    match (route, has_plane) {
        (AudioRoutePref::NdlOpus, _) => "NDL hardware Opus decode (+ clock plane standing by)",
        // User asked for offload, but plane never confirmed in budget.
        (AudioRoutePref::Software, true) if pref == AudioRoutePref::NdlOpus && !proven => {
            "software Opus decode -> SDL3 + NDL clock plane (offload asked for, plane unconfirmed)"
        }
        // Plane paces the picture on its prime alone; see `NdlVideo::run_clock_plane`.
        (AudioRoutePref::Software, true) => "software Opus decode -> SDL3 + NDL clock plane",
        // No plane: NDL v1 has none, or load was refused.
        (AudioRoutePref::Software, false) => "software Opus decode -> SDL3, no clock plane",
    }
}

/// The video thread: `first`, then the transport, through a stage on `player`. A frame that
/// needs a new load ends the thread and waits in `reformat`.
#[allow(clippy::too_many_arguments)]
fn spawn_video_thread(
    client: &Arc<NativeClient>,
    player: Box<dyn VideoSink>,
    first: Option<Frame>,
    reformat: &Arc<Mutex<Option<Frame>>>,
    stop: &Arc<AtomicBool>,
    stats: &Arc<StreamStats>,
    is_hdr: bool,
    present_priority: pf_client_core::trust::PresentPriority,
    route: AudioRoutePref,
) -> Result<std::thread::JoinHandle<()>> {
    let hevc = client.video_format().codec == punktfunk_core::quic::Codec::H265;
    // Said for each load: on `false` the host answers a loss it cannot anchor with a keyframe.
    client.set_wave_heals(player.caps().wave_heals);
    let cfg = SinkConfig {
        mode: client.picture_mode(),
        report_decode_latency: client.wants_decode_latency(),
        present_priority,
    };
    let audio_rides_plane = route.on_ndl_plane();
    let (client, reformat, stop, stats) = (client.clone(), reformat.clone(), stop.clone(), stats.clone());
    std::thread::Builder::new()
        .name("punktfunk-webos-video".into())
        .spawn(move || {
            let mut stage = VideoStage::new(player, stats.clone(), &cfg);
            // NDL derives an HEVC picture's POC from the one fed before it, which a hold skips.
            if hevc {
                stage = stage.with_bridge(Box::new(PocBridge::default()));
            }
            let reformat = Reformat::HandOver(reformat);
            VideoPump::new(client, stage, reformat, stats, is_hdr, audio_rides_plane).run(first, &stop);
        })
        .context("spawn video thread")
}

/// `(audio pump, clock plane)`.
type PlaneThreads = (Option<std::thread::JoinHandle<()>>, Option<std::thread::JoinHandle<()>>);

/// Threads feeding and riding NDL's audio plane: the clock plane and real stream's pump (if the
/// route rides it). NDL paces the picture against any fed plane regardless of audio routing; the
/// clock plane carries the prime until LOADCOMPLETED, and the route decides what follows it:
/// Software leaves the plane on its prime, `NdlOpus` yields to the real stream (hardware-stamped).
fn spawn_plane_threads(
    client: &Arc<NativeClient>,
    ndl_audio: Option<Arc<dyn AudioPlane>>,
    stop: &Arc<AtomicBool>,
    route: AudioRoutePref,
) -> Result<PlaneThreads> {
    let Some(ndl) = ndl_audio else {
        return Ok((None, None));
    };
    // Feed the plane on offload; software route's SDL device is managed elsewhere.
    let sink: Option<Arc<dyn AudioSink>> =
        (route != AudioRoutePref::Software).then(|| ndl.clone() as Arc<dyn AudioSink>);
    let clock_thread = crate::platform::webos::ndl::spawn_clock_plane(
        ndl,
        stop.clone(),
        if route.on_ndl_plane() { "offload" } else { "software" },
    )
    .context("spawn clock plane thread")?;
    let Some(sink) = sink else {
        return Ok((None, Some(clock_thread)));
    };
    // Handle errors after joining the clock thread to avoid detaching it.
    let audio_thread = match AudioStage::new(sink, client.audio_channels, client.audio_layout) {
        Ok(stage) => {
            tracing::info!(
                "audio stage: {} channel(s), layout {} into {}",
                client.audio_channels,
                client.audio_layout,
                stage.sink_name()
            );
            spawn_audio_feed(client.clone(), stage, stop.clone())
        }
        Err(e) => Err(anyhow::anyhow!("audio stage: {e:#}")),
    };
    match audio_thread {
        Ok(handle) => Ok((Some(handle), Some(clock_thread))),
        // Avoid detaching threads still feeding NDL.
        Err(e) => {
            stop.store(true, Ordering::Relaxed);
            join_thread(clock_thread, "clock");
            Err(e).context("spawn audio pump thread")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::media::{FeedFlags, VideoSinkCaps};
    use crate::platform::webos::ndl::{note_missed, refuse_missed};
    use crate::session::stage::{SinkResult, WireFrame};

    /// NDL as the return from the background finds it: it takes what it is fed, but lacks what
    /// came before.
    struct Decoder;

    impl VideoSink for Decoder {
        fn name(&self) -> &'static str {
            "decoder"
        }
        fn caps(&self) -> VideoSinkCaps {
            VideoSinkCaps::FEED_ONLY
        }
        fn feed(&self, au: &[u8], _pts_ns: u64, _flags: FeedFlags) -> Result<()> {
            refuse_missed(NdlCodec::H265, au)
        }
    }

    /// Frames after a missed stretch name pictures the decoder never saw: none reaches it before
    /// the keyframe the stage asks for.
    #[test]
    fn a_missed_stretch_waits_for_a_keyframe() {
        const P: u32 = 0;
        const IDR: u32 = punktfunk_core::packet::FLAG_SOF as u32;
        const SHOWN: SinkResult = SinkResult::Presented { decode_us: None };

        let cfg = SinkConfig {
            mode: punktfunk_core::config::Mode::default(),
            present_priority: pf_client_core::trust::PresentPriority::Latency,
            report_decode_latency: false,
        };
        let mut stage = VideoStage::new(Box::new(Decoder), Arc::default(), &cfg);
        let mut submit = |index, flags| {
            // A VPS and a slice: IDR_W_RADL or TRAIL_R.
            let slice = if flags == IDR { 19 << 1 } else { 1 << 1 };
            stage.submit(&WireFrame {
                data: &[0, 0, 0, 1, 32 << 1, 1, 0, 0, 1, slice, 1],
                pts_ns: u64::from(index) * 16_666_667,
                index,
                part: None,
                flags,
                gap: 0,
                feed: FeedFlags::default(),
            })
        };
        assert_eq!(submit(0, IDR), SHOWN);
        assert_eq!(submit(1, P), SHOWN);
        note_missed();
        assert_eq!(submit(2, P), SinkResult::NeedKeyframe);
        assert_eq!(submit(3, P), SinkResult::Held);
        assert_eq!(submit(4, IDR), SHOWN);
        assert_eq!(submit(5, P), SHOWN);
        note_missed();
        assert_eq!(submit(6, IDR), SHOWN, "a keyframe needs nothing the decoder missed");
        assert_eq!(submit(7, P), SHOWN);
    }

    /// A reload asks for the route the connect settled on. Software must stay software even on a
    /// proven plane: the SDL feed already drains the audio, and a second pump would split it.
    #[test]
    fn a_reload_keeps_the_software_route() {
        assert_eq!(resolve_route(AudioRoutePref::Software, true), AudioRoutePref::Software);
        assert_eq!(resolve_route(AudioRoutePref::NdlOpus, true), AudioRoutePref::NdlOpus);
    }
}
