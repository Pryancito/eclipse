//! The owner of a socket by ioctl, as `sock_do_ioctl` answers it:
//! `FIOSETOWN` and `SIOCSPGRP` are `f_setown`, `FIOGETOWN` and `SIOCGPGRP`
//! write `f_getown`, and `fcntl(F_GETOWN)` reads the same owner (gVisor's
//! ioctl_test FIOGETOWNSucceeds, SIOCGPGRPSucceeds, FIOASYNCInvalidPID).

use crate::on_a_thread::on_a_thread;
use crate::*;
use alloc::boxed::Box;
use linux_object::process::LinuxProcess;
use rcore_fs_ramfs::RamFS;
use zircon_object::task::{Process, ROOT_JOB};

const AF_UNIX: usize = 1;
const SOCK_STREAM: usize = 1;
const F_GETOWN: usize = 9;
const FIOSETOWN: usize = 0x8901;
const SIOCSPGRP: usize = 0x8902;
const FIOGETOWN: usize = 0x8903;
const SIOCGPGRP: usize = 0x8904;

fn own<'a>(sys: &Syscall<'a>) -> Syscall<'a> {
    Syscall {
        thread: sys.thread,
        thread_fn: sys.thread_fn,
        syscall_entry: sys.syscall_entry,
    }
}

#[test]
fn a_sockets_owner_is_set_and_read_by_ioctl_as_by_fcntl() {
    let proc = Process::create_with_fixed_id_ext(
        &ROOT_JOB,
        52_411,
        "sock-owner",
        LinuxProcess::new(RamFS::new(), 0),
    )
    .unwrap();
    let got = on_a_thread(&proc, |sys| {
        Box::pin(async move {
            let mut s = own(sys);
            let mut sv = [-1i32; 2];
            s.sys_socketpair(AF_UNIX, SOCK_STREAM, 0, (sv.as_mut_ptr() as usize).into())
                .unwrap();
            let fd: FileDesc = (sv[0] as usize).into();
            let me = s.sys_getpid().unwrap() as i32;
            let mut results = alloc::vec::Vec::new();
            let mut ask = |r: (SysResult, i32)| results.push(r);

            let mut word = -7i32;
            let r = s
                .sys_ioctl(fd, FIOGETOWN, &mut word as *mut i32 as usize, 0, 0)
                .await;
            ask((r, word));

            let who = me;
            let r = s
                .sys_ioctl(fd, FIOSETOWN, &who as *const i32 as usize, 0, 0)
                .await;
            ask((r, 0));
            let mut word = -7i32;
            let r = s
                .sys_ioctl(fd, FIOGETOWN, &mut word as *mut i32 as usize, 0, 0)
                .await;
            ask((r, word));
            let mut word = -7i32;
            let r = s
                .sys_ioctl(fd, SIOCGPGRP, &mut word as *mut i32 as usize, 0, 0)
                .await;
            ask((r, word));
            let r = s.sys_fcntl(fd, F_GETOWN, 0).await;
            ask((r.map(|_| 0), r.map_or(-1, |v| v as i32)));

            let nobody = 999_999i32;
            let r = s
                .sys_ioctl(fd, SIOCSPGRP, &nobody as *const i32 as usize, 0, 0)
                .await;
            ask((r, 0));
            let zero = 0i32;
            let r = s
                .sys_ioctl(fd, SIOCSPGRP, &zero as *const i32 as usize, 0, 0)
                .await;
            ask((r, 0));
            let mut word = -7i32;
            let r = s
                .sys_ioctl(fd, FIOGETOWN, &mut word as *mut i32 as usize, 0, 0)
                .await;
            ask((r, word));
            (me, results)
        })
    });
    let (me, results) = got;
    assert_eq!(results[0], (Ok(0), 0), "no owner yet: {:?}", results);
    assert_eq!(results[1].0, Ok(0), "FIOSETOWN: {:?}", results);
    assert_eq!(results[2], (Ok(0), me), "FIOGETOWN: {:?}", results);
    assert_eq!(results[3], (Ok(0), me), "SIOCGPGRP: {:?}", results);
    assert_eq!(results[4], (Ok(0), me), "F_GETOWN: {:?}", results);
    assert_eq!(
        results[5].0,
        Err(LxError::ESRCH),
        "a pid nobody has: {:?}",
        results
    );
    assert_eq!(results[6].0, Ok(0), "0 clears the owner: {:?}", results);
    assert_eq!(results[7], (Ok(0), 0), "{:?}", results);
}
