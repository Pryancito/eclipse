//! `/proc/<pid>/syscall`: the system call the leader is blocked in
//! (`proc_pid_syscall`).
//!
//! `running` while it is on a CPU; otherwise the number and its arguments
//! and the stack and instruction pointers, or `-1` and the two pointers when
//! it is blocked outside any call (a stop). Only the number is kept per
//! thread here, so the arguments and pointers read 0. Readers ask for the
//! first field: whether it is running, and in which call it sleeps.

use super::*;

/// Its slot in the process's inode numbers.
pub(super) const PID_SYSCALL_SLOT: usize = 44;

pub(super) fn proc_pid_syscall(proc: &Process) -> String {
    let Some(t) = proc_first_thread(proc) else {
        return String::from("running\n");
    };
    let blocked = (t.state() as u32) & 0xff == ThreadState::Blocked as u32;
    match (blocked, t.current_syscall()) {
        (false, _) => String::from("running\n"),
        (true, Some(nr)) => {
            alloc::format!("{nr} 0x0 0x0 0x0 0x0 0x0 0x0 0x0 0x0\n")
        }
        (true, None) => String::from("-1 0x0 0x0\n"),
    }
}
