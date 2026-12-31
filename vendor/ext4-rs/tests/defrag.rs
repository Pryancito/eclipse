#![cfg(feature = "std")]
//! `EXT4_IOC_MOVE_EXT` (e4defrag, xfstests ext4/020 301-308, generic/018
//! 324): a file's blocks trade places with a donor's, its data moves with
//! them, and moving back gives the first layout again. Checked with
//! e2fsck; skipped without e2fsprogs.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use ext4::device::{BlockDevice, FileDevice};
use ext4::{Error, Ext4, FileKind};

fn have_progs() -> bool {
    ["mkfs.ext4", "e2fsck"]
        .iter()
        .all(|p| Command::new(p).arg("-V").output().is_ok())
}

struct Img(PathBuf);
impl Drop for Img {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn mkfs(name: &str, bs: &str) -> Img {
    let p = std::env::temp_dir().join(format!("ext4-defrag-{}-{}.img", std::process::id(), name));
    fs::File::create(&p).unwrap().set_len(64 << 20).unwrap();
    let out = Command::new("mkfs.ext4")
        .args(["-q", "-F", "-r", "1", "-b", bs])
        .arg(&p)
        .output()
        .unwrap();
    assert!(out.status.success());
    Img(p)
}

fn mount(img: &Path) -> Ext4 {
    let f = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(img)
        .unwrap();
    let dev: Arc<dyn BlockDevice> = Arc::new(FileDevice::open(f).unwrap());
    let mut fs = Ext4::mount(dev, false).unwrap();
    fs.set_clock(|| (1_767_000_000, 0));
    fs
}

fn check(img: &Path) {
    let out = Command::new("e2fsck").arg("-fn").arg(img).output().unwrap();
    let text =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "e2fsck -fn:\n{text}");
}

fn read_all(fs: &mut Ext4, f: u64) -> Vec<u8> {
    let size = fs.stat(f).unwrap().size;
    let mut b = vec![0; size as usize];
    fs.read(f, 0, &mut b).unwrap();
    b
}

fn layout(fs: &mut Ext4, f: u64) -> Vec<(u64, u64, u64, bool)> {
    fs.file_extents(f, 0, u64::MAX)
        .unwrap()
        .into_iter()
        .map(|e| (e.logical, e.physical, e.length, e.unwritten))
        .collect()
}

#[test]
fn blocks_trade_places_and_the_data_moves_with_them() {
    if !have_progs() {
        return;
    }
    let img = mkfs("swap", "4096");
    let bs = 4096u64;
    let (before, orig_layout) = {
        let mut fs = mount(&img.0);
        let root = fs.root_ino();
        let f = fs.create(root, "f", FileKind::Regular, 0o644, 0).unwrap();
        // Fragments: unwritten runs with holes between, then data over
        // some of them (as ext4/308 makes them).
        for k in 0..10u64 {
            fs.fallocate(f, k * 100 * bs, 4 * bs, false).unwrap();
        }
        fs.fallocate(f, 0, 500 * bs, false).unwrap();
        for k in 0..10u64 {
            fs.write(f, k * 123_400, &vec![k as u8 + 1; 1234]).unwrap();
        }
        let donor = fs
            .create(root, "donor", FileKind::Regular, 0o644, 0)
            .unwrap();
        fs.fallocate(donor, 0, 1200 * bs, false).unwrap();
        fs.sync().unwrap();
        let before = read_all(&mut fs, f);
        let orig_layout = layout(&mut fs, f);
        let donor_layout = layout(&mut fs, donor);
        let blocks = (fs.stat(f).unwrap().blocks, fs.stat(donor).unwrap().blocks);
        let size = fs.stat(f).unwrap().size.div_ceil(bs);
        let (moved, r) = fs.move_extents(f, donor, 0, 0, size);
        // The tail past the last extent is "no data", as Linux says it.
        assert!(matches!(r, Ok(()) | Err(Error::NoData)), "{r:?}");
        assert!(moved >= 500, "{moved}");
        assert_eq!(read_all(&mut fs, f), before);
        let after = layout(&mut fs, f);
        assert_ne!(after, orig_layout);
        // Every block of the file is now one the donor had.
        let had: Vec<(u64, u64)> = donor_layout.iter().map(|e| (e.1, e.1 + e.2)).collect();
        for e in &after {
            assert!(
                had.iter().any(|&(a, b)| a <= e.1 && e.1 + e.2 <= b),
                "{e:?}"
            );
        }
        assert_eq!(
            (fs.stat(f).unwrap().blocks, fs.stat(donor).unwrap().blocks),
            blocks
        );
        fs.sync().unwrap();
        (before, orig_layout)
    };
    check(&img.0);
    // Back again: the first layout.
    let mut fs = mount(&img.0);
    let root = fs.root_ino();
    let f = fs.lookup(root, "f").unwrap();
    let donor = fs.lookup(root, "donor").unwrap();
    let size = fs.stat(f).unwrap().size.div_ceil(bs);
    let (moved, _) = fs.move_extents(f, donor, 0, 0, size);
    assert!(moved >= 500);
    assert_eq!(read_all(&mut fs, f), before);
    let back: Vec<_> = layout(&mut fs, f)
        .into_iter()
        .map(|e| (e.0, e.1, e.2))
        .collect();
    let first: Vec<_> = orig_layout.iter().map(|e| (e.0, e.1, e.2)).collect();
    assert_eq!(back, first);
    fs.sync().unwrap();
    drop(fs);
    check(&img.0);
}

#[test]
fn bad_moves_are_refused_as_linux_refuses_them() {
    if !have_progs() {
        return;
    }
    let img = mkfs("bad", "1024");
    let mut fs = mount(&img.0);
    let root = fs.root_ino();
    let a = fs.create(root, "a", FileKind::Regular, 0o644, 0).unwrap();
    fs.write(a, 0, &vec![1; 16 << 10]).unwrap();
    let b = fs.create(root, "b", FileKind::Regular, 0o644, 0).unwrap();
    fs.write(b, 0, &vec![2; 4 << 10]).unwrap();
    // A hole in the donor's range.
    fs.write(b, 12 << 10, &vec![2; 4 << 10]).unwrap();
    let empty = fs.create(root, "e", FileKind::Regular, 0o644, 0).unwrap();
    let d = fs.create(root, "d", FileKind::Dir, 0o755, 0).unwrap();
    let err = |r: (u64, ext4::Result<()>)| r.1.unwrap_err();
    assert!(matches!(
        err(fs.move_extents(a, a, 0, 0, 4)),
        Error::Invalid
    ));
    assert!(matches!(
        err(fs.move_extents(a, d, 0, 0, 4)),
        Error::Invalid
    ));
    assert!(matches!(
        err(fs.move_extents(a, empty, 0, 0, 4)),
        Error::Invalid
    ));
    // Not at the same place in a page (four 1K blocks).
    assert!(matches!(
        err(fs.move_extents(a, b, 1, 2, 1)),
        Error::Invalid
    ));
    // Past the end of either file.
    assert!(matches!(
        err(fs.move_extents(a, b, 16, 0, 4)),
        Error::Invalid
    ));
    assert!(matches!(
        err(fs.move_extents(a, b, 0, 0, 16)),
        Error::NoData
    ));
    let (moved, r) = fs.move_extents(a, b, 0, 0, 4);
    assert_eq!((moved, r.is_ok()), (4, true));
    let mut got = vec![0; 16 << 10];
    fs.read(a, 0, &mut got).unwrap();
    assert!(got.iter().all(|&x| x == 1));
    fs.sync().unwrap();
    drop(fs);
    check(&img.0);
}
