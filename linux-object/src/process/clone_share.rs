//! The tables a `clone` without `CLONE_THREAD` can share instead of copy:
//! the descriptors (`CLONE_FILES`) and the signal handlers
//! (`CLONE_SIGHAND`). The memory is [`mm_share`]'s, and the root, working
//! directory and umask [`fs_share`]'s.
//!
//! The child is made as by `fork`, with copies of both, and then handed the
//! parent's own before its first thread runs. The copies go with no lock
//! held; their descriptions are the parent's, held there too, so dropping
//! them closes nothing.

use super::*;

impl LinuxProcess {
    /// `CLONE_FILES`: this (new, not yet running) process's descriptor table
    /// becomes `parent`'s own, which a descriptor either opens or closes is
    /// opened or closed in both.
    pub fn share_files_of(&self, parent: &LinuxProcess) {
        let shared = parent.inner.lock().fds.clone();
        let copy = core::mem::replace(&mut self.inner.lock().fds, shared);
        drop(copy);
    }

    /// `CLONE_SIGHAND`: this (new, not yet running) process's signal
    /// handlers become `parent`'s own, which a `sigaction` in either changes
    /// for both.
    pub fn share_signal_actions_of(&self, parent: &LinuxProcess) {
        let shared = parent.inner.lock().signal_actions.clone();
        self.inner.lock().signal_actions = shared;
    }

    /// Whether this process's signal handlers are shared with another.
    pub fn shares_signal_actions(&self) -> bool {
        Arc::strong_count(&self.inner.lock().signal_actions) > 1
    }

    /// Whether this process's descriptor table is shared with another.
    pub fn shares_files(&self) -> bool {
        Arc::strong_count(&self.inner.lock().fds) > 1
    }

    /// The ids of the processes using this process's descriptor table,
    /// `me` (this one's id) first: who a `close` closes for. A POSIX lock
    /// belongs to the table on Linux (`fl_owner` is `current->files`), so
    /// a close in any of them drops the locks each of them holds on that
    /// file (generic/478 with `CLONE_FILES`).
    pub fn fd_table_sharers(&self, me: KoID) -> Vec<KoID> {
        let fds = self.inner.lock().fds.clone();
        let mut out = alloc::vec![me];
        // Ours and the clone just taken: nobody else.
        if Arc::strong_count(&fds) <= 2 {
            return out;
        }
        for p in super::oom_kill::live_processes() {
            if p.id() == me {
                continue;
            }
            if let Some(lp) = p.try_linux() {
                if Arc::ptr_eq(&lp.inner.lock().fds, &fds) {
                    out.push(p.id());
                }
            }
        }
        out
    }

    /// `unshare(CLONE_FILES)`: a table shared with another process becomes
    /// a copy of this one's own (`EMFILE` past `fs.nr_open`).
    pub fn unshare_files(&self) -> LxResult<()> {
        fd_table::unshare(&mut self.inner.lock().fds)
    }

    /// `CLONE_CLEAR_SIGHAND`: every caught signal back to its default, as
    /// across an `execve`; ignored ones stay ignored.
    pub fn clear_signal_handlers(&self) {
        self.reset_signal_actions_for_exec();
    }

    /// The descriptor table itself, for the tests of its bookkeeping.
    #[cfg(test)]
    pub(super) fn fd_table(&self) -> fd_table::SharedFds {
        self.inner.lock().fds.clone()
    }
}
