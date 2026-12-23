//! A wired `DualSense`'s motion sensors, read off its hidraw node when the kernel publishes no
//! motion node for it.
//!
//! `hid-playstation` normally publishes the gyro and accelerometer as a node of their own, which
//! [`super::evdev`] claims and forwards. Where a pad has no such node, the samples are still in
//! every USB input report, and hidraw hands each report to every reader that has the node open,
//! so reading it here takes nothing from SDL or the kernel's input path.
//!
//! The report carries raw counts. They are calibrated the way `hid-playstation` calibrates them,
//! from the pad's own feature report `0x05`, then scaled to the wire's units — the same two steps
//! the evdev route gets from the kernel and from [`super::evdev`]'s `Sensors` respectively.

use std::ffi::CString;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use punktfunk_core::quic::RichInput;

use super::evdev::{WIRE_ACCEL_LSB_PER_G, WIRE_GYRO_LSB_PER_DEG_S};
use super::{ioctl, proc_input};

/// The USB input report's id, and the length the pad sends it at.
const INPUT_REPORT_ID: u8 = 0x01;
const INPUT_REPORT_LEN: usize = 64;

/// Offset of the first sensor axis in report `0x01`, report id included: three gyro then three
/// accelerometer axes, little-endian `i16`.
const SENSORS_AT: usize = 16;

/// The calibration feature report, and its length with the report id.
const CALIBRATION_REPORT_ID: u8 = 0x05;
const CALIBRATION_REPORT_LEN: usize = 41;
/// `HIDIOCGFEATURE(len)`'s number: `_IOC(_IOC_WRITE | _IOC_READ, 'H', 0x07, len)`.
const HIDIOCGFEATURE: u32 = 0x07;

/// `hid-playstation`'s fallback for an axis whose calibration is unusable: the sensor's full
/// range over `i16::MAX`, in degrees/second and g.
const GYRO_RANGE_DEG_S: i64 = 2048;
const ACCEL_RANGE_G: i64 = 4;

/// Fixed-point fraction bits of [`Calibration::scale`]: the divide happens once, at open.
const SCALE_SHIFT: u32 = 16;

/// Shortest gap between two sends. The evdev route sends at most every 2.5 ms, the rate the
/// motion node reports at; a pad on a faster link would otherwise send a datagram per report.
const MIN_INTERVAL: Duration = Duration::from_millis(2);

/// How long one `poll` waits, which bounds how late the reader notices its stop flag.
const POLL_MS: libc::c_int = 100;

/// Whether the kernel publishes a motion node for the pad whose `Uniq` is `uniq` — the evdev
/// reader forwards that one, and reading here as well would send every sample twice. Matched on
/// `Uniq`, which `hid-playstation` sets on all of a pad's nodes, so another pad's node does not
/// count. A pad with no `Uniq` counts any motion node with none, the conservative side of a
/// match that cannot be told apart. An unreadable file reads as "no".
pub fn has_motion_node(uniq: Option<&str>) -> bool {
    std::fs::read_to_string("/proc/bus/input/devices").is_ok_and(|devices| motion_node_in(&devices, uniq))
}

fn motion_node_in(devices: &str, uniq: Option<&str>) -> bool {
    proc_input::records(devices).any(|record| {
        record
            .lines()
            .any(|l| l.trim().starts_with("N: Name=") && l.contains("Motion Sensors"))
            && proc_input::uniq(record).as_deref() == uniq
    })
}

/// Per-axis calibration: gyro pitch/yaw/roll then accelerometer x/y/z, as the report orders them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Calibration {
    /// Raw counts subtracted before scaling. Zero on the gyro axes, as in `hid-playstation`: the
    /// pad's firmware already removes the gyro bias it reports.
    bias: [i32; 6],
    /// Raw counts → wire units, `SCALE_SHIFT` fixed point.
    scale: [i64; 6],
}

impl Calibration {
    /// From feature report `0x05` (report id included), as `hid-playstation`'s
    /// `dualsense_get_calibration_data` reads it. An axis with a zero denominator falls back to
    /// the sensor's nominal range, as the driver does for a clone or broken pad.
    fn from_report(r: &[u8; CALIBRATION_REPORT_LEN]) -> Self {
        let at = |i: usize| i32::from(i16::from_le_bytes([r[i], r[i + 1]]));
        let (pitch_bias, yaw_bias, roll_bias) = (at(1), at(3), at(5));
        let gyro_spans = [
            (at(7) - pitch_bias).abs() + (at(9) - pitch_bias).abs(),
            (at(11) - yaw_bias).abs() + (at(13) - yaw_bias).abs(),
            (at(15) - roll_bias).abs() + (at(17) - roll_bias).abs(),
        ];
        // Degrees/second the plus and minus readings span together.
        let speed_2x = i64::from(at(19) + at(21));
        let accel = [(at(23), at(25)), (at(27), at(29)), (at(31), at(33))];
        let (gyro_wire, accel_wire) = (i64::from(WIRE_GYRO_LSB_PER_DEG_S), i64::from(WIRE_ACCEL_LSB_PER_G));

        let mut bias = [0; 6];
        let mut scale = [0; 6];
        for (i, span) in gyro_spans.into_iter().enumerate() {
            scale[i] = if span == 0 {
                fixed(GYRO_RANGE_DEG_S * gyro_wire, i64::from(i16::MAX))
            } else {
                fixed(speed_2x * gyro_wire, i64::from(span))
            };
        }
        for (i, (plus, minus)) in accel.into_iter().enumerate() {
            let range_2g = plus - minus;
            if range_2g == 0 {
                scale[3 + i] = fixed(ACCEL_RANGE_G * accel_wire, i64::from(i16::MAX));
            } else {
                bias[3 + i] = plus - range_2g / 2;
                scale[3 + i] = fixed(2 * accel_wire, i64::from(range_2g));
            }
        }
        Self { bias, scale }
    }

    /// One report's raw `axes` in wire units, saturated to the wire's `i16`. Rounded toward zero,
    /// as the kernel's `mult_frac` does: a shift would floor, and a resting pad's ±1 jitter would
    /// then average half a count below zero on every axis. The divisor is a power of two, so this
    /// still compiles to shifts.
    fn apply(&self, axes: [i16; 6]) -> [i16; 6] {
        std::array::from_fn(|i| {
            let wire = (i64::from(i32::from(axes[i]) - self.bias[i]) * self.scale[i]) / (1 << SCALE_SHIFT);
            wire.clamp(i64::from(i16::MIN), i64::from(i16::MAX)) as i16
        })
    }
}

/// `numer / denom` in `SCALE_SHIFT` fixed point.
fn fixed(numer: i64, denom: i64) -> i64 {
    (numer << SCALE_SHIFT) / denom
}

/// The six raw axes out of a USB input report, or `None` for any other report.
fn parse(report: &[u8]) -> Option<[i16; 6]> {
    if report.len() < SENSORS_AT + 12 || report[0] != INPUT_REPORT_ID {
        return None;
    }
    Some(std::array::from_fn(|i| {
        i16::from_le_bytes([report[SENSORS_AT + 2 * i], report[SENSORS_AT + 2 * i + 1]])
    }))
}

/// A read-only descriptor, closed on drop.
struct Fd(libc::c_int);

impl Fd {
    fn open(path: &str) -> Option<Self> {
        let c_path = CString::new(path).ok()?;
        // SAFETY: `c_path` is NUL-terminated and outlives the call.
        let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC) };
        (fd >= 0).then_some(Self(fd))
    }

    /// The pad's calibration feature report, or `None` when the pad does not answer it whole.
    fn calibration(&self) -> Option<[u8; CALIBRATION_REPORT_LEN]> {
        let mut buf = [0u8; CALIBRATION_REPORT_LEN];
        buf[0] = CALIBRATION_REPORT_ID;
        let request = ioctl::ioc(
            ioctl::READ | ioctl::WRITE,
            b'H',
            HIDIOCGFEATURE,
            CALIBRATION_REPORT_LEN as u32,
        );
        // SAFETY: `buf` is a live local of the length the request encodes.
        let rc = unsafe { libc::ioctl(self.0, request, buf.as_mut_ptr()) };
        (usize::try_from(rc).ok() == Some(CALIBRATION_REPORT_LEN) && buf[0] == CALIBRATION_REPORT_ID).then_some(buf)
    }
}

impl Drop for Fd {
    fn drop(&mut self) {
        // SAFETY: the descriptor came from `open` and is closed exactly once.
        unsafe { libc::close(self.0) };
    }
}

/// The thread that forwards one pad's motion samples. Dropping it stops and joins the thread.
pub struct Reader {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Reader {
    /// Starts forwarding pad `pad`'s samples from the hidraw node at `path` through `send`, or
    /// `None` when the thread does not start.
    ///
    /// The thread opens the node and reads its calibration itself: that read is a USB round trip,
    /// and the caller is the stream loop. A pad that gives no calibration gets no gyro, since
    /// uncalibrated counts would aim wrong and drift.
    pub fn spawn(path: &str, pad: u8, send: impl Fn(RichInput) + Send + 'static) -> Option<Self> {
        let path = path.to_owned();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let thread = std::thread::Builder::new()
            .name("ds5-sensors".into())
            .spawn(move || {
                let Some(fd) = Fd::open(&path) else { return };
                let Some(report) = fd.calibration() else {
                    tracing::warn!("pad {pad}: no calibration from {path}; gyro not forwarded");
                    return;
                };
                tracing::info!("pad {pad}: motion sensors read off the pad's hidraw node ({path})");
                read_loop(&fd, &Calibration::from_report(&report), pad, &flag, &send);
            })
            .ok()?;
        Some(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Reads reports until `stop` or the node goes away, sending the newest sample when it moved.
fn read_loop(fd: &Fd, calibration: &Calibration, pad: u8, stop: &AtomicBool, send: &impl Fn(RichInput)) {
    let mut buf = [0u8; INPUT_REPORT_LEN];
    let mut pending = None;
    let mut sent = None;
    let mut sent_at: Option<Instant> = None;
    while !stop.load(Ordering::Relaxed) {
        let mut pfd = libc::pollfd {
            fd: fd.0,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` is a live local and the count matches.
        let rc = unsafe { libc::poll(&raw mut pfd, 1, POLL_MS) };
        if rc < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if rc == 0 {
            continue;
        }
        if pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            break;
        }
        if !drain(fd, &mut buf, &mut pending) {
            break;
        }
        let Some(raw) = pending else { continue };
        let sample = calibration.apply(raw);
        if sent == Some(sample) {
            pending = None;
            continue;
        }
        if sent_at.is_some_and(|at| at.elapsed() < MIN_INTERVAL) {
            continue;
        }
        let [gx, gy, gz, ax, ay, az] = sample;
        send(RichInput::Motion {
            pad,
            gyro: [gx, gy, gz],
            accel: [ax, ay, az],
        });
        sent = Some(sample);
        sent_at = Some(Instant::now());
        pending = None;
    }
    tracing::info!("pad {pad}: hidraw motion reader stopped");
}

/// Reads every queued report, keeping the newest raw sample in `pending`. `false` once the node
/// is gone (an unplugged pad reads as an error other than "try again").
fn drain(fd: &Fd, buf: &mut [u8; INPUT_REPORT_LEN], pending: &mut Option<[i16; 6]>) -> bool {
    loop {
        // SAFETY: `buf` is a live local of the length passed; the descriptor is open.
        let n = unsafe { libc::read(fd.0, buf.as_mut_ptr().cast(), buf.len()) };
        match usize::try_from(n) {
            Ok(0) => return false,
            Ok(len) => {
                if let Some(sample) = parse(&buf[..len]) {
                    *pending = Some(sample);
                }
            }
            Err(_) => {
                let err = std::io::Error::last_os_error();
                return matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{motion_node_in, parse, Calibration, CALIBRATION_REPORT_LEN, INPUT_REPORT_LEN, SENSORS_AT};

    /// A calibration report from a stock pad's typical values: gyro plus/minus a few counts off
    /// ±8,800 around a small bias for ±540 °/s, accelerometer ±8,192 around a small offset.
    fn report(values: [i16; 17]) -> [u8; CALIBRATION_REPORT_LEN] {
        let mut r = [0u8; CALIBRATION_REPORT_LEN];
        r[0] = 0x05;
        for (i, v) in values.iter().enumerate() {
            r[1 + 2 * i..3 + 2 * i].copy_from_slice(&v.to_le_bytes());
        }
        r
    }

    const STOCK: [i16; 17] = [
        -3, 2, 1, // gyro bias: pitch, yaw, roll
        8797, -8803, 8802, -8798, 8800, -8800, // gyro plus/minus: pitch, yaw, roll
        540, 540, // gyro speed plus/minus, °/s
        8292, -8092, 8202, -8182, 8392, -7992, // accel plus/minus: x, y, z
    ];

    #[test]
    fn a_usb_input_report_yields_its_six_raw_axes() {
        let mut r = [0u8; INPUT_REPORT_LEN];
        r[0] = 0x01;
        let axes: [i16; 6] = [1, -2, 300, -8192, 8192, -32768];
        for (i, value) in axes.iter().enumerate() {
            r[SENSORS_AT + 2 * i..SENSORS_AT + 2 * i + 2].copy_from_slice(&value.to_le_bytes());
        }
        assert_eq!(parse(&r), Some(axes));
        r[0] = 0x31;
        assert_eq!(parse(&r), None, "a Bluetooth-framed report is not this layout");
        r[0] = 0x01;
        assert_eq!(parse(&r[..SENSORS_AT + 11]), None);
    }

    #[test]
    fn calibrated_samples_land_in_wire_units() {
        let cal = Calibration::from_report(&report(STOCK));
        // 1080 °/s across a 17,600-count span: 100 °/s is ~1,630 counts, 2,000 on the wire.
        let gyro_100 = (1630.0_f64 * 1080.0 / 17600.0 * 20.0).round() as i16;
        let out = cal.apply([1630, -1630, 0, 8292, -8182, 200]);
        assert!((i32::from(out[0]) - i32::from(gyro_100)).abs() <= 1, "pitch {}", out[0]);
        assert!((i32::from(out[1]) + i32::from(gyro_100)).abs() <= 1, "yaw {}", out[1]);
        assert_eq!(out[2], 0, "the gyro is not re-biased: the firmware removed it");
        // +1 g on x and -1 g on y read 10,000 each way; the z offset (200) reads as zero.
        assert_eq!((out[3], out[4], out[5]), (10_000, -10_000, 0));
        let rest = cal.apply([1, -1, 0, 0, 0, 0]);
        assert_eq!(
            rest[0], -rest[1],
            "a count of jitter rounds the same way either side of zero"
        );
    }

    #[test]
    fn a_zero_span_falls_back_to_the_nominal_range() {
        let cal = Calibration::from_report(&report([0; 17]));
        let out = cal.apply([i16::MAX, 0, 0, i16::MAX, 0, 0]);
        assert_eq!(out[0], i16::MAX, "2048 °/s full scale saturates the wire's i16");
        assert_eq!(out[3], i16::MAX, "4 g full scale saturates too");
        assert_eq!(cal.apply([1000, 0, 0, 1000, 0, 0])[0], 1250);
    }

    #[test]
    fn only_this_pads_motion_node_counts() {
        let devices = "I: Bus=0003 Vendor=054c Product=0ce6\n\
                       N: Name=\"DualSense Wireless Controller\"\n\
                       U: Uniq=aa:bb:cc:dd:ee:01\n\
                       \n\
                       I: Bus=0003 Vendor=054c Product=0ce6\n\
                       N: Name=\"DualSense Wireless Controller Motion Sensors\"\n\
                       U: Uniq=aa:bb:cc:dd:ee:02\n";
        assert!(
            !motion_node_in(devices, Some("aa:bb:cc:dd:ee:01")),
            "another pad's node"
        );
        assert!(motion_node_in(devices, Some("aa:bb:cc:dd:ee:02")));
        assert!(!motion_node_in(devices, None));
        let lone = "N: Name=\"DualSense Wireless Controller Motion Sensors\"\nU: Uniq=\n";
        assert!(
            motion_node_in(lone, None),
            "no Uniq on either side cannot be told apart"
        );
    }
}
