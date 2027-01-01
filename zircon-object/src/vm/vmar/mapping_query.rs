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

impl VmMapping {
    /// Whether this mapping touched page `vmo_page` of its object since this
    /// was last asked, forgetting it ([`GenericPageTable::take_accessed`]):
    /// `None` when it does not map that page or its table cannot tell.
    ///
    /// The address is read under the mapping's lock and the table asked
    /// with it down: a mapping moved in between has its old address asked,
    /// which only misjudges how recently one page was used.
    pub(crate) fn take_accessed(&self, vmo_page: usize) -> Option<bool> {
        let vaddr = {
            let inner = self.inner.lock();
            let first = inner.vmo_offset / PAGE_SIZE;
            if vmo_page < first || vmo_page >= first + inner.size / PAGE_SIZE {
                return None;
            }
            inner.addr + (vmo_page - first) * PAGE_SIZE
        };
        self.page_table.lock().take_accessed(vaddr)
    }
}

impl VmAddressRegion {
    /// The private anonymous objects (`VmObject::is_anon_private`) mapped
    /// anywhere in this region tree, appended to `out`: what
    /// reclaim may move out to swap. `NO_MEMORY` when `out` cannot grow.
    pub fn anon_objects(&self, out: &mut Vec<Arc<VmObject>>) -> ZxResult {
        self.anon_objects_except(out, &|_, _| false)
    }

    /// [`anon_objects`](Self::anon_objects) less every object a mapping
    /// shows in a range `kept(start, end)` says must stay in memory
    /// (`mlock`): such an object is left out whole, whatever else of it is
    /// mapped elsewhere.
    pub fn anon_objects_except(
        &self,
        out: &mut Vec<Arc<VmObject>>,
        kept: &dyn Fn(VirtAddr, VirtAddr) -> bool,
    ) -> ZxResult {
        let mut held = Vec::new();
        self.collect_anon(out, &mut held, kept)?;
        if !held.is_empty() {
            out.retain(|v| !held.iter().any(|h| Arc::ptr_eq(h, v)));
        }
        Ok(())
    }

    fn collect_anon(
        &self,
        out: &mut Vec<Arc<VmObject>>,
        held: &mut Vec<Arc<VmObject>>,
        kept: &dyn Fn(VirtAddr, VirtAddr) -> bool,
    ) -> ZxResult {
        let children: Vec<_> = {
            let guard = self.inner.lock();
            let Some(inner) = guard.as_ref() else {
                return Ok(());
            };
            for map in inner.mappings.values() {
                if !map.vmo.is_anon_private() {
                    continue;
                }
                if kept(map.addr(), map.end_addr()) {
                    if !held.iter().any(|v| Arc::ptr_eq(v, &map.vmo)) {
                        held.try_reserve(1).map_err(|_| ZxError::NO_MEMORY)?;
                        held.push(map.vmo.clone());
                    }
                    continue;
                }
                // The pieces of one object an `munmap` or `mprotect` cut
                // apart lie next to each other: only the last is compared,
                // and an object seen twice is only scanned twice.
                if !out.last().is_some_and(|v| Arc::ptr_eq(v, &map.vmo)) {
                    out.try_reserve(1).map_err(|_| ZxError::NO_MEMORY)?;
                    out.push(map.vmo.clone());
                }
            }
            inner.children.to_vec()
        };
        for child in children {
            child.collect_anon(out, held, kept)?;
        }
        Ok(())
    }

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
