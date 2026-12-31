//! A wired pad's HID output path, `/dev/hidraw*`: a `DualSense`'s effects, a Switch Pro's rumble.
//!
//! **Why this exists next to the Luna route.** Everything in [`super::dualsense`] reaches the pad
//! through `com.webos.service.bluetooth2`, which a USB pad is not on — it has no Bluetooth link to
//! address, even though `hid-playstation` still publishes its MAC as `U: Uniq=` (see
//! `dualsense::bluetooth_address`). The kernel's hidraw node is what reaches a wired pad, and it needs no
//! service, no CRC and no sniff: one 63-byte `0x02` report per write (`dualsense::USB_REPORT_LEN`).
//!
//! **The node exists, contrary to what this client used to record.** An earlier probe concluded
//! the jail had no hidraw at all; it ran with no pad plugged in, and `hid-playstation` only creates
//! a node for a device that is actually there. With a pad attached the jail exposes
//! `/dev/hidraw0`, `root:jailer` and read-write — the same group the app runs in (verified on a
//! G5, webOS 10.3, non-rooted). There is no `/sys/class/hidraw` in the jail, so the node is found
//! by asking each candidate what it is rather than by walking sysfs.

use std::ffi::CString;

use anyhow::{bail, Result};

use super::gamepad::Pad;
use super::ioctl;

/// `BUS_USB` as hidraw reports it. A Bluetooth pad's output takes the Luna route (a `DualSense`'s
/// with its `0x31` framing and CRC), so this transport claims USB only.
const BUS_USB: u32 = 0x03;

/// How many `/dev/hidraw*` nodes to ask about. The jail has published exactly one so far; a
/// handful covers a set with other HID devices attached without walking a sysfs that isn't there.
const MAX_NODES: u8 = 10;

/// `HIDIOCGRAWINFO`: `_IOR('H', 0x03, struct hidraw_devinfo)`, which is `{u32 bus, s16 vendor,
/// s16 product}` — 8 bytes.
const HIDIOCGRAWINFO: libc::c_ulong = ioctl::ioc(ioctl::READ, b'H', 0x03, 8);

/// `HIDIOCGRAWPHYS(len)`'s number: `_IOC(_IOC_READ, 'H', 0x05, len)`.
const HIDIOCGRAWPHYS: u8 = 0x05;
/// `HIDIOCGRAWUNIQ(len)`'s number: `_IOC(_IOC_READ, 'H', 0x08, len)`. Newer kernels only; a miss
/// falls back.
const HIDIOCGRAWUNIQ: u8 = 0x08;

/// What `HIDIOCGRAWINFO` fills in.
#[repr(C)]
#[derive(Default)]
struct DevInfo {
    bustype: u32,
    vendor: i16,
    product: i16,
}

/// What a hidraw node shares with the evdev nodes the kernel built from the same device. Not its
/// `Uniq`: webOS 6's kernel (4.4) has no `HIDIOCGRAWUNIQ`.
pub struct Identity {
    pub vendor: u16,
    pub product: u16,
    pub phys: String,
}

/// An open `/dev/hidraw*`.
pub struct Hidraw {
    fd: libc::c_int,
    /// Kept for the log line that says which node was claimed; nodes are not stable across replug.
    pub path: String,
}

impl Hidraw {
    fn open(path: &str, flags: libc::c_int) -> Option<Self> {
        let c_path = CString::new(path).ok()?;
        // SAFETY: `c_path` is NUL-terminated and outlives the call.
        let fd = unsafe { libc::open(c_path.as_ptr(), flags | libc::O_NONBLOCK | libc::O_CLOEXEC) };
        (fd >= 0).then(|| Self {
            fd,
            path: path.to_string(),
        })
    }

    /// The wired `pad` at `path`, or `None` when that node is anything else.
    ///
    /// Opened read-write: a node that only opens read-only is no use here, and taking it anyway
    /// would report success for a transport that cannot carry a single effect.
    pub fn open_wired(path: &str, pad: Pad) -> Option<Self> {
        Self::open(path, libc::O_RDWR).filter(|node| node.is_wired(pad))
    }

    /// Every wired `pad` node the jail exposes, with its `Uniq` where the kernel reports one.
    pub fn wired(pad: Pad) -> Vec<(Self, Option<String>)> {
        (0..MAX_NODES)
            .filter_map(|n| Self::open_wired(&format!("/dev/hidraw{n}"), pad))
            .map(|node| {
                let uniq = node.uniq();
                (node, uniq)
            })
            .collect()
    }

    /// The Bluetooth device at `address` (lowercase), opened for reading only.
    pub fn bluetooth(address: &str) -> Option<Self> {
        (0..MAX_NODES)
            .filter_map(|n| Self::open(&format!("/dev/hidraw{n}"), libc::O_RDONLY))
            .find(|node| node.uniq().as_deref() == Some(address))
    }

    /// This node as a `poll` entry that waits for the next report.
    pub fn readable(&self) -> libc::pollfd {
        libc::pollfd {
            fd: self.fd,
            events: libc::POLLIN,
            revents: 0,
        }
    }

    /// The device's `Uniq` (a `DualSense`'s MAC), lowercased.
    pub fn uniq_of(path: &str) -> Option<String> {
        Self::open(path, libc::O_RDONLY)?.uniq()
    }

    /// The [`Identity`] of the device behind the node at `path`, whichever bus it is on.
    pub fn identity_of(path: &str) -> Option<Identity> {
        let node = Self::open(path, libc::O_RDONLY)?;
        let info = node.info()?;
        Some(Identity {
            vendor: info.vendor as u16,
            product: info.product as u16,
            phys: node.string_ioctl(HIDIOCGRAWPHYS)?.trim().to_string(),
        })
    }

    /// The USB device path the kernel built this node's `phys` from (`usb-<host>-<port>`), the
    /// same string USB audio names its card by — which is what ties a pad to its own card.
    pub fn usb_path(&self) -> Option<String> {
        let phys = self.string_ioctl(HIDIOCGRAWPHYS)?;
        phys.split("/input")
            .next()
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(str::to_string)
    }

    /// The node's `uniq`, lowercased — a pad's MAC, which `hid-playstation` also gives every
    /// input node it publishes for the pad.
    pub fn uniq(&self) -> Option<String> {
        self.string_ioctl(HIDIOCGRAWUNIQ)
            .map(|u| u.trim().to_ascii_lowercase())
            .filter(|u| !u.is_empty())
    }

    /// One of hidraw's variable-length string queries (`_IOC(_IOC_READ, 'H', nr, len)`), up to its NUL.
    fn string_ioctl(&self, nr: u8) -> Option<String> {
        let mut buf = [0u8; 128];
        let request = ioctl::ioc(ioctl::READ, b'H', u32::from(nr), buf.len() as u32);
        // SAFETY: `buf` is a live local of the length the request encodes.
        let rc = unsafe { libc::ioctl(self.fd, request, buf.as_mut_ptr()) };
        if rc <= 0 {
            return None;
        }
        let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        std::str::from_utf8(&buf[..end]).ok().map(str::to_string)
    }

    /// The driver's own answer to which device this is.
    fn info(&self) -> Option<DevInfo> {
        let mut info = DevInfo::default();
        // SAFETY: `info` is a live local of exactly the size the ioctl writes.
        let rc = unsafe { libc::ioctl(self.fd, HIDIOCGRAWINFO, &raw mut info) };
        (rc >= 0).then_some(info)
    }

    /// Whether this node is `pad` on USB.
    fn is_wired(&self, pad: Pad) -> bool {
        self.info()
            .is_some_and(|info| info.bustype == BUS_USB && pad.is(info.vendor as u16, info.product as u16))
    }

    /// Takes the next queued input report into `buf` and returns its length, or `None` once the
    /// queue is empty. Every reader of a node gets every report, so this takes nothing from others.
    pub fn read_report(&self, buf: &mut [u8]) -> std::io::Result<Option<usize>> {
        // SAFETY: `buf` is a live slice; the fd is owned by `self` and open until `Drop`.
        let n = unsafe { libc::read(self.fd, buf.as_mut_ptr().cast(), buf.len()) };
        if let Ok(n) = usize::try_from(n) {
            return Ok((n > 0).then_some(n));
        }
        let err = std::io::Error::last_os_error();
        match err.kind() {
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted => Ok(None),
            _ => Err(err),
        }
    }

    /// Writes one output report. `report[0]` is the report id.
    ///
    /// A short write is a failure, not a partial send: the pad reads a report whole, and half of
    /// one is a malformed effect rather than a slower one.
    pub fn write_report(&self, report: &[u8]) -> Result<()> {
        // SAFETY: `report` is a live slice; the fd is owned by `self` and open until `Drop`.
        let n = unsafe { libc::write(self.fd, report.as_ptr().cast(), report.len()) };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            bail!("write to {}: {err}", self.path);
        }
        if n as usize != report.len() {
            bail!("short write to {}: {n} of {} bytes", self.path, report.len());
        }
        Ok(())
    }
}

impl Drop for Hidraw {
    fn drop(&mut self) {
        // SAFETY: `fd` came from `open` and is closed exactly once.
        unsafe { libc::close(self.fd) };
    }
}
