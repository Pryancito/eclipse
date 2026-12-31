//! `blockdev --setro` (`BLKROSET`, xfstests generic/050): the flag is the
//! disk's, `BLKROGET` reports it, a write to the node is `EPERM`, and a
//! read-write mount of it is refused (mount(8) then mounts read-only).
//! `BLKROSET` was `ENOTTY`, so the disk stayed writable.

use super::*;
use crate::fs::eclipsefs_mount::testdisk::RamDisk;
use alloc::string::String;
use lock::Mutex;

const BLKROSET: u32 = 0x0000_125d;
const BLKROGET: u32 = 0x0000_125e;

fn a_disk(name: &str) -> Arc<dyn INode> {
    let ram: Arc<dyn BlockScheme> = Arc::new(RamDisk {
        bytes: Mutex::new(alloc::vec![0u8; 64 * 512]),
    });
    Arc::new(BlockDev::new(0, ram, String::from(name)))
}

fn roget(dev: &Arc<dyn INode>) -> i32 {
    let mut ro: i32 = -1;
    dev.io_control(BLKROGET, &mut ro as *mut i32 as usize)
        .unwrap();
    ro
}

fn roset(dev: &Arc<dyn INode>, ro: i32) {
    dev.io_control(BLKROSET, &ro as *const i32 as usize)
        .unwrap();
}

#[test]
fn setro_makes_the_disk_read_only_until_it_is_cleared() {
    let dev = a_disk("rotest0");
    assert_eq!(roget(&dev), 0);
    assert_eq!(dev.write_at(0, &[1u8; 512]), Ok(512));

    roset(&dev, 1);
    assert_eq!(roget(&dev), 1);
    assert_eq!(dev.write_at(0, &[2u8; 512]), Err(FsError::NotPermitted));
    assert!(crate::fs::block_mount::is_read_only_disk(&dev));
    // The flag is the disk's: another node of it (another open) sees it.
    let again = a_disk("rotest0");
    assert_eq!(roget(&again), 1);
    // Reads go on.
    let mut b = [0u8; 512];
    assert_eq!(dev.read_at(0, &mut b), Ok(512));
    assert_eq!(b, [1u8; 512]);

    roset(&dev, 0);
    assert_eq!(roget(&dev), 0);
    assert_eq!(dev.write_at(0, &[3u8; 512]), Ok(512));
    assert!(!crate::fs::block_mount::is_read_only_disk(&dev));
}

/// Another disk is not made read-only with this one.
#[test]
fn setro_is_of_one_disk() {
    let a = a_disk("rotest1");
    let b = a_disk("rotest2");
    roset(&a, 1);
    assert_eq!(roget(&b), 0);
    assert_eq!(b.write_at(0, &[1u8; 512]), Ok(512));
    roset(&a, 0);
}
