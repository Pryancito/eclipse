#![cfg(feature = "std")]
//! Simple quotas made and kept by this driver, recounted by
//! `btrfs check --qgroup-report` (btrfs-progs 6.7 or later, which knows
//! squota; skipped with an older one or none) and compared with what
//! `dump-tree` says each subvolume owns, as xfstests btrfs/301 counts it.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use btrfs::device::{BlockDevice, FileDevice};
use btrfs::qgroup::{qgroupid, QgroupLimit, LIMIT_MAX_EXCL, STATUS_FLAG_SIMPLE_MODE};
use btrfs::{Btrfs, Error, FileKind};

/// btrfs-progs that can make and check simple quotas.
fn have_squota_progs() -> bool {
    Command::new("btrfstune")
        .arg("--help")
        .output()
        .map(|o| {
            String::from_utf8_lossy(&o.stdout).contains("--enable-simple-quota")
                || String::from_utf8_lossy(&o.stderr).contains("--enable-simple-quota")
        })
        .unwrap_or(false)
}

struct Img(PathBuf);
impl Drop for Img {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn mkfs(name: &str) -> Img {
    let p = std::env::temp_dir().join(format!("btrfs-sq-{}-{}.img", std::process::id(), name));
    let f = fs::File::create(&p).unwrap();
    f.set_len(512 << 20).unwrap();
    drop(f);
    let out = Command::new("mkfs.btrfs")
        .arg("-q")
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

fn mount(img: &Path) -> Btrfs {
    let f = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(img)
        .unwrap();
    let dev: Arc<dyn BlockDevice> = Arc::new(FileDevice::open(f).unwrap());
    Btrfs::mount(dev, false).unwrap()
}

fn run(cmd: &str, args: &[&str], img: &Path) -> String {
    let out = Command::new(cmd).args(args).arg(img).output().unwrap();
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "{cmd} {args:?}:\n{text}");
    text
}

/// `btrfs check` passes, and its squota recount agrees with ours.
fn check(img: &Path) {
    let text = run(
        "btrfs",
        &["check", "--force", "--readonly", "--qgroup-report"],
        img,
    );
    if std::env::var("QG_SHOW").is_ok() {
        eprintln!("{text}");
    }
    assert!(
        !text.contains("are different") && !text.contains("inconsistent"),
        "qgroup counts differ:\n{text}"
    );
    let text = run("btrfs", &["check", "--force", "--readonly"], img);
    assert!(!text.contains("ERROR"), "{text}");
}

/// The tree blocks `dump-tree` shows owned by `id`, in bytes (btrfs/301's
/// `count_subvol_owned_metadata`).
fn owned_metadata(img: &Path, id: u64) -> u64 {
    let text = run("btrfs", &["inspect-internal", "dump-tree"], img);
    let mut blocks: Vec<&str> = text
        .lines()
        .filter(|l| l.contains(&format!("owner {id}")) && l.split_whitespace().nth(1).is_some())
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            match (w.next(), w.next()) {
                (Some("leaf" | "node"), Some(b)) => Some(b),
                _ => None,
            }
        })
        .collect();
    blocks.sort();
    blocks.dedup();
    blocks.len() as u64 * 16384
}

fn usage(fs: &Btrfs, id: u64) -> u64 {
    fs.qgroups()
        .iter()
        .find(|g| g.id == qgroupid(0, id))
        .map_or(0, |g| g.excl)
}

fn file(fs: &mut Btrfs, dir: u64, name: &str, len: usize) -> u64 {
    let ino = fs.create(dir, name, FileKind::Regular, 0o644, 0).unwrap();
    assert_eq!(fs.write(ino, 0, &vec![7u8; len]).unwrap(), len);
    ino
}

/// Enabled by this driver: each extent counts once, to the subvolume that
/// wrote it; a clone elsewhere adds nothing, and the owner keeps it until
/// the last reference goes.
#[test]
fn extents_count_to_their_owner() {
    if !have_squota_progs() {
        return;
    }
    let img = mkfs("owner");
    let (a, b);
    {
        let mut fs = mount(&img.0);
        let root = fs.root_ino();
        // Blocks this generation made before quotas count as Linux's check
        // counts them (btrfs/328).
        file(&mut fs, root, "before", 70000);
        fs.quota_enable_simple().unwrap();
        assert_ne!(fs.quota_flags() & STATUS_FLAG_SIMPLE_MODE, 0);
        assert_eq!(fs.quota_rescan(), Err(Error::Invalid));
        a = fs.subvol_create(root, "a").unwrap();
        b = fs.subvol_create(root, "b").unwrap();
        let (ra, rb) = (fs.subvol_root_ino(a), fs.subvol_root_ino(b));
        let f = file(&mut fs, ra, "f", 128 << 10);
        let g = fs.create(rb, "g", FileKind::Regular, 0o644, 0).unwrap();
        fs.clone_range(f, 0, g, 0, 0).unwrap();
        for i in 0..40 {
            file(&mut fs, ra, &format!("small{i}"), 3000);
        }
        fs.sync().unwrap();
    }
    check(&img.0);
    {
        let fs = mount(&img.0);
        let meta_a = owned_metadata(&img.0, a);
        let meta_b = owned_metadata(&img.0, b);
        assert_eq!(usage(&fs, a), (128 << 10) + 40 * 4096 + meta_a);
        assert_eq!(usage(&fs, b), meta_b);
    }
    {
        let mut fs = mount(&img.0);
        let root = fs.root_ino();
        // The owner goes; what b still shares stays counted to it, so its
        // qgroup cannot be destroyed (btrfs/349).
        let ra = fs.subvol_root_ino(a);
        for i in 0..40 {
            fs.unlink(ra, &format!("small{i}")).unwrap();
        }
        fs.unlink(ra, "f").unwrap();
        fs.unlink(root, "a").unwrap();
        assert_eq!(usage(&fs, a), 128 << 10);
        assert_eq!(fs.qgroup_destroy(qgroupid(0, a)), Err(Error::Busy));
        let rb = fs.subvol_root_ino(b);
        fs.unlink(rb, "g").unwrap();
        assert_eq!(usage(&fs, a), 0);
        fs.qgroup_destroy(qgroupid(0, a)).unwrap();
        fs.sync().unwrap();
    }
    check(&img.0);
}

/// Snapshots, many subvolumes made and deleted, a remount in between
/// (btrfs/331), and a limit refused with EDQUOT.
#[test]
fn subvolumes_snapshots_and_limits() {
    if !have_squota_progs() {
        return;
    }
    let img = mkfs("snap");
    let (s, n);
    {
        let mut fs = mount(&img.0);
        let root = fs.root_ino();
        fs.quota_enable_simple().unwrap();
        for i in 0..30 {
            let id = fs.subvol_create(root, &format!("sv.{i}")).unwrap();
            let r = fs.subvol_root_ino(id);
            file(&mut fs, r, "x", 9000);
        }
        for i in 10..30 {
            let sv = fs.lookup(root, &format!("sv.{i}")).unwrap();
            fs.unlink(sv, "x").unwrap();
            fs.unlink(root, &format!("sv.{i}")).unwrap();
        }
        fs.sync().unwrap();
    }
    check(&img.0);
    {
        let mut fs = mount(&img.0);
        let root = fs.root_ino();
        let boom = fs.subvol_create(root, "BOOM").unwrap();
        let r = fs.subvol_root_ino(boom);
        file(&mut fs, r, "y", 50000);
        for i in 0..5 {
            fs.subvol_snapshot(boom, root, &format!("BOOM.{i}"), false)
                .unwrap();
        }
        s = fs.lookup(root, "BOOM.0").map(btrfs::ino_root).unwrap();
        let rs = fs.subvol_root_ino(s);
        fs.qgroup_limit(
            qgroupid(0, s),
            QgroupLimit {
                flags: LIMIT_MAX_EXCL,
                max_excl: usage(&fs, s) + (512 << 10),
                ..Default::default()
            },
        )
        .unwrap();
        let big = fs.create(rs, "big", FileKind::Regular, 0o644, 0).unwrap();
        // What fits goes in; the next write is refused.
        n = fs.write(big, 0, &vec![1u8; 1 << 20]).unwrap();
        assert!(n < 1 << 20, "{n}");
        assert_eq!(
            fs.write(big, n as u64, &vec![1u8; 1 << 20]),
            Err(Error::QuotaExceeded)
        );
        fs.sync().unwrap();
    }
    check(&img.0);
    let fs = mount(&img.0);
    // The snapshot's copied tree blocks are its own; the shared data is
    // still its source's.
    assert_eq!(usage(&fs, s), n as u64 + owned_metadata(&img.0, s));
}

/// Turned on by `btrfstune --enable-simple-quota`, kept by this driver,
/// turned off by `btrfstune --remove-simple-quota` (btrfs/332).
#[test]
fn btrfstune_simple_quotas_are_kept() {
    if !have_squota_progs() {
        return;
    }
    let img = mkfs("tune");
    {
        let mut fs = mount(&img.0);
        let root = fs.root_ino();
        file(&mut fs, root, "old", 100000);
        fs.sync().unwrap();
    }
    run("btrfstune", &["--enable-simple-quota"], &img.0);
    check(&img.0);
    {
        let mut fs = mount(&img.0);
        assert!(fs.quota_enabled());
        let root = fs.root_ino();
        let d = fs.create(root, "d2", FileKind::Dir, 0o755, 0).unwrap();
        for i in 0..50 {
            file(&mut fs, d, &format!("n{i}"), 5000 + i * 100);
        }
        // What fsstress does besides: clones, preallocation, cuts.
        let big = file(&mut fs, d, "big", 300_000);
        let c = fs.create(d, "clone", FileKind::Regular, 0o644, 0).unwrap();
        fs.clone_range(big, 0, c, 0, 0).unwrap();
        fs.write(c, 8192, &[9u8; 5000]).unwrap();
        fs.fallocate(c, 409_600, 204_800, false).unwrap();
        fs.truncate(big, 70_000).unwrap();
        let s = fs.create(d, "sym", FileKind::Symlink, 0o777, 0).unwrap();
        fs.write_symlink(s, 0, b"n3").unwrap();
        fs.unlink(root, "old").unwrap();
        fs.sync().unwrap();
    }
    check(&img.0);
    run("btrfstune", &["--remove-simple-quota"], &img.0);
    check(&img.0);
    let dump = run("btrfs", &["inspect-internal", "dump-tree"], &img.0);
    assert!(!dump.contains("bad eb"), "{dump}");
    let mut fs = mount(&img.0);
    assert!(!fs.quota_enabled());
    let root = fs.root_ino();
    let d = fs.lookup(root, "d2").unwrap();
    let n = fs.lookup(d, "n3").unwrap();
    assert_eq!(fs.stat(n).unwrap().size, 5300);
}
