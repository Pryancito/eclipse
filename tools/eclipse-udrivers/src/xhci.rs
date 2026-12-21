//! An xHCI USB controller the kernel left to userspace (`udriver=xhci@N`),
//! and the HID devices on its root ports: keyboards and pointers, which
//! `udrv-xhci` serves as `/dev/input/eventN` (`crate::usbhid` turns their
//! reports into events).
//!
//! One command ring, one event ring on interrupter 0, a ring per endpoint.
//! A device is enumerated as the spec has it (xHCI 1.2 §4.3): a port reset
//! for USB 2, a slot, an address, its descriptors, its configuration, and
//! one interrupt IN endpoint per HID interface, kept full of transfers.
//! What a transfer brings back is handed out by [`Xhci::service`].
//!
//! A USB disk (mass storage, bulk-only, SCSI) on a port is driven too: its
//! first LUN, through a bulk IN and a bulk OUT endpoint, which
//! [`Xhci::disk_io`] reads and writes for whoever serves it to the kernel.
//!
//! Hubs are driven as well, USB 2 and USB 3 (SuperSpeed) ones: their ports
//! powered, reset and watched through their status change endpoint, and
//! what is on them enumerated as on a root port, five tiers deep at most.
//! A USB 3 hub is two hubs to the controller: its SuperSpeed half on a
//! USB 3 port, its USB 2 half on the USB 2 port beside it, each driven on
//! its own.
//!
//! Not here yet: isochronous endpoints, disks whose blocks are not
//! 512 bytes, and an interface that is neither a boot keyboard, a pointer
//! with an X nor a disk.

use std::collections::VecDeque;
use std::fmt;
use std::ptr;
use std::sync::atomic::{fence, Ordering};
use std::time::Duration;

use crate::claim::Dma;
use crate::now_ns;
use crate::usbhid::{self, Keyboard, Pointer};

/// Bytes of DMA memory the driver takes, once: rings, contexts, buffers.
pub const DMA_SIZE: usize = 512 * 1024;
/// TRBs in each ring, the link TRB at its end included.
const RING_LEN: usize = 32;
const EVENT_LEN: usize = 128;
/// Transfers kept queued on each interrupt endpoint.
const IN_FLIGHT: usize = 8;
/// Slots asked for: more devices than a machine has on its root ports.
const MAX_SLOTS: u32 = 32;
/// How long a control transfer may take.
const DEADLINE_NS: u64 = 1_000_000_000;
/// How long a port must read the same before it is reset, how often it is
/// read while it does not, and how long that is waited for: Linux's
/// `HUB_DEBOUNCE_STABLE`, `HUB_DEBOUNCE_STEP` and `HUB_DEBOUNCE_TIMEOUT`.
const DEBOUNCE_STABLE: Duration = Duration::from_millis(100);
pub const DEBOUNCE_STEP: Duration = Duration::from_millis(25);
const DEBOUNCE_TIMEOUT: Duration = Duration::from_millis(1500);
/// How long a command may take before it is aborted, and how long the
/// abort may take: Linux's `XHCI_CMD_DEFAULT_TIMEOUT`. A controller busy
/// with a hub's worth of devices answers an Address Device or a Configure
/// Endpoint in more than a second now and then.
const COMMAND_DEADLINE_NS: u64 = 5_000_000_000;

// Capability registers.
const CAPLENGTH: usize = 0x00;
const HCSPARAMS1: usize = 0x04;
const HCSPARAMS2: usize = 0x08;
const HCCPARAMS1: usize = 0x10;
const DBOFF: usize = 0x14;
const RTSOFF: usize = 0x18;
// Operational registers.
const USBCMD: usize = 0x00;
const USBSTS: usize = 0x04;
const CRCR: usize = 0x18;
/// CRCR's Command Abort and Command Ring Running.
const CRCR_CA: u64 = 1 << 2;
const CRCR_CRR: u32 = 1 << 3;
const DCBAAP: usize = 0x30;
const CONFIG: usize = 0x38;
const PORTSC: usize = 0x400;
const CMD_RUN: u32 = 1;
const CMD_RESET: u32 = 1 << 1;
const CMD_INTE: u32 = 1 << 2;
const STS_HALTED: u32 = 1;
const STS_EINT: u32 = 1 << 3;
const STS_CNR: u32 = 1 << 11;
// Interrupter 0, in the runtime registers.
const IR0: usize = 0x20;
const IMAN: usize = 0x00;
const IMOD: usize = 0x04;
const ERSTSZ: usize = 0x08;
const ERSTBA: usize = 0x10;
const ERDP: usize = 0x18;
const IMAN_IP: u32 = 1;
const IMAN_IE: u32 = 1 << 1;
const ERDP_EHB: u64 = 1 << 3;
// PORTSC.
const PORT_CCS: u32 = 1;
const PORT_PED: u32 = 1 << 1;
const PORT_PR: u32 = 1 << 4;
const PORT_PP: u32 = 1 << 9;
/// Connect Status Change: CCS went one way or the other since it was last
/// cleared.
const PORT_CSC: u32 = 1 << 17;
const PORT_PRC: u32 = 1 << 21;
/// The bits that a write of 1 clears (the change bits) or that a write of
/// 1 acts on (PED disables the port, PR and WPR reset it): never written
/// back from a sample.
const PORT_CHANGES: u32 = 0x7f << 17;
const PORT_KEEP_OFF: u32 = PORT_CHANGES | PORT_PED | PORT_PR | (1 << 31);

// TRB types.
const TRB_NORMAL: u32 = 1;
const TRB_SETUP: u32 = 2;
const TRB_DATA: u32 = 3;
const TRB_STATUS: u32 = 4;
const TRB_LINK: u32 = 6;
const TRB_ENABLE_SLOT: u32 = 9;
const TRB_DISABLE_SLOT: u32 = 10;
const TRB_ADDRESS_DEVICE: u32 = 11;
const TRB_CONFIGURE_EP: u32 = 12;
const TRB_EVALUATE_CTX: u32 = 13;
const TRB_RESET_EP: u32 = 14;
const TRB_STOP_EP: u32 = 15;
const TRB_SET_TR_DEQUEUE: u32 = 16;
const TRB_NOOP: u32 = 8;
const TRB_CMD_NOOP: u32 = 23;
const EV_TRANSFER: u32 = 32;
const EV_COMMAND: u32 = 33;
const EV_PORT: u32 = 34;
const TRB_CYCLE: u32 = 1;
const TRB_TOGGLE: u32 = 1 << 1;
const TRB_ISP: u32 = 1 << 2;
const TRB_CHAIN: u32 = 1 << 4;
const TRB_IOC: u32 = 1 << 5;
const TRB_IDT: u32 = 1 << 6;
const TRB_DIR_IN: u32 = 1 << 16;
// Completion codes.
const CC_SUCCESS: u32 = 1;
const CC_STALL: u32 = 6;
const CC_SHORT: u32 = 13;
const CC_CONTEXT_STATE: u32 = 19;
const CC_CMD_RING_STOPPED: u32 = 24;

/// Whether a transfer event's completion code leaves its endpoint Halted,
/// so that it runs again only after Reset Endpoint and Set TR Dequeue
/// Pointer (xHCI 1.2 §4.8.3, table 6-90), as the kernel's xHCI driver has
/// it (`cc_halts_endpoint` in drivers/src/usb/xhci_hid.rs). The codes that
/// do not: success and a short packet, Ring Underrun and Overrun (14, 15,
/// isochronous), Event Ring Full (21), Missed Service (23: a service
/// interval skipped on a busy bus), and the answers to a command (24-28:
/// a ring stopped, a command aborted, an endpoint stopped). Anything else
/// -- a STALL, but also a Transaction Error (4: a cable, a hub's
/// translator), Babble (3), a Split Transaction Error (36) or a code not
/// known -- halts it: a doorbell on it then does nothing, and its
/// transfers never come back.
pub fn cc_halts_endpoint(cc: u32) -> bool {
    !matches!(
        cc,
        CC_SUCCESS | CC_SHORT | 14 | 15 | 21 | 23 | 24 | 25 | 26 | 27 | 28
    )
}

// Descriptors and requests.
const DESC_DEVICE: u16 = 1;
const DESC_CONFIG: u16 = 2;
const DESC_STRING: u16 = 3;
const DESC_INTERFACE: u8 = 4;
const DESC_ENDPOINT: u8 = 5;
const DESC_HID: u8 = 0x21;
const DESC_REPORT: u16 = 0x22;
/// SuperSpeed Endpoint Companion (USB 3.2 §9.6.7), six bytes, which
/// follows the endpoint descriptor it belongs to.
const DESC_SS_COMPANION: u8 = 0x30;
const REQ_GET_DESCRIPTOR: u8 = 6;
const REQ_SET_CONFIGURATION: u8 = 9;
const HID_SET_REPORT: u8 = 0x09;
const HID_SET_IDLE: u8 = 0x0a;
const HID_SET_PROTOCOL: u8 = 0x0b;
const CLASS_HID: u8 = 3;
const CLASS_HUB: u8 = 9;
const DESC_HUB: u16 = 0x29;
/// A SuperSpeed hub's descriptor (USB 3.2 §10.15.2.1).
const DESC_SS_HUB: u16 = 0x2a;
/// SET_HUB_DEPTH: a SuperSpeed hub's tier, for its route strings.
const REQ_SET_HUB_DEPTH: u8 = 12;
const REQ_GET_STATUS: u8 = 0;
const REQ_CLEAR_FEATURE: u8 = 1;
const REQ_SET_FEATURE: u8 = 3;
// Hub port features and status bits (USB 2.0 §11.24.2).
const HUB_PORT_RESET: u16 = 4;
const HUB_PORT_POWER: u16 = 8;
const HUB_C_PORT_CONNECTION: u16 = 16;
const HUB_PORT_CHANGES: [u16; 5] = [16, 17, 18, 19, 20];
const HUB_STATUS_CONNECTED: u16 = 1;
const HUB_STATUS_LOW_SPEED: u16 = 1 << 9;
const HUB_STATUS_HIGH_SPEED: u16 = 1 << 10;
const HUB_CHANGE_CONNECTION: u16 = 1;
const HUB_CHANGE_RESET: u16 = 1 << 4;
// A SuperSpeed hub's port changes and what clears each (USB 3.2
// §10.16.2.6): connection, over-current, reset, warm reset, link state,
// config error.
const SS_HUB_PORT_CHANGES: [(u16, u16); 6] = [
    (1, 16),
    (1 << 3, 19),
    (1 << 4, 20),
    (1 << 5, 29),
    (1 << 6, 25),
    (1 << 7, 26),
];
/// How many tiers of hubs a route string names.
const MAX_TIERS: u32 = 5;
const CLASS_STORAGE: u8 = 8;
const STORAGE_SCSI: u8 = 6;
const STORAGE_BULK_ONLY: u8 = 0x50;
/// A bulk-only mass storage reset, and the request for the last LUN.
const BOT_RESET: u8 = 0xff;
const CBW_SIGNATURE: u32 = 0x4342_5355;
const CSW_SIGNATURE: u32 = 0x5342_5355;
const CBW_LEN: usize = 31;
const CSW_LEN: usize = 13;
/// What one TRB moves at most, and the boundary it may not cross.
const TRB_MAX: u64 = 64 * 1024;
/// The sector a disk is served in.
pub const SECTOR: usize = 512;
const LANG_EN_US: u16 = 0x0409;

// Port speeds (PORTSC bits 10-13, the default protocol speed IDs).
const SPEED_FULL: u32 = 1;
const SPEED_LOW: u32 = 2;
const SPEED_HIGH: u32 = 3;

/// A TRB: four little-endian words.
pub type Trb = [u32; 4];

fn trb_type(t: &Trb) -> u32 {
    t[3] >> 10 & 0x3f
}

/// ASMedia's ASM1042A, ASM1142, ASM2142 and ASM3142 (vendor 0x1b21):
/// HCCPARAMS1 says 64-bit addresses, but they do not drive them all
/// (Linux's `XHCI_NO_64BIT_SUPPORT` in `xhci-pci.c`).
const NO_64BIT: [u32; 4] = [0x1b21_1142, 0x1b21_1242, 0x1b21_2142, 0x1b21_3242];

/// Whether a controller whose HCCPARAMS1 is `hcc1` and whose PCI identity
/// is `pci_id` (`vendor << 16 | device`, 0 when the kernel did not say)
/// must have all its DMA memory below 4 GiB: one that says it has no
/// 64-bit addressing (AC64 clear), or a part known to lie about it.
pub fn dma32(hcc1: u32, pci_id: u32) -> bool {
    hcc1 & 1 == 0 || NO_64BIT.contains(&pci_id)
}

/// [`dma32`] of the controller whose registers are at `regs`.
///
/// # Safety
/// `regs` is the claimed BAR, mapped.
pub unsafe fn needs_dma32(regs: *mut u8, size: usize, pci_id: u32) -> bool {
    if !inside(HCCPARAMS1, 4, size) {
        // A BAR too small to hold HCCPARAMS1 is no xHCI controller:
        // `Xhci::new` says so, with the size, a moment later.
        return false;
    }
    dma32(Regs { at: regs, size }.r32(HCCPARAMS1), pci_id)
}

/// Whether `bytes` bytes at offset `at` are inside a window of `size`
/// bytes. Every offset the controller itself names (CAPLENGTH, DBOFF,
/// RTSOFF, the extended capabilities) goes through this, with checked
/// arithmetic: a register that reads as rubbish, a BAR smaller than its
/// datasheet says or a capability chain the firmware left half written
/// would otherwise have the driver read and write outside the mapping.
pub fn inside(at: usize, bytes: usize, size: usize) -> bool {
    at.checked_add(bytes).is_some_and(|end| end <= size)
}

/// The registers, from the start of the claimed BAR, and how many bytes of
/// it were claimed. Every offset reached through this is one
/// [`Xhci::new`] proved [`inside`] before the controller was started, so
/// the accessors need no check of their own; the debug assertions are
/// there to catch a window that a later change forgets to prove.
struct Regs {
    at: *mut u8,
    size: usize,
}

impl Regs {
    fn r8(&self, at: usize) -> u8 {
        debug_assert!(inside(at, 1, self.size), "{at:#x} is outside the BAR");
        // SAFETY: a register inside the claimed BAR, mapped for good.
        unsafe { ptr::read_volatile(self.at.add(at)) }
    }
    fn r32(&self, at: usize) -> u32 {
        debug_assert!(inside(at, 4, self.size), "{at:#x} is outside the BAR");
        // SAFETY: as above.
        unsafe { ptr::read_volatile(self.at.add(at).cast::<u32>()) }
    }
    fn w32(&self, at: usize, v: u32) {
        debug_assert!(inside(at, 4, self.size), "{at:#x} is outside the BAR");
        // SAFETY: as above.
        unsafe { ptr::write_volatile(self.at.add(at).cast::<u32>(), v) }
    }
    fn w64(&self, at: usize, v: u64) {
        self.w32(at, v as u32);
        self.w32(at + 4, (v >> 32) as u32);
    }
}

/// The capability registers, which every offset below is read out of:
/// through HCCPARAMS1 at 0x10, and RTSOFF at 0x18, is 0x1c bytes.
const CAP_REGS: usize = 0x1c;
/// The operational registers through the port registers of `ports` ports
/// (xHCI 1.2 §5.4): PORTSC at 0x400 and 0x10 bytes a port.
fn op_regs(ports: u8) -> usize {
    PORTSC + 0x10 * ports as usize
}
/// The doorbells: one of four bytes for the controller and one a slot.
const DOORBELLS: usize = 4 * (MAX_SLOTS as usize + 1);
/// The runtime registers through interrupter 0, the only one used.
const RUNTIME_REGS: usize = IR0 + 0x20;

/// How many extended capabilities are walked at most. Each one's `next`
/// is a positive offset from the one before, so the walk only ever moves
/// forward and the window ends it; this is the belt to that brace, for a
/// chain whose `next` is somehow zero-extended into a loop.
const MOST_CAPS: u32 = 64;

/// USB Legacy Support and Supported Protocol, the two extended
/// capabilities this driver acts on (xHCI 1.2 table 7-1).
const CAP_LEGACY: u32 = 1;
const CAP_PROTOCOL: u32 = 2;

/// How many bytes of an extended capability of id `id` the walk touches:
/// four for the header, and more for the two it acts on -- USB Legacy
/// Support reads and writes USBLEGCTLSTS at +4, and Supported Protocol
/// reads its third word at +8. Nothing past what is counted here is ever
/// read, so this is what has to be [`inside`] the BAR.
pub fn cap_bytes(id: u32) -> usize {
    match id {
        CAP_LEGACY => 8,
        CAP_PROTOCOL => 12,
        _ => 4,
    }
}

/// Where the extended capability after the one at `at`, whose header is
/// `cap`, begins: `None` ends the chain. `next` is counted in dwords from
/// the capability itself, so a chain can only ever run forward and the end
/// of the BAR stops it -- there is no offset that takes the walk back to
/// one it has already read, and so no cycle.
pub fn next_cap(at: usize, cap: u32) -> Option<usize> {
    match (cap >> 8 & 0xff) as usize {
        0 => None,
        next => at.checked_add(next << 2),
    }
}

const PAGE: usize = 4096;

/// Where `len` bytes aligned to `align` go at or after offset `at`: inside
/// one page when they fit one, as the spec wants of contexts (xHCI 1.2
/// table 6-1) and keeps rings inside their 64 KiB.
fn place(at: usize, len: usize, align: usize) -> usize {
    let a = at.next_multiple_of(align);
    if len <= PAGE && a / PAGE != (a + len - 1) / PAGE {
        a.next_multiple_of(PAGE)
    } else {
        a
    }
}

/// The offsets of a block of DMA memory handed out and given back: what was
/// given back is handed out again before the block's untouched end is, the
/// best fit first, and pieces given back next to one another are one. A
/// device plugged in and out takes and gives back the same pieces, so that
/// any number of plugs fits in the block.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Arena {
    len: usize,
    /// Where the part never handed out starts.
    next: usize,
    /// What was given back, by offset: (offset, length), none touching.
    free: Vec<(usize, usize)>,
}

impl Arena {
    pub fn new(len: usize) -> Arena {
        Arena {
            len,
            ..Arena::default()
        }
    }

    /// The offset of `len` bytes aligned to `align`, or `None` when there
    /// is no room.
    pub fn take(&mut self, len: usize, align: usize) -> Option<usize> {
        let mut best: Option<(usize, usize, usize)> = None;
        for (i, &(off, n)) in self.free.iter().enumerate() {
            let at = place(off, len, align);
            if at + len <= off + n && best.is_none_or(|(_, _, spare)| n - len < spare) {
                best = Some((i, at, n - len));
            }
        }
        if let Some((i, at, _)) = best {
            let (off, n) = self.free.remove(i);
            self.give(off, at - off);
            self.give(at + len, off + n - at - len);
            return Some(at);
        }
        let at = place(self.next, len, align);
        if at + len > self.len {
            return None;
        }
        let (before, padding) = (self.next, at - self.next);
        self.next = at + len;
        self.give(before, padding);
        Some(at)
    }

    /// `len` bytes at `off`, handed out by [`Arena::take`], back.
    pub fn give(&mut self, off: usize, len: usize) {
        if len == 0 {
            return;
        }
        let i = self.free.partition_point(|&(o, _)| o < off);
        self.free.insert(i, (off, len));
        if i + 1 < self.free.len() && off + len == self.free[i + 1].0 {
            self.free[i].1 += self.free.remove(i + 1).1;
        }
        if i > 0 && self.free[i - 1].0 + self.free[i - 1].1 == off {
            self.free[i - 1].1 += self.free.remove(i).1;
        }
        // What ends where the untouched part starts is part of it again.
        if let Some(&(o, n)) = self.free.last() {
            if o + n == self.next {
                self.next = o;
                self.free.pop();
            }
        }
    }

    /// How many bytes are handed out.
    pub fn used(&self) -> usize {
        self.next - self.free.iter().map(|&(_, n)| n).sum::<usize>()
    }
}

/// DMA memory handed out from one block, which the process has for good:
/// what a device had goes back when its slot is disabled.
struct Mem {
    ptr: *mut u8,
    daddr: u64,
    arena: Arena,
}

impl Mem {
    /// `len` zeroed bytes aligned to `align`, inside one page when they fit
    /// one.
    fn take(&mut self, len: usize, align: usize) -> Result<(*mut u8, u64), String> {
        let at = self.arena.take(len, align).ok_or("out of DMA memory")?;
        // SAFETY: inside the block, which is this process's for good.
        let p = unsafe { self.ptr.add(at) };
        // SAFETY: as above; nothing has these bytes now.
        unsafe { p.write_bytes(0, len) };
        Ok((p, self.daddr + at as u64))
    }

    /// `len` bytes at `daddr`, which [`Mem::take`] handed out and the
    /// controller no longer reaches for, back.
    fn give(&mut self, daddr: u64, len: usize) {
        self.arena.give((daddr - self.daddr) as usize, len);
    }
}

/// Where the next TRB of a producer ring goes. The last entry is the link
/// back to the first, and the cycle bit flips each time round.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Producer {
    pub len: usize,
    pub enq: usize,
    pub cycle: bool,
}

impl Producer {
    pub fn new(len: usize) -> Producer {
        Producer {
            len,
            enq: 0,
            cycle: true,
        }
    }

    /// Take the entry for the next TRB: its index, its cycle bit, and
    /// whether the link after it must now be handed over (with the cycle
    /// it had) because the ring wraps.
    pub fn advance(&mut self) -> (usize, bool, Option<bool>) {
        let (at, cycle) = (self.enq, self.cycle);
        self.enq += 1;
        let mut link = None;
        if self.enq == self.len - 1 {
            link = Some(self.cycle);
            self.enq = 0;
            self.cycle = !self.cycle;
        }
        (at, cycle, link)
    }
}

/// Where the consumer of the event ring is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Consumer {
    pub len: usize,
    pub deq: usize,
    pub cycle: bool,
}

impl Consumer {
    /// Whether an entry with cycle bit `c` is the controller's new one;
    /// then step past it.
    pub fn take(&mut self, c: bool) -> bool {
        if c != self.cycle {
            return false;
        }
        self.deq += 1;
        if self.deq == self.len {
            self.deq = 0;
            self.cycle = !self.cycle;
        }
        true
    }
}

/// A ring the driver fills: the command ring or a transfer ring.
struct Ring {
    ptr: *mut Trb,
    daddr: u64,
    at: Producer,
}

impl Ring {
    fn new(mem: &mut Mem, len: usize) -> Result<Ring, String> {
        mem.take(len * 16, 64).map(|p| Ring::at(p, len))
    }

    /// A ring of `len` TRBs in memory already taken.
    fn at((p, daddr): (*mut u8, u64), len: usize) -> Ring {
        Ring {
            ptr: p.cast(),
            daddr,
            at: Producer::new(len),
        }
    }

    fn write(&self, i: usize, t: Trb) {
        // SAFETY: `i` is an entry of the ring. The word with the cycle bit
        // goes last: with it the TRB is the controller's.
        unsafe {
            let e = self.ptr.add(i).cast::<u32>();
            for (w, v) in t.iter().enumerate().take(3) {
                ptr::write_volatile(e.add(w), *v);
            }
            fence(Ordering::SeqCst);
            ptr::write_volatile(e.add(3), t[3]);
        }
    }

    /// Queue `t` (its cycle bit is set here): where the controller sees it.
    fn push(&mut self, mut t: Trb) -> u64 {
        let (i, cycle, link) = self.at.advance();
        t[3] = t[3] & !TRB_CYCLE | cycle as u32;
        self.write(i, t);
        if let Some(c) = link {
            let back = [
                self.daddr as u32,
                (self.daddr >> 32) as u32,
                0,
                TRB_LINK << 10 | TRB_TOGGLE | c as u32,
            ];
            self.write(self.at.len - 1, back);
        }
        self.daddr + i as u64 * 16
    }

    /// Make room for a TD of `n` TRBs before the link: a TD that went over
    /// it would need the link to chain it. No-ops fill the rest of the lap.
    fn room(&mut self, n: usize) {
        if n < self.at.len - 1 {
            while self.at.len - 1 - self.at.enq < n {
                self.push([0, 0, 0, TRB_NOOP << 10]);
            }
        }
    }

    /// The dequeue pointer, with its cycle state, a context starts it with.
    fn dequeue(&self) -> u64 {
        (self.daddr + self.at.enq as u64 * 16) | self.at.cycle as u64
    }
}

/// The setup stage of a control request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Setup {
    pub request_type: u8,
    pub request: u8,
    pub value: u16,
    pub index: u16,
    pub length: u16,
}

impl Setup {
    fn get_descriptor(kind: u16, index: u8, lang: u16, length: u16) -> Setup {
        Setup {
            request_type: 0x80,
            request: REQ_GET_DESCRIPTOR,
            value: kind << 8 | index as u16,
            index: lang,
            length,
        }
    }

    fn device_in(&self) -> bool {
        self.request_type & 0x80 != 0
    }

    /// The setup TRB of the request: its eight bytes in place of a
    /// pointer, and which data stage follows.
    pub fn trb(&self) -> Trb {
        let trt = match (self.length, self.device_in()) {
            (0, _) => 0,
            (_, false) => 2,
            (_, true) => 3,
        };
        [
            self.request_type as u32 | (self.request as u32) << 8 | (self.value as u32) << 16,
            self.index as u32 | (self.length as u32) << 16,
            8,
            TRB_SETUP << 10 | TRB_IDT | trt << 16,
        ]
    }
}

/// The interval an interrupt endpoint's context takes: an exponent of
/// 125 µs. A full- or low-speed `bInterval` is in frames of 1 ms; a high-
/// or super-speed one is already an exponent, plus one (xHCI 1.2 §6.2.3.6).
pub fn interval(speed: u32, b_interval: u8) -> u32 {
    match speed {
        SPEED_FULL | SPEED_LOW => {
            let frames = (b_interval.max(1) as u32) * 8;
            (31 - frames.leading_zeros()).clamp(3, 10)
        }
        _ => (b_interval.max(1) as u32 - 1).min(15),
    }
}

/// What a periodic endpoint's descriptors say beyond its largest packet.
///
/// A High-Speed interrupt or isochronous endpoint may move more than one
/// transaction a microframe, and says so in bits 12:11 of
/// `wMaxPacketSize`, which used to be masked off and thrown away. A
/// SuperSpeed one says it in a SuperSpeed Endpoint Companion Descriptor
/// of its own, which was not read at all.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Burst {
    /// `wMaxPacketSize` bits 12:11: the extra transactions a microframe of
    /// a High-Speed endpoint. 3 is reserved.
    pub extra: u8,
    /// `bMaxBurst` and `wBytesPerInterval` of its SuperSpeed companion,
    /// when it has one.
    pub companion: Option<(u8, u16)>,
}

impl Burst {
    /// What an endpoint descriptor's `wMaxPacketSize` says, with no
    /// companion yet.
    fn of(w_max_packet: u16) -> Burst {
        Burst {
            extra: (w_max_packet >> 11 & 3) as u8,
            companion: None,
        }
    }
}

/// The Max Burst Size and Max ESIT Payload of a periodic endpoint's
/// context (xHCI 1.2 §4.8.2, §6.2.3.4 and §6.2.3.8), from its largest
/// packet `mps`, what its descriptors said past that, and the device's
/// speed. Both come back zero and `mps` for the simple case, which is what
/// the driver wrote for every endpoint before.
///
/// Max ESIT Payload is the bytes one service interval moves: the packet
/// times the transactions of the interval, or what the SuperSpeed
/// companion says outright. A controller told one packet where the
/// endpoint moves three leaves the other two unscheduled, and the device
/// enumerates and reports nothing, or reports a third of what it has.
///
/// The payload always fits the sixteen bits the context has for it, so the
/// Hi half of word 0, which is for Large ESIT Payload only, stays zero:
/// the largest packet is eleven bits (0x7ff) and a burst sixteen packets,
/// which is 32752, and `wBytesPerInterval` is itself sixteen bits.
pub fn periodic_burst(mps: u16, burst: Burst, speed: u32) -> (u32, u32) {
    let mps = mps as u32;
    if speed > SPEED_HIGH {
        let Some((max_burst, per_interval)) = burst.companion else {
            // SuperSpeed without a companion: against the spec, and then
            // one packet an interval is all that can be said of it.
            return (0, mps);
        };
        // `bMaxBurst` is the packets of a burst less one, 15 at most.
        let max_burst = u32::from(max_burst).min(15);
        let esit = match u32::from(per_interval) {
            0 => mps * (max_burst + 1),
            said => said,
        };
        (max_burst, esit)
    } else if speed == SPEED_HIGH {
        // 3 is reserved: taken as the two the field can mean.
        let extra = u32::from(burst.extra).min(2);
        (extra, mps * (extra + 1))
    } else {
        // Low and full speed: one transaction a frame, always.
        (0, mps)
    }
}

/// Words 0, 1 and 4 of an interrupt IN endpoint's context (xHCI 1.2
/// §6.2.3), for an endpoint of `mps` bytes every `b_interval` on a device
/// at `speed`, whose descriptors said [`Burst`].
///
/// Word 0 is the Interval; word 1 the error count, the endpoint type, the
/// **Max Burst Size** and the largest packet; word 4 the Average TRB
/// Length, which is one buffer and so one packet, and the **Max ESIT
/// Payload Lo**, which is the whole interval. The two in bold were written
/// as zero and as the packet: a controller told one packet where the
/// endpoint moves three leaves the other two unscheduled.
pub fn interrupt_in_context(speed: u32, b_interval: u8, mps: u16, burst: Burst) -> [u32; 3] {
    let (max_burst, esit) = periodic_burst(mps.max(1), burst, speed);
    let mps = u32::from(mps.max(1));
    [
        interval(speed, b_interval) << 16,
        3 << 1 | 7 << 3 | max_burst << 8 | mps << 16,
        mps | esit << 16,
    ]
}

/// The largest packet endpoint 0 takes before its descriptor says.
fn first_ep0_packet(speed: u32) -> u32 {
    match speed {
        SPEED_LOW => 8,
        SPEED_FULL | SPEED_HIGH => 64,
        _ => 512,
    }
}

/// The bytes of each buffer queued on a HID's interrupt IN endpoint whose
/// packets are `mps` bytes at most: a boot protocol report is 8 bytes (a
/// keyboard's) or fewer, so a high-speed endpoint's 1024 need not be kept
/// [`IN_FLIGHT`] times over for it.
pub fn report_buffer(mps: usize, boot_protocol: bool) -> usize {
    if boot_protocol {
        mps.clamp(1, 64)
    } else {
        mps.max(1)
    }
}

/// A HID interface in a configuration descriptor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HidIface {
    pub number: u8,
    pub subclass: u8,
    pub protocol: u8,
    /// Its interrupt IN endpoint: address, largest packet, `bInterval`.
    pub endpoint: (u8, u16, u8),
    /// What its descriptors say past the largest packet: see [`Burst`].
    pub burst: Burst,
    /// How long its report descriptor is.
    pub report_len: u16,
}

/// The configuration's value, and its HID interfaces that have an
/// interrupt IN endpoint.
pub fn hid_interfaces(config: &[u8]) -> (u8, Vec<HidIface>) {
    let value = config.get(5).copied().unwrap_or(1);
    let mut out = Vec::new();
    let mut cur: Option<HidIface> = None;
    let mut i = 0;
    while i + 2 <= config.len() {
        let len = config[i] as usize;
        if len < 2 || i + len > config.len() {
            break;
        }
        let d = &config[i..i + len];
        match d[1] {
            DESC_INTERFACE if len >= 9 => {
                out.extend(cur.take().filter(|c| c.endpoint.0 != 0));
                // Only the alternate setting the device is on. This
                // driver never sends SET_INTERFACE, so a device is on
                // setting 0 and the endpoints of the others are not
                // live; taken as interfaces of their own they are a
                // second entry with the same number and, usually, the
                // same endpoint address as the first.
                if d[5] == CLASS_HID && d[3] == 0 {
                    cur = Some(HidIface {
                        number: d[2],
                        subclass: d[6],
                        protocol: d[7],
                        endpoint: (0, 0, 0),
                        burst: Burst::default(),
                        report_len: 0,
                    });
                }
            }
            DESC_HID if len >= 9 => {
                if let Some(c) = cur.as_mut() {
                    // The first class descriptor it names is the report's.
                    if d[6] as u16 == DESC_REPORT {
                        c.report_len = u16::from_le_bytes([d[7], d[8]]);
                    }
                }
            }
            DESC_ENDPOINT if len >= 7 => {
                if let Some(c) = cur.as_mut() {
                    let interrupt_in = d[3] & 3 == 3 && d[2] & 0x80 != 0;
                    if interrupt_in && c.endpoint.0 == 0 {
                        let w = u16::from_le_bytes([d[4], d[5]]);
                        c.endpoint = (d[2], w & 0x7ff, d[6]);
                        c.burst = Burst::of(w);
                    }
                }
            }
            // The companion belongs to the endpoint before it, so it only
            // counts while that endpoint is the one being driven.
            DESC_SS_COMPANION if len >= 6 => {
                if let Some(c) = cur.as_mut() {
                    if c.endpoint.0 != 0 && c.burst.companion.is_none() {
                        c.burst.companion = Some((d[2], u16::from_le_bytes([d[4], d[5]])));
                    }
                }
            }
            _ => {}
        }
        i += len;
    }
    out.extend(cur.take().filter(|c| c.endpoint.0 != 0));
    (value, out)
}

/// The number of an endpoint's context in a device, its Device Context
/// Index: xHCI 1.2 §4.5.1, `(address & 0xf) * 2 + direction`, where an
/// IN endpoint's direction is one. The controller has ONE context per
/// endpoint, so two interfaces that name the same endpoint address are
/// the same endpoint.
pub fn endpoint_dci(addr: u8) -> u8 {
    (addr & 0xf) * 2 + 1
}

/// What a Reset Endpoint's completion code says: `Ok(true)` the endpoint
/// was reset, `Ok(false)` it was not halted after all (Context State
/// Error: a code that halts most endpoints did not halt this one), and
/// `Err(cc)` the controller refused the command, so the endpoint is
/// STILL halted.
///
/// That last case used to be read as "reset done": a halted endpoint was
/// then marked healthy, and a halted endpoint transfers nothing, so no
/// interrupt of its own ever comes to try it again. The device went mute
/// for good with nothing said anywhere. Now it is an error, the endpoint
/// keeps its `stalled` mark, and `stall_watch` asks again every 100 ms.
pub fn reset_endpoint_took(cc: u32) -> Result<bool, u32> {
    match cc {
        CC_SUCCESS => Ok(true),
        CC_CONTEXT_STATE => Ok(false),
        refused => Err(refused),
    }
}

/// What a Stop Endpoint's or a Reset Endpoint's completion code says
/// about an endpoint being brought back: `Ok(true)` the command did its
/// work, `Ok(false)` the endpoint was in the other state already (xHCI 1.2
/// §4.6.9 and §4.6.8: a halted endpoint refuses the stop and a running one
/// refuses the reset, each with a Context State Error, and a stopped one
/// refuses both), and `Err(cc)` the controller refusing for another
/// reason, which leaves the endpoint where it was with whatever it had
/// queued.
///
/// The two commands are sent one after the other for that reason, and one
/// of them answering Context State Error is no failure. What is a failure,
/// and used to be read as "the endpoint is stopped", is any other code:
/// see [`Xhci::restart_endpoint`].
pub fn stop_or_reset_took(cc: u32) -> Result<bool, u32> {
    match cc {
        CC_SUCCESS => Ok(true),
        CC_CONTEXT_STATE => Ok(false),
        refused => Err(refused),
    }
}

/// An endpoint that could not be proven to have stopped: which command of
/// the recovery it was, and what the controller said of it.
///
/// What the controller still holds differs by case, and the driver may not
/// touch the endpoint's buffers in any of them: a refused command leaves
/// the endpoint where it was, with its ring and everything the ring names
/// still the controller's; a command that never answered may still be
/// running, which is worse, because what it names can change at any
/// moment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stuck {
    /// The command: "stop endpoint", "reset endpoint", "set dequeue".
    pub what: &'static str,
    /// The completion code it answered, `None` when it never answered and
    /// the controller is not known to have finished with it.
    pub cc: Option<u32>,
}

impl fmt::Display for Stuck {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.cc {
            Some(cc) => write!(
                f,
                "{}: completion code {cc}; the endpoint is where it was",
                self.what
            ),
            None => write!(
                f,
                "{}: the controller never answered; it may still be running it",
                self.what
            ),
        }
    }
}

/// The HID interfaces to drive, one per interrupt IN endpoint, and the
/// ones left out because an earlier interface already drives their
/// endpoint.
///
/// A device may name one endpoint from two interfaces (a cheap keyboard
/// whose second interface repeats the first's address). Configuring both
/// wrote the endpoint's one context twice, so the controller ran the
/// SECOND interface's ring while the first kept its own buffers; every
/// transfer event then found the FIRST interface by `(slot, dci)`, failed
/// to match the buffer it carried, and was dropped without requeueing it.
/// After eight of those the endpoint had nothing queued and the device
/// went mute for good -- fully enumerated, both nodes served, not one key.
pub fn one_per_endpoint(ifaces: Vec<HidIface>) -> (Vec<HidIface>, Vec<HidIface>) {
    let mut taken: Vec<u8> = Vec::new();
    let mut driven = Vec::new();
    let mut left = Vec::new();
    for f in ifaces {
        let dci = endpoint_dci(f.endpoint.0);
        if taken.contains(&dci) {
            left.push(f);
        } else {
            taken.push(dci);
            driven.push(f);
        }
    }
    (driven, left)
}

/// A disk's interface in a configuration descriptor: bulk-only SCSI, with
/// a bulk IN and a bulk OUT endpoint (address and largest packet each).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiskIface {
    pub number: u8,
    pub bulk_in: (u8, u16),
    pub bulk_out: (u8, u16),
}

/// The first interrupt IN endpoint of an interface of `class`: address,
/// largest packet and `bInterval`.
pub fn class_interrupt_in(config: &[u8], class: u8) -> Option<(u8, u16, u8, Burst)> {
    let mut inside = false;
    let mut found: Option<(u8, u16, u8, Burst)> = None;
    let mut i = 0;
    while i + 2 <= config.len() {
        let len = config[i] as usize;
        if len < 2 || i + len > config.len() {
            break;
        }
        let d = &config[i..i + len];
        match d[1] {
            DESC_INTERFACE if len >= 9 => inside = d[5] == class,
            DESC_ENDPOINT if len >= 7 && inside && d[3] & 3 == 3 && d[2] & 0x80 != 0 => {
                if found.is_none() {
                    let w = u16::from_le_bytes([d[4], d[5]]);
                    found = Some((d[2], w & 0x7ff, d[6], Burst::of(w)));
                }
            }
            // The companion that follows the endpoint taken, which a
            // SuperSpeed hub has: read before the walk ends, because
            // without it its interrupt IN moves one packet an interval.
            DESC_SS_COMPANION if len >= 6 => {
                if let Some((_, _, _, burst)) = found.as_mut() {
                    if burst.companion.is_none() {
                        burst.companion = Some((d[2], u16::from_le_bytes([d[4], d[5]])));
                    }
                    return found;
                }
            }
            _ => {}
        }
        i += len;
    }
    found
}

/// The speed of what is on a hub's port, from the port's status, on a hub
/// whose own speed is `hub_speed`: whatever is on a SuperSpeed hub's port
/// runs at the hub's speed.
pub fn hub_port_speed(status: u16, hub_speed: u32) -> u32 {
    if hub_speed > SPEED_HIGH {
        hub_speed
    } else if status & HUB_STATUS_LOW_SPEED != 0 {
        SPEED_LOW
    } else if status & HUB_STATUS_HIGH_SPEED != 0 {
        SPEED_HIGH
    } else {
        SPEED_FULL
    }
}

/// The route string of port `port` of a hub whose own route is `route`,
/// `tier` hubs from the root: four bits a tier. `None` past the last tier.
pub fn child_route(route: u32, tier: u32, port: u8) -> Option<u32> {
    (tier < MAX_TIERS).then(|| route | (port.min(ROUTE_PORTS) as u32) << (4 * tier))
}

/// The highest port a route string can name in one tier: four bits, and 0
/// is "not through a hub" (xHCI 1.2 §8.9). A hub with more ports than this
/// is driven as far as this and says so: [`Xhci::hub_start`].
pub const ROUTE_PORTS: u8 = 15;

/// The features to clear for the changes `change` of a hub's port: a USB 2
/// hub's as in USB 2.0 §11.24.2.7.2, a SuperSpeed hub's as in USB 3.2
/// §10.16.2.6.
pub fn hub_change_features(change: u16, super_speed: bool) -> Vec<u16> {
    if super_speed {
        SS_HUB_PORT_CHANGES
            .iter()
            .filter(|(bit, _)| change & bit != 0)
            .map(|&(_, f)| f)
            .collect()
    } else {
        HUB_PORT_CHANGES
            .into_iter()
            .filter(|f| change & 1 << (f - HUB_C_PORT_CONNECTION) != 0)
            .collect()
    }
}

/// The features that clear a hub's changes of itself, `wHubChange`:
/// C_HUB_LOCAL_POWER (bit 0) and C_HUB_OVER_CURRENT (bit 1), the same on
/// a USB 2 and a SuperSpeed hub (USB 2.0 §11.24.2.6, USB 3.2 §10.16.2.5).
pub fn hub_own_change_features(change: u16) -> Vec<u16> {
    [0u16, 1]
        .into_iter()
        .filter(|f| change & 1 << f != 0)
        .collect()
}

/// The ports of a hub's status change bitmap that changed (bit 0 is the
/// hub itself).
pub fn changed_ports(bitmap: &[u8], ports: u8) -> Vec<u8> {
    (1..=ports)
        .filter(|&p| {
            bitmap
                .get(p as usize / 8)
                .is_some_and(|b| b >> (p % 8) & 1 != 0)
        })
        .collect()
}

/// The first disk interface of a configuration.
pub fn disk_interface(config: &[u8]) -> Option<DiskIface> {
    let mut cur: Option<DiskIface> = None;
    let mut i = 0;
    while i + 2 <= config.len() {
        let len = config[i] as usize;
        if len < 2 || i + len > config.len() {
            break;
        }
        let d = &config[i..i + len];
        match d[1] {
            DESC_INTERFACE if len >= 9 => {
                if let Some(c) = cur.filter(|c| c.bulk_in.0 != 0 && c.bulk_out.0 != 0) {
                    return Some(c);
                }
                cur = (d[5] == CLASS_STORAGE && d[6] == STORAGE_SCSI && d[7] == STORAGE_BULK_ONLY)
                    .then_some(DiskIface {
                        number: d[2],
                        bulk_in: (0, 0),
                        bulk_out: (0, 0),
                    });
            }
            DESC_ENDPOINT if len >= 7 => {
                if let Some(c) = cur.as_mut() {
                    let mps = u16::from_le_bytes([d[4], d[5]]) & 0x7ff;
                    if d[3] & 3 == 2 {
                        if d[2] & 0x80 != 0 && c.bulk_in.0 == 0 {
                            c.bulk_in = (d[2], mps);
                        } else if d[2] & 0x80 == 0 && c.bulk_out.0 == 0 {
                            c.bulk_out = (d[2], mps);
                        }
                    }
                }
            }
            _ => {}
        }
        i += len;
    }
    cur.filter(|c| c.bulk_in.0 != 0 && c.bulk_out.0 != 0)
}

/// A text field of a SCSI INQUIRY, as a person reads it.
///
/// SCSI pads these to the right with SPACES and not with zeros, so dumping
/// one as it comes leaves a column of holes; and a bad device puts control
/// bytes in there, which wreck the line they are printed on. Same rule as
/// the kernel's own `scsi_text` (`drivers/src/usb/xhci_hid.rs`), so the two
/// paths spell one stick the same way.
pub fn scsi_text(field: &[u8]) -> String {
    field
        .iter()
        .map(|&b| {
            if (0x20..0x7f).contains(&b) {
                b as char
            } else {
                '.'
            }
        })
        .collect::<String>()
        .trim()
        .into()
}

/// A command block wrapper: `tag`, how much data, which way, and the SCSI
/// command (LUN 0).
pub fn cbw(tag: u32, len: u32, device_in: bool, cdb: &[u8]) -> [u8; CBW_LEN] {
    let mut b = [0u8; CBW_LEN];
    b[0..4].copy_from_slice(&CBW_SIGNATURE.to_le_bytes());
    b[4..8].copy_from_slice(&tag.to_le_bytes());
    b[8..12].copy_from_slice(&len.to_le_bytes());
    b[12] = if device_in { 0x80 } else { 0 };
    b[14] = cdb.len().min(16) as u8;
    b[15..15 + cdb.len().min(16)].copy_from_slice(&cdb[..cdb.len().min(16)]);
    b
}

/// A command status wrapper's status for `tag`: 0 passed, 1 failed, 2 a
/// phase error; `None` when it is not one, or not that command's.
pub fn csw_status(b: &[u8], tag: u32) -> Option<u8> {
    if b.len() < CSW_LEN
        || u32::from_le_bytes([b[0], b[1], b[2], b[3]]) != CSW_SIGNATURE
        || u32::from_le_bytes([b[4], b[5], b[6], b[7]]) != tag
    {
        return None;
    }
    Some(b[12])
}

/// How many sectors a disk has, from the last LBA and the block size its
/// READ CAPACITY answered. Both come from the device, so both are what it
/// says and not what it is: a last LBA of `u64::MAX` used to come out as
/// `last + 1` == 0, and a disk of no sectors is served as though it were
/// empty, which is what someone about to write an image to it sees.
pub fn disk_sectors(last: u64, block: u32) -> Result<u64, String> {
    if block as usize != SECTOR {
        return Err(format!(
            "its blocks are {block} bytes; this driver serves {SECTOR}"
        ));
    }
    last.checked_add(1)
        .ok_or_else(|| "its last block is the largest there is: no size can be made of that".into())
}

/// The SCSI command that reads or writes `blocks` blocks from `lba`: the
/// 10-byte one while the LBA fits it, else the 16-byte one.
pub fn scsi_rw(write: bool, lba: u64, blocks: u32) -> Vec<u8> {
    // Checked: the LBA comes from the kernel's request and the count from
    // the disk's own answer to READ CAPACITY, and a sum that wrapped
    // would pick the 10-byte command for a range it cannot name. The
    // 16-byte one names anything.
    let within_ten = lba
        .checked_add(blocks as u64)
        .is_some_and(|end| end <= u32::MAX as u64);
    if within_ten && blocks <= u16::MAX as u32 {
        let mut c = vec![if write { 0x2a } else { 0x28 }, 0];
        c.extend((lba as u32).to_be_bytes());
        c.push(0);
        c.extend((blocks as u16).to_be_bytes());
        c.push(0);
        c
    } else {
        let mut c = vec![if write { 0x8a } else { 0x88 }, 0];
        c.extend(lba.to_be_bytes());
        c.extend(blocks.to_be_bytes());
        c.extend([0, 0]);
        c
    }
}

/// The TRBs of a transfer of `len` bytes from `daddr`: no piece crosses a
/// 64 KiB boundary. Each piece's address and length.
pub fn pieces(daddr: u64, len: usize) -> Vec<(u64, u32)> {
    let mut out = Vec::new();
    let (mut at, end) = (daddr, daddr + len as u64);
    while at < end {
        let next = ((at / TRB_MAX) + 1) * TRB_MAX;
        let n = next.min(end) - at;
        out.push((at, n as u32));
        at += n;
    }
    out
}

/// The most a command to a disk at `speed` moves, so that the controller,
/// held for the command, keeps no key or move waiting long: 1 MiB is some
/// 30 ms on a USB 2 disk, which a pointer shows as a stutter. Below
/// SuperSpeed 128 KiB, a few ms (Linux's usb-storage moves 120 KiB a
/// command there); at SuperSpeed 1 MiB is a few ms already.
pub fn command_bytes(speed: u32) -> usize {
    if speed > SPEED_HIGH {
        1024 * 1024
    } else {
        128 * 1024
    }
}

/// A string descriptor's text.
pub fn string_text(d: &[u8]) -> String {
    let n = (d.first().copied().unwrap_or(0) as usize).min(d.len());
    let units: Vec<u16> = d
        .get(2..n)
        .unwrap_or(&[])
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&c| u16::from_le_bytes(c))
        .collect();
    String::from_utf16_lossy(&units).trim().to_string()
}

/// What an interface's reports are.
pub enum Role {
    Keyboard(Keyboard),
    Pointer(Pointer),
}

/// An interrupt IN endpoint kept full of transfers.
struct InEndpoint {
    dci: u8,
    ring: Ring,
    mps: usize,
    /// Each queued TRB's address, and the buffer it fills.
    pending: Vec<(u64, *mut u8, u64)>,
    stalled: bool,
}

/// A HID interface being driven: what the bin serves as a node.
pub struct Hid {
    pub port: u8,
    /// Where it is: its root port, then each hub port, as `1.3`.
    pub path: String,
    pub slot: u8,
    pub iface: u8,
    pub name: String,
    pub id: [u16; 3],
    pub role: Role,
    ep: InEndpoint,
}

/// A bulk endpoint of a disk.
struct BulkEndpoint {
    dci: u8,
    ring: Ring,
}

/// A USB disk being driven: its first LUN.
pub struct Disk {
    pub port: u8,
    pub path: String,
    /// What tells it from every other disk on the controller, whichever
    /// driver drives it: its root port and its route.
    pub unit: usize,
    pub slot: u8,
    pub iface: u8,
    pub name: String,
    /// Its size in sectors of [`SECTOR`] bytes.
    pub sectors: u64,
    /// The bytes one command moves at most: see [`command_bytes`].
    pub command_max: usize,
    bulk_in: BulkEndpoint,
    bulk_out: BulkEndpoint,
    tag: u32,
    /// Where its command blocks and status words go.
    cbw: (*mut u8, u64),
    csw: (*mut u8, u64),
}

/// A device on a root port.
struct Device {
    /// Its root port.
    port: u8,
    slot: u8,
    path: String,
    route: u32,
    /// How many hubs it is behind.
    tier: u32,
    /// The hub and the hub's port it is on, when it is not on a root port.
    parent: Option<(u8, u8)>,
    /// The transaction translator a low- or full-speed device behind a
    /// high-speed hub goes through: the third word of its slot context.
    tt: u32,
    ep0: Ring,
    /// A page for control transfers' data.
    buf: (*mut u8, u64),
    input_ctx: (*mut u8, u64),
    out_ctx: (*mut u8, u64),
    speed: u32,
    mps0: u32,
    /// The DMA memory it has (its endpoints', its buffers'), as device
    /// address and length: given back once its slot is disabled.
    dma: Vec<(u64, usize)>,
}

/// What [`Xhci::service`] found: reports, by the index of their HID, and
/// ports whose device came or went.
#[derive(Default)]
pub struct Found {
    pub reports: Vec<(usize, Vec<u8>)>,
    /// Root ports that changed, each with whether its connection did (CSC):
    /// a device can go and come back between two looks.
    pub ports: Vec<(u8, bool)>,
    /// Hubs whose ports changed: the hub, and its status change bitmap.
    pub hubs: Vec<(usize, Vec<u8>)>,
}

/// What a root port's change asks of its device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PortAction {
    Nothing,
    Attach,
    Detach,
    /// Detach what is driven, then attach what is there now: the device
    /// went and came back (or another one came) between two looks, a KVM
    /// switch, a device that reset itself, a USB 3 link that recovered.
    /// Its slot names a device that is no longer addressed.
    Reattach,
}

/// What to do about a root port that changed: whether a device is on it
/// now (CCS), whether one is driven there, whether its connection changed
/// (CSC), and whether its link is in a state only a warm reset comes out
/// of ([`Xhci::port_dead`]).
///
/// A dead link outranks everything else the port says. A device driven on
/// one is let go of and taken again, because nothing on that port will
/// report anything until its link is reset and taking it again is what
/// resets it; and a port with a dead link is taken whatever CCS and CSC
/// read, because both of them lie there: a cold attach reads no device at
/// all, and a link that dies under a device raises no connection change.
/// What keeps that from being a loop is the bound on the resets
/// themselves, not this: see [`warm::WARM_TRIES`].
///
/// A device that is not driven is attached only when it has just come
/// (CSC): one that could not be driven (a webcam, a device that did not
/// answer) is not tried again on every later change of its port, the
/// first of which is the reset that trying it causes. Each try resetting
/// the port again, that went on for as long as the device was there,
/// holding the controller in a loop that left the HIDs and the disks
/// waiting on it.
pub fn port_action(connected: bool, attached: bool, csc: bool, dead: bool) -> PortAction {
    match (connected, attached) {
        (_, true) if dead => PortAction::Reattach,
        (_, false) if dead => PortAction::Attach,
        (true, false) if csc => PortAction::Attach,
        (false, true) => PortAction::Detach,
        (true, true) if csc => PortAction::Reattach,
        _ => PortAction::Nothing,
    }
}

/// How many times a hub's port is enumerated before it is left alone:
/// Linux's `PORT_INIT_TRIES`.
pub const PORT_INIT_TRIES: u8 = 4;

/// What a hub's port with nothing driven on it is owed: the count of what
/// it has been tried so far, and whether this change says a device just
/// came (C_PORT_CONNECTION).
///
/// `Some(n)` to try it, with `n` the new count; `None` to leave it alone.
/// This is the root ports' rule of [`port_action`] where a hub's ports
/// could not have it: a hub's port is also enumerated on the walk that
/// follows the hub itself, with no change of any kind, so "only on a
/// connection change" would never enumerate anything behind a hub that
/// was plugged in before the machine booted. A count instead, reset by
/// each connection change, gives the device that did not answer the four
/// tries Linux gives it and then stops -- where before, the reset that
/// each try causes was itself a change of the port, so a device the
/// driver cannot drive (a webcam, a printer) kept the controller
/// resetting its port with every HID and every disk on the controller
/// waiting behind it.
pub fn hub_port_tries(tries: u8, connection_changed: bool) -> Option<u8> {
    let tries = if connection_changed { 0 } else { tries };
    (tries < PORT_INIT_TRIES).then_some(tries + 1)
}

/// Whether a root port whose device could not be driven is tried again:
/// the count of what it has been tried so far, and whether a device is
/// still there to try (connected, and nothing driven on it).
///
/// `Some(n)` to try it again, with `n` the new count; `None` to leave it
/// alone. [`port_action`] attaches a root port only when its connection
/// has just changed, which is right for a device the driver will never
/// drive, but it also means that a device whose FIRST try failed is never
/// tried again: nothing changes on its port afterwards, so the driver is
/// quiet with a keyboard sitting there, and only unplugging it or
/// restarting the driver gets it back. That is what a cold boot hits,
/// where the controller, the firmware's handoff and the device all come
/// up at once. The count gives it Linux's four tries and then stops, so a
/// device that cannot be driven does not keep the controller resetting
/// its port for ever.
pub fn root_port_retry(tries: u8, there: bool) -> Option<u8> {
    (there && tries < PORT_INIT_TRIES).then_some(tries + 1)
}

/// What a root port's PORTSC says, for the log: whether a device is on
/// it, whether the port is enabled, its link state and its speed, and
/// whether it even has power. The driver's log is the only thing there is
/// to read when a keyboard does not come up on a machine nobody here can
/// touch, and "no keyboard on the controller yet" did not say which of
/// those it was.
pub fn port_say(sc: u32) -> String {
    format!(
        "PORTSC {sc:#010x}: {}, {}, link {}, speed {}{}",
        if sc & PORT_CCS != 0 {
            "a device"
        } else {
            "nothing"
        },
        if sc & PORT_PED != 0 {
            "enabled"
        } else {
            "not enabled"
        },
        sc >> 5 & 0xf,
        sc >> 10 & 0xf,
        if sc & PORT_PP != 0 { "" } else { ", NO POWER" },
    )
}

/// What one look at a port being debounced decides.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Debounce {
    /// A device is there and has been for long enough: reset it.
    Settled,
    /// Nothing is there and nothing has been for long enough.
    Gone,
    /// Not long enough either way yet.
    Wait,
    /// It never settled: left alone until it changes again.
    GaveUp,
}

/// [`Debounce`] for a port that reads `connected` now, has read the same
/// for `same_for`, and has been looked at for `waited` in all.
///
/// The contacts of a connector bounce: for the first tens of
/// milliseconds after a plug the connection comes and goes several times,
/// and the lines are not yet in a state the controller can read a speed
/// off. Resetting a port in the middle of that is how a keyboard plugged
/// in by hand gets a speed read wrong, or fails Address Device -- and a
/// root port whose device could not be driven is not tried again until it
/// is unplugged and plugged in once more, so the keyboard simply was not
/// there. Linux waits for the same 100 ms of a steady connection in
/// `hub_port_debounce_be_stable` before it resets anything.
pub fn debounce(connected: bool, same_for: Duration, waited: Duration) -> Debounce {
    if same_for >= DEBOUNCE_STABLE {
        return if connected {
            Debounce::Settled
        } else {
            Debounce::Gone
        };
    }
    if waited >= DEBOUNCE_TIMEOUT {
        Debounce::GaveUp
    } else {
        Debounce::Wait
    }
}

/// HIDs a change of the devices added and took away.
#[derive(Default)]
pub struct Changes {
    pub added: Vec<usize>,
    pub gone: Vec<usize>,
}

/// What went with a device [`Xhci::forget`] let go of.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Forgotten {
    /// The HIDs that went, by the index [`Found`] gives.
    pub hids: Vec<usize>,
    /// The disks that went whose memory the controller may still reach:
    /// its slot was not disabled, so the controller still holds its
    /// contexts and its transfer rings, and what those name is still its
    /// own. See [`Xhci::disk_quarantined`].
    pub quarantined: Vec<usize>,
}

/// Why a hub's port was not looked at to the end: a request to the hub
/// itself failed, or what is on the port could not be driven.
#[derive(Debug, PartialEq, Eq)]
pub enum PortError {
    Hub(String),
    Port(String),
}

/// The HIDs on ports `1..=ports` of a hub just started, each looked at by
/// `look`. What one port has (a device this driver does not drive, one that
/// never answers) is that port's business, told to `skip`: the keyboard on
/// the next one is driven all the same. Only the hub itself failing a
/// request ends the walk.
pub fn walk_hub_ports(
    ports: u8,
    mut look: impl FnMut(u8) -> Result<Changes, PortError>,
    mut skip: impl FnMut(u8, &str),
) -> Result<Vec<usize>, String> {
    let mut added = Vec::new();
    for p in 1..=ports {
        match look(p) {
            Ok(c) => added.extend(c.added),
            Err(PortError::Port(e)) => skip(p, &e),
            Err(PortError::Hub(e)) => return Err(e),
        }
    }
    Ok(added)
}

/// A hub being driven.
struct Hub {
    slot: u8,
    ports: u8,
    /// A USB 3 hub's SuperSpeed half.
    super_speed: bool,
    ep: InEndpoint,
    /// What each port has been tried, indexed by port number (entry 0
    /// unused): see [`hub_port_tries`].
    tries: Vec<u8>,
}

/// The controller.
pub struct Xhci {
    regs: Regs,
    op: usize,
    rt: usize,
    db: usize,
    ctx: usize,
    ports: u8,
    usb3: Vec<bool>,
    /// How many warm resets each root port has been given for the device
    /// on it now: see [`warm::WARM_TRIES`].
    warm: Vec<u8>,
    mem: Mem,
    dcbaa: *mut u64,
    cmd: Ring,
    events: *const Trb,
    events_daddr: u64,
    ev: Consumer,
    stash: VecDeque<Trb>,
    devices: Vec<Device>,
    /// Every HID driven, by the index [`Found`] gives; `None` once its
    /// device is gone.
    pub hids: Vec<Option<Hid>>,
    /// Every disk driven, by its index; `None` once its device is gone.
    pub disks: Vec<Option<Disk>>,
    hubs: Vec<Option<Hub>>,
    /// Disks added since [`Xhci::new_disks`] last looked.
    fresh_disks: Vec<usize>,
    /// Hubs whose ports have not been walked yet, each with how long its
    /// ports take to come up: see [`Xhci::take_fresh_hubs`].
    fresh_hubs: Vec<(usize, Duration)>,
    /// Whether its interrupter interrupts.
    interrupts: bool,
    /// Every device enumerated on this controller, for
    /// `/sys/bus/usb/devices` (`usbsys`). Taken as soon as the device
    /// descriptor is read, so that a device this driver drives nothing on
    /// -- a webcam, an LED controller -- is still listed by `lsusb`.
    listed: Vec<crate::usbsys::Seen>,
    /// How many times [`Xhci::listed`] has changed, so that the binary
    /// announces it again only when there is something new to say.
    listed_rev: u64,
    /// The disks of [`Forgotten::quarantined`], which stay here for the
    /// life of the process: a disk's index is never handed out twice.
    quarantined: Vec<usize>,
}

// SAFETY: the pointers are to the BAR and the DMA block, this process's for
// good; the controller is behind a lock wherever it is shared.
unsafe impl Send for Xhci {}

/// USBLEGSUP's two semaphores (xHCI 1.2 §7.1.1).
const LEGSUP_BIOS_OWNED: u32 = 1 << 16;
const LEGSUP_OS_OWNED: u32 = 1 << 24;

/// USBLEGSUP after a firmware that never let go: the OS takes the
/// controller anyway, as Linux does in `quirk_usb_handoff_xhci`
/// (drivers/usb/host/pci-quirks.c), "Assume a buggy BIOS and take HC
/// ownership anyway": `(val | XHCI_HC_OS_OWNED) & ~XHCI_HC_BIOS_OWNED`.
/// A firmware left believing it owns the controller keeps its SMIs and
/// its port state while the OS drives it.
fn taken_from_firmware(legsup: u32) -> u32 {
    (legsup | LEGSUP_OS_OWNED) & !LEGSUP_BIOS_OWNED
}

/// USBLEGCTLSTS with the firmware's SMIs off, from what it read `old`.
///
/// Linux, `quirk_usb_handoff_xhci`: `val &= XHCI_LEGACY_DISABLE_SMI; val
/// |= XHCI_LEGACY_SMI_EVENTS`. xHCI 1.2 §7.1.2: bits 3:1, 12:5 and 19:17
/// are RsvdP and kept, the enables (0, 4, 13, 14, 15) go off, 16 and 20
/// are RO, and the RW1C events 31:29 are cleared by writing ones. An
/// earlier version kept the top half (`old & 0xffff_0000`), which zeroed
/// the RsvdP bits 3:1 and 12:5 and wrote back whatever stood in 28:21.
fn smis_off(old: u32) -> u32 {
    const KEEP: u32 = (0x7 << 1) | (0xff << 5) | (0x7 << 17);
    const EVENTS: u32 = 0x7 << 29;
    (old & KEEP) | EVENTS
}

fn wait(what: &str, mut ok: impl FnMut() -> bool) -> Result<(), String> {
    let start = now_ns();
    while !ok() {
        if now_ns() - start > DEADLINE_NS {
            return Err(format!("the controller never {what}"));
        }
        std::thread::sleep(Duration::from_micros(200));
    }
    Ok(())
}

impl Xhci {
    /// Take the controller from the firmware, reset it and start it, with
    /// its interrupter's interrupt on when `interrupts`.
    ///
    /// # Safety
    /// `regs` is the claimed BAR, mapped for good, of which `size` bytes
    /// are claimed; `dma` is [`DMA_SIZE`] bytes the controller sees at
    /// `dma.daddr`, mapped for good and touched by no one else.
    pub unsafe fn new(
        regs: *mut u8,
        size: usize,
        dma: &Dma,
        interrupts: bool,
    ) -> Result<Xhci, String> {
        let regs = Regs { at: regs, size };
        // Every window below is proved inside the BAR before anything in
        // it is read or written, and all of them before the controller is
        // started: an offset the controller names (CAPLENGTH, DBOFF,
        // RTSOFF) is a register's contents, which a part with a different
        // BAR, a firmware that left them half written or a window mapped
        // shorter than the datasheet says can make nonsense of.
        let within = |what: &str, at: usize, bytes: usize| -> Result<(), String> {
            match inside(at, bytes, size) {
                true => Ok(()),
                false => Err(format!(
                    "{what} wants {bytes} bytes at {at:#x}, past the {size:#x} bytes of the BAR"
                )),
            }
        };
        within("the capability registers", 0, CAP_REGS)?;
        let op = regs.r8(CAPLENGTH) as usize;
        let hcs1 = regs.r32(HCSPARAMS1);
        let hcs2 = regs.r32(HCSPARAMS2);
        let hcc1 = regs.r32(HCCPARAMS1);
        let db = (regs.r32(DBOFF) & !3) as usize;
        let rt = (regs.r32(RTSOFF) & !0x1f) as usize;
        let ports = (hcs1 >> 24) as u8;
        let slots = (hcs1 & 0xff).min(MAX_SLOTS);
        let ctx = if hcc1 & (1 << 2) != 0 { 64 } else { 32 };
        within("the operational registers", op, op_regs(ports))?;
        within("the doorbells", db, DOORBELLS)?;
        within("the runtime registers", rt, RUNTIME_REGS)?;
        let mut usb3 = vec![false; ports as usize + 1];
        // The extended capabilities: the firmware's hold on the controller
        // to take, and which ports are USB 3's.
        let mut at = ((hcc1 >> 16) << 2) as usize;
        let mut walked = 0;
        while at != 0 && walked < MOST_CAPS {
            walked += 1;
            // Each capability is read for its header, and the two kinds
            // below for more: a chain that runs off the end of the window
            // ends the walk, with what was found so far, instead of
            // reading outside the mapping.
            if !inside(at, 4, size) {
                println!("udrv-xhci: an extended capability at {at:#x} is past the {size:#x} bytes of the BAR: the chain stops here");
                break;
            }
            let cap = regs.r32(at);
            let wants = cap_bytes(cap & 0xff);
            if !inside(at, wants, size) {
                println!("udrv-xhci: the extended capability at {at:#x} wants {wants} bytes, past the {size:#x} bytes of the BAR: the chain stops here");
                break;
            }
            match cap & 0xff {
                CAP_LEGACY => {
                    // USB legacy support: OS-owned, and wait for the BIOS
                    // to let go; taken from it if it does not; with its SMIs
                    // off whatever it does.
                    regs.w32(at, cap | LEGSUP_OS_OWNED);
                    let let_go = wait("was let go by the firmware", || {
                        regs.r32(at) & LEGSUP_BIOS_OWNED == 0
                    });
                    if let_go.is_err() {
                        regs.w32(at, taken_from_firmware(regs.r32(at)));
                    }
                    regs.w32(at + 4, smis_off(regs.r32(at + 4)));
                }
                CAP_PROTOCOL => {
                    let w2 = regs.r32(at + 8);
                    let (first, count) = ((w2 & 0xff) as usize, (w2 >> 8 & 0xff) as usize);
                    if cap >> 24 == 3 {
                        for p in first..(first + count).min(usb3.len()) {
                            usb3[p] = true;
                        }
                    }
                }
                _ => {}
            }
            at = next_cap(at, cap).unwrap_or(0);
        }

        regs.w32(op + USBCMD, regs.r32(op + USBCMD) & !(CMD_RUN | CMD_INTE));
        wait("halted", || regs.r32(op + USBSTS) & STS_HALTED != 0)?;
        regs.w32(op + USBCMD, CMD_RESET);
        wait("came out of reset", || {
            regs.r32(op + USBCMD) & CMD_RESET == 0 && regs.r32(op + USBSTS) & STS_CNR == 0
        })?;

        let mut mem = Mem {
            ptr: dma.ptr,
            daddr: dma.daddr,
            arena: Arena::new(dma.len),
        };
        regs.w32(op + CONFIG, slots);
        let (dcbaa, dcbaa_daddr) = mem.take(8 * (MAX_SLOTS as usize + 1), 64)?;
        let dcbaa = dcbaa.cast::<u64>();
        let scratch = ((hcs2 >> 27) & 0x1f | ((hcs2 >> 21) & 0x1f) << 5) as usize;
        if scratch > 0 {
            let (array, array_daddr) = mem.take(8 * scratch, 64)?;
            for i in 0..scratch {
                let (_, page) = mem.take(4096, 4096)?;
                // SAFETY: entry `i` of the array just taken.
                unsafe { array.cast::<u64>().add(i).write_volatile(page) };
            }
            // SAFETY: entry 0 of the DCBAA, the scratchpad's.
            unsafe { dcbaa.write_volatile(array_daddr) };
        }
        regs.w64(op + DCBAAP, dcbaa_daddr);
        let cmd = Ring::new(&mut mem, RING_LEN)?;
        regs.w64(op + CRCR, cmd.daddr | 1);
        let (events, events_daddr) = mem.take(EVENT_LEN * 16, 64)?;
        let (erst, erst_daddr) = mem.take(16, 64)?;
        // SAFETY: the 16 bytes just taken: the one segment's base and size.
        unsafe {
            erst.cast::<u64>().write_volatile(events_daddr);
            erst.add(8).cast::<u32>().write_volatile(EVENT_LEN as u32);
        }
        let ir = rt + IR0;
        regs.w32(ir + ERSTSZ, 1);
        regs.w64(ir + ERDP, events_daddr);
        regs.w64(ir + ERSTBA, erst_daddr);
        // Events at most every 40 µs, so a burst is one interrupt.
        regs.w32(ir + IMOD, 160);
        regs.w32(ir + IMAN, IMAN_IP | if interrupts { IMAN_IE } else { 0 });
        let inte = if interrupts { CMD_INTE } else { 0 };
        regs.w32(op + USBCMD, CMD_RUN | inte);
        wait("ran", || regs.r32(op + USBSTS) & STS_HALTED == 0)?;

        let x = Xhci {
            regs,
            op,
            rt,
            db,
            ctx,
            ports,
            usb3,
            warm: vec![0; ports as usize + 1],
            mem,
            dcbaa,
            cmd,
            events: events.cast(),
            events_daddr,
            ev: Consumer {
                len: EVENT_LEN,
                deq: 0,
                cycle: true,
            },
            stash: VecDeque::new(),
            devices: Vec::new(),
            hids: Vec::new(),
            disks: Vec::new(),
            hubs: Vec::new(),
            fresh_disks: Vec::new(),
            fresh_hubs: Vec::new(),
            interrupts,
            listed: Vec::new(),
            listed_rev: 0,
            quarantined: Vec::new(),
        };
        for p in 1..=ports {
            let sc = x.portsc(p);
            if sc & PORT_PP == 0 {
                x.set_portsc(p, sc, PORT_PP);
            }
        }
        Ok(x)
    }

    /// Hold its interrupt back while `quiet`, as a disk's commands are
    /// waited for by looking: each answer would only wake the event
    /// thread to wait on the lock. What came meanwhile interrupts once it
    /// is on again.
    pub fn quiet(&self, quiet: bool) {
        if self.interrupts {
            let ir = self.rt + IR0;
            // IP is written as 0, which leaves it as it is.
            self.regs.w32(ir + IMAN, if quiet { 0 } else { IMAN_IE });
        }
    }

    /// How many root ports it has.
    pub fn ports(&self) -> u8 {
        self.ports
    }

    fn portsc(&self, port: u8) -> u32 {
        self.regs.r32(self.op + PORTSC + 0x10 * (port as usize - 1))
    }

    /// Write PORTSC from sample `sc`, doing `set` and nothing else.
    fn set_portsc(&self, port: u8, sc: u32, set: u32) {
        let at = self.op + PORTSC + 0x10 * (port as usize - 1);
        self.regs.w32(at, (sc & !PORT_KEEP_OFF) | set);
    }

    /// What `port`'s PORTSC reads, raw: for [`port_say`].
    pub fn port_status(&self, port: u8) -> u32 {
        self.portsc(port)
    }

    /// Whether a device is on `port`.
    pub fn connected(&self, port: u8) -> bool {
        self.portsc(port) & PORT_CCS != 0
    }

    fn ring_doorbell(&self, slot: u8, target: u8) {
        fence(Ordering::SeqCst);
        self.regs.w32(self.db + 4 * slot as usize, target as u32);
    }

    /// The next event, from the stash first.
    fn next_event(&mut self) -> Option<Trb> {
        if let Some(t) = self.stash.pop_front() {
            return Some(t);
        }
        self.pop_event()
    }

    fn pop_event(&mut self) -> Option<Trb> {
        // SAFETY: entry `deq` of the event ring.
        let e = unsafe { self.events.add(self.ev.deq) };
        let w3 = unsafe { ptr::read_volatile(e.cast::<u32>().add(3)) };
        if !self.ev.take(w3 & TRB_CYCLE != 0) {
            return None;
        }
        fence(Ordering::SeqCst);
        // SAFETY: as above; the controller is done with the entry.
        let t = unsafe { ptr::read_volatile(e) };
        Some(t)
    }

    /// Tell the controller how far the events were read, and clear what
    /// the interrupt said.
    fn events_read(&self) {
        let ir = self.rt + IR0;
        let deq = self.events_daddr + self.ev.deq as u64 * 16;
        self.regs.w64(ir + ERDP, deq | ERDP_EHB);
        self.regs.w32(ir + IMAN, self.regs.r32(ir + IMAN) | IMAN_IP);
        self.regs.w32(self.op + USBSTS, STS_EINT);
    }

    /// Wait for the event `want` picks; the others wait in the stash.
    fn wait_event(&mut self, what: &str, want: impl FnMut(&Trb) -> bool) -> Result<Trb, String> {
        self.wait_event_for(what, DEADLINE_NS, want)
    }

    /// [`Xhci::wait_event`], for `deadline` nanoseconds. It looks again at
    /// once for a while, then sleeps between looks: most answers come in
    /// microseconds.
    fn wait_event_for(
        &mut self,
        what: &str,
        deadline: u64,
        mut want: impl FnMut(&Trb) -> bool,
    ) -> Result<Trb, String> {
        let start = now_ns();
        loop {
            while let Some(t) = self.pop_event() {
                if want(&t) {
                    self.events_read();
                    return Ok(t);
                }
                self.stash.push_back(t);
            }
            self.events_read();
            let waited = now_ns() - start;
            if waited > deadline {
                return Err(format!("no answer to {what}"));
            }
            if waited < 200_000 {
                std::thread::yield_now();
            } else {
                std::thread::sleep(Duration::from_micros(100));
            }
        }
    }

    /// Run a command: its completion code and the slot it names. One that
    /// does not answer in time is aborted, so that the controller is not
    /// still running it when what it names is taken back.
    fn command(&mut self, what: &str, t: Trb) -> Result<(u32, u8), String> {
        let at = self.cmd.push(t);
        self.ring_doorbell(0, 0);
        // A Command Ring Stopped event names the TRB the ring stopped at,
        // which can be this one: it is no answer to it.
        let answer = self.wait_event_for(what, COMMAND_DEADLINE_NS, |e| {
            trb_type(e) == EV_COMMAND
                && (e[0] as u64 | (e[1] as u64) << 32) == at
                && e[2] >> 24 != CC_CMD_RING_STOPPED
        });
        match answer {
            Ok(ev) => Ok((ev[2] >> 24, (ev[3] >> 24) as u8)),
            Err(e) => {
                self.abort_command(at);
                Err(e)
            }
        }
    }

    /// Abort the command at `at`, which never answered (xHCI 1.2
    /// §4.6.1.2), as Linux's `xhci_abort_cmd_ring`: CRCR.CA, written with
    /// all 64 bits pointing past the command (were the ring to stop before
    /// the high half is written, a pointer of 0 there would be taken; were
    /// it not 64-byte aligned, the controller would drop its low bits and
    /// run earlier commands again), then
    /// wait for Command Ring Stopped. The command itself becomes a no-op,
    /// in case the ring starts again at it with the next doorbell.
    fn abort_command(&mut self, at: u64) {
        let i = ((at - self.cmd.daddr) / 16) as usize;
        // SAFETY: entry `i` of the command ring, where the command went.
        let w3 = unsafe { ptr::read_volatile(self.cmd.ptr.add(i).cast::<u32>().add(3)) };
        self.cmd
            .write(i, [0, 0, 0, TRB_CMD_NOOP << 10 | (w3 & TRB_CYCLE)]);
        // CRCR takes a pointer of 64 bytes' alignment: no-ops up to one, so
        // that the pointer is exactly where the next command goes, whether
        // the controller takes it or runs on through them.
        while !self.cmd.at.enq.is_multiple_of(4) {
            self.cmd.push([0, 0, 0, TRB_CMD_NOOP << 10]);
        }
        self.regs.w64(self.op + CRCR, self.cmd.dequeue() | CRCR_CA);
        let start = now_ns();
        while self.regs.r32(self.op + CRCR) & CRCR_CRR != 0 {
            if now_ns() - start > COMMAND_DEADLINE_NS {
                println!("udrv-xhci: the controller never stopped its command ring");
                return;
            }
            std::thread::sleep(Duration::from_micros(200));
        }
        // Its Command Ring Stopped event, so that it is not taken for the
        // answer to a later command; a ring that was not running has none.
        let _ = self.wait_event_for("a command abort", 100_000_000, |e| {
            trb_type(e) == EV_COMMAND && e[2] >> 24 == CC_CMD_RING_STOPPED
        });
    }

    fn command_ok(&mut self, what: &str, t: Trb) -> Result<u8, String> {
        match self.command(what, t)? {
            (CC_SUCCESS, slot) => Ok(slot),
            (cc, _) => Err(format!("{what}: completion code {cc}")),
        }
    }

    fn device(&self, slot: u8) -> Option<usize> {
        self.devices.iter().position(|d| d.slot == slot)
    }

    /// A control transfer on device `dev`'s endpoint 0: how many bytes the
    /// data stage moved, which are in the device's buffer (or came from
    /// `out`).
    fn control(&mut self, dev: usize, s: Setup, out: &[u8]) -> Result<usize, String> {
        let d = &mut self.devices[dev];
        let slot = d.slot;
        let len = s.length as usize;
        if len > 4096 {
            return Err("a control transfer over a page".into());
        }
        if !s.device_in() && !out.is_empty() {
            // SAFETY: the device's page, `len` <= 4096 bytes of it.
            unsafe { ptr::copy_nonoverlapping(out.as_ptr(), d.buf.0, out.len().min(len)) };
        }
        let setup_at = d.ep0.push(s.trb());
        let mut data_at = None;
        if len > 0 {
            let dir = if s.device_in() { TRB_DIR_IN } else { 0 };
            data_at = Some(d.ep0.push([
                d.buf.1 as u32,
                (d.buf.1 >> 32) as u32,
                len as u32,
                TRB_DATA << 10 | dir | TRB_ISP,
            ]));
        }
        // The status stage goes the other way from the data, IN when none.
        let status_dir = if len > 0 && s.device_in() {
            0
        } else {
            TRB_DIR_IN
        };
        let status_at = d
            .ep0
            .push([0, 0, 0, TRB_STATUS << 10 | status_dir | TRB_IOC]);
        self.ring_doorbell(slot, 1);
        let mut moved = len;
        loop {
            let ev = match self.wait_event("a control transfer", |e| {
                trb_type(e) == EV_TRANSFER && (e[3] >> 24) as u8 == slot && (e[3] >> 16 & 0x1f) == 1
            }) {
                Ok(ev) => ev,
                Err(e) => {
                    // Left on the ring, the request would hold every later
                    // one behind it (an LED, a hub's port status), each
                    // timing out in turn with the controller held.
                    let deq = self.devices[dev].ep0.dequeue();
                    if let Err(stuck) = self.restart_endpoint(slot, 1, deq) {
                        // The device's page and its ring are its own until
                        // its slot is disabled, so nothing here is handed
                        // back under the controller; what the request was
                        // after is lost all the same, and so is every
                        // later one on this endpoint.
                        println!(
                            "udrv-xhci: slot {slot}: its control endpoint was not brought back: {stuck}"
                        );
                    }
                    return Err(e);
                }
            };
            let at = ev[0] as u64 | (ev[1] as u64) << 32;
            let cc = ev[2] >> 24;
            if at != setup_at && Some(at) != data_at && at != status_at {
                // An earlier request's: one stopped, or cut short.
                continue;
            }
            if Some(at) == data_at && cc == CC_SHORT {
                moved = len - (ev[2] & 0xff_ffff) as usize;
                continue;
            }
            if at == status_at && cc == CC_SUCCESS {
                return Ok(moved);
            }
            if cc != CC_SUCCESS && cc != CC_SHORT {
                if cc_halts_endpoint(cc) {
                    self.unstall(dev, 1)?;
                }
                return Err(format!(
                    "control request {:#x}: completion code {cc}",
                    s.request
                ));
            }
        }
    }

    /// A control IN transfer's data.
    fn control_in(&mut self, dev: usize, s: Setup) -> Result<Vec<u8>, String> {
        let n = self.control(dev, s, &[])?;
        let d = &self.devices[dev];
        // SAFETY: the device's page, of which the transfer wrote `n` bytes.
        Ok(unsafe { std::slice::from_raw_parts(d.buf.0, n) }.to_vec())
    }

    /// A stalled endpoint `dci` of device `dev` running again: reset, and
    /// its ring started where the driver would queue next.
    ///
    /// `false` when the endpoint was not halted after all (Reset Endpoint
    /// answers Context State Error: a code that halts most endpoints did
    /// not halt this one): it runs on, its TRBs where they were. `Err`
    /// when either command was refused, which leaves the endpoint halted:
    /// see [`reset_endpoint_took`].
    fn unstall(&mut self, dev: usize, dci: u8) -> Result<bool, String> {
        let slot = self.devices[dev].slot;
        let at = (slot as u32) << 24 | (dci as u32) << 16;
        let (cc, _) = self.command("reset endpoint", [0, 0, 0, TRB_RESET_EP << 10 | at])?;
        match reset_endpoint_took(cc) {
            Ok(true) => {}
            Ok(false) => return Ok(false),
            Err(cc) => {
                return Err(format!(
                    "reset endpoint: completion code {cc}; the endpoint is still halted"
                ))
            }
        }
        let deq = if dci == 1 {
            self.devices[dev].ep0.dequeue()
        } else {
            match self.in_endpoint(slot, dci) {
                Some(ep) => ep.ring.dequeue(),
                None => return Ok(true),
            }
        };
        let (cc, _) = self.command(
            "set dequeue",
            [
                deq as u32,
                (deq >> 32) as u32,
                0,
                TRB_SET_TR_DEQUEUE << 10 | at,
            ],
        )?;
        if cc != CC_SUCCESS {
            // Its ring is where it was, behind the TRB that halted it:
            // what the driver queues now would never be reached.
            return Err(format!(
                "set dequeue: completion code {cc}; the endpoint is still halted"
            ));
        }
        Ok(true)
    }

    /// The interrupt IN endpoint `dci` of device `slot`: a HID's or a hub's
    /// status change endpoint.
    fn in_endpoint(&mut self, slot: u8, dci: u8) -> Option<&mut InEndpoint> {
        let hid = self.hids.iter_mut().flatten().map(|h| (h.slot, &mut h.ep));
        let hub = self.hubs.iter_mut().flatten().map(|h| (h.slot, &mut h.ep));
        hid.chain(hub)
            .find(|(s, ep)| *s == slot && ep.dci == dci)
            .map(|(_, ep)| ep)
    }

    /// DMA memory for device `dev`, given back with its slot.
    fn take_for(&mut self, dev: usize, len: usize, align: usize) -> Result<(*mut u8, u64), String> {
        let p = self.mem.take(len, align)?;
        self.devices[dev].dma.push((p.1, len));
        Ok(p)
    }

    /// A transfer ring for device `dev`, given back with its slot.
    fn ring_for(&mut self, dev: usize) -> Result<Ring, String> {
        self.take_for(dev, RING_LEN * 16, 64)
            .map(|p| Ring::at(p, RING_LEN))
    }

    /// Context `i` (0 the input control context) of an input context.
    fn input(&self, dev: usize, i: usize) -> *mut u32 {
        // SAFETY: the input context holds 33 contexts.
        unsafe { self.devices[dev].input_ctx.0.add(i * self.ctx).cast() }
    }

    fn clear_input(&self, dev: usize) {
        // SAFETY: the whole input context.
        unsafe { self.devices[dev].input_ctx.0.write_bytes(0, 33 * self.ctx) };
    }

    fn set(&self, ctx: *mut u32, word: usize, v: u32) {
        // SAFETY: a word of a context of the input context.
        unsafe { ctx.add(word).write_volatile(v) };
    }

    /// One look at root `port` for [`debounce`]: whether a device reads as
    /// connected, with the changes the bounce itself raises acknowledged as
    /// they are read, so that one plug does not come back as a handful of
    /// them.
    ///
    /// A look at a time, and not the whole wait, because the wait belongs
    /// outside: the driver holds the controller while it is in here, and
    /// the keyboard already on another port needs it to hand its keys out.
    pub fn sample_port(&mut self, port: u8) -> bool {
        let sc = self.portsc(port);
        self.set_portsc(port, sc, sc & PORT_CHANGES);
        sc & PORT_CCS != 0
    }

    /// The device on `port`: enumerate it, configure it, and start its HID
    /// interfaces. The indexes of the HIDs it added.
    pub fn attach(&mut self, port: u8) -> Result<Vec<usize>, String> {
        if self.attached(port) {
            return Ok(Vec::new());
        }
        // A USB 3 link that gave up training, before anything else: the
        // port reads what it reads only once its link is back.
        self.warm_reset(port)?;
        let sc = self.portsc(port);
        if sc & PORT_CCS == 0 || warm::dead(sc, self.is_usb3(port)) {
            return Ok(Vec::new());
        }
        if !self.is_usb3(port) {
            self.set_portsc(port, sc, PORT_PR);
            wait("reset the port", || self.portsc(port) & PORT_PRC != 0)?;
            // The device gets 10 ms to recover from its reset before it is
            // addressed (USB 2.0 §9.2.6.2, TRSTRCY), as on a hub's port: a
            // keyboard that does not take its SET_ADDRESS sooner failed
            // Address Device, and was not tried again until it came again.
            std::thread::sleep(Duration::from_millis(10));
        }
        wait("enabled the port", || self.portsc(port) & PORT_PED != 0)?;
        let sc = self.portsc(port);
        self.set_portsc(port, sc, sc & PORT_CHANGES);
        let speed = sc >> 10 & 0xf;
        self.add_device(port, port.to_string(), 0, 0, None, 0, speed)
    }

    /// Enumerate the device just reset at `path` (its root port and route,
    /// how many hubs it is behind and the hub port it is on, its
    /// translator), and start what it has.
    #[allow(clippy::too_many_arguments)]
    fn add_device(
        &mut self,
        port: u8,
        path: String,
        route: u32,
        tier: u32,
        parent: Option<(u8, u8)>,
        tt: u32,
        speed: u32,
    ) -> Result<Vec<usize>, String> {
        let slot = self.command_ok("enable slot", [0, 0, 0, TRB_ENABLE_SLOT << 10])?;
        if slot == 0 || u32::from(slot) > MAX_SLOTS {
            // The slot indexes the DCBAA and the doorbells, which are both
            // sized for MAX_SLOTS: one out of range would write past them.
            return Err(format!(
                "enable slot answered slot {slot}, which this driver does not keep room for"
            ));
        }

        let mut dma = Vec::new();
        let mut got = Vec::new();
        for (len, align) in [
            (RING_LEN * 16, 64),
            (PAGE, PAGE),
            (33 * self.ctx, 64),
            (32 * self.ctx, 64),
        ] {
            match self.mem.take(len, align) {
                Ok(p) => {
                    dma.push((p.1, len));
                    got.push(p);
                }
                Err(e) => {
                    for (daddr, len) in dma {
                        self.mem.give(daddr, len);
                    }
                    let _ = self.command(
                        "disable slot",
                        [0, 0, 0, TRB_DISABLE_SLOT << 10 | (slot as u32) << 24],
                    );
                    return Err(format!("{path}: {e}"));
                }
            }
        }
        let (ep0, buf, input_ctx, out_ctx) = (Ring::at(got[0], RING_LEN), got[1], got[2], got[3]);
        let mps0 = first_ep0_packet(speed);
        self.devices.push(Device {
            port,
            slot,
            path: path.clone(),
            route,
            tier,
            parent,
            tt,
            ep0,
            buf,
            input_ctx,
            out_ctx,
            speed,
            mps0,
            dma,
        });
        let dev = self.devices.len() - 1;
        match self.enumerate(dev) {
            Ok(added) => Ok(added),
            Err(e) => {
                self.forget(slot);
                Err(format!("{path}: {e}"))
            }
        }
    }

    fn enumerate(&mut self, dev: usize) -> Result<Vec<usize>, String> {
        let d = &self.devices[dev];
        let (slot, port, speed, mps0) = (d.slot, d.port, d.speed, d.mps0);
        let (route, tt, path) = (d.route, d.tt, d.path.clone());
        // SAFETY: entry `slot` of the DCBAA, which has MAX_SLOTS + 1.
        unsafe { self.dcbaa.add(slot as usize).write_volatile(d.out_ctx.1) };
        let deq = d.ep0.dequeue();
        self.clear_input(dev);
        self.set(self.input(dev, 0), 1, 0b11);
        let slot_ctx = self.input(dev, 1);
        self.set(slot_ctx, 0, 1 << 27 | speed << 20 | route);
        self.set(slot_ctx, 1, (port as u32) << 16);
        self.set(slot_ctx, 2, tt);
        let ep0_ctx = self.input(dev, 2);
        self.set(ep0_ctx, 1, 3 << 1 | 4 << 3 | mps0 << 16);
        self.set(ep0_ctx, 2, deq as u32);
        self.set(ep0_ctx, 3, (deq >> 32) as u32);
        self.set(ep0_ctx, 4, 8);
        let ictx = self.devices[dev].input_ctx.1;
        self.command_ok(
            "address device",
            [
                ictx as u32,
                (ictx >> 32) as u32,
                0,
                TRB_ADDRESS_DEVICE << 10 | (slot as u32) << 24,
            ],
        )?;

        let head = self.control_in(dev, Setup::get_descriptor(DESC_DEVICE, 0, 0, 8))?;
        let said = match (head.get(7), speed) {
            (Some(&e), s) if s > SPEED_HIGH => 1u32 << e.min(9),
            (Some(&m), _) => m as u32,
            (None, _) => mps0,
        };
        if said != mps0 && said >= 8 {
            self.clear_input(dev);
            self.set(self.input(dev, 0), 1, 0b10);
            self.set(self.input(dev, 2), 1, 3 << 1 | 4 << 3 | said << 16);
            self.command_ok(
                "evaluate context",
                [
                    ictx as u32,
                    (ictx >> 32) as u32,
                    0,
                    TRB_EVALUATE_CTX << 10 | (slot as u32) << 24,
                ],
            )?;
            self.devices[dev].mps0 = said;
        }
        let desc = self.control_in(dev, Setup::get_descriptor(DESC_DEVICE, 0, 0, 18))?;
        if desc.len() < 18 {
            return Err("a device descriptor cut short".into());
        }
        let word = |i: usize| u16::from_le_bytes([desc[i], desc[i + 1]]);
        let id = [word(8), word(10), word(12)];
        let maker = self.string(dev, desc[14]);
        let product = self.string(dev, desc[15]);
        // Read here and not where it is used, so the three string
        // descriptors are the three control transfers of one device setup.
        let serial = self.string(dev, desc[16]);
        let name = match (maker.is_empty(), product.is_empty()) {
            (false, false) => format!("{maker} {product}"),
            (true, false) => product.clone(),
            (false, true) => maker.clone(),
            (true, true) => format!("USB HID {:04x}:{:04x}", id[0], id[1]),
        };
        let head = self.control_in(dev, Setup::get_descriptor(DESC_CONFIG, 0, 0, 9))?;
        if head.len() < 4 {
            return Err("a configuration descriptor cut short".into());
        }
        let total = u16::from_le_bytes([head[2], head[3]]).min(4096);
        let config = self.control_in(dev, Setup::get_descriptor(DESC_CONFIG, 0, 0, total))?;
        // Everything `/sys/bus/usb/devices` needs is in hand now, and this
        // is before any decision about what to drive: a hub, a webcam or an
        // LED controller is a device plugged into the machine, and `lsusb`
        // is how anyone finds out it is there.
        self.note(crate::usbsys::Seen {
            slot,
            path: path.clone(),
            vendor: id[0],
            product: id[1],
            bcd_device: id[2],
            version: word(2),
            class: desc[4],
            subclass: desc[5],
            protocol: desc[6],
            interfaces: config.get(4).copied().unwrap_or(1),
            speed,
            maker: maker.clone(),
            name: product.clone(),
            serial,
        });
        if desc[4] == CLASS_HUB || class_interrupt_in(&config, CLASS_HUB).is_some() {
            return self.hub_start(dev, &config, &name);
        }
        let (value, ifaces) = hid_interfaces(&config);
        let (ifaces, shared_endpoint) = one_per_endpoint(ifaces);
        for f in &shared_endpoint {
            println!(
                "udrv-xhci: \"{name}\" interface {}: its endpoint {:#04x} is already driven by \
                 another interface of this device; its keys are not read",
                f.number, f.endpoint.0
            );
        }
        let disk = disk_interface(&config);
        if ifaces.is_empty() && disk.is_none() {
            return Err(format!(
                "\"{name}\" has no HID or disk interface this driver drives"
            ));
        }
        self.control(
            dev,
            Setup {
                request_type: 0,
                request: REQ_SET_CONFIGURATION,
                value: value as u16,
                index: 0,
                length: 0,
            },
            &[],
        )?;

        let mut roles = Vec::new();
        for f in &ifaces {
            let class = |request, value| Setup {
                request_type: 0x21,
                request,
                value,
                index: f.number as u16,
                length: 0,
            };
            let boot = f.subclass == 1;
            // Whether it was put in the boot protocol, whose reports are
            // a few bytes whatever its endpoint's packets could be.
            let mut boot_protocol = true;
            let role = if boot && f.protocol == 1 {
                self.control(dev, class(HID_SET_PROTOCOL, 0), &[])?;
                Role::Keyboard(Keyboard::default())
            } else {
                let len = if f.report_len == 0 {
                    256
                } else {
                    f.report_len.min(4096)
                };
                let report = Setup {
                    request_type: 0x81,
                    ..Setup::get_descriptor(DESC_REPORT, 0, f.number as u16, len)
                };
                let parsed = self
                    .control_in(dev, report)
                    .ok()
                    .and_then(|d| usbhid::parse_pointer(&d));
                match parsed {
                    Some(p) => {
                        boot_protocol = false;
                        Role::Pointer(p)
                    }
                    None if boot && f.protocol == 2 => {
                        self.control(dev, class(HID_SET_PROTOCOL, 0), &[])?;
                        Role::Pointer(usbhid::boot_mouse())
                    }
                    None => {
                        // Silence was how a keyboard that is not in the
                        // boot protocol, and the second interface nearly
                        // every keyboard has (its volume and its Fn keys),
                        // went missing with nothing said anywhere.
                        println!(
                            "udrv-xhci: \"{name}\" interface {}: neither a boot keyboard nor a \
                             pointer with an X axis; its keys are not read",
                            f.number
                        );
                        continue;
                    }
                }
            };
            // Reports only when something changes; a device that will not
            // is driven all the same.
            let _ = self.control(dev, class(HID_SET_IDLE, 0), &[]);
            roles.push((*f, role, boot_protocol));
        }
        if roles.is_empty() && disk.is_none() {
            return Err(format!(
                "\"{name}\" has no keyboard or pointer this driver reads"
            ));
        }

        // One interrupt IN endpoint per interface, configured at once.
        self.clear_input(dev);
        let mut add = 1u32;
        let mut last = 1u8;
        let mut eps = Vec::new();
        for (f, _, boot_protocol) in &roles {
            let (addr, mps, b_interval) = f.endpoint;
            let dci = endpoint_dci(addr);
            let mps = mps.max(1);
            let words = interrupt_in_context(speed, b_interval, mps, f.burst);
            println!(
                "udrv-xhci: \"{name}\" interface {}: endpoint {addr:#04x} (dci {dci}),                  packets of {mps} bytes every {b_interval}, burst {}, {} bytes an interval",
                f.number,
                words[1] >> 8 & 0xff,
                words[2] >> 16
            );
            let ring = self.ring_for(dev)?;
            let deq = ring.dequeue();
            let c = self.input(dev, dci as usize + 1);
            self.set(c, 0, words[0]);
            self.set(c, 1, words[1]);
            self.set(c, 2, deq as u32);
            self.set(c, 3, (deq >> 32) as u32);
            self.set(c, 4, words[2]);
            let mps = u32::from(mps);
            add |= 1 << dci;
            last = last.max(dci);
            eps.push((dci, ring, report_buffer(mps as usize, *boot_protocol)));
        }
        // A disk's two bulk endpoints.
        let mut bulk = Vec::new();
        if let Some(f) = disk {
            for ((addr, mps), kind) in [(f.bulk_in, 6u32), (f.bulk_out, 2u32)] {
                let dci = (addr & 0xf) * 2 + (addr >> 7);
                let ring = self.ring_for(dev)?;
                let deq = ring.dequeue();
                let c = self.input(dev, dci as usize + 1);
                self.set(c, 1, 3 << 1 | kind << 3 | (mps.max(8) as u32) << 16);
                self.set(c, 2, deq as u32);
                self.set(c, 3, (deq >> 32) as u32);
                self.set(c, 4, 4096);
                add |= 1 << dci;
                last = last.max(dci);
                bulk.push(BulkEndpoint { dci, ring });
            }
        }
        self.set(self.input(dev, 0), 1, add);
        let slot_ctx = self.input(dev, 1);
        self.set(slot_ctx, 0, (last as u32) << 27 | speed << 20 | route);
        self.set(slot_ctx, 1, (port as u32) << 16);
        self.set(slot_ctx, 2, tt);
        self.command_ok(
            "configure endpoint",
            [
                ictx as u32,
                (ictx >> 32) as u32,
                0,
                TRB_CONFIGURE_EP << 10 | (slot as u32) << 24,
            ],
        )?;

        let mut added = Vec::new();
        for ((f, role, _), (dci, ring, mps)) in roles.into_iter().zip(eps) {
            let mut ep = InEndpoint {
                dci,
                ring,
                mps,
                pending: Vec::new(),
                stalled: false,
            };
            for _ in 0..IN_FLIGHT {
                let buf = self.take_for(dev, mps, 64)?;
                queue_in(&mut ep, buf.0, buf.1);
            }
            self.ring_doorbell(slot, dci);
            self.hids.push(Some(Hid {
                port,
                path: path.clone(),
                slot,
                iface: f.number,
                name: name.clone(),
                id,
                role,
                ep,
            }));
            added.push(self.hids.len() - 1);
        }
        if let Some(f) = disk {
            let mut bulk = bulk.into_iter();
            let (Some(bulk_in), Some(bulk_out)) = (bulk.next(), bulk.next()) else {
                return Err("a disk without its two endpoints".into());
            };
            let cbw = self.take_for(dev, 64, 64)?;
            let csw = self.take_for(dev, 64, 64)?;
            self.disks.push(Some(Disk {
                port,
                path: path.clone(),
                unit: port as usize | (route as usize) << 8,
                slot,
                iface: f.number,
                name: name.clone(),
                sectors: 0,
                command_max: command_bytes(speed),
                bulk_in,
                bulk_out,
                tag: 0,
                cbw,
                csw,
            }));
            // Whoever serves it brings it up ([`Xhci::disk_ready`],
            // [`Xhci::disk_size`]): a disk can take seconds to become
            // ready, which are not to be spent holding the controller.
            self.fresh_disks.push(self.disks.len() - 1);
        }
        Ok(added)
    }

    /// Put a bulk transfer of `len` bytes at `daddr` on disk `k`'s IN or
    /// OUT ring, not yet rung: its endpoint, and each TRB's address with
    /// the bytes before it and its own. Only the last TRB asks for an
    /// event, and only when `ioc`; a short packet always says so.
    fn queue_bulk(
        &mut self,
        k: usize,
        device_in: bool,
        daddr: u64,
        len: usize,
        ioc: bool,
    ) -> Option<(u8, Vec<(u64, usize, usize)>)> {
        let d = self.disks[k].as_mut()?;
        let ep = if device_in {
            &mut d.bulk_in
        } else {
            &mut d.bulk_out
        };
        let parts = pieces(daddr, len);
        ep.ring.room(parts.len());
        let mut at = Vec::with_capacity(parts.len());
        let mut before = 0usize;
        for (i, &(p, n)) in parts.iter().enumerate() {
            let last = i + 1 == parts.len();
            let flags = match (last, ioc) {
                (false, _) => TRB_CHAIN,
                (true, true) => TRB_IOC,
                (true, false) => 0,
            };
            let t = ep.ring.push([
                p as u32,
                (p >> 32) as u32,
                n,
                TRB_NORMAL << 10 | TRB_ISP | flags,
            ]);
            at.push((t, before, n as usize));
            before += n as usize;
        }
        Some((ep.dci, at))
    }

    /// A bulk transfer of `len` bytes at `daddr` on disk `k`'s IN or OUT
    /// endpoint, waited for: how many bytes it moved, or the completion
    /// code it ended with (0 when it never ended: its endpoint is then
    /// stopped and its ring started past it, so that the transfer cannot
    /// still move data into or out of `daddr` once that is someone else's).
    fn bulk(&mut self, k: usize, device_in: bool, daddr: u64, len: usize) -> Result<usize, u32> {
        let slot = self.disks[k].as_ref().ok_or(0u32)?.slot;
        let (dci, at) = self
            .queue_bulk(k, device_in, daddr, len, true)
            .ok_or(0u32)?;
        self.ring_doorbell(slot, dci);
        let last = at.last().map(|a| a.0);
        loop {
            let Ok(ev) = self.wait_event_for("a bulk transfer", 10 * DEADLINE_NS, |e| {
                trb_type(e) == EV_TRANSFER
                    && (e[3] >> 24) as u8 == slot
                    && (e[3] >> 16 & 0x1f) as u8 == dci
            }) else {
                // Its endpoint stopped and its ring started past the
                // transfer is what keeps the controller from moving data
                // into `daddr` once that is someone else's. Where that
                // cannot be proven, `bulk_restart` drops the disk and
                // leaves its memory to the controller.
                if let Err(stuck) = self.bulk_restart(k, device_in) {
                    println!("udrv-xhci: disk {k}: {stuck}");
                }
                return Err(0);
            };
            let ptr = ev[0] as u64 | (ev[1] as u64) << 32;
            let cc = ev[2] >> 24;
            let left = (ev[2] & 0xff_ffff) as usize;
            let Some(&(_, before, n)) = at.iter().find(|a| a.0 == ptr) else {
                // A TRB of an earlier transfer, after its short packet.
                continue;
            };
            match cc {
                CC_SUCCESS if Some(ptr) == last => return Ok(len),
                CC_SUCCESS => continue,
                CC_SHORT => return Ok(before + n.saturating_sub(left)),
                cc => return Err(cc),
            }
        }
    }

    /// A stalled bulk endpoint of disk `k` running again. `Err` is the
    /// endpoint not brought back: the disk is then gone and its memory
    /// stays the controller's, see [`Xhci::bulk_restart`].
    fn bulk_unstall(&mut self, k: usize, device_in: bool) -> Result<(), Stuck> {
        let (slot, dci) = match self.bulk_restart(k, device_in)? {
            Some(it) => it,
            None => return Ok(()),
        };
        if let Some(dev) = self.device(slot) {
            // CLEAR_FEATURE(ENDPOINT_HALT) on the device's side too.
            let addr = (dci / 2) | if device_in { 0x80 } else { 0 };
            let _ = self.control(
                dev,
                Setup {
                    request_type: 0x02,
                    request: 1,
                    value: 0,
                    index: addr as u16,
                    length: 0,
                },
                &[],
            );
        }
        Ok(())
    }

    /// Disk `k`'s bulk IN or OUT endpoint stopped, with nothing left on its
    /// ring (the kernel's `reset_endpoint_and_dequeue` after a bulk
    /// timeout): its slot and endpoint, or `Ok(None)` when the disk is
    /// gone already.
    ///
    /// `Err` is the endpoint not brought back, and then the disk GOES: the
    /// controller still holds the endpoint and its ring, and what that
    /// ring names is the window the kernel reads and writes through, so
    /// nobody may hand those pages back ([`Xhci::disk_quarantined`]). It
    /// used to answer success here whatever the controller said, and the
    /// driver went on reading and writing buffers the controller could
    /// still be reading and writing itself.
    fn bulk_restart(&mut self, k: usize, device_in: bool) -> Result<Option<(u8, u8)>, Stuck> {
        let Some(d) = self.disks.get(k).and_then(|d| d.as_ref()) else {
            return Ok(None);
        };
        let (slot, ep) = (d.slot, if device_in { &d.bulk_in } else { &d.bulk_out });
        let (dci, deq) = (ep.dci, ep.ring.dequeue());
        match self.restart_endpoint(slot, dci, deq) {
            Ok(()) => Ok(Some((slot, dci))),
            Err(stuck) => {
                let way = if device_in { "IN" } else { "OUT" };
                println!(
                    "udrv-xhci: disk {k}: its bulk {way} endpoint was not brought back: {stuck}"
                );
                self.disk_failed(k);
                Err(stuck)
            }
        }
    }

    /// Endpoint `dci` of device `slot` stopped, or reset if it halted,
    /// and started again at `deq`, past whatever it still had queued; what
    /// it said of those is no news of what is queued next.
    ///
    /// The three commands are each checked ([`stop_or_reset_took`]). A
    /// halted endpoint refuses the stop and a running one refuses the
    /// reset, with a Context State Error, and a stopped one refuses both:
    /// those are no failure. Any other code, or a command the controller
    /// never answers, is: the endpoint is then NOT stopped, and the driver
    /// may not reuse a byte of what its ring names.
    ///
    /// Until this checked them, all three results were thrown away and the
    /// caller went on as if the endpoint had stopped. A refused Set TR
    /// Dequeue left the ring behind the TRB that halted it, so what the
    /// driver queued next was never reached and the endpoint was mute for
    /// good; a refused stop left the controller moving data into and out
    /// of buffers the driver was about to hand back.
    fn restart_endpoint(&mut self, slot: u8, dci: u8, deq: u64) -> Result<(), Stuck> {
        let at = (slot as u32) << 24 | (dci as u32) << 16;
        // A halted endpoint is reset; a running one, with transfers left on
        // its ring, is stopped. Whichever it was refuses the other.
        for (what, trb) in [
            ("stop endpoint", TRB_STOP_EP),
            ("reset endpoint", TRB_RESET_EP),
        ] {
            match self.command(what, [0, 0, 0, trb << 10 | at]) {
                // Both answering Context State Error is the endpoint
                // stopped already, which is where this is taking it.
                Ok((cc, _)) => stop_or_reset_took(cc)
                    .map_err(|cc| Stuck { what, cc: Some(cc) })
                    .map(|_| ())?,
                Err(e) => {
                    println!("udrv-xhci: {what}: {e}");
                    return Err(Stuck { what, cc: None });
                }
            }
        }
        let what = "set dequeue";
        let cc = match self.command(
            what,
            [
                deq as u32,
                (deq >> 32) as u32,
                0,
                TRB_SET_TR_DEQUEUE << 10 | at,
            ],
        ) {
            Ok((cc, _)) => cc,
            Err(e) => {
                println!("udrv-xhci: {what}: {e}");
                return Err(Stuck { what, cc: None });
            }
        };
        if cc != CC_SUCCESS {
            // Its ring is where it was, behind whatever stopped it: what
            // the driver queues now would never be reached.
            return Err(Stuck { what, cc: Some(cc) });
        }
        // Only now: the controller is through with the endpoint's ring, so
        // the transfer events it left behind name nothing that is still
        // coming, and what is queued next is the driver's own news.
        self.stash.retain(|e| {
            !(trb_type(e) == EV_TRANSFER
                && (e[3] >> 24) as u8 == slot
                && (e[3] >> 16 & 0x1f) as u8 == dci)
        });
        Ok(())
    }

    /// SCSI command `cdb` on disk `k`, with `len` bytes of data at
    /// `daddr` going the way `device_in` says: the command's status (0 it
    /// passed) and how much data moved.
    fn scsi(
        &mut self,
        k: usize,
        cdb: &[u8],
        device_in: bool,
        daddr: u64,
        len: usize,
    ) -> Result<(u8, usize), String> {
        let d = self.disks[k].as_mut().ok_or("the disk is gone")?;
        d.tag = d.tag.wrapping_add(1);
        let tag = d.tag;
        let block = cbw(tag, len as u32, device_in, cdb);
        let (cbw_daddr, csw_daddr, csw) = (d.cbw.1, d.csw.1, d.csw.0);
        // SAFETY: the disk's 64 bytes for its command blocks.
        unsafe { ptr::copy_nonoverlapping(block.as_ptr(), d.cbw.0, CBW_LEN) };
        match self.bulk(k, false, cbw_daddr, CBW_LEN) {
            Ok(_) => {}
            Err(CC_STALL) => {
                return Err(self.after_reset(k, "the disk refused a command block".into()));
            }
            Err(cc) => {
                // Whatever it was (a transaction error, no answer), the
                // disk and both endpoints start again from nothing.
                return Err(self.after_reset(k, format!("command block: completion code {cc}")));
            }
        }
        let mut moved = 0;
        if len > 0 {
            match self.bulk(k, device_in, daddr, len) {
                Ok(n) => moved = n,
                Err(CC_STALL) => {
                    if let Err(stuck) = self.bulk_unstall(k, device_in) {
                        return Err(format!("data: it stalled, and {stuck}"));
                    }
                }
                Err(cc) => {
                    return Err(self.after_reset(k, format!("data: completion code {cc}")));
                }
            }
        }
        let mut tries = 0;
        loop {
            // SAFETY: the disk's 64 bytes for status words.
            unsafe { csw.write_bytes(0, CSW_LEN) };
            match self.bulk(k, true, csw_daddr, CSW_LEN) {
                Ok(_) => break,
                Err(CC_STALL) if tries == 0 => {
                    if let Err(stuck) = self.bulk_unstall(k, true) {
                        return Err(format!("status: it stalled, and {stuck}"));
                    }
                    tries += 1;
                }
                Err(cc) => {
                    return Err(self.after_reset(k, format!("status: completion code {cc}")));
                }
            }
        }
        // SAFETY: as above; the controller wrote it.
        let got = unsafe { std::slice::from_raw_parts(csw, CSW_LEN) };
        match csw_status(got, tag) {
            Some(2) | None => Err(self.after_reset(k, "a phase error".into())),
            Some(status) => Ok((status, moved)),
        }
    }

    /// [`Xhci::scsi`] with fewer waits: the command block and the data
    /// queued at once, and the status word with them when the data goes
    /// out. Data coming in is waited for before the status word is asked
    /// for: QEMU's disk, asked for both at once, never answers. `None` when
    /// something went wrong on the way: the endpoints are running again
    /// and the command can be sent the slow way.
    fn scsi_fast(
        &mut self,
        k: usize,
        cdb: &[u8],
        device_in: bool,
        daddr: u64,
        len: usize,
    ) -> Option<(u8, usize)> {
        let d = self.disks[k].as_mut()?;
        d.tag = d.tag.wrapping_add(1);
        let (tag, slot) = (d.tag, d.slot);
        let block = cbw(tag, len as u32, device_in, cdb);
        let (cbw_daddr, csw_daddr, csw) = (d.cbw.1, d.csw.1, d.csw.0);
        // SAFETY: the disk's 64 bytes for command blocks and for status
        // words.
        unsafe {
            ptr::copy_nonoverlapping(block.as_ptr(), d.cbw.0, CBW_LEN);
            csw.write_bytes(0, CSW_LEN);
        }
        let reading = device_in && len > 0;
        let (out_dci, _) = self.queue_bulk(k, false, cbw_daddr, CBW_LEN, false)?;
        let data = if len > 0 {
            self.queue_bulk(k, device_in, daddr, len, reading)?.1
        } else {
            Vec::new()
        };
        let in_dci = self.disks[k].as_ref()?.bulk_in.dci;
        let mut status_at = None;
        if !reading {
            status_at = Some(self.queue_bulk(k, true, csw_daddr, CSW_LEN, true)?.1[0].0);
        }
        self.ring_doorbell(slot, out_dci);
        self.ring_doorbell(slot, in_dci);
        let data_end = data.last().map(|a| a.0);
        let mut moved = len;
        let ok = loop {
            let Ok(ev) = self.wait_event_for("a SCSI command", 10 * DEADLINE_NS, |e| {
                let dci = (e[3] >> 16 & 0x1f) as u8;
                trb_type(e) == EV_TRANSFER
                    && (e[3] >> 24) as u8 == slot
                    && (dci == in_dci || dci == out_dci)
            }) else {
                break false;
            };
            let ptr = ev[0] as u64 | (ev[1] as u64) << 32;
            let cc = ev[2] >> 24;
            if Some(ptr) == status_at {
                break matches!(cc, CC_SUCCESS | CC_SHORT);
            }
            let data_done = match cc {
                CC_SHORT => {
                    if let Some(&(_, before, n)) = data.iter().find(|a| a.0 == ptr) {
                        moved = before + n.saturating_sub((ev[2] & 0xff_ffff) as usize);
                    }
                    true
                }
                CC_SUCCESS => Some(ptr) == data_end,
                _ => break false,
            };
            if reading && data_done && status_at.is_none() {
                status_at = Some(self.queue_bulk(k, true, csw_daddr, CSW_LEN, true)?.1[0].0);
                self.ring_doorbell(slot, in_dci);
            }
        };
        if !ok {
            if let Err(stuck) = self.disk_reset(k) {
                println!("udrv-xhci: disk {k}: {stuck}");
            }
            return None;
        }
        // SAFETY: as above; the controller wrote it.
        let got = unsafe { std::slice::from_raw_parts(csw, CSW_LEN) };
        match csw_status(got, tag) {
            Some(2) | None => {
                if let Err(stuck) = self.disk_reset(k) {
                    println!("udrv-xhci: disk {k}: a phase error, and {stuck}");
                }
                None
            }
            Some(status) => Some((status, moved)),
        }
    }

    /// The reset recovery of bulk-only transport: the class reset, and
    /// both endpoints running again. `Err` is an endpoint not brought
    /// back, and then the disk is gone with its memory left to the
    /// controller: see [`Xhci::bulk_restart`].
    fn disk_reset(&mut self, k: usize) -> Result<(), Stuck> {
        let Some(d) = self.disks[k].as_ref() else {
            return Ok(());
        };
        let (slot, iface) = (d.slot, d.iface);
        if let Some(dev) = self.device(slot) {
            let _ = self.control(
                dev,
                Setup {
                    request_type: 0x21,
                    request: BOT_RESET,
                    value: 0,
                    index: iface as u16,
                    length: 0,
                },
                &[],
            );
        }
        self.bulk_unstall(k, true)?;
        self.bulk_unstall(k, false)
    }

    /// [`Xhci::disk_reset`] after something went wrong, with what to say
    /// about it: the reset failing has the last word, because the disk is
    /// then gone and its memory left to the controller.
    fn after_reset(&mut self, k: usize, why: String) -> String {
        match self.disk_reset(k) {
            Ok(()) => why,
            Err(stuck) => format!("{why}; and its endpoint was not brought back: {stuck}"),
        }
    }

    /// One look at whether disk `k` is ready (TEST UNIT READY); when it is
    /// not, what it has to say (a medium changed, becoming ready) is taken,
    /// as REQUEST SENSE does. To be asked again a while later, without the
    /// controller held meanwhile.
    pub fn disk_ready(&mut self, k: usize) -> Result<bool, String> {
        let (status, _) = self.scsi(k, &[0; 6], false, 0, 0)?;
        if status != 0 {
            let daddr = self.disk_page(k)?.1;
            self.scsi(k, &[0x03, 0, 0, 0, 18, 0], true, daddr, 18)?;
        }
        Ok(status == 0)
    }

    /// The page of the device of disk `k`, which its replies go through.
    fn disk_page(&self, k: usize) -> Result<(*mut u8, u64), String> {
        let slot = self.disks[k].as_ref().ok_or("the disk is gone")?.slot;
        let dev = self.device(slot).ok_or("the disk is gone")?;
        Ok(self.devices[dev].buf)
    }

    /// The size of disk `k`, ready, in sectors of [`SECTOR`] bytes.
    pub fn disk_size(&mut self, k: usize) -> Result<u64, String> {
        let (buf, daddr) = self.disk_page(k)?;
        let read_capacity = |x: &mut Xhci, sixteen: bool| -> Result<(u64, u32), String> {
            let (cdb, len) = if sixteen {
                (
                    vec![0x9e, 0x10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 32, 0, 0],
                    32,
                )
            } else {
                (vec![0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0], 8)
            };
            let (status, n) = x.scsi(k, &cdb, true, daddr, len)?;
            // SAFETY: the device's page, which the command wrote.
            let b = unsafe { std::slice::from_raw_parts(buf, n) };
            if status != 0 || n < 8 {
                return Err("READ CAPACITY failed".into());
            }
            Ok(if sixteen && n >= 12 {
                (
                    u64::from_be_bytes(b[0..8].try_into().unwrap()),
                    u32::from_be_bytes(b[8..12].try_into().unwrap()),
                )
            } else {
                (
                    u32::from_be_bytes(b[0..4].try_into().unwrap()) as u64,
                    u32::from_be_bytes(b[4..8].try_into().unwrap()),
                )
            })
        };
        let (mut last, mut block) = read_capacity(self, false)?;
        if last == u32::MAX as u64 {
            (last, block) = read_capacity(self, true)?;
        }
        let sectors = disk_sectors(last, block)?;
        if let Some(d) = self.disks[k].as_mut() {
            d.sectors = sectors;
        }
        Ok(sectors)
    }

    /// What disk `k` says it is: its maker and its model, from a SCSI
    /// INQUIRY (SPC-4 §6.4), with the spaces SCSI pads them with taken off
    /// and anything unprintable dropped.
    ///
    /// The kernel cannot ask: the device is this driver's. It asks once,
    /// when the disk comes up, and hands the answer over with the disk
    /// (`ECLIPSE_BLOCK_SERVE`), which is how
    /// `/sys/block/<disk>/device/{vendor,model}` has anything to say about a
    /// disk a process serves. A disk that will not answer is served all the
    /// same: this is a name, not a part of driving it.
    pub fn disk_name(&mut self, k: usize) -> Result<(String, String), String> {
        let (buf, daddr) = self.disk_page(k)?;
        // 36 bytes is the standard INQUIRY every device answers; the vendor
        // is bytes 8..16 and the product 16..32.
        let (status, n) = self.scsi(k, &[0x12, 0, 0, 0, 36, 0], true, daddr, 36)?;
        if status != 0 || n < 32 {
            return Err("INQUIRY failed".into());
        }
        // SAFETY: the device's page, which the command wrote.
        let b = unsafe { std::slice::from_raw_parts(buf, n) };
        Ok((scsi_text(&b[8..16]), scsi_text(&b[16..32])))
    }

    /// Disk `k` could not be brought up or could not be published: it
    /// goes, and its device with it when the disk was all this driver
    /// drove of it, as one that has nothing this driver drives.
    ///
    /// `true` when the controller may still reach the memory handed to the
    /// disk ([`Xhci::disk_quarantined`]): nobody may give those pages back.
    pub fn disk_failed(&mut self, k: usize) -> bool {
        let Some(slot) = self.disks.get(k).and_then(|d| d.as_ref()).map(|d| d.slot) else {
            return self.disk_quarantined(k);
        };
        if self.hids.iter().flatten().any(|h| h.slot == slot) {
            // The device stays, because a keyboard or a pointer of it is
            // still driven: the controller keeps the slot on purpose, and
            // with it the disk's two bulk endpoint contexts and the rings
            // they name. Nothing here has stopped those endpoints, so the
            // disk's memory is still the controller's to reach.
            self.disks[k] = None;
            self.quarantined.push(k);
            println!(
                "udrv-xhci: disk {k} is quarantined: its device stays, and its endpoints were not stopped"
            );
            return true;
        }
        !self.forget(slot).quarantined.is_empty()
    }

    /// Disks added since this was last asked.
    pub fn new_disks(&mut self) -> Vec<usize> {
        std::mem::take(&mut self.fresh_disks)
    }

    /// Read or write disk `k`: `sectors` sectors from `sector`, at `daddr`
    /// (memory the controller reaches). Or, with no sectors, flush its
    /// cache. `Err` is the disk gone or not answering; `Ok(false)` a
    /// request it refused.
    pub fn disk_io(
        &mut self,
        k: usize,
        write: bool,
        sector: u64,
        sectors: u32,
        daddr: u64,
    ) -> Result<bool, String> {
        if self.disks.get(k).and_then(|d| d.as_ref()).is_none() {
            return Err("the disk is gone".into());
        }
        if sectors == 0 {
            // SYNCHRONIZE CACHE(10): a disk with no cache may refuse it,
            // and then has nothing to put on the medium either.
            let _ = self.scsi(k, &[0x35, 0, 0, 0, 0, 0, 0, 0, 0, 0], false, 0, 0)?;
            return Ok(true);
        }
        let cdb = scsi_rw(write, sector, sectors);
        let len = sectors as usize * SECTOR;
        let (status, moved) = match self.scsi_fast(k, &cdb, !write, daddr, len) {
            Some(r) => r,
            None => self.scsi(k, &cdb, !write, daddr, len)?,
        };
        Ok(status == 0 && moved == len)
    }

    /// String descriptor `index`, empty when there is none.
    fn string(&mut self, dev: usize, index: u8) -> String {
        if index == 0 {
            return String::new();
        }
        self.control_in(
            dev,
            Setup::get_descriptor(DESC_STRING, index, LANG_EN_US, 255),
        )
        .map(|d| string_text(&d))
        .unwrap_or_default()
    }

    /// The device on `port` is gone: its slot goes, and its HIDs.
    pub fn detach(&mut self, port: u8) -> Vec<usize> {
        let roots: Vec<u8> = self
            .devices
            .iter()
            .filter(|d| d.port == port && d.parent.is_none())
            .map(|d| d.slot)
            .collect();
        let mut gone = Vec::new();
        for slot in roots {
            gone.extend(self.forget(slot).hids);
        }
        gone
    }

    /// Keep what `/sys/bus/usb/devices` says about a device, replacing what
    /// its slot said before: a slot is handed out again once its device is
    /// gone, and a device that is enumerated twice (a reattach) is one
    /// device and not two.
    fn note(&mut self, seen: crate::usbsys::Seen) {
        if self.listed.contains(&seen) {
            return;
        }
        self.listed.retain(|u| u.slot != seen.slot);
        self.listed.push(seen);
        self.listed_rev += 1;
    }

    /// What to tell the kernel about this controller's devices, and the
    /// revision it is: `None` while nothing has changed since `was`.
    ///
    /// `lsusb` reads a tree and not a stream, so there is nothing to say
    /// until a device comes or goes -- and announcing on every service pass
    /// would be a system call per look.
    pub fn usb_announcement(&self, bdf: &str, was: u64) -> Option<(String, u64)> {
        (self.listed_rev != was).then(|| {
            (
                crate::usbsys::announcement(bdf, &self.listed),
                self.listed_rev,
            )
        })
    }

    /// Whether the controller may still reach the memory that was handed
    /// to disk `k`: its device went while the controller held on to its
    /// slot, so nothing proves it has stopped reading and writing the
    /// disk's buffers. Nobody may unpin or unmap them after this answers
    /// `true`; they stay this process's until it dies, when the kernel
    /// resets the controller and takes them back itself.
    pub fn disk_quarantined(&self, k: usize) -> bool {
        self.quarantined.contains(&k)
    }

    /// Device `slot` is gone, and whatever is behind it if it is a hub: its
    /// slot is disabled, and its HIDs, disks and hubs go.
    fn forget(&mut self, slot: u8) -> Forgotten {
        let mut gone = Forgotten::default();
        let children: Vec<u8> = self
            .devices
            .iter()
            .filter(|d| d.parent.is_some_and(|(hub, _)| hub == slot))
            .map(|d| d.slot)
            .collect();
        for child in children {
            let from_child = self.forget(child);
            gone.hids.extend(from_child.hids);
            gone.quarantined.extend(from_child.quarantined);
        }
        let disabled = matches!(
            self.command(
                "disable slot",
                [0, 0, 0, TRB_DISABLE_SLOT << 10 | (slot as u32) << 24],
            ),
            Ok((CC_SUCCESS, _))
        );
        if disabled {
            // SAFETY: entry `slot` of the DCBAA.
            unsafe { self.dcbaa.add(slot as usize).write_volatile(0) };
            // The controller has let go of the slot's rings and contexts
            // (xHCI 1.2 §4.6.4): they go back, for the next device. What it
            // said of them before is no news of the next one.
            if let Some(d) = self.device(slot) {
                for (daddr, len) in std::mem::take(&mut self.devices[d].dma) {
                    self.mem.give(daddr, len);
                }
            }
            self.stash
                .retain(|e| !(trb_type(e) == EV_TRANSFER && (e[3] >> 24) as u8 == slot));
        } else {
            // The controller may still hold the slot, and its contexts
            // with it: they stay where they are, as does what they name.
            println!("udrv-xhci: slot {slot} was not disabled: its memory is left to it");
        }
        self.devices.retain(|d| d.slot != slot);
        if self.listed.iter().any(|u| u.slot == slot) {
            self.listed.retain(|u| u.slot != slot);
            self.listed_rev += 1;
        }
        for k in 0..self.disks.len() {
            if !self.disks[k].as_ref().is_some_and(|d| d.slot == slot) {
                continue;
            }
            self.disks[k] = None;
            if !disabled {
                // Its window is the controller's for as long as the
                // controller holds the slot that names it: the thread
                // serving it must not give those pages back.
                println!(
                    "udrv-xhci: disk {k} of slot {slot} is quarantined: its memory is left to the controller"
                );
                gone.quarantined.push(k);
                self.quarantined.push(k);
            }
        }
        for h in self.hubs.iter_mut() {
            if h.as_ref().is_some_and(|h| h.slot == slot) {
                *h = None;
            }
        }
        for (i, h) in self.hids.iter_mut().enumerate() {
            if h.as_ref().is_some_and(|h| h.slot == slot) {
                *h = None;
                gone.hids.push(i);
            }
        }
        gone
    }

    /// A hub request to port `port` (0 the hub itself) of device `dev`.
    fn hub_request(
        &mut self,
        dev: usize,
        request: u8,
        feature: u16,
        port: u8,
    ) -> Result<(), String> {
        let s = Setup {
            request_type: 0x23,
            request,
            value: feature,
            index: port as u16,
            length: 0,
        };
        self.control(dev, s, &[]).map(|_| ())
    }

    /// A hub port's status and what changed in it.
    fn hub_port_status(&mut self, dev: usize, port: u8) -> Result<(u16, u16), String> {
        let s = Setup {
            request_type: 0xa3,
            request: REQ_GET_STATUS,
            value: 0,
            index: port as u16,
            length: 4,
        };
        let b = self.control_in(dev, s)?;
        if b.len() < 4 {
            return Err("a port status cut short".into());
        }
        Ok((
            u16::from_le_bytes([b[0], b[1]]),
            u16::from_le_bytes([b[2], b[3]]),
        ))
    }

    /// Device `dev` is a hub: configure it, power its ports, start its
    /// status change endpoint, and enumerate what is on its ports.
    fn hub_start(&mut self, dev: usize, config: &[u8], name: &str) -> Result<Vec<usize>, String> {
        let d = &self.devices[dev];
        let (slot, port, speed, route, tt, tier) = (d.slot, d.port, d.speed, d.route, d.tt, d.tier);
        let super_speed = speed > SPEED_HIGH;
        let (addr, mps, b_interval, bursts) =
            class_interrupt_in(config, CLASS_HUB).ok_or("a hub with no status change endpoint")?;
        let value = config.get(5).copied().unwrap_or(1);
        self.control(
            dev,
            Setup {
                request_type: 0,
                request: REQ_SET_CONFIGURATION,
                value: value as u16,
                index: 0,
                length: 0,
            },
            &[],
        )?;
        let (kind, len) = if super_speed {
            (DESC_SS_HUB, 12)
        } else {
            (DESC_HUB, 9)
        };
        let hub = self.control_in(
            dev,
            Setup {
                request_type: 0xa0,
                ..Setup::get_descriptor(kind, 0, 0, len)
            },
        )?;
        if super_speed {
            // Its tier, which it reads its part of each route string by
            // (USB 3.2 §10.16.2.9): how many hubs it is behind. One on a
            // root port is at 0, where it starts, so a refusal is only told.
            let depth = Setup {
                request_type: 0x20,
                request: REQ_SET_HUB_DEPTH,
                value: tier as u16,
                index: 0,
                length: 0,
            };
            if let Err(e) = self.control(dev, depth, &[]) {
                println!("udrv-xhci: \"{name}\": set hub depth {tier}: {e}");
            }
        }
        if hub.len() < 7 {
            return Err("a hub descriptor cut short".into());
        }
        // A port past 15 cannot be named in a route string tier (xHCI 1.2
        // §8.9), so this driver drives the first 15 and says plainly that
        // it is not driving the rest, rather than passing a part of the
        // hub off as the whole of it.
        let ports = hub[2].min(ROUTE_PORTS);
        if hub[2] > ROUTE_PORTS {
            println!(
                "udrv-xhci: \"{name}\" has {} ports, and this driver reaches {ROUTE_PORTS} of them: nothing on ports {}..={} is driven",
                hub[2],
                ROUTE_PORTS + 1,
                hub[2]
            );
        }
        let characteristics = u16::from_le_bytes([hub[3], hub[4]]);
        let power_good = Duration::from_millis(hub[5] as u64 * 2 + 20);

        // The slot says it is a hub, with how many ports; a high-speed one
        // says how long its translator thinks.
        self.clear_input(dev);
        let dci = (addr & 0xf) * 2 + 1;
        let ring = self.ring_for(dev)?;
        let deq = ring.dequeue();
        let c = self.input(dev, dci as usize + 1);
        let words = interrupt_in_context(speed, b_interval, mps, bursts);
        let mps = mps.max(1) as u32;
        self.set(c, 0, words[0]);
        self.set(c, 1, words[1]);
        self.set(c, 2, deq as u32);
        self.set(c, 3, (deq >> 32) as u32);
        self.set(c, 4, words[2]);
        self.set(self.input(dev, 0), 1, 1 | 1 << dci);
        let slot_ctx = self.input(dev, 1);
        self.set(
            slot_ctx,
            0,
            (dci as u32) << 27 | 1 << 26 | speed << 20 | route,
        );
        self.set(slot_ctx, 1, (port as u32) << 16 | (ports as u32) << 24);
        let think = if speed == SPEED_HIGH {
            ((characteristics >> 5) & 3) as u32
        } else {
            0
        };
        self.set(slot_ctx, 2, tt | think << 16);
        let ictx = self.devices[dev].input_ctx.1;
        self.command_ok(
            "configure endpoint",
            [
                ictx as u32,
                (ictx >> 32) as u32,
                0,
                TRB_CONFIGURE_EP << 10 | (slot as u32) << 24,
            ],
        )?;
        let mut ep = InEndpoint {
            dci,
            ring,
            mps: mps as usize,
            pending: Vec::new(),
            stalled: false,
        };
        for _ in 0..2 {
            let buf = self.take_for(dev, mps as usize, 64)?;
            queue_in(&mut ep, buf.0, buf.1);
        }
        self.ring_doorbell(slot, dci);
        self.hubs.push(Some(Hub {
            slot,
            ports,
            super_speed,
            ep,
            tries: vec![0; ports as usize + 1],
        }));
        let h = self.hubs.len() - 1;

        for p in 1..=ports {
            self.hub_request(dev, REQ_SET_FEATURE, HUB_PORT_POWER, p)?;
        }
        // Its ports are walked later, by whoever drives this driver: the
        // walk is a reset and an enumeration per port, and `power_good`
        // alone is up to half a second (`bPwrOn2PwrGood` is in units of
        // two milliseconds). Doing it here is doing it with the
        // controller's lock held, with every key of every device already
        // on the controller waiting behind a hub that was just plugged in.
        self.fresh_hubs.push((h, power_good));
        Ok(Vec::new())
    }

    /// The hubs whose ports have not been walked yet, each with how long
    /// to wait before reading them. The caller walks each port with
    /// [`Xhci::hub_port_look`], taking the controller for one port at a
    /// time.
    pub fn take_fresh_hubs(&mut self) -> Vec<(usize, Duration)> {
        std::mem::take(&mut self.fresh_hubs)
    }

    /// How many ports hub `h` has, 0 for a hub that is gone.
    pub fn hub_ports(&self, h: usize) -> u8 {
        self.hubs
            .get(h)
            .and_then(|h| h.as_ref())
            .map_or(0, |h| h.ports)
    }

    /// One port of hub `h` looked at: see [`Xhci::hub_port`]. `Err` of
    /// [`PortError::Hub`] is the hub itself gone or not answering, and
    /// the rest of its ports are not worth looking at.
    pub fn hub_port_look(&mut self, h: usize, p: u8) -> Result<Changes, PortError> {
        self.hub_port(h, p)
    }

    /// Hub `h`'s own changes cleared, when bit 0 of its bitmap says it has
    /// any: see [`Xhci::hub_own_changes`]. One request to the hub, so that
    /// the caller can take the controller for this and let it go again.
    pub fn hub_own_look(&mut self, h: usize) -> Result<(), String> {
        let Some(slot) = self.hubs.get(h).and_then(|h| h.as_ref()).map(|h| h.slot) else {
            return Ok(());
        };
        self.hub_own_changes(slot)
    }

    /// Port `p` of hub `h` may have changed: what is on it now is
    /// enumerated, what left it is forgotten.
    fn hub_port(&mut self, h: usize, p: u8) -> Result<Changes, PortError> {
        use PortError::{Hub, Port};
        let mut out = Changes::default();
        let Some((hub_slot, super_speed)) = self
            .hubs
            .get(h)
            .and_then(|h| h.as_ref())
            .map(|h| (h.slot, h.super_speed))
        else {
            return Ok(out);
        };
        let dev = self.device(hub_slot).ok_or(Hub("the hub is gone".into()))?;
        let (status, change) = self.hub_port_status(dev, p).map_err(Hub)?;
        for f in hub_change_features(change, super_speed) {
            self.hub_request(dev, REQ_CLEAR_FEATURE, f, p)
                .map_err(Hub)?;
        }
        let child = self
            .devices
            .iter()
            .find(|d| d.parent == Some((hub_slot, p)))
            .map(|d| d.slot);
        let connected = status & HUB_STATUS_CONNECTED != 0;
        let came = change & HUB_CHANGE_CONNECTION != 0;
        if let Some(c) = child {
            if connected && !came {
                return Ok(out);
            }
            out.gone.extend(self.forget(c).hids);
        }
        if !connected {
            self.hub_tries(h, p, Some(0));
            return Ok(out);
        }
        // Nothing driven here: tried while it is owed a try, and then left
        // alone until it is plugged in again. See `hub_port_tries`.
        let Some(tries) = hub_port_tries(self.hub_tries(h, p, None), came) else {
            return Ok(out);
        };
        self.hub_tries(h, p, Some(tries));
        let d = &self.devices[dev];
        let (root, route, tier, speed, tt) = (d.port, d.route, d.tier, d.speed, d.tt);
        let path = format!("{}.{p}", d.path);
        let Some(child_route) = child_route(route, tier, p) else {
            return Err(Port(format!("{path}: too many hubs deep")));
        };
        if !self.hub_debounced(dev, p, super_speed).map_err(Hub)? {
            return Ok(out);
        }
        self.hub_request(dev, REQ_SET_FEATURE, HUB_PORT_RESET, p)
            .map_err(Hub)?;
        let start = now_ns();
        let status = loop {
            let (status, change) = self.hub_port_status(dev, p).map_err(Hub)?;
            if change & HUB_CHANGE_RESET != 0 {
                for f in hub_change_features(change & !HUB_CHANGE_CONNECTION, super_speed) {
                    self.hub_request(dev, REQ_CLEAR_FEATURE, f, p)
                        .map_err(Hub)?;
                }
                break status;
            }
            if now_ns() - start > DEADLINE_NS {
                return Err(Port(format!("{path}: the hub never reset the port")));
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        // The device gets 10 ms to recover from its reset (USB 2.0 §9.2.6.2).
        std::thread::sleep(Duration::from_millis(10));
        let child_speed = hub_port_speed(status, speed);
        let child_tt = if speed == SPEED_HIGH && child_speed != SPEED_HIGH {
            hub_slot as u32 | (p as u32) << 8
        } else {
            tt
        };
        out.added = self
            .add_device(
                root,
                path,
                child_route,
                tier + 1,
                Some((hub_slot, p)),
                child_tt,
                child_speed,
            )
            .map_err(Port)?;
        // Driven: the tries it took do not count against the next device
        // on this port.
        self.hub_tries(h, p, Some(0));
        Ok(out)
    }

    /// Whether the device on port `p` of the hub at `dev` is there to
    /// stay: its connection read the same for [`DEBOUNCE_STABLE`], as on a
    /// root port. See [`debounce`]. Each change the bounce raises is
    /// cleared as it is read, the connection one included: what the caller
    /// has to know is on the status, not on the change.
    fn hub_debounced(&mut self, dev: usize, p: u8, super_speed: bool) -> Result<bool, String> {
        let start = now_ns();
        let mut since = start;
        let mut was = self.hub_port_status(dev, p)?.0 & HUB_STATUS_CONNECTED != 0;
        loop {
            let (same_for, waited) = (
                Duration::from_nanos(now_ns() - since),
                Duration::from_nanos(now_ns() - start),
            );
            match debounce(was, same_for, waited) {
                Debounce::Settled => return Ok(true),
                Debounce::Gone => return Ok(false),
                Debounce::GaveUp => {
                    println!("udrv-xhci: hub port {p}: its connection never settled");
                    return Ok(false);
                }
                Debounce::Wait => {}
            }
            std::thread::sleep(DEBOUNCE_STEP);
            let (status, change) = self.hub_port_status(dev, p)?;
            for f in hub_change_features(change, super_speed) {
                self.hub_request(dev, REQ_CLEAR_FEATURE, f, p)?;
            }
            let now = status & HUB_STATUS_CONNECTED != 0;
            if now != was {
                was = now;
                since = now_ns();
            }
        }
    }

    /// What port `p` of hub `h` has been tried, after storing `set` when
    /// there is one. Zero for a hub or a port that is not there.
    fn hub_tries(&mut self, h: usize, p: u8, set: Option<u8>) -> u8 {
        let Some(t) = self
            .hubs
            .get_mut(h)
            .and_then(|h| h.as_mut())
            .and_then(|h| h.tries.get_mut(p as usize))
        else {
            return 0;
        };
        if let Some(v) = set {
            *t = v;
        }
        *t
    }

    /// The hub in `slot` said it changed itself (bit 0 of its bitmap): a
    /// change of its power or an over-current. Each one cleared, or the
    /// hub says so again at every interval of its endpoint for as long as
    /// it is plugged in.
    fn hub_own_changes(&mut self, slot: u8) -> Result<(), String> {
        let dev = self.device(slot).ok_or("the hub is gone")?;
        let b = self.control_in(
            dev,
            Setup {
                request_type: 0xa0,
                request: REQ_GET_STATUS,
                value: 0,
                index: 0,
                length: 4,
            },
        )?;
        let change = b.get(2..4).map_or(0, |c| u16::from_le_bytes([c[0], c[1]]));
        for f in hub_own_change_features(change) {
            let clear = Setup {
                request_type: 0x20,
                request: REQ_CLEAR_FEATURE,
                value: f,
                index: 0,
                length: 0,
            };
            self.control(dev, clear, &[])?;
        }
        Ok(())
    }

    /// Hub `h` said ports in `bitmap` changed: each one looked at again.
    ///
    /// This holds the controller for the whole walk, and one port of it is
    /// a reset, a debounce and a whole enumeration: hundreds of
    /// milliseconds, during which no key of any other device on the
    /// controller gets out. The driver does not use it for that reason:
    /// see [`Xhci::hub_ports`], [`changed_ports`], [`Xhci::hub_own_look`]
    /// and [`Xhci::hub_port_look`], which are the same walk with the
    /// controller taken for one port at a time.
    #[cfg(test)]
    pub fn hub_changed(&mut self, h: usize, bitmap: &[u8]) -> Changes {
        let mut out = Changes::default();
        let Some((ports, slot)) = self
            .hubs
            .get(h)
            .and_then(|h| h.as_ref())
            .map(|h| (h.ports, h.slot))
        else {
            return out;
        };
        if bitmap.first().is_some_and(|b| b & 1 != 0) {
            if let Err(e) = self.hub_own_changes(slot) {
                println!("udrv-xhci: hub: {e}");
            }
        }
        for p in changed_ports(bitmap, ports) {
            match self.hub_port(h, p) {
                Ok(c) => {
                    out.added.extend(c.added);
                    out.gone.extend(c.gone);
                }
                Err(PortError::Hub(e) | PortError::Port(e)) => {
                    println!("udrv-xhci: hub port {p}: {e}")
                }
            }
        }
        out
    }

    /// Light a keyboard's LEDs: an output report through endpoint 0.
    pub fn set_leds(&mut self, hid: usize, report: u8) -> Result<(), String> {
        let Some(h) = self.hids.get(hid).and_then(|h| h.as_ref()) else {
            return Ok(());
        };
        let (slot, iface) = (h.slot, h.iface);
        let dev = self.device(slot).ok_or("no such device")?;
        let s = Setup {
            request_type: 0x21,
            request: HID_SET_REPORT,
            value: 0x0200,
            index: iface as u16,
            length: 1,
        };
        self.control(dev, s, &[report]).map(|_| ())
    }

    /// Take every event there is: reports, each handed out and its buffer
    /// queued again, and ports that changed.
    pub fn service(&mut self) -> Found {
        let mut found = Found::default();
        let mut unstall = Vec::new();
        while let Some(ev) = self.next_event() {
            match trb_type(&ev) {
                EV_TRANSFER => {
                    let slot = (ev[3] >> 24) as u8;
                    let dci = (ev[3] >> 16 & 0x1f) as u8;
                    let at = ev[0] as u64 | (ev[1] as u64) << 32;
                    let cc = ev[2] >> 24;
                    let left = (ev[2] & 0xff_ffff) as usize;
                    if let Some((k, hub)) = self.hubs.iter_mut().enumerate().find_map(|(k, h)| {
                        h.as_mut()
                            .filter(|h| h.slot == slot && h.ep.dci == dci)
                            .map(|h| (k, h))
                    }) {
                        if let Some(at_k) = hub.ep.pending.iter().position(|p| p.0 == at) {
                            let (_, buf, daddr) = hub.ep.pending.remove(at_k);
                            if cc == CC_SUCCESS || cc == CC_SHORT {
                                let n = hub.ep.mps.saturating_sub(left);
                                // SAFETY: the transfer's buffer, of which it
                                // wrote `n` bytes.
                                let r = unsafe { std::slice::from_raw_parts(buf, n) }.to_vec();
                                found.hubs.push((k, r));
                            }
                            if cc_halts_endpoint(cc) {
                                // Rung again as it is, a halted endpoint
                                // would never say a port changed again.
                                hold_halted(&mut hub.ep, buf, daddr, slot, &mut unstall);
                            } else {
                                queue_in(&mut hub.ep, buf, daddr);
                                self.regs.w32(self.db + 4 * slot as usize, dci as u32);
                            }
                        }
                        continue;
                    }
                    let Some((i, h)) = self.hids.iter_mut().enumerate().find_map(|(i, h)| {
                        h.as_mut()
                            .filter(|h| h.slot == slot && h.ep.dci == dci)
                            .map(|h| (i, h))
                    }) else {
                        continue;
                    };
                    let Some(k) = h.ep.pending.iter().position(|p| p.0 == at) else {
                        continue;
                    };
                    let (_, buf, daddr) = h.ep.pending.remove(k);
                    match cc {
                        CC_SUCCESS | CC_SHORT => {
                            let n = h.ep.mps.saturating_sub(left);
                            // SAFETY: the transfer's buffer, `mps` bytes,
                            // of which it wrote `n`.
                            let r = unsafe { std::slice::from_raw_parts(buf, n) }.to_vec();
                            found.reports.push((i, r));
                            queue_in(&mut h.ep, buf, daddr);
                            self.regs.w32(self.db + 4 * slot as usize, dci as u32);
                        }
                        cc if cc_halts_endpoint(cc) => {
                            // A STALL, or a transaction error, babble...:
                            // the endpoint is halted and a doorbell does
                            // nothing until it is reset.
                            hold_halted(&mut h.ep, buf, daddr, slot, &mut unstall);
                        }
                        _ => {
                            // A transfer lost (a missed service interval);
                            // the others still run.
                            queue_in(&mut h.ep, buf, daddr);
                            self.regs.w32(self.db + 4 * slot as usize, dci as u32);
                        }
                    }
                }
                EV_PORT => {
                    let port = (ev[0] >> 24) as u8;
                    if (1..=self.ports).contains(&port) {
                        let sc = self.portsc(port);
                        self.set_portsc(port, sc, sc & PORT_CHANGES);
                        let csc = sc & PORT_CSC != 0;
                        match found.ports.iter_mut().find(|(p, _)| *p == port) {
                            Some((_, c)) => *c |= csc,
                            None => found.ports.push((port, csc)),
                        }
                    }
                }
                _ => {}
            }
        }
        self.events_read();
        for (slot, dci) in unstall {
            if let Some(dev) = self.device(slot) {
                if let Ok(restarted) = self.unstall(dev, dci) {
                    self.requeue_stalled(slot, dci, restarted);
                }
            }
        }
        found
    }

    /// Whether any interrupt endpoint is halted still: one whose reset did
    /// not take. See [`Xhci::retry_stalls`].
    pub fn stalled_any(&self) -> bool {
        self.hids.iter().flatten().any(|h| h.ep.stalled)
            || self.hubs.iter().flatten().any(|h| h.ep.stalled)
    }

    /// Every halted endpoint reset again, and the HIDs still halted after
    /// it named, so their keys can go up.
    ///
    /// [`Xhci::service`] resets an endpoint that halts in the same pass,
    /// once: when that reset itself fails (the controller answers the
    /// Reset Endpoint with anything but success, or the Set TR Dequeue
    /// behind it does), nothing tried again. And nothing could: a halted
    /// endpoint says nothing more, so no interrupt comes to say the
    /// keyboard is there -- the keyboard was mute until it was unplugged,
    /// with whatever key was down when it halted still down for everyone
    /// reading the node. Linux reissues the reset from `hid_io_error`'s
    /// retry timer for the same reason.
    pub fn retry_stalls(&mut self) -> Vec<usize> {
        let halted: Vec<(u8, u8)> = self
            .hids
            .iter()
            .flatten()
            .filter(|h| h.ep.stalled)
            .map(|h| (h.slot, h.ep.dci))
            .chain(
                self.hubs
                    .iter()
                    .flatten()
                    .filter(|h| h.ep.stalled)
                    .map(|h| (h.slot, h.ep.dci)),
            )
            .collect();
        for (slot, dci) in halted {
            let Some(dev) = self.device(slot) else {
                continue;
            };
            match self.unstall(dev, dci) {
                Ok(restarted) => self.requeue_stalled(slot, dci, restarted),
                Err(e) => println!("udrv-xhci: slot {slot} endpoint {dci}: {e}"),
            }
        }
        self.hids
            .iter()
            .enumerate()
            .filter(|(_, h)| h.as_ref().is_some_and(|h| h.ep.stalled))
            .map(|(i, _)| i)
            .collect()
    }

    /// The buffers a halt held back, queued again: a HID's or a hub's.
    /// `restarted`: whether the ring starts again past every TRB it held,
    /// so that each buffer goes in again; else only the ones held back.
    fn requeue_stalled(&mut self, slot: u8, dci: u8, restarted: bool) {
        if let Some(ep) = self.in_endpoint(slot, dci) {
            let (held, live): (Vec<_>, Vec<_>) = std::mem::take(&mut ep.pending)
                .into_iter()
                .partition(|&(at, _, _)| restarted || at == 0);
            ep.pending = live;
            for (_, buf, daddr) in held {
                queue_in(ep, buf, daddr);
            }
            ep.stalled = false;
            self.ring_doorbell(slot, dci);
        }
    }

    /// Whether events wait that [`Xhci::service`] has not taken: ones a
    /// command or a control transfer set aside after it, and ones still on
    /// the event ring. Those came after the last one a disk's command
    /// waited for, while [`Xhci::quiet`] held the interrupt back: the
    /// interrupter's IP was set then, and with it EHB, so no later event
    /// sets IP again until the ring is read; a controller that does not
    /// interrupt for an IP already set when IE comes back on would leave
    /// every key after that unread until something else read the ring.
    pub fn pending(&self) -> bool {
        !self.stash.is_empty() || self.event_waits()
    }

    /// Whether the event ring has an entry not yet taken.
    fn event_waits(&self) -> bool {
        // SAFETY: entry `deq` of the event ring.
        let w3 = unsafe { ptr::read_volatile(self.events.add(self.ev.deq).cast::<u32>().add(3)) };
        (w3 & TRB_CYCLE != 0) == self.ev.cycle
    }

    /// Whether a device on `port` is driven.
    pub fn attached(&self, port: u8) -> bool {
        self.devices
            .iter()
            .any(|d| d.port == port && d.parent.is_none())
    }
}

/// The transfer into `buf` of interrupt IN endpoint `ep` of device `slot`
/// ended with the endpoint halted: its buffer is held with the others
/// until the endpoint is reset, which `unstall` asks for (once).
fn hold_halted(
    ep: &mut InEndpoint,
    buf: *mut u8,
    daddr: u64,
    slot: u8,
    unstall: &mut Vec<(u8, u8)>,
) {
    ep.stalled = true;
    ep.pending.push((0, buf, daddr));
    if !unstall.contains(&(slot, ep.dci)) {
        unstall.push((slot, ep.dci));
    }
}

/// Queue a transfer into `buf` on an interrupt IN endpoint.
fn queue_in(ep: &mut InEndpoint, buf: *mut u8, daddr: u64) {
    let at = ep.ring.push([
        daddr as u32,
        (daddr >> 32) as u32,
        ep.mps as u32,
        TRB_NORMAL << 10 | TRB_ISP | TRB_IOC,
    ]);
    ep.pending.push((at, buf, daddr));
}

mod warm;
pub use warm::{dead, link_state, warm_reset_needed, WARM_TRIES};

#[cfg(test)]
mod tests;

/// The tests of the register window and the extended capability chain, in
/// a file of their own: `xhci.rs` is near the ceiling on lines.
#[cfg(test)]
mod window_tests;

/// The tests of periodic endpoints and of a disk's arithmetic, in a file
/// of their own: `xhci.rs` is near the ceiling on lines.
#[cfg(test)]
mod periodic_tests;

#[cfg(test)]
mod warm_tests;
