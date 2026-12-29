//! `MSG_PEEK` on a unix socket leaves everything where it was: the bytes,
//! the record boundary, and the `SCM_RIGHTS` descriptors, of which the
//! peeker gets copies (`unix_peek_fds`). It used to be a read: the peeked
//! message, and the fds that rode it, were gone for the `recvmsg` after.
//! And `MSG_TRUNC` on a message socket answers the message's full length,
//! which `recv(fd, NULL, 0, MSG_PEEK | MSG_TRUNC)` uses to size a buffer.

use super::*;

fn pair(ty: SocketType) -> (Arc<UnixSocketState>, Arc<UnixSocketState>) {
    let a = UnixSocketState::new();
    let b = UnixSocketState::new();
    UnixSocketState::connect_pair(&a, &b);
    a.set_socket_type(ty);
    b.set_socket_type(ty);
    (a, b)
}

fn same(x: &Arc<dyn FileLike>, y: &Arc<dyn FileLike>) -> bool {
    core::ptr::eq(Arc::as_ptr(x) as *const u8, Arc::as_ptr(y) as *const u8)
}

/// `recvmsg` with `flags` and an `n`-byte buffer: the answer, what was
/// copied, and the descriptors.
async fn recv(
    at: &Arc<UnixSocketState>,
    n: usize,
    flags: RecvFlags,
) -> (usize, Vec<u8>, Vec<Arc<dyn FileLike>>) {
    let mut buf = vec![0u8; n];
    let (got, _, fds) = Socket::recv_msg(&**at, &mut buf, flags).await;
    let got = got.expect("recvmsg");
    buf.truncate(got.min(n));
    (got, buf, fds)
}

const PEEK_TRUNC: RecvFlags = RecvFlags {
    peek: true,
    trunc: true,
    dontwait: false,
    nameless: false,
};

#[async_std::test]
async fn a_stream_peek_leaves_the_bytes_for_the_read() {
    let (a, b) = pair(SocketType::SOCK_STREAM);
    Socket::write(&*a, b"hola mundo", None).unwrap();
    let (n, got, _) = recv(&b, 4, RecvFlags::PEEK).await;
    assert_eq!((n, &got[..]), (4, &b"hola"[..]));
    let (n, got, _) = recv(&b, 64, RecvFlags::PEEK).await;
    assert_eq!((n, &got[..]), (10, &b"hola mundo"[..]));
    assert_eq!(b.readable_bytes(), Some(10), "nothing consumed");
    let (n, got, _) = recv(&b, 64, RecvFlags::NONE).await;
    assert_eq!((n, &got[..]), (10, &b"hola mundo"[..]));
    assert_eq!(b.readable_bytes(), Some(0));
}

#[async_std::test]
async fn the_trait_peek_does_not_consume_either() {
    let (a, b) = pair(SocketType::SOCK_STREAM);
    Socket::write(&*a, b"xyz", None).unwrap();
    let mut buf = [0u8; 8];
    assert_eq!(Socket::peek(&*b, &mut buf).await.0.unwrap(), 3);
    assert_eq!(Socket::read(&*b, &mut buf).await.0.unwrap(), 3);
    assert_eq!(&buf[..3], b"xyz");
}

#[async_std::test]
async fn a_seqpacket_peek_sees_one_record_and_keeps_it() {
    let (a, b) = pair(SocketType::SOCK_SEQPACKET);
    Socket::write(&*a, b"uno", None).unwrap();
    Socket::write(&*a, b"dos!", None).unwrap();
    for _ in 0..2 {
        let (n, got, _) = recv(&b, 64, RecvFlags::PEEK).await;
        assert_eq!((n, &got[..]), (3, &b"uno"[..]));
    }
    assert_eq!(recv(&b, 64, RecvFlags::NONE).await.1, b"uno");
    assert_eq!(recv(&b, 64, RecvFlags::PEEK).await.1, b"dos!");
    assert_eq!(recv(&b, 64, RecvFlags::NONE).await.1, b"dos!");
}

#[async_std::test]
async fn peek_and_trunc_with_no_buffer_sizes_the_next_datagram() {
    let (a, b) = pair(SocketType::SOCK_DGRAM);
    Socket::write(&*a, b"datagrama", None).unwrap();
    Socket::write(&*a, b"otro", None).unwrap();
    let (n, got, _) = recv(&b, 0, PEEK_TRUNC).await;
    assert_eq!((n, got.len()), (9, 0), "the length, and nothing copied");
    let (n, got, _) = recv(&b, 4, PEEK_TRUNC).await;
    assert_eq!((n, &got[..]), (9, &b"data"[..]));
    // Without MSG_TRUNC a short peek answers what it copied.
    assert_eq!(recv(&b, 4, RecvFlags::PEEK).await.0, 4);
    assert_eq!(recv(&b, 64, RecvFlags::NONE).await.1, b"datagrama");
    assert_eq!(recv(&b, 64, RecvFlags::NONE).await.1, b"otro");
}

#[async_std::test]
async fn a_truncating_read_takes_the_whole_datagram() {
    let (a, b) = pair(SocketType::SOCK_DGRAM);
    Socket::write(&*a, b"abcdef", None).unwrap();
    Socket::write(&*a, b"XY", None).unwrap();
    let trunc = RecvFlags {
        peek: false,
        trunc: true,
        dontwait: false,
        nameless: false,
    };
    let (n, got, _) = recv(&b, 2, trunc).await;
    assert_eq!((n, &got[..]), (6, &b"ab"[..]));
    assert_eq!(recv(&b, 64, RecvFlags::NONE).await.1, b"XY");
    assert_eq!(b.readable_bytes(), Some(0));
}

#[async_std::test]
async fn trunc_on_a_stream_is_ignored() {
    let (a, b) = pair(SocketType::SOCK_STREAM);
    Socket::write(&*a, b"abcdef", None).unwrap();
    let trunc = RecvFlags {
        peek: false,
        trunc: true,
        dontwait: false,
        nameless: false,
    };
    let (n, got, _) = recv(&b, 2, trunc).await;
    assert_eq!((n, &got[..]), (2, &b"ab"[..]));
    assert_eq!(recv(&b, 64, RecvFlags::NONE).await.1, b"cdef");
}

#[async_std::test]
async fn a_peeked_descriptor_is_a_copy_and_the_original_stays_queued() {
    for ty in [
        SocketType::SOCK_STREAM,
        SocketType::SOCK_SEQPACKET,
        SocketType::SOCK_DGRAM,
    ] {
        let (a, b) = pair(ty);
        let f: Arc<dyn FileLike> = UnixSocketState::new();
        let mut fds = vec![f.clone()];
        Socket::send_msg(&*a, b"fd", None, &mut fds).unwrap();
        let before = Arc::strong_count(&f);
        let (n, _, peeked) = recv(&b, 64, RecvFlags::PEEK).await;
        assert_eq!((n, peeked.len()), (2, 1), "{:?}", ty);
        assert!(same(&peeked[0], &f));
        assert_eq!(Arc::strong_count(&f), before + 1, "dup'ed, not moved");
        assert_eq!(b.inner.lock().pending_fds.len(), 1, "still queued");
        drop(peeked);
        let (n, _, got) = recv(&b, 64, RecvFlags::NONE).await;
        assert_eq!((n, got.len()), (2, 1), "{:?}", ty);
        assert!(same(&got[0], &f));
        assert!(b.inner.lock().pending_fds.is_empty());
    }
}

#[async_std::test]
async fn a_peek_that_stops_short_of_a_message_does_not_copy_its_descriptors() {
    let (a, b) = pair(SocketType::SOCK_STREAM);
    Socket::write(&*a, b"head", None).unwrap();
    let f: Arc<dyn FileLike> = UnixSocketState::new();
    Socket::send_msg(&*a, b"tail", None, &mut vec![f.clone()]).unwrap();
    let (n, _, peeked) = recv(&b, 4, RecvFlags::PEEK).await;
    assert_eq!((n, peeked.len()), (4, 0));
    let (n, _, peeked) = recv(&b, 8, RecvFlags::PEEK).await;
    assert_eq!((n, peeked.len()), (8, 1));
}

#[test]
fn a_peek_neither_wakes_a_writer_nor_hands_back_the_charge() {
    let (a, b) = pair(SocketType::SOCK_STREAM);
    let filler = vec![7u8; crate::net::MEM_DEFAULT];
    assert_eq!(
        Socket::write(&*a, &filler, None).unwrap(),
        crate::net::MEM_DEFAULT
    );
    let mut buf = [0u8; 16];
    let (n, _, _) = async_std::task::block_on(Socket::recv_msg(&*b, &mut buf, RecvFlags::PEEK));
    assert_eq!(n.unwrap(), 16);
    assert_eq!(b.inner.lock().send_space(), 0, "the queue is still full");
    assert_eq!(b.inner.lock().total_read, 0);
}

/// `MSG_DONTWAIT` on a blocking socket answers `EAGAIN` for this call only.
/// It used to set `O_NONBLOCK` on the shared open file for the call, which
/// another thread's blocking read of the same file saw, and its `fcntl`
/// raced.
#[test]
fn dontwait_does_not_block_and_leaves_the_file_blocking() {
    let (a, b) = pair(SocketType::SOCK_STREAM);
    let dontwait = RecvFlags {
        dontwait: true,
        ..RecvFlags::NONE
    };
    let mut buf = [0u8; 8];
    let (n, _, _) = async_std::task::block_on(Socket::recv_msg(&*b, &mut buf, dontwait));
    assert_eq!(n, Err(LxError::EAGAIN));
    assert!(!FileLike::flags(&*b).contains(OpenFlags::NON_BLOCK));
    Socket::write(&*a, b"hi", None).unwrap();
    let (n, _, _) = async_std::task::block_on(Socket::recv_msg(&*b, &mut buf, dontwait));
    assert_eq!(n, Ok(2));
}
