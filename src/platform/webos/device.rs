//! Runtime device capability detection.
//!
//! This client ships one binary to an open-ended set of TVs — a 2020 CX on webOS 5.6 and a
//! 2025 G5 on webOS 10.3 are both targets, and neither is the last one. Anything that
//! differs per model therefore has to be decided **at runtime**, from what the device
//! actually reports, rather than baked in.
//!
//! One thing deliberately **not** here: CPU codegen. `-C target-cpu` is a compile-time
//! flag, so a single `.ipk` cannot vary it per device — the baseline stays at the oldest
//! supported model and that is simply the cost of one binary. What *can* vary is
//! behaviour, and that is what this module feeds.
//!
//! **Detection is preferred by attempt, not by lookup table.** A table of model names is
//! wrong the day a TV ships that isn't in it. Where a capability can be probed by trying
//! it and handling failure (see `ndl::NdlVideo::load`'s audio fallback), that is always
//! the better mechanism; the facts here are for the decisions that can't be probed
//! cheaply, and for the log line that makes a bug report from an unknown model useful.
//!
//! **NDL generation.** The same runtime library ships v2 on webOS 5+ and a PTS-less,
//! H.264-only v1 on 3.5-4.x. [`ndl_generation`] only encodes the known version ranges; whether
//! the symbols are there is decided by the `dlsym` probe in `ndl` (the second, decisive gate).
use std::sync::OnceLock;

use crate::core::caps::VideoCaps;
use crate::core::media::DecoderBlocked;

/// TV capabilities detected at runtime (best-effort; missing sources fall back safely).
#[derive(Clone, Debug)]
pub struct DeviceInfo {
    /// CPU cores. Diagnostics only — read by nothing but [`Self::log`].
    pub cores: usize,
    /// Major webOS release (5, 6, … 10), when it can be determined.
    pub webos_major: Option<u32>,
    /// Marketing model string, e.g. `OLED65G58LW.DEUQLJP`. Diagnostics only — never
    /// branch on this, see the module docs.
    pub model: Option<String>,
    /// webOS TV SDK version (major, minor) — see [`sdk_version`]. The NDL generation
    /// choice is written against this field, not `webos_major`.
    pub sdk_version: Option<(u32, u32)>,
    /// `otaId` from `getSystemInfo`, e.g. `HE_DTV_W19H_...`. Display-only.
    pub ota_id: Option<String>,
    /// SoC/board codename from `/etc/prefs/properties/machineName`, e.g. `m16p`, `k5lp`.
    pub machine_name: Option<String>,
}

/// webOS publishes these as plain JSON. Readable from a Dev-Mode shell; whether the
/// jailed app can read them varies, so every read is optional.
const OS_INFO: &str = "/var/run/nyx/os_info.json";
const DEVICE_INFO: &str = "/var/run/nyx/device_info.json";
const MACHINE_NAME_FILE: &str = "/etc/prefs/properties/machineName";
/// Present only when the `k5lp`/`k3lp` jailer config is sane — see [`jail_config_broken`].
const RTKMEM_DEVICE: &std::ffi::CStr = c"/dev/rtkmem";

/// Extract JSON field without parser (avoids serde on filesystem source).
fn json_str_field(text: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let rest = text.split_once(&needle)?.1;
    let rest = rest.split_once(':')?.1;
    let rest = rest.trim_start();
    let rest = rest.strip_prefix('"')?;
    let (value, _) = rest.split_once('"')?;
    Some(value.to_string())
}

/// Parses `"4.3.0"` / `"5.2.0"` into `(major, minor)`. Extra segments (patch) are ignored —
/// every version constraint compares major, and minor only where it appears here.
fn parse_sdk_version(text: &str) -> Option<(u32, u32)> {
    let mut parts = text.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().and_then(|m| m.parse().ok()).unwrap_or(0);
    Some((major, minor))
}

/// The webOS release's major from `os_info.json` (`9` = webOS 24).
pub fn webos_major() -> Option<u32> {
    json_str_field(os_info(), "webos_release")
        .and_then(|v| parse_sdk_version(&v))
        .map(|(major, _)| major)
}

/// One cached `os_info.json` text — it can't change under a running app.
fn os_info() -> &'static str {
    static TEXT: OnceLock<String> = OnceLock::new();
    TEXT.get_or_init(|| std::fs::read_to_string(OS_INFO).unwrap_or_default())
}

/// One cached `getSystemInfo` payload for every field read from it: the Luna round-trip is on
/// the startup path and both readers want the same reply.
fn system_info() -> &'static str {
    static PAYLOAD: OnceLock<String> = OnceLock::new();
    PAYLOAD.get_or_init(|| {
        if !super::luna::available() {
            return String::new();
        }
        super::luna::call_capture(
            "luna://com.webos.service.tv.systemproperty/getSystemInfo",
            r#"{"keys":["sdkVersion","otaId","UHD"]}"#,
            super::luna::CALL_TIMEOUT,
        )
        .unwrap_or_default()
    })
}

/// The webOS TV SDK version (`sdkVersion`, not the Open webOS release) — the field
/// [`ndl_generation`] is written against. Resolved once, in precedence
/// order: launch-param override, `os_info.json`'s `webos_release`, then Luna `getSystemInfo`.
///
/// `os_info.json` first because Luna costs a subprocess spawn plus up to `CALL_TIMEOUT` on a TV
/// that never answers, and consumers only read the major, which `webos_release` gives.
pub fn sdk_version() -> Option<(u32, u32)> {
    static SDK_VERSION: OnceLock<Option<(u32, u32)>> = OnceLock::new();
    *SDK_VERSION.get_or_init(|| {
        if let Some(over) = crate::logger::launch_param("webos_sdk") {
            if let Some(v) = parse_sdk_version(over) {
                tracing::info!("webOS SDK version overridden at launch: {over}");
                return Some(v);
            }
            tracing::warn!("webos_sdk launch param {over:?} unparseable — ignoring");
        }
        // Not the same field: `webos_release` is the OS release. Majors agree in practice, which
        // is all any consumer reads — but log it, since `sdk=` is then a guess.
        if let Some((major, _)) = json_str_field(os_info(), "webos_release").and_then(|v| parse_sdk_version(&v)) {
            tracing::info!("assuming SDK major {major} from os_info webos_release");
            return Some((major, 0));
        }
        json_str_field(system_info(), "sdkVersion").and_then(|s| parse_sdk_version(&s))
    })
}

/// The panel's diagonal in inches, from LG's per-model config (`tv.model.moduleInchType`,
/// `"65"` on a 65-inch G5). webOS hands every set the same 1920x1080 surface, so this is the
/// one signal that separates a 48-inch panel from an 83-inch one.
///
/// Its own Luna call rather than a [`system_info`] key: `getSystemInfo` carries no size at all
/// — asked for `screenSize`, `panelSize`, `inch` and `screenType` together it answers none of
/// them (webOS 10.3). A set whose config lacks the key scales as it does today.
pub fn panel_inches() -> Option<u32> {
    static INCHES: OnceLock<Option<u32>> = OnceLock::new();
    *INCHES.get_or_init(|| {
        if !super::luna::available() {
            return None;
        }
        let reply = super::luna::call_capture(
            "luna://com.webos.service.config/getConfigs",
            r#"{"configNames":["tv.model.moduleInchType"]}"#,
            super::luna::CALL_TIMEOUT,
        )
        .ok()?;
        config_digits(&reply, "tv.model.moduleInchType").filter(|n| (24..=120).contains(n))
    })
}

/// The number after `key`, quoted or bare: the config service answers strings for some fields
/// and numbers for others, and which one a given model sends is not worth depending on.
fn config_digits(reply: &str, key: &str) -> Option<u32> {
    let rest = reply.split_once(&format!("\"{key}\""))?.1.split_once(':')?.1;
    rest.trim_start()
        .trim_start_matches('"')
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .ok()
}

/// The TV's UI language as the one-tag BCP-47 list `pf_l10n::set_languages` takes, e.g.
/// `["de-DE"]`, from Luna's settings service. Empty, which reads as English, when the call is
/// unavailable or the reply holds no tag. Resolved once: a Luna round-trip is a subprocess.
pub fn ui_languages() -> &'static [String] {
    static LANGUAGES: OnceLock<Vec<String>> = OnceLock::new();
    LANGUAGES.get_or_init(|| {
        if !super::luna::available() {
            return Vec::new();
        }
        super::luna::call_capture(
            "luna://com.webos.settingsservice/getSystemSettings",
            r#"{"keys":["localeInfo"]}"#,
            super::luna::CALL_TIMEOUT,
        )
        .ok()
        .and_then(|reply| ui_tag(&reply))
        .into_iter()
        .collect()
    })
}

/// `localeInfo.locales.UI` from a `getSystemSettings` reply.
fn ui_tag(reply: &str) -> Option<String> {
    let reply: serde_json::Value = serde_json::from_str(reply).ok()?;
    let tag = reply.pointer("/settings/localeInfo/locales/UI")?.as_str()?;
    (!tag.is_empty()).then(|| tag.to_string())
}

/// `otaId` from Luna's `getSystemInfo`, e.g. `HE_DTV_W19H_...`. Display-only.
fn ota_id() -> Option<String> {
    json_str_field(system_info(), "otaId")
}

/// The panel as the SDL fork reports it. Each field is `None` when the fork could not answer —
/// a stock SDL3, or a set whose compositor does not carry that figure.
#[derive(Copy, Clone, Debug)]
struct Panel {
    size: Option<(u32, u32)>,
    refresh_hz: Option<u32>,
}

/// The panel SIZE only. Probed once on the SDL thread by [`probe_panel`].
///
/// The fork's panel rate is a whole number from the TV's config and is only logged: `native_mode`
/// dials [`NATIVE_MHZ`].
///
/// `Some(None)` is "fork was asked, could not answer"; `None` is "not probed yet".
static PANEL_SIZE: OnceLock<Option<(u32, u32)>> = OnceLock::new();

/// The rate [`native_mode`] dials, in millihertz. Set beside [`PANEL_SIZE`].
static NATIVE_MHZ: OnceLock<u32> = OnceLock::new();

/// Probes the SDL fork for the panel's real size and rate, caching the size for [`native_mode`],
/// and with it the rate to dial. `plane_hz` is the app plane's rate from SDL's display mode.
///
/// **Call once from the SDL video thread, after the video subsystem is up.** Both fork calls
/// read compositor state, and [`native_mode`] runs on the connect thread — thus the cache.
pub fn probe_panel(plane_hz: f32) {
    let _ = NATIVE_MHZ.set(native_millihz(plane_hz));
    let probed = sdl_webos_panel();
    let _ = PANEL_SIZE.set(probed.size);
    match probed.size {
        Some((w, h)) => tracing::info!(
            "panel (SDL fork): {w}x{h}, {}",
            probed
                .refresh_hz
                .map_or_else(|| "rate unavailable".to_string(), |r| format!("{r}Hz")),
        ),
        None => tracing::info!("panel: SDL fork reports no resolution — falling back to Luna's UHD flag"),
    }
}

/// Calls into the SDL fork. Separate from [`probe_panel`] to keep caching and FFI apart.
fn sdl_webos_panel() -> Panel {
    let Ok(fns) = super::sdl_webos::fns() else {
        return Panel {
            size: None,
            refresh_hz: None,
        };
    };
    let (mut w, mut h, mut rate) = (0i32, 0i32, 0i32);
    // SAFETY: three valid out-pointers to locals; both entry points are documented as filling
    // them only on a `true` return, and the caller is the SDL video thread.
    let (got_size, got_rate) = unsafe { ((fns.panel_resolution)(&mut w, &mut h), (fns.refresh_rate)(&mut rate)) };
    Panel {
        size: (got_size && w > 0 && h > 0).then_some((w as u32, h as u32)),
        refresh_hz: (got_rate && rate > 0).then_some(rate as u32),
    }
}

/// The rate Native dials, in millihertz: `plane_hz` where that rounds to 60, 59.94 say, and a
/// whole 60 anywhere else.
fn native_millihz(plane_hz: f32) -> u32 {
    let mhz = (plane_hz * 1000.0).round() as u32;
    if (59_500..60_500).contains(&mhz) {
        mhz
    } else {
        60_000
    }
}

/// The panel's own stream mode — what the shared settings document's `0` ("Native") and
/// `match_window` resolve to at connect, as the desktop clients resolve them to the monitor.
///
/// The size comes from the SDL fork ([`probe_panel`]), or, where it cannot answer, from
/// `getSystemInfo`'s `UHD` flag as before; an unanswered query reads as 1080p, which streams
/// rather than failing the handshake with a 0×0 request.
///
/// The rate is the app plane's exact one while that is a 60 Hz rate ([`native_millihz`]). It
/// stays 60 where the plane or the panel runs faster: 120 is something the user picks, never
/// something a 120 Hz panel starts dialling on its own.
pub fn native_mode() -> punktfunk_core::config::Mode {
    let probed = PANEL_SIZE.get().copied().unwrap_or_else(|| {
        // Not expected; `runtime::stream`'s bring-up probes before this runs. Worth a warn because
        // the fallback silently answers 1080p-or-4K either way — no other signal for a wrong mode.
        tracing::warn!("native mode asked for before the panel was probed — using Luna's UHD flag");
        None
    });
    let (width, height) = probed.unwrap_or_else(|| {
        let uhd = json_str_field(system_info(), "UHD");
        tracing::info!("panel: UHD={}", uhd.as_deref().unwrap_or("unknown"));
        if uhd.as_deref() == Some("true") {
            (3840, 2160)
        } else {
            (1920, 1080)
        }
    });
    let mhz = NATIVE_MHZ.get().copied().unwrap_or(60_000);
    tracing::info!("native mode {width}x{height}@{}", punktfunk_core::config::hz_label(mhz));
    punktfunk_core::config::Mode::exact(width, height, mhz)
}

/// SoC/board codename (`/etc/prefs/properties/machineName`, e.g. `m16p`, `k5lp`), read only for
/// per-board workarounds (see [`jail_config_broken`]). Never a lookup key for anything
/// beyond that narrow set of on-device-verified quirks — see the module docs.
pub fn machine_name() -> Option<String> {
    static MACHINE_NAME: OnceLock<Option<String>> = OnceLock::new();
    MACHINE_NAME
        .get_or_init(|| {
            std::fs::read_to_string(MACHINE_NAME_FILE)
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .clone()
}

/// The board of the LG G6 (2026, webOS 26), the one TV the two 4K120 measures below were tried on.
const G6_BOARD: &str = "o26";

/// Slices per picture to ask the host for. NVENC spreads a picture over several encoder engines
/// only toward a client that takes one slice per engine. `None` keeps single-slice pictures.
/// The `slices` launch param tries it on another TV.
pub fn decoder_slices() -> Option<u8> {
    static SLICES: OnceLock<Option<u8>> = OnceLock::new();
    *SLICES.get_or_init(|| match crate::logger::launch_param("slices") {
        Some(over) => {
            let slices = over.parse().ok().filter(|n| (2..=4).contains(n));
            tracing::info!("slices per picture overridden at launch: {over} -> {slices:?}");
            slices
        }
        None => (machine_name().as_deref() == Some(G6_BOARD)).then_some(2),
    })
}

/// Whether a decoder that falls behind is skipped ahead (`ndl::v2::guard`). Its limits come from
/// one TV's memory use, so other TVs need the `backlog_guard=1` launch param; `0` turns it off.
pub fn backlog_guard() -> bool {
    static GUARD: OnceLock<bool> = OnceLock::new();
    *GUARD.get_or_init(|| match crate::logger::launch_param("backlog_guard") {
        Some(over) => over == "1",
        None => machine_name().as_deref() == Some(G6_BOARD),
    })
}

/// Whether this machine's jailer config is known-broken for direct-media access: on `k5lp`/`k3lp`,
/// a broken config leaves `/dev/rtkmem` unreadable and NDL v1 cannot reach the decoder.
pub fn jail_config_broken() -> bool {
    static BROKEN: OnceLock<bool> = OnceLock::new();
    *BROKEN.get_or_init(|| {
        let Some(name) = machine_name() else {
            return false;
        };
        if name != "k5lp" && name != "k3lp" {
            return false;
        }
        // SAFETY: a C string literal is valid and NUL-terminated for the duration of the call.
        unsafe { libc::access(RTKMEM_DEVICE.as_ptr(), libc::R_OK) != 0 }
    })
}

/// Refuses a decoder load on a TV whose sandbox hides the decoder's device. A refusal with a
/// reason beats the black screen the load would give.
pub fn ensure_jail_ok() -> anyhow::Result<()> {
    if jail_config_broken() {
        return Err(DecoderBlocked {
            machine: machine_name().unwrap_or_else(|| "unknown".into()),
        }
        .into());
    }
    Ok(())
}

/// Which NDL `DirectMedia` generation to *try*, from the known version ranges (v2 at `>=5`,
/// v1 at `>=3.5,<5`). Unknown defaults to `V2` — today's behaviour,
/// kept for every working device, including ones where Luna is unavailable. No fallback between
/// the two; `ndl`'s module docs say why.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NdlGeneration {
    /// webOS 3.5-4.x: `NDL_DirectVideoOpen/SetCallback/SetArea/PlayWithCallback/Close`.
    /// H.264-only, SDR, no PTS input.
    V1,
    /// webOS 5+: `NDL_DirectVideoPlay(buffer, size, pts)` and friends. Today's behaviour.
    V2,
}

pub fn ndl_generation() -> NdlGeneration {
    static GENERATION: OnceLock<NdlGeneration> = OnceLock::new();
    *GENERATION.get_or_init(|| match sdk_version() {
        Some((major, _)) if major < 5 => NdlGeneration::V1,
        _ => NdlGeneration::V2,
    })
}

/// What this device may offer, from [`ndl_generation`]. Published once through
/// `services::tv_store::install` so the wire, the UI and settings load can't disagree.
pub fn video_caps() -> VideoCaps {
    match ndl_generation() {
        // Decoder-wide, NOT clamped to the Opus plane's stereo: the plane is one of two audio
        // routes and the SDL one carries widths it has no mode for. The plane's own ceiling is a
        // per-ROUTE clamp applied at connect (`core::model::AudioRoutePref::max_channels`) — a
        // global one here silently took 5.1 away from a route that can play it.
        NdlGeneration::V2 => VideoCaps::FULL,
        NdlGeneration::V1 => VideoCaps::H264_SDR,
    }
}

impl DeviceInfo {
    pub fn detect() -> Self {
        let cores = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
        let webos_major = webos_major();
        let model = std::fs::read_to_string(DEVICE_INFO)
            .ok()
            .and_then(|t| json_str_field(&t, "product_id"));
        Self {
            cores,
            webos_major,
            model,
            sdk_version: sdk_version(),
            ota_id: ota_id(),
            machine_name: machine_name(),
        }
    }

    /// Log device details at startup — the primary triage artifact for a report from a model
    /// neither developer owns: which webOS, which `SoC`, which NDL generation, jail check ok.
    pub fn log(&self) {
        tracing::info!(
            "device: cores={} webos={} model={} panel={} sdk={} ota={} machine={} ndl_gen={:?} \
             jail_broken={}",
            self.cores,
            self.webos_major
                .map_or_else(|| "unknown".to_string(), |v| v.to_string()),
            self.model.as_deref().unwrap_or("unknown"),
            panel_inches().map_or_else(|| "unknown".to_string(), |i| format!("{i}in")),
            self.sdk_version
                .map_or_else(|| "unknown".to_string(), |(maj, min)| format!("{maj}.{min}")),
            self.ota_id.as_deref().unwrap_or("unknown"),
            self.machine_name.as_deref().unwrap_or("unknown"),
            ndl_generation(),
            jail_config_broken(),
        );
    }
}

/// Process CPU time (user+sys clock ticks, see [`clock_ticks_per_sec`]) and resident
/// memory (bytes), for the stats overlay's CPU/RAM line. Plain `/proc/self` reads.
pub fn process_cpu_mem() -> Option<(u64, u64)> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    // `comm` (field 2) may contain spaces/parens, so split after the last ')'.
    let after_comm = stat.rsplit_once(')')?.1;
    let mut fields = after_comm.split_whitespace();
    let utime: u64 = fields.nth(11)?.parse().ok()?;
    let stime: u64 = fields.next()?.parse().ok()?;

    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    let rss_pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64; // SAFETY: no pointers

    Some((utime + stime, rss_pages * page_size))
}

/// Clock ticks per second, for converting [`process_cpu_mem`]'s ticks to seconds.
pub fn clock_ticks_per_sec() -> u64 {
    (unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as u64).max(1) // SAFETY: no pointers
}

#[cfg(test)]
mod tests {
    use super::{config_digits, native_millihz, ui_tag};

    /// A 60 Hz plane is dialled at its exact rate. A faster panel is still dialled at 60, and so
    /// is a compositor that states no rate.
    #[test]
    fn native_dials_the_exact_rate_of_a_60_hz_plane() {
        for (plane_hz, mhz) in [
            (59.94, 59_940),
            (60.0, 60_000),
            (0.0, 60_000),
            (50.0, 60_000),
            (119.88, 60_000),
            (120.0, 60_000),
        ] {
            assert_eq!(native_millihz(plane_hz), mhz, "{plane_hz}");
        }
    }

    #[test]
    fn a_config_number_is_read_quoted_or_bare() {
        let quoted = r#"{"configs":{"tv.model.moduleInchType":"65"}}"#;
        let bare = r#"{"configs":{"tv.model.moduleInchType":48}}"#;
        assert_eq!(config_digits(quoted, "tv.model.moduleInchType"), Some(65));
        assert_eq!(config_digits(bare, "tv.model.moduleInchType"), Some(48));
        assert_eq!(config_digits(r#"{"configs":{}}"#, "tv.model.moduleInchType"), None);
    }

    #[test]
    fn the_ui_language_is_read_from_the_locale_settings() {
        let reply = r#"{"returnValue":true,"settings":{"localeInfo":{"locales":{"UI":"de-DE","TV":"en-US"}}}}"#;
        assert_eq!(ui_tag(reply).as_deref(), Some("de-DE"));
        // webOS writes Chinese with its script, which picks Simplified or Traditional.
        for tag in ["ja-JP", "ko-KR", "zh-Hans-CN", "zh-Hant-TW", "zh-Hant-HK"] {
            let reply = format!(r#"{{"settings":{{"localeInfo":{{"locales":{{"UI":"{tag}"}}}}}}}}"#);
            assert_eq!(ui_tag(&reply).as_deref(), Some(tag));
        }
        for none in [
            r#"{"returnValue":false}"#,
            r#"{"settings":{"localeInfo":{"locales":{"UI":""}}}}"#,
            "not json",
            "",
        ] {
            assert_eq!(ui_tag(none), None, "{none:?}");
        }
    }
}
