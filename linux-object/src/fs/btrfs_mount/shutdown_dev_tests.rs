//! btrfs through the VFS, for more bugs xfstests found on it in QEMU: a
//! shut-down filesystem (`FS_IOC_SHUTDOWN`), the device number a volume
//! keeps across mounts, and extended attribute names that are not UTF-8.
//! Each test names the xfstests case; they are written from what Linux
//! documents, not from the suite's code. The volume is made by the
//! driver's own `mkfs` on a RAM disk.

use super::byte_name_tests::Formatter;
use super::*;
use crate::fs::eclipsefs_mount::testdisk::RamDisk;
use rcore_fs::vfs::{XattrCall, XattrOut};

/// A RAM disk of `mib` MiB with a fresh btrfs on it, of volume id `fsid`.
fn formatted(mib: usize, fsid: u8) -> Arc<RamDisk> {
    let disk = Arc::new(RamDisk {
        bytes: Mutex::new(alloc::vec![0u8; mib * 1024 * 1024]),
    });
    let opts = btrfs::mkfs::MkfsOptions {
        label: "S".into(),
        fsid: [fsid; 16],
        chunk_uuid: [1; 16],
        dev_uuid: [2; 16],
        subvol_uuid: [3; 16],
        now: (1_700_000_000, 0),
    };
    btrfs::mkfs::format(&Formatter(disk.clone()), &opts).unwrap();
    disk
}

fn mount(disk: &Arc<RamDisk>) -> Arc<BtrfsMountFs> {
    BtrfsMountFs::open(&MountBackend::Block(disk.clone()), false).unwrap()
}

fn read_all(f: &Arc<dyn INode>) -> Vec<u8> {
    let size = f.metadata().unwrap().size;
    let mut buf = alloc::vec![0u8; size];
    let n = f.read_at(0, &mut buf).unwrap();
    buf.truncate(n);
    buf
}

/// generic/477: the volume has the same device number each time it is
/// mounted, as a btrfs on Linux keeps its fsid, so a file handle made
/// before an unmount still opens the file after the next mount. Each mount
/// took a new anonymous number and every such handle was `ESTALE`. Another
/// volume gets a number of its own.
#[test]
fn a_volume_keeps_its_device_number_across_mounts() {
    let disk = formatted(64, 0x47);
    let first = mount(&disk);
    let dev = first.root_inode().metadata().unwrap().dev;
    first.sync().unwrap();
    drop(first);
    let again = mount(&disk);
    assert_eq!(again.root_inode().metadata().unwrap().dev, dev);
    let other = mount(&formatted(64, 0x48));
    assert_ne!(other.root_inode().metadata().unwrap().dev, dev);
}

/// generic/388 and the other `godown` tests: after `FS_IOC_SHUTDOWN` with
/// flags 0 (flush first), what was written before is on the volume; every
/// change after it fails `EIO`; and `stat` still answers from memory, or
/// `umount` (which walks to the mount through it) could never take the
/// filesystem away.
#[test]
fn shutdown_flushes_first_then_refuses_changes_but_answers_stat() {
    let disk = formatted(64, 0x38);
    let fs = mount(&disk);
    let f = fs
        .root_inode()
        .create("kept", FileType::File, 0o644)
        .unwrap();
    // Short: kept in the mount's buffer until something flushes it.
    f.write_at(0, b"before the shutdown").unwrap();
    fs.shutdown(0).unwrap();
    assert!(fs.is_shut_down());
    assert_eq!(f.write_at(0, b"after"), Err(FsError::DeviceError));
    assert_eq!(
        fs.root_inode()
            .create("new", FileType::File, 0o644)
            .map(|_| ()),
        Err(FsError::DeviceError)
    );
    assert!(f.metadata().is_ok(), "stat of a shut-down filesystem");
    assert!(fs.root_inode().metadata().is_ok(), "stat of its root");
    drop(f);
    drop(fs);

    let fs = mount(&disk);
    let f = fs.root_inode().find("kept").unwrap();
    assert_eq!(read_all(&f), b"before the shutdown");
    assert!(fs.root_inode().find("new").is_err());
}

/// Flags 2 (`FS_GOING_DOWN_NOLOGFLUSH`): what is not on the volume yet is
/// dropped, as a power cut would.
#[test]
fn shutdown_without_flush_drops_what_was_buffered() {
    let disk = formatted(64, 0x39);
    let fs = mount(&disk);
    let f = fs.root_inode().create("f", FileType::File, 0o644).unwrap();
    f.sync_all().unwrap();
    f.write_at(0, b"buffered").unwrap();
    fs.shutdown(2).unwrap();
    drop(f);
    drop(fs);

    let fs = mount(&disk);
    let f = fs.root_inode().find("f").unwrap();
    assert_eq!(read_all(&f), b"", "a no-flush shutdown wrote the buffer");
}

/// generic/454: an extended attribute name is bytes, as a path is. One that
/// is not UTF-8 (`user.urk\xc0\xafmoo`) reaches the disk as its bytes, is
/// read back by them, and the list gives them back. The name was taken as
/// text and its escaped form went to the disk.
#[test]
fn an_xattr_name_that_is_not_utf8_is_its_bytes_on_the_disk() {
    let disk = formatted(64, 0x45);
    let fs = mount(&disk);
    let f = fs.root_inode().create("x", FileType::File, 0o644).unwrap();
    let raw: &[u8] = b"user.urk\xc0\xafmoo";
    let name = bytes_to_path(raw).into_owned();
    let set = f.xattr(XattrCall::Set {
        name: &name,
        value: b"v1",
        flags: 0,
    });
    assert_eq!(set, Some(Ok(XattrOut::Done)));
    let top = fs.inner.lock().root_ino();
    let ino = fs.inner.lock().lookup(top, &b"x"[..]).unwrap();
    assert_eq!(
        fs.inner.lock().get_xattr(ino, raw).unwrap().as_deref(),
        Some(&b"v1"[..]),
        "the name on the disk is not the bytes asked for"
    );
    assert_eq!(
        f.xattr(XattrCall::Get(&name)),
        Some(Ok(XattrOut::Value(b"v1".to_vec())))
    );
    match f.xattr(XattrCall::List) {
        Some(Ok(XattrOut::Names(names))) => {
            assert!(
                names.split(|&b| b == 0).any(|n| n == raw),
                "listed {:?}",
                names
            );
        }
        other => panic!("list: {:?}", other),
    }
    assert_eq!(f.xattr(XattrCall::Remove(&name)), Some(Ok(XattrOut::Done)));
    assert_eq!(fs.inner.lock().get_xattr(ino, raw).unwrap(), None);
}
