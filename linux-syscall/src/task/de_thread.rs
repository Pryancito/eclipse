//! Linux's `de_thread()`: the half of `execve` that leaves the calling
//! thread alone in its process, and the claim that makes two threads in
//! `execve` at once kill each other no more.

use super::*;

/// Mark every thread of `proc` except `me` as dying, and hand them back so
/// their deaths can be waited for.
///
/// Split out of [`de_thread`] because this half is where the caller is picked
/// out of the list, and picking the wrong one means `execve` kills the thread
/// that asked for it.
pub(super) fn kill_siblings(proc: &Arc<Process>, me: KoID) -> Vec<Arc<Thread>> {
    let mut siblings = Vec::new();
    for t in proc.threads() {
        if t.id() == me {
            continue;
        }
        zircon_object::task::Task::kill(t.as_ref());
        siblings.push(t);
    }
    siblings
}

/// Linux's `de_thread()`: `execve` leaves the calling thread alone in its
/// process before the address space is replaced.
///
/// Waits for each sibling to actually be gone, not merely to be marked: the
/// loader is about to remap, and a sibling still walking the old page tables
/// is the fault this exists to prevent.
///
/// And out of the list, not merely dead: `Thread::terminate` signals
/// `THREAD_TERMINATED` a step before it takes the thread out of its process,
/// and the leader's tid is about to be handed on (see
/// `ThreadExt::successor_as_leader`).
///
/// `EAGAIN` -- Linux's `killed:` label -- when the caller is itself to die
/// before its siblings are gone: `execve` must then stop where it is, and the
/// run loop carries the death out on the way out of the syscall.
pub(super) async fn de_thread(
    caller: &Arc<Thread>,
    proc: &Arc<Process>,
    _past_every_check: &ExecPreflight,
) -> LxResult<()> {
    // Two threads of one process in `execve` at once each kill the other.
    // The one that comes second is already dying and must not kill anyone:
    // Linux's `signal_group_exit()` check, under the lock that makes it
    // exact.
    if linux_object::process::fatal_signal_pending(caller) {
        return Err(LxError::EAGAIN);
    }
    // And the exact part: of two that both got past that check, only the
    // one that claims the exec kills (`sig->group_exec_task`, set under
    // `siglock` with the check). The other has been, or is about to be,
    // killed by it, and waits for that before it gives up, so it never
    // goes back to its program with an `EAGAIN` it did not live to see on
    // Linux.
    let lp = proc.linux();
    if !lp.claim_exec() {
        while !linux_object::process::fatal_signal_pending(caller) {
            kernel_hal::thread::yield_now().await;
        }
        return Err(LxError::EAGAIN);
    }
    // Given back however this ends, a dropped future included.
    struct Claim<'a>(&'a LinuxProcess);
    impl Drop for Claim<'_> {
        fn drop(&mut self) {
            self.0.release_exec();
        }
    }
    let _claim = Claim(lp);
    kill_and_wait_for_siblings(caller, proc).await
}

/// The half of [`de_thread`] that runs with the exec claimed.
async fn kill_and_wait_for_siblings(caller: &Arc<Thread>, proc: &Arc<Process>) -> LxResult<()> {
    for t in kill_siblings(proc, caller.id()) {
        let id = t.id();
        let sibling = t.clone();
        let obj: Arc<dyn KernelObject> = t;
        // `TASK_KILLABLE`, as Linux's `de_thread` waits. A raw wait here was
        // a pair of exec'ing threads that had killed each other, each asleep
        // until the other was gone: both unkillable, and the process with
        // them, for good.
        killable_on(caller, obj.wait_signal(Signal::THREAD_TERMINATED))
            .await
            .ok_or(LxError::EAGAIN)?;
        while proc.has_thread(id) {
            if linux_object::process::fatal_signal_pending(caller) {
                return Err(LxError::EAGAIN);
            }
            kernel_hal::thread::yield_now().await;
        }
        // What the process was sent and this sibling was holding stays the
        // process's across the exec, as Linux's `shared_pending` does: it
        // goes to the caller, or back to the process if the caller blocks
        // it.
        if let Some(lp) = proc.try_linux() {
            lp.rehome_shared_signals(proc, &sibling);
        }
    }
    // A traced thread is gone once its tracer has its death, and not
    // before (`release_task`): the exec waits for that, killably, and
    // a tracer that tries to attach meanwhile is told `EAGAIN`.
    while linux_object::process::ptrace::death_uncollected(proc.id(), caller.id()) {
        if linux_object::process::fatal_signal_pending(caller) {
            return Err(LxError::EAGAIN);
        }
        kernel_hal::thread::sleep_until(
            kernel_hal::timer::timer_now() + core::time::Duration::from_millis(5),
        )
        .await;
    }
    Ok(())
}
