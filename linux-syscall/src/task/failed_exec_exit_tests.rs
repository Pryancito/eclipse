//! A process whose `execve` failed after its address space was gone
//! finished with the literal `139`: `WIFEXITED` with status 139, the
//! shell's number, instead of the death by SIGSEGV Linux gives it.

use super::exit_code_after_failed_exec;
use linux_object::process::wait_status_exited;

#[test]
fn a_failed_exec_is_a_death_by_sigsegv_not_an_exit_139() {
    let status = wait_status_exited(exit_code_after_failed_exec());
    let wifsignaled = (status & 0x7f) != 0 && (status & 0x7f) != 0x7f;
    assert!(wifsignaled, "status {:#x} says WIFEXITED", status);
    assert_eq!(status & 0x7f, 11, "WTERMSIG");
}
