//! A thread's run-queue class: the one byte the scheduler orders runnable
//! tasks by, real-time first, then the fair policies, then `SCHED_IDLE`
//! (see the scheduler's `rt_rank` module for the rules and the throttling).
//!
//! Until this existed `SCHED_FIFO`, `SCHED_RR` and `SCHED_IDLE` changed only
//! the length of a thread's slice: the run queue did not look at them, so a
//! `SCHED_FIFO` 99 thread waited its turn behind a `SCHED_IDLE` one, and any
//! wake took the CPU from it.

use super::*;

/// `SCHED_IDLE`'s rank.
pub(super) const RANK_IDLE: u8 = 0;
/// The fair policies' rank, and every thread's at birth.
pub(super) const RANK_NORMAL: u8 = 1;

/// The rank of `policy` at static priority `rt_priority`: higher runs first.
/// The same numbers as the scheduler's `rank_of`.
pub(super) fn rank_of(policy: u8, rt_priority: u8) -> u8 {
    match policy {
        SCHED_FIFO | SCHED_RR => RANK_NORMAL + rt_priority.clamp(1, 99),
        SCHED_IDLE => RANK_IDLE,
        _ => RANK_NORMAL,
    }
}

/// The rank cell a thread shares with its scheduler task.
pub(super) struct RankCell(pub(super) Arc<AtomicU8>);

impl Default for RankCell {
    fn default() -> Self {
        RankCell(Arc::new(AtomicU8::new(RANK_NORMAL)))
    }
}

impl Drop for RankCell {
    /// Back to the fair class on the way out, so the scheduler's count of
    /// ranked threads (what keeps every rank-aware path asleep while nobody
    /// uses one) does not keep a dead thread in it.
    fn drop(&mut self) {
        if self.0.load(Ordering::Relaxed) != RANK_NORMAL {
            kernel_hal::thread::set_sched_rank(&self.0, RANK_NORMAL);
        }
    }
}

impl Thread {
    /// The thread's run-queue rank now (see the module notes).
    pub fn sched_rank(&self) -> u8 {
        self.rank.0.load(Ordering::Relaxed)
    }

    /// Publish the rank of a new policy to the run queue.
    pub(super) fn sched_rank_update(&self, policy: u8, rt_priority: u8) {
        let rank = rank_of(policy, rt_priority);
        if self.rank.0.load(Ordering::Relaxed) != rank {
            kernel_hal::thread::set_sched_rank(&self.rank.0, rank);
        }
    }

    /// The verdict ranks give on a pending wake-up preemption, when they give
    /// one: a real-time thread yields only to a higher rank woken here, and
    /// anything else yields to a real-time one at once, inside its
    /// RUN_TO_PARITY floor too. `None`: the fair rules decide.
    pub(super) fn sched_rank_wake_verdict(&self) -> Option<bool> {
        let own = self.sched_rank();
        if own > RANK_NORMAL {
            Some(kernel_hal::thread::woken_rank_above(own))
        } else if kernel_hal::thread::woken_rank_above(RANK_NORMAL) {
            Some(true)
        } else {
            None
        }
    }

    /// Charge a tick of a real-time thread to its CPU's real-time budget;
    /// `true` when the budget is spent and the thread must give the CPU up.
    pub(super) fn sched_rt_tick(&self, now: u64) -> bool {
        self.sched_rank() > RANK_NORMAL && kernel_hal::thread::rt_tick(now)
    }
}
