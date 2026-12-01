//! The parking half of every interruptible wait on a Linux thread:
//! [`SignalPark`].

use super::*;

/// The parking half of an interruptible wait on a Linux thread: wake when a
/// signal is queued to `thread` -- blocked or not, which is what a
/// `sigtimedwait` on a blocked set needs -- or when a deadline passes.
///
/// The protocol is two calls per pass, [`Self::prepare`] then
/// [`Self::park`], with the caller's own look at its condition in between:
/// `prepare` clears the wake bits BEFORE the look, so a signal queued after
/// the look sets a bit again and the park returns at once. A stale deadline
/// bit from an earlier pass only costs one spurious pass.
pub struct SignalPark {
    thread: Arc<Thread>,
    object: Arc<dyn KernelObject>,
    /// Whether the deadline's timer has run, once one is armed: see
    /// [`Self::park`].
    armed: Option<Arc<AtomicBool>>,
    /// The deadline's timer, taken out when the park ends before it.
    timer: Option<kernel_hal::deadline::TimerId>,
    /// The number of its waker's place on the thread, once it has it: see
    /// [`Self::park`].
    wait: Option<u64>,
}

impl Drop for SignalPark {
    fn drop(&mut self) {
        if let Some(timer) = self.timer.take() {
            kernel_hal::timer::timer_cancel(timer);
        }
        if let Some(wait) = self.wait.take() {
            use crate::thread::ThreadExt;
            if let Some(ext) = self.thread.linux_ext() {
                ext.unpark_waiter(wait);
            }
        }
    }
}

impl SignalPark {
    /// A park on `thread`.
    pub fn new(thread: &Arc<Thread>) -> Self {
        SignalPark {
            thread: thread.clone(),
            object: thread.clone(),
            armed: None,
            timer: None,
            wait: None,
        }
    }

    /// Clear the wake bits. Call this before looking at the condition the
    /// park waits for, never after.
    pub fn prepare(&self) {
        self.object.signal_clear(SIGNAL_WAKE | SLEEP_DEADLINE);
    }

    /// Wait for a signal queued to the thread, or for `deadline` (`None`:
    /// only a signal ends the wait). The deadline timer is armed on the
    /// first call that passes one, and armed again on a later call once it
    /// has run.
    ///
    /// Again, because its run is not the caller's deadline on the caller's
    /// clock. The timer runs on whichever CPU's clock reached the deadline,
    /// and the clocks of two CPUs may disagree by up to the TSC skew this
    /// kernel tolerates (a millisecond). A thread woken by the timer onto a
    /// CPU whose clock is behind clears the bit in [`Self::prepare`], sees
    /// the deadline not yet reached, and parks again: with the one timer
    /// spent and nothing armed, `nanosleep` and every other timed wait here
    /// slept until a signal came, if one ever did. Armed again, the timer
    /// is due at once and wakes it until its own clock catches up.
    pub async fn park(&mut self, deadline: Option<core::time::Duration>) {
        // With no deadline, the waker goes in the thread's own place for
        // it, which every path that sets `SIGNAL_WAKE` wakes: no observer
        // made, kept and swept on the thread object per park, which was
        // most of what a blocking syscall cost to wait. Only when another
        // wait of the thread has the place does it park on the bit.
        if deadline.is_none() && self.park_in_place().await {
            return;
        }
        if let Some(deadline) = deadline {
            let spent = self
                .armed
                .as_ref()
                .is_none_or(|ran| ran.load(Ordering::Acquire));
            if spent {
                if let Some(timer) = self.timer.take() {
                    kernel_hal::timer::timer_cancel(timer);
                }
                let ran = Arc::new(AtomicBool::new(false));
                self.armed = Some(ran.clone());
                // Weak: the timer must not keep a dead thread's object alive
                // for the length of a long sleep.
                let weak = Arc::downgrade(&self.thread);
                self.timer = kernel_hal::timer::timer_set_cancellable(
                    deadline,
                    Box::new(move |_now| {
                        ran.store(true, Ordering::Release);
                        if let Some(thread) = weak.upgrade() {
                            thread.signal_set(SLEEP_DEADLINE);
                        }
                    }),
                );
            }
        }
        self.object.wait_signal(SIGNAL_WAKE | SLEEP_DEADLINE).await;
    }

    /// [`Self::park`] on the thread's place for a waker: `false`, at once,
    /// when another wait has it.
    async fn park_in_place(&mut self) -> bool {
        use crate::thread::ThreadExt;
        let thread = self.thread.clone();
        let Some(ext) = thread.linux_ext() else {
            return false;
        };
        let wait = &mut self.wait;
        core::future::poll_fn(|cx| {
            // Parked before the look, so that a bit set after the look
            // finds the waker.
            if !ext.park_waiter(wait, cx.waker()) {
                return core::task::Poll::Ready(false);
            }
            if thread.signal().intersects(SIGNAL_WAKE | SLEEP_DEADLINE) {
                return core::task::Poll::Ready(true);
            }
            core::task::Poll::Pending
        })
        .await
    }
}
