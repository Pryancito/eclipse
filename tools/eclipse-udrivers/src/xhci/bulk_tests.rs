//! A disk's bulk endpoints: see [`super::bulk`].

use super::bulk::{bulk_burst, bulk_context_word, disk_interface, DiskIface};
use super::{Burst, SPEED_FULL, SPEED_HIGH, SPEED_LOW};

/// A SuperSpeed disk, as one really describes itself: each bulk endpoint
/// 1024 bytes, each followed by its own companion, and the two asking for
/// different bursts.
const SS_DISK: [u8; 44] = [
    9, 2, 44, 0, 1, 1, 0, 0xc0, 1, // configuration 1
    9, 4, 0, 0, 2, 8, 6, 0x50, 0, // interface 0: storage, SCSI, bulk-only
    7, 5, 0x81, 2, 0, 4, 0, // bulk IN 1, 1024 bytes
    6, 0x30, 15, 0, 0, 0, // its companion: sixteen packets a burst
    7, 5, 0x02, 2, 0, 4, 0, // bulk OUT 2, 1024 bytes
    6, 0x30, 7, 0, 0, 0, // its companion: eight
];

#[test]
fn each_bulk_endpoint_takes_the_companion_right_after_it_and_no_other() {
    let f = disk_interface(&SS_DISK).expect("a disk");
    assert_eq!(
        f,
        DiskIface {
            number: 0,
            bulk_in: (
                0x81,
                1024,
                Burst {
                    extra: 0,
                    companion: Some((15, 0))
                }
            ),
            bulk_out: (
                0x02,
                1024,
                Burst {
                    extra: 0,
                    companion: Some((7, 0))
                }
            ),
        }
    );
}

#[test]
fn a_companion_after_anything_else_is_put_on_neither() {
    // An interrupt endpoint between the two bulk ones -- a UAS interface
    // has one, and so does many a card reader -- with a companion of its
    // own. Put on a bulk endpoint it would be that endpoint's burst,
    // which is not what the device said.
    let mut c = Vec::from(&SS_DISK[..31]);
    c.extend_from_slice(&[7, 5, 0x83, 3, 0, 4, 0]);
    c.extend_from_slice(&[6, 0x30, 3, 0, 4, 0]);
    c.extend_from_slice(&SS_DISK[31..]);
    c[2] = c.len() as u8;
    let f = disk_interface(&c).expect("a disk");
    assert_eq!(f.bulk_in.2.companion, Some((15, 0)), "the IN keeps its own");
    assert_eq!(f.bulk_out.2.companion, Some((7, 0)), "and the OUT its own");
}

#[test]
fn a_companion_cut_short_or_before_any_endpoint_changes_nothing() {
    // The last companion short of its six bytes: the descriptor walk stops
    // there, so the OUT endpoint is left with no burst rather than a
    // half-read one.
    let f = disk_interface(&SS_DISK[..SS_DISK.len() - 1]).expect("a disk");
    assert_eq!(f.bulk_out.2.companion, None);
    // One standing before any endpoint of the interface belongs to
    // nothing the parser is collecting.
    let mut c = Vec::from(&SS_DISK[..18]);
    c.extend_from_slice(&[6, 0x30, 15, 0, 0, 0]);
    c.extend_from_slice(&SS_DISK[18..]);
    c[2] = c.len() as u8;
    let f = disk_interface(&c).expect("a disk");
    assert_eq!(f.bulk_in.2.companion, Some((15, 0)), "the IN's is its own");
}

#[test]
fn a_bulk_endpoint_below_superspeed_bursts_nothing() {
    // Below SuperSpeed a bulk endpoint has no burst at all: the
    // transactions-per-microframe of `wMaxPacketSize` are a periodic
    // endpoint's, and reserved on this one.
    let said = Burst {
        extra: 2,
        companion: Some((15, 0)),
    };
    for speed in [SPEED_LOW, SPEED_FULL, SPEED_HIGH] {
        assert_eq!(bulk_burst(said, speed), 0, "speed {speed}");
    }
}

#[test]
fn a_superspeed_bulk_endpoint_bursts_what_its_companion_says() {
    let of = |max_burst| Burst {
        extra: 0,
        companion: Some((max_burst, 0)),
    };
    assert_eq!(bulk_burst(of(15), SPEED_HIGH + 1), 15);
    assert_eq!(bulk_burst(of(7), SPEED_HIGH + 2), 7);
    assert_eq!(bulk_burst(of(0), SPEED_HIGH + 1), 0, "one packet a burst");
    // A device that asks for more than the spec's own largest gets the
    // largest, and not a field written over its neighbours.
    for said in 15..=u8::MAX {
        assert_eq!(bulk_burst(of(said), SPEED_HIGH + 1), 15, "said {said}");
    }
    // And one with no companion at all, which is against the spec, is the
    // one packet a burst that zero means anyway.
    assert_eq!(bulk_burst(Burst::of(0), SPEED_HIGH + 1), 0);
}

#[test]
fn a_bulk_endpoint_context_carries_its_kind_its_burst_and_its_packet() {
    // A high-speed disk, which is every disk the driver served until now:
    // 512 bytes, no burst.
    let w = bulk_context_word(true, 512, Burst::of(512), SPEED_HIGH);
    assert_eq!(w & 0x6, 3 << 1, "CErr 3");
    assert_eq!(w >> 3 & 0x7, 6, "bulk IN");
    assert_eq!(w >> 8 & 0xff, 0, "Max Burst Size");
    assert_eq!(w >> 16, 512, "Max Packet Size");
    assert_eq!(
        bulk_context_word(false, 512, Burst::of(512), SPEED_HIGH) >> 3 & 0x7,
        2,
        "bulk OUT"
    );
    // The same disk on a SuperSpeed port, saying sixteen packets a burst:
    // the burst reaches the context, in its own eight bits and without
    // touching the kind below it or the packet above it.
    let burst = Burst {
        extra: 0,
        companion: Some((15, 0)),
    };
    let w = bulk_context_word(true, 1024, burst, SPEED_HIGH + 1);
    assert_eq!(w >> 8 & 0xff, 15, "Max Burst Size");
    assert_eq!(w >> 3 & 0x7, 6, "still a bulk IN");
    assert_eq!(w >> 16, 1024, "Max Packet Size");
    // A packet of zero is one the controller refuses the Configure
    // Endpoint for, so it is floored.
    assert_eq!(
        bulk_context_word(true, 0, Burst::of(0), SPEED_HIGH) >> 16,
        8
    );
}

/// A disk in the configuration a USB 3 disk really has: alternate setting
/// 0 bulk-only, alternate setting 1 UAS with endpoints of its own. The
/// driver speaks bulk-only, so it is setting 0's two endpoints it takes,
/// and never UAS's; and an interface that is storage but not SCSI over
/// bulk-only (UAS alone, or another subclass) is no disk for it.
#[test]
fn only_a_scsi_bulk_only_interface_is_a_disk_and_its_own_endpoints_are_taken() {
    let uas_alt = [
        9, 4, 0, 1, 4, 8, 6, 0x62, 0, // interface 0, alternate 1: UAS
        7, 5, 0x83, 2, 0, 4, 0, // bulk IN 3
        7, 5, 0x04, 2, 0, 4, 0, // bulk OUT 4
    ];
    let mut c = Vec::from(&SS_DISK[..]);
    c.extend_from_slice(&uas_alt);
    c[2] = c.len() as u8;
    let f = disk_interface(&c).expect("a disk");
    assert_eq!((f.bulk_in.0, f.bulk_out.0), (0x81, 0x02));

    // UAS alone, and SFF-8070i over bulk-only: no disk for this driver.
    for (subclass, protocol) in [(6, 0x62), (5, 0x50), (6, 0x00)] {
        let mut c = Vec::from(&SS_DISK[..]);
        c[9 + 6] = subclass;
        c[9 + 7] = protocol;
        assert_eq!(disk_interface(&c), None, "{subclass:#x}/{protocol:#x}");
    }
    let mut c = Vec::from(&SS_DISK[..]);
    c[9 + 5] = 3;
    assert_eq!(disk_interface(&c), None, "a HID interface");
}

/// An interrupt endpoint, in either direction, before the bulk ones of a
/// bulk-only interface is neither of the disk's pipes.
#[test]
fn an_interrupt_endpoint_is_not_a_disk_pipe() {
    let mut c = Vec::from(&SS_DISK[..18]);
    c.extend_from_slice(&[7, 5, 0x85, 3, 8, 0, 4]); // interrupt IN 5
    c.extend_from_slice(&[7, 5, 0x06, 3, 8, 0, 4]); // interrupt OUT 6
    c.extend_from_slice(&SS_DISK[18..]);
    c[2] = c.len() as u8;
    let f = disk_interface(&c).expect("a disk");
    assert_eq!((f.bulk_in.0, f.bulk_out.0), (0x81, 0x02));
}
