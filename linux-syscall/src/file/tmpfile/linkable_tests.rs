//! [`Linkable`]: what keeping the unnamed files costs as more stay open,
//! and that the entries of closed ones still go.

use super::Linkable;
use alloc::sync::Arc;
use alloc::vec::Vec;
use rcore_fs::vfs::{FileSystem, FileType, INode};
use rcore_fs_ramfs::RamFS;

/// `n` files of one ramfs, as `O_TMPFILE` would keep them.
fn files(n: usize) -> Vec<Arc<dyn INode>> {
    let root = RamFS::new().root_inode();
    (0..n)
        .map(|i| {
            root.create(&alloc::format!("f{i}"), FileType::File, 0o644)
                .unwrap()
        })
        .collect()
}

#[test]
fn keeping_many_open_files_looks_at_each_a_few_times() {
    let open = files(5000);
    let mut linkable = Linkable::new();
    for (i, f) in open.iter().enumerate() {
        linkable.insert((1, i), Arc::downgrade(f));
    }
    // A sweep at every open looked at 12.5 million entries here.
    assert!(
        linkable.swept < 3 * open.len(),
        "{} entries looked at for {} files",
        linkable.swept,
        open.len()
    );
    assert_eq!(linkable.files.len(), open.len());
}

#[test]
fn the_files_closed_without_a_name_are_dropped() {
    let mut linkable = Linkable::new();
    for i in 0..10_000 {
        let f = files(1).pop().unwrap();
        linkable.insert((1, i), Arc::downgrade(&f));
    }
    assert!(linkable.files.len() <= 2 * super::FIRST_SWEEP);
}

#[test]
fn a_file_is_taken_once() {
    let open = files(1);
    let mut linkable = Linkable::new();
    linkable.insert((7, 3), Arc::downgrade(&open[0]));
    assert!(linkable.take(&(7, 3)));
    assert!(!linkable.take(&(7, 3)));
    assert!(!linkable.take(&(7, 4)));
}

#[test]
fn naming_many_files_brings_the_next_sweep_down() {
    let open = files(5000);
    let mut linkable = Linkable::new();
    for (i, f) in open.iter().enumerate() {
        linkable.insert((1, i), Arc::downgrade(f));
    }
    for i in 0..open.len() {
        assert!(linkable.take(&(1, i)));
    }
    // Files now opened and closed at once: their entries go at the next
    // sweep, which comes soon, not once 10000 of them have piled up.
    for i in 0..1000 {
        let f = files(1).pop().unwrap();
        linkable.insert((2, i), Arc::downgrade(&f));
    }
    assert!(linkable.files.len() <= 2 * super::FIRST_SWEEP);
}
