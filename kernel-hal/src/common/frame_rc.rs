//! A count of holders kept beside each physical frame instead of in the
//! heap, as Redox keeps it in its `PageInfo` array: a copy-on-write `fork`
//! shares a page with one atomic add, where an `Arc` asked the heap for a
//! block per page (and gave it back per page at the end).
//!
//! The counts live in one table per GiB of physical address space, made the
//! first time a frame of that GiB is shared and kept for good: 1 MiB per GiB
//! (0.1 % of the RAM that a fork ever shares), nothing for the rest.

use core::sync::atomic::{fence, AtomicPtr, AtomicU32, Ordering};

use super::PhysFrame;
use crate::{PhysAddr, PAGE_SIZE};

/// Frames counted per table: one GiB of 4 KiB frames.
const LEAF_FRAMES: usize = (1 << 30) / PAGE_SIZE;
/// Tables: 4 TiB of physical address space.
const LEAVES: usize = 4096;

type Leaf = [AtomicU32; LEAF_FRAMES];

static TABLE: [AtomicPtr<Leaf>; LEAVES] = [const { AtomicPtr::new(core::ptr::null_mut()) }; LEAVES];

/// The count of the frame at `paddr`, its table made if `make`.
fn slot(paddr: PhysAddr, make: bool) -> Option<&'static AtomicU32> {
    let frame = paddr / PAGE_SIZE;
    let (leaf, idx) = (frame / LEAF_FRAMES, frame % LEAF_FRAMES);
    let cell = TABLE.get(leaf)?;
    let mut ptr = cell.load(Ordering::Acquire);
    if ptr.is_null() {
        if !make {
            return None;
        }
        let layout = core::alloc::Layout::new::<Leaf>();
        // SAFETY: a non-zero size; all-zero bytes are valid `AtomicU32`s.
        let fresh = unsafe { alloc::alloc::alloc_zeroed(layout) } as *mut Leaf;
        if fresh.is_null() {
            return None;
        }
        match cell.compare_exchange(
            core::ptr::null_mut(),
            fresh,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => ptr = fresh,
            Err(other) => {
                // SAFETY: ours, never published.
                unsafe { alloc::alloc::dealloc(fresh as *mut u8, layout) };
                ptr = other;
            }
        }
    }
    // SAFETY: a published table is never freed.
    Some(unsafe { &(*ptr)[idx] })
}

/// One holder's share of a frame (see the module): the frame goes back to
/// the allocator with the last share.
#[derive(Debug)]
pub struct SharedFrame {
    paddr: PhysAddr,
}

impl SharedFrame {
    /// The frame's physical address.
    pub fn paddr(&self) -> PhysAddr {
        self.paddr
    }

    /// How many shares there are, this one included.
    pub fn count(&self) -> usize {
        slot(self.paddr, false).map_or(0, |c| c.load(Ordering::Acquire) as usize)
    }

    /// One more share. `None` past `u32::MAX` holders.
    pub fn try_clone(&self) -> Option<Self> {
        let c = slot(self.paddr, false).expect("a shared frame has a count");
        let old = c.fetch_add(1, Ordering::Relaxed);
        if old == u32::MAX {
            c.fetch_sub(1, Ordering::Relaxed);
            return None;
        }
        Some(Self { paddr: self.paddr })
    }

    /// The frame itself when this is its last share, the share back if not.
    pub fn into_inner(self) -> Result<PhysFrame, Self> {
        let c = slot(self.paddr, false).expect("a shared frame has a count");
        if c.compare_exchange(1, 0, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return Err(self);
        }
        let paddr = self.paddr;
        core::mem::forget(self);
        Ok(PhysFrame {
            paddr,
            allocated: true,
            contiguous: false,
        })
    }
}

impl Drop for SharedFrame {
    fn drop(&mut self) {
        let c = slot(self.paddr, false).expect("a shared frame has a count");
        if c.fetch_sub(1, Ordering::Release) != 1 {
            return;
        }
        fence(Ordering::Acquire);
        drop(PhysFrame {
            paddr: self.paddr,
            allocated: true,
            contiguous: false,
        });
    }
}

impl PhysFrame {
    /// This frame as the first share of it, counted beside the frame (see
    /// the module). `Err` gives the frame back when it cannot be counted:
    /// a contiguous (DMA) or borrowed frame, or no room for the table.
    pub fn try_share(self) -> Result<SharedFrame, Self> {
        if !self.allocated || self.contiguous {
            return Err(self);
        }
        let Some(c) = slot(self.paddr, true) else {
            return Err(self);
        };
        debug_assert_eq!(c.load(Ordering::Relaxed), 0, "a frame shared twice");
        c.store(1, Ordering::Release);
        let paddr = self.paddr;
        core::mem::forget(self);
        Ok(SharedFrame { paddr })
    }
}

/// How many [`SharedFrame`]s hold the frame at `paddr`: 0 for a frame no
/// copy-on-write fork ever shared (or shared and let go of since).
pub fn shared_frame_count(paddr: PhysAddr) -> usize {
    slot(paddr, false).map_or(0, |c| c.load(Ordering::Acquire) as usize)
}
