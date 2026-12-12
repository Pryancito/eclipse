//! The `libos` backend of [`crate::uaccess`]: guest memory is host memory.
//!
//! Reads go through the host ([`crate::user::try_read_u32`]): a page the host
//! no longer has reads as zero, the contents a decommitted guest page
//! promises (see that function for the test that needs it). The atomics are
//! plain host atomics, as the futex used before. `NOFAULT` only selects which
//! injected-fault counter ([`crate::uaccess::testing`]) is consumed.

use crate::uaccess::{atomic_at, testing, FAULT_WORD};
use core::sync::atomic::Ordering;

#[inline(always)]
fn injected<const NOFAULT: u8>() -> bool {
    testing::take(NOFAULT == 1)
}

pub(crate) unsafe fn read_u32<const NOFAULT: u8>(addr: usize) -> u64 {
    if injected::<NOFAULT>() {
        return FAULT_WORD;
    }
    crate::user::try_read_u32(addr).unwrap_or(0) as u64
}

pub(crate) unsafe fn write_u32<const NOFAULT: u8>(addr: usize, val: u32) -> u64 {
    if injected::<NOFAULT>() {
        return FAULT_WORD;
    }
    atomic_at(addr).store(val, Ordering::SeqCst);
    0
}

pub(crate) unsafe fn cmpxchg_u32<const NOFAULT: u8>(addr: usize, old: u32, new: u32) -> u64 {
    if injected::<NOFAULT>() {
        return FAULT_WORD;
    }
    match atomic_at(addr).compare_exchange(old, new, Ordering::SeqCst, Ordering::SeqCst) {
        Ok(v) | Err(v) => v as u64,
    }
}

pub(crate) unsafe fn fetch_add_u32<const NOFAULT: u8>(addr: usize, val: u32) -> u64 {
    if injected::<NOFAULT>() {
        return FAULT_WORD;
    }
    atomic_at(addr).fetch_add(val, Ordering::SeqCst) as u64
}

/// Returns the number of bytes NOT copied.
pub(crate) unsafe fn copy_bytes(dst: usize, src: usize, len: usize) -> usize {
    if injected::<0>() {
        return len;
    }
    // SAFETY: the caller hands in two host ranges of `len` bytes.
    unsafe { core::ptr::copy(src as *const u8, dst as *mut u8, len) };
    0
}
