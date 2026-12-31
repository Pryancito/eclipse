//! Flat copy-on-write `fork`, Linux's: a frame both sides of a fork read is
//! shared, counted, and copied by the first side that writes it.
//!
//! The eager fork copies every committed page: half of a fork's time, and a
//! fork asks for as many frames as the parent holds. The hidden-node tree
//! (`FORKCOW=1`) shares them, but it moves frames between nodes as it
//! collapses, and a fork child got a page from thousands of writes before
//! (`tools/fork-hammer`, see `COW_FORK`). Here there is no tree: a page is
//! [`PageFrame::Cow`], an `Arc` of the frame held by every object that shares
//! it, and the frame goes back to the allocator with the last of them.
//!
//! The rules that keep one side from writing into the other's page:
//!
//! * A shared frame is never mapped writable. A fork drops `WRITE` from every
//!   mapping of the parent before it shares a frame, under the same sequence
//!   that stops a racing write fault from installing a writable entry
//!   (`cow_fault_seq`, as `create_child` does); `map_committed` maps a
//!   shared frame without `WRITE`, and `mprotect` never raises `WRITE` on a
//!   frame [`committed_paddr`](super::VMObjectTrait::committed_paddr) does
//!   not answer for.
//! * Every write through the object (`commit_page` with `WRITE`: a write
//!   fault, `write`, `zero`, a write `pin`) makes the frame its own first
//!   ([`PageFrame::unshare`]): a copy while another object holds it, the
//!   frame itself once nobody else does.
//! * A count only goes up in a fork, under the lock of an object that holds
//!   the frame. So a count of one read under this object's lock stays one:
//!   nobody else holds the frame to share it again.
//!
//! libos has no page-fault path, so nothing there could copy a page on its
//! first write: the switch is never on in a libos build.

use super::*;

/// The frame of one page of a [`VMObjectPaged`].
pub(super) enum PageFrame {
    /// The object's own.
    Own(PhysFrame),
    /// Shared with the objects a flat copy-on-write fork made of it (or it
    /// of them); see the module.
    Cow(SharedFrame),
}

impl PageFrame {
    pub(super) fn paddr(&self) -> PhysAddr {
        match self {
            PageFrame::Own(frame) => frame.paddr(),
            PageFrame::Cow(frame) => frame.paddr(),
        }
    }

    /// Whether another object holds this frame too, so that a write must
    /// copy it. A frame left shared by nobody else is this object's alone.
    /// How many objects hold this frame: 1 for one of its own.
    pub(super) fn holders(&self) -> usize {
        match self {
            PageFrame::Own(_) => 1,
            PageFrame::Cow(frame) => frame.count(),
        }
    }

    pub(super) fn is_shared(&self) -> bool {
        matches!(self, PageFrame::Cow(frame) if frame.count() > 1)
    }

    /// Make the frame this object's own: a copy while another object holds
    /// it, the frame itself once none does. `NO_MEMORY` when there is no
    /// frame for the copy, with nothing changed.
    ///
    /// `Some(old)` when the page is now a different frame: every entry of
    /// this object's mappings still points at the old one, the other side's,
    /// and has to go (a write through `write` or `/proc/pid/mem` reaches the
    /// page with no fault to replace them). `old` is this object's share of
    /// that frame, and the caller keeps it until those entries are gone: let
    /// go of here, the other side could free the frame (an `munmap`, an
    /// exit) or write into it in place (its count is one) while a thread of
    /// this side, on another cpu, still reads it through an entry not yet
    /// torn down. Linux flushes the old entry before it drops the page for
    /// the same reason (`wp_page_copy`).
    pub(super) fn unshare(&mut self) -> ZxResult<Option<PageFrame>> {
        let PageFrame::Cow(shared) = self else {
            return Ok(None);
        };
        if shared.count() > 1 {
            // The other side may let go of its share meanwhile; the copy is
            // then one more than needed, never one too few.
            let copy = PhysFrame::new_user().ok_or(ZxError::NO_MEMORY)?;
            kernel_hal::mem::pmem_copy(copy.paddr(), shared.paddr(), PAGE_SIZE);
            return Ok(Some(core::mem::replace(self, PageFrame::Own(copy))));
        }
        let PageFrame::Cow(shared) = core::mem::replace(self, PageFrame::Own(placeholder())) else {
            unreachable!();
        };
        // A count of one cannot grow (see the module): this share is the
        // last one, and the frame stays mapped where it was.
        match shared.into_inner() {
            Ok(frame) => *self = PageFrame::Own(frame),
            Err(_) => unreachable!("a frame shared by nobody else gained a sharer"),
        }
        Ok(None)
    }

    /// The frame as one more object's share of it: this object's own frame
    /// becomes shared first. `NO_MEMORY` when the count could not be
    /// allocated, with nothing changed.
    fn share(&mut self) -> ZxResult<PageFrame> {
        if let PageFrame::Own(_) = self {
            let PageFrame::Own(frame) = core::mem::replace(self, PageFrame::Own(placeholder()))
            else {
                unreachable!();
            };
            *self = match frame.try_share() {
                Ok(shared) => PageFrame::Cow(shared),
                Err(frame) => {
                    *self = PageFrame::Own(frame);
                    return Err(ZxError::NO_MEMORY);
                }
            };
        }
        match self {
            PageFrame::Cow(shared) => shared
                .try_clone()
                .map(PageFrame::Cow)
                .ok_or(ZxError::NO_MEMORY),
            PageFrame::Own(_) => unreachable!(),
        }
    }
}

/// A frame that is no frame, for the instant a [`PageFrame`] is taken apart:
/// not the allocator's, so dropping it frees nothing.
#[allow(unsafe_code)]
fn placeholder() -> PhysFrame {
    // SAFETY: an unallocated `PhysFrame` is never freed or written through.
    unsafe { PhysFrame::from_paddr(0) }
}

impl VMObjectPagedInner {
    /// What a flat copy-on-write fork takes: what `fork_copy` takes.
    fn may_fork_share(&self) -> ZxResult {
        if !matches!(self.type_, VMOType::Origin)
            || self.parent.is_some()
            || self.contiguous
            || self.pin_count != 0
            || self.cache_policy != CachePolicy::Cached
        {
            return Err(ZxError::NOT_SUPPORTED);
        }
        Ok(())
    }

    /// A child sharing every committed frame of this object.
    fn share_frames(&mut self) -> ZxResult<Arc<VMObjectPaged>> {
        let mut frames = PageMap::new();
        for (idx, state) in self.frames.iter_mut() {
            frames.insert(idx, PageState::with(state.frame.share()?));
        }
        self.shares_frames = true;
        let child = VMObjectPaged::wrap(
            VMObjectPagedInner {
                owner: new_owner_id(),
                type_: VMOType::Origin,
                parent: None,
                parent_offset: 0,
                parent_limit: 0,
                size: self.size,
                frames,
                mappings: Vec::new(),
                cache_policy: CachePolicy::Cached,
                contiguous: false,
                self_ref: Default::default(),
                pin_count: 0,
                // Untouched pages go on resolving as they did in the parent,
                // as in `fork_copy`.
                source: self.source.clone(),
                cache: self.cache.clone(),
                shares_frames: true,
                swapped: PageMap::new(),
            },
            None,
        );
        // Past zero, as its parent's: its write faults look for frames
        // nobody else holds any more (`VmMapping::reuse_fault`).
        child.cow_fault_seq.store(2, Ordering::Release);
        Ok(child)
    }
}

impl VMObjectPaged {
    /// `fork` of this object, sharing its committed frames (see the module).
    /// `NOT_SUPPORTED` for what `fork_copy` refuses too.
    pub(super) fn fork_share(&self) -> ZxResult<Arc<Self>> {
        let (mappings, size, guard) = loop {
            let inner = self.get_inner();
            inner.may_fork_share()?;
            if let Some(guard) = CowFaultSeqGuard::try_begin(&self.cow_fault_seq) {
                let (mappings, _) = inner.collect_live_mappings();
                break (mappings, inner.size, guard);
            }
            drop(inner);
            core::hint::spin_loop();
        };
        // No mapping of this object may still write into a frame once it is
        // shared. A write fault racing this window sees the odd sequence and
        // goes again; afterwards the frame is shared and it copies.
        for map in mappings {
            map.range_change_blocking(0, pages(size), RangeChangeOp::RemoveWrite);
        }
        let mut inner = self.get_inner_mut();
        // Again: the lock was let go of (a `pin` may have come in).
        inner.may_fork_share()?;
        let child = inner.share_frames()?;
        // Pages out in swap stay there: the child gets the same entries.
        if !inner.swapped.is_empty() {
            let mut child_inner = child.get_inner_mut();
            for (idx, entry) in inner.swapped.iter() {
                child_inner.swapped.insert(idx, entry.dup());
            }
        }
        drop(inner);
        drop(guard);
        Ok(child)
    }
}

#[cfg(test)]
#[path = "flat_cow_tests.rs"]
mod tests;
