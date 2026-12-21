//! A listing of `/proc` resumes by pid, as Linux's does: a process that
//! exits mid-listing no longer shifts the later pids under the listing's
//! index, which skipped one live process per exit.

use super::*;
use crate::fs::file::File;
use crate::fs::OpenFlags;
use crate::process::LinuxProcess;
use alloc::string::ToString;
use rcore_fs_ramfs::RamFS;

fn a_process(pid: u64) -> Arc<Process> {
    Process::create_with_fixed_id_ext(&ROOT_JOB, pid, "listed", LinuxProcess::new(RamFS::new(), 0))
        .unwrap()
}

#[test]
fn an_exit_mid_listing_does_not_hide_a_later_pid() {
    let (a, b, c) = (a_process(93_101), a_process(93_102), a_process(93_103));
    let dir = File::new(ProcFS.root_inode(), OpenFlags::RDONLY, "/proc".into());
    // Read up to and including `b`.
    loop {
        let (_, name) = dir.read_entry_with_metadata().unwrap();
        if name == b.id().to_string() {
            break;
        }
    }
    a.exit(0);
    let mut rest = Vec::new();
    while let Ok((_, name)) = dir.read_entry_with_metadata() {
        rest.push(name);
    }
    assert!(
        rest.contains(&c.id().to_string()),
        "pid {} skipped: {:?}",
        c.id(),
        rest
    );
    assert!(!rest.contains(&b.id().to_string()), "b listed twice");
    b.exit(0);
    c.exit(0);
}

/// Each file of each process directory needs a number nobody else has, and
/// what keeps them apart is that the pid is multiplied by the number of
/// slots: a pid stride of one and a slot stride of `PID_INODE_SLOTS` lays
/// the same numbers out transposed, so pid 1's second file and pid 2's
/// first are one inode. Two files with one inode number is what makes
/// `find`, `du` and `tar` treat them as hard links to each other and read
/// only one.
#[test]
fn no_two_process_files_share_an_inode_number() {
    use alloc::collections::BTreeMap;
    let mut seen: BTreeMap<usize, (u64, usize)> = BTreeMap::new();
    for pid in 1..40u64 {
        for slot in 0..PID_INODE_SLOTS {
            let inode = pid_inode(pid, slot);
            if let Some(before) = seen.insert(inode, (pid, slot)) {
                panic!(
                    "inode {} is both pid {} slot {} and pid {} slot {}",
                    inode, before.0, before.1, pid, slot
                );
            }
        }
    }
    // And the per-pid block really is a block: consecutive slots of one pid
    // are consecutive numbers, which is what leaves room for the next pid.
    assert_eq!(pid_inode(7, 1), pid_inode(7, 0) + 1);
    assert_eq!(pid_inode(8, 0), pid_inode(7, 0) + PID_INODE_SLOTS);
}

/// The two entries every directory starts with, `.` and `..`, come before
/// the fixed files, so the pid part of a listing starts
/// `2 + PROC_ROOT_STATIC.len()` places in. Counted without them, the pid
/// part begins two places early and swallows the last two fixed files --
/// and the place a listing resumes at, which is `fixed + pid`, names
/// another pid than the one it stopped at.
#[test]
fn the_pid_part_of_the_listing_starts_after_the_dots_and_the_fixed_files() {
    let proc = a_process(93_111);
    let root = ProcFS.root_inode();
    let fixed = 2 + PROC_ROOT_STATIC.len();

    // The last fixed place is still a fixed name, and the first pid place
    // is a number.
    let (_, last_fixed, _) = root_entry_at(&*root, fixed - 1).unwrap().unwrap();
    assert_eq!(last_fixed, PROC_ROOT_STATIC[PROC_ROOT_STATIC.len() - 1]);
    let (_, first_pid, next) = root_entry_at(&*root, fixed).unwrap().unwrap();
    assert!(
        first_pid.parse::<u64>().is_ok(),
        "the first pid place gave {:?}",
        first_pid
    );
    // And the place it hands back resumes AFTER that pid, not at it.
    let resumed = root_entry_at(&*root, next).unwrap().unwrap().1;
    assert_ne!(
        resumed, first_pid,
        "the listing would repeat {:?}",
        first_pid
    );
    proc.exit(0);
}

/// A listing that starts over takes a fresh snapshot of the pids, whatever
/// the age of the last one: a process made since is in `/proc` the next
/// time anything lists it. Reusing the snapshot for up to
/// [`ROOT_PIDS_TTL_NS`] from the START of a listing is what keeps one
/// listing consistent; reusing it across listings hides a process that a
/// script has just forked and is about to look for.
#[test]
fn a_listing_that_starts_over_sees_a_process_made_since_the_last_one() {
    let root = ProcFS.root_inode();
    let fixed = 2 + PROC_ROOT_STATIC.len();
    // One listing of the pid part, to leave a snapshot behind.
    let mut at = fixed;
    let mut before = Vec::new();
    while let Some(Ok((_, name, next))) = root_entry_at(&*root, at) {
        before.push(name);
        at = next;
        if before.len() > 4096 {
            panic!("the listing does not end");
        }
    }

    let fresh = a_process(93_112);
    let mut at = fixed;
    let mut now = Vec::new();
    while let Some(Ok((_, name, next))) = root_entry_at(&*root, at) {
        now.push(name);
        at = next;
        if now.len() > 4096 {
            panic!("the listing does not end");
        }
    }
    assert!(
        now.contains(&fresh.id().to_string()),
        "pid {} was made before this listing began and is not in it",
        fresh.id()
    );
    fresh.exit(0);
}
