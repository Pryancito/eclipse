//! What a mapping says about itself to code outside the VMAR.
//!
//! In a file of its own because `vmar.rs` sits at its size ceiling.

use super::*;

impl VmMapping {
    /// The VMO this mapping covers. Used by `msync` to write back shared
    /// file-backed objects without walking internal VMAR state again.
    pub fn vmo(&self) -> &Arc<VmObject> {
        &self.vmo
    }

    /// The most this mapping may ever be given: `mprotect` can raise the
    /// pages up to these flags and no further. Linux keeps the same thing
    /// as a VMA's `VM_MAY*` bits; a mapping whose ceiling holds `WRITE` is
    /// one Linux counts in `i_mmap_writable` (`VM_SHARED | VM_MAYWRITE`)
    /// when its object is a shared file cache.
    pub fn permissions(&self) -> MMUFlags {
        self.permissions
    }
}

impl VmAddressRegion {
    /// The mappings of THIS region that overlap `[begin, end)`, in address
    /// order, in O(log n + k): the one that may straddle `begin`, then the
    /// ones that start inside. `mprotect` and `madvise` used to filter every
    /// mapping of the region for the handful they touch, so each call cost a
    /// walk of the whole address space (thousands of mappings in a Mesa or
    /// Firefox process). An empty or wrapped range overlaps nothing.
    pub(super) fn mappings_in(
        inner: &VmarInner,
        begin: VirtAddr,
        end: VirtAddr,
    ) -> impl Iterator<Item = &Arc<VmMapping>> {
        let lower = inner
            .mappings
            .range(..=begin)
            .next_back()
            .map_or(begin, |(k, _)| *k);
        let upper = end.max(lower);
        inner
            .mappings
            .range(lower..upper)
            .map(|(_, m)| m)
            .filter(move |m| begin < end && m.end_addr() > begin)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mappings_in_finds_the_straddler_and_the_ones_inside_only() {
        let root = VmAddressRegion::new_root();
        let at = |page: usize, pages: usize| {
            root.map_at(
                0x1000_0000 + page * PAGE_SIZE,
                VmObject::new_paged(pages),
                0,
                pages * PAGE_SIZE,
                MMUFlags::READ | MMUFlags::USER,
            )
            .expect("mapped")
        };
        let a = at(0, 4);
        let b = at(4, 2);
        let c = at(8, 2);
        let _d = at(12, 1);
        let guard = root.inner.lock();
        let inner = guard.as_ref().unwrap();
        let starts = |begin: usize, end: usize| -> Vec<usize> {
            VmAddressRegion::mappings_in(inner, begin, end)
                .map(|m| m.addr())
                .collect()
        };
        assert_eq!(starts(a + 3 * PAGE_SIZE, c + PAGE_SIZE), [a, b, c]);
        assert_eq!(starts(b + 2 * PAGE_SIZE, c), [] as [usize; 0], "the gap");
        assert_eq!(starts(c + PAGE_SIZE, c + 2 * PAGE_SIZE), [c]);
        assert_eq!(starts(c, c), [] as [usize; 0], "empty");
        assert_eq!(starts(c, a), [] as [usize; 0], "wrapped");
    }
}
