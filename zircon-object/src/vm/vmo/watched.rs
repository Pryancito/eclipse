//! Memory whose bytes may be somewhere else for a while.
//!
//! Managed memory (`cudaMallocManaged`) goes to a GPU's video memory when a
//! program asks for it, and comes back when the CPU touches it. The CPU's
//! mapping is of an object of this kind: the pages themselves are another
//! object's, which keeps them the whole time, and a [`Keeper`] knows which of
//! them do not hold the bytes now. Every way to the pages from here asks it
//! first, and it brings the bytes back.
//!
//! The way out is [`Watched::hide`]: with the keeper already saying the pages
//! are on their way, it takes them from every page table, so the next touch
//! is a fault and the fault asks the keeper. A fault that was half way
//! through is caught as one that races with a decommit is
//! ([`VMObjectTrait::decommit_seq`]).

use super::*;
use core::sync::atomic::AtomicU64;

/// Who knows where the bytes of a [`Watched`] object's pages are.
pub trait Keeper: Send + Sync {
    /// Whether some page may not hold its bytes, or may be about to stop.
    /// Never waits: it is asked with locks held.
    fn any_away(&self) -> bool;

    /// Bring the bytes of pages `[first, end)` back, and run `then` before
    /// any of them can leave again. An error is bytes that did not come back,
    /// and then `then` is not run.
    fn at_home(&self, first: usize, end: usize, then: &mut dyn FnMut() -> ZxResult) -> ZxResult;

    /// A fault, or whoever maps the page as one does, asks for `page`, for
    /// writing when `write`; [`Keeper::at_home`] comes right after. Only
    /// while [`Keeper::any_away`].
    fn touched(&self, _page: usize, _write: bool) {}

    /// Some of the pages were pinned by somebody who reads and writes them
    /// by their physical address: they must not leave until [`Keeper::unpinned`].
    fn pinned(&self);

    /// One pin the less.
    fn unpinned(&self);
}

/// The object the CPU maps: `pages`, as long as `keeper` says they hold the
/// bytes.
pub struct Watched {
    pages: Arc<VmObject>,
    keeper: Arc<dyn Keeper>,
    mappings: Mutex<Vec<Weak<VmMapping>>>,
    hide_begin: AtomicU64,
    hide_end: AtomicU64,
}

impl Watched {
    pub(super) fn new(pages: Arc<VmObject>, keeper: Arc<dyn Keeper>) -> Arc<Self> {
        Arc::new(Watched {
            pages,
            keeper,
            mappings: Mutex::new(Vec::new()),
            hide_begin: AtomicU64::new(0),
            hide_end: AtomicU64::new(0),
        })
    }

    /// Take pages `[first, first + count)` from every page table that maps
    /// them through this object. The keeper must already answer
    /// [`Keeper::any_away`] with `true`, and make [`Keeper::at_home`] wait.
    pub fn hide(&self, first: usize, count: usize) {
        self.hide_begin.fetch_add(1, Ordering::AcqRel);
        // Upgraded and dropped with the list's lock released: the mapping
        // locks are waited for below, and a last reference may die here.
        let mappings: Vec<Arc<VmMapping>> = self
            .mappings
            .lock()
            .iter()
            .filter_map(Weak::upgrade)
            .collect();
        for mapping in mappings {
            mapping.range_change_blocking(first, count, RangeChangeOp::Unmap);
        }
        self.hide_end.fetch_add(1, Ordering::AcqRel);
    }

    /// The pages `[offset, offset + len)` touches, at home while `then` runs.
    fn at_home(&self, offset: usize, len: usize, then: &mut dyn FnMut() -> ZxResult) -> ZxResult {
        let end = offset.checked_add(len).ok_or(ZxError::OUT_OF_RANGE)?;
        self.keeper
            .at_home(offset / PAGE_SIZE, end.div_ceil(PAGE_SIZE), then)
    }

    fn page_home(&self, page_idx: usize) -> ZxResult {
        let end = page_idx.checked_add(1).ok_or(ZxError::OUT_OF_RANGE)?;
        self.keeper.at_home(page_idx, end, &mut || Ok(()))
    }

    fn all_home(&self) -> ZxResult {
        self.at_home(0, self.pages.len(), &mut || Ok(()))
    }
}

impl VMObjectTrait for Watched {
    fn read(&self, offset: usize, buf: &mut [u8]) -> ZxResult {
        self.at_home(offset, buf.len(), &mut || self.pages.read(offset, buf))
    }

    fn write(&self, offset: usize, buf: &[u8]) -> ZxResult {
        self.at_home(offset, buf.len(), &mut || self.pages.write(offset, buf))
    }

    fn zero(&self, offset: usize, len: usize) -> ZxResult {
        self.at_home(offset, len, &mut || self.pages.zero(offset, len))
    }

    fn len(&self) -> usize {
        self.pages.len()
    }

    fn set_len(&self, _len: usize) -> ZxResult {
        Err(ZxError::NOT_SUPPORTED)
    }

    fn commit_page(&self, page_idx: usize, flags: MMUFlags) -> ZxResult<PhysAddr> {
        // What leaves after this is `hide`'s to take back: the caller maps
        // the page only if `decommit_seq` stands still.
        if self.keeper.any_away() {
            self.keeper
                .touched(page_idx, flags.contains(MMUFlags::WRITE));
        }
        self.page_home(page_idx)?;
        self.pages.commit_page(page_idx, flags)
    }

    fn commit_pages_with(
        &self,
        f: &mut dyn FnMut(&mut dyn FnMut(usize, MMUFlags) -> ZxResult<PhysAddr>) -> ZxResult,
    ) -> ZxResult {
        // The caller holds its mapping's lock, which `hide` waits for, so the
        // keeper is not waited for here: a page that may be away is refused,
        // and demand faults bring it.
        self.pages.commit_pages_with(&mut |commit| {
            f(&mut |page_idx, flags| {
                if self.keeper.any_away() {
                    return Err(ZxError::BAD_STATE);
                }
                commit(page_idx, flags)
            })
        })
    }

    fn commit(&self, offset: usize, len: usize) -> ZxResult {
        self.pages.commit(offset, len)
    }

    fn decommit(&self, _offset: usize, _len: usize) -> ZxResult {
        // The pages are pinned for as long as the object lives.
        Err(ZxError::BAD_STATE)
    }

    fn create_child(&self, _offset: usize, _len: usize) -> ZxResult<Arc<dyn VMObjectTrait>> {
        // A clone would read the pages behind the keeper's back.
        Err(ZxError::NOT_SUPPORTED)
    }

    fn append_mapping(&self, mapping: Weak<VmMapping>) {
        let mut mappings = self.mappings.lock();
        mappings.retain(|m| m.strong_count() != 0);
        mappings.push(mapping);
    }

    fn remove_mapping(&self, mapping: Weak<VmMapping>) {
        self.mappings
            .lock()
            .retain(|m| m.strong_count() != 0 && !m.ptr_eq(&mapping));
    }

    fn any_mapping(&self, pred: &dyn Fn(&VmMapping) -> bool) -> bool {
        let mappings: Vec<Arc<VmMapping>> = self
            .mappings
            .lock()
            .iter()
            .filter_map(Weak::upgrade)
            .collect();
        mappings.iter().any(|m| pred(m))
    }

    fn complete_info(&self, info: &mut VmoInfo) {
        self.pages.complete_info(info);
    }

    fn cache_policy(&self) -> CachePolicy {
        self.pages.cache_policy()
    }

    fn set_cache_policy(&self, _policy: CachePolicy) -> ZxResult {
        Err(ZxError::BAD_STATE)
    }

    fn committed_pages_in_range(&self, start_idx: usize, end_idx: usize) -> usize {
        self.pages.committed_pages_in_range(start_idx, end_idx)
    }

    fn pin(&self, offset: usize, len: usize) -> ZxResult {
        // Counted with the pages home, so none leaves in between.
        self.at_home(offset, len, &mut || {
            self.pages.trait_.pin(offset, len)?;
            self.keeper.pinned();
            Ok(())
        })
    }

    fn unpin(&self, offset: usize, len: usize) -> ZxResult {
        self.pages.trait_.unpin(offset, len)?;
        self.keeper.unpinned();
        Ok(())
    }

    fn is_paged(&self) -> bool {
        true
    }

    fn set_shared(&self) {
        self.pages.trait_.set_shared();
    }

    fn is_shared(&self) -> bool {
        true
    }

    fn committed_paddr(&self, page_idx: usize) -> Option<PhysAddr> {
        // Whoever maps what is committed (a `fork`) leaves an away page
        // out, for a fault to bring.
        if self.keeper.any_away() {
            return None;
        }
        self.pages.committed_paddr(page_idx)
    }

    fn fork_copy(&self, racing_writers: bool) -> ZxResult<Arc<dyn VMObjectTrait>> {
        self.all_home()?;
        self.pages.trait_.fork_copy(racing_writers)
    }

    fn decommit_seq(&self) -> (u64, u64) {
        (
            self.hide_begin.load(Ordering::Acquire),
            self.hide_end.load(Ordering::Acquire),
        )
    }
}

#[cfg(test)]
#[path = "watched_tests.rs"]
mod tests;
