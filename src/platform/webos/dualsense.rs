//! Adaptive triggers, lightbar and player LEDs on a real `DualSense`, over webOS's
//! Bluetooth HID plane.
//!
//! **Why this route exists.** SDL's own `DualSense` support (`SDL_SendGamepadEffect`,
//! present in the bundled fork) drives the pad through `/dev/hidraw*`. A **wired** pad does get
//! such a node and this client writes it directly (see [`super::hidraw`]); a **Bluetooth** pad
//! got none in the jail on webOS 10.3, and there is no `hidraw` class in `/sys` to look one up
//! with. So for the transport this module serves, the effect bytes cannot go through SDL. What
//! *is* reachable is the TV's own Bluetooth stack:
//! `com.webos.service.bluetooth2/hid/internal/sendData` writes an arbitrary HID output report
//! to a connected HID device, and it sits in the `public` API group a dev-mode install
//! already holds — no root required.
//!
//! Two hard-won details, both verified on-device:
//!   * the payload carries `reportData` as an int array **with no `reportId` field** — adding
//!     one makes the service reject the call with a generic schema error that names nothing,
//!     and `setReport` (the method that *does* take a report id) always answers "operation can
//!     not be performed at this time";
//!   * the report needs the same CRC32 the kernel's `hid-playstation` appends, over a `0xA2`
//!     seed byte. Without it the pad silently ignores a call the service reports as success.
//!
//! Rumble deliberately does **not** go through here: it reaches the pad as ordinary evdev
//! force feedback via SDL (`Gamepad::set_rumble`), which covers other controller types too.
//! A Bluetooth `DualSense` on SDL's HIDAPI driver refuses it: rumble needs enhanced reports,
//! which stay off on this TV. Reports built here never set the vibration valid-flag, so
//! they cannot fight the kernel's force-feedback state — see [`build_report`].
use std::ffi::CStr;
use std::io::Write as _;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use punktfunk_core::quic::HidOutput;

use super::gamepad::Pad;
use super::ls2;
use super::proc_input;
use crate::services::feedback::{Mailbox, Pending, Received};
use crate::session::pad_audio::{coil_report, speaker_start_ready, Envelope, COIL_REPORT_FRAMES, SPEAKER_IN_SAMPLES};

/// Counts trigger effects folded in, so a "triggers do nothing" report can be told apart from a
/// title that never sends one. A debug aid: it must not change what is written to the pad.
static TRIGGERS_SEEN: AtomicU32 = AtomicU32::new(0);

/// `hid/internal/sendData` — the only one of the three HID methods that works. `getReport`
/// hangs on a pad that doesn't answer; `setReport` refuses with error 4 whatever the payload.
pub(super) const SEND_DATA_URI: &CStr = c"luna://com.webos.service.bluetooth2/hid/internal/sendData";

/// Bluetooth `DualSense` output report, per Linux `hid-playstation`'s
/// `dualsense_output_report_bt`: `0x31`, seq/tag, tag, the 47-byte common block, 24 reserved
/// bytes, then the CRC32. Exactly this length was verified accepted end-to-end.
const REPORT_LEN: usize = 78;
/// Where the 47-byte common block starts (after report id, `seq_tag`, tag).
const COMMON: usize = 3;

/// Bluetooth `0x32` coil report: id, seq, a 7-byte `0x11` session sub-packet, the 64-byte `0x12`
/// coil sub-packet (32 stereo s8 frames at 3 kHz), padding, CRC32. Verified on a G5: the pad
/// buzzes, with the `SAxense` flag convention (`tag | 0x80`) and the same CRC as `0x31`.
const COIL_REPORT_LEN: usize = 142;
/// One coil report per 512 samples at 48 kHz — the pad's clock. 10 ms (6.7% fast) overruns it.
pub(super) const COIL_TICK: Duration = Duration::from_nanos(10_666_667);

/// Bluetooth `0x36` audio report (`LinuxAudio4Dualsense5`'s layout): config, a state sub-packet
/// carrying the same common block as `0x31`, the coil frame, then one 200-byte Opus speaker frame.
const AUDIO_REPORT_LEN: usize = 398;
/// One 10 ms Opus frame at 160 kbit/s CBR: exactly this many bytes, which the pad requires.
const SPEAKER_FRAME_LEN: usize = 200;
/// Samples per speaker frame after the 512 → 480 resample.
const SPEAKER_OUT_SAMPLES: usize = 480;
/// Speaker reports sent ahead before steady cadence: the pad's FIFO then holds ~100 ms, which
/// rides out the link's residual 35–45 ms scheduling gaps (measured; sniff off). A burst that
/// ends short of it plays what it has.
const SPEAKER_PREFILL: usize = 10;
/// The five config bytes of the audio report's `0x11` sub-packet ("audio buffer length").
const AUDIO_CONFIG: u8 = 64;
/// Speaker volume: the pad honours only `0x3D..=0x64`.
const SPEAKER_VOLUME: u8 = 0x64;

/// `valid_flag0` bit: the right (R2) trigger effect block is meaningful in this report.
const FLAG0_RIGHT_TRIGGER: u8 = 0x04;
/// `valid_flag0` bit: the left (L2) trigger effect block is meaningful in this report.
const FLAG0_LEFT_TRIGGER: u8 = 0x08;
/// `valid_flag1` bit: take over the lightbar colour.
const FLAG1_LIGHTBAR: u8 = 0x04;
/// `valid_flag1` bit: drive the five player-indicator LEDs.
const FLAG1_PLAYER_LEDS: u8 = 0x10;

/// Common-block offset of the right trigger's effect block.
const OFF_RIGHT_TRIGGER: usize = 10;
/// Common-block offset of the left trigger's effect block.
const OFF_LEFT_TRIGGER: usize = 21;
/// Common-block offset of the player-indicator LED bits.
const OFF_PLAYER_LEDS: usize = 43;
/// Common-block offset of lightbar red; green and blue follow it.
const OFF_LIGHTBAR_RED: usize = 44;

/// A `DualSense` trigger parameter block: effect mode byte plus up to ten parameters. Sized to
/// match `punktfunk_core::abi::PUNKTFUNK_HID_EFFECT_MAX`, which is what the host forwards
/// from the game — so a block copies straight in with no reinterpretation.
const EFFECT_LEN: usize = 11;
type Effect = [u8; EFFECT_LEN];

/// Everything this client drives on the pad, as absolute state rather than deltas.
///
/// Absolute on purpose: one report carries all of it, so re-sending the whole struct makes
/// every update idempotent and self-healing. The host's feedback plane is lossy by design
/// (newest-drops on overflow, no retransmit), and a dropped *delta* would leave a trigger
/// stuck resisting until the game happened to change it again.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
struct State {
    /// `None` until a game sets a colour — the system keeps painting the lightbar until then.
    lightbar: Option<(u8, u8, u8)>,
    /// `None` until a game sets them, for the same reason as `lightbar`.
    player_leds: Option<u8>,
    /// Mode `0x00` (the default) means "no resistance", so the zero value is already correct.
    right_trigger: Effect,
    left_trigger: Effect,
    /// Whether to assert the trigger valid-flags at all. Travels *with* the state rather than
    /// being re-derived when sending: an explicit release is mode `0x00` on both triggers,
    /// which is indistinguishable from "never touched" by looking at the bytes — deriving it
    /// would drop the one report that lets go of a stiffened trigger.
    triggers_owned: bool,
}

/// CRC32 (IEEE 802.3, reflected) — the `crc32_le` variant `hid-playstation` signs Bluetooth
/// output reports with. Bitwise, so no 1 KiB table: 398 bytes at 94 reports/s is ~300k inner
/// steps a second, well under the Opus encode beside it. One call per report — a two-call seal
/// inverts the running state at the seam and the pad silently drops every report.
/// Over an iterator so the seed byte the signature covers chains on without a copy.
fn crc32_le(bytes: impl IntoIterator<Item = u8>) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            // 0xEDB88320 = reflected 0x04C11DB7.
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// A `DualSense` record's Bluetooth address, in the form `hid/internal/sendData`'s `address`
/// wants, or `None` when that record is a wired pad.
///
/// **`Uniq` is not the discriminator.** `hid-playstation` reads the pad's Bluetooth MAC out of its
/// pairing-info feature report over USB as well, so a wired pad publishes exactly the same address
/// as a paired one (verified on a G5 with one pad on both transports). `I: Bus=` is what separates
/// them: `0005` is Bluetooth, `0003` is USB. Everything this address reaches — `sendData` and the
/// whole audio lane — goes through `bluetooth2`, which a wired pad is not on, so
/// handing one back would claim the coils for a transport that cannot carry them.
///
/// On the CX this is the reversed address, which the service refuses (`proc_input::link_address`).
/// Left so: the refusal turns the lane off. To the right address the service answers `true`, yet no
/// effect reaches the pad.
fn bluetooth_address(block: &str) -> Option<String> {
    proc_input::is_bluetooth(block)
        .then(|| proc_input::uniq(block))
        .flatten()
}

/// Where one pad's HID output goes.
pub enum Link {
    /// `hid/internal/sendData` to this address.
    Bluetooth(String),
    Usb(crate::platform::webos::hidraw::Hidraw),
}

/// The link for the `pad` SDL opened at `path` (`SDL_GetGamepadPath`) with `serial`, so each of
/// several pads gets its own output. `None` when no route is found.
///
/// SDL's evdev backend names `/dev/input/eventN`, matched to its `/proc/bus/input/devices` record
/// by handler; its HIDAPI backend names the hidraw node itself and reports the MAC as serial.
/// With nothing to match on, a lone pad of that kind is still unambiguous.
pub fn link_for(pad: Pad, path: Option<&str>, serial: Option<&str>) -> Option<Link> {
    use crate::platform::webos::hidraw::Hidraw;
    let serial_mac = serial.and_then(mac_from_serial);
    if let Some(node) = path.filter(|p| p.starts_with("/dev/hidraw")) {
        return Hidraw::open_wired(node, pad)
            .map(Link::Usb)
            .or_else(|| serial_mac.or_else(|| Hidraw::uniq_of(node)).map(Link::Bluetooth));
    }
    let devices = std::fs::read_to_string("/proc/bus/input/devices").ok()?;
    let blocks: Vec<&str> = pad_blocks(pad, &devices).collect();
    let event = path.and_then(|p| p.rsplit('/').next());
    let by_handler = event.and_then(|event| {
        blocks
            .iter()
            .copied()
            .find(|block| proc_input::handlers(block).any(|t| t == event))
    });
    let mac = match by_handler {
        Some(block) => proc_input::uniq(block)?,
        None => {
            let mut macs: Vec<String> = blocks.iter().copied().filter_map(proc_input::uniq).collect();
            macs.sort_unstable();
            macs.dedup();
            serial_mac.or_else(|| (macs.len() == 1).then(|| macs.swap_remove(0)))?
        }
    };
    // Whether this is the only wired DualSense attached: the one case a node that cannot report
    // its MAC is still unambiguously this pad's.
    let mut wired_macs: Vec<String> = blocks
        .iter()
        .copied()
        .filter(|block| bluetooth_address(block).is_none())
        .filter_map(proc_input::uniq)
        .collect();
    wired_macs.sort_unstable();
    wired_macs.dedup();
    let only_wired = wired_macs == [mac.as_str()];
    let mine: Vec<&str> = blocks
        .into_iter()
        .filter(|block| proc_input::uniq(block).as_deref() == Some(mac.as_str()))
        .collect();
    if let Some(address) = mine.iter().copied().find_map(bluetooth_address) {
        return Some(Link::Bluetooth(address));
    }
    // Wired: the HID device's own hidraw child, else the node reporting this MAC, else a lone node
    // that reports no MAC while this is the only wired pad.
    let from_sysfs = mine
        .iter()
        .find_map(|block| block.lines().find_map(|l| l.strip_prefix("S: Sysfs=")))
        .and_then(|sysfs| std::fs::read_dir(format!("/sys{}/hidraw", sysfs.split("/input/input").next()?)).ok())
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .find_map(|name| Hidraw::open_wired(&format!("/dev/{name}"), pad));
    if let Some(node) = from_sysfs {
        return Some(Link::Usb(node));
    }
    let mut wired = Hidraw::wired(pad);
    // A node reporting another MAC is another pad; the lone node stands in only when it cannot say.
    let index = wired
        .iter()
        .position(|(_, uniq)| uniq.as_deref() == Some(mac.as_str()))
        .or_else(|| (only_wired && matches!(wired.as_slice(), [(_, None)])).then_some(0))?;
    Some(Link::Usb(wired.swap_remove(index).0))
}

/// SDL's HIDAPI serial for a `DualSense` or a Switch Pro is the MAC as `aa-bb-cc-dd-ee-ff`;
/// `bluetooth2` wants `aa:bb:…`.
pub(crate) fn mac_from_serial(serial: &str) -> Option<String> {
    punktfunk_core::wol::parse_mac(serial.trim())?;
    Some(serial.trim().to_ascii_lowercase().replace('-', ":"))
}

/// The `/proc/bus/input/devices` records of every connected `pad`. A `DualSense` publishes three
/// of them, and only some carry the field a caller wants.
///
/// Matched on the `I:` ids first, and on the name only as a fallback: the kernel takes the input
/// device's name straight from the HID/Bluetooth product name (`input_dev->name = hdev->name` in
/// `hid-playstation`), and a `DualSense` advertises itself as a plain "Wireless Controller" — so a
/// set that decorates the name is the lucky case, not the rule. The ids are the pad either way.
fn pad_blocks(pad: Pad, devices: &str) -> impl Iterator<Item = &str> {
    proc_input::records(devices).filter(move |block| {
        block.lines().any(|l| {
            (l.starts_with("I: ") && has_ids(pad, l))
                || pad
                    .name
                    .is_some_and(|name| l.starts_with("N: Name=") && l.to_ascii_lowercase().contains(name))
        })
    })
}

/// `pad`'s vendor and one of its products on a `/proc/bus/input/devices` `I:` line. The same pair
/// [`super::hidraw`] opens a node by.
fn has_ids(pad: Pad, id_line: &str) -> bool {
    let field = |key: &str| {
        id_line
            .split_whitespace()
            .find_map(|f| f.strip_prefix(key))
            .and_then(|v| u16::from_str_radix(v, 16).ok())
    };
    field("Vendor=")
        .zip(field("Product="))
        .is_some_and(|(vendor, product)| pad.is(vendor, product))
}

/// Owns the pad's feedback state and the thread that ships it.
///
/// Transport work stays off the input loop. The mailbox replaces obsolete absolute states.
pub struct Feedback {
    state: State,
    mailbox: Arc<Mailbox<State>>,
    /// `None` only after [`Drop`] has taken and joined it.
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Feedback {
    /// Starts a feedback sender for the pad at Bluetooth `address`, or `None` when the
    /// platform can't support it (no `luna-send-pub`). Resolve `address` via [`link_for`].
    pub fn new(address: String, coils: Option<Arc<Envelope>>) -> Option<Self> {
        if !crate::platform::webos::luna::available() {
            return None;
        }
        let mailbox = Arc::new(Mailbox::new());
        let receiver = mailbox.clone();
        let thread = std::thread::Builder::new()
            .name("ds5-feedback".into())
            .spawn(move || sender_loop(&address, &receiver, coils))
            .ok()?;
        tracing::info!("DualSense feedback active (adaptive triggers, lightbar)");
        Some(Self {
            state: State::default(),
            mailbox,
            thread: Some(thread),
        })
    }

    /// Same, for a pad on USB: the kernel's hidraw node instead of the Bluetooth service.
    ///
    /// Takes no [`Envelope`]: the `0xD1` lanes do not ride hidraw. A wired pad carries them on its
    /// own UAC audio card, so the coils are NOT claimed here and the derived rumble envelope keeps
    /// the motors — which is what gives a wired pad any vibration at all under a libScePad title.
    pub fn new_usb(node: crate::platform::webos::hidraw::Hidraw) -> Option<Self> {
        let mailbox = Arc::new(Mailbox::new());
        let receiver = mailbox.clone();
        tracing::info!("DualSense feedback active over USB ({})", node.path);
        let thread = std::thread::Builder::new()
            .name("ds5-feedback-usb".into())
            .spawn(move || usb_sender_loop(&node, &receiver))
            .ok()?;
        Some(Self {
            state: State::default(),
            mailbox,
            thread: Some(thread),
        })
    }

    /// Folds one host feedback event into the pad state and queues a send.
    ///
    /// Variants this pad has no route for are dropped: `TrackpadHaptic` is a Steam
    /// Controller voice-coil buzz, and `HidRaw` is a passthrough report for a device the host
    /// mirrors as-is — replaying either on a `DualSense` would mean writing arbitrary bytes in
    /// the wrong protocol. `AudioCtl` is the routing/volume half of pad audio: the client does
    /// advertise `CLIENT_CAP_PAD_AUDIO` now, so a host can send it, but every audio report already
    /// re-asserts routing and the pad honours volume only in `0x3D..=0x64` — [`SPEAKER_VOLUME`]
    /// sits at that ceiling. Dropped until a host asks for something that range can express.
    /// `MicLed` is dropped because the report this client sends has no mic-LED field.
    pub fn apply(&mut self, event: &HidOutput) {
        match event {
            HidOutput::Led { r, g, b, .. } => self.state.lightbar = Some((*r, *g, *b)),
            HidOutput::PlayerLeds { bits, .. } => self.state.player_leds = Some(*bits),
            HidOutput::Trigger { which, effect, .. } => {
                let mut block = Effect::default();
                let n = effect.len().min(EFFECT_LEN);
                block[..n].copy_from_slice(&effect[..n]);
                // `which`: 0 = L2, 1 = R2 (`punktfunk_core::quic::HidOutput`).
                if *which == 0 {
                    self.state.left_trigger = block;
                } else {
                    self.state.right_trigger = block;
                }
                self.state.triggers_owned = true;
                // Whether a title sends trigger effects at all is the question a "triggers do
                // nothing" report actually turns on, and no other line answers it: the transport
                // is shared with the lightbar, so silence here means the host sent nothing.
                let n = TRIGGERS_SEEN.fetch_add(1, Ordering::Relaxed) + 1;
                if n == 1 || n % 20 == 0 {
                    tracing::debug!(
                        "DualSense trigger effect #{n}: {} mode {:#04x}",
                        if *which == 0 { "L2" } else { "R2" },
                        block[0]
                    );
                }
            }
            HidOutput::TrackpadHaptic { .. }
            | HidOutput::HidRaw { .. }
            | HidOutput::AudioCtl { .. }
            | HidOutput::MicLed { .. } => return,
        }
        self.mailbox.replace(self.state);
    }

    /// Releases everything this client took over: both triggers back to no resistance. The
    /// lightbar and player LEDs are no longer written, and keep the last colour sent.
    ///
    /// Finalizes the mailbox so later updates cannot overwrite the release.
    /// [`Drop`] joins after its throttled send attempt.
    ///
    /// Called on the way out of a stream, so it delays return-to-menu by one send — tens of
    /// milliseconds normally, and at worst two [`crate::platform::webos::luna::CALL_TIMEOUT`] windows if the
    /// Bluetooth service has stopped answering.
    pub fn release(&mut self) {
        self.state = State {
            triggers_owned: true, // assert mode 0x00 explicitly rather than staying silent
            ..State::default()
        };
        self.mailbox.finish(self.state);
    }
}

impl Drop for Feedback {
    fn drop(&mut self) {
        // Closing the channel ends `sender_loop`; joining lets a send in flight (and anything
        // `release` just queued) complete — the same reason `StateWriter` joins its writer.
        self.mailbox.close();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Builds one Bluetooth output report for `state`.
///
/// Note which valid-flags are never set: not `0x01` (compatible vibration), so the motor
/// bytes stay ignored and this report cannot cancel rumble that SDL's evdev force-feedback
/// path is driving independently.
fn build_report(seq: u8, state: &State) -> [u8; REPORT_LEN] {
    let mut r = [0u8; REPORT_LEN];
    r[0] = 0x31; // Bluetooth output report id
    r[1] = (seq & 0x0F) << 4; // high nibble = sequence, low nibble = tag mask (0)
    r[2] = 0x10; // DS_OUTPUT_TAG
    fill_common(&mut r[COMMON..COMMON + 47], state);
    seal(&mut r);
    r
}

/// Writes the trailing CRC32: over a 0xA2 seed byte (the HIDP DATA/Output header the stack
/// prepends) followed by everything ahead of the CRC field itself.
fn seal(r: &mut [u8]) {
    let body = r.len() - 4;
    let crc = crc32_le(std::iter::once(0xA2).chain(r[..body].iter().copied()));
    r[body..].copy_from_slice(&crc.to_le_bytes());
}

/// Routes the pad's audio to its speaker at full volume with the pre-amp, as the Linux sink does.
/// `c` is a 47-byte common block; only the audio valid-flags are added to what it holds.
fn speaker_routing(c: &mut [u8]) {
    c[0] |= 0x80 | 0x20; // AllowAudioControl | AllowSpeakerVolume
    c[1] |= 0x80; // AllowAudioControl2
    c[5] = SPEAKER_VOLUME;
    c[7] = 0x30; // OutputPathSelect: speaker
    c[37] = 0x02; // SpeakerCompPreGain
}

/// The 47-byte common block (`0x31` body, `0x10` sub-packet payload) for `state`.
fn fill_common(c: &mut [u8], state: &State) {
    if state.triggers_owned {
        c[0] = FLAG0_RIGHT_TRIGGER | FLAG0_LEFT_TRIGGER;
        c[OFF_RIGHT_TRIGGER..][..EFFECT_LEN].copy_from_slice(&state.right_trigger);
        c[OFF_LEFT_TRIGGER..][..EFFECT_LEN].copy_from_slice(&state.left_trigger);
    }
    if let Some((red, green, blue)) = state.lightbar {
        c[1] |= FLAG1_LIGHTBAR;
        c[OFF_LIGHTBAR_RED] = red;
        c[OFF_LIGHTBAR_RED + 1] = green;
        c[OFF_LIGHTBAR_RED + 2] = blue;
    }
    if let Some(bits) = state.player_leds {
        c[1] |= FLAG1_PLAYER_LEDS;
        c[OFF_PLAYER_LEDS] = bits & 0x1F;
    }
}

/// The one-time speaker setup: route the shared output to the speaker at full volume with the
/// pre-amp, as the Linux sink does. `0x31` with the audio valid-flags only, so it touches nothing
/// the state reports own.
fn build_speaker_setup(seq: u8) -> [u8; REPORT_LEN] {
    let mut r = [0u8; REPORT_LEN];
    r[0] = 0x31;
    r[1] = (seq & 0x0F) << 4;
    r[2] = 0x10;
    speaker_routing(&mut r[COMMON..COMMON + 47]);
    seal(&mut r);
    r
}

/// Builds one `0x36` audio report: config, the state sub-packet (our common block plus the audio
/// valid-flags, so the pad keeps its routing every report), the coil frame, the speaker frame.
fn build_audio_report(
    seq: u8,
    counter: u8,
    state: &State,
    coils: &[[i8; 2]; COIL_REPORT_FRAMES],
    speaker: &[u8; SPEAKER_FRAME_LEN],
) -> [u8; AUDIO_REPORT_LEN] {
    let mut r = [0u8; AUDIO_REPORT_LEN];
    r[0] = 0x36;
    r[1] = (seq & 0x0F) << 4;
    r[2] = 0x11 | 0x80;
    r[3] = 7;
    r[4] = 0xFE;
    r[5..10].fill(AUDIO_CONFIG);
    r[10] = counter;
    r[11] = 0x10 | 0x80;
    r[12] = 63;
    fill_common(&mut r[13..13 + 47], state);
    speaker_routing(&mut r[13..13 + 47]);
    r[76] = 0x12 | 0x80;
    r[77] = (COIL_REPORT_FRAMES * 2) as u8;
    for (i, [l, right]) in coils.iter().enumerate() {
        r[78 + i * 2] = *l as u8;
        r[79 + i * 2] = *right as u8;
    }
    r[142] = 0x13 | 0x80;
    r[143] = SPEAKER_FRAME_LEN as u8;
    r[144..144 + SPEAKER_FRAME_LEN].copy_from_slice(speaker);
    seal(&mut r);
    r
}

/// Linear 512 → 480 stereo resample: the host feeds 48 kHz, the pad plays one 480-sample frame
/// per 10.667 ms report. Free-standing so the ratio is checkable without an encoder — a wrong
/// step is inaudible on speech and only shows up as the pad drifting off the host's clock.
fn resample_frame(pcm: &[f32], out: &mut [f32]) {
    let step = (SPEAKER_IN_SAMPLES - 1) as f32 / (SPEAKER_OUT_SAMPLES - 1) as f32;
    for i in 0..SPEAKER_OUT_SAMPLES {
        let pos = i as f32 * step;
        let j = (pos as usize).min(SPEAKER_IN_SAMPLES - 2);
        let t = pos - j as f32;
        for ch in 0..2 {
            let a = pcm[j * 2 + ch];
            let b = pcm[(j + 1) * 2 + ch];
            out[i * 2 + ch] = a + (b - a) * t;
        }
    }
}

/// The next tick strictly after `now`, in whole [`COIL_TICK`] steps from `tick`, and how many
/// whole ticks passed unserved on the way (`tick` itself is the one being served).
///
/// Whole steps hold the pad's phase, and landing in the FUTURE keeps an overrun from firing
/// again at once; the skipped count is what [`reports_for_tick`] repays from real audio.
fn advance_tick(mut tick: Instant, now: Instant) -> (Instant, usize) {
    let mut steps: usize = 0;
    while tick <= now {
        tick += COIL_TICK;
        steps += 1;
    }
    (tick, steps.saturating_sub(1))
}

/// Speaker reports for one tick: `base` (1, or 2 while the pre-fill drains), plus up to two for
/// the `skipped` ticks. Each extra needs a whole report of real audio beyond those already
/// counted, so a catch-up never carries silence.
fn reports_for_tick(base: usize, skipped: usize, queued: usize) -> usize {
    let mut n = base;
    for _ in 0..skipped.min(2) {
        if queued < (n + 1) * SPEAKER_IN_SAMPLES {
            break;
        }
        n += 1;
    }
    n
}

/// One frame of silence in, for the speaker encoder.
const SILENCE_PCM: [f32; SPEAKER_IN_SAMPLES * 2] = [0.0; SPEAKER_IN_SAMPLES * 2];

/// The speaker encoder: 512 stereo samples per report resampled to 480, Opus 160 kbit/s CBR at
/// complexity 0 — the settings both working implementations use, and the ones this `SoC` affords.
struct SpeakerLane {
    encoder: opus::Encoder,
    resampled: Vec<f32>,
}

impl SpeakerLane {
    fn new() -> anyhow::Result<Self> {
        let mut encoder = opus::Encoder::new(48_000, opus::Channels::Stereo, opus::Application::Audio)
            .map_err(|e| anyhow::anyhow!("opus encoder: {e}"))?;
        encoder
            .set_bitrate(opus::Bitrate::Bits(160_000))
            .map_err(|e| anyhow::anyhow!("bitrate: {e}"))?;
        encoder.set_vbr(false).map_err(|e| anyhow::anyhow!("cbr: {e}"))?;
        encoder
            .set_complexity(0)
            .map_err(|e| anyhow::anyhow!("complexity: {e}"))?;
        Ok(Self {
            encoder,
            resampled: vec![0.0; SPEAKER_OUT_SAMPLES * 2],
        })
    }

    /// One report's frame from 512 stereo samples: linear 512 → 480, then a CBR frame padded or
    /// cut to exactly 200 bytes (CBR lands there by itself; the guard is for a short first frame).
    /// A failed encode leaves the frame all zero bytes. Every frame, silence included, goes
    /// through this one encoder: the pad's decoder predicts from the previous frame it got.
    fn encode(&mut self, pcm: &[f32]) -> [u8; SPEAKER_FRAME_LEN] {
        resample_frame(pcm, &mut self.resampled);
        let mut out = [0u8; SPEAKER_FRAME_LEN];
        match self.encoder.encode_float(&self.resampled, &mut out) {
            Ok(n) if n == SPEAKER_FRAME_LEN => {}
            Ok(n) => tracing::debug!("speaker lane: {n}-byte frame, expected {SPEAKER_FRAME_LEN}"),
            Err(e) => tracing::debug!("speaker lane: encode failed: {e}"),
        }
        out
    }
}

/// A Bluetooth pad's coils and speaker outside a stream, one `0x36` per write.
pub(super) struct CueLink {
    bus: ls2::Bus,
    address: String,
    speaker: SpeakerLane,
    payload: Vec<u8>,
    seq: u8,
    counter: u8,
}

impl CueLink {
    /// `Err` when the hub takes no calls from this app, or the pad's address no reports.
    pub(super) fn open(address: String) -> anyhow::Result<Self> {
        let mut link = Self {
            bus: ls2::Bus::open()?,
            address,
            speaker: SpeakerLane::new()?,
            payload: Vec::with_capacity(AUDIO_REPORT_LEN * 4 + 64),
            seq: 0,
            counter: 0,
        };
        link.take_pad()?;
        link.bus.drain(Duration::from_millis(100));
        if link.bus.refused() {
            anyhow::bail!("{}", ls2::REPLIES.take_failure().unwrap_or_default());
        }
        Ok(link)
    }

    /// Hands the coils over from the motors, whose rumble report mutes them, and points the pad's
    /// sound at its speaker.
    pub(super) fn take_pad(&mut self) -> anyhow::Result<()> {
        self.seq = self.seq.wrapping_add(1);
        self.send(&build_speaker_setup(self.seq))
    }

    /// The next [`SPEAKER_IN_SAMPLES`] stereo frames of both lanes, at 48 kHz.
    pub(super) fn write(&mut self, coils: &[f32], speaker: &[f32]) -> anyhow::Result<()> {
        let frame = self.speaker.encode(speaker);
        self.seq = self.seq.wrapping_add(1);
        self.counter = self.counter.wrapping_add(1);
        let state = State::default();
        let report = build_audio_report(self.seq, self.counter, &state, &coil_report(coils), &frame);
        self.send(&report)
    }

    fn send(&mut self, report: &[u8]) -> anyhow::Result<()> {
        self.bus.pump();
        if self.bus.device_unavailable() {
            anyhow::bail!("the pad is gone");
        }
        let payload = payload_for(&mut self.payload, &self.address, report)?;
        self.bus.call(SEND_DATA_URI, payload, ls2::Call::SendReport)
    }
}

/// `reportData` as a bare int array — **no `reportId` key**: the report's first byte is its id.
/// The service validates the whole object against a strict schema, so one extra property fails the
/// call outright.
///
/// Written into `buf`, reused across reports: ~94 a second on the audio lane.
pub(super) fn payload_for<'a>(buf: &'a mut Vec<u8>, address: &str, report: &[u8]) -> anyhow::Result<&'a CStr> {
    buf.clear();
    buf.extend_from_slice(b"{\"address\":\"");
    buf.extend_from_slice(address.as_bytes());
    buf.extend_from_slice(b"\",\"reportData\":[");
    for (i, b) in report.iter().enumerate() {
        let _ = if i == 0 {
            write!(buf, "{b}")
        } else {
            write!(buf, ",{b}")
        };
    }
    buf.extend_from_slice(b"]}\0");
    Ok(CStr::from_bytes_with_nul(buf)?)
}

fn send_report(buf: &mut Vec<u8>, address: &str, report: &[u8; REPORT_LEN]) -> anyhow::Result<()> {
    let payload = payload_for(buf, address, report)?;
    crate::platform::webos::luna::call(SEND_DATA_URI.to_str()?, payload.to_str()?)
}

/// The wired pad's output report: `0x02`, the same 47-byte common block the Bluetooth `0x31`
/// carries, then 15 reserved bytes — `hid-playstation`'s `DS_OUTPUT_REPORT_USB_SIZE`, the
/// counterpart of the 78 in [`REPORT_LEN`]. No CRC: the kernel addresses a wired pad directly, so
/// nothing signs for us. **The length is load-bearing.** A report cut to the common block alone is
/// short of what the descriptor declares and the pad drops it without a word — lightbar and
/// triggers simply never move, which is exactly how this was found.
const USB_REPORT_LEN: usize = 63;
/// Where the common block sits in it: straight after the report id.
const USB_COMMON: usize = 1;

fn build_usb_report(state: &State) -> [u8; USB_REPORT_LEN] {
    let mut r = [0u8; USB_REPORT_LEN];
    r[0] = 0x02;
    fill_common(&mut r[USB_COMMON..USB_COMMON + 47], state);
    r
}

/// The wired pad's routing report: sends the pad's audio out of its **speaker** rather than the
/// headphone jack it defaults to, at the one volume it honours.
///
/// The Bluetooth lane re-asserts this inside every `0x36`; a wired pad has no such carrier, so it
/// is sent once when the card opens. Without it the coils play and the speaker stays silent —
/// which looks exactly like a broken speaker lane.
pub fn build_usb_speaker_setup() -> [u8; USB_REPORT_LEN] {
    let mut r = [0u8; USB_REPORT_LEN];
    r[0] = 0x02;
    speaker_routing(&mut r[USB_COMMON..USB_COMMON + 47]);
    r
}

/// Drains queued states to a wired pad.
///
/// No throttle and no dedupe interval, unlike the Luna routes: a hidraw write is one syscall, not
/// the fork/exec that blacked out the video plane, so there is nothing here to protect the render
/// loop from. Identical states are still dropped — the pad gains nothing from being told twice.
fn usb_sender_loop(node: &crate::platform::webos::hidraw::Hidraw, mailbox: &Mailbox<State>) {
    let mut last: Option<State> = None;
    let mut failing = false;
    while let Received::State(state) = mailbox.receive(None) {
        if last == Some(state) {
            continue;
        }
        last = Some(state);
        match node.write_report(&build_usb_report(&state)) {
            Ok(()) => failing = false,
            Err(e) => {
                if !failing {
                    tracing::warn!("DualSense USB feedback failed (further errors quiet): {e:#}");
                    failing = true;
                }
            }
        }
    }
}

/// Builds one Bluetooth coil report: `frames` are 32 stereo s8 samples at 3 kHz.
///
/// Sub-packet layout per `awalol/DS5Dongle` / `egormanga/SAxense`: `[tag | 0x80][len][payload]`.
/// The `0x11` session packet carries a free-running `counter`; its other bytes are what every
/// working implementation sends and mean nothing documented.
fn build_coil_report(seq: u8, counter: u8, frames: &[[i8; 2]; COIL_REPORT_FRAMES]) -> [u8; COIL_REPORT_LEN] {
    let mut r = [0u8; COIL_REPORT_LEN];
    r[0] = 0x32;
    r[1] = (seq & 0x0F) << 4;
    r[2] = 0x11 | 0x80;
    r[3] = 7;
    r[4] = 0xFE;
    r[9] = 0xFF;
    r[10] = counter;
    r[11] = 0x12 | 0x80;
    r[12] = (COIL_REPORT_FRAMES * 2) as u8;
    for (i, [l, right]) in frames.iter().enumerate() {
        r[13 + i * 2] = *l as u8;
        r[14 + i * 2] = *right as u8;
    }
    seal(&mut r);
    r
}

/// Spacing between sends on the in-process bus ([`crate::platform::webos::ls2`]): no spawn per
/// report, so this only bounds how fast a host animating the lightbar can push reports through
/// the Bluetooth service. Well inside what the pad accepts (audio runs at 10.7 ms per report).
const BUS_SEND_INTERVAL: Duration = Duration::from_millis(16);

/// Minimum wall time between two sends.
///
/// A send is a fork/exec of `luna-send-pub` (see [`crate::platform::webos::luna`]), which copies the page
/// tables of a process holding SDL, the decoder and its frame buffers. **Unthrottled, this
/// blacked out the video plane on a real stream**: a Steam/Gamescope host animates the
/// `DualSense` lightbar continuously, which turned every animation step into a process spawn —
/// dozens per second on a 2-3 core TV. Frames kept decoding while the compositor never got to
/// present, so the panel stayed black with the frame counter climbing and nothing dropped.
///
/// 250 ms is far finer than a trigger effect meaningfully changes (weapon swaps, state
/// transitions) and caps the cost at four spawns a second in the worst case.
const MIN_SEND_INTERVAL: Duration = Duration::from_millis(250);

/// Drains queued states, sending each. Ends when the channel closes (`Feedback` dropped).
///
/// Two guards keep the spawn rate down, both necessary: identical states are dropped outright
/// (a host re-asserting the same lightbar colour costs nothing), and the remainder are spaced
/// by [`MIN_SEND_INTERVAL`]. The mailbox replaces the pending state while this thread waits.
///
/// One log per run of failures, not per send: if the Bluetooth service stops accepting (pad
/// powered off mid-session) every later update would otherwise repeat the same line for as
/// long as the game keeps changing effects.
fn sender_loop(address: &str, mailbox: &Mailbox<State>, coils: Option<Arc<Envelope>>) {
    // The tick shares a small SoC with video decode; a refusal (the jail may deny it) is harmless.
    // SAFETY: no pointers; `who` 0 names this thread.
    if unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, -10) } != 0 {
        tracing::debug!(
            "DualSense feedback: thread priority unchanged ({})",
            std::io::Error::last_os_error()
        );
    }
    // In-process bus first: one function call per report instead of a spawn. Its failure is the
    // normal state on a TV whose hub refuses the registration, and the spawn route still works
    // there — so it is logged as information and the throttle stays at the spawn-safe value.
    let bus = match ls2::Bus::open() {
        Ok(bus) => {
            tracing::info!("DualSense feedback: in-process Luna bus");
            Some(bus)
        }
        Err(e) => {
            tracing::info!("DualSense feedback: in-process Luna bus unavailable ({e:#}); using luna-send-pub");
            None
        }
    };
    // The coil lane needs the bus: ~94 reports a second is not a spawn rate. Claiming it here
    // parks the motor envelope for the session (`Envelope::own_coils`).
    let lane = match (&bus, coils) {
        (Some(_), Some(envelope)) => {
            // `pad_link` holds the link out of sniff for the whole stream; in sniff these reports
            // would reach the pad in bursts and starve its audio buffer.
            tracing::info!("DualSense audio: lanes over the Luna bus");
            envelope.own_coils();
            Some(envelope)
        }
        _ => None,
    };
    // The speaker encoder is only built once a lane exists; a failure leaves the coils alone.
    let mut speaker = lane.as_ref().and_then(|_| match SpeakerLane::new() {
        Ok(lane) => Some(lane),
        Err(e) => {
            tracing::warn!("DualSense speaker lane off: {e:#}");
            None
        }
    });
    let mut payload = Vec::with_capacity(AUDIO_REPORT_LEN * 4 + 64);
    if let (Some(bus), Some(_)) = (&bus, &speaker) {
        // Routing + volume once; every audio report re-asserts it in its state sub-packet.
        if let Ok(p) = payload_for(&mut payload, address, &build_speaker_setup(0)) {
            let _ = bus.call(SEND_DATA_URI, p, ls2::Call::SendReport);
        }
    }
    let mut speaker_pcm = [0f32; SPEAKER_IN_SAMPLES * 2];
    // `true` while the pad plays the speaker lane: cleared when it goes quiet, so the next burst
    // pre-fills again instead of starting from an empty pad buffer.
    let mut speaker_live = false;
    // Whether the lane was within its hold last tick: falling out of it empties the ring.
    let mut speaker_was_on = false;
    // Ticks still allowed to send two reports, so the pre-fill reaches the pad's FIFO.
    let mut prefill_left: usize = 0;
    // The state the audio report's sub-packet carries: the last one applied.
    let mut current: State = State::default();
    let interval = if bus.is_some() {
        BUS_SEND_INTERVAL
    } else {
        MIN_SEND_INTERVAL
    };
    let mut failing = false;
    let mut pending = Pending::new(interval);
    let mut closing = false;
    let mut sends: u32 = 0;
    // The pad expects a changing sequence number per report; low 4 bits, so it wraps freely.
    // Shared by state and coil reports: it is per link, not per report kind.
    let mut seq: u8 = 0;
    let mut next_tick = Instant::now() + COIL_TICK;
    let mut counter: u8 = 0;
    let mut frames = [[0i8; 2]; COIL_REPORT_FRAMES];
    let mut coil_sends: u32 = 0;
    loop {
        // The set has told us it has no HID write path for this pad's address. Nothing this loop can
        // build will land, so stop writing rather than spend the bus on reports that all fail.
        if bus.as_ref().is_some_and(ls2::Bus::device_unavailable) {
            tracing::info!("DualSense feedback: set has no HID write path for the pad; lane off");
            if let Some(envelope) = &lane {
                envelope.disown_coils();
            }
            break;
        }
        let now = Instant::now();
        let send_deadline = pending.deadline(now);
        if closing {
            let Some(deadline) = send_deadline else { break };
            std::thread::sleep(deadline.saturating_duration_since(now));
        } else {
            let deadline = match (send_deadline, lane.as_ref()) {
                (Some(at), Some(_)) => Some(at.min(next_tick)),
                (Some(at), None) => Some(at),
                (None, Some(_)) => Some(next_tick),
                (None, None) => None,
            };
            match mailbox.receive(deadline) {
                Received::State(state) => pending.offer(state),
                Received::Deadline => {}
                Received::Closed => closing = true,
            }
        }
        if let Some(state) = pending.take_due(Instant::now()) {
            seq = seq.wrapping_add(1);
            let report = build_report(seq, &state);
            let sent = match &bus {
                Some(bus) => payload_for(&mut payload, address, &report)
                    .and_then(|p| bus.call(SEND_DATA_URI, p, ls2::Call::SendReport)),
                None => send_report(&mut payload, address, &report),
            };
            match sent {
                Ok(()) => {
                    failing = false;
                    pending.sent(state, Instant::now());
                    current = state;
                    sends += 1;
                    // Rate visible in the log without one line per send — the symptom the
                    // spawn throttle exists for is invisible from the client's own counters.
                    if sends % 50 == 0 {
                        tracing::debug!("DualSense feedback: {sends} reports sent");
                    }
                }
                Err(e) => {
                    // Once per run of failures: a one-shot change (a trigger let go) must not be
                    // lost to one refused send, and a dead pad must not respawn senders forever.
                    if !failing {
                        pending.retry(state);
                        tracing::warn!("DualSense feedback send failed (further errors quiet): {e}");
                        failing = true;
                    }
                }
            }
            if bus.is_none() {
                std::thread::sleep(interval);
            }
        }
        if let (Some(envelope), Some(bus)) = (&lane, &bus) {
            let now = Instant::now();
            if now >= next_tick {
                let (next, skipped) = advance_tick(next_tick, now);
                next_tick = next;
                let had_coils = envelope.take_coils(&mut frames);
                let speaker_on = speaker.is_some() && envelope.speaker_active();
                if speaker_was_on && !speaker_on {
                    envelope.clear_speaker();
                }
                speaker_was_on = speaker_on;
                if !speaker_on {
                    speaker_live = false;
                    prefill_left = 0;
                }
                // Pre-fill: hold the first reports back until the ring holds SPEAKER_PREFILL
                // frames or the burst is over, then let the next few ticks send two, so the
                // surplus lands in the pad's FIFO as headroom rather than in ours.
                let mut holding = false;
                if speaker_on && !speaker_live {
                    if speaker_start_ready(
                        envelope.speaker_queued(),
                        envelope.speaker_idle_ms(),
                        SPEAKER_PREFILL * SPEAKER_IN_SAMPLES,
                    ) {
                        speaker_live = true;
                        prefill_left = SPEAKER_PREFILL - 1;
                    } else {
                        holding = true;
                    }
                }
                // Two per tick only while that pre-fill drains. Keyed on ring depth alone it never
                // stops: the host feeds exactly the pad's rate, so depth later is clock drift, not
                // backlog, and the ring's own cap is what absorbs that.
                let queued = envelope.speaker_queued();
                let base = if prefill_left > 0 && queued >= 2 * SPEAKER_IN_SAMPLES {
                    prefill_left -= 1;
                    2
                } else {
                    1
                };
                // Ticks that slipped by come back out of the ring, so a stall costs the pad's FIFO
                // nothing for the rest of the sound.
                let reports_now = if speaker_live {
                    reports_for_tick(base, skipped, queued)
                } else {
                    base
                };
                for _ in 0..if holding { 0 } else { reports_now } {
                    let audio;
                    let coil;
                    let report: &[u8] = if speaker_live {
                        let lane_enc = speaker.as_mut().expect("speaker_live implies a lane");
                        let pcm = if envelope.take_speaker(&mut speaker_pcm) {
                            &speaker_pcm
                        } else {
                            &SILENCE_PCM
                        };
                        let frame = lane_enc.encode(pcm);
                        seq = seq.wrapping_add(1);
                        counter = counter.wrapping_add(1);
                        audio = build_audio_report(seq, counter, &current, &frames, &frame);
                        &audio
                    } else if had_coils || envelope.active() {
                        // Keep the cadence through the hold window after the last frame — zeros, so
                        // the pad's buffer runs out cleanly rather than looping its tail.
                        seq = seq.wrapping_add(1);
                        counter = counter.wrapping_add(1);
                        coil = build_coil_report(seq, counter, &frames);
                        &coil
                    } else {
                        break;
                    };
                    let sent = payload_for(&mut payload, address, report)
                        .and_then(|p| bus.call(SEND_DATA_URI, p, ls2::Call::SendReport));
                    if let Err(e) = sent {
                        if !failing {
                            tracing::warn!("DualSense audio send failed (further errors quiet): {e}");
                            failing = true;
                        }
                    } else {
                        coil_sends += 1;
                        if coil_sends % 940 == 0 {
                            tracing::debug!(
                                "DualSense audio: {coil_sends} reports ({} speaker)",
                                if speaker_live { "with" } else { "no" }
                            );
                        }
                    }
                    frames = [[0; 2]; COIL_REPORT_FRAMES];
                }
            }
        }
        if let Some(bus) = &bus {
            bus.pump();
            // A refused reply is asynchronous: surface the first one per run of failures.
            if let Some(text) = ls2::REPLIES.take_failure() {
                tracing::warn!("DualSense feedback: Bluetooth service refused a report: {text}");
            }
        }
    }
    if let (Some(bus), Some(_)) = (&bus, &lane) {
        // Wait out the replies HERE. This loop is the last thing that can report them, and
        // `REPLIES` is process-wide, so a refusal left undispatched surfaces inside the NEXT
        // session and reads as its fault. A reply on this bus has measured 1.4-2.4 ms, so 100 ms
        // is many times over.
        bus.drain(Duration::from_millis(100));
        if let Some(text) = ls2::REPLIES.take_failure() {
            tracing::warn!("DualSense feedback: Bluetooth service refused a report: {text}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::webos::gamepad::{DUALSENSE, SWITCH_PRO};

    /// The seal is what the pad checks before it plays anything, and a wrong one is invisible:
    /// the Bluetooth service still answers `returnValue:true` for every dropped report.
    #[test]
    fn crc_matches_the_standard_check_value() {
        assert_eq!(crc32_le(*b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn an_audio_report_carries_its_sub_packets_where_the_pad_looks() {
        let coils = [[7i8, -7]; COIL_REPORT_FRAMES];
        let speaker = [0x5Au8; SPEAKER_FRAME_LEN];
        let r = build_audio_report(3, 9, &State::default(), &coils, &speaker);

        assert_eq!((r[0], r[1]), (0x36, 0x30));
        assert_eq!((r[2], r[3], r[4], r[10]), (0x91, 7, 0xFE, 9));
        assert!(r[5..10].iter().all(|&b| b == AUDIO_CONFIG));
        assert_eq!((r[11], r[12]), (0x90, 63));
        assert_eq!((r[76], r[77]), (0x92, 64));
        assert_eq!((r[78], r[79]), (7, 249));
        assert_eq!((r[142], r[143]), (0x93, SPEAKER_FRAME_LEN as u8));
        assert_eq!(&r[144..344], &speaker[..]);

        // Routing and volume ride EVERY report: the pad drops back to the jack otherwise.
        assert_eq!(r[13] & 0xA0, 0xA0);
        assert_eq!(r[14] & 0x80, 0x80);
        assert_eq!((r[18], r[20], r[50]), (SPEAKER_VOLUME, 0x30, 0x02));

        // One pass over the 0xA2 seed and every byte before the seal.
        let want = crc32_le(std::iter::once(0xA2).chain(r[..394].iter().copied()));
        assert_eq!(u32::from_le_bytes(r[394..].try_into().unwrap()), want);
    }

    #[test]
    fn a_coil_report_seals_the_same_way() {
        let frames = [[1i8, -1]; COIL_REPORT_FRAMES];
        let r = build_coil_report(1, 2, &frames);

        assert_eq!((r[0], r[1]), (0x32, 0x10));
        assert_eq!((r[2], r[3], r[4], r[9], r[10]), (0x91, 7, 0xFE, 0xFF, 2));
        assert_eq!((r[11], r[12], r[13], r[14]), (0x92, 64, 1, 255));

        let want = crc32_le(std::iter::once(0xA2).chain(r[..138].iter().copied()));
        assert_eq!(u32::from_le_bytes(r[138..].try_into().unwrap()), want);
    }

    /// The ratio IS the pad's clock: 512 in, 480 out per report. Endpoints pin the step.
    #[test]
    fn the_resample_spans_the_whole_input() {
        let mut pcm = [0f32; SPEAKER_IN_SAMPLES * 2];
        for i in 0..SPEAKER_IN_SAMPLES {
            pcm[i * 2] = i as f32;
            pcm[i * 2 + 1] = -(i as f32);
        }
        let mut out = vec![0f32; SPEAKER_OUT_SAMPLES * 2];
        resample_frame(&pcm, &mut out);

        let last = (SPEAKER_OUT_SAMPLES - 1) * 2;
        let end = (SPEAKER_IN_SAMPLES - 1) as f32;
        assert!(out[0].abs() < 1e-3 && out[1].abs() < 1e-3);
        assert!((out[last] - end).abs() < 1e-3);
        assert!((out[last + 1] + end).abs() < 1e-3);
    }

    fn address_in(devices: &str) -> Option<String> {
        pad_address(DUALSENSE, devices)
    }

    fn pad_address(pad: Pad, devices: &str) -> Option<String> {
        pad_blocks(pad, devices).find_map(bluetooth_address)
    }

    /// A wired pad publishes the same `Uniq` as a paired one, so only `I: Bus=` tells them apart.
    /// Getting this wrong claims the coils for a transport that cannot carry them, and the pad
    /// ends up with no vibration at all: the lane is dead and the motors were handed to it.
    #[test]
    fn only_a_bluetooth_pad_has_an_address() {
        const USB: &str = "I: Bus=0003 Vendor=054c\nN: Name=\"Sony Interactive Entertainment DualSense Wireless Controller\"\nU: Uniq=14:3a:9a:1f:d1:64\n";
        const BT: &str =
            "I: Bus=0005 Vendor=054c\nN: Name=\"DualSense Wireless Controller\"\nU: Uniq=AA:BB:CC:DD:EE:FF\n";

        assert_eq!(address_in(USB), None, "a wired pad is not on the Bluetooth service");
        assert_eq!(address_in(BT), Some("aa:bb:cc:dd:ee:ff".into()));
        // Both attached: the paired one is the only one the bus can reach.
        assert_eq!(address_in(&format!("{USB}\n{BT}")), Some("aa:bb:cc:dd:ee:ff".into()));
    }

    /// A pad is often not named `DualSense` at all — the kernel takes that name from the product
    /// string, which the pad reports as a plain "Wireless Controller". So the ids have to be
    /// enough on their own.
    #[test]
    fn a_pad_is_matched_by_its_ids_whatever_it_is_called() {
        const PLAIN: &str =
            "I: Bus=0005 Vendor=054c Product=0ce6 Version=8100\nN: Name=\"Wireless Controller\"\nU: Uniq=AA:BB:CC:DD:EE:FF\n";
        const EDGE: &str = "I: Bus=0005 Vendor=054c Product=0df2 Version=8100\nN: Name=\"Wireless Controller\"\nU: Uniq=11:22:33:44:55:66\n";
        const OTHER: &str = "I: Bus=0005 Vendor=045e Product=0b13 Version=0513\nN: Name=\"Xbox Wireless Controller\"\nU: Uniq=99:88:77:66:55:44\n";

        assert_eq!(address_in(PLAIN), Some("aa:bb:cc:dd:ee:ff".into()));
        assert_eq!(address_in(EDGE), Some("11:22:33:44:55:66".into()));
        assert_eq!(address_in(OTHER), None, "another vendor's pad is not a DualSense");
    }

    /// A Switch Pro is found by its ids alone: a pad that only calls itself one is not it.
    #[test]
    fn a_switch_pro_is_matched_by_its_ids_only() {
        const PRO: &str = "I: Bus=0005 Vendor=057e Product=2009 Version=8001\nN: Name=\"Pro Controller\"\nU: Uniq=98:B6:E9:01:02:03\n";
        const LOOKALIKE: &str = "I: Bus=0005 Vendor=2dc8 Product=6003 Version=0001\nN: Name=\"Pro Controller\"\nU: Uniq=E4:17:D8:01:02:03\n";

        assert_eq!(pad_address(SWITCH_PRO, PRO), Some("98:b6:e9:01:02:03".into()));
        assert_eq!(pad_address(SWITCH_PRO, LOOKALIKE), None);
        assert_eq!(address_in(PRO), None, "a Switch Pro is not a DualSense");
    }

    /// The overfeed that broke speech up: a tick that overran used to fire again immediately.
    #[test]
    fn an_overrun_tick_lands_in_the_future_on_the_pads_phase() {
        let tick = Instant::now();
        let now = tick + COIL_TICK * 5 + Duration::from_micros(300);
        let (next, skipped) = advance_tick(tick, now);

        assert!(next > now);
        let steps = (next - tick).as_nanos() / COIL_TICK.as_nanos();
        assert_eq!(steps, 6);
        assert_eq!(next - tick, COIL_TICK * 6);
        assert_eq!(skipped, 5, "the tick itself is served, the five after it slipped by");
    }

    #[test]
    fn an_on_time_tick_skips_nothing() {
        let tick = Instant::now();
        assert_eq!(advance_tick(tick, tick).1, 0);
        assert_eq!(advance_tick(tick, tick + Duration::from_micros(300)).1, 0);
        assert_eq!(
            advance_tick(tick, tick + COIL_TICK).1,
            1,
            "a whole tick late is one skipped"
        );
    }

    #[test]
    fn a_catch_up_is_real_audio_and_at_most_two() {
        let ring = |reports: usize| reports * SPEAKER_IN_SAMPLES;
        assert_eq!(reports_for_tick(1, 0, ring(9)), 1, "nothing skipped, nothing repaid");
        assert_eq!(reports_for_tick(1, 1, ring(9)), 2);
        assert_eq!(
            reports_for_tick(1, 7, ring(9)),
            3,
            "two at most, however long the stall"
        );
        assert_eq!(
            reports_for_tick(1, 2, ring(2)),
            2,
            "the second extra has no audio behind it"
        );
        assert_eq!(reports_for_tick(1, 2, ring(1)), 1, "a lone report is the tick's own");
        assert_eq!(reports_for_tick(1, 1, ring(0)), 1);
        assert_eq!(
            reports_for_tick(2, 2, ring(3)),
            3,
            "pre-fill's second report counts first"
        );
    }
}
