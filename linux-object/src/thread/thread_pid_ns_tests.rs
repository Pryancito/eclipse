//! The number a thread gets in its PID namespace.
//!
//! Linux's `alloc_pid` numbers every task, threads included, in its
//! namespace and in each one above it, and the leader is the one whose
//! number IS the process's. So inside a `unshare(CLONE_NEWPID)` container
//! the worker threads have numbers of their own there, which is what
//! `/proc/<pid>/task` lists and what a `tgkill` from inside the container
//! names.

extern crate std;

use super::*;
use crate::process::{PidNamespace, ProcessExt};
use rcore_fs_ramfs::RamFS;
use zircon_object::task::ROOT_JOB;

/// A process of its own in a namespace under the machine's, the way a
/// `clone(CLONE_NEWPID)` child lands in one.
fn a_process_in_a_container(pid: u64) -> Arc<Process> {
    let outside = Process::create_linux(&ROOT_JOB, RamFS::new(), 0, None, pid).unwrap();
    let container =
        PidNamespace::new_child(&PidNamespace::initial(), outside.linux().user_ns().clone())
            .unwrap();
    let inside = Process::fork_into(&outside, false, Some(container)).unwrap();
    assert!(
        !inside.linux().pid_ns().is_initial(),
        "the premise: the child is in a namespace of its own"
    );
    inside
}

/// Every thread after the leader is numbered in the namespace, and the
/// leader is not numbered a second time: its number is the process's, drawn
/// when the process was made.
#[test]
fn a_worker_thread_is_numbered_inside_its_container() {
    let proc = a_process_in_a_container(79_301);
    let leader = Thread::create_linux(&proc).unwrap();
    let worker = Thread::create_linux(&proc).unwrap();
    assert_eq!(
        leader.id(),
        proc.id(),
        "the premise: the leader holds the pid"
    );

    let seen = proc.linux();
    assert_ne!(
        seen.pid_vnr(worker.id()),
        0,
        "the worker has no number in its own namespace: nothing inside the \
         container can name it, and `/proc/<pid>/task` cannot list it"
    );
    assert_ne!(
        seen.pid_vnr(leader.id()),
        0,
        "and the leader keeps the pid's"
    );
    assert_ne!(
        seen.pid_vnr(worker.id()),
        seen.pid_vnr(leader.id()),
        "two tasks with one number inside the container"
    );
}

/// The machine's own namespace numbers nothing: a koid there is its own
/// number (`pid_vnr`'s fast path), so a thread of an ordinary process is
/// named without ever being attached.
#[test]
fn outside_a_container_a_thread_is_its_own_number() {
    let proc = Process::create_linux(&ROOT_JOB, RamFS::new(), 0, None, 79_302).unwrap();
    let worker = Thread::create_linux(&proc).unwrap();
    assert_eq!(proc.linux().pid_vnr(worker.id()), worker.id() as usize);
}
