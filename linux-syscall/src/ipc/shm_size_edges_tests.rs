//! `shmget` sizes at their edges: below `SHMMIN` and past `SHMMAX` are
//! `EINVAL` (`newseg`), and a segment as big as `SHMMAX` allows is made
//! without its memory, as Linux's shmem file is: nothing of it exists until
//! a page is touched, so asking for terabytes neither takes the kernel's
//! memory nor brings it down.
//!
//! Fixed pids live in 63_82x here.

use super::*;
use crate::on_a_thread::on_a_thread;
use alloc::boxed::Box;
use linux_object::process::LinuxProcess;
use rcore_fs_ramfs::RamFS;
use zircon_object::task::ROOT_JOB;

const CREAT: usize = 0o1000 | 0o600;
const IPC_RMID: usize = 0;

#[test]
fn shmget_sizes_at_their_edges() {
    let proc = Process::create_with_fixed_id_ext(
        &ROOT_JOB,
        63_820,
        "shmsize",
        LinuxProcess::new(RamFS::new(), 0),
    )
    .unwrap();
    on_a_thread(&proc, |sys| {
        Box::pin(async move {
            assert_eq!(
                sys.sys_shmget(0, 0, CREAT),
                Err(LxError::EINVAL),
                "below SHMMIN"
            );
            assert_eq!(
                sys.sys_shmget(0, usize::MAX, CREAT),
                Err(LxError::EINVAL),
                "past SHMMAX"
            );
            assert_eq!(
                sys.sys_shmget(0, linux_object::ipc::SHMMAX + 1, CREAT),
                Err(LxError::EINVAL),
                "one past SHMMAX"
            );
            for size in [1usize << 40, 1 << 46, linux_object::ipc::SHMMAX] {
                let got = sys.sys_shmget(0, size, CREAT);
                // Made (and then nothing of it exists), or refused as a
                // limit: never a kernel that went down trying.
                match got {
                    Ok(id) => {
                        let ctl = sys.sys_shmctl(id, IPC_RMID, 0);
                        assert_eq!(ctl, Ok(0), "{:#x}: removed", size);
                    }
                    Err(e) => assert!(
                        matches!(e, LxError::ENOMEM | LxError::ENOSPC),
                        "{:#x}: {:?}",
                        size,
                        e
                    ),
                }
            }
        })
    });
}
