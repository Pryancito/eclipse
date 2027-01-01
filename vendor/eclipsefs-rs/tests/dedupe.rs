#![cfg(feature = "std")]
//! `FIDEDUPERANGE` as btrfs does it: the destination's bytes do not change,
//! so neither do its times, and a range whose last block is partial counts
//! as deduplicated when its bytes match.

mod common;

use std::sync::atomic::{AtomicU64, Ordering};

use common::*;
use eclipsefs::{EclipseFS, FileKind};

static NOW: AtomicU64 = AtomicU64::new(1_700_000_000);

fn ticking() -> (u64, u32) {
    (NOW.load(Ordering::SeqCst), 0)
}

fn file(fs: &mut EclipseFS, name: &str, data: &[u8]) -> u64 {
    let root = fs.root_ino();
    let f = fs.create(root, name, FileKind::Regular, 0o644, 0).unwrap();
    write_all(fs, f, 0, data);
    f
}

/// Blocks of `ino` shared with another file, by `fiemap`.
fn shared_bytes(fs: &mut EclipseFS, ino: u64) -> u64 {
    fs.fiemap(ino, 0, u64::MAX)
        .unwrap()
        .iter()
        .filter(|m| m.flags & 0x2000 != 0)
        .map(|m| m.length)
        .sum()
}

#[test]
fn a_dedupe_leaves_the_destinations_times_alone() {
    let (_disk, mut fs) = fresh(32 * MIB);
    fs.set_clock(ticking);
    let data = pattern(4 * BLOCK, 3);
    let s = file(&mut fs, "s", &data);
    let d = file(&mut fs, "d", &data);
    let before = fs.stat(d).unwrap();
    NOW.fetch_add(10, Ordering::SeqCst);
    assert_eq!(
        fs.dedupe_range(s, 0, d, 0, data.len() as u64).unwrap(),
        data.len() as u64
    );
    let after = fs.stat(d).unwrap();
    assert_eq!(after.mtime, before.mtime, "mtime moved");
    assert_eq!(after.ctime, before.ctime, "ctime moved");
    assert_eq!(shared_bytes(&mut fs, d), data.len() as u64);
    // A clone still stamps them.
    fs.clone_range(s, 0, d, 0, data.len() as u64).unwrap();
    assert_ne!(fs.stat(d).unwrap().mtime, before.mtime);
}

#[test]
fn a_partial_last_block_inside_the_destination_dedupes_the_whole_blocks() {
    let (_disk, mut fs) = fresh(32 * MIB);
    // The source ends part way through a block; the destination goes on.
    let tail = 131_172;
    let mut big = vec![0x6bu8; 524_388];
    big.extend(vec![0xae; 256 << 10]);
    let d = file(&mut fs, "foo", &big);
    let s = file(&mut fs, "bar", &vec![0x6b; tail]);
    let n = fs.dedupe_range(s, 0, d, 64 << 10, tail as u64).unwrap();
    assert_eq!(n, tail as u64, "the matching range did not count");
    assert_eq!(read_all(&mut fs, d), big, "the destination changed");
    assert_eq!(shared_bytes(&mut fs, d), (tail - tail % BLOCK) as u64);
    // Less than a block, matching: counted, nothing shared.
    let small = file(&mut fs, "baz", &[0xae; 100]);
    assert_eq!(fs.dedupe_range(small, 0, d, 640 << 10, 100).unwrap(), 100);
    assert_eq!(read_all(&mut fs, d), big);
    fs.check().unwrap();
}
