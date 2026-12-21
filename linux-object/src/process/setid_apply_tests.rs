//! The `set*id` calls themselves: which of a process's six ids each one
//! writes, and what else moves with them.
//!
//! The RULES (`setid_allowed`, `set_real_allowed`, `set_any_allowed`,
//! `setreid_updates_saved`, `setfsid_allowed`) all had tests and every one
//! of them is pinned. What nothing measured is the six methods that APPLY
//! them: which rule each one asks, which slots it writes, and the three
//! things that happen alongside -- the real uid's place in its user's task
//! count, the `sugid` taint, and the dumpability and parent-death signal a
//! privilege change throws away.
//!
//! A mutation run could make `setuid` leave the saved id behind, make
//! `setreuid` ask the three-id rule for its REAL argument (which launders
//! the saved id into the real slot, the thing that rule exists to stop),
//! have `setfsuid` ask for `CAP_SETGID`, or have `setfsgid` leave the
//! process untainted -- all with the whole crate green.

use super::dup_fd_tests::a_process;
use super::*;

/// The process these start from: root, with every capability, so each test
/// drops to exactly the ids it means to test from.
fn as_root() -> LinuxProcess {
    a_process()
}

/// A process acting as `uid` with `saved` kept in its saved slot, and no
/// capabilities left (dropping from root takes them).
fn as_user(uid: u32, saved: u32) -> LinuxProcess {
    let proc = as_root();
    // The gids first: dropping the uids from root takes the capabilities
    // with them, and an unprivileged process may not name `saved`.
    proc.set_resgid(uid, uid, saved).unwrap();
    proc.set_resuid(uid, uid, saved).unwrap();
    proc
}

fn uids(proc: &LinuxProcess) -> (u32, u32, u32) {
    let c = proc.credentials();
    (c.ruid, c.euid, c.suid)
}

fn gids(proc: &LinuxProcess) -> (u32, u32, u32) {
    let c = proc.credentials();
    (c.rgid, c.egid, c.sgid)
}

/// A privileged `setuid` writes ALL THREE uids: that is what makes it a
/// one-way door. Leaving the saved id behind lets the program come back to
/// the id it was supposed to have given up for good -- the whole reason
/// `login` and `su` call `setuid` and not `seteuid`.
#[test]
fn a_privileged_setuid_writes_every_uid() {
    let proc = as_root();
    proc.set_uid(1000).unwrap();
    assert_eq!(uids(&proc), (1000, 1000, 1000));
}

/// And it moves the process's place in its USER's task count with it:
/// `RLIMIT_NPROC` is counted per real uid, so a process that changed user
/// and kept counting against the old one is a hole in both users' budgets.
#[test]
fn a_privileged_setuid_moves_the_task_to_the_new_user() {
    let proc = as_root();
    assert_eq!(proc.user_tasks().charged().0, 0, "root's");
    proc.set_uid(1000).unwrap();
    assert_eq!(proc.user_tasks().charged().0, 1000);
}

/// The same for `setreuid`, which is the other call that can move the real
/// uid.
#[test]
fn a_setreuid_that_moves_the_real_uid_moves_the_task_with_it() {
    let proc = as_root();
    proc.set_reuid(1000, NO_ID).unwrap();
    assert_eq!(uids(&proc).0, 1000);
    assert_eq!(proc.user_tasks().charged().0, 1000);
}

/// An unprivileged `setuid` may name the real or the SAVED id, and writes
/// the effective one alone. The effective id is not in the set: with
/// (r=1000, e=1000, s=3000), `setuid(2000)` is `EPERM` on Linux, and
/// `setuid(3000)` is the set-user-ID program going back to its own id.
#[test]
fn an_unprivileged_setuid_draws_from_the_real_and_the_saved_id() {
    let proc = as_user(1000, 3000);
    assert_eq!(proc.set_uid(2000), Err(LxError::EPERM), "a stranger's id");
    proc.set_uid(3000).expect("the saved id is its own");
    assert_eq!(
        uids(&proc),
        (1000, 3000, 3000),
        "the effective id alone moves"
    );
}

/// The group half, which is the same rule with `CAP_SETGID` in front of it.
#[test]
fn an_unprivileged_setgid_draws_from_the_real_and_the_saved_gid() {
    let proc = as_user(1000, 3000);
    assert_eq!(proc.set_gid(2000), Err(LxError::EPERM));
    proc.set_gid(3000).expect("the saved gid is its own");
    assert_eq!(gids(&proc), (1000, 3000, 3000));
}

/// A privileged `setgid` writes all three gids, the saved one included.
#[test]
fn a_privileged_setgid_writes_every_gid() {
    let proc = as_root();
    proc.set_gid(100).unwrap();
    assert_eq!(gids(&proc), (100, 100, 100));
}

/// `setreuid`'s REAL argument may be the old real or effective id and never
/// the saved one; its EFFECTIVE argument may be any of the three. This is
/// the narrowest rule in the family and the one that keeps a saved id from
/// being laundered into the real slot, where every later rule accepts it.
#[test]
fn the_two_arguments_of_setreuid_ask_two_different_rules() {
    let daemon = as_user(1000, 0);
    assert_eq!(
        daemon.set_reuid(0, NO_ID),
        Err(LxError::EPERM),
        "the saved id may not become the real one"
    );
    assert_eq!(uids(&daemon), (1000, 1000, 0), "and nothing moved");
    daemon
        .set_reuid(NO_ID, 0)
        .expect("as the effective id it is allowed");
    assert_eq!(uids(&daemon).1, 0);
}

/// The group half of the same pair.
#[test]
fn the_two_arguments_of_setregid_ask_two_different_rules() {
    let daemon = as_user(1000, 0);
    assert_eq!(daemon.set_regid(0, NO_ID), Err(LxError::EPERM));
    daemon
        .set_regid(NO_ID, 0)
        .expect("as the effective gid it is allowed");
    assert_eq!(gids(&daemon).1, 0);
}

/// `setreuid(-1, -1)` asks for nothing and leaves the saved id alone, root
/// or not: a daemon keeps an id in that slot deliberately, in order to come
/// back to it, and a call that asks for nothing must not throw it away.
#[test]
fn a_setreuid_that_asks_for_nothing_keeps_the_saved_id() {
    let proc = as_root();
    proc.set_resuid(1000, 2000, 3000).unwrap();
    proc.set_reuid(NO_ID, NO_ID).unwrap();
    assert_eq!(uids(&proc), (1000, 2000, 3000), "nothing moved");
    // And a call that DOES ask for something rewrites the saved id to the
    // effective one, which is why the call that asks for nothing must not:
    // `setreuid(2000, -1)` names the effective id as the new real one.
    proc.set_reuid(2000, NO_ID).unwrap();
    assert_eq!(
        uids(&proc),
        (2000, 2000, 2000),
        "the saved id followed the effective one"
    );
}

/// And the group half.
#[test]
fn a_setregid_that_asks_for_nothing_keeps_the_saved_gid() {
    let proc = as_root();
    proc.set_resgid(1000, 2000, 3000).unwrap();
    proc.set_regid(NO_ID, NO_ID).unwrap();
    assert_eq!(gids(&proc), (1000, 2000, 3000));
}

/// `setresuid` checks EVERY argument it was given, the real one included:
/// a check that skipped it would let an unprivileged process put a
/// stranger's id in its real slot, which is the one `RLIMIT_NPROC`, every
/// signal rule and `/proc` ownership go by.
#[test]
fn setresuid_checks_its_real_argument_too() {
    let proc = as_user(1000, 3000);
    assert_eq!(
        proc.set_resuid(2000, NO_ID, NO_ID),
        Err(LxError::EPERM),
        "a stranger's id in the real slot"
    );
    assert_eq!(uids(&proc), (1000, 1000, 3000), "and nothing moved");
    proc.set_resuid(3000, NO_ID, NO_ID)
        .expect("its own saved id may go anywhere");
}

/// The group half.
#[test]
fn setresgid_checks_its_real_argument_too() {
    let proc = as_user(1000, 3000);
    assert_eq!(proc.set_resgid(2000, NO_ID, NO_ID), Err(LxError::EPERM));
    proc.set_resgid(3000, NO_ID, NO_ID).unwrap();
}

/// `setfsuid` is gated by `CAP_SETUID` and `setfsgid` by `CAP_SETGID`: the
/// sets are kept apart, and a process may hold one and not the other.
#[test]
fn the_filesystem_ids_are_gated_by_their_own_capability() {
    let proc = as_root();
    proc.set_resuid(1000, 1000, 1000).unwrap();
    // No capabilities left, and 4242 is none of its ids.
    assert_eq!(proc.set_fsuid(4242), 1000, "it answers with the old one");
    assert_eq!(
        proc.credentials().fsuid,
        1000,
        "and nothing moved: it is not allowed"
    );
    // With `CAP_SETGID` alone it is still not allowed -- that is the
    // capability of the OTHER half.
    proc.change_capabilities(|caps| {
        caps.permitted = 1 << CAP_SETGID;
        caps.effective = 1 << CAP_SETGID;
        Ok(())
    })
    .unwrap();
    assert_eq!(proc.set_fsuid(4242), 1000);
    assert_eq!(proc.credentials().fsuid, 1000, "still not allowed");
    proc.change_capabilities(|caps| {
        caps.permitted = 1 << CAP_SETUID;
        caps.effective = 1 << CAP_SETUID;
        Ok(())
    })
    .unwrap();
    assert_eq!(proc.set_fsuid(4242), 1000);
    assert_eq!(proc.credentials().fsuid, 4242, "and now it is");
}

/// Moving a filesystem id taints the process the way every other `set*id`
/// does: it is not dumpable any more and its parent-death signal is gone.
/// `commit_creds()` makes no exception for the pair that moved on its own,
/// and the taint is what keeps another process of the same user out of a
/// `/proc/<pid>/` whose privileges have just changed.
#[test]
fn moving_a_filesystem_id_taints_the_process() {
    for group in [false, true] {
        let proc = as_root();
        proc.set_resgid(1000, 1000, 3000).unwrap();
        proc.set_resuid(1000, 1000, 3000).unwrap();
        proc.set_pdeathsig(LinuxSignal::SIGTERM as u8);
        proc.set_dumpable(SUID_DUMP_USER);
        assert_eq!(proc.dumpable(), SUID_DUMP_USER, "an ordinary process");
        let moved = if group {
            proc.set_fsgid(3000);
            proc.credentials().fsgid
        } else {
            proc.set_fsuid(3000);
            proc.credentials().fsuid
        };
        assert_eq!(moved, 3000, "the saved id is one it may act as");
        assert!(proc.is_sugid(), "tainted");
        assert_eq!(proc.dumpable(), SUID_DUMP_DISABLE, "and not dumpable");
        assert_eq!(proc.pdeathsig(), 0, "and its parent-death signal is gone");
    }
}

/// A `setfsuid`/`setfsgid` that asks for the id ALREADY in force changes
/// nothing, and Linux says so by not building new credentials at all: the
/// process is not tainted and keeps its parent-death signal. `setfsuid(-1)`
/// is the pure query the man page tells a program to make, and the call
/// with the id it already has is the same thing written another way.
#[test]
fn a_filesystem_id_already_in_force_taints_nothing() {
    for group in [false, true] {
        let proc = as_root();
        proc.set_pdeathsig(LinuxSignal::SIGTERM as u8);
        let answer = if group {
            proc.set_fsgid(proc.credentials().fsgid)
        } else {
            proc.set_fsuid(proc.credentials().fsuid)
        };
        assert_eq!(answer, 0, "it answers with the id in force");
        assert!(!proc.is_sugid(), "nothing changed, so nothing is tainted");
        assert_eq!(
            proc.pdeathsig(),
            LinuxSignal::SIGTERM as u8,
            "and the parent-death signal is still there"
        );
    }
}

/// `setgroups` taints the process without comparing the lists first, as
/// `kern_setgroups()` does: a process that hands in the list it already has
/// has still asked to change its identity.
#[test]
fn setting_the_group_list_taints_the_process() {
    let proc = as_root();
    assert!(!proc.is_sugid());
    proc.set_groups(alloc::vec![100, 200]);
    assert!(proc.is_sugid());
    assert_eq!(proc.groups(), alloc::vec![100, 200]);
}
