//! A sealed memfd stays sealed whichever way it is reached: reopened through
//! its `/proc/self/fd` link with `O_TRUNC`, the truncation asks the seals as
//! `ftruncate` does (`do_truncate` -> `shmem_setattr`), LTP memfd_create01.

use super::*;
use crate::on_a_thread::on_a_thread;
use alloc::boxed::Box;
use linux_object::fs::{memfd_add_seals, new_memfd, F_SEAL_GROW, F_SEAL_SHRINK, MFD_ALLOW_SEALING};
use linux_object::process::LinuxProcess;
use rcore_fs_ramfs::RamFS;
use zircon_object::task::{Process, ROOT_JOB};

const O_RDWR: usize = 2;
const O_CREAT: usize = 0o100;
const O_TRUNC: usize = 0o1000;

fn a_process(pid: KoID) -> Arc<Process> {
    let lp = LinuxProcess::new(RamFS::new(), 0);
    Process::create_with_fixed_id_ext(&ROOT_JOB, pid, "memfd-seal-open", lp).unwrap()
}

/// What `open(/proc/self/fd/N, O_RDWR|O_CREAT|O_TRUNC)` of a memfd with
/// `seals` and 8 KiB of content answers, and the length it is left with.
fn reopen_truncating(pid: KoID, seals: u32) -> (LxResult<usize>, usize) {
    let proc = a_process(pid);
    on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            let memfd = new_memfd("sealed", MFD_ALLOW_SEALING).unwrap();
            let inode = memfd.inode();
            let fd: i32 = sys.linux_process().add_file(memfd).unwrap().into();
            assert_eq!(sys.sys_ftruncate(FileDesc::from(fd as usize), 8192), Ok(0));
            if seals != 0 {
                memfd_add_seals(&inode, seals).unwrap();
            }
            let path = alloc::format!("/proc/self/fd/{}\0", fd);
            let got = sys
                .sys_openat_waiting(
                    FileDesc::CWD,
                    UserInPtr::from(path.as_ptr() as usize),
                    O_RDWR | O_CREAT | O_TRUNC,
                    0o600,
                )
                .await;
            (got, inode.metadata().unwrap().size)
        })
    })
}

#[test]
fn a_memfd_sealed_against_shrinking_is_not_emptied_by_an_open_with_o_trunc() {
    let (got, len) = reopen_truncating(46_901, F_SEAL_SHRINK);
    assert_eq!(got, Err(LxError::EPERM), "O_TRUNC got past F_SEAL_SHRINK");
    assert_eq!(
        len, 8192,
        "the refused open emptied the sealed memfd anyway"
    );

    let (got, len) = reopen_truncating(46_902, F_SEAL_SHRINK | F_SEAL_GROW);
    assert_eq!(got, Err(LxError::EPERM));
    assert_eq!(len, 8192);
}

#[test]
fn an_unsealed_or_grow_sealed_memfd_is_still_emptied_by_o_trunc() {
    // `F_SEAL_GROW` alone allows the shrink to nothing, and so does no seal:
    // a check that refused every O_TRUNC of a memfd would fail here.
    for (pid, seals) in [(46_903, 0), (46_904, F_SEAL_GROW)] {
        let (got, len) = reopen_truncating(pid, seals);
        assert!(got.is_ok(), "seals {:#x}: {:?}", seals, got);
        assert_eq!(len, 0, "seals {:#x}", seals);
    }
}
