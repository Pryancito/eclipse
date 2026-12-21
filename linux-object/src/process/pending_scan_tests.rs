//! What [`check_signals_of`] answers a blocking syscall, asked of a whole
//! process rather than of one disposition.
//!
//! [`pending_effect`] has a suite of its own, over handler and signal, and
//! it measures the RULE. Nothing measured the SCAN around it: which set it
//! reads, whether it reads the mask at all, whether it first pulls the
//! process-directed signals a thread may now take, and what it answers for a
//! thread whose process has already gone. Each of those can be answered
//! wrongly with every rule intact -- a blocked signal that interrupts, a
//! process-directed signal that never ends the wait, a wait that outlives
//! its own process.
//!
//! Fixed pids live in 93_93x here.

use super::*;
use crate::thread::ThreadExt;
use rcore_fs_ramfs::RamFS;

fn a_process(pid: KoID) -> (Arc<Process>, Arc<Thread>) {
    let proc = Process::create_with_fixed_id_ext(
        &ROOT_JOB,
        pid,
        "scan",
        LinuxProcess::new(RamFS::new(), 0),
    )
    .unwrap();
    let thread = Thread::create_linux(&proc).unwrap();
    (proc, thread)
}

fn just(signal: LinuxSignal) -> Sigset {
    let mut set = Sigset::empty();
    set.insert(signal);
    set
}

/// The mask is the whole difference between "pending" and "deliverable". A
/// scan that skips it hands `EINTR` to a thread that has deliberately
/// blocked the signal -- which is every program that does its signal work
/// in `sigwait` or a signalfd.
#[test]
fn a_blocked_signal_does_not_interrupt_the_wait_it_is_pending_under() {
    let (proc, thread) = a_process(93_931);
    thread
        .lock_linux()
        .set_signal_mask(just(LinuxSignal::SIGTERM));
    thread.lock_linux().queue_signal(LinuxSignal::SIGTERM, None);

    assert_eq!(
        check_signals_of(&thread),
        Ok(()),
        "a blocked signal is pending, not deliverable"
    );
    assert!(
        thread.lock_linux().signals.contains(LinuxSignal::SIGTERM),
        "and it stays pending for whenever it is unblocked"
    );

    // Unblocked, the same signal ends the wait.
    thread.lock_linux().set_signal_mask(Sigset::empty());
    assert_eq!(check_signals_of(&thread), Err(LxError::EINTR));
    proc.exit(0);
}

/// A process-directed signal waiting on the PROCESS (`shared_pending`,
/// where a `kill(pid)` leaves it while every thread has it blocked) has to
/// be pulled onto the thread before the scan, or the thread sits in its
/// `ppoll` with the process's SIGTERM next to it and never sees it.
#[test]
fn a_process_directed_signal_is_pulled_in_before_the_scan() {
    let (proc, thread) = a_process(93_932);
    // Blocked while it is sent, so it lands on the process, not the thread.
    thread
        .lock_linux()
        .set_signal_mask(just(LinuxSignal::SIGTERM));
    send_signal_to_process(proc.id() as usize, LinuxSignal::SIGTERM).unwrap();
    assert!(
        proc.linux().shared_pending().contains(LinuxSignal::SIGTERM),
        "it is the process's, not the thread's"
    );

    // Now unblocked: the next wait must take it and end.
    thread.lock_linux().set_signal_mask(Sigset::empty());
    assert_eq!(
        check_signals_of(&thread),
        Err(LxError::EINTR),
        "the wait ends for a signal the process was holding"
    );
    assert!(
        thread.lock_linux().signals.contains(LinuxSignal::SIGTERM),
        "and the thread now owns it"
    );
    proc.exit(0);
}

/// A thread whose process has exited is in a wait nothing will ever answer:
/// the process is gone, so no signal, no child and no timer of its can
/// arrive. It ends with `EINTR` on the way out, whatever is pending.
#[test]
fn a_wait_does_not_outlive_the_process_it_belongs_to() {
    let (proc, thread) = a_process(93_933);
    assert_eq!(check_signals_of(&thread), Ok(()), "nothing pending yet");
    proc.exit(0);
    assert_eq!(
        check_signals_of(&thread),
        Err(LxError::EINTR),
        "an exited process's wait is over"
    );
}
