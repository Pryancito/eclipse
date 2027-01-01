//! Periodic endpoints past their largest packet ([`Burst`],
//! [`periodic_burst`]), and the arithmetic of a disk's capacity and
//! addresses, which comes from the device and can be anything.

use super::*;

const SPEED_SUPER: u32 = 4;
const SPEED_SUPER_PLUS: u32 = 5;

#[test]
fn a_full_or_low_speed_endpoint_moves_one_packet_an_interval() {
    for speed in [SPEED_FULL, SPEED_LOW] {
        // Even with the High-Speed bits set, which mean nothing there.
        let burst = Burst::of(8 | 2 << 11);
        assert_eq!(periodic_burst(8, burst, speed), (0, 8), "{speed}");
    }
}

#[test]
fn a_high_speed_endpoint_takes_its_extra_transactions_from_wmaxpacketsize() {
    // One transaction: the simple case, which is what was written before
    // for every endpoint.
    assert_eq!(periodic_burst(8, Burst::of(8), SPEED_HIGH), (0, 8));
    // Two and three transactions a microframe: 1024 bytes each.
    assert_eq!(
        periodic_burst(1024, Burst::of(1024 | 1 << 11), SPEED_HIGH),
        (1, 2048)
    );
    assert_eq!(
        periodic_burst(1024, Burst::of(1024 | 2 << 11), SPEED_HIGH),
        (2, 3072)
    );
    // 3 is reserved in that field: taken as the two it can mean, not
    // written into the context as a burst the controller would refuse.
    assert_eq!(
        periodic_burst(1024, Burst::of(1024 | 3 << 11), SPEED_HIGH),
        (2, 3072)
    );
}

#[test]
fn a_superspeed_endpoint_takes_its_burst_from_its_companion() {
    for speed in [SPEED_SUPER, SPEED_SUPER_PLUS] {
        // bMaxBurst 3 is four packets, and wBytesPerInterval says the
        // interval outright.
        let burst = Burst {
            extra: 0,
            companion: Some((3, 4096)),
        };
        assert_eq!(periodic_burst(1024, burst, speed), (3, 4096), "{speed}");
        // A companion that says nothing of the interval: the packet times
        // the packets of a burst.
        let burst = Burst {
            extra: 0,
            companion: Some((2, 0)),
        };
        assert_eq!(periodic_burst(1024, burst, speed), (2, 3072));
        // bMaxBurst is five bits in the descriptor but four in the
        // context: one past the field is clamped, not truncated to 0.
        let burst = Burst {
            extra: 0,
            companion: Some((31, 0)),
        };
        assert_eq!(periodic_burst(64, burst, speed), (15, 1024));
    }
}

#[test]
fn a_superspeed_endpoint_with_no_companion_falls_back_to_one_packet() {
    // Against the spec, and then one packet an interval is all that can
    // be said of it: better than a burst of nothing written as a burst.
    assert_eq!(
        periodic_burst(1024, Burst::of(1024 | 2 << 11), SPEED_SUPER),
        (0, 1024)
    );
}

#[test]
fn max_esit_payload_stays_in_the_sixteen_bits_the_context_has_for_it() {
    // The Hi half of word 0 is for Large ESIT Payload only, which this
    // driver does not ask for.
    let burst = Burst {
        extra: 0,
        companion: Some((15, 0)),
    };
    // The most a burst of a 1024-byte endpoint moves: 16 KiB, which fits.
    assert_eq!(periodic_burst(1024, burst, SPEED_SUPER), (15, 16384));
    // And a companion that says more than the field holds is capped
    // rather than truncated, which would say a smaller interval than the
    // endpoint really moves.
    let burst = Burst {
        extra: 0,
        companion: Some((0, 0xffff)),
    };
    assert_eq!(periodic_burst(1024, burst, SPEED_SUPER).1, 0xffff);
    // The most any of this can come to, which is what keeps the Hi half
    // of word 0 (Large ESIT Payload, which this driver does not ask for)
    // at zero: the largest packet is eleven bits and a burst sixteen
    // packets.
    for mps in [1u16, 8, 64, 1024, 0x7ff] {
        for max_burst in 0..=15u8 {
            for per_interval in [0, 1, 0xffff] {
                let burst = Burst {
                    extra: 0,
                    companion: Some((max_burst, per_interval)),
                };
                let (b, esit) = periodic_burst(mps, burst, SPEED_SUPER);
                assert!(b <= 15 && esit <= 0xffff, "{mps} {max_burst}: {esit}");
            }
        }
        for extra in 0..=3u8 {
            let w = mps | u16::from(extra) << 11;
            let (b, esit) = periodic_burst(mps, Burst::of(w), SPEED_HIGH);
            assert!(b <= 2 && esit <= 0xffff, "{mps} {extra}: {esit}");
        }
    }
}

/// A configuration with one HID interface whose interrupt IN endpoint has
/// `w` as its `wMaxPacketSize`, and `companion` after it when it has one.
fn hid_config(w: u16, companion: Option<(u8, u16)>) -> Vec<u8> {
    let mut c = vec![
        9,
        2,
        0,
        0,
        1,
        1,
        0,
        0xa0,
        50, // configuration 1
        9,
        4,
        0,
        0,
        1,
        3,
        1,
        1,
        0, // interface 0: HID, boot, keyboard
        9,
        0x21,
        0x11,
        1,
        0,
        1,
        0x22,
        8,
        0, // HID: a report of 8 bytes
        7,
        5,
        0x81,
        3,
        w as u8,
        (w >> 8) as u8,
        4, // interrupt IN 1
    ];
    if let Some((max_burst, per_interval)) = companion {
        c.extend([
            6,
            DESC_SS_COMPANION,
            max_burst,
            0,
            per_interval as u8,
            (per_interval >> 8) as u8,
        ]);
    }
    c[2] = c.len() as u8;
    c
}

#[test]
fn a_hid_endpoint_keeps_the_high_speed_bits_of_its_largest_packet() {
    let (_, ifaces) = hid_interfaces(&hid_config(1024 | 2 << 11, None));
    assert_eq!(ifaces[0].endpoint.1, 1024, "the packet is the low 11 bits");
    assert_eq!(
        ifaces[0].burst,
        Burst {
            extra: 2,
            companion: None
        },
        "and bits 12:11 are kept, not masked off and thrown away"
    );
}

#[test]
fn a_hid_endpoint_reads_the_superspeed_companion_that_follows_it() {
    let (_, ifaces) = hid_interfaces(&hid_config(1024, Some((3, 4096))));
    assert_eq!(ifaces[0].burst.companion, Some((3, 4096)));
    // A second companion, which no conforming device sends, does not
    // overwrite the one that belongs to the endpoint.
    let mut config = hid_config(1024, Some((3, 4096)));
    config.extend([6, DESC_SS_COMPANION, 9, 0, 0, 0]);
    config[2] = config.len() as u8;
    assert_eq!(
        hid_interfaces(&config).1[0].burst.companion,
        Some((3, 4096))
    );
}

#[test]
fn a_companion_before_any_endpoint_belongs_to_nothing() {
    let mut config = vec![
        9,
        2,
        24,
        0,
        1,
        1,
        0,
        0xa0,
        50, // configuration 1
        9,
        4,
        0,
        0,
        1,
        3,
        1,
        1,
        0, // interface 0: HID
        6,
        DESC_SS_COMPANION,
        9,
        0,
        0,
        0, // a companion with no endpoint
    ];
    config[2] = config.len() as u8;
    assert_eq!(hid_interfaces(&config).1, [], "no endpoint, no interface");
}

#[test]
fn a_hub_reads_the_companion_of_its_status_change_endpoint() {
    let mut config = vec![
        9,
        2,
        0,
        0,
        1,
        1,
        0,
        0xe0,
        0, // configuration 1
        9,
        4,
        0,
        0,
        1,
        9,
        0,
        0,
        0, // interface 0: hub
        7,
        5,
        0x81,
        3,
        2,
        0,
        8, // interrupt IN 1, 2 bytes
        6,
        DESC_SS_COMPANION,
        0,
        0,
        2,
        0, // bMaxBurst 0, 2 bytes an interval
    ];
    config[2] = config.len() as u8;
    let (addr, mps, b_interval, burst) = class_interrupt_in(&config, CLASS_HUB).unwrap();
    assert_eq!((addr, mps, b_interval), (0x81, 2, 8));
    assert_eq!(burst.companion, Some((0, 2)));
}

#[test]
fn a_disk_whose_last_block_is_the_largest_there_is_has_no_size() {
    assert_eq!(disk_sectors(7, SECTOR as u32), Ok(8));
    assert_eq!(disk_sectors(0, SECTOR as u32), Ok(1));
    assert_eq!(disk_sectors(u32::MAX as u64, SECTOR as u32), Ok(1 << 32));
    // `last + 1` was zero, and a disk of no sectors is served as though it
    // were empty: what someone about to write an image to it sees.
    let why = disk_sectors(u64::MAX, SECTOR as u32).unwrap_err();
    assert!(why.contains("largest there is"), "{why}");
    // And the block size is still the first thing asked about.
    for block in [0, 256, 1024, 4096, u32::MAX] {
        let why = disk_sectors(7, block).unwrap_err();
        assert!(why.contains(&format!("{block} bytes")), "{why}");
    }
}

#[test]
fn a_range_that_does_not_fit_the_ten_byte_command_uses_the_sixteen_byte_one() {
    let ten = |c: &[u8]| c.len() == 10;
    // The ordinary case stays the ordinary case.
    assert!(ten(&scsi_rw(false, 0, 8)));
    assert!(
        ten(&scsi_rw(true, u32::MAX as u64 - 8, 8)),
        "ends right at it"
    );
    // One block past it: READ(16).
    assert!(!ten(&scsi_rw(false, u32::MAX as u64 - 7, 8)));
    // The top of the 64-bit range: the sum wraps, and a wrapped sum used
    // to pick READ(10), which cannot name that LBA at all.
    assert!(!ten(&scsi_rw(false, u64::MAX, 1)));
    assert!(!ten(&scsi_rw(false, u64::MAX - 3, 8)));
    assert!(!ten(&scsi_rw(true, u64::MAX, u32::MAX)));
    // And the 16-byte command names the LBA whole.
    let c = scsi_rw(false, u64::MAX - 3, 8);
    assert_eq!(c[0], 0x88);
    assert_eq!(
        u64::from_be_bytes(c[2..10].try_into().unwrap()),
        u64::MAX - 3
    );
    assert_eq!(u32::from_be_bytes(c[10..14].try_into().unwrap()), 8);
    // A count past 16 bits needs the 16-byte one whatever the LBA.
    assert!(!ten(&scsi_rw(false, 0, u16::MAX as u32 + 1)));
}

#[test]
fn a_hub_with_more_ports_than_a_route_string_names_says_so() {
    // Four bits a tier, and 0 means "not through a hub".
    assert_eq!(ROUTE_PORTS, 15);
    assert_eq!(child_route(0, 0, ROUTE_PORTS), Some(15));
    assert_eq!(child_route(0, 0, 16), Some(15), "a port past it says 15");
}

#[test]
fn a_periodic_endpoint_context_carries_its_burst_and_its_interval_payload() {
    // A full-speed boot keyboard, the simple case: 8 bytes every 4 ms.
    let w = interrupt_in_context(SPEED_FULL, 4, 8, Burst::default());
    assert_eq!(w[0] >> 16 & 0xff, interval(SPEED_FULL, 4), "Interval");
    assert_eq!(w[1] & 0x6, 3 << 1, "CErr 3");
    assert_eq!(w[1] >> 3 & 0x7, 7, "interrupt IN");
    assert_eq!(w[1] >> 8 & 0xff, 0, "Max Burst Size");
    assert_eq!(w[1] >> 16, 8, "Max Packet Size");
    assert_eq!(w[2] & 0xffff, 8, "Average TRB Length: one buffer");
    assert_eq!(w[2] >> 16, 8, "Max ESIT Payload Lo");
    // High-Speed, three transactions a microframe: the burst reaches the
    // context, and the payload is the whole interval, not one packet.
    let w = interrupt_in_context(SPEED_HIGH, 4, 1024, Burst::of(1024 | 2 << 11));
    assert_eq!(w[1] >> 8 & 0xff, 2, "Max Burst Size");
    assert_eq!(w[1] >> 16, 1024, "Max Packet Size");
    assert_eq!(w[2] >> 16, 3072, "Max ESIT Payload Lo");
    // SuperSpeed, from its companion.
    let burst = Burst {
        extra: 0,
        companion: Some((3, 4096)),
    };
    let w = interrupt_in_context(SPEED_SUPER, 1, 1024, burst);
    assert_eq!(w[1] >> 8 & 0xff, 3, "Max Burst Size");
    assert_eq!(w[2] >> 16, 4096, "Max ESIT Payload Lo");
    // An endpoint that says it moves nothing still gets a packet of one,
    // because a context of zero is one the controller refuses.
    let w = interrupt_in_context(SPEED_FULL, 0, 0, Burst::default());
    assert_eq!(w[1] >> 16, 1);
    assert_eq!(w[2] & 0xffff, 1);
}

/// A hub interface with an interrupt OUT and a bulk IN before its interrupt
/// IN: only the interrupt IN is the status change endpoint. A walk that
/// took any endpoint of attributes `x | 3`, or of either direction, would
/// poll the wrong pipe and never hear a port change. And an endpoint of
/// an interface of another class, before the hub's, is not the hub's.
#[test]
fn the_interrupt_in_of_the_class_is_taken_and_no_other_endpoint() {
    let mut config = vec![
        9, 2, 0, 0, 2, 1, 0, 0xe0, 0, // configuration, two interfaces
        9, 4, 0, 0, 1, 3, 0, 0, 0, // interface 0: HID
        7, 5, 0x84, 3, 8, 0, 10, // its interrupt IN 4: not the hub's
        9, 4, 1, 0, 3, 9, 0, 0, 0, // interface 1: hub, three endpoints
        7, 5, 0x01, 3, 8, 0, 4, // interrupt OUT 1
        7, 5, 0x82, 2, 0, 2, 0, // bulk IN 2
        7, 5, 0x83, 3, 2, 0, 12, // interrupt IN 3, 2 bytes, bInterval 12
    ];
    config[2] = config.len() as u8;
    let (addr, mps, b_interval, _) = class_interrupt_in(&config, CLASS_HUB).unwrap();
    assert_eq!((addr, mps, b_interval), (0x83, 2, 12));
    // With the interrupt IN taken away, the hub has none.
    let cut = config.len() - 7;
    config.truncate(cut);
    config[2] = config.len() as u8;
    assert_eq!(class_interrupt_in(&config, CLASS_HUB), None);
}

/// A command to a USB 2 (or slower) disk moves 128 KiB at most, one to a
/// SuperSpeed disk 1 MiB: the controller is held for the whole command.
#[test]
fn a_disk_command_is_sized_by_the_speed_of_the_disk() {
    for speed in [SPEED_LOW, SPEED_FULL, SPEED_HIGH] {
        assert_eq!(command_bytes(speed), 128 * 1024, "speed {speed}");
    }
    for speed in [SPEED_SUPER, SPEED_SUPER_PLUS] {
        assert_eq!(command_bytes(speed), 1024 * 1024, "speed {speed}");
    }
}
