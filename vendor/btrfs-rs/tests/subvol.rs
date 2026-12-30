#![cfg(feature = "std")]
//! Subvolumes and snapshots made by this driver, checked by `btrfs check`
//! (and its qgroup recount, with quotas on) and read back by btrfs-progs.
//! Skipped when btrfs-progs is not installed.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use btrfs::device::{BlockDevice, FileDevice};
use btrfs::qgroup::qgroupid;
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
    let p = std::env::temp_dir().join(format!("btrfs-sv-{}-{}.img", std::process::id(), name));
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

fn file(fs: &mut Btrfs, dir: u64, name: &str, len: usize, byte: u8) -> u64 {
    let ino = fs.create(dir, name, FileKind::Regular, 0o644, 0).unwrap();
    assert_eq!(fs.write(ino, 0, &vec![byte; len]).unwrap(), len);
    ino
}

fn read_all(fs: &mut Btrfs, ino: u64) -> Vec<u8> {
    let size = fs.stat(ino).unwrap().size as usize;
    let mut buf = vec![0u8; size];
    assert_eq!(fs.read(ino, 0, &mut buf).unwrap(), size);
    buf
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

#[test]
fn a_subvolume_has_its_own_inodes() {
    if !have_progs() {
        return;
    }
    let img = mkfs("create", 256 << 20, &[]);
    {
        let mut fs = mount(&img.0);
        let root = fs.root_ino();
        file(&mut fs, root, "top", 5000, 1);
        let id = fs.subvol_create(root, "sub").unwrap();
        assert_eq!(id, 256);
        let sub = fs.lookup(root, "sub").unwrap();
        assert_eq!(sub, fs.subvol_root_ino(id));
        assert_eq!(btrfs::ino_objectid(sub), 256);
        assert_eq!(fs.parent(sub).unwrap(), root);
        let d = fs.create(sub, "dir", FileKind::Dir, 0o755, 0).unwrap();
        let f = file(&mut fs, d, "inner", 70000, 2);
        assert_eq!(btrfs::ino_root(f), id);
        assert_eq!(btrfs::ino_objectid(d), 257);
        assert_eq!(read_all(&mut fs, f), vec![2u8; 70000]);
        let names: Vec<String> = fs
            .readdir(root)
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert!(names.contains(&"sub".to_string()), "{names:?}");
        assert_eq!(fs.link(root, "cross", f), Err(Error::CrossDevice));
        assert_eq!(
            fs.rename(d, "inner", root, "moved"),
            Err(Error::CrossDevice)
        );
        fs.sync().unwrap();
    }
    let text = progs(&["check", "--force", "--readonly"], &img.0);
    assert!(!text.contains("ERROR"), "{text}");
    {
        let mut fs = mount(&img.0);
        let root = fs.root_ino();
        let sub = fs.lookup(root, "sub").unwrap();
        let d = fs.lookup(sub, "dir").unwrap();
        let f = fs.lookup(d, "inner").unwrap();
        assert_eq!(read_all(&mut fs, f), vec![2u8; 70000]);
        assert_eq!(fs.subvol_info(256).unwrap().name, b"sub");
        // An rmdir of a subvolume that is not empty is refused; empty, it goes.
        assert_eq!(fs.unlink(root, "sub"), Err(Error::NotEmpty));
        fs.unlink(d, "inner").unwrap();
        fs.unlink(sub, "dir").unwrap();
        fs.unlink(root, "sub").unwrap();
        assert_eq!(fs.lookup(root, "sub"), Err(Error::NotFound));
        fs.sync().unwrap();
    }
    qgroup_report(&img.0);
}

#[test]
fn a_snapshot_keeps_what_was_there() {
    if !have_progs() {
        return;
    }
    let img = mkfs("snap", 256 << 20, &[]);
    {
        let mut fs = mount(&img.0);
        fs.quota_enable().unwrap();
        let root = fs.root_ino();
        let id = fs.subvol_create(root, "sub").unwrap();
        let sub = fs.subvol_root_ino(id);
        let a = file(&mut fs, sub, "a", 300_000, 3);
        for i in 0..300 {
            file(&mut fs, sub, &format!("small-{i}"), 100 + i, 4);
        }
        let snap = fs.subvol_snapshot(id, root, "snap", false).unwrap();
        let ro = fs.subvol_snapshot(id, root, "ro", true).unwrap();
        assert!(fs.subvol_read_only(ro).unwrap());
        let r = fs.lookup(root, "ro").unwrap();
        let ra = fs.lookup(r, "a").unwrap();
        assert_eq!(fs.write(ra, 0, b"x"), Err(Error::ReadOnly));
        assert_eq!(
            fs.create(r, "new", FileKind::Regular, 0o644, 0),
            Err(Error::ReadOnly)
        );
        assert_eq!(fs.unlink(r, "a"), Err(Error::ReadOnly));
        assert_eq!(
            fs.subvol_info(snap).unwrap().parent_uuid,
            fs.subvol_info(id).unwrap().uuid
        );
        // The source changes; the snapshot does not.
        fs.write(a, 0, &vec![9u8; 4096]).unwrap();
        fs.unlink(sub, "small-7").unwrap();
        let s = fs.lookup(root, "snap").unwrap();
        let sa = fs.lookup(s, "a").unwrap();
        assert_eq!(read_all(&mut fs, sa), vec![3u8; 300_000]);
        assert!(fs.lookup(s, "small-7").is_ok());
        // And the snapshot changes on its own.
        fs.write(sa, 4096, &vec![8u8; 4096]).unwrap();
        let mut want = vec![9u8; 4096];
        want.extend(vec![3u8; 300_000 - 4096]);
        assert_eq!(read_all(&mut fs, a), want);
        let groups = fs.qgroups();
        for q in [id, snap, ro] {
            assert!(groups.iter().any(|g| g.id == qgroupid(0, q)), "{groups:?}");
        }
        fs.sync().unwrap();
    }
    qgroup_report(&img.0);
    {
        let mut fs = mount(&img.0);
        let root = fs.root_ino();
        fs.subvol_destroy(root, "snap").unwrap();
        fs.subvol_destroy(root, "sub").unwrap();
        let r = fs.lookup(root, "ro").unwrap();
        let ra = fs.lookup(r, "a").unwrap();
        assert_eq!(read_all(&mut fs, ra), vec![3u8; 300_000]);
        fs.sync().unwrap();
    }
    qgroup_report(&img.0);
}

/// btrfs/091: subvolumes made before quotas are turned on, on 64 KiB nodes.
#[test]
fn files_go_into_subvolumes_made_before_quotas() {
    if !have_progs() {
        return;
    }
    let img = mkfs("before-quota", 256 << 20, &["--nodesize", "65536"]);
    {
        let mut fs = mount(&img.0);
        let root = fs.root_ino();
        for n in ["subv1", "subv2", "subv3"] {
            fs.subvol_create(root, n).unwrap();
        }
        fs.quota_enable().unwrap();
        fs.quota_rescan().unwrap();
        let s1 = fs.lookup(root, "subv1").unwrap();
        let f = file(&mut fs, s1, "file1", 256 << 10, 5);
        assert_eq!(read_all(&mut fs, f).len(), 256 << 10);
        fs.sync().unwrap();
    }
    qgroup_report(&img.0);
}

/// `set-default` as btrfs-progs reads it back (`get-default`), and the
/// default subvolume cannot be deleted.
#[test]
fn the_default_subvolume_is_what_progs_reads() {
    if !have_progs() {
        return;
    }
    let img = mkfs("default", 256 << 20, &[]);
    {
        let mut fs = mount(&img.0);
        let root = fs.root_ino();
        assert_eq!(fs.default_subvol().unwrap(), 5);
        let id = fs.subvol_create(root, "sub").unwrap();
        assert_eq!(fs.set_default_subvol(999), Err(Error::NotFound));
        fs.set_default_subvol(id).unwrap();
        assert_eq!(fs.default_subvol().unwrap(), id);
        assert_eq!(fs.subvol_destroy(root, "sub"), Err(Error::NotPermitted));
        fs.sync().unwrap();
    }
    let text = progs(&["check", "--force", "--readonly"], &img.0);
    assert!(!text.contains("ERROR"), "{text}");
    let text = progs(&["inspect-internal", "dump-tree", "-t", "root"], &img.0);
    assert!(text.contains("location key (256 ROOT_ITEM"), "{text}");
    {
        let mut fs = mount(&img.0);
        assert_eq!(fs.default_subvol().unwrap(), 256);
        fs.set_default_subvol(0).unwrap();
        fs.subvol_destroy(fs.root_ino(), "sub").unwrap();
        fs.sync().unwrap();
    }
    let text = progs(&["check", "--force", "--readonly"], &img.0);
    assert!(!text.contains("ERROR"), "{text}");
}
