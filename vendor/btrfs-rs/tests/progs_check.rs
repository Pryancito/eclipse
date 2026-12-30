#![cfg(feature = "std")]
//! Volumes `mkfs.btrfs` made with its defaults (free space tree on), changed
//! by this driver, must pass `btrfs check`: xfstests runs it on TEST_DEV and
//! SCRATCH_DEV after every test.
//!
//! Skipped when btrfs-progs is not installed.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use btrfs::device::{BlockDevice, FileDevice};
use btrfs::{Btrfs, FileKind};

fn have_progs() -> bool {
    Command::new("mkfs.btrfs")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

struct Img(PathBuf);
impl Drop for Img {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn mkfs(name: &str, size: u64, args: &[&str]) -> Img {
    let p = std::env::temp_dir().join(format!("btrfs-check-{}-{}.img", std::process::id(), name));
    let f = fs::File::create(&p).unwrap();
    f.set_len(size).unwrap();
    drop(f);
    let out = Command::new("mkfs.btrfs")
        .arg("-q")
        .args(args)
        .arg(&p)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "mkfs.btrfs: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Img(p)
}

fn mount(img: &Path) -> Btrfs {
    let f = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(img)
        .unwrap();
    let dev: Arc<dyn BlockDevice> = Arc::new(FileDevice::open(f).unwrap());
    Btrfs::mount(dev, false).unwrap()
}

fn check(img: &Path) {
    let out = Command::new("btrfs")
        .args(["check", "--force", "--readonly"])
        .arg(img)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "btrfs check failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Many files and directories make every tree grow new levels (new roots)
/// and the extent tree split; deleting half of them collapses some again.
fn churn(fs: &mut Btrfs, n: usize) {
    let root = fs.root_ino();
    let mut dirs = Vec::new();
    for d in 0..8 {
        dirs.push(
            fs.create(root, &format!("d{d}"), FileKind::Dir, 0o755, 0)
                .unwrap(),
        );
    }
    for i in 0..n {
        let dir = dirs[i % dirs.len()];
        let ino = fs
            .create(
                dir,
                &format!("file-with-a-longish-name-{i}"),
                FileKind::Regular,
                0o644,
                0,
            )
            .unwrap();
        let len = 512 + (i * 7919) % 20000;
        let data: Vec<u8> = (0..len).map(|j| (i ^ j) as u8).collect();
        fs.write(ino, 0, &data).unwrap();
    }
    fs.sync().unwrap();
    for i in (0..n).step_by(2) {
        let dir = dirs[i % dirs.len()];
        fs.unlink(dir, &format!("file-with-a-longish-name-{i}"))
            .unwrap();
    }
    fs.sync().unwrap();
}

#[test]
fn a_default_mkfs_volume_passes_check_after_churn() {
    if !have_progs() {
        eprintln!("btrfs-progs not available; skipping");
        return;
    }
    let img = mkfs("default", 256 << 20, &[]);
    {
        let mut fs = mount(&img.0);
        churn(&mut fs, 3000);
    }
    check(&img.0);
}

#[test]
fn a_volume_without_free_space_tree_passes_check_after_churn() {
    if !have_progs() {
        eprintln!("btrfs-progs not available; skipping");
        return;
    }
    let img = mkfs("nofst", 256 << 20, &["-O", "^free-space-tree"]);
    {
        let mut fs = mount(&img.0);
        churn(&mut fs, 3000);
    }
    check(&img.0);
}

/// fs-verity items as Linux writes them (`fs/btrfs/verity.c`): a tree past
/// 2048 bytes split over several items, the descriptor item and the
/// descriptor, the inode's `RO_VERITY` and the volume's `COMPAT_RO_VERITY`.
/// `btrfs check` takes them, `dump-tree` names them, and a file unlinked
/// takes its items with it.
#[test]
fn verity_items_are_linux_s() {
    if !have_progs() {
        eprintln!("btrfs-progs not available; skipping");
        return;
    }
    use btrfs::VerityItems;
    let img = mkfs("verity", 256 << 20, &[]);
    let ino;
    {
        let mut fs = mount(&img.0);
        let root = fs.root_ino();
        ino = fs.create(root, "v", FileKind::Regular, 0o644, 0).unwrap();
        fs.write(ino, 0, &vec![7u8; 9000]).unwrap();
        let tree: Vec<u8> = (0..5000u32).map(|i| i as u8).collect();
        fs.verity_write(ino, VerityItems::MerkleTree, 0, &tree[..4096]).unwrap();
        fs.verity_write(ino, VerityItems::MerkleTree, 4096, &tree[4096..]).unwrap();
        let desc = vec![1u8; 256];
        fs.verity_finish(ino, &desc).unwrap();
        assert!(fs.is_verity(ino).unwrap());
        assert_eq!(fs.verity_descriptor(ino).unwrap(), desc);
        let mut back = vec![0u8; 5000];
        assert_eq!(fs.verity_read(ino, VerityItems::MerkleTree, 0, &mut back).unwrap(), 5000);
        assert_eq!(back, tree);
        let mut mid = vec![0u8; 100];
        assert_eq!(fs.verity_read(ino, VerityItems::MerkleTree, 2000, &mut mid).unwrap(), 100);
        assert_eq!(&mid[..], &tree[2000..2100]);
        // Past the end: nothing.
        assert_eq!(fs.verity_read(ino, VerityItems::MerkleTree, 5000, &mut mid).unwrap(), 0);
        fs.sync().unwrap();
    }
    check(&img.0);
    let dump = Command::new("btrfs")
        .args(["inspect-internal", "dump-tree", "-t", "5"])
        .arg(&img.0)
        .output()
        .unwrap();
    let dump = String::from_utf8_lossy(&dump.stdout);
    // Linux's item keys: (ino VERITY_DESC_ITEM 0), (ino VERITY_DESC_ITEM 1),
    // and the tree at 0, 2048, 4096.
    for key in [
        format!("({ino} VERITY_DESC_ITEM 0)"),
        format!("({ino} VERITY_DESC_ITEM 1)"),
        format!("({ino} VERITY_MERKLE_ITEM 0)"),
        format!("({ino} VERITY_MERKLE_ITEM 2048)"),
        format!("({ino} VERITY_MERKLE_ITEM 4096)"),
    ] {
        assert!(dump.contains(&key), "no {key} in\n{dump}");
    }
    assert!(dump.contains("VERITY"), "{dump}");
    let sb = Command::new("btrfs")
        .args(["inspect-internal", "dump-super"])
        .arg(&img.0)
        .output()
        .unwrap();
    let sb = String::from_utf8_lossy(&sb.stdout);
    // Older btrfs-progs print the bit without naming it.
    let ro = sb
        .lines()
        .find_map(|l| l.strip_prefix("compat_ro_flags"))
        .and_then(|v| u64::from_str_radix(v.trim().trim_start_matches("0x"), 16).ok())
        .expect("compat_ro_flags");
    assert!(ro & (1 << 2) != 0, "compat_ro: {sb}");
    {
        let mut fs = mount(&img.0);
        let root = fs.root_ino();
        fs.unlink(root, "v").unwrap();
        fs.sync().unwrap();
    }
    check(&img.0);
    let dump = Command::new("btrfs")
        .args(["inspect-internal", "dump-tree", "-t", "5"])
        .arg(&img.0)
        .output()
        .unwrap();
    assert!(!String::from_utf8_lossy(&dump.stdout).contains("VERITY_"));
}
