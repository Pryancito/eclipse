use crate::{executor::Executor, task_collection::*, waker_page::WakerRef};

#[cfg(target_arch = "x86_64")]
use crate::context::Context;
#[cfg(any(target_arch = "riscv64", target_arch = "aarch64"))]
use crate::context::ContextData as Context;

use alloc::{boxed::Box, sync::Arc, vec, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use core::{future::Future, pin::Pin};
use spin::{Mutex, MutexGuard, Once};

/// Shared with the `lock` crate (and checked against `kernel_hal::config`) so
/// every per-CPU array in the system agrees on one size.
const MAX_CORE_NUM: usize = lock::MAX_CORE_NUM;

// Two different shapes bound a cpu id in this file, and they must agree.
//
// The ready / sleeping / resched sets are `AtomicU64`, so an id has to be
// under 64 to have a bit. The runtime slots, the steal scratch and the
// voluntary-yield table are `[_; MAX_CORE_NUM]`, so it has to be under
// `MAX_CORE_NUM` to have a slot. `lock` asserts `MAX_CORE_NUM <= 64`, which
// makes the second the tighter of the two — so every guard below reads
// `MAX_CORE_NUM` and none of them spells 64. They used to: with a smaller
// `MAX_CORE_NUM` (the obvious way to stop reserving 64 x 2.6 MiB of executor
// stack on a four-core desktop) `mark_executor_ready` would set a bit for a
// cpu with no slot, `num_online_cpus` would count up to it, and the steal
// scan would write past the end of its scratch array through a raw pointer.
const _: () = assert!(
    MAX_CORE_NUM <= 64,
    "the ready/sleeping/resched sets are u64; widen them before raising MAX_CORE_NUM"
);

/// Bitmask of CPUs that have entered [`run_until_idle`] (executor ready).
/// Placement, steal and affinity use this — NOT `max(id)+1`, which could mark
/// holes as online when a higher AP starts before a lower one.
static EXECUTOR_READY: AtomicU64 = AtomicU64::new(1); // BSP bit for early spawn

#[inline]
pub(crate) fn executor_ready_mask() -> u64 {
    EXECUTOR_READY.load(Ordering::Acquire)
}

/// Set the ready mask outright, for the grace-period tests in `executor`,
/// which have to stand in for CPUs this host does not have.
/// The one lock every test that touches this module's reschedule globals
/// takes. It lives here, and not in each test module, because `waker_page`'s
/// wake tests reach these same globals through `WakerRef` — two locks would
/// leave the recorded IPI sender and the sleeping mask racing between the two
/// files. CI runs `--test-threads=1` and would never notice; anyone running
/// `cargo test` locally would, intermittently.
#[cfg(test)]
pub(crate) fn resched_test_lock() -> std::sync::MutexGuard<'static, ()> {
    crate::evaluate_log_arguments_in_tests();
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// The clock, the IPI sender and the measured halt-wake cost, swapped for a
/// test and put back by it: the words `set_now_ns_hook` and
/// `set_resched_ipi_sender` cannot store (0 = none installed). The caller
/// holds [`resched_test_lock`].
#[cfg(test)]
pub(crate) fn swap_now_ns_hook_for_test(word: usize) -> usize {
    NOW_NS_HOOK.swap(word, Ordering::SeqCst)
}

#[cfg(test)]
pub(crate) fn swap_resched_ipi_sender_for_test(word: usize) -> usize {
    RESCHED_IPI_SENDER.swap(word, Ordering::SeqCst)
}

#[cfg(test)]
pub(crate) fn swap_halt_wake_cost_for_test(ns: u64) -> u64 {
    HALT_WAKE_COST_NS.swap(ns, Ordering::SeqCst)
}

#[cfg(test)]
pub(crate) fn swap_sleeping_cpus_for_test(mask: u64) -> u64 {
    SLEEPING_CPUS.swap(mask, Ordering::SeqCst)
}

#[cfg(test)]
pub(crate) fn swap_idle_callback_for_test(word: usize) -> usize {
    IDLE_CALLBACK.swap(word, Ordering::SeqCst)
}

#[cfg(test)]
pub(crate) fn swap_idle_work_hook_for_test(word: usize) -> usize {
    IDLE_WORK_HOOK.swap(word, Ordering::SeqCst)
}

#[cfg(test)]
pub(crate) fn swap_stealable_for_test(mask: u64) -> u64 {
    STEALABLE.swap(mask, Ordering::SeqCst)
}

#[cfg(test)]
pub(crate) fn set_executor_ready_mask_for_test(mask: u64) -> u64 {
    EXECUTOR_READY.swap(mask, Ordering::SeqCst)
}

#[inline]
pub(crate) fn is_executor_ready(cpu: usize) -> bool {
    cpu < MAX_CORE_NUM && (executor_ready_mask() & (1u64 << cpu)) != 0
}

#[inline]
fn mark_executor_ready(cpu: usize) {
    if cpu < MAX_CORE_NUM {
        EXECUTOR_READY.fetch_or(1u64 << cpu, Ordering::Release);
    }
}

/// CPUs whose tasks are polled with interrupts open: those that have
/// entered [`run_until_idle`]. Not [`EXECUTOR_READY`], which starts with the
/// boot CPU's bit set so it can be handed tasks before it gets there, and
/// whose mask nothing before that point may open. See
/// `executor::open_interrupts_for_poll`.
static POLLS_OPEN: AtomicU64 = AtomicU64::new(0);

#[inline]
pub(crate) fn polls_open(cpu: usize) -> bool {
    cpu < MAX_CORE_NUM && POLLS_OPEN.load(Ordering::Relaxed) & (1u64 << cpu) != 0
}

#[inline]
pub(crate) fn mark_polls_open(cpu: usize) {
    if cpu < MAX_CORE_NUM {
        POLLS_OPEN.fetch_or(1u64 << cpu, Ordering::Relaxed);
    }
}

#[cfg(test)]
pub(crate) fn set_polls_open_mask_for_test(mask: u64) -> u64 {
    POLLS_OPEN.swap(mask, Ordering::SeqCst)
}

/// One past the highest ready logical cpu id (for `take(n)` style scans).
/// Prefer [`is_executor_ready`] / [`executor_ready_mask`] when skipping holes.
#[inline]
pub(crate) fn num_online_cpus() -> usize {
    let m = executor_ready_mask();
    if m == 0 {
        return 1;
    }
    ((64 - m.leading_zeros()) as usize).min(MAX_CORE_NUM)
}

/// Callback invoked by an executor when its CPU runs out of work, right before
/// halting to wait for an interrupt. Returns `true` if it made progress (e.g.
/// drained deferred driver jobs), in which case the executor re-checks its run
/// queue instead of halting.
static IDLE_CALLBACK: AtomicUsize = AtomicUsize::new(0);

pub fn set_idle_callback(f: fn() -> bool) {
    IDLE_CALLBACK.store(f as usize, Ordering::Release);
}

/// "Is there idle work waiting?" -- the cheap question the idle poll asks
/// between looks at the queue, so that work the idle callback would do (a
/// driver job pushed from an interrupt) ends the poll instead of waiting out
/// the window. Registered by the kernel next to the idle callback.
static IDLE_WORK_HOOK: AtomicUsize = AtomicUsize::new(0);

pub fn set_idle_work_hook(f: fn() -> bool) {
    IDLE_WORK_HOOK.store(f as usize, Ordering::Release);
}

#[inline]
pub(crate) fn idle_work_pending() -> bool {
    let Some(f) = lock::fn_slot::live_fn(IDLE_WORK_HOOK.load(Ordering::Acquire)) else {
        return false;
    };
    // SAFETY: the word came from `set_idle_work_hook`, which only takes a
    // `fn() -> bool`, and `live_fn` has judged it to be inside the kernel text.
    let f: fn() -> bool = unsafe { core::mem::transmute(f) };
    f()
}

pub(crate) fn run_idle_callback() -> bool {
    let f = IDLE_CALLBACK.load(Ordering::Acquire);
    if f != 0 {
        let f: fn() -> bool = unsafe { core::mem::transmute(f) };
        f()
    } else {
        false
    }
}

// ─── Reschedule IPI: cross-CPU wake latency ────────────────────────────────
//
// Waking a task only sets a bit in the owning CPU's waker page. If that CPU is
// halted in `wait_for_interrupt`, nothing would make it look again until its
// next periodic tick — up to a full 4 ms of added latency on every cross-CPU
// wake (pipe writes, process exits, IO completions). The executor publishes
// "I am about to halt" in `SLEEPING_CPUS`; wakers and spawners check it and
// kick the target with an IPI registered by the HAL (the scheduler cannot
// call the HAL directly — that dependency is the other way around).

/// Bitmask of logical CPUs currently inside the halt window (bit i = CPU i).
static SLEEPING_CPUS: AtomicU64 = AtomicU64::new(0);

/// Bitmask of logical CPUs with a pending *wake-up preemption* request: a task
/// became runnable on that CPU while it was busy running a different task.
///
/// Without this, a freshly woken task had to wait for the running thread's full
/// timeslice (20 ms) before the executor would even look at the run queue again
/// — the executor polls a task until it returns `Pending`, and a CPU-bound user
/// thread only returns `Pending` when its slice expires. Every interactive wake
/// (a keystroke, a pipe write, an I/O completion, a `futex` release) therefore
/// paid up to 20 ms of latency as soon as *anything* else was runnable on that
/// CPU. That is the single biggest reason the system feels slower than the
/// micro-benchmarks suggest: the benchmarks measure one task on an otherwise
/// idle machine, where this path never triggers.
///
/// Linux solves it with `check_preempt_curr` + a reschedule IPI. So do we: the
/// waker publishes the request here and kicks the target CPU, and the user-trap
/// path consumes it via [`take_need_resched`] and yields.
static NEED_RESCHED: AtomicU64 = AtomicU64::new(0);

/// Master switch for wake-up preemption, settable from the kernel command line
/// (`WAKEPREEMPT=0`).
///
/// Any scheduler change trades one workload against another, and the only
/// honest way to find out which is to run the same build both ways on the same
/// machine. Rebuilding between A and B does not qualify — the kernel binary
/// differs, so does its layout, and a QEMU/TCG run has enough variance to hide
/// the difference either way. This makes the comparison a boot parameter.
static WAKEUP_PREEMPT: AtomicBool = AtomicBool::new(true);

/// Per-CPU: **which** waker the current poll is performing a voluntary
/// `yield_now` self-wake for, by address; `0` when no yield is in flight.
/// `WakerRef::wake_by_ref` reads this to park that task in the yielded lane
/// instead of the urgent notified lane (see `waker_page`).
///
/// The identity is the point. This was a plain per-CPU flag, set around
/// `YieldFuture`'s one `wake_by_ref` call — a window of three instructions
/// with interrupts ON, which is to say a window an interrupt lands in. Any
/// wake raised on this CPU while the flag was up answered "yes, voluntary",
/// whatever task it was for: an IRQ-driven wake (net RX, a timer, a futex
/// release) for a task that happened to be mid-poll elsewhere was filed in the
/// low-priority lane and then waited behind every urgent notify on its owner's
/// queue — the exact latency inversion the two lanes exist to prevent.
///
/// A missed `end_voluntary_yield` was worse: a flag left up (a poll abandoned
/// by `oops` containment between begin and end) made that CPU answer "yes" to
/// every external wake it raised, forever. Keyed by waker, a stale marker can
/// only ever match the one task it named.
static VOLUNTARY_YIELD: [AtomicUsize; MAX_CORE_NUM] = [const { AtomicUsize::new(0) }; MAX_CORE_NUM];

/// Mark the current CPU as inside a voluntary yield self-wake for `waker_id`
/// — the address of the `WakerRef` behind the `Waker` about to be woken
/// (`Waker::data()`), which is what [`is_voluntary_yield_wake`] compares.
pub fn begin_voluntary_yield(waker_id: usize) {
    let cpu = crate::arch::cpu_id() as usize;
    if cpu < MAX_CORE_NUM {
        VOLUNTARY_YIELD[cpu].store(waker_id, Ordering::Relaxed);
    }
}

/// Clear the voluntary-yield marker for the current CPU.
pub fn end_voluntary_yield() {
    let cpu = crate::arch::cpu_id() as usize;
    if cpu < MAX_CORE_NUM {
        VOLUNTARY_YIELD[cpu].store(0, Ordering::Relaxed);
    }
}

#[inline]
pub(crate) fn is_voluntary_yield_wake(waker_id: usize) -> bool {
    let cpu = crate::arch::cpu_id() as usize;
    waker_id != 0 && cpu < MAX_CORE_NUM && VOLUNTARY_YIELD[cpu].load(Ordering::Relaxed) == waker_id
}

/// Enable/disable wake-up preemption. Called once at boot from the command
/// line; there is no reason to flip it at runtime.
pub fn set_wakeup_preempt(enabled: bool) {
    WAKEUP_PREEMPT.store(enabled, Ordering::Relaxed);
}

/// Whether wake-up preemption is enabled.
pub fn wakeup_preempt_enabled() -> bool {
    WAKEUP_PREEMPT.load(Ordering::Relaxed)
}

/// Per CPU: how deep the code running there is in [`wake_sync`].
static SYNC_WAKE_DEPTH: [AtomicUsize; MAX_CORE_NUM] = [const { AtomicUsize::new(0) }; MAX_CORE_NUM];
/// Wakes raised inside [`wake_sync`] that asked nothing of their own CPU.
static SYNC_WAKES_QUIET: AtomicU64 = AtomicU64::new(0);
/// Whether [`wake_sync`] does anything; `SYNCHANDOFF=0` turns it off.
static SYNC_WAKE_QUIET_ON: AtomicBool = AtomicBool::new(true);

/// Run `f`, whose wakes are *sync* wakes (`WF_SYNC`): the task that raises
/// them blocks right after, or the task they wake has nothing to do but wait
/// again. A wake of a task owned by this CPU then asks for no preemption of
/// the waker; the hand-off hint it leaves (`waker_page::HANDOFF_PAGE`) still
/// has the woken task polled next once the waker blocks. Wakes of tasks on
/// other CPUs, and every wake while a real-time rank is live, are unchanged.
///
/// Why: a waker preempted a moment before it blocks pays two task switches
/// for nothing, the one to the woken task and the one back, and the woken
/// task often only parks again. Two processes answering each other through a
/// seccomp listener changed hands eight times per call where four do.
///
/// Interrupts are off inside `f`, so a wake from an interrupt is never taken
/// for one of these.
pub fn wake_sync<R>(f: impl FnOnce() -> R) -> R {
    if !SYNC_WAKE_QUIET_ON.load(Ordering::Relaxed) {
        return f();
    }
    let was_on = crate::arch::intr_get();
    crate::arch::intr_off();
    let cpu = crate::arch::cpu_id() as usize;
    let depth = SYNC_WAKE_DEPTH.get(cpu);
    if let Some(d) = depth {
        d.fetch_add(1, Ordering::Relaxed);
    }
    let r = f();
    if let Some(d) = depth {
        d.fetch_sub(1, Ordering::Relaxed);
    }
    if was_on {
        crate::arch::intr_on();
    }
    r
}

/// Turn [`wake_sync`] off (`SYNCHANDOFF=0`) or back on.
pub fn set_sync_handoff(on: bool) {
    SYNC_WAKE_QUIET_ON.store(on, Ordering::Relaxed);
}

/// `(wakes that [`wake_sync`] kept from asking for a preemption)` since boot.
pub fn sync_handoff_stats() -> u64 {
    SYNC_WAKES_QUIET.load(Ordering::Relaxed)
}

/// Whether a wake of a task owned by `owner`, raised now on CPU `here`, is
/// one [`wake_sync`] keeps quiet: same CPU, inside the scope, and no
/// real-time rank anywhere that a quiet wake could leave waiting.
fn sync_wake_is_quiet(owner: usize, here: usize, depth: usize, ranked: bool) -> bool {
    owner == here && depth != 0 && !ranked
}

/// Direct hand-off: a task woken by code running on its own CPU is polled
/// next there (see `waker_page::HANDOFF_PAGE`), up to
/// `task_collection::HANDOFF_LIMIT` times in a row. Off by default:
/// `HANDOFF=1` on the kernel command line turns it on, for A/B runs on one
/// build. Under QEMU/TCG it took ~89 % of same-CPU wakes and changed the
/// channel round trip by nothing measurable; whether it pays off is a
/// question for real hardware.
static HANDOFF: AtomicBool = AtomicBool::new(false);
/// Hand-offs taken, for [`handoff_stats`].
static HANDOFFS_TAKEN: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Per CPU: whether the task its run queue handed out last was served from
/// the voluntary-yield lane by the quota, past a woken task that is still
/// waiting (see `TaskCollection::schedule`). Set at every hand-out, so it
/// always speaks of the task now being polled; read by that task with
/// [`quota_passed_urgent`].
static QUOTA_PASSED: [AtomicBool; MAX_CORE_NUM] = [const { AtomicBool::new(false) }; MAX_CORE_NUM];

pub(crate) fn note_quota_pick(cpu: usize, passed_urgent: bool) {
    if let Some(flag) = QUOTA_PASSED.get(cpu) {
        flag.store(passed_urgent, Ordering::Relaxed);
    }
}

/// Whether the task being polled on this CPU was handed out by the yield
/// lane's quota past a woken task that is waiting for the CPU. The kernel
/// gives such a task a short turn (`kernel_hal::thread::preempt_behind`).
pub fn quota_passed_urgent() -> bool {
    let cpu = crate::arch::cpu_id() as usize;
    QUOTA_PASSED
        .get(cpu)
        .is_some_and(|flag| flag.load(Ordering::Relaxed))
}

/// Enable/disable direct hand-off. Called once at boot from the command line.
pub fn set_handoff(enabled: bool) {
    HANDOFF.store(enabled, Ordering::Relaxed);
}

/// Whether direct hand-off is enabled.
pub fn handoff_enabled() -> bool {
    HANDOFF.load(Ordering::Relaxed)
}

pub(crate) fn note_handoff() {
    HANDOFFS_TAKEN.fetch_add(1, Ordering::Relaxed);
}

/// How many direct hand-offs the schedulers have taken since boot.
pub fn handoff_stats() -> u64 {
    HANDOFFS_TAKEN.load(Ordering::Relaxed)
}

/// Wake-up preemption accounting, surfaced through [`wakeup_preempt_stats`]:
/// `(requests published, requests actually consumed by a yielding thread)`.
/// A large gap means requests are being raised on CPUs that are not in user
/// mode (so the trap path never sees them) — worth knowing before tuning.
static RESCHED_REQUESTED: AtomicU64 = AtomicU64::new(0);
static RESCHED_TAKEN: AtomicU64 = AtomicU64::new(0);

/// Cross-CPU kicks not sent because a request was already pending on the target.
///
/// That coalescing is the point of [`NEED_RESCHED`] when the outstanding
/// request is about to be consumed: a burst of wakes for one CPU costs one
/// IPI instead of N. It turns into a *latch* when nothing consumes it, because
/// every later wake for that CPU then takes the same early return and the woken
/// task waits for whatever interrupt comes next. So this counter is read next
/// to `taken`/`requests`: a count that climbs while the honoured ratio stays
/// flat is that latch, not coalescing.
///
/// Counted only for a target that is neither halted nor ourselves, so that
/// every increment is an IPI that a cleared bit would really have sent. A
/// halted target is kicked anyway a few lines up, and a wake for our own CPU
/// never sends one: we are already executing here and reach the trap path
/// without an interrupt. Folding either case in would make the number read as
/// a latch on a machine that has none.
static RESCHED_SUPPRESSED: AtomicU64 = AtomicU64::new(0);

/// `(wake-up preemption requests, requests honoured, cross-CPU kicks coalesced
/// onto a request that was already pending)` since boot.
pub fn wakeup_preempt_stats() -> (u64, u64, u64) {
    (
        RESCHED_REQUESTED.load(Ordering::Relaxed),
        RESCHED_TAKEN.load(Ordering::Relaxed),
        RESCHED_SUPPRESSED.load(Ordering::Relaxed),
    )
}

/// Work-stealing accounting: `(scans, victims probed, steals ok, affinity-empty skips)`.
///
/// * `scans` — passes that entered the steal scan (idle or rebalance).
/// * `probed` — victim CPUs we `try_take_task`'d.
/// * `ok` — tasks successfully stolen.
/// * `affinity_empty` — victims with runnable tasks that none of were allowed
///   on the thief (ranked out by [`TaskCollection::ready_num_for`]).
/// * `rebalance` — pulls taken while this CPU still had one local task.
static STEAL_SCANS: AtomicU64 = AtomicU64::new(0);
static STEAL_PROBED: AtomicU64 = AtomicU64::new(0);
static STEAL_OK: AtomicU64 = AtomicU64::new(0);
static STEAL_AFFINITY_EMPTY: AtomicU64 = AtomicU64::new(0);

static STEAL_REBALANCE: AtomicU64 = AtomicU64::new(0);
/// Scans that answered "nothing anywhere" from [`STEALABLE`] alone, taking no
/// lock at all. The win this hint exists for, as a number.
static STEAL_SKIPPED: AtomicU64 = AtomicU64::new(0);

/// CPUs that may have a runnable task a thief could take: Linux's `overload`
/// hint (`rq->rd->overload` plus `nohz.idle_cpus_mask`), which is what keeps
/// idle balancing from costing more than it saves.
///
/// Why this is the hot path it is. An idle CPU leaves `hlt` on **every**
/// interrupt, falls straight back into the loop and runs the whole steal scan
/// before deciding there is nothing to do. The scan takes, per peer and per
/// pass, that peer's runtime `try_lock` and then its collection `try_lock`
/// inside `ready_num_for` -- two compare-exchanges on two cache lines the peer
/// uses in its own hot path. **A `try_lock` that fails is still an RMW**, so it
/// invalidates those lines on the owning core either way; the same lens retired
/// the blind CAS in the four stack registries. The rate is the interrupt rate
/// times the number of peers, and with several programs awake the interrupt
/// rate is thousands per second per core, so this is cache-line ping-pong
/// between cores that does no work at all -- heat, not throughput.
///
/// So: one word, read with a plain load. Bit `i` means "CPU `i` might have
/// something runnable". A thief whose peers are all clear returns without
/// touching a single lock.
///
/// The asymmetry is what makes it safe. The bit is **set generously** by every
/// path that makes a task runnable on a CPU (it already has the owner's id in
/// hand), and **cleared only by the owning CPU itself**, at the one point that
/// has just established its own queue is empty: the pre-halt recheck. So a
/// false *positive* costs one scan that finds nothing -- exactly what happens
/// today -- and a false *negative* needs the owner to clear while a wake is
/// landing, which the halt protocol already covers: either the owner's recheck
/// sees the ready bit and runs the task itself, or it halts and the waker's
/// reschedule IPI brings it back. Nothing is stolen in that window; nothing is
/// lost either.
static STEALABLE: AtomicU64 = AtomicU64::new(0);

/// A task just became runnable on `cpu`: mark it worth probing.
///
/// Read before the RMW. On a busy CPU the bit is already set, so the steady
/// state is a plain load on a line nobody else writes -- this sits on every
/// wake, and a blind `fetch_or` would have made every wake in the system an
/// RMW on one shared word, which is the very traffic this is here to remove.
#[inline]
pub(crate) fn note_stealable(cpu: usize) {
    if cpu >= MAX_CORE_NUM {
        return;
    }
    let bit = 1u64 << cpu;
    if STEALABLE.load(Ordering::Relaxed) & bit == 0 {
        STEALABLE.fetch_or(bit, Ordering::Release);
    }
}

/// `cpu` has just found its own queue empty and is about to halt.
///
/// Only the owner calls this, and only there. Ordered **before** the caller's
/// pre-halt `has_ready` recheck, so a wake that races either lands after this
/// clear and sets the bit again, or is seen by that recheck.
#[inline]
pub(crate) fn note_not_stealable(cpu: usize) {
    if cpu >= MAX_CORE_NUM {
        return;
    }
    let bit = 1u64 << cpu;
    if STEALABLE.load(Ordering::Relaxed) & bit != 0 {
        STEALABLE.fetch_and(!bit, Ordering::AcqRel);
    }
}

/// The peers a thief on `current` should consider: marked stealable, in their
/// executor loop, and not the thief itself.
///
/// A pure function so the gating can be tested without a second CPU, which is
/// the only way to test it here at all.
pub(crate) fn stealable_peers(stealable: u64, current: usize, ready: u64) -> u64 {
    let mine = if current < MAX_CORE_NUM {
        1u64 << current
    } else {
        0
    };
    stealable & ready & !mine
}

/// Victims a thief should actually probe.
///
/// `STEALABLE` alone is not enough. The owner of a task its mask forbids
/// clears that bit on the way into `hlt`: `has_ready` is false, because it
/// cannot run the task itself. The task is still on its queue. `STRANDED` is
/// the bit that says so, and a scan that does not include it never locks the
/// only CPU that holds the task — idle steal and the rebalance rescue both
/// come through here.
///
/// `stealable` must be loaded before `stranded`. The owner's clear of
/// `STEALABLE` is sequenced after `note_stranded`, so an Acquire load that
/// observes the clear also observes the mark.
pub(crate) fn steal_victim_peers(stealable: u64, stranded: u64, current: usize, ready: u64) -> u64 {
    stealable_peers(stealable | stranded, current, ready)
}

/// CPUs whose queue holds at least one task **they are not allowed to poll**.
///
/// A task whose owner CPU is forbidden by its affinity mask is refused on every
/// pass of that CPU's generator, which re-publishes it and kicks an allowed CPU
/// with `request_resched`. But the kicked CPU only looks for it where its
/// executor loop looks: `steal_task_from_other_cpu`, which runs **only when its
/// own `take_task` came up empty**. An allowed CPU that never goes idle
/// therefore never comes, and the task does not run again at all -- not late,
/// never. Two threads in a tight `sched_yield` loop pinned to one CPU are
/// enough to guarantee that, which is how this was found: a third thread pinned
/// to the same CPU, born on another one, got **one** timeslice in twenty
/// seconds while its peer got 544.590.
///
/// So the owner says so here, and an allowed CPU comes for it on its rebalance
/// tick instead of waiting to be idle. `STEALABLE` answers "is there anything
/// worth taking"; this answers the narrower "is there anything nobody else will
/// ever come for". The steal scan unions the two: the owner clears `STEALABLE`
/// on the way into `hlt`, and without this bit the task's CPU drops out of
/// every probe.
static STRANDED: AtomicU64 = AtomicU64::new(0);

/// Rescue pulls: tasks taken off a peer that was not allowed to poll them.
static STEAL_RESCUE: AtomicU64 = AtomicU64::new(0);

/// Rescue kicks: sent by an owner forwarding a stranded task, taken by the
/// kicked CPU's next pass, and taken passes whose rescue scan came back empty.
///
/// `STEAL_RESCUE` alone cannot say which link of the forward a lost wake fell
/// out of. A pinned waker that runs once in 32 wakes shows the same low rescue
/// count whether the owner never kicked, the kicked CPU never made a pass, or
/// the pass came and the scan missed -- and each of those is a different fix.
static RESCUE_KICK_SENT: AtomicU64 = AtomicU64::new(0);
static RESCUE_KICK_TAKEN: AtomicU64 = AtomicU64::new(0);
static RESCUE_KICK_EMPTY: AtomicU64 = AtomicU64::new(0);

/// `cpu`'s generator just refused a task its affinity mask forbids here.
///
/// Read before the RMW, like [`note_stealable`]: on a CPU that is already
/// marked this is a plain load, and the refusal sits on a hand-out pass.
#[inline]
pub(crate) fn note_stranded(cpu: usize) {
    if cpu >= MAX_CORE_NUM {
        return;
    }
    let bit = 1u64 << cpu;
    if STRANDED.load(Ordering::Relaxed) & bit == 0 {
        STRANDED.fetch_or(bit, Ordering::Release);
    }
}

/// `cpu` completed a hand-out pass over every page refusing nothing.
///
/// Only the owner calls this, and only from there, and only once both lanes
/// have been looked at. A stranded task sits in the **notified** lane (pass 1
/// re-publishes it) or the **yielded** lane (a `sched_yield` whose affinity
/// then moved). A full pass with no refusal in either means there is nothing
/// stranded here to come for.
#[inline]
pub(crate) fn note_not_stranded(cpu: usize) {
    if cpu >= MAX_CORE_NUM {
        return;
    }
    let bit = 1u64 << cpu;
    if STRANDED.load(Ordering::Relaxed) & bit != 0 {
        STRANDED.fetch_and(!bit, Ordering::AcqRel);
    }
}

/// The peers a CPU on `current` should go rescue from: holding a task they may
/// not poll, in their executor loop, and not itself.
///
/// A pure function for the same reason [`stealable_peers`] is one: it is the
/// only way to test the gating without a second CPU.
pub(crate) fn stranded_peers(stranded: u64, current: usize, ready: u64) -> u64 {
    let mine = if current < MAX_CORE_NUM {
        1u64 << current
    } else {
        0
    };
    stranded & ready & !mine
}

/// The raw `STRANDED` bitmap. Lets `task_collection`'s tests check that a
/// refusal in the hand-out pass actually reaches the hint -- without that link
/// the bit would simply never be set and the rescue never run.
#[cfg(test)]
pub(crate) fn stranded_mask_for_test() -> u64 {
    STRANDED.load(Ordering::SeqCst)
}

/// Clear the whole bitmap, for a test that wants a known starting point.
#[cfg(test)]
pub(crate) fn clear_stranded_for_test() {
    STRANDED.store(0, Ordering::SeqCst);
}

/// Whether this CPU has a peer worth a rescue scan right now.
#[inline]
pub(crate) fn stranded_peer_exists() -> bool {
    stranded_peers(
        STRANDED.load(Ordering::Acquire),
        crate::arch::cpu_id() as usize,
        executor_ready_mask(),
    ) != 0
}

/// Go take a task off a peer that is not allowed to poll it.
///
/// Deliberately the same scan as the idle steal -- it already ranks victims by
/// how many tasks they hold **that this CPU may run** (`ready_num_for`), which
/// is exactly the question here -- and the only thing that changes is who is
/// allowed to call it: a CPU with work of its own, on its rebalance tick,
/// rather than only an idle one.
pub(crate) fn rescue_stranded_task() -> Option<(Key, Arc<Task>, Arc<WakerRef>)> {
    let task = steal_task_min(1, false);
    if task.is_some() {
        STEAL_RESCUE.fetch_add(1, Ordering::Relaxed);
    }
    task
}

/// Tasks moved for good to the queue of a CPU their mask allows: see
/// [`adopt_stranded`].
static TASKS_MOVED: AtomicU64 = AtomicU64::new(0);

/// How many tasks have moved to the queue of a CPU they may run on.
pub fn sched_tasks_moved() -> u64 {
    TASKS_MOVED.load(Ordering::Relaxed)
}

/// A task this CPU just polled, at `key` on the queue of a CPU its mask
/// forbids (it was born there and pinned after, as `taskset` does): it
/// moves to this CPU's queue, `here`, and the waker it is polled with from
/// now on comes back. `None` when it is not such a task, or its owner is
/// busy; it is then handed back as any other.
///
/// Without the move every wake of it is forwarded from the owner's queue
/// to a CPU that may run it, a rescue scan each time, and the owner's
/// same-CPU hand-off never applies: a pipe ping-pong pinned with `taskset`
/// took 367 us a round trip against 258 us for the same pair born pinned.
pub(crate) fn adopt_stranded(
    key: Key,
    task: &Arc<Task>,
    waker: &Arc<WakerRef>,
    here: &TaskCollection,
) -> Option<Arc<WakerRef>> {
    let cpu = crate::arch::cpu_id() as usize;
    let owner = waker.owner_cpu();
    if owner == cpu
        || owner >= MAX_CORE_NUM
        || waker.forbidding_owner().is_none()
        || !task.allowed_on(cpu)
    {
        return None;
    }
    let moved;
    // The owner's runtime and queue are only `try_lock`ed, as a thief does,
    // and with interrupts off: see `steal_task_inner`.
    super::run_with_intr_saved_off! {
        moved = GLOBAL_RUNTIME
            .try_lock_cpu(owner)
            .and_then(|runtime| runtime.task_collection.move_task(key, task, waker, here))
    }
    if moved.is_some() {
        TASKS_MOVED.fetch_add(1, Ordering::Relaxed);
    }
    moved
}

/// Tasks moved for good to the CPU of the partner that keeps waking them
/// (`SCHED=eclipse`, see `eclipse_rules::join_partner_due`).
static TASKS_JOINED: AtomicU64 = AtomicU64::new(0);

/// How many tasks moved to their partner's CPU.
pub fn sched_tasks_joined() -> u64 {
    TASKS_JOINED.load(Ordering::Relaxed)
}

/// A task this CPU just polled as a sync wake, at `key` on another CPU's
/// queue, whose pair lives here: it moves to this CPU's queue, `here`, as
/// [`adopt_stranded`] moves a pinned one. `None` when it may not run here,
/// or its owner is busy; it is then handed back as any other.
pub(crate) fn adopt_partner(
    key: Key,
    task: &Arc<Task>,
    waker: &Arc<WakerRef>,
    here: &TaskCollection,
) -> Option<Arc<WakerRef>> {
    let cpu = crate::arch::cpu_id() as usize;
    let owner = waker.owner_cpu();
    if owner == cpu || owner >= MAX_CORE_NUM || !task.allowed_on(cpu) {
        return None;
    }
    let moved;
    super::run_with_intr_saved_off! {
        moved = GLOBAL_RUNTIME
            .try_lock_cpu(owner)
            .and_then(|runtime| runtime.task_collection.move_task(key, task, waker, here))
    }
    if moved.is_some() {
        TASKS_JOINED.fetch_add(1, Ordering::Relaxed);
    }
    moved
}

/// Per-CPU "an owner forwarded you a task its mask forbids there" latch.
///
/// [`kick_for_affinity`] used to be only a `request_resched`, and the kicked
/// CPU looked for the stranded task only on its rebalance tick -- one pass in
/// [`REBALANCE_EVERY`]. A CPU running a userspace spinner makes a pass only
/// when it is kicked, so a thread pinned beside it, born on another CPU, got
/// one wake in thirty-two: `eclipse-bench`'s timeslice-floor probe, a 200 us
/// waker pinned with a spinner, achieved 43 wakes a second and came back 18 ms
/// late on average. The waker page's owner never changes, so EVERY wake of such
/// a thread is a forwarded one, not just the first.
///
/// So the kick says what it is for, and the next pass on the kicked CPU
/// answers it with a rescue scan, whatever its rebalance cadence.
static RESCUE_KICK: [CacheAligned; MAX_CORE_NUM] = [const { CacheAligned::new() }; MAX_CORE_NUM];

/// Ask `cpu` to rescue a stranded task on its next pass.
///
/// Read before the store, as [`note_stranded`]: a CPU already asked costs a
/// load, not a write to a line its owner is reading on every pass.
#[inline]
pub(crate) fn note_rescue_kick(cpu: usize) {
    if cpu >= MAX_CORE_NUM {
        return;
    }
    RESCUE_KICK_SENT.fetch_add(1, Ordering::Relaxed);
    if RESCUE_KICK[cpu].0.load(Ordering::Relaxed) == 0 {
        RESCUE_KICK[cpu].0.store(1, Ordering::Release);
    }
}

/// Whether a rescue request for `cpu` is waiting for its next pass. Read by
/// the idle poll and the pre-halt recheck: the request bit that came with the
/// kick can be cleared by a scan already past its rescue, and then this is
/// the only trace left of a task that nobody else will come for.
#[inline]
pub(crate) fn rescue_kick_pending(cpu: usize) -> bool {
    cpu < MAX_CORE_NUM && RESCUE_KICK[cpu].0.load(Ordering::Acquire) != 0
}

/// Consume this CPU's rescue request, if any.
#[inline]
pub(crate) fn take_rescue_kick() -> bool {
    let cpu = crate::arch::cpu_id() as usize;
    if cpu >= MAX_CORE_NUM {
        return false;
    }
    let taken = RESCUE_KICK[cpu].0.load(Ordering::Relaxed) != 0
        && RESCUE_KICK[cpu].0.swap(0, Ordering::Acquire) != 0;
    if taken {
        RESCUE_KICK_TAKEN.fetch_add(1, Ordering::Relaxed);
    }
    taken
}

/// A pass that took a rescue kick found nothing to rescue.
#[inline]
pub(crate) fn note_rescue_kick_empty() {
    RESCUE_KICK_EMPTY.fetch_add(1, Ordering::Relaxed);
}

/// `(rescue kicks sent, kicks taken by a pass, taken kicks that rescued
/// nothing)`. See [`RESCUE_KICK_SENT`].
pub fn sched_rescue_kick_stats() -> (u64, u64, u64) {
    (
        RESCUE_KICK_SENT.load(Ordering::Relaxed),
        RESCUE_KICK_TAKEN.load(Ordering::Relaxed),
        RESCUE_KICK_EMPTY.load(Ordering::Relaxed),
    )
}

/// `(steal scans, victims probed, steals ok, affinity-empty victims skipped,
/// rebalance pulls, scans skipped by the `STEALABLE` hint, rescue pulls)`.
pub fn sched_steal_stats() -> (u64, u64, u64, u64, u64, u64, u64) {
    (
        STEAL_SCANS.load(Ordering::Relaxed),
        STEAL_PROBED.load(Ordering::Relaxed),
        STEAL_OK.load(Ordering::Relaxed),
        STEAL_AFFINITY_EMPTY.load(Ordering::Relaxed),
        STEAL_REBALANCE.load(Ordering::Relaxed),
        STEAL_SKIPPED.load(Ordering::Relaxed),
        STEAL_RESCUE.load(Ordering::Relaxed),
    )
}

/// Each CPU's SMT siblings: bit `j` set means logical CPU `j` shares a
/// physical core with this one. Published once at bring-up by the HAL, which
/// is the only layer that can see a hardware id (see
/// `kernel_hal::common::cpu_topology::CpuTopology::siblings_mask`).
///
/// All zero until then, and all zero for ever on a machine with one thread
/// per core or an architecture with no SMT at all — so everything that reads
/// it must behave exactly as it did before siblings existed when it reads a
/// zero. "No siblings known" and "no siblings" are deliberately the same
/// answer here: the only thing either can buy is a tie-break.
static SMT_SIBLINGS: [AtomicU64; MAX_CORE_NUM] = [const { AtomicU64::new(0) }; MAX_CORE_NUM];

/// Publish `cpu`'s SMT siblings. Called by the HAL as CPUs come up; a later
/// call replaces the earlier one, because the mask grows as the rest of the
/// machine registers. Out-of-range ids are dropped rather than wrapped.
pub fn set_smt_siblings(cpu: usize, mask: u64) {
    if cpu < MAX_CORE_NUM {
        SMT_SIBLINGS[cpu].store(mask & !(1u64 << cpu), Ordering::Release);
    }
}

/// The CPUs sharing a physical core with `cpu`, as the HAL last published
/// them. Zero means "nothing known", which is also what a machine without SMT
/// says.
pub(crate) fn smt_siblings(cpu: usize) -> u64 {
    if cpu < MAX_CORE_NUM {
        SMT_SIBLINGS[cpu].load(Ordering::Acquire)
    } else {
        0
    }
}

/// Where a new task goes, ranked: fewest runnable tasks first, and between
/// two CPUs that are carrying the same amount, the one whose SMT sibling is
/// **not** already busy.
///
/// The tie-break is the whole of the SMT change, and it is a tie-break on
/// purpose. Two threads of one core share its execution units, so a pair put
/// on one core runs at roughly the speed of one thread and a half while the
/// core next to it idles; the placement scan ranked purely by queue length,
/// which on an idle machine is a tie between every CPU, and the lowest id
/// won. On firmware that numbers an APIC id's thread in bit 0 — the usual
/// numbering — that put the second task on CPU 1, the sibling of CPU 0.
///
/// Load still comes first. A CPU with less work is the better home even when
/// its sibling is busy, because a queue the task has to wait in costs more
/// than a core it has to share.
pub(crate) fn placement_score(load: usize, siblings: u64, busy: u64) -> (usize, bool) {
    (load, siblings & busy != 0)
}

/// How often a non-idle CPU may scan for a balance pull. Idle steal (empty
/// local queue) is unchanged and not gated by this.
const REBALANCE_EVERY: u32 = 32;
/// A peer must be ahead by this many runnable tasks before a CPU that still
/// has local work pulls one. Stops two lightly loaded CPUs from ping-ponging.
pub(crate) const REBALANCE_MARGIN: usize = 2;
/// The proportional half of [`balance_victim_min`]: a peer must be ahead by
/// a **ninth** of what the thief already holds (`x >> 3` added to `x`, so
/// 112,5 % of it) before the difference is worth a migration. Below sixteen
/// runnable tasks it never binds — [`REBALANCE_MARGIN`] is larger — so it
/// only shows up on a machine that is genuinely piled up, which is where
/// moving a task costs more than the imbalance does.
pub(crate) const REBALANCE_SLACK_SHIFT: u32 = 3;

/// One counter with a cache line to itself.
///
/// A per-CPU array of bare atomics is per-CPU in *name* only: sixteen
/// `AtomicU32` fit in a 64-byte line, so CPUs 0..15 were writing the same line
/// and each one's RMW invalidated the other fifteen's copy. On a path that runs
/// once in a while that is invisible; on a path that runs on **every task
/// poll** it is the most contended line in the kernel, and it is paying for
/// nothing -- no CPU ever reads another's counter.
#[repr(align(64))]
pub(crate) struct CacheAligned(pub(crate) AtomicU64);

impl CacheAligned {
    pub(crate) const fn new() -> Self {
        Self(AtomicU64::new(0))
    }
}

// The whole point is that two CPUs' counters cannot land on one line, so it is
// checked at compile time rather than hoped for: an `align` that a future field
// or a different target quietly widened past would put the padding back to
// work, and a size BELOW the line is what lets two of them share one.
const _: () = assert!(
    core::mem::align_of::<CacheAligned>() == 64 && core::mem::size_of::<CacheAligned>() == 64,
    "CacheAligned must be exactly one 64-byte line, or per-CPU counters share one"
);
// 64 cores x 64 bytes = 4 KiB of BSS per array. Paid once, statically, against
// a line that was being invalidated tens of thousands of times a second.
const _: () = assert!(
    MAX_CORE_NUM == 64,
    "the 4 KiB-per-array figure above is for 64 cores: re-check it if this moves"
);

/// Per-CPU poll counter for [`rebalance_due`], one cache line each.
///
/// `u64` rather than `u32` only because the padding makes the width free, and
/// `REBALANCE_EVERY` divides both wrap points so the cadence is unchanged.
static REBALANCE_TICK: [CacheAligned; MAX_CORE_NUM] = [const { CacheAligned::new() }; MAX_CORE_NUM];

/// True once every [`REBALANCE_EVERY`] polls on this CPU.
pub(crate) fn rebalance_due() -> bool {
    let cpu = crate::arch::cpu_id() as usize;
    if cpu >= MAX_CORE_NUM {
        return false;
    }
    REBALANCE_TICK[cpu].0.fetch_add(1, Ordering::Relaxed) % REBALANCE_EVERY as u64 == 0
}

/// How many runnable tasks a peer must hold before a CPU that already has
/// `local_ready` of its own takes one off it.
///
/// `local_ready` plus a slack, and the slack is the larger of two:
///
/// * **[`REBALANCE_MARGIN`]** — moving one task must not invert the pair. At
///   a difference of one, the thief ends up ahead of its victim and the next
///   tick hands the task straight back; the margin is what stops that.
/// * **`local_ready / REBALANCE_SLACK_SHIFT`** — the proportional part, which
///   is Linux's `imbalance_pct` in spirit: a difference of two tasks between
///   two CPUs that are each running forty is noise, and chasing it costs a
///   migration's worth of cold cache for nothing.
///
/// The reason this function exists at all is the condition it replaces. The
/// pull used to require `local_ready == 1`, so a CPU with two or more
/// runnable tasks never pulled — which makes a lopsided split a **fixed
/// point** rather than a transient. Under the old rule `24/2/2/2` and
/// `12/3/3/2` stand for ever, and a run that starts `16/0/0/0` settles at
/// `10/2/2/2`, because the three light CPUs stop pulling the moment they
/// reach two. Only the idle steal (`local_ready == 0`) and the stranded
/// rescue moved anything after that. Those same splits now settle to within
/// the slack; `settling_a_lopsided_split` runs them.
///
/// It stays self-limiting at the top: the threshold grows with the thief's
/// own backlog, so the busiest CPU never qualifies as a thief and the pull
/// cannot become the ping-pong the margin was added to prevent.
pub(crate) fn balance_victim_min(local_ready: usize) -> usize {
    let slack = REBALANCE_MARGIN.max(local_ready >> REBALANCE_SLACK_SHIFT);
    local_ready.saturating_add(slack)
}

/// Pull while we still have local work only when some peer is clearly ahead:
/// at least [`balance_victim_min`] runnable tasks. `local_ready == 0` is the
/// idle-steal path and is not this predicate's business.
pub(crate) fn should_pull_for_balance(local_ready: usize, richest_victim: usize) -> bool {
    local_ready >= 1 && richest_victim >= balance_victim_min(local_ready)
}

/// Weak-executor accounting: `(created, peak live per CPU, soft-cap hits)`.
static WEAK_CREATED: AtomicU64 = AtomicU64::new(0);
static WEAK_PEAK: AtomicU64 = AtomicU64::new(0);
static WEAK_CAP_HITS: AtomicU64 = AtomicU64::new(0);

/// Soft ceiling on outstanding weak executors per CPU. Past this we still
/// create (a mid-poll future cannot be dropped), but the counter tells us the
/// preempt churn is outrunning weak drain — the signal to look at timeslices
/// / wakeup-preempt before touching `STACK_SIZE`.
const MAX_WEAK_PER_CPU: usize = 16;

/// Hard ceiling on parked weak executors on one CPU. Past it a mid-poll
/// preemption no longer freezes the poll in a new executor: the parked
/// frames get a turn and the frozen poll goes on where it was, as a kernel
/// path that does not yield. Each frame is a 2.6 MiB stack, and with no
/// ceiling a desktop opening an Electron app parked thousands of them: the
/// 2048 slots of the stack window and then 4.9 GiB of the heap, until the
/// next stack could not be had and the kernel stopped (2026-12-31).
pub(crate) const MAX_WEAK_HARD_PER_CPU: usize = 64;

/// Hard ceiling on parked weak executors on all CPUs together: half the
/// stack window (`VMAP_STACK_SLOTS`), so the strong executors, the pool and
/// the stacks waiting out a grace period still find slots in it.
pub(crate) const MAX_WEAK_TOTAL: usize = 1024;

/// Mid-poll preemptions that let the poll go on because a ceiling was
/// reached or no stack could be had: `(at a ceiling, no stack)`.
static WEAK_REFUSED_CAP: AtomicU64 = AtomicU64::new(0);
static WEAK_REFUSED_NO_STACK: AtomicU64 = AtomicU64::new(0);

/// `(refused at a ceiling, refused for want of a stack)` since boot.
pub fn sched_weak_refusals() -> (u64, u64) {
    (
        WEAK_REFUSED_CAP.load(Ordering::Relaxed),
        WEAK_REFUSED_NO_STACK.load(Ordering::Relaxed),
    )
}

/// Whether one more weak executor may be parked, with `here` parked on this
/// CPU and `total` on all of them.
pub(crate) fn weak_park_allowed(here: usize, total: usize) -> bool {
    here < MAX_WEAK_HARD_PER_CPU && total < MAX_WEAK_TOTAL
}

/// Parked weak executors on all CPUs, as each last published its count.
pub fn weak_waiting_total() -> usize {
    WEAK_WAITING
        .iter()
        .map(|w| w.0.load(Ordering::Relaxed) as usize)
        .sum()
}

/// `(weak executors created, peak live weaks on any CPU, soft-cap hits)`.
pub fn sched_weak_stats() -> (u64, u64, u64) {
    (
        WEAK_CREATED.load(Ordering::Relaxed),
        WEAK_PEAK.load(Ordering::Relaxed),
        WEAK_CAP_HITS.load(Ordering::Relaxed),
    )
}

/// How many parked weak executors each CPU has waiting for a turn.
///
/// A weak executor is a task's poll frozen mid-poll. The frozen frame still
/// holds that task's **borrow**, and the queue defers a borrowed slot's wakes
/// (`WakerPage::take_yielded`), so until the frame is resumed the task cannot
/// run again -- not stolen, not woken, not anything. Resuming them only when the
/// strong executor runs out of work therefore starves exactly the case where it
/// never does: two threads doing nothing but `sched_yield(2)` on one CPU
/// measured 547.763 turns for one and **0 in twenty seconds** for the other,
/// which is the `sched_yield()` that never returns.
///
/// Read at the head of `Executor::run`, so it has to be cheap: one relaxed load
/// of this CPU's own slot, on a line no other core writes.
static WEAK_WAITING: [CacheAligned; MAX_CORE_NUM] = [const { CacheAligned::new() }; MAX_CORE_NUM];

/// Publish this CPU's count of parked weak executors.
fn publish_weak_waiting(live: usize) {
    let cpu = crate::arch::cpu_id() as usize;
    if cpu < MAX_CORE_NUM {
        WEAK_WAITING[cpu].0.store(live as u64, Ordering::Relaxed);
    }
}

/// How many parked weak executors this CPU has waiting.
#[inline]
pub(crate) fn weak_waiting_here() -> u64 {
    let cpu = crate::arch::cpu_id() as usize;
    if cpu >= MAX_CORE_NUM {
        return 0;
    }
    WEAK_WAITING[cpu].0.load(Ordering::Relaxed)
}

/// A parked weak executor on each CPU has been told that what it waits for
/// is there.
///
/// The cadence below is for a frame nobody knows anything about. A thread
/// that parked itself waiting for an answer (a `SyncWait`: a request to a
/// filesystem or disk server) is a different case: the moment the answer
/// arrives, the frame can finish, and making it wait out 8 polls -- each a
/// whole time slice when the other task on the CPU is computing -- turned a
/// half-millisecond request into 200 ms. Whoever delivers the answer sets
/// this, and the strong executor gives the frames a turn before the next
/// task that is not itself waiting because it was woken, and after a couple
/// of those at most (see [`kick_goes_now`]).
static WEAK_KICK: [CacheAligned; MAX_CORE_NUM] = [const { CacheAligned::new() }; MAX_CORE_NUM];

/// Ask `cpu` to give its parked weak executors a turn before its next task,
/// and to come out of its halt for it. From any CPU, any context: a store
/// and a load, and an interrupt only for a CPU that sleeps.
///
/// A CPU whose parked frames all wait for a kick halts when it has nothing
/// else to do (see [`idle_weak_turn_due`]), so the kick has to reach a halted
/// CPU as a wake does. The same pairing: the kick is stored and then the
/// sleeping mask read, both SeqCst, against the CPU's publish of "sleeping"
/// and then its look at the kick ([`weak_kick_before_halt`]). Either this
/// sees the CPU sleeping and interrupts it, or the kick is seen by that
/// look and the CPU does not halt. A CPU in the idle poll looks at the kick
/// itself. The CPU that calls is awake: it needs no interrupt.
pub fn kick_weak_turn(cpu: usize) {
    if cpu >= MAX_CORE_NUM {
        return;
    }
    WEAK_KICK[cpu].0.store(1, Ordering::SeqCst);
    if cpu == crate::arch::cpu_id() as usize {
        return;
    }
    if SLEEPING_CPUS.load(Ordering::SeqCst) & (1 << cpu) != 0 {
        WEAK_KICK_IPIS.fetch_add(1, Ordering::Relaxed);
        send_resched_ipi(cpu);
    } else if !cpu_polling(cpu) {
        // Busy with a task that computes -- a vCPU in its guest, a hog in
        // user mode -- the CPU used to give the frame its turn only when
        // that task's slice ran out: the answer to a disk or audio request
        // sat there for a whole slice. A reschedule request makes it yield
        // at its next trap, which the IPI brings now (coalesced, one per
        // request still pending).
        request_resched(cpu as u8);
    }
}

/// Whether a CPU may halt with frames parked on it that wait for a kick
/// (the default), or gives them a turn whenever it has nothing else to do,
/// as it did before. `SYNCHALT=0` on the command line, to measure the
/// difference on one image. Either way is safe at any moment: a frame
/// given turns it did not need looks and parks again.
static WEAK_HALT_ON: AtomicBool = AtomicBool::new(true);

/// Let CPUs halt with frames parked that wait for a kick, or not.
pub fn set_weak_halt(on: bool) {
    WEAK_HALT_ON.store(on, Ordering::Relaxed);
}

/// Whether CPUs halt with frames parked that wait for a kick.
#[inline]
pub(crate) fn weak_halt_enabled() -> bool {
    WEAK_HALT_ON.load(Ordering::Relaxed)
}

/// Halts a CPU took with a frame parked on it that waits for a kick, and
/// kicks that had to interrupt a halted CPU.
static WEAK_HALTS: AtomicU64 = AtomicU64::new(0);
static WEAK_KICK_IPIS: AtomicU64 = AtomicU64::new(0);

/// `(halts taken with a parked frame waiting for a kick, kicks that
/// interrupted a halted CPU)` for `/proc/perf`.
pub fn weak_halt_stats() -> (u64, u64) {
    (
        WEAK_HALTS.load(Ordering::Relaxed),
        WEAK_KICK_IPIS.load(Ordering::Relaxed),
    )
}

/// This CPU is about to halt with frames parked on it.
#[inline]
pub(crate) fn note_weak_halt() {
    WEAK_HALTS.fetch_add(1, Ordering::Relaxed);
}

/// Whether a CPU with nothing to run gives its parked weak executors a turn
/// instead of polling its queue and halting.
///
/// `parked` frames are parked on it, `wait_kick` of them with nothing to do
/// until the CPU is kicked ([`sched_yield_until_kicked`]). A frame that does
/// not wait for a kick was preempted or gave one turn away: it can go on,
/// and an idle CPU is where it does. One that waits for a kick goes on when
/// the kick has come, and once after each halt, to look at its deadline.
/// With none of the three the turn would be a look that finds nothing, and
/// taking it every time made a busy loop of every wait for another process.
///
/// Pure, as [`weak_turn_due`] is: of the two ways to get it wrong, one never
/// takes a waiter up again and the other never lets the CPU sleep.
pub(crate) fn idle_weak_turn_due(
    parked: usize,
    wait_kick: usize,
    kicked: bool,
    owed: bool,
) -> bool {
    parked != 0 && (parked > wait_kick || kicked || owed)
}

/// How many woken tasks a kicked weak turn lets go first.
///
/// Going ahead of a task that was woken has a price: the parked thread is
/// preempted for it a moment later, in user mode, and its next wait parks
/// out of an ordinary poll, which costs a new executor (a filesystem
/// benchmark on a quiet machine took 7 % longer that way). Waiting for all
/// of them has another: beside a loop that starts processes there is always
/// one more, and the turn came only by the cadence, 130 ms a request. Two
/// is the server that answered finishing its turn and the driver under it.
pub(crate) const WEAK_KICK_PATIENCE: u32 = 2;

/// Whether a kicked weak turn is given on this pass: when no woken task is
/// waiting, or when `waited` passes have already been given to them.
pub(crate) fn kick_goes_now(woken_ready: bool, waited: u32) -> bool {
    !woken_ready || waited >= WEAK_KICK_PATIENCE
}

/// Whether a turn has been asked for on this CPU and not yet taken.
#[inline]
pub(crate) fn weak_kick_pending() -> bool {
    let cpu = crate::arch::cpu_id() as usize;
    cpu < MAX_CORE_NUM && WEAK_KICK[cpu].0.load(Ordering::Relaxed) != 0
}

/// Whether this CPU owes the run queue a look before it goes on with what
/// it runs: a woken task's reschedule request ([`need_resched_pending`]) or
/// a weak turn that was asked for ([`kick_weak_turn`]). For a vCPU about to
/// enter its guest, where nothing but the next host interrupt brings the CPU
/// back: with the kick ignored, a parked thread whose answer had come waited
/// a tick for each woken vCPU let go ahead of it (`WEAK_KICK_PATIENCE`).
///
/// A kick counts only with a frame parked here to take it. One for a wait
/// that is over (the answer came before the thread parked: routine) has
/// nobody to give the turn to, and the run loop drops it only on its next
/// pass; owed until then, it sent a vCPU that yields for it straight back
/// to the run queue, forever, with the CPU at 100 %.
pub fn turn_owed_here() -> bool {
    need_resched_pending() || (weak_kick_pending() && weak_waiting_here() != 0)
}

/// [`weak_kick_pending`] for the look a CPU takes after it has published
/// that it sleeps: SeqCst, the other half of [`kick_weak_turn`]'s pairing.
#[inline]
pub(crate) fn weak_kick_before_halt(cpu: usize) -> bool {
    cpu < MAX_CORE_NUM && WEAK_KICK[cpu].0.load(Ordering::SeqCst) != 0
}

/// Whether a turn was asked for on this CPU; asking is forgotten by the
/// answer. A relaxed load of this CPU's own line when nothing was asked.
#[inline]
pub(crate) fn take_weak_kick() -> bool {
    let cpu = crate::arch::cpu_id() as usize;
    if cpu >= MAX_CORE_NUM || WEAK_KICK[cpu].0.load(Ordering::Relaxed) == 0 {
        return false;
    }
    WEAK_KICK[cpu].0.swap(0, Ordering::AcqRel) != 0
}

/// Polls the strong executor may take before a parked weak executor gets a turn.
///
/// Small, because what is waiting is a task that cannot run at all until the
/// frame is resumed; large enough that a weak executor which parks again
/// immediately cannot take the queue over. Eight is one slice's worth of a
/// yield-heavy loop and a rounding error on anything else.
pub(crate) const WEAK_TURN_EVERY: u64 = 8;

/// How far the cadence may be doubled when the turns free nothing.
///
/// 8 polls is the right cadence for the case the turn exists for: a frozen
/// frame holding a borrow that the next resume releases. It is the wrong
/// cadence for a frame that *cannot* finish yet, because then every turn is a
/// stack switch -- plus one per live frame inside the weak loop -- that buys
/// nothing, forever, on a CPU that never drains its queue. Six doublings put
/// the worst case at one turn per 512 polls and keep the good case at 8.
pub(crate) const WEAK_TURN_MAX_BACKOFF: u32 = 6;

/// The poll cadence for the weak turn, given how many turns in a row have come
/// back with the same number of frames still parked.
pub(crate) fn weak_turn_interval(barren_turns: u32, every: u64) -> u64 {
    every << barren_turns.min(WEAK_TURN_MAX_BACKOFF)
}

/// The longest a parked weak executor waits for a turn by the clock,
/// whatever the poll cadence says.
///
/// The cadence counts polls, and a poll is as long as the task makes it:
/// beside a vCPU in its guest a poll lasts until the next host interrupt,
/// up to a 4 ms tick, so 8 polls were 32 ms and the backed-off 512 two
/// seconds -- a PulseAudio thread parked on its address space's lock (a
/// `munmap` of malloc's) lost that much, and the music played in slow
/// motion while QEMU ran. Two milliseconds bounds the cost of a stuck frame
/// at one stack switch per 2 ms and the wait of a frame that can go at
/// about one host tick.
pub(crate) const WEAK_TURN_MAX_WAIT_NS: u64 = 2_000_000;

/// Whether the parked weak executors have waited [`WEAK_TURN_MAX_WAIT_NS`]
/// since their last turn: `since` is when that was (`None` when the clock
/// is not known, and then only the cadence counts).
pub(crate) fn weak_turn_overdue(waiting: u64, since: Option<u64>, now: Option<u64>) -> bool {
    match (since, now) {
        (Some(since), Some(now)) => {
            waiting != 0 && now.saturating_sub(since) >= WEAK_TURN_MAX_WAIT_NS
        }
        _ => false,
    }
}

/// Whether the strong executor should hand the CPU to a parked weak executor
/// before taking another task.
///
/// Pure, so the policy can be tested without an executor: the condition lives
/// in the hottest loop in the kernel and the two ways to get it wrong -- never
/// yielding, and yielding every pass -- are a starved task and a starved queue.
pub(crate) fn weak_turn_due(waiting: u64, polls_since: u64, every: u64) -> bool {
    waiting != 0 && polls_since >= every
}

/// [`weak_turn_due`], or a turn that was asked for (see [`kick_weak_turn`]):
/// with frames parked, a kick is a turn now, whatever the cadence says.
pub(crate) fn weak_turn_wanted(waiting: u64, polls_since: u64, every: u64, kicked: bool) -> bool {
    waiting != 0 && (kicked || polls_since >= every)
}

fn note_weak_live(live: usize) {
    let live = live as u64;
    let mut cur = WEAK_PEAK.load(Ordering::Relaxed);
    while live > cur {
        match WEAK_PEAK.compare_exchange_weak(cur, live, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break,
            Err(v) => cur = v,
        }
    }
}

// ─── Wake-to-run latency: how long a runnable task waits for a CPU ─────────
//
// Every other probe in this crate measures a mechanism in isolation: handing a
// task out of the queue is 92 ns, publishing an external wake is 15 ns, the
// pre-halt recheck is 9. None of that explains a pipe round trip that costs
// 186 us on real hardware against Linux's 6, and the layers above have been
// ruled out by the same kind of measurement -- `linux-object`'s `benches/ipc`
// puts the whole software half of that round trip, the signal wrapper
// included, at 475 ns.
//
// So the time is not in the work. It is in the WAIT: between the moment a task
// became runnable and the moment some CPU polled it. That interval is the one
// thing nothing here could see, because its two ends live in different
// modules, usually on different CPUs, and nothing travels between them but a
// bit in a lane. This measures it, from the publish in
// `WakerRef::wake_by_ref` to the claim in `TaskCollection::schedule`.
//
// What it is for is to tell three explanations apart, which no counter here
// can today:
//
//  * the wake is serviced at once, and the 186 us is somewhere else entirely;
//  * the wake waits for an interrupt, and the interrupt is a timer -- the
//    LAPIC arm floor is 200 us, so a wait near 100 us on average is this one;
//  * the wake waits for the running thread's RUN_TO_PARITY floor (750 us).
//
// The cost: a clock read on the publish and another on the claim, against a
// ~15 ns wake. So it is SAMPLED -- one wake in `WAKE_SAMPLE_PERIOD` -- and the
// decision is taken before the clock is read at all. A sampled wake is the one
// that carries a stamp, so the claim side needs no sampling rule of its own:
// an unstamped slot costs it one relaxed swap.

/// Clock hook: absolute monotonic nanoseconds. The scheduler cannot call the
/// HAL (that dependency runs the other way), so the HAL installs its clock
/// here at boot exactly as it installs [`RESCHED_IPI_SENDER`].
static NOW_NS_HOOK: AtomicUsize = AtomicUsize::new(0);

/// Install the monotonic clock the latency probe reads. Without it the probe
/// records nothing at all, which is the right answer for a build whose HAL
/// never offered a clock -- never a zero latency, which would read as a
/// scheduler that hands out CPUs instantly.
pub fn set_now_ns_hook(f: fn() -> u64) {
    NOW_NS_HOOK.store(f as usize, Ordering::Release);
}

/// [`now_ns`] for the rest of the crate.
#[inline]
pub(crate) fn now_ns_pub() -> Option<u64> {
    now_ns()
}

/// The clock, or `None` when none is installed.
#[inline]
fn now_ns() -> Option<u64> {
    // Judged before the jump, as the IPI sender is: this runs from the waker
    // path, where a wild word would be an indirect call into nowhere.
    let f = lock::fn_slot::live_fn(NOW_NS_HOOK.load(Ordering::Acquire))?;
    // SAFETY: the word came from `set_now_ns_hook`, which only ever takes a
    // `fn() -> u64`, and `live_fn` has judged it to be inside the kernel text.
    let f: fn() -> u64 = unsafe { core::mem::transmute(f) };
    Some(f())
}

/// One wake in this many is stamped. A power of two so the sampler is a mask.
/// Public because a reader of [`wake_latency_stats`] cannot interpret the
/// sample count without it, and a copy of the number in the printing code
/// would drift from this one in silence.
pub const WAKE_SAMPLE_PERIOD: u64 = 16;

/// Master switch for the latency probe, settable from the kernel command line
/// (`WAKELAT=0`). Off, the publish path does not even read the sampler.
static WAKE_LATENCY: AtomicBool = AtomicBool::new(true);

/// Enable/disable the wake-to-run latency probe.
pub fn set_wake_latency(enabled: bool) {
    WAKE_LATENCY.store(enabled, Ordering::Relaxed);
}

/// Whether the wake-to-run latency probe is enabled.
pub fn wake_latency_enabled() -> bool {
    WAKE_LATENCY.load(Ordering::Relaxed)
}

/// How many wakes have passed the publish path on each CPU, for the sampler.
///
/// Per CPU, and read-then-written rather than incremented atomically, for the
/// reason the whole crate is shaped around: a `lock`-prefixed RMW on a word
/// every CPU writes costs ~8 ns with no contention and hundreds under it, and
/// this sits on EVERY external wake, which is itself only ~15 ns. A single
/// global counter measured 11.9 ns for the declining path -- the probe would
/// have been half the price of the thing it measures, and the same mistake
/// `note_stealable` and the syscall ring (`TRACE_HEAD`, 313 ns with three
/// threads alongside) were each rewritten to avoid.
///
/// A sampler does not need the count to be exact. Two wakes racing on one
/// CPU's word can lose an increment; the only consequence is that this CPU
/// samples one wake earlier or later than it would have, which no reading of
/// a distribution depends on.
static WAKE_SEEN: [AtomicU64; MAX_CORE_NUM] = [const { AtomicU64::new(0) }; MAX_CORE_NUM];

/// Bits a packed stamp gives the clock; the rest carry the publishing CPU.
const WAKE_STAMP_NS_BITS: u32 = 56;
const WAKE_STAMP_NS_MASK: u64 = (1u64 << WAKE_STAMP_NS_BITS) - 1;

/// Pack `(cpu, ns)` into one non-zero word for a slot's wake stamp.
///
/// Non-zero is a requirement, not a nicety: zero is the lane's "nothing to
/// measure" value, so a clock that answers 0 (the first nanosecond of the
/// boot, or a stub) must still pack to something a slot can hold. 56 bits of
/// nanoseconds is 2.2 years of uptime, and the CPU goes in the rest because
/// the claim side has no other way to tell a wake it serviced itself from one
/// it was sent across the machine -- which is the difference between "the
/// waker handed over its own CPU" and "an IPI had to travel".
pub(crate) fn pack_wake_stamp(cpu: u8, ns: u64) -> u64 {
    ((cpu as u64) << WAKE_STAMP_NS_BITS) | (ns & WAKE_STAMP_NS_MASK) | 1
}

/// `(cpu, ns)` back out of a packed stamp. The low bit is the one
/// [`pack_wake_stamp`] forced, so it is not part of the clock.
pub(crate) fn unpack_wake_stamp(packed: u64) -> (u8, u64) {
    (
        (packed >> WAKE_STAMP_NS_BITS) as u8,
        packed & WAKE_STAMP_NS_MASK & !1,
    )
}

/// The stamp this wake should carry, or `None` to leave the slot unstamped.
///
/// Called from the publish path on every external wake that is not deferred,
/// so the order matters: the switch first (a relaxed load), then the sampler
/// (one relaxed RMW), and only then the clock. A build with the probe off
/// never reads either of the other two.
#[inline]
pub(crate) fn sample_wake_stamp() -> Option<u64> {
    if !WAKE_LATENCY.load(Ordering::Relaxed) {
        return None;
    }
    let cpu = crate::arch::cpu_id() as usize;
    if cpu >= MAX_CORE_NUM {
        return None;
    }
    let n = WAKE_SEEN[cpu].load(Ordering::Relaxed);
    WAKE_SEEN[cpu].store(n.wrapping_add(1), Ordering::Relaxed);
    if n % WAKE_SAMPLE_PERIOD != 0 {
        return None;
    }
    let ns = now_ns()?;
    Some(pack_wake_stamp(cpu as u8, ns))
}

/// Buckets of the latency histogram. Index 0 is "under a microsecond" and each
/// one after it is a doubling from there, so bucket `i` is
/// `[2^(i-1), 2^i)` microseconds and the last saturates at 2^14 us = 16.4 ms
/// or more.
pub const WAKE_LATENCY_BUCKETS: usize = 16;

/// Which bucket a latency of `ns` falls in.
///
/// Pure, so the boundaries can be tested rather than read off a report. The
/// first bucket is deliberately wide: a wake serviced in under a microsecond
/// is a wake that did not wait, and splitting that further would only report
/// the cost of the two clock reads.
pub(crate) fn wake_latency_bucket(ns: u64) -> usize {
    if ns < 1_000 {
        return 0;
    }
    // `ilog2` of the latency in whole microseconds, plus one for the bucket
    // that "under a microsecond" occupies. Saturating at the top bucket, which
    // therefore reads as "at least 16 ms" and not as an exact band.
    let us = ns / 1_000;
    let step = 1 + us.ilog2() as usize;
    step.min(WAKE_LATENCY_BUCKETS - 1)
}

static WAKE_LAT_COUNT: AtomicU64 = AtomicU64::new(0);
static WAKE_LAT_TOTAL_NS: AtomicU64 = AtomicU64::new(0);
static WAKE_LAT_MAX_NS: AtomicU64 = AtomicU64::new(0);
/// Serviced by the CPU that published the wake: no IPI travelled, and the
/// waker handed over a CPU it was holding anyway.
static WAKE_LAT_SAME_CPU: AtomicU64 = AtomicU64::new(0);
/// Serviced by a different CPU from the one that published the wake.
static WAKE_LAT_CROSS_CPU: AtomicU64 = AtomicU64::new(0);
static WAKE_LAT_HIST: [AtomicU64; WAKE_LATENCY_BUCKETS] =
    [const { AtomicU64::new(0) }; WAKE_LATENCY_BUCKETS];

/// A claim has just taken `packed` off a slot: record how long that wake
/// waited. `0` means the slot was not sampled and this costs nothing.
///
/// A clock that went backwards over a migration (unsynchronised TSCs across
/// the two CPUs) is DROPPED rather than clamped to zero: a zero would be
/// counted in the "did not wait" bucket, which is the answer the whole probe
/// exists to establish or refute.
#[inline]
pub(crate) fn note_wake_serviced(packed: u64) {
    if packed == 0 {
        return;
    }
    let (publisher, published_ns) = unpack_wake_stamp(packed);
    let Some(now) = now_ns() else { return };
    let Some(waited) = now.checked_sub(published_ns) else {
        return;
    };
    let bucket = wake_latency_bucket(waited);
    WAKE_LAT_COUNT.fetch_add(1, Ordering::Relaxed);
    WAKE_LAT_TOTAL_NS.fetch_add(waited, Ordering::Relaxed);
    WAKE_LAT_HIST[bucket].fetch_add(1, Ordering::Relaxed);
    let me = crate::arch::cpu_id();
    if publisher == me {
        WAKE_LAT_SAME_CPU.fetch_add(1, Ordering::Relaxed);
    } else {
        WAKE_LAT_CROSS_CPU.fetch_add(1, Ordering::Relaxed);
    }
    WAKE_LAT_MAX_NS.fetch_max(waited, Ordering::Relaxed);
    let reason = entry_reason();
    WAKE_ENTRY_COUNT[reason].fetch_add(1, Ordering::Relaxed);
    WAKE_ENTRY_NS[reason].fetch_add(waited, Ordering::Relaxed);
    WAKE_ENTRY_HIST[reason][bucket].fetch_add(1, Ordering::Relaxed);
    // What such a wake waits is what the idle poll is there to save, so it
    // is what the poll's window is fitted to (see `fitted_poll_window`).
    if is_ipi_wake_out_of_halt(reason, publisher, me) {
        HALT_IPI_WAKE_HIST[bucket].fetch_add(1, Ordering::Relaxed);
        let seen = HALT_IPI_WAKES.fetch_add(1, Ordering::Relaxed) + 1;
        if seen % HALT_WAKE_COST_EVERY == 0 {
            refit_halt_wake_cost();
        }
    }
}

/// `(samples, total ns, worst ns, serviced on the waker's own CPU, serviced
/// across CPUs, histogram)` of the wake-to-run latency probe.
///
/// `samples` is one wake in [`WAKE_SAMPLE_PERIOD`], so it is not a wake count;
/// the mean and the shape are what it is for.
pub fn wake_latency_stats() -> (u64, u64, u64, u64, u64, [u64; WAKE_LATENCY_BUCKETS]) {
    let mut hist = [0u64; WAKE_LATENCY_BUCKETS];
    for (slot, counter) in hist.iter_mut().zip(WAKE_LAT_HIST.iter()) {
        *slot = counter.load(Ordering::Relaxed);
    }
    (
        WAKE_LAT_COUNT.load(Ordering::Relaxed),
        WAKE_LAT_TOTAL_NS.load(Ordering::Relaxed),
        WAKE_LAT_MAX_NS.load(Ordering::Relaxed),
        WAKE_LAT_SAME_CPU.load(Ordering::Relaxed),
        WAKE_LAT_CROSS_CPU.load(Ordering::Relaxed),
        hist,
    )
}

/// How a CPU came to be looking at its run queue, for the wake it then serves.
///
/// The latency histogram says a wake waits tens of microseconds; it cannot say
/// *what* the wake was waiting for, and the two candidates want opposite
/// fixes. Either the CPU was halted and the wake waited for an interrupt to
/// end the halt --- then the timer's arming floor and the IPI path are what to
/// attack --- or the CPU was busy and the wake waited for whatever it was
/// running to give the CPU up, which is the preemption side (`RUN_TO_PARITY`,
/// `BASE_SLICE_NS`). Attributing each serviced wake to the entry that
/// delivered the CPU separates them, and costs one relaxed store per entry.
///
/// Values, as published by [`note_entry_reason`]:
pub const WAKE_ENTRY_REASONS: usize = 7;
/// No entry point has published a reason on this CPU yet, or the claim came
/// from somewhere this crate does not instrument (a steal by a peer, the
/// collection's own maintenance). Not an error: a bucket that is supposed to
/// stay small, and says so if it does not.
pub const WAKE_ENTRY_UNKNOWN: u8 = 0;
/// The scan follows a task poll that has just returned. The wake waited for a
/// CPU that was *busy*, so what it waited for is the length of someone else's
/// turn --- a slice, or a poll that ran long.
pub const WAKE_ENTRY_AFTER_POLL: u8 = 1;
/// The scan follows the pre-halt recheck finding work: the CPU was on its way
/// into `hlt` and the wake caught it in the window. The halt protocol doing
/// exactly what it is for, and the cheapest way a wake can arrive.
pub const WAKE_ENTRY_SKIPPED_HALT: u8 = 2;
/// The scan follows `wait_for_interrupt` returning **with a reschedule
/// request pending for this CPU**: a kick was aimed here, so the wake path
/// did its job and the halt ended because of it.
///
/// The bit is the evidence, and it is sound in this direction: the empty
/// branch clears the request before the pre-halt recheck, and a request that
/// landed between the clear and the halt would have been seen by the recheck
/// and the CPU would not have halted. So a bit set on the far side of the halt
/// was raised while this CPU was in it -- and [`request_resched`] sets it
/// before sending to a sleeping target, unconditionally.
pub const WAKE_ENTRY_HALT_KICKED: u8 = 3;
/// The scan follows `wait_for_interrupt` returning with **no** request
/// pending: something other than a kick for this CPU ended the halt --- the
/// 250 Hz tick, a device interrupt, a kick raised with wake-up preemption
/// switched off (`WAKEPREEMPT=0` sends the IPI without the bit). The wake was
/// already waiting and nothing came to fetch it, so it waited for whatever
/// did arrive.
///
/// Telling this apart from a kicked halt exit is the whole reason the entries
/// were split: the aggregate band "64-256 us" has been labelled
/// "timer-serviced" by its shape alone since the probe was written, and this
/// counts it instead of inferring it.
pub const WAKE_ENTRY_HALT_TIMER: u8 = 5;
/// The scan follows entering the loop or coming back from a stack switch
/// (`sched_yield`, a weak-executor turn). Neither waiting for an interrupt nor
/// waiting out a slice, so it is kept apart from both rather than folded into
/// whichever looked closest.
pub const WAKE_ENTRY_RESUMED: u8 = 4;
/// The scan follows the idle poll finding work ([`halt_poll`]): the CPU had
/// run out of tasks and was polling its queue before halting, and the wake
/// came inside the window. No IPI, no halt and no interrupt exit.
pub const WAKE_ENTRY_HALT_POLLED: u8 = 6;

/// The last entry reason published by each CPU.
///
/// Per CPU and a plain relaxed store, for the reason every counter in this
/// file is: the write sits on the executor's loop, which runs on every poll,
/// and an RMW on a shared word there would cost more than the whole wake path
/// it is trying to describe (see [`WAKE_SEEN`]). A lost or stale value only
/// mis-attributes one sampled wake out of [`WAKE_SAMPLE_PERIOD`].
static ENTRY_REASON: [AtomicU8; MAX_CORE_NUM] =
    [const { AtomicU8::new(WAKE_ENTRY_UNKNOWN) }; MAX_CORE_NUM];

/// Publish how this CPU came to be about to look at its run queue.
///
/// Unconditional --- it does not test the probe's switch. The store is one
/// relaxed byte to a line this CPU owns, which is cheaper than the load that
/// would decide whether to do it, and keeping the value live means a report
/// taken after the probe is switched on is not blind for its first turn.
#[inline]
pub fn note_entry_reason(reason: u8) {
    let cpu = crate::arch::cpu_id() as usize;
    if cpu < MAX_CORE_NUM {
        ENTRY_REASON[cpu].store(reason, Ordering::Relaxed);
    }
}

/// This CPU's last published entry reason.
fn entry_reason() -> usize {
    let cpu = crate::arch::cpu_id() as usize;
    if cpu >= MAX_CORE_NUM {
        return WAKE_ENTRY_UNKNOWN as usize;
    }
    let reason = ENTRY_REASON[cpu].load(Ordering::Relaxed) as usize;
    // A value this crate did not publish reads as unknown rather than
    // indexing out of the counters: the stats array is sized by the constant
    // above, and a report must not be able to panic the kernel.
    if reason < WAKE_ENTRY_REASONS {
        reason
    } else {
        WAKE_ENTRY_UNKNOWN as usize
    }
}

static WAKE_ENTRY_COUNT: [AtomicU64; WAKE_ENTRY_REASONS] =
    [const { AtomicU64::new(0) }; WAKE_ENTRY_REASONS];
static WAKE_ENTRY_NS: [AtomicU64; WAKE_ENTRY_REASONS] =
    [const { AtomicU64::new(0) }; WAKE_ENTRY_REASONS];

/// Each entry's own latency histogram, same buckets as [`WAKE_LAT_HIST`].
///
/// A mean per entry was the first thing this probe reported and it was the
/// wrong statistic: with five samples in the top bucket out of 385, a handful
/// of 80 ms stalls moved an entry's mean by hundreds of microseconds and the
/// first reading of it said "wakes served after a poll take 1.7 ms", when most
/// of them take tens of microseconds and a few take tens of milliseconds.
/// Those are different claims with different fixes, so each entry carries its
/// shape and the report quotes bands from it. The mean stays, as a mean.
///
/// 5 x 16 counters is 640 bytes of `.bss` and the write replaces the one
/// `WAKE_LAT_HIST` already did -- the aggregate histogram is a sum of these
/// rows, so nothing is counted twice and the sampled path pays nothing new.
static WAKE_ENTRY_HIST: [[AtomicU64; WAKE_LATENCY_BUCKETS]; WAKE_ENTRY_REASONS] =
    [const { [const { AtomicU64::new(0) }; WAKE_LATENCY_BUCKETS] }; WAKE_ENTRY_REASONS];

/// `(samples, total ns, histogram)` per entry reason, indexed by the
/// `WAKE_ENTRY_*` constants.
///
/// The per-entry histogram is the point: a count says how often an entry
/// delivers a wake and a mean is dominated by whatever the longest stall of
/// the run was, so neither answers "are the slow wakes the ones that came out
/// of a halt?".
#[allow(clippy::type_complexity)]
pub fn wake_entry_stats() -> (
    [u64; WAKE_ENTRY_REASONS],
    [u64; WAKE_ENTRY_REASONS],
    [[u64; WAKE_LATENCY_BUCKETS]; WAKE_ENTRY_REASONS],
) {
    let mut counts = [0u64; WAKE_ENTRY_REASONS];
    let mut totals = [0u64; WAKE_ENTRY_REASONS];
    let mut hist = [[0u64; WAKE_LATENCY_BUCKETS]; WAKE_ENTRY_REASONS];
    for i in 0..WAKE_ENTRY_REASONS {
        counts[i] = WAKE_ENTRY_COUNT[i].load(Ordering::Relaxed);
        totals[i] = WAKE_ENTRY_NS[i].load(Ordering::Relaxed);
        for b in 0..WAKE_LATENCY_BUCKETS {
            hist[i][b] = WAKE_ENTRY_HIST[i][b].load(Ordering::Relaxed);
        }
    }
    (counts, totals, hist)
}

/// HAL-registered function that sends a wake IPI to a logical CPU.
static RESCHED_IPI_SENDER: AtomicUsize = AtomicUsize::new(0);

/// Reschedule IPIs actually put on the wire, which no counter reported.
///
/// `RESCHED_REQUESTED`/`TAKEN`/`SUPPRESSED` describe the *request*, and a
/// request is not a kick: `request_resched` sends one only for a sleeping
/// target or on the 0->1 transition for a busy one, and never to itself. So a
/// honoured ratio of 9% could mean either "most requests were raised where
/// nothing consumes them" or "most kicks never went out", and the two call for
/// opposite fixes. This separates them.
static RESCHED_IPIS_SENT: AtomicU64 = AtomicU64::new(0);

/// Reschedule IPIs actually sent since boot.
pub fn resched_ipis_sent() -> u64 {
    RESCHED_IPIS_SENT.load(Ordering::Relaxed)
}

/// Register the IPI sender used to kick halted CPUs on cross-CPU wakes.
pub fn set_resched_ipi_sender(f: fn(usize)) {
    RESCHED_IPI_SENDER.store(f as usize, Ordering::Release);
}

// ─── Idle poll before halting ──────────────────────────────────────────────
//
// A CPU that runs out of work polls its own run queue for a short window
// before it halts, as Linux's `cpuidle-haltpoll` does in a guest. A wake that
// lands in the window costs a store and a load: no reschedule IPI is sent to a
// polling CPU (see `POLLING_CPUS`), and there is no halt to come out of.
//
// It is for request/reply traffic between CPUs, where every message is a
// cross-CPU wake: a client writes to a server's FIFO and sleeps waiting for
// the reply, which comes back tens of microseconds later. Each of those wakes
// used to be an IPI into a halted CPU, and under QEMU that is the slow path:
// a two-process FIFO ping-pong cost 193 us asleep against 71 us with both
// sides spinning in user space.
//
// The price is the window itself, spent spinning whenever a CPU goes idle,
// and it is paid in full by every wait longer than the window, which then
// halts anyway. The window was measured where a wake out of a halt is dear,
// under an emulator. On real hardware it takes a few microseconds, and a
// machine that draws through a driver in another process waits 270 us for
// each answer: 100 us of spinning bought nothing there, on the client's CPU
// and on the driver's, for every request. That is a fan turning at 15 % of
// use.
//
// So the window is fitted to the machine (`fitted_poll_window`): no longer
// than twice what a wake from another CPU is measured to cost a halted one
// here, which is all a poll can save, and never longer than the window set.
// Under an emulator that is the whole window, as before, and so it is on a
// machine with one CPU, which has no such wakes to measure.
//
// `HALTPOLL=N` on the command line sets the longest window to N
// microseconds and `HALTPOLL=0` turns the poll off; `HALTFIT=0` has every
// machine poll the whole window, as before. So does `WAKELAT=0`: the cost is
// read from the wake-latency probe, and with the probe off nothing is.

/// Default idle poll window, in nanoseconds: the longest a CPU polls.
pub const HALT_POLL_DEFAULT_NS: u64 = 100_000;

/// The longest idle poll window in nanoseconds; 0 halts straight away.
///
/// Off in this crate's own tests: their executors share CPU 0's queue and
/// hand-off slot, and an executor spinning in the poll looks at them far more
/// often than one that halts. The poll's own tests turn it on.
static HALT_POLL_NS: AtomicU64 = AtomicU64::new(if cfg!(test) { 0 } else { HALT_POLL_DEFAULT_NS });

/// Whether the window is fitted to what a wake out of a halt costs
/// (`HALTFIT=0` turns it off).
///
/// Off in this crate's own tests, which are about a poll of the size they
/// ask for; the tests of the fit turn it on.
static HALT_POLL_FIT: AtomicBool = AtomicBool::new(!cfg!(test));

/// What a wake out of a halt costs on this machine, in nanoseconds: the top
/// of the band the median wake that had to interrupt a halted CPU waited in
/// ([`halt_wake_cost`]). 0 until enough of them have been measured.
static HALT_WAKE_COST_NS: AtomicU64 = AtomicU64::new(0);

/// The wakes that cost is read from ([`is_ipi_wake_out_of_halt`]): how many,
/// and how long they waited, in the bands of [`wake_latency_bucket`].
static HALT_IPI_WAKES: AtomicU64 = AtomicU64::new(0);
static HALT_IPI_WAKE_HIST: [AtomicU64; WAKE_LATENCY_BUCKETS] =
    [const { AtomicU64::new(0) }; WAKE_LATENCY_BUCKETS];

/// Whether a serviced wake is the kind the idle poll is there to save:
/// published by one CPU for another it found halted, so that an interrupt
/// had to travel and take that CPU out of its halt (`reason` is the entry
/// that delivered the CPU, `WAKE_ENTRY_HALT_KICKED` for that one).
///
/// A wake the halted CPU's own interrupt handler published is not: the
/// device or the timer would have interrupted it polling just the same, so
/// what that wake waited is only the way out of the halt, the cheaper half
/// (8-16 us against 64-128 us under an emulator). It is also the only kind
/// a machine with one CPU has, which therefore keeps the window set. Pure.
pub(crate) fn is_ipi_wake_out_of_halt(reason: usize, publisher: u8, servicer: u8) -> bool {
    reason == WAKE_ENTRY_HALT_KICKED as usize && publisher != servicer
}

/// How many measured wakes out of a halt make a cost worth fitting to. The
/// probe samples one wake in [`WAKE_SAMPLE_PERIOD`], so this is the first
/// thousand such wakes of a boot; until then the whole window stands.
const HALT_WAKE_COST_SAMPLES: u64 = 64;

/// The cost is worked out again every this many samples: sixteen loads, on
/// a path that is itself one wake in sixteen.
const HALT_WAKE_COST_EVERY: u64 = 32;

/// How many times what a wake out of a halt costs a CPU polls for. The cost
/// is the top of the median's band, so half the wakes wait longer; and the
/// wait is not all a halt costs, there is the tick stretched on the way in
/// and put back on the way out. Under an emulator (64-128 us a wake) twice
/// keeps the whole 100 us window, as measured there.
const HALT_POLL_PER_WAKE_COST: u64 = 2;

/// What a wake out of a halt costs, from the histogram of the wakes another
/// CPU had to interrupt a halted one for ([`is_ipi_wake_out_of_halt`]): the
/// top of the band the median fell in, in nanoseconds. `None` with too few
/// to say.
///
/// The median, not the mean: a handful of wakes that waited out something
/// else (a CPU inside a long interrupt, a guest descheduled by its host)
/// would otherwise set the window for all the rest. Pure.
pub(crate) fn halt_wake_cost(hist: &[u64; WAKE_LATENCY_BUCKETS]) -> Option<u64> {
    let n: u64 = hist.iter().sum();
    if n < HALT_WAKE_COST_SAMPLES {
        return None;
    }
    let mut seen = 0u64;
    for (bucket, count) in hist.iter().enumerate() {
        seen += count;
        if seen * 2 >= n {
            // Bucket `i` is `[2^(i-1), 2^i)` microseconds, and 0 is under one.
            return Some((1u64 << bucket) * 1_000);
        }
    }
    None
}

/// The idle poll window of a machine where a wake out of a halt costs
/// `cost_ns` (0: not known yet), with `cap` the window set.
///
/// A poll can save a wake what the halt would have cost it and no more, so
/// polling much longer than that is spinning for nothing; and with the cost
/// unknown the window set stands, as it always did. Never longer than `cap`:
/// no wait spins longer than it did with one window for every machine. Pure.
pub(crate) fn fitted_poll_window(cap: u64, cost_ns: u64) -> u64 {
    if cost_ns == 0 {
        return cap;
    }
    cap.min(cost_ns.saturating_mul(HALT_POLL_PER_WAKE_COST))
}

/// Work out again what a wake out of a halt costs here.
fn refit_halt_wake_cost() {
    let mut hist = [0u64; WAKE_LATENCY_BUCKETS];
    for (slot, counter) in hist.iter_mut().zip(HALT_IPI_WAKE_HIST.iter()) {
        *slot = counter.load(Ordering::Relaxed);
    }
    if let Some(cost) = halt_wake_cost(&hist) {
        HALT_WAKE_COST_NS.store(cost, Ordering::Relaxed);
    }
}

/// The window a CPU that goes idle now polls for.
/// What waking a halted CPU costs on this machine, as last fitted from the
/// wake-latency probe (ns; 0 = not measured yet).
#[inline]
pub(crate) fn halt_wake_cost_ns() -> u64 {
    HALT_WAKE_COST_NS.load(Ordering::Relaxed)
}

/// The idle poll window in use, ns (0: no poll).
pub(crate) fn poll_window_ns() -> u64 {
    poll_window_now()
}

fn poll_window_now() -> u64 {
    let cap = HALT_POLL_NS.load(Ordering::Relaxed);
    if cap == 0 || !HALT_POLL_FIT.load(Ordering::Relaxed) {
        return cap;
    }
    fitted_poll_window(cap, HALT_WAKE_COST_NS.load(Ordering::Relaxed))
}

/// CPUs inside the idle poll (bit i = CPU i). A waker that sees the bit sends
/// no IPI: the poller is looking at its queue anyway.
static POLLING_CPUS: AtomicU64 = AtomicU64::new(0);

/// Idle polls that found work, and idle polls that ran out and halted.
static HALT_POLL_HITS: AtomicU64 = AtomicU64::new(0);
static HALT_POLL_MISSES: AtomicU64 = AtomicU64::new(0);
/// The nanoseconds the polls that ran out spent spinning.
static HALT_POLL_SPUN_NS: AtomicU64 = AtomicU64::new(0);

/// Set the longest idle poll window; 0 turns the poll off.
pub fn set_halt_poll_ns(ns: u64) {
    HALT_POLL_NS.store(ns, Ordering::Relaxed);
}

/// Fit the idle poll to the machine (the default), or have it poll the
/// whole window whatever a wake out of a halt costs here.
pub fn set_halt_poll_fit(on: bool) {
    HALT_POLL_FIT.store(on, Ordering::Relaxed);
}

/// `(window ns, polls that found work, polls that halted)` for `/proc/perf`.
pub fn halt_poll_stats() -> (u64, u64, u64) {
    (
        HALT_POLL_NS.load(Ordering::Relaxed),
        HALT_POLL_HITS.load(Ordering::Relaxed),
        HALT_POLL_MISSES.load(Ordering::Relaxed),
    )
}

/// `(fitted, window in use ns, what a wake out of a halt costs ns or 0 while
/// unknown, ns spun by polls that ran out)` for `/proc/perf`: what the
/// window was fitted to and what the poll still costs.
pub fn halt_poll_fit_stats() -> (bool, u64, u64, u64) {
    (
        HALT_POLL_FIT.load(Ordering::Relaxed),
        poll_window_now(),
        HALT_WAKE_COST_NS.load(Ordering::Relaxed),
        HALT_POLL_SPUN_NS.load(Ordering::Relaxed),
    )
}

/// Whether `cpu` is in the idle poll.
#[inline]
fn cpu_polling(cpu: usize) -> bool {
    cpu < MAX_CORE_NUM && POLLING_CPUS.load(Ordering::SeqCst) & (1 << cpu) != 0
}

/// Whether the CPU this runs on is in the idle poll: for a profiler that
/// must not count the poll's spinning as work.
pub fn current_cpu_halt_polling() -> bool {
    cpu_polling(crate::arch::cpu_id() as usize)
}

/// How many looks at the queue [`halt_poll`] takes between clock reads.
const HALT_POLL_CLOCK_EVERY: u32 = 64;
/// How many turns of [`halt_poll`]'s loop pass between looks at the queue.
const HALT_POLL_LOOK_EVERY: u32 = 16;

/// Poll `ready` for up to the idle poll window. True when it said yes (or a
/// reschedule request for this CPU came in), and the caller goes back to its
/// queue instead of halting. False when the window ran out, or `stop` said
/// there is other work to do first -- the idle callback's.
///
/// It runs before the idle callback, not after: the callback is what gets a
/// CPU ready to halt (it stretches the scheduler tick, which is a timer write
/// on the way in and another on the way out), and a wake caught in the poll
/// needs none of that.
///
/// The bit is published before the first look and cleared after the last,
/// both SeqCst, against the waker's notify-then-load: a waker that saw the
/// bit and sent nothing had published its wake before its load, so either a
/// look inside the window sees it, or it is ordered before the clear and the
/// caller's pre-halt recheck sees it.
pub(crate) fn halt_poll(cpu: usize, ready: impl Fn() -> bool, stop: impl Fn() -> bool) -> bool {
    let window = poll_window_now();
    if window == 0 || cpu >= MAX_CORE_NUM {
        return false;
    }
    // `SCHED=eclipse` idle rule: halt at once when this CPU learned that its
    // polls do not pay; the kick wakes it.
    if !crate::eclipse_rules::idle_poll_now(cpu) {
        return false;
    }
    let Some(start) = now_ns() else {
        return false;
    };
    // Interrupts open for the window, as the halt it stands in for has them:
    // a device interrupt that lands while this CPU polls is the very wake it
    // is polling for. The executor loop reaches here with them masked more
    // often than not, and then every interrupt-driven wake waited out the
    // whole window. Put back before returning.
    let _interrupts = crate::InterruptGuard::new(true);
    let bit = 1u64 << cpu;
    POLLING_CPUS.fetch_or(bit, Ordering::SeqCst);
    let mut found = ready();
    let mut spins = 0u32;
    let mut last = start;
    while !found {
        // Something else asked this CPU to look (an IRQ-raised wake, a
        // preemption request): stop polling and let the loop take it.
        if NEED_RESCHED.load(Ordering::Relaxed) & bit != 0 || rescue_kick_pending(cpu) {
            found = true;
            break;
        }
        if stop() {
            break;
        }
        // The clock only every `HALT_POLL_CLOCK_EVERY` looks: it is the
        // costliest thing in the loop (a barrier and a counter read on
        // aarch64, a trapped CSR under some hypervisors on riscv), and the
        // window does not need nanosecond edges.
        spins += 1;
        if spins % HALT_POLL_CLOCK_EVERY == 0 {
            match now_ns() {
                Some(now) => {
                    last = now;
                    if now.wrapping_sub(start) >= window {
                        break;
                    }
                }
                None => break,
            }
        }
        core::hint::spin_loop();
        // The queue itself only every `HALT_POLL_LOOK_EVERY` turns: a look
        // takes the queue's lock, and a CPU taking it back to back holds it
        // most of the time, against every peer that comes to take a task off
        // this queue (one pinned elsewhere, which this CPU may not run) and
        // gives up on a lock it finds held. A wake for this CPU is seen
        // sooner anyway, by the request bit above.
        if spins % HALT_POLL_LOOK_EVERY == 0 {
            found = ready();
        }
    }
    POLLING_CPUS.fetch_and(!bit, Ordering::SeqCst);
    crate::eclipse_rules::note_idle_outcome(cpu, found);
    if found {
        HALT_POLL_HITS.fetch_add(1, Ordering::Relaxed);
    } else {
        HALT_POLL_MISSES.fetch_add(1, Ordering::Relaxed);
        // Spun for nothing, as far as the last clock read knows.
        HALT_POLL_SPUN_NS.fetch_add(last.wrapping_sub(start), Ordering::Relaxed);
    }
    found
}

/// Executor-side: publish/clear this CPU's "about to halt" flag. SeqCst so the
/// flag RMW orders against the subsequent queue recheck (see `Executor::run`).
pub(crate) fn set_cpu_sleeping(cpu: usize, sleeping: bool) {
    if cpu >= MAX_CORE_NUM {
        return;
    }
    if sleeping {
        SLEEPING_CPUS.fetch_or(1 << cpu, Ordering::SeqCst);
    } else {
        SLEEPING_CPUS.fetch_and(!(1 << cpu), Ordering::SeqCst);
    }
}

#[inline]
fn send_resched_ipi(owner: usize) {
    // Judged before the jump (`lock::fn_slot`): this is called from the waker
    // path on every cross-CPU wake, and the word it jumps to is one a smash can
    // reach exactly like the rest of the kernel's hook slots.
    let Some(f) = lock::fn_slot::live_fn(RESCHED_IPI_SENDER.load(Ordering::Acquire)) else {
        return;
    };
    let f: fn(usize) = unsafe { core::mem::transmute(f) };
    RESCHED_IPIS_SENT.fetch_add(1, Ordering::Relaxed);
    f(owner);
}

/// Waker-side: kick `owner` with the wake IPI if it is (about to be) halted.
///
/// The plain delivery kick, with no preemption request attached: used for a
/// wake whose task is already checked out to an executor, where there is
/// nothing to preempt for but the wake still has to reach a halted owner.
/// The caller must have already published the wake (SeqCst) — see the pairing
/// argument in `WakerRef::wake_by_ref`.
#[inline]
pub(crate) fn maybe_send_resched_ipi(owner: u8) {
    let owner = owner as usize;
    // A task just became runnable on `owner`, whether or not it is halted:
    // mark it worth probing (see [`STEALABLE`]).
    note_stealable(owner);
    if owner >= MAX_CORE_NUM || SLEEPING_CPUS.load(Ordering::SeqCst) & (1 << owner) == 0 {
        return;
    }
    send_resched_ipi(owner);
}

/// Waker-side: a task just became runnable on `owner`. Make that CPU look at
/// its run queue *soon* instead of at the end of the running thread's timeslice.
///
/// Two cases, both handled here:
///
///  * **`owner` is halted** — kick it with the wake IPI so it leaves `hlt`
///    (previous behaviour, preserved unconditionally: a CPU can enter the halt
///    window after an earlier request already set its bit).
///  * **`owner` is busy running another task** — publish a reschedule request
///    and, on the 0→1 transition only, send the IPI so the CPU takes a trap
///    promptly. `handle_user_trap` then sees [`take_need_resched`] and yields,
///    handing the CPU to the woken task. Coalescing on the transition keeps a
///    burst of wakes (a 64-entry socket queue draining, N threads released from
///    one futex) at one IPI instead of N.
///
/// Sending to *ourselves* is pointless — we are already executing on this CPU
/// and will reach the trap path without an interrupt — so the self-IPI is
/// skipped, but the flag is still published: a wake raised from IRQ context on
/// the CPU that is running the hog is exactly the case that must preempt.
pub(crate) fn request_resched(owner: u8) {
    let owner = owner as usize;
    if owner >= MAX_CORE_NUM {
        return;
    }
    let bit = 1u64 << owner;
    // Same as the plain kick: something is runnable on this CPU now.
    note_stealable(owner);
    let here = crate::arch::cpu_id() as usize;
    if sync_wake_is_quiet(
        owner,
        here,
        SYNC_WAKE_DEPTH[owner].load(Ordering::Relaxed),
        crate::rt_rank::ranked_live(),
    ) {
        // The waker is about to block (`wake_sync`): it runs on this CPU, so
        // nothing has to be woken from a halt, and the hand-off hint has the
        // task polled next.
        SYNC_WAKES_QUIET.fetch_add(1, Ordering::Relaxed);
        return;
    }
    if !WAKEUP_PREEMPT.load(Ordering::Relaxed) {
        // Disabled: fall back to the pre-change behaviour — kick a CPU that is
        // halted so it leaves `hlt`, and leave a busy one to finish its slice.
        if SLEEPING_CPUS.load(Ordering::SeqCst) & bit != 0 {
            send_resched_ipi(owner);
        }
        return;
    }
    // The halt protocol is carried by the caller's `notify` (a SeqCst RMW) and
    // this SeqCst load of the sleeping mask: a wake that does not observe the
    // target as sleeping is guaranteed to be observed by that target's
    // pre-halt `has_ready()` recheck. `NEED_RESCHED` is a pure optimisation
    // hint layered on top, so its ordering does not enter that argument.
    let sleeping = SLEEPING_CPUS.load(Ordering::SeqCst) & bit != 0;
    // Coalesce atomically with the target's clear: a separate load/return can
    // suppress this request after the target already consumed the previous one.
    let already_pending = NEED_RESCHED.fetch_or(bit, Ordering::SeqCst) & bit != 0;
    if !already_pending {
        RESCHED_REQUESTED.fetch_add(1, Ordering::Relaxed);
    } else if !sleeping && owner != crate::arch::cpu_id() as usize {
        RESCHED_SUPPRESSED.fetch_add(1, Ordering::Relaxed);
    }
    // A CPU in the idle poll is looking at its queue already: an IPI would
    // only interrupt the look. Its pre-halt recheck covers the race with the
    // end of the poll (see `halt_poll`).
    if !sleeping && cpu_polling(owner) {
        return;
    }
    if sleeping || (!already_pending && owner != crate::arch::cpu_id() as usize) {
        send_resched_ipi(owner);
    }
}

/// Idle CPUs a [`kick_idle_for_set_aside`] IPI is already on its way to, so a
/// busy CPU switching tasks does not send the same halted peer one IPI per
/// switch before it has even woken. Cleared by the target on its way out of
/// the halt ([`note_idle_kick_served`]).
static IDLE_KICK_PENDING: AtomicU64 = AtomicU64::new(0);
/// Backlog kicks sent (see [`kick_idle_for_set_aside`]).
static IDLE_BACKLOG_KICKS: AtomicU64 = AtomicU64::new(0);

/// `(backlog kicks sent)` for `/proc/perf`.
pub fn idle_backlog_kick_stats() -> u64 {
    IDLE_BACKLOG_KICKS.load(Ordering::Relaxed)
}

/// Which halted peer to send a backlog kick to, or `None`: the nearest one
/// after `cpu` (wrapping) among `idle`, so the busy CPUs of a machine do not
/// all pick the same lowest-numbered idle one.
pub(crate) fn pick_backlog_kick_target(idle: u64, cpu: usize, online: usize) -> Option<usize> {
    let online = online.clamp(1, MAX_CORE_NUM);
    (1..online)
        .map(|d| (cpu + d) % online)
        .find(|&t| idle & (1u64 << t) != 0)
}

/// This CPU just set a still-runnable task aside to run a different one, while
/// a peer that may run the set-aside task is halted. Wake that peer so it
/// steals it now.
///
/// Without this, nothing told it. A preempted task goes back to its *owner's*
/// queue, the owner is usually busy, and the halted peers only look again at
/// their own next interrupt. A task stolen once keeps its owner, so the queue
/// that holds the backlog is in general NOT this CPU's: four CPU-bound threads
/// created on CPU 0 and spread by stealing still all live on CPU 0's queue,
/// and two of them shared CPU 1 for 12 ms while CPU 3 sat halted. Measuring
/// this CPU's own queue (the first version of this kick) therefore never saw
/// the backlog. The set-aside task is the backlog, wherever it is queued.
///
/// Firing only when a *different* task was picked is what keeps it cheap: a
/// lone thread in a `sched_yield` loop is set aside and picked straight back,
/// and costs nothing. `owner` is the CPU whose queue holds the task, the one
/// the thief's scan must probe (see [`STEALABLE`]).
pub(crate) fn kick_idle_for_set_aside(mask: u64, owner: usize) {
    let cpu = crate::arch::cpu_id() as usize;
    if cpu >= MAX_CORE_NUM || !WAKEUP_PREEMPT.load(Ordering::Relaxed) {
        return;
    }
    // A CPU in the idle poll is as idle as a halted one, but it is looking
    // only at its own queue: unless it is told, it polls past this backlog
    // and halts with nobody left to kick it -- a set-aside task then waited
    // for the next tick. It is told with its reschedule bit, which ends the
    // poll and sends it through the steal scan, instead of an IPI.
    let polling = POLLING_CPUS.load(Ordering::SeqCst);
    let idle = (SLEEPING_CPUS.load(Ordering::Relaxed) | polling)
        & executor_ready_mask()
        & mask
        & !(1u64 << cpu)
        & !IDLE_KICK_PENDING.load(Ordering::Relaxed);
    if idle == 0 {
        return;
    }
    let Some(target) = pick_backlog_kick_target(idle, cpu, num_online_cpus()) else {
        return;
    };
    let bit = 1u64 << target;
    if polling & bit != 0 && SLEEPING_CPUS.load(Ordering::SeqCst) & bit == 0 {
        note_stealable(owner);
        IDLE_BACKLOG_KICKS.fetch_add(1, Ordering::Relaxed);
        NEED_RESCHED.fetch_or(bit, Ordering::SeqCst);
        // It may have given up the poll since: its pre-halt recheck sees
        // the bit (see `Executor::run`), unless it is past it and halted, in
        // which case this load sees it sleeping.
        if SLEEPING_CPUS.load(Ordering::SeqCst) & bit != 0 {
            send_resched_ipi(target);
        }
        return;
    }
    if IDLE_KICK_PENDING.fetch_or(bit, Ordering::AcqRel) & bit != 0 {
        return;
    }
    note_stealable(owner);
    IDLE_BACKLOG_KICKS.fetch_add(1, Ordering::Relaxed);
    send_resched_ipi(target);
}

/// This CPU left the halt: any backlog kick aimed at it has been delivered
/// (or overtaken by another interrupt, which is as good).
#[inline]
pub(crate) fn note_idle_kick_served(cpu: usize) {
    if cpu >= MAX_CORE_NUM {
        return;
    }
    let bit = 1u64 << cpu;
    if IDLE_KICK_PENDING.load(Ordering::Relaxed) & bit != 0 {
        IDLE_KICK_PENDING.fetch_and(!bit, Ordering::AcqRel);
    }
}

/// The CPUs that could actually pick up a task whose affinity is `mask`:
/// allowed by the mask **and** inside their executor loop.
///
/// Affinity and executor-readiness are two different sets and the difference is
/// reachable, not theoretical. `sched_setaffinity` validates a mask against
/// `cpu_online_mask` — the CPUs that reached `secondary_init` — but a CPU is
/// only a scheduler destination once it enters [`run_until_idle`], which is
/// several megabytes of runtime construction later. So a thread can be legally
/// pinned to a CPU that is online and not yet a place a task can be handed to.
pub(crate) fn reachable_affinity_cpus(mask: u64, ready: u64) -> u64 {
    mask & ready
}

/// Which CPU to kick so a task that cannot run on `skip` gets looked at, or
/// `None` when no reachable CPU is allowed to run it.
///
/// Pure, so the choice can be tested: on the host `cpu_id()` is hardwired to 0
/// and `EXECUTOR_READY`/`SLEEPING_CPUS` are globals, so the only way to ask
/// "who would you kick on a four-CPU machine?" is to pass the machine in.
///
/// Two rules, in order:
///
///  * **Only a CPU that is in its executor loop.** This is what the choice used
///    to be missing, and [`EXECUTOR_READY`]'s own doc comment names affinity as
///    one of its three consumers. Without it the kick goes to the lowest
///    *allowed* CPU whatever its state, so a task pinned to `{1, 3}` with only
///    CPU 3 running its executor kicked CPU 1 — which is not looking at any run
///    queue — and CPU 3, the one CPU that could have run the task, was never
///    told. The task then waited for CPU 3's next timer tick or for it to go
///    idle and steal, which is exactly the wake latency this whole path exists
///    to remove.
///  * **A sleeping CPU first.** It answers in IPI time and costs nothing to
///    wake, where a busy one has to reach a trap first.
///
/// `None` is a real answer, not a failure: the allowed CPUs are not in their
/// executor loops yet, so there is nobody to tell. Each of them runs
/// `take_task` as soon as it gets there and finds the task waiting.
///
/// When `loads` is `None`, ties break to the lowest CPU id (historical
/// behaviour). When provided, the least-loaded candidate wins (still preferring
/// a sleeping CPU), with lowest id as the tie-break — so equal loads keep the
/// old answer and tests that do not pass loads stay stable.
pub(crate) fn pick_affinity_kick_target(
    mask: u64,
    skip: usize,
    ready: u64,
    sleeping: u64,
) -> Option<u8> {
    pick_affinity_kick_target_by(mask, skip, ready, sleeping, None::<fn(usize) -> usize>)
}

/// Same as [`pick_affinity_kick_target`], optionally ranking by per-CPU load.
///
/// The loads arrive through a closure rather than an array on purpose. The
/// production caller is [`kick_for_affinity`], which runs on an executor's
/// coroutine stack -- from inside the generator, under the collection lock,
/// interrupts off -- and a `[usize; MAX_CORE_NUM]` built there is 512 bytes of
/// stack frame initialised on exactly the kind of stack whose frames the
/// `[null-exec]` hunt spent six captures on. The steal scan already had to
/// retire its own 1 KiB stack array for that reason (see `STEAL_CANDIDATES`);
/// there is no need to reintroduce the shape here when the only thing the
/// picker wants is one number per candidate, asked for as it goes.
///
/// The closure is called at most once per candidate CPU, in ascending id
/// order, and only for CPUs the mask and `ready` both allow -- so the
/// production one does not `try_lock` a runtime it was never going to rank.
pub(crate) fn pick_affinity_kick_target_by(
    mask: u64,
    skip: usize,
    ready: u64,
    sleeping: u64,
    mut load_of: Option<impl FnMut(usize) -> usize>,
) -> Option<u8> {
    let mask = if skip < MAX_CORE_NUM {
        mask & !(1u64 << skip)
    } else {
        mask
    };
    let candidates = reachable_affinity_cpus(mask, ready);
    if candidates == 0 {
        return None;
    }
    let Some(load_of) = load_of.as_mut() else {
        // No load information: a sleeping candidate first, else the lowest id
        // (the historical answer, and what the tests without loads pin).
        let s = sleeping & candidates;
        let set = if s != 0 { s } else { candidates };
        return Some(set.trailing_zeros() as u8);
    };
    // One ascending pass over the candidates, keeping the best sleeping and
    // the best busy one as we go: sleeping still wins outright, least load
    // decides within each group, and the strict `<` leaves the lowest id
    // standing on a tie.
    let mut best_sleeping: Option<(usize, u8)> = None;
    let mut best_busy: Option<(usize, u8)> = None;
    let mut bits = candidates;
    while bits != 0 {
        let cpu = bits.trailing_zeros() as usize;
        bits &= bits - 1;
        let load = load_of(cpu);
        let best = if sleeping & (1u64 << cpu) != 0 {
            &mut best_sleeping
        } else {
            &mut best_busy
        };
        if best.is_none_or(|(best_load, _)| load < best_load) {
            *best = Some((load, cpu as u8));
        }
    }
    best_sleeping.or(best_busy).map(|(_, cpu)| cpu)
}

/// [`pick_affinity_kick_target_by`] with the loads in an array, for the tests
/// that describe a machine by writing one down.
#[cfg(test)]
pub(crate) fn pick_affinity_kick_target_with_loads(
    mask: u64,
    skip: usize,
    ready: u64,
    sleeping: u64,
    loads: Option<&[usize; MAX_CORE_NUM]>,
) -> Option<u8> {
    pick_affinity_kick_target_by(
        mask,
        skip,
        ready,
        sleeping,
        loads.map(|l| move |cpu| l[cpu]),
    )
}

/// Don't build `chosen`'s runtime from the spawner when that CPU has not
/// entered [`run_until_idle`].
///
/// `Executor::new` poisons ~2.6 MiB and `spawn_task` holds interrupts off the
/// whole time. Parking on a CPU that is already in its executor loop leaves
/// the task where a generator can see it: if the mask forbids that CPU, the
/// generator skips and kicks, and the cold CPU steals the task once it
/// arrives. When nobody is ready yet, `chosen` is kept — there is nowhere
/// else to put the task.
pub(crate) fn park_cpu_if_cold(chosen: usize, ready: u64) -> usize {
    if chosen < MAX_CORE_NUM && ready & (1u64 << chosen) != 0 {
        return chosen;
    }
    if ready != 0 {
        return ready.trailing_zeros() as usize;
    }
    chosen
}

/// Where a task whose affinity is `mask` should be born, or `None` when the
/// mask names no CPU at all.
///
/// Prefer a CPU that is already in its executor loop; failing that, take the
/// lowest CPU the mask *allows*, even though it is not ready yet.
///
/// The second half is the part that used to be missing: placement fell back to
/// **CPU 0** when no allowed CPU was executor-ready, and CPU 0 is in general a
/// CPU the mask forbids. [`park_cpu_if_cold`] still uses a live CPU as the
/// queue that *holds* the task in that window — without `force`-building the
/// cold runtime under interrupts-off — and the cold CPU steals on entry.
pub(crate) fn affinity_home(mask: u64, ready: u64) -> Option<usize> {
    let reachable = reachable_affinity_cpus(mask, ready);
    if reachable != 0 {
        return Some(reachable.trailing_zeros() as usize);
    }
    if mask != 0 {
        return Some(mask.trailing_zeros() as usize);
    }
    None
}

/// Waker-forwarding: a notified task cannot run on `skip` (affinity), so make
/// one of its ALLOWED CPUs look for it. Sleeping CPUs first — they answer in
/// IPI time and cost nothing to wake — else the least-loaded allowed (tie-break
/// lowest id), whose `request_resched` publication coalesces with any
/// outstanding request.
pub(crate) fn kick_for_affinity(mask: u64, skip: usize) {
    let ready = executor_ready_mask();
    let sleeping = SLEEPING_CPUS.load(Ordering::SeqCst);
    // Each candidate's load is read as the picker reaches it (ascending id),
    // so there is no scratch array on this stack and no runtime is `try_lock`ed
    // for a CPU the masks had already ruled out. A momentarily locked runtime
    // is by definition in use, so it sorts behind every CPU whose load we
    // could read -- the same stand-in the old array used for that case.
    let target = pick_affinity_kick_target_by(
        mask,
        skip,
        ready,
        sleeping,
        Some(|cpu: usize| {
            GLOBAL_RUNTIME
                .try_lock_cpu(cpu)
                .and_then(|rt| rt.placement_load())
                .unwrap_or(usize::MAX / 2)
        }),
    );
    let Some(target) = target else {
        return;
    };
    // Before the kick, so the pass the kick causes sees the request.
    note_rescue_kick(target as usize);
    request_resched(target);
}

/// Kernel-side: a thread's affinity mask was just narrowed or moved.
///
/// Without this the change is only noticed when the owning CPU's generator
/// next refuses the task — up to a tick later if that CPU is halted (its
/// pre-halt `has_ready` filters the task out, so it halts past it). Kick a
/// CPU the new mask allows now; its next idle pass finds the task by
/// `ready_num_for` and steals it. The current CPU is skipped: if the mask
/// still allows it, nothing has to move.
///
/// Interrupts off around the `try_lock` walk, as `spawn_task` does: a timer
/// IRQ landing while a peer's runtime guard is held is harmless, but a
/// `sched_yield` from that IRQ would spin on *this* CPU's runtime, and the
/// walk must never hold it. Skipping `self` keeps that true; the IRQ-off is
/// belt and braces.
pub fn affinity_changed(mask: u64) {
    if mask == 0 {
        return;
    }
    super::run_with_intr_saved_off! {
        kick_for_affinity(mask, crate::arch::cpu_id() as usize)
    }
}

/// Trap-path side: consume this CPU's pending wake-up preemption request.
///
/// Returns `true` exactly once per request, to the caller that should yield.
pub fn take_need_resched() -> bool {
    let cpu = crate::arch::cpu_id() as usize;
    if cpu >= MAX_CORE_NUM {
        return false;
    }
    let bit = 1u64 << cpu;
    // Relaxed pre-check: the flag is clear on the overwhelming majority of
    // traps, and this runs on every user trap (timer tick, IPI, syscall-free
    // interrupt). Only pay for the RMW when there is something to take.
    if NEED_RESCHED.load(Ordering::Relaxed) & bit == 0 {
        return false;
    }
    let taken = NEED_RESCHED.fetch_and(!bit, Ordering::AcqRel) & bit != 0;
    if taken {
        RESCHED_TAKEN.fetch_add(1, Ordering::Relaxed);
        crate::rt_rank::clear_woken(cpu);
    }
    taken
}

/// Trap-path side: is a wake-up preemption request pending for this CPU?
///
/// A plain relaxed load, with none of [`take_need_resched`]'s RMW: the trap
/// path needs to know *that* a request exists before it asks the running
/// thread whether it may be preempted yet (EEVDF's RUN_TO_PARITY, see
/// `Thread::sched_may_preempt_on_wake`). Taking the request and then declining
/// to yield would drop it, and the woken task would wait out the whole
/// remaining slice -- which is what the request exists to prevent. So the
/// order is peek, ask the thread, and only then take.
pub fn need_resched_pending() -> bool {
    let cpu = crate::arch::cpu_id() as usize;
    if cpu >= MAX_CORE_NUM {
        return false;
    }
    NEED_RESCHED.load(Ordering::Relaxed) & (1u64 << cpu) != 0
}

/// Whether a reschedule request is pending for `cpu`, without consuming it.
///
/// For the entry attribution at the halt exit (see
/// [`WAKE_ENTRY_HALT_KICKED`]): a plain relaxed load, and emphatically not a
/// take --- the request still belongs to whoever raised it, and the scan that
/// follows is what satisfies it.
pub(crate) fn resched_pending_for(cpu: usize) -> bool {
    if cpu >= MAX_CORE_NUM {
        return false;
    }
    NEED_RESCHED.load(Ordering::SeqCst) & (1u64 << cpu) != 0
}

/// Executor-side: drop any pending request for this CPU.
///
/// Called on every pass of the executor loop, before the run queue is scanned,
/// and again when that scan comes up empty. The request means "look at your run
/// queue soon"; an executor about to do exactly that has satisfied it, so the
/// bit has no reason to outlive the scan.
///
/// It matters which side of the scan this is on. The wake publishes its task
/// (a SeqCst RMW on the waker page) *before* it publishes the request, so a bit
/// we observe set here is a task our scan is guaranteed to see, and a wake that
/// lands after the clear finds the bit at 0 and sends a fresh IPI. Clearing
/// *after* the scan would have neither property.
///
/// Leaving it set is what the trap path does deliberately inside the
/// RUN_TO_PARITY floor, where the request is still owed to a user thread that
/// may not be preempted yet. Everywhere else a bit nobody consumes is a latch:
/// `request_resched` takes its already-pending early return for every later
/// wake to this CPU, so no IPI is sent and each wake waits for the next
/// interrupt — the 4 ms tick, for a CPU that is not in user mode. The honoured
/// ratio measured 34-51%, and the comment on [`RESCHED_REQUESTED`] named the
/// cause before it was looked for: requests raised on CPUs the trap path never
/// reaches.
#[inline]
pub(crate) fn clear_need_resched(cpu: usize) {
    if cpu >= MAX_CORE_NUM {
        return;
    }
    let bit = 1u64 << cpu;
    // Relaxed pre-check: this runs on every pass of the idle loop (hundreds of
    // times a second per idle CPU) and the bit is almost always already clear.
    // An unconditional RMW would bounce this cacheline between every idle core.
    if NEED_RESCHED.load(Ordering::Relaxed) & bit != 0 {
        NEED_RESCHED.fetch_and(!bit, Ordering::Relaxed);
    }
    // And the rank of what was woken here, for the same reason: the scan
    // about to run orders it. Kept, a real-time task woken onto an idle CPU
    // and run from this scan left its rank behind, and the next request
    // there -- any fair wake -- was read as that rank's: a `SCHED_FIFO` 10
    // thread was preempted by the wake of a `SCHED_OTHER` one, because a
    // `SCHED_FIFO` 90 one had been woken there long before. Every wake
    // publishes its task before its rank (`waker_page`), so a rank cleared
    // here is one of a task this scan sees.
    crate::rt_rank::clear_woken(cpu);
}

pub struct ExecutorRuntime {
    // runtime only run on this cpu
    cpu_id: u8,

    // 只会在一个 core 上运行，不需要考虑同步问题
    task_collection: Arc<TaskCollection>,

    // 通过 force_switch_future 会将 strong_executor 降级为 weak_executor
    strong_executor: Arc<Pin<Box<Executor>>>,

    // 该 executor 在执行完一次后就会被 drop
    weak_executors: Vec<Option<Arc<Pin<Box<Executor>>>>>,

    // 当前正在执行的 executor
    current_executor: Option<Arc<Pin<Box<Executor>>>>,

    // runtime context, WARN: riscv and x86_64 use different struct
    #[cfg(target_arch = "x86_64")]
    context: Context,
    #[cfg(any(target_arch = "riscv64", target_arch = "aarch64"))]
    context: core::cell::UnsafeCell<Context>,
}

impl ExecutorRuntime {
    pub fn new(cpu_id: u8) -> Self {
        let task_collection = TaskCollection::new(cpu_id);
        let tc_clone = task_collection.clone();
        ExecutorRuntime {
            cpu_id,
            task_collection,
            strong_executor: Arc::new(Executor::new(tc_clone)),
            weak_executors: vec![],
            current_executor: None,
            context: Default::default(),
        }
    }

    pub fn cpu_id(&self) -> u8 {
        self.cpu_id
    }

    pub(crate) fn weak_executor_num(&self) -> usize {
        self.weak_executors.len()
    }

    /// How many of the parked weak executors wait for a kick of this CPU
    /// (see `Executor::waits_kick`). At most 16 to look at, and only asked
    /// by a CPU that has run out of work.
    pub(crate) fn weak_waiting_kick_num(&self) -> usize {
        self.weak_executors
            .iter()
            .flatten()
            .filter(|executor| executor.waits_kick() && !executor.killed())
            .count()
    }

    // return task number of current cpu.
    pub fn task_num(&self) -> usize {
        self.task_collection.task_num()
    }

    /// Number of tasks on this CPU that are runnable right now — the load
    /// figure used for placement and work stealing. `None` if the collection
    /// was momentarily locked (callers skip such a CPU rather than spin).
    pub(crate) fn ready_num(&self) -> Option<usize> {
        self.task_collection.ready_num()
    }

    pub(crate) fn ready_num_for(&self, cpu: usize) -> Option<usize> {
        self.task_collection.ready_num_for(cpu)
    }

    pub(crate) fn placement_load(&self) -> Option<usize> {
        self.task_collection.placement_load()
    }

    fn add_weak_executor(&mut self, weak_executor: Arc<Pin<Box<Executor>>>) {
        self.weak_executors.push(Some(weak_executor));
        publish_weak_waiting(self.weak_executors.len());
    }

    /// Drop finished weaks so their stacks return to the pool before we allocate
    /// the next strong. Without this, a burst of mid-poll preempts piles killed
    /// weaks in the Vec until the strong finally yields without a task — by
    /// then peak live stacks have already ballooned.
    fn reclaim_finished_weaks(&mut self) {
        self.weak_executors
            .retain(|executor| executor.is_some() && !executor.as_ref().unwrap().killed());
        publish_weak_waiting(self.weak_executors.len());
    }

    /// Park the strong executor, frozen mid-poll, as a weak one, and give
    /// the CPU a new strong executor. `false` when it was not done: a
    /// ceiling ([`weak_park_allowed`]) or no stack for the new one. The
    /// frozen poll then stays the strong executor's and goes on when it is
    /// resumed, which is what a kernel path that does not yield does, and
    /// what keeps a machine out of stacks running instead of stopped.
    fn downgrade_strong_executor(&mut self) -> bool {
        self.reclaim_finished_weaks();
        let here = self.weak_executors.len();
        if !weak_park_allowed(here, weak_waiting_total()) {
            WEAK_REFUSED_CAP.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        let Some(fresh) = Executor::try_new(self.task_collection.clone()) else {
            WEAK_REFUSED_NO_STACK.fetch_add(1, Ordering::Relaxed);
            return false;
        };
        let old = self.strong_executor.clone();
        old.mark_weak();
        if here >= MAX_WEAK_PER_CPU {
            WEAK_CAP_HITS.fetch_add(1, Ordering::Relaxed);
        }
        self.add_weak_executor(old);
        WEAK_CREATED.fetch_add(1, Ordering::Relaxed);
        note_weak_live(self.weak_executors.len());
        self.strong_executor = Arc::new(fresh);
        true
    }

    // 添加一个task，它的初始状态是 notified，也就是说它可以被执行.
    //
    // `priority` is checked and then NOT used: `TaskCollection::add_task` puts
    // every task on `DEFAULT_PRIORITY`, which is also the only queue the
    // generator scans and the only one `has_ready` / `ready_num` look at. So a
    // task born anywhere else would never be polled, and the argument's real
    // contract is "it must be the default one" -- `priority < MAX_PRIORITY`
    // accepted 31 values that would have been silently rewritten to 4.
    fn add_task<F: Future<Output = ()> + 'static + Send>(
        &self,
        priority: usize,
        future: F,
        affinity: Option<Arc<AtomicU64>>,
    ) -> Key {
        self.add_task_ranked(priority, future, affinity, None)
    }

    /// [`add_task`](Self::add_task) in the scheduling class `rank` names.
    fn add_task_ranked<F: Future<Output = ()> + 'static + Send>(
        &self,
        priority: usize,
        future: F,
        affinity: Option<Arc<AtomicU64>>,
        rank: Option<Arc<AtomicU8>>,
    ) -> Key {
        debug_assert_eq!(
            priority, DEFAULT_PRIORITY,
            "only DEFAULT_PRIORITY is scanned by the generator"
        );
        self.task_collection.add_task_ranked(future, affinity, rank)
    }

    fn remove_task(&self, key: Key) {
        self.task_collection.remove_task(key)
    }

    #[cfg(target_arch = "riscv64")]
    fn get_context(&self) -> usize {
        self.context.get() as usize
    }

    #[cfg(target_arch = "x86_64")]
    fn get_context(&self) -> usize {
        self.context.get_context()
    }

    #[cfg(target_arch = "aarch64")]
    fn get_context(&self) -> usize {
        self.context.get() as usize
    }
}

impl Drop for ExecutorRuntime {
    fn drop(&mut self) {
        panic!("drop executor runtime!!!!");
    }
}

// SAFETY: 只会在一个 core 上运行，不需要考虑同步问题
unsafe impl Send for ExecutorRuntime {}
unsafe impl Sync for ExecutorRuntime {}

/// Per-CPU executor runtimes, built lazily one slot at a time.
///
/// This used to be a `lazy_static` array whose first touch constructed ALL
/// `MAX_CORE_NUM = 64` runtimes at boot: 64 executors × 2.625 MiB of stack
/// ≈ 168 MiB of kernel heap (a third of the 512 MiB heap) plus ~134 MiB of
/// poison stores and ~9 200 guard-page unmaps, serialized on the boot CPU —
/// all of it for CPUs that, on a 4-16 core machine, do not exist. Now each
/// CPU constructs its own slot when it enters the scheduler (parallel, hard
/// guards already installed), and slots for absent CPUs are never built.
pub struct GlobalRuntimes {
    slots: [Once<Mutex<ExecutorRuntime>>; MAX_CORE_NUM],
}

impl GlobalRuntimes {
    /// Runtime for `cpu`, constructing it on first use. Reserved for callers
    /// that OWN the slot's existence: the CPU entering its own scheduler
    /// loop, and spawn placement (the new task needs a queue to land in).
    fn force(&self, cpu: usize) -> &Mutex<ExecutorRuntime> {
        self.try_force(cpu).unwrap_or_else(|| {
            panic!(
                "no runtime slot for cpu {} (MAX_CORE_NUM={})",
                cpu, MAX_CORE_NUM
            )
        })
    }

    /// Like [`force`](Self::force), but `None` instead of a panic for a cpu
    /// that has no slot at all.
    ///
    /// `lock::current_cpu_id()` answers [`lock::NO_CPU`] (255) for a CPU whose
    /// hardware id never got a dense logical one — a machine with more cores
    /// than `MAX_CORE_NUM`, or an AP whose registration was refused. Every
    /// other entry point in this file already reads that answer and declines:
    /// `steal_task_inner` returns `None`, the sleeping/resched guards return,
    /// `percpu::register` logs "it must not run kernel code" and does nothing.
    /// The two that reached `force` did not, and `self.slots[255]` on a
    /// 64-element array is an index panic — raised on a CPU that `lock` will
    /// not hand a lock slot to either, so the panic path itself is on thin ice.
    fn try_force(&self, cpu: usize) -> Option<&Mutex<ExecutorRuntime>> {
        Some(
            self.slots
                .get(cpu)?
                .call_once(|| Mutex::new(ExecutorRuntime::new(cpu as u8))),
        )
    }

    /// Non-forcing lookup: `None` until `cpu` has built its runtime.
    /// Cross-CPU scans and IRQ-context probes use this — an unconstructed
    /// runtime has no executors, no tasks and nothing to wake, and
    /// constructing megabytes of stack from a probe (worse: from inside an
    /// IRQ) is never what they mean.
    fn get(&self, cpu: usize) -> Option<&Mutex<ExecutorRuntime>> {
        self.slots.get(cpu).and_then(|slot| slot.get())
    }

    /// `try_lock` on `cpu`'s runtime; `None` when unbuilt or momentarily
    /// locked — callers treat both as "skip this CPU".
    fn try_lock_cpu(&self, cpu: usize) -> Option<MutexGuard<'_, ExecutorRuntime>> {
        self.get(cpu).and_then(|m| m.try_lock())
    }
}

#[allow(clippy::declare_interior_mutable_const)]
const RUNTIME_SLOT_INIT: Once<Mutex<ExecutorRuntime>> = Once::new();
pub static GLOBAL_RUNTIME: GlobalRuntimes = GlobalRuntimes {
    slots: [RUNTIME_SLOT_INIT; MAX_CORE_NUM],
};

/// Construct the CALLING CPU's [`ExecutorRuntime`] (and thus its first
/// `Executor::new`) *after* [`crate::set_stack_guard_hooks`] so hard guards
/// are installed. Call from bare-metal boot immediately after
/// `stack_guard::init`. Idempotent. Other CPUs build their own slot when they
/// enter [`run_until_idle`]; absent CPUs never build one.
pub fn warm_runtimes() {
    let cpu = crate::arch::cpu_id() as usize;
    if GLOBAL_RUNTIME.try_force(cpu).is_none() {
        report_cpu_without_slot(cpu, "warm_runtimes");
    }
}

/// One line for a CPU that reached the scheduler without a logical id.
///
/// Rate-limited to the first few: if this fires it fires on every pass of the
/// caller's idle loop, and the console lock is the last thing such a CPU
/// should be contending for.
#[cold]
#[inline(never)]
fn report_cpu_without_slot(cpu: usize, site: &str) {
    static REPORTED: AtomicU64 = AtomicU64::new(0);
    if REPORTED.fetch_add(1, Ordering::Relaxed) >= 4 {
        return;
    }
    warn!(
        "[sched] {}: cpu id {} has no runtime slot (MAX_CORE_NUM={}) — this CPU          has no dense logical id and must not run kernel code; idling it",
        site, cpu, MAX_CORE_NUM
    );
}

/// Instantaneous run-queue length across every built CPU runtime: tasks
/// queued ready to run plus the task each CPU is polling right now (the
/// `notified | borrowed` page bits — the same figure spawn placement uses).
///
/// This is the Linux-style `nr_running` a load average wants: it sees a
/// runnable-but-preempted task (unlike counting only threads mid-poll, which
/// undercounts whenever the sampler itself displaces the thread it came to
/// count). Best-effort: a CPU whose collection is momentarily locked is
/// skipped rather than spun on — an EWMA consumer tolerates the occasional
/// low sample, and this must stay safe from any context.
pub fn runnable_task_count() -> usize {
    let mut total = 0;
    // Every CPU past the highest ready one has no runtime slot at all, so
    // `try_lock_cpu` can only answer `None` for it. `MAX_CORE_NUM` is 64 and a
    // desktop has four to twenty: the rest were pure `Once::get` misses on 64
    // cold cachelines, per sample, on a path the load average calls.
    for cpu in 0..num_online_cpus() {
        if let Some(rt) = GLOBAL_RUNTIME.try_lock_cpu(cpu) {
            total += rt.placement_load().unwrap_or(0);
        }
    }
    total
}

/// Run-queue length of one CPU: the [`runnable_task_count`] figure for
/// `cpu` alone, or `None` when its runtime is not built or its collection is
/// locked right now (never spun on: called from that CPU's timer tick).
pub fn cpu_runnable(cpu: usize) -> Option<usize> {
    GLOBAL_RUNTIME
        .try_lock_cpu(cpu)
        .and_then(|rt| rt.placement_load())
}

/// Per-CPU scratch for the steal scan's victim list — deliberately NOT on the
/// coroutine/executor stack.
///
/// [null-exec isolation] Every captured `[null-exec]` was a `ret` to 0 whose
/// zeroed slot was the top qword of `candidates` back when it was a 1 KiB
/// `[(usize, usize); MAX_CORE_NUM]` array living on THIS scan's stack frame: the
/// scan's own zero-init (`rsi = 0x80`, a 128-qword fill spanning
/// `base..base+0x400`) blanked a return address that shared that stack memory
/// with a parked executor's saved frame, so resuming it popped a zero. Three
/// post-hoc guards already sit on the resume path (`try_claim_resume` CAS,
/// `executor_frame_resumable`, `report_switch_bounce_if_any`) and all three lose
/// the same race — the devs' own conclusion is "the writer races the resume
/// window itself". Running the scan with interrupts off (below) removed the
/// timer-IRQ park that first placed a saved rsp inside the array, but the smash
/// survived. So the array is retired from the stack ENTIRELY: a per-CPU static
/// can never overlap any executor's live-or-parked frame, so its writes cannot
/// blank a return slot regardless of the exact park/reuse race — and because the
/// static is written only at `[..n]` and never re-zeroed, the 1 KiB zero-fill
/// that WAS the corruptor stops happening at all. This is the structural
/// isolation the non-preemptible scan only approximated.
///
/// Sharing one static across the scan is sound: the scan is strictly per-CPU
/// (indexed by `cpu_id`), fully non-blocking (every lock is `try_lock`; it never
/// yields or switches context), and runs with interrupts off — so a CPU's slot
/// is touched by exactly one in-flight, non-reentrant scan at a time, and other
/// CPUs only ever touch their own slots.
struct StealScratch(core::cell::UnsafeCell<[(usize, usize); MAX_CORE_NUM]>);
// SAFETY: each CPU only ever accesses its own element (indexed by `cpu_id`), and
// the scan runs interrupts-off, non-blocking and non-reentrant, so that element
// is never touched by two contexts at once.
unsafe impl Sync for StealScratch {}

static STEAL_CANDIDATES: [StealScratch; MAX_CORE_NUM] = [const {
    StealScratch(core::cell::UnsafeCell::new(
        [(0usize, 0usize); MAX_CORE_NUM],
    ))
}; MAX_CORE_NUM];

// obtain a task from other cpu.
pub(crate) fn steal_task_from_other_cpu() -> Option<(Key, Arc<Task>, Arc<WakerRef>)> {
    steal_task_min(1, false)
}

/// One pull from a clearly richer peer. Caller has already checked
/// [`rebalance_due`] and that the local queue holds `local_ready` runnable
/// tasks, at least one. The victim floor is [`balance_victim_min`] of that,
/// so the scan and the predicate cannot disagree about who is "clearly
/// richer". Does not migrate the waker page — same ownership rules as idle
/// steal.
pub(crate) fn steal_for_balance(local_ready: usize) -> Option<(Key, Arc<Task>, Arc<WakerRef>)> {
    let task = steal_task_min(balance_victim_min(local_ready), true);
    if task.is_some() {
        STEAL_REBALANCE.fetch_add(1, Ordering::Relaxed);
    }
    task
}

/// The CPU each CPU last stole a task from, plus one (0: none yet). See the
/// tie-break in `steal_task_inner`.
static LAST_STEAL_VICTIM: [CacheAligned; MAX_CORE_NUM] =
    [const { CacheAligned::new() }; MAX_CORE_NUM];

fn last_steal_victim(cpu: usize) -> usize {
    if cpu >= MAX_CORE_NUM {
        return usize::MAX;
    }
    (LAST_STEAL_VICTIM[cpu].0.load(Ordering::Relaxed) as usize).wrapping_sub(1)
}

fn note_steal_victim(cpu: usize, victim: usize) {
    if cpu >= MAX_CORE_NUM {
        return;
    }
    // Only this CPU writes its slot; read first so a repeat costs no store.
    let v = victim as u64 + 1;
    if LAST_STEAL_VICTIM[cpu].0.load(Ordering::Relaxed) != v {
        LAST_STEAL_VICTIM[cpu].0.store(v, Ordering::Relaxed);
    }
}

fn steal_task_min(min_count: usize, rebalance: bool) -> Option<(Key, Arc<Task>, Arc<WakerRef>)> {
    // [null-exec] Run the whole scan non-preemptibly. This is now defense in
    // depth rather than the sole barrier: `candidates` no longer lives on this
    // stack (see `STEAL_CANDIDATES`), so a mid-scan park can no longer leave a
    // saved rsp inside a to-be-zeroed array. Interrupts-off is still worth
    // keeping — it makes the whole `try_lock`-only scan atomic against this
    // CPU's own timer/`sched_yield` (the AB-BA deadlock discipline below relies
    // on never yielding mid-scan). Any TLB shootdown that lands in this bounded,
    // non-blocking window is still serviced by the NMI-ack path.
    let result;
    super::run_with_intr_saved_off! {
        result = steal_task_inner(min_count, rebalance)
    }
    result
}

fn steal_task_inner(min_count: usize, rebalance: bool) -> Option<(Key, Arc<Task>, Arc<WakerRef>)> {
    let current_cpu = crate::arch::cpu_id() as usize;
    // Index guard for the per-CPU `STEAL_CANDIDATES` slot below. `cpu_id` is a
    // scheduler invariant (< MAX_CORE_NUM, asserted in `get_current_runtime`),
    // so this never fires in practice; bailing to "no steal this pass" is the
    // safe fallback if it ever did.
    if current_cpu >= MAX_CORE_NUM {
        return None;
    }
    // Use try_lock() so that idle CPUs never spin-wait on each other's runtime
    // locks during the scan phase.  On a many-core machine this prevents the
    // O(N) blocking-lock storm that otherwise occurs when N-1 idle CPUs
    // simultaneously try to steal work.  A locked runtime is by definition
    // actively being used; we simply skip it and try again next scheduling
    // cycle rather than queue-spinning on its lock.
    //
    // Affinity is enforced inside `take_task` (its generator skips tasks not
    // allowed on the current CPU), so a victim with the most tasks may still
    // yield nothing for us. We therefore consider every non-empty victim,
    // most-loaded first, and try them in turn until one hands us a runnable
    // task — instead of giving up after probing a single busiest CPU.
    //
    // "Most loaded" means the most *runnable* tasks, not the most tasks: a CPU
    // whose collection is full of blocked daemons has nothing to give, and
    // ranking it first pushed the genuinely backlogged CPU to the end of the
    // probe order (or past the `try_lock` failures that end the scan).
    //
    // Per-CPU static scratch (see `STEAL_CANDIDATES`): the victim list lives OFF
    // this stack frame. It used to be a 1 KiB `[(usize, usize); MAX_CORE_NUM]`
    // stack array whose zero-init was the `[null-exec]` corruptor. We only ever
    // read `candidates[..n]`, all of which is (re)written on this pass, so stale
    // entries from a previous scan are never observed and no re-zero is needed.
    // SAFETY: this CPU's own slot (bounds-checked above); the scan is per-CPU,
    // interrupts-off, non-blocking and non-reentrant, so nothing else touches
    // this element concurrently.
    let candidates: &mut [(usize, usize); MAX_CORE_NUM] =
        unsafe { &mut *STEAL_CANDIDATES[current_cpu].0.get() };
    // The whole scan, gated on two plain loads. Every peer is either empty or
    // not in its executor loop, so there is nothing to probe and no reason to
    // compare-exchange anybody's locks to find that out. See [`STEALABLE`]:
    // this is the pass an idle CPU used to pay for on every single interrupt.
    //
    // `STRANDED` is unioned in because a halted owner has just cleared its
    // `STEALABLE` bit while still holding a task it must not poll. Load
    // `STEALABLE` first: observing that clear synchronizes with the earlier
    // `note_stranded` (see [`steal_victim_peers`]).
    let stealable = STEALABLE.load(Ordering::Acquire);
    let stranded = STRANDED.load(Ordering::Acquire);
    let peers = steal_victim_peers(stealable, stranded, current_cpu, executor_ready_mask());
    if peers == 0 {
        STEAL_SKIPPED.fetch_add(1, Ordering::Relaxed);
        return None;
    }
    let mut n = 0;
    STEAL_SCANS.fetch_add(1, Ordering::Relaxed);
    for i in 0..num_online_cpus() {
        // `peers` already excludes this CPU and everyone not in their executor
        // loop; the bit test is what replaces two `try_lock`s per empty peer.
        if peers & (1u64 << i) == 0 {
            continue;
        }
        // Non-forcing: a hole (a CPU id that never came up) has no runtime
        // and nothing to steal.
        let Some(runtime_mutex) = GLOBAL_RUNTIME.get(i) else {
            continue;
        };
        if let Some(runtime) = runtime_mutex.try_lock() {
            // Rank by tasks *this* CPU may poll. A victim full of foreign-
            // affinity work used to look richest under plain `ready_num` and
            // burned every idle core's scan on affinity kicks.
            // `None` means the collection was locked; skip this pass rather
            // than spin (see the deadlock discipline below).
            match runtime.ready_num_for(current_cpu) {
                Some(0) => {
                    // Distinguish "empty" from "full of work we cannot run"
                    // so /proc/perf can show whether affinity is starving steal.
                    // Rebalance scans are rare and gated; don't mix them in.
                    if !rebalance && matches!(runtime.ready_num(), Some(c) if c > 0) {
                        STEAL_AFFINITY_EMPTY.fetch_add(1, Ordering::Relaxed);
                    }
                }
                Some(count) if count >= min_count => {
                    candidates[n] = (i, count);
                    n += 1;
                }
                Some(_) | None => {}
            }
        }
    }
    // Most-loaded (for us) victims first to spread work off the busiest cores.
    // Ties break on distance from the thief, not on cpu id: with a plain sort
    // every idle core probes the same lowest-id victim first and the rest of
    // them lose the `try_lock` and walk away empty.
    let online = num_online_cpus().max(1);
    // Between equally loaded victims, round-robin: the first one AFTER the
    // victim this CPU took from last time, cyclically, so every idle thief
    // still starts its probe somewhere different. Ties used to break on
    // distance from the thief alone, so the same victim always won. Two tasks
    // pinned to this CPU but queued on other owners (born elsewhere, no
    // ownership migration) are one stealable task each, and the nearer
    // owner's task was taken on every pass -- a CPU-bound one, preempted back
    // onto its owner each time, so the other never ran: a 200 us sleeper
    // pinned beside a spinner woke 1-5 times in half a second, one run in
    // four. Only avoiding the last victim is not enough: with three candidates
    // it alternates between the two nearest and the third still starves.
    let last = last_steal_victim(current_cpu);
    let origin = if last < online { last + 1 } else { current_cpu };
    let distance = |cpu: usize| (cpu + online - origin % online) % online;
    candidates[..n].sort_unstable_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| distance(a.0).cmp(&distance(b.0)))
    });
    for &(cpu, _) in &candidates[..n] {
        // Deadlock discipline: the thief may hold the victim's runtime lock
        // while stealing (that serialization keeps the victim's executor
        // transitions — which run under lazily-retained user CR3s — from
        // overlapping with thief-driven task drops on the victim collection),
        // but it must NEVER SPIN while holding it. The AB-BA otherwise: thief
        // holds RUNTIME[victim] and spins on the victim's generator lock; the
        // victim's executor holds that generator (mid take_task) and is
        // interrupted by a timer IRQ whose sched_yield spins on
        // RUNTIME[victim] with interrupts off -> the executor can never
        // resume to release the generator -> both CPUs spin forever (the >8s
        // DEADLOCK banner). Hence try_lock on BOTH locks: a busy victim is
        // skipped, never waited on.
        let Some(runtime) = GLOBAL_RUNTIME.try_lock_cpu(cpu) else {
            continue;
        };
        if runtime.task_num() > 0 {
            STEAL_PROBED.fetch_add(1, Ordering::Relaxed);
            if let Some(task) = runtime.task_collection.try_take_task() {
                STEAL_OK.fetch_add(1, Ordering::Relaxed);
                note_steal_victim(current_cpu, cpu);
                return Some(task);
            }
        }
    }
    None
}

/// Whether `cpu` is halted (or on its way into the halt).
pub(crate) fn cpu_is_sleeping(cpu: usize) -> bool {
    cpu < MAX_CORE_NUM && SLEEPING_CPUS.load(Ordering::SeqCst) & (1u64 << cpu) != 0
}

/// Take one specific woken task off `cpu`'s queue for this CPU to poll: the
/// sync wake (`crate::sync_wake`). Same locks, taken the same way, as
/// [`steal_task_inner`]: the victim's runtime and then its collection, both
/// `try_lock`, so a busy victim is a miss and never a wait.
pub(crate) fn try_take_slot_from(
    cpu: usize,
    page_addr: usize,
    subpage_idx: usize,
) -> Option<(Key, Arc<Task>, Arc<WakerRef>)> {
    if cpu == crate::arch::cpu_id() as usize {
        return None;
    }
    let runtime = GLOBAL_RUNTIME.try_lock_cpu(cpu)?;
    runtime
        .task_collection
        .try_take_slot(page_addr, subpage_idx)
}

/// Load of `cpu` for placement purposes: runnable tasks if the collection can
/// be inspected without blocking, otherwise the total task count as a
/// conservative stand-in (a locked collection is by definition in use).
fn placement_load(runtime: &ExecutorRuntime) -> usize {
    runtime
        .placement_load()
        .unwrap_or_else(|| runtime.task_num())
}

/// [diag+mitigation] Validate an executor's saved context frame BEFORE
/// switching into it.
///
/// `switch` restores with `mov rsp, [ctx]; pop cr3,r15,r14,r13,r12,rbp,rbx;
/// ret` — nine qwords consumed from the saved rsp, the `ret` target at
/// `[sp + 0x38]`. Every `[null-exec]` capture is that `ret` popping zero: the
/// saved frame was dead (already consumed once — a stale/double resume) or
/// overwritten. Both end in an unrecoverable wild jump, and by then the trap
/// frame can no longer say WHY. Checking here costs two loads per resume and
/// converts the crash into a contained report: the bad frame is dumped, the
/// executor is killed instead of resumed (bounded leak), and the machine
/// keeps running.
///
/// x86_64-only (the 0x38 layout is switch.S's); other arches return true.
/// Size of a parked switch-out frame: `size_of::<ContextData>()` on x86_64,
/// which `switch.S` builds by hand and `switch_contract.rs` pins.
#[cfg(target_arch = "x86_64")]
const FRAME_SIZE: usize = 0x40;
/// Byte offset of the saved resume `rip` inside that frame (`[rsp + 0x38]`).
#[cfg(target_arch = "x86_64")]
const FRAME_RIP_OFFSET: usize = 0x38;
/// Early-boot fallback until the HAL publishes the linker's actual text range.
#[cfg(target_arch = "x86_64")]
const KERNEL_TEXT: core::ops::Range<u64> = 0xffff_ff00_0000_0000..0xffff_ff00_0100_0000;

#[cfg(target_arch = "x86_64")]
fn resume_address_in_text(rip: u64, (lo, hi): (usize, usize)) -> bool {
    if lo != 0 && hi > lo {
        (lo as u64..hi as u64).contains(&rip)
    } else {
        KERNEL_TEXT.contains(&rip)
    }
}

#[cfg(target_arch = "x86_64")]
pub(crate) fn kernel_resume_address(rip: u64) -> bool {
    resume_address_in_text(rip, lock::fn_slot::text_range())
}

/// [null-exec guard] What a parked switch-out frame looks like from outside.
///
/// Split out of [`executor_frame_resumable`] so the rules can be tested at all:
/// the gate took an `&Executor`, and an `Executor` allocates a 2.6 MiB stack, so
/// the one decision standing between the scheduler and a `ret` into a dead
/// frame had no tests. What is left in the gate is the logging.
#[cfg(target_arch = "x86_64")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FrameVerdict {
    /// A whole frame on this executor's own stack, with a live page-table root
    /// and a resume address inside the kernel image.
    Resumable,
    /// The saved sp does not name a whole frame on this stack: misaligned, below
    /// the base, or with its tail past the top. Nothing is read in this case,
    /// which is the point of checking it first.
    SpNotOnStack,
    /// `cr3 == 0`: a frame already consumed, or overwritten where it sat.
    DeadPageTable,
    /// The resume `rip` is not in the kernel image.
    RipNotInText { rip: u64 },
}

#[cfg(target_arch = "x86_64")]
impl FrameVerdict {
    /// Whether this verdict is evidence of the write the whole `[null-exec]`
    /// hunt is after.
    ///
    /// The two verdicts read *out of the frame* say the frame itself was
    /// rewritten in place, which is that write. A saved sp that is not on the
    /// stack is a bogus or stale **pointer** and says nothing about anyone
    /// else's memory, so it must not push the kernel into its
    /// heap-smash-suspected mode and the degraded paths that go with it.
    pub(crate) fn looks_like_a_smash(self) -> bool {
        matches!(self, Self::DeadPageTable | Self::RipNotInText { .. })
    }
}

/// Classify the frame parked at `sp`, belonging to the stack `[base, top)`.
///
/// The order is the contract: the geometry decides before either word is read,
/// because reading a frame that is not on the stack is the fault this gate
/// exists to prevent — in the resume path, on the CPU that was about to switch
/// onto it.
///
/// # Safety
///
/// `[base, top)` must be mapped memory. Nothing outside it is read.
#[cfg(target_arch = "x86_64")]
pub(crate) unsafe fn classify_parked_frame(sp: usize, base: usize, top: usize) -> FrameVerdict {
    // The init frame (`ContextData` pushed at the stack top) and every real
    // switch-out frame live on the executor's own stack.
    //
    // Saturating, because `sp` is the number this gate is here not to trust: a
    // frame overwritten with a high value (`0xffff_ffff_ffff_ffc0` is 8-aligned
    // and above any `base`) made `sp + FRAME_SIZE` wrap to a small number, so
    // the bound passed and the reads below went wherever the garbage pointed.
    // That is the gate handing the resume path the exact fault it was written
    // to catch. The sibling registry learned this one already
    // (`executor::alloc_overlaps_live_stack`).
    if sp & 7 != 0 || sp < base || sp.saturating_add(FRAME_SIZE) > top {
        return FrameVerdict::SpNotOnStack;
    }
    // SAFETY: sp names a whole frame inside `[base, top)`, checked above.
    let cr3 = unsafe { core::ptr::read_volatile(sp as *const u64) };
    if cr3 == 0 {
        return FrameVerdict::DeadPageTable;
    }
    // SAFETY: as above; the frame's last word is at `sp + FRAME_SIZE - 8`.
    let rip = unsafe { core::ptr::read_volatile((sp + FRAME_RIP_OFFSET) as *const u64) };
    if !kernel_resume_address(rip) {
        return FrameVerdict::RipNotInText { rip };
    }
    FrameVerdict::Resumable
}

/// How many words of the frame at `sp` the refusal report may read.
///
/// Nine: the frame's own eight, plus the word above it — which for the init
/// frame is the executor address `push_stack` put there, and for a real
/// switch-out frame is whatever parked it. Minus whatever would leave the
/// stack: above `top` is the top guard, unmapped on purpose, and a report that
/// faults inside the fault handler takes the machine down at the one moment it
/// was about to say why. `sp` is corrupt by the time this runs, so the frame it
/// names can sit anywhere the geometry check allows, the very top included.
#[cfg(target_arch = "x86_64")]
pub(crate) fn frame_dump_words(sp: usize, top: usize) -> usize {
    (top.saturating_sub(sp) / 8).min(9)
}

fn executor_frame_resumable(ex: &Executor) -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        let sp = ex.context.get_sp();
        let base = ex.stack_base();
        let top = base + crate::executor::STACK_SIZE;
        // SAFETY: the executor's own live stack, mapped for as long as the
        // executor exists.
        let verdict = unsafe { classify_parked_frame(sp, base, top) };
        match verdict {
            FrameVerdict::Resumable => return true,
            FrameVerdict::SpNotOnStack => error!(
                "[stale-resume] executor id={} saved sp {:#x} OUTSIDE its stack \
                 {:#x}..{:#x} — refusing to resume",
                ex.id(),
                sp,
                base,
                top
            ),
            FrameVerdict::DeadPageTable => error!(
                "[stale-resume] executor id={} saved frame at {:#x} has cr3=0 — \
                 dead/overwritten frame; refusing to resume",
                ex.id(),
                sp
            ),
            FrameVerdict::RipNotInText { rip } => {
                error!(
                    "[stale-resume] executor id={} saved frame at {:#x} has non-text \
                     resume rip {:#x} — dead/overwritten frame (double resume or \
                     stack smash); refusing to resume. frame:",
                    ex.id(),
                    sp,
                    rip
                );
                for k in 0..frame_dump_words(sp, top) {
                    let a = sp + k * 8;
                    // SAFETY: inside `[sp, top)`, which `frame_dump_words`
                    // bounds and the geometry check put on this stack.
                    let v = unsafe { core::ptr::read_volatile(a as *const u64) };
                    error!("[stale-resume]   @{:#x} = {:#018x}", a, v);
                }
            }
        }
        if verdict.looks_like_a_smash() {
            note_heap_smash_suspected();
        }
        false
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let _ = ex;
        true
    }
}

/// [null-exec guard] A resume claim failed: another CPU is already standing on
/// (or never released) this executor's stack. Rate-limited — the refusal itself
/// is the mitigation, the log is the diagnosis.
fn report_double_resume(kind: &str, exec_id: usize, holder_cpu: usize, this_cpu: usize) {
    use core::sync::atomic::{AtomicUsize, Ordering};
    static REPORTS: AtomicUsize = AtomicUsize::new(0);
    let n = REPORTS.fetch_add(1, Ordering::Relaxed);
    if n < 16 {
        error!(
            "[double-resume] {} executor id={} already claimed by CPU{} — CPU{} \
             refused to resume it a second time (report {}/16)",
            kind,
            exec_id,
            holder_cpu,
            this_cpu,
            n + 1
        );
    }
}

/// [null-exec guard] Report switch.S's restore-instant dead-frame bounces.
/// A bounce is the smoking gun the parked-frame probes cannot see: the frame
/// passed `executor_frame_resumable` and was ALREADY zero at the `cmp` right
/// before the pops — the corruption/double-consume races the resume window.
#[cfg(target_arch = "x86_64")]
fn report_switch_bounce_if_any() {
    use core::sync::atomic::{AtomicU64, Ordering};
    static LAST_SEEN: AtomicU64 = AtomicU64::new(0);
    let (n, sp) = crate::arch::switch_bounce_snapshot();
    let prev = LAST_SEEN.swap(n, Ordering::AcqRel);
    if n != prev {
        error!(
            "[switch-bounce] restore-instant dead frame (count {} -> {}): saved \
             frame at {:#x} had zero resume-rip or cr3 AFTER pre-switch \
             validation — the writer races the resume window itself",
            prev, n, sp
        );
        note_heap_smash_suspected();
    }
}
#[cfg(not(target_arch = "x86_64"))]
fn report_switch_bounce_if_any() {}

// per-cpu scheduler.
pub fn run_until_idle() -> bool {
    debug!("GLOBAL_RUNTIME.run()");
    let cpu = crate::arch::cpu_id() as usize;
    // Build this CPU's runtime BEFORE announcing readiness, so cross-CPU
    // scans (steal, placement, wake) never see a ready CPU whose slot is
    // still under construction — they would block in `call_once` for the
    // multi-MiB stack setup. Idempotent after the first entry.
    //
    // No slot means no dense logical id (see `try_force`). Such a CPU cannot
    // be a steal victim, a placement target or a wake target, and cannot take
    // a kernel lock; the honest answer is "nothing to run", which sends the
    // caller to `wait_for_interrupt` and leaves the machine with one idle
    // core instead of a panic inside the scheduler.
    if GLOBAL_RUNTIME.try_force(cpu).is_none() {
        report_cpu_without_slot(cpu, "run_until_idle");
        return false;
    }
    // Make this CPU eligible for task placement and work stealing.
    mark_executor_ready(cpu);
    // And from here on its tasks are polled with interrupts open.
    mark_polls_open(cpu);
    loop {
        crate::executor::note_cpu_quiescent(cpu);
        let mut runtime = get_current_runtime();
        let runtime_cx = runtime.get_context();
        let executor_cx = runtime.strong_executor.context.get_context();
        debug!("switch idle -> {}", runtime.strong_executor.id());
        // [null-exec guard] Exclusive resume claim BEFORE anything touches the
        // saved frame: a second consumer of the same parked frame is exactly
        // the ret-to-0 / cr3-garbage crash, so it must fail the CAS and be
        // reported, never switched into.
        if let Err(holder) = runtime.strong_executor.try_claim_resume(cpu) {
            report_double_resume("strong", runtime.strong_executor.id(), holder, cpu);
            drop(runtime);
            continue;
        }
        // [null-exec guard] Never `ret` through a dead/overwritten saved
        // frame: validate before the switch, replace the executor instead of
        // resuming garbage.
        if !executor_frame_resumable(&runtime.strong_executor) {
            runtime.strong_executor.release_resume(cpu);
            runtime.strong_executor = Arc::new(Executor::new(runtime.task_collection.clone()));
            drop(runtime);
            continue;
        }
        runtime.current_executor = Some(runtime.strong_executor.clone());
        // 释放保护 global_runtime 的锁
        drop(runtime);
        debug!("run strong executor");
        switch(runtime_cx, executor_cx);
        // 该函数返回说明当前 strong_executor 执行的 future 超时或者主动 yield 了,
        // 需要重新创建一个 executor 执行后续的 future, 并且将
        // 新的 executor 作为 strong_executor，旧的 executor 添
        // 加到 weak_exector 中。
        runtime = get_current_runtime();
        // Release the exact executor we stood on — its frame is parked again
        // (the switch out of it completed before control got back here). Also
        // covers the abandon paths, which restore this same runtime frame.
        if let Some(ex) = runtime.current_executor.take() {
            ex.release_resume(cpu);
        }
        crate::executor::note_cpu_quiescent(cpu);
        report_switch_bounce_if_any();
        if cfg!(feature = "baremetal-test") && runtime.task_num() == 0 {
            return false;
        }
        // 只有 strong_executor 主动 yield 时, 才会执行运行 weak_executor;
        // A park refused (a ceiling, or no stack) falls through to the weak
        // pass: the parked frames have a turn, which is what may free one,
        // and the loop then resumes the strong executor's frozen poll.
        if runtime.strong_executor.is_running_future() && runtime.downgrade_strong_executor() {
            continue;
        }
        // 遍历全部的 weak_executor
        if runtime.weak_executors.is_empty() {
            drop(runtime);
            continue;
        }
        debug!("run weak executor");
        runtime
            .weak_executors
            .retain(|executor| executor.is_some() && !executor.as_ref().unwrap().killed());
        publish_weak_waiting(runtime.weak_executors.len());
        for idx in 0..runtime.weak_executors.len() {
            // `.get`, not `[idx]`: the bound above was read under a guard this
            // loop drops and retakes around every `switch`, and an index panic
            // raised here is raised inside the scheduler, which `oops` cannot
            // contain. A vector that shrank simply ends the pass.
            let Some(slot) = runtime.weak_executors.get(idx) else {
                break;
            };
            if let Some(executor) = slot {
                if executor.killed() {
                    continue;
                }
                // [null-exec guard] Exclusive resume claim, same contract as
                // the strong path: a frame may only have one consumer.
                if let Err(holder) = executor.try_claim_resume(cpu) {
                    report_double_resume("weak", executor.id(), holder, cpu);
                    continue;
                }
                // [null-exec guard] Same pre-switch frame validation as the
                // strong path: a parked weak executor whose saved frame died
                // is retired (abandoned -> killed() -> retained away next
                // pass), never resumed. Bounded leak, machine keeps running.
                if !executor_frame_resumable(executor) {
                    executor.release_resume(cpu);
                    executor.force_replace_executor();
                    continue;
                }
                let executor = executor.clone();
                let executor_ctx = executor.context.get_context();
                debug!("switch idle -> {}", executor.id());
                runtime.current_executor = Some(executor);
                drop(runtime);
                switch(runtime_cx as _, executor_ctx as _);
                runtime = get_current_runtime();
                if let Some(ex) = runtime.current_executor.take() {
                    ex.release_resume(cpu);
                }
                crate::executor::note_cpu_quiescent(cpu);
                report_switch_bounce_if_any();
            }
        }
        // Count again what is still parked, now that they have run: the
        // strong executor reads the count on its side of the switch to tell
        // a turn that freed a frame from one that did not. Published only
        // before the pass, a frame that finished in it was still counted,
        // every turn looked barren, and the cadence doubled turn after turn
        // -- 16, 32, 64, 128 polls -- for a thread that was finishing a
        // request each time.
        runtime.reclaim_finished_weaks();
    }
}

pub fn spawn(future: impl Future<Output = ()> + Send + 'static) {
    super::run_with_intr_saved_off! {
        // Distribute tasks to the least-loaded CPU rather than pinning all new
        // work to the spawner's CPU.  spawn_task with cpu_id=None picks the
        // least-loaded CPU via a non-blocking try_lock scan, which is cheap and
        // keeps all cores busy on a many-core machine.
        spawn_task(future, None, None, None)
    }
}

/// Spawn a coroutine carrying a CPU affinity mask.
///
/// The task will only ever be placed on, and stolen by, CPUs whose bit is set
/// in `affinity`. The mask is shared (`Arc`) so the owning thread can update it
/// later via `sched_setaffinity`; the scheduler re-reads it on every placement
/// and steal decision.
pub fn spawn_with_affinity(
    future: impl Future<Output = ()> + Send + 'static,
    affinity: Arc<AtomicU64>,
) {
    super::run_with_intr_saved_off! {
        spawn_task(future, None, None, Some(affinity))
    }
}

/// [`spawn_with_affinity`] of a thread whose scheduling class is `rank`
/// (shared, so `sched_setscheduler` is seen by the run queue at once; see
/// [`crate::rt_rank`]).
pub fn spawn_ranked(
    future: impl Future<Output = ()> + Send + 'static,
    affinity: Arc<AtomicU64>,
    rank: Arc<AtomicU8>,
) {
    super::run_with_intr_saved_off! {
        spawn_task_ranked(future, None, None, Some(affinity), Some(rank))
    }
}

/// Spawn a coroutine with `priority`, `cpu_id` and an optional affinity mask.
/// Default priority: DEFAULT_PRIORITY
/// Default cpu_id: the least-loaded CPU allowed by `affinity`
pub fn spawn_task(
    future: impl Future<Output = ()> + Send + 'static,
    priority: Option<usize>,
    cpu_id: Option<usize>,
    affinity: Option<Arc<AtomicU64>>,
) {
    spawn_task_ranked(future, priority, cpu_id, affinity, None)
}

/// [`spawn_task`] in the scheduling class `rank` names (`None`: fair).
pub fn spawn_task_ranked(
    future: impl Future<Output = ()> + Send + 'static,
    priority: Option<usize>,
    cpu_id: Option<usize>,
    affinity: Option<Arc<AtomicU64>>,
    rank: Option<Arc<AtomicU8>>,
) {
    debug!("try to spawn {:?} {:?}", priority, cpu_id);
    let priority = priority.unwrap_or(DEFAULT_PRIORITY);
    let (runtime, target_cpu) = if let Some(cpu_id) = cpu_id {
        assert!(
            cpu_id < MAX_CORE_NUM,
            "spawn_task: cpu_id {} out of range (MAX_CORE_NUM={})",
            cpu_id,
            MAX_CORE_NUM
        );
        // Prefer an executor-ready CPU; fall back only if explicitly requested.
        if !is_executor_ready(cpu_id) {
            warn!(
                "spawn_task: cpu_id {} not executor-ready yet — task may stall until steal",
                cpu_id
            );
        }
        // Forcing is correct here: the task needs the target CPU's queue to
        // exist even if that CPU has not entered its scheduler loop yet.
        (GLOBAL_RUNTIME.force(cpu_id), cpu_id)
    } else {
        // Use try_lock() to find the least-loaded online CPU without stalling
        // callers. If a runtime is currently locked (busy), we skip it and
        // consider the others; the CPU whose runtime is unlocked and has the
        // fewest *runnable* tasks wins (see `placement_load`: counting parked
        // tasks made a CPU full of sleeping daemons look busier than a CPU
        // saturated with spinning threads, which is backwards). Only CPUs
        // allowed by the affinity mask are considered, so an affine task is
        // born on a legal CPU instead of being placed anywhere and then bounced
        // off by the affinity check.
        let online = num_online_cpus();
        let mask = affinity
            .as_ref()
            .map(|a| a.load(Ordering::Relaxed))
            .unwrap_or(u64::MAX);
        // Fallback home for when every candidate runtime is momentarily locked:
        // the lowest CPU the mask allows, preferring one already in its
        // executor loop. NOT CPU 0 — see `affinity_home`: CPU 0 is in general a
        // CPU the mask forbids, and a task parked in the queue of a CPU that is
        // not allowed to poll it is skipped on every pass of that CPU's
        // generator.
        let mut best = affinity_home(mask, executor_ready_mask()).unwrap_or(0);
        let mut best_score = (usize::MAX, true);
        // One load, outside the loop: `STEALABLE` is a single atomic and the
        // question it answers here -- "is this candidate's SMT sibling
        // already carrying runnable work?" -- is a tie-break, so a reading
        // that goes stale mid-scan costs nothing. It is read instead of
        // `try_lock`ing each sibling because that would double the scan's
        // lock traffic to settle a tie.
        let busy = STEALABLE.load(Ordering::Acquire);
        // `SCHED=eclipse` rule 2: among equals, the CPU whose physical core
        // has been busy least lately -- unless what is learned says this
        // spawner hands work to its children (`spread_this_spawn`).
        let spread = crate::eclipse_rules::spread_this_spawn();
        let sleeping = if spread {
            SLEEPING_CPUS.load(Ordering::Relaxed)
        } else {
            0
        };
        let mut best_core = u32::MAX;
        for i in 0..online {
            if !is_executor_ready(i) || (mask >> i) & 1 == 0 {
                continue;
            }
            if let Some(rt) = GLOBAL_RUNTIME.try_lock_cpu(i) {
                let score = placement_score(placement_load(&rt), smt_siblings(i), busy);
                drop(rt);
                if score < best_score {
                    best_score = score;
                    best = i;
                    if spread {
                        best_core = crate::eclipse_rules::core_busy(i, smt_siblings(i), sleeping);
                    }
                } else if score == best_score && spread {
                    let core = crate::eclipse_rules::core_busy(i, smt_siblings(i), sleeping);
                    if core < best_core {
                        best = i;
                        best_core = core;
                    }
                }
            }
        }
        // A mask whose CPUs are all still offline used to `force` that cold
        // CPU here and poison a 2.6 MiB stack with interrupts off. Park on a
        // CPU that is already looping; affinity keeps the task from running
        // there, and the target steals it on the way in.
        best = park_cpu_if_cold(best, executor_ready_mask());
        (GLOBAL_RUNTIME.force(best), best)
    };
    crate::diag::diag_lock(runtime).add_task_ranked(priority, future, affinity, rank);
    // A new task is born `notified` on `target_cpu`'s queue, which is the same
    // situation as a wake: if that CPU is halted it would not notice until its
    // next tick, and if it is busy the new task would not get to run until the
    // occupying thread's timeslice expired. A freshly `fork`ed child waiting out
    // 20 ms before its first instruction is a large part of why launching a
    // command feels slow, so it gets the same treatment as any other wake.
    request_resched(target_cpu as u8);
}

/// check whether the running coroutine of current cpu time out, if yes, we will
/// switch to currrent cpu runtime that would create a new executor to run other
/// coroutines.
pub fn handle_timeout() {
    debug!("handle kernel timeout");
    super::run_with_intr_saved_off! {
        sched_yield()
    }
}

/// 运行executor.run()
///
/// # Safety
///
/// `executor_addr` must name the pinned executor owned by this CPU's runtime,
/// with an exclusive resume claim. The runtime keeps its owner alive until
/// execution has switched off this stack.
#[unsafe(no_mangle)]
pub(crate) unsafe extern "C" fn run_executor(executor_addr: usize) -> ! {
    let p = unsafe { &*(executor_addr as *const Executor) };
    p.run();
    // Weak executor may return
    let runtime = get_current_runtime();
    let executor_cx = p.context.get_context();
    let runtime_cx = runtime.get_context();
    debug!("executor all done! switch {} -> idle", p.id());
    drop(runtime);
    switch(executor_cx as _, runtime_cx as _);
    unreachable!();
}

/// Whether a stack pointer sitting on the executor stack based at `base` is in
/// trouble: less than `low_water` bytes of usable depth left, or already out
/// of the usable region and into one of its guards.
///
/// One function because the question was answered three times and the answers
/// had drifted. [`classify_stack_ptr`] counts `sp == base` as inside the stack;
/// [`check_current_executor_stack_proximity`] treats it as danger and names the
/// bottom and top guards; and [`irq_should_skip_heavy_work`] — the only one of
/// the three that *prevents* anything rather than reporting it — asked
/// `sp > base && sp < base + STACK_SIZE && sp - base < threshold`, which is
/// none of the guards and not the base edge either. So the narrowest answer
/// was the one deciding whether to dispatch another `Box<dyn Fn>` on a stack
/// that had already left its usable range.
///
/// Layout: `[bottom guard GUARD_SIZE][usable STACK_SIZE][top guard TOP_GUARD_SIZE]`.
pub(crate) fn stack_in_danger(sp: usize, base: usize, low_water: usize) -> bool {
    use crate::{GUARD_SIZE, STACK_SIZE, TOP_GUARD_SIZE};
    if sp < base {
        // Below the usable base. Inside the bottom guard the stack has already
        // escaped: a large `sub rsp` can step over the unmapped guard pages
        // without touching one, so no #PF fires and the next write lands in
        // the neighbour's heap. Further down than the guard is somebody else's
        // memory and not this stack's business.
        return sp >= base.saturating_sub(GUARD_SIZE);
    }
    let top = base.saturating_add(STACK_SIZE);
    // `sp == top` is an empty stack, not the top guard: the stack grows down,
    // so the bytes in use are `[sp, top)` and none of them is above `top`.
    // `executor_entry` holds exactly that value for the two instructions
    // between its `pop rdi` and `call run_executor`, and an interrupt landing
    // there panicked a real machine with "COROUTINE STACK NEAR OVERFLOW ...
    // remaining=2097152 bytes", the whole stack still free.
    if sp > top {
        // In the top guard, i.e. the executor above is growing down into it.
        return sp < top.saturating_add(TOP_GUARD_SIZE);
    }
    // Inside the usable stack. `sp - base` is what is left, and `sp == base`
    // means nothing is: the `>` this used to be excluded the single most
    // dangerous value the pointer can hold.
    sp - base < low_water
}

/// [diag] IRQ hook: panic loudly if the currently-running executor's
/// RSP has grown within `STACK_LOW_WATER_MARK` of its stack base.
///
/// The canary check (`check_current_executor_canary`) only fires once the
/// very bottom of the stack allocation is overwritten, by which point the
/// heap below it is already corrupted. Checking RSP proximity catches a
/// near-overflow *before* any heap object is touched: if the faulting frame
/// in the new requirement (lunarbar null-READ, `[rsp0]=0x13406`) was produced
/// by a stack that had not yet touched the canary, this check would have
/// panicked cleanly on a preceding IRQ.
///
/// Only meaningful when `rsp` is an executor kernel stack pointer (caller
/// should pass a ring-0 trap-frame RSP). Under `hard_guard`,
/// `canary_intact` is always true — this proximity check is the early
/// warning before the unmapped guard #PF.
///
/// When `current_executor` is `None` (idle), still tests whether `rsp` lies
/// on any live strong/weak executor stack on this CPU.
///
/// `try_lock` everywhere: runs in hard IRQ context.
pub fn check_current_executor_stack_proximity(rsp: usize) {
    /// Panic threshold: remaining depth below this is seconds from a silent
    /// heap clobber. Raised 32→128 KiB after labwc/lunarbar still smashed
    /// past the old mark between 4 ms timer samples (`[rsp0]=0x13446`).
    const STACK_LOW_WATER_MARK: usize = 128 * 1024; // 128 KiB
    let cpu = crate::arch::cpu_id() as usize;
    if cpu >= MAX_CORE_NUM {
        return;
    }
    let Some(rt) = GLOBAL_RUNTIME.try_lock_cpu(cpu) else {
        return;
    };
    let in_danger = |base: usize| -> bool { stack_in_danger(rsp, base, STACK_LOW_WATER_MARK) };
    // Prefer the running executor; if idle, still test whether `rsp` sits on
    // any live executor stack (IRQ nesting after yield left current=None).
    let hit: Option<(usize, usize, usize)> = if let Some(ex) = rt.current_executor.as_ref() {
        in_danger(ex.stack_base()).then(|| (ex.id(), ex.task_id(), ex.stack_base()))
    } else {
        let mut found = None;
        if in_danger(rt.strong_executor.stack_base()) {
            found = Some((
                rt.strong_executor.id(),
                rt.strong_executor.task_id(),
                rt.strong_executor.stack_base(),
            ));
        } else {
            for slot in rt.weak_executors.iter() {
                if let Some(ex) = slot {
                    if in_danger(ex.stack_base()) {
                        found = Some((ex.id(), ex.task_id(), ex.stack_base()));
                        break;
                    }
                }
            }
        }
        found
    };
    if let Some((id, task, base)) = hit {
        drop(rt);
        let remaining = rsp.saturating_sub(base);
        panic!(
            "\n[stack-proximity] COROUTINE STACK NEAR OVERFLOW on CPU{}: executor id={} \
             task_id={} stack_base={:#x} rsp={:#x} remaining={} bytes — \
             less than {} KiB left / in bottom-guard or top-guard VA range\n",
            cpu,
            id,
            task,
            base,
            rsp,
            remaining,
            STACK_LOW_WATER_MARK / 1024,
        );
    }
}

/// Whether hard-IRQ work that walks heap-backed trait objects (xHCI
/// `EventListener::trigger`, graphic present, …) should be skipped this tick.
///
/// IRQs nest on the coroutine stack. When less than 128 KiB remains, another
/// `Box<dyn Fn>` dispatch is how desktop bring-up turned a near-overflow into
/// `rip=0x0` / `[rsp0]=0x13446` with `no current thread` on a later idle tick.
#[inline]
pub fn irq_should_skip_heavy_work() -> bool {
    /// Below this remaining depth, refuse HID poll / other deep IRQ work so
    /// the (soft or hard) guard stays intact. Raised from 64→128 KiB after
    /// labwc bring-up still smashed with the lower threshold.
    const HEAVY_SKIP_REMAINING: usize = 128 * 1024;
    let sp = crate::arch::stack_pointer();
    let cpu = crate::arch::cpu_id() as usize;
    if cpu >= MAX_CORE_NUM {
        return false;
    }
    let Some(rt) = GLOBAL_RUNTIME.try_lock_cpu(cpu) else {
        return false;
    };
    let near = |base: usize| -> bool { stack_in_danger(sp, base, HEAVY_SKIP_REMAINING) };
    // Prefer current; if idle (None), still skip heavy work when RSP sits in
    // the low-water zone of any live executor — that was the blind spot behind
    // `no current thread` + rip=0 after labwc smash.
    if let Some(ex) = rt.current_executor.as_ref() {
        return near(ex.stack_base());
    }
    if near(rt.strong_executor.stack_base()) {
        return true;
    }
    for slot in rt.weak_executors.iter() {
        if let Some(ex) = slot {
            if near(ex.stack_base()) {
                return true;
            }
        }
    }
    false
}

/// Sticky soft-smash / heap-corruption flag **per CPU**. A smash on one core
/// must not disable dyn dispatch on every other core (desktop limp).
static HEAP_SMASH_SUSPECTED: [AtomicBool; MAX_CORE_NUM] =
    [const { AtomicBool::new(false) }; MAX_CORE_NUM];

/// Record that a soft-smash / smashed fat-ptr was observed (trap or diag).
#[inline]
pub fn note_heap_smash_suspected() {
    let cpu = crate::arch::cpu_id() as usize;
    if cpu < MAX_CORE_NUM {
        HEAP_SMASH_SUSPECTED[cpu].store(true, Ordering::Relaxed);
    }
}

/// Whether this CPU has already suspected a heap smash this boot.
#[inline]
pub fn heap_smash_suspected() -> bool {
    let cpu = crate::arch::cpu_id() as usize;
    cpu < MAX_CORE_NUM && HEAP_SMASH_SUSPECTED[cpu].load(Ordering::Relaxed)
}

/// Where a fault pointer sits relative to one executor's stack layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StackPtrRegion {
    /// `[stack_base, stack_base + STACK_SIZE)` — usable coroutine stack.
    Usable,
    /// `[stack_base - GUARD_SIZE, stack_base)` — bottom hard/soft guard VA.
    BottomGuard,
    /// `[stack_base + STACK_SIZE, stack_base + STACK_SIZE + TOP_GUARD_SIZE)`.
    TopGuard,
}

impl StackPtrRegion {
    pub fn as_str(self) -> &'static str {
        match self {
            StackPtrRegion::Usable => "usable",
            StackPtrRegion::BottomGuard => "bottom-guard",
            StackPtrRegion::TopGuard => "top-guard",
        }
    }
}

/// One hit from [`attribute_fault_stack_ptrs`]: `addr` falls on this executor.
#[derive(Clone, Copy, Debug)]
pub struct StackAttrHit {
    pub cpu: usize,
    pub executor_id: usize,
    pub task_id: usize,
    pub stack_base: usize,
    pub region: StackPtrRegion,
}

/// Result of walking every executor (try_lock) for fault `rsp` / `rbp`.
#[derive(Clone, Copy, Debug)]
pub struct FaultStackAttr {
    pub rsp: Option<StackAttrHit>,
    pub rbp: Option<StackAttrHit>,
    /// CPUs whose runtime mutex was locked (skipped).
    pub cpus_skipped: usize,
    /// CPUs successfully walked.
    pub cpus_walked: usize,
    /// Executors examined across walked CPUs.
    pub executors_seen: usize,
}

fn classify_stack_ptr(addr: usize, base: usize) -> Option<StackPtrRegion> {
    use crate::{GUARD_SIZE, STACK_SIZE, TOP_GUARD_SIZE};
    // `base + STACK_SIZE` itself is the empty stack's pointer (see
    // `stack_in_danger`), so it is usable here as well.
    if addr >= base && addr <= base + STACK_SIZE {
        Some(StackPtrRegion::Usable)
    } else if addr >= base.saturating_sub(GUARD_SIZE) && addr < base {
        Some(StackPtrRegion::BottomGuard)
    } else if addr > base + STACK_SIZE && addr < base + STACK_SIZE + TOP_GUARD_SIZE {
        Some(StackPtrRegion::TopGuard)
    } else {
        None
    }
}

/// Walk all executors on all CPUs (`try_lock` only) and report whether fault
/// `rsp` / `rbp` fall in usable stack, bottom/top guard VA, or outside all.
///
/// Proves soft-smash attribution: truncated `[rsp]=0x13446` with hard guards
/// installed and no `[stack-guard] #PF` means either an in-stack buffer smash
/// (rsp still in usable) or heap/fn-ptr corruption (rsp outside every stack).
pub fn attribute_fault_stack_ptrs(rsp: usize, rbp: usize) -> FaultStackAttr {
    let mut out = FaultStackAttr {
        rsp: None,
        rbp: None,
        cpus_skipped: 0,
        cpus_walked: 0,
        executors_seen: 0,
    };
    let online = num_online_cpus().min(MAX_CORE_NUM);
    for cpu in 0..online {
        let Some(rt) = GLOBAL_RUNTIME.try_lock_cpu(cpu) else {
            out.cpus_skipped += 1;
            continue;
        };
        out.cpus_walked += 1;
        let mut consider = |base: usize, id: usize, task: usize| {
            out.executors_seen += 1;
            if out.rsp.is_none() {
                if let Some(region) = classify_stack_ptr(rsp, base) {
                    out.rsp = Some(StackAttrHit {
                        cpu,
                        executor_id: id,
                        task_id: task,
                        stack_base: base,
                        region,
                    });
                }
            }
            if out.rbp.is_none() {
                if let Some(region) = classify_stack_ptr(rbp, base) {
                    out.rbp = Some(StackAttrHit {
                        cpu,
                        executor_id: id,
                        task_id: task,
                        stack_base: base,
                        region,
                    });
                }
            }
        };
        consider(
            rt.strong_executor.stack_base(),
            rt.strong_executor.id(),
            rt.strong_executor.task_id(),
        );
        for slot in rt.weak_executors.iter() {
            if let Some(ex) = slot {
                consider(ex.stack_base(), ex.id(), ex.task_id());
            }
        }
        // Both found — no need to walk further CPUs.
        if out.rsp.is_some() && out.rbp.is_some() {
            break;
        }
    }
    out
}

/// True when there is no current executor on this CPU (idle IRQ path).
#[inline]
pub fn irq_on_idle_executor() -> bool {
    let cpu = crate::arch::cpu_id() as usize;
    if cpu >= MAX_CORE_NUM {
        return true;
    }
    let Some(rt) = GLOBAL_RUNTIME.try_lock_cpu(cpu) else {
        // Lock held — treat as unknown; do not force-skip.
        return false;
    };
    rt.current_executor.is_none()
}

/// Compatibility entry point for the retired stack-top heuristic.
///
/// A Rust function's current RSP can point at locals or alignment padding, not
/// a return address. A zero there is not evidence of corruption and must not
/// suppress timer callbacks. Known return slots are checked by `spine_verify`.
#[inline]
pub fn current_stack_top_looks_null() -> bool {
    false
}

/// Skip *all* heap-backed dyn dispatch from `timer_tick` / idle IRQ:
/// near-overflow on the current coroutine, OR soft-smash / fat-ptr smash
/// already sticky-noted (do not keep calling through a half-smashed heap).
#[inline]
pub fn irq_should_skip_dyn_dispatch() -> bool {
    if irq_should_skip_heavy_work() {
        return true;
    }
    // Once smash is suspected, skip every tick — not only idle. Continuing
    // timer `Box<dyn Fn>` work after `[rsp]=0x13446` is how a second #PF
    // cascades inside the same callback pass.
    if heap_smash_suspected() {
        return true;
    }
    false
}

/// [diag] Timer-IRQ hook: panic loudly if the currently-running executor's
/// stack canary has been clobbered.
///
/// The coroutine stacks are guard-page-less heap allocations; an overflow
/// (runaway recursion, oversized stack frame chain) writes silently into
/// neighbouring heap allocations and surfaces later as wild corruption that is
/// near-impossible to attribute (the `/proc/self/exe` self-reference bug cost
/// exactly that hunt — see docs/README-crash-repro.md). The canary at the
/// stack base is written at executor creation; any deep overflow passes
/// through it, so a per-tick check bounds the damage window to ~4 ms and
/// names the executor instead of leaving mystery corruption.
///
/// Also scans strong + weak executors when `current_executor` is `None`
/// (idle): that was the blind spot behind `no current thread` + smash residue
/// after labwc/lunarbar overflowed on a previous tick.
///
/// `try_lock` everywhere: this runs in hard IRQ context — if the interrupted
/// code holds the runtime lock we simply skip this tick's check.
pub fn check_current_executor_canary() {
    let cpu = crate::arch::cpu_id() as usize;
    if cpu >= MAX_CORE_NUM {
        return;
    }
    let Some(rt) = GLOBAL_RUNTIME.try_lock_cpu(cpu) else {
        return;
    };
    // Idle / between polls: still verify every live executor on this CPU.
    if rt.current_executor.is_none() {
        if !rt.strong_executor.canary_intact() {
            let id = rt.strong_executor.id();
            drop(rt);
            panic!(
                "\n[stack-canary] COROUTINE STACK OVERFLOW on CPU{}: strong executor id={} \
                 (idle — canary clobbered; heap may already be corrupt)\n",
                cpu, id,
            );
        }
        for slot in rt.weak_executors.iter() {
            if let Some(ex) = slot {
                if !ex.canary_intact() {
                    let id = ex.id();
                    drop(rt);
                    panic!(
                        "\n[stack-canary] COROUTINE STACK OVERFLOW on CPU{}: weak executor id={} \
                         (idle — canary clobbered; heap may already be corrupt)\n",
                        cpu, id,
                    );
                }
            }
        }
        return;
    }
    let Some(ex) = rt.current_executor.as_ref() else {
        return;
    };
    if !ex.canary_intact() {
        let (id, base, task) = (ex.id(), ex.stack_base(), ex.task_id());
        drop(rt);
        panic!(
            "\n[stack-canary] COROUTINE STACK OVERFLOW on CPU{}: executor id={} \
             task_id={} stack_base={:#x} — canary clobbered; a kernel call chain \
             ran off the guard-page-less coroutine stack into the heap\n",
            cpu, id, task, base,
        );
    }
}

/// Deepest coroutine-stack use ever observed at a park, in bytes from the
/// top of the usable stack. Sampled in [`sched_yield`] — the IRQ frame of a
/// timer preempt is on the executor stack too, so this is a realistic high
/// water mark for the kernel call chains under a poll. The number that
/// decides whether `STACK_SIZE` can come down.
static STACK_HIGH_WATER: AtomicUsize = AtomicUsize::new(0);

/// `(bytes used at the deepest observed park, STACK_SIZE)`.
pub fn stack_high_water() -> (usize, usize) {
    (
        STACK_HIGH_WATER.load(Ordering::Relaxed),
        crate::executor::STACK_SIZE,
    )
}

#[inline]
pub(crate) fn note_stack_depth(used: usize) {
    let mut cur = STACK_HIGH_WATER.load(Ordering::Relaxed);
    while used > cur {
        match STACK_HIGH_WATER.compare_exchange_weak(
            cur,
            used,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => break,
            Err(v) => cur = v,
        }
    }
}

/// switch to runtime, which would select an appropriate executor to run.
pub fn sched_yield() {
    park_current(false);
}

/// [`sched_yield`] from the middle of a poll that has nothing to do until
/// its CPU is kicked ([`kick_weak_turn`]): a thread waiting for what
/// another process will send, whose arrival kicks.
///
/// What it changes is what the CPU does when it runs out of other work. A
/// frame parked with [`sched_yield`] is given a turn then, every time, and
/// the CPU never halts while one is parked. A frame parked here lets it
/// halt, and is given its turn when the kick comes, and once after every
/// halt whatever ended it (so a deadline is looked at, at the latest, an
/// idle tick late). With other work on the CPU the two are the same.
///
/// The caller looks for what it waits for after it has made sure the kick
/// will come and before it calls this: a kick that comes in between is
/// kept, and the turn given at once.
/// Nanoseconds the polls of the executor this CPU runs have spent parked
/// mid-poll ([`sched_yield`], [`sched_yield_until_kicked`]), since it was
/// made; 0 with no executor. Read before and after one poll, the difference
/// is how long that poll was away from the CPU.
///
/// What charges a poll's span as CPU time takes that out. The CPU ran other
/// polls meanwhile, or halted, and counted that already: a kernel task that
/// waited seconds for a served disk put seconds more than the wall clock
/// into its CPU's system time, and `/proc/stat`, whose idle column never
/// goes back, then read that CPU 100 % busy for as long again.
pub fn current_poll_parked_ns() -> u64 {
    get_current_runtime()
        .current_executor
        .as_ref()
        .map_or(0, |executor| executor.parked_ns())
}

pub fn sched_yield_until_kicked() {
    park_current(true);
}

fn park_current(waits_kick: bool) {
    // A wake this poll kept for itself (`SCHED=eclipse` rule 1) is not taken
    // by a poll that parks half way: send it before the CPU goes elsewhere.
    crate::eclipse_rules::poll_parked();
    let runtime = get_current_runtime();
    if let Some(executor) = runtime.current_executor.as_ref() {
        // [null-exec guard] Only the executor itself may park itself. If the
        // current rsp is NOT on this executor's stack, this call came from an
        // IRQ that landed inside the runtime's resume/return window (executor
        // announced in `current_executor` but control still on the runtime
        // stack). Parking from here would save a runtime-stack rsp into the
        // executor's context cell AND double-consume the runtime's own parked
        // frame — both halves of the ret-to-0 crash. Refuse; the lost
        // timeslice event is harmless.
        if !executor.stack_contains(current_sp()) {
            use core::sync::atomic::{AtomicUsize, Ordering};
            static REPORTS: AtomicUsize = AtomicUsize::new(0);
            let n = REPORTS.fetch_add(1, Ordering::Relaxed);
            if n < 16 {
                error!(
                    "[park-foreign] sched_yield on CPU{} rsp={:#x} outside \
                     current executor id={} stack base {:#x} — IRQ hit the \
                     runtime resume/return window; refusing the park \
                     (report {}/16)",
                    crate::arch::cpu_id(),
                    current_sp(),
                    executor.id(),
                    executor.stack_base(),
                    n + 1
                );
            }
            return;
        }
        // `stack_contains` passed above, so the subtraction cannot wrap.
        note_stack_depth(executor.stack_base() + crate::executor::STACK_SIZE - current_sp());
        let executor_cx = executor.context.get_context();
        debug!("switch {} -> idle", executor.id());
        let runtime_cx = runtime.get_context();
        // Said on the executor that parks, which is the one the runtime
        // keeps among its weak ones until the poll frozen here is over.
        if waits_kick {
            executor.set_waits_kick(true);
        }
        // The interrupt state goes with the frozen poll, not with the CPU.
        // `switch` saves registers, not `DAIF`/`IF`/`sstatus.SIE`: the frame
        // came back with whatever the code that took it up had, and that is
        // the runtime's loop or a halt, masked as often as not. A system call
        // that parks here (every `SyncWait`: a served file system, a served
        // block device, a driver in another process) then went on masked
        // from the middle of its body, which is meant to run open -- and a
        // masked CPU takes no TLB-shootdown IPI. Spinning there on a lock
        // that does not pump the shootdown queue (the vendored filesystems'
        // `spin` locks) left the initiator waiting with no end:
        // `[tlb-shootdown] WEDGED ack wait ... pending=0x1` on aarch64 and
        // riscv64, which have no NMI to fall back on.
        drop(runtime);
        // So do the `spin` locks the frozen poll holds (`lock::spin_lock_depth`,
        // what fault containment asks before it abandons a poll): they are
        // the frame's, and whatever this CPU runs until the frame is taken
        // up again must not be refused containment for them.
        let held = lock::take_spin_lock_depth();
        // And the kernel locks it holds (`lock::lock_depth`), with the
        // interrupt state the first of them found, which every lock this CPU
        // takes and lets go of meanwhile must neither count nor restore.
        let kernel_held = lock::take_lock_depth();
        let parked_at = now_ns();
        keeping_interrupt_state(|| switch(executor_cx, runtime_cx));
        let taken_up_at = now_ns();
        lock::give_lock_depth(kernel_held);
        lock::give_spin_lock_depth(held);
        // Taken up again, by the runtime that parked it and so on the same
        // CPU, with this executor as its current one.
        if let Some(executor) = get_current_runtime().current_executor.as_ref() {
            if waits_kick {
                executor.set_waits_kick(false);
            }
            // The time away is not this poll's: see `current_poll_parked_ns`.
            if let (Some(from), Some(to)) = (parked_at, taken_up_at) {
                executor.note_parked(to.saturating_sub(from));
            }
        }
    }
}

/// Run `f` -- a switch away from this frame and back -- and give the frame
/// the interrupt state it had before, whatever the code that resumed it had.
#[inline(always)]
fn keeping_interrupt_state<R>(f: impl FnOnce() -> R) -> R {
    let was_on = crate::arch::intr_get();
    let r = f();
    if was_on {
        crate::arch::intr_on();
    } else {
        crate::arch::intr_off();
    }
    r
}

#[cfg(test)]
mod sync_wake_quiet_tests {
    use super::sync_wake_is_quiet;

    /// Only a wake of a task on the waker's own CPU, inside the scope, with no
    /// real-time rank live, is kept from asking for the CPU.
    #[test]
    fn only_a_local_wake_inside_the_scope_is_quiet() {
        assert!(sync_wake_is_quiet(1, 1, 1, false));
        assert!(!sync_wake_is_quiet(1, 1, 0, false), "outside the scope");
        assert!(!sync_wake_is_quiet(2, 1, 1, false), "another CPU's task");
        assert!(
            !sync_wake_is_quiet(1, 1, 1, true),
            "a real-time rank is live"
        );
    }
}

#[cfg(test)]
mod park_interrupt_tests {
    use super::keeping_interrupt_state;

    #[test]
    fn a_parked_poll_is_resumed_with_the_interrupt_state_it_parked_with() {
        let _restore = crate::InterruptGuard::new(crate::arch::intr_get());
        // Parked open, resumed by a runtime loop that runs masked: the system
        // call it froze goes on open, able to take the shootdown IPI.
        crate::arch::intr_on();
        keeping_interrupt_state(crate::arch::intr_off);
        assert!(crate::arch::intr_get());
        // Parked masked (a caller that wants that), resumed open: masked.
        crate::arch::intr_off();
        keeping_interrupt_state(crate::arch::intr_on);
        assert!(!crate::arch::intr_get());
    }
}

/// The stack pointer of the caller's frame.
#[inline(always)]
fn current_sp() -> usize {
    let sp: usize;
    #[cfg(target_arch = "x86_64")]
    unsafe {
        core::arch::asm!("mov {}, rsp", out(reg) sp, options(nomem, nostack, preserves_flags))
    };
    #[cfg(target_arch = "riscv64")]
    unsafe {
        core::arch::asm!("mv {}, sp", out(reg) sp, options(nomem, nostack, preserves_flags))
    };
    #[cfg(target_arch = "aarch64")]
    unsafe {
        core::arch::asm!("mov {}, sp", out(reg) sp, options(nomem, nostack, preserves_flags))
    };
    sp
}

fn fault_cpu_id() -> usize {
    // An exception can interrupt the kernel while GS still belongs to userspace.
    lock::current_cpu_id_via_apic() as usize
}

fn stack_abandonable(
    sp: usize,
    base: usize,
    canary_intact: bool,
    scheduler_critical: bool,
) -> bool {
    !scheduler_critical && (base..base + crate::STACK_SIZE).contains(&sp) && canary_intact
}

fn executor_stack_abandonable(executor: &Executor, sp: usize) -> bool {
    let critical = executor.is_scheduler_critical();
    stack_abandonable(
        sp,
        executor.stack_base(),
        !critical && executor.canary_intact(),
        critical,
    )
}

/// Whether the coroutine running on this CPU can be abandoned right now.
///
/// True only when this CPU is inside `Executor::run`'s `task.poll`, standing on
/// that executor's own stack, with the stack's overflow canary still intact.
/// The last condition matters: a canary that is already clobbered means the
/// neighbouring heap has been overwritten, and no amount of task-level recovery
/// makes such a kernel safe to keep running.
/// Checkout and post-poll bookkeeping are also excluded: abandoning them can
/// orphan a borrowed task or permanently leak an untracked queue/cursor lock.
///
/// Answers `false` rather than blocking if this CPU's runtime is locked — the
/// callers are panic paths, where spinning on a lock is how a diagnosable fault
/// turns into a silent freeze.
pub fn current_task_abandonable() -> bool {
    let cpu = fault_cpu_id();
    if cpu >= MAX_CORE_NUM {
        return false;
    }
    let Some(runtime) = GLOBAL_RUNTIME.try_lock_cpu(cpu) else {
        return false;
    };
    let Some(executor) = runtime.current_executor.as_ref() else {
        return false;
    };
    executor.is_polling() && executor_stack_abandonable(executor, current_sp())
}

/// Abandon the coroutine running on this CPU and hand the core back to the
/// scheduler. **Does not return** when it succeeds.
///
/// This is the escape hatch behind `zcore::oops`: a kernel fault taken while
/// servicing one task should cost that task, not the machine. The task is
/// retired (never polled again, its future leaked — see `Task::abandon`) and
/// the executor is marked killed, so when the runtime regains control it
/// replaces this executor with a fresh one and drops the abandoned stack
/// instead of ever resuming it. Everything the aborted call chain owned —
/// heap allocations, `Arc` references, lock guards it will now never release —
/// leaks with it. That is the deliberate trade: bounded leakage per contained
/// fault, in exchange for the other processes on the machine surviving.
///
/// Returns `false` (having changed nothing) when the coroutine cannot be
/// abandoned, so the caller can fall back to halting.
///
/// # Safety
///
/// The caller must be a fault/panic path standing on the coroutine's own stack,
/// with interrupts disabled, holding no kernel lock, and it must not touch any
/// state owned by the abandoned call chain afterwards.
/// Whether a fault on this CPU can be isolated by discarding the whole
/// executor (the idle/scheduler case, where there is no task to blame).
///
/// True when the faulting frames really are on the current executor's own
/// stack and it is NOT inside a poll. A damaged soft canary disqualifies this
/// path too: discarding a stack cannot repair neighbouring heap corruption.
pub fn current_executor_abandonable() -> bool {
    let cpu = fault_cpu_id();
    if cpu >= MAX_CORE_NUM {
        return false;
    }
    let Some(runtime) = GLOBAL_RUNTIME.try_lock_cpu(cpu) else {
        return false;
    };
    let Some(executor) = runtime.current_executor.as_ref() else {
        return false;
    };
    !executor.is_polling() && executor_stack_abandonable(executor, current_sp())
}

/// Discard the executor running on this CPU and hand the core back to the
/// scheduler. **Does not return** when it succeeds.
///
/// The idle half of [`abandon_current_task`]: a null-range fault taken on an
/// executor's stack *between* polls has no future to retire, so the task path
/// refuses and the machine used to halt — even though nothing was in flight and
/// the core was recoverable. Here the executor itself is retired: `killed()`
/// becomes true so the runtime drops it instead of resuming its corrupt stack,
/// and `force_replace` makes the runtime build a fresh one rather than switching
/// straight back in.
///
/// # Safety
///
/// Must be called from the fault path on the faulting CPU, with interrupts off
/// and no kernel lock held, standing on the executor's own stack.
/// Whether the executor on this CPU owns the stack `fault_sp` points into.
///
/// For faults taken on a **different** stack than the one that failed: a `#DF`
/// or `#GP` is delivered on its own IST stack, so `current_sp()` says nothing
/// about which coroutine died. The arch trap entry stashes the faulting frame
/// (`kstats::current_fault_rsp`) and this answers from that instead. The caller
/// must supply CURRENT trap provenance, not historical diagnostic registers.
pub fn fault_sp_abandonable(fault_sp: usize) -> bool {
    let cpu = fault_cpu_id();
    if cpu >= MAX_CORE_NUM {
        return false;
    }
    let Some(runtime) = GLOBAL_RUNTIME.try_lock_cpu(cpu) else {
        return false;
    };
    let Some(executor) = runtime.current_executor.as_ref() else {
        return false;
    };
    executor_stack_abandonable(executor, fault_sp)
}

/// Discard the executor that owns `fault_sp` and hand the core back to the
/// scheduler. **Does not return** when it succeeds.
///
/// Unlike [`abandon_current_executor`] this does NOT require standing on the
/// dying stack, because the caller may be on an IST stack (`#DF`/`#GP`). The
/// switch saves our current SP into the abandoned executor's context slot —
/// harmless, since that executor is never resumed — and loads the runtime's,
/// which lives on its own stack. Leaving the IST stack mid-use is fine: the CPU
/// resets it to its top on every exception entry.
///
/// # Safety
///
/// Fault path, interrupts off, no kernel lock held. `fault_sp` must be the SP
/// captured from the currently active faulting frame, not an earlier trap.
pub unsafe fn abandon_executor_for_sp(fault_sp: usize) -> bool {
    abandon_executor_stack(Some(fault_sp), None, || {})
}

/// Discard an idle executor on its own stack, only with an intact canary.
///
/// # Safety
/// Interrupts must be disabled, no kernel lock held, and the abandoned chain
/// must never be accessed again.
pub unsafe fn abandon_current_executor() -> bool {
    abandon_executor_stack(None, Some(false), || {})
}

/// Retire the currently polled task and leave its executor stack permanently.
///
/// # Safety
/// Interrupts must be disabled, no kernel lock held, and the abandoned chain
/// must never be accessed again.
pub unsafe fn abandon_current_task() -> bool {
    abandon_executor_stack(None, Some(true), || {})
}

/// Abandon the whole executor call chain, cleaning up CPU-local trap state only
/// after retirement succeeds and immediately before the nonreturning switch.
///
/// `None` requires standing on the executor stack. `Some(sp)` permits an IST
/// caller, but only with stack provenance from its currently active trap.
///
/// # Safety
/// Interrupts must be disabled and no kernel lock held. `before_switch` must
/// return normally without changing executor ownership or enabling interrupts.
/// No state owned by the abandoned chain may subsequently be accessed.
pub unsafe fn abandon_executor_chain(
    fault_sp: Option<usize>,
    before_switch: impl FnOnce(),
) -> bool {
    abandon_executor_stack(fault_sp, None, before_switch)
}

unsafe fn abandon_executor_stack(
    fault_sp: Option<usize>,
    polling: Option<bool>,
    before_switch: impl FnOnce(),
) -> bool {
    let cpu = fault_cpu_id();
    if cpu >= MAX_CORE_NUM {
        return false;
    }
    let Some(runtime) = GLOBAL_RUNTIME.try_lock_cpu(cpu) else {
        return false;
    };
    let Some(executor) = runtime.current_executor.clone() else {
        return false;
    };
    if polling.is_some_and(|required| executor.is_polling() != required)
        || !executor_stack_abandonable(&executor, fault_sp.unwrap_or_else(current_sp))
    {
        return false;
    }
    let retired = if executor.is_polling() {
        executor.abandon_current_task()
    } else {
        executor.abandon_idle_executor()
    };
    if !retired {
        return false;
    }
    // `is_running_future()` is deliberately left true: on the far side of the
    // switch, `run_until_idle` reads it to decide that this executor was
    // interrupted mid-poll and must be replaced by a fresh one rather than
    // resumed. `killed()` (now true) is what keeps it from ever being resumed
    // as a weak executor, and what makes the runtime drop it — freeing the
    // stack we are about to leave.
    let executor_cx = executor.context.get_context();
    let runtime_cx = runtime.get_context();
    drop(runtime);
    drop(executor);
    before_switch();
    switch(executor_cx, runtime_cx);
    unreachable!("abandoned executor was resumed");
}

pub(crate) fn switch(from_ctx: usize, to_ctx: usize) {
    unsafe {
        crate::arch::switch(from_ctx as _, to_ctx as _);
    }
}

/// return runtime `MutexGuard` of current cpu.
pub(crate) fn get_current_runtime() -> MutexGuard<'static, ExecutorRuntime> {
    let id = crate::arch::cpu_id() as usize;
    assert!(
        id < MAX_CORE_NUM,
        "cpu_id {} out of range (MAX_CORE_NUM={})",
        id,
        MAX_CORE_NUM
    );
    // Forcing is correct: this CPU owns its slot, and the first entry into
    // the scheduler loop is exactly where the runtime should come to exist.
    crate::diag::diag_lock(GLOBAL_RUNTIME.force(id))
}

/// What an `ExecutorRuntime` is when it is built, and what a mid-poll
/// preemption does to it; see the module docs.
#[cfg(test)]
mod runtime_birth_tests;

/// Lo que contestan las sondas en una CPU sin runtime; ver las notas del
/// modulo.
#[cfg(test)]
mod probe_tests;

/// `Executor::run` itself, driven on the host; see the module docs.
#[cfg(test)]
mod run_loop_tests;

/// Las mismas sondas con un runtime detras; ver las notas del modulo.
#[cfg(test)]
mod with_runtime_tests;

/// Donde nace una tarea y quien va a por ella; ver las notas del modulo.
#[cfg(test)]
mod placement_tests;

#[cfg(test)]
mod containment_tests {
    use super::*;

    #[test]
    fn every_containment_path_requires_an_intact_canary_and_its_own_stack() {
        const BASE: usize = 0x1000_0000;
        for sp in [BASE, BASE + 8, BASE + crate::STACK_SIZE - 1] {
            assert!(stack_abandonable(sp, BASE, true, false));
            assert!(
                !stack_abandonable(sp, BASE, false, false),
                "idle and fault-SP paths must not bypass the soft-canary gate"
            );
        }
        for sp in [0, BASE - 1, BASE + crate::STACK_SIZE] {
            assert!(!stack_abandonable(sp, BASE, true, false));
            assert!(!stack_abandonable(sp, BASE, false, false));
        }
    }

    #[test]
    fn scheduler_critical_metadata_excludes_all_containment_paths() {
        const BASE: usize = 0x1000_0000;
        let sp = BASE + crate::STACK_SIZE / 2;
        assert!(stack_abandonable(sp, BASE, true, false));
        assert!(
            !stack_abandonable(sp, BASE, true, true),
            "an intact stack does not make checkout/bookkeeping safe to abandon"
        );
        assert!(!stack_abandonable(sp, BASE, false, true));
        assert!(!stack_abandonable(BASE - 1, BASE, true, true));
    }

    #[test]
    fn refused_abandonment_does_not_run_chain_cleanup() {
        let _guard = resched_test_lock();
        let cleaned = core::cell::Cell::new(false);
        // Host tests never enter an executor; this must decline before cleanup
        // rather than clearing a timer nesting depth whose caller will return.
        assert!(!unsafe { abandon_executor_chain(None, || cleaned.set(true)) });
        assert!(!cleaned.get());
    }
}

#[allow(dead_code)]
// Just for debug
pub fn get_current_executor_id() -> (usize, usize) {
    let runtime = get_current_runtime();
    if let Some(executor) = runtime.current_executor.as_ref() {
        (executor.id(), executor.task_id())
    } else {
        (0, 0)
    }
}

/// The cross-CPU half of the scheduler had no tests for a long time: CI used
/// to exercise a sibling pristine upstream tree
/// (`vendor/preemptive-scheduler`) while the kernel linked this fork through
/// the workspace `[patch]`. That duplicate is gone; this is the only
/// `executor` crate, and these tests cover the placement / affinity decisions
/// the machine actually runs.
///
/// What is testable here is the *deciding*, which is where the bugs were: who
/// gets woken when a task cannot run where it landed, and where a task with an
/// affinity mask is born. Those choices are pure functions of (mask, ready set,
/// sleeping set) — made so deliberately, for the same reason the IPI module
/// grew its `..._on(me)` entry points: on the host `cpu_id()` is hardwired to
/// `0` and the CPU masks are globals, so the only way to ask "what would you do
/// on a four-CPU machine?" is to hand the machine over as an argument.
#[cfg(test)]
mod affinity_tests {
    use super::*;

    /// Bitmask from a list of CPU ids, so the tests read as sets of CPUs.
    fn cpus(ids: &[usize]) -> u64 {
        ids.iter().fold(0u64, |m, &i| m | (1u64 << i))
    }

    const NOBODY: u64 = 0;

    // ── who gets kicked ────────────────────────────────────────────────────

    #[test]
    fn the_cpu_kicked_is_one_that_is_actually_running_its_executor() {
        // Pinned to CPUs 1 and 3, woken on CPU 0, and only CPU 3 has entered
        // its executor loop. Kicking the lowest *allowed* CPU picks 1, which is
        // not looking at any run queue, and CPU 3 — the only CPU that can run
        // this task — is never told.
        assert_eq!(
            pick_affinity_kick_target(cpus(&[1, 3]), 0, cpus(&[0, 3]), NOBODY),
            Some(3)
        );
    }

    #[test]
    fn a_sleeping_cpu_is_preferred_because_it_answers_in_ipi_time() {
        // 1 and 2 are both allowed and both ready; 2 is halted, so it can be
        // woken straight out of `hlt` instead of waiting for 1 to take a trap.
        assert_eq!(
            pick_affinity_kick_target(cpus(&[1, 2]), 0, cpus(&[0, 1, 2]), cpus(&[2])),
            Some(2)
        );
    }

    #[test]
    fn the_high_water_mark_only_ever_rises() {
        let _g = resched_test_lock();
        let before = STACK_HIGH_WATER.load(Ordering::SeqCst);
        note_stack_depth(before + 4096);
        assert_eq!(stack_high_water().0, before + 4096);
        note_stack_depth(before + 1);
        assert_eq!(
            stack_high_water().0,
            before + 4096,
            "a shallower park lowered it"
        );
        assert_eq!(stack_high_water().1, crate::executor::STACK_SIZE);
    }

    #[test]
    fn equally_loaded_victims_are_probed_in_a_different_order_per_thief() {
        // The scan's tie-break. With four CPUs each holding two tasks, every
        // idle thief used to sort to [0,1,2,3] and pile onto CPU 0's lock.
        let online = 4;
        let order = |thief: usize| {
            let distance = |cpu: usize| (cpu + online - thief) % online;
            let mut c: alloc::vec::Vec<(usize, usize)> = (0..online)
                .filter(|&c| c != thief)
                .map(|c| (c, 2))
                .collect();
            c.sort_unstable_by(|a, b| {
                b.1.cmp(&a.1)
                    .then_with(|| distance(a.0).cmp(&distance(b.0)))
            });
            c.into_iter()
                .map(|(c, _)| c)
                .collect::<alloc::vec::Vec<_>>()
        };
        assert_eq!(order(0), alloc::vec![1, 2, 3]);
        assert_eq!(order(1), alloc::vec![2, 3, 0]);
        assert_eq!(order(3), alloc::vec![0, 1, 2]);
        // Load still comes first: a richer victim beats a nearer one.
        let thief = 0;
        let distance = |cpu: usize| (cpu + online - thief) % online;
        let mut c = alloc::vec![(1usize, 1usize), (3, 5), (2, 1)];
        c.sort_unstable_by(|a, b| {
            b.1.cmp(&a.1)
                .then_with(|| distance(a.0).cmp(&distance(b.0)))
        });
        assert_eq!(c[0].0, 3);
    }

    #[test]
    fn a_cold_cpu_is_not_where_the_spawner_builds_a_runtime() {
        // CPU 2 is the affinity home but has not entered its executor. Building
        // its stack from the spawner holds interrupts off across a 2.6 MiB
        // poison. The boot CPU is already looping and can hold the task.
        assert_eq!(park_cpu_if_cold(2, cpus(&[0])), 0);
        // Already in the loop: keep it. `force` is then idempotent.
        assert_eq!(park_cpu_if_cold(2, cpus(&[0, 2])), 2);
        // Nobody is ready. There is no other queue to borrow.
        assert_eq!(park_cpu_if_cold(2, 0), 2);
        assert_eq!(park_cpu_if_cold(0, cpus(&[0])), 0);
    }

    /// The placement scan's ranking. Load decides; the sibling only breaks a
    /// tie, and a machine that never published a sibling mask ranks exactly
    /// as it did before.
    #[test]
    fn placement_prefers_a_quiet_core_only_between_equal_queues() {
        let pair = |cpu: usize| 1u64 << (cpu ^ 1);
        // CPU 0 and CPU 2 are both empty; CPU 0's sibling (CPU 1) is busy and
        // CPU 2's (CPU 3) is not, so the second task goes to the other core.
        let busy = 1 << 1;
        assert!(placement_score(0, pair(2), busy) < placement_score(0, pair(0), busy));
        // But a shorter queue still wins, sibling or no sibling: waiting in a
        // queue costs more than sharing a core.
        assert!(placement_score(0, pair(0), busy) < placement_score(1, pair(2), busy));
        // No mask published: every CPU scores on load alone.
        assert_eq!(placement_score(3, 0, u64::MAX), placement_score(3, 0, 0));
        for load in 0..4 {
            assert_eq!(placement_score(load, 0, u64::MAX).1, false);
        }
    }

    /// Eight CPUs, two threads per core, every queue empty: placing four
    /// tasks one after another must fill four distinct cores instead of
    /// stacking two of them onto core 0. This is the scan's ranking run by
    /// hand, with the same `(load, sibling busy)` key the real loop uses.
    #[test]
    fn four_tasks_on_a_quiet_machine_land_on_four_different_cores() {
        let siblings = |cpu: usize| 1u64 << (cpu ^ 1);
        let mut load = [0usize; 8];
        let mut busy = 0u64;
        let mut chosen = Vec::new();
        for _ in 0..4 {
            let pick = (0..8)
                .min_by_key(|&i| placement_score(load[i], siblings(i), busy))
                .unwrap();
            load[pick] += 1;
            busy |= 1 << pick;
            chosen.push(pick);
        }
        let cores: alloc::collections::BTreeSet<usize> = chosen.iter().map(|c| c >> 1).collect();
        assert_eq!(cores.len(), 4, "landed on {chosen:?}");
        assert!(
            load.iter().all(|&n| n <= 1),
            "and never doubled up: {load:?}"
        );
    }

    #[test]
    fn balance_pull_only_when_a_peer_is_clearly_ahead() {
        // Idle steal is a different path: an empty CPU always scans, so this
        // predicate must stay false there.
        assert!(!should_pull_for_balance(0, 10));
        // One local task and a peer only one ahead would ping-pong.
        assert!(!should_pull_for_balance(1, 1));
        assert!(!should_pull_for_balance(1, 2));
        assert!(should_pull_for_balance(1, 1 + REBALANCE_MARGIN));
        // A CPU with a backlog of its own still pulls, but only off a peer
        // that is ahead by the slack: this is what `local_ready == 1` used to
        // forbid outright, whatever the peer held.
        assert!(should_pull_for_balance(2, 100));
        assert!(should_pull_for_balance(2, 4));
        assert!(!should_pull_for_balance(2, 3));
        assert!(should_pull_for_balance(5, 7));
        assert!(!should_pull_for_balance(5, 6));
        // Past sixteen the proportional half takes over from the margin.
        assert!(!should_pull_for_balance(40, 44));
        assert!(should_pull_for_balance(40, 45));
    }

    /// The floor the scan asks for and the floor the predicate checks are the
    /// same number, or a CPU scans for a victim it then refuses.
    #[test]
    fn the_victim_floor_is_the_margin_until_the_proportional_slack_is_bigger() {
        assert_eq!(
            balance_victim_min(1),
            1 + REBALANCE_MARGIN,
            "the old rule, unchanged"
        );
        assert_eq!(balance_victim_min(2), 4);
        assert_eq!(balance_victim_min(15), 17, "still the flat margin");
        assert_eq!(balance_victim_min(16), 18, "the two meet here");
        assert_eq!(balance_victim_min(40), 45, "40 + 40/8");
        assert_eq!(balance_victim_min(usize::MAX), usize::MAX, "no overflow");
        for local in 1..1024usize {
            let min = balance_victim_min(local);
            assert!(should_pull_for_balance(local, min));
            assert!(!should_pull_for_balance(local, min - 1));
            // Moving one task may not invert the pair, or the next tick hands
            // it straight back.
            assert!(min - 1 >= local + 1, "local {local}, victim {min}");
        }
    }

    /// The old rule left lopsided splits standing, so settling them is the
    /// whole point of the change and is checked rather than argued: run the
    /// predicate to a fixed point and look at the spread that remains.
    ///
    /// This models the decision, not the scheduler: one pull per CPU per
    /// pass, off whoever is richest, with the `local_ready == 0` case standing
    /// in for the idle steal. Real queues also drain and refill, which only
    /// ever gives the balancer *more* chances to pull.
    #[test]
    fn settling_a_lopsided_split() {
        fn settle(start: &[usize]) -> Vec<usize> {
            let mut q = start.to_vec();
            // Every pass moves at most one task per CPU and the spread only
            // shrinks, so this is a loose bound on "until nothing moves" and
            // never an unbounded loop.
            for _ in 0..100_000 {
                let mut moved = false;
                for i in 0..q.len() {
                    let (rich, most) = q
                        .iter()
                        .enumerate()
                        .max_by_key(|(_, n)| **n)
                        .map(|(k, n)| (k, *n))
                        .unwrap();
                    let pull = if q[i] == 0 {
                        most > 1
                    } else {
                        should_pull_for_balance(q[i], most)
                    };
                    if rich != i && pull {
                        q[rich] -= 1;
                        q[i] += 1;
                        moved = true;
                    }
                }
                if !moved {
                    break;
                }
            }
            q
        }
        // `was` is where the same split settled under `local_ready == 1`.
        for (start, was) in [
            (vec![8, 0, 0, 0], 0),
            (vec![16, 0, 0, 0], 8),
            (vec![24, 2, 2, 2], 22),
            (vec![12, 3, 3, 2], 10),
            (vec![40, 2, 2, 2, 2, 2, 2, 2], 38),
            (vec![200, 50, 50, 50], 150),
        ] {
            let total: usize = start.iter().sum();
            let end = settle(&start);
            assert_eq!(
                end.iter().sum::<usize>(),
                total,
                "tasks are moved, not made"
            );
            let (lo, hi) = (*end.iter().min().unwrap(), *end.iter().max().unwrap());
            // Perfectly even is not the promise and would cost a migration a
            // tick for ever; inside the slack is, and it is a long way under
            // what the old rule left behind.
            assert!(
                hi - lo <= balance_victim_min(lo) - lo,
                "{start:?} settled at {end:?}"
            );
            assert!(
                hi - lo < was.max(1),
                "{start:?} settled at {end:?}, no better than {was}"
            );
        }
    }

    #[test]
    fn among_busy_cpus_the_least_loaded_is_kicked() {
        // Neither is sleeping; CPU 1 is pegged and CPU 2 is light. Lowest-bit
        // would pile every affinity kick onto 1.
        let mut loads = [0usize; MAX_CORE_NUM];
        loads[1] = 8;
        loads[2] = 1;
        assert_eq!(
            pick_affinity_kick_target_with_loads(
                cpus(&[1, 2]),
                0,
                cpus(&[0, 1, 2]),
                NOBODY,
                Some(&loads),
            ),
            Some(2)
        );
        // Sleeping still wins even when heavier — IPI out of hlt is cheaper
        // than waiting for a busy core's trap.
        loads[2] = 20;
        assert_eq!(
            pick_affinity_kick_target_with_loads(
                cpus(&[1, 2]),
                0,
                cpus(&[0, 1, 2]),
                cpus(&[2]),
                Some(&loads),
            ),
            Some(2)
        );
    }

    #[test]
    fn a_sleeping_cpu_that_cannot_run_the_task_is_not_the_answer() {
        // CPU 2 is halted but the mask forbids it; CPU 1 is allowed, ready and
        // busy. Preferring "sleeping" over "able to run it" wakes a CPU that
        // will find nothing and leaves the task waiting.
        assert_eq!(
            pick_affinity_kick_target(cpus(&[1]), 0, cpus(&[1, 2]), cpus(&[2])),
            Some(1)
        );
    }

    #[test]
    fn the_cpu_that_could_not_run_it_is_never_the_one_kicked() {
        // `skip` is the CPU whose generator just refused the task. Kicking it
        // sends the task straight back to the CPU that rejected it — a wake
        // loop between one CPU and itself.
        assert_eq!(
            pick_affinity_kick_target(cpus(&[0, 2]), 0, cpus(&[0, 1, 2]), NOBODY),
            Some(2)
        );
        // And when it is the only allowed CPU there is nobody else to tell.
        assert_eq!(
            pick_affinity_kick_target(cpus(&[0]), 0, cpus(&[0, 1, 2]), NOBODY),
            None
        );
    }

    #[test]
    fn nobody_is_kicked_when_no_allowed_cpu_is_in_its_executor_loop() {
        // The allowed CPUs are online — `sched_setaffinity` checked that — but
        // have not reached `run_until_idle`. There is nothing to tell: each of
        // them runs `take_task` the moment it gets there and finds the task.
        assert_eq!(
            pick_affinity_kick_target(cpus(&[2, 3]), 0, cpus(&[0]), NOBODY),
            None
        );
        // Not even when one of them is "sleeping": a CPU cannot be halted in
        // the executor's idle window before it has entered the executor.
        assert_eq!(
            pick_affinity_kick_target(cpus(&[2, 3]), 0, cpus(&[0]), cpus(&[2])),
            None
        );
    }

    #[test]
    fn an_empty_mask_kicks_no_one() {
        assert_eq!(pick_affinity_kick_target(0, 0, u64::MAX, u64::MAX), None);
    }

    #[test]
    fn a_task_that_may_run_anywhere_kicks_someone_other_than_us() {
        // The callers pass `u64::MAX` when the task vanished between the two
        // slab lookups. It must still not resolve to the CPU that asked.
        assert_eq!(
            pick_affinity_kick_target(u64::MAX, 0, cpus(&[0, 1]), NOBODY),
            Some(1)
        );
    }

    #[test]
    fn a_skip_that_names_no_cpu_does_not_get_to_shift() {
        // `1u64 << skip` is undefined past 63 and on x86 wraps to bit
        // `skip % 64`, which would quietly clear some other CPU's bit.
        assert_eq!(
            pick_affinity_kick_target(cpus(&[0, 1]), 64, cpus(&[0, 1]), NOBODY),
            Some(0)
        );
        assert_eq!(
            pick_affinity_kick_target(cpus(&[0, 1]), usize::MAX, cpus(&[0, 1]), NOBODY),
            Some(0)
        );
    }

    #[test]
    fn the_highest_cpu_the_masks_hold_can_be_kicked() {
        assert_eq!(
            pick_affinity_kick_target(cpus(&[63]), 0, cpus(&[63]), NOBODY),
            Some(63)
        );
        assert_eq!(
            pick_affinity_kick_target(cpus(&[63]), 0, cpus(&[63]), cpus(&[63])),
            Some(63)
        );
    }

    // ── where an affine task is born ───────────────────────────────────────

    #[test]
    fn an_affine_task_is_born_on_a_cpu_that_is_allowed_to_poll_it() {
        // The fallback used to be CPU 0, which this mask forbids. A task in
        // CPU 0's queue is skipped by CPU 0's generator on every pass
        // (`Task::allowed_on`), so nothing on that CPU ever runs it — it only
        // escapes if some allowed CPU later goes idle and steals it.
        assert_eq!(affinity_home(cpus(&[2, 3]), cpus(&[0, 1])), Some(2));
    }

    #[test]
    fn a_ready_cpu_is_preferred_over_one_that_is_merely_allowed() {
        // Allowed on 1 and 3, and 3 is the one in its executor loop: born
        // there, it runs now instead of when CPU 1 arrives.
        assert_eq!(affinity_home(cpus(&[1, 3]), cpus(&[0, 3])), Some(3));
    }

    #[test]
    fn the_lowest_allowed_and_ready_cpu_is_the_home() {
        assert_eq!(affinity_home(cpus(&[1, 2, 3]), cpus(&[0, 2, 3])), Some(2));
    }

    #[test]
    fn a_task_with_no_affinity_is_born_on_the_first_ready_cpu() {
        // `u64::MAX` is what `spawn_task` passes for "anywhere".
        assert_eq!(affinity_home(u64::MAX, cpus(&[0, 1])), Some(0));
        assert_eq!(affinity_home(u64::MAX, cpus(&[2, 5])), Some(2));
    }

    #[test]
    fn a_mask_that_names_no_cpu_has_no_home() {
        // `sched_setaffinity` rejects an empty effective mask with EINVAL, so
        // the caller keeps its own fallback rather than this being reachable.
        assert_eq!(affinity_home(0, u64::MAX), None);
        assert_eq!(affinity_home(0, 0), None);
    }

    #[test]
    fn with_nothing_ready_yet_the_home_is_still_a_cpu_the_mask_allows() {
        // Early boot: the BSP is the only CPU in its loop and the task is
        // pinned away from it.
        assert_eq!(affinity_home(cpus(&[3]), cpus(&[0])), Some(3));
        assert_eq!(affinity_home(cpus(&[3]), 0), Some(3));
    }

    // ── the two choices agree with each other ──────────────────────────────

    #[test]
    fn a_task_is_never_born_somewhere_it_would_have_to_be_kicked_away_from() {
        // The home must be a CPU the mask allows, for every shape of machine —
        // otherwise the task lands where its own generator refuses it.
        for mask in [
            cpus(&[0]),
            cpus(&[3]),
            cpus(&[1, 2]),
            cpus(&[0, 63]),
            u64::MAX,
        ] {
            for ready in [0, cpus(&[0]), cpus(&[0, 1]), cpus(&[3]), u64::MAX] {
                let home = affinity_home(mask, ready).expect("a non-empty mask has a home");
                assert!(
                    mask & (1u64 << home) != 0,
                    "born on CPU {} which mask {:#x} forbids",
                    home,
                    mask
                );
                // And when the home IS ready, nobody needs kicking on its
                // behalf: it is already looking at the queue the task is in.
                if ready & (1u64 << home) != 0 {
                    assert_eq!(
                        pick_affinity_kick_target(mask, home, ready & !(1u64 << home), 0),
                        reachable_affinity_cpus(mask & !(1u64 << home), ready & !(1u64 << home))
                            .ne(&0)
                            .then(|| {
                                reachable_affinity_cpus(
                                    mask & !(1u64 << home),
                                    ready & !(1u64 << home),
                                )
                                .trailing_zeros() as u8
                            }),
                    );
                }
            }
        }
    }

    #[test]
    fn reachable_is_the_intersection_and_nothing_else() {
        assert_eq!(
            reachable_affinity_cpus(cpus(&[1, 2, 3]), cpus(&[2, 3, 4])),
            cpus(&[2, 3])
        );
        assert_eq!(reachable_affinity_cpus(cpus(&[1]), cpus(&[2])), 0);
        assert_eq!(reachable_affinity_cpus(u64::MAX, cpus(&[7])), cpus(&[7]));
        assert_eq!(reachable_affinity_cpus(cpus(&[7]), u64::MAX), cpus(&[7]));
    }
}

/// The other half of "who does the scheduler wake": the reschedule request
/// itself. A wake that lands on a CPU busy running something else, or halted in
/// `hlt`, reaches its task only because of the bookkeeping below — and the
/// comment on [`NEED_RESCHED`] puts a number on what it is worth (up to 20 ms
/// of latency on every interactive wake, which is most of why the system feels
/// slower than its microbenchmarks).
///
/// These share the module's globals, so they take a lock and install a
/// recording IPI sender. CI runs the suite with `--test-threads=1` and would
/// therefore never notice if they did not.
/// The per-CPU counters on the per-poll path: that they really are per-CPU
/// (one cache line each) and that making them so did not change what they count.
#[cfg(test)]
mod per_cpu_counter_tests {
    use super::*;

    /// Two neighbours must not share a line. The `const` asserts beside
    /// `CacheAligned` already fail the build if they do; this states it as a
    /// test too, because the reason is not obvious from the type.
    #[test]
    fn two_neighbouring_counters_are_on_different_cache_lines() {
        let a = &REBALANCE_TICK[0] as *const _ as usize;
        let b = &REBALANCE_TICK[1] as *const _ as usize;
        assert_eq!(a % 64, 0, "el contador de la CPU 0 no empieza en linea");
        assert_eq!(
            b - a,
            64,
            "dos CPUs vecinas comparten linea: el padding no esta haciendo nada"
        );
    }

    /// The cadence `rebalance_due` promises, which the `u32` -> `u64` widening
    /// had to leave alone: one pass in `REBALANCE_EVERY`, starting with the
    /// first.
    #[test]
    fn the_rebalance_cadence_is_one_pass_in_every_thirty_two() {
        let _g = super::resched_test_lock();
        let cpu = crate::arch::cpu_id() as usize;
        let saved = REBALANCE_TICK[cpu].0.swap(0, Ordering::SeqCst);
        let hits = (0..REBALANCE_EVERY * 4).filter(|_| rebalance_due()).count();
        REBALANCE_TICK[cpu].0.store(saved, Ordering::SeqCst);
        assert_eq!(
            hits, 4,
            "la cadencia del rebalanceo cambio al ensanchar el contador"
        );
    }
}

/// The `STEALABLE` overload hint: what the gate lets through, and the
/// asymmetry (set by anybody, cleared only by the owner) that makes it safe.
#[cfg(test)]
mod weak_turn_tests {
    //! [`weak_turn_due`], the condition that decides whether a parked weak
    //! executor gets the CPU while the run queue still has work.

    use super::{
        kick_weak_turn, take_weak_kick, weak_turn_due, weak_turn_interval, weak_turn_overdue,
        weak_turn_wanted, WEAK_TURN_EVERY, WEAK_TURN_MAX_BACKOFF, WEAK_TURN_MAX_WAIT_NS,
    };

    /// The clock bounds the wait however long the polls are: beside a vCPU
    /// in its guest a poll is a host tick, and the cadence's 8 polls (512
    /// backed off) were 32 ms (two seconds).
    #[test]
    fn a_parked_frame_gets_its_turn_by_the_clock_too() {
        let t0 = 1_000_000_000u64;
        assert!(!weak_turn_overdue(1, Some(t0), Some(t0)));
        assert!(!weak_turn_overdue(
            1,
            Some(t0),
            Some(t0 + WEAK_TURN_MAX_WAIT_NS - 1)
        ));
        assert!(weak_turn_overdue(
            1,
            Some(t0),
            Some(t0 + WEAK_TURN_MAX_WAIT_NS)
        ));
        assert!(weak_turn_overdue(
            3,
            Some(t0),
            Some(t0 + 4 * WEAK_TURN_MAX_WAIT_NS)
        ));
        // Nothing parked, no clock, or a clock that went back: no turn.
        assert!(!weak_turn_overdue(
            0,
            Some(t0),
            Some(t0 + 10 * WEAK_TURN_MAX_WAIT_NS)
        ));
        assert!(!weak_turn_overdue(1, None, Some(t0)));
        assert!(!weak_turn_overdue(1, Some(t0), None));
        assert!(!weak_turn_overdue(1, Some(t0), Some(t0 - 1)));
        // Overdue is handed to the cadence as polls past any interval: the
        // backed-off cadence does not hold it back.
        let capped = weak_turn_interval(WEAK_TURN_MAX_BACKOFF, WEAK_TURN_EVERY);
        assert!(weak_turn_wanted(1, u64::MAX, capped, false));
        assert!(!weak_turn_wanted(1, capped - 1, capped, false));
    }

    #[test]
    fn a_kick_is_a_turn_now_but_only_with_a_frame_parked() {
        assert!(weak_turn_wanted(1, 0, WEAK_TURN_EVERY, true));
        assert!(weak_turn_wanted(3, 0, WEAK_TURN_EVERY << 6, true));
        assert!(!weak_turn_wanted(0, 0, WEAK_TURN_EVERY, true));
        assert!(!weak_turn_wanted(0, u64::MAX, WEAK_TURN_EVERY, true));
        // Without one it is the cadence, unchanged.
        for polls in 0..2 * WEAK_TURN_EVERY {
            assert_eq!(
                weak_turn_wanted(1, polls, WEAK_TURN_EVERY, false),
                weak_turn_due(1, polls, WEAK_TURN_EVERY)
            );
        }
    }

    #[test]
    fn a_kicked_turn_lets_a_couple_of_woken_tasks_go_first_and_no_more() {
        use super::{kick_goes_now, WEAK_KICK_PATIENCE};
        assert!(kick_goes_now(false, 0), "nobody woken: now");
        for waited in 0..WEAK_KICK_PATIENCE {
            assert!(!kick_goes_now(true, waited));
        }
        assert!(kick_goes_now(true, WEAK_KICK_PATIENCE));
        assert!(kick_goes_now(true, u32::MAX));
    }

    #[test]
    fn a_kick_is_taken_once() {
        let cpu = crate::arch::cpu_id() as usize;
        // Whatever an earlier test left.
        let _ = take_weak_kick();
        assert!(!take_weak_kick());
        kick_weak_turn(cpu);
        kick_weak_turn(cpu);
        // A vCPU about to enter its guest sees it, and stays out.
        assert!(super::weak_kick_pending());
        assert!(super::turn_owed_here());
        assert!(take_weak_kick());
        assert!(!take_weak_kick());
        assert!(!super::weak_kick_pending());
        // A CPU that does not exist is nobody's turn.
        kick_weak_turn(usize::MAX);
        assert!(!take_weak_kick());
    }

    /// What lets a CPU sleep while a thread on it waits for a driver in
    /// another process, and what takes the thread up again.
    #[test]
    fn an_idle_cpu_halts_only_when_every_parked_frame_waits_for_a_kick() {
        use super::idle_weak_turn_due;
        // No frame parked: nobody to give a turn to, whatever is pending.
        assert!(!idle_weak_turn_due(0, 0, false, false));
        assert!(!idle_weak_turn_due(0, 0, true, true));
        // A frame that was preempted, or gave one turn away, can go on: an
        // idle CPU is where it does, as before.
        assert!(idle_weak_turn_due(1, 0, false, false));
        assert!(idle_weak_turn_due(3, 2, false, false));
        // Every frame waits for a kick and none has come: the turn would
        // be a look that finds nothing, and the CPU halts instead.
        assert!(!idle_weak_turn_due(1, 1, false, false));
        assert!(!idle_weak_turn_due(4, 4, false, false));
        // The kick is the turn, and so is having halted: the look at the
        // deadline.
        assert!(idle_weak_turn_due(1, 1, true, false));
        assert!(idle_weak_turn_due(1, 1, false, true));
        assert!(idle_weak_turn_due(4, 4, true, true));
    }

    /// A turn that frees a frame keeps the fast cadence; one that frees nothing
    /// doubles it, and the doubling stops rather than running away.
    #[test]
    fn the_cadence_backs_off_only_while_the_turns_free_nothing() {
        assert_eq!(weak_turn_interval(0, WEAK_TURN_EVERY), WEAK_TURN_EVERY);
        assert_eq!(weak_turn_interval(1, WEAK_TURN_EVERY), WEAK_TURN_EVERY * 2);
        assert_eq!(weak_turn_interval(3, WEAK_TURN_EVERY), WEAK_TURN_EVERY * 8);
        let capped = weak_turn_interval(WEAK_TURN_MAX_BACKOFF, WEAK_TURN_EVERY);
        assert_eq!(capped, WEAK_TURN_EVERY << WEAK_TURN_MAX_BACKOFF);
        assert_eq!(
            weak_turn_interval(u32::MAX, WEAK_TURN_EVERY),
            capped,
            "la cadencia se fue por las nubes o desbordo el desplazamiento"
        );
    }

    /// The point of the backoff: the cost of a frame that cannot finish is
    /// bounded, and it is still not zero, because that frame holds a borrow
    /// nothing else can release.
    #[test]
    fn a_frame_that_never_frees_still_gets_its_turn_eventually() {
        let interval = weak_turn_interval(u32::MAX, WEAK_TURN_EVERY);
        assert!(
            interval <= 512,
            "una cesion cada {} polls es no cederla",
            interval
        );
        assert!(weak_turn_due(1, interval, interval));
    }

    /// Nothing parked, nothing to hand the CPU to -- whatever the count of polls
    /// says. This is the overwhelming majority of passes and it must cost one
    /// comparison.
    #[test]
    fn with_nothing_parked_the_queue_keeps_the_cpu() {
        assert!(!weak_turn_due(0, 0, WEAK_TURN_EVERY));
        assert!(!weak_turn_due(0, WEAK_TURN_EVERY, WEAK_TURN_EVERY));
        assert!(!weak_turn_due(0, u64::MAX, WEAK_TURN_EVERY));
    }

    /// With something parked, the turn comes at the cadence and not before: a
    /// weak frame that parks again at once must not be able to take the queue
    /// over.
    #[test]
    fn a_parked_frame_waits_its_cadence_and_then_gets_the_cpu() {
        for polls in 0..WEAK_TURN_EVERY {
            assert!(
                !weak_turn_due(1, polls, WEAK_TURN_EVERY),
                "cedio a los {} polls, antes de la cadencia",
                polls
            );
        }
        assert!(weak_turn_due(1, WEAK_TURN_EVERY, WEAK_TURN_EVERY));
        assert!(weak_turn_due(1, WEAK_TURN_EVERY + 1, WEAK_TURN_EVERY));
        assert!(weak_turn_due(7, u64::MAX, WEAK_TURN_EVERY));
    }

    /// The cadence is bounded in both directions, which is the whole point: a
    /// cadence of zero would hand the CPU over on every pass and starve the
    /// queue instead.
    #[test]
    fn the_cadence_is_what_bounds_it_in_both_directions() {
        assert!(weak_turn_due(1, 0, 0), "con cadencia cero se cede siempre");
        assert!(!weak_turn_due(1, 0, 1), "y con uno, no en el primer paso");
        assert!(weak_turn_due(1, 1, 1));
        // The real one is small but not zero: a frozen poll holds a task
        // hostage, so waiting a whole slice for it is the bug being fixed.
        assert!(WEAK_TURN_EVERY > 0 && WEAK_TURN_EVERY <= 64);
    }
}

#[cfg(test)]
mod stranded_tests {
    use super::*;

    fn with_stranded<T>(bits: u64, f: impl FnOnce() -> T) -> T {
        let saved = STRANDED.load(Ordering::SeqCst);
        STRANDED.store(bits, Ordering::SeqCst);
        let out = f();
        STRANDED.store(saved, Ordering::SeqCst);
        out
    }

    /// A forwarded wake must reach the kicked CPU's very next pass, not its
    /// rebalance tick: one request, taken exactly once, and nothing for a CPU
    /// id the array cannot hold.
    #[test]
    fn a_rescue_kick_is_taken_once_by_the_cpu_it_names() {
        let _g = super::resched_test_lock();
        let _ = take_rescue_kick();
        assert!(!take_rescue_kick(), "a pass rescued with nobody asking");
        note_rescue_kick(0);
        note_rescue_kick(0);
        assert!(take_rescue_kick(), "the kick was lost before the pass");
        assert!(!take_rescue_kick(), "one kick bought two rescue scans");
        // Another CPU's kick is not ours.
        note_rescue_kick(1);
        assert!(!take_rescue_kick());
        RESCUE_KICK[1].0.store(0, Ordering::SeqCst);
        note_rescue_kick(MAX_CORE_NUM);
        note_rescue_kick(usize::MAX);
    }

    #[test]
    fn a_cpu_does_not_go_rescue_from_itself() {
        // The owner is the one CPU that cannot run it. If it could, it would
        // not have refused it in the first place.
        assert_eq!(stranded_peers(0b100, 2, u64::MAX), 0);
    }

    #[test]
    fn only_a_cpu_in_its_executor_loop_is_worth_rescuing_from() {
        // A CPU that has not entered its executor holds no hand-out pass, so
        // nothing there has been refused yet and its bit is stale.
        assert_eq!(stranded_peers(0b1010, 0, 0b0010), 0b0010);
    }

    #[test]
    fn with_nothing_stranded_anywhere_there_is_no_rescue_scan() {
        // This is the whole cost argument: the rescue runs on the rebalance
        // tick of every busy CPU, so on a machine with no affine task the gate
        // has to answer from one load and stop.
        assert_eq!(stranded_peers(0, 0, u64::MAX), 0);
    }

    #[test]
    fn a_halted_owner_stays_a_victim_after_it_clears_stealable() {
        // The owner clears STEALABLE because has_ready is false for a task it
        // is not allowed to run. The task is still on that queue. A scan that
        // only reads STEALABLE never locks the CPU that holds it.
        assert_eq!(steal_victim_peers(0, 0b0001, 1, u64::MAX), 0b0001);
        // And a machine with neither bit set still costs no probe.
        assert_eq!(steal_victim_peers(0, 0, 1, u64::MAX), 0);
        // The owner does not rescue from itself.
        assert_eq!(steal_victim_peers(0, 0b0001, 0, u64::MAX), 0);
    }

    #[test]
    fn marking_and_clearing_name_one_cpu_each() {
        let _g = super::resched_test_lock();
        with_stranded(0, || {
            note_stranded(3);
            assert_eq!(STRANDED.load(Ordering::SeqCst), 1 << 3);
            note_stranded(5);
            assert_eq!(STRANDED.load(Ordering::SeqCst), (1 << 3) | (1 << 5));
            note_not_stranded(3);
            assert_eq!(
                STRANDED.load(Ordering::SeqCst),
                1 << 5,
                "clearing one CPU took its neighbour with it"
            );
        });
    }

    #[test]
    fn a_cpu_id_the_word_cannot_hold_is_ignored_rather_than_shifted() {
        // `1u64 << 64` is undefined; a bogus id must not reach the shift. The
        // ids come from `cpu_id()`, which has been seen to publish garbage --
        // see `current_cpu_id`'s bogus-id fallback.
        let _g = super::resched_test_lock();
        with_stranded(0, || {
            note_stranded(MAX_CORE_NUM);
            note_stranded(usize::MAX);
            note_not_stranded(MAX_CORE_NUM);
            assert_eq!(STRANDED.load(Ordering::SeqCst), 0);
        });
        // And on the read side, a bogus `current` must not mask out a real bit
        // by shifting; it simply names no CPU of its own.
        assert_eq!(stranded_peers(0b10, MAX_CORE_NUM, u64::MAX), 0b10);
    }

    #[test]
    fn a_rescue_that_finds_nothing_leaves_the_counter_alone() {
        let _g = super::resched_test_lock();
        let before = STEAL_RESCUE.load(Ordering::SeqCst);
        // No peer is in its executor loop in a unit test, so the scan finds
        // nothing: the counter must count rescues, not attempts, or the perf
        // line reads as if tasks were being saved when none were.
        assert!(rescue_stranded_task().is_none());
        assert_eq!(STEAL_RESCUE.load(Ordering::SeqCst), before);
    }
}

#[cfg(test)]
mod stealable_tests {
    use super::*;

    fn with_stealable<T>(bits: u64, f: impl FnOnce() -> T) -> T {
        let saved = STEALABLE.load(Ordering::SeqCst);
        STEALABLE.store(bits, Ordering::SeqCst);
        let out = f();
        STEALABLE.store(saved, Ordering::SeqCst);
        out
    }

    #[test]
    fn a_thief_never_considers_itself() {
        // CPU 2 marked stealable, and CPU 2 is the one asking.
        assert_eq!(
            stealable_peers(0b100, 2, u64::MAX),
            0,
            "un ladron se roba a si mismo"
        );
    }

    #[test]
    fn only_a_cpu_in_its_executor_loop_is_a_candidate() {
        // CPUs 1 and 3 say they have work; only 1 has entered its executor.
        assert_eq!(
            stealable_peers(0b1010, 0, 0b0010),
            0b0010,
            "el barrido iria a por una CPU que no esta en su bucle"
        );
    }

    #[test]
    fn nothing_marked_means_no_peer_to_probe() {
        assert_eq!(
            stealable_peers(0, 0, u64::MAX),
            0,
            "con la pista vacia el barrido tendria que saltarse entero"
        );
    }

    /// The gate is what skips the scan, so this is the whole point: with no
    /// peer marked, the scan must take **no lock at all** and say so.
    #[test]
    fn a_scan_with_no_peer_marked_takes_no_lock_and_is_counted() {
        let _g = super::resched_test_lock();
        let before_skipped = STEAL_SKIPPED.load(Ordering::SeqCst);
        let before_scans = STEAL_SCANS.load(Ordering::SeqCst);
        let out = with_stealable(0, || steal_task_inner(1, false));
        assert!(out.is_none(), "no habia nada y aun asi robo algo");
        assert_eq!(
            STEAL_SKIPPED.load(Ordering::SeqCst),
            before_skipped + 1,
            "el barrido saltado no se conto"
        );
        assert_eq!(
            STEAL_SCANS.load(Ordering::SeqCst),
            before_scans,
            "se conto un barrido que no llego a mirar a nadie"
        );
    }

    /// The other half of the gate, and the one whose absence would strand work:
    /// a peer that **is** marked has to reach the scan. Without this, "skip
    /// always" passes every test in the crate while no task is ever stolen.
    #[test]
    fn a_peer_that_is_marked_reaches_the_scan() {
        let _g = super::resched_test_lock();
        // CPU 1 says it has work and is in its executor loop; we ask from CPU 0
        // (`cpu_id()` is 0 under test).
        let saved_ready = set_executor_ready_mask_for_test(0b11);
        let before_skipped = STEAL_SKIPPED.load(Ordering::SeqCst);
        let before_scans = STEAL_SCANS.load(Ordering::SeqCst);
        with_stealable(0b10, || {
            let _ = steal_task_inner(1, false);
        });
        set_executor_ready_mask_for_test(saved_ready);
        assert_eq!(
            STEAL_SCANS.load(Ordering::SeqCst),
            before_scans + 1,
            "una CPU marcada no llego al barrido: el trabajo se queda sin robar"
        );
        assert_eq!(
            STEAL_SKIPPED.load(Ordering::SeqCst),
            before_skipped,
            "se salto un barrido que tenia a quien mirar"
        );
    }

    #[test]
    fn a_wake_marks_its_owner_and_the_owner_is_the_only_one_who_clears_it() {
        let _g = super::resched_test_lock();
        with_stealable(0, || {
            note_stealable(3);
            assert_eq!(
                STEALABLE.load(Ordering::SeqCst) & (1 << 3),
                1 << 3,
                "un despertar no marco a su dueño"
            );
            // Idempotente: el camino rapido es una lectura, no un RMW.
            note_stealable(3);
            assert_eq!(STEALABLE.load(Ordering::SeqCst), 1 << 3);
            note_not_stealable(3);
            assert_eq!(
                STEALABLE.load(Ordering::SeqCst) & (1 << 3),
                0,
                "el dueño no pudo borrar su marca"
            );
            // Y borrar dos veces tampoco molesta.
            note_not_stealable(3);
            assert_eq!(STEALABLE.load(Ordering::SeqCst), 0);
        });
    }

    /// A clear must touch nobody else's bit: two CPUs halting in turn used to
    /// be where a whole-word store would have lost the other's work.
    #[test]
    fn clearing_one_cpu_leaves_every_other_mark_alone() {
        let _g = super::resched_test_lock();
        with_stealable(0, || {
            note_stealable(1);
            note_stealable(5);
            note_not_stealable(1);
            assert_eq!(
                STEALABLE.load(Ordering::SeqCst),
                1 << 5,
                "al borrar una CPU se perdio la marca de otra"
            );
        });
    }

    /// A cpu id the mask cannot name is dropped rather than shifting out of
    /// range, which in release would have marked CPU `id % 64`.
    #[test]
    fn a_cpu_id_the_mask_cannot_name_is_ignored() {
        let _g = super::resched_test_lock();
        with_stealable(0, || {
            note_stealable(MAX_CORE_NUM);
            note_stealable(usize::MAX);
            note_not_stealable(MAX_CORE_NUM);
            note_not_stealable(usize::MAX);
            assert_eq!(
                STEALABLE.load(Ordering::SeqCst),
                0,
                "una id fuera de rango marco a alguien"
            );
            assert_eq!(stealable_peers(u64::MAX, usize::MAX, u64::MAX), u64::MAX);
        });
    }
}

#[cfg(test)]
mod wake_latency_tests {
    use super::*;

    /// A stamp has to survive the round trip whatever the clock and the CPU,
    /// and it has to be non-zero whatever they are -- zero is the lane's "no
    /// measurement", so a stamp that packs to it would be read as an unsampled
    /// slot and the wake would be re-stamped by the next one in its own run.
    #[test]
    fn a_stamp_packs_and_unpacks_and_is_never_zero() {
        // The clock at zero is the case that forces the low bit: the first
        // nanosecond of a boot, and what a stub clock answers.
        for cpu in [0u8, 1, 7, 63, 255] {
            for ns in [0u64, 1, 2, 999, 1_000, 1 << 20, (1u64 << 56) - 2] {
                let packed = pack_wake_stamp(cpu, ns);
                assert_ne!(packed, 0, "cpu={} ns={}", cpu, ns);
                let (got_cpu, got_ns) = unpack_wake_stamp(packed);
                assert_eq!(got_cpu, cpu, "cpu lost for ns={}", ns);
                // The low bit is spent on being non-zero, so the clock comes
                // back rounded down to an even nanosecond and never further.
                assert!(got_ns == (ns & !1), "ns={} came back as {}", ns, got_ns);
            }
        }
    }

    /// The histogram's boundaries, as boundaries: everything under a
    /// microsecond is "did not wait", and each bucket after it is a doubling.
    /// The top bucket saturates, so a 10-second stall is counted and not lost.
    #[test]
    fn the_buckets_are_a_doubling_each_from_one_microsecond() {
        assert_eq!(wake_latency_bucket(0), 0);
        assert_eq!(wake_latency_bucket(999), 0);
        assert_eq!(wake_latency_bucket(1_000), 1, "1 us opens bucket 1");
        assert_eq!(wake_latency_bucket(1_999), 1);
        assert_eq!(wake_latency_bucket(2_000), 2, "2 us opens bucket 2");
        assert_eq!(wake_latency_bucket(3_999), 2);
        assert_eq!(wake_latency_bucket(4_000), 3);
        // The band that matters for the question this probe was built for: the
        // LAPIC arm floor is 200 us, so a wake that waited for a timer lands
        // here and nowhere else.
        assert_eq!(wake_latency_bucket(100_000), 7, "100 us is in [64, 128) us");
        assert_eq!(
            wake_latency_bucket(200_000),
            8,
            "200 us is in [128, 256) us"
        );
        assert_eq!(
            wake_latency_bucket(16_384_000),
            WAKE_LATENCY_BUCKETS - 1,
            "2^14 us opens the top bucket"
        );
        assert_eq!(
            wake_latency_bucket(16_383_000),
            WAKE_LATENCY_BUCKETS - 2,
            "and one microsecond less does not"
        );
        assert_eq!(
            wake_latency_bucket(10_000_000_000),
            WAKE_LATENCY_BUCKETS - 1,
            "a ten-second stall saturates, it does not wrap"
        );
        // Monotonic, which is the property a reader of the report relies on.
        let mut last = 0;
        for us in 1..5_000u64 {
            let b = wake_latency_bucket(us * 1_000);
            assert!(b >= last, "bucket went backwards at {} us", us);
            last = b;
        }
    }

    /// With no clock installed nothing is recorded. The alternative -- a
    /// latency of zero -- would read as a scheduler that hands out a CPU the
    /// instant a task becomes runnable, which is precisely the claim this
    /// probe exists to test.
    #[test]
    fn with_no_clock_nothing_is_sampled() {
        let _g = super::resched_test_lock();
        let saved = NOW_NS_HOOK.swap(0, Ordering::SeqCst);
        let before = WAKE_LAT_COUNT.load(Ordering::Relaxed);
        // A stamp that would otherwise be recorded, offered with no clock to
        // date it against.
        note_wake_serviced(pack_wake_stamp(0, 1_000));
        assert_eq!(
            WAKE_LAT_COUNT.load(Ordering::Relaxed),
            before,
            "a sample was recorded with no clock to read"
        );
        assert!(
            sample_wake_stamp().is_none(),
            "a wake was stamped with no clock to read"
        );
        NOW_NS_HOOK.store(saved, Ordering::SeqCst);
    }

    /// An unstamped slot is the overwhelmingly common case (sampling keeps it
    /// so), and it must cost the claim path nothing and record nothing.
    #[test]
    fn an_unstamped_slot_records_nothing() {
        let _g = super::resched_test_lock();
        let before = WAKE_LAT_COUNT.load(Ordering::Relaxed);
        note_wake_serviced(0);
        assert_eq!(WAKE_LAT_COUNT.load(Ordering::Relaxed), before);
    }

    /// Each serviced wake is filed under the entry that delivered the CPU,
    /// with its own waited time. This is the split the probe was extended for:
    /// a wake that waited for an interrupt and one that waited out someone
    /// else's turn have the same latency and opposite fixes.
    #[test]
    fn a_serviced_wake_is_filed_under_the_entry_that_delivered_the_cpu() {
        let _g = super::resched_test_lock();
        fn clock() -> u64 {
            51_000
        }
        let saved = NOW_NS_HOOK.swap(clock as usize, Ordering::SeqCst);
        let (counts_before, ns_before, hist_before) = wake_entry_stats();
        note_entry_reason(WAKE_ENTRY_HALT_KICKED);
        note_wake_serviced(pack_wake_stamp(crate::arch::cpu_id(), 1_000));
        let (counts, ns, hist) = wake_entry_stats();
        let halt = WAKE_ENTRY_HALT_KICKED as usize;
        assert_eq!(
            counts[halt],
            counts_before[halt] + 1,
            "the wake was not filed under the halt it came out of"
        );
        assert_eq!(
            ns[halt],
            ns_before[halt] + 50_000,
            "the entry's total did not take this wake's wait"
        );
        // And in the entry's own histogram, in the bucket its latency belongs
        // to: the mean alone was the statistic that first read this probe
        // wrong, so the shape is what the report quotes.
        let bucket = wake_latency_bucket(50_000);
        assert_eq!(
            hist[halt][bucket],
            hist_before[halt][bucket] + 1,
            "the halt entry's histogram missed the sample in bucket {}",
            bucket
        );
        // And a different entry is a different bucket, not the same one again.
        let poll = WAKE_ENTRY_AFTER_POLL as usize;
        note_entry_reason(WAKE_ENTRY_AFTER_POLL);
        note_wake_serviced(pack_wake_stamp(crate::arch::cpu_id(), 1_000));
        let (counts2, _, _) = wake_entry_stats();
        assert_eq!(
            counts2[poll],
            counts_before[poll] + 1,
            "a wake served after a poll was filed elsewhere"
        );
        assert_eq!(
            counts2[halt], counts[halt],
            "the halt bucket moved on a wake that did not come out of a halt"
        );
        NOW_NS_HOOK.store(saved, Ordering::SeqCst);
    }

    /// A sample the latency probe DROPS must not be attributed either, or the
    /// two halves of the report stop adding up and the shares are computed
    /// over a denominator the histogram does not share.
    #[test]
    fn a_dropped_sample_is_attributed_to_no_entry() {
        let _g = super::resched_test_lock();
        fn frozen() -> u64 {
            1_000
        }
        let saved = NOW_NS_HOOK.swap(frozen as usize, Ordering::SeqCst);
        let (counts_before, _, _) = wake_entry_stats();
        note_entry_reason(WAKE_ENTRY_HALT_KICKED);
        // Published "later" than the claim reads the clock: dropped.
        note_wake_serviced(pack_wake_stamp(0, 2_000));
        // And an unstamped slot, which is the common case.
        note_wake_serviced(0);
        let (counts, _, _) = wake_entry_stats();
        assert_eq!(
            counts, counts_before,
            "a sample the latency probe dropped was still attributed"
        );
        NOW_NS_HOOK.store(saved, Ordering::SeqCst);
    }

    /// `resched_pending_for` peeks, it does not take: the request still
    /// belongs to whoever raised it, and the scan that follows the halt exit
    /// is what satisfies it. A take here would drop a request, and the woken
    /// task would wait for the next interrupt -- the regression the request
    /// exists to prevent.
    #[test]
    fn reading_the_kick_at_a_halt_exit_does_not_consume_it() {
        let _g = super::resched_test_lock();
        let cpu = crate::arch::cpu_id() as usize;
        let saved = NEED_RESCHED.load(Ordering::Relaxed);
        NEED_RESCHED.fetch_or(1u64 << cpu, Ordering::Relaxed);
        assert!(resched_pending_for(cpu), "the kick was not seen");
        assert!(
            resched_pending_for(cpu),
            "reading the kick consumed it, so the scan that follows will not"
        );
        assert!(
            need_resched_pending(),
            "the request the trap path reads was dropped by the peek"
        );
        clear_need_resched(cpu);
        assert!(!resched_pending_for(cpu), "the clear did not clear it");
        // A CPU id no mask can hold is false, not a shift past the word.
        assert!(!resched_pending_for(MAX_CORE_NUM));
        NEED_RESCHED.store(saved, Ordering::Relaxed);
    }

    /// The aggregate histogram is exactly the sum of the per-entry rows.
    ///
    /// The report computes its bands from the aggregate and its shares from
    /// the entries, so a sample counted in one and not the other makes two
    /// lines of the same report disagree -- and the reader has no way to tell
    /// which of them is the measurement.
    #[test]
    fn the_aggregate_histogram_is_the_sum_of_the_entry_rows() {
        let _g = super::resched_test_lock();
        fn clock() -> u64 {
            41_000
        }
        let saved = NOW_NS_HOOK.swap(clock as usize, Ordering::SeqCst);
        note_entry_reason(WAKE_ENTRY_RESUMED);
        note_wake_serviced(pack_wake_stamp(crate::arch::cpu_id(), 1_000));
        let (_, _, per_entry) = wake_entry_stats();
        let (count, _, _, _, _, aggregate) = wake_latency_stats();
        for bucket in 0..WAKE_LATENCY_BUCKETS {
            let summed: u64 = (0..WAKE_ENTRY_REASONS).map(|r| per_entry[r][bucket]).sum();
            assert_eq!(
                summed, aggregate[bucket],
                "bucket {} disagrees: entries sum to {}, aggregate says {}",
                bucket, summed, aggregate[bucket]
            );
        }
        let total: u64 = (0..WAKE_ENTRY_REASONS)
            .map(|r| per_entry[r].iter().sum::<u64>())
            .sum();
        assert_eq!(
            total, count,
            "the entries do not account for every counted sample"
        );
        note_entry_reason(WAKE_ENTRY_UNKNOWN);
        NOW_NS_HOOK.store(saved, Ordering::SeqCst);
    }

    /// A reason this crate never published reads as unknown instead of
    /// indexing past the counters. The report runs inside the kernel, on a
    /// path a user can trigger, so it must not be able to panic it.
    #[test]
    fn an_entry_reason_this_crate_never_published_reads_as_unknown() {
        let _g = super::resched_test_lock();
        fn clock() -> u64 {
            9_000
        }
        let saved = NOW_NS_HOOK.swap(clock as usize, Ordering::SeqCst);
        let cpu = crate::arch::cpu_id() as usize;
        let (counts_before, _, _) = wake_entry_stats();
        ENTRY_REASON[cpu].store(200, Ordering::Relaxed);
        assert_eq!(entry_reason(), WAKE_ENTRY_UNKNOWN as usize);
        note_wake_serviced(pack_wake_stamp(crate::arch::cpu_id(), 1_000));
        let (counts, _, _) = wake_entry_stats();
        let unknown = WAKE_ENTRY_UNKNOWN as usize;
        assert_eq!(
            counts[unknown],
            counts_before[unknown] + 1,
            "a reason out of range was filed somewhere other than unknown"
        );
        note_entry_reason(WAKE_ENTRY_UNKNOWN);
        NOW_NS_HOOK.store(saved, Ordering::SeqCst);
    }

    /// Every `WAKE_ENTRY_*` constant has a counter, and they are distinct.
    /// The report indexes the arrays by them and labels them by position, so a
    /// constant added without widening `WAKE_ENTRY_REASONS` would silently
    /// file itself under another entry's name.
    #[test]
    fn every_entry_constant_has_its_own_slot() {
        let all = [
            WAKE_ENTRY_UNKNOWN,
            WAKE_ENTRY_AFTER_POLL,
            WAKE_ENTRY_SKIPPED_HALT,
            WAKE_ENTRY_HALT_KICKED,
            WAKE_ENTRY_RESUMED,
            WAKE_ENTRY_HALT_TIMER,
            WAKE_ENTRY_HALT_POLLED,
        ];
        assert_eq!(all.len(), WAKE_ENTRY_REASONS, "a reason without a counter");
        for (i, r) in all.iter().enumerate() {
            assert_eq!(*r as usize, i, "the constants are not the array order");
        }
    }

    /// A clock that went backwards between the two CPUs is dropped, not
    /// clamped: a clamped sample would be counted as "did not wait".
    #[test]
    fn a_backwards_clock_is_dropped_not_counted_as_instant() {
        let _g = super::resched_test_lock();
        fn frozen() -> u64 {
            1_000
        }
        let saved = NOW_NS_HOOK.swap(frozen as usize, Ordering::SeqCst);
        let text = lock::fn_slot::text_range();
        let before = WAKE_LAT_COUNT.load(Ordering::Relaxed);
        let instant_before = WAKE_LAT_HIST[0].load(Ordering::Relaxed);
        // Published "later" than the claim reads the clock.
        note_wake_serviced(pack_wake_stamp(0, 2_000));
        assert_eq!(
            WAKE_LAT_COUNT.load(Ordering::Relaxed),
            before,
            "a backwards sample was recorded"
        );
        assert_eq!(
            WAKE_LAT_HIST[0].load(Ordering::Relaxed),
            instant_before,
            "a backwards sample was filed as an instant wake"
        );
        NOW_NS_HOOK.store(saved, Ordering::SeqCst);
        let _ = text;
    }

    /// The whole measurement, end to end, with a clock the test drives: a
    /// stamp taken at one reading and serviced at another is counted once,
    /// in the bucket its latency belongs to, with the waited time added.
    #[test]
    fn a_serviced_wake_is_counted_in_its_own_bucket() {
        let _g = super::resched_test_lock();
        /// 300 us after the publish: the band a wake that waited for a timer
        /// would land in.
        fn clock() -> u64 {
            301_000
        }
        let saved = NOW_NS_HOOK.swap(clock as usize, Ordering::SeqCst);
        let (count_before, total_before, _, same_before, _, hist_before) = wake_latency_stats();
        note_wake_serviced(pack_wake_stamp(crate::arch::cpu_id(), 1_000));
        let (count, total, worst, same, _cross, hist) = wake_latency_stats();
        assert_eq!(count, count_before + 1);
        assert_eq!(total, total_before + 300_000);
        assert!(worst >= 300_000);
        assert_eq!(
            same,
            same_before + 1,
            "the publishing CPU was this one, so it is not a cross-CPU wake"
        );
        let bucket = wake_latency_bucket(300_000);
        assert_eq!(
            hist[bucket],
            hist_before[bucket] + 1,
            "the sample did not land in bucket {}",
            bucket
        );
        NOW_NS_HOOK.store(saved, Ordering::SeqCst);
    }

    /// The sampler is read from `WakerRef::wake_by_ref`, and that call is the
    /// only place the stamp is ever written: `sample_wake_stamp` returning
    /// `Some` and the slot carrying a stamp afterwards are two different
    /// claims, and until now only the first one had a test. A publish path
    /// that sampled and then dropped the stamp would leave every latency
    /// figure reading zero with the probe apparently on.
    #[test]
    fn a_sampled_wake_leaves_its_stamp_on_the_slot_it_published() {
        let _g = super::resched_test_lock();
        fn clock() -> u64 {
            6_000
        }
        let saved = NOW_NS_HOOK.swap(clock as usize, Ordering::SeqCst);
        let was = wake_latency_enabled();
        set_wake_latency(true);

        let page = crate::waker_page::WakerPage::new(crate::arch::cpu_id());
        let dropped = alloc::sync::Arc::new(core::sync::atomic::AtomicBool::new(false));
        let waker = alloc::sync::Arc::new(page.make_waker(0, &dropped));
        page.initialize(0);
        page.take_notified();

        // One period's worth of wakes, and exactly one of them is sampled --
        // "at least one of a period" because the counter is global and
        // another test may have advanced it. The slot is drained each round,
        // so the one stamp cannot hide behind a leftover.
        let mut stamped = 0;
        for _ in 0..WAKE_SAMPLE_PERIOD {
            waker.wake_by_ref();
            page.take_notified();
            let stamp = page.take_wake_stamp(0);
            if stamp != 0 {
                stamped += 1;
                assert_eq!(
                    unpack_wake_stamp(stamp),
                    (crate::arch::cpu_id(), 6_000),
                    "the stamp does not carry this CPU and this clock reading"
                );
            }
        }
        assert_eq!(
            stamped, 1,
            "exactly one wake in a period of {} must leave a stamp",
            WAKE_SAMPLE_PERIOD
        );

        set_wake_latency(was);
        NOW_NS_HOOK.store(saved, Ordering::SeqCst);
    }

    /// The switch is the first thing the publish path reads, so a build with
    /// the probe off stamps nothing however the sampler and the clock stand.
    #[test]
    fn the_switch_turns_the_whole_probe_off() {
        let _g = super::resched_test_lock();
        fn clock() -> u64 {
            7_000
        }
        let saved = NOW_NS_HOOK.swap(clock as usize, Ordering::SeqCst);
        let was = wake_latency_enabled();
        set_wake_latency(false);
        // Every residue of the sampler's period, so this cannot pass by
        // landing on an unsampled turn.
        for _ in 0..(WAKE_SAMPLE_PERIOD * 2) {
            assert!(sample_wake_stamp().is_none(), "stamped with the probe off");
        }
        set_wake_latency(true);
        // And on, one turn in `WAKE_SAMPLE_PERIOD` is stamped -- asserted as
        // "at least one of a period's worth", because the counter is global
        // and another test may have advanced it.
        let mut stamped = 0;
        for _ in 0..WAKE_SAMPLE_PERIOD {
            if sample_wake_stamp().is_some() {
                stamped += 1;
            }
        }
        assert_eq!(
            stamped, 1,
            "exactly one wake in a period of {} must be stamped",
            WAKE_SAMPLE_PERIOD
        );
        set_wake_latency(was);
        NOW_NS_HOOK.store(saved, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod resched_tests {
    use super::*;

    fn test_lock() -> std::sync::MutexGuard<'static, ()> {
        super::resched_test_lock()
    }

    /// CPUs the recording sender has been asked to kick, as a bitmask, and how
    /// many kicks in total (so a coalesced second kick is distinguishable from
    /// no second kick).
    static KICKED: AtomicU64 = AtomicU64::new(0);
    static KICK_COUNT: AtomicU64 = AtomicU64::new(0);

    fn record_kick(cpu: usize) {
        if cpu < 64 {
            KICKED.fetch_or(1u64 << cpu, Ordering::SeqCst);
        }
        KICK_COUNT.fetch_add(1, Ordering::SeqCst);
    }

    /// Reset every global this module reads, and arm the recorder. The host's
    /// `cpu_id()` is hardwired to 0, so "us" is always CPU 0 here.
    fn fresh() -> std::sync::MutexGuard<'static, ()> {
        let guard = test_lock();
        NEED_RESCHED.store(0, Ordering::SeqCst);
        SLEEPING_CPUS.store(0, Ordering::SeqCst);
        POLLING_CPUS.store(0, Ordering::SeqCst);
        KICKED.store(0, Ordering::SeqCst);
        KICK_COUNT.store(0, Ordering::SeqCst);
        WAKEUP_PREEMPT.store(true, Ordering::SeqCst);
        set_resched_ipi_sender(record_kick);
        guard
    }

    fn kicked() -> u64 {
        KICKED.load(Ordering::SeqCst)
    }

    fn kicks() -> u64 {
        KICK_COUNT.load(Ordering::SeqCst)
    }

    fn pending(cpu: usize) -> bool {
        NEED_RESCHED.load(Ordering::SeqCst) & (1u64 << cpu) != 0
    }

    #[test]
    fn a_wake_for_a_busy_peer_publishes_the_request_and_kicks_it_once() {
        let _g = fresh();
        request_resched(2);
        assert!(pending(2), "CPU 2 was never told to look at its run queue");
        assert_eq!(kicked(), 1 << 2);
        assert_eq!(kicks(), 1);
    }

    /// A clock for the idle poll tests: each read is 10 us after the last.
    static FAKE_NOW: AtomicU64 = AtomicU64::new(0);
    fn ticking_clock() -> u64 {
        FAKE_NOW.fetch_add(10_000, Ordering::SeqCst)
    }

    /// Run `body` with the idle poll window set to `ns` and the ticking clock
    /// installed, putting both back after.
    fn with_halt_poll<T>(ns: u64, body: impl FnOnce() -> T) -> T {
        let saved_clock = NOW_NS_HOOK.swap(ticking_clock as usize, Ordering::SeqCst);
        let saved_window = HALT_POLL_NS.swap(ns, Ordering::SeqCst);
        let r = body();
        HALT_POLL_NS.store(saved_window, Ordering::SeqCst);
        NOW_NS_HOOK.store(saved_clock, Ordering::SeqCst);
        r
    }

    #[test]
    fn the_idle_poll_takes_work_that_is_already_there_without_spinning() {
        let _g = fresh();
        let (_, hits, _) = halt_poll_stats();
        let looks = AtomicU64::new(0);
        let found = with_halt_poll(100_000, || {
            halt_poll(
                3,
                || {
                    looks.fetch_add(1, Ordering::SeqCst);
                    true
                },
                || false,
            )
        });
        assert!(found);
        assert_eq!(looks.load(Ordering::SeqCst), 1);
        assert_eq!(halt_poll_stats().1, hits + 1);
        assert_eq!(
            POLLING_CPUS.load(Ordering::SeqCst),
            0,
            "the bit outlived the poll"
        );
    }

    #[test]
    fn the_idle_poll_catches_a_wake_inside_the_window() {
        let _g = fresh();
        let looks = AtomicU64::new(0);
        // The third look sees the task, 20 us in: well inside 100 us.
        let found = with_halt_poll(100_000, || {
            halt_poll(3, || looks.fetch_add(1, Ordering::SeqCst) == 2, || false)
        });
        assert!(found);
        assert_eq!(looks.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn the_idle_poll_gives_up_at_the_end_of_the_window() {
        let _g = fresh();
        let (_, _, misses) = halt_poll_stats();
        let looks = AtomicU64::new(0);
        let found = with_halt_poll(50_000, || {
            halt_poll(
                3,
                || {
                    looks.fetch_add(1, Ordering::SeqCst);
                    false
                },
                || false,
            )
        });
        assert!(!found, "nothing was ever ready");
        // A clock read every HALT_POLL_CLOCK_EVERY looks, 10 us apart,
        // against a 50 us window: a handful of reads, not an unbounded spin.
        let n = looks.load(Ordering::SeqCst);
        let every = (HALT_POLL_CLOCK_EVERY / HALT_POLL_LOOK_EVERY) as u64;
        assert!(
            (2 * every..=7 * every + 1).contains(&n),
            "{} looks in a 50 us window",
            n
        );
        assert_eq!(halt_poll_stats().2, misses + 1);
        assert_eq!(POLLING_CPUS.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn an_idle_poll_of_no_time_does_not_look_at_all() {
        let _g = fresh();
        let looked = AtomicBool::new(false);
        let found = with_halt_poll(0, || {
            halt_poll(
                3,
                || {
                    looked.store(true, Ordering::SeqCst);
                    true
                },
                || false,
            )
        });
        assert!(!found && !looked.load(Ordering::SeqCst));
    }

    #[test]
    fn idle_work_ends_the_idle_poll_without_claiming_a_task() {
        let _g = fresh();
        let looks = AtomicU64::new(0);
        let found = with_halt_poll(1_000_000_000, || {
            halt_poll(
                3,
                || {
                    looks.fetch_add(1, Ordering::SeqCst);
                    false
                },
                || true,
            )
        });
        // False: the caller is to run the idle callback, not look at its
        // queue again -- the queue is empty, and looking again would poll
        // straight back into the same idle work.
        assert!(!found);
        assert_eq!(looks.load(Ordering::SeqCst), 1);
    }

    /// Run `body` with the idle poll fitted to a machine where a wake out
    /// of a halt costs `cost_ns` (0: not measured yet); both put back.
    fn with_fit<T>(cost_ns: u64, body: impl FnOnce() -> T) -> T {
        let was = HALT_POLL_FIT.swap(true, Ordering::SeqCst);
        let cost = HALT_WAKE_COST_NS.swap(cost_ns, Ordering::SeqCst);
        let r = body();
        HALT_WAKE_COST_NS.store(cost, Ordering::SeqCst);
        HALT_POLL_FIT.store(was, Ordering::SeqCst);
        r
    }

    /// A histogram with `n` wakes in each `(bucket, n)`.
    fn wakes(of: &[(usize, u64)]) -> [u64; WAKE_LATENCY_BUCKETS] {
        let mut hist = [0u64; WAKE_LATENCY_BUCKETS];
        for &(bucket, n) in of {
            hist[bucket] += n;
        }
        hist
    }

    #[test]
    fn what_a_wake_out_of_a_halt_costs_is_the_top_of_its_medians_band() {
        // Real hardware: most of them between 2 and 4 us.
        assert_eq!(
            halt_wake_cost(&wakes(&[(1, 20), (2, 70), (3, 10)])),
            Some(4_000)
        );
        // An emulator: between 32 and 64 us.
        assert_eq!(
            halt_wake_cost(&wakes(&[(5, 30), (6, 480), (7, 160)])),
            Some(64_000)
        );
        // Under a microsecond is the first band, and its top is one.
        assert_eq!(halt_wake_cost(&wakes(&[(0, 100)])), Some(1_000));
        // The last band has no top of its own: it reads as its bottom's
        // double, which is past any window that can be set.
        assert_eq!(
            halt_wake_cost(&wakes(&[(WAKE_LATENCY_BUCKETS - 1, 100)])),
            Some((1u64 << (WAKE_LATENCY_BUCKETS - 1)) * 1_000)
        );
    }

    #[test]
    fn a_few_wakes_that_waited_out_something_else_do_not_set_the_cost() {
        // Five stalls of 16 ms or more among 95 wakes of 2-4 us: a mean
        // would say 800 us. The median says what a wake costs.
        let hist = wakes(&[(2, 95), (WAKE_LATENCY_BUCKETS - 1, 5)]);
        assert_eq!(halt_wake_cost(&hist), Some(4_000));
    }

    #[test]
    fn too_few_wakes_out_of_a_halt_say_nothing_of_what_one_costs() {
        assert_eq!(halt_wake_cost(&wakes(&[])), None);
        assert_eq!(
            halt_wake_cost(&wakes(&[(2, HALT_WAKE_COST_SAMPLES - 1)])),
            None
        );
        assert_eq!(
            halt_wake_cost(&wakes(&[(2, HALT_WAKE_COST_SAMPLES)])),
            Some(4_000)
        );
    }

    #[test]
    fn the_window_is_twice_what_a_wake_out_of_a_halt_costs_and_no_longer_than_set() {
        // 2-4 us a wake: 8 us of polling, against the 100 set.
        assert_eq!(fitted_poll_window(100_000, 4_000), 8_000);
        // 32-64 us a wake, an emulator: the whole window, as it was.
        assert_eq!(fitted_poll_window(100_000, 64_000), 100_000);
        // Not measured yet: the whole window, as it was.
        assert_eq!(fitted_poll_window(100_000, 0), 100_000);
        // A shorter window set on the command line is the longest there is.
        assert_eq!(fitted_poll_window(5_000, 4_000), 5_000);
        // The poll turned off stays off, whatever a wake costs.
        assert_eq!(fitted_poll_window(0, 4_000), 0);
        assert_eq!(fitted_poll_window(0, 0), 0);
        for cost in [0, 1, 999, 4_000, 64_000, u64::MAX] {
            for cap in [0, 1, 8_000, 100_000] {
                assert!(fitted_poll_window(cap, cost) <= cap);
            }
        }
    }

    #[test]
    fn a_poll_lasts_what_the_machine_makes_it_worth() {
        let _g = fresh();
        let looks = AtomicU64::new(0);
        let (_, _, _, spun) = halt_poll_fit_stats();
        // A second of window set, 10 us a wake: 20 us of polling.
        let found = with_halt_poll(1_000_000_000, || {
            with_fit(10_000, || {
                assert_eq!(halt_poll_fit_stats().1, 20_000);
                halt_poll(
                    3,
                    || {
                        looks.fetch_add(1, Ordering::SeqCst);
                        false
                    },
                    || false,
                )
            })
        });
        assert!(!found);
        // The clock moves 10 us a read: a few reads, against the hundred
        // thousand the window set would have taken.
        let n = looks.load(Ordering::SeqCst);
        let every = (HALT_POLL_CLOCK_EVERY / HALT_POLL_LOOK_EVERY) as u64;
        assert!(n <= 4 * every + 1, "{} looks in a 20 us window", n);
        let spun = halt_poll_fit_stats().3 - spun;
        assert!(
            (20_000..=40_000).contains(&spun),
            "a 20 us poll that ran out spun {} ns",
            spun
        );
    }

    #[test]
    fn with_the_cost_unknown_a_poll_lasts_the_whole_window() {
        let _g = fresh();
        let looks = AtomicU64::new(0);
        let found = with_halt_poll(50_000, || {
            with_fit(0, || {
                halt_poll(
                    3,
                    || {
                        looks.fetch_add(1, Ordering::SeqCst);
                        false
                    },
                    || false,
                )
            })
        });
        assert!(!found);
        let n = looks.load(Ordering::SeqCst);
        let every = (HALT_POLL_CLOCK_EVERY / HALT_POLL_LOOK_EVERY) as u64;
        assert!(
            (2 * every..=7 * every + 1).contains(&n),
            "{} looks in a 50 us window",
            n
        );
    }

    #[test]
    fn with_the_fit_off_a_poll_lasts_the_whole_window_whatever_a_wake_costs() {
        let _g = fresh();
        let was = HALT_POLL_FIT.swap(false, Ordering::SeqCst);
        let cost = HALT_WAKE_COST_NS.swap(4_000, Ordering::SeqCst);
        let looks = AtomicU64::new(0);
        let (window, found) = with_halt_poll(50_000, || {
            (
                halt_poll_fit_stats().1,
                halt_poll(
                    3,
                    || {
                        looks.fetch_add(1, Ordering::SeqCst);
                        false
                    },
                    || false,
                ),
            )
        });
        HALT_WAKE_COST_NS.store(cost, Ordering::SeqCst);
        HALT_POLL_FIT.store(was, Ordering::SeqCst);
        assert_eq!(window, 50_000);
        assert!(!found);
        let every = (HALT_POLL_CLOCK_EVERY / HALT_POLL_LOOK_EVERY) as u64;
        assert!(looks.load(Ordering::SeqCst) >= 2 * every);
    }

    #[test]
    fn only_a_wake_another_cpu_sent_to_a_halted_one_counts_towards_the_cost() {
        let halt = WAKE_ENTRY_HALT_KICKED as usize;
        assert!(is_ipi_wake_out_of_halt(halt, 1, 0));
        assert!(is_ipi_wake_out_of_halt(halt, 0, 7));
        // Published by the halted CPU's own interrupt handler: no
        // interrupt travelled for it, and one CPU has no other kind.
        assert!(!is_ipi_wake_out_of_halt(halt, 0, 0));
        assert!(!is_ipi_wake_out_of_halt(halt, 7, 7));
        // From another CPU, to one that was not taken out of a halt for it.
        for reason in [
            WAKE_ENTRY_AFTER_POLL,
            WAKE_ENTRY_SKIPPED_HALT,
            WAKE_ENTRY_RESUMED,
            WAKE_ENTRY_HALT_TIMER,
            WAKE_ENTRY_HALT_POLLED,
        ] {
            assert!(!is_ipi_wake_out_of_halt(reason as usize, 1, 0));
        }
    }

    /// Put the histogram the cost is read from, its count and the cost
    /// itself aside, run `body` over an empty one, and put them back.
    fn with_no_wakes_measured<T>(body: impl FnOnce() -> T) -> T {
        let saved: std::vec::Vec<u64> = HALT_IPI_WAKE_HIST
            .iter()
            .map(|c| c.swap(0, Ordering::SeqCst))
            .collect();
        let wakes = HALT_IPI_WAKES.swap(0, Ordering::SeqCst);
        let cost = HALT_WAKE_COST_NS.swap(0, Ordering::SeqCst);
        let r = body();
        for (c, v) in HALT_IPI_WAKE_HIST.iter().zip(saved) {
            c.store(v, Ordering::SeqCst);
        }
        HALT_IPI_WAKES.store(wakes, Ordering::SeqCst);
        HALT_WAKE_COST_NS.store(cost, Ordering::SeqCst);
        r
    }

    #[test]
    fn the_cost_is_read_from_the_wakes_that_count_and_from_no_others() {
        let _g = fresh();
        with_no_wakes_measured(|| {
            // Too few: what was known stands.
            HALT_IPI_WAKE_HIST[3].store(HALT_WAKE_COST_SAMPLES - 1, Ordering::SeqCst);
            refit_halt_wake_cost();
            assert_eq!(HALT_WAKE_COST_NS.load(Ordering::SeqCst), 0);
            // Enough, between 4 and 8 us: 8 us.
            HALT_IPI_WAKE_HIST[3].store(HALT_WAKE_COST_SAMPLES, Ordering::SeqCst);
            refit_halt_wake_cost();
            assert_eq!(HALT_WAKE_COST_NS.load(Ordering::SeqCst), 8_000);
            // The wakes that came by other roads are in other histograms,
            // and say nothing of it: those of the probe's own report, even
            // under the same entry.
            let row = &WAKE_ENTRY_HIST[WAKE_ENTRY_HALT_KICKED as usize];
            row[10].fetch_add(1_000, Ordering::SeqCst);
            refit_halt_wake_cost();
            assert_eq!(HALT_WAKE_COST_NS.load(Ordering::SeqCst), 8_000);
            row[10].fetch_sub(1_000, Ordering::SeqCst);
        });
    }

    #[test]
    fn a_serviced_wake_from_another_cpu_out_of_a_halt_is_measured_and_refits_the_window() {
        let _g = fresh();
        fn clock() -> u64 {
            7_000
        }
        let saved = NOW_NS_HOOK.swap(clock as usize, Ordering::SeqCst);
        let me = crate::arch::cpu_id();
        let other = me + 1;
        let bucket = wake_latency_bucket(6_000);
        with_no_wakes_measured(|| {
            // Its own interrupt's wake, out of a halt: not measured.
            note_entry_reason(WAKE_ENTRY_HALT_KICKED);
            note_wake_serviced(pack_wake_stamp(me, 1_000));
            // Another CPU's wake, to a CPU that was not halted: not measured.
            note_entry_reason(WAKE_ENTRY_AFTER_POLL);
            note_wake_serviced(pack_wake_stamp(other, 1_000));
            assert_eq!(HALT_IPI_WAKES.load(Ordering::SeqCst), 0);
            // Another CPU's wake that took this one out of its halt, 6 us
            // before it was serviced: measured, each one.
            for n in 1..=HALT_WAKE_COST_SAMPLES {
                note_entry_reason(WAKE_ENTRY_HALT_KICKED);
                note_wake_serviced(pack_wake_stamp(other, 1_000));
                assert_eq!(HALT_IPI_WAKES.load(Ordering::SeqCst), n);
            }
            assert_eq!(
                HALT_IPI_WAKE_HIST[bucket].load(Ordering::SeqCst),
                HALT_WAKE_COST_SAMPLES
            );
            // 4-8 us a wake, and enough of them: the cost is known without
            // anybody asking, and a 100 us window set is 16 us of polling.
            assert_eq!(HALT_WAKE_COST_NS.load(Ordering::SeqCst), 8_000);
            let was = HALT_POLL_FIT.swap(true, Ordering::SeqCst);
            let window = with_halt_poll(100_000, || halt_poll_fit_stats().1);
            HALT_POLL_FIT.store(was, Ordering::SeqCst);
            assert_eq!(window, 16_000);
        });
        note_entry_reason(WAKE_ENTRY_RESUMED);
        NOW_NS_HOOK.store(saved, Ordering::SeqCst);
    }

    #[test]
    fn a_reschedule_request_ends_the_idle_poll() {
        let _g = fresh();
        NEED_RESCHED.store(1 << 3, Ordering::SeqCst);
        let looks = AtomicU64::new(0);
        let found = with_halt_poll(1_000_000_000, || {
            halt_poll(
                3,
                || {
                    looks.fetch_add(1, Ordering::SeqCst);
                    false
                },
                || false,
            )
        });
        assert!(found, "the poll sat out a second with a request pending");
        assert_eq!(looks.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_wake_for_a_polling_cpu_sends_no_ipi_but_one_for_a_halted_cpu_does() {
        let _g = fresh();
        POLLING_CPUS.store(1 << 3, Ordering::SeqCst);
        request_resched(3);
        assert!(pending(3), "the poller is told through the request bit");
        assert_eq!(kicks(), 0, "an IPI was sent to a CPU polling its queue");
        // Past the poll and into the halt: the kick is needed again.
        POLLING_CPUS.store(0, Ordering::SeqCst);
        set_cpu_sleeping(3, true);
        request_resched(3);
        assert_eq!(kicks(), 1, "a halted CPU slept through the wake");
        set_cpu_sleeping(3, false);
    }

    #[test]
    fn a_rescue_request_ends_the_idle_poll() {
        let _g = fresh();
        // A peer asked this CPU to come for a task pinned here but queued on
        // the peer, and the request bit that came with it was already
        // cleared by a scan past its rescue: the poll must not sit out the
        // window and halt with only the rescue request left to show for it.
        note_rescue_kick(3);
        let found = with_halt_poll(1_000_000_000, || halt_poll(3, || false, || false));
        RESCUE_KICK[3].0.store(0, Ordering::SeqCst);
        assert!(found, "the poll sat out a second with a rescue pending");
    }

    /// The kick of a parked frame's CPU: a reschedule request for a CPU
    /// busy with a task, nothing more for one in the idle poll, which looks
    /// at it, and an interrupt for one that halted.
    #[test]
    fn a_weak_kick_interrupts_a_halted_cpu_and_asks_a_busy_one_to_yield() {
        let _g = fresh();
        let me = crate::arch::cpu_id() as usize;
        let peer = if me == 3 { 2 } else { 3 };
        WEAK_KICK[peer].0.store(0, Ordering::SeqCst);
        let (_, ipis_before) = weak_halt_stats();
        // Busy computing (a vCPU in its guest): it is asked to yield at its
        // next trap, and the IPI brings that trap now -- one IPI for any
        // number of kicks while the request is pending.
        kick_weak_turn(peer);
        assert!(weak_kick_before_halt(peer), "the kick was not stored");
        assert!(pending(peer), "a busy CPU was left to finish its slice");
        assert_eq!(kicks(), 1, "no IPI for a busy CPU");
        kick_weak_turn(peer);
        assert_eq!(
            kicks(),
            1,
            "a second IPI while the first request is pending"
        );
        assert_eq!(weak_halt_stats().1, ipis_before, "counted as a halt kick");
        clear_need_resched(peer);
        let base = kicks();
        // In the idle poll: the poll looks at the kick.
        WEAK_KICK[peer].0.store(0, Ordering::SeqCst);
        POLLING_CPUS.store(1 << peer, Ordering::SeqCst);
        kick_weak_turn(peer);
        assert!(weak_kick_before_halt(peer));
        assert_eq!(kicks(), base, "an IPI for a CPU polling before its halt");
        POLLING_CPUS.store(0, Ordering::SeqCst);
        // Halted: only an interrupt brings it out.
        WEAK_KICK[peer].0.store(0, Ordering::SeqCst);
        set_cpu_sleeping(peer, true);
        kick_weak_turn(peer);
        assert!(weak_kick_before_halt(peer));
        assert_ne!(
            kicked() & (1 << peer),
            0,
            "a halted CPU slept through its kick"
        );
        assert_eq!(kicks(), base + 1);
        assert_eq!(weak_halt_stats().1, ipis_before + 1);
        set_cpu_sleeping(peer, false);
        // From the CPU itself (an interrupt handler that ended its halt):
        // it is awake already.
        set_cpu_sleeping(me, true);
        kick_weak_turn(me);
        assert_eq!(kicks(), base + 1, "a CPU sent itself an IPI");
        clear_need_resched(peer);
        set_cpu_sleeping(me, false);
        WEAK_KICK[me].0.store(0, Ordering::SeqCst);
        WEAK_KICK[peer].0.store(0, Ordering::SeqCst);
    }

    /// The pairing a halt with a frame parked rests on: the kick is stored
    /// and then the sleeping mask read, "sleeping" is published and then the
    /// kick read. Raced many times, one side always sees the other -- a kick
    /// neither seen before the halt nor sent as an interrupt is a thread
    /// that waits for its answer until the next tick.
    #[test]
    fn a_kick_racing_the_halt_is_seen_or_sent() {
        let _g = fresh();
        let me = crate::arch::cpu_id() as usize;
        let peer = if me == 3 { 2 } else { 3 };
        for round in 0..2000 {
            WEAK_KICK[peer].0.store(0, Ordering::SeqCst);
            set_cpu_sleeping(peer, false);
            KICK_COUNT.store(0, Ordering::SeqCst);
            let start = std::sync::Barrier::new(2);
            let seen = std::thread::scope(|s| {
                let halter = s.spawn(|| {
                    start.wait();
                    set_cpu_sleeping(peer, true);
                    weak_kick_before_halt(peer)
                });
                start.wait();
                kick_weak_turn(peer);
                halter.join().unwrap()
            });
            assert!(
                seen || kicks() == 1,
                "round {}: the kick was neither seen before the halt nor sent to it",
                round
            );
        }
        set_cpu_sleeping(peer, false);
        WEAK_KICK[peer].0.store(0, Ordering::SeqCst);
    }

    #[test]
    fn a_backlog_kick_reaches_a_polling_cpu_through_its_request_bit() {
        let _g = fresh();
        let saved = set_executor_ready_mask_for_test(0b1111);
        IDLE_KICK_PENDING.store(0, Ordering::SeqCst);
        let me = crate::arch::cpu_id() as usize;
        let peer = if me == 3 { 2 } else { 3 };
        // Polling, so not in the sleeping set: before, the kick skipped it,
        // and it polled past the backlog and halted with nobody to wake it.
        POLLING_CPUS.store(1 << peer, Ordering::SeqCst);
        kick_idle_for_set_aside(1 << peer, me);
        assert!(
            pending(peer),
            "the polling CPU was never told of the backlog"
        );
        assert_eq!(kicks(), 0, "an IPI was sent to a CPU polling its queue");
        // Halted by the time the bit lands: then the IPI is still owed.
        NEED_RESCHED.store(0, Ordering::SeqCst);
        set_cpu_sleeping(peer, true);
        kick_idle_for_set_aside(1 << peer, me);
        assert_eq!(kicks(), 1, "a halted CPU slept through the backlog");
        set_cpu_sleeping(peer, false);
        IDLE_KICK_PENDING.store(0, Ordering::SeqCst);
        set_executor_ready_mask_for_test(saved);
    }

    #[test]
    fn a_burst_of_wakes_for_one_cpu_costs_one_ipi() {
        let _g = fresh();
        // A 64-entry socket queue draining, or N threads released from one
        // futex: the first request is what makes the CPU look, and it will see
        // all of them when it does.
        for _ in 0..8 {
            request_resched(3);
        }
        assert!(pending(3));
        assert_eq!(kicks(), 1, "the coalesced burst sent {} IPIs", kicks());
    }

    #[test]
    fn a_cpu_that_parks_after_the_request_is_still_kicked_out_of_halt() {
        let _g = fresh();
        request_resched(3);
        assert_eq!(kicks(), 1);
        // The request is already outstanding, so the cheap path would return
        // having done nothing — but CPU 3 has since entered the halt window and
        // will not look again until its next tick without an interrupt.
        set_cpu_sleeping(3, true);
        request_resched(3);
        assert_eq!(kicks(), 2, "a halted CPU slept through the wake");
    }

    /// The halt protocol end to end, the way `Executor::run` performs it:
    /// publish sleeping, recheck the queue, halt — against a remote wake that
    /// lands in each of the three windows. Every piece had a test; the
    /// sequence did not.
    #[test]
    fn the_halt_protocol_never_sleeps_through_a_remote_wake() {
        let _g = fresh();
        let tc = TaskCollection::new(0);
        let key = tc.add_task(core::future::pending::<()>(), None);
        let (_k, _t, waker) = tc.take_task().unwrap();
        waker.mark_borrowed(false);
        assert!(!tc.has_ready(), "a drained queue still looked ready");
        let (_, p, s) = unpack_key(key);

        // Window 1: wake arrives BEFORE we publish sleeping. The recheck
        // must see it; no IPI is needed and none is owed.
        tc.get_mut_inner(DEFAULT_PRIORITY).pages[p].notify(s);
        set_cpu_sleeping(0, true);
        assert!(
            tc.has_ready(),
            "halted through a wake that was already published"
        );
        set_cpu_sleeping(0, false);
        drain_one(&tc);

        // Window 2: wake arrives AFTER sleeping is published but BEFORE the
        // recheck. The waker reads the sleeping mask and kicks; the recheck
        // also sees the bit. Either path alone suffices; both must agree.
        set_cpu_sleeping(0, true);
        waker.wake_by_ref();
        assert!(tc.has_ready());
        assert_eq!(kicked() & 1, 1, "a CPU in the halt window was not kicked");
        set_cpu_sleeping(0, false);
        drain_one(&tc);

        // Window 3: wake arrives after the recheck said "nothing", with the
        // CPU already committed to `wait_for_interrupt`. Only the IPI can
        // save it, and the sleeping bit is what makes the waker send one.
        KICKED.store(0, Ordering::SeqCst);
        set_cpu_sleeping(0, true);
        assert!(!tc.has_ready());
        waker.wake_by_ref();
        assert_eq!(
            kicked() & 1,
            1,
            "the wake fell into the check-then-halt window"
        );
        set_cpu_sleeping(0, false);

        // And once awake, nobody is kicked for a wake we will see on our own
        // next pass — but the request bit is still published so a busy CPU
        // preempts for it.
        drain_one(&tc);
        KICKED.store(0, Ordering::SeqCst);
        NEED_RESCHED.store(0, Ordering::SeqCst);
        waker.wake_by_ref();
        assert_eq!(kicked(), 0, "an awake CPU sent itself an IPI");
        assert!(pending(0));
    }

    fn drain_one(tc: &TaskCollection) {
        let (_k, _t, w) = tc
            .take_task()
            .expect("the published wake was not handed out");
        w.mark_borrowed(false);
    }

    #[test]
    fn narrowing_an_affinity_mask_kicks_a_cpu_the_new_mask_allows() {
        let _g = fresh();
        let saved = set_executor_ready_mask_for_test(0b111);
        // We are CPU 0 (host `cpu_id`). The thread moves itself to {2}:
        // CPU 2 must be told now, not when CPU 0's generator next refuses it.
        affinity_changed(1 << 2);
        assert_eq!(kicked(), 1 << 2, "the new home was not told");
        assert!(pending(2));

        // A mask that still allows us is not a move: nobody is kicked for a
        // task that keeps running right here.
        KICKED.store(0, Ordering::SeqCst);
        affinity_changed(0b1);
        assert_eq!(kicked(), 0, "a CPU was kicked for a task that did not move");

        // Several allowed CPUs: exactly one is kicked (steal is the fan-out).
        KICKED.store(0, Ordering::SeqCst);
        KICK_COUNT.store(0, Ordering::SeqCst);
        NEED_RESCHED.store(0, Ordering::SeqCst);
        affinity_changed(0b110);
        assert_eq!(kicks(), 1, "a mask of two CPUs raised {} IPIs", kicks());

        // An empty mask is rejected upstream; defensively a no-op here.
        KICKED.store(0, Ordering::SeqCst);
        affinity_changed(0);
        assert_eq!(kicked(), 0);
        set_executor_ready_mask_for_test(saved);
    }

    #[test]
    fn waking_ourselves_publishes_the_request_but_sends_no_interrupt() {
        let _g = fresh();
        // Raised from IRQ context on the CPU running the hog: exactly the case
        // that must preempt, and exactly the case where an IPI to ourselves
        // buys nothing — we reach the trap path on our own.
        request_resched(0);
        assert!(pending(0));
        assert_eq!(kicks(), 0, "a CPU sent itself an interrupt");
    }

    #[test]
    fn waking_ourselves_while_halted_does_send_one() {
        let _g = fresh();
        set_cpu_sleeping(0, true);
        request_resched(0);
        assert_eq!(kicked(), 1);
    }

    #[test]
    fn the_request_is_taken_exactly_once() {
        let _g = fresh();
        request_resched(0);
        assert!(take_need_resched(), "the yield never happened");
        assert!(!take_need_resched(), "one wake made the thread yield twice");
        assert!(!pending(0));
    }

    #[test]
    fn an_empty_run_queue_drops_the_request_so_the_next_wake_still_kicks() {
        let _g = fresh();
        request_resched(1);
        assert_eq!(kicks(), 1);
        // The executor found nothing to run: there is nothing left to preempt
        // *for*, and a bit left set would swallow the next genuine wake's IPI.
        clear_need_resched(1);
        assert!(!pending(1));
        request_resched(1);
        assert_eq!(
            kicks(),
            2,
            "the next wake was coalesced into a dead request"
        );
    }

    #[test]
    fn the_counters_count_requests_and_the_yields_they_caused() {
        let _g = fresh();
        let (req0, taken0, _) = wakeup_preempt_stats();
        request_resched(0);
        request_resched(0); // coalesced: not a second request
        assert_eq!(wakeup_preempt_stats().0, req0 + 1);
        assert!(take_need_resched());
        assert_eq!(wakeup_preempt_stats().1, taken0 + 1);
    }

    /// The latch, stated as a test so it cannot come back unnoticed: while a
    /// request for a busy CPU goes unconsumed, every later wake for that CPU
    /// sends no IPI at all, and the woken task waits for whatever interrupt the
    /// target takes next. Coalescing is only free when something consumes the
    /// request; this is why the executor clears it before each queue scan.
    #[test]
    fn a_request_nobody_consumes_swallows_every_later_wake() {
        let _g = fresh();
        let before = wakeup_preempt_stats().2;
        request_resched(1);
        assert_eq!(kicks(), 1, "the first wake did not kick at all");
        request_resched(1);
        request_resched(1);
        assert_eq!(kicks(), 1, "a second IPI went out with one request pending");
        assert_eq!(
            wakeup_preempt_stats().2 - before,
            2,
            "the swallowed wakes were not counted, so the latch stays invisible"
        );
    }

    /// …and clearing the bit, which the executor now does before every scan
    /// rather than only when its queue drains, puts the IPI back.
    #[test]
    fn clearing_the_request_puts_the_next_wakes_ipi_back() {
        let _g = fresh();
        request_resched(1);
        request_resched(1);
        assert_eq!(kicks(), 1);
        clear_need_resched(1);
        let suppressed = wakeup_preempt_stats().2;
        request_resched(1);
        assert_eq!(kicks(), 2, "the wake after the clear was still swallowed");
        assert_eq!(
            wakeup_preempt_stats().2,
            suppressed,
            "a wake that did kick was counted as suppressed"
        );
    }

    /// A wake for our own CPU never sends an IPI even with the bit clear — we
    /// are already executing here — so it is not a kick that the latch cost us,
    /// and counting it would make the number read as a latch on a machine that
    /// has none.
    #[test]
    fn a_wake_for_our_own_cpu_is_not_a_kick_the_latch_swallowed() {
        let _g = fresh();
        request_resched(0);
        assert_eq!(kicks(), 0, "we sent ourselves an interrupt");
        let suppressed = wakeup_preempt_stats().2;
        request_resched(0);
        assert_eq!(
            wakeup_preempt_stats().2,
            suppressed,
            "a kick that was never going to be sent was counted as swallowed"
        );
    }

    /// A halted target is the one case the early return still kicks: it has to
    /// leave `hlt` or the wake waits for its tick. That is a delivered IPI, not
    /// a suppressed one.
    #[test]
    fn a_pending_request_still_kicks_a_target_that_went_to_sleep() {
        let _g = fresh();
        request_resched(1);
        let suppressed = wakeup_preempt_stats().2;
        set_cpu_sleeping(1, true);
        request_resched(1);
        assert_eq!(kicks(), 2, "the halted target was left asleep");
        assert_eq!(
            wakeup_preempt_stats().2,
            suppressed,
            "a kick that was sent was counted as suppressed"
        );
    }

    #[test]
    fn with_wake_preemption_off_a_busy_cpu_finishes_its_slice() {
        let _g = fresh();
        set_wakeup_preempt(false);
        request_resched(2);
        assert!(!pending(2), "a request was published with preemption off");
        assert_eq!(kicks(), 0);
        // …but a halted CPU is still kicked, or the wake waits for its tick.
        set_cpu_sleeping(2, true);
        request_resched(2);
        assert_eq!(kicked(), 1 << 2);
        set_wakeup_preempt(true);
    }

    #[test]
    fn the_plain_delivery_kick_only_fires_for_a_halted_owner() {
        let _g = fresh();
        // Nothing to preempt for — the task is already checked out to an
        // executor — but a halted owner still has to be woken to deliver it.
        maybe_send_resched_ipi(4);
        assert_eq!(kicks(), 0);
        set_cpu_sleeping(4, true);
        maybe_send_resched_ipi(4);
        assert_eq!(kicked(), 1 << 4);
        assert!(
            !pending(4),
            "a delivery kick published a preemption request"
        );
    }

    #[test]
    fn an_id_that_names_no_cpu_does_not_get_to_shift_or_index() {
        let _g = fresh();
        // `1u64 << n` is undefined past 63 and on x86 wraps to bit `n % 64`, so
        // an unchecked id does not merely fail — it answers for another CPU.
        request_resched(64);
        request_resched(255);
        maybe_send_resched_ipi(64);
        maybe_send_resched_ipi(255);
        set_cpu_sleeping(64, true);
        set_cpu_sleeping(usize::MAX, true);
        clear_need_resched(64);
        clear_need_resched(usize::MAX);
        assert_eq!(NEED_RESCHED.load(Ordering::SeqCst), 0);
        assert_eq!(SLEEPING_CPUS.load(Ordering::SeqCst), 0);
        assert_eq!(kicks(), 0);
    }

    #[test]
    fn leaving_the_halt_window_clears_the_bit_it_set() {
        let _g = fresh();
        set_cpu_sleeping(5, true);
        assert_eq!(SLEEPING_CPUS.load(Ordering::SeqCst), 1 << 5);
        set_cpu_sleeping(5, false);
        assert_eq!(SLEEPING_CPUS.load(Ordering::SeqCst), 0);
        // And a wake for a CPU that woke up on its own is not an IPI.
        request_resched(5);
        assert_eq!(kicks(), 1); // the busy-CPU preemption kick, not a halt kick
        assert!(pending(5));
    }

    // ── the ready set the scans are bounded by ─────────────────────────────

    #[test]
    fn the_boot_cpu_counts_as_ready_before_anyone_marks_it() {
        // The lock, although this only reads: every other test that writes the
        // mask takes it, and the mask is a module global. Without it this
        // reads whatever a concurrent `placement_tests` or `with_runtime_tests`
        // had installed at that instant -- both of them legitimately set a
        // mask with CPU 0 out of it.
        let _g = test_lock();
        // Tasks are spawned before any CPU reaches `run_until_idle`, and they
        // have to land somewhere that will actually poll them.
        assert!(is_executor_ready(0));
        assert!(executor_ready_mask() & 1 != 0);
    }

    #[test]
    fn an_id_past_the_mask_is_never_ready() {
        assert!(!is_executor_ready(64));
        assert!(!is_executor_ready(usize::MAX));
    }

    #[test]
    fn the_scan_bound_reaches_the_highest_ready_cpu_even_with_holes_below_it() {
        let _g = test_lock();
        let saved = EXECUTOR_READY.load(Ordering::SeqCst);
        // CPU 1 never came up; CPU 2 did. A bound of "number of ready CPUs"
        // would be 2 and would stop before CPU 2 — the hole has to be counted.
        EXECUTOR_READY.store(0b101, Ordering::SeqCst);
        assert_eq!(num_online_cpus(), 3);
        assert!(!is_executor_ready(1));
        assert!(is_executor_ready(2));
        EXECUTOR_READY.store(1u64 << 63, Ordering::SeqCst);
        assert_eq!(num_online_cpus(), 64);
        EXECUTOR_READY.store(0, Ordering::SeqCst);
        assert_eq!(num_online_cpus(), 1, "a scan must still cover the boot CPU");
        EXECUTOR_READY.store(saved, Ordering::SeqCst);
    }
}

/// Whether a cpu id that the scheduler will act on also has somewhere to put
/// the state it keeps for it.
///
/// Two shapes bound a cpu id here (see the `const _` at the top of the file):
/// a bit in a `u64` set, and a slot in a `[_; MAX_CORE_NUM]` array. The
/// interesting ids are the ones that fit one and not the other — `lock`'s
/// `NO_CPU` (255) for a CPU whose hardware id never got a logical one, and
/// anything from `MAX_CORE_NUM` up on a build that lowered it.
#[cfg(test)]
mod cpu_id_bounds_tests {
    use super::*;

    /// `lock::current_cpu_id()`'s answer for a CPU with no dense logical id.
    /// Spelled out rather than imported so the test states the number the
    /// guards have to survive.
    const NO_CPU: usize = 255;

    fn test_lock() -> std::sync::MutexGuard<'static, ()> {
        resched_test_lock()
    }

    #[test]
    fn a_cpu_with_no_logical_id_gets_no_runtime_slot() {
        // The panicking `force` is what `run_until_idle` and `warm_runtimes`
        // used to call with exactly this number, one line into the scheduler.
        assert!(GLOBAL_RUNTIME.try_force(NO_CPU).is_none());
        assert!(GLOBAL_RUNTIME.try_force(MAX_CORE_NUM).is_none());
        assert!(GLOBAL_RUNTIME.try_force(usize::MAX).is_none());
        // `get` already answered this correctly; `force` is the one that did not.
        assert!(GLOBAL_RUNTIME.get(NO_CPU).is_none());
    }

    #[test]
    fn the_steal_scan_bound_never_runs_past_its_scratch_array() {
        // `steal_task_inner` walks `0..num_online_cpus()` and writes
        // `candidates[n]` — a `[_; MAX_CORE_NUM]` reached through a raw
        // pointer, with no bounds check to catch it. Whatever the ready mask
        // says, the bound has to stay inside the array.
        let _g = test_lock();
        let saved = EXECUTOR_READY.load(Ordering::SeqCst);
        EXECUTOR_READY.store(u64::MAX, Ordering::SeqCst);
        assert!(
            num_online_cpus() <= MAX_CORE_NUM,
            "the scan would write past the end of STEAL_CANDIDATES"
        );
        EXECUTOR_READY.store(saved, Ordering::SeqCst);
    }

    #[test]
    fn a_cpu_without_a_slot_is_never_announced_as_ready() {
        // Announcing it is what makes the scan count up to it: placement would
        // then `force` a slot it does not have, and the steal scan would rank
        // it as a victim.
        let _g = test_lock();
        let saved = EXECUTOR_READY.load(Ordering::SeqCst);
        EXECUTOR_READY.store(0, Ordering::SeqCst);
        mark_executor_ready(NO_CPU);
        mark_executor_ready(MAX_CORE_NUM);
        assert_eq!(
            EXECUTOR_READY.load(Ordering::SeqCst),
            0,
            "a cpu with no runtime slot was announced to the scans"
        );
        assert!(!is_executor_ready(NO_CPU));
        assert!(!is_executor_ready(MAX_CORE_NUM));
        EXECUTOR_READY.store(saved, Ordering::SeqCst);
    }

    #[test]
    fn a_cpu_without_a_slot_cannot_park_itself_in_the_sleeping_set() {
        // A stuck bit here is worse than a missing one: `request_resched`
        // would keep sending the wake IPI to a CPU that is not there, on
        // every wake, for the life of the machine.
        let _g = test_lock();
        let saved = SLEEPING_CPUS.load(Ordering::SeqCst);
        SLEEPING_CPUS.store(0, Ordering::SeqCst);
        set_cpu_sleeping(NO_CPU, true);
        set_cpu_sleeping(MAX_CORE_NUM, true);
        assert_eq!(SLEEPING_CPUS.load(Ordering::SeqCst), 0);
        SLEEPING_CPUS.store(saved, Ordering::SeqCst);
    }

    #[test]
    fn a_wake_aimed_at_a_cpu_without_a_slot_is_dropped_quietly() {
        // `owner` arrives as a `u8` straight off a waker page, so NO_CPU is
        // exactly what an unstamped page hands over.
        let _g = test_lock();
        let saved = NEED_RESCHED.load(Ordering::SeqCst);
        NEED_RESCHED.store(0, Ordering::SeqCst);
        request_resched(NO_CPU as u8);
        maybe_send_resched_ipi(NO_CPU as u8);
        assert_eq!(
            NEED_RESCHED.load(Ordering::SeqCst),
            0,
            "a reschedule was published for a cpu that has no run queue"
        );
        clear_need_resched(NO_CPU);
        clear_need_resched(MAX_CORE_NUM);
        assert_eq!(NEED_RESCHED.load(Ordering::SeqCst), 0);
        NEED_RESCHED.store(saved, Ordering::SeqCst);
    }

    #[test]
    fn an_affinity_kick_never_names_a_cpu_without_a_slot() {
        // The mask is 64 bits wide and `sched_setaffinity` is not the only way
        // one is built, so a bit above the slot range has to be treated as the
        // hole it is rather than followed into `force`.
        let ready = u64::MAX;
        let target = pick_affinity_kick_target(u64::MAX, 0, ready, 0);
        if let Some(t) = target {
            assert!(
                usize::from(t) < MAX_CORE_NUM,
                "picked cpu {} as a kick target, which has no run queue",
                t
            );
        }
        if let Some(home) = affinity_home(u64::MAX, ready) {
            assert!(
                home < MAX_CORE_NUM,
                "picked cpu {} to be born on, which has no run queue",
                home
            );
        }
    }
}

/// The stack-depth question used to have three answers in this file and the
/// narrowest of them was the one that decides whether another `Box<dyn Fn>`
/// gets dispatched. These pin the one answer they now share, at every edge
/// where they used to differ.
#[cfg(test)]
mod stack_danger_tests {
    use super::*;
    use crate::{GUARD_SIZE, STACK_SIZE, TOP_GUARD_SIZE};

    /// A plausible `stack_base`: page-aligned, high enough that the bottom
    /// guard does not run off the bottom of the address space.
    const BASE: usize = 0x8000_0000 + GUARD_SIZE;
    const TOP: usize = BASE + STACK_SIZE;
    /// The threshold both callers use today (128 KiB).
    const LOW: usize = 128 * 1024;

    #[test]
    fn a_stack_with_room_to_spare_is_not_in_danger() {
        assert!(!stack_in_danger(TOP - 8, BASE, LOW), "a nearly empty stack");
        assert!(
            !stack_in_danger(BASE + STACK_SIZE / 2, BASE, LOW),
            "half used"
        );
        assert!(
            !stack_in_danger(BASE + LOW, BASE, LOW),
            "exactly the threshold is still enough room: the check is 'less \
             than', and moving that edge changes when every IRQ hook fires"
        );
    }

    #[test]
    fn one_byte_past_the_low_water_mark_is_danger() {
        assert!(stack_in_danger(BASE + LOW - 1, BASE, LOW));
    }

    #[test]
    fn a_stack_pointer_exactly_on_the_base_has_nothing_left() {
        assert!(
            stack_in_danger(BASE, BASE, LOW),
            "zero bytes remaining is the most dangerous value the pointer can \
             hold, and the strict `>` this used to be said it was fine"
        );
    }

    #[test]
    fn a_stack_pointer_in_the_bottom_guard_has_already_escaped() {
        assert!(
            stack_in_danger(BASE - 1, BASE, LOW),
            "one byte under the base: a large `sub rsp` steps over the guard \
             pages without touching one, so no fault says so"
        );
        assert!(
            stack_in_danger(BASE - GUARD_SIZE, BASE, LOW),
            "the lowest byte of the bottom guard is still this stack's"
        );
        assert!(
            !stack_in_danger(BASE - GUARD_SIZE - 1, BASE, LOW),
            "below the guard is somebody else's memory, not this stack's news"
        );
    }

    #[test]
    fn a_stack_pointer_in_the_top_guard_is_the_neighbour_coming_down() {
        assert!(
            stack_in_danger(TOP + 8, BASE, LOW),
            "the first slot past usable"
        );
        assert!(stack_in_danger(TOP + TOP_GUARD_SIZE - 1, BASE, LOW));
        assert!(
            !stack_in_danger(TOP + TOP_GUARD_SIZE, BASE, LOW),
            "past the top guard is another executor's allocation"
        );
    }

    #[test]
    fn the_pointer_of_an_empty_stack_is_not_the_top_guard() {
        // `executor_entry` sits at exactly `TOP` between `pop rdi` and `call
        // run_executor`; an IRQ there must not read as an overflow.
        assert!(!stack_in_danger(TOP, BASE, LOW), "nothing is in use at TOP");
        assert!(matches!(
            classify_stack_ptr(TOP, BASE),
            Some(StackPtrRegion::Usable)
        ));
    }

    #[test]
    fn whatever_the_reporter_calls_a_guard_the_preventer_refuses() {
        // `classify_stack_ptr` is the diagnostic side of the same question. It
        // is the one that was right about the edges all along, so anything it
        // places in a guard must also stop heavy IRQ work — that gap is what
        // let a `Box<dyn Fn>` be dispatched on a stack that had already left
        // its usable range.
        for sp in [
            BASE - GUARD_SIZE,
            BASE - 1,
            BASE,
            TOP + 8,
            TOP + TOP_GUARD_SIZE - 1,
        ] {
            let region = classify_stack_ptr(sp, BASE);
            assert!(region.is_some(), "the reporter disowns {:#x}", sp);
            assert!(
                stack_in_danger(sp, BASE, LOW),
                "the reporter calls {:#x} {:?} and the preventer calls it fine",
                sp,
                region.unwrap()
            );
        }
    }

    #[test]
    fn a_pointer_from_another_stack_belongs_to_nobody_here() {
        // The callers ask this of every live executor in turn, so a pointer
        // that is not this stack's must answer no — otherwise an unrelated
        // CPU's deep stack would silence heavy IRQ work everywhere.
        let far = BASE + 64 * (STACK_SIZE + GUARD_SIZE + TOP_GUARD_SIZE);
        assert!(!stack_in_danger(far, BASE, LOW));
        assert!(classify_stack_ptr(far, BASE).is_none());
    }

    #[test]
    fn the_threshold_is_what_decides_and_nothing_else() {
        // Same pointer, two thresholds: the shared predicate has to answer to
        // its caller's mark, because the panic hook and the IRQ hook are free
        // to disagree about how much room is enough.
        let sp = BASE + 64 * 1024;
        assert!(stack_in_danger(sp, BASE, 128 * 1024));
        assert!(!stack_in_danger(sp, BASE, 32 * 1024));
    }
}

/// The parked-frame gate, which had no tests.
///
/// It is the last thing that runs before a CPU switches onto a coroutine
/// stack, and the only thing between the scheduler and a `ret` into a frame
/// that was overwritten, already consumed, or never a frame at all — the
/// `[null-exec]` crash the whole of `docs/README-crash-repro.md` is about. It
/// had no tests because the decision was inside a function taking an
/// `&Executor`, and an `Executor` allocates a 2.6 MiB stack with guard pages.
///
/// Every frame here is real memory this test owns, because the gate reads two
/// words out of it. That is also why two of the mutations these tests kill
/// **abort the process** instead of printing a FAILED line: dropping the
/// alignment check, or reading the frame before deciding the geometry, makes
/// the gate perform the misaligned or wild read it exists to prevent, which is
/// a non-unwinding panic. The thread name and the backtrace still say which
/// test was in flight, and it is the test whose point is that nothing is read.
#[cfg(all(test, target_arch = "x86_64"))]
mod parked_frame_tests {
    use super::*;

    #[test]
    fn resume_addresses_use_the_published_text_range_not_a_fixed_image_size() {
        let lo = KERNEL_TEXT.start as usize + 0x1000;
        let hi = KERNEL_TEXT.start as usize + 0x200_0000;
        assert!(resume_address_in_text(KERNEL_TEXT.end, (lo, hi)));
        assert!(!resume_address_in_text(KERNEL_TEXT.start, (lo, hi)));
        assert!(resume_address_in_text(lo as u64, (lo, hi)));
        assert!(!resume_address_in_text(hi as u64, (lo, hi)));
    }

    #[test]
    fn resume_addresses_keep_the_early_boot_fallback_until_text_is_published() {
        assert!(resume_address_in_text(KERNEL_TEXT.start, (0, 0)));
        assert!(!resume_address_in_text(KERNEL_TEXT.end, (0, 0)));
    }

    /// A resume address inside the kernel image: what `switch.S` pops into
    /// `rip` when the frame is sound.
    const A_TEXT_ADDRESS: u64 = 0xffff_ff00_0004_2000;
    /// A page-table root that is not zero, which is all the gate asks of it.
    const A_LIVE_CR3: u64 = 0x0000_0001_2345_6000;
    /// Nothing the gate accepts, in either slot it reads.
    const GARBAGE: u64 = 0xdead_beef_dead_beef;

    /// A stand-in for an executor stack big enough to park frames in.
    struct Stack {
        mem: alloc::vec::Vec<u64>,
    }

    impl Stack {
        fn new(words: usize) -> Self {
            let mut mem = alloc::vec::Vec::with_capacity(words);
            mem.resize(words, GARBAGE);
            Self { mem }
        }

        fn base(&self) -> usize {
            self.mem.as_ptr() as usize
        }

        fn top(&self) -> usize {
            self.base() + self.mem.len() * 8
        }

        /// Park a sound frame at `sp` and hand it back.
        fn park(&mut self, sp: usize) -> usize {
            self.write(sp, A_LIVE_CR3);
            self.write(sp + 0x38, A_TEXT_ADDRESS);
            sp
        }

        fn write(&mut self, addr: usize, val: u64) {
            let i = (addr - self.base()) / 8;
            self.mem[i] = val;
        }

        fn verdict(&self, sp: usize) -> FrameVerdict {
            // SAFETY: `[base, top)` is this vector's own memory.
            unsafe { classify_parked_frame(sp, self.base(), self.top()) }
        }
    }

    #[test]
    fn a_frame_with_a_live_page_table_and_a_text_return_is_resumable() {
        let mut stack = Stack::new(64);
        let sp = stack.park(stack.base() + 16 * 8);
        assert_eq!(stack.verdict(sp), FrameVerdict::Resumable);
    }

    #[test]
    fn the_two_words_the_gate_reads_are_the_ones_the_switch_pushes() {
        // `switch.S` builds the frame by hand and `switch_contract.rs` pins the
        // offsets: `[rsp]` is cr3 and `[rsp + 0x38]` is rip. Reading either
        // from the wrong place reads a saved register, which is a number with
        // no rules at all -- so the gate would pass a dead frame or refuse a
        // live one depending on what was in r12.
        let mut stack = Stack::new(64);
        let sp = stack.base() + 16 * 8;
        // Every word of the frame is garbage except those two.
        let frame = stack.park(sp);
        assert_eq!(stack.verdict(frame), FrameVerdict::Resumable);
    }

    #[test]
    fn a_saved_stack_pointer_below_the_stack_is_not_a_frame() {
        let mut stack = Stack::new(64);
        stack.park(stack.base() + 16 * 8);
        let below = stack.base() - 8;
        assert_eq!(stack.verdict(below), FrameVerdict::SpNotOnStack);
    }

    #[test]
    fn a_frame_that_ends_exactly_at_the_top_is_still_on_the_stack() {
        // The init frame is pushed against the stack top, so the boundary is
        // the common case, not the corner case.
        let mut stack = Stack::new(64);
        let sp = stack.park(stack.top() - 0x40);
        assert_eq!(stack.verdict(sp), FrameVerdict::Resumable);
    }

    #[test]
    fn a_frame_whose_tail_would_run_past_the_top_is_refused() {
        // Above the top is the top guard page, unmapped on purpose: reading a
        // frame that reaches into it faults on the CPU that was about to
        // resume, which is the fault this gate exists to prevent.
        let mut stack = Stack::new(64);
        stack.park(stack.top() - 0x40);
        assert_eq!(
            stack.verdict(stack.top() - 0x38),
            FrameVerdict::SpNotOnStack
        );
    }

    #[test]
    fn an_unaligned_saved_stack_pointer_is_refused_before_anything_is_read() {
        // A frame of `u64`s at an odd address is not a frame, and reading one
        // as `*const u64` is undefined behaviour rather than a wrong answer.
        let mut stack = Stack::new(64);
        let sp = stack.park(stack.base() + 16 * 8);
        assert_eq!(stack.verdict(sp + 1), FrameVerdict::SpNotOnStack);
    }

    #[test]
    fn a_saved_stack_pointer_that_overflows_the_address_space_is_refused() {
        // `sp` is the number this gate is here not to trust. This value is
        // 8-aligned and above any base, and adding the frame size to it wraps
        // to a small number -- so the upper bound passed and the gate read
        // whatever the garbage pointed at, handing the resume path the fault it
        // was written to catch.
        let stack = Stack::new(64);
        let wrapping = usize::MAX - 0x3f;
        assert_eq!(
            wrapping & 7,
            0,
            "the value has to get past the alignment check"
        );
        assert_eq!(stack.verdict(wrapping), FrameVerdict::SpNotOnStack);
    }

    #[test]
    fn the_geometry_is_decided_before_the_frame_is_read() {
        // An sp off the stack pointing at a word that reads as a dead frame
        // must come back as bad geometry: the verdict that reads nothing. The
        // other order returns an answer it had to fault or read out of bounds
        // to get.
        let mut stack = Stack::new(64);
        let off = stack.base() + 16 * 8;
        stack.write(off, 0);
        let sp_out_of_range = off;
        // Same memory, but a stack that does not contain it.
        // SAFETY: nothing is read, which is what the test is about.
        let verdict = unsafe { classify_parked_frame(sp_out_of_range, off + 8, stack.top()) };
        assert_eq!(verdict, FrameVerdict::SpNotOnStack);
    }

    #[test]
    fn a_frame_whose_page_table_word_is_zero_is_a_dead_frame() {
        // `cr3 = 0` is a frame already consumed or overwritten; resuming it
        // loads a null page-table root, which is the end of the machine.
        let mut stack = Stack::new(64);
        let sp = stack.park(stack.base() + 16 * 8);
        stack.write(sp, 0);
        assert_eq!(stack.verdict(sp), FrameVerdict::DeadPageTable);
    }

    #[test]
    fn a_resume_address_outside_the_kernel_image_is_a_dead_frame() {
        let mut stack = Stack::new(64);
        let sp = stack.park(stack.base() + 16 * 8);
        // The captured case: the slot reads zero.
        stack.write(sp + 0x38, 0);
        assert_eq!(stack.verdict(sp), FrameVerdict::RipNotInText { rip: 0 });
        // And a plausible-looking pointer that is simply not code.
        stack.write(sp + 0x38, 0x0000_7fff_dead_0000);
        assert_eq!(
            stack.verdict(sp),
            FrameVerdict::RipNotInText {
                rip: 0x0000_7fff_dead_0000
            }
        );
    }

    #[test]
    fn the_accepted_range_is_the_kernel_image_and_not_a_byte_more() {
        // The bound is what tells a resume address from a stack address or a
        // heap pointer, and both live just outside it.
        let mut stack = Stack::new(64);
        let sp = stack.park(stack.base() + 16 * 8);
        for (rip, resumable) in [
            (0xffff_ff00_0000_0000u64, true),
            (0xffff_ff00_00ff_fff8, true),
            (0xffff_ff00_0100_0000, false),
            (0xffff_feff_ffff_fff8, false),
        ] {
            stack.write(sp + 0x38, rip);
            assert_eq!(
                stack.verdict(sp) == FrameVerdict::Resumable,
                resumable,
                "rip {:#x}",
                rip
            );
        }
    }

    #[test]
    fn only_the_words_read_out_of_the_frame_are_evidence_of_a_smash() {
        // The two read out of the frame say the frame was rewritten where it
        // sat, which is the write the hunt is after. A saved sp that is not on
        // the stack is a bogus pointer and says nothing about anyone else's
        // memory -- calling it a heap smash puts the whole kernel into its
        // degraded mode over a stale number.
        assert!(!FrameVerdict::Resumable.looks_like_a_smash());
        assert!(!FrameVerdict::SpNotOnStack.looks_like_a_smash());
        assert!(FrameVerdict::DeadPageTable.looks_like_a_smash());
        assert!(FrameVerdict::RipNotInText { rip: 0 }.looks_like_a_smash());
    }

    #[test]
    fn the_refusal_report_reads_the_frame_and_the_word_that_parked_it() {
        // Nine words: the frame's eight plus the one above it, which for the
        // init frame is the executor address `push_stack` left there.
        let stack = Stack::new(64);
        assert_eq!(frame_dump_words(stack.top() - 0x48, stack.top()), 9);
        // And never more than nine, however much stack there is above it.
        assert_eq!(frame_dump_words(stack.base(), stack.top()), 9);
    }

    #[test]
    fn the_refusal_report_stops_at_the_top_guard() {
        // A frame flush against the top has no word above it, and the page
        // there is unmapped: a report that reads it faults while explaining a
        // fault, and the machine dies without saying why.
        let stack = Stack::new(64);
        assert_eq!(frame_dump_words(stack.top() - 0x40, stack.top()), 8);
        assert_eq!(frame_dump_words(stack.top() - 8, stack.top()), 1);
        assert_eq!(frame_dump_words(stack.top(), stack.top()), 0);
    }
}

/// Rows for the scheduler's flat, global-reading paths: the per-trap
/// reschedule questions, the voluntary-yield marker, the statistics counters
/// and the affinity picker.
///
/// `take_need_resched` and `need_resched_pending` are the two that matter most
/// for being *cheap*, because the trap path asks them on every timer tick,
/// every IPI and every syscall-free interrupt, on a machine where the answer
/// is almost always no. The picker rows matter for the opposite reason: they
/// are the only thing here that scales with the number of CPUs.
///
/// Caveats, same as the other two modules': the host has one CPU, so
/// `cpu_id()` is 0 and no IPI is ever sent (no sender is registered either);
/// after the first iteration of a `request_resched` row this CPU's
/// `NEED_RESCHED` bit is already up, so the figure is the coalesced wake; and
/// the test profile pays `debug_assert!`s the kernel does not.
#[cfg(test)]
mod benches {
    use super::*;
    use test::{black_box, Bencher};

    /// Publish `mask` as the executor-ready set for the duration of a row, and
    /// put back whatever was there.
    struct Machine(u64);

    impl Machine {
        fn of(cpus: u64) -> Self {
            Machine(set_executor_ready_mask_for_test(cpus))
        }
    }

    impl Drop for Machine {
        fn drop(&mut self) {
            set_executor_ready_mask_for_test(self.0);
        }
    }

    // No control row: see the note in
    // `crate::waker_page::waker_page_tests::benches`. This module is where it
    // was most misleading -- the control measured 0.64 ns and eight of the
    // rows below it are cheaper than that, `read_the_weak_affinity_counters`
    // at 0.28 ns and `ask_for_a_reschedule_request_and_find_none` at 0.45,
    // because almost everything here is one relaxed load and a mask test that
    // the compiler inlines into the loop. The floor of this family is the load
    // itself.

    // ── what the trap path asks on every trap ──────────────────────────────

    /// The overwhelmingly common answer: no request pending. One relaxed load
    /// and a mask test, which is what the early return in `take_need_resched`
    /// is for.
    #[bench]
    fn ask_for_a_reschedule_request_and_find_none(b: &mut Bencher) {
        let _g = resched_test_lock();
        NEED_RESCHED.fetch_and(!1, Ordering::SeqCst);
        b.iter(|| take_need_resched());
    }

    /// Peeking without taking, which is what the trap path does before it asks
    /// the running thread whether it may be preempted yet.
    #[bench]
    fn peek_at_a_reschedule_request(b: &mut Bencher) {
        let _g = resched_test_lock();
        b.iter(|| need_resched_pending());
    }

    // ── the wake-to-run latency probe's own bill ───────────────────────────

    /// The publish side on an UNSAMPLED wake, which is 15 of every 16: one
    /// relaxed load of the switch and one relaxed RMW of the sampler. This is
    /// the figure that matters, because it is what the probe adds to a ~15 ns
    /// external wake in the steady state.
    #[bench]
    fn decline_to_stamp_an_unsampled_wake(b: &mut Bencher) {
        let _g = resched_test_lock();
        // The row is the DECLINING path, which is 15 turns in 16, so the
        // sampled turn has to be kept out of it: with a period of 16 it would
        // otherwise contribute a clock read to one iteration in sixteen and
        // the figure would be an average of two different paths. Parking this
        // CPU's counter one past a sampled turn is not enough on its own --
        // `b.iter` runs many turns -- so the clock is removed instead, which
        // makes the sampled turn return `None` after the same two reads the
        // declining one pays.
        let saved = NOW_NS_HOOK.swap(0, Ordering::SeqCst);
        b.iter(|| black_box(sample_wake_stamp()));
        NOW_NS_HOOK.store(saved, Ordering::SeqCst);
    }

    /// The claim side on an unsampled slot, the same 15 in 16: the whole cost
    /// is the branch on a word the caller already had to swap out of the slot.
    #[bench]
    fn service_an_unstamped_slot(b: &mut Bencher) {
        let _g = resched_test_lock();
        b.iter(|| note_wake_serviced(black_box(0)));
    }

    /// The claim side on a slot that WAS sampled: a clock read, the bucket
    /// arithmetic and five relaxed counters. Paid once per sampled wake.
    #[bench]
    fn record_a_sampled_wake(b: &mut Bencher) {
        let _g = resched_test_lock();
        fn clock() -> u64 {
            1_000_000
        }
        let saved = NOW_NS_HOOK.swap(clock as usize, Ordering::SeqCst);
        let stamp = pack_wake_stamp(crate::arch::cpu_id(), 1_000);
        b.iter(|| note_wake_serviced(black_box(stamp)));
        NOW_NS_HOOK.store(saved, Ordering::SeqCst);
    }

    /// The bucket arithmetic alone, over an input the compiler cannot fold:
    /// what the row above pays for deciding where a sample goes.
    #[bench]
    fn choose_a_histogram_bucket(b: &mut Bencher) {
        b.iter(|| black_box(wake_latency_bucket(black_box(187_000))));
    }

    /// The request actually being consumed: the relaxed pre-check fails, so
    /// this pays the `AcqRel` RMW and the counter bump. Republished each round
    /// so every iteration takes the same path.
    #[bench]
    fn take_a_reschedule_request(b: &mut Bencher) {
        let _g = resched_test_lock();
        b.iter(|| {
            NEED_RESCHED.fetch_or(1, Ordering::Relaxed);
            take_need_resched()
        });
    }

    // ── the voluntary-yield marker ─────────────────────────────────────────

    /// What `YieldFuture` pays per poll to say which waker its self-wake is
    /// for: two relaxed stores, one on each side of the wake.
    #[bench]
    fn raise_and_clear_the_voluntary_marker(b: &mut Bencher) {
        b.iter(|| {
            begin_voluntary_yield(black_box(0x1234));
            end_voluntary_yield();
        });
    }

    /// The question every wake asks: is this one my own yield? Answered no,
    /// which is the answer for every external wake in the kernel.
    #[bench]
    fn ask_whether_a_wake_is_a_voluntary_yield_and_it_is_not(b: &mut Bencher) {
        end_voluntary_yield();
        b.iter(|| is_voluntary_yield_wake(black_box(0x1234)));
    }

    /// The same question answered yes, which is the `sched_yield(2)` path.
    #[bench]
    fn ask_whether_a_wake_is_a_voluntary_yield_and_it_is(b: &mut Bencher) {
        begin_voluntary_yield(0x1234);
        b.iter(|| is_voluntary_yield_wake(black_box(0x1234)));
        end_voluntary_yield();
    }

    // ── raising a wake ─────────────────────────────────────────────────────

    /// The plain delivery kick, for a wake whose task is already being
    /// polled: mark the CPU worth stealing from and read the sleeping mask.
    #[bench]
    fn kick_a_possibly_halted_owner(b: &mut Bencher) {
        let _g = resched_test_lock();
        b.iter(|| maybe_send_resched_ipi(black_box(0)));
    }

    /// A wake-up preemption request, coalesced onto one that is already
    /// pending — the steady state of a burst of wakes for one CPU, and the
    /// case the counters exist to tell apart from a latch.
    #[bench]
    fn publish_a_coalesced_reschedule_request(b: &mut Bencher) {
        let _g = resched_test_lock();
        request_resched(0);
        b.iter(|| request_resched(black_box(0)));
    }

    /// The first request of a burst, which is the one that counts and (on a
    /// real machine, for another CPU) sends the IPI. Paired with the trap that
    /// consumes it, because that is the only way to get the 0 -> 1 transition
    /// on every iteration.
    #[bench]
    fn publish_a_fresh_reschedule_request_and_consume_it(b: &mut Bencher) {
        let _g = resched_test_lock();
        b.iter(|| {
            request_resched(black_box(0));
            take_need_resched()
        });
    }

    // ── the counters ───────────────────────────────────────────────────────

    #[bench]
    fn read_the_wakeup_preempt_counters(b: &mut Bencher) {
        b.iter(|| wakeup_preempt_stats());
    }

    #[bench]
    fn read_the_work_stealing_counters(b: &mut Bencher) {
        b.iter(|| sched_steal_stats());
    }

    #[bench]
    fn read_the_weak_affinity_counters(b: &mut Bencher) {
        b.iter(|| sched_weak_stats());
    }

    #[bench]
    fn read_the_executor_ready_mask(b: &mut Bencher) {
        b.iter(|| executor_ready_mask());
    }

    // ── placement and affinity ─────────────────────────────────────────────

    #[bench]
    fn narrow_a_mask_to_the_cpus_that_could_take_the_task(b: &mut Bencher) {
        b.iter(|| reachable_affinity_cpus(black_box(0b1010), black_box(0b1111)));
    }

    #[bench]
    fn move_a_spawn_off_a_cold_cpu(b: &mut Bencher) {
        b.iter(|| park_cpu_if_cold(black_box(3), black_box(0b0011)));
    }

    #[bench]
    fn choose_where_a_pinned_task_is_born(b: &mut Bencher) {
        b.iter(|| affinity_home(black_box(0b1100), black_box(0b0111)));
    }

    /// The picker with no load information, which is the historical answer and
    /// the one `affinity_changed` falls back on: a mask and two
    /// `trailing_zeros`.
    #[bench]
    fn pick_a_cpu_to_kick_without_loads(b: &mut Bencher) {
        b.iter(|| {
            pick_affinity_kick_target_by(
                black_box(0b1110),
                black_box(0),
                black_box(0b1111),
                black_box(0b1000),
                None::<fn(usize) -> usize>,
            )
        });
    }

    /// With loads, on a four-CPU machine: one ascending pass, one closure call
    /// per candidate.
    #[bench]
    fn pick_a_cpu_to_kick_with_loads_on_four_cpus(b: &mut Bencher) {
        b.iter(|| {
            pick_affinity_kick_target_by(
                black_box(0b1110),
                black_box(0),
                black_box(0b1111),
                black_box(0),
                Some(|cpu: usize| cpu),
            )
        });
    }

    /// The same on a machine with all 64 CPUs allowed and ready, which is the
    /// only thing in this module that scales with core count. The closure is
    /// a cheap stand-in; the kernel's `try_lock`s a peer runtime per
    /// candidate, so read this as the picker's own cost and not as the kick's.
    #[bench]
    fn pick_a_cpu_to_kick_with_loads_on_sixty_four_cpus(b: &mut Bencher) {
        b.iter(|| {
            pick_affinity_kick_target_by(
                black_box(u64::MAX),
                black_box(0),
                black_box(u64::MAX),
                black_box(0),
                Some(|cpu: usize| cpu),
            )
        });
    }

    /// The whole kick, picker included, as `sched_setaffinity` calls it: the
    /// interrupts-off window and a `try_lock` of every allowed runtime.
    /// No runtime exists on the host, so every candidate answers "busy" and
    /// the row is the walk without the lock contention.
    #[bench]
    fn kick_a_cpu_the_new_affinity_mask_allows(b: &mut Bencher) {
        let _g = resched_test_lock();
        let _m = Machine::of(0b1111);
        b.iter(|| affinity_changed(black_box(0b1110)));
    }

    /// The load average's sample: one `try_lock` and one `placement_load` per
    /// online CPU. The row below it is the same call on a machine the ready
    /// mask says has 64 CPUs, which is what `num_online_cpus` was changed to
    /// stop scanning.
    #[bench]
    fn sample_the_runnable_count_on_four_cpus(b: &mut Bencher) {
        let _g = resched_test_lock();
        let _m = Machine::of(0b1111);
        b.iter(|| runnable_task_count());
    }

    #[bench]
    fn sample_the_runnable_count_on_sixty_four_cpus(b: &mut Bencher) {
        let _g = resched_test_lock();
        let _m = Machine::of(u64::MAX);
        b.iter(|| runnable_task_count());
    }
}

#[cfg(test)]
mod backlog_kick_tests {
    use super::pick_backlog_kick_target;

    /// The nearest halted peer after the busy CPU, wrapping, and never the
    /// busy CPU itself.
    #[test]
    fn picks_the_nearest_idle_peer_after_the_busy_cpu() {
        let idle = (1 << 1) | (1 << 3);
        assert_eq!(pick_backlog_kick_target(idle, 0, 4), Some(1));
        assert_eq!(pick_backlog_kick_target(idle, 1, 4), Some(3));
        assert_eq!(pick_backlog_kick_target(idle, 2, 4), Some(3));
        assert_eq!(pick_backlog_kick_target(idle, 3, 4), Some(1));
    }

    #[test]
    fn nobody_idle_or_only_self_is_no_target() {
        assert_eq!(pick_backlog_kick_target(0, 0, 4), None);
        assert_eq!(pick_backlog_kick_target(1 << 2, 2, 4), None);
        assert_eq!(pick_backlog_kick_target(1 << 2, 0, 1), None);
    }

    /// A bit past the online count is not a CPU: never picked.
    #[test]
    fn an_offline_bit_is_never_picked() {
        assert_eq!(pick_backlog_kick_target(1 << 5, 0, 4), None);
    }
}

/// The ceilings on frames parked mid-poll (`weak_park_allowed`): each one
/// is a 2.6 MiB stack, and an Electron app opening on a 20-CPU desktop
/// parked thousands of them until the next stack could not be had and the
/// kernel stopped (2026-12-31).
#[cfg(test)]
mod weak_ceiling_tests {
    use super::*;

    #[test]
    fn a_cpu_parks_up_to_its_ceiling_and_no_further() {
        assert!(weak_park_allowed(0, 0));
        assert!(weak_park_allowed(
            MAX_WEAK_HARD_PER_CPU - 1,
            MAX_WEAK_HARD_PER_CPU - 1
        ));
        assert!(!weak_park_allowed(
            MAX_WEAK_HARD_PER_CPU,
            MAX_WEAK_HARD_PER_CPU
        ));
    }

    #[test]
    fn the_machine_parks_up_to_its_ceiling_whatever_each_cpu_holds() {
        assert!(weak_park_allowed(1, MAX_WEAK_TOTAL - 1));
        assert!(!weak_park_allowed(0, MAX_WEAK_TOTAL));
        assert!(!weak_park_allowed(1, MAX_WEAK_TOTAL + 5));
    }

    /// The parked stacks the ceilings allow fit in the stack window with
    /// room left for the strong executors and the pool, and the soft
    /// ceiling that only counts stays under the hard one.
    #[test]
    fn the_ceilings_leave_room_in_the_stack_window() {
        const VMAP_STACK_SLOTS: usize = 2048;
        assert!(MAX_WEAK_TOTAL * 2 <= VMAP_STACK_SLOTS);
        assert!(MAX_WEAK_PER_CPU < MAX_WEAK_HARD_PER_CPU);
        assert!(MAX_WEAK_HARD_PER_CPU <= MAX_WEAK_TOTAL);
    }

    /// The machine-wide count is the sum of what each CPU published.
    #[test]
    fn the_total_adds_up_every_cpus_count() {
        let before = weak_waiting_total();
        let last = MAX_CORE_NUM - 1;
        WEAK_WAITING[last].0.fetch_add(7, Ordering::Relaxed);
        assert_eq!(weak_waiting_total(), before + 7);
        WEAK_WAITING[last].0.fetch_sub(7, Ordering::Relaxed);
    }
}
