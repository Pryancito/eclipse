//! The ext4 mount as the tools see it from outside.

extern crate std;

use super::*;
use crate::fs::devfs::BlockDev;
use crate::fs::eclipsefs_mount::testdisk::RamDisk;
use alloc::string::String;
use std::process::Command;

/// A volume `mke2fs` made, on a RAM disk; `None` without `mke2fs`.
fn ext4_disk(extra: &[&str]) -> Option<Arc<RamDisk>> {
    static N: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    let path =
        std::env::temp_dir().join(alloc::format!("eclipse-e4dev-{}-{n}", std::process::id()));
    std::fs::write(&path, alloc::vec![0u8; 64 << 20]).ok()?;
    let out = Command::new("mke2fs")
        .args(["-q", "-F", "-t", "ext4", "-r", "1"])
        .args(extra)
        .arg(&path)
        .output()
        .ok()?;
    let bytes = std::fs::read(&path).ok()?;
    let _ = std::fs::remove_file(&path);
    out.status.success().then(|| {
        Arc::new(RamDisk {
            bytes: Mutex::new(bytes),
        })
    })
}

/// quota-tools find the mount of a path by comparing its `st_dev` with the
/// `st_rdev` of the device in /proc/mounts: on Linux they are the same.
#[test]
fn a_volume_on_a_block_device_has_the_device_number_as_st_dev() {
    let Some(disk) = ext4_disk(&[]) else { return };
    let node: Arc<dyn INode> = Arc::new(BlockDev::new(1, disk, String::from("sdb")));
    let rdev = crate::fs::block_mount::rdev_of(&node).expect("a block device");
    let backend = MountBackend::from_inode(node).unwrap();
    let fs = open_ext4(&backend, false, Some(rdev)).unwrap();
    assert_eq!(fs.root_inode().metadata().unwrap().dev, rdev);
}

/// A volume in a file (no device number) gets one of its own, the same at
/// each mount: a file handle names it.
#[test]
fn a_volume_in_a_file_keeps_its_own_number_at_each_mount() {
    let Some(disk) = ext4_disk(&["-U", "8e4b5a9c-1d2e-4f30-9a1b-2c3d4e5f6071"]) else {
        return;
    };
    let node: Arc<dyn INode> = Arc::new(BlockDev::new(2, disk, String::from("sdc")));
    let dev = |fs: Arc<dyn FileSystem>| fs.root_inode().metadata().unwrap().dev;
    let a = dev(open_ext4(&MountBackend::from_inode(node.clone()).unwrap(), true, None).unwrap());
    let b = dev(open_ext4(&MountBackend::from_inode(node.clone()).unwrap(), true, None).unwrap());
    assert_eq!(a, b);
    assert_ne!(a, crate::fs::block_mount::rdev_of(&node).unwrap());
}

/// `statfs` under a directory that hands its project down, with project
/// limits on, is that project's: its limit, and the least of what is left
/// of it and what the volume has (generic/762).
#[test]
fn statfs_of_a_project_directory_says_the_project_limit() {
    use ext4::quota::{Dqblk, PRJQUOTA, QC_SPC_HARD};
    let Some(disk) = ext4_disk(&["-O", "quota,project", "-I", "256"]) else {
        return;
    };
    let node: Arc<dyn INode> = Arc::new(BlockDev::new(3, disk, String::from("sdd")));
    let fs = open_ext4(&MountBackend::from_inode(node).unwrap(), false, None).unwrap();
    let root = fs.root_inode();
    let dir = root
        .create("dir", rcore_fs::vfs::FileType::Dir, 0o755)
        .unwrap();
    let base = fs.info();
    let mut info = fs.info();
    ext4_statfs_project(&dir, &mut info);
    assert_eq!(info.blocks, base.blocks, "no limits yet");
    let e4 = fs
        .as_any_ref()
        .unwrap()
        .downcast_ref::<Ext4MountFs>()
        .unwrap();
    {
        let mut v = e4.locked();
        v.quota_enforce(PRJQUOTA, true).unwrap();
        let lim = Dqblk {
            bhardlimit: 1 << 20,
            ..Default::default()
        };
        v.quota_set(PRJQUOTA, 55, QC_SPC_HARD, &lim).unwrap();
    }
    assert_eq!(ext4_set_projid(&dir, 55), Some(Ok(())));
    let flags = dir.fs_flags().unwrap();
    dir.set_fs_flags(flags | 0x2000_0000).unwrap().unwrap();
    let f = dir
        .create("f", rcore_fs::vfs::FileType::File, 0o644)
        .unwrap();
    f.write_at(0, &[1u8; 8192]).unwrap();
    let mut info = fs.info();
    ext4_statfs_project(&dir, &mut info);
    let bs = info.frsize;
    assert_eq!(info.blocks, (1 << 20) / bs);
    // The directory's own block is the project's too, as the file's are.
    let used = (dir.metadata().unwrap().blocks + f.metadata().unwrap().blocks) * 512;
    assert_eq!(info.bavail, (1 << 20) / bs - used / bs);
    // The volume's own numbers are the root's.
    let mut info = fs.info();
    ext4_statfs_project(&root, &mut info);
    assert_eq!(info.blocks, base.blocks);
    assert_eq!(ext4_projid(&f), Some(55), "a new file takes the project");
}

/// On a volume without extents a file's preallocated blocks are zeroed and
/// grow it, and none may be kept past its end (`KEEP_SIZE`): ext4/309
/// fallocates there as a user would.
#[test]
fn fallocate_on_a_volume_without_extents() {
    let Some(disk) = ext4_disk(&["-O", "^extents,^64bit"]) else {
        return;
    };
    let node: Arc<dyn INode> = Arc::new(BlockDev::new(4, disk, String::from("sde")));
    let fs = open_ext4(&MountBackend::from_inode(node).unwrap(), false, None).unwrap();
    let file = fs
        .root_inode()
        .create("f", rcore_fs::vfs::FileType::File, 0o644)
        .unwrap();
    file.write_at(0, &[7u8; 100]).unwrap();
    assert_eq!(
        ext4_fallocate_check(&file, 0, 1 << 20, true).unwrap_err(),
        crate::error::LxError::EOPNOTSUPP
    );
    assert!(ext4_fallocate_check(&file, 0, 50, true).is_ok());
    ext4_fallocate_check(&file, 0, 1 << 20, false).unwrap();
    file.preallocate(0, 1 << 20).unwrap().unwrap();
    assert!(file.metadata().unwrap().blocks * 512 >= 1 << 20);
    let mut buf = [1u8; 16];
    file.read_at(4096 * 3, &mut buf).unwrap();
    assert_eq!(buf, [0u8; 16]);
}

/// `-o minixdf`: `statfs` says every block of the volume; `bsddf` (the
/// default) less what the metadata takes (ext4/042).
#[test]
fn minixdf_counts_every_block() {
    let Some(disk) = ext4_disk(&[]) else { return };
    let node: Arc<dyn INode> = Arc::new(BlockDev::new(5, disk, String::from("sdf")));
    let fs = open_ext4(&MountBackend::from_inode(node).unwrap(), false, None).unwrap();
    let bsd = fs.info().blocks;
    apply_mount_options(&fs, "acl,minixdf").unwrap();
    let minix = fs.info().blocks;
    assert_eq!(minix as u64 * fs.info().bsize as u64, 64 << 20);
    assert!(bsd < minix);
    apply_mount_options(&fs, "bsddf").unwrap();
    assert_eq!(fs.info().blocks, bsd);
}

/// `FALLOC_FL_ZERO_RANGE` is the volume's own: the whole blocks of the
/// range read as zeros and are unwritten (FIEMAP), not data written as
/// zeros (ext4/001).
#[test]
fn zero_range_leaves_unwritten_blocks() {
    use crate::fs::File;
    use rcore_fs::vfs::FileType;
    let Some(disk) = ext4_disk(&[]) else { return };
    let node: Arc<dyn INode> = Arc::new(BlockDev::new(6, disk, String::from("sdg")));
    let fs = open_ext4(&MountBackend::from_inode(node).unwrap(), false, None).unwrap();
    let inode = fs.root_inode().create("z", FileType::File, 0o644).unwrap();
    inode.write_at(0, &[9u8; 4096 * 4]).unwrap();
    let file = File::new(
        inode.clone(),
        crate::fs::OpenFlags::RDWR,
        String::from("/z"),
    );
    ext4_zero_range(&file, 4096, 4096 * 2).unwrap().unwrap();
    let mut buf = [1u8; 4096 * 4];
    inode.read_at(0, &mut buf).unwrap();
    assert!(buf[..4096].iter().all(|&b| b == 9));
    assert!(buf[4096..4096 * 3].iter().all(|&b| b == 0));
    assert!(buf[4096 * 3..].iter().all(|&b| b == 9));
    let e4 = fs
        .as_any_ref()
        .unwrap()
        .downcast_ref::<Ext4MountFs>()
        .unwrap();
    let ino = inode.metadata().unwrap().inode as u64;
    let ext = e4.locked().file_extents(ino, 0, 1 << 20).unwrap();
    assert!(
        ext.iter().any(|e| e.unwritten && e.logical == 4096),
        "{:?}",
        ext
    );
}

/// `EXT4_IOC_MOVE_EXT` moves a file onto the donor's blocks: it reads the
/// same, its blocks are the donor's, and a donor on another volume is
/// `EINVAL` (ext4/308, e4defrag).
#[test]
fn move_extents_keeps_the_data_on_the_donors_blocks() {
    use crate::error::LxError;
    use rcore_fs::vfs::FileType;
    let Some(disk) = ext4_disk(&[]) else { return };
    let node: Arc<dyn INode> = Arc::new(BlockDev::new(6, disk, String::from("sdh")));
    let fs = open_ext4(&MountBackend::from_inode(node).unwrap(), false, None).unwrap();
    let orig = fs.root_inode().create("o", FileType::File, 0o644).unwrap();
    let data: alloc::vec::Vec<u8> = (0..4096 * 8).map(|i| (i % 251) as u8).collect();
    orig.write_at(0, &data).unwrap();
    let donor = fs.root_inode().create("d", FileType::File, 0o644).unwrap();
    donor.write_at(0, &[7u8; 4096 * 8]).unwrap();
    let e4 = fs
        .as_any_ref()
        .unwrap()
        .downcast_ref::<Ext4MountFs>()
        .unwrap();
    let (oi, di) = (
        orig.metadata().unwrap().inode as u64,
        donor.metadata().unwrap().inode as u64,
    );
    let donor_blocks = e4.locked().file_extents(di, 0, 1 << 20).unwrap()[0].physical;
    let (moved, r) = ext4_move_extents(&orig, &donor, 0, 0, 8).unwrap();
    assert_eq!((moved, r), (8, Ok(())));
    let mut buf = alloc::vec![0u8; data.len()];
    orig.read_at(0, &mut buf).unwrap();
    assert_eq!(buf, data);
    let now = e4.locked().file_extents(oi, 0, 1 << 20).unwrap()[0].physical;
    assert_eq!(now, donor_blocks);
    let tmp: Arc<dyn INode> = rcore_fs_ramfs::RamFS::new().root_inode();
    let other = tmp.create("x", FileType::File, 0o644).unwrap();
    assert_eq!(
        ext4_move_extents(&orig, &other, 0, 0, 8).unwrap().1,
        Err(LxError::EINVAL)
    );
}

/// generic/472 on ext4: an area in a file takes pages into the file's own
/// blocks of the disk, past the filesystem.
#[test]
fn an_ext4_swap_file_takes_pages_into_its_own_blocks() {
    let Some(disk) = ext4_disk(&[]) else { return };
    let _one = crate::swap_reclaim::SERIAL.lock();
    zircon_object::vm::swap::set_store(None);
    let fs = Ext4MountFs::open(&MountBackend::Block(disk.clone()), false, None).unwrap();
    let f = fs
        .root_inode()
        .create("swap", rcore_fs::vfs::FileType::File, 0o600)
        .unwrap();
    const LEN: usize = 1 << 20;
    f.write_at(0, &alloc::vec![0x61u8; LEN]).unwrap();
    let mut header = alloc::vec![0u8; 4096];
    header[4096 - 10..].copy_from_slice(b"SWAPSPACE2");
    header[1024..1028].copy_from_slice(&1u32.to_ne_bytes());
    header[1028..1032].copy_from_slice(&((LEN / 4096 - 1) as u32).to_ne_bytes());
    f.write_at(0, &header).unwrap();
    crate::fs::swap::activate(f.clone(), String::from("/mnt/e4/swap"), 0).unwrap();
    let extents: Vec<(u64, u64, u64)> = ext4_extents(&f, 0, LEN as u64)
        .unwrap()
        .unwrap()
        .into_iter()
        .map(|(l, p, n, _)| (l, p, n))
        .collect();
    crate::fs::swap::tests::pages_go_to_the_files_blocks(&disk, &extents, 8);
    crate::fs::swap::deactivate(&*f).unwrap();
    assert!(zircon_object::vm::swap::store().is_none());
}
