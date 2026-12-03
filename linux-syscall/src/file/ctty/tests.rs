//! The controlling terminal, as Linux 6.18 keeps it (`drivers/tty/tty_jobctrl.c`,
//! `tty_io.c`, `ioctl_tty(2)`, `credentials(7)`): a session leader with no
//! terminal takes the first one it opens without `O_NOCTTY`, `TIOCSCTTY`
//! takes one only for such a leader, the ioctls that ask about "my
//! terminal" are `ENOTTY` on any other, `/dev/tty` is `ENXIO` with none,
//! and the session hears about it when the terminal goes away.
//!
//! Before this, no controlling terminal was recorded anywhere: every one of
//! those ioctls answered `Ok`, `/dev/tty` guessed from fds 0 to 2, and
//! `/proc/<pid>/stat` said `tty1` for every process on the machine.
//!
//! Fixed pids live in 42_6xx here; they are a global table, so every file
//! that pins one has its own range.
//!
//! `tty.ctty` is one switch for the whole kernel, and the harness runs tests
//! in parallel: every test here that counts on the strict answers holds
//! [`strict_held`], and the one that turns it off holds [`Lenient`], which
//! waits for all of them and puts the switch back however it ends.

extern crate std;

use crate::on_a_thread::on_a_thread;
use crate::Syscall;
use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use kernel_hal::user::{UserInPtr, UserOutPtr};
use linux_object::error::{LxError, LxResult};
use linux_object::fs::ioctl::{TIOCGPGRP, TIOCGSID, TIOCNOTTY, TIOCSCTTY, TIOCSPGRP, TIOCSPTLCK};
use linux_object::fs::FileDesc;
use linux_object::process::{LinuxProcess, ProcessExt, RLimit, RLIMIT_NOFILE};
use linux_object::signal::Signal as LinuxSignal;
use linux_object::thread::ThreadExt;
use rcore_fs_ramfs::RamFS;
use std::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};
use zircon_object::object::{KernelObject, KoID};
use zircon_object::task::{Process, Thread, ROOT_JOB};

/// Who is using `tty.ctty` (see the module documentation).
static STRICT: RwLock<()> = RwLock::new(());

/// Held by a test that needs the strict answers (`tty.ctty` on, the
/// default) for as long as it runs. Any test of the crate may take it.
pub(crate) fn strict_held() -> RwLockReadGuard<'static, ()> {
    STRICT
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// `tty.ctty=0` for as long as it lives, with no strict test running; the
/// switch goes back on when it is dropped, a panic's unwinding included.
pub(crate) struct Lenient {
    _alone: RwLockWriteGuard<'static, ()>,
}

impl Lenient {
    pub(crate) fn new() -> Self {
        let alone = STRICT
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        linux_object::fs::ctty::set_strict(false);
        Lenient { _alone: alone }
    }
}

impl Drop for Lenient {
    fn drop(&mut self) {
        // Before the write lock is let go (fields drop after this body).
        linux_object::fs::ctty::set_strict(true);
    }
}

const O_RDWR: usize = 2;
const O_NOCTTY: usize = 0o400;
/// `TIOCGPTN`, which `ptsname` asks the master.
const TIOCGPTN: usize = 0x8004_5430;

/// A process of its own session (an unset sid resolves to the pid), with
/// no terminal, and a spare thread so it outlives the calls made on it.
fn a_leader(pid: KoID) -> (Arc<Process>, Arc<Thread>) {
    let proc = Process::create_linux(&ROOT_JOB, RamFS::new(), 0, None, pid).unwrap();
    let thread = Thread::create_linux(&proc).unwrap();
    (proc, thread)
}

/// A process with no exit hooks, which is enough for the calls that only
/// ask; also its own session leader.
fn a_plain_process(pid: KoID) -> Arc<Process> {
    let lp = LinuxProcess::new(RamFS::new(), 0);
    let proc = Process::create_with_fixed_id_ext(&ROOT_JOB, pid, "ctty", lp).unwrap();
    Thread::create_linux(&proc).unwrap();
    proc
}

fn c(s: &str) -> String {
    format!("{}\0", s)
}

fn fd(n: usize) -> FileDesc {
    (n as i32).into()
}

fn open_flags(sys: &Syscall<'_>, path: &str, flags: usize) -> LxResult<FileDesc> {
    let path = c(path);
    sys.sys_openat(
        FileDesc::CWD,
        UserInPtr::from(path.as_ptr() as usize),
        flags,
        0,
    )
    .map(fd)
}

/// A new pair, unlocked: the master, and the name of its slave.
async fn a_pair(sys: &Syscall<'_>) -> (FileDesc, String) {
    let master = open_flags(sys, "/dev/ptmx", O_RDWR | O_NOCTTY).unwrap();
    let mut n = 0u32;
    sys.sys_ioctl(master, TIOCGPTN, &mut n as *mut u32 as usize, 0, 0)
        .await
        .unwrap();
    let unlock = 0i32;
    sys.sys_ioctl(master, TIOCSPTLCK, &unlock as *const i32 as usize, 0, 0)
        .await
        .unwrap();
    (master, format!("/dev/pts/{}", n))
}

async fn get_i32(sys: &Syscall<'_>, fd: FileDesc, cmd: usize) -> LxResult<i32> {
    let mut v = -7i32;
    sys.sys_ioctl(fd, cmd, &mut v as *mut i32 as usize, 0, 0)
        .await?;
    Ok(v)
}

/// `TIOCSCTTY`, whose argument is the value itself (`arg == 1` steals), not
/// a pointer to one.
async fn sctty(sys: &Syscall<'_>, fd: FileDesc, arg: usize) -> LxResult<()> {
    sys.sys_ioctl(fd, TIOCSCTTY, arg, 0, 0).await.map(|_| ())
}

async fn set_i32(sys: &Syscall<'_>, fd: FileDesc, cmd: usize, v: i32) -> LxResult<()> {
    sys.sys_ioctl(fd, cmd, &v as *const i32 as usize, 0, 0)
        .await
        .map(|_| ())
}

/// Fields 7 (`tty_nr`) and 8 (`tpgid`) of `/proc/self/stat`.
async fn tty_fields(sys: &Syscall<'_>) -> (i64, i64) {
    let stat = open_flags(sys, "/proc/self/stat", 0).unwrap();
    let mut buf = alloc::vec![0u8; 1024];
    let n = sys
        .sys_read(stat, UserOutPtr::from(buf.as_mut_ptr() as usize), buf.len())
        .await
        .unwrap();
    sys.sys_close(stat).unwrap();
    let line = String::from_utf8(buf[..n].to_vec()).unwrap();
    let after_comm = &line[line.rfind(')').unwrap() + 2..];
    let fields: Vec<i64> = after_comm
        .split(' ')
        .map(|f| f.trim().parse().unwrap_or(i64::MIN))
        .collect();
    // Field 3 is the first after the comm.
    (fields[7 - 3], fields[8 - 3])
}

/// `new_encode_dev(MKDEV(136, n))`, what `tty_nr` reads for `/dev/pts/n`.
fn pts_tty_nr(n: u64) -> i64 {
    ((n & 0xff) | (136 << 8) | ((n & !0xff) << 12)) as i64
}

fn number(name: &str) -> u64 {
    name.trim_start_matches("/dev/pts/").parse().unwrap()
}

/// Test 1: a session leader with no terminal that opens a slave without
/// `O_NOCTTY` takes it (`tty_open_proc_set_tty`): `/proc/self/stat` names
/// that pts, its foreground group is the caller's, and `TIOCGSID` answers
/// the caller's session. Every process read `0x401` (tty1).
#[test]
fn a_session_leader_takes_the_first_pts_it_opens() {
    let _strict = strict_held();
    let proc = a_plain_process(42_601);
    let pid = proc.id() as i64;
    let (name, stat, sid) = on_a_thread(&proc, |sys| {
        Box::pin(async move {
            let (_master, name) = a_pair(sys).await;
            let slave = open_flags(sys, &name, O_RDWR).unwrap();
            let stat = tty_fields(sys).await;
            (name, stat, get_i32(sys, slave, TIOCGSID).await)
        })
    });
    assert_eq!(stat, (pts_tty_nr(number(&name)), pid), "tty_nr and tpgid");
    assert_eq!(sid, Ok(pid as i32), "TIOCGSID of its own terminal");
}

/// Test 2: with `O_NOCTTY` the pts is not the caller's terminal, and the
/// ioctls that ask about one's own terminal are `ENOTTY` (`tiocgsid`,
/// `tiocspgrp`). A bad group is still `EINVAL` first, and the master is
/// exempt from the question.
#[test]
fn a_pts_opened_with_o_noctty_is_not_the_caller_s_terminal() {
    let _strict = strict_held();
    let proc = a_plain_process(42_602);
    let pgid = proc.id() as i32;
    let got = on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            let (master, name) = a_pair(sys).await;
            let slave = open_flags(sys, &name, O_RDWR | O_NOCTTY).unwrap();
            (
                get_i32(sys, slave, TIOCGSID).await,
                set_i32(sys, slave, TIOCSPGRP, pgid).await,
                set_i32(sys, slave, TIOCSPGRP, -1).await,
                get_i32(sys, master, TIOCGPGRP).await.map(|_| ()),
                tty_fields(sys).await,
            )
        })
    });
    assert_eq!(got.0, Err(LxError::ENOTTY), "TIOCGSID");
    assert_eq!(got.1, Err(LxError::ENOTTY), "TIOCSPGRP of its own group");
    assert_eq!(got.2, Err(LxError::EINVAL), "TIOCSPGRP of -1");
    assert_eq!(got.3, Ok(()), "TIOCGPGRP on the master");
    // Test 8, on the way: no terminal is tty_nr 0 and tpgid -1.
    assert_eq!(got.4, (0, -1), "tty_nr and tpgid with no terminal");
}

/// Test 3: `tiocsctty` is for a session leader with no terminal yet, on a
/// terminal of no other session, unless `arg == 1` from `CAP_SYS_ADMIN`.
#[test]
fn tiocsctty_is_only_for_a_leader_on_a_free_terminal() {
    let _strict = strict_held();
    let owner = a_plain_process(42_603);
    let name = on_a_thread(&owner, |sys| {
        Box::pin(async move {
            let (_master, name) = a_pair(sys).await;
            open_flags(sys, &name, O_RDWR).unwrap();
            name
        })
    });

    // Not a session leader: its session is somebody else's.
    let member = a_plain_process(42_604);
    member.linux().become_session_leader(owner.id());
    let free_name = name.clone();
    let not_leader = on_a_thread(&member, move |sys| {
        Box::pin(async move {
            let (_m, other) = a_pair(sys).await;
            let _ = free_name;
            let slave = open_flags(sys, &other, O_RDWR | O_NOCTTY).unwrap();
            sctty(sys, slave, 0).await
        })
    });
    assert_eq!(
        not_leader,
        Err(LxError::EPERM),
        "TIOCSCTTY from a non-leader"
    );

    // A leader without CAP_SYS_ADMIN, on a terminal another session has:
    // `arg == 1` steals nothing.
    let unprivileged = a_plain_process(42_605);
    let taken = name.clone();
    let (plain, steal) = on_a_thread(&unprivileged, move |sys| {
        Box::pin(async move {
            let slave = open_flags(sys, &taken, O_RDWR | O_NOCTTY).unwrap();
            sys.linux_process().set_resuid(1000, 1000, 1000).unwrap();
            (sctty(sys, slave, 0).await, sctty(sys, slave, 1).await)
        })
    });
    assert_eq!(plain, Err(LxError::EPERM), "another session's terminal");
    assert_eq!(
        steal,
        Err(LxError::EPERM),
        "stealing it without CAP_SYS_ADMIN"
    );

    // With CAP_SYS_ADMIN: `arg == 0` still does not take it, `arg == 1`
    // does, and the session that had it loses it (`session_clear_tty`).
    let admin = a_plain_process(42_630);
    let admin_pid = admin.id() as i32;
    let taken = name.clone();
    let (plain, steal, sid) = on_a_thread(&admin, move |sys| {
        Box::pin(async move {
            let slave = open_flags(sys, &taken, O_RDWR | O_NOCTTY).unwrap();
            let plain = sctty(sys, slave, 0).await;
            let steal = sctty(sys, slave, 1).await;
            (plain, steal, get_i32(sys, slave, TIOCGSID).await)
        })
    });
    assert_eq!(plain, Err(LxError::EPERM), "arg 0 from CAP_SYS_ADMIN");
    assert_eq!(steal, Ok(()), "arg 1 from CAP_SYS_ADMIN steals it");
    assert_eq!(
        sid,
        Ok(admin_pid),
        "the terminal is the thief's session's now"
    );
    let owner_sees = on_a_thread(&owner, |sys| Box::pin(async move { tty_fields(sys).await }));
    assert_eq!(
        owner_sees,
        (0, -1),
        "the old session still has the terminal"
    );

    // And the one that works: a leader, a free terminal.
    let fresh = a_plain_process(42_606);
    let pid = fresh.id() as i32;
    let (ok, sid) = on_a_thread(&fresh, |sys| {
        Box::pin(async move {
            let (_m, other) = a_pair(sys).await;
            let slave = open_flags(sys, &other, O_RDWR | O_NOCTTY).unwrap();
            let ok = sctty(sys, slave, 0).await;
            (ok, get_i32(sys, slave, TIOCGSID).await)
        })
    });
    assert_eq!(ok, Ok(()), "TIOCSCTTY of a free terminal by a leader");
    assert_eq!(sid, Ok(pid), "and the terminal is now its session's");
}

/// Test 4: `TIOCNOTTY` gives up one's own terminal, and is `ENOTTY` on any
/// other.
#[test]
fn tiocnotty_on_a_terminal_that_is_not_the_caller_s_is_enotty() {
    let _strict = strict_held();
    let proc = a_plain_process(42_607);
    let got = on_a_thread(&proc, |sys| {
        Box::pin(async move {
            let (_master, name) = a_pair(sys).await;
            let slave = open_flags(sys, &name, O_RDWR | O_NOCTTY).unwrap();
            set_i32(sys, slave, TIOCNOTTY, 0).await
        })
    });
    assert_eq!(got, Err(LxError::ENOTTY));
}

/// Test 5: the session leader dies with a job in the foreground of its pts,
/// and the job is hung up (`disassociate_ctty(1)`: on a pty, `SIGHUP` to the
/// foreground group). The master is somebody else's (the terminal
/// emulator's), so it is not the master closing that does it.
#[test]
fn a_dying_session_leader_hangs_up_its_foreground_job() {
    let _strict = strict_held();
    let emulator = a_plain_process(42_610);
    let name = on_a_thread(&emulator, |sys| {
        Box::pin(async move { a_pair(sys).await.1 })
    });
    let (shell, _spare) = a_leader(42_611);
    let at = name.clone();
    let slave = on_a_thread(&shell, move |sys| {
        Box::pin(async move { open_flags(sys, &at, O_RDWR).unwrap() })
    });
    let job = Process::fork_from(&shell).unwrap();
    let job_thread = Thread::create_linux(&job).unwrap();
    job.linux().set_pgid_raw(job.id());
    let job_pgid = job.id() as i32;
    let fg = on_a_thread(&shell, move |sys| {
        Box::pin(async move { set_i32(sys, slave, TIOCSPGRP, job_pgid).await })
    });
    assert_eq!(fg, Ok(()), "the shell puts the job in the foreground");

    shell.exit(0);

    assert!(
        job_thread
            .lock_linux()
            .signals
            .contains(LinuxSignal::SIGHUP),
        "the foreground job outlived its session leader without a hangup"
    );
}

/// Test 6: the terminal emulator goes away (its master closes) while the
/// shell has a job in the foreground. The SESSION LEADER is hung up
/// (`tty_signal_session_leader`: SIGHUP + SIGCONT to it), not only the
/// foreground job -- which is what lets bash pass the hangup on to its
/// background jobs. Only the foreground group heard of it.
#[test]
fn closing_the_master_hangs_up_the_session_leader() {
    let _strict = strict_held();
    let emulator = a_plain_process(42_612);
    let (master, name) = on_a_thread(&emulator, |sys| Box::pin(async move { a_pair(sys).await }));
    let (shell, shell_thread) = a_leader(42_613);
    let at = name.clone();
    let slave = on_a_thread(&shell, move |sys| {
        Box::pin(async move { open_flags(sys, &at, O_RDWR).unwrap() })
    });
    let job = Process::fork_from(&shell).unwrap();
    Thread::create_linux(&job).unwrap();
    job.linux().set_pgid_raw(job.id());
    let job_pgid = job.id() as i32;
    on_a_thread(&shell, move |sys| {
        Box::pin(async move { set_i32(sys, slave, TIOCSPGRP, job_pgid).await })
    })
    .unwrap();

    on_a_thread(&emulator, move |sys| {
        Box::pin(async move { sys.sys_close(master).unwrap() })
    });

    assert!(
        shell_thread
            .lock_linux()
            .signals
            .contains(LinuxSignal::SIGHUP),
        "the session leader was not told its terminal hung up"
    );
}

/// Test 7: `/dev/tty` is the caller's controlling terminal, and a process
/// that has none gets `ENXIO` (`tty_open_current_tty`), not a VT nobody is
/// looking at. sudo, ssh and pinentry fall back on that answer.
#[test]
fn dev_tty_with_no_controlling_terminal_is_enxio() {
    let _strict = strict_held();
    let proc = a_plain_process(42_614);
    let got = on_a_thread(&proc, |sys| {
        Box::pin(async move { open_flags(sys, "/dev/tty", O_RDWR).map(|_| ()) })
    });
    assert_eq!(got, Err(LxError::ENXIO));
}

/// `/dev/tty` of a process whose terminal is a pts is that pts, and a fork
/// shares the terminal until a `setsid` leaves it behind.
#[test]
fn a_fork_shares_the_terminal_and_setsid_leaves_it() {
    let _strict = strict_held();
    let (shell, _spare) = a_leader(42_615);
    let (name, own) = on_a_thread(&shell, |sys| {
        Box::pin(async move {
            let (_master, name) = a_pair(sys).await;
            open_flags(sys, &name, O_RDWR).unwrap();
            (name, tty_fields(sys).await.0)
        })
    });
    assert_eq!(own, pts_tty_nr(number(&name)));
    let child = Process::fork_from(&shell).unwrap();
    let (inherited, alone, dev_tty) = on_a_thread(&child, |sys| {
        Box::pin(async move {
            let inherited = tty_fields(sys).await.0;
            sys.sys_setsid().unwrap();
            let alone = tty_fields(sys).await.0;
            (
                inherited,
                alone,
                open_flags(sys, "/dev/tty", O_RDWR).map(|_| ()),
            )
        })
    });
    assert_eq!(inherited, own, "a fork keeps its parent's terminal");
    assert_eq!(alone, 0, "setsid leaves the terminal behind");
    assert_eq!(dev_tty, Err(LxError::ENXIO));
}

/// The per-VT shells the kernel starts keep their job control: their VT is
/// their terminal, so `/dev/tty` is the VT, `tcgetpgrp` answers the shell's
/// group and `tcsetpgrp` of its own group is allowed. This is the path
/// busybox ash takes before its first prompt on every text console.
#[test]
fn a_console_shell_keeps_job_control_on_its_vt() {
    let _strict = strict_held();
    const VT: usize = 5;
    let lp = LinuxProcess::new(RamFS::new(), VT);
    let shell = Process::create_with_fixed_id_ext(&ROOT_JOB, 42_620, "sh", lp).unwrap();
    Thread::create_linux(&shell).unwrap();
    let pid = shell.id() as i32;
    linux_object::fs::stdio::set_vt_foreground_pgrp(VT, pid);
    linux_object::fs::ctty::attach_console(&shell, VT);
    let got = on_a_thread(&shell, move |sys| {
        Box::pin(async move {
            let tty = open_flags(sys, "/dev/tty", O_RDWR).unwrap();
            (
                get_i32(sys, tty, TIOCGPGRP).await,
                set_i32(sys, tty, TIOCSPGRP, pid).await,
                get_i32(sys, tty, TIOCGSID).await,
                // fd 0 is the VT too, and the same terminal.
                get_i32(sys, fd(0), TIOCGPGRP).await,
                tty_fields(sys).await,
            )
        })
    });
    linux_object::fs::ctty::on_exit(&shell);
    assert_eq!(got.0, Ok(pid), "tcgetpgrp on /dev/tty");
    assert_eq!(got.1, Ok(()), "tcsetpgrp of its own group");
    assert_eq!(got.2, Ok(pid), "tcgetsid");
    assert_eq!(got.3, Ok(pid), "tcgetpgrp on fd 0");
    assert_eq!(got.4, (0x406, pid as i64), "tty_nr and tpgid");
}

/// The process every terminal emulator starts its shell with (foot,
/// alacritty, tmux, `login_tty(3)`): `setsid`, then `TIOCSCTTY` on a slave
/// opened `O_NOCTTY`. The terminal's foreground group is then the shell's,
/// so ash's first `tcgetpgrp() == getpgrp()` and it prints its prompt.
#[test]
fn login_tty_gives_the_shell_its_pts_in_the_foreground() {
    let _strict = strict_held();
    let emulator = a_plain_process(42_621);
    let name = on_a_thread(&emulator, |sys| {
        Box::pin(async move { a_pair(sys).await.1 })
    });
    let parent = a_plain_process(42_622);
    let child = Process::fork_from(&parent).unwrap();
    let pid = child.id() as i32;
    let got = on_a_thread(&child, move |sys| {
        Box::pin(async move {
            sys.sys_setsid().unwrap();
            let slave = open_flags(sys, &name, O_RDWR | O_NOCTTY).unwrap();
            let sctty = sctty(sys, slave, 0).await;
            (sctty, get_i32(sys, slave, TIOCGPGRP).await)
        })
    });
    assert_eq!(got, (Ok(()), Ok(pid)));
}

/// `tty.ctty=0` puts back the answers from before: `TIOCSCTTY` and
/// `TIOCNOTTY` are `Ok` whoever asks, and `/dev/tty` of a process with no
/// terminal is the VT it was started on.
#[test]
fn with_the_switch_off_the_old_answers_come_back() {
    let _lenient = Lenient::new();
    let member = a_plain_process(42_623);
    member.linux().become_session_leader(42_601);
    let got = on_a_thread(&member, |sys| {
        Box::pin(async move {
            let (_master, name) = a_pair(sys).await;
            let slave = open_flags(sys, &name, O_RDWR | O_NOCTTY).unwrap();
            (
                sctty(sys, slave, 0).await,
                set_i32(sys, slave, TIOCNOTTY, 0).await,
                open_flags(sys, "/dev/tty", O_RDWR).map(|_| ()),
            )
        })
    });
    assert_eq!(got, (Ok(()), Ok(()), Ok(())));
}

/// The switch goes back on when the test that turned it off panics: the
/// other tests of the binary keep running, and a `tty.ctty=0` left behind
/// would turn every strict answer they check into the old one.
#[test]
fn the_switch_comes_back_on_after_a_panic_with_it_off() {
    let unwound = std::panic::catch_unwind(|| {
        let _lenient = Lenient::new();
        assert!(!linux_object::fs::ctty::strict());
        panic!("a test failing with the switch off");
    });
    assert!(unwound.is_err());
    let _strict = strict_held();
    assert!(linux_object::fs::ctty::strict(), "left off by a panic");
}

const O_DIRECTORY: usize = 0o200000;

fn open_at(sys: &Syscall<'_>, dir: FileDesc, path: &str, flags: usize) -> LxResult<FileDesc> {
    let path = c(path);
    sys.sys_openat(dir, UserInPtr::from(path.as_ptr() as usize), flags, 0)
        .map(fd)
}

/// `/dev/tty` is the caller's terminal by whatever name it is reached: from
/// a descriptor of `/dev` and through a link as much as by its own path.
/// Only the literal path used to be; the others opened VT 0 for a process
/// with no terminal at all.
#[test]
fn dev_tty_by_any_name_is_the_caller_s_terminal() {
    let _strict = strict_held();
    let proc = a_plain_process(42_631);
    let got = on_a_thread(&proc, |sys| {
        Box::pin(async move {
            let dev = open_at(sys, FileDesc::CWD, "/dev", O_DIRECTORY).unwrap();
            let target = c("/dev/tty");
            let link = c("/ctty-link");
            sys.sys_symlinkat(
                UserInPtr::from(target.as_ptr() as usize),
                FileDesc::CWD,
                UserInPtr::from(link.as_ptr() as usize),
            )
            .unwrap();
            (
                open_at(sys, dev, "tty", O_RDWR).map(|_| ()),
                open_flags(sys, "/ctty-link", O_RDWR).map(|_| ()),
            )
        })
    });
    assert_eq!(got.0, Err(LxError::ENXIO), "openat(dev_fd, \"tty\")");
    assert_eq!(got.1, Err(LxError::ENXIO), "a link to /dev/tty");

    // With a terminal, that name is the terminal.
    let (shell, _spare) = a_leader(42_632);
    let pid = shell.id() as i32;
    let sid = on_a_thread(&shell, |sys| {
        Box::pin(async move {
            let (_master, name) = a_pair(sys).await;
            open_flags(sys, &name, O_RDWR).unwrap();
            let dev = open_at(sys, FileDesc::CWD, "/dev", O_DIRECTORY).unwrap();
            let tty = open_at(sys, dev, "tty", O_RDWR).unwrap();
            get_i32(sys, tty, TIOCGSID).await
        })
    });
    assert_eq!(sid, Ok(pid), "openat(dev_fd, \"tty\") of a pts's leader");
}

/// Make the next descriptor `EMFILE`; the limit it was, to put back.
fn fill_the_table(sys: &Syscall<'_>) -> RLimit {
    let lp = sys.linux_process();
    let was = lp.rlimit(RLIMIT_NOFILE, None, false).unwrap();
    let cur = lp.file_count() as u64;
    lp.rlimit(RLIMIT_NOFILE, Some(RLimit { cur, max: was.max }), false)
        .unwrap();
    was
}

/// An open that fails takes no terminal: the descriptor is installed before
/// the terminal is taken, so a full table (`EMFILE`) leaves the leader and
/// the pts as they were -- by a path open and by `TIOCGPTPEER` alike.
#[test]
fn an_open_that_fails_with_emfile_takes_no_terminal() {
    let _strict = strict_held();
    for (pid, peer) in [(42_633, false), (42_634, true)] {
        let proc = a_plain_process(pid);
        let got = on_a_thread(&proc, move |sys| {
            Box::pin(async move {
                let (master, name) = a_pair(sys).await;
                let was = fill_the_table(sys);
                let opened = if peer {
                    sys.sys_ioctl(master, linux_object::fs::ioctl::TIOCGPTPEER, O_RDWR, 0, 0)
                        .await
                        .map(|_| ())
                } else {
                    open_flags(sys, &name, O_RDWR).map(|_| ())
                };
                sys.linux_process()
                    .rlimit(RLIMIT_NOFILE, Some(was), false)
                    .unwrap();
                (
                    opened,
                    get_i32(sys, master, TIOCGSID).await,
                    tty_fields(sys).await,
                )
            })
        });
        let how = if peer { "TIOCGPTPEER" } else { "open" };
        assert_eq!(got.0, Err(LxError::EMFILE), "{}", how);
        assert_eq!(
            got.1,
            Err(LxError::ENOTTY),
            "{}: the pts has a session",
            how
        );
        assert_eq!(got.2, (0, -1), "{}: the leader has a terminal", how);
    }
}
