//! One object over several others laid end to end: page `i` is page
//! `i % run_pages` of run `i / run_pages`. Huge pages (`MAP_HUGETLB`, SysV
//! `SHM_HUGETLB`, hugetlbfs files) are each a physically contiguous object
//! of their own, held by a pool that sees one as free when nobody else holds
//! it; a mapping of several of them is one object over all of them, so it is
//! one mapping, `shmdt` finds it, and each run's holder count says who still
//! uses it.
//!
//! The runs' pages are committed and pinned for their lives. Nothing is ever
//! decommitted through here, and a copy-on-write child is refused: a fork
//! that does not share the object copies it.

use super::*;

pub struct VMObjectRuns {
    runs: Vec<Arc<VmObject>>,
    run_pages: usize,
}

impl VMObjectRuns {
    pub fn new(runs: Vec<Arc<VmObject>>, run_pages: usize) -> Arc<Self> {
        Arc::new(VMObjectRuns { runs, run_pages })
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

    /// Run `f` on each piece of `[offset, offset + len)`: the run, the
    /// offset in it, and where the piece starts in the range.
    fn each(
        &self,
        offset: usize,
        len: usize,
        mut f: impl FnMut(&Arc<VmObject>, usize, usize, usize) -> ZxResult,
    ) -> ZxResult {
        self.check_range(offset, len)?;
        let run_len = self.run_pages * PAGE_SIZE;
        let mut done = 0;
        while done < len {
            let at = offset + done;
            let run = &self.runs[at / run_len];
            let in_run = at % run_len;
            let n = (run_len - in_run).min(len - done);
            f(run, in_run, done, n)?;
            done += n;
        }
        Ok(())
    }

    fn page(&self, page_idx: usize) -> ZxResult<(&Arc<VmObject>, usize)> {
        let run = self
            .runs
            .get(page_idx / self.run_pages)
            .ok_or(ZxError::OUT_OF_RANGE)?;
        Ok((run, page_idx % self.run_pages))
    }
}

impl VMObjectTrait for VMObjectRuns {
    fn read(&self, offset: usize, buf: &mut [u8]) -> ZxResult {
        let len = buf.len();
        self.each(offset, len, |run, at, from, n| {
            run.trait_.read(at, &mut buf[from..from + n])
        })
    }

    fn write(&self, offset: usize, buf: &[u8]) -> ZxResult {
        self.each(offset, buf.len(), |run, at, from, n| {
            run.trait_.write(at, &buf[from..from + n])
        })
    }

    fn zero(&self, offset: usize, len: usize) -> ZxResult {
        self.each(offset, len, |run, at, _, n| run.trait_.zero(at, n))
    }

    fn len(&self) -> usize {
        self.size()
    }

    fn set_len(&self, _len: usize) -> ZxResult {
        Err(ZxError::NOT_SUPPORTED)
    }

    fn commit_page(&self, page_idx: usize, flags: MMUFlags) -> ZxResult<PhysAddr> {
        let (run, idx) = self.page(page_idx)?;
        run.trait_.commit_page(idx, flags)
    }

    fn commit_pages_with(
        &self,
        f: &mut dyn FnMut(&mut dyn FnMut(usize, MMUFlags) -> ZxResult<PhysAddr>) -> ZxResult,
    ) -> ZxResult {
        f(&mut |page_idx, flags| self.commit_page(page_idx, flags))
    }

    fn commit(&self, offset: usize, len: usize) -> ZxResult {
        self.each(offset, len, |run, at, _, n| run.trait_.commit(at, n))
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

    fn complete_info(&self, info: &mut VmoInfo) {
        info.committed_bytes = self.size() as u64;
    }

    fn cache_policy(&self) -> CachePolicy {
        CachePolicy::Cached
    }

    fn set_cache_policy(&self, _policy: CachePolicy) -> ZxResult {
        Err(ZxError::NOT_SUPPORTED)
    }

    fn committed_pages_in_range(&self, start_idx: usize, end_idx: usize) -> usize {
        end_idx
            .min(self.size() / PAGE_SIZE)
            .saturating_sub(start_idx)
    }

    fn pin(&self, offset: usize, len: usize) -> ZxResult {
        self.each(offset, len, |run, at, _, n| run.trait_.pin(at, n))
    }

    fn unpin(&self, offset: usize, len: usize) -> ZxResult {
        self.each(offset, len, |run, at, _, n| run.trait_.unpin(at, n))
    }

    fn is_paged(&self) -> bool {
        true
    }

    fn committed_paddr(&self, page_idx: usize) -> Option<PhysAddr> {
        let (run, idx) = self.page(page_idx).ok()?;
        run.trait_.committed_paddr(idx)
    }

    fn frame_holders(&self, page_idx: usize) -> usize {
        self.page(page_idx)
            .map(|(run, idx)| run.trait_.frame_holders(idx))
            .unwrap_or(0)
    }
}
