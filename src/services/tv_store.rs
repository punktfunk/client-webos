//! What this TV adds to the consoles' shared store (`pf_console_app::services::store`): the facts
//! it installs at startup and its clamp after a load.
use std::path::PathBuf;

use crate::core::caps::VideoCaps;
use crate::core::model::Persisted;
use crate::core::settings::{default_document, TvSettings};
use crate::services::paths::{self, AppFacts};
use crate::services::store;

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
