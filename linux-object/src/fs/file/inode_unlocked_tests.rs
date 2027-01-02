//! What an open file is never waits for whoever is using it. Every
//! process exit asks every open file of every other process whether it is
//! a DRM card (`devfs::drm::file_inherit`); one file held for a long write
//! made each of those exits wait, and a burst of exits kept every CPU busy
//! in the kernel.

extern crate std;

use super::*;
use rcore_fs::vfs::FileSystem;
use rcore_fs_ramfs::RamFS;

#[test]
fn the_inode_of_a_file_in_use_is_there_at_once() {
    let inode = RamFS::new()
        .root_inode()
        .create("f", FileType::File, 0o644)
        .unwrap();
    let file = File::new(inode.clone(), OpenFlags::RDWR, String::from("/f"));
    // Someone is in the middle of using the open file.
    let held = file.inner.write();
    let (tx, rx) = std::sync::mpsc::channel();
    let asker = file.clone();
    std::thread::spawn(move || {
        let _ = tx.send(asker.inode());
    });
    let got = rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("asking what an open file is waited for its user");
    assert!(Arc::ptr_eq(&got, &inode));
    drop(held);
}
