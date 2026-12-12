//! A RISC-V AIA for a guest, all in software: the APLIC (MSI delivery
//! mode only, as Linux's KVM emulates it) and one IMSIC interrupt file per
//! vCPU (what Linux's KVM calls the "SW-file", its `emul` mode).
//!
//! Pure state, no locks and no vCPUs: `fs::kvm_ar::riscv64` keeps it under
//! one lock, feeds it the guest's MMIO, `KVM_IRQ_LINE` and trapped
//! `vsireg`/`vstopei` accesses, and turns the MSIs the APLIC sends into
//! [`ImsicFile::inject`] on the vCPU whose hart index they name.

use alloc::vec;
use alloc::vec::Vec;

/// APLIC registers (offsets in its 16 KiB page set).
mod aplic {
    pub const DOMAINCFG: u32 = 0x0000;
    pub const DOMAINCFG_RDONLY: u32 = 0x8000_0000;
    pub const DOMAINCFG_IE: u32 = 1 << 8;
    pub const DOMAINCFG_DM: u32 = 1 << 2;
    pub const SOURCECFG: u32 = 0x0004;
    pub const SOURCECFG_D: u32 = 1 << 10;
    pub const SM_MASK: u32 = 7;
    pub const SM_INACTIVE: u32 = 0;
    pub const SM_EDGE_RISE: u32 = 4;
    pub const SM_EDGE_FALL: u32 = 5;
    pub const SM_LEVEL_HIGH: u32 = 6;
    pub const SM_LEVEL_LOW: u32 = 7;
    pub const SMSICFGADDR: u32 = 0x1bc8;
    pub const SMSICFGADDRH: u32 = 0x1bcc;
    pub const SETIP: u32 = 0x1c00;
    pub const SETIPNUM: u32 = 0x1cdc;
    pub const CLRIP: u32 = 0x1d00;
    pub const CLRIPNUM: u32 = 0x1ddc;
    pub const SETIE: u32 = 0x1e00;
    pub const SETIENUM: u32 = 0x1edc;
    pub const CLRIE: u32 = 0x1f00;
    pub const CLRIENUM: u32 = 0x1fdc;
    pub const SETIPNUM_LE: u32 = 0x2000;
    pub const SETIPNUM_BE: u32 = 0x2004;
    pub const GENMSI: u32 = 0x3000;
    pub const TARGET: u32 = 0x3004;
    pub const TARGET_HART_SHIFT: u32 = 18;
    pub const TARGET_HART_MASK: u32 = 0x3fff;
    pub const TARGET_GUEST_SHIFT: u32 = 12;
    pub const TARGET_GUEST_MASK: u32 = 0x3f;
    pub const TARGET_EIID_MASK: u32 = 0x7ff;
}

/// The size of the APLIC's register space.
pub const APLIC_SIZE: u64 = 0x4000;

/// An MSI the APLIC sends: to the interrupt file of hart `hart` (guest
/// file `guest`, which must be 0 here), identity `eiid`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Msi {
    pub hart: u32,
    pub guest: u32,
    pub eiid: u32,
}

#[derive(Debug, Clone, Copy, Default)]
struct Source {
    sourcecfg: u32,
    pending: bool,
    enabled: bool,
    /// The raw input level the device last drove.
    input: bool,
    target: u32,
}

/// The APLIC of the guest's S-level domain, in MSI delivery mode.
#[derive(Debug, Clone)]
pub struct Aplic {
    domaincfg: u32,
    genmsi: u32,
    /// Index 0 is no source.
    src: Vec<Source>,
}

impl Aplic {
    /// An APLIC with sources 1..=`nr_sources`.
    pub fn new(nr_sources: u32) -> Self {
        Aplic {
            domaincfg: 0,
            genmsi: 0,
            src: vec![Source::default(); nr_sources as usize + 1],
        }
    }

    pub fn nr_sources(&self) -> u32 {
        self.src.len() as u32 - 1
    }

    fn words(&self) -> u32 {
        (self.src.len() as u32).div_ceil(32)
    }

    fn get(&mut self, irq: u32) -> Option<&mut Source> {
        if irq == 0 {
            return None;
        }
        self.src.get_mut(irq as usize)
    }

    fn sm(s: &Source) -> u32 {
        if s.sourcecfg & aplic::SOURCECFG_D != 0 {
            aplic::SM_INACTIVE
        } else {
            s.sourcecfg & aplic::SM_MASK
        }
    }

    /// The device drove source `irq` to `level`. An MSI when that makes it
    /// pending, enabled, and the domain delivers.
    pub fn set_line(&mut self, irq: u32, level: bool) -> Option<Msi> {
        let ie = self.domaincfg & aplic::DOMAINCFG_IE != 0;
        let s = self.get(irq)?;
        if s.sourcecfg & aplic::SOURCECFG_D == 0 {
            let fire = match s.sourcecfg & aplic::SM_MASK {
                aplic::SM_EDGE_RISE => level && !s.input,
                aplic::SM_EDGE_FALL => !level && s.input,
                aplic::SM_LEVEL_HIGH => level,
                aplic::SM_LEVEL_LOW => !level,
                _ => false,
            };
            if fire {
                s.pending = true;
            }
        }
        s.input = level;
        if ie && s.pending && s.enabled {
            s.pending = false;
            return Some(Self::msi(s.target));
        }
        None
    }

    fn msi(target: u32) -> Msi {
        Msi {
            hart: (target >> aplic::TARGET_HART_SHIFT) & aplic::TARGET_HART_MASK,
            guest: (target >> aplic::TARGET_GUEST_SHIFT) & aplic::TARGET_GUEST_MASK,
            eiid: target & aplic::TARGET_EIID_MASK,
        }
    }

    fn set_pending(&mut self, irq: u32, pending: bool) {
        let Some(s) = self.get(irq) else {
            return;
        };
        let sm = Self::sm(s);
        if sm == aplic::SM_INACTIVE {
            return;
        }
        // A level source cannot be made pending against its input, nor
        // its pending bit cleared from here (the claim does that).
        if sm == aplic::SM_LEVEL_HIGH || sm == aplic::SM_LEVEL_LOW {
            let active = s.input == (sm == aplic::SM_LEVEL_HIGH);
            if !pending || !active {
                return;
            }
        }
        s.pending = pending;
    }

    /// The guest's (or user space's) 32-bit read at `off`; `None`: no
    /// register there.
    pub fn read(&self, off: u32) -> Option<u32> {
        use aplic::*;
        if off & 3 != 0 {
            return None;
        }
        let n = self.src.len() as u32;
        let w = self.words();
        let word = |base: u32, f: &dyn Fn(&Source) -> bool| {
            let i = (off - base) / 4;
            (0..32).fold(0u32, |acc, b| {
                let irq = (i * 32 + b) as usize;
                match self.src.get(irq) {
                    Some(s) if irq != 0 && f(s) => acc | 1 << b,
                    _ => acc,
                }
            })
        };
        Some(match off {
            DOMAINCFG => DOMAINCFG_RDONLY | self.domaincfg | DOMAINCFG_DM,
            o if (SOURCECFG..SOURCECFG + (n - 1) * 4).contains(&o) => {
                self.src[((o - SOURCECFG) / 4 + 1) as usize].sourcecfg
            }
            SMSICFGADDR | SMSICFGADDRH => 0,
            o if (SETIP..SETIP + w * 4).contains(&o) => word(SETIP, &|s| s.pending),
            o if (CLRIP..CLRIP + w * 4).contains(&o) => word(CLRIP, &|s| {
                // The rectified input: what the source mode reads as high.
                let sm = Self::sm(s);
                sm != SM_INACTIVE && (s.input ^ matches!(sm, SM_LEVEL_LOW | SM_EDGE_FALL))
            }),
            o if (SETIE..SETIE + w * 4).contains(&o) => word(SETIE, &|s| s.enabled),
            o if (CLRIE..CLRIE + w * 4).contains(&o) => 0,
            SETIPNUM | CLRIPNUM | SETIENUM | CLRIENUM | SETIPNUM_LE | SETIPNUM_BE => 0,
            GENMSI => self.genmsi,
            o if (TARGET..TARGET + (n - 1) * 4).contains(&o) => {
                self.src[((o - TARGET) / 4 + 1) as usize].target
            }
            _ => return None,
        })
    }

    /// A 32-bit write at `off`. `None`: no register there; otherwise the
    /// MSIs it sends (now pending and enabled sources, or GENMSI).
    pub fn write(&mut self, off: u32, val: u32) -> Option<Vec<Msi>> {
        use aplic::*;
        if off & 3 != 0 {
            return None;
        }
        let n = self.src.len() as u32;
        let w = self.words();
        let mut out = Vec::new();
        let bits = |base: u32| ((off - base) / 4 * 32, val);
        match off {
            // Only IE is writable (MSI mode, little-endian).
            DOMAINCFG => self.domaincfg = val & DOMAINCFG_IE,
            o if (SOURCECFG..SOURCECFG + (n - 1) * 4).contains(&o) => {
                let s = &mut self.src[((o - SOURCECFG) / 4 + 1) as usize];
                // No child domains: delegation reads back as inactive.
                s.sourcecfg = if val & SOURCECFG_D != 0 {
                    0
                } else {
                    val & SM_MASK
                };
                if s.sourcecfg == SM_INACTIVE {
                    s.pending = false;
                    s.enabled = false;
                }
            }
            SMSICFGADDR | SMSICFGADDRH => {}
            o if (SETIP..SETIP + w * 4).contains(&o) => {
                let (first, v) = bits(SETIP);
                self.each_bit(first, v, |a, i| a.set_pending(i, true));
            }
            SETIPNUM | SETIPNUM_LE => self.set_pending(val, true),
            SETIPNUM_BE => self.set_pending(val.swap_bytes(), true),
            o if (CLRIP..CLRIP + w * 4).contains(&o) => {
                let (first, v) = bits(CLRIP);
                self.each_bit(first, v, |a, i| a.set_pending(i, false));
            }
            CLRIPNUM => self.set_pending(val, false),
            o if (SETIE..SETIE + w * 4).contains(&o) => {
                let (first, v) = bits(SETIE);
                self.each_bit(first, v, |a, i| a.set_enabled(i, true));
            }
            SETIENUM => self.set_enabled(val, true),
            o if (CLRIE..CLRIE + w * 4).contains(&o) => {
                let (first, v) = bits(CLRIE);
                self.each_bit(first, v, |a, i| a.set_enabled(i, false));
            }
            CLRIENUM => self.set_enabled(val, false),
            GENMSI => {
                self.genmsi = val & !(TARGET_GUEST_MASK << TARGET_GUEST_SHIFT);
                out.push(Msi {
                    hart: (val >> TARGET_HART_SHIFT) & TARGET_HART_MASK,
                    guest: 0,
                    eiid: val & TARGET_EIID_MASK,
                });
            }
            o if (TARGET..TARGET + (n - 1) * 4).contains(&o) => {
                self.src[((o - TARGET) / 4 + 1) as usize].target = val
                    & (TARGET_EIID_MASK
                        | TARGET_HART_MASK << TARGET_HART_SHIFT
                        | TARGET_GUEST_MASK << TARGET_GUEST_SHIFT);
            }
            _ => return None,
        }
        self.deliver(&mut out);
        Some(out)
    }

    fn each_bit(&mut self, first: u32, v: u32, f: impl Fn(&mut Self, u32)) {
        for b in 0..32 {
            if v & (1 << b) != 0 {
                f(self, first + b);
            }
        }
    }

    fn set_enabled(&mut self, irq: u32, on: bool) {
        if let Some(s) = self.get(irq) {
            // An inactive source's enable bit is read-only zero.
            s.enabled = on && Self::sm(s) != aplic::SM_INACTIVE;
        }
    }

    /// Every source pending and enabled goes out as an MSI (and stops
    /// being pending), when the domain delivers.
    fn deliver(&mut self, out: &mut Vec<Msi>) {
        if self.domaincfg & aplic::DOMAINCFG_IE == 0 {
            return;
        }
        for s in self.src.iter_mut().skip(1) {
            if s.pending && s.enabled {
                s.pending = false;
                out.push(Self::msi(s.target));
            }
        }
    }
}

/// IMSIC interrupt-file registers, as `vsiselect` names them.
pub const ISEL_EIDELIVERY: u64 = 0x70;
pub const ISEL_EITHRESHOLD: u64 = 0x72;
pub const ISEL_EIP0: u64 = 0x80;
pub const ISEL_EIP63: u64 = 0xbf;
pub const ISEL_EIE0: u64 = 0xc0;
pub const ISEL_EIE63: u64 = 0xff;
/// The interrupt-priority registers (VS-level: not there; read as zero).
pub const ISEL_IPRIO0: u64 = 0x30;
pub const ISEL_IPRIO15: u64 = 0x3f;

/// Why an IMSIC register access was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IselError {
    /// Not an IMSIC register.
    Unknown,
    /// An IMSIC register this file does not have (odd on RV64, or past
    /// its identities): an illegal instruction.
    Illegal,
}

/// One vCPU's interrupt file.
#[derive(Debug, Clone)]
pub struct ImsicFile {
    eidelivery: u64,
    eithreshold: u64,
    /// 64 identities per word (RV64: eip0, eip2, ...).
    eip: Vec<u64>,
    eie: Vec<u64>,
    /// Identities 1..nr_msis exist.
    nr_msis: u32,
}

impl ImsicFile {
    /// A file with identities 1..=`nr_ids`.
    pub fn new(nr_ids: u32) -> Self {
        let nr_msis = nr_ids + 1;
        let words = nr_msis.div_ceil(64) as usize;
        ImsicFile {
            eidelivery: 0,
            eithreshold: 0,
            eip: vec![0; words],
            eie: vec![0; words],
            nr_msis,
        }
    }

    /// An MSI with identity `iid` arrived (a write to the file's
    /// `seteipnum`). `false` when no such identity.
    pub fn inject(&mut self, iid: u32) -> bool {
        if iid == 0 || iid >= self.nr_msis {
            return false;
        }
        self.eip[(iid / 64) as usize] |= 1 << (iid % 64);
        true
    }

    /// `topei`: the smallest pending and enabled identity under the
    /// threshold, as `id << 16 | id` (its priority is its number); 0 when
    /// none.
    pub fn topei(&self) -> u64 {
        let max = if self.eithreshold != 0 && self.eithreshold <= self.nr_msis as u64 {
            self.eithreshold
        } else {
            self.nr_msis as u64
        };
        for (w, (p, e)) in self.eip.iter().zip(&self.eie).enumerate() {
            let mut bits = p & e;
            if w == 0 {
                bits &= !1;
            }
            if bits != 0 {
                let id = w as u64 * 64 + bits.trailing_zeros() as u64;
                return if id < max { (id << 16) | id } else { 0 };
            }
        }
        0
    }

    /// A write to `topei`: the top identity is claimed (no longer pending).
    pub fn claim_top(&mut self) {
        let id = self.topei() >> 16;
        if id != 0 {
            self.eip[(id / 64) as usize] &= !(1 << (id % 64));
        }
    }

    /// Whether the file raises the guest's external interrupt (VSEIP).
    pub fn ext_pending(&self) -> bool {
        self.eidelivery & 1 != 0 && self.topei() != 0
    }

    /// Read-modify-write the register `isel`: the new value is `(old &
    /// !mask) | (new & mask)`. Returns the old value.
    pub fn rmw(&mut self, isel: u64, new: u64, mask: u64) -> Result<u64, IselError> {
        let up = |r: &mut u64, m: u64| {
            let old = *r;
            *r = (old & !(mask & m)) | (new & mask & m);
            old
        };
        match isel {
            ISEL_EIDELIVERY => Ok(up(&mut self.eidelivery, 1)),
            ISEL_EITHRESHOLD => Ok(up(&mut self.eithreshold, 2047)),
            ISEL_EIP0..=ISEL_EIP63 | ISEL_EIE0..=ISEL_EIE63 => {
                let pend = isel <= ISEL_EIP63;
                let num = isel - if pend { ISEL_EIP0 } else { ISEL_EIE0 };
                if num & 1 != 0 || (num / 2) as usize >= self.eip.len() {
                    return Err(IselError::Illegal);
                }
                let w = (num / 2) as usize;
                // Identity 0 does not exist: bit 0 of eip0/eie0 stays 0.
                let m = if w == 0 { !1 } else { u64::MAX };
                let r = if pend {
                    &mut self.eip[w]
                } else {
                    &mut self.eie[w]
                };
                Ok(up(r, m))
            }
            _ => Err(IselError::Unknown),
        }
    }

    /// Whether `isel` names a register of this file.
    pub fn has(&self, isel: u64) -> bool {
        let mut probe = self.clone();
        probe.rmw(isel, 0, 0).is_ok()
    }

    /// Everything back to zero (a vCPU reset).
    pub fn clear(&mut self) {
        *self = ImsicFile::new(self.nr_msis - 1);
    }
}

/// How the guest's IMSIC addresses are laid out (the `KVM_DEV_RISCV_AIA_
/// CONFIG_*` bits): which part of an address is the group, the hart and
/// the guest file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    pub group_bits: u32,
    pub group_shift: u32,
    pub hart_bits: u32,
    pub guest_bits: u32,
}

const PAGE_SHIFT: u32 = 12;

impl Layout {
    fn mask(bits: u32) -> u64 {
        if bits == 0 {
            0
        } else {
            u64::MAX >> (64 - bits)
        }
    }

    /// The base page all the vCPUs' IMSIC addresses share.
    pub fn base_ppn(&self, addr: u64) -> u64 {
        let mut m = Self::mask(self.hart_bits + self.guest_bits + PAGE_SHIFT);
        if self.group_bits != 0 {
            m |= Self::mask(self.group_bits) << self.group_shift;
        }
        (addr & !m) >> PAGE_SHIFT
    }

    /// The hart index (what an APLIC target names) of an IMSIC address.
    pub fn hart_index(&self, addr: u64) -> u32 {
        let hart = (addr >> (self.guest_bits + PAGE_SHIFT)) & Self::mask(self.hart_bits);
        let group = (addr >> self.group_shift) & Self::mask(self.group_bits);
        ((group << self.hart_bits) | hart) as u32
    }

    /// The guest-file number of an MSI address, and the address with it
    /// cleared (the page of file 0).
    pub fn split_guest(&self, addr: u64) -> (u32, u64) {
        let g = (addr >> PAGE_SHIFT) & Self::mask(self.guest_bits);
        (
            g as u32,
            addr & !(Self::mask(self.guest_bits) << PAGE_SHIFT),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEVEL_HIGH: u32 = aplic::SM_LEVEL_HIGH;
    const EDGE_RISE: u32 = aplic::SM_EDGE_RISE;

    fn target(hart: u32, eiid: u32) -> u32 {
        hart << 18 | eiid
    }

    /// Source 10, level high, enabled, to hart 1 as identity 33; domain on.
    fn uart() -> Aplic {
        let mut a = Aplic::new(96);
        a.write(aplic::SOURCECFG + 9 * 4, LEVEL_HIGH).unwrap();
        a.write(aplic::TARGET + 9 * 4, target(1, 33)).unwrap();
        a.write(aplic::SETIENUM, 10).unwrap();
        a.write(aplic::DOMAINCFG, aplic::DOMAINCFG_IE).unwrap();
        a
    }

    #[test]
    fn a_level_source_sends_an_msi_each_time_it_is_driven_high() {
        let mut a = uart();
        let msi = Msi {
            hart: 1,
            guest: 0,
            eiid: 33,
        };
        assert_eq!(a.set_line(10, true), Some(msi));
        // Driven high again: pending again, sent again (as Linux's KVM).
        assert_eq!(a.set_line(10, true), Some(msi));
        assert_eq!(a.set_line(10, false), None);
        // Pending cannot be set against a low level input.
        assert_eq!(a.write(aplic::SETIPNUM, 10), Some(vec![]));
        a.set_line(10, true);
        assert_eq!(a.write(aplic::SETIPNUM, 10), Some(vec![msi]));
    }

    #[test]
    fn an_edge_source_fires_on_the_rising_edge_only() {
        let mut a = Aplic::new(32);
        a.write(aplic::SOURCECFG + 4 * 4, EDGE_RISE).unwrap();
        a.write(aplic::TARGET + 4 * 4, target(0, 40)).unwrap();
        a.write(aplic::SETIENUM, 5).unwrap();
        // Domain off: the edge is kept pending.
        assert_eq!(a.set_line(5, true), None);
        assert_eq!(a.read(aplic::SETIP), Some(1 << 5));
        assert_eq!(a.set_line(5, true), None);
        let out = a.write(aplic::DOMAINCFG, aplic::DOMAINCFG_IE).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].eiid, 40);
        assert_eq!(a.read(aplic::SETIP), Some(0));
        assert_eq!(a.set_line(5, false), None);
    }

    #[test]
    fn the_domain_reads_msi_mode_and_unknown_offsets_are_not_ours() {
        let mut a = Aplic::new(8);
        assert_eq!(
            a.read(aplic::DOMAINCFG),
            Some(aplic::DOMAINCFG_RDONLY | aplic::DOMAINCFG_DM)
        );
        a.write(aplic::DOMAINCFG, 0xffff_ffff).unwrap();
        assert_eq!(
            a.read(aplic::DOMAINCFG),
            Some(aplic::DOMAINCFG_RDONLY | aplic::DOMAINCFG_DM | aplic::DOMAINCFG_IE)
        );
        assert_eq!(a.read(0x3ffc), None);
        assert_eq!(a.write(2, 0), None);
        // Past the last source.
        assert_eq!(a.read(aplic::SOURCECFG + 8 * 4), None);
    }

    #[test]
    fn genmsi_sends_to_the_hart_it_names() {
        let mut a = Aplic::new(8);
        let out = a.write(aplic::GENMSI, target(3, 7)).unwrap();
        assert_eq!(
            out,
            vec![Msi {
                hart: 3,
                guest: 0,
                eiid: 7
            }]
        );
    }

    #[test]
    fn an_inactive_source_cannot_be_enabled() {
        let mut a = Aplic::new(8);
        a.write(aplic::SETIENUM, 3).unwrap();
        assert_eq!(a.read(aplic::SETIE), Some(0));
        a.write(aplic::SOURCECFG + 2 * 4, LEVEL_HIGH).unwrap();
        a.write(aplic::SETIENUM, 3).unwrap();
        assert_eq!(a.read(aplic::SETIE), Some(1 << 3));
    }

    #[test]
    fn topei_is_the_lowest_enabled_pending_identity_under_the_threshold() {
        let mut f = ImsicFile::new(255);
        assert!(f.inject(70));
        assert!(f.inject(9));
        assert!(!f.inject(0));
        assert!(!f.inject(256));
        assert_eq!(f.topei(), 0);
        f.rmw(ISEL_EIE0, u64::MAX, u64::MAX).unwrap();
        f.rmw(ISEL_EIE0 + 2, u64::MAX, u64::MAX).unwrap();
        assert_eq!(f.topei(), 9 << 16 | 9);
        assert!(!f.ext_pending());
        f.rmw(ISEL_EIDELIVERY, 1, u64::MAX).unwrap();
        assert!(f.ext_pending());
        f.rmw(ISEL_EITHRESHOLD, 9, u64::MAX).unwrap();
        assert_eq!(f.topei(), 0);
        f.rmw(ISEL_EITHRESHOLD, 0, u64::MAX).unwrap();
        f.claim_top();
        assert_eq!(f.topei(), 70 << 16 | 70);
        f.claim_top();
        assert_eq!(f.topei(), 0);
        assert!(!f.ext_pending());
    }

    #[test]
    fn odd_and_missing_eix_registers_are_illegal_bit0_is_read_only() {
        let mut f = ImsicFile::new(63);
        assert_eq!(f.rmw(ISEL_EIP0 + 1, 0, 0), Err(IselError::Illegal));
        assert_eq!(f.rmw(ISEL_EIE0 + 2, 0, 0), Err(IselError::Illegal));
        assert_eq!(f.rmw(0x40, 0, 0), Err(IselError::Unknown));
        f.rmw(ISEL_EIE0, u64::MAX, u64::MAX).unwrap();
        assert_eq!(f.rmw(ISEL_EIE0, 0, 0), Ok(u64::MAX & !1));
        assert!(f.has(ISEL_EITHRESHOLD));
        assert!(!f.has(ISEL_EIP0 + 3));
    }

    #[test]
    fn layout_finds_hart_index_and_shared_base() {
        // QEMU virt, 2 harts, no guest files: S-level IMSICs at
        // 0x2800_0000 + hart * 4 KiB.
        let l = Layout {
            group_bits: 1,
            group_shift: 24,
            hart_bits: 1,
            guest_bits: 0,
        };
        assert_eq!(l.base_ppn(0x2800_0000), l.base_ppn(0x2800_1000));
        assert_eq!(l.hart_index(0x2800_0000), 0);
        assert_eq!(l.hart_index(0x2800_1000), 1);
        let g = Layout { guest_bits: 2, ..l };
        assert_eq!(g.split_guest(0x2800_6000), (2, 0x2800_4000));
    }
}
