//! `ptrace(2)`, the side of it that lives with the traced thread: who traces
//! it, why it is stopped, what its tracer told it to do next, and what the
//! tracer's `wait*` has still to hear about.
//!
//! A tracee is one THREAD, as on Linux. It is known to user space by its
//! Linux tid, which for the thread that leads its process is the process's
//! pid: [`Tracee::tid`]. The registry is keyed by the thread's own object id.
//!
//! A traced thread stops ("ptrace-stop") at the points Linux stops it:
//! before a signal is delivered, at the entry to and the exit from a system
//! call when the tracer asked for those, after a single step, and at the
//! events its options ask for (fork, clone, exec, exit). Each stop is
//! reported to the tracer's `wait*` as a stopped child
//! ([`stop_status`]), and the thread sits in [`stop`] until the tracer
//! resumes it, detaches, or the thread is killed.

use super::*;
use alloc::collections::BTreeMap;
use core::sync::atomic::AtomicUsize;
use zircon_object::vm::{MMUFlags, VmAddressRegion, PAGE_SIZE};

pub mod regs;
/// aarch64's register sets.
pub mod regs_arm64;
/// riscv64's register sets.
pub mod regs_riscv;
#[cfg(test)]
mod tests;
/// Yama's restrictions on who may attach.
pub mod yama;

/// `PTRACE_EVENT_*`: what an event stop is about.
pub mod event {
    pub const FORK: u8 = 1;
    pub const VFORK: u8 = 2;
    pub const CLONE: u8 = 3;
    pub const EXEC: u8 = 4;
    pub const VFORK_DONE: u8 = 5;
    pub const EXIT: u8 = 6;
    pub const SECCOMP: u8 = 7;
    /// `PTRACE_EVENT_STOP`: a stop of a seized tracee that is not about a
    /// signal (`PTRACE_INTERRUPT`, a group stop, a new child's first stop).
    pub const STOP: u8 = 128;
}

/// `PTRACE_O_*`.
pub mod opt {
    pub const TRACESYSGOOD: u32 = 1;
    pub const TRACEFORK: u32 = 1 << 1;
    pub const TRACEVFORK: u32 = 1 << 2;
    pub const TRACECLONE: u32 = 1 << 3;
    pub const TRACEEXEC: u32 = 1 << 4;
    pub const TRACEVFORKDONE: u32 = 1 << 5;
    pub const TRACEEXIT: u32 = 1 << 6;
    pub const TRACESECCOMP: u32 = 1 << 7;
    pub const EXITKILL: u32 = 1 << 20;
    pub const SUSPEND_SECCOMP: u32 = 1 << 21;
    /// Every option `PTRACE_SETOPTIONS` takes (`PTRACE_O_MASK`).
    pub const MASK: u32 = 0xff | EXITKILL | SUSPEND_SECCOMP;
}

/// How the tracer let the tracee go on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resume {
    /// `PTRACE_CONT` (and a detach): run until the next signal or event.
    Cont,
    /// `PTRACE_SYSCALL`: also stop at the next system call's entry and exit.
    Syscall,
    /// `PTRACE_SINGLESTEP`: stop after one instruction.
    SingleStep,
    /// `PTRACE_SYSEMU`: stop at the next system call's entry, and do not
    /// make the call.
    Sysemu,
    /// `PTRACE_SYSEMU_SINGLESTEP`.
    SysemuSingleStep,
    /// `PTRACE_LISTEN`: stay in the group stop, but let `PTRACE_INTERRUPT`
    /// and the end of the group stop be reported.
    Listen,
}

impl Resume {
    /// Whether the next system call's entry is a stop.
    pub fn stops_at_syscall(self) -> bool {
        matches!(
            self,
            Resume::Syscall | Resume::Sysemu | Resume::SysemuSingleStep
        )
    }

    /// Whether the next system call is not to be made at all.
    pub fn emulates_syscall(self) -> bool {
        matches!(self, Resume::Sysemu | Resume::SysemuSingleStep)
    }

    /// Whether the tracee runs one instruction and stops.
    pub fn steps(self) -> bool {
        matches!(self, Resume::SingleStep | Resume::SysemuSingleStep)
    }
}

/// Why a tracee is in ptrace-stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopKind {
    /// Signal-delivery-stop: the signal is about to be delivered, and the
    /// tracer decides whether it is, and which.
    Signal(u8),
    /// Syscall-entry-stop.
    SyscallEntry,
    /// Syscall-exit-stop.
    SyscallExit,
    /// `PTRACE_EVENT_*` stop.
    Event(u8),
    /// Group-stop of a seized tracee, reported as `PTRACE_EVENT_STOP`
    /// with the stopping signal.
    Group(u8),
}

/// The `wait*` status word of a tracee in a stop of `kind`, with its
/// tracer's `options` (`PTRACE_O_TRACESYSGOOD` marks syscall stops).
pub fn stop_status(kind: StopKind, options: u32) -> i32 {
    let trap = LinuxSignal::SIGTRAP as i32;
    let sig = match kind {
        StopKind::Signal(s) => s as i32,
        StopKind::SyscallEntry | StopKind::SyscallExit => {
            if options & opt::TRACESYSGOOD != 0 {
                trap | 0x80
            } else {
                trap
            }
        }
        StopKind::Event(e) => trap | ((e as i32) << 8),
        StopKind::Group(s) => s as i32 | ((event::STOP as i32) << 8),
    };
    (sig << 8) | 0x7f
}

/// What `PTRACE_GET_SYSCALL_INFO` describes of the call a tracee stopped
/// in, read off its registers at the time of asking.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SyscallInfo {
    /// The number of the call being made (entry and exit).
    pub nr: u64,
    /// Its arguments (entry).
    pub args: [u64; 6],
    /// What it returned (exit).
    pub rval: i64,
}

/// The mutable half of a [`Tracee`].
#[derive(Clone)]
pub struct TraceeState {
    /// `PTRACE_O_*` set by the tracer.
    pub options: u32,
    /// Attached with `PTRACE_SEIZE` (no `SIGSTOP`, `PTRACE_INTERRUPT` and
    /// `PTRACE_LISTEN` allowed, group stops are event stops).
    pub seized: bool,
    /// The stop the tracee is in, if it is in one.
    pub stop: Option<StopKind>,
    /// The status of a stop (or the death) the tracer's `wait*` has not
    /// collected yet.
    pub report: Option<i32>,
    /// What the tracer said once the stop is over: how to go on, and the
    /// signal to deliver (0: none).
    pub resume: Option<(Resume, u8)>,
    /// How the tracer last let the tracee go: whether system calls and
    /// single steps stop it.
    pub mode: Resume,
    /// The `siginfo_t` of the signal of a signal-delivery-stop
    /// (`PTRACE_GETSIGINFO`, `PTRACE_SETSIGINFO`).
    pub siginfo: Option<SigInfo>,
    /// `PTRACE_GETEVENTMSG`.
    pub event_msg: u64,
    /// The system call the tracee is in, for `orig_rax`: -1 outside one.
    pub orig_syscall: i64,
    /// aarch64's `orig_x0`, riscv64's `orig_a0`: the first argument of that
    /// call, which the answer's register may no longer hold (riscv64 has
    /// `-ENOSYS` there at every stop, aarch64 once the call is skipped).
    pub orig_arg0: u64,
    /// `PTRACE_INTERRUPT` (or the `SIGSTOP` of `PTRACE_ATTACH` for a new
    /// child) asked for a stop the tracee has not reached yet.
    pub interrupt: bool,
    /// The tracee died: the status its tracer is told.
    pub dead: Option<i32>,
    /// The tracer let go of it.
    pub detached: bool,
    /// The debug registers as the tracer set them (`u_debugreg`): kept,
    /// not acted on.
    pub debugreg: [u64; 8],
    /// TF (aarch64: PSTATE.SS) was set by `PTRACE_SINGLESTEP`, not by the
    /// program: cleared when the stepping ends.
    pub forced_tf: bool,
    /// A `PTRACE_EVENT_FORK`/`VFORK`/`CLONE` stop owed at the end of the
    /// syscall that made the child.
    pub pending_event: Option<u8>,
    /// The `PTRACE_EVENT_EXEC` (or `SIGTRAP`) owed by a new leader an
    /// `execve` in another thread made: the former tid of that thread.
    pub pending_exec: Option<u64>,
    /// The `PTRACE_EVENT_EXIT` stop has been made.
    pub exit_reported: bool,
    /// The tracer let the tracee go on from the group-stop of the job
    /// stop its process is in: it runs until the job stop ends.
    pub left_group_stop: bool,
    /// `PTRACE_LISTEN`: stopped with the job until it goes on, then a
    /// `PTRACE_EVENT_STOP`.
    pub listening: bool,
    /// The parent of a dead leader traced by another process, told once
    /// the tracer has collected the death.
    pub real_parent: Option<KoID>,
    /// The tracer had `CAP_SYS_PTRACE` when it attached: what reaching
    /// into the memory of a tracee no longer dumpable is judged on
    /// (`ptracer_capable`, on the credentials saved at attach).
    pub cap_at_attach: bool,
}

impl Default for TraceeState {
    fn default() -> Self {
        TraceeState {
            options: 0,
            seized: false,
            stop: None,
            report: None,
            resume: None,
            mode: Resume::Cont,
            siginfo: None,
            event_msg: 0,
            orig_syscall: -1,
            orig_arg0: 0,
            interrupt: false,
            dead: None,
            detached: false,
            debugreg: [0; 8],
            forced_tf: false,
            pending_event: None,
            pending_exec: None,
            exit_reported: false,
            left_group_stop: false,
            listening: false,
            real_parent: None,
            cap_at_attach: false,
        }
    }
}

/// One traced thread.
pub struct Tracee {
    /// The id user space knows the thread by: its process's pid for the
    /// leading thread, its own id otherwise.
    pub tid: KoID,
    /// The thread's own object id, the registry's key.
    pub koid: KoID,
    /// The thread's process.
    pub pid: KoID,
    /// The tracing process.
    pub tracer: KoID,
    thread: Weak<Thread>,
    state: Mutex<TraceeState>,
}

impl Tracee {
    /// The traced thread, while it lives.
    pub fn thread(&self) -> Option<Arc<Thread>> {
        self.thread.upgrade()
    }

    /// The state, locked.
    pub fn state(&self) -> MutexGuard<'_, TraceeState> {
        self.state.lock()
    }

    /// Whether the tracee is in a ptrace-stop its tracer may act on (alive,
    /// and not let go of yet).
    pub fn is_stopped(&self) -> bool {
        let s = self.state.lock();
        s.stop.is_some() && s.resume.is_none() && s.dead.is_none() && !s.detached
    }
}

/// Every traced thread, by its object id.
static TRACEES: Mutex<BTreeMap<KoID, Arc<Tracee>>> = Mutex::new(BTreeMap::new());

/// How many threads are traced: the hooks on every syscall and signal look
/// at this first, and with nothing traced pay one relaxed load.
static TRACED: AtomicUsize = AtomicUsize::new(0);

/// The pids of the processes that died traced by their parent, until the
/// parent files the death: its zombie stays one of the tracer's, which any
/// of its waits may see (`eligible_child`: `if (ptrace || (wo->wo_flags &
/// __WALL)) return 1;`), `__WCLONE` or not.
static DIED_TRACED: Mutex<alloc::collections::BTreeSet<KoID>> =
    Mutex::new(alloc::collections::BTreeSet::new());

/// Process `pid` died traced by its parent ([`DIED_TRACED`]).
pub(super) fn mark_died_traced(pid: KoID) {
    DIED_TRACED.lock().insert(pid);
}

/// Whether process `pid` died traced by its parent ([`DIED_TRACED`]),
/// forgetting it.
pub fn take_died_traced(pid: KoID) -> bool {
    DIED_TRACED.lock().remove(&pid)
}

/// Whether the leading thread of process `pid` is traced by `tracer`: a
/// child its tracer's waits see whatever the signal it dies with.
pub fn leader_traced_by(pid: KoID, tracer: KoID) -> bool {
    any_traced()
        && TRACEES
            .lock()
            .values()
            .any(|t| t.pid == pid && t.tid == pid && t.tracer == tracer && !t.state.lock().detached)
}

/// The processes whose `execve` is deciding the new image's credentials
/// ([`exec_commit`]), which [`attach`] refuses to trace meanwhile.
static EXEC_COMMITS: Mutex<alloc::collections::BTreeSet<KoID>> =
    Mutex::new(alloc::collections::BTreeSet::new());

/// Run `commit`, the credential change of an `execve` in process `proc`,
/// telling it whether a tracer without `CAP_SYS_PTRACE` holds any thread of
/// it (`LSM_UNSAFE_PTRACE`, `!ptracer_capable`).
///
/// Linux holds `cred_guard_mutex` across both `PTRACE_ATTACH`'s permission
/// check and the exec's: here the exec is marked first and the tracees are
/// looked at next, while [`attach`] files its tracee and looks for the
/// mark under one lock, so either the exec sees the tracer or the attach
/// sees the exec. Not the fast `any_traced` counter: it is read relaxed.
pub fn exec_commit<R>(proc: KoID, commit: impl FnOnce(bool) -> R) -> R {
    EXEC_COMMITS.lock().insert(proc);
    let unsafe_trace = TRACEES.lock().values().any(|t| {
        if t.pid != proc {
            return false;
        }
        let s = t.state.lock();
        !s.detached && !s.cap_at_attach
    });
    let done = commit(unsafe_trace);
    EXEC_COMMITS.lock().remove(&proc);
    done
}

/// Whether any thread on the machine is traced.
pub fn any_traced() -> bool {
    TRACED.load(Ordering::Relaxed) != 0
}

/// The tracee record of `thread`, if it is traced.
pub fn tracee_of(thread: &Thread) -> Option<Arc<Tracee>> {
    if !any_traced() {
        return None;
    }
    TRACEES.lock().get(&thread.id()).cloned()
}

/// The id user space knows `thread` by (see [`Tracee::tid`]).
pub fn linux_tid(thread: &Thread) -> KoID {
    let proc = thread.proc();
    match proc.thread_ids().first() {
        Some(&leader) if leader == thread.id() => proc.id(),
        _ => thread.id(),
    }
}

/// The thread `tid` names as a Linux tid: a process's pid is its leading
/// thread.
pub fn thread_of_tid(tid: KoID) -> Option<Arc<Thread>> {
    if let Some((_, thread)) = find_thread(tid) {
        return Some(thread);
    }
    let proc = find_task(tid)?;
    let leader = *proc.thread_ids().first()?;
    proc.get_child(leader).ok()?.downcast_arc::<Thread>().ok()
}

/// Make `thread` traced by process `tracer`. `EPERM` when it already is.
pub fn attach(
    thread: &Arc<Thread>,
    tracer: KoID,
    seized: bool,
    options: u32,
) -> LxResult<Arc<Tracee>> {
    let mut all = TRACEES.lock();
    if all.contains_key(&thread.id()) {
        return Err(LxError::EPERM);
    }
    // `cred_guard_mutex`: an exec deciding its credentials right now has
    // already asked whether it is traced, and would not see this tracer.
    if EXEC_COMMITS.lock().contains(&thread.proc().id()) {
        return Err(LxError::EAGAIN);
    }
    let t = Arc::new(Tracee {
        tid: linux_tid(thread),
        koid: thread.id(),
        pid: thread.proc().id(),
        tracer,
        thread: Arc::downgrade(thread),
        state: Mutex::new(TraceeState {
            seized,
            options,
            ..TraceeState::default()
        }),
    });
    all.insert(thread.id(), t.clone());
    TRACED.fetch_add(1, Ordering::Relaxed);
    Ok(t)
}

/// Take `t` out of the registry: `t` itself, not whatever is under its
/// KoID now. A reaped task's number goes back to the pool while its tracer
/// may still be letting go of it, and a new task traced under the same
/// number must keep its own entry.
fn forget(t: &Tracee) {
    let mut all = TRACEES.lock();
    if all
        .get(&t.koid)
        .is_some_and(|kept| core::ptr::eq(Arc::as_ptr(kept), t))
    {
        all.remove(&t.koid);
        TRACED.fetch_sub(1, Ordering::Relaxed);
    }
}

/// [`forget`] `t`, and wake its tracer's `wait*`: one that found the
/// tracee still in the registry, and nothing to report, sleeps until the
/// next child event, and the death of a child it now reaps the ordinary
/// way may have been the event before.
fn forget_and_tell(t: &Tracee) {
    forget(t);
    if let Some(tracer) = find_task(t.tracer) {
        child_event(&tracer);
    }
}

/// `PTRACE_DETACH`: let go of `t`, which goes on with `signal` (0: none).
pub fn detach(t: &Arc<Tracee>, signal: u8) {
    let_go(t, signal, true)
}

/// [`detach`], or the tracer's death (`exit_ptrace`) when `!asked`.
fn let_go(t: &Arc<Tracee>, signal: u8, asked: bool) {
    {
        let mut s = t.state.lock();
        // `PTRACE_DETACH` ends a single step (`ptrace_disable`). The
        // tracer's death does not: the tracee runs one instruction and
        // dies of the `SIGTRAP` nobody takes, as on Linux, and a program
        // left stepping (`ssdd`'s spinning children) does not spin on
        // forever.
        if asked && s.forced_tf {
            if let Some(thread) = t.thread() {
                let _ = thread.with_context(clear_step);
            }
            s.forced_tf = false;
        }
        s.detached = true;
        s.report = None;
        if s.stop.is_some() {
            s.resume = Some((Resume::Cont, signal));
        }
    }
    forget(t);
    wake(t);
}

/// Take the single-step bit out of a tracee's flags: TF on x86_64,
/// PSTATE.SS on aarch64. riscv64 has no single step.
pub fn clear_step(ctx: &mut kernel_hal::context::UserContext) {
    #[cfg(target_arch = "x86_64")]
    {
        ctx.general_mut().rflags &= !(1 << 8);
    }
    #[cfg(target_arch = "aarch64")]
    {
        let spsr = ctx.status_register() & !(regs_arm64::PSTATE_SS as usize);
        ctx.set_status_register(spsr);
    }
    #[cfg(target_arch = "riscv64")]
    let _ = ctx;
}

/// Wake the tracee to look at its state again (a resume, a detach).
pub fn wake(t: &Tracee) {
    if let Some(thread) = t.thread() {
        wake_signal_sleeper(&thread);
    }
}

/// The tracees of process `tracer`.
pub fn tracees_of(tracer: KoID) -> Vec<Arc<Tracee>> {
    if !any_traced() {
        return Vec::new();
    }
    let mine: Vec<Arc<Tracee>> = TRACEES
        .lock()
        .values()
        .filter(|t| t.tracer == tracer)
        .cloned()
        .collect();
    // A tracee whose thread object is gone without a death to report is no
    // tracee: left, a stale stop of it came back to a `wait(-1)` as a pid
    // nobody knew.
    mine.into_iter()
        .filter(|t| {
            let gone = t.state.lock().dead.is_none() && t.thread().is_none();
            if gone {
                forget(t);
            }
            !gone
        })
        .collect()
}

/// Whether a thread of process `proc` other than `me` died traced and its
/// tracer has not collected the death yet: until it has, an `execve` in
/// `me` waits (`de_thread` waits for `release_task`), also for a thread that
/// was already gone before the `execve` began.
pub fn death_uncollected(proc: KoID, me: KoID) -> bool {
    any_traced()
        && TRACEES.lock().values().any(|t| {
            if t.pid != proc || t.koid == me {
                return false;
            }
            let s = t.state.lock();
            s.dead.is_some() && !s.detached
        })
}

/// The tracee of `tracer` that user space calls `tid`.
pub fn tracee_by_tid(tracer: KoID, tid: KoID) -> Option<Arc<Tracee>> {
    tracees_of(tracer).into_iter().find(|t| t.tid == tid)
}

/// Whether the death of process `pid` is still its tracer's to collect,
/// and so hidden from the `wait*` of `waiter`, its parent
/// (`ptrace_reparented`: a traced child's exit is reported to the tracer
/// first).
pub fn death_held_from(pid: KoID, waiter: KoID) -> bool {
    if !any_traced() {
        return false;
    }
    TRACEES.lock().values().any(|t| {
        if t.pid != pid || t.tid != pid {
            return false;
        }
        let s = t.state.lock();
        let exited = || {
            t.thread()
                .is_some_and(|th| matches!(th.proc().status(), Status::Exited(_)))
        };
        if t.tracer == waiter {
            // The tracer itself: a process already marked dead whose leader
            // has not made its exit stop and died yet is not dead to it
            // either. That death comes as a report, or, for its parent, once
            // the record is gone (`thread_exited`).
            return !s.detached && s.dead.is_none() && exited();
        }
        !s.detached && (s.dead.is_some() || exited())
    })
}

/// A `PTRACE_EVENT_FORK`/`VFORK`/`CLONE` stop the clone just made is owed:
/// made now, inside the syscall, where the registers are on the thread.
/// For a `vfork` it has to come before the parent waits for the child.
pub async fn clone_event_stop(thread: &Arc<Thread>) {
    let Some(t) = tracee_of(thread) else {
        return;
    };
    let pending = t.state.lock().pending_event.take();
    if let Some(ev) = pending {
        stop(thread, &t, StopKind::Event(ev)).await;
    }
}

/// The `vfork` child `child` (its tid as the tracer sees it) has let go of
/// the parent's memory: `PTRACE_EVENT_VFORK_DONE`, if the tracer asked.
pub async fn vfork_done_stop(thread: &Arc<Thread>, child: KoID) {
    let Some(t) = tracee_of(thread) else {
        return;
    };
    if t.state.lock().options & opt::TRACEVFORKDONE == 0 {
        return;
    }
    t.state.lock().event_msg = child;
    stop(thread, &t, StopKind::Event(event::VFORK_DONE)).await;
}

/// Whether `tracer` has a tracee a `wait*` for `tid` (`None`: any) is about.
pub fn has_tracee(tracer: KoID, tid: Option<KoID>) -> bool {
    tracees_of(tracer)
        .iter()
        .any(|t| tid.is_none_or(|want| t.tid == want))
}

/// A stop or a death of a tracee of `tracer` (the one called `tid`, or any)
/// that its `wait*` has not been told about: the tracee's tid and status.
/// `consume` takes it (and forgets a dead tracee); otherwise it stays
/// (`WNOWAIT`).
pub fn take_report(tracer: KoID, tid: Option<KoID>, consume: bool) -> Option<(KoID, i32)> {
    for t in tracees_of(tracer) {
        if tid.is_some_and(|want| t.tid != want) {
            continue;
        }
        let (status, dead) = {
            let mut s = t.state.lock();
            let Some(status) = s.report else { continue };
            if consume {
                s.report = None;
            }
            (status, s.dead.is_some())
        };
        if consume && dead {
            forget(&t);
            // The parent's wait, held back until now, may see the death.
            let parent = t.state.lock().real_parent.and_then(find_task);
            if let Some(parent) = parent {
                child_event(&parent);
            }
        }
        return Some((t.tid, status));
    }
    None
}

/// Tell the tracer of `t` about a new stop or a death: its `wait*` wakes,
/// and it gets a `SIGCHLD` (`CLD_TRAPPED` for a stop).
fn notify_tracer(t: &Tracee, status: i32, stopped: bool) {
    let Some(tracer) = find_task(t.tracer) else {
        return;
    };
    child_event(&tracer);
    let uid = t
        .thread()
        .and_then(|th| th.proc().try_linux().map(|lp| lp.credentials().ruid))
        .unwrap_or(0);
    let pid = tracer.try_linux().map_or(0, |p| p.pid_vnr(t.tid));
    let mut info = SigInfo::child_state_change(pid as i32, uid, status);
    if stopped {
        info.code = crate::signal::SignalCode::CLD_TRAPPED;
    }
    // The real parent hears of a death on its own; a tracer that is the
    // parent too would be told twice.
    if stopped {
        let _ = send_signal_to_process_with_info(
            tracer.id() as usize,
            LinuxSignal::SIGCHLD,
            Some(info),
        );
    }
}

/// Whether `thread` is being killed: a stop ends for that.
fn dying(thread: &Arc<Thread>) -> bool {
    use crate::thread::ThreadExt;
    use zircon_object::task::ThreadState;
    if matches!(thread.state(), ThreadState::Dying | ThreadState::Dead)
        || matches!(thread.proc().status(), Status::Exited(_))
    {
        return true;
    }
    thread
        .try_lock_linux()
        .is_some_and(|lt| lt.signals.contains(LinuxSignal::SIGKILL))
}

/// Put `thread`, traced as `t`, in a ptrace-stop of `kind`, report it, and
/// wait until the tracer lets it go. Returns how to go on and the signal to
/// deliver; `None` when the thread is dying (or the tracer went away
/// without saying), and then it goes on as if continued with no signal.
///
/// The thread's registers must be on the thread (`put_context`) for the
/// length of the stop: that is where the tracer reads and writes them.
pub async fn stop(thread: &Arc<Thread>, t: &Arc<Tracee>, kind: StopKind) -> Option<(Resume, u8)> {
    // A thread being killed makes no stop but the exit stop: one it
    // published and then left at once would be a stop its tracer reads
    // after the thread is gone.
    if dying(thread) && kind != StopKind::Event(event::EXIT) {
        return None;
    }
    let status = {
        let mut s = t.state.lock();
        if s.detached {
            return None;
        }
        let status = stop_status(kind, s.options);
        // A syscall or event stop reads as a `SIGTRAP` whose `si_code` is
        // the stop signal of the status (`ptrace_notify`); a signal stop
        // has its own, a group-stop none.
        if matches!(
            kind,
            StopKind::SyscallEntry | StopKind::SyscallExit | StopKind::Event(_)
        ) {
            // From the tracee itself: its pid and its uid (`ptrace_notify`).
            let code = crate::signal::SignalCode((status >> 8) & 0xffff);
            let (pid, uid) = thread.proc().try_linux().map_or((0, 0), |lp| {
                (lp.pid_vnr(t.tid) as i32, lp.credentials().ruid)
            });
            let info = SigInfo::from_user(LinuxSignal::SIGTRAP, pid, uid, code);
            s.siginfo = Some(info);
        }
        s.stop = Some(kind);
        s.resume = None;
        s.interrupt = false;
        s.report = Some(status);
        status
    };
    notify_tracer(t, status, true);
    let mut park = SignalPark::new(thread);
    let out = loop {
        park.prepare();
        // The exit stop is made by a thread that is dying anyway: it waits
        // for its tracer all the same (`ptrace_event(PTRACE_EVENT_EXIT)` in
        // `do_exit`, after the kill).
        if dying(thread) && kind != StopKind::Event(event::EXIT) {
            break None;
        }
        {
            let mut s = t.state.lock();
            if let Some(r) = s.resume.take() {
                break Some(r);
            }
            if s.detached {
                break None;
            }
        }
        if find_task(t.tracer).is_none() {
            // The tracer is gone: as if it had detached.
            break None;
        }
        park.park(None).await;
    };
    let mut s = t.state.lock();
    s.stop = None;
    s.report = None;
    if let Some((mode, _)) = out {
        s.mode = mode;
    }
    out
}

/// The traced `thread` is dead, with wait status `status`: tell its tracer.
pub fn thread_exited(thread: &Thread, status: i32) {
    let Some(t) = tracee_of(thread) else {
        return;
    };
    // A leader whose process lives on (an `execve` in another thread
    // killed it, and the new leader has its pid): no death to report.
    if t.tid == t.pid && !matches!(thread.proc().status(), Status::Exited(_)) {
        forget_and_tell(&t);
        return;
    }
    // The tracer that is also the parent of a dying process hears of it as
    // its child's exit: no second report of the same death.
    // Asked of the thread's own process, not looked up by pid: by now the
    // parent may have reaped it already, and a second report of the death
    // of a pid it no longer knows is what crashed `strace -f`.
    // Decided before the death is filed: a report filed first was there
    // for the tracer's `wait*` to take until the record was forgotten, and
    // the zombie came after it, a second time (`strace -f` again).
    let parent = thread.proc().try_linux().and_then(|lp| lp.parent());
    let parent_of_leader = t.tid == t.pid && parent.as_ref().is_some_and(|p| p.id() == t.tracer);
    {
        let mut s = t.state.lock();
        if s.detached {
            return;
        }
        s.dead = Some(status);
        s.stop = None;
        if !parent_of_leader {
            s.report = Some(status);
        }
    }
    if parent_of_leader {
        if let Some(lp) = parent.as_ref().and_then(|p| p.try_linux()) {
            lp.note_traced_death(t.pid);
        }
        forget_and_tell(&t);
        return;
    }
    // Whose wait sees the death once the tracer has: the parent's, which
    // is held back until then ([`death_held_from`]).
    if t.tid == t.pid {
        t.state.lock().real_parent = thread
            .proc()
            .try_linux()
            .and_then(|lp| lp.parent())
            .map(|p| p.id());
    }
    notify_tracer(&t, status, false);
}

/// Process `tracer` is gone: its tracees go on, untraced, and those it set
/// `PTRACE_O_EXITKILL` on are killed.
pub fn tracer_exited(tracer: KoID) {
    for t in tracees_of(tracer) {
        let exitkill = t.state.lock().options & opt::EXITKILL != 0;
        if exitkill {
            if let Some(thread) = t.thread() {
                let _ = send_signal_to_process_with_info(
                    thread.proc().id() as usize,
                    LinuxSignal::SIGKILL,
                    None,
                );
            }
        }
        let_go(&t, 0, false);
    }
}

/// A new task `child` of the traced `parent`, made by a `clone` with
/// `flags`: traced too when the tracer's options (or `CLONE_PTRACE`) say
/// so, starting with a stop. Returns the event the parent reports, if any.
pub fn on_clone(parent: &Thread, child: &Arc<Thread>, flags: u64) -> Option<u8> {
    const CLONE_VFORK: u64 = 0x4000;
    const CLONE_PTRACE: u64 = 0x2000;
    const CLONE_UNTRACED: u64 = 0x0080_0000;
    const CSIGNAL: u64 = 0xff;
    let t = tracee_of(parent)?;
    let (options, seized) = {
        let s = t.state.lock();
        (s.options, s.seized)
    };
    let ev = if flags & CLONE_VFORK != 0 {
        event::VFORK
    } else if flags & CSIGNAL == LinuxSignal::SIGCHLD as u64 {
        event::FORK
    } else {
        event::CLONE
    };
    let wanted = match ev {
        event::VFORK => options & opt::TRACEVFORK != 0,
        event::FORK => options & opt::TRACEFORK != 0,
        _ => options & opt::TRACECLONE != 0,
    };
    if flags & CLONE_UNTRACED != 0 || !(wanted || flags & CLONE_PTRACE != 0) {
        return None;
    }
    if let Ok(c) = attach(child, t.tracer, seized, options) {
        c.state.lock().interrupt = true;
        let mut s = t.state.lock();
        s.event_msg = c.tid;
        if wanted {
            s.pending_event = Some(ev);
        }
    }
    wanted.then_some(ev)
}

/// An `execve` in `caller`, not the leader, runs the new image in `leader`,
/// which takes the pid: the tracing goes with it, and it owes the exec
/// event, with `caller`'s tid as the message.
pub fn exec_successor(caller: &Thread, leader: &Arc<Thread>) {
    let Some(c) = tracee_of(caller) else {
        return;
    };
    let (options, seized) = {
        let s = c.state.lock();
        (s.options, s.seized)
    };
    forget(&c);
    // The old leader's record, if it was traced too, is done with: it has
    // the same id as the new one.
    let old = TRACEES.lock().get(&leader.id()).cloned();
    if let Some(old) = old {
        forget(&old);
    }
    if let Ok(n) = attach(leader, c.tracer, seized, options) {
        n.state.lock().pending_exec = Some(c.tid);
    }
}

/// Whether thread `koid` is traced and owes its tracer the group-stop of
/// the job stop its process is in.
pub fn group_stop_owed(koid: KoID) -> bool {
    if !any_traced() {
        return false;
    }
    TRACEES.lock().get(&koid).is_some_and(|t| {
        let s = t.state.lock();
        !s.detached && !s.left_group_stop && !s.listening
    })
}

/// Whether `thread` is traced and owes its tracer a stop
/// ([`owed_interrupt`]): what a blocking wait gives way to.
pub fn interrupt_owed(thread: &Thread) -> bool {
    tracee_of(thread).is_some_and(|t| {
        let s = t.state.lock();
        s.interrupt && !s.detached
    })
}

/// The stop a tracee owes before it goes on running: the first stop of a
/// new tracee, or one `PTRACE_INTERRUPT` asked for. A seized tracee makes
/// it a `PTRACE_EVENT_STOP`; an attached one gets a `SIGSTOP`.
pub fn owed_interrupt(t: &Tracee) -> Option<StopKind> {
    let s = t.state.lock();
    if !s.interrupt || s.detached {
        return None;
    }
    Some(if s.seized {
        StopKind::Group(LinuxSignal::SIGTRAP as u8)
    } else {
        StopKind::Signal(LinuxSignal::SIGSTOP as u8)
    })
}

/// `PTRACE_PEEKTEXT`/`PEEKDATA`: read `buf.len()` bytes of `vmar` at `addr`
/// as a debugger reads them (`FOLL_FORCE`): whatever is mapped, readable to
/// the process or not. `false` where something on the way is not mapped.
pub fn peek(vmar: &VmAddressRegion, addr: usize, buf: &mut [u8]) -> bool {
    let mut done = 0;
    while done < buf.len() {
        let Some(at) = addr.checked_add(done) else {
            return false;
        };
        let n = (buf.len() - done).min(PAGE_SIZE - at % PAGE_SIZE);
        // A page the process never touched is faulted in first, as
        // `get_user_pages` does, so the read sees what the process would.
        let _ = vmar.handle_page_fault(at, MMUFlags::READ);
        match vmar.read_memory(at, &mut buf[done..done + n]) {
            Ok(got) if got == n => done += n,
            _ => return false,
        }
    }
    true
}

/// `PTRACE_POKETEXT`/`POKEDATA`: write `buf` into `vmar` at `addr` as a
/// debugger writes (`FOLL_FORCE`): a page the process may only read or run,
/// such as its code (where a breakpoint goes), is made writable for the
/// write and given its protection back. A private page gets its own copy;
/// the file behind it is not touched.
pub fn poke(vmar: &VmAddressRegion, addr: usize, buf: &[u8]) -> bool {
    let mut done = 0;
    while done < buf.len() {
        let Some(at) = addr.checked_add(done) else {
            return false;
        };
        let n = (buf.len() - done).min(PAGE_SIZE - at % PAGE_SIZE);
        let page = at & !(PAGE_SIZE - 1);
        let Some(mapping) = vmar.find_mapping(at) else {
            return false;
        };
        let Ok(flags) = mapping.get_flags(at) else {
            return false;
        };
        let forced = !flags.contains(MMUFlags::WRITE);
        if forced
            && vmar
                .protect(page, PAGE_SIZE, flags | MMUFlags::WRITE)
                .is_err()
        {
            return false;
        }
        let ok = vmar.handle_page_fault(at, MMUFlags::WRITE).is_ok()
            && matches!(vmar.write_memory(at, &buf[done..done + n]), Ok(put) if put == n);
        if forced {
            let _ = vmar.protect(page, PAGE_SIZE, flags);
        }
        if !ok {
            return false;
        }
        done += n;
    }
    true
}

/// What a wait for `pid` alone finds of ptrace's: [`wait_for_pid`].
pub enum PidWait {
    /// A stop or a death of a tracee of the waiter's, to report.
    Report(i32),
    /// Nothing yet, and nothing the ordinary wait may answer either: a
    /// tracee that is no child, or a child whose death its tracer has not
    /// collected yet.
    Hold,
    /// The ordinary wait for a child.
    Go,
}

/// What `waiter`'s wait for `pid` finds first: a tracee's stops and death
/// are the tracer's to collect, child of its or not, and a traced child's
/// death is not its parent's until then.
pub fn wait_for_pid(waiter: &Arc<Process>, pid: KoID, reap: bool) -> PidWait {
    if has_tracee(waiter.id(), Some(pid)) {
        if let Some((_, status)) = take_report(waiter.id(), Some(pid), reap) {
            return PidWait::Report(status);
        }
        let inner = waiter.linux().inner.lock();
        if !inner.children.contains_key(&pid) && !inner.reaped_children.contains_key(&pid) {
            return PidWait::Hold;
        }
    }
    if death_held_from(pid, waiter.id()) {
        PidWait::Hold
    } else {
        PidWait::Go
    }
}

/// Wake the threads of `proc` parked in a job-control stop to look again,
/// without ending the stop: a tracer that just attached wants the stop
/// turned into one it sees.
pub fn wake_job_stopped(proc: &Arc<Process>) {
    proc.signal_set(JOB_CONTINUE_SIGNAL);
}

impl LinuxProcess {
    /// The signal that stopped the process, while it is job-control
    /// stopped.
    pub fn job_stop_signal(&self) -> Option<u8> {
        let inner = self.inner.lock();
        inner.job_stopped.then_some(inner.job_stop_sig)
    }
}
