use alloc::vec::Vec;
use core::ops::Range;

use crate::addr::{align_down, align_up, subtract_range};
use crate::utils::init_once::InitOnce;
use crate::{PhysAddr, KCONFIG, PAGE_SIZE};

pub fn free_pmem_regions() -> Vec<Range<PhysAddr>> {
    extern "C" {
        fn end();
    }

    static FREE_PMEM_REGIONS: InitOnce<Vec<Range<PhysAddr>>> = InitOnce::new();
    FREE_PMEM_REGIONS.init_once(|| {
        let dtb = KCONFIG.dtb_paddr..KCONFIG.dtb_paddr + KCONFIG.dtb_size;
        let min_start =
            align_up(end as *const () as usize + PAGE_SIZE) - KCONFIG.phys_to_virt_offset;

        let mut regions: Vec<Range<PhysAddr>> = super::MEMORY_REGIONS
            .iter()
            .map(|r| align_up(r.start.max(min_start))..align_down(r.end))
            .filter(|r| r.start < r.end)
            .collect();
        regions = subtract_range(regions, &dtb);
        if let Some(initrd) = super::INITRD_REGION.as_ref() {
            regions = subtract_range(regions, initrd);
        }
        // What the firmware keeps for itself or shares with us (`/memreserve/`
        // and `/reserved-memory`): an SBI implementation above the kernel, a
        // co-processor's firmware, a boot framebuffer. These used to be handed
        // out as free frames -- and mapped into the kernel's direct map with
        // them, which for a PMP-protected region is a fault waiting for the
        // first access.
        for r in super::RESERVED_REGIONS.iter() {
            regions = subtract_range(regions, r);
        }
        regions
    });
    FREE_PMEM_REGIONS.clone()
}

/// Write one page of a frame back from every cache and drop it, before the
/// frame changes cache policy (`zx_vmo_set_cache_policy`) and the next
/// access goes to memory directly.
///
/// RISC-V has no base cache-maintenance instruction: `cbo.flush` is the
/// Zicbom extension, and whether the harts have it, and how many bytes one
/// instruction covers, comes from the device tree (`cpu::init_cbom`). Without
/// it this is the `fence` it always amounted to on a `virt` machine, whose
/// memory is coherent anyway. This used to be `unimplemented!()`, so the
/// first `set_cache_policy` on a VMO with pages (`VmoTestCase.Cache` is one)
/// was a kernel panic that took the whole guest with it.
pub fn frame_flush(target: PhysAddr) {
    let block = super::cpu::cbom_block_size();
    // The Allwinner D1's C906 has no Zicbom and its DMA does not snoop the
    // caches: its own instructions, by physical address, a 64-byte line at
    // a time (`dcache.cipa`, clean and invalidate), then `sync.is` for them
    // to be done. What the kernel's GMAC driver does for its rings
    // (`net::realtek::utils`), here for a process's DMA memory
    // (`zx_vmo_op_range`, the cache operations).
    #[cfg(feature = "allwinner-drivers")]
    if block == 0 {
        const LINE: usize = 64;
        for line in (target..target + PAGE_SIZE).step_by(LINE) {
            // SAFETY: `dcache.cipa a0` writes back and drops the line of
            // physical address `a0`, a frame the caller owns; the C906 has
            // the instruction, which no assembler knows.
            unsafe {
                core::arch::asm!(".long 0x02b5000b", in("a0") line, options(nostack, preserves_flags))
            };
        }
        // SAFETY: `sync.is` waits for the operations above; no operands.
        unsafe { core::arch::asm!(".long 0x01b0000b", options(nostack, preserves_flags)) };
        return;
    }
    if block != 0 {
        let base = crate::mem::phys_to_virt(target);
        crate::common::cache_maint::for_each_line(base, PAGE_SIZE, block, |addr| {
            // SAFETY: `cbo.flush` takes a virtual address inside a block to
            // flush; `addr` is in the direct map of `target`, a frame the
            // caller owns. The device tree said every hart has Zicbom.
            unsafe {
                core::arch::asm!(
                    ".option push",
                    ".option arch, +zicbom",
                    "cbo.flush 0({0})",
                    ".option pop",
                    in(reg) addr,
                    options(nostack, preserves_flags)
                );
            }
        });
    }
    // SAFETY: a full memory fence has no preconditions.
    unsafe { core::arch::asm!("fence rw, rw", options(nostack, preserves_flags)) };
}
