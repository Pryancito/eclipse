//! generic/093: a write to a btrfs file takes its file capabilities
//! (`security.capability`) away, whoever writes, so a changed program never
//! keeps the powers given to the old one. btrfs files were left out of
//! that rule and kept the attribute. The mount remembers which inodes have
//! nothing to take off (Linux's `S_NOSEC`), so the test also checks that a
//! capability added after such a write is still taken by the next one.

use super::*;
use crate::fs::block_mount::MountBackend;
use crate::fs::btrfs_mount::byte_name_tests::Formatter;
use crate::fs::btrfs_mount::BtrfsMountFs;
use crate::fs::eclipsefs_mount::testdisk::RamDisk;
use rcore_fs::vfs::{FileSystem, XattrCall, XattrOut};

fn has_caps(f: &Arc<dyn INode>) -> bool {
    matches!(
        f.xattr(XattrCall::Get("security.capability")),
        Some(Ok(XattrOut::Value(_)))
    )
}

fn give_caps(f: &Arc<dyn INode>) {
    // A v2 `vfs_cap_data`: what `setcap` writes.
    let mut v = alloc::vec![0u8; 20];
    v[..4].copy_from_slice(&0x0200_0001u32.to_le_bytes());
    let set = f.xattr(XattrCall::Set {
        name: "security.capability",
        value: &v,
        flags: 0,
    });
    assert_eq!(set, Some(Ok(XattrOut::Done)));
    assert!(has_caps(f));
}

#[test]
fn a_write_to_a_btrfs_file_takes_its_capabilities_away() {
    let disk = Arc::new(RamDisk {
        bytes: lock::Mutex::new(alloc::vec![0u8; 64 * 1024 * 1024]),
    });
    let opts = btrfs::mkfs::MkfsOptions {
        label: "C".into(),
        fsid: [0x93; 16],
        chunk_uuid: [1; 16],
        dev_uuid: [2; 16],
        subvol_uuid: [3; 16],
        now: (1_700_000_000, 0),
    };
    btrfs::mkfs::format(&Formatter(disk.clone()), &opts).unwrap();
    let fs = BtrfsMountFs::open(&MountBackend::Block(disk), false).unwrap();
    let f = fs
        .root_inode()
        .create("prog", FileType::File, 0o755)
        .unwrap();

    give_caps(&f);
    write_to_inode(&f, OpenFlags::WRONLY, 0, b"new code", false).unwrap();
    assert!(!has_caps(&f), "the write left the capabilities on");

    // Nothing to take off now, and the mount may remember that: a
    // capability given afterwards still goes with the next write.
    write_to_inode(&f, OpenFlags::WRONLY, 0, b"again", false).unwrap();
    give_caps(&f);
    write_to_inode(&f, OpenFlags::WRONLY, 0, b"and again", false).unwrap();
    assert!(!has_caps(&f), "a capability set after a write stayed");
}
