//! How a hosted lock waits (`Relax`): spinning, as `spin`'s do, until the
//! program says otherwise ([`set_relax`]). A driver run as a process says
//! to yield: its threads are preempted, and a thread that holds a lock
//! and is off its CPU is waited for by every other spinning through its
//! slice.

use core::sync::atomic::{AtomicUsize, Ordering};

/// The function a wait calls, or 0 for none (spin).
static RELAX: AtomicUsize = AtomicUsize::new(0);

/// From now on a hosted lock that is taken waits by calling `f` (a yield
/// of the CPU), and not by spinning.
pub fn set_relax(f: fn()) {
    RELAX.store(f as usize, Ordering::Release);
}

/// One turn of a wait.
#[inline]
pub(crate) fn relax() {
    match RELAX.load(Ordering::Acquire) {
        0 => core::hint::spin_loop(),
        f => {
            // SAFETY: only `set_relax` stores here, and what it stores is
            // a `fn()`.
            let f: fn() = unsafe { core::mem::transmute::<usize, fn()>(f) };
            f()
        }
    }
}

/// `spin`'s relax strategy for the hosted locks: [`relax`].
pub struct Relax;

impl ::spin::RelaxStrategy for Relax {
    #[inline]
    fn relax() {
        relax();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::AtomicU32;

    static CALLED: AtomicU32 = AtomicU32::new(0);

    fn counted() {
        CALLED.fetch_add(1, Ordering::Relaxed);
        std::thread::yield_now();
    }

    #[test]
    fn a_taken_lock_waits_as_the_program_says() {
        set_relax(counted);
        let lock = std::sync::Arc::new(crate::Mutex::new(0u32));
        let held = lock.lock();
        let other = {
            let lock = lock.clone();
            std::thread::spawn(move || *lock.lock() += 1)
        };
        while CALLED.load(Ordering::Relaxed) == 0 {
            std::thread::yield_now();
        }
        drop(held);
        other.join().unwrap();
        assert_eq!(*lock.lock(), 1);
        crate::pump();
        RELAX.store(0, Ordering::Release);
    }
}
