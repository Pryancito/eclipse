//! `FIFREEZE` and `FITHAW` (`xfs_freeze`, `fsfreeze`): a frozen filesystem
//! has everything it was given on its disk, and every change to it waits
//! until it is thawed (`freeze_super`, `sb_start_write`). Reads go on.
//!
//! A change is refused where the mount's flags are checked
//! (`flagged_fs`), before it does anything. The thread of a system call
//! that met a frozen filesystem is noted here, and the system call is then
//! run again once the filesystem thaws (the dispatcher's `frozen_retry`):
//! that is the wait, which an `INode` call could not do itself without
//! holding its CPU. The kernel's own threads (a writeback) are not held.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::sync::Arc;
use core::sync::atomic::{AtomicUsize, Ordering};
use core::time::Duration;
use lock::Mutex;
use rcore_fs::vfs::{FileSystem, FsError};

use crate::error::{LxError, LxResult};

/// The frozen filesystems, by [`key`].
static FROZEN: Mutex<BTreeSet<usize>> = Mutex::new(BTreeSet::new());
/// How many there are, so the common case asks nothing of the lock.
static COUNT: AtomicUsize = AtomicUsize::new(0);
/// The threads whose change was refused, and the filesystem that refused it.
static HELD: Mutex<BTreeMap<u64, usize>> = Mutex::new(BTreeMap::new());

/// The filesystem `fs` is, under the wrappers a mount puts on it.
pub(crate) fn key(fs: &Arc<dyn FileSystem>) -> usize {
    match super::flagged_fs::inner_fs(fs) {
        Some(inner) => Arc::as_ptr(&inner) as *const () as usize,
        None => Arc::as_ptr(fs) as *const () as usize,
    }
}

/// The calling thread, when it is a Linux process's (not the kernel's own).
fn user_thread() -> Option<u64> {
    use crate::process::ProcessExt as _;
    use zircon_object::object::KernelObject as _;
    let arc = kernel_hal::thread::get_current_thread()?;
    let thread = arc.downcast::<zircon_object::task::Thread>().ok()?;
    thread.proc().try_linux()?;
    Some(thread.id())
}

/// May a change of the filesystem `key` go ahead now. `Err` when it is
/// frozen; the calling thread's system call then waits for the thaw.
pub(crate) fn may_change(key: usize) -> Result<(), FsError> {
    if COUNT.load(Ordering::Acquire) == 0 || !FROZEN.lock().contains(&key) {
        return Ok(());
    }
    let Some(tid) = user_thread() else {
        return Ok(());
    };
    HELD.lock().insert(tid, key);
    Err(FsError::Busy)
}

/// The frozen filesystem the calling thread's system call met, if it met
/// one: it is to wait for it ([`wait_thawed`]) and then run again.
pub fn take_held() -> Option<usize> {
    if HELD.lock().is_empty() {
        return None;
    }
    let tid = user_thread()?;
    HELD.lock().remove(&tid)
}

/// Until the filesystem `key` is thawed.
pub async fn wait_thawed(key: usize) {
    while FROZEN.lock().contains(&key) {
        let at = kernel_hal::timer::timer_now() + Duration::from_millis(10);
        kernel_hal::thread::sleep_until(at).await;
    }
}

/// Whether `fs` is frozen.
pub fn is_frozen(fs: &Arc<dyn FileSystem>) -> bool {
    COUNT.load(Ordering::Acquire) != 0 && FROZEN.lock().contains(&key(fs))
}

/// `FIFREEZE`: write out what `fs` holds, then hold every change to it.
/// `EBUSY` if it is frozen already.
pub fn freeze(fs: &Arc<dyn FileSystem>) -> LxResult<()> {
    let k = key(fs);
    if FROZEN.lock().contains(&k) {
        return Err(LxError::EBUSY);
    }
    super::sync_page_cache(Some(fs))?;
    fs.sync()?;
    if !FROZEN.lock().insert(k) {
        return Err(LxError::EBUSY);
    }
    COUNT.fetch_add(1, Ordering::AcqRel);
    Ok(())
}

/// `FITHAW`: let the changes go again. `EINVAL` if `fs` is not frozen.
pub fn thaw(fs: &Arc<dyn FileSystem>) -> LxResult<()> {
    if !FROZEN.lock().remove(&key(fs)) {
        return Err(LxError::EINVAL);
    }
    COUNT.fetch_sub(1, Ordering::AcqRel);
    Ok(())
}

#[cfg(test)]
mod tests;
