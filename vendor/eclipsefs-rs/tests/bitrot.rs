#![cfg(feature = "std")]
//! A disk that rots: bits flipped at random anywhere on a populated image,
//! as a failing medium or a bad cable leaves it (no checksum put right, so
//! unlike `corruption.rs` this is damage the format is meant to catch).
//! Whatever the mount, the walk and the reads then do, a file that reads
//! back must read back as it was written: damage comes out as an error or
//! a missing file, never as other bytes. And a scrub of an image whose
//! file data changed says so.

mod common;

use std::collections::BTreeMap;
use std::panic::{catch_unwind, AssertUnwindSafe};

use common::*;
use eclipsefs::{mkfs, EclipseFS, FileKind};

/// A committed image with files of several sizes in two directories, and
/// what each path holds.
fn populated() -> (Vec<u8>, BTreeMap<String, Vec<u8>>) {
    let disk = MemDisk::new(16 * MIB);
    mkfs::format(&*disk, &opts()).unwrap();
    let mut fs = EclipseFS::mount(disk.clone(), false).unwrap();
    fs.set_clock(clock);
    let root = fs.root_ino();
    let mut want = BTreeMap::new();
    for (d, dir) in ["a", "b"].iter().enumerate() {
        let dino = fs.create(root, dir, FileKind::Dir, 0o755, 0).unwrap();
        for i in 0..12 {
            let name = format!("f{i}");
            let f = fs.create(dino, &name, FileKind::Regular, 0o644, 0).unwrap();
            let len = [0, 1, 100, 4096, 5000, 40_000, 200_000][(i + d) % 7];
            let data = pattern(len, i * 7 + d);
            write_all(&mut fs, f, 0, &data);
            want.insert(format!("{dir}/{name}"), data);
        }
    }
    fs.sync().unwrap();
    drop(fs);
    (disk.bytes(), want)
}

/// Read every file of `want` that the damaged image still shows; each one
/// that reads must be whole and right. Returns how many read back.
fn reads_are_right_or_fail(
    fs: &mut EclipseFS,
    want: &BTreeMap<String, Vec<u8>>,
    what: &str,
) -> usize {
    let root = fs.root_ino();
    let mut good = 0;
    for (path, data) in want {
        let (dir, name) = path.split_once('/').unwrap();
        let Ok(d) = fs.lookup(root, dir) else {
            continue;
        };
        let Ok(f) = fs.lookup(d, name) else { continue };
        let Ok(st) = fs.stat(f) else { continue };
        let mut buf = vec![0u8; st.size as usize];
        let mut done = 0;
        let mut failed = false;
        while done < buf.len() {
            match fs.read(f, done as u64, &mut buf[done..]) {
                Ok(0) => break,
                Ok(n) => done += n,
                Err(_) => {
                    failed = true;
                    break;
                }
            }
        }
        if failed {
            continue;
        }
        buf.truncate(done);
        assert!(
            &buf == data,
            "{what}: {path} read back {} bytes that differ from the {} written",
            buf.len(),
            data.len()
        );
        good += 1;
    }
    good
}

fn flip(
    image: &mut [u8],
    rng: &mut Lcg,
    flips: usize,
    within: Option<(usize, usize)>,
) -> Vec<usize> {
    let (lo, hi) = within.unwrap_or((0, image.len()));
    let mut at = Vec::new();
    for _ in 0..flips {
        let byte = lo + rng.below((hi - lo) as u64) as usize;
        image[byte] ^= 1 << rng.below(8);
        at.push(byte);
    }
    at
}

/// Bits flipped anywhere: metadata, data, free space, the superblock.
#[test]
fn rotten_bits_anywhere_never_come_back_as_other_data() {
    let (image, want) = populated();
    let mut rng = Lcg(0xb17);
    let mut mounted = 0;
    let rounds = std::env::var("BITROT_SOAK")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(300);
    for round in 0..rounds {
        let mut img = image.clone();
        let flips = 1 + rng.below(16) as usize;
        flip(&mut img, &mut rng, flips, None);
        let what = format!("round {round} ({flips} flips)");
        let r = catch_unwind(AssertUnwindSafe(|| {
            let disk = MemDisk::from_bytes(img);
            let fs_disk = disk.clone();
            let Ok(mut fs) = EclipseFS::mount(disk, false) else {
                return;
            };
            mounted += 1;
            fs.set_clock(clock);
            reads_are_right_or_fail(&mut fs, &want, &what);
            // Working on over the damage, a commit and another mount must
            // not turn it into wrong data either.
            let root = fs.root_ino();
            if let Ok(f) = fs.create(root, "new", FileKind::Regular, 0o644, 0) {
                let _ = fs.write(f, 0, &pattern(30_000, 5));
            }
            if fs.sync().is_ok() {
                let disk = fs_disk.clone();
                drop(fs);
                if let Ok(mut again) = EclipseFS::mount(disk, false) {
                    again.set_clock(clock);
                    reads_are_right_or_fail(&mut again, &want, &format!("{what}, remounted"));
                }
            }
        }));
        assert!(r.is_ok(), "{what}: the driver panicked");
    }
    assert!(
        mounted > 100,
        "only {mounted} of 300 damaged images mounted"
    );
}

/// Bits flipped in the blocks that hold file data only: every such change
/// is caught by the data checksums, on read and by a scrub.
#[test]
fn rotten_file_data_is_caught_by_reads_and_by_scrub() {
    let (image, want) = populated();
    // The blocks that differ from a copy written with other bytes are the
    // data blocks: find them by writing the same files with other content.
    let data_blocks = blocks_holding_data(&image, &want);
    assert!(
        data_blocks.len() > 50,
        "found {} data blocks",
        data_blocks.len()
    );
    let mut rng = Lcg(0xda7a);
    for round in 0..150 {
        let mut img = image.clone();
        let b = data_blocks[rng.below(data_blocks.len() as u64) as usize];
        let at = flip(&mut img, &mut rng, 1, Some((b * BLOCK, (b + 1) * BLOCK)));
        let what = format!("round {round} (block {b}, byte {})", at[0]);
        let disk = MemDisk::from_bytes(img);
        let mut fs = EclipseFS::mount(disk, false).unwrap();
        fs.set_clock(clock);
        let good = reads_are_right_or_fail(&mut fs, &want, &what);
        assert!(
            good < want.len(),
            "{what}: every file read back whole over a flipped data bit"
        );
        let r = fs.scrub().unwrap();
        assert!(!r.is_clean(), "{what}: the scrub found nothing: {r:?}");
    }
}

/// Block numbers where the files' bytes are kept: the blocks whose
/// content is a whole 4 KiB run of some file at a block offset of it.
fn blocks_holding_data(image: &[u8], want: &BTreeMap<String, Vec<u8>>) -> Vec<usize> {
    let mut runs = std::collections::HashSet::new();
    for data in want.values() {
        for c in data.chunks_exact(BLOCK) {
            runs.insert(c.to_vec());
        }
    }
    image
        .chunks_exact(BLOCK)
        .enumerate()
        .filter(|(_, b)| runs.contains(*b))
        .map(|(i, _)| i)
        .collect()
}
