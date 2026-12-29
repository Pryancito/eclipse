//! `POLLOUT` and the blocking writer on a unix stream socket, which
//! Linux decides from the room in the peer's queue and this kernel
//! decided from the peer being alive: a writer facing a full queue was
//! told "go ahead", got `EAGAIN` from a blocking fd, and had nobody to
//! wake it once the reader drained.

use super::*;
use alloc::task::Wake;
use alloc::vec;
use core::sync::atomic::{AtomicUsize, Ordering};
use core::task::Waker;

/// A waker that counts its wakes.
struct Counter(AtomicUsize);

impl Wake for Counter {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

fn counting_waker() -> (Arc<Counter>, Waker) {
    let counter = Arc::new(Counter(AtomicUsize::new(0)));
    (counter.clone(), Waker::from(counter))
}

fn pair() -> (Arc<UnixSocketState>, Arc<UnixSocketState>) {
    let a = UnixSocketState::new();
    let b = UnixSocketState::new();
    UnixSocketState::connect_pair(&a, &b);
    (a, b)
}

/// A read that has data waiting resolves on its first poll.
fn read_now(sock: &UnixSocketState, buf: &mut [u8]) -> usize {
    async_std::task::block_on(Socket::read(sock, buf))
        .0
        .unwrap()
}

/// Write from `a` until its peer's queue is full.
fn fill(a: &UnixSocketState) {
    let chunk = vec![7u8; 1 << 20];
    loop {
        match Socket::write(a, &chunk, None) {
            Ok(_) => {}
            Err(LxError::EAGAIN) => return,
            Err(e) => panic!("filling: {:?}", e),
        }
    }
}

fn poll_out<'a>(
    sock: &'a UnixSocketState,
    waker: &Waker,
) -> (Poll<LxResult<PollStatus>>, UnixPollWait<'a>) {
    wait_room(sock, 0, waker)
}

/// A blocking `sendmsg` of a `need`-byte message waiting for room.
fn wait_room<'a>(
    sock: &'a UnixSocketState,
    need: usize,
    waker: &Waker,
) -> (Poll<LxResult<PollStatus>>, UnixPollWait<'a>) {
    let mut fut = UnixPollWait {
        sock,
        events: PollEvents::OUT,
        sub_id: None,
        until: None,
        timer: None,
        need,
    };
    let mut cx = Context::from_waker(waker);
    let polled = Pin::new(&mut fut).poll(&mut cx);
    (polled, fut)
}

#[test]
fn a_write_would_not_block_without_a_peer_or_with_room_and_blocks_on_a_full_queue() {
    // No live peer: ENOTCONN/EPIPE come back at once.
    assert!(write_would_not_block(false, None));
    let room = PeerQueue {
        space: 1,
        read_closed: false,
        need: 0,
    };
    let full = PeerQueue {
        space: 0,
        read_closed: false,
        need: 0,
    };
    assert!(write_would_not_block(false, Some(room)));
    assert!(!write_would_not_block(false, Some(full)));
    // A shut write side, or a peer that stopped reading, answer EPIPE at
    // once whatever the queue holds.
    assert!(write_would_not_block(true, Some(full)));
    assert!(write_would_not_block(
        false,
        Some(PeerQueue {
            space: 0,
            read_closed: true,
            need: 0,
        })
    ));
    // A message waiting for 20 bytes is not helped by 10.
    let short = PeerQueue {
        space: 10,
        read_closed: false,
        need: 20,
    };
    assert!(!write_would_not_block(false, Some(short)));
    assert!(write_would_not_block(
        false,
        Some(PeerQueue { space: 20, ..short })
    ));
}

/// A `SOCK_SEQPACKET` message bigger than the room left is `EAGAIN`,
/// and the blocking `sendmsg` waited on `POLLOUT`, which calls any room
/// at all writable: it went `EAGAIN`, poll ready, `EAGAIN` for ever
/// without sleeping. Now it waits for room for its message, and the
/// drain that makes it -- which does not start from full -- wakes it.
#[test]
fn a_message_bigger_than_the_room_left_parks_until_it_fits() {
    let (a, b) = seqpacket_pair();
    Socket::write(&*a, &[1u8; 16], None).unwrap();
    Socket::write(&*a, &vec![2u8; UNIX_STREAM_BUF_MAX - 16 - 10], None).unwrap();
    assert_eq!(Socket::write(&*a, &[3u8; 20], None), Err(LxError::EAGAIN));
    let (wakes, waker) = counting_waker();
    let (polled, fut) = wait_room(&a, 20, &waker);
    assert!(
        polled.is_pending(),
        "ten bytes of room is no room for twenty"
    );
    let mut buf = [0u8; 16];
    assert_eq!(read_now(&b, &mut buf), 16);
    assert_eq!(
        wakes.0.load(Ordering::SeqCst),
        1,
        "the drain that makes room for the message wakes its sender"
    );
    let mut fut = fut;
    let mut cx = Context::from_waker(&waker);
    assert!(matches!(
        Pin::new(&mut fut).poll(&mut cx),
        Poll::Ready(Ok(PollStatus { write: true, .. }))
    ));
    assert_eq!(Socket::write(&*a, &[3u8; 20], None), Ok(20));
}

fn seqpacket_pair() -> (Arc<UnixSocketState>, Arc<UnixSocketState>) {
    let (a, b) = pair();
    a.set_socket_type(SocketType::SOCK_SEQPACKET);
    b.set_socket_type(SocketType::SOCK_SEQPACKET);
    a.make_roomy();
    b.make_roomy();
    (a, b)
}

/// Two writers on one end, and one need for room they used to share:
/// a smaller send that went in cleared it, and a bigger one that did
/// not overwrote it. Either way the drain that made room for the first
/// writer's message woke nobody, and that writer slept for ever.
#[test]
fn a_writer_waiting_for_room_is_not_forgotten_for_another_writer() {
    for other_fits in [true, false] {
        let (a, b) = seqpacket_pair();
        Socket::write(&*a, &[1u8; 16], None).unwrap();
        Socket::write(&*a, &vec![2u8; UNIX_STREAM_BUF_MAX - 16 - 15], None).unwrap();
        // Fifteen bytes of room. The first writer's twenty do not fit.
        assert_eq!(Socket::write(&*a, &[3u8; 20], None), Err(LxError::EAGAIN));
        let (wakes, waker) = counting_waker();
        let (polled, fut) = wait_room(&a, 20, &waker);
        assert!(polled.is_pending());
        if other_fits {
            // Another thread's five bytes go in: ten bytes of room.
            assert_eq!(Socket::write(&*a, &[4u8; 5], None), Ok(5));
        } else {
            // Another thread's message is far too big for now.
            assert_eq!(
                Socket::write(&*a, &vec![4u8; 1 << 20], None),
                Err(LxError::EAGAIN)
            );
        }
        // Room for twenty, not for a megabyte.
        let mut buf = [0u8; 16];
        assert_eq!(read_now(&b, &mut buf), 16);
        assert_eq!(
            wakes.0.load(Ordering::SeqCst),
            1,
            "other_fits={}: the first writer was not woken",
            other_fits
        );
        let mut fut = fut;
        let mut cx = Context::from_waker(&waker);
        assert!(Pin::new(&mut fut).poll(&mut cx).is_ready());
        assert_eq!(Socket::write(&*a, &[3u8; 20], None), Ok(20));
    }
}

/// The big writer woken with the small one checks its own size, does
/// not fit, and is woken again by the drain that makes its room.
#[test]
fn a_writer_woken_for_another_writer_s_room_waits_again_for_its_own() {
    let (a, b) = seqpacket_pair();
    Socket::write(&*a, &[1u8; 16], None).unwrap();
    Socket::write(&*a, &vec![2u8; UNIX_STREAM_BUF_MAX - 16 - 15], None).unwrap();
    let (big_wakes, big_waker) = counting_waker();
    let (polled, big) = wait_room(&a, 1 << 20, &big_waker);
    assert!(polled.is_pending());
    let (_small_wakes, small_waker) = counting_waker();
    let (polled, _small) = wait_room(&a, 20, &small_waker);
    assert!(polled.is_pending());
    let mut buf = [0u8; 16];
    assert_eq!(read_now(&b, &mut buf), 16);
    let mut big = big;
    let mut cx = Context::from_waker(&big_waker);
    assert!(Pin::new(&mut big).poll(&mut cx).is_pending(), "31 bytes");
    let woken = big_wakes.0.load(Ordering::SeqCst);
    let mut rest = vec![0u8; UNIX_STREAM_BUF_MAX];
    assert!(read_now(&b, &mut rest) > 0);
    assert!(big_wakes.0.load(Ordering::SeqCst) > woken);
    assert!(Pin::new(&mut big).poll(&mut cx).is_ready());
}

#[test]
fn the_queue_stops_at_its_bound_and_pollout_says_so() {
    let (a, b) = pair();
    assert!(
        Socket::poll(&*a, PollEvents::OUT).1,
        "fresh pair is writable"
    );
    fill(&a);
    assert_eq!(b.inner.lock().buffer.len(), crate::net::MEM_DEFAULT);
    assert!(
        !Socket::poll(&*a, PollEvents::OUT).1,
        "POLLOUT on a full queue used to say writable"
    );
    // The bound is a stream bound: a write takes what fits.
    let mut buf = [0u8; 10];
    assert_eq!(read_now(&b, &mut buf), 10);
    assert_eq!(Socket::write(&*a, &[1u8; 64], None).unwrap(), 10);
    assert!(!Socket::poll(&*a, PollEvents::OUT).1);
}

#[test]
fn a_writer_parked_on_a_full_queue_is_woken_by_a_read_and_nothing_stays_latched() {
    let (a, b) = pair();
    fill(&a);
    let (wakes, waker) = counting_waker();
    let (polled, fut) = poll_out(&a, &waker);
    assert!(polled.is_pending(), "no room: the writer must park");
    assert!(fut.sub_id.is_some(), "parked means a waker on our bus");
    assert_eq!(wakes.0.load(Ordering::SeqCst), 0);

    let mut buf = [0u8; 1];
    assert_eq!(read_now(&b, &mut buf), 1);
    assert_eq!(
        wakes.0.load(Ordering::SeqCst),
        1,
        "the drain of a full queue must wake the parked writer"
    );
    // The wake is a transition, not a latch: nothing is left on the bus
    // for the next POLLIN re-scan to trip over (the labwc busy-spin).
    assert!(!a.inner.lock().eventbus.events().contains(Event::WRITABLE));

    let mut fut = fut;
    let mut cx = Context::from_waker(&waker);
    match Pin::new(&mut fut).poll(&mut cx) {
        Poll::Ready(Ok(status)) => assert!(status.write),
        other => panic!(
            "after the drain the writer must be ready: {:?}",
            other.is_pending()
        ),
    }
    assert!(
        fut.sub_id.is_none(),
        "a ready future leaves no waker behind"
    );
}

#[test]
fn a_drain_that_does_not_come_from_full_wakes_nobody() {
    // Not a parked writer's concern, but a POLLIN re-scan's: every wake
    // on this bus is a pass over its callbacks, so a socket that never
    // filled must not pulse on every read.
    let (a, b) = pair();
    Socket::write(&*a, b"hola", None).unwrap();
    let (wakes, waker) = counting_waker();
    let id = subscribe_waker_on(&a, Event::WRITABLE, &waker);
    let mut buf = [0u8; 4];
    assert_eq!(read_now(&b, &mut buf), 4);
    assert_eq!(wakes.0.load(Ordering::SeqCst), 0);
    a.inner.lock().eventbus.unsubscribe(id);
}

fn subscribe_waker_on(sock: &UnixSocketState, mask: Event, waker: &Waker) -> u64 {
    let mut inner = sock.inner.lock();
    crate::sync::subscribe_waker(&mut inner.eventbus, mask, waker).expect("subscribed")
}

#[test]
fn the_peer_shutting_its_read_side_wakes_a_parked_writer_into_epipe() {
    let (a, b) = pair();
    fill(&a);
    let (wakes, waker) = counting_waker();
    let (polled, _fut) = poll_out(&a, &waker);
    assert!(polled.is_pending());
    Socket::shutdown(&*b, 0).unwrap();
    assert_eq!(
        wakes.0.load(Ordering::SeqCst),
        1,
        "SHUT_RD on the peer used to leave our writer asleep until close"
    );
    assert!(Socket::poll(&*a, PollEvents::OUT).1, "EPIPE does not block");
    assert!(matches!(
        Socket::write(&*a, b"x", None),
        Err(LxError::EPIPE)
    ));
}

#[test]
fn shutting_our_own_write_side_wakes_our_parked_writer() {
    let (a, _b) = pair();
    fill(&a);
    let (wakes, waker) = counting_waker();
    let (polled, _fut) = poll_out(&a, &waker);
    assert!(polled.is_pending());
    Socket::shutdown(&*a, 1).unwrap();
    assert_eq!(wakes.0.load(Ordering::SeqCst), 1);
    assert!(Socket::poll(&*a, PollEvents::OUT).1);
    assert!(matches!(
        Socket::write(&*a, b"x", None),
        Err(LxError::EPIPE)
    ));
}

#[test]
fn a_peer_that_goes_away_wakes_a_parked_writer() {
    let (a, b) = pair();
    fill(&a);
    let (wakes, waker) = counting_waker();
    let (polled, fut) = poll_out(&a, &waker);
    assert!(polled.is_pending());
    drop(b);
    assert_eq!(wakes.0.load(Ordering::SeqCst), 1);
    let mut fut = fut;
    let mut cx = Context::from_waker(&waker);
    assert!(Pin::new(&mut fut).poll(&mut cx).is_ready());
}

/// The whole round trip the syscall layer runs for a blocking writer:
/// `write` until `EAGAIN`, `async_poll(OUT)`, again -- against a reader
/// that drains slowly. Every byte must arrive, in order.
#[async_std::test]
async fn a_blocking_writer_gets_every_byte_through_a_slow_reader() {
    let (a, b) = pair();
    let total = UNIX_STREAM_BUF_MAX + 3 * (1 << 20) + 17;
    let writer = {
        let a = a.clone();
        async_std::task::spawn(async move {
            let chunk = vec![0x5au8; 1 << 20];
            let mut sent = 0usize;
            while sent < total {
                let want = (total - sent).min(chunk.len());
                match Socket::write(&*a, &chunk[..want], None) {
                    Ok(n) => sent += n,
                    Err(LxError::EAGAIN) => {
                        FileLike::async_poll(&*a, PollEvents::OUT).await.unwrap();
                    }
                    Err(e) => panic!("writer: {:?}", e),
                }
            }
            sent
        })
    };
    let mut got = 0usize;
    let mut buf = vec![0u8; 256 * 1024];
    while got < total {
        async_std::task::sleep(core::time::Duration::from_millis(1)).await;
        let (r, _) = Socket::read(&*b, &mut buf).await;
        let n = r.unwrap();
        assert!(buf[..n].iter().all(|&x| x == 0x5a));
        got += n;
    }
    assert_eq!(writer.await, total);
    assert_eq!(got, total);
}

/// A queue that once held megabytes gives the block back when it is read
/// empty: the old one kept it, uncharged, for as long as the socket lived,
/// and a browser keeps dozens of such IPC channels open.
#[test]
fn a_drained_queue_gives_its_big_block_back() {
    let (a, b) = pair();
    fill(&a);
    assert!(b.inner.lock().buffer.capacity() >= crate::net::MEM_DEFAULT);
    let mut buf = vec![0u8; 1 << 20];
    while !b.inner.lock().buffer.is_empty() {
        read_now(&b, &mut buf);
    }
    let cap = b.inner.lock().buffer.capacity();
    assert!(cap <= BUFFER_KEPT, "an empty queue kept {} bytes", cap);
    // And the socket still works after the shrink.
    assert_eq!(Socket::write(&*a, b"hola", None).unwrap(), 4);
    assert_eq!(read_now(&b, &mut buf), 4);
    assert_eq!(&buf[..4], b"hola");
}
