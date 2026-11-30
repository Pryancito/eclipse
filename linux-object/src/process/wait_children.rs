//! Which children a `wait*` may see at all, by the signal they die with.

use super::*;

/// Which children a `wait*` may see: `eligible_child` in kernel/exit.c.
///
/// A child whose `exit_signal` is not `SIGCHLD` (0 included, which `clone3`
/// can ask for) is a "clone child", and Linux keeps the two kinds apart:
///
/// ```c
/// if ((p->exit_signal != SIGCHLD) ^ !!(wo->wo_flags & __WCLONE))
///     return 0;
/// ```
///
/// unless `__WALL` is set, which sees both. A child that is not eligible is
/// not merely skipped: it does not count as a child at all, so a wait that
/// finds no eligible one is `ECHILD` (wait(2), `__WCLONE`: "Wait for 'clone'
/// children only ... a child which delivers no signal, or a signal other
/// than SIGCHLD"). Without this, a shell's `waitpid(-1, &st, 0)` reaped the
/// private children a library made with `exit_signal = 0`, and the library's
/// own `waitpid(pid, __WCLONE)` then answered ECHILD.
///
/// A child that was adopted dies with `SIGCHLD` again (`reparent_leader`),
/// so it is an ordinary child of its adopter, here as there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitChildren {
    /// Neither `__WCLONE` nor `__WALL`: only children that die with SIGCHLD.
    Sigchld,
    /// `__WCLONE` without `__WALL`: only the others.
    Clone,
    /// `__WALL`: every child.
    All,
}

impl WaitChildren {
    /// Whether a child that dies with `exit_signal` may be seen.
    pub fn admits(self, exit_signal: u8) -> bool {
        self.admits_clone_child(exit_signal != LinuxSignal::SIGCHLD as u8)
    }

    /// The same question, asked of what a zombie kept: whether it was a
    /// clone child when it died.
    pub(super) fn admits_clone_child(self, clone_child: bool) -> bool {
        match self {
            WaitChildren::All => true,
            WaitChildren::Sigchld => !clone_child,
            WaitChildren::Clone => clone_child,
        }
    }
}

/// Whether a live (or not yet recorded) child may be seen by `interest`.
///
/// A child without its Linux half any more is past caring, and is counted as
/// the ordinary kind it most likely was.
pub(super) fn eligible_child(child: &Arc<Process>, interest: WaitInterest) -> bool {
    let sig = child
        .try_linux()
        .map_or(LinuxSignal::SIGCHLD as u8, |lp| lp.exit_signal());
    interest.children.admits(sig)
}

/// Where a zombie is filed, and with it whether it is a clone child.
impl LinuxProcess {
    /// Move a dead child from the live table to the zombies, with its exit
    /// code (plus its final CPU usage, for the reaper's rusage) for a future
    /// `wait`.
    pub fn record_child_exit(&self, child_id: KoID, exit_code: i64, cpu: ChildCpu, pgid: KoID) {
        self.record_child_exit_with(child_id, exit_code, cpu, pgid, LinuxSignal::SIGCHLD as u8);
    }

    /// [`Self::record_child_exit`] for a child that died with `exit_signal`,
    /// which the zombie keeps for [`WaitChildren`].
    pub fn record_child_exit_with(
        &self,
        child_id: KoID,
        exit_code: i64,
        cpu: ChildCpu,
        pgid: KoID,
        exit_signal: u8,
    ) {
        let mut inner = self.inner.lock();
        let wears_pid = inner.children.remove(&child_id);
        // A concurrent `wait*` can collect the live `Exited` child before
        // `PROCESS_TERMINATED` runs this path; that wait leaves a mark in
        // `waited_without_zombie` so we do not invent a second zombie.
        if inner.waited_without_zombie.remove(&child_id) {
            drop(inner);
            drop(wears_pid);
            return;
        }
        // Read off the child while it is still here: once it is reaped
        // nothing can answer for it, and `waitid` reports it in `si_uid`.
        let ruid = wears_pid.as_ref().map(ruid_of_child).unwrap_or(0);
        inner.reaped_children.insert(
            child_id,
            ReapedChild {
                code: exit_code,
                cpu,
                pgid,
                ruid,
                clone_child: exit_signal != LinuxSignal::SIGCHLD as u8,
                _wears_pid: wears_pid,
            },
        );
    }
}
