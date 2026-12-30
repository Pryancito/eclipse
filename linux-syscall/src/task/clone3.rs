//! `clone3(2)`'s argument block, read into what `clone_with` takes.

use super::*;

/// Pulled out of [`Syscall::sys_clone3`] because it is the whole of what
/// `clone3` does differently, and because until this batch **none of it ran**:
/// the dispatch table carried `Sys::CLONE3 => Err(LxError::ENOSYS)` above the
/// arm that called the implementation, with `#[allow(unreachable_patterns)]`
/// on the live arm to keep the build quiet under `deny(warnings)`. The stub
/// answered every `clone3`, and the implementation below it was decoration.
///
/// Which mattered, because it carried a way for any process to take the kernel
/// down: the child's stack pointer is `stack + stack_size`, both read straight
/// out of userspace, and a plain `+` on a debug build panics on overflow.
/// `clone3` with `stack = u64::MAX` and `stack_size = 1` was a kernel panic
/// waiting for the day someone deleted the stub.
pub(crate) fn clone3_to_clone(words: [u64; 8]) -> LxResult<Clone3Args> {
    let [flags, pidfd, child_tid, parent_tid, exit_signal, stack, stack_size, tls] = words;
    // The exit signal lives in its own field; flags carrying low-byte bits
    // is invalid here, as is an out-of-range signal number.
    if flags & 0x7f != 0 || exit_signal > 64 {
        return Err(LxError::EINVAL);
    }
    // `CLONE_NEWTIME` is a `clone3` flag (its bit is the signal byte's to a
    // legacy `clone`); 1 << 40 is no `clone3` flag of Linux's.
    if flags & CloneFlags::NEWTIME.bits() as u64 != 0 {
        return Err(LxError::EINVAL);
    }
    let flags = if flags & 0x80 != 0 {
        (flags & !0x80) | CloneFlags::NEWTIME.bits() as u64
    } else {
        flags
    };
    // Linux's `clone3_stack_valid`: both zero, or neither.
    if (stack == 0) != (stack_size == 0) {
        return Err(LxError::EINVAL);
    }
    // ... and `access_ok(stack, stack_size)`: the whole range must lie in
    // the user half. A pair that only avoids overflowing `u64` (a stack
    // ending at 2^64 - 1) is still EINVAL on Linux, and taking it would hand
    // the child a stack pointer that faults on its first push.
    let newsp = if stack != 0 {
        let top = USER_ASPACE_BASE + USER_ASPACE_SIZE;
        match stack.checked_add(stack_size) {
            Some(end) if end <= top => end,
            _ => return Err(LxError::EINVAL),
        }
    } else {
        0
    };
    // Unknown flag bits (CLONE_INTO_CGROUP = 1<<33, …)
    // must be EINVAL so callers like glibc/`posix_spawn` fall back and do
    // the work in userspace. `from_bits_truncate` used to drop them and
    // answer success — a silent lie that left signal handlers uncleared.
    // Checked on the `u64` before the `usize` cast so a high bit cannot
    // vanish on a narrow pointer width.
    if flags & !(CloneFlags::all().bits() as u64) != 0 {
        return Err(LxError::EINVAL);
    }
    let clone_flags = CloneFlags::from_bits_truncate(flags as usize);
    // `clone3_args_valid()` (kernel/fork.c):
    //     if ((kargs->flags & (CLONE_THREAD | CLONE_PARENT)) &&
    //         kargs->exit_signal)
    //             return false;
    // A thread never signals anyone when it exits, and a CLONE_PARENT child
    // inherits its parent's exit signal, so naming one is a caller error
    // that clone3 reports -- unlike legacy clone, which drops it silently.
    if clone_flags.intersects(CloneFlags::THREAD | CloneFlags::PARENT) && exit_signal != 0 {
        return Err(LxError::EINVAL);
    }
    // Legacy clone reports the pidfd through the parent_tid slot; clone3
    // gives it a field of its own, so both can be asked for -- only not at
    // one word, where one would land on the other (`kernel_clone`).
    if clone_flags.contains(CloneFlags::PIDFD | CloneFlags::PARENT_SETTID) && pidfd == parent_tid {
        return Err(LxError::EINVAL);
    }
    Ok(Clone3Args {
        flags: flags as usize | exit_signal as usize,
        newsp: newsp as usize,
        parent_tid: parent_tid as usize,
        pidfd: pidfd as usize,
        tls: tls as usize,
        child_tid: child_tid as usize,
    })
}
