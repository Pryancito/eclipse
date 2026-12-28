//! The guard gap under a Linux process's stack: no mapping the kernel places
//! goes there.
//!
//! Linux keeps `stack_guard_gap` (256 pages, 1 MiB) free below the stack
//! (`vm_start_gap`): neither the search for a hole nor a hint may put a
//! mapping in it. It is what stops a deep recursion, or a big `alloca`, from
//! running off the bottom of the stack into a heap or library mapping that
//! happens to sit just under it and writing there with no fault: the "stack
//! clash" (CVE-2017-1000364, LTP `stack_clash`). A fault in the gap is a
//! `SIGSEGV`.
//!
//! This kernel placed a mapping with no address in the first hole that fit,
//! and once the space below was full the first hole was the one just under
//! the stack: LTP `stack_clash` got its `mmap` there. Now the loader names
//! the stack's bottom ([`VmAddressRegion::set_stack_gap`]) and the searches
//! step over `[bottom - STACK_GUARD_GAP, bottom)`. `MAP_FIXED` and
//! `MAP_FIXED_NOREPLACE` still go there when asked, as in Linux: only a
//! placement the kernel chooses keeps out. What the loader itself maps there
//! (the vDSO and the signal page, just under the stack) is placed at fixed
//! addresses and stays.

use super::*;

/// Linux's default `stack_guard_gap`: 256 pages.
pub const STACK_GUARD_GAP: usize = 256 * PAGE_SIZE;

impl VmAddressRegion {
    /// Keep the [`STACK_GUARD_GAP`] under `stack_bottom` free of mappings
    /// the kernel places in this address space, from now on (`exec`).
    pub fn set_stack_gap(&self, stack_bottom: VirtAddr) {
        let start = stack_bottom.saturating_sub(STACK_GUARD_GAP).max(self.addr);
        if let Some(inner) = self.inner.lock().as_mut() {
            inner.stack_gap = (start < stack_bottom).then_some((start, stack_bottom));
        }
    }

    /// The gap kept free under the stack, `[start, end)`, if there is one.
    pub fn stack_gap(&self) -> Option<(VirtAddr, VirtAddr)> {
        self.inner.lock().as_ref().and_then(|inner| inner.stack_gap)
    }

    /// Whether `[addr, addr + len)` reaches into the gap under the stack: a
    /// hint there is not taken (`get_unmapped_area`'s `vm_start_gap` test).
    pub fn in_stack_gap(&self, addr: VirtAddr, len: usize) -> bool {
        let gap = self.stack_gap();
        addr.checked_add(len)
            .is_some_and(|end| overlaps(gap, addr, end))
    }

    /// A forked address space keeps its parent's gap: the stack is where it
    /// was.
    pub(super) fn copy_stack_gap_from(&self, src: &VmAddressRegion) {
        let gap = src.stack_gap();
        if let Some(inner) = self.inner.lock().as_mut() {
            inner.stack_gap = gap;
        }
    }
}

/// The gap, when `[start, end)` reaches into it.
pub(super) fn hit(
    inner: &VmarInner,
    start: VirtAddr,
    end: VirtAddr,
) -> Option<(VirtAddr, VirtAddr)> {
    inner
        .stack_gap
        .filter(|_| overlaps(inner.stack_gap, start, end))
}

fn overlaps(gap: Option<(VirtAddr, VirtAddr)>, start: VirtAddr, end: VirtAddr) -> bool {
    gap.is_some_and(|(gs, ge)| gs < end && start < ge)
}

#[cfg(test)]
#[path = "stack_gap_tests.rs"]
mod stack_gap_tests;
