//! The ranked pick (`crate::rt_rank`): real-time tasks before fair ones,
//! fair ones before `SCHED_IDLE`, a higher real-time priority first, a
//! hand-off never past a higher rank, `SCHED_IDLE` not starved for good, and
//! a throttled CPU ordering its real-time tasks as fair ones.
//!
//! The rank count is global, so every test puts each rank it raised back to
//! `RANK_NORMAL` before it ends (and takes `serial_for_tests`, so they pass on several test threads too).

extern crate std;

use super::*;
use crate::rt_rank::{rank_of, set_rank, RANK_IDLE, RANK_NORMAL};
use core::future::pending;

const FIFO: u8 = 1;
const IDLE: u8 = 5;

fn everywhere() -> Option<Arc<AtomicU64>> {
    Some(Arc::new(AtomicU64::new(u64::MAX)))
}

fn cell(rank: u8) -> Arc<AtomicU8> {
    let c = Arc::new(AtomicU8::new(RANK_NORMAL));
    set_rank(&c, rank);
    c
}

struct Ranked {
    cells: Vec<Arc<AtomicU8>>,
}

impl Drop for Ranked {
    fn drop(&mut self) {
        for c in &self.cells {
            set_rank(c, RANK_NORMAL);
        }
    }
}

fn add(tc: &TaskCollection, ranks: &mut Ranked, rank: u8) -> Key {
    let c = cell(rank);
    ranks.cells.push(c.clone());
    tc.add_task_ranked(pending(), everywhere(), Some(c))
}

fn drain(tc: &TaskCollection) {
    let mut n = 0;
    while let Some((_, _, waker)) = tc.take_task() {
        waker.mark_borrowed(false);
        n += 1;
        assert!(n < 1000, "the queue never empties");
    }
}

fn notify(tc: &TaskCollection, key: Key) {
    let (_, page_idx, idx) = unpack_key(key);
    tc.get_mut_inner(DEFAULT_PRIORITY).pages[page_idx].notify(idx);
}

fn take(tc: &TaskCollection) -> Key {
    let (key, _, waker) = tc.take_task().expect("a runnable task");
    waker.mark_borrowed(false);
    key
}

#[test]
fn real_time_runs_before_fair_and_fair_before_idle_whatever_the_slot_order() {
    let _serial = crate::rt_rank::serial_for_tests();
    let mut ranks = Ranked { cells: Vec::new() };
    let tc = TaskCollection::new(0);
    let idle = add(&tc, &mut ranks, RANK_IDLE);
    let fair = add(&tc, &mut ranks, RANK_NORMAL);
    let plain = tc.add_task(pending(), None);
    let low = add(&tc, &mut ranks, rank_of(FIFO, 50));
    let high = add(&tc, &mut ranks, rank_of(FIFO, 99));
    drain(&tc);
    for key in [idle, fair, plain, low, high] {
        notify(&tc, key);
    }
    assert_eq!(take(&tc), high, "FIFO 99 first");
    assert_eq!(take(&tc), low, "then FIFO 50");
    let fair_pair = [take(&tc), take(&tc)];
    assert!(fair_pair.contains(&fair) && fair_pair.contains(&plain));
    assert_eq!(take(&tc), idle, "SCHED_IDLE last");
    assert!(tc.take_task().is_none());
}

#[test]
fn a_hand_off_does_not_jump_a_higher_rank() {
    let _serial = crate::rt_rank::serial_for_tests();
    // The supervisor of seccomp_bpf's addfd_send_interrupted wakes its
    // SCHED_IDLE tracee on its own CPU and blocks; the SCHED_FIFO helper
    // it forked must run first.
    let mut ranks = Ranked { cells: Vec::new() };
    let tc = TaskCollection::new(0);
    let helper = add(&tc, &mut ranks, rank_of(FIFO, 99));
    let tracee = add(&tc, &mut ranks, rank_of(IDLE, 0));
    drain(&tc);
    notify(&tc, helper);
    notify(&tc, tracee);
    let (_, page_idx, idx) = unpack_key(tracee);
    let page = tc.get_mut_inner(DEFAULT_PRIORITY).pages[page_idx].clone();
    crate::waker_page::HANDOFF_IDX[0].store(idx, Ordering::Relaxed);
    crate::waker_page::HANDOFF_PAGE[0].store(Arc::as_ptr(&page) as usize, Ordering::Relaxed);
    assert_eq!(take(&tc), helper);
    assert_eq!(take(&tc), tracee);
}

#[test]
fn a_hand_off_to_the_top_rank_is_still_taken() {
    let _serial = crate::rt_rank::serial_for_tests();
    let mut ranks = Ranked { cells: Vec::new() };
    let tc = TaskCollection::new(0);
    let a = add(&tc, &mut ranks, rank_of(FIFO, 10));
    let b = add(&tc, &mut ranks, rank_of(FIFO, 10));
    drain(&tc);
    notify(&tc, a);
    notify(&tc, b);
    let (_, page_idx, idx) = unpack_key(b);
    let page = tc.get_mut_inner(DEFAULT_PRIORITY).pages[page_idx].clone();
    crate::waker_page::HANDOFF_IDX[0].store(idx, Ordering::Relaxed);
    crate::waker_page::HANDOFF_PAGE[0].store(Arc::as_ptr(&page) as usize, Ordering::Relaxed);
    assert_eq!(take(&tc), b, "same rank: the hint stands");
}

#[test]
fn an_idle_task_gets_a_turn_after_the_quota() {
    let _serial = crate::rt_rank::serial_for_tests();
    let mut ranks = Ranked { cells: Vec::new() };
    let tc = TaskCollection::new(0);
    let fair = add(&tc, &mut ranks, RANK_NORMAL);
    let idle = add(&tc, &mut ranks, RANK_IDLE);
    drain(&tc);
    notify(&tc, idle);
    let mut served = None;
    for turn in 0..=crate::rt_rank::IDLE_QUOTA + 1 {
        notify(&tc, fair);
        if take(&tc) == idle {
            served = Some(turn);
            break;
        }
    }
    assert_eq!(served, Some(crate::rt_rank::IDLE_QUOTA));
    drain(&tc);
}

#[test]
fn without_a_ranked_thread_the_queue_is_round_robin_as_before() {
    let _serial = crate::rt_rank::serial_for_tests();
    // No rank raised anywhere: an idle-ranked cell is never written through
    // `set_rank`, so the pick ignores ranks and keeps slot order.
    let tc = TaskCollection::new(0);
    let quiet = Arc::new(AtomicU8::new(RANK_NORMAL));
    let a = tc.add_task_ranked(pending(), everywhere(), Some(quiet.clone()));
    let b = tc.add_task_ranked(pending(), everywhere(), Some(quiet));
    drain(&tc);
    assert!(!crate::rt_rank::ranked_live());
    notify(&tc, b);
    notify(&tc, a);
    assert_eq!(take(&tc), a);
    assert_eq!(take(&tc), b);
}

#[test]
fn a_throttled_cpu_orders_real_time_tasks_as_fair_ones() {
    let _serial = crate::rt_rank::serial_for_tests();
    let mut ranks = Ranked { cells: Vec::new() };
    let tc = TaskCollection::new(0);
    let fair = add(&tc, &mut ranks, RANK_NORMAL);
    let rt = add(&tc, &mut ranks, rank_of(FIFO, 99));
    drain(&tc);
    // Spend CPU 0's budget: ticks 4 ms apart for a whole period.
    let mut now = 10_000_000_000u64;
    let mut spent = false;
    for _ in 0..300 {
        now += 4_000_000;
        spent = crate::rt_rank::rt_tick(now);
        if spent {
            break;
        }
    }
    assert!(spent, "950 ms of 4 ms ticks spends the budget");
    // No clock in the test build: the throttle holds, and the two take turns
    // as two fair tasks would, so the fair one is served while the real-time
    // one is runnable too.
    notify(&tc, rt);
    notify(&tc, fair);
    let first = take(&tc);
    notify(&tc, first);
    let second = take(&tc);
    assert_ne!(first, second, "a throttled CPU served the same task twice");
    drain(&tc);
    // A tick in the next period lifts it.
    assert!(!crate::rt_rank::rt_tick(now + crate::rt_rank::RT_PERIOD_NS));
    notify(&tc, fair);
    notify(&tc, rt);
    assert_eq!(take(&tc), rt);
    drain(&tc);
}
