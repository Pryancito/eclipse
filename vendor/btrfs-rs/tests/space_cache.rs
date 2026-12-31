#![cfg(feature = "std")]
//! The free space tree as mount options ask for it (btrfs/342):
//! `clear_cache,nospace_cache` takes it away, `space_cache=v2` builds it
//! where there is none, `clear_cache` builds it again, and `nospace_cache`
//! alone is refused on a volume that has one. `btrfs check` takes the
//! volume every time.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use btrfs::device::{BlockDevice, FileDevice};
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
    }
}

fn mkfs(name: &str) -> Tmp {
    let p = Tmp(std::env::temp_dir().join(format!("btrfs-sc-{}-{}", std::process::id(), name)));
    fs::File::create(&p.0).unwrap().set_len(512 << 20).unwrap();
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

/// Whether the superblock says there is a free space tree, and the check.
fn fst(img: &Path) -> bool {
    progs(&["check", "--readonly"], img);
    let sb = progs(&["inspect-internal", "dump-super"], img);
    let line = sb
        .lines()
        .find(|l| l.starts_with("compat_ro_flags"))
        .unwrap();
    let v = line.split_whitespace().nth(1).unwrap();
    u64::from_str_radix(v.trim_start_matches("0x"), 16).unwrap() & 1 != 0
}

fn use_it(fs: &mut Btrfs, name: &str) {
    let top = fs.root_ino();
    let f = fs.create(top, name, FileKind::Regular, 0o644, 0).unwrap();
    fs.write(f, 0, &vec![7u8; 300_000]).unwrap();
    fs.sync().unwrap();
}

#[test]
fn mount_options_make_and_take_away_the_free_space_tree() {
    if !have_progs() {
        return;
    }
    let img = mkfs("342");
    assert!(fst(&img.0));
    {
        let mut fs = mount(&img.0);
        assert_eq!(fs.set_space_cache(false, true, false), Err(Error::Invalid));
        fs.set_space_cache(false, true, true).unwrap();
        use_it(&mut fs, "a");
    }
    assert!(!fst(&img.0));
    {
        // Nothing asked for: none made.
        let mut fs = mount(&img.0);
        fs.set_space_cache(false, false, false).unwrap();
        fs.set_space_cache(false, true, false).unwrap();
        use_it(&mut fs, "b");
    }
    assert!(!fst(&img.0));
    {
        let mut fs = mount(&img.0);
        fs.set_space_cache(true, false, false).unwrap();
        use_it(&mut fs, "c");
    }
    assert!(fst(&img.0));
    {
        // Built again.
        let mut fs = mount(&img.0);
        fs.set_space_cache(false, false, true).unwrap();
        use_it(&mut fs, "d");
    }
    assert!(fst(&img.0));
}
