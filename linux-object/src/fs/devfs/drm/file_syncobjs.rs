//! The syncobj handles one open DRM file holds: Linux's
//! `drm_file.syncobj_idr`.
//!
//! The syncobj table counts references by pid (`syncobj::Syncobj.holders`),
//! and every ioctl checks the caller's pid (`usable_by`). A `drm_file` shared
//! by `fork()` (or `dup()`, or `SCM_RIGHTS`) is one file in Linux, with one
//! handle table, whichever process issues the ioctl. Here a child could not
//! use the syncobjs its parent made on the descriptor they share, and the
//! parent's exit released them (`release_owner`) under the child.
//!
//! This table records which references the FILE holds, and for which pid:
//!
//! * `SYNCOBJ_CREATE` and `SYNCOBJ_FD_TO_HANDLE` add one;
//! * `SYNCOBJ_DESTROY` takes one;
//! * an ioctl through the file may use a handle the file holds, whoever is
//!   calling ([`syncobjs_usable`]); another file's handles stay out of reach;
//! * the creator's exit hands the file's references to a process that still
//!   has it open ([`super::file_inherit`]);
//! * the file's last close drops what it still holds (`drm_syncobj_release`).

use super::*;
use zcore_drivers::scheme::syncobj;

impl DrmFileState {
    /// The file got a reference on syncobj `handle`, counted for `pid`.
    pub fn note_syncobj(&self, handle: u32, pid: u64) {
        self.syncobjs.lock().push((handle, pid));
    }

    /// Whom the file's newest reference on `handle` is counted for, if it
    /// holds one.
    pub fn syncobj_holder(&self, handle: u32) -> Option<u64> {
        self.syncobjs
            .lock()
            .iter()
            .rev()
            .find(|(h, _)| *h == handle)
            .map(|(_, p)| *p)
    }

    /// Drop one of the file's references on `handle` from the table: the one
    /// counted for `pid` if there is one, else the newest. Returns its pid.
    fn take_syncobj(&self, handle: u32, pid: u64) -> Option<u64> {
        let mut v = self.syncobjs.lock();
        let i = v
            .iter()
            .rposition(|&(h, p)| h == handle && p == pid)
            .or_else(|| v.iter().rposition(|&(h, _)| h == handle))?;
        Some(v.remove(i).1)
    }

    /// `SYNCOBJ_DESTROY` through this file by `pid`: the caller's own
    /// reference, or one the file holds for another process sharing it.
    pub fn destroy_syncobj(&self, handle: u32, pid: u64) -> bool {
        if syncobj::destroy_for(pid, handle) {
            let _ = self.take_syncobj(handle, pid);
            return true;
        }
        match self.take_syncobj(handle, pid) {
            Some(holder) => syncobj::destroy_for(holder, handle),
            None => false,
        }
    }

    /// The references this file holds for `from` become `to`'s (`to`'s is
    /// taken before `from`'s goes). See [`super::file_inherit`].
    pub(super) fn hand_over_syncobjs(&self, from: u64, to: u64) -> usize {
        let moved: Vec<u32> = {
            let mut v = self.syncobjs.lock();
            v.iter_mut()
                .filter(|(_, p)| *p == from)
                .map(|e| {
                    e.1 = to;
                    e.0
                })
                .collect()
        };
        for &h in &moved {
            if syncobj::add_ref_for(to, h) {
                let _ = syncobj::destroy_for(from, h);
            }
        }
        moved.len()
    }

    /// `drm_syncobj_release`: the file's last close drops what it holds.
    pub(super) fn release_syncobjs(&mut self) -> usize {
        let held = core::mem::take(self.syncobjs.get_mut());
        held.iter()
            .filter(|&&(h, p)| syncobj::destroy_for(p, h))
            .count()
    }
}

/// Whether every handle in `handles` may be used through `file` by `pid`:
/// one of the caller's own (as before), or one the file holds for another
/// process that shares it. ENOENT for anything else, another file's
/// included.
pub fn syncobjs_usable(file: &DrmFileState, pid: u64, handles: &[u32]) -> bool {
    if syncobj::all_usable_by(pid, handles) {
        return true;
    }
    handles.iter().all(|&h| {
        syncobj::usable_by(pid, h)
            || file
                .syncobj_holder(h)
                .is_some_and(|holder| syncobj::usable_by(holder, h))
    })
}
