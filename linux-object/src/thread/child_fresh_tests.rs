//! Two fields a new thread must NOT take from the thread that made it,
//! neither of which `clone(2)` mentions, because neither is state of the
//! program: they are state of a system call that the creator is still
//! inside.
//!
//! The rest of the hand-over -- the mask, the name, the slack, the
//! sandbox, the alternate stack -- is in `clone_inheritance_tests`.

extern crate std;

use super::*;

/// `rt_sigtimedwait` parks a thread with the set it is waiting for, and
/// that set is an unblocked window: [`LinuxThread::wants_signal`] answers
/// yes for a signal in it even when the mask blocks it, so that the signal
/// aimed at the whole process is queued to the waiter.
///
/// Inherited, a child or a new thread would be chosen to take a signal it
/// is not waiting for and has blocked, and it would sit there until
/// something else arrived -- the dedicated-`sigwait`-thread pattern
/// failing in exactly the way the field exists to fix.
#[test]
fn a_new_thread_is_not_waiting_for_its_creators_signal() {
    let waiting = Signal::SIGUSR1;
    let mut parent = LinuxThread::initial();
    parent.set_signal_mask(Sigset::new(1 << (waiting as u64 - 1)));
    parent.sigwait = Sigset::new(1 << (waiting as u64 - 1));
    assert!(
        parent.wants_signal(waiting),
        "the premise: the parent is parked in `rt_sigtimedwait` for it"
    );

    for (what, child) in [
        ("a fork", parent.forked_child()),
        ("a new thread", parent.new_thread()),
    ] {
        assert!(
            !child.wants_signal(waiting),
            "{} is inside no `rt_sigtimedwait`, and a signal queued to it \
             stays blocked there for good",
            what
        );
        assert!(
            child.signal_mask().contains(waiting),
            "{} does inherit the mask, which is what makes it blocked",
            what
        );
    }
}

/// The restart block belongs to the `nanosleep` the creator is in the
/// middle of: `copy_process` gives the new task one that restarts nothing.
/// Inherited, the child's first `restart_syscall` -- which is what an
/// interrupted sleep leaves behind for `sigreturn` to make -- would sleep
/// until a deadline measured in the parent's call.
#[test]
fn a_new_thread_has_no_sleep_to_finish() {
    let mut parent = LinuxThread::initial();
    parent.restart_sleep = Some(SleepRestart {
        deadline: core::time::Duration::from_secs(900),
        rem: 0x4000,
        abi32: false,
    });

    assert!(
        parent.forked_child().restart_sleep.is_none(),
        "the child would finish its parent's sleep"
    );
    assert!(
        parent.new_thread().restart_sleep.is_none(),
        "and so would the new thread"
    );
}

/// And neither does the image an `execve` replaces: the deadline was
/// measured inside the call of a program that no longer exists, and the
/// `restart_syscall` left behind would sleep the new one until it.
#[test]
fn an_exec_leaves_no_sleep_to_finish_either() {
    let mut thread = LinuxThread::initial();
    thread.restart_sleep = Some(SleepRestart {
        deadline: core::time::Duration::from_secs(900),
        rem: 0x4000,
        abi32: false,
    });
    thread.reset_for_exec();
    assert!(
        thread.restart_sleep.is_none(),
        "the new image would finish the old one's sleep"
    );
}
