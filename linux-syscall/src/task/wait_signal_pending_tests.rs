//! A wait with a signal pending reports a child that is there to report
//! before it answers `EINTR` (#3518, from what LTP's `clone301` found).
//!
//! `do_wait` scans the children first and looks at `signal_pending` only
//! when the scan found nothing, so a child that died, with its exit signal
//! still pending at the parent, is reported. The wait here asked the
//! signals first and gave `EINTR` with the zombie right there.
//!
//! Fixed pids live in 63_73x here.

use super::*;
use crate::on_a_thread::on_a_thread;
use alloc::boxed::Box;
use linux_object::process::ProcessExt;
use linux_object::signal::{
    SigInfo, Signal as LinuxSignal, SignalAction, SignalActionFlags, SignalCode, Sigset,
};
use rcore_fs_ramfs::RamFS;
use zircon_object::task::ROOT_JOB;

/// A process whose `SIGUSR1` has a handler, so a pending one would end a
/// wait with `EINTR` and not the process.
fn a_parent(pid: KoID) -> Arc<Process> {
    let lp = LinuxProcess::new(RamFS::new(), 0);
    let proc = Process::create_with_fixed_id_ext(&ROOT_JOB, pid, "waiter", lp).unwrap();
    proc.linux().set_signal_action(
        LinuxSignal::SIGUSR1,
        SignalAction {
            handler: 0x1000,
            flags: SignalActionFlags::empty(),
            restorer: 0,
            mask: Sigset::default(),
        },
    );
    proc
}

fn a_zombie_child(parent: &Arc<Process>, code: i64) -> KoID {
    let child = Process::fork_from(parent).unwrap();
    Thread::create_linux(&child).unwrap();
    let pid = child.id();
    child.exit(code);
    pid
}

/// `SIGUSR1` pending at the calling thread.
fn pend_a_signal(sys: &Syscall<'_>) {
    sys.thread.lock_linux().queue_signal(
        LinuxSignal::SIGUSR1,
        Some(SigInfo::from_user(
            LinuxSignal::SIGUSR1,
            1,
            0,
            SignalCode::USER,
        )),
    );
}

#[test]
fn wait4_of_a_pid_reports_the_zombie_despite_a_pending_signal() {
    let parent = a_parent(63_730);
    let pid = a_zombie_child(&parent, 3);
    let (got, status) = on_a_thread(&parent, move |sys| {
        Box::pin(async move {
            pend_a_signal(sys);
            let mut status = 0i32;
            let got = sys
                .sys_wait4(
                    pid as i32,
                    (&mut status as *mut i32 as usize).into(),
                    0,
                    0usize.into(),
                )
                .await;
            (got, status)
        })
    });
    assert_eq!(got, Ok(pid as usize), "reported, not EINTR");
    assert_eq!(status, 3 << 8, "exited with 3");
}

#[test]
fn wait4_of_any_child_reports_the_zombie_despite_a_pending_signal() {
    let parent = a_parent(63_732);
    let pid = a_zombie_child(&parent, 5);
    let (got, again) = on_a_thread(&parent, move |sys| {
        Box::pin(async move {
            pend_a_signal(sys);
            let got = sys.sys_wait4(-1, 0usize.into(), 0, 0usize.into()).await;
            // With nobody left to report, the signal ends the wait. A child
            // that is still running keeps it from being `ECHILD`.
            let live = Process::fork_from(sys.zircon_process()).unwrap();
            Thread::create_linux(&live).unwrap();
            let again = sys.sys_wait4(-1, 0usize.into(), 0, 0usize.into()).await;
            (got, again)
        })
    });
    assert_eq!(got, Ok(pid as usize), "reported, not EINTR");
    assert_eq!(again, Err(LxError::EINTR), "nothing to report: the signal");
}
