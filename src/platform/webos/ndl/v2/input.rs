//! The queue LG's player keeps ahead of the decoder, and the wait that keeps it short.
//!
//! The player copies every picture NDL takes into a `GStreamer` `appsrc` on this process's heap.
//! That queue has no limit and no NDL call reports it, so a decoder slower than the stream hides
//! a growing delay there while every feed returns at once. A feed that waits for room instead
//! leaves the pictures in core's queue, which sheds a standing backlog and tells Automatic.
//!
//! The player's call to `gst_app_src_push_buffer` binds to the function below (`build.rs` exports
//! it), which hands over the `appsrc`. Where it does not bind, no feed waits.
use std::cell::Cell;
use std::ffi::{c_int, c_void};
use std::ptr;
use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

use crate::platform::webos::{dl, poll_until};

/// The longest one feed waits for room: a decoder that stopped taking pictures must not stop the
/// pump with it.
const ROOM_WAIT: Duration = Duration::from_millis(100);

type Push = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int;

/// `GStreamer` as the player loaded it.
struct Gst {
    push_buffer: Push,
    level_bytes: unsafe extern "C" fn(*mut c_void) -> u64,
    object_ref: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
    object_unref: unsafe extern "C" fn(*mut c_void),
}

/// Looked up in the library by name: `RTLD_DEFAULT` would find this binary's own
/// `gst_app_src_push_buffer`. Only called once the player pushed, so the library is loaded.
fn gst() -> Option<&'static Gst> {
    static CACHE: OnceLock<Result<Gst, String>> = OnceLock::new();
    dl::cached(&CACHE, c"libgstapp-1.0.so.0", |lib| {
        Ok(Gst {
            push_buffer: lib.sym(c"gst_app_src_push_buffer")?,
            level_bytes: lib.sym(c"gst_app_src_get_current_level_bytes")?,
            object_ref: lib.sym(c"gst_object_ref")?,
            object_unref: lib.sym(c"gst_object_unref")?,
        })
    })
    .ok()
}

/// The function the player meant to call. A library that does not open by name still stands
/// behind this binary in the search order: the push must pass on even where no feed can wait.
fn real_push() -> Option<Push> {
    static NEXT: OnceLock<usize> = OnceLock::new();
    if let Some(gst) = gst() {
        return Some(gst.push_buffer);
    }
    // SAFETY: a NUL-terminated name; the result is checked for null below.
    let next =
        *NEXT.get_or_init(|| unsafe { libc::dlsym(libc::RTLD_NEXT, c"gst_app_src_push_buffer".as_ptr()) } as usize);
    // SAFETY: a non-null address `dlsym` gave for the function of this prototype.
    (next != 0).then(|| unsafe { std::mem::transmute::<usize, Push>(next) })
}

thread_local! {
    /// The `appsrc` the player last pushed to on this thread.
    static PUSHED: Cell<*mut c_void> = const { Cell::new(ptr::null_mut()) };
}

/// `GStreamer`'s function of this name, in front of the player's every push: notes the `appsrc` and
/// passes the buffer on.
///
/// # Safety
/// `GStreamer`'s contract: a live `GstAppSrc` and a `GstBuffer` whose ownership passes to the callee.
#[no_mangle]
pub unsafe extern "C" fn gst_app_src_push_buffer(appsrc: *mut c_void, buffer: *mut c_void) -> c_int {
    const GST_FLOW_ERROR: c_int = -5;
    let Some(push) = real_push() else {
        return GST_FLOW_ERROR;
    };
    PUSHED.set(appsrc);
    // SAFETY: the caller's arguments, passed on unchanged to the function it meant to call.
    unsafe { push(appsrc, buffer) }
}

/// The player's video queue for one load.
pub(super) struct InputQueue {
    /// The video `appsrc`, holding a reference: the player drops its pipeline on its own thread.
    src: AtomicPtr<c_void>,
    /// Bytes of the picture last handed over, the newest one in the queue.
    newest: AtomicUsize,
}

impl InputQueue {
    pub(super) const fn new() -> Self {
        Self {
            src: AtomicPtr::new(ptr::null_mut()),
            newest: AtomicUsize::new(0),
        }
    }

    /// Runs one video feed of `len` bytes and keeps the `appsrc` the player pushed it to.
    pub(super) fn feed<T, E>(&self, len: usize, feed: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
        PUSHED.set(ptr::null_mut());
        let fed = feed()?;
        self.newest.store(len, Ordering::Relaxed);
        let pushed = PUSHED.replace(ptr::null_mut());
        if !pushed.is_null() && pushed != self.src.load(Ordering::Relaxed) {
            if let Some(gst) = gst() {
                // SAFETY: the player pushed to `pushed` on this thread a moment ago, under the FFI
                // lock this feed holds, so it is a live `GstObject`.
                let kept = unsafe { (gst.object_ref)(pushed) };
                release(self.src.swap(kept, Ordering::Relaxed));
            }
        }
        Ok(fed)
    }

    /// Bytes waiting in the queue, or `None` before the player's first push.
    fn level(&self) -> Option<u64> {
        let src = self.src.load(Ordering::Relaxed);
        if src.is_null() {
            return None;
        }
        // SAFETY: `src` holds a reference of ours until `drop`, and the call takes the object's lock.
        Some(unsafe { (gst()?.level_bytes)(src) })
    }

    /// Waits while two or more pictures stand in the queue, at most [`ROOM_WAIT`]. One is a
    /// decoder at work: it keeps a few pictures of its own behind this queue.
    pub(super) fn wait_for_room(&self) {
        let newest = self.newest.load(Ordering::Relaxed) as u64;
        poll_until(ROOM_WAIT, || {
            !self.level().is_some_and(|level| holds_two(level, newest))
        });
    }
}

/// Whether `level` bytes are two pictures or more. The queue holds the newest pictures fed, so
/// anything past the newest one's bytes is a second picture.
fn holds_two(level: u64, newest: u64) -> bool {
    level > newest
}

fn release(src: *mut c_void) {
    if src.is_null() {
        return;
    }
    if let Some(gst) = gst() {
        // SAFETY: `src` carries the reference `feed` took.
        unsafe { (gst.object_unref)(src) }
    }
}

impl Drop for InputQueue {
    fn drop(&mut self) {
        release(*self.src.get_mut());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_picture_is_room_and_two_are_not() {
        assert!(!holds_two(0, 90_000));
        assert!(!holds_two(90_000, 90_000));
        assert!(holds_two(90_001, 90_000));
        assert!(holds_two(240_000, 90_000));
    }

    #[test]
    fn a_queue_never_seen_does_not_wait() {
        let queue = InputQueue::new();
        let started = std::time::Instant::now();
        queue.wait_for_room();
        assert!(started.elapsed() < ROOM_WAIT);
        assert_eq!(queue.feed(7, || Ok::<_, ()>(1)), Ok(1));
        assert_eq!(queue.level(), None);
    }
}
