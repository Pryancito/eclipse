//! One `SYNCOBJ_WAIT` / `TIMELINE_WAIT`, one snapshot of its targets.
//!
//! The ioctl runs in two halves: the async sleeper
//! ([`DrmDev::syncobj_wait_sleep`](super::DrmDev::syncobj_wait_sleep))
//! parks until the wait would pass, then the sync arm finishes it. Point 0
//! of a timeline is its newest submitted point, read once when the wait
//! begins (`syncobj::wait_targets`), as Linux takes the fence once. Each
//! half used to read it for itself: a point submitted while the sleeper
//! was parked moved the arm's target past the one the sleeper had seen
//! land, so the arm waited on the newer point and could time out with
//! the caller's own fence long signaled. The sleeper now leaves its
//! targets here and the arm of the same thread, for the same handles and
//! points, takes them.
//!
//! Keyed by the calling thread, not the `data` pointer: a deadline-sized
//! request reaches the arm through a kernel bounce buffer.

use alloc::vec::Vec;
use lock::Mutex;

struct Snapshot {
    thread: u64,
    handles: Vec<u32>,
    points: Option<Vec<u64>>,
    targets: Vec<u64>,
}

/// More threads than this parked in a syncobj wait at once only costs the
/// oldest snapshot: its arm reads the head again, as before.
const MAX_SNAPSHOTS: usize = 256;

static SNAPSHOTS: Mutex<Vec<Snapshot>> = Mutex::new(Vec::new());

/// The calling thread's koid; 0 off a kernel thread (the unit tests).
fn current_thread() -> u64 {
    use zircon_object::object::KernelObject;
    kernel_hal::thread::get_current_thread()
        .and_then(|t| t.downcast::<zircon_object::task::Thread>().ok())
        .map(|t| t.id())
        .unwrap_or(0)
}

/// The sleeper starts: whatever an earlier wait of this thread left behind
/// (an arm that refused before it waited) is not this wait's.
pub(super) fn forget() {
    let thread = current_thread();
    SNAPSHOTS.lock().retain(|s| s.thread != thread);
}

/// The sleeper is done: its targets, for the arm that follows.
pub(super) fn keep(handles: &[u32], points: Option<&[u64]>, targets: Vec<u64>) {
    let thread = current_thread();
    let mut all = SNAPSHOTS.lock();
    all.retain(|s| s.thread != thread);
    if all.len() >= MAX_SNAPSHOTS {
        all.remove(0);
    }
    all.push(Snapshot {
        thread,
        handles: handles.to_vec(),
        points: points.map(<[u64]>::to_vec),
        targets,
    });
}

/// The arm: the targets its sleeper took, if it was this request's.
pub(super) fn take(handles: &[u32], points: Option<&[u64]>) -> Option<Vec<u64>> {
    let thread = current_thread();
    let mut all = SNAPSHOTS.lock();
    let i = all.iter().position(|s| s.thread == thread)?;
    let s = all.swap_remove(i);
    (s.handles == handles && s.points.as_deref() == points).then_some(s.targets)
}
