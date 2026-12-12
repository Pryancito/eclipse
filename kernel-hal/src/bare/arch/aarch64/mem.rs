use crate::imp::config::*;
use crate::PhysAddr;
use alloc::vec::Vec;
use core::ops::Range;

extern "C" {
    fn ekernel();
}

pub fn free_pmem_regions() -> Vec<Range<PhysAddr>> {
    let mut regions = Vec::new();
    let start = ekernel as *const () as usize & PHYS_ADDR_MASK;
    regions.push(start as PhysAddr..PHYS_MEMORY_END as PhysAddr);
    regions
}

/// Write the frame back from the data caches to memory and drop it from them
/// (`DC CIVAC`, to the point of coherency), one cache line at a time.
///
/// This was `unimplemented!()`, and two syscalls reach it with frames a
/// program committed itself: `zx_vmo_op_range` with a cache op, and
/// `zx_vmo_set_cache_policy` leaving `Cached` on a VMO with pages. Either one
/// was a kernel panic on aarch64, on demand, from any process. The line size
/// is the smallest data-cache line in the system (`CTR_EL0.DminLine`), which
/// is the stride the architecture guarantees covers every line.
pub fn frame_flush(target: PhysAddr) {
    let ctr: u64;
    // SAFETY: reading CTR_EL0 is side-effect free and allowed at EL1.
    unsafe { core::arch::asm!("mrs {0}, ctr_el0", out(reg) ctr, options(nomem, nostack)) };
    let line = crate::common::cache_maint::dcache_line_size(ctr);
    let base = crate::mem::phys_to_virt(target);
    crate::common::cache_maint::for_each_line(base, crate::PAGE_SIZE, line, |addr| {
        // SAFETY: `addr` is inside the physmap's mapping of the frame; a
        // clean-and-invalidate by VA changes no memory contents.
        unsafe {
            core::arch::asm!("dc civac, {0}", in(reg) addr, options(nostack, preserves_flags))
        };
    });
    // SAFETY: a barrier; it completes the maintenance above before return.
    unsafe { core::arch::asm!("dsb sy", options(nostack, preserves_flags)) };
}
