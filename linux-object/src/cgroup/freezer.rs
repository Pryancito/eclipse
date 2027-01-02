//! The cgroup v2 freezer (`kernel/cgroup/freezer.c`).
//!
//! A process in a frozen cgroup has its threads park in the run loop
//! ([`park`]), on their way to user mode and before any signal is taken: a
//! handled or core-dumping signal waits for the thaw, as on Linux. A thread
//! asleep in a system call counts as frozen already; it parks when it comes
//! back. `SIGKILL`, and a signal whose default action ends the process
//! without a core, let the process run to die of it (`thaw_to_die`).
//!
//! The parked threads wait on [`FREEZE_WAKE`] of their process, which stays
//! set while the process is not frozen and is cleared while it is.

use super::Link;
use crate::process::ProcessExt;
use crate::signal::Signal as LinuxSignal;
use alloc::boxed::Box;
use alloc::sync::Arc;
use core::sync::atomic::Ordering;
use core::time::Duration;
use zircon_object::object::{KernelObject, Signal};
use zircon_object::task::{CurrentThread, Process, ThreadState};

/// The process signal a parked thread waits for.
pub const FREEZE_WAKE: Signal = Signal::USER_SIGNAL_3;

fn link_of(proc: &Process) -> Option<&Link> {
    proc.try_linux().map(|lp| lp.cgroup_link())
}

/// Whether the threads of `proc` must park now.
pub fn must_park(proc: &Process) -> bool {
    link_of(proc).is_some_and(|l| l.is_frozen())
}

/// [`must_park`] for a caller that has the Linux side of the process.
pub fn linux_must_park(lp: &crate::process::LinuxProcess) -> bool {
    lp.cgroup_link().is_frozen()
}

/// Tell the threads of `proc` its frozen state changed.
pub fn wake(proc: &Arc<Process>) {
    settle_wake(
        || must_park(proc),
        |set| {
            if set {
                proc.signal_set(FREEZE_WAKE);
            } else {
                proc.signal_clear(FREEZE_WAKE);
            }
        },
    );
}

/// Make [`FREEZE_WAKE`] say what `must_park` says, and keep saying it while
/// the state moves under us: `apply(true)` sets the signal, `apply(false)`
/// clears it.
///
/// [`wake`] runs outside the tree lock, after its writer changed the state,
/// and so do [`signal_sent`] and other writers: one wake could read "frozen",
/// a thaw (or a `SIGKILL` making the process run to die) land and set the
/// signal, and the first wake then clear it. The parked threads then waited
/// for a signal nobody would set again: a thawed cgroup stayed asleep, and a
/// killed frozen process never died. The other order left the signal set
/// while frozen, so a parked thread spun through its wait loop. Reading the
/// state again after the write, and writing again when it moved, ends with
/// the signal matching the last state whoever wrote it.
fn settle_wake(must_park: impl Fn() -> bool, mut apply: impl FnMut(bool)) {
    loop {
        let park = must_park();
        apply(!park);
        if must_park() == park {
            return;
        }
    }
}

/// Whether `proc` is as frozen as it will get: in a frozen cgroup with
/// every thread parked or asleep, or the whole process stopped.
pub fn settled(proc: &Arc<Process>) -> bool {
    let Some(lp) = proc.try_linux() else {
        return true;
    };
    if !lp.cgroup_link().frozen_flag().load(Ordering::Acquire) {
        return false;
    }
    if lp.is_job_stopped() || proc.has_exited() {
        return true;
    }
    proc.threads().iter().all(|t| {
        let s = t.state();
        matches!(s, ThreadState::Dying | ThreadState::Dead)
            || (s as u32) & 0xff == ThreadState::Blocked as u32
    })
}

/// Default-action `SIGKILL`-like signals: they end the process without a
/// core dump (`sig_fatal` and not `sig_kernel_coredump`).
fn ends_without_core(signal: LinuxSignal) -> bool {
    use LinuxSignal::*;
    !matches!(
        signal,
        SIGQUIT
            | SIGILL
            | SIGTRAP
            | SIGABRT
            | SIGBUS
            | SIGFPE
            | SIGSEGV
            | SIGXCPU
            | SIGXFSZ
            | SIGSYS
            | SIGCHLD
            | SIGURG
            | SIGWINCH
            | SIGCONT
            | SIGSTOP
            | SIGTSTP
            | SIGTTIN
            | SIGTTOU
    )
}

/// `signal` was queued for `proc`: one that will kill it lets a frozen
/// process run to die.
pub fn signal_sent(proc: &Arc<Process>, signal: LinuxSignal) {
    let Some(lp) = proc.try_linux() else {
        return;
    };
    let link = lp.cgroup_link();
    if !link.frozen_flag().load(Ordering::Acquire) {
        return;
    }
    let fatal = signal == LinuxSignal::SIGKILL
        || (ends_without_core(signal)
            && lp.signal_action(signal).handler == crate::signal::SIG_DFL);
    if fatal {
        link.thaw_to_die_flag().store(true, Ordering::Release);
        wake(proc);
    }
}

/// Park `thread` while its process is frozen: asleep as far as anyone
/// looking can tell, and woken by a kill.
pub async fn park(thread: &CurrentThread) {
    let proc = thread.proc().clone();
    let cg = match link_of(&proc) {
        Some(l) => l.cgroup(),
        None => return,
    };
    let waiting = {
        let proc = proc.clone();
        let cg = cg.clone();
        async move {
            // Asleep now: the cgroup may have just become frozen.
            cg.refresh_up();
            while must_park(&proc) && !proc.has_exited() {
                let obj: Arc<dyn KernelObject> = proc.clone();
                obj.wait_signal(FREEZE_WAKE).await;
            }
            Ok::<(), zircon_object::ZxError>(())
        }
    };
    let _: zircon_object::ZxResult<()> = thread
        .blocking_run(
            Box::pin(waiting),
            ThreadState::BlockedWaitOne,
            Duration::from_nanos(u64::MAX),
            None,
        )
        .await;
    cg.refresh_up();
}

#[cfg(test)]
mod tests {
    use super::settle_wake;
    use core::cell::Cell;

    /// A thaw lands between a freeze's read of the state and its write of
    /// the signal: the thaw sets the signal, then the freeze clears it. The
    /// signal must end set, since nothing is frozen any more.
    #[test]
    fn a_thaw_landing_inside_a_freeze_s_wake_leaves_the_threads_woken() {
        let frozen = Cell::new(true);
        let signal = Cell::new(false);
        let raced = Cell::new(false);
        settle_wake(
            || frozen.get(),
            |set| {
                if !raced.replace(true) {
                    // The thaw, whole, between the read and this write.
                    frozen.set(false);
                    signal.set(true);
                }
                signal.set(set);
            },
        );
        assert!(!frozen.get());
        assert!(
            signal.get(),
            "thawed, yet the parked threads wait for a signal left cleared"
        );
    }

    /// The other order: a freeze lands inside a thaw's wake. The signal must
    /// end cleared, or a parked thread spins through its wait.
    #[test]
    fn a_freeze_landing_inside_a_thaw_s_wake_leaves_the_signal_cleared() {
        let frozen = Cell::new(false);
        let signal = Cell::new(true);
        let raced = Cell::new(false);
        settle_wake(
            || frozen.get(),
            |set| {
                if !raced.replace(true) {
                    frozen.set(true);
                    signal.set(false);
                }
                signal.set(set);
            },
        );
        assert!(frozen.get());
        assert!(!signal.get(), "frozen, yet the signal stays set");
    }
}
