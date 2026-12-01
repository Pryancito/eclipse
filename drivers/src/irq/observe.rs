//! A hook the interrupt controllers call with each interrupt id they
//! dispatch, so the kernel can count them per CPU (`/proc/interrupts`).
//!
//! The drivers crate cannot name the kernel's counters or ask which CPU it is
//! on, so the kernel hands it a plain function once at boot. Until it does,
//! and on the host, the call is a load and a branch.

use core::sync::atomic::{AtomicUsize, Ordering};

static OBSERVER: AtomicUsize = AtomicUsize::new(0);

/// Install `f`; it is called with the controller's own interrupt id, on the
/// CPU taking the interrupt, with interrupts masked.
pub fn set_observer(f: fn(usize)) {
    OBSERVER.store(f as usize, Ordering::Release);
}

/// Report one interrupt.
#[inline]
pub fn note(id: usize) {
    let f = OBSERVER.load(Ordering::Acquire);
    if f != 0 {
        // SAFETY: only `set_observer` stores here, and it stores a `fn(usize)`.
        let f: fn(usize) = unsafe { core::mem::transmute(f) };
        f(id);
    }
}
