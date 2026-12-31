//! What `acct(2)` refuses, in Linux's order (`acct_on`): no
//! `CAP_SYS_PACCT` is `EPERM` before the path is read, a directory is
//! `EISDIR` (the `O_WRONLY` open says it first), a regular file on a
//! read-only mount is `EROFS` (#3518, from LTP acct01), a name nobody has
//! is `ENOENT`, and a bad pointer `EFAULT`.
//!
//! Only refusals: turning accounting on would write a record for every
//! process of the test binary that exits.
//!
//! Fixed pids live in 63_78x here.

use super::*;
use crate::on_a_thread::on_a_thread;
use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use linux_object::process::LinuxProcess;
use rcore_fs::vfs::FileType;
use rcore_fs_ramfs::RamFS;
use zircon_object::task::{Process, ROOT_JOB};

const MS_RDONLY: usize = 1;
const MNT_DETACH: usize = 2;

fn c(s: &str) -> String {
    format!("{}\0", s)
}

fn p(s: &str) -> UserInPtr<u8> {
    UserInPtr::from(s.as_ptr() as usize)
}

/// A process with `/<top>/{ro,rw}/f` and `/<top>/rw/d`.
fn a_process(pid: KoID, top: &str) -> Arc<Process> {
    let lp = LinuxProcess::new(RamFS::new(), 0);
    let t = lp.root_inode().create(top, FileType::Dir, 0o755).unwrap();
    for name in ["ro", "rw"] {
        let d = t.create(name, FileType::Dir, 0o755).unwrap();
        d.create("f", FileType::File, 0o644).unwrap();
        d.create("d", FileType::Dir, 0o755).unwrap();
    }
    Process::create_with_fixed_id_ext(&ROOT_JOB, pid, top, lp).unwrap()
}

#[test]
fn acct_refusals_in_linux_order() {
    let proc = a_process(63_780, "acct_t");
    let got = on_a_thread(&proc, |sys| {
        Box::pin(async move {
            // A mount of a type that keeps the files under it, read-only.
            let (src, dst, ty) = (c("acct"), c("/acct_t/ro"), c("debugfs"));
            let mounted = sys
                .sys_mount(p(&src), p(&dst), p(&ty), MS_RDONLY, UserInPtr::from(0usize))
                .await;
            assert_eq!(mounted, Ok(0));
            let got = (
                sys.sys_acct(p(&c("/acct_t/ro/f"))),
                sys.sys_acct(p(&c("/acct_t/rw/d"))),
                sys.sys_acct(p(&c("/acct_t/rw/none"))),
                sys.sys_acct(UserInPtr::from(usize::MAX - 1)),
                // Turning off what is not on is fine.
                sys.sys_acct(UserInPtr::from(0usize)),
            );
            let _ = sys.sys_umount2(p(&dst), MNT_DETACH);
            // Without the capability, even a bad path is EPERM.
            sys.linux_process().set_resuid(1000, 1000, 1000).unwrap();
            let user = (
                sys.sys_acct(p(&c("/acct_t/rw/none"))),
                sys.sys_acct(UserInPtr::from(0usize)),
            );
            (got, user)
        })
    });
    let (got, user) = got;
    assert_eq!(got.0, Err(LxError::EROFS), "a file on a read-only mount");
    assert_eq!(got.1, Err(LxError::EISDIR), "a directory");
    assert_eq!(got.2, Err(LxError::ENOENT), "a name nobody has");
    assert_eq!(got.3, Err(LxError::EFAULT), "a bad pointer");
    assert_eq!(got.4, Ok(0), "off when off");
    assert_eq!(user, (Err(LxError::EPERM), Err(LxError::EPERM)));
}
