/* Copyright (c) 2015 The Robigalia Project Developers
 * Licensed under the Apache License, Version 2.0
 * <LICENSE-APACHE or
 * http://www.apache.org/licenses/LICENSE-2.0> or the MIT
 * license <LICENSE-MIT or http://opensource.org/licenses/MIT>,
 * at your option. All files in the project carrying such
 * notice may not be copied, modified, or distributed except
 * according to those terms.
 */
// 此PCI驱动写得很垃圾 :)

#![cfg_attr(not(test), no_std)]
// Upstream's style, kept so the diff against it stays the fixes alone.
#![allow(
    clippy::all,
    unused_variables,
    unused_parens,
    unused_unsafe,
    unsafe_op_in_unsafe_fn
)]

//! PCI bus management
//!
//! This crate defines various traits, functions, and types for working with the PCI local bus.
//!
//!
//! It is assumed that PCI(e) is already configured - that is, that each device has been allocated
//! the memory it requests and the BARs are already configured correctly. The firmware (BIOS, UEFI)
//! usually does this on PC platforms.
//!
//! This crate is not yet suitable for multicore use - nothing is synchronized.
//!
//! This crate does not yet contain any hardware-specific workarounds for buggy or broken hardware.
//!
//! This crate cannot yet exploit PCIe memory-mapped configuration spaces.
//!
//! This crate only supports x86, currently.

extern crate alloc;

use alloc::vec::Vec;
use bitflags::bitflags;
use log::*;

/// A trait defining port I/O operations.
///
/// All port I/O operations are parametric over this trait. This allows operating systems to use
/// this crate without modifications, by suitably instantiating this trait with their own
/// primitives.
pub trait PortOps {
    unsafe fn read8(&self, port: u16) -> u8;
    unsafe fn read16(&self, port: u16) -> u16;
    unsafe fn read32(&self, port: u32) -> u32;

    unsafe fn write8(&self, port: u16, val: u8);
    unsafe fn write16(&self, port: u16, val: u16);
    unsafe fn write32(&self, port: u32, val: u32);

    /// One read through configuration mechanism #1: `address` into
    /// CONFIG_ADDRESS (0xCF8), then the dword at CONFIG_DATA (0xCFC).
    ///
    /// The two are one access, and the ports are the whole machine's: an
    /// address written by somebody else in between sends the data to, or
    /// takes it from, another function's registers. An implementation whose
    /// ports anything else drives overrides this (and
    /// [`config_write32`](Self::config_write32)) to hold one lock across
    /// both.
    unsafe fn config_read32(&self, address: u32) -> u32 {
        self.write32(CONFIG_ADDRESS as u32, address);
        self.read32(CONFIG_DATA as u32)
    }

    /// Whether [`probe_function`] turns a function's memory and I/O decoding
    /// off while it sizes the BARs, as the PCI spec asks and Linux does
    /// (`__pci_read_base`): while a BAR holds all ones it decodes the top of
    /// the address space, over whatever is there (the MSI window at
    /// 0xFEE00000, for a 32-bit BAR of 32 MiB or more). `false` only for an
    /// implementation where BAR writes never reach the device, so that
    /// touching the command register would be the only effect.
    fn bar_sizing_decode_off(&self) -> bool {
        true
    }

    /// One write through configuration mechanism #1; see
    /// [`config_read32`](Self::config_read32).
    unsafe fn config_write32(&self, address: u32, val: u32) {
        self.write32(CONFIG_ADDRESS as u32, address);
        self.write32(CONFIG_DATA as u32, val)
    }
}

// I/O space: 0x0000 ~ 0xFFFF
const CONFIG_ADDRESS: u16 = 0x0CF8;
const CONFIG_DATA: u16 = 0x0CFC;

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum CSpaceAccessMethod {
    // The legacy, deprecated (as of PCI 2.0) IO-range method.
    // Until/unless there is a relevant platform that requires this, leave it out.
    // IO_Mechanism_2
    /// The legacy (pre-PCIe) 2-IO port method as specified on page 50 of PCI Local Bus
    /// Specification 3.0.
    IO,
    // PCIe memory-mapped configuration space access
    MemoryMapped(*mut u8),
}

// All IO-bus ops are 32-bit, we mask and shift to get the values we want.

impl CSpaceAccessMethod {
    pub unsafe fn read8<T: PortOps>(self, ops: &T, loc: Location, offset: u16) -> u8 {
        let val = self.read32(ops, loc, offset & 0b11111100);
        ((val >> ((offset as usize & 0b11) << 3)) & 0xFF) as u8
    }

    /// Returns a value in native endian.
    pub unsafe fn read16<T: PortOps>(self, ops: &T, loc: Location, offset: u16) -> u16 {
        let val = self.read32(ops, loc, offset & 0b11111100);
        ((val >> ((offset as usize & 0b10) << 3)) & 0xFFFF) as u16
    }

    /// Returns a value in native endian.
    pub unsafe fn read32<T: PortOps>(self, ops: &T, loc: Location, offset: u16) -> u32 {
        debug_assert!(
            (offset & 0b11) == 0,
            "misaligned PCI configuration dword u32 read"
        );
        match self {
            CSpaceAccessMethod::IO => ops
                .config_read32(loc.encode() | ((offset as u32) & 0b11111100))
                .to_le(),
            CSpaceAccessMethod::MemoryMapped(ptr) => {
                //    // FIXME: Clarify whether the rules for GEP/GEPi forbid using regular .offset() here.
                //    ::core::intrinsics::volatile_load(::core::intrinsics::arith_offset(ptr, offset as usize))

                trace!(
                    "CSpaceAccessMethod::MemoryMapped: Read {:?} {:?}",
                    loc,
                    offset
                );
                ops.read32(
                    ((loc.bus as u32) << 20)
                        | ((loc.device as u32) << 15)
                        | ((loc.function as u32) << 12)
                        | ((offset as u32) & 0xffc),
                )
            }
        }
    }

    pub unsafe fn write8<T: PortOps>(self, ops: &T, loc: Location, offset: u16, val: u8) {
        let old = self.read32(ops, loc, offset & !0b11);
        let dest = (offset as usize & 0b11) << 3;
        let mask = (0xFF << dest) as u32;
        self.write32(
            ops,
            loc,
            offset & !0b11,
            ((val as u32) << dest | (old & !mask)).to_le(),
        );
    }

    /// Converts val to little endian before writing.
    pub unsafe fn write16<T: PortOps>(self, ops: &T, loc: Location, offset: u16, val: u16) {
        let old = self.read32(ops, loc, offset & !0b11);
        let dest = (offset as usize & 0b10) << 3;
        let mask = (0xFFFF << dest) as u32;
        self.write32(
            ops,
            loc,
            offset & !0b11,
            ((val as u32) << dest | (old & !mask)).to_le(),
        );
    }

    /// Takes a value in native endian, converts it to little-endian, and writes it to the PCI
    /// device configuration space at register `offset`.
    pub unsafe fn write32<T: PortOps>(self, ops: &T, loc: Location, offset: u16, val: u32) {
        debug_assert!(
            (offset & 0b11) == 0,
            "misaligned PCI configuration dword u32 read"
        );
        match self {
            CSpaceAccessMethod::IO => {
                ops.config_write32(loc.encode() | (offset as u32 & 0b11111100), val.to_le())
            }
            CSpaceAccessMethod::MemoryMapped(ptr) => {
                //    // FIXME: Clarify whether the rules for GEP/GEPi forbid using regular .offset() here.
                //    ::core::intrinsics::volatile_load(::core::intrinsics::arith_offset(ptr, offset as usize))

                trace!(
                    "CSpaceAccessMethod::MemoryMapped: Write {:?} {:?} {:?}",
                    loc,
                    offset,
                    val
                );
                ops.write32(
                    ((loc.bus as u32) << 20)
                        | ((loc.device as u32) << 15)
                        | ((loc.function as u32) << 12)
                        | ((offset as u32) & 0xffc),
                    val,
                )
            }
        }
    }
}

/// Physical location of a device on the bus
#[derive(Debug, Copy, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Location {
    pub bus: u8,
    pub device: u8,
    pub function: u8,
}

impl Location {
    #[inline(always)]
    fn encode(self) -> u32 {
        (1 << 31)
            | ((self.bus as u32) << 16)
            | (((self.device as u32) & 0b11111) << 11)
            | (((self.function as u32) & 0b111) << 8)
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct Identifier {
    pub vendor_id: u16,
    pub device_id: u16,
    pub revision_id: u8,
    pub prog_if: u8,
    pub class: u8,
    pub subclass: u8,
}

bitflags! {
    pub struct Command: u16 {
        const IO_SPACE                  = 0x0001;
        const MEMORY_SPACE              = 0x0002;
        const BUS_MASTER                = 0x0004;
        const SPECIAL_CYCLES            = 0x0008;
        const MWI_ENABLE                = 0x0010;
        const VGA_PALETTE_SNOOP         = 0x0020;
        const PARITY_ERROR_RESPONSE     = 0x0040;
        const STEPPING_CONTROL          = 0x0080;
        const SERR_ENABLE               = 0x0100;
        const FAST_BACK_TO_BACK_ENABLE  = 0x0200;
        const INTERRUPT_DISABLE         = 0x0400;
        const RESERVED_11               = 0x0800;
        const RESERVED_12               = 0x1000;
        const RESERVED_13               = 0x2000;
        const RESERVED_14               = 0x4000;
        const RESERVED_15               = 0x8000;
    }
}

bitflags! {
    pub struct Status: u16 {
        const RESERVED_0                = 0x0001;
        const RESERVED_1                = 0x0002;
        const RESERVED_2                = 0x0004;
        const INTERRUPT_STATUS          = 0x0008;
        const CAPABILITIES_LIST         = 0x0010;
        const MHZ66_CAPABLE             = 0x0020;
        const RESERVED_6                = 0x0040;
        const FAST_BACK_TO_BACK_CAPABLE = 0x0080;
        const MASTER_DATA_PARITY_ERROR  = 0x0100;
        const DEVSEL_MEDIUM_TIMING      = 0x0200;
        const DEVSEL_SLOW_TIMING        = 0x0400;
        const SIGNALED_TARGET_ABORT     = 0x0800;
        const RECEIVED_TARGET_ABORT     = 0x1000;
        const RECEIVED_MASTER_ABORT     = 0x2000;
        const SIGNALED_SYSTEM_ERROR     = 0x4000;
        const DETECTED_PARITY_ERROR     = 0x8000;
    }
}

bitflags! {
    pub struct BridgeControl: u16 {
        const PARITY_ERROR_RESPONSE_ENABLE = 0x0001;
        const SERR_ENABLE               = 0x0002;
        const ISA_ENABLE                = 0x0004;
        const VGA_ENABLE                = 0x0008;
        const RESERVED_4                = 0x0010;
        const MASTER_ABORT_MODE         = 0x0020;
        const SECONDARY_BUS_RESET       = 0x0040;
        const FAST_BACK_TO_BACK_ENABLE  = 0x0080;
        const PRIMARY_DISCARD_TIMER     = 0x0100;
        const SECONDARY_DISCARD_TIMER   = 0x0200;
        const DISCARD_TIMER_STATUS      = 0x0400;
        const DISCARD_TIMER_SERR_ENABLED = 0x0800;
        const RESERVED_12               = 0x1000;
        const RESERVED_13               = 0x2000;
        const RESERVED_14               = 0x4000;
        const RESERVED_15               = 0x8000;
    }
}

/// A device on the PCI bus.
///
/// Although accessing configuration space may be expensive, it is not cached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PCIDevice {
    pub loc: Location,
    pub id: Identifier,
    pub command: Command,
    pub status: Status,
    pub cache_line_size: u8,
    pub latency_timer: u8,
    pub multifunction: bool,
    pub bist_capable: bool,
    pub bars: [Option<BAR>; 6],
    pub kind: DeviceKind,
    pub pic_interrupt_line: u8,
    pub interrupt_pin: Option<InterruptPin>,
    pub cspace_access_method: CSpaceAccessMethod,
    pub capabilities: Option<Vec<Capability>>,
}

pub enum PCIScanError {}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Prefetchable {
    Yes,
    No,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Type {
    Bits32,
    Bits64,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum DeviceKind {
    Device(DeviceDetails),
    PciBridge(PciBridgeDetails),
    CardbusBridge(CardbusBridgeDetails),
    Unknown,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct DeviceDetails {
    pub cardbus_cis_ptr: u32,
    pub subsystem_vendor_id: u16,
    pub subsystem_id: u16,
    pub expansion_rom_base_addr: u32,
    pub min_grant: u8,
    pub max_latency: u8,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct PciBridgeDetails {
    pub primary_bus: u8,
    pub secondary_bus: u8,
    pub subordinate_bus: u8,
    pub secondary_latency_timer: u8,
    pub io_base: u32,
    pub io_limit: u32,
    pub secondary_status: Status,
    pub mem_base: u32,
    pub mem_limit: u32,
    pub prefetchable_mem_base: u64,
    pub prefetchable_mem_limit: u64,
    pub expansion_rom_base_addr: u32,
    pub bridge_control: BridgeControl,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct CardbusBridgeDetails {
    pub socket_base_addr: u32,
    pub secondary_status: Status,
    pub pci_bus: u8,
    pub cardbus_bus: u8,
    pub subordinate_bus: u8,
    pub cardbus_latency_timer: u8,
    pub mem_base_0: u32,
    pub mem_limit_0: u32,
    pub mem_base_1: u32,
    pub mem_limit_1: u32,
    pub io_base_0: u32,
    pub io_limit_0: u32,
    pub io_base_1: u32,
    pub io_limit_1: u32,
    pub subsystem_device_id: u16,
    pub subsystem_vendor_id: u16,
    pub legacy_mode_base_addr: u32,
    pub bridge_control: BridgeControl,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum InterruptPin {
    INTA = 1,
    INTB,
    INTC,
    INTD,
}

bitflags! {
    pub struct CapabilityMSIMessageControl: u16 {
        const ADDR64_CAPABLE = 1 << 7;
        const MULTIPLE_MESSAGE_ENABLE_2 = 1 << 4;
        const MULTIPLE_MESSAGE_ENABLE_4 = 2 << 4;
        const MULTIPLE_MESSAGE_ENABLE_8 = 3 << 4;
        const MULTIPLE_MESSAGE_ENABLE_16 = 4 << 4;
        const MULTIPLE_MESSAGE_ENABLE_32 = 5 << 4;
        const MULTIPLE_MESSAGE_CAPABLE_2 = 1 << 1;
        const MULTIPLE_MESSAGE_CAPABLE_4 = 2 << 1;
        const MULTIPLE_MESSAGE_CAPABLE_8 = 3 << 1;
        const MULTIPLE_MESSAGE_CAPABLE_16 = 4 << 1;
        const MULTIPLE_MESSAGE_CAPABLE_32 = 5 << 1;
        const ENABLE = 1 << 0;
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct CapabilityMSIData {
    message_control: CapabilityMSIMessageControl,
    message_address: u64,
    message_data: u16,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct CapabilitySATAData {
    major_revision: u32,
    minor_revision: u32,
    bar_offset: u32,
    bar_location: u32,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct CapabilityPMData {
    pme_support: u32,
    d2_support: u32,
    d1_support: u32,
    aux_current: u32,
    dsi: u32,
    pme_clock: u32,
    version: u32,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct CapabilityEXPData {
    interrupt_message_number: u16,
    slot_implemented: u16,
    device_port_type: u16,
    cap_version: u16,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum CapabilityData {
    PM(CapabilityPMData),     // Power Management
    AGP,                      // Accelerated Graphics Part
    VPD,                      // Vital Product Data
    SLOTID,                   // Slot Identification
    MSI(CapabilityMSIData),   // Message Signalled Interrupts
    CHSWP,                    // CompactPCI HotSwap
    PCIX,                     // PCI-X
    HP,                       // HyperTransport
    VNDR,                     // Vendor-Specific
    DBG,                      // Debug port
    CCRC,                     // CompactPCI Central Resource Control
    SHPC,                     // PCI Standard Hot-Plug Controller
    SSVID,                    // Bridge subsystem vendor/device ID
    AGP3,                     // AGP Target PCI-PCI bridge
    SECDEV,                   // Secure Device
    EXP(CapabilityEXPData),   // PCI Express
    MSIX,                     // MSI-X
    SATA(CapabilitySATAData), // SATA Data/Index Conf.
    AF,                       // PCI Advanced Features
    Unknown(u8),
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct Capability {
    cap_ptr: u16,
    data: CapabilityData,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum BAR {
    Memory(u64, u32, Prefetchable, Type),
    IO(u32, u32),
}

impl BAR {
    pub unsafe fn decode<T: PortOps>(
        ops: &T,
        loc: Location,
        am: CSpaceAccessMethod,
        idx: u16,
    ) -> (Option<BAR>, usize) {
        let raw = am.read32(ops, loc, 16 + (idx << 2));
        am.write32(ops, loc, 16 + (idx << 2), !0);
        let len_encoded = am.read32(ops, loc, 16 + (idx << 2));
        am.write32(ops, loc, 16 + (idx << 2), raw);
        if raw == 0 && len_encoded == 0 {
            return (None, idx as usize + 1);
        }
        if raw & 1 == 0 {
            let mut bits64 = false;
            let base: u64 = match (raw & 0b110) >> 1 {
                0 => (raw & !0xF) as u64,
                2 => {
                    bits64 = true;
                    ((raw & !0xF) as u64)
                        | ((am.read32(ops, loc, 16 + ((idx + 1) << 2)) as u64) << 32)
                }
                _ => {
                    // A reserved type (or a function that went away and
                    // reads all ones): no BAR, and no panic over hardware.
                    warn!(
                        "pci: bad type in memory BAR {} of {:?}: {:#x}",
                        idx, loc, raw
                    );
                    return (None, idx as usize + 1);
                }
            };
            let len = !(len_encoded & !0xF).wrapping_add(1);
            (
                Some(BAR::Memory(
                    base,
                    len,
                    if raw & 0b1000 == 0 {
                        Prefetchable::No
                    } else {
                        Prefetchable::Yes
                    },
                    if bits64 { Type::Bits64 } else { Type::Bits32 },
                )),
                if bits64 { idx + 2 } else { idx + 1 } as usize,
            )
        } else {
            let len = !(len_encoded & !0x3) + 1;
            (Some(BAR::IO(raw & !0x3, len)), idx as usize + 1)
        }
    }
}

pub struct BusScan<'a, T: PortOps + 'a> {
    loc: Location,
    ops: &'a T,
    am: CSpaceAccessMethod,
}

impl<'a, T: PortOps> BusScan<'a, T> {
    fn done(&self) -> bool {
        if self.loc.bus == 255 && self.loc.device == 31 && self.loc.function == 7 {
            true
        } else {
            false
        }
    }

    fn increment(&mut self) {
        // TODO: Decide whether this is actually nicer than taking a u16 and incrementing until it
        // wraps.
        if self.loc.function < 7 {
            self.loc.function += 1;
            return;
        } else {
            self.loc.function = 0;
            if self.loc.device < 31 {
                self.loc.device += 1;
                return;
            } else {
                self.loc.device = 0;
                if self.loc.bus == 255 {
                    self.loc.device = 31;
                    self.loc.device = 7;
                } else {
                    self.loc.bus += 1;
                    return;
                }
            }
        }
    }
}

impl<'a, T: PortOps> ::core::iter::Iterator for BusScan<'a, T> {
    type Item = PCIDevice;
    #[inline]
    fn next(&mut self) -> Option<PCIDevice> {
        // FIXME: very naive atm, could be smarter and waste much less time by only scanning used
        // busses.
        let mut ret = None;
        loop {
            if self.done() {
                return ret;
            }
            unsafe {
                ret = probe_function(self.ops, self.loc, self.am);
            }
            self.increment();
            if ret.is_some() {
                return ret;
            }
        }
    }
}

/// The low two bits of a capability pointer are reserved.
const CAP_PTR_MASK: u16 = 0xFC;
/// A capability lives past the 64-byte standard header.
const CAP_PTR_MIN: u16 = 0x40;
/// At most this many capabilities fit between 0x40 and 0x100 (Linux's
/// `PCI_FIND_CAP_TTL`).
const CAP_MAX_STEPS: usize = 48;

pub unsafe fn probe_function<T: PortOps>(
    ops: &T,
    loc: Location,
    am: CSpaceAccessMethod,
) -> Option<PCIDevice> {
    // FIXME: it'd be more efficient to use read32 and decode separately.
    let vid = am.read16(ops, loc, 0);
    if vid == 0xFFFF {
        return None;
    }
    let did = am.read16(ops, loc, 2);
    debug!("PCI probe: {:#x?} {:#x} @ {:?}", did, vid, loc);

    let command = Command::from_bits_truncate(am.read16(ops, loc, 4));
    let status = Status::from_bits_truncate(am.read16(ops, loc, 6));
    let rid = am.read8(ops, loc, 8);
    let prog_if = am.read8(ops, loc, 9);
    let subclass = am.read8(ops, loc, 10);
    let class = am.read8(ops, loc, 11);
    let id = Identifier {
        vendor_id: vid,
        device_id: did,
        revision_id: rid,
        prog_if: prog_if,
        class: class,
        subclass: subclass,
    };
    let cache_line_size = am.read8(ops, loc, 12);
    let latency_timer = am.read8(ops, loc, 13);
    let bist_capable = am.read8(ops, loc, 15) & (1 << 7) != 0;
    let hdrty_mf = am.read8(ops, loc, 14);
    let hdrty = hdrty_mf & !(1 << 7);
    let mf = hdrty_mf & (1 << 7) != 0;
    let pic_interrupt_line = am.read8(ops, loc, 0x3C);
    let interrupt_pin = match am.read8(ops, loc, 0x3D) {
        1 => Some(InterruptPin::INTA),
        2 => Some(InterruptPin::INTB),
        3 => Some(InterruptPin::INTC),
        4 => Some(InterruptPin::INTD),
        _ => None,
    };
    let kind;
    let max;

    match hdrty {
        0 => {
            max = 6;
            kind = DeviceKind::Device(DeviceDetails {
                cardbus_cis_ptr: am.read32(ops, loc, 0x28),
                subsystem_vendor_id: am.read16(ops, loc, 0x2C),
                subsystem_id: am.read16(ops, loc, 0x2E),
                expansion_rom_base_addr: am.read32(ops, loc, 0x30),
                min_grant: am.read8(ops, loc, 0x3E),
                max_latency: am.read8(ops, loc, 0x3F),
            });
        }
        1 => {
            max = 2;
            kind = DeviceKind::PciBridge(PciBridgeDetails {
                primary_bus: am.read8(ops, loc, 0x18),
                secondary_bus: am.read8(ops, loc, 0x19),
                subordinate_bus: am.read8(ops, loc, 0x1a),
                secondary_latency_timer: am.read8(ops, loc, 0x1b),
                secondary_status: Status::from_bits_truncate(am.read16(ops, loc, 0x1e)),
                io_base: (am.read8(ops, loc, 0x1c) as u32 & 0xF0) << 8
                    | (am.read16(ops, loc, 0x30) as u32) << 16,
                io_limit: 0xFFF
                    | (am.read8(ops, loc, 0x1d) as u32 & 0xF0) << 8
                    | (am.read16(ops, loc, 0x32) as u32) << 16,
                mem_base: (am.read16(ops, loc, 0x20) as u32 & 0xFFF0) << 16,
                mem_limit: 0xFFFFF | (am.read16(ops, loc, 0x22) as u32 & 0xFFF0) << 16,
                prefetchable_mem_base: (am.read16(ops, loc, 0x24) as u64 & 0xFFF0) << 16
                    | am.read32(ops, loc, 0x28) as u64,
                prefetchable_mem_limit: 0xFFFFF
                    | (am.read16(ops, loc, 0x26) as u64 & 0xFFF0) << 16
                    | am.read32(ops, loc, 0x2c) as u64,
                expansion_rom_base_addr: am.read32(ops, loc, 0x38),
                bridge_control: BridgeControl::from_bits_truncate(am.read16(ops, loc, 0x3e)),
            });
        }
        2 => {
            max = 0;
            kind = DeviceKind::CardbusBridge(CardbusBridgeDetails {
                socket_base_addr: am.read32(ops, loc, 0x10),
                secondary_status: Status::from_bits_truncate(am.read16(ops, loc, 0x16)),
                pci_bus: am.read8(ops, loc, 0x18),
                cardbus_bus: am.read8(ops, loc, 0x19),
                subordinate_bus: am.read8(ops, loc, 0x1a),
                cardbus_latency_timer: am.read8(ops, loc, 0x1b),
                mem_base_0: am.read32(ops, loc, 0x1c),
                mem_limit_0: am.read32(ops, loc, 0x20),
                mem_base_1: am.read32(ops, loc, 0x24),
                mem_limit_1: am.read32(ops, loc, 0x28),
                io_base_0: am.read32(ops, loc, 0x2c),
                io_limit_0: am.read32(ops, loc, 0x30),
                io_base_1: am.read32(ops, loc, 0x34),
                io_limit_1: am.read32(ops, loc, 0x38),
                bridge_control: BridgeControl::from_bits_truncate(am.read16(ops, loc, 0x3e)),
                subsystem_device_id: am.read16(ops, loc, 0x40),
                subsystem_vendor_id: am.read16(ops, loc, 0x42),
                legacy_mode_base_addr: am.read32(ops, loc, 0x44),
            });
        }
        _ => {
            max = 0;
            kind = DeviceKind::Unknown;
            // Hardware's to get wrong, not ours: a debug kernel used to panic
            // here on a function that vanished between two reads.
            warn!(
                "pci: unknown device header type {} for {:?} {:?}",
                hdrty, loc, id
            );
        }
    };

    let mut capabilities = None;
    if status.contains(Status::CAPABILITIES_LIST) {
        let mut caps = Vec::new();
        // traverse capabilities list
        let mut cap_pointer = am.read8(ops, loc, 0x34) as u16 & CAP_PTR_MASK;
        let mut steps = 0;
        // Bounded the way Linux's `__pci_find_next_cap_ttl` is: a pointer
        // is dword aligned (its low two bits are reserved) and past the
        // standard header, the list has at most 48 entries, and an id of
        // 0xff is a function that answers all ones (gone, or never there).
        // Unbounded, a cyclic list or a surprise removal mid-probe looped
        // here forever, pushing onto `caps` until the heap ran out.
        while cap_pointer >= CAP_PTR_MIN && steps < CAP_MAX_STEPS {
            steps += 1;
            let cap_id = am.read8(ops, loc, cap_pointer);
            if cap_id == 0xFF {
                break;
            }
            let data = match cap_id {
                0x01 => {
                    let cap = am.read32(ops, loc, cap_pointer + 0x4);
                    CapabilityData::PM(CapabilityPMData {
                        pme_support: cap >> 27,
                        d2_support: (cap >> 26) & 0x1,
                        d1_support: (cap >> 25) & 0x1,
                        aux_current: (cap >> 22) & 0x7,
                        dsi: (cap >> 21) & 0x1,
                        pme_clock: (cap >> 19) & 0x1,
                        version: (cap >> 16) & 0x7,
                    })
                }
                0x02 => CapabilityData::AGP,
                0x03 => CapabilityData::VPD,
                0x04 => CapabilityData::SLOTID,
                0x05 => {
                    let message_control = CapabilityMSIMessageControl::from_bits_truncate(
                        am.read16(ops, loc, cap_pointer + 0x02),
                    );
                    let (addr, data) =
                        if message_control.contains(CapabilityMSIMessageControl::ADDR64_CAPABLE) {
                            // 64bit
                            let lo = am.read32(ops, loc, cap_pointer + 0x04) as u64;
                            let hi = am.read32(ops, loc, cap_pointer + 0x08) as u64;
                            let data = am.read16(ops, loc, cap_pointer + 0x0C);
                            ((hi << 32) | lo, data)
                        } else {
                            // 32bit
                            let addr = am.read32(ops, loc, cap_pointer + 0x04) as u64;
                            let data = am.read16(ops, loc, cap_pointer + 0x08);
                            (addr, data)
                        };
                    CapabilityData::MSI(CapabilityMSIData {
                        message_control: message_control,
                        message_address: addr,
                        message_data: data,
                    })
                }
                0x10 => {
                    let cap = am.read16(ops, loc, cap_pointer + 0x2);
                    CapabilityData::EXP(CapabilityEXPData {
                        interrupt_message_number: (cap >> 9) & 0b11111,
                        slot_implemented: (cap >> 8) & 0x1,
                        device_port_type: (cap >> 4) & 0xf,
                        cap_version: cap & 0xf,
                    })
                }
                0x11 => CapabilityData::MSIX,
                0x12 => {
                    let sata_cr0 = am.read32(ops, loc, cap_pointer);
                    let sata_cr1 = am.read32(ops, loc, cap_pointer + 0x4);
                    CapabilityData::SATA(CapabilitySATAData {
                        major_revision: (sata_cr0 >> 20) & 0xf,
                        minor_revision: (sata_cr0 >> 16) & 0xf,
                        bar_offset: (sata_cr1 >> 4) & 0xfffff,
                        bar_location: sata_cr1 & 0xf,
                    })
                }
                _ => CapabilityData::Unknown(cap_id),
            };
            caps.push(Capability {
                cap_ptr: cap_pointer,
                data: data,
            });
            cap_pointer = am.read8(ops, loc, cap_pointer + 1) as u16 & CAP_PTR_MASK;
        }
        capabilities = Some(caps);
    }

    let mut bars = [None, None, None, None, None, None];
    // Decoding off while the BARs hold all ones (see
    // `PortOps::bar_sizing_decode_off`), but not on a host bridge, which
    // Linux leaves alone too (`mmio_always_on`): some stop forwarding the
    // CPU's accesses to memory when told to. The command register is
    // written as a whole dword with zeros in Status, whose bits are
    // write-one-to-clear.
    let decode = command.bits() & 0x3;
    let host_bridge = class == 0x06 && subclass == 0x00;
    let decode_off = max > 0 && decode != 0 && !host_bridge && ops.bar_sizing_decode_off();
    if decode_off {
        am.write32(ops, loc, 0x04, (command.bits() & !0x3) as u32);
    }
    let mut i = 0;
    while i < max {
        let (bar, next) = BAR::decode(ops, loc, am, i as u16);
        debug!("BAR[{}]: {:x?}", i, bar);
        bars[i] = bar;
        i = next;
    }
    if decode_off {
        am.write32(ops, loc, 0x04, command.bits() as u32);
    }

    Some(PCIDevice {
        loc: loc,
        id: id,
        command: command,
        status: status,
        cache_line_size: cache_line_size,
        latency_timer: latency_timer,
        multifunction: mf,
        bist_capable: bist_capable,
        bars: bars,
        kind: kind,
        pic_interrupt_line: pic_interrupt_line,
        interrupt_pin: interrupt_pin,
        cspace_access_method: am,
        capabilities: capabilities,
    })
}

pub unsafe fn scan_bus<'a, T: PortOps>(ops: &'a T, am: CSpaceAccessMethod) -> BusScan<'a, T> {
    BusScan {
        loc: Location {
            bus: 0,
            device: 0,
            function: 0,
        },
        ops: ops,
        am: am,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    /// One function's 256 bytes of configuration space behind the legacy
    /// ports, with the number of reads it answered.
    struct Fake {
        space: RefCell<[u8; 256]>,
        latched: Cell<u32>,
        reads: Cell<usize>,
        /// The command register's decode bits at every BAR write, or-ed.
        decode_at_bar_write: Cell<u8>,
    }

    impl Fake {
        fn new() -> Self {
            let mut space = [0u8; 256];
            // vendor 0x8086, device 0x1234, a type 0 header, status says
            // there is a capability list.
            space[0..4].copy_from_slice(&[0x86, 0x80, 0x34, 0x12]);
            space[6] = 0x10;
            Self {
                space: RefCell::new(space),
                latched: Cell::new(0),
                reads: Cell::new(0),
                decode_at_bar_write: Cell::new(0),
            }
        }

        fn set(&self, at: usize, v: u8) {
            self.space.borrow_mut()[at] = v;
        }
    }

    impl PortOps for Fake {
        unsafe fn read8(&self, _: u16) -> u8 {
            unreachable!()
        }
        unsafe fn read16(&self, _: u16) -> u16 {
            unreachable!()
        }
        unsafe fn read32(&self, port: u32) -> u32 {
            assert_eq!(port, CONFIG_DATA as u32);
            self.reads.set(self.reads.get() + 1);
            let at = (self.latched.get() & 0xFC) as usize;
            let s = self.space.borrow();
            u32::from_le_bytes([s[at], s[at + 1], s[at + 2], s[at + 3]])
        }
        unsafe fn write8(&self, _: u16, _: u8) {
            unreachable!()
        }
        unsafe fn write16(&self, _: u16, _: u16) {
            unreachable!()
        }
        unsafe fn write32(&self, port: u32, val: u32) {
            if port == CONFIG_ADDRESS as u32 {
                self.latched.set(val);
            } else {
                let at = (self.latched.get() & 0xFC) as usize;
                let mut space = self.space.borrow_mut();
                if (0x10..0x28).contains(&at) {
                    // BARs read back as unimplemented whatever is written.
                    let d = self.decode_at_bar_write.get() | (space[4] & 0x3);
                    self.decode_at_bar_write.set(d);
                } else if at == 4 {
                    // Command, and Status's write-one-to-clear bits.
                    let b = val.to_le_bytes();
                    space[4] = b[0];
                    space[5] = b[1];
                    space[6] &= !b[2];
                    space[7] &= !b[3];
                } else {
                    space[at..at + 4].copy_from_slice(&val.to_le_bytes());
                }
            }
        }
    }

    const LOC: Location = Location {
        bus: 0,
        device: 3,
        function: 0,
    };

    fn caps(f: &Fake) -> Vec<u16> {
        let dev = unsafe { probe_function(f, LOC, CSpaceAccessMethod::IO) }.unwrap();
        dev.capabilities
            .unwrap()
            .iter()
            .map(|c| c.cap_ptr)
            .collect()
    }

    #[test]
    fn a_well_formed_list_is_walked_to_its_end() {
        let f = Fake::new();
        f.set(0x34, 0x40);
        f.set(0x40, 0x01); // PM
        f.set(0x41, 0x50);
        f.set(0x50, 0x10); // PCI Express
        f.set(0x51, 0x00);
        assert_eq!(caps(&f), [0x40, 0x50]);
    }

    #[test]
    fn a_cyclic_list_stops_after_48_entries() {
        let f = Fake::new();
        f.set(0x34, 0x40);
        f.set(0x40, 0x09);
        f.set(0x41, 0x48);
        f.set(0x48, 0x09);
        f.set(0x49, 0x40);
        let got = caps(&f);
        assert_eq!(got.len(), 48);
        // And it was not reading for long either.
        assert!(f.reads.get() < 48 * 4 + 64, "{} reads", f.reads.get());
    }

    #[test]
    fn a_pointer_to_itself_stops_too() {
        let f = Fake::new();
        f.set(0x34, 0x40);
        f.set(0x40, 0x09);
        f.set(0x41, 0x40);
        assert_eq!(caps(&f).len(), 48);
    }

    #[test]
    fn a_function_that_reads_all_ones_has_no_capabilities() {
        // Gone between the vendor id read and the walk: everything past the
        // id reads 0xff, the pointer included.
        let f = Fake::new();
        for at in 4..256 {
            f.set(at, 0xFF);
        }
        assert!(caps(&f).is_empty());
    }

    #[test]
    fn the_reserved_low_bits_of_a_pointer_are_masked_off() {
        let f = Fake::new();
        f.set(0x34, 0x43);
        f.set(0x40, 0x05);
        f.set(0x41, 0x52);
        f.set(0x50, 0x11);
        f.set(0x51, 0x00);
        assert_eq!(caps(&f), [0x40, 0x50]);
    }

    #[test]
    fn a_pointer_into_the_standard_header_ends_the_list() {
        let f = Fake::new();
        f.set(0x34, 0x40);
        f.set(0x40, 0x05);
        f.set(0x41, 0x10); // into the BARs
        assert_eq!(caps(&f), [0x40]);
        f.set(0x34, 0x3C);
        assert!(caps(&f).is_empty());
    }

    #[test]
    fn bars_are_sized_with_decoding_off_and_it_comes_back_on() {
        let f = Fake::new();
        f.set(4, 0x07);
        // Status: a capability list, and a master abort the driver has not
        // cleared yet, which the probe must not clear for it.
        f.set(7, 0x20);
        caps(&f);
        assert_eq!(f.decode_at_bar_write.get(), 0);
        let s = f.space.borrow();
        assert_eq!((s[4], s[5], s[6], s[7]), (0x07, 0x00, 0x10, 0x20));
    }

    #[test]
    fn a_host_bridge_keeps_decoding_while_sized() {
        let f = Fake::new();
        f.set(4, 0x06);
        f.set(0x0B, 0x06); // class: bridge
        f.set(0x0A, 0x00); // subclass: host
        caps(&f);
        assert_eq!(f.decode_at_bar_write.get(), 0x2);
        assert_eq!(f.space.borrow()[4], 0x06);
    }

    #[test]
    fn a_byte_and_a_word_write_land_where_they_are_aimed() {
        let f = Fake::new();
        let am = CSpaceAccessMethod::IO;
        unsafe {
            am.write8(&f, LOC, 0x3C, 0x0B);
            am.write8(&f, LOC, 0x3F, 0xA5);
            am.write16(&f, LOC, 0x42, 0xBEEF);
            am.write16(&f, LOC, 0x40, 0x0007);
        }
        let s = f.space.borrow();
        assert_eq!((s[0x3C], s[0x3D], s[0x3E], s[0x3F]), (0x0B, 0, 0, 0xA5));
        assert_eq!(&s[0x40..0x44], &[0x07, 0x00, 0xEF, 0xBE]);
    }
}
