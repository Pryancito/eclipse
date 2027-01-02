//! What a path walk is told by `/proc`'s directories: the same type, mode,
//! owner, device and inode as `stat` says, without the link counts that cost
//! a census (the root) or a list of threads (`task`).

use super::*;
use crate::process::LinuxProcess;
use crate::thread::ThreadExt;
use rcore_fs_ramfs::RamFS;

fn same_but_links(walk: Metadata, full: Metadata) {
    assert_eq!(walk.type_, full.type_);
    assert_eq!(walk.mode, full.mode);
    assert_eq!((walk.uid, walk.gid), (full.uid, full.gid));
    assert_eq!((walk.dev, walk.inode), (full.dev, full.inode));
}

#[test]
fn the_root_tells_a_walk_all_but_its_link_count() {
    let root = PROC_ROOT.clone();
    same_but_links(root.walk_metadata().unwrap(), root.metadata().unwrap());
    // `stat /proc` still counts the processes (at least the one root job's).
    assert!(root.metadata().unwrap().nlinks >= 2 + 4);
}

#[test]
fn a_task_directory_tells_a_walk_its_owner_and_is_gone_with_its_process() {
    let proc = Process::create_with_fixed_id_ext(
        &ROOT_JOB,
        9_100_901,
        "paseo",
        LinuxProcess::new(RamFS::new(), 0),
    )
    .unwrap();
    let _a = Thread::create_linux(&proc).unwrap();
    let _b = Thread::create_linux(&proc).unwrap();
    let task = ProcPidTaskDirINode { pid: proc.id() };
    same_but_links(task.walk_metadata().unwrap(), task.metadata().unwrap());
    // And one with no process is not there, for a walk as for `stat`.
    let gone = ProcPidTaskDirINode { pid: 9_100_902 };
    assert_eq!(gone.walk_metadata().err(), Some(FsError::EntryNotFound));
    assert_eq!(gone.metadata().err(), Some(FsError::EntryNotFound));
}
