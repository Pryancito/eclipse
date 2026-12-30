#![cfg(feature = "std")]
//! Compressed writes (`compress=`, `chattr +c`, `btrfs.compression`): the
//! extents are zlib ones Linux reads (`btrfs restore` takes the files out
//! of the image), `btrfs check` takes the volume, and files nobody asked to
//! compress are written as before.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use btrfs::device::{BlockDevice, FileDevice};
use btrfs::fs::compress::Compression;
use btrfs::{Btrfs, Error, FileKind};

fn have_progs() -> bool {
    Command::new("mkfs.btrfs")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

struct Tmp(PathBuf);
impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn tmp(name: &str) -> Tmp {
    Tmp(std::env::temp_dir().join(format!("btrfs-compress-{}-{}", std::process::id(), name)))
}

fn mkfs(name: &str) -> Tmp {
    let p = tmp(name);
    let f = fs::File::create(&p.0).unwrap();
    f.set_len(512 << 20).unwrap();
    drop(f);
    let out = Command::new("mkfs.btrfs")
        .arg("-q")
        .arg(&p.0)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    p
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

fn progs(args: &[&str], img: &Path) -> String {
    let out = Command::new("btrfs").args(args).arg(img).output().unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "btrfs {args:?}: {text}");
    text
}

fn compressible(n: usize, seed: u8) -> Vec<u8> {
    (0..n)
        .map(|i| b"the quick brown fox "[(i / 7) % 20].wrapping_add(seed))
        .collect()
}

fn read_all(fs: &mut Btrfs, ino: u64) -> Vec<u8> {
    let st = fs.stat(ino).unwrap();
    let mut b = vec![0u8; st.size as usize];
    let n = fs.read(ino, 0, &mut b).unwrap();
    b.truncate(n);
    b
}

/// The number of zlib extent items in the image's trees.
fn zlib_items(img: &Path) -> usize {
    progs(&["inspect-internal", "dump-tree", "-t", "fs"], img)
        .lines()
        .filter(|l| l.contains("compression 1"))
        .count()
}

#[test]
fn compress_mount_option_writes_zlib_extents_linux_reads() {
    if !have_progs() {
        return;
    }
    let img = mkfs("mount");
    let a = compressible(1 << 20, 0);
    let b = compressible(300_000, 3);
    {
        let mut fs = mount(&img.0);
        fs.set_compression(Some(Compression {
            kind: btrfs::structs::COMPRESS_ZLIB,
            level: 0,
            force: false,
        }));
        let top = fs.root_ino();
        let fa = fs.create(top, "a", FileKind::Regular, 0o644, 0).unwrap();
        fs.write(fa, 0, &a).unwrap();
        let fb = fs.create(top, "b", FileKind::Regular, 0o644, 0).unwrap();
        for (i, c) in b.chunks(4096 * 3 + 17).enumerate() {
            fs.write(fb, (i * (4096 * 3 + 17)) as u64, c).unwrap();
        }
        // Over the middle of a compressed extent, and a truncate inside one.
        fs.write(fa, 200_000, b"PATCHED IN THE MIDDLE").unwrap();
        fs.truncate(fa, 900_001).unwrap();
        let mut want = a.clone();
        want[200_000..200_021].copy_from_slice(b"PATCHED IN THE MIDDLE");
        want.truncate(900_001);
        assert_eq!(read_all(&mut fs, fa), want);
        assert_eq!(read_all(&mut fs, fb), b);
        fs.sync().unwrap();
    }
    assert!(zlib_items(&img.0) >= 8, "no zlib extents");
    progs(&["check", "--readonly", "--check-data-csum"], &img.0);
    let out = tmp("restore");
    fs::create_dir_all(&out.0).unwrap();
    let r = Command::new("btrfs")
        .args(["restore", "-i"])
        .arg(&img.0)
        .arg(&out.0)
        .output()
        .unwrap();
    assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
    let mut want = a.clone();
    want[200_000..200_021].copy_from_slice(b"PATCHED IN THE MIDDLE");
    want.truncate(900_001);
    assert_eq!(fs::read(out.0.join("a")).unwrap(), want);
    assert_eq!(fs::read(out.0.join("b")).unwrap(), b);
}

#[test]
fn compression_property_is_validated_inherited_and_compresses() {
    if !have_progs() {
        return;
    }
    let img = mkfs("prop");
    let data = compressible(512 << 10, 1);
    {
        let mut fs = mount(&img.0);
        let top = fs.root_ino();
        let d = fs.create(top, "d", FileKind::Dir, 0o755, 0).unwrap();
        for bad in [&b"foo"[..], b"lz", b"zli", b"zst", b"zl:9"] {
            assert!(matches!(
                fs.set_prop(d, b"btrfs.compression", bad),
                Err(Error::Invalid)
            ));
        }
        assert!(matches!(
            fs.set_prop(d, b"btrfs.nothing", b"zlib"),
            Err(Error::Invalid)
        ));
        fs.set_prop(d, b"btrfs.compression", b"lzo").unwrap();
        fs.set_prop(d, b"btrfs.compression", b"zlib:3").unwrap();
        fs.set_prop(d, b"btrfs.compression", b"lzo").unwrap();
        let sub = fs.create(d, "sub", FileKind::Dir, 0o755, 0).unwrap();
        let f = fs.create(sub, "f", FileKind::Regular, 0o644, 0).unwrap();
        assert_eq!(
            fs.get_xattr(f, b"btrfs.compression").unwrap().as_deref(),
            Some(&b"lzo"[..])
        );
        let sv = fs.subvol_create(d, "sv").unwrap();
        let svr = fs.subvol_root_ino(sv);
        assert_eq!(
            fs.get_xattr(svr, b"btrfs.compression").unwrap().as_deref(),
            Some(&b"lzo"[..])
        );
        fs.write(f, 0, &data).unwrap();
        // Nobody asked for the top directory: written as before.
        let plain = fs
            .create(top, "plain", FileKind::Regular, 0o644, 0)
            .unwrap();
        fs.write(plain, 0, &data).unwrap();
        fs.set_prop(d, b"btrfs.compression", b"").unwrap();
        assert_eq!(fs.get_xattr(d, b"btrfs.compression").unwrap(), None);
        assert_eq!(read_all(&mut fs, f), data);
        fs.sync().unwrap();
    }
    let n = zlib_items(&img.0);
    assert!(n >= 4 && n <= 4, "zlib items {n}: only f's 4 pieces");
    progs(&["check", "--readonly", "--check-data-csum"], &img.0);
    let props = Command::new("btrfs")
        .args(["property", "get", "-t", "f"])
        .output();
    let _ = props;
}

/// btrfs/037: a forced compressed write, a preallocation over it and a
/// truncate inside the preallocated range.
#[test]
fn forced_write_then_falloc_then_truncate_checks() {
    if !have_progs() {
        return;
    }
    let img = mkfs("falloc");
    {
        let mut fs = mount(&img.0);
        fs.set_compression(Some(Compression {
            kind: btrfs::structs::COMPRESS_ZLIB,
            level: 0,
            force: true,
        }));
        let top = fs.root_ino();
        let f = fs
            .create(top, "foobar", FileKind::Regular, 0o644, 0)
            .unwrap();
        fs.write(f, 266978, &vec![6u8; 18670]).unwrap();
        if std::env::var("STEP").map_or(true, |v| v != "1") {
            fs.fallocate(f, 26450, 665194, false).unwrap();
        }
        if std::env::var("STEP").map_or(true, |v| v != "1" && v != "2") {
            fs.truncate(f, 542872).unwrap();
        }
        fs.sync().unwrap();
    }
    let out = Command::new("btrfs")
        .args(["check", "--readonly"])
        .arg(&img.0)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// btrfs/041: forced compression, two extents, then small writes inside
/// the first one; the data reads back, mounted and through `btrfs restore`.
#[test]
fn forced_writes_split_extents_read_back() {
    if !have_progs() {
        return;
    }
    let img = mkfs("split");
    let mut want = vec![0xffu8; 100_000];
    want.extend(vec![0xaau8; 100_000]);
    want[10_000..10_002].fill(0x1e);
    want[33_000..33_011].fill(0xd0);
    want[99_000..99_100].fill(0xbc);
    {
        let mut fs = mount(&img.0);
        fs.set_compression(Some(Compression {
            kind: btrfs::structs::COMPRESS_ZLIB,
            level: 0,
            force: true,
        }));
        let top = fs.root_ino();
        let f = fs.create(top, "foo", FileKind::Regular, 0o644, 0).unwrap();
        fs.write(f, 0, &vec![0xffu8; 100_000]).unwrap();
        fs.sync().unwrap();
        fs.write(f, 100_000, &vec![0xaau8; 100_000]).unwrap();
        fs.sync().unwrap();
        fs.write(f, 10_000, &[0x1e; 2]).unwrap();
        fs.write(f, 33_000, &[0xd0; 11]).unwrap();
        fs.write(f, 99_000, &[0xbc; 100]).unwrap();
        assert!(read_all(&mut fs, f) == want, "mounted read differs");
        fs.sync().unwrap();
    }
    progs(&["check", "--readonly", "--check-data-csum"], &img.0);
    let out = tmp("split-restore");
    fs::create_dir_all(&out.0).unwrap();
    let r = Command::new("btrfs")
        .args(["restore"])
        .arg(&img.0)
        .arg(&out.0)
        .output()
        .unwrap();
    assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
    assert!(
        fs::read(out.0.join("foo")).unwrap() == want,
        "restored data differs"
    );
}

/// A volume still alive after a `mkfs` over its device writes nothing more
/// there: the new filesystem stays whole (btrfs/004 then 024).
#[test]
fn a_volume_whose_device_was_reformatted_writes_nothing() {
    if !have_progs() {
        return;
    }
    let img = mkfs("reformat");
    let mut old = mount(&img.0);
    let top = old.root_ino();
    let f = old.create(top, "f", FileKind::Regular, 0o644, 0).unwrap();
    old.write(f, 0, b"before").unwrap();
    old.sync().unwrap();
    let out = Command::new("mkfs.btrfs")
        .args(["-q", "-f"])
        .arg(&img.0)
        .output()
        .unwrap();
    assert!(out.status.success());
    for i in 0..64u64 {
        let _ = old.create(top, &format!("late{i}"), FileKind::Regular, 0o644, 0);
        let _ = old.write(f, i * 4096, &[7u8; 4096]);
    }
    assert!(old.sync().is_err(), "the old volume wrote over the new one");
    drop(old);
    progs(&["check", "--readonly"], &img.0);
}

/// btrfs/059: `chattr +c` is the `btrfs.compression` property too, and a
/// file made in the directory gets it; `chattr -c` takes it away again.
#[test]
fn chattr_c_sets_the_compression_property() {
    if !have_progs() {
        return;
    }
    const INODE_COMPRESS: u64 = 1 << 11;
    let img = mkfs("chattr");
    let mut fs = mount(&img.0);
    let top = fs.root_ino();
    let d = fs.create(top, "testdir", FileKind::Dir, 0o755, 0).unwrap();
    let fl = fs.inode_flags(d).unwrap();
    fs.set_inode_flags(d, fl | INODE_COMPRESS).unwrap();
    assert_eq!(
        fs.get_xattr(d, b"btrfs.compression").unwrap().as_deref(),
        Some(&b"zlib"[..])
    );
    let f1 = fs.create(d, "file1", FileKind::Regular, 0o644, 0).unwrap();
    assert_eq!(
        fs.get_xattr(f1, b"btrfs.compression").unwrap().as_deref(),
        Some(&b"zlib"[..])
    );
    let fl = fs.inode_flags(d).unwrap();
    fs.set_inode_flags(d, fl & !INODE_COMPRESS).unwrap();
    assert_eq!(fs.get_xattr(d, b"btrfs.compression").unwrap(), None);
    let f2 = fs.create(d, "file2", FileKind::Regular, 0o644, 0).unwrap();
    assert_eq!(fs.get_xattr(f2, b"btrfs.compression").unwrap(), None);
    assert!(fs.get_xattr(f1, b"btrfs.compression").unwrap().is_some());
}

/// btrfs/109: a reflink copy of a compressed file shares extents with
/// checksums, so the copy has them too.
#[test]
fn reflink_of_a_compressed_file_keeps_checksums() {
    if !have_progs() {
        return;
    }
    let img = mkfs("reflink");
    {
        let mut fs = mount(&img.0);
        fs.set_compression(Some(Compression {
            kind: btrfs::structs::COMPRESS_ZLIB,
            level: 0,
            force: false,
        }));
        let top = fs.root_ino();
        let foo = fs.create(top, "foo", FileKind::Regular, 0o644, 0).unwrap();
        fs.write(foo, 0, &vec![0xaa; 100 << 10]).unwrap();
        fs.sync().unwrap();
        fs.write(foo, 0, &vec![0xbb; 40 << 10]).unwrap();
        fs.write(foo, 100 << 10, &vec![0xcc; 100 << 10]).unwrap();
        let bar = fs.create(top, "bar", FileKind::Regular, 0o644, 0).unwrap();
        fs.clone_range(foo, 0, bar, 0, 0).unwrap();
        assert!(read_all(&mut fs, bar) == read_all(&mut fs, foo));
        fs.sync().unwrap();
    }
    progs(&["check", "--readonly", "--check-data-csum"], &img.0);
}
