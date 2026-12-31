//! The stack's side of a card that a driver serves: the device smoltcp
//! reads frames from and writes them to.
//!
//! The driver and the stack share a window, cut into slots of
//! [`BUF_SIZE`] bytes -- receive slots first, then transmit slots -- and a
//! FIFO of [`Msg`]s says what is in them (`udrivers::net` has the protocol,
//! which is the one the kernel speaks in `loader/src/linux/net_serve.rs`).
//! A [`Port`] is the bookkeeping: which receive slots hold a frame not yet
//! read, which transmit slots are free, and the messages to send on the
//! next turn. It makes no system call, so it runs on any memory.
//!
//! Frames are not copied. smoltcp reads a received frame where the card
//! wrote it and builds the answer where the card will read it; a receive
//! slot goes back to the card with the turn's messages, after the stack is
//! done with it.

use std::cell::RefCell;
use std::collections::VecDeque;

use smoltcp::phy::{self, DeviceCapabilities};
use smoltcp::time::Instant;
use udrivers::net::{Msg, BUF_SIZE, FRAME_MAX, OP_RX, OP_RX_GRO, OP_RX_PART, OP_TX, TX_HEADROOM};

use crate::counts::Counts;

// A frame of any length fits a transmit slot past its headroom.
const _: () = assert!(TX_HEADROOM + FRAME_MAX <= BUF_SIZE);

/// The most transmit slots: one bit each in a `u32`.
pub const MAX_TX_SLOTS: usize = 32;
/// The most receive slots a window is taken with.
pub const MAX_RX_SLOTS: usize = 1024;

/// Where in the window the received frame a message names is, or `None`
/// when it names a place outside its slot or a frame no card delivers.
pub fn rx_place(m: &Msg, rx_slots: usize) -> Option<usize> {
    let (slot, len, off) = (m.slot as usize, m.len as usize, m.off as usize);
    if slot >= rx_slots || len == 0 || len > FRAME_MAX || off > BUF_SIZE || len > BUF_SIZE - off {
        return None;
    }
    Some(slot * BUF_SIZE + off)
}

/// Where a frame, or a part of one, is: the place in the window, its
/// length, and its slot.
type Piece = (usize, usize, u32);

/// A frame the card delivered.
enum Rx {
    One(Piece),
    /// One longer than a slot, in parts.
    Long(Vec<Piece>),
}

struct State {
    /// Frames the card delivered that the stack has not read.
    /// With each, the GSO size of its segments when it is a GRO packet.
    incoming: VecDeque<(Rx, u16)>,
    /// The GSO size an `OP_RX_GRO` said of the next frame.
    next_gro: u16,
    /// The parts of a long frame whose last part has not come yet.
    parts: Vec<Piece>,
    /// What to tell the driver on the next turn: receive slots it can have
    /// back and frames to send.
    outgoing: Vec<Msg>,
    /// One bit per free transmit slot.
    tx_free: u32,
    /// What the card has carried: see [`Port::counts`].
    counts: Counts,
    /// Whether the frames the card receives are copied for whoever
    /// listens, and the ones copied and not taken yet.
    listening: bool,
    heard: VecDeque<Vec<u8>>,
}

impl State {
    /// A receive slot the stack is done with, back with this turn.
    fn give_back(&mut self, slot: u32) {
        self.outgoing.push(Msg {
            op: OP_RX,
            slot,
            len: 0,
            off: 0,
        });
    }

    /// The parts of a long frame that will not be whole: their slots back.
    fn drop_parts(&mut self) {
        for (_, _, slot) in core::mem::take(&mut self.parts) {
            self.give_back(slot);
        }
    }
}

/// A served card, from the stack's side.
pub struct Port {
    window: *mut u8,
    rx_slots: usize,
    tx_slots: usize,
    state: RefCell<State>,
    /// A long frame, whole, while the stack reads it.
    joined: core::cell::UnsafeCell<Vec<u8>>,
    /// The longest frame the card sends ([`Listened::set_mtu`]).
    longest: core::cell::Cell<usize>,
}

/// The longest frame a transmit slot holds, past its headroom.
pub const SLOT_FRAME_MAX: usize = BUF_SIZE - TX_HEADROOM;

impl Port {
    /// The port of a window with `rx_slots` receive slots followed by
    /// `tx_slots` transmit slots. `None` when a card cannot have that many.
    ///
    /// # Safety
    /// `window` is `(rx_slots + tx_slots) * BUF_SIZE` bytes, readable and
    /// writable for as long as the port lives, and nothing else in this
    /// process reads or writes them.
    pub unsafe fn new(window: *mut u8, rx_slots: usize, tx_slots: usize) -> Option<Port> {
        if !(1..=MAX_RX_SLOTS).contains(&rx_slots) || !(1..=MAX_TX_SLOTS).contains(&tx_slots) {
            return None;
        }
        Some(Port {
            window,
            rx_slots,
            tx_slots,
            state: RefCell::new(State {
                incoming: VecDeque::new(),
                next_gro: 0,
                parts: Vec::new(),
                outgoing: Vec::new(),
                tx_free: ((1u64 << tx_slots) - 1) as u32,
                counts: Counts::default(),
                listening: false,
                heard: VecDeque::new(),
            }),
            joined: core::cell::UnsafeCell::new(Vec::new()),
            longest: core::cell::Cell::new(FRAME_MAX),
        })
    }

    /// What the card has carried through this port, and before it: the
    /// frames it delivered, read yet or not, and the ones given to it to
    /// send.
    pub fn counts(&self) -> Counts {
        self.state.borrow().counts
    }

    /// The card had carried `before` when this port was made for it: the
    /// port of the driver that was there until now is where the card's
    /// counts were, and they are the card's, not a driver's.
    pub fn count_from(&self, before: Counts) {
        let mut state = self.state.borrow_mut();
        let here = state.counts;
        state.counts = Counts {
            rx_bytes: before.rx_bytes + here.rx_bytes,
            rx_packets: before.rx_packets + here.rx_packets,
            rx_errors: before.rx_errors + here.rx_errors,
            tx_bytes: before.tx_bytes + here.tx_bytes,
            tx_packets: before.tx_packets + here.tx_packets,
        };
    }

    /// How many messages a turn can have to send: every slot once.
    pub fn slots(&self) -> usize {
        self.rx_slots + self.tx_slots
    }

    /// A message from the driver: a frame that arrived, or a transmit slot
    /// the card is done with. `false` for one that means nothing, which is
    /// dropped.
    pub fn take(&self, m: &Msg) -> bool {
        let mut state = self.state.borrow_mut();
        match m.op {
            // A frame the card says not to pass on (marked bad, of a length
            // that cannot be): its slot comes as an empty one, and goes back
            // with this turn's messages. Dropped, the slot was the driver's
            // no more and the card's ring one buffer shorter for good.
            OP_RX if m.len == 0 && (m.slot as usize) < self.rx_slots => {
                state.counts.rx_errors += 1;
                state.give_back(m.slot);
                state.drop_parts();
            }
            // The next frame is a GRO packet of segments of this size.
            OP_RX_GRO => state.next_gro = m.len.min(u16::MAX as u32) as u16,
            OP_RX_PART => match rx_place(m, self.rx_slots) {
                Some(at) => state.parts.push((at, m.len as usize, m.slot)),
                None => {
                    state.counts.rx_errors += 1;
                    state.drop_parts();
                    return false;
                }
            },
            OP_RX => match rx_place(m, self.rx_slots) {
                Some(at) => {
                    let piece = (at, m.len as usize, m.slot);
                    if state.parts.is_empty() {
                        let gro = core::mem::take(&mut state.next_gro);
                        state.incoming.push_back((Rx::One(piece), gro));
                        state.counts.received(m.len as usize);
                    } else {
                        let mut parts = core::mem::take(&mut state.parts);
                        parts.push(piece);
                        let len = parts.iter().map(|p| p.1).sum();
                        let gro = core::mem::take(&mut state.next_gro);
                        state.incoming.push_back((Rx::Long(parts), gro));
                        state.counts.received(len);
                    }
                }
                // A frame of one of the slots that the stack does not take
                // (longer than [`FRAME_MAX`]: one with a VLAN tag, say, which
                // a card delivers whole) is an error like an empty one, and
                // its slot goes back the same way, or every such frame would
                // leave the card's ring a buffer shorter for good.
                None if (m.slot as usize) < self.rx_slots => {
                    state.counts.rx_errors += 1;
                    state.drop_parts();
                    state.outgoing.push(Msg {
                        op: OP_RX,
                        slot: m.slot,
                        len: 0,
                        off: 0,
                    });
                }
                None => {
                    state.counts.rx_errors += 1;
                    state.drop_parts();
                    return false;
                }
            },
            OP_TX if (m.slot as usize) < self.tx_slots => state.tx_free |= 1 << m.slot,
            _ => return false,
        }
        true
    }

    /// Move the messages for the driver to the front of `buf`: how many.
    /// What does not fit waits for the next turn.
    pub fn outgoing(&self, buf: &mut [Msg]) -> usize {
        let mut state = self.state.borrow_mut();
        let n = state.outgoing.len().min(buf.len());
        for (to, from) in buf.iter_mut().zip(state.outgoing.drain(..n)) {
            *to = from;
        }
        n
    }

    /// Whether a frame waits to be sent.
    pub fn has_frames(&self) -> bool {
        self.state.borrow().outgoing.iter().any(|m| m.op == OP_TX)
    }

    /// Whether what waits for the driver is worth waking it for: a frame
    /// to send, or a quarter of the receive slots to give back. A slot
    /// that waits goes with the next frame, and until then the card has
    /// the other three quarters to receive into.
    pub fn due(&self) -> bool {
        self.state.borrow().outgoing.len() >= (self.rx_slots / 4).max(1) || self.has_frames()
    }

    /// Messages [`outgoing`](Self::outgoing) gave that did not go: they
    /// are the first of the next turn, in the order they were.
    pub fn put_back(&self, msgs: &[Msg]) {
        self.state
            .borrow_mut()
            .outgoing
            .splice(0..0, msgs.iter().copied());
    }

    /// How many frames wait for the stack.
    pub fn waiting(&self) -> usize {
        self.state.borrow().incoming.len()
    }

    /// Whether a frame could be sent now.
    pub fn can_send(&self) -> bool {
        self.state.borrow().tx_free != 0
    }
}

// SAFETY: the window is this port's alone (`Port::new`), so the port can
// go to whichever thread has it. It is not `Sync`: the stack's threads
// take turns with it under a lock.
unsafe impl Send for Port {}

/// A frame that arrived, where the card left it.
pub struct RxToken<'a> {
    frame: &'a mut [u8],
    /// The GSO size of a GRO packet's segments, 0 for none.
    gro: u16,
}

/// Leave to send one frame.
pub struct TxToken<'a> {
    port: &'a Port,
}

/// A card whose frames can be listened to.
///
/// What a card carries is the stack's, and an `AF_PACKET` socket of a
/// program is the kernel's: on a boot where the card is this process's,
/// the kernel has nothing to give such a socket unless this process says
/// what arrives. It asks for it while a program listens (`TAP`) and not
/// a byte is copied while none does.
pub trait Listened {
    /// Copy the frames the card receives from now on, or stop.
    fn listen(&self, on: bool);
    /// The frames copied since this was last asked, in the order they
    /// arrived.
    fn heard(&self) -> Vec<Vec<u8>>;
    /// The card carries IP packets of up to `mtu` bytes now (`ip link
    /// set mtu`): as long as a transmit slot holds, at most.
    fn set_mtu(&self, mtu: usize);
}

/// The most frames kept for whoever listens: a program that does not
/// read them (or a kernel that stopped asking) must not grow this
/// process without end, and what is dropped is the oldest, as a full
/// receive queue drops.
pub const HEARD_MAX: usize = 256;

impl Listened for Port {
    fn listen(&self, on: bool) {
        let mut state = self.state.borrow_mut();
        state.listening = on;
        if !on {
            state.heard = VecDeque::new();
        }
    }

    fn heard(&self) -> Vec<Vec<u8>> {
        let mut state = self.state.borrow_mut();
        core::mem::take(&mut state.heard).into()
    }

    fn set_mtu(&self, mtu: usize) {
        let frame = mtu.saturating_add(14).clamp(64, SLOT_FRAME_MAX);
        self.longest.set(frame);
    }
}

impl<'a> phy::Device<'a> for Port {
    type RxToken = RxToken<'a>;
    type TxToken = TxToken<'a>;

    fn receive(&'a mut self) -> Option<(RxToken<'a>, TxToken<'a>)> {
        let port: &'a Port = self;
        let mut state = port.state.borrow_mut();
        // No frame without room to answer it: smoltcp answers some frames
        // on the spot and counts the answer as sent whatever becomes of it
        // (see `ServedDriver` in `drivers/src/net/served.rs`). The frame
        // waits in its slot until a transmit slot comes back.
        if state.tx_free == 0 {
            return None;
        }
        let (rx, gro) = state.incoming.pop_front()?;
        let frame: &'a mut [u8] = match rx {
            Rx::One((at, len, slot)) => {
                // The slot goes back with this turn's messages, which leave
                // when the stack has finished with every frame of the turn.
                state.give_back(slot);
                // SAFETY: `rx_place` put `at..at + len` inside one receive
                // slot of the window, and a slot is in `incoming` once, so
                // no other reference to these bytes exists.
                unsafe { core::slice::from_raw_parts_mut(port.window.add(at), len) }
            }
            Rx::Long(parts) => {
                // SAFETY: only the frame `receive` last gave refers to
                // `joined`, and that one is gone: the token borrowed the
                // port mutably.
                let joined = unsafe { &mut *port.joined.get() };
                joined.clear();
                for (at, len, slot) in parts {
                    state.give_back(slot);
                    // SAFETY: as for `Rx::One`.
                    joined.extend_from_slice(unsafe {
                        core::slice::from_raw_parts(port.window.add(at), len)
                    });
                }
                joined.as_mut_slice()
            }
        };
        // Whoever listens hears every frame the card brought, understood
        // here or not: smoltcp sees them all through this one door.
        if state.listening {
            if state.heard.len() >= HEARD_MAX {
                state.heard.pop_front();
            }
            state.heard.push_back(frame.to_vec());
        }
        drop(state);
        Some((RxToken { frame, gro }, TxToken { port }))
    }

    fn transmit(&'a mut self) -> Option<TxToken<'a>> {
        let port: &'a Port = self;
        port.can_send().then_some(TxToken { port })
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.max_transmission_unit = self.longest.get();
        // As the kernel's served interface: no burst size, which smoltcp
        // would clamp the TCP window with.
        caps.max_burst_size = None;
        caps
    }
}

impl phy::RxToken for RxToken<'_> {
    fn consume<R, F>(self, _timestamp: Instant, f: F) -> smoltcp::Result<R>
    where
        F: FnOnce(&mut [u8]) -> smoltcp::Result<R>,
    {
        // What a raw socket takes from it keeps the GSO size, which the
        // own TCP measures the peer's MSS by (`tcp_measure_rcv_mss`).
        smoltcp::socket::set_rx_tag(self.gro);
        let result = f(self.frame);
        smoltcp::socket::set_rx_tag(0);
        result
    }
}

impl phy::TxToken for TxToken<'_> {
    fn consume<R, F>(self, _timestamp: Instant, len: usize, f: F) -> smoltcp::Result<R>
    where
        F: FnOnce(&mut [u8]) -> smoltcp::Result<R>,
    {
        let port = self.port;
        if len == 0 || len > port.longest.get() {
            return Err(smoltcp::Error::Exhausted);
        }
        let slot = {
            let mut state = port.state.borrow_mut();
            if state.tx_free == 0 {
                // Never a frame reported sent that was not: `Exhausted` is
                // what makes smoltcp emit it again.
                return Err(smoltcp::Error::Exhausted);
            }
            let slot = state.tx_free.trailing_zeros();
            state.tx_free &= !(1 << slot);
            slot
        };
        let at = (port.rx_slots + slot as usize) * BUF_SIZE + TX_HEADROOM;
        // SAFETY: a transmit slot of the window, past its headroom, and
        // `len` fits what is left of it; the slot was free, so the card is
        // not reading it and no other reference to it exists.
        let frame = unsafe { core::slice::from_raw_parts_mut(port.window.add(at), len) };
        // What the last frame in this slot left must not go out with one
        // that does not write every byte.
        frame.fill(0);
        // The closure only writes the frame: the port is not borrowed
        // while it runs.
        let result = f(frame);
        let mut state = port.state.borrow_mut();
        match result {
            Ok(result) => {
                state.outgoing.push(Msg {
                    op: OP_TX,
                    slot,
                    len: len as u32,
                    off: TX_HEADROOM as u32,
                });
                state.counts.sent(len);
                Ok(result)
            }
            Err(e) => {
                state.tx_free |= 1 << slot;
                Err(e)
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod testing {
    //! A card that is memory on the heap, and THEIRS, the machine at the
    //! other end of its wire: what the tests of the port and of the
    //! sockets over it are written with.

    use super::*;
    use smoltcp::iface::{Interface, InterfaceBuilder, NeighborCache, Routes};
    use smoltcp::phy::ChecksumCapabilities;
    use smoltcp::socket::SocketSet;
    use smoltcp::wire::{
        ArpOperation, ArpPacket, ArpRepr, DhcpMessageType, DhcpPacket, DhcpRepr, EthernetAddress,
        EthernetFrame, EthernetProtocol, EthernetRepr, Icmpv4Packet, Icmpv4Repr, IgmpPacket,
        IgmpRepr, IgmpVersion, IpAddress, IpCidr, IpProtocol, Ipv4Address, Ipv4Packet, Ipv4Repr,
        TcpControl, TcpPacket, TcpRepr, TcpSeqNumber, UdpPacket, UdpRepr,
    };
    use std::collections::BTreeMap;

    pub const RX: usize = 4;
    pub const TX: usize = 2;
    pub const OURS: EthernetAddress = EthernetAddress([0x52, 0x54, 0x00, 0x12, 0x34, 0x57]);
    pub const THEIRS: EthernetAddress = EthernetAddress([0x02, 0x00, 0x00, 0x00, 0x00, 0x01]);
    pub const OUR_IP: Ipv4Address = Ipv4Address([10, 0, 9, 15]);
    pub const THEIR_IP: Ipv4Address = Ipv4Address([10, 0, 9, 1]);

    /// The window of a bench's card, as the card's side sees it.
    #[derive(Clone, Copy)]
    pub struct Window(*mut u8);

    impl Window {
        /// The card delivers `frame` in receive slot `slot`, ten bytes in,
        /// as behind a legacy virtio header.
        pub fn deliver(&self, port: &Port, slot: u32, frame: &[u8]) {
            self.deliver_as(port, OP_RX, slot, frame);
        }

        /// [`deliver`](Self::deliver), told as `op`.
        pub fn deliver_as(&self, port: &Port, op: u32, slot: u32, frame: &[u8]) {
            let at = slot as usize * BUF_SIZE + 10;
            // SAFETY: inside receive slot `slot` of the window.
            unsafe { core::ptr::copy_nonoverlapping(frame.as_ptr(), self.0.add(at), frame.len()) };
            assert!(port.take(&Msg {
                op,
                slot,
                len: frame.len() as u32,
                off: 10,
            }));
        }

        /// The frame a transmit message names.
        pub fn sent(&self, m: &Msg) -> Vec<u8> {
            assert_eq!(m.op, OP_TX);
            assert_eq!(m.off as usize, TX_HEADROOM);
            assert!((m.slot as usize) < TX);
            let at = (RX + m.slot as usize) * BUF_SIZE + TX_HEADROOM;
            // SAFETY: inside transmit slot `m.slot` of the window.
            unsafe { core::slice::from_raw_parts(self.0.add(at), m.len as usize) }.to_vec()
        }

        /// The card is done with what message `m` of a turn told it: a
        /// frame to send is sent and its slot free again. A receive slot
        /// given back needs no answer.
        pub fn done(&self, port: &Port, m: &Msg) {
            if m.op == OP_TX {
                assert!(port.take(&Msg {
                    len: 0,
                    off: 0,
                    ..*m
                }));
            }
        }
    }

    /// This turn's messages of `port`.
    pub fn turn(port: &Port) -> Vec<Msg> {
        let mut buf = [Msg::default(); 96];
        let n = port.outgoing(&mut buf);
        buf[..n].to_vec()
    }

    /// A window on the heap, and a stack with our address over it.
    pub struct Bench {
        pub window: Window,
        pub iface: Interface<'static, Port>,
        pub sockets: SocketSet<'static>,
    }

    impl Bench {
        pub fn new() -> Bench {
            // Not zeroes: what a slot held before must not reach the wire.
            let window = Box::leak(vec![0xa5u8; (RX + TX) * BUF_SIZE].into_boxed_slice());
            let window = window.as_mut_ptr();
            // SAFETY: the window above, leaked, and this port's alone.
            let port = unsafe { Port::new(window, RX, TX) }.unwrap();
            let iface = InterfaceBuilder::new(port)
                .ethernet_addr(OURS)
                .neighbor_cache(NeighborCache::new(BTreeMap::new()))
                .ip_addrs(vec![IpCidr::new(IpAddress::Ipv4(OUR_IP), 24)])
                .routes(Routes::new(BTreeMap::new()))
                .ipv4_multicast_groups(BTreeMap::new())
                .ipv6_multicast_groups(BTreeMap::new())
                .finalize();
            Bench {
                window: Window(window),
                iface,
                sockets: SocketSet::new(vec![]),
            }
        }

        pub fn deliver(&mut self, slot: u32, frame: &[u8]) {
            self.window.deliver(self.iface.device(), slot, frame);
        }

        pub fn poll(&mut self) {
            let _ = self.iface.poll(&mut self.sockets, Instant::from_millis(1));
        }

        /// THEIRS asks who has our address, as whoever pings does first:
        /// smoltcp learns a neighbour from that and from nothing else, and
        /// a ping from a stranger gets a question, not its answer. The
        /// card then finishes with the reply, so the bench is as it began.
        pub fn meet(&mut self) {
            self.deliver(RX as u32 - 1, &arp_request(OUR_IP));
            self.poll();
            let turn = self.turn();
            assert_eq!(turn.len(), 2);
            self.window.done(self.iface.device(), &turn[1]);
        }

        /// This turn's messages.
        pub fn turn(&mut self) -> Vec<Msg> {
            turn(self.iface.device())
        }

        /// The frame a transmit message names.
        pub fn sent(&self, m: &Msg) -> Vec<u8> {
            self.window.sent(m)
        }
    }

    pub fn rx_back(slot: u32) -> Msg {
        Msg {
            op: OP_RX,
            slot,
            len: 0,
            off: 0,
        }
    }

    fn arp(operation: ArpOperation, to: EthernetAddress, target: Ipv4Address) -> Vec<u8> {
        arp_from(THEIR_IP, operation, to, target)
    }

    fn arp_from(
        from: Ipv4Address,
        operation: ArpOperation,
        to: EthernetAddress,
        target: Ipv4Address,
    ) -> Vec<u8> {
        let arp = ArpRepr::EthernetIpv4 {
            operation,
            source_hardware_addr: THEIRS,
            source_protocol_addr: from,
            target_hardware_addr: if to == EthernetAddress::BROADCAST {
                EthernetAddress([0; 6])
            } else {
                to
            },
            target_protocol_addr: target,
        };
        let eth = EthernetRepr {
            src_addr: THEIRS,
            dst_addr: to,
            ethertype: EthernetProtocol::Arp,
        };
        let mut bytes = vec![0u8; eth.buffer_len() + arp.buffer_len()];
        let mut frame = EthernetFrame::new_unchecked(&mut bytes[..]);
        eth.emit(&mut frame);
        arp.emit(&mut ArpPacket::new_unchecked(frame.payload_mut()));
        bytes
    }

    /// "Who has `target`?", from THEIRS to everybody.
    pub fn arp_request(target: Ipv4Address) -> Vec<u8> {
        arp(ArpOperation::Request, EthernetAddress::BROADCAST, target)
    }

    /// "I have THEIR_IP", from THEIRS to us.
    pub fn arp_reply() -> Vec<u8> {
        arp(ArpOperation::Reply, OURS, OUR_IP)
    }

    /// "I have `from`", from THEIRS to us: the card of THEIRS answering for
    /// another address, as a gateway's does.
    pub fn arp_reply_from(from: Ipv4Address) -> Vec<u8> {
        arp_from(from, ArpOperation::Reply, OURS, OUR_IP)
    }

    /// Whether `frame` is us asking everybody who has `target`.
    pub fn is_arp_request_for(frame: &[u8], target: Ipv4Address) -> bool {
        let Ok(frame) = EthernetFrame::new_checked(frame) else {
            return false;
        };
        let asked = ArpPacket::new_checked(frame.payload())
            .ok()
            .and_then(|p| ArpRepr::parse(&p).ok());
        frame.ethertype() == EthernetProtocol::Arp
            && matches!(
                asked,
                Some(ArpRepr::EthernetIpv4 {
                    operation: ArpOperation::Request,
                    source_hardware_addr: OURS,
                    source_protocol_addr: OUR_IP,
                    target_protocol_addr,
                    ..
                }) if target_protocol_addr == target
            )
    }

    /// An IPv4 packet from THEIRS to `to`, in its frame: `fill` writes
    /// what it carries, `len` bytes of `protocol`.
    fn ipv4_frame(
        to: Ipv4Address,
        protocol: IpProtocol,
        len: usize,
        fill: impl FnOnce(&mut [u8]),
    ) -> Vec<u8> {
        ipv4_frame_for(OURS, to, protocol, len, fill)
    }

    /// The same, to the card `card`: ours, or everybody's.
    fn ipv4_frame_for(
        card: EthernetAddress,
        to: Ipv4Address,
        protocol: IpProtocol,
        len: usize,
        fill: impl FnOnce(&mut [u8]),
    ) -> Vec<u8> {
        let ip = Ipv4Repr {
            src_addr: THEIR_IP,
            dst_addr: to,
            protocol,
            payload_len: len,
            hop_limit: 64,
        };
        let eth = EthernetRepr {
            src_addr: THEIRS,
            dst_addr: card,
            ethertype: EthernetProtocol::Ipv4,
        };
        let mut bytes = vec![0u8; eth.buffer_len() + ip.buffer_len() + len];
        let mut frame = EthernetFrame::new_unchecked(&mut bytes[..]);
        eth.emit(&mut frame);
        let mut packet = Ipv4Packet::new_unchecked(frame.payload_mut());
        ip.emit(&mut packet, &ChecksumCapabilities::default());
        fill(packet.payload_mut());
        bytes
    }

    /// An echo request from THEIRS to `to` with this payload.
    pub fn echo_request(to: Ipv4Address, ident: u16, seq_no: u16, data: &[u8]) -> Vec<u8> {
        let icmp = Icmpv4Repr::EchoRequest {
            ident,
            seq_no,
            data,
        };
        ipv4_frame(to, IpProtocol::Icmp, icmp.buffer_len(), |payload| {
            icmp.emit(
                &mut Icmpv4Packet::new_unchecked(payload),
                &ChecksumCapabilities::default(),
            )
        })
    }

    /// The answer of THEIRS to an echo of ours with this payload.
    pub fn echo_reply(ident: u16, seq_no: u16, data: &[u8]) -> Vec<u8> {
        let icmp = Icmpv4Repr::EchoReply {
            ident,
            seq_no,
            data,
        };
        ipv4_frame(OUR_IP, IpProtocol::Icmp, icmp.buffer_len(), |payload| {
            icmp.emit(
                &mut Icmpv4Packet::new_unchecked(payload),
                &ChecksumCapabilities::default(),
            )
        })
    }

    /// A UDP datagram from THEIRS, port `from`, to our port `to`.
    pub fn udp_frame(from: u16, to: u16, data: &[u8]) -> Vec<u8> {
        let udp = UdpRepr {
            src_port: from,
            dst_port: to,
        };
        ipv4_frame(OUR_IP, IpProtocol::Udp, 8 + data.len(), |payload| {
            udp.emit(
                &mut UdpPacket::new_unchecked(payload),
                &THEIR_IP.into(),
                &OUR_IP.into(),
                data.len(),
                |room| room.copy_from_slice(data),
                &ChecksumCapabilities::default(),
            )
        })
    }

    /// The card every member of `group` hears at: the address Ethernet
    /// has for the group.
    pub fn group_card(group: Ipv4Address) -> EthernetAddress {
        let [_, b, c, d] = group.0;
        EthernetAddress([0x01, 0x00, 0x5e, b & 0x7f, c, d])
    }

    /// A UDP datagram from THEIRS, port `from`, to the members of
    /// `group`, port `to`.
    pub fn group_frame(group: Ipv4Address, from: u16, to: u16, data: &[u8]) -> Vec<u8> {
        let udp = UdpRepr {
            src_port: from,
            dst_port: to,
        };
        let len = 8 + data.len();
        ipv4_frame_for(group_card(group), group, IpProtocol::Udp, len, |payload| {
            udp.emit(
                &mut UdpPacket::new_unchecked(payload),
                &THEIR_IP.into(),
                &group.into(),
                data.len(),
                |room| room.copy_from_slice(data),
                &ChecksumCapabilities::default(),
            )
        })
    }

    /// THEIRS, a router, asks every machine which groups it is a member
    /// of, to be answered within a second.
    pub fn groups_query() -> Vec<u8> {
        let everybody = Ipv4Address::MULTICAST_ALL_SYSTEMS;
        let query = IgmpRepr::MembershipQuery {
            max_resp_time: smoltcp::time::Duration::from_millis(1000),
            group_addr: Ipv4Address::UNSPECIFIED,
            version: IgmpVersion::Version2,
        };
        let len = query.buffer_len();
        ipv4_frame_for(
            group_card(everybody),
            everybody,
            IpProtocol::Igmp,
            len,
            |payload| query.emit(&mut IgmpPacket::new_unchecked(payload)),
        )
    }

    /// What `frame`, one of ours, says of a group in IGMP, and where it
    /// was sent: `None` when it is not IGMP.
    pub fn igmp_of(frame: &[u8]) -> Option<(IgmpRepr, Ipv4Address)> {
        let frame = EthernetFrame::new_checked(frame).ok()?;
        if frame.ethertype() != EthernetProtocol::Ipv4 {
            return None;
        }
        let ip = Ipv4Packet::new_checked(frame.payload()).ok()?;
        if ip.protocol() != IpProtocol::Igmp {
            return None;
        }
        assert!(ip.verify_checksum());
        // Said to the neighbours, and no further.
        assert_eq!(ip.hop_limit(), 1);
        assert_eq!(frame.src_addr(), OURS);
        assert_eq!(frame.dst_addr(), group_card(ip.dst_addr()));
        let said = IgmpRepr::parse(&IgmpPacket::new_checked(ip.payload()).ok()?).ok()?;
        Some((said, ip.dst_addr()))
    }

    /// An IPv4 packet of ICMP from THEIRS to us that carries `message`,
    /// as it is.
    pub fn icmp_frame(message: &[u8]) -> Vec<u8> {
        ipv4_frame(OUR_IP, IpProtocol::Icmp, message.len(), |payload| {
            payload.copy_from_slice(message)
        })
    }

    /// The ICMP message of this type and code about `quoted`, the start
    /// of what was not delivered, with the checksum it is to have.
    pub fn undelivered_message(kind: u8, code: u8, quoted: &[u8]) -> Vec<u8> {
        let mut message = vec![kind, code, 0, 0, 0, 0, 0, 0];
        message.extend_from_slice(quoted);
        Icmpv4Packet::new_unchecked(&mut message[..]).fill_checksum();
        message
    }

    /// THEIRS says, with this type and code, that what we sent from our
    /// port `local` to `to`, port `port`, was not delivered: the frame of
    /// an ICMP message that quotes the IPv4 header of ours and the eight
    /// bytes behind it.
    pub fn undelivered_frame(
        kind: u8,
        code: u8,
        protocol: IpProtocol,
        local: u16,
        to: Ipv4Address,
        port: u16,
    ) -> Vec<u8> {
        // A datagram's length, or a segment's first number: 8, or 8.
        undelivered_frame_at(kind, code, protocol, local, to, port, [0, 8, 0, 0])
    }

    /// [`undelivered_frame`] of what quoted `after` behind its ports: of
    /// a TCP segment, its sequence number.
    pub fn undelivered_frame_at(
        kind: u8,
        code: u8,
        protocol: IpProtocol,
        local: u16,
        to: Ipv4Address,
        port: u16,
        after: [u8; 4],
    ) -> Vec<u8> {
        let ip = Ipv4Repr {
            src_addr: OUR_IP,
            dst_addr: to,
            protocol,
            payload_len: 8,
            hop_limit: 1,
        };
        let mut quoted = vec![0u8; ip.buffer_len() + 8];
        ip.emit(
            &mut Ipv4Packet::new_unchecked(&mut quoted[..]),
            &ChecksumCapabilities::default(),
        );
        quoted[20..22].copy_from_slice(&local.to_be_bytes());
        quoted[22..24].copy_from_slice(&port.to_be_bytes());
        quoted[24..28].copy_from_slice(&after);
        icmp_frame(&undelivered_message(kind, code, &quoted))
    }

    /// What a DHCP server offers, and then agrees to.
    pub struct Offered {
        pub address: Ipv4Address,
        pub mask: Ipv4Address,
        pub router: Option<Ipv4Address>,
        pub dns: [Option<Ipv4Address>; 3],
        /// How long the lease lasts.
        pub seconds: u32,
    }

    /// THEIRS, as the DHCP server, answers transaction `xid` with `kind`
    /// (an offer, or the acknowledgement of a request): to everybody, as a
    /// server does for a client that has no address yet.
    pub fn dhcp_frame(kind: DhcpMessageType, xid: u32, offered: &Offered) -> Vec<u8> {
        let dhcp = DhcpRepr {
            message_type: kind,
            transaction_id: xid,
            client_hardware_address: OURS,
            client_ip: Ipv4Address::UNSPECIFIED,
            your_ip: offered.address,
            server_ip: THEIR_IP,
            router: offered.router,
            subnet_mask: Some(offered.mask),
            relay_agent_ip: Ipv4Address::UNSPECIFIED,
            broadcast: false,
            requested_ip: None,
            client_identifier: None,
            server_identifier: Some(THEIR_IP),
            parameter_request_list: None,
            dns_servers: Some(offered.dns),
            max_size: None,
            lease_duration: Some(offered.seconds),
        };
        let udp = UdpRepr {
            src_port: 67,
            dst_port: 68,
        };
        let (everybody, len) = (Ipv4Address::BROADCAST, dhcp.buffer_len());
        ipv4_frame_for(
            EthernetAddress::BROADCAST,
            everybody,
            IpProtocol::Udp,
            8 + len,
            |payload| {
                udp.emit(
                    &mut UdpPacket::new_unchecked(payload),
                    &THEIR_IP.into(),
                    &everybody.into(),
                    len,
                    |room| dhcp.emit(&mut DhcpPacket::new_unchecked(room)).unwrap(),
                    &ChecksumCapabilities::default(),
                )
            },
        )
    }

    /// The DHCP message `frame` carries from us to everybody's server: its
    /// kind, its transaction, and the address it asks for.
    pub fn dhcp_of(frame: &[u8]) -> (DhcpMessageType, u32, Option<Ipv4Address>) {
        let frame = EthernetFrame::new_checked(frame).unwrap();
        assert_eq!(frame.ethertype(), EthernetProtocol::Ipv4);
        assert_eq!(
            (frame.src_addr(), frame.dst_addr()),
            (OURS, EthernetAddress::BROADCAST)
        );
        let ip = Ipv4Packet::new_checked(frame.payload()).unwrap();
        assert!(ip.verify_checksum());
        assert_eq!(ip.protocol(), IpProtocol::Udp);
        assert_eq!(ip.dst_addr(), Ipv4Address::BROADCAST);
        let udp = UdpPacket::new_checked(ip.payload()).unwrap();
        assert_eq!((udp.src_port(), udp.dst_port()), (68, 67));
        let dhcp = DhcpPacket::new_checked(udp.payload()).unwrap();
        let dhcp = DhcpRepr::parse(&dhcp).unwrap();
        assert_eq!(dhcp.client_hardware_address, OURS);
        (dhcp.message_type, dhcp.transaction_id, dhcp.requested_ip)
    }

    /// A TCP segment: its ports, what it does, its numbers and what it
    /// carries.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Segment {
        pub from: u16,
        pub to: u16,
        pub control: TcpControl,
        pub seq: u32,
        pub ack: Option<u32>,
        pub data: Vec<u8>,
    }

    impl Segment {
        /// The sequence number after this segment.
        pub fn end(&self) -> u32 {
            let flag = matches!(self.control, TcpControl::Syn | TcpControl::Fin) as u32;
            self.seq
                .wrapping_add(self.data.len() as u32)
                .wrapping_add(flag)
        }
    }

    /// The frame of a TCP segment from THEIRS to us, with a window of
    /// 65535 bytes.
    pub fn tcp_frame(segment: &Segment) -> Vec<u8> {
        let tcp = TcpRepr {
            src_port: segment.from,
            dst_port: segment.to,
            control: segment.control,
            seq_number: TcpSeqNumber(segment.seq as i32),
            ack_number: segment.ack.map(|ack| TcpSeqNumber(ack as i32)),
            window_len: u16::MAX,
            window_scale: None,
            max_seg_size: (segment.control == TcpControl::Syn).then_some(1460),
            sack_permitted: false,
            sack_ranges: [None; 3],
            payload: &segment.data,
        };
        ipv4_frame(OUR_IP, IpProtocol::Tcp, tcp.buffer_len(), |payload| {
            tcp.emit(
                &mut TcpPacket::new_unchecked(payload),
                &THEIR_IP.into(),
                &OUR_IP.into(),
                &ChecksumCapabilities::default(),
            )
        })
    }

    /// The TCP segment `frame` carries from us to THEIRS, when its
    /// checksums hold.
    pub fn tcp_of(frame: &[u8]) -> Segment {
        let ip = ipv4_of(frame);
        let ip = Ipv4Packet::new_checked(&ip[..]).unwrap();
        assert!(ip.verify_checksum());
        assert_eq!(ip.protocol(), IpProtocol::Tcp);
        assert_eq!((ip.src_addr(), ip.dst_addr()), (OUR_IP, THEIR_IP));
        let tcp = TcpPacket::new_checked(ip.payload()).unwrap();
        let tcp = TcpRepr::parse(
            &tcp,
            &OUR_IP.into(),
            &THEIR_IP.into(),
            &ChecksumCapabilities::default(),
        )
        .unwrap();
        Segment {
            from: tcp.src_port,
            to: tcp.dst_port,
            control: tcp.control,
            seq: tcp.seq_number.0 as u32,
            ack: tcp.ack_number.map(|ack| ack.0 as u32),
            data: tcp.payload.to_vec(),
        }
    }

    /// The IPv4 packet `frame` carries from us to THEIRS.
    pub fn ipv4_of(frame: &[u8]) -> Vec<u8> {
        let frame = EthernetFrame::new_checked(frame).unwrap();
        assert_eq!(frame.ethertype(), EthernetProtocol::Ipv4);
        assert_eq!((frame.src_addr(), frame.dst_addr()), (OURS, THEIRS));
        frame.payload().to_vec()
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;
    use smoltcp::phy::ChecksumCapabilities;
    use smoltcp::wire::{
        ArpOperation, ArpPacket, ArpRepr, EthernetFrame, Icmpv4Packet, Icmpv4Repr, Ipv4Address,
        Ipv4Packet, Ipv4Repr,
    };

    #[test]
    fn a_card_has_some_slots_each_way_and_not_too_many() {
        let p = core::ptr::null_mut();
        // SAFETY: nothing is read or written through these.
        unsafe {
            assert!(Port::new(p, 64, 32).is_some());
            assert!(Port::new(p, 1, 1).is_some());
            assert!(Port::new(p, 0, 32).is_none());
            assert!(Port::new(p, 64, 0).is_none());
            assert!(Port::new(p, 64, 33).is_none());
            assert!(Port::new(p, MAX_RX_SLOTS + 1, 32).is_none());
            assert_eq!(Port::new(p, 64, 32).unwrap().slots(), 96);
        }
    }

    #[test]
    fn a_message_that_means_nothing_is_refused() {
        let bench = Bench::new();
        let port = bench.iface.device();
        let msg = |op, slot, len, off| Msg { op, slot, len, off };
        // Not a receive slot.
        assert!(!port.take(&msg(OP_RX, RX as u32, 60, 10)));
        // Not a transmit slot, and no operation at all.
        assert!(!port.take(&msg(OP_TX, TX as u32, 0, 0)));
        assert!(!port.take(&msg(7, 0, 0, 0)));
        assert_eq!(port.waiting(), 0);
        // And the ones that do.
        assert!(port.take(&msg(OP_RX, RX as u32 - 1, 1514, 12)));
        assert!(port.take(&msg(OP_TX, TX as u32 - 1, 0, 0)));
        assert_eq!(port.waiting(), 1);
    }

    #[test]
    fn a_frame_the_stack_does_not_take_is_an_error_whose_slot_goes_back() {
        let bench = Bench::new();
        let port = bench.iface.device();
        let msg = |slot, len, off| Msg {
            op: OP_RX,
            slot,
            len,
            off,
        };
        let before = port.counts().rx_errors;
        // More than a frame (a VLAN-tagged one: 1518 bytes), off the slot.
        for (slot, m) in [
            (0, msg(0, FRAME_MAX as u32 + 4, 0)),
            (1, msg(1, 1514, 600)),
            (2, msg(2, 60, u32::MAX)),
        ] {
            assert!(port.take(&m), "{m:?}");
            let mut out = [Msg::default(); 4];
            assert_eq!(port.outgoing(&mut out), 1);
            assert_eq!(out[0], msg(slot, 0, 0), "the slot goes back");
        }
        assert_eq!(port.waiting(), 0, "no frame");
        assert_eq!(port.counts().rx_errors, before + 3);
    }

    #[test]
    fn a_frame_in_parts_is_read_whole_and_gives_every_slot_back() {
        use smoltcp::phy::{Device, RxToken as _};
        let mut bench = Bench::new();
        let frame: Vec<u8> = (0..2 * FRAME_MAX + 7).map(|i| i as u8).collect();
        let pieces: Vec<&[u8]> = frame.chunks(FRAME_MAX).collect();
        let port = bench.iface.device();
        bench.window.deliver_as(port, OP_RX_PART, 3, pieces[0]);
        bench.window.deliver_as(port, OP_RX_PART, 2, pieces[1]);
        assert_eq!(port.waiting(), 0, "not whole yet");
        bench.window.deliver_as(port, OP_RX, 0, pieces[2]);
        assert_eq!(port.waiting(), 1);
        let (rx, _) = bench.iface.device_mut().receive().unwrap();
        let got = rx
            .consume(Instant::from_millis(1), |f| Ok(f.to_vec()))
            .unwrap();
        assert_eq!(got, frame);
        let back: Vec<u32> = bench.turn().iter().map(|m| m.slot).collect();
        assert_eq!(back, [3, 2, 0]);
    }

    /// A frame said to be a GRO packet hands its GSO size to whatever a
    /// raw socket takes from it; the next frame has none.
    #[test]
    fn a_gro_frame_tells_its_segment_size() {
        use smoltcp::phy::{Device, RxToken as _};
        let mut bench = Bench::new();
        let port = bench.iface.device();
        assert!(port.take(&Msg {
            op: OP_RX_GRO,
            slot: 0,
            len: 1000,
            off: 0,
        }));
        bench.window.deliver_as(port, OP_RX, 0, &[1; 60]);
        bench.window.deliver_as(port, OP_RX, 1, &[2; 60]);
        let mut tags = Vec::new();
        for _ in 0..2 {
            let (rx, _) = bench.iface.device_mut().receive().unwrap();
            // What smoltcp's raw socket keeps, read while it runs.
            let tag = rx.consume(Instant::from_millis(1), |_| Ok(smoltcp::socket::rx_tag()));
            tags.push(tag.unwrap());
        }
        assert_eq!(tags, [1000, 0]);
    }

    #[test]
    fn the_parts_of_a_frame_whose_end_is_wrong_go_back() {
        let bench = Bench::new();
        let port = bench.iface.device();
        bench.window.deliver_as(port, OP_RX_PART, 1, &[1; 100]);
        assert!(port.take(&Msg {
            op: OP_RX,
            slot: 3,
            len: 0,
            off: 0,
        }));
        assert_eq!(port.waiting(), 0);
        let back: Vec<u32> = turn(port).iter().map(|m| m.slot).collect();
        assert_eq!(back, [3, 1]);
    }

    #[test]
    fn an_empty_frame_is_an_error_whose_slot_goes_back() {
        let bench = Bench::new();
        let port = bench.iface.device();
        let before = port.counts().rx_errors;
        assert!(port.take(&Msg {
            op: OP_RX,
            slot: 3,
            len: 0,
            off: 0,
        }));
        assert_eq!(port.waiting(), 0, "no frame");
        assert_eq!(port.counts().rx_errors, before + 1);
        let mut out = [Msg::default(); 4];
        assert_eq!(port.outgoing(&mut out), 1);
        assert_eq!(
            out[0],
            Msg {
                op: OP_RX,
                slot: 3,
                len: 0,
                off: 0,
            }
        );
    }

    #[test]
    fn who_has_our_address_is_answered_and_the_slot_goes_back() {
        let mut bench = Bench::new();
        bench.deliver(2, &arp_request(OUR_IP));
        bench.poll();
        let turn = bench.turn();
        assert_eq!(turn.len(), 2);
        assert_eq!(turn[0], rx_back(2));
        let answer = bench.sent(&turn[1]);
        let frame = EthernetFrame::new_checked(&answer[..]).unwrap();
        assert_eq!(frame.dst_addr(), THEIRS);
        assert_eq!(frame.src_addr(), OURS);
        let arp = ArpRepr::parse(&ArpPacket::new_checked(frame.payload()).unwrap()).unwrap();
        assert_eq!(
            arp,
            ArpRepr::EthernetIpv4 {
                operation: ArpOperation::Reply,
                source_hardware_addr: OURS,
                source_protocol_addr: OUR_IP,
                target_hardware_addr: THEIRS,
                target_protocol_addr: THEIR_IP,
            }
        );
        // Said once: the next turn has nothing.
        assert!(bench.turn().is_empty());
    }

    #[test]
    fn who_has_another_address_only_gets_its_slot_back() {
        let mut bench = Bench::new();
        bench.deliver(0, &arp_request(Ipv4Address([10, 0, 9, 99])));
        bench.poll();
        assert_eq!(bench.turn(), [rx_back(0)]);
    }

    #[test]
    fn a_ping_is_answered_with_what_it_carried() {
        let mut bench = Bench::new();
        bench.meet();
        let data: Vec<u8> = (0..1400u32).map(|i| i as u8).collect();
        bench.deliver(1, &echo_request(OUR_IP, 0x1234, 7, &data));
        bench.poll();
        let turn = bench.turn();
        assert_eq!(turn.len(), 2);
        assert_eq!(turn[0], rx_back(1));
        let answer = bench.sent(&turn[1]);
        let frame = EthernetFrame::new_checked(&answer[..]).unwrap();
        assert_eq!(frame.dst_addr(), THEIRS);
        let caps = ChecksumCapabilities::default();
        let packet = Ipv4Packet::new_checked(frame.payload()).unwrap();
        let ip = Ipv4Repr::parse(&packet, &caps).unwrap();
        assert_eq!((ip.src_addr, ip.dst_addr), (OUR_IP, THEIR_IP));
        let icmp = Icmpv4Packet::new_checked(packet.payload()).unwrap();
        assert_eq!(
            Icmpv4Repr::parse(&icmp, &caps).unwrap(),
            Icmpv4Repr::EchoReply {
                ident: 0x1234,
                seq_no: 7,
                data: &data,
            }
        );
    }

    #[test]
    fn the_card_has_carried_the_frames_each_way_and_goes_on_with_another_port() {
        let mut bench = Bench::new();
        assert_eq!(bench.iface.device().counts(), Counts::default());
        // A question and its answer: one frame each way, of the length
        // each has.
        let question = arp_request(OUR_IP);
        bench.deliver(RX as u32 - 1, &question);
        // Counted when the card delivers it, read yet or not.
        let counts = bench.iface.device().counts();
        assert_eq!(
            (counts.rx_packets, counts.rx_bytes),
            (1, question.len() as u64)
        );
        assert_eq!((counts.tx_packets, counts.tx_bytes), (0, 0));
        bench.poll();
        let turn = bench.turn();
        let answer = bench.sent(&turn[1]);
        bench.window.done(bench.iface.device(), &turn[1]);
        let counts = bench.iface.device().counts();
        assert_eq!(
            (counts.tx_packets, counts.tx_bytes),
            (1, answer.len() as u64)
        );
        // A ping and its answer.
        let ping = echo_request(OUR_IP, 1, 1, b"abc");
        bench.deliver(0, &ping);
        bench.poll();
        let turn = bench.turn();
        let pong = bench.sent(&turn[1]);
        let counts = bench.iface.device().counts();
        assert_eq!(
            counts,
            Counts {
                rx_bytes: (question.len() + ping.len()) as u64,
                rx_packets: 2,
                rx_errors: 0,
                tx_bytes: (answer.len() + pong.len()) as u64,
                tx_packets: 2,
            }
        );

        // A frame that could not be built was not sent, and a message
        // that names no frame is an error and no frame.
        {
            use smoltcp::phy::{Device, TxToken};
            let port = bench.iface.device_mut();
            let failed: smoltcp::Result<()> =
                port.transmit()
                    .unwrap()
                    .consume(Instant::from_millis(1), 60, |_| {
                        Err(smoltcp::Error::Unaddressable)
                    });
            assert!(failed.is_err());
            assert!(!port.take(&Msg {
                op: OP_RX,
                slot: RX as u32,
                len: 60,
                off: 0,
            }));
            // A transmit slot that is none is not the receiving side's.
            assert!(!port.take(&Msg {
                op: OP_TX,
                slot: TX as u32,
                len: 0,
                off: 0,
            }));
        }
        let before = bench.iface.device().counts();
        assert_eq!(
            before,
            Counts {
                rx_errors: 1,
                ..counts
            }
        );

        // The driver dies and the next one's port is another: the card
        // has carried what it had, and what the new port carries is more.
        let next = Bench::new();
        let port = next.iface.device();
        next.window.deliver(port, 0, &question);
        port.count_from(before);
        assert_eq!(
            port.counts(),
            Counts {
                rx_bytes: before.rx_bytes + question.len() as u64,
                rx_packets: 3,
                ..before
            }
        );
    }

    #[test]
    fn a_frame_waits_in_its_slot_for_room_to_answer_it() {
        let mut bench = Bench::new();
        bench.meet();
        // Three pings and two transmit slots.
        for slot in 0..3 {
            bench.deliver(slot, &echo_request(OUR_IP, 1, slot as u16, b"abc"));
        }
        bench.poll();
        let turn = bench.turn();
        assert_eq!(
            turn.iter().map(|m| (m.op, m.slot)).collect::<Vec<_>>(),
            [(OP_RX, 0), (OP_TX, 0), (OP_RX, 1), (OP_TX, 1)]
        );
        assert!(!bench.iface.device().can_send());
        assert_eq!(bench.iface.device().waiting(), 1);
        // Nothing more until the card is done with a frame: the third
        // ping's slot is not given back unread.
        bench.poll();
        assert!(bench.turn().is_empty());
        assert!(bench.iface.device().take(&Msg {
            op: OP_TX,
            slot: 1,
            len: 0,
            off: 0,
        }));
        bench.poll();
        let turn = bench.turn();
        assert_eq!(turn[0], rx_back(2));
        assert_eq!((turn[1].op, turn[1].slot), (OP_TX, 1));
        assert_eq!(bench.iface.device().waiting(), 0);
    }

    #[test]
    fn a_frame_to_send_starts_from_zeroes_and_one_that_fails_frees_its_slot() {
        use smoltcp::phy::{Device, TxToken};
        let mut bench = Bench::new();
        let port = bench.iface.device_mut();
        // The window is 0xa5 all over: none of it reaches whoever writes
        // the frame, so a frame that leaves a byte unwritten sends a zero
        // and not what the slot held before.
        let wrote = port
            .transmit()
            .unwrap()
            .consume(Instant::from_millis(1), 60, |frame| {
                assert!(frame.iter().all(|&b| b == 0));
                frame[0] = 1;
                Ok(frame.len())
            });
        assert_eq!(wrote, Ok(60));
        let mut turn = [Msg::default(); 4];
        assert_eq!(port.outgoing(&mut turn), 1);
        assert_eq!(
            turn[0],
            Msg {
                op: OP_TX,
                slot: 0,
                len: 60,
                off: TX_HEADROOM as u32,
            }
        );
        // A frame that could not be built is not sent, and its slot is
        // free again: the next one gets the same.
        let failed: smoltcp::Result<()> =
            port.transmit()
                .unwrap()
                .consume(Instant::from_millis(1), 60, |_| {
                    Err(smoltcp::Error::Truncated)
                });
        assert_eq!(failed, Err(smoltcp::Error::Truncated));
        assert_eq!(port.outgoing(&mut turn), 0);
        // No frame of no bytes, and none longer than a frame.
        for len in [0, FRAME_MAX + 1] {
            let refused =
                port.transmit()
                    .unwrap()
                    .consume(Instant::from_millis(1), len, |_| Ok(()));
            assert_eq!(refused, Err(smoltcp::Error::Exhausted));
        }
        // Both slots taken: no leave to send a third.
        for _ in 0..TX - 1 {
            let _ = port
                .transmit()
                .unwrap()
                .consume(Instant::from_millis(1), 60, |_| Ok(()));
        }
        assert!(port.transmit().is_none());
    }

    /// A card told of a bigger MTU sends frames that long, and says so to
    /// the stack; never longer than a slot holds.
    #[test]
    fn a_card_with_a_bigger_mtu_sends_longer_frames() {
        use smoltcp::phy::{Device, TxToken};
        let mut bench = Bench::new();
        let port = bench.iface.device_mut();
        assert_eq!(port.capabilities().ip_mtu(), 1500);
        port.set_mtu(1520);
        assert_eq!(port.capabilities().ip_mtu(), 1520);
        let send = |port: &mut Port, len| {
            port.transmit()
                .unwrap()
                .consume(Instant::from_millis(1), len, |_| Ok(len))
        };
        assert_eq!(send(port, 1534), Ok(1534));
        assert_eq!(send(port, 1535), Err(smoltcp::Error::Exhausted));
        port.set_mtu(65535);
        assert_eq!(port.capabilities().max_transmission_unit, SLOT_FRAME_MAX);
    }

    #[test]
    fn messages_that_did_not_go_are_the_first_of_the_next_turn() {
        let mut bench = Bench::new();
        bench.deliver(0, &arp_request(Ipv4Address([10, 0, 9, 99])));
        bench.deliver(1, &arp_request(Ipv4Address([10, 0, 9, 98])));
        bench.poll();
        let first = bench.turn();
        assert_eq!(first, [rx_back(0), rx_back(1)]);
        // Meanwhile the stack made more to say; what was not said goes
        // before it.
        bench.deliver(2, &arp_request(Ipv4Address([10, 0, 9, 97])));
        bench.poll();
        bench.iface.device().put_back(&first[1..]);
        assert_eq!(bench.turn(), [rx_back(1), rx_back(2)]);
        bench.iface.device().put_back(&[]);
        assert!(bench.turn().is_empty());
    }

    #[test]
    fn a_turn_that_does_not_fit_keeps_the_rest_for_the_next() {
        let mut bench = Bench::new();
        bench.deliver(0, &arp_request(OUR_IP));
        bench.poll();
        let mut one = [Msg::default(); 1];
        assert_eq!(bench.iface.device().outgoing(&mut one), 1);
        assert_eq!(one[0], rx_back(0));
        assert_eq!(bench.iface.device().outgoing(&mut one), 1);
        assert_eq!(one[0].op, OP_TX);
        assert_eq!(bench.iface.device().outgoing(&mut one), 0);
    }

    #[test]
    fn the_driver_is_woken_for_a_frame_or_a_quarter_of_the_slots() {
        use smoltcp::phy::{Device, RxToken as _, TxToken as _};
        const SLOTS: usize = 16;
        let mut mem = vec![0u8; (SLOTS + 2) * BUF_SIZE];
        // SAFETY: the window is `mem`, which outlives the port and is
        // nobody else's.
        let mut port = unsafe { Port::new(mem.as_mut_ptr(), SLOTS, 2) }.unwrap();
        let now = Instant::from_millis(0);
        let read = |port: &mut Port, slot: u32| {
            assert!(port.take(&Msg {
                op: OP_RX,
                slot,
                len: 60,
                off: 0,
            }));
            let (rx, _) = port.receive().unwrap();
            rx.consume(now, |_| Ok(())).unwrap();
        };
        assert!(!port.due(), "nothing to say");
        for slot in 0..3 {
            read(&mut port, slot);
            assert!(!port.due(), "{} slots to give back", slot + 1);
        }
        assert!(!port.has_frames());
        // A frame to send takes them with it.
        let tx = port.transmit().unwrap();
        tx.consume(now, 60, |_| Ok(())).unwrap();
        assert!(port.has_frames() && port.due());
        assert_eq!(turn(&port).len(), 4);
        assert!(!port.has_frames() && !port.due());
        // And a quarter of the slots is worth the wake by itself.
        for slot in 3..7 {
            read(&mut port, slot);
        }
        assert!(port.due() && !port.has_frames());
    }
}
