//! Which filesystem a mount of a disk gets: the one already open on it
//! (Linux keeps one superblock per device, generic/732), unless that one
//! cannot serve this mount. A filesystem shut down by `FS_IOC_SHUTDOWN`
//! and still held by something was handed to the next mount of its disk,
//! where every call failed `EIO` (generic/388: "can't read superblock").

use super::*;
use rcore_fs::vfs::FsInfo;

/// A filesystem that is shut down, or not. Its root is a tmpfs one: what
/// `opened_on` looks at to see whether the disk is still this volume.
struct Down(bool, Arc<dyn INode>);

fn down(shut: bool) -> Arc<dyn FileSystem> {
    Arc::new(Down(shut, rcore_fs_ramfs::RamFS::new().root_inode()))
}

impl FileSystem for Down {
    fn sync(&self) -> rcore_fs::vfs::Result<()> {
        Ok(())
    }
    fn root_inode(&self) -> Arc<dyn INode> {
        self.1.clone()
    }
    fn info(&self) -> FsInfo {
        FsInfo {
            bsize: 4096,
            frsize: 4096,
            blocks: 0,
            bfree: 0,
            bavail: 0,
            files: 0,
            ffree: 0,
            namemax: 255,
            ftype: 0x9123_683e,
        }
    }
    fn is_shut_down(&self) -> bool {
        self.0
    }
}

#[test]
fn a_shut_down_filesystem_is_not_handed_to_the_next_mount() {
    let down: Arc<dyn FileSystem> = down(true);
    note_opened(String::from("test-disk-388"), "btrfs", false, &down);
    assert!(
        opened_on("test-disk-388", "btrfs", false).is_none(),
        "the next mount got the shut-down filesystem"
    );
    forget_unmounted(&[down.clone()]);
}

#[test]
fn a_second_mount_shares_a_live_filesystem_of_the_same_type() {
    let live: Arc<dyn FileSystem> = down(false);
    note_opened(String::from("test-disk-732"), "btrfs", false, &live);
    let got = opened_on("test-disk-732", "btrfs", false).expect("not shared");
    assert!(Arc::ptr_eq(&got, &live));
    // Not as another type.
    assert!(opened_on("test-disk-732", "ext4", false).is_none());
    forget_unmounted(&[live.clone()]);
    forget_unmounted(&[live.clone()]);
}

/// One opened read-only (a write-protected disk, generic/050) serves a
/// read-only mount, never a read-write one.
#[test]
fn a_read_only_filesystem_does_not_serve_a_read_write_mount() {
    let ro: Arc<dyn FileSystem> = down(false);
    note_opened(String::from("test-disk-050"), "btrfs", true, &ro);
    assert!(opened_on("test-disk-050", "btrfs", false).is_none());
    assert!(opened_on("test-disk-050", "btrfs", true).is_some());
    forget_unmounted(&[ro.clone()]);
    forget_unmounted(&[ro.clone()]);
}

/// A root with `/d` and `/e`, and a table listing it; `fs` mounted on `/d`
/// as the mount of disk `disk` would be.
fn world(disk: &str, fs: &Arc<dyn FileSystem>) -> (Arc<MNode>, Table) {
    use super::super::{new_mount_entry, record_mount};
    use rcore_fs_mountfs::MountFS;
    let root = MountFS::new(rcore_fs_ramfs::RamFS::new()).mountpoint_root_inode();
    for name in ["d", "e"] {
        root.create(name, FileType::Dir, 0o755).unwrap();
    }
    let mut table = Vec::new();
    record_mount(
        &mut table,
        new_mount_entry("rootfs", "/", "rootfs", "rw", None),
    );
    resolve_from(&root, "/d")
        .unwrap()
        .mount(fs.clone())
        .unwrap();
    record_mount(&mut table, new_mount_entry(disk, "/d", "btrfs", "rw", None));
    note_opened(String::from(disk), "btrfs", false, fs);
    (root, Mutex::new(table))
}

/// btrfs/001, 349, 332: umount, mkfs and mount again showed the old
/// volume, because something still held the filesystem after the umount
/// and the new mount was handed it. The last unmount closes the disk.
#[test]
fn the_last_unmount_closes_the_disk_even_while_the_filesystem_is_held() {
    let fs = down(false);
    let (root, table) = world("test-disk-001", &fs);
    umount_from(&root, &table, "/d", 0).unwrap();
    assert!(
        opened_on("test-disk-001", "btrfs", false).is_none(),
        "a mount after the umount got the filesystem that was on the disk"
    );
    drop(fs);
}

/// A disk mounted twice stays open while the second mount is there.
#[test]
fn a_disk_mounted_twice_stays_open_after_one_unmount() {
    let fs = down(false);
    let (root, table) = world("test-disk-twice", &fs);
    let again = opened_on("test-disk-twice", "btrfs", false).expect("not shared");
    resolve_from(&root, "/e").unwrap().mount(again).unwrap();
    super::super::record_mount(
        &mut table.lock(),
        super::super::new_mount_entry("test-disk-twice", "/e", "btrfs", "rw", None),
    );
    umount_from(&root, &table, "/d", 0).unwrap();
    let still = opened_on("test-disk-twice", "btrfs", false).expect("closed with a mount left");
    assert!(Arc::ptr_eq(&still, &fs));
    forget_unmounted(&[fs.clone(), fs.clone()]);
}

/// `umount -l` of a filesystem something holds keeps it alive, and a
/// mount of the disk meanwhile shares it, as `sget` finds a live
/// superblock: the disk is not read afresh under it.
#[test]
fn a_lazy_unmount_leaves_the_filesystem_to_the_next_mount() {
    let fs = down(false);
    let (root, table) = world("test-disk-lazy", &fs);
    umount_from(&root, &table, "/d", MNT_DETACH).unwrap();
    let got = opened_on("test-disk-lazy", "btrfs", false)
        .expect("a mount after umount -l read the disk afresh under the live filesystem");
    assert!(Arc::ptr_eq(&got, &fs));
    forget_unmounted(&[fs.clone(), fs.clone()]);
}
