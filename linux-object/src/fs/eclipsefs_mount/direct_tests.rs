//! `O_DIRECT` on a disk that refuses writes for a while (generic/250 swaps
//! `dm-error` in under a mounted filesystem and out again): the write fails
//! with the disk's error, and once the disk works again the file holds what
//! it had, never the refused data the buffer kept and wrote later.

extern crate std;

use core::sync::atomic::{AtomicBool, Ordering};

use super::testdisk::*;
use super::*;

/// A RAM disk whose writes fail while `refusing` is set.
struct Refusing {
    disk: Arc<RamDisk>,
    refusing: AtomicBool,
}

impl zcore_drivers::scheme::Scheme for Refusing {
    fn name(&self) -> &str {
        "refusing"
    }
}

impl BlockScheme for Refusing {
    fn read_block(&self, block_id: usize, buf: &mut [u8]) -> zcore_drivers::DeviceResult {
        self.disk.read_block(block_id, buf)
    }
    fn write_block(&self, block_id: usize, buf: &[u8]) -> zcore_drivers::DeviceResult {
        if self.refusing.load(Ordering::SeqCst) {
            return Err(zcore_drivers::DeviceError::IoError);
        }
        self.disk.write_block(block_id, buf)
    }
    fn flush(&self) -> zcore_drivers::DeviceResult {
        if self.refusing.load(Ordering::SeqCst) {
            return Err(zcore_drivers::DeviceError::IoError);
        }
        Ok(())
    }
    fn block_count(&self) -> usize {
        self.disk.block_count()
    }
}

#[test]
fn a_direct_write_the_disk_refuses_fails_and_the_file_keeps_its_data() {
    let disk = formatted(16 * 1024 * 1024);
    let dev = Arc::new(Refusing {
        disk: disk.clone(),
        refusing: AtomicBool::new(false),
    });
    let fs = EclipseMountFs::open(&MountBackend::Block(dev.clone()), false).unwrap();
    let f = fs.root_inode().create("f", FileType::File, 0o644).unwrap();
    let old = alloc::vec![0x11u8; 256 * 1024];
    assert_eq!(f.write_at(0, &old).unwrap(), old.len());
    fs.sync().unwrap();

    dev.refusing.store(true, Ordering::SeqCst);
    let new = alloc::vec![0x22u8; 256 * 1024];
    assert!(
        f.write_direct(0, &new).is_err(),
        "an O_DIRECT write to a disk that refuses it reported success"
    );
    dev.refusing.store(false, Ordering::SeqCst);
    fs.sync().unwrap();
    drop(f);
    drop(fs);

    let fs = EclipseMountFs::open(&MountBackend::Block(disk), false).unwrap();
    let f = fs.root_inode().find("f").unwrap();
    let mut back = alloc::vec![0u8; old.len()];
    assert_eq!(f.read_at(0, &mut back).unwrap(), old.len());
    assert!(
        back == old,
        "the refused write's data reached the file later"
    );
}

#[test]
fn a_direct_write_is_read_back_like_any_other() {
    let disk = formatted(16 * 1024 * 1024);
    let fs = EclipseMountFs::open(&MountBackend::Block(disk), false).unwrap();
    let f = fs.root_inode().create("f", FileType::File, 0o644).unwrap();
    assert_eq!(f.write_at(0, b"0123456789").unwrap(), 10);
    assert_eq!(f.write_direct(4096, &[7u8; 8192]).unwrap(), 8192);
    assert_eq!(f.write_direct(2, b"ab").unwrap(), 2);
    let mut back = alloc::vec![0u8; 4096 + 8192];
    assert_eq!(f.read_at(0, &mut back).unwrap(), back.len());
    assert_eq!(&back[..10], b"01ab456789");
    assert!(back[10..4096].iter().all(|&b| b == 0));
    assert!(back[4096..].iter().all(|&b| b == 7));
}
