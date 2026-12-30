//! The two pure halves of `clone`'s refusals: which namespace flags were
//! asked for, and whether a sharing flag came without `CLONE_THREAD`.
//!
//! Moved out of `task.rs` whole, with nothing added or removed: the file
//! was at 3978 of the 4000 the size ratchet allows, and this is the fix
//! the ratchet prescribes.

use super::*;

/// Every namespace flag is granted, each with the bit Linux gives it:
/// the network one too, now that a network namespace is one of its own
/// (`linux_object::net::netns`).
///
/// The bit numbers are the contract: `bwrap` asks for `CLONE_NEWPID` by
/// value, and what it does with the answer is decided by which answer it
/// gets.
#[test]
fn every_namespace_flag_is_granted_with_its_linux_value() {
    for (bit, flag) in [
        (1 << 17, CloneFlags::NEWNS),
        (1 << 28, CloneFlags::NEWUSER),
        (1 << 29, CloneFlags::NEWPID),
        (1 << 26, CloneFlags::NEWUTS),
        (1 << 27, CloneFlags::NEWIPC),
        (1 << 25, CloneFlags::NEWCGROUP),
        (1 << 30, CloneFlags::NEWNET),
    ] {
        let ns = CloneFlags::from_bits_truncate(bit);
        assert_eq!(ns, flag);
        assert!(
            clone_namespaces_refused(ns).is_empty(),
            "{:?} is refused",
            flag
        );
    }
}

/// No namespace flag is left in the refused mask.
#[test]
fn the_namespace_mask_is_empty() {
    assert!(UNSUPPORTED_CLONE_NS.is_empty());
}

/// A `clone` that asks for no namespace is left alone.
///
/// Which is nearly every `clone` there is: a plain `fork`, a
/// `pthread_create`, a `vfork`. The refusal has to be the exception.
#[test]
fn the_ordinary_clones_ask_for_no_namespace() {
    assert!(clone_namespaces_refused(CloneFlags::empty()).is_empty());
    // What glibc's `pthread_create` passes.
    let pthread = CloneFlags::VM
        | CloneFlags::FS
        | CloneFlags::FILES
        | CloneFlags::SIGHAND
        | CloneFlags::THREAD
        | CloneFlags::SYSVSEM
        | CloneFlags::SETTLS
        | CloneFlags::PARENT_SETTID
        | CloneFlags::CHILD_CLEARTID;
    assert!(clone_namespaces_refused(pthread).is_empty());
    assert!(!clone_shares_without_thread(pthread));
    // And a `vfork`.
    let vfork = CloneFlags::VM | CloneFlags::VFORK;
    assert!(clone_namespaces_refused(vfork).is_empty());
    assert!(!clone_shares_without_thread(vfork));
}

/// Nothing asked for comes back refused.
#[test]
fn the_refusal_names_nothing_that_was_asked_for() {
    let asked = CloneFlags::NEWUTS | CloneFlags::NEWNET | CloneFlags::VM | CloneFlags::VFORK;
    assert!(clone_namespaces_refused(asked).is_empty());
}

/// Sharing the `SEM_UNDO` list is only implemented together with
/// `CLONE_THREAD`.
///
/// Accepting it as a plain fork answered success and then did a fork: a
/// child's `semop(.., SEM_UNDO)` was undone when the child exited, where
/// Linux keeps it until the last of the two does.
#[test]
fn sharing_the_undo_list_without_clone_thread_is_refused() {
    let f = CloneFlags::from_bits_truncate(1 << 18);
    assert_eq!(
        f,
        CloneFlags::SYSVSEM,
        "CLONE_SYSVSEM is not the bit this kernel names"
    );
    assert!(clone_shares_without_thread(f));
    assert!(!clone_shares_without_thread(f | CloneFlags::THREAD));
    assert_eq!(UNSUPPORTED_CLONE_SHARE, CloneFlags::SYSVSEM);
}

/// The memory, the descriptor table, the filesystem information and the
/// signal handlers are shared by a process too, as gVisor's
/// `CloneAndExit` and stress-ng's `vm-rw` ask: `CLONE_VM` on its own
/// included, which is neither a thread nor a `vfork`.
#[test]
fn the_rest_is_shared_without_clone_thread() {
    for (bits, name) in [
        (1 << 8, "CLONE_VM"),
        (1 << 9, "CLONE_FS"),
        (1 << 10, "CLONE_FILES"),
        (1 << 11, "CLONE_SIGHAND"),
    ] {
        let f = CloneFlags::from_bits_truncate(bits);
        assert_eq!(f.bits(), bits, "{} is not the bit this kernel names", name);
        assert!(!clone_shares_without_thread(f), "{} is implemented", name);
    }
    assert!(!clone_shares_without_thread(
        CloneFlags::VM | CloneFlags::VFORK
    ));
    assert!(!clone_shares_without_thread(CloneFlags::VFORK));
    assert!(!clone_shares_without_thread(CloneFlags::empty()));
    assert!(!clone_shares_without_thread(CloneFlags::THREAD));
}

/// The namespace decision and the sharing one are separate.
#[test]
fn a_thread_asking_for_a_namespace_is_not_a_share_refusal() {
    let f = CloneFlags::THREAD | CloneFlags::VM | CloneFlags::NEWNET;
    assert!(clone_namespaces_refused(f).is_empty());
    assert!(!clone_shares_without_thread(f));
}

/// `CLONE_PARENT` is a fork of its own now (see `ChildOf`), from anybody
/// but init, which has no parent to give the child to.
#[test]
fn clone_parent_is_a_fork_and_init_cannot_ask_for_it() {
    let parent = CloneFlags::from_bits_truncate(1 << 15);
    assert_eq!(parent, CloneFlags::PARENT);
    assert!(!clone_shares_without_thread(parent));
    assert!(clone_parent_refused(parent, 1), "init made a sibling");
    assert!(!clone_parent_refused(parent, 2));
    assert!(
        !clone_parent_refused(CloneFlags::empty(), 1),
        "init cannot fork"
    );
    assert!(!clone_parent_refused(CloneFlags::VFORK | CloneFlags::VM, 1));
}
