#![cfg(feature = "std")]
//! A disk that refuses writes for a while and then works again, under the
//! same mount (a cable that comes back, `dm-error` swapped in and out as
//! generic/250 does). Whatever the refused write was, the filesystem that
//! goes on afterwards must be whole, and a file must hold either what it
//! had or what a write that reported success put there.

mod common;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use common::*;
use eclipsefs::cowfmt::FALLOC_FL_KEEP_SIZE;
use eclipsefs::device::BlockDevice;
use eclipsefs::{mkfs, EclipseFS, Error, FileKind, Result};

/// A RAM disk behind a write-back buffer, as the kernel mounts EclipseFS:
/// writes wait in memory until `sync`, which is where a refusing disk is
/// found out. `refuse_writes` makes `write_at` itself fail instead.
struct Flaky {
    disk: Arc<MemDisk>,
    buffered: Mutex<BTreeMap<u64, Vec<u8>>>,
    refusing: AtomicBool,
    refuse_writes: AtomicBool,
}

impl Flaky {
    fn new(disk: Arc<MemDisk>) -> Arc<Self> {
        Arc::new(Self {
            disk,
            buffered: Mutex::new(BTreeMap::new()),
            refusing: AtomicBool::new(false),
            refuse_writes: AtomicBool::new(false),
        })
    }
}

impl BlockDevice for Flaky {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        self.disk.read_at(offset, buf)?;
        for (&at, data) in self.buffered.lock().unwrap().iter() {
            let (s, e) = (
                at.max(offset),
                (at + data.len() as u64).min(offset + buf.len() as u64),
            );
            if s < e {
                buf[(s - offset) as usize..(e - offset) as usize]
                    .copy_from_slice(&data[(s - at) as usize..(e - at) as usize]);
            }
        }
        Ok(())
    }
    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<()> {
        if self.refuse_writes.load(Ordering::SeqCst) {
            return Err(Error::Io);
        }
        // Block-sized pieces, so that a later write replaces an earlier one.
        let mut b = self.buffered.lock().unwrap();
        for (i, piece) in buf.chunks(4096).enumerate() {
            b.insert(offset + i as u64 * 4096, piece.to_vec());
        }
        Ok(())
    }
    fn sync(&self) -> Result<()> {
        if self.refusing.load(Ordering::SeqCst) {
            return Err(Error::Io);
        }
        for (at, data) in core::mem::take(&mut *self.buffered.lock().unwrap()) {
            self.disk.write_at(at, &data)?;
        }
        self.disk.sync()
    }
    fn size(&self) -> u64 {
        self.disk.size()
    }
    fn keeps_unwritten(&self) -> bool {
        true
    }
}

const SIZE: u64 = 4 * MIB as u64;

/// A preallocated 4 MiB file with one byte written in its middle, all on
/// the disk; the mount and the file.
fn setup() -> (Arc<MemDisk>, Arc<Flaky>, EclipseFS, u64) {
    let disk = MemDisk::new(64 * MIB);
    mkfs::format(&*disk, &opts()).unwrap();
    let dev = Flaky::new(disk.clone());
    let mut fs = EclipseFS::mount(dev.clone() as Arc<dyn BlockDevice>, false).unwrap();
    fs.set_clock(clock);
    let root = fs.root_ino();
    let ino = fs.create(root, "f", FileKind::Regular, 0o644, 0).unwrap();
    fs.fallocate(ino, FALLOC_FL_KEEP_SIZE, 0, SIZE).unwrap();
    fs.truncate(ino, SIZE).unwrap();
    fs.write(ino, SIZE / 2, &[0x63]).unwrap();
    fs.sync().unwrap();
    (disk, dev, fs, ino)
}

/// The file as a fresh mount of `disk` reads it, after a check.
fn after(disk: Arc<MemDisk>, ino: u64) -> Vec<u8> {
    let mut fs = EclipseFS::mount(disk as Arc<dyn BlockDevice>, false).unwrap();
    fs.check().unwrap();
    let mut data = vec![0u8; SIZE as usize];
    assert_eq!(fs.read(ino, 0, &mut data).unwrap(), SIZE as usize);
    data
}

fn as_it_was() -> Vec<u8> {
    let mut v = vec![0u8; SIZE as usize];
    v[(SIZE / 2) as usize] = 0x63;
    v
}

#[test]
fn a_direct_write_the_disk_refuses_fails_and_leaves_the_file_as_it_was() {
    let (disk, dev, mut fs, ino) = setup();
    dev.refusing.store(true, Ordering::SeqCst);
    let r = fs.write_direct(ino, 0, &vec![0x63u8; SIZE as usize]);
    assert!(matches!(r, Err(Error::Io)), "{:?}", r);
    // The disk works again, and the mount goes on to its next commit.
    dev.refusing.store(false, Ordering::SeqCst);
    fs.sync().unwrap();
    drop(fs);
    assert!(
        after(disk, ino) == as_it_was(),
        "the refused write's data came back"
    );
}

#[test]
fn a_direct_write_is_on_the_disk_when_it_returns() {
    let (disk, _dev, mut fs, ino) = setup();
    assert_eq!(fs.write_direct(ino, 0, &[7u8; 8192]).unwrap(), 8192);
    // Nothing committed yet: the data is on the disk itself, past the
    // buffer, at the blocks the file will map.
    let st = fs.stat(ino).unwrap();
    assert!(st.size == SIZE);
    let raw = disk.bytes();
    assert_eq!(
        raw.chunks(4096)
            .filter(|b| b.iter().all(|&x| x == 7))
            .count(),
        2
    );
    fs.sync().unwrap();
    drop(fs);
    let mut want = as_it_was();
    want[..8192].fill(7);
    assert!(after(disk, ino) == want);
}

#[test]
fn a_write_the_disk_refuses_gives_its_new_blocks_back() {
    let (disk, dev, mut fs, ino) = setup();
    let used = fs.check().unwrap().blocks_used;
    let other = fs
        .create(fs.root_ino(), "g", FileKind::Regular, 0o644, 0)
        .unwrap();
    fs.sync().unwrap();
    let used_with_g = fs.check().unwrap().blocks_used;
    assert!(used_with_g >= used);
    dev.refuse_writes.store(true, Ordering::SeqCst);
    assert!(fs.write(other, 0, &vec![1u8; 1 << 20]).is_err());
    dev.refuse_writes.store(false, Ordering::SeqCst);
    fs.sync().unwrap();
    drop(fs);
    let mut fs = EclipseFS::mount(disk as Arc<dyn BlockDevice>, false).unwrap();
    // `check` counts what the trees reach; a repair finds any block the
    // bitmaps hold that nothing reaches.
    fs.check().unwrap();
    let r = fs.repair().unwrap();
    assert_eq!(r.bitmap_blocks_fixed, 0, "{:?}", r);
    let _ = ino;
}

/// A buffered write whose data the disk refuses at the commit (generic/484):
/// the `fsync` fails, and once the disk works again the next commit goes
/// through with the data, instead of every commit of the mount failing.
#[test]
fn a_commit_whose_data_the_disk_refuses_goes_through_once_it_works_again() {
    let (disk, dev, mut fs, ino) = setup();
    fs.write(ino, 0, &[0x5a; 4096]).unwrap();
    dev.refusing.store(true, Ordering::SeqCst);
    assert!(matches!(fs.fsync(ino), Err(Error::Io)));
    dev.refusing.store(false, Ordering::SeqCst);
    fs.sync().unwrap();
    fs.write(ino, 4096, &[0x5b; 4096]).unwrap();
    fs.fsync(ino).unwrap();
    drop(fs);
    let mut want = as_it_was();
    want[..4096].fill(0x5a);
    want[4096..8192].fill(0x5b);
    assert!(after(disk, ino) == want, "the data did not reach the disk");
}
