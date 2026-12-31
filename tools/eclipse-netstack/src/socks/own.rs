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
use std::sync::{Mutex, OnceLock, RwLock};

use smoltcp::iface::Interface;
use smoltcp::phy::Device;
use smoltcp::socket::{RawPacketMetadata, RawSocket, RawSocketBuffer, SocketHandle, SocketSet};
use smoltcp::time::{Duration, Instant};
use smoltcp::wire::Ipv6Address;
use smoltcp::wire::{IpAddress, IpCidr, IpEndpoint, IpProtocol, IpVersion, Ipv4Address};

use tcp::conn::{rst_for, Config, Conn, Event, Out, RouteMetrics, State};
use tcp::fastopen;
use tcp::seq::Seq;
use tcp::time::Instant as When;
use tcp::wire::{Pseudo, Segment};

use super::tcp::WHY_UNREACHABLE6;
use super::tcp::{push_event, start_events};
use super::tcp::{ACCEPTED6_LEN, ACCEPTED_BIT, ACCEPTED_LEN};
use super::tcp::{EV_ACCEPTED, EV_ACCEPTED6, EV_BYTES, EV_CONNECTED, EV_CREDIT, EV_EOF, EV_FAILED};
use super::tcp::{WHY_NO_ROOM, WHY_REFUSED, WHY_RESET, WHY_TIMED_OUT, WHY_UNREACHABLE};
use super::undelivered::{Undelivered, Undelivered6, LAST_CODE, TOO_LONG, UNREACHABLE};
use super::undelivered::{PARAMETER6, TOO_BIG6, UNREACHABLE6};
use super::{
    Arrived, Refused, Stack, EV_FASTOPEN, EV_INFO, EV_MIB, EV_ROOM, EV_TSTAMP, EV_URG, EV_ZEROCOPY,
    HEADER_LEN, MESSAGE_MAX, RECORD_LEN, SOCKOPT_ZEROCOPY,
};
use std::collections::VecDeque;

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

/// `net.ipv4.tcp_fastopen` and `tcp_fastopen_key`, as last said.
struct FoKnobs {
    flags: u32,
    keys: Vec<fastopen::Key>,
}

static FO_KNOBS: RwLock<FoKnobs> = RwLock::new(FoKnobs {
    flags: fastopen::CLIENT_ENABLE,
    keys: Vec::new(),
});

/// `net.ipv4.tcp_fastopen` now.
fn fo_flags() -> u32 {
    FO_KNOBS.read().unwrap_or_else(|e| e.into_inner()).flags
}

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
            ("ipv4/tcp_early_retrans", Some(n)) => cfg.tlp = n == 3 || n == 4,
            ("ipv4/tcp_dsack", Some(n)) => cfg.dsack = n != 0,
            ("ipv4/tcp_ecn", Some(n)) => cfg.ecn = n.min(2) as u8,
            ("ipv4/tcp_notsent_lowat", Some(n)) => cfg.notsent_lowat = n,
            ("ipv4/tcp_min_tso_segs", Some(n)) => cfg.min_tso_segs = n.max(1),
            ("ipv4/tcp_mtu_probing", Some(n)) => cfg.mtu_probing = n.min(2) as u8,
            ("ipv4/tcp_base_mss", Some(n)) => cfg.base_mss = n.max(48),
            ("ipv4/tcp_probe_threshold", Some(n)) => cfg.probe_threshold = n,
            ("ipv4/tcp_slow_start_after_idle", Some(n)) => cfg.slow_start_after_idle = n != 0,
            ("tcp_cubic/beta", Some(n)) => cfg.cubic.beta = n.clamp(1, 1023),
            ("tcp_cubic/bic_scale", Some(n)) => cfg.cubic.bic_scale = n.max(1),
            ("tcp_cubic/fast_convergence", Some(n)) => cfg.cubic.fast_convergence = n != 0,
            ("tcp_cubic/hystart", Some(n)) => cfg.cubic.hystart = n != 0,
            ("tcp_cubic/hystart_ack_delta_us", Some(n)) => cfg.cubic.hystart_ack_delta_us = n,
            ("tcp_cubic/hystart_detect", Some(n)) => cfg.cubic.hystart_detect = n,
            ("tcp_cubic/hystart_low_window", Some(n)) => cfg.cubic.hystart_low_window = n,
            ("tcp_cubic/tcp_friendliness", Some(n)) => cfg.cubic.tcp_friendliness = n != 0,
            ("ipv4/tcp_reordering", Some(n)) => cfg.reordering = n.max(1),
            ("ipv4/tcp_congestion_control", _) => {
                if let Some(algo) = tcp::cc::Algo::from_name(value) {
                    cfg.cc = algo;
                }
            }
            ("core/rmem_max", Some(n)) => rmem_max = n,
            ("ipv4/tcp_rmem", _) => {
                if let [a, b, c] = ints(value)[..] {
                    cfg.rmem = [a, b, c];
                }
            }
            ("ipv4/tcp_wmem", _) => {
                if let [a, b, c] = ints(value)[..] {
                    cfg.wmem = [a, b, c];
                }
            }
            ("ipv4/tcp_fastopen", Some(n)) => {
                FO_KNOBS.write().unwrap_or_else(|e| e.into_inner()).flags = n;
            }
            ("ipv4/tcp_fastopen_key", _) => {
                if let Some(keys) = fastopen::parse_keys(value) {
                    FO_KNOBS.write().unwrap_or_else(|e| e.into_inner()).keys = keys;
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

/// Whether every segment in and out is said on the console, with when
/// (`ECLIPSE_TCP_TRACE=1`): what measures where the time goes.
fn trace() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("ECLIPSE_TCP_TRACE").is_ok())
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
    /// `TCP_MAXSEG` (`user_mss`): what the SYN offers and what is sent,
    /// at most.
    maxseg: Option<u16>,
    /// `TCP_SYNCNT`: how often the SYN goes again.
    syn_retries: Option<u32>,
    /// `TCP_NOTSENT_LOWAT`: 0 is the machine's.
    lowat: Option<u32>,
    /// `TCP_USER_TIMEOUT`, in milliseconds: 0 is none.
    user_timeout: Option<u32>,
    /// `SO_SNDBUF`, doubled.
    sndbuf: Option<u32>,
}

impl Opts {
    /// `merge` of `self` over `into`.
    fn over(&self, into: &mut Opts) {
        into.nodelay = self.nodelay.or(into.nodelay);
        into.rcvbuf = self.rcvbuf.or(into.rcvbuf);
        into.maxseg = self.maxseg.or(into.maxseg);
        into.syn_retries = self.syn_retries.or(into.syn_retries);
        into.lowat = self.lowat.or(into.lowat);
        into.user_timeout = self.user_timeout.or(into.user_timeout);
        into.sndbuf = self.sndbuf.or(into.sndbuf);
    }

    /// What `link` may hold of the program's at most: its `SO_SNDBUF`,
    /// if more than [`TX_BYTES`]. What a write takes within that is the
    /// connection's (`Conn::write_room`).
    fn tx_max(&self) -> usize {
        self.sndbuf.map_or(TX_BYTES, |b| (b as usize).max(TX_BYTES))
    }

    /// `cfg` with the MSS `TCP_MAXSEG` leaves (`tcp_connect_init`).
    fn config(&self, mut cfg: Config) -> Config {
        if let Some(mss) = self.maxseg {
            cfg.mss = cfg.mss.min(mss.max(88));
            cfg.user_mss = mss.max(88);
        }
        if let Some(n) = self.syn_retries {
            cfg.syn_retries = n;
        }
        cfg
    }

    fn apply(&self, conn: &mut Conn) {
        if let Some(on) = self.nodelay {
            conn.set_nodelay(on);
        }
        if let Some(buf) = self.rcvbuf {
            // `tcp_full_space`: half of it is the window (adv_win_scale 1).
            conn.set_rcv_space(buf / 2);
        }
        if let Some(n) = self.syn_retries {
            conn.set_syn_retries(n);
        }
        if let Some(mark) = self.lowat {
            conn.set_notsent_lowat((mark != 0).then_some(mark));
        }
        if let Some(ms) = self.user_timeout {
            conn.set_user_timeout((ms != 0).then(|| tcp::time::Duration::from_millis(ms as u64)));
        }
        if let Some(bytes) = self.sndbuf {
            conn.set_sndbuf(Some(bytes));
        }
    }
}

/// A connection and what the kernel knows of it.
/// What an ICMP message says to the own TCP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Icmp {
    /// Nothing it acts on.
    Nothing,
    /// The way carries segments of this MSS at most.
    TooBig(u16),
    /// No way there: a connect under way ends, and says `why` and the
    /// message's type and code; and a connection half made on a listener
    /// is forgotten if `drops`.
    Error {
        why: u32,
        bytes: [u8; 2],
        drops: bool,
    },
}

impl Icmp {
    /// Of a message of ICMP (`tcp_v4_err`): a "too long" lowers the MSS
    /// to the MTU it says less the headers, at least to Linux's least
    /// MTU (`ip_rt_min_pmtu`, 552); a code that means nothing is
    /// nothing; no way to the net or to the host, a time exceeded and a
    /// parameter problem forget a half made connection (`tcp_req_err`).
    pub fn of(said: &Undelivered) -> Icmp {
        if said.kind == UNREACHABLE && said.code == TOO_LONG {
            if said.mtu == 0 {
                return Icmp::Nothing;
            }
            return Icmp::TooBig((said.mtu.clamp(552, 65535) - 40) as u16);
        }
        if said.kind == UNREACHABLE && said.code > LAST_CODE {
            return Icmp::Nothing;
        }
        let drops = said.kind != UNREACHABLE || said.code <= 1;
        let bytes = [said.kind, said.code];
        Icmp::Error {
            why: WHY_UNREACHABLE,
            bytes,
            drops,
        }
    }

    /// Of a message of ICMPv6 (`tcp_v6_err`): a "packet too big" lowers
    /// the MSS to what IPv6 carries at least (1280) less the headers;
    /// the errors that do not mend (`icmpv6_err_convert`'s `fatal`:
    /// prohibited, no port, a parameter problem) forget a half made
    /// connection.
    pub fn of6(said: &Undelivered6) -> Icmp {
        if said.kind == TOO_BIG6 {
            return Icmp::TooBig((said.mtu.clamp(1280, 65535) - 60) as u16);
        }
        let drops =
            said.kind == PARAMETER6 || (said.kind == UNREACHABLE6 && matches!(said.code, 1 | 4));
        Icmp::Error {
            why: WHY_UNREACHABLE6,
            bytes: [said.kind, said.code],
            drops,
        }
    }
}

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
    /// What the ICMP message that ended it said (type, code), for the
    /// kernel to tell its errno.
    failed_said: Option<[u8; 2]>,
    /// The peer's FIN arrived; `EOF` goes once every byte before it.
    fin: bool,
    eof_said: bool,
    /// The bytes acknowledged that were not given back as credit yet.
    acked: usize,
    /// It is over: forgotten once said.
    over: bool,
    /// When a connection the program closed is reset at the latest.
    until: Option<Instant>,
    /// The listener of a Fast Open child, while it is one: what its
    /// queue of them counts (`fastopenq.qlen`).
    fo_of: Option<u64>,
    /// Its close resets it (`SO_LINGER` of no time, or bytes the program
    /// left unread in the kernel).
    resets: bool,
    /// Every byte the kernel wrote and every byte the peer took, and the
    /// `MSG_ZEROCOPY` sends to tell of: where each ends, and its number.
    written: u64,
    taken: u64,
    zerocopy: VecDeque<(u64, u32)>,
    /// `SO_TIMESTAMPING` of the last byte of writes: where it ends (in
    /// what was written), its key, what it is stamped at (bit 0 `SCHED`,
    /// 1 `SND`, 2 `ACK`), and whether it was sent.
    stamps: VecDeque<(u64, u32, u32, bool)>,
    /// The last [`EV_ROOM`] said: as of which byte written, what a write
    /// may take, whether it is writable.
    room_said: Option<(u64, u32, bool)>,
    /// What the room was last worked out of (`Conn::room_key`), and
    /// `written` then.
    room_key: Option<([u32; 7], u64)>,
    /// What the program may have written and not acknowledged at most:
    /// `SO_SNDBUF` as Linux keeps it (doubled), or [`TX_BYTES`].
    tx_max: usize,
}

impl Link {
    /// What the program may have written and not acknowledged at most
    /// now: [`tx_max`](Self::tx_max), or the send buffer once it grew
    /// past it.
    fn cap(&self) -> usize {
        self.tx_max.max(self.conn.sndbuf() as usize)
    }

    fn new(mut conn: Conn, local: IpEndpoint, remote: IpEndpoint, window: usize) -> Link {
        // A socket without `SO_SNDBUF` holds what it always held here.
        conn.set_sndbuf_floor(TX_BYTES as u32);
        // Each segment written from what the program wrote straight into
        // the raw socket: no copy between.
        conn.set_payload_by_reference(true);
        Link {
            conn,
            local,
            remote,
            window,
            credit: 0,
            tx_max: TX_BYTES,
            connecting: false,
            connected: false,
            failed: None,
            failed_said: None,
            fin: false,
            eof_said: false,
            acked: 0,
            over: false,
            until: None,
            fo_of: None,
            resets: false,
            written: 0,
            taken: 0,
            zerocopy: VecDeque::new(),
            stamps: VecDeque::new(),
            room_said: None,
            room_key: None,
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
                Event::Acked(n) => {
                    self.acked += n as usize;
                    self.taken += n as u64;
                }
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
    /// How many Fast Open children it may have in the middle of the
    /// handshake (`fastopenq.max_qlen`): 0 takes no data in a SYN.
    fo_qlen: usize,
    /// `TCP_FASTOPEN_NO_COOKIE`, and the keys of `TCP_FASTOPEN_KEY`
    /// (the machine's when none were said).
    fo_no_cookie: bool,
    fo_keys: Option<Vec<fastopen::Key>>,
}

/// `somaxconn`: the most a Fast Open queue is.
const SOMAXCONN: usize = 4096;

/// `tcp_try_fastopen` of `syn` from `src` to `dst` on `listener`, which
/// has `children` in the middle of the handshake: whether it is a child
/// that takes the SYN's data at once, and the cookie its SYN-ACK says.
fn try_fastopen(
    listener: &Listener,
    children: usize,
    syn: &Segment,
    (src, dst): (&[u8], &[u8]),
) -> (bool, Option<(Vec<u8>, bool)>) {
    let flags = fo_flags();
    let said = syn.options.fastopen.as_ref();
    let exp = syn.options.fastopen_exp;
    let queue_ok = listener.fo_qlen > 0 && children < listener.fo_qlen;
    if flags & fastopen::SERVER_ENABLE == 0
        || (syn.payload.is_empty() && said.is_none())
        || !queue_ok
    {
        return (false, None);
    }
    if flags & fastopen::SERVER_COOKIE_NOT_REQD != 0 || listener.fo_no_cookie {
        return (true, None);
    }
    let knobs = FO_KNOBS.read().unwrap_or_else(|e| e.into_inner());
    let keys = listener.fo_keys.as_deref().unwrap_or(&knobs.keys);
    let Some(primary) = keys.first() else {
        return (false, None);
    };
    let fresh = || Some((fastopen::cookie(primary, src, dst).to_vec(), exp));
    match said {
        Some(cookie) if !cookie.is_empty() => match fastopen::check(keys, src, dst, cookie) {
            0 => (false, fresh()),
            1 => (true, None),
            // The backup key's: taken, and the primary's given.
            _ => (true, fresh()),
        },
        Some(_) => (false, fresh()),
        None => (false, None),
    }
}

/// The bytes of an address, as a cookie is made of them.
fn addr_bytes(addr: &IpAddress) -> &[u8] {
    match addr {
        IpAddress::Ipv4(a) => &a.0,
        IpAddress::Ipv6(a) => &a.0,
        _ => &[],
    }
}

/// The own TCP of one stack.
pub(super) struct Own {
    /// Whether the kernel has heard the counters ([`MIB`]) as this
    /// stack last changed them.
    mib_said: bool,
    /// The card's queueing discipline takes no frame (`pfifo limit 0`):
    /// what TCP sends fails ([`Conn::set_device_drops`]).
    pub(super) drops: bool,
    /// The card's queueing discipline paces flows (`fq`): so do the
    /// connections ([`Conn::set_pacing`]).
    pub(super) paces: bool,
    v4: SocketHandle,
    v6: SocketHandle,
    cfg: Config,
    conns: BTreeMap<u64, Link>,
    listeners: BTreeMap<u64, Listener>,
    /// Connections the program closed, saying goodbye on their own.
    closing: Vec<Link>,
    /// What is left to say that no connection holds.
    owed: Vec<(u64, u16, u32, Vec<u8>)>,
    /// The connections whose `tcp_info` was asked for: answered once the
    /// segments that came before the question are taken.
    info_asked: Vec<u64>,
    /// What sockets that have not connected yet were told: the connect
    /// takes it.
    early: BTreeMap<u64, Opts>,
    /// RSTs to segments that belong to nobody.
    rsts: Vec<(IpEndpoint, IpEndpoint, Out)>,
    accepted: u64,
    /// The connection the last segment was for: the next is most likely
    /// for it too, found without looking through all.
    hint: Option<u64>,
    /// When the first of `closing` has something to do, and whether one
    /// of them changed since: what else is there waits its turn, not
    /// looked at each turn (a hundred in TIME-WAIT cost each echo).
    closing_next: Option<When>,
    closing_dirty: bool,
    /// What the kernel's routes say of the way to networks
    /// (`ip route ... mtu ... advmss ...`), as it said them last.
    routes: Vec<(IpCidr, RouteMetrics)>,
}

/// The link a segment went to, to answer it alone.
#[derive(Clone, Copy)]
enum Touched {
    None,
    Conn(u64),
    Closing(usize),
    Pending(u64, usize),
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

/// The counters of the machine's TCP (`/proc/net/netstat`): of every
/// card's stack, as Linux keeps them for every interface of a namespace.
static MIB: Mutex<BTreeMap<&'static str, u64>> = Mutex::new(BTreeMap::new());

fn locked<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Own {
    /// One more of the counter `name` (`NET_INC_STATS`).
    fn mib_inc(&mut self, name: &'static str) {
        *locked(&MIB).entry(name).or_default() += 1;
        self.mib_said = false;
    }

    /// A TCP segment that arrived: to its connection, its listener, or a RST.
    fn segment(
        &mut self,
        p: &[u8],
        gso: u16,
        now: When,
        has: impl Fn(IpAddress) -> bool,
    ) -> Touched {
        let Some((src, dst, bytes)) = split(p) else {
            return Touched::None;
        };
        let Some(ps) = pseudo(src, dst) else {
            return Touched::None;
        };
        if !ps.verify(bytes) {
            return Touched::None;
        }
        let Ok(seg) = Segment::parse(bytes) else {
            return Touched::None;
        };
        if trace() {
            println!(
                "tcp-trace in {} us={} seq={} ack={} flags={:x} len={}",
                udrivers::now_ns() / 1000,
                now.0,
                seg.seq.0,
                seg.ack.0,
                seg.flags,
                seg.payload.len()
            );
        }
        let local = IpEndpoint::new(dst, seg.dst_port);
        let remote = IpEndpoint::new(src, seg.src_port);
        let ours = has(dst);
        let own = self;
        let found = own.find(local, remote);
        if let Some(link) = own.link(found) {
            link.conn.set_arrival_ecn(ecn_of(p));
            link.conn.input_gro(&seg, gso, now);
            if let Touched::Conn(sock) = found {
                own.hint = Some(sock);
            }
            return found;
        }
        if !ours {
            return Touched::None;
        }
        let is_syn =
            seg.has(tcp::wire::SYN) && !seg.has(tcp::wire::ACK) && !seg.has(tcp::wire::RST);
        let version = dst.version();
        let own_cfg = own.config_for(src);
        // The listener most particular to where it arrived.
        let listener = own
            .listeners
            .iter_mut()
            .filter(|(_, l)| l.at.port == local.port)
            .filter(|(_, l)| l.at.addr.is_unspecified() || l.at.addr == dst)
            .filter(|(_, l)| match l.only {
                Some(v) => version == v,
                None => true,
            })
            .max_by_key(|(_, l)| !l.at.addr.is_unspecified());
        if let Some((&lsock, listener)) = listener {
            if !is_syn {
                // An ACK of a handshake that is not had here, or another
                // stray: reset, as `tcp_v4_rcv` does.
                if !seg.has(tcp::wire::RST) {
                    let (rst, _) = rst_for(&seg);
                    own.rsts.push((local, remote, rst));
                }
                return Touched::None;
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
                return Touched::None;
            }
            let iss = Seq(super::isn::initial_seq(local, remote));
            let cfg = listener.opts.config(own_cfg);
            let mut conn = Conn::accept(cfg, iss, &seg, now);
            listener.opts.apply(&mut conn);
            let children =
                |l: &Link| l.fo_of == Some(lsock) && l.conn.state() == State::SynReceived;
            let count = listener.pending.iter().filter(|l| children(l)).count()
                + own.conns.values().filter(|l| children(l)).count();
            let (child, cookie) =
                try_fastopen(listener, count, &seg, (addr_bytes(&src), addr_bytes(&dst)));
            conn.set_synack_cookie(cookie);
            if child {
                conn.take_syn_data(&seg);
            }
            let mut link = Link::new(conn, local, remote, listener.window);
            link.tx_max = listener.opts.tx_max();
            link.fo_of = child.then_some(lsock);
            listener.pending.push(link);
            return Touched::Pending(lsock, listener.pending.len() - 1);
        }
        // Nobody: a RST, unless it is one.
        let (rst, send) = rst_for(&seg);
        if send {
            own.rsts.push((local, remote, rst));
        }
        Touched::None
    }

    /// The link of these ends: the last one a segment was for first.
    fn find(&self, local: IpEndpoint, remote: IpEndpoint) -> Touched {
        let same = |l: &Link| l.local == local && l.remote == remote;
        if let Some(sock) = self.hint {
            if self.conns.get(&sock).is_some_and(same) {
                return Touched::Conn(sock);
            }
        }
        if let Some((&sock, _)) = self.conns.iter().find(|(_, l)| same(l)) {
            return Touched::Conn(sock);
        }
        if let Some(i) = self.closing.iter().position(same) {
            return Touched::Closing(i);
        }
        for (&lsock, listener) in &self.listeners {
            if let Some(i) = listener.pending.iter().position(same) {
                return Touched::Pending(lsock, i);
            }
        }
        Touched::None
    }

    fn link(&mut self, at: Touched) -> Option<&mut Link> {
        match at {
            Touched::None => None,
            Touched::Conn(sock) => self.conns.get_mut(&sock),
            Touched::Closing(i) => self.closing.get_mut(i),
            Touched::Pending(l, i) => self.listeners.get_mut(&l)?.pending.get_mut(i),
        }
    }

    /// What the connections and the resets have to say now, each written
    /// where the raw socket sends it from.
    fn put_all<D: for<'d> Device<'d>>(
        &mut self,
        iface: &mut Interface<'static, D>,
        set: &mut SocketSet<'static>,
        at: Instant,
        now: When,
    ) {
        let (v4, v6) = (self.v4, self.v6);
        let (drops, paces) = (self.drops, self.paces);
        for (local, remote, out) in self.rsts.drain(..) {
            if !drops {
                put(iface, set, at, (v4, v6), local, remote, &out, [&[], &[]]);
            }
        }
        for link in self.open_links() {
            put_link(iface, set, at, (v4, v6), link, now, (drops, paces));
        }
        if self.closing_dirty || self.closing_next.is_some_and(|t| t <= now) {
            let late = instant(now);
            for link in self.closing.iter_mut() {
                // Said goodbye for too long: given up (not TIME-WAIT,
                // which waits its own time).
                let lingering = link.conn.state() != State::TimeWait;
                if lingering && link.until.is_some_and(|u| late >= u) {
                    link.conn.abort(now);
                }
                put_link(iface, set, at, (v4, v6), link, now, (drops, paces));
                link.take_events();
            }
            // What closed has said its last (a RST included).
            self.closing.retain(|l| l.conn.state() != State::Closed);
            self.closing_next = self
                .closing
                .iter()
                .flat_map(|l| [l.conn.poll_at(), l.until.map(when)])
                .flatten()
                .min();
            self.closing_dirty = false;
        }
    }

    fn push_closing(&mut self, link: Link) {
        self.closing.push(link);
        self.closing_dirty = true;
    }

    /// The links the program still has, or that wait to be accepted.
    fn open_links(&mut self) -> impl Iterator<Item = &mut Link> {
        self.conns.values_mut().chain(
            self.listeners
                .values_mut()
                .flat_map(|l| l.pending.iter_mut()),
        )
    }

    /// What the resets and the one link `touched` have to say: after each
    /// segment, the rest wait for the end of the turn.
    fn put_touched<D: for<'d> Device<'d>>(
        &mut self,
        iface: &mut Interface<'static, D>,
        set: &mut SocketSet<'static>,
        at: Instant,
        now: When,
        touched: Touched,
    ) {
        let (v4, v6) = (self.v4, self.v6);
        let (drops, paces) = (self.drops, self.paces);
        for (local, remote, out) in self.rsts.drain(..) {
            if !drops {
                put(iface, set, at, (v4, v6), local, remote, &out, [&[], &[]]);
            }
        }
        if let Some(link) = self.link(touched) {
            put_link(iface, set, at, (v4, v6), link, now, (drops, paces));
        }
        if let Touched::Closing(_) = touched {
            self.closing_dirty = true;
        }
    }
    pub(super) fn new(set: &mut SocketSet<'static>, mtu: usize) -> Own {
        let cfg = Config {
            mss: mss_of(mtu),
            ..Config::default()
        };
        Own {
            mib_said: true,
            drops: false,
            paces: false,
            v4: set.add(raw(IpVersion::Ipv4, mtu)),
            v6: set.add(raw(IpVersion::Ipv6, mtu)),
            cfg,
            conns: BTreeMap::new(),
            listeners: BTreeMap::new(),
            closing: Vec::new(),
            owed: Vec::new(),
            info_asked: Vec::new(),
            early: BTreeMap::new(),
            rsts: Vec::new(),
            accepted: 0,
            hint: None,
            routes: Vec::new(),
            closing_next: None,
            closing_dirty: false,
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
            && self.info_asked.is_empty()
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

    /// When a connection next has something to do.
    pub(super) fn poll_at(&self) -> Option<Instant> {
        let links = self
            .conns
            .values()
            .chain(self.listeners.values().flat_map(|l| l.pending.iter()));
        let mut at: Option<When> = if self.closing_dirty {
            // Changed: it goes at once, the deadlines worked out then.
            Some(When(0))
        } else {
            self.closing_next
        };
        for link in links {
            if let Some(t) = link.conn.poll_at() {
                at = Some(at.map_or(t, |a| a.min(t)));
            }
        }
        at.map(instant)
    }

    /// The settings a connection to `remote` is made with: the
    /// machine's, and what the route to it says.
    fn config_for(&self, remote: IpAddress) -> Config {
        let mut cfg = config(self.mss_for(remote));
        cfg.net_header = match remote {
            IpAddress::Ipv6(_) => 40,
            _ => 20,
        };
        if let Some(m) = self.route_to(remote) {
            m.apply(&mut cfg);
        }
        if cfg.mtu_probing > 1 && cfg.path_mtu == 0 {
            // Probing starts from the card's MTU.
            cfg.path_mtu = self.mss_for(remote) as u32 + cfg.net_header + 20;
        }
        cfg
    }

    /// What the most particular route to `remote` says, if anything.
    fn route_to(&self, remote: IpAddress) -> Option<RouteMetrics> {
        self.routes
            .iter()
            .filter(|(c, _)| c.contains_addr(&remote))
            .max_by_key(|(c, _)| c.prefix_len())
            .map(|&(_, m)| m)
    }

    /// The route to `cidr` says `metrics` now (nothing, to forget it):
    /// what connects after goes by it, and connections that go by it
    /// take its MTU with their next segment (`ip route change`).
    pub(super) fn route_metrics(&mut self, cidr: IpCidr, metrics: RouteMetrics) {
        self.routes.retain(|(c, _)| *c != cidr);
        if metrics != RouteMetrics::default() {
            self.routes.push((cidr, metrics));
        }
        let mut mtus = Vec::new();
        for (&id, link) in &self.conns {
            let addr = link.remote.addr;
            if !cidr.contains_addr(&addr) {
                continue;
            }
            let mtu = self.route_to(addr).map_or(0, |m| m.mtu);
            let mtu = if mtu == 0 {
                self.mss_for(addr) as u32
                    + if addr.version() == IpVersion::Ipv6 {
                        60
                    } else {
                        40
                    }
            } else {
                mtu
            };
            mtus.push((id, mtu));
        }
        for (id, mtu) in mtus {
            if let Some(link) = self.conns.get_mut(&id) {
                link.conn.set_route_mtu(mtu);
            }
        }
    }

    /// The card carries IP packets of up to `mtu` bytes now: what
    /// connects after offers and sends segments to fit them.
    pub(super) fn card_mtu(&mut self, mtu: usize) {
        self.cfg.mss = mss_of(mtu);
    }

    fn mss_for(&self, remote: IpAddress) -> u16 {
        match remote {
            // An IPv6 header is 20 bytes longer.
            IpAddress::Ipv6(_) => self.cfg.mss.saturating_sub(20),
            _ => self.cfg.mss,
        }
    }
}

/// The MSS of an IPv4 segment in a packet of `mtu` bytes.
fn mss_of(mtu: usize) -> u16 {
    mtu.saturating_sub(IP4_LEN + 20).min(u16::MAX as usize) as u16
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

/// Everything `link` has to say now, into the raw sockets.
fn put_link<D: for<'d> Device<'d>>(
    iface: &mut Interface<'static, D>,
    set: &mut SocketSet<'static>,
    at: Instant,
    raws: (SocketHandle, SocketHandle),
    link: &mut Link,
    now: When,
    (drops, paces): (bool, bool),
) {
    let (local, remote, window) = (link.local, link.remote, link.window);
    let trace = trace();
    link.conn.set_device_drops(drops);
    link.conn.set_pacing(paces);
    link.conn.output_each(now, |conn, out| {
        if drops {
            // The card's queue holds nothing: a pure ACK or a RST is
            // lost there too.
            return;
        }
        if trace {
            println!(
                "tcp-trace out {} seq={} ack={} flags={:x} len={} wnd={} rxq={} kwin={}",
                udrivers::now_ns() / 1000,
                out.seq.0,
                out.ack.0,
                out.flags,
                out.len(),
                out.window,
                conn.recv_queue(),
                window
            );
        }
        let more = conn.payload_of(out);
        put(iface, set, at, raws, local, remote, out, [more.0, more.1]);
    });
}

/// `out` from `local` to `remote`, written straight into the raw socket
/// of its version. Lost when even after a poll there is no room: the
/// timer sends it again.
fn put<D: for<'d> Device<'d>>(
    iface: &mut Interface<'static, D>,
    set: &mut SocketSet<'static>,
    at: Instant,
    (v4, v6): (SocketHandle, SocketHandle),
    local: IpEndpoint,
    remote: IpEndpoint,
    out: &Out,
    more: [&[u8]; 2],
) {
    let seg = out.segment(local.port, remote.port);
    let (handle, ip) = match (local.addr, remote.addr) {
        (IpAddress::Ipv4(_), IpAddress::Ipv4(_)) => (v4, IP4_LEN),
        (IpAddress::Ipv6(_), IpAddress::Ipv6(_)) => (v6, IP6_LEN),
        _ => return,
    };
    let len = ip + seg.len() + more[0].len() + more[1].len();
    if !set.get::<RawSocket>(handle).can_send() {
        let _ = iface.poll(set, at);
    }
    if let Ok(buf) = set.get::<RawSocket>(handle).send(len) {
        packet_into(local, remote, &seg, more, buf);
        // Its ECN codepoint, which the raw socket keeps for the header
        // smoltcp writes again.
        match buf[0] >> 4 {
            4 => buf[1] = out.ecn & 3,
            _ => buf[1] = (buf[1] & 0x0f) | ((out.ecn & 3) << 4),
        }
    }
}

/// The ECN field of IP packet `p`.
fn ecn_of(p: &[u8]) -> u8 {
    match p.first().map(|b| b >> 4) {
        Some(4) => p.get(1).map_or(0, |tos| tos & 3),
        Some(6) => p.get(1).map_or(0, |b| (b >> 4) & 3),
        _ => 0,
    }
}

/// The IP packet of `seg` from `local` to `remote` into `p`, which is
/// exactly its size.
fn packet_into(
    local: IpEndpoint,
    remote: IpEndpoint,
    seg: &Segment,
    more: [&[u8]; 2],
    p: &mut [u8],
) {
    match (local.addr, remote.addr) {
        (IpAddress::Ipv4(src), IpAddress::Ipv4(dst)) => {
            let total = p.len();
            p[..2].copy_from_slice(&[0x45, 0]);
            p[2..4].copy_from_slice(&(total as u16).to_be_bytes());
            // No id, don't fragment, as Linux sends TCP.
            p[4..12].copy_from_slice(&[0, 0, 0x40, 0, 64, 6, 0, 0]);
            p[12..16].copy_from_slice(&src.0);
            p[16..20].copy_from_slice(&dst.0);
            // The checksum stays 0: smoltcp writes the header again, and
            // sums it then.
            seg.emit_into_with(
                &Pseudo::V4 {
                    src: src.0,
                    dst: dst.0,
                },
                &mut p[IP4_LEN..],
                more,
            );
        }
        (IpAddress::Ipv6(src), IpAddress::Ipv6(dst)) => {
            let tcp = p.len() - IP6_LEN;
            p[..4].copy_from_slice(&[0x60, 0, 0, 0]);
            p[4..6].copy_from_slice(&(tcp as u16).to_be_bytes());
            p[6..8].copy_from_slice(&[6, 64]);
            p[8..24].copy_from_slice(&src.0);
            p[24..40].copy_from_slice(&dst.0);
            seg.emit_into_with(
                &Pseudo::V6 {
                    src: src.0,
                    dst: dst.0,
                },
                &mut p[IP6_LEN..],
                more,
            );
        }
        _ => {}
    }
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

/// The Fast Open the kernel said `sock`'s connect opens with, if it did.
fn own_fastopen(
    kept: &mut Option<(u64, super::tcp::FastOpen)>,
    sock: u64,
) -> Option<super::tcp::FastOpen> {
    kept.take().filter(|(s, _)| *s == sock).map(|(_, fo)| fo)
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
        let early = own.early.remove(&sock).unwrap_or_default();
        let cfg = early.config(own.config_for(addr));
        // A connection between the same two ends that waits out its
        // TIME-WAIT gives way to the new one (`tcp_twsk_unique`).
        own.closing.retain(|l| {
            !(l.local == local && l.remote == remote && l.conn.state() == State::TimeWait)
        });
        let fo = own_fastopen(&mut self.streams.fastopen, sock);
        let own = self.own();
        let conn = match fo {
            Some(fo) => {
                let mut conn = Conn::connect_fastopen(cfg, iss, now, fo.option, &fo.data);
                conn.set_write_pending(fo.waits);
                conn
            }
            None => Conn::connect(cfg, iss, now),
        };
        let mut link = Link::new(conn, local, remote, window);
        link.written = link.conn.send_queue() as u64;
        early.apply(&mut link.conn);
        link.tx_max = early.tx_max();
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
        // `inet_listen`: every listener takes Fast Open, its backlog of
        // children, when the machine says so.
        let flags = fo_flags();
        let wo = fastopen::SERVER_WO_SOCKOPT1 | fastopen::SERVER_ENABLE;
        let fo_qlen = if flags & wo == wo {
            backlog.min(SOMAXCONN)
        } else {
            0
        };
        self.own().listeners.insert(
            sock,
            Listener {
                at,
                only,
                backlog: backlog.clamp(1, BACKLOG_MAX),
                window,
                opts: Opts::default(),
                pending: Vec::new(),
                fo_qlen,
                fo_no_cookie: false,
                fo_keys: None,
            },
        );
    }

    /// `SOCKOPT`: an option of a connection or of a listener.
    pub(super) fn own_sockopt(&mut self, sock: u64, m: &[u8]) -> Result<bool, Refused> {
        if m.len() < HEADER_LEN + 12 {
            return Err(Refused::Malformed);
        }
        let word = |at: usize| u32::from_le_bytes([m[at], m[at + 1], m[at + 2], m[at + 3]]);
        let (level, opt, value) = (word(16), word(20), word(24) as i32);
        let bytes = &m[HEADER_LEN + 12..];
        let own = self.own();
        // A listener's Fast Open.
        if let Some(listener) = own.listeners.get_mut(&sock) {
            match (level, opt) {
                // `TCP_FASTOPEN`: its queue (`fastopen_queue_tune`).
                (6, 23) => listener.fo_qlen = (value.max(0) as usize).min(SOMAXCONN),
                (6, 34) => listener.fo_no_cookie = value != 0,
                (6, 33) => {
                    let keys: Vec<fastopen::Key> = bytes
                        .chunks_exact(16)
                        .filter_map(|k| k.try_into().ok())
                        .collect();
                    if !keys.is_empty() {
                        listener.fo_keys = Some(keys);
                    }
                }
                _ => {}
            }
        }
        if level == 6 && (0x7e10..=0x7e17).contains(&opt) {
            if let Some(link) = own.conns.get_mut(&sock) {
                link.stamps
                    .push_back((link.written, value as u32, opt & 7, false));
            }
            return Ok(true);
        }
        if (level, opt) == (6, SOCKOPT_ZEROCOPY) {
            if let Some(link) = own.conns.get_mut(&sock) {
                link.zerocopy.push_back((link.written, value as u32));
            }
            return Ok(true);
        }
        // `MSG_EOR`: the record written so far ends; `MSG_MORE` of the
        // sends that follow; `TCP_CORK`.
        if matches!(
            (level, opt),
            (6, 0x7e01) | (6, 0x7e02) | (6, 0x7e04) | (6, 3)
        ) {
            if let Some(link) = own.conns.get_mut(&sock) {
                match opt {
                    0x7e01 => link.conn.mark_eor(),
                    0x7e02 => link.conn.set_more(value != 0),
                    // A write found no room (`SOCK_NOSPACE`).
                    0x7e04 => link.conn.set_nospace(),
                    _ => link.conn.set_cork(value != 0),
                }
            }
            return Ok(true);
        }
        // `SO_LINGER` of no time: the close that comes resets.
        if (level, opt) == (1, 13) {
            if let Some(link) = own.conns.get_mut(&sock) {
                link.resets = value == 0;
            }
            return Ok(false);
        }
        let mut opts = Opts::default();
        match (level, opt) {
            (6, 1) => opts.nodelay = Some(value != 0),
            (1, 8) => opts.rcvbuf = Some(value.max(0) as u32),
            (6, 2) => opts.maxseg = (value > 0).then(|| value.min(u16::MAX as i32) as u16),
            (6, 7) => opts.syn_retries = Some(value.clamp(1, 127) as u32),
            (6, 25) => opts.lowat = Some(value as u32),
            (6, 18) => opts.user_timeout = Some(value.max(0) as u32),
            (1, 7) => opts.sndbuf = Some(value.max(0) as u32),
            // What it does not follow yet.
            _ => return Ok(false),
        }
        if let Some(listener) = own.listeners.get_mut(&sock) {
            opts.over(&mut listener.opts);
            return Ok(false);
        }
        let Some(link) = own.conns.get_mut(&sock) else {
            // Before its connect: the connect takes it. A stack holds a
            // few of them at most.
            if own.early.len() >= STREAMS_MAX && !own.early.contains_key(&sock) {
                return Err(Refused::NoSocket);
            }
            opts.over(own.early.entry(sock).or_default());
            return Ok(false);
        };
        opts.apply(&mut link.conn);
        if (level, opt) == (1, 7) {
            // More room now is said at once (`sk_stream_write_space`).
            link.tx_max = opts.tx_max();
            link.acked = link.acked.max(1);
            // What a write may take is said again at once: the kernel
            // waits for it.
            link.room_said = Some((u64::MAX, 0, false));
        }
        if opt == 25 {
            // Said again at once, even if the same: the kernel waits.
            link.room_said = Some((u64::MAX, 0, false));
        }
        // Something may go now that waited for Nagle.
        Ok(true)
    }

    /// `OP_INFO`: the connection's `struct tcp_info`, as an `INFO` record.
    pub(super) fn own_info(&mut self, sock: u64) -> Result<bool, Refused> {
        // Not now: a segment the program sent before it asked (packetdrill's
        // injected SYN-ACK) may be waiting to be taken in this turn.
        let own = self.own();
        own.conns.get(&sock).ok_or(Refused::NoSocket)?;
        own.info_asked.push(sock);
        Ok(true)
    }

    pub(super) fn own_write(&mut self, sock: u64, bytes: &[u8]) -> Result<bool, Refused> {
        let link = self.own().conns.get_mut(&sock).ok_or(Refused::NoSocket)?;
        if bytes.len() > link.credit {
            return Err(Refused::Full);
        }
        link.credit -= bytes.len();
        link.written += bytes.len() as u64;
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
                own.push_closing(link);
                resets = true;
            }
            return Some(resets);
        }
        own.early.remove(&sock);
        let mut link = own.conns.remove(&sock)?;
        match link.conn.state() {
            State::Closed => return Some(false),
            // Over both ways: nothing more to say, but a FIN sent again
            // is still answered.
            State::TimeWait => {
                own.push_closing(link);
                return Some(false);
            }
            _ => {}
        }
        // `tcp_close`: bytes the program did not read reset it.
        if link.conn.recv_queue() > 0 || link.resets {
            link.conn.abort(when(now));
        } else {
            link.conn.close_orphan();
        }
        link.until = Some(now + LINGER);
        own.push_closing(link);
        Some(true)
    }

    /// What an ICMP message said of a segment of the own TCP's, from the
    /// port `local` to `to`, that started at `seq` (`tcp_v4_err`,
    /// `tcp_v6_err`).
    pub(super) fn own_icmp(&mut self, local: u16, to: IpEndpoint, seq: u32, says: Icmp) {
        let now = when(self.now);
        let Some(own) = self.own.as_mut() else {
            return;
        };
        let ours = |l: &Link| l.local.port == local && l.remote == to;
        // A message of a connection that is not about what it has in
        // flight is no news of it, only counted (`tcp_v4_err`).
        let (mut found, mut fits) = (false, false);
        let links = own
            .conns
            .values()
            .chain(own.listeners.values().flat_map(|l| l.pending.iter()));
        for link in links.filter(|l| ours(l)) {
            found = true;
            fits |= link.conn.icmp_in_window(seq);
        }
        if found && !fits && says != Icmp::Nothing {
            own.mib_inc("OutOfWindowIcmps");
        }
        let (why, bytes, drops) = match says {
            Icmp::Nothing => return,
            Icmp::TooBig(mss) => {
                // The way is narrower than thought: what goes on it is
                // cut to it, half made or not.
                let links = own.conns.values_mut().chain(
                    own.listeners
                        .values_mut()
                        .flat_map(|l| l.pending.iter_mut()),
                );
                for link in links.filter(|l| ours(l)) {
                    if link.conn.icmp_in_window(seq) {
                        link.conn.path_mss(mss, now);
                    }
                }
                // What goes again goes now, not at the next timer.
                self.own_send(now);
                return;
            }
            Icmp::Error { why, bytes, drops } => (why, bytes, drops),
        };
        // A connection half made on a listener, not yet a socket of its
        // own (no Fast Open child), is forgotten when the message is of
        // no way there (`tcp_req_err`); it was never said to anybody.
        for listener in own.listeners.values_mut() {
            listener.pending.retain(|l| {
                !(drops
                    && ours(l)
                    && l.fo_of.is_none()
                    && l.conn.state() == State::SynReceived
                    && l.conn.icmp_in_window(seq))
            });
        }
        // A Fast Open child the peer has not acknowledged yet is done
        // with, with the error the message means, though it waits to be
        // accepted (`tcp_v4_err` on `TCP_SYN_RECV`): what it read is read
        // first, then the error.
        for link in own.conns.values_mut() {
            if drops
                && ours(link)
                && link.fo_of.is_some()
                && link.conn.state() == State::SynReceived
                && link.conn.icmp_in_window(seq)
            {
                link.conn.done();
                link.failed = Some(why);
                link.failed_said = Some(bytes);
            }
        }
        let in_window = own
            .conns
            .values()
            .any(|l| ours(l) && l.conn.icmp_in_window(seq));
        if in_window {
            self.own_unreachable(local, to, why, bytes);
        }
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
        let at = self.now;
        let Stack {
            iface, set, own, ..
        } = self;
        let own = own.as_mut().expect("on");
        let (v4, v6) = (own.v4, own.v6);
        // Each segment where the raw socket keeps it, no copy; and what
        // it has to say goes after it, as Linux answers skb by skb: an
        // ACK every second segment, not one for a whole turn's, which a
        // sender counting ACKs (slow start by ACK, as BSD's) would grow
        // by one segment a round trip.
        for handle in [v4, v6] {
            loop {
                let touched;
                {
                    let mut socket = set.get::<RawSocket>(handle);
                    // With the GSO size of the frame it came in, when the
                    // card joined segments (a TUN card's virtio header).
                    let Ok((gso, p)) = socket.recv_tagged() else {
                        break;
                    };
                    touched = own.segment(p, gso, now, |addr| iface.has_ip_addr(addr));
                }
                own.put_touched(iface, set, at, now, touched);
            }
        }
        for link in own.open_links() {
            if link.conn.poll_at().is_some_and(|t| t <= now) {
                link.conn.poll(now);
            }
        }
        if own.closing_next.is_some_and(|t| t <= now) {
            for link in own.closing.iter_mut() {
                if link.conn.poll_at().is_some_and(|t| t <= now) {
                    link.conn.poll(now);
                }
            }
            own.closing_dirty = true;
        }
        self.own_send(now);
    }

    /// Everything the connections have to send, into the raw sockets.
    fn own_send(&mut self, now: When) {
        let at = self.now;
        let Stack {
            iface, set, own, ..
        } = self;
        let own = own.as_mut().expect("on");
        own.put_all(iface, set, at, now);
        for link in own.open_links() {
            link.take_events();
        }
        let _ = iface.poll(set, at);
    }

    /// `EVENTS` of the own TCP.
    pub(super) fn own_events(&mut self, m: &mut Vec<u8>) -> Arrived {
        start_events(m);
        let now = self.now;
        let mut drained = false;
        let more = self.own_fill(m, &mut drained);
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

    fn own_fill(&mut self, m: &mut Vec<u8>, drained: &mut bool) -> bool {
        let own = self.own.as_mut().expect("on");
        // The counters, once changed: before the news of the sockets, as
        // what changed them came first.
        if !own.mib_said {
            let mut said = Vec::new();
            for (name, value) in locked(&MIB).iter() {
                said.push(name.len() as u8);
                said.extend_from_slice(name.as_bytes());
                said.extend_from_slice(&value.to_le_bytes());
            }
            if !fits(m, said.len()) {
                return true;
            }
            push_event(m, 0, EV_MIB, 0, &said);
            own.mib_said = true;
        }
        // What the connect said before it got here (no way, no room).
        own.owed.append(&mut self.streams.owed);
        if !own.info_asked.is_empty() {
            let now = when(self.now);
            for sock in core::mem::take(&mut own.info_asked) {
                if let Some(link) = own.conns.get(&sock) {
                    let bytes = link.conn.info(now).bytes().to_vec();
                    own.owed.push((sock, EV_INFO, 0, bytes));
                }
            }
        }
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
                let tx_max = listener.pending[i].tx_max as u32;
                push_event(m, sock, what, tx_max, &bytes[..len]);
                let mut link = listener.pending.swap_remove(i);
                link.connected = false;
                link.credit = link.tx_max;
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
                // What its SYN-ACK said of Fast Open, for the kernel's
                // cache of cookies, ahead of the news.
                if let Some(said) = link.conn.take_fastopen_said() {
                    let (cookie, exp) = said.cookie.unwrap_or_default();
                    let flags = exp as u8 | (said.syn_drop as u8) << 1;
                    let mut bytes = vec![flags, said.try_exp];
                    bytes.extend_from_slice(&cookie);
                    push_event(m, sock, EV_FASTOPEN, said.mss as u32, &bytes);
                }
                link.connecting = false;
                link.connected = false;
                // What the SYN carried and is not acknowledged yet is
                // still held.
                link.credit = link.tx_max - link.conn.send_queue().min(link.tx_max);
                link.acked = 0;
                let from = match link.local.addr {
                    IpAddress::Ipv6(from) => from.0.to_vec(),
                    _ => Vec::new(),
                };
                push_event(m, sock, EV_CONNECTED, link.credit as u32, &from);
            }
            // A new urgent mark, ahead of the bytes it is among.
            if let Some(at) = link.conn.take_urgent() {
                if !fits(m, 0) {
                    more = true;
                    break;
                }
                push_event(m, sock, EV_URG, at, &[]);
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
                // The bytes go straight into the message, after their
                // record's head: no buffer between, none zeroed.
                let head = m.len();
                push_event(m, sock, EV_BYTES, 0, &[]);
                let n = link.conn.recv_append(m, room);
                m[head + 10..head + 12].copy_from_slice(&(n as u16).to_le_bytes());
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
            // `SO_TIMESTAMPING`: a stamped byte handed to the device
            // (`SCM_TSTAMP_SCHED`, then `SND`), and acknowledged (`ACK`).
            let sent = link.taken + link.conn.sent_ahead() as u64;
            for stamp in link.stamps.iter_mut() {
                let (end, key, bits, ref mut out) = *stamp;
                if *out {
                    continue;
                }
                if sent < end {
                    break;
                }
                if !fits(m, 2 * (RECORD_LEN + 1)) {
                    more = true;
                    break;
                }
                if bits & 1 != 0 {
                    push_event(m, sock, EV_TSTAMP, key, &[1]);
                }
                if bits & 2 != 0 {
                    push_event(m, sock, EV_TSTAMP, key, &[0]);
                }
                *out = true;
            }
            while let Some(&(end, key, bits, out)) = link.stamps.front() {
                if more || !out {
                    break;
                }
                if bits & 4 != 0 {
                    if link.taken < end {
                        break;
                    }
                    if !fits(m, 1) {
                        more = true;
                        break;
                    }
                    push_event(m, sock, EV_TSTAMP, key, &[2]);
                }
                link.stamps.pop_front();
            }
            if more {
                break;
            }
            // The `MSG_ZEROCOPY` sends the peer has whole.
            while let Some(&(end, id)) = link.zerocopy.front() {
                if link.taken < end {
                    break;
                }
                if !fits(m, 0) {
                    more = true;
                    break;
                }
                push_event(m, sock, EV_ZEROCOPY, id, &[]);
                link.zerocopy.pop_front();
            }
            if more {
                break;
            }
            if let Some(why) = link.failed.take() {
                let info = link.conn.info(when(self.now)).bytes();
                // Two records: the `INFO` and the failure.
                if !fits(m, info.len() + RECORD_LEN + 2) {
                    link.failed = Some(why);
                    more = true;
                    break;
                }
                // What `TCP_INFO` says of the socket from now on: the
                // connection's last, as Linux keeps it in the socket.
                push_event(m, sock, EV_INFO, 0, &info);
                let said = link.failed_said.take();
                push_event(
                    m,
                    sock,
                    EV_FAILED,
                    why,
                    said.as_ref().map_or(&[][..], |s| &s[..]),
                );
                gone.push(sock);
                continue;
            }
            // Acknowledged bytes are room again, a quarter at a time.
            if link.conn.may_send() || link.acked > 0 {
                let cap = link.cap();
                let free = cap - link.conn.send_queue().min(cap);
                let grant = free.saturating_sub(link.credit);
                if grant >= cap / 4 {
                    if !fits(m, 0) {
                        more = true;
                        break;
                    }
                    push_event(m, sock, EV_CREDIT, grant as u32, &[]);
                    link.credit += grant;
                    link.acked = 0;
                }
            }
            // What a write may take, while the send buffer or
            // `TCP_NOTSENT_LOWAT` bounds it (and once more when neither
            // does).
            let key = (link.conn.room_key(), link.written);
            if (link.conn.may_send() || link.room_said.is_some()) && link.room_key != Some(key) {
                link.room_key = Some(key);
                let (room, writable, bound) = link.conn.write_room_bound(link.cap() as u32);
                let now = if bound {
                    (link.written, room, writable)
                } else {
                    (link.written, u32::MAX, true)
                };
                let gone = now.1 == u32::MAX;
                // While it is not writable, more room is not said: a writer
                // waits for a third of the buffer to be free.
                let little = link.room_said.is_some_and(|(at, was, w)| {
                    !w && !now.2 && at == now.0 && !gone && was != u32::MAX && now.1 >= was
                });
                if !little && link.room_said != Some(now) && !(gone && link.room_said.is_none()) {
                    if !fits(m, 9) {
                        link.room_key = None;
                        more = true;
                        break;
                    }
                    let mut said = [0u8; 9];
                    said[..8].copy_from_slice(&now.0.to_le_bytes());
                    // Bit 1: the mark is in force, and a write since is not
                    // writable until said again.
                    let strict = link.conn.notsent_lowat() != u32::MAX;
                    said[8] = now.2 as u8 | (strict as u8) << 1;
                    push_event(m, sock, EV_ROOM, now.1, &said);
                    link.room_said = (!gone).then_some(now);
                }
            }
        }
        for sock in gone {
            own.conns.remove(&sock);
        }
        more
    }
}
