//! Holds every Bluetooth gamepad's link out of sniff mode for the length of a stream, and in the
//! menus while a pad is in use.
//!
//! In sniff, the TV's Bluetooth stack delivers a pad's input reports in batches at its ~77.5 ms
//! anchor: every press, stick and gyro change waits for the next batch, and a tap shorter than one
//! batch arrives as press and release together, which the pad-state snapshot folds into "released".
//! The stack slides back into sniff on its own within seconds of a `stopSniff`, so one call at
//! session start does not hold. This thread re-asserts on a short timer, and at once when the pad
//! reader measures a sniff-sized gap ([`SNIFF_SUSPECT`]). At the end the TV's own policy comes back:
//! through `startSniff` where the kernel has joydev, on its own where it does not.
//!
//! Every Bluetooth pad, whatever it is: the batching is the link's, not the controller's. A wired pad
//! is not on `bluetooth2` and is never listed ([`bluetooth_pads`]).
use std::ffi::{CStr, CString};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::ls2;

/// Raised by the pad reader when two consecutive reports sit further apart than an awake link
/// allows — see `evdev::pad`. Taken by the keeper thread.
pub static SNIFF_SUSPECT: AtomicBool = AtomicBool::new(false);

const STOP_SNIFF_URI: &CStr = c"luna://com.webos.service.bluetooth2/device/internal/stopSniff";
const START_SNIFF_URI: &CStr = c"luna://com.webos.service.bluetooth2/device/internal/startSniff";

/// Bounds a slip on a pad with no motion node, which nothing else can see. A call replies in 1–3 ms.
const REASSERT: Duration = Duration::from_millis(250);
/// One call for a run of late reports, not one per report.
const SUSPECT_FLOOR: Duration = Duration::from_millis(200);
/// Pads attach and leave mid-session.
const RESCAN: Duration = Duration::from_secs(2);
/// How long a sniff-sized gap can wait for the thread to notice it.
const TICK: Duration = Duration::from_millis(20);
/// Wake-up while no Bluetooth pad is attached: only the rescan and the stop flag matter then.
const IDLE_TICK: Duration = Duration::from_millis(250);

/// The keeper thread; stops, gives the links back to the TV's policy and joins on drop.
pub struct PadLink {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl PadLink {
    /// For a stream, which also gives two BLE pads their full report rate.
    pub fn start() -> Option<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        super::ble_link::spawn(stop.clone());
        Self::hold(stop)
    }

    /// For the menus: [`super::ble_link`] slows a pad for seconds before it is faster.
    pub fn awake() -> Option<Self> {
        Self::hold(Arc::new(AtomicBool::new(false)))
    }

    fn hold(stop: Arc<AtomicBool>) -> Option<Self> {
        let flag = stop.clone();
        match std::thread::Builder::new()
            .name("pf-pad-link".into())
            .spawn(move || run(&flag))
        {
            Ok(thread) => Some(Self {
                stop,
                thread: Some(thread),
            }),
            Err(e) => {
                tracing::warn!("pad link keeper did not start: {e}");
                None
            }
        }
    }
}

impl Drop for PadLink {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
    }
}

fn run(stop: &AtomicBool) {
    // Opened on the first Bluetooth pad: most sessions have none and need no registration.
    let mut bus: Option<ls2::Bus> = None;
    let mut pads: Vec<String> = Vec::new();
    // One `stopSniff` payload per pad, rebuilt only when the set changes.
    let mut stop_payloads: Vec<CString> = Vec::new();
    let mut joydev = false;
    let mut scanned: Option<Instant> = None;
    let mut asserted: Option<Instant> = None;
    while !stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        if scanned.is_none_or(|t| now.duration_since(t) >= RESCAN) {
            scanned = Some(now);
            let devices = std::fs::read_to_string("/proc/bus/input/devices").unwrap_or_default();
            let found = bluetooth_pads(&devices);
            if found != pads {
                tracing::info!("pad link: holding {found:?} out of Bluetooth sniff");
                asserted = None;
                stop_payloads = found
                    .iter()
                    .filter_map(|address| CString::new(format!("{{\"address\":\"{address}\"}}")).ok())
                    .collect();
                pads = found;
                joydev = has_joydev(&devices);
            }
            if bus.is_none() && !pads.is_empty() {
                match ls2::Bus::open() {
                    Ok(opened) => bus = Some(opened),
                    Err(e) => {
                        tracing::info!("pad link: no Luna bus ({e:#}); Bluetooth pads keep the TV's sniff policy");
                        return;
                    }
                }
            }
        }
        let Some(bus) = &bus else {
            // Parked, not slept: `Drop` unparks, so teardown never waits out the tick.
            std::thread::park_timeout(IDLE_TICK);
            continue;
        };
        let suspect =
            SNIFF_SUSPECT.load(Ordering::Relaxed) && asserted.is_none_or(|t| now.duration_since(t) >= SUSPECT_FLOOR);
        if !pads.is_empty() && (suspect || asserted.is_none_or(|t| now.duration_since(t) >= REASSERT)) {
            SNIFF_SUSPECT.store(false, Ordering::Relaxed);
            asserted = Some(now);
            for payload in &stop_payloads {
                let _ = bus.call(STOP_SNIFF_URI, payload, ls2::Call::StopSniff);
            }
        }
        bus.pump();
        std::thread::park_timeout(if pads.is_empty() { IDLE_TICK } else { TICK });
    }
    let Some(bus) = bus else { return };
    // The CX, which has no joydev, keeps reports 7.5 to 11.25 ms apart in its menus when it is left
    // alone. The slots below pin its link at 60 ms.
    if !joydev {
        return;
    }
    // `startSniff` wants HCI Sniff Mode's own parameters, not the address alone (a bare address is
    // refused with a schema error). Slots are 0.625 ms: 96–124 is a G5's own ~77 ms policy, which
    // the pad still drives the menus under.
    for address in &pads {
        let payload =
            format!("{{\"address\":\"{address}\",\"minInterval\":96,\"maxInterval\":124,\"attempt\":4,\"timeout\":1}}");
        if let Ok(payload) = CString::new(payload) {
            let _ = bus.call(START_SNIFF_URI, &payload, ls2::Call::StartSniff);
        }
    }
}

/// Whether this kernel gives its gamepads a joystick handler (`jsN`).
fn has_joydev(devices: &str) -> bool {
    use super::proc_input;
    proc_input::records(devices).any(|record| proc_input::handlers(record).any(|h| h.starts_with("js")))
}

/// Bluetooth addresses of the attached gamepads, from `/proc/bus/input/devices`.
///
/// A gamepad is a node with a joystick handler (`jsN`) or, on a kernel without joydev (the CX), with
/// gamepad buttons; that also skips a pad's touchpad and motion nodes, which share its address.
/// `I: Bus=0005` is Bluetooth — a wired pad publishes its MAC in `U: Uniq=` too, so the address
/// alone would claim a link that is not there.
pub fn bluetooth_pads(devices: &str) -> Vec<String> {
    use super::proc_input;
    let mut out = Vec::new();
    for record in proc_input::records(devices) {
        let gamepad =
            proc_input::handlers(record).any(|h| h.starts_with("js")) || proc_input::has_gamepad_buttons(record);
        let address = proc_input::link_address(record);
        if let (true, true, Some(address)) = (proc_input::is_bluetooth(record), gamepad, address) {
            if !out.contains(&address) {
                out.push(address);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{bluetooth_pads, has_joydev};

    /// A Bluetooth `DualSense`'s gamepad node counts once, its motion node does not, a wired pad and
    /// the Magic Remote never do.
    #[test]
    fn only_bluetooth_joysticks_are_held() {
        let devices = "\
I: Bus=0005 Vendor=054c Product=0ce6 Version=8100
N: Name=\"DualSense Wireless Controller\"
P: Phys=20:28:bc:0a:0b:0c
U: Uniq=A0:AB:51:12:34:56
H: Handlers=event14 js0

I: Bus=0005 Vendor=054c Product=0ce6 Version=8100
N: Name=\"DualSense Wireless Controller Motion Sensors\"
U: Uniq=A0:AB:51:12:34:56
H: Handlers=event15

I: Bus=0003 Vendor=054c Product=0ce6 Version=8111
N: Name=\"DualSense Wireless Controller\"
U: Uniq=a0:ab:51:65:43:21
H: Handlers=event17 js1

I: Bus=0005 Vendor=045e Product=0b13 Version=0509
N: Name=\"Xbox Wireless Controller\"
U: Uniq=98:7a:14:00:11:22
H: Handlers=event18 js2

I: Bus=0005 Vendor=1ea4 Product=0007 Version=0001
N: Name=\"LGE M-RCU - Builtin [0]\"
U: Uniq=
H: Handlers=kbd event2
";
        assert_eq!(bluetooth_pads(devices), vec!["a0:ab:51:12:34:56", "98:7a:14:00:11:22"]);
        assert!(has_joydev(devices));
    }

    /// The CX (webOS 5.6): no `jsN` handler, and `Uniq` is the address byte-reversed.
    #[test]
    fn a_kernel_without_joydev_still_lists_the_pad() {
        let devices = "\
I: Bus=0005 Vendor=054c Product=0ce6 Version=0100
N: Name=\"DualSense Wireless Controller\"
P: Phys=A0:AB:51:12:34:56
U: Uniq=56:34:12:51:AB:A0
H: Handlers=event12
B: KEY=3fff0000 0 0 0 0 0 0 0 0 0

I: Bus=0005 Vendor=046d Product=b35b Version=0011
N: Name=\"Keyboard\"
P: Phys=11:22:33:44:55:66
U: Uniq=66:55:44:33:22:11
H: Handlers=kbd event13
B: KEY=7 ff9f207a c14057ff febeffdf ffefffff ffffffff fffffffe
";
        assert_eq!(bluetooth_pads(devices), vec!["a0:ab:51:12:34:56"]);
        assert!(!has_joydev(devices));
    }
}
