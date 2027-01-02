//! A walk that goes on from its directory, which the cache has.
//!
//! What tells it from a walk of the whole path: a directory above renamed
//! behind the cache's back. The whole walk no longer finds the file, and the
//! one from the directory does. As in `epoch_tests`, other tests may empty
//! the cache at any moment, so what has to be kept is asked for in rounds.

use super::*;
use rcore_fs::vfs::{FileSystem, FileType, Metadata};
use rcore_fs_ramfs::RamFS;

fn walker(root: &Arc<dyn INode>) -> Walked {
    Walked {
        root: Some(root.clone()),
        ..Walked::default()
    }
}

fn look(
    root: &Arc<dyn INode>,
    path: &str,
    walked: &mut Walked,
) -> rcore_fs::vfs::Result<Arc<dyn INode>> {
    walk(epoch(), root, path, path, 8, walked)
}

fn kept(root: &Arc<dyn INode>, path: &str) -> bool {
    get(root, path, &mut walker(root)).is_some()
}

/// `/a/b/f`: the filesystem, which has to outlive the use, and the root.
fn tree(mode: u32) -> (Arc<RamFS>, Arc<dyn INode>) {
    let fs = RamFS::new();
    let root = fs.root_inode();
    let a = root.create("a", FileType::Dir, 0o755).unwrap();
    let b = a.create("b", FileType::Dir, mode).unwrap();
    b.create("f", FileType::File, 0o644).unwrap();
    (fs, root)
}

#[test]
fn a_file_is_looked_up_from_its_directory_and_goes_with_what_is_above() {
    let _serial = test_globals::lock();
    let mut rounds = 0;
    for _ in 0..64 {
        let (_fs, root) = tree(0o755);
        look(&root, "/a/b", &mut walker(&root)).unwrap();
        root.move_("a", &root, "z").unwrap();
        let mut walked = walker(&root);
        // Another test emptied the cache: the whole path was walked.
        if look(&root, "/a/b/f", &mut walked).is_err() {
            continue;
        }
        assert_eq!(walked.path(), "/a/b/f", "where the walk says it is");
        let miss = look(&root, "/a/b/none", &mut walker(&root)).err();
        assert_eq!(miss, Some(FsError::EntryNotFound));
        if !kept(&root, "/a/b/f") || !is_absent(&root, "/a/b/none") {
            continue;
        }
        // Neither walk looked `a` up, and both depend on it.
        invalidate_name(&root, "a");
        assert!(!kept(&root, "/a/b/f"), "found under a name that is gone");
        assert!(!is_absent(&root, "/a/b/none"), "missed under it");
        assert!(look(&root, "/a/b/f", &mut walker(&root)).is_err());
        rounds += 1;
    }
    assert!(rounds > 0, "no walk went on from the directory");
}

/// A directory not everybody may search is asked for each walker, whether
/// it is the one the walk goes on from or one above it.
#[test]
fn the_gates_above_are_asked_of_whoever_goes_on_from_there() {
    let _serial = test_globals::lock();
    let refused = |root: &Arc<dyn INode>| Walked {
        search: Some(Arc::new(|_: &dyn INode, _: &Metadata| {
            Err(FsError::NoPermission)
        })),
        ..walker(root)
    };
    for _ in 0..8 {
        let (_fs, root) = tree(0o700);
        let b = root.lookup("a/b").unwrap();
        let c = b.create("c", FileType::Dir, 0o755).unwrap();
        c.create("g", FileType::File, 0o644).unwrap();
        for (dir, file) in [("/a/b", "/a/b/f"), ("/a/b/c", "/a/b/c/g")] {
            look(&root, dir, &mut walker(&root)).unwrap();
            let got = look(&root, file, &mut refused(&root)).err();
            assert_eq!(got, Some(FsError::NoPermission), "{}", file);
            // Kept by one who may: still not the answer for one who may not.
            let mut may = walker(&root);
            look(&root, file, &mut may).unwrap();
            assert_eq!(may.gates.len(), 1, "{}", file);
            assert!(get(&root, file, &mut refused(&root)).is_none());
        }
    }
}

/// A directory found through a link is not where the path says, and its
/// walk spent a link: the whole path is walked.
#[test]
fn a_directory_behind_a_link_is_not_gone_on_from() {
    let _serial = test_globals::lock();
    let (_fs, root) = tree(0o755);
    let link = root.create("l", FileType::SymLink, 0o777).unwrap();
    link.write_at(0, b"a/b").unwrap();
    look(&root, "/l", &mut walker(&root)).unwrap();
    let mut walked = walker(&root);
    look(&root, "/l/f", &mut walked).unwrap();
    assert_eq!(walked.path(), "/a/b/f");
    root.move_("l", &root, "m").unwrap();
    assert!(look(&root, "/l/none", &mut walker(&root)).is_err());
    assert!(look(&root, "/l/../b", &mut walker(&root)).is_err());
}

/// A file is no directory to go on from, and a directory of another root is
/// not this root's.
#[test]
fn only_a_directory_of_the_same_root_is_gone_on_from() {
    let _serial = test_globals::lock();
    let ((_fs, root), other) = (tree(0o755), RamFS::new());
    let other = other.root_inode();
    look(&root, "/a/b/f", &mut walker(&root)).unwrap();
    let got = look(&root, "/a/b/f/x", &mut walker(&root)).err();
    assert_eq!(got, Some(FsError::NotDir));
    look(&root, "/a/b", &mut walker(&root)).unwrap();
    let got = look(&other, "/a/b/f", &mut walker(&other)).err();
    assert_eq!(got, Some(FsError::EntryNotFound));
}

#[test]
fn is_at_says_what_comparing_the_path_says() {
    let paths = ["/", "/a", "/a/b", "/a/b/", "//a/b", "/b", "a/b", "", "/a/c"];
    for base in ["/", "/a", "/a/b", "//a/./b", "/a/c/../b", "/a/.."] {
        for name in ["", "b", ".."] {
            for nameless in [false, true] {
                let mut w = Walked {
                    nameless,
                    ..Walked::default()
                };
                w.set(base);
                w.enter(String::from(name));
                for p in paths {
                    assert_eq!(w.is_at(p), w.path() == p, "{base} {name} {p}");
                }
            }
        }
    }
}
