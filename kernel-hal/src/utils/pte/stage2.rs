//! Second-stage (guest-physical) page-table entries: the tables a hypervisor
//! hands the CPU to translate a guest's physical addresses into host ones.
//!
//! - [`EptPTE`]: Intel EPT (SDM vol. 3, 29.3.2).
//! - [`NptPTE`]: AMD nested paging, the ordinary x86-64 long-mode format with
//!   the U/S bit set everywhere (nested walks are user accesses, APM vol. 2,
//!   15.25.5).
//! - [`GStagePTE`]: RISC-V G-stage (Sv39x4 / Sv48x4), the ordinary Sv39 format
//!   with U set on every leaf (privileged spec, 9.5).
//! - [`S2PTE`]: Arm stage-2 descriptors, 4 KiB granule (Arm ARM D8.3).
//!
//! None of these is ever loaded as the host's own page table, so
//! [`GenericPTE::HOST_TLB`] is `false` for all of them: the hypervisor
//! invalidates the guest's TLB itself (`common::stage2`).
//!
//! All four are plain `u64`s and compile on every target, so the host's
//! `cargo test` checks the bits of each (see the tests at the end).
//!
//! What the guest physical memory is (RAM or a device) only shows here as the
//! cache policy in [`MMUFlags`]: ordinary memory is mapped write-back and
//! anything uncached as the strongest uncached type, which the guest's own
//! attributes can only weaken further on x86 (`IPAT` clear) and Arm
//! (stage-2 attributes combine, the stronger wins).

use core::convert::TryFrom;
use core::fmt::{Debug, Formatter, Result};

use crate::utils::page_table::GenericPTE;
use crate::{CachePolicy, MMUFlags, PhysAddr};

/// The cache policy encoded in the low bits of `flags`.
fn cached(flags: MMUFlags) -> bool {
    matches!(
        CachePolicy::try_from((flags.bits() & 3) as u32),
        Ok(CachePolicy::Cached)
    )
}

/// What a request for some access maps to: `None` for no access at all, and a
/// write always brings a read with it, because no format here can express a
/// page that may be written and not read (EPT and RISC-V call it reserved,
/// Arm has no such S2AP value).
fn rwx(flags: MMUFlags) -> Option<(bool, bool, bool)> {
    let w = flags.contains(MMUFlags::WRITE);
    let r = flags.contains(MMUFlags::READ) || w;
    let x = flags.contains(MMUFlags::EXECUTE);
    if r || x {
        Some((r, w, x))
    } else {
        None
    }
}

/// The read/write/execute half of [`MMUFlags`], as the entry grants it.
fn mmu(r: bool, w: bool, x: bool, uncached: bool) -> MMUFlags {
    let mut f = MMUFlags::empty();
    if r {
        f |= MMUFlags::READ;
    }
    if w {
        f |= MMUFlags::WRITE;
    }
    if x {
        f |= MMUFlags::EXECUTE;
    }
    if uncached && !f.is_empty() {
        f |= MMUFlags::CACHE_1;
    }
    f
}

/// Bits 12..51: the frame of a 4-level x86 or EPT entry.
const X86_ADDR: u64 = 0x000f_ffff_ffff_f000;

// ---------------------------------------------------------------- Intel EPT

const EPT_R: u64 = 1 << 0;
const EPT_W: u64 = 1 << 1;
const EPT_X: u64 = 1 << 2;
/// Memory type, bits 3..5, leaves only: 6 = write-back, 0 = uncacheable.
const EPT_MT_SHIFT: u32 = 3;
const EPT_MT: u64 = 7 << EPT_MT_SHIFT;
const EPT_MT_WB: u64 = 6 << EPT_MT_SHIFT;
/// A 2 MiB or 1 GiB leaf.
const EPT_HUGE: u64 = 1 << 7;
/// Bits 12..20 of a 2 MiB leaf's address are reserved; this keeps the field
/// whole and lets the walker align.
const EPT_PERM: u64 = EPT_R | EPT_W | EPT_X;

/// An Intel EPT entry. Present when any of R, W, X is set.
#[derive(Clone, Copy, Default)]
#[repr(transparent)]
pub struct EptPTE(u64);

impl GenericPTE for EptPTE {
    const HOST_TLB: bool = false;

    fn addr(&self) -> PhysAddr {
        (self.0 & X86_ADDR) as _
    }
    fn flags(&self) -> MMUFlags {
        let uncached = self.0 & EPT_MT != EPT_MT_WB;
        mmu(
            self.0 & EPT_R != 0,
            self.0 & EPT_W != 0,
            self.0 & EPT_X != 0,
            uncached,
        )
    }
    fn is_unused(&self) -> bool {
        self.0 == 0
    }
    fn is_present(&self) -> bool {
        self.0 & EPT_PERM != 0
    }
    fn is_leaf(&self) -> bool {
        self.0 & EPT_HUGE != 0
    }
    fn set_flags(&mut self, flags: MMUFlags, is_huge: bool) {
        let mut bits = self.0 & X86_ADDR;
        if let Some((r, w, x)) = rwx(flags) {
            bits |=
                if r { EPT_R } else { 0 } | if w { EPT_W } else { 0 } | if x { EPT_X } else { 0 };
            bits |= if cached(flags) { EPT_MT_WB } else { 0 };
        }
        if is_huge {
            bits |= EPT_HUGE;
        }
        self.0 = bits;
    }
    fn set_addr(&mut self, paddr: PhysAddr) {
        self.0 = (self.0 & !X86_ADDR) | (paddr as u64 & X86_ADDR);
    }
    fn set_table(&mut self, paddr: PhysAddr) {
        // A non-leaf entry has no memory type: R/W/X only, all granted, so the
        // leaf alone decides.
        self.0 = (paddr as u64 & X86_ADDR) | EPT_PERM;
    }
    fn clear(&mut self) {
        self.0 = 0
    }
}

// --------------------------------------------------------------- AMD NPT

const NPT_P: u64 = 1 << 0;
const NPT_RW: u64 = 1 << 1;
const NPT_US: u64 = 1 << 2;
const NPT_PWT: u64 = 1 << 3;
const NPT_PCD: u64 = 1 << 4;
const NPT_PS: u64 = 1 << 7;
const NPT_NX: u64 = 1 << 63;

/// An AMD nested-paging entry: the long-mode format, U/S set on every level.
#[derive(Clone, Copy, Default)]
#[repr(transparent)]
pub struct NptPTE(u64);

impl GenericPTE for NptPTE {
    const HOST_TLB: bool = false;

    fn addr(&self) -> PhysAddr {
        (self.0 & X86_ADDR) as _
    }
    fn flags(&self) -> MMUFlags {
        if self.0 & NPT_P == 0 {
            return MMUFlags::empty();
        }
        mmu(
            true,
            self.0 & NPT_RW != 0,
            self.0 & NPT_NX == 0,
            self.0 & NPT_PCD != 0,
        )
    }
    fn is_unused(&self) -> bool {
        self.0 == 0
    }
    fn is_present(&self) -> bool {
        self.0 & NPT_P != 0
    }
    fn is_leaf(&self) -> bool {
        self.0 & NPT_PS != 0
    }
    fn set_flags(&mut self, flags: MMUFlags, is_huge: bool) {
        let mut bits = self.0 & X86_ADDR;
        if let Some((_, w, x)) = rwx(flags) {
            bits |= NPT_P | NPT_US;
            bits |= if w { NPT_RW } else { 0 } | if x { 0 } else { NPT_NX };
            bits |= if cached(flags) { 0 } else { NPT_PCD | NPT_PWT };
        }
        if is_huge {
            bits |= NPT_PS;
        }
        self.0 = bits;
    }
    fn set_addr(&mut self, paddr: PhysAddr) {
        self.0 = (self.0 & !X86_ADDR) | (paddr as u64 & X86_ADDR);
    }
    fn set_table(&mut self, paddr: PhysAddr) {
        self.0 = (paddr as u64 & X86_ADDR) | NPT_P | NPT_RW | NPT_US;
    }
    fn clear(&mut self) {
        self.0 = 0
    }
}

// ------------------------------------------------------ RISC-V G-stage

const RV_V: u64 = 1 << 0;
const RV_R: u64 = 1 << 1;
const RV_W: u64 = 1 << 2;
const RV_X: u64 = 1 << 3;
const RV_U: u64 = 1 << 4;
const RV_A: u64 = 1 << 6;
const RV_D: u64 = 1 << 7;
const RV_RWX: u64 = RV_R | RV_W | RV_X;
/// PPN, bits 10..53.
const RV_PPN: u64 = ((1 << 44) - 1) << 10;

/// A RISC-V G-stage entry. Every leaf carries U (G-stage accesses are user
/// accesses) and A/D already set, so no hart has to update them, or fault
/// when it may not (Svade).
#[derive(Clone, Copy, Default)]
#[repr(transparent)]
pub struct GStagePTE(u64);

impl GenericPTE for GStagePTE {
    const HOST_TLB: bool = false;

    fn addr(&self) -> PhysAddr {
        (((self.0 & RV_PPN) >> 10) << 12) as _
    }
    fn flags(&self) -> MMUFlags {
        if self.0 & RV_V == 0 {
            return MMUFlags::empty();
        }
        mmu(
            self.0 & RV_R != 0,
            self.0 & RV_W != 0,
            self.0 & RV_X != 0,
            false,
        )
    }
    fn is_unused(&self) -> bool {
        self.0 == 0
    }
    fn is_present(&self) -> bool {
        self.0 & RV_V != 0
    }
    fn is_leaf(&self) -> bool {
        self.0 & RV_V != 0 && self.0 & RV_RWX != 0
    }
    fn set_flags(&mut self, flags: MMUFlags, _is_huge: bool) {
        // A leaf at any level is an entry with R, W or X: there is no
        // separate "huge" bit.
        let mut bits = self.0 & RV_PPN;
        if let Some((r, w, x)) = rwx(flags) {
            bits |= RV_V | RV_U | RV_A | RV_D;
            bits |= if r { RV_R } else { 0 } | if w { RV_W } else { 0 } | if x { RV_X } else { 0 };
        }
        self.0 = bits;
    }
    fn set_addr(&mut self, paddr: PhysAddr) {
        self.0 = (self.0 & !RV_PPN) | ((((paddr as u64) >> 12) << 10) & RV_PPN);
    }
    fn set_table(&mut self, paddr: PhysAddr) {
        self.0 = ((((paddr as u64) >> 12) << 10) & RV_PPN) | RV_V;
    }
    fn clear(&mut self) {
        self.0 = 0
    }
}

// ----------------------------------------------------------- Arm stage-2

const S2_VALID: u64 = 1 << 0;
/// Table (levels 0-2) or page (level 3); clear for a block.
const S2_TABLE_OR_PAGE: u64 = 1 << 1;
/// MemAttr, bits 2..5: 0b1111 Normal write-back, 0b0001 Device-nGnRE.
const S2_MEMATTR: u64 = 0xf << 2;
const S2_MEMATTR_NORMAL_WB: u64 = 0xf << 2;
const S2_MEMATTR_DEVICE: u64 = 0x1 << 2;
const S2_AP_R: u64 = 1 << 6;
const S2_AP_W: u64 = 1 << 7;
/// Inner shareable.
const S2_SH_INNER: u64 = 3 << 8;
const S2_AF: u64 = 1 << 10;
/// XN\[1\]: no execution at EL1 or EL0 (bit 53, XN\[0\], is left clear).
const S2_XN: u64 = 1 << 54;
/// Output address, bits 12..47.
const S2_ADDR: u64 = 0x0000_ffff_ffff_f000;

/// An Arm stage-2 descriptor, 4 KiB granule.
///
/// Whether a leaf is a page (level 3) or a block (levels 1-2) is bit 1, and
/// the walker says which through `is_huge`: a block is huge.
#[derive(Clone, Copy, Default)]
#[repr(transparent)]
pub struct S2PTE(u64);

impl GenericPTE for S2PTE {
    const HOST_TLB: bool = false;

    fn addr(&self) -> PhysAddr {
        (self.0 & S2_ADDR) as _
    }
    fn flags(&self) -> MMUFlags {
        if self.0 & S2_VALID == 0 {
            return MMUFlags::empty();
        }
        mmu(
            self.0 & S2_AP_R != 0,
            self.0 & S2_AP_W != 0,
            self.0 & S2_XN == 0,
            self.0 & S2_MEMATTR != S2_MEMATTR_NORMAL_WB,
        )
    }
    fn is_unused(&self) -> bool {
        self.0 == 0
    }
    fn is_present(&self) -> bool {
        self.0 & S2_VALID != 0
    }
    fn is_leaf(&self) -> bool {
        self.0 & S2_VALID != 0 && self.0 & S2_TABLE_OR_PAGE == 0
    }
    fn set_flags(&mut self, flags: MMUFlags, is_huge: bool) {
        let mut bits = self.0 & S2_ADDR;
        if let Some((r, w, x)) = rwx(flags) {
            bits |= S2_VALID | S2_AF | S2_SH_INNER;
            if !is_huge {
                bits |= S2_TABLE_OR_PAGE;
            }
            bits |= if r { S2_AP_R } else { 0 } | if w { S2_AP_W } else { 0 };
            bits |= if x { 0 } else { S2_XN };
            bits |= if cached(flags) {
                S2_MEMATTR_NORMAL_WB
            } else {
                S2_MEMATTR_DEVICE
            };
        }
        self.0 = bits;
    }
    fn set_addr(&mut self, paddr: PhysAddr) {
        self.0 = (self.0 & !S2_ADDR) | (paddr as u64 & S2_ADDR);
    }
    fn set_table(&mut self, paddr: PhysAddr) {
        self.0 = (paddr as u64 & S2_ADDR) | S2_VALID | S2_TABLE_OR_PAGE;
    }
    fn clear(&mut self) {
        self.0 = 0
    }
}

macro_rules! debug_pte {
    ($($t:ident),*) => {$(
        impl Debug for $t {
            fn fmt(&self, f: &mut Formatter) -> Result {
                f.debug_struct(stringify!($t))
                    .field("raw", &format_args!("{:#x}", self.0))
                    .field("addr", &format_args!("{:#x}", self.addr()))
                    .field("flags", &self.flags())
                    .finish()
            }
        }
        #[cfg(test)]
        impl $t {
            pub(crate) fn raw(&self) -> u64 {
                self.0
            }
        }
    )*};
}
debug_pte!(EptPTE, NptPTE, GStagePTE, S2PTE);

#[cfg(test)]
mod tests {
    use super::*;

    const RW: MMUFlags =
        MMUFlags::from_bits_truncate(MMUFlags::READ.bits() | MMUFlags::WRITE.bits());
    const RX: MMUFlags =
        MMUFlags::from_bits_truncate(MMUFlags::READ.bits() | MMUFlags::EXECUTE.bits());
    const RWX: MMUFlags = MMUFlags::from_bits_truncate(
        MMUFlags::READ.bits() | MMUFlags::WRITE.bits() | MMUFlags::EXECUTE.bits(),
    );
    const PA: PhysAddr = 0x1234_5000;

    fn leaf<P: GenericPTE + Default>(flags: MMUFlags, huge: bool) -> P {
        let mut e = P::default();
        e.set_addr(PA);
        e.set_flags(flags, huge);
        e
    }

    fn table<P: GenericPTE + Default>() -> P {
        let mut e = P::default();
        e.set_table(PA);
        e
    }

    /// The contract every format keeps: the address and the access asked for
    /// come back, no access is not present, a table is present and not a
    /// leaf, and none of them asks for a host TLB flush.
    fn contract<P: GenericPTE + Default>() {
        assert!(!P::HOST_TLB);
        for f in [MMUFlags::READ, RW, RX, RWX] {
            let e: P = leaf(f, false);
            assert_eq!(e.addr(), PA, "{e:?}");
            assert_eq!(e.flags(), f, "{e:?}");
            assert!(e.is_present());
            let h: P = leaf(f, true);
            assert!(h.is_leaf(), "{:?}", h);
            assert_eq!(h.flags(), f, "{h:?}");
        }
        // A write brings the read it needs.
        let w: P = leaf(MMUFlags::WRITE, false);
        assert_eq!(w.flags(), RW);
        // PROT_NONE keeps the address and is not present.
        let none: P = leaf(MMUFlags::empty(), false);
        assert!(!none.is_present(), "{:?}", none);
        assert!(none.flags().is_empty());
        assert_eq!(none.addr(), PA);
        let t: P = table();
        assert!(t.is_present());
        assert!(!t.is_leaf(), "{:?}", t);
        assert_eq!(t.addr(), PA);
        let mut c = t;
        c.clear();
        assert!(c.is_unused());
    }

    #[test]
    fn stage2_formats_keep_the_contract() {
        contract::<EptPTE>();
        contract::<NptPTE>();
        contract::<GStagePTE>();
        contract::<S2PTE>();
    }

    #[test]
    fn ept_bits() {
        let e: EptPTE = leaf(RW, false);
        assert_eq!(e.raw(), PA as u64 | 0b011 | (6 << 3));
        let x: EptPTE = leaf(RX, true);
        assert_eq!(x.raw(), PA as u64 | 0b101 | (6 << 3) | (1 << 7));
        let t: EptPTE = table();
        assert_eq!(t.raw(), PA as u64 | 0b111);
        // Uncached = memory type 0.
        let uc: EptPTE = leaf(RW | MMUFlags::CACHE_1, false);
        assert_eq!(uc.raw() & (7 << 3), 0);
        assert!(uc.flags().contains(MMUFlags::CACHE_1));
    }

    #[test]
    fn npt_bits() {
        let e: NptPTE = leaf(RW, false);
        assert_eq!(e.raw(), PA as u64 | 0b111 | (1 << 63));
        let x: NptPTE = leaf(RX, false);
        assert_eq!(x.raw(), PA as u64 | 0b101);
        let t: NptPTE = table();
        assert_eq!(t.raw(), PA as u64 | 0b111);
    }

    #[test]
    fn gstage_bits() {
        let e: GStagePTE = leaf(RW, false);
        // PPN at 10, V R W U A D.
        assert_eq!(e.raw(), ((PA as u64) >> 2) | 0b1101_0111);
        let t: GStagePTE = table();
        assert_eq!(t.raw(), ((PA as u64) >> 2) | 1);
    }

    #[test]
    fn s2_bits() {
        let page: S2PTE = leaf(RW, false);
        assert_eq!(
            page.raw(),
            PA as u64 | 0b11 | (0xf << 2) | (0b11 << 6) | (3 << 8) | (1 << 10) | (1 << 54)
        );
        let block: S2PTE = leaf(RX, true);
        assert_eq!(block.raw() & 0b11, 0b01);
        assert_eq!(block.raw() & (0b11 << 6), 1 << 6);
        assert_eq!(block.raw() & (1 << 54), 0);
        let t: S2PTE = table();
        assert_eq!(t.raw(), PA as u64 | 0b11);
        let dev: S2PTE = leaf(RW | MMUFlags::CACHE_1, false);
        assert_eq!(dev.raw() & (0xf << 2), 1 << 2);
    }
}
