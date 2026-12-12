//! `lstat` and `readlink` of an absolute path are answered from the path
//! cache as `stat` is, under a key of their own: where the path ends in a
//! link, they want the link and `stat` wants where it leads.

use super::*;
use crate::process::LinuxProcess;
use rcore_fs_ramfs::RamFS;

fn kind(proc: &LinuxProcess, path: &str, follow: bool) -> LxResult<FileType> {
    proc.lookup_inode_at(FileDesc::CWD, path, follow)
        .map(|i| i.metadata().unwrap().type_)
}

fn link(dir: &Arc<dyn INode>, name: &str, to: &str) {
    let l = dir.create(name, FileType::SymLink, 0o777).unwrap();
    l.write_at(0, to.as_bytes()).unwrap();
}

#[test]
fn a_kept_lstat_gives_the_link_and_a_kept_stat_where_it_leads() {
    let _serial = dcache::test_globals::lock();
    let proc = LinuxProcess::new(RamFS::new(), 0);
    let root = proc.root_inode();
    let d = root.create("nf_d", FileType::Dir, 0o755).unwrap();
    d.create("f", FileType::File, 0o644).unwrap();
    link(&d, "l", "f");
    // Twice each, in both orders: the second of each is the cache's answer
    // when nothing else emptied it, and a key shared by the two walks
    // would give one of them the other's.
    for _ in 0..2 {
        assert_eq!(kind(&proc, "/nf_d/l", false), Ok(FileType::SymLink));
        assert_eq!(kind(&proc, "/nf_d/l", true), Ok(FileType::File));
    }
    for _ in 0..2 {
        assert_eq!(kind(&proc, "/nf_d/l", true), Ok(FileType::File));
        assert_eq!(kind(&proc, "/nf_d/l", false), Ok(FileType::SymLink));
    }
    // A link on the way is followed by both.
    link(&root, "nf_via", "nf_d");
    dcache_invalidate_name(&root, "nf_via");
    for _ in 0..2 {
        assert_eq!(kind(&proc, "/nf_via/l", false), Ok(FileType::SymLink));
        assert_eq!(kind(&proc, "/nf_via/f", false), Ok(FileType::File));
    }
}

#[test]
fn a_kept_lstat_is_answered_until_its_name_changes_and_not_after() {
    let _serial = dcache::test_globals::lock();
    let proc = LinuxProcess::new(RamFS::new(), 0);
    let root = proc.root_inode();
    let d = root.create("nf_e", FileType::Dir, 0o755).unwrap();
    d.create("f", FileType::File, 0o644).unwrap();
    // The cache is the process's to share with the rest of the suite, which
    // empties it now and then: a round counts when the lookup after the
    // silent removal still answers, which only a kept walk can do.
    let mut kept = false;
    for round in 0..64 {
        let name = format!("l{}", round);
        link(&d, &name, "f");
        let path = format!("/nf_e/{}", name);
        assert_eq!(kind(&proc, &path, false), Ok(FileType::SymLink));
        // Gone from the disk, but nobody said so: a kept answer is still
        // the link.
        d.unlink(&name).unwrap();
        let after = kind(&proc, &path, false);
        // Said so: no longer answered.
        dcache_invalidate_name(&d, &name);
        assert_eq!(kind(&proc, &path, false), Err(LxError::ENOENT));
        if after == Ok(FileType::SymLink) {
            kept = true;
            // A miss is kept too, until the name is made: then it is
            // what was made, a file this time.
            d.create(&name, FileType::File, 0o644).unwrap();
            dcache_invalidate_name(&d, &name);
            assert_eq!(kind(&proc, &path, false), Ok(FileType::File));
            break;
        }
    }
    assert!(kept, "no lstat was ever answered from the path cache");
}

#[test]
fn with_dcachelstat_off_every_lstat_walks() {
    let _serial = dcache::test_globals::lock();
    struct Back;
    impl Drop for Back {
        fn drop(&mut self) {
            dcache::set_nofollow(true);
        }
    }
    let _back = Back;
    dcache::set_nofollow(false);
    let proc = LinuxProcess::new(RamFS::new(), 0);
    let root = proc.root_inode();
    let d = root.create("nf_off", FileType::Dir, 0o755).unwrap();
    link(&d, "l", "nowhere");
    assert_eq!(kind(&proc, "/nf_off/l", false), Ok(FileType::SymLink));
    // Removed without a word: a walk finds it gone.
    d.unlink("l").unwrap();
    assert_eq!(kind(&proc, "/nf_off/l", false), Err(LxError::ENOENT));
}
