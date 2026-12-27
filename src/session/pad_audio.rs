//! The `0xD1` pad-audio plane on this client: the `DualSense` voice-coil ("haptics") and speaker
//! lanes the host captures from the game's own controller-audio endpoint.
//!
//! Rendering tiers, per the plan of record: tier A plays the coil lane on the pad's own coils —
//! here over Bluetooth, as `0x32` reports on the in-process Luna bus (`platform::webos::dualsense`)
//! — and tier C derives rumble from it. This module is the decode thread plus both renderers'
//! shared state, an [`Envelope`]: a 3 kHz ring the bus sender drains when it owns the coils, and
//! motor levels the main loop applies through the evdev rumble route otherwise. Without either a
//! libScePad title (Spider-Man, GTA V Enhanced…) produces **no** vibration at all on this client:
//! those games drive the coils, never the classic motors.
//!
//! Frames: kind 0 = coils, Opus 48 kHz stereo, 5 ms; kind 1 = speaker, Opus stereo, 10 ms. An
//! empty payload is the host's silence gate (deliberate silence, not loss). Lost frames are not
//! concealed here: a 5 ms hole in a rumble envelope is inaudible, and PLC is CPU this `SoC` lacks.
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use punktfunk_core::client::NativeClient;
use punktfunk_core::quic::{PAD_AUDIO_KIND_HAPTICS, PAD_AUDIO_KIND_SPEAKER};

use crate::core::settings::TvSettings;
use pf_client_core::trust::Settings;

/// Arrival-flag / `set_pad_audio_caps` bit: this client renders the coil lane.
pub const CAP_HAPTICS: u8 = 0x01;
/// Same, for the speaker lane, played through Bluetooth or a USB audio card.
pub const CAP_SPEAKER: u8 = 0x02;

/// Stereo 48 kHz samples the Bluetooth sender pulls per speaker report: 512, resampled to the
/// 480 the pad's 10 ms Opus frame holds — the pad plays one frame per 10.667 ms.
pub const SPEAKER_IN_SAMPLES: usize = 512;
/// Speaker ring bound, ~400 ms of stereo: a stalled sender drops the oldest.
const SPEAKER_RING_MAX: usize = 48_000 * 2 * 4 / 10;
/// No speaker frame for this long ends a burst: the host sends one every 10 ms, so the next is
/// not coming soon. A lane waiting to start plays what it holds instead of waiting for more.
pub const SPEAKER_QUIET_MS: u64 = 40;

/// Whether a speaker lane waiting to start may play: the ring holds `prefill` stereo samples, or
/// the burst is over (`idle_ms` since the last frame) and a short sound will never reach them.
pub fn speaker_start_ready(queued: usize, idle_ms: u64, prefill: usize) -> bool {
    queued >= prefill || idle_ms >= SPEAKER_QUIET_MS
}

/// Stereo 48 kHz; a 20 ms frame is the largest Opus can carry in one packet.
const MAX_FRAME_SAMPLES: usize = 960 * 2;

/// How long the derived rumble outlives the last coil frame. Past it the main loop sends one
/// explicit zero and hands the motors back to the wire rumble plane. Matches the host's own
/// silence-gate hangover, so a gated stream and a dead one look the same from here.
const HOLD: Duration = Duration::from_millis(250);

/// Per 5 ms frame: the envelope decays to ~10% in 40 ms. Attack is instant.
const RELEASE: f32 = 0.75;

/// The coils are a 3 kHz path: 48 kHz decimated by this (`dualsense-bluetooth-audio.md` §2.3).
const COIL_DECIMATION: usize = 16;
/// Stereo 3 kHz frames per Bluetooth coil report: 32 = 10.667 ms, the pad's own cadence.
pub const COIL_REPORT_FRAMES: usize = 32;
/// Ring bound, ~64 ms: a stalled sender drops the oldest rather than growing.
const COIL_RING_MAX: usize = COIL_REPORT_FRAMES * 6;

/// Fewest milliseconds between two motor writes. Each becomes an output report on the pad's
/// link, which the coil lane shares (`dualsense`'s coil reports) — 60 Hz is plenty for a motor.
const APPLY_INTERVAL: Duration = Duration::from_millis(16);

/// Whether Settings asks for any pad-audio lane at all — what the decode thread is started for.
pub fn wanted(settings: &Settings) -> bool {
    settings.pad_haptics || settings.pad_speaker_on()
}

/// Requested lanes with an available renderer. Haptics can use motor rumble;
/// the speaker requires an audio transport.
pub fn caps_for(settings: &Settings, haptics: bool, speaker: bool) -> u8 {
    let mut caps = 0;
    if settings.pad_haptics && haptics {
        caps |= CAP_HAPTICS;
    }
    if settings.pad_speaker_on() && speaker {
        caps |= CAP_SPEAKER;
    }
    caps
}

/// What the decode thread publishes and the main loop applies to the motors.
pub struct Envelope {
    /// `low << 16 | high`, each 0..=65535, quantised so a steady tone is not re-applied.
    levels: AtomicU32,
    /// Milliseconds since `epoch` of the last coil frame; `u64::MAX` before the first.
    last_frame_ms: AtomicU64,
    epoch: Instant,
    /// Main-loop state: the pair last written to the pad, and when — `u64::MAX` before the first
    /// write, like `last_frame_ms`. A zero here would read as "applied at the envelope's epoch"
    /// and swallow the first level for `APPLY_INTERVAL`.
    applied: AtomicU32,
    applied_at_ms: AtomicU64,
    /// Whether the motors currently hold a derived level (so expiry sends one zero, not many).
    owning: AtomicBool,
    pub frames: AtomicU32,
    pub speaker_frames: AtomicU32,
    /// Tier A: decimated coil samples waiting for the Bluetooth sender.
    coils: Mutex<VecDeque<[i8; 2]>>,
    /// Decoded speaker PCM (interleaved stereo 48 kHz) waiting for the Bluetooth sender.
    speaker: Mutex<VecDeque<f32>>,
    /// Milliseconds since `epoch` of the last speaker frame; `u64::MAX` before the first.
    last_speaker_ms: AtomicU64,
    /// Set by the sender once it has a bus: from then on the coils play the lane and the motor
    /// envelope stays idle. Cleared when the set refuses the pad's write path or the wired card
    /// closes, so the motors take the lane back.
    coils_owned: AtomicBool,
    /// Coil PCM at full rate, for a wired pad. Its card takes 48 kHz on all four channels, so the
    /// 3 kHz decimation the `0x32` report needs would only throw the lane away.
    coils_pcm: Mutex<VecDeque<f32>>,
    /// Which of the two rings [`Envelope::push_coils_frame`] fills.
    usb_pcm: AtomicBool,
}

impl Envelope {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            levels: AtomicU32::new(0),
            last_frame_ms: AtomicU64::new(u64::MAX),
            epoch: Instant::now(),
            applied: AtomicU32::new(0),
            applied_at_ms: AtomicU64::new(u64::MAX),
            owning: AtomicBool::new(false),
            frames: AtomicU32::new(0),
            speaker_frames: AtomicU32::new(0),
            coils: Mutex::new(VecDeque::with_capacity(COIL_RING_MAX)),
            speaker: Mutex::new(VecDeque::with_capacity(SPEAKER_RING_MAX)),
            last_speaker_ms: AtomicU64::new(u64::MAX),
            coils_owned: AtomicBool::new(false),
            coils_pcm: Mutex::new(VecDeque::with_capacity(SPEAKER_RING_MAX)),
            usb_pcm: AtomicBool::new(false),
        })
    }

    fn now_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }

    /// Whether the lane stamped in `last` had a frame within [`HOLD`] (`u64::MAX` = never).
    fn within_hold(&self, last: &AtomicU64) -> bool {
        let last = last.load(Ordering::Relaxed);
        last != u64::MAX && self.now_ms().saturating_sub(last) < HOLD.as_millis() as u64
    }

    /// Whether coil frames are arriving: while true the wire rumble plane must not touch the
    /// motors, or a title's classic rumble (the host still forwards it) fights its own haptics.
    pub fn active(&self) -> bool {
        self.within_hold(&self.last_frame_ms)
    }

    /// The motor pair the main loop should write now, if any: `Some((low, high))` for a changed
    /// level (rate-limited), `Some((0, 0))` once when the envelope expires or the coils are
    /// claimed, `None` otherwise. A claim can land on an applied level, and that holds until changed.
    pub fn take_change(&self) -> Option<(u16, u16)> {
        let now = self.now_ms();
        if self.coils_owned() || !self.active() {
            return self.owning.swap(false, Ordering::Relaxed).then(|| {
                self.applied.store(0, Ordering::Relaxed);
                (0, 0)
            });
        }
        let levels = self.levels.load(Ordering::Relaxed);
        if levels == self.applied.load(Ordering::Relaxed) {
            return None;
        }
        let applied_at = self.applied_at_ms.load(Ordering::Relaxed);
        if applied_at != u64::MAX && now.saturating_sub(applied_at) < APPLY_INTERVAL.as_millis() as u64 {
            return None;
        }
        self.applied.store(levels, Ordering::Relaxed);
        self.applied_at_ms.store(now, Ordering::Relaxed);
        self.owning.store(true, Ordering::Relaxed);
        Some(((levels >> 16) as u16, (levels & 0xFFFF) as u16))
    }

    /// The Bluetooth sender claims the lane (see `coils_owned`).
    pub fn own_coils(&self) {
        self.coils_owned.store(true, Ordering::Relaxed);
    }

    pub fn coils_owned(&self) -> bool {
        self.coils_owned.load(Ordering::Relaxed)
    }

    /// One report's worth of coil frames, zero-filled past what has arrived. `false` when the ring
    /// was empty — the sender keeps the cadence through the hold window on `active()` alone.
    pub fn take_coils(&self, out: &mut [[i8; 2]; COIL_REPORT_FRAMES]) -> bool {
        let mut ring = self.coils.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let had = !ring.is_empty();
        fill_from(&mut ring, out, [0, 0]);
        had
    }

    /// Whether speaker frames are arriving (within the hold window).
    pub fn speaker_active(&self) -> bool {
        self.within_hold(&self.last_speaker_ms)
    }

    /// Stereo samples queued for the speaker lane, so the sender can pre-fill the pad's buffer.
    pub fn speaker_queued(&self) -> usize {
        self.speaker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
            / 2
    }

    /// Milliseconds since the last speaker frame; `u64::MAX` before the first.
    pub fn speaker_idle_ms(&self) -> u64 {
        match self.last_speaker_ms.load(Ordering::Relaxed) {
            u64::MAX => u64::MAX,
            last => self.now_ms().saturating_sub(last),
        }
    }

    /// Drops everything queued, so the tail of one burst cannot play at the next one's onset.
    pub fn clear_speaker(&self) {
        self.speaker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    /// One report's worth of speaker PCM (`SPEAKER_IN_SAMPLES` stereo samples), or `false` when
    /// fewer have arrived — the sender then sends a silent frame rather than a short one.
    pub fn take_speaker(&self, out: &mut [f32; SPEAKER_IN_SAMPLES * 2]) -> bool {
        let mut ring = self.speaker.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if ring.len() < out.len() {
            return false;
        }
        fill_from(&mut ring, out, 0.0);
        true
    }

    fn push_speaker(&self, pcm: &[f32]) {
        push_pcm(&self.speaker, pcm);
        self.last_speaker_ms.store(self.now_ms(), Ordering::Relaxed);
    }

    /// The wired pad's audio card claims both lanes: the coils play at full rate on it, so the
    /// motor envelope idles exactly as it does for the Bluetooth lane — the kernel's rumble report
    /// sets `HAPTICS_SELECT` on either transport, which would mute the coils it is competing with.
    pub fn own_usb(&self) {
        self.usb_pcm.store(true, Ordering::Relaxed);
        self.coils_owned.store(true, Ordering::Relaxed);
    }

    /// Release USB audio; revert to motor-envelope rumble.
    pub fn release_usb(&self) {
        self.usb_pcm.store(false, Ordering::Relaxed);
        self.disown_coils();
    }

    /// The lane's transport is gone: the motor envelope plays the coil frames again.
    pub fn disown_coils(&self) {
        self.applied.store(0, Ordering::Relaxed);
        self.applied_at_ms.store(u64::MAX, Ordering::Relaxed);
        self.coils_owned.store(false, Ordering::Relaxed);
    }

    /// One decoded coil frame into whichever ring the live transport reads.
    fn push_coils_frame(&self, pcm: &[f32]) {
        if self.usb_pcm.load(Ordering::Relaxed) {
            push_pcm(&self.coils_pcm, pcm);
        } else {
            self.push_coils(pcm);
        }
    }

    /// Up to `out.len()` samples of coil PCM, zero-filled past what has arrived. Unlike the
    /// Bluetooth lane there is no silent-frame substitute: the card wants a chunk every time.
    pub fn take_coils_pcm(&self, out: &mut [f32]) {
        drain_pcm(&self.coils_pcm, out);
    }

    /// Same for the speaker lane, on the wired transport.
    pub fn take_speaker_pcm(&self, out: &mut [f32]) {
        drain_pcm(&self.speaker, out);
    }

    /// Decimates one decoded coil frame (interleaved stereo 48 kHz) into the ring. The soft-float
    /// math runs before the lock, which the Bluetooth sender takes every report.
    fn push_coils(&self, pcm: &[f32]) {
        let mut frames = [[0i8; 2]; 64];
        for blocks in pcm.chunks(COIL_DECIMATION * 2 * frames.len()) {
            let mut n = 0;
            for block in blocks.chunks_exact(COIL_DECIMATION * 2) {
                frames[n] = coil_sample(block);
                n += 1;
            }
            let mut ring = self.coils.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let overflow = (ring.len() + n).saturating_sub(COIL_RING_MAX).min(ring.len());
            ring.drain(..overflow);
            ring.extend(&frames[..n]);
        }
    }

    fn publish(&self, low: f32, high: f32) {
        // 64 steps: below what a motor resolves, and what makes a held tone a single write.
        let q = |v: f32| ((v.clamp(0.0, 1.0) * 63.0).round() as u32) * 1040;
        self.levels.store((q(low) << 16) | q(high), Ordering::Relaxed);
        self.last_frame_ms.store(self.now_ms(), Ordering::Relaxed);
    }
}

/// One 3 kHz coil sample: the mean of [`COIL_DECIMATION`] stereo frames, as s8.
fn coil_sample(block: &[f32]) -> [i8; 2] {
    // 127/16 is exact, so this equals `/ N * 127`.
    const SCALE: f32 = 127.0 / COIL_DECIMATION as f32;
    let q = |v: f32| (v * SCALE).round().clamp(-127.0, 127.0) as i8;
    let (mut l, mut r) = (0f32, 0f32);
    for s in block.chunks_exact(2) {
        l += s[0];
        r += s[1];
    }
    [q(l), q(r)]
}

/// One report's coil frames out of [`SPEAKER_IN_SAMPLES`] stereo frames at 48 kHz.
pub fn coil_report(pcm: &[f32]) -> [[i8; 2]; COIL_REPORT_FRAMES] {
    let mut frames = [[0; 2]; COIL_REPORT_FRAMES];
    for (frame, block) in frames.iter_mut().zip(pcm.chunks_exact(COIL_DECIMATION * 2)) {
        *frame = coil_sample(block);
    }
    frames
}

/// Each pad's [`Envelope`], by wire pad index. The decode thread routes every frame through it,
/// so a pad added mid-session starts rendering the moment it is registered.
#[derive(Default)]
pub struct Envelopes(Mutex<Vec<(u8, Arc<Envelope>)>>);

impl Envelopes {
    pub fn insert(&self, pad: u8, envelope: Arc<Envelope>) {
        let mut all = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        all.retain(|(p, _)| *p != pad);
        all.push((pad, envelope));
    }

    /// Unfiles `envelope` from `pad`, leaving a newer pad already filed there alone.
    pub fn remove(&self, pad: u8, envelope: &Arc<Envelope>) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|(p, e)| *p != pad || !Arc::ptr_eq(e, envelope));
    }

    fn get(&self, pad: u8) -> Option<Arc<Envelope>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .find(|(p, _)| *p == pad)
            .map(|(_, e)| e.clone())
    }
}

/// Spawns the decode thread. Ends on `stop` (set at teardown before the join).
pub fn spawn(
    client: Arc<NativeClient>,
    stop: Arc<AtomicBool>,
    envelopes: Arc<Envelopes>,
) -> Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("punktfunk-webos-pad-audio".into())
        .spawn(move || {
            if let Err(e) = pump(&client, &stop, &envelopes) {
                tracing::warn!("pad audio thread ended: {e:#}");
            }
        })
        .context("spawn pad audio thread")
}

/// One pad's decoders and envelope levels: Opus state is per stream, so pads cannot share it.
/// Tied to the envelope it fills, so a controller that takes over a freed index starts clean.
struct PadLanes {
    pad: u8,
    envelope: Arc<Envelope>,
    coils: opus::Decoder,
    speaker: opus::Decoder,
    low: f32,
    high: f32,
    logged_first: bool,
}

impl PadLanes {
    fn new(pad: u8, envelope: Arc<Envelope>) -> Result<Self> {
        let decoder =
            || opus::Decoder::new(48_000, opus::Channels::Stereo).map_err(|e| anyhow::anyhow!("opus decoder: {e}"));
        Ok(Self {
            pad,
            envelope,
            coils: decoder()?,
            speaker: decoder()?,
            low: 0.0,
            high: 0.0,
            logged_first: false,
        })
    }
}

fn pump(client: &NativeClient, stop: &AtomicBool, envelopes: &Envelopes) -> Result<()> {
    let mut lanes: Vec<PadLanes> = Vec::new();
    let mut pcm = vec![0f32; MAX_FRAME_SAMPLES];
    while !stop.load(Ordering::Relaxed) {
        let Some(frame) = client.next_pad_audio(Duration::from_millis(50)) else {
            // `None` is a timeout or the plane's end, and an ended plane answers at once: without
            // this the loop spins a core until teardown sets `stop`.
            if client.is_session_ended() {
                break;
            }
            continue;
        };
        let Some(envelope) = envelopes.get(frame.pad) else {
            continue;
        };
        let pad = frame.pad;
        let lane = match lanes.iter().position(|l| l.pad == pad) {
            Some(i) if Arc::ptr_eq(&lanes[i].envelope, &envelope) => &mut lanes[i],
            Some(i) => {
                lanes[i] = PadLanes::new(pad, envelope.clone())?;
                &mut lanes[i]
            }
            None => {
                lanes.push(PadLanes::new(pad, envelope.clone())?);
                lanes.last_mut().expect("just pushed")
            }
        };
        match frame.kind {
            PAD_AUDIO_KIND_HAPTICS => {
                let n = envelope.frames.fetch_add(1, Ordering::Relaxed) + 1;
                if !lane.logged_first {
                    lane.logged_first = true;
                    tracing::info!(
                        "pad audio: first coil frame on pad {pad} (seq {}) — rendering as rumble",
                        frame.seq
                    );
                }
                let (peak_l, peak_r) = if frame.opus.is_empty() {
                    (0.0, 0.0)
                } else {
                    match lane.coils.decode_float(&frame.opus, &mut pcm, false) {
                        Ok(samples) => {
                            if envelope.coils_owned() {
                                envelope.push_coils_frame(&pcm[..samples * 2]);
                            }
                            peaks(&pcm[..samples * 2])
                        }
                        Err(e) => {
                            tracing::debug!("pad audio: coil decode failed: {e}");
                            (0.0, 0.0)
                        }
                    }
                };
                // Left coil → low (heavy) motor, right coil → high (light) motor: the pad's own
                // left/right split, and the mapping every tier-C client in the plan uses.
                lane.low = (lane.low * RELEASE).max(peak_l);
                lane.high = (lane.high * RELEASE).max(peak_r);
                envelope.publish(lane.low, lane.high);
                if n % 2000 == 0 {
                    tracing::debug!(
                        "pad audio: pad {pad}: {n} coil frames, {} speaker frames, level {:.2}/{:.2}",
                        envelope.speaker_frames.load(Ordering::Relaxed),
                        lane.low,
                        lane.high
                    );
                }
            }
            PAD_AUDIO_KIND_SPEAKER => {
                let n = envelope.speaker_frames.fetch_add(1, Ordering::Relaxed) + 1;
                if n == 1 {
                    tracing::info!("pad audio: first speaker frame on pad {pad} (seq {})", frame.seq);
                }
                // Only a lane that owns the coils plays this; otherwise the frames are counted
                // and dropped (the lane is not declared then, so this is the rare race at start).
                if envelope.coils_owned() && !frame.opus.is_empty() {
                    match lane.speaker.decode_float(&frame.opus, &mut pcm, false) {
                        Ok(samples) => {
                            // The player's per-pad speaker volume, applied before the ring.
                            let gain = punktfunk_core::audio::pad_mix::speaker_gain(pad);
                            if gain != 1.0 {
                                pcm[..samples * 2].iter_mut().for_each(|s| *s *= gain);
                            }
                            envelope.push_speaker(&pcm[..samples * 2]);
                        }
                        Err(e) => tracing::debug!("pad audio: speaker decode failed: {e}"),
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Appends to a PCM ring, dropping the oldest past [`SPEAKER_RING_MAX`]: a stalled reader costs
/// latency, never unbounded memory.
fn push_pcm(ring: &Mutex<VecDeque<f32>>, pcm: &[f32]) {
    let mut ring = ring.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let overflow = (ring.len() + pcm.len())
        .saturating_sub(SPEAKER_RING_MAX)
        .min(ring.len());
    if overflow > 0 {
        ring.drain(..overflow);
    }
    ring.extend(pcm.iter().copied());
}

/// Fills `out` from a PCM ring, zero-filling the tail when the lane is quiet.
fn drain_pcm(ring: &Mutex<VecDeque<f32>>, out: &mut [f32]) {
    let mut ring = ring.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    fill_from(&mut ring, out, 0.0);
}

/// Moves the head of `ring` into `out`, padding with `zero` past what the ring holds.
fn fill_from<T: Copy>(ring: &mut VecDeque<T>, out: &mut [T], zero: T) {
    let n = out.len().min(ring.len());
    for (o, v) in out.iter_mut().zip(ring.drain(..n)) {
        *o = v;
    }
    out[n..].fill(zero);
}

/// Peak absolute sample per channel of interleaved stereo.
fn peaks(pcm: &[f32]) -> (f32, f32) {
    pcm.chunks_exact(2)
        .fold((0f32, 0f32), |(l, r), s| (l.max(s[0].abs()), r.max(s[1].abs())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capabilities_require_both_settings_and_a_renderer() {
        let mut settings = Settings {
            pad_haptics: true,
            pad_speaker: "pad".into(),
            ..Settings::default()
        };
        assert_eq!(caps_for(&settings, false, false), 0);
        assert_eq!(caps_for(&settings, true, false), CAP_HAPTICS);
        assert_eq!(caps_for(&settings, false, true), CAP_SPEAKER);
        assert_eq!(caps_for(&settings, true, true), CAP_HAPTICS | CAP_SPEAKER);
        settings.pad_haptics = false;
        settings.pad_speaker = "off".into();
        assert_eq!(caps_for(&settings, true, true), 0);
    }

    #[test]
    fn envelope_applies_once_then_releases_once() {
        let env = Envelope::new();
        assert_eq!(env.take_change(), None, "nothing before the first frame");
        env.publish(0.5, 0.0);
        let first = env.take_change().expect("a changed level is applied");
        assert!(first.0 > 30_000 && first.1 == 0);
        assert_eq!(env.take_change(), None, "a steady level is not re-written");
        // Expiry: force the last frame into the past.
        env.last_frame_ms.store(0, Ordering::Relaxed);
        std::thread::sleep(HOLD + Duration::from_millis(20));
        assert_eq!(env.take_change(), Some((0, 0)), "one explicit zero on expiry");
        assert_eq!(env.take_change(), None, "and only one");
    }

    #[test]
    fn a_claim_stops_the_level_the_envelope_applied() {
        let env = Envelope::new();
        env.publish(0.5, 0.0);
        assert!(env.take_change().is_some_and(|(low, _)| low > 0));
        env.own_usb();
        assert_eq!(
            env.take_change(),
            Some((0, 0)),
            "wire rumble can't stop it: coils are arriving"
        );
        assert_eq!(env.take_change(), None, "and only once");
    }

    #[test]
    fn coil_ring_decimates_and_zero_fills() {
        let env = Envelope::new();
        env.own_coils();
        // 240 stereo samples (one 5 ms frame) of a constant 0.5 left, -0.25 right → 15 frames.
        let pcm: Vec<f32> = (0..240).flat_map(|_| [0.5f32, -0.25]).collect();
        env.push_coils(&pcm);
        let mut out = [[0i8; 2]; COIL_REPORT_FRAMES];
        assert!(env.take_coils(&mut out));
        assert_eq!(out[0], [64, -32]);
        assert_eq!(out[14], [64, -32]);
        assert_eq!(out[15], [0, 0], "zero-filled past the 15 frames that arrived");
        assert!(!env.take_coils(&mut out), "drained");
        assert_eq!(env.take_change(), None, "owned coils keep the motor envelope idle");
    }

    #[test]
    fn a_short_sound_starts_once_its_burst_is_over() {
        const PREFILL: usize = 5120;
        assert!(!speaker_start_ready(2000, 10, PREFILL), "still arriving: keep filling");
        assert!(speaker_start_ready(PREFILL, 0, PREFILL), "the pre-fill is there");
        assert!(
            speaker_start_ready(2000, SPEAKER_QUIET_MS, PREFILL),
            "quiet: play what it has"
        );
        assert!(
            speaker_start_ready(0, u64::MAX, PREFILL),
            "never heard from is quiet too"
        );
    }

    #[test]
    fn the_speaker_ring_reports_idle_time_and_empties_on_demand() {
        let env = Envelope::new();
        assert_eq!(env.speaker_idle_ms(), u64::MAX, "no frame yet");
        env.push_speaker(&[0.5; 960]);
        assert_eq!(env.speaker_queued(), 480);
        std::thread::sleep(Duration::from_millis(SPEAKER_QUIET_MS + 5));
        assert!(env.speaker_idle_ms() >= SPEAKER_QUIET_MS);
        env.clear_speaker();
        assert_eq!(env.speaker_queued(), 0, "nothing stale survives into the next burst");
    }

    #[test]
    fn peaks_split_channels() {
        assert_eq!(peaks(&[0.1, -0.9, -0.3, 0.2]), (0.3, 0.9));
    }
}
