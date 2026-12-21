//! What a `fork` copies into the child, field by field.
//!
//! [`NewChild::new_child`] builds the child's `LinuxProcess` out of the
//! parent's one field at a time, and most of those fields had no test at
//! all: the mutation sweep could set the child's VT to 0, start it with
//! `exec_claimed` already taken, charge its tasks to the parent's EFFECTIVE
//! uid instead of its real one, give it the default ABI instead of the
//! parent's, drop the cached program number, swap the process group for the
//! session, or leave the first process of a new PID namespace unregistered
//! as that namespace's init -- and the whole suite stayed green.
//!
//! Each of those is a line of `new_child`, and each is a different way for a
//! child to come out subtly unlike its parent: a shell forked on VT 2 whose
//! child writes to VT 0, an `execve` in the child refused because something
//! else "already claims it", an `RLIMIT_NPROC` charged to the wrong user.
//!
//! Fixed pids live in 93_8xx here; they are a global table, so every file
//! that pins one has its own range.

use super::*;
use crate::thread::ThreadExt;
use rcore_fs_ramfs::RamFS;

fn a_parent(pid: KoID, vt: usize) -> Arc<Process> {
    let proc = Process::create_with_fixed_id_ext(
        &ROOT_JOB,
        pid,
        "parent",
        LinuxProcess::new(RamFS::new(), vt),
    )
    .unwrap();
    Thread::create_linux(&proc).unwrap();
    proc
}

/// The terminal is the parent's, not VT 0: a shell forked on VT 2 whose
/// child wrote to VT 0 would put its output on somebody else's screen.
#[test]
fn a_child_is_born_on_its_parents_terminal() {
    let parent = a_parent(93_801, 3);
    let child = Process::fork_from(&parent).unwrap();
    assert_eq!(child.linux().vt(), 3);
    assert_ne!(child.linux().vt(), 0, "not the default terminal");
}

/// The group and the session are two fields and the child inherits both. A
/// parent whose two differ is what tells them apart: with the same number in
/// each, handing the session over as the group reads as correct.
#[test]
fn a_child_inherits_the_group_and_the_session_apart() {
    let parent = a_parent(93_802, 0);
    parent.linux().become_session_leader(93_802);
    parent.linux().set_pgid_raw(93_802 + 40);
    let child = Process::fork_from(&parent).unwrap();
    assert_eq!(child.linux().pgid_raw(), 93_802 + 40, "the group");
    assert_eq!(child.linux().sid_raw(), 93_802, "and the session");
}

/// An unset group or session resolves to the PARENT's own pid before it is
/// handed over, so the child's value is concrete: this is what makes a
/// Ctrl-C reach a child the shell started without job control.
#[test]
fn an_unset_group_is_resolved_to_the_parents_pid_for_the_child() {
    let parent = a_parent(93_803, 0);
    assert_eq!(
        parent.linux().pgid_raw(),
        0,
        "the parent never called setpgid"
    );
    let child = Process::fork_from(&parent).unwrap();
    assert_eq!(child.linux().pgid_raw(), 93_803);
    assert_eq!(child.linux().sid_raw(), 93_803);
}

/// The child starts with nobody holding its `execve` claim. Born with it
/// taken, the child's first `execve` believes another thread is already
/// killing it and kills nobody.
#[test]
fn a_child_starts_with_its_exec_claim_free() {
    let parent = a_parent(93_804, 0);
    assert!(parent.linux().claim_exec(), "the parent takes it");
    let child = Process::fork_from(&parent).unwrap();
    assert!(
        child.linux().claim_exec(),
        "and the child's is its own, free"
    );
}

/// Its tasks are charged to the parent's REAL uid, which is the uid
/// `RLIMIT_NPROC` is counted against. A parent part-way through a
/// set-user-ID dance has two, and the effective one is the wrong answer.
#[test]
fn a_childs_tasks_are_charged_to_the_real_uid_and_not_the_effective_one() {
    let parent = a_parent(93_805, 0);
    parent.linux().set_reuid(4_805, 4_900).unwrap();
    let (ruid, euid) = {
        let creds = parent.linux().credentials();
        (creds.ruid, creds.euid)
    };
    assert_eq!((ruid, euid), (4_805, 4_900), "the two are apart");
    let child = Process::fork_from(&parent).unwrap();
    assert_eq!(child.linux().user_tasks().charged().0, 4_805);
}

/// The ABI is the parent's: the child runs the parent's program until it
/// execs another, and a 32-bit parent's child enters through `int $0x80`
/// with four-byte words like its parent.
#[test]
fn a_child_speaks_its_parents_abi() {
    let parent = a_parent(93_806, 0);
    parent.linux().set_abi(Abi::Linux32);
    let child = Process::fork_from(&parent).unwrap();
    assert_eq!(child.linux().abi(), Abi::Linux32);
    assert_ne!(child.linux().abi(), Abi::default(), "not the default one");
}

/// And so is the cached program number, for the same reason.
#[test]
fn a_child_carries_its_parents_cached_program() {
    let parent = a_parent(93_807, 0);
    parent.set_cache_prog(37);
    let child = Process::fork_from(&parent).unwrap();
    assert_eq!(child.cache_prog(), 37);
}

/// A `vfork` child shares its parent's memory and a `fork` child does not.
/// `fork_into(parent, vfork, ..)` is the one place that turns that flag into
/// the two [`ChildMemory`] arms, and reading it backwards is a `fork` that
/// hands the parent's address space to the child.
#[test]
fn the_vfork_flag_decides_whether_the_memory_is_shared() {
    let parent = a_parent(93_808, 0);
    let forked = Process::fork_into(&parent, false, None).unwrap();
    assert!(
        !forked.shares_address_space(),
        "a fork child has a copy of its own"
    );
    let vforked = Process::fork_into(&parent, true, None).unwrap();
    assert!(
        vforked.shares_address_space(),
        "a vfork child runs in its parent's"
    );
}

/// The first process of a new PID namespace is that namespace's init, and
/// `attach` is told so. Without it the namespace has no init: nothing there
/// can die of its death and a later fork into it is not refused.
#[test]
fn the_first_process_of_a_new_pid_namespace_is_its_init() {
    let parent = a_parent(93_809, 0);
    let container =
        PidNamespace::new_child(&PidNamespace::initial(), parent.linux().user_ns()).unwrap();
    assert_eq!(container.init(), None, "nobody in it yet");
    let child = Process::fork_into(&parent, false, Some(container.clone())).unwrap();
    assert_eq!(container.init(), Some(child.id()));
}

/// "Alone in its address space" is EXACTLY one thread, the one doing the
/// fork. A process with no thread at all is not alone in the sense this
/// asks about -- there is no forking thread to be alone -- and answering yes
/// would widen the write-protect window of a fork nobody is running.
#[test]
fn a_process_with_no_thread_is_not_alone_in_its_address_space() {
    let proc = Process::create_with_fixed_id_ext(
        &ROOT_JOB,
        93_810,
        "threadless",
        LinuxProcess::new(RamFS::new(), 0),
    )
    .unwrap();
    assert_eq!(proc.thread_count(), 0);
    assert!(!alone_in_its_address_space(&proc));
    Thread::create_linux(&proc).unwrap();
    assert!(
        alone_in_its_address_space(&proc),
        "with its one thread it is"
    );
}
