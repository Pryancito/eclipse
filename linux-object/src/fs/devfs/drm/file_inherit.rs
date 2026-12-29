//! A DRM file inherited by `fork()` outlives the process that opened it.
//!
//! In Linux everything a `drm_file` holds (its GEM handles in `object_idr`,
//! its framebuffers in `fbs`) belongs to the file, and goes in
//! `drm_file_free`, when the LAST descriptor of the open file closes. A
//! child that inherited the descriptor keeps all of it after the parent
//! exits.
//!
//! Here those resources are counted by pid. The nouveau references are in
//! `gem_mmap`'s holders, the framebuffers have `owner`, and the dumb handles
//! are in `DrmState::handles`. The process-exit hook then released them by
//! pid (`release_process`, the driver's `gem_mmap::release_pid`), even while
//! the file was still open in a child. The child was left with handles that
//! answered `NotHolder` on `GEM_CLOSE`, and framebuffers that had vanished.
//!
//! [`hand_over_inherited_files`] runs first in the exit hook, before
//! anything is released by pid. By then the exiting process's descriptors are
//! already closed (its termination work took the file table), so any DRM file
//! still open is open in another process. For each such file, what the
//! exiting pid holds *through that file* is handed to a live process that has
//! it open (its heir):
//!
//! * the file's nouveau handle references (`FileHandle.pid` and the
//!   `gem_mmap` holder; see `hand_over_handles`);
//! * the framebuffers made through the file (`fb.owner`);
//! * the dumb buffers created through the file (`DrmState::handles` owner);
//! * the file's syncobj references (`file_syncobjs`).
//!
//! What the pid holds through files nobody else has open is released as
//! before. The pid-keyed GPU context the driver keeps for the exiting process
//! still goes with it, as it did before this change. An inherited handle
//! keeps its memory, which the driver already lets outlive its creator, as
//! for a PRIME-shared buffer. But the heir submits work through its own
//! context, as it always did for a fork.

use super::*;
use crate::process::ProcessExt;
use zircon_object::object::KernelObject;

/// The DRM files open in live processes other than `exiting`, each with one
/// process that has it open. Takes each process's file table, with no DRM lock
/// held.
fn inherited_files(exiting: u64) -> Vec<(Arc<DrmFileState>, u64)> {
    let mut out: Vec<(Arc<DrmFileState>, u64)> = Vec::new();
    for proc in crate::process::live_processes() {
        let pid = proc.id();
        if pid == exiting {
            continue;
        }
        let Some(files) = proc.try_linux().and_then(|lp| lp.get_files().ok()) else {
            continue;
        };
        for (_, file) in files {
            let Some(file) = file.downcast_ref::<crate::fs::File>() else {
                continue;
            };
            let inode = file.inode();
            let Some(dev) = inode.downcast_ref::<crate::fs::devfs::DrmDev>() else {
                continue;
            };
            let state = dev.file_state();
            if !out.iter().any(|(f, _)| Arc::ptr_eq(f, state)) {
                out.push((state.clone(), pid));
            }
        }
    }
    out
}

/// See the module documentation. Returns how many files were handed over.
pub fn hand_over_inherited_files(exiting: u64) -> usize {
    if exiting == 0 {
        return 0;
    }
    // No DRM file anywhere: none to inherit, and no need to look at every
    // process's file table for one.
    if super::file_state::LIVE_FILES.load(core::sync::atomic::Ordering::Relaxed) == 0 {
        return 0;
    }
    let files = inherited_files(exiting);
    hand_over(exiting, &files)
}

/// [`hand_over_inherited_files`] for an explicit list of `(file, heir)`.
pub(super) fn hand_over(exiting: u64, files: &[(Arc<DrmFileState>, u64)]) -> usize {
    let mut n = 0;
    for (file, heir) in files {
        let key = Arc::as_ptr(file) as usize;
        let handles = file.hand_over_handles(exiting, *heir);
        let syncobjs = file.hand_over_syncobjs(exiting, *heir);
        let (fbs, dumbs) = {
            let mut state = DRM_STATE.lock();
            let fb_ids = state.fb_refs.fbs_of_file(key);
            let mut fbs = 0;
            for fb in state.framebuffers.iter_mut() {
                if fb.owner == exiting && fb_ids.contains(&fb.id) {
                    fb.owner = *heir;
                    fbs += 1;
                }
            }
            let dumb_ids = state.fb_refs.dumb_of_file(key);
            let mut dumbs = 0;
            for (h, _, owner) in state.handles.iter_mut() {
                if *owner == exiting && dumb_ids.contains(&h.id) {
                    *owner = *heir;
                    dumbs += 1;
                }
            }
            (fbs, dumbs)
        };
        if handles + syncobjs + fbs + dumbs > 0 {
            n += 1;
            kernel_hal::klog_info!(
                "[drm] pid={} exited with a DRM file still open in pid={} (fork): handed it \
                 {} GEM reference(s), {} syncobj(s), {} framebuffer(s), {} dumb buffer(s)",
                exiting,
                heir,
                handles,
                syncobjs,
                fbs,
                dumbs
            );
        }
    }
    n
}
