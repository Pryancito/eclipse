#![cfg(feature = "std")]
//! Balance (`Btrfs::balance`): every chunk moved and dropped, then
//! `btrfs check` (with its qgroup recount and the data checksums) and the
//! files read back, as xfstests btrfs/123 and btrfs/255 do it.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use btrfs::device::{BlockDevice, FileDevice};
use btrfs::fs::balance::{Balance, BalanceArgs, ARGS_USAGE, BALANCE_DATA};
use btrfs::{Btrfs, FileKind};

fn have_progs() -> bool {
    Command::new("mkfs.btrfs")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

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

fn image(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("btrfs-bal-{}-{}.img", std::process::id(), name))
}

fn mkfs(name: &str, args: &[&str]) -> Img {
    let p = image(name);
    let f = fs::File::create(&p).unwrap();
    f.set_len(1 << 30).unwrap();
    drop(f);
    let out = Command::new("mkfs.btrfs")
        .arg("-q")
        .args(args)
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

fn run(args: &[&str], img: &Path) -> String {
    let out = Command::new("btrfs").args(args).arg(img).output().unwrap();
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "btrfs {args:?}:\n{text}");
    text
}

/// `btrfs check` passes, data checksums and qgroup counts included.
fn check(img: &Path) {
    let text = run(
        &[
            "check",
            "--force",
            "--readonly",
            "--check-data-csum",
            "--qgroup-report",
        ],
        img,
    );
    if std::env::var("QG_SHOW").is_ok() {
        eprintln!("{text}");
    }
    assert!(
        !text.contains("are different") && !text.contains("inconsistent"),
        "qgroup counts differ:\n{text}"
    );
    assert!(
        !text.contains("ERROR") && !text.contains("mirror"),
        "{text}"
    );
}

/// The chunks `dump-tree -t chunk` lists: (logical, type).
fn chunks(img: &Path) -> Vec<(u64, String)> {
    let text = run(&["inspect-internal", "dump-tree", "-t", "chunk"], img);
    let mut out = Vec::new();
    let mut lines = text.lines();
    while let Some(l) = lines.next() {
        // item 2 key (FIRST_CHUNK_TREE CHUNK_ITEM 22020096) itemoff ...
        if let Some(rest) = l.split("CHUNK_ITEM ").nth(1) {
            let logical: u64 = rest.split(')').next().unwrap().trim().parse().unwrap();
            let next = lines.next().unwrap_or("");
            let ty = next
                .split("type ")
                .nth(1)
                .unwrap_or("")
                .split_whitespace()
                .next()
                .unwrap_or("");
            out.push((logical, ty.to_string()));
        }
    }
    out
}

fn pattern(i: usize, len: usize) -> Vec<u8> {
    (0..len).map(|j| ((i * 131) ^ (j / 7)) as u8).collect()
}

/// A volume with something of everything: inline and regular files, a
/// cloned range, a subvolume and a snapshot of it.
fn fill(fs: &mut Btrfs) -> Vec<(Vec<String>, Vec<u8>)> {
    let root = fs.root_ino();
    let mut files = Vec::new();
    for i in 0..32 {
        let ino = fs
            .create(root, &format!("small_{i}"), FileKind::Regular, 0o644, 0)
            .unwrap();
        let d = pattern(i, 2048);
        fs.write(ino, 0, &d).unwrap();
        files.push((vec![format!("small_{i}")], d));
    }
    let big = fs
        .create(root, "large", FileKind::Regular, 0o644, 0)
        .unwrap();
    let d = pattern(99, 32 << 20);
    for (n, c) in d.chunks(1 << 20).enumerate() {
        fs.write(big, (n << 20) as u64, c).unwrap();
    }
    files.push((vec!["large".into()], d.clone()));
    let copy = fs
        .create(root, "clone", FileKind::Regular, 0o644, 0)
        .unwrap();
    fs.clone_range(big, 0, copy, 0, 4 << 20).unwrap();
    files.push((vec!["clone".into()], d[..4 << 20].to_vec()));
    let sv = fs.subvol_create(root, "sv").unwrap();
    let svroot = fs.subvol_root_ino(sv);
    for i in 0..8 {
        let ino = fs
            .create(svroot, &format!("f{i}"), FileKind::Regular, 0o644, 0)
            .unwrap();
        let d = pattern(200 + i, 300_000 + i * 4096);
        fs.write(ino, 0, &d).unwrap();
        files.push((vec!["sv".into(), format!("f{i}")], d));
    }
    fs.subvol_snapshot(sv, root, "snap", false).unwrap();
    for i in 0..8 {
        files.push((
            vec!["snap".into(), format!("f{i}")],
            pattern(200 + i, 300_000 + i * 4096),
        ));
    }
    fs.sync().unwrap();
    files
}

fn read_back(fs: &mut Btrfs, files: &[(Vec<String>, Vec<u8>)]) {
    for (path, want) in files {
        let mut ino = fs.root_ino();
        for p in path {
            ino = fs.lookup(ino, p.as_str()).unwrap();
        }
        let mut got = vec![0u8; want.len() + 1];
        let n = fs.read(ino, 0, &mut got).unwrap();
        assert_eq!(n, want.len(), "{path:?}");
        assert!(got[..n] == want[..], "{path:?} reads back different");
    }
}

#[test]
fn a_full_balance_moves_every_chunk() {
    if !have_progs() {
        return;
    }
    let img = mkfs("full", &[]);
    let before = chunks(&img.0);
    let files = {
        let mut fs = mount(&img.0);
        let files = fill(&mut fs);
        fs.quota_enable().unwrap();
        fs.quota_rescan().unwrap();
        fs.sync().unwrap();
        files
    };
    check(&img.0);
    {
        let mut fs = mount(&img.0);
        let stat = fs.balance(&Balance::full()).unwrap();
        assert!(stat.completed >= 3, "{stat:?}");
        fs.sync().unwrap();
        read_back(&mut fs, &files);
    }
    let after = chunks(&img.0);
    for (l, _) in &before {
        assert!(
            !after.iter().any(|(a, _)| a == l),
            "chunk {l} still there: {after:?}"
        );
    }
    for ty in ["DATA", "METADATA", "SYSTEM"] {
        assert!(
            after.iter().any(|(_, t)| t.starts_with(ty)),
            "no {ty} chunk: {after:?}"
        );
    }
    check(&img.0);
    // And again, as btrfs/255 does in a loop.
    {
        let mut fs = mount(&img.0);
        fs.balance(&Balance::full()).unwrap();
        fs.balance(&Balance::full()).unwrap();
        fs.sync().unwrap();
        read_back(&mut fs, &files);
    }
    check(&img.0);
    let mut fs = mount(&img.0);
    read_back(&mut fs, &files);
}

#[test]
fn a_data_balance_keeps_checksums_and_filters_by_usage() {
    if !have_progs() {
        return;
    }
    // Files that progs wrote, with data checksums.
    let dir = std::env::temp_dir().join(format!("btrfs-bal-root-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let mut files = Vec::new();
    for i in 0..6 {
        let d = pattern(i, 1_000_000 + i * 12345);
        fs::write(dir.join(format!("p{i}")), &d).unwrap();
        files.push((vec![format!("p{i}")], d));
    }
    let img = mkfs("data", &["--rootdir", dir.to_str().unwrap()]);
    fs::remove_dir_all(&dir).unwrap();
    {
        let mut fs = mount(&img.0);
        // Nothing is under 0 % used: no chunk qualifies.
        let none = Balance {
            flags: BALANCE_DATA,
            data: BalanceArgs {
                flags: ARGS_USAGE,
                usage: 0,
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(fs.balance(&none).unwrap().completed, 0);
        let data = Balance {
            flags: BALANCE_DATA,
            ..Default::default()
        };
        let stat = fs.balance(&data).unwrap();
        assert!(stat.completed >= 1, "{stat:?}");
        fs.sync().unwrap();
        read_back(&mut fs, &files);
    }
    check(&img.0);
    let mut fs = mount(&img.0);
    read_back(&mut fs, &files);
}

#[test]
fn simple_quotas_count_the_same_after_a_balance() {
    if !have_progs() || !have_squota_progs() {
        return;
    }
    let img = mkfs("sq", &[]);
    let files = {
        let mut fs = mount(&img.0);
        fs.quota_enable_simple().unwrap();
        let files = fill(&mut fs);
        fs.sync().unwrap();
        files
    };
    check(&img.0);
    let before = {
        let mut fs = mount(&img.0);
        let before = fs.qgroups();
        fs.balance(&Balance::full()).unwrap();
        fs.sync().unwrap();
        read_back(&mut fs, &files);
        before
    };
    check(&img.0);
    let fs = mount(&img.0);
    let after = fs.qgroups();
    assert_eq!(
        before
            .iter()
            .map(|g| (g.id, g.rfer, g.excl))
            .collect::<Vec<_>>(),
        after
            .iter()
            .map(|g| (g.id, g.rfer, g.excl))
            .collect::<Vec<_>>()
    );
}
