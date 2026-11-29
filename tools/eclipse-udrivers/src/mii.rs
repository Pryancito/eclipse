//! The PHY's registers (IEEE 802.3 clause 22) and what a driver reads in
//! them: the link and what was negotiated. The same for every MAC with an
//! MDIO bus ([`crate::genet`], [`crate::macb`]); as the kernel's
//! `drivers/src/net/mii.rs` has them.

pub const MII_BMCR: u32 = 0x00;
pub const MII_BMSR: u32 = 0x01;
pub const MII_PHYSID1: u32 = 0x02;
pub const MII_PHYSID2: u32 = 0x03;
pub const MII_ADVERTISE: u32 = 0x04;
pub const MII_LPA: u32 = 0x05;
pub const MII_CTRL1000: u32 = 0x09;
pub const MII_STAT1000: u32 = 0x0a;
pub const BMCR_ISOLATE: u16 = 0x0400;
pub const BMCR_ANRESTART: u16 = 0x0200;
pub const BMCR_PDOWN: u16 = 0x0800;
pub const BMCR_ANENABLE: u16 = 0x1000;
pub const BMCR_RESET: u16 = 0x8000;
pub const BMSR_LSTATUS: u16 = 0x0004;
pub const BMSR_ANEGCOMPLETE: u16 = 0x0020;
pub const BMSR_ESTATEN: u16 = 0x0100;
pub const ADVERTISE_10HALF: u16 = 0x0020;
pub const ADVERTISE_10FULL: u16 = 0x0040;
pub const ADVERTISE_100HALF: u16 = 0x0080;
pub const ADVERTISE_100FULL: u16 = 0x0100;
pub const ADVERTISE_100BASE4: u16 = 0x0200;
pub const ADVERTISE_PAUSE_CAP: u16 = 0x0400;
pub const ADVERTISE_PAUSE_ASYM: u16 = 0x0800;
/// Every mode below a gigabit.
pub const ADVERTISE_ALL: u16 =
    ADVERTISE_10HALF | ADVERTISE_10FULL | ADVERTISE_100HALF | ADVERTISE_100FULL;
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
