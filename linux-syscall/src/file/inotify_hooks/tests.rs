//! A watched directory, through the dispatcher, as a program sees it.

use crate::on_a_thread::on_a_thread;
use crate::{Sys, Syscall};
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::convert::TryInto;
use linux_object::fs::inotify::*;
use linux_object::process::LinuxProcess;
use rcore_fs_ramfs::RamFS;
use zircon_object::task::{Process, ROOT_JOB};

const AT_FDCWD: usize = -100isize as usize;
const O_WRONLY_CREAT: usize = 0o1 | 0o100;
const IN_NONBLOCK: usize = 0o4000;

fn own<'a>(sys: &Syscall<'a>) -> Syscall<'a> {
    Syscall {
        thread: sys.thread,
        thread_fn: sys.thread_fn,
        syscall_entry: sys.syscall_entry,
    }
}

/// `(mask, name)` of each event in `buf`.
fn events(buf: &[u8]) -> Vec<(u32, String)> {
    let mut out = Vec::new();
    let mut at = 0;
    while at + 16 <= buf.len() {
        let word = |i: usize| u32::from_ne_bytes(buf[at + i..at + i + 4].try_into().unwrap());
        let (mask, len) = (word(4), word(12) as usize);
        let name = &buf[at + 16..at + 16 + len];
        let name = String::from_utf8_lossy(name).trim_end_matches('\0').into();
        out.push((mask, name));
        at += 16 + len;
    }
    out
}

/// gVisor `CreatingFileGeneratesEvents`, `WritingFileGeneratesModifyEvent`
/// and `DeletingChildGeneratesEvents`, in one directory: a new file is
/// `IN_CREATE` then `IN_OPEN`, a write `IN_MODIFY`, the close
/// `IN_CLOSE_WRITE`, the unlink `IN_DELETE`, all by the file's name.
#[test]
fn a_watched_directory_hears_a_file_made_written_closed_and_removed() {
    let proc = Process::create_with_fixed_id_ext(
        &ROOT_JOB,
        49_901,
        "inotify",
        LinuxProcess::new(RamFS::new(), 0),
    )
    .unwrap();
    let got = on_a_thread(&proc, |sys| {
        Box::pin(async move {
            let mut s = own(sys);
            let dir = "/inotify-d\0";
            let file = "/inotify-d/f\0";
            let p = |x: &str| x.as_ptr() as usize;
            s.syscall(Sys::MKDIRAT as u32, [AT_FDCWD, p(dir), 0o755, 0, 0, 0])
                .await;
            let ifd = s
                .syscall(Sys::INOTIFY_INIT1 as u32, [IN_NONBLOCK, 0, 0, 0, 0, 0])
                .await;
            assert!(ifd >= 0);
            let wd = s
                .syscall(
                    Sys::INOTIFY_ADD_WATCH as u32,
                    [ifd as usize, p(dir), IN_ALL_EVENTS as usize, 0, 0, 0],
                )
                .await;
            assert_eq!(wd, 1);
            let fd = s
                .syscall(
                    Sys::OPENAT as u32,
                    [AT_FDCWD, p(file), O_WRONLY_CREAT, 0o644, 0, 0],
                )
                .await;
            assert!(fd >= 0);
            let data = b"x";
            assert_eq!(
                s.syscall(
                    Sys::WRITE as u32,
                    [fd as usize, data.as_ptr() as usize, 1, 0, 0, 0]
                )
                .await,
                1
            );
            assert_eq!(
                s.syscall(Sys::CLOSE as u32, [fd as usize, 0, 0, 0, 0, 0])
                    .await,
                0
            );
            assert_eq!(
                s.syscall(Sys::UNLINKAT as u32, [AT_FDCWD, p(file), 0, 0, 0, 0])
                    .await,
                0
            );
            let mut buf = [0u8; 512];
            let n = s
                .syscall(
                    Sys::READ as u32,
                    [ifd as usize, buf.as_mut_ptr() as usize, buf.len(), 0, 0, 0],
                )
                .await;
            assert!(n > 0, "{}", n);
            events(&buf[..n as usize])
        })
    });
    let f = String::from("f");
    assert_eq!(
        got,
        [
            (IN_CREATE, f.clone()),
            (IN_OPEN, f.clone()),
            (IN_MODIFY, f.clone()),
            (IN_CLOSE_WRITE, f.clone()),
            (IN_DELETE, f),
        ]
    );
    proc.exit(0);
}
