use super::*;
use async_std::task::block_on;
use zcore_drivers::wire::Ipv4Address;

fn lo(port: u16) -> Endpoint {
    Endpoint::Ip(IpEndpoint::new(
        IpAddress::Ipv4(Ipv4Address::new(127, 0, 0, 1)),
        port,
    ))
}

fn v4(a: [u8; 4], port: u16) -> Endpoint {
    Endpoint::Ip(IpEndpoint::new(
        IpAddress::Ipv4(Ipv4Address::new(a[0], a[1], a[2], a[3])),
        port,
    ))
}

fn sock() -> Arc<RdsSocket> {
    create(SocketType::SOCK_SEQPACKET, 0).unwrap()
}

fn port_of(s: &RdsSocket) -> u16 {
    match s.endpoint() {
        Some(Endpoint::Ip(ip)) => ip.port,
        _ => unreachable!(),
    }
}

/// `rds_create`: SEQPACKET of protocol 0, nothing else.
#[test]
fn only_seqpacket_of_protocol_zero_is_made() {
    assert!(create(SocketType::SOCK_SEQPACKET, 0).is_ok());
    for (t, p) in [
        (SocketType::SOCK_DGRAM, 0),
        (SocketType::SOCK_STREAM, 0),
        (SocketType::SOCK_SEQPACKET, 6),
    ] {
        assert_eq!(create(t, p).err(), Some(LxError::ESOCKTNOSUPPORT));
    }
}

/// `rds_bind`: no wildcard, broadcast or multicast; only an address of the
/// machine; no second bind; a taken port is taken.
#[test]
fn bind_takes_a_local_unicast_address_once() {
    let s = sock();
    assert_eq!(s.bind(v4([0, 0, 0, 0], 4000)), Err(LxError::EINVAL));
    assert_eq!(s.bind(v4([255, 255, 255, 255], 4000)), Err(LxError::EINVAL));
    assert_eq!(s.bind(v4([224, 0, 0, 1], 4000)), Err(LxError::EINVAL));
    assert_eq!(
        s.bind(v4([192, 0, 2, 1], 4000)),
        Err(LxError::EADDRNOTAVAIL)
    );
    assert_eq!(s.bind(lo(0)), Ok(0));
    let port = port_of(&s);
    assert!(port >= 2);
    assert_eq!(s.bind(lo(0)), Err(LxError::EINVAL));
    let t = sock();
    assert_eq!(t.bind(lo(port)), Err(LxError::EADDRINUSE));
    drop(s);
    // Gone with its socket.
    assert_eq!(t.bind(lo(port)), Ok(0));
}

/// recvmsg03's exchange: a message from one bound socket to another, with
/// the sender's address, whole, in order.
#[test]
fn a_message_reaches_the_socket_bound_there_with_its_sender() {
    let (a, b) = (sock(), sock());
    a.bind(lo(0)).unwrap();
    b.bind(lo(0)).unwrap();
    let (pa, pb) = (port_of(&a), port_of(&b));
    assert_eq!(Socket::write(&*a, b"hello", Some(lo(pb))), Ok(5));
    assert_eq!(Socket::write(&*a, b"world!", Some(lo(pb))), Ok(6));
    assert!(b.readable());
    let mut buf = [0u8; 16];
    let (n, from) = block_on(b.peek(&mut buf));
    assert_eq!(n, Ok(5));
    let (n, from2) = block_on(Socket::read(&*b, &mut buf));
    assert_eq!((n, &buf[..5]), (Ok(5), &b"hello"[..]));
    for f in [from, from2] {
        match f {
            Endpoint::Ip(ip) => assert_eq!(ip.port, pa),
            _ => panic!(),
        }
    }
    // A short buffer: what fits, and `MSG_TRUNC`.
    let (n, _) = block_on(Socket::read(&*b, &mut buf[..3]));
    assert_eq!(n, Ok(3));
    assert_eq!(b.take_msg_flags(), MSG_TRUNC);
    assert!(!b.readable());
}

/// `rds_sendmsg`'s order of refusals once the bytes are in.
#[test]
fn a_send_needs_a_bound_socket_a_destination_and_a_size_that_fits() {
    let a = sock();
    assert_eq!(
        Socket::write(&*a, b"x", Some(lo(4000))),
        Err(LxError::ENOTCONN)
    );
    a.bind(lo(0)).unwrap();
    assert_eq!(Socket::write(&*a, b"x", None), Err(LxError::ENOTCONN));
    assert_eq!(
        Socket::write(&*a, b"x", Some(v4([0, 0, 0, 0], 1))),
        Err(LxError::EINVAL)
    );
    let big = alloc::vec![0u8; MEM_HALF + 1];
    assert_eq!(
        Socket::write(&*a, &big, Some(lo(4000))),
        Err(LxError::EMSGSIZE)
    );
    assert_eq!(
        Socket::write(&*a, b"x", Some(v4([192, 0, 2, 1], 4000))),
        Err(LxError::ENETUNREACH)
    );
    // Nobody at the port: taken, and dropped.
    let nobody = port_of(&a).wrapping_add(1);
    assert_eq!(Socket::write(&*a, b"x", Some(lo(nobody))), Ok(1));
    // `connect` gives the default destination.
    let b = sock();
    b.bind(lo(0)).unwrap();
    block_on(a.connect(lo(port_of(&b)))).unwrap();
    assert_eq!(FileLike::write(&*a, b"to b"), Ok(4));
    assert!(b.readable());
}

const MEM_HALF: usize = crate::net::MEM_DEFAULT / 2;

/// Congestion is the bound: a receiver past half its `SO_RCVBUF` takes no
/// more until it reads, the sender is told `ENOBUFS` when it may not wait,
/// and what the queue holds stays under the limit plus one message.
#[test]
fn a_receiver_that_does_not_read_holds_half_its_buffer_and_one_message() {
    let (a, b) = (sock(), sock());
    a.bind(lo(0)).unwrap();
    b.bind(lo(0)).unwrap();
    // SO_RCVBUF 4096 -> sk_rcvbuf 8192, congested past 4096.
    b.setsockopt(1, 8, &4096i32.to_ne_bytes()).unwrap();
    let to = Some(lo(port_of(&b)));
    let msg = [7u8; 1000];
    let mut sent = 0;
    loop {
        match Socket::write(&*a, &msg, to.clone()) {
            Ok(_) => sent += 1,
            Err(e) => {
                assert_eq!(e, LxError::EAGAIN);
                assert_eq!(a.send_full_errno(), LxError::ENOBUFS);
                break;
            }
        }
        assert!(sent < 100, "never congested");
    }
    assert_eq!(sent, 5);
    assert!(b.inner.bytes.load(Ordering::Relaxed) <= 4096 + msg.len());
    // The wait for room ends once the receiver reads.
    let mut buf = [0u8; 1000];
    block_on(Socket::read(&*b, &mut buf)).0.unwrap();
    assert_eq!(block_on(a.wait_send_room(1000)), Some(Ok(())));
    assert_eq!(Socket::write(&*a, &msg, to), Ok(1000));
}

/// What io_uring04 drives: zerocopy is accepted with its cookie, and the
/// control messages of a transport with RDMA are not.
#[test]
fn zerocopy_is_asked_for_and_rdma_is_refused() {
    let a = sock();
    let cookie = alloc::vec![(
        SOL_RDS as i32,
        RDS_CMSG_ZCOPY_COOKIE,
        5u32.to_ne_bytes().to_vec()
    )];
    // The cookie without SO_ZEROCOPY on.
    assert_eq!(a.send_control(MSG_ZEROCOPY, &cookie), Err(LxError::EINVAL));
    assert_eq!(a.setsockopt(1, SO_ZEROCOPY, &1i32.to_ne_bytes()), Ok(0));
    assert_eq!(a.send_control(MSG_ZEROCOPY | MSG_DONTWAIT, &cookie), Ok(0));
    // ... and without MSG_ZEROCOPY.
    assert_eq!(a.send_control(MSG_DONTWAIT, &cookie), Err(LxError::EINVAL));
    // Short.
    let short = alloc::vec![(SOL_RDS as i32, RDS_CMSG_ZCOPY_COOKIE, alloc::vec![0u8; 2])];
    assert_eq!(a.send_control(MSG_ZEROCOPY, &short), Err(LxError::EINVAL));
    let rdma = alloc::vec![(SOL_RDS as i32, 1, alloc::vec![0u8; 48])];
    assert_eq!(a.send_control(0, &rdma), Err(LxError::EOPNOTSUPP));
    let other_level = alloc::vec![(1, 99, alloc::vec![0u8; 4])];
    assert_eq!(a.send_control(0, &other_level), Ok(0));
    // MSG_NOSIGNAL and the rest are not RDS's.
    assert_eq!(a.send_control(0x4000, &[]), Err(LxError::EOPNOTSUPP));
}

/// `rds_set_transport` and its `getsockopt`.
#[test]
fn the_transport_is_tcp_once_and_only_tcp() {
    let a = sock();
    let get = |s: &RdsSocket| {
        i32::from_ne_bytes(
            s.getsockopt_own(SOL_RDS, SO_RDS_TRANSPORT)
                .unwrap()
                .try_into()
                .unwrap(),
        )
    };
    assert_eq!(get(&a), RDS_TRANS_NONE);
    assert_eq!(
        a.setsockopt(SOL_RDS, SO_RDS_TRANSPORT, &0i32.to_ne_bytes()),
        Err(LxError::ENOPROTOOPT)
    );
    assert_eq!(
        a.setsockopt(SOL_RDS, SO_RDS_TRANSPORT, &3i32.to_ne_bytes()),
        Err(LxError::EINVAL)
    );
    assert_eq!(
        a.setsockopt(SOL_RDS, SO_RDS_TRANSPORT, &[2u8]),
        Err(LxError::EINVAL)
    );
    assert_eq!(
        a.setsockopt(SOL_RDS, SO_RDS_TRANSPORT, &2i32.to_ne_bytes()),
        Ok(0)
    );
    assert_eq!(get(&a), RDS_TRANS_TCP);
    assert_eq!(
        a.setsockopt(SOL_RDS, SO_RDS_TRANSPORT, &2i32.to_ne_bytes()),
        Err(LxError::EOPNOTSUPP)
    );
    // A transport chosen refuses an address that is not the machine's.
    assert_eq!(a.bind(v4([192, 0, 2, 1], 1)), Err(LxError::ENOPROTOOPT));
    // Bound without one, the socket has TCP's.
    let b = sock();
    b.bind(lo(0)).unwrap();
    assert_eq!(get(&b), RDS_TRANS_TCP);
    assert_eq!(
        a.setsockopt(6, 1, &1i32.to_ne_bytes()),
        Err(LxError::ENOPROTOOPT)
    );
}

/// A queued message is charged to its sender's quota and given back when
/// it is read, or when the receiver goes.
#[test]
fn queued_messages_are_charged_to_the_sender_until_they_go() {
    let acct = crate::kmem::KmemAccount::with_limit(1 << 20);
    let (a, b) = (sock(), sock());
    a.bind(lo(0)).unwrap();
    b.bind(lo(0)).unwrap();
    let to = IpEndpoint::new(IpAddress::Ipv4(Ipv4Address::new(127, 0, 0, 1)), port_of(&b));
    let from = match a.endpoint() {
        Some(Endpoint::Ip(ip)) => ip,
        _ => unreachable!(),
    };
    let msg = [1u8; 300];
    let charge = crate::kmem::Charge::try_to(Some(acct.clone()), msg.len() + MSG_OVERHEAD).unwrap();
    {
        let receiver = b.find(&to).unwrap();
        let mut q = receiver.queue.lock();
        q.push_back(Msg {
            from,
            data: msg.to_vec(),
            _charge: charge,
        });
        receiver.bytes.fetch_add(msg.len(), Ordering::Relaxed);
        receiver.update(&q);
    }
    assert_eq!(acct.charged(), msg.len() + MSG_OVERHEAD);
    drop(b);
    assert_eq!(acct.charged(), 0);
}
