//! The legacy vsyscall page of x86_64 (`0xffffffffff600000`), as Linux's
//! default `vsyscall=xonly` keeps it: listed in `/proc/<pid>/maps`, not
//! readable, and a call to one of its three entries -- `gettimeofday` at
//! `+0x000`, `time` at `+0x400`, `getcpu` at `+0x800` -- traps and is made
//! by the kernel (`emulate_vsyscall`), which then returns to the caller as
//! the entry's `ret` would have.
//!
//! The address is in the kernel's half, so a user fetch from it faults:
//! [`is_call`] tells that fault from any other, and [`emulate`] answers it.
//! Old static binaries (Go <= 1.2, old glibc) still call it.

use super::*;
use kernel_hal::user::UserInPtr;

use linux_object::vsyscall::{entry_syscall, VSYSCALL_PAGE};

/// Whether a fault at `vaddr` is a call into the vsyscall page: an
/// instruction fetch at the faulting address, from a 64-bit Linux process.
pub(super) fn is_call(thread: &CurrentThread, ctx: &UserContext, vaddr: usize) -> bool {
    vaddr & !0xfff == VSYSCALL_PAGE
        && ctx.general().rip == vaddr
        && !ctx.is_compat32()
        && thread.proc().linux().abi() == Abi::Linux
}

/// A `SIGSEGV` at `addr` (`force_sig(SIGSEGV)` in `emulate_vsyscall`).
fn segv(thread: &CurrentThread, addr: usize) {
    force_fault_signal(
        thread,
        Signal::SIGSEGV,
        SigInfo::fault(Signal::SIGSEGV, SignalCode::SEGV_MAPERR, addr),
    );
}

/// Make the call the thread jumped into the page for, at `addr`, with its
/// context `ctx`. Like Linux: an address that is no entry, or a stack with
/// no return address on it, is a `SIGSEGV`; seccomp sees the call as the
/// syscall it is, at `addr`; a bad pointer given to it (`EFAULT`) is a
/// `SIGSEGV` too, and otherwise the result goes in `rax` and the thread
/// goes on at its caller.
pub(super) async fn emulate(
    thread: &CurrentThread,
    mut ctx: Box<UserContext>,
    addr: usize,
) -> ZxResult<Option<Interrupted>> {
    let rsp = ctx.general().rsp;
    let caller = UserInPtr::<usize>::from(rsp).read().ok();
    let (Some(num), Some(caller)) = (entry_syscall(addr), caller) else {
        thread.put_context(ctx);
        segv(thread, addr);
        return Ok(None);
    };
    let args = {
        let g = ctx.general();
        [g.rdi, g.rsi, g.rdx, 0, 0, 0]
    };
    // What seccomp's `SIGSYS` handler finds: the number in `rax`, the
    // address of the entry as the call's.
    ctx.general_mut().rax = num;
    thread.put_context(ctx);
    if thread
        .linux_ext()
        .is_some_and(LinuxThreadExt::seccomp_is_on)
        && seccomp_refuses(thread, num, &args, addr).await?
    {
        // A vsyscall cut short by a signal is not made again: `EINTR`.
        if let Some(ext) = thread.linux_ext() {
            ext.take_seccomp_cut();
        }
        // An errno (or `SECCOMP_RET_TRACE` with nobody to ask) is the
        // call's answer, returned to the caller; a trap or a kill left the
        // number where it was and the thread at the entry.
        let answered = thread.with_context(|ctx| ctx.general().rax != num)?;
        if answered {
            thread.with_context(|ctx| ret_to(ctx, caller))?;
        }
        return Ok(None);
    }
    let mut syscall = linux_syscall::Syscall {
        thread,
        thread_fn,
        syscall_entry: kernel_hal::context::syscall_entry as *const () as usize,
    };
    let ret = run_with_irq_enable! {
        syscall.syscall(num as u32, args).await as usize
    };
    let efault = -(linux_object::error::LxError::EFAULT as isize) as usize;
    if ret == efault {
        segv(thread, addr);
        return Ok(None);
    }
    thread.with_context(|ctx| {
        ctx.general_mut().rax = ret;
        ret_to(ctx, caller);
    })?;
    Ok(None)
}

/// The entry's `ret`: back at `caller`, popped off the stack.
fn ret_to(ctx: &mut UserContext, caller: usize) {
    ctx.general_mut().rip = caller;
    ctx.general_mut().rsp += 8;
}
