//! Broadcom's GENET v5, the gigabit Ethernet of the BCM2711 (the Raspberry
//! Pi 4), that the boot left to userspace (`genet@0`, unless
//! `ugenet=kernel`), driven by the network stack that runs as a process
//! (`tools/eclipse-netstack`, `card=genet`), as it drives an e1000e
//! ([`crate::e1000e`]) or a PCnet ([`crate::pcnet`]).
//!
//! The register map and the bring-up are the kernel driver's
//! (`drivers/src/net/genet.rs` and `genet/rings.rs`, which say where they
//! come from: there is no public datasheet), and so are the decisions
//! written there; this is the same chip reached from a process. What is
//! different is the rings:
//!
//! - The descriptors are in the register window (0x2000 for receiving,
//!   0x4000 for sending), so writing one is writing a register; only the
//!   buffers they point at are DMA memory. That memory is the stack's
//!   window of slots, mapped uncached ([`Dma::new_uncached`]): the GENET does
//!   not snoop the caches, and the kernel's driver had its buffers uncached
//!   too.
//! - The default queue (16) is given [`RX_RING`] receive descriptors, as many
//!   as there are receive slots, and [`TX_RING`] transmit ones. The MAC
//!   fills receive descriptors from the consumer index on, a ring's worth:
//!   so every descriptor in the ring has a slot, and the consumer index
//!   moves only when a slot the stack gives back is put in the descriptor
//!   of the oldest frame it has taken ([`Giver::give`]). Taking a frame
//!   ([`Taker::collect`]) moves nothing the MAC sees.
//! - The indices are 16-bit counters, which wrap at 0x10000, a multiple of
//!   both rings' sizes, and the high half of the receive producer index is
//!   a count of frames dropped, not part of it.
//!
//! The MAC's interrupt (the first line of the node, a level on the GIC) is
//! the receive and transmit DMA's and the link's; a link that comes up with
//! no interrupt for it is found by looking at the PHY once a second while it
//! is down ([`LINK_LOOK`]).
//!
//! Not tried on a Raspberry Pi 4 yet: the kernel's driver of the same chip
//! is, and `ugenet=kernel` gives it back.

use core::sync::atomic::{fence, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::claim::{self, Dma};
use crate::net::{Msg, BUF_SIZE, FRAME_MAX, OP_RX, OP_TX, RX_BUFS, TX_BUFS, TX_HEADROOM};
use crate::zx::{Handle, Status};
use crate::PAGE;

// ---------------------------------------------------------------------------
// The register map (as `drivers/src/net/genet.rs` has it)
// ---------------------------------------------------------------------------

const SYS_REV_CTRL: usize = 0x0000;
const SYS_PORT_CTRL: usize = 0x0004;
const SYS_RBUF_FLUSH_CTRL: usize = 0x0008;
const PORT_MODE_EXT_GPHY: u32 = 3;

const EXT_RGMII_OOB_CTRL: usize = 0x0080 + 0x0C;
const RGMII_LINK: u32 = 1 << 4;
const OOB_DISABLE: u32 = 1 << 5;
const RGMII_MODE_EN: u32 = 1 << 6;
const ID_MODE_DIS: u32 = 1 << 16;

const INTRL2_0: usize = 0x0200;
const INTRL2_1: usize = 0x0240;
const INTRL2_CPU_STAT: usize = 0x00;
const INTRL2_CPU_CLEAR: usize = 0x08;
const INTRL2_CPU_MASK_STATUS: usize = 0x0C;
const INTRL2_CPU_MASK_SET: usize = 0x10;
const INTRL2_CPU_MASK_CLEAR: usize = 0x14;
pub const IRQ_LINK_UP: u32 = 1 << 4;
pub const IRQ_LINK_DOWN: u32 = 1 << 5;
pub const IRQ_LINK_EVENT: u32 = IRQ_LINK_UP | IRQ_LINK_DOWN;
pub const IRQ_RXDMA_DONE: u32 = 1 << 13;
pub const IRQ_TXDMA_DONE: u32 = 1 << 16;
/// What the stack wakes for: a frame in, a frame out, the link.
pub const IRQ_WANTED: u32 = IRQ_RXDMA_DONE | IRQ_TXDMA_DONE | IRQ_LINK_EVENT;

const RBUF_CTRL: usize = 0x0300;
const RBUF_ALIGN_2B: u32 = 1 << 1;
const RBUF_TBUF_SIZE_CTRL: usize = 0x0300 + 0xB4;

const UMAC_CMD: usize = 0x0808;
const UMAC_MAC0: usize = 0x080C;
const UMAC_MAC1: usize = 0x0810;
const UMAC_MAX_FRAME_LEN: usize = 0x0814;
const UMAC_TX_FLUSH: usize = 0x0B34;
const UMAC_MIB_CTRL: usize = 0x0D80;
const UMAC_MDIO_CMD: usize = 0x0E14;
const CMD_TX_EN: u32 = 1 << 0;
const CMD_RX_EN: u32 = 1 << 1;
const CMD_SPEED_SHIFT: u32 = 2;
const CMD_SPEED_MASK: u32 = 3;
const CMD_HD_EN: u32 = 1 << 10;
const CMD_SW_RESET: u32 = 1 << 13;
const CMD_LCL_LOOP_EN: u32 = 1 << 15;
const MIB_RESET_ALL: u32 = 0b111;
const MDIO_START_BUSY: u32 = 1 << 29;
const MDIO_READ_FAIL: u32 = 1 << 28;
const MDIO_RD: u32 = 2 << 26;
const MDIO_WR: u32 = 1 << 26;
const MDIO_PMD_SHIFT: u32 = 21;
const MDIO_REG_SHIFT: u32 = 16;
/// 20 ms: a transaction at 2.5 MHz takes tens of microseconds.
const MDIO_TIMEOUT: Duration = Duration::from_millis(20);
/// 1500 bytes, the Ethernet header, a VLAN tag, a Broadcom tag, the FCS and
/// padding.
const MAX_FRAME_LEN: u32 = 1536;
/// The only generation this drives.
const VERSION_SUPPORTED: u8 = 5;

// The rings.
const RX_DESCS: usize = 0x2000;
const TX_DESCS: usize = 0x4000;
const TOTAL_DESCS: usize = 256;
const DESC_SIZE: usize = 12;
const DESC_LENGTH_STATUS: usize = 0x00;
const DESC_ADDRESS_LO: usize = 0x04;
const DESC_ADDRESS_HI: usize = 0x08;
const DEFAULT_Q: usize = 16;
const RING_REGS: usize = 0x40;
const RDMA_REGS: usize = RX_DESCS + TOTAL_DESCS * DESC_SIZE;
const TDMA_REGS: usize = TX_DESCS + TOTAL_DESCS * DESC_SIZE;
const RDMA_RING: usize = RDMA_REGS + DEFAULT_Q * RING_REGS;
const TDMA_RING: usize = TDMA_REGS + DEFAULT_Q * RING_REGS;
const RDMA_DMA: usize = RDMA_REGS + RING_REGS * (DEFAULT_Q + 1);
const TDMA_DMA: usize = TDMA_REGS + RING_REGS * (DEFAULT_Q + 1);
const RING_WRITE_PTR: usize = 0x00;
const RDMA_PROD_INDEX: usize = RDMA_RING + 0x08;
const RDMA_CONS_INDEX: usize = RDMA_RING + 0x0C;
const TDMA_CONS_INDEX: usize = TDMA_RING + 0x08;
const TDMA_PROD_INDEX: usize = TDMA_RING + 0x0C;
const RING_BUF_SIZE: usize = 0x10;
const RING_START_ADDR: usize = 0x14;
const RING_END_ADDR: usize = 0x1C;
const RING_MBUF_DONE_THRESH: usize = 0x24;
const RDMA_XON_XOFF_THRESH: usize = RDMA_RING + 0x28;
const TDMA_FLOW_PERIOD: usize = TDMA_RING + 0x28;
const RING_READ_PTR: usize = 0x2C;
const DMA_RING_CFG: usize = 0x00;
const DMA_CTRL: usize = 0x04;
const DMA_SCB_BURST_SIZE: usize = 0x0C;
const DMA_EN: u32 = 1;
const DMA_RING_BUF_EN_SHIFT: u32 = 1;
const DMA_MAX_BURST_LENGTH: u32 = 0x8;
const BUFLENGTH_SHIFT: u32 = 16;
const BUFLENGTH_MASK: u32 = 0x0FFF;
const RING_SIZE_SHIFT: u32 = 16;
const D_OWN: u32 = 0x8000;
const D_EOP: u32 = 0x4000;
const D_SOP: u32 = 0x2000;
const D_TX_APPEND_CRC: u32 = 0x0040;
const D_TX_QTAG_ALL: u32 = 0x3F << 7;
/// Too long, odd nibble, RX_ER, bad CRC, overflow: a frame the MAC says is
/// bad. Not broadcast (0x40) or multicast (0x20), which are frames.
pub const D_RX_ERRORS: u32 = 0x1F;
/// The two bytes the MAC puts before a frame (`RBUF_ALIGN_2B`), counted in
/// the length its descriptor gives.
pub const RX_OFFSET: usize = 2;
const INDEX_MASK: u32 = 0xFFFF;
const _: () = assert!(TDMA_DMA + DMA_SCB_BURST_SIZE < WINDOW);

/// The register window the driver needs: 64 KiB, the descriptors in it.
pub const WINDOW: usize = 0x1_0000;

/// Receive descriptors in the default queue: one per receive slot, all of
/// them the MAC's to fill (see the module).
pub const RX_RING: usize = RX_BUFS;
/// Transmit descriptors: more than there are transmit slots, so the ring is
/// never full.
pub const TX_RING: usize = 2 * TX_BUFS;
const _: () = assert!(RX_RING + TX_RING <= TOTAL_DESCS);
const _: () = assert!(0x1_0000 % RX_RING == 0 && 0x1_0000 % TX_RING == 0);
const _: () = assert!(BUF_SIZE >= MAX_FRAME_LEN as usize + RX_OFFSET);

/// The DMA memory: the window of slots and nothing else, the descriptors
/// being registers.
pub const WIN_AT: usize = 0;
pub const WIN_SIZE: usize = (RX_BUFS + TX_BUFS) * BUF_SIZE;
pub const DMA_SIZE: usize = WIN_SIZE;
const _: () = assert!(DMA_SIZE.is_multiple_of(PAGE));

/// How often a link that is down is looked at, for a PHY whose coming up
/// raises nothing.
pub const LINK_LOOK: Duration = Duration::from_secs(1);

/// A made-up local address, for a board whose firmware left none.
const MAC_FALLBACK: [u8; 6] = [0x02, 0x00, 0x5E, 0x00, 0x53, 0x01];

// ---------------------------------------------------------------------------
// What the devicetree says
// ---------------------------------------------------------------------------

/// What the kernel read in the devicetree for the driver, as the claim
/// hands it over (`zcore_drivers::user::genet_facts`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Facts {
    /// The board's address (`local-mac-address`), when the tree has one.
    pub mac: Option<[u8; 6]>,
    /// The PHY's address on the MDIO bus, when the tree names it.
    pub phy: Option<u8>,
    /// Whether the board puts in the RGMII delay, not the MAC.
    pub id_mode_dis: bool,
}

impl Facts {
    pub fn from_words(w: [u64; 2]) -> Facts {
        let mac = (w[0] & 1 << 48 != 0).then(|| {
            let b = w[0].to_be_bytes();
            [b[2], b[3], b[4], b[5], b[6], b[7]]
        });
        let phy = w[1] as u8;
        Facts {
            mac,
            phy: (phy < 32).then_some(phy),
            id_mode_dis: w[1] & 1 << 8 != 0,
        }
    }
}

/// Whether an address can be the card's: not all zeros, not all ones, not
/// a group address.
pub fn mac_is_usable(mac: &[u8; 6]) -> bool {
    *mac != [0; 6] && *mac != [0xff; 6] && mac[0] & 1 == 0
}

/// The address to use: the tree's, else what the firmware left in the MAC,
/// else a made-up one.
pub fn pick_mac(tree: Option<[u8; 6]>, board: [u8; 6]) -> [u8; 6] {
    match tree {
        Some(mac) if mac_is_usable(&mac) => mac,
        _ if mac_is_usable(&board) => board,
        _ => MAC_FALLBACK,
    }
}

// ---------------------------------------------------------------------------
// The PHY's registers (IEEE 802.3 clause 22)
// ---------------------------------------------------------------------------

pub const MII_BMCR: u32 = 0x00;
pub const MII_BMSR: u32 = 0x01;
pub const MII_PHYSID1: u32 = 0x02;
pub const MII_PHYSID2: u32 = 0x03;
pub const MII_ADVERTISE: u32 = 0x04;
pub const MII_LPA: u32 = 0x05;
pub const MII_CTRL1000: u32 = 0x09;
pub const MII_STAT1000: u32 = 0x0a;
const BMCR_ANRESTART: u16 = 0x0200;
const BMCR_ANENABLE: u16 = 0x1000;
pub const BMSR_LSTATUS: u16 = 0x0004;
pub const BMSR_ANEGCOMPLETE: u16 = 0x0020;
pub const ADVERTISE_10FULL: u16 = 0x0040;
pub const ADVERTISE_100HALF: u16 = 0x0080;
pub const ADVERTISE_100FULL: u16 = 0x0100;
pub const ADVERTISE_1000HALF: u16 = 0x0100;
pub const ADVERTISE_1000FULL: u16 = 0x0200;
pub const LPA_10FULL: u16 = 0x0040;
pub const LPA_100HALF: u16 = 0x0080;
pub const LPA_100FULL: u16 = 0x0100;
pub const LPA_1000HALF: u16 = 0x0400;
pub const LPA_1000FULL: u16 = 0x0800;

/// What the PHY negotiated: Mb/s and full duplex, or `None` when the link
/// is down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Link {
    pub mbps: u32,
    pub full_duplex: bool,
}

/// The fastest mode both ends offer, from the four registers that say:
/// `CTRL1000`, `STAT1000`, `ADVERTISE`, `LPA` (as `net::mii::negotiated`).
pub fn negotiated(ctrl1000: u16, stat1000: u16, advertise: u16, lpa: u16) -> Link {
    let (mbps, full_duplex) = if ctrl1000 & ADVERTISE_1000FULL != 0 && stat1000 & LPA_1000FULL != 0
    {
        (1000, true)
    } else if ctrl1000 & ADVERTISE_1000HALF != 0 && stat1000 & LPA_1000HALF != 0 {
        (1000, false)
    } else if advertise & ADVERTISE_100FULL != 0 && lpa & LPA_100FULL != 0 {
        (100, true)
    } else if advertise & ADVERTISE_100HALF != 0 && lpa & LPA_100HALF != 0 {
        (100, false)
    } else if advertise & ADVERTISE_10FULL != 0 && lpa & LPA_10FULL != 0 {
        (10, true)
    } else {
        (10, false)
    };
    Link { mbps, full_duplex }
}

/// The link, through `read` of a PHY register: `BMSR` twice (its link bit
/// latches low), then what was negotiated.
pub fn read_link_with<E>(mut read: impl FnMut(u32) -> Result<u16, E>) -> Result<Option<Link>, E> {
    let _ = read(MII_BMSR)?;
    let bmsr = read(MII_BMSR)?;
    if bmsr & BMSR_LSTATUS == 0 || bmsr & BMSR_ANEGCOMPLETE == 0 {
        return Ok(None);
    }
    Ok(Some(negotiated(
        read(MII_CTRL1000)?,
        read(MII_STAT1000)?,
        read(MII_ADVERTISE)?,
        read(MII_LPA)?,
    )))
}

/// Whether a PHY answers at an address: an absent one reads all zeros or
/// all ones.
pub fn phy_id_is_present(id: u32) -> bool {
    id != 0 && id != 0xFFFF_FFFF && id != 0x0000_FFFF && id != 0xFFFF_0000
}

/// The `SPEED` field of `UMAC_CMD` for a link.
pub fn umac_speed(mbps: u32) -> u32 {
    match mbps {
        1000 => 2,
        100 => 1,
        _ => 0,
    }
}

/// The MAC's generation from `SYS_REV_CTRL`: the silicon numbers 6, 5 and
/// 0 what the drivers call v5, v4 and v1.
pub fn hw_version(rev: u32) -> u8 {
    match ((rev >> 24) & 0x0F) as u8 {
        6 => 5,
        5 => 4,
        0 => 1,
        other => other,
    }
}

// ---------------------------------------------------------------------------
// The register window
// ---------------------------------------------------------------------------

/// The MAC's registers. Shared by the two sides and the link: each access is
/// one word, and what has to be one side's (a ring's indices) is.
#[derive(Clone, Copy)]
pub struct Regs {
    base: *mut u8,
}

// SAFETY: a window of device registers, reached a word at a time.
unsafe impl Send for Regs {}
unsafe impl Sync for Regs {}

/// Why a PHY could not be read or written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MdioError {
    /// The MAC did not finish the transaction.
    Timeout,
    /// The PHY did not answer.
    NoAnswer,
}

impl Regs {
    /// # Safety
    /// `base` is the GENET's register window, [`WINDOW`] bytes mapped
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

    pub fn version(&self) -> u8 {
        hw_version(self.read(SYS_REV_CTRL))
    }

    /// The UMAC's reset, in the order the silicon takes it (see the kernel
    /// driver's `reset_umac`).
    pub fn reset_umac(&self) {
        let v = self.read(SYS_RBUF_FLUSH_CTRL);
        self.write(SYS_RBUF_FLUSH_CTRL, v | 1 << 1);
        pause_us(10);
        self.write(SYS_RBUF_FLUSH_CTRL, v & !(1 << 1));
        pause_us(10);
        self.write(SYS_RBUF_FLUSH_CTRL, 0);
        pause_us(10);
        self.write(UMAC_CMD, 0);
        self.write(UMAC_CMD, CMD_SW_RESET | CMD_LCL_LOOP_EN);
        pause_us(2);
        self.write(UMAC_CMD, 0);
        self.write(UMAC_MIB_CTRL, MIB_RESET_ALL);
        self.write(UMAC_MIB_CTRL, 0);
        self.write(UMAC_MAX_FRAME_LEN, MAX_FRAME_LEN);
        self.modify(RBUF_CTRL, 0, RBUF_ALIGN_2B);
        self.write(RBUF_TBUF_SIZE_CTRL, 1);
    }

    fn flush_tx(&self) {
        self.write(UMAC_TX_FLUSH, 1);
        pause_us(10);
        self.write(UMAC_TX_FLUSH, 0);
    }

    pub fn read_mac(&self) -> [u8; 6] {
        let hi = self.read(UMAC_MAC0).to_be_bytes();
        let lo = self.read(UMAC_MAC1).to_be_bytes();
        [hi[0], hi[1], hi[2], hi[3], lo[2], lo[3]]
    }

    pub fn write_mac(&self, mac: &[u8; 6]) {
        self.write(
            UMAC_MAC0,
            u32::from_be_bytes([mac[0], mac[1], mac[2], mac[3]]),
        );
        self.write(UMAC_MAC1, u32::from_be_bytes([0, 0, mac[4], mac[5]]));
    }

    fn mdio_run(&self, cmd: u32) -> Result<u32, MdioError> {
        self.write(UMAC_MDIO_CMD, cmd);
        self.modify(UMAC_MDIO_CMD, 0, MDIO_START_BUSY);
        let since = Instant::now();
        loop {
            let v = self.read(UMAC_MDIO_CMD);
            if v & MDIO_START_BUSY == 0 {
                return Ok(v);
            }
            if since.elapsed() >= MDIO_TIMEOUT {
                return Err(MdioError::Timeout);
            }
            std::hint::spin_loop();
        }
    }

    pub fn mdio_read(&self, phy: u8, reg: u32) -> Result<u16, MdioError> {
        let cmd = MDIO_RD | (phy as u32 & 0x1F) << MDIO_PMD_SHIFT | (reg & 0x1F) << MDIO_REG_SHIFT;
        let done = self.mdio_run(cmd)?;
        if done & MDIO_READ_FAIL != 0 {
            return Err(MdioError::NoAnswer);
        }
        Ok(done as u16)
    }

    pub fn mdio_write(&self, phy: u8, reg: u32, v: u16) -> Result<(), MdioError> {
        let cmd = MDIO_WR
            | (phy as u32 & 0x1F) << MDIO_PMD_SHIFT
            | (reg & 0x1F) << MDIO_REG_SHIFT
            | v as u32;
        self.mdio_run(cmd).map(|_| ())
    }

    pub fn phy_id(&self, phy: u8) -> Result<u32, MdioError> {
        let hi = self.mdio_read(phy, MII_PHYSID1)? as u32;
        Ok(hi << 16 | self.mdio_read(phy, MII_PHYSID2)? as u32)
    }

    /// The first address on the bus a PHY answers at.
    pub fn phy_scan(&self) -> Option<u8> {
        (0..32u8).find(|&phy| self.phy_id(phy).is_ok_and(phy_id_is_present))
    }

    pub fn link(&self, phy: u8) -> Result<Option<Link>, MdioError> {
        read_link_with(|reg| self.mdio_read(phy, reg))
    }

    /// Tell the MAC what the PHY negotiated, with the MAC running: the
    /// speed and duplex bits of `UMAC_CMD` changed and nothing else.
    pub fn adjust_link(&self, link: Link, id_mode_dis: bool) {
        self.modify(
            EXT_RGMII_OOB_CTRL,
            OOB_DISABLE,
            RGMII_LINK | RGMII_MODE_EN | if id_mode_dis { ID_MODE_DIS } else { 0 },
        );
        self.modify(
            UMAC_CMD,
            CMD_SPEED_MASK << CMD_SPEED_SHIFT | CMD_HD_EN,
            umac_speed(link.mbps) << CMD_SPEED_SHIFT | if link.full_duplex { 0 } else { CMD_HD_EN },
        );
    }

    pub fn irq_disable_all(&self) {
        for block in [INTRL2_0, INTRL2_1] {
            self.write(block + INTRL2_CPU_MASK_SET, u32::MAX);
            self.write(block + INTRL2_CPU_CLEAR, u32::MAX);
        }
    }

    pub fn irq_unmask(&self, bits: u32) {
        self.write(INTRL2_0 + INTRL2_CPU_MASK_CLEAR, bits);
    }

    /// What is raised and not masked, answered: the line goes down.
    pub fn causes(&self) -> u32 {
        let stat =
            self.read(INTRL2_0 + INTRL2_CPU_STAT) & !self.read(INTRL2_0 + INTRL2_CPU_MASK_STATUS);
        if stat != 0 {
            self.write(INTRL2_0 + INTRL2_CPU_CLEAR, stat);
        }
        stat
    }

    /// Frames the MAC dropped for want of a descriptor: the high half of
    /// the receive producer index, a free counter.
    pub fn rx_dropped(&self) -> u32 {
        self.read(RDMA_PROD_INDEX) >> 16
    }
}

fn pause_us(us: u64) {
    std::thread::sleep(Duration::from_micros(us));
}

// ---------------------------------------------------------------------------
// The rings
// ---------------------------------------------------------------------------

/// The descriptor of index `i` of a ring of `n`, from `base`.
fn desc(base: usize, i: u32, n: usize) -> usize {
    base + (i as usize % n) * DESC_SIZE
}

/// A receive descriptor's status word, as the MAC leaves it for a frame:
/// the frame's length, the [`RX_OFFSET`] bytes before it out, or `None`
/// for one not to pass on (marked bad, or of a length that cannot be).
pub fn rx_len(status: u32) -> Option<usize> {
    if status & D_RX_ERRORS != 0 {
        return None;
    }
    let declared = ((status >> BUFLENGTH_SHIFT) & BUFLENGTH_MASK) as usize;
    // The FCS is not in it: the UMAC strips it (`CRC_FWD` is off). A frame
    // longer than the stack takes (one with a VLAN tag) is not passed on.
    if declared <= RX_OFFSET || declared - RX_OFFSET > FRAME_MAX {
        return None;
    }
    Some(declared - RX_OFFSET)
}

/// A transmit descriptor's status word for a frame of `len` bytes.
pub fn tx_status(len: usize) -> u32 {
    (len as u32) << BUFLENGTH_SHIFT | D_TX_QTAG_ALL | D_TX_APPEND_CRC | D_SOP | D_EOP
}

/// The slot each descriptor holds, by its place in the ring: written by the
/// giver, read by the taker after the MAC has moved past it.
type Slots = Arc<Vec<AtomicU32>>;

fn slots(n: usize) -> Slots {
    Arc::new((0..n).map(|_| AtomicU32::new(0)).collect())
}

/// The side that gives the card what the stack has for it: receive slots
/// back and frames to send.
pub struct Giver {
    regs: Regs,
    daddr: u64,
    rx_slots: Slots,
    tx_slots: Slots,
    /// The receive consumer index: the oldest frame taken whose descriptor
    /// has not had a slot back.
    rx_cons: u32,
    /// The transmit producer index.
    tx_prod: u32,
}

impl Giver {
    fn rx_daddr(&self, slot: u32) -> u64 {
        self.daddr + (WIN_AT + slot as usize * BUF_SIZE) as u64
    }

    fn tx_daddr(&self, slot: u32) -> u64 {
        self.daddr + (WIN_AT + (RX_BUFS + slot as usize) * BUF_SIZE + TX_HEADROOM) as u64
    }

    fn point(&self, d: usize, daddr: u64, status: u32) {
        self.regs.write(d + DESC_ADDRESS_LO, daddr as u32);
        self.regs.write(d + DESC_ADDRESS_HI, (daddr >> 32) as u32);
        self.regs.write(d + DESC_LENGTH_STATUS, status);
    }

    /// Put receive slot `slot` in the descriptor of index `i`, the MAC's to
    /// fill once the consumer index says so.
    fn arm_rx(&self, i: u32, slot: u32) {
        self.rx_slots[i as usize % RX_RING].store(slot, Ordering::Release);
        let d = desc(RX_DESCS, i, RX_RING);
        self.point(
            d,
            self.rx_daddr(slot),
            (BUF_SIZE as u32) << BUFLENGTH_SHIFT | D_OWN,
        );
    }

    /// Give the card what `msgs` ask: receive slots read, each put in the
    /// descriptor of the oldest frame taken, and frames to send, and the MAC
    /// told once. The message that means nothing, if there is one, ends it,
    /// with what came before it given.
    pub fn give(&mut self, msgs: &[Msg]) -> Result<(), Msg> {
        let (rx_cons, tx_prod) = (self.rx_cons, self.tx_prod);
        let mut bad = None;
        for m in msgs {
            match crate::net::ask(m) {
                Some(crate::net::Ask::Refill(slot)) => {
                    self.arm_rx(self.rx_cons, slot as u32);
                    self.rx_cons = self.rx_cons.wrapping_add(1) & INDEX_MASK;
                }
                Some(crate::net::Ask::Send(slot, len)) if len > 0 => {
                    let i = self.tx_prod;
                    self.tx_slots[i as usize % TX_RING].store(slot as u32, Ordering::Release);
                    let d = desc(TX_DESCS, i, TX_RING);
                    self.point(d, self.tx_daddr(slot as u32), tx_status(len as usize));
                    self.tx_prod = i.wrapping_add(1) & INDEX_MASK;
                }
                _ => {
                    bad = Some(*m);
                    break;
                }
            }
        }
        // The descriptors before the indices that hand them over: the
        // slots' bytes are uncached, the descriptors registers.
        fence(Ordering::SeqCst);
        if self.rx_cons != rx_cons {
            self.regs.write(RDMA_CONS_INDEX, self.rx_cons);
        }
        if self.tx_prod != tx_prod {
            self.regs.write(TDMA_PROD_INDEX, self.tx_prod);
        }
        bad.map_or(Ok(()), Err)
    }
}

/// The side that takes what the card has done: frames received, transmit
/// slots done with. The card's thread.
pub struct Taker {
    regs: Regs,
    rx_slots: Slots,
    tx_slots: Slots,
    /// The next receive index to look at.
    rx_seen: u32,
    /// The next transmit index whose slot has not come back.
    tx_done: u32,
    pub phy: u8,
    pub id_mode_dis: bool,
    /// The link as last told to the MAC.
    pub link: Option<Link>,
}

impl Taker {
    /// What the card has done since the last look, as the messages that
    /// tell the stack: how many. A frame not to pass on comes as an empty
    /// one, which the stack gives back like any other.
    pub fn collect(&mut self, out: &mut [Msg]) -> usize {
        assert!(out.len() >= RX_BUFS + TX_BUFS);
        let mut n = 0;
        let prod = self.regs.read(RDMA_PROD_INDEX) & INDEX_MASK;
        fence(Ordering::SeqCst);
        // At most a ring's worth: more would be a counter that is not one.
        while self.rx_seen != prod && n < RX_RING {
            let i = self.rx_seen;
            let status = self
                .regs
                .read(desc(RX_DESCS, i, RX_RING) + DESC_LENGTH_STATUS);
            let slot = self.rx_slots[i as usize % RX_RING].load(Ordering::Acquire);
            let (len, off) = match rx_len(status) {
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
            self.rx_seen = i.wrapping_add(1) & INDEX_MASK;
        }
        let cons = self.regs.read(TDMA_CONS_INDEX) & INDEX_MASK;
        let mut sent = 0;
        while self.tx_done != cons && sent < TX_RING && n < out.len() {
            sent += 1;
            let i = self.tx_done;
            out[n] = Msg {
                op: OP_TX,
                slot: self.tx_slots[i as usize % TX_RING].load(Ordering::Acquire),
                len: 0,
                off: 0,
            };
            n += 1;
            self.tx_done = i.wrapping_add(1) & INDEX_MASK;
        }
        n
    }

    pub fn regs(&self) -> &Regs {
        &self.regs
    }

    /// Look at the PHY, and tell the MAC when the link changed. What it is
    /// now.
    pub fn refresh_link(&mut self) -> Option<Link> {
        let now = match self.regs.link(self.phy) {
            Ok(link) => link,
            Err(e) => {
                println!("genet: the PHY at {} does not answer: {e:?}", self.phy);
                None
            }
        };
        if now != self.link {
            match now {
                Some(link) => {
                    self.regs.adjust_link(link, self.id_mode_dis);
                    let duplex = if link.full_duplex { "full" } else { "half" };
                    println!("genet: link up, {} Mb/s {duplex} duplex", link.mbps);
                }
                None => println!("genet: link down"),
            }
            self.link = now;
        }
        now
    }

    /// What the MAC raised, read when the card's thread woke.
    pub fn saw(&mut self, causes: u32) {
        if causes & IRQ_LINK_EVENT != 0 {
            self.refresh_link();
        }
    }
}

/// Sleep until the card's interrupt, or for [`LINK_LOOK`] while the link
/// is down, and read (and answer) what it raised: `Ok(0)` when the time
/// ran out.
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
    /// The card's interrupt to sleep on, or `None` where there is none and
    /// the card has to be looked at.
    pub interrupt: Option<Handle>,
    pub mac: [u8; 6],
    /// The DMA memory: the window of slots ([`WIN_AT`]).
    pub dma: Dma,
}

/// Claim GENET `index` and bring it up. The driver before this one may have
/// died a moment ago, and the kernel is resetting the card: three seconds
/// of patience.
pub fn drive(index: usize) -> Result<Driven, crate::net::NoCard> {
    use crate::net::NoCard;
    let other = |e: String| NoCard::Other(e);
    let claim = match claim::claim(claim::KIND_GENET, index, 300) {
        Ok(claim) => claim,
        Err(Status::NO_GATEWAY) => return Err(NoCard::NoGateway),
        Err(e) => {
            return Err(other(format!(
                "claim (a Raspberry Pi 4 booted without ugenet=kernel): {e}"
            )))
        }
    };
    if !claim.mmio || (claim.size as usize) < WINDOW {
        return Err(other(format!(
            "not a GENET's registers: {} bytes",
            claim.size
        )));
    }
    let facts = Facts::from_words(claim.facts);
    let base = claim.map_regs().map_err(other)?;
    let dma = Dma::new_uncached(claim.bti, DMA_SIZE).map_err(other)?;
    // SAFETY: the claimed card's window, mapped for good, WINDOW bytes at
    // least (checked above).
    let regs = unsafe { Regs::new(base) };
    let (giver, taker, mac) = bring_up(regs, dma.daddr, facts).map_err(other)?;
    Ok(Driven {
        giver,
        taker,
        interrupt: claim.interrupt,
        mac,
        dma,
    })
}

/// Reset the MAC and bring it up: the rings over the slots the card sees at
/// `daddr`, every receive slot given, the MAC started with the interrupts
/// of [`IRQ_WANTED`]. The two sides and the address.
pub fn bring_up(regs: Regs, daddr: u64, facts: Facts) -> Result<(Giver, Taker, [u8; 6]), String> {
    let version = regs.version();
    if version != VERSION_SUPPORTED {
        return Err(format!("a GENET v{version}: only the v5 is driven here"));
    }
    regs.irq_disable_all();
    let mac = pick_mac(facts.mac, regs.read_mac());
    if facts.mac.is_none_or(|m| !mac_is_usable(&m)) && mac == MAC_FALLBACK {
        println!("genet: no address from the tree or the firmware; using a made-up one");
    }
    regs.reset_umac();
    regs.write(SYS_PORT_CTRL, PORT_MODE_EXT_GPHY);
    regs.write_mac(&mac);
    let phy = match facts.phy {
        Some(phy) => phy,
        None => regs.phy_scan().ok_or("no PHY answers on the MDIO bus")?,
    };
    match regs.phy_id(phy) {
        Ok(id) => println!("genet: GENET v5, PHY {id:#010x} at {phy}"),
        Err(e) => return Err(format!("the PHY at {phy} does not answer: {e:?}")),
    }

    // The DMA off while the rings are set up, the transmit queue flushed.
    regs.modify(TDMA_DMA + DMA_CTRL, DMA_EN, 0);
    regs.modify(RDMA_DMA + DMA_CTRL, DMA_EN, 0);
    regs.flush_tx();

    // The receive queue: descriptors 0 to RX_RING. The producer index is
    // the MAC's, read only: the consumer is put where it is, and the first
    // descriptor is that index's.
    regs.write(RDMA_DMA + DMA_SCB_BURST_SIZE, DMA_MAX_BURST_LENGTH);
    regs.write(RDMA_RING + RING_START_ADDR, 0);
    regs.write(RDMA_RING + RING_READ_PTR, 0);
    regs.write(RDMA_RING + RING_WRITE_PTR, 0);
    regs.write(
        RDMA_RING + RING_END_ADDR,
        (RX_RING * DESC_SIZE / 4 - 1) as u32,
    );
    let rx_cons = regs.read(RDMA_PROD_INDEX) & INDEX_MASK;
    regs.write(RDMA_CONS_INDEX, rx_cons);
    regs.write(
        RDMA_RING + RING_BUF_SIZE,
        (RX_RING as u32) << RING_SIZE_SHIFT | BUF_SIZE as u32,
    );
    regs.write(RDMA_XON_XOFF_THRESH, 5 << 16 | (RX_RING >> 4) as u32);
    regs.write(RDMA_DMA + DMA_RING_CFG, 1 << DEFAULT_Q);

    // The transmit queue, from descriptor 0 of its block, the same way
    // round: the consumer is the MAC's.
    regs.write(TDMA_DMA + DMA_SCB_BURST_SIZE, DMA_MAX_BURST_LENGTH);
    regs.write(TDMA_RING + RING_START_ADDR, 0);
    regs.write(TDMA_RING + RING_READ_PTR, 0);
    regs.write(TDMA_RING + RING_WRITE_PTR, 0);
    regs.write(
        TDMA_RING + RING_END_ADDR,
        (TX_RING * DESC_SIZE / 4 - 1) as u32,
    );
    let tx_prod = regs.read(TDMA_CONS_INDEX) & INDEX_MASK;
    regs.write(TDMA_PROD_INDEX, tx_prod);
    regs.write(TDMA_RING + RING_MBUF_DONE_THRESH, 1);
    regs.write(TDMA_FLOW_PERIOD, 0);
    regs.write(
        TDMA_RING + RING_BUF_SIZE,
        (TX_RING as u32) << RING_SIZE_SHIFT | BUF_SIZE as u32,
    );
    regs.write(TDMA_DMA + DMA_RING_CFG, 1 << DEFAULT_Q);

    let (giver, mut taker) = sides(regs, daddr, rx_cons, tx_prod, phy, facts.id_mode_dis);

    let ctrl = 1 << (DEFAULT_Q as u32 + DMA_RING_BUF_EN_SHIFT) | DMA_EN;
    regs.write(TDMA_DMA + DMA_CTRL, ctrl);
    regs.modify(RDMA_DMA + DMA_CTRL, 0, ctrl);

    let bmcr = regs.mdio_read(phy, MII_BMCR).unwrap_or(0);
    if let Err(e) = regs.mdio_write(phy, MII_BMCR, bmcr | BMCR_ANENABLE | BMCR_ANRESTART) {
        println!("genet: the link could not be negotiated again: {e:?}");
    }
    taker.refresh_link();
    regs.modify(UMAC_CMD, 0, CMD_TX_EN | CMD_RX_EN);
    regs.irq_unmask(IRQ_WANTED);
    Ok((giver, taker, mac))
}

/// The two sides of rings whose indices are at `rx_cons` and `tx_prod`,
/// every receive slot in the ring: in the descriptors of the ring's worth
/// of indices from the consumer, which is not moved, so the MAC may fill
/// them all.
fn sides(
    regs: Regs,
    daddr: u64,
    rx_cons: u32,
    tx_prod: u32,
    phy: u8,
    id_mode_dis: bool,
) -> (Giver, Taker) {
    let rx_slots = slots(RX_RING);
    let tx_slots = slots(TX_RING);
    let giver = Giver {
        regs,
        daddr,
        rx_slots: rx_slots.clone(),
        tx_slots: tx_slots.clone(),
        rx_cons,
        tx_prod,
    };
    for k in 0..RX_RING as u32 {
        giver.arm_rx(rx_cons.wrapping_add(k) & INDEX_MASK, k);
    }
    fence(Ordering::SeqCst);
    let taker = Taker {
        regs,
        rx_slots,
        tx_slots,
        rx_seen: rx_cons,
        tx_done: tx_prod,
        phy,
        id_mode_dis,
        link: None,
    };
    (giver, taker)
}

#[cfg(test)]
mod tests;
