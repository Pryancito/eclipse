//! Physical memory for Kani: a few frames in statics.
//!
//! Under `libos` "physical" memory is a 4 GiB sparse file mapped into the
//! process, which CBMC cannot model, and the walker reaches a table through
//! a pointer rebuilt from an integer, which it cannot follow. Under
//! `cfg(kani)` the walker's `table_ptr` and `pmem_zero` come here instead,
//! and [`crate::mem::PhysFrame::new`] takes its frames from [`frame_alloc`].
//! Enough for two pages in different branches of a 4-level table: a proof
//! that needs more frames than [`FRAMES`] sees `frame_alloc` fail, exactly as
//! on a machine out of memory.

use crate::{PhysAddr, PAGE_SIZE};
use core::sync::atomic::{AtomicUsize, Ordering};

/// Frames there are.
pub(crate) const FRAMES: usize = 7;
/// Physical address of the first frame. Not zero, so a zero `paddr` is
/// never a frame here, as it is never one the real allocator hands out.
pub(crate) const BASE: PhysAddr = 0x10_0000;

// The frames, each its own static of `u64` words (the size of every entry
// the walker reads), so a write to one table is a write to one 512-entry
// object, not to all of them. A single arena of all four, or frames typed
// as `X86PTE`, made the solver's problem two to three times larger.
static mut F0: [u64; PAGE_SIZE / 8] = [0; PAGE_SIZE / 8];
static mut F1: [u64; PAGE_SIZE / 8] = [0; PAGE_SIZE / 8];
static mut F2: [u64; PAGE_SIZE / 8] = [0; PAGE_SIZE / 8];
static mut F3: [u64; PAGE_SIZE / 8] = [0; PAGE_SIZE / 8];
static mut F4: [u64; PAGE_SIZE / 8] = [0; PAGE_SIZE / 8];
static mut F5: [u64; PAGE_SIZE / 8] = [0; PAGE_SIZE / 8];
static mut F6: [u64; PAGE_SIZE / 8] = [0; PAGE_SIZE / 8];

/// Frames handed out so far. Not called `NEXT`: with Kani 0.68 a static of
/// that name here clashed with another symbol of the proof, and writing it
/// made every later heap allocation read as an invalid pointer.
static FRAMES_GIVEN: AtomicUsize = AtomicUsize::new(0);

/// The first byte of frame `paddr`, as a pointer the verifier
/// can follow (taken from its static, never rebuilt from an integer). Any
/// other address is a proof failure: the walker followed an address nobody
/// gave it.
pub(crate) fn frame_ptr(paddr: PhysAddr) -> *mut u8 {
    assert!(
        paddr >= BASE && paddr % PAGE_SIZE == 0 && (paddr - BASE) / PAGE_SIZE < FRAMES,
        "the walker reached a physical address outside its frames"
    );
    // Only the address is taken, never a reference to the `static mut`.
    match (paddr - BASE) / PAGE_SIZE {
        0 => core::ptr::addr_of_mut!(F0) as *mut u8,
        1 => core::ptr::addr_of_mut!(F1) as *mut u8,
        2 => core::ptr::addr_of_mut!(F2) as *mut u8,
        3 => core::ptr::addr_of_mut!(F3) as *mut u8,
        4 => core::ptr::addr_of_mut!(F4) as *mut u8,
        5 => core::ptr::addr_of_mut!(F5) as *mut u8,
        _ => core::ptr::addr_of_mut!(F6) as *mut u8,
    }
}

/// The next free frame, or `None` once it is used up.
/// [`crate::mem::PhysFrame::new`] calls this directly under Kani.
pub(crate) fn frame_alloc() -> Option<PhysAddr> {
    let i = FRAMES_GIVEN.fetch_add(1, Ordering::Relaxed);
    (i < FRAMES).then(|| BASE + i * PAGE_SIZE)
}

/// Zeroes whole frames, each in one store. Byte by byte, every one of the
/// 4096 stores would be a new version of the frame for the solver, and a
/// later read at an index the proof leaves free has to look through all of
/// them (it ran out of 12 GB).
pub(crate) fn zero(paddr: PhysAddr, len: usize) {
    assert!(len % PAGE_SIZE == 0, "only whole frames are zeroed here");
    for i in 0..len / PAGE_SIZE {
        let frame = frame_ptr(paddr + i * PAGE_SIZE) as *mut [u64; PAGE_SIZE / 8];
        // SAFETY: `frame_ptr` checked that this is one of the frames.
        unsafe { frame.write([0; PAGE_SIZE / 8]) };
    }
}
