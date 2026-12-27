//! A `DualSense`'s voice coils and speaker in the menus: each cue as PCM, on a thread that opens
//! the pad's link and paces its writes.
//!
//! The stream's lanes ([`super::dualsense`], [`super::usb_audio`]) play an endless feed and keep
//! 100 ms of it ahead over Bluetooth. A cue answers a press, so this one keeps [`LEAD`] at most.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use pf_client_core::haptics::{self, Feel};

use super::dualsense::{self, CueLink, Link, COIL_TICK};
use super::gamepad::DUALSENSE;
use super::hidraw::Hidraw;
use super::usb_audio::{self, PadSink, CHANNELS, CHUNK_FRAMES};
use crate::services::join::{join_with_timeout, SHUTDOWN_JOIN_TIMEOUT};
use crate::session::pad_audio::SPEAKER_IN_SAMPLES;

/// Rate of both lanes, in Hz.
const RATE: u32 = 48_000;
/// How far ahead of the pad's playback a Bluetooth report goes out. An awake link stalls for
/// 23 ms (p99). A cue that follows another at once starts this much late.
const LEAD: Duration = Duration::from_millis(32);
/// Silent reports after a cue, 250 ms: a pad left without any repeats what its buffer last held.
const REST: usize = 24;

/// One cue as interleaved stereo PCM: what the hands feel, and the sound beside it.
#[derive(Default)]
struct Cue {
    coils: Vec<f32>,
    speaker: Vec<f32>,
    /// Samples of each played so far.
    at: usize,
}

impl Cue {
    fn new(feel: &Feel, volume: f32) -> Self {
        let mut speaker = Vec::new();
        if volume > 0.0 {
            speaker = haptics::speaker(feel, RATE);
            speaker.iter_mut().for_each(|s| *s *= volume);
        }
        Self {
            coils: haptics::coils(feel, RATE),
            speaker,
            at: 0,
        }
    }

    fn over(&self) -> bool {
        self.at >= self.coils.len().max(self.speaker.len())
    }

    /// The next stretch of both lanes, silent past their end.
    fn next(&mut self, coils: &mut [f32], speaker: &mut [f32]) {
        let len = coils.len();
        for (pcm, out) in [(&self.coils, coils), (&self.speaker, speaker)] {
            let left = pcm.get(self.at..).unwrap_or_default();
            let n = left.len().min(out.len());
            out[..n].copy_from_slice(&left[..n]);
            out[n..].fill(0.0);
        }
        self.at += len;
    }
}

/// One pad's lane. Dropping it lets the pad go in the background, [`Self::close`] waits for that.
pub struct MenuLane {
    /// Each cue with its speaker volume. A new one replaces the one playing.
    cues: Sender<(Feel, f32)>,
    open: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

impl MenuLane {
    /// Starts opening the lane of the `DualSense` SDL has at `path` with `serial`.
    pub fn start(path: Option<String>, serial: Option<String>) -> Option<Self> {
        let (cues, rx) = mpsc::channel();
        let open = Arc::new(AtomicBool::new(false));
        let opened = open.clone();
        let thread = std::thread::Builder::new()
            .name("pad-menu-cues".into())
            .spawn(move || {
                if let Err(e) = run(path.as_deref(), serial.as_deref(), &rx, &opened) {
                    tracing::info!("menu cues: on the pad's motors: {e:#}");
                }
                opened.store(false, Ordering::Relaxed);
            })
            .ok()?;
        Some(Self { cues, open, thread })
    }

    /// Whether the pad plays `feel` here, its sound at `volume`. Until the lane is open, and once
    /// it failed, the motors have to.
    pub fn play(&self, feel: Feel, volume: f32) -> bool {
        self.open.load(Ordering::Relaxed) && self.cues.send((feel, volume)).is_ok()
    }

    /// Ends the lane and waits until the pad is free for a stream's own.
    pub fn close(self) {
        drop(self.cues);
        join_with_timeout(self.thread, SHUTDOWN_JOIN_TIMEOUT, "pad-menu-cues", || ());
    }
}

fn run(path: Option<&str>, serial: Option<&str>, cues: &Receiver<(Feel, f32)>, open: &AtomicBool) -> Result<()> {
    match dualsense::link_for(DUALSENSE, path, serial).context("no link to this DualSense")? {
        Link::Bluetooth(address) => {
            let mut link = CueLink::open(address)?;
            open.store(true, Ordering::Relaxed);
            tracing::info!("menu cues: on the DualSense's coils over Bluetooth");
            flow(cues, |starts, coils, speaker| {
                if starts {
                    link.take_pad()?;
                }
                link.write(coils, speaker)
            })
        }
        Link::Usb(node) => {
            let card = usb_audio::find_card(node.usb_path().as_deref()).context("no audio card for this DualSense")?;
            let sink = PadSink::open(card)?;
            open.store(true, Ordering::Relaxed);
            tracing::info!("menu cues: on the DualSense's own card (hw:{card},0)");
            wired(&node, &sink, cues)
        }
    }
}

/// Plays each cue as reports of [`SPEAKER_IN_SAMPLES`] frames, then [`REST`] silent ones, until
/// the lane closes. `write` is told which report starts a cue.
fn flow(cues: &Receiver<(Feel, f32)>, mut write: impl FnMut(bool, &[f32], &[f32]) -> Result<()>) -> Result<()> {
    let (mut coils, mut speaker) = ([0.0; SPEAKER_IN_SAMPLES * 2], [0.0; SPEAKER_IN_SAMPLES * 2]);
    while let Ok((feel, volume)) = cues.recv() {
        let mut cue = Cue::new(&feel, volume);
        // When the pad will have played everything it was sent.
        let mut dry = Instant::now();
        let mut rested = 0;
        while rested < REST {
            let wait = dry.saturating_duration_since(Instant::now()).saturating_sub(LEAD);
            match cues.recv_timeout(wait) {
                Ok((feel, volume)) => {
                    cue = Cue::new(&feel, volume);
                    rested = 0;
                    continue;
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            }
            rested += usize::from(cue.over());
            let starts = cue.at == 0;
            cue.next(&mut coils, &mut speaker);
            write(starts, &coils, &speaker)?;
            dry = dry.max(Instant::now()) + COIL_TICK;
        }
    }
    Ok(())
}

/// Plays each cue on a wired pad's card, which paces the writes. It gets silence between cues, so
/// its stream never runs dry.
fn wired(node: &Hidraw, sink: &PadSink, cues: &Receiver<(Feel, f32)>) -> Result<()> {
    let (mut coils, mut speaker) = ([0.0; CHUNK_FRAMES * 2], [0.0; CHUNK_FRAMES * 2]);
    let mut out = [0; CHUNK_FRAMES * CHANNELS];
    let mut cue = Cue::default();
    let never = AtomicBool::new(false);
    loop {
        match cues.try_recv() {
            Ok((feel, volume)) => {
                cue = Cue::new(&feel, volume);
                // The motors' rumble report muted the coils.
                node.write_report(&dualsense::build_usb_speaker_setup())?;
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => return Ok(()),
        }
        cue.next(&mut coils, &mut speaker);
        usb_audio::interleave(&speaker, &coils, &mut out);
        sink.write(&out, &never)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pf_client_core::menu_nav::MenuPulse;

    fn loud(pcm: &[f32]) -> bool {
        pcm.iter().any(|s| *s != 0.0)
    }

    /// Every report goes out ahead of its playback, by [`LEAD`] at most. A cue ends in
    /// [`REST`] silent reports, and one that comes during those starts at once.
    #[test]
    fn a_cue_is_sent_ahead_and_ends_in_silence() {
        let (tx, rx) = mpsc::channel();
        let (sent, log) = mpsc::channel();
        let feel = Feel::pad(MenuPulse::Confirm);
        let length = haptics::coils(&feel, RATE).len().div_ceil(SPEAKER_IN_SAMPLES * 2);
        let second = length + 5;
        let total = second + length + REST;
        tx.send((feel, 1.0)).unwrap();
        let mut again = Some(tx.clone());
        let began = Instant::now();
        let lane = std::thread::spawn(move || {
            let mut n = 0;
            flow(&rx, |starts, coils, speaker| {
                n += 1;
                if n == second {
                    again.take().unwrap().send((feel, 0.0)).unwrap();
                }
                Ok(sent.send((began.elapsed(), starts, loud(coils), loud(speaker)))?)
            })
        });
        let reports: Vec<_> = (0..total)
            .map(|_| log.recv_timeout(Duration::from_secs(10)).expect("a report"))
            .collect();
        assert!(log.recv_timeout(COIL_TICK * 10).is_err(), "nothing after the rest");
        drop(tx);

        for (i, (at, starts, ..)) in reports.iter().enumerate() {
            assert!(*at + LEAD >= COIL_TICK * i as u32, "report {i} at {at:?}");
            assert_eq!(*starts, i == 0 || i == second, "report {i}");
        }
        let (coils, speaker): (Vec<bool>, Vec<bool>) = reports.iter().map(|r| (r.2, r.3)).unzip();
        assert!(coils[..length].iter().all(|c| *c), "the coils play the whole cue");
        assert!(speaker[0], "with its sound");
        assert!(!coils[length..second].contains(&true) && !speaker[length..].contains(&true));
        assert!(coils[second..second + length].iter().all(|c| *c), "the second cue");
        assert!(!coils[second + length..].contains(&true));
        lane.join().unwrap().unwrap();
    }
}
