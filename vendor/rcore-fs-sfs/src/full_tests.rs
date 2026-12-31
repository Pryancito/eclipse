//! A device that is full, or shorter than the filesystem on it, answers with
//! an error, never by taking the kernel down.
//!
//! The root of a QEMU boot is an SFS image handed over as the initramfs and
//! served from a fixed slice of memory (`MemBuf`): it cannot grow, and a
//! write past its end comes back short. `create` used to round a size that
//! is not a multiple of the block size UP, so the last block of the
//! filesystem hung off the end of the image; the write that finally reached
//! it came back short and `write_block` panicked ("cannot write block 81515
//! offset 2785 to device", xfstests overlay/019 filling the root).

extern crate std;

use crate::*;
use rcore_fs::vfs::{FileType, Result};
use std::sync::Arc;

/// A flat, fixed-size array of bytes: what `MemBuf` is to the kernel.
/// Past its end a read or write is short, as `MemBuf`'s are.
struct Fixed(spin::RwLock<Vec<u8>>);

impl Fixed {
    fn new(len: usize) -> Arc<Self> {
        Arc::new(Fixed(spin::RwLock::new(vec![0; len])))
    }
}

impl Device for Fixed {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> rcore_fs::dev::Result<usize> {
        let s = self.0.read();
        let b = offset.min(s.len());
        let n = buf.len().min(s.len() - b);
        buf[..n].copy_from_slice(&s[b..b + n]);
        Ok(n)
    }
    fn write_at(&self, offset: usize, buf: &[u8]) -> rcore_fs::dev::Result<usize> {
        let mut s = self.0.write();
        let b = offset.min(s.len());
        let n = buf.len().min(s.len() - b);
        s[b..b + n].copy_from_slice(&buf[..n]);
        Ok(n)
    }
    fn sync(&self) -> rcore_fs::dev::Result<()> {
        Ok(())
    }
    fn capacity(&self) -> Option<usize> {
        Some(self.0.read().len())
    }
}

/// A device whose every write fails: a disk that went away.
struct Broken;

impl Device for Broken {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> rcore_fs::dev::Result<usize> {
        Err(rcore_fs::dev::DevError)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> rcore_fs::dev::Result<usize> {
        Err(rcore_fs::dev::DevError)
    }
    fn sync(&self) -> rcore_fs::dev::Result<()> {
        Err(rcore_fs::dev::DevError)
    }
}

/// Write files until the filesystem says it is full; every answer on the way
/// is either success or `NoDeviceSpace`.
fn fill(root: &Arc<dyn INode>) -> usize {
    let buf = vec![7u8; 10000];
    let mut written = 0;
    for d in 0.. {
        let dir = match root.create(&format!("d{d}"), FileType::Dir, 0o755) {
            Ok(dir) => dir,
            Err(e) => {
                assert_eq!(e, FsError::NoDeviceSpace, "mkdir d{d}");
                return written;
            }
        };
        for f in 0..32 {
            match dir.create(&format!("f{f}"), FileType::File, 0o644) {
                Ok(file) => match file.write_at(0, &buf) {
                    Ok(n) => written += n,
                    Err(e) => assert_eq!(e, FsError::NoDeviceSpace, "write d{d}/f{f}"),
                },
                Err(e) => assert_eq!(e, FsError::NoDeviceSpace, "create d{d}/f{f}"),
            }
        }
    }
    unreachable!()
}

/// The size xfstests' rig asked for: not a multiple of the block size, on a
/// device exactly that long.
#[test]
fn an_unaligned_image_fills_up_with_enospc() -> Result<()> {
    let space = 256 * BLKSIZE + 2785;
    let dev = Fixed::new(space);
    let sfs = SimpleFileSystem::create(dev.clone(), space)?;
    assert_eq!(
        sfs.info().blocks * BLKSIZE <= space,
        true,
        "every block of the filesystem lies on the device"
    );
    let root = sfs.root_inode();
    assert!(fill(&root) > 0);
    // What is left is less than one more 10000-byte file needs.
    assert!(sfs.info().bfree < 4, "{} blocks left", sfs.info().bfree);
    Ok(())
}

/// An image already made with the old rounding (its last block hangs off the
/// end of the device), or one cut short on its way to memory: `open` keeps
/// the blocks that are not there out of reach, so filling it is ENOSPC too.
#[test]
fn a_filesystem_longer_than_its_device_fills_up_with_enospc() -> Result<()> {
    for missing in [1usize, 3, 40] {
        let blocks = 256;
        // Build on a device of the full size, then hand `open` a shorter copy.
        let full = Fixed::new(blocks * BLKSIZE);
        {
            let sfs = SimpleFileSystem::create(full.clone(), blocks * BLKSIZE)?;
            sfs.root_inode().create("kept", FileType::File, 0o644)?;
            sfs.sync()?;
        }
        let short_len = (blocks - missing) * BLKSIZE + 100;
        let short = Fixed::new(short_len);
        short.0.write().copy_from_slice(&full.0.read()[..short_len]);

        let sfs = SimpleFileSystem::open(short.clone())?;
        let root = sfs.root_inode();
        assert!(root.find("kept").is_ok());
        fill(&root);
        assert!(
            sfs.info().bfree < 4,
            "missing {missing}: {} left",
            sfs.info().bfree
        );
        // And what is there survives a remount.
        sfs.sync()?;
        drop(root);
        drop(sfs);
        let again = SimpleFileSystem::open(short)?;
        assert!(again.root_inode().find("kept").is_ok());
    }
    Ok(())
}

/// A device that refuses every write turns into EIO, not a panic.
#[test]
fn a_failing_device_is_an_io_error() {
    let mut block = [0u8; 16];
    let dev: Arc<dyn Device> = Arc::new(Broken);
    assert_eq!(
        dev.read_block(5, 0, &mut block).unwrap_err(),
        FsError::DeviceError
    );
    assert_eq!(
        dev.write_block(5, 0, &block).unwrap_err(),
        FsError::DeviceError
    );
}
