//! Who a terminal's Ctrl-C actually reaches, and who may be filed under
//! which group number.
//!
//! [`send_signal_to_pgrp`] is the fan-out every terminal-generated signal
//! goes through, and the suite reached it only through groups whose number
//! was its leader's pid -- where "every live process whose EFFECTIVE pgid
//! matches" and "the process whose pid matches" pick the same members. So
//! the walk could be reduced to a single-process lookup, and the shell's
//! `ping` in a pipeline would never see the Ctrl-C that is the whole point
//! of the call. Its answer (`ESRCH` when the group has nobody) was not
//! measured either, and `fs/ctty.rs` sends SIGHUP on exactly that answer.
//!
//! The other half is the facts `set_process_pgid` reads off the live table
//! before [`setpgid_verdict`] judges them: the verdict's own rules have a
//! suite, but nothing said the fields were filled from the right processes.
//!
//! Fixed pids live in 93_90x here.

use super::*;
use crate::thread::ThreadExt;
use rcore_fs_ramfs::RamFS;

fn usr1() -> Sigset {
    let mut set = Sigset::empty();
    set.insert(LinuxSignal::SIGUSR1);
    set
}

/// A process whose only thread blocks SIGUSR1, so a signal that reaches it
/// stays pending on the process instead of ending it.
fn a_member(pid: KoID) -> Arc<Process> {
    let proc = Process::create_with_fixed_id_ext(
        &ROOT_JOB,
        pid,
        "pgrp",
        LinuxProcess::new(RamFS::new(), 0),
    )
    .unwrap();
    let thread = Thread::create_linux(&proc).unwrap();
    thread.lock_linux().set_signal_mask(usr1());
    proc
}

/// A session id written straight onto the record: there is no setter, and
/// `become_session_leader` would move the group as well.
fn put_in_session(proc: &Arc<Process>, sid: KoID) {
    proc.linux().inner.lock().sid = sid;
}

/// Likewise for "this is a child of mine".
fn adopt(parent: &Arc<Process>, child: &Arc<Process>) {
    parent
        .linux()
        .inner
        .lock()
        .children
        .insert(child.id(), child.clone());
}

fn took_usr1(proc: &Arc<Process>) -> bool {
    let lp = proc.linux();
    if lp.shared_pending().contains(LinuxSignal::SIGUSR1) {
        return true;
    }
    proc.threads()
        .iter()
        .any(|t| t.lock_linux().signals.contains(LinuxSignal::SIGUSR1))
}

/// The fan-out, and the reason the walk is a walk: the member of the
/// pipeline is not the process whose pid names the group. A lookup by pid
/// would signal the leader and leave `ping` running.
#[test]
fn a_group_signal_reaches_a_member_that_is_not_the_leader() {
    let leader = a_member(93_901);
    let member = a_member(93_902);
    member.linux().set_pgid_raw(leader.id());

    assert_eq!(
        send_signal_to_pgrp(leader.id() as usize, LinuxSignal::SIGUSR1),
        Ok(())
    );
    assert!(took_usr1(&member), "the group's member is signalled");
    assert!(took_usr1(&leader), "and so is the leader");
}

/// A process that left for a group of its own is no longer in the old one,
/// so the fan-out must not reach it.
#[test]
fn a_group_signal_leaves_a_process_of_another_group_alone() {
    let leader = a_member(93_903);
    let elsewhere = a_member(93_904);
    elsewhere.linux().set_pgid_raw(93_999);

    assert_eq!(
        send_signal_to_pgrp(leader.id() as usize, LinuxSignal::SIGUSR1),
        Ok(())
    );
    assert!(took_usr1(&leader));
    assert!(!took_usr1(&elsewhere), "another group is not signalled");
}

/// `ESRCH` when nobody is in the group: `fs/ctty.rs` hangs up a terminal on
/// this answer, and `orphan_group.rs` decides on it too.
#[test]
fn a_group_with_no_members_answers_no_such_process() {
    assert_eq!(
        send_signal_to_pgrp(93_905, LinuxSignal::SIGUSR1),
        Err(LxError::ESRCH),
        "a group number nobody claims has nobody to signal"
    );
}

/// And a group that HAS a member answers `Ok`, even though the walk's own
/// `send_signal_to_process` is what decides it: reporting success for a
/// group whose every send failed is the same lie the other way round.
#[test]
fn a_group_with_a_member_answers_ok() {
    let leader = a_member(93_906);
    assert_eq!(
        send_signal_to_pgrp(leader.id() as usize, LinuxSignal::SIGUSR1),
        Ok(())
    );
}

/// `setpgid` writes the NEW group onto the TARGET: writing the target's own
/// pid instead would make every call a no-op that still answered `Ok`.
#[test]
fn setpgid_files_the_target_under_the_group_it_was_given() {
    let shell = a_member(93_907);
    let child = a_member(93_908);
    adopt(&shell, &child);
    put_in_session(&child, shell.id());
    // A group of the shell's own session for the child to join: the shell
    // itself, whose effective pgid is its pid.
    assert_eq!(set_process_pgid(&shell, child.id(), shell.id()), Ok(()));
    assert_eq!(
        child.linux().pgid_raw(),
        shell.id(),
        "the child is in the shell's group, not in one of its own"
    );
    assert_eq!(effective_pgid(&child), shell.id());
}

/// The facts are read off the live table, and the one that says "this is my
/// child" has to come from the CALLER. Answering it with "yes" whenever the
/// caller cannot be resolved would let anybody group a stranger, which is
/// the rule `do_setpgid` is there for.
#[test]
fn setpgid_asks_the_caller_whether_the_target_is_its_child() {
    let caller = a_member(93_909);
    let stranger = a_member(93_910);
    // Not added as a child, and in a session of its own.
    assert_eq!(
        set_process_pgid(&caller, stranger.id(), caller.id()),
        Err(LxError::ESRCH),
        "a process that is neither the caller nor its child is ESRCH"
    );
    assert_eq!(stranger.linux().pgid_raw(), 0, "and nothing was written");
}

/// Joining an existing group requires the group to exist IN THE CALLER'S
/// SESSION. Dropping the session half lets a shell file its child under a
/// group that belongs to another terminal, and that terminal's Ctrl-C then
/// reaches it.
#[test]
fn an_existing_group_must_be_in_the_callers_own_session() {
    let shell = a_member(93_914);
    let child = a_member(93_915);
    adopt(&shell, &child);
    put_in_session(&child, shell.id());

    // A group that exists, but in a session of its own.
    let other_terminal = a_member(93_916);
    put_in_session(&other_terminal, other_terminal.id());

    assert_eq!(
        set_process_pgid(&shell, child.id(), other_terminal.id()),
        Err(LxError::EPERM),
        "another session's group is not this shell's to join"
    );
    assert_eq!(child.linux().pgid_raw(), 0);
}
