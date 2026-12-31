#![cfg(feature = "std")]
//! `LOGICAL_INO` and `INO_PATHS` (btrfs/004): from a logical address to
//! every inode, offset and subvolume that maps it, and from an inode to its
//! paths.

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;

use btrfs::device::{BlockDevice, FileDevice};
use btrfs::{ino_objectid, Btrfs, Error, FileKind};

struct Tmp(PathBuf);
impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

#[test]
fn logical_address_and_inode_resolve_like_linux() {
    if !Command::new("mkfs.btrfs")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        return;
    }
    let img = Tmp(std::env::temp_dir().join(format!("btrfs-backref-{}", std::process::id())));
    fs::File::create(&img.0)
        .unwrap()
        .set_len(512 << 20)
        .unwrap();
    assert!(Command::new("mkfs.btrfs")
        .arg("-q")
        .arg(&img.0)
        .status()
        .unwrap()
        .success());
    let f = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&img.0)
        .unwrap();
    let dev: Arc<dyn BlockDevice> = Arc::new(FileDevice::open(f).unwrap());
    let mut fs = Btrfs::mount(dev, false).unwrap();
    let top = fs.root_ino();
    let d = fs.create(top, "d", FileKind::Dir, 0o755, 0).unwrap();
    let a = fs.create(d, "a", FileKind::Regular, 0o644, 0).unwrap();
    fs.write(a, 0, &vec![5u8; 64 << 10]).unwrap();
    fs.write(a, 1 << 20, &vec![6u8; 32 << 10]).unwrap();
    fs.link(top, "hard", a).unwrap();
    let snap = fs.subvol_snapshot(5, top, "snap", false).unwrap();
    fs.sync().unwrap();
    let ext = fs.file_extents(a, 0, u64::MAX).unwrap();
    let second = ext
        .iter()
        .find(|e| e.logical == 1 << 20)
        .expect("second extent");
    let mut hits = fs.logical_ino(second.physical + 8192, false).unwrap();
    hits.sort();
    let obj = ino_objectid(a);
    assert_eq!(
        hits,
        vec![(obj, (1 << 20) + 8192, 5), (obj, (1 << 20) + 8192, snap)]
    );
    let mut all = fs.logical_ino(second.physical + 8192, true).unwrap();
    all.sort();
    assert_eq!(all, vec![(obj, 1 << 20, 5), (obj, 1 << 20, snap)]);
    assert_eq!(fs.logical_ino(1, false), Err(Error::NotFound));
    let mut paths = fs.ino_paths(5, obj).unwrap();
    paths.sort();
    assert_eq!(paths, vec![b"d/a".to_vec(), b"hard".to_vec()]);
    assert_eq!(fs.ino_paths(snap, obj).unwrap().len(), 2);
}
