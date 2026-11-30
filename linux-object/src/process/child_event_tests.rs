//! A blocked `wait*` is woken by a child-state event however many threads
//! of its process are waiting, and whoever clears the `SIGCHLD` bit.
//!
//! The waits are polled by hand, so the interleaving that lost the wakeup
//! -- an event, then another waiter's clear, then this wait's poll -- is
//! the one the test makes, not one a scheduler might make.
//!
//! Fixed pids live in 44_90x here.

use super::*;
use core::pin::Pin;
use core::task::{Context, Poll};
use rcore_fs_ramfs::RamFS;

fn a_parent(pid: KoID) -> Arc<Process> {
    Process::create_with_fixed_id_ext(&ROOT_JOB, pid, "parent", LinuxProcess::new(RamFS::new(), 0))
        .unwrap()
}

fn poll_once<F: Future>(f: Pin<&mut F>) -> Poll<F::Output> {
    let waker = futures::task::noop_waker();
    f.poll(&mut Context::from_waker(&waker))
}

/// The bit the other waiting thread clears for its own look, between the
/// child's exit and this wait's next poll.
fn another_waiter_clears(parent: &Arc<Process>) {
    let obj: Arc<dyn KernelObject> = parent.clone();
    obj.signal_clear(Signal::SIGCHLD);
}

#[test]
fn a_wait_for_any_child_sees_an_exit_whose_bit_another_waiter_cleared() {
    let parent = a_parent(44_901);
    let child = Process::fork_from(&parent).unwrap();
    let wait = wait_child_any(&parent, false, true);
    futures::pin_mut!(wait);
    assert!(poll_once(wait.as_mut()).is_pending(), "the child is alive");

    child.exit(7);
    another_waiter_clears(&parent);

    match poll_once(wait.as_mut()) {
        Poll::Ready(Ok((pid, _, _))) => assert_eq!(pid, child.id()),
        other => panic!(
            "a zombie child is waiting and the wait sleeps on: {:?}",
            other.map(|r| r.map(|(pid, _, _)| pid))
        ),
    }
}

#[test]
fn a_wait_for_one_child_sees_an_exit_whose_bit_another_waiter_cleared() {
    let parent = a_parent(44_902);
    let child = Process::fork_from(&parent).unwrap();
    let wait = wait_child(&parent, child.id(), false, true);
    futures::pin_mut!(wait);
    assert!(poll_once(wait.as_mut()).is_pending(), "the child is alive");

    child.exit(7);
    another_waiter_clears(&parent);

    assert!(
        matches!(poll_once(wait.as_mut()), Poll::Ready(Ok(_))),
        "a zombie child is waiting and the wait sleeps on"
    );
}

/// The event count is what carries it, not the bit: an exit pulses the
/// bit once and counts once, and the count never goes back.
#[test]
fn every_child_event_is_counted() {
    let parent = a_parent(44_903);
    let child = Process::fork_from(&parent).unwrap();
    let before = child_events_seen(&parent);
    child.exit(0);
    assert_ne!(child_events_seen(&parent), before);
}

/// A wait that finds nothing and nothing happens stays asleep: the count is
/// not a timer.
#[test]
fn with_no_event_the_wait_stays_asleep() {
    let parent = a_parent(44_904);
    let _child = Process::fork_from(&parent).unwrap();
    let wait = wait_child_any(&parent, false, true);
    futures::pin_mut!(wait);
    assert!(poll_once(wait.as_mut()).is_pending());
    another_waiter_clears(&parent);
    assert!(poll_once(wait.as_mut()).is_pending());
}
