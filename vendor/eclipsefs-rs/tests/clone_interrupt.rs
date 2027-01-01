#![cfg(feature = "std")]
//! A reflink of many extents is one call that can run for minutes; a
//! caller being killed stops it between batches (`EINTR`), as btrfs's
//! clone checks `fatal_signal_pending` (generic/297 kills `xfs_io reflink`
//! with SIGINT and expects it gone within seconds). What was shared before
//! the stop stays shared, and the filesystem stays whole.

mod common;

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use common::*;
use eclipsefs::{Error, FileKind};

static KILLED: AtomicBool = AtomicBool::new(false);
static ASKED: AtomicU32 = AtomicU32::new(0);

fn killed() -> bool {
    ASKED.fetch_add(1, Ordering::SeqCst);
    KILLED.load(Ordering::SeqCst)
}

#[test]
fn a_reflink_stops_for_a_kill_and_keeps_what_it_shared() {
    let (_disk, mut fs) = fresh(256 * MIB);
    fs.set_interrupt(killed);
    let root = fs.root_ino();
    let src = fs.create(root, "src", FileKind::Regular, 0o644, 0).unwrap();
    // Every other block written: 4096 extents of one block, four batches.
    const EXTENTS: u64 = 4096;
    for i in 0..EXTENTS {
        fs.write(src, i * 2 * 4096, &[(i % 251) as u8 + 1; 4096])
            .unwrap();
    }
    fs.sync().unwrap();
    let len = fs.stat(src).unwrap().size;

    // Not killed: the whole range, and the interrupt was asked.
    let whole = fs
        .create(root, "whole", FileKind::Regular, 0o644, 0)
        .unwrap();
    assert_eq!(fs.clone_range(src, 0, whole, 0, len).unwrap(), len);
    assert!(ASKED.load(Ordering::SeqCst) > 0);
    assert_eq!(fs.stat(whole).unwrap().size, len);

    // Killed: stopped after the first batch.
    KILLED.store(true, Ordering::SeqCst);
    let part = fs
        .create(root, "part", FileKind::Regular, 0o644, 0)
        .unwrap();
    assert!(matches!(
        fs.clone_range(src, 0, part, 0, len),
        Err(Error::Interrupted)
    ));
    KILLED.store(false, Ordering::SeqCst);
    let size = fs.stat(part).unwrap().size;
    assert!(size > 0 && size < len, "size {} of {}", size, len);
    // What it holds is the source's, up to where it stopped.
    let mut a = vec![0u8; size as usize];
    let mut b = vec![0u8; size as usize];
    fs.read(src, 0, &mut a).unwrap();
    fs.read(part, 0, &mut b).unwrap();
    assert!(a == b);
    fs.sync().unwrap();
    fs.check().unwrap();
}
