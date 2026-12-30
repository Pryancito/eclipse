//! Where a system call meets the thread's Syscall User Dispatch
//! (`syscall_user_dispatch`): before the tracer's entry stop and before
//! seccomp, as in Linux's `syscall_trace_enter`, because a dispatched call
//! is not a call of this kernel's ABI at all, and nobody else is shown it
//! -- not the tracer's entry stop, not its exit stop, not seccomp.

use super::*;
use kernel_hal::user::UserInPtr;
use linux_object::sud::Selector;

/// Whether the call numbered `num`, made from `ip` (the address past the
/// instruction), is sent back to the thread instead of being made: then
/// its `SIGSYS` is queued, or the process is dead, and the context is as
/// it went in -- `syscall_rollback`, which here is nothing to undo, since
/// nothing has written the result yet.
///
/// Out of line: no thread without a dispatch comes here.
#[cold]
#[inline(never)]
pub(super) fn sud_dispatches(thread: &CurrentThread, num: usize, ip: usize) -> bool {
    let Some(sud) = thread.lock_linux().sud() else {
        return false;
    };
    if sud.lets_through(ip) {
        return false;
    }
    if sud.selector != 0 {
        let byte = run_with_irq_enable! {
            UserInPtr::<u8>::from(sud.selector).read()
        };
        match byte.map(Selector::of) {
            Ok(Selector::Allow) => return false,
            Ok(Selector::Block) => {}
            // `force_exit_sig`: SIGSEGV for a selector it cannot read,
            // SIGSYS for one it cannot make sense of, neither of them a
            // signal the thread gets to see.
            Err(_) => return sud_kill(thread, Signal::SIGSEGV, num, ip),
            Ok(Selector::Bad) => return sud_kill(thread, Signal::SIGSYS, num, ip),
        }
    }
    let abi = thread.proc().linux().abi();
    let arch = if abi.is_32bit() {
        linux_object::seccomp::ARCH_I386
    } else {
        linux_object::seccomp::ARCH_NATIVE
    };
    let info = SigInfo::user_dispatch(ip, num as i32, arch);
    force_fault_signal(thread, Signal::SIGSYS, info);
    true
}

/// The process killed by `signal` with no handler run, whatever it has
/// installed or blocked (`force_exit_sig`).
fn sud_kill(thread: &CurrentThread, signal: Signal, num: usize, ip: usize) -> bool {
    error!(
        "[sud] pid={} ({}) tid={} syscall {} at pc={:#x}: bad selector, killed by {:?}",
        thread.proc().id(),
        thread.proc().name(),
        thread.id(),
        num,
        ip,
        signal,
    );
    let exit_code = undeliverable_fault_exit_code(signal);
    thread.proc().exit(exit_code);
    thread.exit_linux(exit_code as i32);
    true
}
