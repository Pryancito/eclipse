//! An Intel e1000e network card, driven by the network stack that runs as
//! a process (`tools/eclipse-netstack`): the copper parts of Linux's
//! e1000e. The 82574 (QEMU's `e1000e`) and 82583; the 82540EM and 82545EM
//! of Linux's older `e1000` (QEMU's and VirtualBox's `e1000`, VMware's),
//! whose rings are the same ([`Part::E8254x`]); the 82571, 82572 and
//! 82573 ([`legacy`]); the 80003ES2LAN ([`es2`]); the MACs of ICH8, ICH9
//! and ICH10 ([`ich`]); and the PCH parts, from the 82577/82578 to every
//! I219 ([`pch`]). All but the first need their PHY brought up. Which
//! part it is comes with the claim ([`Part::of`]).
//!
//! The boot leaves the card to userspace with `udriver=e1000e@N`; the
//! kernel then neither brings it up nor so much as resets it, until the
//! process that claimed it dies (`zcore_drivers::user`). What the stack
//! sees is what a virtio card of its own gives it ([`crate::net`]): a
//! window of [`RX_BUFS`] receive slots and then [`TX_BUFS`] transmit slots,
//! [`BUF_SIZE`] bytes each, in the card's DMA memory, and the same
//! messages -- a frame in a receive slot ([`OP_RX`], at offset 0: this card
//! puts no header before a frame), a frame to send in a transmit slot
//! ([`OP_TX`], [`TX_HEADROOM`] bytes in), a slot given back. Nothing is
//! copied: the card reads and writes the slots themselves.
//!
//! The rings are the card's legacy descriptor rings (82574 datasheet
//! §7.1.4, §7.2.10). A slot comes back from the stack in any order, so a
//! descriptor is not a slot: each ring has a table, beside it in the same
//! page, of the slot each descriptor was given. There are more descriptors
//! than slots, so a ring is never full and its tail never has to wait.
//!
//! Two sides, as the virtio card has: whoever gives the card what the stack
//! has for it ([`Giver`]: receive slots back, frames to send; it writes the
//! tails) and the card's thread, which takes what the card has done
//! ([`Taker`]: frames received, transmit slots done with). Each has its own
//! end of each ring, and the stack's lock is never what keeps them apart.
//!
//! Interrupts are the card's receive causes and link changes, never the
//! end of a send: a send is done before the card's thread next looks
//! (QEMU sends in the write to the tail), and a transmit interrupt would
//! restart the card's moderation window every time, which put the small
//! echo of a lent e1000e at 720-830 us where it is 460-660 without
//! (#2612). Only when the card's thread is about to sleep with frames
//! still on the card does it ask for one ([`Taker::sleep_with`]).

use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use crate::claim::{self, Dma};
use crate::net::{Msg, BUF_SIZE, FRAME_MAX, OP_RX, OP_TX, RX_BUFS, TX_BUFS, TX_HEADROOM};
use crate::zx::{Handle, Status};
use crate::PAGE;

pub mod es2;
pub mod ich;
pub mod legacy;
pub mod pch;

/// Which kind of e1000e a card is, as far as bringing it up goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Part {
    /// A discrete part: the 82574L/LA (QEMU's) and the 82583V.
    Discrete,
    /// An 82540EM or 82545EM (Linux's `e1000`): the same legacy rings and
    /// registers, an internal PHY that needs nothing, but none of the
    /// 82571's additions (`IAM`, `TARC0`, `RFCTL`, `MRQC`), no MSI, and its
    /// EEPROM read through the older `EERD`.
    E8254x,
    /// An 82571 or 82572, copper: an IGP PHY behind `SWSM` ([`legacy`]).
    E82571,
    /// An 82573: an M88 PHY whose MDIO the firmware hands over
    /// ([`legacy`]).
    E82573,
    /// An 80003ES2LAN port, copper: a GG82563 PHY behind `SW_FW_SYNC`
    /// ([`es2`]).
    Es2,
    /// The MAC of an ICH8 chipset ([`ich`]).
    Ich8,
    /// The MAC of an ICH9 or ICH10 chipset ([`ich`]).
    Ich9,
    /// The first PCH (Ibex Peak), with an 82577 PHY (the mobile parts) or
    /// an 82578 (the desktop ones): [`pch`] with Linux's `pchlan`
    /// workarounds.
    Pch82577,
    Pch82578,
    /// A PCH part before Sunrise Point: 82579 (PCH2), I217 and I218 (LPT).
    Pch,
    /// Sunrise Point and later: every I219. Its queues have to be enabled
    /// by hand, its PHY may be in ULP, and its NVM is in the flash window.
    PchSpt,
}

impl Part {
    /// The part with this `vendor << 16 | device`, `None` for one this
    /// driver does not know. The same parts as the kernel's driver takes
    /// (`drivers/src/net/e1000e.rs`), so that a card the boot leaves to
    /// userspace is always one that can be driven here. 0 is a kernel
    /// that does not say, which only ever left the 82574.
    pub fn of(pci_id: u32) -> Option<Part> {
        if pci_id == 0 {
            return Some(Part::Discrete);
        }
        if pci_id >> 16 != 0x8086 {
            return None;
        }
        match pci_id as u16 {
            // 82574L, 82574LA, 82583V.
            0x10d3 | 0x10f6 | 0x150c => Some(Part::Discrete),
            // 82540EM (QEMU's and VirtualBox's e1000), 82545EM (VMware's).
            0x100e | 0x100f => Some(Part::E8254x),
            // 82571EB copper (dual, quad, quad low profile), 82571PT quad,
            // 82572PI and EI copper. Not the fiber or SerDes ones.
            0x105e | 0x10a4 | 0x10bc | 0x10d5 | 0x107d | 0x10b9 => Some(Part::E82571),
            // 82573V, E, L.
            0x108b | 0x108c | 0x109a => Some(Part::E82573),
            // 80003ES2LAN copper, DPT and SPT. Not the SerDes ones.
            0x1096 | 0x10ba => Some(Part::Es2),
            // ICH8: IGP3 (M_AMT, AMT, C, M), IFE (IFE, GT, G).
            0x1049 | 0x104a | 0x104b | 0x104d | 0x104c | 0x10c4 | 0x10c5 => Some(Part::Ich8),
            // ICH9: IGP (AMT, C, M, M_AMT, M_V), IFE (IFE, GT, G), BM;
            // ICH10: R_BM (LM, LF, V), D_BM (LM, LF, V).
            0x10bd | 0x294c | 0x10bf | 0x10f5 | 0x10cb | 0x10c0 | 0x10c3 | 0x10c2 | 0x10e5
            | 0x10cc | 0x10cd | 0x10ce | 0x10de | 0x10df | 0x1525 => Some(Part::Ich9),
            // 82577LM/LC (M_HV), 82578DM/DC (D_HV).
            0x10ea | 0x10eb => Some(Part::Pch82577),
            0x10ef | 0x10f0 => Some(Part::Pch82578),
            // 82579LM/V; I217-LM/V; I218-LM/V and the LPT-LP ones.
            0x1502 | 0x1503 | 0x153a | 0x153b | 0x155a | 0x1559 | 0x15a0..=0x15a3 => {
                Some(Part::Pch)
            }
            // I219: SPT, SPT-H, KBP, CNP, ICP, CMP, TGP, ADP, RPL, MTP,
            // LNP, ARL, PTP, NVL.
            0x156f
            | 0x1570
            | 0x15b7..=0x15be
            | 0x15d6..=0x15d8
            | 0x15e3
            | 0x15df..=0x15e2
            | 0x0d4c..=0x0d4f
            | 0x0d53
            | 0x0d55
            | 0x15f4..=0x15fc
            | 0x1a1c..=0x1a1f
            | 0x0dc5..=0x0dc8
            | 0x550a..=0x5511
            | 0x57a0
            | 0x57a1
            | 0x57b3..=0x57ba => Some(Part::PchSpt),
            _ => None,
        }
    }

    pub fn is_pch(self) -> bool {
        matches!(
            self,
            Part::Pch82577 | Part::Pch82578 | Part::Pch | Part::PchSpt
        )
    }

    /// The first PCH: an 82577 or 82578.
    pub fn is_pch1(self) -> bool {
        matches!(self, Part::Pch82577 | Part::Pch82578)
    }

    /// An ICH8, ICH9 or ICH10 MAC: brought up by [`ich`].
    pub fn is_ich(self) -> bool {
        matches!(self, Part::Ich8 | Part::Ich9)
    }

    /// An 82571, 82572 or 82573: brought up by [`legacy`].
    pub fn is_legacy(self) -> bool {
        matches!(self, Part::E82571 | Part::E82573)
    }

    /// How much of the window bringing it up needs.
    pub fn regs_span(self) -> usize {
        if self.is_pch() || self.is_ich() || self == Part::Es2 {
            pch::REGS_SPAN
        } else {
            REGS_SPAN
        }
    }
}

// Registers, by byte offset (82574 datasheet §10.2).
const CTRL: usize = 0x0000;
const STATUS: usize = 0x0008;
const EERD: usize = 0x0014;
const CTRL_EXT: usize = 0x0018;
const ICR: usize = 0x00c0;
const ITR: usize = 0x00c4;
const IMS: usize = 0x00d0;
const IMC: usize = 0x00d8;
const IAM: usize = 0x00e0;
const RCTL: usize = 0x0100;
const TCTL: usize = 0x0400;
const TIPG: usize = 0x0410;
const RDBAL: usize = 0x2800;
const RDBAH: usize = 0x2804;
const RDLEN: usize = 0x2808;
const RDH: usize = 0x2810;
const RDT: usize = 0x2818;
const RDTR: usize = 0x2820;
const RADV: usize = 0x282c;
const TDBAL: usize = 0x3800;
const TDBAH: usize = 0x3804;
const TDLEN: usize = 0x3808;
const TDH: usize = 0x3810;
const TDT: usize = 0x3818;
const TIDV: usize = 0x3820;
const TXDCTL: usize = 0x3828;
const TADV: usize = 0x382c;
const TARC0: usize = 0x3840;
const RXCSUM: usize = 0x5000;
const RFCTL: usize = 0x5008;
const MTA: usize = 0x5200;
const RAL0: usize = 0x5400;
const RAH0: usize = 0x5404;
const VFTA: usize = 0x5600;
const MRQC: usize = 0x5818;
/// The last register this driver touches, and so how much of the window
/// it needs.
pub const REGS_SPAN: usize = MRQC + 4;

const CTRL_SLU: u32 = 1 << 6;
const CTRL_ASDE: u32 = 1 << 5;
const CTRL_FRCSPD: u32 = 1 << 11;
const CTRL_FRCDPX: u32 = 1 << 12;
const CTRL_RST: u32 = 1 << 26;
const STATUS_LU: u32 = 1 << 1;
const CTRL_EXT_IAME: u32 = 1 << 27;
const CTRL_EXT_RO_DIS: u32 = 1 << 17;
const CTRL_EXT_DRV_LOAD: u32 = 1 << 28;
const EERD_START: u32 = 1 << 0;
const EERD_DONE: u32 = 1 << 1;
/// An 82540's and 82545's `EERD`: done in bit 4, the word's address from
/// bit 8 (8254x manual §13.4.4).
const EERD_DONE_8254X: u32 = 1 << 4;
const EERD_ADDR_SHIFT_8254X: u32 = 8;
const RAH_AV: u32 = 1 << 31;

/// Interrupt causes (`ICR`, `IMS`, `IMC`).
pub const ICR_TXDW: u32 = 1 << 0;
pub const ICR_LSC: u32 = 1 << 2;
pub const ICR_RXDMT0: u32 = 1 << 4;
pub const ICR_RXO: u32 = 1 << 6;
pub const ICR_RXT0: u32 = 1 << 7;
/// What wakes the card's thread: a frame in, the ring running low or
/// over, the link.
pub const IMS_WAKE: u32 = ICR_RXT0 | ICR_RXO | ICR_RXDMT0 | ICR_LSC;

const RCTL_EN: u32 = 1 << 1;
const RCTL_MPE: u32 = 1 << 4;
const RCTL_BAM: u32 = 1 << 15;
const RCTL_SECRC: u32 = 1 << 26;
const TCTL_EN: u32 = 1 << 1;
const TCTL_PSP: u32 = 1 << 3;
const TCTL_CT: u32 = 15 << 4;
const TCTL_COLD: u32 = 63 << 12;
const TCTL_RTLC: u32 = 1 << 24;
/// The kernel driver's burst thresholds (`TXDCTL`).
const TXDCTL_BURST: u32 = (1 << 22) | (1 << 8) | 1;
/// `TXDCTL` on a discrete part: write back every descriptor, and the
/// burst thresholds.
const TXDCTL_VALUE: u32 = 0x0101_0000 | TXDCTL_BURST;
const RFCTL_EXTEN: u32 = 1 << 15;
const RFCTL_NFSW_DIS: u32 = 1 << 6;
const RFCTL_NFSR_DIS: u32 = 1 << 7;

/// Interrupt moderation (`ITR`, in 256 ns): at most one interrupt per
/// 50 us, the kernel driver's balanced setting.
pub const ITR_BALANCED: u32 = 195;

const RXD_STAT_DD: u8 = 1 << 0;
const RXD_STAT_EOP: u8 = 1 << 1;
const TXD_STAT_DD: u8 = 1 << 0;
const TXD_CMD_EOP: u8 = 1 << 0;
const TXD_CMD_IFCS: u8 = 1 << 1;
const TXD_CMD_RS: u8 = 1 << 3;

/// Descriptors in each ring: more than the slots that can be on it, so a
/// ring is never full. A ring's length is a multiple of 128 bytes.
pub const RX_RING: usize = 128;
pub const TX_RING: usize = 64;
const DESC: usize = 16;
const _: () = assert!(RX_RING > RX_BUFS && TX_RING > TX_BUFS);
const _: () = assert!((RX_RING * DESC).is_multiple_of(128) && (TX_RING * DESC).is_multiple_of(128));

// The first page of the DMA memory: the two rings, then the slot each
// descriptor was given. The window of slots follows, page-aligned.
const RX_RING_AT: usize = 0;
const TX_RING_AT: usize = RX_RING_AT + RX_RING * DESC;
const RX_SLOTS_AT: usize = TX_RING_AT + TX_RING * DESC;
const TX_SLOTS_AT: usize = RX_SLOTS_AT + RX_RING * 2;
const _: () = assert!(TX_SLOTS_AT + TX_RING * 2 <= PAGE);
/// Where the window starts in the DMA memory.
pub const WIN_AT: usize = PAGE;
pub const WIN_SIZE: usize = (RX_BUFS + TX_BUFS) * BUF_SIZE;
pub const DMA_SIZE: usize = WIN_AT + WIN_SIZE;
const _: () = assert!(WIN_SIZE.is_multiple_of(PAGE));

/// The card's registers, mapped.
#[derive(Clone, Copy)]
pub struct Regs(*mut u8);

// SAFETY: registers, read and written one volatile access at a time; which
// thread writes which is the sides' business (see the module's comment).
unsafe impl Send for Regs {}
unsafe impl Sync for Regs {}

impl Regs {
    /// # Safety
    /// `base` is the card's register window, [`REGS_SPAN`] bytes at least,
    /// mapped for as long as anything made from this lives.
    pub unsafe fn new(base: *mut u8) -> Regs {
        Regs(base)
    }

    pub fn read(&self, reg: usize) -> u32 {
        // SAFETY: inside the window (`new`), and aligned: every register
        // offset is a multiple of four.
        unsafe { ptr::read_volatile(self.0.add(reg).cast::<u32>()) }
    }

    pub fn write(&self, reg: usize, value: u32) {
        // SAFETY: as in `read`.
        unsafe { ptr::write_volatile(self.0.add(reg).cast::<u32>(), value) }
    }

    /// Mask every interrupt cause but `causes`, which are unmasked.
    pub fn ask(&self, causes: u32) {
        self.write(IMC, !causes);
        self.write(IMS, causes);
    }

    /// Read (and so clear) what the card raised.
    pub fn causes(&self) -> u32 {
        self.read(ICR)
    }

    /// Whether the link is up.
    pub fn link_up(&self) -> bool {
        self.read(STATUS) & STATUS_LU != 0
    }

    /// Moderate the card's interrupts: at most one per `itr` x 256 ns.
    pub fn moderate(&self, itr: u32) {
        self.write(ITR, itr);
    }
}

impl pch::Hw for Regs {
    fn rd(&self, reg: usize) -> u32 {
        self.read(reg)
    }

    fn wr(&self, reg: usize, value: u32) {
        self.write(reg, value)
    }

    /// A wait under a millisecond is spun, as the kernel's driver does: the
    /// PHY's handshakes are polled every few microseconds, and a sleep is a
    /// tick at least.
    fn delay_us(&self, us: u64) {
        if us >= 1000 {
            pause_us(us);
            return;
        }
        let end = crate::now_ns() + us * 1000;
        while crate::now_ns() < end {
            core::hint::spin_loop();
        }
    }
}

/// The DMA memory as both sides see it.
#[derive(Clone, Copy)]
struct Mem {
    ptr: *mut u8,
    daddr: u64,
}

impl Mem {
    /// Byte `at` of the first page.
    fn byte(&self, at: usize) -> *mut u8 {
        // SAFETY: every caller's `at` is inside the first page, and the
        // memory is DMA_SIZE bytes (`Giver::new`).
        unsafe { self.ptr.add(at) }
    }

    fn rx_desc(&self, i: usize) -> *mut u8 {
        self.byte(RX_RING_AT + i * DESC)
    }

    fn tx_desc(&self, i: usize) -> *mut u8 {
        self.byte(TX_RING_AT + i * DESC)
    }

    fn rx_slot(&self, i: usize) -> *mut u16 {
        self.byte(RX_SLOTS_AT + i * 2).cast()
    }

    fn tx_slot(&self, i: usize) -> *mut u16 {
        self.byte(TX_SLOTS_AT + i * 2).cast()
    }

    /// Where the card sees receive slot `slot`.
    fn rx_daddr(&self, slot: u16) -> u64 {
        self.daddr + (WIN_AT + slot as usize * BUF_SIZE) as u64
    }

    /// Where the card sees the frame in transmit slot `slot`.
    fn tx_daddr(&self, slot: u16) -> u64 {
        self.daddr + (WIN_AT + (RX_BUFS + slot as usize) * BUF_SIZE + TX_HEADROOM) as u64
    }
}

// The fields of a legacy descriptor, by byte (datasheet §7.1.4.1, §7.2.10.1).
const D_ADDR: usize = 0;
const D_LEN: usize = 8;
const RXD_STATUS: usize = 12;
const RXD_ERRORS: usize = 13;
const TXD_CMD: usize = 11;
const TXD_STATUS: usize = 12;

/// # Safety
/// `d` is a descriptor of one of the rings (16 bytes, 16-aligned).
unsafe fn put_u64(d: *mut u8, at: usize, v: u64) {
    unsafe { ptr::write_volatile(d.add(at).cast::<u64>(), v) }
}
unsafe fn put_u16(d: *mut u8, at: usize, v: u16) {
    unsafe { ptr::write_volatile(d.add(at).cast::<u16>(), v) }
}
unsafe fn put_u8(d: *mut u8, at: usize, v: u8) {
    unsafe { ptr::write_volatile(d.add(at), v) }
}
unsafe fn get_u16(d: *mut u8, at: usize) -> u16 {
    unsafe { ptr::read_volatile(d.add(at).cast::<u16>()) }
}
unsafe fn get_u8(d: *mut u8, at: usize) -> u8 {
    unsafe { ptr::read_volatile(d.add(at)) }
}

/// What a message from the stack asks, checked: nothing reaches the card
/// that is not one of its slots and a frame that fits it.
fn ask(m: &Msg) -> Option<Result<u16, (u16, u16)>> {
    match m.op {
        OP_RX if (m.slot as usize) < RX_BUFS => Some(Ok(m.slot as u16)),
        OP_TX
            if (m.slot as usize) < TX_BUFS
                && m.len as usize <= FRAME_MAX
                && m.len > 0
                && m.off as usize == TX_HEADROOM =>
        {
            Some(Err((m.slot as u16, m.len as u16)))
        }
        _ => None,
    }
}

/// Frames on the card past which the giver asks for the end of a send
/// itself ([`ICR_TXDW`]), whatever the card's thread asked before it
/// slept: half the transmit slots. Below it a frame's slot comes back with
/// the next frame in, as it always has; at it, the stack may be about to
/// run out, and a card that only sends (nothing coming in to wake its
/// thread) would otherwise keep every slot until something arrived.
pub const TX_ARM: usize = TX_BUFS / 2;

/// How long frames may sit on the card, with the link up, before the card
/// is taken to have hung (Linux's transmit watchdog gives a queue 5 s).
pub const TX_HANG_NS: u64 = 5_000_000_000;

/// How often the card's thread looks at the transmit ring while frames
/// are on it, if no interrupt woke it before ([`Taker::tx_hung`]).
pub const TX_LOOK_NS: u64 = 1_000_000_000;

/// The transmit ring as both sides need to know it.
struct TxShared {
    /// The tail as the card was last told it, for the taker to know what
    /// is on the card.
    told: AtomicUsize,
    /// The taker's next descriptor, as of its last look: the giver's idea
    /// of how many frames are on the card.
    taken: AtomicUsize,
    /// Whether [`ICR_TXDW`] is unmasked.
    armed: AtomicBool,
}

/// The side that gives the card what the stack has for it: receive slots
/// back and frames to send. It writes the descriptors at the tails, and
/// the tails.
pub struct Giver {
    regs: Regs,
    mem: Mem,
    rx_tail: usize,
    tx_tail: usize,
    tx: Arc<TxShared>,
}

// SAFETY: its ends of the rings are its own, whichever thread has it.
unsafe impl Send for Giver {}

impl Giver {
    /// Give the card what `msgs` ask: receive slots read, frames to send.
    /// Both tails are written once, at the end. The message that means
    /// nothing, if there is one, ends it, with what came before it given.
    pub fn give(&mut self, msgs: &[Msg]) -> Result<(), Msg> {
        let (rx_tail, tx_tail) = (self.rx_tail, self.tx_tail);
        let mut bad = None;
        for m in msgs {
            match ask(m) {
                Some(Ok(slot)) => {
                    let i = self.rx_tail;
                    let d = self.mem.rx_desc(i);
                    // SAFETY: descriptor `i` and its table entry are this
                    // side's: the card has not been given it, and the taker
                    // is done with it (it is past the taker's end, and no
                    // more slots than the ring has are ever out).
                    unsafe {
                        self.mem.rx_slot(i).write_volatile(slot);
                        put_u64(d, D_ADDR, self.mem.rx_daddr(slot));
                        put_u16(d, D_LEN, 0);
                        put_u8(d, RXD_ERRORS, 0);
                        put_u8(d, RXD_STATUS, 0);
                    }
                    self.rx_tail = (i + 1) % RX_RING;
                }
                Some(Err((slot, len))) => {
                    let i = self.tx_tail;
                    let d = self.mem.tx_desc(i);
                    // SAFETY: as above, for the transmit ring.
                    unsafe {
                        self.mem.tx_slot(i).write_volatile(slot);
                        put_u64(d, D_ADDR, self.mem.tx_daddr(slot));
                        put_u16(d, D_LEN, len);
                        put_u8(d, TXD_STATUS, 0);
                        put_u8(d, TXD_CMD, TXD_CMD_EOP | TXD_CMD_IFCS | TXD_CMD_RS);
                    }
                    self.tx_tail = (i + 1) % TX_RING;
                }
                None => {
                    bad = Some(*m);
                    break;
                }
            }
        }
        // The descriptors before the tail that names them.
        core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
        if self.rx_tail != rx_tail {
            self.regs.write(RDT, self.rx_tail as u32);
        }
        if self.tx_tail != tx_tail {
            self.regs.write(TDT, self.tx_tail as u32);
            // Before `armed` is looked at: see `Taker::arm`.
            self.tx.told.store(self.tx_tail, Ordering::SeqCst);
            let taken = self.tx.taken.load(Ordering::SeqCst);
            let on_card = (self.tx_tail + TX_RING - taken) % TX_RING;
            if on_card >= TX_ARM && !self.tx.armed.swap(true, Ordering::SeqCst) {
                self.regs.write(IMS, ICR_TXDW);
            }
        }
        bad.map_or(Ok(()), Err)
    }
}

/// The side that takes what the card has done: frames received, transmit
/// slots done with. The card's thread.
pub struct Taker {
    regs: Regs,
    part: Part,
    mem: Mem,
    rx_next: usize,
    tx_next: usize,
    tx: Arc<TxShared>,
    /// The first transmit descriptor still on the card, and when it was
    /// first seen there with the link up ([`Taker::tx_hung`]).
    watch: Option<(usize, u64)>,
}

// SAFETY: its ends of the rings are its own, whichever thread has it.
unsafe impl Send for Taker {}

impl Taker {
    /// What the card has done since the last look, as the messages that
    /// tell the stack: how many. At most a ring's worth of slots, which is
    /// all there can be. A frame the card could not take whole -- in
    /// pieces, or with errors -- comes as an empty one, which the stack
    /// gives back like any other.
    pub fn collect(&mut self, out: &mut [Msg]) -> usize {
        assert!(out.len() >= RX_BUFS + TX_BUFS);
        let mut n = 0;
        loop {
            let i = self.rx_next;
            let d = self.mem.rx_desc(i);
            // SAFETY: descriptor `i` is the card's until it says done, and
            // then this side's until it is given again.
            let status = unsafe { get_u8(d, RXD_STATUS) };
            if status & RXD_STAT_DD == 0 {
                break;
            }
            core::sync::atomic::fence(core::sync::atomic::Ordering::Acquire);
            // SAFETY: as above; the table entry was written before the
            // descriptor was given.
            let (len, errors, slot) = unsafe {
                (
                    get_u16(d, D_LEN),
                    get_u8(d, RXD_ERRORS),
                    self.mem.rx_slot(i).read_volatile(),
                )
            };
            // Not seen done again on the next lap, before it is given.
            // SAFETY: as above.
            unsafe { put_u8(d, RXD_STATUS, 0) };
            self.rx_next = (i + 1) % RX_RING;
            let whole = status & RXD_STAT_EOP != 0 && errors == 0;
            out[n] = Msg {
                op: OP_RX,
                slot: slot as u32,
                // A frame not to pass on goes to the stack empty, which
                // gives the slot back like any other.
                len: if whole && len as usize <= BUF_SIZE {
                    len as u32
                } else {
                    0
                },
                off: 0,
            };
            n += 1;
        }
        let told = self.tx.told.load(Ordering::Acquire);
        while self.tx_next != told {
            let i = self.tx_next;
            let d = self.mem.tx_desc(i);
            // SAFETY: as for the receive ring.
            let status = unsafe { get_u8(d, TXD_STATUS) };
            if status & TXD_STAT_DD == 0 {
                break;
            }
            core::sync::atomic::fence(core::sync::atomic::Ordering::Acquire);
            // SAFETY: as above.
            let slot = unsafe {
                put_u8(d, TXD_STATUS, 0);
                self.mem.tx_slot(i).read_volatile()
            };
            self.tx_next = (i + 1) % TX_RING;
            out[n] = Msg {
                op: OP_TX,
                slot: slot as u32,
                len: 0,
                off: 0,
            };
            n += 1;
        }
        self.tx.taken.store(self.tx_next, Ordering::SeqCst);
        n
    }

    /// Whether frames are on the card: given, and not seen sent.
    pub fn sending(&self) -> bool {
        self.tx_next != self.tx.told.load(Ordering::SeqCst)
    }

    /// Before the card's thread sleeps: ask for the end of a send as well
    /// ([`ICR_TXDW`]) when frames are still on the card, so that their
    /// slots come back to a stack that may be out of them, and for only
    /// what [`IMS_WAKE`] says otherwise. Whether frames are on the card.
    ///
    /// The giver may put frames on the card while this thread sleeps, and
    /// asks for the end of a send itself when they are many ([`TX_ARM`]):
    /// so the bit is only ever cleared here, and looked at again after,
    /// lest a giver that saw it set and did not ask gets nothing.
    pub fn arm(&self) -> bool {
        if self.sending() {
            if !self.tx.armed.swap(true, Ordering::SeqCst) {
                self.regs.write(IMS, ICR_TXDW);
            }
            return true;
        }
        if !self.tx.armed.swap(false, Ordering::SeqCst) {
            return false;
        }
        self.regs.write(IMC, ICR_TXDW);
        if !self.sending() {
            return false;
        }
        // A giver came between the two: the mask written above may have
        // undone what it asked, so asked again.
        self.tx.armed.store(true, Ordering::SeqCst);
        self.regs.write(IMS, ICR_TXDW);
        true
    }

    /// Whether the card has hung: frames on it that it has not sent for
    /// [`TX_HANG_NS`] (from when this first saw them there), with the link
    /// up. A card with its link down keeps its frames until it is back,
    /// and that is no hang. `now_ns` is the time of the call.
    pub fn tx_hung(&mut self, now_ns: u64) -> bool {
        if !self.sending() || !self.regs.link_up() {
            self.watch = None;
            return false;
        }
        match self.watch {
            Some((at, since)) if at == self.tx_next => now_ns.saturating_sub(since) >= TX_HANG_NS,
            _ => {
                self.watch = Some((self.tx_next, now_ns));
                false
            }
        }
    }

    pub fn regs(&self) -> Regs {
        self.regs
    }

    /// What the card raised, read when its thread woke: on a link change,
    /// a line in the log, and on a PCH part what Linux does each time its
    /// link comes up ([`pch::on_link_up`]). Done on the card's thread,
    /// which is the only one that talks to the PHY once the card is up.
    pub fn saw(&self, causes: u32) {
        if causes & ICR_LSC == 0 {
            return;
        }
        let status = self.regs.read(STATUS);
        if status & STATUS_LU == 0 {
            pch::pch1_link_changed(&self.regs, self.part, None);
            println!("e1000e: link down");
            return;
        }
        pch::pch1_link_changed(&self.regs, self.part, Some(pch::speed_of(status)));
        if self.part.is_ich() {
            let link = ich::on_link_up(&self.regs, status);
            println!(
                "e1000e: link up, {} Mb/s {} duplex, flow control {:?}",
                link.speed,
                if link.full_duplex { "full" } else { "half" },
                link.pause
            );
            return;
        }
        if self.part == Part::Es2 {
            let speed = pch::speed_of(status);
            let full = status & 1 != 0;
            let set = es2::on_link_up(&self.regs, speed, full);
            println!(
                "e1000e: link up, {} Mb/s {} duplex{}",
                speed,
                if full { "full" } else { "half" },
                if set {
                    ""
                } else {
                    " (the Kumeran set-up for it failed)"
                }
            );
            return;
        }
        if !self.part.is_pch() {
            let speed = pch::speed_of(status);
            legacy::on_link_up(&self.regs, self.part, speed);
            println!(
                "e1000e: link up, {} Mb/s {} duplex",
                speed,
                if status & 1 != 0 { "full" } else { "half" }
            );
            return;
        }
        let link = pch::on_link_up(&self.regs, self.part, status);
        println!(
            "e1000e: link up, {} Mb/s {} duplex, flow control {}",
            link.speed,
            if link.full_duplex { "full" } else { "half" },
            match link.pause {
                Some(p) => format!("{p:?}"),
                None => "unchanged (the PHY did not answer)".into(),
            }
        );
        if let Some(phy) = link.phy_says {
            println!("e1000e: but the PHY says {phy:?}: the MAC and the PHY disagree");
        }
    }
}

/// A card the stack drives: claimed, brought up, every receive slot given.
pub struct Driven {
    pub regs: Regs,
    pub giver: Giver,
    pub taker: Taker,
    /// The card's interrupt to sleep on, or `None` where there is none and
    /// the card has to be looked at.
    pub interrupt: Option<Handle>,
    pub mac: [u8; 6],
    /// The DMA memory: the rings' page, then the window ([`WIN_AT`]).
    pub dma: Dma,
}

/// Claim e1000e `index` and bring it up. The driver before this one may
/// have died a moment ago, and the kernel is resetting the card: three
/// seconds of patience.
pub fn drive(index: usize) -> Result<Driven, crate::net::NoCard> {
    use crate::net::NoCard;
    let other = |e: String| NoCard::Other(e);
    let claim = match claim::claim(claim::KIND_E1000E, index, 300) {
        Ok(claim) => claim,
        Err(Status::NO_GATEWAY) => return Err(NoCard::NoGateway),
        Err(e) => {
            return Err(other(format!(
                "claim (boot with udriver=e1000e@N and an e1000e there): {e}"
            )))
        }
    };
    let Some(part) = Part::of(claim.pci_id) else {
        return Err(other(format!(
            "{:04x}:{:04x} is not an e1000e this driver knows",
            claim.pci_id >> 16,
            claim.pci_id & 0xffff
        )));
    };
    if !claim.pci || (claim.size as usize) < part.regs_span() {
        return Err(other(format!(
            "not an e1000e's registers: {} bytes{}",
            claim.size,
            if claim.pci {
                ""
            } else {
                ", and a virtio transport"
            }
        )));
    }
    let base = claim.map_regs().map_err(other)?;
    let dma = Dma::new(claim.bti, DMA_SIZE, None).map_err(other)?;
    // SAFETY: the claimed card's window, mapped for good and REGS_SPAN
    // bytes long at least (checked above).
    let regs = unsafe { Regs::new(base) };
    // SAFETY: DMA_SIZE bytes the card sees at `daddr`, mapped for good,
    // zeroed, nobody else's.
    println!(
        "e1000e: {:04x}:{:04x}, {part:?}",
        claim.pci_id >> 16,
        claim.pci_id & 0xffff
    );
    let (giver, taker, mac) = unsafe { bring_up(regs, part, dma.ptr, dma.daddr) }.map_err(other)?;
    Ok(Driven {
        regs,
        giver,
        taker,
        interrupt: claim.interrupt,
        mac,
        dma,
    })
}

fn pause_us(us: u64) {
    std::thread::sleep(std::time::Duration::from_micros(us));
}

/// The card's address: what the reset loaded into the first receive
/// address, or else the EEPROM's first three words.
fn mac_of(regs: Regs, part: Part) -> [u8; 6] {
    let (shift, done) = if part == Part::E8254x {
        (EERD_ADDR_SHIFT_8254X, EERD_DONE_8254X)
    } else {
        (2, EERD_DONE)
    };
    let (low, high) = (regs.read(RAL0), regs.read(RAH0));
    let mut mac = [
        low as u8,
        (low >> 8) as u8,
        (low >> 16) as u8,
        (low >> 24) as u8,
        high as u8,
        (high >> 8) as u8,
    ];
    if high & RAH_AV == 0 || mac == [0; 6] {
        for word in 0..3u32 {
            regs.write(EERD, (word << shift) | EERD_START);
            let mut got = 0;
            for _ in 0..1000 {
                got = regs.read(EERD);
                if got & done != 0 {
                    break;
                }
                pause_us(10);
            }
            let w = (got >> 16) as u16;
            mac[word as usize * 2] = w as u8;
            mac[word as usize * 2 + 1] = (w >> 8) as u8;
        }
    }
    mac
}

/// Reset a discrete part (82574, 82583, and the 8254x): interrupts masked,
/// receive and transmit off, a MAC reset, and the link asked for.
fn reset_discrete(regs: Regs, part: Part) -> Result<(), String> {
    regs.write(IMC, u32::MAX);
    regs.write(RCTL, 0);
    regs.write(TCTL, TCTL_PSP);
    regs.write(CTRL, regs.read(CTRL) | CTRL_RST);
    let mut reset = false;
    for _ in 0..1000 {
        if regs.read(CTRL) & CTRL_RST == 0 {
            reset = true;
            break;
        }
        pause_us(100);
    }
    if !reset {
        return Err("the card did not come out of its reset".into());
    }
    regs.write(IMC, u32::MAX);
    let _ = regs.read(ICR);

    // Interrupts are not masked by their own delivery: the card's thread
    // reads them (`ICR`) and asks again. An 8254x has neither the
    // auto-mask nor these bits of `CTRL_EXT`.
    if part != Part::E8254x {
        let ext = (regs.read(CTRL_EXT) | CTRL_EXT_RO_DIS | CTRL_EXT_DRV_LOAD) & !CTRL_EXT_IAME;
        regs.write(CTRL_EXT, ext);
        regs.write(IAM, 0);
    }
    let ctrl = (regs.read(CTRL) & !(CTRL_FRCSPD | CTRL_FRCDPX)) | CTRL_SLU | CTRL_ASDE;
    regs.write(CTRL, ctrl);
    Ok(())
}

/// The address of a PCH or ICH part: what the reset loaded into the first receive
/// address, or else the NVM's, or else one made up (locally administered)
/// so that the card works at all, as the kernel's driver does.
fn mac_of_pch(regs: Regs, part: Part) -> [u8; 6] {
    let (low, high) = (regs.read(RAL0), regs.read(RAH0));
    let [a, b, c, d] = low.to_le_bytes();
    let [e, f, _, _] = high.to_le_bytes();
    let valid = |m: &[u8; 6]| *m != [0; 6] && *m != [0xff; 6] && m[0] & 1 == 0;
    let mac = [a, b, c, d, e, f];
    if valid(&mac) {
        return mac;
    }
    if let Some(mac) = pch::mac_from_flash(&regs, part).filter(valid) {
        return mac;
    }
    println!("e1000e: no address in the card or its NVM; using a made-up one");
    [0x02, 0x0e, 0x10, 0xde, 0xad, 0x01]
}

/// Reset the card and bring it up: receive and transmit rings in the
/// memory at `dma` (the card sees it at `daddr`), every receive slot given,
/// receive on, the interrupts of [`IMS_WAKE`] asked for. The two sides and
/// the card's address.
///
/// # Safety
/// `regs` is the card's, [`Part::regs_span`] bytes of it at least; `dma` is
/// [`DMA_SIZE`] zeroed bytes the card sees at `daddr`, mapped for as long
/// as the sides live, and nobody else's.
pub unsafe fn bring_up(
    regs: Regs,
    part: Part,
    dma: *mut u8,
    daddr: u64,
) -> Result<(Giver, Taker, [u8; 6]), String> {
    let mac = if part.is_pch() {
        let report = pch::reset(&regs, part)?;
        println!("e1000e: {report:?}");
        let mac = mac_of_pch(regs, part);
        regs.write(pch::VET, 0);
        regs.write(pch::WUC, 0);
        regs.write(pch::WUFC, 0);
        mac
    } else if part.is_ich() {
        let report = ich::reset(&regs, part)?;
        println!("e1000e: {report:?}");
        // No EERD on an ICH: that offset is another register there.
        mac_of_pch(regs, part)
    } else if part == Part::Es2 {
        let report = es2::reset(&regs)?;
        println!("e1000e: {report:?}");
        mac_of(regs, part)
    } else if part.is_legacy() {
        let report = legacy::reset(&regs, part)?;
        println!("e1000e: {report:?}");
        mac_of(regs, part)
    } else {
        reset_discrete(regs, part)?;
        mac_of(regs, part)
    };
    for i in 0..128 {
        regs.write(MTA + 4 * i, 0);
        regs.write(VFTA + 4 * i, 0);
    }
    regs.write(RAL0, u32::from_le_bytes([mac[0], mac[1], mac[2], mac[3]]));
    regs.write(RAH0, u16::from_le_bytes([mac[4], mac[5]]) as u32 | RAH_AV);

    let mem = Mem { ptr: dma, daddr };
    // Transmit (datasheet §4.6.10).
    let tx_ring = daddr + TX_RING_AT as u64;
    regs.write(TDBAL, tx_ring as u32);
    regs.write(TDBAH, (tx_ring >> 32) as u32);
    regs.write(TDLEN, (TX_RING * DESC) as u32);
    regs.write(TDH, 0);
    regs.write(TDT, 0);
    regs.write(TIDV, 0);
    regs.write(TADV, 0);
    regs.write(TIPG, 8 | (8 << 10) | (6 << 20));
    if part == Part::PchSpt {
        // The queue has to be enabled by hand, and seen to be (Linux
        // `e1000_configure_tx`); queue 1 the same, and IOSF compliance.
        regs.write(pch::TXDCTL, TXDCTL_BURST | pch::TXDCTL_QUEUE_ENABLE);
        if !latched(regs, pch::TXDCTL, pch::TXDCTL_QUEUE_ENABLE) {
            println!("e1000e: the transmit queue did not come on in 10 ms");
        }
        regs.write(pch::TXDCTL1, regs.read(pch::TXDCTL));
        regs.write(pch::IOSFPC, regs.read(pch::IOSFPC) | pch::IOSFPC_COMPLIANCE);
    } else if part != Part::E8254x {
        // An 8254x keeps its reset value, as Linux's `e1000` leaves it.
        regs.write(TXDCTL, TXDCTL_VALUE);
    }
    if part != Part::E8254x {
        regs.write(TARC0, regs.read(TARC0) | 1);
    }
    if part == Part::Es2 {
        // An erratum (Linux `FLAG_TARC_SET_BIT_ZERO`): bit 0 of both.
        regs.write(es2::TARC1, regs.read(es2::TARC1) | 1);
    }
    if part == Part::E82571 {
        // Cleared again when the link comes up below gigabit.
        regs.write(TARC0, regs.read(TARC0) | legacy::TARC0_SPEED_MODE);
    }
    regs.write(TCTL, TCTL_EN | TCTL_PSP | TCTL_RTLC | TCTL_CT | TCTL_COLD);

    // Receive (datasheet §4.6.7): legacy descriptors, 2 KiB buffers, the
    // CRC stripped, broadcast and every multicast (IPv6's neighbours and
    // groups) taken.
    regs.write(RDTR, 0);
    regs.write(RADV, 0);
    regs.moderate(ITR_BALANCED);
    let rx_ring = daddr + RX_RING_AT as u64;
    regs.write(RDBAL, rx_ring as u32);
    regs.write(RDBAH, (rx_ring >> 32) as u32);
    regs.write(RDLEN, (RX_RING * DESC) as u32);
    regs.write(RDH, 0);
    regs.write(RDT, 0);
    if part != Part::E8254x {
        let rfctl = (regs.read(RFCTL) & !RFCTL_EXTEN) | RFCTL_NFSW_DIS | RFCTL_NFSR_DIS;
        regs.write(RFCTL, rfctl);
        regs.write(MRQC, 0);
    }
    if part.is_pch() {
        regs.write(pch::SRRCTL, pch::SRRCTL_VALUE);
    }
    if part == Part::PchSpt {
        // Before receive is turned on (the kernel's driver; Linux's burst
        // thresholds left out, as it leaves them: on I219 they gave
        // write-backs that looked corrupt).
        regs.write(
            pch::RXDCTL,
            regs.read(pch::RXDCTL) | pch::RXDCTL_QUEUE_ENABLE,
        );
        if !latched(regs, pch::RXDCTL, pch::RXDCTL_QUEUE_ENABLE) {
            println!("e1000e: the receive queue did not come on in 10 ms");
        }
    }
    regs.write(RXCSUM, 0);

    let (mut giver, taker) = sides(regs, part, mem);
    let all: Vec<Msg> = (0..RX_BUFS as u32)
        .map(|slot| Msg {
            op: OP_RX,
            slot,
            len: 0,
            off: 0,
        })
        .collect();
    giver.give(&all).expect("every receive slot is one");
    regs.write(RCTL, RCTL_EN | RCTL_BAM | RCTL_MPE | RCTL_SECRC);
    // The end of a send is asked for by the sides (`Taker::arm`).
    regs.ask(IMS_WAKE);
    Ok((giver, taker, mac))
}

/// Whether `bit` of `reg` reads back set within 10 ms.
fn latched(regs: Regs, reg: usize, bit: u32) -> bool {
    for _ in 0..100 {
        pch::Hw::delay_us(&regs, 100);
        if regs.read(reg) & bit != 0 {
            return true;
        }
    }
    false
}

/// The two sides of a card whose rings are new.
fn sides(regs: Regs, part: Part, mem: Mem) -> (Giver, Taker) {
    let tx = Arc::new(TxShared {
        told: AtomicUsize::new(0),
        taken: AtomicUsize::new(0),
        armed: AtomicBool::new(false),
    });
    (
        Giver {
            regs,
            mem,
            rx_tail: 0,
            tx_tail: 0,
            tx: tx.clone(),
        },
        Taker {
            regs,
            part,
            mem,
            rx_next: 0,
            tx_next: 0,
            tx,
            watch: None,
        },
    )
}

/// Sleep until the card's interrupt, and read what it raised; with
/// `timeout_ns`, no longer than that, and then nothing was raised (0).
pub fn wait(interrupt: Handle, regs: Regs, timeout_ns: Option<u64>) -> Result<u32, Status> {
    let woke = match timeout_ns {
        Some(ns) => claim::interrupt_wait_for(interrupt, ns),
        None => claim::interrupt_wait(interrupt),
    };
    match woke {
        Ok(()) => Ok(regs.causes()),
        Err(Status::TIMED_OUT) => Ok(0),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Plain memory standing in for the card: registers and DMA memory.
    struct Bench {
        regs: Vec<u32>,
        dma: Vec<u64>,
    }

    impl Bench {
        fn new() -> Bench {
            Bench {
                regs: vec![0; REGS_SPAN / 4],
                dma: vec![0; DMA_SIZE / 8],
            }
        }

        fn regs(&mut self) -> Regs {
            unsafe { Regs::new(self.regs.as_mut_ptr().cast()) }
        }

        fn sides(&mut self) -> (Giver, Taker) {
            let mem = Mem {
                ptr: self.dma.as_mut_ptr().cast(),
                daddr: 0x10_0000,
            };
            sides(self.regs(), Part::Discrete, mem)
        }

        fn desc(&mut self, at: usize) -> *mut u8 {
            unsafe { self.dma.as_mut_ptr().cast::<u8>().add(at) }
        }

        /// Play the card: descriptor `i` of the receive ring got a frame.
        fn receive(&mut self, i: usize, len: u16, status: u8, errors: u8) {
            let d = self.desc(RX_RING_AT + i * DESC);
            unsafe {
                put_u16(d, D_LEN, len);
                put_u8(d, RXD_ERRORS, errors);
                put_u8(d, RXD_STATUS, status);
            }
        }

        fn sent(&mut self, i: usize) {
            let d = self.desc(TX_RING_AT + i * DESC);
            unsafe { put_u8(d, TXD_STATUS, TXD_STAT_DD) };
        }

        fn rx_addr(&mut self, i: usize) -> u64 {
            unsafe { ptr::read(self.desc(RX_RING_AT + i * DESC).cast::<u64>()) }
        }

        fn tx(&mut self, i: usize) -> (u64, u16, u8) {
            let d = self.desc(TX_RING_AT + i * DESC);
            unsafe {
                (
                    ptr::read(d.cast::<u64>()),
                    get_u16(d, D_LEN),
                    get_u8(d, TXD_CMD),
                )
            }
        }

        fn reg(&self, reg: usize) -> u32 {
            self.regs[reg / 4]
        }
    }

    fn rx(slot: u32) -> Msg {
        Msg {
            op: OP_RX,
            slot,
            len: 0,
            off: 0,
        }
    }

    fn tx(slot: u32, len: u32) -> Msg {
        Msg {
            op: OP_TX,
            slot,
            len,
            off: TX_HEADROOM as u32,
        }
    }

    #[test]
    fn a_receive_slot_given_back_is_the_next_descriptor_whatever_its_number() {
        let mut bench = Bench::new();
        let (mut giver, mut taker) = bench.sides();
        giver.give(&[rx(5), rx(2)]).unwrap();
        assert_eq!(bench.reg(RDT), 2, "the tail is one past the last given");
        assert_eq!(bench.rx_addr(0), 0x10_0000 + (WIN_AT + 5 * BUF_SIZE) as u64);
        assert_eq!(bench.rx_addr(1), 0x10_0000 + (WIN_AT + 2 * BUF_SIZE) as u64);
        let mut out = [Msg::default(); RX_BUFS + TX_BUFS];
        assert_eq!(taker.collect(&mut out), 0, "nothing received yet");
        bench.receive(0, 60, RXD_STAT_DD | RXD_STAT_EOP, 0);
        assert_eq!(taker.collect(&mut out), 1);
        assert_eq!(
            out[0],
            Msg {
                op: OP_RX,
                slot: 5,
                len: 60,
                off: 0
            }
        );
        // Taken once: the next look does not see it again.
        assert_eq!(taker.collect(&mut out), 0);
        bench.receive(1, 1514, RXD_STAT_DD | RXD_STAT_EOP, 0);
        assert_eq!(taker.collect(&mut out), 1);
        assert_eq!(
            out[0],
            Msg {
                op: OP_RX,
                slot: 2,
                len: 1514,
                off: 0
            }
        );
    }

    #[test]
    fn a_frame_with_errors_or_in_pieces_goes_back_empty() {
        let mut bench = Bench::new();
        let (mut giver, mut taker) = bench.sides();
        giver.give(&[rx(0), rx(1)]).unwrap();
        bench.receive(0, 60, RXD_STAT_DD | RXD_STAT_EOP, 0x01);
        bench.receive(1, 2048, RXD_STAT_DD, 0);
        let mut out = [Msg::default(); RX_BUFS + TX_BUFS];
        assert_eq!(taker.collect(&mut out), 2);
        assert_eq!((out[0].slot, out[0].len), (0, 0));
        assert_eq!((out[1].slot, out[1].len), (1, 0));
    }

    #[test]
    fn the_receive_ring_goes_round_with_every_slot_on_it() {
        let mut bench = Bench::new();
        let (mut giver, mut taker) = bench.sides();
        let all: Vec<Msg> = (0..RX_BUFS as u32).map(rx).collect();
        giver.give(&all).unwrap();
        let mut out = [Msg::default(); RX_BUFS + TX_BUFS];
        // Ten laps of the ring, each frame's slot given back at once.
        for k in 0..RX_RING * 10 {
            bench.receive(k % RX_RING, 100, RXD_STAT_DD | RXD_STAT_EOP, 0);
            assert_eq!(taker.collect(&mut out), 1, "frame {k}");
            assert_eq!(out[0].slot as usize, k % RX_BUFS);
            giver.give(&out[..1]).unwrap();
            assert_eq!(bench.reg(RDT) as usize, (RX_BUFS + k + 1) % RX_RING);
        }
    }

    #[test]
    fn a_frame_to_send_names_its_slot_past_the_headroom_and_comes_back_once_sent() {
        let mut bench = Bench::new();
        let (mut giver, mut taker) = bench.sides();
        assert!(!taker.arm(), "nothing on the card");
        giver.give(&[tx(3, 42), tx(0, 1514)]).unwrap();
        assert_eq!(bench.reg(TDT), 2);
        let (addr, len, cmd) = bench.tx(0);
        assert_eq!(
            addr,
            0x10_0000 + (WIN_AT + (RX_BUFS + 3) * BUF_SIZE + TX_HEADROOM) as u64
        );
        assert_eq!((len, cmd), (42, TXD_CMD_EOP | TXD_CMD_IFCS | TXD_CMD_RS));
        assert!(taker.arm(), "frames on the card");
        assert_eq!(bench.reg(IMS), ICR_TXDW, "the end of a send asked for");
        let mut out = [Msg::default(); RX_BUFS + TX_BUFS];
        assert_eq!(taker.collect(&mut out), 0);
        bench.sent(0);
        assert_eq!(taker.collect(&mut out), 1);
        assert_eq!(
            out[0],
            Msg {
                op: OP_TX,
                slot: 3,
                len: 0,
                off: 0
            }
        );
        bench.sent(1);
        assert_eq!(taker.collect(&mut out), 1);
        assert_eq!(out[0].slot, 0);
        assert!(!taker.arm(), "nothing left on the card");
        assert_eq!(bench.reg(IMC), ICR_TXDW, "and no longer asked for");
        assert_eq!(taker.collect(&mut out), 0);
    }

    #[test]
    fn many_frames_on_a_card_whose_thread_sleeps_ask_for_the_end_of_a_send() {
        let mut bench = Bench::new();
        let (mut giver, mut taker) = bench.sides();
        // The card's thread went to sleep with nothing on the card.
        assert!(!taker.arm());
        let frames: Vec<Msg> = (0..TX_ARM as u32 - 1).map(|s| tx(s, 60)).collect();
        giver.give(&frames).unwrap();
        assert_eq!(
            bench.reg(IMS),
            0,
            "a few frames come back with the next one in"
        );
        giver.give(&[tx(TX_ARM as u32 - 1, 60)]).unwrap();
        assert_eq!(
            bench.reg(IMS),
            ICR_TXDW,
            "half the slots on the card: asked"
        );
        // Asked once: the next frame writes nothing.
        bench.regs[IMS / 4] = 0;
        giver.give(&[tx(TX_ARM as u32, 60)]).unwrap();
        assert_eq!(bench.reg(IMS), 0);
        // The card sent them all: the thread takes them, and stops asking.
        for i in 0..=TX_ARM {
            bench.sent(i);
        }
        let mut out = [Msg::default(); RX_BUFS + TX_BUFS];
        assert_eq!(taker.collect(&mut out), TX_ARM + 1);
        assert!(!taker.arm());
        assert_eq!(bench.reg(IMC), ICR_TXDW);
        // And the giver counts from what was taken: a few more ask nothing.
        bench.regs[IMS / 4] = 0;
        giver.give(&[tx(0, 60), tx(1, 60)]).unwrap();
        assert_eq!(bench.reg(IMS), 0);
    }

    #[test]
    fn frames_the_card_keeps_for_five_seconds_with_the_link_up_are_a_hang() {
        let mut bench = Bench::new();
        let (mut giver, mut taker) = bench.sides();
        const S: u64 = 1_000_000_000;
        bench.regs[STATUS / 4] = STATUS_LU;
        assert!(!taker.tx_hung(0), "nothing on the card");
        giver.give(&[tx(0, 60), tx(1, 60)]).unwrap();
        // Counted from when the card's thread first saw them there.
        assert!(!taker.tx_hung(100 * S));
        assert!(!taker.tx_hung(104 * S));
        assert!(taker.tx_hung(105 * S));
        // One sent is progress: counted again from there.
        bench.sent(0);
        let mut out = [Msg::default(); RX_BUFS + TX_BUFS];
        assert_eq!(taker.collect(&mut out), 1);
        assert!(!taker.tx_hung(106 * S));
        assert!(!taker.tx_hung(110 * S));
        // With the link down the card keeps them, and that is no hang.
        bench.regs[STATUS / 4] = 0;
        assert!(!taker.tx_hung(120 * S));
        bench.regs[STATUS / 4] = STATUS_LU;
        assert!(!taker.tx_hung(121 * S));
        assert!(taker.tx_hung(126 * S));
        bench.sent(1);
        assert_eq!(taker.collect(&mut out), 1);
        assert!(!taker.tx_hung(200 * S), "nothing left on the card");
    }

    #[test]
    fn a_message_that_means_nothing_stops_the_turn_after_what_came_before() {
        let mut bench = Bench::new();
        let (mut giver, _) = bench.sides();
        let bad = [
            Msg {
                op: OP_RX,
                slot: RX_BUFS as u32,
                len: 0,
                off: 0,
            },
            Msg {
                op: OP_TX,
                slot: TX_BUFS as u32,
                len: 60,
                off: TX_HEADROOM as u32,
            },
            tx(0, FRAME_MAX as u32 + 1),
            tx(0, 0),
            Msg {
                op: OP_TX,
                slot: 0,
                len: 60,
                off: 0,
            },
            Msg {
                op: 9,
                slot: 0,
                len: 0,
                off: 0,
            },
        ];
        for m in bad {
            assert_eq!(giver.give(&[rx(1), m, rx(2)]), Err(m), "{m:?}");
        }
        // Each time only the slot before it was given.
        assert_eq!(bench.reg(RDT) as usize, bad.len());
        assert_eq!(bench.reg(TDT), 0);
    }
}
