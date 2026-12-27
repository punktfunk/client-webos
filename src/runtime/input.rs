//! Input plumbing the loops share: the remote gate, the on-screen keyboard, and the webOS
//! EXIT/Home keys. Re-exported from `runtime` via `use input::*`.

use super::*;

/// Whether the window holds input focus, by the last focus edge any loop drained. `true` until
/// one arrives, so a set that never sends them keeps streams captured as before.
static WINDOW_FOCUSED: AtomicBool = AtomicBool::new(true);

/// Every loop that drains SDL events passes each one through here. The menu swallows focus
/// edges, and a stream started under the launcher must know it is not in front. The same goes
/// for the window leaving the screen, which NDL needs known.
pub(super) fn note_focus(event: &sdl3::event::Event) {
    use sdl3::event::{Event, WindowEvent};
    let focused = match event {
        Event::Window {
            win_event: edge @ (WindowEvent::Minimized | WindowEvent::Restored),
            ..
        } => {
            crate::platform::webos::ndl::set_background(*edge == WindowEvent::Minimized);
            return;
        }
        Event::Window {
            win_event: WindowEvent::FocusGained,
            ..
        } => true,
        Event::Window {
            win_event: WindowEvent::FocusLost,
            ..
        } => false,
        _ => return,
    };
    WINDOW_FOCUSED.store(focused, Ordering::Relaxed);
}

/// See [`note_focus`].
pub(super) fn window_focused() -> bool {
    WINDOW_FOCUSED.load(Ordering::Relaxed)
}

/// Which of the compositor's keys the Magic Remote pressed. webOS 23+ also types every pad
/// press as a remote key, and a Wayland key event names no device, so SDL alone cannot tell
/// them apart. The remote's own evdev node can (`evdev::RemoteNode`): each press there admits
/// one compositor key-down of that key, and the key's repeats and release follow it.
///
/// The nodes are read on this thread, every tick and again before a key is turned away, so a
/// press behind a key SDL delivers is never still unread. The compositor still decides what a
/// press means (a pointer click, the EXIT gesture, a key for the on-screen keyboard); this only
/// says whose press it was.
///
/// Until a node is adopted the gate admits every key: a TV whose remote node the app cannot
/// open, or names differently, keeps its remote. A node that goes away afterwards does not
/// disarm it, since a key with no remote to press it is an echo; the reader opens it again
/// when it comes back.
#[derive(Default)]
pub(super) struct RemoteGate {
    /// The remote's own nodes.
    nodes: Vec<crate::platform::webos::evdev::RemoteNode>,
    /// A node was adopted at some point, so a key without a press behind it is an echo.
    armed: bool,
    /// Remote presses no compositor key-down has claimed yet, with the tick they were read in.
    owed: Vec<(u16, Instant)>,
    /// Keys admitted down, whose repeats and release pass.
    down: Vec<u16>,
}

impl RemoteGate {
    /// How long a remote press waits for its key-down. An OK the pointer turned into a click is
    /// never claimed and expires.
    const CLAIM_WINDOW: Duration = Duration::from_millis(250);

    /// Takes over remote nodes the evdev reader opened. The first one arms the gate.
    pub(super) fn adopt(&mut self, nodes: Vec<crate::platform::webos::evdev::RemoteNode>) {
        if !self.armed && !nodes.is_empty() {
            tracing::info!("remote gate armed: a key now needs a press on the remote's own node");
            self.armed = true;
        }
        self.nodes.extend(nodes);
    }

    /// Reads the remote's nodes; a node that is gone is dropped.
    pub(super) fn poll(&mut self, now: Instant) {
        self.owed.retain(|&(_, at)| now.duration_since(at) < Self::CLAIM_WINDOW);
        let owed = &mut self.owed;
        self.nodes.retain_mut(|node| node.drain(|code| owed.push((code, now))));
    }

    /// A gate with a remote node behind it, as a test stands in for one.
    #[cfg(test)]
    fn armed() -> Self {
        Self {
            armed: true,
            ..Self::default()
        }
    }

    /// A press off the remote's node, as a test stands in for one.
    #[cfg(test)]
    fn pressed(&mut self, code: u16, now: Instant) {
        self.owed.push((code, now));
    }

    /// Whether `event` may act: anything but a key does, and a key only if the remote pressed
    /// it. A pad's echo has no press behind it, so it, its repeats and its release all fail.
    pub(super) fn admits(&mut self, event: &sdl3::event::Event, now: Instant) -> bool {
        use sdl3::event::{Event, WindowEvent};
        // `raw` is the Wayland key, i.e. the same evdev code the remote's node reports. A key the
        // remote lacks never has a press owed to it, so it fails below like an echo.
        let (code, down, repeat) = match *event {
            Event::KeyDown { raw, repeat, .. } => (raw, true, repeat),
            Event::KeyUp { raw, .. } => (raw, false, false),
            // SDL's releases for a lost focus carry no `raw`, so nothing else clears these.
            Event::Window {
                win_event: WindowEvent::FocusLost,
                ..
            } => {
                self.down.clear();
                return true;
            }
            _ => return true,
        };
        if !self.armed {
            // Noted, so a key held while the gate arms still has its release admitted.
            self.down.retain(|&c| c != code);
            if down {
                self.down.push(code);
            }
            return true;
        }
        self.owed.retain(|&(_, at)| now.duration_since(at) < Self::CLAIM_WINDOW);
        let held = self.down.iter().position(|&c| c == code);
        match (down, held) {
            (false, Some(i)) => {
                self.down.swap_remove(i);
                true
            }
            (true, Some(_)) => true,
            (false, None) => false,
            (true, None) if repeat => false,
            (true, None) => {
                if !self.owed.iter().any(|&(c, _)| c == code) {
                    // The press may have landed after this tick's poll: read before turning it away.
                    self.poll(now);
                }
                match self.owed.iter().position(|&(c, _)| c == code) {
                    Some(i) => {
                        self.owed.remove(i);
                        self.down.push(code);
                        true
                    }
                    None => false,
                }
            }
        }
    }
}

/// Rising-edge detect on a raw webOS scancode (polled since these sit outside
/// rust-sdl3's `Scancode` enum), firing once as it goes down. `prev` carries the last-frame
/// state across calls.
fn scancode_rising_edge(scancode: i32, prev: &mut bool) -> bool {
    let down = crate::platform::webos::input::webos_scancode_down(scancode);
    let fired = down && !*prev;
    *prev = down;
    fired
}

/// Controls the webOS on-screen keyboard for the stream's host-side text fields.
pub(super) struct TextInputController {
    util: sdl3::keyboard::TextInputUtil,
    /// A panel this app raised, and whether it has come up yet — see [`release_if_dismissed`].
    ///
    /// [`release_if_dismissed`]: Self::release_if_dismissed
    raised: Option<(std::time::Instant, bool)>,
}

/// Where the IME should put the caret inside the field rect. Nothing here drives a caret, so the
/// panel is told the field's start.
const IME_CURSOR: i32 = 0;

impl TextInputController {
    pub(super) fn new(util: sdl3::keyboard::TextInputUtil) -> Self {
        Self { util, raised: None }
    }

    /// Whether the panel is actually up. The compositor can dismiss it on its own (Back does
    /// exactly that) while text input stays on.
    pub(super) fn is_shown(&self, window: &sdl3::video::Window) -> bool {
        self.util.is_screen_keyboard_shown(window)
    }

    /// Raises the panel for a host-side field, whatever SDL thinks the current state is:
    /// re-starting an already-active input is how SDL3 re-shows a panel the compositor
    /// dismissed underneath it.
    pub(super) fn raise(&mut self, rect: sdl3::rect::Rect, window: &sdl3::video::Window) {
        self.util.set_rect(window, rect, IME_CURSOR);
        self.util.start(window);
        self.raised = Some((std::time::Instant::now(), false));
    }

    /// Ends the text input behind a panel webOS has taken away. Call every tick with
    /// [`is_shown`](Self::is_shown)'s answer.
    ///
    /// Back dismisses the panel through webOS's own IME without telling SDL, which leaves the
    /// field focused — and webOS routes every remote key to a focused field, so the remote reads
    /// as dead and a later OK re-summons the panel. Nothing else ends it.
    ///
    /// Waits for the panel to have actually appeared: `shown` is false for the ticks it takes to
    /// animate in. [`SHOW_TIMEOUT`](Self::SHOW_TIMEOUT) covers a raise the compositor refuses
    /// outright, which would otherwise hold the field for the whole session.
    pub(super) fn release_if_dismissed(&mut self, shown: bool, window: &sdl3::video::Window) {
        let Some((raised_at, came_up)) = &mut self.raised else {
            return;
        };
        if shown {
            *came_up = true;
            return;
        }
        if !*came_up && raised_at.elapsed() < Self::SHOW_TIMEOUT {
            return;
        }
        tracing::info!("on-screen keyboard dismissed — releasing text input");
        self.stop(window);
    }

    /// How long a raised panel has to appear before [`release_if_dismissed`] gives up on it.
    ///
    /// [`release_if_dismissed`]: Self::release_if_dismissed
    const SHOW_TIMEOUT: Duration = Duration::from_secs(2);

    /// Stops text input at loop exit.
    pub(super) fn stop(&mut self, window: &sdl3::video::Window) {
        self.raised = None;
        self.util.stop(window);
    }
}

/// The webOS EXIT gesture (a held Back, delivered as `WEBOS_EXIT_SCANCODE`).
pub(super) fn exit_gesture_fired(prev: &mut bool) -> bool {
    scancode_rising_edge(crate::platform::webos::input::WEBOS_EXIT_SCANCODE, prev)
}

/// The webOS Home key (`WEBOS_HOME_SCANCODE`) — captured, so callers re-open the
/// launcher themselves via `luna::launch_home`. Distinct from EXIT, so a long Back
/// never trips it.
pub(super) fn home_key_fired(prev: &mut bool) -> bool {
    scancode_rising_edge(crate::platform::webos::input::WEBOS_HOME_SCANCODE, prev)
}

/// Whether a system key that fires at `now` came off a pad: one of its buttons is `held`, or came
/// up at `released`, no longer ago than a remote press waits for its own key.
pub(super) fn pad_key(held: bool, released: Option<Instant>, now: Instant) -> bool {
    held || released.is_some_and(|at| now.duration_since(at) < RemoteGate::CLAIM_WINDOW)
}

#[cfg(test)]
mod remote_gate_tests {
    use super::*;
    use sdl3::event::Event;
    use sdl3::keyboard::{Keycode, Scancode};

    // `raw` is the evdev code, as the fork's Wayland backend reports it.
    use crate::platform::webos::input::{test_key_event as key, RemoteKey};

    fn up_key(down: bool, repeat: bool) -> Event {
        key(Some(Scancode::Up), Some(Keycode::Up), 103, down, repeat)
    }

    /// The remote's Back as SDL3 actually delivers it: nothing but `raw`.
    fn back_key(down: bool) -> Event {
        key(None, None, RemoteKey::Back as u16, down, false)
    }

    #[test]
    fn a_system_key_is_the_pads_only_around_a_pad_button() {
        let t = Instant::now();
        assert!(pad_key(true, None, t));
        assert!(pad_key(false, Some(t), t + Duration::from_millis(100)));
        assert!(!pad_key(false, Some(t), t + Duration::from_millis(300)));
        assert!(!pad_key(false, None, t));
    }

    #[test]
    fn a_key_held_while_the_gate_arms_keeps_its_release() {
        let (mut gate, t) = (RemoteGate::default(), Instant::now());
        assert!(gate.admits(&back_key(true), t));
        gate.armed = true;
        assert!(gate.admits(&back_key(false), t));
        assert!(!gate.admits(&back_key(false), t), "that release only");
    }

    #[test]
    fn focus_loss_forgets_what_was_held() {
        let (mut gate, t) = (RemoteGate::armed(), Instant::now());
        gate.pressed(103, t);
        assert!(gate.admits(&up_key(true, false), t));
        let lost = Event::Window {
            timestamp: 0,
            window_id: 0,
            win_event: sdl3::event::WindowEvent::FocusLost,
        };
        assert!(gate.admits(&lost, t));
        assert!(
            !gate.admits(&up_key(true, false), t),
            "a pad's echo gets no pass from it"
        );
    }

    #[test]
    fn a_remote_press_admits_its_key_its_repeats_and_its_release() {
        let (mut gate, t) = (RemoteGate::armed(), Instant::now());
        gate.pressed(103, t);
        let later = t + Duration::from_millis(20);
        assert!(gate.admits(&up_key(true, false), later));
        assert!(gate.admits(&up_key(true, true), later));
        assert!(gate.admits(&up_key(false, false), later));
        assert!(
            !gate.admits(&up_key(true, false), later),
            "one press admits one key-down"
        );
    }

    #[test]
    fn a_pad_echo_has_no_remote_press_behind_it() {
        let (mut gate, t) = (RemoteGate::armed(), Instant::now());
        assert!(!gate.admits(&up_key(true, false), t));
        assert!(!gate.admits(&up_key(true, true), t));
        assert!(!gate.admits(&up_key(false, false), t));
        // The remote's Back: no scancode, no keycode, identified only by `raw`. Gated like any other key - the echo is refused, the real press admitted.
        let back = || back_key(true);
        assert!(!gate.admits(&back(), t));
        gate.pressed(RemoteKey::Back as u16, t);
        assert!(gate.admits(&back(), t));
    }

    #[test]
    fn rejected_back_echo_does_not_swallow_the_real_press() {
        let (mut gate, t) = (RemoteGate::armed(), Instant::now());
        let mut keys = crate::platform::webos::input::RemoteKeys::default();
        let down = back_key(true);
        assert_eq!(keys.edge(&down, gate.admits(&down, t)), None);
        gate.pressed(RemoteKey::Back as u16, t);
        assert_eq!(keys.edge(&down, gate.admits(&down, t)), Some((RemoteKey::Back, true)));
        let up = back_key(false);
        assert_eq!(keys.edge(&up, gate.admits(&up, t)), Some((RemoteKey::Back, false)));
        assert_eq!(keys.edge(&up, gate.admits(&up, t)), None);
    }

    #[test]
    fn an_unclaimed_press_expires() {
        let (mut gate, t) = (RemoteGate::armed(), Instant::now());
        // An OK the pointer turned into a click: no key-down ever claims it.
        gate.pressed(28, t);
        let enter = key(Some(Scancode::Return), Some(Keycode::Return), 28, true, false);
        assert!(!gate.admits(&enter, t + Duration::from_millis(300)));
    }

    #[test]
    fn keys_the_remote_lacks_never_pass_and_other_events_always_do() {
        let (mut gate, t) = (RemoteGate::armed(), Instant::now());
        let esc = key(Some(Scancode::Escape), Some(Keycode::Escape), 1, true, false);
        assert!(!gate.admits(&esc, t));
        assert!(gate.admits(&Event::Quit { timestamp: 0 }, t));
    }

    /// No remote node yet, or none this app can open: the old behaviour, every key passes.
    #[test]
    fn a_gate_without_a_remote_node_admits_every_key() {
        let (mut gate, t) = (RemoteGate::default(), Instant::now());
        assert!(gate.admits(&up_key(true, false), t));
        assert!(gate.admits(&up_key(false, false), t));
        let esc = key(Some(Scancode::Escape), Some(Keycode::Escape), 1, true, false);
        assert!(gate.admits(&esc, t));
    }
}

#[cfg(test)]
mod sdl_tests {
    use super::*;

    #[test]
    fn text_and_audio_lifetimes() {
        use crate::core::media::{AudioSink, Samples};
        use crate::platform::webos::audio::AudioPlayer;
        use std::sync::atomic::AtomicU32;
        use std::sync::Arc;

        // SDL's main-thread state and driver hints are process-global. Isolate from other tests.
        const CHILD: &str = "PUNKTFUNK_SDL_LIFETIME_TEST";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "runtime::input::sdl_tests::text_and_audio_lifetimes",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("SDL_AUDIO_DRIVER", "dummy")
                .env("SDL_VIDEO_DRIVER", "dummy")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let sdl = sdl3::init().unwrap();
        let video = sdl.video().unwrap();
        let window = video.window("input test", 1920, 1080).hidden().build().unwrap();
        let util = video.text_input();
        let mut input = TextInputController::new(video.text_input());
        let field = sdl3::rect::Rect::new(100, 700, 400, 60);
        input.raise(field, &window);
        assert!(util.is_active(&window));
        assert_eq!(util.rect(&window).unwrap(), (field, IME_CURSOR));
        input.stop(&window);
        assert!(!util.is_active(&window));

        let audio = sdl.audio().unwrap();
        // The menu's sounds come first and leave the device to the stream. A write waits for the
        // device: half a second of sound takes about that long.
        {
            use pf_client_core::menu_sound::player::Output as _;
            let mut speaker = crate::platform::webos::menu_sound::Speaker::open().unwrap();
            let pcm = vec![0.1; speaker.frames() * 2];
            let began = Instant::now();
            for _ in 0..24_000 / speaker.frames() {
                speaker.write(&pcm).unwrap();
            }
            assert!(began.elapsed() > Duration::from_millis(300), "{:?}", began.elapsed());
        }
        for channels in [2, 6, 2, 6] {
            let depth = Arc::new(AtomicU32::new(0));
            let (player, sink) = AudioPlayer::new(&audio, channels, depth.clone()).unwrap();
            let pcm = vec![0.1; 240 * usize::from(channels)];
            for _ in 0..16 {
                sink.feed(Samples::F32(&pcm), 0).unwrap();
            }
            let deadline = Instant::now() + Duration::from_secs(2);
            while depth.load(Ordering::Relaxed) == 0 && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(depth.load(Ordering::Relaxed) > 0, "SDL callback never consumed PCM");
            // Tear down while playback is active, then reopen on the same subsystem.
            drop(player);
        }
    }
}
