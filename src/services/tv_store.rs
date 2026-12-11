//! What this TV adds to the consoles' shared store (`pf_console_app::services::store`): the facts
//! it installs at startup, its clamp after a load, and the saved-host edits only it makes.
use std::path::PathBuf;

use crate::core::caps::VideoCaps;
use crate::core::model::{upsert_paired, KnownHost, Persisted};
use crate::core::settings::{default_document, TvSettings};
use crate::services::paths::{self, AppFacts};
use crate::services::store::{self, shared};

/// The app's data directory: `$HOME` under webOS's per-app jail, `/tmp` if it is unset (a
/// bare SSH shell), which keeps a dev run working without writing somewhere unexpected.
pub fn home() -> PathBuf {
    std::env::var("HOME").map_or_else(|_| PathBuf::from("/tmp"), PathBuf::from)
}

/// Publishes this TV's facts to the shared program: [`home`] as its folder, this build's
/// version, what NDL presents here, and the TV's default document. Call once, before anything
/// reads a file or a setting.
pub fn install(caps: VideoCaps) {
    paths::install(AppFacts {
        dir: home(),
        version: crate::core::VERSION,
        caps,
        defaults: default_document(),
    });
}

/// The stored document ([`store::load`]) with this TV's clamp on its settings
/// ([`TvSettings::clamp_to_tv`]).
pub fn load() -> Persisted {
    let mut state = store::load();
    state.settings.clamp_to_tv();
    state
}

/// Save (`None` clears) the host profile this TV plays as on a host. A seat profile on the box,
/// not a settings profile from the catalog. Reports whether it changed.
pub fn set_profile(state: &mut Persisted, key: &str, profile: Option<pf_client_core::profiles::ProfilePick>) -> bool {
    let Some(i) = shared::find_known(&state.known_hosts, key) else {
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

/// Save a host this TV just paired with, by the shared host list's rule ([`upsert_paired`]): a
/// record the player named keeps that name. Nothing else in the document changes: a new host
/// gets no settings profile.
pub fn remember_host(state: &mut Persisted, record: KnownHost) {
    upsert_paired(&mut state.known_hosts, record);
}

/// Drops a host's pins, P-256 and ML-DSA-87, and keeps the record: the next connect asks for a
/// PIN again, and the row's key changes with its fingerprint. Reports whether a record matched.
pub fn unpair_host(state: &mut Persisted, key: &str) -> bool {
    let Some(i) = shared::find_known(&state.known_hosts, key) else {
        tracing::warn!(%key, "unpair for an unknown host");
        return false;
    };
    state.known_hosts[i].unpair();
    true
}

#[cfg(test)]
mod tests {
    use pf_client_core::presets::StreamPreset;
    use pf_client_core::trust;
    use punktfunk_core::client::PqPin;

    use super::*;
    use crate::core::model::DESKTOP_PIN_ID;
    use crate::services::store::shared::known_host_key;

    fn host_record() -> KnownHost {
        KnownHost {
            shared: trust::KnownHost {
                addr: "10.0.0.2".into(),
                port: 47989,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn state_with(profile: StreamPreset, bind: impl FnOnce(&mut KnownHost)) -> Persisted {
        let mut host = host_record();
        bind(&mut host);
        let mut state = Persisted::default();
        state.known_hosts.push(host);
        state.profiles.push(profile);
        state
    }

    fn paired(fp: u8) -> KnownHost {
        let mut h = host_record();
        h.set_fingerprint([fp; 32]);
        h
    }

    /// Unpairing drops both pins and keeps the record.
    #[test]
    fn unpair_clears_both_pins() {
        let mut state = Persisted {
            known_hosts: vec![paired(0x11)],
            ..Default::default()
        };
        assert!(state.keep_pq_pin(&[0x11; 32], Some(PqPin::Confirmed([0x33; 32]))));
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

    /// Pairing a new host saves its record and nothing else.
    #[test]
    fn a_new_host_gets_no_profile() {
        let mut state = Persisted::default();
        remember_host(&mut state, host_record());
        assert_eq!(state.known_hosts.len(), 1);
        assert!(state.profiles.is_empty());
        assert!(state.known_hosts[0].game_profile(DESKTOP_PIN_ID).is_none());
    }
}
