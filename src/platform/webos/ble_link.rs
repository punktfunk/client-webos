//! Gives two BLE gamepads their full report rate, for the length of a stream.
//!
//! The TV runs every LE link at 11.25 ms and leaves the radio time per link to the controller chip.
//! With two pads the first one then loses about every other report. A 7.5 ms interval with 3.75 ms
//! reserved per link fits both. [`super::pad_link`] cannot help: a BLE link has no sniff mode.
//!
//! `LE Connection Update` names a link by its HCI handle, and no call open to an app returns one.
//! So each likely handle is probed with the parameters the Magic Remote's link already has. The
//! remote's own handle keeps what it had, a free handle is rejected by the chip, and a pad's
//! reports fall onto a 20 ms beat, which names the pad ([`hunt`]). That pad then gets its new
//! parameters, and must leave the beat.
//!
//! The probe is slower than what the TV sets, so no pad may stay on it: [`free_all`] gets back
//! every pad that is on the beat and has no handle yet.
//!
//! A probe changes any other LE link, so nothing is sent unless [`may_probe`] knows them all.

use std::ffi::{CStr, CString};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
/// One reading of the pads' reports.
const READING: Duration = Duration::from_secs(1);
/// Readings a probe gets to take effect. The TV's own latency of 59 lets a pad listen every
/// 0.7 s only, and a change needs several of those: 4.1 to 8.0 s in 24 measured updates.
const PROBE_READINGS: usize = 10;
/// A change from the probe's parameters takes effect within this: 0.42 to 0.47 s measured.
const RELEASE_SETTLE: Duration = Duration::from_millis(600);
/// Runs for one set of pads. A pad can leave and return during one, which then ends early.
const TRIES: usize = 2;

/// Fewest reports a second from a pad that can be matched. A probed pad beside the remote sends
/// 25. One that reports only on input falls silent at rest and shows no beat.
const MIN_RATE: f64 = 15.0;
/// At or above this a pad needs no help. The TV's own 11.25 ms is 89 a second, and a pad beside
/// the moving remote was measured at 104 with its new parameters.
const FULL_RATE: f64 = 95.0;
/// How closely reports keep to the 20 ms beat: above the first on it, below the second off it.
const ON_BEAT: f64 = 0.6;
const OFF_BEAT: f64 = 0.35;

/// One run at a time: the thread of a stream that ended may still be finishing a probe.
static TURN: Mutex<()> = Mutex::new(());

/// Watches for two BLE pads until `stop`. Not joined: a probe in flight is finished first, so no
/// pad stays on the probe's parameters.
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
    let mut tries = TRIES;
    while !stop.load(Ordering::Relaxed) {
        let devices = std::fs::read_to_string("/proc/bus/input/devices").unwrap_or_default();
        let pads = pad_link::bluetooth_pads(&devices);
        if pads != seen {
            seen = pads;
            since = Instant::now();
            tries = TRIES;
        }
        if tries > 0 && seen.len() >= PADS && since.elapsed() >= CONNECT_SETTLE {
            let _turn = TURN.lock().unwrap_or_else(PoisonError::into_inner);
            tries = match tune(&seen, &devices, stop) {
                Ok(true) => 0,
                Ok(false) => tries - 1,
                Err(e) => {
                    tracing::info!("BLE link: left as it is: {e:#}");
                    0
                }
            };
        }
        std::thread::sleep(RESCAN);
    }
}

/// Gives the BLE pads among `pads` their full rate. `Ok(false)` is worth another try.
fn tune(pads: &[String], devices: &str, stop: &AtomicBool) -> Result<bool> {
    let bus = ls2::Bus::open()?;
    let status = bus.call_text(STATUS_URI, c"{}", REPLY_WAIT)?;
    let status: Value = serde_json::from_str(&status).context("device/getStatus reply")?;
    let ble = ble_pads(&status, pads);
    if ble.len() < PADS {
        return Ok(true);
    }
    may_probe(&status, &ble, devices)?;
    let nodes = ble
        .iter()
        .map(|address| Hidraw::bluetooth(address).with_context(|| format!("no hidraw node for {address}")))
        .collect::<Result<Vec<_>>>()?;

    separate(&mut Tv { bus, nodes }, &ble, stop)
}

/// What a run needs of the TV: a link's parameters to set, and the pads' reports to hear.
trait Radio {
    fn update(&mut self, handle: u16, link: Link) -> Result<()>;
    /// When each pad's reports arrive over `span`, in ms from its start.
    fn listen(&mut self, span: Duration) -> Vec<Vec<f64>>;
}

struct Tv {
    bus: ls2::Bus,
    nodes: Vec<Hidraw>,
}

impl Radio for Tv {
    fn update(&mut self, handle: u16, link: Link) -> Result<()> {
        update(&self.bus, handle, link)
    }

    fn listen(&mut self, span: Duration) -> Vec<Vec<f64>> {
        listen(&self.nodes, span)
    }
}

/// Each pad's handle, once it is known.
type Found = [Option<u16>; PADS];

fn separate(radio: &mut impl Radio, names: &[String], stop: &AtomicBool) -> Result<bool> {
    let before = radio.listen(READING);
    tracing::info!("BLE link: {names:?} report every {}", spacing(&before));
    if before.iter().all(|pad| rate(pad) >= FULL_RATE) {
        return Ok(true);
    }
    if before.iter().any(|pad| rate(pad) < MIN_RATE) {
        bail!("a pad does not report at rest");
    }
    let mut found: Found = [None; PADS];
    if on_beat(&before).is_empty() {
        hunt(radio, &mut found, stop)?;
    }
    if !on_beat(&radio.listen(READING)).is_empty() {
        tracing::info!("BLE link: a pad is on the probe's parameters without a known handle");
        free_all(radio, &mut found)?;
    }
    let after = radio.listen(READING);
    tracing::info!(
        "BLE link: {names:?} are handles {found:?}, now report every {}",
        spacing(&after)
    );
    Ok(found.iter().all(Option::is_some) && on_beat(&after).is_empty())
}

/// Probes one handle after another until each pad has shown itself. The remote's link is not
/// changed. Ends early when the pad on the beat is not on the handle last probed.
fn hunt(radio: &mut impl Radio, found: &mut Found, stop: &AtomicBool) -> Result<()> {
    for handle in HANDLES {
        if stop.load(Ordering::Relaxed) || found.iter().all(Option::is_some) {
            break;
        }
        radio.update(handle, REMOTE_LINK)?;
        let held = wait_on_beat(radio, 1);
        if held.is_empty() {
            continue;
        }
        let freed = release(radio, handle, &held)?;
        if let Some(pad) = freed {
            found[pad] = Some(handle);
        }
        if held.len() > 1 || freed.is_none() {
            break;
        }
    }
    Ok(())
}

/// Puts every handle not in `found` on the probe's parameters, where a change takes half a
/// second, then moves one at a time to a pad's. The pad that leaves the beat has that handle.
/// The remote's handle has a pad's parameters for that moment and gets its own back.
fn free_all(radio: &mut impl Radio, found: &mut Found) -> Result<()> {
    let open: Vec<u16> = HANDLES.filter(|&handle| !found.contains(&Some(handle))).collect();
    for &handle in &open {
        radio.update(handle, REMOTE_LINK)?;
    }
    let missing = found.iter().filter(|handle| handle.is_none()).count();
    let mut held = wait_on_beat(radio, missing);
    for handle in open {
        if held.is_empty() {
            break;
        }
        if let Some(pad) = release(radio, handle, &held)? {
            found[pad] = Some(handle);
            held.retain(|&other| other != pad);
        }
    }
    Ok(())
}

/// Gives `handle` a pad's parameters and names the pad of `held` that left the beat for them.
/// Without one the handle is the remote's or free, and gets the remote's parameters.
fn release(radio: &mut impl Radio, handle: u16, held: &[usize]) -> Result<Option<usize>> {
    radio.update(handle, PAD_LINK)?;
    radio.listen(RELEASE_SETTLE);
    let after = radio.listen(READING);
    let left = |&pad: &usize| rate(&after[pad]) >= MIN_RATE && beat(&after[pad], REMOTE_BEAT_MS) < OFF_BEAT;
    let freed = held.iter().copied().find(left);
    if freed.is_none() {
        radio.update(handle, REMOTE_LINK)?;
    }
    Ok(freed)
}

/// Listens until `enough` pads are on the beat in two readings running, for as long as a probe
/// may take, and returns the pads that are.
fn wait_on_beat(radio: &mut impl Radio, enough: usize) -> Vec<usize> {
    let mut last = Vec::new();
    let mut held = Vec::new();
    for _ in 0..=PROBE_READINGS {
        let now = on_beat(&radio.listen(READING));
        held = now.iter().copied().filter(|pad| last.contains(pad)).collect();
        if held.len() >= enough {
            break;
        }
        last = now;
    }
    held
}

/// The pads of one reading that report on the remote's beat.
fn on_beat(reading: &[Vec<f64>]) -> Vec<usize> {
    let held = |&pad: &usize| rate(&reading[pad]) >= MIN_RATE && beat(&reading[pad], REMOTE_BEAT_MS) > ON_BEAT;
    (0..reading.len()).filter(held).collect()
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
            .map(|(i, at)| at + late(i))
            .collect()
    }

    fn late(event: usize) -> f64 {
        (event * 7 % 5) as f64 * 0.5
    }

    #[test]
    fn only_a_probed_pad_keeps_the_20_ms_beat() {
        let probed = [reports(20.0, |_| false), reports(20.0, |i| i % 2 == 1)];
        assert_eq!(on_beat(&probed), [0, 1], "also beside the remote, at half the rate");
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
        }
        assert!(on_beat(&[vec![], vec![20.0]]).is_empty(), "too few reports to tell");
    }

    /// The parameters the TV gives a pad when it connects.
    const TV_LINK: Link = Link {
        interval: 9,
        latency: 59,
        timeout: 200,
        event: 0,
    };

    /// One LE link of the simulated TV: a pad's, or the remote's (`pad` is `None`).
    struct Device {
        handle: u16,
        pad: Option<usize>,
        link: Link,
        /// How long a change takes from [`TV_LINK`], in ms.
        slow: f64,
        /// A change on its way: the chip takes no second one before it is in effect.
        pending: Option<(f64, Link)>,
        had: Vec<Link>,
    }

    fn device_at(handle: u16, pad: Option<usize>, link: Link, slow: f64) -> Device {
        Device {
            handle,
            pad,
            link,
            slow,
            pending: None,
            had: vec![link],
        }
    }

    /// A TV with a clock of its own. The timings are the ones measured on a G5 for #357.
    struct Fake {
        now: f64,
        devices: Vec<Device>,
    }

    impl Radio for Fake {
        fn update(&mut self, handle: u16, link: Link) -> Result<()> {
            let now = self.now;
            if let Some(device) = self
                .devices
                .iter_mut()
                .find(|d| d.handle == handle && d.pending.is_none())
            {
                let takes = if device.link.latency == TV_LINK.latency {
                    device.slow
                } else {
                    450.0
                };
                device.pending = Some((now + takes, link));
            }
            Ok(())
        }

        fn listen(&mut self, span: Duration) -> Vec<Vec<f64>> {
            let (start, end) = (self.now, self.now + span.as_secs_f64() * 1000.0);
            let mut heard = vec![Vec::new(); PADS];
            for device in &mut self.devices {
                let (mut at, mut event) = (start, 0);
                while at < end {
                    if let Some((_, link)) = device.pending.take_if(|(lands, _)| *lands <= at) {
                        device.link = link;
                        device.had.push(link);
                    }
                    // At the TV's parameters the first pad loses every other report. On the
                    // probe's, beside the remote, both do.
                    let lost = (device.link == TV_LINK && device.pad == Some(0)) || device.link == REMOTE_LINK;
                    if let (Some(pad), false) = (device.pad, lost && event % 2 == 1) {
                        heard[pad].push(at - start + late(event));
                    }
                    at += f64::from(device.link.interval) * 1.25;
                    event += 1;
                }
            }
            self.now = end;
            heard
        }
    }

    fn run_on(devices: Vec<Device>) -> (bool, Fake) {
        let mut tv = Fake { now: 0.0, devices };
        let names = ["first".to_owned(), "second".to_owned()];
        let done = separate(&mut tv, &names, &AtomicBool::new(false)).unwrap();
        for device in &tv.devices {
            assert!(device.pending.is_none(), "{} still changes", device.handle);
            match device.pad {
                Some(pad) => assert_ne!(device.link, REMOTE_LINK, "pad {pad} stayed on the probe's parameters"),
                None => assert_eq!(device.link, REMOTE_LINK, "the remote has its own parameters"),
            }
        }
        (done, tv)
    }

    fn links(tv: &Fake) -> Vec<Link> {
        tv.devices.iter().filter(|d| d.pad.is_some()).map(|d| d.link).collect()
    }

    #[test]
    fn both_pads_get_their_rate_and_the_remote_keeps_its_link() {
        for handles in [[512, 513, 514], [513, 514, 512], [514, 512, 513], [518, 513, 515]] {
            for slow in [[7000.0, 5600.0], [4100.0, 8000.0], [8000.0, 8000.0]] {
                let (done, tv) = run_on(vec![
                    device_at(handles[0], Some(0), TV_LINK, slow[0]),
                    device_at(handles[1], Some(1), TV_LINK, slow[1]),
                    device_at(handles[2], None, REMOTE_LINK, 0.0),
                ]);
                assert!(done, "{handles:?} {slow:?}");
                assert_eq!(links(&tv), [PAD_LINK; 2]);
                assert!(tv.devices[2].had.iter().all(|&link| link == REMOTE_LINK));
            }
        }
    }

    #[test]
    fn a_probe_that_lands_late_is_sorted_out() {
        for slow in [[13_000.0, 5000.0], [13_000.0, 13_000.0]] {
            let (done, tv) = run_on(vec![
                device_at(512, Some(0), TV_LINK, slow[0]),
                device_at(513, Some(1), TV_LINK, slow[1]),
                device_at(514, None, REMOTE_LINK, 0.0),
            ]);
            assert!(done, "{slow:?}");
            assert_eq!(links(&tv), [PAD_LINK; 2]);
        }
    }

    #[test]
    fn pads_left_on_the_probe_are_freed() {
        for second in [REMOTE_LINK, TV_LINK] {
            let (done, tv) = run_on(vec![
                device_at(513, Some(0), REMOTE_LINK, 0.0),
                device_at(514, Some(1), second, 8000.0),
                device_at(512, None, REMOTE_LINK, 0.0),
            ]);
            assert!(done, "{second:?}");
            assert_eq!(links(&tv), [PAD_LINK; 2]);
        }
    }

    #[test]
    fn a_pad_out_of_reach_keeps_what_the_tv_set() {
        let (done, tv) = run_on(vec![
            device_at(512, Some(0), TV_LINK, 5000.0),
            device_at(700, Some(1), TV_LINK, 5000.0),
        ]);
        assert!(!done);
        assert_eq!(links(&tv), [PAD_LINK, TV_LINK]);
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
