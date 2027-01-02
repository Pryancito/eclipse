//! Stream sockets whose stack is a process. What the kernel and the stack
//! say to each other is in the module above.
//!
//! The connection is the stack's. What is here is what a program can ask
//! without waiting for it: the bytes that arrived and were not read yet,
//! how many the stack still takes, the connections nobody accepted yet,
//! and the error a failed connection left behind.

use super::*;

mod fastopen;
mod tstamp;
pub use fastopen::key_text as fastopen_key_text;
pub use fastopen::{forget as forget_fastopen_cookie, kept as fastopen_kept};
pub use fastopen::{forget_all as forget_fastopen_cookies, key_bytes as fastopen_key_bytes};

/// `setsockopt`'s level of the options of every socket, and the one
/// that lets a port be taken again.
const SOL_SOCKET: usize = 1;
const SO_REUSEADDR: usize = 2;
/// `SO_ZEROCOPY`.
const SO_ZEROCOPY: usize = 60;

/// The most credit a stack is believed to give: a stack that says more
/// would have the kernel queue messages without end.
const CREDIT_MAX: usize = 16 * 1024 * 1024;

/// The most connections a listener holds for a program that does not
/// accept them: past this, the stack is told to close what it makes.
const WAITING_MAX: usize = 256;

/// Where a stream socket is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    /// Not connected and not listening: new, or its connect failed.
    Fresh,
    /// `CONNECT` went and nothing came back yet.
    Connecting,
    /// Connected.
    Open,
    /// Taking connections.
    Listening,
    /// It was connected, and the connection is gone.
    Over,
}

/// What a stream socket shares with the stack's link.
pub(super) struct Stream {
    /// `READABLE`, `WRITABLE` and `ERROR` as [`readable`], [`writable`]
    /// and [`failed`] say. Changed under `inner`.
    bus: Arc<Mutex<EventBus>>,
    inner: Mutex<Inner>,
    /// An `AF_INET6` socket's, and so are the connections that arrive on
    /// it: which table lists it.
    v6: bool,
}

struct Inner {
    phase: Phase,
    /// `MSG_ZEROCOPY`: the number of the next send, and what the error
    /// queue holds: ranges of sends the peer has, oldest first.
    zckey: u32,
    /// The stream bytes taken off the queue, urgent ones too, and where
    /// the urgent byte is among them (`urg_seq`, `EV_URG`).
    taken: u32,
    urg: Option<u32>,
    errq: VecDeque<tstamp::ErrItem>,
    /// `SO_TIMESTAMPING`.
    stamping: tstamp::Stamping,
    /// What the SYN of a blocking `TCP_FASTOPEN_CONNECT` write took: the
    /// write waits for the connection, and is that much once it is made,
    /// or the error it ended with (`blocking-connect-bypass-errno.pkt`).
    syn_took: Option<usize>,
    /// The last `struct tcp_info` the stack said, and how many it said.
    info: Option<Vec<u8>>,
    infos: u64,
    /// What arrived, in the pieces it arrived in.
    chunks: VecDeque<Vec<u8>>,
    /// How much of the first piece was read already.
    read_at: usize,
    /// The last small piece that was read whole, empty, for the next
    /// bytes that fit in it: a request and its answer, one after the
    /// other, do not reserve and free a piece each.
    spare: Option<Vec<u8>>,
    /// The bytes in `chunks` not read yet.
    queued: usize,
    /// What `listen(2)` was told: how many connections the stack is asked
    /// to have ready to take at once.
    backlog: u16,
    /// The bytes read since the stack was last told (`WINDOW`).
    unsaid: usize,
    /// The bytes the stack still takes.
    credit: usize,
    /// The bytes written to the stack that it has not given back as
    /// credit yet: sent and not acknowledged, or not sent (`SIOCOUTQ`).
    outq: usize,
    /// Every byte written to the stack, and what it last said of
    /// `TCP_NOTSENT_LOWAT` (`EV_ROOM`).
    written: u64,
    room: Option<own_opts::Room>,
    rooms: u64,
    /// The stack was told that a write found no room, and has not said
    /// writable since.
    nospace: bool,
    /// The most credit it holds at once: to another program of this
    /// machine, what its `SO_SNDBUF` and the peer's receive window let
    /// wait unread.
    limit: usize,
    /// How much read is said back at once at most: half of what the
    /// writer of this machine holds, when its `SO_SNDBUF` made that
    /// less than this end's window.
    say_at: usize,
    /// The peer will send no more.
    eof: bool,
    /// This end said that it sends no more before the peer did: the
    /// connection's port is kept for a while after the socket is gone
    /// (`TIME_WAIT`).
    first: bool,
    /// What `SO_ERROR` answers, and the next read or write.
    error: Option<LxError>,
    port: Option<u16>,
    /// Whether `port` is this socket's in the table: its own, or for a
    /// connection that arrived on a listener the listener's, which it
    /// has as the listener had it.
    holds_port: bool,
    /// `SO_REUSEADDR`, as it was said last: what the socket takes its
    /// port with.
    reuse: bool,
    /// The address of 127.0.0.0/8 it was bound to, when it was: a socket
    /// of this machine alone, which the stack is not told of.
    here: Option<Ipv4Address>,
    /// The address of a card's it was bound to, when it was: a
    /// connection it makes is from that address, which the stack is told.
    bound: Option<IpAddress>,
    /// An `AF_INET6` socket that was told to carry IPv6 alone
    /// (`IPV6_V6ONLY`), which it can be told until it has a port; and so
    /// are the connections that arrive on it.
    only6: bool,
    /// Its own address in a connection to another program of this
    /// machine, where it is not the stack's.
    local: Option<IpAddress>,
    /// Its own address in a connection of IPv6 that the stack carries:
    /// which of the card's, as the stack said.
    at: Option<Ipv6Address>,
    remote: Option<IpEndpoint>,
    flags: OpenFlags,
    read_closed: bool,
    write_closed: bool,
    /// The connections that arrived and nobody accepted yet.
    waiting: VecDeque<(u64, Arc<Stream>)>,
    /// What `listen(2)` was told as it was told it: `sk_acceptq_is_full`
    /// holds one more than that, so `listen(fd, 0)` takes one.
    told_backlog: u16,
    /// Connects of this machine that found the queue full
    /// (`sk_acceptq_is_full`: the SYN is not answered): each the socket,
    /// the address it went to, where from, and whether as IPv6. An
    /// accept lets the first in.
    held: VecDeque<(u64, IpAddress, IpEndpoint, bool)>,
    patience: Patience,
    /// The `CONNECT` the stack was sent, while it is `Connecting` through
    /// the stack: what the next stack is told when this one dies first.
    redial: Option<Vec<u8>>,
    /// The stack died while the connection was being made: it waits for
    /// the next, which is told `redial` ([`Stream::redial_now`]), or is
    /// given up when none comes ([`Stream::give_up_redial`]).
    stranded: bool,
    /// A connect of `TCP_FASTOPEN_CONNECT` that waits for the first write
    /// to send its SYN, with the data (`DEFER_CONNECT`): the `CONNECT` to
    /// send then.
    deferred: Option<Vec<u8>>,
    /// `SS_CONNECTED`: a connect waited for it, or it was accepted. A
    /// `sendto(MSG_FASTOPEN)` of a connection that was not, is a send
    /// like any (the first; `EISCONN` from then on).
    ss_connected: bool,
    /// `SOCK_BINDPORT_LOCK`: `bind` was asked for this port by number,
    /// which a disconnect leaves it.
    port_asked: bool,
    /// What it takes unread: [`STREAM_WINDOW`] from the stack, more from
    /// another program of this machine, whose buffers Linux grows that
    /// far (`tcp_rmem`'s autotuning on `lo`).
    window: usize,
    /// This machine was said to it as `::1` (bound to, connected to, or
    /// connected from): shown so, as Linux shows it, and not as the
    /// 127.0.0.1 it is here.
    lo6: bool,
}

/// What a listener had queued when it stopped: the connections nobody
/// took, and the connects still waiting for room.
type Queue = (
    VecDeque<(u64, Arc<Stream>)>,
    VecDeque<(u64, IpAddress, IpEndpoint, bool)>,
);

impl Inner {
    /// Empty the listener's queues.
    fn take_queue(&mut self) -> Queue {
        (
            core::mem::take(&mut self.waiting),
            core::mem::take(&mut self.held),
        )
    }

    fn new(phase: Phase) -> Inner {
        Inner {
            phase,
            info: None,
            zckey: 0,
            taken: 0,
            urg: None,
            errq: VecDeque::new(),
            stamping: tstamp::Stamping::default(),
            syn_took: None,
            infos: 0,
            chunks: VecDeque::new(),
            read_at: 0,
            spare: None,
            queued: 0,
            backlog: LISTEN_BACKLOG,
            unsaid: 0,
            credit: 0,
            outq: 0,
            written: 0,
            room: None,
            rooms: 0,
            nospace: false,
            limit: CREDIT_MAX,
            say_at: usize::MAX,
            eof: false,
            first: false,
            error: None,
            port: None,
            holds_port: false,
            reuse: false,
            here: None,
            bound: None,
            only6: false,
            local: None,
            at: None,
            remote: None,
            flags: OpenFlags::RDWR,
            read_closed: false,
            write_closed: false,
            waiting: VecDeque::new(),
            told_backlog: LISTEN_BACKLOG,
            held: VecDeque::new(),
            patience: Patience::default(),
            redial: None,
            stranded: false,
            deferred: None,
            ss_connected: false,
            port_asked: false,
            window: STREAM_WINDOW,
            lo6: false,
        }
    }

    /// `n` bytes left the queue. How many to tell the stack it may send,
    /// when it is time to: half a window at once, so a program that reads
    /// a little at a time does not send a message for each.
    fn consumed(&mut self, n: usize) -> Option<u32> {
        self.unsaid += n;
        if self.unsaid >= (self.window / 2).min(self.say_at) {
            Some(core::mem::take(&mut self.unsaid) as u32)
        } else {
            None
        }
    }

    /// How many queued bytes come before the urgent one, if it is
    /// among them or still to come.
    fn before_urgent(&self) -> Option<usize> {
        let ahead = self.urg?.wrapping_sub(self.taken);
        (ahead < 1 << 31).then_some(ahead as usize)
    }

    /// [`copy_out`](Self::copy_out) as `tcp_recvmsg` reads with
    /// `SO_OOBINLINE` off: up to the urgent byte, which a taking read at
    /// it steps over. How many, or `None` when the urgent byte was all
    /// there was.
    fn read_out(&mut self, data: &mut [u8], take: bool) -> Option<usize> {
        let mut data = data;
        match self.before_urgent() {
            Some(0) => {
                let mut byte = [0u8];
                self.copy_out(&mut byte, true);
                self.unsaid += 1;
                self.urg = None;
                if self.queued == 0 {
                    return None;
                }
            }
            Some(ahead) if ahead < data.len() => data = &mut data[..ahead],
            _ => {}
        }
        Some(self.copy_out(data, take))
    }

    /// Copy the first unread bytes into `data`, and take them off the
    /// queue when `take` says so. How many.
    fn copy_out(&mut self, data: &mut [u8], take: bool) -> usize {
        let mut done = 0;
        let mut at = self.read_at;
        for chunk in &self.chunks {
            if done == data.len() {
                break;
            }
            let n = (chunk.len() - at).min(data.len() - done);
            data[done..done + n].copy_from_slice(&chunk[at..at + n]);
            done += n;
            at = 0;
        }
        if take {
            let mut left = done;
            while left > 0 {
                let first = self.chunks.front().map_or(0, Vec::len) - self.read_at;
                if left < first {
                    self.read_at += left;
                    break;
                }
                left -= first;
                self.read_at = 0;
                if let Some(mut read) = self.chunks.pop_front() {
                    if self.spare.is_none() && read.capacity() <= SPARE_MAX {
                        read.clear();
                        self.spare = Some(read);
                    }
                }
            }
            self.queued -= done;
            self.taken = self.taken.wrapping_add(done as u32);
        }
        done
    }

    /// Queue `bytes` as one more piece, in the spare one when they fit.
    fn queue(&mut self, bytes: &[u8]) {
        let mut piece = match self.spare.take() {
            Some(spare) if spare.capacity() >= bytes.len() => spare,
            _ => Vec::with_capacity(bytes.len()),
        };
        piece.extend_from_slice(bytes);
        self.queued += bytes.len();
        self.chunks.push_back(piece);
    }
}

/// The largest piece a socket keeps empty for the bytes that come next
/// (`Inner::spare`): what an idle socket holds on to at most.
const SPARE_MAX: usize = 2048;

/// Whether a read would not wait.
fn readable(inner: &Inner) -> bool {
    match inner.phase {
        Phase::Listening => !inner.waiting.is_empty(),
        Phase::Connecting => false,
        _ => {
            inner.queued > 0
                || inner.eof
                || inner.read_closed
                || inner.error.is_some()
                || inner.phase == Phase::Over
        }
    }
}

/// Whether a write would not wait: it has room, or it has an answer that
/// is not "wait".
fn writable(inner: &Inner) -> bool {
    match inner.phase {
        Phase::Open => {
            let credit = own_opts::Room::bound(inner.room, inner.credit, inner.written);
            (credit > 0 && own_opts::Room::writable(inner.room, inner.written))
                || inner.write_closed
        }
        // `tcp_poll`: a connect that waits for the write that sends its
        // SYN says it may be written.
        Phase::Connecting if inner.deferred.is_some() => true,
        Phase::Connecting | Phase::Listening => false,
        Phase::Fresh | Phase::Over => true,
    }
}

/// The address of the machine's a socket has its port at, when it was
/// bound to one: another socket can have the port at another.
fn whose(inner: &Inner) -> Option<IpAddress> {
    inner.here.map(IpAddress::Ipv4).or(inner.bound)
}

fn failed(inner: &Inner) -> bool {
    inner.error.is_some() || !inner.errq.is_empty()
}

/// The address a socket has. A connection has the stack's (`stack` when
/// it is one of IPv4, and of IPv6 the one the stack said, once it has),
/// or this machine's when it is to another of its programs; a socket that
/// only has a port has every address, unless it was bound to one of this
/// machine's.
fn address(inner: &Inner, link: &StackLink) -> IpAddress {
    let six = matches!(inner.remote, Some(remote) if matches!(remote.addr, IpAddress::Ipv6(_)));
    if let Some(local) = inner.local {
        local
    } else if let Some(here) = inner.here {
        IpAddress::Ipv4(here)
    } else if let Some(bound) = inner.bound {
        bound
    } else if let Some(at) = inner.at {
        IpAddress::Ipv6(at)
    } else {
        match inner.phase {
            Phase::Fresh | Phase::Listening => IpAddress::Ipv4(Ipv4Address::UNSPECIFIED),
            _ if six => IpAddress::Ipv6(Ipv6Address::UNSPECIFIED),
            // The card it leaves by.
            _ => IpAddress::Ipv4(match inner.remote.map(|remote| remote.addr) {
                Some(IpAddress::Ipv4(to)) => link.address_toward(to),
                _ => link.address(),
            }),
        }
    }
}

impl Stream {
    fn new(inner: Inner, v6: bool) -> Arc<Stream> {
        let stream = Arc::new(Stream {
            bus: Arc::new(Mutex::new(EventBus::default())),
            inner: Mutex::new(inner),
            v6,
        });
        stream.sync(&stream.inner.lock(), Event::empty());
        stream
    }

    /// Make the bus say what `inner` says. `news` are the events that
    /// just happened again: said once more even if they were said, for
    /// who waits for an edge.
    fn sync(&self, inner: &Inner, news: Event) {
        let mut bus = self.bus.lock();
        let was = bus.events();
        for (event, now) in [
            (Event::READABLE, readable(inner)),
            (Event::WRITABLE, writable(inner)),
            (Event::ERROR, failed(inner)),
        ] {
            if now && (!was.contains(event) || news.contains(event)) {
                bus.set(event);
            } else if !now && was.contains(event) {
                bus.clear(event);
            }
        }
    }

    /// The stack is gone. A connection it carried is over, and whoever
    /// waits on it is woken to find out; a connection between two
    /// programs of this machine, a listener and a socket that is neither
    /// yet were never the stack's to lose.
    ///
    /// A connection being made is not over: it waits for the next stack,
    /// which is asked to make it, as a program's `connect` would wait for a
    /// SYN that got no answer. Only when no stack comes in time does it
    /// fail ([`give_up_redial`](Self::give_up_redial)).
    pub(super) fn lose(&self) {
        let mut inner = self.inner.lock();
        if inner.local.is_some() {
            return;
        }
        if inner.phase == Phase::Connecting && inner.redial.is_some() {
            inner.stranded = true;
            return;
        }
        match inner.phase {
            Phase::Connecting => {
                inner.phase = Phase::Fresh;
                inner.remote = None;
            }
            Phase::Open => inner.phase = Phase::Over,
            Phase::Fresh | Phase::Listening | Phase::Over => return,
        }
        inner.credit = 0;
        inner.error = Some(LxError::ENETDOWN);
        self.sync(&inner, Event::READABLE | Event::WRITABLE | Event::ERROR);
    }

    /// The stack that numbered this connection is gone, and the next may
    /// give its number to another: what it has of its port here is no
    /// longer under that number. The port it held, if it held one, for
    /// the caller to free.
    pub(super) fn let_go_of_port(&self) -> Option<u16> {
        let mut inner = self.inner.lock();
        if !core::mem::take(&mut inner.holds_port) {
            return None;
        }
        inner.port
    }

    /// The `CONNECT` to tell a stack that starts to serve, for a
    /// connection the last one died while making ([`lose`](Self::lose)).
    pub(super) fn redial_now(&self) -> Option<Vec<u8>> {
        let mut inner = self.inner.lock();
        if !inner.stranded || inner.phase != Phase::Connecting {
            inner.stranded = false;
            return None;
        }
        inner.stranded = false;
        inner.redial.clone()
    }

    /// No stack came for a connection the last one died while making: it
    /// fails as it would have at once (`ENETDOWN`), for who waits on it too.
    pub(super) fn give_up_redial(&self) {
        let mut inner = self.inner.lock();
        if !inner.stranded {
            return;
        }
        inner.stranded = false;
        inner.redial = None;
        if inner.phase == Phase::Connecting {
            inner.phase = Phase::Fresh;
            inner.remote = None;
            inner.credit = 0;
            inner.error = Some(LxError::ENETDOWN);
            self.sync(&inner, Event::READABLE | Event::WRITABLE | Event::ERROR);
        }
    }

    /// Whether it listens for what the card hears, and not only for the
    /// programs of this machine: what a stack that starts to serve is
    /// told of.
    pub(super) fn listens_for_the_stack(&self) -> bool {
        let inner = self.inner.lock();
        inner.phase == Phase::Listening && inner.here.is_none()
    }

    /// Which versions of IP the socket is for.
    fn takes(&self, inner: &Inner) -> Takes {
        Takes::of(self.v6, inner.only6)
    }

    /// What tells a stack that it listens on `port`: for what arrives as
    /// IPv6 as well when it is an `AF_INET6` socket, or for that alone
    /// when it was told so.
    pub(super) fn listen_message(&self, sock: u64, port: u16) -> Vec<u8> {
        let inner = self.inner.lock();
        let takes = self.takes(&inner);
        // Bound to an address of a card's, it takes what arrives there
        // and nowhere else, as the version of IP that address is of: the
        // address is said after the rest, four bytes of IPv4's or sixteen
        // of IPv6's.
        let message = match (takes, inner.bound) {
            (Takes::Four, _) | (_, Some(IpAddress::Ipv4(_))) => listen_message,
            (Takes::Both, _) => listen6_message,
            (Takes::Six, _) => listen6only_message,
        };
        let mut m = message(sock, port, inner.backlog, STREAM_WINDOW as u32);
        match inner.bound {
            Some(IpAddress::Ipv4(at)) => m.extend_from_slice(&at.0),
            Some(IpAddress::Ipv6(at)) => m.extend_from_slice(&at.0),
            _ => {}
        }
        m
    }

    /// How `/proc/net/tcp` lists it, when it does: a socket that listens,
    /// connects or is connected, as Linux lists the ones that are in its
    /// tables. `stack` is the address a connection the stack carries has.
    ///
    /// The state is what can be told from here, where the connection is
    /// not: one that connects has sent its SYN, one that is open is
    /// established until an end says it will send no more, and then it is
    /// where such a connection spends its time -- waiting for the program
    /// to close (the peer finished), for the peer to finish (the program
    /// did), or for the last acknowledgement (both).
    fn listed(&self, link: &StackLink) -> Option<Listed> {
        let inner = self.inner.lock();
        let state = match inner.phase {
            Phase::Fresh | Phase::Over => return None,
            Phase::Listening => TCP_LISTEN,
            Phase::Connecting => TCP_SYN_SENT,
            Phase::Open => match (inner.eof, inner.write_closed) {
                (false, false) => TCP_ESTABLISHED,
                (true, false) => TCP_CLOSE_WAIT,
                (false, true) => TCP_FIN_WAIT2,
                (true, true) => TCP_LAST_ACK,
            },
        };
        Some(Listed {
            local: IpEndpoint::new(address(&inner, link), inner.port.unwrap_or(0)),
            remote: inner.remote.filter(|_| inner.phase != Phase::Listening),
            state,
            unread: inner.queued,
            v6: self.v6,
        })
    }
}

/// The new socket and where it connected from, of an `ACCEPTED`; of an
/// `ACCEPTED6`, also the address of the card it connected to.
fn parse_accepted(what: u16, bytes: &[u8]) -> Option<(u64, IpEndpoint, Option<Ipv6Address>)> {
    let sock = u64::from_le_bytes(bytes.get(..8)?.try_into().ok()?);
    match (what, bytes.len()) {
        (EV_ACCEPTED, ACCEPTED_LEN) => {
            let addr: [u8; 4] = bytes[8..12].try_into().ok()?;
            let port = u16::from_le_bytes(bytes[12..14].try_into().ok()?);
            let from = IpEndpoint::new(IpAddress::Ipv4(Ipv4Address(addr)), port);
            Some((sock, from, None))
        }
        (EV_ACCEPTED6, ACCEPTED6_LEN) => {
            let addr: [u8; 16] = bytes[8..24].try_into().ok()?;
            let port = u16::from_le_bytes(bytes[24..26].try_into().ok()?);
            let at: [u8; 16] = bytes[28..44].try_into().ok()?;
            let from = IpEndpoint::new(IpAddress::Ipv6(Ipv6Address(addr)), port);
            Some((sock, from, Some(Ipv6Address(at))))
        }
        _ => None,
    }
}

impl StackLink {
    /// The stream sockets as `/proc/net/tcp` and `/proc/net/tcp6` list
    /// them between the two, in the order of their numbers: the ones that listen, connect or are connected,
    /// the connections nobody accepted yet among them, and both ends of
    /// one between two programs of this machine.
    pub fn listed_streams(&self) -> Vec<Listed> {
        let streams: Vec<Arc<Stream>> = {
            let table = self.table.lock();
            table.streams.values().filter_map(Weak::upgrade).collect()
        };
        streams
            .iter()
            .filter_map(|stream| stream.listed(self))
            .collect()
    }

    /// One record of an `EVENTS`.
    pub(super) fn event(&self, sock: u64, what: u16, number: u32, bytes: &[u8]) {
        if (sock, what) == (0, own_opts::EV_MIB) {
            crate::net::mib::heard(bytes);
            return;
        }
        let stream = self.table.lock().streams.get(&sock).and_then(Weak::upgrade);
        let Some(stream) = stream else {
            // A connection for a listener that closed meanwhile is
            // nobody's, and the stack is told so. Anything else for a
            // socket that closed is late.
            if let Some((new, ..)) = parse_accepted(what, bytes) {
                let _ = self.tell(close_message(new), true);
            }
            return;
        };
        let mut refuse = None;
        {
            let mut inner = stream.inner.lock();
            match (what, inner.phase) {
                (EV_CONNECTED, Phase::Connecting) => {
                    inner.phase = Phase::Open;
                    inner.redial = None;
                    inner.credit = (number as usize).min(inner.limit);
                    inner.error = None;
                    // Of IPv6, from which of the card's addresses.
                    let at: Option<[u8; 16]> = bytes.try_into().ok();
                    inner.at = at.map(Ipv6Address);
                    stream.sync(&inner, Event::WRITABLE);
                }
                (EV_FAILED, Phase::Connecting | Phase::Open) => {
                    inner.redial = None;
                    if inner.phase == Phase::Connecting {
                        inner.phase = Phase::Fresh;
                        inner.remote = None;
                    } else {
                        inner.phase = Phase::Over;
                    }
                    inner.credit = 0;
                    inner.error = Some(match number {
                        WHY_REFUSED => LxError::ECONNREFUSED,
                        WHY_TIMED_OUT => LxError::ETIMEDOUT,
                        // What the ICMP message that ended it means,
                        // when one did; no way to send it at all is no
                        // way to the network.
                        WHY_UNREACHABLE => {
                            icmp::connect_error(bytes).unwrap_or(LxError::ENETUNREACH)
                        }
                        // The same, said by ICMPv6.
                        WHY_UNREACHABLE6 => {
                            icmp6::connect_error(bytes).unwrap_or(LxError::ENETUNREACH)
                        }
                        WHY_NO_ROOM => LxError::ENOBUFS,
                        _ => LxError::ECONNRESET,
                    });
                    stream.sync(&inner, Event::READABLE | Event::WRITABLE | Event::ERROR);
                }
                (EV_ACCEPTED | EV_ACCEPTED6, Phase::Listening) => {
                    let Some((new, from, at)) = parse_accepted(what, bytes) else {
                        warn!("user stack: an ACCEPTED of {} bytes", bytes.len());
                        return;
                    };
                    let mut table = self.table.lock();
                    let takes = stream.takes(&inner);
                    let theirs = if at.is_some() {
                        takes.six()
                    } else {
                        takes.four()
                    };
                    if new & ACCEPTED_BIT == 0 {
                        // A number of the kernel's, maybe another
                        // socket's: nothing is said of it.
                        warn!("user stack: an ACCEPTED with a number that is taken");
                    } else if table.streams.contains_key(&new) {
                        // The stack has the connection all the same: it is
                        // told to close it, rather than carry it for
                        // nobody.
                        warn!("user stack: an ACCEPTED with a number that is taken");
                        refuse = Some(close_message(new));
                    } else if inner.waiting.len() >= WAITING_MAX || !theirs {
                        // Nobody accepts: the connection is not kept. Nor
                        // is one of IPv6 on a socket that is not, or one
                        // of IPv4 on a socket that is for IPv6 only.
                        refuse = Some(close_message(new));
                    } else {
                        let mut child = Inner::new(Phase::Open);
                        child.credit = (number as usize).min(CREDIT_MAX);
                        child.ss_connected = true;
                        child.port = inner.port;
                        child.only6 = inner.only6;
                        // What a listener bound to an address takes
                        // arrived at that address.
                        child.bound = inner.bound;
                        child.remote = Some(from);
                        child.at = at;
                        // The port is its own too from now on, as the
                        // listener has it.
                        child.reuse = inner.reuse;
                        if let Some(port) = inner.port {
                            table.stream_ports.adopt(port, sock, new);
                            child.holds_port = true;
                        }
                        let child = Stream::new(child, stream.v6);
                        table.streams.insert(new, Arc::downgrade(&child));
                        drop(table);
                        inner.waiting.push_back((new, child));
                        stream.sync(&inner, Event::READABLE);
                    }
                }
                (EV_BYTES, Phase::Open) if !bytes.is_empty() => {
                    if inner.queued + inner.unsaid + bytes.len() > inner.window {
                        // More than the kernel said it takes: a stack that
                        // does not count is not one to queue for.
                        warn!("user stack: bytes past the window of a socket");
                        inner.phase = Phase::Over;
                        inner.credit = 0;
                        inner.error = Some(LxError::ECONNRESET);
                        refuse = Some(close_message(sock));
                        stream.sync(&inner, Event::READABLE | Event::WRITABLE | Event::ERROR);
                    } else {
                        // After `shutdown(SHUT_RD)` too: Linux takes what
                        // arrives into the queue, and `read` gets it
                        // (`tcp_recvmsg` copies before it looks at
                        // `RCV_SHUTDOWN`).
                        inner.queue(bytes);
                        stream.sync(&inner, Event::READABLE);
                    }
                }
                // `__msg_zerocopy_callback`: one that follows the newest
                // notice joins it; each wakes whoever waits for errors.
                (own_opts::EV_ROOM, Phase::Open) => {
                    inner.room = own_opts::Room::of(number, bytes);
                    if inner.room.is_none_or(|r| r.writable) {
                        inner.nospace = false;
                    }
                    inner.rooms += 1;
                    stream.sync(&inner, Event::WRITABLE);
                }
                (EV_ZEROCOPY, _) => {
                    match inner.errq.back_mut() {
                        Some(tstamp::ErrItem::Zerocopy(_, hi)) if hi.wrapping_add(1) == number => {
                            *hi = number
                        }
                        _ => inner
                            .errq
                            .push_back(tstamp::ErrItem::Zerocopy(number, number)),
                    }
                    stream.sync(&inner, Event::ERROR);
                }
                (own_opts::EV_URG, _) => inner.urg = Some(number),
                (own_opts::EV_TSTAMP, _) => {
                    let kind = bytes.first().copied().unwrap_or(0) as u32;
                    let at = crate::time::TimeSpec::now();
                    inner.errq.push_back(tstamp::ErrItem::Stamp {
                        key: number,
                        kind,
                        at,
                    });
                    stream.sync(&inner, Event::ERROR);
                }
                (EV_INFO, _) => {
                    inner.info = Some(bytes.to_vec());
                    inner.infos += 1;
                }
                (EV_FASTOPEN, Phase::Connecting) => {
                    if let Some(remote) = inner.remote {
                        fastopen::heard(remote.addr, number, bytes);
                    }
                }
                (EV_EOF, Phase::Open) => {
                    inner.eof = true;
                    stream.sync(&inner, Event::READABLE);
                }
                (EV_CREDIT, Phase::Open) => {
                    inner.credit = (inner.credit + number as usize).min(inner.limit);
                    inner.outq = inner.outq.saturating_sub(number as usize);
                    stream.sync(&inner, Event::WRITABLE);
                }
                // A connection for a socket that does not listen (any
                // more: `shutdown(SHUT_RD)`, said before the stack read
                // the CLOSE) is nobody's, as one for a listener that
                // closed, and the stack is told so.
                (EV_ACCEPTED | EV_ACCEPTED6, _) => {
                    if let Some((new, ..)) = parse_accepted(what, bytes) {
                        if new & ACCEPTED_BIT != 0 {
                            refuse = Some(close_message(new));
                        }
                    }
                }
                // An event for a socket that is no longer where the event
                // finds it: a CREDIT after a reset, a second CONNECTED.
                _ => {}
            }
        }
        if let Some(close) = refuse {
            let _ = self.tell(close, true);
        }
    }

    /// `sock` is no longer `stream`'s number, if it still was: a number
    /// the stack gave out may be another socket's after the stack is
    /// gone and the next has come.
    fn forget(&self, sock: u64, stream: &Arc<Stream>) {
        let mut table = self.table.lock();
        let its = table
            .streams
            .get(&sock)
            .is_some_and(|known| core::ptr::eq(known.as_ptr(), Arc::as_ptr(stream)));
        if its {
            table.streams.remove(&sock);
        }
    }

    /// The other end of `sock` when it is joined to a socket of this
    /// machine: 0 once that end has closed. `None` for a connection of
    /// the stack's.
    fn joined(&self, sock: u64) -> Option<u64> {
        self.table.lock().joined.get(&sock).copied()
    }

    /// `CONNECT`, to this machine: `sock`, which is `Connecting` from
    /// `from`, is joined to a new socket on the queue of whoever listens
    /// on `port` at `to`, or refused when nobody does. Either is said to
    /// `sock` as the stack would say it, before this returns. `six` when
    /// `to` was said as an address of IPv6, as `::1` was, which is
    /// 127.0.0.1 here: who listens for IPv6 only is found by that and by
    /// nothing else.
    fn join(&self, sock: u64, to: IpAddress, port: u16, from: IpEndpoint, six: bool) {
        let listener = {
            let table = self.table.lock();
            let listener = table.listening.get(port, six, to);
            listener.and_then(|listener| {
                let stream = table.streams.get(&listener).and_then(Weak::upgrade)?;
                Some((listener, stream))
            })
        };
        let mut held = false;
        let made = listener.is_some_and(|(listening, listener)| {
            let mut inner = listener.inner.lock();
            // One bound to an address takes what is for that address, and
            // one of IPv4 what is for an address of IPv4.
            if inner.phase != Phase::Listening
                || inner.here.is_some_and(|here| IpAddress::Ipv4(here) != to)
                || (matches!(to, IpAddress::Ipv6(_)) && !listener.v6)
            {
                return false;
            }
            // `sk_acceptq_is_full`: a SYN to a full queue is dropped, and
            // the connect stays under way until there is room.
            if inner.waiting.len() > usize::from(inner.told_backlog)
                || inner.waiting.len() >= WAITING_MAX
            {
                if inner.held.len() < WAITING_MAX {
                    inner.held.push_back((sock, to, from, six));
                    held = true;
                }
                return false;
            }
            let mut child = Inner::new(Phase::Open);
            child.credit = JOINED_WINDOW;
            child.window = JOINED_WINDOW;
            child.port = inner.port;
            child.only6 = inner.only6;
            child.local = Some(to);
            child.remote = Some(from);
            child.reuse = inner.reuse;
            child.lo6 = inner.lo6 || (six && listener.v6);
            child.holds_port = inner.port.is_some();
            let child = Stream::new(child, listener.v6);
            let new = {
                let mut table = self.table.lock();
                table.next_sock += 1;
                let new = table.next_sock;
                // The port is its own too from now on, as the listener
                // has it.
                if let Some(port) = inner.port {
                    table.stream_ports.adopt(port, listening, new);
                }
                table.streams.insert(new, Arc::downgrade(&child));
                table.joined.insert(new, sock);
                table.joined.insert(sock, new);
                new
            };
            inner.waiting.push_back((new, child));
            listener.sync(&inner, Event::READABLE);
            true
        });
        if made {
            // Each end takes what the other holds unread: a window.
            self.event(sock, EV_CONNECTED, JOINED_WINDOW as u32, &[]);
        } else if held {
        } else {
            self.event(sock, EV_FAILED, WHY_REFUSED, &[]);
        }
    }

    /// [`join`](Self::join) again for a connect that found the queue
    /// full, when it is still under way.
    fn join_held(&self, sock: u64, to: IpAddress, port_from: IpEndpoint, six: bool) {
        let stream = self.table.lock().streams.get(&sock).and_then(Weak::upgrade);
        let Some(stream) = stream else { return };
        let (waits, port) = {
            let inner = stream.inner.lock();
            (
                inner.phase == Phase::Connecting,
                inner.remote.map(|r| r.port),
            )
        };
        if let (true, Some(port)) = (waits, port) {
            self.join(sock, to, port, port_from, six);
        }
    }

    /// `WRITE`: to the stack, or onto the other end's queue.
    fn stream_write(&self, sock: u64, data: &[u8]) -> LxResult<()> {
        match self.joined(sock) {
            None => self.tell(write_message(sock, data), true),
            // Written to an end that closed: taken, and answered with a
            // reset, which the next read or write finds.
            Some(0) => {
                self.event(sock, EV_FAILED, WHY_RESET, &[]);
                Ok(())
            }
            Some(peer) => {
                // What `lo` shows of it: one segment, with the headers it
                // would have had.
                crate::net::count_on_lo(data.len(), crate::net::LO_TCP_HEADERS);
                self.event(peer, EV_BYTES, 0, data);
                Ok(())
            }
        }
    }

    /// `WINDOW`: the program read `bytes`, which is room the other end
    /// gets back.
    fn stream_window(&self, sock: u64, bytes: u32) {
        match self.joined(sock) {
            None => {
                let _ = self.tell(window_message(sock, bytes), true);
            }
            Some(0) => {}
            Some(peer) => self.event(peer, EV_CREDIT, bytes, &[]),
        }
    }

    /// `SHUTDOWN`: this end will write no more.
    fn stream_shutdown(&self, sock: u64) -> LxResult<()> {
        match self.joined(sock) {
            None => self.tell(shutdown_message(sock), true),
            Some(0) => Ok(()),
            Some(peer) => {
                self.event(peer, EV_EOF, 0, &[]);
                Ok(())
            }
        }
    }

    /// Tell the stack that the close of `sock` that follows resets the
    /// connection (`tcp_close` of one with bytes left unread), as an
    /// `SO_LINGER` of no time.
    fn reset_at_close(&self, sock: u64) {
        if self.joined(sock).is_none() {
            let _ = self.tell(sockopt_message(sock, 1, 13, 0), true);
        }
    }

    /// `CLOSE`: the socket is gone. The other end of a connection within
    /// this machine reads what it has and then the end, and what it
    /// writes from then on is answered with a reset.
    fn stream_close(&self, sock: u64) {
        let peer = {
            let mut table = self.table.lock();
            let peer = table.joined.remove(&sock);
            if let Some(peer) = peer.filter(|&peer| peer != 0) {
                table.joined.insert(peer, 0);
            }
            peer
        };
        match peer {
            None => {
                let _ = self.tell(close_message(sock), true);
            }
            Some(0) => {}
            Some(peer) => self.event(peer, EV_EOF, 0, &[]),
        }
    }
}

/// A stream socket whose stack is a process.
pub struct ServedTcpSocket {
    base: KObjectBase,
    link: Arc<StackLink>,
    sock: u64,
    /// An `AF_INET6` socket, and so is what it accepts: see "IPv6
    /// sockets" at the top of [`super`].
    v6: bool,
    stream: Arc<Stream>,
    /// The options `setsockopt` was told that nothing below the socket
    /// asks for, kept so that `getsockopt` says them back.
    opts: Mutex<TcpOpts>,
}

/// `TCP_USER_TIMEOUT`: how long what was sent may go unacknowledged.
const TCP_USER_TIMEOUT: usize = 18;

/// What a TCP socket keeps of `SOL_SOCKET`, `IPPROTO_IP` and
/// `IPPROTO_TCP` for `getsockopt`. A connection `accept` gives has the
/// listener's (`sk_clone_lock` copies the whole socket).
#[derive(Debug, Clone, Default)]
struct TcpOpts {
    inet: StoredInetOpts,
    /// Opened as `IPPROTO_MPTCP`: a TCP connection all the same (one
    /// subflow, as `mptcp` falls back to with a peer that never offers more),
    /// that says it is MPTCP to `SO_PROTOCOL` and to Landlock, which leaves
    /// it alone (`sk_is_tcp` is false for it).
    mptcp: bool,
    nodelay: bool,
    keepidle: Option<u32>,
    keepintvl: Option<u32>,
    keepcnt: Option<u32>,
    /// `TCP_MAXSEG` and `TCP_NOTSENT_LOWAT` as set.
    maxseg: Option<u32>,
    notsent_lowat: Option<u32>,
    /// `TCP_USER_TIMEOUT`, in milliseconds: 0 for the retransmissions'
    /// own end.
    user_timeout: u32,
    /// `SO_SNDBUF` and `SO_RCVBUF` as set, doubled as Linux keeps them:
    /// `None` for `tcp_wmem[1]` and `tcp_rmem[1]`.
    sndbuf: Option<usize>,
    rcvbuf: Option<usize>,
    /// `TCP_FASTOPEN` (the queue of a listener's children),
    /// `TCP_FASTOPEN_CONNECT`, `TCP_FASTOPEN_NO_COOKIE` and
    /// `TCP_FASTOPEN_KEY`.
    fastopen: Option<u32>,
    fo_connect: bool,
    fo_no_cookie: bool,
    fo_key: Option<Vec<u8>>,
    /// The send that opens the connection waits for it
    /// (`sk_write_pending` while the SYN is out); the stack is told so
    /// when it has more to write than the SYN took.
    fo_waits: bool,
    /// `TCP_CORK`.
    cork: bool,
    /// The `MSG_MORE` the stack was last told of.
    more_said: bool,
    /// `TCP_SYNCNT`.
    syncnt: Option<u32>,
    /// `TCP_INQ`: a `recvmsg` says how much is left to read.
    inq: bool,
    /// `SO_ZEROCOPY`.
    zerocopy: bool,
}

impl TcpOpts {
    /// `sock_setsockopt` of `SO_SNDBUF`, `SO_RCVBUF` and their `FORCE`
    /// kin: `None` for another option.
    fn set_buf(&mut self, opt: usize, data: &[u8]) -> Option<SysResult> {
        const SO_SNDBUF: usize = 7;
        const SO_RCVBUF: usize = 8;
        const SO_SNDBUFFORCE: usize = 32;
        const SO_RCVBUFFORCE: usize = 33;
        // `SOCK_MIN_SNDBUF` and `SOCK_MIN_RCVBUF` on 64 bits.
        const MIN_SND: usize = 4608;
        const MIN_RCV: usize = 2304;
        if !matches!(opt, SO_SNDBUF | SO_RCVBUF | SO_SNDBUFFORCE | SO_RCVBUFFORCE) {
            return None;
        }
        if data.len() < 4 {
            return Some(Err(LxError::EINVAL));
        }
        let val = i32::from_ne_bytes([data[0], data[1], data[2], data[3]]).max(0) as usize;
        let most = |name: &str| super::sysctl::int("core", name).unwrap_or(212_992) as usize;
        match opt {
            SO_SNDBUF => self.sndbuf = Some((val.min(most("wmem_max")) * 2).max(MIN_SND)),
            SO_SNDBUFFORCE => self.sndbuf = Some((val * 2).max(MIN_SND)),
            SO_RCVBUF => self.rcvbuf = Some((val.min(most("rmem_max")) * 2).max(MIN_RCV)),
            _ => self.rcvbuf = Some((val * 2).max(MIN_RCV)),
        }
        Some(Ok(0))
    }

    /// What the stack's TCP is told of these options: the level, the
    /// option and its value, of each it follows.
    fn for_stack(&self) -> Vec<(u32, u32, i32)> {
        // What the stack has not been told is the default: nothing is
        // said of those.
        let mut said = Vec::new();
        if self.nodelay {
            said.push((6, 1, 1));
        }
        if self.cork {
            said.push((6, 3, 1));
        }
        if let Some(n) = self.syncnt {
            said.push((6, 7, n as i32));
        }
        if let Some(rcv) = self.rcvbuf {
            said.push((1, 8, rcv.min(i32::MAX as usize) as i32));
        }
        if let Some(snd) = self.sndbuf {
            said.push((1, 7, snd.min(i32::MAX as usize) as i32));
        }
        if let Some(qlen) = self.fastopen {
            said.push((6, 23, qlen.min(i32::MAX as u32) as i32));
        }
        if self.fo_no_cookie {
            said.push((6, 34, 1));
        }
        if let Some(mark) = self.notsent_lowat {
            said.push((6, 25, mark as i32));
        }
        if self.user_timeout != 0 {
            said.push((6, 18, self.user_timeout.min(i32::MAX as u32) as i32));
        }
        said
    }

    /// [`for_stack`](Self::for_stack) of a listener: with `TCP_MAXSEG`,
    /// which its connections offer.
    fn for_listener(&self) -> Vec<(u32, u32, i32)> {
        let mut said = self.for_stack();
        if let Some(mss) = self.maxseg {
            said.push((6, 2, mss.min(i32::MAX as u32) as i32));
        }
        said
    }

    /// The receive and send buffers, as `getsockopt` says them.
    fn buffers(&self) -> (usize, usize) {
        let second = |name: &str, or: usize| {
            super::sysctl::get("ipv4", name)
                .and_then(|v| v.split_whitespace().nth(1).and_then(|w| w.parse().ok()))
                .unwrap_or(or)
        };
        (
            self.rcvbuf.unwrap_or_else(|| second("tcp_rmem", 131_072)),
            self.sndbuf.unwrap_or_else(|| second("tcp_wmem", 16_384)),
        )
    }
}

/// `TCP_KEEPIDLE` and `TCP_KEEPINTVL` (seconds) and `TCP_KEEPCNT` past
/// these are `EINVAL` (`MAX_TCP_KEEPIDLE`, `MAX_TCP_KEEPINTVL`,
/// `MAX_TCP_KEEPCNT`).
const MAX_TCP_KEEPIDLE: u32 = 32767;
const MAX_TCP_KEEPINTVL: u32 = 32767;
const MAX_TCP_KEEPCNT: u32 = 127;

impl TcpOpts {
    /// `do_tcp_setsockopt` for what is kept: `None` for an option it does
    /// not keep.
    fn set_tcp(&mut self, opt: usize, data: &[u8]) -> Option<SysResult> {
        const TCP_NODELAY: usize = 1;
        const TCP_KEEPIDLE: usize = 4;
        const TCP_KEEPINTVL: usize = 5;
        const TCP_KEEPCNT: usize = 6;
        const TCP_MAXSEG: usize = 2;
        const TCP_NOTSENT_LOWAT: usize = 25;
        const TCP_CORK: usize = 3;
        const TCP_SYNCNT: usize = 7;
        const TCP_INQ: usize = 36;
        if !matches!(
            opt,
            TCP_NODELAY
                | TCP_CORK
                | TCP_SYNCNT
                | TCP_INQ
                | TCP_KEEPIDLE
                | TCP_KEEPINTVL
                | TCP_KEEPCNT
                | TCP_MAXSEG
                | TCP_NOTSENT_LOWAT
                | TCP_USER_TIMEOUT
        ) {
            return None;
        }
        // Every one of them is an `int`.
        if data.len() < 4 {
            return Some(Err(LxError::EINVAL));
        }
        let val = i32::from_ne_bytes([data[0], data[1], data[2], data[3]]);
        let within = |max: u32| -> LxResult<u32> {
            if val < 1 || val as u32 > max {
                Err(LxError::EINVAL)
            } else {
                Ok(val as u32)
            }
        };
        let kept = match opt {
            // `TCP_MIN_MSS` to `MAX_TCP_WINDOW`; 0 is "the route's".
            TCP_MAXSEG if val != 0 && !(88..=32767).contains(&val) => Err(LxError::EINVAL),
            TCP_MAXSEG => {
                self.maxseg = (val != 0).then_some(val as u32);
                Ok(())
            }
            TCP_NOTSENT_LOWAT => {
                // An `int` kept as a `u32`: -1 is the most there is, and
                // 0 is the machine's (`tcp_notsent_lowat`).
                self.notsent_lowat = (val != 0).then_some(val as u32);
                Ok(())
            }
            // `do_tcp_setsockopt`: any that is not negative.
            TCP_USER_TIMEOUT if val < 0 => Err(LxError::EINVAL),
            TCP_USER_TIMEOUT => {
                self.user_timeout = val as u32;
                Ok(())
            }
            TCP_NODELAY => {
                self.nodelay = val != 0;
                Ok(())
            }
            TCP_CORK => {
                self.cork = val != 0;
                Ok(())
            }
            // `do_tcp_setsockopt`: 0 or 1.
            TCP_INQ if !(0..=1).contains(&val) => Err(LxError::EINVAL),
            TCP_INQ => {
                self.inq = val != 0;
                Ok(())
            }
            // `MAX_TCP_SYNCNT`.
            TCP_SYNCNT => within(127).map(|v| self.syncnt = Some(v)),
            TCP_KEEPIDLE => within(MAX_TCP_KEEPIDLE).map(|v| self.keepidle = Some(v)),
            TCP_KEEPINTVL => within(MAX_TCP_KEEPINTVL).map(|v| self.keepintvl = Some(v)),
            _ => within(MAX_TCP_KEEPCNT).map(|v| self.keepcnt = Some(v)),
        };
        Some(kept.map(|()| 0))
    }
}

/// What a connect does of Fast Open.
#[derive(Clone, Copy)]
enum Fo<'a> {
    None,
    /// `TCP_FASTOPEN_CONNECT`: the SYN waits for the first write, when
    /// there is a cookie to send with it; else it asks for one.
    Connect,
    /// `sendto(MSG_FASTOPEN)` of these bytes.
    Data(&'a [u8]),
}

/// How the first half of a connect ended.
enum Start {
    /// The `CONNECT` went, with this many bytes in its SYN.
    Sent { took: usize },
    /// To another program of this machine: made or refused already.
    Joined,
    /// Deferred to the first write (`TCP_FASTOPEN_CONNECT`).
    Deferred,
    /// One was under way already.
    Waits,
    /// It was made already, by one that did not wait for it.
    Made,
}

/// What a connection to another program of this machine takes unread at
/// each end, the peer's buffer and its own together. A write of 1 MiB
/// before the peer reads fits whole, and no more does: liburing's
/// recvsend_bundle-inc fills a connection until `EAGAIN` and reads it
/// all back into 1 MiB, as a Linux connection on `lo` that nobody
/// reads, whose buffers do not grow, lets it.
const JOINED_WINDOW: usize = 1024 * 1024;

impl ServedTcpSocket {
    /// The first half of a connect: what is checked, and the `CONNECT`
    /// sent (after the `FASTOPEN` a connect of Fast Open says first).
    fn connect_start(&self, endpoint: Endpoint, fo: Fo<'_>) -> LxResult<Start> {
        let Endpoint::Ip(mut peer) = endpoint else {
            return Err(LxError::EAFNOSUPPORT);
        };
        // `ip_route_connect`, `tcp_v6_connect`: to "any" address is to
        // this machine.
        peer.addr = match peer.addr {
            IpAddress::Ipv4(addr) if addr.is_unspecified() => {
                IpAddress::Ipv4(Ipv4Address::new(127, 0, 0, 1))
            }
            IpAddress::Ipv6(addr) if addr.is_unspecified() => {
                IpAddress::Ipv6(Ipv6Address::LOOPBACK)
            }
            other => other,
        };
        let six = said_as_six(peer.addr);
        let lo6 = is_lo6(peer.addr);
        // `tcp_v6_connect`: a socket that is for IPv6 only has no way to
        // an address of IPv4.
        if self.stream.inner.lock().only6 && disguised(peer.addr) {
            return Err(LxError::ENETUNREACH);
        }
        peer.addr = either(self.v6, peer.addr, LxError::ENETUNREACH)?;
        // Another program of this machine: the kernel joins the two. An
        // address of the card's own is this machine in IPv6 too.
        let here = match peer.addr {
            IpAddress::Ipv4(addr) => self.link.is_here(addr),
            IpAddress::Ipv6(addr) => self.link.has6(&addr),
            _ => return Err(LxError::EAFNOSUPPORT),
        };
        // `tcp_v6_connect`: nobody to connect to at a group's address, and
        // nowhere to send it where the card has no way to.
        if let IpAddress::Ipv6(addr) = peer.addr {
            if !here && (addr.is_multicast() || !self.link.reaches6(&addr)) {
                return Err(LxError::ENETUNREACH);
            }
        }
        let started = {
            let mut inner = self.stream.inner.lock();
            match inner.phase {
                Phase::Fresh => {
                    // Port 0 is nobody's.
                    if peer.port == 0 {
                        return Err(LxError::ECONNREFUSED);
                    }
                    // `ip_route_connect`: nothing leaves the machine from
                    // an address that is only the machine's.
                    if inner.here.is_some() && !here {
                        return Err(LxError::EINVAL);
                    }
                    // Nor from an address of one version of IP to one
                    // of the other.
                    if matches!(
                        (inner.bound, peer.addr),
                        (Some(IpAddress::Ipv4(_)), IpAddress::Ipv6(_))
                            | (Some(IpAddress::Ipv6(_)), IpAddress::Ipv4(_))
                    ) {
                        return Err(LxError::ENETUNREACH);
                    }
                    let local = self.autobind(&mut inner)?;
                    inner.phase = Phase::Connecting;
                    inner.error = None;
                    inner.remote = Some(peer);
                    inner.lo6 |= lo6;
                    if here {
                        inner.window = JOINED_WINDOW;
                        inner.limit = self.joined_limit();
                        inner.local = Some(match peer.addr {
                            IpAddress::Ipv4(addr) => inner
                                .here
                                .map(IpAddress::Ipv4)
                                .or(inner.bound)
                                .unwrap_or_else(|| IpAddress::Ipv4(self.link.here_for(addr))),
                            own => inner.bound.unwrap_or(own),
                        });
                    }
                    self.stream.sync(&inner, Event::empty());
                    Some((local, inner.local, inner.bound))
                }
                // `__inet_stream_connect`: a connect that waits for the
                // first write to send its SYN was already made.
                Phase::Connecting if inner.deferred.is_some() => return Err(LxError::EISCONN),
                // A second connect on a socket that does not wait is
                // told the first is under way; one that waits, waits for
                // it.
                Phase::Connecting if inner.flags.contains(OpenFlags::NON_BLOCK) => {
                    return Err(LxError::EALREADY)
                }
                Phase::Connecting => None,
                // `__inet_stream_connect`: the connect that finds made
                // what one under way began is done (`SS_CONNECTED`).
                Phase::Open if !inner.ss_connected => {
                    inner.ss_connected = true;
                    return Ok(Start::Made);
                }
                Phase::Open | Phase::Listening | Phase::Over => return Err(LxError::EISCONN),
            }
        };
        if let Some((local, Some(from), _)) = started.filter(|_| here) {
            // Made or refused by the time this returns: there is nothing
            // to be in progress, and the wait below does not wait.
            let from = IpEndpoint::new(from, local);
            self.link.join(self.sock, peer.addr, peer.port, from, six);
            if self.opts.lock().sndbuf.is_some() {
                self.limit_joined();
            }
            return Ok(Start::Joined);
        } else if let Some((local, _, bound)) = started {
            let window = STREAM_WINDOW as u32;
            let mut connect = match peer.addr {
                IpAddress::Ipv6(addr) => {
                    connect6_message(self.sock, addr.0, peer.port, local, window)
                }
                IpAddress::Ipv4(addr) => {
                    connect_message(self.sock, addr.0, peer.port, local, window)
                }
                _ => return Err(LxError::EAFNOSUPPORT),
            };
            // From the address the socket was bound to, said after the
            // rest: a connect with none is as it always was.
            match bound {
                Some(IpAddress::Ipv4(from)) => connect.extend_from_slice(&from.0),
                Some(IpAddress::Ipv6(from)) => connect.extend_from_slice(&from.0),
                _ => {}
            }
            // Fast Open: what the SYN says and carries.
            let (no_cookie, user_mss, waits) = {
                let opts = self.opts.lock();
                (opts.fo_no_cookie, opts.maxseg, opts.fo_waits)
            };
            let (first, took) = match fo {
                Fo::None => (None, 0),
                Fo::Connect if fastopen::defers(peer.addr, no_cookie) => {
                    // `tcp_fastopen_defer_connect`: the SYN goes with the
                    // first write, which has the data.
                    let mut inner = self.stream.inner.lock();
                    inner.deferred = Some(connect);
                    self.stream.sync(&inner, Event::WRITABLE);
                    return Ok(Start::Deferred);
                }
                Fo::Connect | Fo::Data(_) => {
                    let data = match fo {
                        Fo::Data(data) => data,
                        _ => &[],
                    };
                    let plan = fastopen::plan(peer.addr, data.len(), no_cookie, user_mss);
                    let option = plan.option.as_ref().map(|(c, exp)| (&c[..], *exp));
                    let m = fastopen_message(
                        self.sock,
                        option,
                        &data[..plan.take],
                        waits && plan.take < data.len(),
                    );
                    (Some(m), plan.take)
                }
            };
            self.send_connect(first, connect)?;
            return Ok(Start::Sent { took });
        }
        Ok(Start::Waits)
    }

    /// Send the `CONNECT` (after the `FASTOPEN` that goes with it),
    /// keeping it for the next stack should this one die before it
    /// answers. No stack, no way out of the machine: `ENETDOWN`, here and
    /// not once more on what the socket does next.
    fn send_connect(&self, first: Option<Vec<u8>>, connect: Vec<u8>) -> LxResult<()> {
        self.stream.inner.lock().redial = Some(connect.clone());
        let (opts, maxseg) = {
            let opts = self.opts.lock();
            (opts.for_stack(), opts.maxseg)
        };
        // `TCP_MAXSEG` goes in the SYN: it is told first.
        if let Some(mss) = maxseg {
            let _ = self.link.tell(
                sockopt_message(self.sock, 6, 2, mss.min(i32::MAX as u32) as i32),
                true,
            );
        }
        let sent = match first {
            Some(m) => self.link.admit(m),
            None => Ok(()),
        }
        .and_then(|()| self.link.admit(connect));
        if let Err(e) = sent {
            let mut inner = self.stream.inner.lock();
            inner.phase = Phase::Fresh;
            inner.remote = None;
            inner.error = None;
            inner.redial = None;
            inner.deferred = None;
            self.stream.sync(&inner, Event::empty());
            return Err(e);
        }
        self.tell_opts(opts);
        self.tell_key();
        Ok(())
    }

    /// Wait for the connect under way (`started`: by this call) to end.
    async fn connect_wait(&self, started: bool) -> SysResult {
        let mut until = Until::default();
        loop {
            let until = {
                let mut inner = self.stream.inner.lock();
                match inner.phase {
                    Phase::Open => {
                        inner.ss_connected = true;
                        return Ok(0);
                    }
                    Phase::Connecting => {}
                    _ => {
                        let e = inner.error.take().unwrap_or(LxError::ECONNREFUSED);
                        inner.local = None;
                        self.stream.sync(&inner, Event::empty());
                        return Err(e);
                    }
                }
                until.of(&inner.patience.send)
            };
            // A signal ends the wait and leaves the connection being made,
            // as Linux does: the next connect waits for it again. So does
            // `SO_SNDTIMEO`, and what it answers is that the connection is
            // under way, or was already (`__inet_stream_connect`).
            let bus = self.stream.bus.clone();
            match crate::sync::wait_for_event_until(bus, Event::WRITABLE | Event::ERROR, until)
                .await
            {
                Err(LxError::EAGAIN) if started => return Err(LxError::EINPROGRESS),
                Err(LxError::EAGAIN) => return Err(LxError::EALREADY),
                other => other?,
            };
        }
    }
}

impl ServedTcpSocket {
    /// What a connection to another program of this machine lets wait
    /// unread, once `SO_SNDBUF` was set: that, doubled as it is kept,
    /// and the receive window of a peer whose buffers did not grow
    /// (`tcp_rmem[1]`). Otherwise [`JOINED_WINDOW`].
    fn joined_limit(&self) -> usize {
        const RMEM_DEFAULT: usize = 131_072;
        let sndbuf = self.opts.lock().sndbuf;
        sndbuf.map_or(JOINED_WINDOW, |s| (s + RMEM_DEFAULT).min(JOINED_WINDOW))
    }

    /// `SO_SNDBUF` on a connection within this machine: what it can
    /// write before `EAGAIN` is that much less, counting what waits
    /// unread already.
    fn limit_joined(&self) {
        let Some(peer) = self.link.joined(self.sock) else {
            return;
        };
        let limit = self.joined_limit();
        let peer = self
            .link
            .table
            .lock()
            .streams
            .get(&peer)
            .and_then(Weak::upgrade);
        if let Some(peer) = peer {
            peer.inner.lock().say_at = (limit / 2).max(1);
        }
        let mut inner = self.stream.inner.lock();
        if inner.phase != Phase::Open {
            inner.limit = limit;
            return;
        }
        let unread = inner.limit.min(JOINED_WINDOW).saturating_sub(inner.credit);
        inner.limit = limit;
        inner.credit = limit.saturating_sub(unread);
        self.stream.sync(&inner, Event::empty());
    }

    /// `SIOCOUTQ` (`tcp_ioctl`: `write_seq - snd_una`): what was written
    /// and the peer has not acknowledged. To a socket of this machine
    /// it went onto the peer's queue at once, as `lo` acknowledges it
    /// at once: none. A listener has none either.
    pub(crate) fn unsent(&self) -> usize {
        if self.link.joined(self.sock).is_some() {
            return 0;
        }
        let inner = self.stream.inner.lock();
        match inner.phase {
            Phase::Open | Phase::Over => inner.outq,
            _ => 0,
        }
    }

    /// The stamps the last byte written gets (`SO_TIMESTAMPING`), to the
    /// stack.
    fn tell_stamp(&self) {
        let of = {
            let inner = self.stream.inner.lock();
            inner.stamping.of_write(inner.written)
        };
        if let Some((bits, key)) = of {
            if self.link.joined(self.sock).is_none() {
                let name = own_opts::SOCKOPT_TSTAMP | bits;
                let m = sockopt_message(self.sock, SOL_TCP_LEVEL, name, key as i32);
                let _ = self.link.tell(m, true);
            }
        }
    }

    /// `SOCK_NOSPACE`, to the stack (not of a joined connection).
    fn tell_nospace(&self) {
        if self.link.joined(self.sock).is_none() {
            let m = sockopt_message(self.sock, SOL_TCP_LEVEL, own_opts::SOCKOPT_NOSPACE, 1);
            let _ = self.link.tell(m, true);
        }
    }

    /// Tell the stack the options its TCP follows ([`OP_SOCKOPT`]).
    fn tell_opts(&self, said: Vec<(u32, u32, i32)>) {
        for (level, opt, value) in said {
            let _ = self
                .link
                .tell(sockopt_message(self.sock, level, opt, value), true);
        }
    }

    /// A socket of `link`, `AF_INET6` when `v6`.
    pub fn new(link: Arc<StackLink>, v6: bool) -> LxResult<Self> {
        let stream = Stream::new(Inner::new(Phase::Fresh), v6);
        let sock = {
            let mut table = link.table.lock();
            table.next_sock += 1;
            let sock = table.next_sock;
            table.streams.insert(sock, Arc::downgrade(&stream));
            sock
        };
        Ok(ServedTcpSocket {
            base: KObjectBase::new(),
            link,
            sock,
            v6,
            stream,
            opts: Mutex::new(TcpOpts::default()),
        })
    }

    /// An `IPPROTO_MPTCP` socket of `link`: see `TcpOpts::mptcp`.
    pub fn new_mptcp(link: Arc<StackLink>, v6: bool) -> LxResult<Self> {
        let this = Self::new(link, v6)?;
        this.opts.lock().mptcp = true;
        Ok(this)
    }

    /// The socket's port, taking any when it has none: what a connect or
    /// a listen on an unbound socket does.
    fn autobind(&self, inner: &mut Inner) -> LxResult<u16> {
        if let Some(port) = inner.port {
            return Ok(port);
        }
        let takes = self.stream.takes(inner);
        let mut table = self.link.table.lock();
        let port = table
            .stream_ports
            .take(0, takes, None, self.sock, Sharing::default())?;
        drop(table);
        inner.port = Some(port);
        inner.holds_port = true;
        Ok(port)
    }

    /// The next bytes, taken off the queue or only looked at.
    async fn receive(&self, data: &mut [u8], take: bool) -> SysResult {
        let mut until = Until::default();
        // What the stack has sent and the link's task has not read yet may
        // be these bytes: looked for once, before sleeping for them.
        let mut looked = false;
        loop {
            let until = {
                let mut inner = self.stream.inner.lock();
                if inner.queued == 0 && !looked {
                    drop(inner);
                    looked = true;
                    self.link.pump();
                    continue;
                }
                if inner.queued > 0 {
                    if data.is_empty() {
                        return Ok(0);
                    }
                    let Some(n) = inner.read_out(data, take) else {
                        continue;
                    };
                    // Room is news for who still sends: the stack that
                    // carries the connection, not the one after it.
                    let say = if take && inner.phase == Phase::Open {
                        inner.consumed(n)
                    } else {
                        None
                    };
                    self.stream.sync(&inner, Event::empty());
                    drop(inner);
                    if let Some(bytes) = say {
                        self.link.stream_window(self.sock, bytes);
                    }
                    return Ok(n);
                }
                // `tcp_recvmsg`: what was queued first, then the error,
                // once, then the end.
                if let Some(e) = inner.error.take() {
                    self.stream.sync(&inner, Event::empty());
                    return Err(e);
                }
                if inner.eof || inner.read_closed || inner.phase == Phase::Over {
                    return Ok(0);
                }
                if matches!(inner.phase, Phase::Fresh | Phase::Listening) {
                    return Err(LxError::ENOTCONN);
                }
                if data.is_empty() {
                    return Ok(0);
                }
                if inner.flags.contains(OpenFlags::NON_BLOCK) {
                    return Err(LxError::EAGAIN);
                }
                until.of(&inner.patience.receive)
            };
            // Woken by bytes, by the end, or ended by a signal or by
            // `SO_RCVTIMEO` (`EAGAIN`).
            let bus = self.stream.bus.clone();
            crate::sync::wait_for_event_until(bus, Event::READABLE, until).await?;
        }
    }

    /// Stop taking connections: the ones nobody accepted are closed. One
    /// that is over already, with the stack that carried it, is nobody's
    /// to close: its number may be another's by now.
    fn unlisten(&self, (waiting, held): Queue) {
        // `inet_csk_listen_stop`: a SYN still unanswered is then answered
        // with a reset.
        for (sock, ..) in held {
            self.link.event(sock, EV_FAILED, WHY_REFUSED, &[]);
        }
        for (sock, stream) in waiting {
            let (open, port) = {
                let inner = stream.inner.lock();
                (
                    inner.phase == Phase::Open,
                    inner.port.filter(|_| inner.holds_port),
                )
            };
            // Nobody took it: the port it had of its listener is free.
            if let Some(port) = port {
                self.link.table.lock().stream_ports.free(port, sock);
            }
            self.link.forget(sock, &stream);
            if open {
                // `inet_csk_listen_stop`: one nobody took is reset.
                self.link.reset_at_close(sock);
                self.link.stream_close(sock);
            }
        }
    }

    /// Take this socket off the ports that are listened on.
    fn stop_listening(&self, port: Option<u16>) {
        if let Some(port) = port {
            let mut table = self.link.table.lock();
            table.listening.remove(port, self.sock);
            table.stream_ports.quiet(port, self.sock);
        }
    }

    fn nobody() -> Endpoint {
        Endpoint::Ip(IpEndpoint::UNSPECIFIED)
    }
}

impl Drop for ServedTcpSocket {
    fn drop(&mut self) {
        // A stack that starts to serve is told of a listener, or of a
        // connection the one before died while making, and then of its
        // close, or of neither: never the close first, which left it
        // listening or connecting for nobody.
        let _telling = self.link.telling.lock();
        let (linger_on, linger_sec) = {
            let opts = self.opts.lock();
            (opts.inet.linger_on, opts.inet.linger_sec)
        };
        let (port, waiting, lingers, known, resets) = {
            let mut inner = self.stream.inner.lock();
            // `tcp_close`: one that closes with something left to read
            // resets the connection, and a reset one leaves nothing. One
            // that closes first waits for the peer's last, and then
            // `TIME_WAIT`: its port is kept from now for that long.
            let open = inner.phase == Phase::Open && inner.queued == 0;
            let first = inner.first || !(inner.write_closed || inner.eof);
            (
                inner.port.filter(|_| inner.holds_port),
                inner.take_queue(),
                open && first,
                // What the stack, or the other end, has a socket for. One
                // whose connection failed it has let go of already, and
                // of a listener that is this machine's alone the stack
                // was never told.
                match inner.phase {
                    Phase::Connecting | Phase::Open => true,
                    Phase::Listening => inner.here.is_none(),
                    Phase::Fresh | Phase::Over => false,
                },
                // Left unread, or `SO_LINGER` of none: a reset.
                inner.phase == Phase::Open && (inner.queued > 0 || (linger_on && linger_sec == 0)),
            )
        };
        self.stop_listening(port);
        self.link.forget(self.sock, &self.stream);
        if let Some(port) = port {
            let mut table = self.link.table.lock();
            if lingers {
                let until = kernel_hal::timer::timer_now() + TIME_WAIT;
                table.stream_ports.linger(port, self.sock, until);
            } else {
                table.stream_ports.free(port, self.sock);
            }
        }
        self.unlisten(waiting);
        // A connection within this machine that was reset is known to
        // nobody but the table.
        if known || self.link.joined(self.sock).is_some() {
            if resets {
                self.link.reset_at_close(self.sock);
            }
            self.link.stream_close(self.sock);
        }
    }
}

#[async_trait]
impl Socket for ServedTcpSocket {
    async fn read(&self, data: &mut [u8]) -> (SysResult, Endpoint) {
        (self.receive(data, true).await, Self::nobody())
    }

    async fn peek(&self, data: &mut [u8]) -> (SysResult, Endpoint) {
        (self.receive(data, false).await, Self::nobody())
    }

    /// As many of `data` as the stack still takes. `EAGAIN` when it takes
    /// none, and the socket is not writable until it does: the system
    /// call waits for that, for a socket that blocks.
    fn write(&self, data: &[u8], _sendto_endpoint: Option<Endpoint>) -> SysResult {
        // The first write of a `TCP_FASTOPEN_CONNECT` connect sends its
        // SYN, with as much of `data` as that takes.
        let (deferred, blocking) = {
            let inner = self.stream.inner.lock();
            (
                inner.deferred.is_some(),
                !inner.flags.contains(OpenFlags::NON_BLOCK),
            )
        };
        if deferred {
            // A write that blocks waits for the connection it opens, and
            // the rest of it goes with the handshake's ACK
            // (`sk_write_pending`), as a blocking `sendto` does.
            self.opts.lock().fo_waits = blocking;
            return match self.deferred_go(data)? {
                0 => Err(LxError::EINPROGRESS),
                // The system call waits for the connection, and comes back.
                n if blocking => {
                    self.stream.inner.lock().syn_took = Some(n);
                    Err(LxError::EAGAIN)
                }
                n => Ok(n),
            };
        }
        let n = {
            let mut inner = self.stream.inner.lock();
            if inner.syn_took.is_some() && inner.phase != Phase::Connecting {
                let took = inner.syn_took.take().unwrap_or(0);
                if inner.phase == Phase::Open {
                    return Ok(took.min(data.len()));
                }
            }
            match inner.phase {
                Phase::Open if !inner.write_closed => {}
                Phase::Connecting => return Err(LxError::EAGAIN),
                // `sk_stream_error`: the error the connection left, once,
                // and a broken pipe from then on.
                _ => {
                    let e = inner.error.take().unwrap_or(LxError::EPIPE);
                    self.stream.sync(&inner, Event::empty());
                    return Err(e);
                }
            }
            if data.is_empty() {
                return Ok(0);
            }
            let room = own_opts::Room::bound(inner.room, inner.credit, inner.written);
            let n = data.len().min(room);
            inner.credit -= n;
            inner.outq += n;
            inner.written += n as u64;
            self.stream.sync(&inner, Event::empty());
            let cut = n < data.len() && !inner.nospace;
            inner.nospace |= cut;
            (n, cut)
        };
        let (n, cut) = n;
        if n == 0 {
            if cut {
                self.tell_nospace();
            }
            return Err(LxError::EAGAIN);
        }
        // All the room allows, as `tcp_sendmsg` takes it, in as many
        // `WRITE`s as that needs: a send that does not wait is not cut
        // at the size of one message.
        for (i, chunk) in data[..n].chunks(WRITE_MAX).enumerate() {
            if let Err(e) = self.link.stream_write(self.sock, chunk) {
                // What went before is sent; the room the rest had is not
                // used.
                let done = i * WRITE_MAX;
                let mut inner = self.stream.inner.lock();
                inner.credit += n - done;
                inner.outq -= n - done;
                inner.written -= (n - done) as u64;
                return if done > 0 { Ok(done) } else { Err(e) };
            }
        }
        if cut {
            self.tell_nospace();
        }
        self.tell_stamp();
        Ok(n)
    }

    fn poll(&self, _events: PollEvents) -> (bool, bool, bool) {
        let inner = self.stream.inner.lock();
        (readable(&inner), writable(&inner), failed(&inner))
    }

    async fn connect(&self, endpoint: Endpoint) -> SysResult {
        let nonblock = self
            .stream
            .inner
            .lock()
            .flags
            .contains(OpenFlags::NON_BLOCK);
        let fo = if self.opts.lock().fo_connect {
            Fo::Connect
        } else {
            Fo::None
        };
        match self.connect_start(endpoint, fo)? {
            Start::Deferred => Ok(0),
            Start::Made => Ok(0),
            // To this machine too: made at once, said as one under way
            // (`tcp_v4_connect` is done before the handshake is).
            Start::Joined if nonblock => {
                let phase = self.stream.inner.lock().phase;
                match phase {
                    // Made, or left waiting for room on a full queue.
                    Phase::Open | Phase::Connecting => Err(LxError::EINPROGRESS),
                    _ => self.connect_wait(true).await,
                }
            }
            Start::Sent { .. } if nonblock => Err(LxError::EINPROGRESS),
            Start::Sent { .. } | Start::Joined => self.connect_wait(true).await,
            Start::Waits => self.connect_wait(false).await,
        }
    }

    fn bind(&self, endpoint: Endpoint) -> SysResult {
        let Endpoint::Ip(mut local) = endpoint else {
            return Err(LxError::EINVAL);
        };
        // `inet6_bind`: an address of IPv4 is none for a socket that is
        // for IPv6 only.
        if self.stream.inner.lock().only6 && disguised(local.addr) {
            return Err(LxError::EINVAL);
        }
        let lo6 = is_lo6(local.addr);
        local.addr = either(self.v6, local.addr, LxError::EADDRNOTAVAIL)?;
        match local.addr {
            IpAddress::Unspecified => {}
            IpAddress::Ipv4(addr) if addr.is_unspecified() => {}
            // This machine's alone: see `listen`.
            IpAddress::Ipv4(addr) if addr.is_loopback() => {}
            // An address of a card's, its first or another: heard at like
            // every address, and what the socket connects from.
            IpAddress::Ipv4(addr) if self.link.is_here(addr) => {}
            IpAddress::Ipv6(addr) if self.link.has6(&addr) => {}
            IpAddress::Ipv4(_) | IpAddress::Ipv6(_) => return Err(LxError::EADDRNOTAVAIL),
            _ => return Err(LxError::EAFNOSUPPORT),
        }
        let here = match local.addr {
            IpAddress::Ipv4(addr) if addr.is_loopback() => Some(addr),
            _ => None,
        };
        let bound = match local.addr {
            IpAddress::Ipv4(addr) if !addr.is_unspecified() && here.is_none() => Some(local.addr),
            IpAddress::Ipv6(_) => Some(local.addr),
            _ => None,
        };
        let mut inner = self.stream.inner.lock();
        // `inet_bind`: a socket that has a port, or is past needing one,
        // is `EINVAL`.
        if inner.port.is_some() || inner.phase != Phase::Fresh {
            return Err(LxError::EINVAL);
        }
        let takes = self.stream.takes(&inner);
        let sharing = Sharing {
            reuse: inner.reuse,
            shares: false,
        };
        let port = self.link.table.lock().stream_ports.take(
            local.port,
            takes,
            here.map(IpAddress::Ipv4).or(bound),
            self.sock,
            sharing,
        )?;
        inner.port = Some(port);
        inner.holds_port = true;
        inner.port_asked = local.port != 0;
        inner.lo6 = lo6;
        inner.here = here;
        inner.bound = bound;
        Ok(0)
    }

    /// The stack keeps a socket ready for each connection it is to take at
    /// once (`LISTEN`'s backlog), and a SYN that finds none is not answered:
    /// its peer tries again a second later or more. A fixed 8 made a burst
    /// of 16 connections to nginx (backlog 511) wait 1 to 5 s for half of
    /// them.
    fn listen_backlog(&self, backlog: u16) -> SysResult {
        {
            let mut inner = self.stream.inner.lock();
            if inner.phase == Phase::Fresh {
                inner.backlog = backlog.max(1);
                inner.told_backlog = backlog;
            }
        }
        self.listen()
    }

    fn listen(&self) -> SysResult {
        let _telling = self.link.telling.lock();
        let port = {
            let mut inner = self.stream.inner.lock();
            match inner.phase {
                Phase::Listening => return Ok(0),
                Phase::Fresh => {}
                // `inet_listen`: only a closed socket can start listening.
                _ => return Err(LxError::EINVAL),
            }
            let port = self.autobind(&mut inner)?;
            // `inet_csk_get_port`, again: of the sockets that share a
            // port by `SO_REUSEADDR`, one listens.
            self.link
                .table
                .lock()
                .stream_ports
                .listen(port, self.sock)?;
            inner.phase = Phase::Listening;
            inner.error = None;
            self.stream.sync(&inner, Event::empty());
            // Where the programs of this machine find it.
            let takes = self.stream.takes(&inner);
            self.link
                .table
                .lock()
                .listening
                .insert(port, self.sock, takes, whose(&inner));
            // Bound to an address of 127.0.0.0/8, it is theirs alone: the
            // stack, which would bring it what the card hears, is not
            // told.
            if inner.here.is_some() {
                return Ok(0);
            }
            port
        };
        // With no stack to tell it listens all the same, for the programs
        // of this machine: the next stack is told when it comes.
        let listen = self.stream.listen_message(self.sock, port);
        if let Err(LxError::ENOBUFS) = self.link.admit(listen) {
            // A stack with too much unread: it does not listen, here
            // either. A program of this machine may have connected
            // meanwhile, and is closed.
            let waiting = {
                let mut inner = self.stream.inner.lock();
                inner.phase = Phase::Fresh;
                let waiting = inner.take_queue();
                self.stream.sync(&inner, Event::empty());
                waiting
            };
            self.stop_listening(Some(port));
            self.unlisten(waiting);
            return Err(LxError::ENOBUFS);
        }
        let opts = self.opts.lock().for_listener();
        self.tell_opts(opts);
        self.tell_key();
        Ok(0)
    }

    fn is_listening(&self) -> bool {
        self.stream.inner.lock().phase == Phase::Listening
    }

    /// `tcp_disconnect`, a `connect` of `AF_UNSPEC`: the connection is
    /// reset, a listener stops, and the socket is a new one again, with
    /// its port only if `bind` asked for it by number.
    fn disconnect(&self) -> SysResult {
        let _telling = self.link.telling.lock();
        let (phase, port, freed, waiting, told) = {
            let mut inner = self.stream.inner.lock();
            let phase = inner.phase;
            if phase == Phase::Fresh {
                return Ok(0);
            }
            let port = inner.port.filter(|_| inner.holds_port);
            let freed = port.filter(|_| !inner.port_asked);
            let told = inner.here.is_none();
            let waiting = inner.take_queue();
            let mut fresh = Inner::new(Phase::Fresh);
            fresh.flags = inner.flags;
            fresh.reuse = inner.reuse;
            fresh.only6 = inner.only6;
            fresh.infos = inner.infos;
            if freed.is_none() && port.is_some() {
                fresh.port = inner.port;
                fresh.holds_port = true;
                fresh.port_asked = true;
                fresh.here = inner.here;
                fresh.bound = inner.bound;
            }
            *inner = fresh;
            self.stream.sync(&inner, Event::READABLE | Event::WRITABLE);
            (phase, port, freed, waiting, told)
        };
        match phase {
            Phase::Listening => {
                self.stop_listening(port);
                self.unlisten(waiting);
                if told {
                    let _ = self.link.tell(close_message(self.sock), true);
                }
            }
            Phase::Connecting | Phase::Open => {
                self.link.reset_at_close(self.sock);
                self.link.stream_close(self.sock);
            }
            Phase::Fresh | Phase::Over => {}
        }
        if let Some(port) = freed {
            self.link.table.lock().stream_ports.free(port, self.sock);
        }
        Ok(0)
    }

    fn shutdown(&self, howto: usize) -> SysResult {
        let (rd, wr) = shutdown_sides(howto)?;
        // A listener that stops is closed as one that is gone, and for
        // the same reason (see `drop`).
        let _telling = rd.then(|| self.link.telling.lock());
        let mut inner = self.stream.inner.lock();
        match inner.phase {
            // `inet_shutdown` on a listener: the read side stops it,
            // `SHUT_WR` alone leaves it listening.
            Phase::Listening => {
                if rd {
                    inner.phase = Phase::Fresh;
                    let waiting = inner.take_queue();
                    let (port, told) = (inner.port, inner.here.is_none());
                    self.stream.sync(&inner, Event::READABLE);
                    drop(inner);
                    self.stop_listening(port);
                    self.unlisten(waiting);
                    if told {
                        let _ = self.link.tell(close_message(self.sock), true);
                    }
                }
                Ok(0)
            }
            Phase::Open => {
                let fin = wr && !inner.write_closed;
                inner.first |= fin && !inner.eof;
                inner.read_closed |= rd;
                inner.write_closed |= wr;
                self.stream.sync(&inner, Event::READABLE | Event::WRITABLE);
                drop(inner);
                if fin {
                    self.link.stream_shutdown(self.sock)?;
                }
                Ok(0)
            }
            // `inet_shutdown` on a socket that is not connected: the
            // sides are recorded, and the call fails.
            _ => {
                inner.read_closed |= rd;
                self.stream.sync(&inner, Event::READABLE);
                Err(LxError::ENOTCONN)
            }
        }
    }

    async fn accept(&self) -> LxResult<(Arc<dyn FileLike>, Endpoint)> {
        let mut until = Until::default();
        loop {
            let until = {
                let mut inner = self.stream.inner.lock();
                if inner.phase != Phase::Listening {
                    return Err(LxError::EINVAL);
                }
                if let Some((sock, stream)) = inner.waiting.pop_front() {
                    self.stream.sync(&inner, Event::empty());
                    let patience = inner.patience;
                    let takes = self.stream.takes(&inner);
                    let next = inner.held.pop_front();
                    drop(inner);
                    // Room again: the first connect that found none
                    // gets in, if it still waits.
                    if let Some((them, to, from, six)) = next {
                        self.link.join_held(them, to, from, six);
                    }
                    // `sk_clone_lock`: the connection has the listener's
                    // timeouts.
                    let from = {
                        let mut child = stream.inner.lock();
                        child.patience = patience;
                        (child.remote, child.lo6)
                    };
                    let socket = Arc::new(ServedTcpSocket {
                        base: KObjectBase::new(),
                        link: self.link.clone(),
                        sock,
                        v6: self.v6,
                        stream,
                        opts: Mutex::new(self.opts.lock().clone()),
                    });
                    let (from, lo6) = from;
                    let from = shown_lo6(takes, from.unwrap_or(IpEndpoint::UNSPECIFIED), lo6);
                    return Ok((socket as Arc<dyn FileLike>, Endpoint::Ip(from)));
                }
                if inner.flags.contains(OpenFlags::NON_BLOCK) {
                    return Err(LxError::EAGAIN);
                }
                until.of(&inner.patience.receive)
            };
            let bus = self.stream.bus.clone();
            crate::sync::wait_for_event_until(bus, Event::READABLE, until).await?;
        }
    }

    fn endpoint(&self) -> Option<Endpoint> {
        let inner = self.stream.inner.lock();
        let addr = address(&inner, &self.link);
        let local = IpEndpoint::new(addr, inner.port.unwrap_or(0));
        Some(Endpoint::Ip(shown_lo6(
            self.stream.takes(&inner),
            local,
            inner.lo6,
        )))
    }

    fn remote_endpoint(&self) -> Option<Endpoint> {
        let inner = self.stream.inner.lock();
        inner
            .remote
            .filter(|_| inner.phase == Phase::Open)
            .map(|remote| Endpoint::Ip(shown_lo6(self.stream.takes(&inner), remote, inner.lo6)))
    }

    fn take_so_error(&self) -> i32 {
        let mut inner = self.stream.inner.lock();
        let error = inner.error.take();
        self.stream.sync(&inner, Event::empty());
        error.map_or(0, |e| e as isize as i32)
    }

    fn is_tcp(&self) -> bool {
        true
    }

    fn is_inet(&self) -> bool {
        true
    }

    fn so_domain(&self) -> Option<u32> {
        Some(if self.v6 {
            Domain::AF_INET6 as u32
        } else {
            Domain::AF_INET as u32
        })
    }

    fn getsockopt_own(&self, level: usize, opt: usize) -> Option<Vec<u8>> {
        // `IPV6_V6ONLY`: whether it was told to carry IPv6 alone.
        (self.v6 && level == icmp6::IPPROTO_IPV6 && opt == icmp6::IPV6_V6ONLY).then(|| {
            let only6 = self.stream.inner.lock().only6;
            i32::from(only6).to_ne_bytes().to_vec()
        })
    }

    fn so_protocol(&self) -> Option<u32> {
        Some(if self.opts.lock().mptcp { 262 } else { 6 }) // IPPROTO_MPTCP / IPPROTO_TCP
    }

    fn socket_type(&self) -> Option<SocketType> {
        Some(SocketType::SOCK_STREAM)
    }

    fn setsockopt(&self, level: usize, opt: usize, data: &[u8]) -> SysResult {
        // `IPV6_V6ONLY`: something to say before the socket has a port,
        // which is its own for what it carries (`do_ipv6_setsockopt`).
        if self.v6 && level == icmp6::IPPROTO_IPV6 && opt == icmp6::IPV6_V6ONLY {
            let only6 = icmp6::flag(data)?;
            let mut inner = self.stream.inner.lock();
            if inner.port.is_some() {
                return Err(LxError::EINVAL);
            }
            inner.only6 = only6;
            return Ok(0);
        }
        // `SO_ZEROCOPY` (`sock_setsockopt`: a stream of IP's may have it).
        if level == SOL_SOCKET && opt == SO_ZEROCOPY {
            let on = icmp6::flag(data)?;
            self.opts.lock().zerocopy = on;
            return Ok(0);
        }
        // `SO_TIMESTAMPING` (`sock_set_timestamping`).
        if level == SOL_SOCKET
            && matches!(
                opt,
                tstamp::SO_TIMESTAMPING_OLD | tstamp::SO_TIMESTAMPING_NEW
            )
        {
            let flags = data
                .get(..4)
                .map(|b| u32::from_ne_bytes([b[0], b[1], b[2], b[3]]))
                .ok_or(LxError::EINVAL)?;
            let mut inner = self.stream.inner.lock();
            let open = matches!(inner.phase, Phase::Connecting | Phase::Open);
            let (written, acked) = (inner.written, inner.written - inner.outq as u64);
            let new = opt == tstamp::SO_TIMESTAMPING_NEW;
            inner
                .stamping
                .set(flags, new, written, acked, open)
                .ok_or(LxError::EINVAL)?;
            return Ok(0);
        }
        // `SO_REUSEADDR`: what the socket takes its port with.
        if level == SOL_SOCKET && opt == SO_REUSEADDR {
            self.stream.inner.lock().reuse = icmp6::flag(data)?;
            return Ok(0);
        }
        if let Some(kept) = self.stream.inner.lock().patience.set(level, opt, data) {
            return kept;
        }
        if let Some(kept) = self.fastopen_setsockopt(level, opt, data) {
            return kept;
        }
        const IPPROTO_TCP: usize = 6;
        let mut opts = self.opts.lock();
        let kept = if level == IPPROTO_TCP {
            opts.set_tcp(opt, data)
        } else if level == SOL_SOCKET {
            opts.set_buf(opt, data)
                .or_else(|| opts.inet.try_setsockopt(level, opt, data))
        } else {
            opts.inet.try_setsockopt(level, opt, data)
        };
        let said = opts.for_stack();
        let for_listener = opts.for_listener();
        drop(opts);
        let answer = kept.unwrap_or_else(|| setsockopt_unstored(self, level, opt, data));
        if answer.is_ok() && level == SOL_SOCKET && matches!(opt, 7 | 32) {
            self.limit_joined();
        }
        // What the stack follows, for a socket the stack has.
        let phase = self.stream.inner.lock().phase;
        let has = matches!(phase, Phase::Connecting | Phase::Open | Phase::Listening);
        // A listener's `TCP_MAXSEG` is what its connections offer.
        if answer.is_ok() && phase == Phase::Listening && (level, opt) == (6, 2) {
            self.tell_opts(for_listener);
            return answer;
        }
        let followed = matches!(
            (level, opt),
            (6, 1) | (6, 3) | (6, 7) | (6, 18) | (6, 25) | (1, 7) | (1, 8) | (1, 32) | (1, 33)
        );
        if answer.is_ok() && has && followed {
            // Turned off is said too: it is no default then. Each of the
            // two is said alone, as what it does is at once.
            let tcp_flag = matches!((level, opt), (6, 1) | (6, 3));
            if matches!((level, opt), (6, 25) | (6, 18)) {
                // Back to the machine's is said too, as 0.
                let mark = said.iter().find(|s| (s.0, s.1) == (6, opt as u32));
                self.tell_opts(vec![(6, opt as u32, mark.map_or(0, |s| s.2))]);
            } else if tcp_flag {
                let on = said.contains(&(6, opt as u32, 1));
                self.tell_opts(vec![(6, opt as u32, on as i32)]);
            } else {
                self.tell_opts(said);
            }
        }
        answer
    }

    fn so_reuseaddr(&self) -> bool {
        self.stream.inner.lock().reuse
    }

    fn get_buffer_capacity(&self) -> Option<(usize, usize)> {
        Some(self.opts.lock().buffers())
    }

    fn tcp_getsockopt(&self, opt: usize) -> Option<LxResult<Vec<u8>>> {
        const TCP_MAXSEG: usize = 2;
        const TCP_INFO: usize = 11;
        const TCP_NOTSENT_LOWAT: usize = 25;
        const TCP_CC_INFO: usize = 26;
        const TCP_CORK: usize = 3;
        const TCP_SYNCNT: usize = 7;
        const TCP_INQ: usize = 36;
        if opt == TCP_INQ {
            return Some(Ok((self.opts.lock().inq as i32).to_ne_bytes().to_vec()));
        }
        if opt == TCP_CORK {
            return Some(Ok((self.opts.lock().cork as i32).to_ne_bytes().to_vec()));
        }
        if opt == TCP_SYNCNT {
            let n = self.opts.lock().syncnt.unwrap_or_else(|| {
                super::sysctl::int("ipv4", "tcp_syn_retries").unwrap_or(6) as u32
            });
            return Some(Ok(n.to_ne_bytes().to_vec()));
        }
        let (phase, info) = {
            let inner = self.stream.inner.lock();
            (inner.phase, inner.info.clone())
        };
        let info = info.filter(|_| matches!(phase, Phase::Connecting | Phase::Open | Phase::Over));
        let word = |at: usize| {
            info.as_ref()
                .and_then(|i| i.get(at..at + 4))
                .map(|b| u32::from_ne_bytes([b[0], b[1], b[2], b[3]]))
        };
        let opts = self.opts.lock();
        Some(Ok(match opt {
            // Of one over: `tcp_done` left it `TCP_CLOSE`, whatever the
            // stack said last.
            TCP_INFO if phase == Phase::Over && info.is_some() => {
                let mut over = info.clone().unwrap_or_default();
                over[0] = 7;
                over
            }
            TCP_INFO => info.clone().unwrap_or_else(|| {
                // Of a socket with no connection: its state alone
                // (`TCP_LISTEN` 10, `TCP_CLOSE` 7).
                let mut none = vec![0u8; 280];
                none[0] = if phase == Phase::Listening { 10 } else { 7 };
                none
            }),
            // `tcp_get_info`'s `tp->mss_cache`; before a connection, what
            // was set or `TCP_MSS_DEFAULT`.
            TCP_MAXSEG => word(16)
                .filter(|&mss| mss != 0)
                .or(opts.maxseg)
                .unwrap_or(536)
                .to_ne_bytes()
                .to_vec(),
            // The socket's own, apart from the sysctl: 0 when it has none
            // (`notsent-lowat-sysctl.pkt`).
            TCP_NOTSENT_LOWAT => opts.notsent_lowat.unwrap_or(0).to_ne_bytes().to_vec(),
            // reno and cubic have nothing to say.
            TCP_CC_INFO => Vec::new(),
            TCP_USER_TIMEOUT => opts.user_timeout.to_ne_bytes().to_vec(),
            _ => {
                drop(opts);
                return self.fastopen_getsockopt(opt);
            }
        }))
    }

    fn opens_with_send(&self) -> bool {
        true
    }

    async fn fastopen_send(
        &self,
        data: &[u8],
        to: Option<Endpoint>,
        fastopen: bool,
        nonblock: bool,
    ) -> Option<SysResult> {
        self.fastopen_send_of(data, to, fastopen, nonblock).await
    }

    async fn tcp_settle(&self, level: usize, opt: usize) {
        // `TCP_NOTSENT_LOWAT` on a connection: the next write takes what
        // the stack says the mark lets it (`EV_ROOM`), which it says at
        // once.
        // So does `SO_SNDBUF`, which the stack counts the buffer with.
        if !matches!((level, opt), (6, 25) | (1, 7))
            || self.stream.inner.lock().phase != Phase::Open
        {
            return;
        }
        if (level, opt) == (6, 25) {
            let mark = self.opts.lock().notsent_lowat;
            let mark = mark.unwrap_or_else(|| {
                super::sysctl::int("ipv4", "tcp_notsent_lowat").map_or(u32::MAX, |n| n as u32)
            });
            if mark == u32::MAX {
                return;
            }
        }
        let before = self.stream.inner.lock().rooms;
        for _ in 0..200 {
            if self.stream.inner.lock().rooms != before {
                return;
            }
            let at = kernel_hal::timer::timer_now() + core::time::Duration::from_micros(500);
            kernel_hal::thread::sleep_until(at).await;
        }
    }

    async fn tcp_refresh(&self) {
        let has = matches!(
            self.stream.inner.lock().phase,
            Phase::Connecting | Phase::Open
        );
        if !has {
            return;
        }
        let before = self.stream.inner.lock().infos;
        if self.link.tell(header(OP_INFO, self.sock, 0), true).is_err() {
            return;
        }
        // The answer comes with the stack's next turn: a few ms at most.
        for _ in 0..200 {
            if self.stream.inner.lock().infos != before {
                return;
            }
            let at = kernel_hal::timer::timer_now() + core::time::Duration::from_micros(500);
            kernel_hal::thread::sleep_until(at).await;
        }
    }

    fn so_broadcast(&self) -> bool {
        self.opts.lock().inet.broadcast
    }

    fn so_keepalive(&self) -> bool {
        self.opts.lock().inet.keepalive
    }

    fn so_reuseport(&self) -> bool {
        self.opts.lock().inet.reuse_port
    }

    fn send_more(&self, more: bool) {
        // Said when it changes: most sends say what the last did.
        {
            let mut opts = self.opts.lock();
            if opts.more_said == more {
                return;
            }
            opts.more_said = more;
        }
        if self.link.joined(self.sock).is_none() {
            let m = sockopt_message(self.sock, SOL_TCP_LEVEL, SOCKOPT_MORE, more as i32);
            let _ = self.link.tell(m, true);
        }
    }

    /// `TCP_CM_INQ` for a socket with `TCP_INQ` on: `tcp_inq_hint`, what is
    /// left to read, or 1 for none once the peer has said its end.
    fn recv_cmsgs(&self) -> Vec<(i32, i32, i32)> {
        const SOL_TCP: i32 = 6;
        const TCP_CM_INQ: i32 = 36;
        if !self.opts.lock().inq {
            return Vec::new();
        }
        let inner = self.stream.inner.lock();
        let mut inq = inner.queued.min(i32::MAX as usize) as i32;
        let done = matches!(inner.phase, Phase::Over) || (inner.phase == Phase::Open && inner.eof);
        if inq == 0 && done {
            inq = 1;
        }
        alloc::vec![(SOL_TCP, TCP_CM_INQ, inq)]
    }

    fn at_urgent_mark(&self) -> bool {
        self.stream.inner.lock().before_urgent() == Some(0)
    }

    fn zerocopy_frags(&self) -> bool {
        self.opts.lock().zerocopy && self.link.joined(self.sock).is_none()
    }

    fn send_zerocopy(&self) {
        if !self.opts.lock().zerocopy || self.link.joined(self.sock).is_some() {
            return;
        }
        let id = {
            let mut inner = self.stream.inner.lock();
            let id = inner.zckey;
            inner.zckey = id.wrapping_add(1);
            id
        };
        let m = sockopt_message(self.sock, SOL_TCP_LEVEL, SOCKOPT_ZEROCOPY, id as i32);
        let _ = self.link.tell(m, true);
    }

    /// `ip_recv_error` of a `MSG_ZEROCOPY` notice: its range of sends,
    /// copied (`SO_EE_CODE_ZEROCOPY_COPIED`: the stack copies), and no
    /// offender.
    fn recv_err(&self) -> Option<(i32, i32, Vec<u8>)> {
        self.recv_err_all().and_then(|(mut m, _)| m.pop())
    }

    /// `ip_recv_error`: a `MSG_ZEROCOPY` notice, or a stamp of
    /// `SO_TIMESTAMPING` ([`tstamp`]).
    fn recv_err_all(&self) -> Option<(Vec<(i32, i32, Vec<u8>)>, bool)> {
        const SO_EE_ORIGIN_ZEROCOPY: u8 = 5;
        const SO_EE_CODE_ZEROCOPY_COPIED: u8 = 1;
        let (item, stamping) = {
            let mut inner = self.stream.inner.lock();
            let item = inner.errq.pop_front()?;
            self.stream.sync(&inner, Event::empty());
            (item, inner.stamping)
        };
        let (lo, hi) = match item {
            tstamp::ErrItem::Zerocopy(lo, hi) => (lo, hi),
            tstamp::ErrItem::Stamp { key, kind, at } => {
                return Some(stamping.messages(key, kind, at, self.v6));
            }
        };
        let mut bytes = Vec::with_capacity(16 + 28);
        bytes.extend_from_slice(&0u32.to_ne_bytes());
        bytes.extend_from_slice(&[SO_EE_ORIGIN_ZEROCOPY, 0, SO_EE_CODE_ZEROCOPY_COPIED, 0]);
        bytes.extend_from_slice(&lo.to_ne_bytes());
        bytes.extend_from_slice(&hi.to_ne_bytes());
        // `struct sockaddr_in` or `sockaddr_in6`, of nobody.
        bytes.resize(16 + if self.v6 { 28 } else { 16 }, 0);
        let m = if self.v6 {
            (41, 25, bytes) // SOL_IPV6, IPV6_RECVERR
        } else {
            (0, 11, bytes) // SOL_IP, IP_RECVERR
        };
        Some((alloc::vec![m], false))
    }

    fn send_eor(&self) {
        // A joined connection has no segments to keep apart.
        if self.link.joined(self.sock).is_none() {
            let m = sockopt_message(self.sock, SOL_TCP_LEVEL, SOCKOPT_EOR, 1);
            let _ = self.link.tell(m, true);
        }
    }

    fn so_linger(&self) -> (bool, i32) {
        let opts = self.opts.lock();
        (opts.inet.linger_on, opts.inet.linger_sec)
    }

    fn ip_tos(&self) -> u32 {
        self.opts.lock().inet.ip_tos
    }

    fn ip_ttl(&self) -> u32 {
        self.opts.lock().inet.ip_ttl
    }

    fn ip_multicast_ttl(&self) -> u32 {
        self.opts.lock().inet.mcast_ttl
    }

    fn ip_multicast_loop(&self) -> bool {
        self.opts.lock().inet.mcast_loop
    }

    fn ip_multicast_if(&self) -> u32 {
        self.opts.lock().inet.mcast_if
    }

    fn tcp_nodelay(&self) -> bool {
        self.opts.lock().nodelay
    }

    fn tcp_keepidle(&self) -> Option<u32> {
        self.opts.lock().keepidle
    }

    fn tcp_keepintvl(&self) -> Option<u32> {
        self.opts.lock().keepintvl
    }

    fn tcp_keepcnt(&self) -> Option<u32> {
        self.opts.lock().keepcnt
    }

    fn so_rcvtimeo(&self) -> [u8; 16] {
        self.stream.inner.lock().patience.receive
    }

    fn so_sndtimeo(&self) -> [u8; 16] {
        self.stream.inner.lock().patience.send
    }
}

impl_kobject!(ServedTcpSocket);

#[async_trait]
impl FileLike for ServedTcpSocket {
    fn metadata(&self) -> LxResult<rcore_fs::vfs::Metadata> {
        Ok(crate::fs::anon_metadata(
            rcore_fs::vfs::FileType::Socket,
            self.id() as usize,
        ))
    }

    fn flags(&self) -> OpenFlags {
        self.stream.inner.lock().flags
    }

    fn set_flags(&self, f: OpenFlags) -> LxResult {
        self.stream.inner.lock().flags.take_settable(f);
        Ok(())
    }

    async fn read(&self, buf: &mut [u8]) -> LxResult<usize> {
        Socket::read(self, buf).await.0
    }

    async fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> LxResult<usize> {
        Err(LxError::ESPIPE)
    }

    fn write(&self, buf: &[u8]) -> LxResult<usize> {
        // `write(2)` is a send without `MSG_MORE`.
        self.send_more(false);
        Socket::write(self, buf, None)
    }

    fn poll(&self, _events: PollEvents) -> LxResult<PollStatus> {
        let inner = self.stream.inner.lock();
        Ok(PollStatus {
            read: readable(&inner),
            write: writable(&inner),
            error: failed(&inner),
            // `tcp_poll`: both directions are over, or the socket is in
            // `TCP_CLOSE` (never connected, or its connect failed:
            // `fastopen/client/poll.pkt`).
            hangup: matches!(inner.phase, Phase::Over | Phase::Fresh)
                || ((inner.eof || inner.read_closed) && inner.write_closed),
        })
    }

    /// The wait of a write that found no room, or of a read that blocks
    /// (`splice`): nothing else asks for it, so it ends with `SO_SNDTIMEO`
    /// or `SO_RCVTIMEO` (`EAGAIN`) as that call does in Linux.
    async fn async_poll(&self, events: PollEvents) -> LxResult<PollStatus> {
        let (read, write) = (events.wants_read(), events.wants_write());
        let mut until = Until::default();
        let mut mask = Event::ERROR;
        if read {
            mask |= Event::READABLE;
        }
        if write {
            mask |= Event::WRITABLE;
        }
        loop {
            let status = FileLike::poll(self, events)?;
            if (read && status.read)
                || (write && status.write)
                || status.error
                || status.hangup
                || !(read || write)
            {
                return Ok(status);
            }
            let until = {
                let inner = self.stream.inner.lock();
                until.of(if write {
                    &inner.patience.send
                } else {
                    &inner.patience.receive
                })
            };
            crate::sync::wait_for_event_until(self.stream.bus.clone(), mask, until).await?;
        }
    }

    fn subscribe_readiness(
        &self,
        events: PollEvents,
        waker: &core::task::Waker,
    ) -> Option<crate::sync::ReadinessSub> {
        let mask = crate::fs::poll_events_to_bus_mask(events);
        Some(crate::sync::subscribe_readiness_on(
            &self.stream.bus,
            mask,
            waker,
        ))
    }

    fn readiness_seq(&self, events: PollEvents) -> Option<u64> {
        let mask = crate::fs::poll_events_to_bus_mask(events);
        Some(self.stream.bus.lock().seq_for(mask))
    }

    fn subscribe_edge(
        &self,
        events: PollEvents,
        waker: &core::task::Waker,
        seen: u64,
    ) -> Option<crate::sync::ReadinessSub> {
        let mask = crate::fs::poll_events_to_bus_mask(events);
        Some(crate::sync::subscribe_edge_on(
            &self.stream.bus,
            mask,
            waker,
            seen,
        ))
    }

    /// What `ifconfig` and `ip` ask of any socket: the interfaces are
    /// still the kernel's to list, whichever stack the socket is of.
    fn ioctl(&self, request: usize, arg1: usize, arg2: usize, arg3: usize) -> LxResult<usize> {
        if request == super::SIOCOUTQ {
            return super::say_outq(arg1, self.unsent());
        }
        crate::net::handle_net_ioctl(request, arg1, arg2, arg3, false)
    }

    /// `SIOCOUTQ` for io_uring's `SOCKET_URING_OP_SIOCOUTQ`.
    fn unsent_bytes(&self) -> Option<usize> {
        Some(self.unsent())
    }

    /// `FIONREAD`: the bytes that arrived and were not read.
    fn readable_bytes(&self) -> Option<usize> {
        Some(self.stream.inner.lock().queued)
    }

    /// `tcp_poll`'s `RCV_SHUTDOWN`: the peer sent its end, this end shut
    /// down reading, or the connection is over (a reset shuts both).
    fn read_hangup(&self) -> bool {
        let inner = self.stream.inner.lock();
        match inner.phase {
            Phase::Open => inner.eof || inner.read_closed,
            Phase::Over => true,
            _ => false,
        }
    }

    fn as_socket(&self) -> LxResult<&dyn Socket> {
        Ok(self)
    }
}

#[cfg(test)]
mod fastopen_tests;
#[cfg(test)]
mod listen_tests;
/// A connection on `lo` holds 1 MiB unread (liburing recvsend_bundle-inc).
#[cfg(test)]
mod loopback_window_tests;
#[cfg(test)]
mod loss_tests;
#[cfg(test)]
mod poll_tests;
/// `TCP_SYNCNT` kept and read back as Linux does.
#[cfg(test)]
mod syncnt_tests;

/// A full connection on `lo` soaked both ways: no byte lost, half closes end.
#[cfg(test)]
mod loopback_soak_tests;
#[cfg(test)]
mod tests;
