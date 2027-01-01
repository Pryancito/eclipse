//! One object over several others laid end to end: page `i` is page
//! `i % run_pages` of run `i / run_pages`. Huge pages (`MAP_HUGETLB`, SysV
//! `SHM_HUGETLB`, hugetlbfs files) are each a physically contiguous object
//! of their own, held by a pool that sees one as free when nobody else holds
//! it; a mapping of several of them is one object over all of them, so it is
//! one mapping, `shmdt` finds it, and each run's holder count says who still
//! uses it.
//!
//! A run may be missing at the start (`MAP_NORESERVE`): its first use asks
//! the [`RunSource`] for it, and a source with none to give makes that use
//! fail with `OUT_OF_RANGE`, which a fault turns into `SIGBUS`, as Linux
//! does when a huge page cannot be allocated at fault time. A run's first
//! use (a fault, a pin, a read or a write through this object) is reported
//! once to the source: the pool counts a page that was handed out but never
//! used as reserved, as Linux does until its first fault.
//!
//! The runs' pages are committed and pinned for their lives. Nothing is ever
//! decommitted through here, and a copy-on-write child is refused: a fork
//! that does not share the object copies it.

use super::*;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

/// Pages `[at, at + n)` of a run touches (bytes in, pages out).
fn pages_in(at: usize, n: usize) -> usize {
    (at + n).div_ceil(PAGE_SIZE) - at / PAGE_SIZE
}

/// Where the runs of a [`VMObjectRuns`] come from.
pub trait RunSource: Send + Sync {
    /// Run `i`, on its first use, when it was not given at the start.
    /// `None` when there is none to give.
    fn fill(&self, i: usize) -> Option<Arc<VmObject>>;
    /// The first use of `run`.
    fn touched(&self, run: &Arc<VmObject>);
    /// Whether a run no mapping shows any more stays: a SysV segment keeps
    /// its pages with nothing attached. Otherwise an unmap lets it go.
    fn keeps_unseen(&self) -> bool {
        false
    }
}

pub struct VMObjectRuns {
    runs: Vec<Mutex<Option<Arc<VmObject>>>>,
    run_pages: usize,
    touched: Vec<AtomicBool>,
    /// Pages of each run pinned through this object (`pin` less `unpin`).
    /// A pinned run is not let go of by
    /// [`forget_range`](VMObjectTrait::forget_range): whoever pinned it (a
    /// device, an `io_uring` ring) goes on writing its frames, and the pool
    /// would hand a run nobody else holds to the next process. It stays
    /// until a later forget finds it unpinned, as Linux keeps a pinned page
    /// alive past a hole punch.
    pinned: Vec<AtomicUsize>,
    source: Option<Arc<dyn RunSource>>,
    /// Who maps this object, for [`VMObjectTrait::forget_from`].
    mappings: Mutex<Vec<Weak<VmMapping>>>,
    /// The decommit generation (`VMObjectTrait::decommit_seq`): a
    /// [`forget_range`](VMObjectTrait::forget_range) counts `begin` before it
    /// takes runs out and `end` once every mapping had its entries taken
    /// away. A fault that got a page of a run before the run went, and
    /// installs its entry after the unmap pass, sees the change and goes
    /// again: without it the entry outlived the run, and the huge page went
    /// back to the pool, to the next process that asked, still mapped here.
    forget_begin: AtomicU64,
    forget_end: AtomicU64,
}

impl VMObjectRuns {
    pub fn new(
        runs: Vec<Option<Arc<VmObject>>>,
        run_pages: usize,
        source: Option<Arc<dyn RunSource>>,
    ) -> Arc<Self> {
        let touched = runs.iter().map(|_| AtomicBool::new(false)).collect();
        let pinned = runs.iter().map(|_| AtomicUsize::new(0)).collect();
        Arc::new(VMObjectRuns {
            runs: runs.into_iter().map(Mutex::new).collect(),
            run_pages,
            touched,
            pinned,
            source,
            mappings: Mutex::new(Vec::new()),
            forget_begin: AtomicU64::new(0),
            forget_end: AtomicU64::new(0),
        })
    }

    fn size(&self) -> usize {
        self.runs.len() * self.run_pages * PAGE_SIZE
    }

    fn check_range(&self, offset: usize, len: usize) -> ZxResult {
        let end = offset.checked_add(len).ok_or(ZxError::OUT_OF_RANGE)?;
        if end > self.size() {
            return Err(ZxError::OUT_OF_RANGE);
        }
        Ok(())
    }

    /// Run `i` as it is now, `None` when it is still missing.
    fn present(&self, i: usize) -> Option<Arc<VmObject>> {
        self.runs.get(i)?.lock().clone()
    }

    /// Run `i` for a use: made by the source when missing, and its first
    /// use reported. The source is asked with no lock held (it may wait for
    /// whoever is changing what it fills from); a run another use put in
    /// meanwhile wins, and the one made here is dropped.
    fn used(&self, i: usize) -> ZxResult<Arc<VmObject>> {
        let slot = self.runs.get(i).ok_or(ZxError::OUT_OF_RANGE)?;
        let present = slot.lock().clone();
        let run = match present {
            Some(run) => run,
            None => {
                let made = self
                    .source
                    .as_ref()
                    .and_then(|s| s.fill(i))
                    .filter(|r| r.len() == self.run_pages * PAGE_SIZE)
                    .ok_or(ZxError::OUT_OF_RANGE)?;
                let mut slot = slot.lock();
                match &*slot {
                    Some(run) => run.clone(),
                    None => {
                        *slot = Some(made.clone());
                        made
                    }
                }
            }
        };
        if let Some(s) = &self.source {
            let t = &self.touched[i];
            if !t.load(Ordering::Relaxed) && !t.swap(true, Ordering::Relaxed) {
                s.touched(&run);
            }
        }
        Ok(run)
    }

    /// Run `f` on each piece of `[offset, offset + len)`: the run (made when
    /// `use_` and missing; a missing one is skipped otherwise), the offset
    /// in it, and where the piece starts in the range.
    fn each(
        &self,
        offset: usize,
        len: usize,
        use_: bool,
        mut f: impl FnMut(&Arc<VmObject>, usize, usize, usize) -> ZxResult,
    ) -> ZxResult {
        self.check_range(offset, len)?;
        let run_len = self.run_pages * PAGE_SIZE;
        let mut done = 0;
        while done < len {
            let at = offset + done;
            let i = at / run_len;
            let in_run = at % run_len;
            let n = (run_len - in_run).min(len - done);
            let run = if use_ {
                Some(self.used(i)?)
            } else {
                self.present(i)
            };
            if let Some(run) = run {
                f(&run, in_run, done, n)?;
            }
            done += n;
        }
        Ok(())
    }
}

impl VMObjectTrait for VMObjectRuns {
    fn read(&self, offset: usize, buf: &mut [u8]) -> ZxResult {
        let len = buf.len();
        self.each(offset, len, true, |run, at, from, n| {
            run.trait_.read(at, &mut buf[from..from + n])
        })
    }

    fn write(&self, offset: usize, buf: &[u8]) -> ZxResult {
        self.each(offset, buf.len(), true, |run, at, from, n| {
            run.trait_.write(at, &buf[from..from + n])
        })
    }

    fn zero(&self, offset: usize, len: usize) -> ZxResult {
        self.each(offset, len, false, |run, at, _, n| run.trait_.zero(at, n))
    }

    fn len(&self) -> usize {
        self.size()
    }

    fn set_len(&self, _len: usize) -> ZxResult {
        Err(ZxError::NOT_SUPPORTED)
    }

    fn commit_page(&self, page_idx: usize, flags: MMUFlags) -> ZxResult<PhysAddr> {
        let run = self.used(page_idx / self.run_pages)?;
        run.trait_.commit_page(page_idx % self.run_pages, flags)
    }

    fn commit_pages_with(
        &self,
        f: &mut dyn FnMut(&mut dyn FnMut(usize, MMUFlags) -> ZxResult<PhysAddr>) -> ZxResult,
    ) -> ZxResult {
        f(&mut |page_idx, flags| self.commit_page(page_idx, flags))
    }

    fn commit(&self, offset: usize, len: usize) -> ZxResult {
        self.each(offset, len, true, |run, at, _, n| run.trait_.commit(at, n))
    }

    fn decommit(&self, offset: usize, len: usize) -> ZxResult {
        // Pinned huge pages: their frames are not given back one small page
        // at a time.
        self.check_range(offset, len)?;
        Err(ZxError::NOT_SUPPORTED)
    }

    fn create_child(&self, _offset: usize, _len: usize) -> ZxResult<Arc<dyn VMObjectTrait>> {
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

    fn fill_runs(&self) -> ZxResult {
        for (i, slot) in self.runs.iter().enumerate() {
            if slot.lock().is_some() {
                continue;
            }
            let made = self
                .source
                .as_ref()
                .and_then(|s| s.fill(i))
                .filter(|r| r.len() == self.run_pages * PAGE_SIZE)
                .ok_or(ZxError::NO_MEMORY)?;
            let mut slot = slot.lock();
            if slot.is_none() {
                *slot = Some(made);
            }
        }
        Ok(())
    }

    fn forget_unseen(&self, first: usize, end: usize) -> bool {
        if self.source.as_ref().is_none_or(|s| s.keeps_unseen()) {
            return false;
        }
        let shown: Vec<(usize, usize)> = self
            .mappings
            .lock()
            .iter()
            .filter_map(Weak::upgrade)
            .filter_map(|m| m.vmo_pages())
            .collect();
        for (a, b) in unseen_runs(first, end.min(self.size() / PAGE_SIZE), &shown) {
            self.forget_range(a, b - a);
        }
        true
    }

    fn forget_range(&self, page_idx: usize, count: usize) {
        // Whole runs only: the first that starts in the range, to the last
        // that ends in it.
        let first = page_idx.div_ceil(self.run_pages);
        let end = page_idx.saturating_add(count).min(self.size() / PAGE_SIZE) / self.run_pages;
        if first >= end {
            return;
        }
        // The runs go before the unmap, and are dropped after it, with no
        // lock held: a use in between finds no run and asks the source.
        let mappings: Vec<Arc<VmMapping>> = self
            .mappings
            .lock()
            .iter()
            .filter_map(Weak::upgrade)
            .collect();
        self.forget_begin.fetch_add(1, Ordering::AcqRel);
        let gone: Vec<_> = (first..end)
            .filter_map(|i| {
                // Under the run's lock, which `pin` holds while it pins and
                // counts: a run it found stays counted or is not pinned.
                let mut slot = self.runs[i].lock();
                if self.pinned[i].load(Ordering::Acquire) != 0 {
                    return None;
                }
                self.touched[i].store(false, Ordering::Relaxed);
                slot.take()
            })
            .collect();
        let (start, pages) = (first * self.run_pages, (end - first) * self.run_pages);
        for mapping in mappings {
            mapping.range_change_blocking(start, pages, RangeChangeOp::Unmap);
        }
        self.forget_end.fetch_add(1, Ordering::AcqRel);
        drop(gone);
    }

    fn decommit_seq(&self) -> (u64, u64) {
        // `end` first: a snapshot that sees `begin == end` saw no forget in
        // progress.
        let end = self.forget_end.load(Ordering::Acquire);
        (self.forget_begin.load(Ordering::Acquire), end)
    }

    fn complete_info(&self, info: &mut VmoInfo) {
        let present = (0..self.runs.len())
            .filter(|&i| self.present(i).is_some())
            .count();
        info.committed_bytes = (present * self.run_pages * PAGE_SIZE) as u64;
    }

    fn cache_policy(&self) -> CachePolicy {
        CachePolicy::Cached
    }

    fn set_cache_policy(&self, _policy: CachePolicy) -> ZxResult {
        Err(ZxError::NOT_SUPPORTED)
    }

    fn committed_pages_in_range(&self, start_idx: usize, end_idx: usize) -> usize {
        let end = end_idx.min(self.size() / PAGE_SIZE);
        (start_idx..end)
            .filter(|&p| p % self.run_pages == 0 || p == start_idx)
            .map(|p| {
                let run_end = ((p / self.run_pages) + 1) * self.run_pages;
                let n = run_end.min(end) - p;
                if self.present(p / self.run_pages).is_some() {
                    n
                } else {
                    0
                }
            })
            .sum()
    }

    fn pin(&self, offset: usize, len: usize) -> ZxResult {
        self.check_range(offset, len)?;
        let run_len = self.run_pages * PAGE_SIZE;
        let mut done = 0;
        while done < len {
            let at = offset + done;
            let (i, in_run) = (at / run_len, at % run_len);
            let n = (run_len - in_run).min(len - done);
            loop {
                let run = self.used(i)?;
                let slot = self.runs[i].lock();
                // A forget between the two takes: the run found is gone.
                if !slot.as_ref().is_some_and(|r| Arc::ptr_eq(r, &run)) {
                    continue;
                }
                run.trait_.pin(in_run, n)?;
                self.pinned[i].fetch_add(pages_in(in_run, n), Ordering::AcqRel);
                break;
            }
            done += n;
        }
        Ok(())
    }

    fn unpin(&self, offset: usize, len: usize) -> ZxResult {
        let run_len = self.run_pages * PAGE_SIZE;
        self.each(offset, len, false, |run, at, from, n| {
            run.trait_.unpin(at, n)?;
            let i = (offset + from) / run_len;
            let _ = self.pinned[i].try_update(Ordering::AcqRel, Ordering::Acquire, |p| {
                Some(p.saturating_sub(pages_in(at, n)))
            });
            Ok(())
        })
    }

    fn is_paged(&self) -> bool {
        true
    }

    fn committed_paddr(&self, page_idx: usize) -> Option<PhysAddr> {
        let run = self.present(page_idx / self.run_pages)?;
        run.trait_.committed_paddr(page_idx % self.run_pages)
    }

    fn frame_holders(&self, page_idx: usize) -> usize {
        self.present(page_idx / self.run_pages)
            .map(|run| run.trait_.frame_holders(page_idx % self.run_pages))
            .unwrap_or(0)
    }
}

#[cfg(test)]
#[path = "runs_tests.rs"]
mod tests;
