//! What keeps a process's threads in step when one changes their seccomp
//! mode ([`crate::seccomp`]).

use super::*;
use crate::thread::ThreadExt;

impl LinuxProcess {
    /// The lock under which a thread of this process changes its seccomp
    /// mode, what `sighand->siglock` is for in `seccomp_set_mode_filter` and
    /// `copy_seccomp`. Taken before any thread's own.
    ///
    /// Without it `SECCOMP_FILTER_FLAG_TSYNC` has a hole: a thread being
    /// created has copied its creator's mode and is not in the process's
    /// list yet, so the sync does not see it, and it starts outside the
    /// sandbox its siblings were just put in. So a new thread takes its
    /// creator's mode again once it is in the list
    /// ([`Self::give_seccomp`]), and whichever of the two comes second sees
    /// what the first did.
    pub fn seccomp_sync(&self) -> MutexGuard<'_, ()> {
        self.seccomp_sync.lock()
    }

    /// `copy_seccomp`: `new`, in the process's list and not started, takes
    /// the mode `creator` is in now.
    pub fn give_seccomp(&self, creator: &Thread, new: &Thread) {
        let _sync = self.seccomp_sync();
        let mode = creator.lock_linux().seccomp().clone();
        new.lock_linux().set_seccomp(mode);
    }
}
