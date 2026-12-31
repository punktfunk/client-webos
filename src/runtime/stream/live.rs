//! One stream, from the reveal to the teardown it hands off: [`App::stream`] builds the
//! [`Stream`], runs its [`Stream::tick`] every ~2 ms, and winds the session down behind the menu.
//!
//! A tick is a fixed sequence of steps, each its own method, run in this order:
//! 1. the quit signal, and a HID mouse coming up ([`Stream::adopt_hid_pointer`]);
//! 2. the remote's own nodes, then SDL's events ([`Stream::handle_event`]), then each pad's
//!    shortcut clock ([`Stream::tick_pad_shortcuts`]);
//! 3. the dial: its open/close edge, its facts and its commands, then the owed button edges
//!    ([`Stream::tick_ring`]);
//! 4. the stop dialog's openers and its hand-over of input ([`Stream::tick_dialog_shortcuts`]);
//! 5. the colour keys' actions and the hold toast ([`Stream::tick_remote_actions`]);
//! 6. pointer capture, the HID grab and who draws the pointer ([`Stream::sync_capture`]);
//! 7. the dialog's own frame ([`Stream::tick_dialog`]), pad feedback, what is over the video
//!    ([`hud::Hud::draw`]);
//! 8. whether the session is over ([`Stream::ended`]).

use std::ops::ControlFlow;

use super::*;
use crate::core::dial::Press;
use crate::platform::webos::input::{WEBOS_EXIT_SCANCODE, WEBOS_HOME_SCANCODE};
use pf_client_core::overlay_actions::{OverlayConfig, RingPlatform, SlotId};
use pf_client_core::ring::{RingCommand, RingInput};
use pf_client_core::shortcuts::{key_events, Action, Out, OwedEdges, Phase};
use punktfunk_core::client::NativeClient;
use punktfunk_core::hud::StatsVerbosity;
use punktfunk_core::input::gamepad as wire;

/// Longest a launch holds the menu frame waiting for the first frame to reach the decoder
/// before uncovering the video plane regardless. A host's first delivery can be seconds late
/// (its startup capacity probe, or a new UDP flow the AP holds — see `session`'s
/// `PROBE_WARMUP_CAP`), and until it lands the plane is black.
const FIRST_FRAME_WAIT: Duration = Duration::from_secs(6);

/// The first frame is on the plane, or it is late enough that a black plane beats a stale
/// menu: a host that never sends must not hold the reveal forever.
///
/// `presented` is the signal because NDL's own `PLAYING` lands during `load()`, before anything
/// is fed, and some sets report `LOADCOMPLETED` only once a frame has been.
pub(in crate::runtime) fn first_frame_ready(since: Instant) -> bool {
    crate::platform::webos::ndl::presented() || since.elapsed() >= FIRST_FRAME_WAIT
}

/// Blocks on [`first_frame_ready`] for a reconnect. The launch never comes here: the shell
/// keeps animating through that wait instead.
pub(super) fn wait_first_frame() {
    let started = Instant::now();
    while !first_frame_ready(started) {
        std::thread::sleep(Duration::from_millis(4));
    }
    log_reveal(started.elapsed());
}

/// `presented` and `playing` at the moment the video plane is uncovered.
pub(in crate::runtime) fn log_reveal(waited: Duration) {
    tracing::info!(
        "NDL reveal after {waited:?} (presented={} playing={})",
        crate::platform::webos::ndl::presented(),
        crate::platform::webos::ndl::playing(),
    );
}

impl App {
    /// Runs one stream on `connected`, the finished handshake `settings` was dialled with, and
    /// hands its teardown off. Leaves the reason on [`Self::menu_notice`] when it ends badly.
    pub(super) fn stream(
        &mut self,
        connected: session::Connected,
        settings: &store::Settings,
        gamepad_auto: bool,
    ) -> Ended {
        tracing::info!("session connected, entering event loop");
        // `hide()` unmaps the surface entirely, silently breaking the Magic Remote's pointer
        // forwarding since Wayland has nowhere left to route motion. aurora-tv never hides its
        // window either — stays mapped, cleared fully transparent so the video shows through.
        // Cosmetic like every overlay frame: a TV panel up at this moment must not end the app.
        // A wipe that could not draw stays owed (`hud::Hud`'s `owed`).
        let initial_wipe = overlay::wipe(&mut self.console_gl, &self.window, &self.fonts);
        // Local pointer hidden while "Cursor capture" is on, where the TV allows it — otherwise it
        // and the host's own forwarded-position cursor read as "the pointer doesn't match the mouse".
        let mut cursor = cursor::Cursor::new(self.sdl.mouse());
        cursor.set_captured(settings.cursor_capture(), &self.window);
        cursor.flush(&self.window, &self.events);

        // `None` when the session decodes audio somewhere other than here (punktfunk's NDL Opus
        // offload) — a second unfed audio device would still claim a PulseAudio sink.
        // The device is held here for the length of the stream — dropping it stops playback — while
        // the feed half moves to its own decode thread.
        let audio = match connected.audio_channels() {
            None => None,
            Some(channels) => {
                match crate::platform::webos::audio::AudioPlayer::new(
                    &self.sdl_audio,
                    channels,
                    connected.audio_buffer_cell(),
                )
                .and_then(|(player, sink)| {
                    let stage = crate::session::audio::AudioStage::new(
                        std::sync::Arc::new(sink),
                        channels,
                        connected.audio_layout_id(),
                    )?;
                    Ok((player, connected.spawn_audio_feed(stage)?))
                }) {
                    Ok(pair) => Some(pair),
                    Err(e) => {
                        // Same no-crash policy as the connect, plus the video teardown a loaded
                        // decoder now needs.
                        tracing::error!("audio player init failed: {e:#}");
                        connected.disconnect_quit();
                        connected.shutdown_and_quit();
                        cursor.set_captured(false, &self.window);
                        cursor.flush(&self.window, &self.events);
                        self.menu_notice = Some(pf_l10n::console::console_webos_audio_failed(format!("{e:#}")));
                        return Ended {
                            outcome: StreamOutcome::ReturnToMenu,
                            lost: false,
                        };
                    }
                }
            }
        };

        // Pad audio (`0xD1`): each pad's render caps ride its arrival. Only toward a host that has
        // the plane — an older host reads arrival flags as the bare pad index.
        let pad_audio = (connected.client.host_caps() & punktfunk_core::quic::HOST_CAP_PAD_AUDIO != 0
            && crate::session::pad_audio::wanted(settings))
        .then(|| Arc::new(crate::session::pad_audio::Envelopes::default()));
        let mut pad_audio_thread = None;
        if let Some(envelopes) = &pad_audio {
            match crate::session::pad_audio::spawn(connected.client.clone(), connected.stop.clone(), envelopes.clone())
            {
                Ok(handle) => pad_audio_thread = Some(handle),
                Err(e) => tracing::warn!("pad audio off: {e:#}"),
            }
        }
        // Every pad starts on the handshake's kind; each one that is really another declares
        // itself, and so does any pad past the first under an explicit pick.
        let kind_setting = if gamepad_auto {
            store::GamepadType::Auto
        } else {
            settings.gamepad_type()
        };
        // Every Bluetooth pad's input arrives in 77.5 ms batches unless its link is held out of
        // sniff — see `pad_link`. Dropped with the session, which hands the links back.
        let pad_link = crate::platform::webos::pad_link::PadLink::start();
        // The connect wait polled SDL's queue without looking at pads.
        self.pads.sync(&self.game_controller);
        let pad_routes = pads::PadRoutes::default();
        self.pads.publish_routes(&pad_routes);
        self.pads.begin_session(
            crate::core::dial::pad_shortcuts(&settings.shortcuts, &settings.overlay_actions),
            settings.gamepad_type(),
        );
        let ids: Vec<sdl3::joystick::JoystickId> = self.pads.iter().map(|slot| slot.id).collect();
        for id in ids {
            pad_session::bring_up(
                &connected,
                &mut self.pads,
                id,
                kind_setting,
                settings,
                pad_audio.as_ref(),
            );
        }

        // Keyboards are grabbed whatever Capture says, or the compositor sees Ctrl/Alt/Shift and
        // warps its pointer mid-click; mouse nodes follow Capture: on = exclusive relative grab,
        // off = compositor keeps the pointer to aim with.
        let input = connected.input();
        let routes = pad_routes.clone();
        let hid = crate::platform::webos::evdev::HidInput::start(true, settings.cursor_capture(), move |report| {
            use crate::platform::webos::evdev::HidReport;
            match report {
                HidReport::Input(source, ev) => input.send(source, ev),
                HidReport::Release(source) => input.release(source),
                HidReport::Rich(rich, uniq) => {
                    if let Some(rich) = pads::route_rich(&routes, rich, uniq) {
                        input.send_rich(rich);
                    }
                }
            }
        });
        let mut stream = Stream {
            kind_setting,
            pad_audio,
            pad_routes,
            native_mode: connected.client.mode(),
            cursor,
            hid,
            hid_device_seen: false,
            host_draws_cursor: false,
            remote_gate: RemoteGate::default(),
            remote_keys: RemoteKeys::default(),
            buttons: mouse::RemoteButtons::default(),
            relative_motion: mouse::RelativeMotion::default(),
            absolute_motion: mouse::AbsoluteMotion::default(),
            text_input: TextInputController::new(self.window.subsystem().text_input()),
            // Seeded from live key state, not `false`: these are rising-edge polls, and the launch
            // itself is a keypress. A key still down when the stream loop starts (webOS's EXIT
            // gesture in particular — a synthetic press whose key-up may never arrive) would read as
            // a fresh press on the first tick and, for EXIT, open the disconnect dialog over the
            // video the instant the stream began.
            home_held: key_down(WEBOS_HOME_SCANCODE),
            exit_held: key_down(WEBOS_EXIT_SCANCODE),
            pad_released: None,
            green_pressed: false,
            blue_pressed: false,
            yellow: Default::default(),
            // The menu drains the focus edges before this loop exists: Home pressed while
            // connecting must not start the stream captured under the launcher.
            focused: window_focused(),
            input_suspended: false,
            owed: OwedEdges::default(),
            disconnect: ConfirmDialog::new(
                pf_l10n::console::console_webos_stop_title(),
                pf_l10n::console::console_webos_stop_body(),
                pf_l10n::console::console_webos_stop_confirm(),
            ),
            over: StreamUi::default(),
            ring_was_open: false,
            ring_facts: RingFacts::default(),
            ring_facts_at: None,
            dialog_was_open: false,
            ring_stats: false,
            hud: hud::Hud::new(settings, &connected, initial_wipe),
            pending_outcome: None,
            client_initiated_disconnect: false,
            lost: false,
            notice: None,
        };

        stream.over.begin(Instant::now());
        let outcome = {
            let mut cx = Cx {
                window: &self.window,
                gl: &mut self.console_gl,
                fonts: &self.fonts,
                ui: overlay::look(settings),
                display: self.display,
                pads: &mut self.pads,
                game_controller: &self.game_controller,
                settings,
                connected: &connected,
            };
            loop {
                if let ControlFlow::Break(outcome) = stream.tick(&mut cx, &mut self.events) {
                    break outcome;
                }
                // Bounds staleness of forwarded input/audio (video has its own thread). 2ms keeps
                // added latency near zero; the wakeup rate is noise even on this SoC.
                crate::platform::webos::input::wait_for_event(Duration::from_millis(2));
            }
        };
        if let Some(notice) = stream.notice.take() {
            self.menu_notice = Some(notice);
        }
        send_all(&connected, stream.owed.flush(None));
        connected.release_input();
        stream.text_input.stop(&self.window);

        // Hand the Bluetooth links back to the TV's sniff policy, off this thread: each pad's
        // reply can take a Luna timeout when the Bluetooth service stalls.
        let _ = std::thread::Builder::new()
            .name("pad-link-release".into())
            .spawn(move || drop(pad_link));
        // Trigger resistance is firmware state that outlives the session — hand every pad back
        // or a game that ended with R2 stiff leaves it stiff on the TV home screen. Retiring the
        // extras also stops each wired card writer, on threads of their own. Rumble is likewise
        // pad state.
        for slot in self.pads.iter_mut() {
            slot.extras.retire();
            if slot.rumble() {
                let _ = slot.pad.set_rumble(0, 0, 0);
                slot.level = Some((false, Instant::now()));
            }
            if slot.triggers() {
                let _ = slot.pad.set_rumble_triggers(0, 0, 0);
            }
        }
        // Stopping the threads, the QUIC close and the NDL unload take a second or two; the
        // menu comes back now and they finish behind it. The next load waits for them.
        connected.stop.store(true, Ordering::Relaxed);
        // The SDL device stays on this thread; its feed thread joins with the rest. A late
        // `try_send` into the dropped ring is a no-op.
        let audio_feed = audio.map(|(_player, feed_thread)| feed_thread);
        crate::platform::webos::ndl::defer_teardown(move || {
            if let Some(handle) = pad_audio_thread {
                crate::services::join::join_with_timeout(
                    handle,
                    crate::services::join::SHUTDOWN_JOIN_TIMEOUT,
                    "pad-audio",
                    || (),
                );
            }
            if let Some(feed_thread) = audio_feed {
                connected.stop_audio_feed(feed_thread);
            }
            // Joins the video thread and drops `client` so the QUIC close frame actually sends.
            connected.shutdown_and_quit();
            tracing::info!("session torn down");
        });
        stream.cursor.set_captured(false, &self.window);
        stream.cursor.flush(&self.window, &self.events);
        Ended {
            outcome,
            lost: stream.lost,
        }
    }
}

impl Stream {
    /// One pass of the stream loop — see the module docs for the steps. `Break` ends the stream.
    fn tick(&mut self, cx: &mut Cx<'_>, events: &mut sdl3::EventPump) -> ControlFlow<StreamOutcome> {
        if QUIT_REQUESTED.load(Ordering::Relaxed) {
            tracing::warn!("SIGTERM/SIGINT received — disconnecting before exit");
            cx.connected.disconnect_quit();
            return ControlFlow::Break(StreamOutcome::Quit);
        }
        self.adopt_hid_pointer(cx, events);
        // The remote's presses, read before SDL's events so each is there to claim the key it
        // caused. A key the remote did not press is a pad's echo (webOS 23+), unless the
        // on-screen keyboard, which has no node of its own, typed it.
        let now = Instant::now();
        if let Some(hid) = self.hid.as_ref() {
            self.remote_gate.adopt(hid.take_remote_nodes());
        }
        self.remote_gate.poll(now);
        let osk = self.text_input.is_shown(cx.window);
        self.text_input.release_if_dismissed(osk, cx.window);
        for event in events.poll_iter() {
            note_focus(&event);
            self.handle_event(cx, event, now, osk)?;
        }
        self.tick_pad_shortcuts(cx)?;
        self.tick_ring(cx)?;
        self.tick_dialog_shortcuts(cx);
        self.tick_remote_actions(cx, osk);
        self.sync_capture(cx, events);
        let dialog_shown = self.tick_dialog(cx)?;
        // Audio drains on its own threads either way now — the software path on
        // `session::pump`'s feed thread into SDL's audio callback, the offloaded path on
        // its NDL audio pump. Nothing for this loop to do.
        //
        // Unconditional so both feedback planes keep draining with no pad attached.
        cx.connected.pump_feedback_once(cx.pads, cx.settings.pad_rumble);
        // Skipped while the dialog owns the canvas.
        self.hud.draw(cx, &mut self.over, &self.ring_facts, dialog_shown);
        self.ended(cx)
    }

    /// A HID mouse the reader's scan only now found: take the pointer off SDL's relative mode.
    fn adopt_hid_pointer(&mut self, cx: &Cx<'_>, events: &sdl3::EventPump) {
        if cx.settings.cursor_capture()
            && !self.hid_device_seen
            && self
                .hid
                .as_ref()
                .is_some_and(crate::platform::webos::evdev::HidInput::has_mouse)
        {
            self.hid_device_seen = true;
            // Re-applies the capture — and with it the compositor hide, which only sticks
            // now that the node is grabbed: the one at connect raced the reader's scan.
            self.cursor.disable_sdl_relative(cx.window);
            self.cursor.flush(cx.window, events);
        }
    }

    /// Opens the dial at screen centre, or closes it if open.
    pub(super) fn toggle_ring(&mut self, cx: &mut Cx<'_>) {
        self.gather_ring_facts(cx);
        self.over.ring.input(RingInput::Toggle {
            x: cx.display.0 as f32 / 2.0,
            y: cx.display.1 as f32 / 2.0,
        });
    }

    /// What the dial shows of the session now, for the next pass over the video.
    fn gather_ring_facts(&mut self, cx: &Cx<'_>) {
        self.ring_facts_at = Some(Instant::now());
        self.ring_facts = ring_facts(
            cx.settings,
            cx.connected,
            self.hud.tier(),
            self.native_mode,
            pad_mask(cx.pads),
            self.kind_setting,
        );
    }

    /// The dial: hand the pads over on its open/close edge, keep its facts current, and act on
    /// what it asks for. Then the Guide and Quick Access edges that fell due go out.
    fn tick_ring(&mut self, cx: &mut Cx<'_>) -> ControlFlow<StreamOutcome> {
        // The dial took the pad: the host must see nothing held. On close the sticks are
        // re-sent, since SDL only reports changes and a held stick would stay dead there.
        let ring_open = self.over.ring.open();
        if ring_open != self.ring_was_open {
            self.ring_was_open = ring_open;
            self.ring_facts_at = None;
            if ring_open {
                self.release_all(cx);
            } else {
                for slot in cx.pads.iter_mut() {
                    slot.dial.closed(slot.held_bits());
                    // A dial the dialog cancelled hands the pad to the dialog, not the
                    // host: the dialog's own close re-sends them.
                    if !self.disconnect.is_open() {
                        slot.resend_sticks(cx.connected);
                    }
                }
            }
        }
        // Throttled: building them allocates, and this runs every 2 ms tick. A command or a fresh
        // open clears the stamp, so the dial never shows its own change late.
        if ring_open && self.ring_facts_at.is_none_or(|at| at.elapsed() >= RING_FACTS_EVERY) {
            self.gather_ring_facts(cx);
        }
        while let Some(cmd) = self.over.ring.take_command() {
            tracing::info!(?cmd, "dial");
            self.ring_facts_at = None;
            self.ring_command(cx, cmd)?;
        }
        send_all(cx.connected, self.owed.due(Instant::now()));
        ControlFlow::Continue(())
    }

    /// One command off the dial.
    fn ring_command(&mut self, cx: &mut Cx<'_>, cmd: RingCommand) -> ControlFlow<StreamOutcome> {
        match cmd {
            RingCommand::EndStream => {
                cx.connected.disconnect_quit();
                return ControlFlow::Break(StreamOutcome::ReturnToMenu);
            }
            // No quit code: the host keeps the session for a reconnect.
            RingCommand::DisconnectLinger => {
                return ControlFlow::Break(StreamOutcome::ReturnToMenu);
            }
            RingCommand::CycleStats => self.ring_stats = true,
            RingCommand::Keyboard => {
                raise_keyboard(&mut self.text_input, cx.display, cx.window);
            }
            RingCommand::RequestMode {
                width,
                height,
                refresh_hz,
            } => {
                // The dial's own rate is the one this session was dialled at, fraction and all.
                let mode = punktfunk_core::config::Mode {
                    width,
                    height,
                    refresh_hz,
                    refresh_mhz: 0,
                }
                .stating(self.native_mode.refresh_mhz);
                if let Err(e) = cx.connected.client.request_mode(mode) {
                    tracing::warn!("dial: mode request: {e}");
                }
            }
            RingCommand::Shortcut(keys) => {
                send_all(cx.connected, key_events(&keys, Phase::Tap));
            }
            RingCommand::TapButton(bit) => {
                // Pad 0 may be unplugged while another pad holds the dial.
                let slot = cx.pads.first();
                let presses = system_presses(&bit, slot, &cx.connected.client);
                let pad = slot.map_or(0, |slot| slot.index);
                self.owed.push(pad, presses, Phase::Tap, Instant::now());
            }
            RingCommand::CyclePadMouse => {
                if let Err(e) = cx.connected.client.cycle_pad_mouse(pad_mask(cx.pads)) {
                    tracing::warn!("dial: controller mouse: {e}");
                }
            }
            // This stream only: the next one starts from Settings.
            RingCommand::CyclePadType => {
                self.kind_setting = self.kind_setting.next_on_dial();
                // An owed edge must not land on the pad the host builds next.
                send_all(cx.connected, self.owed.flush(None));
                pad_session::replug(
                    cx.connected,
                    cx.pads,
                    self.kind_setting,
                    cx.settings,
                    self.pad_audio.as_ref(),
                );
                cx.pads.publish_routes(&self.pad_routes);
            }
            // No microphone and no touch surface on a TV. Stream mute needs a zeroed
            // decoded frame, and NDL's audio plane decodes Opus itself. `ring_facts` names no
            // streamed game and no running file send, so the dial offers neither stop.
            RingCommand::ToggleMic
            | RingCommand::CycleTouchMode
            | RingCommand::ToggleStreamMute
            | RingCommand::EndGame { .. }
            | RingCommand::StopSend => {}
            RingCommand::ToggleScrollInvert => {
                cx.connected
                    .client
                    .set_invert_scroll(!cx.connected.client.invert_scroll());
            }
            // No window to resize or minimize, and no pointer the dial captures.
            RingCommand::ToggleCapture
            | RingCommand::ToggleMouseMode
            | RingCommand::ToggleFullscreen
            | RingCommand::Minimize => tracing::debug!(?cmd, "dial: nothing to do on a TV"),
        }
        ControlFlow::Continue(())
    }

    /// One fired shortcut of pad `id`. Quick actions and End stream open the dial and the stop
    /// dialog; a key-like action holds its button or keys on the host while its chord is held;
    /// the rest act as their dial slots.
    pub(super) fn pad_shortcut(
        &mut self,
        cx: &mut Cx<'_>,
        id: sdl3::joystick::JoystickId,
        action: &Action,
        phase: Phase,
    ) -> ControlFlow<StreamOutcome> {
        tracing::info!(?action, ?phase, "pad shortcut");
        match (action, phase) {
            (Action::Ring, _) => self.toggle_ring(cx),
            (Action::Slot(SlotId::EndStream), _) => {
                if !self.disconnect.is_open() {
                    self.disconnect.open(1, cx.fonts, cx.display);
                }
            }
            (_, Phase::Down | Phase::Up | Phase::Tap) => {
                if let Some(slot) = cx.pads.get_mut(id) {
                    hold_keys(cx.connected, cx.settings, &mut self.owed, slot, action, phase);
                }
            }
            (Action::Slot(slot), Phase::Once) => {
                if let Some(cmd) = RingCommand::for_slot(slot) {
                    return self.ring_command(cx, cmd);
                }
            }
            (Action::Unknown(_), Phase::Once) => {}
        }
        ControlFlow::Continue(())
    }

    /// What opens the stop dialog from the remote — the EXIT gesture — and its hold on input,
    /// plus the remote's Home key. A pad opens it through [`Self::pad_shortcut`].
    fn tick_dialog_shortcuts(&mut self, cx: &mut Cx<'_>) {
        // An open dialog swallows pointer input from here on, so no release ever arrives for
        // whatever is down. Done here rather than at each `open` site so every path into the
        // dialog is covered; the pads are handed over on the dialog's edge below.
        if self.disconnect.is_open() {
            if !self.input_suspended {
                cx.connected.release_input();
            }
            self.buttons.release_held(|ev| cx.connected.send_input(ev));
        }
        // Both edges are read every tick, whether or not they may act.
        let exit = exit_gesture_fired(&mut self.exit_held);
        let home = home_key_fired(&mut self.home_held);
        let pad_made = (exit || home) && self.pad_made(cx, Instant::now());
        if pad_made {
            tracing::debug!("ignored a system key a pad button made: exit={exit} home={home}");
        }
        // EXIT gesture (held Back) opens the dialog; a short tap is Esc (`events`).
        if exit && !pad_made && !self.disconnect.is_open() {
            tracing::info!("EXIT gesture — opening disconnect dialog");
            self.disconnect.open(1, cx.fonts, cx.display);
        }
        // The dialog swallows every pad event while it is up, so it takes the pads the way
        // the dial does: whatever the host holds is released on the way in. On the way out
        // each pad's bookkeeping starts over, since presses, releases and stick moves made
        // inside the dialog never reached it (a release the host already had is harmless), and
        // the sticks are re-sent because SDL reports only changes.
        let dialog_open = self.disconnect.is_open();
        // The dialog owns input and the canvas, so the dial gives way to it: a new one, since a
        // cancelled one would wind in over the video once the dialog is gone.
        if dialog_open && (!self.dialog_was_open || self.over.ring.open()) {
            self.over.ring = Default::default();
        }
        if dialog_open != self.dialog_was_open {
            self.dialog_was_open = dialog_open;
            for slot in cx.pads.iter_mut() {
                if dialog_open {
                    flush_shortcuts(cx.connected, cx.settings, &mut self.owed, slot);
                    slot.release_held(cx.connected);
                } else {
                    slot.dial.clear();
                    slot.resend_sticks(cx.connected);
                }
            }
        }
        // Re-opens the webOS launcher; a long Back fires EXIT above, never this.
        if home && !pad_made {
            crate::platform::webos::luna::launch_home();
        }
    }

    /// Whether a Home or EXIT key that fired at `now` is a pad's: webOS types some pad buttons as
    /// these. The remote gate cannot tell, since the TV makes a real EXIT out of a held Back and
    /// no press on the remote's node carries its code.
    fn pad_made(&self, cx: &Cx<'_>, now: Instant) -> bool {
        let held = cx.pads.iter().any(|slot| slot.held_bits() != 0);
        pad_key(held, self.pad_released, now)
    }

    /// The colour keys' actions, latched by the event arm, and the connection-issue toast.
    fn tick_remote_actions(&mut self, cx: &mut Cx<'_>, osk: bool) {
        let dialog_open = self.disconnect.is_open();
        // `|`, not `||`: the green key's edge must be read every tick, and so must the dial's.
        if (std::mem::take(&mut self.green_pressed) && !dialog_open) | std::mem::take(&mut self.ring_stats) {
            self.hud.cycle_stats(cx.connected);
        }
        // The dialog takes the remote: a press it swallowed must not act once it closes.
        if dialog_open {
            self.yellow.clear();
        }
        match self.yellow.poll(Instant::now()) {
            // The open dial swallows a tap.
            Some(Press::Tap) if !self.over.ring.open() => {
                cycle_log_overlay();
                self.hud.redraw_now(); // with the new state
            }
            Some(Press::Hold) => self.toggle_ring(cx),
            _ => {}
        }
        // Blue raises the IME, so a game needing text (chat, a search box) doesn't require
        // dropping back to the menu.
        //
        // Raise only, never dismiss. While the panel is
        // up webOS routes every remote key to it, so a second Blue is not something this
        // app can hear; Back is the way out and webOS's IME dismisses on it without being
        // told. A toggle here looks symmetric and cannot work.
        if std::mem::take(&mut self.blue_pressed) && !osk {
            raise_keyboard(&mut self.text_input, cx.display, cx.window);
        }
        self.hud.note_hold(cx.connected.stats().holding.load(Ordering::Relaxed));
        self.hud.note_launch(cx.connected.client.launch_outcome());
        self.hud.note_pin(cx.connected.client.unsustainable_pin_kbps());
    }

    /// Pointer capture and the HID grab follow the dialog, the dial and focus. Who draws the
    /// pointer follows the HID mouse: while one drives the host, the TV's arrow hides.
    fn sync_capture(&mut self, cx: &mut Cx<'_>, events: &sdl3::EventPump) {
        // The dialog is navigated with the Magic Remote's pointer, so a captured stream
        // must hand the pointer back while it's up — hidden/relative there'd be nothing
        // to aim with. Recaptured on dismiss. The evdev reader releases its grabs for the
        // same window in either Capture mode — the dialog needs the remote's keys as much
        // as its pointer, and holding a grab would only leave a HID device dead meanwhile.
        //
        // Unfocused too: the compositor's cursor is TV-global and SDL's relative mode warps
        // every motion, so a stream that kept them under the launcher left Home with no
        // pointer and a warp per remote move. The hand-back needs the repaint nudge.
        let want_captured = cx.settings.cursor_capture() && !self.disconnect.is_open() && self.focused;
        let hid_active = self.focused && !self.disconnect.is_open() && !self.over.ring.open();
        if let Some(hid) = &self.hid {
            // Deactivating releases whatever HID held on the host.
            hid.set_active(hid_active);
        }
        // Focus alone, unlike the HID grab: the dialog and the dial are driven with the pad.
        cx.pads.hold_from_tv(self.focused);
        self.input_suspended = self.disconnect.is_open();
        // Desktop mode aims with the TV's arrow, which never draws for a mouse node the reader
        // holds, so the host draws its own while one is plugged in. Keyed to the mouse, not the
        // grab: each hand-over to the host re-centres a Linux host's pointer.
        let host_draws = self
            .hid
            .as_ref()
            .is_some_and(crate::platform::webos::evdev::HidInput::has_mouse);
        let hid_drives = hid_active && host_draws;
        if want_captured != self.cursor.is_captured() || hid_drives != self.cursor.hid_drives() {
            self.cursor.set(want_captured, hid_drives, cx.window);
            self.cursor.flush(cx.window, events);
        }
        if host_draws != self.host_draws_cursor
            && cx.connected.client.host_caps() & punktfunk_core::quic::HOST_CAP_CURSOR != 0
            && cx.connected.client.set_cursor_render(!host_draws).is_ok()
        {
            tracing::info!(host_draws, "host cursor render handed over");
            self.host_draws_cursor = host_draws;
        }
    }

    /// The stop dialog's own frame. `Continue(true)` while it has one on screen, which the
    /// overlays give way to; `Break` once a confirmed dialog has faded out.
    fn tick_dialog(&mut self, cx: &mut Cx<'_>) -> ControlFlow<StreamOutcome, bool> {
        // True during fade-out, past `is_open()`; gates the overlays.
        let animating = self.disconnect.tick();
        let shown = self.disconnect.frame().is_some();
        if shown && self.disconnect.redraw_due(animating) {
            // Own pass over the punch-through video: the dialog alone, on a transparent
            // clear (NDL video is on a hardware plane below this surface, so no blur).
            let disconnect = &self.disconnect;
            let frame = overlay::frame(
                cx.gl,
                cx.window,
                cx.fonts,
                &cx.ui,
                cx.display,
                overlay::TRANSPARENT,
                |f| {
                    disconnect.draw(f);
                },
            );
            if !self.hud.drawn(frame) {
                self.disconnect.redraw_owed();
            }
        } else if !shown && animating {
            // Close-fade just finished. Confirmed Disconnect: end now, nothing to wipe
            // since the pre-stream UI takes the canvas next. Cancel/Back: `hud` clears it.
            if let Some(outcome) = self.pending_outcome.take() {
                return ControlFlow::Break(outcome);
            }
        }
        ControlFlow::Continue(shown)
    }

    /// The session is over without anyone here asking: the decoder died, or the host or the
    /// link ended it.
    fn ended(&mut self, cx: &Cx<'_>) -> ControlFlow<StreamOutcome> {
        // The decoder is gone and the host has no other codec for it. The transport is still
        // healthy, so nothing below would ever end the session and the user would sit in front
        // of a frozen picture — end it here instead.
        if !cx.connected.tend_media() {
            tracing::error!("decoder failed for good — returning to the menu");
            // The notice says the session ended; without the quit code the host holds it open.
            cx.connected.disconnect_quit();
            self.notice = Some(pf_l10n::console::console_webos_decoder_failed().to_string());
            return ControlFlow::Break(StreamOutcome::ReturnToMenu);
        }
        if cx.connected.is_session_ended() {
            let reason = cx.connected.end_reason();
            tracing::info!("session ended: {reason:?}");
            // Also flips true right after *our own* `disconnect_quit()` calls (Back/dialog,
            // SIGTERM) — no notice for those, the user just asked for it.
            if !self.client_initiated_disconnect {
                self.lost = reason == punktfunk_core::client::PunktfunkEndReason::Lost;
                self.notice = Some(cx.connected.end_message());
            }
            return ControlFlow::Break(StreamOutcome::ReturnToMenu);
        }
        ControlFlow::Continue(())
    }

    /// Lets go of everything the host holds from this client, and forgets it here too: for when
    /// the matching releases will not arrive (the dial took input, or focus left the app).
    /// `remote_keys` stays: its releases still arrive under the dial, focus loss resets it on its
    /// own, and a key forgotten while held would take its next auto-repeat for a fresh press.
    pub(super) fn release_all(&mut self, cx: &mut Cx<'_>) {
        for slot in cx.pads.iter_mut() {
            flush_shortcuts(cx.connected, cx.settings, &mut self.owed, slot);
            slot.release_held(cx.connected);
        }
        send_all(cx.connected, self.owed.flush(None));
        cx.connected.release_input();
        self.buttons.release_held(|ev| cx.connected.send_input(ev));
    }
}

/// How stale the dial's facts may get while it is open: host-side changes (mode, grants) land
/// within this.
const RING_FACTS_EVERY: Duration = Duration::from_millis(100);

/// Every pad in the session as the wire's pad mask: the controller mouse steps them together.
/// Indices are lowest-free, so pad 0 may be gone while pad 1 plays.
pub(super) fn pad_mask(pads: &pads::Pads) -> u16 {
    pads.iter().fold(0, |mask, slot| {
        mask | 1u16.checked_shl(u32::from(slot.index)).unwrap_or(0)
    })
}

/// What the dial's slots read this frame. The controller mouse targets `pads` ([`pad_mask`]).
/// This client keeps no action cache, so the slots for host actions stay dimmed.
pub(super) fn ring_facts(
    settings: &store::Settings,
    connected: &session::Connected,
    stats: StatsVerbosity,
    native: punktfunk_core::config::Mode,
    pads: u16,
    pad_type: store::GamepadType,
) -> RingFacts {
    let c = &connected.client;
    let m = c.mode();
    RingFacts {
        overlay_actions: settings.overlay_actions.clone(),
        stats_tier: stats.label().into(),
        pad_mouse_target: pads,
        pad_mouse: c.pad_mouse_mode(pads),
        invert_scroll: c.invert_scroll(),
        pointer_granted: c.access_grants() & punktfunk_core::quic::GRANT_POINTER != 0,
        pad_type: pad_type.to_core(),
        mode: (m.width, m.height, m.refresh_hz),
        native_mode: (native.width, native.height, native.refresh_hz),
        ..RingFacts::default()
    }
}

/// Sends what the shared shortcut code asks the host to see, in order.
pub(super) fn send_all(connected: &session::Connected, events: Vec<punktfunk_core::input::InputEvent>) {
    for ev in events {
        connected.send_input(&ev);
    }
}

/// The host pad button a shortcut taps: Guide, or Quick access's `MISC1`.
fn system_button(action: &Action) -> Option<u32> {
    match action {
        Action::Slot(slot) => match RingCommand::for_slot(slot) {
            Some(RingCommand::TapButton(bit)) => Some(bit),
            _ => None,
        },
        _ => None,
    }
}

/// What system button `bit` presses on `slot`'s host pad: Guide, or Quick Access as `MISC1`
/// where that pad has the button and Steam's Guide + A chord elsewhere. Without a slot the
/// host pad is the session's own.
fn system_presses<'a>(bit: &'a u32, slot: Option<&pads::Slot>, client: &NativeClient) -> &'a [u32] {
    if *bit != wire::BTN_MISC1 {
        return std::slice::from_ref(bit);
    }
    let asked = client.requested_gamepad;
    let declared = match slot.and_then(|slot| slot.declared).map(store::GamepadType::to_core) {
        None | Some(punktfunk_core::config::GamepadPref::Auto) => asked,
        Some(pref) => pref,
    };
    let has_button = punktfunk_core::config::pad_has_quick_access(declared, asked, client.resolved_gamepad);
    wire::quick_access_presses(has_button)
}

/// A key-like shortcut of `slot` on the host in `phase`: its system button, queued on `owed`, or
/// the keys of a key combination in the dial's blob ([`key_events`]).
fn hold_keys(
    connected: &session::Connected,
    settings: &store::Settings,
    owed: &mut OwedEdges,
    slot: &pads::Slot,
    action: &Action,
    phase: Phase,
) {
    if let Some(bit) = system_button(action) {
        let presses = system_presses(&bit, Some(slot), &connected.client);
        owed.push(slot.index, presses, phase, Instant::now());
    } else if let Action::Slot(SlotId::Shortcut(id)) = action {
        let ring = OverlayConfig::parse(&settings.overlay_actions, RingPlatform::Desktop);
        if let Some(shortcut) = ring.shortcut(id) {
            send_all(connected, key_events(&shortcut.keys, phase));
        }
    }
}

/// Forgets what `slot`'s shortcut engine holds, for when its releases will not arrive: a held
/// key-like shortcut comes up, its system button through `owed`. The buttons it forwarded are
/// `Slot::release_held`'s to lift.
pub(super) fn flush_shortcuts(
    connected: &session::Connected,
    settings: &store::Settings,
    owed: &mut OwedEdges,
    slot: &mut pads::Slot,
) {
    for out in slot.shortcuts.flush() {
        if let Out::Fire(action, Phase::Up) = out {
            hold_keys(connected, settings, owed, slot, &action, Phase::Up);
        }
    }
}

/// Raises the on-screen keyboard. webOS wants a rectangle before it enables the IME.
fn raise_keyboard(text_input: &mut TextInputController, display: (u32, u32), window: &sdl3::video::Window) {
    let (w, h) = (display.0 as i32, display.1 as i32);
    let width = 400i32.min(w);
    text_input.raise(
        sdl3::rect::Rect::new((w - width) / 2, h - 120, width as u32, 60),
        window,
    );
}
