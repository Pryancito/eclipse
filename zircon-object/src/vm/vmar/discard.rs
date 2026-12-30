//! Giving private anonymous memory back when a process lets go of it.
//!
//! Linux frees the pages of a private anonymous range at once when the
//! process says it is done with them: `madvise(MADV_DONTNEED)` /
//! `MADV_FREE`, a `munmap` of part of a mapping, an `mmap(MAP_FIXED)` over
//! part of one. Here the frames stayed with the mapping's VMO -- DONTNEED
//! zeroed them in place, a partial cut only dropped the PTEs -- until the
//! VMO's last mapping went. A browser decommits all the time (mozjemalloc
//! purges with DONTNEED/FREE, the JS GC decommits arenas, the JIT pool and
//! jemalloc's chunk recycling remap pieces `PROT_NONE` with `MAP_FIXED`), so
//! its memory only ever grew, and a long heavy page (YouTube Music) ended at
//! the OOM killer. Each kept page also kept its `frames` tree entry in the
//! kernel heap.
//!
//! The frames may go only where nothing can read them again: the object is
//! private anonymous memory ([`VmObject::discard_unseen`] asks it) and no
//! other live mapping shows those pages. A `mremap` move maps the same VMO
//! window at the new address BEFORE cutting the old one, so the moved pages
//! are seen and kept.

use super::*;

impl VmMapping {
    /// The VMO pages `[start, end)` this mapping shows, `None` when empty.
    pub(crate) fn vmo_pages(&self) -> Option<(usize, usize)> {
        let inner = self.inner.lock();
        if inner.size == 0 {
            return None;
        }
        let start = inner.vmo_offset / PAGE_SIZE;
        Some((start, start + pages(inner.size)))
    }

    /// The VMO pages `[first, end)` this mapping shows for the addresses
    /// `[begin, end)`, with its VMO: what a `cut` of that range is about to
    /// stop showing. `None` when they do not meet.
    pub(super) fn cut_window(
        &self,
        begin: VirtAddr,
        end: VirtAddr,
    ) -> Option<(Arc<VmObject>, usize, usize)> {
        let inner = self.inner.lock();
        let b = begin.max(inner.addr);
        let e = end.min(inner.end_addr());
        if b >= e {
            return None;
        }
        let first = (inner.vmo_offset + (b - inner.addr)) / PAGE_SIZE;
        Some((self.vmo.clone(), first, first + pages(e - b)))
    }

    /// `MADV_DONTNEED` on the private anonymous VMO pages `[first, end)` of
    /// this mapping, after its PTEs went: the frames go back when nobody
    /// else shows the pages; under a COW clone the pages are zeroed through
    /// the copy-on-write aware `zero`; otherwise (a pinned page) they are
    /// zeroed in place as before. Pages another mapping shows are left alone.
    pub(super) fn dontneed_private(&self, first: usize, end: usize) {
        match self.vmo.discard_unseen(Some(self), first, end) {
            Discard::Done | Discard::Seen => {}
            Discard::Cloned => {
                // The clone keeps reading its snapshot; this object's own
                // pages read as zero again, as DONTNEED promises.
                let end = end.min(self.vmo.len() / PAGE_SIZE);
                if end > first {
                    let _ = self.vmo.zero(first * PAGE_SIZE, (end - first) * PAGE_SIZE);
                }
            }
            Discard::Refused => {
                if self.vmo.is_shared_object() || self.vmo.share_count() > 1 {
                    return;
                }
                let end = end.min(self.vmo.len() / PAGE_SIZE);
                for page in first..end {
                    if let Some(pa) = self.vmo.committed_paddr(page) {
                        kernel_hal::mem::pmem_zero(pa, PAGE_SIZE);
                    }
                }
            }
        }
    }
}

/// A new demand-paged object of `pages` pages that stands for memory of
/// `source`'s kind: an `mremap` tail or a fork copy of private anonymous
/// memory is private anonymous memory too, and may give its frames back.
/// The object an `mremap` that grows past `source`'s end maps the new
/// part with: the file going on, for a private file mapping
/// ([`VmObject::borrowing_continuation`]), demand-zero memory like
/// [`paged_like`] otherwise. `source_ends_here`: the grown part starts
/// where `source` ends, and is not a hole cut out of its middle.
///
/// Shared anonymous memory is one object of a fixed size (Linux's shmem
/// file): a mapping grown past it shows no page there, and a touch is
/// `SIGBUS`. Its tail is an empty object, whose every fault is
/// `OUT_OF_RANGE`.
pub(super) fn tail_like(source: &VmObject, source_ends_here: bool, pages: usize) -> Arc<VmObject> {
    if source.is_share_on_fork() && !source.is_file_backed_or_borrower() {
        let none = VmObject::new_paged(0);
        none.set_share_on_fork();
        return none;
    }
    source_ends_here
        .then(|| source.borrowing_continuation(pages))
        .flatten()
        .unwrap_or_else(|| paged_like(source, pages))
}

pub(super) fn paged_like(source: &VmObject, pages: usize) -> Arc<VmObject> {
    let vmo = VmObject::new_paged(pages);
    if source.is_anon_private() {
        vmo.set_anon_private();
    }
    vmo
}

/// After `unmap_inner_why` cut `windows` out of their mappings: give back
/// the frames of the ones no mapping shows any more. A VMO only this list
/// still holds is about to drop with all its frames anyway, and is skipped:
/// that is a whole `munmap`, which must not pay a walk of its range.
pub(super) fn release_cut_windows(windows: Vec<(Arc<VmObject>, usize, usize)>) {
    for (vmo, first, end) in windows {
        if Arc::strong_count(&vmo) > 1 {
            let _ = vmo.discard_unseen(None, first, end);
        }
    }
}

#[cfg(test)]
#[path = "discard_tests.rs"]
mod tests;
