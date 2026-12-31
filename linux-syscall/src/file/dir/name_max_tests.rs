//! A path component of more than `NAME_MAX` (255) bytes is `ENAMETOOLONG`
//! for every call that makes or looks up a name (`open(O_CREAT)`, `mkdir`,
//! `mknod`, `symlink`, `link`, `rename`, `stat`), on tmpfs as on any Linux
//! filesystem (`simple_lookup`). A filesystem that took one would keep a
//! name that `readdir` users with `NAME_MAX` buffers cannot hold, and a
//! `tar` of the tree could not be restored.
//!
//! Fixed pids live in 53_2xx here.

use super::*;
use crate::on_a_thread::on_a_thread;
use alloc::boxed::Box;
use alloc::vec::Vec;
use linux_object::process::LinuxProcess;
use rcore_fs_ramfs::RamFS;
use zircon_object::task::ROOT_JOB;

const O_CREAT: usize = 0o100;
const O_WRONLY: usize = 1;

fn c(s: &str) -> Vec<u8> {
    let mut v = Vec::from(s.as_bytes());
    v.push(0);
    v
}

fn at(b: &[u8]) -> UserInPtr<u8> {
    UserInPtr::from(b.as_ptr() as usize)
}

#[test]
fn a_name_past_name_max_is_enametoolong_everywhere() {
    let lp = LinuxProcess::new(RamFS::new(), 0);
    lp.root_inode().create("x", FileType::Dir, 0o755).unwrap();
    lp.root_inode()
        .lookup("x")
        .unwrap()
        .create("f", FileType::File, 0o644)
        .unwrap();
    let proc = Process::create_with_fixed_id_ext(&ROOT_JOB, 53_201, "namemax", lp).unwrap();
    on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            let ok = alloc::format!("/x/{}", "a".repeat(255));
            let long = alloc::format!("/x/{}", "b".repeat(256));
            let (okc, longc, f) = (c(&ok), c(&long), c("/x/f"));
            // 255 bytes is a name.
            let fd = sys
                .sys_openat(FileDesc::CWD, at(&okc), O_CREAT | O_WRONLY, 0o644)
                .expect("a 255-byte name");
            sys.sys_close(FileDesc::from(fd)).unwrap();
            // 256 is not, for any call.
            let e = Err(LxError::ENAMETOOLONG);
            assert_eq!(
                sys.sys_openat(FileDesc::CWD, at(&longc), O_CREAT | O_WRONLY, 0o644),
                e,
                "open(O_CREAT)"
            );
            assert_eq!(
                sys.sys_mkdirat(FileDesc::CWD, at(&longc), 0o755),
                e,
                "mkdir"
            );
            assert_eq!(
                sys.sys_mknodat(FileDesc::CWD, at(&longc), 0o100644, 0),
                e,
                "mknod"
            );
            assert_eq!(
                sys.sys_symlinkat(at(&f), FileDesc::CWD, at(&longc)),
                e,
                "symlink"
            );
            assert_eq!(
                sys.sys_linkat(FileDesc::CWD, at(&f), FileDesc::CWD, at(&longc), 0),
                e,
                "link"
            );
            assert_eq!(
                sys.sys_renameat(FileDesc::CWD, at(&f), FileDesc::CWD, at(&longc)),
                e,
                "rename"
            );
            assert_eq!(
                sys.sys_openat(FileDesc::CWD, at(&longc), 0, 0),
                e,
                "open of a name that is not there"
            );
            // Nothing was made under the long name.
            let x = sys.linux_process().root_inode().lookup("x").unwrap();
            let mut names = 0;
            while x.get_entry(names).is_ok() {
                names += 1;
            }
            assert_eq!(names, 4, "., .., f and the 255-byte name");
        })
    });
}
