//! A Switch Pro Controller's rumble as the game wrote it: the host's `0x10` rumble reports,
//! paced by [`Pacer`] and written to the pad raw, so both bands of each side play at the game's
//! own frequencies. Over Bluetooth the reports go through the TV's HID service as
//! [`super::dualsense`]'s do, over a cable through the pad's hidraw node ([`super::hidraw`]).
//!
//! Writes run on a thread of their own: the pad stops a rumble that is not written again within
//! 50 ms, and the stream loop can stall for longer. Bluetooth needs the in-process Luna bus; a
//! `luna-send-pub` spawn per write would black out the video plane (`docs/NOTES.md`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use pf_client_core::switch_rumble::{Pacer, NEUTRAL, REPORT_LEN};

use super::dualsense::{self, Link};
use super::hidraw::Hidraw;
use super::ls2;
use crate::core::switch_pro::{self, Motors};
use crate::services::feedback::{Mailbox, Received};

/// The writer's tick while the pacer has work: a 40 ms refresh lands by 45 ms, inside the pad's
/// 50 ms.
const TICK: Duration = Duration::from_millis(5);

/// A host report, and the earliest the first write may go out.
type Queued = ([u8; REPORT_LEN], Instant);

/// One Switch Pro's rumble route for a session. Dropping it writes a stop to a pad left playing,
/// unless a write was refused: the pad then ends the unrefreshed rumble itself.
pub struct Rumble {
    motors: Motors,
    mailbox: Arc<Mailbox<Queued>>,
    /// Set by the writer when a write fails.
    failed: Arc<AtomicBool>,
    /// `None` only after [`Drop`] has taken and joined it.
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Rumble {
    /// Starts the writer for the pad on `link`; `None` when the thread does not start.
    pub fn new(link: Link) -> Option<Self> {
        let mailbox = Arc::new(Mailbox::new());
        let failed = Arc::new(AtomicBool::new(false));
        let (receiver, flag) = (mailbox.clone(), failed.clone());
        let thread = std::thread::Builder::new()
            .name("switch-rumble".into())
            .spawn(move || run(link, &receiver, &flag))
            .ok()?;
        Some(Self {
            motors: Motors::Levels,
            mailbox,
            failed,
            thread: Some(thread),
        })
    }

    /// Queues a host report; `level` is the last level the pad was given and when. True when this
    /// report takes the motors from level rumble: the caller stops the level.
    pub fn take(&mut self, report: [u8; REPORT_LEN], level: Option<(bool, Instant)>, now: Instant) -> bool {
        let had_levels = self.levels();
        let Some(start) = self.motors.take(level, now) else {
            return false;
        };
        self.mailbox.replace((report, start));
        had_levels
    }

    /// Whether level rumble plays on this pad: until the first host report, and for the rest of
    /// the session once a write fails.
    pub fn levels(&mut self) -> bool {
        if self.failed.load(Ordering::Relaxed) {
            self.motors = Motors::Refused;
        }
        self.motors.levels()
    }
}

impl Drop for Rumble {
    fn drop(&mut self) {
        // The writer takes what is queued, then writes the stop.
        self.mailbox.close();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn run(link: Link, mailbox: &Mailbox<Queued>, failed: &AtomicBool) {
    let Some(mut writer) = Writer::open(link) else {
        failed.store(true, Ordering::Relaxed);
        return;
    };
    // A late refresh lets the pad stop; a refusal (the jail may deny it) is harmless.
    // SAFETY: no pointers; `who` 0 names this thread.
    if unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, -10) } != 0 {
        tracing::debug!(
            "Switch Pro rumble: thread priority unchanged ({})",
            std::io::Error::last_os_error()
        );
    }
    let mut pacer: Option<Pacer> = None;
    // A report the pacer holds that is not written yet.
    let mut queued = false;
    loop {
        let busy = queued || pacer.as_ref().is_some_and(Pacer::playing);
        match mailbox.receive(busy.then(|| Instant::now() + TICK)) {
            Received::State((report, start)) => {
                pacer
                    .get_or_insert_with(|| Pacer::not_before(start))
                    .take(report, Instant::now());
                queued = true;
            }
            Received::Deadline => {}
            Received::Closed => break,
        }
        let Some(report) = pacer.as_mut().and_then(|p| p.due(Instant::now())) else {
            continue;
        };
        queued = false;
        if let Err(e) = writer.write(&report) {
            tracing::warn!("Switch Pro rumble report refused; level rumble from here: {e:#}");
            failed.store(true, Ordering::Relaxed);
            return;
        }
    }
    if let Some(wait) = pacer.and_then(|p| p.stop_wait(Instant::now())) {
        std::thread::sleep(wait);
        let _ = writer.write(&NEUTRAL);
    }
}

/// Where one pad's packets go.
enum Out {
    Bluetooth(ls2::Bus, String),
    Usb(Hidraw),
}

/// One pad's link, and the packet number its next write carries.
struct Writer {
    out: Out,
    seq: u8,
    payload: Vec<u8>,
}

impl Writer {
    /// `None` for a Bluetooth pad when the hub refuses this TV the in-process bus.
    fn open(link: Link) -> Option<Self> {
        let out = match link {
            Link::Bluetooth(address) => match ls2::Bus::open() {
                Ok(bus) => Out::Bluetooth(bus, address),
                Err(e) => {
                    tracing::info!("Switch Pro rumble: in-process Luna bus unavailable ({e:#}); level rumble only");
                    return None;
                }
            },
            Link::Usb(node) => Out::Usb(node),
        };
        Some(Self {
            out,
            seq: 0,
            payload: Vec::new(),
        })
    }

    /// Writes one report with this link's next packet number. The Bluetooth service answers
    /// asynchronously, so its refusal fails the write after the refused one.
    fn write(&mut self, report: &[u8; REPORT_LEN]) -> anyhow::Result<()> {
        let len = match self.out {
            Out::Bluetooth(..) => switch_pro::BLUETOOTH_LEN,
            Out::Usb(_) => switch_pro::USB_LEN,
        };
        let packet = switch_pro::packet(report, self.seq, len);
        self.seq = self.seq.wrapping_add(1);
        match &self.out {
            Out::Bluetooth(bus, address) => {
                let payload = dualsense::payload_for(&mut self.payload, address, &packet)?;
                bus.call(dualsense::SEND_DATA_URI, payload, ls2::Call::SendReport)?;
                bus.pump();
                if bus.refused() {
                    anyhow::bail!(ls2::REPLIES.take_failure().unwrap_or_else(|| "sendData refused".into()));
                }
                Ok(())
            }
            Out::Usb(node) => node.write_report(&packet),
        }
    }
}
