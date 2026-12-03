//! `O_ASYNC` delivery: `SIGIO`, or the `F_SETSIG` signal, sent to a file's
//! owner when the file becomes readable or writable (`kill_fasync` ->
//! `send_sigio`, `fs/fcntl.c`), through the syscalls a program makes.
//!
//! Each test waits for the signal for a while rather than looking once: the
//! signal is sent by the file's watcher, a task of its own, never from inside
//! the write that made the file readable (see `sigio.rs`).
//!
//! Fixed pids live in 48_35x.

extern crate std;

use crate::on_a_thread::on_a_thread;
use crate::*;
use alloc::boxed::Box;
use core::convert::TryInto;
use core::time::Duration;
use linux_object::net::UnixSocketState;
use linux_object::process::LinuxProcess;
use linux_object::signal::{SigInfo, Signal, SignalCode};
use linux_object::thread::ThreadExt;
use rcore_fs_ramfs::RamFS;
use zircon_object::task::{Process, Thread, ROOT_JOB};

const F_SETFL: usize = 4;
const F_SETOWN: usize = 8;
const F_SETSIG: usize = 10;
const O_ASYNC: usize = 0o20000;
const FIOASYNC: usize = 0x5452;

/// `si_code` of a `SIGPOLL`-layout signal (`<asm-generic/siginfo.h>`).
const POLL_IN: i32 = 1;
const POLL_OUT: i32 = 2;
/// `si_band` for each: `band_table` in `fs/fcntl.c`, `EPOLLIN|EPOLLRDNORM`
/// and `EPOLLOUT|EPOLLWRNORM|EPOLLWRBAND`.
const BAND_IN: i64 = 0x001 | 0x040;
const BAND_OUT: i64 = 0x004 | 0x100 | 0x200;

/// How long a signal that is due may take to arrive, and how long a test
/// that expects none waits before believing it.
const A_WHILE: Duration = Duration::from_millis(2000);
const LONG_ENOUGH: Duration = Duration::from_millis(300);

fn a_process(pid: KoID, name: &str) -> Arc<Process> {
    Process::create_with_fixed_id_ext(&ROOT_JOB, pid, name, LinuxProcess::new(RamFS::new(), 0))
        .unwrap()
}

async fn pipe(sys: &Syscall<'_>) -> (FileDesc, FileDesc) {
    let mut fds = [0i32; 2];
    sys.sys_pipe2((&mut fds as *mut [i32; 2] as usize).into(), 0)
        .unwrap();
    (FileDesc::from(fds[0]), FileDesc::from(fds[1]))
}

async fn write(sys: &Syscall<'_>, fd: FileDesc, bytes: &[u8]) {
    assert_eq!(
        sys.sys_write(fd, UserInPtr::from(bytes.as_ptr() as usize), bytes.len())
            .await,
        Ok(bytes.len())
    );
}

/// Whether `signal` turns up pending on this thread within `wait`.
async fn arrives(sys: &Syscall<'_>, signal: Signal, wait: Duration) -> bool {
    let step = Duration::from_millis(5);
    let mut waited = Duration::ZERO;
    loop {
        if sys.thread.lock_linux().signals.contains(signal) {
            return true;
        }
        if waited >= wait {
            return false;
        }
        async_std::task::sleep(step).await;
        waited += step;
    }
}

#[test]
fn a_write_into_an_owned_async_pipe_sends_sigio_to_its_owner() {
    let pid: KoID = 48_350;
    let proc = a_process(pid, "sigio-pipe");
    on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            let (rd, wr) = pipe(sys).await;
            assert_eq!(sys.sys_fcntl(rd, F_SETOWN, pid as usize).await, Ok(0));
            assert_eq!(sys.sys_fcntl(rd, F_SETFL, O_ASYNC).await, Ok(0));
            assert!(
                !arrives(sys, Signal::SIGIO, LONG_ENOUGH).await,
                "nothing happened to the pipe yet"
            );
            write(sys, wr, b"x").await;
            assert!(arrives(sys, Signal::SIGIO, A_WHILE).await, "no SIGIO");
        })
    });
}

#[test]
fn without_o_async_or_without_an_owner_nothing_is_sent() {
    let pid: KoID = 48_351;
    let proc = a_process(pid, "sigio-off");
    on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            // An owner and no `O_ASYNC`.
            let (rd, wr) = pipe(sys).await;
            sys.sys_fcntl(rd, F_SETOWN, pid as usize).await.unwrap();
            write(sys, wr, b"x").await;
            // `O_ASYNC` and no owner.
            let (rd2, wr2) = pipe(sys).await;
            sys.sys_fcntl(rd2, F_SETFL, O_ASYNC).await.unwrap();
            write(sys, wr2, b"x").await;
            // Both, and then `O_ASYNC` taken away again.
            let (rd3, wr3) = pipe(sys).await;
            sys.sys_fcntl(rd3, F_SETOWN, pid as usize).await.unwrap();
            sys.sys_fcntl(rd3, F_SETFL, O_ASYNC).await.unwrap();
            sys.sys_fcntl(rd3, F_SETFL, 0).await.unwrap();
            write(sys, wr3, b"x").await;
            // And an owner cleared.
            let (rd4, wr4) = pipe(sys).await;
            sys.sys_fcntl(rd4, F_SETOWN, pid as usize).await.unwrap();
            sys.sys_fcntl(rd4, F_SETFL, O_ASYNC).await.unwrap();
            sys.sys_fcntl(rd4, F_SETOWN, 0).await.unwrap();
            write(sys, wr4, b"x").await;
            assert!(!arrives(sys, Signal::SIGIO, LONG_ENOUGH).await);
        })
    });
}

#[test]
fn fioasync_before_f_setown_is_nginx_s_order_and_works_on_an_eventfd() {
    let pid: KoID = 48_352;
    let proc = a_process(pid, "sigio-efd");
    on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            let efd = FileDesc::from(sys.sys_eventfd2(0, 0).unwrap() as i32);
            let on: i32 = 1;
            assert_eq!(
                sys.sys_ioctl(efd, FIOASYNC, &on as *const i32 as usize, 0, 0)
                    .await,
                Ok(0)
            );
            sys.sys_fcntl(efd, F_SETOWN, pid as usize).await.unwrap();
            write(sys, efd, &1u64.to_ne_bytes()).await;
            assert!(arrives(sys, Signal::SIGIO, A_WHILE).await, "no SIGIO");
        })
    });
}

#[test]
fn f_setsig_queues_its_signal_with_the_fd_the_band_and_poll_in() {
    let pid: KoID = 48_353;
    let proc = a_process(pid, "sigio-rt");
    on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            let lp = sys.linux_process();
            let a = Arc::new(UnixSocketState::default());
            let b = Arc::new(UnixSocketState::default());
            UnixSocketState::connect_pair(&a, &b);
            let fa = lp.add_socket(a).unwrap();
            let fb = lp.add_socket(b).unwrap();
            let rt = Signal::SIGRT40;
            sys.sys_fcntl(fa, F_SETSIG, rt as usize).await.unwrap();
            sys.sys_fcntl(fa, F_SETOWN, pid as usize).await.unwrap();
            sys.sys_fcntl(fa, F_SETFL, O_ASYNC).await.unwrap();
            write(sys, fb, b"hello").await;
            assert!(arrives(sys, rt, A_WHILE).await, "no {:?}", rt);
            assert!(
                !sys.thread.lock_linux().signals.contains(Signal::SIGIO),
                "F_SETSIG's signal is sent in place of SIGIO"
            );
            let info: SigInfo = sys.thread.lock_linux().take_siginfo(rt);
            assert_eq!(info.code, SignalCode(POLL_IN));
            let (band, fd) = sigpoll_fields(&info);
            assert_eq!(band, BAND_IN);
            assert_eq!(fd, usize::from(fa) as i32);
        })
    });
}

#[test]
fn a_writer_owning_a_full_pipe_is_told_when_room_comes_back() {
    let pid: KoID = 48_354;
    let proc = a_process(pid, "sigio-out");
    on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            let (rd, wr) = pipe(sys).await;
            let rt = Signal::SIGRT41;
            sys.sys_fcntl(wr, F_SETSIG, rt as usize).await.unwrap();
            sys.sys_fcntl(wr, F_SETOWN, pid as usize).await.unwrap();
            sys.sys_fcntl(wr, F_SETFL, O_ASYNC).await.unwrap();
            write(sys, wr, b"abc").await;
            let mut buf = [0u8; 3];
            assert_eq!(
                sys.sys_read(rd, UserOutPtr::from(buf.as_mut_ptr() as usize), 3)
                    .await,
                Ok(3)
            );
            assert!(arrives(sys, rt, A_WHILE).await, "no {:?}", rt);
            let info = sys.thread.lock_linux().take_siginfo(rt);
            assert_eq!(info.code, SignalCode(POLL_OUT));
            assert_eq!(sigpoll_fields(&info), (BAND_OUT, usize::from(wr) as i32));
        })
    });
}

#[test]
fn a_group_owner_is_every_process_of_the_group() {
    let pid: KoID = 48_355;
    let proc = a_process(pid, "sigio-pgrp");
    on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            let (rd, wr) = pipe(sys).await;
            // A process is the group of its own pid until it is moved.
            let group = (-(pid as i32)) as u32 as usize;
            sys.sys_fcntl(rd, F_SETOWN, group).await.unwrap();
            sys.sys_fcntl(rd, F_SETFL, O_ASYNC).await.unwrap();
            write(sys, wr, b"x").await;
            assert!(arrives(sys, Signal::SIGIO, A_WHILE).await, "no SIGIO");
        })
    });
}

#[test]
fn an_owner_the_setter_may_not_signal_gets_nothing() {
    // `sigio_perm`: the uids of whoever set the owner, kept from that
    // moment, against the target's real and saved uids. A user of its own
    // may not make a file signal a process of another user.
    let pid: KoID = 48_356;
    let other_pid: KoID = 48_357;
    let other = a_process(other_pid, "sigio-other");
    other.linux().set_resuid(2000, 2000, 2000).unwrap();
    let other_thread = Thread::create_linux(&other).unwrap();
    let proc = a_process(pid, "sigio-perm");
    proc.linux().set_resuid(1000, 1000, 1000).unwrap();
    on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            let (rd, wr) = pipe(sys).await;
            sys.sys_fcntl(rd, F_SETOWN, other_pid as usize)
                .await
                .unwrap();
            sys.sys_fcntl(rd, F_SETFL, O_ASYNC).await.unwrap();
            write(sys, wr, b"x").await;
            async_std::task::sleep(LONG_ENOUGH).await;
        })
    });
    assert!(
        !other_thread.lock_linux().signals.contains(Signal::SIGIO),
        "a SIGIO crossed users"
    );
    drop(other_thread);
}

#[test]
fn a_terminal_emulator_owning_a_pty_master_hears_the_program_print() {
    // The pty has no edge for `epoll`, only for this: see `sigio_edge`.
    use linux_object::fs::pty::{alloc_ptmx, open_pts, PtyMaster};
    use linux_object::fs::{File, OpenFlags};
    let pid: KoID = 48_359;
    let proc = a_process(pid, "sigio-pty");
    on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            let lp = sys.linux_process();
            let master = alloc_ptmx(0);
            let id = master.downcast_ref::<PtyMaster>().unwrap().pty_id();
            let unlock = 0i32;
            master
                .io_control(
                    linux_object::fs::ioctl::TIOCSPTLCK as u32,
                    &unlock as *const i32 as usize,
                )
                .unwrap();
            let slave = open_pts(id).unwrap();
            let fd = lp
                .add_file(File::new(master, OpenFlags::RDWR, "/dev/ptmx".into()))
                .unwrap();
            sys.sys_fcntl(fd, F_SETOWN, pid as usize).await.unwrap();
            sys.sys_fcntl(fd, F_SETFL, O_ASYNC).await.unwrap();
            slave.write_at(0, b"$ ").unwrap();
            assert!(arrives(sys, Signal::SIGIO, A_WHILE).await, "no SIGIO");
        })
    });
}

#[test]
fn the_watch_ends_when_o_async_goes_off_and_when_the_file_closes() {
    let pid: KoID = 48_358;
    let proc = a_process(pid, "sigio-end");
    on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            let lp = sys.linux_process();
            let (rd, _wr) = pipe(sys).await;
            sys.sys_fcntl(rd, F_SETOWN, pid as usize).await.unwrap();
            sys.sys_fcntl(rd, F_SETFL, O_ASYNC).await.unwrap();
            let file = lp.get_file_like(rd).unwrap();
            let ended = super::sigio::watch_ended(&file).expect("O_ASYNC on starts a watch");
            assert!(!ended());
            sys.sys_fcntl(rd, F_SETFL, 0).await.unwrap();
            assert!(super::sigio::watch_ended(&file).is_none());
            assert!(until(&ended).await, "O_ASYNC off, and the watcher kept on");

            // On again, and then the last descriptor closed: the watcher
            // holds the description only weakly and finds it gone.
            sys.sys_fcntl(rd, F_SETFL, O_ASYNC).await.unwrap();
            let ended = super::sigio::watch_ended(&file).expect("a new watch");
            drop(file);
            sys.sys_close(rd).unwrap();
            assert!(
                until(&ended).await,
                "the file closed, and the watcher kept on"
            );
        })
    });
}

#[test]
fn sigio_perm_is_the_setter_s_uids_against_the_target_s_real_and_saved() {
    use linux_object::process::Credentials;
    let target = |ruid, euid, suid| Credentials {
        ruid,
        euid,
        suid,
        ..Credentials::default()
    };
    let perm = super::sigio::sigio_perm;
    assert!(
        perm(5, 0, &target(1, 1, 1)),
        "an effective root reaches anyone"
    );
    assert!(perm(5, 5, &target(5, 7, 7)), "uid = real uid");
    assert!(perm(5, 6, &target(7, 7, 6)), "euid = saved uid");
    assert!(perm(6, 5, &target(7, 7, 6)), "uid = saved uid");
    assert!(
        !perm(5, 5, &target(7, 5, 7)),
        "the target's effective uid is not asked"
    );
    assert!(!perm(0, 5, &target(7, 7, 7)), "a real root is not enough");
}

/// Waits up to [`A_WHILE`] for `done` to hold; the watcher's tick is a
/// second, so a closed file takes up to that.
async fn until(done: &impl Fn() -> bool) -> bool {
    let step = Duration::from_millis(10);
    let mut waited = Duration::ZERO;
    while !done() {
        if waited >= A_WHILE {
            return false;
        }
        async_std::task::sleep(step).await;
        waited += step;
    }
    true
}

/// `si_band` and `si_fd` of a `SIGPOLL`-layout `siginfo_t`: the union's first
/// `long` and the `int` after it, at bytes 16 and 24.
fn sigpoll_fields(info: &SigInfo) -> (i64, i32) {
    let bytes = info.as_bytes();
    let band = i64::from_ne_bytes(bytes[16..24].try_into().unwrap());
    let fd = i32::from_ne_bytes(bytes[24..28].try_into().unwrap());
    (band, fd)
}
