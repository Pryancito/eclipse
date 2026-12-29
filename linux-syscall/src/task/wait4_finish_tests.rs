//! `wait4(2)`'s out-pointers when `WNOHANG` finds nothing.

use super::*;
use linux_object::process::ChildCpu;

/// Nothing found is 0 and both out-pointers untouched: the status the
/// caller kept there stays.
#[test]
fn nothing_found_leaves_the_status_and_the_rusage_alone() {
    let mut status: i32 = 0x1234;
    let mut rusage = RUsage::default();
    rusage.utime.sec = 9;
    let ws = UserOutPtr::from(&mut status as *mut i32 as usize);
    let ru = UserOutPtr::from(&mut rusage as *mut RUsage as usize);
    assert_eq!(wait4_finish(ws, ru, None, false), Ok(0));
    assert_eq!(status, 0x1234, "the status the caller kept");
    assert_eq!(rusage.utime.sec, 9);
    // Null pointers are fine either way.
    assert_eq!(
        wait4_finish(UserOutPtr::from(0), UserOutPtr::from(0), None, false),
        Ok(0)
    );
}

/// A child found is its pid, its status and its CPU time.
#[test]
fn a_child_found_is_its_pid_with_status_and_cpu_time_written() {
    let mut status: i32 = 0x1234;
    let mut rusage = RUsage::default();
    let ws = UserOutPtr::from(&mut status as *mut i32 as usize);
    let ru = UserOutPtr::from(&mut rusage as *mut RUsage as usize);
    let cpu = ChildCpu {
        utime_ns: 1_500_000_000,
        stime_ns: 250_000,
        ..Default::default()
    };
    assert_eq!(
        wait4_finish(ws, ru, Some((4242, 7 << 8, cpu)), false),
        Ok(4242)
    );
    assert_eq!(status, 7 << 8);
    assert_eq!((rusage.utime.sec, rusage.utime.usec), (1, 500_000));
    assert_eq!((rusage.stime.sec, rusage.stime.usec), (0, 250));
    // With null pointers the pid still comes back.
    let cpu = ChildCpu {
        utime_ns: 0,
        stime_ns: 0,
        ..Default::default()
    };
    assert_eq!(
        wait4_finish(
            UserOutPtr::from(0),
            UserOutPtr::from(0),
            Some((5, 0, cpu)),
            false
        ),
        Ok(5)
    );
}
