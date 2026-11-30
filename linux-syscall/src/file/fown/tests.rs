//! `F_SETOWN_EX` / `F_GETOWN_EX` / `F_SETSIG` / `F_GETSIG`, through
//! `sys_fcntl` the way a program sends them.
//!
//! The one that matters is `F_GETOWN_EX`: glibc implements
//! `fcntl(fd, F_GETOWN)` by sending it (`__fcntl64_nocancel_adjusted`) and
//! has no fallback, so while it was `EINVAL` every glibc program's
//! `F_GETOWN` failed. musl tries it first too and only falls back on
//! `EINVAL`.

use crate::on_a_thread::on_a_thread;
use crate::*;
use alloc::boxed::Box;
use linux_object::fs::{File, FileDesc, OpenFlags};
use linux_object::process::LinuxProcess;
use rcore_fs::vfs::FileType;
use rcore_fs_ramfs::RamFS;
use zircon_object::task::{Process, ROOT_JOB};

const F_SETOWN: usize = 8;
const F_GETOWN: usize = 9;
const F_SETSIG: usize = 10;
const F_GETSIG: usize = 11;
const F_SETOWN_EX: usize = 15;
const F_GETOWN_EX: usize = 16;

/// `struct f_owner_ex` (`<fcntl.h>`).
#[repr(C)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct FOwnerEx {
    kind: i32,
    pid: i32,
}

const F_OWNER_TID: i32 = 0;
const F_OWNER_PID: i32 = 1;
const F_OWNER_PGRP: i32 = 2;

fn a_process_with_a_file(pid: KoID, name: &str) -> Arc<Process> {
    let lp = LinuxProcess::new(RamFS::new(), 0);
    lp.root_inode().create(name, FileType::Dir, 0o755).unwrap();
    Process::create_with_fixed_id_ext(&ROOT_JOB, pid, name, lp).unwrap()
}

fn a_file(lp: &LinuxProcess, dir: &str) -> FileDesc {
    let inode = lp
        .lookup_inode(dir)
        .unwrap()
        .create("f", FileType::File, 0o644)
        .unwrap();
    let path = alloc::format!("{}/f", dir);
    lp.add_file(File::new(inode, OpenFlags::RDWR, path))
        .unwrap()
}

async fn get_ex(sys: &Syscall<'_>, fd: FileDesc) -> FOwnerEx {
    let mut ex = FOwnerEx { kind: -1, pid: -1 };
    assert_eq!(
        sys.sys_fcntl(fd, F_GETOWN_EX, &mut ex as *mut FOwnerEx as usize)
            .await,
        Ok(0),
        "F_GETOWN_EX was refused"
    );
    ex
}

async fn set_ex(sys: &Syscall<'_>, fd: FileDesc, kind: i32, pid: i32) -> SysResult {
    let ex = FOwnerEx { kind, pid };
    sys.sys_fcntl(fd, F_SETOWN_EX, &ex as *const FOwnerEx as usize)
        .await
}

#[test]
fn f_getown_ex_reads_back_what_f_setown_set() {
    // `f_getown_ex`: a description nobody gave an owner reads as a thread
    // owner of 0 (its `pid_type` is the zero `PIDTYPE_PID`); `F_SETOWN` of
    // a pid is `PIDTYPE_TGID`, read as `F_OWNER_PID`; of a negative number,
    // a group.
    let pid: KoID = 48_341;
    let proc = a_process_with_a_file(pid, "fown-ex-get");
    on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            let lp = sys.linux_process();
            let fd = a_file(&lp, "/fown-ex-get");
            assert_eq!(
                get_ex(sys, fd).await,
                FOwnerEx {
                    kind: F_OWNER_TID,
                    pid: 0
                }
            );
            sys.sys_fcntl(fd, F_SETOWN, pid as usize).await.unwrap();
            assert_eq!(
                get_ex(sys, fd).await,
                FOwnerEx {
                    kind: F_OWNER_PID,
                    pid: pid as i32
                }
            );
            sys.sys_fcntl(fd, F_SETOWN, (-(pid as i32)) as u32 as usize)
                .await
                .unwrap();
            assert_eq!(
                get_ex(sys, fd).await,
                FOwnerEx {
                    kind: F_OWNER_PGRP,
                    pid: pid as i32
                }
            );
        })
    });
}

#[test]
fn f_setown_ex_sets_what_f_getown_reads_and_refuses_what_linux_refuses() {
    let pid: KoID = 48_342;
    let proc = a_process_with_a_file(pid, "fown-ex-set");
    on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            let lp = sys.linux_process();
            let fd = a_file(&lp, "/fown-ex-set");
            assert_eq!(set_ex(sys, fd, F_OWNER_PGRP, pid as i32).await, Ok(0));
            assert_eq!(
                sys.sys_fcntl(fd, F_GETOWN, 0).await,
                Ok((-(pid as i32)) as isize as usize),
                "a group owner reads back as minus the group"
            );
            assert_eq!(set_ex(sys, fd, F_OWNER_TID, pid as i32).await, Ok(0));
            assert_eq!(sys.sys_fcntl(fd, F_GETOWN, 0).await, Ok(pid as usize));
            assert_eq!(
                get_ex(sys, fd).await,
                FOwnerEx {
                    kind: F_OWNER_TID,
                    pid: pid as i32
                }
            );
            assert_eq!(
                set_ex(sys, fd, 7, pid as i32).await,
                Err(LxError::EINVAL),
                "an owner type Linux does not have"
            );
            assert_eq!(
                set_ex(sys, fd, F_OWNER_PID, 0x7fff_fff0).await,
                Err(LxError::ESRCH),
                "a pid that names nobody"
            );
            assert_eq!(
                sys.sys_fcntl(fd, F_GETOWN, 0).await,
                Ok(pid as usize),
                "a refused owner replaced the one there"
            );
            assert_eq!(
                sys.sys_fcntl(fd, F_GETOWN_EX, 0).await,
                Err(LxError::EFAULT),
                "a null structure"
            );
        })
    });
}

#[test]
fn f_setsig_keeps_any_valid_signal_and_refuses_the_rest() {
    // `F_SETSIG` takes 0 (plain `SIGIO`) up to `_NSIG` (64), and
    // `valid_signal` refuses anything above, a negative int included.
    let pid: KoID = 48_343;
    let proc = a_process_with_a_file(pid, "fown-sig");
    on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            let lp = sys.linux_process();
            let fd = a_file(&lp, "/fown-sig");
            assert_eq!(sys.sys_fcntl(fd, F_GETSIG, 0).await, Ok(0));
            assert_eq!(sys.sys_fcntl(fd, F_SETSIG, 34).await, Ok(0));
            assert_eq!(sys.sys_fcntl(fd, F_GETSIG, 0).await, Ok(34));
            let copy = FileDesc::from(sys.sys_dup(fd).unwrap() as i32);
            assert_eq!(
                sys.sys_fcntl(copy, F_GETSIG, 0).await,
                Ok(34),
                "the signal is the description's, so a dup shares it"
            );
            assert_eq!(sys.sys_fcntl(fd, F_SETSIG, 65).await, Err(LxError::EINVAL));
            assert_eq!(
                sys.sys_fcntl(fd, F_SETSIG, usize::MAX).await,
                Err(LxError::EINVAL)
            );
            assert_eq!(sys.sys_fcntl(fd, F_GETSIG, 0).await, Ok(34));
            // The signal and the owner are kept side by side: setting one
            // leaves the other.
            sys.sys_fcntl(fd, F_SETOWN, pid as usize).await.unwrap();
            assert_eq!(sys.sys_fcntl(fd, F_GETSIG, 0).await, Ok(34));
            sys.sys_fcntl(fd, F_SETSIG, 0).await.unwrap();
            assert_eq!(sys.sys_fcntl(fd, F_GETOWN, 0).await, Ok(pid as usize));
            assert_eq!(sys.sys_fcntl(fd, F_GETSIG, 0).await, Ok(0));
        })
    });
}
