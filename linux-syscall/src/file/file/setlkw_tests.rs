//! A process killed while it waits in `F_SETLKW` gets out of the wait.
//!
//! The wait polled the lock table every 10 ms and looked at nothing else, so
//! a process killed in it was reaped and then stayed, with its memory and the
//! robust futexes it held, for as long as somebody else held the lock it was
//! waiting for.

extern crate std;

use super::*;
use crate::on_a_thread::on_a_thread;
use alloc::boxed::Box;
use core::time::Duration;
use linux_object::fs::record_lock::{self, LockRequest, F_WRLCK};
use linux_object::process::LinuxProcess;
use rcore_fs_ramfs::RamFS;
use zircon_object::task::{Process, ROOT_JOB};

const O_RDWR: usize = 2;
const O_CREAT: usize = 0o100;

fn a_process(pid: KoID) -> Arc<Process> {
    let lp = LinuxProcess::new(RamFS::new(), 0);
    Process::create_with_fixed_id_ext(&ROOT_JOB, pid, "setlkw", lp).unwrap()
}

#[test]
fn a_kill_ends_an_f_setlkw_wait() {
    let proc = a_process(46_311);
    // Alive, and holding the whole file for as long as the test runs.
    let holder = a_process(46_312);
    let killer = proc.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        killer.exit(137);
    });
    let got = on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            let path = b"/setlkw\0";
            let fd = sys.sys_openat(
                FileDesc::CWD,
                UserInPtr::from(path.as_ptr() as usize),
                O_RDWR | O_CREAT,
                0o600,
            )?;
            let fd = FileDesc::from(fd as i32);
            let meta = sys.linux_process().get_file(fd)?.metadata()?;
            let whole = LockRequest {
                exclusive: true,
                start: 0,
                end: u64::MAX,
                owner: holder.id(),
                ofd: false,
            };
            assert!(record_lock::setlk((meta.dev, meta.inode), &whole, false).unwrap());
            let fl = Flock {
                l_type: F_WRLCK,
                ..Flock::default()
            };
            sys.sys_fcntl(fd, F_SETLKW, &fl as *const Flock as usize)
                .await
        })
    });
    assert_eq!(got, Err(LxError::EINTR));
}

/// Open a file of the process's own and say what the lock table keys it by.
async fn open_keyed(
    sys: &Syscall<'_>,
    path: &'static [u8],
) -> LxResult<(FileDesc, (usize, usize))> {
    let fd = sys.sys_openat(
        FileDesc::CWD,
        UserInPtr::from(path.as_ptr() as usize),
        O_RDWR | O_CREAT,
        0o600,
    )?;
    let fd = FileDesc::from(fd as i32);
    let meta = sys.linux_process().get_file(fd)?.metadata()?;
    Ok((fd, (meta.dev, meta.inode)))
}

fn exclusive(owner: KoID, start: u64, end: u64) -> LockRequest {
    LockRequest {
        exclusive: true,
        start,
        end,
        owner,
        ofd: false,
    }
}

/// Two processes, each holding the byte the other one waits for: the
/// second to ask is told `EDEADLK` (`posix_locks_deadlock`) rather than
/// both sleeping for good. Before, the wait never ended, so a kill after a
/// while is what ended it here, and the answer was `EINTR`.
#[test]
fn an_f_setlkw_that_would_close_a_cycle_is_edeadlk() {
    let proc = a_process(46_321);
    let other = a_process(46_322);
    let killer = proc.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(3));
        killer.exit(137);
    });
    let got = on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            let (fd, key) = open_keyed(sys, b"/deadlk\0").await?;
            let me = sys.zircon_process().id();
            // Mine: byte 0. The other's: byte 1, and it sleeps waiting for
            // byte 0.
            assert!(record_lock::setlk(key, &exclusive(me, 0, 1), false).unwrap());
            assert!(record_lock::setlk(key, &exclusive(other.id(), 1, 2), false).unwrap());
            let mut theirs = record_lock::LockWait::new(key, exclusive(other.id(), 0, 1));
            assert!(!theirs.attempt().unwrap(), "byte 0 is mine");
            let fl = Flock {
                l_type: F_WRLCK,
                l_start: 1,
                l_len: 1,
                ..Flock::default()
            };
            let got = sys
                .sys_fcntl(fd, F_SETLKW, &fl as *const Flock as usize)
                .await;
            // Once the other gives up its wait, the same request just sleeps
            // (and a release of byte 1 hands it over).
            drop(theirs);
            record_lock::release_owner(other.id());
            assert_eq!(
                sys.sys_fcntl(fd, F_SETLKW, &fl as *const Flock as usize)
                    .await,
                Ok(0)
            );
            got
        })
    });
    assert_eq!(got, Err(LxError::EDEADLK));
}

/// A waiter is woken by the release itself, not by a timer that looks.
/// The holder lets go from another thread; the waiter takes the lock.
#[test]
fn an_f_setlkw_wakes_when_the_lock_in_its_way_goes() {
    let proc = a_process(46_331);
    let holder = a_process(46_332);
    let got = on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            let (fd, key) = open_keyed(sys, b"/wake\0").await?;
            let who = holder.id();
            assert!(record_lock::setlk(key, &exclusive(who, 0, u64::MAX), false).unwrap());
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(100));
                record_lock::setlk(key, &exclusive(who, 0, u64::MAX), true).unwrap();
            });
            let fl = Flock {
                l_type: F_WRLCK,
                ..Flock::default()
            };
            sys.sys_fcntl(fd, F_SETLKW, &fl as *const Flock as usize)
                .await
        })
    });
    assert_eq!(got, Ok(0));
}
