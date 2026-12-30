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

/// A file that loses its last name while open stays readable through the
/// open descriptor, with an orphan item that `btrfs check` accepts, and is
/// gone at its last close; one left open at unmount goes at the next mount.
#[test]
fn an_open_file_outlives_its_last_name() {
    if !have_progs() {
        eprintln!("btrfs-progs not available; skipping");
        return;
    }
    let img = mkfs("orphan", 256 << 20, &[]);
    let kept;
    {
        let mut fs = mount(&img.0);
        let root = fs.root_ino();
        let a = fs.create(root, "a", FileKind::Regular, 0o644, 0).unwrap();
        fs.write(a, 0, &vec![5u8; 100_000]).unwrap();
        fs.set_open(a, true).unwrap();
        fs.unlink(root, "a").unwrap();
        assert!(fs.is_orphan(a));
        assert_eq!(fs.stat(a).unwrap().size, 100_000);
        let mut buf = vec![0u8; 10];
        fs.read(a, 50_000, &mut buf).unwrap();
        assert_eq!(buf, vec![5u8; 10]);
        // Over-written by rename, while open, too.
        let b = fs.create(root, "b", FileKind::Regular, 0o644, 0).unwrap();
        fs.create(root, "c", FileKind::Regular, 0o644, 0).unwrap();
        fs.set_open(b, true).unwrap();
        fs.rename(root, "c", root, "b").unwrap();
        assert!(fs.stat(b).is_ok());
        fs.sync().unwrap();
        check(&img.0);
        fs.set_open(a, false).unwrap();
        assert!(fs.stat(a).is_err());
        fs.sync().unwrap();
        kept = b;
    }
    check(&img.0);
    {
        let mut fs = mount(&img.0);
        assert!(fs.stat(kept).is_err(), "an orphan survived the next mount");
        fs.sync().unwrap();
    }
    check(&img.0);
}

#[test]
fn a_nameless_open_file_can_be_named_again() {
    if !have_progs() {
        eprintln!("btrfs-progs not available; skipping");
        return;
    }
    let img = mkfs("tmpfile", 256 << 20, &[]);
    {
        let mut fs = mount(&img.0);
        let root = fs.root_ino();
        // `O_TMPFILE`: made, opened, unlinked, written, then `linkat`.
        let t = fs
            .create(root, ".tmp", FileKind::Regular, 0o600, 0)
            .unwrap();
        fs.set_open(t, true).unwrap();
        fs.unlink(root, ".tmp").unwrap();
        fs.write(t, 0, &vec![7u8; 20_000]).unwrap();
        fs.sync().unwrap();
        check(&img.0);
        fs.link(root, "named", t).unwrap();
        assert!(!fs.is_orphan(t));
        assert_eq!(fs.stat(t).unwrap().nlink, 1);
        fs.set_open(t, false).unwrap();
        fs.sync().unwrap();
    }
    check(&img.0);
    let mut fs = mount(&img.0);
    let root = fs.root_ino();
    let t = fs.lookup(root, "named").unwrap();
    assert_eq!(fs.stat(t).unwrap().size, 20_000);
    fs.sync().unwrap();
    drop(fs);
    check(&img.0);
}

#[test]
fn a_cut_inside_a_sector_does_not_bring_back_old_bytes() {
    if !have_progs() {
        eprintln!("btrfs-progs not available; skipping");
        return;
    }
    let img = mkfs("cut", 256 << 20, &[]);
    {
        let mut fs = mount(&img.0);
        let root = fs.root_ino();
        let a = fs.create(root, "a", FileKind::Regular, 0o644, 0).unwrap();
        fs.write(a, 0, &vec![0x4du8; 0x20000]).unwrap();
        fs.truncate(a, 0x11200).unwrap();
        fs.truncate(a, 0x20000).unwrap();
        let mut buf = vec![0xffu8; 0xe00];
        fs.read(a, 0x11200, &mut buf).unwrap();
        assert!(
            buf.iter().all(|&b| b == 0),
            "old bytes past the cut came back"
        );
        let mut head = vec![0u8; 0x200];
        fs.read(a, 0x11000, &mut head).unwrap();
        assert!(head.iter().all(|&b| b == 0x4d));
        fs.sync().unwrap();
    }
    check(&img.0);
}

#[test]
fn seek_finds_the_holes_and_the_data() {
    if !have_progs() {
        eprintln!("btrfs-progs not available; skipping");
        return;
    }
    let img = mkfs("seek", 256 << 20, &[]);
    let mut fs = mount(&img.0);
    let root = fs.root_ino();
    let a = fs.create(root, "a", FileKind::Regular, 0o644, 0).unwrap();
    // Data in [8K, 16K) and [32K, 36K), file 64K long.
    fs.write(a, 8192, &[1u8; 8192]).unwrap();
    fs.write(a, 32768, &[1u8; 4096]).unwrap();
    fs.truncate(a, 65536).unwrap();
    assert_eq!(fs.seek_data_hole(a, true, 0).unwrap(), Some(8192));
    assert_eq!(fs.seek_data_hole(a, false, 0).unwrap(), Some(0));
    assert_eq!(fs.seek_data_hole(a, false, 9000).unwrap(), Some(16384));
    assert_eq!(fs.seek_data_hole(a, true, 16384).unwrap(), Some(32768));
    assert_eq!(fs.seek_data_hole(a, true, 36864).unwrap(), None);
    assert_eq!(fs.seek_data_hole(a, false, 36000).unwrap(), Some(36864));
    assert_eq!(fs.seek_data_hole(a, false, 65536).unwrap(), None);
    // A small file is inline: data from 0, the hole at its end.
    let b = fs.create(root, "b", FileKind::Regular, 0o644, 0).unwrap();
    fs.write(b, 0, b"hello").unwrap();
    assert_eq!(fs.seek_data_hole(b, true, 0).unwrap(), Some(0));
    assert_eq!(fs.seek_data_hole(b, false, 0).unwrap(), Some(5));
    fs.sync().unwrap();
    drop(fs);
    check(&img.0);
}

#[test]
fn a_punched_hole_reads_zeros_and_is_a_hole() {
    if !have_progs() {
        eprintln!("btrfs-progs not available; skipping");
        return;
    }
    let img = mkfs("punch", 256 << 20, &[]);
    {
        let mut fs = mount(&img.0);
        let root = fs.root_ino();
        let a = fs.create(root, "a", FileKind::Regular, 0o644, 0).unwrap();
        fs.write(a, 0, &vec![7u8; 5 * 4096]).unwrap();
        fs.sync().unwrap();
        // The middle of one extent: it becomes two.
        fs.punch_hole(a, 4096, 4096).unwrap();
        assert_eq!(fs.seek_data_hole(a, false, 0).unwrap(), Some(4096));
        assert_eq!(fs.seek_data_hole(a, true, 4096).unwrap(), Some(8192));
        // Unaligned: the edges are zeroed, the whole sector between freed.
        fs.punch_hole(a, 12000, 6000).unwrap();
        let mut buf = vec![9u8; 5 * 4096];
        fs.read(a, 0, &mut buf).unwrap();
        for (i, &b) in buf.iter().enumerate() {
            let zero = (4096..8192).contains(&i) || (12000..18000).contains(&i);
            assert_eq!(b, if zero { 0 } else { 7 }, "byte {}", i);
        }
        assert_eq!(fs.stat(a).unwrap().size, 5 * 4096);
        // A write back into the hole gets room again.
        fs.write(a, 4096, &[3u8; 100]).unwrap();
        fs.read(a, 4096, &mut buf[..200]).unwrap();
        assert_eq!(&buf[..100], &[3u8; 100][..]);
        assert!(buf[100..200].iter().all(|&b| b == 0));
        // All of a second file: its extent is freed.
        let b = fs.create(root, "b", FileKind::Regular, 0o644, 0).unwrap();
        fs.write(b, 0, &vec![1u8; 8192]).unwrap();
        fs.punch_hole(b, 0, 8192).unwrap();
        assert_eq!(fs.seek_data_hole(b, true, 0).unwrap(), None);
        // A cut inside the tail a punch left: it must still end inside
        // its extent.
        let c = fs.create(root, "c", FileKind::Regular, 0o644, 0).unwrap();
        fs.write(c, 0, &vec![2u8; 5 * 4096]).unwrap();
        fs.punch_hole(c, 4096, 4096).unwrap();
        fs.truncate(c, 3 * 4096 + 100).unwrap();
        fs.sync().unwrap();
    }
    check(&img.0);
    {
        let mut fs = mount(&img.0);
        let root = fs.root_ino();
        fs.unlink(root, "a").unwrap();
        fs.unlink(root, "b").unwrap();
        fs.unlink(root, "c").unwrap();
        fs.sync().unwrap();
    }
    check(&img.0);
}

#[test]
fn extended_attributes_are_kept_as_linux_keeps_them() {
    if !have_progs() {
        eprintln!("btrfs-progs not available; skipping");
        return;
    }
    let img = mkfs("xattr", 256 << 20, &[]);
    let a;
    {
        let mut fs = mount(&img.0);
        let root = fs.root_ino();
        a = fs.create(root, "a", FileKind::Regular, 0o644, 0).unwrap();
        fs.set_xattr(a, b"user.one", b"1", 0).unwrap();
        fs.set_xattr(a, b"user.two", &[2u8; 3000], 0).unwrap();
        assert_eq!(
            fs.set_xattr(a, b"user.one", b"x", btrfs::fs::XATTR_CREATE),
            Err(btrfs::Error::Exists)
        );
        assert_eq!(
            fs.set_xattr(a, b"user.nope", b"x", btrfs::fs::XATTR_REPLACE),
            Err(btrfs::Error::NotFound)
        );
        fs.set_xattr(a, b"user.one", b"uno", btrfs::fs::XATTR_REPLACE)
            .unwrap();
        assert!(fs.set_xattr(a, b"user.big", &vec![0u8; 20000], 0).is_err());
        fs.sync().unwrap();
    }
    check(&img.0);
    {
        let mut fs = mount(&img.0);
        assert_eq!(fs.get_xattr(a, b"user.one").unwrap(), Some(b"uno".to_vec()));
        let mut names = fs.list_xattrs(a).unwrap();
        names.sort();
        assert_eq!(names, vec![b"user.one".to_vec(), b"user.two".to_vec()]);
        fs.remove_xattr(a, b"user.two").unwrap();
        assert_eq!(fs.get_xattr(a, b"user.two").unwrap(), None);
        assert_eq!(fs.remove_xattr(a, b"user.two"), Err(btrfs::Error::NotFound));
        let root = fs.root_ino();
        fs.unlink(root, "a").unwrap();
        fs.sync().unwrap();
    }
    check(&img.0);
}

#[test]
fn an_exchange_trades_two_names() {
    if !have_progs() {
        eprintln!("btrfs-progs not available; skipping");
        return;
    }
    let img = mkfs("xchg", 256 << 20, &[]);
    {
        let mut fs = mount(&img.0);
        let root = fs.root_ino();
        let f = fs.create(root, "f", FileKind::Regular, 0o644, 0).unwrap();
        let d = fs.create(root, "d", FileKind::Dir, 0o755, 0).unwrap();
        let g = fs.create(d, "g", FileKind::Regular, 0o644, 0).unwrap();
        fs.exchange(root, "f", d, "g").unwrap();
        assert_eq!(fs.lookup(root, "f").unwrap(), g);
        assert_eq!(fs.lookup(d, "g").unwrap(), f);
        // A directory with a file, across directories.
        let e = fs.create(root, "e", FileKind::Dir, 0o755, 0).unwrap();
        fs.exchange(root, "e", d, "g").unwrap();
        assert_eq!(fs.lookup(d, "g").unwrap(), e);
        assert_eq!(fs.lookup(root, "e").unwrap(), f);
        assert!(fs.exchange(root, "nope", d, "g").is_err());
        fs.sync().unwrap();
    }
    check(&img.0);
}

#[test]
fn file_extents_map_the_data_and_skip_the_holes() {
    if !have_progs() {
        eprintln!("btrfs-progs not available; skipping");
        return;
    }
    let img = mkfs("fiemap", 256 << 20, &[]);
    let mut fs = mount(&img.0);
    let root = fs.root_ino();
    let a = fs.create(root, "a", FileKind::Regular, 0o644, 0).unwrap();
    fs.write(a, 0, &[1u8; 8192]).unwrap();
    fs.write(a, 65536, &[1u8; 4096]).unwrap();
    let m = fs.file_extents(a, 0, u64::MAX).unwrap();
    assert_eq!(m.len(), 2, "{:?}", m);
    assert_eq!((m[0].logical, m[0].length), (0, 8192));
    assert_eq!((m[1].logical, m[1].length), (65536, 4096));
    assert!(m.iter().all(|e| e.physical != 0 && !e.inline));
    // Past the asked range: nothing.
    assert!(fs.file_extents(a, 16384, 65536).unwrap().is_empty());
}

#[test]
fn the_largest_xattr_fits_beside_others() {
    if !have_progs() {
        eprintln!("btrfs-progs not available; skipping");
        return;
    }
    let img = mkfs("bigxattr", 256 << 20, &[]);
    {
        let mut fs = mount(&img.0);
        let root = fs.root_ino();
        let a = fs.create(root, "a", FileKind::Regular, 0o644, 0).unwrap();
        for i in 0..30 {
            fs.set_xattr(a, format!("user.s{}", i).as_bytes(), b"v", 0)
                .unwrap();
        }
        // BTRFS_MAX_XATTR_SIZE: a leaf of its own, between the others.
        let name = b"user.long_attr";
        let n = fs.nodesize() - 156 - name.len();
        fs.set_xattr(a, name, &vec![7u8; n], 0).unwrap();
        assert_eq!(fs.get_xattr(a, name).unwrap().map(|v| v.len()), Some(n));
        assert!(fs
            .set_xattr(a, b"user.longer_attr", &vec![7u8; n], 0)
            .is_err());
        fs.sync().unwrap();
    }
    check(&img.0);
}

#[test]
fn fstrim_counts_the_free_space_and_refuses_a_wrapping_range() {
    if !have_progs() {
        eprintln!("btrfs-progs not available; skipping");
        return;
    }
    let img = mkfs("trim", 256 << 20, &[]);
    let mut fs = mount(&img.0);
    let all = fs.trim(0, u64::MAX, 0).unwrap();
    assert!(all > 0 && all <= 256 << 20, "{all}");
    let root = fs.root_ino();
    let a = fs.create(root, "a", FileKind::Regular, 0o644, 0).unwrap();
    fs.write(a, 0, &vec![1u8; 1 << 20]).unwrap();
    fs.sync().unwrap();
    assert!(fs.trim(0, u64::MAX, 0).unwrap() < all);
    assert_eq!(fs.trim(u64::MAX, 1 << 20, 0), Err(btrfs::Error::Invalid));
    assert_eq!(
        fs.trim(u64::MAX - 10, 1 << 20, 0),
        Err(btrfs::Error::Invalid)
    );
    drop(fs);
    check(&img.0);
}

#[test]
fn a_read_only_mount_can_be_made_writable() {
    if !have_progs() {
        eprintln!("btrfs-progs not available; skipping");
        return;
    }
    let img = mkfs("rw", 256 << 20, &[]);
    {
        let f = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&img.0)
            .unwrap();
        let dev: Arc<dyn BlockDevice> = Arc::new(FileDevice::open(f).unwrap());
        let mut fs = Btrfs::mount(dev, true).unwrap();
        let root = fs.root_ino();
        assert!(fs.create(root, "a", FileKind::Regular, 0o644, 0).is_err());
        fs.make_writable().unwrap();
        let a = fs.create(root, "a", FileKind::Regular, 0o644, 0).unwrap();
        fs.write(a, 0, b"written after remount").unwrap();
        fs.sync().unwrap();
    }
    check(&img.0);
    let mut fs = mount(&img.0);
    let root = fs.root_ino();
    assert!(fs.lookup(root, "a").is_ok());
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
        fs.verity_write(ino, VerityItems::MerkleTree, 0, &tree[..4096])
            .unwrap();
        fs.verity_write(ino, VerityItems::MerkleTree, 4096, &tree[4096..])
            .unwrap();
        let desc = vec![1u8; 256];
        fs.verity_finish(ino, &desc).unwrap();
        assert!(fs.is_verity(ino).unwrap());
        assert_eq!(fs.verity_descriptor(ino).unwrap(), desc);
        let mut back = vec![0u8; 5000];
        assert_eq!(
            fs.verity_read(ino, VerityItems::MerkleTree, 0, &mut back)
                .unwrap(),
            5000
        );
        assert_eq!(back, tree);
        let mut mid = vec![0u8; 100];
        assert_eq!(
            fs.verity_read(ino, VerityItems::MerkleTree, 2000, &mut mid)
                .unwrap(),
            100
        );
        assert_eq!(&mid[..], &tree[2000..2100]);
        // Past the end: nothing.
        assert_eq!(
            fs.verity_read(ino, VerityItems::MerkleTree, 5000, &mut mid)
                .unwrap(),
            0
        );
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
