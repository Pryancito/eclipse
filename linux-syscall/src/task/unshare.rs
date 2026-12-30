//! `unshare(2)` of what a process can share, and of its mount namespace.
//!
//! It answered `ENOSYS` to every call. `CLONE_NEWNS` moves the caller into a
//! copy of its mount namespace (`linux_object::fs::MountNamespace`),
//! `CLONE_NEWUSER` into a user namespace of its own under its own
//! (`linux_object::process::UserNamespace`), `CLONE_NEWPID` sends its next
//! children into a PID namespace of their own
//! (`linux_object::process::PidNamespace`), `CLONE_NEWUTS` and
//! `CLONE_NEWIPC` give it a UTS namespace copied from its own and an empty
//! IPC namespace, `CLONE_NEWCGROUP` a cgroup namespace
//! (`linux_object::process::NsProxy`); a call that asks for the network
//! one
//! namespace still gets `ENOSYS`;
//! the rest is what Linux 6.18 answers (`clone-survey`, measured there with
//! glibc and musl):
//!
//! * a flag `check_unshare_flags` does not know is `EINVAL`, and nothing at
//!   all is 0;
//! * `CLONE_VM` takes `CLONE_SIGHAND` with it and `CLONE_SIGHAND` takes
//!   `CLONE_THREAD`, and the three can only be "unshared" by a process with
//!   one thread, an address space and signal handlers of its own --
//!   `EINVAL` otherwise -- where there is nothing to do;
//! * `CLONE_FS` and `CLONE_FILES` leave what a `clone(CLONE_FS)` or
//!   `clone(CLONE_FILES)` shares with another process: the root, working
//!   directory and umask, and a copy of the descriptor table, become the
//!   process's own;
//! * `CLONE_SYSVSEM` is `exit_sem`: the `SEM_UNDO` adjustments the process
//!   owes go back now, as at its exit, and the next `semop` with `SEM_UNDO`
//!   starts a new list.
//!
//! What Linux does and this kernel cannot is give ONE thread of several its
//! own working directory, descriptor table or undo list: those are the
//! process's here, not the thread's. That is `EINVAL`, which is the answer
//! Linux itself gives for the unsharing it does not implement ("pretend it
//! works if there is nothing to unshare"), and not a 0 after which a
//! thread's `chdir` or `close` would still move every other thread.

use super::*;

/// `CLONE_NEWTIME`, which `clone` cannot take (its bit is in `CSIGNAL`).
const NEWTIME: usize = 0x80;

/// Every flag `check_unshare_flags` accepts.
const UNSHARE_KNOWN: usize = CloneFlags::THREAD.bits()
    | CloneFlags::FS.bits()
    | CloneFlags::SIGHAND.bits()
    | CloneFlags::VM.bits()
    | CloneFlags::FILES.bits()
    | CloneFlags::SYSVSEM.bits()
    | CloneFlags::NEWNS.bits()
    | CloneFlags::NEWUSER.bits()
    | CloneFlags::NEWPID.bits()
    | CloneFlags::NEWUTS.bits()
    | CloneFlags::NEWIPC.bits()
    | CloneFlags::NEWCGROUP.bits()
    | CloneFlags::NEWNET.bits()
    | UNSUPPORTED_CLONE_NS.bits()
    | NEWTIME;

/// What a process is sharing that `unshare` has to look at.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Sharing {
    /// It has another thread.
    pub(super) threads: bool,
    /// Its address space is another process's too (a `vfork` child before
    /// its `execve`, a `clone(CLONE_VM)` one).
    pub(super) memory: bool,
    /// It has a `SEM_UNDO` list (a `semop` with `SEM_UNDO` made one).
    pub(super) undo_list: bool,
    /// Its signal handlers are another process's too (`CLONE_SIGHAND`).
    pub(super) sighand: bool,
}

/// What `unshare(flags)` comes to for a process that shares `sharing`:
/// whether the `SEM_UNDO` list goes (`exit_sem`), or why not.
pub(super) fn unshare_plan(flags: usize, sharing: Sharing) -> LxResult<bool> {
    if flags & !UNSHARE_KNOWN != 0 {
        return Err(LxError::EINVAL);
    }
    if flags & UNSUPPORTED_CLONE_NS.bits() != 0 {
        return Err(LxError::ENOSYS);
    }
    let mut f = CloneFlags::from_bits_truncate(flags);
    // `unshare_fs`: a mount namespace of its own is a filesystem context of
    // its own (root and working directory are moved into the copy).
    if f.contains(CloneFlags::NEWNS) {
        f |= CloneFlags::FS;
    }
    // A user namespace of its own is credentials of its own: only a process
    // with one thread has them alone (`CLONE_THREAD | CLONE_FS`).
    if f.contains(CloneFlags::NEWUSER) {
        f |= CloneFlags::THREAD | CloneFlags::FS;
    }
    // Where its children go is the process's here, not one thread's as on
    // Linux: only a process with one thread has it alone. The UTS, IPC and
    // cgroup namespaces are the thread's, as on Linux
    // (`LinuxThread::nsproxy`). A namespace of IPC objects of its own ends
    // the undo list it had in the old one (`unshare`: `CLONE_NEWIPC`
    // implies `CLONE_SYSVSEM`).
    if f.contains(CloneFlags::NEWPID) {
        f |= CloneFlags::THREAD;
    }
    if f.contains(CloneFlags::NEWIPC) {
        f |= CloneFlags::SYSVSEM;
    }
    // The undo list is the process's here: a thread of several can leave
    // it only while there is none, when there is nothing to leave.
    if f.contains(CloneFlags::SYSVSEM) && sharing.threads && !sharing.undo_list {
        f.remove(CloneFlags::SYSVSEM);
    }
    if f.contains(CloneFlags::VM) {
        f |= CloneFlags::SIGHAND;
    }
    if f.contains(CloneFlags::SIGHAND) {
        f |= CloneFlags::THREAD;
    }
    let per_thread = CloneFlags::THREAD | CloneFlags::FS | CloneFlags::FILES | CloneFlags::SYSVSEM;
    if (f.intersects(per_thread) && sharing.threads)
        || (f.contains(CloneFlags::VM) && sharing.memory)
        || (f.contains(CloneFlags::SIGHAND) && sharing.sighand)
    {
        return Err(LxError::EINVAL);
    }
    Ok(f.contains(CloneFlags::SYSVSEM))
}

impl Syscall<'_> {
    /// `unshare(2)`: see the module.
    pub fn sys_unshare(&self, flags: usize) -> SysResult {
        let proc = self.zircon_process();
        let sharing = Sharing {
            threads: proc.thread_count() > 1,
            memory: proc.shares_address_space(),
            undo_list: self.linux_process().semaphores_undo_list(),
            sighand: self.linux_process().shares_signal_actions(),
        };
        let undo = unshare_plan(flags, sharing)?;
        // `hook_namespace_init`, for each namespace made.
        linux_object::landlock::check_ns_flags(flags as u64)?;
        let lp = self.linux_process();
        // `unshare_userns` first: any process may make one, and holds every
        // capability in it from then on.
        let user_ns = if flags & CloneFlags::NEWUSER.bits() != 0 {
            Some(lp.new_user_ns()?)
        } else {
            None
        };
        // `unshare_nsproxy_namespaces`: `CAP_SYS_ADMIN` over the user
        // namespace it will be in, before anything is changed.
        let new_ns = flags & CloneFlags::NEWNS.bits() != 0;
        let new_pid = flags & CloneFlags::NEWPID.bits() != 0;
        let new_uts = flags & CloneFlags::NEWUTS.bits() != 0;
        let new_ipc = flags & CloneFlags::NEWIPC.bits() != 0;
        let new_cgroup = flags & CloneFlags::NEWCGROUP.bits() != 0;
        let new_net = flags & CloneFlags::NEWNET.bits() != 0;
        let new_time = flags & NEWTIME != 0;
        if (new_ns || new_pid || new_uts || new_ipc || new_cgroup || new_net || new_time)
            && user_ns.is_none()
            && !lp
                .credentials()
                .ns_capable(&lp.user_ns(), linux_object::process::CAP_SYS_ADMIN)
        {
            return Err(LxError::EPERM);
        }
        // In a user namespace it has just made, the caller holds every
        // capability, and `ns_capable` grants `CAP_SYS_ADMIN`; but the
        // check is still made, and Landlock's `hook_capable` may refuse it.
        // Nothing has been put in place yet, so the whole call fails.
        if (new_ns || new_pid || new_uts || new_ipc || new_cgroup || new_net || new_time)
            && user_ns.is_some()
            && !linux_object::landlock::cap_allowed(linux_object::process::CAP_SYS_ADMIN)
        {
            return Err(LxError::EPERM);
        }
        // `unshare_fs` and `unshare_fd`: what another process shares, the
        // caller now has to itself. A mount namespace or a user namespace of
        // its own takes a filesystem context of its own with it.
        // The descriptors first: the copy is the step that can fail
        // (`EMFILE` past `fs.nr_open`), and then nothing else is changed.
        if flags & CloneFlags::FILES.bits() != 0 {
            lp.unshare_files()?;
        }
        let fs_bits = CloneFlags::FS | CloneFlags::NEWNS | CloneFlags::NEWUSER;
        if flags & fs_bits.bits() != 0 {
            lp.leave_fs_group();
        }
        if let Some(ns) = user_ns {
            lp.enter_user_ns(ns);
        }
        if new_ns {
            lp.unshare_mnt_ns()?;
        }
        if new_pid {
            lp.unshare_pid_ns()?;
        }
        if undo {
            // Out of the old namespace's sets, before leaving it.
            self.linux_process().semaphores_unshare();
        }
        if new_uts || new_ipc || new_cgroup || new_net || new_time {
            let thread: &Thread = self.thread;
            let now = linux_object::process::thread_nsproxy(thread).unwrap_or_else(|| lp.nsproxy());
            let mut copy = now.copied((new_uts, new_ipc, new_cgroup, new_net), &lp.user_ns());
            // `unshare(CLONE_NEWTIME)` moves its children, not the caller.
            if new_time {
                copy = copy.with_new_time_for_children(&lp.user_ns());
            }
            if sharing.threads {
                thread.lock_linux().nsproxy = Some(copy);
            } else {
                thread.lock_linux().nsproxy = None;
                lp.set_nsproxy(copy);
            }
        }
        Ok(0)
    }
}

#[cfg(test)]
mod tests;
