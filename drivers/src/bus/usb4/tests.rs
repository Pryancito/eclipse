//! What [`host_function`] may and may not claim.
//!
//! The whole value of this module is that its line is trustworthy: it is
//! read by someone with no other way to find out what is on their bus. So
//! the tests are about the two ways it could lie --- naming a function that
//! is not a USB4 host, and saying the wrong thing about whose the
//! connection manager is --- rather than about the happy path.

use super::*;

/// The xHCI Eclipse actually drives, which shares class and subclass with a
/// USB4 host interface and differs only in the programming interface. If
/// this one were ever claimed, every machine in the world would be reported
/// as having USB4.
#[test]
fn an_xhci_controller_is_not_a_usb4_host() {
    assert_eq!(
        host_function(CLASS_SERIAL_BUS, SUBCLASS_USB, PROG_IF_XHCI, INTEL, 0xa36d),
        None
    );
}

/// The three older USB controllers, for the same reason.
#[test]
fn the_legacy_usb_controllers_are_not_usb4_hosts() {
    for prog_if in [PROG_IF_UHCI, PROG_IF_OHCI, PROG_IF_EHCI] {
        assert_eq!(
            host_function(CLASS_SERIAL_BUS, SUBCLASS_USB, prog_if, INTEL, 0x1e2d),
            None,
            "prog_if {:#04x}",
            prog_if
        );
    }
}

/// A USB4 host interface is told by its class alone, whoever made it: the
/// AMD and ASMedia parts carry no identity this module knows.
#[test]
fn a_usb4_host_interface_is_known_by_its_class_whoever_made_it() {
    for vendor in [INTEL, 0x1022, 0x1b21] {
        let host = host_function(CLASS_SERIAL_BUS, SUBCLASS_USB, PROG_IF_USB4, vendor, 0x1234)
            .expect("class 0c0340 is a USB4 host interface");
        assert_eq!(host.what, "a USB4 host interface");
        // And nothing in the class says whose the connection manager is.
        assert_eq!(host.cm, Cm::Unknown);
    }
}

/// `0x40` under another subclass of the serial bus class is not a USB
/// controller at all (`0c0540` would be a SMBus one), and the class byte
/// alone is shared with a dozen buses.
#[test]
fn the_programming_interface_alone_claims_nothing() {
    assert_eq!(
        host_function(CLASS_SERIAL_BUS, 0x05, PROG_IF_USB4, INTEL, 0x1234),
        None,
        "another subclass of the serial bus class"
    );
    assert_eq!(
        host_function(0x0d, SUBCLASS_USB, PROG_IF_USB4, INTEL, 0x1234),
        None,
        "another class"
    );
}

/// A Thunderbolt 3 host interface, which is what a desktop with a Titan
/// Ridge add-in card has: recognised, and its tunnels are its firmware's.
#[test]
fn a_titan_ridge_host_interface_is_the_firmwares() {
    let host = host_function(
        CLASS_SYSTEM_PERIPHERAL,
        SUBCLASS_SYSTEM_OTHER,
        0x00,
        INTEL,
        0x15eb,
    )
    .expect("8086:15eb is the Titan Ridge 4C host interface");
    assert_eq!(host.what, "Thunderbolt 3 (Titan Ridge 4C)");
    assert_eq!(host.cm, Cm::Firmware);
}

/// From Lunar Lake on, the host interface is the system's to drive, and
/// that is the case where the ports stay dead.
#[test]
fn a_lunar_lake_host_interface_is_the_systems() {
    let host = host_function(
        CLASS_SYSTEM_PERIPHERAL,
        SUBCLASS_SYSTEM_OTHER,
        0x00,
        INTEL,
        0xa833,
    )
    .expect("8086:a833 is a Lunar Lake host interface");
    assert_eq!(host.cm, Cm::System);
}

/// "System peripheral, other" is shared with chips that have nothing to do
/// with USB, so an identity the table does not list says nothing. Claiming
/// one of those would turn an unrelated chip into a USB4 host in the log.
#[test]
fn an_unlisted_system_peripheral_is_not_claimed() {
    assert_eq!(
        host_function(
            CLASS_SYSTEM_PERIPHERAL,
            SUBCLASS_SYSTEM_OTHER,
            0x00,
            INTEL,
            0x9d14
        ),
        None
    );
}

/// And the vendor is checked, not assumed: another vendor's chip of that
/// class may well carry a device id that Intel also used.
#[test]
fn another_vendors_system_peripheral_is_not_claimed() {
    assert_eq!(
        host_function(
            CLASS_SYSTEM_PERIPHERAL,
            SUBCLASS_SYSTEM_OTHER,
            0x00,
            0x1022,
            0x15eb
        ),
        None
    );
}

/// The subclass is checked too: `0x08` with another subclass is a timer, a
/// DMA controller or an interrupt controller.
#[test]
fn another_subclass_of_the_system_class_is_not_claimed() {
    assert_eq!(
        host_function(CLASS_SYSTEM_PERIPHERAL, 0x00, 0x00, INTEL, 0x15eb),
        None
    );
}

/// A table with the same id twice would make which name is printed depend
/// on the order of the rows, and a row's name is what a person reads.
#[test]
fn no_identity_is_listed_twice() {
    for (i, (id, _, _)) in NHI.iter().enumerate() {
        assert!(
            !NHI[..i].iter().any(|(seen, _, _)| seen == id),
            "{:#06x} is listed twice",
            id
        );
    }
}

/// Every row has to be reachable and has to say something: a zero id or an
/// empty name is a row that only makes the table longer.
#[test]
fn every_row_names_something() {
    for (id, what, _) in NHI {
        assert_ne!(*id, 0, "a device id of zero");
        assert!(!what.is_empty(), "{:#06x} has no name", id);
        let found = host_function(
            CLASS_SYSTEM_PERIPHERAL,
            SUBCLASS_SYSTEM_OTHER,
            0x00,
            INTEL,
            *id,
        );
        assert_eq!(found.map(|h| h.what), Some(*what), "{:#06x}", id);
    }
}

/// The three sentences have to be three: the whole point of telling the
/// cases apart is that they do not mean the same thing, and the one that
/// matters --- the system's to build --- has to say that the devices will
/// not turn up, because that is the symptom a person would otherwise spend
/// an evening on.
#[test]
fn each_case_says_something_of_its_own() {
    let firmware = what_it_means(Cm::Firmware);
    let system = what_it_means(Cm::System);
    let unknown = what_it_means(Cm::Unknown);
    assert_ne!(firmware, system);
    assert_ne!(system, unknown);
    assert_ne!(firmware, unknown);
    assert!(
        system.contains("not appear"),
        "the system's case has to name the symptom: {}",
        system
    );
    assert!(
        firmware.contains("xHCI"),
        "the firmware's case has to say where the devices turn up: {}",
        firmware
    );
}

/// The line the scan composes has to fit the 256-byte bound of a `dmesg`
/// line, or the longest name in the table would be the one that comes out
/// cut --- and the longest names are the ones that took the most finding
/// out. Composed here the same way `bus::pci` composes it, so that growing
/// a row past the bound fails here and not on the one machine that has
/// that chip.
#[test]
fn the_longest_line_it_can_compose_fits_a_dmesg_line() {
    let longest = NHI
        .iter()
        .map(|(_, what, _)| what.len())
        .chain(core::iter::once("a USB4 host interface".len()))
        .max()
        .unwrap();
    let meaning = [Cm::Firmware, Cm::System, Cm::Unknown]
        .iter()
        .map(|cm| what_it_means(*cm).len())
        .max()
        .unwrap();
    // "usb4: bb:dd.f vvvv:dddd is <what>; nothing here drives it, <why>\n"
    let line = "usb4: ".len()
        + "00:1d.0 ".len()
        + "8086:15eb ".len()
        + "is ".len()
        + longest
        + "; nothing here drives it, ".len()
        + meaning
        + 1;
    assert!(line <= 256, "the longest line is {} bytes", line);
}

/// And the class byte itself, written out rather than taken from the
/// constant: a test that passes [`CLASS_SYSTEM_PERIPHERAL`] follows the
/// constant wherever it goes, so it cannot notice the constant being wrong.
/// `0x0c80` is the serial bus class with the "other" subclass, which is the
/// nearest neighbour the two bytes have.
#[test]
fn the_system_class_is_what_the_table_is_read_under() {
    assert_eq!(CLASS_SYSTEM_PERIPHERAL, 0x08, "system peripheral");
    assert_eq!(
        host_function(0x0c, SUBCLASS_SYSTEM_OTHER, 0x00, INTEL, 0x15eb),
        None,
        "the serial bus class with the other subclass"
    );
    assert_eq!(
        host_function(0x08, SUBCLASS_SYSTEM_OTHER, 0x00, INTEL, 0x15eb).map(|h| h.what),
        Some("Thunderbolt 3 (Titan Ridge 4C)"),
        "and 0x0880 is the one that is read"
    );
}
