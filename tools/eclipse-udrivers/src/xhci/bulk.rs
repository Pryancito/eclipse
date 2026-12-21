//! A disk's bulk endpoints: finding them in a configuration descriptor,
//! and what their burst is worth to the controller.

use super::{
    Burst, DESC_ENDPOINT, DESC_INTERFACE, DESC_SS_COMPANION, SPEED_HIGH, STORAGE_BULK_ONLY,
};
use super::{CLASS_STORAGE, STORAGE_SCSI};

/// A disk's interface in a configuration descriptor: bulk-only SCSI, with
/// a bulk IN and a bulk OUT endpoint (address, largest packet and burst
/// each).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiskIface {
    pub number: u8,
    pub bulk_in: (u8, u16, Burst),
    pub bulk_out: (u8, u16, Burst),
}

/// The Max Burst Size of a bulk endpoint's context (xHCI 1.2 §6.2.3.4):
/// how many packets past the first the controller may send back to back
/// before it waits for the device.
///
/// Zero for anything below SuperSpeed, where a bulk endpoint has no burst
/// at all: the transactions-per-microframe of `wMaxPacketSize` are for
/// periodic endpoints, and are reserved on a bulk one. On SuperSpeed it
/// is `bMaxBurst` of the endpoint's companion descriptor, and **that is
/// the whole of the field**: there is no Max ESIT Payload for a bulk
/// endpoint, because it has no service interval to pay in.
///
/// Zero is what the driver wrote for every disk until now, and zero means
/// one packet a burst. A SuperSpeed disk says 15 there, which is sixteen
/// packets of 1024 bytes in one go instead of one: with zero, every
/// kilobyte waits for the round trip to the device before the next one
/// goes, and a USB 3 pendrive reads and writes at a fraction of what its
/// link can carry.
pub fn bulk_burst(burst: Burst, speed: u32) -> u32 {
    if speed <= SPEED_HIGH {
        return 0;
    }
    // A SuperSpeed endpoint without a companion is against the spec; one
    // packet a burst is what the controller does with zero anyway.
    let Some((max_burst, _)) = burst.companion else {
        return 0;
    };
    // The field is eight bits, and the spec's own largest is 15.
    u32::from(max_burst).min(15)
}

/// Word 1 of a bulk endpoint's context (xHCI 1.2 §6.2.3): three retries,
/// what kind of endpoint it is, its burst and its largest packet.
///
/// `device_in` tells a bulk IN (endpoint type 6) from a bulk OUT (2).
/// The largest packet is floored at eight, since a context that claims a
/// packet of zero is one the controller refuses the whole Configure
/// Endpoint for.
pub fn bulk_context_word(device_in: bool, mps: u16, burst: Burst, speed: u32) -> u32 {
    let kind = if device_in { 6 } else { 2 };
    3 << 1 | kind << 3 | bulk_burst(burst, speed) << 8 | u32::from(mps.max(8)) << 16
}

/// The first disk interface of a configuration.
pub fn disk_interface(config: &[u8]) -> Option<DiskIface> {
    let mut cur: Option<DiskIface> = None;
    // Which of the two the endpoint right before was, if it was one of
    // them at all: a companion after any other endpoint belongs to that
    // one, and must not be put on either of these.
    let mut last: Option<bool> = None;
    let mut i = 0;
    while i + 2 <= config.len() {
        let len = config[i] as usize;
        if len < 2 || i + len > config.len() {
            break;
        }
        let d = &config[i..i + len];
        match d[1] {
            DESC_INTERFACE if len >= 9 => {
                if let Some(c) = cur.filter(both) {
                    return Some(c);
                }
                cur = (d[5] == CLASS_STORAGE && d[6] == STORAGE_SCSI && d[7] == STORAGE_BULK_ONLY)
                    .then_some(DiskIface {
                        number: d[2],
                        bulk_in: (0, 0, Burst::of(0)),
                        bulk_out: (0, 0, Burst::of(0)),
                    });
            }
            DESC_ENDPOINT if len >= 7 => {
                if let Some(c) = cur.as_mut() {
                    let mps = u16::from_le_bytes([d[4], d[5]]) & 0x7ff;
                    last = None;
                    if d[3] & 3 == 2 {
                        if d[2] & 0x80 != 0 && c.bulk_in.0 == 0 {
                            c.bulk_in = (d[2], mps, Burst::of(0));
                            last = Some(true);
                        } else if d[2] & 0x80 == 0 && c.bulk_out.0 == 0 {
                            c.bulk_out = (d[2], mps, Burst::of(0));
                            last = Some(false);
                        }
                    }
                }
            }
            // The companion belongs to the endpoint right before it
            // (USB 3.2 §9.6.7), so it is that one it is put on and no
            // other: a disk's two endpoints can ask for different bursts.
            DESC_SS_COMPANION if len >= 6 => {
                if let (Some(c), Some(is_in)) = (cur.as_mut(), last) {
                    let ep = if is_in {
                        &mut c.bulk_in
                    } else {
                        &mut c.bulk_out
                    };
                    ep.2.companion = Some((d[2], u16::from_le_bytes([d[4], d[5]])));
                }
            }
            _ => {}
        }
        i += len;
    }
    cur.filter(both)
}

/// Whether an interface has both of a disk's endpoints yet.
fn both(c: &DiskIface) -> bool {
    c.bulk_in.0 != 0 && c.bulk_out.0 != 0
}
