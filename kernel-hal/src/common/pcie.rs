//! What a claimed PCIe function may still do behind the IOMMU's back, and
//! how it is stopped: the arithmetic half (the MCFG table, the extended
//! capability list, the bits). The hardware half is
//! `bare/arch/x86_64/pcie.rs`.
//!
//! A domain of its own limits what a function's DMA reaches. Three PCIe
//! features could still go around it:
//!
//! - **Peer-to-peer.** A switch or a root port may route a request whose
//!   address is another function's BAR straight there, never up to the
//!   IOMMU. Access Control Services (ACS) on every port above the function
//!   send such requests upstream instead (source validation, request and
//!   completion redirect, upstream forwarding), where the IOMMU sees them.
//! - **Address translation (ATS) and page requests (PRI).** With ATS the
//!   function asks for translations and caches them, then sends requests
//!   already translated; PRI lets it ask for pages to be made present. The
//!   kernel uses neither: both are turned off.
//! - **PASID.** Requests tagged with a process address space id reach
//!   tables this kernel never sets up. Off too.
//!
//! The driver in a process reaches none of these registers: it has no
//! access to configuration space, so what is turned off here stays off.

use alloc::vec::Vec;
use core::convert::TryInto;

use crate::PhysAddr;

/// One ECAM window of the MCFG table: configuration space of `start_bus`
/// to `end_bus` of `segment`, 4 KiB per function.
///
/// `base` is where bus **0** of the segment would be, whatever `start_bus`
/// is: the PCI Firmware Specification (3.x, MCFG table, "Base Address")
/// gives the ECAM base of the segment, and a window starting at bus N has
/// its first page N MiB above it. Linux reads it the same way
/// (`PCI_MMCFG_BUS_OFFSET(bus)` added to `cfg->address` for the absolute
/// bus number, the start bus only bounding the range).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ecam {
    pub base: PhysAddr,
    pub segment: u16,
    pub start_bus: u8,
    pub end_bus: u8,
}

impl Ecam {
    /// The physical address of the configuration page of `bus:dev.func`,
    /// when this window covers it.
    pub fn function(&self, segment: u16, bus: u8, dev: u8, func: u8) -> Option<PhysAddr> {
        if segment != self.segment
            || bus < self.start_bus
            || bus > self.end_bus
            || dev > 31
            || func > 7
        {
            return None;
        }
        // Relative to bus 0, not to `start_bus`: see the type's doc.
        let at = (bus as usize) << 20 | (dev as usize) << 15 | (func as usize) << 12;
        Some(self.base + at)
    }
}

/// Where the MCFG entries start: the header and 8 reserved bytes.
const MCFG_ENTRIES: usize = 44;
const MCFG_ENTRY_LEN: usize = 16;

/// Read an MCFG table. `None` when it is not one.
pub fn parse_mcfg(table: &[u8]) -> Option<Vec<Ecam>> {
    if !super::acpi_tables::table_is(table, b"MCFG") || table.len() < MCFG_ENTRIES {
        return None;
    }
    Some(
        table[MCFG_ENTRIES..]
            .chunks(MCFG_ENTRY_LEN)
            .filter(|e| e.len() == MCFG_ENTRY_LEN)
            .map(|e| Ecam {
                base: u64::from_le_bytes(e[..8].try_into().unwrap()) as PhysAddr,
                segment: u16::from_le_bytes([e[8], e[9]]),
                start_bus: e[10],
                end_bus: e[11],
            })
            .filter(|e| e.base != 0 && e.end_bus >= e.start_bus)
            .collect(),
    )
}

/// The ECAM window that covers `bus` of `segment`.
pub fn window_for(windows: &[Ecam], segment: u16, bus: u8) -> Option<&Ecam> {
    windows
        .iter()
        .find(|w| w.segment == segment && (w.start_bus..=w.end_bus).contains(&bus))
}

/// The bridges from a root bus down to `bus`, top first, given `walk(root)`:
/// the path a walk down from `root` finds, or `None` when it does not end at
/// `bus`.
///
/// A machine may have more than one root bus: one per socket, or per I/O
/// die (EPYC, Threadripper, multi-socket Xeon), each with no bridge above
/// it. A device under a root other than bus 0 used to be looked for from
/// bus 0 alone, found under no bridge, and so given no ACS above it and no
/// conventional-bridge alias. Each candidate at or below `bus` (a bus's
/// ancestors all have smaller numbers) is walked from, and the longest path
/// that arrives wins: a walk from a bus partway down the real path arrives
/// too, with the bridges above it missing.
pub fn path_from_roots<P>(
    roots: &[u8],
    bus: u8,
    mut walk: impl FnMut(u8) -> Option<Vec<P>>,
) -> Vec<P> {
    let mut best: Option<Vec<P>> = None;
    for &root in roots.iter().filter(|&&r| r <= bus) {
        if let Some(path) = walk(root) {
            if best.as_ref().is_none_or(|b| path.len() > b.len()) {
                best = Some(path);
            }
        }
    }
    best.unwrap_or_default()
}

/// One function's 4 KiB of configuration space.
pub trait Config {
    fn read32(&self, offset: u16) -> u32;
    fn read16(&self, offset: u16) -> u16 {
        (self.read32(offset & !3) >> ((offset & 2) * 8)) as u16
    }
    fn write16(&mut self, offset: u16, value: u16);
}

/// Extended capability ids (PCIe 5.0 §7.6).
pub const CAP_ACS: u16 = 0x0d;
pub const CAP_ATS: u16 = 0x0f;
pub const CAP_PRI: u16 = 0x13;
pub const CAP_PASID: u16 = 0x1b;

/// Where the extended capability list starts.
const EXT_START: u16 = 0x100;
/// More than this many entries is a loop: 4 KiB of 4-byte headers, less
/// the legacy 256 bytes.
const EXT_MAX: usize = (4096 - 256) / 4;

/// The offset of each extended capability, with its id, in list order.
pub fn ext_caps(cfg: &impl Config) -> Vec<(u16, u16)> {
    let mut out = Vec::new();
    let mut at = EXT_START;
    for _ in 0..EXT_MAX {
        let header = cfg.read32(at);
        if header == 0 || header == u32::MAX {
            break;
        }
        out.push((header as u16, at));
        let next = (header >> 20) as u16 & !3;
        if next < EXT_START || next <= at {
            break;
        }
        at = next;
    }
    out
}

fn find(cfg: &impl Config, id: u16) -> Option<u16> {
    ext_caps(cfg)
        .into_iter()
        .find(|&(cap, _)| cap == id)
        .map(|(_, at)| at)
}

/// ACS control bits (§7.7.8).
pub mod acs {
    /// Source validation: a request must carry a requester id below the port.
    pub const SV: u16 = 1 << 0;
    /// Translation blocking: requests marked translated are refused.
    pub const TB: u16 = 1 << 1;
    /// P2P request redirect.
    pub const RR: u16 = 1 << 2;
    /// P2P completion redirect.
    pub const CR: u16 = 1 << 3;
    /// Upstream forwarding.
    pub const UF: u16 = 1 << 4;
    /// What a port above a claimed function is given, where it has it. TB
    /// too: ATS is off, so a translated request is never legitimate.
    pub const WANTED: u16 = SV | TB | RR | CR | UF;
}

/// Turn on, in a port's ACS capability, every bit of [`acs::WANTED`] the
/// port implements. The bits now on, or `None` when it has no ACS.
pub fn enable_acs(cfg: &mut impl Config) -> Option<u16> {
    let at = find(cfg, CAP_ACS)?;
    let implemented = cfg.read16(at + 4);
    let control = cfg.read16(at + 6);
    let wanted = control | (implemented & acs::WANTED);
    if wanted != control {
        cfg.write16(at + 6, wanted);
    }
    Some(cfg.read16(at + 6) & acs::WANTED)
}

/// What [`quiet_translation`] found on: each was turned off.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Quieted {
    pub ats: bool,
    pub pri: bool,
    pub pasid: bool,
}

const ATS_ENABLE: u16 = 1 << 15;
const PRI_ENABLE: u16 = 1 << 0;
const PASID_ENABLE: u16 = 1 << 0;

/// Turn off ATS, PRI and PASID on a function. What was on before.
pub fn quiet_translation(cfg: &mut impl Config) -> Quieted {
    let mut q = Quieted::default();
    for (id, at) in ext_caps(cfg) {
        let (control, bit, flag) = match id {
            CAP_ATS => (at + 6, ATS_ENABLE, &mut q.ats),
            CAP_PRI => (at + 4, PRI_ENABLE, &mut q.pri),
            CAP_PASID => (at + 6, PASID_ENABLE, &mut q.pasid),
            _ => continue,
        };
        let value = cfg.read16(control);
        if value & bit != 0 {
            cfg.write16(control, value & !bit);
            *flag = true;
        }
    }
    q
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A function's configuration space as plain bytes, and the writes
    /// asked for: a write to configuration space is a bus transaction, so
    /// «wrote back what was there» and «wrote nothing» are not the same.
    struct Fake([u8; 4096], usize);

    impl Config for Fake {
        fn read32(&self, o: u16) -> u32 {
            let o = o as usize;
            u32::from_le_bytes(self.0[o..o + 4].try_into().unwrap())
        }
        fn write16(&mut self, o: u16, v: u16) {
            let o = o as usize;
            self.1 += 1;
            self.0[o..o + 2].copy_from_slice(&v.to_le_bytes());
        }
    }

    impl Fake {
        fn cap(&mut self, at: u16, id: u16, next: u16) {
            let h = id as u32 | 1 << 16 | (next as u32) << 20;
            let o = at as usize;
            self.0[o..o + 4].copy_from_slice(&h.to_le_bytes());
        }
        fn w16(&mut self, at: u16, v: u16) {
            self.write16(at, v);
        }
    }

    fn device() -> Fake {
        let mut f = Fake([0; 4096], 0);
        f.cap(0x100, 0x01, 0x150); // AER
        f.cap(0x150, CAP_ATS, 0x160);
        f.w16(0x156, ATS_ENABLE | 0x1f);
        f.cap(0x160, CAP_PRI, 0x180);
        f.w16(0x164, PRI_ENABLE);
        f.cap(0x180, CAP_PASID, 0x1a0);
        f.w16(0x186, PASID_ENABLE | 1 << 1);
        f.cap(0x1a0, CAP_ACS, 0);
        f.w16(0x1a4, acs::SV | acs::RR | acs::CR | acs::UF | 1 << 6);
        f
    }

    #[test]
    fn the_list_is_walked_in_order_and_a_loop_ends_it() {
        let f = device();
        let ids: Vec<u16> = ext_caps(&f).iter().map(|c| c.0).collect();
        assert_eq!(ids, [0x01, CAP_ATS, CAP_PRI, CAP_PASID, CAP_ACS]);
        let mut looped = Fake([0; 4096], 0);
        looped.cap(0x100, 0x01, 0x140);
        looped.cap(0x140, CAP_ACS, 0x100);
        assert_eq!(ext_caps(&looped).len(), 2);
        assert!(ext_caps(&Fake([0xff; 4096], 0)).is_empty());
    }

    #[test]
    fn translation_features_are_turned_off_and_nothing_else() {
        let mut f = device();
        let q = quiet_translation(&mut f);
        assert_eq!(
            q,
            Quieted {
                ats: true,
                pri: true,
                pasid: true
            }
        );
        assert_eq!(f.read16(0x156), 0x1f);
        assert_eq!(f.read16(0x164), 0);
        assert_eq!(f.read16(0x186), 1 << 1);
        assert_eq!(quiet_translation(&mut f), Quieted::default());
    }

    #[test]
    fn acs_gets_what_the_port_implements_of_what_is_wanted() {
        let mut f = device();
        assert_eq!(
            enable_acs(&mut f),
            Some(acs::SV | acs::RR | acs::CR | acs::UF)
        );
        assert_eq!(f.read16(0x1a6), acs::SV | acs::RR | acs::CR | acs::UF);
        assert_eq!(enable_acs(&mut Fake([0; 4096], 0)), None);
    }

    fn seal(t: &mut [u8]) {
        t[9] = 0;
        let sum = t.iter().fold(0u8, |a, b| a.wrapping_add(*b));
        t[9] = 0u8.wrapping_sub(sum);
    }

    #[test]
    fn an_mcfg_gives_its_windows_and_their_function_pages() {
        let mut t = alloc::vec![0u8; MCFG_ENTRIES + 2 * MCFG_ENTRY_LEN];
        t[..4].copy_from_slice(b"MCFG");
        let len = t.len() as u32;
        t[4..8].copy_from_slice(&len.to_le_bytes());
        t[44..52].copy_from_slice(&0xb000_0000u64.to_le_bytes());
        t[54] = 0;
        t[55] = 0xff;
        // An empty entry is dropped.
        seal(&mut t);
        let w = parse_mcfg(&t).unwrap();
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].function(0, 0, 3, 0), Some(0xb000_0000 + (3 << 15)));
        assert_eq!(
            w[0].function(0, 2, 1, 7),
            Some(0xb000_0000 + (2 << 20) + (1 << 15) + (7 << 12))
        );
        assert_eq!(w[0].function(1, 0, 0, 0), None);
        assert_eq!(window_for(&w, 0, 5), Some(&w[0]));
        t[0] = b'X';
        assert!(parse_mcfg(&t).is_none());
    }

    /// A two-root machine: bus 0 with a root port to bus 1, and a second
    /// root, bus 0x40, with a root port to 0x41 and a switch below it to
    /// 0x43. A walk is the bridges from `from` to `to` in this tree.
    fn two_roots(from: u8, to: u8) -> Option<Vec<u8>> {
        // (bridge's own bus, the bus it leads to)
        let bridges = [(0x00, 0x01), (0x40, 0x41), (0x41, 0x42), (0x42, 0x43)];
        let mut at = from;
        let mut path = Vec::new();
        while at != to {
            let &(b, next) = bridges.iter().find(|&&(b, n)| b == at && n <= to)?;
            path.push(b);
            at = next;
        }
        Some(path)
    }

    #[test]
    fn a_device_under_a_second_root_finds_every_bridge_above_it() {
        let roots = [0x00, 0x01, 0x40, 0x41, 0x42, 0x43];
        assert_eq!(
            path_from_roots(&roots, 0x43, |r| two_roots(r, 0x43)),
            [0x40, 0x41, 0x42]
        );
        assert_eq!(
            path_from_roots(&roots, 0x01, |r| two_roots(r, 0x01)),
            [0x00]
        );
        // A root itself has none, and from bus 0 alone (the old walk) the
        // second root's devices had none either.
        assert!(path_from_roots(&roots, 0x40, |r| two_roots(r, 0x40)).is_empty());
        assert!(path_from_roots(&[0], 0x43, |r| two_roots(r, 0x43)).is_empty());
        // Candidates above the bus are not even walked from.
        let mut walked = Vec::new();
        path_from_roots(&roots, 0x41, |r| {
            walked.push(r);
            two_roots(r, 0x41)
        });
        assert_eq!(walked, [0x00, 0x01, 0x40, 0x41]);
    }

    /// Every number below is written out, never taken from the constant
    /// it measures: both the capability ids and the enable bits, because a
    /// fake that writes the same constant the code reads cannot tell a
    /// mutant of it apart.
    #[test]
    fn the_capability_ids_and_the_enable_bits_are_what_the_spec_says() {
        assert_eq!(CAP_ACS, 0x0d);
        assert_eq!(CAP_ATS, 0x0f);
        assert_eq!(CAP_PRI, 0x13);
        assert_eq!(CAP_PASID, 0x1b);
        assert_eq!(ATS_ENABLE, 0x8000, "ATS enable is bit 15 of its control");
        assert_eq!(PRI_ENABLE, 1);
        assert_eq!(PASID_ENABLE, 1);
        // ACS, bit by bit, and translation blocking among what is wanted:
        // ATS is off, so a request marked translated is never legitimate.
        assert_eq!(acs::SV, 0x01);
        assert_eq!(acs::TB, 0x02);
        assert_eq!(acs::RR, 0x04);
        assert_eq!(acs::CR, 0x08);
        assert_eq!(acs::UF, 0x10);
        assert_eq!(acs::WANTED, 0x1f, "all five, translation blocking too");
    }

    /// A port that implements translation blocking gets it; a control bit
    /// already on that is none of the kernel's business is kept; a bit the
    /// port does not implement is not asked for; and nothing outside what
    /// is wanted is reported back.
    #[test]
    fn acs_keeps_what_it_found_and_asks_for_nothing_the_port_lacks() {
        let mut f = Fake([0; 4096], 0);
        f.cap(0x100, 0x0d, 0);
        // Implements all five wanted bits and one more; control already
        // has a bit of its own, outside what is wanted.
        f.w16(0x104, 0x1f | 1 << 6);
        f.w16(0x106, 1 << 6);
        f.1 = 0;
        assert_eq!(enable_acs(&mut f), Some(0x1f));
        assert_eq!(f.read16(0x106), 0x1f | 1 << 6, "its own bit was kept");
        // A port that implements none of them is written nothing and
        // reports nothing.
        let mut none = Fake([0; 4096], 0);
        none.cap(0x100, 0x0d, 0);
        none.1 = 0;
        assert_eq!(enable_acs(&mut none), Some(0));
        assert_eq!(none.1, 0, "nothing to turn on, nothing written");
        // And a port that already has everything is not written either.
        let mut done = Fake([0; 4096], 0);
        done.cap(0x100, 0x0d, 0);
        done.w16(0x104, 0x1f);
        done.w16(0x106, 0x1f);
        done.1 = 0;
        assert_eq!(enable_acs(&mut done), Some(0x1f));
        assert_eq!(done.1, 0, "already on, nothing written");
    }

    /// Each of the three features is read and cleared at its own offset and
    /// its own bit, and a feature already off is not written.
    #[test]
    fn each_translation_feature_has_its_own_offset_and_bit() {
        let mut f = Fake([0; 4096], 0);
        f.cap(0x100, 0x0f, 0x120); // ATS
        f.cap(0x120, 0x13, 0x140); // PRI
        f.cap(0x140, 0x1b, 0); // PASID
                               // ATS enable is bit 15 of the control at +6; the rest of that word
                               // is the smallest translation unit and stays.
        f.w16(0x106, 0x8000 | 0x1f);
        // PRI enable is bit 0 of the control at +4.
        f.w16(0x124, 1 | 1 << 1);
        // PASID enable is bit 0 of the control at +6.
        f.w16(0x146, 1 | 1 << 2);
        f.1 = 0;
        let q = quiet_translation(&mut f);
        assert!(q.ats && q.pri && q.pasid);
        assert_eq!(f.read16(0x106), 0x1f);
        assert_eq!(f.read16(0x124), 1 << 1);
        assert_eq!(f.read16(0x146), 1 << 2);
        assert_eq!(f.1, 3, "one write each, and nothing else");
        // A second pass finds nothing on and writes nothing.
        f.1 = 0;
        assert_eq!(quiet_translation(&mut f), Quieted::default());
        assert_eq!(f.1, 0, "already off, nothing written");
    }

    /// The next-capability field's low two bits are reserved and are not
    /// part of the offset; a header of all zeroes ends the list, as a
    /// capability that points at itself does.
    #[test]
    fn the_list_stops_at_a_zero_header_and_at_a_capability_pointing_at_itself() {
        let mut f = Fake([0; 4096], 0);
        // The next field carries its two reserved bits set.
        let h = 0x01u32 | 1 << 16 | (0x142u32) << 20;
        f.0[0x100..0x104].copy_from_slice(&h.to_le_bytes());
        f.cap(0x140, 0x0d, 0);
        assert_eq!(ext_caps(&f), [(0x01, 0x100), (0x0d, 0x140)]);
        // A header of zeroes in the middle of the list ends it.
        let mut zeroed = Fake([0; 4096], 0);
        zeroed.cap(0x100, 0x01, 0x140);
        assert_eq!(ext_caps(&zeroed), [(0x01, 0x100)]);
        // A capability whose next is its own offset ends it too, instead
        // of being counted again and again up to the list's ceiling.
        let mut itself = Fake([0; 4096], 0);
        itself.cap(0x100, 0x01, 0x100);
        assert_eq!(ext_caps(&itself), [(0x01, 0x100)]);
    }

    /// The bounds of a configuration page: a bus above the window's last, a
    /// device above 31 or a function above 7 is no function of it. Device
    /// 31 and function 7 are, and they are the last page of a bus.
    #[test]
    fn a_window_covers_its_last_bus_device_and_function_and_no_more() {
        let w = Ecam {
            base: 0xb000_0000,
            segment: 0,
            start_bus: 2,
            end_bus: 4,
        };
        assert_eq!(
            w.function(0, 4, 31, 7),
            Some(0xb000_0000 + (4 << 20) + (31 << 15) + (7 << 12))
        );
        assert_eq!(w.function(0, 2, 0, 0), Some(0xb000_0000 + (2 << 20)));
        assert_eq!(w.function(0, 5, 0, 0), None, "above its last bus");
        assert_eq!(w.function(0, 3, 32, 0), None, "no device 32");
        assert_eq!(w.function(0, 3, 0, 8), None, "no function 8");
    }

    /// An MCFG entry is sixteen bytes: its base, then the segment in two,
    /// then the first and last bus. A window of one bus is a window.
    #[test]
    fn an_mcfg_entry_is_sixteen_bytes_and_a_window_of_one_bus_counts() {
        let mut t = alloc::vec![0u8; MCFG_ENTRIES + 3 * MCFG_ENTRY_LEN + 8];
        t[..4].copy_from_slice(b"MCFG");
        // First entry: segment 0x0102, buses 0x10..=0x10.
        t[44..52].copy_from_slice(&0xb000_0000u64.to_le_bytes());
        t[52] = 0x02;
        t[53] = 0x01;
        t[54] = 0x10;
        t[55] = 0x10;
        // Second entry: segment 0, buses 0x20..=0x2f.
        t[60..68].copy_from_slice(&0xc000_0000u64.to_le_bytes());
        t[70] = 0x20;
        t[71] = 0x2f;
        // Third entry: a base, but its last bus below its first. Not a
        // window: `window_for` would never find it, and a walk of it would
        // run from a bus it does not hold to one below that.
        t[76..84].copy_from_slice(&0xd000_0000u64.to_le_bytes());
        t[86] = 0x40;
        t[87] = 0x30;
        // And eight trailing bytes that are not a whole entry.
        let len = t.len() as u32;
        t[4..8].copy_from_slice(&len.to_le_bytes());
        seal(&mut t);
        let w = parse_mcfg(&t).unwrap();
        assert_eq!(w.len(), 2, "the half entry at the end is not one");
        assert_eq!(w[0].segment, 0x0102);
        assert_eq!((w[0].start_bus, w[0].end_bus), (0x10, 0x10));
        assert_eq!(w[1].base, 0xc000_0000);
        assert_eq!(window_for(&w, 0x0102, 0x10), Some(&w[0]));
        assert_eq!(window_for(&w, 0, 0x10), None, "another segment");
        assert_eq!(window_for(&w, 0, 0x2f), Some(&w[1]), "its last bus");
        assert_eq!(window_for(&w, 0, 0x30), None);
    }

    /// The longest path wins however the candidate buses are ordered: a
    /// walk from a bus partway down the real path arrives too, with the
    /// bridges above it missing, and taking the first that arrives leaves
    /// a claimed function with ports above it that never got ACS.
    #[test]
    fn the_longest_path_wins_even_when_a_short_one_arrives_first() {
        // 0x42 is partway down 0x43's path and is listed before its root.
        assert_eq!(
            path_from_roots(&[0x42, 0x40], 0x43, |r| two_roots(r, 0x43)),
            [0x40, 0x41, 0x42]
        );
    }

    #[test]
    fn a_window_that_starts_past_bus_0_is_still_based_at_bus_0() {
        // The second root of a two-socket machine: segment 0, buses 0x80 to
        // 0xff, its base where bus 0 would be.
        let w = Ecam {
            base: 0xe000_0000,
            segment: 0,
            start_bus: 0x80,
            end_bus: 0xff,
        };
        assert_eq!(
            w.function(0, 0x81, 2, 1),
            Some(0xe000_0000 + (0x81 << 20) + (2 << 15) + (1 << 12))
        );
        assert_eq!(w.function(0, 0x7f, 0, 0), None, "below its first bus");
    }
}
