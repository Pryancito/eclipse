#![cfg(feature = "std")]
//! A volume whose metadata does not match its checksums is not changed
//! through the corrupt part, as Linux refuses it (xfstests ext4/010, 012,
//! 015, 018). The corruptions are made with e2fsprogs; skipped without them.

use std::fs;
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use ext4::device::{BlockDevice, FileDevice};
use ext4::{Ext4, FileKind};

fn have_progs() -> bool {
    ["mkfs.ext4", "debugfs", "dumpe2fs"]
        .iter()
        .all(|p| Command::new(p).arg("-V").output().is_ok())
}

struct Img(PathBuf);
impl Drop for Img {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn mkfs(name: &str, args: &[&str]) -> Img {
    let p = std::env::temp_dir().join(format!("ext4-corrupt-{}-{}.img", std::process::id(), name));
    fs::File::create(&p).unwrap().set_len(64 << 20).unwrap();
    let out = Command::new("mkfs.ext4")
        .args(["-q", "-F", "-b", "4096"])
        .args(args)
        .arg(&p)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Img(p)
}

fn mount(img: &Path) -> ext4::Result<Ext4> {
    let f = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(img)
        .unwrap();
    let dev: Arc<dyn BlockDevice> = Arc::new(FileDevice::open(f).unwrap());
    Ext4::mount(dev, false)
}

fn debugfs(img: &Path, cmd: &str, write: bool) -> String {
    let mut c = Command::new("debugfs");
    if write {
        c.arg("-w");
    }
    let out = c.args(["-R", cmd]).arg(img).output().unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn poke(img: &Path, at: u64, bytes: &[u8]) {
    let mut f = fs::OpenOptions::new().write(true).open(img).unwrap();
    f.seek(SeekFrom::Start(at)).unwrap();
    f.write_all(bytes).unwrap();
}

/// The block of `path`'s first extent tree block (`ex` level 0 index).
fn first_number(text: &str, after: &str) -> u64 {
    let line = text
        .lines()
        .find(|l| l.contains(after))
        .unwrap_or_else(|| panic!("{after}: {text}"));
    let tail = &line[line.find(after).unwrap() + after.len()..];
    tail.trim()
        .split(|c: char| !c.is_ascii_digit())
        .next()
        .unwrap()
        .parse()
        .unwrap()
}

#[test]
fn zapped_inode_bitmaps_take_no_new_inodes() {
    if !have_progs() {
        return;
    }
    let img = mkfs("ibitmap", &[]);
    let groups = String::from_utf8_lossy(
        &Command::new("dumpe2fs")
            .arg("-g")
            .arg(&img.0)
            .output()
            .unwrap()
            .stdout,
    )
    .into_owned();
    for line in groups.lines().skip(1) {
        // group:block:superblock:range_of_gdt:range_of_reserved:inode_bitmap:...
        if let Some(b) = line.split(':').nth(5).and_then(|v| v.parse::<u64>().ok()) {
            poke(&img.0, b * 4096, &[0xFFu8; 64]);
        }
    }
    let mut fs = mount(&img.0).unwrap();
    let root = fs.root_ino();
    assert!(fs
        .create_as(root, "file0", FileKind::Regular, 0o644, 0, 0, 0)
        .is_err());
}

#[test]
fn a_zapped_journal_superblock_refuses_the_mount() {
    if !have_progs() {
        return;
    }
    let img = mkfs("journal", &["-O", "has_journal"]);
    assert!(mount(&img.0).is_ok());
    let blk = first_number(&debugfs(&img.0, "bmap <8> 0", false), "");
    poke(&img.0, blk * 4096, &[0u8; 4096]);
    assert!(mount(&img.0).is_err());
}

#[test]
fn a_corrupt_extent_block_is_not_written_through() {
    if !have_progs() {
        return;
    }
    let img = mkfs("extent", &[]);
    {
        let mut fs = mount(&img.0).unwrap();
        let root = fs.root_ino();
        let f = fs
            .create_as(root, "big", FileKind::Regular, 0o644, 0, 0, 0)
            .unwrap();
        // Holes every other block: more extents than the inode holds.
        for k in (0..40u64).step_by(2) {
            fs.write(f, k * 4096, &[1u8; 4096]).unwrap();
        }
        fs.sync().unwrap();
    }
    let ex = debugfs(&img.0, "ex /big", false);
    let leaf = ex
        .lines()
        .find(|l| l.trim_start().starts_with("0/ 1"))
        .unwrap_or_else(|| panic!("no index level: {ex}"));
    let blk: u64 = leaf.split_whitespace().nth(7).unwrap().parse().unwrap();
    poke(&img.0, blk * 4096 + 8, b"bbbbbbbb");
    let mut fs = mount(&img.0).unwrap();
    let root = fs.root_ino();
    let f = fs.lookup(root, "big").unwrap();
    assert!(fs.write(f, 1 << 20, b"moo").is_err());
}

#[test]
fn a_corrupt_xattr_block_takes_no_new_attributes() {
    if !have_progs() {
        return;
    }
    let img = mkfs("xattr", &[]);
    {
        let mut fs = mount(&img.0).unwrap();
        let root = fs.root_ino();
        let f = fs
            .create_as(root, "attrfile", FileKind::Regular, 0o644, 0, 0, 0)
            .unwrap();
        fs.xattr_set(f, 1, b"key", Some(&[b'v'; 300]), 0).unwrap();
        fs.sync().unwrap();
    }
    let blk = first_number(&debugfs(&img.0, "stat /attrfile", false), "File ACL:");
    assert_ne!(blk, 0);
    poke(&img.0, blk * 4096 + 20, b"bbbbbbbb");
    let mut fs = mount(&img.0).unwrap();
    let root = fs.root_ino();
    let f = fs.lookup(root, "attrfile").unwrap();
    assert!(fs
        .xattr_set(f, 1, b"newkey", Some(&[b'v'; 300]), 0)
        .is_err());
}

/// An orphan list that starts at a reserved inode (or past the last) is
/// dropped, and the volume mounts (`ext4_orphan_get`, ext4/038).
#[test]
fn a_bad_orphan_list_is_dropped_not_fatal() {
    if !have_progs() {
        return;
    }
    for ino in [1u32, 7, 10, 99_999_999] {
        let img = mkfs("orphan", &[]);
        debugfs(&img.0, &format!("ssv last_orphan {ino}"), true);
        let mut fs = mount(&img.0).unwrap_or_else(|e| panic!("orphan {ino}: {e:?}"));
        fs.sync().unwrap();
        drop(fs);
        let sb = debugfs(&img.0, "stats", false);
        assert!(!sb.contains("Last orphan"), "{ino}: {sb}");
    }
}

/// Small groups (`mke2fs -g 256`, ext4/058): many of them, each with its
/// tables, and the volume mounts and takes files.
#[test]
fn small_block_groups_mount() {
    if !have_progs() {
        return;
    }
    // 1 KiB blocks: 256 groups, 16 descriptors a block, 16 meta groups.
    let img = mkfs("g256", &["-b", "1024", "-g", "256"]);
    let mut fs = mount(&img.0).expect("a volume of 256-block groups");
    let root = fs.root_ino();
    let f = fs
        .create_as(root, "f", FileKind::Regular, 0o644, 0, 0, 0)
        .unwrap();
    for k in 0..40 {
        let d = fs
            .create_as(root, &format!("d{k}"), FileKind::Dir, 0o755, 0, 0, 0)
            .unwrap();
        fs.create_as(d, "x", FileKind::Regular, 0o644, 0, 0, 0)
            .unwrap();
    }
    fs.write(f, 0, &vec![1u8; 20 << 20]).unwrap();
    fs.sync().unwrap();
    drop(fs);
    let out = Command::new("e2fsck")
        .arg("-fn")
        .arg(&img.0)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
}

/// Multiple mount protection (ext4/011): a mount claims the MMP block and
/// unmount leaves it clean for e2fsck; a block that fails its checksum
/// refuses the mount until e2fsck repairs it.
#[test]
fn the_mmp_block_is_claimed_released_and_checked() {
    if !have_progs() {
        return;
    }
    let img = mkfs("mmp", &["-O", "mmp", "-E", "mmp_update_interval=2"]);
    let stats = debugfs(&img.0, "stats", false);
    let blk = first_number(&stats, "MMP block number:");
    {
        let mut fs = mount(&img.0).expect("a volume with mmp mounts");
        let root = fs.root_ino();
        fs.create_as(root, "file0", FileKind::Regular, 0o644, 0, 0, 0)
            .unwrap();
        fs.unmount().unwrap();
    }
    let out = Command::new("e2fsck")
        .arg("-fn")
        .arg(&img.0)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    poke(&img.0, blk * 4096 + 16, b"bbbbbbbb");
    assert!(
        mount(&img.0).is_err(),
        "a corrupt MMP block refuses the mount"
    );
    let fix = Command::new("e2fsck")
        .arg("-fy")
        .arg(&img.0)
        .output()
        .unwrap();
    assert!(fix.status.code().unwrap_or(8) < 4);
    assert!(mount(&img.0).is_ok(), "repaired, it mounts");
}
