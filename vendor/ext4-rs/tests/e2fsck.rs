#![cfg(feature = "std")]
//! Volumes `mkfs.ext4` made, changed by this code, must pass `e2fsck -fn`
//! (xfstests runs it after every test), and what was written must read
//! back through `debugfs`, which is e2fsprogs' own reading of the volume.
//!
//! Skipped when e2fsprogs is not installed.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use ext4::device::{BlockDevice, FileDevice};
use ext4::{Ext4, FileKind};

fn have_progs() -> bool {
    Command::new("mkfs.ext4").arg("-V").output().is_ok()
        && Command::new("e2fsck").arg("-V").output().is_ok()
}

struct Img(PathBuf);
impl Drop for Img {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn mkfs(name: &str, mib: u64, args: &[&str]) -> Img {
    let p = std::env::temp_dir().join(format!("ext4-check-{}-{}.img", std::process::id(), name));
    let f = fs::File::create(&p).unwrap();
    f.set_len(mib << 20).unwrap();
    drop(f);
    let out = Command::new("mkfs.ext4")
        .arg("-q")
        .arg("-F")
        .args(args)
        .arg(&p)
        .output()
        .unwrap();
    assert!(out.status.success(), "mkfs.ext4: {}", String::from_utf8_lossy(&out.stderr));
    Img(p)
}

fn clock() -> (u64, u32) {
    let d = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    (d.as_secs(), d.subsec_nanos())
}

fn mount(img: &Path) -> Ext4 {
    let f = fs::OpenOptions::new().read(true).write(true).open(img).unwrap();
    let dev: Arc<dyn BlockDevice> = Arc::new(FileDevice::open(f).unwrap());
    let mut fs = Ext4::mount(dev, false).unwrap();
    fs.set_clock(clock);
    fs
}

fn check(img: &Path) {
    let out = Command::new("e2fsck").arg("-fn").arg(img).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned()
        + &String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "e2fsck -fn:\n{text}");
}

fn debugfs(img: &Path, cmd: &str) -> Vec<u8> {
    let out = Command::new("debugfs").arg("-R").arg(cmd).arg(img).output().unwrap();
    out.stdout
}

fn pattern(n: usize, seed: u8) -> Vec<u8> {
    (0..n).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed)).collect()
}

fn workload(fs: &mut Ext4) {
    let root = fs.root_ino();
    // Files of several sizes.
    for (i, size) in [0usize, 1, 4095, 4096, 4097, 100_000, 1 << 20].iter().enumerate() {
        let ino = fs.create(root, &format!("f{i}"), FileKind::Regular, 0o644, 0).unwrap();
        let data = pattern(*size, i as u8);
        assert_eq!(fs.write(ino, 0, &data).unwrap(), *size);
    }
    // A sparse file, and one written in many pieces (a deep extent tree).
    let sp = fs.create(root, "sparse", FileKind::Regular, 0o600, 0).unwrap();
    fs.write(sp, 10 << 20, b"end").unwrap();
    let frag = fs.create(root, "frag", FileKind::Regular, 0o600, 0).unwrap();
    for k in 0..1500u64 {
        fs.write(frag, k * 8192, &pattern(100, k as u8)).unwrap();
    }
    // Directories, nested, many entries.
    let d = fs.create(root, "dir", FileKind::Dir, 0o755, 0).unwrap();
    let sub = fs.create(d, "sub", FileKind::Dir, 0o755, 0).unwrap();
    for k in 0..400 {
        fs.create(sub, &format!("entry-with-a-longish-name-{k}"), FileKind::Regular, 0o644, 0)
            .unwrap();
    }
    for k in (0..400).step_by(3) {
        fs.unlink(sub, &format!("entry-with-a-longish-name-{k}")).unwrap();
    }
    // Links, symlinks, special files.
    let f1 = fs.lookup(root, "f1").unwrap();
    fs.link(d, "hard", f1).unwrap();
    fs.symlink(root, "fast", b"f1").unwrap();
    let long = vec![b'x'; 300];
    fs.symlink(root, "slow", &long).unwrap();
    fs.create(root, "fifo", FileKind::Fifo, 0o644, 0).unwrap();
    fs.create(root, "chr", FileKind::CharDevice, 0o644, ext4::linux_makedev(1, 3)).unwrap();
    fs.create(root, "blk", FileKind::BlockDevice, 0o644, ext4::linux_makedev(259, 70000)).unwrap();
    // Renames: in a directory, across, over a file, a directory moved.
    fs.rename(root, "f2", root, "f2-renamed").unwrap();
    fs.rename(root, "f3", d, "f3-moved").unwrap();
    fs.rename(root, "f4", d, "hard").unwrap();
    let e = fs.create(root, "empty", FileKind::Dir, 0o755, 0).unwrap();
    let _ = e;
    fs.rename(root, "empty", sub, "moved-dir").unwrap();
    // Truncations.
    let f6 = fs.lookup(root, "f6").unwrap();
    fs.truncate(f6, 5000).unwrap();
    let f5 = fs.lookup(root, "f5").unwrap();
    fs.truncate(f5, 300_000).unwrap();
    // Extended attributes: small ones in the inode, big in a block.
    fs.xattr_set(f6, ext4::xattr::INDEX_USER, b"small", Some(b"value"), 0).unwrap();
    fs.xattr_set(f6, ext4::xattr::INDEX_USER, b"big", Some(&[7u8; 600]), 0).unwrap();
    fs.xattr_set(f5, ext4::xattr::INDEX_TRUSTED, b"t", Some(b"1"), 0).unwrap();
    fs.xattr_set(f5, ext4::xattr::INDEX_TRUSTED, b"t", None, 0).unwrap();
    // Preallocation, holes punched, zeroed ranges.
    let pre = fs.create(root, "prealloc", FileKind::Regular, 0o644, 0).unwrap();
    fs.fallocate(pre, 0, 1 << 20, false).unwrap();
    fs.write(pre, 5000, b"inside").unwrap();
    fs.fallocate(pre, 1 << 20, 1 << 20, true).unwrap();
    let f7 = fs.create(root, "f7", FileKind::Regular, 0o644, 0).unwrap();
    fs.write(f7, 0, &pattern(1 << 20, 7)).unwrap();
    fs.punch_hole(f7, 100_000, 200_000).unwrap();
    fs.zero_range(f7, 500_000, 100_001, true).unwrap();
    assert_eq!(fs.seek_data_hole(f7, false, 0).unwrap(), Some(100_000u64.div_ceil(fs.block_size() as u64) * fs.block_size() as u64));
    // Removals.
    fs.unlink(root, "f0").unwrap();
    let rm = fs.create(root, "rmdir", FileKind::Dir, 0o755, 0).unwrap();
    fs.create(rm, "x", FileKind::Regular, 0o644, 0).unwrap();
    assert_eq!(fs.unlink(root, "rmdir"), Err(ext4::Error::NotEmpty));
    fs.unlink(rm, "x").unwrap();
    fs.unlink(root, "rmdir").unwrap();
}

fn verify(fs: &mut Ext4, img: &Path) {
    let root = fs.root_ino();
    let f6 = fs.lookup(root, "f6").unwrap();
    let mut buf = vec![0u8; 5000];
    assert_eq!(fs.read(f6, 0, &mut buf).unwrap(), 5000);
    assert_eq!(buf, pattern(5000, 6));
    assert_eq!(debugfs(img, "cat /f6"), pattern(5000, 6));
    let mut want = pattern(100_000, 5);
    want.resize(300_000, 0);
    assert_eq!(debugfs(img, "cat /f5"), want);
    assert_eq!(debugfs(img, "cat /dir/hard"), pattern(4097, 4));
    let frag = debugfs(img, "cat /frag");
    assert_eq!(frag.len(), 1499 * 8192 + 100);
    for k in [0usize, 1, 700, 1499] {
        assert_eq!(&frag[k * 8192..k * 8192 + 100], &pattern(100, k as u8)[..]);
    }
    let mut want7 = pattern(1 << 20, 7);
    want7[100_000..300_000].fill(0);
    want7[500_000..600_001].fill(0);
    assert_eq!(debugfs(img, "cat /f7"), want7);
    let pre = debugfs(img, "cat /prealloc");
    assert_eq!(pre.len(), 1 << 20);
    assert_eq!(&pre[5000..5006], b"inside");
    assert!(pre[..5000].iter().all(|&b| b == 0));
    let sp = debugfs(img, "cat /sparse");
    assert_eq!(sp.len(), (10 << 20) + 3);
    assert_eq!(&sp[10 << 20..], b"end");
    assert!(sp[..10 << 20].iter().all(|&b| b == 0));
    let slow = fs.lookup(root, "slow").unwrap();
    assert_eq!(fs.read_link(slow).unwrap(), vec![b'x'; 300]);
    let ls = String::from_utf8_lossy(&debugfs(img, "ls -l /dir/sub")).into_owned();
    assert!(ls.contains("moved-dir"), "{ls}");
    assert!(!ls.contains("entry-with-a-longish-name-0 "), "{ls}");
    assert_eq!(
        fs.xattr_get(f6, ext4::xattr::INDEX_USER, b"big").unwrap(),
        vec![7u8; 600]
    );
}

fn run(name: &str, mib: u64, args: &[&str]) {
    if !have_progs() {
        eprintln!("e2fsprogs missing: skipped");
        return;
    }
    let img = mkfs(name, mib, args);
    {
        let mut fs = mount(&img.0);
        workload(&mut fs);
        fs.sync().unwrap();
    }
    check(&img.0);
    let mut fs = mount(&img.0);
    verify(&mut fs, &img.0);
}

#[test]
fn defaults_4k() {
    run("4k", 128, &[]);
}

#[test]
fn blocks_1k() {
    run("1k", 64, &["-b", "1024"]);
}

#[test]
fn no_metadata_csum() {
    run("gdtcsum", 64, &["-O", "^metadata_csum,uninit_bg"]);
}

#[test]
fn ext4_without_64bit_or_flex() {
    run("plain", 64, &["-O", "^64bit,^flex_bg"]);
}

#[test]
fn inode_128() {
    run("i128", 64, &["-I", "128"]);
}

#[test]
fn indexed_directory_made_linear() {
    if !have_progs() {
        return;
    }
    let seed = std::env::temp_dir().join(format!("ext4-seed-{}", std::process::id()));
    let _ = fs::remove_dir_all(&seed);
    fs::create_dir_all(seed.join("big")).unwrap();
    for k in 0..3000 {
        fs::write(seed.join("big").join(format!("name-{k:05}")), b"x").unwrap();
    }
    let img = mkfs("htree", 64, &["-d", seed.to_str().unwrap()]);
    fs::remove_dir_all(&seed).unwrap();
    // `e2fsck -D` indexes the directory as Linux would.
    let out = Command::new("e2fsck").arg("-fyD").arg(&img.0).output().unwrap();
    assert!(out.status.code().unwrap_or(8) <= 1, "{}", String::from_utf8_lossy(&out.stdout));
    {
        let mut fs = mount(&img.0);
        let big = fs.lookup(fs.root_ino(), "big").unwrap();
        assert!(fs.inode_flags(big).unwrap() & ext4::layout::FL_INDEX != 0);
        assert_eq!(fs.readdir(big).unwrap().len(), 3000);
        fs.lookup(big, "name-02999").unwrap();
        fs.unlink(big, "name-01000").unwrap();
        fs.create(big, "new", FileKind::Regular, 0o644, 0).unwrap();
        fs.sync().unwrap();
    }
    check(&img.0);
    let ls = String::from_utf8_lossy(&debugfs(&img.0, "ls /big")).into_owned();
    assert!(ls.contains("new") && !ls.contains("name-01000"));
}
