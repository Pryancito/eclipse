use super::*;

/// Two connected endpoints: bytes written to `.0` arrive at `.1`.
fn pair() -> (Arc<UnixSocketState>, Arc<UnixSocketState>) {
    let a = UnixSocketState::new();
    let b = UnixSocketState::new();
    UnixSocketState::connect_pair(&a, &b);
    (a, b)
}

/// Some file to pass. A socket is one, and it needs no filesystem.
fn a_file() -> Arc<dyn FileLike> {
    UnixSocketState::new()
}

/// Whether two handles are the same object — the only thing that matters
/// about a passed descriptor.
fn same(x: &Arc<dyn FileLike>, y: &Arc<dyn FileLike>) -> bool {
    core::ptr::eq(Arc::as_ptr(x) as *const u8, Arc::as_ptr(y) as *const u8)
}

/// Send `bytes` with `fds` attached.
fn send_with(from: &Arc<UnixSocketState>, mut fds: Vec<Arc<dyn FileLike>>, bytes: &[u8]) {
    Socket::send_msg(&**from, bytes, None, &mut fds).expect("send_msg");
    assert!(fds.is_empty());
}

/// Read `n` bytes on `at` with `read`, which takes no descriptors.
async fn recv_bytes(at: &Arc<UnixSocketState>, n: usize) -> usize {
    let mut buf = vec![0u8; n];
    Socket::read(&**at, &mut buf).await.0.expect("read")
}

/// `recvmsg` of `n` bytes on `at`: how many came, and the descriptors
/// that came with them.
async fn recv_msg(at: &Arc<UnixSocketState>, n: usize) -> (usize, Vec<Arc<dyn FileLike>>) {
    let mut buf = vec![0u8; n];
    let (got, _, fds) = Socket::recv_msg(&**at, &mut buf, RecvFlags::NONE).await;
    (got.expect("recvmsg"), fds)
}

#[async_std::test]
async fn a_descriptor_arrives_with_the_message_it_was_sent_with() {
    let (a, b) = pair();
    let f = a_file();
    send_with(&a, vec![f.clone()], b"hola");
    assert_eq!(b.inner.lock().pending_fds.len(), 1, "queued with the bytes");
    let (n, got) = recv_msg(&b, 4).await;
    assert_eq!((n, got.len()), (4, 1));
    assert!(same(&got[0], &f));
    assert!(b.inner.lock().pending_fds.is_empty());
}

#[async_std::test]
async fn a_batch_comes_out_whole_and_in_order() {
    // However many the receiver has room for: what it cannot install is
    // its to drop (`scm_detach_fds`, `MSG_CTRUNC`), not the next read's.
    let (a, b) = pair();
    let f: Vec<Arc<dyn FileLike>> = (0..3).map(|_| a_file()).collect();
    send_with(&a, f.clone(), b"hola");
    let (_, got) = recv_msg(&b, 4).await;
    assert_eq!(got.len(), 3);
    for (want, have) in f.iter().zip(got.iter()) {
        assert!(same(want, have), "in the order they were sent");
    }
}

/// A read that does not collect the descriptors of the message it
/// reads into (a plain `read`, a `recvmsg` with no control buffer) is
/// the end of them, as `scm_destroy` is on Linux, and at once: they
/// used to wait at the head of the queue until the next read, holding
/// the passed file open and the sender's in-flight count up -- for
/// good, when the message read was the last one.
#[async_std::test]
async fn descriptors_a_plain_read_reaches_are_closed_by_that_read() {
    let (a, b) = pair();
    let one = a_file();
    let two = a_file();
    send_with(&a, vec![one.clone()], b"aaaa");
    send_with(&a, vec![two.clone()], b"bbbb");
    assert_eq!(recv_bytes(&b, 4).await, 4);
    assert_eq!(Arc::strong_count(&one), 1, "closed by the read itself");
    assert_eq!(
        b.inner.lock().pending_fds.len(),
        1,
        "the next message's stay"
    );
    let (_, got) = recv_msg(&b, 4).await;
    assert_eq!(got.len(), 1, "only the message just read brings its fds");
    assert!(same(&got[0], &two));
}

#[async_std::test]
async fn each_message_hands_over_its_own_descriptors_and_not_the_next_ones() {
    // The reason the fds are tagged with a byte offset at all: a peer that
    // reads a header first and the body second must get the first
    // message's descriptor with the first message.
    let (a, b) = pair();
    let one = a_file();
    let two = a_file();
    send_with(&a, vec![one.clone()], b"aaaa");
    send_with(&a, vec![two.clone()], b"bbbb");

    let (_, got) = recv_msg(&b, 4).await;
    assert_eq!(got.len(), 1);
    assert!(same(&got[0], &one));

    let (_, got) = recv_msg(&b, 4).await;
    assert_eq!(got.len(), 1);
    assert!(same(&got[0], &two));
}

#[async_std::test]
async fn a_descriptor_sent_with_a_message_nobody_has_read_yet_waits() {
    let (a, b) = pair();
    send_with(&a, vec![a_file()], b"aaaa");
    send_with(&a, vec![a_file()], b"bbbb");
    // Only the first message has been read, so only its descriptor is due.
    assert_eq!(recv_msg(&b, 4).await.1.len(), 1);
    assert_eq!(b.inner.lock().pending_fds.len(), 1);
}

#[test]
fn passing_a_descriptor_with_no_peer_is_enotconn() {
    // Not a panic and not a silent success: the caller has to learn that
    // the file did not go anywhere.
    let lone = UnixSocketState::new();
    let mut fds = vec![a_file()];
    assert!(matches!(
        Socket::send_msg(&*lone, b"x", None, &mut fds),
        Err(LxError::ENOTCONN)
    ));
    assert_eq!(fds.len(), 1, "still the caller's");
}

#[async_std::test]
async fn a_message_without_descriptors_hands_back_none() {
    let (a, b) = pair();
    send_with(&a, Vec::new(), b"hola");
    let (n, got) = recv_msg(&b, 4).await;
    assert_eq!((n, got.len()), (4, 0));
}

/// Two messages with descriptors are two reads, however big the buffer:
/// one read never hands out both batches (gVisor `FDPassNotCoalesced`).
/// Bytes with no descriptors still run on into the next read's batch.
#[async_std::test]
async fn two_messages_with_descriptors_are_not_read_as_one() {
    let (a, b) = pair();
    let (f, g) = (a_file(), a_file());
    send_with(&a, vec![f.clone()], &[1u8; 20]);
    send_with(&a, vec![g.clone()], &[2u8; 20]);
    let (n, got) = recv_msg(&b, 100).await;
    assert_eq!((n, got.len()), (20, 1));
    assert!(same(&got[0], &f));
    let (n, got) = recv_msg(&b, 100).await;
    assert_eq!((n, got.len()), (20, 1));
    assert!(same(&got[0], &g));

    send_with(&a, vec![], &[3u8; 10]);
    send_with(&a, vec![f.clone()], &[4u8; 10]);
    let (n, got) = recv_msg(&b, 100).await;
    assert_eq!((n, got.len()), (20, 1));
}

/// A read of no bytes takes the descriptors of the message at the head,
/// and leaves its bytes (gVisor `ZeroLengthRecvReceivesFD`).
#[async_std::test]
async fn a_read_of_no_bytes_takes_the_descriptors_at_the_head() {
    let (a, b) = pair();
    let f = a_file();
    send_with(&a, vec![f.clone()], b"a");
    let (n, got) = recv_msg(&b, 0).await;
    assert_eq!((n, got.len()), (0, 1));
    assert!(same(&got[0], &f));
    let (n, got) = recv_msg(&b, 4).await;
    assert_eq!((n, got.len()), (1, 0));
}

/// A stream read stops after the write that carried descriptors, so the
/// next one does not ride in on its read (gVisor
/// `ReadsNotCoalescedAfterFDPass`); a stream write of no bytes takes its
/// descriptors nowhere (`ZeroLengthMessageFDDiscarded`).
#[async_std::test]
async fn a_read_ends_after_the_write_with_descriptors() {
    let (a, b) = pair();
    let f = a_file();
    send_with(&a, vec![f.clone()], &[1u8; 10]);
    send_with(&a, vec![], &[2u8; 10]);
    let (n, got) = recv_msg(&b, 20).await;
    assert_eq!((n, got.len()), (10, 1));
    assert_eq!(recv_msg(&b, 20).await.0, 10);

    send_with(&a, vec![a_file()], b"");
    assert!(b.inner.lock().pending_fds.is_empty());
    assert_eq!(Socket::poll(&*b, PollEvents::IN).0, false);
}
