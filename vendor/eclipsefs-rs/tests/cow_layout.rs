#![cfg(feature = "std")]
//! What copy on write does to a file's layout. Every write goes to new
//! blocks, so random small writes leave the old blocks in between each of
//! them: a file rewritten at random 4 KiB at a time ended in as many
//! extents as writes (generic/301 wants fewer than two thirds of the
//! file's blocks after rewriting a reflinked copy). Kept writes that come
//! in a batch with short gaps between them are joined with what the file
//! holds there, as XFS's CoW extent size hint or btrfs's autodefrag would.

mod common;

use common::*;
use eclipsefs::cowfmt::FL_NOCOW;
use eclipsefs::{EclipseFS, FileKind};

const BLOCKS: u64 = 2048;

/// Physically contiguous runs of `ino`, as `filefrag` counts them.
fn extents(fs: &mut EclipseFS, ino: u64) -> usize {
    let maps = fs.fiemap(ino, 0, BLOCKS * 4096).unwrap();
    let mut n = 0;
    let mut next: Option<(u64, u64)> = None;
    for m in maps {
        if next != Some((m.logical, m.physical)) {
            n += 1;
        }
        next = Some((m.logical + m.length, m.physical + m.length));
    }
    n
}

/// A file of [`BLOCKS`] blocks, its reflinked copy, and every other block
/// of the copy rewritten in one batch of kept writes.
fn rewrite_every_other_block(flags: u32) -> (EclipseFS, u64, Vec<u8>) {
    let (_disk, mut fs) = fresh(64 * MIB);
    let root = fs.root_ino();
    let a = fs.create(root, "a", FileKind::Regular, 0o644, 0).unwrap();
    let b = fs.create(root, "b", FileKind::Regular, 0o644, 0).unwrap();
    if flags != 0 {
        fs.set_flags(a, flags).unwrap();
        fs.set_flags(b, flags).unwrap();
    }
    let old: Vec<u8> = (0..BLOCKS * 4096).map(|i| (i / 4096) as u8).collect();
    let mut done = 0;
    while done < old.len() {
        done += fs.write(a, done as u64, &old[done..]).unwrap();
    }
    fs.sync().unwrap();
    if flags == 0 {
        fs.clone_range(a, 0, b, 0, BLOCKS * 4096).unwrap();
    } else {
        let mut done = 0;
        while done < old.len() {
            done += fs.write(b, done as u64, &old[done..]).unwrap();
        }
    }
    fs.sync().unwrap();
    let new = vec![0x63u8; 4096];
    let runs: Vec<(u64, &[u8])> = (0..BLOCKS / 2).map(|i| (i * 2 * 4096, &new[..])).collect();
    // A batch the size the kernel flushes at most (1 MiB of kept bytes).
    for chunk in runs.chunks(256) {
        fs.write_many(b, chunk, None).unwrap();
    }
    fs.sync().unwrap();
    let mut want = old;
    for i in 0..BLOCKS / 2 {
        let at = (i * 2 * 4096) as usize;
        want[at..at + 4096].fill(0x63);
    }
    (fs, b, want)
}

#[test]
fn random_rewrites_of_a_reflinked_file_do_not_shred_it() {
    let (mut fs, b, want) = rewrite_every_other_block(0);
    let n = extents(&mut fs, b);
    assert!(
        n < (BLOCKS * 2 / 3) as usize,
        "{} extents of {} blocks",
        n,
        BLOCKS
    );
    let mut got = vec![0u8; want.len()];
    assert_eq!(fs.read(b, 0, &mut got).unwrap(), want.len());
    assert!(got == want, "a joined gap changed the file's bytes");
    fs.check().unwrap();
}

#[test]
fn a_no_cow_file_is_rewritten_where_it_is() {
    let (mut fs, b, want) = rewrite_every_other_block(FL_NOCOW);
    // As it was written: in place, a few large runs.
    let n = extents(&mut fs, b);
    assert!(n <= 4, "{} extents", n);
    let mut got = vec![0u8; want.len()];
    assert_eq!(fs.read(b, 0, &mut got).unwrap(), want.len());
    assert!(got == want);
    fs.check().unwrap();
}
