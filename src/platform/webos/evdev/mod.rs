//! Raw HID mouse **and keyboard** input straight from `/dev/input/event*`, bypassing SDL.
//!
//! **Also a pad's touchpad and motion sensors.** Those are two more evdev nodes the compositor
//! would otherwise turn into cursors; this reader claims them and [`pad`] decodes them into rich
//! input for the host's virtual pad — the only route a game's touchpad swipes and gyro aiming
//! have.
//!
//! **Why.** SDL mouse events on webOS come from the compositor's pointer, smoothed/resampled
//! for a wrist-waved remote rather than a 125–1000 Hz mouse — jittery deltas no matter what the
//! client does with them. evdev is the same bypass aurora-tv ships as "Use Hardware Mouse".
//! Keyboards need the same exclusive grab, and in **both** cursor modes: an ungrabbed USB
//! keyboard still reaches surface-manager, which reads modifier+click as a system gesture and
//! warps its pointer to screen centre — the TV cursor and the host's then fight each other, which
//! is what made Ctrl/Alt/Shift unusable in a CAD app.
//!
//! **Two cursor modes.** Capture on (games): mouse nodes are grabbed too, SDL relative is off,
//! the compositor pointer is hidden. Capture off (desktop/absolute): a pointer-only node is left
//! with the compositor so the TV cursor stays the one you aim — only keyboards are taken.
//!
//! **Access.** Unlike a Bluetooth pad's `/dev/hidraw*` (none in the jail, see `dualsense.rs`),
//! evdev nodes are reachable: `root:compositor 0660`, and the app's uid carries gid 505 in its
//! supplementary groups — verified on-device, non-rooted, webOS 10.3.
//!
//! **Grabbed while active.** `EVIOCGRAB` is scoped to [`HidInput::set_active`], not held for the
//! reader's whole life. The grab is what keeps the compositor quiet (see `cursor.rs`): an
//! ungrabbed node leaves it drawing its own pointer from the same evdev reports we forward.
//! Scoping it to "caller wants it" rather than the reader's whole life bounds a wedged thread's
//! blast radius to "no HID input" instead of "no mouse input at all, TV-wide" — the kernel
//! releases the grab the moment our fd closes (including on panic), and the surface-manager's own
//! fd stays open throughout, just starved of events while ours holds it.
//! The Magic Remote never matches the mouse/keyboard filter: its keys reach the app through SDL.
//! A scan still opens its own node, ungrabbed, as a [`RemoteNode`] for the caller to read, since
//! SDL's keys name no device. [`HidInput::keyboard_busy`] drops SDL's echo of a HID keyboard.
//!
//! **One flag, two effects.** "Grabbed" and "forwarded to the host" are the same condition by
//! construction, not two atomics a caller has to keep in sync: [`HidInput::set_active`]`(false)`
//! both releases the node and stops calling `sink`, in one store — needed for the disconnect
//! dialog, which hands the pointer back to the Magic Remote and needs a HID mouse to go quiet for
//! the same window. A claimed pad touchpad is the one exception on both counts: it stays grabbed
//! (handing it back is what re-creates the cursor it exists to suppress) and its contacts still
//! reach the sink, since a dropped lift is a finger the host holds down forever.

use std::os::unix::io::RawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use punktfunk_core::input::InputEvent;
use punktfunk_core::quic::RichInput;

mod pad;

use pad::Pad;
pub(super) use pad::{WIRE_ACCEL_LSB_PER_G, WIRE_GYRO_LSB_PER_DEG_S};

use super::ioctl;
use super::keyboard;
use super::mouse;

const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_REL: u16 = 0x02;
const EV_ABS: u16 = 0x03;

/// End of one report — every `EV_ABS` since the last one describes the same instant, so [`pad`]
/// only sends contacts and motion samples here.
const SYN_REPORT: u16 = 0x00;
/// The kernel's per-client ring overflowed and dropped events, a release possibly among them.
/// Everything up to the next [`SYN_REPORT`] is a partial report.
const SYN_DROPPED: u16 = 0x03;

const ABS_X: u16 = 0x00;
const ABS_Y: u16 = 0x01;
const REL_X: u16 = 0x00;
const REL_Y: u16 = 0x01;
const REL_HWHEEL: u16 = 0x06;
const REL_WHEEL: u16 = 0x08;

const BTN_LEFT: u16 = 0x110;
const BTN_RIGHT: u16 = 0x111;
const BTN_MIDDLE: u16 = 0x112;
const BTN_SIDE: u16 = 0x113;
const BTN_EXTRA: u16 = 0x114;

const KEY_LEFTCTRL: u16 = 29;
const KEY_A: u16 = 30;

/// `poll` revents bits that mean the node is gone, not readable.
const DEAD: libc::c_short = libc::POLLERR | libc::POLLHUP | libc::POLLNVAL;

/// `poll` wakeup cadence — bounds stop latency and hot-plug pickup delay.
const POLL_TIMEOUT_MS: i32 = 200;

/// Caps how often a burst of ready reads re-triggers `poll` — a report already coalesces every
/// pending event, so re-draining and forwarding faster than this is pure CPU/host-injection
/// churn, not smoother motion. A moving 1kHz mouse would otherwise make `poll` return
/// continuously (see `reader_loop`), spinning this thread and sending at the device's own rate.
const MOTION_INTERVAL: Duration = Duration::from_millis(2); // 500 Hz
/// How often to rescan `/dev/input` for devices plugged in mid-session.
const RESCAN_INTERVAL: Duration = Duration::from_secs(2);

/// Kernel `struct input_event`. Built on `libc::timeval` rather than a fixed 16 bytes so the
/// layout follows the target's word size instead of assuming 32-bit.
#[repr(C)]
#[derive(Clone, Copy)]
struct InputEventRaw {
    time: libc::timeval,
    kind: u16,
    code: u16,
    value: i32,
}

/// Events one `read` takes. A whole number of them, so a full buffer always means more may be
/// queued: a byte count that isn't a multiple (1024 against a 64-bit preview's 24-byte events)
/// made every full read look short and ended the drain early.
const READ_EVENTS: usize = 64;

/// One `read`'s worth of raw events, in bytes.
const READ_BYTES: usize = READ_EVENTS * std::mem::size_of::<InputEventRaw>();

/// The events in one `read`'s bytes — evdev only ever hands out whole ones.
fn events(bytes: &[u8]) -> impl Iterator<Item = InputEventRaw> + '_ {
    bytes.chunks_exact(std::mem::size_of::<InputEventRaw>()).map(|chunk| {
        // SAFETY: `InputEventRaw` is plain `repr(C)` integers with no padding invariants, and the
        // chunk is exactly its size; read unaligned because a byte buffer carries no alignment
        // guarantee.
        unsafe { chunk.as_ptr().cast::<InputEventRaw>().read_unaligned() }
    })
}

/// `_IOC(_IOC_READ, 'E', nr, len)` — the evdev ioctls aren't in the `libc` crate.
const fn eviocg(nr: u32, len: u32) -> libc::c_ulong {
    ioctl::ioc(ioctl::READ, b'E', nr, len)
}

/// `EVIOCGRAB` = `_IOW('E', 0x90, int)`. The kernel reads the argument by value (`1` grabs, `0`
/// releases), not as a pointer, despite the `_IOW` direction.
const fn eviocgrab() -> libc::c_ulong {
    ioctl::ioc(ioctl::WRITE, b'E', 0x90, 4)
}

/// `EVIOCSREP` = `_IOW('E', 0x03, unsigned int[2])` — `[REP_DELAY, REP_PERIOD]` in ms, what the
/// kernel generates `value == 2` autorepeat from.
const fn eviocsrep() -> libc::c_ulong {
    ioctl::ioc(ioctl::WRITE, b'E', 0x03, 8)
}

/// Autorepeat delay/period for every keyboard node we own, in ms. The kernel's 250/33 default is
/// console timing; a desktop OS would re-tune it, and here nothing else will.
const REPEAT_DELAY_MS: u32 = 500;
const REPEAT_PERIOD_MS: u32 = 33;

/// How long after a keypress a HID keyboard still owns SDL's key events — bridges the gaps
/// within a burst of typing, short enough that reaching for the remote still feels immediate.
const IN_USE_WINDOW: Duration = Duration::from_millis(250);

/// One report off a claimed node. Two variants because the two go to different wire planes: a
/// mouse/keyboard event is an `InputEvent` datagram, a pad's touch contacts and motion samples
/// are rich-input ones applied to the host's virtual `DualSense`.
pub enum HidReport<'a> {
    Input(u32, &'a InputEvent),
    Release(u32),
    /// A pad node's contact or sample, with that controller's `Uniq` (its MAC) so the caller can
    /// route it to the right slot. The input's own `pad` is 0 until then.
    Rich(RichInput, Option<&'a str>),
}

/// A HID reader: one thread polling every mouse- or keyboard-shaped evdev node, handing each
/// wire event straight to `sink`. Dropping it stops and joins the thread.
pub struct HidInput {
    shared: Arc<Shared>,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// Everything the reader thread and its caller touch across the thread boundary, one `Arc` for
/// the lot instead of a clone-and-thread-per-field.
struct Shared {
    stop: AtomicBool,
    has_mouse: AtomicBool,
    /// Desired grab/forward state — see [`HidInput::set_active`]. Read by [`reader_loop`] (to
    /// drive `EVIOCGRAB`) and by the reader thread's gated `sink` wrapper; the per-device
    /// *applied* grab state lives on [`Device`], not here.
    grab: AtomicBool,
    gate_epoch: AtomicU32,
    /// Cursor capture, fixed for this reader's life (the setting only takes effect next stream):
    /// off leaves a pointer-only node with the compositor, so the TV cursor still aims.
    grab_mouse: bool,
    keys: KeyActivity,
    /// Remote nodes a scan opened, until the caller takes them ([`HidInput::take_remote_nodes`]).
    remotes: std::sync::Mutex<Vec<RemoteNode>>,
}

/// Last keyboard report, shared with the main thread to tell a HID keyboard from the remote —
/// SDL gives no device identity, so recency is the only discriminator. The pointer needs no
/// equivalent: whether this reader owns the mouse is a fixed fact for a stream, not a recency
/// question ([`HidInput::has_mouse`]). Millis since `base`, since `Instant` isn't atomic.
struct KeyActivity {
    base: Instant,
    last_ms: std::sync::atomic::AtomicU64,
}

impl KeyActivity {
    fn new() -> Self {
        Self {
            base: Instant::now(),
            last_ms: std::sync::atomic::AtomicU64::new(0),
        }
    }

    fn touch(&self) {
        self.last_ms
            .store(self.base.elapsed().as_millis() as u64, Ordering::Relaxed);
    }

    fn recent(&self) -> bool {
        let last = self.last_ms.load(Ordering::Relaxed);
        // 0 = nothing seen yet.
        last != 0 && self.base.elapsed().as_millis() as u64 - last < IN_USE_WINDOW.as_millis() as u64
    }
}

impl HidInput {
    /// `None` only if the reader thread itself fails to spawn — a Magic-Remote-only TV (or
    /// jail group mismatch) still gets a thread, so a mouse plugged in mid-session is picked up
    /// by [`reader_loop`]'s own rescan; scanning here on the caller's thread would instead block
    /// every stream (re)connect for the ~40ms/node cost the module's docs describe.
    ///
    /// `sink` runs **on the reader thread**, once per input frame, only while active (see the
    /// module docs), and must not block: queueing for the main loop would re-quantize motion to
    /// tick rate, the resampling this escapes. It takes a [`HidReport`] because a claimed pad
    /// touchpad reports contacts, not `InputEvent`s.
    ///
    /// `active` is the initial [`set_active`](Self::set_active) state — passed here instead of
    /// left to a follow-up call so a caller that always wants "started active" can't forget it.
    /// `grab_mouse` is cursor capture: false leaves pointer-only nodes with the compositor
    /// (desktop/absolute), keyboards are taken either way.
    pub fn start(active: bool, grab_mouse: bool, sink: impl Fn(HidReport) + Send + 'static) -> Option<Self> {
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            has_mouse: AtomicBool::new(false),
            grab: AtomicBool::new(active),
            gate_epoch: AtomicU32::new(0),
            grab_mouse,
            keys: KeyActivity::new(),
            remotes: std::sync::Mutex::new(Vec::new()),
        });
        let thread_shared = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("pf-evdev".into())
            .spawn(move || reader_loop(&sink, &thread_shared))
            .ok()?;
        Some(Self {
            shared,
            thread: Some(thread),
        })
    }

    /// Grab (or release) every open node exclusively, and — same flag — start or stop
    /// calling `sink` with what they report (see the module docs). Applied on the reader thread's
    /// own cadence (bounded by [`POLL_TIMEOUT_MS`]). Forwarding reads the flag per report;
    /// newly adopted nodes inherit it.
    pub fn set_active(&self, active: bool) {
        if self.shared.grab.swap(active, Ordering::Relaxed) && !active {
            // Release edge survives dialog close.
            self.shared.gate_epoch.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Whether the reader currently owns at least one pointing node — `false` right after
    /// [`start`] until its background scan completes, or permanently on a Magic-Remote-only TV.
    /// Callers use this instead of `is_some()`/`is_none()` to tell "no HID mouse yet" apart from
    /// "not asked for one", since the reader thread always exists once `start` returns `Some`.
    pub fn has_mouse(&self) -> bool {
        self.shared.has_mouse.load(Ordering::Relaxed)
    }

    /// True while a HID keyboard key was seen within [`IN_USE_WINDOW`] — caller should drop
    /// SDL's echo of that keyboard without dropping the Magic Remote.
    pub fn keyboard_busy(&self) -> bool {
        self.shared.keys.recent()
    }

    /// Remote nodes opened since the last call. The caller reads them itself, on the thread that
    /// takes SDL's events — see [`RemoteNode`].
    pub fn take_remote_nodes(&self) -> Vec<RemoteNode> {
        self.shared
            .remotes
            .lock()
            .map(|mut remotes| std::mem::take(&mut *remotes))
            .unwrap_or_default()
    }
}

impl Drop for HidInput {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            // Bounded by `POLL_TIMEOUT_MS` — unlike luna-backed workers, this join can't wedge.
            // Each open `Device` closes on this same join, which is also what releases any
            // `EVIOCGRAB` still held — the kernel drops it on `close()`, no explicit ungrab needed.
            let _ = thread.join();
        }
    }
}

/// An open evdev node, plus motion accumulated from it (`REL_X`/`REL_Y` only mean anything
/// together, at the next `SYN_REPORT`).
struct Device {
    fd: RawFd,
    // Never reused within a reader; source 0 belongs to SDL.
    source: u32,
    path: PathBuf,
    /// Summed across this read burst — see `flush_motion`.
    dx: i32,
    dy: i32,
    /// Mirrors `commons-evmouse`'s `dev_fd_t.grab`: tracks what's actually applied to `fd`, not
    /// just requested, so a failed `EVIOCGRAB` (device gone, already grabbed elsewhere) is
    /// retried on the next call instead of silently believed.
    grabbed: bool,
    /// Which `want` value the last failed ioctl was for, so a device stuck failing every retry
    /// (device gone, held elsewhere) warns once per state change instead of once per poll cycle.
    grab_warned_for: Option<bool>,
    /// Relative pointer (`REL_X`/`REL_Y`) whose motion this reader owns. Independent of
    /// [`Self::keyboard`]: combo receivers usually expose the two on separate nodes.
    mouse: bool,
    /// Alphanumeric/modifier keys. Magic Remote nodes are excluded by [`open_hid`].
    keyboard: bool,
    /// Set only on a `PlayStation` pad's touchpad or motion node, which this reader claims and
    /// decodes into rich input rather than pointer events — see [`pad`]. `None` on every other
    /// node.
    pad: Option<Pad>,
    /// The pad's `Uniq` (its MAC), read once when [`Self::pad`] is claimed.
    uniq: Option<String>,
    /// After a [`SYN_DROPPED`], until the next [`SYN_REPORT`] ends the broken report.
    resyncing: bool,
}

impl Drop for Device {
    fn drop(&mut self) {
        // SAFETY: `fd` came from `open` in `open_hid` and is owned solely by this struct.
        unsafe { libc::close(self.fd) };
    }
}

/// What probing a node found — matters for whether a later rescan retries it, see [`scan`].
enum Probe {
    Hid(Device),
    /// A TV remote's own node, for the caller rather than this thread's poll.
    Remote(RawFd),
    Skip,
    Unopenable,
}

/// A node this reader has settled, by path AND inode. The kernel hands out the lowest free
/// `eventN` again, so a path alone would leave a keyboard plugged in where a skipped pad used to
/// be unprobed for the rest of the stream; devtmpfs gives every new node a fresh inode.
type Settled = (PathBuf, u64);

/// Opens every node this reader wants that isn't already in `seen`, appending the nodes it takes.
fn scan(
    seen: &mut Vec<Settled>,
    shared: &Shared,
    remote_gone: &std::sync::mpsc::Sender<PathBuf>,
    next_source: &mut u32,
) -> Vec<Device> {
    use std::os::unix::fs::DirEntryExt;
    let Ok(entries) = std::fs::read_dir("/dev/input") else {
        tracing::warn!("/dev/input unreadable — no HID input support");
        return Vec::new();
    };
    let listed: Vec<Settled> = entries
        .flatten()
        .filter(|e| e.file_name().to_str().is_some_and(|n| n.starts_with("event")))
        .map(|e| (e.path(), e.ino()))
        .collect();
    // A settled node that is gone, or was recreated for another device, settles nothing now.
    seen.retain(|node| listed.contains(node));
    let mut nodes: Vec<Settled> = listed.into_iter().filter(|node| !seen.contains(node)).collect();
    // Stable order so log lines and device indices don't shuffle between scans.
    nodes.sort();
    let mut devices = Vec::new();
    for (path, ino) in nodes {
        if shared.stop.load(Ordering::Relaxed) {
            break;
        }
        match open_hid(&path, shared.grab_mouse) {
            Probe::Hid(mut dev) => {
                let Some(next) = next_source.checked_add(1) else {
                    tracing::warn!("HID source identifiers exhausted");
                    break;
                };
                dev.source = *next_source;
                *next_source = next;
                seen.push((path, ino));
                devices.push(dev);
            }
            Probe::Remote(fd) => {
                seen.push((path.clone(), ino));
                let node = RemoteNode {
                    fd,
                    path,
                    gone: remote_gone.clone(),
                };
                if let Ok(mut remotes) = shared.remotes.lock() {
                    remotes.push(node);
                }
            }
            // Opened and isn't ours — settled until the node goes away.
            Probe::Skip => seen.push((path, ino)),
            // Not marked seen: an unopenable node (`ENXIO`) looks like a not-yet-plugged
            // dongle, so the rescan a device arriving triggers retries it.
            Probe::Unopenable => {}
        }
    }
    devices
}

/// A mouse is a relative-pointing device (`EV_REL` on both axes) that isn't also an absolute
/// pointer, which is what separates a desk mouse from the Magic Remote. A keyboard is a node
/// carrying `KEY_A`/`KEY_LEFTCTRL` that isn't a TV builtin — those advertise a full QWERTY
/// keymap, so [`is_tv_builtin`]'s name denylist is load-bearing. A remote's own node
/// ([`is_tv_remote_node`]) is opened for the caller instead.
fn open_hid(path: &Path, grab_mouse: bool) -> Probe {
    let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()) else {
        return Probe::Skip;
    };
    // SAFETY: NUL-terminated path, standard flags; failure is reported as -1, not UB.
    let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC) };
    // Normal case, not a diagnostic: ~30 event nodes on this TV have no device (`ENXIO`) or
    // belong to groups we're not in.
    if fd < 0 {
        return Probe::Unopenable;
    }
    let name = device_name(fd).unwrap_or_default();
    if is_tv_remote_node(&name) {
        tracing::info!("HID remote: {} ({})", name, path.display());
        return Probe::Remote(fd);
    }
    if is_tv_builtin(&name) {
        // SAFETY: `fd` came from `open` above; closing before the Device wrapper exists.
        unsafe { libc::close(fd) };
        return Probe::Skip;
    }
    // Built before the checks below so `Drop` closes `fd` on every reject path.
    let mut dev = Device {
        fd,
        source: 0,
        path: path.to_path_buf(),
        dx: 0,
        dy: 0,
        grabbed: false,
        grab_warned_for: None,
        mouse: false,
        keyboard: false,
        pad: None,
        uniq: None,
        resyncing: false,
    };
    let rel = event_bits(fd, EV_REL);
    let abs = event_bits(fd, EV_ABS);
    let key = event_bits(fd, EV_KEY);
    let has_axes = bit(&rel, REL_X) && bit(&rel, REL_Y);
    // Only absolute *pointer* axes disqualify — "any EV_ABS bit" would reject the Logitech
    // receiver here, which advertises `ABS_VOLUME` for media keys while pointing relatively.
    let absolute_pointer = bit(&abs, ABS_X) && bit(&abs, ABS_Y);
    let pointer = has_axes && !absolute_pointer;
    // KEY_A / KEY_LEFTCTRL rather than "any EV_KEY": mouse nodes advertise BTN_LEFT in EV_KEY
    // without being a keyboard. Absolute-pointer remotes are already excluded above.
    dev.keyboard = !absolute_pointer && (bit(&key, KEY_A) || bit(&key, KEY_LEFTCTRL));
    // A grab is per node, never per event type: taking a combo node's keys takes its pointer
    // too, so forward that pointer as well or the mouse would go dead. Desktop mode pays for
    // that — a combo receiver loses the TV cursor and aims relatively like a captured mouse,
    // where a separate mouse node keeps aiming absolutely. Better than the alternatives: not
    // grabbing means the modifier bug this exists to fix comes back on exactly that hardware.
    dev.mouse = pointer && (grab_mouse || dev.keyboard);
    // Claimed in both cursor modes, unlike a mouse node: leaving it to the compositor is what
    // produces the stuck left button, which desktop mode wants gone just as much.
    dev.pad = Pad::probe(fd, &abs, &key, absolute_pointer);
    if dev.pad.is_some() {
        dev.uniq = fd_uniq(fd);
    }
    if !dev.mouse && !dev.keyboard && dev.pad.is_none() {
        // Not ours, or a pointer-only node in desktop mode — left with the compositor so the
        // TV cursor is still the one you aim.
        return Probe::Skip;
    }
    if dev.keyboard {
        set_repeat(fd);
    }
    let kind = if let Some(pad) = &dev.pad {
        pad.kind()
    } else if dev.mouse && dev.keyboard {
        "mouse+keyboard"
    } else if dev.mouse {
        "mouse"
    } else {
        "keyboard"
    };
    tracing::info!("HID {kind}: {} ({})", name, path.display());
    Probe::Hid(dev)
}

/// Best-effort: a node that refuses keeps the kernel's timing, which costs repeat feel, not input.
fn set_repeat(fd: RawFd) {
    let rep: [u32; 2] = [REPEAT_DELAY_MS, REPEAT_PERIOD_MS];
    // SAFETY: `fd` is an open evdev node and the ioctl reads exactly the two u32s `rep` holds.
    if unsafe { libc::ioctl(fd, eviocsrep(), rep.as_ptr()) } < 0 {
        tracing::debug!("EVIOCSREP: {}", std::io::Error::last_os_error());
    }
}

/// `EVIOCGABS(code)` — `struct input_absinfo` as `value, minimum, maximum, fuzz, flat,
/// resolution`. All zeroes when the ioctl fails, which every caller reads as "no usable value".
fn abs_info(fd: RawFd, code: u16) -> [i32; 6] {
    let mut info = [0i32; 6];
    // SAFETY: as `event_bits` — length-encoding request, buffer of exactly that length.
    let rc = unsafe {
        libc::ioctl(
            fd,
            eviocg(0x40 + u32::from(code), std::mem::size_of_val(&info) as u32),
            info.as_mut_ptr(),
        )
    };
    if rc < 0 {
        return [0; 6];
    }
    info
}

/// The axis's `(minimum, maximum)`; `(0, 0)` when unknown, which [`normalize`] reads as "no
/// usable range".
fn abs_range(fd: RawFd, code: u16) -> (i32, i32) {
    let info = abs_info(fd, code);
    (info[1], info[2])
}

/// The axis's `resolution` — units per deg/s on a gyro axis, per g on an accelerometer one.
/// `0` when the driver publishes none.
fn abs_resolution(fd: RawFd, code: u16) -> i32 {
    abs_info(fd, code)[5]
}

/// The vendor id out of `EVIOCGID`'s `struct input_id` (`bustype, vendor, product, version`) —
/// the only field anything here needs. `0` when the ioctl fails, which matches no vendor.
fn device_vendor(fd: RawFd) -> u16 {
    let mut id = [0u16; 4];
    // SAFETY: as `event_bits` — length-encoding request, buffer of exactly that length.
    let rc = unsafe { libc::ioctl(fd, eviocg(0x02, std::mem::size_of_val(&id) as u32), id.as_mut_ptr()) };
    if rc < 0 {
        return 0;
    }
    id[1]
}

/// LG's virtual remotes advertise a full QWERTY keymap, so a "has `KEY_A`" filter would steal
/// the Magic Remote / RCU from the compositor and leave the TV unnavigable. Names as they read
/// in `/proc/bus/input/devices` on-device.
fn is_tv_builtin(name: &str) -> bool {
    name.starts_with("LGE") || name.starts_with("Bluetooth-audio") || matches!(name, "CHECK INPUT" | "IoT keypad")
}

/// The TV's Bluetooth remotes, by the names their nodes carry on-device (`LGE M-RCU - Builtin
/// [0]`, `LGE TONE+ - Builtin [3]`, `LGE Simple Premium`). Such a node is the only place a remote
/// key is known to be the remote's: the compositor also types a pad's presses as the same keys.
/// Never a virtual node (`LGE RCU`, `LGE Network Input`, `Smart Remote RCU Input`): firmware
/// could inject exactly that echo there.
fn is_tv_remote_node(name: &str) -> bool {
    name.starts_with("LGE ") && (name.contains(" - Builtin [") || name == "LGE Simple Premium")
}

/// A TV remote's own node, opened by a scan and never grabbed, so the TV keeps its remote.
///
/// Not polled on the reader thread: the caller reads it right before it takes SDL's events. The
/// kernel queues an event on every open node at once, and the compositor builds its key from the
/// same event, so any press behind a key SDL delivers is already readable here.
///
/// Dropping it hands its path back to the scanner, so a remote that reconnects on the same node
/// is opened again.
pub struct RemoteNode {
    fd: RawFd,
    path: PathBuf,
    gone: std::sync::mpsc::Sender<PathBuf>,
}

impl RemoteNode {
    /// Reads every pending event, handing each key press to `pressed`. `false` once the node is
    /// gone.
    pub fn drain(&mut self, mut pressed: impl FnMut(u16)) -> bool {
        let mut buf = [0u8; READ_BYTES];
        loop {
            // SAFETY: reading into a local byte buffer of exactly `buf.len()`.
            let n = unsafe { libc::read(self.fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n < 0 {
                let kind = std::io::Error::last_os_error().kind();
                return matches!(kind, std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted);
            }
            if n == 0 {
                return false;
            }
            let n = n as usize;
            for ev in events(&buf[..n]) {
                if ev.kind == EV_KEY && ev.value == 1 {
                    pressed(ev.code);
                }
            }
            if n < buf.len() {
                return true;
            }
        }
    }
}

impl Drop for RemoteNode {
    fn drop(&mut self) {
        // SAFETY: `fd` came from `open` in `open_hid` and is owned solely by this struct.
        unsafe { libc::close(self.fd) };
        let _ = self.gone.send(std::mem::take(&mut self.path));
    }
}

/// The `EVIOCGBIT` bitmap of supported codes for event type `kind`, or all-zero when the
/// ioctl fails. 128 bytes covers every `REL`/`ABS` code (and `KEY` up to 0x3ff, unused here).
fn event_bits(fd: RawFd, kind: u16) -> [u8; 128] {
    let mut bits = [0u8; 128];
    // SAFETY: the request encodes the buffer length, and the buffer is exactly that long.
    let rc = unsafe { libc::ioctl(fd, eviocg(0x20 + u32::from(kind), bits.len() as u32), bits.as_mut_ptr()) };
    if rc < 0 {
        return [0u8; 128];
    }
    bits
}

fn bit(bits: &[u8; 128], code: u16) -> bool {
    let idx = code as usize / 8;
    idx < bits.len() && bits[idx] & (1 << (code % 8)) != 0
}

/// Applies `want` to every device whose `grabbed` disagrees — same idempotent check as
/// `commons-evmouse`'s `evmouse_set_grab`, so a steady state costs no ioctls at all.
fn apply_grab(devices: &mut [Device], want: bool) {
    for dev in devices {
        // A pad touchpad is claimed whether the reader is active or not: ungrabbing it hands the
        // compositor back a node it turns into a cursor with a stuck left button, which is the
        // whole reason it's claimed (see `pad::is_pad_touchpad`).
        // Same for the motion node: it too advertises absolute axes the compositor would
        // otherwise turn into a cursor, and its samples are only useful forwarded.
        let want = want || dev.pad.is_some();
        if dev.grabbed == want {
            continue;
        }
        // SAFETY: plain integer ioctl (see `eviocgrab`'s doc); the kernel reads the argument by
        // value. Failure just means the double cursor persists, not a wedged device.
        let rc = unsafe { libc::ioctl(dev.fd, eviocgrab(), libc::c_int::from(want)) };
        if rc < 0 {
            if dev.grab_warned_for != Some(want) {
                tracing::warn!(
                    "EVIOCGRAB({want}) failed on {}: {}",
                    dev.path.display(),
                    std::io::Error::last_os_error()
                );
                dev.grab_warned_for = Some(want);
            }
            continue;
        }
        dev.grabbed = want;
    }
}

/// Takes the node exclusively for `fd`'s open file, or hands it back, for [`super::pad_grab`].
pub(super) fn grab(fd: RawFd, want: bool) -> std::io::Result<()> {
    // SAFETY: plain integer ioctl (see `eviocgrab`'s doc); the kernel reads the argument by value.
    if unsafe { libc::ioctl(fd, eviocgrab(), libc::c_int::from(want)) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Whether a key or button on the node is down (`EVIOCGKEY`). `false` when the ioctl fails.
pub(super) fn any_key_down(fd: RawFd) -> bool {
    let mut keys = [0u8; 128];
    // SAFETY: as `event_bits` — length-encoding request, buffer of that length.
    let rc = unsafe { libc::ioctl(fd, eviocg(0x18, keys.len() as u32), keys.as_mut_ptr()) };
    rc >= 0 && any_real_key(keys)
}

/// Whether `keys`, a bitmap by key code, has one down other than `KEY_UNKNOWN`: the kernel's code
/// for usages it cannot name. An Xbox Elite 2 over Bluetooth holds that one from connect on.
fn any_real_key(mut keys: [u8; 128]) -> bool {
    const KEY_UNKNOWN: usize = 240;
    keys[KEY_UNKNOWN / 8] &= !(1 << (KEY_UNKNOWN % 8));
    keys.iter().any(|&b| b != 0)
}

/// `EVIOCGUNIQ` — `hid-playstation` sets it to the pad's MAC on every node it publishes, which is
/// what ties a touchpad or motion node to the controller SDL opened.
fn fd_uniq(fd: RawFd) -> Option<String> {
    let mut buf = [0u8; 64];
    // SAFETY: as `event_bits` — length-encoding request, buffer of that length.
    let rc = unsafe { libc::ioctl(fd, eviocg(0x08, buf.len() as u32), buf.as_mut_ptr()) };
    if rc <= 0 {
        return None;
    }
    let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let uniq = String::from_utf8_lossy(&buf[..len]).trim().to_ascii_lowercase();
    (!uniq.is_empty()).then_some(uniq)
}

/// The `Uniq` of the evdev node at `path`, lowercased.
pub fn node_uniq(path: &str) -> Option<String> {
    let c_path = std::ffi::CString::new(path).ok()?;
    // SAFETY: `c_path` is NUL-terminated and outlives the call.
    let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC) };
    if fd < 0 {
        return None;
    }
    let uniq = fd_uniq(fd);
    // SAFETY: `fd` came from `open` above and is closed exactly once.
    unsafe { libc::close(fd) };
    uniq
}

/// `EVIOCGNAME` — for the log line, so a bug report from an unknown dongle names it.
fn device_name(fd: RawFd) -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: as `event_bits` — length-encoding request, buffer of that length.
    let rc = unsafe { libc::ioctl(fd, eviocg(0x06, buf.len() as u32), buf.as_mut_ptr()) };
    if rc <= 0 {
        return None;
    }
    let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    Some(String::from_utf8_lossy(&buf[..len]).into_owned())
}

fn reader_loop(sink: &impl Fn(HidReport), shared: &Arc<Shared>) {
    let (added_tx, added_rx) = std::sync::mpsc::sync_channel(1);
    let (removed_tx, removed_rx) = std::sync::mpsc::channel();
    // Detached scanning never grabs nodes. Unadopted descriptors close on drop.
    let scan_shared = shared.clone();
    let remote_gone = removed_tx.clone();
    if let Err(e) = std::thread::Builder::new().name("pf-hid-scan".into()).spawn(move || {
        scan_loop(&scan_shared, &added_tx, &removed_rx, &remote_gone);
    }) {
        tracing::warn!("HID scanner unavailable: {e}");
        return;
    }
    let mut devices = Vec::new();
    store_presence(&devices, shared);
    let mut fds = Vec::<libc::pollfd>::new();
    let mut gate_epoch = shared.gate_epoch.load(Ordering::Relaxed);
    while !shared.stop.load(Ordering::Relaxed) {
        if let Ok(found) = added_rx.try_recv() {
            devices.extend(found);
            fds = pollfds(&devices);
            store_presence(&devices, shared);
        }
        let active = shared.grab.load(Ordering::Relaxed);
        let epoch = shared.gate_epoch.load(Ordering::Relaxed);
        if epoch != gate_epoch {
            for dev in &devices {
                sink(HidReport::Release(dev.source));
            }
        }
        gate_epoch = epoch;
        apply_grab(&mut devices, active);
        // Gate reports; poll outlives dialog open.
        let gated_sink = |report: HidReport<'_>| {
            if shared.grab.load(Ordering::Relaxed) || matches!(report, HidReport::Rich(..) | HidReport::Release(_)) {
                sink(report);
            }
        };
        let iter_start = Instant::now();
        // SAFETY: `fds` is a valid slice of `nfds` pollfds for the duration of the call.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, POLL_TIMEOUT_MS) };
        if rc > 0 {
            for (i, pfd) in fds.iter().enumerate() {
                if pfd.revents & libc::POLLIN != 0 {
                    read_device(&mut devices[i], &gated_sink, &shared.keys);
                }
            }
            // An unplugged node polls ready forever with POLLERR/HUP; checked cheaply since
            // unplugs are rare but this runs every ready pass.
            if fds.iter().any(|p| p.revents & DEAD != 0) {
                for i in (0..fds.len()).rev() {
                    if fds[i].revents & DEAD == 0 {
                        continue;
                    }
                    release_pad(&mut devices[i], sink);
                    let gone = devices.remove(i);
                    tracing::info!("HID device gone: {}", gone.path.display());
                    sink(HidReport::Release(gone.source));
                    let _ = removed_tx.send(gone.path.clone());
                }
                fds = pollfds(&devices);
                store_presence(&devices, shared);
            }
            // Each pass above already drained and flushed everything pending, so a mouse
            // reporting faster than `MOTION_INTERVAL` just means going straight back into
            // `poll` ready again — pace that instead of re-draining/re-sending at its rate.
            if let Some(remaining) = MOTION_INTERVAL.checked_sub(iter_start.elapsed()) {
                std::thread::sleep(remaining);
            }
        }
    }
    // Stopping with a finger on the pad must not leave the host holding it.
    for dev in &mut devices {
        release_pad(dev, sink);
        sink(HidReport::Release(dev.source));
    }
}

/// `/proc/bus/input/devices`, hashed: it changes on every add and removal, including a device
/// that binds a node `/dev/input` already listed, which leaves the directory's mtime alone.
fn devices_digest() -> Option<u64> {
    use std::hash::{Hash, Hasher};
    let devices = std::fs::read_to_string("/proc/bus/input/devices").ok()?;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    devices.hash(&mut hasher);
    Some(hasher.finish())
}

// Probing empty webOS nodes can take tens of milliseconds each. Keep it off the input reader.
fn scan_loop(
    shared: &Shared,
    added: &std::sync::mpsc::SyncSender<Vec<Device>>,
    removed: &std::sync::mpsc::Receiver<PathBuf>,
    remote_gone: &std::sync::mpsc::Sender<PathBuf>,
) {
    let mut seen = Vec::new();
    // Instant underflows shortly after boot; use is_none_or.
    let mut last_scan: Option<Instant> = None;
    let mut dir_marks = (None, None);
    let mut next_source = 1;
    let mut pending = None;
    while !shared.stop.load(Ordering::Relaxed) {
        let due = last_scan.is_none_or(|at| at.elapsed() >= RESCAN_INTERVAL);
        if pending.is_none() && due {
            let first = last_scan.is_none();
            last_scan = Some(Instant::now());
            // 20 empty nodes × 40ms each, so gated: on a new node, or on a device binding a node
            // the directory already listed, which only the kernel's device list shows.
            let marks = (
                std::fs::metadata("/dev/input").and_then(|m| m.modified()).ok(),
                devices_digest(),
            );
            if first || marks != dir_marks {
                dir_marks = marks;
                let found = scan(&mut seen, shared, remote_gone, &mut next_source);
                if first && found.is_empty() {
                    tracing::info!("no HID mouse/keyboard on /dev/input yet — using SDL input until one appears");
                }
                if !found.is_empty() {
                    pending = Some(found);
                }
            }
        }
        // Handed over in the same pass as the scan that found them: before, they waited out the
        // rest of the interval below first, so every stream start adopted its keyboard and mouse
        // ~2 s late — ungrabbed, with SDL's pointer, meanwhile.
        if let Some(found) = pending.take() {
            match added.try_send(found) {
                Ok(()) => {}
                Err(std::sync::mpsc::TrySendError::Full(found)) => pending = Some(found),
                Err(std::sync::mpsc::TrySendError::Disconnected(_)) => break,
            }
        }
        // Removals interrupt the scan interval. A hand-over the reader has no room for yet is
        // retried at the reader's own cadence rather than after the whole interval.
        let idle = if pending.is_some() {
            Duration::from_millis(POLL_TIMEOUT_MS as u64)
        } else {
            last_scan.map_or(RESCAN_INTERVAL, |at| RESCAN_INTERVAL.saturating_sub(at.elapsed()))
        };
        match removed.recv_timeout(idle) {
            Ok(path) => {
                seen.retain(|(p, _)| *p != path);
                // Freed node worth re-probing; forget the marks so the next pass scans.
                dir_marks = (None, None);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
}

/// [`Pad::release`] on a node that has one.
fn release_pad(dev: &mut Device, sink: &impl Fn(HidReport)) {
    let uniq = dev.uniq.as_deref();
    if let Some(pad) = dev.pad.as_mut() {
        pad.release(&|rich| sink(HidReport::Rich(rich, uniq)));
    }
}

/// Only pointing nodes count: the caller uses this to decide whether SDL's pointer is ours,
/// which a keyboard-only reader says nothing about.
fn store_presence(devices: &[Device], shared: &Shared) {
    shared
        .has_mouse
        .store(devices.iter().any(|d| d.mouse), Ordering::Relaxed);
}

fn pollfds(devices: &[Device]) -> Vec<libc::pollfd> {
    devices
        .iter()
        .map(|d| libc::pollfd {
            fd: d.fd,
            events: libc::POLLIN,
            revents: 0,
        })
        .collect()
}

/// Drains one device's pending events, emitting the summed motion once at the end — a burst is
/// reports the kernel already queued, so summing costs no latency and beats a datagram per event
/// at 1kHz (the host's own injector coalesces the same way).
fn read_device(dev: &mut Device, sink: &impl Fn(HidReport), keys: &KeyActivity) {
    let mut buf = [0u8; READ_BYTES];
    loop {
        // SAFETY: reading into a local byte buffer of exactly `buf.len()`.
        let n = unsafe { libc::read(dev.fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n <= 0 {
            break; // EAGAIN on an empty non-blocking node, or the node went away
        }
        let n = n as usize;
        if let Some(pad) = dev.pad.as_mut() {
            let uniq = dev.uniq.as_deref();
            pad.read(&buf[..n], &|rich| sink(HidReport::Rich(rich, uniq)));
        } else {
            decode_hid(dev, &buf[..n], sink, keys);
        }
        if n < buf.len() {
            break;
        }
    }
    flush_motion(dev, sink);
    let uniq = dev.uniq.as_deref();
    if let Some(pad) = dev.pad.as_mut() {
        pad.flush(&|rich| sink(HidReport::Rich(rich, uniq)));
    }
}

/// Decodes one read burst off a mouse/keyboard node — see [`read_device`] for the drain.
fn decode_hid(dev: &mut Device, buf: &[u8], sink: &impl Fn(HidReport), keys: &KeyActivity) {
    for ev in events(buf) {
        if dev.resyncing {
            dev.resyncing = !(ev.kind == EV_SYN && ev.code == SYN_REPORT);
            continue;
        }
        match ev.kind {
            // A reader that fell behind lost events, and a lost release would leave the host
            // holding it: let go of all this node holds. A key still down returns on its repeat.
            EV_SYN if ev.code == SYN_DROPPED => {
                dev.dx = 0;
                dev.dy = 0;
                sink(HidReport::Release(dev.source));
                dev.resyncing = true;
            }
            EV_REL if dev.mouse => match ev.code {
                REL_X | REL_Y => {
                    if ev.code == REL_X {
                        dev.dx += ev.value;
                    } else {
                        dev.dy += ev.value;
                    }
                }
                // evdev wheel is one unit per notch, like SDL's, so the wire scaling holds.
                REL_WHEEL | REL_HWHEEL => {
                    flush_motion(dev, sink);
                    let e = mouse::scroll_event(ev.value, ev.code == REL_HWHEEL);
                    sink(HidReport::Input(dev.source, &e));
                }
                _ => {}
            },
            // 0 = release, 1 = press, 2 = autorepeat (keyboard-only).
            EV_KEY if matches!(ev.value, 0..=2) => {
                // Buttons and keys share `EV_KEY`, and a combo node reports both — the code
                // ranges are what tells them apart, not the device.
                // Buttons skip repeats: one would double-fire the click.
                if let Some(button) = (dev.mouse && ev.value != 2).then(|| button_code(ev.code)).flatten() {
                    // Motion first: the click must land where the pointer already is.
                    flush_motion(dev, sink);
                    sink(HidReport::Input(
                        dev.source,
                        &mouse::raw_button_event(button, ev.value == 1),
                    ));
                } else if let Some(vk) = dev.keyboard.then(|| keyboard::vk_from_evdev(ev.code)).flatten() {
                    keys.touch();
                    // Autorepeat rides as a repeated KeyDown — the host has no repeat timer of
                    // its own, so dropping these kills held-key repeat.
                    sink(HidReport::Input(
                        dev.source,
                        &keyboard::raw_key_event(vk, ev.value != 0),
                    ));
                }
            }
            _ => {}
        }
    }
}

/// Sends the accumulated deltas as one `MouseMove`, undamped — damping is for the remote's
/// coarse deltas and would make a real mouse sluggish.
fn flush_motion(dev: &mut Device, sink: &impl Fn(HidReport)) {
    if dev.dx == 0 && dev.dy == 0 {
        return;
    }
    sink(HidReport::Input(
        dev.source,
        &mouse::move_relative_event(dev.dx, dev.dy),
    ));
    dev.dx = 0;
    dev.dy = 0;
}

/// evdev button → wire numbering (orderings differ: evdev has RIGHT before MIDDLE, wire has
/// middle as 2).
fn button_code(code: u16) -> Option<u32> {
    match code {
        BTN_LEFT => Some(1),
        BTN_MIDDLE => Some(2),
        BTN_RIGHT => Some(3),
        BTN_SIDE => Some(4),
        BTN_EXTRA => Some(5),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stuck_unknown_key_is_not_a_press() {
        let mut keys = [0u8; 128];
        keys[240 / 8] = 1;
        assert!(!any_real_key(keys));
        keys[0x130 / 8] = 1; // `BTN_SOUTH`
        assert!(any_real_key(keys));
    }

    fn raw(kind: u16, code: u16, value: i32) -> Vec<u8> {
        let ev = InputEventRaw {
            time: libc::timeval { tv_sec: 0, tv_usec: 0 },
            kind,
            code,
            value,
        };
        // SAFETY: plain `repr(C)` integers, read back as the bytes `events` parses.
        unsafe { std::slice::from_raw_parts((&raw const ev).cast::<u8>(), std::mem::size_of::<InputEventRaw>()) }
            .to_vec()
    }

    /// A dropped report lets go of everything the node held and skips the rest of that report.
    #[test]
    fn a_dropped_report_releases_the_node() {
        // SAFETY: a plain open of a path with no interior NUL; `Device` closes it.
        let fd = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY) };
        assert!(fd >= 0);
        let mut dev = Device {
            fd,
            source: 7,
            path: PathBuf::from("/dev/input/event9"),
            dx: 0,
            dy: 0,
            grabbed: false,
            grab_warned_for: None,
            mouse: true,
            keyboard: false,
            pad: None,
            uniq: None,
            resyncing: false,
        };
        let seen = std::cell::RefCell::new(Vec::new());
        let sink = |report: HidReport| {
            seen.borrow_mut().push(match report {
                HidReport::Input(_, ev) => format!(
                    "down={}",
                    matches!(ev.kind, punktfunk_core::input::InputKind::MouseButtonDown)
                ),
                HidReport::Release(source) => format!("release {source}"),
                HidReport::Rich(..) => "rich".into(),
            });
        };
        let buf = [
            raw(EV_KEY, BTN_LEFT, 1),
            raw(EV_SYN, SYN_REPORT, 0),
            raw(EV_SYN, SYN_DROPPED, 0),
            raw(EV_KEY, BTN_RIGHT, 1),
            raw(EV_SYN, SYN_REPORT, 0),
            raw(EV_KEY, BTN_RIGHT, 0),
        ]
        .concat();
        decode_hid(&mut dev, &buf, &sink, &KeyActivity::new());
        assert_eq!(*seen.borrow(), ["down=true", "release 7", "down=false"]);
    }

    #[test]
    fn a_dropped_remote_node_hands_its_path_back_to_the_scanner() {
        let (gone, scanner) = std::sync::mpsc::channel();
        // SAFETY: a plain open of a path with no interior NUL.
        let fd = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY | libc::O_NONBLOCK) };
        assert!(fd >= 0);
        let path = std::path::PathBuf::from("/dev/input/event3");
        drop(RemoteNode {
            fd,
            path: path.clone(),
            gone,
        });
        assert_eq!(scanner.try_recv().ok(), Some(path));
    }

    #[test]
    fn claims_the_bluetooth_remotes_and_no_virtual_node() {
        // Names as a G5 (webOS 10.3) lists them in /proc/bus/input/devices.
        for name in [
            "LGE M-RCU - Builtin [0]",
            "LGE TONE+ - Builtin [3]",
            "LGE W-RCU - Builtin [5]",
            "LGE Simple Premium",
        ] {
            assert!(is_tv_remote_node(name), "{name}");
        }
        for name in [
            "LGE RCU",
            "LGE Network Input",
            "Smart Remote RCU Input",
            "LGE Smart Remote - TouchPad",
            "CHECK INPUT",
            "DualSense Wireless Controller",
        ] {
            assert!(!is_tv_remote_node(name), "{name}");
        }
    }
}
