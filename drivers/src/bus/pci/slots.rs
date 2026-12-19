//! PCI Express hot-plug slots (native hot-plug, the slot registers of a
//! port's PCI Express capability): a card plugged in after the boot is
//! found, given its memory, and goes where it would have gone at the boot
//! (left to userspace, or to a driver of the kernel's); a card pulled out,
//! or whose slot's button asks for it to go, is taken from there and its
//! slot powered off.
//!
//! The ports are looked at by [`poll`], which the kernel calls about once a
//! second: a slot's events are a few registers, and with no interrupt to
//! wire up a slot works the same on every machine that has one. What a
//! hot-plugged function needs the firmware has already set up behind the
//! slot's port: its bus number and the port's memory windows, which the
//! function's BARs are given from here ([`Window`]).

use alloc::{sync::Arc, vec::Vec};
use pci::*;

use super::{cfgwrite, init_driver, place_of, PortOpsImpl, PCI_ACCESS};
use crate::builder::IoMapper;
use crate::sync::Mutex;
use crate::Device;

/// The PCI Express capability's id.
const CAP_EXP: u8 = 0x10;
/// Offsets in the PCI Express capability.
const EXP_FLAGS: u16 = 0x02;
const EXP_LNKSTA: u16 = 0x12;
const EXP_SLTCAP: u16 = 0x14;
const EXP_SLTCTL: u16 = 0x18;
const EXP_SLTSTA: u16 = 0x1a;

/// PCI Express Capabilities: the port has a slot.
const FLAGS_SLOT: u16 = 1 << 8;
/// Slot Capabilities.
const SLTCAP_PCP: u32 = 1 << 1; // a power controller
const SLTCAP_HPC: u32 = 1 << 6; // hot-plug capable
/// Slot Control.
const SLTCTL_PIC_MASK: u16 = 0b11 << 8; // power indicator
const SLTCTL_PIC_ON: u16 = 0b01 << 8;
const SLTCTL_PIC_OFF: u16 = 0b11 << 8;
const SLTCTL_PCC: u16 = 1 << 10; // power off when set
/// Slot Status, write 1 to clear but for the state bit.
const SLTSTA_ABP: u16 = 1 << 0; // attention button pressed
const SLTSTA_PDC: u16 = 1 << 3; // presence detect changed
const SLTSTA_PDS: u16 = 1 << 6; // presence detect state
const SLTSTA_DLLSC: u16 = 1 << 8; // data link layer state changed
const SLTSTA_EVENTS: u16 = SLTSTA_ABP | SLTSTA_PDC | SLTSTA_DLLSC;
/// Link Status: the data link layer is up.
const LNKSTA_DLLLA: u16 = 1 << 13;

/// A range of bus addresses a port forwards, and what of it is given out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    pub base: u64,
    /// One past the last address.
    pub end: u64,
    next: u64,
}

impl Window {
    pub fn new(base: u64, end: u64) -> Option<Self> {
        (end > base).then_some(Self {
            base,
            end,
            next: base,
        })
    }

    /// `size` bytes at an address aligned to `size` (a BAR's size is a
    /// power of two, and its address a multiple of it), or `None` when the
    /// window has no such room left.
    pub fn take(&mut self, size: u64) -> Option<u64> {
        if size == 0 || !size.is_power_of_two() {
            return None;
        }
        let at = self.next.checked_add(size - 1)? & !(size - 1);
        let end = at.checked_add(size)?;
        if end > self.end {
            return None;
        }
        self.next = end;
        Some(at)
    }

    /// Everything given back: the card that had it is gone.
    pub fn reset(&mut self) {
        self.next = self.base;
    }
}

/// The non-prefetchable window of a bridge, from its Memory Base and Limit
/// registers (bits 15:4 are bits 31:20 of the address; the limit's
/// address is the last 1 MiB block's).
pub fn memory_window(base_reg: u16, limit_reg: u16) -> Option<Window> {
    let base = ((base_reg as u64) & 0xfff0) << 16;
    let end = (((limit_reg as u64) & 0xfff0) << 16) + 0x10_0000;
    Window::new(base, end)
}

/// The prefetchable window, with the upper halves when it is a 64-bit one
/// (the low bits of the base register say so).
pub fn prefetchable_window(
    base_reg: u16,
    limit_reg: u16,
    base_hi: u32,
    limit_hi: u32,
) -> Option<Window> {
    let wide = base_reg & 0xf == 1;
    let (bh, lh) = if wide {
        (base_hi as u64, limit_hi as u64)
    } else {
        (0, 0)
    };
    let base = bh << 32 | ((base_reg as u64) & 0xfff0) << 16;
    let end = (lh << 32 | ((limit_reg as u64) & 0xfff0) << 16) + 0x10_0000;
    Window::new(base, end)
}

/// What a BAR's probe says: its size from the bits that stayed when all
/// ones were written, and what kind of BAR it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bar {
    /// Not implemented, or an I/O BAR (a hot-plugged card's I/O ports are
    /// not given: every driver of the system's reaches its card by memory).
    None,
    Memory {
        size: u64,
        wide: bool,
        prefetchable: bool,
    },
}

pub fn decode_bar(orig_lo: u32, mask_lo: u32, mask_hi: u32) -> Bar {
    if orig_lo & 1 != 0 || mask_lo == 0 {
        return Bar::None;
    }
    let wide = (orig_lo & 0x6) == 0x4;
    let prefetchable = orig_lo & 0x8 != 0;
    let mask = if wide {
        (mask_hi as u64) << 32 | (mask_lo & !0xf) as u64
    } else {
        0xffff_ffff_0000_0000 | (mask_lo & !0xf) as u64
    };
    let size = mask.isolate_lowest_one();
    if size == 0 {
        return Bar::None;
    }
    Bar::Memory {
        size,
        wide,
        prefetchable,
    }
}

/// One hot-plug slot: the port it is on and what is behind it now.
struct Slot {
    port: Location,
    cap: u16,
    secondary: u8,
    power: bool,
    mem: Option<Window>,
    pref: Option<Window>,
    /// A card is in it that has not answered yet (its link not up, or
    /// function 0 not there): asked again on the next poll.
    pending: bool,
    /// The functions of the card in it, and the kernel's devices made of them.
    functions: Vec<Location>,
    devices: Vec<Device>,
}

struct Slots {
    slots: Vec<Slot>,
    mapper: Option<Arc<dyn IoMapper>>,
}

static SLOTS: Mutex<Option<Slots>> = Mutex::new(None);

/// How many hot-plug slots [`find`] found: none, and nothing need poll.
pub fn count() -> usize {
    SLOTS.lock().as_ref().map_or(0, |s| s.slots.len())
}

fn read16(loc: Location, off: u16) -> u16 {
    // SAFETY: configuration space of a function the bus scan found.
    unsafe { PCI_ACCESS.read16(&PortOpsImpl, loc, off) }
}

fn read32(loc: Location, off: u16) -> u32 {
    // SAFETY: as above.
    unsafe { PCI_ACCESS.read32(&PortOpsImpl, loc, off) }
}

fn write32(loc: Location, off: u16, val: u32) {
    // SAFETY: as above; a whole aligned dword.
    unsafe { PCI_ACCESS.write32(&PortOpsImpl, loc, off, val) }
}

/// Slot Control and Slot Status share a dword, and Status is write-1-to-
/// clear: a Control write carries zeros for Status, and a Status clear the
/// Control as it is.
fn set_control(slot: &Slot, ctl: u16) {
    write32(slot.port, slot.cap + EXP_SLTCTL, ctl as u32);
}

fn clear_status(slot: &Slot, bits: u16) {
    let ctl = read16(slot.port, slot.cap + EXP_SLTCTL);
    write32(
        slot.port,
        slot.cap + EXP_SLTCTL,
        ctl as u32 | (bits as u32) << 16,
    );
}

/// The PCI Express capability of `loc`, if it has one.
fn exp_cap(loc: Location) -> Option<u16> {
    let status = read16(loc, 0x06);
    if status & 0x10 == 0 {
        return None;
    }
    let mut ptr = read32(loc, 0x34) as u16 & 0xfc;
    for _ in 0..48 {
        if ptr == 0 {
            return None;
        }
        let head = read16(loc, ptr);
        if head as u8 == CAP_EXP {
            return Some(ptr);
        }
        ptr = (head >> 8) & 0xfc;
    }
    None
}

/// Find the hot-plug slots among the bridges the boot's scan found, and
/// keep what [`poll`] needs. Called once, after the scan; returns how many.
pub fn find(bridges: &[Location], mapper: &Option<Arc<dyn IoMapper>>) -> usize {
    let mut slots = Vec::new();
    for &port in bridges {
        let Some(cap) = exp_cap(port) else { continue };
        if read16(port, cap + EXP_FLAGS) & FLAGS_SLOT == 0 {
            continue;
        }
        let sltcap = read32(port, cap + EXP_SLTCAP);
        if sltcap & SLTCAP_HPC == 0 {
            continue;
        }
        let buses = read32(port, 0x18);
        let secondary = (buses >> 8) as u8;
        if secondary == 0 {
            warn!("pci: hot-plug slot at {port:?} has no bus number; skipped");
            continue;
        }
        let mem = memory_window(read16(port, 0x20), read16(port, 0x22));
        let pref = prefetchable_window(
            read16(port, 0x24),
            read16(port, 0x26),
            read32(port, 0x28),
            read32(port, 0x2c),
        );
        let mut slot = Slot {
            port,
            cap,
            secondary,
            power: sltcap & SLTCAP_PCP != 0,
            mem,
            pref,
            pending: false,
            functions: Vec::new(),
            devices: Vec::new(),
        };
        // What the boot's scan found behind it is already its card's.
        for function in 0..8 {
            let loc = Location {
                bus: secondary,
                device: 0,
                function,
            };
            if read16(loc, 0) != 0xffff {
                slot.functions.push(loc);
            }
        }
        // The window past what the firmware gave the card that was there.
        if !slot.functions.is_empty() {
            slot.mem = None;
            slot.pref = None;
        }
        clear_status(&slot, SLTSTA_EVENTS | SLTSTA_PDC);
        info!(
            "pci: hot-plug slot behind {:02x}:{:02x}.{} (bus {:02x}, memory {:x?}, prefetchable {:x?}){}",
            port.bus,
            port.device,
            port.function,
            secondary,
            slot.mem.map(|w| (w.base, w.end)),
            slot.pref.map(|w| (w.base, w.end)),
            if slot.functions.is_empty() { "" } else { ", a card in it" }
        );
        slots.push(slot);
    }
    let n = slots.len();
    *SLOTS.lock() = Some(Slots {
        slots,
        mapper: mapper.clone(),
    });
    n
}

/// Look at every slot once: a card that came is brought up, one that went
/// or was asked to go (its button) is taken down. What the kernel drives of
/// a card goes to `add`, and is given back to `remove` when the card goes.
pub fn poll(add: &mut dyn FnMut(Device), remove: &mut dyn FnMut(&Device)) {
    let mut guard = SLOTS.lock();
    let Some(all) = guard.as_mut() else { return };
    let mapper = all.mapper.clone();
    for slot in all.slots.iter_mut() {
        let status = read16(slot.port, slot.cap + EXP_SLTSTA);
        if status == 0xffff {
            continue;
        }
        let events = status & SLTSTA_EVENTS;
        if events == 0 && !slot.pending {
            continue;
        }
        if events != 0 {
            clear_status(slot, events);
        }
        let present = status & SLTSTA_PDS != 0;
        if status & SLTSTA_ABP != 0 && !slot.functions.is_empty() {
            // The button: the card is to go. Taken down, then its slot
            // powered off, which is what tells the slot it may go.
            info!(
                "pci: slot {:02x}: the button asks for the card to go",
                slot.secondary
            );
            take_down(slot, remove);
            if slot.power {
                let ctl = read16(slot.port, slot.cap + EXP_SLTCTL);
                set_control(slot, (ctl & !SLTCTL_PIC_MASK) | SLTCTL_PIC_OFF | SLTCTL_PCC);
            }
            continue;
        }
        if !present {
            slot.pending = false;
            if !slot.functions.is_empty() {
                info!("pci: slot {:02x}: the card is gone", slot.secondary);
                take_down(slot, remove);
            }
        } else if slot.functions.is_empty() {
            slot.pending = !bring_up(slot, &mapper, add);
        }
    }
}

fn take_down(slot: &mut Slot, remove: &mut dyn FnMut(&Device)) {
    for dev in slot.devices.drain(..) {
        remove(&dev);
    }
    for loc in slot.functions.drain(..) {
        let gone = crate::user::gone_at(loc.bus, loc.device, loc.function);
        for name in gone {
            info!("udriver: {name} is gone with its card");
        }
        // A card still there (taken down by its button) is told to send no
        // more messages before its vectors go to the next card.
        if read16(loc, 0) != 0xffff {
            crate::user::quiesce_function(|at| read32(loc, at), |at, v| write32(loc, at, v));
        }
        super::release_msi(loc);
    }
    // Its memory is the next card's: the firmware's windows come back too,
    // which the card that was there at the boot had.
    let port = slot.port;
    slot.mem = memory_window(read16(port, 0x20), read16(port, 0x22));
    slot.pref = prefetchable_window(
        read16(port, 0x24),
        read16(port, 0x26),
        read32(port, 0x28),
        read32(port, 0x2c),
    );
}

/// Whether the card answered: `false` when it is to be asked again.
fn bring_up(
    slot: &mut Slot,
    mapper: &Option<Arc<dyn IoMapper>>,
    add: &mut dyn FnMut(Device),
) -> bool {
    // Power on, where the slot has a switch that is off.
    if slot.power {
        let ctl = read16(slot.port, slot.cap + EXP_SLTCTL);
        if ctl & SLTCTL_PCC != 0 || ctl & SLTCTL_PIC_MASK != SLTCTL_PIC_ON {
            set_control(
                slot,
                (ctl & !(SLTCTL_PCC | SLTCTL_PIC_MASK)) | SLTCTL_PIC_ON,
            );
        }
    }
    // The link comes up within 100 ms of power, and the card answers its
    // configuration within a second of that (PCI Express base spec 6.7.3.3,
    // 6.6.1): until then the card is asked again on each poll.
    if read16(slot.port, slot.cap + EXP_LNKSTA) & LNKSTA_DLLLA == 0 {
        return false;
    }
    let mut found = Vec::new();
    for function in 0..8 {
        let loc = Location {
            bus: slot.secondary,
            device: 0,
            function,
        };
        if read16(loc, 0) == 0xffff {
            if function == 0 {
                return false;
            }
            continue;
        }
        found.push(loc);
        // A function that is not of several stops the scan at 0.
        if function == 0 && read32(loc, 0x0c) >> 16 & 0x80 == 0 {
            break;
        }
    }
    for &loc in &found {
        assign_bars(slot, loc);
        // SAFETY: the function's configuration space, now with its BARs.
        let Some(dev) = (unsafe { probe_function(&PortOpsImpl, loc, PCI_ACCESS) }) else {
            continue;
        };
        info!(
            "pci: slot {:02x}: {:02x}:{:02x}.{} {:04x}:{:04x} ({} {}) plugged in",
            slot.secondary,
            loc.bus,
            loc.device,
            loc.function,
            dev.id.vendor_id,
            dev.id.device_id,
            dev.id.class,
            dev.id.subclass
        );
        crate::user::record_pci_function(place_of(&dev));
        match init_driver(&dev, mapper) {
            Ok(d) => {
                slot.devices.push(d.clone());
                add(d);
            }
            Err(e) => debug!("pci: slot {:02x}: {:?}", slot.secondary, e),
        }
    }
    slot.functions = found;
    true
}

/// Give each memory BAR of `loc` an address in the slot's windows: a
/// prefetchable 64-bit one from the prefetchable window when there is one,
/// every other from the memory window. A BAR there is no room for is left
/// at 0, and the function's driver finds it so.
fn assign_bars(slot: &mut Slot, loc: Location) {
    let mut bar = 0u16;
    while bar < 6 {
        let reg = 0x10 + bar * 4;
        let orig = read32(loc, reg);
        write32(loc, reg, 0xffff_ffff);
        let mask_lo = read32(loc, reg);
        let wide = orig & 1 == 0 && (orig & 0x6) == 0x4;
        let mask_hi = if wide {
            write32(loc, reg + 4, 0xffff_ffff);
            read32(loc, reg + 4)
        } else {
            0
        };
        let decoded = decode_bar(orig, mask_lo, mask_hi);
        let at = match decoded {
            Bar::Memory {
                size,
                wide,
                prefetchable,
            } => {
                let from_pref = prefetchable && wide && slot.pref.is_some();
                let window = if from_pref {
                    slot.pref.as_mut()
                } else {
                    slot.mem.as_mut()
                };
                // A 32-bit BAR cannot take an address above 4 GiB.
                window
                    .and_then(|w| w.take(size))
                    .filter(|&a| wide || a + size <= 1 << 32)
            }
            Bar::None => None,
        };
        match at {
            Some(addr) => {
                write32(loc, reg, (addr as u32) | (orig & 0xf));
                if wide {
                    write32(loc, reg + 4, (addr >> 32) as u32);
                }
            }
            None => {
                write32(loc, reg, if orig & 1 != 0 { orig } else { orig & 0xf });
                if wide {
                    write32(loc, reg + 4, 0);
                }
                if let Bar::Memory { size, .. } = decoded {
                    warn!("pci: {loc:?} BAR{bar}: no room for {size:#x} bytes behind its slot");
                }
            }
        }
        bar += if wide { 2 } else { 1 };
    }
    // Memory decoding is turned on by the probe's `enable`; until then it is off.
    let cmd = read16(loc, 0x04);
    // SAFETY: the function's command register.
    unsafe { cfgwrite::cfg_write16(&PortOpsImpl, PCI_ACCESS, loc, 0x04, cmd & !0x3) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bridge_window_is_read_from_its_base_and_limit() {
        // QEMU's pcie-root-port, as OVMF leaves it: 2 MiB at 0xfe800000.
        let w = memory_window(0xfe80, 0xfe90).unwrap();
        assert_eq!((w.base, w.end), (0xfe80_0000, 0xfea0_0000));
        // A closed window (base above limit) is none.
        assert_eq!(memory_window(0xfff0, 0x0000), None);
        // 64-bit prefetchable: the upper halves count.
        let p = prefetchable_window(0x0001, 0x01f1, 0x8, 0x8).unwrap();
        assert_eq!((p.base, p.end), (0x8_0000_0000, 0x8_0200_0000));
        // A 32-bit one ignores whatever is in the upper registers.
        let p = prefetchable_window(0xc000, 0xc0f0, 0x8, 0x8).unwrap();
        assert_eq!((p.base, p.end), (0xc000_0000, 0xc100_0000));
    }

    #[test]
    fn a_bar_gets_an_address_aligned_to_its_size_while_there_is_room() {
        let mut w = memory_window(0xfe80, 0xfe90).unwrap();
        assert_eq!(w.take(0x4000), Some(0xfe80_0000));
        // The next 1 MiB BAR goes to the next 1 MiB boundary.
        assert_eq!(w.take(0x10_0000), Some(0xfe90_0000));
        assert_eq!(w.take(0x1000), None, "the window is full");
        w.reset();
        assert_eq!(w.take(0x20_0000), Some(0xfe80_0000));
        assert_eq!(w.take(0x1000), None, "the window is full");
        assert_eq!(w.take(0x3000), None, "a size that is no BAR's");
    }

    #[test]
    fn a_bar_says_its_size_and_kind_when_all_ones_are_written() {
        // A 16 KiB 32-bit memory BAR.
        assert_eq!(
            decode_bar(0, 0xffff_c000, 0),
            Bar::Memory {
                size: 0x4000,
                wide: false,
                prefetchable: false
            }
        );
        // A 64-bit prefetchable 256 MiB one.
        assert_eq!(
            decode_bar(0xc, 0xf000_000c, 0xffff_ffff),
            Bar::Memory {
                size: 0x1000_0000,
                wide: true,
                prefetchable: true
            }
        );
        // The type bits are 2:1 --- 00 anywhere in 32 bits, 10 anywhere in
        // 64, 01 the pre-2.2 "below 1 MiB" window old devices still report
        // --- and only 10 is a 64-bit BAR. Bit 3 above them is
        // prefetchable. Read either in the other's place and a 32-bit BAR
        // takes its neighbour's register for its own high half, or the
        // bridge is told it may prefetch a window of registers.
        assert_eq!(
            decode_bar(0x2, 0xffff_c000, 0xffff_ffff),
            Bar::Memory {
                size: 0x4000,
                wide: false,
                prefetchable: false
            },
            "type 01 is a 32-bit BAR and the register above it is not its half"
        );
        assert_eq!(
            decode_bar(0x8, 0xffff_c008, 0),
            Bar::Memory {
                size: 0x4000,
                wide: false,
                prefetchable: true
            },
            "prefetchable without being 64-bit"
        );
        assert_eq!(
            decode_bar(0x4, 0xffff_c004, 0xffff_ffff),
            Bar::Memory {
                size: 0x4000,
                wide: true,
                prefetchable: false
            },
            "64-bit without being prefetchable"
        );
        // A 64-bit BAR the device will not place above 4 GiB reads back a
        // zero high half, so its mask is not one clean run of ones: the
        // size is the lowest bit the device kept, and `!mask + 1` over the
        // pair comes out nonsense.
        assert_eq!(
            decode_bar(0xc, 0xf000_000c, 0),
            Bar::Memory {
                size: 0x1000_0000,
                wide: true,
                prefetchable: true
            },
            "sized from the lowest bit kept, not from !mask + 1"
        );
        // A 64-bit BAR that reads back nothing but its own type bits has no
        // writable address bit at all: it is not implemented. A size of
        // zero handed to the window allocator is an aperture of nothing at
        // whatever address came next.
        assert_eq!(decode_bar(0x4, 0x4, 0), Bar::None);
        assert_eq!(decode_bar(0xc, 0xc, 0), Bar::None);
        // An I/O BAR, and one that is not there.
        assert_eq!(decode_bar(1, 0xffff_ffe1, 0), Bar::None);
        assert_eq!(decode_bar(0, 0, 0), Bar::None);
    }
}
