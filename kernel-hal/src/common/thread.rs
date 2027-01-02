use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use core::time::Duration;

use super::future::{SleepFuture, YieldFuture};

/// Sleeps until the specified of time.
///
/// A plain function returning the future, not an `async fn`, so that it can
/// be `#[track_caller]`: the line that called it is what `/proc/perf/kernel`
/// "timer why" names when the sleep's timer fires.
#[track_caller]
pub fn sleep_until(deadline: Duration) -> impl core::future::Future<Output = ()> {
    SleepFuture::new(deadline)
}

/// Yields execution back to the async runtime, by the task's own choice.
///
/// This is `sched_yield(2)`: the caller is asking for someone else to go
/// first, so it is filed in the scheduler's voluntary-yield lane, behind every
/// externally woken task.
pub async fn yield_now() {
    YieldFuture::voluntary().await
}

/// Gives the CPU back because the scheduler is taking it, not because the task
/// asked to.
///
/// Used by the trap path when a timeslice expires or a wake-up preemption is
/// honoured. Unlike [`yield_now`], the task re-enters the ordinary run queue:
/// it did not volunteer, so it must not wait behind every notify for as long
/// as any peer keeps waking.
pub async fn preempt_now() {
    YieldFuture::involuntary().await
}

/// Run `f`, whose wakes are sync wakes: the caller blocks right after them,
/// or the task they wake only waits again. A woken task on this CPU then does
/// not take the CPU from the caller; it runs next once the caller blocks. See
/// `executor::wake_sync`; `SYNCHANDOFF=0` on the kernel command line turns it
/// off.
pub fn wake_sync<R>(f: impl FnOnce() -> R) -> R {
    #[cfg(target_os = "none")]
    {
        executor::wake_sync(f)
    }
    #[cfg(not(target_os = "none"))]
    {
        f()
    }
}

/// Whether [`preempt_behind`] files the thread behind the woken ones. Off by
/// default; `PREEMPTBEHIND=1` on the kernel command line turns it on.
///
/// It was on by default, and a GPU desktop froze for about 20 s every minute
/// on real hardware (2x RTX 2060 SUPER, labwc and Abyss alike), gone with
/// `PREEMPTBEHIND=0`. A desktop on the GPU always has woken tasks waiting
/// (vblank timers, fence polls of a few hundred microseconds), so a thread
/// that renders in user mode, put behind them, got only the quota's 250 us
/// turns. The clients waiting for its buffers kept polling until their own
/// 10 s fence timeouts gave up. Linux's CFS has no such lane.
static PREEMPT_BEHIND: AtomicBool = AtomicBool::new(false);

/// Turn [`preempt_behind`] on or off. Called once at boot from the command
/// line.
pub fn set_preempt_behind(enabled: bool) {
    PREEMPT_BEHIND.store(enabled, Ordering::Relaxed);
}

/// Whether [`preempt_behind`] is on.
pub fn preempt_behind_enabled() -> bool {
    PREEMPT_BEHIND.load(Ordering::Relaxed)
}

/// Takes the CPU from a thread that was running in user mode, at the end of
/// its slice or for a task woken past its floor, and files it behind every
/// task that is waiting because it was woken.
///
/// A thread that is taken off the CPU this way has had the CPU for a while,
/// and every task waiting because it was woken has had none of it. With
/// [`preempt_now`] both were in one lane, served in slot order. So a busy
/// loop woken out of its turn by a frame for the network stack got the CPU
/// back for a whole slice as soon as the stack's thread blocked for a moment,
/// even while the stack's other thread and the program it served were
/// runnable. An upload beside such a loop ran at 8 MB/s against 22 alone.
///
/// The lane it goes to is the voluntary-yield lane, which the run queue still
/// serves once in every `URGENT_QUOTA` turns however busy the woken lane is
/// (`vendor/PreemptiveScheduler/src/task_collection.rs`). So it cannot starve:
/// it waits for at most that many short turns of woken threads. When
/// [`preempt_now`] was written that quota did not exist, and a thread put in
/// that lane got nothing for as long as anyone kept waking.
///
/// Off ([`set_preempt_behind`]), this is [`preempt_now`].
pub async fn preempt_behind() {
    BEHIND_STATS[0].fetch_add(1, Ordering::Relaxed);
    if !preempt_behind_enabled() {
        return YieldFuture::involuntary().await;
    }
    #[cfg(target_os = "none")]
    let behind_at = crate::timer::timer_now();
    YieldFuture::voluntary().await;
    #[cfg(target_os = "none")]
    note_behind_wait(crate::timer::timer_now().saturating_sub(behind_at));
    // Back by the run queue's quota, past a woken task that is still
    // waiting: this is a short turn, and a timer says when it is over
    // ([`quota_turn_over`]). Only a thread that came back this way gets
    // one; a quota pick of anything else is left as it was.
    #[cfg(target_os = "none")]
    if executor::quota_passed_urgent() {
        let end = crate::timer::timer_now() + Duration::from_nanos(QUOTA_TURN_NS);
        let cpu = crate::cpu::cpu_id() as usize;
        if let Some(turn) = QUOTA_TURN_END_NS.get(cpu) {
            turn.store(end.as_nanos() as u64, Ordering::Relaxed);
        }
        crate::timer::timer_set(end, alloc::boxed::Box::new(|_| {}));
        BEHIND_STATS[1].fetch_add(1, Ordering::Relaxed);
    }
}

/// A wait behind the woken ones past this is worth a `klog` line: it is
/// the starvation that froze a GPU desktop with this on by default.
#[cfg(target_os = "none")]
const BEHIND_WAIT_WARN_NS: u64 = 100_000_000;

/// When the last such line went out, so there is at most one a second.
#[cfg(target_os = "none")]
static BEHIND_WARNED_AT_NS: AtomicU64 = AtomicU64::new(0);

/// Say so when a thread put behind the woken ones waited long for the CPU.
#[cfg(target_os = "none")]
fn note_behind_wait(waited: Duration) {
    let waited_ns = waited.as_nanos() as u64;
    if waited_ns < BEHIND_WAIT_WARN_NS {
        return;
    }
    let now = crate::timer::timer_now().as_nanos() as u64;
    let last = BEHIND_WARNED_AT_NS.load(Ordering::Relaxed);
    if last != 0 && now.saturating_sub(last) < 1_000_000_000 {
        return;
    }
    if BEHIND_WARNED_AT_NS
        .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
        .is_err()
    {
        return;
    }
    crate::klog_warn!(
        "[sched] PREEMPTBEHIND: un hilo puesto detras de los despertados espero {} ms la CPU \
         (cpu {}); si el escritorio se congela, arranca sin PREEMPTBEHIND=1",
        waited_ns / 1_000_000,
        crate::cpu::cpu_id()
    );
}

/// `[put behind, quota turns given, quota turns ended by the trap path]`.
static BEHIND_STATS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// `(put behind, quota turns given, quota turns ended)` since boot, for
/// `/proc/perf/kernel`.
pub fn preempt_behind_stats() -> (u64, u64, u64) {
    (
        BEHIND_STATS[0].load(Ordering::Relaxed),
        BEHIND_STATS[1].load(Ordering::Relaxed),
        BEHIND_STATS[2].load(Ordering::Relaxed),
    )
}

/// How long a turn the run queue's quota gives a preempted thread past a
/// woken one. About what a woken thread waited for the CPU beside a busy
/// loop before [`preempt_behind`] (0.3 ms at worst, under QEMU).
const QUOTA_TURN_NS: u64 = 250_000;

/// When the quota turn running on each CPU ends; 0 for none.
static QUOTA_TURN_END_NS: [AtomicU64; crate::config::MAX_CORE_NUM] =
    [const { AtomicU64::new(0) }; crate::config::MAX_CORE_NUM];

/// Forget the quota turn on this CPU, if any: the poll of the thread that
/// had it is over, so the next thread to trap here is not cut short for it.
pub fn quota_turn_forget() {
    let cpu = crate::cpu::cpu_id() as usize;
    if let Some(turn) = QUOTA_TURN_END_NS.get(cpu) {
        if turn.load(Ordering::Relaxed) != 0 {
            turn.store(0, Ordering::Relaxed);
        }
    }
}

/// Whether the thread running on this CPU is on a quota turn
/// ([`preempt_behind`]) that is over; the turn is forgotten once it is.
/// The trap path takes the CPU back on that, floor or no floor.
pub fn quota_turn_over() -> bool {
    let cpu = crate::cpu::cpu_id() as usize;
    let Some(turn) = QUOTA_TURN_END_NS.get(cpu) else {
        return false;
    };
    let end = turn.load(Ordering::Relaxed);
    if end == 0 {
        return false;
    }
    if (crate::timer::timer_now().as_nanos() as u64) < end {
        return false;
    }
    turn.store(0, Ordering::Relaxed);
    BEHIND_STATS[2].fetch_add(1, Ordering::Relaxed);
    true
}

/// Gives the CPU back from a **synchronous** caller, which cannot `.await`.
///
/// Every other yield in this module is a future, and a future is no use to a
/// path that is synchronous all the way down. The VFS is such a path:
/// `INode::read_at` and `find` are plain methods, the kernel's `Socket` is
/// `async`, and on bare metal there is no `block_on` to bridge them (the
/// tree's `async_std::task::block_on` calls are all tests or libos). So a
/// filesystem that waits on the network — NFS — needs a way to wait that is
/// not a future.
///
/// On bare metal this parks the current executor and returns to the runtime,
/// which picks another one: the same thing `.await` would have achieved,
/// reached without one. Off bare metal (libos, and the host test build) there
/// is no executor to park, so it hands the CPU to the host scheduler.
///
/// # It may do nothing, and a caller must cope
///
/// `executor::sched_yield` carries a guard: if the current stack pointer is
/// not on the running executor's stack, the call arrived from an interrupt
/// that landed inside the runtime's resume/return window, and parking from
/// there would corrupt both the executor's saved context and the runtime's
/// own parked frame. It refuses and returns immediately.
///
/// That is not an error, and it is not rare enough to ignore: a caller must be
/// a loop that can go round again, not code that assumes time passed. Which is
/// also why this is not a `sleep` — it makes no promise about how long it
/// took, including none at all.
///
/// # It comes back as the thread that called
///
/// A poll of a thread starts by saying, to its CPU, which thread it is and
/// by loading its address space, and ends by taking the first back. Parked
/// here, the caller is in the middle of its poll while the CPU starts and
/// ends other threads' polls, so what it would come back to is no current
/// thread and the address space of whoever ran last. A `read` that waited
/// for its file's blocks and then copied them to the user's buffer copied
/// them into another process, or took a page fault nobody could resolve,
/// there being no thread to ask whose pages those were:
///
/// ```text
/// [KERNEL PAGE FAULT] vaddr=0x7d3000 flags=WRITE rip=<memcpy+0x27> have_thread=false
/// ```
///
/// So this is a [`SyncWait`] of one turn: the thread is put down before the
/// park and taken up again after it, with its address space. A wait of
/// many turns should be one `SyncWait`, which loads the address space once
/// at its end and not after every turn.
pub fn yield_now_sync() {
    SyncWait::new().yield_now();
}

/// A wait of a **synchronous** caller, of as many turns as it takes: see
/// [`yield_now_sync`], which is one of a single turn.
///
/// From its first [`yield_now`](Self::yield_now) until it is dropped the
/// thread that waits is not its CPU's current thread and its address space
/// may not be the one loaded: the tasks that run between the turns are not
/// it, and loading its address space after each turn, only for the next to
/// load another's, is two flushes of the TLB per turn. What runs between the
/// turns must not touch user memory -- it looks at the kernel's own state,
/// to see whether the wait is over. Dropping it takes the thread up again,
/// address space and all, so everything after the wait is as before it.
///
/// A parked executor is resumed by the runtime it parked in, so the thread
/// is taken up on the CPU it was put down on.
///
/// A wait that never yields costs nothing.
#[derive(Default)]
pub struct SyncWait {
    /// The thread put down, from the first turn on.
    #[cfg(target_os = "none")]
    thread: Option<alloc::sync::Arc<dyn core::any::Any + Send + Sync>>,
    #[cfg(target_os = "none")]
    away: bool,
    /// When the thread was put down: what it waits from there on is not
    /// CPU time of its own, whatever the poll it is in the middle of spans.
    #[cfg(target_os = "none")]
    since: core::time::Duration,
}

impl SyncWait {
    /// A wait that has not given the CPU away yet.
    pub const fn new() -> Self {
        Self {
            #[cfg(target_os = "none")]
            thread: None,
            #[cfg(target_os = "none")]
            away: false,
            #[cfg(target_os = "none")]
            since: core::time::Duration::ZERO,
        }
    }

    /// One turn: give the CPU back, and return when it comes again -- at
    /// once, possibly (see [`yield_now_sync`]).
    ///
    /// The turn comes back whenever the CPU has nothing else to do, so a
    /// CPU with a thread parked this way never halts: for a wait that
    /// nobody announces the end of. One whose end kicks the CPU is
    /// [`wait_kick`](Self::wait_kick).
    pub fn yield_now(&mut self) {
        self.turn(false);
    }

    /// One turn of a wait whose end kicks this CPU (a [`SyncKick`] taken
    /// here, used by whoever delivers): give the CPU back, and return when
    /// it has been kicked, when it has halted and come out of the halt, or
    /// -- with other work on it -- when its turn comes as in
    /// [`yield_now`](Self::yield_now). At once, possibly.
    ///
    /// This is what lets the CPU sleep through the wait. With `yield_now`
    /// the thread that waits for a driver in another process kept its CPU
    /// turning in the scheduler for as long as the driver took, at full
    /// power; the same call into a driver inside the kernel was a function
    /// call, with no wait to turn through.
    ///
    /// The caller looks for what it waits for **after** the kick is armed
    /// and before each call, and again after it: a kick promises a turn,
    /// not that the wait is over, and what was there before the kick was
    /// armed raises none. A kick between the look and the call is kept,
    /// and the turn given at once. A deadline is looked at when the CPU
    /// comes out of a halt, so up to an idle tick late.
    pub fn wait_kick(&mut self) {
        self.turn(true);
    }

    fn turn(&mut self, kicked: bool) {
        #[cfg(not(target_os = "none"))]
        let _ = kicked;
        #[cfg(target_os = "none")]
        {
            if !self.away {
                self.away = true;
                self.thread = crate::thread::get_current_thread();
                if let Some(thread) = self.thread.as_ref() {
                    // What the poll ran up to here is counted now, not when
                    // the poll ends, which may be seconds of waits later.
                    crate::KHANDLER.put_down_thread(thread);
                    crate::thread::set_current_thread(None);
                    // Nothing here touches user memory until the thread is
                    // taken up again, so a flush of its table need not
                    // interrupt this CPU meanwhile. Only for a thread: a
                    // kernel task that waits had put none down, and takes
                    // none up when the wait is over.
                    crate::vm::put_down_user_paging();
                    self.since = crate::timer::timer_now();
                }
            }
            note_park_with_locks();
            if kicked {
                executor::sched_yield_until_kicked();
            } else {
                executor::sched_yield();
            }
        }
        #[cfg(all(not(target_os = "none"), feature = "libos"))]
        std::thread::yield_now();
        #[cfg(all(not(target_os = "none"), not(feature = "libos")))]
        core::hint::spin_loop();
    }
}

/// Say, the first few times, that a task gives its CPU away holding a
/// kernel lock (`lock::Mutex`, `lock::RwLock`, ...).
///
/// Such a lock masks interrupts and counts in its **CPU's**
/// `lock::lock_depth()`, and the park leaves both on the CPU: every task it
/// runs until the parked one is taken up again runs at that depth, so a
/// fault there is refused containment and a guard dropped there leaves
/// interrupts masked, and a task there that spins on the lock hangs the CPU.
/// A lock held across a wait for a served disk or filesystem must be a
/// `spin` one, which the park takes along (`linux_object::fs::yielding`).
/// The served disk's own warning reads the CPU's depth, so it may name the
/// wrong caller; this names the one that parks.
#[cfg(target_os = "none")]
fn note_park_with_locks() {
    use core::sync::atomic::AtomicUsize;
    static TOLD: AtomicUsize = AtomicUsize::new(0);
    let depth = lock::lock_depth();
    if depth <= 0 || TOLD.fetch_add(1, Ordering::Relaxed) >= 4 {
        return;
    }
    // The callers, by the frame pointers: only x86_64 keeps them.
    #[cfg_attr(not(target_arch = "x86_64"), allow(unused_mut))]
    let mut chain = alloc::string::String::new();
    #[cfg(target_arch = "x86_64")]
    {
        use crate::kaddr::{is_kernel_stack_qword, is_kernel_text};
        use core::fmt::Write;
        let mut rbp: u64;
        // SAFETY: reads the frame pointer register.
        unsafe { core::arch::asm!("mov {}, rbp", out(reg) rbp, options(nomem, nostack)) };
        let mut n = 0;
        while n < 16 && is_kernel_stack_qword(rbp) {
            // SAFETY: a frame record of this thread's live stack, checked
            // above and by the bound below.
            let (next, ret) = unsafe {
                (
                    core::ptr::read_volatile(rbp as *const u64),
                    core::ptr::read_volatile((rbp + 8) as *const u64),
                )
            };
            if !is_kernel_text(ret) {
                break;
            }
            let _ = write!(chain, "\n  from {}", crate::ksyms::Addr(ret));
            n += 1;
            if next <= rbp || next - rbp > 64 * 1024 {
                break;
            }
            rbp = next;
        }
    }
    error!(
        "a task gives CPU {} away holding {depth} kernel lock(s): the CPU runs its other \
         tasks at that depth until it is taken up again{chain}",
        crate::cpu::cpu_id()
    );
}

/// Tells a CPU that what a [`SyncWait`] on it waits for has come: taken
/// by the waiter before it gives the CPU away, used by whoever delivers
/// (a signal callback on the object the answer arrives through).
///
/// Between its turns a waiter is not a task anyone can wake: it is a poll
/// frozen half way, which its CPU takes up again when it has nothing else
/// to do or, with other work queued, once every so many polls. With a
/// process computing on that CPU each of those polls is a time slice, and
/// a request answered in half a millisecond was seen 200 ms later. A kick
/// has the CPU take the frozen polls up before its next task.
///
/// A kick that finds nobody waiting does nothing, so one too many is
/// harmless; the waiter still looks for itself on every turn, so one too
/// few costs time and nothing else.
#[derive(Clone, Copy, Debug)]
pub struct SyncKick {
    cpu: usize,
}

impl SyncKick {
    /// For a wait of the thread that calls, on the CPU it runs on. Take it
    /// before the first turn, with nothing that may give the CPU away in
    /// between: a parked thread is taken up again on the CPU it parked on.
    pub fn here() -> Self {
        Self {
            cpu: crate::cpu::cpu_id() as usize,
        }
    }

    /// For a wait of a thread parked on `cpu`: what a waker that knows only
    /// which CPUs have waiters kicks (`linux_object::fs::yielding`).
    pub fn of_cpu(cpu: usize) -> Self {
        Self { cpu }
    }

    /// Have that CPU look at its waiters before it takes another task.
    pub fn kick(&self) {
        #[cfg(target_os = "none")]
        executor::kick_weak_turn(self.cpu);
        #[cfg(not(target_os = "none"))]
        let _ = self.cpu;
    }
}

/// Where the thread that waits for one answer is parked, for whoever takes
/// the answer in on its behalf.
///
/// Several threads may wait on one channel for answers each of them reads
/// for all (a served device's or filesystem's FIFO): the answer to one is
/// then read and put down by another, and the signal of its arrival was
/// raised before that -- the thread it was for may have looked in between,
/// found nothing, and parked with a [`SyncWait::wait_kick`] that nothing
/// will kick. So the one that puts an answer down kicks whoever is parked
/// for it.
///
/// The pairing is the usual one, and every step of it is SeqCst: the
/// waiter says where it parks and then looks at its answer; the other puts
/// the answer down (a SeqCst store, on its side) and then asks here.
/// Either the waiter sees the answer or the other sees the waiter.
#[derive(Debug, Default)]
pub struct KickSlot(core::sync::atomic::AtomicU32);

impl KickSlot {
    /// Nobody parked.
    pub const fn new() -> Self {
        Self(core::sync::atomic::AtomicU32::new(0))
    }

    /// The thread that calls is about to park on this CPU for the answer.
    /// It looks at the answer once more after this, and parks with nothing
    /// that may give the CPU away in between.
    pub fn park_here(&self) {
        self.0
            .store(crate::cpu::cpu_id() as u32 + 1, Ordering::SeqCst);
    }

    /// The thread is up again, or never parked.
    pub fn leave(&self) {
        self.0.store(0, Ordering::Release);
    }

    /// The answer has been put down: have the CPU its thread is parked on,
    /// if it is parked, take it up. True when there was one to kick.
    pub fn kick(&self) -> bool {
        match self.0.load(Ordering::SeqCst) {
            0 => false,
            cpu => {
                SyncKick {
                    cpu: cpu as usize - 1,
                }
                .kick();
                true
            }
        }
    }
}

#[cfg(target_os = "none")]
impl Drop for SyncWait {
    fn drop(&mut self) {
        if let Some(thread) = self.thread.take() {
            let away = crate::timer::timer_now().saturating_sub(self.since);
            crate::kstats::note_away(away.as_nanos() as u64);
            crate::KHANDLER.resume_thread(&thread, away);
            crate::thread::set_current_thread(Some(thread));
        }
    }
}

/// Whether the task each CPU is polling has given the CPU back still
/// runnable: [`yield_now`] and [`preempt_now`] wake the task before they
/// return `Pending`, and every other `Pending` waits for something to wake it.
///
/// That is Linux's line between the two context switches `getrusage` counts
/// (`__schedule`: a task that leaves in `TASK_RUNNING` was preempted, or
/// yielded, and its switch is nonvoluntary; one that leaves asleep gave the
/// CPU up). A poll cannot see it from outside: both return `Pending`.
static YIELDED: [AtomicBool; crate::config::MAX_CORE_NUM] =
    [const { AtomicBool::new(false) }; crate::config::MAX_CORE_NUM];

/// The task being polled on this CPU is giving the CPU back runnable.
pub(super) fn note_yield() {
    let cpu = crate::cpu::cpu_id() as usize;
    if let Some(yielded) = YIELDED.get(cpu) {
        yielded.store(true, Ordering::Relaxed);
    }
}

/// Whether a yield ended a poll on this CPU since the last time this was
/// asked, and forget it.
///
/// Asked before a poll, to clear what another task's poll left, and after
/// it: a `Pending` with it set left the CPU runnable, one without it went to
/// sleep.
pub fn take_yielded() -> bool {
    let cpu = crate::cpu::cpu_id() as usize;
    YIELDED
        .get(cpu)
        .is_some_and(|yielded| yielded.swap(false, Ordering::Relaxed))
}

/// Last RUN_TO_PARITY floor each CPU has already armed its timer for.
///
/// Absolute monotonic nanoseconds; `0` is "never armed". Floors only move
/// forward in time (each slice starts after the last one), so the comparison is
/// a plain `>` and a burst of traps inside one floor window costs one timer
/// instead of one per trap.
static FLOOR_ARMED_NS: [AtomicU64; crate::config::MAX_CORE_NUM] =
    [const { AtomicU64::new(0) }; crate::config::MAX_CORE_NUM];

/// Wake-up preemption requests the RUN_TO_PARITY floor denied, and the floor
/// timers armed for them. A denial with no timer is one the dedup in
/// [`should_arm_floor`] folded into a timer already pending; a denial rate far
/// above the woken task's wake rate means the same request is being turned
/// down over and over, which the timer was meant to make impossible.
static FLOOR_DENIED: AtomicU64 = AtomicU64::new(0);
static FLOOR_ARMS: AtomicU64 = AtomicU64::new(0);

/// `(wake preemptions denied by the floor, floor timers armed)` since boot.
pub fn wake_floor_stats() -> (u64, u64) {
    (
        FLOOR_DENIED.load(Ordering::Relaxed),
        FLOOR_ARMS.load(Ordering::Relaxed),
    )
}

/// Whether a floor at `deadline` still needs a timer on a CPU whose last armed
/// floor was `armed`, read at `now`.
///
/// A floor already in the past needs nothing: the request is honoured by the
/// next interrupt whatever it is, and arming for a deadline behind the clock
/// would only burn a timer. A floor this CPU has already armed for needs
/// nothing either.
pub(crate) fn should_arm_floor(now: u64, deadline: u64, armed: u64) -> bool {
    deadline > now && deadline > armed
}

/// Bring this CPU's timer forward so a *denied* wake-up preemption request is
/// honoured when the running thread's RUN_TO_PARITY floor ends, instead of at
/// the next scheduler tick.
///
/// The trap path checks the pending request on every interrupt vector, so the
/// interrupt is the whole mechanism and the callback has nothing to do. Without
/// this the floor is only nominally 0.75 ms: a thread in a userspace compute
/// loop takes no interrupt at all until the 4 ms tick, so a neighbour that
/// parks briefly and often was served once per tick and lost most of its share
/// (`eclipse-bench --only psched`, the `reparto justo` row).
pub fn arm_wake_preempt_floor(floor: Duration) {
    let cpu = crate::cpu::cpu_id() as usize;
    if cpu >= crate::config::MAX_CORE_NUM {
        return;
    }
    FLOOR_DENIED.fetch_add(1, Ordering::Relaxed);
    let now = crate::timer::timer_now().as_nanos() as u64;
    let deadline = floor.as_nanos() as u64;
    if !should_arm_floor(now, deadline, FLOOR_ARMED_NS[cpu].load(Ordering::Relaxed)) {
        return;
    }
    FLOOR_ARMS.fetch_add(1, Ordering::Relaxed);
    FLOOR_ARMED_NS[cpu].store(deadline, Ordering::Relaxed);
    crate::timer::timer_set(floor, alloc::boxed::Box::new(|_| {}));
}

#[cfg(test)]
mod floor_arm_tests {
    //! The dedup in [`should_arm_floor`], which is what keeps one timer per
    //! floor window instead of one per trap.

    use super::should_arm_floor;

    /// A floor ahead of the clock that this CPU has not armed for yet is the
    /// case the whole mechanism exists for.
    #[test]
    fn a_fresh_floor_in_the_future_gets_a_timer() {
        assert!(should_arm_floor(1_000, 1_750, 0));
        assert!(should_arm_floor(1_000, 1_750, 900));
        assert!(should_arm_floor(1_000, 1_001, 0));
    }

    /// The same floor twice is one timer: a syscall-heavy thread traps many
    /// times inside one window and must not arm on every trap.
    #[test]
    fn the_same_floor_twice_is_one_timer() {
        assert!(!should_arm_floor(1_000, 1_750, 1_750));
        assert!(!should_arm_floor(1_000, 1_750, 2_000));
    }

    /// A floor already behind the clock needs nothing: the next interrupt
    /// honours the request whatever it is.
    #[test]
    fn a_floor_already_past_needs_no_timer() {
        assert!(!should_arm_floor(1_000, 1_000, 0));
        assert!(!should_arm_floor(1_000, 999, 0));
        assert!(!should_arm_floor(1_000, 0, 0));
    }
}

#[cfg(test)]
mod kick_slot_tests {
    //! [`KickSlot`]: who is kicked when an answer is put down by a thread
    //! other than the one that waits for it.

    use super::{KickSlot, SyncWait};

    /// The one that puts an answer down asks the slot, and there is somebody
    /// to kick only between the waiter's `park_here` and its `leave`.
    #[test]
    fn a_slot_kicks_only_while_a_thread_is_parked_for_it() {
        let slot = KickSlot::new();
        assert!(!slot.kick(), "nobody waits yet");
        slot.park_here();
        assert!(slot.kick(), "the parked thread was not kicked");
        assert!(slot.kick(), "it stays parked until it says otherwise");
        slot.leave();
        assert!(!slot.kick(), "a thread that is up again was kicked");
    }

    /// The order a waiter keeps, and why: it says where it parks before its
    /// last look, so an answer put down after that look finds it. The two
    /// sides run on two real threads, started together many times, so a
    /// store-load reordering on either side (a `Release` store where SeqCst
    /// is needed) can show as a round where neither saw the other: run on one
    /// thread, in sequence, the check could not fail whatever the orderings.
    #[test]
    fn a_waiter_that_says_where_it_parks_before_looking_is_not_missed() {
        use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::Arc;
        const ROUNDS: usize = 20_000;
        struct Round {
            slot: KickSlot,
            answered: AtomicBool,
        }
        let rounds: Arc<Vec<Round>> = Arc::new(
            (0..ROUNDS)
                .map(|_| Round {
                    slot: KickSlot::new(),
                    answered: AtomicBool::new(false),
                })
                .collect(),
        );
        // Both sides spin to the start of each round, so they meet within
        // a few cycles of each other: a blocking barrier wakes them
        // microseconds apart, and the window a reordering needs is shorter.
        let ready = Arc::new(AtomicUsize::new(0));
        let deliverer = {
            let (rounds, ready) = (rounds.clone(), ready.clone());
            std::thread::spawn(move || {
                let mut kicked = Vec::with_capacity(ROUNDS);
                for (i, r) in rounds.iter().enumerate() {
                    ready.fetch_add(1, Ordering::SeqCst);
                    while ready.load(Ordering::SeqCst) < 2 * (i + 1) {
                        core::hint::spin_loop();
                    }
                    r.answered.store(true, Ordering::SeqCst);
                    kicked.push(r.slot.kick());
                }
                kicked
            })
        };
        let mut seen = Vec::with_capacity(ROUNDS);
        for (i, r) in rounds.iter().enumerate() {
            ready.fetch_add(1, Ordering::SeqCst);
            while ready.load(Ordering::SeqCst) < 2 * (i + 1) {
                core::hint::spin_loop();
            }
            r.slot.park_here();
            seen.push(r.answered.load(Ordering::SeqCst));
        }
        let kicked = deliverer.join().unwrap();
        for (i, (seen, kicked)) in seen.iter().zip(&kicked).enumerate() {
            assert!(*seen || *kicked, "round {}: neither side saw the other", i);
        }
        let mut wait = SyncWait::new();
        wait.wait_kick();
    }
}
