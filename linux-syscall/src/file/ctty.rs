//! The controlling-terminal ioctls: `TIOCSCTTY`, `TIOCNOTTY`, `TIOCGSID`,
//! `TIOCGPGRP` and `TIOCSPGRP`.
//!
//! Each of them asks about the CALLER (is this its terminal, does it lead its
//! session, which session is it in), and a terminal's own `io_control` has no
//! caller to ask, so they are answered here, before the inode is, with what
//! `linux_object::fs::ctty` records. `TIOCGPGRP` and `TIOCSPGRP` only have
//! their checks made here: the terminal itself still reads and stores the
//! group, with its own fallbacks.
//!
//! With `tty.ctty=0` (`ctty::strict()` off) the answers are the ones from
//! before the terminal was recorded: `TIOCSCTTY` and `TIOCNOTTY` are always
//! `Ok`, `TIOCSCTTY` on a pts makes the caller's group the foreground one
//! (what kept busybox ash from looping on `SIGTTIN` under foot), `TIOCGSID`
//! is the terminal's guess, and `TIOCSPGRP` only asks the group's session.
//! The record is still kept, so `/proc/<pid>/stat` stays right.

use alloc::sync::Arc;
use kernel_hal::user::{UserInPtr, UserOutPtr};
use linux_object::error::LxResult;
use linux_object::fs::ctty::{self, Ctty};
use linux_object::fs::ioctl::{TIOCGPGRP, TIOCGSID, TIOCNOTTY, TIOCSCTTY, TIOCSPGRP};
use linux_object::fs::FileLike;
use linux_object::process::{foreground_group_verdict, get_process_pgid, ProcessExt};
use zircon_object::object::KernelObject;
use zircon_object::task::Process;

/// The answer of one of these ioctls: `Some` ends the call, `None` lets the
/// terminal's own `io_control` go on.
type Answer = Option<LxResult<usize>>;

/// The ctty ioctls on `file_like`: `Some` is the answer, `None` lets the
/// terminal's own `io_control` go on (`TIOCGPGRP`, `TIOCSPGRP` once
/// allowed, and every file this does not track).
pub(super) fn ioctl(
    proc: &Arc<Process>,
    file_like: &Arc<dyn FileLike>,
    cmd: usize,
    arg: usize,
) -> Answer {
    if !matches!(
        cmd,
        TIOCSCTTY | TIOCNOTTY | TIOCGSID | TIOCGPGRP | TIOCSPGRP
    ) {
        return None;
    }
    let Some((tty, master)) = ctty::of_file(&**file_like) else {
        // A terminal this does not track (a legacy pty): the group check
        // `tiocspgrp` makes after the terminal one, as before.
        if cmd == TIOCSPGRP && file_like.is_terminal() {
            return check(read_pgid(arg).and_then(|pgid| foreground_group_verdict(proc, pgid)));
        }
        return None;
    };
    let call = Call {
        proc,
        tty: &tty,
        master,
        readable: file_like.flags().readable(),
        ttou_blocked: cmd == TIOCSPGRP && caller_blocks_sigttou(),
        arg,
    };
    if ctty::strict() {
        call.strict(cmd)
    } else {
        call.lenient(cmd)
    }
}

/// Whether the calling thread blocks `SIGTTOU`.
fn caller_blocks_sigttou() -> bool {
    use linux_object::signal::Signal;
    use linux_object::thread::ThreadExt;
    kernel_hal::thread::get_current_thread()
        .and_then(|t| t.downcast::<zircon_object::task::Thread>().ok())
        .map(|t| t.lock_linux().signal_mask().contains(Signal::SIGTTOU))
        .unwrap_or(false)
}

fn read_pgid(arg: usize) -> LxResult<i32> {
    Ok(UserInPtr::<i32>::from(arg).read()?)
}

/// `None` (go on to the terminal) when the check passed, its error when not.
fn check(verdict: LxResult<()>) -> Answer {
    verdict.err().map(Err)
}

/// One of the ioctls, on a terminal that is tracked.
struct Call<'a> {
    proc: &'a Arc<Process>,
    tty: &'a Ctty,
    /// The fd is a pty master, which the "is it yours" questions exempt.
    master: bool,
    /// The fd was opened for reading, which `tiocsctty` asks.
    readable: bool,
    /// The calling thread blocks `SIGTTOU`, which lets a background
    /// group change the terminal ([`ctty::tty_check_change`]).
    ttou_blocked: bool,
    arg: usize,
}

impl Call<'_> {
    fn strict(&self, cmd: usize) -> Answer {
        let lp = self.proc.linux();
        match cmd {
            TIOCSCTTY => {
                Some(ctty::tiocsctty(self.proc, self.tty, self.readable, self.arg == 1).map(|_| 0))
            }
            TIOCNOTTY => Some(ctty::tiocnotty(self.proc, self.tty, self.master).map(|_| 0)),
            TIOCGSID => Some(ctty::tiocgsid(lp, self.tty, self.master).and_then(|sid| {
                UserOutPtr::<i32>::from(self.arg).write(sid as i32)?;
                Ok(0)
            })),
            TIOCGPGRP => self.on_the_vt(cmd, ctty::check_own(lp, self.tty, self.master)),
            TIOCSPGRP => self.on_the_vt(
                cmd,
                read_pgid(self.arg)
                    .and_then(|pgid| ctty::tiocspgrp_verdict(self.proc, self.tty, pgid))
                    .and_then(|()| ctty::tty_check_change(self.proc, self.tty, self.ttou_blocked)),
            ),
            _ => None,
        }
    }

    /// A group ioctl whose checks gave `verdict`: on a VT it is carried out
    /// here, on the VT the checks were made on (`/dev/tty0` and
    /// `/dev/console` would pick the active VT again, and it may have
    /// changed); a pty's own `io_control` goes on.
    fn on_the_vt(&self, cmd: usize, verdict: LxResult<()>) -> Answer {
        match (verdict, self.tty) {
            (Err(e), _) => Some(Err(e)),
            (Ok(()), Ctty::Vt(n)) => Some(ctty::vt_ioctl(*n, cmd as u32, self.arg)),
            (Ok(()), Ctty::Pty(_)) => None,
        }
    }

    fn lenient(&self, cmd: usize) -> Answer {
        match cmd {
            TIOCSCTTY => {
                // Recorded where Linux would record it, `Ok` whatever.
                let _ = ctty::tiocsctty(self.proc, self.tty, self.readable, self.arg == 1);
                if let (Ctty::Pty(pty), false) = (self.tty, self.master) {
                    if let Ok(pgid) = get_process_pgid(self.proc.id()) {
                        pty.set_fg_pgrp(pgid as i32);
                    }
                }
                Some(Ok(0))
            }
            TIOCNOTTY => {
                let _ = ctty::tiocnotty(self.proc, self.tty, self.master);
                Some(Ok(0))
            }
            TIOCSPGRP => check(
                read_pgid(self.arg).and_then(|pgid| foreground_group_verdict(self.proc, pgid)),
            ),
            // TIOCGSID and TIOCGPGRP: the terminal's own guesses.
            _ => None,
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;
