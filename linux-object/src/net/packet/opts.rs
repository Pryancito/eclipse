//! The `SOL_PACKET` options of a packet socket, as `packet_setsockopt` and
//! `packet_getsockopt` (net/packet/af_packet.c) answer them: what the
//! socket keeps, what each refuses, and the checks `packet_set_ring` makes
//! of a ring before it takes it.
//!
//! A ring is only its shape here: the socket takes one that Linux would
//! take and refuses what Linux refuses (the version, the reserve and the
//! others are then `EBUSY`), but its frames are not mapped (`mmap` of the
//! socket stays refused) and what arrives still waits on the socket's
//! queue.

use crate::error::{LxError, LxResult};
use alloc::vec::Vec;

/// `SOL_PACKET`.
pub const SOL_PACKET: usize = 263;

const PACKET_ADD_MEMBERSHIP: usize = 1;
const PACKET_DROP_MEMBERSHIP: usize = 2;
const PACKET_RX_RING: usize = 5;
const PACKET_STATISTICS: usize = 6;
const PACKET_COPY_THRESH: usize = 7;
const PACKET_AUXDATA: usize = 8;
const PACKET_ORIGDEV: usize = 9;
const PACKET_VERSION: usize = 10;
const PACKET_HDRLEN: usize = 11;
const PACKET_RESERVE: usize = 12;
const PACKET_TX_RING: usize = 13;
const PACKET_LOSS: usize = 14;
const PACKET_VNET_HDR: usize = 15;
const PACKET_TIMESTAMP: usize = 17;
const PACKET_FANOUT: usize = 18;
const PACKET_TX_HAS_OFF: usize = 19;
const PACKET_QDISC_BYPASS: usize = 20;
const PACKET_ROLLOVER_STATS: usize = 21;
const PACKET_FANOUT_DATA: usize = 22;
const PACKET_IGNORE_OUTGOING: usize = 23;
const PACKET_VNET_HDR_SZ: usize = 24;

/// `TPACKET_V1`, `TPACKET_V2`, `TPACKET_V3`.
const TPACKET_V3: u32 = 2;
/// Frames start at a multiple of it.
const TPACKET_ALIGNMENT: u32 = 16;
/// `struct tpacket_req`; `struct tpacket_req3` is three words longer.
const REQ_LEN: usize = 16;
const REQ3_LEN: usize = 28;
/// `BLK_HDR_LEN`: a V3 block's descriptor.
const BLK_HDR_LEN: u64 = 48;
/// `struct sockaddr_ll`, which follows each frame's header.
const SOCKADDR_LL: u32 = 20;
const PAGE_SIZE: u32 = 4096;

/// `sizeof(struct tpacket_hdr)`, `tpacket2_hdr`, `tpacket3_hdr`.
fn header_size(version: u32) -> u32 {
    match version {
        TPACKET_V3 => 48,
        _ => 32,
    }
}

/// `TPACKET_HDRLEN` of a version: its header aligned, and the address.
fn hdrlen(version: u32) -> u32 {
    let aligned = (header_size(version) + TPACKET_ALIGNMENT - 1) & !(TPACKET_ALIGNMENT - 1);
    aligned + SOCKADDR_LL
}

/// The shape of a ring a socket took.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Ring {
    block_size: u32,
    block_nr: u32,
    frame_size: u32,
    frame_nr: u32,
}

/// What a packet socket keeps of its `SOL_PACKET` options.
#[derive(Debug, Default)]
pub struct PacketOpts {
    version: u32,
    reserve: u32,
    copy_thresh: u32,
    auxdata: bool,
    origdev: bool,
    loss: bool,
    vnet_hdr: u32,
    timestamp: u32,
    tx_has_off: bool,
    qdisc_bypass: bool,
    ignore_outgoing: bool,
    rx_ring: Option<Ring>,
    tx_ring: Option<Ring>,
    /// Frames heard and dropped since `PACKET_STATISTICS` was last asked.
    packets: u32,
    drops: u32,
}

/// The `int` an option is set to: exactly one, or at least one when
/// `at_least`.
fn int(data: &[u8], at_least: bool) -> LxResult<u32> {
    if data.len() < 4 || (!at_least && data.len() != 4) {
        return Err(LxError::EINVAL);
    }
    Ok(u32::from_ne_bytes([data[0], data[1], data[2], data[3]]))
}

fn word(data: &[u8], i: usize) -> u32 {
    u32::from_ne_bytes([
        data[i * 4],
        data[i * 4 + 1],
        data[i * 4 + 2],
        data[i * 4 + 3],
    ])
}

impl PacketOpts {
    fn has_ring(&self) -> bool {
        self.rx_ring.is_some() || self.tx_ring.is_some()
    }

    /// The `-EBUSY` of an option that cannot change under a ring.
    fn no_ring(&self) -> LxResult {
        if self.has_ring() {
            Err(LxError::EBUSY)
        } else {
            Ok(())
        }
    }

    /// A frame was heard on the socket.
    pub fn count(&mut self, dropped: bool) {
        if dropped {
            self.drops = self.drops.wrapping_add(1);
        } else {
            self.packets = self.packets.wrapping_add(1);
        }
    }

    /// Whether it says the direction a frame arrived from (`PACKET_ORIGDEV`
    /// and the others are only kept).
    pub fn ignores_outgoing(&self) -> bool {
        self.ignore_outgoing
    }

    /// `packet_setsockopt` of `opt`, for a socket of `SOCK_RAW` when `raw`.
    /// `Ok(false)` for the options this keeps nothing of, which the socket
    /// takes as it did before.
    pub fn set(&mut self, opt: usize, data: &[u8], raw: bool) -> LxResult<bool> {
        match opt {
            PACKET_ADD_MEMBERSHIP | PACKET_DROP_MEMBERSHIP | PACKET_FANOUT => return Ok(false),
            PACKET_RX_RING | PACKET_TX_RING => {
                let need = if self.version == TPACKET_V3 {
                    REQ3_LEN
                } else {
                    REQ_LEN
                };
                if data.len() < need {
                    return Err(LxError::EINVAL);
                }
                self.set_ring(opt == PACKET_TX_RING, &data[..need])?;
            }
            PACKET_COPY_THRESH => self.copy_thresh = int(data, false)?,
            PACKET_VERSION => {
                let v = int(data, false)?;
                self.no_ring()?;
                if v > TPACKET_V3 {
                    return Err(LxError::EINVAL);
                }
                self.version = v;
            }
            PACKET_RESERVE => {
                let v = int(data, false)?;
                self.no_ring()?;
                // Capped at `INT_MAX` (bcc5364bdcfe): past it the frame
                // size check wrapped.
                if v > i32::MAX as u32 {
                    return Err(LxError::EINVAL);
                }
                self.reserve = v;
            }
            PACKET_LOSS => {
                let v = int(data, false)?;
                self.no_ring()?;
                self.loss = v != 0;
            }
            PACKET_AUXDATA => self.auxdata = int(data, true)? != 0,
            PACKET_ORIGDEV => self.origdev = int(data, true)? != 0,
            PACKET_VNET_HDR | PACKET_VNET_HDR_SZ => {
                if !raw {
                    return Err(LxError::EINVAL);
                }
                let v = int(data, true)?;
                let size = match (opt, v) {
                    (PACKET_VNET_HDR, 0) => 0,
                    (PACKET_VNET_HDR, _) => 10,
                    (_, 0 | 10 | 12) => v,
                    _ => return Err(LxError::EINVAL),
                };
                self.no_ring()?;
                self.vnet_hdr = size;
            }
            PACKET_TIMESTAMP => self.timestamp = int(data, false)?,
            PACKET_TX_HAS_OFF => {
                let v = int(data, false)?;
                self.no_ring()?;
                self.tx_has_off = v != 0;
            }
            PACKET_QDISC_BYPASS => self.qdisc_bypass = int(data, false)? != 0,
            PACKET_IGNORE_OUTGOING => {
                let v = int(data, false)?;
                if v > 1 {
                    return Err(LxError::EINVAL);
                }
                self.ignore_outgoing = v == 1;
            }
            _ => return Err(LxError::ENOPROTOOPT),
        }
        Ok(true)
    }

    /// `packet_set_ring`, not closing.
    fn set_ring(&mut self, tx: bool, req: &[u8]) -> LxResult {
        let ring = Ring {
            block_size: word(req, 0),
            block_nr: word(req, 1),
            frame_size: word(req, 2),
            frame_nr: word(req, 3),
        };
        let slot = if tx {
            &mut self.tx_ring
        } else {
            &mut self.rx_ring
        };
        if ring.block_nr == 0 {
            // A ring of nothing lets the one there go.
            if ring.frame_nr != 0 {
                return Err(LxError::EINVAL);
            }
            *slot = None;
            return Ok(());
        }
        if slot.is_some() {
            return Err(LxError::EBUSY);
        }
        if ring.block_size as i32 <= 0 || !ring.block_size.is_multiple_of(PAGE_SIZE) {
            return Err(LxError::EINVAL);
        }
        let min_frame = u64::from(hdrlen(self.version)) + u64::from(self.reserve);
        if self.version == TPACKET_V3 {
            let sizeof_priv = u64::from(word(req, 5));
            if u64::from(ring.block_size) < BLK_HDR_LEN + ((sizeof_priv + 7) & !7) + min_frame {
                return Err(LxError::EINVAL);
            }
        }
        if u64::from(ring.frame_size) < min_frame
            || !ring.frame_size.is_multiple_of(TPACKET_ALIGNMENT)
        {
            return Err(LxError::EINVAL);
        }
        let per_block = ring.block_size / ring.frame_size;
        if per_block == 0 || per_block > u32::MAX / ring.block_nr {
            return Err(LxError::EINVAL);
        }
        if per_block * ring.block_nr != ring.frame_nr {
            return Err(LxError::EINVAL);
        }
        // A V3 ring that sends has no timer, private area or features.
        if tx && self.version == TPACKET_V3 && (word(req, 4) | word(req, 5) | word(req, 6)) != 0 {
            return Err(LxError::EINVAL);
        }
        *slot = Some(ring);
        Ok(())
    }

    /// `packet_getsockopt` of `opt`, `input` being what the caller's
    /// buffer held (`PACKET_HDRLEN` reads a version from it).
    pub fn get(&mut self, opt: usize, input: &[u8]) -> LxResult<Vec<u8>> {
        let bool_int = |b: bool| u32::from(b).to_ne_bytes().to_vec();
        Ok(match opt {
            PACKET_STATISTICS => {
                let (packets, drops) = (self.packets, self.drops);
                self.packets = 0;
                self.drops = 0;
                // `tp_packets` counts the drops too.
                let mut v = packets.wrapping_add(drops).to_ne_bytes().to_vec();
                v.extend_from_slice(&drops.to_ne_bytes());
                if self.version == TPACKET_V3 {
                    v.extend_from_slice(&0u32.to_ne_bytes());
                }
                v
            }
            PACKET_AUXDATA => bool_int(self.auxdata),
            PACKET_ORIGDEV => bool_int(self.origdev),
            PACKET_VNET_HDR => bool_int(self.vnet_hdr != 0),
            PACKET_VNET_HDR_SZ => self.vnet_hdr.to_ne_bytes().to_vec(),
            PACKET_VERSION => self.version.to_ne_bytes().to_vec(),
            PACKET_HDRLEN => {
                if input.len() < 4 {
                    return Err(LxError::EINVAL);
                }
                let v = word(input, 0);
                if v > TPACKET_V3 {
                    return Err(LxError::EINVAL);
                }
                header_size(v).to_ne_bytes().to_vec()
            }
            PACKET_RESERVE => self.reserve.to_ne_bytes().to_vec(),
            PACKET_LOSS => bool_int(self.loss),
            PACKET_TIMESTAMP => self.timestamp.to_ne_bytes().to_vec(),
            PACKET_FANOUT | PACKET_FANOUT_DATA => 0u32.to_ne_bytes().to_vec(),
            PACKET_IGNORE_OUTGOING => bool_int(self.ignore_outgoing),
            PACKET_ROLLOVER_STATS => return Err(LxError::EINVAL),
            PACKET_TX_HAS_OFF => bool_int(self.tx_has_off),
            PACKET_QDISC_BYPASS => bool_int(self.qdisc_bypass),
            _ => return Err(LxError::ENOPROTOOPT),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(block_size: u32, block_nr: u32, frame_size: u32, frame_nr: u32) -> Vec<u8> {
        [block_size, block_nr, frame_size, frame_nr, 0, 0, 0]
            .iter()
            .flat_map(|w| w.to_ne_bytes())
            .collect()
    }

    fn i(v: u32) -> [u8; 4] {
        v.to_ne_bytes()
    }

    #[test]
    fn a_reserve_past_int_max_is_refused_and_a_frame_must_hold_the_header() {
        // LTP sendto03's tiny frame.
        let mut o = PacketOpts::default();
        assert_eq!(o.set(PACKET_VERSION, &i(1), true), Ok(true));
        assert_eq!(
            o.set(PACKET_RESERVE, &i(u32::MAX - 52 + 1), true),
            Err(LxError::EINVAL)
        );
        let tiny = req(4096, 1, 16, 256);
        assert_eq!(
            o.set(PACKET_RX_RING, &tiny[..16], true),
            Err(LxError::EINVAL)
        );
        // A ring that holds its frames is taken, and then the version,
        // the reserve and another ring are busy.
        let ok = req(4096, 2, 2048, 4);
        assert_eq!(o.set(PACKET_RX_RING, &ok[..16], true), Ok(true));
        assert_eq!(o.set(PACKET_VERSION, &i(2), true), Err(LxError::EBUSY));
        assert_eq!(o.set(PACKET_RESERVE, &i(4), true), Err(LxError::EBUSY));
        assert_eq!(o.set(PACKET_RX_RING, &ok[..16], true), Err(LxError::EBUSY));
        // One of no blocks lets it go.
        assert_eq!(
            o.set(PACKET_RX_RING, &req(0, 0, 0, 0)[..16], true),
            Ok(true)
        );
        assert_eq!(o.set(PACKET_VERSION, &i(2), true), Ok(true));
    }

    #[test]
    fn a_ring_is_checked_as_packet_set_ring_checks_it() {
        let mut o = PacketOpts::default();
        // Not a page, not aligned, frames that do not fill it.
        for bad in [
            req(1000, 1, 512, 1),
            req(4096, 1, 1000, 4),
            req(4096, 2, 2048, 3),
            req(4096, 1, 8192, 0),
        ] {
            assert_eq!(
                o.set(PACKET_RX_RING, &bad[..16], true),
                Err(LxError::EINVAL)
            );
        }
        // Frames of no blocks.
        assert_eq!(
            o.set(PACKET_RX_RING, &req(0, 0, 0, 1)[..16], true),
            Err(LxError::EINVAL)
        );
        // V3 wants the longer request.
        assert_eq!(o.set(PACKET_VERSION, &i(2), true), Ok(true));
        let v3 = req(4096, 1, 4096, 1);
        assert_eq!(o.set(PACKET_RX_RING, &v3[..16], true), Err(LxError::EINVAL));
        assert_eq!(o.set(PACKET_RX_RING, &v3, true), Ok(true));
        assert_eq!(o.set(PACKET_VERSION, &i(9), true), Err(LxError::EBUSY));
    }

    #[test]
    fn what_is_read_back_is_what_was_set() {
        let mut o = PacketOpts::default();
        assert_eq!(o.get(PACKET_VERSION, &[]), Ok(i(0).to_vec()));
        assert_eq!(o.set(PACKET_VERSION, &i(9), true), Err(LxError::EINVAL));
        assert_eq!(o.set(PACKET_VERSION, &[1, 0], true), Err(LxError::EINVAL));
        assert_eq!(o.set(PACKET_RESERVE, &i(64), true), Ok(true));
        assert_eq!(o.get(PACKET_RESERVE, &[]), Ok(i(64).to_vec()));
        assert_eq!(o.get(PACKET_HDRLEN, &i(2)), Ok(i(48).to_vec()));
        assert_eq!(o.get(PACKET_HDRLEN, &i(1)), Ok(i(32).to_vec()));
        assert_eq!(o.get(PACKET_HDRLEN, &i(3)), Err(LxError::EINVAL));
        // Only a raw socket has a virtio header.
        assert_eq!(o.set(PACKET_VNET_HDR, &i(1), false), Err(LxError::EINVAL));
        assert_eq!(o.set(PACKET_VNET_HDR, &i(1), true), Ok(true));
        assert_eq!(o.get(PACKET_VNET_HDR_SZ, &[]), Ok(i(10).to_vec()));
        assert_eq!(o.set(99, &i(1), true), Err(LxError::ENOPROTOOPT));
        assert_eq!(o.get(99, &[]), Err(LxError::ENOPROTOOPT));
        o.count(false);
        o.count(true);
        let stats = o.get(PACKET_STATISTICS, &[]).unwrap();
        assert_eq!(stats, [i(2), i(1)].concat());
        assert_eq!(
            o.get(PACKET_STATISTICS, &[]).unwrap(),
            [i(0), i(0)].concat()
        );
    }
}
