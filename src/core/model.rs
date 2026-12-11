//! The consoles' shared model (`pf_console_app::core::model`), plus what only a TV keeps: its
//! audio routes, its bitrate ceiling and its panel's HDR volume. No I/O.
use serde::{Deserialize, Serialize};

pub use pf_console_app::core::model::*;

use crate::core::caps::VideoCaps;

/// Where a session's audio is decoded and played — the two routes this client can build,
/// selectable in Settings and swappable without touching the pipeline.
///
/// The routes trade the same way: everything below [`Self::Software`] is a shorter path onto the
/// panel's own clock, and gives up what this client can steer in exchange. Which is actually
/// smoother is hardware-specific (`docs/NOTES.md` § "NDL's audio plane"), hence a setting rather
/// than a fixed choice.
///
/// Not every route carries every layout, and nothing is ever folded down: what the selected route
/// can put on a speaker is what the handshake asks the host to encode (`AudioRoutePref::max_channels`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AudioRoutePref {
    /// Software Opus decode → the TV's SDL audio device, with NDL's silent clock plane keeping
    /// the picture paced. The longest path and the only one whose pacing is proven on hardware —
    /// so, the default. `PulseAudio`'s hardware sink is stereo, so surround folds there.
    #[default]
    Software,
    /// Opus decoded by the TV on its audio plane, the wire untouched: every host is asked for the
    /// one 5.1 coupling NDL decodes (`ndl::OPUS_51_LAYOUT`), and an older host's is re-encoded
    /// here. The only route that keeps 5.1 discrete. Some sets accept the load and then play
    /// nothing, which no runtime probe detects.
    NdlOpus,
}

impl AudioRoutePref {
    /// Whether the real stream rides NDL's audio plane — i.e. no SDL device is opened, and the
    /// clock plane is a standing filler rather than the only feed.
    pub fn on_ndl_plane(self) -> bool {
        self != Self::Software
    }

    /// How the stats overlay names this route. Which decoder ran leads the line: the paths fail
    /// differently, and reading the numbers without knowing which produced them has already cost
    /// real debugging time.
    pub fn overlay_tag(self) -> &'static str {
        match self {
            Self::Software => "Opus SW",
            Self::NdlOpus => "Opus HW",
        }
    }

    /// Widest layout this route can put on a speaker, and therefore the ceiling on what the
    /// handshake asks the host to encode. Per route, never global: NDL's plane and the SDL device
    /// have different ceilings, and clamping every session by the narrower one cost users 5.1 on
    /// a route that plays it.
    pub fn max_channels(self, caps: VideoCaps) -> u8 {
        match self {
            // SDL opens the negotiated layout; `PulseAudio` folds what its stereo sink can't carry.
            Self::Software => caps.max_channels,
            // NDL decodes stereo Opus and one 5.1 layout, nothing wider.
            Self::NdlOpus => caps.max_channels.min(6),
        }
    }

    /// The routes this device can actually build, in display order — software first, it being
    /// the default and the only one that needs no plane. The offload route needs NDL v2's audio
    /// type (`VideoCaps::audio_plane`); on webOS 4 and below there is no plane to ride and
    /// software is the whole list.
    pub fn available(caps: VideoCaps) -> &'static [Self] {
        if caps.audio_plane {
            &[Self::Software, Self::NdlOpus]
        } else {
            &[Self::Software]
        }
    }
}

/// The one bitrate ceiling this client has. It bounds the manual bitrate AND, through `main`,
/// `punktfunk_core::abr`'s automatic wire-budget climb (`PUNKTFUNK_ABR_MAX_MBPS`) and the startup
/// link-capacity probe's burst target (`PUNKTFUNK_ABR_PROBE_KBPS`) — an Automatic session that
/// could climb past what the manual pick allows would just be a second, hidden setting.
pub const BITRATE_MAX_KBPS: u32 = 200_000;

/// A slider's discrete positions: a closed range walked in fixed steps.
///
/// One value type for the three HDR measurement sliders, so the range, the
/// stop count, the value at a stop and the snap back onto the lattice all come from the same
/// numbers. They have to stay inverses of each other, and spelling each one out per slider is
/// how they stop being.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Lattice {
    pub lo: u16,
    pub hi: u16,
    pub step: u16,
}

impl Lattice {
    /// How many positions the slider has.
    #[must_use]
    pub fn stops(self) -> usize {
        usize::from((self.hi - self.lo) / self.step) + 1
    }

    /// Which position `value` sits at.
    #[must_use]
    pub fn index(self, value: u16) -> usize {
        usize::from((value.clamp(self.lo, self.hi) - self.lo) / self.step)
    }

    /// The value at `stop`, which is clamped into range first.
    #[must_use]
    pub fn value(self, stop: i32) -> u16 {
        let stop = stop.clamp(0, self.stops() as i32 - 1) as u16;
        (self.lo + stop * self.step).min(self.hi)
    }

    /// Where `value` sits along the track, as 0..1.
    #[must_use]
    pub fn fraction(self, value: u16) -> f32 {
        let last = self.stops().saturating_sub(1);
        if last == 0 {
            0.0
        } else {
            self.index(value) as f32 / last as f32
        }
    }

    /// Clamps into range, then rounds to the nearest stop.
    #[must_use]
    pub fn snap(self, value: u16) -> u16 {
        let offset = value.clamp(self.lo, self.hi) - self.lo;
        self.value(i32::from((offset + self.step / 2) / self.step))
    }
}

/// Peak-brightness slider, in nits — and, while calibration is up, the mastering maximum the
/// pattern declares. The ceiling sits well above any panel the app runs on, or the slider ends
/// before the TV starts compressing: a CX measures ~790, a G3 with MLA ~1300, a 2025 G5 ~2400.
pub const HDR_PEAK: Lattice = Lattice {
    lo: 300,
    hi: 4_000,
    step: 10,
};
/// Full-field (frame-average) slider, in nits, and the pattern's declared `MaxFALL` while it is
/// being measured: climbed until a step no longer brightens a full field, where ABL holds it.
/// In use it ends at the measured peak ([`HdrDisplay::frame_avg_range`]).
pub const HDR_FRAME_AVG: Lattice = Lattice {
    lo: 100,
    hi: HDR_PEAK.hi,
    step: 10,
};
/// Black-floor slider, as 10-bit narrow-range PQ luma codes — 64 (zero light) up to 160
/// (about 0.4 nits, a poor edge-lit panel).
///
/// In codes rather than in nits because PQ is perceptually uniform and nits are not: the first
/// few codes above black span several decades of luminance, so a slider stepping through nits
/// would sit on one code for most of its travel while the picture never changed. One step here
/// is always one visible step.
pub const HDR_BLACK: Lattice = Lattice {
    lo: 64,
    hi: 160,
    step: 4,
};

/// The panel's HDR colour volume, as measured by HDR calibration (`runtime::calibration`).
///
/// These are the three luminances of the CTA-861.3 HDR static-metadata block. They travel to the
/// TV (so its tone map onto this panel becomes an identity) and to the host in
/// `Hello::display_hdr`, where punktfunk codes them into the virtual display's EDID — so the game
/// renders to this volume in the first place and nothing has to remap it later. That single
/// source-side tone map is what `HGiG` asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct HdrDisplay {
    /// Small-window peak (`MaxCLL`, and the mastering display's maximum).
    pub peak_nits: u16,
    /// Sustained full-field maximum (`MaxFALL`).
    pub frame_avg_nits: u16,
    /// Black floor, as a 10-bit narrow-range PQ luma code — see [`HDR_BLACK`].
    pub black_code: u16,
}

impl HdrDisplay {
    /// An LG CX's volume: what a TV advertises until HDR calibration has measured its own.
    pub const DEFAULT: Self = Self {
        peak_nits: 800,
        frame_avg_nits: 150,
        black_code: 68,
    };

    /// Every value on its slider's lattice, and the full field never above the small window.
    /// The one place these hold: the stored document, and every calibration step, go through it.
    #[must_use]
    pub fn normalized(self) -> Self {
        let peak = Self {
            peak_nits: HDR_PEAK.snap(self.peak_nits),
            ..self
        };
        Self {
            frame_avg_nits: peak.frame_avg_range().snap(self.frame_avg_nits),
            black_code: HDR_BLACK.snap(self.black_code),
            ..peak
        }
    }

    /// The full-field lattice for this peak: a full field never out-runs a small window.
    #[must_use]
    pub fn frame_avg_range(self) -> Lattice {
        Lattice {
            hi: self.peak_nits,
            ..HDR_FRAME_AVG
        }
    }

    /// The black floor in the 0.0001 cd/m² units the wire carries, never zero: ST.2086 reads a
    /// zero there as "unknown", and a self-emissive panel's real floor is better described by the
    /// smallest luminance the field can express than by no answer at all.
    fn min_luminance_units(self) -> u32 {
        ((crate::core::pq::pq_nits(self.black_code) * 10_000.0).round() as u32).max(1)
    }

    /// HDR10 mastering metadata describing this panel, for NDL and the host alike (see the type).
    ///
    /// The primaries are fixed (P3-D65); only the luminances are this panel's — an LG CX's
    /// until calibrated ([`Self::DEFAULT`]).
    #[must_use]
    pub fn hdr_meta(self) -> punktfunk_core::quic::HdrMeta {
        punktfunk_core::quic::HdrMeta {
            // G, B, R order (ST.2086), 1/50000 chromaticity units — P3-D65, the gamut LG panels
            // cover. BT.2020 would claim colours the panel cannot show, so nothing maps into it.
            display_primaries: [[13_250, 34_500], [7_500, 3_000], [34_000, 16_000]],
            white_point: [15_635, 16_450], // D65
            max_display_mastering_luminance: u32::from(self.peak_nits) * 10_000,
            min_display_mastering_luminance: self.min_luminance_units(),
            max_cll: self.peak_nits,
            max_fall: self.frame_avg_nits,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A full field above the peak comes down to it, and every value lands on its lattice.
    #[test]
    fn normalized_caps_full_field_at_peak() {
        let display = HdrDisplay {
            peak_nits: 805,
            frame_avg_nits: 2_000,
            black_code: 67,
        }
        .normalized();
        assert_eq!(
            (display.peak_nits, display.frame_avg_nits, display.black_code),
            (810, 810, 68)
        );
    }
}
