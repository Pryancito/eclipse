//! `NAME_MAX` on btrfs: a name of 255 bytes is the longest a directory
//! entry holds (`BTRFS_NAME_LEN`), and a longer one is `ENAMETOOLONG` for
//! a lookup and for every call that makes a name. The driver refused it as
//! invalid, which reached userspace as `EINVAL` (pjdfstest and LTP ask for
//! `ENAMETOOLONG`).

use super::byte_name_tests::Formatter;
use super::*;
use crate::fs::eclipsefs_mount::testdisk::RamDisk;

fn disk() -> Arc<RamDisk> {
    let disk = Arc::new(RamDisk {
        bytes: Mutex::new(alloc::vec![0u8; 64 * 1024 * 1024]),
    });
    let opts = btrfs::mkfs::MkfsOptions {
        label: "N".into(),
        fsid: [0x6e; 16],
        chunk_uuid: [1; 16],
        dev_uuid: [2; 16],
        subvol_uuid: [3; 16],
        now: (1_700_000_000, 0),
    };
    btrfs::mkfs::format(&Formatter(disk.clone()), &opts).unwrap();
    disk
}

fn mount(d: &Arc<RamDisk>) -> Arc<BtrfsMountFs> {
    BtrfsMountFs::open(&MountBackend::Block(d.clone()), false).unwrap()
}

/// A name of 255 bytes is the longest there is: it is kept, and 256 is
/// ENAMETOOLONG, not a mangled entry on the disk.
#[test]
fn the_longest_name_is_kept_and_one_more_byte_is_refused() {
    let d = disk();
    let long: String = core::iter::repeat('n').take(255).collect();
    let longer: String = core::iter::repeat('n').take(256).collect();
    {
        let fs = mount(&d);
        let root = fs.root_inode();
        root.create(&long, FileType::File, 0o644).unwrap();
        let f = root.create("f", FileType::File, 0o644).unwrap();
        let too_long = Some(FsError::NameTooLong);
        assert_eq!(root.create(&longer, FileType::File, 0o644).err(), too_long);
        assert_eq!(root.create(&longer, FileType::Dir, 0o755).err(), too_long);
        assert_eq!(root.link(&longer, &f).err(), too_long);
        assert_eq!(root.move_("f", &root, &longer).err(), too_long);
        assert_eq!(root.find(&longer).err(), too_long);
        assert_eq!(root.unlink(&longer).err(), too_long);
        fs.sync().unwrap();
        fs.shutdown(0).unwrap();
    }
    let fs = mount(&d);
    assert!(fs.root_inode().find(&long).is_ok());
    assert_eq!(
        fs.root_inode().find(&longer).err(),
        Some(FsError::NameTooLong)
    );
    assert!(
        fs.root_inode().find("f").is_ok(),
        "the refused rename moved it"
    );
}
