//! Adding to a counter only this CPU writes.
//!
//! A locked add costs some twenty cycles even on a line nobody else has. On a
//! per-CPU row it guards against one thing, an interrupt landing in the
//! middle, and an add that is a single instruction cannot be interrupted in
//! the middle: Linux's `this_cpu_add`. Kernel code is not moved to another
//! CPU between asking for its row and adding to it (no preemption from an
//! interrupt), which the per-CPU lock depth relies on as well.
//!
//! Elsewhere (the other architectures, and the hosted builds, where a "CPU"
//! is any number of threads) it is the relaxed atomic it always was.

use core::sync::atomic::{AtomicIsize, AtomicU64};

/// Add `delta` to `cell`, a counter of this CPU's, and answer its new value.
#[inline(always)]
pub fn add(cell: &AtomicIsize, delta: isize) -> isize {
    #[cfg(all(target_os = "none", target_arch = "x86_64"))]
    {
        let mut old = delta;
        // SAFETY: an aligned word this reference keeps alive, written in one
        // instruction; other CPUs only load it.
        unsafe {
            core::arch::asm!(
                "xadd qword ptr [{}], {}",
                in(reg) cell.as_ptr(),
                inout(reg) old,
                options(nostack),
            )
        };
        old.wrapping_add(delta)
    }
    #[cfg(not(all(target_os = "none", target_arch = "x86_64")))]
    {
        cell.fetch_add(delta, core::sync::atomic::Ordering::Relaxed)
            .wrapping_add(delta)
    }
}

/// [`add`] for a counter that only grows, with no answer.
#[inline(always)]
pub fn bump(cell: &AtomicU64, by: u64) {
    #[cfg(all(target_os = "none", target_arch = "x86_64"))]
    // SAFETY: as in `add`.
    unsafe {
        core::arch::asm!(
            "add qword ptr [{}], {}",
            in(reg) cell.as_ptr(),
            in(reg) by,
            options(nostack),
        )
    };
    #[cfg(not(all(target_os = "none", target_arch = "x86_64")))]
    cell.fetch_add(by, core::sync::atomic::Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_answers_the_new_value_and_takes_negatives() {
        let c = AtomicIsize::new(5);
        assert_eq!(add(&c, -7), -2);
        assert_eq!(add(&c, 3), 1);
        assert_eq!(c.into_inner(), 1);
    }

    #[test]
    fn bump_adds() {
        let c = AtomicU64::new(1);
        bump(&c, 41);
        assert_eq!(c.into_inner(), 42);
    }
}
