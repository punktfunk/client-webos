//! Gives two BLE gamepads their full report rate, for the length of a stream.
//!
//! The TV runs every LE link at 11.25 ms and leaves the radio time per link to the controller chip.
//! With two pads the first one then loses about every other report. A 7.5 ms interval with 3.75 ms
//! reserved per link fits both. [`super::pad_link`] cannot help: a BLE link has no sniff mode.
//!
//! `LE Connection Update` names a link by its HCI handle, and no call open to an app returns one.
//! So each likely handle is probed with the parameters the Magic Remote's link already has. The
//! remote's own handle keeps what it had, a free handle is rejected by the chip, and a pad's
//! reports fall onto a 20 ms beat, which names the pad ([`the_one_on_beat`]). Only a handle found
//! that way gets the new parameters, and they are taken back if that pad does not leave the beat.
//!
//! A probe changes any other LE link, so nothing is sent unless [`may_probe`] knows them all.

use std::ffi::{CStr, CString};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde_json::Value;

use super::hidraw::Hidraw;
use super::{ls2, pad_link, proc_input};

const STATUS_URI: &CStr = c"luna://com.webos.service.bluetooth2/device/getStatus";
const HCI_URI: &CStr = c"luna://com.webos.service.bluetooth2/adapter/internal/sendHciCommand";
const REPLY_WAIT: Duration = Duration::from_millis(1500);

/// Remotes whose link is known to run at [`REMOTE_LINK`].
const REMOTES: [&str; 1] = ["LGE MR25GB"];

/// An LE link's parameters in HCI units: interval in 1.25 ms, latency in events, supervision
/// timeout in 10 ms, connection event length in 0.625 ms (0 leaves it to the chip).
#[derive(Clone, Copy)]
struct Link {
    interval: u16,
    latency: u16,
    timeout: u16,
    event: u16,
}

/// The Magic Remote's own link: 20 ms, latency 2, 3 s.
const REMOTE_LINK: Link = Link {
    interval: 16,
    latency: 2,
    timeout: 300,
    event: 0,
};
/// 7.5 ms with 3.75 ms per link: room for exactly two.
const PAD_LINK: Link = Link {
    interval: 6,
    latency: 0,
    timeout: 500,
    event: 6,
};
const PADS: usize = 2;
const REMOTE_BEAT_MS: f64 = 20.0;

/// LE handles count up from 512 on the TV's chip; with two pads and the remote 512–514 were seen.
const HANDLES: std::ops::Range<u16> = 512..520;

/// Pads attach and leave mid-session.
const RESCAN: Duration = Duration::from_secs(2);
/// The TV sets its own parameters when a pad connects; this waits until it has.
const CONNECT_SETTLE: Duration = Duration::from_secs(3);
/// From a parameter change until it is in effect on the link.
const CHANGE_SETTLE: Duration = Duration::from_millis(600);
/// One reading of the pads' reports: 40 of them at 20 ms.
const READING: Duration = Duration::from_millis(800);

/// Fewest reports a second from a pad that can be matched. One that reports only on input falls
/// silent at rest, and a probe would leave it on the remote's slower parameters.
const MIN_RATE: f64 = 25.0;
/// At or above this a pad needs no help. The TV's own 11.25 ms is 89 a second.
const FULL_RATE: f64 = 100.0;
/// How closely reports must keep to the 20 ms beat, and how far off it the others must be.
const ON_BEAT: f64 = 0.6;
const OFF_BEAT: f64 = 0.35;

/// Watches for two BLE pads until `stop`. Not joined: a probe in flight is finished first, so no
/// pad stays on the remote's parameters.
pub fn spawn(stop: Arc<AtomicBool>) {
    let spawned = std::thread::Builder::new()
        .name("pf-ble-link".into())
        .spawn(move || run(&stop));
    if let Err(e) = spawned {
        tracing::warn!("BLE link keeper did not start: {e}");
    }
}

fn run(stop: &AtomicBool) {
    let mut seen: Vec<String> = Vec::new();
    let mut since = Instant::now();
    let mut done = false;
    while !stop.load(Ordering::Relaxed) {
        let devices = std::fs::read_to_string("/proc/bus/input/devices").unwrap_or_default();
        let pads = pad_link::bluetooth_pads(&devices);
        if pads != seen {
            seen = pads;
            since = Instant::now();
            done = false;
        }
        if !done && seen.len() >= PADS && since.elapsed() >= CONNECT_SETTLE {
            done = true;
            if let Err(e) = tune(&seen, &devices, stop) {
                tracing::info!("BLE link: left as the TV set it: {e:#}");
            }
        }
        std::thread::sleep(RESCAN);
    }
}

/// Finds the handles of the BLE pads among `pads` and gives each its own turn on the radio.
fn tune(pads: &[String], devices: &str, stop: &AtomicBool) -> Result<()> {
    let bus = ls2::Bus::open()?;
    let status = bus.call_text(STATUS_URI, c"{}", REPLY_WAIT)?;
    let status: Value = serde_json::from_str(&status).context("device/getStatus reply")?;
    let ble = ble_pads(&status, pads);
    if ble.len() < PADS {
        return Ok(());
    }
    may_probe(&status, &ble, devices)?;
    let nodes = ble
        .iter()
        .map(|address| Hidraw::bluetooth(address).with_context(|| format!("no hidraw node for {address}")))
        .collect::<Result<Vec<_>>>()?;

    let before = listen(&nodes, READING);
    tracing::info!("BLE link: {ble:?} report every {}", spacing(&before));
    if before.iter().all(|pad| rate(pad) >= FULL_RATE) {
        return Ok(());
    }
    if before.iter().any(|pad| rate(pad) < MIN_RATE) {
        bail!("a pad does not report at rest");
    }
    if before.iter().any(|pad| beat(pad, REMOTE_BEAT_MS) > OFF_BEAT) {
        bail!("a pad already reports on the probe's beat");
    }

    let mut found = [false; PADS];
    for handle in HANDLES {
        if stop.load(Ordering::Relaxed) || found.iter().all(|&f| f) {
            break;
        }
        update(&bus, handle, REMOTE_LINK)?;
        listen(&nodes, CHANGE_SETTLE);
        let Some(pad) = the_one_on_beat(&listen(&nodes, READING)) else {
            continue;
        };
        update(&bus, handle, PAD_LINK)?;
        listen(&nodes, CHANGE_SETTLE);
        let after = listen(&nodes, READING);
        if rate(&after[pad]) < MIN_RATE || beat(&after[pad], REMOTE_BEAT_MS) > OFF_BEAT {
            update(&bus, handle, REMOTE_LINK)?;
            bail!("handle {handle} did not answer as {}", ble[pad]);
        }
        tracing::info!("BLE link: {} is handle {handle}", ble[pad]);
        found[pad] = true;
    }
    tracing::info!(
        "BLE link: {ble:?} now report every {}",
        spacing(&listen(&nodes, READING))
    );
    for (address, _) in ble.iter().zip(found).filter(|(_, found)| !found) {
        tracing::warn!("BLE link: no handle found for {address}");
    }
    Ok(())
}

fn update(bus: &ls2::Bus, handle: u16, link: Link) -> Result<()> {
    let reply = bus.call_text(HCI_URI, &CString::new(connection_update(handle, link))?, REPLY_WAIT)?;
    let reply: Value = serde_json::from_str(&reply).context("sendHciCommand reply")?;
    if reply["returnValue"] != true {
        bail!("sendHciCommand refused: {}", reply["errorText"]);
    }
    Ok(())
}

/// HCI `LE Connection Update` (OGF 8, OCF 19) as `sendHciCommand` takes it: seven little-endian
/// `u16`, the interval and the event length each as a minimum and a maximum.
fn connection_update(handle: u16, link: Link) -> String {
    let Link {
        interval,
        latency,
        timeout,
        event,
    } = link;
    let parameters: Vec<u8> = [handle, interval, interval, latency, timeout, event, event]
        .into_iter()
        .flat_map(u16::to_le_bytes)
        .collect();
    serde_json::json!({"ogf": 8, "ocf": 19, "parameters": parameters}).to_string()
}

fn address_of(device: &Value) -> String {
    device["address"].as_str().unwrap_or_default().to_ascii_lowercase()
}

/// Every device `device/getStatus` lists that is not plain Bluetooth Classic.
fn ble_devices(status: &Value) -> impl Iterator<Item = &Value> {
    let devices = status["devices"].as_array().map(Vec::as_slice).unwrap_or_default();
    devices.iter().filter(|device| device["typeOfDevice"] != "bredr")
}

fn ble_pads(status: &Value, pads: &[String]) -> Vec<String> {
    let ble: Vec<String> = ble_devices(status).map(address_of).collect();
    pads.iter().filter(|pad| ble.contains(pad)).cloned().collect()
}

/// Whether every LE link a probe could reach is one of `pads` or a remote it leaves unchanged.
fn may_probe(status: &Value, pads: &[String], devices: &str) -> Result<()> {
    if pads.len() != PADS {
        bail!(
            "{} BLE pads, and the radio has room for {PADS} at this rate",
            pads.len()
        );
    }
    let mut remote = false;
    for device in ble_devices(status) {
        let name = device["name"].as_str().unwrap_or_default();
        let address = address_of(device);
        if REMOTES.contains(&name) {
            remote = true;
        } else if !pads.contains(&address) && may_be_connected(device, &address, devices) {
            bail!("{name:?} is connected over BLE too");
        }
    }
    if !remote {
        bail!("no known remote is paired, so its link parameters are unknown");
    }
    Ok(())
}

/// Any sign of a link counts. A stale one only means that nothing is sent.
fn may_be_connected(device: &Value, address: &str, devices: &str) -> bool {
    let profiles = device["connectedProfiles"].as_array().is_some_and(|p| !p.is_empty());
    let input = proc_input::records(devices).any(|record| proc_input::uniq(record).as_deref() == Some(address));
    profiles || input || device["mtu"].as_u64().unwrap_or(0) > 0
}

/// When each pad's reports arrive over `span`, in ms from its start.
fn listen(nodes: &[Hidraw], span: Duration) -> Vec<Vec<f64>> {
    let mut arrivals = vec![Vec::new(); nodes.len()];
    let mut polled: Vec<libc::pollfd> = nodes.iter().map(Hidraw::readable).collect();
    let mut buf = [0u8; 256];
    // Reports queued since the last reading would all count as arriving now.
    for node in nodes {
        while matches!(node.read_report(&mut buf), Ok(Some(_))) {}
    }
    let start = Instant::now();
    while let Some(left) = span.checked_sub(start.elapsed()).filter(|left| !left.is_zero()) {
        // SAFETY: `polled` is a live slice of the length passed, and `nodes` keeps its descriptors open.
        let ready = unsafe {
            libc::poll(
                polled.as_mut_ptr(),
                polled.len() as libc::nfds_t,
                left.as_millis() as i32 + 1,
            )
        };
        if ready <= 0 {
            continue;
        }
        let at = start.elapsed().as_secs_f64() * 1000.0;
        for ((node, polled), arrivals) in nodes.iter().zip(&mut polled).zip(&mut arrivals) {
            while matches!(node.read_report(&mut buf), Ok(Some(_))) {
                arrivals.push(at);
            }
            // A pad that left: a negative descriptor is skipped by `poll`.
            if polled.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                polled.fd = -1;
            }
        }
    }
    arrivals
}

/// Reports a second over one [`READING`].
fn rate(arrivals: &[f64]) -> f64 {
    arrivals.len() as f64 / READING.as_secs_f64()
}

/// How closely `arrivals` keep to a beat of `period` ms: 1 on it, near 0 for any other spacing.
/// The mean alone cannot tell a pad on the 20 ms probe from one that loses every other report
/// of an 11.25 ms link.
fn beat(arrivals: &[f64], period: f64) -> f64 {
    if arrivals.is_empty() {
        return 0.0;
    }
    let (sin, cos) = arrivals.iter().fold((0.0, 0.0), |(sin, cos), at| {
        let (s, c) = (at / period * std::f64::consts::TAU).sin_cos();
        (sin + s, cos + c)
    });
    f64::hypot(sin, cos) / arrivals.len() as f64
}

/// The pad a probe reached: exactly one on the remote's beat, the others clearly off it.
fn the_one_on_beat(reading: &[Vec<f64>]) -> Option<usize> {
    let beats: Vec<f64> = reading.iter().map(|pad| beat(pad, REMOTE_BEAT_MS)).collect();
    let hit = beats.iter().position(|&b| b > ON_BEAT)?;
    let alone = beats.iter().enumerate().all(|(i, &b)| i == hit || b < OFF_BEAT);
    (alone && rate(&reading[hit]) >= MIN_RATE).then_some(hit)
}

fn spacing(reading: &[Vec<f64>]) -> String {
    let each: Vec<String> = reading
        .iter()
        .map(|pad| format!("{:.1} ms", 1000.0 / rate(pad)))
        .collect();
    each.join(" / ")
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};

    use super::*;

    /// Reports of one [`READING`] on a link of `interval` ms, up to 2 ms late, without those `lost`.
    fn reports(interval: f64, lost: impl Fn(usize) -> bool) -> Vec<f64> {
        (0..)
            .map(|i| (i, 3.0 + i as f64 * interval))
            .take_while(|&(_, at)| at < READING.as_secs_f64() * 1000.0)
            .filter(|&(i, _)| !lost(i))
            .map(|(i, at)| at + (i * 7 % 5) as f64 * 0.5)
            .collect()
    }

    #[test]
    fn only_a_probed_pad_keeps_the_20_ms_beat() {
        let probed = reports(20.0, |_| false);
        assert!(beat(&probed, REMOTE_BEAT_MS) > ON_BEAT);
        let others = [
            reports(11.25, |_| false),
            reports(11.25, |i| i % 2 == 1),
            reports(11.25, |i| i % 3 == 1),
            reports(11.25, |i| i % 7 < 3),
            reports(7.5, |_| false),
            reports(7.5, |i| i % 10 == 9),
            reports(8.33, |_| false),
        ];
        for (i, other) in others.iter().enumerate() {
            assert!(beat(other, REMOTE_BEAT_MS) < OFF_BEAT, "case {i}");
            assert_eq!(the_one_on_beat(&[other.clone(), probed.clone()]), Some(1));
            assert_eq!(the_one_on_beat(&[other.clone(), other.clone()]), None);
        }
        assert_eq!(
            the_one_on_beat(&[probed.clone(), probed]),
            None,
            "one handle is one pad"
        );
        assert_eq!(the_one_on_beat(&[vec![], vec![20.0]]), None, "too few reports to tell");
    }

    #[test]
    fn the_command_is_the_measured_one() {
        assert_eq!(
            connection_update(512, PAD_LINK),
            r#"{"ocf":19,"ogf":8,"parameters":[0,2,6,0,6,0,0,0,244,1,6,0,6,0]}"#
        );
        assert_eq!(
            connection_update(513, REMOTE_LINK),
            r#"{"ocf":19,"ogf":8,"parameters":[1,2,16,0,16,0,2,0,44,1,0,0,0,0]}"#
        );
    }

    fn device(name: &str, address: &str, kind: &str) -> Value {
        json!({"name": name, "address": address, "typeOfDevice": kind, "connectedProfiles": [], "mtu": 0})
    }

    #[test]
    fn nothing_is_probed_beside_an_unknown_ble_device() {
        let pads = ["aa:00:00:00:00:01".to_owned(), "aa:00:00:00:00:02".to_owned()];
        let known = vec![
            device("LGE MR25GB", "aa:00:00:00:00:09", "ble"),
            device("Pad", "AA:00:00:00:00:01", "ble"),
            device("Pad", "AA:00:00:00:00:02", "ble"),
            device("Mouse", "aa:00:00:00:00:03", "ble"),
            device("DualSense", "aa:00:00:00:00:04", "bredr"),
        ];
        let status = |devices: &[Value]| json!({"devices": devices});
        assert_eq!(ble_pads(&status(&known), &pads), pads);
        assert!(
            may_probe(&status(&known), &pads, "").is_ok(),
            "a mouse that is only paired"
        );

        let mouse_input = "I: Bus=0005\nU: Uniq=AA:00:00:00:00:03\nH: Handlers=event3";
        assert!(may_probe(&status(&known), &pads, mouse_input).is_err());
        for (key, value) in [("connectedProfiles", json!(["hid"])), ("mtu", json!(23))] {
            let mut connected = known.clone();
            connected[3][key] = value;
            assert!(may_probe(&status(&connected), &pads, "").is_err(), "{key}");
        }
        assert!(may_probe(&status(&known[1..]), &pads, "").is_err(), "no known remote");
        let three = [pads.as_slice(), &["aa:00:00:00:00:03".to_owned()]].concat();
        assert!(may_probe(&status(&known), &three, "").is_err(), "no room for a third");
    }
}
