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
            7, 0, 0, 0, 0, 0, 0, 0, 4, 0, 4, 0, 0, 0, 0, 0, b'h', b'o', b'l', b'a', // BYTES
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
    assert_eq!(connect(&s, at(HOST, 80)), Ok(0));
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
    // The stack is told the write found no room for all (`SOCK_NOSPACE`).
    assert_eq!(
        stack.told(),
        Some(sockopt_message(
            sock,
            SOL_TCP_LEVEL,
            own_opts::SOCKOPT_NOSPACE,
            1
        ))
    );
    // Full: not writable, and the write says to wait.
    assert!(!status(&s).write);
    assert_eq!(Socket::write(&s, b"abcdef", None), Err(LxError::EAGAIN));
    assert_eq!(stack.told(), None);

    events(&stack, &[(sock, EV_CREDIT, 4, &[])]);
    assert!(status(&s).write);
    assert_eq!(Socket::write(&s, b"abcdef", None), Ok(4));
    assert_eq!(stack.told(), Some(write_message(sock, b"abcd")));

    // However much the stack takes, a WRITE is one channel message: a
    // write the room holds goes in as many as it needs, all at once
    // (liburing's vec-regbuf sends 81997 bytes without waiting).
    events(&stack, &[(sock, EV_CREDIT, 200_000, &[])]);
    let big = vec![7u8; 100_000];
    assert_eq!(Socket::write(&s, &big, None), Ok(100_000));
    assert_eq!(stack.told().unwrap().len(), 65536);
    assert_eq!(stack.told(), Some(write_message(sock, &big[WRITE_MAX..])));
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
    assert_eq!(connect(&c, at(here, 8090)), Err(LxError::EINPROGRESS));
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
    // for as long: the one nobody accepted is reset.
    drop(l);
    assert_eq!(stack.told(), Some(sockopt_message(two, 1, 13, 0)));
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
    assert_eq!(connect(&c, at(HERE, 8090)), Err(LxError::EINPROGRESS));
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
    assert_eq!(connect(&c, at(HERE, 8080)), Err(LxError::EINPROGRESS));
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
    assert_eq!(
        connect(&other, at([127, 0, 0, 53], 8080)),
        Err(LxError::EINPROGRESS)
    );
    let (s2, from) = accepted(&l);
    assert_eq!(from.addr, IpAddress::v4(127, 0, 0, 1));
    assert_eq!(
        ip(Socket::endpoint(&*s2).unwrap()),
        at([127, 0, 0, 53], 8080)
    );
    let own = stream(&stack);
    assert_eq!(
        connect(&own, at(STACK_ADDR, 8080)),
        Err(LxError::EINPROGRESS)
    );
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

/// `listen(fd, 0)` still holds one connection (`sk_acceptq_is_full`
/// is `>`, not `>=`); a connect past that is not answered, and stays
/// under way, until an accept makes room (liburing's connect.t).
#[test]
fn a_full_queue_leaves_a_connect_of_this_machine_under_way() {
    let _lock = LOCK.lock();
    let stack = stack();
    let l = stream(&stack);
    assert_eq!(Socket::bind(&l, any(8085)), Ok(0));
    assert_eq!(Socket::listen_backlog(&l, 0), Ok(0));
    while stack.told().is_some() {}

    let first = stream(&stack);
    assert_eq!(connect(&first, at(HERE, 8085)), Err(LxError::EINPROGRESS));
    assert!(status(&first).write);
    let second = stream(&stack);
    assert_eq!(connect(&second, at(HERE, 8085)), Err(LxError::EINPROGRESS));
    assert!(!status(&second).write);
    assert_eq!(connect(&second, at(HERE, 8085)), Err(LxError::EALREADY));

    // The first is taken, and the second is let in.
    let (_s, from) = accepted(&l);
    assert_eq!(from, ip(Socket::endpoint(&first).unwrap()));
    assert!(status(&second).write);
    let (_s2, from) = accepted(&l);
    assert_eq!(from, ip(Socket::endpoint(&second).unwrap()));

    // One still waiting when the listener goes is refused.
    let third = stream(&stack);
    let fourth = stream(&stack);
    assert_eq!(connect(&third, at(HERE, 8085)), Err(LxError::EINPROGRESS));
    assert_eq!(connect(&fourth, at(HERE, 8085)), Err(LxError::EINPROGRESS));
    assert!(!status(&fourth).write);
    drop(l);
    assert_eq!(connect(&fourth, at(HERE, 8085)), Err(LxError::ECONNREFUSED));
}

/// What two joined sockets write is what `lo` shows: a packet for
/// each write, of what was written and the headers a segment has.
#[test]
fn what_joined_sockets_write_is_counted_on_lo() {
    use zcore_drivers::net::loopback::local_counted;
    let stack = stack();
    let l = listener(&stack, any(8081));
    let c = stream(&stack);
    assert_eq!(connect(&c, at(HERE, 8081)), Err(LxError::EINPROGRESS));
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
    assert_eq!(connect(&c, at(HERE, 8080)), Err(LxError::EINPROGRESS));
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
    // As much as Linux lets a connection on `lo` hold, autotuned.
    assert_eq!(written, JOINED_WINDOW);
    assert!(!status(&c).write);

    // Reading less than half a window gives no room back yet; past
    // half, all that was read.
    let mut buf = alloc::vec![0u8; JOINED_WINDOW / 2 - 1];
    assert_eq!(read(&s, &mut buf), Ok(buf.len()));
    assert!(buf.iter().all(|&b| b == 7));
    assert!(!status(&c).write);
    assert_eq!(read(&s, &mut buf[..1]), Ok(1));
    assert!(status(&c).write);
    let mut again = 0;
    while let Ok(n) = Socket::write(&c, &chunk, None) {
        again += n;
    }
    assert_eq!(again, JOINED_WINDOW / 2);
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
    assert_eq!(connect(&c, at(HERE, 8080)), Err(LxError::EINPROGRESS));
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
    assert_eq!(connect(&c, at(HERE, 8080)), Err(LxError::EINPROGRESS));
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
    assert_eq!(connect(&c, at(HERE, 8080)), Err(LxError::EINPROGRESS));
    assert_eq!(Socket::write(&c, b"prisa", None), Ok(5));
    drop(c);
    let (s, _) = accepted(&l);
    assert_eq!(read(&s, &mut buf), Ok(5));
    assert_eq!(read(&s, &mut buf), Ok(0));
    drop(s);

    // And one nobody accepted when the listener closes: the end, for
    // who made it.
    let c = stream(&stack);
    assert_eq!(connect(&c, at(HERE, 8080)), Err(LxError::EINPROGRESS));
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
    assert_eq!(connect(&c, at(HERE, 8080)), Err(LxError::EINPROGRESS));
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

    // `::1` is this machine too, and is said so.
    let c6 = stream6();
    assert_eq!(connect(&c6, at6("::1", 8080)), Err(LxError::EINPROGRESS));
    assert_eq!(ip(Socket::remote_endpoint(&c6).unwrap()), at6("::1", 8080));
    let (_s6, from) = accepted(&l);
    assert_eq!(from, at6("::1", from.port));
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
    assert_eq!(connect(&c, at6("fec0::7", 8080)), Err(LxError::EINPROGRESS));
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
    assert_eq!(connect(&c6, at6("::1", 8080)), Err(LxError::EINPROGRESS));
    let (s6, from) = accepted(&l6);
    assert_eq!(from, at6("::1", from.port));
    assert_eq!(ip(Socket::endpoint(&*s6).unwrap()), at6("::1", 8080));
    assert_eq!(accept(&l4).err(), Some(LxError::EAGAIN));
    let c4 = stream(&stack);
    assert_eq!(connect(&c4, at(HERE, 8080)), Err(LxError::EINPROGRESS));
    assert_eq!(accepted(&l4).1.addr, at(HERE, 0).addr);
    assert_eq!(accept(&l6).err(), Some(LxError::EAGAIN));
    // And at an address of the card's own.
    let c = stream6();
    assert_eq!(connect(&c, at6("fec0::7", 8080)), Err(LxError::EINPROGRESS));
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
    assert_eq!(connect(&c, at(HERE, 8080)), Err(LxError::EINPROGRESS));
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
    assert_eq!(connect(&b, at(HERE, 8080)), Err(LxError::EINPROGRESS));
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
    // after is queued and read as Linux does
    // (`shutdown/shutdown-rd-wr-close.pkt`).
    let (s, sock) = connected(&stack, 100);
    events(&stack, &[(sock, EV_BYTES, 0, b"antes")]);
    assert_eq!(Socket::shutdown(&s, 0), Ok(0));
    assert_eq!(stack.told(), None);
    assert_eq!(read(&s, &mut buf), Ok(5));
    assert_eq!(read(&s, &mut buf), Ok(0));
    events(&stack, &[(sock, EV_BYTES, 0, b"despues")]);
    assert_eq!(FileLike::readable_bytes(&s), Some(7));
    assert_eq!(read(&s, &mut buf), Ok(7));
    assert_eq!(read(&s, &mut buf), Ok(0));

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
    assert_eq!(stack.told(), Some(sockopt_message(waiting, 1, 13, 0)));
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
    assert_eq!(connect(&c, at(HERE, 8081)), Err(LxError::EINPROGRESS));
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
    assert_eq!(connect(&fresh, at(HERE, 8080)), Err(LxError::EINPROGRESS));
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
fn a_joined_write_bigger_than_a_message_goes_in_whole() {
    let _lock = LOCK.lock();
    let stack = stack();
    let l = listener(&stack, any(8081));
    let c = stream(&stack);
    assert_eq!(connect(&c, at(HERE, 8081)), Err(LxError::EINPROGRESS));
    let (s, _) = accepted(&l);
    // liburing's vec-regbuf: 81997 bytes sent without waiting.
    let data: Vec<u8> = (0..81997u32).map(|i| i as u8).collect();
    assert_eq!(Socket::write(&c, &data, None), Ok(data.len()));
    let mut buf = alloc::vec![0u8; data.len()];
    let mut got = 0;
    while got < buf.len() {
        got += read(&s, &mut buf[got..]).unwrap();
    }
    assert_eq!(buf, data);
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
    assert_eq!(connect(&c, at(HERE, 8080)), Err(LxError::EINPROGRESS));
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
    assert_eq!(connect(&c, at(HERE, 8080)), Err(LxError::EINPROGRESS));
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

/// `SIOCOUTQ`: what was written and the stack has not given back as
/// credit (acknowledged); of a connection within this machine, none.
#[test]
fn the_out_queue_is_what_the_stack_has_not_given_back() {
    let _lock = LOCK.lock();
    let stack = stack();
    let (s, sock) = connected(&stack, 1000);
    assert_eq!(s.unsent(), 0);
    assert_eq!(Socket::write(&s, &[7u8; 300], None), Ok(300));
    assert_eq!(s.unsent(), 300);
    events(&stack, &[(sock, EV_CREDIT, 200, &[])]);
    assert_eq!(s.unsent(), 100);
    events(&stack, &[(sock, EV_CREDIT, 500, &[])]);
    assert_eq!(s.unsent(), 0);

    let l = listener(&stack, any(8086));
    let c = stream(&stack);
    assert_eq!(connect(&c, at(HERE, 8086)), Err(LxError::EINPROGRESS));
    let (_a, _) = accepted(&l);
    assert_eq!(Socket::write(&c, b"hola", None), Ok(4));
    assert_eq!(c.unsent(), 0);
    assert_eq!(l.unsent(), 0);
}

/// `SO_SNDBUF` on a connection within this machine: what goes before
/// `EAGAIN` is that, doubled, and a receive window of `tcp_rmem[1]`
/// (liburing's recvsend_bundle "test d"); reading gives back no more.
#[test]
fn a_send_buffer_set_bounds_what_waits_unread_on_this_machine() {
    let _lock = LOCK.lock();
    let stack = stack();
    let l = listener(&stack, any(8087));
    let c = stream(&stack);
    assert_eq!(connect(&c, at(HERE, 8087)), Err(LxError::EINPROGRESS));
    let (s, _) = accepted(&l);
    assert_eq!(Socket::write(&c, &[1u8; 1000], None), Ok(1000));
    assert_eq!(Socket::setsockopt(&c, 1, 7, &int(128 * 1024)), Ok(0));
    let chunk = [2u8; 128];
    let mut total = 1000;
    while let Ok(n) = Socket::write(&c, &chunk, None) {
        total += n;
    }
    assert_eq!(total, 256 * 1024 + 128 * 1024);
    let mut buf = alloc::vec![0u8; 512 * 1024];
    assert_eq!(read(&s, &mut buf), Ok(total));
    let mut again = 0;
    while let Ok(n) = Socket::write(&c, &chunk, None) {
        again += n;
    }
    assert_eq!(again, total);
}

/// `TCP_USER_TIMEOUT` reads back what was set (liburing's
/// socket-getsetsock-cmd.t), and a negative one is refused.
#[test]
fn the_user_timeout_reads_back_as_set() {
    let _lock = LOCK.lock();
    let stack = stack();
    let (s, _) = connected(&stack, 1000);
    assert_eq!(
        Socket::tcp_getsockopt(&s, 18),
        Some(Ok(0u32.to_ne_bytes().to_vec()))
    );
    assert_eq!(Socket::setsockopt(&s, 6, 18, &int(5000)), Ok(0));
    assert_eq!(
        Socket::tcp_getsockopt(&s, 18),
        Some(Ok(5000u32.to_ne_bytes().to_vec()))
    );
    assert_eq!(
        Socket::setsockopt(&s, 6, 18, &int(-1)),
        Err(LxError::EINVAL)
    );
}

#[test]
fn tcp_info_is_what_the_stack_last_said_and_maxseg_its_mss() {
    let _lock = LOCK.lock();
    let stack = stack();
    // Before any connection: of a socket that has none.
    let fresh = ServedTcpSocket::new(stack.link.clone(), false).unwrap();
    let none = Socket::tcp_getsockopt(&fresh, 11).unwrap().unwrap();
    assert_eq!((none.len(), none[0]), (280, 7), "TCP_CLOSE");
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
    let mut info = vec![0u8; 280];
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
    assert_eq!(connect(&s, at(HOST, 80)), Ok(0));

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

#[test]
fn a_connect_to_af_unspec_resets_the_connection_and_leaves_a_new_socket() {
    let _lock = LOCK.lock();
    let stack = stack();
    let (s, sock) = connected(&stack, 1000);
    let port = ip(Socket::endpoint(&s).unwrap()).port;
    assert_eq!(Socket::disconnect(&s), Ok(0));
    assert_eq!(stack.told(), Some(sockopt_message(sock, 1, 13, 0)));
    assert_eq!(stack.told(), Some(close_message(sock)));
    assert_eq!(stack.told(), None);
    assert!(Socket::remote_endpoint(&s).is_none());
    // Its port was the connect's: free again.
    let other = stream(&stack);
    assert_eq!(Socket::bind(&other, any(port)), Ok(0));
    drop(other);
    while stack.told().is_some() {}
    // And it connects again, as a new socket would.
    assert_eq!(connect(&s, at(HOST, 80)), Err(LxError::EINPROGRESS));
    let (op, again) = parse_header(&stack.told().unwrap()).unwrap();
    assert_eq!((op, again), (OP_CONNECT, sock));
    events(&stack, &[(sock, EV_CONNECTED, 1000, &[])]);
    assert_eq!(connect(&s, at(HOST, 80)), Ok(0));

    // A port bind asked for by number stays.
    let b = stream(&stack);
    assert_eq!(Socket::bind(&b, any(40123)), Ok(0));
    assert_eq!(connect(&b, at(HOST, 80)), Err(LxError::EINPROGRESS));
    let (_, bs) = parse_header(&stack.told().unwrap()).unwrap();
    events(&stack, &[(bs, EV_CONNECTED, 1000, &[])]);
    assert_eq!(Socket::disconnect(&b), Ok(0));
    assert_eq!(ip(Socket::endpoint(&b).unwrap()).port, 40123);
    // A new socket has nothing to disconnect.
    assert_eq!(Socket::disconnect(&stream(&stack)), Ok(0));
}

#[test]
fn a_connect_to_any_address_is_to_this_machine() {
    let _lock = LOCK.lock();
    let stack = stack();
    let l = listener(&stack, any(8080));
    let c = stream(&stack);
    assert_eq!(
        connect(&c, at([0, 0, 0, 0], 8080)),
        Err(LxError::EINPROGRESS)
    );
    let (s, _) = accepted(&l);
    assert_eq!(ip(Socket::remote_endpoint(&c).unwrap()), at(HERE, 8080));
    // The connect that finds it made is done; the next is told so.
    assert_eq!(connect(&c, at([0, 0, 0, 0], 8080)), Ok(0));
    assert_eq!(connect(&c, at([0, 0, 0, 0], 8080)), Err(LxError::EISCONN));
    drop((c, s, l));
}

#[test]
fn a_socket_of_ipv6_said_to_be_at_the_loopback_says_so() {
    let _lock = LOCK.lock();
    let stack = stack();
    let six = |port| IpEndpoint::new(IpAddress::Ipv6(Ipv6Address::LOOPBACK), port);
    let l = ServedTcpSocket::new(stack.link.clone(), true).unwrap();
    FileLike::set_flags(&l, OpenFlags::NON_BLOCK).unwrap();
    assert_eq!(Socket::bind(&l, Endpoint::Ip(six(1024))), Ok(0));
    assert_eq!(ip(Socket::endpoint(&l).unwrap()), six(1024));
    assert_eq!(Socket::listen(&l), Ok(0));
    let c = ServedTcpSocket::new(stack.link.clone(), true).unwrap();
    FileLike::set_flags(&c, OpenFlags::NON_BLOCK).unwrap();
    assert_eq!(connect(&c, six(1024)), Err(LxError::EINPROGRESS));
    assert_eq!(ip(Socket::remote_endpoint(&c).unwrap()), six(1024));
    assert_eq!(ip(Socket::endpoint(&c).unwrap()).addr, six(0).addr);
    let (s, from) = accepted(&l);
    assert_eq!(from.addr, six(0).addr);
    assert_eq!(ip(Socket::endpoint(&*s).unwrap()), six(1024));
}

/// An IPv6 address of a card that is not the stack's first (a TUN card a
/// program made, as packetdrill's) is the machine's too: a socket binds
/// to it (`inet6_bind` looks at every interface).
#[test]
fn an_ipv6_socket_binds_to_another_cards_address() {
    let _lock = LOCK.lock();
    let stack = stack();
    let six = |addr: &str| match at6(addr, 0).addr {
        IpAddress::Ipv6(addr) => addr,
        _ => unreachable!(),
    };
    let other = Ipv6Cidr::new(six("fd::1"), 48);
    let mut said = six_message(None, &[other]);
    said[8..16].copy_from_slice(&2u64.to_le_bytes());
    stack.say(said);
    let s = ServedTcpSocket::new(stack.link.clone(), true).unwrap();
    assert_eq!(Socket::bind(&s, Endpoint::Ip(at6("fd::1", 8080))), Ok(0));
    let s = ServedTcpSocket::new(stack.link.clone(), true).unwrap();
    assert_eq!(
        Socket::bind(&s, Endpoint::Ip(at6("fd::2", 8080))),
        Err(LxError::EADDRNOTAVAIL)
    );
}
