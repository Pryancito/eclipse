#![no_std]
#![feature(allocator_api)]
// The `#[bench]` rows next to the code they measure need `test::Bencher`, and
// the harness that runs them is nightly-only. `cfg_attr(test, ...)` keeps the
// feature gate out of every build that is not the host test build, so the
// kernel still compiles on a toolchain without it.
#![cfg_attr(test, feature(test))]
// some interfaces is still under developing
#![allow(dead_code)]

cfg_if::cfg_if! {
  if #[cfg(target_arch = "x86_64")] {
      #[path = "arch/x86_64/mod.rs"]
      #[macro_use]
      mod arch;
  } else if #[cfg(target_arch = "riscv64")] {
      #[path = "arch/riscv64/mod.rs"]
      #[macro_use]
      mod arch;
  } else if #[cfg(target_arch = "aarch64")] {
      #[path = "arch/aarch64/mod.rs"]
      #[macro_use]
      mod arch;
  }
}

extern crate alloc;

/// What the three `switch.S` files take for granted; see the module docs.
#[cfg(test)]
mod switch_contract;

/// Concurrency stress across the shared scheduler state; see the module docs.
#[cfg(test)]
mod stress_tests;
#[macro_use]
extern crate log;

// The unit tests run on the host, where the scheduler's own globals are what
// they exercise; `std::sync::Mutex` is what serialises them (a `spin::Mutex`
// held across a failed assertion would hang the rest of the suite instead of
// reporting it).
#[cfg(test)]
extern crate std;

#[cfg(test)]
pub(crate) fn evaluate_log_arguments_in_tests() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| log::set_max_level(log::LevelFilter::Trace));
}

// The bench harness. `extern crate test` is what makes `test::Bencher` and
// `test::black_box` nameable from the `mod benches` blocks; the rows live
// inline next to the mechanisms they time (and usually *inside* the existing
// test module, which is the only thing that can see those modules' private
// fixtures).
#[cfg(test)]
extern crate test;

mod context;
mod diag;
mod eclipse_rules;
mod executor;
mod prog_profile;
mod rt_rank;
mod runtime;
mod sync_wake;
mod task_collection;
mod waker_page;

pub use eclipse_rules::{
    eclipse_rule_stats, eclipse_rules, flush_deferred_wake, idle_rule_on,
    idle_stats as eclipse_idle_stats, join_stats as eclipse_join_stats,
    owed_turn_stats as eclipse_owed_turn_stats, set_eclipse_rules,
    set_idle_rule as set_eclipse_idle_rule, set_owed_rule as set_eclipse_owed_rule,
    set_wake_after_hook, spread_stats as eclipse_spread_stats,
};
pub use executor::{
    alloc_overlaps_live_stack, hard_guard_executor_counts, heap_stacks_live,
    note_cpu_entering_user, note_cpu_left_user, overlapping_live_stack, poison_bound_counts,
    resume_claim_slips, set_idle_quiescent, set_stack_alloc_hooks, set_stack_dirty_depth_hook,
    set_stack_guard_hooks, set_stack_mark_clean_hook, set_stack_quarantine_enabled,
    set_stack_quarantine_hooks, soft_stack_retire_stats, spine_expected, spine_gen, spine_owner_of,
    spine_sample, spine_snapshot, spine_verify, stack_alloc_refusals, stack_guard_hooks_registered,
    stack_leak_stats, stack_pool_stats, trim_idle_stacks, trimmed_stacks, untracked_alloc_stacks,
    untracked_live_stacks, unwatched_spine_slots, SpineSmash, StackLeakStats, GUARD_SIZE,
    STACK_SIZE, TOP_GUARD_SIZE,
};
pub use executor::{masked_polls_opened, sched_stats};
pub use prog_profile::{
    prog_enter, prog_profile_on, prog_rows, prog_slot, prog_turn_end, set_prog_profile, ProgRow,
    NO_PROG, PROG_NAME_LEN,
};
pub use rt_rank::{
    rank_of, ranked_live, ranked_live_count, rt_budget_of, rt_throttle_count, rt_tick,
    rt_wake_preempt_count, set_rank, woken_rank_above, RANK_IDLE, RANK_NORMAL, RT_PERIOD_NS,
    RT_RUNTIME_NS,
};
pub use runtime::{
    abandon_current_executor, abandon_current_task, abandon_executor_chain,
    abandon_executor_for_sp, affinity_changed, attribute_fault_stack_ptrs, begin_voluntary_yield,
    check_current_executor_canary, check_current_executor_stack_proximity, cpu_runnable,
    current_cpu_halt_polling, current_executor_abandonable, current_poll_parked_ns,
    current_stack_top_looks_null, current_task_abandonable, end_voluntary_yield,
    fault_sp_abandonable, halt_poll_fit_stats, halt_poll_stats, handle_timeout, handoff_enabled,
    handoff_stats, heap_smash_suspected, idle_backlog_kick_stats, irq_on_idle_executor,
    irq_should_skip_dyn_dispatch, irq_should_skip_heavy_work, kick_weak_turn, need_resched_pending,
    note_heap_smash_suspected, quota_passed_urgent, resched_ipis_sent, run_until_idle,
    runnable_task_count, sched_rescue_kick_stats, sched_steal_stats, sched_tasks_joined,
    sched_tasks_moved, sched_weak_refusals, sched_weak_stats, sched_yield,
    sched_yield_until_kicked, set_halt_poll_fit, set_halt_poll_ns, set_handoff, set_idle_callback,
    set_idle_work_hook, set_now_ns_hook, set_resched_ipi_sender, set_smt_siblings,
    set_sync_handoff, set_wake_latency, set_wakeup_preempt, set_weak_halt, spawn, spawn_ranked,
    spawn_with_affinity, stack_high_water, sync_handoff_stats, take_need_resched, turn_owed_here,
    wake_entry_stats, wake_latency_enabled, wake_latency_stats, wake_sync, wakeup_preempt_enabled,
    wakeup_preempt_stats, warm_runtimes, weak_halt_stats, weak_waiting_total, FaultStackAttr,
    StackAttrHit, StackPtrRegion, WAKE_ENTRY_AFTER_POLL, WAKE_ENTRY_HALT_KICKED,
    WAKE_ENTRY_HALT_POLLED, WAKE_ENTRY_HALT_TIMER, WAKE_ENTRY_REASONS, WAKE_ENTRY_RESUMED,
    WAKE_ENTRY_SKIPPED_HALT, WAKE_ENTRY_UNKNOWN, WAKE_LATENCY_BUCKETS, WAKE_SAMPLE_PERIOD,
};
pub use sync_wake::{set_sync_wake, sync_wake_enabled, sync_wake_stats};

#[doc(hidden)]
pub struct InterruptGuard {
    enabled: bool,
}

impl InterruptGuard {
    #[doc(hidden)]
    pub fn new(enabled: bool) -> Self {
        let guard = Self {
            enabled: arch::intr_get(),
        };
        if enabled {
            arch::intr_on();
        } else {
            arch::intr_off();
        }
        guard
    }
}

impl Drop for InterruptGuard {
    fn drop(&mut self) {
        if self.enabled {
            arch::intr_on();
        } else {
            arch::intr_off();
        }
    }
}

// `tt` and not `stmt`. A `stmt` fragment carries its own terminator, so the
// `;` the caller wrote after each statement matched as a second, empty one and
// every use of these macros emitted a `redundant_semicolons` warning per line
// of its body -- nine of them across this crate, on every build of the kernel.
// Raw token trees paste the body into the block unchanged, which is all either
// macro ever wanted: the work is done by the guard above them, whose `Drop` is
// what restores the caller's interrupt state however the body leaves (fall
// through, `return`, `?`, or a panic). It also lets a body end in an
// expression and be worth it, which `stmt` could not.
#[macro_export]
macro_rules! run_with_intr_saved_on {
    ($($body:tt)*) => {{
        let _interrupt_guard = $crate::InterruptGuard::new(true);
        $($body)*
    }};
}

#[macro_export]
macro_rules! run_with_intr_saved_off {
    ($($body:tt)*) => {{
        let _interrupt_guard = $crate::InterruptGuard::new(false);
        $($body)*
    }};
}

#[cfg(all(test, target_arch = "x86_64"))]
mod interrupt_macro_tests {
    #[test]
    fn scopes_restore_the_previous_interrupt_state() {
        let _original = crate::InterruptGuard::new(true);
        crate::run_with_intr_saved_off! {
            assert!(!crate::arch::intr_get());
            crate::run_with_intr_saved_on! {
                assert!(crate::arch::intr_get());
            }
            assert!(!crate::arch::intr_get());
        }
        assert!(crate::arch::intr_get());
    }

    #[test]
    fn early_return_restores_interrupts() {
        fn leave() {
            crate::run_with_intr_saved_off! {
                assert!(!crate::arch::intr_get());
                return;
            }
        }
        let _original = crate::InterruptGuard::new(true);
        leave();
        assert!(crate::arch::intr_get());
    }

    #[test]
    fn question_mark_restores_disabled_interrupts() {
        fn leave(by_question_mark: bool) -> Result<(), ()> {
            crate::run_with_intr_saved_on! {
                assert!(crate::arch::intr_get());
                if by_question_mark {
                    Err(())?;
                }
            }
            Ok(())
        }
        let _original = crate::InterruptGuard::new(false);
        assert_eq!(leave(true), Err(()));
        assert!(!crate::arch::intr_get());
        // And the same scope left by falling off its end, which is what says
        // the restore belongs to the guard's `Drop` and not to the `?`: the
        // caller's disabled state has to come back either way.
        assert_eq!(leave(false), Ok(()));
        assert!(!crate::arch::intr_get());
    }
}
