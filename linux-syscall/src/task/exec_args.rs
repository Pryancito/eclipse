//! The arguments and environment `execve` hands the new program, and when
//! they are too big for it.
//!
//! An `argv` of NULL was `EFAULT` and an empty one `EINVAL`. Linux runs the
//! program with one empty argument in both cases (`do_execveat_common`,
//! since 5.18: "process ... launched with NULL argv: empty string added"),
//! so a program started that way sees `argc == 1` and `argv[0] == ""`
//! instead of not starting at all.
//!
//! One argument longer than `MAX_ARG_STRLEN` (32 pages, its NUL included)
//! was taken, where Linux refuses it with `E2BIG` (`valid_arg_len`); and the
//! total was a quarter of the stack the loader maps whatever `RLIMIT_STACK`
//! said, so a shell that lowered it with `ulimit -s` still got the full
//! amount.

use super::*;
use kernel_hal::user::ArgBudget;
use linux_object::process::{LinuxProcess, RLIMIT_STACK, RLIM_INFINITY};

/// `MAX_ARG_STRLEN`: the longest one argument or environment string may be,
/// its NUL included.
pub(super) const MAX_ARG_STRLEN: usize = 32 * PAGE_SIZE;

/// `ARG_MAX` in Linux's own sense: what the strings may take however low
/// `RLIMIT_STACK` is.
const ARG_FLOOR: usize = 32 * PAGE_SIZE;

/// `_STK_LIM / 4 * 3`: what the strings may take however high
/// `RLIMIT_STACK` is.
const ARG_CEILING: usize = 6 << 20;

/// `argv` as the new program gets it: what the caller passed, or one empty
/// string when that is no argument at all.
///
/// The array itself is read by the caller, through
/// [`Syscall::read_cstring_array`](crate::Syscall::read_cstring_array),
/// which asks the process how wide one of its pointers is. This is only the
/// rule about an empty `argv`, which is Linux's: a program always gets an
/// `argv[0]`, even when it was given none.
pub(super) fn argv_or_empty(mut args: Vec<String>) -> Vec<String> {
    if args.is_empty() {
        args.push(String::new());
    }
    args
}

/// How many bytes of strings and pointers an exec may hand the new program
/// with `RLIMIT_STACK` at `stack_limit`: a quarter of it, within
/// `[ARG_FLOOR, ARG_CEILING]` (`bprm_stack_limits`), and never more than the
/// stack the loader maps can hold ([`ARG_MAX`]).
pub(super) fn arg_limit(stack_limit: u64) -> usize {
    let quarter = if stack_limit == RLIM_INFINITY {
        ARG_CEILING
    } else {
        usize::try_from(stack_limit / 4).unwrap_or(ARG_CEILING)
    };
    quarter.clamp(ARG_FLOOR, ARG_CEILING).min(ARG_MAX)
}

/// `E2BIG` when one string is longer than [`MAX_ARG_STRLEN`] or all of them
/// -- the file name, the arguments and the environment, each with its NUL,
/// and a pointer for each argument and variable -- take more than `limit`.
pub(super) fn check_arg_sizes(
    filename: &str,
    args: &[String],
    envs: &[String],
    limit: usize,
    pointer_size: usize,
) -> LxResult<()> {
    let strings = || core::iter::once(filename).chain(args.iter().chain(envs).map(String::as_str));
    if strings().any(|s| s.len() + 1 > MAX_ARG_STRLEN) {
        return Err(LxError::E2BIG);
    }
    let pointers = (args.len() + envs.len()) * pointer_size;
    let bytes: usize = strings().map(|s| s.len() + 1).sum::<usize>() + pointers;
    if bytes > limit {
        return Err(LxError::E2BIG);
    }
    Ok(())
}

/// [`check_arg_sizes`] against `proc`'s `RLIMIT_STACK`.
pub(super) fn check_exec_args(
    proc: &LinuxProcess,
    filename: &str,
    args: &[String],
    envs: &[String],
) -> LxResult<()> {
    let stack = proc.rlimit(RLIMIT_STACK, None, false)?.cur;
    check_arg_sizes(
        filename,
        args,
        envs,
        arg_limit(stack),
        pointer_size(proc.abi()),
    )
}

/// What `argv` and `envp` may copy between them once `filename` is counted:
/// [`MAX_ARG_STRLEN`] a string, and what `RLIMIT_STACK` leaves of
/// [`arg_limit`] after the name and its NUL.
///
/// It is spent while the arrays are copied, so an over-long list is `E2BIG`
/// at the first string that does not fit instead of after the kernel has
/// allocated for all of them. [`check_exec_args`] still runs on what was
/// copied: it counts the empty `argv[0]` [`argv_or_empty`] adds, and the
/// name itself when that alone is too long.
pub(super) fn arg_budget(proc: &LinuxProcess, filename: &str) -> LxResult<ArgBudget> {
    let stack = proc.rlimit(RLIMIT_STACK, None, false)?.cur;
    Ok(budget_for(arg_limit(stack), filename))
}

/// [`arg_budget`] for a limit already worked out.
pub(super) fn budget_for(limit: usize, filename: &str) -> ArgBudget {
    ArgBudget {
        max_str: MAX_ARG_STRLEN,
        // The name as the bytes it stands for, as `bprm->filename` counts.
        left: limit.saturating_sub(kernel_hal::user_path::path_byte_len(filename) + 1),
    }
}

/// What one pointer of `argv` and `envp` costs the limit: the kernel's own
/// `sizeof(void *)`, for every ABI.
///
/// Linux counts it in `bprm_stack_limits` (`fs/exec.c`), which
/// `do_execveat_common` runs before any binfmt has looked at the image:
/// `ptr_size = (max(argc, 1) + envc) * sizeof(void *)`, eight on a 64-bit
/// kernel even for a compat caller or a 32-bit image. This used to count
/// four for a 32-bit process, the width the loader writes, and so took
/// argument lists Linux refuses with `E2BIG`. The `abi` stays in the
/// signature so the call site says whose exec it is.
pub(super) fn pointer_size(_abi: linux_object::process::Abi) -> usize {
    size_of::<usize>()
}

/// The most `argv` text one `EXECVE[...]` log line carries.
///
/// The ring truncates a line to 512 bytes anyway; formatting the whole
/// `argv` first (up to 6 MiB, see [`ARG_CEILING`]) only to throw nearly all
/// of it away cost a large allocation and a copy on every exec.
pub(super) const ARGV_LOG_CAP: usize = 480;

/// `argv` as `{:?}` would print it (but with `\x20` for a space in an
/// argument), cut at [`ARGV_LOG_CAP`] bytes and ending
/// with how many arguments there were when it is cut. Never formats more
/// than the cap, however long the arguments are.
pub(super) fn argv_for_log(args: &[String]) -> String {
    use core::fmt::Write;
    /// A sink that takes [`ARGV_LOG_CAP`] bytes and then refuses.
    struct Capped(String);
    impl Write for Capped {
        fn write_str(&mut self, s: &str) -> core::fmt::Result {
            let room = ARGV_LOG_CAP - self.0.len();
            if s.len() <= room {
                self.0.push_str(s);
                return Ok(());
            }
            let mut cut = room;
            while !s.is_char_boundary(cut) {
                cut -= 1;
            }
            self.0.push_str(&s[..cut]);
            Err(core::fmt::Error)
        }
    }
    /// Each argument's spaces as `\x20`, so that the line never carries
    /// the words of an argument as the words of a message: `dmesg | grep -c
    /// "kernel BUG"` (xfstests' check for a kernel bug) found the `grep`'s
    /// own exec line and counted it.
    struct NoSpaces<'a>(&'a mut Capped);
    impl Write for NoSpaces<'_> {
        fn write_str(&mut self, s: &str) -> core::fmt::Result {
            for (i, piece) in s.split(' ').enumerate() {
                if i > 0 {
                    self.0.write_str("\\x20")?;
                }
                self.0.write_str(piece)?;
            }
            Ok(())
        }
    }
    let mut out = Capped(String::with_capacity(ARGV_LOG_CAP + 32));
    let whole = (|| {
        out.write_str("[")?;
        for (i, arg) in args.iter().enumerate() {
            if i > 0 {
                out.write_str(", ")?;
            }
            write!(NoSpaces(&mut out), "{:?}", arg)?;
        }
        out.write_str("]")
    })();
    if whole.is_ok() {
        return out.0;
    }
    let mut line = out.0;
    let _ = write!(line, "... ({} args)", args.len());
    line
}

#[cfg(test)]
mod abi_tests;
#[cfg(test)]
mod tests;

/// Where [`Syscall::exec_path`] takes `argv` and `envp` from.
pub enum ExecArrays {
    /// The caller's own arrays of string pointers.
    User(UserInPtr<UserInPtr<u8>>, UserInPtr<UserInPtr<u8>>),
    /// Strings the kernel made: `call_usermodehelper`'s.
    Kernel(Vec<String>, Vec<String>),
}
