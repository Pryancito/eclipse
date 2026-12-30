//! `/sys/bus/usb/devices`: the USB devices a controller found, the way Linux
//! publishes them.
//!
//! `lsusb` here is **busybox's applet**, not `usbutils` -- no package set in
//! this tree installs `usbutils` -- and busybox's `lsusb` reads this tree and
//! nothing else (`util-linux/lsusb.c`: "This version uses sysfs
//! (/sys/bus/usb/devices) only"). It walks the directory, and for every entry
//! that is *not* a directory it opens `<entry>/uevent` and looks for
//! `BUSNUM`, `DEVNUM` and `PRODUCT`, then reads `manufacturer` and `product`
//! beside it. So the shape is not a matter of taste:
//!
//! - the entries have to be **symlinks**. busybox lstats them with neither
//!   `ACTION_FOLLOWLINKS` nor `ACTION_DANGLING_OK`, so a real directory is
//!   recursed into and `fileAction` is never called on the device itself:
//!   `lsusb` prints *nothing*. A symlink is not a directory to `lstat`, the
//!   open of `<entry>/uevent` goes through it, and the device prints.
//! - `DEVTYPE` must not be the **first line** of `uevent`. busybox stops
//!   reading a `uevent` whose first line is `DEVTYPE=`, which is how it
//!   skips the interfaces (on Linux an interface's `uevent` opens with
//!   `DEVTYPE=usb_interface` and a device's opens with `MAJOR=`). Put it
//!   where Linux puts it, fourth, and the device is read.
//!
//! The devices themselves come from whoever drives the controller. By
//! default that is the **userspace** xHCI driver
//! (`tools/eclipse-udrivers`, `udrv-xhci`), which is why this tree was empty:
//! nothing in the kernel had ever seen those devices. The driver hands its
//! list over with
//! [`ECLIPSE_USB_ANNOUNCE`](../../../../zcore_loader/linux/usb_announce/index.html),
//! the same shape of favour `ECLIPSE_BLOCK_SERVE` does for a disk's maker and
//! model, and [`announce`] keeps it here.
//!
//! A bus belongs to the process that announced it: once that process is gone
//! its devices are gone too ([`live_buses`]), so a driver that dies does not
//! leave a keyboard listed forever. The driver re-announces its whole list
//! whenever it changes, which makes the call idempotent and hot-plug a
//! one-liner on its side.

use super::*;
use alloc::sync::Weak;
use zircon_object::task::Process;

/// The most devices one bus publishes. A USB address is 1..=127, so a bus
/// cannot hold more; the cap is also what keeps a device's inode inside its
/// bus's slice of the number space (see [`super::ino::USB_DEV`]).
pub const MAX_DEVICES: usize = 127;

/// The most buses. One per host controller; Moebius's machine has five.
pub const MAX_BUSES: u32 = 64;

/// The longest string descriptor kept, in bytes. USB allows 126 characters;
/// this is that with room for UTF-8.
pub const STRING_MAX: usize = 256;

/// One USB device, as the tree shows it.
///
/// Every field is what the driver read off the device, except `devpath`,
/// which is where it sits: `2` for a device on root port 2, `2.4` for one
/// behind a hub on it, exactly as Linux spells it. The directory's name is
/// `<busnum>-<devpath>`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UsbDevice {
    /// Its address on the bus, 1..=127.
    pub devnum: u32,
    /// Where it is plugged, dot-separated from the root port down.
    pub devpath: String,
    pub vendor: u16,
    pub product: u16,
    /// `bcdDevice`, the device's own release number.
    pub bcd_device: u16,
    /// `bcdUSB`, the version of the specification it speaks.
    pub version: u16,
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
    /// `bNumInterfaces` of the configuration in use.
    pub interfaces: u8,
    /// What `speed` says, in Mbit/s as Linux spells it: `1.5`, `12`, `480`,
    /// `5000`, `10000`. Empty for a speed the driver did not report, which
    /// is what Linux shows for one it does not know ("unknown").
    pub speed: String,
    /// The three string descriptors, empty when the device has none. Linux
    /// leaves the file out entirely in that case, and so does this.
    pub manufacturer: String,
    pub product_name: String,
    pub serial: String,
}

impl UsbDevice {
    /// Its directory's name, `1-2`.
    pub fn dir_name(&self, bus: u32) -> String {
        format!("{}-{}", bus, self.devpath)
    }
}

/// One host controller's bus and everything on it.
pub struct UsbBus {
    /// Its number, which is the `BUSNUM` of every device on it. Handed out
    /// once per controller and never reused while that controller is
    /// announced, so two devices of two controllers can never collide --
    /// Moebius's machine runs five `udrv-xhci`, one per PCI function.
    pub num: u32,
    /// The controller's PCI address in full, `0000:00:14.0`: the directory
    /// under `/sys/devices/pci0000:00` this bus hangs off.
    pub controller: String,
    /// The process that announced it, or `None` for a bus the kernel's own
    /// driver published. A bus whose process has gone is not shown.
    pub who: Option<Weak<Process>>,
    pub devices: Vec<UsbDevice>,
}

impl UsbBus {
    /// The root hub's directory name, `usb1`.
    pub fn hub_name(&self) -> String {
        format!("usb{}", self.num)
    }

    /// Whether whoever announced this bus is still there.
    fn alive(&self) -> bool {
        match &self.who {
            None => true,
            Some(w) => w.upgrade().is_some_and(|p| !p.has_exited()),
        }
    }

    /// The root hub, as a device of the bus.
    ///
    /// Linux's root hub is a virtual device of the controller's driver, and
    /// it is in `lsusb`'s listing like any other -- it is how you see that a
    /// controller was found at all, which on a machine with five of them is
    /// most of the answer. This one says the same things Linux's does: the
    /// Linux Foundation's vendor id, which every tool on earth recognises
    /// here, and `0002`/`0003` by whether the bus can do SuperSpeed.
    pub fn root_hub(&self) -> UsbDevice {
        let super_speed = self
            .devices
            .iter()
            .any(|d| d.speed == "5000" || d.speed == "10000");
        UsbDevice {
            devnum: 1,
            devpath: String::from("0"),
            vendor: 0x1d6b,
            product: if super_speed { 0x0003 } else { 0x0002 },
            bcd_device: 0x0100,
            version: if super_speed { 0x0300 } else { 0x0200 },
            class: 0x09,
            subclass: 0,
            protocol: if super_speed { 0x03 } else { 0x01 },
            interfaces: 1,
            speed: String::from(if super_speed { "5000" } else { "480" }),
            manufacturer: String::from("Eclipse"),
            product_name: String::from(if super_speed {
                "xHCI Host Controller 3.0 root hub"
            } else {
                "xHCI Host Controller 2.0 root hub"
            }),
            serial: self.controller.clone(),
        }
    }
}

lazy_static! {
    /// Every announced bus, newest last. A bus is replaced in place when its
    /// controller announces again, so its number -- and so every device
    /// name on it -- stays put across a hot-plug.
    static ref BUSES: Mutex<Vec<Arc<UsbBus>>> = Mutex::new(Vec::new());
}

/// A controller's PCI address as `/sys/bus/pci/devices` spells it.
///
/// The drivers name a function the way `lspci` prints it, `00:14.0`, and the
/// directory it has to point at is `0000:00:14.0`. Anything already carrying
/// a domain is left alone.
pub fn full_bdf(bdf: &str) -> String {
    if bdf.split(':').count() == 2 {
        format!("0000:{}", bdf)
    } else {
        String::from(bdf)
    }
}

/// Publish `devices` as the bus of the controller at `controller`, replacing
/// whatever that controller said before, and answer the bus's number.
///
/// An empty list is how a driver says the controller has nothing on it; it
/// keeps the bus (and so the root hub, which is the controller itself) and
/// drops the devices. To take the bus away entirely, let the process end, or
/// call [`forget`].
pub fn announce(controller: &str, who: Option<Weak<Process>>, devices: Vec<UsbDevice>) -> u32 {
    let controller = full_bdf(controller);
    let mut buses = BUSES.lock();
    buses.retain(|b| b.alive());
    if let Some(slot) = buses.iter().position(|b| b.controller == controller) {
        let num = buses[slot].num;
        buses[slot] = Arc::new(UsbBus {
            num,
            controller,
            who,
            devices,
        });
        return num;
    }
    let num = (1..=MAX_BUSES)
        .find(|n| !buses.iter().any(|b| b.num == *n))
        .unwrap_or(MAX_BUSES);
    buses.push(Arc::new(UsbBus {
        num,
        controller,
        who,
        devices,
    }));
    num
}

/// Take a controller's bus away, devices and root hub both.
pub fn forget(controller: &str) {
    let controller = full_bdf(controller);
    let mut buses = BUSES.lock();
    buses.retain(|b| b.alive() && b.controller != controller);
}

/// The buses whose announcer is still running.
pub fn live_buses() -> Vec<Arc<UsbBus>> {
    let mut buses = BUSES.lock();
    buses.retain(|b| b.alive());
    buses.clone()
}

/// The bus of a given number.
fn bus(num: u32) -> Option<Arc<UsbBus>> {
    live_buses().into_iter().find(|b| b.num == num)
}

/// The root hubs of the controller at `bdf`, as directory names: what
/// `/sys/devices/pci0000:00/<bdf>` lists beyond its own files.
pub fn hubs_of(bdf: &str) -> Vec<String> {
    live_buses()
        .iter()
        .filter(|b| b.controller == bdf)
        .map(|b| b.hub_name())
        .collect()
}

/// The bus whose root hub directory is `name` under the controller at `bdf`.
fn hub_at(bdf: &str, name: &str) -> Option<Arc<UsbBus>> {
    live_buses()
        .into_iter()
        .find(|b| b.controller == bdf && b.hub_name() == name)
}

/// `/sys/devices/pci0000:00/<bdf>/usb<N>`, the root hub's directory, when
/// there is one of that name.
pub fn root_hub_dir(bdf: &str, name: &str) -> Option<Arc<dyn INode>> {
    let bus = hub_at(bdf, name)?;
    Some(Arc::new(UsbDevDirINode {
        bus: bus.num,
        index: None,
    }))
}

/// Everything `/sys/bus/usb/devices` lists, in the order Linux lists it: each
/// bus's root hub, then its devices.
fn device_names() -> Vec<String> {
    let mut names = Vec::new();
    for b in live_buses() {
        names.push(b.hub_name());
        for d in b.devices.iter().take(MAX_DEVICES) {
            names.push(d.dir_name(b.num));
        }
    }
    names
}

/// Where the entry `name` of `/sys/bus/usb/devices` points, relative to that
/// directory: into `/sys/devices`, as Linux's does.
fn device_link(name: &str) -> Option<String> {
    for b in live_buses() {
        let hub = b.hub_name();
        if name == hub {
            return Some(format!(
                "../../../devices/pci0000:00/{}/{}",
                b.controller, hub
            ));
        }
        for d in b.devices.iter().take(MAX_DEVICES) {
            if d.dir_name(b.num) == name {
                return Some(format!(
                    "../../../devices/pci0000:00/{}/{}/{}",
                    b.controller, hub, name
                ));
            }
        }
    }
    None
}

/// `/sys/bus/usb`.
pub struct SysBusUsbDirINode;

impl INode for SysBusUsbDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(ino::BUS_USB))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::sysfs::sys_fs()
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(Arc::new(SysBusUsbDirINode)),
            ".." => Ok(Arc::new(SysBusDirINode)),
            "devices" => Ok(Arc::new(SysUsbDevicesDirINode)),
            _ => Err(FsError::EntryNotFound),
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        nth_entry(id, &["devices"])
    }
}

/// `/sys/bus/usb/devices`: a symlink per device, which is what `lsusb`
/// walks.
pub struct SysUsbDevicesDirINode;

impl INode for SysUsbDevicesDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(ino::BUS_USB_DEVICES))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::sysfs::sys_fs()
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(Arc::new(SysUsbDevicesDirINode)),
            ".." => Ok(Arc::new(SysBusUsbDirINode)),
            _ => match device_link(name) {
                Some(target) => Ok(Arc::new(Pseudo::new(&target, FileType::SymLink))),
                None => Err(FsError::EntryNotFound),
            },
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        nth_entry(id, &device_names())
    }
}

/// A device's own directory: `/sys/devices/pci0000:00/<bdf>/usb<N>` for the
/// root hub, and `<that>/<N>-<devpath>` for everything else.
///
/// `index` is where the device is in its bus's list; `None` is the root hub.
struct UsbDevDirINode {
    bus: u32,
    index: Option<usize>,
}

/// What a device directory holds, in the order `ls` shows it. The files
/// whose value can be absent (the string descriptors) are added by
/// [`UsbDevDirINode::get_entry`] only when the device has them, as Linux
/// leaves them out.
const DEV_FILES: &[&str] = &[
    "bConfigurationValue",
    "bDeviceClass",
    "bDeviceProtocol",
    "bDeviceSubClass",
    "bNumConfigurations",
    "bNumInterfaces",
    "bcdDevice",
    "busnum",
    "devnum",
    "devpath",
    "maxchild",
    "speed",
    "subsystem",
    "uevent",
    "version",
];

impl UsbDevDirINode {
    /// The bus and the device this directory is, or `EntryNotFound` once
    /// either has gone (a stick pulled out while its directory was open).
    fn what(&self) -> Result<(Arc<UsbBus>, UsbDevice)> {
        let bus = bus(self.bus).ok_or(FsError::EntryNotFound)?;
        let dev = match self.index {
            None => bus.root_hub(),
            Some(i) => bus.devices.get(i).ok_or(FsError::EntryNotFound)?.clone(),
        };
        Ok((bus, dev))
    }

    /// Its inode: each bus has a slice of [`ino::USB_DEV`] of
    /// [`MAX_DEVICES`] + 1 numbers, the root hub's first.
    fn ino(&self) -> usize {
        ino::USB_DEV + self.bus as usize * 0x100 + self.index.map_or(0, |i| i + 1)
    }

    /// How far `/sys` is from here, for the `subsystem` link: the root hub
    /// sits four directories down (`devices/pci0000:00/<bdf>/usb1`) and a
    /// device one more.
    fn to_sys(&self) -> &'static str {
        match self.index {
            None => "../../../../bus/usb",
            Some(_) => "../../../../../bus/usb",
        }
    }
}

/// `uevent`, as Linux writes it for a USB device.
///
/// The order is Linux's, and it matters: busybox's `lsusb` gives up on a
/// `uevent` whose *first* line is `DEVTYPE=`, which is how it tells an
/// interface from a device.
fn uevent(bus: u32, dev: &UsbDevice) -> String {
    let minor = (bus.saturating_sub(1)) * 128 + dev.devnum.saturating_sub(1);
    format!(
        "MAJOR=189\n\
         MINOR={minor}\n\
         DEVNAME=bus/usb/{bus:03}/{devnum:03}\n\
         DEVTYPE=usb_device\n\
         DRIVER=usb\n\
         PRODUCT={vendor:x}/{product:x}/{bcd:x}\n\
         TYPE={class}/{subclass}/{protocol}\n\
         BUSNUM={bus:03}\n\
         DEVNUM={devnum:03}\n",
        minor = minor,
        bus = bus,
        devnum = dev.devnum,
        vendor = dev.vendor,
        product = dev.product,
        bcd = dev.bcd_device,
        class = dev.class,
        subclass = dev.subclass,
        protocol = dev.protocol,
    )
}

/// A BCD version the way Linux prints `version` and `bcdDevice`: ` 2.00`.
fn bcd(v: u16) -> String {
    format!("{:2x}.{:02x}", v >> 8, v & 0xff)
}

impl INode for UsbDevDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(self.ino()))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::sysfs::sys_fs()
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        if name == "." {
            return Ok(Arc::new(UsbDevDirINode {
                bus: self.bus,
                index: self.index,
            }));
        }
        let (bus, dev) = self.what()?;
        if name == ".." {
            return match self.index {
                None => SysDevicesPciBusDirINode.find(&bus.controller),
                Some(_) => Ok(Arc::new(UsbDevDirINode {
                    bus: self.bus,
                    index: None,
                })),
            };
        }
        // The root hub's children are the devices on its bus, as Linux hangs
        // them there. A device's own children would be its interfaces; they
        // are left out on purpose, since busybox's `lsusb` skips them and
        // nothing else in this image reads them yet.
        if self.index.is_none() {
            if let Some(i) = bus
                .devices
                .iter()
                .take(MAX_DEVICES)
                .position(|d| d.dir_name(bus.num) == name)
            {
                return Ok(Arc::new(UsbDevDirINode {
                    bus: self.bus,
                    index: Some(i),
                }));
            }
        }
        let file =
            |s: String| -> Result<Arc<dyn INode>> { Ok(Arc::new(Pseudo::new(&s, FileType::File))) };
        match name {
            "uevent" => file(uevent(bus.num, &dev)),
            "idVendor" => file(format!("{:04x}\n", dev.vendor)),
            "idProduct" => file(format!("{:04x}\n", dev.product)),
            "bcdDevice" => file(format!("{}\n", bcd(dev.bcd_device))),
            "version" => file(format!("{}\n", bcd(dev.version))),
            "bDeviceClass" => file(format!("{:02x}\n", dev.class)),
            "bDeviceSubClass" => file(format!("{:02x}\n", dev.subclass)),
            "bDeviceProtocol" => file(format!("{:02x}\n", dev.protocol)),
            "bNumInterfaces" => file(format!("{:2}\n", dev.interfaces)),
            "bNumConfigurations" => file(String::from("1\n")),
            "bConfigurationValue" => file(String::from("1\n")),
            "busnum" => file(format!("{}\n", bus.num)),
            "devnum" => file(format!("{}\n", dev.devnum)),
            "devpath" => file(format!("{}\n", dev.devpath)),
            "speed" => file(format!("{}\n", dev.speed)),
            "maxchild" => file(String::from("0\n")),
            "manufacturer" if !dev.manufacturer.is_empty() => {
                file(format!("{}\n", dev.manufacturer))
            }
            "product" if !dev.product_name.is_empty() => file(format!("{}\n", dev.product_name)),
            "serial" if !dev.serial.is_empty() => file(format!("{}\n", dev.serial)),
            "subsystem" => Ok(Arc::new(Pseudo::new(self.to_sys(), FileType::SymLink))),
            _ => Err(FsError::EntryNotFound),
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        let (bus, dev) = self.what()?;
        let mut entries: Vec<String> = DEV_FILES.iter().map(|e| String::from(*e)).collect();
        entries.push(String::from("idProduct"));
        entries.push(String::from("idVendor"));
        if !dev.manufacturer.is_empty() {
            entries.push(String::from("manufacturer"));
        }
        if !dev.product_name.is_empty() {
            entries.push(String::from("product"));
        }
        if !dev.serial.is_empty() {
            entries.push(String::from("serial"));
        }
        if self.index.is_none() {
            entries.extend(
                bus.devices
                    .iter()
                    .take(MAX_DEVICES)
                    .map(|d| d.dir_name(bus.num)),
            );
        }
        nth_entry(id, &entries)
    }
}

/// What a driver wrote for [`announce`], parsed.
///
/// The text is the controller's PCI address on the first line and one device
/// per line after it, tab-separated:
///
/// ```text
/// 0000:00:14.0
/// 2\t2\t046d\tc52b\t1201\t0200\t00\t00\t00\t2\t12\tLogitech\tUSB Receiver\t
/// ```
///
/// which is `devnum`, `devpath`, then `idVendor`, `idProduct`, `bcdDevice`
/// and `bcdUSB` in hex, then class, subclass and protocol in hex,
/// `bNumInterfaces`, the speed, and the three string descriptors, which may
/// be empty. Text and not a packed struct so that the layout lives in one
/// place instead of two crates, and so the hard half -- this -- is a pure
/// function a test can drive.
pub struct Announcement {
    pub controller: String,
    pub devices: Vec<UsbDevice>,
}

/// How many fields a device's line has.
const FIELDS: usize = 14;

/// The speeds `speed` may say: Linux's own spellings, and nothing else, so a
/// driver cannot put arbitrary text in a sysfs file.
const SPEEDS: &[&str] = &["", "1.5", "12", "480", "5000", "10000"];

/// Parse what a driver wrote, or `None` when it is not that.
///
/// Strict on purpose: the writer is a trusted process, but a driver with a
/// bug should get `INVALID_ARGS` rather than put nonsense in `/sys`.
pub fn parse(text: &str) -> Option<Announcement> {
    let mut lines = text.lines();
    let controller = lines.next()?.trim();
    if controller.is_empty() || controller.len() > 32 || !is_bdf(controller) {
        return None;
    }
    let mut devices = Vec::new();
    for line in lines {
        if line.trim().is_empty() {
            continue;
        }
        if devices.len() >= MAX_DEVICES {
            return None;
        }
        devices.push(parse_device(line)?);
    }
    Some(Announcement {
        controller: String::from(controller),
        devices,
    })
}

/// Whether `s` looks like a PCI function, `00:14.0` or `0000:00:14.0`:
/// hex digits, colons and one dot, and nothing that could leave the
/// directory it names.
fn is_bdf(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_hexdigit() || c == ':' || c == '.')
        && s.matches('.').count() == 1
        && (2..=3).contains(&s.split(':').count())
}

fn parse_device(line: &str) -> Option<UsbDevice> {
    let f: Vec<&str> = line.split('\t').collect();
    if f.len() != FIELDS {
        return None;
    }
    let devnum: u32 = f[0].parse().ok()?;
    if devnum == 0 || devnum > 127 {
        return None;
    }
    let devpath = f[1];
    if devpath.is_empty()
        || devpath.len() > 16
        || !devpath.chars().all(|c| c.is_ascii_digit() || c == '.')
    {
        return None;
    }
    let speed = f[10];
    if !SPEEDS.contains(&speed) {
        return None;
    }
    let text = |s: &str| -> Option<String> {
        if s.len() > STRING_MAX {
            return None;
        }
        // A control character in a sysfs file is a driver bug, not a name.
        if s.chars().any(|c| c.is_control()) {
            return None;
        }
        Some(String::from(s))
    };
    Some(UsbDevice {
        devnum,
        devpath: String::from(devpath),
        vendor: u16::from_str_radix(f[2], 16).ok()?,
        product: u16::from_str_radix(f[3], 16).ok()?,
        bcd_device: u16::from_str_radix(f[4], 16).ok()?,
        version: u16::from_str_radix(f[5], 16).ok()?,
        class: u8::from_str_radix(f[6], 16).ok()?,
        subclass: u8::from_str_radix(f[7], 16).ok()?,
        protocol: u8::from_str_radix(f[8], 16).ok()?,
        interfaces: f[9].parse().ok()?,
        speed: String::from(speed),
        manufacturer: text(f[11])?,
        product_name: text(f[12])?,
        serial: text(f[13])?,
    })
}

/// Empty the registry. For tests, which share it.
#[cfg(test)]
pub(super) fn clear_for_test() {
    BUSES.lock().clear();
}
