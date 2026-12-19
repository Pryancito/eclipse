//! The nouveau GEM handles one open DRM file holds: Linux's
//! `drm_file.object_idr`, which `drm_gem_handle_create_tail` fills and
//! `drm_gem_handle_delete` empties, and the `drm_prime_file_private` table
//! a PRIME import looks in first.
//!
//! Handle NUMBERS here stay global (a slice per card, `gem_mmap`) and the
//! references stay counted by pid (`MappedGem.holders`), so the driver,
//! the wire to a served driver and every `owner_pid ==` check in the NVIDIA
//! driver are unchanged. What this adds is the one question a pid count
//! cannot answer: which references does THIS file hold? Without it a
//! `GEM_CLOSE` from a file that no longer held the handle (a double close)
//! took the reference of another file of the same process -- the object
//! then went under that file's live mapping -- and a file that closed with
//! handles still open kept them until the process exited.
//!
//! - `GEM_NEW`, `GEM_OPEN` and `GETFB`/`GETFB2` add an entry each, as Linux
//!   makes a new handle (and a new handle reference) each time.
//! - A PRIME import adds one only when the file holds no entry for that
//!   object yet: `drm_prime_fd_to_handle` answers the handle the file
//!   already has, its own export included, and takes no reference.
//! - `GEM_CLOSE` takes one of this file's entries and closes THAT
//!   reference (the pid recorded with it, so a forked child's close drops
//!   the right one); a file with no entry gets EINVAL and the driver is not
//!   asked (`drm_gem_handle_delete`: `idr_replace` finds nothing).
//! - When the file closes, what it still holds is queued and closed at the
//!   next DRM ioctl or process exit (`drm_gem_release` at postclose). Not in
//!   the destructor: an RM free does not belong in an fd's drop, and for a
//!   served driver it is a wire call.
//!
//! `drm.gem_per_file=0` turns all of it off: closes count by pid, a
//! self-import takes a reference, nothing is released at file close --
//! the behaviour before, with only the PRIME re-import de-duplication it
//! already had.

use super::*;
use zcore_drivers::scheme::gem_mmap;

static PER_FILE: AtomicBool = AtomicBool::new(true);

/// `drm.gem_per_file`: whether GEM handles are the open file's (on, the
/// default) or only the process's (off, the behaviour before).
pub fn set_gem_per_file_enabled(on: bool) {
    #[cfg(test)]
    test_globals::assert_held("drm::GEM_PER_FILE");
    PER_FILE.store(on, Ordering::Relaxed);
}

/// Whether [`set_gem_per_file_enabled`] left the per-file table on.
pub fn gem_per_file_enabled() -> bool {
    PER_FILE.load(Ordering::Relaxed)
}

/// One handle reference a file holds: the handle, the pid whose `gem_mmap`
/// reference it is, and whether a PRIME import made it.
#[derive(Clone, Copy)]
pub struct FileHandle {
    handle: u32,
    pid: u64,
    imported: bool,
}

impl DrmFileState {
    /// This file got a new handle reference on `handle` for `pid`
    /// (`GEM_NEW`, `GEM_OPEN`, `GETFB`). Nothing to record with the switch
    /// off, where only imports are kept.
    pub fn note_handle(&self, handle: u32, pid: u64) {
        if handle >= gem_mmap::DRIVER_HANDLE_BASE && gem_per_file_enabled() {
            self.gem_handles.lock().push(FileHandle {
                handle,
                pid,
                imported: false,
            });
        }
    }

    /// Record that this open imported `handle`. `true` when it is new to this
    /// file (a reference is owed), `false` when the file already holds it:
    /// any handle of its own with the switch on, as
    /// `drm_prime_lookup_buf_handle` finds the creator's export too, and
    /// only an earlier import with it off.
    pub fn note_prime_import(&self, handle: u32) -> bool {
        let per_file = gem_per_file_enabled();
        let mut handles = self.gem_handles.lock();
        if handles
            .iter()
            .any(|e| e.handle == handle && (per_file || e.imported))
        {
            return false;
        }
        handles.push(FileHandle {
            handle,
            pid: current_pid(),
            imported: true,
        });
        true
    }

    /// Drop this open's import record of `handle` (a close that went by
    /// pid, or `DESTROY_DUMB`): a later import counts again. `true` when it
    /// was recorded.
    pub fn forget_prime_import(&self, handle: u32) -> bool {
        let mut handles = self.gem_handles.lock();
        match handles
            .iter()
            .position(|e| e.handle == handle && e.imported)
        {
            Some(i) => {
                handles.swap_remove(i);
                true
            }
            None => false,
        }
    }

    pub fn holds_prime_import(&self, handle: u32) -> bool {
        self.gem_handles
            .lock()
            .iter()
            .any(|e| e.handle == handle && e.imported)
    }

    /// Whether this file holds any reference on `handle`.
    pub fn holds_handle(&self, handle: u32) -> bool {
        self.gem_handles.lock().iter().any(|e| e.handle == handle)
    }

    /// The references this file holds for `from` become `to`'s, in the
    /// file's table and in `gem_mmap` (`to` takes its reference before
    /// `from`'s goes, so the object is never unheld in between). For a file
    /// that `from` shared with `to` by `fork()` and that outlives `from`:
    /// see [`super::file_inherit`]. Returns how many it moved.
    pub(super) fn hand_over_handles(&self, from: u64, to: u64) -> usize {
        let moved: Vec<u32> = {
            let mut handles = self.gem_handles.lock();
            handles
                .iter_mut()
                .filter(|e| e.pid == from)
                .map(|e| {
                    e.pid = to;
                    e.handle
                })
                .collect()
        };
        for &h in &moved {
            if gem_mmap::add_ref(h, to).is_some() {
                let _ = gem_mmap::dec_ref(h, from);
            }
        }
        moved.len()
    }

    /// Take one of this file's references on `handle`, the newest: the pid
    /// it was taken for, or `None` when the file holds none.
    fn take_handle(&self, handle: u32) -> Option<u64> {
        let mut handles = self.gem_handles.lock();
        let i = handles.iter().rposition(|e| e.handle == handle)?;
        Some(handles.remove(i).pid)
    }
}

/// A successful driver-private ioctl on `file`: a `GEM_NEW` hands the file
/// a handle (`drm_gem_handle_create` in `nouveau_gem_ioctl_new`).
///
/// The handle is the one the driver made, as it reported it
/// (`scheme::drm::gem_new_made`), not the first word of the caller's struct
/// read back after the call: another thread of the caller could have put
/// any number there by then, and the file would have noted a handle it was
/// never given (another process's) and lost the one it was.
pub fn after_driver_ioctl(file: &DrmFileState, cmd: u32, data: usize, pid: u64) {
    // DRM_COMMAND_BASE (0x40) + DRM_NOUVEAU_GEM_NEW (0x40), matched by
    // number like every ioctl here.
    const NR_GEM_NEW: u32 = 0x80;
    if cmd & 0xff == NR_GEM_NEW && (cmd >> 8) & 0xff == 0x64 {
        if let Some(handle) = zcore_drivers::scheme::drm::take_gem_new_made(pid, data) {
            file.note_handle(handle, pid);
        }
    }
}

/// `GEM_CLOSE` of a handle the core's own table does not have: one of
/// `file`'s references, closed in `driver`. `false` (EINVAL) for a handle
/// the file does not hold, without asking the driver; with the switch off,
/// whatever the driver says of the caller's pid, as before.
pub fn close_driver_handle(
    file: &DrmFileState,
    driver: Option<Arc<dyn DrmScheme>>,
    handle: u32,
) -> bool {
    // Only driver-range handles are in the table (`note_handle`); anything
    // below is the core's, and goes as it went.
    let per_file = gem_per_file_enabled() && handle >= gem_mmap::DRIVER_HANDLE_BASE;
    let pid = if per_file {
        match file.take_handle(handle) {
            Some(pid) => pid,
            None => return false,
        }
    } else {
        current_pid()
    };
    let closed = driver.is_some_and(|d| d.nouveau_gem_close(handle, pid));
    if closed {
        finish_close(handle);
        if !per_file {
            // This open let go of the handle: a later PRIME import of the
            // same buffer is a new reference again.
            file.forget_prime_import(handle);
        }
    }
    closed
}

/// What follows a driver close that went through. A nouveau GEM object's
/// memory goes back to the RM inside `nouveau_gem_close` when this was the
/// last reference, and nothing here holds one, so any framebuffer still
/// built on it has to be retired in the same breath -- otherwise `crtc_fb`
/// keeps pointing at memory that now belongs to someone else (dumb buffers
/// are not retired: their fb holds an `Arc` on the VMO and outlives the
/// handle, exactly as Linux does). With the object gone its flink name goes
/// too, and the shared CPU-map cache entry is dropped; any live mmap `Arc`
/// keeps its pin until munmap.
fn finish_close(handle: u32) {
    retire_framebuffers_for_handle(handle);
    if gem_mmap::lookup(handle).is_none() {
        forget_gem_name_of_driver_handle(handle);
    }
    nouveau_cpu_vmo_forget(handle);
}

/// One reference of a closed file: the card it was on, the handle, the pid.
type PendingClose = (Arc<dyn DrmScheme>, u32, u64);

/// The references of closed files waiting for [`drain_closed_files`].
static PENDING: Mutex<Vec<PendingClose>> = Mutex::new(Vec::new());
static ANY_PENDING: AtomicBool = AtomicBool::new(false);

/// A file on `minor` closed holding `handles`: queue their closes.
pub(super) fn file_closed(minor: u32, handles: Vec<FileHandle>) {
    if handles.is_empty() || minor == NO_MINOR || !gem_per_file_enabled() {
        return;
    }
    let Some(driver) = driver_for_minor(minor).or_else(get_primary_driver) else {
        return;
    };
    let mut pending = PENDING.lock();
    let driver_handles = handles
        .iter()
        .filter(|e| e.handle >= gem_mmap::DRIVER_HANDLE_BASE);
    pending.extend(driver_handles.map(|e| (driver.clone(), e.handle, e.pid)));
    ANY_PENDING.store(true, Ordering::Release);
}

/// `drm_gem_release` for every file closed since the last call: run at the
/// top of each DRM ioctl and at process exit (before the driver's
/// `release_pid`), with no lock held across the driver calls.
pub fn drain_closed_files() {
    // A load first: this runs on every DRM ioctl, and a swap would write
    // the shared line each time.
    if !ANY_PENDING.load(Ordering::Acquire) || !ANY_PENDING.swap(false, Ordering::AcqRel) {
        return;
    }
    let pending = core::mem::take(&mut *PENDING.lock());
    for (driver, handle, pid) in pending {
        if driver.nouveau_gem_close(handle, pid) {
            finish_close(handle);
        }
    }
}
