//! The run-queue class a thread publishes: [`rank_of`] against the order the
//! scheduler serves (real-time by priority, then fair, then `SCHED_IDLE`),
//! and [`Thread::set_sched`] / [`Thread::inherit_sched`] keeping the shared
//! cell in step with the policy.

extern crate std;

use super::sched_rank::{rank_of, RANK_IDLE, RANK_NORMAL};
use super::*;
use crate::task::*;

fn a_thread() -> Arc<Thread> {
    let root = Job::root();
    let proc = Process::create(&root, "proc").expect("a process");
    Thread::create(&proc, "a thread").expect("a thread")
}

#[test]
fn ranks_order_the_classes_as_linux_does() {
    assert_eq!(rank_of(SCHED_IDLE, 0), RANK_IDLE);
    for policy in [SCHED_NORMAL, SCHED_BATCH, SCHED_DEADLINE] {
        assert_eq!(rank_of(policy, 0), RANK_NORMAL, "policy {}", policy);
    }
    // Every real-time priority is above the fair class, and a higher one is
    // above a lower one, FIFO and RR alike.
    let mut last = RANK_NORMAL;
    for prio in 1..=99u8 {
        let fifo = rank_of(SCHED_FIFO, prio);
        assert_eq!(fifo, rank_of(SCHED_RR, prio));
        assert!(fifo > last, "prio {} ranks {} after {}", prio, fifo, last);
        last = fifo;
    }
    // Out-of-range priorities cannot reach the syscalls, but never fall
    // into the fair class either.
    assert_eq!(rank_of(SCHED_FIFO, 0), rank_of(SCHED_FIFO, 1));
    assert_eq!(rank_of(SCHED_RR, 200), rank_of(SCHED_RR, 99));
}

#[test]
fn a_new_thread_is_fair_and_set_sched_moves_its_rank() {
    let t = a_thread();
    assert_eq!(t.sched_rank(), RANK_NORMAL);
    t.set_sched(SCHED_FIFO, 0, 99);
    assert_eq!(t.sched_rank(), rank_of(SCHED_FIFO, 99));
    t.set_sched(SCHED_FIFO, 0, 50);
    assert_eq!(t.sched_rank(), rank_of(SCHED_FIFO, 50));
    t.set_sched(SCHED_IDLE, 0, 0);
    assert_eq!(t.sched_rank(), RANK_IDLE);
    t.set_sched(SCHED_NORMAL, 5, 0);
    assert_eq!(t.sched_rank(), RANK_NORMAL);
}

#[test]
fn a_child_inherits_the_rank_unless_reset_on_fork() {
    let parent = a_thread();
    parent.set_sched(SCHED_FIFO, 0, 99);
    let child = a_thread();
    child.inherit_sched(&parent);
    assert_eq!(child.sched_rank(), rank_of(SCHED_FIFO, 99));

    parent.set_sched_reset_on_fork(true);
    let reset = a_thread();
    reset.inherit_sched(&parent);
    assert_eq!(reset.sched_rank(), RANK_NORMAL);
}

#[test]
fn a_real_time_thread_has_no_wake_floor() {
    // A wake that does not outrank it is no reason to arm a timer: the
    // request waits for the thread to block, as Linux's would.
    let t = a_thread();
    t.set_sched(SCHED_RR, 0, 10);
    assert_eq!(t.sched_wake_preempt_floor_end(), None);
    t.set_sched(SCHED_FIFO, 0, 10);
    assert_eq!(t.sched_wake_preempt_floor_end(), None);
}

#[test]
fn hosted_ranks_never_give_a_wake_verdict_or_throttle() {
    // The libos HAL has no run queue: no wake is recorded and no budget is
    // kept, so the fair rules decide and the tick never throttles.
    let t = a_thread();
    t.set_sched(SCHED_FIFO, 0, 50);
    assert_eq!(t.sched_rank_wake_verdict(), Some(false));
    assert!(!t.sched_rt_tick(1_000_000_000));
    t.set_sched(SCHED_NORMAL, 0, 0);
    assert_eq!(t.sched_rank_wake_verdict(), None);
    assert!(!t.sched_rt_tick(2_000_000_000));
}
