//! When a dead child becomes something its parent can `wait` for.
//!
//! `Process::exit` publishes `Status::Exited` first, kills the threads and
//! closes the handles, and only then sets `PROCESS_TERMINATED`, whose
//! callback (the one `fork` installs) is this kernel's `do_exit` tail: the
//! children go to their adopter, the record locks and the files go, the
//! layers above forget the pid. Linux makes a task a zombie in
//! `exit_notify`, after all of that, so whoever `wait`s for it finds a world
//! where it has nothing left.
//!
//! A `wait*` here took a child the moment its status said `Exited`, and on
//! another CPU that landed inside the gap. The orphans of the dead child
//! were still the dead child's: a subreaper that reaped the intermediate
//! process of a double fork and then waited for the grandchild was told
//! `ECHILD`, and a process that reaped its child and then volunteered as a
//! subreaper itself (`PR_SET_CHILD_SUBREAPER`) was handed grandchildren that
//! were never going to be its own. `signal-probe`'s `orphan` section failed
//! that way about one run in thirty, on every kernel.
//!
//! So a live `Exited` child is waitable once its teardown says so, which it
//! does right before it tells the reaper.

//!
//! And a zombie stops being one when somebody takes it: `release_task()`
//! frees the pid in the same breath, so from then on the pid names nothing.
//! The object here can outlive that -- a `wait*` that finds the exit status
//! on file does not wait for the last thread to finish dying, and the
//! process stays in its job until it has -- so the stage says which of the
//! two a process in the job is. See [`find_task`].

use super::*;
use core::sync::atomic::AtomicU8;

/// How far a process is on its way out, as Linux's pid table sees it: alive,
/// a zombie a `wait*` may collect, or reaped. And the pidfds to tell when it
/// becomes a zombie: `pidfd_poll` is readable from there, not from the
/// `Exited` status, or a `poll` on a pidfd followed by a
/// `waitpid(WNOHANG)` -- the kselftest harness's every test -- lands in the
/// gap and collects nothing.
#[derive(Default)]
pub(super) struct ExitStage(
    AtomicU8,
    Mutex<Vec<Weak<lock::Mutex<crate::sync::EventBus>>>>,
);

impl core::fmt::Debug for ExitStage {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("ExitStage").field(&self.0).finish()
    }
}

const ZOMBIE: u8 = 1;
const REAPED: u8 = 2;

impl LinuxProcess {
    /// Said by the exit teardown once this process's children, record locks
    /// and files are gone: a `wait*` may take it from here.
    pub(super) fn mark_exit_handed_over(&self) {
        // `fetch_max`: never back from reaped.
        self.exit_stage.0.fetch_max(ZOMBIE, Ordering::AcqRel);
        let buses = core::mem::take(&mut *self.exit_stage.1.lock());
        for bus in buses.iter().filter_map(Weak::upgrade) {
            bus.lock().set(crate::sync::Event::READABLE);
        }
    }

    /// Have `bus` told `READABLE` when this process becomes a zombie.
    /// `false`, and nothing kept, when it already is one.
    pub fn watch_exit_handover(&self, bus: Weak<lock::Mutex<crate::sync::EventBus>>) -> bool {
        let mut buses = self.exit_stage.1.lock();
        // Under the lock the handover takes the list with: either this
        // sees the stage it stored first, or the list it takes has `bus`.
        if self.exit_handed_over() {
            return false;
        }
        buses.retain(|b| b.strong_count() > 0);
        buses.push(bus);
        true
    }

    /// Whether this process has become a zombie (or been reaped): its
    /// teardown handed over, so a `wait*` finds it. `pidfd_poll` says
    /// readable from here and not before, or a poller woken by it found
    /// nothing to collect with `WNOHANG`.
    pub fn exit_handed_over(&self) -> bool {
        self.exit_stage.0.load(Ordering::Acquire) >= ZOMBIE
    }

    /// Whether this process's exit has been collected (or let go of by a
    /// reaper that ignores `SIGCHLD`): its pid names nothing any more.
    pub fn is_reaped(&self) -> bool {
        self.exit_stage.0.load(Ordering::Acquire) == REAPED
    }
}

/// `release_task()` for a dead child its reaper lets go of, however it was
/// kept: from here its pid names nothing, even while the object is still
/// tearing down in its job.
pub(super) fn released(child: Option<Arc<Process>>) -> Option<Arc<Process>> {
    if let Some(proc) = child.as_ref() {
        if let Some(lp) = proc.try_linux() {
            lp.exit_stage.0.store(REAPED, Ordering::Release);
            // `release_task()` gives the task back to its user's count.
            lp.user_tasks.release();
            // ...and its numbers back (`free_pid`): in the PID namespaces
            // it was in, and the hold it had on its group's and session's.
            lp.pid.release_now();
            lp.groups.release();
            // Its own pid last, once it is out of its job: whoever keeps
            // the object (a pidfd, an open `/proc/<pid>`) does not keep the
            // number, and a write of `ns_last_pid` can hand it out again.
            proc.release_pid_once_reaped();
        }
    }
    child
}

/// After a `wait*` reaped `pid`: let the last of its teardown finish, so
/// that the pid the reap gave back names nothing when the `wait*` returns,
/// as after Linux's `release_task()`.
///
/// A `wait*` may take a dead child while its last thread is still running
/// down (the status is on file from the `exit_group`), and the pid goes
/// back to the pool only once the process is out of its job
/// ([`Process::release_pid_once_reaped`]): microseconds later. A program
/// that writes `ns_last_pid` and forks right after its `waitpid` (LTP
/// `pidfd_send_signal03`, CRIU) was given the next number instead. Only a
/// reaped process still in its job is waited for, and not for ever.
pub(super) async fn settle_reaped(pid: KoID) {
    for _ in 0..SETTLE_ROUNDS {
        let in_job = ROOT_JOB.find_process(pid);
        let settling = in_job.is_some_and(|p| p.try_linux().is_some_and(|lp| lp.is_reaped()));
        if !settling {
            return;
        }
        kernel_hal::thread::yield_now().await;
    }
}

/// How many times [`settle_reaped`] gives its CPU away before it stops
/// waiting: a teardown that is still going after that many turns of every
/// other runnable thread is one that waits for something else.
const SETTLE_ROUNDS: usize = 256;

/// [`released`], for a zombie that was on file.
pub(super) fn released_zombie(zombie: Option<ReapedChild>) -> Option<ReapedChild> {
    if let Some(entry) = &zombie {
        released(entry._wears_pid.clone());
    }
    zombie
}

/// The exit code a `wait*` may collect from `child` now: it has exited AND
/// its teardown has handed over what it had. A process with no Linux side
/// has no teardown to wait for.
pub(super) fn waitable_exit_code(child: &Arc<Process>) -> Option<i64> {
    match child.status() {
        Status::Exited(code)
            if child
                .try_linux()
                .is_none_or(|lp| lp.exit_stage.0.load(Ordering::Acquire) >= ZOMBIE) =>
        {
            Some(code)
        }
        _ => None,
    }
}
