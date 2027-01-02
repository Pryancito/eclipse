//! Objects for Task Management.

use super::*;
use alloc::sync::Arc;

mod exception;
mod ext_type;
mod job;
mod job_policy;
mod process;
mod suspend_token;
mod thread;

pub use {
    self::exception::*, self::job::*, self::job_policy::*, self::process::*,
    self::suspend_token::*, self::thread::*,
};

/// Task (Thread, Process, or Job)
pub trait Task: Sync + Send {
    /// Kill the task. The task do not terminate immediately when killed.
    /// It will terminate after all its children are terminated or some cleanups are finished.
    fn kill(&self);

    /// Suspend the task. Currently only thread or process handles may be suspended.
    fn suspend(&self);

    /// Resume the task
    fn resume(&self);

    /// Get the exceptionate.
    fn exceptionate(&self) -> Arc<Exceptionate>;

    /// Get the debug exceptionate.
    fn debug_exceptionate(&self) -> Arc<Exceptionate>;
}

/// The return code set when a task is killed via zx_task_kill().
///
/// `ZX_TASK_RETCODE_SYSCALL_KILL` in zircon/syscalls/object.h, the first of
/// the kernel's six kill codes: SYSCALL -1024, OOM -1025, POLICY -1026,
/// VDSO -1027, EXCEPTION -1028, CRITICAL_PROCESS -1029. This constant used to
/// be -1028, which is the *exception* code, and both kill paths used it, so
/// `zx_info_process_t.return_code` after a `zx_task_kill` read as a crash and
/// a runner telling "killed by its parent" from "died of a fault" could not.
pub const TASK_RETCODE_SYSCALL_KILL: i64 = -1024;

/// The return code set when a process is killed because an exception went
/// unhandled: `ZX_TASK_RETCODE_EXCEPTION_KILL`, see
/// [`TASK_RETCODE_SYSCALL_KILL`].
pub const TASK_RETCODE_EXCEPTION_KILL: i64 = -1028;

#[cfg(test)]
mod retcode_tests {
    use super::*;

    /// No test compared these by number, only by name, so a code that was
    /// another code's value passed everywhere. These are the numbers in
    /// zircon/syscalls/object.h, and what `zx_object_get_info` hands out.
    #[test]
    fn the_kill_codes_are_zircons_numbers_and_tell_the_two_kills_apart() {
        assert_eq!(
            TASK_RETCODE_SYSCALL_KILL, -1024,
            "ZX_TASK_RETCODE_SYSCALL_KILL"
        );
        assert_eq!(
            TASK_RETCODE_EXCEPTION_KILL, -1028,
            "ZX_TASK_RETCODE_EXCEPTION_KILL"
        );
    }
}
