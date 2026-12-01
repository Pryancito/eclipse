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
    tx.connect_dgram(&"/run/dgram-test-b".into()).unwrap();
    // Connecting again is allowed: there is no EISCONN for datagrams.
    tx.connect_dgram(&"/run/dgram-test-b".into()).unwrap();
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
        tx.connect_dgram(&"/run/dgram-test-c".into()),
        Err(LxError::EPROTOTYPE)
    );
    // No address and no destination.
    assert_eq!(Socket::write(&*tx, b"x", None), Err(LxError::ENOTCONN));
}

#[test]
fn a_socket_connected_elsewhere_refuses_others() {
    let rx = bound("/run/dgram-test-d", SocketType::SOCK_DGRAM);
    let other = bound("/run/dgram-test-e", SocketType::SOCK_DGRAM);
    rx.connect_dgram(&"/run/dgram-test-e".into()).unwrap();
    let tx = dgram();
    assert_eq!(
        Socket::write(&*tx, b"x", to("/run/dgram-test-d")),
        Err(LxError::EPERM)
    );
    // Its own peer may still send to it.
    other.connect_dgram(&"/run/dgram-test-d".into()).unwrap();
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
