//! `seccomp(2)`, and `prctl(PR_SET_SECCOMP)`, the older way in. What a mode
//! does with a call is [`linux_object::seccomp`]'s.

use super::*;
use linux_object::kmem::Charge;
use linux_object::process::CAP_SYS_ADMIN;
use linux_object::seccomp::notify::{Listener, Notifier, DATA_SIZE, NOTIF_SIZE, RESP_SIZE};
use linux_object::seccomp::{self, Filter, Insn, Seccomp, MODE_FILTER, MODE_STRICT};
use linux_object::thread::ThreadExt;

/// `SECCOMP_SET_MODE_STRICT`.
const SET_MODE_STRICT: usize = 0;
/// `SECCOMP_SET_MODE_FILTER`.
const SET_MODE_FILTER: usize = 1;
/// `SECCOMP_GET_ACTION_AVAIL`.
const GET_ACTION_AVAIL: usize = 2;
/// `SECCOMP_GET_NOTIF_SIZES`.
const GET_NOTIF_SIZES: usize = 3;

/// `SECCOMP_FILTER_FLAG_TSYNC`: put every thread of the process in it.
const FLAG_TSYNC: usize = 1 << 0;
/// `SECCOMP_FILTER_FLAG_LOG`: write down what the filter refuses. Everything
/// it kills for is written down already, so there is nothing to turn on.
const FLAG_LOG: usize = 1 << 1;
/// `SECCOMP_FILTER_FLAG_SPEC_ALLOW`: leave speculation on. It is.
const FLAG_SPEC_ALLOW: usize = 1 << 2;
/// `SECCOMP_FILTER_FLAG_NEW_LISTENER`: answer a listener descriptor, which
/// hears of every call the filter answers `SECCOMP_RET_USER_NOTIF`.
const FLAG_NEW_LISTENER: usize = 1 << 3;
/// `SECCOMP_FILTER_FLAG_TSYNC_ESRCH`: when a thread cannot be synced, answer
/// `ESRCH` and not its tid.
const FLAG_TSYNC_ESRCH: usize = 1 << 4;
/// `SECCOMP_FILTER_FLAG_WAIT_KILLABLE_RECV`: once the supervisor has read a
/// notification, only a kill ends the wait for its answer.
const FLAG_WAIT_KILLABLE_RECV: usize = 1 << 5;
/// `SECCOMP_FILTER_FLAG_RESTART_BEFORE_RECV`: a call a signal cuts short
/// before the supervisor read it is made again after any handler.
const FLAG_RESTART_BEFORE_RECV: usize = 1 << 6;
/// The flags this kernel has.
const FLAGS: usize = FLAG_TSYNC
    | FLAG_LOG
    | FLAG_SPEC_ALLOW
    | FLAG_NEW_LISTENER
    | FLAG_TSYNC_ESRCH
    | FLAG_WAIT_KILLABLE_RECV
    | FLAG_RESTART_BEFORE_RECV;

// The instructions are read as 8-byte chunks.
const _: () = assert!(size_of::<Insn>() == 8);

impl Syscall<'_> {
    /// `seccomp(2)`.
    pub fn sys_seccomp(&self, operation: usize, flags: usize, uargs: usize) -> SysResult {
        // Both are `unsigned int`.
        let (operation, flags) = (operation as u32 as usize, flags as u32 as usize);
        debug!(
            "seccomp: op={} flags={:#x} args={:#x}",
            operation, flags, uargs
        );
        match operation {
            SET_MODE_STRICT if flags == 0 && uargs == 0 => self.seccomp_strict(),
            SET_MODE_FILTER => self.seccomp_filter(flags, uargs),
            GET_ACTION_AVAIL if flags == 0 => {
                let action = UserInPtr::<u32>::from(uargs).read_unaligned()?;
                if seccomp::action_available(action) {
                    Ok(0)
                } else {
                    Err(LxError::EOPNOTSUPP)
                }
            }
            // `struct seccomp_notif_sizes`: three `__u16`.
            GET_NOTIF_SIZES if flags == 0 => {
                let sizes = [NOTIF_SIZE as u16, RESP_SIZE as u16, DATA_SIZE as u16];
                UserOutPtr::<[u16; 3]>::from(uargs).write(sizes)?;
                Ok(0)
            }
            _ => Err(LxError::EINVAL),
        }
    }

    /// `prctl(PR_SET_SECCOMP, mode, prog)`: what `seccomp(2)` does, with no
    /// flags. `prog` is not looked at in strict mode.
    pub(super) fn prctl_set_seccomp(&self, mode: usize, prog: usize) -> SysResult {
        match mode {
            MODE_STRICT => self.seccomp_strict(),
            MODE_FILTER => self.seccomp_filter(0, prog),
            _ => Err(LxError::EINVAL),
        }
    }

    fn seccomp_strict(&self) -> SysResult {
        let _sync = self.linux_process().seccomp_sync();
        let mut thread = self.thread.lock_linux();
        if !thread.seccomp().may_enter_strict() {
            return Err(LxError::EINVAL);
        }
        thread.set_seccomp(Seccomp::Strict);
        Ok(0)
    }

    fn seccomp_filter(&self, flags: usize, uargs: usize) -> SysResult {
        if flags & !FLAGS != 0 {
            return Err(LxError::EINVAL);
        }
        // A listener's fd and a sibling's tid would both be a positive
        // answer: together only with `TSYNC_ESRCH`, which answers no tid.
        if flags & FLAG_TSYNC != 0
            && flags & FLAG_NEW_LISTENER != 0
            && flags & FLAG_TSYNC_ESRCH == 0
        {
            return Err(LxError::EINVAL);
        }
        // How to wait for a listener, without one.
        if flags & (FLAG_WAIT_KILLABLE_RECV | FLAG_RESTART_BEFORE_RECV) != 0
            && flags & FLAG_NEW_LISTENER == 0
        {
            return Err(LxError::EINVAL);
        }
        let proc = self.linux_process();
        let (len, at) = self.read_sock_fprog(uargs)?;
        if len == 0 || len > seccomp::MAX_INSNS {
            return Err(LxError::EINVAL);
        }
        // A filter outlives `execve`: put on a setuid program by whoever
        // runs it, it could answer "done" to the `setuid` that was to drop
        // root. So either the exec can raise nothing, or it is the
        // administrator who asks.
        // In its own user namespace (`ns_capable(current_user_ns())`): a
        // process that made one for itself may.
        if !proc.no_new_privs() && !proc.credentials().own_capable(CAP_SYS_ADMIN) {
            return Err(LxError::EACCES);
        }
        let bytes = len * size_of::<Insn>();
        let charge = Charge::try_new(bytes + size_of::<Filter>())?;
        // As bytes: `copy_from_user` asks no alignment of the caller.
        let raw = UserInPtr::<u8>::from(at).read_array(bytes)?;
        let mut prog = alloc::vec::Vec::new();
        prog.try_reserve_exact(len).map_err(|_| LxError::ENOMEM)?;
        prog.extend(raw.as_chunks::<8>().0.iter().map(Insn::from_bytes));

        let _sync = proc.seccomp_sync();
        let mine = self.thread.lock_linux().seccomp().clone();
        let siblings = if flags & FLAG_TSYNC != 0 {
            let mut threads = self.zircon_process().threads();
            // Not the caller, and not a thread on its way out (a leader
            // that called `pthread_exit` stays listed): Linux's
            // `seccomp_can_sync_threads` skips `PF_EXITING` threads.
            threads.retain(|t| {
                use zircon_object::task::ThreadState::{Dead, Dying};
                t.id() != self.thread.id()
                    && !matches!(t.state(), Dying | Dead)
                    && !t.try_lock_linux().is_some_and(|l| l.exiting)
            });
            threads
        } else {
            Default::default()
        };
        // The descriptor is made sure of first, as Linux reserves it before
        // it installs anything: a filter must not go on with no listener
        // for it.
        let notifier = if flags & FLAG_NEW_LISTENER != 0 {
            if !proc.can_add_file() {
                return Err(LxError::EMFILE);
            }
            Some(Notifier::new(
                flags & FLAG_WAIT_KILLABLE_RECV != 0,
                flags & FLAG_RESTART_BEFORE_RECV != 0,
            ))
        } else {
            None
        };
        let filter = Filter::with_options(
            prog,
            mine.filter_to_extend()?,
            charge,
            notifier.clone(),
            flags & FLAG_LOG != 0,
        )?;
        // All or none: one thread with a filter this one does not have, and
        // nobody changes.
        for t in &siblings {
            let stays = t
                .try_lock_linux()
                .is_some_and(|t| !t.seccomp().may_be_replaced_by(&mine));
            if stays {
                return if flags & FLAG_TSYNC_ESRCH != 0 {
                    Err(LxError::ESRCH)
                } else {
                    Ok(proc.pid_vnr(t.id()))
                };
            }
        }
        let to = Seccomp::Filter(filter);
        if !siblings.is_empty() && proc.no_new_privs() {
            proc.tsync_no_new_privs();
        }
        for t in &siblings {
            if let Some(mut t) = t.try_lock_linux() {
                t.set_seccomp(to.clone());
            }
        }
        self.thread.lock_linux().set_seccomp(to);
        match notifier {
            // Close-on-exec, as `seccomp_set_mode_filter` makes it.
            Some(n) => Ok(proc.add_file_cloexec(Listener::new(n), true)?.into()),
            None => Ok(0),
        }
    }

    /// `struct sock_fprog`: how many instructions, and where. A 32-bit
    /// process's has its pointer at byte 4, a native one's at byte 8; the
    /// instructions are the same at both widths.
    fn read_sock_fprog(&self, uargs: usize) -> LxResult<(usize, usize)> {
        if self.linux_process().abi().is_32bit() {
            let [len, at] = UserInPtr::<[u32; 2]>::from(uargs).read_unaligned()?;
            Ok((len as u16 as usize, at as usize))
        } else {
            let [len, at] = UserInPtr::<[u64; 2]>::from(uargs).read_unaligned()?;
            Ok((len as u16 as usize, at as usize))
        }
    }
}

mod notify;

#[cfg(test)]
mod tests;
