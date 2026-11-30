//! What a blocked `wait*` sleeps on: a child-state event at its process.
//!
//! An exit, a stop, a continue (and a few wakes that are not about children
//! at all) pulse the zircon `SIGCHLD` bit on the parent, and a `wait*` that
//! found nothing to collect clears the bit, looks once more and waits for it
//! to be set again. The bit is one per PROCESS and the waits are one per
//! THREAD, and that was the hole: thread X clears, looks, finds nothing and
//! goes to sleep; a child exits and sets the bit; before X's wait is polled,
//! thread Y (also in `wait*`) clears it for its own look. X is woken, finds
//! the bit clear -- `wait_signal` looks at the bit, not at whether it was
//! woken -- and sleeps on, with a zombie child waiting to be collected.
//!
//! So every pulse also counts a generation, BEFORE the bit is set, and the
//! wait reads it before its look. The wait ends when the bit is set after it
//! registered, OR the count is not what it read: an event that came after
//! the look is either one or the other, whoever cleared the bit since.

use super::{Process, ProcessExt, SignalPark, Thread};
use alloc::sync::{Arc, Weak};
use core::future::Future;
use core::pin::Pin;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use core::task::{Context, Poll, Waker};
use kernel_hal::sync::Mutex;
use zircon_object::object::{KernelObject, Signal};

/// The count of child-state events of one process.
#[derive(Default)]
pub(super) struct ChildEvents(AtomicU64);

/// A child-state event at `proc`: count it, then pulse the bit.
///
/// In that order: a wait that missed the bit (registered after it was set
/// and someone cleared it since) sees the count instead.
pub(super) fn child_event(proc: &Process) {
    if let Some(lp) = proc.try_linux() {
        lp.child_events.0.fetch_add(1, Ordering::SeqCst);
    }
    proc.signal_set(Signal::SIGCHLD);
}

/// The count to hand to [`ChildEventWait::new`], read BEFORE the look at the
/// children the wait is about to sleep on.
pub(super) fn child_events_seen(proc: &Process) -> u64 {
    proc.try_linux()
        .map_or(0, |lp| lp.child_events.0.load(Ordering::SeqCst))
}

/// What the callback on the process and the wait share.
struct Fired {
    fired: AtomicBool,
    waker: Mutex<Option<Waker>>,
}

/// The wait for a child-state event after `seen`. Made after the bit is
/// cleared; registers on the process at once, so a pulse from here on is
/// caught by the callback whatever happens to the bit after it.
pub(super) struct ChildEventWait {
    proc: Arc<Process>,
    seen: u64,
    shared: Arc<Fired>,
}

impl ChildEventWait {
    pub(super) fn new(proc: &Arc<Process>, seen: u64) -> Self {
        let shared = Arc::new(Fired {
            fired: AtomicBool::new(false),
            waker: Mutex::new(None),
        });
        // Weak: a wait that ends some other way (a signal, a kill) leaves a
        // callback with nobody behind it, which answers `true` -- done -- the
        // next time it is asked and is swept with the other dead.
        let weak: Weak<Fired> = Arc::downgrade(&shared);
        proc.add_signal_callback(alloc::boxed::Box::new(move |signal| {
            let Some(shared) = weak.upgrade() else {
                return true;
            };
            if !signal.contains(Signal::SIGCHLD) {
                return false;
            }
            shared.fired.store(true, Ordering::Release);
            let waker = shared.waker.lock().take();
            if let Some(waker) = waker {
                waker.wake();
            }
            true
        }));
        ChildEventWait {
            proc: proc.clone(),
            seen,
            shared,
        }
    }
}

impl Future for ChildEventWait {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        // The waker first, then the look: a callback that runs after the
        // look finds the waker, one that ran before it left `fired`.
        *self.shared.waker.lock() = Some(cx.waker().clone());
        if self.shared.fired.load(Ordering::Acquire) || child_events_seen(&self.proc) != self.seen {
            return Poll::Ready(());
        }
        Poll::Pending
    }
}

/// How a blocking `wait*` sleeps: on a child-state event after the look
/// ([`ChildEventWait`]), or on a signal queued to the waiting thread.
///
/// The second half is for a signal aimed at the THREAD -- `tgkill`,
/// `pthread_kill`, a `SIGEV_THREAD_ID` timer. A process-directed one also
/// pulses this process's `SIGCHLD` bit, so the event wait alone saw it; one
/// aimed at a thread wakes only that thread's park, and the `wait*` slept
/// on through it: no `EINTR`, no handler, until some child happened to
/// change state.
///
/// `None` where there is no Linux thread to aim a signal at, and for a
/// `WNOHANG` wait, which never sleeps.
pub(super) struct WaitPark(Option<SignalPark>);

impl WaitPark {
    pub(super) fn new(nonblock: bool) -> Self {
        WaitPark(if nonblock {
            None
        } else {
            kernel_hal::thread::get_current_thread()
                .and_then(|arc| arc.downcast::<Thread>().ok())
                .map(|thread| SignalPark::new(&thread))
        })
    }

    /// At the top of each pass, BEFORE the signal check: a signal queued
    /// after the check then ends the park.
    pub(super) fn prepare(&self) {
        if let Some(park) = &self.0 {
            park.prepare();
        }
    }

    /// Sleep until a child-state event after `seen` -- read before the look
    /// that found nothing -- or a signal. Clears the `SIGCHLD` bit first, as
    /// it always was, and registers after the clear.
    pub(super) async fn sleep(&mut self, proc: &Arc<Process>, seen: u64) {
        proc.signal_clear(Signal::SIGCHLD);
        let event = ChildEventWait::new(proc, seen);
        match &mut self.0 {
            None => event.await,
            Some(park) => {
                let signal = park.park(None);
                futures::pin_mut!(signal);
                futures::future::select(event, signal).await;
            }
        }
    }
}

#[cfg(test)]
#[path = "child_event_tests.rs"]
mod tests;
