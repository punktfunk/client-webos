//! The settings document, in punktfunk's shared shape.
//!
//! `settings.json` persists [`pf_client_core::trust::Settings`] — the same struct the desktop
//! shells, the session binary and the Android client write, and this client's in-memory
//! [`Settings`] is that struct too: ONE stored schema, presented by the shared gamepad shell,
//! which speaks `trust::Settings` natively and therefore needs no conversion at all. What lives
//! here is the rest — host records, row keys, the profile catalog and the launch merge.
//!
//! Anything punktfunk has no field for rides in `trust::Settings::extra`, a `#[serde(flatten)]`
//! map that every writer round-trips untouched. That is what keeps a TV-only row — HDR
//! calibration, the audio route — from either being dropped by another client or forced into the
//! shared struct. Android's platform rows use the same mechanism.
//!
//! ⚠ Two in-memory views of one file can drift within a session. The shell re-reads through
//! `SettingsStore::load` before every mutation, and the menu reloads the document on every entry;
//! nothing here can enforce that.

use pf_client_core::trust;

use pf_client_core::presets;
use punktfunk_core::client::PqPin;

use crate::core::model::{Persisted, DESKTOP_PIN_ID};
use crate::core::settings::TvSettings;
use pf_client_core::trust::Settings;

/// The shell's copy of a host record: the shared half, verbatim (plan D8).
pub fn to_shared_host(h: &crate::core::model::KnownHost) -> trust::KnownHost {
    h.shared.clone()
}

/// The shell's stable row key for a host: its pinned fingerprint, else `addr:port`
/// (`pf_console_ui::HostRow::key`, the desktop's rule — the two must agree or a link copied
/// on one client names nothing on the other).
///
/// Every host-scoped command the shell raises (Forget, Wake, Edit, the clipboard toggle)
/// carries this string and nothing else, so [`find_known`] has to invert it. That is the
/// whole reason both live here, ungated, where `task test` can actually run them.
pub fn host_key(fp_hex: &str, addr: &str, port: u16) -> String {
    if fp_hex.is_empty() {
        format!("{addr}:{port}")
    } else {
        fp_hex.to_string()
    }
}

/// [`host_key`] for a record this client holds.
pub fn known_host_key(h: &crate::core::model::KnownHost) -> String {
    host_key(&h.fp_hex, &h.addr, h.port)
}

/// The record a shell row key addresses, or `None` if it names no host this client knows.
///
/// A pinned-profile card's key is `<host key>\0<profile id>` (`console::model` mints one per pin
/// from `Persisted::profiles`). The card addresses its host, so the suffix is trimmed.
pub fn find_known(hosts: &[crate::core::model::KnownHost], key: &str) -> Option<usize> {
    let key = key.split('\0').next().unwrap_or(key);
    hosts.iter().position(|h| known_host_key(h) == key)
}

/// The store a library id belongs to — the `steam` of `steam:570`.
///
/// `GameEntry::id` is store-qualified by contract (see its doc); the shell prints this as the
/// card's store line. An id with no prefix yields the whole id rather than an empty string,
/// which reads as "unknown store" instead of a blank.
pub fn store_of(id: &str) -> &str {
    id.split_once(':').map_or(id, |(store, _)| store)
}

/// A pinned fingerprint as the lowercase hex the shell's rows and links carry.
pub fn hex(bytes: [u8; 32]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::with_capacity(64), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// The inverse: a fingerprint the shell handed back, or `None` for anything that is not
/// exactly 32 bytes of hex.
///
/// Strict on purpose. This is the pin a session is verified against, so a short, odd-length or
/// non-hex string has to fail rather than silently produce a shorter key that would either be
/// rejected on the wire or — worse — compared against the wrong thing.
pub fn parse_fp(fp_hex: &str) -> Option<[u8; 32]> {
    if fp_hex.len() != 64 {
        return None;
    }
    let bytes: Vec<u8> = (0..64)
        .step_by(2)
        .filter_map(|i| u8::from_str_radix(fp_hex.get(i..i + 2)?, 16).ok())
        .collect();
    bytes.try_into().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Host records reach the shell named and reachable, with `paired` following the fingerprint
    /// and the hex being the full 32 bytes.
    #[test]
    fn hosts_convert_for_the_shell() {
        let mut paired = crate::core::model::KnownHost {
            shared: trust::KnownHost {
                name: "desk".into(),
                addr: "192.168.1.5".into(),
                port: 47_989,
                mgmt_port: Some(47_990),
                ..Default::default()
            },
            ..Default::default()
        };
        paired.set_fingerprint([0xab; 32]);
        let h = to_shared_host(&paired);
        assert_eq!(
            (h.name.as_str(), h.addr.as_str(), h.port),
            ("desk", "192.168.1.5", 47_989)
        );
        assert_eq!(h.mgmt_port, Some(47_990));
        assert!(h.paired);
        assert_eq!(h.fp_hex, "ab".repeat(32), "32 bytes is 64 hex chars");
        assert_eq!(paired.fingerprint(), Some([0xab; 32]), "the pin decodes back");
        // The record carries a stable id now, minted once: the same answer every call.
        assert!(h.id.is_some(), "a saved record has an id");
        assert_eq!(to_shared_host(&paired).id, h.id, "same host, same answer");

        let unpaired = crate::core::model::KnownHost {
            shared: trust::KnownHost {
                fp_hex: String::new(),
                paired: false,
                ..paired.shared.clone()
            },
            ..paired
        };
        let h = to_shared_host(&unpaired);
        assert!(!h.paired, "no fingerprint means not paired");
        assert!(h.fp_hex.is_empty());
    }

    /// The shell addresses hosts by row key alone, so every key this client mints must lead
    /// back to the record it came from — a miss is a Forget or a Wake that silently does
    /// nothing. Both spellings, and the pinned-card suffix the shell may append.
    #[test]
    fn row_keys_invert_to_their_host() {
        let mut paired = crate::core::model::KnownHost {
            shared: trust::KnownHost {
                name: "desk".into(),
                addr: "192.168.1.5".into(),
                port: 47_989,
                ..Default::default()
            },
            ..Default::default()
        };
        paired.set_fingerprint([0xab; 32]);
        let unpaired = crate::core::model::KnownHost {
            shared: trust::KnownHost {
                name: "typed".into(),
                addr: "10.0.0.9".into(),
                port: 47_989,
                ..Default::default()
            },
            ..Default::default()
        };
        let hosts = vec![paired.clone(), unpaired.clone()];

        assert_eq!(known_host_key(&paired), "ab".repeat(32), "paired keys on its pin");
        assert_eq!(
            known_host_key(&unpaired),
            "10.0.0.9:47989",
            "unpaired keys on addr:port"
        );
        assert_eq!(find_known(&hosts, &known_host_key(&paired)), Some(0));
        assert_eq!(find_known(&hosts, &known_host_key(&unpaired)), Some(1));
        // A pinned profile card rides its host's key behind a NUL.
        let pinned = format!("{}\0work", known_host_key(&paired));
        assert_eq!(find_known(&hosts, &pinned), Some(0), "the card resolves to its host");
        assert_eq!(find_known(&hosts, "nothing"), None);
    }

    /// The pin the shell hands back has to survive the round trip exactly, and anything that
    /// is not a whole fingerprint has to be refused rather than truncated — this is the value
    /// a session is verified against.
    #[test]
    fn fingerprints_round_trip_and_refuse_junk() {
        let fp = [0xab; 32];
        assert_eq!(parse_fp(&hex(fp)), Some(fp));
        assert_eq!(parse_fp(""), None, "an unpaired row carries no pin");
        assert_eq!(parse_fp(&"ab".repeat(31)), None, "62 hex chars is not a fingerprint");
        assert_eq!(parse_fp(&"zz".repeat(32)), None, "not hex at all");
    }

    /// The card's store line comes off the id, and an id without a prefix must not read blank.
    #[test]
    fn store_comes_off_the_id() {
        assert_eq!(store_of("steam:570"), "steam");
        assert_eq!(store_of("custom:my-thing"), "custom");
        assert_eq!(store_of("bare"), "bare");
    }
}

/// The settings one launch runs with: the global document with the resolved profile applied
/// — one-off ?? per-title ?? host default, the shared resolver's own precedence — then this
/// set's caps. The Desktop card is a title like any other (`DESKTOP_PIN_ID`). The single merge
/// point every launch goes through.
pub fn launch_settings(
    state: &Persisted,
    fp_hex: &str,
    addr: &str,
    port: u16,
    launch: Option<&str>,
    one_off: Option<&str>,
) -> Settings {
    let id = launch.unwrap_or(DESKTOP_PIN_ID);
    // By pin: at a shared address, the other OS of a dual-boot box has bindings of its own.
    let host = crate::core::model::resolve_known(&state.known_hosts, fp_hex, addr, port).map(|i| &state.known_hosts[i]);
    let per_title = host.and_then(|h| h.game_profile(id));
    let bound = host.and_then(|h| h.preset_id.as_deref());
    let catalog = presets::PresetsFile {
        version: presets::PRESETS_VERSION,
        presets: state.profiles.clone(),
    };
    let profile = trust::resolve_preset(&catalog, bound, per_title, one_off);
    let global = &state.settings;
    let mut settings = profile
        .as_ref()
        .map_or_else(|| global.clone(), |p| p.overrides.apply(global));
    settings.clamp_to_caps();
    settings
}

/// Point a host's default at a catalog profile, or clear it. Refuses an id the catalog does not
/// hold: the record must never name a profile nothing resolves. Reports whether it changed.
pub fn bind_host_profile(state: &mut Persisted, key: &str, profile_id: Option<String>) -> bool {
    if let Some(id) = &profile_id {
        if !state.profiles.iter().any(|p| p.id == *id) {
            tracing::warn!(%id, "bind to a profile this document does not hold");
            return false;
        }
    }
    let Some(i) = find_known(&state.known_hosts, key) else {
        tracing::warn!(%key, "profile bind for an unknown host");
        return false;
    };
    let host = &mut state.known_hosts[i];
    if host.preset_id == profile_id {
        return false;
    }
    host.preset_id = profile_id;
    true
}

/// Pin or unpin one profile card on a host. Appends in press order; idempotent, so a repeat
/// inside one refresh cannot double a card. Reports whether it changed.
pub fn set_pin(state: &mut Persisted, key: &str, profile_id: String, pin: bool) -> bool {
    let Some(i) = find_known(&state.known_hosts, key) else {
        tracing::warn!(%key, "pin toggle for an unknown host");
        return false;
    };
    let pins = &mut state.known_hosts[i].pinned_presets;
    let had = pins.contains(&profile_id);
    if pin && !had {
        pins.push(profile_id);
    } else if !pin && had {
        pins.retain(|id| *id != profile_id);
    } else {
        return false;
    }
    true
}

/// Save (`None` clears) the host profile this TV plays as on a host. A seat profile on the box,
/// not a settings profile from the catalog. Reports whether it changed.
pub fn set_profile(state: &mut Persisted, key: &str, profile: Option<pf_client_core::profiles::ProfilePick>) -> bool {
    let Some(i) = find_known(&state.known_hosts, key) else {
        tracing::warn!(%key, "profile pick for an unknown host");
        return false;
    };
    let host = &mut state.known_hosts[i];
    if host.profile == profile {
        return false;
    }
    host.profile = profile;
    true
}

/// Drop one profile and every binding or pin that named it: the record never names a profile
/// nothing resolves. Reports whether it changed.
pub fn delete_profile(state: &mut Persisted, id: &str) -> bool {
    let before = state.profiles.len();
    state.profiles.retain(|p| p.id != id);
    if state.profiles.len() == before {
        return false;
    }
    for h in &mut state.known_hosts {
        if h.preset_id.as_deref() == Some(id) {
            h.preset_id = None;
        }
        h.game_presets.retain(|_, p| p != id);
        h.pinned_presets.retain(|p| p != id);
    }
    true
}

/// Save a host this TV just paired with, merged by `upsert_known_host`. Nothing else in the
/// document changes: a new host gets no settings profile.
pub fn remember_host(state: &mut Persisted, record: crate::core::model::KnownHost) {
    crate::core::model::upsert_known_host(&mut state.known_hosts, record);
}

/// Drops a host's pins, P-256 and ML-DSA-87, and keeps the record: the next connect asks for a
/// PIN again, and the row's key changes with its fingerprint. Reports whether a record matched.
pub fn unpair_host(state: &mut Persisted, key: &str) -> bool {
    let Some(i) = find_known(&state.known_hosts, key) else {
        tracing::warn!(%key, "unpair for an unknown host");
        return false;
    };
    state.known_hosts[i].unpair();
    true
}

/// The record named `name`, the host's P-256 fingerprint as hex, by the shared identity rule
/// ([`trust::same_pin`]).
pub fn record_named<'a>(state: &'a Persisted, name: &str) -> Option<&'a crate::core::model::KnownHost> {
    state
        .known_hosts
        .iter()
        .find(|h| trust::same_pin(&h.fp_hex, name) == Some(true))
}

/// Holds `pin` as the ML-DSA-87 pin of the record named `name`. Reports whether it changed:
/// a host no record names keeps nothing.
pub fn keep_pq_pin(state: &mut Persisted, name: &str, pin: PqPin) -> bool {
    let Some(h) = state
        .known_hosts
        .iter_mut()
        .find(|h| trust::same_pin(&h.fp_hex, name) == Some(true))
    else {
        return false;
    };
    if h.pq() == Some(pin) {
        return false;
    }
    h.set_pq(Some(pin));
    true
}

/// Once per document, bring it to Desktop mouse mode, this client's default: a stored Capture
/// turns Desktop, and each profile still exactly as older builds seeded it for a new host's
/// Desktop card goes, with its bindings. A seed is named `Desktop` or `Desktop N`, overrides the
/// mouse mode to desktop and nothing else, and is named by no binding but a `DESKTOP_PIN_ID` one.
/// Other profiles keep their mouse mode. Reports whether the document changed.
pub fn migrate_mouse_mode(state: &mut Persisted) -> bool {
    if std::mem::replace(&mut state.mouse_mode_migrated, true) {
        return false;
    }
    let desktop = trust::MouseMode::Desktop.as_name();
    if state.settings.mouse_mode == trust::MouseMode::Capture.as_name() {
        state.settings.mouse_mode = desktop.into();
    }
    let seed = presets::SettingsOverlay {
        mouse_mode: Some(desktop.into()),
        ..Default::default()
    };
    let seeds: Vec<String> = state
        .profiles
        .iter()
        .filter(|p| {
            let named = p.name == "Desktop"
                || p.name
                    .strip_prefix("Desktop ")
                    .is_some_and(|n| n.parse::<u32>().is_ok());
            let untouched = p.overrides == seed && p.accent.is_none() && p.extra.is_empty();
            let desktop_only = state.known_hosts.iter().all(|h| {
                h.preset_id.as_deref() != Some(p.id.as_str())
                    && !h.pinned_presets.contains(&p.id)
                    && h.game_presets
                        .iter()
                        .all(|(game, id)| *id != p.id || game == DESKTOP_PIN_ID)
            });
            named && untouched && desktop_only
        })
        .map(|p| p.id.clone())
        .collect();
    for id in &seeds {
        delete_profile(state, id);
    }
    true
}

#[cfg(test)]
mod launch_tests {
    use super::*;
    use pf_client_core::presets::StreamPreset;

    /// The one host every test in here uses, at the address they all assert against.
    fn host_record() -> crate::core::model::KnownHost {
        crate::core::model::KnownHost {
            shared: trust::KnownHost {
                addr: "10.0.0.2".into(),
                port: 47989,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn state_with(profile: StreamPreset, bind: impl FnOnce(&mut crate::core::model::KnownHost)) -> Persisted {
        let mut host = host_record();
        bind(&mut host);
        let mut state = Persisted::default();
        state.known_hosts.push(host);
        state.profiles.push(profile);
        state
    }

    fn paired(fp: u8) -> crate::core::model::KnownHost {
        let mut h = host_record();
        h.set_fingerprint([fp; 32]);
        h
    }

    /// A dial's pin lands on the record its name matches, in either hex case, and never on the
    /// other OS of a dual-boot box at the same address. A name no record holds keeps nothing.
    #[test]
    fn a_kept_pin_lands_on_the_record_its_name_matches() {
        let mut state = Persisted {
            known_hosts: vec![paired(0x11), paired(0xab)],
            ..Default::default()
        };
        let pin = PqPin::Pending([0x33; 32]);
        assert!(keep_pq_pin(&mut state, &"AB".repeat(32), pin));
        assert_eq!(state.known_hosts[1].pq(), Some(pin));
        assert_eq!(state.known_hosts[0].pq(), None, "the other OS keeps none");
        assert!(!keep_pq_pin(&mut state, &"ab".repeat(32), pin), "unchanged");

        let confirmed = PqPin::Confirmed([0x33; 32]);
        assert!(keep_pq_pin(&mut state, &"ab".repeat(32), confirmed));
        let held = |name: &str| record_named(&state, name).and_then(|h| h.pq());
        assert_eq!(held(&"ab".repeat(32)), Some(confirmed));
        assert!(!keep_pq_pin(&mut state, &"44".repeat(32), pin));
        assert!(record_named(&state, &"44".repeat(32)).is_none());
    }

    /// Unpairing drops both pins and keeps the record.
    #[test]
    fn unpair_clears_both_pins() {
        let mut state = Persisted {
            known_hosts: vec![paired(0x11)],
            ..Default::default()
        };
        assert!(keep_pq_pin(&mut state, &"11".repeat(32), PqPin::Confirmed([0x33; 32])));
        assert!(unpair_host(&mut state, &"11".repeat(32)));
        let h = &state.known_hosts[0];
        assert!(!h.is_paired() && !h.paired);
        assert_eq!((h.pq(), h.pq_pin.as_str(), h.pq_confirmed), (None, "", false));
        assert_eq!(h.addr, "10.0.0.2", "the record stays");
        assert!(
            !unpair_host(&mut state, &"11".repeat(32)),
            "its key changed with the pin"
        );
    }

    /// The gamepad shell's two profile writes: a pin toggles once per press and a card key
    /// (`host\0profile`) addresses the host; the default bind refuses an unknown profile.
    #[test]
    fn pins_and_host_bindings_write_the_record_once() {
        let profile = StreamPreset::new("Work");
        let pid = profile.id.clone();
        let mut state = state_with(profile, |_| {});
        let key = known_host_key(&state.known_hosts[0]);
        assert!(set_pin(&mut state, &key, pid.clone(), true));
        assert!(!set_pin(&mut state, &key, pid.clone(), true), "a repeat is a no-op");
        assert_eq!(state.known_hosts[0].pinned_presets, vec![pid.clone()]);
        let card_key = format!("{key}\0{pid}");
        assert!(set_pin(&mut state, &card_key, pid.clone(), false));
        assert!(state.known_hosts[0].pinned_presets.is_empty());
        assert!(!bind_host_profile(&mut state, &key, Some("nothing".into())));
        assert!(bind_host_profile(&mut state, &key, Some(pid.clone())));
        assert_eq!(state.known_hosts[0].preset_id.as_deref(), Some(pid.as_str()));
        assert!(bind_host_profile(&mut state, &key, None));
        assert!(!set_pin(&mut state, "10.9.9.9:1", pid, true), "unknown host");
    }

    /// The picker's save writes the record once, through a card key too; `None` clears it.
    #[test]
    fn a_profile_pick_writes_the_record_once() {
        let mut state = state_with(StreamPreset::new("Work"), |_| {});
        let key = known_host_key(&state.known_hosts[0]);
        let pick = Some(pf_client_core::profiles::ProfilePick {
            id: "kid".into(),
            display_name: "Kid".into(),
            remember: true,
            ..Default::default()
        });
        assert!(set_profile(&mut state, &format!("{key}\0p1"), pick.clone()));
        assert!(!set_profile(&mut state, &key, pick.clone()), "a repeat is a no-op");
        assert_eq!(state.known_hosts[0].profile, pick);
        assert!(set_profile(&mut state, &key, None));
        assert!(state.known_hosts[0].profile.is_none());
        assert!(!set_profile(&mut state, "10.9.9.9:1", pick), "unknown host");
    }

    /// Deleting a profile takes its default bind, title bind and pin with it; an unknown id
    /// changes nothing.
    #[test]
    fn deleting_a_profile_clears_every_name_of_it() {
        let profile = StreamPreset::new("Work");
        let pid = profile.id.clone();
        let mut state = state_with(profile, |h| {
            h.preset_id = Some(pid.clone());
            h.bind_game_preset("doom", Some(&pid));
            h.pinned_presets.push(pid.clone());
        });
        assert!(!delete_profile(&mut state, "nothing"));
        assert!(delete_profile(&mut state, &pid));
        assert!(state.profiles.is_empty());
        let h = &state.known_hosts[0];
        assert!(h.preset_id.is_none());
        assert!(h.game_presets.is_empty());
        assert!(h.pinned_presets.is_empty());
    }

    /// A title binding beats the host's default; a dangling id falls through to it.
    #[test]
    fn launch_follows_the_shared_precedence() {
        let mut title_profile = StreamPreset::new("Doom");
        title_profile.overrides.bitrate_kbps = Some(12_000);
        let tid = title_profile.id.clone();
        let mut host_profile = StreamPreset::new("Work");
        host_profile.overrides.bitrate_kbps = Some(34_000);
        let hid = host_profile.id.clone();
        let mut state = state_with(title_profile, |h| {
            h.bind_game_preset("doom", Some(&tid));
        });
        state.profiles.push(host_profile);
        state.known_hosts[0].preset_id = Some(hid);
        state.settings.mouse_mode = "capture".into();

        let doom = launch_settings(&state, "", "10.0.0.2", 47989, Some("doom"), None);
        assert_eq!(doom.bitrate_kbps, 12_000);
        let other = launch_settings(&state, "", "10.0.0.2", 47989, Some("quake"), None);
        assert_eq!(other.bitrate_kbps, 34_000, "the host default covers an unbound title");
        let desktop = launch_settings(&state, "", "10.0.0.2", 47989, None, None);
        assert_eq!(desktop.bitrate_kbps, 34_000, "the host default covers the desktop card");
        assert!(desktop.cursor_capture(), "the desktop card keeps the global capture");
        assert!(other.cursor_capture(), "a game keeps the global capture");

        state.known_hosts[0].bind_game_preset("doom", Some("gone"));
        let dangling = launch_settings(&state, "", "10.0.0.2", 47989, Some("doom"), None);
        assert_eq!(
            dangling.bitrate_kbps, 34_000,
            "a dangling title binding falls back to the host default"
        );
    }

    /// A preset's `host_screen` survives the document and reaches the launch, which turns it
    /// into the connect's screen wish; the global settings never hold one.
    #[test]
    fn a_preset_host_screen_round_trips_to_the_launch() {
        let mut couch = StreamPreset::new("Couch");
        couch.overrides.host_screen = Some("second".into());
        let pid = couch.id.clone();
        let state = state_with(couch, |h| h.preset_id = Some(pid));
        let json = serde_json::to_value(&state).unwrap();
        assert!(json["settings"].get("host_screen").is_none(), "no global value");
        let state: Persisted = serde_json::from_value(json).unwrap();
        let settings = launch_settings(&state, "", "10.0.0.2", 47989, None, None);
        assert_eq!(settings.host_screen, "second");
    }

    /// The Desktop card streams in the Mouse mode setting: the global value, else a profile's.
    #[test]
    fn the_desktop_card_follows_the_mouse_mode() {
        let mut pointer = StreamPreset::new("Pointer");
        pointer.overrides.mouse_mode = Some("desktop".into());
        let pid = pointer.id.clone();
        let mut state = state_with(pointer, |_| {});
        let capture = |s: &Persisted| launch_settings(s, "", "10.0.0.2", 47989, None, None).cursor_capture();
        state.settings.mouse_mode = "capture".into();
        assert!(capture(&state), "the global Capture");
        state.settings.mouse_mode = "desktop".into();
        assert!(!capture(&state), "the global Desktop");
        state.settings.mouse_mode = "capture".into();
        state.known_hosts[0].bind_game_preset(DESKTOP_PIN_ID, Some(&pid));
        assert!(!capture(&state), "a profile on the card overrides the global");
        state.profiles[0].overrides.mouse_mode = Some("capture".into());
        state.settings.mouse_mode = "desktop".into();
        assert!(capture(&state), "and the other way round");
    }

    /// Pairing a new host saves its record and nothing else.
    #[test]
    fn a_new_host_gets_no_profile() {
        let mut state = Persisted::default();
        remember_host(&mut state, host_record());
        assert_eq!(state.known_hosts.len(), 1);
        assert!(state.profiles.is_empty());
        assert!(state.known_hosts[0].game_profile(DESKTOP_PIN_ID).is_none());
    }

    /// A Desktop profile as older builds seeded it, bound to host `h`'s Desktop card.
    fn seed(state: &mut Persisted, name: &str, h: usize) -> String {
        let mut p = StreamPreset::new(name);
        p.overrides.mouse_mode = Some("desktop".into());
        let id = p.id.clone();
        state.profiles.push(p);
        state.known_hosts[h].bind_game_preset(DESKTOP_PIN_ID, Some(&id));
        id
    }

    /// Untouched seeds go with their bindings; one the player renamed, extended or bound
    /// elsewhere stays. Once: a seed-shaped profile made after the first load survives a reload.
    #[test]
    fn seeded_desktop_profiles_go_once() {
        let mut state = Persisted {
            known_hosts: (0..7).map(|_| host_record()).collect(),
            ..Default::default()
        };
        seed(&mut state, "Desktop", 0);
        seed(&mut state, "Desktop 2", 1);
        let renamed = seed(&mut state, "Desktop 3", 2);
        state.profiles[2].name = "Couch".into();
        seed(&mut state, "Desktop 4", 3);
        state.profiles[3].overrides.bitrate_kbps = Some(20_000);
        let default = seed(&mut state, "Desktop 5", 4);
        state.known_hosts[4].preset_id = Some(default.clone());
        let game = seed(&mut state, "Desktop 6", 5);
        state.known_hosts[5].bind_game_preset("steam:570", Some(&game));
        let pinned = seed(&mut state, "Desktop 7", 6);
        state.known_hosts[6].pinned_presets.push(pinned);

        assert!(migrate_mouse_mode(&mut state));
        let names: Vec<&str> = state.profiles.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["Couch", "Desktop 4", "Desktop 5", "Desktop 6", "Desktop 7"]);
        assert!(state.known_hosts[0].game_presets.is_empty(), "its binding goes too");
        assert!(state.known_hosts[1].game_presets.is_empty());
        assert_eq!(
            state.known_hosts[2].game_profile(DESKTOP_PIN_ID),
            Some(renamed.as_str())
        );
        assert_eq!(state.known_hosts[4].preset_id.as_deref(), Some(default.as_str()));
        assert_eq!(
            state.known_hosts[4].game_profile(DESKTOP_PIN_ID),
            Some(default.as_str())
        );
        assert_eq!(state.known_hosts[5].game_profile("steam:570"), Some(game.as_str()));
        assert_eq!(state.known_hosts[5].game_profile(DESKTOP_PIN_ID), Some(game.as_str()));

        let made_after = seed(&mut state, "Desktop", 0);
        let json = serde_json::to_value(&state).unwrap();
        let mut reloaded: Persisted = serde_json::from_value(json).unwrap();
        assert!(!migrate_mouse_mode(&mut reloaded), "a second load changes nothing");
        assert!(reloaded.profiles.iter().any(|p| p.id == made_after));
        assert_eq!(
            reloaded.known_hosts[0].game_profile(DESKTOP_PIN_ID),
            Some(made_after.as_str())
        );
    }

    /// A fresh install streams every card in Desktop mode; a profile pinning Capture wins on
    /// its own card.
    #[test]
    fn a_fresh_install_streams_in_desktop_mode() {
        let mut aim = StreamPreset::new("Aim");
        aim.overrides.mouse_mode = Some("capture".into());
        let pid = aim.id.clone();
        let state = state_with(aim, |h| {
            h.bind_game_preset("doom", Some(&pid));
        });
        let capture = |launch| launch_settings(&state, "", "10.0.0.2", 47989, launch, None).cursor_capture();
        assert!(!capture(None), "the Desktop card");
        assert!(!capture(Some("quake")), "a game");
        assert!(capture(Some("doom")), "a profile pinning Capture");
    }

    /// A stored Capture turns Desktop once, also under the unreleased marker's name; a Capture
    /// the player picks afterwards survives a reload, and a profile's pin is left alone.
    #[test]
    fn a_stored_capture_turns_desktop_once() {
        let mut aim = StreamPreset::new("Aim");
        aim.overrides.mouse_mode = Some("capture".into());
        let mut json = serde_json::to_value(state_with(aim, |_| {})).unwrap();
        json["settings"]["mouse_mode"] = "capture".into();
        json["desktop_seeds_dropped"] = true.into();
        let mut state: Persisted = serde_json::from_value(json).unwrap();

        assert!(migrate_mouse_mode(&mut state));
        assert_eq!(state.settings.mouse_mode, "desktop");
        assert_eq!(state.profiles[0].overrides.mouse_mode.as_deref(), Some("capture"));

        state.settings.mouse_mode = "capture".into();
        let mut reloaded: Persisted = serde_json::from_value(serde_json::to_value(&state).unwrap()).unwrap();
        assert!(!migrate_mouse_mode(&mut reloaded));
        assert_eq!(reloaded.settings.mouse_mode, "capture");
    }

    /// A document already on Desktop keeps its settings.
    #[test]
    fn a_document_on_desktop_keeps_its_settings() {
        let mut state = state_with(StreamPreset::new("Work"), |_| {});
        state.settings.mouse_mode = "desktop".into();
        let before = state.clone();
        assert!(migrate_mouse_mode(&mut state), "the marker is new");
        assert_eq!((state.settings, state.profiles), (before.settings, before.profiles));
    }
}
