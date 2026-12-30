//! What a thread must forget when its process calls `execve`, and what it
//! must not.
//!
//! Every field [`LinuxThread::reset_for_exec`] clears holds an address in
//! the image `execve` destroys, or handler state whose handler goes with
//! it. So each of these is a way the kernel would otherwise reach into
//! the NEW program with a number that described the old one.

use super::*;
use crate::signal::SignalStackFlags;

/// A thread with a NON-DEFAULT value in every single field. A fixture
/// that is already empty where the test asserts emptiness asserts
/// nothing, so this one leaves nothing at its default.
fn a_thread_in_full_swing() -> LinuxThread {
    let mut signals = Sigset::empty();
    signals.insert(Signal::SIGUSR2);
    let mut signal_mask = Sigset::empty();
    signal_mask.insert(Signal::SIGPIPE);
    let mut saved = Sigset::empty();
    saved.insert(Signal::SIGWINCH);
    LinuxThread {
        clear_child_tid: 0x7fff_0000.into(),
        exiting: false,
        signals,
        signal_mask,
        saved_sigmask: Some(saved),
        signal_alternate_stack: SignalStack {
            sp: 0x5000_0000,
            flags: SignalStackFlags::AUTODISARM,
            size: 0x4000,
            pad: Default::default(),
        },
        robust_list: 0x6000_0000.into(),
        robust_list_len: core::mem::size_of::<RobustList>(),
        handling_signal: Some(Signal::SIGUSR2 as u32),
        comm: String::from("programa-viejo"),
        sigwait: Sigset::default(),
        timerslack_ns: 1_234_567,
        timerslack_default_ns: 0,
        ioprio: IDLE_IOPRIO,
        mempolicy: Default::default(),
        rseq: None,
        nsproxy: None,
        keys: Default::default(),
        queue: SigQueue::default(),
        handling_info: SigInfo::default(),
        restart_sleep: None,
        seccomp: Seccomp::Strict,
        landlock: Default::default(),
        sud: Some(crate::sud::Sud {
            offset: 0x40_0000,
            len: 0x1000,
            selector: 0x7000_0000,
        }),
        ioports: {
            let mut io = ioperm::IoPerm::default();
            io.ioperm(0x80, 1, true, true).unwrap();
            io.set_iopl(3, true).unwrap();
            io
        },
    }
}

/// ioperm(2): "Permissions are preserved across execve(2); this is useful
/// for giving port access permissions to unprivileged programs", and
/// `iopl` the same.
#[test]
fn a_thread_that_execs_keeps_its_io_ports() {
    let mut t = a_thread_in_full_swing();
    t.reset_for_exec();
    assert_eq!(t.ioports.iopl(), 3);
    assert!(t.ioports.bitmap().is_some_and(|b| b.allows(0x80)));
}

/// `begin_new_exec` clears the Syscall User Dispatch: its range and its
/// selector were addresses in the image being replaced.
#[test]
fn a_thread_that_execs_has_no_syscall_user_dispatch() {
    let mut t = a_thread_in_full_swing();
    t.reset_for_exec();
    assert_eq!(t.sud(), None);
}

/// seccomp(2): "the existing mode and constraint filters are preserved
/// across a call to execve(2)". Dropped there, a sandbox is as good as
/// the first `execve` it allows.
#[test]
fn a_thread_that_execs_keeps_its_seccomp_mode() {
    let mut t = a_thread_in_full_swing();
    t.reset_for_exec();
    assert_eq!(t.seccomp().mode(), crate::seccomp::MODE_STRICT);
}

#[test]
fn a_thread_that_execs_no_longer_has_an_alternate_signal_stack() {
    // `sas_ss_reset(me)` in `begin_new_exec()`. That address named the
    // image `execve` destroyed; the next `SA_ONSTACK` signal would put
    // its frame there, in the middle of whatever the new program mapped.
    let mut t = a_thread_in_full_swing();
    t.reset_for_exec();
    let alt = t.signal_alternate_stack;
    // Spelled out rather than compared against `SignalStack::default()`:
    // a test that checks a value against the very constant it is meant to
    // pin moves with it and checks nothing.
    assert_eq!(alt.sp, 0);
    assert_eq!(alt.size, 0);
    assert!(alt.flags.contains(SignalStackFlags::DISABLE));
    // And what that means where it is read: no frame goes there.
    assert!(!alt.usable_from(0x1000));
}

#[test]
fn a_thread_that_execs_holds_no_robust_locks() {
    // `me->robust_list = NULL` in `begin_new_exec()`. This head is the
    // one the kernel WALKS and compare-exchanges when the thread dies
    // (see `walk_robust_list`), so a stale one has it writing
    // FUTEX_OWNER_DIED into words of the new program that happen to
    // carry this thread's tid.
    let mut t = a_thread_in_full_swing();
    t.reset_for_exec();
    assert_eq!(t.robust_list.as_addr(), 0);
    assert_eq!(t.robust_list_len, 0);
    assert!(walk_robust_list(
        t.robust_list.as_addr(),
        core::mem::size_of::<usize>(),
        |_| { panic!("a thread that has just exec'd must read no user memory") }
    )
    .is_empty());
}

#[test]
fn a_thread_that_execs_forgets_the_set_tid_address_word() {
    // `mm_release()` sets `tsk->clear_child_tid = NULL`. Kept, the kernel
    // writes a zero and futex-wakes at that address when the thread dies
    // -- an address that is now somewhere inside the new program.
    let mut t = a_thread_in_full_swing();
    assert_ne!(t.tid_address(), 0, "the fixture must have one to forget");
    t.reset_for_exec();
    assert_eq!(t.tid_address(), 0);
}

#[test]
fn a_thread_that_execs_from_inside_a_handler_can_still_be_interrupted() {
    // The `sigreturn` that clears `handling_signal` is in the image
    // `execve` just destroyed, so it is never coming. `handle_signal`
    // delivers NOTHING while that field is set, so without this reset the
    // new program can never be interrupted again -- Ctrl-C included, for
    // the rest of its life, whatever it does.
    let mut t = a_thread_in_full_swing();
    assert!(
        t.handling_signal.is_some(),
        "the fixture must exec from inside a handler"
    );
    t.reset_for_exec();
    t.signals.insert(Signal::SIGINT);
    assert_eq!(
        t.handle_signal().map(|(sig, _, _)| sig),
        Some(Signal::SIGINT),
        "the new program never got its signal"
    );
}

#[test]
fn a_thread_that_execs_does_not_restore_the_old_programs_mask() {
    // `saved_sigmask` is the mask an `rt_sigsuspend` asked to have
    // reinstated once its handler returned. That handler went with the
    // image, so the mask must not survive to be installed behind the new
    // program's back by the first handler IT runs.
    let mut t = a_thread_in_full_swing();
    t.reset_for_exec();
    t.signals.insert(Signal::SIGINT);
    let (_, restore, _) = t.handle_signal().expect("SIGINT is deliverable");
    assert!(
        !restore.contains(Signal::SIGWINCH),
        "the frame carried the old program's suspend mask"
    );
    assert_eq!(restore.val(), t.signal_mask().val());
}

#[test]
fn a_thread_that_execs_answers_to_the_new_programs_name() {
    // execve(2) resets the name to the new image's basename, and empty is
    // how a reader knows to fall back to it; a stale `prctl(PR_SET_NAME)`
    // override would have /proc/<pid>/comm naming the program that is
    // gone.
    let mut t = a_thread_in_full_swing();
    t.reset_for_exec();
    assert!(t.comm.is_empty());
}

#[test]
fn signals_that_were_pending_are_still_pending_after_the_exec() {
    // execve(2): the set of pending signals is preserved. A SIGTERM sent
    // to a shell between its fork and its exec must still kill the
    // program the shell went on to run.
    let mut t = a_thread_in_full_swing();
    t.reset_for_exec();
    assert!(t.signals.contains(Signal::SIGUSR2));
}

#[test]
fn the_blocked_signal_mask_survives_the_exec() {
    // execve(2): the signal mask is preserved. This is what a program
    // that blocks a signal and then execs is relying on -- and it is the
    // documented way to hand a child a signal already blocked.
    let mut t = a_thread_in_full_swing();
    t.reset_for_exec();
    assert!(t.signal_mask().contains(Signal::SIGPIPE));
}

#[test]
fn the_timer_slack_survives_the_exec() {
    // prctl(2) lists PR_SET_TIMERSLACK among the settings that survive
    // both fork and exec; `begin_new_exec()` never touches it.
    let mut t = a_thread_in_full_swing();
    t.reset_for_exec();
    assert_eq!(t.timerslack_ns, 1_234_567);
}

#[test]
fn the_io_priority_survives_the_exec() {
    // `ionice -c3 cmd` is `ioprio_set(IOPRIO_WHO_PROCESS, 0, idle)` and
    // then `execve(cmd)`: the io_context is the task's, not the image's,
    // and `begin_new_exec()` never touches it.
    let mut t = a_thread_in_full_swing();
    t.reset_for_exec();
    assert_eq!(t.ioprio, IDLE_IOPRIO);
}
