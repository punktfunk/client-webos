//! The wired `DualSense`'s own audio card: the `0xD1` lanes without the Bluetooth machinery.
//!
//! A USB pad is a UAC1 device, and the TV's kernel enumerates it — interface 1 alt 1, isochronous
//! OUT, **4 channels S16LE at 48 kHz**, one packet per millisecond (verified on a G5, webOS 10.3).
//! The four channels are the pad's real hardware layout: ch0/ch1 are the headphone pair, of which
//! ch1 is also the internal speaker, and ch2/ch3 are the two voice coils.
//!
//! So a wired pad needs none of what [`super::dualsense`]'s Bluetooth lane is made of: no `0x36`
//! framing, no CRC, no sniff, no Luna, and **no Opus re-encode** — the host's frames decode
//! straight into the interleaved PCM the card takes. `snd_pcm_writei` blocks until the card
//! accepts, so it paces the stream and there is no tick to keep honest.
//!
//! `libasound.so.2` is on the device but `PulseAudio` mints no sink for this card, so it is opened
//! directly and resolved at runtime like every other vendor library here (see [`super::dl`]).

use std::ffi::{c_char, c_int, c_ulong, c_void, CStr, CString};
use std::sync::OnceLock;

use anyhow::{bail, Context, Result};

use super::dl;
use crate::services::pcm_write::{self, WriteError};
use crate::session::pad_audio::speaker_start_ready;
use std::sync::atomic::{AtomicBool, Ordering};

const ASOUND_LIB: &CStr = c"libasound.so.2";

/// `SND_PCM_STREAM_PLAYBACK`.
const STREAM_PLAYBACK: c_int = 0;
/// `SND_PCM_FORMAT_S16_LE`.
const FORMAT_S16_LE: c_int = 2;
/// `SND_PCM_ACCESS_RW_INTERLEAVED`.
const ACCESS_RW_INTERLEAVED: c_int = 3;

/// The card's fixed shape — not negotiable, it is what the pad's UAC descriptor declares.
pub const CHANNELS: usize = 4;
const RATE: u32 = 48_000;

/// Buffer the card is asked to hold. The pad takes a packet every millisecond, so this is latency
/// the user feels in their hands: enough to ride scheduling on a 2-3 core TV, far short of the
/// ~107 ms pre-fill the Bluetooth lane needs to survive its link.
const LATENCY_US: u32 = 30_000;

type Pcm = *mut c_void;

struct Fns {
    open: unsafe extern "C" fn(*mut Pcm, *const c_char, c_int, c_int) -> c_int,
    set_params: unsafe extern "C" fn(Pcm, c_int, c_int, u32, u32, c_int, u32) -> c_int,
    writei: unsafe extern "C" fn(Pcm, *const c_void, c_ulong) -> isize,
    prepare: unsafe extern "C" fn(Pcm) -> c_int,
    close: unsafe extern "C" fn(Pcm) -> c_int,
    strerror: unsafe extern "C" fn(c_int) -> *const c_char,
}

fn fns() -> Result<&'static Fns> {
    static FNS: OnceLock<std::result::Result<Fns, String>> = OnceLock::new();
    dl::cached(&FNS, ASOUND_LIB, |lib| {
        Ok(Fns {
            open: lib.sym(c"snd_pcm_open")?,
            set_params: lib.sym(c"snd_pcm_set_params")?,
            writei: lib.sym(c"snd_pcm_writei")?,
            prepare: lib.sym(c"snd_pcm_prepare")?,
            close: lib.sym(c"snd_pcm_close")?,
            strerror: lib.sym(c"snd_strerror")?,
        })
    })
}

/// ALSA's own text for a negative return code.
fn describe(fns: &Fns, rc: c_int) -> String {
    // SAFETY: `snd_strerror` returns a static NUL-terminated string for any input.
    let msg = unsafe { (fns.strerror)(rc) };
    if msg.is_null() {
        return format!("error {rc}");
    }
    // SAFETY: non-null and NUL-terminated, owned by the library.
    unsafe { CStr::from_ptr(msg) }.to_string_lossy().into_owned()
}

/// The ALSA card index of the `DualSense` at USB path `usb_path` (`Hidraw::usb_path`).
///
/// `/proc/asound/cards` rather than a sysfs walk, because the jail has no `/sys/class/sound`. Each
/// card is two lines and the index leads the first; the pad is matched on its description rather
/// than on the card id, which is the generic string `Controller`. USB audio names the device as
/// `… at <usb_path>, <speed>`, the same path hid builds the pad's `phys` from, so several wired
/// pads each find their own card. With no path to match on, only a lone card is unambiguous.
pub fn find_card(usb_path: Option<&str>) -> Option<u32> {
    let text = std::fs::read_to_string("/proc/asound/cards").ok()?;
    card_in(&text, usb_path)
}

fn card_in(cards: &str, usb_path: Option<&str>) -> Option<u32> {
    let is_dualsense = |line: &str| line.to_ascii_lowercase().contains("dualsense");
    let needle = usb_path.map(|path| format!(" at {path},"));
    let mut lines = cards.lines();
    let mut found = Vec::new();
    while let Some(head) = lines.next() {
        let detail = lines.next().unwrap_or_default();
        if !is_dualsense(head) && !is_dualsense(detail) {
            continue;
        }
        if let Some(index) = head.split_whitespace().next().and_then(|i| i.parse().ok()) {
            found.push((index, detail));
        }
    }
    match (needle, usb_path) {
        (Some(needle), Some(path)) => found
            .iter()
            .find(|(_, detail)| detail.contains(&needle))
            .map(|(index, _)| *index)
            .or_else(|| truncated_match(&found, path)),
        _ => (found.len() == 1).then(|| found[0].0),
    }
}

/// The match for a card whose long name ALSA cut at its 80 bytes: `… at <usb_path>, <speed>`
/// loses its tail behind a host controller with a long name, keeping neither the whole path nor
/// the comma the exact match wants. A cut line still names a prefix of the path; it counts when
/// exactly one card's prefix fits, so two pads on one controller stay apart.
fn truncated_match(found: &[(u32, &str)], path: &str) -> Option<u32> {
    let mut fits = found.iter().filter(|(_, detail)| {
        let detail = detail.trim_end();
        match detail.rsplit_once(" at ") {
            Some((_, tail)) => !tail.contains(',') && tail.len() >= 3 && path.starts_with(tail),
            None => false,
        }
    });
    let first = fits.next()?;
    fits.next().is_none().then_some(first.0)
}

/// An open playback stream on a wired pad's audio card.
pub struct PadSink {
    pcm: Pcm,
    fns: &'static Fns,
    /// The card index claimed, for the log line — indices move across replug.
    pub card: u32,
}

impl PadSink {
    /// Opens playback on `card` (see [`find_card`]); `Err` when libasound, the device or its params
    /// refuse.
    ///
    /// Deliberately not `Send`: the raw handle belongs to whichever thread writes it, so it is
    /// opened there rather than handed over.
    pub fn open(card: u32) -> Result<Self> {
        let fns = fns().context("libasound")?;
        let name = CString::new(format!("hw:{card},0"))?;
        let mut pcm: Pcm = std::ptr::null_mut();
        // SAFETY: `name` is NUL-terminated and outlives the call; `pcm` is a live local.
        let rc = unsafe { (fns.open)(&raw mut pcm, name.as_ptr(), STREAM_PLAYBACK, 0) };
        if rc < 0 || pcm.is_null() {
            bail!("snd_pcm_open(hw:{card},0): {}", describe(fns, rc));
        }
        let sink = Self { pcm, fns, card };
        // SAFETY: `pcm` is the handle just opened, live until this value is dropped.
        let rc = unsafe {
            (fns.set_params)(
                sink.pcm,
                FORMAT_S16_LE,
                ACCESS_RW_INTERLEAVED,
                CHANNELS as u32,
                RATE,
                1,
                LATENCY_US,
            )
        };
        if rc < 0 {
            bail!("snd_pcm_set_params: {}", describe(fns, rc));
        }
        Ok(sink)
    }

    /// The device remains the clock; only recoverable failures introduce a bounded wait.
    pub fn write(&self, interleaved: &[i16], stop: &AtomicBool) -> Result<()> {
        let result = pcm_write::write_all(
            interleaved,
            CHANNELS,
            |tail| {
                // SAFETY: tail is whole frames, ready for writei.
                let n =
                    unsafe { (self.fns.writei)(self.pcm, tail.as_ptr().cast(), (tail.len() / CHANNELS) as c_ulong) };
                if n >= 0 {
                    Ok(n as usize)
                } else {
                    Err(match -(n as c_int) {
                        libc::EINTR => WriteError::Interrupted,
                        libc::EAGAIN => WriteError::WouldBlock,
                        libc::EPIPE => WriteError::Underrun,
                        _ => WriteError::Device(n as c_int),
                    })
                }
            },
            || {
                // SAFETY: the handle is live; prepare recovers an underrun.
                let rc = unsafe { (self.fns.prepare)(self.pcm) };
                if rc < 0 {
                    Err(WriteError::Device(rc))
                } else {
                    Ok(())
                }
            },
            || stop.load(Ordering::Relaxed),
            std::thread::sleep,
        );
        match result {
            Ok(()) | Err(WriteError::Stopped) => Ok(()),
            Err(WriteError::Device(rc)) => bail!("snd_pcm_writei: {}", describe(self.fns, rc)),
            Err(e) => bail!("USB PCM write stopped: {e:?}"),
        }
    }
}

impl Drop for PadSink {
    fn drop(&mut self) {
        // SAFETY: `pcm` came from `snd_pcm_open` and is closed exactly once.
        unsafe { (self.fns.close)(self.pcm) };
    }
}

/// Frames per write: 5 ms. Short enough that a lane starting mid-chunk is not audibly late,
/// long enough that the write rate is nowhere near the pad's per-millisecond packet rate.
pub const CHUNK_FRAMES: usize = 240;

/// Stereo samples the speaker ring holds before a burst plays: 20 ms, two host frames of cushion
/// so the ring does not run dry between arrivals. A shorter burst starts once the lane is quiet.
const SPEAKER_START_SAMPLES: usize = 960;

/// Spawns the writer for a wired pad's `0xD1` lanes, or `None` when the card cannot be opened.
///
/// `snd_pcm_writei` blocks until the card takes the chunk, so it is the clock: there is no tick to
/// keep on the pad's phase and nothing to overfeed, which is the whole difficulty of the Bluetooth
/// lane gone. Silence is written when both lanes are quiet rather than stopping, so the stream
/// never has to restart mid-effect.
pub fn spawn(
    envelope: std::sync::Arc<crate::session::pad_audio::Envelope>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    // The pad's own card (`find_card`), and its hidraw node so the routing report reaches this pad.
    card: u32,
    node: String,
    // Raised once the card's open has been tried, either way: the capture side waits for it.
    settled: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Option<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("pad-usb-audio".into())
        .spawn(move || {
            let node = super::hidraw::Hidraw::open_wired(&node, super::gamepad::DUALSENSE);
            let opened = PadSink::open(card);
            settled.store(true, std::sync::atomic::Ordering::Release);
            let sink = match opened {
                Ok(sink) => {
                    tracing::info!("pad audio: wired lanes on the pad's own card (hw:{},0)", sink.card);
                    sink
                }
                Err(e) => {
                    tracing::warn!("pad audio: wired card unavailable ({e:#}); coils stay on the motors");
                    return;
                }
            };
            // Claimed only once the card is actually open: a failed open must leave the motor
            // envelope holding the coils rather than park it for a lane that never plays.
            let _ownership = UsbOwnership::claim(&envelope);
            // Route the pad's audio to its speaker. Its own handle rather than the feedback
            // thread's: routing belongs to whoever plays the lane, and the pad may have no
            // feedback sender at all (a host that sends no effects still sends audio).
            match node {
                Some(node) => {
                    if let Err(e) = node.write_report(&super::dualsense::build_usb_speaker_setup()) {
                        tracing::warn!("pad audio: speaker routing not set ({e:#}); expect the jack, not the speaker");
                    }
                }
                None => tracing::warn!("pad audio: no hidraw node to route the speaker with"),
            }

            let mut speaker = vec![0f32; CHUNK_FRAMES * 2];
            let mut coils = vec![0f32; CHUNK_FRAMES * 2];
            let mut out = vec![0i16; CHUNK_FRAMES * CHANNELS];
            // The speaker plays from a primed ring: a burst waits for its cushion, an empty ring
            // re-arms the wait. The coil lane zero-fills a shortfall, which is right for haptics.
            let mut speaker_live = false;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                let queued = envelope.speaker_queued();
                speaker_live = queued > 0
                    && (speaker_live || speaker_start_ready(queued, envelope.speaker_idle_ms(), SPEAKER_START_SAMPLES));
                if speaker_live {
                    envelope.take_speaker_pcm(&mut speaker);
                } else {
                    speaker.fill(0.0);
                }
                envelope.take_coils_pcm(&mut coils);
                interleave(&speaker, &coils, &mut out);
                if let Err(e) = sink.write(&out, &stop) {
                    tracing::warn!("pad audio: wired lane stopped; coils return to the motors: {e:#}");
                    break;
                }
            }
        })
        .ok()
}

/// Two stereo lanes in the pad's own channel layout: ch0/ch1 are the headphone pair, ch1 doubling
/// as the internal speaker; ch2/ch3 are the coils.
pub fn interleave(speaker: &[f32], coils: &[f32], out: &mut [i16]) {
    let q = |v: f32| (v.clamp(-1.0, 1.0) * 32767.0) as i16;
    for (i, frame) in out.chunks_exact_mut(CHANNELS).enumerate() {
        frame[0] = q(speaker[i * 2]);
        frame[1] = q(speaker[i * 2 + 1]);
        frame[2] = q(coils[i * 2]);
        frame[3] = q(coils[i * 2 + 1]);
    }
}

/// The wired lane's claim on the coils, for exactly as long as the lane can play them. Claim and
/// release are one type's job: an early exit that left the claim standing would mute the motors
/// for the rest of the session.
struct UsbOwnership<'a>(&'a crate::session::pad_audio::Envelope);

impl<'a> UsbOwnership<'a> {
    fn claim(envelope: &'a crate::session::pad_audio::Envelope) -> Self {
        envelope.own_usb();
        Self(envelope)
    }
}

impl Drop for UsbOwnership<'_> {
    fn drop(&mut self) {
        self.0.release_usb();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two wired pads: each must find its own card by USB path, never the first one listed.
    #[test]
    fn a_pad_finds_its_own_card() {
        const CARDS: &str = " 0 [Controller     ]: USB-Audio - DualSense Wireless Controller
                      Sony Interactive Entertainment DualSense Wireless Controller at usb-xhci-hcd.1.auto-1, high speed
 1 [Controller_1   ]: USB-Audio - DualSense Wireless Controller
                      Sony Interactive Entertainment DualSense Wireless Controller at usb-xhci-hcd.1.auto-2, high speed
";
        assert_eq!(card_in(CARDS, Some("usb-xhci-hcd.1.auto-2")), Some(1));
        assert_eq!(card_in(CARDS, Some("usb-xhci-hcd.1.auto-1")), Some(0));
        assert_eq!(card_in(CARDS, Some("usb-xhci-hcd.1.auto-3")), None);
        assert_eq!(card_in(CARDS, None), None, "two cards and no path is ambiguous");
    }

    #[test]
    fn a_long_name_cut_at_80_bytes_still_matches() {
        // The host controller's name pushes the path past ALSA's 80 bytes.
        const CUT: &str = " 0 [lg115x    ]: lg115x - lg115x
 1 [LGSIC     ]: LGSIC - LGSIC
 2 [Controller]: USB-Audio - DualSense Wireless Controller
                 Sony Interactive Entertainment DualSense Wireless Controller at usb-generic-ehc
";
        // Two pads cut to the same prefix: no guess.
        const TWO: &str = " 0 [Controller]: USB-Audio - DualSense Wireless Controller
                 Sony Interactive Entertainment DualSense Wireless Controller at usb-generic-ehc
 1 [Controller_1]: USB-Audio - DualSense Wireless Controller
                 Sony Interactive Entertainment DualSense Wireless Controller at usb-generic-ehc
";
        assert_eq!(card_in(CUT, Some("usb-generic-ehci.0-1")), Some(2));
        assert_eq!(
            card_in(CUT, Some("usb-xhci-hcd.1.auto-1")),
            None,
            "a different controller is not this card"
        );
        assert_eq!(card_in(TWO, Some("usb-generic-ehci.0-1")), None);
    }
}
