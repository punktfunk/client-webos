//! Keeps the compositor off a game pad it takes for a keyboard.
//!
//! surface-manager opens the evdev node of a pad the kernel also hands to its `kbd` handler. On
//! webOS 6.5 it reads such a pad's axis numbers as key codes (an Xbox Elite 2 over Bluetooth,
//! `045e:0b22`): the right stick's X is axis 2, `KEY_1`, whose long press opens Quick Access 1, and
//! the left trigger is axis 10, `KEY_9`, whose long press opens the TV's self-diagnosis. The
//! keys reach this app as well: the left stick's Y is axis 1, `KEY_ESC`, Back in the menus.
//!
//! `EVIOCGRAB` on that node starves the compositor. SDL must keep its input, and it reads the same
//! pad either way: through `/dev/hidraw*` when the pad was there at launch, through the evdev node
//! when it joined later.
//!
//! - **hidraw:** the node is opened here and grabbed. hidraw hands every report to its own
//!   readers, whoever holds the evdev node.
//! - **evdev:** the grab goes through a duplicate of SDL's own descriptor. The kernel grants it to
//!   the open file behind both, so SDL is the one reader left. A grab through a second open would
//!   starve SDL and the pad would go dead.
//!
//! Held while the app has focus, the stop dialog and the dial included: both are driven with the
//! pad, so handing the node back there would bring the TV's shortcuts back with it.

use std::fs::File;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::os::unix::io::{AsRawFd, BorrowedFd, RawFd};
use std::time::{Duration, Instant};

use sdl3::joystick::JoystickId;

use super::evdev;
use super::hidraw::{Hidraw, Identity};
use super::proc_input;

/// How often a node whose pad has a button down is tried again.
const RETRY: Duration = Duration::from_millis(50);

/// A pad's evdev node, kept for its grab alone: nothing reads it here.
struct Node {
    file: File,
    path: String,
    grabbed: bool,
}

impl Drop for Node {
    fn drop(&mut self) {
        // Closing alone is not enough for a duplicate: SDL's descriptor keeps the file open, and
        // the grab with it.
        if self.grabbed {
            if let Err(e) = evdev::grab(self.file.as_raw_fd(), false) {
                // An unplugged pad's node is gone, and its grab with it.
                tracing::debug!("pad node {} not handed back: {e}", self.path);
            }
        }
    }
}

/// The evdev nodes held for the attached pads. Dropping it hands them all back.
#[derive(Default)]
pub struct PadGrab {
    /// The pads `nodes` was built for, by SDL instance and device path.
    pads: Vec<(JoystickId, Option<String>)>,
    nodes: Vec<Node>,
    tried: Option<Instant>,
}

impl PadGrab {
    /// Brings the grabs in line with the open `pads` and the app's focus. Cheap when nothing
    /// changed, so it runs every tick.
    pub fn sync<'a>(&mut self, focused: bool, pads: impl Iterator<Item = (JoystickId, Option<&'a str>)> + Clone) {
        if !focused {
            // The launcher in front is navigated with the pad.
            self.pads.clear();
            self.nodes.clear();
            return;
        }
        let mut known = self.pads.iter();
        let same = pads
            .clone()
            .all(|(id, path)| known.next().is_some_and(|(k, p)| *k == id && p.as_deref() == path))
            && known.next().is_none();
        if !same {
            self.pads = pads.map(|(id, path)| (id, path.map(str::to_string))).collect();
            self.nodes = open_nodes(&self.pads);
            self.tried = None;
        }
        if self.nodes.iter().all(|n| n.grabbed) || self.tried.is_some_and(|at| at.elapsed() < RETRY) {
            return;
        }
        let first_try = self.tried.replace(Instant::now()).is_none();
        self.nodes.retain_mut(|node| {
            // A button down now was pressed in the compositor's sight. Grabbed here, its release
            // would never arrive there and the TV would hold the key.
            if node.grabbed {
                return true;
            }
            if evdev::any_key_down(node.file.as_raw_fd()) {
                if first_try {
                    tracing::info!("pad node {} has a button down, held once it is up", node.path);
                }
                return true;
            }
            match evdev::grab(node.file.as_raw_fd(), true) {
                Ok(()) => {
                    tracing::info!("pad node held from the TV: {}", node.path);
                    node.grabbed = true;
                    true
                }
                Err(e) => {
                    tracing::warn!("EVIOCGRAB failed on {}: {e}", node.path);
                    false
                }
            }
        });
    }
}

/// The evdev node of every pad in `pads` that the compositor takes for a keyboard.
fn open_nodes(pads: &[(JoystickId, Option<String>)]) -> Vec<Node> {
    let paths = || pads.iter().filter_map(|(_, path)| path.as_deref());
    let hidraw: Vec<Identity> = paths()
        .filter(|p| p.starts_with("/dev/hidraw"))
        .filter_map(Hidraw::identity_of)
        .collect();
    let sdl_nodes: Vec<&str> = paths().filter(|p| p.starts_with("/dev/input/")).collect();
    if hidraw.is_empty() && sdl_nodes.is_empty() {
        return Vec::new();
    }
    let devices = std::fs::read_to_string("/proc/bus/input/devices").unwrap_or_default();
    nodes_of(&devices, &hidraw, &sdl_nodes)
        .into_iter()
        .filter_map(|path| {
            let file = if sdl_nodes.contains(&path.as_str()) {
                sdl_file(&path)
            } else {
                std::fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(&path)
            };
            let file = file.inspect_err(|e| tracing::warn!("pad node {path}: {e}")).ok()?;
            Some(Node {
                file,
                path,
                grabbed: false,
            })
        })
        .collect()
}

/// A duplicate of the descriptor this process already has open on `path`, which is SDL's. An error
/// unless there is exactly one: a grab through the wrong one would cut SDL off.
fn sdl_file(path: &str) -> std::io::Result<File> {
    let rdev = std::fs::metadata(path)?.rdev();
    let mut found = None;
    for entry in std::fs::read_dir("/proc/self/fd")?.flatten() {
        let Some(fd) = entry.file_name().to_str().and_then(|n| n.parse::<RawFd>().ok()) else {
            continue;
        };
        // SAFETY: borrowed for this call alone. Another thread may close `fd` meanwhile, which
        // fails the duplication or yields another file; the check below is on the duplicate.
        let Ok(own) = unsafe { BorrowedFd::borrow_raw(fd) }.try_clone_to_owned() else {
            continue;
        };
        let file = File::from(own);
        let same = file
            .metadata()
            .is_ok_and(|m| m.file_type().is_char_device() && m.rdev() == rdev);
        if same && found.replace(file).is_some() {
            return Err(std::io::Error::other("open more than once, not held from the TV"));
        }
    }
    found.ok_or_else(|| std::io::Error::other("not open here, not held from the TV"))
}

/// The evdev nodes in `devices` (`/proc/bus/input/devices`) that carry the gamepad of one of the
/// `hidraw` devices or are one of `sdl_nodes`, and that the kernel also treats as a keyboard. The
/// compositor leaves the others alone.
fn nodes_of(devices: &str, hidraw: &[Identity], sdl_nodes: &[&str]) -> Vec<String> {
    proc_input::records(devices)
        .filter(|record| proc_input::has_gamepad_buttons(record))
        .filter(|record| proc_input::handlers(record).any(|h| h == "kbd"))
        .filter_map(|record| {
            let event = proc_input::handlers(record).find(|h| h.starts_with("event"))?;
            let path = format!("/dev/input/{event}");
            let (ids, phys) = (proc_input::ids(record), proc_input::phys(record));
            // `phys` alone can be the TV's Bluetooth adapter, shared by everything on it.
            let read_raw = hidraw
                .iter()
                .any(|pad| ids == Some((pad.vendor, pad.product)) && phys == Some(pad.phys.as_str()));
            (read_raw || sdl_nodes.contains(&path.as_str())).then_some(path)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As a webOS 6.5.3 TV lists them, with made-up addresses.
    const DEVICES: &str = "\
I: Bus=0003 Vendor=0000 Product=0000 Version=0004
N: Name=\"LGE M-RCU - Builtin [0]\"
P: Phys=
S: Sysfs=/devices/virtual/input/input3
U: Uniq=
H: Handlers=kbd mouse0 js0 event3 
B: KEY=7f0350 fc00 0 0 60000007 cdffffff 80bee01f f0030004 88000000 40 0 7fffff ffffffff 20206003 e9081e28 0 0 0 0 0 0 0 0 0 0 1000 100fc000 2001440 0 0 70000 20000 2018000 4180 10801 9e1680 0 0 10000ffc

I: Bus=0005 Vendor=045e Product=0b22 Version=0101
N: Name=\"Xbox Wireless Controller\"
P: Phys=01:02:03:04:05:06
S: Sysfs=/devices/virtual/misc/uhid/0005:045E:0B22.0068/input/input17
U: Uniq=06:05:04:03:02:01
H: Handlers=kbd js5 event12 
B: EV=10001b
B: KEY=7fff0000 0 10000 0 80 0 e080ffdf 1cfffff ffffffff fffffffe
B: ABS=30627

";

    fn elite(phys: &str) -> Identity {
        Identity {
            vendor: 0x045e,
            product: 0x0b22,
            phys: phys.into(),
        }
    }

    #[test]
    fn finds_the_hidraw_pads_own_node() {
        assert_eq!(
            nodes_of(DEVICES, &[elite("01:02:03:04:05:06")], &[]),
            ["/dev/input/event12"]
        );
    }

    #[test]
    fn finds_a_node_sdl_reads_itself() {
        assert_eq!(nodes_of(DEVICES, &[], &["/dev/input/event12"]), ["/dev/input/event12"]);
    }

    #[test]
    fn leaves_a_pad_the_tv_does_not_read() {
        // An 8BitDo Ultimate over Bluetooth: no `kbd` handler.
        let devices = DEVICES.replace("Handlers=kbd js5", "Handlers=js5");
        assert!(nodes_of(&devices, &[], &["/dev/input/event12"]).is_empty());
    }

    #[test]
    fn duplicates_the_one_descriptor_open_here() {
        let path = "/dev/full";
        assert!(sdl_file(path).is_err());
        let first = File::open(path).unwrap();
        assert_eq!(
            sdl_file(path).unwrap().metadata().unwrap().rdev(),
            first.metadata().unwrap().rdev()
        );
        let _second = File::open(path).unwrap();
        assert!(sdl_file(path).is_err());
    }

    #[test]
    fn leaves_every_other_device() {
        assert!(nodes_of(DEVICES, &[elite("0a:0b:0c:0d:0e:0f")], &[]).is_empty());
        let other_model = Identity {
            product: 0x0b13,
            ..elite("01:02:03:04:05:06")
        };
        assert!(nodes_of(DEVICES, &[other_model], &[]).is_empty());
        // The remote has no `Phys`, and neither may a pad without one match it.
        let nameless = Identity {
            vendor: 0,
            product: 0,
            phys: String::new(),
        };
        assert!(nodes_of(DEVICES, &[nameless], &[]).is_empty());
    }
}
