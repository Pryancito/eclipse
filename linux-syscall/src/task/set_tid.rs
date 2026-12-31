//! `clone3`'s `set_tid`: the pids a new process is to have, one per PID
//! namespace level from its own outwards (`copy_clone_args_from_user` and
//! the `set_tid` half of `alloc_pid`). Checked here, before anything is
//! made; the numbers are then taken where the process is made
//! (`TaskReservation::set_tid`).

use super::*;
use linux_object::process::{PidNamespace, CAP_SYS_ADMIN};

/// `MAX_PID_NS_LEVEL`.
const MAX_PID_NS_LEVEL: u64 = 32;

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
        if !(1..linux_object::process::pid_max() as i32).contains(&tid) {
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

/// `set_tid` as `alloc_pid` judges it, level by level (#3479, from what
/// kselftest `clone3_set_tid` checks): the refusals and their order.
///
/// Fixed pids live in 63_75x here.
#[cfg(test)]
mod tests {
    use super::*;
    use linux_object::process::ProcessExt;
    use rcore_fs_ramfs::RamFS;
    use zircon_object::task::{Process, ROOT_JOB};

    #[test]
    fn the_array_and_its_size_come_together_and_no_deeper_than_32() {
        let one = [5i32];
        let at = one.as_ptr() as u64;
        assert_eq!(read_set_tid(0, 0), Ok(Vec::new()));
        assert_eq!(read_set_tid(at, 1), Ok(alloc::vec![5]));
        assert_eq!(read_set_tid(0, 1), Err(LxError::EINVAL), "size, no array");
        assert_eq!(read_set_tid(at, 0), Err(LxError::EINVAL), "array, no size");
        assert_eq!(read_set_tid(at, 33), Err(LxError::EINVAL), "past 32 levels");
    }

    #[test]
    fn in_the_machines_namespace() {
        let taken = Process::create_with_fixed_id_ext(
            &ROOT_JOB,
            63_750,
            "taken",
            LinuxProcess::new(RamFS::new(), 0),
        )
        .unwrap();
        let root = LinuxProcess::new(RamFS::new(), 0);
        let ns = PidNamespace::initial();
        assert_eq!(check(&root, &ns, &[63_759]), Ok(()));
        assert_eq!(
            check(&root, &ns, &[taken.id() as u32]),
            Err(LxError::EEXIST)
        );
        assert_eq!(check(&root, &ns, &[0]), Err(LxError::EINVAL), "0 is no pid");
        assert_eq!(
            check(&root, &ns, &[linux_object::process::pid_max()]),
            Err(LxError::EINVAL),
            "pid_max itself is out"
        );
        assert_eq!(
            check(&root, &ns, &[63_758, 63_759]),
            Err(LxError::EINVAL),
            "more levels than the namespace has"
        );
        // Without CAP_SYS_ADMIN, a free pid is EPERM, and EPERM comes
        // before EEXIST.
        let user = LinuxProcess::new(RamFS::new(), 0);
        user.set_resuid(1000, 1000, 1000).unwrap();
        assert_eq!(check(&user, &ns, &[63_759]), Err(LxError::EPERM));
        assert_eq!(check(&user, &ns, &[taken.id() as u32]), Err(LxError::EPERM));
    }

    #[test]
    fn in_a_child_namespace() {
        let outside = Process::create_linux(&ROOT_JOB, RamFS::new(), 0, None, 63_751).unwrap();
        let ns =
            PidNamespace::new_child(&PidNamespace::initial(), outside.linux().user_ns()).unwrap();
        let root = outside.linux();
        // No init yet: only 1 may be asked for there.
        assert_eq!(check(root, &ns, &[1]), Ok(()));
        assert_eq!(check(root, &ns, &[2]), Err(LxError::EINVAL));
        // A number at the outer level too: it is checked as the machine's.
        assert_eq!(check(root, &ns, &[1, 63_757]), Ok(()));
        assert_eq!(
            check(root, &ns, &[1, outside.id() as u32]),
            Err(LxError::EEXIST)
        );
        // Once it has its init, 1 is taken and others may be asked for.
        let init = Process::fork_into(&outside, false, Some(ns.clone())).unwrap();
        assert!(
            ns.init().is_some(),
            "the premise: {:?} is its init",
            init.id()
        );
        assert_eq!(check(root, &ns, &[1]), Err(LxError::EEXIST));
        assert_eq!(check(root, &ns, &[2]), Ok(()));
    }
}
