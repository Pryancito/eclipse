//! `SIOCETHTOOL`: what `ethtool` asks of an interface through the old
//! ioctl (the one it falls back to where there is no `ethtool` family of
//! generic netlink, as here).
//!
//! What is kept: the offload features of each interface (`ethtool -k`,
//! `-K`), by name, as the kernel lists them (`ETH_SS_FEATURES`), the link's
//! state (`ETHTOOL_GLINK`) and the driver's name (`ETHTOOL_GDRVINFO`). The
//! stack runs as a process and segments, sums and gathers in software
//! whatever the interface says: a feature turned on or off is remembered
//! and reported, and changes nothing of how frames are made, which is what
//! a software device (`veth`, `tun`) does on Linux as well.

use crate::error::{LxError, LxResult};
use alloc::collections::BTreeMap;
use alloc::string::String;
use core::convert::TryInto;
use kernel_hal::user::{UserInOutPtr, UserInPtr};
use lock::Mutex;

/// `SIOCETHTOOL`.
pub const SIOCETHTOOL: usize = 0x8946;

const ETHTOOL_GSET: u32 = 0x01;
const ETHTOOL_GDRVINFO: u32 = 0x03;
const ETHTOOL_GLINK: u32 = 0x0a;
const ETHTOOL_GRXCSUM: u32 = 0x14;
const ETHTOOL_SRXCSUM: u32 = 0x15;
const ETHTOOL_GTXCSUM: u32 = 0x16;
const ETHTOOL_STXCSUM: u32 = 0x17;
const ETHTOOL_GSG: u32 = 0x18;
const ETHTOOL_SSG: u32 = 0x19;
const ETHTOOL_GSTRINGS: u32 = 0x1b;
const ETHTOOL_GTSO: u32 = 0x1e;
const ETHTOOL_STSO: u32 = 0x1f;
const ETHTOOL_GUFO: u32 = 0x21;
const ETHTOOL_SUFO: u32 = 0x22;
const ETHTOOL_GGSO: u32 = 0x23;
const ETHTOOL_SGSO: u32 = 0x24;
const ETHTOOL_GFLAGS: u32 = 0x25;
const ETHTOOL_SFLAGS: u32 = 0x26;
const ETHTOOL_GGRO: u32 = 0x2b;
const ETHTOOL_SGRO: u32 = 0x2c;
const ETHTOOL_GSSET_INFO: u32 = 0x37;
const ETHTOOL_GFEATURES: u32 = 0x3a;
const ETHTOOL_SFEATURES: u32 = 0x3b;

/// `ETH_SS_FEATURES`.
const ETH_SS_FEATURES: u32 = 4;
/// `ETH_GSTRING_LEN`.
const GSTRING_LEN: usize = 32;
/// `ETHTOOL_DEV_FEATURE_WORDS`: the words the features fit, which is what
/// `ethtool` counts from the strings and `ETHTOOL_SFEATURES` must name.
const FEATURE_WORDS: usize = FEATURES.len().div_ceil(32);
/// `ETHTOOL_F_UNSUPPORTED` of `ETHTOOL_SFEATURES`'s answer.
const ETHTOOL_F_UNSUPPORTED: usize = 1 << 1;

/// The features, in the order of their bits (`netdev_features_strings`
/// for the ones a software card has).
const FEATURES: [&str; 29] = [
    "tx-scatter-gather",
    "tx-checksum-ipv4",
    "tx-checksum-ip-generic",
    "tx-checksum-ipv6",
    "highdma",
    "tx-scatter-gather-fraglist",
    "tx-vlan-hw-insert",
    "rx-vlan-hw-parse",
    "rx-vlan-filter",
    "vlan-challenged",
    "tx-generic-segmentation",
    "tx-lockless",
    "netns-local",
    "rx-gro",
    "rx-lro",
    "tx-tcp-segmentation",
    "tx-gso-robust",
    "tx-tcp-ecn-segmentation",
    "tx-tcp-mangleid-segmentation",
    "tx-tcp6-segmentation",
    "tx-fcoe-segmentation",
    "tx-gre-segmentation",
    "tx-udp_tnl-segmentation",
    "tx-sctp-segmentation",
    "tx-udp-segmentation",
    "rx-checksum",
    "rx-gro-list",
    "rx-udp-gro-forwarding",
    "rx-gro-hw",
];

const fn bit(name: &str) -> u64 {
    let mut i = 0;
    while i < FEATURES.len() {
        if eq(FEATURES[i], name) {
            return 1 << i;
        }
        i += 1;
    }
    panic!("no such feature");
}

const fn eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

const SG: u64 = bit("tx-scatter-gather");
const TX_CSUM: u64 =
    bit("tx-checksum-ipv4") | bit("tx-checksum-ip-generic") | bit("tx-checksum-ipv6");
const TSO: u64 = bit("tx-tcp-segmentation")
    | bit("tx-tcp-ecn-segmentation")
    | bit("tx-tcp-mangleid-segmentation")
    | bit("tx-tcp6-segmentation");
const GSO: u64 = bit("tx-generic-segmentation");
const GRO: u64 = bit("rx-gro");
const UFO: u64 = bit("tx-udp-segmentation");
const RX_CSUM: u64 = bit("rx-checksum");
const LRO: u64 = bit("rx-lro");

/// What may be turned on and off (`hw_features` and the software ones).
const CHANGEABLE: u64 = SG
    | TX_CSUM
    | TSO
    | GSO
    | GRO
    | UFO
    | RX_CSUM
    | bit("tx-scatter-gather-fraglist")
    | bit("tx-sctp-segmentation")
    | bit("rx-gro-list")
    | bit("rx-udp-gro-forwarding");
/// What is on and stays on: a software card has no DMA limit.
const FIXED_ON: u64 = bit("highdma") | bit("tx-lockless");
/// What a card has on when it is made.
const DEFAULT_ON: u64 = SG | TX_CSUM | TSO | GSO | GRO | UFO | RX_CSUM;

/// The features asked for each interface that changed them, by name.
static WANTED: Mutex<BTreeMap<String, u64>> = Mutex::new(BTreeMap::new());

fn wanted(name: &str) -> u64 {
    WANTED.lock().get(name).copied().unwrap_or(DEFAULT_ON)
}

fn set_wanted(name: &str, on: u64) {
    WANTED
        .lock()
        .insert(name.into(), (on & CHANGEABLE) | FIXED_ON);
}

/// The features `cmd`, a legacy `ETHTOOL_[GS]*`, is about.
fn legacy(cmd: u32) -> Option<(u64, bool)> {
    Some(match cmd {
        ETHTOOL_GRXCSUM => (RX_CSUM, false),
        ETHTOOL_SRXCSUM => (RX_CSUM, true),
        ETHTOOL_GTXCSUM => (TX_CSUM, false),
        ETHTOOL_STXCSUM => (TX_CSUM, true),
        ETHTOOL_GSG => (SG, false),
        ETHTOOL_SSG => (SG, true),
        ETHTOOL_GTSO => (TSO, false),
        ETHTOOL_STSO => (TSO, true),
        ETHTOOL_GUFO => (UFO, false),
        ETHTOOL_SUFO => (UFO, true),
        ETHTOOL_GGSO => (GSO, false),
        ETHTOOL_SGSO => (GSO, true),
        ETHTOOL_GGRO => (GRO, false),
        ETHTOOL_SGRO => (GRO, true),
        _ => return None,
    })
}

/// The command a `SIOCETHTOOL` at `arg` asks: its `ifr_data` points at a
/// structure whose first word it is.
fn command(arg: usize) -> LxResult<(String, usize, u32)> {
    let ifr = UserInPtr::<u8>::from(arg).read_array(16 + 8)?;
    let mut name = [0u8; 16];
    name.copy_from_slice(&ifr[..16]);
    let name: String = super::ifreq_name(&name)?.into();
    let data = usize::from_ne_bytes(ifr[16..24].try_into().unwrap());
    let cmd = UserInPtr::<u32>::from(data).read()?;
    Ok((name, data, cmd))
}

/// Whether the `SIOCETHTOOL` at `arg` changes something (`ETHTOOL_S*`),
/// which is for `CAP_NET_ADMIN` (`dev_ethtool`'s `ns_capable` check).
pub fn changes(arg: usize) -> bool {
    match command(arg) {
        Ok((_, _, cmd)) => matches!(
            cmd,
            ETHTOOL_SRXCSUM
                | ETHTOOL_STXCSUM
                | ETHTOOL_SSG
                | ETHTOOL_STSO
                | ETHTOOL_SUFO
                | ETHTOOL_SGSO
                | ETHTOOL_SGRO
                | ETHTOOL_SFLAGS
                | ETHTOOL_SFEATURES
        ),
        Err(_) => false,
    }
}

/// `dev_ethtool`.
pub fn ioctl(arg: usize) -> LxResult<usize> {
    let (name, data, cmd) = command(arg)?;
    let iface = super::iface_by_name(&name)?;
    let out = |bytes: &[u8]| UserInOutPtr::<u8>::from(data).write_array(bytes);
    match cmd {
        ETHTOOL_GDRVINFO => {
            // `struct ethtool_drvinfo`: cmd, driver, version, fw_version,
            // bus_info, erom_version (32 bytes each), 12 reserved, then five
            // counts.
            let mut info = [0u8; 4 + 32 * 5 + 12 + 20];
            info[..4].copy_from_slice(&cmd.to_ne_bytes());
            let driver = iface.name().as_bytes();
            let n = driver.len().min(31);
            info[4..4 + n].copy_from_slice(&driver[..n]);
            info[36..39].copy_from_slice(b"1.0");
            // `n_stats`... all zero; `n_priv_flags` first.
            out(&info)?;
            Ok(0)
        }
        ETHTOOL_GLINK => {
            let up = iface.is_up() && iface.link_carrier_up();
            let mut value = [0u8; 8];
            value[..4].copy_from_slice(&cmd.to_ne_bytes());
            value[4..].copy_from_slice(&(up as u32).to_ne_bytes());
            out(&value)?;
            Ok(0)
        }
        // A software card has no link settings to say.
        ETHTOOL_GSET => Err(LxError::EOPNOTSUPP),
        ETHTOOL_GFLAGS => {
            let mut value = [0u8; 8];
            value[..4].copy_from_slice(&cmd.to_ne_bytes());
            out(&value)?;
            Ok(0)
        }
        ETHTOOL_SFLAGS => {
            // Only LRO is a flag here, and a software card has none.
            let flags = UserInPtr::<u32>::from(data + 4).read()?;
            if flags != 0 {
                return Err(LxError::EINVAL);
            }
            let _ = LRO;
            Ok(0)
        }
        ETHTOOL_GSSET_INFO => {
            // `struct ethtool_sset_info`: cmd, reserved, sset_mask, then a
            // count for each set it has.
            let mask = UserInPtr::<u64>::from(data + 8).read()?;
            let has = mask & (1 << ETH_SS_FEATURES);
            UserInOutPtr::<u64>::from(data + 8).write(has)?;
            if has != 0 {
                UserInOutPtr::<u32>::from(data + 16).write(FEATURES.len() as u32)?;
            }
            Ok(0)
        }
        ETHTOOL_GSTRINGS => {
            let set = UserInPtr::<u32>::from(data + 4).read()?;
            if set != ETH_SS_FEATURES {
                return Err(LxError::EOPNOTSUPP);
            }
            let mut strings = alloc::vec![0u8; FEATURES.len() * GSTRING_LEN];
            for (i, feature) in FEATURES.iter().enumerate() {
                strings[i * GSTRING_LEN..i * GSTRING_LEN + feature.len()]
                    .copy_from_slice(feature.as_bytes());
            }
            UserInOutPtr::<u32>::from(data + 8).write(FEATURES.len() as u32)?;
            UserInOutPtr::<u8>::from(data + 12).write_array(&strings)?;
            Ok(0)
        }
        ETHTOOL_GFEATURES => {
            // `struct ethtool_gfeatures`: cmd, size, then `size` blocks of
            // available, requested, active, never_changed.
            let size = UserInPtr::<u32>::from(data + 4).read()? as usize;
            UserInOutPtr::<u32>::from(data + 4).write(FEATURE_WORDS as u32)?;
            let on = wanted(&name) | FIXED_ON;
            let never = !(CHANGEABLE | FIXED_ON) & ((1u64 << FEATURES.len()) - 1);
            for word in 0..size.min(FEATURE_WORDS) {
                let w = |v: u64| (v >> (32 * word)) as u32;
                let block = [w(CHANGEABLE), w(on), w(on), w(never)];
                let mut bytes = [0u8; 16];
                for (i, v) in block.iter().enumerate() {
                    bytes[i * 4..i * 4 + 4].copy_from_slice(&v.to_ne_bytes());
                }
                UserInOutPtr::<u8>::from(data + 8 + word * 16).write_array(&bytes)?;
            }
            Ok(0)
        }
        ETHTOOL_SFEATURES => {
            // `struct ethtool_sfeatures`: cmd, size, then `size` blocks of
            // valid, requested.
            let size = UserInPtr::<u32>::from(data + 4).read()? as usize;
            if size != FEATURE_WORDS {
                return Err(LxError::EINVAL);
            }
            let said = UserInPtr::<u8>::from(data + 8).read_array(FEATURE_WORDS * 8)?;
            let word = |at: usize| u32::from_ne_bytes(said[at..at + 4].try_into().unwrap()) as u64;
            let (mut valid, mut requested) = (0u64, 0u64);
            for block in 0..FEATURE_WORDS {
                valid |= word(block * 8) << (32 * block);
                requested |= word(block * 8 + 4) << (32 * block);
            }
            let now = wanted(&name);
            set_wanted(&name, (now & !valid) | (requested & valid));
            Ok(if valid & !CHANGEABLE != 0 {
                ETHTOOL_F_UNSUPPORTED
            } else {
                0
            })
        }
        other => match legacy(other) {
            Some((bits, false)) => {
                let mut value = [0u8; 8];
                value[..4].copy_from_slice(&cmd.to_ne_bytes());
                let on = wanted(&name) & bits != 0;
                value[4..].copy_from_slice(&(on as u32).to_ne_bytes());
                out(&value)?;
                Ok(0)
            }
            Some((bits, true)) => {
                let on = UserInPtr::<u32>::from(data + 4).read()? != 0;
                let now = wanted(&name);
                set_wanted(&name, if on { now | bits } else { now & !bits });
                Ok(0)
            }
            None => Err(LxError::EOPNOTSUPP),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_feature_bits_are_where_their_names_are() {
        assert_eq!(SG, 1);
        assert_eq!(GRO, 1 << 13);
        assert!(FEATURES.len() <= FEATURE_WORDS * 32);
        assert_eq!(DEFAULT_ON & !CHANGEABLE, 0);
    }

    /// `ETHTOOL_SFEATURES` of as many blocks as `ETHTOOL_GFEATURES` said
    /// (`ethtool -K`): each block's valid and requested words are read, and
    /// no more, whatever that number is. 29 features fit one block; reading
    /// a second one past the caller's structure was a panic.
    #[test]
    fn set_features_reads_the_blocks_it_was_told_and_no_more() {
        let _plugged =
            crate::net::test_card::plug(alloc::vec![crate::net::test_card::Card::ether(
                "eth-sf0",
                [2, 0, 0, 0, 0, 9],
            )]);
        assert_eq!(FEATURE_WORDS, 1, "one block holds them all");
        let request = |sfeatures: &mut [u32]| {
            let mut ifr = [0u8; 40];
            ifr[..7].copy_from_slice(b"eth-sf0");
            let data = sfeatures.as_mut_ptr() as usize;
            ifr[16..24].copy_from_slice(&data.to_ne_bytes());
            ioctl(ifr.as_ptr() as usize)
        };
        // Turn TSO off, exactly as large as the structure must be: cmd,
        // size, then one block of valid and requested.
        let mut off = [ETHTOOL_SFEATURES, 1, TSO as u32, 0];
        assert_eq!(request(&mut off), Ok(0));
        assert_eq!(wanted("eth-sf0") & TSO, 0);
        let mut on = [ETHTOOL_SFEATURES, 1, TSO as u32, TSO as u32];
        assert_eq!(request(&mut on), Ok(0));
        assert_eq!(wanted("eth-sf0") & TSO, TSO);
        // A count of blocks that is not the card's is refused.
        let mut two = [ETHTOOL_SFEATURES, 2, 0, 0, 0, 0];
        assert_eq!(request(&mut two), Err(LxError::EINVAL));
    }

    #[test]
    fn a_feature_turned_off_stays_off_and_fixed_ones_stay_on() {
        set_wanted("eth-test-k", DEFAULT_ON & !TSO);
        assert_eq!(wanted("eth-test-k") & TSO, 0);
        assert_eq!(wanted("eth-test-k") & FIXED_ON, FIXED_ON);
        assert_eq!(wanted("eth-test-k") & GRO, GRO);
    }
}
