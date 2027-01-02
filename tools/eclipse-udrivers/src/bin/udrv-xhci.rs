//! `udrv-xhci [N]`: the driver of xHCI USB controller `N` (default 0),
//! which the kernel left to userspace (`udriver=xhci@N` on its command
//! line), and of the keyboards and pointers on its root ports: each one
//! served as a `/dev/input/eventK` (`udrivers::evdev`), the first that no
//! other input device has.
//!
//! The controller's interrupt wakes a thread that takes every event the
//! controller has (`udrivers::xhci`), turns each report into evdev events
//! (`udrivers::usbhid`) and gives them to the device's node. A device
//! plugged in later gets its nodes then; one pulled out leaves its nodes,
//! quiet. LEDs written to a keyboard's node go to the keyboard, from a
//! thread of their own. When this process goes the nodes go with it; the
//! kernel stops and resets the controller, and the next driver starts it
//! again.
//!
//! A USB disk on a port is served to the kernel as a disk (an `sdX`), from
//! a thread of its own, as `udrv-nvme` serves a namespace: the kernel's
//! requests come on a FIFO, the data in a window the controller reads and
//! writes directly. When the disk is pulled out its FIFO goes, and the
//! kernel drops the disk once no driver has come back for it.
//!
//! Exit status: 2 when the Zircon gateway is off, 1 on any other error and
//! when the kernel lets go of a node.

use std::collections::BTreeMap;
use std::process::exit;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use udrivers::blk::{self, Backend, Io, Msg};
use udrivers::claim::{self, Dma};
use udrivers::evdev::{self, Evdev, EV_KEY, EV_LED, EV_SYN, SYN_REPORT};
use udrivers::fifo::Fifo;
use udrivers::served::Node;
use udrivers::status;
use udrivers::usbhid;
use udrivers::xhci::{self, PortAction, PortError, Role, Xhci};
use udrivers::zx::{self, nr, Handle, Status};

const NAME: &str = "udrv-xhci";

fn die(what: impl std::fmt::Display) -> ! {
    println!("{NAME}: {what}");
    exit(1);
}

/// A HID just added, to serve: its index, what its node says, where it
/// is, and whether it is a keyboard.
type Added = (usize, evdev::Info, String, bool);
/// The events of one report of a HID, by its index.
type Frame = (usize, Vec<(u16, u16, i32)>);

/// One HID interface, served.
struct Served {
    node: Node,
    name: String,
    dev: Mutex<Evdev>,
}

/// What every thread shares.
struct Shared {
    index: usize,
    /// The claim's BTI, for each disk's window.
    bti: Handle,
    /// Whether the controller reaches only memory below 4 GiB
    /// (`xhci::needs_dma32`): each disk's window too.
    dma32: bool,
    xhci: Mutex<Xhci>,
    /// The node of each HID, by its index in the controller's list.
    served: Mutex<BTreeMap<usize, &'static Served>>,
    /// The nodes of HIDs that went, for the same device when it comes
    /// back.
    quiet: Mutex<Vec<&'static Served>>,
    /// LED reports to send: (HID, report).
    leds: Mutex<Vec<(usize, u8)>>,
    led_wanted: Condvar,
    /// Wakes the thread that repeats held keys: a key went down.
    repeats: evdev::RepeatKick,
    /// Wakes the thread that resets halted endpoints: one stayed halted.
    stalls: evdev::RepeatKick,
    /// Root ports whose device could not be driven, each with how many
    /// times it has been tried: a device is only attached when its port
    /// changes, so without this one that failed its first try is never
    /// looked at again.
    failed: Mutex<BTreeMap<u8, u8>>,
    /// Wakes the thread that tries those ports again.
    retries: evdev::RepeatKick,
    /// Where the controller sits, `00:14.0`: the name its bus has in
    /// `/sys/bus/usb/devices`, and the only thing that tells this
    /// controller's devices from the other four's. Empty when the kernel
    /// would not say, and then nothing is announced -- a bus with no
    /// controller to hang off would be a dangling link in `/sys`.
    bdf: String,
    /// The revision of the device list last announced to the kernel
    /// ([`Xhci::usb_announcement`]).
    usb_rev: AtomicU64,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Serve HID `hid` of the controller, which has just been added.
fn serve(shared: &'static Shared, hid: usize, info: evdev::Info, place: &str, keyboard: bool) {
    // A device that went and came back (pulled out and in again, a KVM
    // switched away and back) gets its node back: a node is never let go
    // of while the process lives, and a new one each time used up every
    // /dev/input/event* after a few dozen plugs, and a thread each.
    let again = {
        let mut quiet = lock(&shared.quiet);
        // Where it is plugged first, and then the same device wherever it
        // is: a keyboard does not have to come back on the port it left.
        let at = quiet
            .iter()
            .position(|s| same_device(lock(&s.dev).info(), &info))
            .or_else(|| {
                quiet
                    .iter()
                    .position(|s| same_kind(lock(&s.dev).info(), &info))
            });
        at.map(|i| quiet.remove(i))
    };
    if let Some(served) = again {
        println!(
            "{NAME}: {place} \"{}\" is /dev/{} again",
            info.name, served.name
        );
        lock(&served.dev).moved_to(info.phys.clone());
        if keyboard {
            watch_leds(shared, served, hid);
        }
        lock(&shared.served).insert(hid, served);
        return;
    }
    let (node, name) = match evdev::serve_free() {
        Ok(n) => n,
        Err(e) => {
            println!("{NAME}: {place}: {e}");
            return;
        }
    };
    status::publish(
        &format!("driver.{place}"),
        &[
            ("program", NAME),
            ("device", place),
            ("serves", &format!("/dev/{name}")),
            ("name", &info.name),
        ],
    );
    println!("{NAME}: {place} \"{}\" is /dev/{name}", info.name);
    let served: &'static Served = Box::leak(Box::new(Served {
        node,
        name,
        dev: Mutex::new(Evdev::new(info, evdev::now)),
    }));
    if keyboard {
        // A USB keyboard says a key once however long it is held.
        lock(&served.dev).soft_repeat();
        watch_leds(shared, served, hid);
    }
    lock(&shared.served).insert(hid, served);
    std::thread::spawn(move || {
        let why = served.node.run(&served.dev);
        die(format_args!(
            "the kernel let go of /dev/{}: {why}",
            served.name
        ));
    });
}

/// Whether a quiet node was served for the device `info` says: the same
/// name, identity, place and codes.
fn same_device(a: &evdev::Info, b: &evdev::Info) -> bool {
    a.name == b.name && a.id == b.id && a.phys == b.phys && a.bits == b.bits
}

/// Whether `a` and `b` are the same device wherever it is plugged: all of
/// [`same_device`] but the port it is on.
///
/// A device that comes back is given its node back, and a node that
/// nobody gives back is a keyboard that enumerated perfectly and typed
/// nothing: there is no udev here, so whoever reads `/dev/input` -- the
/// compositor, the text console -- opened the nodes that were there and
/// does not come back for one that appeared afterwards. And a keyboard
/// does not have to come back where it was: a USB 3 connector has a port
/// of its own for each speed, so the same socket enumerates on another
/// port number when the device is reached at the other one, and a hub's
/// port or a different socket is another path again. Only a node whose
/// device went quiet is ever matched this way, so a second keyboard of
/// the same make, plugged in while the first one is live, takes a node of
/// its own.
fn same_kind(a: &evdev::Info, b: &evdev::Info) -> bool {
    a.name == b.name && a.id == b.id && a.bits == b.bits && a.uniq == b.uniq
}

/// The LEDs the readers of keyboard `hid`'s node light, as the keyboard
/// has them; the ones lit already (a node served again) at once.
fn watch_leds(shared: &'static Shared, served: &'static Served, hid: usize) {
    let mut dev = lock(&served.dev);
    let mut lit = [0u16, 1, 2].map(|code| dev.led(code));
    if lit.iter().any(|&on| on) {
        lock(&shared.leds).push((hid, usbhid::led_report(&lit)));
        shared.led_wanted.notify_one();
    }
    dev.send_with(Box::new(move |out| {
        let before = lit;
        for &(kind, code, value) in out {
            if kind == EV_LED && (code as usize) < lit.len() {
                lit[code as usize] = value != 0;
            }
        }
        if lit != before {
            lock(&shared.leds).push((hid, usbhid::led_report(&lit)));
            shared.led_wanted.notify_one();
        }
    }));
}

/// Drive the device on `port`, and serve what it has.
/// The ports of every hub just plugged in, walked one port at a time.
///
/// The walk is a reset and a whole enumeration per port, and the wait for
/// a hub's ports to have power is up to half a second: the driver takes
/// the controller for one port and lets it go before the next, so a
/// keyboard already on it keeps handing its keys out while a hub with
/// fifteen ports comes up. `Err` is the hub itself gone, and the rest of
/// its ports are not worth looking at.
fn walk_new_hubs(shared: &'static Shared, out: &mut Vec<Added>) {
    loop {
        let fresh = lock(&shared.xhci).take_fresh_hubs();
        if fresh.is_empty() {
            return;
        }
        for (hub, power_good) in fresh {
            // Without the controller: its ports say nothing worth reading
            // until they have had power this long (`bPwrOn2PwrGood`).
            std::thread::sleep(power_good);
            let ports = lock(&shared.xhci).hub_ports(hub);
            let walked = xhci::walk_hub_ports(
                ports,
                |p| lock(&shared.xhci).hub_port_look(hub, p),
                |p, e| println!("{NAME}: hub port {p}: {e}"),
            );
            match walked {
                Ok(hids) => {
                    let x = lock(&shared.xhci);
                    for hid in hids {
                        describe(shared, &x, hid, out);
                    }
                }
                Err(e) => println!("{NAME}: hub: {e}"),
            }
        }
    }
}

/// Whether a device is on `port` to stay: its connection reads the same
/// for `DEBOUNCE_STABLE`, looked at every `DEBOUNCE_STEP`. See
/// `xhci::debounce` for why a plug is waited out at all.
///
/// The controller is taken for each look and let go between them, so a
/// keyboard already on it keeps handing its keys out while a new device
/// settles on another port.
fn settled(shared: &'static Shared, port: u8) -> bool {
    let start = evdev::now()[0].ns();
    let mut since = start;
    let mut was = lock(&shared.xhci).sample_port(port);
    loop {
        let now = evdev::now()[0].ns();
        let span = |from: i64| Duration::from_nanos((now - from).max(0) as u64);
        match xhci::debounce(was, span(since), span(start)) {
            xhci::Debounce::Settled => return true,
            xhci::Debounce::Gone => return false,
            xhci::Debounce::GaveUp => {
                println!("{NAME}: port {port}: its connection never settled");
                return false;
            }
            xhci::Debounce::Wait => {}
        }
        std::thread::sleep(xhci::DEBOUNCE_STEP);
        let is = lock(&shared.xhci).sample_port(port);
        if is != was {
            was = is;
            since = evdev::now()[0].ns();
        }
    }
}

fn attach(shared: &'static Shared, x: &mut Xhci, port: u8, out: &mut Vec<Added>) {
    match x.attach(port) {
        Ok(new) => {
            lock(&shared.failed).remove(&port);
            for hid in new {
                describe(shared, x, hid, out);
            }
        }
        Err(e) => {
            println!("{NAME}: port {port}: {e}");
            // Nothing will change on that port again by itself, so the
            // thread of [`retry_attach`] is what tries it once more.
            lock(&shared.failed).entry(port).or_insert(0);
            shared.retries.kick();
        }
    }
}

/// What HID `hid`, just added, is to be served as.
fn describe(shared: &'static Shared, x: &Xhci, hid: usize, out: &mut Vec<Added>) {
    let Some(h) = x.hids[hid].as_ref() else {
        return;
    };
    let place = format!("xhci@{}-{}.{}", shared.index, h.path, h.iface);
    let phys = format!("usb-xhci{}-{}/input{}", shared.index, h.path, h.iface);
    let (info, keyboard) = match &h.role {
        Role::Keyboard(_) => (usbhid::keyboard_info(&h.name, &phys, h.id), true),
        Role::Pointer(p) => (p.info(&h.name, &phys, h.id), false),
    };
    out.push((hid, info, place, keyboard));
}

/// Held from the taking of the reports to the giving of them, and by
/// anything else that serves a device, so that what reaches a node
/// reaches it in the order the controller gave it. Nothing that holds
/// another lock takes it.
static IN_ORDER: Mutex<()> = Mutex::new(());

/// Take what the controller has, and give it to the nodes. The lock of the
/// controller is let go before a node's is taken, since writing LEDs takes
/// them the other way round. Whether events wait still, set aside while a
/// device was enumerated.
///
/// Several threads come here (the interrupt's, the LEDs', each disk's
/// after its turn). [`IN_ORDER`] is held from the taking to the giving, so
/// that reports reach a node in the order the controller gave them: without
/// it a key's release could overtake its press, and the key stayed down.
/// Nothing that holds another lock takes it.
fn service(shared: &'static Shared) -> bool {
    let again = service_once(shared);
    announce_usb(shared);
    again
}

fn service_once(shared: &'static Shared) -> bool {
    let _in_order = lock(&IN_ORDER);
    let mut frames: Vec<Frame> = Vec::new();
    let mut added = Vec::new();
    let pending;
    let stalled;
    let ports;
    let hubs;
    let mut gone_any = false;
    // The nodes of HIDs that went, whose keys still down go up.
    let mut quiet: Vec<&'static Served> = Vec::new();
    {
        let mut x = lock(&shared.xhci);
        let found = x.service();
        for (hid, r) in found.reports {
            let Some(h) = x.hids[hid].as_mut() else {
                continue;
            };
            let events = match &mut h.role {
                Role::Keyboard(k) => k.report(&r),
                Role::Pointer(p) => p.report(&r),
            };
            frames.push((hid, events));
        }
        hubs = found.hubs;
        ports = found.ports;
    }
    // Outside the controller's lock, like the root ports below: a port of
    // a hub that changed is reset, debounced and enumerated whole, which
    // is hundreds of milliseconds, and a hub with several ports changing
    // at once is several of those one after another. The controller is
    // taken for the hub's own status, then for each port, and let go
    // between them, so a keyboard already on it keeps handing its keys out
    // and a disk's thread is not left waiting through the lot.
    for (hub, bitmap) in hubs {
        // A disk behind it may have gone: its thread looks.
        gone_any = true;
        if bitmap.first().is_some_and(|b| b & 1 != 0) {
            if let Err(e) = lock(&shared.xhci).hub_own_look(hub) {
                println!("{NAME}: hub: {e}");
            }
        }
        // The ports it named, in the order it named them. A hub that went
        // while this ran has none, and `hub_port_look` says the same of a
        // port of a hub that is no longer there.
        let ports = lock(&shared.xhci).hub_ports(hub);
        for p in xhci::changed_ports(&bitmap, ports) {
            let changes = match lock(&shared.xhci).hub_port_look(hub, p) {
                Ok(c) => c,
                Err(PortError::Hub(e)) => {
                    // The hub itself: the rest of its ports are not worth
                    // looking at.
                    println!("{NAME}: hub port {p}: {e}");
                    break;
                }
                Err(PortError::Port(e)) => {
                    println!("{NAME}: hub port {p}: {e}");
                    continue;
                }
            };
            {
                let x = lock(&shared.xhci);
                for hid in changes.added {
                    describe(shared, &x, hid, &mut added);
                }
            }
            let mut served = lock(&shared.served);
            for hid in changes.gone {
                if let Some(s) = served.remove(&hid) {
                    println!(
                        "{NAME}: /dev/{} was pulled out of its hub: it is quiet",
                        s.name
                    );
                    quiet.push(s);
                }
            }
        }
    }
    // The root ports, the same way: a port that changed is waited on until
    // its connection settles, and that wait is a tenth of a second at
    // least.
    for (port, csc) in ports {
        let action = {
            let x = lock(&shared.xhci);
            xhci::port_action(x.connected(port), x.attached(port), csc, x.port_dead(port))
        };
        if matches!(action, PortAction::Detach | PortAction::Reattach) {
            // Its tries start over: this is another device, or the same
            // one plugged in again.
            lock(&shared.failed).remove(&port);
            let gone = lock(&shared.xhci).detach(port);
            gone_any = true;
            let mut served = lock(&shared.served);
            for hid in gone {
                if let Some(s) = served.remove(&hid) {
                    println!(
                        "{NAME}: port {port} was pulled out: /dev/{} is quiet",
                        s.name
                    );
                    quiet.push(s);
                }
            }
        }
        if matches!(action, PortAction::Attach | PortAction::Reattach) && settled(shared, port) {
            let mut x = lock(&shared.xhci);
            attach(shared, &mut x, port, &mut added);
        }
    }
    walk_new_hubs(shared, &mut added);
    {
        let x = lock(&shared.xhci);
        pending = x.pending();
        stalled = x.stalled_any();
    }
    if stalled {
        shared.stalls.kick();
    }
    if gone_any {
        kick_disks();
    }
    // Before what was added is served: the device may be one that came
    // back.
    for s in quiet {
        {
            let mut d = lock(&s.dev);
            d.release_keys();
            evdev::tell(&s.node, &mut d);
        }
        lock(&shared.quiet).push(s);
    }
    for (hid, info, place, keyboard) in added {
        serve(shared, hid, info, &place, keyboard);
    }
    serve_new_disks(shared);
    let served = lock(&shared.served).clone();
    let mut pressed = false;
    for (hid, events) in frames {
        let Some(s) = served.get(&hid) else {
            continue;
        };
        let mut d = lock(&s.dev);
        for (kind, code, value) in events {
            pressed |= kind == EV_KEY && value == 1;
            d.feed(kind, code, value);
        }
        d.feed(EV_SYN, SYN_REPORT, 0);
        evdev::tell(&s.node, &mut d);
    }
    if pressed {
        shared.repeats.kick();
    }
    pending
}

/// Reset the endpoints that stayed halted, while any is.
///
/// A halted endpoint delivers nothing, so no interrupt of its own ever
/// comes to try it again: without this thread a keyboard whose Reset
/// Endpoint did not take stayed mute until it was unplugged, and the key
/// that was down when it halted stayed down for everyone reading the node
/// (the node repeats a held key by itself, so it was a key repeating for
/// ever). Linux's `usbhid` reissues the reset from a timer for the same
/// reason.
///
/// It sleeps until [`Shared::stalls`] is kicked, and then every
/// [`STALL_RETRY`] for as long as anything is halted.
fn stall_watch(shared: &'static Shared) -> ! {
    loop {
        shared.stalls.wait(None);
        while {
            let mute = lock(&shared.xhci).retry_stalls();
            // What is still halted holds no key down: the keys it had go
            // up, once, rather than repeat for as long as it is mute.
            if !mute.is_empty() {
                let served = lock(&shared.served).clone();
                for hid in mute {
                    if let Some(s) = served.get(&hid) {
                        let mut d = lock(&s.dev);
                        d.release_keys();
                        evdev::tell(&s.node, &mut d);
                    }
                }
            }
            while service(shared) {}
            lock(&shared.xhci).stalled_any()
        } {
            shared.stalls.wait(Some(evdev::now()[0].ns() + STALL_RETRY));
        }
    }
}

/// How often a halted endpoint is reset again, in nanoseconds.
const STALL_RETRY: i64 = 100_000_000;

/// How long after a port could not be driven it is tried again, in
/// nanoseconds.
const RETRY_WAIT: i64 = 300_000_000;

/// Try again the root ports whose device could not be driven.
///
/// A root port is attached only when its connection changes
/// ([`port_action`](xhci::port_action)), which leaves a device whose
/// first try failed sitting there with nothing ever looking at it again:
/// restarting the driver was the only way back, and that is what a cold
/// boot hits, where the controller, the firmware's handoff and the device
/// come up together. Up to [`PORT_INIT_TRIES`](xhci::PORT_INIT_TRIES)
/// tries, [`RETRY_WAIT`] apart, and then the port is left alone, like
/// Linux's hub thread.
fn retry_attach(shared: &'static Shared) -> ! {
    loop {
        shared.retries.wait(None);
        loop {
            shared.retries.wait(Some(evdev::now()[0].ns() + RETRY_WAIT));
            let ports: Vec<(u8, u8)> = lock(&shared.failed).iter().map(|(p, t)| (*p, *t)).collect();
            if ports.is_empty() {
                break;
            }
            let mut added = Vec::new();
            {
                let _in_order = lock(&IN_ORDER);
                for (port, tries) in ports {
                    let there = {
                        let x = lock(&shared.xhci);
                        x.connected(port) && !x.attached(port)
                    };
                    match xhci::root_port_retry(tries, there) {
                        Some(n) => {
                            println!(
                                "{NAME}: port {port}: trying it again ({n} of {})",
                                xhci::PORT_INIT_TRIES
                            );
                            lock(&shared.failed).insert(port, n);
                            let mut x = lock(&shared.xhci);
                            attach(shared, &mut x, port, &mut added);
                        }
                        None => {
                            lock(&shared.failed).remove(&port);
                        }
                    }
                }
                for (hid, info, place, keyboard) in added {
                    serve(shared, hid, info, &place, keyboard);
                }
                serve_new_disks(shared);
            }
            while service(shared) {}
        }
    }
}

/// Repeat the keys held on every keyboard served, each when it is due.
fn repeat_keys(shared: &'static Shared) -> ! {
    loop {
        let now = evdev::now()[0].ns();
        let mut next: Option<i64> = None;
        let served = lock(&shared.served).clone();
        for s in served.values() {
            let mut d = lock(&s.dev);
            if let Some(t) = d.repeat_due(now) {
                next = Some(next.map_or(t, |n| n.min(t)));
            }
            evdev::tell(&s.node, &mut d);
        }
        shared.repeats.wait(next);
    }
}

/// A disk on the controller, as the kernel's requests reach it.
struct UsbDisk {
    shared: &'static Shared,
    disk: usize,
    sectors: u64,
    /// The bytes one command moves at most (`Disk::command_max`): the
    /// controller is held for each, with every key and move behind it.
    command_max: usize,
    /// Where the controller sees the window.
    daddr: u64,
}

impl Backend for UsbDisk {
    fn capacity(&self) -> u64 {
        self.sectors
    }

    fn has_flush(&self) -> bool {
        true
    }

    /// Each request (or run of requests that follow one another) takes
    /// the controller on its own, and what the HIDs said meanwhile is
    /// given out before the next: a batch of 16 on a slow disk is not
    /// minutes without a key. Once one fails on the way (no answer, the
    /// disk gone) the rest fail at once, without waiting on it again.
    fn run(&mut self, ios: &[Io], done: &mut [bool]) -> Result<(), Status> {
        let mut groups = Vec::new();
        let mut i = 0;
        while i < ios.len() {
            let io = &ios[i];
            // Requests that follow one another on the disk and in the
            // window go as one command.
            let mut n = 1;
            let mut len = io.len();
            if !io.is_flush() {
                while let Some(next) = ios.get(i + n) {
                    let follows = next.is_read() == io.is_read()
                        && !next.is_flush()
                        && next.sector() == io.sector() + (len / blk::SECTOR) as u64
                        && next.off() == io.off() + len
                        && len + next.len() <= blk::DATA_MAX;
                    if !follows {
                        break;
                    }
                    len += next.len();
                    n += 1;
                }
            }
            groups.push((i, n, len));
            i += n;
        }
        let gone = run_batch(&groups, done, |(i, _, len)| {
            let io = &ios[i];
            if io.is_flush() {
                return self.io(false, io.sector(), 0, 0);
            }
            let write = !io.is_read();
            for (at, n) in holds(len, self.command_max) {
                let sector = io.sector() + (at / blk::SECTOR) as u64;
                let daddr = self.daddr + (io.off() + at) as u64;
                match self.io(write, sector, (n / blk::SECTOR) as u32, daddr) {
                    Outcome::Done(true) => {}
                    other => return other,
                }
            }
            Outcome::Done(true)
        });
        if gone {
            return Err(Status::PEER_CLOSED);
        }
        Ok(())
    }
}

impl UsbDisk {
    /// One command, `sectors` sectors (none: a flush) from `sector` at
    /// `daddr`, with the controller held for it alone; what the HIDs said
    /// meanwhile is given out before the next.
    fn io(&self, write: bool, sector: u64, sectors: u32, daddr: u64) -> Outcome {
        let (outcome, pending) = {
            let mut x = lock(&self.shared.xhci);
            x.quiet(true);
            let outcome = match x.disk_io(self.disk, write, sector, sectors, daddr) {
                Ok(ok) => Outcome::Done(ok),
                Err(e) => {
                    println!("{NAME}: disk {}: {e}", self.disk);
                    Outcome::Failed {
                        gone: x.disks.get(self.disk).is_none_or(|d| d.is_none()),
                    }
                }
            };
            x.quiet(false);
            (outcome, x.pending())
        };
        // What came while the disk had the controller waits in its stash,
        // or on the event ring.
        if pending {
            while service(self.shared) {}
        }
        outcome
    }
}

/// A request of `len` bytes cut into pieces of `max` bytes at most, each
/// a command of its own: where each starts, and its bytes.
fn holds(len: usize, max: usize) -> impl Iterator<Item = (usize, usize)> {
    (0..len)
        .step_by(max)
        .map(move |at| (at, (len - at).min(max)))
}

/// How one request of a batch went: done (and whether the disk took it),
/// or failed on the way, the disk maybe gone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    Done(bool),
    Failed { gone: bool },
}

/// Run a batch, request group by request group (`(first, count, bytes)`),
/// each by `one`, into `done`. After the first that failed on the way, the
/// rest fail without being tried: a disk that did not answer one takes
/// its whole timeout again for each, and holds every request behind it.
/// Whether the disk is gone.
fn run_batch(
    groups: &[(usize, usize, usize)],
    done: &mut [bool],
    mut one: impl FnMut((usize, usize, usize)) -> Outcome,
) -> bool {
    let mut failed = None;
    for &(i, n, len) in groups {
        let ok = match failed {
            Some(_) => false,
            None => match one((i, n, len)) {
                Outcome::Done(ok) => ok,
                Outcome::Failed { gone } => {
                    failed = Some(gone);
                    false
                }
            },
        };
        done[i..i + n].fill(ok);
    }
    failed == Some(true)
}

/// Serve disk `k` of the controller to the kernel, from a thread of its
/// own, until it goes: first brought up, which can take seconds.
fn serve_disk(
    shared: &'static Shared,
    k: usize,
    name: String,
    port: String,
    unit: usize,
    iface: u8,
) {
    std::thread::spawn(move || {
        let sectors = match bring_up(shared, k) {
            Ok(s) => s,
            Err(e) => {
                println!("{NAME}: disk on port {port} \"{name}\": {e}");
                lock(&shared.xhci).disk_failed(k);
                return;
            }
        };
        // What the stick says it is, which is what a person reads before
        // erasing it. A disk that will not answer an INQUIRY is served all
        // the same: this is a name, not a part of driving it.
        let what = ask_name(shared, k).unwrap_or_default();
        // Publishing it to the kernel wants memory for its window and a
        // FIFO, and either can be had a moment later: a disk that is up and
        // answering is not thrown away over that, because getting it back
        // would mean pulling the stick out and plugging it in again.
        for left in (0..PUBLISH_TRIES).rev() {
            match serve_ready_disk(shared, k, &name, sectors, &port, unit, iface, &what) {
                // It served until it went, which is the ordinary end.
                Ok(()) => return,
                Err(ref why) if try_again(left, why) => {
                    println!(
                        "{NAME}: disk on port {port} \"{name}\": {}; trying again in {} ms ({left} left)",
                        why.why(),
                        PUBLISH_WAIT.as_millis()
                    );
                    // Without the controller: it is a keyboard's as much
                    // as this disk's.
                    std::thread::sleep(PUBLISH_WAIT);
                    if lock(&shared.xhci).disks.get(k).is_none_or(|d| d.is_none()) {
                        println!("{NAME}: disk on port {port} \"{name}\": it is gone");
                        return;
                    }
                }
                Err(why) => {
                    println!(
                        "{NAME}: disk on port {port} \"{name}\": {}; it is given up on",
                        why.why()
                    );
                    // It goes, and its memory stays the controller's where
                    // its slot was never disabled.
                    lock(&shared.xhci).disk_failed(k);
                    return;
                }
            }
        }
    });
}

/// How many times a disk's publishing is tried, and how long between
/// tries: see [`serve_disk`].
const PUBLISH_TRIES: u32 = 5;
const PUBLISH_WAIT: Duration = Duration::from_millis(500);

/// Why a disk that is up and answering could not be published to the
/// kernel.
enum Unpublished {
    /// Worth trying again: no memory for its window, no FIFO, or a kernel
    /// that had none to give either. The disk is still there and still
    /// answering.
    Again(String),
    /// Not worth trying again: the kernel refused the disk itself.
    Final(String),
}

impl Unpublished {
    fn why(&self) -> &str {
        match self {
            Unpublished::Again(w) | Unpublished::Final(w) => w,
        }
    }
}

/// Whether a disk whose publishing failed is tried again: there are tries
/// left, and what failed is something that a moment later may not fail.
fn try_again(left: u32, why: &Unpublished) -> bool {
    left > 0 && matches!(why, Unpublished::Again(_))
}

/// Whether a status the kernel answered is one that a moment later may not
/// be: it ran out of something, or it asked to be asked again.
fn worth_another_go(e: Status) -> bool {
    matches!(
        e,
        Status::NO_MEMORY | Status::NO_RESOURCES | Status::SHOULD_WAIT | Status::TIMED_OUT
    )
}

/// Disk `k`'s maker and model, or nothing when it does not say. Taken and
/// released like every other command here, so a keyboard is not frozen
/// while it is asked.
fn ask_name(shared: &'static Shared, k: usize) -> Option<(String, String)> {
    let (what, pending) = {
        let mut x = lock(&shared.xhci);
        x.quiet(true);
        let what = x.disk_name(k);
        x.quiet(false);
        (what, x.pending())
    };
    if pending {
        while service(shared) {}
    }
    what.ok()
}

/// How long a disk may take to become ready.
const READY_WITHIN: Duration = Duration::from_secs(10);

/// Disk `k` ready, and its size: TEST UNIT READY until it says so, each
/// look with the controller taken and every wait between them without,
/// so that a keyboard is not frozen while a disk spins up.
fn bring_up(shared: &'static Shared, k: usize) -> Result<u64, String> {
    let start = Instant::now();
    loop {
        let (ready, pending) = {
            let mut x = lock(&shared.xhci);
            x.quiet(true);
            let ready = x.disk_ready(k);
            x.quiet(false);
            (ready, x.pending())
        };
        if pending {
            while service(shared) {}
        }
        if ready? {
            break;
        }
        if start.elapsed() > READY_WITHIN {
            return Err("the disk never became ready".into());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let (size, pending) = {
        let mut x = lock(&shared.xhci);
        x.quiet(true);
        let size = x.disk_size(k);
        x.quiet(false);
        (size, x.pending())
    };
    if pending {
        while service(shared) {}
    }
    size
}

/// Serve disk `k`, ready, of `sectors` sectors, until it goes.
///
/// Every handle and every page taken on the way is given back on every
/// path out, and nothing is left half published: a disk that could not be
/// published is one the caller may try again, and one it gives up on is
/// retired with `disk_failed`. Before this, a failure here just logged and
/// returned, and the disk stayed in the controller with no one left to
/// publish it: enumerated, driven, and invisible to the kernel until the
/// stick was pulled out.
#[allow(clippy::too_many_arguments)]
fn serve_ready_disk(
    shared: &'static Shared,
    k: usize,
    name: &str,
    sectors: u64,
    port: &str,
    unit: usize,
    iface: u8,
    what: &(String, String),
) -> Result<(), Unpublished> {
    let dma = new_dma(
        shared.dma32,
        shared.bti,
        blk::DATA_MAX,
        Some((0, blk::DATA_MAX)),
    )
    .map_err(Unpublished::Again)?;
    let window = dma.window.expect("asked for above");
    // The window's memory back to the kernel: the controller's pin on it
    // and this process's mapping. Only once nothing can be moving data in
    // or out of it: every transfer of the disk ended or stopped
    // (`Xhci::disk_io` returns with none on its rings).
    let (ptr, len, pmt) = (dma.ptr as usize, dma.len, dma.pmt);
    let release = move || {
        // A disk whose device went while the controller kept its slot is
        // quarantined: the controller still holds the contexts and the
        // rings that name these pages, so nothing proves it has stopped
        // reading and writing them. They stay pinned and mapped until this
        // process dies, when the kernel resets the controller and takes
        // them back itself.
        if lock(&shared.xhci).disk_quarantined(k) {
            println!(
                "{NAME}: a disk's window of {} KiB is left to the controller: it was never disabled",
                len / 1024
            );
            return;
        }
        if let Err(e) = Dma::release(ptr as *mut u8, len, pmt) {
            println!("{NAME}: a disk's window: {e}");
        }
    };
    let (fifo, kernels) = match Fifo::<Msg>::create(blk::FIFO_DEPTH) {
        Ok(f) => f,
        Err(e) => {
            zx::close(window);
            release();
            let why = format!("fifo_create: {e}");
            return Err(match worth_another_go(e) {
                true => Unpublished::Again(why),
                false => Unpublished::Final(why),
            });
        }
    };
    // `maker\0model`, which the kernel copies in and keeps for
    // `/sys/block/<disk>/device/{vendor,model}`. It lives until the call
    // returns, which is what the kernel reads it inside.
    let said = format!("{}\0{}", what.0, what.1);
    let (said_at, said_len) = if what.0.is_empty() && what.1.is_empty() {
        (0, 0)
    } else {
        (said.as_ptr() as usize, said.len())
    };
    // SAFETY: two handles, which go to the kernel, a count, which of the
    // controller's disks it is (its root port and route, which a driver
    // started again finds it on), and a pointer to `said` with its length,
    // which the kernel reads before this returns.
    if let Err(e) = unsafe {
        zx::call(
            nr::ECLIPSE_BLOCK_SERVE,
            [
                kernels as usize,
                window as usize,
                sectors as usize,
                unit,
                said_at,
                said_len,
            ],
        )
    } {
        // The kernel refused the call, so it took neither handle.
        zx::close(window);
        zx::close(kernels);
        drop(fifo);
        release();
        let why = format!("block_serve: {e}");
        return Err(match worth_another_go(e) {
            true => Unpublished::Again(why),
            false => Unpublished::Final(why),
        });
    }
    let place = format!("xhci@{}-{port}.{iface}", shared.index);
    status::publish(
        &format!("driver.{place}"),
        &[
            ("program", NAME),
            ("device", &place),
            ("serves", "kernel"),
            ("sectors", &sectors.to_string()),
            ("name", name),
        ],
    );
    println!("{NAME}: {place} \"{name}\" is a disk of {sectors} sectors");
    let daddr = dma.daddr;
    let command_max = lock(&shared.xhci)
        .disks
        .get(k)
        .and_then(|d| d.as_ref())
        .map_or(blk::DATA_MAX, |d| d.command_max)
        .max(blk::SECTOR);
    let mut disk = UsbDisk {
        shared,
        disk: k,
        sectors,
        command_max,
        daddr,
    };
    let why = serve_until_gone(&mut disk, &fifo);
    println!("{NAME}: {place}: stopped serving: {why}");
    // The FIFO goes with this thread: the kernel waits for a driver of this
    // disk again, and drops it when none comes. The window it holds keeps
    // its pages for as long as it does; the controller's pin and this
    // mapping go, or every plug of a disk kept 1 MiB.
    drop(fifo);
    release();
    Ok(())
}

/// The threads serving disks, to wake with [`KICK`] when a disk may have
/// gone.
/// (As numbers: musl's `pthread_t` is a pointer, which a static cannot hold.)
static DISK_THREADS: Mutex<Vec<usize>> = Mutex::new(Vec::new());
/// The signal that wakes a disk's thread from its wait on the kernel.
const KICK: libc::c_int = libc::SIGUSR1;

extern "C" fn kicked(_: libc::c_int) {}

/// Have [`KICK`] cut a wait short, without killing anyone.
fn take_kicks() {
    // SAFETY: a handler that does nothing, without SA_RESTART so that the
    // wait it lands in ends.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = kicked as extern "C" fn(libc::c_int) as usize;
        libc::sigemptyset(&mut sa.sa_mask);
        libc::sigaction(KICK, &sa, std::ptr::null_mut());
    }
}

/// How many times [`kick_disks`] has been called: a kick that came while
/// the thread was not waiting is seen by this.
static KICKS: AtomicUsize = AtomicUsize::new(0);

/// Wake every disk's thread to look whether its disk is still there.
fn kick_disks() {
    KICKS.fetch_add(1, Ordering::SeqCst);
    for &t in lock(&DISK_THREADS).iter() {
        // SAFETY: a thread on the list has not ended: it takes itself off
        // under this lock before it does.
        unsafe { libc::pthread_kill(t as libc::pthread_t, KICK) };
    }
}

/// Answer the kernel's requests for `disk` until its end of the FIFO goes,
/// the disk stops answering, or it is pulled out. Each turn is one call:
/// the replies go out and the next requests come in. A disk pulled out
/// kicks the thread awake, and its FIFO goes then.
fn serve_until_gone(disk: &mut UsbDisk, fifo: &Fifo<Msg>) -> Status {
    // SAFETY: this thread's own id.
    let me = unsafe { libc::pthread_self() } as usize;
    lock(&DISK_THREADS).push(me);
    let why = serve_turns(disk, fifo);
    lock(&DISK_THREADS).retain(|&t| t != me);
    why
}

fn serve_turns(disk: &mut UsbDisk, fifo: &Fifo<Msg>) -> Status {
    let mut msgs = [Msg::default(); blk::FIFO_DEPTH];
    let mut got = 0;
    let mut kicks = KICKS.load(Ordering::SeqCst);
    let gone = |disk: &UsbDisk| {
        let x = lock(&disk.shared.xhci);
        x.disks.get(disk.disk).is_none_or(|d| d.is_none())
    };
    loop {
        let now = KICKS.load(Ordering::SeqCst);
        if now != kicks {
            kicks = now;
            if gone(disk) {
                let _ = fifo.write(&msgs[..got]);
                return Status::PEER_CLOSED;
            }
        }
        got = match fifo.reply_wait_once(&mut msgs, got) {
            Ok(n) => n,
            // The replies went before the kick; the next turn looks.
            Err(Status::INTERNAL_INTR_RETRY) => 0,
            Err(e) => return e,
        };
        if got == 0 {
            continue;
        }
        let (capacity, has_flush) = (disk.capacity(), disk.has_flush());
        let mut failed = None;
        blk::answer(&mut msgs[..got], capacity, has_flush, |ios, done| {
            if failed.is_none() {
                if let Err(status) = disk.run(ios, done) {
                    failed = Some(status);
                }
            }
        });
        if let Some(status) = failed {
            let _ = fifo.write(&msgs[..got]);
            return status;
        }
    }
}

/// Serve every disk the controller added since the last look.
/// Tell the kernel what is on this controller, for `/sys/bus/usb/devices`
/// and so for `lsusb`, when it has changed since the last time.
///
/// Called wherever a device may have come or gone. The kernel keeps a tree
/// and not a stream, so re-announcing the whole list is the whole of
/// hot-plug on this side; the revision is what keeps it from being a system
/// call per service pass.
fn announce_usb(shared: &'static Shared) {
    if shared.bdf.is_empty() {
        return;
    }
    let was = shared.usb_rev.load(Ordering::Relaxed);
    let Some((text, rev)) = lock(&shared.xhci).usb_announcement(&shared.bdf, was) else {
        return;
    };
    // SAFETY: a pointer to `text` with its length, which the kernel reads
    // before this returns, and nothing else of this process is named.
    let said = unsafe {
        zx::call(
            nr::ECLIPSE_USB_ANNOUNCE,
            [text.as_ptr() as usize, text.len(), 0, 0, 0, 0],
        )
    };
    match said {
        Ok(bus) => {
            shared.usb_rev.store(rev, Ordering::Relaxed);
            println!(
                "{NAME}: bus {bus} of /sys/bus/usb: {} device(s)",
                rev_count(&text)
            );
        }
        // Not fatal: the controller works, `lsusb` does not. An older
        // kernel has no such call at all.
        Err(e) => println!("{NAME}: /sys/bus/usb: {e}"),
    }
}

/// How many devices an announcement carries: its lines but the first,
/// which is the controller.
fn rev_count(text: &str) -> usize {
    text.lines().count().saturating_sub(1)
}

fn serve_new_disks(shared: &'static Shared) {
    let fresh: Vec<_> = {
        let mut x = lock(&shared.xhci);
        let ks = x.new_disks();
        ks.into_iter()
            .filter_map(|k| {
                x.disks[k]
                    .as_ref()
                    .map(|d| (k, d.name.clone(), d.path.clone(), d.unit, d.iface))
            })
            .collect()
    };
    for (k, name, path, unit, iface) in fresh {
        serve_disk(shared, k, name, path, unit, iface);
    }
}

/// DMA memory for the controller: below 4 GiB when it reaches no higher.
fn new_dma(
    dma32: bool,
    bti: Handle,
    len: usize,
    window: Option<(usize, usize)>,
) -> Result<Dma, String> {
    if dma32 {
        Dma::new_below(bti, len, window, claim::DMA32_LIMIT)
    } else {
        Dma::new(bti, len, window)
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let index: usize = match args.get(1).map(|a| a.parse()) {
        None => 0,
        Some(Ok(index)) => index,
        Some(Err(_)) => die("usage: udrv-xhci [N]"),
    };
    let claim = match claim::claim(claim::KIND_XHCI, index, 300) {
        Ok(c) => c,
        Err(Status::NO_GATEWAY) => {
            println!("{NAME}: the gateway is off (zircon.gateway=0 on the command line?)");
            exit(2);
        }
        Err(e) => die(format_args!(
            "claim (boot with udriver=xhci@N and a controller there): {e}"
        )),
    };
    if !claim.pci {
        die("the claim is not of a PCI function");
    }
    take_kicks();
    let regs = claim.map_regs().unwrap_or_else(|e| die(e));
    // How much of the BAR was claimed: every register offset the
    // controller names is proved to be inside it before it is read.
    let bar = claim.size as usize;
    // SAFETY: the claimed BAR, just mapped, of `bar` bytes.
    let dma32 = unsafe { xhci::needs_dma32(regs, bar, claim.pci_id) };
    if dma32 {
        println!("{NAME}: the controller reaches 32-bit addresses only");
    }
    let dma = new_dma(dma32, claim.bti, xhci::DMA_SIZE, None).unwrap_or_else(|e| die(e));
    if claim.interrupt.is_none() {
        println!("{NAME}: no interrupt; polling");
    }
    // SAFETY: `regs` is the claimed BAR, mapped for good, of `bar` bytes;
    // `dma` is DMA_SIZE zeroed bytes the controller sees at `daddr`,
    // mapped for good, touched by no one else.
    let x =
        unsafe { Xhci::new(regs, bar, &dma, claim.interrupt.is_some()) }.unwrap_or_else(|e| die(e));
    let shared: &'static Shared = Box::leak(Box::new(Shared {
        index,
        bti: claim.bti,
        dma32,
        xhci: Mutex::new(x),
        served: Mutex::new(BTreeMap::new()),
        quiet: Mutex::new(Vec::new()),
        leds: Mutex::new(Vec::new()),
        led_wanted: Condvar::new(),
        repeats: evdev::RepeatKick::new(),
        stalls: evdev::RepeatKick::new(),
        failed: Mutex::new(BTreeMap::new()),
        retries: evdev::RepeatKick::new(),
        bdf: match claim::PciFn::of(claim::KIND_XHCI, index).place() {
            Ok((bus, dev, func)) => format!("{bus:02x}:{dev:02x}.{func}"),
            Err(e) => {
                println!("{NAME}: the kernel would not say where this controller sits ({e}): its devices are not published in /sys/bus/usb");
                String::new()
            }
        },
        usb_rev: AtomicU64::new(Xhci::NEVER_ANNOUNCED),
    }));
    // A device is seen on its port a moment after the port has power.
    std::thread::sleep(Duration::from_millis(50));
    let mut added = Vec::new();
    let ports = lock(&shared.xhci).ports();
    for port in 1..=ports {
        // What the port reads before anything is done about it: on a
        // machine nobody here can touch, this log is the only account of
        // a keyboard that did not come up.
        let sc = lock(&shared.xhci).port_status(port);
        println!("{NAME}: port {port}: {}", xhci::port_say(sc));
        if settled(shared, port) {
            let mut x = lock(&shared.xhci);
            attach(shared, &mut x, port, &mut added);
        }
    }
    // Every root port that came up with nothing driven on it is looked at
    // again a few times: a device plugged in before the machine booted
    // does not have to be seen in the moment the ports are given power
    // (the controller, the firmware's handoff and the device itself all
    // come up at once), and nothing but this would look at that port
    // again -- a port that reads nothing raises no change for the
    // interrupt to carry. It is the four tries of `PORT_INIT_TRIES`
    // again, so an empty port costs four reads of a register and then
    // nothing.
    {
        let x = lock(&shared.xhci);
        let mut failed = lock(&shared.failed);
        for port in 1..=ports {
            if !x.attached(port) {
                failed.entry(port).or_insert(0);
            }
        }
    }
    shared.retries.kick();
    walk_new_hubs(shared, &mut added);
    for (hid, info, place, keyboard) in added {
        serve(shared, hid, info, &place, keyboard);
    }
    serve_new_disks(shared);
    announce_usb(shared);
    if lock(&shared.served).is_empty() && lock(&shared.xhci).disks.is_empty() {
        println!("{NAME}: no keyboard, pointer or disk on the controller yet");
    }

    std::thread::spawn(move || repeat_keys(shared));
    std::thread::spawn(move || stall_watch(shared));
    std::thread::spawn(move || retry_attach(shared));
    std::thread::spawn(move || loop {
        let want = {
            let mut leds = lock(&shared.leds);
            while leds.is_empty() {
                leds = shared
                    .led_wanted
                    .wait(leds)
                    .unwrap_or_else(|p| p.into_inner());
            }
            std::mem::take(&mut *leds)
        };
        {
            let mut x = lock(&shared.xhci);
            for (hid, report) in want {
                if let Err(e) = x.set_leds(hid, report) {
                    println!("{NAME}: LEDs: {e}");
                }
            }
        }
        // What came while the LEDs went out waits in the controller's
        // stash, and no interrupt will say so again.
        while service(shared) {}
    });

    loop {
        while service(shared) {}
        match claim.interrupt {
            Some(irq) => {
                if let Err(e) = claim::interrupt_wait(irq) {
                    die(format_args!("interrupt_wait: {e}"));
                }
            }
            None => std::thread::sleep(Duration::from_millis(5)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn after_a_request_fails_on_the_way_the_rest_fail_untried() {
        let groups = [(0, 2, 8192), (2, 1, 4096), (3, 1, 4096), (4, 1, 4096)];
        let mut done = [true; 5];
        let mut tried = Vec::new();
        let gone = run_batch(&groups, &mut done, |(i, _, _)| {
            tried.push(i);
            match i {
                0 => Outcome::Done(true),
                2 => Outcome::Failed { gone: false },
                _ => Outcome::Done(true),
            }
        });
        assert!(!gone);
        assert_eq!(tried, [0, 2], "nothing waited on after the failure");
        assert_eq!(done, [true, true, false, false, false]);
    }

    #[test]
    fn a_long_request_holds_the_controller_a_piece_at_a_time() {
        let mb = 1024 * 1024;
        let max = xhci::command_bytes(3);
        let got: Vec<_> = holds(mb + 4096, max).collect();
        assert_eq!(got.len(), 9);
        assert_eq!(got[0], (0, max));
        assert_eq!(got[8], (mb, 4096));
        assert_eq!(holds(512, max).collect::<Vec<_>>(), [(0, 512)]);
        assert_eq!(holds(0, max).count(), 0);
        assert!(max.is_multiple_of(blk::SECTOR));
        assert!(xhci::command_bytes(4) >= blk::DATA_MAX, "SuperSpeed");
    }

    #[test]
    fn a_keyboard_back_on_its_port_is_the_same_device_and_another_is_not() {
        let kbd = usbhid::keyboard_info("Kbd", "usb-xhci0-3/input0", [1, 2, 3]);
        assert!(same_device(&kbd, &kbd.clone()));
        let elsewhere = usbhid::keyboard_info("Kbd", "usb-xhci0-4/input0", [1, 2, 3]);
        assert!(!same_device(&kbd, &elsewhere));
        let mouse = usbhid::boot_mouse().info("Kbd", "usb-xhci0-3/input0", [1, 2, 3]);
        assert!(!same_device(&kbd, &mouse));
    }

    #[test]
    fn the_same_keyboard_on_another_port_is_the_same_keyboard() {
        let kbd = usbhid::keyboard_info("Kbd", "usb-xhci0-3/input0", [1, 2, 3]);
        // The socket a USB 3 connector enumerates on depends on the speed
        // it is reached at, so the same keyboard back in the same hole can
        // be another port: it still gets its node back.
        let elsewhere = usbhid::keyboard_info("Kbd", "usb-xhci0-4/input0", [1, 2, 3]);
        assert!(same_kind(&kbd, &elsewhere));
        // Another make, or a pointer, is not it wherever it is.
        let other = usbhid::keyboard_info("Kbd", "usb-xhci0-3/input0", [1, 2, 9]);
        assert!(!same_kind(&kbd, &other));
        let mouse = usbhid::boot_mouse().info("Kbd", "usb-xhci0-4/input0", [1, 2, 3]);
        assert!(!same_kind(&kbd, &mouse));
    }

    #[test]
    fn a_disk_gone_ends_the_batch_and_says_so() {
        let mut done = [true; 2];
        let gone = run_batch(&[(0, 1, 512), (1, 1, 512)], &mut done, |_| {
            Outcome::Failed { gone: true }
        });
        assert!(gone);
        assert_eq!(done, [false, false]);
    }

    #[test]
    fn a_request_refused_does_not_stop_the_rest() {
        let mut done = [true; 2];
        let gone = run_batch(&[(0, 1, 512), (1, 1, 512)], &mut done, |(i, _, _)| {
            Outcome::Done(i == 1)
        });
        assert!(!gone);
        assert_eq!(done, [false, true]);
    }

    #[test]
    fn a_kernel_that_ran_out_of_something_is_asked_again_and_a_refusal_is_not() {
        // The disk is up and answering: what failed is this side of it.
        for e in [
            Status::NO_MEMORY,
            Status::NO_RESOURCES,
            Status::SHOULD_WAIT,
            Status::TIMED_OUT,
        ] {
            assert!(worth_another_go(e), "{e}");
        }
        // The kernel refused the disk itself: trying again gets the same
        // answer, and the stick is not served by waiting.
        for e in [
            Status::INVALID_ARGS,
            Status::ALREADY_EXISTS,
            Status::NOT_SUPPORTED,
            Status::ACCESS_DENIED,
            Status::NOT_FOUND,
        ] {
            assert!(!worth_another_go(e), "{e}");
        }
    }

    #[test]
    fn a_disk_is_tried_again_while_there_are_tries_left_and_the_failure_may_pass() {
        let again = || Unpublished::Again("no memory for its window".into());
        let refused = || Unpublished::Final("block_serve: INVALID_ARGS".into());
        // Losing a disk that is up and answering over a moment's worth of
        // memory means pulling the stick out and plugging it in again to
        // get it back, so the first try is not the only one.
        assert!(try_again(PUBLISH_TRIES - 1, &again()), "more than one try");
        assert!(try_again(1, &again()));
        assert!(!try_again(0, &again()), "and the last try is the last");
        // The kernel refusing the disk itself is not tried again, whatever
        // is left: the answer would be the same and the thread would sit
        // there for it.
        for left in 0..=PUBLISH_TRIES {
            assert!(!try_again(left, &refused()), "{left}");
        }
    }
}
