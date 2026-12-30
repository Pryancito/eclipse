#![cfg(feature = "std")]
//! Send streams (`Btrfs::send_begin` / `send_next`): `btrfs receive --dump`
//! reads them (format, checksums), and a small receiver here applies them
//! to a directory, which must then match the snapshot, a whole send and an
//! incremental one on top of it.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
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

struct Tmp(PathBuf);
impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn tmp(name: &str) -> Tmp {
    Tmp(std::env::temp_dir().join(format!("btrfs-send-{}-{}", std::process::id(), name)))
}

fn mkfs(name: &str) -> Tmp {
    let p = tmp(name);
    let f = fs::File::create(&p.0).unwrap();
    f.set_len(
        std::env::var("IMG_MB")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(512u64)
            << 20,
    )
    .unwrap();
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

fn send(fs: &mut Btrfs, root: u64, parent: Option<u64>) -> Vec<u8> {
    let mut s = fs.send_begin(root, parent, 0).unwrap();
    let mut out = Vec::new();
    loop {
        let piece = fs.send_next(&mut s, 64 << 10).unwrap();
        if piece.is_empty() {
            break;
        }
        out.extend_from_slice(&piece);
    }
    out
}

/// `btrfs receive --dump` takes the stream: its commands, one per line.
fn dump(stream: &[u8], name: &str) -> String {
    let f = tmp(name);
    fs::write(&f.0, stream).unwrap();
    let out = Command::new("btrfs")
        .args(["receive", "--dump", "-f"])
        .arg(&f.0)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        out.status.success(),
        "receive --dump:\n{text}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    text
}

/// A receiver: the stream's commands done on a host directory, `base`.
fn receive(stream: &[u8], base: &Path) -> PathBuf {
    assert_eq!(&stream[..13], b"btrfs-stream\0");
    assert_eq!(u32::from_le_bytes(stream[13..17].try_into().unwrap()), 1);
    let mut off = 17;
    let mut root = base.to_path_buf();
    // The uuid the stream gives the subvolume it makes, and the directory
    // of its parent, for `CLONE`.
    let mut me: Vec<u8> = Vec::new();
    let mut parent_root = base.to_path_buf();
    while off < stream.len() {
        let len = u32::from_le_bytes(stream[off..off + 4].try_into().unwrap()) as usize;
        let cmd = u16::from_le_bytes(stream[off + 4..off + 6].try_into().unwrap());
        let crc = u32::from_le_bytes(stream[off + 6..off + 10].try_into().unwrap());
        let mut whole = stream[off..off + 10 + len].to_vec();
        whole[6..10].fill(0);
        assert_eq!(crc32c(&whole), crc, "command {cmd} checksum");
        let mut attrs: BTreeMap<u16, Vec<u8>> = BTreeMap::new();
        let mut p = off + 10;
        while p < off + 10 + len {
            let ty = u16::from_le_bytes(stream[p..p + 2].try_into().unwrap());
            let l = u16::from_le_bytes(stream[p + 2..p + 4].try_into().unwrap()) as usize;
            attrs.insert(ty, stream[p + 4..p + 4 + l].to_vec());
            p += 4 + l;
        }
        off += 10 + len;
        let path = |ty: u16| root.join(String::from_utf8(attrs[&ty].clone()).unwrap());
        let u64a = |ty: u16| u64::from_le_bytes(attrs[&ty][..8].try_into().unwrap());
        match cmd {
            1 => {
                root = base.join(String::from_utf8(attrs[&15].clone()).unwrap());
                fs::create_dir(&root).unwrap();
                me = attrs[&1].clone();
            }
            2 => {
                let name = String::from_utf8(attrs[&15].clone()).unwrap();
                // The parent is the one directory received before.
                let parent = fs::read_dir(base).unwrap().next().unwrap().unwrap().path();
                root = base.join(name);
                let ok = Command::new("cp")
                    .arg("-a")
                    .arg(&parent)
                    .arg(&root)
                    .status()
                    .unwrap();
                assert!(ok.success());
                me = attrs[&1].clone();
                parent_root = parent;
            }
            16 => {
                use std::os::unix::fs::FileExt;
                let from = if attrs[&20] == me {
                    root.clone()
                } else {
                    parent_root.clone()
                };
                let src = from.join(String::from_utf8(attrs[&22].clone()).unwrap());
                let mut buf = vec![0u8; u64a(24) as usize];
                let n = fs::File::open(&src)
                    .unwrap()
                    .read_at(&mut buf, u64a(23))
                    .unwrap();
                assert_eq!(n, buf.len(), "clone from {src:?} past its end");
                let f = fs::OpenOptions::new().write(true).open(path(15)).unwrap();
                f.write_all_at(&buf, u64a(18)).unwrap();
                CLONES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            3 => {
                fs::File::create(path(15)).unwrap();
            }
            4 => fs::create_dir(path(15)).unwrap(),
            5..=7 => {
                let ok = Command::new("mkfifo").arg(path(15)).status().unwrap();
                assert!(ok.success());
            }
            8 => {
                std::os::unix::fs::symlink(String::from_utf8(attrs[&17].clone()).unwrap(), path(15))
                    .unwrap()
            }
            9 => fs::rename(path(15), path(16)).unwrap(),
            10 => fs::hard_link(path(17), path(15)).unwrap(),
            11 => fs::remove_file(path(15)).unwrap(),
            12 => fs::remove_dir(path(15)).unwrap(),
            13 | 14 | 19 | 20 => {}
            15 => {
                use std::os::unix::fs::FileExt;
                let f = fs::OpenOptions::new().write(true).open(path(15)).unwrap();
                f.write_all_at(&attrs[&19], u64a(18)).unwrap();
            }
            17 => {
                let f = fs::OpenOptions::new().write(true).open(path(15)).unwrap();
                f.set_len(u64a(4)).unwrap();
            }
            18 => {
                let p = path(15);
                fs::set_permissions(&p, fs::Permissions::from_mode(u64a(5) as u32)).unwrap();
            }
            21 => break,
            other => panic!("command {other}"),
        }
    }
    root
}

static CLONES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn crc32c(data: &[u8]) -> u32 {
    let mut crc = 0u32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0x82F6_3B78
            } else {
                crc >> 1
            };
        }
    }
    crc
}

/// What a tree holds: path → (kind, mode bits, content or target, links).
type Shape = BTreeMap<String, (char, u32, Vec<u8>, u64)>;

fn shape_of_btrfs(fs: &mut Btrfs, dir: u64, prefix: &str, out: &mut Shape) {
    for e in fs.readdir(dir).unwrap() {
        if e.name == "." || e.name == ".." {
            continue;
        }
        let path = format!("{prefix}{}", e.name);
        let st = fs.stat(e.ino).unwrap();
        let (kind, content) = match st.kind {
            FileKind::Dir => ('d', Vec::new()),
            FileKind::Symlink => ('l', fs.read_link(e.ino).unwrap()),
            FileKind::Regular => {
                let mut b = vec![0u8; st.size as usize];
                let n = fs.read(e.ino, 0, &mut b).unwrap_or_else(|x| {
                    panic!("read {path} ino {:#x} size {}: {x:?}", e.ino, st.size)
                });
                b.truncate(n);
                ('f', b)
            }
            _ => ('p', Vec::new()),
        };
        let links = if kind == 'd' { 0 } else { st.nlink as u64 };
        out.insert(path.clone(), (kind, st.mode & 0o7777, content, links));
        if kind == 'd' {
            shape_of_btrfs(fs, e.ino, &format!("{path}/"), out);
        }
    }
}

fn shape_of_dir(dir: &Path, prefix: &str, out: &mut Shape) {
    for e in fs::read_dir(dir).unwrap() {
        let e = e.unwrap();
        let name = e.file_name().into_string().unwrap();
        let path = format!("{prefix}{name}");
        let md = fs::symlink_metadata(e.path()).unwrap();
        let ft = md.file_type();
        let (kind, content) = if ft.is_dir() {
            ('d', Vec::new())
        } else if ft.is_symlink() {
            (
                'l',
                fs::read_link(e.path()).unwrap().into_os_string().into_vec(),
            )
        } else if ft.is_file() {
            ('f', fs::read(e.path()).unwrap())
        } else {
            ('p', Vec::new())
        };
        let links = if kind == 'd' { 0 } else { md.nlink() };
        let mode = if kind == 'l' {
            0o777
        } else {
            md.mode() & 0o7777
        };
        out.insert(path.clone(), (kind, mode, content, links));
        if kind == 'd' {
            shape_of_dir(&e.path(), &format!("{path}/"), out);
        }
    }
}

use std::os::unix::ffi::OsStringExt;

fn same_shape(fs: &mut Btrfs, subvol: u64, dir: &Path) {
    let mut a = Shape::new();
    let root = fs.subvol_root_ino(subvol);
    shape_of_btrfs(fs, root, "", &mut a);
    let mut b = Shape::new();
    shape_of_dir(dir, "", &mut b);
    for m in a.values_mut().chain(b.values_mut()) {
        if m.0 == 'l' {
            m.1 = 0o777;
        }
    }
    assert_eq!(
        a.keys().collect::<Vec<_>>(),
        b.keys().collect::<Vec<_>>(),
        "names differ"
    );
    for (k, v) in &a {
        let w = &b[k];
        assert_eq!((v.0, v.1, v.3), (w.0, w.1, w.3), "{k}");
        assert!(
            v.2 == w.2,
            "{k}: contents differ ({} vs {} bytes)",
            v.2.len(),
            w.2.len()
        );
    }
}

fn file(fs: &mut Btrfs, dir: u64, name: &str, data: &[u8]) -> u64 {
    let ino = fs.create(dir, name, FileKind::Regular, 0o644, 0).unwrap();
    fs.write(ino, 0, data).unwrap();
    ino
}

#[test]
fn whole_and_incremental_streams_rebuild_the_snapshots() {
    if !have_progs() {
        return;
    }
    let img = mkfs("img");
    let mut fs = mount(&img.0);
    let top = fs.root_ino();
    let sv = fs.subvol_create(top, "sv").unwrap();
    let r = fs.subvol_root_ino(sv);
    let a = fs.create(r, "a", FileKind::Dir, 0o755, 0).unwrap();
    let b = fs.create(a, "b", FileKind::Dir, 0o750, 0).unwrap();
    let big: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    let f1 = file(&mut fs, r, "f1", &big);
    let f2 = fs.create(a, "f2", FileKind::Regular, 0o600, 0).unwrap();
    fs.write(f2, 1 << 20, b"tail after a hole").unwrap();
    fs.link(b, "h", f1).unwrap();
    fs.symlink(a, "l", b"../f1").unwrap();
    file(&mut fs, r, "e", b"");
    file(&mut fs, r, "p", b"PPPP");
    file(&mut fs, r, "q", b"QQQQQQQQ");
    fs.create(b, "inner", FileKind::Dir, 0o755, 0).unwrap();
    fs.set_xattr(f1, b"user.x", b"1", 0).unwrap();
    let s1 = fs.subvol_snapshot(sv, top, "s1", true).unwrap();

    // Renames, a swap, a deleted file, a directory moved into a new one, a
    // changed file, a symlink pointing elsewhere, a mode change.
    fs.rename(a, "f2", r, "f2moved").unwrap();
    fs.unlink(r, "e").unwrap();
    fs.write(f1, 4096, b"changed in the middle").unwrap();
    let n = fs.create(r, "n", FileKind::Dir, 0o755, 0).unwrap();
    file(&mut fs, n, "x", b"new file");
    fs.rename(a, "b", n, "b").unwrap();
    fs.rename(r, "p", r, "tmp").unwrap();
    fs.rename(r, "q", r, "p").unwrap();
    fs.rename(r, "tmp", r, "q").unwrap();
    fs.unlink(a, "l").unwrap();
    fs.symlink(a, "l", b"elsewhere").unwrap();
    fs.link(n, "h2", f1).unwrap();
    let st = fs.stat(f1).unwrap();
    let _ = st;
    fs.set_attr(f1, Some(0o100600), None, None, None, None)
        .unwrap();
    fs.unlink(b, "h").unwrap();
    let s2 = fs.subvol_snapshot(sv, top, "s2", true).unwrap();
    fs.sync().unwrap();

    let full = send(&mut fs, s1, None);
    let inc = send(&mut fs, s2, Some(s1));
    let d1 = dump(&full, "full");
    assert!(d1.contains("subvol") && d1.contains("write"), "{d1}");
    let d2 = dump(&inc, "inc");
    if std::env::var("SEND_SHOW").is_ok() {
        eprintln!("{d1}\n----\n{d2}");
    }
    assert!(d2.contains("snapshot"), "{d2}");

    let out = tmp("recv");
    fs::create_dir_all(&out.0).unwrap();
    let got1 = receive(&full, &out.0);
    same_shape(&mut fs, s1, &got1);
    let got2 = receive(&inc, &out.0);
    same_shape(&mut fs, s2, &got2);
}

/// btrfs/134: after a remount, the numbers of deleted directories are used
/// again by a new file and a new directory, while a directory that lived
/// under one of them moves under the other.
#[test]
fn inode_numbers_used_again_are_other_inodes() {
    if !have_progs() {
        return;
    }
    let img = mkfs("reuse");
    let (sv, s1) = {
        let mut fs = mount(&img.0);
        let top = fs.root_ino();
        let sv = fs.subvol_create(top, "sv").unwrap();
        let r = fs.subvol_root_ino(sv);
        let d257 = fs.create(r, "dir257", FileKind::Dir, 0o755, 0).unwrap();
        let d258 = fs.create(r, "dir258", FileKind::Dir, 0o755, 0).unwrap();
        fs.create(r, "dir259", FileKind::Dir, 0o755, 0).unwrap();
        fs.rename(r, "dir257", d258, "dir257").unwrap();
        let s1 = fs.subvol_snapshot(sv, top, "s1", true).unwrap();
        fs.rename(d258, "dir257", r, "dir257").unwrap();
        fs.unlink(r, "dir258").unwrap();
        fs.unlink(r, "dir259").unwrap();
        let _ = d257;
        fs.sync().unwrap();
        (sv, s1)
    };
    let mut fs = mount(&img.0);
    let top = fs.root_ino();
    let r = fs.subvol_root_ino(sv);
    let f = file(&mut fs, r, "file258", b"");
    let n = fs.create(r, "new_dir259", FileKind::Dir, 0o755, 0).unwrap();
    assert_eq!(
        (f & 0xffff, n & 0xffff),
        (258, 259),
        "numbers not used again"
    );
    fs.rename(r, "dir257", n, "dir257").unwrap();
    let s2 = fs.subvol_snapshot(sv, top, "s2", true).unwrap();
    fs.sync().unwrap();

    let full = send(&mut fs, s1, None);
    let inc = send(&mut fs, s2, Some(s1));
    if std::env::var("SEND_SHOW").is_ok() {
        eprintln!("{}", dump(&inc, "inc"));
    }
    let out = tmp("recv-reuse");
    fs::create_dir_all(&out.0).unwrap();
    let got1 = receive(&full, &out.0);
    same_shape(&mut fs, s1, &got1);
    let got2 = receive(&inc, &out.0);
    same_shape(&mut fs, s2, &got2);
}

/// btrfs/272: more names than one ref item holds go in extended refs; a
/// send carries them all, and `btrfs check` takes the volume.
#[test]
fn thousands_of_links_use_extended_refs() {
    if !have_progs() {
        return;
    }
    let img = mkfs("links");
    let (sv, s1, s2) = {
        let mut fs = mount(&img.0);
        let top = fs.root_ino();
        let sv = fs.subvol_create(top, "sv").unwrap();
        let r = fs.subvol_root_ino(sv);
        let foo = file(&mut fs, r, "foo", b"x");
        let s1 = fs.subvol_snapshot(sv, top, "s1", true).unwrap();
        for i in 1..=3000 {
            fs.link(r, &i.to_string(), foo).unwrap();
        }
        for i in (1..=3000).step_by(7) {
            fs.unlink(r, &i.to_string()).unwrap();
        }
        assert_eq!(
            fs.stat(foo).unwrap().nlink as usize,
            1 + 3000 - (3000 + 6) / 7
        );
        let s2 = fs.subvol_snapshot(sv, top, "s2", true).unwrap();
        fs.sync().unwrap();
        (sv, s1, s2)
    };
    let _ = sv;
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
    let mut fs = mount(&img.0);
    let full = send(&mut fs, s1, None);
    let inc = send(&mut fs, s2, Some(s1));
    let dir = tmp("recv-links");
    fs::create_dir_all(&dir.0).unwrap();
    let got1 = receive(&full, &dir.0);
    same_shape(&mut fs, s1, &got1);
    let got2 = receive(&inc, &dir.0);
    same_shape(&mut fs, s2, &got2);
}

/// btrfs/200, 283, 319, 322: shared extents go as `CLONE`s, from a file
/// sent before in the stream or from the parent snapshot.
#[test]
fn shared_extents_are_sent_as_clones() {
    if !have_progs() {
        return;
    }
    let img = mkfs("clones");
    let mut fs = mount(&img.0);
    let top = fs.root_ino();
    let sv = fs.subvol_create(top, "sv").unwrap();
    let r = fs.subvol_root_ino(sv);
    let data: Vec<u8> = (0..(1 << 20) + 5).map(|i: u32| (i % 253) as u8).collect();
    let foo = file(&mut fs, r, "foo", &data);
    fs.sync().unwrap();
    let bar = fs.create(r, "bar", FileKind::Regular, 0o644, 0).unwrap();
    fs.clone_range(foo, 0, bar, 0, 0).unwrap();
    // Within one file too.
    let one = file(&mut fs, r, "one", &data[..128 << 10]);
    fs.sync().unwrap();
    fs.clone_range(one, 0, one, 128 << 10, 128 << 10).unwrap();
    let s1 = fs.subvol_snapshot(sv, top, "s1", true).unwrap();
    // A new file in the next snapshot that shares the parent's extents.
    let baz = fs.create(r, "baz", FileKind::Regular, 0o644, 0).unwrap();
    fs.clone_range(foo, 0, baz, 0, 0).unwrap();
    // foo grows past its old end, inside the sector its last extent
    // ends in: a clone of that extent from the parent stops at the
    // parent's end of file (btrfs/038).
    fs.write(foo, (1 << 20) + 5, b"more").unwrap();
    fs.write(foo, 3 << 20, b"far").unwrap();
    let s2 = fs.subvol_snapshot(sv, top, "s2", true).unwrap();
    fs.sync().unwrap();

    let full = send(&mut fs, s1, None);
    let inc = send(&mut fs, s2, Some(s1));
    let d1 = dump(&full, "clones-full");
    let d2 = dump(&inc, "clones-inc");
    if std::env::var("SEND_SHOW").is_ok() {
        eprintln!("{d1}\n----\n{d2}");
    }
    assert!(d1.matches("clone ").count() >= 2, "{d1}");
    assert!(d2.contains("clone "), "{d2}");
    let out = tmp("recv-clones");
    fs::create_dir_all(&out.0).unwrap();
    let got1 = receive(&full, &out.0);
    same_shape(&mut fs, s1, &got1);
    let got2 = receive(&inc, &out.0);
    same_shape(&mut fs, s2, &got2);
}

/// btrfs/048: `SET_FSLABEL` names the volume, and progs reads the name off
/// the disk.
#[test]
fn set_fslabel_reaches_the_disk() {
    if !have_progs() {
        return;
    }
    let img = mkfs("label");
    {
        let mut fs = mount(&img.0);
        let ino = fs.root_ino();
        let mut arg = vec![0u8; 256];
        arg[..6].copy_from_slice(b"foobar");
        let who = btrfs::ioctl::Caller {
            admin: true,
            root: 5,
            dev_path: b"/dev/x",
            ino,
            src: None,
            inherit: &[],
        };
        btrfs::ioctl::ioctl(&mut fs, btrfs::ioctl::BTRFS_IOC_SET_FSLABEL, &mut arg, who).unwrap();
        let mut back = vec![0u8; 256];
        btrfs::ioctl::ioctl(&mut fs, btrfs::ioctl::BTRFS_IOC_GET_FSLABEL, &mut back, who).unwrap();
        assert_eq!(&back[..7], b"foobar\0");
        let no = btrfs::ioctl::Caller {
            admin: false,
            ..who
        };
        assert_eq!(
            btrfs::ioctl::ioctl(&mut fs, btrfs::ioctl::BTRFS_IOC_SET_FSLABEL, &mut arg, no),
            Err(1)
        );
    }
    let out = Command::new("btrfs")
        .args(["filesystem", "label"])
        .arg(&img.0)
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "foobar");
}

/// btrfs/033: a file written backwards 4 KiB at a time, under many
/// snapshots, sent; `btrfs check` takes the volume.
#[test]
#[ignore = "slow: SEND_033=1 cargo test -- --ignored"]
fn many_snapshots_of_a_fragmented_file() {
    if !have_progs() {
        return;
    }
    let img = mkfs("033");
    {
        let mut fs = mount(&img.0);
        let top = fs.root_ino();
        let foo = fs.create(top, "foo", FileKind::Regular, 0o644, 0).unwrap();
        let n: u64 = std::env::var("N033")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(10240);
        let buf = vec![0xcdu8; 4096];
        for i in (1..=n).rev() {
            fs.write(foo, i * 4096, &buf).unwrap();
            fs.sync().unwrap();
        }
        let mut snaps = Vec::new();
        for i in 0..=50 {
            match fs.subvol_snapshot(5, top, &format!("snap_{i}"), true) {
                Ok(s) => snaps.push(s),
                Err(e) => {
                    drop(fs);
                    let out = Command::new("sh")
                        .arg("-c")
                        .arg(format!(
                            "btrfs inspect-internal dump-tree -t 2 {} | grep -A1 BLOCK_GROUP_ITEM",
                            img.0.display()
                        ))
                        .output()
                        .unwrap();
                    panic!(
                        "snapshot {i}: {e:?}\n{}",
                        String::from_utf8_lossy(&out.stdout)
                    );
                }
            }
        }
        fs.sync().unwrap();
        let _ = send(&mut fs, snaps[1], None);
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

/// btrfs/283: a 128 KiB extent shared by three files, one of which wrote
/// over its second half: the other two take the first half from that one
/// and the second half from each other.
#[test]
fn partly_shared_extents_clone_piece_by_piece() {
    if !have_progs() {
        return;
    }
    let img = mkfs("partial");
    let mut fs = mount(&img.0);
    let top = fs.root_ino();
    let sv = fs.subvol_create(top, "sv").unwrap();
    let r = fs.subvol_root_ino(sv);
    let foo = file(&mut fs, r, "foo", &vec![0xab; 128 << 10]);
    fs.sync().unwrap();
    for n in ["bar", "baz"] {
        let f = fs.create(r, n, FileKind::Regular, 0o644, 0).unwrap();
        fs.clone_range(foo, 0, f, 0, 0).unwrap();
    }
    fs.write(foo, 64 << 10, &vec![0xcd; 64 << 10]).unwrap();
    for n in ["foo", "bar", "baz"] {
        let i = fs.lookup(r, n).unwrap();
        let mut b = vec![0u8; 128 << 10];
        fs.read(i, 0, &mut b)
            .unwrap_or_else(|e| panic!("read {n} before snapshot: {e:?}"));
    }
    fs.sync().unwrap();
    for n in ["foo", "bar", "baz"] {
        let i = fs.lookup(r, n).unwrap();
        let mut b = vec![0u8; 128 << 10];
        fs.read(i, 0, &mut b)
            .unwrap_or_else(|e| panic!("read {n} after sync: {e:?}"));
    }
    let s = fs.subvol_snapshot(sv, top, "snap", true).unwrap();
    let sr = fs.subvol_root_ino(s);
    for n in ["foo", "bar", "baz"] {
        let i = fs.lookup(sr, n).unwrap();
        let mut b = vec![0u8; 128 << 10];
        fs.read(i, 0, &mut b)
            .unwrap_or_else(|e| panic!("read snap/{n}: {e:?}"));
    }
    fs.sync().unwrap();
    let rd = |fs: &mut Btrfs, at: &str| {
        for n in ["foo", "bar", "baz"] {
            let i = fs.lookup(sr, n).unwrap();
            let mut b = vec![0u8; 128 << 10];
            fs.read(i, 0, &mut b)
                .unwrap_or_else(|e| panic!("read snap/{n} {at}: {e:?}"));
        }
    };
    rd(&mut fs, "after sync");
    let full = send(&mut fs, s, None);
    rd(&mut fs, "after send");
    let d = dump(&full, "partial-stream");
    if std::env::var("SEND_SHOW").is_ok() {
        eprintln!("{d}");
    }
    let clones: Vec<&str> = d.lines().filter(|l| l.starts_with("clone")).collect();
    assert_eq!(clones.len(), 3, "{d}");
    let out = tmp("recv-partial");
    fs::create_dir_all(&out.0).unwrap();
    let got = receive(&full, &out.0);
    same_shape(&mut fs, s, &got);
}
