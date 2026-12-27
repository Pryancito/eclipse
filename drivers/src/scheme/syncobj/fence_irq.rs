//! The GPU's fence interrupt, as the kernel's fence waiters see it.
//!
//! On Linux a fence wait sleeps until the GPU's nonstall interrupt says the
//! semaphore was released: nouveau's `gv100_fence_emit32` follows the
//! release with `NON_STALL_INTERRUPT`, the ISR (`nvkm_inth` of the
//! runlist's nonstall vector) signals the `nvkm_event`, and the
//! `dma_fence` callbacks wake whoever waits. There is no timer in it.
//!
//! Here the waiters are the kernel's (`SYNCOBJ_WAIT` and the other
//! pre-waits, the `SYNCOBJ_EVENTFD` and `sync_file` deliveries), the fences
//! are words in pinned memory, and the GPU driver is a process
//! (`udrv-nvidia`) that takes the MSI. Each interrupt it serves it reports
//! here ([`fence_irq`] with `true`): the pending fences are resolved at once
//! ([`super::poll_pending`], which delivers every eventfd and sync_file
//! whose point arrived) and every waiter parked in [`FenceIrqWake`] wakes
//! to look again.
//!
//! The waiters keep a timer as insurance (a fence released by a path that
//! raises no interrupt, a wake that raced the park), but once the
//! interrupt has been seen ([`fence_irq_live`]) they stop spinning in the
//! yield window: that window was the stand-in for exactly this interrupt.
//! A driver that cannot keep its interrupt (no MSI, a storm) says so with
//! `false`, and the waiters go back to the poll for the rest of the boot.

use alloc::vec::Vec;
use core::future::Future;
use core::pin::Pin;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use core::task::{Context, Poll, Waker};
use lock::Mutex;

/// Bumped by every interrupt, after its fences were resolved.
static GEN: AtomicU64 = AtomicU64::new(0);
/// Interrupts reported.
static KICKS: AtomicU64 = AtomicU64::new(0);
/// Parked waiters the interrupts woke.
static WOKEN: AtomicU64 = AtomicU64::new(0);
/// An interrupt has been seen and none was given up.
static LIVE: AtomicBool = AtomicBool::new(false);
/// A driver gave its interrupt up: the poll for the rest of the boot.
static VETO: AtomicBool = AtomicBool::new(false);
/// The waiters parked now, by id.
static PARKED: Mutex<Vec<(u64, Waker)>> = Mutex::new(Vec::new());
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// What the GPU driver reports: `true` an interrupt was served (resolve the
/// fences and wake the parked waiters), `false` its interrupt is gone.
pub fn fence_irq(arrived: bool) {
    if arrived {
        KICKS.fetch_add(1, Ordering::Relaxed);
        if !VETO.load(Ordering::Acquire) {
            LIVE.store(true, Ordering::Release);
        }
        let _ = super::poll_pending();
    } else {
        VETO.store(true, Ordering::Release);
        LIVE.store(false, Ordering::Release);
    }
    GEN.fetch_add(1, Ordering::SeqCst);
    let woken = core::mem::take(&mut *PARKED.lock());
    WOKEN.fetch_add(woken.len() as u64, Ordering::Relaxed);
    for (_, w) in woken {
        w.wake();
    }
}

/// Whether fence waits can sleep on the interrupt instead of spinning.
pub fn fence_irq_live() -> bool {
    LIVE.load(Ordering::Acquire)
}

/// The interrupt count a waiter takes BEFORE it looks at its fence: a
/// [`FenceIrqWake`] made from it is ready at once if an interrupt came in
/// between, so a fence that lands while the waiter looks is never slept
/// through.
pub fn fence_irq_gen() -> u64 {
    GEN.load(Ordering::SeqCst)
}

/// Ready once an interrupt comes after the [`fence_irq_gen`] it was made
/// from.
pub struct FenceIrqWake {
    seen: u64,
    id: Option<u64>,
}

/// Park until the next fence interrupt after `seen` ([`fence_irq_gen`]).
pub fn fence_irq_wake(seen: u64) -> FenceIrqWake {
    FenceIrqWake { seen, id: None }
}

impl Future for FenceIrqWake {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if GEN.load(Ordering::SeqCst) != self.seen {
            return Poll::Ready(());
        }
        {
            let mut parked = PARKED.lock();
            match self.id {
                Some(id) => match parked.iter_mut().find(|(i, _)| *i == id) {
                    Some((_, w)) => {
                        if !w.will_wake(cx.waker()) {
                            *w = cx.waker().clone();
                        }
                    }
                    None => parked.push((id, cx.waker().clone())),
                },
                None => {
                    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
                    parked.push((id, cx.waker().clone()));
                    self.id = Some(id);
                }
            }
        }
        // An interrupt between the first look and the park took the list
        // before this waker was in it.
        if GEN.load(Ordering::SeqCst) != self.seen {
            return Poll::Ready(());
        }
        Poll::Pending
    }
}

impl Drop for FenceIrqWake {
    fn drop(&mut self) {
        // A wait that ended on its timer leaves no waker behind.
        if let Some(id) = self.id {
            PARKED.lock().retain(|(i, _)| *i != id);
        }
    }
}

/// One line for `/proc/gpudbg`.
pub fn fence_irq_stats_line() -> alloc::string::String {
    alloc::format!(
        "fence irq: {} interrupts, {} parked waits woken, {} ({})",
        KICKS.load(Ordering::Relaxed),
        WOKEN.load(Ordering::Relaxed),
        if fence_irq_live() {
            "waits sleep on it"
        } else if VETO.load(Ordering::Relaxed) {
            "given up: waits poll"
        } else {
            "none yet: waits poll"
        },
        if PARKED.lock().is_empty() {
            "none parked"
        } else {
            "some parked"
        },
    )
}

/// Put the interrupt state back as a fresh boot has it: no interrupt seen,
/// none given up. A test that drives a driver into giving its interrupt up
/// sets [`VETO`] for the rest of the binary otherwise.
#[cfg(test)]
pub(crate) fn reset_for_test() {
    VETO.store(false, Ordering::Release);
    LIVE.store(false, Ordering::Release);
}

/// Whether a driver gave its interrupt up ([`fence_irq`] with `false`).
#[cfg(test)]
pub(crate) fn vetoed_for_test() -> bool {
    VETO.load(Ordering::Acquire)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::sync::Arc;
    use alloc::task::Wake;
    use core::sync::atomic::AtomicUsize;

    struct Count(AtomicUsize);
    impl Wake for Count {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn an_interrupt_wakes_a_parked_wait_and_one_before_the_park_is_not_slept_through() {
        let count = Arc::new(Count(AtomicUsize::new(0)));
        let waker = Waker::from(count.clone());
        let mut cx = Context::from_waker(&waker);

        let seen = fence_irq_gen();
        let mut wait = fence_irq_wake(seen);
        assert_eq!(Pin::new(&mut wait).poll(&mut cx), Poll::Pending);
        fence_irq(true);
        assert!(
            count.0.load(Ordering::SeqCst) >= 1,
            "the parked waker was woken"
        );
        assert_eq!(Pin::new(&mut wait).poll(&mut cx), Poll::Ready(()));
        drop(wait);

        // The interrupt lands after the waiter took its count but before
        // it parked: ready at once.
        let seen = fence_irq_gen();
        fence_irq(true);
        let mut late = fence_irq_wake(seen);
        assert_eq!(Pin::new(&mut late).poll(&mut cx), Poll::Ready(()));
    }

    #[test]
    fn a_wait_that_ends_on_its_timer_leaves_no_waker_behind() {
        let count = Arc::new(Count(AtomicUsize::new(0)));
        let waker = Waker::from(count);
        let mut cx = Context::from_waker(&waker);
        let mut wait = fence_irq_wake(fence_irq_gen());
        if Pin::new(&mut wait).poll(&mut cx) == Poll::Pending {
            let id = wait.id.expect("parked");
            drop(wait);
            assert!(!PARKED.lock().iter().any(|(i, _)| *i == id));
        }
    }
}
