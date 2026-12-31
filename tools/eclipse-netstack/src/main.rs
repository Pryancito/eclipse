//! `eclipse-netstack N ADDR/PREFIX[,GATEWAY] [driver=process|card=kernel|card=e1000e]`
//! or `eclipse-netstack N dhcp|none [driver=process|card=kernel|card=e1000e]`: a network
//! stack for virtio network card `N`, in this process, with the address
//! `ADDR` or the one a DHCP server leases it. What is not for the card's network goes to the
//! gateway, the one written or the lease's. When the machine's network
//! settings name the card, what they say is used and not the command line
//! (`netstack::governed`).
//!
//! The card must be one the kernel left to userspace
//! (`udriver=virtio-net@N` on its command line) and that no driver has.
//! This process is its driver: it claims the card, and its threads read
//! the card's rings and fill them themselves (`udrivers::net`), so a frame
//! goes from the card to the stack and back without a change of process.
//! When the card or this process fails, the process ends and whoever
//! started it starts it again; the kernel keeps the sockets meanwhile.
//!
//! With `driver=process` the driver is a process of its own, as it was
//! before the two were one: this starts it (`/bin/udrv-virtio-net N
//! stack=FD`), with a channel on which the driver hands the card over, and
//! starts it again when it dies. The address, the connections and what
//! smoltcp knows of the neighbours stay through that, which is what the
//! second process buys; every frame pays for it with a change of process
//! each way.
//!
//! With `card=kernel` the card is not a virtio one of this process's but
//! card `N` of the ones the kernel drives, the loopback not counted, or
//! the first after it that the kernel lends (`udrivers::lent`): its driver stays in the kernel and
//! gives this process the frames. Until this stack has drivers of its own
//! for such cards, that is how it is the network of a machine that has
//! one. The loan ends with this process, and the card is the kernel's
//! stack's again.
//!
//! With `card=e1000e` the card is Intel 82574 `N` (QEMU's `e1000e`), which
//! the boot left to userspace (`udriver=e1000e@N`), and this process is
//! its driver as it is a virtio card's (`udrivers::e1000e`): the kernel
//! has nothing of it but its interrupt and, when this process dies, its
//! reset.
//!
//! The kernel has no interface for this card. The stack answers for its
//! address by itself (ARP, ICMP echo), and serves the kernel the datagram
//! and stream sockets of the programs that asked for this stack
//! (`eclipse_netstack_serve`; `netstack::socks` has what the two say to
//! each other). On a kernel that has no such call it answers for its
//! address and nothing else.
//!
//! The kernel's other cards are this stack's too, whichever card it
//! started with: every one the boot lends is borrowed at the start, and
//! each has a stack of its own here, with its settings' address or a
//! lease's, a thread for its frames and one for its time. The kernel
//! still speaks on one channel, which it is given with the first card;
//! the others are said to it apart, and what the kernel says goes to the
//! stack of the card it is for (`netstack::cards`).
//!
//! Three threads share the stack, under one lock. The card's sleeps on
//! the card's interrupt (or on the driver's FIFO), takes what the card
//! did, a turn at a time, and sends the kernel what arrived, all in one
//! message. The sockets' takes what the kernel says, every message that is
//! waiting, and gives the card the frames that made, all at once. The third sleeps until the stack has something
//! to do that no message brings about: asking again for a neighbour that
//! did not answer, sending again a segment nobody acknowledged.
//!
//! One message for all that arrived is what keeps this from costing a
//! change of process for each datagram or segment: whoever is woken runs
//! at once, so a wake for each is one at a time through four processes.
//! The card is given what there is for it as seldom: a receive slot to
//! give back waits for a frame to go with. And a driver that is a process
//! of its own is woken as seldom, for the same reason: there the
//! acknowledgement of what a program was just told waits a moment for the
//! program's answer (`HOLD`).
//!
//! The kernel is also told how much the card has carried, since it is the
//! kernel that shows the machine's interfaces and their counts: at once
//! after a quiet while and a few times a second while frames go
//! (`netstack::counts`), by whichever thread has just had a turn, and by
//! the third when no turn comes to say the last of it.
//!
//! The kernel is given its sockets at the start, with the first card and
//! the address it has then, if it has one, and is told each card again
//! whenever its address or its gateway changes (`CARD`): with a lease,
//! when one is lost, and when somebody on the machine sets them (`ip
//! addr`, `ip route`, `ifconfig`), which the kernel asks of this stack
//! (`ADDRESS`, `GATEWAY`: `netstack::cards`). An address set that way
//! stays: no server is asked for one after it.
//!
//! Exit status: 2 for a command line that is not one, 1 when there is no
//! card to take, when the card fails, and when a driver of its own cannot
//! be started or gives no card.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{exit, Child, Command};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread::Thread;
use std::time::Duration;

use netstack::cards;
use netstack::counts::{Counts, Teller};
use netstack::governed;
use netstack::port::Port;
use netstack::resolv::{self, Applied, Named};
use netstack::socks::lease::{Addressing, Lease};
use netstack::socks::more;
use netstack::socks::neigh;
use netstack::socks::six::Sixes;
use netstack::socks::tcp::OP_WRITE;
use netstack::socks::{parse_header, Arrived, Stack, MESSAGE_MAX, OP_FRAMES, OP_PING, OP_SEND};
use smoltcp::iface::{InterfaceBuilder, NeighborCache, Routes};
use smoltcp::time::Instant;
use smoltcp::wire::{EthernetAddress, IpCidr, Ipv4Address, Ipv4Cidr};
use udrivers::channel::Channel;
use udrivers::claim;
use udrivers::fifo::Fifo;
use udrivers::lent::Lent;
use udrivers::net::{self, Feeder, Msg, NoCard, Offer, BUF_SIZE};
use udrivers::status;
use udrivers::virtio::Device;
use udrivers::zx::{self, nr, Handle, Status};
use udrivers::{e1000e, genet, macb, pcnet, sunxi};

const NAME: &str = "eclipse-netstack";
const USAGE: &str =
    "usage: eclipse-netstack N ADDR/PREFIX[,GATEWAY]|dhcp|none [driver=process|card=kernel|card=e1000e|card=pcnet|card=genet|card=macb|card=sunxi-gmac]";
/// The word that asks for the card's driver in a process of its own.
const APART: &str = "driver=process";
/// The word for a card the kernel drives and lends, in place of a virtio
/// card of this process's own.
const KERNELS: &str = "card=kernel";
/// The word for an e1000e the boot left to userspace, which this process
/// drives, in place of a virtio card.
const E1000E: &str = "card=e1000e";
/// The word for an AMD PCnet the boot left to userspace, which this process
/// drives as it does an e1000e.
const PCNET: &str = "card=pcnet";
const GENET: &str = "card=genet";
const MACB: &str = "card=macb";
const SUNXI_GMAC: &str = "card=sunxi-gmac";
/// The card's driver, when it is a process of its own, which this one
/// starts.
const DRIVER: &str = "/bin/udrv-virtio-net";
/// The messages of one turn: as many as the driver's FIFO holds, which is
/// more than a card has slots.
const TURN: usize = net::FIFO_DEPTH;
const _: () = assert!(net::SLOTS <= TURN);
/// The longest pause before the driver is started again, which is where
/// the pauses stop doubling for one that keeps dying.
const PAUSE_MAX: Duration = Duration::from_secs(8);
/// A driver that lasted this long was working: the next pause is the
/// shortest again.
const SETTLED: Duration = Duration::from_secs(10);

fn die(what: impl std::fmt::Display) -> ! {
    println!("{NAME}: {what}");
    exit(1);
}

/// The window of a card, mapped here until dropped.
struct Window {
    ptr: *mut u8,
    len: usize,
}

impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: the mapping `zx::map` made, which nothing uses any more:
        // the port over it is dropped first.
        unsafe { libc::munmap(self.ptr.cast(), self.len) };
    }
}

/// The card, when this process is its driver: what any thread needs to
/// give it frames to send and its receive slots back.
struct Own {
    rings: Rings,
    /// The card's interrupt, or `None` where the card has to be looked at.
    interrupt: Option<Handle>,
}

/// The card's giving side, by the kind of card. Taken before the stack's
/// lock and never with it held: whoever has it gives the card what the
/// stack has for it now, so two threads' frames reach the card in the
/// order the stack made them.
enum Rings {
    /// A virtio card: the offering halves of its queues.
    Virtio {
        device: Device,
        feeder: Mutex<Feeder>,
    },
    /// An e1000e: the tails of its rings.
    E1000e { giver: Mutex<e1000e::Giver> },
    /// A PCnet: its rings' giving side.
    Pcnet { giver: Mutex<pcnet::Giver> },
    /// A GENET: its rings' giving side.
    Genet { giver: Mutex<genet::Giver> },
    /// A GEM: its rings' giving side.
    Macb { giver: Mutex<macb::Giver> },
    /// A D1's GMAC: its rings' giving side.
    SunxiGmac { giver: Mutex<sunxi::Giver> },
}

impl Own {
    /// Give the card what the stack has for it: the receive slots it has
    /// read and the frames it wants sent. With `when_due`, only if that is
    /// worth a trip to the card ([`Port::due`]).
    fn give(&self, host: &Host, msgs: &mut [Msg; TURN], when_due: bool) {
        match &self.rings {
            Rings::Virtio { device, feeder } => {
                let mut feeder = locked(feeder);
                let n = Self::outgoing(host, msgs, when_due);
                if n == 0 {
                    return;
                }
                match feeder.give(&msgs[..n]) {
                    Ok((rx, tx)) => {
                        if rx {
                            device.notify(net::RXQ);
                        }
                        if tx {
                            device.notify(net::TXQ);
                        }
                    }
                    // The port makes them and checks them: a bug here, and
                    // nothing to carry on with.
                    Err(m) => die(format_args!(
                        "a message for the card that means nothing: {m:?}"
                    )),
                }
            }
            Rings::E1000e { giver, .. } => {
                let mut giver = locked(giver);
                let n = Self::outgoing(host, msgs, when_due);
                if n == 0 {
                    return;
                }
                if let Err(m) = giver.give(&msgs[..n]) {
                    die(format_args!(
                        "a message for the card that means nothing: {m:?}"
                    ))
                }
            }
            Rings::Pcnet { giver } => {
                let mut giver = locked(giver);
                let n = Self::outgoing(host, msgs, when_due);
                if n == 0 {
                    return;
                }
                if let Err(m) = giver.give(&msgs[..n]) {
                    die(format_args!(
                        "a message for the card that means nothing: {m:?}"
                    ))
                }
            }
            Rings::Genet { giver } => {
                let mut giver = locked(giver);
                let n = Self::outgoing(host, msgs, when_due);
                if n == 0 {
                    return;
                }
                if let Err(m) = giver.give(&msgs[..n]) {
                    die(format_args!(
                        "a message for the card that means nothing: {m:?}"
                    ))
                }
            }
            Rings::Macb { giver } => {
                let mut giver = locked(giver);
                let n = Self::outgoing(host, msgs, when_due);
                if n == 0 {
                    return;
                }
                if let Err(m) = giver.give(&msgs[..n]) {
                    die(format_args!(
                        "a message for the card that means nothing: {m:?}"
                    ))
                }
            }
            Rings::SunxiGmac { giver } => {
                let mut giver = locked(giver);
                let n = Self::outgoing(host, msgs, when_due);
                if n == 0 {
                    return;
                }
                if let Err(m) = giver.give(&msgs[..n]) {
                    die(format_args!(
                        "a message for the card that means nothing: {m:?}"
                    ))
                }
            }
        }
    }

    /// What the stack has for the card, into `msgs`: how many. With
    /// `when_due`, only if that is worth a trip to the card.
    fn outgoing(host: &Host, msgs: &mut [Msg; TURN], when_due: bool) -> usize {
        {
            let shared = locked(&host.shared);
            let port = shared.stack.device();
            if when_due && !port.due() {
                0
            } else {
                port.outgoing(msgs)
            }
        }
    }
}

/// The card, when it is one the kernel drives and has lent to this
/// process: what any thread needs to give it frames to send and its
/// receive slots back.
struct Borrowed {
    lent: Lent,
    /// Taken before the stack's lock and never with it held, as
    /// [`Own::feeder`] is and for the same reason: two threads' frames
    /// reach the card in the order the stack made them.
    giving: Mutex<()>,
}

impl Borrowed {
    /// Give the kernel what the stack has for the card: the receive slots
    /// it has read and the frames it wants sent, which the card has
    /// before this returns unless it has no room. With `when_due`, only if
    /// that is worth the call ([`Port::due`]). The transmit slots the card
    /// is through with come back with the same call.
    ///
    /// Whether the stack is owed another turn: it had run out of transmit
    /// slots, so what it had to send may not all be made yet, and some
    /// came back. Nothing else would bring that turn: the kernel wakes the
    /// card's thread for a slot only when a frame had to wait for the
    /// card.
    fn give(&self, host: &Host, msgs: &mut [Msg; TURN], when_due: bool) -> bool {
        if host.gone.load(Ordering::Acquire) {
            return false;
        }
        let _giving = locked(&self.giving);
        let (n, short) = {
            let shared = locked(&host.shared);
            let port = shared.stack.device();
            let short = !port.can_send();
            if when_due && !port.due() {
                (0, short)
            } else {
                (port.outgoing(msgs), short)
            }
        };
        if n == 0 {
            return false;
        }
        let back = match self.lent.turn(msgs, n, false, false) {
            Ok(back) => back,
            // A card a program made, taken away: its own thread says so
            // and lets its place go; the stack goes on.
            Err(_) if self.lent.made => {
                host.gone.store(true, Ordering::Release);
                return false;
            }
            Err(e) => die(format_args!(
                "the kernel's card is gone (net_lent_turn: {e})"
            )),
        };
        if back == 0 {
            return false;
        }
        let shared = locked(&host.shared);
        for m in &msgs[..back] {
            if !shared.stack.device().take(m) {
                println!("{NAME}: a message from the kernel's card that means nothing: {m:?}");
            }
        }
        short
    }
}

/// How the stack's threads reach the card.
#[derive(Clone)]
enum Wire {
    /// Through its driver, a process of its own, down the driver's FIFO.
    Driver(Arc<Fifo<Msg>>),
    /// It is this process's.
    Own(Arc<Own>),
    /// It is the kernel's, lent.
    Kernel(Arc<Borrowed>),
}

/// What the card's thread has of the card besides the [`Wire`].
enum Taker {
    /// The driver's process, and its window, held for the port over it,
    /// which the interface has: dropped, with the rest of the link, once
    /// the interface is on another.
    Driver { driver: Child, _window: Window },
    /// The taking halves of a virtio card's rings.
    Own(net::Card),
    /// The taking ends of an e1000e's rings.
    E1000e(e1000e::Taker),
    /// The taking ends of a PCnet's rings.
    Pcnet(pcnet::Taker),
    /// The taking ends of a GENET's rings, and its link.
    Genet(genet::Taker),
    /// The taking ends of a GEM's rings, and its link.
    Macb(macb::Taker),
    /// The taking ends of a D1 GMAC's rings, and its link.
    SunxiGmac(sunxi::Taker),
    /// Nothing: the kernel has the card, and the wire is the loan.
    Kernel,
}

/// A card as the stack has it: its own, or a driver's that serves it.
struct Link {
    wire: Wire,
    taker: Taker,
    mac: [u8; 6],
}

/// Take card `index` for this process to drive: the link to it, and the
/// port for the stack, which is over the card's own slots.
fn take(index: usize) -> Result<(Link, Port), String> {
    let driven = net::drive(index, false).map_err(|e| match e {
        NoCard::NoGateway => "the gateway is off (zircon.gateway=0 on the command line?)".into(),
        NoCard::Other(e) => e,
    })?;
    if driven.irq_refused {
        println!("{NAME}: the device refused MSI-X vector 0; polling");
    }
    // SAFETY: the slots of the DMA memory, which is mapped for as long as
    // the process lasts; the card and this port are all that read or write
    // them, a slot at a time as the rings say whose it is.
    let port = unsafe { Port::new(driven.dma.ptr.add(net::DMA_WIN), net::RX_BUFS, net::TX_BUFS) }
        .ok_or("a card with more slots than a port takes")?;
    Ok((
        Link {
            wire: Wire::Own(Arc::new(Own {
                rings: Rings::Virtio {
                    device: driven.device,
                    feeder: Mutex::new(driven.feeder),
                },
                interrupt: driven.interrupt,
            })),
            taker: Taker::Own(driven.card),
            mac: driven.mac,
        },
        port,
    ))
}

/// Take e1000e `index` for this process to drive: the link to it, and the
/// port for the stack, which is over the card's own slots.
fn take_e1000e(index: usize) -> Result<(Link, Port), String> {
    let driven = e1000e::drive(index).map_err(|e| match e {
        NoCard::NoGateway => "the gateway is off (zircon.gateway=0 on the command line?)".into(),
        NoCard::Other(e) => e,
    })?;
    if driven.interrupt.is_none() {
        println!("{NAME}: the card has no interrupt; polling");
    }
    // SAFETY: the slots of the DMA memory, which is mapped for as long as
    // the process lasts; the card and this port are all that read or write
    // them, a slot at a time as the rings say whose it is.
    let port = unsafe {
        Port::new(
            driven.dma.ptr.add(e1000e::WIN_AT),
            net::RX_BUFS,
            net::TX_BUFS,
        )
    }
    .ok_or("a card with more slots than a port takes")?;
    Ok((
        Link {
            wire: Wire::Own(Arc::new(Own {
                rings: Rings::E1000e {
                    giver: Mutex::new(driven.giver),
                },
                interrupt: driven.interrupt,
            })),
            taker: Taker::E1000e(driven.taker),
            mac: driven.mac,
        },
        port,
    ))
}

/// Take PCnet `index` for this process to drive, as [`take_e1000e`] does
/// an e1000e.
fn take_pcnet(index: usize) -> Result<(Link, Port), String> {
    let driven = pcnet::drive(index).map_err(|e| match e {
        NoCard::NoGateway => "the gateway is off (zircon.gateway=0 on the command line?)".into(),
        NoCard::Other(e) => e,
    })?;
    if driven.interrupt.is_none() {
        println!("{NAME}: the card has no interrupt; polling");
    }
    // SAFETY: as in `take_e1000e`.
    let port = unsafe {
        Port::new(
            driven.dma.ptr.add(pcnet::WIN_AT),
            net::RX_BUFS,
            net::TX_BUFS,
        )
    }
    .ok_or("a card with more slots than a port takes")?;
    Ok((
        Link {
            wire: Wire::Own(Arc::new(Own {
                rings: Rings::Pcnet {
                    giver: Mutex::new(driven.giver),
                },
                interrupt: driven.interrupt,
            })),
            taker: Taker::Pcnet(driven.taker),
            mac: driven.mac,
        },
        port,
    ))
}

/// Take GENET `index` for this process to drive, as [`take_e1000e`] does
/// an e1000e.
fn take_genet(index: usize) -> Result<(Link, Port), String> {
    let driven = genet::drive(index).map_err(|e| match e {
        NoCard::NoGateway => "the gateway is off (zircon.gateway=0 on the command line?)".into(),
        NoCard::Other(e) => e,
    })?;
    if driven.interrupt.is_none() {
        println!("{NAME}: the card has no interrupt; polling");
    }
    // SAFETY: as in `take_e1000e`.
    let port = unsafe {
        Port::new(
            driven.dma.ptr.add(genet::WIN_AT),
            net::RX_BUFS,
            net::TX_BUFS,
        )
    }
    .ok_or("a card with more slots than a port takes")?;
    Ok((
        Link {
            wire: Wire::Own(Arc::new(Own {
                rings: Rings::Genet {
                    giver: Mutex::new(driven.giver),
                },
                interrupt: driven.interrupt,
            })),
            taker: Taker::Genet(driven.taker),
            mac: driven.mac,
        },
        port,
    ))
}

/// Take GEM `index` for this process to drive, as [`take_macb`] does a
/// GENET.
fn take_macb(index: usize) -> Result<(Link, Port), String> {
    let driven = macb::drive(index).map_err(|e| match e {
        NoCard::NoGateway => "the gateway is off (zircon.gateway=0 on the command line?)".into(),
        NoCard::Other(e) => e,
    })?;
    if driven.interrupt.is_none() {
        println!("{NAME}: the card has no interrupt; polling");
    }
    // SAFETY: as in `take_e1000e`.
    let port = unsafe { Port::new(driven.dma.ptr.add(macb::WIN_AT), net::RX_BUFS, net::TX_BUFS) }
        .ok_or("a card with more slots than a port takes")?;
    Ok((
        Link {
            wire: Wire::Own(Arc::new(Own {
                rings: Rings::Macb {
                    giver: Mutex::new(driven.giver),
                },
                interrupt: driven.interrupt,
            })),
            taker: Taker::Macb(driven.taker),
            mac: driven.mac,
        },
        port,
    ))
}

/// Take the D1's GMAC `index` for this process to drive, as [`take_macb`]
/// does a GEM.
fn take_sunxi_gmac(index: usize) -> Result<(Link, Port), String> {
    let driven = sunxi::drive(index).map_err(|e| match e {
        NoCard::NoGateway => "the gateway is off (zircon.gateway=0 on the command line?)".into(),
        NoCard::Other(e) => e,
    })?;
    if driven.interrupt.is_none() {
        println!("{NAME}: the card has no interrupt; polling");
    }
    // SAFETY: as in `take_e1000e`.
    let port = unsafe {
        Port::new(
            driven.dma.ptr.add(sunxi::WIN_AT),
            net::RX_BUFS,
            net::TX_BUFS,
        )
    }
    .ok_or("a card with more slots than a port takes")?;
    Ok((
        Link {
            wire: Wire::Own(Arc::new(Own {
                rings: Rings::SunxiGmac {
                    giver: Mutex::new(driven.giver),
                },
                interrupt: driven.interrupt,
            })),
            taker: Taker::SunxiGmac(driven.taker),
            mac: driven.mac,
        },
        port,
    ))
}

/// Borrow the kernel's card `index`: the link to it, and the port for the
/// stack, over a window of this process's that the kernel copies the
/// frames into and out of.
fn borrow(index: usize) -> Result<(Link, Port), String> {
    let lent = Lent::borrow(index, net::RX_BUFS, net::TX_BUFS).map_err(|e| match e {
        NoCard::NoGateway => "the gateway is off (zircon.gateway=0 on the command line?)".into(),
        NoCard::Other(e) => e,
    })?;
    lent_link(lent)
}

/// The devices of `kind` the boot left to userspace, by their number
/// (`/proc/udrivers` lists them as `kind@N`).
fn left_to_userspace(kind: &str) -> Vec<usize> {
    let listed = std::fs::read_to_string("/proc/udrivers").unwrap_or_default();
    numbers_in(&listed, kind)
}

/// The `N` of every `kind@N` in `listed`, in its order.
fn numbers_in(listed: &str, kind: &str) -> Vec<usize> {
    listed
        .split_whitespace()
        .filter_map(|word| word.strip_prefix(kind)?.strip_prefix('@')?.parse().ok())
        .collect()
}

/// How far the kernel's cards are looked through for one to borrow: more
/// than a machine has.
const KERNEL_CARDS: usize = 32;

/// Borrow every card the kernel lends from its card `from` on, `most` at
/// most: the links and the ports, in the kernel's order. A card that is
/// borrowed leaves the kernel's count, so the next is looked for in the
/// same place; one that is not to be had is passed over.
fn borrow_all(from: usize, most: usize) -> Vec<(Link, Port)> {
    let mut all = Vec::new();
    let mut index = from;
    while all.len() < most && index < KERNEL_CARDS {
        match Lent::try_borrow(index, net::RX_BUFS, net::TX_BUFS) {
            Ok(lent) => match lent_link(lent) {
                Ok(link) => all.push(link),
                Err(why) => {
                    println!("{NAME}: {why}");
                    break;
                }
            },
            Err(Status::ACCESS_DENIED | Status::NOT_SUPPORTED | Status::ALREADY_BOUND) => {
                index += 1
            }
            // No such card, or no kernel that lends.
            Err(_) => break,
        }
    }
    all
}

/// The link to a card that was borrowed, and the port for the stack.
fn lent_link(lent: Lent) -> Result<(Link, Port), String> {
    // SAFETY: the loan's window, which lasts as long as the loan does;
    // the kernel, during this process's own calls, and this port are all
    // that read or write it, a slot at a time as the messages say whose it
    // is. The loan is in the link, which outlives the interface the port
    // goes into: the process ends before either is dropped.
    let port = unsafe { Port::new(lent.window(), lent.rx_slots, lent.tx_slots) }
        .ok_or("a window with more slots than a port takes")?;
    let mac = lent.mac;
    Ok((
        Link {
            wire: Wire::Kernel(Arc::new(Borrowed {
                lent,
                giving: Mutex::new(()),
            })),
            taker: Taker::Kernel,
            mac,
        },
        port,
    ))
}

/// Start the driver of card `index`, a process of its own, and take the
/// card it offers: the link to it, and the port for the stack.
fn start(index: usize) -> Result<(Link, Port), String> {
    let (ours, theirs) = Channel::create().map_err(|e| match e {
        Status::NO_GATEWAY => "the gateway is off (zircon.gateway=0 on the command line?)".into(),
        e => format!("channel_create: {e}"),
    })?;
    let fd = theirs.into_fd().map_err(|e| format!("handle_to_fd: {e}"))?;
    let spawned = Command::new(DRIVER)
        .arg(index.to_string())
        .arg(format!("stack={fd}"))
        .spawn();
    // The driver has its copy, or there is no driver: either way this one
    // goes, so that a driver that dies closes the channel.
    // SAFETY: a descriptor this function made.
    unsafe { libc::close(fd) };
    let mut driver = spawned.map_err(|e| format!("{DRIVER}: {e}"))?;

    let mut bytes = [0u8; Offer::LEN];
    let mut handles: [Handle; Offer::HANDLES] = [0; Offer::HANDLES];
    let taken = ours
        .read(&mut bytes, &mut handles)
        .map_err(|e| format!("the driver went without offering a card: {e}"))
        .and_then(|(nbytes, nhandles)| {
            if nhandles != Offer::HANDLES {
                return Err(format!("an offer with {nhandles} handles"));
            }
            let (fifo, window) = (Fifo::from_handle(handles[0]), handles[1]);
            let offer = Offer::from_bytes(&bytes[..nbytes]).ok_or("an offer of the wrong size")?;
            let (rx, tx) = (offer.rx_slots as usize, offer.tx_slots as usize);
            let len = rx.saturating_add(tx).saturating_mul(BUF_SIZE);
            // The counts are checked before anything is mapped by them.
            // SAFETY: nothing is read or written through a null window.
            if unsafe { Port::new(core::ptr::null_mut(), rx, tx) }.is_none() {
                zx::close(window);
                return Err(format!("an offer of {rx} and {tx} slots"));
            }
            let window = Window {
                ptr: zx::map(window, len)?,
                len,
            };
            // SAFETY: `len` bytes just mapped, which only this port uses,
            // and the port is dropped before the window is.
            let port = unsafe { Port::new(window.ptr, rx, tx) }.expect("checked above");
            Ok((fifo, window, port, offer.mac_bytes()))
        });
    match taken {
        Ok((fifo, window, port, mac)) => Ok((
            Link {
                wire: Wire::Driver(Arc::new(fifo)),
                taker: Taker::Driver {
                    driver,
                    _window: window,
                },
                mac,
            },
            port,
        )),
        Err(why) => {
            let _ = driver.kill();
            let _ = driver.wait();
            Err(why)
        }
    }
}

/// A close, which may reset its connection there and then: stamped with
/// the time it is done at, not the last turn's (one clock read for it, and
/// none for the writes).
fn closes(said: &[u8]) -> bool {
    matches!(parse_header(said), Some((netstack::socks::OP_CLOSE, _)))
}

fn now() -> Instant {
    Instant::from_micros((udrivers::now_ns() / 1000) as i64)
}

/// What the threads share.
struct Shared {
    stack: Stack<Port>,
    /// The way to the card now, for the threads that are not the card's
    /// to give it a frame to send.
    wire: Wire,
    /// Whether the programs answer what arrives for them: one has sent
    /// something since the card's thread last waited for an answer to
    /// send its frames with (see [`HOLD`]).
    answering: bool,
    /// Whether the card's IPv6 addresses changed and the kernel has not
    /// been told: it is, with the first turn it has sockets here.
    six_owed: bool,
    /// The same of its other addresses and its routes.
    more_owed: bool,
}

/// What every thread has: the stack, and the kernel once it has sockets
/// here.
struct Host {
    /// Its place among the hosts ([`hosts`]).
    slot: usize,
    index: usize,
    /// Whether the card is one the kernel drives and lends (`card=kernel`).
    kernels: bool,
    /// The kind of card this process drives itself, when it is not a
    /// virtio one (`card=e1000e`, `card=pcnet`): its name in the kernel's
    /// list.
    wired: Option<&'static str>,
    mac: [u8; 6],
    /// What the machine's network settings said for this card when the
    /// stack started, as they said it ([`governed`]).
    governed: Option<String>,
    shared: Mutex<Shared>,
    /// The kernel's sockets, once it has them here.
    kernel: OnceLock<Arc<Kernel>>,
    /// Whether the card's address was set by somebody on the machine
    /// (`ip addr`, `ifconfig`), and not by the command line, the
    /// settings or a lease.
    by_hand: AtomicBool,
    /// The name servers of the lease and of the routers, as last heard:
    /// held while they are written down, and never with the stack's
    /// lock.
    named: Mutex<Named>,
    /// The driver the card has now and how many it has had, when the
    /// driver is a process of its own (zero when it is this one), for
    /// [`publish`].
    driver_pid: AtomicU32,
    driver_starts: AtomicU32,
    /// What the kernel was told the card has carried, and when. Taken
    /// with the stack's lock held or with none, never the other way.
    teller: Mutex<Teller>,
    /// The thread that keeps time, once it runs: woken to tell the
    /// kernel what a turn carried too soon after the last telling.
    clock: OnceLock<Thread>,
    /// When the thread that keeps time wakes next, in microseconds: a
    /// turn that leaves a connection something to do sooner wakes it.
    clock_at: AtomicU64,
    /// The card is gone (a TUN or TAP interface taken away): its threads
    /// end and its place is the next card's.
    gone: AtomicBool,
}

/// Every card's host, in the order the stacks were made: the first is
/// the card the command line names. Set once, before any thread but the
/// first runs.
///
/// A card that comes later (a TUN or TAP interface a program made, which
/// the kernel says with `CARDS`) is added at the end, or in the place of
/// one that is gone: the list is made again each time, and the old one
/// is left where it was for whoever still reads it (a few hundred bytes a
/// card, which a machine makes only so many of).
static HOSTS: std::sync::RwLock<&'static [Arc<Host>]> = std::sync::RwLock::new(&[]);
fn hosts() -> &'static [Arc<Host>] {
    *HOSTS.read().unwrap_or_else(|e| e.into_inner())
}
fn set_hosts(all: Vec<Arc<Host>>) {
    *HOSTS.write().unwrap_or_else(|e| e.into_inner()) = Vec::leak(all);
}

impl Host {
    /// Whether this host's card is the one the kernel was given its
    /// sockets with: the stack's address, as far as it knows.
    fn shown(&self) -> bool {
        self.slot == 0
    }

    /// The number the kernel knows this host's card by.
    fn card(&self) -> u64 {
        cards::number_of(self.slot)
    }

    /// Tell the kernel this host's card as it is now: its address and
    /// its gateway, or that it has none.
    fn say_card(&self) {
        let Some(kernel) = self.kernel.get() else {
            return;
        };
        let (address, gateway) = {
            let shared = locked(&self.shared);
            (shared.stack.address(), shared.stack.gateway())
        };
        let said = cards::card_message(self.card(), self.mac, address, gateway);
        // A kernel that is gone took the machine with it.
        let _ = kernel.channel.write(&said, &[]);
    }
}

/// A lock, whatever became of the thread that had it last: the process
/// ends on a panic, so nobody is left to see a poisoned one.
fn locked<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(|e| e.into_inner())
}

/// The link to the kernel: the channel the sockets' messages travel on.
struct Kernel {
    channel: Channel,
    /// Held to send what arrived, and taken before the stack's lock is
    /// let go: the datagrams reach the kernel in the order they left the
    /// stack, and no thread waits for the stack while another is in the
    /// middle of telling the kernel.
    sending: Mutex<()>,
}

/// Carry the frames through the stack and tell the kernel what arrived
/// for its sockets: whether there were bytes for a program in it. Takes
/// the lock, which it lets go before the kernel is told: that write wakes
/// whoever reads the socket, who runs at once and has something to send
/// before this thread is back.
fn turn<'a>(host: &'a Arc<Host>, mut shared: MutexGuard<'a, Shared>, data: &mut Vec<u8>) -> bool {
    let at = now();
    shared.stack.poll(at);
    // A timer of the own TCP set or moved by this turn (a FIN sent, an
    // RTO armed): the clock asleep for longer is woken to see it.
    if let Some(due) = shared.stack.own_due() {
        if (due.total_micros() as u64) < host.clock_at.load(Ordering::Acquire) {
            host.clock_at.store(0, Ordering::Release);
            if let Some(clock) = host.clock.get() {
                clock.unpark();
            }
        }
    }
    if let Some(lease) = shared.stack.lease_news() {
        // Not under the lock: the kernel may have to be told.
        drop(shared);
        settle(host, lease);
        shared = locked(&host.shared);
    }
    if shared.stack.six_news() {
        shared.six_owed = true;
        let sixes = shared.stack.sixes();
        drop(shared);
        say_sixes(host, &sixes);
        shared = locked(&host.shared);
    }
    if shared.stack.names6_news() {
        let routers = shared.stack.names6();
        // Not under the lock: a file is written.
        drop(shared);
        name_servers(host, |named| named.routers = routers);
        shared = locked(&host.shared);
    }
    // Without the kernel there are no sockets for anything to arrive on.
    let Some(kernel) = host.kernel.get() else {
        return false;
    };
    if core::mem::take(&mut shared.six_owed) {
        // A message of its own, as rare as an address changes. A kernel
        // that is gone took the machine with it.
        let mut said = shared.stack.sixes().message(shared.stack.wished());
        cards::of_card(&mut said, host.card());
        let _ = kernel.channel.write(&said, &[]);
    }
    shared.more_owed |= shared.stack.more_news();
    if core::mem::take(&mut shared.more_owed) {
        let mut said = shared.stack.more_message();
        cards::of_card(&mut said, host.card());
        let _ = kernel.channel.write(&said, &[]);
    }
    if shared.stack.neigh_news() {
        // As rare as a neighbour is met, or heard from after a while.
        let mut said = shared.stack.neigh_message();
        cards::of_card(&mut said, host.card());
        let _ = kernel.channel.write(&said, &[]);
    }
    tell_counts(host, &shared.stack.device().counts(), at);
    let mut bytes = false;
    loop {
        let arrived = shared.stack.arrived(data);
        bytes |= shared.stack.brought_bytes();
        if arrived == Arrived::Nothing {
            return bytes;
        }
        // The frames a card heard are said as that card's: whoever
        // listens on one interface hears only what arrived on it.
        if parse_header(data).is_some_and(|(op, _)| op == OP_FRAMES) {
            cards::of_card(data, host.card());
        }
        let sending = locked(&kernel.sending);
        if arrived == Arrived::All {
            drop(shared);
            // A kernel that is gone took the machine with it.
            let _ = kernel.channel.write(data, &[]);
            return bytes;
        }
        // More than a message holds, which a card's turn rarely brings:
        // this one goes under the lock, and the next is asked for.
        let _ = kernel.channel.write(data, &[]);
        drop(sending);
    }
}

/// Tell the kernel that the card has carried `counts`, at `at`, when it
/// has not been told and was last told long enough ago
/// (`netstack::counts`). A message of its own, a few times a second at
/// most: it wakes the kernel's task and no program.
fn tell_counts(host: &Host, counts: &Counts, at: Instant) {
    let Some(kernel) = host.kernel.get() else {
        return;
    };
    let told = {
        let mut teller = locked(&host.teller);
        teller.tell(counts, at).ok_or_else(|| teller.owes(counts))
    };
    match told {
        // A kernel that is gone took the machine with it.
        Ok(mut message) => {
            cards::of_card(&mut message, host.card());
            let _ = kernel.channel.write(&message, &[]);
        }
        // Too soon: the thread that keeps time may be asleep for longer
        // than this can wait, and does not know.
        Err(true) => {
            if let Some(clock) = host.clock.get() {
                clock.unpark();
            }
        }
        Err(false) => {}
    }
}

/// How long until the kernel is to be told what the card has carried,
/// when it has a kernel to tell and something to tell it.
fn counts_due_in(host: &Host, counts: &Counts) -> Option<Duration> {
    host.kernel.get()?;
    let due = locked(&host.teller).due_in(counts, now())?;
    Some(Duration::from_micros(due.total_micros()))
}

/// Tell the card, from a thread that is not the card's, what this turn
/// of the stack made: the frames to send, mostly. The card's thread sends
/// its own with its next turn.
fn tell_driver(host: &Arc<Host>, msgs: &mut [Msg; TURN], data: &mut Vec<u8>) {
    let wire = locked(&host.shared).wire.clone();
    let fifo = match wire {
        Wire::Driver(fifo) => fifo,
        Wire::Own(own) => return own.give(host, msgs, false),
        Wire::Kernel(card) => {
            while card.give(host, msgs, false) {
                turn(host, locked(&host.shared), data);
            }
            return;
        }
    };
    let n = locked(&host.shared).stack.device().outgoing(msgs);
    if n == 0 {
        return;
    }
    let went = match fifo.write(&msgs[..n]) {
        Ok(went) => went,
        // No room: the driver has a FIFO full of turns to read.
        Err(Status::SHOULD_WAIT) => 0,
        // The driver is gone, and the card's thread is finding out. The
        // next driver starts with a port that owes nothing.
        Err(_) => return,
    };
    if went < n {
        // What did not fit goes with the next turn, the card's or this
        // thread's: the driver answers what it has, and that wakes the
        // card's thread.
        locked(&host.shared).stack.device().put_back(&msgs[went..n]);
    }
}

/// How long the card's thread keeps the frames of a turn that brought a
/// program bytes, for the program's answer to go to the driver with them,
/// when the driver is a process of its own: in nanoseconds.
///
/// What such a turn has to send is an acknowledgement, and the program is
/// awake with the bytes before this thread is back. Sent now, the
/// acknowledgement wakes the driver for itself, and the answer wakes it
/// again; kept, the two are one wake and the driver puts them on the wire
/// together. The price when no answer comes is an acknowledgement late,
/// by this much or until the driver has more to say, once: after that the
/// programs are taken not to be answering ([`Shared::answering`]) until
/// one sends again, so what a program only reads is acknowledged as it
/// arrives.
const HOLD: u64 = 2_000_000;

/// Take what the card did (`msgs`) and carry the frames through the
/// stack, telling the kernel what arrived for its sockets: whether what
/// that left to send is to be kept a moment ([`HOLD`]).
fn carried(host: &Arc<Host>, msgs: &[Msg], data: &mut Vec<u8>) -> bool {
    let guard = locked(&host.shared);
    for m in msgs {
        if !guard.stack.device().take(m) {
            println!("{NAME}: a message from the card that means nothing: {m:?}");
        }
    }
    // Every frame that has room for its answer, in one go.
    if !turn(host, guard, data) {
        return false;
    }
    let mut shared = locked(&host.shared);
    // The own TCP keeps the acknowledgement itself (delayed, to go with
    // the answer, as Linux's ping-pong mode does): the turn holds as if
    // it had one, or the next answer's turn waits on the card without a
    // limit, which under QEMU left one echo in two 250 us late.
    let kept = shared.stack.device().has_frames() || netstack::socks::own::on();
    let hold = shared.answering && kept;
    // Until a program sends again.
    shared.answering &= !hold;
    hold
}

/// Carry the frames of a card a driver serves through the stack until the
/// driver is gone. Why it stopped.
///
/// One system call a turn (`eclipse_fifo_reply_wait`): what the last turn
/// left to say -- the receive slots that were read, the frames to send --
/// goes out, and the call comes back with what the card did meanwhile.
/// One more when something arrived for a socket, to tell the kernel, and
/// then one to wait for the answer ([`HOLD`]).
///
/// The driver is told only of what is worth waking it for
/// ([`Port::due`]): a receive slot to give back waits for a frame to go
/// with.
fn serve(host: &Arc<Host>, fifo: &Fifo<Msg>) -> Status {
    let mut msgs = [Msg::default(); TURN];
    let mut data = Vec::with_capacity(MESSAGE_MAX);
    loop {
        let replies = {
            let shared = locked(&host.shared);
            let port = shared.stack.device();
            if port.due() {
                port.outgoing(&mut msgs)
            } else {
                0
            }
        };
        let got = match fifo.reply_wait(&mut msgs, replies) {
            Ok(got) => got,
            Err(e) => return e,
        };
        if carried(host, &msgs[..got], &mut data) {
            // Time up, or the driver has more to say: either way what is
            // left to send goes with the next turn's call.
            if let Err(e) = fifo.wait_readable_for(HOLD) {
                return e;
            }
        }
    }
}

/// How long between two looks at a card that has no interrupt.
const LOOK: Duration = Duration::from_micros(200);

/// Carry the frames of this process's own card through the stack, for as
/// long as the card works. Why it stopped.
///
/// Asleep on the card's interrupt between bursts. A burst is taken out of
/// the rings a turn at a time until they are empty; after each turn the
/// card gets back the receive slots that were read and the frames to
/// send, when they are worth the trip ([`Port::due`]), so it is never
/// left without slots in the middle of a burst. One system call to wait,
/// and one more when something arrived for a socket, to tell the kernel.
///
/// Nothing is kept for a program's answer, as it is for a driver that is
/// another process ([`HOLD`]): what a turn leaves to send wakes nobody
/// here, and waiting for the answer would be waiting blind, since the
/// card's interrupt stays masked from one wait for it to the next. Timed
/// on riscv64 (QEMU counting instructions, one CPU), a thousand echoes of
/// 56 bytes with a host: 4.0 ms each when the frames were kept, 0.55 to
/// 0.7 ms sent at once, and 1.0 ms with the driver in its own process.
fn serve_card(host: &Arc<Host>, own: &Own, card: &mut net::Card) -> String {
    let mut got = [Msg::default(); net::SLOTS];
    let mut msgs = [Msg::default(); TURN];
    let mut data = Vec::with_capacity(MESSAGE_MAX);
    loop {
        let Rings::Virtio { device, .. } = &own.rings else {
            unreachable!("a virtio card's taker with its own rings");
        };
        if let Some(interrupt) = own.interrupt {
            if let Err(e) = claim::interrupt_wait(interrupt) {
                return format!("interrupt_wait: {e}");
            }
            device.ack();
        }
        let mut any = false;
        loop {
            let n = match card.collect(&mut got) {
                Ok(0) => break,
                Ok(n) => n,
                Err(why) => return why,
            };
            any = true;
            carried(host, &got[..n], &mut data);
            own.give(host, &mut msgs, true);
        }
        if own.interrupt.is_none() && !any {
            device.ack();
            std::thread::sleep(LOOK);
        }
    }
}

/// [`serve_card`] for an e1000e: the same turns, asleep on the card's
/// interrupt between bursts. Before it sleeps the card is told what to wake
/// it for ([`e1000e::Taker::arm`]): a frame in, and the end of a send
/// while frames are still on the card, which it then looks at once a
/// second at least. What the card raised is read (and so cleared) when it
/// wakes, before anything is taken: whatever the card does after that
/// raises the interrupt again.
///
/// A card that keeps frames for good with its link up has hung
/// ([`e1000e::Taker::tx_hung`]), and nothing would bring their slots back:
/// the stack stops, and whoever started it starts it again, with the card
/// reset.
fn serve_e1000e(host: &Arc<Host>, own: &Own, card: &mut e1000e::Taker) -> String {
    let regs = card.regs();
    let mut got = [Msg::default(); net::SLOTS];
    let mut msgs = [Msg::default(); TURN];
    let mut data = Vec::with_capacity(MESSAGE_MAX);
    loop {
        if let Some(interrupt) = own.interrupt {
            let sending = card.arm();
            let timeout = sending.then_some(e1000e::TX_LOOK_NS);
            match e1000e::wait(interrupt, regs, timeout) {
                Ok(causes) => card.saw(causes),
                Err(e) => return format!("interrupt_wait: {e}"),
            }
        }
        let mut any = false;
        loop {
            let n = card.collect(&mut got);
            if n == 0 {
                break;
            }
            any = true;
            carried(host, &got[..n], &mut data);
            own.give(host, &mut msgs, true);
        }
        if card.tx_hung(udrivers::now_ns()) {
            return format!(
                "the card has sent nothing for {} s with frames to send and its link up: a transmit hang",
                e1000e::TX_HANG_NS / 1_000_000_000
            );
        }
        if own.interrupt.is_none() && !any {
            std::thread::sleep(LOOK);
        }
    }
}

/// [`serve_e1000e`] for a PCnet: the same turns, asleep on the card's
/// interrupt between bursts, told before it sleeps what to wake for
/// ([`pcnet::Taker::arm`]).
fn serve_pcnet(host: &Arc<Host>, own: &Own, card: &mut pcnet::Taker) -> String {
    let regs = card.regs().clone();
    let mut got = [Msg::default(); net::SLOTS];
    let mut msgs = [Msg::default(); TURN];
    let mut data = Vec::with_capacity(MESSAGE_MAX);
    loop {
        if let Some(interrupt) = own.interrupt {
            card.arm();
            match pcnet::wait(interrupt, &regs) {
                Ok(causes) => card.saw(causes),
                Err(e) => return format!("interrupt_wait: {e}"),
            }
        }
        let mut any = false;
        loop {
            let n = card.collect(&mut got);
            if n == 0 {
                break;
            }
            any = true;
            carried(host, &got[..n], &mut data);
            own.give(host, &mut msgs, true);
        }
        if own.interrupt.is_none() && !any {
            std::thread::sleep(LOOK);
        }
    }
}

/// [`serve_e1000e`] for a GENET: the same turns, asleep on the card's
/// interrupt between bursts, or for a second at a time while the link is
/// down, to look at the PHY ([`genet::wait`]).
fn serve_genet(host: &Arc<Host>, own: &Own, card: &mut genet::Taker) -> String {
    let mut got = [Msg::default(); net::SLOTS];
    let mut msgs = [Msg::default(); TURN];
    let mut data = Vec::with_capacity(MESSAGE_MAX);
    loop {
        if let Some(interrupt) = own.interrupt {
            match genet::wait(interrupt, card) {
                Ok(0) => {
                    card.refresh_link();
                }
                Ok(causes) => card.saw(causes),
                Err(e) => return format!("interrupt_wait: {e}"),
            }
        }
        let mut any = false;
        loop {
            let n = card.collect(&mut got);
            if n == 0 {
                break;
            }
            any = true;
            carried(host, &got[..n], &mut data);
            own.give(host, &mut msgs, true);
        }
        if own.interrupt.is_none() && !any {
            card.look_at_link();
            std::thread::sleep(LOOK);
        }
    }
}

/// [`serve_genet`] for a GEM, which on a Raspberry Pi 5 has no interrupt
/// the kernel can reach: looked at, then.
fn serve_macb(host: &Arc<Host>, own: &Own, card: &mut macb::Taker) -> String {
    let mut got = [Msg::default(); net::SLOTS];
    let mut msgs = [Msg::default(); TURN];
    let mut data = Vec::with_capacity(MESSAGE_MAX);
    loop {
        if let Some(interrupt) = own.interrupt {
            match macb::wait(interrupt, card) {
                Ok(0) => {
                    card.refresh_link();
                }
                Ok(causes) => card.saw(causes),
                Err(e) => return format!("interrupt_wait: {e}"),
            }
        } else {
            let causes = card.regs().causes();
            card.saw(causes);
        }
        let mut any = false;
        loop {
            let n = card.collect(&mut got);
            if n == 0 {
                break;
            }
            any = true;
            carried(host, &got[..n], &mut data);
            own.give(host, &mut msgs, true);
        }
        if own.interrupt.is_none() && !any {
            card.look_at_link();
            std::thread::sleep(LOOK);
        }
    }
}

/// [`serve_macb`] for a D1's GMAC.
fn serve_sunxi_gmac(host: &Arc<Host>, own: &Own, card: &mut sunxi::Taker) -> String {
    let mut got = [Msg::default(); net::SLOTS];
    let mut msgs = [Msg::default(); TURN];
    let mut data = Vec::with_capacity(MESSAGE_MAX);
    loop {
        if let Some(interrupt) = own.interrupt {
            match sunxi::wait(interrupt, card) {
                Ok(0) => {
                    card.refresh_link();
                }
                Ok(causes) => card.saw(causes),
                Err(e) => return format!("interrupt_wait: {e}"),
            }
        } else {
            let causes = card.regs().causes();
            card.saw(causes);
        }
        let mut any = false;
        loop {
            let n = card.collect(&mut got);
            if n == 0 {
                break;
            }
            any = true;
            carried(host, &got[..n], &mut data);
            own.give(host, &mut msgs, true);
        }
        if own.interrupt.is_none() && !any {
            card.look_at_link();
            std::thread::sleep(LOOK);
        }
    }
}

/// Carry the frames of a card the kernel has lent through the stack, for
/// as long as the loan lasts. Why it ended.
///
/// Asleep in the kernel between turns (`eclipse_net_lent_turn`), which
/// comes back with the frames that arrived, each in a receive slot of this
/// process's window, and with the transmit slots of frames that had to
/// wait for room on the card. After a turn the kernel gets back the
/// receive slots that were read and the frames to send, when they are
/// worth the call ([`Port::due`]).
///
/// A turn that brought bytes to a program that is answering keeps what it
/// has to send ([`HOLD`]), as with a driver that is another process: the
/// acknowledgement goes with the answer, in the one call the thread that
/// carries the answer makes, and this thread goes back to sleep without a
/// call of its own. It sleeps no longer than [`HOLD`] then, and sends what
/// it kept when no answer came. Sent at once, the acknowledgement was a
/// call and a frame more for each echo whenever this thread got to it
/// before the answer did, which a boot either did every time or never: a
/// thousand echoes of 56 bytes with a host took 620 us each or 450 (QEMU
/// counting instructions, one CPU, e1000).
fn serve_lent(host: &Arc<Host>, card: &Borrowed) -> String {
    let mut got = [Msg::default(); TURN];
    let mut msgs = [Msg::default(); TURN];
    let mut data = Vec::with_capacity(MESSAGE_MAX);
    let mut hold = false;
    loop {
        let limit = if hold { (HOLD / 1000) as u32 } else { 0 };
        let n = match card.lent.turn_for(&mut got, 0, true, true, limit) {
            Ok(n) => n,
            Err(e) => return format!("net_lent_turn: {e}"),
        };
        // Time up with nothing arrived: what was kept goes now.
        hold = carried(host, &got[..n], &mut data) && n != 0;
        if hold {
            continue;
        }
        while card.give(host, &mut msgs, true) {
            turn(host, locked(&host.shared), &mut data);
        }
    }
}

/// The most messages of the kernel's done before the driver is told of
/// the frames they made: fewer than a socket holds on their way to the
/// card, so a program that sends in a burst loses none to that.
const BURST: usize = 16;

/// Do what the kernel asks for its sockets, until the kernel's end of the
/// channel is gone (which it never is: it outlives this process).
///
/// One system call for the first message (`eclipse_channel_reply_wait`,
/// with nothing to reply), one for each that is already waiting behind it
/// and one that finds no more, and then one to tell the driver of all the
/// frames they made.
fn serve_sockets(kernel: Arc<Kernel>) {
    let mut hosts = hosts();
    let shown = 0;
    let mut message = vec![0u8; MESSAGE_MAX];
    let mut msgs = [Msg::default(); TURN];
    let mut data = Vec::with_capacity(MESSAGE_MAX);
    let debug = std::env::var_os("NETSTACK_DEBUG").is_some();
    loop {
        let mut len = match kernel.channel.wait_read(&mut message) {
            Ok(len) => len,
            Err(e) => {
                println!("{NAME}: the kernel's channel is gone ({e}): no more sockets");
                return;
            }
        };
        // A bit for each host: its stack has something to send, and a
        // program had something to say there.
        let (mut sends, mut answers) = (0u32, 0u32);
        for done in 1.. {
            let said = &message[..len];
            // The kernel's watch asking whether this thread still reads:
            // the same back at once, from the thread it asks of.
            let header = parse_header(said);
            if let Some((card, what)) = netstack::socks::card_said(said) {
                // The card's queueing discipline, or what a route of its
                // says of the way, for its stack.
                if let Some(slot) = hosts.iter().position(|h| h.card() == card) {
                    locked(&hosts[slot].shared).stack.card_said(what);
                    // What waits may go, or the probe timer is armed.
                    sends |= 1 << slot;
                }
                if done == BURST {
                    break;
                }
                match kernel.channel.try_read(&mut message) {
                    Ok(Some(next)) => {
                        len = next;
                        continue;
                    }
                    _ => break,
                }
            }
            if matches!(header, Some((OP_PING | OP_CARDS | OP_KNOBS, _))) {
                if matches!(header, Some((OP_PING, _))) {
                    // A fence (a number) comes back after what a turn
                    // under way says: a card's turn says it holding its
                    // host and then the channel's turn to send.
                    if !matches!(header, Some((_, 0))) {
                        for host in hosts {
                            drop(locked(&host.shared));
                        }
                        let _sending = locked(&kernel.sending);
                        let _ = kernel.channel.write(said, &[]);
                    } else {
                        let _ = kernel.channel.write(said, &[]);
                    }
                } else if matches!(header, Some((OP_KNOBS, _))) {
                    // The TCP's knobs of `/proc/sys/net`, one changed.
                    netstack::socks::own::set_knobs(&said[16.min(said.len())..]);
                } else {
                    // A card a program made is up: borrowed, and a stack
                    // of its own from now on.
                    adopt_cards(&kernel);
                    hosts = self::hosts();
                }
                if done == BURST {
                    break;
                }
                match kernel.channel.try_read(&mut message) {
                    Ok(Some(next)) => {
                        len = next;
                        continue;
                    }
                    _ => break,
                }
            }
            let wished = more::wished(said).map(|wish| wish.and_then(grant));
            let wished = wished.or_else(|| neigh::wished(said).map(|wish| wish.and_then(befriend)));
            let asked = match (
                wished.or_else(|| cards::asked(said).map(|ask| ask.and_then(configure))),
                hosts,
            ) {
                // For a card's addresses and routes, not for a socket:
                // the card's turn says what came of it.
                (Some(done), _) => done,
                (None, [host]) => {
                    let mut held = locked(&host.shared);
                    if closes(said) {
                        held.stack.clock(now());
                    }
                    held.stack.request(said).map(u32::from)
                }
                // Each card's stack, all held while the message finds
                // the ones it is for.
                (None, hosts) => {
                    let mut held: Vec<_> = hosts.iter().map(|host| locked(&host.shared)).collect();
                    let mut stacks: Vec<_> = held.iter_mut().map(|held| &mut held.stack).collect();
                    if closes(said) {
                        let at = now();
                        stacks.iter_mut().for_each(|stack| stack.clock(at));
                    }
                    cards::request(&mut stacks, shown, said)
                }
            };
            match asked {
                Ok(send) => {
                    sends |= send;
                    // A program with something to say, which is what the
                    // card's thread waits for ([`HOLD`]).
                    if matches!(parse_header(said), Some((OP_WRITE | OP_SEND, _))) {
                        answers |= send;
                    }
                }
                // A datagram that cannot go is dropped, as on any network;
                // anything else the kernel does not send.
                Err(why) if debug => {
                    println!("{NAME}: refused ({why:?}) a message of {len} bytes")
                }
                Err(_) => {}
            }
            if done == BURST {
                break;
            }
            match kernel.channel.try_read(&mut message) {
                Ok(Some(next)) => len = next,
                // Nothing more, or no kernel: the wait above says which.
                _ => break,
            }
        }
        for (slot, host) in hosts.iter().enumerate() {
            if sends & 1 << slot == 0 {
                continue;
            }
            let mut guard = locked(&host.shared);
            guard.answering |= answers & 1 << slot != 0;
            turn(host, guard, &mut data);
            tell_driver(host, &mut msgs, &mut data);
        }
    }
}

/// The kernel's word that a card was made (a TUN or TAP interface that
/// came up) and is there to be borrowed.
const OP_CARDS: u32 = 42;
/// `linux-object/src/net/user_stack.rs` `OP_KNOBS`.
const OP_KNOBS: u32 = 43;

/// Borrow the cards the kernel has to lend that this process does not
/// have yet, each a stack of its own in the place of a card that is gone
/// or after the last: the TUN and TAP interfaces programs make, which ask
/// nobody for an address (`ip addr` gives them theirs), and a card of the
/// kernel's that was lent to nobody.
fn adopt_cards(kernel: &Arc<Kernel>) {
    let old = hosts();
    let mut free: Vec<usize> = old
        .iter()
        .filter(|host| host.gone.load(Ordering::Acquire))
        .map(|host| host.slot)
        .collect();
    free.extend(old.len()..cards::MAX);
    if free.is_empty() {
        return;
    }
    let lent = borrow_all(0, free.len());
    if lent.is_empty() {
        println!("{NAME}: the kernel said of a card, and none was there to borrow");
        return;
    }
    let mut all = old.to_vec();
    let mut new = Vec::new();
    for ((link, port), slot) in lent.into_iter().zip(free) {
        let made = matches!(&link.wire, Wire::Kernel(b) if b.lent.made);
        let how = if made {
            Addressing::Unset
        } else {
            Addressing::Leased
        };
        let (host, _) = raise(slot, slot, (true, None, false), &link, port, how);
        let _ = host.kernel.set(kernel.clone());
        // The loan lasts as long as the process: the port in the stack
        // is over its window.
        let link = Box::leak(Box::new(link));
        if slot < all.len() {
            all[slot] = host.clone();
        } else {
            all.push(host.clone());
        }
        new.push((host, made, &*link));
    }
    set_hosts(all);
    for (host, made, link) in new {
        publish(&host);
        host.say_card();
        println!(
            "{NAME}: the kernel's card {} ({}) is here{}",
            host.index,
            EthernetAddress(host.mac),
            if made { ", made by a program" } else { "" }
        );
        let clock = host.clone();
        std::thread::spawn(move || keep_time(clock));
        let Wire::Kernel(card) = link.wire.clone() else {
            unreachable!("a borrowed card's wire is the loan");
        };
        std::thread::spawn(move || {
            let why = serve_lent(&host, &card);
            if !made {
                die(format_args!(
                    "the kernel's card {} is gone ({why})",
                    host.index
                ));
            }
            println!("{NAME}: card {} is gone ({why})", host.index);
            host.gone.store(true, Ordering::Release);
            if let Some(clock) = host.clock.get() {
                clock.unpark();
            }
        });
    }
}

/// The longest the clock's thread sleeps: what was not pending when it
/// went to sleep is at most this late.
const TICK_MAX: Duration = Duration::from_secs(1);
/// The shortest: a stack that always has something due does not spin.
const TICK_MIN: Duration = Duration::from_millis(1);

/// When it is due, do what the stack has pending that no frame and no
/// message will make it do, and tell the kernel what the card has carried
/// since it was last told: the turn that carried it may have been the
/// last for a while. It sleeps until then, or until a turn that carried
/// something wakes it to count the time again ([`tell_counts`]).
fn keep_time(host: Arc<Host>) {
    let _ = host.clock.set(std::thread::current());
    let mut msgs = [Msg::default(); TURN];
    let mut data = Vec::with_capacity(MESSAGE_MAX);
    loop {
        if host.gone.load(Ordering::Acquire) {
            return;
        }
        let (idle, counts) = {
            let shared = locked(&host.shared);
            (shared.stack.idle_for(now()), shared.stack.device().counts())
        };
        let nap = idle.map_or(TICK_MAX, |d| Duration::from_micros(d.total_micros()));
        let nap = counts_due_in(&host, &counts).map_or(nap, |due| nap.min(due));
        let nap = nap.clamp(TICK_MIN, TICK_MAX);
        let wakes = now().total_micros() as u64 + nap.as_micros() as u64;
        host.clock_at.store(wakes, Ordering::Release);
        std::thread::park_timeout(nap);
        {
            let guard = locked(&host.shared);
            tell_counts(&host, &guard.stack.device().counts(), now());
            // Another thread's turn may have done it meanwhile, or put it
            // off: an acknowledgement that arrived, say.
            if guard.stack.idle_for(now()) != Some(smoltcp::time::Duration::ZERO) {
                continue;
            }
            turn(&host, guard, &mut data);
        }
        tell_driver(&host, &mut msgs, &mut data);
    }
}

/// Become the stack the kernel's served sockets use: the channel it will
/// speak on, or why there is none.
fn register(host: &Host) -> Result<Arc<Kernel>, String> {
    let (max_datagram, address, gateway) = {
        let shared = locked(&host.shared);
        let stack = &shared.stack;
        (stack.max_datagram(), stack.address(), stack.gateway())
    };
    // The MAC as a number, first byte highest: how it fits one argument.
    let mac = host
        .mac
        .iter()
        .fold(0u64, |n, &byte| n << 8 | u64::from(byte));
    let (ours, theirs) = Channel::create().map_err(|e| format!("channel_create: {e}"))?;
    let theirs = theirs.into_handle();
    // SAFETY: no pointers. The handle is the kernel's when the call works.
    let served = unsafe {
        zx::call(
            nr::ECLIPSE_NETSTACK_SERVE,
            [
                theirs as usize,
                max_datagram,
                address.map_or(0, |a| u32::from_be_bytes(a.address().0)) as usize,
                address.map_or(0, |a| a.prefix_len()) as usize,
                gateway.map_or(0, |g| u32::from_be_bytes(g.0)) as usize,
                mac as usize,
            ],
        )
    };
    match served {
        Ok(_) => Ok(Arc::new(Kernel {
            channel: ours,
            sending: Mutex::new(()),
        })),
        Err(e) => {
            zx::close(theirs);
            Err(match e {
                Status::ALREADY_BOUND => "another process serves the kernel's sockets".into(),
                e => format!("eclipse_netstack_serve: {e}"),
            })
        }
    }
}

/// Give the kernel its sockets on the stacks of this process, with the
/// first card and whatever address it has now, and tell it the others:
/// once, at the start. What changes of any card after that is said as it
/// does ([`Host::say_card`]).
fn serve_kernel() {
    let hosts = hosts();
    match register(&hosts[0]) {
        Ok(kernel) => {
            for host in hosts {
                let _ = host.kernel.set(kernel.clone());
            }
            for other in &hosts[1..] {
                other.say_card();
            }
            std::thread::spawn(move || serve_sockets(kernel));
        }
        Err(why) => println!("{NAME}: no sockets, only the address: {why}"),
    }
}

/// Do what the kernel asks of a card (`ADDRESS`, `GATEWAY`), and say the
/// card back as that left it.
fn configure((card, ask): (u64, cards::Ask)) -> Result<u32, netstack::socks::Refused> {
    use netstack::socks::Refused;
    let host = hosts()
        .iter()
        .find(|host| host.card() == card)
        .ok_or(Refused::NoSocket)?;
    let index = host.index;
    match ask {
        cards::Ask::Address(address) => {
            // The address of a card that asks a server for its own is
            // taken away by asking again: only one set by hand ends the
            // asking, and only that one leaves the card with none.
            let again = {
                let mut shared = locked(&host.shared);
                let again = address.is_none() && shared.stack.leases();
                if again {
                    shared.stack.ask_again();
                } else {
                    shared.stack.write_address(address);
                }
                again
            };
            host.by_hand.store(!again, Ordering::Relaxed);
            match address {
                Some(address) => {
                    println!("{NAME}: card {index} is {address}, as it was asked to be")
                }
                None if again => {
                    println!("{NAME}: card {index} gave its address up, and asks for one again")
                }
                None => println!("{NAME}: card {index} has no address, as it was asked"),
            }
            // What a lease named goes with the lease.
            name_servers(host, |named| named.lease.clear());
        }
        cards::Ask::Gateway(gateway) => {
            if !locked(&host.shared).stack.write_gateway(gateway) {
                // Said back as it is, so that the kernel shows that.
                host.say_card();
                return Err(Refused::Unreachable);
            }
            println!(
                "{NAME}: card {index} has {} now, as it was asked",
                gateway.map_or("no gateway".into(), |g| format!("gateway {g}"))
            );
        }
    }
    host.say_card();
    publish(host);
    Ok(1 << host.slot)
}

/// Do what the kernel wishes of a card (`ALSO`, `ROUTE`): one address
/// more or less, one route more or less. The card is said back as that
/// left it, done or not, so that the kernel shows what there is.
fn grant((card, wish, which): (u64, more::Wish, u32)) -> Result<u32, netstack::socks::Refused> {
    use netstack::socks::Refused;
    let host = hosts()
        .iter()
        .find(|host| host.card() == card)
        .ok_or(Refused::NoSocket)?;
    let index = host.index;
    let (done, first) = {
        let mut shared = locked(&host.shared);
        let (was, leased) = (shared.stack.address(), shared.stack.leases());
        let done = shared.stack.grant(wish);
        // What is said of the card from now on is from after this wish.
        shared.stack.wish_done(which);
        // Refused or not, the kernel is told how the card is: it shows
        // what it asked for until it hears.
        shared.six_owed = true;
        shared.more_owed = true;
        // The first address changed hands when it is another and no
        // server is asked for one, or when one no longer is.
        let now = shared.stack.address();
        let by_hand = !shared.stack.leases() && (was != now || leased);
        (done, by_hand.then_some(now))
    };
    if let Some(now) = first {
        host.by_hand.store(true, Ordering::Relaxed);
        match now {
            Some(now) => println!("{NAME}: card {index} is {now}, as it was asked to be"),
            None => println!("{NAME}: card {index} has no address, as it was asked"),
        }
        // What a lease named goes with the lease.
        name_servers(host, |named| named.lease.clear());
    }
    if done.is_ok() {
        let (what, have) = match wish {
            more::Wish::Also(address, have) => (format!("address {address}"), have),
            more::Wish::Route(to, Some(router), have) => {
                (format!("a route to {to} through {router}"), have)
            }
            more::Wish::Route(to, None, have) => (format!("a route to {to}"), have),
        };
        let has = if have { "has" } else { "no longer has" };
        println!("{NAME}: card {index} {has} {what}, as it was asked");
    }
    host.say_card();
    publish(host);
    done.map(|()| 1 << host.slot)
}

/// Do what the kernel wishes of a card's neighbours (`NEIGHBOUR`): one
/// written by hand, or one forgotten. The card's next turn says its
/// neighbours as that left them.
fn befriend((card, wish): (u64, neigh::Wish)) -> Result<u32, netstack::socks::Refused> {
    use netstack::socks::Refused;
    let host = hosts()
        .iter()
        .find(|host| host.card() == card)
        .ok_or(Refused::NoSocket)?;
    let index = host.index;
    locked(&host.shared).stack.neighbour(wish)?;
    match wish {
        (address, Some(at)) => {
            println!("{NAME}: card {index} has {address} at {at}, as it was asked")
        }
        (address, None) => {
            println!("{NAME}: card {index} forgot where {address} is, as it was asked")
        }
    }
    Ok(1 << host.slot)
}

/// `, with sockets` once the kernel has them here.
fn with_sockets(host: &Host) -> &'static str {
    if host.kernel.get().is_some() {
        ", with sockets"
    } else {
        ""
    }
}

/// `, gateway ADDR` when there is one.
fn through(gateway: Option<Ipv4Address>) -> String {
    gateway
        .map(|gateway| format!(", gateway {gateway}"))
        .unwrap_or_default()
}

/// The lease changed: the stack has made the interface what it says, and
/// the rest is told here.
fn settle(host: &Arc<Host>, lease: Option<Lease>) {
    let index = host.index;
    host.say_card();
    match lease {
        Some(lease) => {
            println!(
                "{NAME}: card {index} is {} by its lease{}{}",
                lease.address,
                through(lease.gateway),
                with_sockets(host)
            );
            name_servers(host, |named| named.lease = lease.dns);
        }
        None => println!("{NAME}: card {index} lost its lease: no address until it has another"),
    }
    publish(host);
}

/// Say what the card has of IPv6 now, which is what its router made of
/// it.
fn say_sixes(host: &Host, sixes: &Sixes) {
    let index = host.index;
    let addresses: Vec<String> = sixes.addresses.iter().map(|a| a.to_string()).collect();
    let router = sixes
        .router
        .map(|router| format!(", router {router}"))
        .unwrap_or_default();
    match addresses.as_slice() {
        [] => println!("{NAME}: card {index} has no IPv6 address"),
        addresses => println!(
            "{NAME}: card {index} is {}{router}",
            addresses.join(" and ")
        ),
    }
    publish(host);
}

/// Write the name servers there are where every program's resolver
/// looks, once `heard` has said what changed of them: the lease's, as
/// the script of a `udhcpc` does for a card of the kernel's, and after
/// them the ones the link's routers name. While the card is the
/// machine's: the kernel has been told it by the time there is a lease,
/// and shows it at once if it is. What a router named before that is
/// kept, and written with the lease's.
fn name_servers(host: &Host, heard: impl FnOnce(&mut Named)) {
    heard(&mut locked(&host.named));
    // One writer at a time: the file is every card's.
    static WRITING: Mutex<()> = Mutex::new(());
    let _writing = locked(&WRITING);
    let name = |host: &Host| resolv::card_name(Path::new(resolv::SYS_NET), host.mac);
    // The card the kernel has its sockets with says whether the
    // machine's interfaces are this stack's.
    let first = hosts().iter().find(|host| host.shown());
    let Some(card) = first.map_or_else(|| name(host), |first| name(first)) else {
        return;
    };
    // That card's servers first, then each other card's. One the kernel
    // does not list yet has no name to write an address of its link by.
    let mut servers: Vec<String> = Vec::new();
    let others = hosts().iter().filter(|host| !host.shown());
    for (host, card) in first
        .map(|first| (first, Some(card)))
        .into_iter()
        .chain(others.map(|other| (other, name(other))))
    {
        let mut named = locked(&host.named).clone();
        if card.is_none() {
            named.routers.clear();
        }
        for server in named.written(card.as_deref().unwrap_or_default()) {
            if !servers.contains(&server) {
                servers.push(server);
            }
        }
    }
    let conf = resolv::RESOLV_CONF;
    let named = locked(&host.named);
    let whose = match (named.lease.is_empty(), named.routers.is_empty()) {
        (false, true) => "the lease",
        (true, _) => "the router",
        (false, false) => "the lease and the router",
    };
    let said = || servers.join(", ");
    match resolv::apply_lines(&servers, Path::new(conf), Path::new(resolv::FIXED)) {
        Ok(Applied::Written) => println!("{NAME}: {conf} names {}, by {whose}", said()),
        Ok(Applied::Fixed) => println!(
            "{NAME}: {whose} names {}, and {conf} keeps the servers fixed by hand",
            said()
        ),
        Ok(Applied::Unchanged | Applied::Nothing) => {}
        Err(e) => eprintln!("{NAME}: {conf}: {e}"),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    // The card and its address, then at most one word on whose the card
    // is: a driver of its own is a virtio card's, and the kernel's card
    // has the kernel for its driver.
    let (words, apart, kernels, wired) = match &args[1..] {
        [words @ .., last] if last == APART => (words, true, false, None),
        [words @ .., last] if last == KERNELS => (words, false, true, None),
        [words @ .., last] if last == E1000E => (words, false, false, Some("e1000e")),
        [words @ .., last] if last == PCNET => (words, false, false, Some("pcnet")),
        [words @ .., last] if last == GENET => (words, false, false, Some("genet")),
        [words @ .., last] if last == MACB => (words, false, false, Some("macb")),
        [words @ .., last] if last == SUNXI_GMAC => (words, false, false, Some("sunxi-gmac")),
        words => (words, false, false, None),
    };
    let parsed = match words {
        [index, how] => index.parse::<usize>().ok().zip(Addressing::parse(how)),
        _ => None,
    };
    let Some((index, how)) = parsed else {
        println!("{USAGE}");
        exit(2);
    };

    // The kernel's cards: the one asked for is the first it lends from
    // there on, and the rest are this stack's too, whatever its own is.
    let mut lent = borrow_all(if kernels { index } else { 0 }, cards::MAX);
    let taken = if kernels && !lent.is_empty() {
        Ok(lent.remove(0))
    } else if kernels {
        // For what the kernel says of it.
        borrow(index)
    } else if wired == Some("e1000e") {
        take_e1000e(index)
    } else if wired == Some("pcnet") {
        take_pcnet(index)
    } else if wired == Some("genet") {
        take_genet(index)
    } else if wired == Some("macb") {
        take_macb(index)
    } else if wired == Some("sunxi-gmac") {
        take_sunxi_gmac(index)
    } else if apart {
        start(index)
    } else {
        take(index)
    };
    let (mut link, port) = taken.unwrap_or_else(|e| die(e));
    // The boot's other e1000e's, when it left more than one: this
    // process drives them too, each a stack of its own as a borrowed card
    // is, before the kernel's cards.
    let mut more: Vec<(usize, Link, Port)> = Vec::new();
    if wired == Some("e1000e") {
        for other in left_to_userspace("e1000e") {
            if other == index || more.len() + 1 >= cards::MAX {
                continue;
            }
            match take_e1000e(other) {
                Ok((link, port)) => more.push((other, link, port)),
                Err(e) => println!("{NAME}: e1000e {other} is not to be had: {e}"),
            }
        }
    }
    lent.truncate(cards::MAX - 1 - more.len());
    let mac = link.mac;
    let (host, how) = raise(0, index, (kernels, wired, apart), &link, port, how);
    let mut all = vec![(host.clone(), how)];
    // The e1000e's besides the first ask for an address unless the
    // machine's settings have one for them, as the borrowed ones do; the
    // card's taking side goes to its thread.
    let mut takers = Vec::new();
    for (other, link, port) in more {
        let (h, how) = raise(
            all.len(),
            other,
            (false, Some("e1000e"), false),
            &link,
            port,
            Addressing::Leased,
        );
        all.push((h, how));
        let Taker::E1000e(card) = link.taker else {
            unreachable!("an e1000e's link takes from an e1000e");
        };
        takers.push(card);
    }
    let owned = all.len();
    // The borrowed ones ask for an address unless the machine's settings
    // have one for them. They are kept in their hosts for as long as the
    // process lasts.
    for (place, (link, port)) in lent.into_iter().enumerate() {
        let index = index * kernels as usize + kernels as usize + place;
        let (other, how) = raise(
            owned + place,
            index,
            (true, None, false),
            &link,
            port,
            Addressing::Leased,
        );
        all.push((other, how));
    }
    set_hosts(all.iter().map(|(host, _)| host.clone()).collect());
    // Each card's file before the kernel shows the card: whoever sets the
    // machine's network up (`lunarnet`) leaves alone a card it finds
    // there, and would start a DHCP client of its own on one it does not.
    for (host, _) in &all {
        publish(host);
    }
    serve_kernel();
    for (host, how) in &all {
        let card = format!(
            "{}card {} ({})",
            if host.kernels { "the kernel's " } else { "" },
            host.index,
            EthernetAddress(host.mac)
        );
        match *how {
            Addressing::Written(address, gateway) => {
                println!(
                    "{NAME}: {card} is {address}{}{}",
                    through(gateway),
                    with_sockets(host)
                );
            }
            // The clock's thread finds the first question due at once.
            Addressing::Leased => println!("{NAME}: {card} asks for its address"),
            Addressing::Unset => println!("{NAME}: {card} waits to be given an address"),
        }
    }
    for (host, _) in &all {
        let host = host.clone();
        std::thread::spawn(move || keep_time(host));
    }
    // A thread for the frames of each card that is not the first, which
    // has this one: the other e1000e's of this process's first.
    for ((other, _), taker) in all[1..owned].iter().zip(takers) {
        let other = other.clone();
        std::thread::spawn(move || {
            publish(&other);
            let wire = locked(&other.shared).wire.clone();
            let mut card = taker;
            let Wire::Own(own) = wire else {
                unreachable!("another e1000e's link is this process's own");
            };
            let why = serve_e1000e(&other, &own, &mut card);
            die(format_args!("e1000e {} is gone ({why})", other.index));
        });
    }
    for (other, _) in &all[owned..] {
        let other = other.clone();
        std::thread::spawn(move || {
            publish(&other);
            let wire = locked(&other.shared).wire.clone();
            let Wire::Kernel(card) = wire else {
                unreachable!("a borrowed card's wire is the loan");
            };
            let why = serve_lent(&other, &card);
            die(format_args!(
                "the kernel's card {} is gone ({why})",
                other.index
            ));
        });
    }

    let mut pause = Duration::from_millis(100);
    loop {
        publish(&host);
        let since = std::time::Instant::now();
        let (fifo, driver) = match (&link.wire, &mut link.taker) {
            (Wire::Driver(fifo), Taker::Driver { driver, .. }) => (fifo, driver),
            // The card is this process's, and so is its failing: whoever
            // started the stack starts it again, with the card reset.
            (Wire::Own(own), Taker::Own(card)) => {
                let why = serve_card(&host, own, card);
                die(format_args!("card {index} is gone ({why})"));
            }
            (Wire::Own(own), Taker::E1000e(card)) => {
                let why = serve_e1000e(&host, own, card);
                die(format_args!("e1000e {index} is gone ({why})"));
            }
            (Wire::Own(own), Taker::Pcnet(card)) => {
                let why = serve_pcnet(&host, own, card);
                die(format_args!("pcnet {index} is gone ({why})"));
            }
            (Wire::Own(own), Taker::Genet(card)) => {
                let why = serve_genet(&host, own, card);
                die(format_args!("genet {index} is gone ({why})"));
            }
            (Wire::Own(own), Taker::Macb(card)) => {
                let why = serve_macb(&host, own, card);
                die(format_args!("macb {index} is gone ({why})"));
            }
            (Wire::Own(own), Taker::SunxiGmac(card)) => {
                let why = serve_sunxi_gmac(&host, own, card);
                die(format_args!("sunxi-gmac {index} is gone ({why})"));
            }
            // The kernel's, and the same goes: the loan ends with this
            // process and the next one borrows the card again.
            (Wire::Kernel(card), Taker::Kernel) => {
                let why = serve_lent(&host, card);
                die(format_args!("the kernel's card {index} is gone ({why})"));
            }
            _ => unreachable!("a link is made whole, of one kind"),
        };
        let why = serve(&host, fifo);
        let status = driver.wait();
        println!(
            "{NAME}: the driver is gone ({why}{}); starting another",
            status.map(|s| format!(", {s}")).unwrap_or_default()
        );
        if since.elapsed() >= SETTLED {
            pause = Duration::from_millis(100);
        }
        // The next driver, however long it takes: the address is still
        // this stack's, and nothing else can drive the card.
        let (next, port) = loop {
            std::thread::sleep(pause);
            pause = (pause * 2).min(PAUSE_MAX);
            match start(index) {
                Ok(next) if next.0.mac == mac => break next,
                Ok((mut other, _)) => {
                    if let Taker::Driver { driver, .. } = &mut other.taker {
                        let _ = driver.kill();
                        let _ = driver.wait();
                    }
                    die(format_args!(
                        "card {index} came back as {}: not the card this stack had",
                        EthernetAddress(other.mac)
                    ));
                }
                Err(e) => println!("{NAME}: {e}"),
            }
        };
        // The new port first, then the old link goes, its window with it:
        // nothing is left that points into that. Under the lock, so no
        // other thread is in the middle of a frame. What the card had
        // carried it has carried still.
        {
            let mut shared = locked(&host.shared);
            port.count_from(shared.stack.device().counts());
            *shared.stack.device_mut() = port;
            shared.wire = next.wire.clone();
        }
        link = next;
        if let Taker::Driver { driver, .. } = &link.taker {
            host.driver_pid.store(driver.id(), Ordering::Relaxed);
        }
        host.driver_starts.fetch_add(1, Ordering::Relaxed);
    }
}

/// The host of a card: a stack over `port` for the card of `link`, in
/// place `slot`, with the address the machine's settings give the card
/// or else `how`. `whose` is whether the card is the kernel's and lent,
/// an e1000e of this process's, and a driver process's. The host, and
/// where its address comes from.
fn raise(
    slot: usize,
    index: usize,
    whose: (bool, Option<&'static str>, bool),
    link: &Link,
    port: Port,
    how: Addressing,
) -> (Arc<Host>, Addressing) {
    let (kernels, wired, apart) = whose;
    let mac = link.mac;
    // The machine's settings for this card, when they say any, and not
    // the command line.
    let governed = governed::word(Path::new(governed::DIR), mac);
    let how = match governed.as_deref().map(Addressing::parse) {
        None => how,
        Some(Some(theirs)) => theirs,
        Some(None) => {
            println!(
                "{NAME}: {} says {:?}, which is no address: the command line's stands",
                governed::path(Path::new(governed::DIR), mac).display(),
                governed.as_deref().unwrap_or_default()
            );
            how
        }
    };
    // No address is what an interface that asks for one starts with.
    let address = match how {
        Addressing::Written(address, _) => address,
        Addressing::Leased | Addressing::Unset => Ipv4Cidr::new(Ipv4Address::UNSPECIFIED, 0),
    };
    let iface = InterfaceBuilder::new(port)
        .ethernet_addr(EthernetAddress(mac))
        .neighbor_cache(NeighborCache::new(BTreeMap::new()))
        .ip_addrs(vec![IpCidr::Ipv4(address)])
        .routes(Routes::new(BTreeMap::new()))
        .ipv4_multicast_groups(BTreeMap::new())
        .ipv6_multicast_groups(BTreeMap::new())
        .finalize();
    let mut stack = Stack::new(iface);
    stack.number_from(cards::numbers_of(slot));
    match how {
        Addressing::Written(_, gateway) => {
            stack.set_gateway(gateway);
        }
        Addressing::Leased => stack.ask_for_lease(),
        Addressing::Unset => {}
    }
    stack.speak_six();
    let host = Arc::new(Host {
        slot,
        index,
        kernels,
        wired,
        mac,
        governed,
        shared: Mutex::new(Shared {
            stack,
            wire: link.wire.clone(),
            answering: false,
            six_owed: false,
            more_owed: false,
        }),
        kernel: OnceLock::new(),
        by_hand: AtomicBool::new(false),
        named: Mutex::new(Named::default()),
        driver_pid: AtomicU32::new(match &link.taker {
            Taker::Driver { driver, .. } => driver.id(),
            Taker::Own(_)
            | Taker::E1000e(_)
            | Taker::Pcnet(_)
            | Taker::Genet(_)
            | Taker::Macb(_)
            | Taker::SunxiGmac(_)
            | Taker::Kernel => 0,
        }),
        driver_starts: AtomicU32::new(apart as u32),
        teller: Mutex::new(Teller::default()),
        clock: OnceLock::new(),
        clock_at: AtomicU64::new(0),
        gone: AtomicBool::new(false),
    });
    (host, how)
}

/// Say what this stack is (see `udrivers::status`): the card, its address
/// and where that came from, what the machine's network settings said for
/// it, the gateway and the lease's name servers, and whose the card's
/// driver is: this process (`driver=own`), or a process of its own
/// (`driver=process`), with the one it runs now and how many it has
/// started, which eclipse-init never sees. lunarmon's SERVIDORES list
/// reads it.
fn publish(host: &Host) {
    let (address, gateway, dns, leases, sixes, others, ways) = {
        let shared = locked(&host.shared);
        let stack = &shared.stack;
        let dns = stack.lease().map(|lease| lease.dns.clone());
        (
            stack.address(),
            stack.gateway(),
            dns.unwrap_or_default(),
            stack.leases(),
            stack.sixes(),
            stack.others(),
            stack.ways().to_vec(),
        )
    };
    let others: Vec<String> = others.iter().map(|a| a.to_string()).collect();
    // A route with no router is to a network on the card's link.
    let way = |(to, by): &(IpCidr, smoltcp::wire::IpAddress)| match by.is_unspecified() {
        true => format!("{to}>link"),
        false => format!("{to}>{by}"),
    };
    let ways: Vec<String> = ways.iter().map(way).collect();
    let addr6: Vec<String> = sixes.addresses.iter().map(|a| a.to_string()).collect();
    let device = if host.kernels {
        format!("kernel-net@{}", host.index)
    } else if let Some(kind) = host.wired {
        format!("{kind}@{}", host.index)
    } else {
        format!("virtio-net@{}", host.index)
    };
    let by_hand = host.by_hand.load(Ordering::Relaxed);
    let from = match (leases, &host.governed) {
        (true, _) => "dhcp",
        (false, _) if by_hand => "set by hand",
        (false, Some(_)) => "network settings",
        (false, None) => "command line",
    };
    let or_none = |text: Option<String>| text.unwrap_or_else(|| "none".into());
    let dns: Vec<String> = dns.iter().map(|server| server.to_string()).collect();
    let starts = host.driver_starts.load(Ordering::Relaxed);
    let mut fields: Vec<(&str, String)> = vec![
        ("program", NAME.into()),
        ("device", device.clone()),
        ("mac", status::mac_text(host.mac)),
        ("addr", or_none(address.map(|a| a.to_string()))),
        ("addr_from", from.into()),
        (
            "governed",
            host.governed.clone().unwrap_or_else(|| "none".into()),
        ),
        ("gateway", or_none(gateway.map(|g| g.to_string()))),
        ("dns", or_none((!dns.is_empty()).then(|| dns.join(",")))),
        (
            "addr6",
            or_none((!addr6.is_empty()).then(|| addr6.join(","))),
        ),
        ("gateway6", or_none(sixes.router.map(|r| r.to_string()))),
    ];
    // Only a card that has them says its other addresses and routes.
    if !others.is_empty() {
        fields.push(("addr_more", others.join(",")));
    }
    if !ways.is_empty() {
        fields.push(("routes", ways.join(",")));
    }
    // A driver that is this process, or the kernel, is no other process
    // to show.
    if host.kernels {
        fields.push(("driver", "kernel".into()));
    } else if starts == 0 {
        fields.push(("driver", "own".into()));
    } else {
        fields.push(("driver", "process".into()));
        fields.push((
            "driver_pid",
            host.driver_pid.load(Ordering::Relaxed).to_string(),
        ));
        fields.push(("driver_starts", starts.to_string()));
    }
    let fields: Vec<(&str, &str)> = fields.iter().map(|(k, v)| (*k, v.as_str())).collect();
    // The stack of a network namespace the kernel started has a file of
    // its own, beside the machine's.
    match std::env::var("ECLIPSE_NETNS") {
        Ok(ns) => status::publish(&format!("stack.{device}.netns-{ns}"), &fields),
        Err(_) => status::publish(&format!("stack.{device}"), &fields),
    }
}

#[cfg(test)]
mod left_tests {
    use super::numbers_in;

    #[test]
    fn the_devices_of_a_kind_are_found_by_their_numbers() {
        let listed = "i8042@0\nxhci@0\ne1000e@0\ne1000e@2\nkernel-net@0\npcnet@1\n";
        assert_eq!(numbers_in(listed, "e1000e"), [0, 2]);
        assert_eq!(numbers_in(listed, "pcnet"), [1]);
        assert!(numbers_in(listed, "virtio-net").is_empty());
        assert!(numbers_in("e1000e@x e1000ef@1", "e1000e").is_empty());
    }
}
