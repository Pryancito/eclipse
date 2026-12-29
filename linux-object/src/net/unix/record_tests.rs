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
async fn a_stream_still_reads_across_writes() {
    let (a, b) = pair(SocketType::SOCK_STREAM);
    Socket::write(&*a, b"ab", None).unwrap();
    Socket::write(&*a, b"cd", None).unwrap();
    assert_eq!(read(&b, 64).await, b"abcd");
}

#[test]
fn a_message_never_goes_in_half() {
    let (a, b) = pair(SocketType::SOCK_SEQPACKET);
    a.make_roomy();
    b.make_roomy();
    let filler = vec![0u8; UNIX_STREAM_BUF_MAX - 10];
    Socket::write(&*a, &filler, None).unwrap();
    // Ten bytes of room, twenty asked: nothing goes in.
    assert_eq!(Socket::write(&*a, &[1u8; 20], None), Err(LxError::EAGAIN));
    assert_eq!(b.inner.lock().buffer.len(), filler.len());
    // Bigger than the queue could ever hold.
    let (c, d) = pair(SocketType::SOCK_SEQPACKET);
    c.make_roomy();
    d.make_roomy();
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
        a.make_roomy();
        b.make_roomy();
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

/// `struct ucred` on the wire: `pid`, then `uid`, then `gid`, each four
/// bytes in the machine's own order. The three are all `u32` on the wire,
/// so a swapped pair or the other byte order reads as somebody else: a
/// program that checks `SO_PEERCRED` against its own uid would let the
/// wrong end through.
#[test]
fn the_credential_record_is_pid_then_uid_then_gid() {
    let rec = ucred_bytes((0x0102_0304, 0x1112_1314, 0x2122_2324));
    #[cfg(target_endian = "little")]
    assert_eq!(
        rec,
        [
            0x04, 0x03, 0x02, 0x01, // pid
            0x14, 0x13, 0x12, 0x11, // uid
            0x24, 0x23, 0x22, 0x21, // gid
        ]
    );
    // What the other end reads back out of it.
    let field =
        |i: usize| u32::from_ne_bytes([rec[i * 4], rec[i * 4 + 1], rec[i * 4 + 2], rec[i * 4 + 3]]);
    assert_eq!(
        (field(0), field(1), field(2)),
        (0x0102_0304, 0x1112_1314, 0x2122_2324)
    );
}

/// A message read into less room than it has is cut: the rest is gone,
/// not left for the next read, and the read says so with `MSG_TRUNC`. A
/// peek cuts nothing but says so too (gVisor `SplitRecv`,
/// `RecvmsgMsghdrFlagMsgTrunc`).
#[async_std::test]
async fn a_short_read_of_a_message_drops_the_rest_and_says_so() {
    let a = UnixSocketState::new();
    let b = UnixSocketState::new();
    a.set_socket_type(SocketType::SOCK_SEQPACKET);
    b.set_socket_type(SocketType::SOCK_SEQPACKET);
    UnixSocketState::connect_pair(&a, &b);
    Socket::write(&*a, &[1u8; 10], None).unwrap();
    Socket::write(&*a, &[2u8; 3], None).unwrap();
    let mut buf = [0u8; 4];
    let peek = RecvFlags {
        peek: true,
        ..RecvFlags::NONE
    };
    assert_eq!(Socket::recv_msg(&*b, &mut buf, peek).await.0, Ok(4));
    assert_eq!(Socket::take_msg_flags(&*b), 0x20);
    assert_eq!(
        Socket::recv_msg(&*b, &mut buf, RecvFlags::NONE).await.0,
        Ok(4)
    );
    assert_eq!(Socket::take_msg_flags(&*b), 0x20);
    assert_eq!(Socket::take_msg_flags(&*b), 0, "taken once");
    let mut big = [0u8; 16];
    assert_eq!(
        Socket::recv_msg(&*b, &mut big, RecvFlags::NONE).await.0,
        Ok(3)
    );
    assert_eq!(&big[..3], &[2u8; 3]);
    assert_eq!(Socket::take_msg_flags(&*b), 0);
}

/// A message of no bytes is a message: the reader gets 0 for it, in its
/// place in the queue, with the descriptors sent with it, and then the
/// next message (gVisor `ZeroLengthSend`, `ZeroLengthSendWithFD`). A
/// stream's empty write is nothing.
#[async_std::test]
async fn a_message_of_no_bytes_is_read_as_one() {
    for ty in [SocketType::SOCK_SEQPACKET, SocketType::SOCK_DGRAM] {
        let (a, b) = pair(ty);
        assert_eq!(Socket::poll(&*b, PollEvents::IN).0, false);
        let f: Arc<dyn FileLike> = UnixSocketState::new();
        let mut fds = vec![f.clone()];
        Socket::send_msg(&*a, b"", None, &mut fds).unwrap();
        Socket::write(&*a, b"luego", None).unwrap();
        assert!(
            Socket::poll(&*b, PollEvents::IN).0,
            "readable for the empty message"
        );
        let mut buf = [0u8; 16];
        let (n, _, got) = Socket::recv_msg(&*b, &mut buf, RecvFlags::NONE).await;
        assert_eq!((n, got.len()), (Ok(0), 1));
        assert_eq!(read(&b, 16).await, b"luego");
        assert_eq!(Socket::poll(&*b, PollEvents::IN).0, false);
    }
    let (a, b) = pair(SocketType::SOCK_STREAM);
    Socket::write(&*a, b"", None).unwrap();
    assert_eq!(Socket::poll(&*b, PollEvents::IN).0, false);
}

/// A stream read stops where the writer's credentials change, as
/// `unix_skb_scm_eq` stops one (gVisor `CredsNotCoalescedUp`).
#[async_std::test]
async fn a_stream_read_stops_where_the_credentials_change() {
    for passcred in [true, false] {
        let (a, b) = pair(SocketType::SOCK_STREAM);
        b.inner.lock().passcred = passcred;
        Socket::write(&*a, &[1u8; 20], None).unwrap();
        {
            let mut inner = b.inner.lock();
            let at = inner.total_written;
            inner.pending_creds.push_back((at, [9u8; 12]));
        }
        b.inner.lock().buffer.extend([2u8; 20]);
        b.inner.lock().total_written += 20;
        if passcred {
            assert_eq!(read(&b, 40).await, [1u8; 20]);
            assert_eq!(read(&b, 40).await, [2u8; 20]);
        } else {
            // A reader that does not ask for credentials reads across
            // the change (gVisor `CoalescedCredsNoPasscred`).
            let mut both = [1u8; 40];
            both[20..].fill(2);
            assert_eq!(read(&b, 40).await, both);
        }
    }
}
