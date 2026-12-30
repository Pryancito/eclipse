//! The I/O permission bitmap of each CPU's TSS, and whose it holds.
//!
//! Linux's model (`arch/x86/kernel/ioport.c`, `switch_to_bitmap`): a thread
//! that called `ioperm(2)` or `iopl(3)` owns a bitmap; the CPU's TSS has room
//! for one; the TSS's `iomap_base` points at that room only while such a
//! thread is out in ring 3, and past the TSS limit the rest of the time, which
//! makes every `in`/`out` from ring 3 raise `#GP`. Nothing is copied on a
//! switch between two threads that have no bitmap, which is every switch of a
//! machine where nobody called `ioperm`: the cost there is two byte loads per
//! return to user mode.
//!
//! The contents are copied lazily. Each bitmap carries a sequence number,
//! new for every change, and the CPU remembers the number of the one it last
//! copied: a thread that comes back to the CPU it left, with no other bitmap
//! having been loaded in between, costs a 16-bit store.
//!
//! Who asks: the Linux run loop calls [`arm_cached`] / [`arm_load`] right
//! before `enter_uspace`, for the one trip out it is about to make, and
//! [`enter`] -- called by every way into ring 3 -- consumes that. A way out
//! that nobody armed (a Zircon thread, a Linux thread without permissions,
//! anyone after an early return) gets the bitmap switched off. So the
//! default is "no port", whoever forgets to ask.

use super::gdt::{gs_read_u16, gs_read_u8, gs_write_u16, gs_write_u8, region_mut};
use x86_64::structures::tss::TaskStateSegment;

/// Bytes of a full bitmap: one bit for each of the 65536 ports.
pub const BITMAP_BYTES: usize = 65536 / 8;

/// TSS with port bitmap, allocated consecutively.
///
/// `repr(C)`, not packed: the bitmap is bytes, so it starts right after the
/// 104-byte hardware TSS with no padding, and the TSS itself stays a field a
/// reference can be taken to.
#[derive(Clone, Copy)]
#[repr(C)]
pub(super) struct TSSWithPortBitmap {
    pub(super) tss: TaskStateSegment,
    /// Bit in port_bitmap: 0 indicates accessible, 1 indicated inaccessible.
    /// One byte more than the ports need, all ones: the CPU reads two bytes
    /// for every check, and an access to the last ports reads that one too
    /// (Intel SDM vol. 1, 19.5.2; Linux's `IO_BITMAP_BYTES + 1`).
    pub(super) port_bitmap: [u8; BITMAP_BYTES + 1],
}

impl core::ops::Deref for TSSWithPortBitmap {
    type Target = TaskStateSegment;

    fn deref(&self) -> &Self::Target {
        &self.tss
    }
}

impl core::ops::DerefMut for TSSWithPortBitmap {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.tss
    }
}

/// `iomap_base` when the bitmap is on: right after the hardware TSS.
pub(super) const IOMAP_VALID: u16 = core::mem::offset_of!(TSSWithPortBitmap, port_bitmap) as u16;
/// The TSS limit: the last byte of the bitmap, the extra one included.
pub(super) const TSS_LIMIT: u16 = (IOMAP_VALID as usize + BITMAP_BYTES) as u16;
/// `iomap_base` when it is off: past the limit, so every port faults.
pub(super) const IOMAP_INVALID: u16 = TSS_LIMIT + 1;

const _: () = {
    assert!(IOMAP_VALID == 104);
    assert!(core::mem::size_of::<TSSWithPortBitmap>() > TSS_LIMIT as usize);
};

impl TSSWithPortBitmap {
    /// A TSS whose bitmap denies every port and is switched off.
    pub fn new() -> Self {
        let mut tss = Self {
            tss: TaskStateSegment::new(),
            port_bitmap: [!0; BITMAP_BYTES + 1],
        };
        tss.tss.iomap_base = IOMAP_INVALID;
        tss
    }
}

/// Offset of `iomap_base` from `GSBASE`: the TSS is the region's first field.
const IOMAP_GS_OFFSET: usize = core::mem::offset_of!(TaskStateSegment, iomap_base);

/// What a bitmap a thread hands to [`arm_load`] looks like: its sequence
/// number, how many leading bytes may hold a zero bit, and the bytes.
pub struct Bitmap<'a> {
    pub seq: u64,
    pub bytes: &'a [u8],
}

/// The sequence number of "every port", what `iopl(3)` grants.
pub const SEQ_ALL: u64 = 1;

/// Arm the next [`enter`] on this CPU with bitmap `seq`, if this CPU's TSS
/// still holds it. False means it does not, and [`arm_load`] has to bring it.
///
/// # Safety-relevant contract
/// The caller enters user mode on this same CPU before anything else does.
#[inline]
pub fn arm_cached(seq: u64) -> bool {
    let region = region_mut();
    if region.io_loaded != seq || seq == 0 {
        return false;
    }
    unsafe { gs_write_u8(super::gdt::IO_ARMED_GS_OFFSET, 1) };
    true
}

/// Copy `map` into this CPU's TSS (`None`: every port, [`SEQ_ALL`]) and arm
/// the next [`enter`] with it.
pub fn arm_load(map: Option<Bitmap<'_>>) {
    let region = region_mut();
    let (seq, len) = match &map {
        Some(m) => (m.seq, m.bytes.len().min(BITMAP_BYTES)),
        None => (SEQ_ALL, BITMAP_BYTES),
    };
    // Bytes past what the new bitmap uses are put back to "deny" only as far
    // as the previous one reached: past that they already are.
    let dirty = region.io_dirty.max(len);
    let dst = &mut region.tss.port_bitmap[..dirty];
    match &map {
        Some(m) => {
            dst[..len].copy_from_slice(&m.bytes[..len]);
            dst[len..].fill(!0);
        }
        None => dst.fill(0),
    }
    region.io_dirty = len;
    region.io_loaded = seq;
    unsafe { gs_write_u8(super::gdt::IO_ARMED_GS_OFFSET, 1) };
}

/// On the way to ring 3, on every path: the bitmap is on if and only if the
/// caller armed it for this trip. Consumes the arming.
#[inline(always)]
pub fn enter() {
    unsafe {
        if gs_read_u8(super::gdt::IO_ARMED_GS_OFFSET) != 0 {
            gs_write_u8(super::gdt::IO_ARMED_GS_OFFSET, 0);
            gs_write_u16(IOMAP_GS_OFFSET, IOMAP_VALID);
        } else if gs_read_u16(IOMAP_GS_OFFSET) != IOMAP_INVALID {
            gs_write_u16(IOMAP_GS_OFFSET, IOMAP_INVALID);
        }
    }
}

/// Drop an arming nobody went out with (a trip turned away before ring 3).
#[inline]
pub fn disarm() {
    unsafe { gs_write_u8(super::gdt::IO_ARMED_GS_OFFSET, 0) };
}

/// Whether ring 3 can reach `port` on this CPU right now: the bitmap is on
/// and its bit is clear. For tests and diagnostics.
pub fn port_allowed(port: u16) -> bool {
    let region = region_mut();
    if region.tss.tss.iomap_base != IOMAP_VALID {
        return false;
    }
    region.tss.port_bitmap[(port >> 3) as usize] & (1 << (port & 7)) == 0
}
