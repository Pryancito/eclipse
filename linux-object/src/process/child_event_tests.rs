//! A blocked `wait*` is woken by a child-state event however many threads
//! of its process are waiting, and whoever clears the `SIGCHLD` bit.
//!
//! The waits are polled by hand, so the interleaving that lost the wakeup
//! -- an event, then another waiter's clear, then this wait's poll -- is
//! the one the test makes, not one a scheduler might make.
//!
//! Fixed pids live in 44_90x here.

extern crate std;

use super::super::*;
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

/// `wait` awaited as `thread`, the current thread that `check_signals` asks
/// about, on a host thread of its own: the receiver gets the result once
/// the wait ends.
fn parked_as<T, F>(thread: &Arc<Thread>, wait: F) -> std::sync::mpsc::Receiver<T>
where
    T: Send + 'static,
    F: Future<Output = T> + Send + 'static,
{
    let thread = thread.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let r = async_std::task::block_on(async move {
            kernel_hal::thread::set_current_thread(Some(thread));
            wait.await
        });
        let _ = tx.send(r);
    });
    // Long enough for the wait to be parked, not merely started.
    std::thread::sleep(core::time::Duration::from_millis(50));
    rx
}

/// `tgkill(pid, tid, SIGUSR1)` at a thread blocked in `waitpid`, the way
/// `queue_signal_to_thread` sends it: queued on the thread, and the thread's
/// park woken. Nothing pulses the process's SIGCHLD bit, and that bit was
/// all the wait parked on, so it slept through the signal for as long as
/// its child lived.
#[test]
fn a_signal_aimed_at_the_waiting_thread_interrupts_the_wait() {
    use crate::thread::ThreadExt;
    let parent = a_parent(44_905);
    let thread = Thread::create_linux(&parent).unwrap();
    let _child = Process::fork_from(&parent).unwrap();
    let parent2 = parent.clone();
    let wait = parked_as(&thread, async move {
        wait_child_any(&parent2, false, true).await.map(|_| ())
    });
    assert!(
        wait.try_recv().is_err(),
        "the waitpid ended with its child still alive"
    );

    thread
        .lock_linux()
        .send_signal(LinuxSignal::SIGUSR1, None, None)
        .unwrap();
    wake_signal_sleeper(&thread);

    assert_eq!(
        wait.recv_timeout(core::time::Duration::from_secs(3)),
        Ok(Err(LxError::EINTR)),
        "a waitpid slept through a signal aimed at its own thread"
    );
}

/// The same for a wait on one child, `waitpid(pid, ...)`.
#[test]
fn a_signal_aimed_at_the_waiting_thread_interrupts_a_wait_for_one_child() {
    use crate::thread::ThreadExt;
    let parent = a_parent(44_906);
    let thread = Thread::create_linux(&parent).unwrap();
    let child = Process::fork_from(&parent).unwrap();
    let (parent2, pid) = (parent.clone(), child.id());
    let wait = parked_as(&thread, async move {
        wait_child(&parent2, pid, false, true).await.map(|_| ())
    });

    thread
        .lock_linux()
        .send_signal(LinuxSignal::SIGUSR1, None, None)
        .unwrap();
    wake_signal_sleeper(&thread);

    assert_eq!(
        wait.recv_timeout(core::time::Duration::from_secs(3)),
        Ok(Err(LxError::EINTR))
    );
}

/// A death counts an event at the reaper even when the reaper asked for NO
/// notification: a parent that ignores `SIGCHLD` gets no signal and keeps no
/// zombie, and the zircon pulse is the only thing left that can end its
/// blocked `wait*` -- which then comes back `ECHILD`, the way POSIX says a
/// `wait` ends when `SIGCHLD` is ignored. Without the pulse that wait never
/// returns at all.
///
/// The ordinary path pulses twice (this one, and the parent notification),
/// so only a reaper that is told nothing measures this one.
#[test]
fn a_death_nobody_is_notified_of_still_wakes_a_blocked_wait() {
    use crate::signal::{SignalAction, SIG_IGN};
    let parent = a_parent(44_905);
    parent.linux().set_signal_action(
        LinuxSignal::SIGCHLD,
        SignalAction {
            handler: SIG_IGN,
            flags: Default::default(),
            restorer: 0,
            mask: Default::default(),
        },
    );
    let child = Process::fork_from(&parent).unwrap();
    let wait = wait_child_any(&parent, false, true);
    futures::pin_mut!(wait);
    assert!(poll_once(wait.as_mut()).is_pending(), "the child is alive");
    let before = child_events_seen(&parent);
    child.exit(0);
    assert_ne!(
        child_events_seen(&parent),
        before,
        "the autoreaped death counted an event all the same"
    );
    assert!(
        matches!(poll_once(wait.as_mut()), Poll::Ready(Err(LxError::ECHILD))),
        "and the wait ends, with nothing left to collect"
    );
}
