#![cfg(feature = "std")]
//! Compressed writes (`compress=`, `chattr +c`, `btrfs.compression`): the
//! extents are zlib, lzo or zstd ones Linux reads (`btrfs restore` takes the files out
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
    kind_items(img, btrfs::structs::COMPRESS_ZLIB)
}

/// The number of extent items of compression `kind` in the image's trees.
fn kind_items(img: &Path, kind: u8) -> usize {
    let want = format!("compression {}", kind);
    progs(&["inspect-internal", "dump-tree", "-t", "fs"], img)
        .lines()
        .filter(|l| l.contains(&want))
        .count()
}

#[test]
fn compress_mount_option_writes_zlib_extents_linux_reads() {
    mount_option_writes_extents_linux_reads(btrfs::structs::COMPRESS_ZLIB, "zlib");
}

#[test]
fn compress_lzo_writes_lzo_extents_linux_reads() {
    mount_option_writes_extents_linux_reads(btrfs::structs::COMPRESS_LZO, "lzo");
}

#[test]
fn compress_zstd_writes_zstd_extents_linux_reads() {
    mount_option_writes_extents_linux_reads(btrfs::structs::COMPRESS_ZSTD, "zstd");
}

fn mount_option_writes_extents_linux_reads(kind: u8, name: &str) {
    if !have_progs() {
        return;
    }
    let img = mkfs(&format!("mount-{name}"));
    let a = compressible(1 << 20, 0);
    let b = compressible(300_000, 3);
    {
        let mut fs = mount(&img.0);
        fs.set_compression(Some(Compression {
            kind,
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
    assert!(kind_items(&img.0, kind) >= 8, "no {name} extents");
    let sb = progs(&["inspect-internal", "dump-super"], &img.0);
    let flag = match name {
        "lzo" => Some("COMPRESS_LZO"),
        "zstd" => Some("COMPRESS_ZSTD"),
        _ => None,
    };
    if let Some(flag) = flag {
        assert!(sb.contains(flag), "superblock has no {flag}: {sb}");
    }
    progs(&["check", "--readonly", "--check-data-csum"], &img.0);
    // And this crate reads them back after a fresh mount.
    {
        let mut fs = mount(&img.0);
        let top = fs.root_ino();
        let fb = fs.lookup(top, "b").unwrap();
        assert_eq!(read_all(&mut fs, fb), b);
    }
    let out = tmp(&format!("restore-{name}"));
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
    // The property's algorithm, not zlib.
    let n = kind_items(&img.0, btrfs::structs::COMPRESS_LZO);
    assert!(n >= 4 && n <= 4, "lzo items {n}: only f's 4 pieces");
    assert_eq!(zlib_items(&img.0), 0);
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

/// Small files that compress are kept inline compressed, and only when that
/// is smaller (btrfs/246, btrfs/354); they read back after a remount, grow
/// into regular extents and `btrfs check` takes all of it.
#[test]
fn small_files_are_inline_compressed_only_when_smaller() {
    if !have_progs() {
        return;
    }
    for (kind, name) in [
        (btrfs::structs::COMPRESS_ZLIB, "zlib"),
        (btrfs::structs::COMPRESS_LZO, "lzo"),
        (btrfs::structs::COMPRESS_ZSTD, "zstd"),
    ] {
        let img = mkfs(&format!("inline-{name}"));
        let small = vec![0xcdu8; 2048];
        let text = b"a file with test content\n".to_vec();
        let big = compressible(3000, 5);
        let (fa, fb, fc, fd, fe);
        {
            let mut fs = mount(&img.0);
            fs.set_compression(Some(Compression {
                kind,
                level: 0,
                force: false,
            }));
            let top = fs.root_ino();
            fa = fs.create(top, "a", FileKind::Regular, 0o644, 0).unwrap();
            fs.write(fa, 0, &small).unwrap();
            fb = fs.create(top, "b", FileKind::Regular, 0o644, 0).unwrap();
            fs.write(fb, 0, &text).unwrap();
            // More than max_inline as it is, but not once compressed.
            fc = fs.create(top, "c", FileKind::Regular, 0o644, 0).unwrap();
            fs.write(fc, 0, &big).unwrap();
            // Inline, then written past its sector.
            fd = fs.create(top, "d", FileKind::Regular, 0o644, 0).unwrap();
            fs.write(fd, 0, &small).unwrap();
            fs.write(fd, 100_000, &big).unwrap();
            // A whole sector compressed fits inline (btrfs/310).
            fe = fs.create(top, "e", FileKind::Regular, 0o644, 0).unwrap();
            fs.write(fe, 0, &vec![0xcdu8; 4096]).unwrap();
            fs.sync().unwrap();
        }
        let dump = progs(&["inspect-internal", "dump-tree", "-t", "5"], &img.0);
        let item = |ino: u64| {
            let k = format!("({} EXTENT_DATA 0)", ino);
            let at = dump
                .find(&k)
                .unwrap_or_else(|| panic!("{name}: no extent of {ino}"));
            dump[at..].lines().take(3).collect::<Vec<_>>().join(" ")
        };
        let want = format!("compression {}", kind);
        let a = item(fa);
        assert!(
            a.contains("inline extent") && a.contains(&want),
            "{name} a: {a}"
        );
        // 25 bytes do not shrink: inline as they are (354).
        let b = item(fb);
        assert!(
            b.contains("inline extent") && b.contains("compression 0"),
            "{name} b: {b}"
        );
        let c = item(fc);
        assert!(
            c.contains("inline extent") && c.contains(&want),
            "{name} c: {c}"
        );
        let d = item(fd);
        assert!(!d.contains("inline extent"), "{name} d: {d}");
        let e = item(fe);
        assert!(
            e.contains("inline extent") && e.contains(&want),
            "{name} e: {e}"
        );
        progs(&["check", "--readonly", "--check-data-csum"], &img.0);
        let mut fs = mount(&img.0);
        assert_eq!(read_all(&mut fs, fa), small);
        assert_eq!(read_all(&mut fs, fb), text);
        assert_eq!(read_all(&mut fs, fc), big);
        let mut want_d = small.clone();
        want_d.resize(100_000, 0);
        want_d.extend_from_slice(&big);
        assert_eq!(read_all(&mut fs, fd), want_d);
        assert_eq!(read_all(&mut fs, fe), vec![0xcdu8; 4096]);
    }
}

/// `defrag -c<algo>` writes every data extent of a file again, compressed
/// with that algorithm, even one written plain without checksums
/// (btrfs/0xx `_btrfs_stress_defrag`); holes stay holes.
#[test]
fn defrag_compress_rewrites_with_the_algorithm_asked() {
    if !have_progs() {
        return;
    }
    for (kind, name) in [
        (btrfs::structs::COMPRESS_ZLIB, "zlib"),
        (btrfs::structs::COMPRESS_LZO, "lzo"),
        (btrfs::structs::COMPRESS_ZSTD, "zstd"),
    ] {
        let img = mkfs(&format!("defrag-{name}"));
        let a = compressible(700_000, 2);
        let fa;
        {
            let mut fs = mount(&img.0);
            let top = fs.root_ino();
            fa = fs.create(top, "a", FileKind::Regular, 0o644, 0).unwrap();
            fs.write(fa, 0, &a[..300_000]).unwrap();
            // A hole between the two pieces.
            fs.write(fa, 400_000, &a[400_000..]).unwrap();
            fs.sync().unwrap();
            assert_eq!(kind_items(&img.0, kind), 0);
            fs.defrag_range_compress(fa, 0, u64::MAX, 0, Some((kind, 0)))
                .unwrap();
            fs.sync().unwrap();
        }
        assert!(
            kind_items(&img.0, kind) >= 4,
            "{name}: no compressed extents"
        );
        progs(&["check", "--readonly", "--check-data-csum"], &img.0);
        let mut fs = mount(&img.0);
        let mut want = a.clone();
        want[300_000..400_000].fill(0);
        assert_eq!(read_all(&mut fs, fa), want);
        // `--nocomp`: every extent written again plain, even under a
        // compressing mount (btrfs/355).
        fs.set_compression(Some(Compression {
            kind,
            level: 0,
            force: false,
        }));
        fs.defrag_range_compress(fa, 0, u64::MAX, 0, Some((0, 0)))
            .unwrap();
        fs.sync().unwrap();
        assert_eq!(read_all(&mut fs, fa), want);
        drop(fs);
        assert_eq!(kind_items(&img.0, kind), 0, "{name}: still compressed");
        progs(&["check", "--readonly", "--check-data-csum"], &img.0);
    }
}

/// Encoded writes and reads (btrfs/333): the bytes given are the extent on
/// disk, inline when small, and read back as they were with what they
/// stand for; `btrfs check` takes the volume.
#[test]
fn encoded_write_then_read_gives_the_extent_back() {
    use btrfs::structs::{COMPRESS_LZO, COMPRESS_ZLIB, COMPRESS_ZSTD};
    if !have_progs() {
        return;
    }
    let img = mkfs("encoded");
    let noise = |n: usize, seed: u64| -> Vec<u8> {
        let mut x = seed | 1;
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect()
    };
    let cases = [
        (40960usize, 97966u64, 98304u64, 0u64),
        (40960, 97966, 110592, 4096),
        (892, 1931, 1931, 0),
    ];
    let mut files = Vec::new();
    {
        let mut fs = mount(&img.0);
        let top = fs.root_ino();
        let mut i = 0;
        for &(size, len, ulen, uoff) in &cases {
            for kind in [COMPRESS_ZLIB, COMPRESS_ZSTD, COMPRESS_LZO] {
                i += 1;
                let f = fs
                    .create(top, &format!("f{i}"), FileKind::Regular, 0o644, 0)
                    .unwrap();
                let data = noise(size, i);
                assert_eq!(
                    fs.encoded_write(f, 0, len, ulen, uoff, kind, &data)
                        .unwrap(),
                    size
                );
                files.push((f, data, len, ulen, uoff, kind));
            }
        }
        // What Linux refuses.
        let f = fs.create(top, "bad", FileKind::Regular, 0o644, 0).unwrap();
        for (len, ulen, uoff, kind, n) in [
            (8192u64, 8192u64, 0u64, 0u8, 100usize),
            (8192, 8192, 0, COMPRESS_ZLIB, 8192),
            (8192, 4096, 0, COMPRESS_ZLIB, 100),
            (8192, 8192, 100, COMPRESS_ZLIB, 100),
            (8192, 300_000, 0, COMPRESS_ZLIB, 100),
        ] {
            assert_eq!(
                fs.encoded_write(f, 0, len, ulen, uoff, kind, &vec![1; n]),
                Err(Error::Invalid)
            );
        }
        fs.sync().unwrap();
    }
    progs(&["check", "--readonly", "--check-data-csum"], &img.0);
    let mut fs = mount(&img.0);
    for (f, data, len, ulen, uoff, kind) in files {
        let e = fs.encoded_read(f, 0).unwrap();
        assert_eq!(
            (e.len, e.unencoded_len, e.unencoded_offset, e.compression),
            (
                len,
                if len < 4096 {
                    ulen
                } else {
                    ulen.div_ceil(4096) * 4096
                },
                uoff,
                kind
            ),
            "file {f}"
        );
        assert_eq!(e.data[..data.len()], data[..]);
        assert!(e.data[data.len()..].iter().all(|&b| b == 0));
        assert_eq!(fs.stat(f).unwrap().size, len);
    }
}

/// btrfs/149, the receive side: a 4K compressed inline extent cloned to
/// 8K of a snapshot's file, from the read-only source subvolume.
#[test]
fn clone_of_a_compressed_inline_extent_into_a_snapshot() {
    if !have_progs() {
        return;
    }
    let img = mkfs("clone-inline");
    {
        let mut fs = mount(&img.0);
        fs.set_compression(Some(Compression {
            kind: btrfs::structs::COMPRESS_ZLIB,
            level: 0,
            force: false,
        }));
        let top = fs.root_ino();
        let s1 = fs.subvol_create(top, "s1").unwrap();
        let d1 = fs.subvol_root_ino(s1);
        let f = fs
            .create(d1, "foobar", FileKind::Regular, 0o644, 0)
            .unwrap();
        fs.write(f, 0, &[0xab; 4096]).unwrap();
        fs.subvol_set_read_only(s1, true).unwrap();
        let s2 = fs.subvol_snapshot(s1, top, "s2", false).unwrap();
        let d2 = fs.subvol_root_ino(s2);
        let g = fs.lookup(d2, "foobar").unwrap();
        fs.clone_range(f, 0, g, 8192, 4096).unwrap();
        fs.subvol_set_read_only(s2, true).unwrap();
        let mut want = vec![0xab; 4096];
        want.resize(8192, 0);
        want.extend_from_slice(&[0xab; 4096]);
        assert_eq!(read_all(&mut fs, g), want);
        fs.sync().unwrap();
    }
    progs(&["check", "--check-data-csum"], &img.0);
}

/// btrfs/004 ("odd csum item"): a compressed file's extents freed by a
/// truncate or a collapse take their checksums with them, so the room's
/// next owner, a file without checksums, does not inherit them.
#[test]
fn freed_compressed_extents_leave_no_checksums_behind() {
    if !have_progs() {
        return;
    }
    let img = mkfs("freed-csums");
    {
        let mut fs = mount(&img.0);
        fs.set_compression(Some(Compression {
            kind: btrfs::structs::COMPRESS_LZO,
            level: 0,
            force: false,
        }));
        let top = fs.root_ino();
        let a = fs.create(top, "a", FileKind::Regular, 0o644, 0).unwrap();
        fs.write(a, 0, &compressible(1 << 20, 1)).unwrap();
        let b = fs.create(top, "b", FileKind::Regular, 0o644, 0).unwrap();
        fs.write(b, 0, &compressible(1 << 20, 2)).unwrap();
        fs.sync().unwrap();
        fs.collapse_range(a, 0, 512 << 10).unwrap();
        fs.truncate(b, 4096).unwrap();
        fs.sync().unwrap();
        assert_eq!(read_all(&mut fs, a), compressible(1 << 20, 1)[512 << 10..]);
        assert_eq!(read_all(&mut fs, b), compressible(4096, 2));
        fs.set_compression(None);
        for i in 0..8 {
            let c = fs
                .create(top, &format!("c{i}"), FileKind::Regular, 0o644, 0)
                .unwrap();
            fs.write(c, 0, &[i as u8 + 1; 256 << 10]).unwrap();
        }
        fs.sync().unwrap();
    }
    progs(&["check", "--check-data-csum"], &img.0);
}
