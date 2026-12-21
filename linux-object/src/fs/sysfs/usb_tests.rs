//! `/sys/bus/usb/devices`, measured against the program that reads it.
//!
//! The only consumer of this tree in the image is busybox's `lsusb`
//! (`util-linux/lsusb.c`), so most of these tests are that program: walk the
//! directory the way `recursive_action` walks it, read a `uevent` the way
//! `config_read` reads it, and assert on the line it would print. A tree that
//! is merely "like Linux's" is not enough -- two of its properties (symlinks,
//! and `DEVTYPE` not being first) are the difference between a full listing
//! and no output at all.

use super::usb::*;
use super::*;
use alloc::vec;

/// The registry is one global, so the tests that touch it take turns and
/// each starts from empty.
static TURN: Mutex<()> = Mutex::new(());

fn with_registry<T>(f: impl FnOnce() -> T) -> T {
    let _turn = TURN.lock();
    super::usb::clear_for_test();
    let out = f();
    super::usb::clear_for_test();
    out
}

/// A device line as a driver writes it.
fn line(dev: &UsbDevice) -> String {
    format!(
        "{}\t{}\t{:04x}\t{:04x}\t{:04x}\t{:04x}\t{:02x}\t{:02x}\t{:02x}\t{}\t{}\t{}\t{}\t{}",
        dev.devnum,
        dev.devpath,
        dev.vendor,
        dev.product,
        dev.bcd_device,
        dev.version,
        dev.class,
        dev.subclass,
        dev.protocol,
        dev.interfaces,
        dev.speed,
        dev.manufacturer,
        dev.product_name,
        dev.serial,
    )
}

/// Moebius's keyboard, as `udrv-xhci` sees it on port 2 of `00:14.0`.
fn keyboard() -> UsbDevice {
    UsbDevice {
        devnum: 3,
        devpath: String::from("2"),
        vendor: 0x1a2c,
        product: 0x2d23,
        bcd_device: 0x0110,
        version: 0x0110,
        class: 0,
        subclass: 0,
        protocol: 0,
        interfaces: 2,
        speed: String::from("12"),
        manufacturer: String::from("DaKai"),
        product_name: String::from("USB Keyboard"),
        serial: String::new(),
    }
}

fn at(path: &str) -> Arc<dyn INode> {
    SYS_ROOT.lookup(path).unwrap()
}

fn read(node: &Arc<dyn INode>) -> String {
    String::from_utf8(super::tree_tests::contents(node)).unwrap()
}

/// What a directory lists, without `.` and `..`.
fn names(node: &Arc<dyn INode>) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while let Ok(name) = node.get_entry(i) {
        if name != "." && name != ".." {
            out.push(name);
        }
        i += 1;
    }
    out
}

// ---------------------------------------------------------------- the parse

#[test]
fn a_driver_s_announcement_is_read_field_by_field() {
    let text = format!("00:14.0\n{}\n", line(&keyboard()));
    let a = parse(&text).unwrap();
    assert_eq!(a.controller, "00:14.0");
    assert_eq!(a.devices, vec![keyboard()]);
}

#[test]
fn a_controller_without_a_domain_gets_the_one_sysfs_spells() {
    assert_eq!(full_bdf("00:14.0"), "0000:00:14.0");
    assert_eq!(full_bdf("65:00.2"), "0000:65:00.2");
    // Already domained: left alone, not given a second one.
    assert_eq!(full_bdf("0000:00:14.0"), "0000:00:14.0");
}

#[test]
fn blank_lines_between_devices_are_not_devices() {
    let text = format!("00:14.0\n\n{}\n\n", line(&keyboard()));
    assert_eq!(parse(&text).unwrap().devices.len(), 1);
}

#[test]
fn a_controller_with_nothing_on_it_is_still_a_bus() {
    let a = parse("00:14.0\n").unwrap();
    assert!(a.devices.is_empty());
}

#[test]
fn what_a_driver_may_not_say() {
    let bad = |text: &str| assert!(parse(text).is_none(), "accepted: {:?}", text);
    // Nothing at all.
    bad("");
    // A controller that is not a PCI function: a path, above all, since the
    // name goes straight into a symlink's target.
    bad("../../etc\n");
    bad("0000:00:14.0/../..\n");
    bad("not-a-bdf\n");
    // Two dots, so neither is the function's.
    bad("00:14.0.1\n");
    // The right number of fields and nothing else.
    let k = keyboard();
    bad(&format!("00:14.0\n{}\n", line(&k).replace("\tDaKai", "")));
    bad(&format!("00:14.0\n{}\textra\n", line(&k)));
    // An address no device can have.
    bad(&format!(
        "00:14.0\n{}\n",
        line(&UsbDevice {
            devnum: 0,
            ..k.clone()
        })
    ));
    bad(&format!(
        "00:14.0\n{}\n",
        line(&UsbDevice {
            devnum: 128,
            ..k.clone()
        })
    ));
    // A port path that is not one.
    bad(&format!(
        "00:14.0\n{}\n",
        line(&UsbDevice {
            devpath: String::from("../2"),
            ..k.clone()
        })
    ));
    bad(&format!(
        "00:14.0\n{}\n",
        line(&UsbDevice {
            devpath: String::new(),
            ..k.clone()
        })
    ));
    // A speed Linux does not spell that way.
    bad(&format!(
        "00:14.0\n{}\n",
        line(&UsbDevice {
            speed: String::from("fast"),
            ..k.clone()
        })
    ));
    // Hex that is not hex.
    bad(&format!("00:14.0\n{}\n", line(&k).replace("1a2c", "zzzz")));
    // A string with a control character in it: a driver bug, and a file in
    // `/sys` that lies about how many lines it has.
    bad(&format!(
        "00:14.0\n{}\n",
        line(&UsbDevice {
            product_name: String::from("USB\rKeyboard"),
            ..k.clone()
        })
    ));
    // More devices than a bus can address.
    let mut many = String::from("00:14.0\n");
    for i in 0..=MAX_DEVICES {
        many.push_str(&line(&UsbDevice {
            devnum: (i % 127 + 1) as u32,
            ..k.clone()
        }));
        many.push('\n');
    }
    bad(&many);
}

#[test]
fn every_speed_linux_spells_is_taken_and_an_unknown_one_is_empty() {
    for speed in ["", "1.5", "12", "480", "5000", "10000"] {
        let dev = UsbDevice {
            speed: String::from(speed),
            ..keyboard()
        };
        let text = format!("00:14.0\n{}\n", line(&dev));
        assert_eq!(parse(&text).unwrap().devices[0].speed, speed);
    }
}

// ----------------------------------------------------------------- the tree

#[test]
fn an_announced_device_is_a_symlink_under_bus_usb_devices() {
    with_registry(|| {
        announce("00:14.0", None, vec![keyboard()]);
        let devices = at("bus/usb/devices");
        assert_eq!(names(&devices), vec!["usb1", "1-2"]);
        for name in ["usb1", "1-2"] {
            let entry = devices.find(name).unwrap();
            assert_eq!(
                entry.metadata().unwrap().type_,
                FileType::SymLink,
                // busybox lstats the entry with neither ACTION_FOLLOWLINKS
                // nor ACTION_DANGLING_OK: a real directory is recursed into
                // and the device is never printed at all.
                "{name} must be a symlink or lsusb prints nothing"
            );
        }
        assert_eq!(
            read(&devices.find("1-2").unwrap()),
            "../../../devices/pci0000:00/0000:00:14.0/usb1/1-2"
        );
        assert_eq!(
            read(&devices.find("usb1").unwrap()),
            "../../../devices/pci0000:00/0000:00:14.0/usb1"
        );
    });
}

#[test]
fn bus_usb_is_in_the_bus_listing_beside_pci() {
    let bus = at("bus");
    assert!(names(&bus).contains(&String::from("usb")));
    assert!(bus.find("usb").unwrap().find("devices").is_ok());
}

#[test]
fn a_device_directory_says_what_linux_says() {
    with_registry(|| {
        announce("00:14.0", None, vec![keyboard()]);
        let dev = hub_for_test("0000:00:14.0", "usb1").find("1-2").unwrap();
        let f = |n: &str| read(&dev.find(n).unwrap());
        assert_eq!(f("idVendor"), "1a2c\n");
        assert_eq!(f("idProduct"), "2d23\n");
        assert_eq!(f("busnum"), "1\n");
        assert_eq!(f("devnum"), "3\n");
        assert_eq!(f("devpath"), "2\n");
        assert_eq!(f("speed"), "12\n");
        assert_eq!(f("manufacturer"), "DaKai\n");
        assert_eq!(f("product"), "USB Keyboard\n");
        assert_eq!(f("bDeviceClass"), "00\n");
        assert_eq!(f("bNumInterfaces"), " 2\n");
        assert_eq!(f("bNumConfigurations"), "1\n");
        // `%2x.%02x`, which is what `usb_device_version_show` prints.
        assert_eq!(f("version"), " 1.10\n");
        assert_eq!(f("bcdDevice"), " 1.10\n");
        assert_eq!(
            read(&dev.find("subsystem").unwrap()),
            "../../../../../bus/usb"
        );
        // A string descriptor the device has not got is not a file, as on
        // Linux -- an empty `serial` reads as a device with a blank serial.
        assert!(dev.find("serial").is_err());
        assert!(!names(&dev).contains(&String::from("serial")));
        // And one it has got is listed, not only reachable.
        assert!(names(&dev).contains(&String::from("manufacturer")));
    });
}

/// Linux leaves out the file for a string descriptor the device has not
/// got; an empty `manufacturer` would read as a device whose maker is
/// blank, which is a different claim.
#[test]
fn a_string_descriptor_the_device_has_not_got_is_not_a_file() {
    with_registry(|| {
        announce(
            "00:14.0",
            None,
            vec![UsbDevice {
                manufacturer: String::new(),
                product_name: String::new(),
                serial: String::new(),
                ..keyboard()
            }],
        );
        let dev = hub_for_test("0000:00:14.0", "usb1").find("1-2").unwrap();
        for name in ["manufacturer", "product", "serial"] {
            assert!(dev.find(name).is_err(), "{} is there and is empty", name);
            assert!(!names(&dev).contains(&String::from(name)));
        }
        // And all three are there for a device that does say.
        announce(
            "00:14.0",
            None,
            vec![UsbDevice {
                serial: String::from("0123"),
                ..keyboard()
            }],
        );
        let dev = hub_for_test("0000:00:14.0", "usb1").find("1-2").unwrap();
        for name in ["manufacturer", "product", "serial"] {
            assert!(dev.find(name).is_ok(), "{} is missing", name);
            assert!(names(&dev).contains(&String::from(name)));
        }
    });
}

#[test]
fn the_root_hub_is_the_controller_itself() {
    with_registry(|| {
        announce("00:14.0", None, vec![keyboard()]);
        let hub = hub_for_test("0000:00:14.0", "usb1");
        assert_eq!(read(&hub.find("idVendor").unwrap()), "1d6b\n");
        assert_eq!(read(&hub.find("devnum").unwrap()), "1\n");
        assert_eq!(read(&hub.find("bDeviceClass").unwrap()), "09\n");
        // One directory closer to `/sys` than a device is.
        assert_eq!(read(&hub.find("subsystem").unwrap()), "../../../../bus/usb");
        // A SuperSpeed device on the bus makes it a 3.0 hub, as Linux shows.
        announce(
            "00:14.0",
            None,
            vec![UsbDevice {
                speed: String::from("5000"),
                ..keyboard()
            }],
        );
        let hub = hub_for_test("0000:00:14.0", "usb1");
        assert_eq!(read(&hub.find("idProduct").unwrap()), "0003\n");
    });
}

/// The root hub directory of a bus, which lives under its controller's PCI
/// function. Reached directly because a host build has no PCI bus to hang
/// it off.
fn hub_for_test(bdf: &str, hub: &str) -> Arc<dyn INode> {
    super::usb::root_hub_dir(bdf, hub).unwrap()
}

#[test]
fn each_controller_gets_a_bus_of_its_own_and_keeps_it() {
    with_registry(|| {
        // Moebius's machine runs five `udrv-xhci`, one per PCI function.
        let buses: Vec<u32> = ["00:14.0", "02:00.0", "03:00.0", "17:00.2", "65:00.2"]
            .iter()
            .map(|bdf| announce(bdf, None, vec![keyboard()]))
            .collect();
        assert_eq!(buses, vec![1, 2, 3, 4, 5]);
        // A hot-plug on the third controller is a fresh announcement, and it
        // must not renumber the bus: every device name on it would move.
        assert_eq!(announce("03:00.0", None, vec![]), 3);
        assert_eq!(announce("03:00.0", None, vec![keyboard()]), 3);
        // And the devices of two controllers never collide, which is what a
        // per-process counter would have got wrong.
        let names = names(&at("bus/usb/devices"));
        assert_eq!(names.len(), 10);
        let mut sorted = names.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), 10);
    });
}

#[test]
fn a_controller_that_is_forgotten_takes_its_devices_with_it() {
    with_registry(|| {
        announce("00:14.0", None, vec![keyboard()]);
        announce("02:00.0", None, vec![keyboard()]);
        forget("00:14.0");
        assert_eq!(names(&at("bus/usb/devices")), vec!["usb2", "2-2"]);
        // Its number is free again for the next controller.
        assert_eq!(announce("03:00.0", None, vec![]), 1);
    });
}

#[test]
fn a_device_that_went_away_is_gone_from_the_listing() {
    with_registry(|| {
        announce("00:14.0", None, vec![keyboard()]);
        // The stick is pulled out: the driver announces what is left.
        announce("00:14.0", None, vec![]);
        assert_eq!(names(&at("bus/usb/devices")), vec!["usb1"]);
        assert!(at("bus/usb/devices").find("1-2").is_err());
    });
}

// -------------------------------------------------------------- busybox itself

/// `/sys/bus/usb/devices` walked and printed the way busybox's `lsusb`
/// does it, so what this asserts is its output and not our idea of it.
///
/// `recursive_action` with `ACTION_RECURSE` alone `lstat`s every entry and
/// calls `fileAction` on the ones that are not directories; `fileAction`
/// opens `<entry>/uevent` and reads it with `config_read(.., 4, 2, "\\/=",
/// PARSE_NORMAL)`, which makes `\` the comment character and `/` and `=`
/// the separators, keeping at most four fields. It stops on a `uevent`
/// whose *first* line is `DEVTYPE=`, which is how it skips interfaces.
fn busybox_lsusb(resolve: impl Fn(&str) -> Option<Arc<dyn INode>>) -> Vec<String> {
    let devices = at("bus/usb/devices");
    let mut out = Vec::new();
    for name in names(&devices) {
        let entry = devices.find(&name).unwrap();
        if entry.metadata().unwrap().type_ == FileType::Dir {
            continue; // recursed into; never printed
        }
        let Some(dir) = resolve(&read(&entry)) else {
            continue; // dangling link: fopen fails, nothing printed
        };
        let Ok(uevent) = dir.find("uevent") else {
            continue;
        };
        let text = read(&uevent);
        let (mut busnum, mut devnum) = (None, None);
        let (mut vid, mut pid) = (0u32, 0u32);
        for (lineno, l) in text.lines().enumerate() {
            let f: Vec<&str> = l.splitn(4, ['/', '=']).collect();
            assert!(f.len() >= 2, "bad line {}: {:?}", lineno + 1, l);
            if lineno == 0 && f[0] == "DEVTYPE" {
                break;
            }
            match f[0] {
                "PRODUCT" => {
                    vid = u32::from_str_radix(f[1], 16).unwrap();
                    pid = u32::from_str_radix(f[2], 16).unwrap();
                }
                "BUSNUM" => busnum = Some(String::from(f[1])),
                "DEVNUM" => devnum = Some(String::from(f[1])),
                _ => {}
            }
        }
        let Some(busnum) = busnum else { continue };
        let devnum = devnum.unwrap_or_default();
        let maker = dir
            .find("manufacturer")
            .map(|n| read(&n))
            .unwrap_or_default();
        let product = dir.find("product").map(|n| read(&n)).unwrap_or_default();
        let maker = maker.trim();
        let product = product.trim();
        let name = if maker.is_empty() {
            String::from(product)
        } else {
            format!("{} {}", maker, product)
        };
        out.push(format!(
            "Bus {} Device {}: ID {:04x}:{:04x} {}",
            busnum, devnum, vid, pid, name
        ));
    }
    out
}

#[test]
fn lsusb_prints_the_devices() {
    with_registry(|| {
        announce("00:14.0", None, vec![keyboard()]);
        let mouse = UsbDevice {
            devnum: 4,
            devpath: String::from("8"),
            vendor: 0x046d,
            product: 0xc52b,
            interfaces: 1,
            manufacturer: String::new(),
            product_name: String::from("USB Receiver"),
            ..keyboard()
        };
        announce("02:00.0", None, vec![mouse]);
        // A host build has no PCI bus, so the symlinks are resolved here the
        // way the kernel resolves them on a machine that has one.
        let printed = busybox_lsusb(|target| {
            let rest = target.strip_prefix("../../../devices/pci0000:00/")?;
            let mut parts = rest.split('/');
            let bdf = parts.next()?;
            let hub = parts.next()?;
            let dir = super::usb::root_hub_dir(bdf, hub)?;
            match parts.next() {
                None => Some(dir),
                Some(dev) => dir.find(dev).ok(),
            }
        });
        assert_eq!(
            printed,
            vec![
                "Bus 001 Device 001: ID 1d6b:0002 Eclipse xHCI Host Controller 2.0 root hub",
                "Bus 001 Device 003: ID 1a2c:2d23 DaKai USB Keyboard",
                "Bus 002 Device 001: ID 1d6b:0002 Eclipse xHCI Host Controller 2.0 root hub",
                "Bus 002 Device 004: ID 046d:c52b USB Receiver",
            ]
        );
    });
}

#[test]
fn devtype_is_not_the_first_line_of_a_uevent() {
    with_registry(|| {
        announce("00:14.0", None, vec![keyboard()]);
        let dev = hub_for_test("0000:00:14.0", "usb1").find("1-2").unwrap();
        let text = read(&dev.find("uevent").unwrap());
        let mut lines = text.lines();
        // busybox breaks out of the loop on a first line of `DEVTYPE=`: that
        // is how it skips an interface, and a device that opened with it
        // would be skipped too.
        assert!(lines.next().unwrap().starts_with("MAJOR="));
        assert_eq!(lines.nth(2).unwrap(), "DEVTYPE=usb_device");
        // And every line has the two fields `config_read`'s mintokens asks
        // for, or busybox complains on stderr per line.
        for l in text.lines() {
            assert!(l.splitn(2, ['/', '=']).count() == 2, "one field: {:?}", l);
        }
    });
}
