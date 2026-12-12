//! A directory read while it is emptied: `readdir` + `unlink` of each name
//! returned, the loop of busybox `rm -r`, systemd's `rm_rf_children`.
//! POSIX: an entry neither removed nor added during the read is returned
//! exactly once.

use super::*;
use rcore_fs::vfs::FileSystem;
use rcore_fs_ramfs::RamFS;

#[test]
fn reading_a_directory_while_unlinking_what_was_read_misses_nothing() {
    let fs = RamFS::new();
    let root = fs.root_inode();
    let dir = root.create("d", FileType::Dir, 0o755).unwrap();
    for i in 0..200 {
        dir.create(&alloc::format!("f{:03}", i), FileType::File, 0o644)
            .unwrap();
    }
    let file = File::new(dir.clone(), OpenFlags::RDONLY, String::from("/d"));
    let mut seen = 0;
    loop {
        // One "getdents" batch of 50 names, then remove them.
        let mut batch = alloc::vec::Vec::new();
        while batch.len() < 50 {
            match file.read_entry() {
                Ok(name) => batch.push(name),
                Err(_) => break,
            }
        }
        if batch.is_empty() {
            break;
        }
        for name in batch {
            if name != "." && name != ".." {
                seen += 1;
                dir.unlink(&name).unwrap();
            }
        }
    }
    let left = dir.get_entry(2).ok();
    assert_eq!(
        (seen, left),
        (200, None),
        "names never returned stay behind, and rmdir says ENOTEMPTY"
    );
}

/// The same loop on EclipseFS, the installed root's filesystem.
#[test]
fn the_same_on_eclipsefs() {
    use crate::fs::block_mount::MountBackend;
    use crate::fs::eclipsefs_mount::testdisk::formatted;
    use crate::fs::eclipsefs_mount::EclipseMountFs;
    let disk = formatted(64 * 1024 * 1024);
    let fs = EclipseMountFs::open(&MountBackend::Block(disk), false).unwrap();
    let root = fs.root_inode();
    let dir = root.create("d", FileType::Dir, 0o755).unwrap();
    for i in 0..200 {
        dir.create(&alloc::format!("f{:03}", i), FileType::File, 0o644)
            .unwrap();
    }
    let file = File::new(dir.clone(), OpenFlags::RDONLY, String::from("/d"));
    let mut seen = 0;
    loop {
        let mut batch = alloc::vec::Vec::new();
        while batch.len() < 50 {
            match file.read_entry() {
                Ok(name) => batch.push(name),
                Err(_) => break,
            }
        }
        if batch.is_empty() {
            break;
        }
        for name in batch {
            if name != "." && name != ".." {
                seen += 1;
                dir.unlink(&name).unwrap();
            }
        }
    }
    assert_eq!((seen, dir.get_entry(2).ok()), (200, None));
}

/// How long one full listing of a large ramfs directory (`/tmp`) takes:
/// `get_entry(i)` is `children.keys().nth(i - 2)`, so a listing is O(n^2).
#[test]
#[ignore]
fn ramfs_listing_cost() {
    extern crate std;
    let fs = RamFS::new();
    let root = fs.root_inode();
    for n in [5_000usize, 20_000] {
        let dir = root
            .create(&alloc::format!("d{n}"), FileType::Dir, 0o755)
            .unwrap();
        for i in 0..n {
            dir.create(&alloc::format!("f{:06}", i), FileType::File, 0o644)
                .unwrap();
        }
        let file = File::new(dir, OpenFlags::RDONLY, String::from("/d"));
        let t = std::time::Instant::now();
        while file.read_entry_with_metadata().is_ok() {}
        std::println!("{n} entries: {:?}", t.elapsed());
    }
}

/// `d_ino` and `d_type` from the listing a filesystem gives at once are
/// what `stat` of each entry says, `.` and `..` included.
#[test]
fn the_listing_says_what_each_entry_is() {
    use crate::fs::block_mount::MountBackend;
    use crate::fs::eclipsefs_mount::testdisk::formatted;
    use crate::fs::eclipsefs_mount::EclipseMountFs;
    let ram: Arc<dyn FileSystem> = RamFS::new();
    let disk = formatted(16 * 1024 * 1024);
    let efs: Arc<dyn FileSystem> = EclipseMountFs::open(&MountBackend::Block(disk), false).unwrap();
    for fs in [ram, efs] {
        let dir = fs.root_inode().create("d", FileType::Dir, 0o755).unwrap();
        dir.create("f", FileType::File, 0o644).unwrap();
        dir.create("s", FileType::Dir, 0o755).unwrap();
        dir.create("l", FileType::SymLink, 0o777).unwrap();
        let kept = dir.entries().expect("a listing at once").unwrap();
        let listed: alloc::vec::Vec<_> = (0..kept.len()).map(|i| kept.get(i).unwrap()).collect();
        assert!(kept.get(kept.len()).is_none());
        let names: alloc::vec::Vec<&str> = listed.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(&names[..2], [".", ".."]);
        assert_eq!(listed.len(), 5);
        for e in &listed {
            let meta = dir.find(&e.name).unwrap().metadata().unwrap();
            assert_eq!((e.inode, e.type_), (meta.inode, meta.type_), "{}", e.name);
        }
    }
}

/// `rewinddir` (an `lseek` to 0) starts a new listing, which has what was
/// added since; `seekdir` to a `telldir` position resumes the one it was in.
#[test]
fn a_rewind_lists_again_and_a_seek_resumes_the_listing() {
    let fs = RamFS::new();
    let dir = fs.root_inode().create("d", FileType::Dir, 0o755).unwrap();
    for name in ["a", "b", "c"] {
        dir.create(name, FileType::File, 0o644).unwrap();
    }
    let file = File::new(dir.clone(), OpenFlags::RDONLY, String::from("/d"));
    let all = |file: &File| {
        let mut names = alloc::vec::Vec::new();
        while let Ok(name) = file.read_entry() {
            names.push(name);
        }
        names
    };
    assert_eq!(file.read_entry().unwrap(), ".");
    assert_eq!(file.read_entry().unwrap(), "..");
    assert_eq!(file.read_entry().unwrap(), "a");
    let after_a = file.dir_position();
    // Removed and added while the listing is read: "b" still comes, as the
    // listing had it when the read started, and "0" does not.
    dir.unlink("b").unwrap();
    dir.create("0", FileType::File, 0o644).unwrap();
    assert_eq!(all(&file), ["b", "c"]);
    file.seek(SeekFrom::Start(after_a)).unwrap();
    assert_eq!(all(&file), ["b", "c"]);
    file.seek(SeekFrom::Start(0)).unwrap();
    assert_eq!(all(&file), [".", "..", "0", "a", "c"]);
}
