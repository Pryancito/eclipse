//! What os-test (sortix) found a UDP socket said otherwise than Linux
//! 6.18 does: shutdown, a peer at everybody's address or at port 0, the
//! broadcast address, a disconnect and who a connected socket hears.

use super::*;

const LO: [u8; 4] = [127, 0, 0, 1];

fn connect(s: &ServedUdpSocket, addr: [u8; 4], port: u16) -> SysResult {
    async_std::task::block_on(Socket::connect(s, to(addr, port).unwrap()))
}

fn local(s: &ServedUdpSocket) -> IpEndpoint {
    ip(Socket::endpoint(s).unwrap())
}

fn hung_up(s: &ServedUdpSocket) -> bool {
    FileLike::poll(s, PollEvents::IN).unwrap().hangup
}

/// A socket bound to 127.0.0.1 at a port it was given.
fn bound(stack: &Stack) -> ServedUdpSocket {
    let s = stack.socket();
    Socket::bind(&s, Endpoint::Ip(at(LO, 0))).unwrap();
    s
}

#[test]
fn shut_both_ways_is_hung_up_and_sends_nothing() {
    let _g = LOCK.lock();
    let stack = stack();
    let a = stack.socket();
    connect(&a, LO, 65535).unwrap();
    assert_eq!(Socket::shutdown(&a, 1), Ok(0));
    assert!(!hung_up(&a), "one way is not hung up");
    assert_eq!(Socket::write(&a, b"x", None), Err(LxError::EPIPE));
    assert_eq!(Socket::write(&a, b"x", to(LO, 9)), Err(LxError::EPIPE));
    assert_eq!(Socket::shutdown(&a, 0), Ok(0));
    assert!(hung_up(&a));
    // A disconnect does not open it again.
    Socket::disconnect(&a).unwrap();
    assert_eq!(Socket::write(&a, b"x", to(LO, 9)), Err(LxError::EPIPE));
    // Nor does it need a peer: an unconnected one is told ENOTCONN and
    // is shut all the same (`inet_shutdown`).
    let b = stack.socket();
    assert_eq!(Socket::shutdown(&b, 2), Err(LxError::ENOTCONN));
    assert!(hung_up(&b));
    assert_eq!(Socket::write(&b, b"x", to(LO, 9)), Err(LxError::EPIPE));
}

#[test]
fn msg_dontwait_on_a_shut_empty_queue_is_eagain() {
    let _g = LOCK.lock();
    let stack = stack();
    let a = stack.socket();
    FileLike::set_flags(&a, OpenFlags::empty()).unwrap();
    stack.arrives(a.sock, HOST, 1, b"x");
    Socket::shutdown(&a, 0).unwrap_err();
    let flags = RecvFlags {
        dontwait: true,
        ..RecvFlags::from_msg_flags(0)
    };
    let mut buf = [0u8; 4];
    let read = |buf: &mut [u8]| async_std::task::block_on(Socket::recv_msg(&a, buf, flags)).0;
    assert_eq!(read(&mut buf), Ok(1));
    assert_eq!(read(&mut buf), Err(LxError::EAGAIN));
    // One that waits is told of the end.
    assert_eq!(recv(&a, &mut buf).0, Ok(0));
}

#[test]
fn no_destination_is_edestaddrreq_and_port_0_is_einval() {
    let _g = LOCK.lock();
    let stack = stack();
    let a = stack.socket();
    assert_eq!(Socket::write(&a, b"x", None), Err(LxError::EDESTADDRREQ));
    assert_eq!(Socket::write(&a, b"x", to(LO, 0)), Err(LxError::EINVAL));
}

#[test]
fn everybody_s_address_as_a_peer_is_this_machine() {
    let _g = LOCK.lock();
    let stack = stack();
    let server = bound(&stack);
    let a = stack.socket();
    connect(&a, [0; 4], port(&server)).unwrap();
    assert_eq!(
        ip(Socket::remote_endpoint(&a).unwrap()),
        at(LO, port(&server))
    );
    assert_eq!(local(&a).addr, IpAddress::Ipv4(Ipv4Address(LO)));
    // And as a destination.
    let b = stack.socket();
    assert_eq!(Socket::write(&b, b"y", to([0; 4], port(&server))), Ok(1));
    let mut buf = [0u8; 4];
    assert_eq!(recv(&server, &mut buf), (Ok(1), at(LO, port(&b))));
}

#[test]
fn a_peer_at_port_0_is_not_said_and_any_of_its_ports_is_heard() {
    let _g = LOCK.lock();
    let stack = stack();
    let a = bound(&stack);
    connect(&a, LO, 0).unwrap();
    assert!(
        Socket::remote_endpoint(&a).is_none(),
        "getpeername: ENOTCONN"
    );
    let b = bound(&stack);
    assert_eq!(
        Socket::write(&b, b"z", Some(Endpoint::Ip(local(&a)))),
        Ok(1)
    );
    let mut buf = [0u8; 4];
    assert_eq!(recv(&a, &mut buf), (Ok(1), at(LO, port(&b))));
}

#[test]
fn the_broadcast_address_needs_so_broadcast_and_is_an_address_of_its_own() {
    let _g = LOCK.lock();
    let stack = stack();
    let a = stack.socket();
    assert_eq!(connect(&a, [255; 4], 1), Err(LxError::EACCES));
    assert_eq!(
        Socket::write(&a, b"x", to([255; 4], 1)),
        Err(LxError::EACCES)
    );
    let on = 1i32.to_ne_bytes();
    Socket::setsockopt(&a, 1, 6, &on).unwrap(); // SOL_SOCKET, SO_BROADCAST
    assert_eq!(connect(&a, [255; 4], 1), Ok(0));

    // Bound there, it says so, and 127.0.0.1 at its port is another's.
    let b = stack.socket();
    Socket::bind(&b, Endpoint::Ip(at([255; 4], 0))).unwrap();
    assert_eq!(local(&b).addr, IpAddress::Ipv4(Ipv4Address::BROADCAST));
    let c = stack.socket();
    assert_eq!(Socket::bind(&c, Endpoint::Ip(at(LO, port(&b)))), Ok(0));
    let d = stack.socket();
    let everybody = Socket::bind(&d, any(port(&b)));
    assert_eq!(everybody, Err(LxError::EADDRINUSE));
}

#[test]
fn a_disconnect_lets_go_of_a_port_it_was_given() {
    let _g = LOCK.lock();
    let stack = stack();
    let a = stack.socket();
    connect(&a, LO, 65535).unwrap();
    assert_ne!(port(&a), 0);
    assert_eq!(local(&a).addr, IpAddress::Ipv4(Ipv4Address(LO)));
    Socket::disconnect(&a).unwrap();
    assert_eq!(local(&a), at([0; 4], 0));
    // So it can be bound again.
    assert_eq!(Socket::bind(&a, Endpoint::Ip(at(LO, 0))), Ok(0));
    // One asked for by number is kept.
    let b = stack.socket();
    Socket::bind(&b, any(4000)).unwrap();
    connect(&b, LO, 65535).unwrap();
    Socket::disconnect(&b).unwrap();
    assert_eq!(local(&b), at([0; 4], 4000));
    assert_eq!(Socket::bind(&b, any(0)), Err(LxError::EINVAL));
}

#[test]
fn speaking_from_127_0_0_1_reaches_nothing_off_the_machine() {
    let _g = LOCK.lock();
    let stack = stack();
    let a = stack.socket();
    connect(&a, LO, 65535).unwrap();
    assert_eq!(connect(&a, HOST, 53), Err(LxError::EINVAL));
}

#[test]
fn a_connected_socket_hears_its_peer_alone_and_keeps_what_came_before() {
    let _g = LOCK.lock();
    let stack = stack();
    let (a, peer, other) = (bound(&stack), bound(&stack), bound(&stack));
    let mut buf = [0u8; 4];
    // What came before the connect stays.
    Socket::write(&other, b"y", Some(Endpoint::Ip(local(&a)))).unwrap();
    connect(&a, LO, port(&peer)).unwrap();
    // And what comes after from another is not heard at all.
    Socket::write(&other, b"w", Some(Endpoint::Ip(local(&a)))).unwrap();
    Socket::write(&peer, b"x", Some(Endpoint::Ip(local(&a)))).unwrap();
    assert_eq!(recv(&a, &mut buf), (Ok(1), at(LO, port(&other))));
    assert_eq!(&buf[..1], b"y");
    assert_eq!(recv(&a, &mut buf), (Ok(1), at(LO, port(&peer))));
    assert_eq!(&buf[..1], b"x");
    assert_eq!(recv(&a, &mut buf).0, Err(LxError::EAGAIN));
    assert!(!readable(&a));
}

#[test]
fn a_connect_off_the_machine_speaks_from_the_card_until_a_disconnect() {
    let _g = LOCK.lock();
    let stack = stack();
    let server = bound(&stack);
    let a = stack.socket();
    connect(&a, HOST, 53).unwrap();
    assert_eq!(local(&a).addr, IpAddress::Ipv4(Ipv4Address(STACK_ADDR)));
    // Back to this machine, it still speaks from the card's address.
    connect(&a, LO, port(&server)).unwrap();
    assert_eq!(local(&a).addr, IpAddress::Ipv4(Ipv4Address(STACK_ADDR)));
    Socket::write(&a, b"x", None).unwrap();
    let mut buf = [0u8; 4];
    assert_eq!(recv(&server, &mut buf), (Ok(1), at(STACK_ADDR, port(&a))));
    Socket::disconnect(&a).unwrap();
    assert_eq!(local(&a), at([0; 4], 0));
}
