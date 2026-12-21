//! What a process is born with when nothing has happened to it yet: the
//! credentials of [`Credentials::default`], the root inode
//! [`ProcessExt::create_linux`] was given, and the exit hooks the layers
//! above register.
//!
//! These are read by everything and written once, which is why nothing
//! measured them: the default umask reaches every file a process creates,
//! the default supplementary group reaches every group permission check,
//! and a `create_linux` that ignored its `shared_root` argument would mount
//! a fresh filesystem per VT shell -- the very thing that argument exists to
//! avoid.
//!
//! Fixed pids live in 93_8xx (see `fork_child_fields_tests`); this file uses
//! 93_82x.

use super::*;
use rcore_fs_ramfs::RamFS;

/// `0o022`: the mode a new file comes out with is the mode asked for minus
/// the umask, so this one number decides whether every file a fresh process
/// creates is group- and world-WRITABLE (`0o222` would take the write bits
/// instead of leaving them).
#[test]
fn a_fresh_process_masks_the_group_and_other_write_bits() {
    let creds = Credentials::default();
    assert_eq!(creds.umask, 0o022);
    // What it means, through the one function that applies it.
    let proc = LinuxProcess::new(RamFS::new(), 0);
    assert_eq!(proc.apply_umask(0o666), 0o644);
    assert_eq!(proc.apply_umask(0o777), 0o755);
}

/// Root's supplementary list is `[0]`, not empty: `in_group_p()` asks the
/// list as well as the acting gid, and an empty list is a different answer
/// for every group check that goes through it.
#[test]
fn a_fresh_process_is_in_group_zero() {
    let creds = Credentials::default();
    assert_eq!(creds.groups, alloc::vec![0]);
}

/// A process given an already-built root reuses THAT inode, and does not
/// build one of its own. The extra per-VT shells are spawned this way so
/// they do not re-scan disks or re-mount; a `create_linux` that built a new
/// root would give each of them a filesystem of its own, with the same
/// contents at boot and divergent contents from the first write.
#[test]
fn a_process_made_with_a_shared_root_keeps_that_very_inode() {
    let first = Process::create_linux(&ROOT_JOB, RamFS::new(), 0, None, 93_821).unwrap();
    let root = first.linux().root_inode();
    let second =
        Process::create_linux(&ROOT_JOB, RamFS::new(), 0, Some(root.clone()), 93_822).unwrap();
    assert!(
        Arc::ptr_eq(&second.linux().root_inode(), &root),
        "the shared root is the one it was given"
    );
    let third = Process::create_linux(&ROOT_JOB, RamFS::new(), 0, None, 93_823).unwrap();
    assert!(
        !Arc::ptr_eq(&third.linux().root_inode(), &root),
        "and one made without it builds its own"
    );
}

/// Registration is not deduplicated and the count says so: a layer that
/// registers twice has two hooks, and a count that could not go past one
/// would tell its once-flag that everything is fine.
#[test]
fn every_registration_is_one_more_hook() {
    fn noop(_: KoID) {}
    let before = process_exit_hook_count();
    register_process_exit_hook(noop);
    register_process_exit_hook(noop);
    assert_eq!(
        process_exit_hook_count(),
        before + 2,
        "the table is global, and these two are this test's"
    );
}
