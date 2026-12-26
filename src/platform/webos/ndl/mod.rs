//! webOS NDL `DirectMedia` video, plus v2's Opus audio plane (the offload route's `AudioSink`);
//! software-decoded audio goes through SDL (`platform::webos::audio`).
//!
//! Two generations of the same C API, in the same device library, chosen by
//! `device::ndl_generation()` from the detected `sdkVersion`:
//!
//! - [`v2`] — webOS 5+. `NDL_DirectMediaLoad` + `NDL_DirectVideoPlay(buffer, size, pts)`, with
//!   a render-buffer query, a flush, and HDR mastering metadata. The path every currently
//!   working TV takes.
//! - [`v1`] — webOS 3.5-4.x. `NDL_DirectVideoOpen/SetCallback/SetArea/PlayWithCallback/Close`:
//!   H.264 only, SDR, and **no PTS input**.
//!
//! Neither generation has a decode-context handle — every call is a process singleton — so what
//! both share lives here: the load-state counters behind [`presenting`]/[`playing`], the
//! one-time `NDL_DirectMediaInit`/[`quit`] pair, and the [`poison`] gate.
//!
//! **Everything is `dlopen`'d, and must stay that way.** `libNDL_directmedia.so.1` exists on
//! every supported TV but its *symbol set* does not — webOS 3.5-4.x has none of the v2 entry
//! points. This binary links with `DT_BIND_NOW`/`DF_1_NOW`, so a `DT_NEEDED` reference to that
//! library makes the dynamic loader resolve `NDL_DirectMediaLoad` at exec time and **refuse to
//! start the process at all** on webOS 4 — before `main()`, with nothing logged. A
//! `#[link(name = "NDL_directmedia")]` block is therefore a launch-time regression on every
//! webOS 4 device, not a style choice; see `docs/NOTES.md`.
//!
//! `device::ndl_generation` decides which generation to *try*; [`ffi`]'s `dlsym` probe decides
//! whether it's there. A miss is a named error, never a fallback to the other generation — on
//! webOS 4 the v2 symbols are absent by construction, so falling back buys a doomed connect.
mod ffi;
pub mod v1;
mod v2;
pub(crate) use v2::backlog::decoder_fell_behind;

use std::ffi::{c_char, c_int, c_longlong, CStr, CString};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use punktfunk_core::quic::Codec;

use super::device::{self, NdlGeneration};
// Polled, not blocked on: every wait here is for a callback on NDL's own thread.
use super::poll_until;

#[cfg(test)]
pub use v2::OPUS_51_SILENCE;
pub use v2::{silence, NdlSink, NdlVideo, OPUS_51_LAYOUT};

/// `NDL_VIDEO_TYPE` values this client can request: the codecs of `punktfunk_core::quic::Codec`
/// that NDL decodes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NdlCodec {
    H264,
    H265,
    Av1,
}

impl NdlCodec {
    fn ndl_type(self) -> c_int {
        match self {
            Self::H264 => 1,
            Self::H265 => 2,
            Self::Av1 => 4,
        }
    }

    /// `au` is a picture a decoder that holds nothing can start on.
    fn is_keyframe(self, au: &[u8]) -> bool {
        // The host opens an AV1 unit with a sequence header on key frames only.
        if self == Self::Av1 {
            return pf_bitstream::av1::sequence_info(au).is_some();
        }
        let mut heads = au.windows(4).filter(|w| w[..3] == [0, 0, 1]).map(|w| w[3]);
        // The first slice decides; parameter sets and SEI come before it.
        heads
            .find_map(|head| match self {
                Self::H264 => Some(head & 0x1f).filter(|t| (1..=5).contains(t)).map(|t| t == 5),
                _ => Some(head >> 1 & 0x3f)
                    .filter(|t| *t < 32)
                    .map(|t| (16..=23).contains(&t)),
            })
            .unwrap_or(false)
    }

    /// NDL takes HDR mastering metadata for this codec (`CodecPref::allows_ten_bit` on the wire).
    pub fn carries_hdr(self) -> bool {
        self != Self::H264
    }

    /// The NDL type for `codec`. `None` for `PyroWave`: NDL has no decoder for it.
    pub fn from_codec(codec: Codec) -> Option<Self> {
        match codec {
            Codec::H264 => Some(Self::H264),
            Codec::H265 => Some(Self::H265),
            Codec::Av1 => Some(Self::Av1),
            Codec::PyroWave => None,
        }
    }
}

/// NDL load-state values reported through the v2 media-load callback.
const STATE_LOADCOMPLETED: c_int = 0x16;
const STATE_UNLOADCOMPLETED: c_int = 0x17;
const STATE_PLAYING: c_int = 0x1a;
/// The one state measured to kill a load for good: seen on a CX as `0x12` with `errorCode 600`,
/// after which every feed fails and NDL unloads itself (docs/NOTES.md § "A/V sync"). Only this
/// one latches [`FATAL`] — the enum is sparse (0x18/0x19 are unmapped) and a benign notification
/// treated as fatal would end a healthy session outright.
const STATE_ERROR: c_int = 0x12;

/// Bound, not a requirement: feeding an unloaded decoder is the first-frames-black cause,
/// but a model that never delivers the callback must still stream.
const LOAD_COMPLETE_TIMEOUT: Duration = Duration::from_millis(2_000);

/// How long an audio-enabled load is primed while waiting for `LOADCOMPLETED` (see
/// `v2::NdlVideo::prime_audio`). Sized for a set that answers promptly — a CX confirms in ~40 ms
/// — because a set that answers at all answers fast, and one that does not is not waiting on
/// time. Issue #188: a 2025 QNED reports the callback only once a video FRAME has been fed, which
/// cannot happen inside this wait, so every ms past a prompt answer is black screen bought for
/// nothing. The plane is not judged by this wait; see [`AUDIO_PROVE_BUDGET`].
pub const AUDIO_PRIME_BUDGET: Duration = Duration::from_millis(500);

/// The budget a session spends when it intends to put its REAL audio on the plane, i.e. the user
/// asked for the offload route. Longer than [`AUDIO_PRIME_BUDGET`] on purpose: an unconfirmed
/// plane costs that session the route outright (`AudioPlane::accepts_stream`), and the route is
/// picked once, before a frame has been fed, so an answer arriving later cannot be used. Every
/// other session takes the short budget and loses nothing by it — the clock plane carries the
/// prime through an unconfirmed load, and that is what paces the picture.
pub const AUDIO_PROVE_BUDGET: Duration = LOAD_COMPLETE_TIMEOUT;

/// Grace for a rejected load's callbacks to land before the video-only retry arms. The callback
/// carries nothing identifying its load, so separating the two in TIME is the only way to stop a
/// stale `LOADCOMPLETED` satisfying the retry's wait — and feeding an unloaded decoder is what
/// turns a launch black.
const CALLBACK_SETTLE: Duration = Duration::from_millis(400);

/// A process-global NDL event, counted rather than flagged: a late event still increments, so it
/// stays attributable to the load it came from — a sticky bool cannot tell "this load completed"
/// from "the previous one's callback arrived a moment too late". [`Self::arm`] stamps the count a
/// new load starts from; [`Self::fired`] then answers only about that load.
struct EventSeq {
    seq: AtomicU64,
    base: AtomicU64,
}

impl EventSeq {
    const fn new() -> Self {
        Self {
            seq: AtomicU64::new(0),
            base: AtomicU64::new(0),
        }
    }

    fn bump(&self) {
        self.seq.fetch_add(1, Ordering::SeqCst);
    }

    fn bump_first(&self) -> bool {
        if self.fired() {
            return false;
        }
        self.bump();
        true
    }

    fn arm(&self) {
        self.base.store(self.seq.load(Ordering::SeqCst), Ordering::SeqCst);
    }

    /// Acquire, not `SeqCst`: only needs to order this read against the callback's bump.
    fn fired(&self) -> bool {
        self.seq.load(Ordering::Acquire) > self.base.load(Ordering::Acquire)
    }

    fn count(&self) -> u64 {
        self.seq.load(Ordering::Acquire)
    }
}

static LOAD_COMPLETED: EventSeq = EventSeq::new();
static UNLOAD_COMPLETED: EventSeq = EventSeq::new();
/// NDL's own present-pipeline signal. Measured on a G5: it lands during `load()`, BEFORE any
/// frame is fed, so it says nothing about there being a picture — kept for the log line only,
/// never as a reveal gate (see [`FRAME_FED`]).
static PLAYING: EventSeq = EventSeq::new();
/// Bumped by the first feed NDL accepts for the armed load. This, not `PLAYING`, is what makes
/// uncovering the punch-through plane safe: before it there is provably nothing on the plane,
/// and a host that delivers its first frame seconds late (new-flow stall, startup capacity
/// probe) would otherwise show as seconds of black.
static FRAME_FED: EventSeq = EventSeq::new();
/// Set by [`STATE_ERROR`] — in the field, `0x12` with `errorCode 600`, which NDL follows by failing
/// every `play` until the pipeline unloads itself — or by [`note_refused`]. Latched rather than
/// pulsed: the load is gone, and there is no later callback that takes it back. Cleared only by
/// [`arm_load`], which is to say by a NEW load.
static FATAL: EventSeq = EventSeq::new();
/// When the armed load's first frame was accepted — [`FRAME_FED`]'s clock, for the holds that
/// are measured from the picture rather than from the load.
static FIRST_FRAME_AT: Mutex<Option<Instant>> = Mutex::new(None);

/// Records v2 load-state transitions so loads, feeds and the UI reveal can wait on them.
extern "C" fn on_load_state(state: c_int, num: c_longlong, detail: *const c_char) {
    let name = match state {
        STATE_LOADCOMPLETED => {
            LOAD_COMPLETED.bump();
            "LOADCOMPLETED"
        }
        STATE_UNLOADCOMPLETED => {
            UNLOAD_COMPLETED.bump();
            "UNLOADCOMPLETED"
        }
        STATE_PLAYING => {
            PLAYING.bump();
            "PLAYING"
        }
        // Never swallowed: an error state here is the only signal a load rejected async.
        _ => {
            // SAFETY: NDL passes a NUL-terminated string or null, valid for this call only.
            let detail = if detail.is_null() {
                String::new()
            } else {
                unsafe { CStr::from_ptr(detail) }.to_string_lossy().into_owned()
            };
            if state == STATE_ERROR {
                // Feeding on produces nothing but a `play` error per frame — see [`fatal`]. Logged
                // once per load; NDL repeats the state while the pipeline tears itself down.
                if FATAL.bump_first() {
                    tracing::error!("NDL load state: fatal 0x{state:x} ({state}) num={num} {detail}");
                }
            } else {
                // Unmapped, and not the state that has ever been seen to kill a load. Logged so a
                // device trace can identify it, but NOT latched: ending a healthy session on a
                // notification we simply don't have a name for is the worse failure.
                tracing::warn!("NDL load state: unmapped 0x{state:x} ({state}) num={num} {detail}");
            }
            return;
        }
    };
    tracing::info!("NDL load state: {name} (0x{state:x})");
}

/// Takes the counters as the baseline for the load about to be issued. Call immediately before
/// every load, and after an unload so [`playing`] stops reporting a dead one.
fn arm_load() {
    *FIRST_FRAME_AT.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    LOAD_COMPLETED.arm();
    PLAYING.arm();
    FRAME_FED.arm();
    FATAL.arm();
}

/// Whether the current load has reported a fatal state — see [`FATAL`]. The session reads this to
/// tell "NDL is gone" from "these frames failed", which are the same thing at the `play` call and
/// want opposite responses: the second is a re-anchor, the first cannot be recovered from without
/// a new load.
pub fn fatal() -> bool {
    FATAL.fired()
}

/// The app's window is minimized: another app is on screen. NDL hears of the same edge, and until
/// the app returns it drops every frame it is fed and answers success.
static IN_BACKGROUND: AtomicBool = AtomicBool::new(false);
/// The decoder lacks pictures the host counts as decoded: the ones NDL dropped in the background,
/// or the ones from before a reload. The next feed takes it — see [`refuse_missed`].
static MISSED: AtomicBool = AtomicBool::new(false);

pub fn set_background(away: bool) {
    if IN_BACKGROUND.swap(away, Ordering::SeqCst) != away {
        tracing::info!("app {}", if away { "in the background" } else { "back in front" });
    }
}

pub fn in_background() -> bool {
    IN_BACKGROUND.load(Ordering::SeqCst)
}

/// NDL refused a frame. In the background that is the TV giving the decoder to the app on screen,
/// which NDL can do without reporting a state: the load is gone, as after [`STATE_ERROR`].
pub(crate) fn note_refused() {
    if in_background() && FATAL.bump_first() {
        tracing::warn!("NDL refused a frame in the background — the TV took the decoder");
    }
}

pub(crate) fn note_missed() {
    MISSED.store(true, Ordering::SeqCst);
}

/// Refuses the first frame after [`note_missed`] unless it is a keyframe. The stage answers a
/// refusal by withholding the stream until one, which is what a decoder without its references
/// needs.
pub(crate) fn refuse_missed(codec: NdlCodec, au: &[u8]) -> Result<()> {
    if MISSED.swap(false, Ordering::SeqCst) && !codec.is_keyframe(au) {
        bail!("the decoder missed the frames before this one");
    }
    Ok(())
}

/// Diagnostics only — see [`PLAYING`].
pub fn playing() -> bool {
    PLAYING.fired()
}

/// Whether a frame of the current load has reached the decoder: the plane is safe to uncover.
/// Both NDL generations report through this, so `runtime`'s reveal gate is generation-blind.
pub fn presenting() -> bool {
    FRAME_FED.fired()
}

/// How long past its first accepted frame a load has a picture on the panel.
///
/// NDL reports no first-*present* event on either generation — v2 has load states only
/// (`PLAYING` lands before anything is fed) and v1's frame callback is a pipeline-alive echo.
/// What it does have is a standing present cushion: `DirectMedia` presents an access unit at
/// its PTS, a couple of frames behind the feed (see `docs/NOTES.md` on present lead). So the
/// first accepted frame is decode-queued, not visible, and anything crossfading to live video
/// on [`presenting`] alone crossfades into black. Measured from that first frame, so it holds
/// the *pipeline* only — waiting for the host's first delivery has its own budget
/// (`runtime::stream`'s `FIRST_FRAME_WAIT`).
const FIRST_PICTURE_HOLD: Duration = Duration::from_millis(250);

/// Whether the panel should be *showing* the current load, not just holding its first frame —
/// what a crossfade from a still to live video has to wait for. See [`FIRST_PICTURE_HOLD`].
pub fn presented() -> bool {
    first_frame_at().is_some_and(|t| t.elapsed() >= FIRST_PICTURE_HOLD)
}

fn first_frame_at() -> Option<Instant> {
    *FIRST_FRAME_AT.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn mark_frame_fed() -> bool {
    let first = FRAME_FED.bump_first();
    if first {
        *FIRST_FRAME_AT.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Instant::now());
    }
    first
}

fn mark_frame_fed_logged(backend: &str, since: Instant) -> bool {
    let first = mark_frame_fed();
    if first {
        tracing::info!("{backend} first frame fed {:?} after load", since.elapsed());
    }
    first
}

/// Every NDL entry point is a process singleton and none is documented as thread-safe, so one lock
/// serializes all of them. Poison-tolerant: a panic mid-FFI leaves no Rust state to corrupt, and
/// refusing the lock afterwards would only turn it into a dead video plane.
static FFI_LOCK: Mutex<()> = Mutex::new(());

fn lock_ffi() -> MutexGuard<'static, ()> {
    FFI_LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn unload_count() -> u64 {
    UNLOAD_COMPLETED.count()
}

/// Lets an unloaded load's callbacks land before the next load is armed: the video-only retry
/// after a rejected audio-enabled load, or a reload for a new stream format. Waits for its
/// `UNLOADCOMPLETED`, then a fixed settle for anything still in flight behind it.
/// `unloads_before` is [`unload_count`] from before that load: the caller's own teardown may
/// have unloaded already, and a spent callback must not be waited out.
pub(crate) fn settle_before_retry(unloads_before: u64) {
    poll_until(CALLBACK_SETTLE, || UNLOAD_COMPLETED.count() != unloads_before);
    std::thread::sleep(CALLBACK_SETTLE);
}

/// Blocks up to [`LOAD_COMPLETE_TIMEOUT`] for the armed load's `LOADCOMPLETED`. Returns `false` on
/// timeout. The audio-enabled load has its own wait — see `v2::NdlVideo::prime_audio`.
fn wait_load_completed() -> bool {
    // Also exits on FATAL: it won't change by waiting, unlike pending callbacks.
    poll_until(LOAD_COMPLETE_TIMEOUT, || LOAD_COMPLETED.fired() || fatal());
    if LOAD_COMPLETED.fired() {
        return true;
    }
    if fatal() {
        tracing::warn!("NDL load reported a fatal state — not waiting out the rest of {LOAD_COMPLETE_TIMEOUT:?}");
    } else {
        tracing::warn!("NDL load: no LOADCOMPLETED within {LOAD_COMPLETE_TIMEOUT:?} — holding the first frames");
    }
    false
}

/// Count of NDL-touching threads leaked past `SHUTDOWN_JOIN_TIMEOUT` (see
/// `services::join`), not yet confirmed exited. A leaked thread may still be
/// inside an `NDL_Direct*` call and still holds a live decode session — a second load on top
/// of that races it instead of starting clean, reproducing as an undecodable stream rather than
/// a clean failure.
///
/// No way to force this: an OS thread can't be safely cancelled mid-FFI-call, and racing the
/// unload against it is the exact hazard this guards against. So every `load()` refuses while
/// nonzero, and dropping the [`LeakGuard`] clears it in-process (no restart) once the leaked
/// thread actually returns — its handle's `Drop` has run the real unload by then.
static LEAKED_THREADS: AtomicUsize = AtomicUsize::new(0);
static CANCELLED_LOADS: AtomicUsize = AtomicUsize::new(0);

pub struct LoadGuard;

pub fn suspend_loads() -> LoadGuard {
    CANCELLED_LOADS.fetch_add(1, Ordering::SeqCst);
    LoadGuard
}

impl Drop for LoadGuard {
    fn drop(&mut self) {
        CANCELLED_LOADS.fetch_sub(1, Ordering::SeqCst);
    }
}

/// One leaked NDL-touching thread, for as long as this value lives (see [`LEAKED_THREADS`]).
///
/// A guard rather than a `poison`/`recovered` pair of calls: both ways of mispairing them are
/// silent — a missed decrement refuses streaming until restart, an extra one re-permits it while a
/// thread is still inside NDL. Ownership makes the pairing structural.
pub struct LeakGuard(());

impl Drop for LeakGuard {
    fn drop(&mut self) {
        // The teardown that poisoned skipped `quit`, and a warm NDL breaks the next load. Loads
        // stay suspended until it has run.
        let _held = suspend_loads();
        if LEAKED_THREADS.fetch_sub(1, Ordering::SeqCst) == 1 {
            quit();
            tracing::info!(
                "NDL recovered: the wedged decode thread finished and unloaded cleanly — streaming re-enabled"
            );
        }
    }
}

/// Caller must arrange the guard to drop when the thread actually finishes, however late.
/// Leaking it (`mem::forget`) means recovery is never signalled.
#[must_use = "NDL stays poisoned until this guard drops — hold it until the wedged thread returns"]
pub fn poison() -> LeakGuard {
    if LEAKED_THREADS.fetch_add(1, Ordering::SeqCst) == 0 {
        tracing::error!(
            "NDL poisoned: a decode thread is wedged past its join deadline — streaming \
             refused until it actually finishes (no safe way to force it sooner)"
        );
    }
    LeakGuard(())
}

/// The bounded join every NDL-touching thread gets: one still running past the deadline may be
/// inside an NDL call, so it poisons NDL ([`poison`]) for as long as it runs rather than being
/// raced by the unload. `false` if it was left running.
pub fn join_thread(handle: std::thread::JoinHandle<()>, name: &str) -> bool {
    crate::services::join::join_with_timeout(handle, crate::services::join::SHUTDOWN_JOIN_TIMEOUT, name, poison)
}

/// The latest session teardown running off the UI thread, so the menu comes back at once.
static TEARDOWN: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);

/// Runs `teardown` (which ends in its own `quit()`) on a background thread, after any earlier one.
/// NDL init and process exit wait for it through [`await_teardown`], so an unload never races a load.
pub fn defer_teardown(teardown: impl FnOnce() + Send + 'static) {
    let mut slot = TEARDOWN.lock().unwrap_or_else(PoisonError::into_inner);
    let prev = slot.take();
    *slot = Some(std::thread::spawn(move || {
        if let Some(prev) = prev {
            let _ = prev.join();
        }
        teardown();
    }));
}

/// Undoes the init of a connect that ended with no session to quit it: a warm NDL breaks the next
/// load. A thread the attempt leaked may still be inside NDL, so its [`LeakGuard`] quits instead.
pub fn quit_after_failed_connect() {
    if LEAKED_THREADS.load(Ordering::SeqCst) == 0 {
        defer_teardown(quit);
    }
}

/// Blocks until a [`defer_teardown`] still in flight has finished. Bounded: every join in a
/// session teardown has a timeout.
pub fn await_teardown() {
    let handle = TEARDOWN.lock().unwrap_or_else(PoisonError::into_inner).take();
    if let Some(handle) = handle {
        let _ = handle.join();
    }
}

/// Checked early by `session::connect` to avoid holding a host slot for a connect that can only fail.
pub fn ensure_not_poisoned() -> Result<()> {
    // Cancelled media init must complete before another load.
    if CANCELLED_LOADS.load(Ordering::SeqCst) > 0 {
        bail!("Previous connection is still being cancelled — try reconnecting shortly");
    }
    if LEAKED_THREADS.load(Ordering::SeqCst) > 0 {
        bail!("NDL is still tearing down a wedged decode thread from the previous session — try reconnecting shortly");
    }
    Ok(())
}

/// The firmware's role template for native apps. It names the bus prefix its media player
/// registers under when the player needs one.
const NDK_ROLE_TEMPLATE: &str = "/usr/share/rolegen/templates/NDK.json";
const MEDIA_PLAYER_BUS: &str = "com.webos.media.smp.";

/// Refuses a load this install's bus role cannot play. A role is written at install, and a
/// firmware update that moves the player onto `com.webos.media.smp.*` leaves an older role
/// without that name: `NDL_DirectMediaLoad` then never returns. Only a reinstall rewrites it.
/// Probed once a run.
pub fn ensure_media_role() -> Result<()> {
    static STALE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *STALE.get_or_init(media_role_stale) {
        bail!("this TV's last update blocks Punktfunk's video. Reinstall Punktfunk from the Homebrew Channel");
    }
    Ok(())
}

fn media_role_stale() -> bool {
    let wants_player_bus = std::fs::read_to_string(NDK_ROLE_TEMPLATE).is_ok_and(|t| t.contains(MEDIA_PLAYER_BUS));
    if !wants_player_bus {
        return false;
    }
    let Ok(name) = CString::new(format!("{MEDIA_PLAYER_BUS}punktfunk{}", std::process::id())) else {
        return false;
    };
    match super::ls2::may_register(&name) {
        Ok(Ok(())) => false,
        Ok(Err(why)) => {
            tracing::warn!(%why, "media role predates this firmware: the player bus name is refused");
            true
        }
        // No bus library means no answer, not a refusal.
        Err(e) => {
            tracing::debug!("media role probe skipped: {e:#}");
            false
        }
    }
}

static INIT_DONE: AtomicBool = AtomicBool::new(false);

/// Calls `NDL_DirectMediaInit` once (process-global, idempotent-guarded). One symbol, two
/// prototypes: `api2` picks the app-id-only form v2 declares, against v1's app id plus
/// resource-released callback (always NULL here). See [`ffi::Common`].
fn ensure_init(app_id: &str, api2: bool) -> Result<()> {
    // The last session may still be unloading behind the menu.
    await_teardown();
    // Resolved before the flag flips: a library that fails to resolve must not leave `INIT_DONE`
    // set with nothing initialised (every later call would answer `Ok`), and `quit` relies on a
    // set flag meaning the table resolved.
    let fns = ffi::common()?;
    if INIT_DONE.swap(true, Ordering::SeqCst) {
        return Ok(());
    }
    let c_app_id = CString::new(app_id).unwrap_or_default();
    if let Err(e) = fns.init(&c_app_id, api2) {
        INIT_DONE.store(false, Ordering::SeqCst);
        return Err(e);
    }
    Ok(())
}

/// Logs whether the TV's Sound Out passes multi-channel PCM right now — the first line to read
/// when a surround session sounds like stereo. Called by `session::connect` for sessions wider
/// than stereo.
///
/// Diagnostic only: the session asks for the user's layout regardless and webOS folds what its
/// output can't pass. The answer describes NDL's own PCM path, not the SDL device the software
/// route plays through, and reads `Supported` only with Sound Out on Pass Through.
pub fn log_audio_output() {
    if device::ndl_generation() != NdlGeneration::V2 {
        return;
    }
    // The query answers nothing before `NDL_DirectMediaInit`, and this runs a moment before the
    // load would have called it anyway — process-global and idempotent, so it is the same init.
    if let Err(e) = ensure_init(&app_id(), true) {
        tracing::warn!("NDL init for the audio-output query: {e:#}");
        return;
    }
    tracing::info!("NDL audio output: {:?}", ffi::multichannel_pcm_status());
}

/// Spawns the clock plane, which carries the load's prime until `LOADCOMPLETED` (see
/// `NdlVideo::run_clock_plane`).
///
/// NDL paces the *picture* off a fed audio plane — without one it ignores presentation times and
/// the picture stalls (docs/NOTES.md § "NDL's audio plane"). Spawned for every stream whose load
/// got a plane, and for the HDR calibration feed.
pub fn spawn_clock_plane(
    plane: std::sync::Arc<dyn crate::core::media::AudioPlane>,
    stop: std::sync::Arc<AtomicBool>,
    route: &'static str,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("punktfunk-webos-clock".into())
        .spawn(move || {
            plane.run_keepalive(&stop, route);
        })
}

/// Overridable for dev builds. NDL keys its session on the caller's app id, so a mismatch fails
/// the load.
pub fn app_id() -> String {
    std::env::var("APPID").unwrap_or_else(|_| "io.unom.punktfunk.client-webos".into())
}

/// Process-wide NDL teardown, after every decode session has dropped. Session exits reach it
/// through [`defer_teardown`]; a mid-stream reload calls it between its unload and its next load.
pub fn quit() {
    // What the closed decoder missed says nothing about the next one.
    MISSED.store(false, Ordering::SeqCst);
    if !INIT_DONE.swap(false, Ordering::SeqCst) {
        return;
    }
    // Same symbol on both generations, so no branch needed — and the table must have resolved
    // for `INIT_DONE` to have been set.
    if let Ok(fns) = ffi::common() {
        fns.quit();
    }
}
