//! A Switch Pro Controller's rumble as the game wrote it: which host output is a Switch rumble
//! report, the packet that carries one to the pad, and whether the reports or level rumble play
//! the pad's motors. Ungated so a macOS `task test` runs it; `platform::webos::switch_pro` writes.

use std::time::{Duration, Instant};

use pf_client_core::switch_rumble::{self, REPORT_LEN};
use punktfunk_core::quic::{HidOutput, HID_RAW_OUTPUT};

/// The length SDL's `WritePacket` pads a packet to over Bluetooth.
pub const BLUETOOTH_LEN: usize = 49;
/// The same over USB.
pub const USB_LEN: usize = 64;

/// How long a level writer can keep writing after a stop. `hid-nintendo` repeats its last level,
/// the stop included, for five 50 ms periods after the last nonzero one, each waiting on an input
/// report (15 ms apart): up to 325 ms. SDL's HIDAPI driver writes up to two queued ones 30 ms apart.
const SETTLE: Duration = Duration::from_millis(350);

/// The host's Switch rumble report in `event`, if it is one.
pub fn report(event: &HidOutput) -> Option<[u8; REPORT_LEN]> {
    match event {
        HidOutput::HidRaw {
            kind: HID_RAW_OUTPUT,
            data,
            ..
        } => switch_rumble::report(data),
        _ => None,
    }
}

/// The output report SDL's `WritePacket` sends for `report`: id `0x10`, packet number `seq` in
/// the low 4 bits, the 8 rumble bytes, zeros up to `len`.
pub fn packet(report: &[u8; REPORT_LEN], seq: u8, len: usize) -> Vec<u8> {
    let mut packet = vec![0; len];
    packet[..REPORT_LEN].copy_from_slice(report);
    packet[1] = seq & 0x0F;
    packet
}

/// Who plays one Switch Pro's motors for a session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Motors {
    /// Level rumble, until the host's first Switch rumble report.
    #[default]
    Levels,
    /// The host's reports, the first written no earlier than this.
    Reports(Instant),
    /// A write failed: level rumble for the rest of the session.
    Refused,
}

impl Motors {
    /// A host report arrived; `level` is the last level the pad was given, whether it moved a
    /// motor, and when. Returns the earliest write, or `None` once refused. The first report takes
    /// the motors, and waits only while that level may still be on its way to the pad.
    pub fn take(&mut self, level: Option<(bool, Instant)>, now: Instant) -> Option<Instant> {
        match *self {
            Self::Levels => {
                let start = match level {
                    Some((held, at)) if held || now.duration_since(at) < SETTLE => now + SETTLE,
                    _ => now,
                };
                *self = Self::Reports(start);
                Some(start)
            }
            Self::Reports(start) => Some(start),
            Self::Refused => None,
        }
    }

    /// Level rumble plays on the pad.
    pub fn levels(self) -> bool {
        !matches!(self, Self::Reports(_))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TICK: [u8; REPORT_LEN] = [0x10, 0, 0, 0x51, 0x40, 0x40, 0, 0x51, 0x40, 0x40];

    /// Only a 10-byte `0x10` output report is one; a feature report, a short one, a subcommand
    /// and every other kind of output are not.
    #[test]
    fn a_switch_rumble_report_is_a_ten_byte_output_report() {
        let raw = |kind: u8, data: &[u8]| HidOutput::HidRaw {
            pad: 0,
            kind,
            data: data.to_vec(),
        };
        assert_eq!(report(&raw(HID_RAW_OUTPUT, &TICK)), Some(TICK));
        assert_eq!(report(&raw(1, &TICK)), None, "a feature report");
        assert_eq!(report(&raw(HID_RAW_OUTPUT, &TICK[..9])), None, "short");
        let mut subcommand = TICK;
        subcommand[0] = 0x01;
        assert_eq!(report(&raw(HID_RAW_OUTPUT, &subcommand)), None);
        let led = HidOutput::Led {
            pad: 0,
            r: 1,
            g: 2,
            b: 3,
        };
        assert_eq!(report(&led), None);
    }

    /// The pad's packet: the report's id and rumble bytes, this link's packet number in place of
    /// the host's, zeros to SDL's length for the transport.
    #[test]
    fn a_packet_carries_the_packet_number_and_pads_to_the_transport() {
        let mut from_host = TICK;
        from_host[1] = 0x07;
        let bt = packet(&from_host, 0x13, BLUETOOTH_LEN);
        assert_eq!(bt.len(), 49);
        assert_eq!((bt[0], bt[1]), (0x10, 0x03), "low 4 bits of this link's number");
        assert_eq!(bt[2..10], TICK[2..10]);
        assert!(bt[10..].iter().all(|&b| b == 0));
        let usb = packet(&switch_rumble::NEUTRAL, 15, USB_LEN);
        assert_eq!(usb.len(), 64);
        assert_eq!(usb[..10], [0x10, 15, 0, 0x01, 0x40, 0x40, 0, 0x01, 0x40, 0x40]);
        assert!(usb[10..].iter().all(|&b| b == 0));
    }

    /// The first report waits only while a level may still reach the pad, later ones keep that
    /// start, and a refused route plays levels for good.
    #[test]
    fn reports_take_the_motors_until_a_write_fails() {
        let now = Instant::now();
        let ms = Duration::from_millis;
        let first = |level| Motors::default().take(level, now);
        assert_eq!(first(None), Some(now), "never rumbled");
        assert_eq!(first(Some((true, now - ms(5000)))), Some(now + SETTLE), "a held level");
        assert_eq!(
            first(Some((false, now - ms(10)))),
            Some(now + SETTLE),
            "a stop just written"
        );
        assert_eq!(first(Some((false, now - ms(500)))), Some(now), "a stop long out");

        let mut motors = Motors::default();
        assert!(motors.levels());
        assert_eq!(motors.take(Some((true, now)), now), Some(now + SETTLE));
        assert!(!motors.levels(), "the reports own the motors");
        assert_eq!(motors.take(None, now + ms(500)), Some(now + SETTLE), "the start holds");
        motors = Motors::Refused;
        assert!(motors.levels());
        assert_eq!(motors.take(None, now), None, "refused for the session");
    }
}
