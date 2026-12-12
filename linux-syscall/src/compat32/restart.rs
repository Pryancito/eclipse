//! Making a 32-bit process's syscall again after a signal cut it short.
//!
//! The rules of which calls are made again ([`crate::restarts_after_stop`]
//! and the rest) speak the native numbering, and a 32-bit process does not:
//! its `read` is 3, which natively is `close`. So the loader asks
//! [`restart_view`] what the call is in native terms, and puts back in `eax`
//! what [`restart_number32`] says: the i386 number it was made with, or
//! i386's own `restart_syscall` -- 0, not the native 219 -- for a relative
//! sleep.
//!
//! The calls i386 has to itself are given the native call they are: `waitpid`
//! is `wait4`, `fcntl`/`fcntl64` are `fcntl` (with `F_SETLKW64` the
//! `F_SETLKW` it is), the `*_time64` waits are their native twins with the
//! same registers. `socketcall` and `ipc` keep their real arguments in
//! memory and are not made again: they come back `EINTR`, as before.

use super::time64::{
    I386_CLOCK_NANOSLEEP_TIME64, I386_FUTEX_TIME64, I386_MQ_TIMEDRECEIVE_TIME64,
    I386_MQ_TIMEDSEND_TIME64, I386_PPOLL_TIME64, I386_PSELECT6_TIME64,
};
use super::{
    native_number, I386_FCNTL, I386_FCNTL64, I386_PREAD64, I386_PREADV, I386_PWRITE64,
    I386_PWRITEV, I386_WAITPID,
};
use crate::Sys;

/// i386's `__NR_restart_syscall`.
pub const I386_RESTART_SYSCALL: u32 = 0;

/// `F_SETLKW64`, which waits as `F_SETLKW` does.
const F_SETLKW64: usize = 14;

/// The native number and arguments the restart rules should be asked about
/// for the i386 call `num` made with `args`, or `None` for a call that is
/// never made again.
pub fn restart_view(num: u32, args: &[usize; 6]) -> Option<(u32, [usize; 6])> {
    let mut args = *args;
    let native = match num {
        I386_WAITPID => Sys::WAIT4,
        I386_FCNTL | I386_FCNTL64 => {
            if args[1] == F_SETLKW64 {
                args[1] = crate::file::F_SETLKW;
            }
            Sys::FCNTL
        }
        I386_PREAD64 => Sys::PREAD64,
        I386_PWRITE64 => Sys::PWRITE64,
        I386_PREADV => Sys::PREADV,
        I386_PWRITEV => Sys::PWRITEV,
        I386_CLOCK_NANOSLEEP_TIME64 => Sys::CLOCK_NANOSLEEP,
        I386_FUTEX_TIME64 => Sys::FUTEX,
        I386_PPOLL_TIME64 => Sys::PPOLL,
        I386_PSELECT6_TIME64 => Sys::PSELECT6,
        I386_MQ_TIMEDSEND_TIME64 => Sys::MQ_TIMEDSEND,
        I386_MQ_TIMEDRECEIVE_TIME64 => Sys::MQ_TIMEDRECEIVE,
        _ => return native_number(num).map(|n| (n, args)),
    };
    Some((native as u32, args))
}

/// The i386 number that makes the call again: `num` itself, unless the
/// native rules turn `native` into `restart_syscall`
/// ([`crate::restart_number`]), which i386 numbers 0.
pub fn restart_number32(num: u32, native: u32, native_args: &[usize; 6]) -> u32 {
    let again = crate::restart_number(native, native_args);
    if again == native {
        num
    } else if again == Sys::RESTART_SYSCALL as u32 {
        I386_RESTART_SYSCALL
    } else {
        // No other substitution exists; if one ever does, it has no i386
        // spelling here, so make the call as it was made.
        num
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const I386_READ: u32 = 3;
    const I386_NANOSLEEP: u32 = 162;
    const I386_CLOCK_NANOSLEEP: u32 = 267;
    const I386_SOCKETCALL: u32 = 102;
    const TIMER_ABSTIME: usize = 1;

    fn after_handler(num: u32, args: [usize; 6]) -> bool {
        restart_view(num, &args).is_some_and(|(n, a)| crate::restarts_after_handler(n, &a))
    }

    /// An i386 `read` is restarted as a read, not as the native 3 (`close`).
    #[test]
    fn the_rules_are_asked_in_native_numbers() {
        assert_eq!(
            restart_view(I386_READ, &[0; 6]).unwrap().0,
            Sys::READ as u32
        );
        assert!(after_handler(I386_READ, [0; 6]));
        assert!(after_handler(I386_WAITPID, [0; 6]), "waitpid is wait4");
        assert!(after_handler(I386_FCNTL64, [3, 7, 0, 0, 0, 0]), "F_SETLKW");
        assert!(
            after_handler(I386_FCNTL64, [3, 14, 0, 0, 0, 0]),
            "F_SETLKW64"
        );
        assert!(
            !after_handler(I386_FCNTL64, [3, 13, 0, 0, 0, 0]),
            "F_SETLK64"
        );
        assert!(restart_view(I386_SOCKETCALL, &[0; 6]).is_none());
    }

    /// A relative sleep goes on as i386's `restart_syscall`, 0, which the
    /// i386 table maps to the native one; anything else as itself.
    #[test]
    fn a_relative_sleep_is_made_again_as_i386_restart_syscall() {
        let sleep = |num: u32, args: [usize; 6]| {
            let (native, args) = restart_view(num, &args).unwrap();
            restart_number32(num, native, &args)
        };
        assert_eq!(sleep(I386_NANOSLEEP, [0; 6]), I386_RESTART_SYSCALL);
        assert_eq!(sleep(I386_CLOCK_NANOSLEEP, [0; 6]), I386_RESTART_SYSCALL);
        assert_eq!(
            sleep(I386_CLOCK_NANOSLEEP_TIME64, [0; 6]),
            I386_RESTART_SYSCALL
        );
        let abs = [0, TIMER_ABSTIME, 0, 0, 0, 0];
        assert_eq!(sleep(I386_CLOCK_NANOSLEEP, abs), I386_CLOCK_NANOSLEEP);
        assert_eq!(sleep(I386_READ, [0; 6]), I386_READ);
        assert_eq!(
            native_number(I386_RESTART_SYSCALL),
            Some(Sys::RESTART_SYSCALL as u32)
        );
        assert_eq!(sleep(I386_RESTART_SYSCALL, [0; 6]), I386_RESTART_SYSCALL);
    }
}
