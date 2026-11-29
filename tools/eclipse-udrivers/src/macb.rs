//! A Cadence GEM (devicetree `cdns,macb`), the Ethernet in the RP1 of the
//! Raspberry Pi 5, that the boot left to userspace (`macb@0`, unless
//! `umacb=kernel`), driven by the network stack that runs as a process
//! (`tools/eclipse-netstack`, `card=macb`), as it drives a GENET
//! ([`crate::genet`]).
//!
//! The register map and the bring-up are the kernel driver's
//! (`drivers/src/net/macb.rs` and `macb/rings.rs`). The descriptors are in
//! memory, as an e1000e's: the first page of the DMA memory holds both
//! rings, the slots of the stack's window follow, and all of it is mapped
//! uncached, as the kernel's driver had its rings and buffers.
//!
//! The receive ring has one descriptor per receive slot. The GEM fills them
//! in order and marks each it filled (`RX_USED`); the giver puts a slot back
//! in the descriptor of the oldest frame taken, whichever slot comes back,
//! and the taker looks only at descriptors given since it last looked
//! ([`Giver::give`], [`Taker::collect`]), so a descriptor taken and not yet
//! given again is never read as a new frame. The transmit ring has more
//! descriptors than there are transmit slots, and always a descriptor the
//! GEM owns after the last frame, where it stops.
//!
//! Where the GEM's interrupt reaches no controller the kernel has (the RP1's
//! own, which it has no driver for), there is none to wait on and the stack
//! looks at the card. A link that comes up raises nothing here: the PHY is
//! looked at once a second while it is down ([`LINK_LOOK`]).
//!
//! Not tried on a Raspberry Pi 5, which today does not even reach the GEM
//! (see `drivers/src/builder/devicetree.rs`); `umacb=kernel` gives the
//! kernel's driver back.

use core::sync::atomic::{fence, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::claim::{self, Dma};
use crate::mii::*;
use crate::net::{Msg, BUF_SIZE, FRAME_MAX, OP_RX, OP_TX, RX_BUFS, TX_BUFS, TX_HEADROOM};
use crate::zx::{Handle, Status};
use crate::PAGE;

// ---------------------------------------------------------------------------
// The register map (as `drivers/src/net/macb.rs` has it)
// ---------------------------------------------------------------------------

const NCR: usize = 0x000;
const NCFGR: usize = 0x004;
const NSR: usize = 0x008;
const GEM_DMACFG: usize = 0x010;
const TSR: usize = 0x014;
const RBQP: usize = 0x018;
const TBQP: usize = 0x01C;
const RSR: usize = 0x020;
const ISR: usize = 0x024;
const IER: usize = 0x028;
const IDR: usize = 0x02C;
const MAN: usize = 0x034;
const GEM_PBUFRXCUT: usize = 0x044;
const GEM_SA1B: usize = 0x088;
const GEM_SA1T: usize = 0x08C;
const SA_STRIDE: usize = 8;
const SA_SETS: usize = 4;
const MID: usize = 0x0FC;
const GEM_DCFG1: usize = 0x280;
const GEM_DCFG6: usize = 0x294;
const TBQPH: usize = 0x4C8;
const RBQPH: usize = 0x4D4;
/// The register window the driver needs.
pub const WINDOW: usize = 0x4000;

const NCR_LLB: u32 = 1 << 1;
const NCR_RE: u32 = 1 << 2;
const NCR_TE: u32 = 1 << 3;
const NCR_MPE: u32 = 1 << 4;
const NCR_CLRSTAT: u32 = 1 << 5;
const NCR_TSTART: u32 = 1 << 9;
const NCFGR_SPD: u32 = 1 << 0;
const NCFGR_FD: u32 = 1 << 1;
const NCFGR_BIG: u32 = 1 << 8;
const NCFGR_GBE: u32 = 1 << 10;
const NCFGR_RBOF_SHIFT: u32 = 14;
const NCFGR_DRFCS: u32 = 1 << 17;
const NCFGR_CLK_SHIFT: u32 = 18;
const NCFGR_DBW_SHIFT: u32 = 21;
const DCFG1_DBWDEF_SHIFT: u32 = 25;
const DCFG1_IRQCOR: u32 = 1 << 23;
const DCFG6_DAW64: u32 = 1 << 23;
const NSR_IDLE: u32 = 1 << 2;
const IDNUM_GEM_MIN: u32 = 2;

pub const ISR_RCOMP: u32 = 1 << 1;
pub const ISR_TXUBR: u32 = 1 << 3;
pub const ISR_TUND: u32 = 1 << 4;
pub const ISR_RLE: u32 = 1 << 5;
pub const ISR_TXERR: u32 = 1 << 6;
pub const ISR_TCOMP: u32 = 1 << 7;
pub const ISR_ROVR: u32 = 1 << 10;
pub const ISR_HRESP: u32 = 1 << 11;
/// What the stack wakes for: a frame in or lost for room, a frame out or
/// not, and a bus error.
pub const IRQ_WANTED: u32 =
    ISR_RCOMP | ISR_ROVR | ISR_TUND | ISR_RLE | ISR_TXERR | ISR_TCOMP | ISR_TXUBR | ISR_HRESP;

/// Two bytes before every frame (`NCFGR.RBOF`), for the IP header to fall
/// on four.
pub const RX_OFFSET: usize = 2;
const MDIO_TIMEOUT: Duration = Duration::from_millis(20);
const MAC_FALLBACK: [u8; 6] = [0x02, 0x00, 0x5E, 0x00, 0x53, 0x02];

// The descriptors: two words, four with 64-bit addresses (the high half of
// the address third), the address and the control.
const D_ADDR: usize = 0;
const D_CTRL: usize = 4;
const D_ADDRH: usize = 8;
const RX_USED: u32 = 1 << 0;
const RX_WRAP: u32 = 1 << 1;
const RX_FRMLEN_MASK: u32 = 0x0FFF;
const RX_SOF: u32 = 1 << 14;
const RX_EOF: u32 = 1 << 15;
const TX_LAST: u32 = 1 << 15;
const TX_ERRORS: u32 = 0b111 << 27;
const TX_WRAP: u32 = 1 << 30;
const TX_USED: u32 = 1 << 31;
const DMACFG_RXBMS_SHIFT: u32 = 8;
const DMACFG_TXPBMS: u32 = 1 << 10;
const DMACFG_RXBS_SHIFT: u32 = 16;
const DMACFG_ADDR64: u32 = 1 << 30;
/// What `GEM_DMACFG` keeps of what was there: everything but the receive
/// buffer size, the burst, the endianness, checksum offload and 64-bit
/// addressing, which are set.
const DMACFG_SET_MASK: u32 = 0xFF << 16 | 0x1F | 1 << 6 | 1 << 7 | 1 << 11 | 1 << 30;
const DMA_BURST_LENGTH: u32 = 16;

/// Receive descriptors: one per receive slot.
pub const RX_RING: usize = RX_BUFS;
/// Transmit descriptors: more than transmit slots, and one more for the
/// stop after the last frame.
pub const TX_RING: usize = 2 * TX_BUFS;
const _: () = assert!(RX_RING.is_power_of_two() && TX_RING.is_power_of_two());
/// Room for a descriptor with 64-bit addresses, used whatever the width.
const DESC: usize = 16;
pub const RX_RING_AT: usize = 0;
pub const TX_RING_AT: usize = RX_RING * DESC;
const _: () = assert!(TX_RING_AT + TX_RING * DESC <= PAGE);
/// The DMA memory: the rings' page, then the window of slots.
pub const WIN_AT: usize = PAGE;
pub const WIN_SIZE: usize = (RX_BUFS + TX_BUFS) * BUF_SIZE;
pub const DMA_SIZE: usize = WIN_AT + WIN_SIZE;
const _: () = assert!(BUF_SIZE.is_multiple_of(64) && BUF_SIZE >= 1536 + RX_OFFSET);

/// How often a link that is down is looked at.
pub const LINK_LOOK: Duration = Duration::from_secs(1);

// ---------------------------------------------------------------------------
// What the devicetree says
// ---------------------------------------------------------------------------

/// What the kernel read in the devicetree for the driver, as the claim
/// hands it over (`zcore_drivers::user::macb_facts`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Facts {
    pub mac: Option<[u8; 6]>,
    /// The `pclk`, which the MDIO clock is divided from.
    pub pclk_hz: u32,
}

impl Facts {
    pub fn from_words(w: [u64; 2]) -> Facts {
        let mac = (w[0] & 1 << 48 != 0).then(|| {
            let b = w[0].to_be_bytes();
            [b[2], b[3], b[4], b[5], b[6], b[7]]
        });
        // The RP1's `clk_sys`, the kernel driver's default, when the tree
        // says nothing believable.
        let pclk_hz = match w[1] as u32 {
            hz if hz >= 1_000_000 => hz,
            _ => 200_000_000,
        };
        Facts { mac, pclk_hz }
    }
}

/// Whether an address can be the card's: not all zeros, not a group one.
pub fn mac_is_usable(mac: &[u8; 6]) -> bool {
    *mac != [0; 6] && mac[0] & 1 == 0
}

/// `NCFGR.CLK` for a `pclk`: the MDIO clock no faster than 2.5 MHz (Linux's
/// `gem_mdc_clk_div`, bounds included).
pub fn mdc_clk_div(pclk_hz: u32) -> u32 {
    let div = match pclk_hz {
        0..=20_000_000 => 0,
        ..=40_000_000 => 1,
        ..=80_000_000 => 2,
        ..=120_000_000 => 3,
        ..=160_000_000 => 4,
        ..=240_000_000 => 5,
        ..=320_000_000 => 6,
        _ => 7,
    };
    div << NCFGR_CLK_SHIFT
}

/// `NCFGR.DBW` for the bus width `GEM_DCFG1` declares.
pub fn dbw_field(dcfg1: u32) -> u32 {
    let dbw = match (dcfg1 >> DCFG1_DBWDEF_SHIFT) & 0x7 {
        4 => 2,
        2 => 1,
        _ => 0,
    };
    dbw << NCFGR_DBW_SHIFT
}

// ---------------------------------------------------------------------------
// The register window
// ---------------------------------------------------------------------------

/// The GEM's registers. Shared by the two sides: each access is one word.
#[derive(Clone, Copy)]
pub struct Regs {
    base: *mut u8,
}

// SAFETY: a window of device registers, reached a word at a time.
unsafe impl Send for Regs {}
unsafe impl Sync for Regs {}

impl Regs {
    /// # Safety
    /// `base` is the GEM's register window, [`WINDOW`] bytes mapped
    /// uncached, nobody else's.
    pub unsafe fn new(base: *mut u8) -> Regs {
        Regs { base }
    }

    pub fn read(&self, off: usize) -> u32 {
        debug_assert!(off + 4 <= WINDOW);
        // SAFETY: inside the window, by `new`.
        unsafe { (self.base.add(off) as *const u32).read_volatile() }
    }

    pub fn write(&self, off: usize, v: u32) {
        debug_assert!(off + 4 <= WINDOW);
        // SAFETY: as above.
        unsafe { (self.base.add(off) as *mut u32).write_volatile(v) }
    }

    fn modify(&self, off: usize, clear: u32, set: u32) {
        let v = self.read(off);
        self.write(off, (v & !clear) | set);
    }

    /// Whether a GEM answers: `NCR` takes the loopback bit and gives it
    /// back, and the module says it is a GEM, not the older MACB.
    pub fn is_gem(&self) -> bool {
        self.write(NCR, NCR_LLB);
        let back = self.read(NCR);
        self.write(NCR, 0);
        back == NCR_LLB && (self.read(MID) >> 16) & 0xFFF >= IDNUM_GEM_MIN
    }

    pub fn addr64(&self) -> bool {
        self.read(GEM_DCFG6) & DCFG6_DAW64 != 0
    }

    fn isr_clear_on_write(&self) -> bool {
        self.read(GEM_DCFG1) & DCFG1_IRQCOR == 0
    }

    /// Stopped, the counters and status cleared, no interrupt enabled.
    pub fn reset(&self) {
        self.modify(NCR, NCR_RE | NCR_TE, NCR_CLRSTAT);
        self.write(TSR, !0);
        self.write(RSR, !0);
        self.write(GEM_PBUFRXCUT, 0);
        self.write(IDR, !0);
        self.causes_of(!0);
    }

    pub fn configure(&self, pclk_hz: u32) {
        self.write(
            NCFGR,
            mdc_clk_div(pclk_hz)
                | dbw_field(self.read(GEM_DCFG1))
                | (RX_OFFSET as u32) << NCFGR_RBOF_SHIFT
                | NCFGR_DRFCS
                | NCFGR_BIG,
        );
        self.modify(NCR, 0, NCR_MPE);
    }

    pub fn write_mac(&self, mac: &[u8; 6]) {
        self.write(
            GEM_SA1B,
            u32::from_le_bytes([mac[0], mac[1], mac[2], mac[3]]),
        );
        self.write(GEM_SA1T, u16::from_le_bytes([mac[4], mac[5]]) as u32);
        for set in 1..SA_SETS {
            self.write(GEM_SA1B + set * SA_STRIDE, 0);
            self.write(GEM_SA1T + set * SA_STRIDE, 0);
        }
    }

    /// The first address the firmware left in the four sets that can be one.
    pub fn firmware_mac(&self) -> Option<[u8; 6]> {
        (0..SA_SETS)
            .map(|set| {
                let b = self.read(GEM_SA1B + set * SA_STRIDE).to_le_bytes();
                let t = self.read(GEM_SA1T + set * SA_STRIDE).to_le_bytes();
                [b[0], b[1], b[2], b[3], t[0], t[1]]
            })
            .find(mac_is_usable)
    }

    fn mdio_idle(&self) -> Result<(), &'static str> {
        let since = Instant::now();
        while self.read(NSR) & NSR_IDLE == 0 {
            if since.elapsed() >= MDIO_TIMEOUT {
                return Err("the MDIO bus stays busy");
            }
            std::hint::spin_loop();
        }
        Ok(())
    }

    /// A clause 22 frame: start, `op` (1 write, 2 read), the PHY, the
    /// register, the turnaround code and the data.
    pub fn man_word(op: u32, phy: u8, reg: u32, data: u16) -> u32 {
        1 << 30 | op << 28 | (phy as u32 & 0x1F) << 23 | (reg & 0x1F) << 18 | 2 << 16 | data as u32
    }

    pub fn mdio_read(&self, phy: u8, reg: u32) -> Result<u16, &'static str> {
        self.mdio_idle()?;
        self.write(MAN, Self::man_word(2, phy, reg, 0));
        self.mdio_idle()?;
        Ok(self.read(MAN) as u16)
    }

    pub fn mdio_write(&self, phy: u8, reg: u32, v: u16) -> Result<(), &'static str> {
        self.mdio_idle()?;
        self.write(MAN, Self::man_word(1, phy, reg, v));
        self.mdio_idle()
    }

    pub fn phy_id(&self, phy: u8) -> Result<u32, &'static str> {
        let hi = self.mdio_read(phy, MII_PHYSID1)? as u32;
        Ok(hi << 16 | self.mdio_read(phy, MII_PHYSID2)? as u32)
    }

    pub fn phy_scan(&self) -> Option<u8> {
        (0..32u8).find(|&phy| self.phy_id(phy).is_ok_and(phy_id_is_present))
    }

    /// Tell the GEM what the PHY negotiated: the speed and duplex bits of
    /// `NCFGR` and nothing else.
    pub fn adjust_link(&self, link: Link) {
        let speed = match link.mbps {
            1000 => NCFGR_GBE,
            100 => NCFGR_SPD,
            _ => 0,
        };
        let duplex = if link.full_duplex { NCFGR_FD } else { 0 };
        self.modify(NCFGR, NCFGR_SPD | NCFGR_FD | NCFGR_GBE, speed | duplex);
    }

    /// What is raised of `wanted`, answered where the GEM wants that
    /// (`GEM_DCFG1.IRQCOR` clear: reading does not clear it).
    fn causes_of(&self, wanted: u32) -> u32 {
        let raised = self.read(ISR) & wanted;
        if raised != 0 && self.isr_clear_on_write() {
            self.write(ISR, raised);
        }
        raised
    }

    pub fn causes(&self) -> u32 {
        self.causes_of(IRQ_WANTED)
    }

    /// Receiving off and on again: what gets the GEM past an overrun.
    pub fn rx_restart(&self) {
        let ncr = self.read(NCR);
        self.write(NCR, ncr & !NCR_RE);
        self.write(NCR, ncr | NCR_RE);
    }
}

// ---------------------------------------------------------------------------
// The rings
// ---------------------------------------------------------------------------

/// The DMA memory: where this process and the card see it.
#[derive(Clone, Copy)]
pub struct Mem {
    pub ptr: *mut u8,
    pub daddr: u64,
}

// SAFETY: memory the two sides share a descriptor at a time.
unsafe impl Send for Mem {}

impl Mem {
    fn word(&self, at: usize) -> *mut u32 {
        debug_assert!(at + 4 <= WIN_AT);
        // SAFETY: inside the rings' page.
        unsafe { self.ptr.add(at) as *mut u32 }
    }

    fn get(&self, at: usize) -> u32 {
        // SAFETY: a word of the rings' page, by `word`.
        unsafe { self.word(at).read_volatile() }
    }

    fn put(&self, at: usize, v: u32) {
        // SAFETY: as above.
        unsafe { self.word(at).write_volatile(v) }
    }

    fn rx_desc(i: u32) -> usize {
        RX_RING_AT + (i as usize % RX_RING) * DESC
    }

    fn tx_desc(i: u32) -> usize {
        TX_RING_AT + (i as usize % TX_RING) * DESC
    }

    fn rx_daddr(&self, slot: u32) -> u64 {
        self.daddr + (WIN_AT + slot as usize * BUF_SIZE) as u64
    }

    fn tx_daddr(&self, slot: u32) -> u64 {
        self.daddr + (WIN_AT + (RX_BUFS + slot as usize) * BUF_SIZE + TX_HEADROOM) as u64
    }
}

/// A receive descriptor's address and control words, as the GEM leaves
/// them for a frame: its length (the [`RX_OFFSET`] bytes before it not
/// counted, as Linux has it), or `None` for one not to pass on (in more
/// than one buffer, or of a length that cannot be).
pub fn rx_len(ctrl: u32) -> Option<usize> {
    let len = (ctrl & RX_FRMLEN_MASK) as usize;
    let whole = ctrl & RX_SOF != 0 && ctrl & RX_EOF != 0;
    (whole && (1..=FRAME_MAX).contains(&len)).then_some(len)
}

/// The control word of a transmit descriptor for a frame of `len` bytes at
/// place `i` of the ring.
pub fn tx_ctrl(i: u32, len: usize) -> u32 {
    let wrap = if i as usize % TX_RING == TX_RING - 1 {
        TX_WRAP
    } else {
        0
    };
    len as u32 & 0x3FFF | TX_LAST | wrap
}

/// The control word of the stop: a descriptor the GEM owns.
fn tx_stop(i: u32) -> u32 {
    let wrap = if i as usize % TX_RING == TX_RING - 1 {
        TX_WRAP
    } else {
        0
    };
    TX_USED | wrap
}

/// Shared by the two sides: the slot each descriptor holds, and how far
/// each ring has been given (counters that wrap).
struct Shared {
    rx_slots: Vec<AtomicU32>,
    tx_slots: Vec<AtomicU32>,
    rx_given: AtomicU32,
    tx_given: AtomicU32,
}

/// The side that gives the card what the stack has for it: receive slots
/// back and frames to send.
pub struct Giver {
    regs: Regs,
    mem: Mem,
    shared: Arc<Shared>,
    addr64: bool,
    rx_given: u32,
    tx_given: u32,
}

impl Giver {
    /// Put `slot` in the descriptor of place `i`, the GEM's from now on.
    fn arm_rx(&self, i: u32, slot: u32) {
        self.shared.rx_slots[i as usize % RX_RING].store(slot, Ordering::Relaxed);
        let d = Mem::rx_desc(i);
        let daddr = self.mem.rx_daddr(slot);
        if self.addr64 {
            self.mem.put(d + D_ADDRH, (daddr >> 32) as u32);
        }
        self.mem.put(d + D_CTRL, 0);
        fence(Ordering::SeqCst);
        let wrap = if i as usize % RX_RING == RX_RING - 1 {
            RX_WRAP
        } else {
            0
        };
        // The address last, without `RX_USED`: what hands it over.
        self.mem
            .put(d + D_ADDR, daddr as u32 & !(RX_USED | RX_WRAP) | wrap);
    }

    /// Give the card what `msgs` ask: receive slots read, each in the
    /// descriptor of the oldest frame taken, and frames to send, the GEM
    /// told once. The message that means nothing, if there is one, ends it,
    /// with what came before it given.
    pub fn give(&mut self, msgs: &[Msg]) -> Result<(), Msg> {
        let tx_given = self.tx_given;
        let mut bad = None;
        for m in msgs {
            match crate::net::ask(m) {
                Some(crate::net::Ask::Refill(slot)) => {
                    self.arm_rx(self.rx_given, slot as u32);
                    self.rx_given = self.rx_given.wrapping_add(1);
                }
                Some(crate::net::Ask::Send(slot, len)) if len > 0 => {
                    let i = self.tx_given;
                    self.shared.tx_slots[i as usize % TX_RING]
                        .store(slot as u32, Ordering::Relaxed);
                    let next = i.wrapping_add(1);
                    // The stop after it first, then the frame.
                    self.mem.put(Mem::tx_desc(next) + D_CTRL, tx_stop(next));
                    let d = Mem::tx_desc(i);
                    let daddr = self.mem.tx_daddr(slot as u32);
                    if self.addr64 {
                        self.mem.put(d + D_ADDRH, (daddr >> 32) as u32);
                    }
                    self.mem.put(d + D_ADDR, daddr as u32);
                    fence(Ordering::SeqCst);
                    self.mem.put(d + D_CTRL, tx_ctrl(i, len as usize));
                    self.tx_given = next;
                }
                _ => {
                    bad = Some(*m);
                    break;
                }
            }
        }
        fence(Ordering::SeqCst);
        self.shared.rx_given.store(self.rx_given, Ordering::Release);
        self.shared.tx_given.store(self.tx_given, Ordering::Release);
        if self.tx_given != tx_given {
            self.regs.modify(NCR, 0, NCR_TSTART);
        }
        bad.map_or(Ok(()), Err)
    }
}

/// The side that takes what the card has done: frames received, transmit
/// slots done with. The card's thread.
pub struct Taker {
    regs: Regs,
    mem: Mem,
    shared: Arc<Shared>,
    rx_taken: u32,
    tx_taken: u32,
    pub phy: u8,
    /// The link as last told to the GEM.
    pub link: Option<Link>,
    looked: Option<Instant>,
    /// Frames the GEM said it sent badly.
    pub tx_errors: u64,
}

impl Taker {
    /// What the card has done since the last look, as the messages that
    /// tell the stack: how many. A frame not to pass on comes as an empty
    /// one, which the stack gives back like any other.
    pub fn collect(&mut self, out: &mut [Msg]) -> usize {
        assert!(out.len() >= RX_BUFS + TX_BUFS);
        let mut n = 0;
        let given = self.shared.rx_given.load(Ordering::Acquire);
        while self.rx_taken != given {
            let d = Mem::rx_desc(self.rx_taken);
            if self.mem.get(d + D_ADDR) & RX_USED == 0 {
                break;
            }
            fence(Ordering::SeqCst);
            let slot =
                self.shared.rx_slots[self.rx_taken as usize % RX_RING].load(Ordering::Relaxed);
            let (len, off) = match rx_len(self.mem.get(d + D_CTRL)) {
                Some(len) => (len as u32, RX_OFFSET as u32),
                None => (0, 0),
            };
            out[n] = Msg {
                op: OP_RX,
                slot,
                len,
                off,
            };
            n += 1;
            self.rx_taken = self.rx_taken.wrapping_add(1);
        }
        let given = self.shared.tx_given.load(Ordering::Acquire);
        while self.tx_taken != given {
            let ctrl = self.mem.get(Mem::tx_desc(self.tx_taken) + D_CTRL);
            if ctrl & TX_USED == 0 {
                break;
            }
            if ctrl & TX_ERRORS != 0 {
                self.tx_errors += 1;
            }
            out[n] = Msg {
                op: OP_TX,
                slot: self.shared.tx_slots[self.tx_taken as usize % TX_RING]
                    .load(Ordering::Relaxed),
                len: 0,
                off: 0,
            };
            n += 1;
            self.tx_taken = self.tx_taken.wrapping_add(1);
        }
        n
    }

    pub fn regs(&self) -> &Regs {
        &self.regs
    }

    /// Look at the PHY, and tell the GEM when the link changed.
    pub fn refresh_link(&mut self) -> Option<Link> {
        self.looked = Some(Instant::now());
        let now = read_link_with(|reg| self.regs.mdio_read(self.phy, reg)).unwrap_or_else(|e| {
            println!("macb: the PHY at {}: {e}", self.phy);
            None
        });
        if now != self.link {
            match now {
                Some(link) => {
                    self.regs.adjust_link(link);
                    let duplex = if link.full_duplex { "full" } else { "half" };
                    println!("macb: link up, {} Mb/s {duplex} duplex", link.mbps);
                }
                None => println!("macb: link down"),
            }
            self.link = now;
        }
        now
    }

    /// [`Taker::refresh_link`] while the link is down, once a [`LINK_LOOK`].
    pub fn look_at_link(&mut self) {
        if self.link.is_none() && self.looked.is_none_or(|t| t.elapsed() >= LINK_LOOK) {
            self.refresh_link();
        }
    }

    /// What the GEM raised, read when the card's thread woke.
    pub fn saw(&mut self, causes: u32) {
        if causes & ISR_ROVR != 0 {
            self.regs.rx_restart();
        }
        if causes & ISR_HRESP != 0 {
            println!("macb: a DMA transfer was refused by the bus (HRESP)");
        }
    }
}

/// Sleep until the card's interrupt, or for [`LINK_LOOK`] while the link
/// is down, and read (and answer) what it raised: `Ok(0)` when the time ran
/// out.
pub fn wait(interrupt: Handle, taker: &Taker) -> Result<u32, Status> {
    let woke = if taker.link.is_some() {
        claim::interrupt_wait(interrupt)
    } else {
        claim::interrupt_wait_for(interrupt, LINK_LOOK.as_nanos() as u64)
    };
    match woke {
        Ok(()) => Ok(taker.regs.causes()),
        Err(Status::TIMED_OUT) => Ok(0),
        Err(e) => Err(e),
    }
}

/// A card the stack drives: claimed, brought up, every receive slot given.
pub struct Driven {
    pub giver: Giver,
    pub taker: Taker,
    pub interrupt: Option<Handle>,
    pub mac: [u8; 6],
    /// The DMA memory: the rings' page, then the window ([`WIN_AT`]).
    pub dma: Dma,
}

/// Claim GEM `index` and bring it up, as [`crate::genet::drive`].
pub fn drive(index: usize) -> Result<Driven, crate::net::NoCard> {
    use crate::net::NoCard;
    let other = |e: String| NoCard::Other(e);
    let claim = match claim::claim(claim::KIND_MACB, index, 300) {
        Ok(claim) => claim,
        Err(Status::NO_GATEWAY) => return Err(NoCard::NoGateway),
        Err(e) => {
            return Err(other(format!(
                "claim (a GEM in the devicetree and no umacb=kernel): {e}"
            )))
        }
    };
    if !claim.mmio || (claim.size as usize) < WINDOW {
        return Err(other(format!(
            "not a GEM's registers: {} bytes",
            claim.size
        )));
    }
    let facts = Facts::from_words(claim.facts);
    let base = claim.map_regs().map_err(other)?;
    let dma = Dma::new_uncached(claim.bti, DMA_SIZE).map_err(other)?;
    // SAFETY: the claimed card's window, mapped for good, WINDOW bytes at
    // least (checked above).
    let regs = unsafe { Regs::new(base) };
    let mem = Mem {
        ptr: dma.ptr,
        daddr: dma.daddr,
    };
    let (giver, taker, mac) = bring_up(regs, mem, facts).map_err(other)?;
    Ok(Driven {
        giver,
        taker,
        interrupt: claim.interrupt,
        mac,
        dma,
    })
}

/// Reset the GEM and bring it up: the rings in `mem`, every receive slot
/// given, receiving and sending on with the interrupts of [`IRQ_WANTED`].
pub fn bring_up(regs: Regs, mem: Mem, facts: Facts) -> Result<(Giver, Taker, [u8; 6]), String> {
    if !regs.is_gem() {
        return Err("no Cadence GEM answers in the window".into());
    }
    let addr64 = regs.addr64();
    if !addr64 && mem.daddr + DMA_SIZE as u64 > 1 << 32 {
        return Err(format!(
            "DMA memory at {:#x} is above 4 GiB, where a GEM with 32-bit addresses does not reach",
            mem.daddr
        ));
    }
    let mac = facts
        .mac
        .filter(mac_is_usable)
        .or_else(|| regs.firmware_mac())
        .unwrap_or_else(|| {
            println!("macb: no address from the tree or the firmware; using a made-up one");
            MAC_FALLBACK
        });
    regs.reset();
    regs.configure(facts.pclk_hz);
    regs.write_mac(&mac);
    let phy = regs.phy_scan().ok_or("no PHY answers on the MDIO bus")?;
    let id = regs.phy_id(phy)?;
    println!("macb: GEM, PHY {id:#010x} at {phy}");

    let mut dmacfg = (BUF_SIZE as u32 / 64) << DMACFG_RXBS_SHIFT
        | DMA_BURST_LENGTH
        | DMACFG_TXPBMS
        | 3 << DMACFG_RXBMS_SHIFT;
    if addr64 {
        dmacfg |= DMACFG_ADDR64;
    }
    regs.modify(GEM_DMACFG, DMACFG_SET_MASK, dmacfg);

    let (giver, mut taker) = sides(regs, mem, addr64, phy);
    let rx = mem.daddr + RX_RING_AT as u64;
    let tx = mem.daddr + TX_RING_AT as u64;
    if addr64 {
        regs.write(RBQPH, (rx >> 32) as u32);
        regs.write(TBQPH, (tx >> 32) as u32);
    }
    regs.write(RBQP, rx as u32);
    regs.write(TBQP, tx as u32);

    let bmcr = regs.mdio_read(phy, MII_BMCR).unwrap_or(0);
    if let Err(e) = regs.mdio_write(phy, MII_BMCR, bmcr | BMCR_ANENABLE | BMCR_ANRESTART) {
        println!("macb: the link could not be negotiated again: {e}");
    }
    taker.refresh_link();
    regs.modify(NCR, 0, NCR_RE | NCR_TE);
    regs.write(IER, IRQ_WANTED);
    Ok((giver, taker, mac))
}

/// The two sides of new rings in `mem`: every transmit descriptor the GEM's
/// (a stop), every receive slot given.
fn sides(regs: Regs, mem: Mem, addr64: bool, phy: u8) -> (Giver, Taker) {
    let shared = Arc::new(Shared {
        rx_slots: (0..RX_RING).map(|_| AtomicU32::new(0)).collect(),
        tx_slots: (0..TX_RING).map(|_| AtomicU32::new(0)).collect(),
        rx_given: AtomicU32::new(0),
        tx_given: AtomicU32::new(0),
    });
    for i in 0..TX_RING as u32 {
        let d = Mem::tx_desc(i);
        mem.put(d + D_ADDR, 0);
        mem.put(d + D_ADDRH, 0);
        mem.put(d + D_CTRL, tx_stop(i));
    }
    let mut giver = Giver {
        regs,
        mem,
        shared: shared.clone(),
        addr64,
        rx_given: 0,
        tx_given: 0,
    };
    for slot in 0..RX_RING as u32 {
        giver.arm_rx(slot, slot);
    }
    giver.rx_given = RX_RING as u32;
    shared.rx_given.store(giver.rx_given, Ordering::Release);
    let taker = Taker {
        regs,
        mem,
        shared,
        rx_taken: 0,
        tx_taken: 0,
        phy,
        link: None,
        looked: None,
        tx_errors: 0,
    };
    (giver, taker)
}

#[cfg(test)]
mod tests;
