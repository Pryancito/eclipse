//! Pages of a plain anonymous object out in the swap store and back
//! ([`crate::vm::swap`]).
//!
//! A page goes out only from an object no other one reads through: a root
//! of its own (no zircon clone tree, no flat copy-on-write fork sharing its
//! frames), with no file behind it, cached, not contiguous, its frame not
//! pinned. Such a page is in `frames` or in `swapped`, never in both, and
//! every operation that would hand the frames to another object (a fork, a
//! clone) brings them all back first. A touch brings one back:
//! `commit_page_internal` asks `swapped` before anything else.
//!
//! Going out is a decommit that keeps the bytes: writes are stopped first
//! (the copy-on-write fault sequence, and `WRITE` out of every page-table
//! entry of the range, as `fork_copy` does), the bytes go to the store
//! under the family lock, the frame leaves `frames` inside the decommit
//! window, and it goes back to the allocator only once no entry maps it.
//! A fault between the two finds the page out and brings it back, and its
//! entry is then refused by the decommit window and retried.

use super::*;

/// Pages moved out per turn of the family lock, which keeps interrupts off:
/// a compressing store takes some microseconds a page.
const SWAP_BATCH: usize = 16;

impl PageState {
    /// Whether this page may leave its frame: one of its own, unpinned.
    fn swappable(&self) -> bool {
        matches!(self.frame, PageFrame::Own(_)) && self.pin_count == 0
    }
}

impl VMObjectPagedInner {
    /// Whether this object's pages may go out (see the module).
    fn may_swap(&self) -> bool {
        matches!(self.type_, VMOType::Origin)
            && self.parent.is_none()
            && self.source.is_none()
            && self.cache.is_none()
            && !self.contiguous
            && !self.shares_frames
            && self.cache_policy == CachePolicy::Cached
    }

    /// Page `page_idx` back from swap if it is out there: its new frame.
    /// `blank` for a page about to be zeroed whole, whose bytes are not
    /// wanted: the slot just goes.
    ///
    /// A load that may wait for a disk is not made here, under the family
    /// lock: the page is written down in `range_changes` and the commit gives
    /// up with `SHOULD_WAIT`, its caller reads it with no lock held, and the
    /// next run finds the frame in hand (`FillNeed::Swap`).
    pub(super) fn swap_in_page(
        &mut self,
        page_idx: usize,
        blank: bool,
        range_changes: &mut Deferred,
    ) -> ZxResult<Option<PhysAddr>> {
        let Some(entry) = self.swapped.get(&page_idx) else {
            return Ok(None);
        };
        if !blank && entry.may_block() {
            let Some(frame) = range_changes.take_staged_swap(&self.self_ref, page_idx, entry)
            else {
                return Err(range_changes.need_swap(self, page_idx));
            };
            self.swapped.remove(&page_idx);
            let paddr = frame.paddr();
            self.frames.insert(page_idx, PageState::new(frame));
            return Ok(Some(paddr));
        }
        let frame = if blank {
            PhysFrame::new_user_zero()
        } else {
            PhysFrame::new_user()
        };
        let frame = frame.ok_or(ZxError::NO_MEMORY)?;
        // `may_block` said no, but a store on a disk can have written the
        // page out and let its copy in memory go since: then it is read
        // as above, with no lock held, and never here.
        if !blank {
            match entry.load_now(frame.paddr()) {
                Some(r) => r?,
                None => return Err(range_changes.need_swap(self, page_idx)),
            }
        }
        self.swapped.remove(&page_idx);
        let paddr = frame.paddr();
        self.frames.insert(page_idx, PageState::new(frame));
        Ok(Some(paddr))
    }

    /// Every page out in swap back in its frame: before the frames are
    /// shared, copied or moved into a tree.
    ///
    /// Under the family lock, so only from a store in memory: a page whose
    /// load may wait for a disk is `SHOULD_WAIT`, for the caller to bring
    /// back first with no lock held (`VMObjectTrait::swap_in_all`) and try
    /// again.
    pub(super) fn swap_in_all(&mut self) -> ZxResult {
        let mut range_changes = Deferred::new();
        loop {
            let Some((page_idx, entry)) = self.swapped.iter().next() else {
                return Ok(());
            };
            if entry.may_block() {
                return Err(ZxError::SHOULD_WAIT);
            }
            self.swap_in_page(page_idx, false, &mut range_changes)?;
        }
    }

    /// The pages of `range` out in swap are not wanted any more (a
    /// decommit): their slots go, unread.
    pub(super) fn drop_swapped(&mut self, range: Range<usize>) {
        if self.swapped.is_empty() || range.is_empty() {
            return;
        }
        loop {
            let Some(page_idx) = self.swapped.range(range.clone()).next().map(|(i, _)| i) else {
                return;
            };
            self.swapped.remove(&page_idx);
        }
    }

    /// Whether every live mapping of this object is one of `known`.
    fn mappings_are(&self, known: &[Arc<VmMapping>]) -> bool {
        self.mappings.iter().all(|m| {
            m.strong_count() == 0
                || known
                    .iter()
                    .any(|k| core::ptr::eq(m.as_ptr(), Arc::as_ptr(k)))
        })
    }

    /// Page counts of this object: out in swap.
    pub(super) fn swapped_len(&self) -> usize {
        self.swapped.len()
    }
}

impl VMObjectPaged {
    /// [`VMObjectTrait::swap_out`].
    pub(super) fn swap_out_range(&self, first: usize, end: usize) -> ZxResult<usize> {
        let Some(store) = crate::vm::swap::store() else {
            return Ok(0);
        };
        let may =
            |inner: &VMObjectPagedInner| inner.may_swap() && !self.shared.load(Ordering::Relaxed);
        let (mappings, end, _writers_stopped) = loop {
            let inner = self.get_inner();
            let end = end.min(inner.size / PAGE_SIZE);
            if !may(&inner)
                || first >= end
                || !inner.frames.range(first..end).any(|(_, s)| s.swappable())
            {
                return Ok(0);
            }
            if let Some(guard) = CowFaultSeqGuard::try_begin(&self.cow_fault_seq) {
                break (inner.collect_live_mappings().0, end, guard);
            }
            drop(inner);
            core::hint::spin_loop();
        };
        // No store may change a page while its bytes are copied out: a write
        // fault racing this sees the odd sequence and goes again.
        for map in mappings.iter() {
            map.range_change_blocking(first, end - first, RangeChangeOp::RemoveWrite);
        }
        #[cfg(test)]
        after_writers_stopped();
        let decommit = DecommitGuard::begin(self);
        let mut graveyard = Graveyard::new();
        let mut gone = 0;
        let mut out: Option<(usize, usize)> = None;
        let mut next = first;
        'turns: loop {
            let mut inner = self.get_inner_mut();
            if !may(&inner) {
                break;
            }
            // A mapping made since the writers were stopped (an `mremap`
            // that moves this memory, a KVM slot over it) may have its
            // entries onto the frames, writable: its own `map_committed`
            // ran under this lock, and neither the `WRITE` taken away above
            // nor the unmap below reaches it. What went out before it came
            // was never in its reach; nothing more goes.
            if !inner.mappings_are(&mappings) {
                break;
            }
            for _ in 0..SWAP_BATCH {
                let Some(page_idx) = inner
                    .frames
                    .range(next..end)
                    .find(|(_, s)| s.swappable())
                    .map(|(i, _)| i)
                else {
                    break 'turns;
                };
                let paddr = inner.frames.get(&page_idx).unwrap().frame.paddr();
                let Some(entry) = SwapEntry::store(&store, paddr) else {
                    // The store is full.
                    break 'turns;
                };
                graveyard.extend(inner.frames.remove(&page_idx).map(PageState::take));
                inner.swapped.insert(page_idx, entry);
                gone += 1;
                next = page_idx + 1;
                out = Some(match out {
                    None => (page_idx, page_idx + 1),
                    Some((lo, _)) => (lo, page_idx + 1),
                });
            }
        }
        // No entry may go on pointing at the frames, and they go back to the
        // allocator only once none does.
        if let Some((lo, hi)) = out {
            self.unmap_released(mappings, lo, hi - lo);
        }
        drop(graveyard);
        drop(decommit);
        Ok(gone)
    }
}

/// What a test runs once the writers of a swap-out are stopped, before any
/// page goes.
#[cfg(test)]
pub(super) static AFTER_WRITERS_STOPPED: lock::Mutex<Option<alloc::boxed::Box<dyn Fn() + Send>>> =
    lock::Mutex::new(None);

#[cfg(test)]
fn after_writers_stopped() {
    let hook = AFTER_WRITERS_STOPPED.lock().take();
    if let Some(hook) = hook {
        hook();
    }
}

/// Pages a sweep asks the mappings about per turn of the family lock.
const SWEEP_BATCH: usize = 64;

impl VMObjectPaged {
    /// [`VMObjectTrait::swap_out_idle`]: one sweep at most, from the hand
    /// round to it again, stopping once `want` pages went.
    pub(super) fn swap_out_idle_pages(&self, want: usize) -> ZxResult<(usize, usize)> {
        if want == 0 || crate::vm::swap::store().is_none() {
            return Ok((0, 0));
        }
        let (pages, mappings) = {
            let inner = self.get_inner();
            if !inner.may_swap() || self.shared.load(Ordering::Relaxed) {
                return Ok((0, 0));
            }
            (inner.size / PAGE_SIZE, inner.collect_live_mappings().0)
        };
        if pages == 0 {
            return Ok((0, 0));
        }
        let start = self.swap_hand.load(Ordering::Relaxed) % pages;
        let (mut gone, mut looked) = (0, 0);
        // The run of idle pages not yet moved, `[lo, hi)`.
        let mut run: Option<(usize, usize)> = None;
        let mut at = start;
        let mut wrapped = false;
        'sweep: while gone < want {
            let stop = if wrapped { start } else { pages };
            let mut batch = [0usize; SWEEP_BATCH];
            let mut n = 0;
            {
                let inner = self.get_inner();
                for (idx, state) in inner.frames.range(at..stop) {
                    if n == SWEEP_BATCH {
                        break;
                    }
                    if state.swappable() {
                        batch[n] = idx;
                        n += 1;
                    }
                }
            }
            if n == 0 {
                if wrapped || start == 0 {
                    at = stop;
                    break;
                }
                wrapped = true;
                at = 0;
                continue;
            }
            for &idx in &batch[..n] {
                looked += 1;
                // Asked of every mapping: each forgets the access, so the
                // next sweep sees only what came after this one.
                let mut touched = false;
                for map in mappings.iter() {
                    touched |= map.take_accessed(idx) == Some(true);
                }
                if touched {
                    if let Some((lo, hi)) = run.take() {
                        gone += self.run_out(lo, hi)?;
                    }
                } else {
                    run = Some(run.map_or((idx, idx + 1), |(lo, _)| (lo, idx + 1)));
                    // What went counts, not what was meant to: another
                    // sweep of this object (the reclaim worker's, beside a
                    // fault's) may have taken these pages since the batch
                    // was read. Counted as gone, they ended the sweep with
                    // nothing moved, and the fault that asked went to the
                    // OOM killer with the swap nearly empty.
                    if let Some((lo, hi)) = run.filter(|(lo, hi)| hi - lo + gone >= want) {
                        run = None;
                        gone += self.run_out(lo, hi)?;
                        if gone >= want {
                            at = idx + 1;
                            break 'sweep;
                        }
                    }
                }
            }
            at = batch[n - 1] + 1;
        }
        if let Some((lo, hi)) = run {
            gone += self.run_out(lo, hi)?;
        }
        self.swap_hand.store(at, Ordering::Relaxed);
        Ok((gone, looked))
    }

    /// A run of idle pages a sweep found, out: how many went.
    fn run_out(&self, lo: usize, hi: usize) -> ZxResult<usize> {
        #[cfg(test)]
        before_run_out();
        self.swap_out_range(lo, hi)
    }
}

/// What a test runs before a sweep moves a run it found out.
#[cfg(test)]
pub(super) static BEFORE_RUN_OUT: lock::Mutex<Option<alloc::boxed::Box<dyn Fn() + Send>>> =
    lock::Mutex::new(None);

#[cfg(test)]
fn before_run_out() {
    let hook = BEFORE_RUN_OUT.lock().take();
    if let Some(hook) = hook {
        hook();
    }
}

#[cfg(test)]
#[path = "swap_tests.rs"]
mod tests;
