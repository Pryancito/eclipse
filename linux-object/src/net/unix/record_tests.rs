use super::*;

fn pair(ty: SocketType) -> (Arc<UnixSocketState>, Arc<UnixSocketState>) {
    let a = UnixSocketState::new();
    let b = UnixSocketState::new();
    UnixSocketState::connect_pair(&a, &b);
    a.set_socket_type(ty);
    b.set_socket_type(ty);
    (a, b)
}

async fn read(at: &Arc<UnixSocketState>, n: usize) -> Vec<u8> {
    let mut buf = vec![0u8; n];
    let got = Socket::read(&**at, &mut buf).await.0.expect("read");
    buf.truncate(got);
    buf
}

#[async_std::test]
async fn two_seqpacket_messages_come_out_one_per_read() {
    let (a, b) = pair(SocketType::SOCK_SEQPACKET);
    Socket::write(&*a, b"primero", None).unwrap();
    Socket::write(&*a, b"segundo!", None).unwrap();
    assert_eq!(read(&b, 4096).await, b"primero");
    assert_eq!(read(&b, 4096).await, b"segundo!");
}

#[async_std::test]
async fn a_datagram_pair_keeps_boundaries_too() {
    let (a, b) = pair(SocketType::SOCK_DGRAM);
    Socket::write(&*a, b"uno", None).unwrap();
    Socket::write(&*a, b"dos", None).unwrap();
    assert_eq!(read(&b, 64).await, b"uno");
    assert_eq!(read(&b, 64).await, b"dos");
}

#[async_std::test]
async fn a_short_read_leaves_the_rest_of_the_record_and_stops_there() {
    let (a, b) = pair(SocketType::SOCK_SEQPACKET);
    Socket::write(&*a, b"abcdef", None).unwrap();
    Socket::write(&*a, b"XYZ", None).unwrap();
    assert_eq!(read(&b, 4).await, b"abcd");
    assert_eq!(read(&b, 64).await, b"ef");
    assert_eq!(read(&b, 64).await, b"XYZ");
}

#[async_std::test]
async fn a_stream_still_reads_across_writes() {
    let (a, b) = pair(SocketType::SOCK_STREAM);
    Socket::write(&*a, b"ab", None).unwrap();
    Socket::write(&*a, b"cd", None).unwrap();
    assert_eq!(read(&b, 64).await, b"abcd");
}

#[test]
fn a_message_never_goes_in_half() {
    let (a, b) = pair(SocketType::SOCK_SEQPACKET);
    let filler = vec![0u8; UNIX_STREAM_BUF_MAX - 10];
    Socket::write(&*a, &filler, None).unwrap();
    // Ten bytes of room, twenty asked: nothing goes in.
    assert_eq!(Socket::write(&*a, &[1u8; 20], None), Err(LxError::EAGAIN));
    assert_eq!(b.inner.lock().buffer.len(), filler.len());
    // Bigger than the queue could ever hold.
    let (c, _d) = pair(SocketType::SOCK_SEQPACKET);
    assert_eq!(
        Socket::write(&*c, &vec![0u8; UNIX_STREAM_BUF_MAX + 1], None),
        Err(LxError::EMSGSIZE)
    );
}

/// Too big ever is `EMSGSIZE` on a full queue too. It used to be
/// `EAGAIN` there, with a need for more room than the queue has, so a
/// blocking `sendmsg` waited for a drain that could never make it.
#[test]
fn a_message_too_big_ever_is_emsgsize_on_a_full_queue_too() {
    for ty in [SocketType::SOCK_SEQPACKET, SocketType::SOCK_DGRAM] {
        let (a, b) = pair(ty);
        Socket::write(&*a, &vec![0u8; UNIX_STREAM_BUF_MAX], None).unwrap();
        assert_eq!(
            Socket::write(&*a, &vec![0u8; UNIX_STREAM_BUF_MAX + 1], None),
            Err(LxError::EMSGSIZE),
            "{:?}",
            ty
        );
        assert_eq!(b.inner.lock().msg_room_need, 0, "no need recorded");
    }
}
