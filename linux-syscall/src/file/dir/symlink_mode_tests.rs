//! A symbolic link's mode is 0777 whatever the umask: `vfs_symlink` makes
//! it `S_IFLNK | S_IALLUGO` and no umask is applied (btrfs/007 compared a
//! received link, 0755 under `umask 022`, with its 0777 source). Nothing
//! else tested it: the other symlink tests look at the target, not the
//! mode.
//!
//! Fixed pids live in 55_1xx here.

use super::*;
use crate::on_a_thread::on_a_thread;
use alloc::boxed::Box;
use alloc::vec::Vec;
use linux_object::process::LinuxProcess;
use rcore_fs_ramfs::RamFS;
use zircon_object::task::ROOT_JOB;

fn c(s: &str) -> Vec<u8> {
    let mut v = Vec::from(s.as_bytes());
    v.push(0);
    v
}

fn at(b: &[u8]) -> UserInPtr<u8> {
    UserInPtr::from(b.as_ptr() as usize)
}

#[test]
fn a_symlink_is_0777_under_any_umask() {
    for (pid, umask) in [(55_101u64, 0o022u16), (55_102, 0o077)] {
        let lp = LinuxProcess::new(RamFS::new(), 0);
        lp.root_inode().create("x", FileType::Dir, 0o777).unwrap();
        lp.set_umask(umask);
        let root = lp.root_inode();
        let proc = Process::create_with_fixed_id_ext(&ROOT_JOB, pid, "lnkmode", lp).unwrap();
        on_a_thread(&proc, move |sys| {
            Box::pin(async move {
                let (target, link) = (c("/x/t"), c("/x/l"));
                sys.sys_symlinkat(at(&target), FileDesc::CWD, at(&link))
                    .unwrap();
                // A file made the same way does take the umask: the mask
                // is in force, the link is what ignores it.
                let f = c("/x/f");
                let fd = sys
                    .sys_openat(FileDesc::CWD, at(&f), 0o100 | 1, 0o777)
                    .unwrap();
                sys.sys_close(FileDesc::from(fd)).unwrap();
            })
        });
        let x = root.lookup("x").unwrap();
        let l = x.lookup("l").unwrap().metadata().unwrap();
        assert_eq!(l.type_, FileType::SymLink);
        assert_eq!(l.mode & 0o7777, 0o777, "umask {umask:#o}");
        let f = x.lookup("f").unwrap().metadata().unwrap();
        assert_eq!(f.mode & 0o7777, 0o777 & !umask, "umask {umask:#o}");
    }
}
