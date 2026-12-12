//! An AMD PCnet-PCI II / FAST III (79C970A, 79C973; QEMU's `pcnet`,
//! VirtualBox's default card) that the boot left to userspace
//! (`udriver=pcnet@N`), driven by the network stack that runs as a process
//! (`tools/eclipse-netstack`, `card=pcnet`), as it drives an e1000e
//! ([`crate::e1000e`]).
//!
//! The registers are reached through the card's memory BAR (BAR1, 32
//! bytes: the same layout as its I/O BAR) in 16-bit mode (WIO): the
//! address PROM at 0, then RDP, RAP, RESET and BDP at 0x10..0x16. A CSR or
//! BCR is two accesses, the register's number into RAP and its value
//! through RDP or BDP, so every access goes through one lock: the stack's
//! threads give the card frames (`TDMD`) while the card's thread reads
//! what it raised.
//!
//! The rings are software style 2 (32-bit descriptors of 16 bytes) and the
//! card is a 32-bit bus master: the DMA memory is below 4 GiB. It has no
//! register for its rings' tails, so the two sides work as with the e1000e
//! by counting: the giver writes a descriptor and hands it over (`OWN`),
//! the taker takes back the ones the card has handed back, never past what
//! was given. The ring has more descriptors than there are slots, so it is
//! never full, and the card stops at the first one it does not own.
//!
//! The card has no MSI: its interrupt is the legacy line of its slot, held
//! until `CSR0` is answered. The card's thread reads `CSR0` and writes back
//! what it found when it wakes, which lets the line go.

use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use crate::claim::{self, Dma};
use crate::net::{Msg, BUF_SIZE, FRAME_MAX, OP_RX, OP_TX, RX_BUFS, TX_BUFS, TX_HEADROOM};
use crate::zx::{Handle, Status};
use crate::PAGE;

/// AMD's PCI vendor number and the two PCnet functions.
pub const VENDOR_AMD: u16 = 0x1022;
pub const DEVICE_PCNET: u16 = 0x2000;
pub const DEVICE_PCNET_HOME: u16 = 0x2001;

/// Whether `pci_id` (`vendor << 16 | device`) is a PCnet this driver takes.
pub fn takes(pci_id: u32) -> bool {
    pci_id >> 16 == VENDOR_AMD as u32 && matches!(pci_id as u16, DEVICE_PCNET | DEVICE_PCNET_HOME)
}

// The ports, in 16-bit mode, as offsets in the window.
const RDP: usize = 0x10;
const RAP: usize = 0x12;
const RESET: usize = 0x14;
const BDP: usize = 0x16;
/// The window: the PROM and the four ports.
pub const REGS_SPAN: usize = 0x18;

const CSR0: u16 = 0;
const CSR1: u16 = 1;
const CSR2: u16 = 2;
const CSR3: u16 = 3;
const CSR4: u16 = 4;
const CSR15: u16 = 15;
const BCR2: u16 = 2;
const BCR20: u16 = 20;

pub const CSR0_INIT: u16 = 1 << 0;
pub const CSR0_STRT: u16 = 1 << 1;
pub const CSR0_STOP: u16 = 1 << 2;
pub const CSR0_TDMD: u16 = 1 << 3;
pub const CSR0_IENA: u16 = 1 << 6;
pub const CSR0_INTR: u16 = 1 << 7;
pub const CSR0_IDON: u16 = 1 << 8;
pub const CSR0_TINT: u16 = 1 << 9;
pub const CSR0_RINT: u16 = 1 << 10;
pub const CSR0_MERR: u16 = 1 << 11;
pub const CSR0_MISS: u16 = 1 << 12;
pub const CSR0_CERR: u16 = 1 << 13;
pub const CSR0_BABL: u16 = 1 << 14;
/// The bits of `CSR0` that say what happened, cleared by writing them back.
pub const CSR0_CAUSES: u16 =
    CSR0_IDON | CSR0_TINT | CSR0_RINT | CSR0_MERR | CSR0_MISS | CSR0_CERR | CSR0_BABL;

// The masks of `CSR3`, a bit set masking its cause.
const CSR3_BABLM: u16 = 1 << 14;
const CSR3_MISSM: u16 = 1 << 12;
const CSR3_MERRM: u16 = 1 << 11;
const CSR3_RINTM: u16 = 1 << 10;
const CSR3_TINTM: u16 = 1 << 9;
const CSR3_IDONM: u16 = 1 << 8;
const CSR3_MASKS: u16 = CSR3_BABLM | CSR3_MISSM | CSR3_MERRM | CSR3_RINTM | CSR3_TINTM | CSR3_IDONM;
/// What the card's thread is woken for when nothing is on the card: a
/// frame in, a frame missed, a memory error. Everything else masked.
pub const MASK_WAKE: u16 = CSR3_BABLM | CSR3_TINTM | CSR3_IDONM;
/// The same, with the end of a send too.
pub const MASK_WAKE_TX: u16 = CSR3_BABLM | CSR3_IDONM;

/// Linux's `CSR4`: auto-pad on transmit, the timer and jabber masks.
const CSR4_VALUE: u16 = 0x0915;
/// Software style 2: 32-bit structures, PCnet-PCI's own.
const SWSTYLE_PCNET32: u16 = 2;
/// `BCR2` `ASEL`: the chip picks its media.
const BCR2_ASEL: u16 = 1 << 1;

const D_OWN: u16 = 0x8000;
const D_ERR: u16 = 0x4000;
const D_STP: u16 = 0x0200;
const D_ENP: u16 = 0x0100;

/// Descriptors in each ring, a power of two: more than the slots that can
/// be on it, so a ring is never full.
pub const RX_RING: usize = 128;
pub const TX_RING: usize = 64;
const RX_LOG2: u16 = 7;
const TX_LOG2: u16 = 6;
const DESC: usize = 16;
const _: () = assert!(1 << RX_LOG2 == RX_RING && 1 << TX_LOG2 == TX_RING);
const _: () = assert!(RX_RING > RX_BUFS && TX_RING > TX_BUFS);

// The first page of the DMA memory: the two rings, the slot each
// descriptor was given, the init block. The window of slots follows.
const RX_RING_AT: usize = 0;
const TX_RING_AT: usize = RX_RING_AT + RX_RING * DESC;
const RX_SLOTS_AT: usize = TX_RING_AT + TX_RING * DESC;
const TX_SLOTS_AT: usize = RX_SLOTS_AT + RX_RING * 2;
const INIT_AT: usize = TX_SLOTS_AT + TX_RING * 2;
const INIT_LEN: usize = 28;
const _: () = assert!(INIT_AT.is_multiple_of(4) && INIT_AT + INIT_LEN <= PAGE);
/// Where the window starts in the DMA memory.
pub const WIN_AT: usize = PAGE;
pub const WIN_SIZE: usize = (RX_BUFS + TX_BUFS) * BUF_SIZE;
pub const DMA_SIZE: usize = WIN_AT + WIN_SIZE;
const _: () = assert!(WIN_SIZE.is_multiple_of(PAGE));

// The fields of a descriptor, style 2, by byte.
const D_ADDR: usize = 0;
const D_BCNT: usize = 4;
const D_STATUS: usize = 6;
const RXD_MCNT: usize = 8;

/// A descriptor's byte count: two's complement, the top four bits ones.
pub const fn neg_len(len: usize) -> u16 {
    0xf000 | ((len as u16).wrapping_neg() & 0x0fff)
}

/// The length of the frame a receive descriptor holds, the FCS left off,
/// or `None` for one not to pass on: in pieces, with an error, a runt, or
/// longer than the slot.
pub fn rx_len(status: u16, mcnt: u32) -> Option<usize> {
    if status & D_ERR != 0 || status & (D_STP | D_ENP) != D_STP | D_ENP {
        return None;
    }
    let mcnt = (mcnt & 0x0fff) as usize;
    if !(64..=BUF_SIZE).contains(&mcnt) {
        return None;
    }
    Some(mcnt - 4)
}

/// The init block, style 2 (the chip reads it on `INIT`): mode, ring
/// sizes, the station address, the multicast filter (all of it: IPv6's
/// neighbours and groups), the rings.
pub fn init_block(mac: [u8; 6], rx_ring: u32, tx_ring: u32) -> [u8; INIT_LEN] {
    let mut b = [0u8; INIT_LEN];
    b[0..2].copy_from_slice(&0u16.to_le_bytes());
    b[2..4].copy_from_slice(&((RX_LOG2 << 4) | (TX_LOG2 << 12)).to_le_bytes());
    b[4..10].copy_from_slice(&mac);
    b[12..20].fill(0xff);
    b[20..24].copy_from_slice(&rx_ring.to_le_bytes());
    b[24..28].copy_from_slice(&tx_ring.to_le_bytes());
    b
}

/// The card's registers, mapped, and the lock every access takes: a
/// register is the pair of a number in RAP and a value.
#[derive(Clone)]
pub struct Regs {
    base: *mut u8,
    lock: Arc<Mutex<()>>,
}

// SAFETY: registers, read and written under `lock`.
unsafe impl Send for Regs {}
unsafe impl Sync for Regs {}

impl Regs {
    /// # Safety
    /// `base` is the card's register window, [`REGS_SPAN`] bytes at least,
    /// mapped for as long as anything made from this lives.
    pub unsafe fn new(base: *mut u8) -> Regs {
        Regs {
            base,
            lock: Arc::new(Mutex::new(())),
        }
    }

    fn in16(&self, at: usize) -> u16 {
        // SAFETY: inside the window (`new`), and aligned.
        unsafe { ptr::read_volatile(self.base.add(at).cast::<u16>()) }
    }

    fn out16(&self, at: usize, v: u16) {
        // SAFETY: as in `in16`.
        unsafe { ptr::write_volatile(self.base.add(at).cast::<u16>(), v) }
    }

    fn guard(&self) -> std::sync::MutexGuard<'_, ()> {
        self.lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn csr(&self, n: u16) -> u16 {
        let _g = self.guard();
        self.out16(RAP, n);
        self.in16(RDP)
    }

    pub fn set_csr(&self, n: u16, v: u16) {
        let _g = self.guard();
        self.out16(RAP, n);
        self.out16(RDP, v);
    }

    pub fn bcr(&self, n: u16) -> u16 {
        let _g = self.guard();
        self.out16(RAP, n);
        self.in16(BDP)
    }

    pub fn set_bcr(&self, n: u16, v: u16) {
        let _g = self.guard();
        self.out16(RAP, n);
        self.out16(BDP, v);
    }

    /// Reset the chip: a read of its reset port. It comes back stopped,
    /// in 16-bit mode.
    pub fn reset(&self) {
        let _g = self.guard();
        let _ = self.in16(RESET);
    }

    /// Whether RAP keeps what is written to it, as a PCnet's does.
    fn echoes(&self) -> bool {
        let _g = self.guard();
        self.out16(RAP, 88);
        self.in16(RAP) == 88
    }

    /// The station address in the PROM.
    fn prom(&self) -> [u8; 6] {
        let mut mac = [0; 6];
        for i in 0..3 {
            let w = self.in16(i * 2);
            mac[i * 2] = w as u8;
            mac[i * 2 + 1] = (w >> 8) as u8;
        }
        mac
    }

    /// Mask every cause of `CSR3` but those `masks` leaves clear.
    pub fn ask(&self, masks: u16) {
        let csr3 = self.csr(CSR3);
        self.set_csr(CSR3, (csr3 & !CSR3_MASKS) | (masks & CSR3_MASKS));
    }

    /// Unmask the end of a send (`on`) or mask it, the rest of `CSR3` as
    /// it is: one access under the lock, since the giver and the card's
    /// thread both change it.
    fn tint(&self, on: bool) {
        let _g = self.guard();
        self.out16(RAP, CSR3);
        let csr3 = self.in16(RDP);
        self.out16(
            RDP,
            if on {
                csr3 & !CSR3_TINTM
            } else {
                csr3 | CSR3_TINTM
            },
        );
    }

    /// What the card raised, answered (and so the line let go), with
    /// interrupts left on.
    pub fn causes(&self) -> u16 {
        let _g = self.guard();
        self.out16(RAP, CSR0);
        let csr0 = self.in16(RDP);
        // Written back the causes clear; INIT, STRT, STOP and TDMD are set
        // only by a one, and IENA is kept.
        self.out16(RDP, (csr0 & CSR0_CAUSES) | CSR0_IENA);
        csr0
    }

    /// Have the chip look at its transmit ring now.
    fn demand(&self) {
        self.set_csr(CSR0, CSR0_TDMD | CSR0_IENA);
    }
}

/// The DMA memory as both sides see it.
#[derive(Clone, Copy)]
struct Mem {
    ptr: *mut u8,
    daddr: u64,
}

impl Mem {
    fn byte(&self, at: usize) -> *mut u8 {
        // SAFETY: every caller's `at` is inside the first page, and the
        // memory is DMA_SIZE bytes.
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

    fn rx_daddr(&self, slot: u16) -> u32 {
        (self.daddr + (WIN_AT + slot as usize * BUF_SIZE) as u64) as u32
    }

    fn tx_daddr(&self, slot: u16) -> u32 {
        (self.daddr + (WIN_AT + (RX_BUFS + slot as usize) * BUF_SIZE + TX_HEADROOM) as u64) as u32
    }
}

/// # Safety
/// `d` is a descriptor of one of the rings (16 bytes, 16-aligned).
unsafe fn put_u32(d: *mut u8, at: usize, v: u32) {
    unsafe { ptr::write_volatile(d.add(at).cast::<u32>(), v) }
}
unsafe fn put_u16(d: *mut u8, at: usize, v: u16) {
    unsafe { ptr::write_volatile(d.add(at).cast::<u16>(), v) }
}
unsafe fn get_u32(d: *mut u8, at: usize) -> u32 {
    unsafe { ptr::read_volatile(d.add(at).cast::<u32>()) }
}
unsafe fn get_u16(d: *mut u8, at: usize) -> u16 {
    unsafe { ptr::read_volatile(d.add(at).cast::<u16>()) }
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

/// Frames on the card past which the giver unmasks the end of a send
/// itself, whatever the card's thread asked before it slept: half the
/// transmit slots (see `e1000e::TX_ARM`). Below it a frame's slot comes
/// back with the next frame in.
pub const TX_ARM: usize = TX_BUFS / 2;

/// The side that gives the card what the stack has for it: receive slots
/// back and frames to send.
pub struct Giver {
    regs: Regs,
    mem: Mem,
    rx_tail: usize,
    tx_tail: usize,
    /// How far each ring was handed over, for the taker.
    rx_given: Arc<AtomicUsize>,
    tx_given: Arc<AtomicUsize>,
    /// The taker's next transmit descriptor as of its last look, and
    /// whether the end of a send is unmasked ([`Taker::arm`]).
    tx_taken: Arc<AtomicUsize>,
    tint: Arc<AtomicBool>,
}

// SAFETY: its ends of the rings are its own, whichever thread has it.
unsafe impl Send for Giver {}

impl Giver {
    /// Give the card what `msgs` ask: receive slots read, frames to send,
    /// and the chip told to look at its transmit ring once if there were
    /// any. The message that means nothing, if there is one, ends it, with
    /// what came before it given.
    pub fn give(&mut self, msgs: &[Msg]) -> Result<(), Msg> {
        let (rx_tail, tx_tail) = (self.rx_tail, self.tx_tail);
        let mut bad = None;
        for m in msgs {
            match ask(m) {
                Some(Ok(slot)) => {
                    let i = self.rx_tail;
                    let d = self.mem.rx_desc(i);
                    // SAFETY: descriptor `i` and its entry are this side's:
                    // not handed over, and past what the taker took back.
                    unsafe {
                        self.mem.rx_slot(i).write_volatile(slot);
                        put_u32(d, D_ADDR, self.mem.rx_daddr(slot));
                        put_u32(d, RXD_MCNT, 0);
                        put_u16(d, D_BCNT, neg_len(BUF_SIZE));
                        core::sync::atomic::fence(Ordering::Release);
                        put_u16(d, D_STATUS, D_OWN);
                    }
                    self.rx_tail = (i + 1) % RX_RING;
                }
                Some(Err((slot, len))) => {
                    let i = self.tx_tail;
                    let d = self.mem.tx_desc(i);
                    // SAFETY: as above, for the transmit ring.
                    unsafe {
                        self.mem.tx_slot(i).write_volatile(slot);
                        put_u32(d, D_ADDR, self.mem.tx_daddr(slot));
                        put_u32(d, 8, 0);
                        put_u16(d, D_BCNT, neg_len(len as usize));
                        core::sync::atomic::fence(Ordering::Release);
                        put_u16(d, D_STATUS, D_OWN | D_STP | D_ENP);
                    }
                    self.tx_tail = (i + 1) % TX_RING;
                }
                None => {
                    bad = Some(*m);
                    break;
                }
            }
        }
        if self.rx_tail != rx_tail {
            self.rx_given.store(self.rx_tail, Ordering::Release);
        }
        if self.tx_tail != tx_tail {
            // Before `tint` is looked at: see `Taker::arm`.
            self.tx_given.store(self.tx_tail, Ordering::SeqCst);
            self.regs.demand();
            let taken = self.tx_taken.load(Ordering::SeqCst);
            let on_card = (self.tx_tail + TX_RING - taken) % TX_RING;
            if on_card >= TX_ARM && !self.tint.swap(true, Ordering::SeqCst) {
                self.regs.tint(true);
            }
        }
        bad.map_or(Ok(()), Err)
    }
}

/// The side that takes what the card has done: frames received, transmit
/// slots done with. The card's thread.
pub struct Taker {
    regs: Regs,
    mem: Mem,
    rx_next: usize,
    tx_next: usize,
    rx_given: Arc<AtomicUsize>,
    tx_given: Arc<AtomicUsize>,
    tx_taken: Arc<AtomicUsize>,
    tint: Arc<AtomicBool>,
}

// SAFETY: its ends of the rings are its own, whichever thread has it.
unsafe impl Send for Taker {}

impl Taker {
    /// What the card has done since the last look, as the messages that
    /// tell the stack: how many. A frame not to pass on comes as an empty
    /// one, which the stack gives back like any other.
    pub fn collect(&mut self, out: &mut [Msg]) -> usize {
        assert!(out.len() >= RX_BUFS + TX_BUFS);
        let mut n = 0;
        let given = self.rx_given.load(Ordering::Acquire);
        while self.rx_next != given {
            let i = self.rx_next;
            let d = self.mem.rx_desc(i);
            // SAFETY: handed over, so the card's until it clears OWN, and
            // then this side's until it is given again.
            let status = unsafe { get_u16(d, D_STATUS) };
            if status & D_OWN != 0 {
                break;
            }
            core::sync::atomic::fence(Ordering::Acquire);
            // SAFETY: as above.
            let (mcnt, slot) =
                unsafe { (get_u32(d, RXD_MCNT), self.mem.rx_slot(i).read_volatile()) };
            self.rx_next = (i + 1) % RX_RING;
            out[n] = Msg {
                op: OP_RX,
                slot: slot as u32,
                len: rx_len(status, mcnt).unwrap_or(0) as u32,
                off: 0,
            };
            n += 1;
        }
        let told = self.tx_given.load(Ordering::Acquire);
        while self.tx_next != told {
            let i = self.tx_next;
            let d = self.mem.tx_desc(i);
            // SAFETY: as for the receive ring.
            let status = unsafe { get_u16(d, D_STATUS) };
            if status & D_OWN != 0 {
                break;
            }
            core::sync::atomic::fence(Ordering::Acquire);
            // SAFETY: as above.
            let slot = unsafe { self.mem.tx_slot(i).read_volatile() };
            self.tx_next = (i + 1) % TX_RING;
            out[n] = Msg {
                op: OP_TX,
                slot: slot as u32,
                len: 0,
                off: 0,
            };
            n += 1;
        }
        self.tx_taken.store(self.tx_next, Ordering::SeqCst);
        n
    }

    /// Whether frames are on the card: given, and not seen sent.
    pub fn sending(&self) -> bool {
        self.tx_next != self.tx_given.load(Ordering::SeqCst)
    }

    /// Before the card's thread sleeps: unmask the end of a send while
    /// frames are still on the card, so that their slots come back to a
    /// stack that may be out of them, and mask it otherwise. Whether frames
    /// are on the card.
    ///
    /// The giver unmasks it too when it puts many on the card while this
    /// thread sleeps ([`TX_ARM`]): so it is only ever masked here, and
    /// looked at again after, lest a giver that saw it unmasked and did
    /// nothing gets nothing.
    pub fn arm(&self) -> bool {
        if self.sending() {
            if !self.tint.swap(true, Ordering::SeqCst) {
                self.regs.tint(true);
            }
            return true;
        }
        if !self.tint.swap(false, Ordering::SeqCst) {
            return false;
        }
        self.regs.tint(false);
        if !self.sending() {
            return false;
        }
        self.tint.store(true, Ordering::SeqCst);
        self.regs.tint(true);
        true
    }

    pub fn regs(&self) -> &Regs {
        &self.regs
    }

    /// What the card raised, read when its thread woke: errors go to the
    /// log.
    pub fn saw(&self, csr0: u16) {
        if csr0 & CSR0_MERR != 0 {
            println!("pcnet: memory error: the chip lost a bus transfer");
        }
        if csr0 & CSR0_BABL != 0 {
            println!("pcnet: babble: a send ran past the longest frame");
        }
    }
}

/// A card the stack drives: claimed, brought up, every receive slot given.
pub struct Driven {
    pub giver: Giver,
    pub taker: Taker,
    /// The card's interrupt to sleep on, or `None` where there is none and
    /// the card has to be looked at.
    pub interrupt: Option<Handle>,
    pub mac: [u8; 6],
    /// The DMA memory: the rings' page, then the window ([`WIN_AT`]).
    pub dma: Dma,
}

/// Claim PCnet `index` and bring it up. The driver before this one may
/// have died a moment ago, and the kernel is resetting the card: three
/// seconds of patience.
pub fn drive(index: usize) -> Result<Driven, crate::net::NoCard> {
    use crate::net::NoCard;
    let other = |e: String| NoCard::Other(e);
    let claim = match claim::claim(claim::KIND_PCNET, index, 300) {
        Ok(claim) => claim,
        Err(Status::NO_GATEWAY) => return Err(NoCard::NoGateway),
        Err(e) => {
            return Err(other(format!(
                "claim (boot with udriver=pcnet@N and a PCnet there): {e}"
            )))
        }
    };
    if !takes(claim.pci_id) {
        return Err(other(format!(
            "{:04x}:{:04x} is not a PCnet",
            claim.pci_id >> 16,
            claim.pci_id & 0xffff
        )));
    }
    if !claim.pci || (claim.size as usize) < REGS_SPAN {
        return Err(other(format!(
            "not a PCnet's registers: {} bytes",
            claim.size
        )));
    }
    let base = claim.map_regs().map_err(other)?;
    let dma = Dma::new_below(claim.bti, DMA_SIZE, None, claim::DMA32_LIMIT).map_err(other)?;
    // SAFETY: the claimed card's window, mapped for good, REGS_SPAN bytes
    // at least (checked above).
    let regs = unsafe { Regs::new(base) };
    println!(
        "pcnet: {:04x}:{:04x}",
        claim.pci_id >> 16,
        claim.pci_id & 0xffff
    );
    // SAFETY: DMA_SIZE zeroed bytes below 4 GiB that the card sees at
    // `daddr`, mapped for good, nobody else's.
    let (giver, taker, mac) = unsafe { bring_up(regs, dma.ptr, dma.daddr) }.map_err(other)?;
    Ok(Driven {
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

/// Reset the chip and bring it up: the rings in the memory at `dma` (the
/// card sees it at `daddr`), every receive slot given, the chip started
/// with the interrupts of [`MASK_WAKE`]. The two sides and the address.
///
/// # Safety
/// `regs` is the card's; `dma` is [`DMA_SIZE`] zeroed bytes the card sees
/// at `daddr`, below 4 GiB, mapped for as long as the sides live, and
/// nobody else's.
pub unsafe fn bring_up(
    regs: Regs,
    dma: *mut u8,
    daddr: u64,
) -> Result<(Giver, Taker, [u8; 6]), String> {
    if daddr + DMA_SIZE as u64 > claim::DMA32_LIMIT {
        return Err(format!("DMA memory at {daddr:#x} is above 4 GiB"));
    }
    regs.reset();
    pause_us(10);
    if regs.csr(CSR0) != CSR0_STOP || !regs.echoes() {
        return Err("no PCnet answers in its memory window".into());
    }
    // The style first: it decides how the chip reads the block.
    regs.set_bcr(BCR20, SWSTYLE_PCNET32);
    regs.set_bcr(BCR2, regs.bcr(BCR2) | BCR2_ASEL);
    let mut mac = regs.prom();
    if mac == [0; 6] || mac == [0xff; 6] || mac[0] & 1 != 0 {
        println!("pcnet: no address in the PROM; using a made-up one");
        mac = [0x02, 0x10, 0x22, 0x20, 0x00, 0x01];
    }
    let mem = Mem { ptr: dma, daddr };
    let block = init_block(
        mac,
        (daddr + RX_RING_AT as u64) as u32,
        (daddr + TX_RING_AT as u64) as u32,
    );
    for (i, b) in block.iter().enumerate() {
        // SAFETY: the block's bytes, inside the first page.
        unsafe { mem.byte(INIT_AT + i).write_volatile(*b) };
    }
    core::sync::atomic::fence(Ordering::SeqCst);
    regs.set_csr(CSR0, CSR0_STOP);
    regs.set_csr(CSR4, CSR4_VALUE);
    regs.set_csr(CSR15, 0);
    let at = (daddr + INIT_AT as u64) as u32;
    regs.set_csr(CSR1, at as u16);
    regs.set_csr(CSR2, (at >> 16) as u16);
    regs.set_csr(CSR0, CSR0_INIT);
    let mut done = false;
    for _ in 0..1000 {
        if regs.csr(CSR0) & CSR0_IDON != 0 {
            done = true;
            break;
        }
        pause_us(100);
    }
    if !done {
        regs.set_csr(CSR0, CSR0_STOP);
        return Err("the chip did not read its init block (no IDON)".into());
    }
    let (mut giver, taker) = sides(regs.clone(), mem);
    let all: Vec<Msg> = (0..RX_BUFS as u32)
        .map(|slot| Msg {
            op: OP_RX,
            slot,
            len: 0,
            off: 0,
        })
        .collect();
    giver.give(&all).expect("every receive slot is one");
    regs.ask(MASK_WAKE);
    // IDON answered, and the chip started.
    regs.set_csr(CSR0, CSR0_IDON | CSR0_STRT | CSR0_IENA);
    Ok((giver, taker, mac))
}

/// The two sides of a card whose rings are new.
fn sides(regs: Regs, mem: Mem) -> (Giver, Taker) {
    let rx_given = Arc::new(AtomicUsize::new(0));
    let tx_given = Arc::new(AtomicUsize::new(0));
    let tx_taken = Arc::new(AtomicUsize::new(0));
    // The chip starts with `MASK_WAKE`: the end of a send masked.
    let tint = Arc::new(AtomicBool::new(false));
    (
        Giver {
            regs: regs.clone(),
            mem,
            rx_tail: 0,
            tx_tail: 0,
            rx_given: rx_given.clone(),
            tx_given: tx_given.clone(),
            tx_taken: tx_taken.clone(),
            tint: tint.clone(),
        },
        Taker {
            regs,
            mem,
            rx_next: 0,
            tx_next: 0,
            rx_given,
            tx_given,
            tx_taken,
            tint,
        },
    )
}

/// Sleep until the card's interrupt, and read (and answer) what it raised.
pub fn wait(interrupt: Handle, regs: &Regs) -> Result<u16, Status> {
    claim::interrupt_wait(interrupt)?;
    Ok(regs.causes())
}

#[cfg(test)]
mod tests;
