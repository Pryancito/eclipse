//! The rank arithmetic and the real-time budget of `crate::rt_rank`.

extern crate std;

use super::*;

#[test]
fn ranks_follow_linux_class_order() {
    assert_eq!(rank_of(5, 0), RANK_IDLE);
    assert_eq!(rank_of(0, 0), RANK_NORMAL);
    assert_eq!(rank_of(3, 0), RANK_NORMAL, "SCHED_BATCH is fair");
    assert_eq!(rank_of(6, 0), RANK_NORMAL, "SCHED_DEADLINE is not honoured");
    assert!(rank_of(1, 1) > RANK_NORMAL);
    assert!(rank_of(1, 99) > rank_of(2, 98));
    assert_eq!(rank_of(1, 99), rank_of(2, 99));
    assert!(is_rt(rank_of(2, 1)) && !is_rt(RANK_NORMAL) && !is_rt(RANK_IDLE));
}

#[test]
fn the_ranked_count_follows_the_cells() {
    let before = RANKED_LIVE.load(Ordering::Relaxed);
    let c = AtomicU8::new(RANK_NORMAL);
    set_rank(&c, rank_of(1, 10));
    set_rank(&c, rank_of(1, 20));
    assert_eq!(RANKED_LIVE.load(Ordering::Relaxed), before + 1);
    set_rank(&c, RANK_IDLE);
    assert_eq!(RANKED_LIVE.load(Ordering::Relaxed), before + 1);
    set_rank(&c, RANK_NORMAL);
    assert_eq!(RANKED_LIVE.load(Ordering::Relaxed), before);
    set_rank(&c, RANK_NORMAL);
    assert_eq!(RANKED_LIVE.load(Ordering::Relaxed), before);
}

#[test]
fn the_budget_is_950_ms_of_each_second() {
    let (mut w, mut u, mut l) = (0, 0, 0);
    let mut now = 5_000_000_000u64;
    let mut ran = 0u64;
    loop {
        let (nw, nu, nl, spent) = rt_account(w, u, l, now);
        (w, u, l) = (nw, nu, nl);
        if spent {
            break;
        }
        now += 4_000_000;
        ran += 4_000_000;
    }
    assert!(
        u >= RT_RUNTIME_NS && u < RT_RUNTIME_NS + 4_000_000,
        "used {}",
        u
    );
    assert!(ran >= RT_RUNTIME_NS && ran < RT_RUNTIME_NS + 8_000_000);
    // The next period starts afresh.
    let (_, u2, _, spent) = rt_account(w, u, l, w + RT_PERIOD_NS);
    assert!(!spent);
    assert!(u2 <= RT_TICK_CAP_NS);
}

#[test]
fn a_long_gap_is_not_charged_as_run_time() {
    // A CPU that halted for 500 ms between two real-time ticks did not run
    // a real-time task for those 500 ms.
    let (w, u, l, _) = rt_account(0, 0, 0, 1_000);
    let (_, u, _, spent) = rt_account(w, u, l, 1_000 + 500_000_000);
    assert_eq!(u, RT_TICK_CAP_NS);
    assert!(!spent);
    // And a clock that went backwards charges nothing.
    let (_, u, _, _) = rt_account(w, 0, 2_000, 1_500);
    assert_eq!(u, 0);
}

#[test]
fn a_woken_rank_is_kept_until_the_request_is_taken() {
    let cpu = crate::arch::cpu_id() as usize;
    clear_woken(cpu);
    assert!(!woken_rank_above(RANK_IDLE));
    note_woken(cpu, RANK_NORMAL);
    assert!(
        !woken_rank_above(RANK_IDLE),
        "only real-time wakes are noted"
    );
    note_woken(cpu, rank_of(1, 50));
    note_woken(cpu, rank_of(1, 20));
    assert!(woken_rank_above(rank_of(1, 49)));
    assert!(!woken_rank_above(rank_of(1, 50)));
    clear_woken(cpu);
    assert!(!woken_rank_above(RANK_NORMAL));
}

/// The executor's pass over its run queue takes the request (it is about to
/// look) and, with it, the rank of what was woken: a rank left behind there
/// was read by the next request, a fair wake, as a real-time one.
#[test]
fn the_executor_s_pass_forgets_the_woken_rank_with_the_request() {
    let saved = crate::arch::set_cpu_id_for_test(41);
    let cpu = crate::arch::cpu_id() as usize;
    note_woken(cpu, rank_of(1, 90));
    assert!(woken_rank_above(rank_of(1, 10)));
    crate::runtime::clear_need_resched(cpu);
    assert!(
        !woken_rank_above(rank_of(1, 10)),
        "a FIFO 90 wake already served keeps preempting FIFO 10"
    );
    crate::arch::set_cpu_id_for_test(saved);
}
