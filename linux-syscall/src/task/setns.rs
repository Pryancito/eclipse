//! `setns(2)`: move the caller into a namespace another task is in, named by
//! an nsfs file (`/proc/<pid>/ns/<kind>`) or, for several kinds at once, by
//! a pidfd.
//!
//! The UTS, IPC and cgroup namespaces are the calling thread's
//! (`LinuxThread::nsproxy`), so any thread may join them; the user and
//! mount namespaces need a process with one thread whose filesystem
//! context is its own (`CLONE_FS`), as on Linux. The PID namespace sets where the next children go. A time
//! namespace needs a process of one thread too, and moves the process itself.

use super::*;
use linux_object::fs::NsRef;
use linux_object::process::{CAP_SYS_ADMIN, CAP_SYS_CHROOT};
use zircon_object::task::Status;

/// `CLONE_NEWTIME`, whose bit is in `CSIGNAL`.
const NEWTIME: u32 = 0x80;

/// Every namespace flag a pidfd's `setns` may name.
const NS_FLAGS: u32 = CloneFlags::NEWNS.bits() as u32
    | CloneFlags::NEWCGROUP.bits() as u32
    | CloneFlags::NEWUTS.bits() as u32
    | CloneFlags::NEWIPC.bits() as u32
    | CloneFlags::NEWUSER.bits() as u32
    | CloneFlags::NEWPID.bits() as u32
    | UNSUPPORTED_CLONE_NS.bits() as u32
    | NEWTIME;

/// Which namespaces of `all` (in nsfs order) a `setns(pidfd, flags)` joins,
/// user first: the capabilities it gives decide the others
/// (`prepare_nsset`, `commit_nsset`). `EINVAL` for no flag or a flag that
/// is not a namespace's.
pub(super) fn pidfd_selection(flags: u32, all: Vec<NsRef>) -> LxResult<Vec<NsRef>> {
    if flags == 0 || flags & !NS_FLAGS != 0 {
        return Err(LxError::EINVAL);
    }
    let mut picked: Vec<NsRef> = all
        .into_iter()
        .filter(|ns| flags & ns.clone_flag() != 0)
        .collect();
    // The target's own time namespace, and not the one for its children
    // too, which the list names after it.
    if let Some(first) = picked.iter().position(|ns| matches!(ns, NsRef::Time(_))) {
        let mut i = 0;
        picked.retain(|ns| {
            let keep = !matches!(ns, NsRef::Time(_)) || i == first;
            i += 1;
            keep
        });
    }
    picked.sort_by_key(|ns| !matches!(ns, NsRef::User(_)));
    Ok(picked)
}

/// Whether an nsfs file holding `ns` may be joined as `nstype`: 0 is any
/// kind.
pub(super) fn nstype_matches(nstype: u32, ns: &NsRef) -> bool {
    nstype == 0 || nstype == ns.clone_flag()
}

impl Syscall<'_> {
    /// `setns(2)`: see the module.
    pub fn sys_setns(&self, fd: FileDesc, nstype: usize) -> SysResult {
        let nstype = nstype as u32;
        let lp = self.linux_process();
        let file = lp.get_file_like(fd)?;
        let inode = file
            .downcast_ref::<linux_object::fs::File>()
            .map(|f| f.inode());
        let targets = match inode.as_ref().and_then(linux_object::fs::nsfs_target) {
            Some(ns) => {
                if !nstype_matches(nstype, &ns) {
                    return Err(LxError::EINVAL);
                }
                alloc::vec![ns]
            }
            None => {
                let pidfd =
                    linux_object::fs::PidFd::from_file_like(file).map_err(|_| LxError::EINVAL)?;
                if nstype == 0 || nstype & !NS_FLAGS != 0 {
                    return Err(LxError::EINVAL);
                }
                let target = pidfd.target();
                if matches!(target.status(), Status::Exited(_)) || pidfd.gone() {
                    return Err(LxError::ESRCH);
                }
                let all = linux_object::fs::namespaces_of(pidfd.task_id())
                    .or_else(|| linux_object::fs::namespaces_of(target.id()))
                    .ok_or(LxError::ESRCH)?;
                pidfd_selection(nstype, all)?
            }
        };
        for ns in targets {
            self.join_ns(ns)?;
        }
        Ok(0)
    }

    /// Join one namespace, with the checks of its kind's `install`.
    fn join_ns(&self, ns: NsRef) -> LxResult<()> {
        // `hook_namespace_install`.
        linux_object::landlock::check_ns_as(ns.clone_flag() as u64, Some(ns.inum()))?;
        let lp = self.linux_process();
        let threads = self.zircon_process().thread_count() > 1;
        let own_admin = || lp.credentials().ns_capable(&lp.user_ns(), CAP_SYS_ADMIN);
        let admin_over = |owner: &Arc<linux_object::process::UserNamespace>| {
            lp.credentials().ns_capable(owner, CAP_SYS_ADMIN)
        };
        match ns {
            NsRef::User(ns) => {
                // `userns_install`: not the one it is in, not with other
                // threads (or another process) sharing its credentials or
                // filesystem context, and only with the right over it.
                if Arc::ptr_eq(&ns, &lp.user_ns()) || threads || lp.shares_fs() {
                    return Err(LxError::EINVAL);
                }
                if !admin_over(&ns) {
                    return Err(LxError::EPERM);
                }
                lp.enter_user_ns(ns);
            }
            NsRef::Mnt(ns) => {
                if threads || lp.shares_fs() {
                    return Err(LxError::EINVAL);
                }
                if !admin_over(ns.user_ns())
                    || !lp.credentials().ns_capable(&lp.user_ns(), CAP_SYS_CHROOT)
                    || !own_admin()
                {
                    return Err(LxError::EPERM);
                }
                lp.join_mnt_ns(ns)?;
            }
            NsRef::Pid(ns) => {
                if !admin_over(ns.user_ns()) || !own_admin() {
                    return Err(LxError::EPERM);
                }
                lp.set_pid_ns_for_children(ns)?;
            }
            NsRef::Time(n) => {
                // `timens_install`: only a process of one thread, which
                // then is in it and makes its children there too, with the
                // right over the namespace's owner and its own.
                if threads {
                    return Err(LxError::EUSERS);
                }
                if !admin_over(n.user_ns()) || !own_admin() {
                    return Err(LxError::EPERM);
                }
                let mut proxy = lp.nsproxy();
                // `timens_commit`: its clocks run from now on, and the vDSO
                // follows them.
                n.freeze();
                linux_object::vdso::follow_time_ns(&self.zircon_process().vmar(), &n);
                proxy.time = n.clone();
                proxy.time_for_children = n;
                self.thread.lock_linux().nsproxy = None;
                lp.set_nsproxy(proxy);
            }
            ns @ (NsRef::Uts(_) | NsRef::Ipc(_) | NsRef::Cgroup(_) | NsRef::Net(_)) => {
                let thread: &Thread = self.thread;
                let mut proxy =
                    linux_object::process::thread_nsproxy(thread).unwrap_or_else(|| lp.nsproxy());
                let owner = match &ns {
                    NsRef::Uts(n) => n.user_ns().clone(),
                    NsRef::Ipc(n) => n.user_ns().clone(),
                    NsRef::Cgroup(n) => linux_object::cgroup::ns::owner_of(*n),
                    NsRef::Net(n) => n.user_ns().clone(),
                    _ => lp.user_ns(),
                };
                if !admin_over(&owner) || !own_admin() {
                    return Err(LxError::EPERM);
                }
                match ns {
                    NsRef::Uts(n) => proxy.uts = n,
                    NsRef::Ipc(n) => {
                        // `exit_sem`: the undo list is the process's here.
                        if !Arc::ptr_eq(&n, &proxy.ipc) {
                            if threads && lp.semaphores_undo_list() {
                                return Err(LxError::EINVAL);
                            }
                            if !threads {
                                lp.semaphores_unshare();
                            }
                        }
                        proxy.ipc = n
                    }
                    NsRef::Cgroup(n) => proxy.cgroup = n,
                    NsRef::Net(n) => proxy.net = n,
                    _ => unreachable!(),
                }
                if threads {
                    thread.lock_linux().nsproxy = Some(proxy);
                } else {
                    thread.lock_linux().nsproxy = None;
                    lp.set_nsproxy(proxy);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pidfd_needs_namespace_flags_and_joins_the_user_one_first() {
        let all = || {
            alloc::vec![
                NsRef::Net(linux_object::net::netns::NetNamespace::initial()),
                NsRef::Cgroup(7),
                NsRef::User(linux_object::process::UserNamespace::initial(),)
            ]
        };
        assert_eq!(pidfd_selection(0, all()).err(), Some(LxError::EINVAL));
        assert_eq!(
            pidfd_selection(u32::MAX, all()).err(),
            Some(LxError::EINVAL)
        );
        assert_eq!(
            pidfd_selection(CloneFlags::VM.bits() as u32, all()).err(),
            Some(LxError::EINVAL)
        );
        let picked = pidfd_selection(
            (CloneFlags::NEWCGROUP | CloneFlags::NEWUSER).bits() as u32,
            all(),
        )
        .unwrap();
        assert_eq!(picked.len(), 2);
        assert!(matches!(picked[0], NsRef::User(_)));
        assert!(matches!(picked[1], NsRef::Cgroup(7)));
    }

    #[test]
    fn an_nsfs_file_joins_as_its_own_kind_or_as_any() {
        let ns = NsRef::Cgroup(1);
        assert!(nstype_matches(0, &ns));
        assert!(nstype_matches(CloneFlags::NEWCGROUP.bits() as u32, &ns));
        assert!(!nstype_matches(CloneFlags::NEWIPC.bits() as u32, &ns));
    }
}
