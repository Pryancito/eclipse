//! A remembered miss behind a directory not everybody may search.
//!
//! A found entry keeps the gates on its way and asks them again for each
//! walker (`get`). A miss keeps none, and `lookup_inode_at_walk` asks
//! `is_absent` before it walks, so whoever comes next is told `ENOENT`
//! for a name in a directory it may not search, where its own walk says
//! `EACCES`: it learns that the name is not there.

use super::*;
use rcore_fs::vfs::{FileSystem, FileType, FsError};
use rcore_fs_ramfs::RamFS;

#[test]
fn a_miss_behind_a_gate_is_not_the_answer_for_one_who_may_not_search_it() {
    let _serial = test_globals::lock();
    let fs = RamFS::new();
    let root = fs.root_inode();
    root.create("dcache-gate", FileType::Dir, 0o700).unwrap();
    let path = "/dcache-gate/absent";
    // root's walk (no search question): a miss.
    let seen = epoch();
    let mut walked = Walked {
        deps: Some(rcore_fs::vfs::Deps::default()),
        root: Some(root.clone()),
        ..Walked::default()
    };
    assert_eq!(
        root.lookup_walked(path, 8, Some(&mut walked)).err(),
        Some(FsError::EntryNotFound)
    );
    assert_eq!(walked.gates.len(), 1, "the 0700 directory is a gate");
    note_absent(seen, &root, path, &walked);
    // An unprivileged walker: its own walk is refused at the gate ...
    let mut user = Walked {
        root: Some(root.clone()),
        search: Some(Arc::new(|_: &dyn INode, _: &rcore_fs::vfs::Metadata| {
            Err(FsError::NoPermission)
        })),
        ..Walked::default()
    };
    assert_eq!(
        root.lookup_walked(path, 8, Some(&mut user)).err(),
        Some(FsError::NoPermission)
    );
    // ... and the cache, asked first, must not answer it ENOENT: the miss
    // is not kept at all.
    assert!(
        !is_absent(&root, path),
        "a miss behind a gate answered a walker the gate refuses"
    );
}
