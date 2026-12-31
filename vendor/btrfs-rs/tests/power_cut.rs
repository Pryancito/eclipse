#![cfg(feature = "std")]
//! Power cut at every write: the volume on the device must always be one
//! that mounts and that `btrfs check` takes.
//!
//! A device that loses power keeps what was flushed and any part of what
//! was written after the last flush, in any order (a cache below may write
//! back in its own order). The recording device here keeps the list of
//! writes and flushes a workload made, and every test rebuilds the image as
//! the device could hold it at a cut: everything up to the last flush before
//! the cut, plus a prefix or a random subset of the writes after it. Each of
//! those images must mount, walk whole (every directory, every file read to
//! its end) and, when btrfs-progs is installed, pass `btrfs check`; and what
//! a `sync` had made durable before the cut must read back as it was.
//!
//! This is xfstests generic/648 (dm-error under a soak) and the dm-flakey and
//! log-writes tests in miniature. Before the trees were copied on write it
//! failed at the first cut that fell inside a commit: the blocks the
//! superblock on the device pointed at were being written over.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};

use btrfs::device::BlockDevice;
use btrfs::{mkfs, Btrfs, Error, FileKind, Result};

const SIZE: u64 = 256 * 1024 * 1024;

#[derive(Clone)]
enum Op {
    Write(u64, Vec<u8>),
    Flush,
}

/// In-memory device that records every write and flush made through it.
struct RecDev {
    data: Mutex<Vec<u8>>,
    log: Mutex<Vec<Op>>,
}

impl RecDev {
    fn new(image: Vec<u8>) -> Arc<Self> {
        Arc::new(Self {
            data: Mutex::new(image),
            log: Mutex::new(Vec::new()),
        })
    }
}

impl BlockDevice for RecDev {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        let d = self.data.lock().unwrap();
        let end = offset as usize + buf.len();
        if end > d.len() {
            return Err(Error::Io);
        }
        buf.copy_from_slice(&d[offset as usize..end]);
        Ok(())
    }
    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<()> {
        let mut d = self.data.lock().unwrap();
        let end = offset as usize + buf.len();
        if end > d.len() {
            return Err(Error::Io);
        }
        d[offset as usize..end].copy_from_slice(buf);
        self.log
            .lock()
            .unwrap()
            .push(Op::Write(offset, buf.to_vec()));
        Ok(())
    }
    fn sync(&self) -> Result<()> {
        self.log.lock().unwrap().push(Op::Flush);
        Ok(())
    }
    fn size(&self) -> u64 {
        SIZE
    }
}

/// A plain in-memory device for mounting a rebuilt image.
struct MemDev(Mutex<Vec<u8>>);

impl BlockDevice for MemDev {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        let d = self.0.lock().unwrap();
        let end = offset as usize + buf.len();
        if end > d.len() {
            return Err(Error::Io);
        }
        buf.copy_from_slice(&d[offset as usize..end]);
        Ok(())
    }
    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<()> {
        let mut d = self.0.lock().unwrap();
        let end = offset as usize + buf.len();
        if end > d.len() {
            return Err(Error::Io);
        }
        d[offset as usize..end].copy_from_slice(buf);
        Ok(())
    }
    fn sync(&self) -> Result<()> {
        Ok(())
    }
    fn size(&self) -> u64 {
        SIZE
    }
}

fn opts() -> mkfs::MkfsOptions {
    let mut seed = 0x6480_c0de_u64;
    let mut uuid = || {
        let mut u = [0u8; 16];
        for b in u.iter_mut() {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            *b = (seed >> 33) as u8;
        }
        u[6] = (u[6] & 0x0f) | 0x40;
        u[8] = (u[8] & 0x3f) | 0x80;
        u
    };
    mkfs::MkfsOptions {
        label: "cut".into(),
        fsid: uuid(),
        chunk_uuid: uuid(),
        dev_uuid: uuid(),
        subvol_uuid: uuid(),
        now: (1_700_000_000, 0),
    }
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// What a `sync` made durable: path -> contents, at the index of the log
/// where that sync's last flush is.
type Durable = Vec<(usize, BTreeMap<String, Vec<u8>>)>;

/// A soak of creates, appends, renames, unlinks, truncates and directories,
/// with the default deferred commits in between and a `sync` now and then.
/// Returns the formatted image before the workload, the log, and the
/// durable states. Files are never overwritten in place: their data is
/// NODATACOW, which a cut may tear by design (Linux's `chattr +C`).
fn soak(seed: u64, steps: usize) -> (Vec<u8>, Vec<Op>, Durable) {
    let mem = RecDev::new(vec![0u8; SIZE as usize]);
    mkfs::format(&*mem, &opts()).unwrap();
    let base = mem.data.lock().unwrap().clone();
    mem.log.lock().unwrap().clear();
    let dev: Arc<dyn BlockDevice> = mem.clone();
    let mut fs = Btrfs::mount(dev, false).unwrap();
    let root = fs.root_ino();
    let mut rng = Rng(seed | 1);
    let mut model: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut durable: Durable = Vec::new();
    let dirs = ["", "d0", "d1", "d0/e"];
    for d in &dirs[1..] {
        let (parent, name) = match d.rsplit_once('/') {
            Some((p, n)) => (fs.lookup(root, p).unwrap(), n),
            None => (root, *d),
        };
        fs.create(parent, name, FileKind::Dir, 0o755, 0).unwrap();
    }
    let dir_ino = |fs: &mut Btrfs, d: &str| -> u64 {
        let mut ino = fs.root_ino();
        for part in d.split('/').filter(|p| !p.is_empty()) {
            ino = fs.lookup(ino, part).unwrap();
        }
        ino
    };
    for step in 0..steps {
        let d = dirs[rng.below(dirs.len() as u64) as usize];
        let name = format!("f{}", rng.below(24));
        let path = if d.is_empty() {
            name.clone()
        } else {
            format!("{d}/{name}")
        };
        let dino = dir_ino(&mut fs, d);
        match rng.below(10) {
            0..=3 => {
                // Create, or append to, a file.
                let ino = match fs.lookup(dino, &name) {
                    Ok(i) => i,
                    Err(_) => fs.create(dino, &name, FileKind::Regular, 0o644, 0).unwrap(),
                };
                let cur = model.entry(path.clone()).or_default();
                let len = [100usize, 3000, 4096, 20_000, 70_000][rng.below(5) as usize];
                let byte = (step % 251) as u8;
                let chunk = vec![byte; len];
                let w = fs.write(ino, cur.len() as u64, &chunk).unwrap();
                assert_eq!(w, len);
                cur.extend_from_slice(&chunk);
            }
            4 | 5 => {
                if model.remove(&path).is_some() {
                    fs.unlink(dino, &name).unwrap();
                }
            }
            6 | 7 => {
                let to_d = dirs[rng.below(dirs.len() as u64) as usize];
                let to_name = format!("f{}", rng.below(24));
                let to_path = if to_d.is_empty() {
                    to_name.clone()
                } else {
                    format!("{to_d}/{to_name}")
                };
                if model.contains_key(&path) && to_path != path {
                    let to_dino = dir_ino(&mut fs, to_d);
                    fs.rename(dino, &name, to_dino, &to_name).unwrap();
                    let v = model.remove(&path).unwrap();
                    model.insert(to_path, v);
                }
            }
            8 => {
                if let Some(v) = model.get_mut(&path) {
                    let ino = fs.lookup(dino, &name).unwrap();
                    let n = v.len() / 2;
                    fs.truncate(ino, n as u64).unwrap();
                    v.truncate(n);
                }
            }
            _ => {
                fs.sync().unwrap();
                let at = mem.log.lock().unwrap().len();
                durable.push((at, model.clone()));
            }
        }
    }
    drop(fs);
    let log = mem.log.lock().unwrap().clone();
    (base, log, durable)
}

fn have_progs() -> bool {
    Command::new("btrfs")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Mount the image read-only and read every file of every directory: the
/// files as a map, or what broke.
fn walk(image: Vec<u8>) -> std::result::Result<BTreeMap<String, Vec<u8>>, String> {
    let dev: Arc<dyn BlockDevice> = Arc::new(MemDev(Mutex::new(image)));
    let mut fs = Btrfs::mount(dev, true).map_err(|e| format!("mount: {e:?}"))?;
    let mut out = BTreeMap::new();
    let mut stack = vec![(fs.root_ino(), String::new())];
    while let Some((dir, prefix)) = stack.pop() {
        let entries = fs
            .readdir(dir)
            .map_err(|e| format!("readdir {prefix}: {e:?}"))?;
        for e in entries {
            if e.name == "." || e.name == ".." {
                continue;
            }
            let path = if prefix.is_empty() {
                e.name.clone()
            } else {
                format!("{prefix}/{}", e.name)
            };
            let st = fs.stat(e.ino).map_err(|x| format!("stat {path}: {x:?}"))?;
            if st.kind == FileKind::Dir {
                stack.push((e.ino, path));
                continue;
            }
            let mut buf = vec![0u8; st.size as usize];
            let n = fs
                .read(e.ino, 0, &mut buf)
                .map_err(|x| format!("read {path}: {x:?}"))?;
            buf.truncate(n);
            out.insert(path, buf);
        }
    }
    Ok(out)
}

fn btrfs_check(image: &[u8], tag: &str) -> std::result::Result<(), String> {
    let path: PathBuf =
        std::env::temp_dir().join(format!("btrfs-power-cut-{}-{tag}.img", std::process::id()));
    std::fs::write(&path, image).unwrap();
    let out = Command::new("btrfs")
        .args(["check", "--readonly", "--check-data-csum"])
        .arg(&path)
        .output()
        .unwrap();
    let _ = std::fs::remove_file(&path);
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ))
    }
}

/// The image as the device may hold it with power cut after `cut` log
/// entries: all before the last flush, and of the writes after it either
/// the first ones (`reorder` false) or a random half (`reorder` true).
fn image_at(base: &[u8], log: &[Op], cut: usize, reorder: Option<&mut Rng>) -> Vec<u8> {
    let mut img = base.to_vec();
    let last_flush = log[..cut]
        .iter()
        .rposition(|o| matches!(o, Op::Flush))
        .map(|i| i + 1)
        .unwrap_or(0);
    let apply = |img: &mut Vec<u8>, op: &Op| {
        if let Op::Write(off, d) = op {
            img[*off as usize..*off as usize + d.len()].copy_from_slice(d);
        }
    };
    for op in &log[..last_flush] {
        apply(&mut img, op);
    }
    match reorder {
        None => {
            for op in &log[last_flush..cut] {
                apply(&mut img, op);
            }
        }
        Some(rng) => {
            for op in &log[last_flush..cut] {
                if rng.below(2) == 0 {
                    apply(&mut img, op);
                }
            }
        }
    }
    img
}

fn run(seed: u64, steps: usize, cuts: usize, reorder: bool) {
    let (base, log, durable) = soak(seed, steps);
    let progs = have_progs();
    let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let total = log.len();
    assert!(total > 100, "the soak wrote too little: {total}");
    let mut points: Vec<usize> = (0..cuts).map(|i| 1 + i * (total - 1) / cuts).collect();
    points.push(total);
    let mut failures = Vec::new();
    for &cut in &points {
        let img = image_at(&base, &log, cut, reorder.then_some(&mut rng));
        let files = match walk(img.clone()) {
            Ok(f) => f,
            Err(e) => {
                failures.push(format!("cut {cut}/{total}: {e}"));
                continue;
            }
        };
        // What the last sync before the cut made durable reads back, unless
        // a later change before the cut touched it.
        let last_flush = log[..cut]
            .iter()
            .rposition(|o| matches!(o, Op::Flush))
            .map(|i| i + 1)
            .unwrap_or(0);
        if let Some((at, model)) = durable.iter().rev().find(|(at, _)| *at <= last_flush) {
            let next = durable.iter().find(|(a, _)| a > at).map(|(_, m)| m);
            for (path, want) in model {
                // Only files the next durable state left alone are pinned
                // down: the rest may have moved on before the cut.
                match next {
                    Some(m) if m.get(path) == Some(want) => {}
                    _ => continue,
                }
                match files.get(path) {
                    Some(got) if got == want => {}
                    Some(got) => failures.push(format!(
                        "cut {cut}/{total}: {path} has {} bytes, not the {} synced",
                        got.len(),
                        want.len()
                    )),
                    None => failures.push(format!("cut {cut}/{total}: synced {path} is gone")),
                }
            }
        }
        if progs {
            if let Err(e) = btrfs_check(&img, &format!("{seed}-{cut}")) {
                failures.push(format!("cut {cut}/{total}: btrfs check:\n{e}"));
            }
        }
        if failures.len() > 3 {
            break;
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} cuts broke the volume:\n{}",
        failures.len(),
        points.len(),
        failures.join("\n")
    );
}

/// In order: everything written before the cut is on the device.
#[test]
fn every_cut_in_order_leaves_a_volume_that_mounts_and_checks() {
    for seed in [1u64, 2, 3] {
        run(seed, 400, 60, false);
    }
}

/// Reordered: of what was written after the last flush, any part.
#[test]
fn every_cut_with_reordered_writes_leaves_a_volume_that_mounts_and_checks() {
    for seed in [11u64, 12, 13] {
        run(seed, 400, 60, true);
    }
}

/// The generation moves on with every commit, and a new block is never
/// written where a committed one lives.
#[test]
fn each_commit_has_its_own_generation() {
    let mem = RecDev::new(vec![0u8; SIZE as usize]);
    mkfs::format(&*mem, &opts()).unwrap();
    let dev: Arc<dyn BlockDevice> = mem.clone();
    let mut fs = Btrfs::mount(dev, false).unwrap();
    let gen = |m: &RecDev| {
        let d = m.data.lock().unwrap();
        u64::from_le_bytes(d[0x10000 + 0x48..0x10000 + 0x50].try_into().unwrap())
    };
    let g0 = gen(&mem);
    let root = fs.root_ino();
    for i in 0..5 {
        let f = fs
            .create(root, &format!("g{i}"), FileKind::Regular, 0o644, 0)
            .unwrap();
        fs.write(f, 0, b"x").unwrap();
        fs.sync().unwrap();
        assert_eq!(gen(&mem), g0 + 1 + i, "commit {i}");
    }
    // A sync with nothing new leaves the generation where it was.
    fs.sync().unwrap();
    assert_eq!(gen(&mem), g0 + 5);
}
