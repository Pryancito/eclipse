//! What this driver tells the kernel about the devices on its controller, so
//! that `/sys/bus/usb/devices` -- and so `lsusb` -- has something to list.
//!
//! The kernel's USB stack is not registered when the xHCI is driven from here
//! (which is the default), so nothing in the kernel had ever seen one of these
//! devices and `lsusb` answered "No such file or directory" on a machine with
//! five controllers and a keyboard, a mouse and a stick on them. This driver
//! read every descriptor itself to enumerate them; `ECLIPSE_USB_ANNOUNCE`
//! hands that reading over.
//!
//! The record is taken **as soon as the device descriptor is read**, before
//! this driver decides whether it drives anything on the device: a webcam, an
//! LED controller or anything else with no boot-HID and no disk interface is
//! still a device plugged into the machine, and `lsusb` is how you find out it
//! is there. The kernel-side format is
//! `linux-object/src/fs/sysfs/usb.rs`.

/// One device, as the kernel is told about it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Seen {
    /// Its slot, which is what ties the record to the device: the record
    /// goes when the slot is disabled.
    pub slot: u8,
    /// Its port path, dot-separated from the root port down (`2`, `2.4`):
    /// `devpath` on Linux, and half of the directory's name.
    pub path: String,
    pub vendor: u16,
    pub product: u16,
    /// `bcdDevice` and `bcdUSB`.
    pub bcd_device: u16,
    pub version: u16,
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
    /// `bNumInterfaces` of the configuration this driver uses.
    pub interfaces: u8,
    /// The port's speed as the controller reports it (`PORTSC`), not in
    /// Mbit/s: [`speed_text`] turns it into what sysfs says.
    pub speed: u32,
    pub maker: String,
    pub name: String,
    pub serial: String,
}

impl Seen {
    /// Its address on the bus, `DEVNUM`: its slot, one up. The controller
    /// hands out one slot per device and never two alike, and slots start
    /// at 1 -- which is the root hub's number, as on Linux, where the root
    /// hub is device 1 and what is plugged in counts from 2. With the slot
    /// as it was, the first device and the root hub were both
    /// `Bus 001 Device 001`. `None` past 127, the most a USB address can
    /// be, which the kernel turns down.
    pub fn devnum(&self) -> Option<u32> {
        let n = self.slot as u32 + 1;
        (n <= MAX_DEVNUM).then_some(n)
    }

    /// Its line of the announcement, or `None` for a device with no
    /// address to give it ([`Seen::devnum`]).
    pub fn line(&self) -> Option<String> {
        Some(format!(
            "{}\t{}\t{:04x}\t{:04x}\t{:04x}\t{:04x}\t{:02x}\t{:02x}\t{:02x}\t{}\t{}\t{}\t{}\t{}",
            self.devnum()?,
            self.path,
            self.vendor,
            self.product,
            self.bcd_device,
            self.version,
            self.class,
            self.subclass,
            self.protocol,
            self.interfaces,
            speed_text(self.speed),
            clean(&self.maker),
            clean(&self.name),
            clean(&self.serial),
        ))
    }
}

/// The highest `DEVNUM`: a USB address is 7 bits, and the kernel refuses a
/// whole announcement with a number past it.
pub const MAX_DEVNUM: u32 = 127;

/// A string descriptor with nothing in it that the format -- or a file in
/// `/sys` -- cannot carry. A device says what it likes in its strings, and a
/// tab in one of them would move every field after it along, a newline would
/// make it two devices; the kernel turns a control character down, which
/// would lose the whole announcement and with it every other device.
///
/// One test covers all three: a tab and a newline **are** control characters
/// (both are in Unicode's `Cc`), so `is_control` is the whole guard and a
/// second check for `\t` beside it would be dead code.
fn clean(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .chars()
        .take(120)
        .collect()
}

/// The PORTSC speed id as `/sys/bus/usb/devices/*/speed` spells it, in
/// Mbit/s (xHCI 1.2 §7.2.2.1.1, and Linux's `usb_speed_string`). An id this
/// driver does not know is empty, which is the kernel's "unknown".
pub fn speed_text(speed: u32) -> &'static str {
    match speed {
        1 => "12",    // full
        2 => "1.5",   // low
        3 => "480",   // high
        4 => "5000",  // SuperSpeed
        5 => "10000", // SuperSpeedPlus
        _ => "",
    }
}

/// The whole announcement for the controller at `bdf`: its PCI address, then
/// a line per device.
pub fn announcement(bdf: &str, seen: &[Seen]) -> String {
    let mut text = String::from(bdf);
    text.push('\n');
    // A device with no number to give it is left out rather than losing
    // every other device with it.
    for line in seen.iter().filter_map(Seen::line) {
        text.push_str(&line);
        text.push('\n');
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keyboard() -> Seen {
        Seen {
            slot: 3,
            path: String::from("2"),
            vendor: 0x1a2c,
            product: 0x2d23,
            bcd_device: 0x0110,
            version: 0x0110,
            class: 0,
            subclass: 0,
            protocol: 0,
            interfaces: 2,
            speed: 1,
            maker: String::from("DaKai"),
            name: String::from("USB Keyboard"),
            serial: String::new(),
        }
    }

    #[test]
    fn a_device_is_the_fourteen_fields_the_kernel_parses() {
        assert_eq!(
            keyboard().line().unwrap(),
            "4\t2\t1a2c\t2d23\t0110\t0110\t00\t00\t00\t2\t12\tDaKai\tUSB Keyboard\t"
        );
        assert_eq!(keyboard().line().unwrap().split('\t').count(), 14);
    }

    #[test]
    fn the_announcement_opens_with_the_controller() {
        let text = announcement("00:14.0", &[keyboard(), keyboard()]);
        let mut lines = text.lines();
        assert_eq!(lines.next().unwrap(), "00:14.0");
        assert_eq!(lines.count(), 2);
        // A controller with nothing on it is still a controller.
        assert_eq!(announcement("00:14.0", &[]), "00:14.0\n");
    }

    /// A tab or a newline in a string descriptor would move every field
    /// after it, and a control character makes the kernel turn the whole
    /// announcement down -- losing every other device with it.
    #[test]
    fn a_device_cannot_break_the_format_with_its_own_name() {
        let nasty = Seen {
            maker: String::from("Da\tKai\n"),
            name: String::from("  USB\u{7}Keyboard  "),
            ..keyboard()
        };
        let line = nasty.line().unwrap();
        assert_eq!(line.split('\t').count(), 14);
        assert!(!line.contains('\n'));
        let f: Vec<&str> = line.split('\t').collect();
        assert_eq!(f[11], "DaKai");
        assert_eq!(f[12], "USBKeyboard");
    }

    #[test]
    fn a_name_longer_than_a_name_is_cut_and_not_dropped() {
        let long = Seen {
            name: "x".repeat(400),
            ..keyboard()
        };
        let f: Vec<String> = long.line().unwrap().split('\t').map(String::from).collect();
        assert_eq!(f[12].len(), 120);
    }

    /// The root hub is device 1 of its bus (the kernel lists it), and the
    /// first slot a controller hands out is 1 too: the first device plugged
    /// in and the root hub were both `Bus 001 Device 001` in `lsusb`.
    #[test]
    fn no_device_takes_the_root_hub_s_number() {
        let first = Seen {
            slot: 1,
            ..keyboard()
        };
        assert_eq!(first.devnum(), Some(2));
        let f: Vec<String> = first
            .line()
            .unwrap()
            .split('\t')
            .map(String::from)
            .collect();
        assert_eq!(f[0], "2");
    }

    /// A slot whose number would pass the 127 a USB address can be is left
    /// out, and the devices beside it are still announced: the kernel turns
    /// down a whole announcement with one bad line in it.
    #[test]
    fn a_device_with_no_address_left_does_not_lose_the_others() {
        let last = Seen {
            slot: 126,
            ..keyboard()
        };
        let past = Seen {
            slot: 127,
            ..keyboard()
        };
        assert_eq!(last.devnum(), Some(127));
        assert_eq!(past.devnum(), None);
        let text = announcement("00:14.0", &[keyboard(), past, last]);
        let numbers: Vec<&str> = text
            .lines()
            .skip(1)
            .map(|l| l.split('\t').next().unwrap())
            .collect();
        assert_eq!(numbers, ["4", "127"]);
    }

    #[test]
    fn every_speed_the_controller_reports_has_the_spelling_sysfs_wants() {
        assert_eq!(speed_text(1), "12");
        assert_eq!(speed_text(2), "1.5");
        assert_eq!(speed_text(3), "480");
        assert_eq!(speed_text(4), "5000");
        assert_eq!(speed_text(5), "10000");
        // Not a speed this controller reports: the kernel's "unknown", and
        // not a guess that would read as a real speed.
        assert_eq!(speed_text(0), "");
        assert_eq!(speed_text(15), "");
    }
}
