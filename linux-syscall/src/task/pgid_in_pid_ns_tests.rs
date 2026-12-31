//! `getpgid`, `setpgid`, `getsid` and `setsid` from inside a PID namespace
//! (#3461, from what gVisor's `pid_ns` and `proc` tests found): a pid
//! argument is the caller's number for the process (`find_vpid`), and the
//! group or session it answers is numbered the same way (`pid_vnr`), 0 for
//! one that started outside.
//!
//! Fixed pids live in 63_77x here.

use super::*;
use crate::on_a_thread::on_a_thread;
use alloc::boxed::Box;
use linux_object::process::{PidNamespace, ProcessExt};
use rcore_fs_ramfs::RamFS;
use zircon_object::task::ROOT_JOB;

#[test]
fn group_and_session_numbers_are_the_callers_pid_namespace() {
    let outside = Process::create_linux(&ROOT_JOB, RamFS::new(), 0, None, 63_770).unwrap();
    let ns = PidNamespace::new_child(&PidNamespace::initial(), outside.linux().user_ns()).unwrap();
    let inside = Process::fork_into(&outside, false, Some(ns)).unwrap();
    let out_pid = outside.id() as i32;
    let got = on_a_thread(&inside, move |sys| {
        Box::pin(async move {
            let inherited = (sys.sys_getpgid(0), sys.sys_getsid(0));
            let outsider = sys.sys_getpgid(out_pid);
            assert_eq!(sys.sys_setpgid(0, 0), Ok(0));
            let own = (sys.sys_getpgid(0), sys.sys_getpgid(1));
            let joined = sys.sys_setpgid(1, 1);
            let session = (sys.sys_setsid(), sys.sys_getsid(1));
            (inherited, outsider, own, joined, session)
        })
    });
    let (inherited, outsider, own, joined, session) = got;
    assert_eq!(
        inherited,
        (Ok(0), Ok(0)),
        "the group and session began outside"
    );
    assert_eq!(outsider, Err(LxError::ESRCH), "no number for it in here");
    assert_eq!(
        own,
        (Ok(1), Ok(1)),
        "its own group is 1, asked as 0 or as 1"
    );
    assert_eq!(joined, Ok(0), "setpgid(1, 1) names itself");
    assert_eq!(
        session,
        (Err(LxError::EPERM), Ok(0)),
        "a group leader may not setsid"
    );
}
