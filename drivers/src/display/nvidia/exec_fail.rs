//! What an `EXEC` that failed after it was accepted leaves to its signals.
//!
//! In Linux an `EXEC` whose syncs were looked up is a job: if it then
//! cannot run, its fence is still signaled, with an error, and every point
//! it was to reach is reached. Here a refused submit (the ring full, the
//! RM's lookup, a fence that did not land in time, a context latched
//! WEDGED, a discovery channel) answered EIO or ENODEV and left those
//! points where they were. NVK reports the error as device-lost, but the
//! thread already waiting for one of the points -- with `WAIT_FOR_SUBMIT`
//! and an INT64_MAX deadline, as NVK always waits -- never wakes: the Steam
//! client sat in `SYNCOBJ_WAIT` on its own timeline (point 5, counter at 3,
//! no fence in flight, nobody else holding it) behind its splash screen.

use super::super::nouveau_uapi as nv;
use super::{copy_user_slice, nouveau_syncs_ok, read_arg};

/// The submission that was to signal `sig_buf` failed and never will:
/// release each point as a fence signaled with an error
/// ([`crate::scheme::syncobj::fail_point`]), as nouveau's killed channel
/// signals its fences.
pub(super) fn release_failed_sigs(sig_buf: &[nv::DrmNouveauSync], count: u32, ptr: u64) {
    if count == 0 || ptr == 0 {
        return;
    }
    for s in sig_buf {
        match s.flags & nv::SYNC_TYPE_MASK {
            nv::SYNC_SYNCOBJ => {
                crate::scheme::syncobj::fail_point(s.handle, 1, true);
            }
            nv::SYNC_TIMELINE_SYNCOBJ => {
                crate::scheme::syncobj::fail_point(s.handle, s.timeline_value, false);
            }
            _ => {}
        }
    }
}

/// The errnos of an `EXEC` that could not run: the GPU side refused or
/// never finished it. EINVAL, ENOENT, EFAULT, ENOMEM, EOPNOTSUPP and ENOSYS
/// are a malformed request or a handle that is not the caller's, refused
/// before anything was accepted, as Linux refuses them with nothing
/// signaled; ENOENT is also a sig handle destroyed after the fence was
/// attached to the ones before it, which must not be signaled early.
fn is_runtime_failure(errno: i32) -> bool {
    matches!(errno, nv::EIO | nv::ENODEV | nv::EBUSY)
}

/// After `nouveau_ioctl` answered `errno` to `request`: when it was an
/// `EXEC` that failed at run time, release its signals (the caller's own,
/// checked as the arm checks them) and say so in `/proc/gpudbg`.
pub(super) fn after_failed_ioctl(request: u32, arg: usize, owner_pid: u64, errno: i32) {
    if (request >> 8) & 0xff != 0x64 || !is_runtime_failure(errno) {
        return;
    }
    let (_dir, nr, size) = nv::decode_ioc(request);
    if nr != nv::NR_EXEC || (size as usize) < core::mem::size_of::<nv::DrmNouveauExec>() {
        return;
    }
    // SAFETY: the dispatch read the same struct at `arg` (size checked).
    let req: nv::DrmNouveauExec = unsafe { read_arg(arg) };
    if req.sig_count == 0 || req.sig_ptr == 0 || req.sig_count > 256 {
        return;
    }
    let Ok(sigs) = copy_user_slice::<nv::DrmNouveauSync>(req.sig_ptr, req.sig_count) else {
        return;
    };
    if nouveau_syncs_ok("EXEC", &[], &sigs, owner_pid).is_err() {
        return;
    }
    release_failed_sigs(&sigs, req.sig_count, req.sig_ptr);
    nv::record_exec_failure(alloc::format!(
        "pid={} channel={} errno={} pushes={} sigs={} released as errored{}",
        owner_pid,
        req.channel,
        errno,
        req.push_count,
        req.sig_count,
        sigs.first()
            .map(|s| alloc::format!(" (first handle={:#x} point={})", s.handle, s.timeline_value))
            .unwrap_or_default()
    ));
}
