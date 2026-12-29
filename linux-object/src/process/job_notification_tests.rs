//! What a job-control stop and continue leave behind for a `wait*`, and who
//! is told about them.
//!
//! Three pieces of state move together here -- `job_stopped`, the pending
//! STOP notification and the pending CONTINUE one -- and the suite measured
//! only the first. A continue left pending across the next stop is a
//! `wait(WCONTINUED)` told a job resumed when it has just been stopped
//! again; a continue notification sent for a process that was never stopped
//! is the same lie from the other side; and a `WNOWAIT` peek that consumed
//! the notification is a continue nobody else can ever see.
//!
//! Fixed pids live in 93_84x here.

use super::*;
use crate::thread::ThreadExt;
use rcore_fs_ramfs::RamFS;

fn a_process(pid: KoID) -> Arc<Process> {
    let proc = Process::create_with_fixed_id_ext(
        &ROOT_JOB,
        pid,
        "job",
        LinuxProcess::new(RamFS::new(), 0),
    )
    .unwrap();
    Thread::create_linux(&proc).unwrap();
    proc
}

const SIGTSTP: u8 = LinuxSignal::SIGTSTP as u8;

const STOPS_ONLY: WaitInterest = WaitInterest {
    exited: false,
    stopped: true,
    continued: false,
    children: WaitChildren::Sigchld,
    thread: None,
};

const CONTINUES_ONLY: WaitInterest = WaitInterest {
    exited: false,
    stopped: false,
    continued: true,
    children: WaitChildren::Sigchld,
    thread: None,
};

/// A stop clears any continue that was still waiting to be reported: the
/// process is stopped NOW, and a `wait(WCONTINUED)` that still found the old
/// continue would tell a shell the job is running while it sits stopped.
#[test]
fn a_new_stop_takes_back_the_continue_nobody_collected() {
    let proc = a_process(93_841);
    let lp = proc.linux();
    lp.job_stop(&proc, SIGTSTP);
    assert!(lp.job_continue(&proc), "it was stopped");
    lp.job_stop(&proc, SIGTSTP);
    assert_eq!(
        lp.take_wait_notification(CONTINUES_ONLY, true),
        None,
        "the continue is gone"
    );
    assert_eq!(
        lp.take_wait_notification(STOPS_ONLY, true),
        Some(wait_status_stopped(SIGTSTP)),
        "and the stop is what there is to report"
    );
}

/// The signal a stop is reported with is the signal that caused it:
/// `WSTOPSIG` is how a debugger or a shell tells a `^Z` from a
/// `SIGTTIN`.
#[test]
fn a_stop_is_reported_with_the_signal_that_caused_it() {
    let proc = a_process(93_842);
    let lp = proc.linux();
    lp.job_stop(&proc, LinuxSignal::SIGTTOU as u8);
    assert_eq!(
        lp.take_wait_notification(STOPS_ONLY, true),
        Some(wait_status_stopped(LinuxSignal::SIGTTOU as u8))
    );
}

/// `WNOWAIT` leaves both notifications where they are: a peek that consumed
/// one is a stop or a continue that no later `wait` can ever see.
#[test]
fn a_peek_leaves_the_stop_and_the_continue_for_the_next_wait() {
    let proc = a_process(93_843);
    let lp = proc.linux();
    lp.job_stop(&proc, SIGTSTP);
    assert!(lp.take_wait_notification(STOPS_ONLY, false).is_some());
    assert!(
        lp.take_wait_notification(STOPS_ONLY, true).is_some(),
        "the peek left it"
    );
    lp.job_continue(&proc);
    assert_eq!(
        lp.take_wait_notification(CONTINUES_ONLY, false),
        Some(WAIT_STATUS_CONTINUED)
    );
    assert_eq!(
        lp.take_wait_notification(CONTINUES_ONLY, true),
        Some(WAIT_STATUS_CONTINUED),
        "and the peek left that one too"
    );
}

/// A `SIGCONT` to a process that was NOT stopped notifies nobody: there is
/// nothing to report, and a parent in `wait(WCONTINUED)` woken by it would
/// be told a job resumed that never stopped.
#[test]
fn a_continue_of_a_process_that_was_not_stopped_tells_the_parent_nothing() {
    let parent = a_process(93_844);
    let child = Process::fork_from(&parent).unwrap();
    let before = child_events_seen(&parent);
    assert!(!child.linux().job_continue(&child), "it was never stopped");
    assert_eq!(
        child_events_seen(&parent),
        before,
        "so the parent heard nothing"
    );
    child.linux().job_stop(&child, SIGTSTP);
    let stopped = child_events_seen(&parent);
    assert!(child.linux().job_continue(&child));
    assert_ne!(
        child_events_seen(&parent),
        stopped,
        "and a real continue does tell it"
    );
}

/// Only one thread of a process may be in `execve` killing the others, and
/// the claim is TAKEN by the asking: two threads that both read "free" each
/// kill the other, both give up and the process ends with an exit status
/// nobody asked for.
#[test]
fn the_exec_claim_is_taken_by_the_one_that_asks_and_given_back() {
    let proc = a_process(93_845);
    let lp = proc.linux();
    assert!(lp.claim_exec(), "nobody held it");
    assert!(!lp.claim_exec(), "and now somebody does");
    lp.release_exec();
    assert!(lp.claim_exec(), "given back, it can be taken again");
}

/// A child that is forgotten takes its "file no zombie" mark with it: a mark
/// left behind sits under a pid this kernel recycles, where it would swallow
/// the zombie of the next real child to wear that pid.
#[test]
fn forgetting_a_child_clears_the_mark_abandoning_it_left() {
    let proc = a_process(93_846);
    let lp = proc.linux();
    lp.abandon_child(424_846);
    assert_eq!(lp.pending_zombie_suppressions(), 1, "the mark is armed");
    lp.forget_child(424_846);
    assert_eq!(
        lp.pending_zombie_suppressions(),
        0,
        "and the child it was for is gone with it"
    );
}

/// The limit a process starts with when nothing has set one: 1024 open
/// files, soft AND hard. An infinite hard limit here would let any process
/// raise its own soft limit as far as it liked without `CAP_SYS_RESOURCE`,
/// which is the whole of what a hard limit is for.
#[test]
fn the_default_limit_is_a_thousand_and_twenty_four_both_ways() {
    assert_eq!(
        RLimit::default(),
        RLimit {
            cur: 1024,
            max: 1024
        }
    );
}

/// A kill has to WAKE the threads parked in the stop, not merely clear it:
/// the thread sitting in [`wait_while_job_stopped`] is the one that has to
/// run the default `SIGKILL` action, and it cannot run it while it is
/// parked. Clearing `job_stopped` without pulsing the bit it is waiting on
/// leaves `kill -9` on a Ctrl-Z'd job doing nothing at all.
#[test]
fn a_kill_wakes_the_threads_parked_in_the_stop() {
    extern crate std;
    use core::pin::Pin;
    use core::task::{Context, Poll};
    let proc = a_process(93_847);
    proc.linux().job_stop(&proc, SIGTSTP);
    let parked = wait_while_job_stopped(&proc);
    futures::pin_mut!(parked);
    let poll = |f: Pin<&mut _>| {
        let waker = futures::task::noop_waker();
        core::future::Future::poll(f, &mut Context::from_waker(&waker))
    };
    assert!(
        poll(parked.as_mut()).is_pending(),
        "the process is stopped and the thread is parked"
    );
    proc.linux().job_wake_to_die(&proc);
    assert_eq!(
        poll(parked.as_mut()),
        Poll::Ready(()),
        "the kill woke it, and it leaves the park to die"
    );
}

/// `si_uid` of the `SIGCHLD` a stop raises is the child's REAL uid
/// (`wait_task_zombie`'s `task_uid(p)`), which is the one a `setuid` binary
/// has left where its caller put it. Reporting the effective one tells the
/// parent's handler that root stopped when a user's program did.
#[test]
fn the_stop_notification_carries_the_childs_real_uid() {
    let parent = a_process(93_848);
    let child = a_process(93_849);
    // The parent must keep the signal pending to be asked about it, and it
    // has to be the child's parent for the notification to go anywhere.
    parent
        .threads()
        .first()
        .unwrap()
        .lock_linux()
        .set_signal_mask(Sigset::new(1 << (LinuxSignal::SIGCHLD as u64 - 1)));
    {
        let mut inner = parent.linux().inner.lock();
        inner.children.insert(child.id(), child.clone());
    }
    child.linux().set_parent(&parent);
    // Real and effective pulled apart, the way a `setuid` program runs.
    {
        let mut inner = child.linux().inner.lock();
        inner.credentials.ruid = 4242;
        inner.credentials.euid = 0;
    }

    child.linux().job_stop(&child, SIGTSTP);

    let info = {
        let mut guard = parent.linux().inner.lock();
        let inner = &mut *guard;
        assert!(
            inner.shared_pending.contains(LinuxSignal::SIGCHLD),
            "the parent was told"
        );
        (inner.shared_queue).take(&mut inner.shared_pending, LinuxSignal::SIGCHLD)
    };
    let bytes = info.as_bytes();
    let si_uid = u32::from_ne_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    assert_eq!(si_uid, 4242, "the child's real uid, not its effective one");
}
