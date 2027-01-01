//! Scheduling classes for the run queue: real-time tasks first, then the
//! fair ones, then `SCHED_IDLE`, with Linux's real-time throttling
//! (`sched_rt_runtime_us`) so a real-time task that never lets go of the CPU
//! cannot keep everything else off it.
//!
//! A thread's class is one byte, its *rank*, shared between the kernel's
//! thread object and the scheduler task (`Arc<AtomicU8>`, as the affinity mask
//! is): [`RANK_IDLE`] for `SCHED_IDLE`, [`RANK_NORMAL`] for the fair policies
//! and for every task that has no thread, and `RANK_NORMAL + prio` for a
//! `SCHED_FIFO`/`SCHED_RR` thread of static priority `prio` (1..=99). Higher
//! runs first.
//!
//! Nothing here costs anything while no thread is outside the fair class:
//! [`ranked_live`] is one relaxed load, and every rank-aware decision in the
//! run queue and the trap path is behind it.

use core::sync::atomic::{AtomicU64, AtomicU8, AtomicUsize, Ordering};

const MAX_CORE_NUM: usize = lock::MAX_CORE_NUM;

/// `SCHED_IDLE`: runs when nothing else on its CPU wants to.
pub const RANK_IDLE: u8 = 0;
/// The fair policies (`SCHED_NORMAL`, `SCHED_BATCH`) and tasks with no thread.
pub const RANK_NORMAL: u8 = 1;

/// Real-time bandwidth: what Linux's `sched_rt_period_us` and
/// `sched_rt_runtime_us` default to, 950 ms of every second.
pub const RT_PERIOD_NS: u64 = 1_000_000_000;
/// See [`RT_PERIOD_NS`].
pub const RT_RUNTIME_NS: u64 = 950_000_000;
/// The most one tick may charge to the real-time budget: one scheduler tick.
/// Ticks of a CPU running user code come at least every 4 ms, so a longer gap
/// is time the CPU spent halted or on something else, not time a real-time
/// task ran.
///
/// It was 8 ms, two ticks, and the budget is charged by sampling: a tick that
/// finds a real-time thread running charges the time since the previous one
/// that did. A thread that runs during every other tick (half the CPU) was
/// then charged 8 ms for every 8 ms -- all of it -- and throttled at the end
/// of each second, where Linux charges what it ran and leaves it alone until
/// 950 ms. With the cap at one tick the charge is, on average, what it ran.
const RT_TICK_CAP_NS: u64 = 4_000_000;

/// How many picks in a row may pass over a runnable `SCHED_IDLE` task before
/// it gets one turn. Linux gives an idle-policy task a load weight of 3
/// against 1024 for nice 0, so it is not starved for good either: here it is
/// one turn in [`IDLE_QUOTA`] + 1.
pub const IDLE_QUOTA: u32 = 64;

/// The rank of a policy: what [`set_rank`] is given.
///
/// `policy` is Linux's number (`SCHED_FIFO` 1, `SCHED_RR` 2, `SCHED_IDLE` 5).
pub fn rank_of(policy: u8, rt_priority: u8) -> u8 {
    match policy {
        1 | 2 => RANK_NORMAL + rt_priority.clamp(1, 99),
        5 => RANK_IDLE,
        _ => RANK_NORMAL,
    }
}

/// Whether `rank` is a real-time one.
#[inline]
pub fn is_rt(rank: u8) -> bool {
    rank > RANK_NORMAL
}

/// Ranks that are not [`RANK_NORMAL`], alive now (see [`set_rank`]).
static RANKED_LIVE: AtomicUsize = AtomicUsize::new(0);

/// Whether any thread is outside the fair class. While it is not, the run
/// queue and the trap path do exactly what they did before ranks existed.
#[inline]
pub fn ranked_live() -> bool {
    RANKED_LIVE.load(Ordering::Relaxed) != 0
}

/// Give `cell` a new rank, keeping [`ranked_live`] true.
///
/// Every write of a shared rank must come through here, and the owner must
/// call `set_rank(cell, RANK_NORMAL)` before dropping the cell's last
/// reference it writes through, or the count stays up (which only costs the
/// rank-aware paths for nothing; it never makes a decision wrong).
pub fn set_rank(cell: &AtomicU8, rank: u8) {
    let old = cell.swap(rank, Ordering::Relaxed);
    match (old != RANK_NORMAL, rank != RANK_NORMAL) {
        (false, true) => {
            RANKED_LIVE.fetch_add(1, Ordering::Relaxed);
        }
        (true, false) => {
            // Every cell starts at `RANK_NORMAL` and only moves through here,
            // so each decrement pairs with an earlier increment.
            RANKED_LIVE.fetch_sub(1, Ordering::Relaxed);
        }
        _ => {}
    }
}

/// The highest rank woken onto each CPU since its last reschedule request
/// was taken. What the trap path compares the running thread's rank with:
/// a real-time thread is preempted by a wake only for a higher rank.
static WOKEN_RANK: [AtomicU8; MAX_CORE_NUM] = [const { AtomicU8::new(RANK_IDLE) }; MAX_CORE_NUM];

/// A task of `rank` was woken onto `cpu`. Only real-time ranks are recorded;
/// the others are what a pending request means anyway.
#[inline]
pub(crate) fn note_woken(cpu: usize, rank: u8) {
    if is_rt(rank) && cpu < MAX_CORE_NUM {
        WOKEN_RANK[cpu].fetch_max(rank, Ordering::Relaxed);
    }
}

/// The reschedule request of `cpu` was taken: what was woken is now the run
/// queue's to order.
#[inline]
pub(crate) fn clear_woken(cpu: usize) {
    if cpu < MAX_CORE_NUM && WOKEN_RANK[cpu].load(Ordering::Relaxed) != RANK_IDLE {
        WOKEN_RANK[cpu].store(RANK_IDLE, Ordering::Relaxed);
    }
}

/// Whether a task ranked above `own` was woken onto this CPU and is waiting
/// for the reschedule request still pending here.
pub fn woken_rank_above(own: u8) -> bool {
    let cpu = crate::arch::cpu_id() as usize;
    let above = cpu < MAX_CORE_NUM && WOKEN_RANK[cpu].load(Ordering::Relaxed) > own;
    if above && is_rt(own) {
        RT_WAKE_PREEMPTS.fetch_add(1, Ordering::Relaxed);
    }
    above
}

/// Times a real-time thread was told a higher rank woken on its CPU may
/// take the CPU from it.
static RT_WAKE_PREEMPTS: AtomicU64 = AtomicU64::new(0);

/// See [`RT_WAKE_PREEMPTS`].
pub fn rt_wake_preempt_count() -> u64 {
    RT_WAKE_PREEMPTS.load(Ordering::Relaxed)
}

/// Per-CPU real-time bandwidth account.
struct RtBudget {
    /// Start of the current period, ns.
    window: AtomicU64,
    /// Real-time run time charged in it, ns.
    used: AtomicU64,
    /// The last real-time tick, ns.
    last: AtomicU64,
    /// While non-zero: the end of the period whose budget is spent. Real-time
    /// tasks of this CPU rank as fair ones until then.
    throttled_until: AtomicU64,
}

static RT_BUDGET: [RtBudget; MAX_CORE_NUM] = [const {
    RtBudget {
        window: AtomicU64::new(0),
        used: AtomicU64::new(0),
        last: AtomicU64::new(0),
        throttled_until: AtomicU64::new(0),
    }
}; MAX_CORE_NUM];

/// Pure accounting step of [`rt_tick`]: `(window, used, last)` before, the
/// clock now, and the three after plus whether the budget is spent.
pub(crate) fn rt_account(window: u64, used: u64, last: u64, now: u64) -> (u64, u64, u64, bool) {
    let (window, used) = if window == 0 || now.saturating_sub(window) >= RT_PERIOD_NS {
        (now, 0)
    } else {
        (window, used)
    };
    let delta = if last == 0 || now < last {
        0
    } else {
        (now - last).min(RT_TICK_CAP_NS)
    };
    let used = used.saturating_add(delta);
    (window, used, now, used >= RT_RUNTIME_NS)
}

/// A scheduler tick of a real-time thread on this CPU at `now` (monotonic
/// ns). Charges the time since the previous one to the CPU's real-time
/// budget and answers whether that budget is spent: then the caller takes the
/// CPU from the thread, and until the period ends the run queue ranks this
/// CPU's real-time tasks as fair ones, so everything else gets the 5 % Linux
/// leaves it.
pub fn rt_tick(now: u64) -> bool {
    let cpu = crate::arch::cpu_id() as usize;
    if cpu >= MAX_CORE_NUM {
        return false;
    }
    let b = &RT_BUDGET[cpu];
    let (window, used, last, spent) = rt_account(
        b.window.load(Ordering::Relaxed),
        b.used.load(Ordering::Relaxed),
        b.last.load(Ordering::Relaxed),
        now,
    );
    b.window.store(window, Ordering::Relaxed);
    b.used.store(used, Ordering::Relaxed);
    b.last.store(last, Ordering::Relaxed);
    if spent {
        if b.throttled_until.load(Ordering::Relaxed) == 0 {
            RT_THROTTLES.fetch_add(1, Ordering::Relaxed);
        }
        b.throttled_until.store(
            window.saturating_add(RT_PERIOD_NS).max(1),
            Ordering::Relaxed,
        );
    } else if b.throttled_until.load(Ordering::Relaxed) != 0 {
        b.throttled_until.store(0, Ordering::Relaxed);
    }
    spent
}

/// Times a CPU's real-time budget ran out.
static RT_THROTTLES: AtomicU64 = AtomicU64::new(0);

/// How many times a CPU's real-time budget ran out since boot.
pub fn rt_throttle_count() -> u64 {
    RT_THROTTLES.load(Ordering::Relaxed)
}

/// How many threads are outside the fair class now (see [`set_rank`]).
pub fn ranked_live_count() -> usize {
    RANKED_LIVE.load(Ordering::Relaxed)
}

/// `cpu`'s real-time budget as it stands: `(run time charged in the current
/// period, ns; start of that period; end of the throttled stretch or 0)`,
/// for `/proc/perf/kernel`.
pub fn rt_budget_of(cpu: usize) -> Option<(u64, u64, u64)> {
    let b = RT_BUDGET.get(cpu)?;
    Some((
        b.used.load(Ordering::Relaxed),
        b.window.load(Ordering::Relaxed),
        b.throttled_until.load(Ordering::Relaxed),
    ))
}

/// Whether `cpu`'s real-time tasks rank as fair ones now.
pub(crate) fn throttled(cpu: usize) -> bool {
    if cpu >= MAX_CORE_NUM {
        return false;
    }
    let until = RT_BUDGET[cpu].throttled_until.load(Ordering::Relaxed);
    if until == 0 {
        return false;
    }
    match crate::runtime::now_ns_pub() {
        Some(now) if now >= until => {
            RT_BUDGET[cpu].throttled_until.store(0, Ordering::Relaxed);
            false
        }
        _ => true,
    }
}

/// `rank` as the run queue of `cpu` orders it now: a real-time rank counts
/// as a fair one while that CPU is throttled.
#[inline]
pub(crate) fn effective(rank: u8, throttled: bool) -> u8 {
    if throttled && is_rt(rank) {
        RANK_NORMAL
    } else {
        rank
    }
}

/// The rank count, the woken ranks and the budgets are global, so the tests
/// that raise a rank or tick a budget take turns: without this, one of them
/// asserting "no rank is live" fails whenever another runs beside it
/// (`cargo test` runs tests on several threads unless told otherwise).
#[cfg(test)]
pub(crate) fn serial_for_tests() -> std::sync::MutexGuard<'static, ()> {
    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
#[path = "rt_rank_tests.rs"]
mod tests;
