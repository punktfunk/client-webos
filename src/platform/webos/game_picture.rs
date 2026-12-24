//! Switches the TV's picture mode to "game" for the length of a stream or an HDR calibration and
//! puts the user's mode back afterwards. The TV keeps one mode per dynamic range and names the HDR
//! one differently, and a stream can change range under way: both are set at the start. The previous
//! modes are parked in `picture-mode.prev` in the app dir while game mode is on, so a crash or kill
//! is repaired by [`recover`] on the next launch. The `webos.game_picture` setting turns the whole
//! thing off.
use std::ffi::CString;
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::ls2::Bus;
use crate::services::paths::app_dir;

const GET: &std::ffi::CStr = c"luna://com.webos.settingsservice/getSystemSettings";
const SET: &std::ffi::CStr = c"luna://com.webos.settingsservice/setSystemSettings";
/// Each dynamic range with its own picture mode, and the TV's name for the game mode there.
const GAME: [(&str, &str); 2] = [("sdr", "game"), ("hdr", "hdrGame")];
const WAIT: Duration = Duration::from_millis(1500);

fn saved() -> PathBuf {
    app_dir().join("picture-mode.prev")
}

/// A picture mode of the user's while the TV is on game instead: the settings service's address for
/// it, the TV's name for the game mode there, and the mode to put back.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Parked {
    dimension: Value,
    game: String,
    prev: String,
}

/// The address of each range's picture mode with its game mode, from the `dimension` the TV answers
/// for what is on screen. Each spells its range out, because the TV can change range between two
/// calls. A TV that names no range has one mode for all, addressed by none.
fn ranges(on_screen: &Value) -> Vec<(Value, &'static str)> {
    if on_screen.get("dynamicRange").is_none() {
        return vec![(Value::Null, "game")];
    }
    let address = |(range, game): (&str, _)| {
        let mut dimension = on_screen.clone();
        dimension["dynamicRange"] = range.into();
        (dimension, game)
    };
    GAME.into_iter().map(address).collect()
}

/// The contents of `picture-mode.prev`. An older version wrote the bare SDR mode.
fn parse(file: &str, on_screen: &Value) -> Vec<Parked> {
    let bare = |prev: &str| {
        let (dimension, game) = ranges(on_screen).swap_remove(0);
        Parked {
            dimension,
            game: game.to_owned(),
            prev: prev.to_owned(),
        }
    };
    serde_json::from_str(file).unwrap_or_else(|_| file.split_whitespace().map(bare).collect())
}

fn get(bus: &Bus, dimension: &Value) -> Option<Value> {
    let mut payload = serde_json::json!({"category": "picture", "keys": ["pictureMode"]});
    if !dimension.is_null() {
        payload["dimension"] = dimension.clone();
    }
    let payload = CString::new(payload.to_string()).ok()?;
    let reply: Value = serde_json::from_str(&bus.call_text(GET, &payload, WAIT).ok()?).ok()?;
    (reply["returnValue"] == true).then_some(reply)
}

/// The `dimension` of what is on screen; `Null` from a TV that answers without one.
fn on_screen(bus: &Bus) -> Option<Value> {
    Some(get(bus, &Value::Null)?["dimension"].take())
}

fn current(bus: &Bus, dimension: &Value) -> Option<String> {
    get(bus, dimension)?["settings"]["pictureMode"]
        .as_str()
        .map(str::to_owned)
}

fn set(bus: &Bus, dimension: &Value, mode: &str) -> bool {
    let mut payload = serde_json::json!({
        "category": "picture",
        "settings": {"pictureMode": mode},
    });
    if !dimension.is_null() {
        payload["dimension"] = dimension.clone();
        // The check knows only the modes of the range on screen, and refuses another range's.
        payload["valueCheck"] = false.into();
    }
    let reply = CString::new(payload.to_string())
        .map_err(Into::into)
        .and_then(|p| bus.call_text(SET, &p, WAIT))
        .unwrap_or_else(|e| format!("{e:#}"));
    let ok = reply.contains("\"returnValue\":true");
    if !ok {
        tracing::warn!("game picture: could not set pictureMode {mode}: {reply}");
    }
    ok
}

/// Writes `picture-mode.prev` whole, or removes it when nothing is parked.
fn park(parked: &[&Parked]) -> Option<()> {
    if parked.is_empty() {
        return std::fs::remove_file(saved()).ok();
    }
    let new = saved().with_extension("new");
    std::fs::write(&new, serde_json::to_string(parked).ok()?).ok()?;
    std::fs::rename(new, saved()).ok()
}

/// Puts back each parked mode, unless the user already moved it off "game" themselves. Only a mode
/// that could not be read or put back stays parked: a later "game" in one already put back is the
/// user's own.
fn restore(bus: &Bus) {
    let Ok(file) = std::fs::read_to_string(saved()) else {
        return;
    };
    let Some(on_screen) = on_screen(bus) else { return };
    let mut left = parse(&file, &on_screen);
    left.retain(|Parked { dimension, game, prev }| match current(bus, dimension) {
        Some(now) if now == *game => {
            let restored = set(bus, dimension, prev);
            if restored {
                tracing::info!("game picture: restored {prev}");
            }
            !restored
        }
        Some(_) => false,
        None => true,
    });
    let _ = park(&left.iter().collect::<Vec<_>>());
}

/// App start: repairs a previous run that died in game mode.
pub fn recover() {
    if saved().exists() {
        if let Ok(bus) = Bus::open() {
            restore(&bus);
        }
    }
}

/// Held for one stream or HDR calibration; dropping it restores the picture mode.
pub struct Guard;

pub fn enter(enabled: bool) -> Option<Guard> {
    if !enabled {
        return None;
    }
    let bus = Bus::open().ok()?;
    let on_screen = on_screen(&bus)?;
    // What an earlier stream could not put back stays parked.
    let mut left = parse(&std::fs::read_to_string(saved()).unwrap_or_default(), &on_screen);
    let mut switched = Vec::new();
    for (dimension, game) in ranges(&on_screen) {
        if let Some(prev) = current(&bus, &dimension).filter(|now| now != game) {
            left.retain(|old| old.dimension != dimension);
            switched.push(Parked {
                dimension,
                game: game.to_owned(),
                prev,
            });
        }
    }
    let parked: Vec<&Parked> = left.iter().chain(&switched).collect();
    if parked.is_empty() {
        return None;
    }
    // Every mode is parked before any changes: a kill at any point costs none of them.
    park(&parked)?;
    for Parked { dimension, game, prev } in &switched {
        if set(&bus, dimension, game) {
            tracing::info!("game picture: {prev} -> {game}");
        }
    }
    Some(Guard)
}

impl Drop for Guard {
    fn drop(&mut self) {
        if let Ok(bus) = Bus::open() {
            restore(&bus);
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};

    use super::{parse, ranges, Parked};

    fn dimension(range: &str) -> Value {
        json!({"input": "default", "_3dStatus": "2d", "dynamicRange": range})
    }

    #[test]
    fn a_parked_file_reads_back() {
        let parked = |dimension, game: &str, prev: &str| Parked {
            dimension,
            game: game.into(),
            prev: prev.into(),
        };
        let both = [
            parked(dimension("sdr"), "game", "normal"),
            parked(dimension("hdr"), "hdrGame", "hdrStandard"),
        ];
        let hdr = dimension("hdr");
        assert_eq!(parse(&serde_json::to_string(&both).unwrap(), &hdr), both);
        // An older version's file, read back while HDR is on screen.
        assert_eq!(parse("normal\n", &hdr), [parked(dimension("sdr"), "game", "normal")]);
        assert!(parse("", &hdr).is_empty());
    }

    #[test]
    fn every_range_is_addressed_by_name() {
        assert_eq!(
            ranges(&dimension("hdr")),
            [(dimension("sdr"), "game"), (dimension("hdr"), "hdrGame")]
        );
        for one_mode in [Value::Null, json!({"input": "default"})] {
            assert_eq!(ranges(&one_mode), [(Value::Null, "game")]);
        }
    }
}
