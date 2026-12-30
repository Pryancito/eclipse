//! `prctl(PR_SET_SYSCALL_USER_DISPATCH)` and the tracer's
//! `PTRACE_{GET,SET}_SYSCALL_USER_DISPATCH_CONFIG`. What a dispatch is and
//! its rules are [`linux_object::sud`]'s; the entry of a system call that
//! asks it is the loader's.

use super::*;
use linux_object::sud::{PtraceSudConfig, Sud};
use linux_object::thread::ThreadExt;
use zircon_object::task::Thread;

/// `PR_SET_SYSCALL_USER_DISPATCH`.
pub(super) const PR_SET_SYSCALL_USER_DISPATCH: i32 = 59;

/// `PTRACE_SET_SYSCALL_USER_DISPATCH_CONFIG`.
pub(crate) const PTRACE_SET_CONFIG: usize = 0x4210;
/// `PTRACE_GET_SYSCALL_USER_DISPATCH_CONFIG`.
pub(crate) const PTRACE_GET_CONFIG: usize = 0x4211;

/// `access_ok` of the selector byte: in the user half, mapped or not --
/// whether it can be read is found out at the call, where a selector that
/// cannot be is a `SIGSEGV`.
fn selector_ok(at: usize) -> bool {
    kernel_hal::user::in_user_half(at, 1)
}

/// `task_set_syscall_user_dispatch` on `thread`.
fn set(thread: &Thread, mode: u64, offset: usize, len: usize, selector: usize) -> SysResult {
    let sud = Sud::configure(mode, offset, len, selector, selector_ok)?;
    thread.lock_linux().set_sud(sud);
    Ok(0)
}

impl Syscall<'_> {
    /// `prctl(PR_SET_SYSCALL_USER_DISPATCH, mode, offset, len, selector)`,
    /// on the calling thread alone.
    pub(super) fn prctl_sud(
        &self,
        mode: usize,
        offset: usize,
        len: usize,
        sel: usize,
    ) -> SysResult {
        set(self.thread, mode as u64, offset, len, sel)
    }
}

/// `PTRACE_GET_SYSCALL_USER_DISPATCH_CONFIG`: `size` (in `addr`) must be
/// that of the structure, written to `data`.
pub(super) fn ptrace_get_config(thread: &Thread, size: usize, data: usize) -> SysResult {
    if size != core::mem::size_of::<PtraceSudConfig>() {
        return Err(LxError::EINVAL);
    }
    let cfg = PtraceSudConfig::of(thread.lock_linux().sud());
    UserOutPtr::<PtraceSudConfig>::from(data).write(cfg)?;
    Ok(0)
}

/// `PTRACE_SET_SYSCALL_USER_DISPATCH_CONFIG`: the same structure read from
/// `data`, and the tracee given what `prctl` would have given it.
pub(super) fn ptrace_set_config(thread: &Thread, size: usize, data: usize) -> SysResult {
    if size != core::mem::size_of::<PtraceSudConfig>() {
        return Err(LxError::EINVAL);
    }
    let cfg = UserInPtr::<PtraceSudConfig>::from(data).read()?;
    set(
        thread,
        cfg.mode,
        cfg.offset as usize,
        cfg.len as usize,
        cfg.selector as usize,
    )
}
