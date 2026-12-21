//! The descriptor limit at each of the three doors into the fd table, and
//! the per-descriptor `FD_CLOEXEC` flag.
//!
//! `RLIMIT_NOFILE` is the one limit this kernel enforces, and it is enforced
//! in three places that look alike and are not: `insert_file` (the number
//! AND the table size), `add_file_at` (the number the CALLER chose) and
//! `replace_file` (the table size, and only when the table grows). The
//! mutation sweep could take any one of those apart with the suite green --
//! and PulseAudio, which drops its own soft limit to 256 before it does
//! anything else, is the program that finds out.
//!
//! The flag is per DESCRIPTOR and not per description, so `F_SETFD` and
//! `F_GETFD` both have to refuse a descriptor the process does not hold:
//! answering for an absent fd is an `F_GETFD` that reports `0` for a
//! descriptor that was never open.

use super::dup_fd_tests::{a_process, an_open_log, Log};
use super::*;

fn a_file() -> Arc<dyn FileLike> {
    an_open_log(Log::new(), OpenFlags::RDWR)
}

/// `a_process()` with a soft limit of `cur` and nothing open.
fn a_process_limited_to(cur: u64) -> LinuxProcess {
    let proc = a_process();
    proc.rlimit(RLIMIT_NOFILE, Some(RLimit { cur, max: 4096 }), false)
        .expect("lowering the soft limit needs nothing");
    proc
}

/// A number the CALLER chose (`dup2`, `fcntl(F_DUPFD)`) is refused at the
/// limit, which is one PAST the highest descriptor the process may hold.
/// This is the one check `replace_file` does not make, so `add_file_at`
/// makes it: without it a `dup2(fd, 4)` under a limit of 4 installs a
/// descriptor the process is not allowed to have.
#[test]
fn a_caller_chosen_number_at_the_limit_is_emfile() {
    let proc = a_process_limited_to(4);
    assert_eq!(
        proc.add_file_at(4.into(), a_file()).err(),
        Some(LxError::EMFILE)
    );
    assert_eq!(
        proc.add_file_at(3.into(), a_file()).map(usize::from),
        Ok(3),
        "and the last number under it is allowed"
    );
}

/// `dup2` onto a FREE number is a growth, and the table size is what stops
/// it: `replace_file` is reached with a number the caller chose and no entry
/// under it, and the limit has to be applied there as well as in
/// `insert_file`.
#[test]
fn a_replace_at_a_free_number_with_the_table_full_is_emfile() {
    let proc = a_process_limited_to(2);
    proc.add_file(a_file()).unwrap();
    proc.add_file(a_file()).unwrap();
    assert_eq!(
        proc.replace_file(5.into(), a_file(), false).err(),
        Some(LxError::EMFILE),
        "the table is full and this would make it one bigger"
    );
}

/// And a `dup2` onto an OPEN descriptor is allowed even when the table is
/// over the limit, which is what happens to a process that lowers its own
/// soft limit with descriptors already open: the replace leaves the table
/// the size it was, so there is nothing for the limit to refuse. Linux
/// behaves the same way -- a lowered `RLIMIT_NOFILE` does not close
/// anything, and does not break the descriptors a process already holds.
#[test]
fn a_replace_onto_an_open_descriptor_survives_a_lowered_limit() {
    let proc = a_process_limited_to(4);
    let fds: Vec<FileDesc> = (0..4).map(|_| proc.add_file(a_file()).unwrap()).collect();
    proc.rlimit(RLIMIT_NOFILE, Some(RLimit { cur: 2, max: 4096 }), false)
        .expect("lowering it needs nothing");
    assert!(
        proc.replace_file(fds[0], a_file(), false).is_ok(),
        "four descriptors under a limit of two, and dup2 still works on them"
    );
}

/// The table SIZE is a check of its own, and not a consequence of the
/// number: a process over its lowered limit with a hole below it has a free
/// number the limit allows and no room for another descriptor.
#[test]
fn an_insert_is_refused_by_the_table_size_even_at_a_number_under_the_limit() {
    let proc = a_process_limited_to(4);
    let fds: Vec<FileDesc> = (0..4).map(|_| proc.add_file(a_file()).unwrap()).collect();
    proc.close_file(fds[0]).expect("it is open");
    proc.rlimit(RLIMIT_NOFILE, Some(RLimit { cur: 2, max: 4096 }), false)
        .unwrap();
    assert_eq!(
        proc.add_file(a_file()).err(),
        Some(LxError::EMFILE),
        "descriptor 0 is free and under the limit, and there is no room for it"
    );
}

/// The allocator can hand out a number past the limit when every slot from
/// its start is taken and the table still has holes below, which is why
/// `insert_file` refuses the NUMBER as well as the table size: a
/// `fcntl(F_DUPFD, 1000)` otherwise installs a descriptor at 1000 under a
/// limit of 8.
#[test]
fn a_number_past_the_limit_is_refused_even_with_room_in_the_table() {
    let proc = a_process_limited_to(8);
    assert_eq!(
        proc.add_file_from_cloexec(a_file(), false, 1000).err(),
        Some(LxError::EMFILE),
        "there is room in the table, and 1000 is not a number it may hold"
    );
    assert_eq!(
        proc.add_file_from_cloexec(a_file(), false, 5)
            .map(usize::from),
        Ok(5),
        "a start inside the limit is served from there"
    );
}

/// `fcntl(F_DUPFD)` searches from the number it was given, and not from
/// zero: a `F_DUPFD` with a start is a request for a descriptor at or above
/// it, which is how a shell moves a descriptor out of the way of 0, 1 and 2.
#[test]
fn a_duplicate_with_a_start_is_served_from_that_start() {
    let proc = a_process();
    assert_eq!(
        proc.add_file_from_cloexec(a_file(), false, 7)
            .map(usize::from),
        Ok(7)
    );
}

/// `F_SETFD` and `F_GETFD` on a descriptor the process does not hold are
/// `EBADF`. A `F_GETFD` that answered would report "not close-on-exec" for a
/// descriptor that is not open at all.
#[test]
fn the_close_on_exec_flag_of_an_absent_descriptor_is_ebadf() {
    let proc = a_process();
    assert_eq!(proc.fd_cloexec(3.into()).err(), Some(LxError::EBADF));
    assert_eq!(
        proc.set_fd_cloexec(3.into(), true).err(),
        Some(LxError::EBADF)
    );
    let fd = proc.add_file(a_file()).unwrap();
    assert_eq!(proc.fd_cloexec(fd), Ok(false));
}

/// And `F_SETFD` CLEARS it as well as setting it: a flag that could only be
/// set leaves a descriptor the process asked to keep across `execve` closed
/// by it.
#[test]
fn clearing_the_close_on_exec_flag_clears_it() {
    let proc = a_process();
    let fd = proc.add_file_cloexec(a_file(), true).unwrap();
    assert_eq!(proc.fd_cloexec(fd), Ok(true));
    proc.set_fd_cloexec(fd, false).expect("it is open");
    assert_eq!(proc.fd_cloexec(fd), Ok(false));
}

/// The limit this kernel enforces is the one of `RLIMIT_NOFILE`, and not of
/// whatever other resource sits next to it in the table.
#[test]
fn the_file_limit_is_the_nofile_row() {
    let proc = a_process();
    proc.rlimit(RLIMIT_NOFILE, Some(RLimit { cur: 64, max: 64 }), false)
        .unwrap();
    proc.rlimit(RLIMIT_NPROC, Some(RLimit { cur: 7, max: 7 }), false)
        .unwrap();
    assert_eq!(proc.file_limit(), RLimit { cur: 64, max: 64 });
}

/// A futex is a word in the process's memory and the table is asked for one
/// by address: address 0 and an address that is not four-byte aligned are
/// not words, and handing one out is a dereference that faults or is
/// undefined behaviour.
#[test]
fn a_futex_is_refused_at_null_and_at_a_misaligned_address() {
    let proc = a_process();
    assert!(proc.get_futex(0).is_none(), "null");
    assert!(proc.get_futex(2).is_none(), "misaligned for an i32");
    assert!(proc.get_futex(4).is_some(), "aligned and not null");
}
