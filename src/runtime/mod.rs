use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use pf_client_core::settings::StreamSurface;
use punktfunk_core::config::CompositorPref;

use crate::core::model::ConnectTarget;
use crate::core::settings::{ConsoleSettings, TvSettings};
use crate::platform::webos::cursor;
use crate::platform::webos::gamepad;
use crate::platform::webos::keyboard;
use crate::platform::webos::mouse;
use crate::services::store;
use crate::session;

/// What a host lists this TV as, from a pairing and from a launch it does not know.
const DEVICE_NAME: &str = "webOS TV";

struct PendingConnect {
    handle: Option<std::thread::JoinHandle<Result<session::Connected>>>,
    attempt: std::sync::Arc<session::ConnectAttempt>,
}

impl PendingConnect {
    fn is_finished(&self) -> bool {
        self.handle.as_ref().is_none_or(std::thread::JoinHandle::is_finished)
    }

    /// `true` once: the host's operator is deciding about this TV.
    fn take_pending(&self) -> bool {
        self.attempt.take_pending()
    }

    /// The connect's result, and what its dial changed of the host's ML-DSA-87 pin, which is
    /// there whether the connect ended `Ok` or `Err`.
    fn join(
        mut self,
    ) -> (
        std::thread::Result<Result<session::Connected>>,
        Option<punktfunk_core::client::PqPin>,
    ) {
        let joined = self.handle.take().expect("pending connect handle").join();
        (joined, self.attempt.pq_pin())
    }
}

impl Drop for PendingConnect {
    fn drop(&mut self) {
        let Some(handle) = self.handle.take() else { return };
        let guard = self.attempt.cancel();
        // Hold the load gate before returning to a menu that can launch another session.
        let joiner = std::thread::spawn(move || {
            if let Ok(Ok(connected)) = handle.join() {
                teardown(connected);
            }
            drop(guard);
        });
        let mut abandoned = ABANDONED_CONNECTS.lock().unwrap_or_else(PoisonError::into_inner);
        abandoned.retain(|j| !j.is_finished());
        abandoned.push(joiner);
    }
}

/// The joiners [`PendingConnect`]'s drop leaves behind, until they finish.
///
/// Not `ndl::defer_teardown`: a connect already inside its NDL load calls `await_teardown`
/// itself, which would then join the very thread joining it. Only the exit action waits on these
/// ([`await_abandoned_connects`]): the host refuses a power action while a session is live, and a
/// connect abandoned mid-handshake holds one until its joiner says goodbye.
static ABANDONED_CONNECTS: Mutex<Vec<std::thread::JoinHandle<()>>> = Mutex::new(Vec::new());

/// Blocks until every abandoned connect has been wound down. Bounded: the handshake has its own
/// timeout and the session teardown joins with one.
fn await_abandoned_connects() {
    let abandoned = std::mem::take(&mut *ABANDONED_CONNECTS.lock().unwrap_or_else(PoisonError::into_inner));
    for joiner in abandoned {
        let _ = joiner.join();
    }
}

/// Ends a session nothing will stream, in the order the host and NDL expect.
fn teardown(connected: session::Connected) {
    connected.disconnect_quit();
    connected.shutdown_and_quit();
}

/// A launch handed from the menu to the streaming loop: the joined connect, with its first
/// frame already on the plane when it succeeded, and the settings it was started with.
struct ConnectOutcome {
    connected: Result<session::Connected>,
    /// What was dialled, kept so a lost link can be dialled again (`stream`'s reconnect).
    target: ConnectTarget,
    settings: store::Settings,
    /// Whether the user's pick was `Automatic` — `settings.gamepad_type()` has already been
    /// resolved against the attached pad, so this is the only thing left that says a pad
    /// hotplugged mid-stream should re-decide the kind rather than keep the session default.
    gamepad_auto: bool,
    /// What to do to this host when the app exits, captured in the menu because a Quit out of
    /// the stream never returns there.
    ///
    /// Carried unfired all the way to `run_inner`'s single exit: the host refuses a cert-lane
    /// power action while a session is live, so this may only run once every teardown path has
    /// been through. Firing it where it is *decided* rather than where that is guaranteed is
    /// what the one exit site exists to prevent.
    exit_plan: Option<crate::services::power::ExitPlan>,
}

/// Resolves a `GamepadType::Auto` preference against the attached controller, for this
/// session only.
///
/// Session-only on purpose: the returned `Settings` drives the handshake and the stream
/// loop, while the stored document keeps saying `Automatic`. Resolving into the stored value instead would turn
/// a preference that means "match my pad" into a fixed pad kind the next time a different
/// controller was plugged in.
fn resolve_gamepad_type(mut settings: store::Settings, game_controller: &sdl3::GamepadSubsystem) -> store::Settings {
    if settings.gamepad_type() != store::GamepadType::Auto {
        return settings;
    }
    if let Some(detected) = gamepad::detect_type(game_controller) {
        tracing::info!("controller Automatic → {detected:?} (mirroring the attached pad)");
        settings.set_gamepad_type(detected);
    }
    settings
}

/// Start the connect on its own thread. The caller joins it once `PendingConnect::is_finished`
/// says so (the console keeps its Connecting card up meanwhile; a reconnect polls it in
/// `stream::wait_on`). `waits_for_approval` is [`session::ConnectParams::waits_for_approval`].
fn spawn_connect(
    identity: (String, String),
    target: ConnectTarget,
    settings: store::Settings,
    waits_for_approval: bool,
) -> Result<PendingConnect> {
    let (host, port, fp, pq, saved, launch, profile, overrides) = (
        target.host,
        target.port,
        target.fingerprint,
        target.pq,
        target.saved,
        target.launch,
        target.profile,
        target.overrides,
    );
    let attempt = std::sync::Arc::new(session::ConnectAttempt::default());
    let worker_attempt = attempt.clone();
    std::thread::Builder::new()
        .name("punktfunk-webos-connect".into())
        .spawn(move || {
            let native = crate::platform::webos::device::native_mode();
            let mut mode = settings.stream_mode(native, StreamSurface::Output);
            // The host's size and rate for the title, fitted to the panel.
            if let Some(o) = &overrides {
                let max = punktfunk_core::render_scale::max_dimension(&settings.codec);
                mode = punktfunk_core::game_overrides::fit(mode, native, o, max);
            }
            tracing::info!(
                "requesting {}x{}@{}",
                mode.width,
                mode.height,
                punktfunk_core::config::hz_label(mode.millihz())
            );
            session::connect(
                &session::ConnectParams {
                    host,
                    port,
                    mode,
                    bitrate_kbps: settings.bitrate_kbps,
                    hdr_enabled: settings.hdr_enabled,
                    ten_bit_sdr: settings.ten_bit_sdr,
                    split_encode: settings.split_encode(),
                    audio_channels: settings.audio_channels,
                    identity,
                    device_name: DEVICE_NAME.into(),
                    pin: Some(fp),
                    pq,
                    offer_pq: saved,
                    launch,
                    profile,
                    // The Connecting card and the reconnect toast both cancel it.
                    timeout: crate::services::budget::CONNECT,
                    waits_for_approval,
                    codec: settings.codec_pref(),
                    compositor: CompositorPref::from_name(&settings.compositor).unwrap_or(CompositorPref::Auto),
                    gamepad_type: settings.gamepad_type(),
                    cursor_capture: settings.cursor_capture(),
                    // `true` deliberately, whatever is attached right now: this is the SESSION-level
                    // cap, and the host advertises `HOST_CAP_PAD_AUDIO` only in reply to it. A pad
                    // plugged in later re-declares per-pad through `set_pad_audio_caps`, but only
                    // inside a session that claimed the cap up front — probing here would cost hotplug.
                    pad_audio_caps: crate::session::pad_audio::caps_for(&settings, true, true),
                    audio_route: settings.audio_route(),
                    present_priority: settings.present_priority(),
                    display_hdr: settings.hdr_display().hdr_meta(),
                    screen_wish: punktfunk_core::quic::v2::hello::ScreenWish::parse(&settings.host_screen),
                },
                &worker_attempt,
            )
        })
        .map(|handle| PendingConnect {
            handle: Some(handle),
            attempt,
        })
        .context("spawn connect thread")
}

/// Set by signal handler; read as extra quit condition (webOS uses SIGTERM before SIGKILL).
static QUIT_REQUESTED: AtomicBool = AtomicBool::new(false);

/// Async-signal-safe handler: just set the flag, cleanup happens at next poll.
extern "C" fn handle_term_signal(_signum: libc::c_int) {
    QUIT_REQUESTED.store(true, Ordering::Relaxed);
}

/// Install SIGTERM/SIGINT handlers (best-effort; failure uses OS default).
fn install_signal_handlers() {
    // SAFETY: function pointer matches libc::signal's documented safe shape
    unsafe {
        libc::signal(libc::SIGTERM, handle_term_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, handle_term_signal as *const () as libc::sighandler_t);
    }
}

/// Turns core dumps off and deletes the ones earlier crashes left in `dir`.
///
/// A panic aborts, and the kernel writes `core.<pid>` into the app's directory: 20–130 MB
/// each, on the partition every developer app shares. The panic hook already logs the crash.
fn disable_core_dumps(dir: &std::path::Path) {
    let none = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `none` is a valid `rlimit` that outlives the call.
    if unsafe { libc::setrlimit(libc::RLIMIT_CORE, &none) } != 0 {
        let error = std::io::Error::last_os_error();
        tracing::warn!(%error, "core dump limit not lowered");
    }
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        if !entry.file_name().to_str().is_some_and(is_core_dump) {
            continue;
        }
        match std::fs::remove_file(entry.path()) {
            Ok(()) => tracing::info!(file = ?entry.file_name(), "removed an old core dump"),
            Err(error) => tracing::warn!(file = ?entry.file_name(), %error, "core dump not removed"),
        }
    }
}

/// `core.<pid>`, the name the kernel gives a dump.
fn is_core_dump(name: &str) -> bool {
    name.strip_prefix("core.")
        .is_some_and(|pid| !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()))
}

/// Yellow-button log overlay state (process-lifetime; the stream loop is its only reader).
/// Explicit discriminants: `cycle_log_overlay` stores `next as u8` and
/// `log_overlay_state` decodes it — the two must agree.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LogOverlayState {
    Off = 0,
    /// Live tail — updates every refresh.
    Live = 1,
    /// Frozen snapshot for stable reading.
    Frozen = 2,
}

static LOG_OVERLAY_STATE: AtomicU8 = AtomicU8::new(0);
static FROZEN_LOG_LINES: OnceLock<Mutex<Vec<String>>> = OnceLock::new();

fn frozen_log_lines() -> &'static Mutex<Vec<String>> {
    FROZEN_LOG_LINES.get_or_init(|| Mutex::new(Vec::new()))
}

fn log_overlay_state() -> LogOverlayState {
    match LOG_OVERLAY_STATE.load(Ordering::Relaxed) {
        1 => LogOverlayState::Live,
        2 => LogOverlayState::Frozen,
        _ => LogOverlayState::Off,
    }
}

/// Yellow button cycle Off → Live → Frozen → Off; capture on/off at boundaries.
fn cycle_log_overlay() {
    let next = match log_overlay_state() {
        LogOverlayState::Off => {
            crate::logger::set_ring_capture(true);
            LogOverlayState::Live
        }
        LogOverlayState::Live => {
            let mut snap = frozen_log_lines().lock().unwrap_or_else(PoisonError::into_inner);
            *snap = crate::logger::recent_lines(overlay::LOG_LINES);
            drop(snap);
            // Nothing reads the ring while frozen — stop capturing so logging threads
            // (the video pump above all) drop back to a single atomic load per event.
            crate::logger::set_ring_capture(false);
            LogOverlayState::Frozen
        }
        LogOverlayState::Frozen => LogOverlayState::Off,
    };
    LOG_OVERLAY_STATE.store(next as u8, Ordering::Relaxed);
}

/// Current lines to render; None if Off.
fn log_overlay_lines() -> Option<Vec<String>> {
    match log_overlay_state() {
        LogOverlayState::Off => None,
        LogOverlayState::Live => Some(crate::logger::recent_lines(overlay::LOG_LINES)),
        LogOverlayState::Frozen => Some(
            frozen_log_lines()
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
        ),
    }
}

pub fn run() -> Result<()> {
    install_signal_handlers();
    // Streams to a dev machine when `task deploy TELEMETRY=...` passed a
    // destination as a launch param; otherwise a versioned file under the app's
    // own writable directory (falls back to `/tmp` off-device, e.g. when
    // smoke-testing this binary on a Linux dev box before packaging). `_guard`
    // flushes the background writer thread `non_blocking` spawns — held for the
    // whole process so logging never blocks a caller (in particular the
    // video-pump thread) on a slow disk or a dev machine not draining its
    // telemetry listener fast enough.
    let app_dir = crate::services::tv_store::home();
    let files = crate::logger::LogFiles {
        dir: app_dir.clone(),
        app: "punktfunk-webos",
        version: crate::core::VERSION,
    };
    let _guard = crate::logger::init_subscriber(files, &[], None).context("init logger")?;
    tracing::info!("punktfunk-webos starting");
    disable_core_dumps(&app_dir);
    // Logged before anything else can fail: a report from a model neither developer
    // owns is only actionable if the log says what it was running on.
    crate::platform::webos::device::DeviceInfo::detect().log();
    // Before any text is read: the kit, the stream overlays and the menu notices all word
    // themselves in the TV's language.
    let tags = crate::platform::webos::device::ui_languages();
    let language = pf_l10n::set_languages(tags);
    tracing::info!(?tags, language, "UI language");
    // Before settings load or any UI exists: `store::load` clamps against the caps.
    crate::services::tv_store::install(crate::platform::webos::device::video_caps());
    // A panic on ANY thread otherwise goes only to stderr, which a SAM-launched
    // native app has no terminal for — the app simply vanishes back to the
    // launcher with nothing written down. Routing it through `tracing` puts the
    // message and location in the same log as everything else, which is the
    // difference between "it crashed" and a diagnosable report. (This catches Rust
    // panics only; a fault inside the vendor decode libraries kills the process
    // outright and is visible only as a log that stops mid-session.)
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        tracing::error!(
            "PANIC on thread {:?}: {info}",
            std::thread::current().name().unwrap_or("unnamed"),
        );
        // Global compositor state: a panic mid-stream would otherwise leave the whole
        // TV without a cursor.
        cursor::restore_on_exit();
        // `panic = "abort"`: nothing else would get the line above out of the appender's queue.
        // An unwinding build may survive the panic, and a flush would end its logging.
        if cfg!(panic = "abort") {
            crate::logger::flush();
        }
        default_hook(info);
    }));

    // Errors from here on only ever reached stderr, which is invisible for a
    // webOS native app with no attached terminal.
    match run_inner() {
        Ok(()) => Ok(()),
        Err(e) => {
            tracing::error!("error: {e:#}");
            Err(e)
        }
    }
}

/// How one pass through the menu ended.
enum UiOutcome {
    /// A launch was committed; the stream loop takes it from here. Boxed: the shared settings
    /// document inside is hundreds of bytes and the other two arms carry almost nothing.
    Launch(Box<ConnectOutcome>),
    /// The user (or the OS) asked to close the app, carrying the last launched host's exit action
    /// UNFIRED — see [`ConnectOutcome::exit_plan`] for why nothing runs it here.
    Quit(Option<crate::services::power::ExitPlan>),
    /// The remote's Blue key: run HDR calibration, then re-enter the menu. Carries the exit
    /// action the way [`Self::Quit`] does, for an app closed from the calibration screen.
    Calibrate(Option<crate::services::power::ExitPlan>),
}

enum StreamOutcome {
    /// The system asked the app to close (not just this stream) — exit fully.
    Quit,
    /// The host ended the session, or the user held Back — go back to the menu instead of
    /// exiting the app.
    ReturnToMenu,
}

mod calibration;
mod console_flow;
mod input;
mod overlay;
mod pad_session;
mod pads;
mod session_ext;
mod stream;
use input::*;
use stream::run_inner;

#[cfg(test)]
mod tests {
    use super::*;
    use punktfunk_core::config::Mode;

    #[test]
    fn only_kernel_dumps_are_swept() {
        assert!(is_core_dump("core.4007"));
        for keep in ["core", "core.", "core.json", "core.12a", "score.1", "settings.json"] {
            assert!(!is_core_dump(keep), "{keep}");
        }
    }

    /// What this TV asks a host for: the panel where the document says Native (`0`) on either axis
    /// or Match window, else the picked size as it stands. A Native rate is the panel's exact one.
    #[test]
    fn a_tv_asks_for_its_panel_or_the_picked_mode() {
        const UHD: Mode = Mode::exact(3840, 2160, 60_000);
        const NTSC: Mode = Mode::exact(3840, 2160, 59_940);
        const HD: Mode = Mode::exact(1920, 1080, 60_000);
        // The row, the stored size and rate, match_window, render scale, codec, the panel, the
        // mode asked for.
        #[rustfmt::skip]
        let rows = [
            ("native", (0, 0, 0), false, 1.0, "auto", UHD, (3840, 2160, 60_000)),
            ("native 1080p", (0, 0, 0), false, 1.0, "auto", HD, (1920, 1080, 60_000)),
            ("native 59.94 Hz", (0, 0, 0), false, 1.0, "auto", NTSC, (3840, 2160, 59_940)),
            ("width native", (0, 720, 0), false, 1.0, "auto", UHD, (3840, 2160, 60_000)),
            ("height native", (1280, 0, 0), false, 1.0, "auto", UHD, (3840, 2160, 60_000)),
            ("match window", (0, 0, 0), true, 1.0, "auto", NTSC, (3840, 2160, 59_940)),
            ("match window over a size", (1280, 720, 0), true, 1.0, "auto", UHD, (3840, 2160, 60_000)),
            ("match window, picked rate", (1280, 720, 120), true, 1.0, "auto", UHD, (3840, 2160, 120_000)),
            ("a size", (1280, 720, 0), false, 1.0, "auto", NTSC, (1280, 720, 59_940)),
            ("a size and rate", (1280, 720, 120), false, 1.0, "auto", UHD, (1280, 720, 120_000)),
            ("a size over the panel", (3840, 2160, 0), false, 1.0, "auto", HD, (3840, 2160, 60_000)),
            ("picked 60 Hz", (0, 0, 60), false, 1.0, "auto", NTSC, (3840, 2160, 60_000)),
            ("picked 120 Hz", (0, 0, 120), false, 1.0, "auto", NTSC, (3840, 2160, 120_000)),
            ("half scale", (0, 0, 0), false, 0.5, "auto", UHD, (3840, 2160, 60_000)),
            ("scale over a size", (1920, 1080, 0), false, 2.0, "h264", UHD, (1920, 1080, 60_000)),
            ("size past the codec limit", (5120, 2880, 0), false, 1.0, "h264", UHD, (5120, 2880, 60_000)),
            ("odd size", (1367, 769, 0), false, 1.0, "auto", UHD, (1367, 769, 60_000)),
        ];
        let fresh = store::Settings::default();
        assert_eq!(
            fresh.stream_mode(UHD, StreamSurface::Output),
            UHD,
            "a new document is Native"
        );
        for (name, (width, height, refresh_hz), match_window, render_scale, codec, panel, want) in rows {
            let settings = store::Settings {
                width,
                height,
                refresh_hz,
                match_window,
                render_scale,
                codec: codec.into(),
                ..store::Settings::default()
            };
            let asked = settings.stream_mode(panel, StreamSurface::Output);
            assert_eq!(asked, Mode::exact(want.0, want.1, want.2), "{name}");
        }
    }
}
