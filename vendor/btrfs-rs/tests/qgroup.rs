#![cfg(feature = "std")]
//! Quota groups kept by this driver must be what `btrfs check
//! --qgroup-report` recounts from the extent tree: xfstests runs it after
//! every btrfs qgroup test. Skipped when btrfs-progs is not installed.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use btrfs::device::{BlockDevice, FileDevice};
use btrfs::qgroup::{qgroupid, QgroupLimit, LIMIT_MAX_RFER};
use btrfs::{Btrfs, Error, FileKind};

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
    let p = std::env::temp_dir().join(format!("btrfs-qg-{}-{}.img", std::process::id(), name));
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

/// `btrfs check --qgroup-report` passes and its counters agree with ours.
fn qgroup_report(img: &Path) -> String {
    let out = Command::new("btrfs")
        .args(["check", "--force", "--readonly", "--qgroup-report"])
        .arg(img)
        .output()
        .unwrap();
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    if std::env::var("QG_SHOW").is_ok() {
        eprintln!("{text}");
    }
    assert!(out.status.success(), "qgroup report failed:\n{text}");
    assert!(
        !text.contains("are different") && !text.contains("inconsistent"),
        "qgroup counts differ:\n{text}"
    );
    let full = Command::new("btrfs")
        .args(["check", "--force", "--readonly"])
        .arg(img)
        .output()
        .unwrap();
    assert!(
        full.status.success(),
        "btrfs check failed:\n{}\n{}",
        String::from_utf8_lossy(&full.stdout),
        String::from_utf8_lossy(&full.stderr)
    );
    text
}

fn churn(fs: &mut Btrfs, n: usize) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static ROUND: AtomicUsize = AtomicUsize::new(0);
    let round = ROUND.fetch_add(1, Ordering::Relaxed);
    let root = fs.root_ino();
    let mut dirs = Vec::new();
    for d in 0..4 {
        dirs.push(
            fs.create(root, &format!("d{round}-{d}"), FileKind::Dir, 0o755, 0)
                .unwrap(),
        );
    }
    for i in 0..n {
        let dir = dirs[i % dirs.len()];
        let ino = fs
            .create(dir, &format!("f-{i}"), FileKind::Regular, 0o644, 0)
            .unwrap();
        let len = 512 + (i * 7919) % 40000;
        let data: Vec<u8> = (0..len).map(|j| (i ^ j) as u8).collect();
        fs.write(ino, 0, &data).unwrap();
        if i % 5 == 0 {
            fs.write(ino, 4096, &data[..data.len().min(9000)]).unwrap();
        }
        if i % 7 == 0 {
            fs.truncate(ino, 100).unwrap();
        }
    }
    fs.sync().unwrap();
    for i in (0..n).step_by(2) {
        let dir = dirs[i % dirs.len()];
        fs.unlink(dir, &format!("f-{i}")).unwrap();
    }
    fs.sync().unwrap();
}

#[test]
fn enabling_on_a_used_volume_counts_what_is_there() {
    if !have_progs() {
        return;
    }
    let img = mkfs("enable", 256 << 20, &[]);
    {
        let mut fs = mount(&img.0);
        churn(&mut fs, 400);
        fs.quota_enable().unwrap();
        assert!(fs.quota_enabled());
        let g = fs.qgroups();
        assert_eq!(g.len(), 1);
        assert_eq!(g[0].id, qgroupid(0, 5));
        assert!(g[0].rfer > 0 && g[0].rfer == g[0].excl);
        fs.sync().unwrap();
    }
    qgroup_report(&img.0);
}

#[test]
fn counters_follow_every_change_while_on() {
    if !have_progs() {
        return;
    }
    let img = mkfs("follow", 256 << 20, &[]);
    {
        let mut fs = mount(&img.0);
        fs.quota_enable().unwrap();
        churn(&mut fs, 1500);
    }
    qgroup_report(&img.0);
    // And across a remount: the tree is read back and kept counting.
    {
        let mut fs = mount(&img.0);
        assert!(fs.quota_enabled());
        churn(&mut fs, 300);
    }
    qgroup_report(&img.0);
}

#[test]
fn a_volume_mkfs_made_with_quotas_is_kept() {
    if !have_progs() {
        return;
    }
    let img = mkfs("mkfsq", 256 << 20, &["-O", "quota"]);
    {
        let mut fs = mount(&img.0);
        assert!(fs.quota_enabled());
        churn(&mut fs, 500);
    }
    qgroup_report(&img.0);
}

#[test]
fn a_higher_level_qgroup_counts_its_members() {
    if !have_progs() {
        return;
    }
    let img = mkfs("levels", 256 << 20, &[]);
    {
        let mut fs = mount(&img.0);
        fs.quota_enable().unwrap();
        fs.qgroup_create(qgroupid(1, 100)).unwrap();
        fs.qgroup_relation(qgroupid(0, 5), qgroupid(1, 100), true)
            .unwrap();
        churn(&mut fs, 300);
        let g = fs.qgroups();
        let top = g.iter().find(|g| g.id == qgroupid(1, 100)).unwrap();
        let fs5 = g.iter().find(|g| g.id == qgroupid(0, 5)).unwrap();
        assert_eq!((top.rfer, top.excl), (fs5.rfer, fs5.excl));
        assert_eq!(top.members, vec![qgroupid(0, 5)]);
    }
    qgroup_report(&img.0);
}

#[test]
fn limits_are_kept_and_cleared() {
    if !have_progs() {
        return;
    }
    let img = mkfs("limit", 256 << 20, &[]);
    {
        let mut fs = mount(&img.0);
        fs.quota_enable().unwrap();
        let five = qgroupid(0, 5);
        fs.qgroup_limit(
            five,
            QgroupLimit {
                flags: LIMIT_MAX_RFER,
                max_rfer: 1 << 20,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(fs.qgroup_would_exceed(5, 2 << 20));
        assert!(!fs.qgroup_would_exceed(5, 4096));
        fs.sync().unwrap();
    }
    {
        let mut fs = mount(&img.0);
        let g = fs.qgroups();
        assert_eq!(g[0].limit.max_rfer, 1 << 20);
        fs.qgroup_limit(
            qgroupid(0, 5),
            QgroupLimit {
                flags: LIMIT_MAX_RFER,
                max_rfer: u64::MAX,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!fs.qgroup_would_exceed(5, 2 << 20));
    }
    qgroup_report(&img.0);
}

#[test]
fn disabling_takes_the_quota_tree_away() {
    if !have_progs() {
        return;
    }
    let img = mkfs("disable", 256 << 20, &[]);
    {
        let mut fs = mount(&img.0);
        fs.quota_enable().unwrap();
        churn(&mut fs, 200);
        fs.quota_disable().unwrap();
        assert!(!fs.quota_enabled());
        assert_eq!(fs.qgroup_create(qgroupid(1, 1)), Err(Error::NotConfigured));
        churn(&mut fs, 50);
        // On again: counted from scratch.
        fs.quota_enable().unwrap();
        fs.sync().unwrap();
    }
    qgroup_report(&img.0);
    let out = Command::new("btrfs")
        .args(["inspect-internal", "dump-tree", "-t", "root"])
        .arg(&img.0)
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("QUOTA_TREE ROOT_ITEM"));
}

#[test]
fn a_level_zero_qgroup_of_a_live_subvolume_stays() {
    if !have_progs() {
        return;
    }
    let img = mkfs("busy", 128 << 20, &[]);
    let mut fs = mount(&img.0);
    fs.quota_enable().unwrap();
    assert_eq!(fs.qgroup_destroy(qgroupid(0, 5)), Err(Error::Busy));
    fs.qgroup_create(qgroupid(1, 7)).unwrap();
    assert_eq!(fs.qgroup_create(qgroupid(1, 7)), Err(Error::Exists));
    fs.qgroup_destroy(qgroupid(1, 7)).unwrap();
}

fn limit(fs: &mut Btrfs, bytes: u64) {
    fs.qgroup_limit(
        qgroupid(0, 5),
        QgroupLimit {
            flags: LIMIT_MAX_RFER,
            max_rfer: bytes,
            ..Default::default()
        },
    )
    .unwrap();
}

/// btrfs/126: a write past the limit is `EDQUOT`, after what fits.
#[test]
fn a_write_past_the_limit_is_edquot() {
    if !have_progs() {
        return;
    }
    let img = mkfs("edquot", 256 << 20, &[]);
    {
        let mut fs = mount(&img.0);
        fs.quota_enable().unwrap();
        limit(&mut fs, 512 << 10);
        let ino = fs
            .create(fs.root_ino(), "test_file", FileKind::Regular, 0o644, 0)
            .unwrap();
        let chunk = vec![0xcd; 64 << 10];
        let mut off = 0u64;
        let err = loop {
            match fs.write(ino, off, &chunk) {
                Ok(n) => off += n as u64,
                Err(e) => break e,
            }
            assert!(off <= 1 << 20, "wrote {off} bytes past a 512 KiB limit");
        };
        assert_eq!(err, Error::QuotaExceeded);
        assert!(off > 0 && off <= 512 << 10, "wrote {off}");
        fs.sync().unwrap();
    }
    qgroup_report(&img.0);
}

/// A write far past the end leaves a hole that costs nothing; one bigger
/// than the room left is `EDQUOT` after what fits, never `ENOSPC`, and the
/// file can still be removed (btrfs/193).
#[test]
fn a_sparse_write_costs_only_its_own_bytes() {
    if !have_progs() {
        return;
    }
    let img = mkfs("edquot-gap", 256 << 20, &[]);
    {
        let mut fs = mount(&img.0);
        fs.quota_enable().unwrap();
        limit(&mut fs, 1 << 20);
        let ino = fs
            .create(fs.root_ino(), "file", FileKind::Regular, 0o644, 0)
            .unwrap();
        assert_eq!(fs.write(ino, 0, &[1; 4096]), Ok(4096));
        assert_eq!(fs.write(ino, 8 << 20, &[1; 4096]), Ok(4096));
        let big = vec![2u8; 2 << 20];
        let mut off = 16u64 << 20;
        let err = loop {
            match fs.write(ino, off, &big[..]) {
                Ok(n) => off += n as u64,
                Err(e) => break e,
            }
        };
        assert_eq!(err, Error::QuotaExceeded);
        assert!(
            off - (16 << 20) < 1 << 20,
            "wrote {} bytes",
            off - (16 << 20)
        );
        fs.unlink(fs.root_ino(), "file").unwrap();
        fs.sync().unwrap();
    }
    qgroup_report(&img.0);
}

/// btrfs/099: rewriting the same range never grows the count, and what a
/// removed file held is free for the next one.
#[test]
fn rewrites_and_removals_give_room_back() {
    if !have_progs() {
        return;
    }
    let img = mkfs("room", 512 << 20, &[]);
    {
        let mut fs = mount(&img.0);
        fs.quota_enable().unwrap();
        limit(&mut fs, 128 << 20);
        let root = fs.root_ino();
        let ino = fs.create(root, "foo", FileKind::Regular, 0o644, 0).unwrap();
        let block = vec![0x5a; 2 << 20];
        for _ in 0..5 {
            for i in 0..16u64 {
                assert_eq!(fs.write(ino, i * (2 << 20), &block).unwrap(), 2 << 20);
            }
        }
        fs.sync().unwrap();
        fs.unlink(root, "foo").unwrap();
        fs.sync().unwrap();
        let ino = fs.create(root, "foo", FileKind::Regular, 0o644, 0).unwrap();
        for i in 0..63u64 {
            assert_eq!(fs.write(ino, i * (2 << 20), &block).unwrap(), 2 << 20);
        }
        fs.sync().unwrap();
    }
    qgroup_report(&img.0);
}

/// btrfs/230: over its limit, a subvolume takes no change of metadata
/// either (`touch` is `EDQUOT`), but a file can still go.
#[test]
fn over_the_limit_metadata_changes_are_edquot() {
    if !have_progs() {
        return;
    }
    let img = mkfs("meta-edquot", 256 << 20, &[]);
    {
        let mut fs = mount(&img.0);
        let root = fs.root_ino();
        let ino = fs
            .create(root, "file", FileKind::Regular, 0o644, 0)
            .unwrap();
        fs.write(ino, 0, &vec![0xcd; 4 << 20]).unwrap();
        fs.quota_enable().unwrap();
        limit(&mut fs, 2 << 20);
        assert_eq!(
            fs.set_attr(ino, None, None, None, None, Some((1, 0))),
            Err(Error::QuotaExceeded)
        );
        assert_eq!(
            fs.create(root, "new", FileKind::Regular, 0o644, 0),
            Err(Error::QuotaExceeded)
        );
        fs.unlink(root, "file").unwrap();
        fs.create(root, "new", FileKind::Regular, 0o644, 0).unwrap();
        fs.sync().unwrap();
    }
    qgroup_report(&img.0);
}
