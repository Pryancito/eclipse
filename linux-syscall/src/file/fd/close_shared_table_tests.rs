//! `close(2)` and the POSIX locks of a descriptor table shared with
//! `CLONE_FILES` (xfstests generic/478). A POSIX lock belongs to the
//! table on Linux (`fl_owner` is `current->files`), so a close by any
//! process using the table drops the locks every one of them holds on
//! that file. Only the closer's own were dropped, and the lock of the
//! process that took it outlived the close.
//!
//! Fixed pids live in 46_47x.

use super::*;
use crate::on_a_thread::on_a_thread;
use alloc::boxed::Box;
use alloc::string::String;
use linux_object::fs::record_lock::{self, LockRequest};
use linux_object::fs::{File, OpenFlags};
use linux_object::process::LinuxProcess;
use rcore_fs::vfs::FileSystem;
use rcore_fs_ramfs::RamFS;
use zircon_object::task::ROOT_JOB;

fn a_process(pid: KoID, name: &str) -> Arc<Process> {
    let lp = LinuxProcess::new(RamFS::new(), 0);
    Process::create_with_fixed_id_ext(&ROOT_JOB, pid, name, lp).unwrap()
}

fn whole_file(owner: KoID) -> LockRequest {
    LockRequest {
        exclusive: true,
        start: 0,
        end: u64::MAX,
        owner,
        ofd: false,
    }
}

#[test]
fn a_close_in_a_clone_files_child_drops_the_parents_lock() {
    let parent = a_process(46_470, "lk-parent");
    let child = a_process(46_471, "lk-child");
    child.linux().share_files_of(parent.linux());

    let fs = RamFS::new();
    let inode = fs
        .root_inode()
        .create("locked", FileType::File, 0o644)
        .unwrap();
    let md = inode.metadata().unwrap();
    let key = (md.dev, md.inode);
    let fd: i32 = parent
        .linux()
        .add_file(File::new(inode, OpenFlags::RDWR, String::from("/locked")))
        .unwrap()
        .into();

    // The parent takes a write lock on the whole file.
    assert_eq!(
        record_lock::setlk(key, &whole_file(parent.id()), false),
        Ok(true)
    );
    // A third process sees it.
    let other = 46_479;
    assert!(record_lock::getlk(key, &whole_file(other)).is_some());

    // The child closes the descriptor they share.
    on_a_thread(&child, move |sys| {
        Box::pin(async move {
            assert_eq!(sys.sys_close(FileDesc::from(fd)), Ok(0));
        })
    });

    assert!(
        record_lock::getlk(key, &whole_file(other)).is_none(),
        "the parent's lock outlived a close of the table it shares"
    );
    drop(fs);
}

/// The other side of the same rule: a process that does not share the
/// table keeps its lock when someone else closes their own descriptor of
/// the file.
#[test]
fn a_close_in_a_process_with_its_own_table_keeps_anothers_lock() {
    let holder = a_process(46_472, "lk-holder");
    let closer = a_process(46_473, "lk-closer");

    let fs = RamFS::new();
    let inode = fs
        .root_inode()
        .create("locked", FileType::File, 0o644)
        .unwrap();
    let md = inode.metadata().unwrap();
    let key = (md.dev, md.inode);
    let fd: i32 = closer
        .linux()
        .add_file(File::new(inode, OpenFlags::RDWR, String::from("/locked")))
        .unwrap()
        .into();
    assert_eq!(
        record_lock::setlk(key, &whole_file(holder.id()), false),
        Ok(true)
    );

    on_a_thread(&closer, move |sys| {
        Box::pin(async move {
            assert_eq!(sys.sys_close(FileDesc::from(fd)), Ok(0));
        })
    });

    assert!(
        record_lock::getlk(key, &whole_file(46_478)).is_some(),
        "a close by a process with its own table dropped another's lock"
    );
    let _ = record_lock::setlk(key, &whole_file(holder.id()), true);
    drop(fs);
}
