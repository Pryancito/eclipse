//! A value one context at a time may use, and nobody waits for.
//!
//! The heap's front cache was behind the interrupt-masking ticket mutex,
//! always with `try_lock`. Whoever finds it busy (an interrupt on the same
//! CPU, a drain from another) takes a miss and goes on, so neither the queue
//! nor the masked interrupts bought anything, and they were 150 instructions
//! of every allocation and its free.
//!
//! A holder a fault abandons leaves the value busy for good: its CPU then
//! misses the cache on every call, and nothing hangs.

use core::cell::UnsafeCell;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, Ordering};

/// On lines of its own: one per CPU sits beside the next.
#[repr(align(64))]
pub struct TryCell<T> {
    busy: AtomicBool,
    value: UnsafeCell<T>,
}

// SAFETY: `busy` lets one holder at the value at a time, whatever CPU or
// interrupt it is on.
unsafe impl<T: Send> Sync for TryCell<T> {}

pub struct Held<'a, T>(&'a TryCell<T>);

impl<T> TryCell<T> {
    pub const fn new(value: T) -> Self {
        TryCell {
            busy: AtomicBool::new(false),
            value: UnsafeCell::new(value),
        }
    }

    /// The value, or `None` while somebody has it.
    #[inline(always)]
    pub fn try_hold(&self) -> Option<Held<'_, T>> {
        self.busy
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
            // Not `then_some`: a `Held` made and dropped lets go.
            .then(|| Held(self))
    }
}

impl<T> Deref for Held<'_, T> {
    type Target = T;
    #[inline(always)]
    fn deref(&self) -> &T {
        // SAFETY: `busy` is this holder's.
        unsafe { &*self.0.value.get() }
    }
}

impl<T> DerefMut for Held<'_, T> {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: as above.
        unsafe { &mut *self.0.value.get() }
    }
}

impl<T> Drop for Held<'_, T> {
    #[inline(always)]
    fn drop(&mut self) {
        self.0.busy.store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_holder_is_told_no_until_the_first_lets_go() {
        let c = TryCell::new(1);
        let mut a = c.try_hold().unwrap();
        assert!(c.try_hold().is_none());
        *a = 2;
        // A refusal must not let go of what it never held.
        assert!(c.try_hold().is_none());
        drop(a);
        assert_eq!(*c.try_hold().unwrap(), 2);
    }

    #[test]
    fn holders_on_many_threads_never_overlap() {
        let c = std::sync::Arc::new(TryCell::new((0u64, 0u64)));
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let c = c.clone();
                std::thread::spawn(move || {
                    let mut got = 0;
                    while got < 20_000 {
                        if let Some(mut v) = c.try_hold() {
                            let (a, b) = &mut *v;
                            *a += 1;
                            *b += 1;
                            assert_eq!(a, b);
                            got += 1;
                        }
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(*c.try_hold().unwrap(), (80_000, 80_000));
    }
}
