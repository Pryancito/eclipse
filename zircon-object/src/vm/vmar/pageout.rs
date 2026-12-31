//! `madvise(MADV_PAGEOUT)` and `madvise(MADV_COLD)` on private anonymous
//! memory.
//!
//! `MADV_PAGEOUT`: the process says it will not touch the range for a
//! while; its pages go to swap now, as reclaim would send them under
//! pressure (Linux `madvise_pageout`). With no swap store, or for memory
//! that is not this process's own anonymous memory (a file's cache, shared
//! memory, a zircon clone's parent), nothing moves: the advice is a hint
//! and still succeeds.
//!
//! `MADV_COLD`: the pages should be the first to go when memory runs
//! short (Linux moves them to the inactive list). Here the reclaim clock
//! passes over a page touched since its last look; the advice forgets
//! those marks, so the next sweep takes the range. On a page table whose
//! accessed bit is kept by software (riscv64, aarch64) there are no marks
//! and the advice changes nothing.

use super::*;

impl VmAddressRegion {
    /// `MADV_PAGEOUT` over `[addr, addr + len)`: the pages that went to
    /// swap.
    pub fn madv_pageout(&self, addr: VirtAddr, len: usize) -> usize {
        let mut gone = 0;
        self.each_window(addr, len, &mut |vmo, first, end| {
            gone += vmo.swap_out(first, end).unwrap_or(0);
        });
        gone
    }

    /// `MADV_COLD` over `[addr, addr + len)`.
    pub fn madv_cold(&self, addr: VirtAddr, len: usize) {
        self.each_mapping(addr, len, &mut |map, b, e| {
            if !map.vmo.is_anon_private() {
                return;
            }
            if let Some((_, first, end)) = map.cut_window(b, e) {
                for page in first..end {
                    map.take_accessed(page);
                }
            }
        });
    }

    /// `f(vmo, first, end)` for the VMO pages each mapping in the range
    /// shows, down the tree.
    fn each_window(
        &self,
        addr: VirtAddr,
        len: usize,
        f: &mut dyn FnMut(&Arc<VmObject>, usize, usize),
    ) {
        self.each_mapping(addr, len, &mut |map, b, e| {
            if let Some((vmo, first, end)) = map.cut_window(b, e) {
                f(&vmo, first, end);
            }
        });
    }

    /// `f(mapping, begin, end)` for each mapping that meets the range, with
    /// the part of the range it covers, down the tree. The region's lock is
    /// down while `f` runs.
    fn each_mapping(
        &self,
        addr: VirtAddr,
        len: usize,
        f: &mut dyn FnMut(&Arc<VmMapping>, VirtAddr, VirtAddr),
    ) {
        if !page_aligned(addr) || len == 0 {
            return;
        }
        let end = addr.saturating_add(len);
        let (mappings, children) = {
            let guard = self.inner.lock();
            let Some(inner) = guard.as_ref() else {
                return;
            };
            let m: Vec<_> = Self::mappings_in(inner, addr, end).cloned().collect();
            let c: Vec<_> = inner
                .children
                .iter()
                .filter(|ch| ch.end_addr() > addr && ch.addr() < end)
                .cloned()
                .collect();
            (m, c)
        };
        for map in mappings {
            let b = addr.max(map.addr());
            let e = end.min(map.end_addr());
            if b < e {
                f(&map, b, e);
            }
        }
        for child in children {
            let b = addr.max(child.addr());
            let e = end.min(child.end_addr());
            if b < e {
                child.each_mapping(b, e - b, f);
            }
        }
    }
}

#[cfg(test)]
#[path = "pageout_tests.rs"]
mod tests;
