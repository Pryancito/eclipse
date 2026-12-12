#![cfg(feature = "std")]
//! Crash states around a grow (`grow_to_device`, run at every read-write
//! mount): the journal holds blocks past the old end, and must be
//! replayed against the device, not the old superblock.

mod common;

use std::sync::{Arc, Mutex};

use common::*;
use eclipsefs::device::BlockDevice;
use eclipsefs::{mkfs, EclipseFS, Error, FileKind};

#[derive(Clone)]
enum Event {
    Write(u64, Vec<u8>),
    Sync,
}

struct Recorder {
    data: Mutex<Vec<u8>>,
    log: Mutex<Vec<Event>>,
}

impl BlockDevice for Recorder {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> eclipsefs::Result<()> {
        let d = self.data.lock().unwrap();
        let o = offset as usize;
        buf.copy_from_slice(d.get(o..o + buf.len()).ok_or(Error::Io)?);
        Ok(())
    }
    fn write_at(&self, offset: u64, buf: &[u8]) -> eclipsefs::Result<()> {
        let mut d = self.data.lock().unwrap();
        let o = offset as usize;
        d.get_mut(o..o + buf.len())
            .ok_or(Error::Io)?
            .copy_from_slice(buf);
        self.log
            .lock()
            .unwrap()
            .push(Event::Write(offset, buf.to_vec()));
        Ok(())
    }
    fn sync(&self) -> eclipsefs::Result<()> {
        self.log.lock().unwrap().push(Event::Sync);
        Ok(())
    }
    fn size(&self) -> u64 {
        self.data.lock().unwrap().len() as u64
    }
}

/// Growing across a group boundary commits a journal transaction whose
/// targets lie past the old end. After the journal is durable and the home
/// writes are partly done (every block but the superblock), the mount reads
/// the journal against the OLD total_blocks, rejects it, and runs the old
/// superblock with the new bitmaps.
#[test]
fn grow_crash_after_journal_before_superblock_replays_it() {
    let small = 130 * MIB;
    let big = 300 * MIB;
    let disk = MemDisk::new(small);
    mkfs::format(&*disk, &opts()).unwrap();
    {
        let mut fs = EclipseFS::mount(disk.clone(), false).unwrap();
        fs.set_clock(clock);
        let root = fs.root_ino();
        for i in 0..40 {
            let ino = fs
                .create(root, &format!("f{i}"), FileKind::Regular, 0o644, 0)
                .unwrap();
            write_all(&mut fs, ino, 0, &pattern(20_000, i));
        }
        fs.sync().unwrap();
    }
    let mut base = disk.bytes();
    base.resize(big, 0xA5);
    let rec = Arc::new(Recorder {
        data: Mutex::new(base.clone()),
        log: Mutex::new(Vec::new()),
    });
    let mut fs = EclipseFS::mount(rec.clone(), false).unwrap();
    fs.set_clock(clock);
    let start = rec.log.lock().unwrap().len();
    assert!(fs.grow_to_device().unwrap());
    drop(fs);
    let log = rec.log.lock().unwrap().clone();
    // Image as of the mount's own writes.
    let mut img = base.clone();
    for e in &log[..start] {
        if let Event::Write(o, b) = e {
            img[*o as usize..*o as usize + b.len()].copy_from_slice(b);
        }
    }
    let old_sb = img[..4096].to_vec();
    // Apply through the second sync of the grow commit (nodes, journal).
    let syncs: Vec<usize> = log[start..]
        .iter()
        .enumerate()
        .filter(|(_, e)| matches!(e, Event::Sync))
        .map(|(i, _)| start + i)
        .collect();
    let journal_durable = syncs[1];
    let home_durable = syncs[2];
    for e in &log[start..home_durable] {
        if let Event::Write(o, b) = e {
            img[*o as usize..*o as usize + b.len()].copy_from_slice(b);
        }
    }
    assert!(journal_durable < home_durable);
    // Power cut: every home block reached the disk but block 0.
    img[..4096].copy_from_slice(&old_sb);
    let crashed = MemDisk::from_bytes(img);
    let mut fs = EclipseFS::mount(crashed.clone(), false).unwrap();
    fs.set_clock(clock);
    let root = fs.root_ino();
    // Use the filesystem: new allocations must not land on live blocks.
    for i in 0..40 {
        let ino = fs
            .create(root, &format!("g{i}"), FileKind::Regular, 0o644, 0)
            .unwrap();
        write_all(&mut fs, ino, 0, &pattern(30_000, 100 + i));
        fs.sync().unwrap();
    }
    fs.check().expect("fsck after crash-mount and use");
    drop(fs);
    let mut fs = EclipseFS::mount(crashed.clone(), false).unwrap();
    fs.check().expect("fsck after remount");
    for i in 0..40 {
        let ino = fs.lookup(root, &format!("f{i}")).unwrap();
        assert_eq!(read_all(&mut fs, ino), pattern(20_000, i), "f{i}");
    }
}

/// Same crash, without fsck: the files written before it and after it.
#[test]
fn grow_crash_then_use_keeps_every_file() {
    let small = 130 * MIB;
    let big = 300 * MIB;
    let disk = MemDisk::new(small);
    mkfs::format(&*disk, &opts()).unwrap();
    {
        let mut fs = EclipseFS::mount(disk.clone(), false).unwrap();
        fs.set_clock(clock);
        let root = fs.root_ino();
        for i in 0..40 {
            let ino = fs
                .create(root, &format!("f{i}"), FileKind::Regular, 0o644, 0)
                .unwrap();
            write_all(&mut fs, ino, 0, &pattern(20_000, i));
        }
        fs.sync().unwrap();
    }
    let mut base = disk.bytes();
    base.resize(big, 0xA5);
    let rec = Arc::new(Recorder {
        data: Mutex::new(base.clone()),
        log: Mutex::new(Vec::new()),
    });
    let mut fs = EclipseFS::mount(rec.clone(), false).unwrap();
    fs.set_clock(clock);
    let start = rec.log.lock().unwrap().len();
    assert!(fs.grow_to_device().unwrap());
    drop(fs);
    let log = rec.log.lock().unwrap().clone();
    // Image as of the mount's own writes.
    let mut img = base.clone();
    for e in &log[..start] {
        if let Event::Write(o, b) = e {
            img[*o as usize..*o as usize + b.len()].copy_from_slice(b);
        }
    }
    let old_sb = img[..4096].to_vec();
    // Apply through the second sync of the grow commit (nodes, journal).
    let syncs: Vec<usize> = log[start..]
        .iter()
        .enumerate()
        .filter(|(_, e)| matches!(e, Event::Sync))
        .map(|(i, _)| start + i)
        .collect();
    let journal_durable = syncs[1];
    let home_durable = syncs[2];
    for e in &log[start..home_durable] {
        if let Event::Write(o, b) = e {
            img[*o as usize..*o as usize + b.len()].copy_from_slice(b);
        }
    }
    assert!(journal_durable < home_durable);
    // Power cut: every home block reached the disk but block 0.
    img[..4096].copy_from_slice(&old_sb);
    let crashed = MemDisk::from_bytes(img);
    let mut fs = EclipseFS::mount(crashed.clone(), false).unwrap();
    fs.set_clock(clock);
    let root = fs.root_ino();
    // Use the filesystem: new allocations must not land on live blocks.
    for i in 0..40 {
        let ino = fs
            .create(root, &format!("g{i}"), FileKind::Regular, 0o644, 0)
            .unwrap();
        write_all(&mut fs, ino, 0, &pattern(30_000, 100 + i));
        fs.sync().unwrap();
    }
    drop(fs);
    let mut fs = EclipseFS::mount(crashed.clone(), false).unwrap();
    for i in 0..40 {
        let ino = fs.lookup(root, &format!("g{i}")).unwrap();
        assert_eq!(read_all(&mut fs, ino), pattern(30_000, 100 + i), "g{i}");
        let ino = fs.lookup(root, &format!("f{i}")).unwrap();
        assert_eq!(read_all(&mut fs, ino), pattern(20_000, i), "f{i}");
    }
}

/// The grow commit also frees blocks (files unlinked, orphans purged):
/// after the crash the old tree still uses them but the bitmaps say free.
#[test]
fn grow_commit_with_frees_crash_keeps_files() {
    let small = 130 * MIB;
    let big = 300 * MIB;
    let disk = MemDisk::new(small);
    mkfs::format(&*disk, &opts()).unwrap();
    {
        let mut fs = EclipseFS::mount(disk.clone(), false).unwrap();
        fs.set_clock(clock);
        let root = fs.root_ino();
        for i in 0..40 {
            let ino = fs
                .create(root, &format!("f{i}"), FileKind::Regular, 0o644, 0)
                .unwrap();
            write_all(&mut fs, ino, 0, &pattern(20_000, i));
        }
        fs.sync().unwrap();
    }
    let mut base = disk.bytes();
    base.resize(big, 0xA5);
    let rec = Arc::new(Recorder {
        data: Mutex::new(base.clone()),
        log: Mutex::new(Vec::new()),
    });
    let mut fs = EclipseFS::mount(rec.clone(), false).unwrap();
    fs.set_clock(clock);
    // Changes not yet committed that free blocks (as the orphan purge at
    // mount does), committed by the grow.
    let start = rec.log.lock().unwrap().len();
    let root = fs.root_ino();
    for i in 20..40 {
        fs.unlink(root, &format!("f{i}")).unwrap();
    }
    assert_eq!(
        rec.log.lock().unwrap().len(),
        start,
        "unlinks committed early"
    );
    assert!(fs.grow_to_device().unwrap());
    drop(fs);
    let log = rec.log.lock().unwrap().clone();
    // Image as of the mount's own writes.
    let mut img = base.clone();
    for e in &log[..start] {
        if let Event::Write(o, b) = e {
            img[*o as usize..*o as usize + b.len()].copy_from_slice(b);
        }
    }
    let old_sb = img[..4096].to_vec();
    // Apply through the second sync of the grow commit (nodes, journal).
    let syncs: Vec<usize> = log[start..]
        .iter()
        .enumerate()
        .filter(|(_, e)| matches!(e, Event::Sync))
        .map(|(i, _)| start + i)
        .collect();
    let journal_durable = syncs[1];
    let home_durable = syncs[2];
    for e in &log[start..home_durable] {
        if let Event::Write(o, b) = e {
            img[*o as usize..*o as usize + b.len()].copy_from_slice(b);
        }
    }
    assert!(journal_durable < home_durable);
    // Power cut: every home block reached the disk but block 0.
    img[..4096].copy_from_slice(&old_sb);
    let crashed = MemDisk::from_bytes(img);
    let mut fs = EclipseFS::mount(crashed.clone(), false).unwrap();
    fs.set_clock(clock);
    let root = fs.root_ino();
    // Use the filesystem: new allocations must not land on live blocks.
    for i in 0..40 {
        let ino = fs
            .create(root, &format!("g{i}"), FileKind::Regular, 0o644, 0)
            .unwrap();
        write_all(&mut fs, ino, 0, &pattern(30_000, 100 + i));
        fs.sync().unwrap();
    }
    drop(fs);
    let mut fs = EclipseFS::mount(crashed.clone(), false).unwrap();
    for i in 0..40 {
        let ino = fs.lookup(root, &format!("g{i}")).unwrap();
        assert_eq!(read_all(&mut fs, ino), pattern(30_000, 100 + i), "g{i}");
        // Either commit may be the one in force: f20.. gone or intact.
        let ino = match fs.lookup(root, &format!("f{i}")) {
            Err(Error::NotFound) if i >= 20 => continue,
            r => r.unwrap(),
        };
        assert_eq!(read_all(&mut fs, ino), pattern(20_000, i), "f{i}");
    }
}
