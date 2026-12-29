//! `pidfd_send_signal` through a `/proc/<pid>` directory fd: Linux's
//! `pidfd_to_pid` takes one as the pidfd of that thread group
//! (`tgid_pidfd_to_pid`), and LTP pidfd_send_signal01 signals itself through
//! `open("/proc/self", O_DIRECTORY)`. It was `EBADF`. Fixed pids in 49_45x.

use super::*;
use crate::on_a_thread::on_a_thread;
use alloc::boxed::Box;
use alloc::string::String;
use linux_object::fs::File;
use linux_object::signal::{SignalCode, Sigset};
use linux_object::thread::ThreadExt;
use rcore_fs::vfs::{FileSystem, FileType};
use rcore_fs_ramfs::RamFS;
use zircon_object::task::{Process, ROOT_JOB};

const SIGUSR1: usize = 10;

#[test]
fn only_a_bare_proc_pid_names_a_thread_group() {
    assert_eq!(proc_tgid_path("/proc/42"), Some(42));
    for not in [
        "/proc/self",
        "/proc/42/task/42",
        "/proc/",
        "/proc/4x",
        "/tmp/42",
        "/proc/42/",
    ] {
        assert_eq!(proc_tgid_path(not), None, "{}", not);
    }
}

#[test]
fn a_proc_pid_directory_fd_signals_that_process_and_a_file_there_does_not() {
    let pid = 49_450;
    let proc = Process::create_with_fixed_id_ext(
        &ROOT_JOB,
        pid,
        "proc-dir",
        LinuxProcess::new(RamFS::new(), 0),
    )
    .unwrap();
    // As in `self_tests`: the caller is not the leader and blocks the
    // signal, so one at its process lands on the leader, where it is seen.
    let leader = Thread::create_linux(&proc).unwrap();
    let l = leader.clone();
    on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            let me = sys.thread.inner();
            let mut mask = Sigset::empty();
            mask.insert(Signal::SIGUSR1);
            me.lock_linux().set_signal_mask(mask);

            let fs = RamFS::new();
            let dir = fs.root_inode().create("d", FileType::Dir, 0o555).unwrap();
            let file = fs.root_inode().create("f", FileType::File, 0o444).unwrap();
            let open = |inode, path: String| -> FileDesc {
                let f = File::new(inode, OpenFlags::RDONLY, path);
                sys.linux_process().add_file(f).unwrap()
            };
            let here = alloc::format!("/proc/{}", pid);
            let dir_fd = open(dir.clone(), here.clone());
            let send = |fd| sys.sys_pidfd_send_signal(fd, SIGUSR1, UserInPtr::from(0), 0);

            assert_eq!(send(dir_fd), Ok(0));
            let mut lt = l.lock_linux();
            assert!(lt.signals.contains(Signal::SIGUSR1), "nothing arrived");
            assert_eq!(lt.take_siginfo(Signal::SIGUSR1).code.0, SignalCode::USER.0);
            drop(lt);

            // A regular file at that path, and a thread's directory, are not.
            let file_fd = open(file, here.clone());
            assert_eq!(send(file_fd), Err(LxError::EBADF));
            let task_fd = open(dir, alloc::format!("{}/task/{}", here, pid));
            assert_eq!(send(task_fd), Err(LxError::EBADF));
            drop(fs);
        })
    });
    proc.exit(0);
    leader.terminate_abandoned();
}
