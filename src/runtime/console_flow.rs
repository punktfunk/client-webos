//! The shared gamepad shell, this client's menu. It hands a launch or a quit back to the
//! streaming loop as a [`UiOutcome`], and reloads the settings document on every entry.
//!
//! The shell renders through its own GL context on the app's window. See `console::gl`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use pf_client_core::console::{OverlayAction, PointerButton, PointerInput, SessionPhase};
use pf_client_core::menu_nav::{MenuEvent, MenuNav, MenuSample, PadInfo};
use pf_console_app::service::{Client, Service};
use pf_console_ui::{
    Console, ConsoleEntry, ConsoleHandles, ConsoleOptions, Device, InputSource, Key, PadTestState, Platform, Viewport,
};
use punktfunk_core::client::PqPin;
use punktfunk_core::reject::RejectReason;
use punktfunk_core::PunktfunkError;

use super::cues::{self, Cues};
use super::*;
use crate::core::perf::{ArtSnapshot, Perf};
use crate::services::store::console::ConsoleStore;
use crate::services::store::{shared, StateWriter};

pub(super) use crate::console::ConsoleGl;

/// Target period when the swap does not block — a driver that ignores the vsync request would
/// otherwise spin this loop at whatever the GPU can manage.
pub(super) const TICK_BUDGET: Duration = Duration::from_millis(16);

/// Once the shell reports itself idle (no input it saw for ten seconds), it is being looked at,
/// not used: one extra frame period between swaps. Android's console does the same, for the same
/// reason — an idle carousel should not keep a TV's panel at full rate. Any input restores it on
/// the next frame.
const IDLE_FRAME_STEP: Duration = Duration::from_millis(16);

/// Run the shell until it commits a launch or asks to leave.
pub(super) fn run(
    window: &sdl3::video::Window,
    gl: &mut Option<ConsoleGl>,
    events: &mut sdl3::EventPump,
    game_controller: &sdl3::GamepadSubsystem,
    open_pads: &mut pads::Pads,
    identity: &(String, String),
    opening: Opening,
) -> Result<UiOutcome> {
    let Opening {
        notice,
        first,
        played,
        streamed,
        pairings,
    } = opening;
    let state = crate::services::tv_store::load();
    let writer = Arc::new(StateWriter::spawn(state.clone()));
    let store = Arc::new(ConsoleStore::new(state, writer));
    let handles = ConsoleHandles::new();
    let client = Client {
        device_name: super::DEVICE_NAME.into(),
        build: format!(
            "punktfunk-webos {} (webos {})",
            crate::core::VERSION,
            std::env::consts::ARCH
        ),
        // The notices `build.rs` writes beside the crate, compiled in deflated: the ipk ships no copy.
        notices: include_bytes!(concat!(env!("OUT_DIR"), "/notices.deflate")),
        // The speed test measures the cipher a stream to this TV uses.
        video_caps: crate::session::cipher::cipher_caps(),
        browse: Some(Box::new(crate::services::discovery::MdnsBrowse::start())),
    };
    let mut service = Service::new(handles.clone(), store.clone(), identity.clone(), client);
    service.pairings = pairings;

    let console_gl = bring_up(gl, window, true).context("console: GL host")?;

    let opts = ConsoleOptions {
        device: Device {
            platform: Platform::WebOS,
            name: super::DEVICE_NAME.into(),
            // Core reports it once a host holds a request.
            code: None,
            version: format!("{} \u{b7} core {}", crate::core::VERSION, env!("PF_CORE_VERSION")),
            system_keyboard: false,
            tv: true,
            spatial: false,
            // The shell is the only UI: no "Controller-optimized UI" row to turn it off.
            fallback_ui: false,
            // NDL has no PyroWave; AV1 only where the Hello offers it (`VideoCaps::codec_prefs`).
            pyrowave_ok: false,
            av1_ok: crate::core::caps::video_caps()
                .codec_prefs()
                .contains(&crate::core::model::CodecPref::Av1),
            // The HDR row turns on without asking first.
            hdr_no_headroom: false,
            screen: None,
            // `Service` answers no `SetHidden` or `FetchHidden`: no title offers Hide for me.
            hides: false,
            ..Device::default()
        },
        store: Some(store.clone()),
        gpu_cache_bytes: crate::console::GPU_CACHE_BYTES,
        // The host's profile picker: `Service` answers its list, wake and pick.
        profiles: true,
        // `Service` has no password prompt: a locked profile is dialled as it stands.
        prompts_unlock: false,
        // The same list `run` set the language from, for the kit's own `set_languages`.
        languages: crate::platform::webos::device::ui_languages().to_vec(),
    };
    // After a launch, the shelf of the host launched on; otherwise where Start in and the default
    // host say. The shell sends that shelf's fetch itself.
    let entry = match played {
        Some(name) => service
            .row_named(name)
            .map_or(ConsoleEntry::Home, |row| ConsoleEntry::Library(Box::new(row))),
        None => start_entry(&service, &store, first),
    };
    let opened_on_a_shelf = !matches!(entry, ConsoleEntry::Home);
    let mut console = Console::new(opts, entry, &handles).context("console: shell")?;
    let (sounds, sounds_thread) = crate::platform::webos::menu_sound::start();
    console.play_sounds_on(sounds);
    // Every tab drawn once, unseen, so the GL driver compiles their programs now rather than
    // stalling 50–170 ms on the first visit to each. Each frame is flushed and waited out
    // behind the splash: one flush for the whole tour allocates every frame's textures at once.
    {
        let warm = Instant::now();
        let (w, h) = window.size_in_pixels();
        if let Ok(surface) = console_gl.surface(w, h) {
            console.warm_up(surface.canvas(), &Viewport::plain(w, h), |canvas| {
                if let Some(mut gpu) = canvas.direct_context() {
                    let _ = gpu.flush_submit_and_sync_cpu();
                }
            });
        }
        tracing::info!("console: warmed the tabs in {} ms", warm.elapsed().as_millis());
    }
    if let Some(notice) = notice {
        handles.console.set_notice(notice);
    }

    // What this panel costs, for the log "Send logs to host" carries — see `core::perf`.
    // Labelled by where the shell came up: entering on a shelf is the case that loads art, and
    // the case the CX reports as slow.
    let mut perf = Perf::new();
    perf.mark(if opened_on_a_shelf { "library" } else { "home" });
    let mut nav = MenuNav::new();
    let mut cues = Cues::new();
    let mut sample = MenuSample::default();
    // The input test's last reading, so an unchanged one is not sent again.
    let mut test_last: Option<PadReading> = None;
    let mut pads: Vec<PadInfo> = Vec::new();
    // The open pad's name, or `None` when what SDL has open is the Magic Remote. Refreshed on
    // hotplug only to avoid per-frame string allocations.
    open_pads.sync(game_controller);
    let mut pad_name: Option<String> = open_pads.first_name();
    // What the shell was told last frame, so `pads` is rebuilt only when it changes.
    // `None` means "not built yet": an inner `None` is a real answer (no pad), so a plain
    // `Option` could not tell the two apart and left a removed pad's legend standing.
    let mut last_pref: Option<Option<punktfunk_core::config::GamepadPref>> = None;
    let mut menu_out: Vec<MenuEvent> = Vec::new();
    // Seeded from live key state, as the stream loop does: these are rising-edge polls, and the
    // console is often entered BY a held Back — the EXIT gesture that left HDR calibration or
    // cancelled a reconnect. Seeded `false`, its still-down key read as a fresh press on the
    // first tick and quit the app.
    let mut home_held =
        crate::platform::webos::input::webos_scancode_down(crate::platform::webos::input::WEBOS_HOME_SCANCODE);
    let mut exit_held =
        crate::platform::webos::input::webos_scancode_down(crate::platform::webos::input::WEBOS_EXIT_SCANCODE);
    // The one resolver for the remote's own keys in this loop — see `RemoteKeys`.
    let mut remote_keys = crate::platform::webos::input::RemoteKeys::default();
    // A launch the shell committed: the connect runs while the shell keeps drawing its
    // Connecting card.
    let mut connect: Option<Started> = None;
    // A connect that landed, held while the shell keeps animating until its first frame
    // reaches NDL: leaving now would freeze the Connecting card for the whole wait.
    let mut reveal: Option<Reveal> = None;

    let outcome = 'ui: loop {
        let frame_start = Instant::now();
        if QUIT_REQUESTED.load(Ordering::Relaxed) {
            tracing::warn!("SIGTERM/SIGINT received in the console");
            break 'ui UiOutcome::Quit(exit_plan(&service, streamed));
        }
        // Captured, or webOS kills the app rather than backgrounding it.
        if home_key_fired(&mut home_held) {
            crate::platform::webos::luna::launch_home();
        }
        // A held/root-level Back arrives as the discrete EXIT key, not as a long Back.
        if exit_gesture_fired(&mut exit_held) {
            tracing::info!("console: EXIT gesture — quitting app");
            break 'ui UiOutcome::Quit(exit_plan(&service, streamed));
        }
        // webOS is documented to hand back a drawable that is not the window it was asked for
        // (handoff trap 10), while SDL reports pointer events in WINDOW coordinates. The shell
        // hit-tests in surface pixels, so the two have to be reconciled before it sees them.
        let scale = pointer_scale(window);

        for event in events.poll_iter() {
            use sdl3::event::Event;
            note_focus(&event);
            // Resolved once, here, and read just below. Never re-derive it.
            let remote = remote_keys.press(&event);
            // A thumb resting on a pad's touchpad must not hover and click rows.
            if crate::platform::webos::mouse::is_touch_emulated(&event) {
                continue;
            }
            // The Magic Remote's own keys, ahead of the match because SDL3 gives them neither a
            // scancode nor a keycode — the keycode arm would never see them (see
            // `platform::webos::input::RemoteKeys`). Read off the answer `remote_keys` already
            // gave, not a second look at the event: an OS auto-repeat resolves to `None` here
            // and is left to arms that cannot match a keycode-less key anyway.
            if let Some(key) = remote {
                use crate::platform::webos::input::RemoteKey;
                let ev = match key {
                    RemoteKey::Back => MenuEvent::Back,
                    // A Magic Remote has no Y, X or ⧉: its colour keys stand in for them.
                    RemoteKey::Red => MenuEvent::Secondary,
                    RemoteKey::Green => MenuEvent::Tertiary,
                    RemoteKey::Yellow => MenuEvent::View,
                    // HDR calibration has no row in the shared shell, so Blue opens it.
                    RemoteKey::Blue if !console.editing() => {
                        if crate::core::caps::video_caps().hdr {
                            tracing::info!("console: opening HDR calibration");
                            break 'ui UiOutcome::Calibrate(exit_plan(&service, streamed));
                        }
                        handles
                            .console
                            .set_notice(pf_l10n::console::console_webos_calibration_needs_hdr().to_string());
                        continue;
                    }
                    _ => continue,
                };
                console.menu(ev, InputSource::Keys);
                continue;
            }
            match event {
                Event::Quit { .. } => {
                    tracing::info!("quit during the console");
                    break 'ui UiOutcome::Quit(exit_plan(&service, streamed));
                }
                Event::GamepadAdded { which, .. } => {
                    if open_pads.add(game_controller, which).is_some() {
                        pad_name = open_pads.first_name();
                        // The legend describes the handle, so it is rebuilt with it.
                        last_pref = None;
                    }
                }
                Event::GamepadRemoved { which, .. } => {
                    // Only pads we hold: webOS enumerates the Magic Remote as a controller and it
                    // drops constantly, and clearing on its removal took the real pad's input
                    // away with it.
                    if open_pads.remove(which).is_some() {
                        // An unplugged pad sends no releases: drop what the synthesizer holds.
                        nav.reset();
                        sample = MenuSample::default();
                        pad_name = open_pads.first_name();
                        last_pref = None;
                    }
                }
                Event::KeyDown {
                    keycode: Some(k),
                    repeat,
                    keymod,
                    ..
                } => {
                    let shift = keymod.intersects(sdl3::keyboard::Mod::LSHIFTMOD | sdl3::keyboard::Mod::RSHIFTMOD);
                    // OK acts on release; held, it opens the focused card's menu. In a field it
                    // presses the on-screen key: as a keyboard Enter it would close the field.
                    if is_ok(k) {
                        if !repeat {
                            console.ok(true, InputSource::Keys);
                        }
                        continue;
                    }
                    // While a field is being edited the shell wants keys, not menu moves —
                    // an arrow has to walk the caret rather than the row under it.
                    if console.editing() {
                        // The remote's number pad types into the field. Fed as TEXT rather
                        // than through SDL's text input, which on webOS raises the SYSTEM
                        // on-screen keyboard — over the one the shell draws itself.
                        if let Some(digit) = crate::platform::webos::input::digit_key_value(k) {
                            console.text(&digit.to_string());
                            continue;
                        }
                        if let Some(key) = editing_key(k) {
                            console.key(key, shift, repeat);
                            continue;
                        }
                    }
                    if let Some(ev) = menu_event(k) {
                        // A key raises no cue: the remote has nothing to play one on.
                        console.menu(ev, InputSource::Keys);
                    }
                }
                Event::KeyUp { keycode: Some(k), .. } if is_ok(k) => {
                    console.ok(false, InputSource::Keys);
                }
                Event::TextInput { text, .. } => {
                    console.text(&text);
                }
                Event::MouseMotion { x, y, .. } => {
                    let (x, y) = scale.at(x, y);
                    console.pointer(PointerInput::Move { x, y });
                }
                Event::MouseButtonDown { x, y, mouse_btn, .. } => {
                    if let Some(button) = pointer_button(mouse_btn) {
                        let (x, y) = scale.at(x, y);
                        console.pointer(PointerInput::Down {
                            x,
                            y,
                            button,
                            // The Magic Remote is a real pointer, never a finger — its press
                            // acts immediately rather than waiting for a lift.
                            touch: false,
                        });
                    }
                }
                Event::MouseButtonUp { x, y, mouse_btn, .. } => {
                    if let Some(button) = pointer_button(mouse_btn) {
                        let (x, y) = scale.at(x, y);
                        console.pointer(PointerInput::Up { x, y, button });
                    }
                }
                Event::MouseWheel {
                    y: dy,
                    mouse_x,
                    mouse_y,
                    ..
                } => {
                    let (x, y) = scale.at(mouse_x, mouse_y);
                    console.pointer(PointerInput::Wheel { x, y, dy });
                }
                _ => {}
            }
        }

        // Every open pad through the shared synthesizer, so repeats, dead zone and hysteresis
        // match every other client rather than being re-invented here. The remote is never
        // opened; its buttons still reach the shell, as keys, and its Back leaves the input test.
        if !open_pads.is_empty() {
            sample = merge_samples(open_pads.iter().map(pad_sample));
            if let Some(slot) = open_pads.iter().find(|slot| cues::moves(&pad_sample(slot))) {
                cues.acted = Some(slot.id);
            }
        }
        menu_out.clear();
        let test = service.pad_test().then(|| pad_reading(open_pads));
        if let Some(state) = step_pads(&mut nav, &mut test_last, &sample, test, Instant::now(), &mut menu_out) {
            handles.console.set_pad_test(state);
        }
        for ev in menu_out.drain(..) {
            if let Some(feel) = console.menu(ev, InputSource::Pad) {
                store.with(|s| cues.play(open_pads, feel, &s.settings, Instant::now()));
            }
        }

        service.tick();

        while let Some(feel) = console.take_feel() {
            store.with(|s| cues.play(open_pads, feel, &s.settings, Instant::now()));
        }
        cues.tick(open_pads, Instant::now());

        // What the shell asked for.
        while let Some(action) = console.take_action() {
            match action {
                OverlayAction::Launch {
                    addr,
                    port,
                    fp_hex,
                    launch,
                    title,
                    preset,
                    profile,
                    take_over,
                } => {
                    let overrides = launch.as_deref().and_then(|id| service.game_overrides(&fp_hex, id));
                    let want = Launch {
                        advert_pq: service.advertised_pq(&fp_hex),
                        addr,
                        port,
                        fp_hex,
                        launch,
                        title,
                        preset,
                        profile,
                        take_over,
                        overrides,
                    };
                    let where_ = format!("{} on {}:{}", want.title, want.addr, want.port);
                    match start_launch(&store, identity, game_controller, want) {
                        Ok(started) => {
                            tracing::info!("console: launching {where_}");
                            console.session_phase(SessionPhase::Connecting);
                            connect = Some(started);
                        }
                        // The shell raised its connecting card with the Launch; only a session
                        // phase takes it down.
                        Err(e) => {
                            tracing::warn!("console: launch refused: {e:#}");
                            console.session_phase(SessionPhase::Ended(
                                pf_client_core::connect::ConnectOutcome::ConnectFailed(crate::core::errors::friendly(
                                    &e,
                                    pf_l10n::client::dial_stream_start_failed(),
                                )),
                            ));
                        }
                    }
                }
                // Nothing to swap to: this client reveals its stream by LEAVING the console
                // loop, so the hold ends when the launch commits rather than on this ask. The
                // console offers the shortcut and launcher-file actions on Android only.
                OverlayAction::ShowStream
                | OverlayAction::PinShortcut { .. }
                | OverlayAction::SaveLauncherFile { .. }
                | OverlayAction::SaveLauncherFiles { .. } => {}
                OverlayAction::CancelConnect => {
                    // Dropping a pending connect, or abandoning a landed one, tears the session
                    // down off this thread. `|` so every slot is cleared.
                    let revealing = reveal.take().map(Reveal::abandon).is_some();
                    if connect.take().is_some() | revealing {
                        tracing::info!("console: connect cancelled");
                        console.session_phase(SessionPhase::Ended(pf_client_core::connect::ConnectOutcome::Cancelled));
                    }
                }
                OverlayAction::Quit => {
                    tracing::info!("console: quit");
                    break 'ui UiOutcome::Quit(exit_plan(&service, streamed));
                }
                // SDL owns the clipboard and it lives on this thread, which is why this is an
                // action rather than a bus command.
                OverlayAction::CopyText(text) => {
                    if let Err(e) = window.subsystem().clipboard().set_clipboard_text(&text) {
                        tracing::warn!("console: clipboard: {e}");
                    }
                }
            }
        }

        if let Some(code) = connect.as_ref().and_then(|(h, ..)| h.take_pending()) {
            console.session_phase(SessionPhase::AwaitingApproval(&code));
        }
        // The handshake landed: a failure goes straight to the streaming loop, which brings the
        // reason back here; a success waits out its first frame with the shell still drawing.
        // The dial's ML-DSA-87 pin is kept first, before any management call can need it.
        if connect.as_ref().is_some_and(|(h, ..)| h.is_finished()) {
            let (handle, mut target, settings, gamepad_auto) = connect.take().expect("just checked");
            let (joined, pq_pin) = handle.join();
            if let Some(pin) = pq_pin {
                store.edit(|s| s.keep_pq_pin(&target.fingerprint, Some(pin)));
                target.pq = Some(pin);
            }
            match joined.expect("connect thread panicked") {
                Ok(connected) => {
                    // The host list's Last connected order reads this stamp.
                    service.connected(target.fingerprint);
                    reveal = Some(Reveal {
                        connected,
                        since: Instant::now(),
                        target,
                        settings,
                        gamepad_auto,
                    });
                }
                Err(e) => {
                    break 'ui UiOutcome::Launch(Box::new(ConnectOutcome {
                        connected: Err(e),
                        target,
                        settings,
                        gamepad_auto,
                        exit_plan: exit_plan(&service, streamed),
                    }));
                }
            }
        }
        if reveal
            .as_ref()
            .is_some_and(|r| super::stream::live::first_frame_ready(r.since))
        {
            let r = reveal.take().expect("just checked");
            super::stream::live::log_reveal(r.since.elapsed());
            // This host is the one streamed last from here on, so a quit mid-stream acts on it.
            let plan = exit_plan(&service, Some(r.target.fingerprint));
            break 'ui UiOutcome::Launch(Box::new(ConnectOutcome {
                connected: Ok(r.connected),
                target: r.target,
                settings: r.settings,
                gamepad_auto: r.gamepad_auto,
                exit_plan: plan,
            }));
        }

        // Draw.
        let mut idled = Duration::ZERO;
        if console.idle() {
            std::thread::sleep(IDLE_FRAME_STEP);
            idled = IDLE_FRAME_STEP;
        }
        let (w, h) = window.size_in_pixels();
        // Read in place: a whole-document `snapshot` clone per frame allocates every known host.
        let stored_kind = store.with(|s| s.settings.gamepad_type());
        // 🛑 `None` unless a real pad is open, not the stored preference: this picks the GLYPH
        // LEGEND, and claiming a pad prints button marks for buttons that are not in the room.
        // It is also what the home screen reads to put Options and Settings on the d-pad
        // instead of on Y and X (`pads.is_empty()`).
        let pad_pref = pad_name.as_ref().map(|_| {
            let kind = if stored_kind == store::GamepadType::Auto {
                open_pads.detected_type().unwrap_or(stored_kind)
            } else {
                stored_kind
            };
            kind.to_core()
        });
        // Rebuilt only when the legend it prints changes: every field but `pref` is fixed for
        // the life of the handle, and building it allocated four strings a frame.
        if last_pref != Some(pad_pref) {
            last_pref = Some(pad_pref);
            pads.clear();
            if pad_pref.is_some() {
                pads.extend(open_pads.pad_infos(stored_kind));
            }
        }
        let label = pad_name.as_deref();
        {
            let surface = console_gl.surface(w, h)?;
            console.frame(
                surface.canvas(),
                // No insets: webOS hands a native app a clean 1080p surface with no overscan
                // margin to keep chrome out of.
                //
                // No panel-size correction either: the kit's default scale is `height / 800`,
                // and every shell screen is laid out to fill that 800-unit box.
                &Viewport::plain(w, h),
                label,
                pad_pref,
                &pads,
            );
        }
        console_gl.flush();
        // Before the swap: `gl_swap_window` blocks on vsync, and a frame time that includes it
        // measures the panel's refresh rate rather than what this build costs. The idle step
        // comes off for the same reason — it is this loop waiting on purpose, not work.
        let cpu = frame_start.elapsed().saturating_sub(idled);
        if let Some(report) = perf.frame(cpu, art_snapshot()) {
            tracing::info!("{}", report.line());
        }
        window.gl_swap_window();

        let elapsed = frame_start.elapsed();
        if elapsed < TICK_BUDGET {
            std::thread::sleep(TICK_BUDGET - elapsed);
        }
    };

    // Ends the menu's sounds. The join below waits for their fade.
    drop(console);
    cues.stop(open_pads);
    // A quit while the first frame was due: nothing will stream it.
    if let Some(launch) = reveal.take() {
        launch.abandon();
    }
    if let Some(report) = perf.finish(art_snapshot()) {
        tracing::info!("{}", report.line());
    }
    service.stop();
    // Covers and glyph atlases go back before the stream takes the GPU; the context and its
    // compiled shaders stay, so coming back here is a re-upload rather than a cold start.
    console_gl.release_resources();
    // An open device keeps its channel count, so the menu's stereo one closes before a stream's.
    if sounds_thread.is_some_and(|thread| thread.join().is_err()) {
        tracing::warn!("the menu's sound thread panicked");
    }
    Ok(outcome)
}

/// The shell's cover-art counters in `core::perf`'s shape. The conversion is the only thing
/// this gate carries; every decision about them is host-tested in that module.
fn art_snapshot() -> ArtSnapshot {
    let a = pf_console_ui::art_stats();
    ArtSnapshot {
        decoded: a.decoded,
        total_us: a.total_us,
        max_us: a.max_us,
        native_scaled: a.native_scaled,
    }
}

/// Bring up (or reuse) the shell's GL context and make it current — for the console and for
/// every overlay frame (`overlay::frame`), which share the one context.
/// `vsync` blocks the swap on the panel: true for a menu, whose loop has nothing else to do,
/// false over live video — see [`ConsoleGl::set_swap_interval`].
pub(super) fn bring_up<'a>(
    gl: &'a mut Option<ConsoleGl>,
    window: &sdl3::video::Window,
    vsync: bool,
) -> Result<&'a mut ConsoleGl> {
    if gl.is_none() {
        // The first entry of the process pays for the context and the shader warm-up; every
        // later one reuses both (see `ConsoleGl::ctx`).
        *gl = Some(ConsoleGl::new(window, window.subsystem())?);
    }
    let gl = gl.as_mut().expect("just built");
    gl.make_current(window)?;
    gl.set_swap_interval(window.subsystem(), vsync);
    Ok(gl)
}

/// What the shell committed to launch: the host, a title or the desktop, a one-off settings
/// preset, the host profile to play as, and what the host set for the title.
struct Launch {
    addr: String,
    port: u16,
    fp_hex: String,
    /// The ML-DSA-87 fingerprint in the host's advert, for a host with no record.
    advert_pq: Option<[u8; 32]>,
    launch: Option<String>,
    /// What was picked: the game that `launch` names, else the host.
    title: String,
    preset: Option<String>,
    profile: Option<String>,
    take_over: bool,
    overrides: Option<pf_client_core::library::GameOverrides>,
}

/// A joined connect waiting for its first frame before the shell hands over.
struct Reveal {
    connected: crate::session::Connected,
    since: Instant,
    target: ConnectTarget,
    settings: store::Settings,
    gamepad_auto: bool,
}

impl Reveal {
    /// Tears the session down off this thread, holding the load gate until it is gone. Deferred
    /// so process exit waits for it before an exit plan the host refuses mid-session.
    fn abandon(self) {
        let connected = self.connected;
        let guard = crate::platform::webos::ndl::suspend_loads();
        crate::platform::webos::ndl::defer_teardown(move || {
            super::teardown(connected);
            drop(guard);
        });
    }
}

/// A connect in flight: its thread, what it dialled, the session settings, and whether the
/// pad kind was `Automatic`.
type Started = (PendingConnect, ConnectTarget, store::Settings, bool);

/// Start the connect for a launch the shell committed.
fn start_launch(
    store: &Arc<ConsoleStore>,
    identity: &(String, String),
    game_controller: &sdl3::GamepadSubsystem,
    want: Launch,
) -> Result<Started> {
    let state = store.snapshot();
    let mut settings = shared::launch_settings(
        &state,
        &want.fp_hex,
        &want.addr,
        want.port,
        want.launch.as_deref(),
        want.preset.as_deref(),
    );
    // The host's HDR and pad for the title, before this TV's gates read them.
    if let Some(o) = &want.overrides {
        settings.apply_game_overrides(o);
    }
    settings.clamp_to_tv();
    let gamepad_auto = settings.gamepad_type() == store::GamepadType::Auto;
    settings = resolve_gamepad_type(settings, game_controller);
    let target = launch_target(&state, want)?;
    let handle = spawn_connect(identity.clone(), target.clone(), settings.clone(), true)?;
    Ok((handle, target, settings, gamepad_auto))
}

/// The dial for a launch: the resolved record's name, else the pin the shell handed back, and the
/// ML-DSA-87 pin of the record that name has. Only a host with no record is held to its advert's:
/// anything on the network can send one. A host this TV has no pin for has to be paired again.
fn launch_target(state: &store::Persisted, want: Launch) -> Result<ConnectTarget> {
    let Launch {
        addr,
        port,
        fp_hex,
        advert_pq,
        launch,
        title,
        profile,
        take_over,
        overrides,
        ..
    } = want;
    let known = shared::resolve(&state.known_hosts, &fp_hex, &addr, port).map(|i| &state.known_hosts[i]);
    let fingerprint = known
        .and_then(crate::core::model::KnownHost::fingerprint)
        .or_else(|| shared::parse_fp(&fp_hex))
        .ok_or_else(|| PunktfunkError::Rejected(RejectReason::PairAgain, Default::default()))?;
    Ok(ConnectTarget {
        host: addr,
        port,
        fingerprint,
        pq: match state.named(&fingerprint) {
            Some(host) => host.pq(),
            None => advert_pq.map(PqPin::Pending),
        },
        host_name: known.map_or_else(|| title.clone(), |h| h.name.clone()),
        launch,
        title,
        profile,
        take_over,
        overrides,
    })
}

/// What one menu entry opens with, and the host whose exit action a quit runs.
pub(super) struct Opening {
    /// Why the last stream bounced back here, if it did.
    pub notice: Option<String>,
    /// The menu's first entry this run: Start in may raise a stream only here.
    pub first: bool,
    /// The host launched on last, whose shelf the menu reopens on.
    pub played: Option<[u8; 32]>,
    /// The last host a connect reached.
    pub streamed: Option<[u8; 32]>,
    /// The app's list of ended pairings, for this menu's service to save.
    pub pairings: pf_console_app::service::Pairings,
}

/// Where Start in and the default host open the menu, the shared rule. A stream is raised only
/// on the run's `first` entry; later entries land on that host's shelf.
fn start_entry(service: &Service, store: &ConsoleStore, first: bool) -> ConsoleEntry {
    use pf_client_core::start::{start_screen_logged, Start};
    use pf_console_ui::SettingsStore as _;
    let start = start_screen_logged(&store.snapshot().settings, &store.known_hosts(), "console");
    match (start, start.host_index().and_then(|i| service.saved_row_at(i))) {
        (Start::Stream(_), Some(row)) if first => ConsoleEntry::Stream(Box::new(row)),
        (Start::Library(_) | Start::Stream(_), Some(row)) => ConsoleEntry::Library(Box::new(row)),
        _ => ConsoleEntry::Home,
    }
}

/// What to do on the way out to `host`, the one streamed last: that host only, and only if it
/// answered its last reachability check — a host already down costs the whole budget on a
/// connection that cannot complete. The plan names the host; its certificates are read when it
/// fires.
fn exit_plan(service: &Service, host: Option<[u8; 32]>) -> Option<crate::services::power::ExitPlan> {
    let state = service.store.snapshot();
    let known = state.named(&host?)?;
    known.exit_action.action_id()?;
    if !service.is_online(known) {
        tracing::debug!("exit action skipped: {} was not reachable", known.addr);
        return None;
    }
    Some(crate::services::power::ExitPlan {
        addr: known.addr.clone(),
        mgmt_port: known.mgmt_port.unwrap_or(crate::services::library::DEFAULT_MGMT_PORT),
        // Required, not merely pinned-if-known: a power action is the last request to send to
        // an unverified peer, and an unpaired host would refuse it anyway.
        name: known.fingerprint()?,
        action: known.exit_action,
    })
}

/// The pad as the shared synthesizer reads it: face buttons, shoulders, ☰, ⧉, the triggers, the
/// left stick in wire units, and the d-pad.
fn pad_sample(slot: &pads::Slot) -> MenuSample {
    use sdl3::gamepad::{Axis, Button};
    let pad = &slot.pad;
    let [a, b, x, y] = slot.face.map(|button| pad.button(button));
    MenuSample {
        buttons: [
            a,
            b,
            x,
            y,
            pad.button(Button::LeftShoulder),
            pad.button(Button::RightShoulder),
            pad.button(Button::Start),
            pad.button(Button::Back),
        ],
        // One that is only a button reads 0 or `i16::MAX`.
        triggers: [pad.axis(Axis::TriggerLeft), pad.axis(Axis::TriggerRight)],
        lx: pad.axis(Axis::LeftX),
        // SDL already reports +y as down, which is what the synthesizer expects.
        ly: pad.axis(Axis::LeftY),
        dpad: [
            pad.button(Button::DPadUp),
            pad.button(Button::DPadDown),
            pad.button(Button::DPadLeft),
            pad.button(Button::DPadRight),
        ],
    }
}

/// Every open pad folded into the one sample the synthesizer steps: buttons and d-pad OR'd,
/// each trigger from whichever pulls it furthest, the stick from whichever is furthest off
/// centre. Two pads pushing at once read as one hand instead of cancelling, and one `MenuNav`
/// keeps one repeat clock.
fn merge_samples(samples: impl Iterator<Item = MenuSample>) -> MenuSample {
    let mut out = MenuSample::default();
    let mut best = -1i64;
    for s in samples {
        for (o, b) in out.buttons.iter_mut().zip(s.buttons) {
            *o |= b;
        }
        for (o, b) in out.dpad.iter_mut().zip(s.dpad) {
            *o |= b;
        }
        for (o, t) in out.triggers.iter_mut().zip(s.triggers) {
            *o = (*o).max(t);
        }
        let mag = i64::from(s.lx).pow(2) + i64::from(s.ly).pow(2);
        if mag > best {
            best = mag;
            out.lx = s.lx;
            out.ly = s.ly;
        }
    }
    out
}

/// The menu pads as the input test reads them: wire bits held on any pad, and the SDL axes
/// (LX LY RX RY LT RT) of the pad pushed furthest.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct PadReading {
    buttons: u32,
    axes: [i16; 6],
}

fn pad_reading(pads: &pads::Pads) -> PadReading {
    use sdl3::gamepad::Button;
    use sdl3::sys::gamepad::{SDL_GamepadButton, SDL_GAMEPAD_BUTTON_COUNT};
    let mut reading = PadReading::default();
    let mut furthest = -1i64;
    for slot in pads.iter() {
        for bit in (0..SDL_GAMEPAD_BUTTON_COUNT.0)
            .filter_map(|i| Button::from_ll(SDL_GamepadButton(i)))
            .filter(|&b| slot.pad.button(b))
            .filter_map(gamepad::button_bit)
        {
            reading.buttons |= bit;
        }
        let axes = super::pad_session::PAD_AXES.map(|a| slot.pad.axis(a));
        let reach: i64 = axes.iter().map(|&v| i64::from(v).pow(2)).sum();
        if reach > furthest {
            furthest = reach;
            reading.axes = axes;
        }
    }
    reading
}

/// The input test's names for a reading: Xbox positions, the drawn pads' paddle names, and a
/// trigger past half travel as held. Sticks run −1…1 with +y down, as SDL reports them.
fn pad_test_state(r: PadReading) -> PadTestState {
    use punktfunk_core::input::gamepad as wire;
    const NAMES: [(u32, &str); 21] = [
        (wire::BTN_A, "A"),
        (wire::BTN_B, "B"),
        (wire::BTN_X, "X"),
        (wire::BTN_Y, "Y"),
        (wire::BTN_LB, "LB"),
        (wire::BTN_RB, "RB"),
        (wire::BTN_BACK, "Back"),
        (wire::BTN_START, "Start"),
        (wire::BTN_GUIDE, "Guide"),
        (wire::BTN_LS_CLICK, "LS"),
        (wire::BTN_RS_CLICK, "RS"),
        (wire::BTN_DPAD_UP, "Up"),
        (wire::BTN_DPAD_DOWN, "Down"),
        (wire::BTN_DPAD_LEFT, "Left"),
        (wire::BTN_DPAD_RIGHT, "Right"),
        (wire::BTN_TOUCHPAD, "Touchpad"),
        (wire::BTN_MISC1, "Misc"),
        (wire::BTN_PADDLE1, "R4"),
        (wire::BTN_PADDLE2, "L4"),
        (wire::BTN_PADDLE3, "R5"),
        (wire::BTN_PADDLE4, "L5"),
    ];
    const AXES: [&str; 6] = ["LX", "LY", "RX", "RY", "LT", "RT"];
    let axes = r.axes.map(|v| (f32::from(v) / 32767.0).clamp(-1.0, 1.0));
    let mut held: Vec<String> = NAMES
        .iter()
        .filter(|(bit, _)| r.buttons & bit != 0)
        .map(|(_, name)| (*name).to_string())
        .collect();
    for (name, v) in [("LT", axes[4]), ("RT", axes[5])] {
        if v > 0.5 {
            held.push(name.to_string());
        }
    }
    let axes = AXES.iter().zip(axes).map(|(n, v)| ((*n).to_string(), v)).collect();
    // Every menu pad is read, and the pads list shows them: it names no other kind, and no pad
    // outside the test can leave it.
    PadTestState {
        held,
        axes,
        ..PadTestState::default()
    }
}

/// One poll of the menu pads. While the input test is on (`test` is the pads' reading) they feed
/// it instead of the menu: the reading comes back when it differs from `last`, and `nav` resets,
/// so what is still held when the test ends is adopted rather than fired.
fn step_pads(
    nav: &mut MenuNav,
    last: &mut Option<PadReading>,
    sample: &MenuSample,
    test: Option<PadReading>,
    now: Instant,
    out: &mut Vec<MenuEvent>,
) -> Option<PadTestState> {
    let Some(reading) = test else {
        *last = None;
        nav.poll(sample, now, out);
        return None;
    };
    nav.reset();
    (last.replace(reading) != Some(reading)).then(|| pad_test_state(reading))
}

/// Window pixels to surface pixels. One is what SDL reports pointer events in, the other is
/// what the shell hit-tests and what Skia drew — and webOS is documented to hand back a
/// drawable that is not the window that was asked for. Both are 1080p on the sets seen so far,
/// which is exactly why a mismatch would be silent.
struct PointerScale {
    x: f32,
    y: f32,
}

impl PointerScale {
    /// SDL3 reports the pointer in f32 window pixels; the shell hit-tests in surface pixels.
    fn at(&self, x: f32, y: f32) -> (f32, f32) {
        (x * self.x, y * self.y)
    }
}

fn pointer_scale(window: &sdl3::video::Window) -> PointerScale {
    let (win_w, win_h) = window.size();
    let (draw_w, draw_h) = window.size_in_pixels();
    PointerScale {
        x: draw_w as f32 / win_w.max(1) as f32,
        y: draw_h as f32 / win_h.max(1) as f32,
    }
}

fn pointer_button(button: sdl3::mouse::MouseButton) -> Option<PointerButton> {
    match button {
        sdl3::mouse::MouseButton::Left => Some(PointerButton::Primary),
        // The console reads a secondary press as Back.
        sdl3::mouse::MouseButton::Right => Some(PointerButton::Secondary),
        _ => None,
    }
}

/// A remote or keyboard key as a menu move: the stream overlays' keys (`input::menu_event_for_key`)
/// plus the shell's page jumps. OK never gets here — [`is_ok`] takes it first. The Magic Remote's
/// own Back is NOT here either: it has no `Keycode` rust-sdl3 can name, so the arm above matches
/// it — with the colour keys — on the key event's `raw` evdev code instead.
fn menu_event(k: sdl3::keyboard::Keycode) -> Option<MenuEvent> {
    use sdl3::keyboard::Keycode as K;
    match k {
        K::PageUp => Some(MenuEvent::JumpBack),
        K::PageDown => Some(MenuEvent::JumpForward),
        _ => crate::platform::webos::input::menu_event_for_key(k),
    }
}

/// The remote's OK and a keyboard's Enter: [`Console::ok`] takes both edges, never `menu_event`.
fn is_ok(k: sdl3::keyboard::Keycode) -> bool {
    use sdl3::keyboard::Keycode as K;
    matches!(k, K::Return | K::Return2 | K::KpEnter)
}

/// The keys a text field wants while it is being edited. OK is not one: see [`is_ok`].
fn editing_key(k: sdl3::keyboard::Keycode) -> Option<Key> {
    use sdl3::keyboard::Keycode as K;
    Some(match k {
        K::Left => Key::Left,
        K::Right => Key::Right,
        K::Up => Key::Up,
        K::Down => Key::Down,
        K::Space => Key::Space,
        K::Escape => Key::Escape,
        K::Backspace => Key::Backspace,
        K::Tab => Key::Tab,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use punktfunk_core::input::gamepad as wire;

    /// A launch dials on the ML-DSA-87 pin its record holds. Only a host with no record is held to
    /// its advert's.
    #[test]
    fn a_launch_target_carries_the_records_pin() {
        let mut host = crate::core::model::KnownHost {
            shared: pf_client_core::trust::KnownHost {
                addr: "10.0.0.2".into(),
                port: 47_989,
                ..Default::default()
            },
            ..Default::default()
        };
        host.set_fingerprint([0x11; 32]);
        host.set_pq(Some(PqPin::Confirmed([0x22; 32])));
        let state = store::Persisted {
            known_hosts: vec![host],
            ..Default::default()
        };
        let want = |fp_hex: String| Launch {
            addr: "10.0.0.2".into(),
            port: 47_989,
            fp_hex,
            advert_pq: Some([0x44; 32]),
            launch: None,
            title: "Desk".into(),
            preset: None,
            profile: None,
            take_over: false,
            overrides: None,
        };
        let target = launch_target(&state, want("11".repeat(32))).expect("a paired host");
        assert_eq!(
            (target.fingerprint, target.pq),
            ([0x11; 32], Some(PqPin::Confirmed([0x22; 32])))
        );
        let target = launch_target(&state, want("33".repeat(32))).expect("the shell's pin");
        let advert = Some(PqPin::Pending([0x44; 32]));
        assert_eq!((target.fingerprint, target.pq), ([0x33; 32], advert));
        let unpaired = launch_target(&store::Persisted::default(), want(String::new()));
        assert_eq!(
            crate::core::errors::friendly(&unpaired.err().expect("no pin"), "unused"),
            pf_l10n::host::reject_pair_again()
        );
    }

    #[test]
    fn a_reading_takes_the_input_tests_names() {
        let state = pad_test_state(PadReading {
            buttons: wire::BTN_A | wire::BTN_BACK | wire::BTN_PADDLE2,
            // LX full left, LY full down as SDL reports it, LT short of half travel, RT past it.
            axes: [i16::MIN, i16::MAX, 0, 0, 16_000, 17_000],
        });
        assert_eq!(state.held, ["A", "Back", "L4", "RT"]);
        let names: Vec<&str> = state.axes.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["LX", "LY", "RX", "RY", "LT", "RT"]);
        assert_eq!(state.axes[0].1, -1.0);
        assert_eq!(state.axes[1].1, 1.0, "+y is down");
        assert!(state.axes[4].1 < 0.5 && state.axes[5].1 > 0.5);
    }

    /// ⧉ on one pad and a pulled trigger on another both reach the console, and the held trigger
    /// repeats though the first pad's own is at rest.
    #[test]
    fn view_and_the_triggers_of_any_pad_reach_the_console() {
        use pf_client_core::menu_nav::MENU_REPEAT_DELAY;
        let mut view = MenuSample::default();
        view.buttons[7] = true;
        let pull = |triggers| MenuSample {
            triggers,
            ..MenuSample::default()
        };
        let (mut nav, mut out, now) = (MenuNav::new(), Vec::new(), Instant::now());
        let mut poll = |samples: [MenuSample; 2], at| {
            out.clear();
            nav.poll(&merge_samples(samples.into_iter()), at, &mut out);
            out.clone()
        };
        let idle = MenuSample::default();
        assert_eq!(poll([idle, idle], now), []);
        assert_eq!(
            poll([view, pull([i16::MAX, 0])], now),
            [MenuEvent::View, MenuEvent::PageBack]
        );
        assert_eq!(poll([idle, pull([0, i16::MAX])], now), [MenuEvent::PageForward]);
        let held = now + MENU_REPEAT_DELAY;
        assert_eq!(poll([idle, pull([0, i16::MAX])], held), [MenuEvent::PageForward]);
    }

    #[test]
    fn the_pads_move_no_menu_while_the_test_is_on() {
        let (mut nav, mut last, mut out, now) = (MenuNav::new(), None, Vec::new(), Instant::now());
        let idle = MenuSample::default();
        let b = MenuSample {
            buttons: [false, true, false, false, false, false, false, false],
            ..MenuSample::default()
        };
        let held_b = PadReading {
            buttons: wire::BTN_B,
            ..PadReading::default()
        };
        step_pads(&mut nav, &mut last, &idle, None, now, &mut out);
        assert!(step_pads(&mut nav, &mut last, &b, Some(held_b), now, &mut out).is_some());
        assert!(
            step_pads(&mut nav, &mut last, &b, Some(held_b), now, &mut out).is_none(),
            "an unchanged reading is not sent again"
        );
        // The test ends under a held B: adopted, not a Back.
        step_pads(&mut nav, &mut last, &b, None, now, &mut out);
        assert!(out.is_empty());
        step_pads(&mut nav, &mut last, &idle, None, now, &mut out);
        step_pads(&mut nav, &mut last, &b, None, now, &mut out);
        assert_eq!(out, [MenuEvent::Back]);
    }
}
