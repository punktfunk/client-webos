//! The menu's sound fonts on the TV's audio device. The kit mixes them on a thread of its own,
//! which opens the device with the first sound and closes it once they stop.

use std::ptr::NonNull;
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use pf_client_core::menu_sound::{player, Sink, RATE};
use sdl3::sys::audio as sdl;

use super::audio::{AudioPlayer, DEVICE_BUFFER_FRAMES};

/// Frames in one write: a device period.
const CHUNK: usize = DEVICE_BUFFER_FRAMES as usize;
/// What SDL holds when the next write is due: two periods, for a thread that wakes late.
const AHEAD: usize = 2 * CHUNK * FRAME;
/// Bytes in a stereo f32 frame.
const FRAME: usize = 2 * size_of::<f32>();
/// How long a write waits on a device that takes nothing. Leaving the menu waits for the thread.
const STALLED: Duration = Duration::from_millis(500);

/// An SDL stream with the device it plays on, used from the kit's thread. `sdl3`'s own types stay
/// on SDL's thread; SDL lets any thread make the calls below.
pub struct Speaker(NonNull<sdl::SDL_AudioStream>);

impl Speaker {
    /// Fails while SDL's audio subsystem is down.
    pub fn open() -> Result<Self> {
        AudioPlayer::ask_period();
        let spec = sdl::SDL_AudioSpec {
            format: sdl::SDL_AUDIO_F32,
            channels: 2,
            freq: RATE as i32,
        };
        // SAFETY: `spec` outlives the call, and no callback is set.
        let stream = unsafe {
            sdl::SDL_OpenAudioDeviceStream(
                sdl::SDL_AUDIO_DEVICE_DEFAULT_PLAYBACK,
                &spec,
                None,
                std::ptr::null_mut(),
            )
        };
        let speaker = Self(NonNull::new(stream).with_context(|| format!("SDL audio stream: {}", sdl3::get_error()))?);
        // SAFETY: the stream is live until `drop`.
        let resumed = unsafe { sdl::SDL_ResumeAudioStreamDevice(stream) };
        ensure!(resumed, "SDL resume audio stream: {}", sdl3::get_error());
        Ok(speaker)
    }

    fn queued(&self) -> usize {
        // SAFETY: the stream is live until `drop`. An error reads as -1: nothing queued.
        usize::try_from(unsafe { sdl::SDL_GetAudioStreamQueued(self.0.as_ptr()) }).unwrap_or(0)
    }
}

impl player::Output for Speaker {
    fn frames(&self) -> usize {
        CHUNK
    }

    fn write(&mut self, pcm: &[f32]) -> Result<()> {
        // SAFETY: the stream is live until `drop`, and SDL copies `pcm` within the call.
        let put = unsafe { sdl::SDL_PutAudioStreamData(self.0.as_ptr(), pcm.as_ptr().cast(), size_of_val(pcm) as i32) };
        ensure!(put, "SDL audio stream data: {}", sdl3::get_error());
        let taken = super::poll_until(STALLED, || self.queued() <= AHEAD);
        ensure!(taken, "the audio device takes nothing");
        Ok(())
    }
}

impl Drop for Speaker {
    fn drop(&mut self) {
        // SAFETY: the stream came from `open` and is destroyed once. Its device closes with it.
        unsafe { sdl::SDL_DestroyAudioStream(self.0.as_ptr()) };
    }
}

/// Where the console sends its sounds, and the thread that holds the device. The thread ends once
/// the console is dropped.
pub fn start() -> (Sink, Option<JoinHandle<()>>) {
    player::spawn(Box::new(player::embedded), || Ok(Box::new(Speaker::open()?)))
}
