//! Turning the raw `GetMemoryMap` buffer into [`BootInfo::memory_map`]
//! without allocating once boot services are gone.
//!
//! The list is built AFTER `ExitBootServices`, when the UEFI allocator is
//! dead: a `Vec` that has to grow there reallocates through firmware that no
//! longer exists (`uefi-services` panics with "system table handle is not
//! available", or worse, calls into reclaimed boot-services code). So the
//! `Vec` is sized from the buffer the firmware writes into, while the
//! allocator still works, and filling it never grows it.
//!
//! [`BootInfo::memory_map`]: crate::BootInfo::memory_map

use alloc::vec::Vec;
use core::mem::size_of;

use crate::MemoryDescriptor;

/// The most descriptors `GetMemoryMap` can ever return into a buffer of
/// `storage_len` bytes.
///
/// UEFI's `DescriptorSize` is never smaller than `EFI_MEMORY_DESCRIPTOR`
/// (firmware may pad it, never shrink it), so dividing by the struct size is
/// an upper bound whatever the map grows to between the size query and
/// `ExitBootServices`: the firmware cannot write more than the buffer holds.
pub fn capacity_for(storage_len: usize) -> usize {
    storage_len / size_of::<MemoryDescriptor>()
}

/// Append the descriptors of a raw memory map to `out`, never past its
/// capacity, so this allocates nothing.
///
/// `map_size` and `desc_size` are what `GetMemoryMap` returned. Stops at the
/// first descriptor with `page_count == 0` (some firmware leaves zeroed tail
/// bytes), at the end of `buf`, and when `out` is full -- the last never
/// happens with `out` sized by [`capacity_for`]`(buf.len())`. Returns how
/// many descriptors were appended.
pub fn collect(
    buf: &'static [u8],
    map_size: usize,
    desc_size: usize,
    out: &mut Vec<&'static MemoryDescriptor>,
) -> usize {
    if desc_size < size_of::<MemoryDescriptor>() {
        return 0;
    }
    let map_size = map_size.min(buf.len());
    let mut added = 0;
    for i in 0..map_size / desc_size {
        if out.len() == out.capacity() {
            break;
        }
        let p = buf[i * desc_size..].as_ptr() as *const MemoryDescriptor;
        if !p.is_aligned() {
            break;
        }
        // SAFETY: in bounds (`(i + 1) * desc_size <= map_size <= buf.len()`),
        // aligned (checked above), and `buf` is `'static`. Every bit pattern
        // is a valid `MemoryDescriptor` field-wise except `ty`, a `u32`
        // newtype, which is fine too.
        let d = unsafe { &*p };
        if d.page_count == 0 {
            break;
        }
        out.push(d);
        added += 1;
    }
    added
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::boxed::Box;
    use alloc::vec;

    /// A leaked, 8-aligned buffer holding `n` descriptors of `desc_size` bytes,
    /// each with `page_count = i + 1` and `phys_start = i * 0x1000`.
    fn map(n: usize, desc_size: usize, extra: usize) -> &'static [u8] {
        let words = (n * desc_size + extra).div_ceil(8);
        let buf: &'static mut [u64] = Box::leak(vec![0u64; words].into_boxed_slice());
        let bytes =
            unsafe { core::slice::from_raw_parts_mut(buf.as_mut_ptr().cast::<u8>(), words * 8) };
        for i in 0..n {
            let d = MemoryDescriptor {
                phys_start: i as u64 * 0x1000,
                page_count: i as u64 + 1,
                ..Default::default()
            };
            unsafe {
                core::ptr::write(bytes[i * desc_size..].as_mut_ptr().cast(), d);
            }
        }
        bytes
    }

    #[test]
    fn more_than_256_descriptors_fit_without_growing() {
        // 48-byte descriptors are what OVMF and most PC firmware report.
        let buf = map(600, 48, 0);
        let mut out = Vec::with_capacity(capacity_for(buf.len()));
        let cap = out.capacity();
        let ptr = out.as_ptr();
        assert_eq!(collect(buf, 600 * 48, 48, &mut out), 600);
        assert_eq!(out.len(), 600);
        assert_eq!(out.capacity(), cap, "the Vec must not have grown");
        assert_eq!(out.as_ptr(), ptr, "the Vec must not have reallocated");
        assert_eq!(out[599].page_count, 600);
        assert_eq!(out[599].phys_start, 599 * 0x1000);
    }

    #[test]
    fn whole_buffer_of_struct_sized_descriptors_fits() {
        let ds = size_of::<MemoryDescriptor>();
        let buf = map(100, ds, 0);
        let mut out = Vec::with_capacity(capacity_for(buf.len()));
        let cap = out.capacity();
        assert_eq!(collect(buf, buf.len(), ds, &mut out), 100);
        assert_eq!(out.capacity(), cap);
    }

    #[test]
    fn never_pushes_past_capacity() {
        let buf = map(10, 48, 0);
        let mut out = Vec::with_capacity(4);
        let cap = out.capacity();
        let n = collect(buf, 10 * 48, 48, &mut out);
        assert_eq!(n, cap);
        assert_eq!(out.capacity(), cap);
    }

    #[test]
    fn stops_at_empty_tail_descriptor_and_at_buffer_end() {
        let buf = map(5, 48, 3 * 48);
        let mut out = Vec::with_capacity(capacity_for(buf.len()));
        // map_size claims 8 descriptors; the last 3 are zeroed.
        assert_eq!(collect(buf, 8 * 48, 48, &mut out), 5);
        // map_size larger than the buffer is clamped.
        let mut out = Vec::with_capacity(capacity_for(buf.len()));
        assert_eq!(collect(buf, 1 << 20, 48, &mut out), 5);
    }

    #[test]
    fn rejects_undersized_descriptors() {
        let buf = map(2, 48, 0);
        let mut out = Vec::with_capacity(8);
        assert_eq!(collect(buf, 96, 8, &mut out), 0);
        assert_eq!(collect(buf, 96, 0, &mut out), 0);
    }
}
