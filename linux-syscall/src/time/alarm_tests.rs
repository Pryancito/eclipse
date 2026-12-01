//! `alarm(unsigned int)`: only the low 32 bits of the register are the
//! caller's. A raw `syscall(SYS_alarm, -1L)` used to overflow the deadline
//! while the itimer lock was held and halt the machine.

use super::*;
use crate::on_a_thread::on_a_thread;
use alloc::boxed::Box;
use linux_object::process::LinuxProcess;
use rcore_fs_ramfs::RamFS;

#[test]
fn an_alarm_with_the_upper_half_set_takes_the_low_32_bits() {
    let proc = Process::create_with_fixed_id_ext(
        &ROOT_JOB,
        51_977,
        "alarm",
        LinuxProcess::new(RamFS::new(), 0),
    )
    .unwrap();
    let got = on_a_thread(&proc, |sys| {
        Box::pin(async move {
            // Low half 0xffff_ffff: an alarm about 136 years away, not a panic.
            let first = sys.sys_alarm(usize::MAX);
            // Asking again cancels it and answers what was left of it.
            let second = sys.sys_alarm(0);
            // Upper half only: the low 32 bits are 0, so this cancels.
            let third = sys.sys_alarm(1usize << 32);
            (first, second, third)
        })
    });
    assert_eq!(got.0, Ok(0));
    let left = got.1.unwrap();
    assert!(left >= u32::MAX as usize - 5, "left {}", left);
    assert_eq!(got.2, Ok(0));
}
