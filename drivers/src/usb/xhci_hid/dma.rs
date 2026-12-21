//! La memoria que el controlador lee y escribe por DMA: de dónde sale, hasta
//! dónde puede llegar, y el búfer que la envuelve.
//!
//! Sale de `xhci_hid.rs` como `mmio.rs`: aquí no hay anillos, ni slots, ni
//! dispositivos, solo páginas y la línea por encima de la cual el controlador
//! no sabe escribir.

use super::*;

pub(super) unsafe fn dma_alloc_pages(pages: usize) -> DeviceResult<(usize, usize)> {
    let p = crate::bus::drivers_dma_alloc(pages);
    if p == 0 {
        return Err(DeviceError::DmaError);
    }
    Ok((phys_to_virt(p), p))
}

/// The highest address a controller with HCCPARAMS1.AC64 clear reaches,
/// inclusive: it drives 32 address bits and no more (xHCI 1.2 §5.3.3).
pub(super) const XHCI_DMA32_LIMIT: u64 = 0xffff_ffff;

/// ASMedia's ASM1042A, ASM1142, ASM2142 and ASM3142 (vendor 0x1b21):
/// HCCPARAMS1 says 64-bit addresses and they do not drive them all. Linux
/// carries the same four as `XHCI_NO_64BIT_SUPPORT` (`xhci-pci.c`), and the
/// userspace driver as `udrivers::xhci::NO_64BIT`.
const XHCI_NO_64BIT: [u32; 4] = [0x1b21_1142, 0x1b21_1242, 0x1b21_2142, 0x1b21_3242];

/// Whether a controller whose HCCPARAMS1 is `hcc1` and whose PCI identity is
/// `pci_id` (`vendor << 16 | device`) must have every byte of its DMA memory
/// below 4 GiB: one that says it has no 64-bit addressing, or a part known to
/// lie about having it.
///
/// This is `udrivers::xhci::dma32` word for word. The two drive the same
/// controllers and a quirk that holds for one holds for the other, so they
/// are kept the same on purpose.
pub(super) fn xhci_dma32(hcc1: u32, pci_id: u32) -> bool {
    hcc1 & 1 == 0 || XHCI_NO_64BIT.contains(&pci_id)
}

/// Whether `len` bytes from `phys` end at or below `limit`.
///
/// The end, not the start: a buffer that *starts* under 4 GiB and runs past
/// it is exactly as unreachable for the controller's last page as one that
/// starts above, and the DCBAA, the ERST and the scratchpad table are all
/// several pages long.
pub(super) fn dma_fits_below(phys: usize, len: usize, limit: u64) -> bool {
    if len == 0 {
        return true;
    }
    match (phys as u64).checked_add(len as u64 - 1) {
        Some(end) => end <= limit,
        None => false,
    }
}

/// The ceiling every xHCI DMA allocation in this driver must sit under.
///
/// A static, and the *lowest* ceiling any controller probed so far asked
/// for, because the allocation sites are spread over thirty call sites in
/// `DmaBuf::new`, `XferRing::new`, `CmdRing::new` and `EventRing::new`, and
/// several of those are associated functions with no controller to ask.
/// Erring low only wastes low memory on a machine that has both a 32-bit and
/// a 64-bit controller; erring high is a Host System Error and a dead
/// controller, which is what this finding was about.
#[cfg(not(test))]
static XHCI_DMA_LIMIT: AtomicU64 = AtomicU64::new(u64::MAX);

/// Hold every later allocation at or below `limit`. Never raises it.
#[cfg(not(test))]
pub(super) fn xhci_dma_restrict(limit: u64) {
    XHCI_DMA_LIMIT.fetch_min(limit, Ordering::SeqCst);
}

#[cfg(not(test))]
pub(super) fn xhci_dma_limit() -> u64 {
    XHCI_DMA_LIMIT.load(Ordering::SeqCst)
}

// In the test binary the ceiling is per thread, like `xhci_fake`'s
// controller: `cargo test` runs these in parallel and a process-wide ceiling
// would be one test's bound read by another's allocation.
#[cfg(test)]
std::thread_local! {
    static XHCI_DMA_LIMIT: core::cell::Cell<u64> = const { core::cell::Cell::new(u64::MAX) };
}

#[cfg(test)]
pub(super) fn xhci_dma_restrict(limit: u64) {
    XHCI_DMA_LIMIT.with(|c| c.set(c.get().min(limit)));
}

#[cfg(test)]
pub(super) fn xhci_dma_limit() -> u64 {
    XHCI_DMA_LIMIT.with(|c| c.get())
}

/// Back to "anywhere", for a test that has to start from no ceiling.
#[cfg(test)]
pub(super) fn xhci_dma_unrestrict() {
    XHCI_DMA_LIMIT.with(|c| c.set(u64::MAX));
}

/// Tries at memory under [`xhci_dma_limit`] before an allocation is given up.
///
/// The kernel's contiguous allocator takes no address bound, so the only way
/// to ask for low memory is to ask, look at what came back, and set aside
/// what is too high until the allocator reaches below the line. Eight is what
/// `udrivers::claim::DMA_BELOW_TRIES` uses for the same loop.
pub(super) const XHCI_DMA_BELOW_TRIES: usize = 8;

pub(super) struct DmaBuf {
    pub(super) virt: usize,
    pub(super) phys: usize,
    pub(super) len: usize,
}

impl DmaBuf {
    /// Zeroed DMA pages the controller can reach, or `DmaError`.
    ///
    /// "Can reach" is [`xhci_dma_limit`]: with HCCPARAMS1.AC64 clear the
    /// controller drives 32 address bits, so memory above 4 GiB is memory it
    /// writes the low half of the address of -- a Host System Error, an
    /// HCHalted controller, or somebody else's page overwritten. Every
    /// structure the controller reads or writes comes from here (DCBAA, the
    /// command and event rings, the ERST, the scratchpad, device and input
    /// contexts, transfer rings, HID report buffers, the mass-storage bounce
    /// buffer), so bounding this one function bounds all of them.
    pub(super) fn new(len: usize, align: usize) -> DeviceResult<Self> {
        let pages = len.div_ceil(PAGE_SIZE);
        let ap = align.div_ceil(PAGE_SIZE);
        let pages = pages.max(ap);
        let limit = xhci_dma_limit();
        // Held, not freed, so the allocator cannot hand the same high run
        // back on the next try; they go back when this falls out of scope.
        let mut set_aside: Vec<Self> = Vec::new();
        let mut got = None;
        for _ in 0..XHCI_DMA_BELOW_TRIES {
            let (virt, phys) = unsafe { dma_alloc_pages(pages)? };
            let buf = Self {
                virt,
                phys,
                len: pages * PAGE_SIZE,
            };
            if dma_fits_below(phys, pages * PAGE_SIZE, limit) {
                got = Some(buf);
                break;
            }
            set_aside.push(buf);
        }
        drop(set_aside);
        let Some(buf) = got else {
            error!(
                "[xhci] no {} pages of DMA memory at or below {:#x} after {} tries",
                pages, limit, XHCI_DMA_BELOW_TRIES
            );
            return Err(DeviceError::DmaError);
        };
        unsafe {
            core::ptr::write_bytes(buf.virt as *mut u8, 0, pages * PAGE_SIZE);
        }
        Ok(buf)
    }

    pub(super) fn write_u32(&self, off: usize, v: u32) {
        unsafe {
            ((self.virt + off) as *mut u32).write_volatile(v);
        }
    }

    pub(super) fn read_u32(&self, off: usize) -> u32 {
        unsafe { ((self.virt + off) as *const u32).read_volatile() }
    }

    pub(super) fn read_u64(&self, off: usize) -> u64 {
        let lo = self.read_u32(off) as u64;
        let hi = self.read_u32(off + 4) as u64;
        lo | (hi << 32)
    }

    pub(super) fn write_u64(&self, off: usize, v: u64) {
        self.write_u32(off, v as u32);
        self.write_u32(off + 4, (v >> 32) as u32);
    }

    pub(super) fn read_into(&self, off: usize, dst: &mut [u8]) {
        let n = dst.len().min(self.len.saturating_sub(off));
        if n == 0 {
            return;
        }
        unsafe {
            core::ptr::copy_nonoverlapping((self.virt + off) as *const u8, dst.as_mut_ptr(), n);
        }
    }

    /// Pareja de `read_into`: mete `src` en el bufer y devuelve cuantos bytes
    /// entraron de verdad.
    ///
    /// Devuelve la cuenta en vez de `()` a proposito. Si el bufer se queda
    /// corto, una escritura que no se enterase mandaria al disco un CBW que
    /// dice «un sector» con medio sector de datos viejos detras, y el disco lo
    /// escribiria sin protestar. Quien llama compara y aborta.
    #[must_use]
    pub(super) fn write_from(&self, off: usize, src: &[u8]) -> usize {
        let n = src.len().min(self.len.saturating_sub(off));
        if n == 0 {
            return 0;
        }
        unsafe {
            core::ptr::copy_nonoverlapping(src.as_ptr(), (self.virt + off) as *mut u8, n);
        }
        n
    }

    pub(super) fn sub_phys(&self, off: usize) -> u64 {
        (self.phys + off) as u64
    }

    /// Give up ownership without freeing.
    ///
    /// Used on every error path where a command or a control transfer did not
    /// complete: the controller may still be mid-DMA into this buffer, and
    /// handing those pages back to the kernel allocator would let it scribble
    /// over whatever is allocated there next. Leaking a few pages beats a
    /// corruption that surfaces somewhere else entirely.
    pub(super) fn leak(self) {
        core::mem::forget(self);
    }

    pub(super) fn flush(&self, off: usize, len: usize) {
        #[cfg(target_arch = "x86_64")]
        {
            let mut addr = self.virt + off;
            let end = addr + len;
            while addr < end {
                unsafe {
                    _mm_clflush(addr as *const u8);
                }
                addr += 64;
            }
            unsafe {
                _mm_mfence();
            }
        }
        let _ = (off, len);
    }
}

impl Drop for DmaBuf {
    /// Return the pages to the kernel.
    ///
    /// Until this existed the driver never freed a single DMA page: every
    /// enumeration attempt leaked its input contexts and descriptor buffers
    /// (a dozen pages a go, and a failed port is retried), and unplugging a
    /// device leaked its whole device context, its transfer rings and its
    /// report buffers. Plugging a mouse in and out was a slow memory leak with
    /// no ceiling.
    ///
    /// Everything the controller can still be looking at is handed away with
    /// [`DmaBuf::leak`] instead, so reaching here means the hardware is done
    /// with these pages.
    fn drop(&mut self) {
        if self.phys == 0 || self.len == 0 {
            return;
        }
        unsafe {
            crate::bus::dma_dealloc(self.phys, self.len / PAGE_SIZE);
        }
    }
}
