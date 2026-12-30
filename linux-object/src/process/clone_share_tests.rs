//! What a `clone` without `CLONE_THREAD` shares instead of copying: the
//! memory's bookkeeping ([`mm_share`]), the descriptor table and the signal
//! handlers ([`clone_share`]), the root, working directory and umask
//! ([`fs_share`]). Each half of each: shared while shared, and the copy
//! after the call that ends the sharing (`execve`, `unshare`, the end).
//!
//! Fixed pids live in 95_7xx here.

use super::*;
use crate::fs::OpenFlags;
use crate::signal::SignalAction;
use rcore_fs_ramfs::RamFS;

fn a_process(pid: KoID) -> Arc<Process> {
    Process::create_with_fixed_id_ext(&ROOT_JOB, pid, "share", LinuxProcess::new(RamFS::new(), 0))
        .unwrap()
}

fn a_file() -> Arc<dyn FileLike> {
    crate::fs::Inotify::new(OpenFlags::empty()) as Arc<dyn FileLike>
}

/// `clone(CLONE_VM)` (and `vfork`) runs in the parent's memory, so it has
/// the parent's break, mmap lock and private futexes: a child that moved
/// the break left the parent's behind, and a `CLONE_CHILD_CLEARTID` wake of
/// the child never reached a parent waiting on that word.
#[test]
fn a_child_in_the_parents_memory_has_its_break_and_its_futexes() {
    let parent = a_process(95_701);
    parent.linux().set_brk(0x4000_0000);
    let child = Process::vfork_from(&parent).unwrap();
    assert!(child.linux().shares_mm_with(parent.linux()));
    assert_eq!(child.linux().brk(), 0x4000_0000);
    child.linux().set_brk(0x4010_0000);
    child.linux().set_mapped_brk(0x4020_0000);
    assert_eq!(parent.linux().brk(), 0x4010_0000);
    assert_eq!(parent.linux().mapped_brk(), 0x4020_0000);
    let a = child.linux().get_futex(0x1000).unwrap();
    let b = parent.linux().get_futex(0x1000).unwrap();
    assert!(Arc::ptr_eq(&a, &b), "one word, one futex");
}

/// A `fork` child has a copy: the break where the parent's was (the heap is
/// there in the copy) and moving on its own, and futexes of its own.
#[test]
fn a_forked_child_has_a_copy() {
    let parent = a_process(95_703);
    parent.linux().set_brk(0x4000_0000);
    parent.linux().set_mapped_brk(0x4010_0000);
    let child = Process::fork_from(&parent).unwrap();
    assert!(!child.linux().shares_mm_with(parent.linux()));
    assert_eq!(child.linux().brk(), 0x4000_0000);
    assert_eq!(child.linux().mapped_brk(), 0x4010_0000);
    child.linux().set_brk(0x5000_0000);
    assert_eq!(parent.linux().brk(), 0x4000_0000);
    let a = child.linux().get_futex(0x1000).unwrap();
    let b = parent.linux().get_futex(0x1000).unwrap();
    assert!(!Arc::ptr_eq(&a, &b));
}

/// `execve` leaves a shared memory for one of its own (`exec_mmap`), and
/// its bookkeeping with it; the parent keeps its own.
#[test]
fn an_exec_leaves_the_shared_bookkeeping_to_the_other() {
    let parent = a_process(95_705);
    parent.linux().set_brk(0x4000_0000);
    let child = Process::vfork_from(&parent).unwrap();
    child.linux().unshare_mm();
    assert!(!child.linux().shares_mm_with(parent.linux()));
    child.linux().set_brk(0x7000_0000);
    assert_eq!(parent.linux().brk(), 0x4000_0000);
    // And a process alone in its memory keeps it: nothing to leave.
    let mm = parent.linux().mm();
    drop(mm);
    parent.linux().unshare_mm();
    assert_eq!(parent.linux().brk(), 0x4000_0000);
}

/// An ended process lets go of its share; the other one keeps the futexes.
#[test]
fn the_end_of_one_leaves_the_memory_to_the_other() {
    let parent = a_process(95_707);
    let child = Process::vfork_from(&parent).unwrap();
    let futex = parent.linux().get_futex(0x2000).unwrap();
    drop(child.linux().release_mm());
    assert!(child.linux().get_futex(0x2000).is_none(), "it has ended");
    assert!(Arc::ptr_eq(
        &futex,
        &parent.linux().get_futex(0x2000).unwrap()
    ));
}

/// `CLONE_FILES`: one table. A descriptor one opens the other has, and one
/// it closes the other has not.
#[test]
fn a_shared_table_is_one_table() {
    let parent = a_process(95_711);
    let child = Process::fork_from(&parent).unwrap();
    child.linux().share_files_of(parent.linux());
    assert!(child.linux().shares_files() && parent.linux().shares_files());
    let fd = child.linux().add_file(a_file()).unwrap();
    assert!(parent.linux().get_file_like(fd).is_ok());
    // The next number is taken in both: the two cannot hand one out twice.
    let next = parent.linux().add_file(a_file()).unwrap();
    assert_ne!(fd, next);
    parent.linux().close_file(fd).unwrap();
    assert_eq!(child.linux().get_file_like(fd).err(), Some(LxError::EBADF));
}

/// A `fork` copies the table: the two go their own ways.
#[test]
fn a_forked_table_is_a_copy() {
    let parent = a_process(95_713);
    let child = Process::fork_from(&parent).unwrap();
    assert!(!child.linux().shares_files());
    let fd = child.linux().add_file(a_file()).unwrap();
    assert_eq!(parent.linux().get_file_like(fd).err(), Some(LxError::EBADF));
}

/// `execve` copies a shared table before its close-on-exec sweep
/// (`unshare_files`): the descriptor it closes is closed in the copy only.
#[test]
fn an_exec_sweeps_a_copy_of_a_shared_table() {
    let parent = a_process(95_715);
    let child = Process::fork_from(&parent).unwrap();
    child.linux().share_files_of(parent.linux());
    let fd = parent.linux().add_file_cloexec(a_file(), true).unwrap();
    child.linux().remove_cloexec_files();
    assert!(!child.linux().shares_files());
    assert!(child.linux().get_file_like(fd).is_err());
    assert!(
        parent.linux().get_file_like(fd).is_ok(),
        "the other process's descriptor is not this exec's to close"
    );
}

/// The end of one process sharing a table leaves the table to the other;
/// the last one empties it.
#[test]
fn the_end_of_one_leaves_the_table_to_the_other() {
    let parent = a_process(95_717);
    let child = Process::fork_from(&parent).unwrap();
    child.linux().share_files_of(parent.linux());
    let fd = parent.linux().add_file(a_file()).unwrap();
    let gone = fd_table::release(&mut child.linux().inner.lock().fds);
    assert!(gone.is_none(), "the parent still holds it");
    assert!(parent.linux().get_file_like(fd).is_ok());
    assert_eq!(child.linux().fd_count(), 0);
    let gone = fd_table::release(&mut parent.linux().inner.lock().fds);
    assert!(
        gone.is_some_and(|files| files.contains_key(&fd)),
        "the last one empties it"
    );
}

/// `unshare(CLONE_FILES)` gives the caller a copy.
#[test]
fn unshare_files_gives_a_copy() {
    let parent = a_process(95_719);
    let child = Process::fork_from(&parent).unwrap();
    child.linux().share_files_of(parent.linux());
    let fd = parent.linux().add_file(a_file()).unwrap();
    child.linux().unshare_files().unwrap();
    assert!(child.linux().get_file_like(fd).is_ok(), "a copy, not empty");
    parent.linux().close_file(fd).unwrap();
    assert!(child.linux().get_file_like(fd).is_ok());
}

fn a_handler(at: usize) -> SignalAction {
    SignalAction {
        handler: at,
        ..Default::default()
    }
}

/// `CLONE_SIGHAND`: one table of handlers; `execve` copies it before it
/// resets the caught ones (`unshare_sighand`).
#[test]
fn shared_handlers_are_one_table_until_an_exec() {
    let parent = a_process(95_721);
    let child = Process::fork_from(&parent).unwrap();
    child.linux().share_signal_actions_of(parent.linux());
    assert!(parent.linux().shares_signal_actions());
    child
        .linux()
        .set_signal_action(LinuxSignal::SIGUSR1, a_handler(0x40_1000));
    assert_eq!(
        parent.linux().signal_action(LinuxSignal::SIGUSR1).handler,
        0x40_1000
    );
    child.linux().reset_signal_actions_for_exec();
    assert!(!parent.linux().shares_signal_actions());
    assert_eq!(
        parent.linux().signal_action(LinuxSignal::SIGUSR1).handler,
        0x40_1000,
        "the exec resets the child's handlers, not the parent's"
    );
    assert_ne!(
        child.linux().signal_action(LinuxSignal::SIGUSR1).handler,
        0x40_1000
    );
}

/// A `fork` copies the handlers.
#[test]
fn forked_handlers_are_a_copy() {
    let parent = a_process(95_723);
    let child = Process::fork_from(&parent).unwrap();
    child
        .linux()
        .set_signal_action(LinuxSignal::SIGUSR1, a_handler(0x40_2000));
    assert_ne!(
        parent.linux().signal_action(LinuxSignal::SIGUSR1).handler,
        0x40_2000
    );
}

/// `CLONE_FS`: a `umask` or `chdir` in one is in the other, until one of
/// them leaves (`unshare(CLONE_FS)`).
#[test]
fn a_shared_fs_moves_together_until_one_leaves() {
    let parent = a_process(95_731);
    let child = Process::fork_from(&parent).unwrap();
    LinuxProcess::join_fs_of(&parent, &child);
    assert!(parent.linux().shares_fs() && child.linux().shares_fs());
    assert_eq!(child.linux().set_umask_shared(0o077), 0o022);
    assert_eq!(parent.linux().umask(), 0o077);
    let root = parent.linux().root_inode();
    let dir = root.create("d", FileType::Dir, 0o755).unwrap();
    child.linux().enter_directory_shared(dir, "/d");
    assert_eq!(parent.linux().working_directory_as_entered(), "/d");
    child.linux().leave_fs_group();
    assert!(!parent.linux().shares_fs());
    child.linux().set_umask_shared(0o002);
    assert_eq!(parent.linux().umask(), 0o077);
}

/// A `fork` shares none of it.
#[test]
fn a_forked_fs_is_its_own() {
    let parent = a_process(95_733);
    let child = Process::fork_from(&parent).unwrap();
    assert!(!child.linux().shares_fs());
    child.linux().set_umask_shared(0o077);
    assert_eq!(parent.linux().umask(), 0o022);
}
