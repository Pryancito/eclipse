//! The run loop's `rseq` steps: before a signal handler is entered
//! (`rseq_signal_deliver`) and before every return to user mode
//! (`rseq_handle_notify_resume`).

use super::*;

/// `rseq_signal_deliver`, where Linux has it: in `handle_signal`, for a
/// signal a handler is about to take, and for no other. A signal taken with
/// its default action or ignored builds no frame, so there is no critical
/// section for it to end and nothing in the `struct rseq` to look at.
///
/// That is also what lets a process die of a default `SIGSEGV` whose
/// `struct rseq` is gone. stress-ng's `vm-segv` child unmaps its whole
/// address space, glibc's registration in its TLS with it: the return to
/// user mode faults, and the `SIGSEGV` it gets was taken here, the area
/// failed to read, `force_sigsegv` queued a fresh `SIGSEGV`, the next pass
/// took that one here again -- for ever, one CPU spinning on a process that
/// never died and a parent waiting on it. The default action now kills it
/// as it does on Linux, `rseq` untouched.
///
/// When the area cannot be read while `SIGSEGV` itself is being delivered to
/// its handler, the death is `force_sigsegv`'s fatal one
/// (`force_fatal_sig`): the handler goes back to its default first, so the
/// `SIGSEGV` the next pass takes is not delivered by this path again.
pub(super) fn rseq_on_delivery(
    thread: &CurrentThread,
    ctx: &mut UserContext,
    signal: Signal,
) -> bool {
    let handler = thread.proc().linux().signal_action(signal).handler;
    if handler == SIG_DFL || handler == SIG_IGN {
        return true;
    }
    if let Some(ext) = thread.inner().linux_ext() {
        ext.rseq_kick();
    }
    rseq_resume_or(thread, ctx, signal == Signal::SIGSEGV)
}

/// What a thread with an `rseq` registration needs before it resumes at
/// `ctx` (see [`linux_syscall::rseq_before_user`]): `false` when it gets
/// `SIGSEGV` for a broken registration or critical section instead
/// (`force_sigsegv`), which the next pass of the run loop delivers.
pub(super) fn rseq_resume(thread: &CurrentThread, ctx: &mut UserContext) -> bool {
    rseq_resume_or(thread, ctx, false)
}

/// [`rseq_resume`], with the `SIGSEGV` it forces made fatal when `fatal`.
fn rseq_resume_or(thread: &CurrentThread, ctx: &mut UserContext, fatal: bool) -> bool {
    let ip = ctx.get_field(UserContextField::InstrPointer);
    match linux_syscall::rseq_before_user(thread, ip) {
        linux_syscall::RseqResume::Continue => true,
        linux_syscall::RseqResume::At(to) => {
            ctx.set_field(UserContextField::InstrPointer, to);
            true
        }
        linux_syscall::RseqResume::Segv => {
            // Not going out: the ports armed for this trip are not used.
            kernel_hal::ioport::disarm();
            if fatal {
                let lp = thread.proc().linux();
                let mut action = lp.signal_action(Signal::SIGSEGV);
                action.handler = SIG_DFL;
                lp.set_signal_action(Signal::SIGSEGV, action);
            }
            force_fault_signal(
                thread,
                Signal::SIGSEGV,
                SigInfo::from_kernel(Signal::SIGSEGV),
            );
            false
        }
    }
}
