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
//! - **On each terminal**, an [`Owner`]: the session id, 0 for none, and a
//!   generation; in the VT's `TtyState` and in `Pty`. Both words are atomic,
//!   so a reader takes no lock; every writer holds [`TTY_LOCK`].
//!
//! Lock order: [`TTY_LOCK`] (Linux's `tty_lock` and the session's
//! `siglock` in one), then a process's `inner`. Every change of which
//! session has which terminal -- a claim and the link that goes with it, a
//! release, a hangup, a steal -- is made under `TTY_LOCK`, so the check that
//! a leader has no terminal and the claim that follows are one step. A
//! process's `inner` is never held while a terminal or the census is asked
//! anything: `LinuxProcess::with_ctty` runs a closure under it and every
//! closure here only copies the [`Link`] in or out. No signal is sent and no
//! census is taken or dropped under `TTY_LOCK` (a signal can end a process,
//! and an exit comes back here).
//!
//! A `fork` copies its parent's link before the child is in the job tree,
//! where a teardown's walk over the session cannot see it. So a link also
//! carries the terminal's generation, which every teardown bumps: a link
//! made before the terminal was last taken away is no link at all
//! ([`Link::current`]), wherever it was copied to.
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
use super::stdio::{self, Stdin, Stdout};
use super::{File, FileLike, OpenFlags};
use crate::error::{LxError, LxResult};
use crate::process::{
    all_live_processes, effective_pgid, effective_sid, foreground_group_verdict,
    send_signal_to_process, LinuxProcess, ProcessExt, CAP_SYS_ADMIN,
};
use crate::signal::Signal;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::any::Any;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use kernel_hal::sync::Mutex;
use rcore_fs::vfs::{make_rdev, FileType, INode, Metadata, PollStatus, Timespec};
use zircon_object::object::{KernelObject, KoID};
use zircon_object::task::Process;

static STRICT: AtomicBool = AtomicBool::new(true);

/// See the module documentation: `tty_lock` + `siglock`.
static TTY_LOCK: Mutex<()> = Mutex::new(());

/// What a terminal keeps of the session it is the controlling terminal of:
/// `tty->ctrl.session` (0 for none), and how many times a session has lost
/// it, which a [`Link`] is checked against.
#[derive(Default)]
pub struct Owner {
    session: AtomicU64,
    generation: AtomicU64,
}

impl Owner {
    /// No session, never had one.
    pub const fn new() -> Self {
        Owner {
            session: AtomicU64::new(0),
            generation: AtomicU64::new(0),
        }
    }
}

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
    fn owner(&self) -> &Owner {
        match self {
            Ctty::Vt(n) => stdio::vt_session(*n as usize),
            Ctty::Pty(p) => p.session_cell(),
        }
    }

    /// The session this terminal is the controlling terminal of, 0 for none.
    pub fn session(&self) -> KoID {
        self.owner().session.load(Ordering::Acquire)
    }

    fn generation(&self) -> u64 {
        self.owner().generation.load(Ordering::Acquire)
    }

    /// Give the terminal to `sid` if no session has it. Under [`TTY_LOCK`].
    fn claim(&self, sid: KoID) -> bool {
        self.owner()
            .session
            .compare_exchange(0, sid, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// Take the terminal away from `sid`, if it is still that session's,
    /// and with it every link to it made so far. Under [`TTY_LOCK`].
    fn release(&self, sid: KoID) -> bool {
        let owner = self.owner();
        let done = owner
            .session
            .compare_exchange(sid, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok();
        if done {
            owner.generation.fetch_add(1, Ordering::AcqRel);
        }
        done
    }

    /// Give the terminal to `sid` whoever had it, and void every link to it
    /// made so far (a steal, or a console handed to its shell). Under
    /// [`TTY_LOCK`].
    fn hand_over(&self, sid: KoID) {
        let owner = self.owner();
        owner.generation.fetch_add(1, Ordering::AcqRel);
        owner.session.store(sid, Ordering::Release);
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
    /// The terminal, and its generation when the link was made.
    tty: Option<(Ctty, u64)>,
    /// The foreground group when a hangup took the terminal away; hung up in
    /// turn when this (leader) process exits.
    old_pgrp: i32,
}

impl Link {
    /// What a `fork` child starts with: the same terminal (`copy_signal`:
    /// `sig->tty = tty_kref_get(current->signal->tty)`) and no old group.
    pub(crate) fn forked(&self) -> Self {
        Link {
            tty: self
                .current()
                .and(self.tty.as_ref())
                .map(|(tty, generation)| (tty.clone(), *generation)),
            old_pgrp: 0,
        }
    }

    /// The terminal, unless it was taken away from the session since this
    /// link was made (see the module documentation).
    fn current(&self) -> Option<&Ctty> {
        match &self.tty {
            Some((tty, generation)) if tty.generation() == *generation => Some(tty),
            _ => None,
        }
    }

    /// Link to `tty` as it is now. Under [`TTY_LOCK`].
    fn set(&mut self, tty: Ctty) {
        let generation = tty.generation();
        self.tty = Some((tty, generation));
        self.old_pgrp = 0;
    }

    fn take(&mut self) -> Option<Ctty> {
        let tty = self.current().cloned();
        self.tty = None;
        tty
    }
}

/// The controlling terminal of `lp`, if any.
pub fn of_process(lp: &LinuxProcess) -> Option<Ctty> {
    lp.with_ctty(|l| l.current().cloned())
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
    // `/dev/tty0` and `/dev/console` route their ioctls to the VT on screen.
    // Asked first and by identity: the node hands out its inner `Stdin`
    // (VT 0) to every downcast.
    if stdio::is_current_vt_tty(&**inode) {
        return Some((Ctty::Vt(active_vt() as u8), false));
    }
    if let Some(stdin) = inode.downcast_ref::<Stdin>() {
        return Some((Ctty::Vt(stdin.vt() as u8), false));
    }
    if let Some(stdout) = inode.downcast_ref::<Stdout>() {
        return Some((Ctty::Vt(stdout.vt() as u8), false));
    }
    if let Some(slave) = inode.downcast_ref::<PtySlave>() {
        return Some((Ctty::Pty(slave.pair().clone()), false));
    }
    if let Some(master) = inode.downcast_ref::<PtyMaster>() {
        return Some((Ctty::Pty(master.pair().clone()), true));
    }
    None
}

/// The VT on screen, which `/dev/tty0` and `/dev/console` stand for.
fn active_vt() -> usize {
    #[cfg(test)]
    if let Some(vt) = tests::active_vt() {
        return vt;
    }
    kernel_hal::console::active_vt()
}

/// `TIOCGPGRP` or `TIOCSPGRP` carried out on VT `n` itself: the VT the
/// checks were made on, which a `/dev/tty0` or `/dev/console` would
/// otherwise pick again (the active one, which may have changed since).
pub fn vt_ioctl(n: u8, cmd: u32, arg: usize) -> LxResult<usize> {
    Ok(stdio::tty_ioctl(n as usize, cmd, arg)?)
}

/// Make `tty` the controlling terminal of `proc`'s session, which `proc`
/// leads (`__proc_set_tty`): the terminal's session is `sid` already, and
/// its foreground group becomes `proc`'s group. Under [`TTY_LOCK`].
fn set_ctty(proc: &Arc<Process>, tty: &Ctty) {
    tty.set_fg_pgrp(effective_pgid(proc) as i32);
    if let Some(lp) = proc.try_linux() {
        lp.with_ctty(|l| l.set(tty.clone()));
    }
}

/// A kernel-started shell on VT `vt`: it leads a session of its own (its
/// sid is unset), and the VT is its controlling terminal, as a getty's
/// `setsid` + open would make it. Without this the per-VT shells would have
/// no terminal and no job control.
pub fn attach_console(proc: &Arc<Process>, vt: usize) {
    let tty = Ctty::Vt(vt as u8);
    let _locked = TTY_LOCK.lock();
    tty.hand_over(effective_sid(proc));
    if let Some(lp) = proc.try_linux() {
        lp.with_ctty(|l| l.set(tty));
    }
}

/// An open that may take a controlling terminal (`tty_open_proc_set_tty`):
/// the caller leads its session and has none, the open is not `O_NOCTTY`
/// and can read, the file is a terminal no session has, and it is not one
/// of the names that only ever stand for one (`path`, and `/dev/tty0` and
/// `/dev/console` by whatever name). The check and the claim are one step
/// under [`TTY_LOCK`]: two threads of one leader opening two terminals at
/// once take one of them, not both.
///
/// Called once the descriptor is installed, so an open that fails takes
/// nothing.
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
    if stdio::is_current_vt_tty(&*inode) || inode.downcast_ref::<DevTty>().is_some() {
        return;
    }
    let Some((tty, false)) = of_inode(&inode) else {
        return;
    };
    let Some(lp) = proc.try_linux() else {
        return;
    };
    let _locked = TTY_LOCK.lock();
    if !is_leader(proc) || lp.with_ctty(|l| l.current().is_some()) {
        return;
    }
    if tty.claim(proc.id()) {
        set_ctty(proc, &tty);
    }
}

/// The `/dev/tty` node (5:0). It is no terminal of its own: an open of it,
/// by any name (`/dev/tty`, `openat(dev_fd, "tty")`, a link), is the
/// opener's controlling terminal ([`controlling_inode`]), which the open
/// path finds by asking [`is_dev_tty`] of the node its walk reached. Only an
/// `O_PATH` descriptor or a `stat` ever sees the node itself; its I/O goes to
/// VT 0, which is what this node was before.
pub struct DevTty {
    vt0: Arc<Stdin>,
}

/// The node `/dev/tty` is made with.
pub fn dev_tty_node() -> Arc<dyn INode> {
    Arc::new(DevTty {
        vt0: stdio::vt_stdin(0),
    })
}

/// Whether `inode` is `/dev/tty`, which an open must resolve per caller.
pub fn is_dev_tty(inode: &dyn INode) -> bool {
    inode.as_any_ref().downcast_ref::<DevTty>().is_some()
}

impl INode for DevTty {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> rcore_fs::vfs::Result<usize> {
        self.vt0.read_at(offset, buf)
    }

    fn write_at(&self, offset: usize, buf: &[u8]) -> rcore_fs::vfs::Result<usize> {
        self.vt0.write_at(offset, buf)
    }

    fn poll(&self) -> rcore_fs::vfs::Result<PollStatus> {
        self.vt0.poll()
    }

    fn io_control(&self, cmd: u32, data: usize) -> rcore_fs::vfs::Result<usize> {
        self.vt0.io_control(cmd, data)
    }

    fn metadata(&self) -> rcore_fs::vfs::Result<Metadata> {
        let zero = Timespec { sec: 0, nsec: 0 };
        Ok(Metadata {
            dev: 1,
            inode: 99,
            size: 0,
            blk_size: 0,
            blocks: 0,
            atime: zero,
            mtime: zero,
            ctime: zero,
            type_: FileType::CharDevice,
            mode: 0o666,
            nlinks: 1,
            uid: 0,
            gid: 0,
            // TTYAUX_MAJOR, 0.
            rdev: make_rdev(5, 0),
        })
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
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

/// Every process of session `sid` in `everyone` whose terminal is `tty`
/// loses it (`session_clear_tty`). One process lock at a time. A process
/// `everyone` missed (a fork not yet in the job tree) holds a link the
/// generation bump that goes with this already voided.
fn clear_session(everyone: &[Arc<Process>], sid: KoID, tty: &Ctty) {
    for p in everyone {
        if effective_sid(p) != sid {
            continue;
        }
        if let Some(lp) = p.try_linux() {
            let gone = lp.with_ctty(|l| match &l.tty {
                Some((t, _)) if t == tty => l.tty.take(),
                _ => None,
            });
            drop(gone);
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
    let everyone = all_live_processes();
    // The group to hang up, and whether it is woken too; sent unlocked.
    let mut hup: Option<(i32, bool)> = None;
    {
        let _locked = TTY_LOCK.lock();
        let (tty, old_pgrp) = lp.with_ctty(|l| (l.take(), core::mem::take(&mut l.old_pgrp)));
        match tty {
            Some(tty) => {
                let ours = tty.session() == sid;
                if ours && strict() {
                    // On a pty the exit hangs up the foreground group, and
                    // so does TIOCNOTTY (with a SIGCONT to wake a stopped
                    // job). On a VT Linux hangs the terminal up instead,
                    // which this kernel does not do (see the module docs).
                    let pty = matches!(tty, Ctty::Pty(_));
                    if !on_exit || pty {
                        hup = Some((tty.fg_pgrp(), !on_exit));
                    }
                    tty.set_fg_pgrp(0);
                }
                if ours {
                    tty.release(sid);
                }
                clear_session(&everyone, sid, &tty);
            }
            None if on_exit && strict() => hup = Some((old_pgrp, true)),
            None => {}
        }
    }
    if let Some((pgrp, cont)) = hup {
        signal_group(pgrp, sid, Signal::SIGHUP);
        if cont {
            signal_group(pgrp, sid, Signal::SIGCONT);
        }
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
    let everyone = all_live_processes();
    let (fg, sid, leader) = {
        let _locked = TTY_LOCK.lock();
        let fg = tty.fg_pgrp();
        let sid = tty.session();
        let mut leader = false;
        if sid != 0 {
            if strict() {
                if let Some(lp) = everyone
                    .iter()
                    .find(|p| p.id() == sid)
                    .and_then(|p| p.try_linux())
                {
                    lp.with_ctty(|l| l.old_pgrp = fg);
                    leader = true;
                }
            }
            clear_session(&everyone, sid, &tty);
            tty.release(sid);
        }
        (fg, sid, leader)
    };
    if fg > 0 {
        let _ = crate::process::send_signal_to_pgrp(fg as usize, Signal::SIGHUP);
    }
    if leader {
        let _ = send_signal_to_process(sid as usize, Signal::SIGHUP);
        let _ = send_signal_to_process(sid as usize, Signal::SIGCONT);
    }
}

/// `tiocsctty`: make `tty` the controlling terminal of the caller.
/// `readable` is whether the fd was opened for reading, `steal` is
/// `arg == 1`.
pub fn tiocsctty(proc: &Arc<Process>, tty: &Ctty, readable: bool, steal: bool) -> LxResult<()> {
    let lp = proc.linux();
    let sid = effective_sid(proc);
    let leader = sid == proc.id();
    let admin = lp.capable(CAP_SYS_ADMIN);
    let everyone = if steal && admin {
        all_live_processes()
    } else {
        Vec::new()
    };
    let _locked = TTY_LOCK.lock();
    if leader && tty.session() == sid {
        return Ok(());
    }
    if !leader || lp.with_ctty(|l| l.current().is_some()) {
        return Err(LxError::EPERM);
    }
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
        tty.hand_over(sid);
        clear_session(&everyone, other, tty);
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

/// `tty_check_change`: a process in a background group of `tty`'s session
/// that changes the terminal (`tcsetpgrp`) is sent `SIGTTOU`, its whole
/// group, and the call is cut short (`EINTR` here, `-ERESTARTSYS` in
/// Linux), unless it ignores or blocks the signal (`ttou_blocked`), which
/// lets the change through. An orphaned group, which nobody would ever
/// continue, gets `EIO` instead of the stop.
pub fn tty_check_change(proc: &Arc<Process>, tty: &Ctty, ttou_blocked: bool) -> LxResult<()> {
    let fg = tty.fg_pgrp();
    let own = effective_pgid(proc);
    if fg <= 0 || own == fg as KoID || tty.session() != effective_sid(proc) {
        return Ok(());
    }
    let ignored = proc
        .try_linux()
        .map(|lp| lp.signal_action(Signal::SIGTTOU).handler == crate::signal::SIG_IGN)
        .unwrap_or(true);
    if ignored || ttou_blocked {
        return Ok(());
    }
    if crate::process::pgrp_is_orphaned(own) {
        return Err(LxError::EIO);
    }
    let _ = crate::process::send_signal_to_pgrp(own as usize, Signal::SIGTTOU);
    Err(LxError::EINTR)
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
