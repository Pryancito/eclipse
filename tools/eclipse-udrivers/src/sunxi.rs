//! The GMAC of an Allwinner D1 (devicetree `allwinner,sunxi-gmac`), with
//! the RTL8211F PHY of its boards, that the boot left to userspace
//! (`sunxi-gmac@0`, unless `ugmac=kernel`), driven by the network stack
//! that runs as a process (`tools/eclipse-netstack`, `card=sunxi-gmac`), as
//! it drives a GEM ([`crate::macb`]).
//!
//! The register map and the bring-up are the kernel driver's
//! (`drivers/src/net/realtek/rtl8211f.rs`). What is around the MAC (the
//! pins of port E, the EMAC's clocks and reset, the PHY's reset line) is
//! the board's, and the kernel put it in order before it left the GMAC
//! (`zcore_drivers::user::reserve_sunxi_gmac`): this has only the MAC's
//! window.
//!
//! **The D1's DMA does not snoop the caches, and nothing makes memory
//! uncached on its C906.** So the DMA memory is cached here, and the
//! driver writes the caches back and drops them around every hand-over
//! ([`Mem::flush`], `zx_vmo_op_range`): a descriptor or a frame to send
//! once written, a descriptor or a frame received before it is read. The
//! descriptors are a cache line apart ([`DESC`]), chained (each says where
//! the next is): a line written back holds one descriptor, the one the
//! driver owns, and never one the GMAC is writing.
//!
//! The rings are as a GEM's: one receive descriptor per receive slot, a
//! slot given back going in the descriptor of the oldest frame taken; more
//! transmit descriptors than transmit slots. The GMAC stops at the first
//! descriptor it does not own, and is told to look again (`CTL1` bit 31)
//! when it has more.
//!
//! Not tried on a D1; `ugmac=kernel` gives the kernel's driver back.

use core::sync::atomic::{fence, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::claim::{self, Dma};
use crate::mii::*;
use crate::net::{Msg, BUF_SIZE, FRAME_MAX, OP_RX, OP_TX, RX_BUFS, TX_BUFS, TX_HEADROOM};
use crate::zx::{self, Handle, Status};
use crate::PAGE;

// ---------------------------------------------------------------------------
// The register map (as `drivers/src/net/realtek/rtl8211f.rs` has it)
// ---------------------------------------------------------------------------

pub const BASIC_CTL0: usize = 0x00;
pub const BASIC_CTL1: usize = 0x04;
pub const INT_STA: usize = 0x08;
pub const INT_EN: usize = 0x0C;
pub const TX_CTL0: usize = 0x10;
pub const TX_CTL1: usize = 0x14;
pub const TX_DESC_LIST: usize = 0x20;
pub const RX_CTL0: usize = 0x24;
pub const RX_CTL1: usize = 0x28;
pub const RX_DESC_LIST: usize = 0x34;
pub const RX_FRM_FLT: usize = 0x38;
pub const RX_HASH0: usize = 0x40;
pub const RX_HASH1: usize = 0x44;
pub const MDIO_ADDR: usize = 0x48;
pub const MDIO_DATA: usize = 0x4C;
pub const ADDR_HI: usize = 0x50;
pub const ADDR_LO: usize = 0x54;
pub const RGMII_STA: usize = 0xD0;
/// The register window the driver needs.
pub const WINDOW: usize = 0x100;

const CTL0_DM: u32 = 1 << 0;
const CTL0_SPEED_MASK: u32 = 0b11 << 2;
const CTL0_SPEED_100: u32 = 0b11 << 2;
const CTL0_SPEED_10: u32 = 0b10 << 2;
const CTL1_SOFT_RST: u32 = 1 << 0;
const CTL1_BURST_8: u32 = 8 << 24;
/// `TX_CTL0` and `RX_CTL0`: the MAC's transmitter and receiver.
const CTL0_EN: u32 = 1 << 31;
const TX_CTL0_JABBER_DIS: u32 = 1 << 30;
const RX_CTL0_CHECK_CRC: u32 = 1 << 27;
const RX_CTL0_STRIP_FCS: u32 = 1 << 28;
const RX_CTL0_JUMBO: u32 = 1 << 29;
/// `TX_CTL1` and `RX_CTL1`: the DMA on, and told to look at its ring.
const CTL1_DMA_EN: u32 = 1 << 30;
const CTL1_DMA_START: u32 = 1 << 31;
const TX_CTL1_MD: u32 = 1 << 1;
const TX_CTL1_NEXT_FRM: u32 = 1 << 2;
const RX_CTL1_MD: u32 = 1 << 1;
const RX_CTL1_RUNT_FRM: u32 = 1 << 2;
const RX_CTL1_ERR_FRM: u32 = 1 << 3;
/// `RX_FRM_FLT` as the kernel's driver leaves it (`set_rx_mode`): every
/// frame, whatever its address.
const FRM_FLT_RX_ALL: u32 = 1 << 31;
const MDC_CLOCK_RATIO: u32 = 0x03;
const MII_BUSY: u32 = 1 << 0;
const MII_WRITE: u32 = 1 << 1;
const RGMII_IRQ: u32 = 1 << 0;

pub const TX_INT: u32 = 1 << 0;
pub const TX_STOP_INT: u32 = 1 << 1;
pub const TX_UNF_INT: u32 = 1 << 4;
pub const RX_INT: u32 = 1 << 8;
pub const RX_UA_INT: u32 = 1 << 9;
pub const RX_OVF_INT: u32 = 1 << 12;
/// What the stack wakes for: a frame in, a frame out, and the transmit
/// DMA stopping on an underflow.
pub const IRQ_WANTED: u32 = RX_INT | TX_INT | TX_UNF_INT;
/// The status bits that are interrupts, written back to clear them.
const INT_STA_MASK: u32 = 0x3FFF;

const MDIO_TIMEOUT: Duration = Duration::from_millis(20);
const RESET_TIMEOUT: Duration = Duration::from_millis(100);
/// The PHY's reset, which the RTL8211F takes some time over.
const PHY_RESET_TIMEOUT: Duration = Duration::from_millis(500);
/// Four bytes after every frame: the GMAC keeps the FCS.
pub const FCS: usize = 4;

// The descriptors: four words, the status, the control, the buffer and the
// next descriptor.
const D_STATUS: usize = 0;
const D_CTRL: usize = 4;
const D_BUF: usize = 8;
const D_NEXT: usize = 12;
const OWN: u32 = 1 << 31;
const RX_LEN_SHIFT: u32 = 16;
const RX_LEN_MASK: u32 = 0x3FFF;
const RX_FIRST: u32 = 1 << 9;
const RX_LAST: u32 = 1 << 8;
/// The error summary, a length error and an MII error.
const RX_ERRORS: u32 = 0x9008;
const TX_ERRORS: u32 = 1 << 1 | 0b11 << 10;
const CTRL_CHAIN: u32 = 1 << 24;
const TX_FIRST: u32 = 1 << 29;
const TX_LAST: u32 = 1 << 30;
const TX_IRQ: u32 = 1 << 31;
const BUF_LEN_MASK: u32 = (1 << 11) - 1;
/// What a receive buffer holds, as the control word says it: the field
/// has eleven bits.
const RX_BUF_LEN: u32 = if BUF_SIZE as u32 > BUF_LEN_MASK {
    BUF_LEN_MASK
} else {
    BUF_SIZE as u32
};
const _: () = assert!(RX_BUF_LEN as usize >= FRAME_MAX + FCS);

/// Receive descriptors: one per receive slot.
pub const RX_RING: usize = RX_BUFS;
/// Transmit descriptors: more than transmit slots.
pub const TX_RING: usize = 2 * TX_BUFS;
const _: () = assert!(RX_RING.is_power_of_two() && TX_RING.is_power_of_two());
/// A descriptor a cache line from the next: see the module.
pub const DESC: usize = 64;
pub const RX_RING_AT: usize = 0;
pub const TX_RING_AT: usize = (RX_RING * DESC).next_multiple_of(PAGE);
/// The DMA memory: the rings' pages, then the window of slots.
pub const WIN_AT: usize = (TX_RING_AT + TX_RING * DESC).next_multiple_of(PAGE);
pub const WIN_SIZE: usize = (RX_BUFS + TX_BUFS) * BUF_SIZE;
pub const DMA_SIZE: usize = WIN_AT + WIN_SIZE;

/// How often a link that is down is looked at.
pub const LINK_LOOK: Duration = Duration::from_secs(1);

// ---------------------------------------------------------------------------
// What the kernel says
// ---------------------------------------------------------------------------

/// What the kernel knows of the GMAC, as the claim hands it over
/// (`zcore_drivers::user::sunxi_gmac_facts`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Facts {
    pub mac: Option<[u8; 6]>,
}

impl Facts {
    pub fn from_words(w: [u64; 2]) -> Facts {
        let mac = (w[0] & 1 << 48 != 0).then(|| {
            let b = w[0].to_be_bytes();
            [b[2], b[3], b[4], b[5], b[6], b[7]]
        });
        Facts { mac }
    }
}

/// The kernel driver's address, when the kernel gave none that can be one.
const MAC_FALLBACK: [u8; 6] = [0x3a, 0xc5, 0x31, 0xd5, 0xde, 0x88];

/// Whether an address can be the card's: not all zeros, not a group one.
pub fn mac_is_usable(mac: &[u8; 6]) -> bool {
    *mac != [0; 6] && mac[0] & 1 == 0
}

/// `BASIC_CTL0` with the speed and duplex of `link`, the rest as it was.
pub fn link_mode(ctl0: u32, link: Link) -> u32 {
    let speed = match link.mbps {
        1000 => 0,
        100 => CTL0_SPEED_100,
        _ => CTL0_SPEED_10,
    };
    let duplex = if link.full_duplex { CTL0_DM } else { 0 };
    ctl0 & !(CTL0_SPEED_MASK | CTL0_DM) | speed | duplex
}

// ---------------------------------------------------------------------------
// The register window
// ---------------------------------------------------------------------------

/// The GMAC's registers. Shared by the two sides: each access is one word.
#[derive(Clone, Copy)]
pub struct Regs {
    base: *mut u8,
}

// SAFETY: a window of device registers, reached a word at a time.
unsafe impl Send for Regs {}
unsafe impl Sync for Regs {}

impl Regs {
    /// # Safety
    /// `base` is the GMAC's register window, [`WINDOW`] bytes mapped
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

    fn wait_clear(&self, off: usize, bit: u32, timeout: Duration) -> bool {
        let since = Instant::now();
        while self.read(off) & bit != 0 {
            if since.elapsed() >= timeout {
                return false;
            }
            std::hint::spin_loop();
        }
        true
    }

    /// The GMAC's own soft reset, which clears everything but the window.
    pub fn soft_reset(&self) -> Result<(), &'static str> {
        self.modify(BASIC_CTL1, 0, CTL1_SOFT_RST);
        if self.wait_clear(BASIC_CTL1, CTL1_SOFT_RST, RESET_TIMEOUT) {
            Ok(())
        } else {
            Err("the GMAC does not come out of its reset (its clocks are off?)")
        }
    }

    /// As the kernel's `mac_init(SF_DMA_MODE, SF_DMA_MODE)`: bursts of 8,
    /// no jabber, the FCS kept and not checked (the descriptor says), long
    /// frames, the MDIO clock, store and forward both ways, and bad and
    /// short frames handed over (as empty ones here).
    pub fn configure(&self) {
        self.write(BASIC_CTL1, CTL1_BURST_8);
        self.modify(TX_CTL0, 0, TX_CTL0_JABBER_DIS);
        self.modify(
            RX_CTL0,
            RX_CTL0_CHECK_CRC | RX_CTL0_STRIP_FCS,
            RX_CTL0_JUMBO,
        );
        self.write(MDIO_ADDR, MDC_CLOCK_RATIO << 20);
        self.modify(TX_CTL1, 0, TX_CTL1_MD | TX_CTL1_NEXT_FRM);
        self.modify(RX_CTL1, 0, RX_CTL1_MD | RX_CTL1_ERR_FRM | RX_CTL1_RUNT_FRM);
    }

    pub fn write_mac(&self, mac: &[u8; 6]) {
        self.write(ADDR_HI, u16::from_le_bytes([mac[4], mac[5]]) as u32);
        self.write(
            ADDR_LO,
            u32::from_le_bytes([mac[0], mac[1], mac[2], mac[3]]),
        );
    }

    /// Every frame taken, as the kernel's `set_rx_mode` ends up.
    pub fn receive_all(&self) {
        self.write(RX_HASH0, !0);
        self.write(RX_HASH1, !0);
        self.write(RX_FRM_FLT, FRM_FLT_RX_ALL);
    }

    fn mdio_idle(&self) -> Result<(), &'static str> {
        if self.wait_clear(MDIO_ADDR, MII_BUSY, MDIO_TIMEOUT) {
            Ok(())
        } else {
            Err("the MDIO bus stays busy")
        }
    }

    /// The word that starts an MDIO frame to `phy`'s register `reg`.
    pub fn mdio_word(phy: u8, reg: u32, write: bool) -> u32 {
        let op = if write { MII_WRITE } else { 0 };
        MDC_CLOCK_RATIO << 20 | (phy as u32 & 0x1F) << 12 | (reg & 0x1F) << 4 | op | MII_BUSY
    }

    pub fn mdio_read(&self, phy: u8, reg: u32) -> Result<u16, &'static str> {
        self.mdio_idle()?;
        self.write(MDIO_ADDR, Self::mdio_word(phy, reg, false));
        self.mdio_idle()?;
        Ok(self.read(MDIO_DATA) as u16)
    }

    pub fn mdio_write(&self, phy: u8, reg: u32, v: u16) -> Result<(), &'static str> {
        self.mdio_idle()?;
        self.write(MDIO_DATA, v as u32);
        self.write(MDIO_ADDR, Self::mdio_word(phy, reg, true));
        self.mdio_idle()
    }

    pub fn phy_id(&self, phy: u8) -> Result<u32, &'static str> {
        let hi = self.mdio_read(phy, MII_PHYSID1)? as u32;
        Ok(hi << 16 | self.mdio_read(phy, MII_PHYSID2)? as u32)
    }

    /// The first address a PHY answers at. The RTL8211F answers at 0 too,
    /// which is where the kernel's driver talks to it.
    pub fn phy_scan(&self) -> Option<u8> {
        (0..32u8).find(|&phy| self.phy_id(phy).is_ok_and(phy_id_is_present))
    }

    /// The PHY reset and powered up, offering every mode with pause, and
    /// negotiating again.
    pub fn phy_up(&self, phy: u8) -> Result<(), &'static str> {
        self.mdio_write(phy, MII_BMCR, BMCR_RESET)?;
        let since = Instant::now();
        while self.mdio_read(phy, MII_BMCR)? & BMCR_RESET != 0 {
            if since.elapsed() >= PHY_RESET_TIMEOUT {
                return Err("the PHY does not come out of its reset");
            }
        }
        let adv = self.mdio_read(phy, MII_ADVERTISE)?;
        self.mdio_write(
            phy,
            MII_ADVERTISE,
            adv & !ADVERTISE_100BASE4 | ADVERTISE_ALL | ADVERTISE_PAUSE_CAP | ADVERTISE_PAUSE_ASYM,
        )?;
        if self.mdio_read(phy, MII_BMSR)? & BMSR_ESTATEN != 0 {
            let ctrl = self.mdio_read(phy, MII_CTRL1000)?;
            self.mdio_write(
                phy,
                MII_CTRL1000,
                ctrl & !ADVERTISE_1000HALF | ADVERTISE_1000FULL,
            )?;
        }
        let bmcr = self.mdio_read(phy, MII_BMCR)?;
        self.mdio_write(
            phy,
            MII_BMCR,
            bmcr & !(BMCR_PDOWN | BMCR_ISOLATE) | BMCR_ANENABLE | BMCR_ANRESTART,
        )
    }

    pub fn adjust_link(&self, link: Link) {
        self.write(BASIC_CTL0, link_mode(self.read(BASIC_CTL0), link));
    }

    /// What is raised of `wanted`, and every interrupt raised cleared.
    fn causes_of(&self, wanted: u32) -> u32 {
        if self.read(RGMII_STA) & RGMII_IRQ != 0 {
            self.read(RGMII_STA);
        }
        let raised = self.read(INT_STA) & INT_STA_MASK;
        if raised != 0 {
            self.write(INT_STA, raised);
        }
        raised & wanted
    }

    pub fn causes(&self) -> u32 {
        self.causes_of(IRQ_WANTED)
    }

    fn rx_look(&self) {
        self.modify(RX_CTL1, 0, CTL1_DMA_START);
    }

    fn tx_look(&self) {
        self.modify(TX_CTL1, 0, CTL1_DMA_START);
    }
}

// ---------------------------------------------------------------------------
// The rings
// ---------------------------------------------------------------------------

/// The DMA memory: where this process and the card see it, and the handle
/// that writes its caches back ([`Dma::new_synced`]).
#[derive(Clone, Copy)]
pub struct Mem {
    pub ptr: *mut u8,
    pub daddr: u64,
    pub caches: Option<Handle>,
}

// SAFETY: memory the two sides share a descriptor at a time.
unsafe impl Send for Mem {}

impl Mem {
    fn word(&self, at: usize) -> *mut u32 {
        debug_assert!(at + 4 <= WIN_AT);
        // SAFETY: inside the rings' pages.
        unsafe { self.ptr.add(at) as *mut u32 }
    }

    fn get(&self, at: usize) -> u32 {
        // SAFETY: a word of the rings' pages, by `word`.
        unsafe { self.word(at).read_volatile() }
    }

    fn put(&self, at: usize, v: u32) {
        // SAFETY: as above.
        unsafe { self.word(at).write_volatile(v) }
    }

    /// The caches of `len` bytes from `at` written back and dropped. A
    /// refusal is a kernel that cannot do it, and the card would then read
    /// what is not there: nothing to go on with.
    fn flush(&self, at: usize, len: usize) {
        fence(Ordering::SeqCst);
        if let Some(vmo) = self.caches {
            if let Err(e) = zx::cache_flush(vmo, at, len) {
                panic!("sunxi-gmac: the caches of the DMA memory: {e}");
            }
        }
    }

    fn rx_desc(i: u32) -> usize {
        RX_RING_AT + (i as usize % RX_RING) * DESC
    }

    fn tx_desc(i: u32) -> usize {
        TX_RING_AT + (i as usize % TX_RING) * DESC
    }

    fn rx_buf(slot: u32) -> usize {
        WIN_AT + slot as usize * BUF_SIZE
    }

    fn tx_buf(slot: u32) -> usize {
        WIN_AT + (RX_BUFS + slot as usize) * BUF_SIZE + TX_HEADROOM
    }

    fn daddr_of(&self, at: usize) -> u32 {
        (self.daddr + at as u64) as u32
    }
}

/// A receive descriptor's status word, as the GMAC leaves it for a frame:
/// its length without the FCS, or `None` for one not to pass on (bad, in
/// more than one buffer, or of a length that cannot be).
pub fn rx_len(status: u32) -> Option<usize> {
    let len = ((status >> RX_LEN_SHIFT) & RX_LEN_MASK) as usize;
    let whole = status & RX_FIRST != 0 && status & RX_LAST != 0;
    let good = status & RX_ERRORS == 0;
    let len = len.checked_sub(FCS)?;
    (whole && good && (1..=FRAME_MAX).contains(&len)).then_some(len)
}

/// The control word of a transmit descriptor for a frame of `len` bytes.
pub fn tx_ctrl(len: usize) -> u32 {
    CTRL_CHAIN | TX_FIRST | TX_LAST | TX_IRQ | (len as u32 & BUF_LEN_MASK)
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
    rx_given: u32,
    tx_given: u32,
}

impl Giver {
    /// Put `slot` in the descriptor of place `i`, the GMAC's from now on
    /// (once the ring is written back: [`Giver::give`]).
    fn arm_rx(&self, i: u32, slot: u32) {
        self.shared.rx_slots[i as usize % RX_RING].store(slot, Ordering::Relaxed);
        // Nothing of the slot in the caches, for what the GMAC writes to
        // be what is read.
        self.mem.flush(Mem::rx_buf(slot), BUF_SIZE);
        let d = Mem::rx_desc(i);
        self.mem
            .put(d + D_BUF, self.mem.daddr_of(Mem::rx_buf(slot)));
        self.mem.put(d + D_CTRL, CTRL_CHAIN | RX_BUF_LEN);
        fence(Ordering::SeqCst);
        self.mem.put(d + D_STATUS, OWN);
    }

    /// Give the card what `msgs` ask: receive slots read, each in the
    /// descriptor of the oldest frame taken, and frames to send, the GMAC
    /// told once for each ring. The message that means nothing, if there
    /// is one, ends it, with what came before it given.
    pub fn give(&mut self, msgs: &[Msg]) -> Result<(), Msg> {
        let (rx_given, tx_given) = (self.rx_given, self.tx_given);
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
                    let buf = Mem::tx_buf(slot as u32);
                    // The frame out of the caches first, where the GMAC
                    // reads it.
                    self.mem.flush(buf, len as usize);
                    let d = Mem::tx_desc(i);
                    self.mem.put(d + D_BUF, self.mem.daddr_of(buf));
                    self.mem.put(d + D_CTRL, tx_ctrl(len as usize));
                    fence(Ordering::SeqCst);
                    self.mem.put(d + D_STATUS, OWN);
                    self.tx_given = i.wrapping_add(1);
                }
                _ => {
                    bad = Some(*m);
                    break;
                }
            }
        }
        // The descriptors written back, then the GMAC told.
        if self.rx_given != rx_given {
            self.mem.flush(RX_RING_AT, RX_RING * DESC);
            self.shared.rx_given.store(self.rx_given, Ordering::Release);
            self.regs.rx_look();
        }
        if self.tx_given != tx_given {
            self.mem.flush(TX_RING_AT, TX_RING * DESC);
            self.shared.tx_given.store(self.tx_given, Ordering::Release);
            self.regs.tx_look();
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
    /// The link as last told to the GMAC.
    pub link: Option<Link>,
    looked: Option<Instant>,
    /// Frames the GMAC said it sent badly.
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
        if self.rx_taken != given {
            self.mem.flush(RX_RING_AT, RX_RING * DESC);
        }
        while self.rx_taken != given {
            let status = self.mem.get(Mem::rx_desc(self.rx_taken) + D_STATUS);
            if status & OWN != 0 {
                break;
            }
            fence(Ordering::SeqCst);
            let slot =
                self.shared.rx_slots[self.rx_taken as usize % RX_RING].load(Ordering::Relaxed);
            let len = rx_len(status).unwrap_or(0);
            if len > 0 {
                // What the caches may have fetched meanwhile, gone.
                self.mem.flush(Mem::rx_buf(slot), len);
            }
            out[n] = Msg {
                op: OP_RX,
                slot,
                len: len as u32,
                off: 0,
            };
            n += 1;
            self.rx_taken = self.rx_taken.wrapping_add(1);
        }
        let given = self.shared.tx_given.load(Ordering::Acquire);
        if self.tx_taken != given {
            self.mem.flush(TX_RING_AT, TX_RING * DESC);
        }
        while self.tx_taken != given {
            let status = self.mem.get(Mem::tx_desc(self.tx_taken) + D_STATUS);
            if status & OWN != 0 {
                break;
            }
            if status & TX_ERRORS != 0 {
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

    /// Look at the PHY, and tell the GMAC when the link changed.
    pub fn refresh_link(&mut self) -> Option<Link> {
        self.looked = Some(Instant::now());
        let now = read_link_with(|reg| self.regs.mdio_read(self.phy, reg)).unwrap_or_else(|e| {
            println!("sunxi-gmac: the PHY at {}: {e}", self.phy);
            None
        });
        if now != self.link {
            match now {
                Some(link) => {
                    self.regs.adjust_link(link);
                    let duplex = if link.full_duplex { "full" } else { "half" };
                    println!("sunxi-gmac: link up, {} Mb/s {duplex} duplex", link.mbps);
                }
                None => println!("sunxi-gmac: link down"),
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

    /// What the GMAC raised, read when the card's thread woke: a transmit
    /// DMA that stopped on an underflow is told to look again.
    pub fn saw(&mut self, causes: u32) {
        if causes & TX_UNF_INT != 0 {
            println!("sunxi-gmac: the transmit DMA ran short (underflow); restarting it");
            self.regs.tx_look();
        }
    }
}

/// Sleep until the card's interrupt, or for [`LINK_LOOK`] while the link
/// is down, and read (and clear) what it raised: `Ok(0)` when the time ran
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
    /// The DMA memory: the rings' pages, then the window ([`WIN_AT`]).
    pub dma: Dma,
}

/// Claim GMAC `index` and bring it up, as [`crate::macb::drive`].
pub fn drive(index: usize) -> Result<Driven, crate::net::NoCard> {
    use crate::net::NoCard;
    let other = |e: String| NoCard::Other(e);
    let claim = match claim::claim(claim::KIND_SUNXI_GMAC, index, 300) {
        Ok(claim) => claim,
        Err(Status::NO_GATEWAY) => return Err(NoCard::NoGateway),
        Err(e) => {
            return Err(other(format!(
                "claim (a D1's GMAC in the devicetree and no ugmac=kernel): {e}"
            )))
        }
    };
    if !claim.mmio || (claim.size as usize) < WINDOW {
        return Err(other(format!(
            "not a GMAC's registers: {} bytes",
            claim.size
        )));
    }
    let facts = Facts::from_words(claim.facts);
    let base = claim.map_regs().map_err(other)?;
    let dma = Dma::new_synced(claim.bti, DMA_SIZE).map_err(other)?;
    // SAFETY: the claimed card's window, mapped for good, WINDOW bytes at
    // least (checked above).
    let regs = unsafe { Regs::new(base) };
    let mem = Mem {
        ptr: dma.ptr,
        daddr: dma.daddr,
        caches: dma.caches,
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

/// Reset the GMAC and bring it up: the PHY found and negotiating, the
/// rings in `mem`, every receive slot given, receiving and sending on with
/// the interrupts of [`IRQ_WANTED`].
pub fn bring_up(regs: Regs, mem: Mem, facts: Facts) -> Result<(Giver, Taker, [u8; 6]), String> {
    if mem.daddr + DMA_SIZE as u64 > 1 << 32 {
        return Err(format!(
            "DMA memory at {:#x} is above 4 GiB, where the GMAC does not reach",
            mem.daddr
        ));
    }
    let mac = facts.mac.filter(mac_is_usable).unwrap_or(MAC_FALLBACK);
    regs.soft_reset()?;
    regs.configure();
    regs.write_mac(&mac);
    regs.receive_all();
    let phy = regs.phy_scan().ok_or("no PHY answers on the MDIO bus")?;
    let id = regs.phy_id(phy)?;
    println!("sunxi-gmac: PHY {id:#010x} at {phy}");
    if let Err(e) = regs.phy_up(phy) {
        println!("sunxi-gmac: the PHY: {e}");
    }

    let (giver, mut taker) = sides(regs, mem, phy);
    regs.write(RX_DESC_LIST, mem.daddr_of(RX_RING_AT));
    regs.write(TX_DESC_LIST, mem.daddr_of(TX_RING_AT));
    regs.modify(RX_CTL1, 0, CTL1_DMA_EN);
    regs.modify(TX_CTL1, 0, CTL1_DMA_EN);
    regs.modify(TX_CTL0, 0, CTL0_EN);
    regs.modify(RX_CTL0, 0, CTL0_EN);
    taker.refresh_link();
    regs.causes_of(!0);
    regs.write(INT_EN, IRQ_WANTED);
    regs.rx_look();
    Ok((giver, taker, mac))
}

/// The two sides of new rings in `mem`: every descriptor chained to the
/// next, the transmit ones the driver's, every receive slot given.
pub fn sides(regs: Regs, mem: Mem, phy: u8) -> (Giver, Taker) {
    let shared = Arc::new(Shared {
        rx_slots: (0..RX_RING).map(|_| AtomicU32::new(0)).collect(),
        tx_slots: (0..TX_RING).map(|_| AtomicU32::new(0)).collect(),
        rx_given: AtomicU32::new(0),
        tx_given: AtomicU32::new(0),
    });
    for i in 0..TX_RING as u32 {
        let d = Mem::tx_desc(i);
        mem.put(d + D_STATUS, 0);
        mem.put(d + D_CTRL, CTRL_CHAIN);
        mem.put(d + D_BUF, 0);
        mem.put(d + D_NEXT, mem.daddr_of(Mem::tx_desc(i + 1)));
    }
    for i in 0..RX_RING as u32 {
        mem.put(Mem::rx_desc(i) + D_NEXT, mem.daddr_of(Mem::rx_desc(i + 1)));
    }
    let mut giver = Giver {
        regs,
        mem,
        shared: shared.clone(),
        rx_given: 0,
        tx_given: 0,
    };
    for slot in 0..RX_RING as u32 {
        giver.arm_rx(slot, slot);
    }
    giver.rx_given = RX_RING as u32;
    shared.rx_given.store(giver.rx_given, Ordering::Release);
    mem.flush(0, WIN_AT);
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
