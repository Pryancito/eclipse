use super::*;

fn bound(path: &str, ty: SocketType) -> Arc<UnixSocketState> {
    let s = UnixSocketState::new();
    s.set_socket_type(ty);
    Socket::bind(&*s, Endpoint::Unix(path.into())).unwrap();
    UnixSocketState::register(path.into(), s.clone()).unwrap();
    s
}

fn dgram() -> Arc<UnixSocketState> {
    let s = UnixSocketState::new();
    s.set_socket_type(SocketType::SOCK_DGRAM);
    s
}

fn to(path: &str) -> Option<Endpoint> {
    Some(Endpoint::Unix(path.into()))
}

async fn read(at: &Arc<UnixSocketState>) -> Vec<u8> {
    let mut buf = vec![0u8; 64];
    let got = Socket::read(&**at, &mut buf).await.0.expect("read");
    buf.truncate(got);
    buf
}

#[async_std::test]
async fn two_senders_reach_one_bound_socket_by_address() {
    let rx = bound("/run/dgram-test-a", SocketType::SOCK_DGRAM);
    let (a, b) = (dgram(), dgram());
    assert_eq!(Socket::write(&*a, b"uno", to("/run/dgram-test-a")), Ok(3));
    assert_eq!(Socket::write(&*b, b"dos", to("/run/dgram-test-a")), Ok(3));
    assert_eq!(read(&rx).await, b"uno");
    assert_eq!(read(&rx).await, b"dos");
}

#[async_std::test]
async fn connect_names_the_destination_and_the_receiver_is_not_told() {
    let rx = bound("/run/dgram-test-b", SocketType::SOCK_DGRAM);
    let tx = dgram();
    tx.connect_dgram("/run/dgram-test-b").unwrap();
    // Connecting again is allowed: there is no EISCONN for datagrams.
    tx.connect_dgram("/run/dgram-test-b").unwrap();
    assert_eq!(Socket::write(&*tx, b"hola", None), Ok(4));
    assert!(rx.inner.lock().peer.is_none());
    assert_eq!(read(&rx).await, b"hola");
    // The sender going away is no EOF for a receiver that never had a
    // peer: its poll stays quiet.
    drop(tx);
    assert!(!Socket::poll(&*rx, PollEvents::IN).0);
}

#[test]
fn who_is_not_there_answers_as_linux() {
    let tx = dgram();
    assert_eq!(
        Socket::write(&*tx, b"x", to("/run/dgram-test-nobody")),
        Err(LxError::ENOENT)
    );
    assert_eq!(
        Socket::write(&*tx, b"x", to("\0dgram-test-nobody")),
        Err(LxError::ECONNREFUSED)
    );
    let _stream = bound("/run/dgram-test-c", SocketType::SOCK_STREAM);
    assert_eq!(
        Socket::write(&*tx, b"x", to("/run/dgram-test-c")),
        Err(LxError::EPROTOTYPE)
    );
    assert_eq!(
        tx.connect_dgram("/run/dgram-test-c"),
        Err(LxError::EPROTOTYPE)
    );
    // No address and no destination.
    assert_eq!(Socket::write(&*tx, b"x", None), Err(LxError::ENOTCONN));
}

#[test]
fn a_socket_connected_elsewhere_refuses_others() {
    let rx = bound("/run/dgram-test-d", SocketType::SOCK_DGRAM);
    let other = bound("/run/dgram-test-e", SocketType::SOCK_DGRAM);
    rx.connect_dgram("/run/dgram-test-e").unwrap();
    let tx = dgram();
    assert_eq!(
        Socket::write(&*tx, b"x", to("/run/dgram-test-d")),
        Err(LxError::EPERM)
    );
    // Its own peer may still send to it.
    other.connect_dgram("/run/dgram-test-d").unwrap();
    assert_eq!(Socket::write(&*other, b"x", None), Ok(1));
}

#[async_std::test]
async fn an_unconnected_datagram_socket_waits_to_read_instead_of_einval() {
    let rx = bound("/run/dgram-test-f", SocketType::SOCK_DGRAM);
    rx.inner.lock().flags |= OpenFlags::NON_BLOCK;
    let mut buf = [0u8; 8];
    assert_eq!(Socket::read(&*rx, &mut buf).await.0, Err(LxError::EAGAIN));
    // And it is writable: it sends by address.
    assert!(Socket::poll(&*rx, PollEvents::OUT).1);
}

#[test]
fn a_stream_refuses_an_address() {
    let s = UnixSocketState::new();
    assert_eq!(
        Socket::write(&*s, b"x", to("/run/dgram-test-g")),
        Err(LxError::EOPNOTSUPP)
    );
    let (a, b) = (UnixSocketState::new(), UnixSocketState::new());
    UnixSocketState::connect_pair(&a, &b);
    assert_eq!(
        Socket::write(&*a, b"x", to("/run/dgram-test-g")),
        Err(LxError::EISCONN)
    );
}

#[async_std::test]
async fn recvfrom_names_who_sent_each_datagram() {
    let rx = bound("/run/dgram-test-i", SocketType::SOCK_DGRAM);
    let a = bound("/run/dgram-test-j", SocketType::SOCK_DGRAM);
    let unnamed = dgram();
    Socket::write(&*a, b"1", to("/run/dgram-test-i")).unwrap();
    Socket::write(&*a, b"2", to("/run/dgram-test-i")).unwrap();
    Socket::write(&*unnamed, b"3", to("/run/dgram-test-i")).unwrap();
    Socket::write(&*a, b"4", to("/run/dgram-test-i")).unwrap();
    let mut buf = [0u8; 8];
    for (want, from) in [
        (b"1", "/run/dgram-test-j"),
        (b"2", "/run/dgram-test-j"),
        (b"3", ""),
        (b"4", "/run/dgram-test-j"),
    ] {
        let (got, who) = Socket::read(&*rx, &mut buf).await;
        assert_eq!(&buf[..got.unwrap()], want);
        assert!(
            matches!(who, Endpoint::Unix(ref p) if p == from),
            "{}",
            from
        );
    }
}

#[async_std::test]
async fn a_stream_end_names_its_peer() {
    let (a, b) = (UnixSocketState::new(), UnixSocketState::new());
    b.set_path("/run/dgram-test-server".into());
    UnixSocketState::connect_pair(&a, &b);
    Socket::write(&*b, b"hi", None).unwrap();
    let mut buf = [0u8; 8];
    let (_, who) = Socket::read(&*a, &mut buf).await;
    assert!(matches!(who, Endpoint::Unix(ref p) if p == "/run/dgram-test-server"));
}

#[async_std::test]
async fn a_full_target_holds_pollout_until_it_drains() {
    let rx = bound("/run/dgram-test-h", SocketType::SOCK_DGRAM);
    let tx = dgram();
    rx.make_roomy();
    tx.make_roomy();
    let big = vec![7u8; UNIX_STREAM_BUF_MAX - 8];
    assert_eq!(
        Socket::write(&*tx, &big, to("/run/dgram-test-h")),
        Ok(big.len())
    );
    assert_eq!(
        Socket::write(&*tx, &[1u8; 16], to("/run/dgram-test-h")),
        Err(LxError::EAGAIN)
    );
    assert!(!Socket::poll(&*tx, PollEvents::OUT).1);
    let mut buf = vec![0u8; big.len()];
    assert_eq!(Socket::read(&*rx, &mut buf).await.0, Ok(big.len()));
    assert!(Socket::poll(&*tx, PollEvents::OUT).1);
    assert_eq!(
        Socket::write(&*tx, &[1u8; 16], to("/run/dgram-test-h")),
        Ok(16)
    );
}

/// A read with nowhere to put the sender's name (`read(2)`, `recvfrom`
/// without `src_addr`) builds none, which on a stream saved a `String`
/// clone per read under the socket's lock. It still moves past the senders
/// of what it read, so the next read that asks names the right one.
#[async_std::test]
async fn a_nameless_read_builds_no_name_and_keeps_the_senders_in_step() {
    let nameless = RecvFlags {
        nameless: true,
        ..RecvFlags::NONE
    };
    let (a, b) = (UnixSocketState::new(), UnixSocketState::new());
    b.set_path("/run/dgram-test-nameless".into());
    UnixSocketState::connect_pair(&a, &b);
    Socket::write(&*b, b"hi", None).unwrap();
    let mut buf = [0u8; 8];
    let (n, who, _) = Socket::recv_msg(&*a, &mut buf, nameless).await;
    assert_eq!(n, Ok(2));
    assert!(matches!(who, Endpoint::Unix(ref p) if p.is_empty()));
    Socket::write(&*b, b"again", None).unwrap();
    assert_eq!(FileLike::read(&*a, &mut buf).await, Ok(5));

    let rx = bound("/run/dgram-test-k", SocketType::SOCK_DGRAM);
    let one = bound("/run/dgram-test-l", SocketType::SOCK_DGRAM);
    let two = bound("/run/dgram-test-m", SocketType::SOCK_DGRAM);
    Socket::write(&*one, b"1", to("/run/dgram-test-k")).unwrap();
    Socket::write(&*two, b"2", to("/run/dgram-test-k")).unwrap();
    let (n, who, _) = Socket::recv_msg(&*rx, &mut buf, nameless).await;
    assert_eq!(n, Ok(1));
    assert!(matches!(who, Endpoint::Unix(ref p) if p.is_empty()));
    let (n, who) = Socket::read(&*rx, &mut buf).await;
    assert_eq!(n, Ok(1));
    assert!(matches!(who, Endpoint::Unix(ref p) if p == "/run/dgram-test-m"));
}

fn name_of(ep: Option<Endpoint>) -> String {
    match ep {
        Some(Endpoint::Unix(name)) => name,
        _ => panic!("not a unix name"),
    }
}

/// A stream end bound after it connected (or after it was accepted) is
/// known to its peer by that name from then on: `getpeername` and the
/// sender `recvfrom` reports read the address when asked (gVisor
/// `BindAfterConnectSenderAddr`, `BindAfterAcceptSenderAddr`).
#[async_std::test]
async fn binding_after_connect_renames_the_end_to_its_peer() {
    let listener = UnixSocketState::new();
    listener
        .bind_path_at("/run/addr-test-l".into(), BindOwner::KERNEL, None)
        .unwrap();
    Socket::listen(&*listener).unwrap();
    let client = UnixSocketState::new();
    UnixSocketState::connect_stream(&client, "/run/addr-test-l")
        .await
        .unwrap();
    let (server, _) = Socket::accept(&*listener).await.unwrap();
    let server = server.downcast_arc::<UnixSocketState>().ok().unwrap();
    assert_eq!(name_of(Socket::remote_endpoint(&*server)), "");
    client
        .bind_path_at("/run/addr-test-c".into(), BindOwner::KERNEL, None)
        .unwrap();
    assert_eq!(
        name_of(Socket::remote_endpoint(&*server)),
        "/run/addr-test-c"
    );
    Socket::write(&*client, b"x", None).unwrap();
    let mut buf = [0u8; 4];
    let (got, from, _) = Socket::recv_msg(&*server, &mut buf, RecvFlags::NONE).await;
    assert_eq!(got, Ok(1));
    assert_eq!(name_of(Some(from)), "/run/addr-test-c");
}

/// An abstract name is looked up with its socket type: one of another
/// type is not found, `ECONNREFUSED`; a pathname of another type is
/// `EPROTOTYPE` (gVisor `ConnectWithWrongType`).
#[async_std::test]
async fn an_abstract_name_of_another_type_is_not_there() {
    for (name, want) in [
        ("\0addr-test-abs", LxError::ECONNREFUSED),
        ("/run/addr-test-path", LxError::EPROTOTYPE),
    ] {
        let listener = UnixSocketState::new();
        listener.set_socket_type(SocketType::SOCK_SEQPACKET);
        listener
            .bind_path_at(name.into(), BindOwner::KERNEL, None)
            .unwrap();
        Socket::listen(&*listener).unwrap();
        let client = UnixSocketState::new();
        assert_eq!(
            UnixSocketState::connect_stream(&client, name).await,
            Err(want)
        );
    }
}

/// A bind to the family alone takes an abstract name of five hex digits
/// that nobody holds, which another bind then cannot take (gVisor
/// `AutoBindSuccess`, `AutoBindAddrInUse`).
#[test]
fn autobind_takes_a_free_abstract_name_of_five_hex_digits() {
    let a = UnixSocketState::new();
    let name = a.autobind(BindOwner::KERNEL).unwrap();
    assert_eq!(name.len(), 6);
    assert!(name.starts_with('\0'));
    assert!(name[1..]
        .bytes()
        .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
    assert_eq!(a.bound_path(), name);
    let b = UnixSocketState::new();
    assert_eq!(
        b.bind_path_at(name.clone(), BindOwner::KERNEL, None),
        Err(LxError::EADDRINUSE)
    );
    assert_ne!(b.autobind(BindOwner::KERNEL).unwrap(), name);
}
