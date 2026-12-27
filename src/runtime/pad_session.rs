//! A pad's part in a running stream: what the host is told it is, the input it must let go of,
//! and its own output lanes: a `DualSense`'s effects and audio, a Switch Pro's rumble reports. The
//! slot table itself is [`super::pads`].

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use pf_client_core::shortcuts::{Device, Engine, Shortcuts};

use super::pads::{Pads, Slot};
use crate::core::settings::TvSettings as _;
use crate::platform::webos::dualsense::{self, Feedback, Link};
use crate::platform::webos::{gamepad, hidraw_sensors, pad_mic, switch_pro, usb_audio};
use crate::services::join::{join_with_timeout, SHUTDOWN_JOIN_TIMEOUT};
use crate::services::store::{GamepadType, Settings};
use crate::session::pad_audio::{self, Envelope, Envelopes};
use crate::session::Connected;

/// How many copies of an arrival to send: it rides unreliable datagrams with no retransmit.
const ARRIVAL_SENDS: usize = 3;

/// Every pad axis, for releasing a pad, re-sending held sticks and the console's input test.
pub(super) const PAD_AXES: [sdl3::gamepad::Axis; 6] = [
    sdl3::gamepad::Axis::LeftX,
    sdl3::gamepad::Axis::LeftY,
    sdl3::gamepad::Axis::RightX,
    sdl3::gamepad::Axis::RightY,
    sdl3::gamepad::Axis::TriggerLeft,
    sdl3::gamepad::Axis::TriggerRight,
];

/// One pad's own output lanes: a `DualSense`'s effects and audio, a Switch Pro's rumble reports.
/// Dropping it hands the pad back.
#[derive(Default)]
pub(super) struct Extras {
    pub(super) feedback: Option<Feedback>,
    pub(super) audio: Option<PadAudio>,
    usb_audio: Option<UsbCardThread>,
    /// A wired pad's microphone on the session's mic uplink.
    mic: Option<UsbCardThread>,
    /// A wired pad's gyro and accelerometer, read off its hidraw node when it has no motion node.
    sensors: Option<hidraw_sensors::Reader>,
    pub(super) switch: Option<switch_pro::Rumble>,
}

impl Extras {
    /// Whether dropping this has nothing to hand back.
    fn is_idle(&self) -> bool {
        self.feedback.is_none()
            && self.usb_audio.is_none()
            && self.mic.is_none()
            && self.sensors.is_none()
            && self.switch.is_none()
    }

    /// Hands this pad back before the caller takes it again, waiting — but never past
    /// [`SHUTDOWN_JOIN_TIMEOUT`]. The wait is what keeps a new link from racing the release of the
    /// old one; the ceiling is because that release rides Bluetooth replies and a card write, and
    /// this runs on the stream loop. Past the ceiling the handback finishes on its own thread.
    pub(super) fn hand_back(&mut self) {
        // As `retire`: unfiled here, because the index is taken again as soon as this returns.
        self.audio = None;
        let extras = std::mem::take(self);
        if extras.is_idle() {
            return;
        }
        let spawned = std::thread::Builder::new()
            .name("pad-handback".into())
            .spawn(move || drop(extras));
        if let Ok(handle) = spawned {
            join_with_timeout(handle, SHUTDOWN_JOIN_TIMEOUT, "pad-handback", || ());
        }
    }

    /// Unfiles this pad's audio now and finishes handing it back on a thread of its own.
    pub(super) fn retire(&mut self) {
        // Unfiled here, not on the thread: the index may be taken again before that thread runs.
        self.audio = None;
        let extras = std::mem::take(self);
        if !extras.is_idle() {
            let _ = std::thread::Builder::new()
                .name("pad-retire".into())
                .spawn(move || drop(extras));
        }
    }
}

impl Drop for Extras {
    fn drop(&mut self) {
        // Trigger resistance and the lightbar are firmware state that outlives the session.
        if let Some(feedback) = self.feedback.as_mut() {
            feedback.release();
        }
    }
}

/// This pad's coil/speaker envelope, filed in the decode thread's registry for as long as it lives.
pub(super) struct PadAudio {
    pub(super) envelope: Arc<Envelope>,
    registry: Arc<Envelopes>,
    pad: u8,
}

impl PadAudio {
    fn register(registry: &Arc<Envelopes>, pad: u8) -> Self {
        let envelope = Envelope::new();
        registry.insert(pad, envelope.clone());
        Self {
            envelope,
            registry: registry.clone(),
            pad,
        }
    }
}

impl Drop for PadAudio {
    fn drop(&mut self) {
        self.registry.remove(self.pad, &self.envelope);
    }
}

/// A thread on a wired pad's card, playing or capturing, on its own stop so an unplug ends it
/// mid-session.
struct UsbCardThread {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for UsbCardThread {
    fn drop(&mut self) {
        // The thread blocks in one card read or write, so it wakes at most a chunk after the flag.
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Declares pad `id` to the host and starts its own lanes on its own link, so several pads each
/// get theirs: a real `DualSense`'s effects and audio, a real Switch Pro's rumble reports. The
/// pad-audio caps ride the arrival, which is why the two happen together. `registry` is `None`
/// when the session renders no pad audio.
pub(super) fn bring_up(
    connected: &Connected,
    pads: &mut Pads,
    id: sdl3::joystick::JoystickId,
    setting: GamepadType,
    settings: &Settings,
    registry: Option<&Arc<Envelopes>>,
) {
    let Some(slot) = pads.get_mut(id) else { return };
    // An envelope dropped here can't send its stop, and a level it applied holds until changed.
    if slot.extras.audio.take().is_some() && slot.rumble() {
        let _ = slot.pad.set_rumble(0, 0, 0);
    }
    // Hands back whatever link this pad held before, so the new one does not race it.
    slot.extras.hand_back();
    let link = if slot.is_dualsense(setting) {
        let link = dualsense::link_for(gamepad::DUALSENSE, slot.path.as_deref(), slot.serial.as_deref());
        if link.is_none() {
            tracing::info!(
                "pad {}: no Bluetooth or hidraw route to this DualSense — adaptive triggers off",
                slot.index
            );
        }
        link
    } else {
        None
    };
    // A wired pad's own card: the speaker lane needs a transport that can play it, and a paired
    // pad takes `0x36` reports on the Luna bus instead.
    let card = match &link {
        Some(Link::Usb(node)) => usb_audio::find_card(node.usb_path().as_deref()),
        _ => None,
    };
    let audio_transport = matches!(link, Some(Link::Bluetooth(_))) || card.is_some();
    let caps = if registry.is_some() && slot.is_dualsense(setting) {
        let motors = settings.pad_rumble && slot.rumble();
        pad_audio::caps_for(settings, motors || audio_transport, audio_transport)
    } else {
        0
    };
    if connected.client.host_caps() & punktfunk_core::quic::HOST_CAP_PAD_AUDIO != 0 {
        // Always set: wire indices are reused, and a stale bit would stick to the next pad.
        connected.client.set_pad_audio_caps(slot.index, caps);
    }
    slot.declare(connected, setting, caps);
    punktfunk_core::audio::pad_mix::set_speaker_volume(slot.index, settings.pad_speaker_volume(&slot.key()));

    slot.extras.audio = registry
        .filter(|_| caps != 0)
        .map(|r| PadAudio::register(r, slot.index));
    let envelope = slot.extras.audio.as_ref().map(|a| a.envelope.clone());
    match link {
        // The envelope rides along so a Bluetooth pad plays the coil lane itself (tier A).
        Some(Link::Bluetooth(address)) => {
            tracing::info!("pad {}: DualSense over Bluetooth ({address})", slot.index);
            slot.extras.feedback = Feedback::new(address, envelope);
        }
        // Audio does not ride hidraw: a wired pad plays both lanes on its own card.
        Some(Link::Usb(node)) => {
            let path = node.path.clone();
            tracing::info!("pad {}: DualSense over USB ({path})", slot.index);
            // The evdev reader forwards this pad's motion and touchpad nodes when the kernel
            // publishes them; hidraw covers whichever it does not.
            // A kernel before 5.6 has no `Uniq` query on hidraw, so the pad's own is the fallback.
            let uniq = node.uniq().or_else(|| slot.uniq.clone());
            let lanes = hidraw_sensors::Lanes {
                motion: !hidraw_sensors::has_motion_node(uniq.as_deref()),
                touch: !hidraw_sensors::has_touchpad_node(uniq.as_deref()),
            };
            let input = connected.input();
            slot.extras.sensors =
                hidraw_sensors::Reader::spawn(&path, slot.index, lanes, move |rich| input.send_rich(rich));
            slot.extras.feedback = Feedback::new_usb(node);
            // Playback first: the pad's card can refuse a playback stream once capture holds it.
            let playback = Arc::new(AtomicBool::new(false));
            if let (Some(envelope), Some(card)) = (envelope, card) {
                let stop = Arc::new(AtomicBool::new(false));
                slot.extras.usb_audio = usb_audio::spawn(envelope, stop.clone(), card, path.clone(), playback.clone())
                    .map(|thread| UsbCardThread {
                        stop,
                        thread: Some(thread),
                    });
            }
            // The pad's microphone, on the same card, only while its own setting is on.
            if let (Some(card), true) = (card, settings.pad_mic()) {
                let stop = Arc::new(AtomicBool::new(false));
                let playback = slot.extras.usb_audio.is_some().then_some(playback);
                slot.extras.mic = pad_mic::spawn(
                    connected.client.clone(),
                    stop.clone(),
                    card,
                    path,
                    slot.index,
                    playback,
                    super::window_focused,
                )
                .map(|thread| UsbCardThread {
                    stop,
                    thread: Some(thread),
                });
            }
        }
        None => {}
    }
    if settings.pad_rumble && slot.is_switch_pro(setting) {
        let link = dualsense::link_for(gamepad::SWITCH_PRO, slot.path.as_deref(), slot.serial.as_deref());
        match &link {
            Some(Link::Bluetooth(address)) => {
                tracing::info!(
                    "pad {}: Switch Pro over Bluetooth ({address}) takes rumble reports",
                    slot.index
                );
            }
            Some(Link::Usb(node)) => {
                tracing::info!(
                    "pad {}: Switch Pro over USB ({}) takes rumble reports",
                    slot.index,
                    node.path
                );
            }
            None => tracing::info!(
                "pad {}: no Bluetooth or hidraw route to this Switch Pro — level rumble only",
                slot.index
            ),
        }
        slot.extras.switch = link.and_then(switch_pro::Rumble::new);
    }
}

/// The dial's type change, for the rest of this stream. The host builds a pad from its arrival
/// and never swaps a built one, so each pad whose kind moves is unplugged as a real unplug is,
/// then brought up again as `setting`.
pub(super) fn replug(
    connected: &Connected,
    pads: &mut Pads,
    setting: GamepadType,
    settings: &Settings,
    registry: Option<&Arc<Envelopes>>,
) {
    let moved: Vec<sdl3::joystick::JoystickId> = pads
        .iter()
        .filter(|slot| slot.declared != Some(slot.host_kind(setting)))
        .map(|slot| slot.id)
        .collect();
    for id in moved {
        let Some(slot) = pads.get_mut(id) else { continue };
        slot.release_held(connected);
        connected.send_input(&gamepad::remove_event(slot.index));
        slot.declared = None;
        bring_up(connected, pads, id, setting, settings, registry);
    }
}

impl Slot {
    /// Tells the host what this pad is when that differs from what it last heard. Nonzero `caps`
    /// always re-declare: they ride the arrival.
    fn declare(&mut self, connected: &Connected, setting: GamepadType, caps: u8) {
        let kind = self.host_kind(setting);
        if self.declared == Some(kind) && caps == 0 {
            return;
        }
        let Some(ev) = gamepad::arrival_event(kind, self.index, caps) else {
            return;
        };
        tracing::info!("pad {} is {kind:?} — declaring it to the host", self.index);
        // Sent by hand rather than by the core's own arrival path, so it carries no retransmit of
        // its own. Re-declaring is idempotent host-side.
        for _ in 0..ARRIVAL_SENDS {
            connected.send_input(&ev);
        }
        self.declared = Some(kind);
    }

    /// A new session: the handshake built pad 0 as `handshake_kind` and nothing else yet, no
    /// dial state carries over, and the pad runs this session's `shortcuts`.
    pub(super) fn begin_session(&mut self, handshake_kind: GamepadType, shortcuts: &Shortcuts) {
        self.declared = (self.index == 0).then_some(handshake_kind);
        self.shortcuts = Engine::new(&shortcuts.bindings, Device::Pad);
        self.dial.clear();
    }

    /// Lifts every button and axis this pad holds on the host.
    pub(super) fn release_held(&mut self, connected: &Connected) {
        let held = self.dial.opened();
        for bit in (0..32).map(|i| 1u32 << i).filter(|bit| held & bit != 0) {
            connected.send_input(&gamepad::bit_event(bit, false, self.index));
        }
        for axis in PAD_AXES {
            connected.send_input(&gamepad::axis_event(axis, 0, self.index));
        }
    }

    /// Re-sends where the sticks and triggers are now: SDL only reports changes, so a stick held
    /// through a release would stay dead on the host.
    pub(super) fn resend_sticks(&self, connected: &Connected) {
        for axis in PAD_AXES {
            connected.send_input(&gamepad::axis_event(axis, self.pad.axis(axis), self.index));
        }
    }
}
