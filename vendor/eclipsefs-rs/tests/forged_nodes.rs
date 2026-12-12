#![cfg(feature = "std")]
//! Random forgeries inside tree nodes (CRC resealed). Every mount,
//! walk, write and fsck must answer an error, never panic.

mod common;

use std::collections::BTreeMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Mutex};

use common::*;
use eclipsefs::crc::crc32c;
use eclipsefs::device::BlockDevice;
use eclipsefs::{EclipseFS, FileKind};

static WHERE: Mutex<Option<String>> = Mutex::new(None);

fn build() -> Vec<u8> {
    let (disk, mut fs) = fresh(48 * MIB);
    let root = fs.root_ino();
    let d = fs.create(root, "dir", FileKind::Dir, 0o755, 0).unwrap();
    for i in 0..300 {
        let f = fs
            .create(
                d,
                &format!("entry-with-a-long-name-{i}"),
                FileKind::Regular,
                0o644,
                0,
            )
            .unwrap();
        if i % 7 == 0 {
            write_all(&mut fs, f, 0, &pattern(100 + i * 37, i));
        }
        if i % 11 == 0 {
            fs.set_xattr(f, "user.k", &vec![i as u8; 40], 0).unwrap();
        }
    }
    let big = fs.create(root, "big", FileKind::Regular, 0o644, 0).unwrap();
    write_all(&mut fs, big, 0, &pattern(300_000, 3));
    write_all(&mut fs, big, 5_000_000, &pattern(10_000, 4));
    for k in 0..40u64 {
        write_all(&mut fs, big, k * 8192 + 100, b"xyz");
    }
    fs.symlink(root, "ln", b"dir/entry-with-a-long-name-1")
        .unwrap();
    fs.sync().unwrap();
    drop(fs);
    disk.bytes()
}

fn walk(fs: &mut EclipseFS) {
    let mut stack = vec![fs.root_ino()];
    let mut seen = 0;
    while let Some(dir) = stack.pop() {
        let Ok(list) = fs.readdir(dir) else { continue };
        for e in list {
            seen += 1;
            if seen > 5000 {
                return;
            }
            let _ = fs.lookup(dir, &e.name);
            let _ = fs.stat(e.ino);
            let _ = fs.list_xattrs(e.ino);
            let _ = fs.get_xattr(e.ino, "user.k");
            match e.kind {
                FileKind::Dir => stack.push(e.ino),
                FileKind::Symlink => {
                    let _ = fs.read_link(e.ino);
                }
                _ => {
                    let mut buf = vec![0u8; 64 * 1024];
                    let _ = fs.read(e.ino, 0, &mut buf);
                    let _ = fs.read(e.ino, 5_000_000, &mut buf);
                    let _ = fs.fiemap(e.ino, 0, u64::MAX);
                    let _ = fs.seek_hole(e.ino, 0);
                    let _ = fs.write(e.ino, 4000, b"hello");
                    let _ = fs.truncate(e.ino, 1);
                }
            }
        }
    }
}

/// A quick pass for every test run (`FORGED_ITERS` sets how many).
#[test]
fn forged_nodes_never_panic() {
    let iters = std::env::var("FORGED_ITERS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(100);
    forged_nodes(iters);
}

/// The long pass, by hand: `cargo test --release --test forged_nodes -- --ignored`.
#[test]
#[ignore]
fn forged_nodes_never_panic_long() {
    forged_nodes(5000);
}

fn forged_nodes(iters: u64) {
    let image = build();
    let nodes: Vec<usize> = image
        .chunks(BLOCK)
        .enumerate()
        .filter(|(_, b)| &b[0..4] == b"EFSN")
        .map(|(i, _)| i)
        .collect();
    std::panic::set_hook(Box::new(|info| {
        let loc = info
            .location()
            .map(|l| format!("{}:{}", l.file(), l.line()))
            .unwrap_or_default();
        let msg = info
            .payload()
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| info.payload().downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap_or_default();
        *WHERE.lock().unwrap() = Some(format!("{loc}: {msg}"));
    }));
    let mut rng = Lcg(0x5eed);
    let mut panics: BTreeMap<String, (u64, usize, Vec<(usize, u8)>)> = BTreeMap::new();
    let mut hangs = 0;
    for it in 0..iters {
        if hangs >= 2 {
            break;
        }
        let mut img = image.clone();
        let blk = nodes[rng.below(nodes.len() as u64) as usize];
        let base = blk * BLOCK;
        let mut edits = Vec::new();
        for _ in 0..1 + rng.below(3) {
            // Mostly the header and the first items (offsets, lengths, keys).
            let off = if rng.below(2) == 0 {
                8 + rng.below(120)
            } else {
                8 + rng.below(BLOCK as u64 - 8)
            } as usize;
            let val = match rng.below(4) {
                0 => 0xFF,
                1 => 0,
                2 => img[base + off] ^ (1 << rng.below(8)),
                _ => rng.below(256) as u8,
            };
            img[base + off] = val;
            edits.push((off, val));
        }
        let c = crc32c(&img[base + 8..base + BLOCK]);
        img[base + 4..base + 8].copy_from_slice(&c.to_le_bytes());
        let disk = MemDisk::from_bytes(img);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let r = catch_unwind(AssertUnwindSafe(|| {
                for ro in [true, false] {
                    let d: Arc<dyn BlockDevice> = disk.clone();
                    if let Ok(mut fs) = EclipseFS::mount(d, ro) {
                        fs.set_clock(clock);
                        walk(&mut fs);
                        if !ro {
                            let root = fs.root_ino();
                            if let Ok(f) = fs.create(root, "new", FileKind::Regular, 0o644, 0) {
                                let _ = fs.write(f, 0, &pattern(20_000, 9));
                            }
                            let _ = fs.unlink(root, "big");
                            let _ = fs.sync();
                            let _ = fs.check();
                        }
                    }
                }
            }));
            let _ = tx.send(r.is_err());
        });
        let r: Result<(), ()> = match rx.recv_timeout(std::time::Duration::from_secs(20)) {
            Ok(false) => Ok(()),
            Ok(true) => Err(()),
            Err(_) => {
                *WHERE.lock().unwrap() = Some(format!("HANG (>20 s) iter {it}"));
                hangs += 1;
                Err(())
            }
        };
        if r.is_err() {
            let w = WHERE.lock().unwrap().take().unwrap_or_default();
            panics.entry(w).or_insert((it, blk, edits));
        }
    }
    let _ = std::panic::take_hook();
    for (w, (it, blk, e)) in &panics {
        eprintln!("PANIC {w}\n   iter {it} block {blk} edits {e:?}");
    }
    assert!(panics.is_empty(), "{} distinct panics", panics.len());
}

/// Replace `from` with `to` inside tree nodes, resealing their CRC.
fn forge(disk: &MemDisk, from: &[u8], to: &[u8]) -> usize {
    let bytes = disk.bytes();
    let mut n = 0;
    for (i, b) in bytes.chunks(BLOCK).enumerate() {
        if &b[0..4] != b"EFSN" {
            continue;
        }
        let mut blk = b.to_vec();
        let mut hit = false;
        for at in 8..=BLOCK - from.len() {
            if &blk[at..at + from.len()] == from {
                blk[at..at + from.len()].copy_from_slice(to);
                hit = true;
                n += 1;
            }
        }
        if hit {
            let c = crc32c(&blk[8..]);
            blk[4..8].copy_from_slice(&c.to_le_bytes());
            disk.write_at((i * BLOCK) as u64, &blk).unwrap();
        }
    }
    n
}

/// An extent item whose length is past what `FileExtent::decode` accepts:
/// reads refuse it, but unlink (`purge` -> `extent_of` -> `decref_data`)
/// takes the length as is and walks it block by block (here 1.7e14
/// blocks: the mount's lock is never released).
#[test]
fn unlink_of_forged_extent_length_returns() {
    let (disk, mut fs) = fresh(32 * MIB);
    let root = fs.root_ino();
    let f = fs
        .create(root, "victim", FileKind::Regular, 0o644, 0)
        .unwrap();
    write_all(&mut fs, f, 0, &vec![7u8; 4096]);
    fs.sync().unwrap();
    let pblk = fs.fiemap(f, 0, 4096).unwrap()[0].physical / 4096;
    drop(fs);
    let mut from = vec![1u8, 0, 0, 0, 0, 0, 0, 0];
    from.extend_from_slice(&pblk.to_le_bytes());
    from.extend_from_slice(&1u64.to_le_bytes());
    let mut to = from.clone();
    to[16..24].copy_from_slice(&0x0000_9900_0000_0001u64.to_le_bytes());
    assert_eq!(forge(&disk, &from, &to), 1);
    let (tx, rx) = std::sync::mpsc::channel();
    let d = disk.clone();
    std::thread::spawn(move || {
        let mut fs = EclipseFS::mount(d, false).unwrap();
        let root = fs.root_ino();
        let r = fs.unlink(root, "victim");
        let _ = tx.send(format!("{r:?}"));
    });
    match rx.recv_timeout(std::time::Duration::from_secs(30)) {
        Ok(r) => eprintln!("unlink answered {r}"),
        Err(_) => panic!("unlink still running after 30 s"),
    }
}

/// Replays one case the fuzzer printed: `RB=<block> RE=<off:val,...>`.
#[test]
#[ignore]
fn forged_nodes_replay_one() {
    let mut img = build();
    let blk: usize = std::env::var("RB").unwrap().parse().unwrap();
    let edits: Vec<(usize, u8)> = std::env::var("RE")
        .unwrap()
        .split(',')
        .map(|p| {
            let (a, b) = p.split_once(':').unwrap();
            (a.parse().unwrap(), b.parse().unwrap())
        })
        .collect();
    let base = blk * BLOCK;
    for (o, v) in edits {
        img[base + o] = v;
    }
    let c = crc32c(&img[base + 8..base + BLOCK]);
    img[base + 4..base + 8].copy_from_slice(&c.to_le_bytes());
    let disk = MemDisk::from_bytes(img);
    for ro in [true, false] {
        eprintln!("mount ro={ro}");
        let d: Arc<dyn BlockDevice> = disk.clone();
        if let Ok(mut fs) = EclipseFS::mount(d, ro) {
            fs.set_clock(clock);
            eprintln!("walk");
            walk(&mut fs);
            if !ro {
                let root = fs.root_ino();
                eprintln!("create");
                if let Ok(f) = fs.create(root, "new", FileKind::Regular, 0o644, 0) {
                    let _ = fs.write(f, 0, &pattern(20_000, 9));
                }
                eprintln!("unlink");
                let _ = fs.unlink(root, "big");
                eprintln!("sync");
                let _ = fs.sync();
                eprintln!("check");
                let _ = fs.check();
            }
        }
    }
}
