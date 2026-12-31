//! A btrfs made smaller than its disk (`mkfs.btrfs -b`, xfstests'
//! `_scratch_mkfs_sized`) on a loop device stays that size when mounted:
//! generic/427 and 626 fill it and wait for ENOSPC at the size they asked
//! for. The mount grew it to the whole loop file, so they ran far past it.
//! On a real disk the grow stays: it is how an installed volume takes a
//! partition made bigger.

use super::byte_name_tests::Formatter;
use super::*;
use crate::fs::eclipsefs_mount::testdisk::RamDisk;

/// A disk with a name, as a loop device or a disk reaches the mount.
struct Named(&'static str, Arc<RamDisk>);

impl zcore_drivers::scheme::Scheme for Named {
    fn name(&self) -> &str {
        self.0
    }
}

impl BlockScheme for Named {
    fn read_block(&self, block_id: usize, buf: &mut [u8]) -> zcore_drivers::DeviceResult {
        self.1.read_block(block_id, buf)
    }
    fn write_block(&self, block_id: usize, buf: &[u8]) -> zcore_drivers::DeviceResult {
        self.1.write_block(block_id, buf)
    }
    fn flush(&self) -> zcore_drivers::DeviceResult {
        self.1.flush()
    }
    fn block_count(&self) -> usize {
        self.1.block_count()
    }
}

const MIB: usize = 1024 * 1024;

/// A 32 MiB btrfs at the start of a 128 MiB disk named `name`, mounted
/// read-write: the size in bytes `statfs` gives for it.
fn mounted_size(name: &'static str) -> u64 {
    let small = Arc::new(RamDisk {
        bytes: Mutex::new(alloc::vec![0u8; 32 * MIB]),
    });
    let opts = btrfs::mkfs::MkfsOptions {
        label: "L".into(),
        fsid: [0x42; 16],
        chunk_uuid: [1; 16],
        dev_uuid: [2; 16],
        subvol_uuid: [3; 16],
        now: (1_700_000_000, 0),
    };
    btrfs::mkfs::format(&Formatter(small.clone()), &opts).unwrap();
    let mut bytes = small.bytes.lock().clone();
    bytes.resize(128 * MIB, 0);
    let disk = Arc::new(RamDisk {
        bytes: Mutex::new(bytes),
    });
    let fs = BtrfsMountFs::open(&MountBackend::Block(Arc::new(Named(name, disk))), false).unwrap();
    let info = fs.info();
    info.blocks as u64 * info.frsize as u64
}

#[test]
fn a_btrfs_made_small_on_a_loop_device_keeps_its_size() {
    let size = mounted_size("loop7");
    assert!(
        size <= 32 * MIB as u64,
        "a 32 MiB btrfs on loop7 was grown to {} bytes",
        size
    );
}

#[test]
fn a_btrfs_made_small_on_a_disk_grows_to_the_disk() {
    let size = mounted_size("sdz");
    assert!(
        size > 64 * MIB as u64,
        "a 32 MiB btrfs on a 128 MiB disk stayed {} bytes",
        size
    );
}
