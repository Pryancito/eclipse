//! btrfs through the VFS, for the bugs xfstests found on it in QEMU: the
//! times `stat` reports while a write is still in
//! the mount's buffer, and what `chattr +a` allows. Each test names the
//! xfstests case that found the bug; they are written from what Linux
//! documents, not from the suite's code.
//!
//! The volume is made by the driver's own `mkfs` on a RAM disk, so these
//! run anywhere `cargo test` does, without btrfs-progs.

extern crate std;

use super::byte_name_tests::Formatter;
use super::*;
use crate::fs::eclipsefs_mount::testdisk::RamDisk;
use rcore_fs::vfs::AtimeMode;

/// A fresh btrfs of `mib` MiB, mounted read-write.
fn mounted(mib: usize) -> Arc<BtrfsMountFs> {
    let disk = Arc::new(RamDisk {
        bytes: Mutex::new(alloc::vec![0u8; mib * 1024 * 1024]),
    });
    let opts = btrfs::mkfs::MkfsOptions {
        label: "T".into(),
        fsid: [7; 16],
        chunk_uuid: [1; 16],
        dev_uuid: [2; 16],
        subvol_uuid: [3; 16],
        now: (1_700_000_000, 0),
    };
    btrfs::mkfs::format(&Formatter(disk.clone()), &opts).unwrap();
    BtrfsMountFs::open(&MountBackend::Block(disk), false).unwrap()
}

fn new_file(fs: &Arc<BtrfsMountFs>, name: &str) -> Arc<dyn INode> {
    fs.root_inode().create(name, FileType::File, 0o644).unwrap()
}

/// Let the wall clock move past what it said, so two stamps differ.
fn tick() {
    std::thread::sleep(std::time::Duration::from_millis(20));
}

fn ns(t: Timespec) -> i128 {
    t.sec as i128 * 1_000_000_000 + t.nsec as i128
}

/// generic/080: a short write (kept in the mount's buffer to join it with
/// the next) moves `mtime` and `ctime` at once, not when the buffer
/// reaches the volume. `stat` right after it showed the old times.
#[test]
fn stat_after_a_buffered_write_shows_the_write_time() {
    let fs = mounted(64);
    let f = new_file(&fs, "f");
    let before = f.metadata().unwrap();
    tick();
    f.write_at(0, b"short").unwrap();
    let after = f.metadata().unwrap();
    assert!(
        ns(after.mtime) > ns(before.mtime),
        "mtime did not move: {:?} -> {:?}",
        before.mtime,
        after.mtime
    );
    assert!(ns(after.ctime) > ns(before.ctime), "ctime did not move");
}

/// generic/392, 474: the buffered write reaches the volume with the time
/// it was made, the one `stat` has reported since, not the time of the
/// flush; a `stat` before and after an `fsync` agree.
#[test]
fn a_buffered_write_keeps_its_time_when_flushed() {
    let fs = mounted(64);
    let f = new_file(&fs, "f");
    f.write_at(0, b"kept in memory").unwrap();
    let seen = f.metadata().unwrap();
    tick();
    f.sync_all().unwrap();
    let synced = f.metadata().unwrap();
    assert_eq!(ns(synced.mtime), ns(seen.mtime), "mtime moved at the flush");
    assert_eq!(ns(synced.ctime), ns(seen.ctime), "ctime moved at the flush");
}

/// `_require_sparse_files`, which skipped seven xfstests: a buffered write
/// far past the end of a file counts only its own blocks in `st_blocks`,
/// not the hole in front of it. 50 KiB at 1.6 MiB showed as 1.7 MiB.
#[test]
fn a_buffered_write_past_the_end_counts_only_its_own_blocks() {
    let fs = mounted(64);
    let f = new_file(&fs, "sparse");
    let at = 1600 * 1024;
    f.write_at(at, &alloc::vec![1u8; 50 * 1024]).unwrap();
    let md = f.metadata().unwrap();
    assert_eq!(md.size, at + 50 * 1024);
    let bytes = md.blocks * 512;
    assert!(
        bytes <= 64 * 1024,
        "{} bytes allocated for a 50 KiB write past a 1.6 MiB hole",
        bytes
    );
}

/// generic/192: a read moves the access time (relatime: once it is not
/// later than the last change). atime never moved on btrfs.
#[test]
fn a_read_moves_the_access_time() {
    let fs = mounted(64);
    let f = new_file(&fs, "f");
    f.write_at(0, b"read me").unwrap();
    f.sync_all().unwrap();
    let before = f.metadata().unwrap();
    tick();
    let mut buf = [0u8; 7];
    f.read_at_atime(0, &mut buf, AtimeMode::Relatime).unwrap();
    let after = f.metadata().unwrap();
    assert!(
        ns(after.atime) > ns(before.atime),
        "atime did not move: {:?} -> {:?}",
        before.atime,
        after.atime
    );
    // A `noatime` read leaves it.
    tick();
    f.read_at_atime(0, &mut buf, AtimeMode::Never).unwrap();
    assert_eq!(ns(f.metadata().unwrap().atime), ns(after.atime));
}

/// generic/079: an append-only file (`chattr +a`) takes new times
/// (`utime(path, NULL)`), but not a new mode or owner. btrfs refused every
/// attribute change of it.
#[test]
fn an_append_only_file_takes_new_times_but_not_a_new_mode() {
    const FS_APPEND_FL: u32 = 0x20;
    let fs = mounted(64);
    let f = new_file(&fs, "log");
    f.set_fs_flags(FS_APPEND_FL)
        .expect("btrfs has chattr flags")
        .unwrap();
    let mut md = f.metadata().unwrap();
    md.atime = Timespec {
        sec: 1_800_000_000,
        nsec: 0,
    };
    md.mtime = md.atime;
    f.set_metadata(&md).unwrap();
    assert_eq!(f.metadata().unwrap().mtime.sec, 1_800_000_000);
    let mut chmod = f.metadata().unwrap();
    chmod.mode = 0o600;
    assert_eq!(f.set_metadata(&chmod), Err(FsError::NotPermitted));
    let mut chown = f.metadata().unwrap();
    chown.uid = 1000;
    assert_eq!(f.set_metadata(&chown), Err(FsError::NotPermitted));
}
