//! Syscall User Dispatch (`PR_SET_SYSCALL_USER_DISPATCH`): a thread asks
//! that its system calls made from outside one range of addresses come
//! back to it as a `SIGSYS` instead of being made, while a byte of its own
//! memory (the selector) says `ALLOW` -- let them through -- or `BLOCK`.
//! Wine and other compatibility layers run foreign code that makes system
//! calls with the `syscall` instruction directly; this is how they catch
//! those without a `seccomp` filter or a tracer.
//!
//! What is here is the state and its rules, which do not depend on where
//! a call came from: `kernel/entry/syscall_user_dispatch.c`. The thread's
//! state is [`LinuxThread::sud`](crate::thread::LinuxThread::sud); the
//! entry of every system call asks it, in the loader, before the tracer's
//! entry stop and before seccomp, which is where Linux asks too
//! (`syscall_trace_enter`).

use crate::error::LxError;

/// `PR_SYS_DISPATCH_OFF`.
pub const PR_SYS_DISPATCH_OFF: u64 = 0;
/// `PR_SYS_DISPATCH_EXCLUSIVE_ON` (formerly `PR_SYS_DISPATCH_ON`): calls
/// made from inside the range are let through.
pub const PR_SYS_DISPATCH_EXCLUSIVE_ON: u64 = 1;
/// `PR_SYS_DISPATCH_INCLUSIVE_ON`: only calls made from inside the range
/// are dispatched.
pub const PR_SYS_DISPATCH_INCLUSIVE_ON: u64 = 2;
/// The selector's `SYSCALL_DISPATCH_FILTER_ALLOW`.
pub const FILTER_ALLOW: u8 = 0;
/// The selector's `SYSCALL_DISPATCH_FILTER_BLOCK`.
pub const FILTER_BLOCK: u8 = 1;

/// A thread's dispatch, when it has one. The range is kept as Linux keeps
/// it, so `PTRACE_GET_SYSCALL_USER_DISPATCH_CONFIG` reads back the same
/// numbers: an inclusive range is stored inverted (`offset + len`,
/// `-len`), which the wrapping test in [`Sud::lets_through`] reads as
/// "everywhere but there".
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sud {
    /// Start of the range calls are let through from.
    pub offset: usize,
    /// Its length, wrapping.
    pub len: usize,
    /// The address of the selector byte, 0 for none (always dispatch).
    pub selector: usize,
}

impl Sud {
    /// `task_set_syscall_user_dispatch`'s checks, in its order: what a
    /// thread is to have after asking for `mode` (`None`: no dispatch).
    /// `selector_ok` is `access_ok`, for a selector only.
    pub fn configure(
        mode: u64,
        offset: usize,
        len: usize,
        selector: usize,
        selector_ok: impl FnOnce(usize) -> bool,
    ) -> Result<Option<Sud>, LxError> {
        let (offset, len) = match mode {
            PR_SYS_DISPATCH_OFF => {
                if offset != 0 || len != 0 || selector != 0 {
                    return Err(LxError::EINVAL);
                }
                return Ok(None);
            }
            PR_SYS_DISPATCH_EXCLUSIVE_ON => {
                // Only against overflow and a 0-sized range that starts
                // somewhere: a range that starts at 0 may be empty.
                if offset != 0 && offset.wrapping_add(len) <= offset {
                    return Err(LxError::EINVAL);
                }
                (offset, len)
            }
            PR_SYS_DISPATCH_INCLUSIVE_ON => {
                if len == 0 || offset.wrapping_add(len) <= offset {
                    return Err(LxError::EINVAL);
                }
                (offset + len, len.wrapping_neg())
            }
            _ => return Err(LxError::EINVAL),
        };
        if selector != 0 && !selector_ok(selector) {
            return Err(LxError::EFAULT);
        }
        Ok(Some(Sud {
            offset,
            len,
            selector,
        }))
    }

    /// Whether a call made from `ip` (the address past the instruction, as
    /// `instruction_pointer(regs)` is at the entry) is made directly,
    /// whatever the selector says.
    #[inline]
    pub fn lets_through(&self, ip: usize) -> bool {
        ip.wrapping_sub(self.offset) < self.len
    }
}

/// What the selector byte says of a call from outside the range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Selector {
    /// `ALLOW`: made.
    Allow,
    /// `BLOCK`: dispatched, a `SIGSYS` the thread may handle.
    Block,
    /// Anything else: the process is killed by a `SIGSYS` nobody catches.
    Bad,
}

impl Selector {
    /// The byte read as Linux reads it.
    pub fn of(byte: u8) -> Self {
        match byte {
            FILTER_ALLOW => Selector::Allow,
            FILTER_BLOCK => Selector::Block,
            _ => Selector::Bad,
        }
    }
}

/// `struct ptrace_sud_config`, what
/// `PTRACE_{GET,SET}_SYSCALL_USER_DISPATCH_CONFIG` copy.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PtraceSudConfig {
    /// `PR_SYS_DISPATCH_*`.
    pub mode: u64,
    /// The selector's address.
    pub selector: u64,
    /// The range, as stored.
    pub offset: u64,
    /// See `offset`.
    pub len: u64,
}

impl PtraceSudConfig {
    /// What `syscall_user_dispatch_get_config` reports of `sud`: on is
    /// `PR_SYS_DISPATCH_ON` (1) whichever way it was asked for.
    pub fn of(sud: Option<Sud>) -> Self {
        match sud {
            None => PtraceSudConfig::default(),
            Some(s) => PtraceSudConfig {
                mode: PR_SYS_DISPATCH_EXCLUSIVE_ON,
                selector: s.selector as u64,
                offset: s.offset as u64,
                len: s.len as u64,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(mode: u64, off: usize, len: usize, sel: usize) -> Result<Option<Sud>, LxError> {
        Sud::configure(mode, off, len, sel, |a| a < (1 << 47))
    }

    /// `sud_test.c`'s `bad_prctl_param`, case by case.
    #[test]
    fn bad_prctl_param() {
        let sel = 0x1000;
        assert_eq!(set(u64::MAX, 0, 0, sel), Err(LxError::EINVAL));
        assert_eq!(set(0, 1, 0, 0), Err(LxError::EINVAL));
        assert_eq!(set(0, 0, 0xff, 0), Err(LxError::EINVAL));
        assert_eq!(set(0, 0, 0, sel), Err(LxError::EINVAL));
        assert_eq!(set(0, 0, 0, 0), Ok(None));
        assert_eq!(set(1, 1, 0, sel), Err(LxError::EINVAL));
        assert_eq!(set(1, usize::MAX, 0, sel), Err(LxError::EINVAL));
        assert_eq!(set(1, 0, 1, usize::MAX), Err(LxError::EFAULT));
        assert_eq!(set(1, 1, usize::MAX, sel), Err(LxError::EINVAL));
        assert_eq!(set(1, usize::MAX, 1, sel), Err(LxError::EINVAL));
        assert_eq!(set(2, 1, 0, 0), Err(LxError::EINVAL));
        assert_eq!(set(2, usize::MAX, 2, 0), Err(LxError::EINVAL));
        assert!(set(2, 2, 3, 0).unwrap().is_some());
        assert_eq!(set(2, 2, 3, usize::MAX), Err(LxError::EFAULT));
        // The whole address space let through.
        assert!(set(1, 0, usize::MAX, sel).unwrap().is_some());
    }

    /// `sud_test.c`'s `dispatch_range`, around a call whose address past
    /// the instruction is `at`.
    #[test]
    fn ranges() {
        let at = 0x7f00_0000_1234usize;
        let through = |mode, off, len| set(mode, off, len, 0).unwrap().unwrap().lets_through(at);
        assert!(!through(1, 0, 0));
        assert!(through(1, at, 1));
        assert!(through(1, at - 100, 200));
        assert!(!through(1, at + 1, 100));
        assert!(!through(1, at - 100, 100));
        assert!(!through(2, at, 1));
        assert!(through(2, at - 1, 1));
        assert!(through(2, at + 1, 1));
    }

    #[test]
    fn selector_and_config() {
        assert_eq!(Selector::of(0), Selector::Allow);
        assert_eq!(Selector::of(1), Selector::Block);
        assert_eq!(Selector::of(0xff), Selector::Bad);
        assert_eq!(PtraceSudConfig::of(None), PtraceSudConfig::default());
        let s = set(1, 0x40_0000, 0x1000, 0).unwrap();
        assert_eq!(
            PtraceSudConfig::of(s),
            PtraceSudConfig {
                mode: 1,
                selector: 0,
                offset: 0x40_0000,
                len: 0x1000
            }
        );
        assert_eq!(core::mem::size_of::<PtraceSudConfig>(), 32);
    }
}
