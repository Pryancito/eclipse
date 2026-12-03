//! The controlling terminal (ctty): which terminal a session has, and what
//! happens to the session when the terminal or its leader goes away.
//!
//! Linux keeps a pointer on each process (`signal->tty`, shared by a whole
//! thread group and copied by `fork`) and the session on each terminal
//! (`tty->ctrl.session`, next to the foreground group `tty->ctrl.pgrp`).
//! `drivers/tty/tty_jobctrl.c` is the whole of the rules, and this file
//! follows it:
//!
//! - **Taking one.** A session leader with no terminal that opens a terminal
//!   no session has, without `O_NOCTTY`, takes it (`tty_open_proc_set_tty`);
//!   so does `TIOCSCTTY` (`tiocsctty`), which also lets `CAP_SYS_ADMIN` steal
//!   one with `arg == 1`. Either way the terminal's foreground group becomes
//!   the leader's group (`__proc_set_tty`). `/dev/tty`, `/dev/tty0`,
//!   `/dev/console` and a pty master are never taken by an open.
//! - **Keeping it.** `fork` copies the pointer, `setsid` clears it
//!   (`ksys_setsid` -> `proc_clear_tty`), `execve` leaves it alone.
//! - **Losing it.** `TIOCNOTTY` from the leader, the leader's exit and a
//!   hangup all clear the terminal's session and every member's pointer.
//!   The leader's exit on a pty sends `SIGHUP` to the foreground group
//!   (`disassociate_ctty(1)`); a hangup sends `SIGHUP` + `SIGCONT` to the
//!   session leader (`tty_signal_session_leader`) and remembers the
//!   foreground group in its `tty_old_pgrp`, which the leader's own exit
//!   then hangs up.
//!
//! What this keeps:
//!
//! - **On each process**, a [`Link`] in `LinuxProcessInner`: the terminal
//!   and `tty_old_pgrp`. The terminal is held by `Arc<Pty>` for a pty, which
//!   keeps the pair's state alive and not its master file, as `tty_kref`
//!   does; nothing on the terminal points back at processes, so there is no
//!   cycle.
//! - **On each terminal**, an atomic session id, 0 for none: in the VT's
//!   `TtyState` and in `Pty`. Every tty-side word is atomic, so no tty lock
//!   is ever taken.
//!
//! Lock order: a process's `inner` is never held while a terminal or the
//! census is asked anything. `LinuxProcess::with_ctty` runs a closure under
//! the lock and every closure here only copies the [`Link`] in or out.
//!
//! Not covered: a serial line (`/dev/ttyS*`) has no foreground group in this
//! kernel at all, so it is not a terminal here and its ctty ioctls stay
//! `ENOTTY`; the legacy `devfs::pty` pairs, which `/dev/ptmx` no longer
//! mints, likewise. A VT is never hung up (Linux's `tty_vhangup_session` on
//! a VT leader's exit also makes every open file of it return `EIO`, and
//! nothing here does that), so a VT leader's exit only gives the terminal
//! back.
//!
//! `tty.ctty=0` on the kernel command line ([`set_strict`]) turns the strict
//! answers off: the ioctls answer as before this file existed (everything is
//! `Ok`, `TIOCGSID` guesses, `/dev/tty` picks a terminal from fds 0 to 2) and
//! no hangup signal is sent beyond the foreground group's on a master close.
//! The terminal is still recorded, so `/proc/<pid>/stat` is right either way.

use super::pty::{Pty, PtyMaster, PtySlave};
use super::stdio::{self, CurrentVtTty, Stdin, Stdout};
use super::{File, FileLike, OpenFlags};
use crate::error::{LxError, LxResult};
use crate::process::{
    all_live_processes, effective_pgid, effective_sid, find_task, foreground_group_verdict,
    send_signal_to_process, LinuxProcess, ProcessExt, CAP_SYS_ADMIN,
};
use crate::signal::Signal;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use rcore_fs::vfs::INode;
use zircon_object::object::{KernelObject, KoID};
use zircon_object::task::Process;

static STRICT: AtomicBool = AtomicBool::new(true);

/// `tty.ctty`: on (the default), the controlling terminal is enforced as
/// Linux enforces it; off, the ioctls and `/dev/tty` answer as they did
/// before it was recorded. See the module documentation.
pub fn set_strict(on: bool) {
    STRICT.store(on, Ordering::Relaxed);
}

/// Whether [`set_strict`] left enforcement on.
pub fn strict() -> bool {
    STRICT.load(Ordering::Relaxed)
}

/// A terminal that can be a controlling terminal.
#[derive(Clone)]
pub enum Ctty {
    /// Virtual terminal `n` (`/dev/tty{n+1}`).
    Vt(u8),
    /// A pseudo-terminal pair, by its slave `/dev/pts/N`.
    Pty(Arc<Pty>),
}

impl PartialEq for Ctty {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Ctty::Vt(a), Ctty::Vt(b)) => a == b,
            (Ctty::Pty(a), Ctty::Pty(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
}

impl core::fmt::Debug for Ctty {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Ctty::Vt(n) => write!(f, "tty{}", *n as usize + 1),
            Ctty::Pty(p) => write!(f, "pts/{}", p.id()),
        }
    }
}

/// `TTY_MAJOR`, the VTs'.
const TTY_MAJOR: u64 = 4;
/// `UNIX98_PTY_SLAVE_MAJOR`, the first of the pty slaves'.
const PTS_MAJOR: u64 = 136;

impl Ctty {
    fn session_cell(&self) -> &AtomicU64 {
        match self {
            Ctty::Vt(n) => stdio::vt_session(*n as usize),
            Ctty::Pty(p) => p.session_cell(),
        }
    }

    /// The session this terminal is the controlling terminal of, 0 for none.
    pub fn session(&self) -> KoID {
        self.session_cell().load(Ordering::Acquire)
    }

    /// Give the terminal to `sid` if no session has it.
    fn claim(&self, sid: KoID) -> bool {
        self.session_cell()
            .compare_exchange(0, sid, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// Take the terminal away from `sid`, if it is still that session's.
    fn release(&self, sid: KoID) -> bool {
        self.session_cell()
            .compare_exchange(sid, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// The foreground process group, 0 for none.
    pub fn fg_pgrp(&self) -> i32 {
        match self {
            Ctty::Vt(n) => stdio::vt_foreground_pgrp(*n as usize),
            Ctty::Pty(p) => p.fg_pgrp(),
        }
    }

    fn set_fg_pgrp(&self, pgid: i32) {
        match self {
            Ctty::Vt(n) => stdio::set_vt_foreground_pgrp(*n as usize, pgid),
            Ctty::Pty(p) => p.set_fg_pgrp(pgid),
        }
    }

    /// `new_encode_dev(tty_devnum(tty))`, field 7 of `/proc/<pid>/stat`:
    /// `4:(n+1)` for a VT and `136:N` for `/dev/pts/N`, with a minor past
    /// 255 split the way `new_encode_dev` splits it.
    pub fn tty_nr(&self) -> u64 {
        match self {
            Ctty::Vt(n) => new_encode_dev(TTY_MAJOR, *n as u64 + 1),
            Ctty::Pty(p) => new_encode_dev(PTS_MAJOR, p.id() as u64),
        }
    }
}

/// `new_encode_dev(MKDEV(major, minor))` (`include/linux/kdev_t.h`): the low
/// byte of the minor, the major, and the rest of the minor above both.
fn new_encode_dev(major: u64, minor: u64) -> u64 {
    (minor & 0xff) | (major << 8) | ((minor & !0xff) << 12)
}

/// What a process keeps of its controlling terminal: `signal->tty` and
/// `signal->tty_old_pgrp`.
#[derive(Default)]
pub struct Link {
    tty: Option<Ctty>,
    /// The foreground group when a hangup took the terminal away; hung up in
    /// turn when this (leader) process exits.
    old_pgrp: i32,
}

impl Link {
    /// What a `fork` child starts with: the same terminal (`copy_signal`:
    /// `sig->tty = tty_kref_get(current->signal->tty)`) and no old group.
    pub(crate) fn forked(&self) -> Self {
        Link {
            tty: self.tty.clone(),
            old_pgrp: 0,
        }
    }
}

/// The controlling terminal of `lp`, if any.
pub fn of_process(lp: &LinuxProcess) -> Option<Ctty> {
    lp.with_ctty(|l| l.tty.clone())
}

/// Whether `proc` leads its session (`signal->leader`): an unset sid
/// resolves to the pid, so every process the kernel starts is one.
fn is_leader(proc: &Arc<Process>) -> bool {
    effective_sid(proc) == proc.id()
}

/// The terminal an open file is, and whether it is a pty master. `None` for
/// anything that is not a terminal this file tracks (see the module docs).
pub fn of_file(file: &dyn FileLike) -> Option<(Ctty, bool)> {
    let file = file.downcast_ref::<File>()?;
    let inode = file.inode();
    of_inode(&inode)
}

fn of_inode(inode: &Arc<dyn INode>) -> Option<(Ctty, bool)> {
    if let Some(stdin) = inode.downcast_ref::<Stdin>() {
        return Some((Ctty::Vt(stdin.vt() as u8), false));
    }
    if let Some(stdout) = inode.downcast_ref::<Stdout>() {
        return Some((Ctty::Vt(stdout.vt() as u8), false));
    }
    // `/dev/tty0` and `/dev/console` route their ioctls to the VT on screen.
    if inode.downcast_ref::<CurrentVtTty>().is_some() {
        return Some((Ctty::Vt(kernel_hal::console::active_vt() as u8), false));
    }
    if let Some(slave) = inode.downcast_ref::<PtySlave>() {
        return Some((Ctty::Pty(slave.pair().clone()), false));
    }
    if let Some(master) = inode.downcast_ref::<PtyMaster>() {
        return Some((Ctty::Pty(master.pair().clone()), true));
    }
    None
}

/// Make `tty` the controlling terminal of `proc`'s session, which `proc`
/// leads (`__proc_set_tty`): the terminal's session is `sid` already, and
/// its foreground group becomes `proc`'s group.
fn set_ctty(proc: &Arc<Process>, tty: &Ctty) {
    tty.set_fg_pgrp(effective_pgid(proc) as i32);
    if let Some(lp) = proc.try_linux() {
        lp.with_ctty(|l| {
            l.tty = Some(tty.clone());
            l.old_pgrp = 0;
        });
    }
}

/// A kernel-started shell on VT `vt`: it leads a session of its own (its
/// sid is unset), and the VT is its controlling terminal, as a getty's
/// `setsid` + open would make it. Without this the per-VT shells would have
/// no terminal and no job control.
pub fn attach_console(proc: &Arc<Process>, vt: usize) {
    let tty = Ctty::Vt(vt as u8);
    tty.session_cell()
        .store(effective_sid(proc), Ordering::Release);
    if let Some(lp) = proc.try_linux() {
        lp.with_ctty(|l| {
            l.tty = Some(tty);
            l.old_pgrp = 0;
        });
    }
}

/// An open that may take a controlling terminal (`tty_open_proc_set_tty`):
/// the caller leads its session and has none, the open is not `O_NOCTTY`
/// and can read, the file is a terminal no session has, and it is not one
/// of the names that only ever stand for one (`path`).
pub fn on_open(proc: &Arc<Process>, file: &dyn FileLike, flags: OpenFlags, path: &str) {
    if flags.contains(OpenFlags::NOCTTY) || !flags.readable() {
        return;
    }
    if matches!(
        path,
        "/dev/tty" | "/dev/tty0" | "/dev/console" | "/dev/ptmx"
    ) {
        return;
    }
    let Some(file) = file.downcast_ref::<File>() else {
        return;
    };
    let inode = file.inode();
    if inode.downcast_ref::<CurrentVtTty>().is_some() {
        return;
    }
    let Some((tty, false)) = of_inode(&inode) else {
        return;
    };
    let Some(lp) = proc.try_linux() else {
        return;
    };
    if !is_leader(proc) || lp.with_ctty(|l| l.tty.is_some()) {
        return;
    }
    if tty.claim(proc.id()) {
        set_ctty(proc, &tty);
    }
}

/// `/dev/tty`: the caller's controlling terminal, opened again, and `ENXIO`
/// with none (`tty_open_current_tty`). A pty whose master is gone is `EIO`,
/// as a hung-up terminal answers.
pub fn controlling_inode(lp: &LinuxProcess) -> LxResult<Arc<dyn INode>> {
    match of_process(lp).ok_or(LxError::ENXIO)? {
        Ctty::Vt(n) => Ok(stdio::vt_stdin(n as usize)),
        Ctty::Pty(p) => super::pty::reopen_pts(p.id()).ok_or(LxError::EIO),
    }
}

/// Every process of session `sid` whose terminal is `tty` loses it
/// (`session_clear_tty`). One process lock at a time.
fn clear_session(sid: KoID, tty: &Ctty) {
    for p in all_live_processes() {
        if effective_sid(&p) != sid {
            continue;
        }
        if let Some(lp) = p.try_linux() {
            lp.with_ctty(|l| {
                if l.tty.as_ref() == Some(tty) {
                    l.tty = None;
                }
            });
        }
    }
}

/// `kill_pgrp(pgrp, sig)` for the members of `pgid` in session `sid`. The
/// session is asked because a group number is only a number here (Linux
/// holds a `struct pid`), and a group that died and whose number came back
/// must not be hung up for a terminal it never had.
fn signal_group(pgid: i32, sid: KoID, sig: Signal) {
    if pgid <= 0 {
        return;
    }
    for p in all_live_processes() {
        if effective_pgid(&p) == pgid as KoID && effective_sid(&p) == sid {
            let _ = send_signal_to_process(p.id() as usize, sig);
        }
    }
}

/// `disassociate_ctty`: the session leader `proc` gives up its terminal,
/// from `TIOCNOTTY` (`on_exit == false`) or its exit.
fn disassociate(proc: &Arc<Process>, on_exit: bool) {
    let Some(lp) = proc.try_linux() else {
        return;
    };
    let sid = proc.id();
    let (tty, old_pgrp) = lp.with_ctty(|l| (l.tty.take(), core::mem::take(&mut l.old_pgrp)));
    match tty {
        Some(tty) => {
            let ours = tty.session() == sid;
            if ours && strict() {
                let fg = tty.fg_pgrp();
                // On a pty the exit hangs up the foreground group, and so
                // does TIOCNOTTY (with a SIGCONT to wake a stopped job). On
                // a VT Linux hangs the terminal up instead, which this
                // kernel does not do (see the module docs).
                let pty = matches!(tty, Ctty::Pty(_));
                if !on_exit || pty {
                    signal_group(fg, sid, Signal::SIGHUP);
                    if !on_exit {
                        signal_group(fg, sid, Signal::SIGCONT);
                    }
                }
                tty.set_fg_pgrp(0);
            }
            if ours {
                tty.release(sid);
            }
            clear_session(sid, &tty);
        }
        None if on_exit && strict() => {
            signal_group(old_pgrp, sid, Signal::SIGHUP);
            signal_group(old_pgrp, sid, Signal::SIGCONT);
        }
        None => {}
    }
}

/// A process died: if it led its session, its terminal is hung up as
/// `do_exit` -> `disassociate_ctty(1)` does.
pub fn on_exit(proc: &Arc<Process>) {
    if is_leader(proc) {
        disassociate(proc, true);
    }
}

/// The master of `pty` closed (`pty_close` -> `tty_vhangup`).
///
/// The foreground group gets `SIGHUP`, which this kernel always did and
/// Linux leaves to the session leader to pass on (bash does, busybox ash
/// does not): a `top` left in the foreground of a closed window would
/// otherwise read EOF for ever. Then, if the pty is a session's terminal,
/// the leader gets `SIGHUP` + `SIGCONT` and remembers the foreground group
/// (`tty_signal_session_leader`), and the session loses the terminal.
pub fn hangup(pty: &Arc<Pty>) {
    let tty = Ctty::Pty(pty.clone());
    let fg = tty.fg_pgrp();
    if fg > 0 {
        let _ = crate::process::send_signal_to_pgrp(fg as usize, Signal::SIGHUP);
    }
    let sid = tty.session();
    if sid == 0 {
        return;
    }
    if strict() {
        if let Some(leader) = find_task(sid) {
            if let Some(lp) = leader.try_linux() {
                lp.with_ctty(|l| l.old_pgrp = fg);
            }
            let _ = send_signal_to_process(sid as usize, Signal::SIGHUP);
            let _ = send_signal_to_process(sid as usize, Signal::SIGCONT);
        }
    }
    clear_session(sid, &tty);
    tty.release(sid);
}

/// `tiocsctty`: make `tty` the controlling terminal of the caller.
/// `readable` is whether the fd was opened for reading, `steal` is
/// `arg == 1`.
pub fn tiocsctty(proc: &Arc<Process>, tty: &Ctty, readable: bool, steal: bool) -> LxResult<()> {
    let lp = proc.linux();
    let sid = effective_sid(proc);
    let leader = sid == proc.id();
    if leader && tty.session() == sid {
        return Ok(());
    }
    if !leader || lp.with_ctty(|l| l.tty.is_some()) {
        return Err(LxError::EPERM);
    }
    let admin = lp.capable(CAP_SYS_ADMIN);
    // "Don't let a process that only has write access to the tty obtain the
    // privileges associated with having a tty as controlling terminal."
    if !readable && !admin {
        return Err(LxError::EPERM);
    }
    if !tty.claim(sid) {
        if !(steal && admin) {
            return Err(LxError::EPERM);
        }
        let other = tty.session();
        clear_session(other, tty);
        tty.session_cell().store(sid, Ordering::Release);
    }
    set_ctty(proc, tty);
    Ok(())
}

/// `TIOCNOTTY`: give the controlling terminal up. `ENOTTY` unless `tty` is
/// it; a leader takes the whole session's with it (`no_tty`).
pub fn tiocnotty(proc: &Arc<Process>, tty: &Ctty, master: bool) -> LxResult<()> {
    let lp = proc.linux();
    if master || of_process(lp).as_ref() != Some(tty) {
        return Err(LxError::ENOTTY);
    }
    if is_leader(proc) {
        disassociate(proc, false);
    } else {
        lp.with_ctty(|l| l.tty = None);
    }
    Ok(())
}

/// The check `tiocgpgrp` and `tiocgsid` share: on anything but a pty
/// master, the terminal must be the caller's own.
pub fn check_own(lp: &LinuxProcess, tty: &Ctty, master: bool) -> LxResult<()> {
    if !master && of_process(lp).as_ref() != Some(tty) {
        return Err(LxError::ENOTTY);
    }
    Ok(())
}

/// `tiocgsid`: the session of `tty`, `ENOTTY` when it is not the caller's
/// terminal (a master is exempt) or has no session.
pub fn tiocgsid(lp: &LinuxProcess, tty: &Ctty, master: bool) -> LxResult<KoID> {
    check_own(lp, tty, master)?;
    match tty.session() {
        0 => Err(LxError::ENOTTY),
        sid => Ok(sid),
    }
}

/// `tiocspgrp`'s verdict on `pgid`, in its order: `EINVAL` for a negative
/// one, `ENOTTY` unless `tty` is the caller's terminal and its session the
/// caller's, then `ESRCH` and `EPERM` ([`foreground_group_verdict`]).
pub fn tiocspgrp_verdict(proc: &Arc<Process>, tty: &Ctty, pgid: i32) -> LxResult<()> {
    if pgid < 0 {
        return Err(LxError::EINVAL);
    }
    if of_process(proc.linux()).as_ref() != Some(tty) || tty.session() != effective_sid(proc) {
        return Err(LxError::ENOTTY);
    }
    foreground_group_verdict(proc, pgid)
}

/// Fields 7 and 8 of `/proc/<pid>/stat`: `tty_nr`, and `tpgid`, the
/// terminal's foreground group; `(0, -1)` with no terminal (`do_task_stat`).
pub fn stat_fields(lp: &LinuxProcess) -> (i64, i64) {
    match of_process(lp) {
        Some(tty) => (tty.tty_nr() as i64, tty.fg_pgrp().max(0) as i64),
        None => (0, -1),
    }
}

#[cfg(test)]
mod tests;
