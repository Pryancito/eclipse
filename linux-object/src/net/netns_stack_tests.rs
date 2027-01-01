//! The stack process of a namespace: started again when it dies, and
//! never taken for a pid that is not it any more.

use super::netns::*;
use crate::process::{LinuxProcess, ProcessExt, UserNamespace};
use crate::signal::Signal;
use crate::thread::ThreadExt;
use alloc::sync::Arc;
use alloc::vec::Vec;
use lock::Mutex;
use rcore_fs_ramfs::RamFS;
use zircon_object::object::KernelObject;
use zircon_object::task::{Process, ROOT_JOB};

/// The stacks the test starter made, in order.
static STARTED: Mutex<Vec<Arc<Process>>> = Mutex::new(Vec::new());
/// The pid the next test stack takes.
static NEXT_PID: Mutex<u64> = Mutex::new(0);

fn a_process(pid: u64) -> Arc<Process> {
    Process::create_with_fixed_id_ext(
        &ROOT_JOB,
        pid,
        "netstack",
        LinuxProcess::new(RamFS::new(), 0),
    )
    .unwrap()
}

/// What the loader's starter does, with no program to run: a process,
/// said to be the namespace's before it would run.
fn test_starter(inum: u64) -> Option<Arc<Process>> {
    let ns = by_card_id(inum)?;
    let pid = {
        let mut next = NEXT_PID.lock();
        *next += 1;
        *next
    };
    let proc = a_process(pid);
    note_server(&proc, &ns);
    STARTED.lock().push(proc.clone());
    Some(proc)
}

fn started() -> usize {
    STARTED.lock().len()
}

fn setup(first_pid: u64) -> lock::MutexGuard<'static, ()> {
    let g = super::NET_TEST_LOCK.lock();
    set_stack_starter(test_starter);
    STARTED.lock().clear();
    *NEXT_PID.lock() = first_pid;
    g
}

#[test]
fn a_namespace_stack_that_died_is_started_again() {
    let _g = setup(71_000);
    let ns = NetNamespace::new(UserNamespace::initial());
    ns.cards_arrived();
    assert_eq!(started(), 1);
    ns.cards_arrived();
    assert_eq!(started(), 1, "one runs");
    let first = STARTED.lock()[0].clone();
    let pid = first.id() as usize;
    assert!(served_by(pid).is_some_and(|s| Arc::ptr_eq(&s, &ns)));
    // It dies (its zombie not reaped yet): it is no stack any more.
    first.exit(137);
    assert!(
        served_by(pid).is_none(),
        "a dead stack's pid serves nothing"
    );
    ns.cards_arrived();
    assert_eq!(started(), 2, "a card that comes up has a stack again");
    drop(ns);
    for p in STARTED.lock().drain(..) {
        p.exit(0);
    }
}

#[test]
fn a_stack_that_keeps_dying_is_waited_for_longer() {
    let _g = setup(72_000);
    let ns = NetNamespace::new(UserNamespace::initial());
    ns.cards_arrived();
    let waits: Vec<u64> = (0..9)
        .map(|_| ns.restart_wait_for_test().as_secs())
        .collect();
    assert_eq!(waits, [1, 2, 4, 8, 16, 32, 60, 60, 60]);
    drop(ns);
    for p in STARTED.lock().drain(..) {
        p.exit(0);
    }
}

#[test]
fn a_gone_namespace_kills_no_pid_that_is_not_its_stack() {
    let _g = setup(73_000);
    let ns = NetNamespace::new(UserNamespace::initial());
    ns.cards_arrived();
    let stack = STARTED.lock().pop().unwrap();
    let pid = stack.id();
    stack.exit(0);
    drop(stack);
    // Reaped, and its pid given to somebody else.
    let other = a_process(pid);
    let thread = zircon_object::task::Thread::create_linux(&other).unwrap();
    let killed = || {
        other.has_exited()
            || other.linux().shared_pending().contains(Signal::SIGKILL)
            || thread.lock_linux().signals.contains(Signal::SIGKILL)
    };
    drop(ns);
    assert!(!killed(), "the new owner of the pid was sent no SIGKILL");
    // What the namespace did when it kept the pid: the check sees it.
    let _ = crate::process::send_signal_to_process(pid as usize, Signal::SIGKILL);
    assert!(killed());
    other.exit(0);
}

/// A starter that, while it starts one, sees another card come up (what
/// a second CPU's notification does in the middle of a start).
fn starter_racing_a_card(inum: u64) -> Option<Arc<Process>> {
    let ns = by_card_id(inum)?;
    if started() == 0 {
        ns.cards_arrived();
    }
    test_starter(inum)
}

fn failing_starter(_inum: u64) -> Option<Arc<Process>> {
    None
}

#[test]
fn a_card_that_comes_up_during_a_start_makes_no_second_stack() {
    let _g = setup(74_000);
    set_stack_starter(starter_racing_a_card);
    let ns = NetNamespace::new(UserNamespace::initial());
    ns.cards_arrived();
    assert_eq!(started(), 1);
    drop(ns);
    for p in STARTED.lock().drain(..) {
        p.exit(0);
    }
}

#[test]
fn a_restart_that_fails_says_so_to_be_tried_again() {
    let _g = setup(75_000);
    set_stack_starter(failing_starter);
    let ns = NetNamespace::new(UserNamespace::initial());
    assert!(!ns.start_again_for_test(), "no stack runs after it");
    set_stack_starter(test_starter);
    assert!(ns.start_again_for_test());
    assert_eq!(started(), 1);
    drop(ns);
    for p in STARTED.lock().drain(..) {
        p.exit(0);
    }
}
