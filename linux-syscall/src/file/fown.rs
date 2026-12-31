//! `F_SETOWN` / `F_GETOWN` / `F_SETOWN_EX` / `F_GETOWN_EX` / `F_SETSIG` /
//! `F_GETSIG`: who an open file description says is its owner, and which
//! signal it says to send them.
//!
//! Linux keeps both in `struct file` (`f_owner`): they are per open file
//! description, so a `fork` or a `dup` shares them. The owner is who `SIGIO`
//! and `SIGURG` go to when `O_ASYNC` is on, and the signal is what is sent
//! in place of `SIGIO` when it is not 0. `SIGIO` is sent: see [`sigio`],
//! which watches each `O_ASYNC` description for its readiness edges.
//! `SIGURG` (TCP out-of-band data) is not.
//!
//! nginx is one: its master gives each worker a channel (a socketpair)
//! and does `FIOASYNC` and then `F_SETOWN` on it, and a failed `F_SETOWN`
//! is an `alert` that closes the channel and gives up on the worker. Before
//! this the command was `EINVAL`, and nginx started with no worker at all.
//!
//! The `_EX` pair matters for every glibc program: glibc implements
//! `fcntl(fd, F_GETOWN)` by sending `F_GETOWN_EX` and turning the answer
//! back into a number (`sysdeps/unix/sysv/linux/fcntl_nocancel.c`,
//! `__fcntl64_nocancel_adjusted`), with no fallback, so while `F_GETOWN_EX`
//! was `EINVAL` so was every glibc `F_GETOWN`. musl sends it first too and
//! falls back to `F_GETOWN` on `EINVAL`.
//!
//! The table holds a weak reference to each description, so it keeps no
//! file open; a description that is gone is pruned on the next set.

use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use kernel_hal::user::{UserInPtr, UserOutPtr};
use linux_object::error::{LxError, LxResult};
use linux_object::fs::{FileLike, OpenFlags};
use linux_object::process::LinuxProcess;
use lock::Mutex;

mod sigio;
pub(crate) use sigio::{any_due as sigio_due, run_due as run_sigio_due};

/// `F_SETOWN`.
pub(super) const F_SETOWN: usize = 8;
/// `F_GETOWN`.
pub(super) const F_GETOWN: usize = 9;
/// `F_SETSIG`.
const F_SETSIG: usize = 10;
/// `F_GETSIG`.
const F_GETSIG: usize = 11;
/// `F_SETOWN_EX`.
const F_SETOWN_EX: usize = 15;
/// `F_GETOWN_EX`.
const F_GETOWN_EX: usize = 16;

/// `_NSIG`: `valid_signal` takes 0 up to this, both included.
const NSIG: usize = 64;

/// `struct f_owner_ex` (`<fcntl.h>`): `{ int type; pid_t pid; }`.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
struct FOwnerEx {
    kind: i32,
    pid: i32,
}

/// What kind of id an owner is: `F_OWNER_TID` (0), `F_OWNER_PID` (1) or
/// `F_OWNER_PGRP` (2), which Linux keeps as `PIDTYPE_PID`, `PIDTYPE_TGID`
/// and `PIDTYPE_PGID`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Tid,
    Pid,
    Pgrp,
}

impl Kind {
    fn from_ex(kind: i32) -> Option<Self> {
        match kind {
            0 => Some(Kind::Tid),
            1 => Some(Kind::Pid),
            2 => Some(Kind::Pgrp),
            _ => None,
        }
    }

    fn to_ex(self) -> i32 {
        match self {
            Kind::Tid => 0,
            Kind::Pid => 1,
            Kind::Pgrp => 2,
        }
    }
}

/// One description's `f_owner`. A description nobody set anything on has
/// no entry and reads as `{Tid, 0, 0}`: Linux's `fown_struct` starts zeroed,
/// and a zero `pid_type` is `PIDTYPE_PID`, which `f_getown_ex` reports as
/// `F_OWNER_TID`.
#[derive(Clone)]
struct Fown {
    kind: Kind,
    /// The pid, tid or group; 0 for nobody.
    id: i32,
    /// `F_SETSIG`'s signal; 0 for plain `SIGIO`.
    signum: u8,
    /// The real and effective uid of whoever set the owner, at that moment
    /// (`f_modown`): what `sigio_perm` holds against the owner each time a
    /// signal is due, so a file handed to another user cannot be made to
    /// signal on the first user's behalf.
    uid: u32,
    euid: u32,
    /// The Landlock domain of whoever set the owner (`hook_file_set_fowner`):
    /// a signal it scopes reaches only processes in that domain.
    landlock: Option<linux_object::landlock::Subject>,
    /// The process that set the owner: its own threads are always reached.
    setter_pid: u64,
}

const NOBODY: Fown = Fown {
    kind: Kind::Tid,
    id: 0,
    signum: 0,
    uid: 0,
    euid: 0,
    landlock: None,
    setter_pid: 0,
};

/// `sock_do_ioctl`'s owner requests, on a socket only: `FIOSETOWN` and
/// `SIOCSPGRP` read an int and are `f_setown`, `FIOGETOWN` and `SIOCGPGRP`
/// write `f_getown`. `None` for any other request or file.
pub(super) fn socket_ioctl(
    file: &Arc<dyn FileLike>,
    proc: &LinuxProcess,
    fd: linux_object::fs::FileDesc,
    request: usize,
    arg: usize,
) -> Option<LxResult<usize>> {
    const FIOSETOWN: usize = 0x8901;
    const SIOCSPGRP: usize = 0x8902;
    const FIOGETOWN: usize = 0x8903;
    const SIOCGPGRP: usize = 0x8904;
    if !matches!(request, FIOSETOWN | SIOCSPGRP | FIOGETOWN | SIOCGPGRP) || !file.is_socket() {
        return None;
    }
    Some(if matches!(request, FIOGETOWN | SIOCGPGRP) {
        UserOutPtr::<i32>::from(arg)
            .write(owner(file))
            .map(|_| 0)
            .map_err(Into::into)
    } else {
        UserInPtr::<i32>::from(arg)
            .read()
            .map_err(Into::into)
            .and_then(|who| {
                fcntl(file, proc, fd, F_SETOWN, who as isize as usize)
                    .unwrap_or(Err(LxError::EINVAL))
            })
    })
}

/// `fcntl`'s owner and signal commands: `None` when `cmd` is none of them,
/// so the caller goes on with its own.
pub(super) fn fcntl(
    file: &Arc<dyn FileLike>,
    proc: &LinuxProcess,
    fd: linux_object::fs::FileDesc,
    cmd: usize,
    arg: usize,
) -> Option<LxResult<usize>> {
    let exists = |id: u64| {
        linux_object::process::find_task(id).is_some()
            || linux_object::process::find_thread(id).is_some()
    };
    let setter = || {
        let cred = proc.credentials();
        (cred.ruid, cred.euid)
    };
    Some(match cmd {
        F_GETOWN => Ok(owner(file) as isize as usize),
        F_SETOWN => set_owner(file, arg as i32, exists, setter).map(|_| 0),
        F_GETOWN_EX => {
            // `f_getown_ex`: the kind and the id, the id never negative.
            let fown = get(file);
            let ex = FOwnerEx {
                kind: fown.kind.to_ex(),
                pid: fown.id,
            };
            UserOutPtr::<FOwnerEx>::from(arg)
                .write(ex)
                .map(|_| 0)
                .map_err(Into::into)
        }
        F_SETOWN_EX => UserInPtr::<FOwnerEx>::from(arg)
            .read()
            .map_err(Into::into)
            .and_then(|ex| set_owner_ex(file, ex, exists, setter))
            .map(|_| 0),
        F_GETSIG => Ok(get(file).signum as usize),
        // `valid_signal(argi)`: the argument is taken as an int, so a
        // negative one is a huge unsigned number and refused with the rest.
        F_SETSIG => {
            let signum = arg as i32 as isize as usize;
            if signum > NSIG {
                Err(LxError::EINVAL)
            } else {
                update(file, |fown| fown.signum = signum as u8);
                Ok(0)
            }
        }
        F_NOTIFY => dnotify(file, proc, fd, arg as u32).map(|_| 0),
        _ => return None,
    })
}

/// `F_NOTIFY` (dnotify).
const F_NOTIFY: usize = 1026;

/// `fcntl_dirnotify`: watch the directory `file` is, with the caller as
/// its owner (`__f_setown(filp, task_pid(current), PIDTYPE_TGID)`).
fn dnotify(
    file: &Arc<dyn FileLike>,
    proc: &LinuxProcess,
    fd: linux_object::fs::FileDesc,
    arg: u32,
) -> LxResult<()> {
    use linux_object::fs::dnotify;
    if arg & !dnotify::DN_MULTISHOT == 0 {
        dnotify::flush(file);
        return Ok(());
    }
    let inode = file
        .downcast_ref::<linux_object::fs::File>()
        .map(|f| f.inode())
        .ok_or(LxError::ENOTDIR)?;
    if inode.metadata()?.type_ != linux_object::fs::vfs::FileType::Dir {
        return Err(LxError::ENOTDIR);
    }
    let key = linux_object::fs::inotify::registry::key_of(&*inode).ok_or(LxError::ENOTDIR)?;
    let me = linux_object::landlock::current_pid() as i32;
    let cred = proc.credentials();
    set_owner(file, me, |_| true, || (cred.ruid, cred.euid))?;
    dnotify::set(key, file, i32::from(fd), arg, send_dnotify);
    Ok(())
}

/// `send_sigio(&filp->f_owner, fd, POLL_MSG)` for dnotify.
fn send_dnotify(file: &Arc<dyn FileLike>, fd: i32) {
    sigio::send(&get(file), fd, linux_object::signal::SignalCode::POLL_MSG);
}

/// The owners and signals set, by description.
static OWNERS: Mutex<Vec<(Weak<dyn FileLike>, Fown)>> = Mutex::new(Vec::new());

fn same(entry: &Weak<dyn FileLike>, file: &Arc<dyn FileLike>) -> bool {
    // Only the data pointer: two `dyn` pointers to one object can carry
    // different vtables.
    core::ptr::addr_eq(entry.as_ptr(), Arc::as_ptr(file))
}

/// `F_SETFL` and `FIOASYNC`: `file.set_flags(flags)`, and then `setfl`'s
/// `->fasync` call when `O_ASYNC` went on or off, which starts or stops the
/// watch that sends the owner its signal. `fd` is the descriptor the flag
/// was set through, which an `F_SETSIG` signal reports in `si_fd`: Linux
/// records it at this moment too (`fasync_helper`).
///
/// `O_ASYNC` given to `open(2)` starts nothing, here as in Linux
/// (`open(2)`, BUGS): only these two calls reach `->fasync`.
pub(super) fn set_flags(
    file: &Arc<dyn FileLike>,
    fd: linux_object::fs::FileDesc,
    flags: OpenFlags,
) -> LxResult<()> {
    file.set_flags(flags)?;
    sigio::fasync(
        file,
        usize::from(fd) as i32,
        flags.contains(OpenFlags::ASYNC),
    );
    Ok(())
}

fn get(file: &Arc<dyn FileLike>) -> Fown {
    OWNERS
        .lock()
        .iter()
        .find(|(entry, _)| entry.strong_count() > 0 && same(entry, file))
        .map_or(NOBODY, |(_, fown)| fown.clone())
}

/// Changes `file`'s entry with `change`, making one if there is none, and
/// prunes every entry whose description is gone. An entry back to its
/// zero state is dropped, since no entry reads the same.
fn update(file: &Arc<dyn FileLike>, change: impl FnOnce(&mut Fown)) {
    let mut owners = OWNERS.lock();
    let mut fown = owners
        .iter()
        .find(|(entry, _)| entry.strong_count() > 0 && same(entry, file))
        .map_or(NOBODY, |(_, fown)| fown.clone());
    change(&mut fown);
    owners.retain(|(entry, _)| entry.strong_count() > 0 && !same(entry, file));
    let owned = fown.id != 0;
    if owned || fown.signum != 0 || fown.kind != Kind::Tid {
        owners.push((Arc::downgrade(file), fown));
    }
    drop(owners);
    sigio::owner_changed(file, owned);
}

/// The owner `file` was given, 0 for none (`F_GETOWN`): `f_getown`
/// answers minus the id for a group and the id itself otherwise.
pub(super) fn owner(file: &Arc<dyn FileLike>) -> i32 {
    let fown = get(file);
    match fown.kind {
        Kind::Pgrp => -fown.id,
        _ => fown.id,
    }
}

/// Gives `file` the owner `who` (`F_SETOWN`): a pid when positive, a
/// process group when negative, nobody when 0. `exists` says whether a pid
/// names a task, which is `f_setown`'s `find_vpid`: one that names nobody
/// is `ESRCH`, and `INT_MIN`, which has no positive, is `EINVAL`.
/// The signal of a lease being broken, to the owner of `file` (`lease_break_callback`
/// -> `kill_fasync(.., SIGIO, POLL_MSG)`).
pub(super) fn lease_break_signal(file: &Arc<dyn FileLike>, fd: i32) {
    sigio::send(&get(file), fd, linux_object::signal::SignalCode::POLL_MSG);
}

pub(super) fn set_owner(
    file: &Arc<dyn FileLike>,
    who: i32,
    exists: impl Fn(u64) -> bool,
    setter: impl FnOnce() -> (u32, u32),
) -> LxResult<()> {
    if who == i32::MIN {
        return Err(LxError::EINVAL);
    }
    if who != 0 && !exists(who.unsigned_abs() as u64) {
        return Err(LxError::ESRCH);
    }
    // `f_setown`: `PIDTYPE_TGID`, or `PIDTYPE_PGID` for a negative number.
    let kind = if who < 0 { Kind::Pgrp } else { Kind::Pid };
    let (uid, euid) = setter();
    update(file, |fown| {
        fown.kind = kind;
        fown.id = who.abs();
        fown.uid = uid;
        fown.euid = euid;
        fown.landlock = linux_object::landlock::current().filter(|s| s.is_on());
        fown.setter_pid = linux_object::landlock::current_pid();
    });
    Ok(())
}

/// `f_setown_ex`: a type that is not one of the three is `EINVAL`, an id
/// that names nobody is `ESRCH`, and an id of 0 clears the owner but keeps
/// the type, as `__f_setown` with a NULL pid does.
fn set_owner_ex(
    file: &Arc<dyn FileLike>,
    ex: FOwnerEx,
    exists: impl Fn(u64) -> bool,
    setter: impl FnOnce() -> (u32, u32),
) -> LxResult<()> {
    let kind = Kind::from_ex(ex.kind).ok_or(LxError::EINVAL)?;
    // `find_vpid` of a negative number finds nothing.
    if ex.pid != 0 && (ex.pid < 0 || !exists(ex.pid as u64)) {
        return Err(LxError::ESRCH);
    }
    let (uid, euid) = setter();
    update(file, |fown| {
        fown.kind = kind;
        fown.id = ex.pid;
        fown.uid = uid;
        fown.euid = euid;
        fown.landlock = linux_object::landlock::current().filter(|s| s.is_on());
        fown.setter_pid = linux_object::landlock::current_pid();
    });
    Ok(())
}

#[cfg(test)]
mod sigio_tests;
/// `FIOSETOWN`, `SIOCSPGRP`, `FIOGETOWN` and `SIOCGPGRP` on a socket.
#[cfg(test)]
mod socket_ioctl_tests;
#[cfg(test)]
mod tests;
