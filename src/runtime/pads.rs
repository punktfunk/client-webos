//! Every attached game pad, each on its own wire pad index — the SDL3 port of
//! `pf_client_core::gamepad`'s slot table (the Linux client's).
//!
//! Every non-remote controller is opened, in the menus as in the stream: a second pad left shut
//! is dead for navigation too. Indices are lowest-free and stable for a slot's life, so an unplug
//! frees only its own index and a game never sees players shuffle.

use pf_client_core::shortcuts::{Device, Engine, Shortcuts};
use sdl3::gamepad::Gamepad;
use sdl3::joystick::JoystickId;

use crate::core::dial::PadDial;
use crate::platform::webos::gamepad;
use crate::platform::webos::pad_grab::PadGrab;
use crate::services::store::GamepadType;

pub(super) struct Slot {
    /// SDL instance id — SDL3 names pads by ID only, no device indices.
    pub(super) id: JoystickId,
    /// Wire pad index (`InputEvent::flags`).
    pub(super) index: u8,
    pub(super) pad: Gamepad,
    /// Where its A, B, X and Y labels sit (`input::face_by_label`), fixed while open.
    pub(super) face: [sdl3::gamepad::Button; 4],
    /// The kind this pad is; `None` uses Xbox default per `gamepad::kind_of`.
    pub(super) physical: Option<GamepadType>,
    /// The kind the host was last told this slot is; `None` before it has heard of it.
    pub(super) declared: Option<GamepadType>,
    /// Per pad: two pads' halves of a chord are not one person holding it.
    pub(super) shortcuts: Engine,
    pub(super) dial: PadDial,
    /// `SDL_GetGamepadPath` and serial: what ties this pad to its own `DualSense` link.
    pub(super) path: Option<String>,
    pub(super) serial: Option<String>,
    /// The controller's `Uniq` (its MAC, for a `PlayStation` pad): what its touchpad and motion
    /// nodes carry, so their rich input reaches this slot.
    pub(super) uniq: Option<String>,
    /// The last motor level this pad was given: whether it moved a motor, and when.
    pub(super) level: Option<(bool, std::time::Instant)>,
    /// This pad's own output lanes while a session runs.
    pub(super) extras: super::pad_session::Extras,
}

impl Slot {
    /// Motor capabilities, read live: SDL can publish them after open, with no event to say so.
    pub(super) fn rumble(&self) -> bool {
        // SAFETY: `pad` is open for the call.
        unsafe { self.pad.has_rumble() }
    }

    pub(super) fn triggers(&self) -> bool {
        // SAFETY: as in `rumble`.
        unsafe { self.pad.has_rumble_triggers() }
    }

    /// The wire bits of the buttons physically down on this pad now, as SDL reads them.
    pub(super) fn held_bits(&self) -> u32 {
        use sdl3_sys::gamepad::{SDL_GamepadButton, SDL_GAMEPAD_BUTTON_COUNT};
        (0..SDL_GAMEPAD_BUTTON_COUNT.0)
            .filter_map(|i| sdl3::gamepad::Button::from_ll(SDL_GamepadButton(i)))
            .filter(|&button| self.pad.button(button))
            .filter_map(gamepad::button_bit)
            .fold(0, |held, bit| held | bit)
    }

    /// The kind the host should build this pad as. An explicit setting emulates that pad on every
    /// slot; `Automatic` mirrors the pad, and an unrecognized one takes the host's own default so
    /// a pad joining next to a `DualSense` is not built as another one.
    pub(super) fn host_kind(&self, setting: GamepadType) -> GamepadType {
        match setting {
            GamepadType::Auto => self.physical.unwrap_or(GamepadType::XboxOne),
            explicit => explicit,
        }
    }

    /// Stable per physical controller, unlike the wire index: `vid:pid:` plus the MAC where the
    /// pad has one, else its name. Keys the per-pad settings.
    pub(super) fn key(&self) -> String {
        let (vid, pid) = (self.pad.vendor_id().unwrap_or(0), self.pad.product_id().unwrap_or(0));
        let suffix = self.uniq.clone().unwrap_or_else(|| self.pad.name().unwrap_or_default());
        format!("{vid:04x}:{pid:04x}:{suffix}")
    }

    /// Whether this is a real `DualSense` the host builds as one — the pads with extras to route.
    pub(super) fn is_dualsense(&self, setting: GamepadType) -> bool {
        self.host_kind(setting).is_dualsense() && self.physical.is_some_and(GamepadType::is_dualsense)
    }

    /// Whether this is a real Switch Pro Controller the host builds as one, the pad its Switch
    /// rumble reports are for.
    pub(super) fn is_switch_pro(&self, setting: GamepadType) -> bool {
        let ids = self.pad.vendor_id().zip(self.pad.product_id());
        self.host_kind(setting) == GamepadType::SwitchPro && ids.is_some_and(|(v, p)| gamepad::SWITCH_PRO.is(v, p))
    }
}

#[derive(Default)]
pub(super) struct Pads {
    /// In wire-index order, so the first is player 1.
    slots: Vec<Slot>,
    /// The last stream's pad shortcuts ([`crate::core::dial::pad_shortcuts`]): a pad that joins runs them.
    shortcuts: Shortcuts,
    /// Kept across the menus and the stream, so a hand-over between them leaves no gap.
    grab: PadGrab,
}

/// Lowest free wire index, or `None` when every slot is taken.
fn lowest_free_index(taken: &[u8]) -> Option<u8> {
    (0..punktfunk_core::input::MAX_PADS as u8).find(|i| !taken.contains(i))
}

/// `SDL_JOYSTICK_ENHANCED_REPORTS` for the attached pads. A Bluetooth `DualShock` 4 takes rumble
/// only in enhanced mode, and `auto` switches it there on its first one. SDL applies the hint to
/// every pad, and a `DualSense` must stay out of it: `dualsense.rs` writes that pad's reports,
/// and SDL would write its own beside them.
fn enhanced_reports(mut types: impl Iterator<Item = sdl3::gamepad::GamepadType>) -> &'static str {
    if types.any(|t| t == sdl3::gamepad::GamepadType::PS5) {
        "0"
    } else {
        "auto"
    }
}

impl Pads {
    /// Sets the report mode for the open pads and `joining`. SDL reads it as it opens a pad, so
    /// this runs before the open.
    fn set_report_mode(&self, joining: Option<sdl3::gamepad::GamepadType>) {
        let types = self.slots.iter().map(|s| s.pad.r#type()).chain(joining);
        sdl3::hint::set("SDL_JOYSTICK_ENHANCED_REPORTS", enhanced_reports(types));
    }

    /// Opens pad `id`. `None` if remote, duplicate, table full, or open fails.
    pub(super) fn add(&mut self, subsystem: &sdl3::GamepadSubsystem, id: JoystickId) -> Option<&Slot> {
        if gamepad::is_remote_at(subsystem, id) {
            return None;
        }
        // Both `sync` and a queued `Added` event can name the same pad instance.
        // Check before open: SDL3 IDs the pad upfront, nothing new after opening.
        if self.slots.iter().any(|s| s.id == id) {
            return None;
        }
        let taken: Vec<u8> = self.slots.iter().map(|s| s.index).collect();
        let Some(index) = lowest_free_index(&taken) else {
            tracing::warn!("gamepad slots full — controller not forwarded");
            return None;
        };
        self.set_report_mode(Some(subsystem.type_for_id(id)));
        let pad = match subsystem.open(id) {
            Ok(pad) => pad,
            Err(e) => {
                tracing::warn!("controller open failed: {e}");
                return None;
            }
        };
        let name = pad.name().unwrap_or_default();
        let face = crate::platform::webos::input::face_by_label(id);
        let physical = gamepad::kind_of(&pad);
        let path = pad.path();
        let serial = pad.serial_number();
        let uniq = device_uniq(path.as_deref(), serial.as_deref());
        // Player LEDs follow the wire index where the backend drives them; most do not.
        if let Err(e) = pad.set_player_index(u16::from(index)) {
            tracing::debug!("player index not set: {e}");
        }
        let at = self.slots.partition_point(|s| s.index < index);
        self.slots.insert(
            at,
            Slot {
                id,
                index,
                pad,
                face,
                physical,
                declared: None,
                shortcuts: Engine::new(&self.shortcuts.bindings, Device::Pad),
                dial: PadDial::with_face(face.map(|b| gamepad::button_bit(b).unwrap_or(0))),
                path,
                serial,
                uniq,
                level: None,
                extras: Default::default(),
            },
        );
        let slot = &self.slots[at];
        tracing::info!(
            "controller connected: {name} (pad {index}, {physical:?}, rumble={}, triggers={})",
            slot.rumble(),
            slot.triggers(),
        );
        Some(slot)
    }

    /// Brings the table in line with what SDL has attached now: drops pads that went away and
    /// opens ones that arrived. For entering a loop, since a loop that was not running — the
    /// connect wait — consumed or never saw the hotplug events.
    ///
    /// Drops tell the host nothing: call only before this session's slots are announced.
    pub(super) fn sync(&mut self, subsystem: &sdl3::GamepadSubsystem) {
        self.slots.retain(|slot| {
            let attached = slot.pad.connected();
            if !attached {
                tracing::info!("controller gone while unwatched: pad {}", slot.index);
            }
            attached
        });
        self.set_report_mode(None);
        for id in subsystem.gamepads().unwrap_or_default() {
            self.add(subsystem, id);
        }
    }

    /// Closes the slot for instance `id`. `None` for anything not held — the Magic Remote drops
    /// and re-adds constantly.
    pub(super) fn remove(&mut self, id: JoystickId) -> Option<Slot> {
        let i = self.slots.iter().position(|s| s.id == id)?;
        let slot = self.slots.remove(i);
        self.set_report_mode(None);
        // Wire indices are reused: the next pad on this one starts at full volume.
        punktfunk_core::audio::pad_mix::set_speaker_volume(slot.index, 100);
        tracing::info!("controller disconnected: pad {}", slot.index);
        Some(slot)
    }

    /// The slot for SDL instance `id`.
    pub(super) fn get_mut(&mut self, id: JoystickId) -> Option<&mut Slot> {
        self.slots.iter_mut().find(|s| s.id == id)
    }

    /// The slot on wire pad `pad`, as the host's feedback planes name it.
    pub(super) fn wire_mut(&mut self, pad: u16) -> Option<&mut Slot> {
        self.slots.iter_mut().find(|s| u16::from(s.index) == pad)
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = &Slot> {
        self.slots.iter()
    }

    pub(super) fn iter_mut(&mut self) -> impl Iterator<Item = &mut Slot> {
        self.slots.iter_mut()
    }

    /// Keeps the TV from reading these pads as keyboards while the app has focus. Every tick, in
    /// the menus as in the stream: the keys it makes of the sticks reach this app too, and the
    /// left stick's Y is axis 1, `KEY_ESC`, which the menus take for Back.
    pub(super) fn hold_from_tv(&mut self, focused: bool) {
        let pads = self.slots.iter().map(|slot| (slot.id, slot.path.as_deref()));
        self.grab.sync(focused, pads);
    }

    pub(super) fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// A new session: every pad, and each one that arrives during it, runs `shortcuts`.
    pub(super) fn begin_session(&mut self, shortcuts: Shortcuts, handshake_kind: GamepadType) {
        self.shortcuts = shortcuts;
        for slot in &mut self.slots {
            slot.begin_session(handshake_kind, &self.shortcuts);
        }
    }

    /// The shortcuts this stream's pads run, for the hints that name them.
    pub(super) fn shortcuts(&self) -> &Shortcuts {
        &self.shortcuts
    }

    /// The first pad this client recognizes — what `Automatic` mirrors.
    pub(super) fn detected_type(&self) -> Option<GamepadType> {
        self.slots.iter().find_map(|s| s.physical)
    }

    /// Every pad as the shared shell lists it, each named by the kind the host builds it as.
    pub(super) fn pad_infos(
        &self,
        setting: GamepadType,
    ) -> impl Iterator<Item = pf_client_core::menu_nav::PadInfo> + '_ {
        // Battery, rumble and per-pad audio are reported absent: this client reads none of them.
        self.slots.iter().map(move |s| pf_client_core::menu_nav::PadInfo {
            name: s.pad.name().unwrap_or_default(),
            key: s.key(),
            id: s.id.to_string(),
            // The host's games see the wire index, so the card's number is that one.
            number: Some(s.index + 1),
            pref: s.host_kind(setting).to_core(),
            forwarded: true,
            audio: s.is_dualsense(setting),
            ..Default::default()
        })
    }

    /// The pad the single-pad surfaces describe (the legend): player 1.
    pub(super) fn first(&self) -> Option<&Slot> {
        self.slots.first()
    }

    /// [`Self::first`]'s name, for the legend.
    pub(super) fn first_name(&self) -> Option<String> {
        // An unnamed pad is still a pad: the shell reads `Some` as "controllers attached".
        self.first().map(|slot| slot.pad.name().unwrap_or_default())
    }
}

/// Which pad a touchpad or motion node belongs to: `(uniq, wire index)` per slot, shared with the
/// evdev reader thread.
pub(super) type PadRoutes = std::sync::Arc<std::sync::Mutex<Vec<(Option<String>, u8)>>>;

impl Pads {
    /// Publishes the current slots to `routes`, after any add or remove.
    pub(super) fn publish_routes(&self, routes: &PadRoutes) {
        let table = self.slots.iter().map(|s| (s.uniq.clone(), s.index)).collect();
        *routes.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = table;
    }
}

/// Retargets a pad node's rich input at its controller's slot. `None` drops it: a node whose
/// controller is not unambiguously one slot must not move another player's pad.
pub(super) fn route_rich(
    routes: &PadRoutes,
    mut rich: punktfunk_core::quic::RichInput,
    uniq: Option<&str>,
) -> Option<punktfunk_core::quic::RichInput> {
    use punktfunk_core::quic::RichInput;
    let table = routes.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let index = uniq
        .and_then(|uniq| table.iter().find(|(u, _)| u.as_deref() == Some(uniq)).map(|(_, i)| *i))
        .or_else(|| match table.as_slice() {
            // A lone pad stands in only when one side cannot say who it is: a known, different MAC
            // is an unplugged pad's late sample, not this player's.
            [(slot_uniq, only)] if uniq.is_none() || slot_uniq.is_none() => Some(*only),
            _ => None,
        })?;
    if let RichInput::Touchpad { pad, .. } | RichInput::Motion { pad, .. } = &mut rich {
        *pad = index;
    }
    Some(rich)
}

/// A controller's `Uniq`: off its evdev node, off its hidraw node, or SDL's HIDAPI serial.
fn device_uniq(path: Option<&str>, serial: Option<&str>) -> Option<String> {
    match path {
        Some(p) if p.starts_with("/dev/input/") => crate::platform::webos::evdev::node_uniq(p),
        Some(p) if p.starts_with("/dev/hidraw") => crate::platform::webos::hidraw::Hidraw::uniq_of(p),
        _ => None,
    }
    .or_else(|| serial.and_then(crate::platform::webos::dualsense::mac_from_serial))
}

#[cfg(test)]
mod tests {
    use super::enhanced_reports;
    use sdl3::gamepad::GamepadType as T;

    #[test]
    fn a_dualsense_keeps_every_pad_out_of_enhanced_reports() {
        assert_eq!(enhanced_reports([T::PS4, T::XboxOne].into_iter()), "auto");
        assert_eq!(enhanced_reports([T::PS4, T::PS5].into_iter()), "0");
    }
}
