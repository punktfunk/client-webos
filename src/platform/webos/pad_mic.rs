//! A wired `DualSense`'s microphone, captured off its own audio card and sent on the mic uplink.
//!
//! The pad's UAC card has a capture side next to the playback one [`super::usb_audio`] writes: a
//! stereo mic pair on a pad itself, mono on some adapters that present one. `PulseAudio` mints no
//! source for it, so it is opened directly, like the playback side. Started only while the TV's
//! own `webos.pad_mic` setting is on.
//!
//! One pad feeds the uplink at a time: the host decodes a single mono stream, and two encoders
//! with their own `seq` would interleave into noise.
//!
//! No frame goes out unless the pad itself reports its mic live ([`Mute`]), the host grants the
//! mic, and the app has focus.

use std::ffi::{c_char, c_int, c_ulong, c_void, CStr, CString};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use punktfunk_core::audio::mic::{MicEncoder, FRAME_SAMPLES};
use punktfunk_core::client::NativeClient;
use punktfunk_core::quic::GRANT_MIC;

use super::hidraw::Hidraw;
use super::{dl, gamepad};

const ASOUND_LIB: &CStr = c"libasound.so.2";

/// `SND_PCM_STREAM_CAPTURE`.
const STREAM_CAPTURE: c_int = 1;
/// `SND_PCM_FORMAT_S16_LE`.
const FORMAT_S16_LE: c_int = 2;
/// `SND_PCM_ACCESS_RW_INTERLEAVED`.
const ACCESS_RW_INTERLEAVED: c_int = 3;
const RATE: u32 = 48_000;
/// What the card is asked to buffer: a mic frame's worth twice over, so a late read does not
/// overrun, and short enough that the voice is not noticeably behind.
const LATENCY_US: u32 = 20_000;

/// USB input report `0x01`, report id included: the mute button's byte and bit, and the status
/// byte whose bit 2 says the pad's mic is muted.
const INPUT_REPORT_ID: u8 = 0x01;
const MUTE_BUTTON_AT: usize = 10;
const MUTE_BUTTON_BIT: u8 = 0x04;
const MIC_MUTED_AT: usize = 54;
const MIC_MUTED_BIT: u8 = 0x04;

/// USB output report `0x02`, laid out as `dualsense::build_usb_report`'s common block: the second
/// valid-flag byte, the mute LED and the power-save byte whose bit 4 mutes the mic in hardware.
const OUTPUT_REPORT_LEN: usize = 63;
const OUT_VALID_FLAG1: usize = 2;
const FLAG1_MUTE_LED: u8 = 0x01;
const FLAG1_POWER_SAVE: u8 = 0x02;
const OUT_MUTE_LED: usize = 9;
const OUT_POWER_SAVE: usize = 10;
const POWER_SAVE_MIC_MUTE: u8 = 0x10;

/// The longest the capture side waits for the playback side's open — see [`spawn`].
const PLAYBACK_WAIT: Duration = Duration::from_secs(1);

/// Whether a pad already feeds the uplink this session.
static TAKEN: AtomicBool = AtomicBool::new(false);

type Pcm = *mut c_void;

struct Fns {
    open: unsafe extern "C" fn(*mut Pcm, *const c_char, c_int, c_int) -> c_int,
    set_params: unsafe extern "C" fn(Pcm, c_int, c_int, u32, u32, c_int, u32) -> c_int,
    readi: unsafe extern "C" fn(Pcm, *mut c_void, c_ulong) -> isize,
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
            readi: lib.sym(c"snd_pcm_readi")?,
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

/// An open capture stream on a pad's card.
struct PadSource {
    pcm: Pcm,
    fns: &'static Fns,
    channels: usize,
    name: String,
}

impl PadSource {
    /// The first device shape the card accepts: mono through ALSA's converting `plughw` (which
    /// downmixes a real pad's stereo pair), then the raw device as mono (an adapter's) or stereo.
    fn open(card: u32) -> Result<Self> {
        let fns = fns().context("libasound")?;
        let mut last = String::new();
        for (device, channels) in [("plughw", 1), ("hw", 1), ("hw", 2)] {
            let name = format!("{device}:{card},0");
            match Self::try_open(fns, &name, channels) {
                Ok(source) => return Ok(source),
                Err(e) => last = format!("{e:#}"),
            }
        }
        bail!("no capture shape accepted on card {card}: {last}")
    }

    fn try_open(fns: &'static Fns, name: &str, channels: usize) -> Result<Self> {
        let c_name = CString::new(name)?;
        let mut pcm: Pcm = std::ptr::null_mut();
        // SAFETY: `c_name` is NUL-terminated and outlives the call; `pcm` is a live local.
        let rc = unsafe { (fns.open)(&raw mut pcm, c_name.as_ptr(), STREAM_CAPTURE, 0) };
        if rc < 0 || pcm.is_null() {
            bail!("snd_pcm_open({name}): {}", describe(fns, rc));
        }
        let source = Self {
            pcm,
            fns,
            channels,
            name: name.to_string(),
        };
        // SAFETY: `pcm` is the handle just opened, live until `source` is dropped.
        let rc = unsafe {
            (fns.set_params)(
                source.pcm,
                FORMAT_S16_LE,
                ACCESS_RW_INTERLEAVED,
                channels as u32,
                RATE,
                1,
                LATENCY_US,
            )
        };
        if rc < 0 {
            bail!("snd_pcm_set_params({name}, {channels} ch): {}", describe(fns, rc));
        }
        Ok(source)
    }

    /// Reads whole frames into `buf` (interleaved), returning how many frames arrived. An
    /// overrun is recovered here and reads as zero frames.
    fn read(&self, buf: &mut [i16]) -> Result<usize> {
        let frames = buf.len() / self.channels;
        // SAFETY: `buf` holds `frames` whole interleaved frames; the handle is live.
        let n = unsafe { (self.fns.readi)(self.pcm, buf.as_mut_ptr().cast(), frames as c_ulong) };
        if let Ok(n) = usize::try_from(n) {
            return Ok(n);
        }
        let rc = n as c_int;
        match -rc {
            libc::EINTR | libc::EAGAIN => Ok(0),
            libc::EPIPE => {
                // SAFETY: the handle is live; prepare restarts a stream after an overrun.
                let rc = unsafe { (self.fns.prepare)(self.pcm) };
                if rc < 0 {
                    bail!("snd_pcm_prepare: {}", describe(self.fns, rc));
                }
                Ok(0)
            }
            _ => bail!("snd_pcm_readi: {}", describe(self.fns, rc)),
        }
    }
}

impl Drop for PadSource {
    fn drop(&mut self) {
        // SAFETY: `pcm` came from `snd_pcm_open` and is closed exactly once.
        unsafe { (self.fns.close)(self.pcm) };
    }
}

/// Folds interleaved `channels`-wide frames to mono floats.
fn to_mono(interleaved: &[i16], channels: usize) -> impl Iterator<Item = f32> + '_ {
    interleaved.chunks_exact(channels).map(move |frame| {
        let sum: i32 = frame.iter().map(|&s| i32::from(s)).sum();
        sum as f32 / (channels as f32 * 32768.0)
    })
}

/// How long the pad gets to answer a press of its mute button before this asks for the change.
/// Where `hid-playstation` drives the pad, the kernel answers within a few reports.
const PRESS_SETTLE: Duration = Duration::from_millis(100);

/// The pad's mic state from its input reports, and the press of its mute button still unanswered.
///
/// The kernel may or may not act on the button, and a second toggle would undo the first. So a
/// press only sets what the pad should report next, and [`Self::due`] asks for it if the pad has
/// not got there by itself.
#[derive(Default)]
struct Mute {
    button: bool,
    /// The pad's own state, from its latest report; `None` until one arrives.
    muted: Option<bool>,
    press: Option<Press>,
}

struct Press {
    /// What the press asks for.
    mute: bool,
    at: Instant,
    asked: bool,
}

impl Mute {
    fn observe(&mut self, state: &MuteState, now: Instant) {
        if state.held && !self.button && self.muted.is_some() {
            self.press = Some(Press {
                mute: !self.holds(),
                at: now,
                asked: false,
            });
        }
        self.button = state.held;
        self.muted = Some(state.muted);
        self.press = self.press.take().filter(|press| press.mute != state.muted);
    }

    /// The state to ask the pad for, once per press.
    fn due(&mut self, now: Instant) -> Option<bool> {
        let press = self.press.as_mut()?;
        if press.asked || now.duration_since(press.at) < PRESS_SETTLE {
            return None;
        }
        press.asked = true;
        Some(press.mute)
    }

    /// Whether frames must be held back: muted, not yet known, or a press to mute not yet
    /// confirmed by the pad.
    fn holds(&self) -> bool {
        self.muted != Some(false) || self.press.as_ref().is_some_and(|press| press.mute)
    }
}

/// Reads every report queued on the pad's `node` into `mute` and answers a press that is due.
fn follow(node: &Hidraw, mute: &mut Mute) {
    let mut buf = [0u8; 64];
    loop {
        match node.read_report(&mut buf) {
            Ok(Some(len)) => {
                if let Some(state) = mute_state(&buf[..len]) {
                    mute.observe(&state, Instant::now());
                }
            }
            Ok(None) => break,
            // The pad's state is unknown again, which holds the mic.
            Err(_) => {
                *mute = Mute::default();
                return;
            }
        }
    }
    if let Some(muted) = mute.due(Instant::now()) {
        if let Err(e) = node.write_report(&mute_report(muted)) {
            tracing::debug!("pad mic: mute report not written: {e:#}");
        }
    }
}

/// What a USB input report says of the mute button and the pad's mic.
#[derive(Debug, PartialEq, Eq)]
struct MuteState {
    held: bool,
    muted: bool,
}

/// The mute button and mic state in a USB input report, or `None` for any other report.
fn mute_state(report: &[u8]) -> Option<MuteState> {
    (report.len() > MIC_MUTED_AT && report[0] == INPUT_REPORT_ID).then(|| MuteState {
        held: report[MUTE_BUTTON_AT] & MUTE_BUTTON_BIT != 0,
        muted: report[MIC_MUTED_AT] & MIC_MUTED_BIT != 0,
    })
}

/// The output report that sets only the mute LED and the hardware mic mute.
fn mute_report(muted: bool) -> [u8; OUTPUT_REPORT_LEN] {
    let mut r = [0u8; OUTPUT_REPORT_LEN];
    r[0] = 0x02;
    r[OUT_VALID_FLAG1] = FLAG1_MUTE_LED | FLAG1_POWER_SAVE;
    r[OUT_MUTE_LED] = u8::from(muted);
    r[OUT_POWER_SAVE] = if muted { POWER_SAVE_MIC_MUTE } else { 0 };
    r
}

/// Releases the uplink when the capture thread ends, whichever way it ends.
struct Claim;

impl Claim {
    /// Waits for the uplink until this pad has it, so a second pad takes over when the first
    /// leaves. `None` once `stop` is raised.
    fn wait(stop: &AtomicBool) -> Option<Self> {
        while !stop.load(Ordering::Relaxed) {
            if !TAKEN.swap(true, Ordering::AcqRel) {
                return Some(Self);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        None
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        TAKEN.store(false, Ordering::Release);
    }
}

/// Starts capturing pad `pad`'s microphone on `card` onto the session's mic uplink, its mute
/// state read off the hidraw node at `node`. `focused` says whether the app is in front. A card
/// that refuses capture is logged by the thread and ends it.
///
/// `playback` is raised once the card's playback side has tried its open. Capture waits for it
/// (at most [`PLAYBACK_WAIT`]): a capture stream opened first can leave the card refusing the
/// playback stream, and the haptics lane matters more than the mic.
pub fn spawn(
    client: Arc<NativeClient>,
    stop: Arc<AtomicBool>,
    card: u32,
    node: String,
    pad: u8,
    playback: Option<Arc<AtomicBool>>,
    focused: fn() -> bool,
) -> Option<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("pad-mic".into())
        .spawn(move || {
            let Some(_claim) = Claim::wait(&stop) else { return };
            if let Some(playback) = &playback {
                wait_for(playback, &stop);
            }
            capture(&client, &stop, card, &node, pad, focused);
        })
        .ok()
}

/// Waits until `flag` is raised, `stop` is, or [`PLAYBACK_WAIT`] has passed.
fn wait_for(flag: &AtomicBool, stop: &AtomicBool) {
    let deadline = Instant::now() + PLAYBACK_WAIT;
    while !flag.load(Ordering::Acquire) && !stop.load(Ordering::Relaxed) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn capture(client: &NativeClient, stop: &AtomicBool, card: u32, node: &str, pad: u8, focused: fn() -> bool) {
    let Some(node) = Hidraw::open_wired(node, gamepad::DUALSENSE) else {
        tracing::info!("pad {pad}: microphone off, the pad's mute state cannot be read");
        return;
    };
    let source = match PadSource::open(card) {
        Ok(source) => source,
        Err(e) => {
            tracing::info!("pad {pad}: no microphone on the pad's card ({e:#})");
            return;
        }
    };
    let mut mic = match MicEncoder::new(false) {
        Ok(mic) => mic,
        Err(e) => {
            tracing::warn!("pad {pad}: mic encoder unavailable: {e}");
            return;
        }
    };
    // libopus defaults to complexity 10; 3 costs the same here (~8% of a core live) for clear voice.
    if let Err(e) = mic.encoder_mut().set_complexity(3) {
        tracing::debug!("pad {pad}: mic complexity not applied: {e}");
    }
    tracing::info!(
        "pad {pad}: microphone captured from the pad's card ({}, {} ch)",
        source.name,
        source.channels
    );
    let mut mute = Mute::default();
    let mut live = false;
    let mut buf = vec![0i16; FRAME_SAMPLES * source.channels];
    while !stop.load(Ordering::Relaxed) {
        let frames = match source.read(&mut buf) {
            Ok(frames) => frames,
            Err(e) => {
                tracing::warn!("pad {pad}: microphone stopped: {e:#}");
                break;
            }
        };
        // After the read, which blocks: the frame goes by the newest state.
        follow(&node, &mut mute);
        let send = !mute.holds() && focused() && client.access_grants() & GRANT_MIC != 0;
        if send != live {
            live = send;
            tracing::info!("pad {pad}: microphone {}", if live { "live" } else { "silent" });
        }
        if frames == 0 {
            continue;
        }
        mic.push(to_mono(&buf[..frames * source.channels], source.channels));
        mic.drain(!live, |seq, pts, packet| {
            let _ = client.send_mic(seq, pts, packet.to_vec());
        });
    }
    tracing::info!("pad {pad}: microphone off after {} frames", mic.sent);
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{mute_report, mute_state, to_mono, Mute, MuteState, MIC_MUTED_AT, MUTE_BUTTON_AT, PRESS_SETTLE};

    fn report(held: bool, muted: bool) -> MuteState {
        MuteState { held, muted }
    }

    #[test]
    fn nothing_goes_out_before_the_pad_says_its_mic_is_live() {
        let now = Instant::now();
        let mut mute = Mute::default();
        assert!(mute.holds());
        mute.observe(&report(false, true), now);
        assert!(mute.holds());
        mute.observe(&report(false, false), now);
        assert!(!mute.holds());
    }

    #[test]
    fn a_press_the_kernel_answers_is_not_toggled_back() {
        let now = Instant::now();
        let mut mute = Mute::default();
        for (before, after) in [(false, true), (true, false)] {
            mute.observe(&report(false, before), now);
            mute.observe(&report(true, before), now);
            assert!(mute.holds(), "silent from the press on, until the pad answers");
            mute.observe(&report(true, after), now + Duration::from_millis(8));
            mute.observe(&report(false, after), now + PRESS_SETTLE);
            assert_eq!(mute.due(now + PRESS_SETTLE * 2), None);
            assert_eq!(mute.holds(), after);
        }
    }

    #[test]
    fn a_press_nobody_answers_is_asked_for_once() {
        let now = Instant::now();
        let mut mute = Mute::default();
        mute.observe(&report(false, false), now);
        mute.observe(&report(true, false), now);
        assert_eq!(mute.due(now), None, "the kernel answers first");
        mute.observe(&report(false, false), now + PRESS_SETTLE);
        assert_eq!(mute.due(now + PRESS_SETTLE), Some(true));
        assert_eq!(mute.due(now + PRESS_SETTLE * 2), None);
        assert!(mute.holds(), "asked for, not yet confirmed");
        mute.observe(&report(true, false), now + PRESS_SETTLE * 3);
        assert!(!mute.holds(), "a second press takes the first back");
    }

    #[test]
    fn the_mute_button_and_mic_state_are_read_off_input_reports_only() {
        let mut report = [0u8; 64];
        report[0] = 0x01;
        assert_eq!(
            mute_state(&report),
            Some(MuteState {
                held: false,
                muted: false
            })
        );
        report[MUTE_BUTTON_AT] = 0x04;
        report[MIC_MUTED_AT] = 0x04;
        assert_eq!(
            mute_state(&report),
            Some(MuteState {
                held: true,
                muted: true
            })
        );
        report[0] = 0x31;
        assert_eq!(mute_state(&report), None);
        report[0] = 0x01;
        assert_eq!(
            mute_state(&report[..MIC_MUTED_AT]),
            None,
            "too short to carry the status byte"
        );
    }

    #[test]
    fn the_mute_report_sets_only_the_led_and_mic_mute() {
        let on = mute_report(true);
        assert_eq!((on[0], on[1], on[2], on[9], on[10]), (0x02, 0, 0x03, 1, 0x10));
        let off = mute_report(false);
        assert_eq!((off[9], off[10]), (0, 0));
    }

    #[test]
    fn a_stereo_pair_folds_to_its_mean() {
        let mono: Vec<f32> = to_mono(&[16384, -16384, 32767, 32767], 2).collect();
        assert_eq!(mono.len(), 2);
        assert!(mono[0].abs() < 1e-6);
        assert!((mono[1] - 32767.0 / 32768.0).abs() < 1e-6);
    }

    #[test]
    fn mono_passes_through_scaled() {
        let mono: Vec<f32> = to_mono(&[-32768, 0], 1).collect();
        assert_eq!(mono, [-1.0, 0.0]);
    }
}
