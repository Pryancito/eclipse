//! Syscalls of signal
//!
//! - rt_sigaction
//! - rt_sigreturn
//! - rt_sigprocmask
//! - rt_sigtimedwait
//! - kill
//! - tkill
//! - sigaltstack

use super::*;
use crate::outparams::commit_and_report_old_with;
use linux_object::error::LxResult;
use linux_object::process::{Credentials, LinuxProcess};
use linux_object::signal::{
    SigInfo, Signal, SignalAction, SignalCode, SignalStack, SignalStackFlags, Sigset,
};
use linux_object::thread::ThreadExt;
use linux_object::time::TimeSpec;
use numeric_enum_macro::numeric_enum;
use zircon_object::object::KernelObject;
use zircon_object::task::{Status, Thread};

/// The `sigsetsize` every syscall that takes a `sigset_t` from userspace
/// carries, and what it must be.
///
/// The word is the caller telling the kernel how wide its `sigset_t` is, and
/// the kernel refusing any other width is how the two stay in step: a libc
/// built against a different `_NSIG` does not get eight bytes read out of a
/// four-byte object, it gets `EINVAL`.
///
/// It was asked in six places in this file and in `install_temp_sigmask`, all
/// spelled out by hand -- and in `signalfd4`, the eighth caller, not at all.
/// One function, so the next one to arrive cannot forget.
pub(crate) fn check_sigsetsize(sigsetsize: usize) -> Result<(), LxError> {
    if sigsetsize != core::mem::size_of::<Sigset>() {
        return Err(LxError::EINVAL);
    }
    Ok(())
}

/// `do_sigaction`: `(act && sig_kernel_only(sig))` is EINVAL. `SIGKILL` and
/// `SIGSTOP` cannot be given a disposition, but their (default) disposition
/// can be asked for with a null `act`. Both were refused whatever `act`
/// was, so a loop that saves every disposition from 1 to `NSIG` (a
/// daemoniser, a test harness restoring the table afterwards) stopped with
/// EINVAL at 9.
pub(crate) fn sigaction_refused(signal: Signal, act_is_null: bool) -> bool {
    matches!(signal, Signal::SIGKILL | Signal::SIGSTOP) && !act_is_null
}

/// The arch-independent 12-byte prefix every `siginfo_t` layout starts with
/// (`signo`, `errno`, `code`): what the permission rule of `rt_sigqueueinfo`
/// and `pidfd_send_signal` is decided on. Plain integers, because the
/// user-supplied code is unconstrained.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct SigInfoHead {
    /// Signal number as the sender filled it in (informational).
    pub signo: i32,
    /// `si_errno`, normally 0.
    pub errno: i32,
    /// `si_code`: must be < 0 (and not SI_TKILL) when targeting another
    /// process.
    pub code: i32,
}

impl SigInfoHead {
    /// The head of a whole `siginfo_t` the caller handed in.
    pub fn of(info: &SigInfo) -> Self {
        SigInfoHead {
            signo: info.signo,
            errno: info.errno,
            code: info.code.0,
        }
    }
}

/// `pid_t` is the `int` of the uAPI, so `SYSCALL_DEFINE` casts the register to
/// it before anything looks at the number: the high half is dropped and the
/// sign kept.
///
/// Taking all 64 bits instead changes what the call *means*. `kill(-1, sig)`
/// is the broadcast, and a caller that keeps its pid in a 32-bit slot puts
/// `0xffff_ffff` in the register: Linux reads `-1` and signals every process,
/// while a 64-bit read gets 4294967295 and answers `ESRCH` for a pid that
/// cannot exist. The same drop of the high half is already done for the signal
/// number (`Signal::from_syscall_arg`) and for the arguments of `poll` and
/// `select`.
fn pid_arg(raw: isize) -> i32 {
    // Truncating cast, on purpose: this is the `(int)` of the uAPI.
    raw as i32
}

/// The target `kill(2)` picks from the sign of its first argument.
#[derive(Debug, PartialEq, Eq)]
enum SendTarget {
    /// `kill(0, sig)`: the caller's own process group.
    EveryProcessInGroup,
    /// `kill(-1, sig)`: every process the caller may signal.
    EveryProcess,
    /// `kill(-pgid, sig)`: the group named by the leader's pid.
    EveryProcessInGroupByPID(KoID),
    /// `kill(pid, sig)`: one process.
    Pid(KoID),
}

/// `pid`'s number as the process `to` sees it (`task_tgid_nr_ns`): the
/// `si_pid` of a signal sent there, `0` when the sender is outside its
/// PID namespace.
fn pid_seen_by(to: &Arc<zircon_object::task::Process>, pid: KoID) -> i32 {
    to.try_linux().map_or(pid as usize, |lp| lp.pid_vnr(pid)) as i32
}

/// Which of the four `kill(2)` targets a pid names.
///
/// Total by construction. The old `match` ended in `_ => unimplemented!()`,
/// and negated with `-p` on the full register: `kill(isize::MIN, sig)` had no
/// positive counterpart, so an unprivileged call overflowed the negation.
/// Narrowing to `pid_t` first is what makes `unsigned_abs` total here.
fn kill_target(pid: i32) -> SendTarget {
    match pid {
        0 => SendTarget::EveryProcessInGroup,
        -1 => SendTarget::EveryProcess,
        p if p > 0 => SendTarget::Pid(p as KoID),
        p => SendTarget::EveryProcessInGroupByPID(p.unsigned_abs() as KoID),
    }
}

/// Thread `tid` of process `tgid` as `do_send_specific` finds it for
/// `tgkill` and `rt_tgsigqueueinfo`: `find_task_by_vpid(tid)`, anywhere on
/// the machine, and then `task_tgid_vnr(p) == tgid`.
///
/// Of a process that has exited only its leader is still a task, until the
/// reap; it takes the permission check and the signal does nothing, so it
/// comes back without a thread. So does a leader that has exited while the
/// rest of its process runs on: it is a zombie task, and a signal sent to it
/// as a thread is not delivered, not even `SIGKILL`. A child `wait4` has
/// collected is nobody,
/// though it can still be in its job finishing its teardown -- which is
/// where `tgkill` looked, and found it, and where it did not find a zombie
/// that had already left.
/// Whether `id` names a task anywhere on the machine: a process (live or
/// a zombie), or a thread of one. What `find_vpid` answers.
fn task_exists(id: KoID) -> bool {
    linux_object::process::find_task(id).is_some()
        || linux_object::process::find_thread(id).is_some()
}

fn specific_task(
    tgid: KoID,
    tid: KoID,
) -> LxResult<(Arc<zircon_object::task::Process>, Option<Arc<Thread>>)> {
    let process = linux_object::process::find_task(tgid).ok_or(LxError::ESRCH)?;
    if matches!(process.status(), Status::Exited(_)) {
        return match tid == tgid {
            true => Ok((process, None)),
            false => Err(LxError::ESRCH),
        };
    }
    let thread = process
        .get_child(tid)
        .ok()
        .and_then(|obj| obj.downcast_arc::<Thread>().ok());
    match thread {
        Some(thread) => Ok((process, Some(thread))),
        None if tid == tgid && linux_object::process::exited_leader_of(&process).is_some() => {
            Ok((process, None))
        }
        None => Err(LxError::ESRCH),
    }
}

/// `tkill(2)`/`tgkill(2)`: "This is only valid for single tasks", so Linux
/// refuses a non-positive id with `EINVAL` before it looks anything up.
///
/// Reading the id as a `usize` turned a negative one into an enormous KoID
/// that no lookup matches, so the answer was `ESRCH` — "that thread is gone"
/// — for a call that is simply malformed. A runtime that probes a tid it has
/// not stored yet reads the two apart.
fn single_task_id(raw: usize) -> Result<KoID, LxError> {
    match pid_arg(raw as isize) {
        id if id > 0 => Ok(id as KoID),
        _ => Err(LxError::EINVAL),
    }
}

/// What every target of one `kill(2)` call is judged against.
///
/// Read once, before the walk: `check_kill_permission()` asks about the
/// SENDER, and the sender does not change while the call runs.
pub(crate) struct KillContext {
    caller: Arc<zircon_object::task::Process>,
    credentials: Credentials,
    sid: KoID,
    signal: Option<Signal>,
}

/// What a `SIGKILL` that has found a live process actually does.
#[derive(Debug, PartialEq, Eq)]
enum KillOutcome {
    /// Ignored: `SIGKILL` sent to init, by anybody, init included.
    IgnoredForInit,
    /// The caller is ending itself.
    Caller,
    /// Another process.
    Target,
}

/// The decision behind a direct `SIGKILL`, in one place because two syscalls
/// reach it.
///
/// `sys_kill` refuses to kill init from another process — a root shell's
/// `kill -9 1` removed the supervisor, after which nothing restarts services
/// or shuts the machine down. `rt_sigqueueinfo` called `Process::exit`
/// straight out and had no such guard, so `sigqueue(1, SIGKILL, v)` did
/// exactly what `kill -9 1` is refused.
///
/// Init is checked first, so its own `kill(getpid(), SIGKILL)` is ignored
/// too. Linux marks init `SIGNAL_UNKILLABLE`, and `sig_task_ignored()` drops
/// any signal whose handler is SIG_DFL for such a task unless
/// `force && sig_kernel_only(sig)`. `kill(2)` and `rt_sigqueueinfo(2)`
/// from inside init's own pid namespace never force (`send_signal_locked`:
/// `force = (info->si_code == SI_KERNEL)`), whoever sends. Init leaves by
/// `exit(2)` alone.
fn sigkill_outcome(caller_pid: KoID, target_pid: KoID) -> KillOutcome {
    if target_pid == linux_object::process::INIT_PID {
        KillOutcome::IgnoredForInit
    } else if caller_pid == target_pid {
        KillOutcome::Caller
    } else {
        KillOutcome::Target
    }
}

/// Deliver a `SIGKILL` that has already found its target, ending the process
/// directly rather than making the signal pending.
///
/// Both `kill(2)` and `rt_sigqueueinfo(2)` end up here; before, only the first
/// one had the init guard.
fn deliver_direct_sigkill(
    caller: &Arc<zircon_object::task::Process>,
    process: &Arc<zircon_object::task::Process>,
) {
    // A death by signal, not an `exit(137)`: `137` is the shell's own
    // arithmetic over `WIFSIGNALED`, and stored as the exit code it made
    // `kill -9` look like a program that had exited normally with 137 --
    // `WIFSIGNALED` false, bash silent instead of "Killed", the parent's
    // SIGCHLD saying `CLD_EXITED`.
    let retcode = linux_object::process::exit_code_killed_by(Signal::SIGKILL as u8);
    // The init of the caller's own PID namespace is as unkillable from
    // inside it as the machine's (`SIGNAL_UNKILLABLE`); from above it dies.
    let ns_init = caller
        .try_linux()
        .is_some_and(|lp| lp.pid_ns().init() == Some(process.id()));
    let outcome = if ns_init {
        KillOutcome::IgnoredForInit
    } else {
        sigkill_outcome(caller.id(), process.id())
    };
    match outcome {
        KillOutcome::Caller => {
            // Same trace as send_signal_to_process: this path ends the target
            // directly, so it would otherwise leave no record of who sent the
            // SIGKILL.
            linux_object::process::trace_direct_kill(process, caller);
            caller.exit(retcode);
        }
        KillOutcome::Target => {
            linux_object::process::trace_direct_kill(process, caller);
            process.exit(retcode);
            // Out of any job-control stop, as `complete_signal` takes a group
            // a `SIGKILL` is fatal to: a stop left on file was reported to a
            // `waitid(WSTOPPED)` after the kill, and the stopped thread stayed
            // parked. After the exit, so the thread that wakes goes to die
            // instead of back to user mode.
            linux_object::process::complete_signal_for_job_control(process, Signal::SIGKILL);
        }
        KillOutcome::IgnoredForInit => {
            warn!("SIGKILL for init (pid 1) from pid {} ignored", caller.id());
        }
    }
}

/// Make `signal` pending on one specific thread, which is what `tkill`,
/// `tgkill` and `rt_tgsigqueueinfo` all do once they have resolved one.
///
/// `lock_linux`, never `try_lock_linux`: a lock another CPU happens to hold
/// right now is not "no such thread". `rt_tgsigqueueinfo` answered `ESRCH`
/// there and threw the signal away — the same drop whose removal from
/// `send_signal_to_process` carries the comment "that drop is why lunarbar's
/// `kill 1` did nothing". Contention is likeliest exactly when the target is
/// busy, which is when a signal matters.
///
/// Counted against the target's real user, as every send is: `EAGAIN` for a
/// real-time signal past its `RLIMIT_SIGPENDING` (a `tkill` too, whose
/// `SI_TKILL` is not `kill(2)`'s `SI_USER`), with nothing made pending and
/// nobody woken.
pub(crate) fn queue_signal_to_thread(
    thread: &Arc<Thread>,
    signal: Signal,
    info: SigInfo,
) -> LxResult<()> {
    // The same three steps `do_send_specific` takes, and only the middle one
    // used to be here. `prepare_signal` and the job-control half of
    // `complete_signal` are process-wide even for a signal aimed at one
    // thread, because the state they touch is: without them
    // `tgkill(pid, tid, SIGCONT)` on a Ctrl-Z'd process left the signal
    // pending on a thread parked in `wait_while_job_stopped` that nothing but
    // `job_continue` releases, so the process never resumed; a `SIGKILL` the
    // same way never woke it to die; and a process could end up carrying a
    // stop and a continue at once.
    let process = thread.proc();
    linux_object::process::prepare_signal(process, signal);
    let to = process.try_linux().map(|lp| lp.signal_receiver());
    (thread.lock_linux())
        .send_signal(signal, Some(info), to)
        .map_err(|_| LxError::EAGAIN)?;
    linux_object::process::wake_signal_sleeper(thread);
    linux_object::process::complete_signal_for_job_control(process, signal);
    Ok(())
}

/// The wait of `rt_sigtimedwait(2)`: park `thread` until one of `waitset`
/// is pending on it, dequeue that signal and return it with its `siginfo`.
/// `EINTR` if an unblocked signal outside the set interrupts the wait,
/// `EAGAIN` once `deadline` passes with nothing (`None`: no deadline).
///
/// Two things the old 10 ms polling loop got wrong. The wait is now
/// announced in the thread's `sigwait` set, so a process-directed signal is
/// queued to THIS thread although it is blocked here, as it is blocked
/// everywhere: before, it went to the first thread of the process and the
/// waiter never saw it (a program with a dedicated signal thread got no
/// signal at all). And the wake is the signal itself, not a tick: a
/// `sigwait` answers at once instead of up to 10 ms later, and an idle
/// busybox `init` parked here no longer wakes a hundred times a second.
///
/// The set is cleared again on every way out, so a thread that has left
/// the wait is not offered signals it no longer takes.
pub(crate) async fn sigtimedwait_on(
    thread: &Arc<Thread>,
    waitset: Sigset,
    deadline: Option<core::time::Duration>,
) -> LxResult<(Signal, SigInfo)> {
    use linux_object::process::SignalPark;
    thread.lock_linux().sigwait = waitset;
    let mut park = SignalPark::new(thread);
    let outcome = loop {
        park.prepare();
        // A waited-for signal pending? Dequeue and return it. One that every
        // thread blocks waits on the process, and `sigwait` above makes this
        // thread one that takes it, so it is pulled here first, as signalfd
        // does. It used to be pulled only by `check_signals_of` below, after
        // the look: a zero timeout said `EAGAIN` with it pending, and any
        // other waited until something else woke the wait.
        {
            let mut lt = thread.lock_linux();
            if let Some(lp) = thread.proc().try_linux() {
                lp.pull_shared_pending_locked(&mut lt);
            }
            // A waited-for signal the thread does not block and whose
            // disposition ignores it was dropped when sent on Linux
            // (`sig_ignored`: `blocked` and `real_blocked` hold the mask from
            // before the wait), so it is not one to return.
            if let Some(lp) = thread.proc().try_linux() {
                let mut dropped = Sigset::empty();
                let pending = Sigset::new(lt.signals.val() & waitset.val());
                let mut rest = pending;
                while let Some(sig) = rest.find_first_signal() {
                    rest.remove(sig);
                    if !lt.signal_mask().contains(sig)
                        && linux_object::process::ignored_when_unblocked(
                            &lp.signal_action(sig),
                            sig,
                        )
                    {
                        dropped.insert(sig);
                    }
                }
                if !dropped.is_empty() {
                    lt.discard_signals(dropped);
                }
            }
            let ready = Sigset::new(lt.signals.val() & waitset.val());
            if let Some(sig) = ready.find_first_signal() {
                let si = lt.take_siginfo(sig);
                break Ok((sig, si));
            }
        }
        // An unblocked signal *outside* `set` interrupts the wait (EINTR).
        if let Err(e) = linux_object::process::check_signals_of(thread) {
            break Err(e);
        }
        // Timed out with nothing delivered.
        if let Some(end) = deadline {
            if kernel_hal::timer::timer_now() >= end {
                break Err(LxError::EAGAIN);
            }
        }
        park.park(deadline).await;
    };
    thread.lock_linux().sigwait = Sigset::empty();
    outcome
}

/// The `siginfo_t` a process queues with `rt_sigqueueinfo(2)`,
/// `rt_tgsigqueueinfo(2)` or `pidfd_send_signal(2)`: the caller's own,
/// verbatim, with `si_signo` forced to the signal the call named
/// (`do_rt_sigqueueinfo`: `info->si_signo = sig`). Nothing else is
/// rewritten, since `may_queue_siginfo` has already refused the codes that
/// would forge a kernel or a `tkill`: `si_pid` and `si_uid` are what the
/// sender wrote (glibc's `sigqueue(3)` fills them in itself) and `si_value`
/// is the whole point of the call.
///
/// The syscalls used to read only the 12-byte head, decide the permission on
/// it and then deliver the `siginfo_t` of a plain `kill(2)`: `SI_USER` and a
/// zero `si_value`, whatever `sigqueue(pid, sig, value)` had sent.
pub(crate) fn queued_from_user(signal: Signal, mut user: SigInfo) -> SigInfo {
    user.signo = signal as i32;
    user
}

/// The delivery a `KillContext` has already been allowed for one process:
/// `info` is the caller's `siginfo_t` when the syscall carried one, else the
/// `SI_USER` of a `kill(2)`, whose `si_pid`/`si_uid` are the caller's pid and
/// REAL uid.
fn deliver_to_process(
    cx: &KillContext,
    process: &Arc<zircon_object::task::Process>,
    info: Option<SigInfo>,
) -> LxResult<()> {
    match cx.signal {
        // kill(pid, 0): finding the process was the whole answer.
        None => Ok(()),
        // A zombie, or one on its way to being one, takes nothing and is not
        // an error: `send_signal_to_process` found no thread left to take it
        // and answered ESRCH, as if the pid named nobody.
        Some(_) if matches!(process.status(), Status::Exited(_)) => Ok(()),
        Some(Signal::SIGKILL) => {
            deliver_direct_sigkill(&cx.caller, process);
            Ok(())
        }
        Some(sig) => linux_object::process::send_signal_to_process_with_info(
            process.id() as usize,
            sig,
            Some(info.unwrap_or_else(|| {
                SigInfo::from_user(
                    sig,
                    pid_seen_by(process, cx.caller.id()),
                    cx.credentials.ruid,
                    SignalCode::USER,
                )
            })),
        ),
    }
}

/// `si_code` of a signal `tkill`/`tgkill` sent, which userland may not forge.
const SI_TKILL: i32 = -6;

/// `rt_sigqueueinfo(2)`/`rt_tgsigqueueinfo(2)`/`pidfd_send_signal(2)`: userland
/// may not pretend a signal came from the kernel, nor impersonate a `tkill`, at
/// another process. Written once because all three make the same call:
///
/// ```c
/// if ((info->si_code >= 0 || info->si_code == SI_TKILL) &&
///     (task_pid_vnr(current) != pid))
///         return -EPERM;
/// ```
///
/// `target_is_self` is the one thing the three do NOT agree on, so each caller
/// answers it with its own ids. `rt_sigqueueinfo` and `pidfd_send_signal` name
/// a process, so "self" is the caller's own thread group;
/// `rt_tgsigqueueinfo` names ONE THREAD, and Linux compares
/// `task_pid_vnr(current)` -- the caller's own tid -- against it, so a sibling
/// thread of your own process is somebody else there. This kernel numbers
/// threads and processes out of one counter but in disjoint sets, so each call
/// site has to say which id it means; passing the wrong one reads as
/// harmless.
pub(crate) fn may_queue_siginfo(code: i32, target_is_self: bool) -> bool {
    target_is_self || (code < 0 && code != SI_TKILL)
}

/// Validate the stack `sigaltstack(2)` was handed, in the order Linux does it.
///
/// `do_sigaltstack` answers `EPERM` for a thread running *on* the alternate
/// stack before it reads a single field of the new one, then rejects unknown
/// flags, and only then — and only when the call is enabling a stack rather
/// than disabling one — compares the size. Checking the size first gave
/// `ENOMEM` to a call that is wrong twice over where Linux gives `EINVAL`,
/// and a thread on its own alternate stack learned that its size was too
/// small instead of that it may not ask at all.
fn check_sigaltstack(ss: SignalStack, on_alternate_stack: bool) -> Result<(), LxError> {
    if on_alternate_stack {
        return Err(LxError::EPERM);
    }
    ss.validate()
}

impl Syscall<'_> {
    /// Used to change the action taken by a process on receipt of a specific signal.
    pub fn sys_rt_sigaction(
        &self,
        signum: usize,
        act: UserInPtr<SignalAction>,
        mut oldact: UserOutPtr<SignalAction>,
        sigsetsize: usize,
    ) -> SysResult {
        info!(
            "rt_sigaction: signum={}, act={:?}, oldact={:?}, sigsetsize={}, thread={}",
            signum,
            act,
            oldact,
            sigsetsize,
            self.thread.id()
        );
        self.sigaction_with(
            signum,
            act.is_null(),
            sigsetsize,
            || Ok(act.read()?),
            |old| Ok(oldact.write_if_not_null(old)?),
        )
    }

    /// `do_sigaction()`, with the reading of the new action and the writing of
    /// the old one left to the caller.
    ///
    /// A `struct sigaction` is twenty bytes to a 32-bit process and
    /// thirty-two here, so the compat entry cannot pass a
    /// `UserInPtr<SignalAction>` --- but everything the call DOES is the
    /// same, down to the order in which it does it. Splitting at the
    /// structures rather than writing the call twice is what keeps the two
    /// from drifting: the signal check, the `sigsetsize` check, the refusal
    /// of a disposition for `SIGKILL`/`SIGSTOP`, the `sa_mask` filtering and
    /// the "change first, report the old value last" order are all here, and
    /// there is no second copy of any of them to forget.
    pub(crate) fn sigaction_with(
        &self,
        signum: usize,
        act_is_null: bool,
        sigsetsize: usize,
        read_act: impl FnOnce() -> LxResult<SignalAction>,
        write_old: impl FnOnce(SignalAction) -> Result<(), LxError>,
    ) -> SysResult {
        // sigaction(2) has no use for the probe: `do_sigaction()` rejects
        // signal 0 (`sig < 1`) alongside everything out of range.
        //
        // `rt_sigaction` in Linux's order: the size, then the copy of the new
        // action (`EFAULT`), and only then `do_sigaction`'s judgement of the
        // number (`EINVAL`).
        check_sigsetsize(sigsetsize)?;
        let new_act = if act_is_null { None } else { Some(read_act()?) };
        let signal = Signal::from_syscall_arg(signum)?.ok_or(LxError::EINVAL)?;
        if sigaction_refused(signal, act_is_null) {
            return Err(LxError::EINVAL);
        }
        let proc = self.linux_process();
        let old = proc.signal_action(signal);
        commit_and_report_old_with(old, write_old, || {
            if let Some(act) = new_act {
                info!("new action: {:?} -> {:x?}", signal, act);
                // `SignalAction::stored` is the fifth door into "which signals
                // may be blocked", and the only one that was not shut: a
                // `sa_mask` becomes the thread's blocked set on every delivery
                // of this signal, so an unfiltered one holds off SIGKILL for as
                // long as the handler runs.
                // Stored, and what was pending discarded when the new
                // disposition ignores (sigaction(2)).
                linux_object::process::set_signal_action_in(
                    self.zircon_process(),
                    signal,
                    act.stored(),
                );
            }
            Ok(())
        })?;
        Ok(0)
    }

    /// Used to fetch and/or change the signal mask of the calling thread
    pub fn sys_rt_sigprocmask(
        &mut self,
        how: i32,
        set: UserInPtr<Sigset>,
        mut oldset: UserOutPtr<Sigset>,
        sigsetsize: usize,
    ) -> SysResult {
        numeric_enum! {
            #[repr(i32)]
            #[derive(Debug)]
            enum How {
                Block = 0,
                Unblock = 1,
                SetMask = 2,
            }
        }
        info!(
            "rt_sigprocmask: how={}, set={:?}, oldset={:?}, sigsetsize={}, thread={}",
            how,
            set,
            oldset,
            sigsetsize,
            self.thread.id()
        );
        check_sigsetsize(sigsetsize)?;
        let old = self.thread.lock_linux().signal_mask();
        // Both masks go through `crate::narrow` for the ALIGNMENT and not for
        // the width: a `sigset_t` is eight bytes in both ABIs (`_NSIG` is 64
        // either way), but on i386 it is `unsigned long sig[2]` and aligns to
        // **4**, so a 32-bit program's own can sit at an address congruent to
        // 4 modulo 8 --- and Linux reads and writes it. The typed `read` and
        // `write_if_not_null` demand 8, which is why this call answered
        // `EFAULT` to half the addresses a 32-bit program can pass. Same form
        // as `install_temp_sigmask` and `rt_sigtimedwait_at` below.
        let abi32 = self.narrow_abi();
        commit_and_report_old_with(
            old,
            |old| crate::narrow::wide_put_unaligned_if_not_null(abi32, &mut oldset, old),
            || {
                if set.is_null() {
                    return Ok(());
                }
                let set = crate::narrow::wide_get_unaligned(abi32, &set)?;
                // `how` is validated INSIDE `sigprocmask()`, which Linux calls
                // only `if (nset)`. So `rt_sigprocmask(<rubbish>, NULL, &old, 8)`
                // -- how a program reads its own mask without touching it --
                // succeeds there, and rejecting it here was a guard harder than
                // the kernel's: one that refuses programs the kernel accepts.
                let how = How::try_from(how).map_err(|_| LxError::EINVAL)?;
                {
                    let mut thread = self.thread.lock_linux();
                    // SIGKILL and SIGSTOP can never be blocked; the three helpers
                    // below all drop them, and `sigprocmask(2)` is explicit that the
                    // attempt is ignored rather than refused.
                    match how {
                        How::Block => thread.block_signals(&set),
                        How::Unblock => thread.unblock_signals(&set),
                        How::SetMask => thread.set_signal_mask(set),
                    }
                }
                // Unblocking may make a process-shared pending signal deliverable.
                self.linux_process().pull_shared_pending_into(self.thread);
                Ok(())
            },
        )?;
        Ok(0)
    }

    /// Allows a process to define a new alternate signal stack
    /// and/or retrieve the state of an existing alternate signal stack
    pub fn sys_sigaltstack(
        &self,
        ss: UserInPtr<SignalStack>,
        mut old_ss: UserOutPtr<SignalStack>,
    ) -> SysResult {
        info!("sigaltstack: ss={:?}, old_ss={:?}", ss, old_ss);
        self.sigaltstack_with(
            ss.is_null(),
            || Ok(ss.read()?),
            |old| Ok(old_ss.write_if_not_null(old)?),
        )
    }

    /// `do_sigaltstack()`, with the structures left to the caller: a
    /// `struct sigaltstack` is twelve bytes to a 32-bit process and
    /// twenty-four here, and everything else is the same call. See
    /// [`Syscall::sigaction_with`] for why the split is at the structures.
    pub(crate) fn sigaltstack_with(
        &self,
        ss_is_null: bool,
        read_ss: impl FnOnce() -> LxResult<SignalStack>,
        write_old: impl FnOnce(SignalStack) -> Result<(), LxError>,
    ) -> SysResult {
        // `SS_ONSTACK` and `SS_DISABLE` come from the stack pointer the caller
        // is using right now, not from anything stored -- see
        // `SignalStack::as_reported_from`. Without this the flag was never set
        // by anyone, so `sigaltstack(NULL, &old)` always answered "no stack
        // installed" and the EPERM below could never fire.
        let sp = self
            .thread
            .with_context(|ctx| ctx.get_field(kernel_hal::context::UserContextField::StackPointer))
            .unwrap_or(0);
        let old = self
            .thread
            .lock_linux()
            .signal_alternate_stack
            .as_reported_from(sp);
        commit_and_report_old_with(old, write_old, || {
            if ss_is_null {
                return Ok(());
            }
            let ss = read_ss()?;
            check_sigaltstack(ss, old.flags.contains(SignalStackFlags::ONSTACK))?;
            // `SS_DISABLE` forgets the stack, it does not merely park it:
            // Linux zeroes `ss_sp`/`ss_size` here, so the next
            // `sigaltstack(NULL, &old)` reports nothing installed rather
            // than an address the program may already have freed.
            self.thread.lock_linux().signal_alternate_stack = ss.as_installed();
            Ok(())
        })?;
        Ok(0)
    }

    /// The `siginfo_t` of a signal this thread's process is sending:
    /// its pid and real uid, and how (`SI_TKILL`, `SI_QUEUE`).
    fn sent_by_me(
        &self,
        to: &Arc<zircon_object::task::Process>,
        signal: Signal,
        code: SignalCode,
    ) -> SigInfo {
        SigInfo::from_user(
            signal,
            pid_seen_by(to, self.zircon_process().id()),
            self.linux_process().credentials().ruid,
            code,
        )
    }

    /// The task a pid argument names in the caller's PID namespace
    /// (`find_vpid`): `0`, which names nobody, for one it cannot see.
    pub(crate) fn vpid(&self, nr: KoID) -> KoID {
        let lp = self.linux_process();
        if lp.pid_ns().is_initial() {
            return nr;
        }
        u32::try_from(nr)
            .ok()
            .and_then(|nr| lp.find_vpid(nr))
            .unwrap_or(0)
    }

    pub(crate) fn kill_context(&self, signal: Option<Signal>) -> KillContext {
        let caller = self.zircon_process().clone();
        let sid = linux_object::process::effective_sid(&caller);
        KillContext {
            credentials: self.linux_process().credentials(),
            caller,
            sid,
            signal,
        }
    }

    /// `check_kill_permission()` for one target process, with no delivery.
    pub(crate) fn may_signal_process(
        &self,
        cx: &KillContext,
        process: &Arc<zircon_object::task::Process>,
    ) -> LxResult<()> {
        let Some(linux) = process.try_linux() else {
            // A process whose Linux extension has already gone has no
            // credentials left to judge. `effective_pgid` tolerates the same
            // teardown race; refusing here would turn it into an EPERM.
            return Ok(());
        };
        LinuxProcess::may_signal(
            &cx.credentials,
            &linux.credentials(),
            process.id() == cx.caller.id(),
            linux_object::process::effective_sid(process) == cx.sid,
            cx.signal,
        )?;
        // `hook_task_kill`, after the credentials as `security_task_kill`
        // comes last: a domain that scopes signals reaches only processes in
        // it or nested in it, and its own thread group always.
        if process.id() != cx.caller.id() {
            if let Some(sub) = linux_object::landlock::current() {
                if !linux_object::landlock::may_signal(&sub, process) {
                    return Err(LxError::EPERM);
                }
            }
        }
        Ok(())
    }

    /// The gate, then the delivery, for one process: `kill(2)`, whose
    /// `siginfo_t` the kernel fills in itself.
    pub(crate) fn signal_one_process(
        &self,
        cx: &KillContext,
        process: &Arc<zircon_object::task::Process>,
    ) -> LxResult<()> {
        self.signal_one_process_with_info(cx, process, None)
    }

    /// The gate, then the delivery, for one process, with the `siginfo_t`
    /// the caller supplied (`rt_sigqueueinfo`, `pidfd_send_signal`) or the
    /// one `kill(2)` gets when it did not (`None`).
    pub(crate) fn signal_one_process_with_info(
        &self,
        cx: &KillContext,
        process: &Arc<zircon_object::task::Process>,
        info: Option<SigInfo>,
    ) -> LxResult<()> {
        self.may_signal_process(cx, process)?;
        deliver_to_process(cx, process, info)
    }

    /// The gate, then the delivery, for one thread of `process`:
    /// `pidfd_send_signal(2)` through a `PIDFD_THREAD` pidfd or with
    /// `PIDFD_SIGNAL_THREAD`, which is a `tgkill(2)` reached through a
    /// descriptor. `thread` is `None` for the leader, found by its pid, and a
    /// leader already gone takes nothing, as a zombie does. `info` is the
    /// caller's `siginfo_t`, else a `tkill`'s (`prepare_kill_siginfo` with
    /// `PIDTYPE_PID`: `SI_TKILL`).
    ///
    /// `SIGKILL` is the process's: `complete_signal()` takes it to the whole
    /// group wherever it lands, and through one thread it would skip the
    /// check that keeps it away from init.
    pub(crate) fn signal_one_thread_with_info(
        &self,
        cx: &KillContext,
        process: &Arc<zircon_object::task::Process>,
        thread: Option<&Arc<Thread>>,
        info: Option<SigInfo>,
    ) -> LxResult<()> {
        self.may_signal_process(cx, process)?;
        let signal = match cx.signal {
            None => return Ok(()),
            Some(Signal::SIGKILL) => return deliver_to_process(cx, process, info),
            Some(signal) => signal,
        };
        let leader = || {
            process
                .get_child(process.id())
                .ok()
                .and_then(|obj| obj.downcast_arc::<Thread>().ok())
        };
        if let Some(thread) = thread.cloned().or_else(leader) {
            let info = info.unwrap_or_else(|| self.sent_by_me(process, signal, SignalCode::TKILL));
            queue_signal_to_thread(&thread, signal, info)?;
        }
        Ok(())
    }

    /// `kill(pid, sig)` with a positive pid.
    ///
    /// A zombie is a valid target until it is reaped, for whoever may signal
    /// it: Linux delivers nothing and returns 0. Firefox's parent logged
    /// "failed to send SIGKILL to process N" for every content process it
    /// had already seen die, and its profile lock's `kill(pid, 0)` probe
    /// treats ESRCH as "stale lock" but any other answer as "still running".
    fn signal_pid(&self, cx: &KillContext, pid: KoID) -> LxResult<()> {
        // A thread id names its process, as on Linux; see `process_of_thread`
        // for why that is every `kill(gettid())`.
        let process = linux_object::process::find_task(pid)
            .or_else(|| linux_object::process::process_of_thread(pid))
            .ok_or(LxError::ESRCH)?;
        self.signal_one_process(cx, &process)
    }

    /// `__kill_pgrp_info()`: `kill(0, sig)` and `kill(-pgid, sig)` reach
    /// EVERY process of the group, not its leader.
    ///
    /// The group is the one `send_signal_to_pgrp` walks for Ctrl-C, by the
    /// same `effective_pgid`. The walk is written out again here rather than
    /// shared because a signal sent by a process has a sender to judge and
    /// one sent by a terminal has none.
    ///
    /// `info` is the caller's `siginfo_t` for `pidfd_send_signal(2)` with
    /// `PIDFD_SIGNAL_PROCESS_GROUP`, `None` for a `kill(2)`.
    pub(crate) fn signal_group(
        &self,
        cx: &KillContext,
        pgid: KoID,
        info: Option<SigInfo>,
    ) -> LxResult<()> {
        let mut result: LxResult<()> = Err(LxError::ESRCH);
        for process in linux_object::process::all_live_processes() {
            if linux_object::process::effective_pgid(&process) != pgid {
                continue;
            }
            let one = self.signal_one_process_with_info(cx, &process, info);
            result = LinuxProcess::fold_group_signal(result, one);
        }
        result
    }

    /// `kill(-1, sig)` reaches every process EXCEPT the caller and init
    /// (PID 1), as on Linux. The old code included the caller: a previous
    /// eclipse-init shutdown() did `kill(-1, SIGTERM)`, a grace sleep,
    /// `kill(-1, SIGKILL)` and only then reboot(2), so PID 1 killed itself
    /// and never reached reboot(2). Init no longer broadcasts; it
    /// force-reboots like busybox `reboot -f`.
    fn signal_broadcast(&self, cx: &KillContext) -> LxResult<()> {
        let mut counted = false;
        let mut result: LxResult<()> = Ok(());
        let me = self.linux_process();
        let own_ns = !me.pid_ns().is_initial();
        for process in linux_object::process::all_live_processes() {
            if process.id() == cx.caller.id() || process.id() == linux_object::process::INIT_PID {
                continue;
            }
            // Inside a PID namespace: only what it sees, but its init
            // (`task_pid_vnr(p) > 1`).
            if own_ns && me.pid_vnr(process.id()) <= 1 {
                continue;
            }
            counted = true;
            let one = self.signal_one_process(cx, &process);
            result = LinuxProcess::fold_broadcast_signal(result, one);
        }
        if counted {
            result
        } else {
            Err(LxError::ESRCH)
        }
    }

    /// Send a signal to a process specified by pid
    pub fn sys_kill(&self, pid: isize, signum: usize) -> SysResult {
        // `None` is signal 0: deliver nothing, but still report whether the
        // target exists. An invalid number is judged by
        // `check_kill_permission`, which runs only on a task that was found:
        // a pid that names nobody is ESRCH whatever the number.
        let signal =
            Signal::from_syscall_arg(signum).map_err(|e| match kill_target(pid_arg(pid)) {
                SendTarget::Pid(pid) if !task_exists(self.vpid(pid)) => LxError::ESRCH,
                _ => e,
            })?;
        info!(
            "kill: thread {} kill process {} with signal {:?}",
            self.thread.id(),
            pid,
            signal
        );
        let cx = self.kill_context(signal);
        match kill_target(pid_arg(pid)) {
            SendTarget::Pid(pid) => self.signal_pid(&cx, self.vpid(pid)),
            SendTarget::EveryProcessInGroup => {
                self.signal_group(&cx, linux_object::process::effective_pgid(&cx.caller), None)
            }
            SendTarget::EveryProcessInGroupByPID(pgid) => {
                self.signal_group(&cx, self.vpid(pgid), None)
            }
            SendTarget::EveryProcess => self.signal_broadcast(&cx),
        }
        .map(|_| 0)
    }

    /// Send a signal to a thread specified by tid
    pub fn sys_tkill(&mut self, tid: usize, signum: usize) -> SysResult {
        let tid = self.vpid(single_task_id(tid)?);
        // `do_send_specific`: no such thread is ESRCH before the number is
        // looked at.
        let signal = Signal::from_syscall_arg(signum).map_err(|e| {
            if task_exists(tid) {
                e
            } else {
                LxError::ESRCH
            }
        })?;
        info!(
            "tkill: thread {} kill thread {} with signal {:?}",
            self.thread.id(),
            tid,
            signum
        );
        // `find_task_by_vpid(tid)`: anywhere on the machine, not only in the
        // caller's own process, which is where it was looked for before --
        // a `tkill` at another process's thread answered `ESRCH`. Home first,
        // because that is where nearly every `tkill` points and it costs no
        // census walk.
        let own = self.zircon_process().clone();
        let found = own
            .get_child(tid)
            .ok()
            .and_then(|obj| obj.downcast_arc::<Thread>().ok())
            .map(|thread| (own.clone(), thread))
            .or_else(|| linux_object::process::find_thread(tid));
        let Some((process, thread)) = found else {
            // A process that has exited and not been reaped is still a task:
            // its leader, whose tid is the pid. `do_send_specific` finds it,
            // asks `check_kill_permission`, and the signal does nothing. The
            // same goes for a leader that has exited before the rest of its
            // process, whose pid this also finds.
            let zombie = linux_object::process::find_task(tid).ok_or(LxError::ESRCH)?;
            self.may_signal_process(&self.kill_context(signal), &zombie)?;
            return Ok(0);
        };
        // `do_send_specific()` -> `check_kill_permission()`, as for `tgkill`;
        // the caller's own threads always pass it.
        self.may_signal_process(&self.kill_context(signal), &process)?;
        // tkill(tid, 0) probes the thread and delivers nothing.
        if let Some(signal) = signal {
            let info = self.sent_by_me(&process, signal, SignalCode::TKILL);
            queue_signal_to_thread(&thread, signal, info)?;
        }
        Ok(0)
    }

    /// Send a signal to thread `tid` of process `tgid`, wherever on the
    /// machine that process is.
    ///
    /// This one reaches into ANOTHER process, so `check_kill_permission()`
    /// applies exactly as it does to `kill(2)` -- and to `tkill(2)` next door,
    /// which reaches as far.
    pub fn sys_tgkill(&mut self, tgid: usize, tid: usize, signum: usize) -> SysResult {
        let tgid = self.vpid(single_task_id(tgid)?);
        let tid = self.vpid(single_task_id(tid)?);
        // As `tkill`: the thread is found first (`do_send_specific`).
        let signal =
            Signal::from_syscall_arg(signum).map_err(|e| match specific_task(tgid, tid) {
                Err(found) => found,
                Ok(_) => e,
            })?;
        info!(
            "tgkill: thread {} kill thread {} in process {} with signal {:?}",
            self.thread.id(),
            tid,
            tgid,
            signum
        );
        let (process, thread) = specific_task(tgid, tid)?;
        self.may_signal_process(&self.kill_context(signal), &process)?;
        // tgkill(tgid, tid, 0) probes the thread and delivers nothing.
        if let (Some(signal), Some(thread)) = (signal, thread) {
            let info = self.sent_by_me(&process, signal, SignalCode::TKILL);
            queue_signal_to_thread(&thread, signal, info)?;
        }
        Ok(0)
    }

    /// Return from handling some signal
    pub fn sys_rt_sigreturn(&mut self) -> SysResult {
        self.sigreturn_from(false)
    }

    /// `sigreturn` (i386 119), the pre-POSIX one, which returns from the
    /// **old** frame --- the one an action without `SA_SIGINFO` is given.
    ///
    /// It is a different syscall in Linux and not a flag on this one for the
    /// same reason it is a different frame: the two carry the registers at
    /// different offsets and are returned from at stack pointers four bytes
    /// apart, and the program knows which it has. There is no native twin: a
    /// 64-bit process has only `rt_sigreturn`, and musl on x86_64 has only
    /// `__restore_rt`.
    pub fn sys_sigreturn(&mut self) -> SysResult {
        self.sigreturn_from(true)
    }

    /// The body of both: find the frame this stack pointer belongs to and
    /// restore the registers it saved.
    ///
    /// `old_frame` says which of i386's two frames the program is returning
    /// from, which is which syscall it made --- the number is the only thing
    /// that says it, both frames being found by the same stack pointer.
    ///
    /// And the two are checked against each other, because a program can ask
    /// to return from a frame the kernel did not push: the frame it did push
    /// records whether it had a `siginfo`, and the mismatch is `EINVAL`. That
    /// is one place this is deliberately stricter than Linux, which reads the
    /// frame out of user memory with `__get_user` and hands a mismatched
    /// program a `sigcontext` read out of the middle of a `ucontext`. Here the
    /// read is a plain dereference of an address the kernel stored, so the
    /// mismatch has to be refused rather than read: an old frame's `siginfo`
    /// slot is **zero**, and the `rt_` path would dereference it.
    fn sigreturn_from(&mut self, old_frame: bool) -> SysResult {
        info!(
            "sigreturn: thread {} returns from handling the signal",
            self.thread.id()
        );
        // The frame this `sigreturn` returns from is the one its stack
        // pointer is at, as in Linux: with handlers nested, or left with
        // `siglongjmp`, the most recent frame need not be it.
        let sp = self
            .thread
            .with_context(|ctx| ctx.get_field(kernel_hal::context::UserContextField::StackPointer))
            .map_err(|_| LxError::EINVAL)?;
        let (old_ctx, siginfo_ptr, uctx_ptr) = match self.thread.fetch_backup_context(sp) {
            Some(v) => v,
            None => return Err(LxError::EINVAL),
        };
        // Which of the two frames is at that stack pointer: an old frame has
        // no `siginfo`, so its slot is zero and no frame with one can look
        // like it.
        if old_frame != (siginfo_ptr == 0) {
            warn!(
                "sigreturn: thread {} asked to return from the {} frame and is on the other one",
                self.thread.id(),
                if old_frame { "old" } else { "rt_" },
            );
            return Err(LxError::EINVAL);
        }
        // Which frame is at those two addresses is a property of the
        // PROCESS, not of the call: a 32-bit program reaches this through
        // i386 number 173 and a native one through 15, and both arrive here.
        // Reading the native `ucontext` out of a 116-byte one would restore
        // the interrupted registers from 820 bytes past the end of the frame.
        let narrow = self.narrow_abi();
        self.thread
            .with_context(|ctx| -> Result<(), LxError> {
                let mut linux = self.thread.lock_linux();
                #[cfg(target_arch = "x86_64")]
                if old_frame {
                    // `uctx_ptr` is where the frame's `sigcontext_32` is: an
                    // old frame has no `ucontext` to point at, and the slot
                    // that would hold the `siginfo` is zero.
                    //
                    // This can fail, as the other two can: each reads its
                    // frame through a checked access, so a
                    // handler that unmapped its own stack gets an error here
                    // instead of taking the machine down. Nothing is restored
                    // in that case, so the thread is left as it was.
                    return linux.restore_after_an_old_handler32(ctx, &old_ctx, uctx_ptr);
                }
                #[cfg(not(target_arch = "x86_64"))]
                let _ = old_frame;
                linux.restore_after_a_handler(ctx, &old_ctx, siginfo_ptr, uctx_ptr, narrow)
            })
            .map_err(|_| LxError::EINVAL)??;
        // sigreturn has no return value of its own: the generic syscall-return
        // path writes our result into rax AFTER the context restore above, so
        // returning a fixed 0 would clobber the interrupted syscall's restored
        // result. Observed: a SIGWINCH handler returning into a just-completed
        // read(2) turned its rax=1 into 0 — busybox lineedit took the 0 as
        // EOF and the shell exited the moment foot resized its window. Return
        // the restored rax so the generic write-back is a no-op.
        let rax = self
            .thread
            .with_context(|ctx| ctx.get_field(kernel_hal::context::UserContextField::ReturnValue))
            .map_err(|_| LxError::EINVAL)?;
        Ok(rax)
    }

    /// Temporarily replace the signal mask of the calling thread with `mask`
    /// and suspend the thread until a signal is delivered whose action is to
    /// invoke a handler or to terminate the process.
    ///
    /// Always returns `-EINTR` once a signal is delivered. The original mask is
    /// restored after the handler returns, via the saved-mask mechanism in
    /// `LinuxThread` (see `handle_signal`).
    pub async fn sys_rt_sigsuspend(
        &mut self,
        mask: UserInPtr<Sigset>,
        sigsetsize: usize,
    ) -> SysResult {
        check_sigsetsize(sigsetsize)?;
        // The same alignment form: see `sys_rt_sigprocmask` above.
        let newmask = crate::narrow::wide_get_unaligned(self.narrow_abi(), &mask)?;
        info!(
            "rt_sigsuspend: mask={:#x}, thread={}",
            newmask.val(),
            self.thread.id()
        );
        // Install the temporary mask and remember the previous one so it is
        // restored once the awakening signal handler returns.
        {
            let mut thread = self.thread.lock_linux();
            let old_mask = thread.signal_mask();
            // Drops SIGKILL and SIGSTOP, which can never be blocked.
            thread.set_signal_mask(newmask);
            thread.saved_sigmask = Some(old_mask);
        }
        self.linux_process().pull_shared_pending_into(self.thread);
        // Block until a signal becomes deliverable under the temporary mask
        // (or the thread/process is being torn down). `check_signals` reports
        // this as `EINTR`, which is exactly the return value `sigsuspend` owes
        // its caller.
        Err(linux_object::process::wait_for_signal(self.thread).await)
    }

    /// Suspend the calling thread until a signal is delivered that either
    /// terminates the process or causes a signal handler to be invoked.
    ///
    /// Always returns `-EINTR`.
    pub async fn sys_pause(&mut self) -> SysResult {
        info!("pause: thread {}", self.thread.id());
        Err(linux_object::process::wait_for_signal(self.thread).await)
    }

    /// Examine the set of signals that are pending for delivery to the calling
    /// thread — raised while blocked and not yet delivered (see sigpending(2)).
    pub fn sys_rt_sigpending(&self, mut set: UserOutPtr<Sigset>, sigsetsize: usize) -> SysResult {
        // The one sigset call that takes a SHORT size: `rt_sigpending` only
        // refuses one larger than the kernel's set, and copies out
        // `sigsetsize` bytes of it (`copy_to_user(uset, &set, sigsetsize)`).
        if sigsetsize > core::mem::size_of::<Sigset>() {
            return Err(LxError::EINVAL);
        }
        let thread = self.thread.lock_linux();
        // Pending here means "sent but withheld by the mask": what is both in
        // the undelivered set and currently blocked. Unblocked entries are on
        // their way to delivery and are not reported, matching Linux.
        // Process-directed bits live on `shared_pending` until a thread pulls
        // them; omit them and a mask-blocked `kill` is invisible to sigpending.
        let shared = self.linux_process().shared_pending().val();
        let pending = Sigset::new((thread.signals.val() | shared) & thread.signal_mask().val());
        drop(thread);
        info!("rt_sigpending: pending={:#x}", pending.val());
        if sigsetsize < core::mem::size_of::<Sigset>() {
            let bytes = pending.val().to_ne_bytes();
            let mut out: UserOutPtr<u8> = set.as_addr().into();
            out.write_array(&bytes[..sigsetsize])?;
            return Ok(0);
        }
        // The same alignment form: see `sys_rt_sigprocmask` above.
        crate::narrow::wide_put_unaligned(self.narrow_abi(), &mut set, pending)?;
        Ok(0)
    }

    /// Queue a signal plus caller-filled `siginfo` to a process
    /// (see rt_sigqueueinfo(2); the libc wrapper is `sigqueue(3)`).
    ///
    /// The caller's `siginfo_t` is what gets delivered (see
    /// [`queued_from_user`]): a handler with `SA_SIGINFO`, a `sigwaitinfo`
    /// or a signalfd reads the `si_value` that `sigqueue(pid, sig, value)`
    /// sent. The previous behaviour returned success while dropping the
    /// signal entirely, and then delivered it as a plain `kill(2)`.
    pub fn sys_rt_sigqueueinfo(
        &self,
        pid: usize,
        signum: usize,
        info: UserInPtr<SigInfo>,
    ) -> SysResult {
        // Not `info.read()`: a 32-bit caller's `siginfo_t` has its union four
        // bytes earlier and its `si_value` four bytes wide, and it aligns to
        // 4. Reading it typed took the caller's `si_uid` as its `si_pid` ---
        // and answered `EFAULT` outright to half the addresses it can pass.
        let user = crate::narrow::siginfo::siginfo_get(self.narrow_abi(), &info)?;
        info!(
            "rt_sigqueueinfo: pid={}, sig={}, si_code={}",
            pid, signum, user.code.0
        );
        let pid = pid_arg(pid as isize);
        // `task_pid_vnr(current) != pid`: Linux compares against the CALLER'S
        // TID, not its process id. For a leader the two are the same number;
        // for any other thread, naming its own process with a forged code is
        // refused, and naming its own tid is allowed.
        let own_tid = self.linux_process().pid_vnr(self.thread.id());
        if !may_queue_siginfo(user.code.0, pid as i64 == own_tid as i64) {
            return Err(LxError::EPERM);
        }
        // `kill_proc_info()` looks the pid up as `kill(2)` does: a thread id
        // names its process.
        let koid = if pid > 0 { self.vpid(pid as KoID) } else { 0 };
        let process = linux_object::process::find_task(koid)
            .or_else(|| linux_object::process::process_of_thread(koid))
            .ok_or(LxError::ESRCH)?;
        // `kill_proc_info()`, the same one `kill(2)` walks into: the
        // credentials, then the delivery -- including the refusal to end init
        // from another process, which this syscall used to bypass by calling
        // `Process::exit` straight out. The signal number is parsed after the
        // target is found so that `ESRCH` keeps winning over `EINVAL`, as it
        // did before.
        let signal = Signal::from_syscall_arg(signum)?;
        let info = signal.map(|sig| queued_from_user(sig, user));
        self.signal_one_process_with_info(&self.kill_context(signal), &process, info)
            .map(|_| 0)
    }

    /// Queue a signal plus `siginfo` to a specific thread of a thread group
    /// (see rt_tgsigqueueinfo(2); backs `pthread_sigqueue(3)`).
    pub fn sys_rt_tgsigqueueinfo(
        &self,
        tgid: usize,
        tid: usize,
        signum: usize,
        info: UserInPtr<SigInfo>,
    ) -> SysResult {
        // Same reading as the 178 above, and for the same two reasons.
        let user = crate::narrow::siginfo::siginfo_get(self.narrow_abi(), &info)?;
        info!(
            "rt_tgsigqueueinfo: tgid={}, tid={}, sig={}, si_code={}",
            tgid, tid, signum, user.code.0
        );
        let tgid = self.vpid(single_task_id(tgid)?);
        let tid = self.vpid(single_task_id(tid)?);
        // The target THREAD, not its thread group: forging an `si_code` at a
        // sibling thread is forging it at somebody else, and asking about the
        // group let that through.
        if !may_queue_siginfo(user.code.0, tid == self.thread.id()) {
            return Err(LxError::EPERM);
        }
        let (process, thread) = specific_task(tgid, tid)?;
        let signal = Signal::from_syscall_arg(signum)?;
        // `do_send_specific()`, which is `tgkill`'s own path: the credentials
        // of the thread GROUP, since a thread has none of its own.
        self.may_signal_process(&self.kill_context(signal), &process)?;
        // rt_tgsigqueueinfo(tgid, tid, 0) probes and delivers nothing -- but
        // it is refused just the same, so it cannot report the existence of a
        // thread you may not signal.
        if let (Some(signal), Some(thread)) = (signal, thread) {
            queue_signal_to_thread(&thread, signal, queued_from_user(signal, user))?;
        }
        Ok(0)
    }

    /// Synchronously wait for one of the signals in `set` to become pending,
    /// dequeue it, and return its number — *without* invoking its handler.
    ///
    /// The caller is expected (POSIX) to have blocked the signals in `set`; a
    /// blocked signal is still queued to the thread's pending set when sent, and
    /// this call is what consumes it. Returns the signal number on success,
    /// `-EAGAIN` if `timeout` elapses with nothing delivered, and `-EINTR` if an
    /// unblocked signal *outside* `set` interrupts the wait.
    ///
    /// busybox `init` (PID 1) parks here between reaping children; while this
    /// was unimplemented it spun, flooding the log with
    /// `unknown syscall: RT_SIGTIMEDWAIT`.
    pub async fn sys_rt_sigtimedwait(
        &mut self,
        set: UserInPtr<Sigset>,
        info: UserOutPtr<SigInfo>,
        timeout: UserInPtr<TimeSpec>,
        sigsetsize: usize,
    ) -> SysResult {
        self.rt_sigtimedwait_at(set, info, timeout, sigsetsize, self.narrow_abi())
            .await
    }

    /// The core both `rt_sigtimedwait` (native 177 / i386's 177) and
    /// `rt_sigtimedwait_time64` (i386's 421) reach, with the width of the
    /// `struct timespec` handed in rather than asked of the process.
    ///
    /// The **third** call of this layer that is in both of its rules at once,
    /// after `utimensat_time64` and `pselect6`, and the first where the two
    /// structures go in opposite directions:
    ///
    /// | | whose width |
    /// |---|---|
    /// | the `struct timespec` timeout, inwards | the **number**'s |
    /// | the `siginfo_t`, outwards | the **process**'s |
    ///
    /// So the parameter is `timeout_abi32` and names only the timeout; the
    /// `siginfo_t` asks `self.narrow_abi()` below, because a `compat_siginfo`
    /// is what a 32-bit process reads whichever number it came in by.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn rt_sigtimedwait_at(
        &mut self,
        set: UserInPtr<Sigset>,
        mut info: UserOutPtr<SigInfo>,
        timeout: UserInPtr<TimeSpec>,
        sigsetsize: usize,
        timeout_abi32: bool,
    ) -> SysResult {
        check_sigsetsize(sigsetsize)?;
        // Not `set.read()`: a `Sigset` is a `u64`, so the typed read demands
        // an 8-aligned address, and an i386 `sigset_t` is
        // `unsigned long sig[2]`, which aligns to **4**. A 32-bit program's
        // waited-for set can therefore sit at an address congruent to 4
        // modulo 8 --- and Linux reads it. This is the same alignment form of
        // the trap `install_temp_sigmask` below already handles, and the
        // reason this read is the width of the PROCESS and not of the number:
        // the SIZE does not change with either, only whether the address may
        // be 4-aligned.
        let mut waitset = crate::narrow::wide_get_unaligned(self.narrow_abi(), &set)?;
        // SIGKILL/SIGSTOP can never be caught or waited for.
        waitset.remove(Signal::SIGKILL);
        waitset.remove(Signal::SIGSTOP);
        // A null `timeout` means wait indefinitely; otherwise resolve the
        // monotonic deadline once, up front.
        let deadline = if timeout.is_null() {
            None
        } else {
            let dur = crate::narrow::narrow_get(timeout_abi32, &timeout)?.try_into_duration()?;
            // Saturating: adding a `Duration` panics on overflow, and this
            // one comes from userspace.
            Some(kernel_hal::timer::timer_now().saturating_add(dur))
        };
        info!(
            "rt_sigtimedwait: set={:#x}, timeout={:?}, thread={}",
            waitset.val(),
            deadline,
            self.thread.id()
        );
        let (sig, si) = sigtimedwait_on(self.thread, waitset, deadline).await?;
        // With what came with it: who sent it, which child it is about.
        // `sigwaitinfo(3)` is how a program asks for that.
        // A 32-bit caller gets a `compat_siginfo`: the same 128 bytes, but
        // the union starts at byte 12 and not 16, so copying the native ones
        // across would hand it its own padding as `si_pid`. See
        // [`crate::narrow::siginfo`], which is also what the two inward
        // directions of `rt_sigqueueinfo` go through.
        crate::narrow::siginfo::siginfo_put_if_not_null(self.narrow_abi(), &mut info, si)?;
        Ok(sig as usize)
    }

    /// Install a temporary blocked-signal mask for wait syscalls that take a
    /// sigmask (`ppoll`, `pselect6`, `epoll_pwait`).
    ///
    /// Returns `None` when `sigmask` is null (no change). On a normal return the
    /// guard restores the previous mask; on `EINTR` the caller must call
    /// [`TempSigmaskGuard::keep_for_signal`] so the temporary mask stays in
    /// effect until `handle_signal` claims `saved_sigmask` for the frame
    /// (same contract as `rt_sigsuspend`).
    pub(crate) fn install_temp_sigmask(
        &self,
        sigmask: UserInPtr<Sigset>,
        sigsetsize: usize,
    ) -> Result<Option<TempSigmaskGuard>, LxError> {
        if sigmask.is_null() {
            return Ok(None);
        }
        check_sigsetsize(sigsetsize)?;
        // `Sigset` is a `u64`, so the typed read requires an 8-aligned
        // destination. An i386 `sigset_t` is `unsigned long sig[2]`, which
        // aligns to **4**, so a 32-bit program's mask can legitimately sit at
        // an address congruent to 4 modulo 8 and Linux reads it. Measured on
        // this container's Linux: an i386 `ppoll` with its mask at
        // `0x0804a02c` answers 0. See [`crate::narrow`] for the three forms
        // of this trap; this is the third one, where only the alignment
        // differs.
        let newmask = crate::narrow::wide_get_unaligned(self.narrow_abi(), &sigmask)?;
        let thread = alloc::sync::Arc::clone(self.thread);
        let old = {
            let mut lt = thread.lock_linux();
            let old = lt.signal_mask();
            // Drops SIGKILL and SIGSTOP, which can never be blocked.
            lt.set_signal_mask(newmask);
            lt.saved_sigmask = Some(old);
            old
        };
        self.linux_process().pull_shared_pending_into(&thread);
        Ok(Some(TempSigmaskGuard {
            thread,
            old,
            restore: true,
        }))
    }
}

/// RAII restore for [`Syscall::install_temp_sigmask`].
///
/// Holds an owned `Arc<Thread>` so it does not borrow `Syscall` across the
/// subsequent `&mut self` wait call.
pub(crate) struct TempSigmaskGuard {
    thread: alloc::sync::Arc<Thread>,
    old: Sigset,
    restore: bool,
}

impl TempSigmaskGuard {
    /// Leave the temporary mask in place after `EINTR` so a pending signal can
    /// still be delivered under it; `saved_sigmask` then restores `old` via
    /// `sigreturn`.
    pub(crate) fn keep_for_signal(&mut self) {
        self.restore = false;
    }
}

impl Drop for TempSigmaskGuard {
    fn drop(&mut self) {
        if !self.restore {
            return;
        }
        let mut thread = self.thread.lock_linux();
        // If a signal already claimed `saved_sigmask` for its frame, leave the
        // mask alone — `sigreturn` will reinstate `old`.
        if thread.saved_sigmask.is_some() {
            thread.set_signal_mask(self.old);
            thread.saved_sigmask = None;
        }
    }
}

/// The signal syscalls had no tests at all, and they are the path by which one
/// program interrupts, stops or ends another: a shell's Ctrl-C, a compositor's
/// signalfd, a runtime's `pthread_kill`, an init's shutdown.
///
/// Everything below is a pure decision lifted out of a syscall body, so it can
/// be exercised without a thread, a process or a job.
#[cfg(test)]
mod zombie_tests;

#[cfg(test)]
mod exited_leader_tests;

#[cfg(test)]
mod queue_tests;

#[cfg(test)]
mod sigaction_query_tests {
    //! Asking for the disposition of `SIGKILL` and `SIGSTOP`.

    use super::*;

    /// A query (null `act`) of the two kernel-only signals is allowed; setting
    /// them is not; every other signal is fine either way.
    #[test]
    fn kill_and_stop_can_be_asked_about_but_not_set() {
        for sig in [Signal::SIGKILL, Signal::SIGSTOP] {
            assert!(sigaction_refused(sig, false), "{:?} set", sig);
            assert!(!sigaction_refused(sig, true), "{:?} query", sig);
        }
        for sig in [Signal::SIGINT, Signal::SIGCHLD, Signal::SIGSEGV] {
            assert!(!sigaction_refused(sig, false), "{:?}", sig);
            assert!(!sigaction_refused(sig, true), "{:?}", sig);
        }
    }
}

#[cfg(test)]
mod signal_tests {
    use super::*;
    use linux_object::signal::{MIN_SIGSTACK_SIZE, VALID_SIGSTACK_FLAGS};

    /// `pid_t` in a register, the way a caller leaves it there.
    fn reg(value: i32) -> usize {
        value as u32 as usize
    }

    // ---- pid_t is an `int` -------------------------------------------------

    #[test]
    fn the_high_half_of_the_register_is_dropped_the_way_linux_drops_it() {
        // `SYSCALL_DEFINE2(kill, pid_t, pid, int, sig)` casts the register to
        // `int` before anything looks at it, so rubbish in the high half
        // cannot change which process is named.
        assert_eq!(pid_arg(0xdead_beef_0000_0001u64 as isize), 1);
        assert_eq!(pid_arg(0x0000_0001_0000_002au64 as isize), 42);
    }

    // ---- how wide the caller says its sigset_t is --------------------------

    /// The width every syscall that takes a `sigset_t` demands. It is the one
    /// thing that keeps a libc built against a different `_NSIG` from having
    /// eight bytes read out of a four-byte object -- and `signalfd4`, the
    /// eighth caller, was not asking: it named the argument `_sizemask` and
    /// read eight bytes whatever the caller said.
    #[test]
    fn the_only_sigset_width_this_kernel_takes_is_its_own() {
        assert_eq!(check_sigsetsize(8), Ok(()));
        assert_eq!(core::mem::size_of::<Sigset>(), 8);
    }

    #[test]
    fn any_other_width_is_einval() {
        for n in [0usize, 1, 4, 7, 9, 16, 128, usize::MAX] {
            assert_eq!(
                check_sigsetsize(n),
                Err(LxError::EINVAL),
                "sigsetsize={}",
                n
            );
        }
    }

    #[test]
    fn a_broadcast_that_arrived_in_a_32_bit_slot_is_still_a_broadcast() {
        // A caller that keeps its pid in 32 bits puts 0xffff_ffff in the
        // register for `kill(-1, sig)`. Read as 64 bits that is 4294967295, a
        // pid that cannot exist, so the broadcast became an `ESRCH` — and a
        // shutdown that signals every process signalled none.
        assert_eq!(pid_arg(0xffff_ffffu32 as isize), -1);
        assert_eq!(
            kill_target(pid_arg(0xffff_ffffu32 as isize)),
            SendTarget::EveryProcess
        );
    }

    #[test]
    fn a_process_group_sent_to_in_a_32_bit_slot_is_still_that_group() {
        // `kill(-pgid, sig)` is how a shell signals a job.
        assert_eq!(
            kill_target(pid_arg(reg(-42) as isize)),
            SendTarget::EveryProcessInGroupByPID(42)
        );
    }

    // ---- which of the four targets a pid names -----------------------------

    #[test]
    fn a_positive_pid_names_one_process() {
        assert_eq!(kill_target(1), SendTarget::Pid(1));
        assert_eq!(kill_target(4321), SendTarget::Pid(4321));
        assert_eq!(kill_target(i32::MAX), SendTarget::Pid(i32::MAX as KoID));
    }

    #[test]
    fn zero_is_the_callers_own_group_and_minus_one_is_everyone() {
        assert_eq!(kill_target(0), SendTarget::EveryProcessInGroup);
        assert_eq!(kill_target(-1), SendTarget::EveryProcess);
    }

    #[test]
    fn anything_below_minus_one_is_the_group_it_names() {
        assert_eq!(kill_target(-2), SendTarget::EveryProcessInGroupByPID(2));
        assert_eq!(
            kill_target(-4321),
            SendTarget::EveryProcessInGroupByPID(4321)
        );
    }

    #[test]
    fn the_most_negative_pid_has_no_positive_counterpart() {
        // `-p` on `i32::MIN` overflows. The old code negated the full register
        // instead, so `kill(isize::MIN, SIGTERM)` — twelve bytes of syscall
        // from any process — overflowed the negation. `unsigned_abs` is what
        // makes this total, and narrowing to `pid_t` first is what makes
        // `unsigned_abs` enough.
        assert_eq!(
            kill_target(i32::MIN),
            SendTarget::EveryProcessInGroupByPID(2_147_483_648)
        );
    }

    #[test]
    fn every_pid_names_some_target() {
        // No arm of `kill(2)` may be unreachable: the old `match` ended in
        // `_ => unimplemented!()`, which is a panic wearing a different word.
        for pid in [i32::MIN, i32::MIN + 1, -2, -1, 0, 1, 2, i32::MAX] {
            let _ = kill_target(pid);
        }
    }

    // ---- tkill/tgkill take a single task -----------------------------------

    #[test]
    fn a_thread_id_of_zero_is_a_malformed_call_not_a_missing_thread() {
        // tkill(2): "This is only valid for single tasks", and Linux answers
        // EINVAL before it looks anything up. A zero id used to reach the
        // lookup and come back ESRCH, which says the thread died.
        assert_eq!(single_task_id(0), Err(LxError::EINVAL));
    }

    #[test]
    fn a_negative_thread_id_is_refused_rather_than_looked_up() {
        for tid in [-1, -2, -4321, i32::MIN] {
            assert_eq!(
                single_task_id(reg(tid)),
                Err(LxError::EINVAL),
                "tkill({}, ..) must be EINVAL",
                tid
            );
        }
    }

    #[test]
    fn a_thread_id_survives_the_high_half_of_the_register() {
        assert_eq!(single_task_id(0xffff_ffff_0000_002a), Ok(42));
        assert_eq!(single_task_id(0x0000_0001_0000_0001), Ok(1));
    }

    #[test]
    fn a_positive_thread_id_passes_through_unchanged() {
        assert_eq!(single_task_id(1), Ok(1));
        assert_eq!(single_task_id(42), Ok(42));
        assert_eq!(single_task_id(i32::MAX as usize), Ok(i32::MAX as KoID));
    }

    #[test]
    fn the_first_id_that_does_not_fit_in_an_int_is_refused() {
        // 0x8000_0000 is `i32::MIN` once the register is read as the `int` it
        // is, so it is not a huge valid tid: it is a negative one.
        assert_eq!(single_task_id(0x8000_0000), Err(LxError::EINVAL));
    }

    // ---- the init guard, which only one of two syscalls had ----------------

    #[test]
    fn init_is_pid_one() {
        // Asserted against the literal, not against itself: the number is the
        // ABI's, and a test built from the constant moves with it.
        assert_eq!(linux_object::process::INIT_PID, 1);
    }

    #[test]
    fn init_cannot_be_killed_from_another_process() {
        // `kill -9 1` from a root shell removed the supervisor, after which
        // nothing restarts services and nothing shuts the machine down.
        assert_eq!(sigkill_outcome(1234, 1), KillOutcome::IgnoredForInit);
    }

    #[test]
    fn init_cannot_end_itself_with_sigkill_either() {
        // Init is `SIGNAL_UNKILLABLE`: `sig_task_ignored()` drops a SIG_DFL
        // signal for it unless the send is forced, and a `kill(2)` from
        // init's own namespace is not, even when init sends it to itself.
        // Init leaves by `exit(2)`.
        assert_eq!(sigkill_outcome(1, 1), KillOutcome::IgnoredForInit);
    }

    #[test]
    fn a_process_that_kills_itself_ends_the_caller() {
        // Not the same as killing a stranger: the current process has to come
        // down through the calling thread.
        assert_eq!(sigkill_outcome(77, 77), KillOutcome::Caller);
    }

    #[test]
    fn an_ordinary_process_is_killed() {
        assert_eq!(sigkill_outcome(77, 1234), KillOutcome::Target);
    }

    // ---- who may forge an si_code ------------------------------------------

    #[test]
    fn si_tkill_is_minus_six() {
        // Also from the ABI, so also asserted against the literal.
        assert_eq!(SI_TKILL, -6);
    }

    #[test]
    fn a_kernel_code_cannot_be_forged_at_another_process() {
        // si_code >= 0 is the kernel's half of the space: SI_USER (0),
        // SI_KERNEL (0x80). rt_sigqueueinfo(2) answers EPERM.
        assert!(!may_queue_siginfo(0, false));
        assert!(!may_queue_siginfo(0x80, false));
        assert!(!may_queue_siginfo(i32::MAX, false));
    }

    #[test]
    fn a_tkill_cannot_be_impersonated_at_another_process() {
        // SI_TKILL is negative but still refused: it would claim the signal
        // came from a tkill, which carries the sender's identity.
        assert!(!may_queue_siginfo(SI_TKILL, false));
    }

    #[test]
    fn si_queue_is_exactly_what_sigqueue_is_for() {
        // SI_QUEUE is -1. Refusing it would break sigqueue(3) itself.
        assert!(may_queue_siginfo(-1, false));
        assert!(may_queue_siginfo(-2, false));
        assert!(may_queue_siginfo(i32::MIN, false));
    }

    #[test]
    fn anything_goes_at_your_own_process() {
        // The rule is about lying to somebody else. A process may stamp any
        // code on a signal it sends itself.
        for code in [0, 0x80, SI_TKILL, -1, i32::MAX, i32::MIN] {
            assert!(may_queue_siginfo(code, true), "si_code {} at self", code);
        }
    }

    // ---- sigaltstack, in Linux's order -------------------------------------

    fn stack(flags: SignalStackFlags, size: usize) -> SignalStack {
        SignalStack {
            sp: 0x1000,
            flags,
            size,
            pad: Default::default(),
        }
    }

    /// A `stack_t` with a raw `ss_flags`, built the way the syscall gets one.
    ///
    /// `sigaltstack` reads the struct straight out of user memory, so a bit
    /// the kernel has no name for arrives intact -- which is the only way to
    /// produce one, and exactly what the flag check exists to catch.
    /// `SignalStackFlags::from_bits_truncate` would drop it and test nothing.
    fn user_stack(flags: u32, size: usize) -> SignalStack {
        #[repr(C)]
        struct RawStack {
            sp: usize,
            flags: u32,
            size: usize,
        }
        let raw = RawStack {
            sp: 0x1000,
            flags,
            size,
        };
        let ptr: UserInPtr<SignalStack> = UserInPtr::from(&raw as *const RawStack as usize);
        ptr.read().expect("a host address is readable")
    }

    #[test]
    fn a_flag_the_kernel_has_no_name_for_survives_the_read() {
        // Without this the two tests below would be asserting on a value the
        // kernel can never see, and the flag check they cover would be dead.
        assert!(!VALID_SIGSTACK_FLAGS.contains(user_stack(0x4, 8192).flags));
    }

    #[test]
    fn minsigstksz_is_two_kilobytes() {
        assert_eq!(MIN_SIGSTACK_SIZE, 2048);
    }

    #[test]
    fn a_thread_running_on_its_alternate_stack_may_not_change_it() {
        assert_eq!(
            check_sigaltstack(stack(SignalStackFlags::empty(), 8192), true),
            Err(LxError::EPERM)
        );
    }

    #[test]
    fn the_refusal_to_change_it_comes_before_anything_else() {
        // do_sigaltstack() answers EPERM before it reads a single field of
        // the new stack. Checking the size first told a thread that may not
        // ask at all that its stack was too small, which is a different bug
        // to go looking for.
        assert_eq!(
            check_sigaltstack(user_stack(0x4, 0), true),
            Err(LxError::EPERM)
        );
    }

    #[test]
    fn an_unknown_flag_is_refused_before_the_size_is_looked_at() {
        // A call that is wrong twice over: Linux rejects the flag (EINVAL)
        // and never reaches the size. Answering ENOMEM sends the caller to
        // grow a stack that was never the problem.
        assert_eq!(
            check_sigaltstack(user_stack(0x4, 0), false),
            Err(LxError::EINVAL)
        );
    }

    #[test]
    fn a_stack_too_small_for_a_signal_frame_is_enomem() {
        assert_eq!(
            check_sigaltstack(stack(SignalStackFlags::empty(), 2047), false),
            Err(LxError::ENOMEM)
        );
        assert_eq!(
            check_sigaltstack(stack(SignalStackFlags::empty(), 0), false),
            Err(LxError::ENOMEM)
        );
    }

    #[test]
    fn a_stack_exactly_the_minimum_is_enough() {
        assert_eq!(
            check_sigaltstack(stack(SignalStackFlags::empty(), MIN_SIGSTACK_SIZE), false),
            Ok(())
        );
    }

    #[test]
    fn disabling_a_stack_needs_no_size_at_all() {
        // `ss_size` is not looked at when the call is turning the alternate
        // stack off, so the usual `{.ss_flags = SS_DISABLE}` with everything
        // else zero has to work.
        assert_eq!(
            check_sigaltstack(stack(SignalStackFlags::DISABLE, 0), false),
            Ok(())
        );
    }

    #[test]
    fn autodisarm_is_accepted_with_a_big_enough_stack() {
        assert_eq!(
            check_sigaltstack(
                stack(SignalStackFlags::AUTODISARM, MIN_SIGSTACK_SIZE),
                false
            ),
            Ok(())
        );
        assert_eq!(
            check_sigaltstack(
                stack(SignalStackFlags::AUTODISARM | SignalStackFlags::DISABLE, 0),
                false
            ),
            Ok(())
        );
    }
}

#[cfg(test)]
mod queued_siginfo_tests {
    //! `tkill`/`tgkill` queue straight onto the target thread; what they
    //! leave for the handler goes with the signal.

    use super::*;
    use linux_object::process::LinuxProcess;
    use linux_object::thread::ThreadExt;
    use rcore_fs_ramfs::RamFS;
    use zircon_object::task::ROOT_JOB;

    #[test]
    fn a_thread_signal_arrives_with_who_sent_it() {
        let proc = Process::create_with_fixed_id_ext(
            &ROOT_JOB,
            43_201,
            "t",
            LinuxProcess::new(RamFS::new(), 0),
        )
        .unwrap();
        let thread = Thread::create_linux(&proc).unwrap();
        queue_signal_to_thread(
            &thread,
            Signal::SIGUSR1,
            SigInfo::from_user(Signal::SIGUSR1, 31, 1000, SignalCode::TKILL),
        )
        .unwrap();
        let info = thread.lock_linux().take_siginfo(Signal::SIGUSR1);
        let b = info.as_bytes();
        let word = |at: usize| i32::from_ne_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]);
        assert_eq!(
            (info.code, word(16), word(20)),
            (SignalCode::TKILL, 31, 1000)
        );
    }

    /// `(si_code, si_pid, si_uid, si_value)` where glibc reads them: the
    /// union at byte 16, `si_value` eight bytes into it.
    fn rt_fields(info: &SigInfo) -> (SignalCode, i32, i32, usize) {
        let b = info.as_bytes();
        let word = |at: usize| i32::from_ne_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]);
        let mut v = [0u8; core::mem::size_of::<usize>()];
        let n = v.len();
        v.copy_from_slice(&b[24..24 + n]);
        (info.code, word(16), word(20), usize::from_ne_bytes(v))
    }

    fn a_process(pid: KoID) -> Arc<zircon_object::task::Process> {
        Process::create_with_fixed_id_ext(&ROOT_JOB, pid, "p", LinuxProcess::new(RamFS::new(), 0))
            .unwrap()
    }

    fn kill_context_of(caller: &Arc<zircon_object::task::Process>, signal: Signal) -> KillContext {
        KillContext {
            credentials: caller.linux().credentials(),
            sid: linux_object::process::effective_sid(caller),
            caller: caller.clone(),
            signal: Some(signal),
        }
    }

    /// `sigqueue(pid, SIGUSR1, 0xdead_beef)`: the handler used to see
    /// `SI_USER` and a zero `si_value`, whatever was sent.
    #[test]
    fn the_queued_siginfo_is_the_senders_with_the_signal_number_forced() {
        // glibc fills in si_signo itself, but the kernel trusts the
        // argument, not the struct.
        let user = SigInfo::queued(Signal::SIGUSR2, 77, 1000, 0xdead_beef);
        let queued = queued_from_user(Signal::SIGUSR1, user);
        assert_eq!(queued.signo, Signal::SIGUSR1 as i32);
        assert_eq!(
            rt_fields(&queued),
            (SignalCode::QUEUE, 77, 1000, 0xdead_beef)
        );
    }

    #[test]
    fn a_queued_signal_reaches_the_process_with_its_value_and_a_kill_without_one() {
        let caller = a_process(43_205);
        let target = a_process(43_206);
        let thread = Thread::create_linux(&target).unwrap();
        let cx = kill_context_of(&caller, Signal::SIGUSR1);
        let user = SigInfo::queued(Signal::SIGUSR1, caller.id() as i32, 0, 42);
        deliver_to_process(&cx, &target, Some(queued_from_user(Signal::SIGUSR1, user))).unwrap();
        let got = thread.lock_linux().take_siginfo(Signal::SIGUSR1);
        assert_eq!(
            rt_fields(&got),
            (SignalCode::QUEUE, caller.id() as i32, 0, 42),
            "the sender's si_value was dropped"
        );
        // Without a siginfo it is a kill(2): SI_USER from the caller.
        deliver_to_process(&cx, &target, None).unwrap();
        let got = thread.lock_linux().take_siginfo(Signal::SIGUSR1);
        assert_eq!(
            rt_fields(&got),
            (SignalCode::USER, caller.id() as i32, 0, 0)
        );
    }
}

#[cfg(test)]
mod direct_sigkill_tests {
    //! The direct `SIGKILL` of `kill(2)` and `rt_sigqueueinfo(2)` ended the
    //! target with the literal `128 + 9`: to `wait4` and to the SIGCHLD that
    //! was an `exit(137)`, `WIFSIGNALED` false, and bash printed nothing
    //! where it prints "Killed".

    use super::*;
    use linux_object::process::{exit_code_killed_by, wait_status_exited, LinuxProcess};
    use rcore_fs_ramfs::RamFS;
    use zircon_object::task::{Status, ROOT_JOB};

    fn a_process(pid: KoID) -> Arc<zircon_object::task::Process> {
        Process::create_with_fixed_id_ext(&ROOT_JOB, pid, "p", LinuxProcess::new(RamFS::new(), 0))
            .unwrap()
    }

    fn killed_by_sigkill(proc: &Arc<zircon_object::task::Process>) {
        let code = match proc.status() {
            Status::Exited(code) => code,
            other => panic!("not exited: {:?}", other),
        };
        assert_eq!(code, exit_code_killed_by(Signal::SIGKILL as u8));
        let status = wait_status_exited(code);
        assert_eq!(status & 0x7f, 9, "WTERMSIG of {:#x}", status);
        assert_ne!(status >> 8 & 0xff, 137, "still the shell's 137");
    }

    #[test]
    fn a_direct_sigkill_at_another_process_is_a_death_by_signal() {
        let caller = a_process(43_202);
        let target = a_process(43_203);
        deliver_direct_sigkill(&caller, &target);
        killed_by_sigkill(&target);
        assert!(!matches!(caller.status(), Status::Exited(_)));
    }

    #[test]
    fn a_direct_sigkill_at_oneself_is_a_death_by_signal_too() {
        let caller = a_process(43_204);
        deliver_direct_sigkill(&caller, &caller);
        killed_by_sigkill(&caller);
    }

    /// `kill -9` on a Ctrl-Z'd job, which nobody had waited for in its stop:
    /// the stop goes with the kill. It stayed on file, so `waitid(WSTOPPED)`
    /// reported a process that was already dead as stopped.
    #[test]
    fn a_direct_sigkill_takes_the_target_out_of_its_stop() {
        use linux_object::process::{ProcessExt, WaitChildren, WaitInterest};
        let caller = a_process(43_211);
        let target = a_process(43_212);
        target.linux().job_stop(&target, Signal::SIGSTOP as u8);
        deliver_direct_sigkill(&caller, &target);
        killed_by_sigkill(&target);
        assert!(
            !target.linux().is_job_stopped(),
            "still stopped after the kill"
        );
        let any_change = WaitInterest {
            exited: false,
            stopped: true,
            continued: true,
            children: WaitChildren::Sigchld,
            thread: None,
        };
        assert_eq!(
            target.linux().take_wait_notification(any_change, false),
            None,
            "the stop is still there to be reported"
        );
    }
}

#[cfg(test)]
mod sigtimedwait_tests {
    //! A program that blocks a signal in every thread and dedicates one to
    //! `sigwait(3)` never got it: the signal was queued to the first thread
    //! of the process, blocked there for good, and the waiter timed out.
    extern crate std;

    use super::*;
    use core::time::Duration;
    use linux_object::process::{send_signal_to_process, LinuxProcess};
    use linux_object::signal::{SignalAction, SignalActionFlags, Sigset};
    use rcore_fs_ramfs::RamFS;
    use zircon_object::task::{Process, ROOT_JOB};

    fn set_of(signal: Signal) -> Sigset {
        Sigset::new(1 << (signal as u64 - 1))
    }

    /// A process whose two threads both block SIGUSR1; the second is the
    /// one that will wait.
    fn program(pid: KoID) -> (Arc<Process>, Arc<Thread>, Arc<Thread>) {
        let proc = Process::create_with_fixed_id_ext(
            &ROOT_JOB,
            pid,
            "sigwaiter",
            LinuxProcess::new(RamFS::new(), 0),
        )
        .unwrap();
        let main = Thread::create_linux(&proc).unwrap();
        let waiter = Thread::create_linux(&proc).unwrap();
        main.lock_linux().set_signal_mask(set_of(Signal::SIGUSR1));
        waiter.lock_linux().set_signal_mask(set_of(Signal::SIGUSR1));
        (proc, main, waiter)
    }

    fn later(pid: KoID, signal: Signal, after: Duration) {
        std::thread::spawn(move || {
            std::thread::sleep(after);
            let _ = send_signal_to_process(pid as usize, signal);
        });
    }

    fn wait(
        thread: &Arc<Thread>,
        signal: Signal,
        timeout: Duration,
    ) -> (LxResult<(Signal, SigInfo)>, Duration) {
        let start = std::time::Instant::now();
        let deadline = Some(kernel_hal::timer::timer_now() + timeout);
        let r = async_std::task::block_on(sigtimedwait_on(thread, set_of(signal), deadline));
        (r, start.elapsed())
    }

    #[test]
    fn the_dedicated_signal_thread_receives_what_is_sent_to_its_process() {
        let (proc, main, waiter) = program(43_601);
        later(proc.id(), Signal::SIGUSR1, Duration::from_millis(50));
        let (r, took) = wait(&waiter, Signal::SIGUSR1, Duration::from_secs(3));
        let (sig, si) = r.expect("the waiter timed out: the signal went elsewhere");
        assert_eq!(sig, Signal::SIGUSR1);
        assert_eq!(si.signo, Signal::SIGUSR1 as i32);
        assert!(took < Duration::from_secs(1), "answered after {:?}", took);
        assert!(
            !main.lock_linux().signals.contains(Signal::SIGUSR1),
            "the signal was queued to the main thread too"
        );
        assert_eq!(waiter.lock_linux().sigwait.val(), 0, "wait set left behind");
    }

    #[test]
    fn nothing_pending_times_out_with_eagain_and_leaves_no_wait_set_behind() {
        let (_proc, _main, waiter) = program(43_602);
        let (r, took) = wait(&waiter, Signal::SIGUSR1, Duration::from_millis(100));
        assert_eq!(r.map(|(s, _)| s), Err(LxError::EAGAIN));
        assert!(
            took >= Duration::from_millis(100),
            "gave up after {:?}",
            took
        );
        assert_eq!(
            waiter.lock_linux().sigwait.val(),
            0,
            "a thread that left the wait is still offered the signal"
        );
    }

    /// One sent while every thread blocked it waits on the process, and
    /// the wait takes it from there at once, timeout or none.
    #[test]
    fn one_waiting_on_the_process_is_taken_at_once() {
        let (proc, main, waiter) = program(44_321);
        let on_a_thread = |t: &Arc<Thread>| t.lock_linux().signals.contains(Signal::SIGUSR1);
        send_signal_to_process(proc.id() as usize, Signal::SIGUSR1).unwrap();
        assert!(
            !on_a_thread(&main) && !on_a_thread(&waiter),
            "the test needs it on the process"
        );
        let (r, _) = wait(&waiter, Signal::SIGUSR1, Duration::ZERO);
        assert_eq!(
            r.map(|(s, _)| s),
            Ok(Signal::SIGUSR1),
            "EAGAIN with it pending"
        );
        send_signal_to_process(proc.id() as usize, Signal::SIGUSR1).unwrap();
        let (r, took) = wait(&waiter, Signal::SIGUSR1, Duration::from_secs(3));
        assert_eq!(r.map(|(s, _)| s), Ok(Signal::SIGUSR1));
        assert!(took < Duration::from_secs(1), "taken after {:?}", took);
    }

    #[test]
    fn a_signal_already_pending_is_taken_without_waiting() {
        let (proc, _main, waiter) = program(43_603);
        waiter.lock_linux().queue_signal(
            Signal::SIGUSR1,
            Some(SigInfo::from_user(Signal::SIGUSR1, 7, 0, SignalCode::USER)),
        );
        let _ = proc;
        let (r, took) = wait(&waiter, Signal::SIGUSR1, Duration::from_secs(3));
        let (_, si) = r.unwrap();
        let b = si.as_bytes();
        assert_eq!(
            i32::from_ne_bytes([b[16], b[17], b[18], b[19]]),
            7,
            "si_pid"
        );
        assert!(took < Duration::from_millis(500), "waited {:?}", took);
    }

    #[test]
    fn a_caught_signal_outside_the_set_interrupts_the_wait() {
        let (proc, main, waiter) = program(43_604);
        // Aimed at the waiter: the main thread, which has SIGUSR2 unblocked
        // as well, would otherwise be the thread to take it.
        let mut both = set_of(Signal::SIGUSR1);
        both.insert(Signal::SIGUSR2);
        main.lock_linux().set_signal_mask(both);
        proc.linux().set_signal_action(
            Signal::SIGUSR2,
            SignalAction {
                handler: 0x1000,
                flags: SignalActionFlags::empty(),
                restorer: 0,
                mask: Sigset::default(),
            },
        );
        later(proc.id(), Signal::SIGUSR2, Duration::from_millis(50));
        let (r, took) = wait(&waiter, Signal::SIGUSR1, Duration::from_secs(3));
        assert_eq!(r.map(|(s, _)| s), Err(LxError::EINTR));
        assert!(
            took < Duration::from_secs(1),
            "interrupted after {:?}",
            took
        );
        assert_eq!(waiter.lock_linux().sigwait.val(), 0, "wait set left behind");
    }
}

#[cfg(test)]
mod benches {
    //! The signal syscalls' own decisions: which target a `kill` names, which
    //! dispositions `rt_sigaction` may be given, whether a caller may choose
    //! its own `siginfo_t`, and what `sigaltstack` refuses.
    //!
    //! The bookkeeping these calls run through -- the pending set, the
    //! handler's mask, `siginfo` construction, the `sigaltstack` arithmetic
    //! -- is `linux-object`'s and is benched in
    //! `linux-object/benches/signal.rs`. Those rows read 1 to 12 ns against
    //! the ~2 us a `kill(self)` plus handler costs from userspace, so the
    //! cost of a signal is the frame, not the decisions. These rows are the
    //! other half of that bracket: the syscall's own argument work, which
    //! turns out to be the same handful of nanoseconds.
    //!
    //! Every row black-boxes its inputs. Two cycles (~0.6 ns) is `b.iter`'s
    //! own loop, so a row there with an opaque input is a real compare and
    //! branch -- with a constant input it is a call that was folded away.

    use super::*;
    use test::{black_box, Bencher};

    /// `kill(pid, sig)`: one process, which is nearly every call.
    #[bench]
    fn kill_target_of_a_pid(b: &mut Bencher) {
        b.iter(|| black_box(kill_target(black_box(4242))));
    }

    /// `kill(-pgid, sig)`: a whole process group, which is what a shell
    /// sends on Ctrl-C. This is the arm whose negation overflowed when the
    /// register was read whole.
    #[bench]
    fn kill_target_of_a_process_group(b: &mut Bencher) {
        b.iter(|| black_box(kill_target(black_box(-4242))));
    }

    /// The `(int)` of `kill`'s first argument, which is what makes the
    /// negation above total.
    #[bench]
    fn kill_pid_argument(b: &mut Bencher) {
        b.iter(|| black_box(pid_arg(black_box(isize::MIN))));
    }

    /// `tkill`/`tgkill`'s thread id, where a non-positive one is `EINVAL`
    /// rather than `ESRCH`.
    #[bench]
    fn single_task_id_argument(b: &mut Bencher) {
        b.iter(|| black_box(single_task_id(black_box(4242))));
    }

    /// `rt_sigaction`, `rt_sigprocmask`, `rt_sigpending` and
    /// `rt_sigtimedwait` all carry a `sigsetsize` the kernel must agree
    /// with, so this check runs on every one of them.
    #[bench]
    fn sigsetsize_check(b: &mut Bencher) {
        let size = core::mem::size_of::<Sigset>();
        b.iter(|| black_box(check_sigsetsize(black_box(size))));
    }

    /// Whether `rt_sigaction` may do what it was asked: `SIGKILL` and
    /// `SIGSTOP` can be read but not set. The loop that saves every
    /// disposition from 1 to `NSIG` runs this 64 times.
    #[bench]
    fn sigaction_disposition_refusal(b: &mut Bencher) {
        b.iter(|| {
            black_box((
                sigaction_refused(black_box(Signal::SIGINT), black_box(false)),
                sigaction_refused(black_box(Signal::SIGKILL), black_box(true)),
                sigaction_refused(black_box(Signal::SIGKILL), black_box(false)),
            ))
        });
    }

    /// What `kill -9 1` and `sigqueue(1, SIGKILL, v)` do, which is the same
    /// thing now and was not before: the init guard, with self-kill judged
    /// first so init can still end itself.
    #[bench]
    fn sigkill_target_decision(b: &mut Bencher) {
        b.iter(|| black_box(sigkill_outcome(black_box(4242), black_box(7777))));
    }

    /// Whether a sender may choose its own `si_code`, which is what keeps a
    /// process from forging a `SI_USER` from somebody else.
    #[bench]
    fn siginfo_forgery_check(b: &mut Bencher) {
        b.iter(|| black_box(may_queue_siginfo(black_box(-1), black_box(false))));
    }

    /// The `siginfo_t` `rt_sigqueueinfo` ended up queueing, with the signal
    /// number overwritten from the argument.
    #[bench]
    fn siginfo_from_the_sender(b: &mut Bencher) {
        let info = SigInfo::default();
        b.iter(|| {
            black_box(queued_from_user(
                black_box(Signal::SIGUSR1),
                black_box(info),
            ))
        });
    }

    /// `sigaltstack`'s three refusals in Linux's order, for a call that is
    /// enabling a stack from a thread not on one.
    #[bench]
    fn sigaltstack_validation(b: &mut Bencher) {
        let ss = SignalStack {
            sp: 0x7fff_0000_0000,
            flags: SignalStackFlags::empty(),
            size: 64 * 1024,
            pad: Default::default(),
        };
        b.iter(|| black_box(check_sigaltstack(black_box(ss), black_box(false))));
    }

    /// And from a thread that is on its alternate stack, which is `EPERM`
    /// before a single field of the new stack is read.
    #[bench]
    fn sigaltstack_validation_from_the_stack_itself(b: &mut Bencher) {
        let ss = SignalStack {
            sp: 0x7fff_0000_0000,
            flags: SignalStackFlags::empty(),
            size: 1,
            pad: Default::default(),
        };
        b.iter(|| black_box(check_sigaltstack(black_box(ss), black_box(true))));
    }
}

#[cfg(test)]
mod siginfo_head_layout_tests {
    use super::*;
    use core::mem::{align_of, offset_of, size_of};

    /// `SigInfoHead` is the twelve-byte prefix of the `siginfo_t` a process
    /// hands to `rt_sigqueueinfo` and `pidfd_send_signal`, and the permission
    /// rule is decided on `code`. The three fields are `i32` in a row, so
    /// trading two of them compiles and leaves the size at twelve.
    ///
    /// The swap is not hypothetical. `include/uapi/asm-generic/siginfo.h`
    /// spells the prefix twice, and the second form is exactly `signo`,
    /// `code`, `errno`:
    ///
    /// ```text
    /// #ifndef __ARCH_HAS_SWAPPED_SIGINFO
    ///     int si_signo; int si_errno; int si_code;
    /// #else
    ///     int si_signo; int si_code; int si_errno;
    /// #endif
    /// ```
    ///
    /// MIPS defines that macro. So trading `errno` and `code` here would give
    /// this kernel the swapped layout while it keeps answering x86_64
    /// processes, and the rule that wants a negative `si_code` would be
    /// reading `si_errno`, which is normally zero.
    #[test]
    fn the_prefix_is_signo_then_errno_then_code_as_x86_64_spells_it() {
        assert_eq!(size_of::<SigInfoHead>(), 12);
        assert_eq!(align_of::<SigInfoHead>(), 4);
        assert_eq!(offset_of!(SigInfoHead, signo), 0);
        assert_eq!(offset_of!(SigInfoHead, errno), 4);
        assert_eq!(offset_of!(SigInfoHead, code), 8);
    }

    /// The twelve bytes as a process writes them, read back: this notices
    /// `errno` and `code` trading places even where their offsets are not
    /// read one by one, and it is the shape the permission rule is decided
    /// on.
    #[test]
    #[allow(unsafe_code)]
    fn the_twelve_bytes_are_the_fields_that_wrote_them() {
        let head = SigInfoHead {
            signo: 10,
            errno: 0,
            code: -1,
        };
        let bytes: [u8; 12] =
            unsafe { core::ptr::read_unaligned(&head as *const _ as *const [u8; 12]) };
        assert_eq!(&bytes[0..4], &10i32.to_le_bytes());
        assert_eq!(&bytes[4..8], &0i32.to_le_bytes());
        assert_eq!(&bytes[8..12], &(-1i32).to_le_bytes());
    }
}

#[cfg(test)]
mod bad_signal_order_tests {
    //! `kill`, `tkill` and `tgkill` find the target before the signal number
    //! is judged (`check_kill_permission` runs on a task that was found), so
    //! a bad number at nobody is `ESRCH`, and at somebody `EINVAL`.

    use super::*;
    use crate::on_a_thread::on_a_thread;
    use alloc::boxed::Box;
    use linux_object::process::LinuxProcess;
    use rcore_fs_ramfs::RamFS;
    use zircon_object::task::ROOT_JOB;

    const NOT_A_SIGNAL: usize = 999;
    const NOBODY: usize = 4_000_000;

    #[test]
    fn a_bad_signal_number_at_nobody_is_esrch_and_at_somebody_einval() {
        let proc = Process::create_with_fixed_id_ext(
            &ROOT_JOB,
            43_216,
            "badsig",
            LinuxProcess::new(RamFS::new(), 0),
        )
        .unwrap();
        let me = proc.id() as usize;
        on_a_thread(&proc, move |sys| {
            Box::pin(async move {
                let mut own = Syscall {
                    thread: sys.thread,
                    thread_fn: sys.thread_fn,
                    syscall_entry: sys.syscall_entry,
                };
                assert_eq!(
                    sys.sys_kill(NOBODY as isize, NOT_A_SIGNAL),
                    Err(LxError::ESRCH)
                );
                assert_eq!(
                    sys.sys_kill(me as isize, NOT_A_SIGNAL),
                    Err(LxError::EINVAL)
                );
                assert_eq!(own.sys_tkill(NOBODY, NOT_A_SIGNAL), Err(LxError::ESRCH));
                let tid = own.thread.id() as usize;
                assert_eq!(own.sys_tkill(tid, NOT_A_SIGNAL), Err(LxError::EINVAL));
                assert_eq!(
                    own.sys_tgkill(me, NOBODY, NOT_A_SIGNAL),
                    Err(LxError::ESRCH)
                );
                assert_eq!(own.sys_tgkill(me, tid, NOT_A_SIGNAL), Err(LxError::EINVAL));
            })
        });
    }
    /// `rt_sigaction` copies the new action in before `do_sigaction` judges
    /// the number: an unreadable action is `EFAULT` even for a signal that
    /// would be refused, and a readable one at a bad number is `EINVAL`.
    #[test]
    fn rt_sigaction_reads_the_action_before_it_judges_the_signal() {
        let proc = Process::create_with_fixed_id_ext(
            &ROOT_JOB,
            43_218,
            "sigact",
            LinuxProcess::new(RamFS::new(), 0),
        )
        .unwrap();
        on_a_thread(&proc, move |sys| {
            Box::pin(async move {
                // Misaligned, so the copy refuses it without touching it: in
                // this hosted build every other address is "user memory".
                let unreadable = || UserInPtr::<SignalAction>::from(0x11usize);
                let nowhere = || UserOutPtr::<SignalAction>::from(0usize);
                for sig in [NOT_A_SIGNAL, Signal::SIGKILL as usize] {
                    assert_eq!(
                        sys.sys_rt_sigaction(sig, unreadable(), nowhere(), 8),
                        Err(LxError::EFAULT),
                        "signal {} was judged before its action was read",
                        sig
                    );
                }
                let act = SignalAction::default();
                let readable =
                    UserInPtr::<SignalAction>::from(&act as *const SignalAction as usize);
                assert_eq!(
                    sys.sys_rt_sigaction(NOT_A_SIGNAL, readable, nowhere(), 8),
                    Err(LxError::EINVAL)
                );
                // The size still comes first of all.
                assert_eq!(
                    sys.sys_rt_sigaction(NOT_A_SIGNAL, unreadable(), nowhere(), 4),
                    Err(LxError::EINVAL)
                );
            })
        });
    }

    /// `rt_sigpending` refuses only a size larger than the kernel's set and
    /// copies out that many bytes: a short size is a short answer.
    #[test]
    fn rt_sigpending_takes_a_short_size_and_copies_only_that_much() {
        let proc = Process::create_with_fixed_id_ext(
            &ROOT_JOB,
            43_217,
            "sigpend",
            LinuxProcess::new(RamFS::new(), 0),
        )
        .unwrap();
        on_a_thread(&proc, move |sys| {
            Box::pin(async move {
                // Two words, so the full-size write below is aligned.
                let mut out = [u64::MAX; 2];
                let addr = out.as_mut_ptr() as usize;
                let at = || UserOutPtr::<Sigset>::from(addr);
                assert_eq!(sys.sys_rt_sigpending(at(), 9), Err(LxError::EINVAL));
                assert_eq!(sys.sys_rt_sigpending(at(), 0), Ok(0));
                assert_eq!(out, [u64::MAX; 2], "a zero size wrote something");
                assert_eq!(sys.sys_rt_sigpending(at(), 4), Ok(0));
                let bytes = out[0].to_ne_bytes();
                assert_eq!(&bytes[..4], &[0, 0, 0, 0]);
                assert_eq!(&bytes[4..], &[0xff; 4], "a short size wrote past itself");
                assert_eq!(sys.sys_rt_sigpending(at(), 8), Ok(0));
                assert_eq!(out, [0, u64::MAX]);
            })
        });
    }
}
