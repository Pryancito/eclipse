//! The stream sockets on the stack's own TCP (`tools/eclipse-tcp`), in
//! place of smoltcp's: the same messages with the kernel as
//! [`super::tcp`] says them, and segments that behave as Linux's.
//!
//! smoltcp still carries them: every TCP segment the card brings reaches
//! a raw socket that claims TCP (smoltcp answers none itself), and what
//! a connection sends leaves as a whole IP packet by that socket, routed
//! and its neighbour asked for as smoltcp does for any other.
//!
//! It is on while `ECLIPSE_TCP=own` is in the stack's environment, and
//! smoltcp's TCP is the one otherwise.

use std::collections::BTreeMap;
use std::sync::{OnceLock, RwLock};

use smoltcp::phy::Device;
use smoltcp::socket::{RawPacketMetadata, RawSocket, RawSocketBuffer, SocketHandle, SocketSet};
use smoltcp::time::{Duration, Instant};
use smoltcp::wire::Ipv6Address;
use smoltcp::wire::{IpAddress, IpCidr, IpEndpoint, IpProtocol, IpVersion, Ipv4Address};

use tcp::conn::{rst_for, Config, Conn, Event, Out, State};
use tcp::seq::Seq;
use tcp::time::Instant as When;
use tcp::wire::{Pseudo, Segment};

use super::tcp::{push_event, start_events};
use super::tcp::{ACCEPTED6_LEN, ACCEPTED_BIT, ACCEPTED_LEN};
use super::tcp::{EV_ACCEPTED, EV_ACCEPTED6, EV_BYTES, EV_CONNECTED, EV_CREDIT, EV_EOF, EV_FAILED};
use super::tcp::{WHY_NO_ROOM, WHY_REFUSED, WHY_RESET, WHY_TIMED_OUT, WHY_UNREACHABLE};
use super::{Arrived, Refused, Stack, HEADER_LEN, MESSAGE_MAX, RECORD_LEN};

/// What a connection holds that the program wrote and the peer has not
/// acknowledged: the credit the kernel starts with.
const TX_BYTES: usize = 256 * 1024;
use super::tcp::{BACKLOG_MAX, HALF_MADE_MAX};
/// The most connections of every kind.
const STREAMS_MAX: usize = 4096;
/// How long a connection the program closed is given to say goodbye,
/// before it is reset: as smoltcp's are, which is what the kernel knows.
const LINGER: Duration = Duration::from_millis(30_000);
/// Segments that wait in each raw socket, both ways.
const PACKETS: usize = 512;
/// The IPv4 header this sends: no options.
const IP4_LEN: usize = 20;
/// The IPv6 one.
const IP6_LEN: usize = 40;

/// Whether the stacks of this process use their own TCP.
pub fn on() -> bool {
    #[cfg(test)]
    if testing::OWN.with(|own| own.get()) {
        return true;
    }
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("ECLIPSE_TCP").is_ok_and(|v| v == "own"))
}

/// The knobs of `/proc/sys/net` the kernel last said ([`set_knobs`]),
/// as the settings of a new connection.
static KNOBS: RwLock<Option<Config>> = RwLock::new(None);

/// Take the kernel's `dir/name=value` lines of the TCP's knobs: the
/// connections made from now on follow them.
pub fn set_knobs(text: &[u8]) {
    let mut cfg = Config::default();
    let mut rmem_max = 0u32;
    let ints = |v: &str| -> Vec<u32> {
        v.split_whitespace()
            .filter_map(|w| w.parse().ok())
            .collect()
    };
    for line in String::from_utf8_lossy(text).lines() {
        let Some((name, value)) = line.split_once('=') else {
            continue;
        };
        let one = ints(value).first().copied();
        match (name, one) {
            ("ipv4/tcp_timestamps", Some(n)) => cfg.timestamps = n != 0,
            ("ipv4/tcp_sack", Some(n)) => cfg.sack = n != 0,
            ("ipv4/tcp_window_scaling", Some(n)) => cfg.window_scaling = n != 0,
            ("ipv4/tcp_syn_retries", Some(n)) => cfg.syn_retries = n,
            ("ipv4/tcp_synack_retries", Some(n)) => cfg.synack_retries = n,
            ("ipv4/tcp_retries2", Some(n)) => cfg.retries2 = n,
            ("core/rmem_max", Some(n)) => rmem_max = n,
            ("ipv4/tcp_rmem", _) => {
                if let [a, b, c] = ints(value)[..] {
                    cfg.rmem = [a, b, c];
                }
            }
            _ => {}
        }
    }
    // The scale says the larger of the two (`tcp_select_initial_window`).
    cfg.rmem[2] = cfg.rmem[2].max(rmem_max);
    *KNOBS.write().unwrap_or_else(|e| e.into_inner()) = Some(cfg);
}

/// The settings a new connection is made with, for a segment of `mss`.
fn config(mss: u16) -> Config {
    let knobs = KNOBS.read().unwrap_or_else(|e| e.into_inner()).clone();
    Config {
        mss,
        ..knobs.unwrap_or_default()
    }
}

#[cfg(test)]
pub(super) mod testing {
    std::thread_local! {
        /// The stacks this thread makes use the own TCP.
        pub static OWN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
}

fn when(now: Instant) -> When {
    When(now.total_micros().max(0) as u64)
}

fn instant(at: When) -> Instant {
    Instant::from_micros(at.0 as i64)
}

/// The socket options the TCP follows, as the kernel said them.
#[derive(Clone, Copy, Default)]
struct Opts {
    nodelay: Option<bool>,
    /// `SO_RCVBUF`, as Linux keeps it (doubled).
    rcvbuf: Option<u32>,
}

impl Opts {
    fn apply(&self, conn: &mut Conn) {
        if let Some(on) = self.nodelay {
            conn.set_nodelay(on);
        }
        if let Some(buf) = self.rcvbuf {
            // `tcp_full_space`: half of it is the window (adv_win_scale 1).
            conn.set_rcv_space(buf / 2);
        }
    }
}

/// A connection and what the kernel knows of it.
struct Link {
    conn: Conn,
    local: IpEndpoint,
    remote: IpEndpoint,
    /// The bytes the kernel still takes.
    window: usize,
    /// The bytes the kernel may still send.
    credit: usize,
    /// A connect not yet said to have ended either way.
    connecting: bool,
    /// What to say of it yet: that it connected, that it failed and why.
    connected: bool,
    failed: Option<u32>,
    /// The peer's FIN arrived; `EOF` goes once every byte before it.
    fin: bool,
    eof_said: bool,
    /// The bytes acknowledged that were not given back as credit yet.
    acked: usize,
    /// It is over: forgotten once said.
    over: bool,
    /// When a connection the program closed is reset at the latest.
    until: Option<Instant>,
}

impl Link {
    fn new(conn: Conn, local: IpEndpoint, remote: IpEndpoint, window: usize) -> Link {
        Link {
            conn,
            local,
            remote,
            window,
            credit: 0,
            connecting: false,
            connected: false,
            failed: None,
            fin: false,
            eof_said: false,
            acked: 0,
            over: false,
            until: None,
        }
    }

    /// Take what the connection said happened.
    fn take_events(&mut self) {
        for event in self.conn.take_events() {
            match event {
                Event::Connected => self.connected = true,
                Event::Refused => self.failed = Some(WHY_REFUSED),
                Event::TimedOut => self.failed = Some(WHY_TIMED_OUT),
                Event::Reset => {
                    self.failed = Some(if self.connecting {
                        WHY_REFUSED
                    } else {
                        WHY_RESET
                    })
                }
                Event::Readable => {}
                Event::Acked(n) => self.acked += n as usize,
                Event::Eof => self.fin = true,
                Event::Closed => self.over = true,
            }
        }
    }
}

/// A socket that takes connections.
struct Listener {
    at: IpEndpoint,
    only: Option<IpVersion>,
    backlog: usize,
    window: usize,
    /// What the connections it makes start with.
    opts: Opts,
    /// Its connections that are not accepted yet: in the middle of the
    /// handshake, or made and not said.
    pending: Vec<Link>,
}

/// The own TCP of one stack.
pub(super) struct Own {
    v4: SocketHandle,
    v6: SocketHandle,
    cfg: Config,
    conns: BTreeMap<u64, Link>,
    listeners: BTreeMap<u64, Listener>,
    /// Connections the program closed, saying goodbye on their own.
    closing: Vec<Link>,
    /// What is left to say that no connection holds.
    owed: Vec<(u64, u16, u32, Vec<u8>)>,
    /// RSTs to segments that belong to nobody.
    rsts: Vec<(IpEndpoint, IpEndpoint, Out)>,
    accepted: u64,
}

fn raw(version: IpVersion, room: usize) -> RawSocket<'static> {
    let buffer = || {
        RawSocketBuffer::new(
            vec![RawPacketMetadata::EMPTY; PACKETS],
            vec![0u8; PACKETS * room],
        )
    };
    let mut socket = RawSocket::new(version, IpProtocol::Tcp, buffer(), buffer());
    socket.set_claims(true);
    socket
}

impl Own {
    pub(super) fn new(set: &mut SocketSet<'static>, mtu: usize) -> Own {
        let cfg = Config {
            mss: (mtu - IP4_LEN - 20).min(u16::MAX as usize) as u16,
            ..Config::default()
        };
        Own {
            v4: set.add(raw(IpVersion::Ipv4, mtu)),
            v6: set.add(raw(IpVersion::Ipv6, mtu)),
            cfg,
            conns: BTreeMap::new(),
            listeners: BTreeMap::new(),
            closing: Vec::new(),
            owed: Vec::new(),
            rsts: Vec::new(),
            accepted: 0,
        }
    }

    pub(super) fn knows(&self, sock: u64) -> bool {
        self.conns.contains_key(&sock) || self.listeners.contains_key(&sock)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.conns.is_empty()
            && self.listeners.is_empty()
            && self.closing.is_empty()
            && self.owed.is_empty()
    }

    fn count(&self) -> usize {
        self.conns.len()
            + self.closing.len()
            + self
                .listeners
                .values()
                .map(|l| l.pending.len())
                .sum::<usize>()
    }

    fn links(&mut self) -> impl Iterator<Item = &mut Link> {
        self.conns
            .values_mut()
            .chain(self.closing.iter_mut())
            .chain(
                self.listeners
                    .values_mut()
                    .flat_map(|l| l.pending.iter_mut()),
            )
    }

    /// When a connection next has something to do.
    pub(super) fn poll_at(&self) -> Option<Instant> {
        let links = self
            .conns
            .values()
            .chain(self.closing.iter())
            .chain(self.listeners.values().flat_map(|l| l.pending.iter()));
        let mut at: Option<When> = None;
        for link in links {
            if let Some(t) = link.conn.poll_at() {
                at = Some(at.map_or(t, |a| a.min(t)));
            }
        }
        at.map(instant)
    }

    fn mss_for(&self, remote: IpAddress) -> u16 {
        match remote {
            // An IPv6 header is 20 bytes longer.
            IpAddress::Ipv6(_) => self.cfg.mss.saturating_sub(20),
            _ => self.cfg.mss,
        }
    }
}

/// The address of `addrs` a packet to `to` leaves from: one on its
/// network, else the first of its version.
fn source(addrs: &[IpCidr], to: IpAddress) -> Option<IpAddress> {
    let same = |c: &&IpCidr| match (c.address(), to) {
        (IpAddress::Ipv4(_), IpAddress::Ipv4(_)) => true,
        (IpAddress::Ipv6(a), IpAddress::Ipv6(t)) => {
            a.is_link_local() == t.is_link_local() || !t.is_link_local()
        }
        _ => false,
    };
    addrs
        .iter()
        .filter(same)
        .find(|c| c.contains_addr(&to))
        .or_else(|| {
            addrs
                .iter()
                .filter(same)
                .find(|c| !matches!(c.address(), IpAddress::Ipv6(a) if a.is_link_local()))
        })
        .or_else(|| addrs.iter().find(same))
        .map(|c| c.address())
}

/// The whole IP packet of `out` from `local` to `remote`.
fn packet(local: IpEndpoint, remote: IpEndpoint, out: &Out) -> Option<Vec<u8>> {
    let seg = out.segment(local.port, remote.port);
    match (local.addr, remote.addr) {
        (IpAddress::Ipv4(src), IpAddress::Ipv4(dst)) => {
            let tcp = seg.emit(&Pseudo::V4 {
                src: src.0,
                dst: dst.0,
            });
            let total = IP4_LEN + tcp.len();
            let mut p = Vec::with_capacity(total);
            p.extend_from_slice(&[0x45, 0]);
            p.extend_from_slice(&(total as u16).to_be_bytes());
            // No id, don't fragment, as Linux sends TCP.
            p.extend_from_slice(&[0, 0, 0x40, 0, 64, 6, 0, 0]);
            p.extend_from_slice(&src.0);
            p.extend_from_slice(&dst.0);
            let sum = ip_checksum(&p);
            p[10..12].copy_from_slice(&sum.to_be_bytes());
            p.extend_from_slice(&tcp);
            Some(p)
        }
        (IpAddress::Ipv6(src), IpAddress::Ipv6(dst)) => {
            let tcp = seg.emit(&Pseudo::V6 {
                src: src.0,
                dst: dst.0,
            });
            let mut p = Vec::with_capacity(IP6_LEN + tcp.len());
            p.extend_from_slice(&[0x60, 0, 0, 0]);
            p.extend_from_slice(&(tcp.len() as u16).to_be_bytes());
            p.extend_from_slice(&[6, 64]);
            p.extend_from_slice(&src.0);
            p.extend_from_slice(&dst.0);
            p.extend_from_slice(&tcp);
            Some(p)
        }
        _ => None,
    }
}

fn ip_checksum(header: &[u8]) -> u16 {
    let mut sum = 0u32;
    for pair in header.chunks(2) {
        sum += u16::from_be_bytes([pair[0], *pair.get(1).unwrap_or(&0)]) as u32;
    }
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

/// The addresses and the TCP bytes of an IP packet a raw socket took.
fn split(p: &[u8]) -> Option<(IpAddress, IpAddress, &[u8])> {
    match p.first()? >> 4 {
        4 => {
            let ihl = ((p[0] & 0xf) as usize) * 4;
            let total = u16::from_be_bytes([*p.get(2)?, *p.get(3)?]) as usize;
            if ihl < IP4_LEN || total < ihl || p.len() < total {
                return None;
            }
            let src = Ipv4Address::from_bytes(&p[12..16]);
            let dst = Ipv4Address::from_bytes(&p[16..20]);
            Some((src.into(), dst.into(), &p[ihl..total]))
        }
        6 => {
            if p.len() < IP6_LEN {
                return None;
            }
            let len = u16::from_be_bytes([p[4], p[5]]) as usize;
            let src = Ipv6Address::from_bytes(&p[8..24]);
            let dst = Ipv6Address::from_bytes(&p[24..40]);
            let end = (IP6_LEN + len).min(p.len());
            Some((src.into(), dst.into(), &p[IP6_LEN..end]))
        }
        _ => None,
    }
}

fn pseudo(src: IpAddress, dst: IpAddress) -> Option<Pseudo> {
    match (src, dst) {
        (IpAddress::Ipv4(s), IpAddress::Ipv4(d)) => Some(Pseudo::V4 { src: s.0, dst: d.0 }),
        (IpAddress::Ipv6(s), IpAddress::Ipv6(d)) => Some(Pseudo::V6 { src: s.0, dst: d.0 }),
        _ => None,
    }
}

fn fits(m: &[u8], bytes: usize) -> bool {
    m.len() + RECORD_LEN + bytes <= MESSAGE_MAX
}

impl<D: for<'d> Device<'d> + crate::port::Listened> Stack<D> {
    pub(super) fn own_number_from(&mut self, base: u64) {
        if let Some(own) = self.own.as_mut() {
            own.accepted = base;
        }
    }

    fn own(&mut self) -> &mut Own {
        self.own.as_mut().expect("the own TCP is on")
    }

    /// A connect from `(from, local)` to `port` at `addr`.
    pub(super) fn own_connect(
        &mut self,
        sock: u64,
        addr: IpAddress,
        port: u16,
        (from, local): (IpAddress, u16),
        window: usize,
    ) -> Result<bool, Refused> {
        let from = if from.is_unspecified() {
            source(self.iface.ip_addrs(), addr)
        } else {
            Some(from)
        };
        let Some(from) = from else {
            self.own()
                .owed
                .push((sock, EV_FAILED, WHY_UNREACHABLE, Vec::new()));
            return Ok(true);
        };
        if self.own().count() >= STREAMS_MAX {
            self.own()
                .owed
                .push((sock, EV_FAILED, WHY_NO_ROOM, Vec::new()));
            return Ok(true);
        }
        let local = IpEndpoint::new(from, local);
        let remote = IpEndpoint::new(addr, port);
        let iss = Seq(super::isn::initial_seq(local, remote));
        let now = when(self.now);
        let own = self.own();
        let cfg = config(own.mss_for(addr));
        // A connection between the same two ends that waits out its
        // TIME-WAIT gives way to the new one (`tcp_twsk_unique`).
        own.closing.retain(|l| {
            !(l.local == local && l.remote == remote && l.conn.state() == State::TimeWait)
        });
        let mut link = Link::new(Conn::connect(cfg, iss, now), local, remote, window);
        link.connecting = true;
        own.conns.insert(sock, link);
        Ok(true)
    }

    pub(super) fn own_listen(
        &mut self,
        sock: u64,
        at: IpEndpoint,
        only: Option<IpVersion>,
        backlog: usize,
        window: usize,
    ) {
        self.own().listeners.insert(
            sock,
            Listener {
                at,
                only,
                backlog: backlog.clamp(1, BACKLOG_MAX),
                window,
                opts: Opts::default(),
                pending: Vec::new(),
            },
        );
    }

    /// `SOCKOPT`: an option of a connection or of a listener.
    pub(super) fn own_sockopt(&mut self, sock: u64, m: &[u8]) -> Result<bool, Refused> {
        if m.len() != HEADER_LEN + 12 {
            return Err(Refused::Malformed);
        }
        let word = |at: usize| u32::from_le_bytes([m[at], m[at + 1], m[at + 2], m[at + 3]]);
        let (level, opt, value) = (word(16), word(20), word(24) as i32);
        let own = self.own();
        let mut opts = Opts::default();
        match (level, opt) {
            (6, 1) => opts.nodelay = Some(value != 0),
            (1, 8) => opts.rcvbuf = Some(value.max(0) as u32),
            // What it does not follow yet.
            _ => return Ok(false),
        }
        let merge = |into: &mut Opts| {
            into.nodelay = opts.nodelay.or(into.nodelay);
            into.rcvbuf = opts.rcvbuf.or(into.rcvbuf);
        };
        if let Some(listener) = own.listeners.get_mut(&sock) {
            merge(&mut listener.opts);
            return Ok(false);
        }
        let link = own.conns.get_mut(&sock).ok_or(Refused::NoSocket)?;
        opts.apply(&mut link.conn);
        // Something may go now that waited for Nagle.
        Ok(true)
    }

    pub(super) fn own_write(&mut self, sock: u64, bytes: &[u8]) -> Result<bool, Refused> {
        let link = self.own().conns.get_mut(&sock).ok_or(Refused::NoSocket)?;
        if bytes.len() > link.credit {
            return Err(Refused::Full);
        }
        link.credit -= bytes.len();
        Ok(link.conn.send(bytes) > 0)
    }

    pub(super) fn own_shutdown(&mut self, sock: u64) -> Result<bool, Refused> {
        let link = self.own().conns.get_mut(&sock).ok_or(Refused::NoSocket)?;
        link.conn.close();
        Ok(true)
    }

    pub(super) fn own_window(&mut self, sock: u64, more: usize) -> Result<bool, Refused> {
        let link = self.own().conns.get_mut(&sock).ok_or(Refused::NoSocket)?;
        link.window = link.window.saturating_add(more);
        Ok(link.conn.recv_queue() > 0)
    }

    pub(super) fn own_close(&mut self, sock: u64) -> Option<bool> {
        let now = self.now;
        let own = self.own.as_mut()?;
        if let Some(listener) = own.listeners.remove(&sock) {
            let mut resets = false;
            for mut link in listener.pending {
                link.conn.abort(when(now));
                own.closing.push(link);
                resets = true;
            }
            return Some(resets);
        }
        let mut link = own.conns.remove(&sock)?;
        match link.conn.state() {
            State::Closed => return Some(false),
            // Over both ways: nothing more to say, but a FIN sent again
            // is still answered.
            State::TimeWait => {
                own.closing.push(link);
                return Some(false);
            }
            _ => {}
        }
        // `tcp_close`: bytes the program did not read reset it.
        if link.conn.recv_queue() > 0 {
            link.conn.abort(when(now));
        } else {
            link.conn.close();
        }
        link.until = Some(now + LINGER);
        own.closing.push(link);
        Some(true)
    }

    /// End the connect under way from `local` to `to` with `why`.
    pub(super) fn own_unreachable(&mut self, local: u16, to: IpEndpoint, why: u32, bytes: [u8; 2]) {
        let Some(own) = self.own.as_mut() else {
            return;
        };
        let found = own.conns.iter().find(|(_, l)| {
            l.connecting
                && l.conn.state() == State::SynSent
                && l.local.port == local
                && l.remote == to
        });
        if let Some((&sock, _)) = found {
            own.conns.remove(&sock);
            own.owed.push((sock, EV_FAILED, why, bytes.to_vec()));
        }
    }

    /// A turn of the own TCP: what arrived, the timers, and what goes.
    pub(super) fn own_turn(&mut self) {
        if self.own.is_none() {
            return;
        }
        let now = when(self.now);
        let (v4, v6) = (self.own().v4, self.own().v6);
        let mut arrived = Vec::new();
        for handle in [v4, v6] {
            let mut socket = self.set.get::<RawSocket>(handle);
            while let Ok(p) = socket.recv() {
                arrived.push(p.to_vec());
            }
        }
        for p in &arrived {
            self.own_segment(p, now);
        }
        let own = self.own();
        for link in own.links() {
            if link.conn.poll_at().is_some_and(|t| t <= now) {
                link.conn.poll(now);
            }
        }
        self.own_send(now);
    }

    fn own_segment(&mut self, p: &[u8], now: When) {
        let Some((src, dst, bytes)) = split(p) else {
            return;
        };
        let Some(ps) = pseudo(src, dst) else {
            return;
        };
        if !ps.verify(bytes) {
            return;
        }
        let Ok(seg) = Segment::parse(bytes) else {
            return;
        };
        let local = IpEndpoint::new(dst, seg.dst_port);
        let remote = IpEndpoint::new(src, seg.src_port);
        let ours = self.iface.has_ip_addr(dst);
        let own = self.own.as_mut().expect("on");
        if let Some(link) = own.links().find(|l| l.local == local && l.remote == remote) {
            link.conn.input(&seg, now);
            return;
        }
        if !ours {
            return;
        }
        let is_syn =
            seg.has(tcp::wire::SYN) && !seg.has(tcp::wire::ACK) && !seg.has(tcp::wire::RST);
        let version = dst.version();
        let mss = own.mss_for(src);
        // The listener most particular to where it arrived.
        let listener = own
            .listeners
            .values_mut()
            .filter(|l| l.at.port == local.port)
            .filter(|l| l.at.addr.is_unspecified() || l.at.addr == dst)
            .filter(|l| match l.only {
                Some(v) => version == v,
                None => true,
            })
            .max_by_key(|l| !l.at.addr.is_unspecified());
        if let Some(listener) = listener {
            if !is_syn {
                // An ACK of a handshake that is not had here, or another
                // stray: reset, as `tcp_v4_rcv` does.
                if !seg.has(tcp::wire::RST) {
                    let (rst, _) = rst_for(&seg);
                    own.rsts.push((local, remote, rst));
                }
                return;
            }
            let made = listener
                .pending
                .iter()
                .filter(|l| l.conn.state() != State::SynReceived)
                .count();
            if listener.pending.len() >= listener.backlog + HALF_MADE_MAX
                || made >= listener.backlog
            {
                // A full queue drops the SYN (`tcp_conn_request`).
                return;
            }
            let iss = Seq(super::isn::initial_seq(local, remote));
            let cfg = config(mss);
            let mut conn = Conn::accept(cfg, iss, &seg, now);
            listener.opts.apply(&mut conn);
            listener
                .pending
                .push(Link::new(conn, local, remote, listener.window));
            return;
        }
        // Nobody: a RST, unless it is one.
        let (rst, send) = rst_for(&seg);
        if send {
            own.rsts.push((local, remote, rst));
        }
    }

    /// Everything the connections have to send, into the raw sockets.
    fn own_send(&mut self, now: When) {
        let mut packets = Vec::new();
        let own = self.own.as_mut().expect("on");
        for (local, remote, out) in own.rsts.drain(..) {
            packets.extend(packet(local, remote, &out));
        }
        for link in own.links() {
            for out in link.conn.output_all(now) {
                packets.extend(packet(link.local, link.remote, &out));
            }
            link.take_events();
        }
        // What closed has said its last (a RST included).
        own.closing.retain(|l| l.conn.state() != State::Closed);
        let (v4, v6) = (own.v4, own.v6);
        for p in packets {
            let handle = if p[0] >> 4 == 4 { v4 } else { v6 };
            if !self.set.get::<RawSocket>(handle).can_send() {
                let _ = self.iface.poll(&mut self.set, self.now);
            }
            // Lost when even then there is no room: the timer sends it
            // again.
            let _ = self.set.get::<RawSocket>(handle).send_slice(&p);
        }
        let _ = self.iface.poll(&mut self.set, self.now);
    }

    /// `EVENTS` of the own TCP.
    pub(super) fn own_events(&mut self, m: &mut Vec<u8>) -> Arrived {
        start_events(m);
        let now = self.now;
        let mut drained = false;
        let more = self.own_fill(m, now, &mut drained);
        self.brought |= drained;
        if drained {
            // What left for the kernel opened the window: maybe an
            // update is owed.
            self.own_send(when(now));
        }
        if more {
            Arrived::More
        } else if m.len() > HEADER_LEN {
            Arrived::All
        } else {
            Arrived::Nothing
        }
    }

    fn own_fill(&mut self, m: &mut Vec<u8>, now: Instant, drained: &mut bool) -> bool {
        let own = self.own.as_mut().expect("on");
        // What the connect said before it got here (no way, no room).
        own.owed.append(&mut self.streams.owed);
        while let Some((sock, what, number, bytes)) = own.owed.first() {
            if !fits(m, bytes.len()) {
                return true;
            }
            push_event(m, *sock, *what, *number, bytes);
            own.owed.remove(0);
        }

        // The connections made on a listener.
        for (&sock, listener) in own.listeners.iter_mut() {
            let mut i = 0;
            while i < listener.pending.len() {
                let link = &mut listener.pending[i];
                link.take_events();
                if link.over || link.failed.is_some() {
                    // Given up on before it was accepted.
                    listener.pending.swap_remove(i);
                    continue;
                }
                if !link.connected {
                    i += 1;
                    continue;
                }
                if !fits(m, ACCEPTED6_LEN) {
                    return true;
                }
                let new = ACCEPTED_BIT | (own.accepted + 1);
                let mut bytes = [0u8; ACCEPTED6_LEN];
                bytes[..8].copy_from_slice(&new.to_le_bytes());
                let (what, len) = match (link.remote.addr, link.local.addr) {
                    (IpAddress::Ipv4(addr), _) => {
                        bytes[8..12].copy_from_slice(&addr.0);
                        bytes[12..14].copy_from_slice(&link.remote.port.to_le_bytes());
                        (EV_ACCEPTED, ACCEPTED_LEN)
                    }
                    (IpAddress::Ipv6(addr), IpAddress::Ipv6(at)) => {
                        bytes[8..24].copy_from_slice(&addr.0);
                        bytes[24..26].copy_from_slice(&link.remote.port.to_le_bytes());
                        bytes[28..44].copy_from_slice(&at.0);
                        (EV_ACCEPTED6, ACCEPTED6_LEN)
                    }
                    _ => {
                        i += 1;
                        continue;
                    }
                };
                own.accepted += 1;
                push_event(m, sock, what, TX_BYTES as u32, &bytes[..len]);
                let mut link = listener.pending.swap_remove(i);
                link.connected = false;
                link.credit = TX_BYTES;
                link.acked = 0;
                own.conns.insert(new, link);
            }
        }

        let mut gone = Vec::new();
        let mut more = false;
        for (&sock, link) in own.conns.iter_mut() {
            link.take_events();
            if link.connecting {
                if let Some(why) = link.failed {
                    if !fits(m, 0) {
                        more = true;
                        break;
                    }
                    push_event(m, sock, EV_FAILED, why, &[]);
                    gone.push(sock);
                    continue;
                }
                if !link.connected {
                    continue;
                }
                if !fits(m, 16) {
                    more = true;
                    break;
                }
                link.connecting = false;
                link.connected = false;
                link.credit = TX_BYTES;
                link.acked = 0;
                let from = match link.local.addr {
                    IpAddress::Ipv6(from) => from.0.to_vec(),
                    _ => Vec::new(),
                };
                push_event(m, sock, EV_CONNECTED, TX_BYTES as u32, &from);
            }
            // What arrived, as far as the kernel has room.
            while link.window > 0 && link.conn.recv_queue() > 0 {
                if !fits(m, 1) {
                    more = true;
                    break;
                }
                let room = (MESSAGE_MAX - m.len() - RECORD_LEN)
                    .min(link.window)
                    .min(u16::MAX as usize);
                let mut buf = vec![0u8; room.min(link.conn.recv_queue())];
                let n = link.conn.recv(&mut buf);
                push_event(m, sock, EV_BYTES, 0, &buf[..n]);
                link.window -= n;
                *drained = true;
            }
            if more {
                break;
            }
            if link.fin && !link.eof_said && link.conn.recv_queue() == 0 {
                if !fits(m, 0) {
                    more = true;
                    break;
                }
                push_event(m, sock, EV_EOF, 0, &[]);
                link.eof_said = true;
            }
            if let Some(why) = link.failed.take() {
                if !fits(m, 0) {
                    link.failed = Some(why);
                    more = true;
                    break;
                }
                push_event(m, sock, EV_FAILED, why, &[]);
                gone.push(sock);
                continue;
            }
            // Acknowledged bytes are room again, a quarter at a time.
            if link.conn.may_send() || link.acked > 0 {
                let free = TX_BYTES - link.conn.send_queue().min(TX_BYTES);
                let grant = free.saturating_sub(link.credit);
                if grant >= TX_BYTES / 4 {
                    if !fits(m, 0) {
                        more = true;
                        break;
                    }
                    push_event(m, sock, EV_CREDIT, grant as u32, &[]);
                    link.credit += grant;
                    link.acked = 0;
                }
            }
        }
        for sock in gone {
            own.conns.remove(&sock);
        }
        if !more {
            // The ones that said goodbye, or took too long over it.
            for link in own.closing.iter_mut() {
                link.take_events();
                let lingering = link.conn.state() != State::TimeWait;
                if lingering && link.until.is_some_and(|u| now >= u) {
                    link.conn.abort(when(now));
                }
            }
        }
        more
    }
}
