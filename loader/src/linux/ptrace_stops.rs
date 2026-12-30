//! Where a traced thread stops (`ptrace(2)`), on its way through
//! [`super::run_user`] and [`super::handle_user_trap`]: before a signal is
//! delivered, at the entry and the exit of a system call, after a single
//! step, at the events its tracer asked for (`fork`, `exec`, `exit`...).
//!
//! Every hook is one relaxed load when nothing on the machine is traced
//! ([`ptrace::any_traced`]).
//!
//! In a stop the registers are on the thread (`put_context`), where the
//! tracer reads and writes them; the hooks that run with the context in
//! hand park it first and take it back after.
//!
//! The system-call stops are each architecture's in what the tracer finds
//! in the registers: see [`show_enosys`], [`args_after_stop`] and
//! [`StopMark`].

use super::*;
use core::convert::TryFrom;
use linux_object::process::ptrace::{self, event, opt, Resume, StopKind, Tracee};

/// `ENOSYS`, the `rax` (`a0`) a tracer sees at a syscall-entry stop.
#[cfg(not(target_arch = "aarch64"))]
const ENOSYS: isize = 38;

/// `PTRACE_EVENTMSG_SYSCALL_ENTRY` and `_EXIT`: what `PTRACE_GETEVENTMSG`
/// says at a syscall stop (`ptrace_report_syscall`).
const EVENTMSG_SYSCALL_ENTRY: u64 = 1;
const EVENTMSG_SYSCALL_EXIT: u64 = 2;

/// `TRAP_BRKPT` and `TRAP_TRACE`, the `si_code` of a breakpoint and of a
/// single step.
const TRAP_BRKPT: SignalCode = SignalCode(1);
const TRAP_TRACE: SignalCode = SignalCode(2);

/// The numbers the hooks care about: x86_64's, and the generic table of
/// aarch64 and riscv64.
#[cfg(target_arch = "x86_64")]
mod nr {
    pub const EXECVE: usize = 59;
    pub const EXIT: usize = 60;
    pub const EXIT_GROUP: usize = 231;
    pub const EXECVEAT: usize = 322;
}
#[cfg(not(target_arch = "x86_64"))]
mod nr {
    pub const EXECVE: usize = 221;
    pub const EXIT: usize = 93;
    pub const EXIT_GROUP: usize = 94;
    pub const EXECVEAT: usize = 281;
}

/// The answer of a call nobody has made yet, where a tracer looks at a
/// syscall-entry (or seccomp) stop: `-ENOSYS` in `rax` on x86_64 and in
/// `a0` on riscv64, whose first argument is then `orig_a0` only. aarch64
/// leaves `x0`, its first argument, as it is.
fn show_enosys(thread: &CurrentThread) {
    #[cfg(not(target_arch = "aarch64"))]
    let _ =
        thread.with_context(|ctx| ctx.set_field(UserContextField::ReturnValue, -ENOSYS as usize));
    #[cfg(target_arch = "aarch64")]
    let _ = thread;
}

/// Before a syscall stop, what [`args_after_stop`] needs: riscv64's
/// `orig_a0`.
fn note_args(t: &Tracee, args: &[usize; 6]) {
    t.state().orig_arg0 = args[0] as u64;
}

/// The arguments of the call after a stop, as the tracer left them: the
/// registers, but for riscv64's first, which is `orig_a0`.
fn args_after_stop(thread: &CurrentThread, t: &Tracee) -> Option<[usize; 6]> {
    #[cfg_attr(not(target_arch = "riscv64"), allow(unused_mut))]
    let mut args = thread.with_context(|ctx| syscall_args(ctx)).ok()?;
    #[cfg(target_arch = "riscv64")]
    {
        args[0] = t.state().orig_arg0 as usize;
    }
    #[cfg(not(target_arch = "riscv64"))]
    let _ = t;
    Some(args)
}

/// The number of the call after a stop, as the tracer left it: what it
/// set as `orig_rax` (x86_64) or through `NT_ARM_SYSTEM_CALL` (aarch64),
/// and on riscv64 `a7` itself, which Linux reads again after the stop
/// (`syscall_get_nr`). Negative for a call the tracer skipped.
fn num_after_stop(thread: &CurrentThread, t: &Tracee) -> i64 {
    #[cfg(target_arch = "riscv64")]
    if let Ok(a7) = thread.with_context(|ctx| ctx.general().a7) {
        t.state().orig_syscall = a7 as isize as i64;
    }
    #[cfg(not(target_arch = "riscv64"))]
    let _ = thread;
    t.state().orig_syscall
}

/// aarch64 tells its tracer which syscall stop it is in through `x7`: 0 at
/// the entry, 1 at the exit, put back as it was after the stop
/// (`report_syscall`). Nothing on the other two.
struct StopMark(#[allow(dead_code)] Option<usize>);

impl StopMark {
    fn set(thread: &CurrentThread, exit: bool) -> Self {
        #[cfg(target_arch = "aarch64")]
        return StopMark(
            thread
                .with_context(|ctx| core::mem::replace(&mut ctx.general_mut().x7, exit as usize))
                .ok(),
        );
        #[cfg(not(target_arch = "aarch64"))]
        {
            let _ = (thread, exit);
            StopMark(None)
        }
    }

    fn clear(self, thread: &CurrentThread) {
        #[cfg(target_arch = "aarch64")]
        if let Some(x7) = self.0 {
            let _ = thread.with_context(|ctx| ctx.general_mut().x7 = x7);
        }
        #[cfg(not(target_arch = "aarch64"))]
        let _ = thread;
    }
}

/// The tracee record of `thread`, when it is traced.
pub(super) fn traced(thread: &CurrentThread) -> Option<Arc<Tracee>> {
    if !ptrace::any_traced() {
        return None;
    }
    ptrace::tracee_of(&thread.inner())
}

/// The signal a tracer resumed with, when it is not the one being stopped
/// for: queued as if sent (Linux's `ptrace_notify` path).
fn queue_resume_signal(thread: &CurrentThread, resumed: Option<(Resume, u8)>) {
    let Some((_, sig)) = resumed else {
        return;
    };
    if sig == 0 {
        return;
    }
    if let Ok(signal) = Signal::try_from(sig) {
        thread.inner().lock_linux().signals.insert(signal);
    }
}

/// A stop of `kind` with the context in hand: parked for the length of it.
async fn stop_holding(
    thread: &CurrentThread,
    ctx: Box<UserContext>,
    t: &Arc<Tracee>,
    kind: StopKind,
) -> (Box<UserContext>, Option<(Resume, u8)>) {
    thread.put_context(ctx);
    let resumed = ptrace::stop(&thread.inner(), t, kind).await;
    (thread.wait_for_run().await, resumed)
}

/// Before the thread goes back to user mode: the stop a new tracee owes,
/// or the one `PTRACE_INTERRUPT` asked for.
pub(super) async fn owed_stop(
    thread: &CurrentThread,
    ctx: Box<UserContext>,
    interrupted: &mut Option<Interrupted>,
) -> Box<UserContext> {
    let Some(t) = traced(thread) else {
        return ctx;
    };
    let mut ctx = ctx;
    // A job stop that ended ends the tracer's leave to run through it, and
    // a tracee that listened traps (`PTRACE_EVENT_STOP`).
    if !thread.proc().linux().is_job_stopped() {
        let listened = {
            let mut s = t.state();
            s.left_group_stop = false;
            core::mem::take(&mut s.listening)
        };
        if listened {
            t.state().siginfo = None;
            let (back, resumed) =
                stop_holding(thread, ctx, &t, StopKind::Group(Signal::SIGTRAP as u8)).await;
            ctx = back;
            queue_resume_signal(thread, resumed);
        }
    }
    // The exec an `execve` in another thread made, which this new leader
    // reports as its own.
    let exec = t.state().pending_exec.take();
    if let Some(former) = exec {
        let (options, seized) = {
            let s = t.state();
            (s.options, s.seized)
        };
        if options & opt::TRACEEXEC != 0 {
            t.state().event_msg = former;
            let (back, resumed) = stop_holding(thread, ctx, &t, StopKind::Event(event::EXEC)).await;
            ctx = back;
            queue_resume_signal(thread, resumed);
        } else if !seized {
            thread.inner().lock_linux().signals.insert(Signal::SIGTRAP);
        }
    }
    let Some(kind) = ptrace::owed_interrupt(&t) else {
        return ctx;
    };
    t.state().interrupt = false;
    match kind {
        // An attached (not seized) one is sent a real `SIGSTOP`, and stops
        // for it as for any signal.
        StopKind::Signal(_) => {
            thread.inner().lock_linux().signals.insert(Signal::SIGSTOP);
            ctx
        }
        _ => {
            t.state().siginfo = None;
            let (ctx, resumed) = stop_holding(thread, ctx, &t, kind).await;
            queue_resume_signal(thread, resumed);
            // The wait the stop cut short is made again (`-ERESTARTSYS`
            // with no handler run).
            Interrupted::no_handler_ran(interrupted);
            ctx
        }
    }
}

/// Whether the traced thread was let go on from the group-stop of the job
/// stop its process is still in.
pub(super) fn runs_through_job_stop(thread: &CurrentThread) -> bool {
    traced(thread).is_some_and(|t| {
        let s = t.state();
        s.left_group_stop && !s.detached
    })
}

/// The process is job-control stopped: a traced thread stops as a
/// group-stop its tracer sees (`do_signal_stop` with `ptrace_stop`).
/// `Ok` when the tracer let it go on (it runs while the job stays
/// stopped), `Err` with the context when it is not traced, or no longer
/// is, and parks for the job stop as any thread does.
pub(super) async fn group_stop(
    thread: &CurrentThread,
    ctx: Box<UserContext>,
) -> Result<Box<UserContext>, Box<UserContext>> {
    let Some(t) = traced(thread) else {
        return Err(ctx);
    };
    let sig = thread
        .proc()
        .linux()
        .job_stop_signal()
        .unwrap_or(Signal::SIGSTOP as u8);
    // A group-stop has no `siginfo_t` (`PTRACE_GETSIGINFO` says `EINVAL`).
    t.state().siginfo = None;
    let (ctx, resumed) = stop_holding(thread, ctx, &t, StopKind::Group(sig)).await;
    let detached = t.state().detached;
    if detached || resumed.is_none() {
        return Err(ctx);
    }
    // `PTRACE_LISTEN`: stopped with the job, and back in a stop for the
    // tracer once the job goes on.
    if matches!(resumed, Some((Resume::Listen, _))) {
        t.state().listening = true;
        return Err(ctx);
    }
    t.state().left_group_stop = true;
    queue_resume_signal(thread, resumed);
    Ok(ctx)
}

/// A signal is about to be delivered: the signal-delivery-stop. Returns the
/// signal to deliver after it, and its `siginfo_t`, or `None` when the
/// tracer took it away (or turned it into a stop of its own).
pub(super) async fn signal_stop(
    thread: &CurrentThread,
    ctx: Box<UserContext>,
    signal: Signal,
    info: SigInfo,
    restore_mask: &mut Sigset,
) -> (Box<UserContext>, Option<(Signal, SigInfo)>) {
    let Some(t) = traced(thread) else {
        return (ctx, Some((signal, info)));
    };
    if signal == Signal::SIGKILL {
        return (ctx, Some((signal, info)));
    }
    t.state().siginfo = Some(info);
    let mask_before = thread.inner().lock_linux().signal_mask();
    let (ctx, resumed) = stop_holding(thread, ctx, &t, StopKind::Signal(signal as u8)).await;
    // A mask the tracer set in the stop (`PTRACE_SETSIGMASK`) is the one the
    // thread goes on with: the mask to restore after the signal is no
    // longer the one from before it.
    let mask_after = thread.inner().lock_linux().signal_mask();
    if mask_after.val() != mask_before.val() {
        *restore_mask = mask_after;
    }
    let Some((_, sig)) = resumed else {
        // Detached: delivered as it would have been. Dying (`PTRACE_KILL`,
        // a `SIGKILL`): the kill is what the thread dies of, not this.
        if t.state().detached {
            return (ctx, Some((signal, info)));
        }
        return (ctx, None);
    };
    let info = t.state().siginfo.take().unwrap_or(info);
    if sig == 0 {
        return (ctx, None);
    }
    let Ok(new) = Signal::try_from(sig) else {
        return (ctx, None);
    };
    let info = if new == signal {
        info
    } else {
        // Another signal: as if the tracer had sent it (`ptrace_signal`).
        let tracer = t.tracer as i32;
        SigInfo::from_user(new, tracer, 0, SignalCode::USER)
    };
    // A signal the thread blocks waits, as it would have.
    if new != Signal::SIGKILL && thread.inner().lock_linux().signal_mask().contains(new) {
        thread.inner().lock_linux().signals.insert(new);
        return (ctx, None);
    }
    // A stop signal goes on to stop the job as it would have; the thread
    // then reports the group-stop to its tracer ([`group_stop`]).
    (ctx, Some((new, info)))
}

/// The number of a call the tracer skipped at its entry stop (it set
/// `orig_rax` to -1): seccomp judges it as -1, and nothing makes it.
pub(super) const SKIPPED: usize = usize::MAX;

/// Seccomp's say on the call `num` with `args`, made at `ip`, the context
/// parked: the call to make, or `None` when it is not made (what happens
/// instead has happened). A `SECCOMP_RET_TRACE` asks a tracer that wants
/// it (`PTRACE_O_TRACESECCOMP`) in a `PTRACE_EVENT_SECCOMP` stop, and the
/// call it leaves is judged again, where a second `RET_TRACE` lets it be
/// made. A tracee its tracer set `PTRACE_O_SUSPEND_SECCOMP` on is not
/// judged at all.
pub(super) async fn seccomp(
    thread: &CurrentThread,
    num: usize,
    args: [usize; 6],
    ip: usize,
) -> ZxResult<Option<(usize, [usize; 6])>> {
    use linux_object::seccomp::Verdict;
    let tracer = traced(thread).filter(|t| !t.state().detached);
    let options = tracer.as_ref().map_or(0, |t| t.state().options);
    if options & opt::SUSPEND_SECCOMP != 0 {
        return Ok(Some((num, args)));
    }
    let (data, verdict) = seccomp_judge(thread, num, &args, ip);
    let (Verdict::Trace(msg), Some(t)) =
        (verdict, tracer.filter(|_| options & opt::TRACESECCOMP != 0))
    else {
        return Ok((!seccomp_act(thread, verdict, &data, num, ip).await?).then_some((num, args)));
    };
    {
        let mut s = t.state();
        s.event_msg = msg as u64;
        s.orig_syscall = num as i64;
    }
    note_args(&t, &args);
    show_enosys(thread);
    let resumed = ptrace::stop(&thread.inner(), &t, StopKind::Event(event::SECCOMP)).await;
    queue_resume_signal(thread, resumed);
    if thread_should_stop(thread) {
        return Ok(None);
    }
    let orig = num_after_stop(thread, &t);
    t.state().orig_syscall = -1;
    if orig < 0 {
        return Ok(None);
    }
    let num = orig as usize;
    let args = args_after_stop(thread, &t).ok_or(ZxError::BAD_STATE)?;
    let (data, verdict) = seccomp_judge(thread, num, &args, ip);
    let verdict = if let Verdict::Trace(_) = verdict {
        Verdict::Allow
    } else {
        verdict
    };
    Ok((!seccomp_act(thread, verdict, &data, num, ip).await?).then_some((num, args)))
}

/// A syscall is about to run, its context parked: the syscall-entry stop
/// and the `PTRACE_EVENT_EXIT` stop. Returns the call to make, which the
/// tracer may have changed, or `None` when it is not made at all
/// (`PTRACE_SYSEMU`, or the tracer set `orig_rax` to -1).
pub(super) async fn syscall_entry(
    thread: &CurrentThread,
    num: usize,
    args: [usize; 6],
) -> Option<(usize, [usize; 6])> {
    let Some(t) = traced(thread) else {
        return Some((num, args));
    };
    let (mode, options) = {
        let s = t.state();
        (s.mode, s.options)
    };
    let (mut num, mut args) = (num, args);
    t.state().orig_syscall = num as i64;
    if mode.stops_at_syscall() {
        note_args(&t, &args);
        show_enosys(thread);
        let mark = StopMark::set(thread, false);
        t.state().event_msg = EVENTMSG_SYSCALL_ENTRY;
        let resumed = ptrace::stop(&thread.inner(), &t, StopKind::SyscallEntry).await;
        t.state().event_msg = 0;
        mark.clear(thread);
        queue_resume_signal(thread, resumed);
        if mode.emulates_syscall() {
            t.state().orig_syscall = -1;
            return None;
        }
        let orig = num_after_stop(thread, &t);
        if orig < 0 {
            // Seccomp still judges it, as the number it is.
            t.state().orig_syscall = -1;
            return Some((SKIPPED, args));
        }
        num = orig as usize;
        if let Some(now) = args_after_stop(thread, &t) {
            args = now;
        }
    }
    if (num == nr::EXIT || num == nr::EXIT_GROUP) && options & opt::TRACEEXIT != 0 {
        {
            let mut s = t.state();
            s.event_msg = ((args[0] & 0xff) << 8) as u64;
            s.exit_reported = true;
        }
        let resumed = ptrace::stop(&thread.inner(), &t, StopKind::Event(event::EXIT)).await;
        queue_resume_signal(thread, resumed);
    }
    Some((num, args))
}

/// A syscall is over, its return value written and its context parked:
/// the fork and exec events, the syscall-exit stop, and the single step
/// over the `syscall` instruction.
///
/// `restart`, for a call a signal cut short (it answered `EINTR`), is the
/// `ERESTART*` code the tracer sees in `rax` at the exit stop. Returns
/// `false` when the tracer put another value there: the call then answers
/// that and is not made again.
pub(super) async fn syscall_exit(
    thread: &CurrentThread,
    num: usize,
    ret: usize,
    restart: Option<isize>,
) -> bool {
    let Some(t) = traced(thread) else {
        return true;
    };
    let mut made_again = true;
    let pending = t.state().pending_event.take();
    if let Some(ev) = pending {
        let resumed = ptrace::stop(&thread.inner(), &t, StopKind::Event(ev)).await;
        queue_resume_signal(thread, resumed);
    }
    if (num == nr::EXECVE || num == nr::EXECVEAT) && ret == 0 {
        let (options, seized) = {
            let s = t.state();
            (s.options, s.seized)
        };
        if options & opt::TRACEEXEC != 0 {
            t.state().event_msg = t.tid;
            let resumed = ptrace::stop(&thread.inner(), &t, StopKind::Event(event::EXEC)).await;
            queue_resume_signal(thread, resumed);
        } else if !seized {
            // The old way: a plain `SIGTRAP` after a successful exec.
            thread.inner().lock_linux().signals.insert(Signal::SIGTRAP);
        }
    }
    let mode = t.state().mode;
    if mode.stops_at_syscall() && !mode.emulates_syscall() {
        let shown = restart.map_or(ret, |code| -code as usize);
        let _ = thread.with_context(|ctx| ctx.set_field(UserContextField::ReturnValue, shown));
        let mark = StopMark::set(thread, true);
        t.state().event_msg = EVENTMSG_SYSCALL_EXIT;
        let resumed = ptrace::stop(&thread.inner(), &t, StopKind::SyscallExit).await;
        t.state().event_msg = 0;
        mark.clear(thread);
        queue_resume_signal(thread, resumed);
        if restart.is_some() {
            // Left as it was shown: the `EINTR` again, for the restart (or
            // the program) to take as before.
            let _ = thread.with_context(|ctx| {
                if ctx.get_field(UserContextField::ReturnValue) == shown {
                    ctx.set_field(UserContextField::ReturnValue, ret);
                } else {
                    made_again = false;
                }
            });
        }
    } else if t.state().mode.steps() {
        // A step over `syscall` ends at the instruction after it
        // (`user_single_step_report`).
        let pc = thread
            .with_context(|ctx| ctx.get_field(UserContextField::InstrPointer))
            .unwrap_or(0);
        force_trap(thread, SigInfo::fault(Signal::SIGTRAP, TRAP_BRKPT, pc));
    }
    t.state().orig_syscall = -1;
    made_again
}

/// A breakpoint (`int3`, `brk`, `ebreak`) or debug trap (a single step) of a traced thread:
/// its `SIGTRAP`, with the code a debugger tells them apart by. `false`
/// when the thread is not traced.
pub(super) fn breakpoint(thread: &CurrentThread, reason: TrapReason) -> bool {
    if traced(thread).is_none() {
        return false;
    }
    let pc = thread
        .with_context(|ctx| ctx.get_field(UserContextField::InstrPointer))
        .unwrap_or(0);
    let info = match reason {
        TrapReason::HardwareBreakpoint => SigInfo::fault(Signal::SIGTRAP, TRAP_TRACE, pc),
        // `do_int3_user`: `SI_KERNEL`, with no address.
        #[cfg(target_arch = "x86_64")]
        _ => SigInfo::fault(Signal::SIGTRAP, SignalCode::KERNEL, 0),
        // `brk` and `ebreak`: `TRAP_BRKPT` at the instruction, which the
        // trap did not step over.
        #[cfg(not(target_arch = "x86_64"))]
        _ => SigInfo::fault(Signal::SIGTRAP, TRAP_BRKPT, pc),
    };
    force_trap(thread, info);
    true
}

/// A `SIGTRAP` for a traced thread, queued with its `siginfo_t` so that the
/// signal-delivery-stop reports it (`force_sig_fault`): never the instant
/// kill an unhandled fault signal is, and unblocked if the thread blocked
/// it.
fn force_trap(thread: &CurrentThread, info: SigInfo) {
    let inner = thread.inner();
    let mut lt = inner.lock_linux();
    let mut mask = lt.signal_mask();
    if mask.contains(Signal::SIGTRAP) {
        mask.remove(Signal::SIGTRAP);
        lt.set_signal_mask(mask);
    }
    lt.queue_signal(Signal::SIGTRAP, Some(info));
}

/// The thread is on its way out by any road but `exit`/`exit_group` (a
/// kill, a fatal signal, an `execve` elsewhere): the `PTRACE_EVENT_EXIT`
/// stop its tracer asked for, with the status it dies with.
pub(super) async fn exit_event(thread: &CurrentThread) {
    let Some(t) = traced(thread) else {
        return;
    };
    {
        let mut s = t.state();
        if s.options & opt::TRACEEXIT == 0 || s.exit_reported || s.detached {
            return;
        }
        s.exit_reported = true;
        s.event_msg = match thread.proc().status() {
            zircon_object::task::Status::Exited(code) => {
                linux_object::process::wait_status_exited(code) as u64
            }
            _ => 0,
        };
    }
    let _ = ptrace::stop(&thread.inner(), &t, StopKind::Event(event::EXIT)).await;
}

/// The thread is gone (out of [`super::run_user`]'s loop): its tracer is
/// told, with the status its process left, if any.
pub(super) fn exited(thread: &CurrentThread) {
    if !ptrace::any_traced() {
        return;
    }
    let status = match thread.proc().status() {
        zircon_object::task::Status::Exited(code) => {
            linux_object::process::wait_status_exited(code)
        }
        _ => 0,
    };
    ptrace::thread_exited(&thread.inner(), status);
}
