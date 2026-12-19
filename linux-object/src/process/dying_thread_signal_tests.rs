//! A process-directed signal never lands on a thread on its way out.
//!
//! `send_signal_to_process` queues a signal on the first thread that does not
//! block it, and a dying thread blocks nothing and takes nothing again: the
//! signal was queued there and lost. A SIGTERM sent while a worker was in
//! `pthread_exit` did not end the process. Linux's `wants_signal()` skips a
//! thread with `PF_EXITING` for this. And an `execve` from a non-leader
//! thread now leaves exactly that shape for a moment: the old thread on its
//! way out, first in the list, and the new leader behind it.

use super::*;
use crate::thread::ThreadExt;
use rcore_fs_ramfs::RamFS;
use zircon_object::task::Task;

fn a_process(pid: KoID) -> (Arc<Process>, Arc<Thread>, Arc<Thread>) {
    let proc = Process::create_with_fixed_id_ext(
        &ROOT_JOB,
        pid,
        "two",
        LinuxProcess::new(RamFS::new(), 0),
    )
    .unwrap();
    let first = Thread::create_linux(&proc).unwrap();
    let second = Thread::create_linux(&proc).unwrap();
    (proc, first, second)
}

#[test]
fn a_signal_goes_past_a_dying_thread_to_a_live_one() {
    let (proc, first, second) = a_process(48_201);
    first.kill();

    send_signal_to_process(proc.id() as usize, LinuxSignal::SIGTERM).unwrap();

    assert!(
        !first.lock_linux().signals.contains(LinuxSignal::SIGTERM),
        "queued on a thread that will never take it"
    );
    assert!(second.lock_linux().signals.contains(LinuxSignal::SIGTERM));
}

/// The ordinary case is left as it was: the first thread that can take it.
#[test]
fn with_nobody_dying_the_first_thread_takes_it() {
    let (proc, first, second) = a_process(48_202);

    send_signal_to_process(proc.id() as usize, LinuxSignal::SIGTERM).unwrap();

    assert!(first.lock_linux().signals.contains(LinuxSignal::SIGTERM));
    assert!(!second.lock_linux().signals.contains(LinuxSignal::SIGTERM));
}

/// What `exit_linux` does about signals once its thread is `Dying`: the
/// `CurrentThread` it is a method of cannot be built outside a running
/// thread.
fn leave(proc: &Arc<Process>, thread: &Arc<Thread>) {
    thread.kill();
    proc.linux().rehome_shared_signals(proc, thread);
}

/// What the process was sent and a thread was chosen to take goes back to the
/// process when that thread leaves with `exit(2)` before taking it.
///
/// `sigqueue(getpid(), SIGRTMIN, v)` three times lands all three on the
/// first thread that does not block it. When that thread is a worker that
/// returns from its start routine before the next syscall return delivers
/// them, they used to leave with it: the sender was answered 0 and nobody
/// ever ran the handler (3 of 1500 in a QEMU run with threads coming and
/// going).
#[test]
fn signals_sent_to_the_process_outlive_the_thread_that_was_holding_them() {
    let (proc, first, second) = a_process(48_203);
    let rt = LinuxSignal::try_from(34u8).unwrap();
    for _ in 0..3 {
        send_signal_to_process(proc.id() as usize, rt).unwrap();
    }
    assert_eq!(
        first.lock_linux().queued_entries_of(rt),
        3,
        "the first thread takes them"
    );

    leave(&proc, &first);

    assert_eq!(
        second.lock_linux().queued_entries_of(rt),
        3,
        "left with the thread that exited"
    );
    assert!(second.lock_linux().signals.contains(rt));
}

/// A signal aimed at the thread itself (`tgkill`) is the thread's, and goes
/// with it: Linux discards a task's private pending set at exit.
#[test]
fn a_signal_sent_to_the_thread_goes_with_it() {
    let (proc, first, second) = a_process(48_204);
    let rt = LinuxSignal::try_from(35u8).unwrap();
    first.lock_linux().send_signal(rt, None, None).unwrap();

    leave(&proc, &first);

    assert_eq!(second.lock_linux().queued_entries_of(rt), 0);
    assert!(!second.lock_linux().signals.contains(rt));
}

/// With every thread that stays blocking it, it goes back to the process's
/// own pending set, where the first of them to unblock it pulls it.
#[test]
fn with_every_other_thread_blocking_it_the_process_keeps_it() {
    let (proc, first, second) = a_process(48_205);
    let rt = LinuxSignal::try_from(36u8).unwrap();
    let mut blocked = Sigset::empty();
    blocked.insert(rt);
    second.lock_linux().block_signals(&blocked);
    send_signal_to_process(proc.id() as usize, rt).unwrap();
    send_signal_to_process(proc.id() as usize, rt).unwrap();

    leave(&proc, &first);

    let lp = proc.linux();
    assert!(lp.shared_pending().contains(rt), "lost");
    second.lock_linux().unblock_signals(&blocked);
    lp.pull_shared_pending_into(&second);
    assert_eq!(second.lock_linux().queued_entries_of(rt), 2);
}

/// What was pulled off the process's own queue (`move_into`) is the
/// process's too: a thread that unblocked it, took one, and left.
#[test]
fn pulled_signals_go_back_too() {
    let (proc, first, second) = a_process(48_206);
    let rt = LinuxSignal::try_from(37u8).unwrap();
    let mut blocked = Sigset::empty();
    blocked.insert(rt);
    first.lock_linux().block_signals(&blocked);
    second.lock_linux().block_signals(&blocked);
    for _ in 0..3 {
        send_signal_to_process(proc.id() as usize, rt).unwrap();
    }
    let lp = proc.linux();
    first.lock_linux().unblock_signals(&blocked);
    lp.pull_shared_pending_into(&first);
    first.lock_linux().take_siginfo(rt);
    second.lock_linux().unblock_signals(&blocked);

    leave(&proc, &first);

    assert_eq!(second.lock_linux().queued_entries_of(rt), 2);
}
