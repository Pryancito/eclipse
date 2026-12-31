use crate::{
    error::{LxError, LxResult},
    fs::{FileLike, OpenFlags, PollEvents, PollStatus},
    net::*,
};
use alloc::collections::VecDeque;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use async_trait::async_trait;

// use kernel_hal::user::UserInOutPtr;
use kernel_hal::net::get_net_device;
use lazy_static::lazy_static;
use lock::Mutex;
use zcore_drivers::scheme::NetScheme;
#[cfg(test)]
use zcore_drivers::wire::EthernetAddress;
use zircon_object::object::*;

mod opts;
pub use opts::SOL_PACKET;

/// Per-socket RX queue depth. udhcpc stays bound for the lease lifetime and
/// sees every IPv4 frame; a 16-deep queue overflowed on a noisy LAN and dropped
/// DHCPOFFER/DHCPACK (and, after bind, TCP segments copied to the tap).
const PACKET_QUEUE_MAX: usize = 64;
/// Max concurrent AF_PACKET socket groups (each may queue PACKET_QUEUE_MAX frames).
const MAX_PACKET_SOCKETS: usize = 12;
/// Max Ethernet frame size we build on the stack for SOCK_DGRAM TX.
const ETH_FRAME_MAX: usize = 1518;

/// Shared RX frame storage — one heap copy per frame, refcounted across sockets.
type PacketFrame = Arc<[u8]>;

/// `PACKET_HOST`: a frame for this machine.
pub const PACKET_HOST: u8 = 0;
/// `PACKET_OUTGOING`: a frame this machine sent.
pub const PACKET_OUTGOING: u8 = 4;
/// `ARPHRD_NONE`: an interface with no link layer (a TUN device).
pub const ARPHRD_NONE: u16 = 0xfffe;

/// What a socket is told of a frame beside its bytes.
#[derive(Clone, Copy, Debug)]
pub struct FrameMeta {
    /// The bytes of its link-layer header: 0 for a frame of an interface
    /// with none, whose bytes start with the IP header.
    pub l2: usize,
    /// Its protocol (`ETH_P_*`), for one with no link layer to say it.
    pub proto: u16,
    /// `PACKET_HOST` or `PACKET_OUTGOING`.
    pub pkttype: u8,
    /// `sll_hatype`, 0 to let the address say.
    pub hatype: u16,
    /// The interface, as Linux numbers them; 0 when nobody can say.
    pub on: u32,
}

impl FrameMeta {
    /// An Ethernet frame that arrived on `on`.
    pub fn ethernet(on: u32, pkttype: u8) -> Self {
        FrameMeta {
            l2: usize::MAX,
            proto: 0,
            pkttype,
            hatype: 0,
            on,
        }
    }
}

/// A frame on a socket's queue, with what it is told of it.
#[derive(Clone, Debug)]
struct QueuedFrame {
    frame: PacketFrame,
    meta: FrameMeta,
    /// When it was put on the queue, as the wall clock says it
    /// (`SIOCGSTAMP`).
    at: crate::time::TimeSpec,
}

#[cfg(test)]
impl QueuedFrame {
    /// An Ethernet frame that arrived on no interface in particular.
    fn test(frame: PacketFrame) -> Self {
        QueuedFrame {
            frame,
            meta: FrameMeta::ethernet(0, PACKET_HOST),
            at: crate::time::TimeSpec::default(),
        }
    }
}

lazy_static! {
    static ref PACKET_SOCKETS: Mutex<Vec<Weak<PacketSocketInner>>> = Mutex::new(Vec::new());
}

/// Whether any `AF_PACKET` socket is open to be handed a frame.
pub fn has_packet_sockets() -> bool {
    PACKET_SOCKETS.lock().iter().any(|w| w.strong_count() > 0)
}

fn purge_dead_sockets(sockets: &mut Vec<Weak<PacketSocketInner>>) {
    sockets.retain(|w| w.strong_count() > 0);
}

fn unregister_inner(inner: &Arc<PacketSocketInner>) {
    let inner_ptr = Arc::as_ptr(inner);
    let left = {
        let mut sockets = PACKET_SOCKETS.lock();
        sockets.retain(|weak| {
            weak.upgrade()
                .map(|arc| !core::ptr::eq(Arc::as_ptr(&arc), inner_ptr))
                .unwrap_or(false)
        });
        sockets.iter().any(|w| w.strong_count() > 0)
    };
    if !left {
        // Nobody listens any more: the stack that has the card stops
        // saying its frames, and goes back to paying nothing for them.
        crate::net::user_stack::tap(false);
    }
}

fn register_fd(inner: &Arc<PacketSocketInner>, state: &Arc<PacketSocketState>) {
    let mut fds = inner.fds.lock();
    fds.push(Arc::downgrade(state));
    fds.retain(|w| w.strong_count() > 0);
}

fn wake_readers(inner: &PacketSocketInner) {
    inner.bus.lock().set(crate::sync::Event::READABLE);
    let mut fds = inner.fds.lock();
    fds.retain(|w| {
        if let Some(s) = w.upgrade() {
            s.base.signal_set(Signal::READABLE);
            true
        } else {
            false
        }
    });
}

/// The longest frame kept for the sockets: an IP packet as long as one
/// can be, with a VLAN-tagged header. A TUN card with a bigger MTU than
/// Ethernet's carries frames past 1518 bytes, which Linux hands over
/// whole.
const MAX_FRAME_COPY: usize = 18 + 65535;

/// Bytes of L2 header (14, or 18 with 802.1Q) and EtherType.
///
pub(crate) fn eth_l2_header_len(frame: &[u8]) -> Option<(usize, u16)> {
    if frame.len() < 14 {
        return None;
    }
    let et = u16::from_be_bytes([frame[12], frame[13]]);
    if et == 0x8100 {
        if frame.len() < 18 {
            return None;
        }
        Some((18, u16::from_be_bytes([frame[16], frame[17]])))
    } else {
        Some((14, et))
    }
}

/// SOCK_DGRAM AF_PACKET delivers a bare IPv4 datagram. udhcpc's get_raw_packet()
/// requires `read_len - iphdr_len == udp.len` exactly — IP padding after the UDP
/// segment must not be included (Linux trims to the UDP length for this path).
fn ipv4_datagram_from_eth_frame(frame: &[u8]) -> Option<&[u8]> {
    let (l2, et) = eth_l2_header_len(frame)?;
    if et != 0x0800 || frame.len() < l2 + 20 {
        return None;
    }
    let ihl = ((frame[l2] & 0x0f) as usize) * 4;
    if ihl < 20 || frame.len() < l2 + ihl {
        return None;
    }
    let ip_tot = u16::from_be_bytes([frame[l2 + 2], frame[l2 + 3]]) as usize;
    if ip_tot < ihl || l2 + ip_tot > frame.len() {
        return None;
    }
    let mut end = l2 + ip_tot;
    if frame[l2 + 9] == 17 && frame.len() >= l2 + ihl + 8 {
        let udp_len = u16::from_be_bytes([frame[l2 + ihl + 4], frame[l2 + ihl + 5]]) as usize;
        if (8..=ip_tot.saturating_sub(ihl)).contains(&udp_len) {
            end = l2 + ihl + udp_len;
        }
    }
    Some(&frame[l2..end])
}

fn frame_ethertype(packet: &[u8]) -> Option<u16> {
    eth_l2_header_len(packet).map(|(_, et)| et)
}

fn frame_arc(packet: &[u8]) -> Option<PacketFrame> {
    let n = packet.len().min(MAX_FRAME_COPY);
    if n == 0 {
        return None;
    }
    let mut buf = Vec::with_capacity(n);
    buf.extend_from_slice(&packet[..n]);
    Some(Arc::from(buf.into_boxed_slice()))
}

/// Dispatches a received packet to all registered AF_PACKET sockets.
///
/// Do not call `intr_on()`/`intr_off()` here: `lock::Mutex` already uses
/// `push_off`/`pop_off` on a per-CPU `RefCell`. Re-enabling IRQs while a
/// mutex guard is held breaks that nesting and panics with "RefCell already borrowed".
pub fn push_packet(packet: &[u8]) {
    deliver_tapped_frame(packet, 0);
}

/// One frame the card of a stack that runs as a process received, for
/// the `AF_PACKET` sockets of this machine and for nothing else.
///
/// The frames of such a card come as a message of the protocol between
/// the kernel and the stack (`TAP`, `FRAMES`), and the network they are
/// of is the stack's: the kernel keeps no neighbour of that card, routes
/// nothing on it and answers nothing on it, so unlike [`push_packet`]
/// this teaches the caches nothing and takes no router's word. It is
/// only what a program that listens on the interface hears.
///
/// `on` is the interface the frame arrived on, as Linux numbers them, or
/// 0 where nobody can say: a socket bound to another interface does not
/// hear it, and one bound to none hears every card's.
pub fn deliver_tapped_frame(packet: &[u8], on: u32) {
    deliver_frame(packet, FrameMeta::ethernet(on, PACKET_HOST));
}

/// A frame of an interface with no link layer (a TUN device), its bytes
/// an IP packet: `outgoing` when this machine sent it.
pub fn deliver_ip_packet(packet: &[u8], on: u32, outgoing: bool) {
    let proto = match packet.first().map(|b| b >> 4) {
        Some(6) => 0x86dd,
        _ => 0x0800,
    };
    deliver_frame(
        packet,
        FrameMeta {
            l2: 0,
            proto,
            pkttype: if outgoing {
                PACKET_OUTGOING
            } else {
                PACKET_HOST
            },
            hatype: ARPHRD_NONE,
            on,
        },
    );
}

/// [`deliver_tapped_frame`], for a frame `meta` says more of.
pub fn deliver_frame(packet: &[u8], meta: FrameMeta) {
    let on = meta.on;
    let mut sockets = PACKET_SOCKETS.lock();
    if !sockets.iter().any(|w| w.strong_count() > 0) {
        purge_dead_sockets(&mut sockets);
        return;
    }
    let mut to_remove = Vec::new();
    let mut shared: Option<PacketFrame> = None;
    let mut at = crate::time::TimeSpec::default();
    let ethertype = if meta.l2 == 0 {
        Some(meta.proto)
    } else {
        frame_ethertype(packet)
    };

    for (i, weak) in sockets.iter().enumerate() {
        if let Some(inner) = weak.upgrade() {
            let bound = *inner.ifindex.lock();
            if on != 0 && bound != 0 && bound != on {
                continue;
            }
            let protocol = *inner.protocol.lock();
            if let Some(et) = ethertype {
                if protocol != 0 && protocol != 0x0003 && protocol != et {
                    continue;
                }

                // `PACKET_IGNORE_OUTGOING`: what this machine sent is not
                // heard.
                if meta.pkttype == 4 && inner.opts.lock().ignores_outgoing() {
                    continue;
                }
                let mut queue = inner.packet_queue.lock();
                let full = queue.len() >= PACKET_QUEUE_MAX;
                if full {
                    queue.pop_front();
                }
                inner.opts.lock().count(full);
                if shared.is_none() {
                    shared = frame_arc(packet);
                    at = crate::time::TimeSpec::now();
                }
                if let Some(arc) = &shared {
                    queue.push_back(QueuedFrame {
                        frame: Arc::clone(arc),
                        meta,
                        at,
                    });
                }
                drop(queue);
                wake_readers(&inner);
            }
        } else {
            to_remove.push(i);
        }
    }

    for i in to_remove.into_iter().rev() {
        sockets.swap_remove(i);
    }
    purge_dead_sockets(&mut sockets);
}

/// How many times a frame is offered to the card before `sendto` gives up.
///
/// Only a card that says "no room right now" is worth asking again: the ring
/// drains on its own and the frame goes out on the next try. Every other
/// refusal is the same refusal however many times it is made.
const TX_TRIES: usize = 16;

/// What a card's refusal of a frame means to `sendto(2)`.
///
/// Every refusal used to come back as `EAGAIN`. A frame the card will NEVER
/// take then looked to the program exactly like a momentarily full ring, so
/// `udhcpc6` --- which sends its SOLICIT through `AF_PACKET`/`SOCK_DGRAM`,
/// building the IPv6 and UDP headers itself --- printed "sendto: Resource
/// temporarily unavailable" and tried again for ever, with nothing anywhere
/// saying what the card had actually answered. `packet_sendmsg` tells the
/// cases apart (`EMSGSIZE` for a frame over the device's ceiling, `ENETDOWN`
/// for an interface that is not carrying, `EOPNOTSUPP` for a device with no
/// transmit path), and so does this.
fn tx_error(dev: &(dyn NetScheme + Send + Sync), e: zcore_drivers::DeviceError) -> LxError {
    use zcore_drivers::DeviceError::*;
    match e {
        // A frame the card cannot hold: asking again changes nothing.
        InvalidParam | BufferTooSmall => LxError::EMSGSIZE,
        // A device that does not transmit at all (a card the stack process
        // shows for an interface it drives itself).
        NotSupported => LxError::EOPNOTSUPP,
        // No room on the ring, with the link up: the one answer that means
        // "try again", and the one `EAGAIN` is for.
        NotReady if dev.link_carrier_up() => LxError::EAGAIN,
        // The card is not carrying: `packet_sendmsg` answers `ENETDOWN` for
        // an interface a frame cannot leave by, instead of telling the
        // program to try again on a link that is not there.
        NotReady => LxError::ENETDOWN,
        _ => LxError::EIO,
    }
}

/// Hand one whole Ethernet frame to the card, as `dev_queue_xmit` does.
///
/// Says in the log what was refused and why when the frame does not go out:
/// a driver's `klog_warn!` never reaches the serial line, so a card refusing
/// every frame was until now visible only as an errno in the program.
fn put_on_the_wire(dev: &(dyn NetScheme + Send + Sync), frame: &[u8]) -> LxResult<()> {
    let mut refused = zcore_drivers::DeviceError::NotReady;
    for _ in 0..TX_TRIES {
        match dev.send(frame) {
            Ok(_) => {
                kernel_hal::deferred_job::drain_deferred_jobs();
                return Ok(());
            }
            Err(e) => {
                refused = e;
                kernel_hal::deferred_job::drain_deferred_jobs();
                // Only a full ring is worth offering the same frame again.
                if !matches!(e, zcore_drivers::DeviceError::NotReady) {
                    break;
                }
            }
        }
    }
    let err = tx_error(dev, refused);
    warn!(
        "AF_PACKET: {} refused a {}-byte frame ({:?}); carrier={} -> {:?}",
        dev.get_ifname(),
        frame.len(),
        refused,
        dev.link_carrier_up(),
        err
    );
    Err(err)
}

pub struct PacketSocketState {
    base: KObjectBase,
    inner: Arc<PacketSocketInner>,
    /// Last recvmsg flags (`MSG_TRUNC`, …); cleared by [`Socket::take_msg_flags`].
    /// Per-fd (not on the shared queue) so dup'd descriptors keep their own.
    last_msg_flags: Mutex<i32>,
    /// When the frame last read arrived (`SIOCGSTAMP`): none before the
    /// first.
    last_stamp: Mutex<Option<crate::time::TimeSpec>>,
}

#[derive(Debug)]
struct PacketSocketInner {
    flags: Mutex<OpenFlags>,
    ifindex: Mutex<u32>,
    socket_type: SocketType,
    protocol: Mutex<u16>,
    packet_queue: Mutex<VecDeque<QueuedFrame>>,
    /// All file descriptors sharing this queue (original + dup).
    fds: Mutex<Vec<Weak<PacketSocketState>>>,
    /// Its `SOL_PACKET` options.
    opts: Mutex<opts::PacketOpts>,
    /// `READABLE` while the queue holds a frame: what a blocking read
    /// waits on, so a frame is read when it comes, not at the next look.
    bus: Arc<Mutex<crate::sync::EventBus>>,
}

impl PacketSocketState {
    pub fn new(socket_type: SocketType, protocol: u16) -> LxResult<Arc<Self>> {
        let mut registry = PACKET_SOCKETS.lock();
        purge_dead_sockets(&mut registry);
        if registry.iter().filter(|w| w.strong_count() > 0).count() >= MAX_PACKET_SOCKETS {
            return Err(LxError::ENOMEM);
        }

        let inner = Arc::new(PacketSocketInner {
            flags: Mutex::new(OpenFlags::RDWR),
            ifindex: Mutex::new(0),
            socket_type,
            protocol: Mutex::new(protocol),
            packet_queue: Mutex::new(VecDeque::new()),
            fds: Mutex::new(Vec::new()),
            opts: Mutex::new(opts::PacketOpts::default()),
            bus: crate::sync::EventBus::new(),
        });
        let state = Arc::new(Self {
            base: KObjectBase::with_signal(Signal::WRITABLE),
            inner: inner.clone(),
            last_msg_flags: Mutex::new(0),
            last_stamp: Mutex::new(None),
        });
        register_fd(&inner, &state);
        let first = !registry.iter().any(|w| w.strong_count() > 0);
        registry.push(Arc::downgrade(&inner));
        drop(registry);
        if first {
            // On a boot where the card is a stack process's, its frames
            // reach this machine only while somebody listens, and this
            // is the first who does.
            crate::net::user_stack::tap(true);
        }
        Ok(state)
    }
}

impl Drop for PacketSocketState {
    fn drop(&mut self) {
        if Arc::strong_count(&self.inner) == 1 {
            unregister_inner(&self.inner);
        }
    }
}

#[async_trait]
impl Socket for PacketSocketState {
    async fn read(&self, data: &mut [u8]) -> (SysResult, Endpoint) {
        let mut endpoint =
            Endpoint::LinkLevel(LinkLevelEndpoint::new(*self.inner.ifindex.lock() as usize));
        let non_block = self.inner.flags.lock().contains(OpenFlags::NON_BLOCK);

        loop {
            // What an interrupt left to be done puts frames on the queue:
            // it is done before the queue is looked at.
            kernel_hal::deferred_job::drain_deferred_jobs();

            let pkt = self.inner.packet_queue.lock().pop_front();
            if let Some(QueuedFrame {
                frame: internal_buf,
                meta,
                at,
            }) = pkt
            {
                *self.last_stamp.lock() = Some(at);
                let n = internal_buf.len();
                if let Endpoint::LinkLevel(ref mut ll) = endpoint {
                    ll.pkttype = meta.pkttype;
                    ll.hatype = meta.hatype;
                    if meta.on != 0 {
                        ll.interface_index = meta.on as usize;
                    }
                }
                if meta.l2 == 0 {
                    // No link layer: the bytes are the IP packet, for a
                    // raw socket as for a datagram one.
                    if let Endpoint::LinkLevel(ref mut ll) = endpoint {
                        ll.protocol = meta.proto;
                        ll.halen = 0;
                    }
                    let copy_len = n.min(data.len());
                    data[..copy_len].copy_from_slice(&internal_buf[..copy_len]);
                    *self.last_msg_flags.lock() = if n > data.len() { 0x20 } else { 0 };
                    if self.inner.packet_queue.lock().is_empty() {
                        self.base.signal_clear(Signal::READABLE);
                    }
                    return (Ok(copy_len), endpoint);
                }
                if let Some((_, et)) = eth_l2_header_len(&internal_buf[..n]) {
                    if let Endpoint::LinkLevel(ref mut ll) = endpoint {
                        ll.addr[..6].copy_from_slice(&internal_buf[6..12]);
                        ll.halen = 6;
                        ll.protocol = et;
                    }
                }
                let payload = if self.inner.socket_type == SocketType::SOCK_DGRAM {
                    ipv4_datagram_from_eth_frame(&internal_buf[..n]).unwrap_or_else(|| {
                        // Everything that is not IPv4 (IPv6, ARP...) is handed
                        // over from the end of its own L2 header, which on a
                        // VLAN-tagged link is 18 bytes and not 14: the fixed
                        // 14 left four bytes of the tag at the head of every
                        // datagram. `eth_l2_header_len` is the one answer the
                        // whole file uses for this.
                        let l2 = eth_l2_header_len(&internal_buf[..n]).map_or(14, |(at, _)| at);
                        if n > l2 {
                            &internal_buf[l2..n]
                        } else {
                            &internal_buf[..0]
                        }
                    })
                } else {
                    &internal_buf[..n]
                };
                let actual_len = payload.len();
                let copy_len = actual_len.min(data.len());
                data[..copy_len].copy_from_slice(&payload[..copy_len]);
                // Datagram truncation: remainder is discarded; report MSG_TRUNC
                // so recvmsg sees the cut (same bit UDP/netlink already set).
                *self.last_msg_flags.lock() = if actual_len > data.len() { 0x20 } else { 0 };

                if self.inner.packet_queue.lock().is_empty() {
                    self.base.signal_clear(Signal::READABLE);
                }

                // Return the number of bytes actually copied, NOT the full frame
                // length. The syscall layer slices the caller's buffer by the
                // returned count (`&data[..n]`); returning `actual_len` when the
                // frame is larger than the user buffer slices out of bounds and
                // panics the kernel (every other socket type returns copy_len).
                return (Ok(copy_len), endpoint);
            }

            if non_block {
                return (Err(LxError::EAGAIN), endpoint);
            }
            // A signal ends the wait (`EINTR`), as it does on every other
            // socket: `arping` counts its seconds with `SIGALRM` while it
            // waits here, and never left when nobody answered.
            if let Err(e) = crate::process::check_signals() {
                return (Err(e), endpoint);
            }

            // Drain deferred jobs (IRQ -> iface.poll -> push_packet), then
            // wait for a frame, looking again at least every 5 ms: on real
            // hardware the NIC IRQ enqueues a deferred_job that only a
            // drain turns into a frame. The wait used to be those 5 ms
            // whatever came: packetdrill read what the stack sent 5 ms
            // late, and the stack's loss probe went before its ACK.
            kernel_hal::deferred_job::drain_deferred_jobs();
            let bus = self.inner.bus.clone();
            {
                let queue = self.inner.packet_queue.lock();
                if !queue.is_empty() {
                    continue;
                }
                bus.lock().clear(crate::sync::Event::READABLE);
            }
            let look = kernel_hal::timer::timer_now() + core::time::Duration::from_millis(5);
            match crate::sync::wait_for_event_until(bus, crate::sync::Event::READABLE, Some(look))
                .await
            {
                Ok(_) | Err(LxError::EAGAIN) => {}
                Err(e) => return (Err(e), endpoint),
            }
        }
    }
    fn write(&self, data: &[u8], sendto_endpoint: Option<Endpoint>) -> SysResult {
        let ifindex = *self.inner.ifindex.lock();
        let dev = if ifindex > 0 {
            crate::net::iface_by_linux_ifindex(ifindex)?
        } else {
            crate::net::netdev_for_ipv4(zcore_drivers::wire::Ipv4Address::UNSPECIFIED).or_else(
                |_| {
                    get_net_device()
                        .into_iter()
                        .find(|n| !n.is_loopback())
                        .ok_or(LxError::ENODEV)
                },
            )?
        };

        if self.inner.socket_type == SocketType::SOCK_DGRAM {
            if let Some(Endpoint::LinkLevel(ll)) = sendto_endpoint {
                if data.len() + 14 > ETH_FRAME_MAX {
                    return Err(LxError::EINVAL);
                }
                let mut buf = [0u8; ETH_FRAME_MAX];
                // Ethernet minimum without FCS is 60 bytes; some NICs/bridges
                // drop shorter frames (DHCP DISCOVER is well above this, ARP
                // and tiny UDP are not).
                let frame_len = (data.len() + 14).max(60);
                buf[..6].copy_from_slice(&ll.addr[..6]);
                buf[6..12].copy_from_slice(dev.get_mac().as_bytes());
                let protocol_raw = if ll.protocol != 0 {
                    ll.protocol
                } else {
                    *self.inner.protocol.lock()
                };
                // SOCK_DGRAM with protocol 0 / ETH_P_ALL still carries an IP
                // datagram; ethertype 0x0000 is dropped on the wire.
                let protocol = if protocol_raw == 0 || protocol_raw == 0x0003 {
                    0x0800
                } else {
                    protocol_raw
                };
                buf[12..14].copy_from_slice(&protocol.to_be_bytes());
                buf[14..14 + data.len()].copy_from_slice(data);
                return put_on_the_wire(dev.as_ref(), &buf[..frame_len]).map(|()| data.len());
            }
            // If no endpoint, we can't send SOCK_DGRAM (no destination MAC).
            return Err(LxError::EINVAL);
        }

        let mut raw = [0u8; ETH_FRAME_MAX];
        let send_buf: &[u8] = if data.len() < 60 && data.len() <= ETH_FRAME_MAX {
            raw[..data.len()].copy_from_slice(data);
            &raw[..60]
        } else {
            data
        };
        put_on_the_wire(dev.as_ref(), send_buf).map(|()| data.len())
    }

    async fn connect(&self, _endpoint: Endpoint) -> SysResult {
        // AF_PACKET has no connect(2); `EOPNOTSUPP` matches Linux
        // `packet_ops`. `EINVAL` made probes think the address was wrong.
        Err(LxError::EOPNOTSUPP)
    }

    fn listen(&self) -> SysResult {
        Err(LxError::EOPNOTSUPP)
    }

    async fn accept(&self) -> LxResult<(Arc<dyn FileLike>, Endpoint)> {
        Err(LxError::EOPNOTSUPP)
    }

    fn shutdown(&self, howto: usize) -> SysResult {
        // `__sys_shutdown` validates `howto` first; then packet has no
        // shutdown op (`sock_no_shutdown` → `EOPNOTSUPP`).
        let _ = shutdown_sides(howto)?;
        Err(LxError::EOPNOTSUPP)
    }

    fn bind(&self, endpoint: Endpoint) -> SysResult {
        if let Endpoint::LinkLevel(ll) = endpoint {
            *self.inner.ifindex.lock() = ll.interface_index as u32;
            let proto = ll.protocol;
            *self.inner.protocol.lock() = proto;
            info!(
                "PacketSocket: bound to ifindex {}, proto (host)={:#x}",
                ll.interface_index, proto
            );
            Ok(0)
        } else {
            Err(LxError::EINVAL)
        }
    }

    /// `packet_getname`: the interface the socket is bound to, with its
    /// protocol and its hardware address. It used to say the index and
    /// nothing else, and `arping`, which asks the socket what its
    /// interface's address is, answered "interface eth0 is not ARPable
    /// (no ll address)" and sent nothing.
    fn endpoint(&self) -> Option<Endpoint> {
        let ifindex = *self.inner.ifindex.lock();
        let mut ll = LinkLevelEndpoint::new(ifindex as usize);
        ll.protocol = *self.inner.protocol.lock();
        if let Ok(dev) = crate::net::iface_by_linux_ifindex(ifindex) {
            if !dev.is_loopback() {
                ll.addr[..6].copy_from_slice(dev.get_mac().as_bytes());
                ll.halen = 6;
            }
        }
        Some(Endpoint::LinkLevel(ll))
    }

    fn remote_endpoint(&self) -> Option<Endpoint> {
        None
    }

    fn poll(&self, _events: PollEvents) -> (bool, bool, bool) {
        kernel_hal::deferred_job::drain_deferred_jobs();
        let ifindex = *self.inner.ifindex.lock();
        let readable = !self.inner.packet_queue.lock().is_empty();
        let dev = if ifindex > 0 {
            crate::net::iface_by_linux_ifindex(ifindex).ok()
        } else {
            get_net_device().into_iter().find(|n| !n.is_loopback())
        };
        let writable = dev.as_ref().is_some_and(|d| d.can_send());
        (readable, writable, false)
    }

    fn ioctl(&self, request: usize, arg1: usize, arg2: usize, arg3: usize) -> SysResult {
        trace!(
            "PacketSocket: ioctl request={:#x}, arg1={:#x}",
            request,
            arg1
        );
        // When the frame last read arrived: as a timeval, and as a
        // timespec.
        const SIOCGSTAMP: usize = 0x8906;
        const SIOCGSTAMPNS: usize = 0x8907;
        if request == SIOCGSTAMP || request == SIOCGSTAMPNS {
            let at = (*self.last_stamp.lock()).ok_or(LxError::ENOENT)?;
            let words = if request == SIOCGSTAMP {
                [at.sec as u64, (at.nsec / 1000) as u64]
            } else {
                [at.sec as u64, at.nsec as u64]
            };
            kernel_hal::user::UserOutPtr::<[u64; 2]>::from(arg1).write(words)?;
            return Ok(0);
        }
        handle_net_ioctl(request, arg1, arg2, arg3, false)
    }

    fn socket_type(&self) -> Option<SocketType> {
        Some(self.inner.socket_type)
    }

    fn so_domain(&self) -> Option<u32> {
        Some(crate::net::Domain::AF_PACKET as u32)
    }

    fn so_protocol(&self) -> Option<u32> {
        // Ethertype stored at create/bind (host order in our state).
        Some(*self.inner.protocol.lock() as u32)
    }

    fn take_msg_flags(&self) -> i32 {
        core::mem::replace(&mut *self.last_msg_flags.lock(), 0)
    }

    fn setsockopt(&self, level: usize, opt: usize, data: &[u8]) -> SysResult {
        if level == SOL_PACKET {
            let raw = self.inner.socket_type == SocketType::SOCK_RAW;
            if self.inner.opts.lock().set(opt, data, raw)? {
                return Ok(0);
            }
        }
        crate::net::setsockopt_unstored(self, level, opt, data)
    }

    fn getsockopt_packet(&self, opt: usize, input: &[u8]) -> LxResult<Vec<u8>> {
        self.inner.opts.lock().get(opt, input)
    }
}

zircon_object::impl_kobject!(PacketSocketState);

#[async_trait]
impl FileLike for PacketSocketState {
    /// A socket reports `S_IFSOCK` to `fstat(2)`, as on Linux.
    fn metadata(&self) -> LxResult<rcore_fs::vfs::Metadata> {
        Ok(crate::fs::anon_metadata(
            rcore_fs::vfs::FileType::Socket,
            self.id() as usize,
        ))
    }

    fn flags(&self) -> OpenFlags {
        *self.inner.flags.lock()
    }

    fn set_flags(&self, f: OpenFlags) -> LxResult {
        self.inner.flags.lock().take_settable(f);
        Ok(())
    }

    async fn read(&self, buf: &mut [u8]) -> LxResult<usize> {
        Socket::read(self, buf).await.0
    }

    async fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> LxResult<usize> {
        Err(LxError::ESPIPE)
    }

    fn write(&self, buf: &[u8]) -> LxResult<usize> {
        Socket::write(self, buf, None)
    }

    fn poll(&self, events: PollEvents) -> LxResult<PollStatus> {
        let (read, write, error) = Socket::poll(self, events);
        Ok(PollStatus {
            read,
            write,
            error,
            hangup: false,
        })
    }

    async fn async_poll(&self, events: PollEvents) -> LxResult<PollStatus> {
        // Fast path: drain deferred jobs so any IRQ-enqueued packets are visible.
        kernel_hal::deferred_job::drain_deferred_jobs();
        let (read, write, error) = Socket::poll(self, events);

        // If the caller is waiting for readability (e.g. select/epoll in udhcpc)
        // and the queue is currently empty, sleep briefly and re-poll.
        // Without this, select() returns immediately with read=false every 5 ms
        // (from the executor tick), burning CPU and missing DHCPOFFER/DHCPACK
        // windows on slow links. `wants_read` (not `contains(IN)`): interest
        // of RDNORM alone is still a readability wait — same trap tcp/udp/
        // icmp/unix already fixed.
        if events.wants_read() && !read && !error {
            let bus = self.inner.bus.clone();
            {
                let queue = self.inner.packet_queue.lock();
                if queue.is_empty() {
                    bus.lock().clear(crate::sync::Event::READABLE);
                }
            }
            let look = kernel_hal::timer::timer_now() + core::time::Duration::from_millis(5);
            let _ =
                crate::sync::wait_for_event_until(bus, crate::sync::Event::READABLE, Some(look))
                    .await;
            kernel_hal::deferred_job::drain_deferred_jobs();
            let (read2, write2, error2) = Socket::poll(self, events);
            return Ok(PollStatus {
                read: read2,
                write: write2,
                error: error2,
                hangup: false,
            });
        }
        Ok(PollStatus {
            read,
            write,
            error,
            hangup: false,
        })
    }

    fn ioctl(&self, request: usize, arg1: usize, arg2: usize, arg3: usize) -> LxResult<usize> {
        Socket::ioctl(self, request, arg1, arg2, arg3)
    }

    /// `FIONREAD`/`SIOCINQ`: size of the next queued frame (0 if empty).
    /// Without this the ioctl fell through to ENOTTY, same as TCP/UDP before
    /// they answered.
    fn readable_bytes(&self) -> Option<usize> {
        Some(
            self.inner
                .packet_queue
                .lock()
                .front()
                .map(|f| f.frame.len())
                .unwrap_or(0),
        )
    }

    fn as_socket(&self) -> LxResult<&dyn Socket> {
        Ok(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ipv4_udp_frame(ip_tot: u16, udp_len: u16, pad: usize) -> alloc::vec::Vec<u8> {
        let mut f = alloc::vec![0u8; 14 + ip_tot as usize + pad];
        f[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
        f[14] = 0x45; // v4, IHL=5
        f[16..18].copy_from_slice(&ip_tot.to_be_bytes());
        f[23] = 17; // UDP
        f[34..36].copy_from_slice(&udp_len.to_be_bytes());
        f
    }

    #[test]
    fn ipv4_datagram_trims_ethernet_padding_to_udp_length() {
        // 20 byte IP + 8 byte UDP, plus 18 bytes of Ethernet padding (FCS-like).
        let frame = ipv4_udp_frame(28, 8, 18);
        let dgram = ipv4_datagram_from_eth_frame(&frame).expect("ipv4");
        assert_eq!(dgram.len(), 28);
    }

    /// A frame longer than Ethernet's (a TUN card with MTU 1520) is kept
    /// whole, as Linux delivers it.
    #[test]
    fn a_frame_longer_than_ethernets_is_kept_whole() {
        let frame = alloc::vec![7u8; 14 + 1520];
        assert_eq!(frame_arc(&frame).unwrap().len(), 14 + 1520);
    }

    #[test]
    fn ipv4_datagram_rejects_non_ip() {
        let mut frame = alloc::vec![0u8; 60];
        frame[12..14].copy_from_slice(&0x0806u16.to_be_bytes()); // ARP
        assert!(ipv4_datagram_from_eth_frame(&frame).is_none());
    }

    #[test]
    fn eth_l2_header_len_vlan() {
        let mut frame = alloc::vec![0u8; 18];
        frame[12..14].copy_from_slice(&0x8100u16.to_be_bytes());
        frame[16..18].copy_from_slice(&0x0800u16.to_be_bytes());
        assert_eq!(eth_l2_header_len(&frame), Some((18, 0x0800)));
        assert_eq!(eth_l2_header_len(&frame[..14]), None);
    }

    /// A `SOCK_DGRAM` read hands over the datagram, not the tail of the L2
    /// header: on a VLAN-tagged link the datagram starts at 18, not at 14.
    #[async_std::test]
    async fn a_vlan_tagged_datagram_starts_after_the_whole_l2_header() {
        let s = PacketSocketState::new(SocketType::SOCK_DGRAM, 0x86DD).unwrap();
        FileLike::set_flags(&*s, OpenFlags::RDWR | OpenFlags::NON_BLOCK).unwrap();
        let mut f = alloc::vec![0u8; 18 + 8];
        f[12..14].copy_from_slice(&0x8100u16.to_be_bytes()); // 802.1Q
        f[16..18].copy_from_slice(&0x86DDu16.to_be_bytes()); // IPv6 inside
        f[18..].copy_from_slice(&[0x60, 1, 2, 3, 4, 5, 6, 7]);
        s.inner
            .packet_queue
            .lock()
            .push_back(QueuedFrame::test(Arc::from(f.into_boxed_slice())));
        let mut buf = [0u8; 16];
        let (n, _) = Socket::read(&*s, &mut buf).await;
        assert_eq!(n, Ok(8));
        assert_eq!(&buf[..8], &[0x60, 1, 2, 3, 4, 5, 6, 7]);
    }

    /// A frame said to have arrived on one interface is heard by the
    /// sockets bound to it and by the ones bound to none, and not by one
    /// bound to another: a DHCP client on `eth1` does not take the offer
    /// made on `eth0`.
    #[test]
    fn a_frame_is_heard_on_the_interface_it_arrived_on() {
        let _lock = crate::net::NET_TEST_LOCK.lock();
        // A protocol nothing else in these tests listens for.
        const PROTOCOL: u16 = 0x88b5;
        let socket = |bound: u32| {
            let s = PacketSocketState::new(SocketType::SOCK_RAW, PROTOCOL).unwrap();
            *s.inner.ifindex.lock() = bound;
            s
        };
        let (any, second, third) = (socket(0), socket(2), socket(3));
        let heard = |s: &Arc<PacketSocketState>| s.inner.packet_queue.lock().len();
        let mut frame = alloc::vec![0u8; 60];
        frame[12..14].copy_from_slice(&PROTOCOL.to_be_bytes());

        deliver_tapped_frame(&frame, 2);
        assert_eq!((heard(&any), heard(&second), heard(&third)), (1, 1, 0));
        deliver_tapped_frame(&frame, 3);
        assert_eq!((heard(&any), heard(&second), heard(&third)), (2, 1, 1));
        // Where nobody can say which, it is everyone's, as before.
        deliver_tapped_frame(&frame, 0);
        assert_eq!((heard(&any), heard(&second), heard(&third)), (3, 2, 2));
    }

    /// A card that refuses frames: it answers `refusal` to every send and
    /// says whether it is carrying.
    struct RefusingCard {
        refusal: zcore_drivers::DeviceError,
        carrier: bool,
        tries: core::sync::atomic::AtomicUsize,
    }

    impl RefusingCard {
        fn new(refusal: zcore_drivers::DeviceError, carrier: bool) -> Self {
            Self {
                refusal,
                carrier,
                tries: core::sync::atomic::AtomicUsize::new(0),
            }
        }
        fn tries(&self) -> usize {
            self.tries.load(core::sync::atomic::Ordering::SeqCst)
        }
    }

    impl zcore_drivers::scheme::Scheme for RefusingCard {
        fn name(&self) -> &str {
            "refusing-card"
        }
    }

    impl NetScheme for RefusingCard {
        fn recv(&self, _buf: &mut [u8]) -> zcore_drivers::DeviceResult<usize> {
            Err(zcore_drivers::DeviceError::NotReady)
        }
        fn send(&self, _buf: &[u8]) -> zcore_drivers::DeviceResult<usize> {
            self.tries
                .fetch_add(1, core::sync::atomic::Ordering::SeqCst);
            Err(self.refusal)
        }
        fn link_carrier_up(&self) -> bool {
            self.carrier
        }
        fn get_mac(&self) -> EthernetAddress {
            EthernetAddress([0x02, 0, 0, 0, 0, 1])
        }
        fn ifname(&self) -> &str {
            "eth0"
        }
        fn is_loopback(&self) -> bool {
            false
        }
        fn get_ifname(&self) -> alloc::string::String {
            alloc::string::String::from("eth0")
        }
        fn get_ip_address(&self) -> Vec<zcore_drivers::wire::IpCidr> {
            Vec::new()
        }
        fn poll(&self) -> zcore_drivers::DeviceResult {
            Ok(())
        }
    }

    /// A full ring on a live link is the one refusal worth trying again, and
    /// the only one that is `EAGAIN`.
    #[test]
    fn a_full_ring_is_tried_again_and_is_eagain() {
        let card = RefusingCard::new(zcore_drivers::DeviceError::NotReady, true);
        assert_eq!(put_on_the_wire(&card, &[0u8; 60]), Err(LxError::EAGAIN));
        assert_eq!(card.tries(), TX_TRIES);
    }

    /// With no carrier the frame cannot leave by that interface at all:
    /// `ENETDOWN`, not "try again" --- which is what `udhcpc6` was told, and
    /// why it kept printing "Resource temporarily unavailable" for ever.
    #[test]
    fn a_card_with_no_carrier_is_enetdown() {
        let card = RefusingCard::new(zcore_drivers::DeviceError::NotReady, false);
        assert_eq!(put_on_the_wire(&card, &[0u8; 60]), Err(LxError::ENETDOWN));
    }

    /// A refusal that will never change is made once, not sixteen times.
    #[test]
    fn a_refusal_that_cannot_change_is_not_repeated() {
        for (refusal, want) in [
            (zcore_drivers::DeviceError::InvalidParam, LxError::EMSGSIZE),
            (
                zcore_drivers::DeviceError::BufferTooSmall,
                LxError::EMSGSIZE,
            ),
            (
                zcore_drivers::DeviceError::NotSupported,
                LxError::EOPNOTSUPP,
            ),
            (zcore_drivers::DeviceError::IoError, LxError::EIO),
        ] {
            let card = RefusingCard::new(refusal, true);
            assert_eq!(
                put_on_the_wire(&card, &[0u8; 60]),
                Err(want),
                "{:?}",
                refusal
            );
            assert_eq!(card.tries(), 1, "{:?}", refusal);
        }
    }

    /// Idle AF_PACKET must answer `FIONREAD` with 0, not fall through to ENOTTY.
    #[test]
    fn an_idle_packet_socket_reports_zero_bytes_readable() {
        let s = PacketSocketState::new(SocketType::SOCK_RAW, 0x0800).unwrap();
        assert_eq!(FileLike::readable_bytes(&*s), Some(0));
    }

    /// A short recv on a queued frame must set `MSG_TRUNC` (0x20).
    #[async_std::test]
    async fn a_short_packet_read_reports_msg_trunc() {
        let s = PacketSocketState::new(SocketType::SOCK_RAW, 0x0800).unwrap();
        FileLike::set_flags(&*s, OpenFlags::RDWR | OpenFlags::NON_BLOCK).unwrap();
        let frame: PacketFrame = Arc::from(alloc::vec![0xAAu8; 64].into_boxed_slice());
        s.inner
            .packet_queue
            .lock()
            .push_back(QueuedFrame::test(frame));
        let mut buf = [0u8; 16];
        let (n, _) = Socket::read(&*s, &mut buf).await;
        assert_eq!(n, Ok(16));
        assert_eq!(Socket::take_msg_flags(&*s), 0x20, "MSG_TRUNC");
    }

    /// A waker that counts its wakes.
    struct Counter(core::sync::atomic::AtomicUsize);

    impl alloc::task::Wake for Counter {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, core::sync::atomic::Ordering::SeqCst);
        }
    }

    /// A blocking read waiting on an empty queue is woken by the frame
    /// that comes, not by its next look 5 ms later: packetdrill read what
    /// the stack sent that late, and the stack's loss probe went out before
    /// the script's ACK.
    #[test]
    fn a_waiting_read_is_woken_by_the_frame_that_comes() {
        let s = PacketSocketState::new(SocketType::SOCK_RAW, 0x0800).unwrap();
        let counter = Arc::new(Counter(core::sync::atomic::AtomicUsize::new(0)));
        let waker = core::task::Waker::from(counter.clone());
        let mut cx = core::task::Context::from_waker(&waker);
        let mut buf = [0u8; 128];
        let mut read = Socket::read(&*s, &mut buf);
        assert!(read.as_mut().poll(&mut cx).is_pending());
        let frame: PacketFrame = Arc::from(alloc::vec![0xAAu8; 64].into_boxed_slice());
        s.inner
            .packet_queue
            .lock()
            .push_back(QueuedFrame::test(frame));
        wake_readers(&s.inner);
        assert!(
            counter.0.load(core::sync::atomic::Ordering::SeqCst) > 0,
            "woken"
        );
        match read.as_mut().poll(&mut cx) {
            core::task::Poll::Ready((n, _)) => assert_eq!(n, Ok(64)),
            core::task::Poll::Pending => panic!("the frame is read"),
        }
    }
}
