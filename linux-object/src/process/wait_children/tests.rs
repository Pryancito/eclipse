//! Which children a wait sees: a traced one whatever `__WCLONE` says, and
//! with `__WNOTHREAD` only those of the calling thread.
//!
//! Fixed pids live in 93_7xx here.

use super::*;
use crate::thread::ThreadExt;
use async_std::task::block_on;
use rcore_fs_ramfs::RamFS;

fn a_parent(pid: KoID) -> (Arc<Process>, Arc<Thread>, Arc<Thread>) {
    let proc = Process::create_with_fixed_id_ext(
        &ROOT_JOB,
        pid,
        "parent",
        LinuxProcess::new(RamFS::new(), 0),
    )
    .unwrap();
    let first = Thread::create_linux(&proc).unwrap();
    let second = Thread::create_linux(&proc).unwrap();
    (proc, first, second)
}

fn interest(children: WaitChildren, thread: Option<KoID>) -> WaitInterest {
    WaitInterest {
        exited: true,
        stopped: false,
        continued: false,
        children,
        thread,
    }
}

/// gVisor's `WaitTest.TraceeWALL`: a child traced by its parent that dies
/// is seen by the parent's `waitpid(pid, __WCLONE)`, a plain child or not,
/// and reaped by it, so no zombie is left for the parent's next `wait(-1)`.
#[test]
fn a_child_that_died_traced_by_its_parent_is_seen_by_a_wclone_wait() {
    let (parent, _first, _second) = a_parent(93_701);
    ptrace::mark_died_traced(424_701);
    parent
        .linux()
        .record_child_exit(424_701, 0, ChildCpu::default(), 93_701);
    assert_eq!(
        block_on(wait_child_interest(
            &parent,
            424_701,
            true,
            true,
            interest(WaitChildren::Clone, None)
        ))
        .map(|(status, _)| status),
        Ok(wait_status_exited(0))
    );
    assert_eq!(
        block_on(wait_child(&parent, 424_701, true, true)).err(),
        Some(LxError::ECHILD),
        "the wait reaped it"
    );
    parent.exit(0);
}

/// Without the trace, the same wait is `ECHILD`, as before.
#[test]
fn an_untraced_plain_child_is_not_seen_by_a_wclone_wait() {
    let (parent, _first, _second) = a_parent(93_702);
    parent
        .linux()
        .record_child_exit(424_702, 0, ChildCpu::default(), 93_702);
    assert_eq!(
        block_on(wait_child_interest(
            &parent,
            424_702,
            true,
            true,
            interest(WaitChildren::Clone, None)
        ))
        .err(),
        Some(LxError::ECHILD)
    );
    parent.exit(0);
}

/// gVisor's `WaitSpecificChildTest.SiblingChildrenWNOTHREAD`: the zombie
/// of a child one thread forked is `ECHILD` to a `__WNOTHREAD` wait of its
/// sibling, and the forking thread's own `__WNOTHREAD` wait reaps it.
#[test]
fn a_wnothread_wait_sees_only_the_calling_threads_children() {
    let (parent, first, second) = a_parent(93_703);
    let child = Process::fork_from(&parent).unwrap();
    child.linux().set_forking_thread(first.id());
    let pid = child.id();
    child.exit(3);
    drop(child);
    assert_eq!(
        block_on(wait_child_interest(
            &parent,
            pid,
            true,
            true,
            interest(WaitChildren::Sigchld, Some(second.id()))
        ))
        .err(),
        Some(LxError::ECHILD),
        "a sibling's child"
    );
    assert_eq!(
        block_on(wait_child_interest(
            &parent,
            pid,
            true,
            true,
            interest(WaitChildren::Sigchld, Some(first.id()))
        ))
        .map(|(status, _)| status),
        Ok(wait_status_exited(3))
    );
    parent.exit(0);
}

/// A dead child of a thread that leaves is its heir's, zombies too.
#[test]
fn the_zombies_of_a_thread_that_leaves_are_its_heirs() {
    let (parent, first, second) = a_parent(93_704);
    let child = Process::fork_from(&parent).unwrap();
    child.linux().set_forking_thread(first.id());
    let pid = child.id();
    child.exit(4);
    drop(child);
    forget_forking_thread(&parent, first.id());
    assert_eq!(
        block_on(wait_child_interest(
            &parent,
            pid,
            true,
            true,
            interest(WaitChildren::Sigchld, Some(second.id()))
        ))
        .map(|(status, _)| status),
        Ok(wait_status_exited(4))
    );
    parent.exit(0);
}

/// The same when the zombie is filed before the trace's end is noted: the
/// mark goes on the zombie itself.
#[test]
fn a_zombie_filed_before_its_traced_death_is_noted_is_seen_too() {
    let (parent, _first, _second) = a_parent(93_705);
    parent
        .linux()
        .record_child_exit(424_705, 0, ChildCpu::default(), 93_705);
    parent.linux().note_traced_death(424_705);
    assert_eq!(
        block_on(wait_child_interest(
            &parent,
            424_705,
            true,
            true,
            interest(WaitChildren::Clone, None)
        ))
        .map(|(status, _)| status),
        Ok(wait_status_exited(0))
    );
    parent.exit(0);
}
