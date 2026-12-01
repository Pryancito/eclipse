//! The two out-pointers of `waitid(2)`. The fifth argument, `struct
//! rusage *`, was never read by the dispatcher, so `waitid` could not
//! report a child's CPU time; and `infop` was written only when a child
//! was found, so a `WNOHANG` that found nothing handed the caller back
//! whatever the previous call had left there.

use super::*;
use linux_object::process::ChildCpu;
use linux_object::signal::Signal as LinuxSignal;

fn word(info: &SigInfo, at: usize) -> i32 {
    let b = info.as_bytes();
    i32::from_ne_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

/// `sys_waitid` in `kernel/exit.c` writes `si_signo`, `si_errno`,
/// `si_code`, `si_pid`, `si_uid` and `si_status` whatever
/// `kernel_waitid` found; when it found nothing they are all zero, and
/// `si_pid == 0` is how `waitid(2)` says to tell.
#[test]
fn nothing_found_zeroes_infop_and_leaves_rusage_alone() {
    let report = waitid_report(None);
    assert!(report.info.as_bytes().iter().all(|&b| b == 0));
    assert_eq!(word(&report.info, 16), 0, "si_pid");
    assert!(report.rusage.is_none());
}

/// A child found is a `SIGCHLD` `siginfo_t` with its pid where glibc
/// reads `si_pid`, and its CPU time, context switches, minor faults and
/// peak resident size in the `rusage`.
#[test]
fn a_reported_child_carries_its_pid_and_its_cpu_time() {
    let cpu = ChildCpu {
        utime_ns: 1_500_000_000,
        stime_ns: 250_000,
        voluntary_switches: 26,
        involuntary_switches: 3,
        minor_faults: 1_027,
        max_rss_bytes: 1_572 * 1024,
    };
    let report = waitid_report(Some((4242, 1000, 7 << 8, cpu)));
    assert_eq!(report.info.signo, LinuxSignal::SIGCHLD as i32);
    assert_eq!(word(&report.info, 16), 4242, "si_pid");
    assert_eq!(word(&report.info, 20), 1000, "si_uid");
    assert_eq!(word(&report.info, 24), 7, "si_status");
    let rusage = report.rusage.expect("a child was reported");
    assert_eq!((rusage.utime.sec, rusage.utime.usec), (1, 500_000));
    assert_eq!((rusage.stime.sec, rusage.stime.usec), (0, 250));
    assert_eq!((rusage.nvcsw, rusage.nivcsw), (26, 3));
    assert_eq!(rusage.minflt, 1_027);
    assert_eq!(rusage.maxrss, 1_572, "in kB");
}

/// The same struct `wait4` writes: `time(1)` over either call agrees.
#[test]
fn waitid_and_wait4_hand_out_the_same_rusage() {
    let cpu = ChildCpu {
        utime_ns: 3_000_000_000,
        stime_ns: 2_000_000_000,
        ..Default::default()
    };
    let via_wait4 = child_rusage(cpu);
    let via_waitid = waitid_report(Some((1, 0, 0, cpu))).rusage.unwrap();
    assert_eq!(via_wait4.utime.sec, via_waitid.utime.sec);
    assert_eq!(via_wait4.stime.sec, via_waitid.stime.sec);
    assert_eq!(via_wait4.stime.sec, 2);
}
