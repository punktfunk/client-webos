//! The confirm dialog's open/close fade clock.

use std::time::{Duration, Instant};

/// Dialog open. Short: the card answers a keypress, and delay there reads as a slow TV.
const MODAL_FADE: Duration = Duration::from_millis(75);

/// Dialog close. Slower than the open: nothing is waiting on it.
const MODAL_FADE_OUT: Duration = Duration::from_millis(150);

/// Cubic ease-out progress 0..=1; 1.0 when done or absent.
pub(super) fn anim_frac(anim: Option<Instant>, dur: Duration) -> f32 {
    frac(anim, dur, |f| 1.0 - (1.0 - f).powi(3))
}

/// Cubic ease-in: the fade-in is the fade-out played backwards.
fn anim_frac_in(anim: Option<Instant>, dur: Duration) -> f32 {
    frac(anim, dur, |f| f.powi(3))
}

fn frac(anim: Option<Instant>, dur: Duration, curve: impl Fn(f32) -> f32) -> f32 {
    match anim {
        Some(t) => curve((t.elapsed().as_secs_f32() / dur.as_secs_f32()).min(1.0)),
        None => 1.0,
    }
}

/// The dialog's fade. `T` is what the close keeps drawing after the live state has moved on: the
/// focused button.
pub(super) struct ModalFade<T> {
    open_since: Option<Instant>,
    closing: Option<(Instant, T)>,
}

impl<T: Copy> ModalFade<T> {
    pub(super) fn new() -> Self {
        Self {
            open_since: None,
            closing: None,
        }
    }

    /// Starts (or restarts) the open fade, and cancels an in-flight close.
    pub(super) fn open(&mut self) {
        self.open_since = Some(Instant::now());
        self.closing = None;
    }

    /// Starts the close fade, carrying `payload` for [`Self::closing_frame`] to hand back.
    pub(super) fn close(&mut self, payload: T) {
        self.closing = Some((Instant::now(), payload));
    }

    /// `(alpha, payload)` while a close is in flight.
    pub(super) fn closing_frame(&self) -> Option<(f32, T)> {
        let (t, payload) = self.closing.filter(|(t, _)| t.elapsed() < MODAL_FADE_OUT)?;
        Some((1.0 - anim_frac(Some(t), MODAL_FADE_OUT), payload))
    }

    /// Open-fade alpha: 0.0 -> 1.0, `1.0` once finished or never opened.
    pub(super) fn open_alpha(&self) -> f32 {
        anim_frac_in(self.open_since, MODAL_FADE)
    }

    /// Advances the clock; returns whether either fade is still in flight.
    pub(super) fn tick(&mut self) -> bool {
        let mut animating = false;
        if let Some(t) = self.open_since {
            if t.elapsed() >= MODAL_FADE {
                self.open_since = None;
            }
            animating = true;
        }
        if let Some((t, _)) = self.closing {
            if t.elapsed() >= MODAL_FADE_OUT {
                self.closing = None;
            }
            animating = true;
        }
        animating
    }
}
