//! Stream sockets whose stack is a process. What the kernel and the stack
//! say to each other is in the module above.
//!
//! The connection is the stack's. What is here is what a program can ask
//! without waiting for it: the bytes that arrived and were not read yet,
//! how many the stack still takes, the connections nobody accepted yet,
//! and the error a failed connection left behind.

use super::*;

/// `setsockopt`'s level of the options of every socket, and the one
/// that lets a port be taken again.
const SOL_SOCKET: usize = 1;
const SO_REUSEADDR: usize = 2;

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
    patience: Patience,
    /// The `CONNECT` the stack was sent, while it is `Connecting` through
    /// the stack: what the next stack is told when this one dies first.
    redial: Option<Vec<u8>>,
    /// The stack died while the connection was being made: it waits for
    /// the next, which is told `redial` ([`Stream::redial_now`]), or is
    /// given up when none comes ([`Stream::give_up_redial`]).
    stranded: bool,
}

impl Inner {
    fn new(phase: Phase) -> Inner {
        Inner {
            phase,
            info: None,
            infos: 0,
            chunks: VecDeque::new(),
            read_at: 0,
            spare: None,
            queued: 0,
            backlog: LISTEN_BACKLOG,
            unsaid: 0,
            credit: 0,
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
            patience: Patience::default(),
            redial: None,
            stranded: false,
        }
    }

    /// `n` bytes left the queue. How many to tell the stack it may send,
    /// when it is time to: half a window at once, so a program that reads
    /// a little at a time does not send a message for each.
    fn consumed(&mut self, n: usize) -> Option<u32> {
        self.unsaid += n;
        if self.unsaid >= STREAM_WINDOW / 2 {
            Some(core::mem::take(&mut self.unsaid) as u32)
        } else {
            None
        }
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
        Phase::Open => inner.credit > 0 || inner.write_closed,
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
    inner.error.is_some()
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
        let mut say = None;
        let mut refuse = None;
        {
            let mut inner = stream.inner.lock();
            match (what, inner.phase) {
                (EV_CONNECTED, Phase::Connecting) => {
                    inner.phase = Phase::Open;
                    inner.redial = None;
                    inner.credit = (number as usize).min(CREDIT_MAX);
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
                    if inner.queued + inner.unsaid + bytes.len() > STREAM_WINDOW {
                        // More than the kernel said it takes: a stack that
                        // does not count is not one to queue for.
                        warn!("user stack: bytes past the window of a socket");
                        inner.phase = Phase::Over;
                        inner.credit = 0;
                        inner.error = Some(LxError::ECONNRESET);
                        refuse = Some(close_message(sock));
                        stream.sync(&inner, Event::READABLE | Event::WRITABLE | Event::ERROR);
                    } else if inner.read_closed {
                        // `shutdown(SHUT_RD)`: taken and thrown away, so
                        // the peer is not left waiting for room.
                        say = inner.consumed(bytes.len());
                    } else {
                        inner.queue(bytes);
                        stream.sync(&inner, Event::READABLE);
                    }
                }
                (EV_INFO, _) => {
                    inner.info = Some(bytes.to_vec());
                    inner.infos += 1;
                }
                (EV_EOF, Phase::Open) => {
                    inner.eof = true;
                    stream.sync(&inner, Event::READABLE);
                }
                (EV_CREDIT, Phase::Open) => {
                    inner.credit = (inner.credit + number as usize).min(CREDIT_MAX);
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
        if let Some(bytes) = say {
            self.stream_window(sock, bytes);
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
        let made = listener.is_some_and(|(listening, listener)| {
            let mut inner = listener.inner.lock();
            // One bound to an address takes what is for that address, and
            // one of IPv4 what is for an address of IPv4.
            if inner.phase != Phase::Listening
                || inner.here.is_some_and(|here| IpAddress::Ipv4(here) != to)
                || (matches!(to, IpAddress::Ipv6(_)) && !listener.v6)
                || inner.waiting.len() >= WAITING_MAX
            {
                return false;
            }
            let mut child = Inner::new(Phase::Open);
            child.credit = STREAM_WINDOW;
            child.port = inner.port;
            child.only6 = inner.only6;
            child.local = Some(to);
            child.remote = Some(from);
            child.reuse = inner.reuse;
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
            self.event(sock, EV_CONNECTED, STREAM_WINDOW as u32, &[]);
        } else {
            self.event(sock, EV_FAILED, WHY_REFUSED, &[]);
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

/// What a TCP socket keeps of `SOL_SOCKET`, `IPPROTO_IP` and
/// `IPPROTO_TCP` for `getsockopt`. A connection `accept` gives has the
/// listener's (`sk_clone_lock` copies the whole socket).
#[derive(Debug, Clone, Default)]
struct TcpOpts {
    inet: StoredInetOpts,
    nodelay: bool,
    keepidle: Option<u32>,
    keepintvl: Option<u32>,
    keepcnt: Option<u32>,
    /// `TCP_MAXSEG` and `TCP_NOTSENT_LOWAT` as set.
    maxseg: Option<u32>,
    notsent_lowat: Option<u32>,
    /// `SO_SNDBUF` and `SO_RCVBUF` as set, doubled as Linux keeps them:
    /// `None` for `tcp_wmem[1]` and `tcp_rmem[1]`.
    sndbuf: Option<usize>,
    rcvbuf: Option<usize>,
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
        if let Some(rcv) = self.rcvbuf {
            said.push((1, 8, rcv.min(i32::MAX as usize) as i32));
        }
        if let Some(snd) = self.sndbuf {
            said.push((1, 7, snd.min(i32::MAX as usize) as i32));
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
        if !matches!(
            opt,
            TCP_NODELAY
                | TCP_KEEPIDLE
                | TCP_KEEPINTVL
                | TCP_KEEPCNT
                | TCP_MAXSEG
                | TCP_NOTSENT_LOWAT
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
                self.notsent_lowat = (val > 0).then_some(val as u32);
                Ok(())
            }
            TCP_NODELAY => {
                self.nodelay = val != 0;
                Ok(())
            }
            TCP_KEEPIDLE => within(MAX_TCP_KEEPIDLE).map(|v| self.keepidle = Some(v)),
            TCP_KEEPINTVL => within(MAX_TCP_KEEPINTVL).map(|v| self.keepintvl = Some(v)),
            _ => within(MAX_TCP_KEEPCNT).map(|v| self.keepcnt = Some(v)),
        };
        Some(kept.map(|()| 0))
    }
}

impl ServedTcpSocket {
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
                    let n = inner.copy_out(data, take);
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
    fn unlisten(&self, waiting: VecDeque<(u64, Arc<Stream>)>) {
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
        let (port, waiting, lingers, known) = {
            let mut inner = self.stream.inner.lock();
            // `tcp_close`: one that closes with something left to read
            // resets the connection, and a reset one leaves nothing. One
            // that closes first waits for the peer's last, and then
            // `TIME_WAIT`: its port is kept from now for that long.
            let open = inner.phase == Phase::Open && inner.queued == 0;
            let first = inner.first || !(inner.write_closed || inner.eof);
            (
                inner.port.filter(|_| inner.holds_port),
                core::mem::take(&mut inner.waiting),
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
        let n = {
            let mut inner = self.stream.inner.lock();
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
            let n = data.len().min(inner.credit).min(WRITE_MAX);
            inner.credit -= n;
            self.stream.sync(&inner, Event::empty());
            n
        };
        if n == 0 {
            return Err(LxError::EAGAIN);
        }
        self.link.stream_write(self.sock, &data[..n])?;
        Ok(n)
    }

    fn poll(&self, _events: PollEvents) -> (bool, bool, bool) {
        let inner = self.stream.inner.lock();
        (readable(&inner), writable(&inner), failed(&inner))
    }

    async fn connect(&self, endpoint: Endpoint) -> SysResult {
        let Endpoint::Ip(mut peer) = endpoint else {
            return Err(LxError::EAFNOSUPPORT);
        };
        let six = said_as_six(peer.addr);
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
            IpAddress::Ipv6(addr) => self.link.sixes().has(&addr),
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
                    if here {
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
                // `__inet_stream_connect`: a second connect on a socket
                // that does not wait is told the first is under way; one
                // that waits, waits for it.
                Phase::Connecting if inner.flags.contains(OpenFlags::NON_BLOCK) => {
                    return Err(LxError::EALREADY)
                }
                Phase::Connecting => None,
                Phase::Open | Phase::Listening | Phase::Over => return Err(LxError::EISCONN),
            }
        };
        if let Some((local, Some(from), _)) = started.filter(|_| here) {
            // Made or refused by the time this returns: there is nothing
            // to be in progress, and the wait below does not wait.
            let from = IpEndpoint::new(from, local);
            self.link.join(self.sock, peer.addr, peer.port, from, six);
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
            // Kept for the next stack, should this one die before it
            // answers.
            self.stream.inner.lock().redial = Some(connect.clone());
            let opts = self.opts.lock().for_stack();
            // No stack, no way out of the machine: `ENETDOWN`, here and
            // not once more on what the socket does next.
            if let Err(e) = self.link.admit(connect) {
                let mut inner = self.stream.inner.lock();
                inner.phase = Phase::Fresh;
                inner.remote = None;
                inner.error = None;
                inner.redial = None;
                self.stream.sync(&inner, Event::empty());
                return Err(e);
            }
            self.tell_opts(opts);
            if self
                .stream
                .inner
                .lock()
                .flags
                .contains(OpenFlags::NON_BLOCK)
            {
                return Err(LxError::EINPROGRESS);
            }
        }
        let mut until = Until::default();
        loop {
            let until = {
                let mut inner = self.stream.inner.lock();
                match inner.phase {
                    Phase::Open => return Ok(0),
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
                Err(LxError::EAGAIN) if started.is_some() => return Err(LxError::EINPROGRESS),
                Err(LxError::EAGAIN) => return Err(LxError::EALREADY),
                other => other?,
            };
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
        local.addr = either(self.v6, local.addr, LxError::EADDRNOTAVAIL)?;
        match local.addr {
            IpAddress::Unspecified => {}
            IpAddress::Ipv4(addr) if addr.is_unspecified() => {}
            // This machine's alone: see `listen`.
            IpAddress::Ipv4(addr) if addr.is_loopback() => {}
            // An address of a card's, its first or another: heard at like
            // every address, and what the socket connects from.
            IpAddress::Ipv4(addr) if self.link.is_here(addr) => {}
            IpAddress::Ipv6(addr) if self.link.sixes().has(&addr) => {}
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
                let waiting = core::mem::take(&mut inner.waiting);
                self.stream.sync(&inner, Event::empty());
                waiting
            };
            self.stop_listening(Some(port));
            self.unlisten(waiting);
            return Err(LxError::ENOBUFS);
        }
        let opts = self.opts.lock().for_stack();
        self.tell_opts(opts);
        Ok(0)
    }

    fn is_listening(&self) -> bool {
        self.stream.inner.lock().phase == Phase::Listening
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
                    let waiting = core::mem::take(&mut inner.waiting);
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
                    drop(inner);
                    // `sk_clone_lock`: the connection has the listener's
                    // timeouts.
                    let from = {
                        let mut child = stream.inner.lock();
                        child.patience = patience;
                        child.remote
                    };
                    let socket = Arc::new(ServedTcpSocket {
                        base: KObjectBase::new(),
                        link: self.link.clone(),
                        sock,
                        v6: self.v6,
                        stream,
                        opts: Mutex::new(self.opts.lock().clone()),
                    });
                    let from = shown(takes, from.unwrap_or(IpEndpoint::UNSPECIFIED));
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
        Some(Endpoint::Ip(shown(self.stream.takes(&inner), local)))
    }

    fn remote_endpoint(&self) -> Option<Endpoint> {
        let inner = self.stream.inner.lock();
        inner
            .remote
            .filter(|_| inner.phase == Phase::Open)
            .map(|remote| Endpoint::Ip(shown(self.stream.takes(&inner), remote)))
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
        Some(6) // IPPROTO_TCP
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
        // `SO_REUSEADDR`: what the socket takes its port with.
        if level == SOL_SOCKET && opt == SO_REUSEADDR {
            self.stream.inner.lock().reuse = icmp6::flag(data)?;
            return Ok(0);
        }
        if let Some(kept) = self.stream.inner.lock().patience.set(level, opt, data) {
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
        drop(opts);
        let answer = kept.unwrap_or_else(|| setsockopt_unstored(self, level, opt, data));
        // What the stack follows, for a socket the stack has.
        let has = matches!(
            self.stream.inner.lock().phase,
            Phase::Connecting | Phase::Open | Phase::Listening
        );
        let followed = matches!((level, opt), (6, 1) | (1, 7) | (1, 8) | (1, 32) | (1, 33));
        if answer.is_ok() && has && followed {
            // Turned off is said too: it is no default then.
            let off = (level, opt) == (6, 1) && !said.contains(&(6, 1, 1));
            self.tell_opts(if off { vec![(6, 1, 0)] } else { said });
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
            TCP_INFO => info.clone().unwrap_or_else(|| {
                // Of a socket with no connection: its state alone
                // (`TCP_LISTEN` 10, `TCP_CLOSE` 7).
                let mut none = vec![0u8; 248];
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
            TCP_NOTSENT_LOWAT => {
                let sysctl = super::sysctl::int("ipv4", "tcp_notsent_lowat").unwrap_or(0) as u32;
                let v = opts
                    .notsent_lowat
                    .unwrap_or(if sysctl == u32::MAX { 0 } else { sysctl });
                v.to_ne_bytes().to_vec()
            }
            // reno and cubic have nothing to say.
            TCP_CC_INFO => Vec::new(),
            _ => return None,
        }))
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
        Socket::write(self, buf, None)
    }

    fn poll(&self, _events: PollEvents) -> LxResult<PollStatus> {
        let inner = self.stream.inner.lock();
        Ok(PollStatus {
            read: readable(&inner),
            write: writable(&inner),
            error: failed(&inner),
            // `tcp_poll`: both directions are over.
            hangup: inner.phase == Phase::Over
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
        crate::net::handle_net_ioctl(request, arg1, arg2, arg3, false)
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
mod listen_tests;
#[cfg(test)]
mod loss_tests;
#[cfg(test)]
mod poll_tests;

#[cfg(test)]
mod tests {
    //! The stream socket against a stack that is the test, as the datagram
    //! socket's tests are.

    extern crate std;

    use super::super::tests::{any, at, at6, ip, stack, stack_of, Stack, HOST, STACK_ADDR};
    use super::*;
    use crate::net::NET_TEST_LOCK as LOCK;

    /// A stream socket that does not wait.
    fn stream(stack: &Stack) -> ServedTcpSocket {
        let s = ServedTcpSocket::new(stack.link.clone(), false).unwrap();
        FileLike::set_flags(&s, OpenFlags::NON_BLOCK).unwrap();
        s
    }

    /// The stack says `records`, in one message.
    fn events(stack: &Stack, records: &[EventRecord<'_>]) {
        let mut m = events_message();
        for &(sock, what, number, bytes) in records {
            push_event(&mut m, sock, what, number, bytes);
        }
        stack.say(m);
    }

    fn connect(s: &ServedTcpSocket, to: IpEndpoint) -> SysResult {
        async_std::task::block_on(Socket::connect(s, Endpoint::Ip(to)))
    }

    fn read(s: &ServedTcpSocket, buf: &mut [u8]) -> SysResult {
        async_std::task::block_on(Socket::read(s, buf)).0
    }

    fn peek(s: &ServedTcpSocket, buf: &mut [u8]) -> SysResult {
        async_std::task::block_on(Socket::peek(s, buf)).0
    }

    fn accept(s: &ServedTcpSocket) -> LxResult<(Arc<dyn FileLike>, IpEndpoint)> {
        async_std::task::block_on(Socket::accept(s)).map(|(socket, from)| (socket, ip(from)))
    }

    fn status(s: &ServedTcpSocket) -> PollStatus {
        FileLike::poll(s, PollEvents::IN | PollEvents::OUT).unwrap()
    }

    /// A socket connected to `HOST:80`, with `credit` bytes of credit, and
    /// the stack's messages read up to there. Its number.
    fn connected(stack: &Stack, credit: u32) -> (ServedTcpSocket, u64) {
        let s = stream(stack);
        assert_eq!(connect(&s, at(HOST, 80)), Err(LxError::EINPROGRESS));
        let (op, sock) = parse_header(&stack.told().unwrap()).unwrap();
        assert_eq!(op, OP_CONNECT);
        events(stack, &[(sock, EV_CONNECTED, credit, &[])]);
        (s, sock)
    }

    #[test]
    fn the_stream_messages_are_these_bytes() {
        // The same bytes `tools/eclipse-netstack/src/socks.rs` reads and
        // writes: a field moved on one side fails on the other.
        assert_eq!(
            connect_message(7, [10, 0, 9, 1], 80, 49152, 0x0004_0000),
            [
                0, 0, 0, 0, 5, 0, 0, 0, 7, 0, 0, 0, 0, 0, 0, 0, // header
                10, 0, 9, 1, 80, 0, 0, 0xc0, 0, 0, 4, 0,
            ]
        );
        assert_eq!(
            listen_message(7, 8080, 8, 0x0004_0000),
            [0, 0, 0, 0, 6, 0, 0, 0, 7, 0, 0, 0, 0, 0, 0, 0, 0x90, 0x1f, 8, 0, 0, 0, 4, 0]
        );
        assert_eq!(
            write_message(7, b"hola"),
            [0, 0, 0, 0, 7, 0, 0, 0, 7, 0, 0, 0, 0, 0, 0, 0, b'h', b'o', b'l', b'a']
        );
        assert_eq!(
            shutdown_message(7),
            [0, 0, 0, 0, 8, 0, 0, 0, 7, 0, 0, 0, 0, 0, 0, 0]
        );
        assert_eq!(
            window_message(7, 0x0002_0000),
            [0, 0, 0, 0, 9, 0, 0, 0, 7, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 0]
        );

        let mut m = events_message();
        assert_eq!(parse_header(&m), Some((OP_EVENTS, 0)));
        push_event(&mut m, 7, EV_BYTES, 0, b"hola");
        let new = ACCEPTED_BIT | 1;
        push_event(
            &mut m,
            9,
            EV_ACCEPTED,
            0x0004_0000,
            &accepted_bytes(new, [10, 0, 9, 1], 40000),
        );
        assert_eq!(
            m[HEADER_LEN..],
            [
                7, 0, 0, 0, 0, 0, 0, 0, 4, 0, 4, 0, 0, 0, 0, 0, b'h', b'o', b'l',
                b'a', // BYTES
                9, 0, 0, 0, 0, 0, 0, 0, 3, 0, 16, 0, 0, 0, 4, 0, // ACCEPTED
                1, 0, 0, 0, 0, 0, 0, 0x80, 10, 0, 9, 1, 0x40, 0x9c, 0, 0,
            ]
        );
        let (first, rest) = parse_event(&m[HEADER_LEN..]).unwrap();
        assert_eq!(first, (7, EV_BYTES, 0, &b"hola"[..]));
        let ((sock, what, number, bytes), rest) = parse_event(rest).unwrap();
        assert_eq!((sock, what, number), (9, EV_ACCEPTED, 0x0004_0000));
        assert_eq!(
            parse_accepted(what, bytes),
            Some((new, at([10, 0, 9, 1], 40000), None))
        );
        assert!(rest.is_empty());
        // A record cut short, in its head or in its bytes, is none.
        assert_eq!(parse_event(&m[HEADER_LEN..HEADER_LEN + 15]), None);
        assert_eq!(parse_event(&m[HEADER_LEN..HEADER_LEN + 18]), None);
        // The longest WRITE is a whole channel message.
        assert_eq!(write_message(1, &[0; WRITE_MAX]).len(), 65536);
    }

    #[test]
    fn a_connect_is_told_and_is_done_when_the_stack_says_so() {
        let _lock = LOCK.lock();
        let stack = stack();
        let s = stream(&stack);
        assert!(
            status(&s).write,
            "a write on a new socket does not wait: it fails"
        );
        assert_eq!(Socket::write(&s, b"x", None), Err(LxError::EPIPE));
        let mut buf = [0u8; 8];
        assert_eq!(read(&s, &mut buf), Err(LxError::ENOTCONN));
        assert!(Socket::remote_endpoint(&s).is_none());

        assert_eq!(connect(&s, at(HOST, 0)), Err(LxError::ECONNREFUSED));
        assert_eq!(stack.told(), None);
        assert_eq!(connect(&s, at(HOST, 80)), Err(LxError::EINPROGRESS));
        let told = stack.told().unwrap();
        let (op, sock) = parse_header(&told).unwrap();
        assert_eq!(op, OP_CONNECT);
        assert_eq!(sock & ACCEPTED_BIT, 0);
        let port = ip(Socket::endpoint(&s).unwrap()).port;
        assert!(EPHEMERAL.contains(&port));
        assert_eq!(
            told,
            connect_message(sock, HOST, 80, port, STREAM_WINDOW as u32)
        );

        // Under way: neither readable nor writable, and a second connect
        // is told so.
        let now = status(&s);
        assert!(!now.read && !now.write && !now.error);
        assert_eq!(connect(&s, at(HOST, 80)), Err(LxError::EALREADY));
        assert_eq!(Socket::write(&s, b"x", None), Err(LxError::EAGAIN));
        assert_eq!(read(&s, &mut buf), Err(LxError::EAGAIN));
        assert_eq!(stack.told(), None);

        events(&stack, &[(sock, EV_CONNECTED, 1000, &[])]);
        let now = status(&s);
        assert!(!now.read && now.write && !now.error && !now.hangup);
        assert_eq!(Socket::take_so_error(&s), 0);
        assert_eq!(connect(&s, at(HOST, 80)), Err(LxError::EISCONN));
        assert_eq!(ip(Socket::endpoint(&s).unwrap()), at(STACK_ADDR, port));
        assert_eq!(ip(Socket::remote_endpoint(&s).unwrap()), at(HOST, 80));
        assert_eq!(Socket::socket_type(&s), Some(SocketType::SOCK_STREAM));
        assert!(Socket::is_tcp(&s));

        // Closed: the stack is told, and the port is free again.
        drop(s);
        assert_eq!(stack.told(), Some(close_message(sock)));
        let other = stream(&stack);
        assert_eq!(Socket::bind(&other, any(port)), Ok(0));
    }

    #[test]
    fn an_ipv6_stream_socket_says_it_is_not_ipv6_only() {
        let _lock = LOCK.lock();
        let stack = stack();
        let six = ServedTcpSocket::new(stack.link.clone(), true).unwrap();
        let zero = Some(0i32.to_ne_bytes().to_vec());
        assert_eq!(Socket::getsockopt_own(&six, 41, 26), zero);
        // The hops are not kept: nobody is told how many.
        assert_eq!(Socket::getsockopt_own(&six, 41, 16), None);
        assert_eq!(Socket::getsockopt_own(&six, 58, 1), None);
        assert_eq!(Socket::getsockopt_own(&stream(&stack), 41, 26), None);
    }

    #[test]
    fn a_connect_that_fails_leaves_its_error_once_and_a_socket_to_try_again() {
        let _lock = LOCK.lock();
        let stack = stack();
        // The last four: what an ICMP message said, by its type and code.
        // The host, the network, nobody at the port, out of hops; and a
        // code that means nothing is still no way to the host.
        let none: &[u8] = &[];
        for (why, said, error) in [
            (WHY_REFUSED, none, LxError::ECONNREFUSED),
            (WHY_TIMED_OUT, none, LxError::ETIMEDOUT),
            (WHY_UNREACHABLE, none, LxError::ENETUNREACH),
            (WHY_NO_ROOM, none, LxError::ENOBUFS),
            (WHY_UNREACHABLE, &[3, 1], LxError::EHOSTUNREACH),
            (WHY_UNREACHABLE, &[3, 0], LxError::ENETUNREACH),
            (WHY_UNREACHABLE, &[3, 3], LxError::ECONNREFUSED),
            (WHY_UNREACHABLE, &[11, 0], LxError::EHOSTUNREACH),
            (WHY_UNREACHABLE, &[12, 0], LxError::EPROTO),
            (WHY_UNREACHABLE, &[3, 99], LxError::EHOSTUNREACH),
            (WHY_UNREACHABLE, &[8, 0], LxError::ENETUNREACH),
            (WHY_UNREACHABLE, &[3], LxError::ENETUNREACH),
            // And what ICMPv6 said, whose numbers are others: no way,
            // nobody answering at the address, nobody at the port,
            // forbidden, out of hops, a header nobody understood.
            (WHY_UNREACHABLE6, &[1, 0], LxError::ENETUNREACH),
            (WHY_UNREACHABLE6, &[1, 3], LxError::EHOSTUNREACH),
            (WHY_UNREACHABLE6, &[1, 4], LxError::ECONNREFUSED),
            (WHY_UNREACHABLE6, &[1, 1], LxError::EACCES),
            (WHY_UNREACHABLE6, &[3, 0], LxError::EHOSTUNREACH),
            (WHY_UNREACHABLE6, &[4, 0], LxError::EPROTO),
            (WHY_UNREACHABLE6, &[128, 0], LxError::ENETUNREACH),
            (WHY_UNREACHABLE6, none, LxError::ENETUNREACH),
        ] {
            let s = stream(&stack);
            assert_eq!(connect(&s, at(HOST, 80)), Err(LxError::EINPROGRESS));
            let (_, sock) = parse_header(&stack.told().unwrap()).unwrap();
            events(&stack, &[(sock, EV_FAILED, why, said)]);
            // What a program that waited in `poll` for the connect sees.
            let now = status(&s);
            assert!(now.read && now.write && now.error);
            assert_eq!(Socket::take_so_error(&s), error as isize as i32);
            assert_eq!(Socket::take_so_error(&s), 0);
            assert!(!status(&s).error);
            assert!(Socket::remote_endpoint(&s).is_none());
            // The stack let go of it: a close says nothing, and the same
            // socket connects again, from the same port.
            assert_eq!(connect(&s, at(HOST, 81)), Err(LxError::EINPROGRESS));
            let port = ip(Socket::endpoint(&s).unwrap()).port;
            assert_eq!(
                stack.told(),
                Some(connect_message(sock, HOST, 81, port, STREAM_WINDOW as u32))
            );
            events(&stack, &[(sock, EV_FAILED, why, &[])]);
            drop(s);
            assert_eq!(stack.told(), None);
        }
    }

    #[test]
    fn a_write_carries_what_the_stack_takes_and_no_more() {
        let _lock = LOCK.lock();
        let stack = stack();
        let (s, sock) = connected(&stack, 10);
        assert_eq!(Socket::write(&s, b"", None), Ok(0));
        assert_eq!(stack.told(), None);
        assert_eq!(Socket::write(&s, b"0123456789abcdef", None), Ok(10));
        assert_eq!(stack.told(), Some(write_message(sock, b"0123456789")));
        // Full: not writable, and the write says to wait.
        assert!(!status(&s).write);
        assert_eq!(Socket::write(&s, b"abcdef", None), Err(LxError::EAGAIN));
        assert_eq!(stack.told(), None);

        events(&stack, &[(sock, EV_CREDIT, 4, &[])]);
        assert!(status(&s).write);
        assert_eq!(Socket::write(&s, b"abcdef", None), Ok(4));
        assert_eq!(stack.told(), Some(write_message(sock, b"abcd")));

        // However much the stack takes, a WRITE is one channel message.
        events(&stack, &[(sock, EV_CREDIT, 200_000, &[])]);
        let big = vec![7u8; 100_000];
        assert_eq!(Socket::write(&s, &big, None), Ok(WRITE_MAX));
        assert_eq!(stack.told().unwrap().len(), 65536);
        assert_eq!(
            Socket::write(&s, &big[WRITE_MAX..], None),
            Ok(100_000 - WRITE_MAX)
        );
    }

    #[test]
    fn what_arrives_is_read_in_order_across_the_pieces_it_came_in() {
        let _lock = LOCK.lock();
        let stack = stack();
        let (s, sock) = connected(&stack, 100);
        let mut buf = [0u8; 6];
        assert_eq!(read(&s, &mut buf), Err(LxError::EAGAIN));
        assert!(!status(&s).read);

        events(
            &stack,
            &[
                (sock, EV_BYTES, 0, b"hola"),
                (sock, EV_BYTES, 0, b", mundo"),
            ],
        );
        assert!(status(&s).read);
        assert_eq!(FileLike::readable_bytes(&s), Some(11));
        assert_eq!(peek(&s, &mut buf), Ok(6));
        assert_eq!(&buf, b"hola, ");
        assert_eq!(FileLike::readable_bytes(&s), Some(11));
        assert_eq!(read(&s, &mut buf[..2]), Ok(2));
        assert_eq!(&buf[..2], b"ho");
        assert_eq!(read(&s, &mut buf), Ok(6));
        assert_eq!(&buf, b"la, mu");
        assert_eq!(read(&s, &mut buf), Ok(3));
        assert_eq!(&buf[..3], b"ndo");
        assert_eq!(read(&s, &mut buf), Err(LxError::EAGAIN));
        assert!(!status(&s).read);

        // The end: readable for ever, and every read is 0. It is
        // `EPOLLRDHUP` too, from the moment it is said, bytes or not.
        assert!(!FileLike::read_hangup(&s));
        events(
            &stack,
            &[(sock, EV_BYTES, 0, b"fin"), (sock, EV_EOF, 0, &[])],
        );
        assert!(FileLike::read_hangup(&s));
        assert_eq!(read(&s, &mut buf), Ok(3));
        assert!(status(&s).read);
        assert_eq!(read(&s, &mut buf), Ok(0));
        assert_eq!(read(&s, &mut buf), Ok(0));
        // Half closed: the other half still writes.
        assert!(!status(&s).hangup);
        assert_eq!(Socket::write(&s, b"x", None), Ok(1));
        // Reading told the stack nothing: far from half a window.
        assert_eq!(stack.told(), Some(write_message(sock, b"x")));
        assert_eq!(stack.told(), None);
    }

    #[test]
    fn the_stack_is_told_of_room_half_a_window_at_a_time() {
        let _lock = LOCK.lock();
        let stack = stack();
        let (s, sock) = connected(&stack, 100);
        let piece = vec![1u8; 32 * 1024];
        let pieces = STREAM_WINDOW / piece.len();
        for _ in 0..pieces {
            events(&stack, &[(sock, EV_BYTES, 0, &piece)]);
        }
        assert_eq!(FileLike::readable_bytes(&s), Some(STREAM_WINDOW));
        let mut buf = vec![0u8; piece.len()];
        let mut said = 0usize;
        for done in 1..=pieces {
            assert_eq!(read(&s, &mut buf), Ok(piece.len()));
            match stack.told() {
                Some(m) => {
                    assert_eq!(done * piece.len() - said, STREAM_WINDOW / 2);
                    assert_eq!(m, window_message(sock, (STREAM_WINDOW / 2) as u32));
                    said = done * piece.len();
                }
                None => assert!(done * piece.len() - said < STREAM_WINDOW / 2),
            }
        }
        assert_eq!(said, STREAM_WINDOW);

        // A stack that sends past what it was told there is room for is
        // not counting, and its connection is over.
        for _ in 0..pieces {
            events(&stack, &[(sock, EV_BYTES, 0, &piece)]);
        }
        assert_eq!(stack.told(), None);
        events(&stack, &[(sock, EV_BYTES, 0, b"x")]);
        assert_eq!(stack.told(), Some(close_message(sock)));
        let now = status(&s);
        assert!(now.error && now.hangup);
        // What was queued in time is still read, then the error, then the
        // end.
        for _ in 0..pieces {
            assert_eq!(read(&s, &mut buf), Ok(piece.len()));
        }
        assert_eq!(read(&s, &mut buf), Err(LxError::ECONNRESET));
        assert_eq!(read(&s, &mut buf), Ok(0));
        while stack.told().is_some() {}
        drop(s);
        assert_eq!(stack.told(), None, "the stack was told already");
    }

    #[test]
    fn a_reset_is_an_error_once_and_a_broken_pipe_after() {
        let _lock = LOCK.lock();
        let stack = stack();
        let (s, sock) = connected(&stack, 100);
        events(
            &stack,
            &[
                (sock, EV_BYTES, 0, b"antes"),
                (sock, EV_FAILED, WHY_RESET, &[]),
            ],
        );
        let now = status(&s);
        assert!(now.read && now.write && now.error && now.hangup);
        let mut buf = [0u8; 16];
        assert_eq!(read(&s, &mut buf), Ok(5));
        assert_eq!(read(&s, &mut buf), Err(LxError::ECONNRESET));
        assert_eq!(read(&s, &mut buf), Ok(0));
        assert_eq!(Socket::write(&s, b"x", None), Err(LxError::EPIPE));
        assert_eq!(Socket::take_so_error(&s), 0);
        assert!(status(&s).hangup && !status(&s).error);
        assert!(Socket::remote_endpoint(&s).is_none());
        // Late news for it changes nothing.
        events(
            &stack,
            &[(sock, EV_CREDIT, 50, &[]), (sock, EV_BYTES, 0, b"x")],
        );
        assert_eq!(read(&s, &mut buf), Ok(0));

        // The error a write finds first is the connection's.
        let (s, sock) = connected(&stack, 100);
        events(&stack, &[(sock, EV_FAILED, WHY_RESET, &[])]);
        assert_eq!(Socket::write(&s, b"x", None), Err(LxError::ECONNRESET));
        assert_eq!(Socket::write(&s, b"x", None), Err(LxError::EPIPE));
        assert_eq!(stack.told(), None);
    }

    #[test]
    fn the_stream_sockets_are_listed_as_what_they_are() {
        let _lock = LOCK.lock();
        let stack = stack();
        let row = |local, remote, state, unread| Listed {
            local,
            remote,
            state,
            unread,
            v6: false,
        };
        // A socket that is neither connected nor listening is in no
        // table, with a port or without.
        let fresh = stream(&stack);
        let bound = stream(&stack);
        assert_eq!(Socket::bind(&bound, any(8082)), Ok(0));
        assert_eq!(stack.link.listed_streams(), []);

        // One that listens has every address; one that connects has the
        // stack's, and has sent its SYN.
        let l = stream(&stack);
        assert_eq!(Socket::bind(&l, any(8080)), Ok(0));
        assert_eq!(Socket::listen(&l), Ok(0));
        let (_, listener) = parse_header(&stack.told().unwrap()).unwrap();
        let listening = row(at([0, 0, 0, 0], 8080), None, TCP_LISTEN, 0);
        assert_eq!(stack.link.listed_streams(), [listening]);
        let c = stream(&stack);
        assert_eq!(connect(&c, at(HOST, 80)), Err(LxError::EINPROGRESS));
        let (_, sock) = parse_header(&stack.told().unwrap()).unwrap();
        let port = ip(Socket::endpoint(&c).unwrap()).port;
        let ours = at(STACK_ADDR, port);
        assert_eq!(
            stack.link.listed_streams(),
            [listening, row(ours, Some(at(HOST, 80)), TCP_SYN_SENT, 0)]
        );
        // Connected, with what arrived and nobody read.
        events(
            &stack,
            &[
                (sock, EV_CONNECTED, 500, &[]),
                (sock, EV_BYTES, 0, b"hello"),
            ],
        );
        let open = |state, unread| row(ours, Some(at(HOST, 80)), state, unread);
        assert_eq!(
            stack.link.listed_streams(),
            [listening, open(TCP_ESTABLISHED, 5)]
        );
        let mut buf = [0u8; 3];
        assert_eq!(read(&c, &mut buf), Ok(3));
        assert_eq!(
            stack.link.listed_streams(),
            [listening, open(TCP_ESTABLISHED, 2)]
        );
        // The peer finishes: it waits for the program to close. The
        // program finishes too: for the last acknowledgement.
        events(&stack, &[(sock, EV_EOF, 0, &[])]);
        assert_eq!(
            stack.link.listed_streams(),
            [listening, open(TCP_CLOSE_WAIT, 2)]
        );
        assert_eq!(Socket::shutdown(&c, 1), Ok(0));
        assert_eq!(
            stack.link.listed_streams(),
            [listening, open(TCP_LAST_ACK, 2)]
        );
        // Closed, it is in no table.
        drop(c);
        assert_eq!(stack.link.listed_streams(), [listening]);

        // A connection that arrived is listed before anybody accepts it,
        // at the listener's port, after the kernel's own in the order of
        // the numbers. The program finishes first: it waits for the peer.
        while stack.told().is_some() {}
        let one = ACCEPTED_BIT | 1;
        events(
            &stack,
            &[(
                listener,
                EV_ACCEPTED,
                500,
                &accepted_bytes(one, HOST, 40001),
            )],
        );
        let arrived = |state| row(at(STACK_ADDR, 8080), Some(at(HOST, 40001)), state, 0);
        assert_eq!(
            stack.link.listed_streams(),
            [listening, arrived(TCP_ESTABLISHED)]
        );
        let (first, _) = accept(&l).unwrap();
        let first = first.downcast_arc::<ServedTcpSocket>().ok().unwrap();
        assert_eq!(Socket::shutdown(&*first, 1), Ok(0));
        assert_eq!(
            stack.link.listed_streams(),
            [listening, arrived(TCP_FIN_WAIT2)]
        );

        // The stack dies: its connections are over and in no table, and
        // the listener listens on.
        let Stack { link, end } = stack;
        drop(end);
        link.pump();
        assert_eq!(link.listed_streams(), [listening]);
        drop((fresh, bound, first));
        drop(l);
        assert_eq!(link.listed_streams(), []);
    }

    #[test]
    fn both_ends_of_a_connection_within_this_machine_are_listed() {
        let _lock = LOCK.lock();
        let stack = stack();
        let here = [127, 0, 0, 1];
        let l = stream(&stack);
        assert_eq!(Socket::bind(&l, Endpoint::Ip(at(here, 8090))), Ok(0));
        assert_eq!(Socket::listen(&l), Ok(0));
        let c = stream(&stack);
        assert_eq!(connect(&c, at(here, 8090)), Ok(0));
        let port = ip(Socket::endpoint(&c).unwrap()).port;
        let mut listed = stack.link.listed_streams();
        listed.sort_by_key(|row| (row.state, row.local.port));
        assert_eq!(
            listed,
            [
                Listed {
                    local: at(here, 8090),
                    remote: Some(at(here, port)),
                    state: TCP_ESTABLISHED,
                    unread: 0,
                    v6: false,
                },
                Listed {
                    local: at(here, port),
                    remote: Some(at(here, 8090)),
                    state: TCP_ESTABLISHED,
                    unread: 0,
                    v6: false,
                },
                Listed {
                    local: at(here, 8090),
                    remote: None,
                    state: TCP_LISTEN,
                    unread: 0,
                    v6: false,
                },
            ]
        );
    }

    #[test]
    fn a_listener_asks_the_stack_for_the_backlog_listen_was_told() {
        // nginx listens with 511: the stack is asked for that many ready,
        // and holds it to its own most. A fixed 8 left half of a burst of
        // 16 connections unanswered for a second or more.
        let _lock = LOCK.lock();
        let stack = stack();
        let l = stream(&stack);
        assert_eq!(Socket::bind(&l, any(8090)), Ok(0));
        assert_eq!(Socket::listen_backlog(&l, 511), Ok(0));
        let told = stack.told().unwrap();
        let (_, sock) = parse_header(&told).unwrap();
        assert_eq!(told, listen_message(sock, 8090, 511, STREAM_WINDOW as u32));
        // `listen(fd, 0)` still takes one, as Linux does.
        let z = stream(&stack);
        assert_eq!(Socket::bind(&z, any(8091)), Ok(0));
        assert_eq!(Socket::listen_backlog(&z, 0), Ok(0));
        let told = stack.told().unwrap();
        let (_, sock) = parse_header(&told).unwrap();
        assert_eq!(told, listen_message(sock, 8091, 1, STREAM_WINDOW as u32));
    }

    #[test]
    fn a_listener_hands_out_the_connections_the_stack_numbers() {
        let _lock = LOCK.lock();
        let stack = stack();
        let l = stream(&stack);
        assert_eq!(Socket::bind(&l, any(8080)), Ok(0));
        assert_eq!(Socket::bind(&l, any(8081)), Err(LxError::EINVAL));
        let other = stream(&stack);
        assert_eq!(Socket::bind(&other, any(8080)), Err(LxError::EADDRINUSE));
        assert_eq!(accept(&l).err(), Some(LxError::EINVAL));
        assert_eq!(Socket::listen(&l), Ok(0));
        assert!(Socket::is_listening(&l));
        let told = stack.told().unwrap();
        let (op, sock) = parse_header(&told).unwrap();
        assert_eq!(op, OP_LISTEN);
        assert_eq!(
            told,
            listen_message(sock, 8080, LISTEN_BACKLOG, STREAM_WINDOW as u32)
        );
        assert_eq!(Socket::listen(&l), Ok(0));
        assert_eq!(stack.told(), None, "it was listening");
        assert_eq!(connect(&l, at(HOST, 80)), Err(LxError::EISCONN));
        assert_eq!(accept(&l).err(), Some(LxError::EAGAIN));
        assert!(!status(&l).read);

        // Two connections, the first with bytes behind it in the same
        // message.
        let (one, two) = (ACCEPTED_BIT | 1, ACCEPTED_BIT | 2);
        events(
            &stack,
            &[
                (sock, EV_ACCEPTED, 500, &accepted_bytes(one, HOST, 40001)),
                (one, EV_BYTES, 0, b"GET /"),
                (sock, EV_ACCEPTED, 500, &accepted_bytes(two, HOST, 40002)),
            ],
        );
        assert!(status(&l).read);
        let (first, from) = accept(&l).unwrap();
        assert_eq!(from, at(HOST, 40001));
        let first = first.downcast_arc::<ServedTcpSocket>().ok().unwrap();
        assert!(!FileLike::flags(&*first).contains(OpenFlags::NON_BLOCK));
        FileLike::set_flags(&*first, OpenFlags::NON_BLOCK).unwrap();
        assert_eq!(ip(Socket::endpoint(&*first).unwrap()), at(STACK_ADDR, 8080));
        assert_eq!(
            ip(Socket::remote_endpoint(&*first).unwrap()),
            at(HOST, 40001)
        );
        let mut buf = [0u8; 16];
        assert_eq!(read(&first, &mut buf), Ok(5));
        assert_eq!(Socket::write(&*first, b"200", None), Ok(3));
        assert_eq!(stack.told(), Some(write_message(one, b"200")));

        // A number the stack may not give, or gave already, is no
        // connection.
        events(
            &stack,
            &[
                (sock, EV_ACCEPTED, 500, &accepted_bytes(77, HOST, 40003)),
                (sock, EV_ACCEPTED, 500, &accepted_bytes(one, HOST, 40004)),
            ],
        );

        // A listener nobody accepts from holds so many, and the rest are
        // closed as they come.
        {
            let idle = stream(&stack);
            assert_eq!(Socket::bind(&idle, any(8081)), Ok(0));
            assert_eq!(Socket::listen(&idle), Ok(0));
            while stack.told().is_some() {}
            let number = |i: usize| ACCEPTED_BIT | (1000 + i as u64);
            for i in 0..WAITING_MAX + 2 {
                let bytes = accepted_bytes(number(i), HOST, 41000 + i as u16);
                events(&stack, &[(idle.sock, EV_ACCEPTED, 500, &bytes)]);
            }
            assert_eq!(stack.told(), Some(close_message(number(WAITING_MAX))));
            assert_eq!(stack.told(), Some(close_message(number(WAITING_MAX + 1))));
            assert_eq!(stack.told(), None);
            drop(idle);
            while stack.told().is_some() {}
        }

        // The connection goes on after the listener, and has its port
        // for as long: the one nobody accepted is closed.
        drop(l);
        assert_eq!(stack.told(), Some(close_message(two)));
        assert_eq!(stack.told(), Some(close_message(sock)));
        assert_eq!(stack.told(), None);
        assert_eq!(Socket::bind(&other, any(8080)), Err(LxError::EADDRINUSE));
        events(&stack, &[(one, EV_BYTES, 0, b"mas")]);
        assert_eq!(read(&first, &mut buf), Ok(3));
        drop(first);
        assert_eq!(stack.told(), Some(close_message(one)));
        // And, having closed first, for a while after.
        assert_eq!(Socket::bind(&other, any(8080)), Err(LxError::EADDRINUSE));
        a_minute_passes(&stack, 8080);
        assert_eq!(Socket::bind(&other, any(8080)), Ok(0));

        // A connection that arrives for a listener that is gone is closed
        // at once.
        let three = ACCEPTED_BIT | 3;
        events(
            &stack,
            &[(sock, EV_ACCEPTED, 500, &accepted_bytes(three, HOST, 40005))],
        );
        assert_eq!(stack.told(), Some(close_message(three)));
    }

    #[test]
    fn a_port_is_taken_again_as_so_reuseaddr_says() {
        let _lock = LOCK.lock();
        let stack = stack();
        let reuse = |s: &ServedTcpSocket| {
            assert_eq!(
                s.setsockopt(SOL_SOCKET, SO_REUSEADDR, &1i32.to_ne_bytes()),
                Ok(0)
            );
        };
        // What was said is what is answered.
        let plain = stream(&stack);
        assert!(!Socket::so_reuseaddr(&plain));
        let first = stream(&stack);
        reuse(&first);
        assert!(Socket::so_reuseaddr(&first));

        // Two that both said so have the port, at the same address or one
        // of them at every address; one that did not say so does not.
        assert_eq!(Socket::bind(&first, any(8080)), Ok(0));
        assert_eq!(Socket::bind(&plain, any(8080)), Err(LxError::EADDRINUSE));
        let second = stream(&stack);
        reuse(&second);
        assert_eq!(
            Socket::bind(&second, Endpoint::Ip(at(STACK_ADDR, 8080))),
            Ok(0)
        );
        // One of them listens, and only one.
        assert_eq!(Socket::listen(&first), Ok(0));
        assert_eq!(Socket::listen(&second), Err(LxError::EADDRINUSE));
        assert!(!Socket::is_listening(&second));
        // And nobody else has the port while it does, whatever they say.
        let third = stream(&stack);
        reuse(&third);
        assert_eq!(Socket::bind(&third, any(8080)), Err(LxError::EADDRINUSE));
        drop(second);
        while stack.told().is_some() {}

        // A connection that arrived has the port after its listener is
        // gone: the server that starts again takes it back by having
        // said so, as the one before it had.
        let one = ACCEPTED_BIT | 1;
        events(
            &stack,
            &[(
                first.sock,
                EV_ACCEPTED,
                500,
                &accepted_bytes(one, HOST, 40001),
            )],
        );
        let (left, _) = accepted(&first);
        assert!(Socket::so_reuseaddr(&*left));
        drop(first);
        while stack.told().is_some() {}
        assert_eq!(Socket::bind(&plain, any(8080)), Err(LxError::EADDRINUSE));
        assert_eq!(Socket::bind(&third, any(8080)), Ok(0));
        assert_eq!(Socket::listen(&third), Ok(0));
        // One that stops listening lets another listen.
        let fourth = stream(&stack);
        reuse(&fourth);
        assert_eq!(Socket::bind(&fourth, any(8080)), Err(LxError::EADDRINUSE));
        assert_eq!(Socket::shutdown(&third, 0), Ok(0));
        assert_eq!(Socket::bind(&fourth, any(8080)), Ok(0));
        assert_eq!(Socket::listen(&fourth), Ok(0));
        // With every one of them gone the port is anybody's.
        // The peer of the connection that was left says its last, and
        // then nothing is left of it.
        events(&stack, &[(one, EV_EOF, 0, &[])]);
        drop((third, fourth, left));
        assert_eq!(Socket::bind(&plain, any(8080)), Ok(0));

        // What a listener that had not said so left behind keeps the
        // port from everybody until it is gone.
        let l = listener(&stack, any(8090));
        let two = ACCEPTED_BIT | 2;
        events(
            &stack,
            &[(l.sock, EV_ACCEPTED, 500, &accepted_bytes(two, HOST, 40002))],
        );
        let (left, _) = accepted(&l);
        // And one nobody accepted, only until its listener is.
        let three = ACCEPTED_BIT | 3;
        events(
            &stack,
            &[(
                l.sock,
                EV_ACCEPTED,
                500,
                &accepted_bytes(three, HOST, 40003),
            )],
        );
        drop(l);
        let again = stream(&stack);
        reuse(&again);
        assert_eq!(Socket::bind(&again, any(8090)), Err(LxError::EADDRINUSE));
        events(&stack, &[(two, EV_EOF, 0, &[])]);
        drop(left);
        assert_eq!(Socket::bind(&again, any(8090)), Ok(0));
        while stack.told().is_some() {}
    }

    /// The time for which a closed connection keeps `port` is over.
    fn a_minute_passes(stack: &Stack, port: u16) {
        let then = kernel_hal::timer::timer_now() + TIME_WAIT;
        stack.link.table.lock().stream_ports.sweep(port, then);
    }

    #[test]
    fn who_closes_first_keeps_the_port_for_a_while() {
        let _lock = LOCK.lock();
        let stack = stack();
        let reuse = |s: &ServedTcpSocket| {
            assert_eq!(
                s.setsockopt(SOL_SOCKET, SO_REUSEADDR, &1i32.to_ne_bytes()),
                Ok(0)
            );
        };
        // A server that closes its connection and then itself (`TIME_WAIT`):
        // the next takes the port only when both said `SO_REUSEADDR`.
        let server = |port: u16, says: bool, number: u64| {
            let l = stream(&stack);
            if says {
                reuse(&l);
            }
            assert_eq!(Socket::bind(&l, any(port)), Ok(0));
            assert_eq!(Socket::listen(&l), Ok(0));
            let sock = ACCEPTED_BIT | number;
            let bytes = accepted_bytes(sock, HOST, 40000 + number as u16);
            events(&stack, &[(l.sock, EV_ACCEPTED, 500, &bytes)]);
            let (connection, _) = accepted(&l);
            drop(l);
            (connection, sock)
        };
        let plain = || stream(&stack);
        let saying = || {
            let s = stream(&stack);
            reuse(&s);
            s
        };
        let (connection, _) = server(8100, false, 1);
        drop(connection);
        assert_eq!(Socket::bind(&plain(), any(8100)), Err(LxError::EADDRINUSE));
        assert_eq!(Socket::bind(&saying(), any(8100)), Err(LxError::EADDRINUSE));
        a_minute_passes(&stack, 8100);
        assert_eq!(Socket::bind(&plain(), any(8100)), Ok(0));

        let (connection, _) = server(8101, true, 2);
        drop(connection);
        assert_eq!(Socket::bind(&plain(), any(8101)), Err(LxError::EADDRINUSE));
        let next = saying();
        assert_eq!(Socket::bind(&next, any(8101)), Ok(0));
        assert_eq!(Socket::listen(&next), Ok(0));
        drop(next);
        // Many that were alike leave what one leaves.
        for number in 3..6 {
            let (connection, _) = server(8101, true, number);
            drop(connection);
        }
        let holds = |port: u16| {
            let table = stack.link.table.lock();
            table.stream_ports.taken.get(&port).map_or(0, Vec::len)
        };
        assert_eq!(holds(8101), 1);
        a_minute_passes(&stack, 8101);
        assert_eq!(holds(8101), 0);

        // One that said first that it sends no more, and closed after
        // its peer said so, closed first all the same.
        let (connection, sock) = server(8102, false, 6);
        assert_eq!(Socket::shutdown(&*connection, 1), Ok(0));
        events(&stack, &[(sock, EV_EOF, 0, &[])]);
        drop(connection);
        assert_eq!(Socket::bind(&plain(), any(8102)), Err(LxError::EADDRINUSE));

        // The one whose peer closed first leaves nothing.
        let (connection, sock) = server(8103, false, 7);
        events(&stack, &[(sock, EV_EOF, 0, &[])]);
        drop(connection);
        assert_eq!(Socket::bind(&plain(), any(8103)), Ok(0));
        // Nor one that closes with something left to read, which is a
        // reset.
        let (connection, sock) = server(8104, false, 8);
        events(&stack, &[(sock, EV_BYTES, 0, b"unread")]);
        drop(connection);
        assert_eq!(Socket::bind(&plain(), any(8104)), Ok(0));

        // A port that was given to one that asked for any is nobody's
        // when it is gone: who connects out and closes leaves nothing.
        while stack.told().is_some() {}
        let (client, _) = connected(&stack, 100);
        let port = ip(Socket::endpoint(&client).unwrap()).port;
        drop(client);
        assert_eq!(holds(port), 0);
        while stack.told().is_some() {}
    }

    const HERE: [u8; 4] = [127, 0, 0, 1];

    /// A listener on `at`, and what the stack was told of it read.
    fn listener(stack: &Stack, at: Endpoint) -> ServedTcpSocket {
        let l = stream(stack);
        assert_eq!(Socket::bind(&l, at), Ok(0));
        assert_eq!(Socket::listen(&l), Ok(0));
        while stack.told().is_some() {}
        l
    }

    /// The next connection of `l`, as a socket that does not wait.
    fn accepted(l: &ServedTcpSocket) -> (Arc<ServedTcpSocket>, IpEndpoint) {
        let (socket, from) = accept(l).unwrap();
        let socket = socket.downcast_arc::<ServedTcpSocket>().ok().unwrap();
        FileLike::set_flags(&*socket, OpenFlags::NON_BLOCK).unwrap();
        (socket, from)
    }

    fn int(v: i32) -> [u8; 4] {
        v.to_ne_bytes()
    }

    /// What `setsockopt` was told of a TCP socket is what `getsockopt` says
    /// back, and a connection `accept` gives has the listener's
    /// (`sk_clone_lock`). These were taken and forgotten: `TCP_NODELAY`,
    /// `SO_KEEPALIVE` and `IP_TTL` read back as their defaults whatever
    /// had been set.
    #[test]
    fn a_tcp_socket_keeps_its_options_and_a_connection_has_the_listeners() {
        let _lock = LOCK.lock();
        let stack = stack();
        let l = stream(&stack);
        for (level, opt, v) in [(1, 9, 1), (1, 6, 1), (1, 15, 1), (0, 2, 12), (0, 1, 0x10)] {
            assert_eq!(Socket::setsockopt(&l, level, opt, &int(v)), Ok(0));
        }
        for (opt, v) in [(1, 1), (4, 60), (5, 10), (6, 3)] {
            assert_eq!(Socket::setsockopt(&l, 6, opt, &int(v)), Ok(0));
        }
        let mut linger = [0u8; 8];
        linger[..4].copy_from_slice(&int(1));
        linger[4..].copy_from_slice(&int(5));
        assert_eq!(Socket::setsockopt(&l, 1, 13, &linger), Ok(0));
        assert_eq!(Socket::bind(&l, any(8090)), Ok(0));
        assert_eq!(Socket::listen(&l), Ok(0));
        while stack.told().is_some() {}

        let c = stream(&stack);
        assert_eq!(connect(&c, at(HERE, 8090)), Ok(0));
        let (s, _) = accepted(&l);
        for sock in [&l, &*s] {
            assert!(sock.so_keepalive() && sock.so_broadcast() && sock.so_reuseport());
            assert_eq!(sock.so_linger(), (true, 5));
            assert_eq!((sock.ip_ttl(), sock.ip_tos()), (12, 0x10));
            assert!(sock.tcp_nodelay());
            assert_eq!(
                (
                    sock.tcp_keepidle(),
                    sock.tcp_keepintvl(),
                    sock.tcp_keepcnt()
                ),
                (Some(60), Some(10), Some(3))
            );
        }
        // The one that connected was told nothing.
        assert!(!c.so_keepalive() && !c.tcp_nodelay());
        assert_eq!(c.ip_ttl(), 64);
        assert_eq!(c.tcp_keepidle(), None);
    }

    /// `do_tcp_setsockopt`: a keepalive time or count out of its range, or
    /// shorter than an `int`, is `EINVAL`, and the one kept stays.
    #[test]
    fn a_keepalive_out_of_range_is_einval() {
        let _lock = LOCK.lock();
        let stack = stack();
        let c = stream(&stack);
        for (opt, bad) in [(4, 0), (4, 32768), (5, -1), (5, 32768), (6, 0), (6, 128)] {
            assert_eq!(
                Socket::setsockopt(&c, 6, opt, &int(bad)),
                Err(LxError::EINVAL),
                "{} {}",
                opt,
                bad
            );
        }
        assert_eq!(Socket::setsockopt(&c, 6, 1, &[1]), Err(LxError::EINVAL));
        assert_eq!(Socket::setsockopt(&c, 6, 4, &int(32767)), Ok(0));
        assert_eq!(Socket::setsockopt(&c, 6, 6, &int(127)), Ok(0));
        assert_eq!(
            (c.tcp_keepidle(), c.tcp_keepcnt()),
            (Some(32767), Some(127))
        );
        // An option of TCP it does not keep is still taken.
        assert_eq!(Socket::setsockopt(&c, 6, 13, b"cubic\0"), Ok(0));
    }

    #[test]
    fn two_programs_of_this_machine_are_joined_and_the_stack_is_not_told() {
        let _lock = LOCK.lock();
        let stack = stack();
        let l = listener(&stack, any(8080));

        // Made by the time connect returns, also for a socket that does
        // not wait: there is nobody to wait for.
        let c = stream(&stack);
        assert_eq!(connect(&c, at(HERE, 8080)), Ok(0));
        assert!(status(&c).write);
        assert!(status(&l).read);
        let (s, from) = accepted(&l);
        let port = from.port;
        assert!(port >= 49152);
        assert_eq!(from, at(HERE, port));
        // Each end's addresses are the other's, turned around.
        assert_eq!(ip(Socket::endpoint(&c).unwrap()), at(HERE, port));
        assert_eq!(ip(Socket::remote_endpoint(&c).unwrap()), at(HERE, 8080));
        assert_eq!(ip(Socket::endpoint(&*s).unwrap()), at(HERE, 8080));
        assert_eq!(ip(Socket::remote_endpoint(&*s).unwrap()), at(HERE, port));

        // What one writes is what the other reads, each way.
        let mut buf = [0u8; 16];
        assert_eq!(read(&s, &mut buf), Err(LxError::EAGAIN));
        assert_eq!(Socket::write(&c, b"hola", None), Ok(4));
        assert!(status(&s).read);
        assert_eq!(peek(&s, &mut buf), Ok(4));
        assert_eq!(read(&s, &mut buf), Ok(4));
        assert_eq!(&buf[..4], b"hola");
        assert_eq!(Socket::write(&*s, b"que tal", None), Ok(7));
        assert_eq!(read(&c, &mut buf), Ok(7));
        assert_eq!(&buf[..7], b"que tal");

        // One side says it will write no more: the other reads the end,
        // and can still write.
        assert_eq!(Socket::shutdown(&c, 1), Ok(0));
        assert_eq!(read(&s, &mut buf), Ok(0));
        assert_eq!(Socket::write(&*s, b"adios", None), Ok(5));
        assert_eq!(read(&c, &mut buf), Ok(5));

        // The whole of 127.0.0.0/8 is this machine, and so is the stack's
        // own address, which is then each end's.
        let other = stream(&stack);
        assert_eq!(connect(&other, at([127, 0, 0, 53], 8080)), Ok(0));
        let (s2, from) = accepted(&l);
        assert_eq!(from.addr, IpAddress::v4(127, 0, 0, 1));
        assert_eq!(
            ip(Socket::endpoint(&*s2).unwrap()),
            at([127, 0, 0, 53], 8080)
        );
        let own = stream(&stack);
        assert_eq!(connect(&own, at(STACK_ADDR, 8080)), Ok(0));
        let (s3, from) = accepted(&l);
        assert_eq!(from.addr, IpAddress::Ipv4(Ipv4Address(STACK_ADDR)));
        assert_eq!(ip(Socket::endpoint(&*s3).unwrap()), at(STACK_ADDR, 8080));

        // None of it was the stack's business, the closes included.
        drop((c, s, other, s2, own, s3));
        assert_eq!(stack.told(), None);
        // The listener is the stack's too: what the card hears for the
        // port is for it.
        let closed = l.sock;
        drop(l);
        assert_eq!(stack.told(), Some(close_message(closed)));
    }

    /// What two joined sockets write is what `lo` shows: a packet for
    /// each write, of what was written and the headers a segment has.
    #[test]
    fn what_joined_sockets_write_is_counted_on_lo() {
        use zcore_drivers::net::loopback::local_counted;
        let stack = stack();
        let l = listener(&stack, any(8081));
        let c = stream(&stack);
        assert_eq!(connect(&c, at(HERE, 8081)), Ok(0));
        let (s, _) = accepted(&l);

        // The connection itself is no packet of data.
        let (packets, bytes) = local_counted();
        assert_eq!(Socket::write(&c, b"hola", None), Ok(4));
        assert_eq!(Socket::write(&*s, b"que tal", None), Ok(7));
        let (packets_now, bytes_now) = local_counted();
        // At least: the counters are the machine's, and another test may
        // be writing.
        assert!(packets_now - packets >= 2);
        assert!(bytes_now - bytes >= (4 + 7 + 2 * crate::net::LO_TCP_HEADERS) as u64);
        drop((c, s, l));
    }

    #[test]
    fn a_connection_within_this_machine_holds_a_window_and_no_more() {
        let _lock = LOCK.lock();
        let stack = stack();
        let l = listener(&stack, any(8080));
        let c = stream(&stack);
        assert_eq!(connect(&c, at(HERE, 8080)), Ok(0));
        let (s, _) = accepted(&l);

        // The writer is taken from until the reader holds a window, and
        // then waits.
        let chunk = alloc::vec![7u8; 60000];
        let mut written = 0;
        loop {
            match Socket::write(&c, &chunk, None) {
                Ok(n) => written += n,
                Err(e) => {
                    assert_eq!(e, LxError::EAGAIN);
                    break;
                }
            }
        }
        assert_eq!(written, STREAM_WINDOW);
        assert!(!status(&c).write);

        // Reading less than half a window gives no room back yet; past
        // half, all that was read.
        let mut buf = alloc::vec![0u8; STREAM_WINDOW / 2 - 1];
        assert_eq!(read(&s, &mut buf), Ok(buf.len()));
        assert!(buf.iter().all(|&b| b == 7));
        assert!(!status(&c).write);
        assert_eq!(read(&s, &mut buf[..1]), Ok(1));
        assert!(status(&c).write);
        assert_eq!(Socket::write(&c, &chunk, None), Ok(60000));
        assert_eq!(Socket::write(&c, &chunk, None), Ok(60000));
        assert_eq!(
            Socket::write(&c, &chunk, None),
            Ok(STREAM_WINDOW / 2 - 120000)
        );
        assert_eq!(Socket::write(&c, &chunk, None), Err(LxError::EAGAIN));
        assert_eq!(stack.told(), None);
    }

    #[test]
    fn nobody_listening_on_this_machine_is_a_connection_refused() {
        let _lock = LOCK.lock();
        let stack = stack();
        let c = stream(&stack);
        assert_eq!(connect(&c, at(HERE, 8080)), Err(LxError::ECONNREFUSED));
        assert_eq!(Socket::take_so_error(&c), 0, "the error was given");
        // A socket to try again with, anywhere.
        assert_eq!(
            ip(Socket::endpoint(&c).unwrap()).addr,
            IpAddress::v4(0, 0, 0, 0)
        );
        let l = listener(&stack, any(8080));
        assert_eq!(connect(&c, at(HERE, 8080)), Ok(0));
        let (s, _) = accepted(&l);

        // A listener that stops is nobody again, and the connection it
        // made stays made.
        assert_eq!(Socket::shutdown(&l, 0), Ok(0));
        while stack.told().is_some() {}
        let late = stream(&stack);
        assert_eq!(connect(&late, at(HERE, 8080)), Err(LxError::ECONNREFUSED));
        assert_eq!(Socket::write(&c, b"sigue", None), Ok(5));
        let mut buf = [0u8; 8];
        assert_eq!(read(&s, &mut buf), Ok(5));
        assert_eq!(stack.told(), None);
    }

    #[test]
    fn an_end_that_closes_is_the_end_and_then_a_reset() {
        let _lock = LOCK.lock();
        let stack = stack();
        let l = listener(&stack, any(8080));
        let c = stream(&stack);
        assert_eq!(connect(&c, at(HERE, 8080)), Ok(0));
        let (s, _) = accepted(&l);
        assert_eq!(Socket::write(&*s, b"ultimo", None), Ok(6));
        drop(s);

        // What it wrote first, then the end.
        let mut buf = [0u8; 8];
        assert_eq!(read(&c, &mut buf), Ok(6));
        assert_eq!(read(&c, &mut buf), Ok(0));
        // Written to nobody: taken, answered with a reset, and a broken
        // pipe from then on.
        assert_eq!(Socket::write(&c, b"hay alguien", None), Ok(11));
        assert_eq!(Socket::write(&c, b"x", None), Err(LxError::ECONNRESET));
        assert_eq!(Socket::write(&c, b"x", None), Err(LxError::EPIPE));
        drop(c);

        // A connection nobody accepted, closed by who made it: there to
        // accept, with what was written and the end.
        let c = stream(&stack);
        assert_eq!(connect(&c, at(HERE, 8080)), Ok(0));
        assert_eq!(Socket::write(&c, b"prisa", None), Ok(5));
        drop(c);
        let (s, _) = accepted(&l);
        assert_eq!(read(&s, &mut buf), Ok(5));
        assert_eq!(read(&s, &mut buf), Ok(0));
        drop(s);

        // And one nobody accepted when the listener closes: the end, for
        // who made it.
        let c = stream(&stack);
        assert_eq!(connect(&c, at(HERE, 8080)), Ok(0));
        let closed = l.sock;
        drop(l);
        assert_eq!(read(&c, &mut buf), Ok(0));
        assert_eq!(stack.told(), Some(close_message(closed)));
        assert_eq!(stack.told(), None);
        // Nothing of any of them is left in the table.
        drop(c);
        let table = stack.link.table.lock();
        assert!(table.joined.is_empty());
        assert!(table.listening.each().is_empty());
        assert!(table.streams.is_empty());
    }

    #[test]
    fn an_ipv6_socket_carries_ipv4() {
        let _lock = LOCK.lock();
        let stack = stack();
        let stream6 = || {
            let s = ServedTcpSocket::new(stack.link.clone(), true).unwrap();
            FileLike::set_flags(&s, OpenFlags::NON_BLOCK).unwrap();
            s
        };
        // What plenty of servers do: one `AF_INET6` socket at `::`, for
        // whoever comes. The stack is told of the port, as of any.
        let l = stream6();
        assert_eq!(Socket::bind(&l, Endpoint::Ip(at6("::", 8080))), Ok(0));
        assert_eq!(Socket::listen(&l), Ok(0));
        let (op, sock) = parse_header(&stack.told().unwrap()).unwrap();
        assert_eq!((op, sock), (OP_LISTEN6, l.sock));
        assert_eq!(ip(Socket::endpoint(&l).unwrap()), at6("::", 8080));

        // An IPv4 program of this machine reaches it, and is said to
        // come from the IPv4 address it has, the way such a socket says
        // one. What is accepted is a socket like its listener.
        let c = stream(&stack);
        assert_eq!(connect(&c, at(HERE, 8080)), Ok(0));
        let (s, from) = accepted(&l);
        assert_eq!(from, at6("::ffff:127.0.0.1", from.port));
        assert_eq!(
            ip(Socket::endpoint(&*s).unwrap()),
            at6("::ffff:127.0.0.1", 8080)
        );
        assert_eq!(ip(Socket::remote_endpoint(&*s).unwrap()), from);
        assert_eq!(ip(Socket::remote_endpoint(&c).unwrap()), at(HERE, 8080));
        let mut buf = [0u8; 8];
        assert_eq!(Socket::write(&c, b"hola", None), Ok(4));
        assert_eq!(read(&s, &mut buf), Ok(4));

        // The listener and what it accepted are the IPv6 table's, with
        // the IPv4 addresses they have, and the program that connected
        // is the IPv4 table's.
        let listed = stack.link.listed_streams();
        assert_eq!(listed.len(), 3);
        assert!(listed.iter().all(|row| row.v6 == (row.local.port == 8080)));
        assert_eq!(listed.iter().filter(|row| row.v6).count(), 2);
        assert_eq!(listed[0].local, at([0, 0, 0, 0], 8080));

        // `::1` is this machine too.
        let c6 = stream6();
        assert_eq!(connect(&c6, at6("::1", 8080)), Ok(0));
        assert_eq!(
            ip(Socket::remote_endpoint(&c6).unwrap()),
            at6("::ffff:127.0.0.1", 8080)
        );
        let (_s6, from) = accepted(&l);
        assert_eq!(from, at6("::ffff:127.0.0.1", from.port));
        assert_eq!(stack.told(), None);

        // An IPv4 address elsewhere goes to the stack as what it is.
        let out = stream6();
        assert_eq!(
            connect(&out, at6("::ffff:10.0.9.1", 80)),
            Err(LxError::EINPROGRESS)
        );
        let local = ip(Socket::endpoint(&out).unwrap()).port;
        assert_eq!(
            stack.told(),
            Some(connect_message(
                out.sock,
                HOST,
                80,
                local,
                STREAM_WINDOW as u32
            ))
        );
        events(&stack, &[(out.sock, EV_CONNECTED, 1000, &[])]);
        assert_eq!(
            ip(Socket::remote_endpoint(&out).unwrap()),
            at6("::ffff:10.0.9.1", 80)
        );
        assert_eq!(
            ip(Socket::endpoint(&out).unwrap()),
            at6("::ffff:10.0.9.15", local)
        );

        // The stack has no IPv6: an address that is only that is nowhere
        // it reaches and none it has. And an IPv4 address is not one an
        // `AF_INET6` socket is given.
        let no = stream6();
        assert_eq!(
            connect(&no, at6("2001:db8::1", 80)),
            Err(LxError::ENETUNREACH)
        );
        assert_eq!(
            Socket::bind(&no, Endpoint::Ip(at6("2001:db8::1", 80))),
            Err(LxError::EADDRNOTAVAIL)
        );
        assert_eq!(connect(&no, at(HOST, 80)), Err(LxError::EAFNOSUPPORT));
        // Bound to `::1` it is this machine's alone, like one bound to
        // 127.0.0.1: the stack is not told that it listens.
        while stack.told().is_some() {}
        assert_eq!(Socket::bind(&no, Endpoint::Ip(at6("::1", 8081))), Ok(0));
        assert_eq!(Socket::listen(&no), Ok(0));
        assert_eq!(stack.told(), None);
    }

    #[test]
    fn an_ipv6_socket_carries_ipv6() {
        let _lock = LOCK.lock();
        let stack = stack();
        let six = |addr: &str| match at6(addr, 0).addr {
            IpAddress::Ipv6(addr) => addr,
            _ => unreachable!(),
        };
        let cards = [
            Ipv6Cidr::new(six("fe80::7"), 64),
            Ipv6Cidr::new(six("fec0::7"), 64),
        ];
        stack.say(six_message(None, &cards));
        let stream6 = || {
            let s = ServedTcpSocket::new(stack.link.clone(), true).unwrap();
            FileLike::set_flags(&s, OpenFlags::NON_BLOCK).unwrap();
            s
        };
        let (near, card) = (six("fec0::99"), six("fec0::7"));
        let window = STREAM_WINDOW as u32;

        // The messages, as the stack reads and writes them.
        let said = connect6_message(7, near.0, 80, 49152, 0x0004_0000);
        assert_eq!(
            said[..16],
            [0, 0, 0, 0, 19, 0, 0, 0, 7, 0, 0, 0, 0, 0, 0, 0]
        );
        assert_eq!(said[16..32], near.0);
        assert_eq!(said[32..], [80, 0, 0, 0xc0, 0, 0, 4, 0]);
        assert_eq!(
            listen6_message(7, 8080, 8, 0x0004_0000),
            [0, 0, 0, 0, 20, 0, 0, 0, 7, 0, 0, 0, 0, 0, 0, 0, 0x90, 0x1f, 8, 0, 0, 0, 4, 0]
        );
        let new = ACCEPTED_BIT | 1;
        let bytes = accepted6_bytes(new, near.0, 40000, card.0);
        assert_eq!(bytes[..8], [1, 0, 0, 0, 0, 0, 0, 0x80]);
        assert_eq!(bytes[8..24], near.0);
        assert_eq!(bytes[24..28], [0x40, 0x9c, 0, 0]);
        assert_eq!(bytes[28..], card.0);
        assert_eq!(
            parse_accepted(EV_ACCEPTED6, &bytes),
            Some((new, at6("fec0::99", 40000), Some(card)))
        );
        assert_eq!(parse_accepted(EV_ACCEPTED, &bytes), None);
        assert_eq!(parse_accepted(EV_ACCEPTED6, &bytes[..ACCEPTED_LEN]), None);

        // A connect to a neighbour of the card's network is the stack's
        // to make, as IPv6. Which of the card's addresses it is from is
        // the stack's to say, and until it does the socket has none.
        let out = stream6();
        assert_eq!(
            connect(&out, at6("fec0::99", 80)),
            Err(LxError::EINPROGRESS)
        );
        let local = ip(Socket::endpoint(&out).unwrap()).port;
        assert_eq!(
            stack.told(),
            Some(connect6_message(out.sock, near.0, 80, local, window))
        );
        assert_eq!(ip(Socket::endpoint(&out).unwrap()), at6("::", local));
        events(&stack, &[(out.sock, EV_CONNECTED, 1000, &card.0)]);
        assert_eq!(ip(Socket::endpoint(&out).unwrap()), at6("fec0::7", local));
        assert_eq!(
            ip(Socket::remote_endpoint(&out).unwrap()),
            at6("fec0::99", 80)
        );
        assert_eq!(Socket::write(&out, b"hola", None), Ok(4));
        assert_eq!(stack.told(), Some(write_message(out.sock, b"hola")));
        // It is the IPv6 table's, with those addresses.
        let listed = stack.link.listed_streams();
        assert_eq!(listed.len(), 1);
        assert!(listed[0].v6);
        assert_eq!(listed[0].local, at6("fec0::7", local));
        assert_eq!(listed[0].remote, Some(at6("fec0::99", 80)));

        // Nobody to connect to at a group's address, and no way further
        // than the card's networks while there is no router; with one,
        // it is the stack's to try.
        let far = stream6();
        for nowhere in ["ff02::1", "2001:db8::1"] {
            assert_eq!(
                connect(&far, at6(nowhere, 80)),
                Err(LxError::ENETUNREACH),
                "{nowhere}"
            );
        }
        stack.say(six_message(Some(six("fe80::2")), &cards));
        assert_eq!(
            connect(&far, at6("2001:db8::1", 80)),
            Err(LxError::EINPROGRESS)
        );
        let local = ip(Socket::endpoint(&far).unwrap()).port;
        assert_eq!(
            stack.told(),
            Some(connect6_message(
                far.sock,
                six("2001:db8::1").0,
                80,
                local,
                window
            ))
        );
        // An `AF_INET` socket is not given an IPv6 address.
        let four = stream(&stack);
        assert_eq!(
            connect(&four, at6("fec0::99", 80)),
            Err(LxError::EAFNOSUPPORT)
        );

        // A socket of IPv6 listens for what arrives as either, and one
        // of IPv4 for IPv4.
        let l = stream6();
        assert_eq!(Socket::bind(&l, Endpoint::Ip(at6("::", 8080))), Ok(0));
        assert_eq!(Socket::listen(&l), Ok(0));
        assert_eq!(
            stack.told(),
            Some(listen6_message(l.sock, 8080, LISTEN_BACKLOG, window))
        );
        let l4 = stream(&stack);
        assert_eq!(Socket::bind(&l4, any(8081)), Ok(0));
        assert_eq!(Socket::listen(&l4), Ok(0));
        assert_eq!(
            stack.told(),
            Some(listen_message(l4.sock, 8081, LISTEN_BACKLOG, window))
        );

        // A connection that arrived as IPv6 is said with the address it
        // came from and the address of the card it came to.
        events(&stack, &[(l.sock, EV_ACCEPTED6, 1000, &bytes)]);
        let (s, from) = accepted(&l);
        assert_eq!(from, at6("fec0::99", 40000));
        assert_eq!(ip(Socket::endpoint(&*s).unwrap()), at6("fec0::7", 8080));
        assert_eq!(ip(Socket::remote_endpoint(&*s).unwrap()), from);
        events(&stack, &[(new, EV_BYTES, 0, b"hola")]);
        let mut buf = [0u8; 8];
        assert_eq!(read(&s, &mut buf), Ok(4));
        // One that arrived as IPv4 is the same listener's.
        let new4 = ACCEPTED_BIT | 2;
        let bytes4 = accepted_bytes(new4, HOST, 40001);
        events(&stack, &[(l.sock, EV_ACCEPTED, 1000, &bytes4)]);
        let (s4, from) = accepted(&l);
        assert_eq!(from, at6("::ffff:10.0.9.1", 40001));
        assert_eq!(
            ip(Socket::endpoint(&*s4).unwrap()),
            at6("::ffff:10.0.9.15", 8080)
        );
        // A stack that says one of IPv6 arrived for a socket of IPv4 is
        // told to close it.
        let new3 = ACCEPTED_BIT | 3;
        let bytes3 = accepted6_bytes(new3, near.0, 40002, card.0);
        events(&stack, &[(l4.sock, EV_ACCEPTED6, 1000, &bytes3)]);
        assert_eq!(stack.told(), Some(close_message(new3)));
        assert_eq!(accept(&l4).err(), Some(LxError::EAGAIN));

        // An address of the card's own is this machine: the two are
        // joined, each with that address, and the stack is not told.
        let c = stream6();
        assert_eq!(connect(&c, at6("fec0::7", 8080)), Ok(0));
        let (sc, from) = accepted(&l);
        assert_eq!(from, at6("fec0::7", from.port));
        assert_eq!(ip(Socket::endpoint(&c).unwrap()), from);
        assert_eq!(ip(Socket::endpoint(&*sc).unwrap()), at6("fec0::7", 8080));
        assert_eq!(
            ip(Socket::remote_endpoint(&c).unwrap()),
            at6("fec0::7", 8080)
        );
        assert_eq!(Socket::write(&c, b"aqui", None), Ok(4));
        assert_eq!(read(&sc, &mut buf), Ok(4));
        assert_eq!(buf[..4], *b"aqui");
        // The listener of IPv4 is not reached at an IPv6 address.
        let c4 = stream6();
        assert_eq!(
            connect(&c4, at6("fec0::7", 8081)),
            Err(LxError::ECONNREFUSED)
        );
        assert_eq!(stack.told(), None);

        // A socket is bound to an address the card has, and to no other.
        let b = stream6();
        assert_eq!(
            Socket::bind(&b, Endpoint::Ip(at6("fec0::8", 8082))),
            Err(LxError::EADDRNOTAVAIL)
        );
        assert_eq!(Socket::bind(&b, Endpoint::Ip(at6("fec0::7", 8082))), Ok(0));

        // The next stack is told of each listener as it listens.
        while stack.told().is_some() {}
        let Stack { link, end } = stack;
        drop(end);
        link.pump();
        let next = stack_of(&link);
        let mut told = Vec::new();
        while let Some(m) = next.told() {
            told.push(m);
        }
        assert!(told.contains(&listen6_message(l.sock, 8080, LISTEN_BACKLOG, window)));
        assert!(told.contains(&listen_message(l4.sock, 8081, LISTEN_BACKLOG, window)));
    }

    #[test]
    fn a_socket_for_ipv6_only_listens_beside_one_of_ipv4() {
        let _lock = LOCK.lock();
        let stack = stack();
        let six = |addr: &str| match at6(addr, 0).addr {
            IpAddress::Ipv6(addr) => addr,
            _ => unreachable!(),
        };
        stack.say(six_message(None, &[Ipv6Cidr::new(six("fec0::7"), 64)]));
        let stream6 = || {
            let s = ServedTcpSocket::new(stack.link.clone(), true).unwrap();
            FileLike::set_flags(&s, OpenFlags::NON_BLOCK).unwrap();
            s
        };
        let only6 = |s: &ServedTcpSocket, on: i32| s.setsockopt(41, 26, &on.to_ne_bytes());
        let said = |s: &ServedTcpSocket| Socket::getsockopt_own(s, 41, 26);
        let yes = Some(1i32.to_ne_bytes().to_vec());
        let window = STREAM_WINDOW as u32;
        assert_eq!(
            listen6only_message(7, 8080, 8, 0x0004_0000),
            [0, 0, 0, 0, 23, 0, 0, 0, 7, 0, 0, 0, 0, 0, 0, 0, 0x90, 0x1f, 8, 0, 0, 0, 4, 0]
        );

        // Said before the socket has a port, as an `int`.
        let l6 = stream6();
        assert_eq!(l6.setsockopt(41, 26, &[1]), Err(LxError::EINVAL));
        assert_eq!(only6(&l6, 1), Ok(0));
        assert_eq!(said(&l6), yes);
        // An address of IPv4 is none of its own, nor anywhere it has a
        // way to, however it is written.
        let mapped = at6("::ffff:10.0.9.1", 80);
        assert_eq!(
            Socket::bind(&l6, Endpoint::Ip(at6("::ffff:10.0.9.15", 8080))),
            Err(LxError::EINVAL)
        );
        assert_eq!(connect(&l6, mapped), Err(LxError::ENETUNREACH));
        assert_eq!(stack.told(), None);

        // It listens for IPv6 alone, and a socket of IPv4 on the same
        // port for the rest; no third has the port for either.
        assert_eq!(Socket::bind(&l6, Endpoint::Ip(at6("::", 8080))), Ok(0));
        assert_eq!(only6(&l6, 0), Err(LxError::EINVAL));
        assert_eq!(Socket::listen(&l6), Ok(0));
        assert_eq!(
            stack.told(),
            Some(listen6only_message(l6.sock, 8080, LISTEN_BACKLOG, window))
        );
        let l4 = stream(&stack);
        assert_eq!(Socket::bind(&l4, any(8080)), Ok(0));
        assert_eq!(Socket::listen(&l4), Ok(0));
        assert_eq!(
            stack.told(),
            Some(listen_message(l4.sock, 8080, LISTEN_BACKLOG, window))
        );
        assert_eq!(
            Socket::bind(&stream6(), Endpoint::Ip(at6("::", 8080))),
            Err(LxError::EADDRINUSE)
        );
        assert_eq!(
            Socket::bind(&stream(&stack), any(8080)),
            Err(LxError::EADDRINUSE)
        );

        // What arrives as IPv6 is its own, and what it accepts is for
        // IPv6 only too.
        let (near, card) = (six("fec0::99"), six("fec0::7"));
        let new = ACCEPTED_BIT | 1;
        let bytes = accepted6_bytes(new, near.0, 40000, card.0);
        events(&stack, &[(l6.sock, EV_ACCEPTED6, 1000, &bytes)]);
        let (s, from) = accepted(&l6);
        assert_eq!(from, at6("fec0::99", 40000));
        assert_eq!(said(&s), yes);
        assert_eq!(only6(&s, 0), Err(LxError::EINVAL));
        // A stack that says one of IPv4 arrived for it is told to close
        // it.
        let new4 = ACCEPTED_BIT | 2;
        let bytes4 = accepted_bytes(new4, HOST, 40001);
        events(&stack, &[(l6.sock, EV_ACCEPTED, 1000, &bytes4)]);
        assert_eq!(stack.told(), Some(close_message(new4)));
        assert_eq!(accept(&l6).err(), Some(LxError::EAGAIN));
        events(&stack, &[(l4.sock, EV_ACCEPTED, 1000, &bytes4)]);
        let (s4, from) = accepted(&l4);
        assert_eq!(from, at(HOST, 40001));

        // In this machine too: who connects to `::1` reaches the one,
        // which is told it came from there, and who connects to
        // 127.0.0.1 the other.
        let c6 = stream6();
        assert_eq!(connect(&c6, at6("::1", 8080)), Ok(0));
        let (s6, from) = accepted(&l6);
        assert_eq!(from, at6("::1", from.port));
        assert_eq!(ip(Socket::endpoint(&*s6).unwrap()), at6("::1", 8080));
        assert_eq!(accept(&l4).err(), Some(LxError::EAGAIN));
        let c4 = stream(&stack);
        assert_eq!(connect(&c4, at(HERE, 8080)), Ok(0));
        assert_eq!(accepted(&l4).1.addr, at(HERE, 0).addr);
        assert_eq!(accept(&l6).err(), Some(LxError::EAGAIN));
        // And at an address of the card's own.
        let c = stream6();
        assert_eq!(connect(&c, at6("fec0::7", 8080)), Ok(0));
        assert_eq!(accepted(&l6).1.addr, at6("fec0::7", 0).addr);
        assert_eq!(stack.told(), None);

        // With the one of IPv4 gone, who connects to 127.0.0.1 is
        // refused: the other is not for that.
        drop(l4);
        // And with it what arrived on it, which had its port.
        drop(s4);
        while stack.told().is_some() {}
        assert_eq!(
            connect(&stream(&stack), at(HERE, 8080)),
            Err(LxError::ECONNREFUSED)
        );
        a_minute_passes(&stack, 8080);
        // And the port is free for IPv4, and for no more than that.
        assert_eq!(
            Socket::bind(&stream6(), Endpoint::Ip(at6("::", 8080))),
            Err(LxError::EADDRINUSE)
        );
        assert_eq!(Socket::bind(&stream(&stack), any(8080)), Ok(0));

        // The next stack is told what it listens for.
        while stack.told().is_some() {}
        let Stack { link, end } = stack;
        drop(end);
        link.pump();
        let next = stack_of(&link);
        let mut told = Vec::new();
        while let Some(m) = next.told() {
            told.push(m);
        }
        assert!(told.contains(&listen6only_message(l6.sock, 8080, LISTEN_BACKLOG, window)));
    }

    #[test]
    fn a_listener_bound_to_this_machine_is_not_the_stacks() {
        let _lock = LOCK.lock();
        let stack = stack();
        let l = stream(&stack);
        assert_eq!(Socket::bind(&l, Endpoint::Ip(at(HERE, 8080))), Ok(0));
        assert_eq!(ip(Socket::endpoint(&l).unwrap()), at(HERE, 8080));
        assert_eq!(Socket::listen(&l), Ok(0));
        // The stack would bring it what the card hears for the port.
        assert_eq!(stack.told(), None);

        // The address it is bound to, and no other of this machine's.
        let c = stream(&stack);
        assert_eq!(connect(&c, at(HERE, 8080)), Ok(0));
        let (s, _) = accepted(&l);
        assert_eq!(ip(Socket::endpoint(&*s).unwrap()), at(HERE, 8080));
        for other in [[127, 0, 0, 2], STACK_ADDR] {
            let c = stream(&stack);
            assert_eq!(connect(&c, at(other, 8080)), Err(LxError::ECONNREFUSED));
        }

        // A socket bound there reaches this machine and nothing else.
        let b = stream(&stack);
        assert_eq!(Socket::bind(&b, Endpoint::Ip(at(HERE, 0))), Ok(0));
        assert_eq!(connect(&b, at(HOST, 80)), Err(LxError::EINVAL));
        assert_eq!(connect(&b, at(HERE, 8080)), Ok(0));
        // An address that is neither the stack's nor this machine's is
        // not one to bind to.
        let no = stream(&stack);
        assert_eq!(
            Socket::bind(&no, Endpoint::Ip(at(HOST, 8081))),
            Err(LxError::EADDRNOTAVAIL)
        );

        drop((c, s, b, l));
        assert_eq!(stack.told(), None);
    }

    #[test]
    fn shutdown_closes_a_side_and_stops_a_listener() {
        let _lock = LOCK.lock();
        let stack = stack();
        let s = stream(&stack);
        assert_eq!(Socket::shutdown(&s, 3), Err(LxError::EINVAL));
        assert_eq!(Socket::shutdown(&s, 1), Err(LxError::ENOTCONN));
        drop(s);

        let (s, sock) = connected(&stack, 100);
        assert_eq!(Socket::shutdown(&s, 1), Ok(0));
        assert_eq!(stack.told(), Some(shutdown_message(sock)));
        assert_eq!(Socket::shutdown(&s, 1), Ok(0));
        assert_eq!(stack.told(), None, "said once");
        assert!(status(&s).write, "a write does not wait: it fails");
        assert_eq!(Socket::write(&s, b"x", None), Err(LxError::EPIPE));
        // The other side still arrives.
        events(&stack, &[(sock, EV_BYTES, 0, b"aun")]);
        let mut buf = [0u8; 8];
        assert_eq!(read(&s, &mut buf), Ok(3));
        assert!(!status(&s).hangup);
        events(&stack, &[(sock, EV_EOF, 0, &[])]);
        assert!(status(&s).hangup);

        // SHUT_RD: what was queued is read, then the end; what arrives
        // after is counted as read, so the peer is not held.
        let (s, sock) = connected(&stack, 100);
        events(&stack, &[(sock, EV_BYTES, 0, b"antes")]);
        assert_eq!(Socket::shutdown(&s, 0), Ok(0));
        assert_eq!(stack.told(), None);
        assert_eq!(read(&s, &mut buf), Ok(5));
        assert_eq!(read(&s, &mut buf), Ok(0));
        let piece = vec![0u8; 32 * 1024];
        for _ in 0..4 {
            events(&stack, &[(sock, EV_BYTES, 0, &piece)]);
        }
        // The five that were read, and the four pieces that were not.
        let counted = 5 + 4 * piece.len();
        assert_eq!(stack.told(), Some(window_message(sock, counted as u32)));
        assert_eq!(FileLike::readable_bytes(&s), Some(0));

        // A listener: SHUT_WR leaves it, SHUT_RD stops it.
        let l = stream(&stack);
        assert_eq!(Socket::listen(&l), Ok(0));
        let (_, sock) = parse_header(&stack.told().unwrap()).unwrap();
        let waiting = ACCEPTED_BIT | 9;
        events(
            &stack,
            &[(sock, EV_ACCEPTED, 1, &accepted_bytes(waiting, HOST, 40001))],
        );
        assert_eq!(Socket::shutdown(&l, 1), Ok(0));
        assert!(Socket::is_listening(&l));
        assert_eq!(stack.told(), None);
        assert_eq!(Socket::shutdown(&l, 0), Ok(0));
        assert!(!Socket::is_listening(&l));
        assert_eq!(stack.told(), Some(close_message(waiting)));
        assert_eq!(stack.told(), Some(close_message(sock)));
        assert_eq!(accept(&l).err(), Some(LxError::EINVAL));
        drop(l);
        assert_eq!(stack.told(), None, "the stack has nothing of it");
    }

    #[test]
    fn a_connection_being_made_when_the_stack_dies_is_made_by_the_next() {
        let _lock = LOCK.lock();
        let stack = stack();
        let s = stream(&stack);
        assert_eq!(connect(&s, at(HOST, 80)), Err(LxError::EINPROGRESS));
        let first = stack.told().unwrap();
        let (op, sock) = parse_header(&first).unwrap();
        assert_eq!(op, OP_CONNECT);
        let Stack { link, end } = stack;
        drop(end);
        link.pump();
        assert!(link.is_down());
        // Still under way: nobody was told of the death.
        let now = status(&s);
        assert!(!now.write && !now.error);
        // The next stack is asked for the same connection, the same
        // bytes, and its answer is the socket's.
        let next = stack_of(&link);
        let mut again = None;
        while let Some(m) = next.told() {
            if parse_header(&m).map(|(op, _)| op) == Some(OP_CONNECT) {
                again = Some(m);
            }
        }
        assert_eq!(again.as_deref(), Some(&first[..]));
        events(&next, &[(sock, EV_CONNECTED, 100, &[])]);
        assert!(status(&s).write);
        assert!(!status(&s).error);
        assert_eq!(Socket::write(&s, b"x", None), Ok(1));
        // And the give-up of the first stack's wait does nothing to it.
        link.give_up_redials(link.turns.load(Ordering::Acquire) - 1);
        assert!(!status(&s).error);
    }

    #[test]
    fn a_stack_that_dies_takes_its_connections_and_leaves_the_rest() {
        let _lock = LOCK.lock();
        let stack = stack();
        // What the stack carries: a connection out, one being made, and
        // two that came in, one accepted and one not yet.
        let (open, sock) = connected(&stack, 100);
        events(&stack, &[(sock, EV_BYTES, 0, b"queda")]);
        let connecting = stream(&stack);
        assert_eq!(
            connect(&connecting, at(HOST, 80)),
            Err(LxError::EINPROGRESS)
        );
        let listening = listener(&stack, any(8080));
        let (one, two) = (ACCEPTED_BIT | 1, ACCEPTED_BIT | 2);
        events(
            &stack,
            &[
                (
                    listening.sock,
                    EV_ACCEPTED,
                    500,
                    &accepted_bytes(one, HOST, 40001),
                ),
                (
                    listening.sock,
                    EV_ACCEPTED,
                    500,
                    &accepted_bytes(two, HOST, 40002),
                ),
            ],
        );
        let (came, _) = accepted(&listening);
        // What it does not: two programs of this machine, and a listener
        // that is theirs alone.
        let local = stream(&stack);
        assert_eq!(Socket::bind(&local, Endpoint::Ip(at(HERE, 8081))), Ok(0));
        assert_eq!(Socket::listen(&local), Ok(0));
        let c = stream(&stack);
        assert_eq!(connect(&c, at(HERE, 8081)), Ok(0));
        let (s, _) = accepted(&local);
        while stack.told().is_some() {}

        let Stack { link, end } = stack;
        drop(end);
        link.pump();
        assert!(link.is_down());

        // A connection it carried is over: readable, writable and in
        // error, for who waits on it. What had arrived is read, then the
        // error, once, and then it is a connection that ended.
        for lost in [&open, &*came] {
            let now = status(lost);
            assert!(now.read && now.write && now.error && now.hangup);
        }
        let mut buf = [0u8; 8];
        assert_eq!(read(&open, &mut buf), Ok(5), "what had arrived is read");
        assert_eq!(read(&open, &mut buf), Err(LxError::ENETDOWN));
        assert_eq!(read(&open, &mut buf), Ok(0));
        assert_eq!(Socket::write(&open, b"x", None), Err(LxError::EPIPE));
        assert_eq!(Socket::write(&*came, b"x", None), Err(LxError::ENETDOWN));
        // One being made waits for the next stack, unnoticed; when none
        // comes in time it is not made, and the socket can try again:
        // which, with no stack, is refused there and then.
        let now = status(&connecting);
        assert!(!now.write && !now.error);
        link.give_up_redials(link.turns.load(Ordering::Acquire));
        let now = status(&connecting);
        assert!(now.write && now.error);
        assert_eq!(
            Socket::take_so_error(&connecting),
            LxError::ENETDOWN as isize as i32
        );
        assert_eq!(connect(&connecting, at(HOST, 80)), Err(LxError::ENETDOWN));
        assert_eq!(Socket::take_so_error(&connecting), 0);

        // The listeners listen on, and the programs of this machine go
        // on talking and find each other as before.
        for l in [&listening, &local] {
            assert!(Socket::is_listening(l));
            assert!(!status(l).error);
        }
        assert_eq!(Socket::write(&c, b"sigo", None), Ok(4));
        assert_eq!(read(&s, &mut buf), Ok(4));
        let fresh = ServedTcpSocket::new(link.clone(), false).unwrap();
        FileLike::set_flags(&fresh, OpenFlags::NON_BLOCK).unwrap();
        assert_eq!(connect(&fresh, at(HERE, 8080)), Ok(0));
        let (lost, _) = accepted(&listening);
        assert!(status(&lost).error, "the one that came in and waited");
        let (found, _) = accepted(&listening);
        assert_eq!(Socket::write(&fresh, b"hola", None), Ok(4));
        assert_eq!(read(&found, &mut buf), Ok(4));

        // The next stack is told of the listener that is its business,
        // and of nothing else there is.
        let next = stack_of(&link);
        assert_eq!(
            next.told(),
            Some(listen_message(
                listening.sock,
                8080,
                LISTEN_BACKLOG,
                STREAM_WINDOW as u32
            ))
        );
        assert_eq!(next.told(), None);
        // It gives out the numbers the one before gave out, and they are
        // new sockets: the old ones, closed now, close nothing of it.
        events(
            &next,
            &[(
                listening.sock,
                EV_ACCEPTED,
                500,
                &accepted_bytes(one, HOST, 40009),
            )],
        );
        let (again, from) = accepted(&listening);
        assert_eq!(from, at(HOST, 40009));
        drop((came, lost, open, connecting));
        assert_eq!(next.told(), None, "nothing of the stack before is told");
        events(&next, &[(one, EV_BYTES, 0, b"nuevo")]);
        assert_eq!(read(&again, &mut buf), Ok(5));
        assert_eq!(Socket::write(&*again, b"si", None), Ok(2));
        assert_eq!(next.told(), Some(write_message(one, b"si")));
    }

    #[test]
    fn a_machine_alone_joins_its_programs_and_has_no_way_out() {
        let _lock = LOCK.lock();
        let link = StackLink::new();
        link.alone(true);
        let l = ServedTcpSocket::new(link.clone(), false).unwrap();
        FileLike::set_flags(&l, OpenFlags::NON_BLOCK).unwrap();
        assert_eq!(Socket::bind(&l, any(8080)), Ok(0));
        assert_eq!(Socket::listen(&l), Ok(0));
        // Its programs find each other with no stack, now and for good.
        let c = ServedTcpSocket::new(link.clone(), false).unwrap();
        FileLike::set_flags(&c, OpenFlags::NON_BLOCK).unwrap();
        assert_eq!(connect(&c, at(HERE, 8080)), Ok(0));
        // What would leave has no way to: not a network that is down
        // for now, and nothing is left on the socket for later.
        let out = ServedTcpSocket::new(link.clone(), false).unwrap();
        FileLike::set_flags(&out, OpenFlags::NON_BLOCK).unwrap();
        assert_eq!(connect(&out, at(HOST, 80)), Err(LxError::ENETUNREACH));
        assert_eq!(Socket::take_so_error(&out), 0);
        // A machine that is given a card after all is as any other.
        link.alone(false);
        assert_eq!(connect(&out, at(HOST, 80)), Err(LxError::ENETDOWN));
    }

    #[test]
    fn a_listener_from_before_the_stack_is_told_when_it_comes() {
        let _lock = LOCK.lock();
        let link = StackLink::new();
        let l = ServedTcpSocket::new(link.clone(), false).unwrap();
        FileLike::set_flags(&l, OpenFlags::NON_BLOCK).unwrap();
        assert_eq!(Socket::bind(&l, any(8080)), Ok(0));
        assert_eq!(Socket::listen(&l), Ok(0));
        // It listens for the programs of this machine meanwhile.
        let c = ServedTcpSocket::new(link.clone(), false).unwrap();
        FileLike::set_flags(&c, OpenFlags::NON_BLOCK).unwrap();
        assert_eq!(connect(&c, at(HERE, 8080)), Ok(0));
        // Nothing leaves the machine yet.
        let out = ServedTcpSocket::new(link.clone(), false).unwrap();
        FileLike::set_flags(&out, OpenFlags::NON_BLOCK).unwrap();
        assert_eq!(connect(&out, at(HOST, 80)), Err(LxError::ENETDOWN));
        assert_eq!(Socket::take_so_error(&out), 0);

        let stack = stack_of(&link);
        assert_eq!(
            stack.told(),
            Some(listen_message(
                l.sock,
                8080,
                LISTEN_BACKLOG,
                STREAM_WINDOW as u32
            ))
        );
        assert_eq!(stack.told(), None);
        // And the socket that had no way out has one.
        assert_eq!(connect(&out, at(HOST, 80)), Err(LxError::EINPROGRESS));
    }

    #[test]
    fn a_connect_that_waits_is_woken_by_the_answer() {
        let _lock = LOCK.lock();
        let stack = stack();
        for answer in [EV_CONNECTED, EV_FAILED] {
            let s = Arc::new(ServedTcpSocket::new(stack.link.clone(), false).unwrap());
            let waiter = {
                let s = s.clone();
                std::thread::spawn(move || connect(&s, at(HOST, 80)))
            };
            // The CONNECT is the sign that the other thread is in. (What
            // comes before it is the close of the socket before.)
            let sock = loop {
                match stack.told().as_deref().and_then(parse_header) {
                    Some((OP_CONNECT, sock)) => break sock,
                    _ => std::thread::yield_now(),
                }
            };
            events(&stack, &[(sock, answer, WHY_REFUSED, &[])]);
            let expected = if answer == EV_CONNECTED {
                Ok(0)
            } else {
                Err(LxError::ECONNREFUSED)
            };
            assert_eq!(waiter.join().unwrap(), expected);
            if answer == EV_FAILED {
                assert_eq!(Socket::take_so_error(&*s), 0, "the connect took it");
            }
        }
    }

    /// A `struct timeval`, as `setsockopt` is given it.
    fn timeval(sec: i64, usec: i64) -> [u8; 16] {
        let mut tv = [0u8; 16];
        tv[..8].copy_from_slice(&sec.to_ne_bytes());
        tv[8..].copy_from_slice(&usec.to_ne_bytes());
        tv
    }

    /// `s` waits from now on, for as long as its timeouts say.
    fn waits(s: &ServedTcpSocket) {
        FileLike::set_flags(s, OpenFlags::empty()).unwrap();
    }

    /// What `call` answered and how long it took.
    fn timed<T>(call: impl FnOnce() -> T) -> (T, core::time::Duration) {
        let before = kernel_hal::timer::timer_now();
        let answer = call();
        (answer, kernel_hal::timer::timer_now() - before)
    }

    const SOL_SOCKET: usize = 1;
    const SO_RCVTIMEO: usize = 20;
    const SO_SNDTIMEO: usize = 21;
    const SHORT: core::time::Duration = core::time::Duration::from_millis(30);

    #[test]
    fn so_sndbuf_and_so_rcvbuf_are_kept_doubled_as_linux_keeps_them() {
        // tcp/blocking/blocking-write.pkt: 21000 is 42000 back.
        let mut opts = TcpOpts::default();
        assert_eq!(
            opts.buffers(),
            (131_072, 16_384),
            "tcp_rmem[1], tcp_wmem[1]"
        );
        assert_eq!(opts.set_buf(7, &21000i32.to_ne_bytes()), Some(Ok(0)));
        assert_eq!(opts.buffers().1, 42_000);
        assert_eq!(opts.set_buf(8, &1i32.to_ne_bytes()), Some(Ok(0)));
        assert_eq!(opts.buffers().0, 2304, "SOCK_MIN_RCVBUF");
        // Past `rmem_max` it is `rmem_max`, unless forced.
        opts.set_buf(8, &i32::MAX.to_ne_bytes());
        assert_eq!(opts.buffers().0, 2 * 212_992);
        opts.set_buf(33, &1_000_000i32.to_ne_bytes());
        assert_eq!(opts.buffers().0, 2_000_000);
        assert_eq!(opts.set_buf(7, &[1, 0]), Some(Err(LxError::EINVAL)));
        assert_eq!(opts.set_buf(9, &1i32.to_ne_bytes()), None);
    }

    #[test]
    fn tcp_info_is_what_the_stack_last_said_and_maxseg_its_mss() {
        let _lock = LOCK.lock();
        let stack = stack();
        // Before any connection: of a socket that has none.
        let fresh = ServedTcpSocket::new(stack.link.clone(), false).unwrap();
        let none = Socket::tcp_getsockopt(&fresh, 11).unwrap().unwrap();
        assert_eq!((none.len(), none[0]), (248, 7), "TCP_CLOSE");
        assert_eq!(
            Socket::tcp_getsockopt(&fresh, 2),
            Some(Ok(536u32.to_ne_bytes().to_vec()))
        );
        assert_eq!(
            Socket::tcp_getsockopt(&fresh, 26),
            Some(Ok(Vec::new())),
            "TCP_CC_INFO"
        );
        assert_eq!(Socket::tcp_getsockopt(&fresh, 99), None);

        let (s, sock) = connected(&stack, 1000);
        let mut info = vec![0u8; 248];
        info[0] = 1; // TCP_ESTABLISHED
        info[16..20].copy_from_slice(&1448u32.to_ne_bytes());
        events(&stack, &[(sock, EV_INFO, 0, &info)]);
        assert_eq!(Socket::tcp_getsockopt(&s, 11), Some(Ok(info.clone())));
        assert_eq!(
            Socket::tcp_getsockopt(&s, 2),
            Some(Ok(1448u32.to_ne_bytes().to_vec()))
        );
    }

    #[test]
    fn a_read_and_an_accept_wait_as_long_as_so_rcvtimeo_says() {
        let _lock = LOCK.lock();
        let stack = stack();
        let (s, sock) = connected(&stack, 1000);
        waits(&s);

        // Kept as it was set, and one that is no time is refused.
        assert_eq!(Socket::so_rcvtimeo(&s), [0u8; 16]);
        let tv = timeval(0, 30_000);
        assert_eq!(Socket::setsockopt(&s, SOL_SOCKET, SO_RCVTIMEO, &tv), Ok(0));
        assert_eq!(Socket::so_rcvtimeo(&s), tv);
        assert_eq!(Socket::so_sndtimeo(&s), [0u8; 16]);
        assert_eq!(
            Socket::setsockopt(&s, SOL_SOCKET, SO_RCVTIMEO, &timeval(0, 1_000_000)),
            Err(LxError::EDOM)
        );
        assert_eq!(
            Socket::setsockopt(&s, SOL_SOCKET, SO_RCVTIMEO, &tv[..8]),
            Err(LxError::EINVAL)
        );
        assert_eq!(Socket::so_rcvtimeo(&s), tv);
        // The options it keeps nowhere are answered as before.
        assert_eq!(
            Socket::setsockopt(&s, SOL_SOCKET, 9, &1u32.to_ne_bytes()),
            Ok(0)
        );
        assert_eq!(
            Socket::setsockopt(&s, SOL_SOCKET, 3, &1u32.to_ne_bytes()),
            Err(LxError::ENOPROTOOPT)
        );

        // Nothing comes: the read gives up when the time is over, and not
        // before. The same for a look.
        let mut buf = [0u8; 16];
        let (answer, took) = timed(|| read(&s, &mut buf));
        assert_eq!(answer, Err(LxError::EAGAIN));
        assert!(took >= SHORT, "gave up after {:?}", took);
        let (answer, took) = timed(|| peek(&s, &mut buf));
        assert_eq!(answer, Err(LxError::EAGAIN));
        assert!(took >= SHORT, "gave up after {:?}", took);
        // The connection is as it was: what comes later is read.
        events(&stack, &[(sock, EV_BYTES, 0, b"tarde")]);
        assert_eq!(read(&s, &mut buf), Ok(5));
        assert_eq!(&buf[..5], b"tarde");

        // A listener waits that long for a connection, and the one that
        // arrives has the listener's timeouts.
        let l = listener(&stack, any(8080));
        waits(&l);
        assert_eq!(Socket::setsockopt(&l, SOL_SOCKET, SO_RCVTIMEO, &tv), Ok(0));
        let (answer, took) = timed(|| accept(&l).err());
        assert_eq!(answer, Some(LxError::EAGAIN));
        assert!(took >= SHORT, "gave up after {:?}", took);
        let one = ACCEPTED_BIT | 1;
        events(
            &stack,
            &[(l.sock, EV_ACCEPTED, 500, &accepted_bytes(one, HOST, 40001))],
        );
        let (child, _) = accept(&l).unwrap();
        let child = child.downcast_arc::<ServedTcpSocket>().ok().unwrap();
        assert_eq!(Socket::so_rcvtimeo(&*child), tv);
        let (answer, took) = timed(|| read(&child, &mut buf));
        assert_eq!(answer, Err(LxError::EAGAIN));
        assert!(took >= SHORT, "gave up after {:?}", took);
    }

    #[test]
    fn a_connect_and_a_write_wait_as_long_as_so_sndtimeo_says() {
        let _lock = LOCK.lock();
        let stack = stack();
        let s = stream(&stack);
        waits(&s);
        let tv = timeval(0, 30_000);
        assert_eq!(Socket::setsockopt(&s, SOL_SOCKET, SO_SNDTIMEO, &tv), Ok(0));
        assert_eq!(Socket::so_sndtimeo(&s), tv);
        assert_eq!(Socket::so_rcvtimeo(&s), [0u8; 16]);

        // Nobody answers: the connect says it is under way when the time
        // is over, and one after it that it already was.
        let (answer, took) = timed(|| connect(&s, at(HOST, 80)));
        assert_eq!(answer, Err(LxError::EINPROGRESS));
        assert!(took >= SHORT, "gave up after {:?}", took);
        let (op, sock) = parse_header(&stack.told().unwrap()).unwrap();
        assert_eq!(op, OP_CONNECT);
        let (answer, took) = timed(|| connect(&s, at(HOST, 80)));
        assert_eq!(answer, Err(LxError::EALREADY));
        assert!(took >= SHORT, "gave up after {:?}", took);
        // The stack was asked once, and the connection is made when it
        // says so.
        assert_eq!(stack.told(), None);
        events(&stack, &[(sock, EV_CONNECTED, 4, &[])]);
        assert_eq!(connect(&s, at(HOST, 80)), Err(LxError::EISCONN));

        // The stack takes four bytes and no more: the wait for room, which
        // is what a write that blocks does next, ends with the time.
        assert_eq!(Socket::write(&s, b"abcdef", None), Ok(4));
        assert_eq!(Socket::write(&s, b"ef", None), Err(LxError::EAGAIN));
        let room = || async_std::task::block_on(FileLike::async_poll(&s, PollEvents::OUT));
        let (answer, took) = timed(room);
        assert_eq!(answer.err(), Some(LxError::EAGAIN));
        assert!(took >= SHORT, "gave up after {:?}", took);
        // And with room, it is there at once.
        events(&stack, &[(sock, EV_CREDIT, 8, &[])]);
        assert!(room().unwrap().write);
        assert_eq!(Socket::write(&s, b"ef", None), Ok(2));
    }

    /// A small piece that was read whole is the one the next bytes are
    /// queued in: a request and an answer, in turns, reserve nothing.
    #[test]
    fn a_small_piece_read_whole_is_kept_for_the_bytes_that_come_next() {
        let mut inner = Inner::new(Phase::Open);
        inner.queue(b"first words");
        let piece = inner.chunks[0].as_ptr();
        let mut buf = [0u8; 32];
        assert_eq!(inner.copy_out(&mut buf, true), 11);
        assert_eq!(&buf[..11], b"first words");
        assert_eq!(inner.queued, 0);

        inner.queue(b"the next");
        assert_eq!(inner.chunks[0].as_ptr(), piece);
        assert!(inner.spare.is_none());
        assert_eq!(inner.copy_out(&mut buf, true), 8);
        assert_eq!(&buf[..8], b"the next");
    }

    /// What does not fit in the spare piece gets one of its own, and the
    /// bytes come out as they went in whatever piece they were in.
    #[test]
    fn bytes_that_do_not_fit_in_the_spare_piece_get_their_own() {
        let mut inner = Inner::new(Phase::Open);
        inner.queue(b"ab");
        let mut buf = [0u8; 64];
        assert_eq!(inner.copy_out(&mut buf, true), 2);
        assert!(inner.spare.is_some());

        inner.queue(b"longer than two");
        inner.queue(b"cd");
        // Looked at, not taken: nothing is kept of a piece still queued.
        assert_eq!(inner.copy_out(&mut buf[..6], false), 6);
        assert_eq!(inner.copy_out(&mut buf[..6], true), 6);
        assert_eq!(&buf[..6], b"longer");
        assert_eq!(inner.copy_out(&mut buf, true), 11);
        assert_eq!(&buf[..11], b" than twocd");
        assert_eq!(inner.queued, 0);
        assert!(inner.chunks.is_empty());
    }

    /// A large piece is freed when it is read: an idle socket holds on to
    /// `SPARE_MAX` bytes at most.
    #[test]
    fn a_large_piece_is_not_kept_once_read() {
        let mut inner = Inner::new(Phase::Open);
        let big = vec![3u8; SPARE_MAX + 1];
        inner.queue(&big);
        let mut buf = vec![0u8; big.len()];
        assert_eq!(inner.copy_out(&mut buf, true), big.len());
        assert_eq!(buf, big);
        assert!(inner.spare.is_none());
    }
}
