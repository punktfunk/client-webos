//! The console's haptic cues, on the pad that made the last move.
//!
//! A `DualSense` plays a cue on its voice coils, with a sound on its speaker beside it
//! ([`MenuLane`]). Every other pad plays it on its motors, as does a `DualSense` until its lane
//! is open. [`Cues::stop`] ends all of it: a stream owns the pads.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use pf_client_core::haptics::{self, Feel, Hands, MotorStep};
use pf_client_core::menu_nav::{MenuSample, MENU_DEADZONE};
use sdl3::joystick::JoystickId;

use super::pads::{Pads, Slot};
use crate::core::settings::TvSettings as _;
use crate::platform::webos::menu_lane::MenuLane;
use crate::platform::webos::pad_link::PadLink;
use crate::services::store::{GamepadType, Settings};

/// The shortest run of a motor that is felt, in ms: its weight has to start turning.
const MOTOR_FLOOR_MS: u16 = 30;
/// How long a lane stays open, or a failed one is left alone, after the last cue.
const LANE_IDLE: Duration = Duration::from_secs(5);
/// How long Bluetooth pads are kept awake after the last cue. An idle link takes output every
/// 77 ms only: a short rumble's start and stop then arrive together, and nothing is felt.
const AWAKE: Duration = Duration::from_secs(30);

/// Whether the hand on this pad is doing something.
pub(super) fn moves(s: &MenuSample) -> bool {
    let stick = s.lx.unsigned_abs().max(s.ly.unsigned_abs());
    let trigger = s.triggers.iter().any(|t| t.unsigned_abs() > MENU_DEADZONE);
    stick > MENU_DEADZONE || trigger || s.buttons.contains(&true) || s.dpad.contains(&true)
}

/// A cue on one pad's motors.
struct Motors {
    id: JoystickId,
    began: Instant,
    /// The steps still to start.
    steps: VecDeque<MotorStep>,
}

impl Motors {
    /// The next step once it is due: one per call, so a late frame skips none.
    fn due(&mut self, now: Instant) -> Option<MotorStep> {
        let at = now.duration_since(self.began).as_millis();
        let due = self.steps.front().is_some_and(|s| u128::from(s.at_ms) <= at);
        due.then(|| self.steps.pop_front()).flatten()
    }
}

pub(super) struct Cues {
    /// The pad that made the last move.
    pub(super) acted: Option<JoystickId>,
    motors: Option<Motors>,
    lane: Option<(JoystickId, MenuLane)>,
    awake: Option<PadLink>,
    /// The last cue.
    used: Instant,
}

impl Cues {
    pub(super) fn new() -> Self {
        Self {
            acted: None,
            motors: None,
            lane: None,
            awake: None,
            used: Instant::now(),
        }
    }

    /// Plays `feel` in place of what plays now.
    pub(super) fn play(&mut self, pads: &mut Pads, feel: Feel, settings: &Settings, now: Instant) {
        let slot = self.acted.and_then(|id| pads.get_mut(id));
        let Some(slot) = slot.filter(|_| feel.hands == Hands::Pad) else {
            return;
        };
        self.used = now;
        self.awake = self.awake.take().or_else(PadLink::awake);
        self.motors = None;
        if self.on_lane(slot, feel, settings) {
            // Rumble mutes the coils. SDL writes nothing to a pad that is still.
            let _ = slot.pad.set_rumble(0, 0, 0);
            return;
        }
        self.motors = Some(Motors {
            id: slot.id,
            began: now,
            steps: haptics::motors(&feel, MOTOR_FLOOR_MS).into(),
        });
        self.tick(pads, now);
    }

    /// Whether the pad's own lane took the cue. A `DualSense`'s first cue only starts opening it.
    fn on_lane(&mut self, slot: &Slot, feel: Feel, settings: &Settings) -> bool {
        if !settings.pad_haptics || !slot.physical.is_some_and(GamepadType::is_dualsense) {
            return false;
        }
        let volume = if settings.pad_speaker_on() {
            f32::from(settings.pad_speaker_volume(&slot.key())) / 100.0
        } else {
            0.0
        };
        match &self.lane {
            Some((id, lane)) if *id == slot.id => lane.play(feel, volume),
            _ => {
                self.lane = MenuLane::start(slot.path.clone(), slot.serial.clone()).map(|lane| (slot.id, lane));
                false
            }
        }
    }

    /// Once a frame: the next motor step, and what no cue has used for a while.
    pub(super) fn tick(&mut self, pads: &mut Pads, now: Instant) {
        if let Some(motors) = &mut self.motors {
            if let (Some(step), Some(slot)) = (motors.due(now), pads.get_mut(motors.id)) {
                let _ = slot.pad.set_rumble(step.low, step.high, step.ms.into());
            }
            if motors.steps.is_empty() {
                self.motors = None;
            }
        }
        let idle = now.duration_since(self.used);
        if idle >= LANE_IDLE {
            self.lane = None;
        }
        if idle >= AWAKE {
            if let Some(link) = self.awake.take() {
                // Its end waits for the Bluetooth service.
                std::thread::spawn(move || drop(link));
            }
        }
    }

    /// Leaves every pad still, with its links free for the stream's own.
    pub(super) fn stop(self, pads: &mut Pads) {
        if let Some(slot) = self.acted.and_then(|id| pads.get_mut(id)) {
            let _ = slot.pad.set_rumble(0, 0, 0);
        }
        if let Some((_, lane)) = self.lane {
            lane.close();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pf_client_core::menu_nav::MenuPulse;

    #[test]
    fn a_late_frame_skips_no_step() {
        let began = Instant::now();
        let steps = haptics::motors(&Feel::pad(MenuPulse::Boundary), MOTOR_FLOOR_MS);
        let mut motors = Motors {
            id: JoystickId::from(1u32),
            began,
            steps: steps.clone().into(),
        };
        assert_eq!(motors.due(began), Some(steps[0]));
        assert_eq!(motors.due(began), None, "the echo is not due yet");
        assert_eq!(motors.due(began + Duration::from_secs(1)), Some(steps[1]));
        assert!(motors.steps.is_empty());
    }

    #[test]
    fn a_drifting_stick_is_not_a_hand() {
        let mut s = MenuSample {
            lx: 4_000,
            ..MenuSample::default()
        };
        assert!(!moves(&s));
        s.dpad[2] = true;
        assert!(moves(&s));
        s.dpad[2] = false;
        s.ly = i16::MIN;
        assert!(moves(&s));
        s.ly = 0;
        s.triggers[1] = i16::MAX;
        assert!(moves(&s));
    }
}
