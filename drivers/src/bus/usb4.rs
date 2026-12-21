//! What a USB4 or Thunderbolt host looks like on the PCI bus, and what
//! Eclipse can honestly say about one.
//!
//! **Nothing here drives anything.** USB4 is not another speed: it is a
//! tunnel, with a bus of its own underneath (routers, adapters, paths) and
//! USB 3 riding inside it. Whoever enumerates those routers and builds the
//! tunnels is the *connection manager*, and it is either the platform
//! firmware or the operating system. Eclipse is neither, and this module
//! does not make it one. It exists so that a USB4 host stops being an
//! unnamed line nobody prints: a function of class `0c0340`, or a
//! Thunderbolt host interface, used to go past the scan without a driver
//! and without a word, which is indistinguishable from not being there.
//!
//! ## Why Eclipse cannot be the connection manager today
//!
//! A software connection manager is not merely a lot of code: the platform
//! has to *grant* native USB4 control, and it grants it through an ACPI
//! `_OSC` on the host router --- `tb_acpi_is_native()` in Linux, which is
//! `osc_sb_native_usb4_support_confirmed && osc_sb_native_usb4_control`.
//! Asking for it means evaluating AML, and **Eclipse has no AML
//! interpreter** (`kernel-hal` reads the static tables --- `RSDP`, `XSDT`,
//! `FADT`, `MADT` --- and nothing executes the `DSDT`; the S5 path says so
//! in as many words). So the grant is never asked for and never given,
//! which leaves the firmware's connection manager in charge.
//!
//! That is not the bad case. On a firmware connection manager the USB 3
//! tunnel is up before anything of ours runs --- it is why the USB ports of
//! a dock work in the BIOS --- and what is behind it arrives at one of the
//! host's own xHCI controllers as an ordinary USB 3.2 device, through
//! `tools/eclipse-udrivers` like every other device. The case this module
//! names and does not fix is the other one: a host whose connection manager
//! was meant to be the operating system's (AMD, ASMedia, Intel from Lunar
//! Lake on), where nothing builds the tunnel and the ports stay dead.

/// The PCI class of a serial bus controller, and the USB subclass: the two
/// bytes every USB host controller shares.
pub const CLASS_SERIAL_BUS: u8 = 0x0c;
pub const SUBCLASS_USB: u8 = 0x03;

/// The programming interfaces of the USB subclass. `XHCI` is the one
/// Eclipse drives; `USB4` is the USB4 host interface, which is a different
/// device behind the same two class bytes (Linux calls the pair
/// `PCI_CLASS_SERIAL_USB_USB4`, `0x0c0340`).
pub const PROG_IF_UHCI: u8 = 0x00;
pub const PROG_IF_OHCI: u8 = 0x10;
pub const PROG_IF_EHCI: u8 = 0x20;
pub const PROG_IF_XHCI: u8 = 0x30;
pub const PROG_IF_USB4: u8 = 0x40;

/// Where a Thunderbolt 3 host interface hides instead: class `0x088000`,
/// "system peripheral, other", which is also the class of a dozen chips
/// that have nothing to do with USB. The class alone proves nothing here;
/// only the identity does, which is why [`NHI`] is a table and not a range.
pub const CLASS_SYSTEM_PERIPHERAL: u8 = 0x08;
pub const SUBCLASS_SYSTEM_OTHER: u8 = 0x80;

/// Intel's PCI vendor id, the only vendor that ever shipped a Thunderbolt
/// host interface under [`CLASS_SYSTEM_PERIPHERAL`]: every USB4 host of
/// every other vendor carries [`PROG_IF_USB4`] and needs no table.
pub const INTEL: u16 = 0x8086;

/// Who the connection manager of a host is, which is the whole question:
/// with [`Cm::Firmware`] the tunnels are already built when Eclipse starts
/// and the devices inside them come out of an xHCI by themselves; with
/// [`Cm::System`] they are the operating system's to build, and Eclipse
/// does not build them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cm {
    /// A firmware connection manager drives it (Thunderbolt 3 and 4 hosts
    /// on a PC, where the OS only ever approved devices through the
    /// firmware's mailbox).
    Firmware,
    /// The operating system is expected to drive it.
    System,
    /// Which one it is cannot be told from the PCI identity alone: the
    /// platform answers that in AML, and Eclipse cannot ask.
    Unknown,
}

/// A PCI function that belongs to a USB4 or Thunderbolt host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Host {
    /// What the function is, in words fit for a log line.
    pub what: &'static str,
    /// Whose the connection manager is, as far as the identity says.
    pub cm: Cm,
}

/// Intel's Thunderbolt host interfaces, by device id: the ones that sit
/// under [`CLASS_SYSTEM_PERIPHERAL`] rather than under
/// [`PROG_IF_USB4`], taken from Linux's `drivers/thunderbolt/nhi.h`. Only
/// the *host* interfaces are here; the bridges beside them are ordinary
/// PCI bridges and the scan already names those.
///
/// Everything in this table up to and including Maple Ridge is Thunderbolt
/// 3 or 4 with a firmware connection manager on a PC. From Ice Lake on the
/// host interface is on the CPU package and the platform may hand native
/// control to the operating system, so those are [`Cm::Unknown`] --- the
/// answer is in `_OSC`, not in the id.
const NHI: &[(u16, &str, Cm)] = &[
    (0x157d, "Thunderbolt 2 (Win Ridge)", Cm::Firmware),
    (0x15bf, "Thunderbolt 3 (Alpine Ridge LP)", Cm::Firmware),
    (0x15d2, "Thunderbolt 3 (Alpine Ridge 4C)", Cm::Firmware),
    (0x15d9, "Thunderbolt 3 (Alpine Ridge 2C)", Cm::Firmware),
    (
        0x15dc,
        "Thunderbolt 3 (Alpine Ridge LP, USB only)",
        Cm::Firmware,
    ),
    (
        0x15dd,
        "Thunderbolt 3 (Alpine Ridge, USB only)",
        Cm::Firmware,
    ),
    (
        0x15de,
        "Thunderbolt 3 (Alpine Ridge C, USB only)",
        Cm::Firmware,
    ),
    (0x15e8, "Thunderbolt 3 (Titan Ridge 2C)", Cm::Firmware),
    (0x15eb, "Thunderbolt 3 (Titan Ridge 4C)", Cm::Firmware),
    (0x1134, "Thunderbolt 4 (Maple Ridge 2C)", Cm::Firmware),
    (0x1137, "Thunderbolt 4 (Maple Ridge 4C)", Cm::Firmware),
    (0x5781, "Thunderbolt 5 (Barlow Ridge, 80G)", Cm::Unknown),
    (0x5784, "Thunderbolt 5 (Barlow Ridge, 40G)", Cm::Unknown),
    (0x8a0d, "USB4 (Ice Lake)", Cm::Unknown),
    (0x8a17, "USB4 (Ice Lake)", Cm::Unknown),
    (0x9a1b, "USB4 (Tiger Lake)", Cm::Unknown),
    (0x9a1d, "USB4 (Tiger Lake)", Cm::Unknown),
    (0x9a1f, "USB4 (Tiger Lake H)", Cm::Unknown),
    (0x9a21, "USB4 (Tiger Lake H)", Cm::Unknown),
    (0x463e, "USB4 (Alder Lake)", Cm::Unknown),
    (0x466d, "USB4 (Alder Lake)", Cm::Unknown),
    (0xa73e, "USB4 (Raptor Lake)", Cm::Unknown),
    (0xa76d, "USB4 (Raptor Lake)", Cm::Unknown),
    (0x7eb2, "USB4 (Meteor Lake M)", Cm::Unknown),
    (0x7ec2, "USB4 (Meteor Lake P)", Cm::Unknown),
    (0x7ec3, "USB4 (Meteor Lake P)", Cm::Unknown),
    (0xa833, "USB4 (Lunar Lake)", Cm::System),
    (0xa834, "USB4 (Lunar Lake)", Cm::System),
    (0xe333, "USB4 (Panther Lake M)", Cm::System),
    (0xe334, "USB4 (Panther Lake M)", Cm::System),
    (0xe433, "USB4 (Panther Lake P)", Cm::System),
    (0xe434, "USB4 (Panther Lake P)", Cm::System),
    (0x4d33, "USB4 (Wildcat Lake)", Cm::System),
];

/// Whether a PCI function is part of a USB4 or Thunderbolt host, by its
/// class bytes and its identity.
///
/// Two kinds answer yes, and the asymmetry is the point. A USB4 host
/// interface says so in its class (`0c0340`) whoever made it, so no table
/// can go out of date; a Thunderbolt host interface hides under "system
/// peripheral, other", a class shared with chips that are not USB at all,
/// so it is recognised **only** by a known Intel identity. A function of
/// that class with an unknown id is not reported, which is the right way
/// round: a missing line costs a question, a wrong one costs a diagnosis.
pub fn host_function(
    class: u8,
    subclass: u8,
    prog_if: u8,
    vendor: u16,
    device: u16,
) -> Option<Host> {
    if class == CLASS_SERIAL_BUS && subclass == SUBCLASS_USB && prog_if == PROG_IF_USB4 {
        return Some(Host {
            what: "a USB4 host interface",
            // Which is which is in `_OSC`; a USB4 host interface by class
            // is as likely to be an AMD or ASMedia part whose manager is
            // the system's as an Intel one whose manager is the firmware.
            cm: Cm::Unknown,
        });
    }
    if class == CLASS_SYSTEM_PERIPHERAL && subclass == SUBCLASS_SYSTEM_OTHER && vendor == INTEL {
        if let Some((_, what, cm)) = NHI.iter().find(|(id, _, _)| *id == device) {
            return Some(Host { what, cm: *cm });
        }
    }
    None
}

/// What the scan says about a host it found, after the name: whether
/// anything will drive it, and what that means for the USB devices behind
/// it. One sentence per outcome, because this line is the only thing a
/// person has to go on --- there is no `/sys/bus/thunderbolt` to read
/// afterwards.
pub fn what_it_means(cm: Cm) -> &'static str {
    match cm {
        Cm::Firmware => {
            "its firmware builds the tunnels, so USB devices behind it arrive at an xHCI of their own"
        }
        Cm::System => {
            "its tunnels are the system's to build and Eclipse does not build them: USB devices behind it will not appear"
        }
        Cm::Unknown => {
            "whether its firmware builds the tunnels is answered in AML, which Eclipse cannot read"
        }
    }
}

#[cfg(test)]
mod tests;
