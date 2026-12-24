//! This client's typed view of the shared settings document (`pf_client_core::trust::
//! Settings`), which is the one settings type it stores and edits. The consoles' shared rows
//! read through [`ConsoleSettings`]; the ones this TV alone has live in the document's `extra`
//! map under a `webos.` prefix, and read through [`TvSettings`].

use pf_client_core::trust::Settings;

pub use pf_console_app::core::settings::ConsoleSettings;

use crate::core::model::{AudioRoutePref, HdrDisplay};

/// Keys of the rows only this client has. Namespaced under `webos.` so a future shared field of
/// the same name cannot collide with what a TV persisted.
macro_rules! key {
    ($name:literal) => {
        concat!("webos.", $name)
    };
}

fn get<T: serde::de::DeserializeOwned>(t: &Settings, key: &str) -> Option<T> {
    t.extra.get(key).and_then(|v| T::deserialize(v).ok())
}

fn put<T: serde::Serialize>(t: &mut Settings, key: &str, value: &T) {
    if let Ok(v) = serde_json::to_value(value) {
        t.extra.insert(key.to_string(), v);
    }
}

/// The typed reads and writes of the rows only this TV has.
pub trait TvSettings {
    /// Capture is a switch here and a two-name mode in the shared schema.
    fn cursor_capture(&self) -> bool;
    /// Shared `pad_speaker` is a DESTINATION ("pad", "mix", "off"); this client offers
    /// pad-or-nothing.
    fn pad_speaker_on(&self) -> bool;
    fn hdr_peak_nits(&self) -> u16;
    fn hdr_frame_avg_nits(&self) -> u16;
    fn hdr_black_code(&self) -> u16;
    fn hdr_calibrated(&self) -> bool;
    /// Switch the TV to its game picture mode while streaming. On unless turned off.
    fn game_picture(&self) -> bool;
    /// Send a wired `DualSense`'s microphone to the host. Off unless turned on: this key is the
    /// TV's own, because the shared `mic_enabled` may hold a value saved while it did nothing here.
    fn pad_mic(&self) -> bool;
    /// Take pictures in two slices, which lets a host split each one over two encoder engines.
    /// Off unless turned on: some TVs may not decode it cleanly.
    fn split_encode(&self) -> bool;
    fn audio_route(&self) -> AudioRoutePref;
    fn set_audio_route(&mut self, route: AudioRoutePref);
    /// The panel volume to advertise — see [`HdrDisplay`].
    fn hdr_display(&self) -> HdrDisplay;
    /// The one writer of the stored volume: the three measured fields move with the flag that
    /// says where they came from.
    fn set_hdr_display(&mut self, display: HdrDisplay, calibrated: bool);
    /// What this TV adds to [`ConsoleSettings::clamp_to_caps`]: the offload audio route needs
    /// NDL's audio plane, and the HDR volume sits on its sliders' lattice. Run after every
    /// `store::load` and `shared::launch_settings`. HDR stays as the player set it, under an
    /// H.264 pick too: the result is saved, and `session::connect` leaves HDR out of an H.264 ask.
    fn clamp_to_tv(&mut self);
}

impl TvSettings for Settings {
    fn cursor_capture(&self) -> bool {
        self.mouse_mode != "desktop"
    }

    fn pad_speaker_on(&self) -> bool {
        self.pad_speaker == "pad"
    }

    fn hdr_peak_nits(&self) -> u16 {
        get(self, key!("hdr_peak_nits")).unwrap_or(HdrDisplay::DEFAULT.peak_nits)
    }

    fn hdr_frame_avg_nits(&self) -> u16 {
        get(self, key!("hdr_frame_avg_nits")).unwrap_or(HdrDisplay::DEFAULT.frame_avg_nits)
    }

    fn hdr_black_code(&self) -> u16 {
        get(self, key!("hdr_black_code")).unwrap_or(HdrDisplay::DEFAULT.black_code)
    }

    fn hdr_calibrated(&self) -> bool {
        get(self, key!("hdr_calibrated")).unwrap_or(false)
    }

    fn game_picture(&self) -> bool {
        get(self, key!("game_picture")).unwrap_or(true)
    }

    fn pad_mic(&self) -> bool {
        get(self, key!("pad_mic")).unwrap_or(false)
    }

    fn split_encode(&self) -> bool {
        get(self, key!("split_encode")).unwrap_or(false)
    }

    fn audio_route(&self) -> AudioRoutePref {
        get(self, key!("audio_route")).unwrap_or_default()
    }

    fn set_audio_route(&mut self, route: AudioRoutePref) {
        put(self, key!("audio_route"), &route);
    }

    fn hdr_display(&self) -> HdrDisplay {
        HdrDisplay {
            peak_nits: self.hdr_peak_nits(),
            frame_avg_nits: self.hdr_frame_avg_nits(),
            black_code: self.hdr_black_code(),
        }
    }

    fn set_hdr_display(&mut self, display: HdrDisplay, calibrated: bool) {
        put(self, key!("hdr_peak_nits"), &display.peak_nits);
        put(self, key!("hdr_frame_avg_nits"), &display.frame_avg_nits);
        put(self, key!("hdr_black_code"), &display.black_code);
        put(self, key!("hdr_calibrated"), &calibrated);
    }

    fn clamp_to_tv(&mut self) {
        let route = self.audio_route();
        if !AudioRoutePref::available(crate::core::caps::video_caps()).contains(&route) {
            tracing::info!(
                "settings: {route:?} audio needs NDL's audio plane, which this backend has none of — using Software"
            );
            self.set_audio_route(AudioRoutePref::Software);
        }
        // Snapped rather than merely clamped: the sliders move on a lattice, and a value off it
        // would leave a thumb between two stops.
        let (display, calibrated) = (self.hdr_display().normalized(), self.hdr_calibrated());
        self.set_hdr_display(display, calibrated);
    }
}

/// The document a fresh install starts from, installed as the shared program's defaults: the
/// shared defaults with this TV's own rows, and Desktop mouse mode, where the Magic Remote aims
/// the TV's arrow.
pub fn default_document() -> Settings {
    let mut s = Settings::default();
    s.set_hdr_display(HdrDisplay::DEFAULT, false);
    s.mouse_mode = pf_client_core::trust::MouseMode::Desktop.as_name().into();
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::model::{CodecPref, GamepadType};

    /// The menu loads through this clamp after every stream and saves what it returns.
    #[test]
    fn an_h264_pick_keeps_the_hdr_switch() {
        let mut s = default_document();
        s.hdr_enabled = true;
        s.set_codec_pref(CodecPref::H264);
        s.clamp_to_tv();
        assert!(s.hdr_enabled);
    }

    #[test]
    fn tv_rows_round_trip_under_their_prefix() {
        let mut s = default_document();
        assert!(!s.cursor_capture(), "a TV starts in Desktop mode");
        s.mouse_mode = "capture".into();
        assert!(s.cursor_capture());
        s.set_audio_route(AudioRoutePref::NdlOpus);
        s.set_codec_pref(CodecPref::Hevc);
        s.set_gamepad_type(GamepadType::DualSense);
        assert_eq!(s.audio_route(), AudioRoutePref::NdlOpus);
        assert_eq!(s.codec_pref(), CodecPref::Hevc);
        assert_eq!(s.gamepad_type(), GamepadType::DualSense);
        assert!(s.extra.contains_key("webos.audio_route"));
        assert_eq!(s.hdr_display(), HdrDisplay::DEFAULT);
        assert!(s.game_picture());
        s.extra.insert("webos.game_picture".into(), false.into());
        assert!(!s.game_picture());
        s.mic_enabled = true;
        assert!(!s.pad_mic(), "the shared switch does not start the pad's mic");
        s.extra.insert("webos.pad_mic".into(), true.into());
        assert!(s.pad_mic());
        assert!(!s.split_encode());
        s.extra.insert("webos.split_encode".into(), true.into());
        assert!(s.split_encode());
        let json = serde_json::to_value(&s).unwrap();
        let back: Settings = serde_json::from_value(json).unwrap();
        assert_eq!(back.audio_route(), AudioRoutePref::NdlOpus);
        assert!(!back.game_picture());
    }
}
