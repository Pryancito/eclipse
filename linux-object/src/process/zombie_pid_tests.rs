//! A dead child wears its pid until it is reaped, as in Linux: the pid
//! goes back to the pool when the `Process` object drops, so the zombie
//! record has to keep that object.
//!
//! Without it the pid was free the moment the death was recorded, and the
//! next fork could be handed it while the zombie still waited: a
//! `waitpid` for the new child collected the old one's status, and the
//! new child's own death went unseen. `signal-probe`'s `orphan` section
//! saw it as an orphan that was "already dead" right after its birth.

extern crate std;

use super::*;
use async_std::task::block_on;
use core::time::Duration;
use rcore_fs_ramfs::RamFS;

/// Whether the process object has been let go, giving the rest of the suite
/// a moment to drop its own hold on it.
///
/// `weak.upgrade().is_none()` is the pid being back in the pool, and asking
/// it **this instant** is a claim about the whole crate rather than about
/// this test. Every test here creates its processes in `ROOT_JOB`, and a
/// census of that tree clones an `Arc` for every live process in it
/// (`Job::processes`), so a test walking it holds this test's dying child
/// for as long as its own walk takes. At 16 threads that was one red run in
/// twenty, blaming an autoreap that had happened.
///
/// A hold that is somebody else's walk goes away; a hold that is the
/// parent's own `children` entry never does, which is what this has to
/// fail on. The bound is what tells them apart.
///
/// **Every "the pid went back" assertion in this file goes through here.**
/// Three of them used to ask `upgrade().is_none()` outright, and that is the
/// same claim about the whole crate that this function exists to avoid
/// making: `a_zombie_keeps_its_pid_until_it_is_waited_for` was the one that
/// failed, at FOUR threads and about one run in three, saying "a reaped child
/// is never let go" about a reap that had happened microseconds earlier and
/// whose `Arc` a neighbour's census of `ROOT_JOB` was still holding.
///
/// The `is_some()` assertions are left asking outright on purpose: a stray
/// `Arc` from somebody else's walk can only make `upgrade` succeed, which is
/// what they want to see, so they cannot be fooled by one.
fn let_go(weak: &Weak<Process>) -> bool {
    for round in 0..600 {
        if weak.upgrade().is_none() {
            return true;
        }
        // A walk of the job tree is microseconds, so the first rounds are a
        // yield and cost nothing in the ordinary case; the rest are a
        // millisecond each, which puts a floor of half a second under a real
        // failure instead of spinning a core until the harness gives up.
        if round < 100 {
            std::thread::yield_now();
        } else {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    false
}

/// A parent and the pid of a child that died and has not been waited for,
/// with a weak pointer to the child object: as long as it upgrades, the pid
/// is still worn.
fn a_parent_with_a_zombie(pid: KoID) -> (Arc<Process>, KoID, Weak<Process>) {
    let parent = Process::create_linux(&ROOT_JOB, RamFS::new(), 0, None, pid).unwrap();
    let child = Process::fork_from(&parent).unwrap();
    let (id, weak) = (child.id(), Arc::downgrade(&child));
    child.exit(0);
    drop(child);
    (parent, id, weak)
}

#[test]
fn a_zombie_keeps_its_pid_until_it_is_waited_for() {
    let (parent, pid, child) = a_parent_with_a_zombie(45_111);

    assert!(
        child.upgrade().is_some(),
        "the pid of a zombie nobody waited for went back to the pool"
    );
    assert_eq!(
        block_on(wait_child(&parent, pid, true, true)).map(|(status, _)| status),
        Ok(wait_status_exited(0))
    );
    assert!(let_go(&child), "a reaped child is never let go");
}

#[test]
fn so_does_one_a_wait_for_any_child_reaps() {
    let (parent, pid, child) = a_parent_with_a_zombie(45_112);

    assert!(child.upgrade().is_some());
    assert_eq!(
        block_on(wait_child_any(&parent, true, true)).map(|(id, status, _)| (id, status)),
        Ok((pid, wait_status_exited(0)))
    );
    assert!(let_go(&child), "a reaped child is never let go");
}

/// `waitid(WNOWAIT)` looks without reaping: the pid stays worn.
#[test]
fn and_a_look_that_does_not_reap_leaves_it_worn() {
    let (parent, pid, child) = a_parent_with_a_zombie(45_113);

    assert!(block_on(wait_child(&parent, pid, true, false)).is_ok());
    assert!(child.upgrade().is_some(), "WNOWAIT let the zombie's pid go");
}

/// A parent that dies with a zombie hands it to the adopter, pid and all.
#[test]
fn an_adopted_zombie_still_wears_it() {
    let reaper = Process::create_linux(&ROOT_JOB, RamFS::new(), 0, None, 45_114).unwrap();
    reaper.linux().set_child_subreaper(true);
    let parent = Process::fork_from(&reaper).unwrap();
    let child = Process::fork_from(&parent).unwrap();
    let (pid, weak) = (child.id(), Arc::downgrade(&child));
    child.exit(0);
    drop(child);
    parent.exit(0);

    assert!(
        weak.upgrade().is_some(),
        "the adoption let the zombie's pid go"
    );
    assert_eq!(
        block_on(wait_child(&reaper, pid, true, true)).map(|(status, _)| status),
        Ok(wait_status_exited(0))
    );
    assert!(
        let_go(&weak),
        "the adopted zombie kept its pid after the reap"
    );
}

/// And a child nobody will wait for is no zombie at all: with SIGCHLD
/// ignored its pid goes back the moment it dies.
#[test]
fn a_child_nobody_will_wait_for_lets_it_go_at_death() {
    let parent = Process::create_linux(&ROOT_JOB, RamFS::new(), 0, None, 45_115).unwrap();
    parent.linux().set_signal_action(
        LinuxSignal::SIGCHLD,
        crate::signal::SignalAction {
            handler: crate::signal::SIG_IGN,
            flags: crate::signal::SignalActionFlags::empty(),
            restorer: 0,
            mask: Sigset::default(),
        },
    );
    let child = Process::fork_from(&parent).unwrap();
    let pid = child.id();
    let weak = Arc::downgrade(&child);
    child.exit(0);
    drop(child);

    // The autoreap itself, asked of the parent's own record, which nothing
    // else in the suite can answer for: with SIGCHLD ignored the death was
    // never written down as a zombie, so there is nothing left to wait for.
    assert_eq!(
        block_on(wait_child(&parent, pid, true, true)).map(|(status, _)| status),
        Err(LxError::ECHILD),
        "an autoreaped child is still waitable"
    );
    assert!(let_go(&weak), "an autoreaped child kept its pid");
}

/// `release_task()` frees the pid even while something keeps the dead
/// task: a pidfd, an open `/proc/<pid>`. Only the number goes back; the
/// object stays for whoever holds it, and says it has been reaped.
#[test]
fn a_reaped_child_gives_its_pid_back_while_a_holder_keeps_the_object() {
    use zircon_object::object::pid_numbers;
    let parent = Process::create_linux(&ROOT_JOB, RamFS::new(), 0, None, 45_121).unwrap();
    let child = Process::fork_from(&parent).unwrap();
    let pid = child.id();
    child.exit(0);
    assert!(pid_numbers::is_held(pid), "a zombie wears its pid");
    assert_eq!(
        block_on(wait_child(&parent, pid, true, true)).map(|(status, _)| status),
        Ok(wait_status_exited(0))
    );
    // `child` is still held here, as a pidfd would hold it.
    assert!(child.linux().is_reaped());
    assert!(
        !pid_numbers::is_held(pid),
        "the number of a reaped child stayed with the object that kept it"
    );
    drop(child);
    assert!(!pid_numbers::is_held(pid));
}

/// The leader of a process group is reaped while a member is still in its
/// group: the number stays the group's (`free_pid` waits for the last task
/// attached to it as `PIDTYPE_PGID`), so a new process never leads it.
#[test]
fn a_reaped_group_leader_leaves_its_number_to_its_group() {
    use zircon_object::object::pid_numbers;
    let top = Process::create_linux(&ROOT_JOB, RamFS::new(), 0, None, 45_122).unwrap();
    let leader = Process::fork_from(&top).unwrap();
    let pgid = leader.id();
    leader.linux().set_pgid_raw(pgid);
    let member = Process::fork_from(&leader).unwrap();
    assert_eq!(member.linux().pgid_raw(), pgid);
    leader.exit(0);
    assert_eq!(
        block_on(wait_child(&top, pgid, true, true)).map(|(status, _)| status),
        Ok(wait_status_exited(0))
    );
    assert!(
        pid_numbers::is_held(pgid),
        "a live group's number went back to the pool with its leader"
    );
    member.exit(0);
    // Whoever adopted it reaps it: that is the last hold on the number.
    exit_handover::released(Some(member.clone()));
    assert!(!pid_numbers::is_held(pgid));
    top.exit(0);
}
