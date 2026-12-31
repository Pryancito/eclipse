#![cfg(feature = "std")]
//! Space a delete frees is pinned until the next commit (tree COW): an
//! allocation that finds no room commits and tries again instead of
//! answering `NoSpace` (generic/371), and freeing an unlinked inode at its
//! last close works on a full volume (generic/735). `btrfs check` passes
//! after each.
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
    let p = std::env::temp_dir().join(format!(
        "btrfs-space-reuse-{}-{}.img",
        std::process::id(),
        name
    ));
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

/// Both layouts: `no-holes` (mkfs's default) and explicit hole items.
const LAYOUTS: [&[&str]; 2] = [&[], &["-O", "^no-holes"]];

fn each_layout(name: &str, f: impl Fn(&mut Btrfs, &Path)) {
    if !have_progs() {
        eprintln!("btrfs-progs not available; skipping");
        return;
    }
    for (i, args) in LAYOUTS.iter().enumerate() {
        let img = mkfs(&format!("{name}-{i}"), 256 << 20, args);
        {
            let mut fs = mount(&img.0);
            f(&mut fs, &img.0);
            fs.sync().unwrap();
        }
        check(&img.0);
    }
}

/// generic/371: a write and an fallocate of 80 MiB each, deleted and done
/// again over and over on 256 MiB, never more than 160 MiB live. What a
/// delete frees is pinned until the next commit; allocation has to commit
/// and try again rather than say `NoSpace`.
#[test]
fn space_freed_by_a_delete_comes_back_for_the_next_allocation() {
    each_layout("reuse", |fs, _| {
        let root = fs.root_ino();
        let chunk = vec![0x5au8; 1 << 20];
        let size = 80u64 << 20;
        let mut a = fs.create(root, "a", FileKind::Regular, 0o644, 0).unwrap();
        for _ in 0..80 {
            fs.write(a, 0, &chunk).unwrap();
        }
        let mut b = fs.create(root, "b", FileKind::Regular, 0o644, 0).unwrap();
        for round in 0..20 {
            fs.fallocate(b, 0, size, false)
                .unwrap_or_else(|e| panic!("round {round}: fallocate: {e:?}"));
            fs.unlink(root, "a").unwrap();
            a = fs.create(root, "a", FileKind::Regular, 0o644, 0).unwrap();
            for i in 0..80u64 {
                fs.write(a, i << 20, &chunk)
                    .unwrap_or_else(|e| panic!("round {round}: write {i}: {e:?}"));
            }
            fs.unlink(root, "b").unwrap();
            b = fs.create(root, "b", FileKind::Regular, 0o644, 0).unwrap();
        }
        let _ = (a, b);
    });
}

/// generic/735: on a full 80 MiB mixed volume, deleting a 1 MiB
/// preallocated file must give the next small appending write room again, even
/// though what the delete freed stays pinned until a commit.
#[test]
fn freeing_an_unlinked_inode_works_on_a_full_volume() {
    if !have_progs() {
        eprintln!("btrfs-progs not available; skipping");
        return;
    }
    let img = mkfs("full735", 80 << 20, &["--mixed"]);
    {
        let mut fs = mount(&img.0);
        let root = fs.root_ino();
        let tmp = fs.create(root, "tmp", FileKind::Regular, 0o644, 0).unwrap();
        fs.fallocate(tmp, 0, 1 << 20, false).unwrap();
        let file = fs
            .create(root, "file", FileKind::Regular, 0o644, 0)
            .unwrap();
        fs.fallocate(file, 0, 10 << 20, false).unwrap();
        let max_pos = 0xffff_ffffu64 * 4096;
        fs.insert_range(file, 1 << 20, max_pos - (12 << 20))
            .unwrap();
        // Fill as xfstests' _fill_fs does: fallocate files, halving the
        // size each time one does not fit, down to a block.
        let mut size = 80u64 << 20;
        let mut n = 0;
        while size >= 4096 {
            let name = format!("fill{n}");
            n += 1;
            let Ok(f) = fs.create(root, name.as_str(), FileKind::Regular, 0o644, 0) else {
                size /= 2;
                continue;
            };
            if fs.fallocate(f, 0, size, false).is_err() {
                size /= 2;
            }
        }
        fs.sync().unwrap();
        // The kernel frees an unlinked inode at its last close: unlink
        // leaves an orphan, set_open(false) reaps it.
        fs.set_open_check(Box::new(move |ino| ino == tmp));
        fs.unlink(root, "tmp").unwrap();
        fs.set_open(tmp, false)
            .expect("reap the orphan on a full volume");
        // xfs_io -ad: O_DIRECT appends, a block at a time.
        let data = vec![0xffu8; 4096];
        for i in 0..2 {
            let end = fs.stat(file).unwrap().size;
            fs.write(file, end, &data)
                .unwrap_or_else(|e| panic!("block {i} after the delete: {e:?}"));
        }
        fs.sync().unwrap();
    }
    check(&img.0);
}

/// generic/334: whole-file clones of a 64 MiB file while it is rewritten
/// backwards in 64 KiB blocks, until the 400 MiB volume is full. A clone
/// that runs out of room stops at a whole extent with its inode written:
/// no backref without its file extent, no wrong nbytes.
#[test]
fn a_clone_that_fills_the_volume_stops_at_a_whole_extent() {
    if !have_progs() {
        eprintln!("btrfs-progs not available; skipping");
        return;
    }
    let img = mkfs("clone334", 400 << 20, &[]);
    {
        let mut fs = mount(&img.0);
        let root = fs.root_ino();
        let f = fs
            .create(root, "file1", FileKind::Regular, 0o644, 0)
            .unwrap();
        let a = vec![0x61u8; 65536];
        for i in 0..1024u64 {
            fs.write(f, i * 65536, &a).unwrap();
        }
        fs.sync().unwrap();
        let c = vec![0x63u8; 65536];
        let (mut n, mut i, mut refused) = (0, 1023u64, 0);
        while refused <= 60 {
            for _ in 0..7 {
                if fs.write(f, i * 65536, &c).is_err() {
                    refused += 1;
                }
                i = if i == 0 { 1023 } else { i - 1 };
            }
            let name = format!("snap_{n}");
            n += 1;
            match fs.create(root, name.as_str(), FileKind::Regular, 0o644, 0) {
                Ok(s) => {
                    if fs.clone_range(f, 0, s, 0, 1024 * 65536).is_err() {
                        refused += 1;
                    }
                }
                Err(_) => refused += 1,
            }
            fs.sync().unwrap();
        }
    }
    check(&img.0);
}
