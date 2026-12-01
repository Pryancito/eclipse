//! What the device holds when a machine goes away without `sync`.
//!
//! Every test here ends a mount with `mem::forget` instead of `drop`:
//! `SimpleFileSystem::drop` syncs, and so does `INodeImpl::drop`, which is
//! exactly what does not happen when QEMU is killed or the kernel hangs. The
//! devices are plain files, so whatever was written is "on disk".

extern crate std;

use crate::*;
use rcore_fs::vfs::{FileSystem, FileType, Result};
use std::{
    fs::File,
    sync::{Arc, Mutex},
};

const SIZE: usize = 32 * 4096 * 4096;

fn new_device() -> Arc<Mutex<File>> {
    Arc::new(Mutex::new(
        tempfile::tempfile().expect("failed to create file"),
    ))
}

fn nlinks(inode: &Arc<dyn INode>) -> usize {
    inode.metadata().unwrap().nlinks
}

/// A file created by a process that keeps it open, and a directory the
/// kernel keeps: both used to be on disk with `nlinks == 0` under the entry
/// naming them until something synced. The next boot loaded the file,
/// dropping it freed its blocks while the entry stayed, and the next lookup
/// died in `get_inode`'s `assert!(!self.free_map.read()[id])` -- the panic
/// the aarch64 image showed while `hunterd` read `events.cursor`.
#[test]
fn links_created_without_sync_survive_a_remount() -> Result<()> {
    let device = new_device();
    let sfs = SimpleFileSystem::create(device.clone(), SIZE).expect("failed to create SFS");
    sfs.sync()?;

    let root = sfs.root_inode();
    let dir = root.create("d", FileType::Dir, 0o755)?;
    let file = dir.create("cursor", FileType::File, 0o644)?;
    let link_target = root.create("t", FileType::File, 0o644)?;
    root.link("t2", &link_target)?;
    // The directories reach the device (dropped after a path walk, say)
    // while the file stays open: the entries are there, and the counts
    // used to be only in memory.
    dir.sync_all()?;
    drop(root);
    std::mem::forget((dir, file, link_target));
    std::mem::forget(sfs);

    let sfs = SimpleFileSystem::open(device).expect("failed to reopen SFS");
    let root = sfs.root_inode();
    assert_eq!(nlinks(&root), 3, "root: '.', '..' and d's '..'");
    let dir = root.find("d")?;
    assert_eq!(nlinks(&dir), 2);
    assert_eq!(nlinks(&dir.find("cursor")?), 1);
    assert_eq!(nlinks(&root.find("t")?), 2);
    // Looked up, dropped, looked up again: the second used to panic.
    assert_eq!(nlinks(&dir.find("cursor")?), 1);
    dir.unlink("cursor")?;
    assert!(dir.find("cursor").is_err());
    root.unlink("t")?;
    assert_eq!(nlinks(&root.find("t2")?), 1);
    std::mem::forget(sfs);
    Ok(())
}

/// A directory moved to another parent while both stay in memory: the new
/// parent's count of it must reach the device too, or a later `rmdir` there
/// takes the parent's count below what its entries need.
#[test]
fn a_directory_moved_without_sync_is_counted_by_its_new_parent() -> Result<()> {
    let device = new_device();
    let sfs = SimpleFileSystem::create(device.clone(), SIZE).expect("failed to create SFS");
    let root = sfs.root_inode();
    let a = root.create("a", FileType::Dir, 0o755)?;
    let b = root.create("b", FileType::Dir, 0o755)?;
    let c = a.create("c", FileType::Dir, 0o755)?;
    sfs.sync()?;
    a.move_("c", &b, "c")?;
    std::mem::forget((root, a, b, c));
    std::mem::forget(sfs);

    let sfs = SimpleFileSystem::open(device).expect("failed to reopen SFS");
    let root = sfs.root_inode();
    assert_eq!(nlinks(&root.find("a")?), 2);
    assert_eq!(nlinks(&root.find("b")?), 3);
    let b = root.find("b")?;
    b.unlink("c")?;
    root.unlink("b")?;
    assert_eq!(nlinks(&root), 3);
    std::mem::forget(sfs);
    Ok(())
}

/// `unlink` fills the hole with the last entry and then shrinks the
/// directory. With the smaller size only in memory, the device listed the
/// last entry twice under one link, and removing either name freed the inode
/// the other still named.
#[test]
fn an_unlink_without_sync_does_not_leave_an_entry_twice() -> Result<()> {
    let device = new_device();
    let sfs = SimpleFileSystem::create(device.clone(), SIZE).expect("failed to create SFS");
    let root = sfs.root_inode();
    for name in ["a", "b", "c"] {
        root.create(name, FileType::File, 0o644)?;
    }
    sfs.sync()?;
    root.unlink("a")?;
    std::mem::forget(root);
    std::mem::forget(sfs);

    let sfs = SimpleFileSystem::open(device).expect("failed to reopen SFS");
    let root = sfs.root_inode();
    assert_eq!(root.list()?, [".", "..", "c", "b"]);
    std::mem::forget(sfs);
    Ok(())
}

/// Zero an inode's on-disk link count, the way images written before link
/// counts went through were left by a boot that never synced.
fn zero_nlinks(device: &Arc<Mutex<File>>, id: usize) {
    use std::io::{Seek, SeekFrom, Write};
    let mut file = device.lock().unwrap();
    file.seek(SeekFrom::Start((id * BLKSIZE + 6) as u64))
        .unwrap();
    file.write_all(&0u16.to_le_bytes()).unwrap();
}

/// Such images exist -- the aarch64 minimal image is one -- and booting them
/// must not panic: an inode reached through an entry gets back the links it
/// must have instead of being freed under that entry when dropped.
#[test]
fn a_named_inode_with_no_links_on_disk_is_repaired_not_freed() -> Result<()> {
    let device = new_device();
    let sfs = SimpleFileSystem::create(device.clone(), SIZE).expect("failed to create SFS");
    let root = sfs.root_inode();
    let file = root.create("cursor", FileType::File, 0o644)?;
    let dir = root.create("apk", FileType::Dir, 0o755)?;
    dir.create("sub", FileType::Dir, 0o755)?;
    dir.create("f", FileType::File, 0o644)?;
    let (file_id, dir_id) = (file.metadata()?.inode, dir.metadata()?.inode);
    drop((root, file, dir));
    drop(sfs);
    zero_nlinks(&device, file_id);
    zero_nlinks(&device, dir_id);

    let sfs = SimpleFileSystem::open(device.clone()).expect("failed to reopen SFS");
    let root = sfs.root_inode();
    // Looked up, dropped, looked up again: the second used to panic.
    assert_eq!(nlinks(&root.find("cursor")?), 1);
    assert_eq!(nlinks(&root.find("cursor")?), 1);
    let dir = root.find("apk")?;
    assert_eq!(nlinks(&dir), 3);
    dir.unlink("sub")?;
    dir.unlink("f")?;
    drop(dir);
    root.unlink("apk")?;
    root.unlink("cursor")?;
    assert_eq!(root.list()?, [".", ".."]);
    drop(root);
    let free = sfs.info().bfree;
    drop(sfs);

    // The repair reached the device, and nothing was freed twice.
    let sfs = SimpleFileSystem::open(device).expect("failed to reopen SFS");
    assert_eq!(sfs.info().bfree, free);
    assert_eq!(sfs.root_inode().list()?, [".", ".."]);
    Ok(())
}
