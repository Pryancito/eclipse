//! `clone3`'s `set_tid`: the pids a new process is to have, one per PID
//! namespace level from its own outwards (`copy_clone_args_from_user` and
//! the `set_tid` half of `alloc_pid`). Checked here, before anything is
//! made; the numbers are then taken where the process is made
//! (`TaskReservation::set_tid`).

use super::*;
use linux_object::process::{PidNamespace, CAP_SYS_ADMIN};

/// `MAX_PID_NS_LEVEL`.
const MAX_PID_NS_LEVEL: u64 = 32;
/// `pid_max`: what `/proc/sys/kernel/pid_max` reports.
const PID_MAX: i32 = 4_194_304;

/// `set_tid` and `set_tid_size` of `struct clone_args`, read: `EINVAL`
/// for a size past the deepest nesting, or for one of the two without the
/// other.
pub(super) fn read_set_tid(ptr: u64, size: u64) -> LxResult<Vec<u32>> {
    if size > MAX_PID_NS_LEVEL || (ptr == 0) != (size == 0) {
        return Err(LxError::EINVAL);
    }
    if size == 0 {
        return Ok(Vec::new());
    }
    let tids = UserInPtr::<i32>::from(ptr as usize).read_array(size as usize)?;
    Ok(tids.into_iter().map(|t| t as u32).collect())
}

/// Whether the caller may make a process in `ns` (the child's PID
/// namespace) with the pids `tids`, as `alloc_pid` asks, level by level:
/// `EINVAL` for more levels than there are, for a number outside
/// `1..pid_max`, and for anything but 1 in a namespace that has no init
/// yet; `EPERM` without `CAP_SYS_ADMIN` over the namespace; `EEXIST` for
/// a number somebody has.
pub(super) fn check(caller: &LinuxProcess, ns: &Arc<PidNamespace>, tids: &[u32]) -> LxResult<()> {
    if tids.len() > ns.level() as usize + 1 {
        return Err(LxError::EINVAL);
    }
    let creds = caller.credentials();
    let mut level = Some(ns);
    for &tid in tids {
        let here = level.ok_or(LxError::EINVAL)?;
        let tid = tid as i32;
        if !(1..PID_MAX).contains(&tid) {
            return Err(LxError::EINVAL);
        }
        if !here.is_initial() && tid != 1 && here.init().is_none() {
            return Err(LxError::EINVAL);
        }
        if !creds.ns_capable(here.user_ns(), CAP_SYS_ADMIN) {
            return Err(LxError::EPERM);
        }
        let taken = if here.is_initial() {
            linux_object::process::find_task(tid as KoID).is_some()
                || linux_object::process::find_thread(tid as KoID).is_some()
        } else {
            here.is_taken(tid as u32)
        };
        if taken {
            return Err(LxError::EEXIST);
        }
        level = here.parent();
    }
    Ok(())
}
