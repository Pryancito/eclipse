//! The buffer cache against a disk that records every command.

use super::*;
use alloc::vec;
use lock::Mutex;

/// A RAM disk that counts its writes and can be told to refuse them.
struct Disk {
    bytes: Mutex<Vec<u8>>,
    writes: Mutex<Vec<(u64, usize)>>,
    reads: Mutex<usize>,
    syncs: Mutex<usize>,
    fail_writes: Mutex<bool>,
    /// Run before the first write that lands, then forgotten: what the
    /// rest of the system does while a write-back is on the disk.
    during_write: Mutex<Option<alloc::boxed::Box<dyn FnOnce() + Send>>>,
    /// Run after the first read has taken its bytes, then forgotten: what
    /// the rest of the system does while a read is on the disk, with the
    /// cache's lock let go.
    during_read: Mutex<Option<alloc::boxed::Box<dyn FnOnce() + Send>>>,
}

impl Disk {
    fn new(size: usize) -> Arc<Self> {
        Arc::new(Self {
            bytes: Mutex::new(vec![0u8; size]),
            writes: Mutex::new(Vec::new()),
            reads: Mutex::new(0),
            syncs: Mutex::new(0),
            fail_writes: Mutex::new(false),
            during_write: Mutex::new(None),
            during_read: Mutex::new(None),
        })
    }

    fn at(&self, offset: usize, len: usize) -> Vec<u8> {
        self.bytes.lock()[offset..offset + len].to_vec()
    }
}

impl BlockDevice for Disk {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        *self.reads.lock() += 1;
        let d = self.bytes.lock();
        let o = offset as usize;
        let src = d.get(o..o + buf.len()).ok_or(eclipsefs::Error::Io)?;
        buf.copy_from_slice(src);
        drop(d);
        let hook = self.during_read.lock().take();
        if let Some(hook) = hook {
            hook();
        }
        Ok(())
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<()> {
        if *self.fail_writes.lock() {
            return Err(eclipsefs::Error::Io);
        }
        let hook = self.during_write.lock().take();
        if let Some(hook) = hook {
            hook();
        }
        let mut d = self.bytes.lock();
        let o = offset as usize;
        d.get_mut(o..o + buf.len())
            .ok_or(eclipsefs::Error::Io)?
            .copy_from_slice(buf);
        self.writes.lock().push((offset, buf.len()));
        Ok(())
    }

    fn sync(&self) -> Result<()> {
        *self.syncs.lock() += 1;
        Ok(())
    }

    fn size(&self) -> u64 {
        self.bytes.lock().len() as u64
    }
}

fn pair(size: usize) -> (Arc<Disk>, BufferCache) {
    let disk = Disk::new(size);
    let wb = BufferCache::new(disk.clone() as Arc<dyn BlockDevice>);
    (disk, wb)
}

#[test]
fn writes_wait_for_sync_and_reads_see_them_meanwhile() {
    let (disk, wb) = pair(1 << 20);
    wb.write_at(8192, &[7u8; 4096]).unwrap();
    assert!(
        disk.writes.lock().is_empty(),
        "nothing reaches the disk before sync"
    );
    let mut back = [0u8; 4096];
    wb.read_at(8192, &mut back).unwrap();
    assert_eq!(back, [7u8; 4096]);
    assert_eq!(disk.at(8192, 4096), vec![0u8; 4096]);
    wb.sync().unwrap();
    assert_eq!(disk.at(8192, 4096), vec![7u8; 4096]);
    assert_eq!(*disk.syncs.lock(), 1);
    assert_eq!(wb.dirty_bytes(), 0);
}

#[test]
fn neighbouring_blocks_go_out_as_one_command_in_order() {
    let (disk, wb) = pair(1 << 20);
    // Written backwards and with a gap: blocks 3..=6 and 10.
    for b in [6u64, 10, 4, 3, 5] {
        wb.write_at(b * 4096, &[b as u8; 4096]).unwrap();
    }
    wb.sync().unwrap();
    assert_eq!(
        *disk.writes.lock(),
        vec![(3 * 4096, 4 * 4096), (10 * 4096, 4096)]
    );
    for b in [3u64, 4, 5, 6, 10] {
        assert_eq!(disk.at(b as usize * 4096, 4096), vec![b as u8; 4096]);
    }
}

#[test]
fn a_long_run_is_split_at_run_max() {
    let (disk, wb) = pair(4 << 20);
    for at in (0..RUN_MAX + 8192).step_by(8192) {
        wb.write_at(at as u64, &[1u8; 8192]).unwrap();
    }
    wb.sync().unwrap();
    assert_eq!(
        *disk.writes.lock(),
        vec![(0, RUN_MAX), (RUN_MAX as u64, 8192)]
    );
}

#[test]
fn a_write_of_a_whole_run_goes_straight_to_the_disk_over_what_it_replaces() {
    let (disk, wb) = pair(4 << 20);
    wb.write_at(4096, &[1u8; 4096]).unwrap();
    wb.write_at(RUN_MAX as u64 + 4096, &[2u8; 4096]).unwrap();
    wb.write_at(0, &vec![3u8; RUN_MAX]).unwrap();
    assert_eq!(*disk.writes.lock(), vec![(0, RUN_MAX)], "at once, alone");
    assert_eq!(wb.dirty_bytes(), 4096, "the block it covered is gone");
    wb.sync().unwrap();
    assert_eq!(disk.at(0, RUN_MAX), vec![3u8; RUN_MAX]);
    assert_eq!(disk.at(RUN_MAX + 4096, 4096), vec![2u8; 4096]);
}

#[test]
fn a_partial_block_keeps_the_rest_of_what_the_disk_holds() {
    let (disk, wb) = pair(1 << 20);
    disk.bytes.lock()[4096..8192].fill(9);
    wb.write_at(4096 + 100, &[1u8; 50]).unwrap();
    // Reads spanning buffered and unbuffered blocks.
    let mut back = vec![0u8; 3 * 4096];
    wb.read_at(0, &mut back).unwrap();
    let mut want = vec![0u8; 3 * 4096];
    want[4096..8192].fill(9);
    want[4196..4246].fill(1);
    assert_eq!(back, want);
    wb.sync().unwrap();
    assert_eq!(disk.at(0, 3 * 4096), want);
}

#[test]
fn past_the_limit_the_buffer_is_written_out_without_a_sync() {
    let (disk, wb) = pair(64 << 20);
    let chunk = vec![3u8; 1 << 16];
    for i in 0..(DIRTY_LIMIT >> 16) {
        wb.write_at((i << 16) as u64, &chunk).unwrap();
    }
    assert!(disk.writes.lock().is_empty());
    assert_eq!(wb.dirty_bytes(), DIRTY_LIMIT);
    wb.write_at(DIRTY_LIMIT as u64, &chunk).unwrap();
    assert!(
        !disk.writes.lock().is_empty(),
        "the limit wrote the buffer out"
    );
    assert_eq!(*disk.syncs.lock(), 0, "without a device flush");
    assert_eq!(wb.dirty_bytes(), 1 << 16);
}

#[test]
fn a_refused_write_stays_buffered_and_goes_out_at_the_next_sync() {
    let (disk, wb) = pair(1 << 20);
    wb.write_at(0, &[5u8; 4096]).unwrap();
    wb.write_at(8 * 4096, &[6u8; 4096]).unwrap();
    *disk.fail_writes.lock() = true;
    assert_eq!(wb.sync(), Err(eclipsefs::Error::Io));
    let mut back = [0u8; 4096];
    wb.read_at(8 * 4096, &mut back).unwrap();
    assert_eq!(back, [6u8; 4096], "still readable");
    *disk.fail_writes.lock() = false;
    wb.sync().unwrap();
    assert_eq!(disk.at(0, 4096), vec![5u8; 4096]);
    assert_eq!(disk.at(8 * 4096, 4096), vec![6u8; 4096]);
}

#[test]
fn the_ragged_end_of_the_device_is_written_through_after_the_buffer() {
    let (disk, wb) = pair(3 * 4096 + 512);
    wb.write_at(2 * 4096, &[1u8; 4096]).unwrap();
    wb.write_at(2 * 4096 + 2048, &[2u8; 2048 + 512]).unwrap();
    // The second write reaches past the last whole block: buffer first,
    // then it, so it lands on top.
    assert_eq!(disk.at(2 * 4096, 2048), vec![1u8; 2048]);
    assert_eq!(disk.at(2 * 4096 + 2048, 2048 + 512), vec![2u8; 2048 + 512]);
    assert_eq!(wb.dirty_bytes(), 0);
}

#[test]
fn dropping_it_writes_what_is_left() {
    let (disk, wb) = pair(1 << 20);
    wb.write_at(4096, &[4u8; 4096]).unwrap();
    drop(wb);
    assert_eq!(disk.at(4096, 4096), vec![4u8; 4096]);
}

/// Random writes, reads and syncs against a plain byte array.
#[test]
fn random_traffic_reads_like_a_plain_disk() {
    const SIZE: usize = 2 << 20;
    let (disk, wb) = pair(SIZE);
    let mut model = vec![0u8; SIZE];
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut next = |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };
    for round in 0..3000u32 {
        let off = next(SIZE as u64 - 1) as usize;
        let len = if next(20) == 0 {
            min(SIZE - off, RUN_MAX + 4096)
        } else {
            1 + next(min(SIZE - off, 3 * 4096) as u64) as usize
        };
        match next(12) {
            10 | 11 => {
                wb.write_back(next(3) as usize * 4096 * 8).unwrap();
            }
            0..=5 => {
                let byte = round as u8;
                wb.write_at(off as u64, &vec![byte; len]).unwrap();
                model[off..off + len].fill(byte);
            }
            6..=8 => {
                let mut back = vec![0u8; len];
                wb.read_at(off as u64, &mut back).unwrap();
                assert_eq!(back, model[off..off + len], "round {}", round);
            }
            _ => {
                wb.sync().unwrap();
                assert_eq!(*disk.bytes.lock(), model, "round {}", round);
            }
        }
    }
    wb.sync().unwrap();
    assert_eq!(*disk.bytes.lock(), model);
}

/// A fresh EclipseFS on a counting disk, mounted through the buffer with
/// commits on a clock that never moves (so only `sync` and `fsync` write).
fn mounted(size: usize) -> (Arc<Disk>, eclipsefs::EclipseFS) {
    let disk = Disk::new(size);
    let opts = eclipsefs::mkfs::MkfsOptions {
        label: "WB".into(),
        fsid: [3; 16],
        chunk_uuid: [0; 16],
        dev_uuid: [0; 16],
        subvol_uuid: [0; 16],
        now: (1_700_000_000, 0),
    };
    eclipsefs::mkfs::format(&*disk, &opts).unwrap();
    disk.writes.lock().clear();
    let wb: Arc<dyn BlockDevice> = Arc::new(BufferCache::new(disk.clone() as Arc<dyn BlockDevice>));
    let mut fs = eclipsefs::EclipseFS::mount(wb, false).unwrap();
    fs.set_clock(|| (1_700_000_000, 0));
    fs.set_commit_interval(Some(5));
    disk.writes.lock().clear();
    (disk, fs)
}

#[test]
fn unpacking_many_small_files_touches_the_disk_only_at_the_commit() {
    let (disk, mut fs) = mounted(64 << 20);
    let root = fs.root_ino();
    for i in 0..300u32 {
        let ino = fs
            .create(
                root,
                &alloc::format!("f{i}"),
                eclipsefs::FileKind::Regular,
                0o644,
                0,
            )
            .unwrap();
        fs.write(ino, 0, &[i as u8; 3000]).unwrap();
    }
    assert_eq!(
        disk.writes.lock().len(),
        0,
        "300 files, no device command yet"
    );
    fs.sync().unwrap();
    let commands = disk.writes.lock().len();
    assert!(commands < 40, "the commit wrote {} commands", commands);

    // A fresh mount straight on the disk sees every file.
    drop(fs);
    let mut again =
        eclipsefs::EclipseFS::mount(disk.clone() as Arc<dyn BlockDevice>, true).unwrap();
    again.check().unwrap();
    let root = again.root_ino();
    for i in [0u32, 150, 299] {
        let ino = again.lookup(root, &alloc::format!("f{i}")).unwrap();
        let mut back = [0u8; 3000];
        assert_eq!(again.read(ino, 0, &mut back).unwrap(), 3000);
        assert_eq!(back, [i as u8; 3000]);
    }
}

#[test]
fn fsync_puts_the_file_on_the_disk_before_it_returns() {
    let (disk, mut fs) = mounted(64 << 20);
    let root = fs.root_ino();
    let ino = fs
        .create(root, "kept", eclipsefs::FileKind::Regular, 0o644, 0)
        .unwrap();
    fs.sync().unwrap();
    fs.write(ino, 0, &[8u8; 10_000]).unwrap();
    fs.fsync(ino).unwrap();
    // The disk as a crash would leave it now, buffer and all lost.
    let image = disk.bytes.lock().clone();
    let crashed = Disk::new(0);
    *crashed.bytes.lock() = image;
    let mut after = eclipsefs::EclipseFS::mount(crashed as Arc<dyn BlockDevice>, false).unwrap();
    let root = after.root_ino();
    let ino = after.lookup(root, "kept").unwrap();
    let mut back = vec![0u8; 10_000];
    assert_eq!(after.read(ino, 0, &mut back).unwrap(), 10_000);
    assert_eq!(back, vec![8u8; 10_000]);
}

#[test]
fn a_block_read_twice_comes_from_memory_the_second_time() {
    let (disk, wb) = pair(1 << 20);
    disk.bytes.lock()[4096..3 * 4096].fill(4);
    let mut back = vec![0u8; 2 * 4096];
    wb.read_at(4096, &mut back).unwrap();
    assert_eq!(*disk.reads.lock(), 1);
    assert_eq!(wb.kept_bytes(), 2 * 4096);
    // Unaligned, inside the kept blocks.
    let mut part = [0u8; 100];
    wb.read_at(4096 + 4000, &mut part).unwrap();
    assert_eq!(part, [4u8; 100]);
    wb.read_at(4096, &mut back).unwrap();
    assert_eq!(*disk.reads.lock(), 1, "no second trip to the disk");
    assert_eq!(back, vec![4u8; 2 * 4096]);
}

#[test]
fn only_whole_blocks_of_a_read_are_kept() {
    let (disk, wb) = pair(1 << 20);
    let mut back = vec![0u8; 4096];
    wb.read_at(100, &mut back).unwrap();
    assert_eq!(wb.kept_bytes(), 0, "neither block is whole in the read");
    wb.read_at(100, &mut back).unwrap();
    assert_eq!(*disk.reads.lock(), 2);
}

#[test]
fn a_write_replaces_the_kept_copy() {
    let (disk, wb) = pair(1 << 20);
    let mut back = vec![0u8; 4096];
    wb.read_at(0, &mut back).unwrap();
    wb.write_at(10, &[9u8; 20]).unwrap();
    assert_eq!(wb.kept_bytes(), 0, "the kept copy became the buffered one");
    assert_eq!(*disk.reads.lock(), 1, "the partial write needed no read");
    wb.read_at(0, &mut back).unwrap();
    let mut want = vec![0u8; 4096];
    want[10..30].fill(9);
    assert_eq!(back, want);
    wb.sync().unwrap();
    assert_eq!(wb.kept_bytes(), 4096, "on the disk now, and kept");
    wb.read_at(0, &mut back).unwrap();
    assert_eq!(back, want);
    assert_eq!(*disk.reads.lock(), 1);
}

#[test]
fn a_long_write_replaces_what_it_covers_and_is_kept() {
    let (disk, wb) = pair(4 << 20);
    let mut back = vec![0u8; RUN_MAX];
    wb.read_at(0, &mut back).unwrap();
    wb.mark_verified(0, &back);
    assert_eq!(wb.kept_bytes(), RUN_MAX);
    wb.write_at(0, &vec![7u8; RUN_MAX]).unwrap();
    assert_eq!(
        disk.at(0, RUN_MAX),
        vec![7u8; RUN_MAX],
        "straight to the disk"
    );
    assert_eq!(wb.kept_bytes(), RUN_MAX, "and kept, the new bytes");
    assert!(!wb.read_verified(0, &mut back).unwrap(), "unchecked again");
    assert_eq!(back, vec![7u8; RUN_MAX]);
    assert_eq!(*disk.reads.lock(), 1, "read back from memory");
}

#[test]
fn a_long_write_keeps_no_more_than_the_limit() {
    let disk = Disk::new(8 << 20);
    let wb = BufferCache::with_limit(disk.clone() as Arc<dyn BlockDevice>, 2 * RUN_MAX);
    for i in 0..4u64 {
        wb.write_at(i * RUN_MAX as u64, &vec![i as u8; RUN_MAX])
            .unwrap();
    }
    assert_eq!(wb.kept_bytes(), 2 * RUN_MAX);
    let mut back = vec![0u8; RUN_MAX];
    wb.read_at(3 * RUN_MAX as u64, &mut back).unwrap();
    assert_eq!(back, vec![3u8; RUN_MAX], "the newest are the ones kept");
    assert_eq!(*disk.reads.lock(), 0);
}

#[test]
fn one_long_read_does_not_push_out_what_is_read_again_and_again() {
    let size = CLEAN_LIMIT + (8 << 20);
    let disk = Disk::new(size + (1 << 20));
    let wb = BufferCache::with_limit(disk.clone() as Arc<dyn BlockDevice>, CLEAN_LIMIT);
    let mut hot = vec![0u8; 1 << 20];
    // Read twice: protected.
    wb.read_at(0, &mut hot).unwrap();
    wb.read_at(0, &mut hot).unwrap();
    // A read of more than the whole cache, once.
    let mut chunk = vec![0u8; 1 << 20];
    let mut at = 1 << 20;
    while at + (1 << 20) <= size {
        wb.read_at(at as u64, &mut chunk).unwrap();
        at += 1 << 20;
    }
    assert!(wb.kept_bytes() <= CLEAN_LIMIT, "bounded");
    let before = *disk.reads.lock();
    wb.read_at(0, &mut hot).unwrap();
    assert_eq!(*disk.reads.lock(), before, "the hot megabyte is still kept");
}

#[test]
fn the_shrinker_gives_kept_blocks_back() {
    let (_disk, wb) = pair(4 << 20);
    let mut back = vec![0u8; 2 << 20];
    wb.read_at(0, &mut back).unwrap();
    assert!((SHRINKER.count)() >= 2 << 20);
    // One cache at a time: the other tests' caches are in the same
    // registry.
    assert_eq!(shrink_one(&wb.state, 4096), 4096, "as much as asked");
    assert_eq!(wb.kept_bytes(), (2 << 20) - 4096);
    assert_eq!(shrink_one(&wb.state, usize::MAX), (2 << 20) - 4096);
    assert_eq!(wb.kept_bytes(), 0);
    // Still reads right, from the disk.
    wb.read_at(0, &mut back).unwrap();
    assert_eq!(back, vec![0u8; 2 << 20]);
}

#[test]
fn a_busy_cache_is_passed_over_by_the_shrinker() {
    let (_disk, wb) = pair(1 << 20);
    let mut back = vec![0u8; 4096];
    wb.read_at(0, &mut back).unwrap();
    let held = wb.state.lock();
    assert_eq!(shrink_one(&wb.state, usize::MAX), 0);
    drop(held);
    assert_eq!(wb.kept_bytes(), 4096);
}

/// Under the low watermark the cache stops taking frames: a block to keep
/// reuses the oldest one read only once, and with none of those it is not
/// kept at all, rather than pushing out a block read twice. It used to grow
/// down to the kernel's own reserve, half the machine at most, while the
/// processes were left to the OOM killer.
#[test]
fn with_memory_low_the_cache_recycles_and_does_not_grow() {
    let (_disk, wb) = pair(1 << 20);
    let mut back = vec![0u8; 2 * 4096];
    wb.read_at(0, &mut back).unwrap(); // blocks 0, 1: probation
    let mut st = wb.state.lock();
    let before = st.kept.len();
    assert!(st.room_with(true).is_some(), "the oldest block is reused");
    assert_eq!(st.kept.len(), before - 1, "it was taken out, not copied");
    assert!(!st.kept.contains_key(&0), "the oldest went first");
    // Block 1 read again is protected: nothing left that was read once.
    let mut one = [0u8; 16];
    st.hit(1, 0, &mut one);
    assert!(
        st.room_with(true).is_none(),
        "a block read twice was recycled"
    );
    assert_eq!(st.kept.len(), 1);
    // With memory to spare it grows again.
    let fresh = st.room_with(false);
    assert!(fresh.is_some());
    assert_eq!(st.kept.len(), 1, "a new block is not taken from the kept");
}

/// Blocks `first..first + n` written with `byte`, one block a call.
fn fill(wb: &BufferCache, first: u64, n: u64, byte: u8) {
    for b in first..first + n {
        wb.write_at(b * 4096, &[byte; 4096]).unwrap();
    }
}

#[test]
fn a_write_back_writes_long_runs_and_leaves_scattered_blocks_for_the_commit() {
    let (disk, wb) = pair(4 << 20);
    fill(&wb, 0, EARLY_RUN, 1);
    for b in [100u64, 102, 104] {
        wb.write_at(b * 4096, &[2u8; 4096]).unwrap();
    }
    wb.write_back(0).unwrap();
    assert_eq!(*disk.writes.lock(), vec![(0, EARLY_RUN as usize * 4096)]);
    assert_eq!(*disk.syncs.lock(), 0, "a write-back flushes nothing");
    assert_eq!(wb.dirty_bytes(), 3 * 4096, "the scattered ones wait");
    assert_eq!(
        wb.kept_bytes(),
        EARLY_RUN as usize * 4096,
        "and the run is kept"
    );
    wb.sync().unwrap();
    assert_eq!(disk.at(100 * 4096, 4096), vec![2u8; 4096]);
}

#[test]
fn a_write_back_waits_until_more_than_asked_is_buffered() {
    let (disk, wb) = pair(4 << 20);
    fill(&wb, 0, EARLY_RUN, 1);
    wb.write_back(EARLY_RUN as usize * 4096).unwrap();
    assert!(disk.writes.lock().is_empty());
    fill(&wb, EARLY_RUN, 1, 1);
    wb.write_back(EARLY_RUN as usize * 4096).unwrap();
    assert_eq!(disk.writes.lock().len(), 1);
}

#[test]
fn reads_and_writes_go_on_while_a_write_back_is_on_the_disk() {
    let disk = Disk::new(4 << 20);
    let wb = Arc::new(BufferCache::new(disk.clone() as Arc<dyn BlockDevice>));
    fill(&wb, 0, EARLY_RUN, 1);
    let during = Arc::downgrade(&wb);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let saw = seen.clone();
    *disk.during_write.lock() = Some(alloc::boxed::Box::new(move || {
        let wb = during.upgrade().unwrap();
        // The block being written reads as what is being written.
        let mut b0 = vec![0u8; 4096];
        wb.read_at(0, &mut b0).unwrap();
        saw.lock().push(b0[0]);
        // A partial write of it starts from that copy, not the disk.
        wb.write_at(10, &[2u8; 5]).unwrap();
        // Something else, from the disk.
        let mut far = vec![9u8; 4096];
        wb.read_at(1 << 20, &mut far).unwrap();
        saw.lock().push(far[0]);
    }));
    wb.write_back(0).unwrap();
    assert_eq!(*seen.lock(), vec![1, 0]);
    // On the disk, the copy that was written; in the cache, the newer one.
    assert_eq!(disk.at(0, 4096), vec![1u8; 4096]);
    let mut b0 = vec![0u8; 4096];
    wb.read_at(0, &mut b0).unwrap();
    let mut want = vec![1u8; 4096];
    want[10..15].fill(2);
    assert_eq!(b0, want);
    assert_eq!(
        wb.dirty_bytes(),
        4096,
        "the newer copy waits for the next sync"
    );
    wb.sync().unwrap();
    assert_eq!(disk.at(0, 4096), want);
    // Every other block of the run landed and is kept.
    let mut rest = vec![0u8; (EARLY_RUN as usize - 1) * 4096];
    let reads = *disk.reads.lock();
    wb.read_at(4096, &mut rest).unwrap();
    assert_eq!(rest, vec![1u8; rest.len()]);
    assert_eq!(*disk.reads.lock(), reads);
}

#[test]
fn a_refused_write_back_is_buffered_again() {
    let (disk, wb) = pair(4 << 20);
    fill(&wb, 0, EARLY_RUN, 3);
    *disk.fail_writes.lock() = true;
    assert_eq!(wb.write_back(0), Err(eclipsefs::Error::Io));
    assert_eq!(wb.dirty_bytes(), EARLY_RUN as usize * 4096);
    let mut b = vec![0u8; 4096];
    wb.read_at(5 * 4096, &mut b).unwrap();
    assert_eq!(b, vec![3u8; 4096]);
    *disk.fail_writes.lock() = false;
    wb.sync().unwrap();
    assert_eq!(disk.at(5 * 4096, 4096), vec![3u8; 4096]);
}

#[test]
fn a_sync_during_a_write_back_waits_for_it() {
    // `sync` takes the disk after the write-back: what it flushes lands
    // after what the write-back was writing.
    let disk = Disk::new(4 << 20);
    let wb = Arc::new(BufferCache::new(disk.clone() as Arc<dyn BlockDevice>));
    fill(&wb, 0, EARLY_RUN, 1);
    let during = Arc::downgrade(&wb);
    *disk.during_write.lock() = Some(alloc::boxed::Box::new(move || {
        let wb = during.upgrade().unwrap();
        wb.write_at(0, &[2u8; 4096]).unwrap();
        // Another write-back now finds the disk busy and does nothing.
        wb.write_back(0).unwrap();
    }));
    wb.write_back(0).unwrap();
    wb.sync().unwrap();
    assert_eq!(disk.at(0, 4096), vec![2u8; 4096], "the newer copy last");
}

#[test]
fn only_a_block_checked_since_it_was_kept_reads_as_verified() {
    let (disk, wb) = pair(1 << 20);
    disk.bytes.lock()[0..2 * 4096].fill(5);
    let mut back = vec![0u8; 2 * 4096];
    assert!(
        !wb.read_verified(0, &mut back).unwrap(),
        "read from the disk"
    );
    assert!(
        !wb.read_verified(0, &mut back).unwrap(),
        "kept, not checked yet"
    );
    // Bytes that are not what is kept vouch for nothing.
    let mut other = back.clone();
    other[4096] = 6;
    wb.mark_verified(0, &other);
    assert!(!wb.read_verified(0, &mut back).unwrap(), "block 1 differs");
    assert!(
        wb.read_verified(0, &mut back[..4096]).unwrap(),
        "block 0 matched"
    );
    wb.mark_verified(0, &back);
    let reads = *disk.reads.lock();
    assert!(wb.read_verified(0, &mut back).unwrap());
    assert_eq!(back, vec![5u8; 2 * 4096]);
    assert_eq!(*disk.reads.lock(), reads, "from memory");
    // Unaligned reads are never answered as verified.
    assert!(!wb.read_verified(100, &mut back[..4096]).unwrap());
}

#[test]
fn a_written_block_is_checked_again_once_on_the_disk() {
    let (_disk, wb) = pair(1 << 20);
    let mut back = vec![0u8; 4096];
    wb.read_at(0, &mut back).unwrap();
    wb.mark_verified(0, &back);
    assert!(wb.read_verified(0, &mut back).unwrap());
    wb.write_at(0, &[1u8; 4096]).unwrap();
    assert!(
        !wb.read_verified(0, &mut back).unwrap(),
        "buffered, unchecked"
    );
    assert_eq!(back, vec![1u8; 4096]);
    wb.sync().unwrap();
    assert!(!wb.read_verified(0, &mut back).unwrap(), "kept, unchecked");
    wb.mark_verified(0, &back);
    assert!(wb.read_verified(0, &mut back).unwrap());
}

/// A data block rotting on the disk while the cache keeps a copy it
/// checked is not seen (as with Linux's page cache), but a copy kept and
/// not checked yet is caught at its first read, and every read after.
#[test]
fn a_bad_block_read_into_the_cache_fails_its_check_every_time() {
    let (disk, mut fs) = mounted(64 << 20);
    let root = fs.root_ino();
    let ino = fs
        .create(root, "f", eclipsefs::FileKind::Regular, 0o644, 0)
        .unwrap();
    fs.write(ino, 0, &[3u8; 8192]).unwrap();
    fs.sync().unwrap();
    drop(fs);
    // Find the file's blocks on the disk and flip a byte in the second.
    let at = {
        let d = disk.bytes.lock();
        d.windows(8192)
            .step_by(4096)
            .position(|w| w.iter().all(|&b| b == 3))
            .unwrap()
            * 4096
    };
    disk.bytes.lock()[at + 4096 + 7] ^= 0xff;
    let wb: Arc<dyn BlockDevice> = Arc::new(BufferCache::new(disk.clone() as Arc<dyn BlockDevice>));
    let mut fs = eclipsefs::EclipseFS::mount(wb, false).unwrap();
    let ino = fs.lookup(fs.root_ino(), "f").unwrap();
    let mut back = vec![0u8; 8192];
    for _ in 0..3 {
        assert_eq!(
            fs.read(ino, 0, &mut back).err(),
            Some(eclipsefs::Error::Corrupt("data checksum"))
        );
        assert!(matches!(
            fs.read_shared(ino, 0, &mut back),
            Ok(None) | Err(_)
        ));
    }
    // The good block alone reads, from memory and checked once.
    assert_eq!(fs.read(ino, 0, &mut back[..4096]).unwrap(), 4096);
    assert_eq!(back[..4096], [3u8; 4096]);
}

/// Every test above is written in terms of these, so their values
/// themselves are measured nowhere else: the header promises 16 MiB of
/// writes waiting, runs of 64 KiB written ahead of a commit, 1 MiB in one
/// device command, and half the machine's memory kept for reads, never
/// under 128 MiB.
#[test]
fn the_limits_are_the_ones_the_header_promises() {
    assert_eq!(DIRTY_LIMIT, 16 * 1024 * 1024);
    assert_eq!(EARLY_RUN * BLOCK as u64, 64 * 1024);
    assert_eq!(RUN_MAX, 1024 * 1024);
    assert_eq!(CLEAN_LIMIT, 128 * 1024 * 1024);
    let (_, total) = kernel_hal::mem::memory_usage();
    assert!(clean_limit() >= CLEAN_LIMIT, "never under the floor");
    assert!(clean_limit() >= total / 2, "half the machine");
}

/// The two segments of the LRU: a block read a second time leaves
/// probation, and the protected segment holds at most three quarters of the
/// cache, the oldest of it going back to probation as its newest, so that
/// one long read still passes through probation alone.
#[test]
fn a_block_read_twice_moves_to_the_protected_half_which_is_three_quarters_at_most() {
    let disk = Disk::new(16 * 4096);
    let wb = BufferCache::with_limit(disk.clone() as Arc<dyn BlockDevice>, 8 * 4096);
    let mut back = vec![0u8; 8 * 4096];
    wb.read_at(0, &mut back).unwrap();
    let mut st = wb.state.lock();
    assert_eq!(st.probation.len(), 8, "read once: probation");
    assert!(st.protected.is_empty());
    let mut one = [0u8; 16];
    st.hit(0, 0, &mut one);
    assert!(st.kept.get(&0).unwrap().protected, "read twice: protected");
    assert_eq!((st.protected.len(), st.probation.len()), (1, 7));
    for b in 1..7u64 {
        st.hit(b, 0, &mut one);
    }
    assert_eq!(st.protected.len(), 8 / 4 * 3, "three quarters at most");
    assert!(
        !st.kept.get(&0).unwrap().protected,
        "the oldest of the protected went back"
    );
    assert_eq!(st.probation.values().next_back(), Some(&0), "as its newest");
    assert_eq!(
        st.probation.values().next(),
        Some(&7),
        "the block read once is still the first to go"
    );
    // Keeping a block that is already kept replaces it, its LRU entry and
    // all: one entry a block, whichever segment it was in.
    let data = st.room_with(false).unwrap();
    st.keep(1, data);
    assert_eq!(st.probation.len() + st.protected.len(), st.kept.len());
}

/// What the shrinker tells the kernel, and what it takes when the kernel
/// asks: the count is every mount's kept blocks, and a scan gives back what
/// it was asked for and no more, however many mounts it walks.
#[test]
fn the_shrinker_counts_what_is_kept_and_frees_no_more_than_it_was_asked() {
    let (_d1, wb1) = pair(4 << 20);
    let (_d2, wb2) = pair(4 << 20);
    let mut one = vec![0u8; 4096];
    wb1.read_at(0, &mut one).unwrap();
    let mut four = vec![0u8; 4 * 4096];
    wb2.read_at(0, &mut four).unwrap();
    let mine = CACHES
        .lock()
        .iter()
        .filter_map(Weak::upgrade)
        .filter(|c| Arc::ptr_eq(c, &wb1.state) || Arc::ptr_eq(c, &wb2.state))
        .count();
    assert_eq!(mine, 2, "a new mount does not unregister the older");
    let (_, total) = kernel_hal::mem::memory_usage();
    assert!(
        (SHRINKER.count)() >= 5 * 4096,
        "the blocks these two keep are counted"
    );
    assert!(
        (SHRINKER.count)() <= total,
        "and it is bytes that exist: a count that only ever went down          wrapped round instead"
    );
    assert!(
        (SHRINKER.scan)(2 * 4096) <= 2 * 4096,
        "two blocks asked, two given back, not a cache's worth each"
    );
}

/// Blocks about to be written are forgotten to the last one, and the
/// generation moves, which is what makes a read that let go of the lock
/// read again.
#[test]
fn forgetting_written_blocks_takes_the_last_one_and_moves_the_generation() {
    let (_disk, wb) = pair(1 << 20);
    let mut back = vec![0u8; 4 * 4096];
    wb.read_at(0, &mut back).unwrap();
    let mut st = wb.state.lock();
    let gen = st.gen;
    st.written(1, 3);
    assert!(st.gen > gen, "the disk changed under whoever is reading");
    assert_eq!(
        st.kept.keys().copied().collect::<Vec<_>>(),
        vec![0],
        "block 3 is written too"
    );
    assert_eq!(st.probation.len(), 1, "and its LRU entry went with it");
}

/// A read lets go of the lock while the disk has it. A write that lands on
/// the disk meanwhile (one long enough to go straight there) is not
/// buffered, so there is nothing to lay over the bytes read: the read is
/// done again, holding the lock this time.
#[test]
fn a_read_reads_again_when_the_disk_changed_while_it_let_go_of_the_lock() {
    let disk = Disk::new(4 << 20);
    let wb = Arc::new(BufferCache::new(disk.clone() as Arc<dyn BlockDevice>));
    let during = Arc::downgrade(&wb);
    *disk.during_read.lock() = Some(alloc::boxed::Box::new(move || {
        let wb = during.upgrade().unwrap();
        wb.write_at(0, &vec![6u8; RUN_MAX]).unwrap();
    }));
    let mut back = vec![0u8; RUN_MAX];
    wb.read_at(0, &mut back).unwrap();
    assert_eq!(back, vec![6u8; RUN_MAX], "what the disk holds now");
}

/// While a write-back is on the disk, a block written anew is the newest
/// copy of it, over the one in flight; and a read the cache cannot answer
/// out of memory finds the disk without what is in flight, which is laid
/// over it.
#[test]
fn the_newest_copy_of_a_block_is_the_one_read_during_a_write_back() {
    let disk = Disk::new(4 << 20);
    let wb = Arc::new(BufferCache::new(disk.clone() as Arc<dyn BlockDevice>));
    fill(&wb, 0, EARLY_RUN, 1);
    let during = Arc::downgrade(&wb);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let saw = seen.clone();
    *disk.during_write.lock() = Some(alloc::boxed::Box::new(move || {
        let wb = during.upgrade().unwrap();
        wb.write_at(0, &[5u8; 4096]).unwrap();
        let mut b0 = vec![0u8; 4096];
        wb.read_at(0, &mut b0).unwrap();
        saw.lock().push(b0[0]);
        // The last block of the run, with the one after it, which is
        // nowhere in memory: this read goes to the disk.
        let mut span = vec![0u8; 2 * 4096];
        wb.read_at((EARLY_RUN - 1) * 4096, &mut span).unwrap();
        saw.lock().push(span[0]);
        saw.lock().push(span[4096]);
    }));
    wb.write_back(0).unwrap();
    assert_eq!(*seen.lock(), vec![5, 1, 0]);
    assert!(
        !wb.state.lock().kept.contains_key(&0),
        "the block written anew is not kept as the copy that landed"
    );
    assert_eq!(wb.dirty_bytes(), 4096);
    wb.sync().unwrap();
    assert_eq!(disk.at(0, 4096), vec![5u8; 4096], "the newer copy last");
}

/// A check vouches for the whole blocks inside it and for nothing else, and
/// a read that is not whole blocks is never answered out of memory
/// unchecked.
#[test]
fn a_check_vouches_for_the_whole_blocks_inside_it_alone() {
    let (disk, wb) = pair(4 * 4096);
    disk.bytes.lock().fill(5);
    let mut back = vec![0u8; 4 * 4096];
    assert!(!wb.read_verified(0, &mut back).unwrap(), "from the disk");
    // From inside block 0 to the end of block 2: blocks 1 and 2 are whole
    // in it, block 0 is not.
    wb.mark_verified(100, &back[100..3 * 4096]);
    assert!(
        !wb.read_verified(0, &mut back[..4096]).unwrap(),
        "block 0 was only part of the check"
    );
    assert!(wb.read_verified(4096, &mut back[..2 * 4096]).unwrap());
    // The last whole block of the device is read as verified like any
    // other.
    wb.mark_verified(3 * 4096, &back[..4096]);
    assert!(wb.read_verified(3 * 4096, &mut back[..4096]).unwrap());
    // A length that is not whole blocks is read as it is, unchecked: the
    // bytes past the last whole block of it are read too.
    wb.mark_verified(0, &back[..4096]);
    back.fill(0);
    assert!(!wb.read_verified(0, &mut back[..4096 + 7]).unwrap());
    assert_eq!(back[..4096 + 7], vec![5u8; 4096 + 7][..]);
}

/// A block that landed on the disk is kept as the newest in probation, and
/// the cache holds no more than its limit while it keeps them.
#[test]
fn the_blocks_a_write_back_lands_are_kept_up_to_the_limit() {
    let disk = Disk::new(4 << 20);
    let wb = BufferCache::with_limit(disk.clone() as Arc<dyn BlockDevice>, 2 * 4096);
    fill(&wb, 0, EARLY_RUN, 1);
    wb.write_back(0).unwrap();
    assert_eq!(wb.dirty_bytes(), 0, "the run landed");
    assert_eq!(wb.kept_bytes(), 2 * 4096, "and no more than the limit");
}

/// A commit the disk refuses (generic/484, `dm-error` for a while) keeps
/// everything in the buffer: once the disk works again the next commit
/// goes through, and a fresh mount sees the file.
#[test]
fn a_commit_the_disk_refused_goes_through_once_it_works_again() {
    let (disk, mut fs) = mounted(64 << 20);
    let root = fs.root_ino();
    let ino = fs
        .create(root, "f", eclipsefs::FileKind::Regular, 0o644, 0)
        .unwrap();
    fs.write(ino, 0, &[0x5a; 20000]).unwrap();
    *disk.fail_writes.lock() = true;
    assert!(fs.sync().is_err());
    *disk.fail_writes.lock() = false;
    fs.sync().unwrap();
    drop(fs);
    let mut again =
        eclipsefs::EclipseFS::mount(disk.clone() as Arc<dyn BlockDevice>, true).unwrap();
    again.check().unwrap();
    let ino = again.lookup(again.root_ino(), "f").unwrap();
    let mut back = [0u8; 20000];
    assert_eq!(again.read(ino, 0, &mut back).unwrap(), 20000);
    assert!(back.iter().all(|&b| b == 0x5a));
}
