//! `waitpid(pid)` and `wait(-1)` asked about a child that is not the kind
//! the call wants, and about a reap that has already happened.
//!
//! Three questions run through both wait paths and only the first had tests:
//! whether the call takes DEATHS at all (`WEXITED`), which children it may
//! see by the signal they die with (`__WCLONE` / `__WALL`), and whether it
//! REAPS what it finds (`WNOWAIT`). Each is a one-line condition in four
//! places, and the mutation sweep could delete any of them with the suite
//! still green -- a `waitpid(pid, WSTOPPED)` would collect a zombie it never
//! asked for, a `wait` without `__WALL` would collect a thread-library's
//! clone child out from under `pthread_join`, and a `WNOWAIT` peek would
//! charge the child's CPU to the parent's `RUSAGE_CHILDREN` twice.
//!
//! Fixed pids live in 93_6xx here; they are a global table, so every file
//! that pins one has its own range.

use super::*;
use crate::thread::ThreadExt;
use async_std::task::block_on;
use rcore_fs_ramfs::RamFS;

fn a_parent(pid: KoID) -> Arc<Process> {
    let proc = Process::create_with_fixed_id_ext(
        &ROOT_JOB,
        pid,
        "parent",
        LinuxProcess::new(RamFS::new(), 0),
    )
    .unwrap();
    Thread::create_linux(&proc).unwrap();
    proc
}

/// A child that has exited and whose zombie record has been taken back
/// again: the state a `wait*` is in when it reaches the child on the LIVE
/// table with `Status::Exited`, which is the only way to the claim and to
/// the two filters of the scan's live half. (`exit` runs the whole
/// termination callback here, so without this the child is a zombie by the
/// time the wait looks.)
fn exited_but_still_on_the_live_table(parent: &Arc<Process>, code: i64) -> Arc<Process> {
    let child = Process::fork_from(parent).unwrap();
    child.exit(code);
    parent.linux().forget_child(child.id());
    parent
        .linux()
        .inner
        .lock()
        .children
        .insert(child.id(), child.clone());
    child
}

/// `__WCLONE`'s signal: anything but `SIGCHLD` makes a child a clone child.
const SIGUSR1: u8 = LinuxSignal::SIGUSR1 as u8;

const STOPS_ONLY: WaitInterest = WaitInterest {
    exited: false,
    stopped: true,
    continued: false,
    children: WaitChildren::Sigchld,
    thread: None,
};

const CLONE_CHILDREN: WaitInterest = WaitInterest {
    exited: true,
    stopped: false,
    continued: false,
    children: WaitChildren::Clone,
    thread: None,
};

const EVERY_CHILD: WaitInterest = WaitInterest {
    exited: true,
    stopped: false,
    continued: false,
    children: WaitChildren::All,
    thread: None,
};

/// A wait for STOPS does not collect a death, even of the very pid it names.
/// `wait_task_zombie` without `WEXITED` reports nothing, so the zombie stays
/// for the `WEXITED` wait that comes later -- and a `waitid(WSTOPPED)` that
/// took it would consume a child's exit status nobody asked for and could
/// never be given again.
#[test]
fn a_wait_for_stops_does_not_take_the_zombie_of_the_pid_it_names() {
    let parent = a_parent(93_601);
    parent
        .linux()
        .record_child_exit(424_601, 5, ChildCpu::default(), 93_601);
    assert_eq!(
        block_on(wait_child_interest(
            &parent, 424_601, true, true, STOPS_ONLY
        ))
        .err(),
        Some(LxError::ECHILD),
        "it is not a child this wait can see at all"
    );
    assert_eq!(
        block_on(wait_child(&parent, 424_601, true, true)).map(|(status, _)| status),
        Ok(wait_status_exited(5)),
        "and the zombie was still there for the wait that takes deaths"
    );
}

/// Which children a wait may SEE is asked of the zombie too, by the signal
/// it died with. A plain `waitpid` is `SIGCHLD` children only: handed a
/// clone child's pid it answers `ECHILD`, which is what keeps a thread
/// library's children out of a program's own `wait` loop.
#[test]
fn a_plain_waitpid_does_not_see_a_clone_childs_zombie() {
    let parent = a_parent(93_602);
    parent
        .linux()
        .record_child_exit_with(424_602, 7, ChildCpu::default(), 93_602, SIGUSR1);
    assert_eq!(
        block_on(wait_child(&parent, 424_602, true, true)).err(),
        Some(LxError::ECHILD)
    );
    assert_eq!(
        block_on(wait_child_interest(
            &parent,
            424_602,
            true,
            true,
            CLONE_CHILDREN
        ))
        .map(|(status, _)| status),
        Ok(wait_status_exited(7)),
        "__WCLONE is the wait that may have it"
    );
}

/// And of a LIVE child, by the signal it is going to die with: a `waitpid`
/// on a clone child's pid is `ECHILD` before anything else is looked at.
#[test]
fn a_plain_waitpid_does_not_see_a_live_clone_child() {
    let parent = a_parent(93_603);
    let child = Process::fork_from(&parent).unwrap();
    child.linux().set_exit_signal(SIGUSR1);
    assert_eq!(
        block_on(wait_child(&parent, child.id(), true, true)).err(),
        Some(LxError::ECHILD)
    );
    assert_eq!(
        block_on(wait_child_interest(
            &parent,
            child.id(),
            true,
            true,
            CLONE_CHILDREN
        ))
        .err(),
        Some(LxError::EAGAIN),
        "__WALL/__WCLONE sees it, and it is still alive"
    );
}

/// `wait(-1)` over nothing but clone children is `ECHILD`, not a block: the
/// children are there, and none of them is a child of THIS wait. Told
/// otherwise, a program with a thread library's children and none of its own
/// waits for ever instead of being told it has nobody to wait for.
#[test]
fn a_plain_wait_over_clone_children_alone_is_echild() {
    let parent = a_parent(93_604);
    let live = Process::fork_from(&parent).unwrap();
    live.linux().set_exit_signal(SIGUSR1);
    parent
        .linux()
        .record_child_exit_with(424_604, 1, ChildCpu::default(), 93_604, SIGUSR1);
    assert_eq!(
        block_on(wait_child_any(&parent, true, true)).err(),
        Some(LxError::ECHILD),
        "neither the live one nor the zombie is a SIGCHLD child"
    );
    assert_eq!(
        block_on(wait_child_any_interest(
            &parent,
            true,
            true,
            EVERY_CHILD,
            None
        ))
        .map(|(pid, _, _)| pid),
        Ok(424_604),
        "__WALL has them both, and takes the zombie"
    );
}

/// The scan over all the children leaves a live clone child's exit alone for
/// the same reason, and takes it under `__WALL`.
#[test]
fn the_scan_over_every_child_skips_a_clone_childs_exit() {
    let parent = a_parent(93_605);
    let child = exited_but_still_on_the_live_table(&parent, 3);
    child.linux().set_exit_signal(SIGUSR1);
    let pid = child.id();
    assert!(
        scan_waitable_children(&parent, false, WaitInterest::EXITED_ONLY, None).is_none(),
        "a plain wait has nothing to collect"
    );
    let (found, status, _, _) = scan_waitable_children(&parent, false, EVERY_CHILD, None)
        .expect("__WALL finds it")
        .expect("and may collect it");
    assert_eq!((found, status), (pid, wait_status_exited(3)));
}

/// A group wait does not reach outside its group, live children included:
/// the pgid filter is what makes `waitpid(-pgid)` about one pipeline.
#[test]
fn a_group_wait_does_not_take_a_live_childs_exit_from_another_group() {
    let parent = a_parent(93_606);
    let child = exited_but_still_on_the_live_table(&parent, 6);
    let pid = child.id();
    child.linux().set_pgid_raw(pid);
    assert!(
        scan_waitable_children(&parent, false, WaitInterest::EXITED_ONLY, Some(93_606 + 11))
            .is_none(),
        "that group has no children of this parent"
    );
    let (found, _, _, _) =
        scan_waitable_children(&parent, false, WaitInterest::EXITED_ONLY, Some(pid))
            .expect("its own group has it")
            .expect("and may collect it");
    assert_eq!(found, pid);
}

/// `WNOWAIT` leaves the zombie where it is: the same wait answers the same
/// way again, and the child's CPU is not charged to the parent's
/// `RUSAGE_CHILDREN` for the peek. Charged on a peek, a program that looks
/// before it waits counts every child twice.
#[test]
fn a_peek_at_a_zombie_charges_nothing_and_leaves_it_for_the_reap() {
    let parent = a_parent(93_607);
    parent.linux().record_child_exit(
        424_607,
        0,
        ChildCpu {
            utime_ns: 5_000_000,
            stime_ns: 2_000_000,
            ..Default::default()
        },
        93_607,
    );
    let before = parent.linux().children_cpu_ns();
    assert!(block_on(wait_child(&parent, 424_607, true, false)).is_ok());
    assert_eq!(
        parent.linux().children_cpu_ns(),
        before,
        "a peek charges nothing"
    );
    assert!(
        block_on(wait_child(&parent, 424_607, true, false)).is_ok(),
        "and the zombie is still there"
    );
    assert!(block_on(wait_child(&parent, 424_607, true, true)).is_ok());
    assert_eq!(
        parent.linux().children_cpu_ns(),
        (before.0 + 5_000_000, before.1 + 2_000_000),
        "the reap charges it once"
    );
}

/// The same for the scan `wait(-1)` goes through.
#[test]
fn a_peek_over_every_child_charges_nothing() {
    let parent = a_parent(93_608);
    parent.linux().record_child_exit(
        424_608,
        0,
        ChildCpu {
            utime_ns: 9_000_000,
            stime_ns: 1_000_000,
            ..Default::default()
        },
        93_608,
    );
    let before = parent.linux().children_cpu_ns();
    assert!(scan_waitable_children(&parent, false, WaitInterest::EXITED_ONLY, None).is_some());
    assert_eq!(parent.linux().children_cpu_ns(), before);
    assert!(
        scan_waitable_children(&parent, true, WaitInterest::EXITED_ONLY, None).is_some(),
        "still there to be reaped"
    );
    assert_eq!(
        parent.linux().children_cpu_ns(),
        (before.0 + 9_000_000, before.1 + 1_000_000)
    );
}

/// A LIVE child that has exited is claimed once: the reaping wait that
/// reports it takes it out of the child table, and the next wait for that
/// pid is `ECHILD`. Without the claim the same death is reported to every
/// waiter that asks, so two threads in `waitpid` both "reap" one child and a
/// shell counts a job twice.
#[test]
fn a_dead_childs_exit_is_reported_to_one_reaping_wait_only() {
    let parent = a_parent(93_609);
    let child = exited_but_still_on_the_live_table(&parent, 8);
    let pid = child.id();
    assert!(parent.linux().has_child(pid), "it is on the live table");
    assert_eq!(
        block_on(wait_child(&parent, pid, true, true)).map(|(status, _)| status),
        Ok(wait_status_exited(8))
    );
    assert!(
        !parent.linux().has_child(pid),
        "the claim took it off the table"
    );
    assert_eq!(
        block_on(wait_child(&parent, pid, true, true)).err(),
        Some(LxError::ECHILD),
        "collected once"
    );
}

/// What `waitid` puts in `si_uid` is the child's REAL uid, read off the
/// child itself. A child part-way through a set-user-ID dance has two, and
/// the effective one is the wrong answer -- as is the 0 a lookup by pid
/// returned once the child had left its job.
#[test]
fn the_uid_a_wait_reports_is_the_childs_real_one() {
    let parent = a_parent(93_610);
    let child = Process::fork_from(&parent).unwrap();
    let pid = child.id();
    child.linux().set_reuid(4_610, 4_700).unwrap();
    child.exit(0);
    let (_, _, ruid) = block_on(wait_child_reporting(
        &parent,
        pid,
        true,
        true,
        WaitInterest::EXITED_ONLY,
    ))
    .expect("the child is collectable");
    assert_eq!(ruid, 4_610, "its real uid, not its effective one");
}
