//! VMOs on contiguous physical pages: DMA memory for the drivers in a
//! process (`zx_vmo_create_contiguous`) and the kernel's own.

use super::*;

impl VMObjectPaged {
    /// Create a new VMO backing on contiguous pages.
    ///
    /// `align_log2` is an ABSOLUTE log2 alignment, so its floor is
    /// `PAGE_SIZE_LOG2` and 0 does not mean "no alignment": the frame
    /// allocator counts in pages, so what it is given is
    /// `align_log2 - PAGE_SIZE_LOG2`, and anything smaller made that
    /// subtraction underflow -- a panic in a debug kernel and, in release, a
    /// colossal alignment handed to `PhysFrame::new_contiguous`. The only
    /// guard for it lived in `sys_vmo_create_contiguous`, two crates away,
    /// where the contract is not written down either.
    ///
    /// With a `limit`, every page ends at or below it: DMA memory for a
    /// device that drives fewer address bits than the machine has.
    pub fn new_contiguous_below(
        pages: usize,
        align_log2: usize,
        limit: Option<usize>,
    ) -> ZxResult<Arc<Self>> {
        if align_log2 < PAGE_SIZE_LOG2 {
            return Err(ZxError::INVALID_ARGS);
        }
        let vmo = Self::new(pages);
        let mut frames =
            PhysFrame::new_contiguous_within(pages, align_log2 - PAGE_SIZE_LOG2, limit);
        if frames.is_empty() {
            return Err(ZxError::NO_MEMORY);
        }
        {
            let mut inner = vmo.get_inner_mut();
            inner.contiguous = true;
            for (i, f) in frames.drain(0..).enumerate() {
                kernel_hal::mem::pmem_zero(f.paddr(), PAGE_SIZE);
                let mut state = PageState::new(f);
                state.pin_count += 1;
                inner.frames.insert(i, state);
            }
        }
        Ok(vmo)
    }
}
