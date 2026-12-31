#![cfg(feature = "std")]
//! Volumes without extents (ext2/ext3, `-O ^extents`) are written as
//! Linux writes them, with indirect blocks: e2fsck finds them clean and
//! the data reads back (xfstests ext4/035, 044, 306, 309). Skipped without
//! e2fsprogs.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use ext4::device::{BlockDevice, FileDevice};
use ext4::{Ext4, FileKind};

fn have_progs() -> bool {
    ["mkfs.ext4", "e2fsck", "debugfs"]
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
    let p = std::env::temp_dir().join(format!("ext4-indirect-{}-{}.img", std::process::id(), name));
    fs::File::create(&p).unwrap().set_len(96 << 20).unwrap();
    let out = Command::new("mkfs.ext4")
        .args(["-q", "-F", "-r", "1"])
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

fn mount(img: &Path) -> Ext4 {
    let f = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(img)
        .unwrap();
    let dev: Arc<dyn BlockDevice> = Arc::new(FileDevice::open(f).unwrap());
    let mut fs = Ext4::mount(dev, false).expect("a volume without extents mounts read-write");
    fs.set_clock(clock);
    fs
}

fn clock() -> (u64, u32) {
    (1_767_000_000, 0)
}

fn check(img: &Path) {
    let out = Command::new("e2fsck").arg("-fn").arg(img).output().unwrap();
    let text =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "e2fsck -fn:\n{text}");
}

/// The flags line of `debugfs stat`: no extent flag on these files.
fn flags_of(img: &Path, path: &str) -> String {
    let out = Command::new("debugfs")
        .args(["-R", &format!("stat {path}")])
        .arg(img)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.lines()
        .find(|l| l.contains("Flags:"))
        .unwrap_or("")
        .to_string()
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

/// Writes, truncates and punches at offsets that reach the double and
/// triple indirect trees, checked against a model and by e2fsck.
fn run(name: &str, args: &[&str], bs: u64) {
    if !have_progs() {
        return;
    }
    let img = mkfs(name, args);
    let p = bs / 4;
    let triple = (12 + p + p * p) * bs;
    let spots = [
        0,
        11 * bs,
        12 * bs,
        (12 + p) * bs - 7,
        (12 + p) * bs,
        (12 + p + 3 * p) * bs + 100,
        triple - bs,
        triple,
        triple + p * p * bs + 5,
    ];
    let mut model: BTreeMap<&str, Vec<(u64, Vec<u8>)>> = BTreeMap::new();
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    {
        let mut fs = mount(&img.0);
        let root = fs.root_ino();
        let dir = fs
            .create_as(root, "d", FileKind::Dir, 0o755, 0, 0, 0)
            .unwrap();
        for k in 0..40 {
            // Enough names for the directory to need more blocks.
            fs.create_as(
                dir,
                &format!("entry-with-a-long-name-{k:04}"),
                FileKind::Regular,
                0o644,
                0,
                0,
                0,
            )
            .unwrap();
        }
        for file in ["a", "b", "c"] {
            let f = fs
                .create_as(root, file, FileKind::Regular, 0o644, 0, 0, 0)
                .unwrap();
            let writes = model.entry(file).or_default();
            for _ in 0..12 {
                let at = spots[(rng.next() % spots.len() as u64) as usize];
                let len = 1 + rng.next() % (3 * bs);
                let byte = (rng.next() % 250 + 1) as u8;
                fs.write(f, at, &vec![byte; len as usize]).unwrap();
                writes.push((at, vec![byte; len as usize]));
            }
            fs.sync().unwrap();
        }
        // b is cut back below the double tree, c is gone.
        let b = fs.lookup(root, "b").unwrap();
        fs.truncate(b, 13 * bs + 3).unwrap();
        fs.unlink(root, "c").unwrap();
        fs.sync().unwrap();
    }
    if std::env::var("KEEP").is_ok() {
        fs::copy(&img.0, format!("/tmp/ind-{name}.img")).unwrap();
    }
    check(&img.0);
    assert!(!flags_of(&img.0, "/a").contains("0x80000"));
    let mut fs = mount(&img.0);
    let root = fs.root_ino();
    for (file, cut) in [("a", u64::MAX), ("b", 13 * bs + 3)] {
        let f = fs.lookup(root, file).unwrap();
        let mut want: BTreeMap<u64, u8> = BTreeMap::new();
        for (at, data) in &model[file] {
            for (k, &v) in data.iter().enumerate() {
                want.insert(at + k as u64, v);
            }
        }
        let size = want.keys().last().map_or(0, |e| e + 1).min(cut);
        for (&at, &v) in want.range(..size) {
            let mut got = [0u8];
            fs.read(f, at, &mut got).unwrap();
            assert_eq!(got[0], v, "{file} at {at}");
        }
        // Between the writes: zeros.
        let mut got = vec![0u8; 64];
        fs.read(f, 50 * bs, &mut got).unwrap();
        if !want.range(50 * bs..50 * bs + 64).any(|_| true) && size > 50 * bs {
            assert!(got.iter().all(|&b| b == 0));
        }
    }
    // Preallocation: zeroed blocks inside the file, never past its end.
    let a = fs.lookup(root, "a").unwrap();
    let size = fs.stat(a).unwrap().size;
    assert!(fs.fallocate(a, size, bs, true).is_err());
    let b = fs.lookup(root, "b").unwrap();
    fs.write(b, 40 * bs, &vec![7u8; bs as usize]).unwrap();
    fs.punch_hole(b, 30 * bs, bs).unwrap();
    fs.fallocate(b, 30 * bs, 2 * bs, false).unwrap();
    fs.zero_range(b, 40 * bs + 1, 10, false).unwrap();
    let mut got = vec![9u8; 2 * bs as usize];
    fs.read(b, 30 * bs, &mut got).unwrap();
    assert!(
        got.iter().all(|&v| v == 0),
        "fallocated blocks read as zeros"
    );
    let mut got = [0u8; 12];
    fs.read(b, 40 * bs, &mut got).unwrap();
    assert_eq!(got, [7, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 7]);
    fs.sync().unwrap();
    drop(fs);
    check(&img.0);
}

#[test]
fn ext2_style_volume_with_1k_blocks() {
    run("1k", &["-b", "1024", "-O", "^extents,^64bit"], 1024);
}

#[test]
fn ext3_volume_with_a_journal() {
    run("ext3", &["-t", "ext3", "-b", "4096"], 4096);
}

/// Data that fills the volume leaves room for the pointer blocks that map
/// it: they are taken with the data, so the map can still be written and
/// nothing written is lost (ext4/306 fills such a volume).
#[test]
fn a_full_volume_still_writes_its_block_maps() {
    if !have_progs() {
        return;
    }
    let img = mkfs("full", &["-b", "4096", "-O", "^extents,^64bit"]);
    let mut written = 0u64;
    {
        let mut fs = mount(&img.0);
        let root = fs.root_ino();
        let f = fs
            .create_as(root, "fill", FileKind::Regular, 0o644, 0, 0, 0)
            .unwrap();
        let chunk = vec![3u8; 1 << 20];
        while let Ok(n) = fs.write(f, written, &chunk) {
            written += n as u64;
        }
        assert!(written > 60 << 20, "{written}");
        fs.sync().expect("the map of a file that filled the volume");
    }
    check(&img.0);
    let mut fs = mount(&img.0);
    let root = fs.root_ino();
    let f = fs.lookup(root, "fill").unwrap();
    assert_eq!(fs.stat(f).unwrap().size, written);
    let mut got = vec![0u8; 4096];
    fs.read(f, written - 4096, &mut got).unwrap();
    assert!(got.iter().all(|&v| v == 3));
}
