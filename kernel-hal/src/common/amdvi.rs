//! AMD-Vi (the AMD I/O Virtualization Technology IOMMU), the part that is
//! arithmetic: what the firmware's IVRS table says, how device table
//! entries, commands and page-table entries are laid out, and the page
//! walk. The hardware half is `bare/arch/x86_64/amdvi.rs`.
//!
//! Layouts follow the AMD I/O Virtualization Technology (IOMMU)
//! Specification, order no. 48882. One device table of 65536 32-byte
//! entries, indexed by requester id, each passing its device through
//! untranslated or naming the root of its page table; a command ring to
//! invalidate what the unit caches; an event ring where it logs faults.

use alloc::vec::Vec;
use core::convert::TryInto;

use super::vtd::TableMem;
use crate::{HalError, HalResult, PhysAddr, PAGE_SIZE};

/// Where the IVHD and IVMD blocks start: the 36-byte header, IVinfo and
/// eight reserved bytes.
const IVRS_BLOCKS: usize = 48;

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn u64_at(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

/// One IOMMU, as its IVHD block describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ivhd {
    /// The block type it was read from (0x10, 0x11 or 0x40).
    pub kind: u8,
    pub segment: u16,
    /// Physical address of its registers.
    pub base: u64,
    /// The requester ids it translates, as inclusive ranges.
    pub devices: Vec<(u16, u16)>,
    /// Its device entries name an IOAPIC (a special entry, 0x48, of
    /// variety 1): the firmware's sign that the unit remaps interrupts.
    /// Linux too remaps none without one.
    pub ioapic: bool,
}

/// A memory region some devices keep reaching untranslated (IVMD with the
/// unity bit): `(first requester, last requester)`, inclusive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ivmd {
    pub devices: (u16, u16),
    pub start: u64,
    pub len: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Ivrs {
    pub units: Vec<Ivhd>,
    pub unity: Vec<Ivmd>,
}

/// A special device entry, and the variety of one that is an IOAPIC.
const SPECIAL: u8 = 0x48;
const SPECIAL_IOAPIC: u8 = 1;
/// An ACPI HID device entry: a device ACPI names by its _HID (an AMD UART or
/// GPIO controller, say) and the requester id it uses.
const ACPI_HID: u8 = 0xF0;
/// Where an ACPI HID entry keeps its UID length, and how long it is without
/// the UID: type, DeviceID, data setting, HID (8), CID (8), UID format, UID
/// length.
const ACPI_HID_UID_LEN: usize = 21;
const ACPI_HID_FIXED: usize = 22;

/// The requester ids an IVHD's device entries name, and in `ioapic` whether
/// one is an IOAPIC. Entries of a kind
/// this does not know are passed over by their size (4 bytes below 64, 8
/// below 128, 22 plus its UID for an ACPI HID entry, and a length byte for
/// the rest).
fn devices(mut e: &[u8], ioapic: &mut bool) -> Vec<(u16, u16)> {
    let mut out = Vec::new();
    let mut start: Option<u16> = None;
    while !e.is_empty() {
        let kind = e[0];
        let size = match kind {
            0..=63 => 4,
            64..=127 => 8,
            // Its byte 1 is the low byte of its DeviceID, not a length; the
            // length is the UID's, at byte 21 (AMD IOMMU spec 48882, "ACPI
            // HID device entry"; Linux `ivhd_entry_length`). Read from byte
            // 1, a device at 00:14.0 made the entry 160 bytes long and ended
            // the list there.
            ACPI_HID => match e.get(ACPI_HID_UID_LEN) {
                Some(&n) => ACPI_HID_FIXED + n as usize,
                None => break,
            },
            _ => match e.get(1) {
                Some(&n) if n as usize >= 2 => n as usize,
                _ => break,
            },
        };
        if e.len() < size {
            break;
        }
        let id = u16_at(e, 1).unwrap_or(0);
        if kind == SPECIAL && e[7] == SPECIAL_IOAPIC {
            *ioapic = true;
        }
        match kind {
            // Every device.
            1 => out.push((0, 0xffff)),
            // One device (also its alias and extended forms, and an ACPI
            // device, which Linux puts behind this unit by its DeviceID).
            2 | 66 | 70 | ACPI_HID => out.push((id, id)),
            // The start of a range.
            3 | 67 | 71 => start = Some(id),
            // Its end.
            4 => {
                if let Some(s) = start.take() {
                    if id >= s {
                        out.push((s, id));
                    }
                }
            }
            _ => {}
        }
        e = &e[size..];
    }
    out
}

/// Read an IVRS table. `None` when it is not one. Of the blocks that
/// describe the same unit (one of each type the firmware supports), the
/// newest type wins, up to 0x11; unknown blocks are passed over.
pub fn parse_ivrs(table: &[u8]) -> Option<Ivrs> {
    if !super::acpi_tables::table_is(table, b"IVRS") || table.len() < IVRS_BLOCKS {
        return None;
    }
    let mut ivrs = Ivrs::default();
    let mut at = IVRS_BLOCKS;
    while at + 4 <= table.len() {
        let kind = table[at];
        let len = u16_at(table, at + 2)? as usize;
        if len < 4 || at + len > table.len() {
            break;
        }
        let b = &table[at..at + len];
        match kind {
            0x10 | 0x11 | 0x40 if len >= 24 => {
                let entries = if kind == 0x10 { 24 } else { 40 };
                let mut ioapic = false;
                let unit = Ivhd {
                    kind,
                    base: u64_at(b, 8)?,
                    segment: u16_at(b, 16)?,
                    devices: devices(b.get(entries..).unwrap_or(&[]), &mut ioapic),
                    ioapic,
                };
                match ivrs.units.iter_mut().find(|u| u.base == unit.base) {
                    Some(old) => {
                        let ioapic = old.ioapic || unit.ioapic;
                        if old.kind < unit.kind && unit.kind <= 0x11 {
                            *old = unit;
                        }
                        old.ioapic = ioapic;
                    }
                    None => ivrs.units.push(unit),
                }
            }
            0x20..=0x22 if len >= 32 && b[1] & 1 != 0 => {
                let id = u16_at(b, 4)?;
                let devices = match kind {
                    0x20 => (0, 0xffff),
                    0x21 => (id, id),
                    _ => (id, u16_at(b, 6)?),
                };
                ivrs.unity.push(Ivmd {
                    devices,
                    start: u64_at(b, 16)?,
                    len: u64_at(b, 24)?,
                });
            }
            _ => {}
        }
        at += len;
    }
    Some(ivrs)
}

impl Ivrs {
    /// The unit that translates requester `rid` on `segment`.
    pub fn unit_for(&self, segment: u16, rid: u16) -> Option<usize> {
        self.units.iter().position(|u| {
            u.segment == segment && u.devices.iter().any(|&(lo, hi)| (lo..=hi).contains(&rid))
        })
    }

    /// The unity regions `rid` must keep reaching, in whole pages.
    pub fn reserved_for(&self, rid: u16) -> Vec<(PhysAddr, usize)> {
        self.unity
            .iter()
            .filter(|m| m.len > 0 && (m.devices.0..=m.devices.1).contains(&rid))
            .map(|m| {
                let start = m.start as usize & !(PAGE_SIZE - 1);
                let end = (m.start as usize + m.len as usize + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
                (start, end - start)
            })
            .collect()
    }
}

/// Register offsets.
pub mod reg {
    pub const DEVTAB: usize = 0x0000;
    pub const CMDBUF: usize = 0x0008;
    pub const EVTLOG: usize = 0x0010;
    pub const CONTROL: usize = 0x0018;
    pub const EXT_FEATURES: usize = 0x0030;
    pub const CMD_HEAD: usize = 0x2000;
    pub const CMD_TAIL: usize = 0x2008;
    pub const EVT_HEAD: usize = 0x2010;
    pub const EVT_TAIL: usize = 0x2018;
    pub const STATUS: usize = 0x2020;
}

/// Control register bits.
pub mod ctl {
    pub const IOMMU_EN: u64 = 1 << 0;
    pub const EVENT_LOG_EN: u64 = 1 << 2;
    pub const COHERENT: u64 = 1 << 10;
    pub const CMD_BUF_EN: u64 = 1 << 12;
}

/// The device table register for a table of 65536 entries (2 MiB) at
/// `base`.
pub fn devtab_register(base: PhysAddr) -> u64 {
    (base as u64 & 0x000f_ffff_ffff_f000) | 0x1ff
}

/// A ring base register: `base` and 2^`log2` 16-byte entries.
pub fn ring_register(base: PhysAddr, log2: u64) -> u64 {
    (base as u64 & 0x000f_ffff_ffff_f000) | log2 << 56
}

/// The paging mode (and table depth) every domain here uses: four levels,
/// 48-bit device addresses, which every AMD-Vi unit walks.
pub const LEVELS: usize = 4;
pub const ADDR_BITS: u32 = 48;

const DTE_V: u64 = 1 << 0;
const DTE_TV: u64 = 1 << 1;
const DTE_IR: u64 = 1 << 61;
const DTE_IW: u64 = 1 << 62;

/// A device table entry's first two qwords (the other two, interrupt
/// remapping, stay zero): pass-through.
pub fn dte_pass_through(did: u16) -> [u64; 2] {
    [DTE_V | DTE_TV | DTE_IR | DTE_IW, did as u64]
}

/// A device table entry that lets the device reach nothing: valid and
/// translated, with no table and neither read nor write allowed. Where a
/// device whose driver died is left, so it never gets every byte back.
pub fn dte_blocked(did: u16) -> [u64; 2] {
    [DTE_V | DTE_TV, did as u64]
}

/// The domain id the first two qwords of a device table entry name, `None`
/// for an entry not valid. What tells a domain going away whether the entry
/// is still its own: the device may have been given to another driver, and
/// another domain, while this one was still held somewhere.
pub fn dte_domain(dte: [u64; 2]) -> Option<u16> {
    (dte[0] & DTE_V != 0).then_some(dte[1] as u16)
}

/// The third qword of a device table entry: interrupts valid (IV), and
/// how they are handled (IntCtl, bits 61:60 of the qword).
const DTE_IV: u64 = 1 << 0;
const INTCTL_REMAPPED: u64 = 2 << 60;
/// Entries of an interrupt remapping table here: every index an MSI's data
/// can carry (bits 10:0), so whatever a device writes picks an entry of
/// this table and never memory past its end. The kernel's own MSIs carry
/// their vector, which picks the entry of that vector.
pub const IRT_ENTRIES: usize = 2048;
const IRT_LEN_LOG2: u64 = 11;
/// The table's frames: 2048 4-byte entries.
pub const IRT_FRAMES: usize = IRT_ENTRIES * 4 / PAGE_SIZE;

/// A device table entry's interrupt qword that drops every interrupt the
/// device sends (IntCtl 00b: target abort).
pub fn dte_no_interrupts() -> u64 {
    DTE_IV
}

/// A device table entry's interrupt qword that remaps the device's
/// interrupts through the table at `table` (128-byte aligned,
/// [`IRT_ENTRIES`] entries).
pub fn dte_interrupts(table: PhysAddr) -> u64 {
    DTE_IV | IRT_LEN_LOG2 << 1 | (table as u64 & 0x000f_ffff_ffff_ffc0) | INTCTL_REMAPPED
}

/// A 32-bit interrupt remapping table entry: fixed delivery of `vector` to
/// the APIC `dest`, physical mode.
pub fn irte(vector: u8, dest: u8) -> u32 {
    1 | (dest as u32) << 8 | (vector as u32) << 16
}

/// Have the unit forget what it cached of `rid`'s interrupt table.
pub fn cmd_invalidate_interrupts(rid: u16) -> [u32; 4] {
    [rid as u32, 5 << 28, 0, 0]
}

/// A device table entry that translates through the table at `root`.
pub fn dte_translate(root: PhysAddr, did: u16) -> [u64; 2] {
    [
        DTE_V
            | DTE_TV
            | (LEVELS as u64) << 9
            | (root as u64 & 0x000f_ffff_ffff_f000)
            | DTE_IR
            | DTE_IW,
        did as u64,
    ]
}

/// Commands, as four dwords.
pub fn cmd_completion_wait(store: PhysAddr, data: u64) -> [u32; 4] {
    [
        (store as u32 & !7) | 1,
        ((store as u64 >> 32) as u32 & 0xf_ffff) | 1 << 28,
        data as u32,
        (data >> 32) as u32,
    ]
}

pub fn cmd_invalidate_dte(rid: u16) -> [u32; 4] {
    [rid as u32, 2 << 28, 0, 0]
}

/// Invalidate every translation of domain `did`.
pub fn cmd_invalidate_domain(did: u16) -> [u32; 4] {
    [0, did as u32 | 3 << 28, 0xffff_f000 | 0b11, 0x7fff_ffff]
}

pub fn cmd_invalidate_all() -> [u32; 4] {
    [0, 8 << 28, 0, 0]
}

/// One event the unit logged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Event {
    pub code: u8,
    pub device: u16,
    pub flags: u16,
    pub address: u64,
}

pub fn decode_event(e: [u32; 4]) -> Event {
    Event {
        code: (e[1] >> 28) as u8,
        device: e[0] as u16,
        flags: ((e[1] >> 16) & 0xfff) as u16,
        address: e[2] as u64 | (e[3] as u64) << 32,
    }
}

/// The event code of a device's DMA to a page it has no right to.
pub const EVENT_IO_PAGE_FAULT: u8 = 2;

const PTE_PR: u64 = 1 << 0;
const PTE_IR: u64 = 1 << 61;
const PTE_IW: u64 = 1 << 62;
const PTE_ADDR: u64 = 0x000f_ffff_ffff_f000;

/// Leaf permissions.
pub const READ: u64 = PTE_IR;
pub const WRITE: u64 = PTE_IW;

fn index(iova: u64, level: usize) -> usize {
    ((iova >> (12 + 9 * (level - 1))) & 0x1ff) as usize
}

/// Map the 4 KiB page `iova` to `paddr` with `perms` (`READ`, `WRITE`).
pub fn map_page(
    mem: &mut impl TableMem,
    root: PhysAddr,
    iova: u64,
    paddr: u64,
    perms: u64,
) -> HalResult {
    let mut table = root;
    for level in (2..=LEVELS).rev() {
        let i = index(iova, level);
        let entry = mem.read(table, i);
        table = if entry & PTE_PR != 0 {
            (entry & PTE_ADDR) as PhysAddr
        } else {
            let next = mem.alloc().ok_or(HalError)?;
            mem.write(
                table,
                i,
                next as u64 | ((level - 1) as u64) << 9 | PTE_IR | PTE_IW | PTE_PR,
            );
            next
        };
    }
    mem.write(table, index(iova, 1), (paddr & PTE_ADDR) | perms | PTE_PR);
    Ok(())
}

pub fn unmap_page(mem: &mut impl TableMem, root: PhysAddr, iova: u64) {
    let mut table = root;
    for level in (2..=LEVELS).rev() {
        let entry = mem.read(table, index(iova, level));
        if entry & PTE_PR == 0 {
            return;
        }
        table = (entry & PTE_ADDR) as PhysAddr;
    }
    let i = index(iova, 1);
    if mem.read(table, i) != 0 {
        mem.write(table, i, 0);
    }
}

pub fn translate(mem: &impl TableMem, root: PhysAddr, iova: u64) -> Option<(u64, u64)> {
    let mut table = root;
    for level in (2..=LEVELS).rev() {
        let entry = mem.read(table, index(iova, level));
        if entry & PTE_PR == 0 || (entry >> 9) & 7 != (level - 1) as u64 {
            return None;
        }
        table = (entry & PTE_ADDR) as PhysAddr;
    }
    let leaf = mem.read(table, index(iova, 1));
    (leaf & PTE_PR != 0).then_some((leaf & PTE_ADDR, leaf & (PTE_IR | PTE_IW)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::{collections::BTreeMap, vec};

    fn seal(t: &mut [u8]) {
        t[9] = 0;
        let sum = t.iter().fold(0u8, |a, b| a.wrapping_add(*b));
        t[9] = 0u8.wrapping_sub(sum);
    }

    fn ivhd(kind: u8, base: u64, entries: &[u8]) -> Vec<u8> {
        let fixed = if kind == 0x10 { 24 } else { 40 };
        let mut b = vec![0u8; fixed];
        b[0] = kind;
        b[8..16].copy_from_slice(&base.to_le_bytes());
        b.extend_from_slice(entries);
        let len = b.len() as u16;
        b[2..4].copy_from_slice(&len.to_le_bytes());
        b
    }

    /// One unit described twice (types 0x10 and 0x11), two units on the
    /// segment by range, and a unity region for 00:14.0.
    fn sample() -> Vec<u8> {
        let mut t = vec![0u8; 48];
        t[..4].copy_from_slice(b"IVRS");
        // Unit A: 00:00.0 .. 00:1f.7 (start 3, end 4), plus 0x0300.
        let a = [3, 0x00, 0x00, 0, 4, 0xff, 0x00, 0, 2, 0x00, 0x03, 0];
        t.extend(ivhd(0x10, 0xfeb8_0000, &a));
        t.extend(ivhd(0x11, 0xfeb8_0000, &a));
        // Unit B: everything (select all), listed after A.
        t.extend(ivhd(0x11, 0xfeb9_0000, &[1, 0, 0, 0]));
        // An 8-byte special entry (IOAPIC) in a third block, passed over.
        t.extend(ivhd(0x40, 0xfeba_0000, &[72, 0, 0, 0, 0, 0, 0, 0]));
        // Unit B's IOAPIC, in a fourth block of the same unit.
        t.extend(ivhd(
            0x40,
            0xfeb9_0000,
            &[1, 0, 0, 0, 72, 0, 0, 0, 0, 0xa0, 0, 1],
        ));
        // IVMD type 0x21, unity, for 00:14.0 (rid 0x00a0).
        let mut m = vec![0u8; 32];
        m[0] = 0x21;
        m[1] = 1;
        m[2] = 32;
        m[4..6].copy_from_slice(&0x00a0u16.to_le_bytes());
        m[16..24].copy_from_slice(&0x9c00_0000u64.to_le_bytes());
        m[24..32].copy_from_slice(&0x1800u64.to_le_bytes());
        t.extend(m);
        let len = t.len() as u32;
        t[4..8].copy_from_slice(&len.to_le_bytes());
        seal(&mut t);
        t
    }

    #[test]
    fn an_ivrs_names_each_unit_once_with_its_devices() {
        let r = parse_ivrs(&sample()).unwrap();
        assert_eq!(r.units.len(), 3);
        assert_eq!(r.units[0].kind, 0x11, "the newer description of unit A");
        assert_eq!(r.units[0].devices, [(0, 0xff), (0x300, 0x300)]);
        assert_eq!(r.units[1].devices, [(0, 0xffff)]);
        assert!(r.units[2].devices.is_empty());
        assert!(!r.units[0].ioapic && !r.units[2].ioapic);
        assert!(r.units[1].ioapic, "named in another block of the same unit");
        assert_eq!(r.units[1].devices, [(0, 0xffff)]);
        assert_eq!(r.unity.len(), 1);
    }

    #[test]
    fn a_requester_goes_to_the_first_unit_that_names_it() {
        let r = parse_ivrs(&sample()).unwrap();
        assert_eq!(r.unit_for(0, 0x00a0), Some(0));
        assert_eq!(r.unit_for(0, 0x0300), Some(0));
        assert_eq!(r.unit_for(0, 0x0400), Some(1));
        assert_eq!(r.unit_for(1, 0x00a0), None);
    }

    #[test]
    fn a_unity_region_goes_with_its_device_in_whole_pages() {
        let r = parse_ivrs(&sample()).unwrap();
        assert_eq!(r.reserved_for(0x00a0), [(0x9c00_0000, 0x2000)]);
        assert!(r.reserved_for(0x00a1).is_empty());
    }

    /// An ACPI HID device entry (type 0xF0) is variable-length, but its length
    /// is not in byte 1, which is the low byte of its DeviceID: bytes 4..12
    /// are the HID, 12..20 the CID, byte 20 the UID format and byte 21 the
    /// UID length, and the entry is 22 bytes plus its UID (AMD IOMMU spec
    /// 48882, "ACPI HID device entry"; Linux `ivhd_entry_length`). Read from
    /// byte 1, an entry for devid 0x00a0 claimed to be 160 bytes long and
    /// ended the list, losing every entry after it.
    #[test]
    fn an_acpi_hid_entry_is_as_long_as_its_uid_says() {
        let mut t = vec![0u8; 48];
        t[..4].copy_from_slice(b"IVRS");
        let mut e = Vec::new();
        for uid_len in [0u8, 5] {
            let mut f0 = vec![0u8; 22];
            f0[0] = 0xF0;
            f0[1..3].copy_from_slice(&0x00a0u16.to_le_bytes());
            f0[4..12].copy_from_slice(b"AMDI0020");
            f0[20] = 2; // UID as a string
            f0[21] = uid_len;
            f0.extend((0..uid_len).map(|i| b'0' + i));
            e.extend(f0);
            // A select entry for 0x0300 right after it.
            e.extend([2, 0x00, 0x03, 0]);
        }
        // And one more for 0x0400 at the end of the list.
        e.extend([2, 0x00, 0x04, 0]);
        t.extend(ivhd(0x11, 0xfeb8_0000, &e));
        let len = t.len() as u32;
        t[4..8].copy_from_slice(&len.to_le_bytes());
        seal(&mut t);
        let r = parse_ivrs(&t).unwrap();
        assert_eq!(
            r.units[0].devices,
            [
                (0x00a0, 0x00a0),
                (0x300, 0x300),
                (0x00a0, 0x00a0),
                (0x300, 0x300),
                (0x400, 0x400)
            ]
        );
    }

    #[test]
    fn a_broken_ivrs_gives_what_came_before_the_break() {
        let mut t = sample();
        t[48 + 2] = 0xff;
        t[48 + 3] = 0xff;
        seal(&mut t);
        assert!(parse_ivrs(&t).unwrap().units.is_empty());
        let mut d = sample();
        d[..4].copy_from_slice(b"DMAR");
        seal(&mut d);
        assert!(parse_ivrs(&d).is_none());
    }

    #[test]
    fn entries_and_commands_are_laid_out_as_the_spec_says() {
        assert_eq!(devtab_register(0x1_2340_0000), 0x1_2340_01ff);
        assert_eq!(ring_register(0x5000, 8), 0x5000 | 8 << 56);
        assert_eq!(dte_pass_through(1), [0b11 | 3 << 61, 1]);
        assert_eq!(dte_blocked(7), [0b11, 7]);
        assert_eq!(dte_no_interrupts(), 1);
        assert_eq!(
            dte_interrupts(0x1234_5000),
            1 | 11 << 1 | 0x1234_5000 | 2 << 60
        );
        assert_eq!(irte(0x41, 3), 1 | 3 << 8 | 0x41 << 16);
        assert_eq!(cmd_invalidate_interrupts(0x0108), [0x0108, 5 << 28, 0, 0]);
        let t = dte_translate(0xabc_d000, 7);
        assert_eq!(t[0] >> 9 & 7, 4, "four levels");
        assert_eq!(t[0] & PTE_ADDR, 0xabc_d000);
        assert_eq!(t[1], 7);
        assert_eq!(
            cmd_completion_wait(0x1_2345_6788, 0xdead_beef_0000_0001),
            [0x2345_6789, 1 | 1 << 28, 1, 0xdead_beef]
        );
        assert_eq!(cmd_invalidate_dte(0x00a0), [0xa0, 2 << 28, 0, 0]);
        assert_eq!(cmd_invalidate_domain(5)[1], 5 | 3 << 28);
        let e = decode_event([0x0038, 2 << 28 | 0x020 << 16, 0x7654_3000, 0]);
        assert_eq!(
            e,
            Event {
                code: EVENT_IO_PAGE_FAULT,
                device: 0x38,
                flags: 0x20,
                address: 0x7654_3000
            }
        );
    }

    /// A domain going away reads the domain id back out of the entry to
    /// know whether it is still its own.
    #[test]
    fn the_device_table_entry_gives_back_the_domain_id_it_was_written_with() {
        assert_eq!(dte_domain(dte_translate(0xabc_d000, 7)), Some(7));
        assert_eq!(dte_domain(dte_translate(0xabc_d000, 0xfffe)), Some(0xfffe));
        assert_eq!(dte_domain(dte_blocked(1)), Some(1));
        assert_eq!(dte_domain(dte_pass_through(1)), Some(1));
        assert_eq!(dte_domain([0, 7]), None, "not valid");
    }

    #[derive(Default)]
    struct Mem {
        tables: BTreeMap<PhysAddr, [u64; 512]>,
        next: PhysAddr,
        /// Writes asked for, to tell «wrote a zero over a zero» from
        /// «wrote nothing»: a write of an entry costs a flush when the
        /// unit's walks are not coherent, so the two are not the same.
        writes: usize,
    }

    impl TableMem for Mem {
        fn alloc(&mut self) -> Option<PhysAddr> {
            self.next += PAGE_SIZE;
            self.tables.insert(self.next, [0; 512]);
            Some(self.next)
        }
        fn read(&self, table: PhysAddr, index: usize) -> u64 {
            self.tables[&table][index]
        }
        fn write(&mut self, table: PhysAddr, index: usize, value: u64) {
            self.writes += 1;
            self.tables.get_mut(&table).unwrap()[index] = value;
        }
    }

    /// Every number below is written out, never taken from the constant
    /// it measures.
    #[test]
    fn the_register_offsets_and_control_bits_are_where_the_spec_puts_them() {
        assert_eq!(reg::DEVTAB, 0x0000);
        assert_eq!(reg::CMDBUF, 0x0008);
        assert_eq!(reg::EVTLOG, 0x0010);
        assert_eq!(reg::CONTROL, 0x0018);
        assert_eq!(reg::EXT_FEATURES, 0x0030);
        assert_eq!(reg::CMD_HEAD, 0x2000);
        assert_eq!(reg::CMD_TAIL, 0x2008);
        assert_eq!(reg::EVT_HEAD, 0x2010);
        assert_eq!(reg::EVT_TAIL, 0x2018);
        assert_eq!(reg::STATUS, 0x2020);
        assert_eq!(ctl::IOMMU_EN, 1);
        assert_eq!(ctl::EVENT_LOG_EN, 0x4);
        assert_eq!(ctl::COHERENT, 0x400);
        assert_eq!(ctl::CMD_BUF_EN, 0x1000);
        // Four levels of 48-bit device addresses, and an interrupt table
        // of every index an MSI's data can carry.
        assert_eq!(LEVELS, 4);
        assert_eq!(ADDR_BITS, 48);
        assert_eq!(IRT_ENTRIES, 2048);
        assert_eq!(IRT_FRAMES, 2, "2048 four-byte entries");
        assert_eq!(READ, 1 << 61, "IR");
        assert_eq!(WRITE, 1 << 62, "IW");
        // A ring base register holds no bits below the page it names.
        assert_eq!(ring_register(0x5100, 8), 0x0800_0000_0000_5000);
    }

    /// Each command, as the ring takes it: a drain or a size bit lost here
    /// leaves the unit answering out of a cache the kernel believes it has
    /// already emptied.
    #[test]
    fn the_commands_say_what_they_invalidate() {
        // The store address is eight-byte aligned, and its high half is
        // twenty bits wide.
        assert_eq!(
            cmd_completion_wait(0xa_bcde_f012_345f, 0x1122_3344_5566_7788),
            [0xf012_3459, 0xa_bcde | 1 << 28, 0x5566_7788, 0x1122_3344]
        );
        assert_eq!(cmd_invalidate_dte(0x00a0), [0xa0, 0x2000_0000, 0, 0]);
        // Every address of the domain: S set, address all ones.
        assert_eq!(
            cmd_invalidate_domain(5),
            [0, 5 | 0x3000_0000, 0xffff_f003, 0x7fff_ffff]
        );
        assert_eq!(cmd_invalidate_all(), [0, 0x8000_0000, 0, 0]);
        assert_eq!(
            cmd_invalidate_interrupts(0x0108),
            [0x0108, 0x5000_0000, 0, 0]
        );
        // The flags of an event are twelve bits wide.
        let e = decode_event([0x0038, 2 << 28 | 0xabc << 16, 0x7654_3000, 0x9]);
        assert_eq!((e.code, e.device, e.flags), (2, 0x38, 0xabc));
        assert_eq!(e.address, 0x9_7654_3000);
    }

    /// A device table entry is read back by its *valid* bit, not by the
    /// translation bit next to it: a pass-through entry and a blocked one
    /// both belong to their domain, and neither is translated through a
    /// table.
    #[test]
    fn an_entry_is_read_back_by_its_valid_bit() {
        assert_eq!(dte_domain([1 << 1, 7]), None, "translated but not valid");
        assert_eq!(dte_domain([1, 7]), Some(7), "valid, nothing else");
        // The root of the table holds no bits below the page it names, and
        // the device may both read and write through it.
        let t = dte_translate(0xabc_d100, 7);
        assert_eq!(t[0] & 0x000f_ffff_ffff_f000, 0xabc_d000);
        assert_eq!(t[0] & 1 << 8, 0, "bit 8 is not part of the root");
        assert_ne!(t[0] & 1 << 61, 0, "IR");
        assert_ne!(t[0] & 1 << 62, 0, "IW");
        // A blocked device reads and writes nothing at all.
        assert_eq!(dte_blocked(7)[0] & (1 << 61 | 1 << 62), 0);
    }

    /// Each block type keeps its device entries at its own offset, and its
    /// segment in bytes 16 and 17: a block read at the other type's offset
    /// loses every device it names, and the unit translates nothing.
    #[test]
    fn each_block_type_keeps_its_entries_and_its_segment_where_they_belong() {
        let mut t = vec![0u8; 48];
        t[..4].copy_from_slice(b"IVRS");
        // A type 0x10 unit on segment 0, naming 0x0100 only.
        let mut a = ivhd(0x10, 0xfeb8_0000, &[2, 0x00, 0x01, 0]);
        a[16..18].copy_from_slice(&0u16.to_le_bytes());
        t.extend(a);
        // A type 0x11 unit on segment 2, naming 0x0200 only. Its bytes
        // 24..40 are the unit's extended feature register and reserved
        // words, not device entries: read as entries, this EFR's first
        // byte is a «select all» and the unit would claim every requester
        // id on the segment.
        let mut b = ivhd(0x11, 0xfeb9_0000, &[2, 0x00, 0x02, 0]);
        b[16..18].copy_from_slice(&2u16.to_le_bytes());
        b[24..32].copy_from_slice(&1u64.to_le_bytes());
        t.extend(b);
        // A type 0x11 block too short to hold even its own fixed part.
        t.extend([0x11, 0, 16, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        let len = t.len() as u32;
        t[4..8].copy_from_slice(&len.to_le_bytes());
        seal(&mut t);
        let r = parse_ivrs(&t).unwrap();
        assert_eq!(r.units.len(), 2, "the short block is not a unit");
        assert_eq!(r.units[0].devices, [(0x100, 0x100)]);
        assert_eq!(r.units[1].devices, [(0x200, 0x200)]);
        assert_eq!((r.units[0].segment, r.units[1].segment), (0, 2));
        assert_eq!(r.unit_for(0, 0x0100), Some(0));
        assert_eq!(r.unit_for(2, 0x0200), Some(1));
        assert_eq!(r.unit_for(0, 0x0200), None, "segment 2 is not segment 0");
    }

    /// Of the blocks describing one unit the newest type wins, up to 0x11:
    /// an older block arriving later does not take the newer one's place,
    /// and a type 0x40 block never does. Whichever wins, an IOAPIC named
    /// in any of them is named for the unit.
    #[test]
    fn the_newest_block_of_a_unit_wins_and_keeps_its_ioapic() {
        for (second, keeps) in [(0x10u8, [(0x200u16, 0x200u16)]), (0x40, [(0x200, 0x200)])] {
            let mut t = vec![0u8; 48];
            t[..4].copy_from_slice(b"IVRS");
            // The winning 0x11 block, with an IOAPIC among its entries.
            t.extend(ivhd(
                0x11,
                0xfeb8_0000,
                &[2, 0x00, 0x02, 0, 72, 0, 0, 0, 0, 0, 0, 1],
            ));
            // An older (or newer-but-0x40) block of the same unit, with
            // other devices and no IOAPIC.
            t.extend(ivhd(second, 0xfeb8_0000, &[2, 0x00, 0x09, 0]));
            let len = t.len() as u32;
            t[4..8].copy_from_slice(&len.to_le_bytes());
            seal(&mut t);
            let r = parse_ivrs(&t).unwrap();
            assert_eq!(r.units.len(), 1, "one unit, {second:#x}");
            assert_eq!(r.units[0].kind, 0x11, "{second:#x}");
            assert_eq!(r.units[0].devices, keeps, "{second:#x}");
            assert!(r.units[0].ioapic, "ioapic, {:#x}", second);
        }
        // And the other way round: the IOAPIC named in the older block
        // survives the newer one taking its place.
        let mut t = vec![0u8; 48];
        t[..4].copy_from_slice(b"IVRS");
        t.extend(ivhd(
            0x10,
            0xfeb8_0000,
            &[2, 0x00, 0x09, 0, 72, 0, 0, 0, 0, 0, 0, 1],
        ));
        t.extend(ivhd(0x11, 0xfeb8_0000, &[2, 0x00, 0x02, 0]));
        let len = t.len() as u32;
        t[4..8].copy_from_slice(&len.to_le_bytes());
        seal(&mut t);
        let r = parse_ivrs(&t).unwrap();
        assert_eq!(r.units[0].kind, 0x11);
        assert_eq!(r.units[0].devices, [(0x200, 0x200)]);
        assert!(r.units[0].ioapic, "named in the block that lost the place");
    }

    /// An IVMD without the unity bit is not a region a device keeps
    /// reaching: taking it for one leaves a hole in every domain of it.
    /// Nor is one of no length.
    #[test]
    fn an_ivmd_is_a_unity_region_only_with_the_unity_bit_and_a_length() {
        fn ivmd(flags: u8, start: u64, len: u64) -> Vec<u8> {
            let mut m = vec![0u8; 32];
            m[0] = 0x21;
            m[1] = flags;
            m[2] = 32;
            m[4..6].copy_from_slice(&0x00a0u16.to_le_bytes());
            m[16..24].copy_from_slice(&start.to_le_bytes());
            m[24..32].copy_from_slice(&len.to_le_bytes());
            m
        }
        let mut t = vec![0u8; 48];
        t[..4].copy_from_slice(b"IVRS");
        // Unity bit clear: not a region.
        t.extend(ivmd(0, 0x8000_0000, 0x1000));
        // Unity bit set but no length: not a region either.
        t.extend(ivmd(1, 0x9000_0000, 0));
        // And one that straddles two pages by its own start, not by the
        // page its start falls in: 0x9c000f00 + 0x200 reaches into the
        // second page.
        t.extend(ivmd(1, 0x9c00_0f00, 0x200));
        let len = t.len() as u32;
        t[4..8].copy_from_slice(&len.to_le_bytes());
        seal(&mut t);
        let r = parse_ivrs(&t).unwrap();
        assert_eq!(r.unity.len(), 2, "the one with no unity bit is not one");
        assert_eq!(r.reserved_for(0x00a0), [(0x9c00_0000, 0x2000)]);
    }

    /// A device entry is as long as its kind says: four bytes below 64 and
    /// eight from 64 up. Walking by the wrong length desynchronises the
    /// list, and every entry after it names a device at random.
    #[test]
    fn a_device_entry_is_as_long_as_its_kind_says() {
        let mut t = vec![0u8; 48];
        t[..4].copy_from_slice(b"IVRS");
        let e = [
            // Alias select (66), eight bytes: names 0x0100.
            66, 0x00, 0x01, 0, 0, 0, 0, 0, //
            // Extended select (70), eight bytes: names 0x0200.
            70, 0x00, 0x02, 0, 0, 0, 0, 0, //
            // Extended range start (71) and its end: 0x0300..=0x03ff.
            71, 0x00, 0x03, 0, 0, 0, 0, 0, //
            4, 0xff, 0x03, 0, //
            // A four-byte select at the end: 0x0400.
            2, 0x00, 0x04, 0,
        ];
        t.extend(ivhd(0x11, 0xfeb8_0000, &e));
        let len = t.len() as u32;
        t[4..8].copy_from_slice(&len.to_le_bytes());
        seal(&mut t);
        let r = parse_ivrs(&t).unwrap();
        assert_eq!(
            r.units[0].devices,
            [
                (0x100, 0x100),
                (0x200, 0x200),
                (0x300, 0x3ff),
                (0x400, 0x400)
            ]
        );
    }

    /// An entry the list is too short to hold is dropped, not read past
    /// the end; a range end below its start is not a range; and a range
    /// start is spent by the first end that follows it, so a second end
    /// does not open the range again.
    #[test]
    fn a_half_entry_a_backwards_range_and_a_spent_range_start() {
        fn devices_of(e: &[u8]) -> Vec<(u16, u16)> {
            let mut t = vec![0u8; 48];
            t[..4].copy_from_slice(b"IVRS");
            t.extend(ivhd(0x11, 0xfeb8_0000, e));
            let len = t.len() as u32;
            t[4..8].copy_from_slice(&len.to_le_bytes());
            seal(&mut t);
            parse_ivrs(&t).unwrap().units[0].devices.clone()
        }
        // A select for 0x0100, then four bytes of an eight-byte entry.
        assert_eq!(
            devices_of(&[2, 0x00, 0x01, 0, 66, 0x00, 0x02, 0]),
            [(0x100, 0x100)]
        );
        // A range whose end is below its start is no range.
        assert_eq!(
            devices_of(&[3, 0x00, 0x03, 0, 4, 0xff, 0x02, 0, 2, 0x00, 0x01, 0]),
            [(0x100, 0x100)]
        );
        // One start, two ends: only the first closes a range.
        assert_eq!(
            devices_of(&[3, 0x00, 0x03, 0, 4, 0xff, 0x03, 0, 4, 0xff, 0x04, 0]),
            [(0x300, 0x3ff)]
        );
        // An entry of an unknown kind whose length byte is below its own
        // header ends the list, instead of walking the list out of step.
        assert!(devices_of(&[200, 1, 0, 0, 1, 0, 0, 0]).is_empty());
    }

    /// Two addresses that differ only in bit 8 of a table index are two
    /// slots, not one.
    #[test]
    fn two_addresses_an_index_bit_apart_are_two_slots() {
        let mut mem = Mem::default();
        let root = mem.alloc().unwrap();
        map_page(&mut mem, root, 0x1000, 0xaaaa_1000, READ).unwrap();
        map_page(&mut mem, root, 0x101000, 0xbbbb_b000, READ).unwrap();
        assert_eq!(translate(&mem, root, 0x1000), Some((0xaaaa_1000, READ)));
        assert_eq!(translate(&mem, root, 0x101000), Some((0xbbbb_b000, READ)));
    }

    /// A leaf holds the frame and the permissions and nothing of what the
    /// caller passed below bit 12; the tables on the way let the device
    /// both read and write through them.
    #[test]
    fn a_leaf_keeps_the_frame_and_the_tables_on_the_way_allow_both() {
        let mut mem = Mem::default();
        let root = mem.alloc().unwrap();
        map_page(&mut mem, root, 0x1000, 0x7_1234_5e02, READ).unwrap();
        assert_eq!(translate(&mem, root, 0x1000), Some((0x7_1234_5000, READ)));
        // The leaf's own level count is zero and nothing of the frame's
        // low bits is in it: the last table allocated is the leaf's.
        let leaf = mem.next;
        assert_eq!(mem.read(leaf, index(0x1000, 1)) & 0xffe, 0);
        assert_ne!(
            mem.read(root, 0) & 1 << 62,
            0,
            "the root's entry allows writes"
        );
    }

    /// A table entry on the way says how many levels are left under it,
    /// and the walk checks it: an entry whose count does not match where
    /// it was found is not a table of this walk, and following it reads
    /// somebody else's frame as a page table.
    #[test]
    fn an_entry_whose_level_count_is_wrong_is_not_followed() {
        let mut mem = Mem::default();
        let root = mem.alloc().unwrap();
        map_page(&mut mem, root, 0x1000, 0xaaaa_1000, READ).unwrap();
        let good = mem.read(root, 0);
        assert_eq!((good >> 9) & 7, 3, "three levels left under the root");
        // Another subtree, with a different page under the same address,
        // so that following the bad entry answers something else instead
        // of the same thing.
        let other_root = mem.alloc().unwrap();
        map_page(&mut mem, other_root, 0x1000, 0xcccc_c000, READ).unwrap();
        let other = mem.read(other_root, 0);
        // A count one short: not this walk's table.
        mem.write(root, 0, (other & !(7 << 9)) | 2 << 9);
        assert_eq!(translate(&mem, root, 0x1000), None, "a count one short");
        // And a count of seven, which a three-bit field holds and a
        // two-bit one would read as the three this level wants.
        mem.write(root, 0, (other & !(7 << 9)) | 7 << 9);
        assert_eq!(translate(&mem, root, 0x1000), None, "a count of seven");
        // And an entry that is not present is not a table either, however
        // well its bits read as a count: a frame nobody has mapped can
        // hold anything.
        mem.write(root, 0, other & !1);
        assert_eq!(translate(&mem, root, 0x1000), None, "not present");
        // With the count the level wants, it is followed.
        mem.write(root, 0, other);
        assert_eq!(translate(&mem, root, 0x1000), Some((0xcccc_c000, READ)));
        mem.write(root, 0, good);
        assert_eq!(translate(&mem, root, 0x1000), Some((0xaaaa_1000, READ)));
    }

    /// Unmapping what is not mapped writes nothing: a write of an entry
    /// costs a flush when the unit's walks are not coherent, and a frame
    /// that is not a table of this domain is not its to read.
    #[test]
    fn unmapping_what_is_not_mapped_writes_nothing() {
        let mut mem = Mem::default();
        let root = mem.alloc().unwrap();
        map_page(&mut mem, root, 0x1000, 0x1000, READ).unwrap();
        let writes = mem.writes;
        unmap_page(&mut mem, root, 0x2000);
        assert_eq!(mem.writes, writes, "wrote a zero over a zero");
        unmap_page(&mut mem, root, 0x40_0000_0000);
        assert_eq!(mem.writes, writes);
        assert_eq!(translate(&mem, root, 0x1000), Some((0x1000, READ)));
    }

    /// A block that declares no length at all does not advance the walk:
    /// without the guard the parse never returns, which is the one fault a
    /// table from firmware can inflict on boot that no later check undoes.
    #[test]
    fn a_block_with_no_length_ends_the_walk_instead_of_spinning() {
        let mut t = vec![0u8; 48];
        t[..4].copy_from_slice(b"IVRS");
        t.extend(ivhd(0x11, 0xfeb8_0000, &[2, 0x00, 0x02, 0]));
        t.extend([0x40, 0, 0, 0]);
        let len = t.len() as u32;
        t[4..8].copy_from_slice(&len.to_le_bytes());
        seal(&mut t);
        assert_eq!(parse_ivrs(&t).unwrap().units.len(), 1);
    }

    #[test]
    fn a_mapped_page_translates_to_itself_with_its_next_levels_right() {
        let mut mem = Mem::default();
        let root = mem.alloc().unwrap();
        let page = 0x7_1234_5000u64;
        map_page(&mut mem, root, page, page, READ).unwrap();
        assert_eq!(translate(&mem, root, page), Some((page, READ)));
        map_page(&mut mem, root, page, page, READ | WRITE).unwrap();
        assert_eq!(translate(&mem, root, page), Some((page, READ | WRITE)));
        assert_eq!(translate(&mem, root, page + 0x1000), None);
        assert_eq!(mem.tables.len(), LEVELS);
        unmap_page(&mut mem, root, page);
        assert_eq!(translate(&mem, root, page), None);
    }
}
