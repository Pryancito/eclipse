#![cfg(feature = "std")]
//! Transactions aborted by failing calls or commits: the disk must keep a
//! whole commit, nothing written after a failure may land on blocks it
//! still uses, and what callers get wrong must not abort anything.

mod common;

use std::sync::Arc;

use common::*;
use eclipsefs::device::BlockDevice;
use eclipsefs::{mkfs, EclipseFS, Error, FileKind};

/// A RAM disk that fails one write: the first to `fail_off` once armed.
struct OneFault {
    disk: Arc<MemDisk>,
    fail_off: std::sync::atomic::AtomicU64,
}

impl BlockDevice for OneFault {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> eclipsefs::Result<()> {
        self.disk.read_at(offset, buf)
    }
    fn write_at(&self, offset: u64, buf: &[u8]) -> eclipsefs::Result<()> {
        use std::sync::atomic::Ordering;
        if self
            .fail_off
            .compare_exchange(offset, u64::MAX, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            return Err(Error::Io);
        }
        self.disk.write_at(offset, buf)
    }
    fn sync(&self) -> eclipsefs::Result<()> {
        self.disk.sync()
    }
    fn size(&self) -> u64 {
        self.disk.size()
    }
}

/// One failed journal header write (transient): `flush` has already
/// released the blocks the failed commit freed, though the disk still holds
/// the commit before, which uses them. New data lands on them; a power cut
/// before the next commit succeeds leaves the old files overwritten.
#[test]
fn failed_journal_write_does_not_reuse_blocks_the_disk_still_uses() {
    let disk = MemDisk::new(64 * MIB);
    mkfs::format(&*disk, &opts()).unwrap();
    let mut sb = vec![0u8; 4096];
    disk.read_at(0, &mut sb).unwrap();
    let jstart = journal_start(&sb);
    let dev = Arc::new(OneFault {
        disk: disk.clone(),
        fail_off: std::sync::atomic::AtomicU64::new(u64::MAX),
    });
    let mut fs = EclipseFS::mount(dev.clone(), false).unwrap();
    fs.set_clock(clock);
    let root = fs.root_ino();
    for i in 0..30 {
        let ino = fs
            .create(root, &format!("f{i}"), FileKind::Regular, 0o644, 0)
            .unwrap();
        write_all(&mut fs, ino, 0, &pattern(64 * 1024, i));
    }
    fs.sync().unwrap();
    // Free the data of half the files, and have that commit fail.
    for i in 0..15 {
        fs.unlink(root, &format!("f{i}")).unwrap();
    }
    dev.fail_off
        .store(jstart * 4096, std::sync::atomic::Ordering::SeqCst);
    assert!(fs.sync().is_err());
    // Carry on (the error went to one caller); new data, no commit yet.
    for i in 0..15 {
        // (Refused: the failed commit aborted the transaction.)
        if let Ok(ino) = fs.create(root, &format!("g{i}"), FileKind::Regular, 0o644, 0) {
            let _ = fs.write(ino, 0, &vec![0xEE; 64 * 1024]);
        }
    }
    // Power cut now.
    let crashed = disk.copy();
    std::mem::forget(fs);
    let mut fs = EclipseFS::mount(crashed, false).unwrap();
    for i in 0..30 {
        let ino = fs.lookup(root, &format!("f{i}")).unwrap();
        let mut buf = vec![0u8; 64 * 1024];
        let r = fs.read(ino, 0, &mut buf);
        assert!(
            matches!(r, Ok(n) if n == buf.len() && buf == pattern(64 * 1024, i)),
            "f{i} lost: {:?}",
            r
        );
    }
}

/// A RAM disk whose reads fail once: the `n`-th read after arming.
struct ReadFault {
    disk: Arc<MemDisk>,
    left: std::sync::atomic::AtomicI64,
}

impl BlockDevice for ReadFault {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> eclipsefs::Result<()> {
        use std::sync::atomic::Ordering;
        if self.left.fetch_sub(1, Ordering::SeqCst) == 1 {
            return Err(Error::Io);
        }
        self.disk.read_at(offset, buf)
    }
    fn write_at(&self, offset: u64, buf: &[u8]) -> eclipsefs::Result<()> {
        self.disk.write_at(offset, buf)
    }
    fn sync(&self) -> eclipsefs::Result<()> {
        self.disk.sync()
    }
    fn size(&self) -> u64 {
        self.disk.size()
    }
}

/// One transient read error in the middle of a rename between two large
/// directories: the half-done rename stays in the open transaction and the
/// next commit makes it durable.
#[test]
fn rename_failing_halfway_keeps_the_file() {
    let mut lost = Vec::new();
    for n in 1..40i64 {
        let disk = MemDisk::new(64 * MIB);
        mkfs::format(&*disk, &opts()).unwrap();
        let dev = Arc::new(ReadFault {
            disk: disk.clone(),
            left: std::sync::atomic::AtomicI64::new(i64::MAX),
        });
        let mut fs = EclipseFS::mount(dev.clone(), false).unwrap();
        fs.set_clock(clock);
        let root = fs.root_ino();
        let a = fs.create(root, "a", FileKind::Dir, 0o755, 0).unwrap();
        let b = fs.create(root, "b", FileKind::Dir, 0o755, 0).unwrap();
        for i in 0..400 {
            fs.create(
                a,
                &format!("a-padding-name-{i:04}"),
                FileKind::Regular,
                0o644,
                0,
            )
            .unwrap();
            fs.create(
                b,
                &format!("b-padding-name-{i:04}"),
                FileKind::Regular,
                0o644,
                0,
            )
            .unwrap();
        }
        let f = fs.create(a, "victim", FileKind::Regular, 0o644, 0).unwrap();
        write_all(&mut fs, f, 0, b"precious");
        fs.sync().unwrap();
        fs.drop_caches();
        dev.left.store(n, std::sync::atomic::Ordering::SeqCst);
        let r = fs.rename(a, "victim", b, "victim2");
        dev.left
            .store(i64::MAX, std::sync::atomic::Ordering::SeqCst);
        if r.is_ok() {
            continue;
        }
        if fs.sync().is_err() {
            continue;
        }
        drop(fs);
        let mut fs = EclipseFS::mount(disk.clone(), false).unwrap();
        let in_a = fs.lookup(a, "victim").is_ok();
        let in_b = fs.lookup(b, "victim2").is_ok();
        if !in_a && !in_b {
            lost.push((n, r));
        }
    }
    assert!(lost.is_empty(), "file lost by a failed rename: {lost:?}");
}

/// What a caller gets wrong, found before anything changes, leaves the
/// transaction alone: the mount keeps writing and committing.
#[test]
fn user_errors_do_not_abort_the_transaction() {
    let (disk, mut fs) = fresh(32 * MIB);
    let root = fs.root_ino();
    let d = fs.create(root, "d", FileKind::Dir, 0o755, 0).unwrap();
    let f = fs.create(d, "f", FileKind::Regular, 0o644, 0).unwrap();
    write_all(&mut fs, f, 0, b"data");
    let e = fs.create(root, "e", FileKind::Dir, 0o755, 0).unwrap();
    fs.create(e, "inside", FileKind::Regular, 0o644, 0).unwrap();
    assert_eq!(
        fs.create(d, "f", FileKind::Regular, 0o644, 0),
        Err(Error::Exists)
    );
    assert_eq!(fs.unlink(d, "nope"), Err(Error::NotFound));
    assert_eq!(fs.unlink(root, "e"), Err(Error::NotEmpty));
    assert_eq!(fs.rename(d, "nope", d, "x"), Err(Error::NotFound));
    assert_eq!(fs.rename(root, "d", root, "e"), Err(Error::NotEmpty));
    assert_eq!(fs.lookup(d, "nope"), Err(Error::NotFound));
    assert!(fs.write(999_999, 0, b"x").is_err());
    let w = fs.create(d, "w", FileKind::Regular, 0o644, 0).unwrap();
    write_all(&mut fs, w, 0, b"after");
    fs.sync().unwrap();
    let mut fs = remount(&disk, fs);
    let w = fs.lookup(d, "w").unwrap();
    assert_eq!(read_all(&mut fs, w), b"after");
    fs.check().unwrap();
}

/// A full disk is no failure of the transaction either: writes come back
/// short or `NoSpace`, and deleting makes room again.
#[test]
fn a_full_disk_does_not_abort_the_transaction() {
    let (disk, mut fs) = fresh(24 * MIB);
    let root = fs.root_ino();
    let mut n = 0;
    'fill: for i in 0.. {
        let f = match fs.create(root, &format!("f{i}"), FileKind::Regular, 0o644, 0) {
            Ok(f) => f,
            Err(Error::NoSpace) => break,
            Err(e) => panic!("create: {e:?}"),
        };
        n = i + 1;
        let mut off = 0;
        while off < 4 * MIB as u64 {
            match fs.write(f, off, &pattern(256 * 1024, i)) {
                Ok(0) | Err(Error::NoSpace) => break 'fill,
                Ok(k) => off += k as u64,
                Err(e) => panic!("write: {e:?}"),
            }
        }
    }
    fs.sync().unwrap();
    for i in 0..n {
        fs.unlink(root, &format!("f{i}")).unwrap();
    }
    let f = fs
        .create(root, "again", FileKind::Regular, 0o644, 0)
        .unwrap();
    write_all(&mut fs, f, 0, &pattern(1024 * 1024, 7));
    fs.sync().unwrap();
    let mut fs = remount(&disk, fs);
    let f = fs.lookup(root, "again").unwrap();
    assert_eq!(read_all(&mut fs, f), pattern(1024 * 1024, 7));
    fs.check().unwrap();
}
