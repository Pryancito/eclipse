//! The two signed arguments of `setpgid(2)` and the pid argument of
//! `getpgid`/`getsid`. All three used to take a `usize`, so the sign a
//! `pid_t` carries was gone before anything looked at it.

use super::{resolve_pid_arg, setpgid_args};
use linux_object::error::LxError;

const ME: u64 = 100;

#[test]
fn a_zero_pid_means_the_caller_and_a_zero_pgid_a_group_of_its_own() {
    assert_eq!(setpgid_args(ME, 0, 0), Ok((ME, ME)));
    assert_eq!(resolve_pid_arg(ME, 0), Ok(ME));
}

#[test]
fn a_zero_pgid_names_the_target_not_the_caller() {
    // `setpgid(child, 0)` makes the CHILD a group leader. Resolving the
    // zero against the caller would have filed the child under the
    // shell's own group instead -- the shell's Ctrl-C would then reach it
    // for as long as it lived.
    assert_eq!(setpgid_args(ME, 42, 0), Ok((42, 42)));
}

/// `if (pgid < 0) return -EINVAL`, and it is the FIRST thing `do_setpgid`
/// does. Read as a `usize` the number arrived sign-extended, so this was
/// `setpgid(0, 0xffff_ffff_ffff_ffff)` returning success: the caller left
/// every real process group, and no signal sent to any group could reach
/// it again.
#[test]
fn a_negative_group_is_refused_instead_of_becoming_a_huge_one() {
    assert_eq!(setpgid_args(ME, 0, -1), Err(LxError::EINVAL));
    assert_eq!(setpgid_args(ME, 0, i32::MIN), Err(LxError::EINVAL));
}

/// And it is refused before the pid is looked at, so a caller cannot tell
/// a bad group from a missing process by which error comes back.
#[test]
fn the_group_is_judged_before_the_process_is_looked_up() {
    assert_eq!(setpgid_args(ME, -7, -1), Err(LxError::EINVAL));
    assert_eq!(setpgid_args(ME, -7, 0), Err(LxError::ESRCH));
}

/// The two halves of the answer are "which process" and "into which
/// group", and they are not the same number.
///
/// Every other case here asks for `pgid == 0`, where the group *is* the
/// target, so the two are equal and swapping them is invisible: the pair
/// came back the wrong way round and passed green. A shell filing a job
/// into an existing job's group -- `setpgid(child, leader)`, which is how
/// a pipeline is built -- is the ordinary call where they differ, and
/// reversing it would make the leader join the new child's group instead.
#[test]
fn the_process_and_the_group_are_not_interchangeable() {
    assert_eq!(setpgid_args(ME, 42, 7), Ok((42, 7)));
    // Including when the caller is the one being moved.
    assert_eq!(setpgid_args(ME, 0, 7), Ok((ME, 7)));
}

/// A negative pid names no process: `find_task_by_vpid` can only fail.
/// It used to name `0xffff_ffff_ffff_ffff`, which no process has either
/// -- but `getpgid(-1)` is meant to say ESRCH, and `setpgid(-1, 0)` would
/// have gone looking for a process to make a group leader.
#[test]
fn a_negative_pid_is_no_process() {
    assert_eq!(resolve_pid_arg(ME, -1), Err(LxError::ESRCH));
    assert_eq!(resolve_pid_arg(ME, i32::MIN), Err(LxError::ESRCH));
    assert_eq!(setpgid_args(ME, -1, 0), Err(LxError::ESRCH));
}

#[test]
fn a_positive_pid_is_itself() {
    assert_eq!(resolve_pid_arg(ME, 1), Ok(1));
    assert_eq!(resolve_pid_arg(ME, i32::MAX), Ok(i32::MAX as u64));
}
