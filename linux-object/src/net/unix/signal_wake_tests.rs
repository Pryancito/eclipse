//! The blocking read and `accept` of a unix socket, woken for a signal
//! by the thread instead of by a 20 ms tick.

use super::*;
use crate::sync::test_interrupt;
use alloc::task::Wake;
use core::sync::atomic::{AtomicUsize, Ordering};
use core::task::Waker;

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

/// Puts the thread of the test back as every other test expects it.
struct Restore;

impl Drop for Restore {
    fn drop(&mut self) {
        test_interrupt::clear();
    }
}

fn read_wait(sock: &UnixSocketState) -> UnixEventWait {
    UnixEventWait {
        inner: sock.inner.clone(),
        mask: Event::READABLE | Event::CLOSED,
        ready: None,
        sub_id: None,
        timer: None,
        signal: crate::sync::SignalWake::new(),
        parked: false,
        until: None,
    }
}

/// A reader whose thread takes its waker arms only the insurance tick
/// (`LOST_WAKE_TICK_MS`, not the 20 ms one); the signal wakes
/// it, and it ends with the interruption and leaves nothing behind on
/// the thread or on the socket.
#[test]
fn a_parked_reader_keeps_the_insurance_tick_and_ends_for_a_signal() {
    let _restore = Restore;
    test_interrupt::clear();
    test_interrupt::takes_wakers(true);
    let sock = UnixSocketState::new();
    let (count, waker) = counting_waker();
    let mut cx = Context::from_waker(&waker);

    let mut wait = read_wait(&sock);
    assert!(matches!(Pin::new(&mut wait).poll(&mut cx), Poll::Pending));
    let tick = wait.timer.as_ref().expect("no insurance tick").deadline();
    assert!(
        tick > kernel_hal::timer::deadline_after(Duration::from_millis(20)),
        "the parked reader's tick is the insurance, not the 20 ms signal look"
    );
    assert!(test_interrupt::parked_wait().is_some());
    // Polled again with nothing new: the same tick, not a second one.
    assert!(matches!(Pin::new(&mut wait).poll(&mut cx), Poll::Pending));
    assert!(wait.timer.is_some());

    test_interrupt::interrupt_after(0, LxError::EINTR);
    assert_eq!(count.0.load(Ordering::SeqCst), 0);
    test_interrupt::wake_parked();
    assert_eq!(count.0.load(Ordering::SeqCst), 1);
    assert!(matches!(
        Pin::new(&mut wait).poll(&mut cx),
        Poll::Ready(Err(LxError::EINTR))
    ));
    assert!(wait.sub_id.is_none());
    drop(wait);
    assert_eq!(test_interrupt::parked_wait(), None);
}

/// A wait that ends with what it waited for, or is abandoned, gives the
/// place on the thread back.
#[test]
fn a_reader_that_ends_or_is_dropped_leaves_the_thread_free() {
    let _restore = Restore;
    test_interrupt::clear();
    test_interrupt::takes_wakers(true);
    let sock = UnixSocketState::new();
    let (_count, waker) = counting_waker();
    let mut cx = Context::from_waker(&waker);

    let mut wait = read_wait(&sock);
    assert!(matches!(Pin::new(&mut wait).poll(&mut cx), Poll::Pending));
    assert!(test_interrupt::parked_wait().is_some());
    sock.inner.lock().eventbus.set(Event::READABLE);
    assert!(matches!(
        Pin::new(&mut wait).poll(&mut cx),
        Poll::Ready(Ok(()))
    ));
    drop(wait);
    assert_eq!(test_interrupt::parked_wait(), None);
    sock.inner.lock().eventbus.clear(Event::READABLE);

    let mut wait = read_wait(&sock);
    assert!(matches!(Pin::new(&mut wait).poll(&mut cx), Poll::Pending));
    assert!(test_interrupt::parked_wait().is_some());
    drop(wait);
    assert_eq!(test_interrupt::parked_wait(), None);
}

/// A zero-length write on a stream queues nothing, so it must not say
/// READABLE: a blocked reader woke on it, found nothing, parked on a bus
/// still saying READABLE and went round for ever, deaf to signals. (On a
/// message socket it is a message the read returns, `record_tests`.)
#[test]
fn a_zero_length_send_leaves_a_blocked_reader_parked() {
    let _restore = Restore;
    test_interrupt::clear();
    for ty in [SocketType::SOCK_STREAM] {
        let (a, b) = (UnixSocketState::new(), UnixSocketState::new());
        a.set_socket_type(ty);
        b.set_socket_type(ty);
        UnixSocketState::connect_pair(&a, &b);
        assert_eq!(Socket::write(&*a, b"", None), Ok(0));
        let (_count, waker) = counting_waker();
        let mut cx = Context::from_waker(&waker);
        let mut wait = read_wait(&b);
        assert!(
            matches!(Pin::new(&mut wait).poll(&mut cx), Poll::Pending),
            "{:?}: an empty send woke the reader",
            ty
        );
        let mut poll_in = UnixPollWait {
            sock: &b,
            events: PollEvents::IN,
            sub_id: None,
            until: None,
            timer: None,
            need: 0,
        };
        assert!(Pin::new(&mut poll_in).poll(&mut cx).is_pending());
    }
}

/// The `READABLE | CLOSED` an old datagram peer's `Drop` left behind
/// goes with that peer when the socket disconnects or connects
/// elsewhere; it used to stay, and every read after spun on it.
#[test]
fn forgetting_a_datagram_peer_forgets_its_eof() {
    let _restore = Restore;
    test_interrupt::clear();
    let bound = |path: &str| {
        let s = UnixSocketState::new();
        s.set_socket_type(SocketType::SOCK_DGRAM);
        Socket::bind(&*s, Endpoint::Unix(path.into())).unwrap();
        UnixSocketState::register(path.into(), s.clone()).unwrap();
        s
    };
    let (_count, waker) = counting_waker();
    let mut cx = Context::from_waker(&waker);
    for reconnect in [false, true] {
        let name = |x: &str| alloc::format!("/run/stale-{}{}", x, reconnect as u8);
        let (a, b, c) = (bound(&name("a")), bound(&name("b")), bound(&name("c")));
        a.connect_dgram(&b.bound_path()).unwrap();
        b.connect_dgram(&a.bound_path()).unwrap();
        // The close leaves nothing on a datagram peer's bus any more
        // (`a_datagram_peer_going_away_is_no_eof`); what follows must hold
        // either way.
        drop(a);
        if reconnect {
            b.connect_dgram(&c.bound_path()).unwrap();
        } else {
            Socket::disconnect(&*b).unwrap();
        }
        let mut wait = read_wait(&b);
        assert!(
            matches!(Pin::new(&mut wait).poll(&mut cx), Poll::Pending),
            "reconnect={}: the gone peer's EOF stayed on the bus",
            reconnect
        );
        drop(c);
    }
}

/// A context that takes no waker (a kernel task, a second wait of the
/// thread) keeps the tick: it is all that looks for its signal.
#[test]
fn a_reader_the_thread_does_not_take_keeps_its_tick() {
    let _restore = Restore;
    test_interrupt::clear();
    let sock = UnixSocketState::new();
    let (_count, waker) = counting_waker();
    let mut cx = Context::from_waker(&waker);

    let mut wait = read_wait(&sock);
    assert!(matches!(Pin::new(&mut wait).poll(&mut cx), Poll::Pending));
    assert!(wait.timer.is_some());

    test_interrupt::takes_wakers(true);
    let mut first = read_wait(&sock);
    assert!(matches!(Pin::new(&mut first).poll(&mut cx), Poll::Pending));
    let mut second = read_wait(&sock);
    assert!(matches!(Pin::new(&mut second).poll(&mut cx), Poll::Pending));
    assert!(first.parked && !second.parked);
    assert!(first.timer.is_some(), "the insurance tick");
    assert!(second.timer.is_some());
}

/// A datagram peer's close or `SHUT_WR` ends nothing on this end: a read
/// waits (`EAGAIN` without blocking), and a poll does not say readable
/// (gVisor `ReadOneSideClosed`, `PeerWriteShutdown`,
/// `WriteShutdownPeerRdHupWakeup`). The shut end stays writable by room.
#[test]
fn a_datagram_peer_going_away_is_no_eof() {
    let _restore = Restore;
    test_interrupt::clear();
    let (_count, waker) = counting_waker();
    let mut cx = Context::from_waker(&waker);
    for close in [false, true] {
        let (a, b) = (UnixSocketState::new(), UnixSocketState::new());
        a.set_socket_type(SocketType::SOCK_DGRAM);
        b.set_socket_type(SocketType::SOCK_DGRAM);
        UnixSocketState::connect_pair(&a, &b);
        Socket::write(&*a, b"x", None).unwrap();
        if close {
            drop(a);
        } else {
            Socket::shutdown(&*a, 1).unwrap();
            assert!(Socket::poll(&*a, PollEvents::OUT).1, "room, so writable");
        }
        assert!(Socket::poll(&*b, PollEvents::IN).0, "the queued message");
        let mut buf = [0u8; 4];
        let dontwait = RecvFlags {
            dontwait: true,
            ..RecvFlags::NONE
        };
        let mut read = |buf: &mut [u8]| {
            let mut fut = Box::pin(Socket::recv_msg(&*b, buf, dontwait));
            match fut.as_mut().poll(&mut cx) {
                Poll::Ready((r, ..)) => r,
                Poll::Pending => panic!("a non-blocking read blocked"),
            }
        };
        assert_eq!(read(&mut buf), Ok(1));
        assert_eq!(read(&mut buf), Err(LxError::EAGAIN), "close={}", close);
        assert!(!Socket::poll(&*b, PollEvents::IN).0, "close={}", close);
        let mut wait = read_wait(&b);
        assert!(matches!(Pin::new(&mut wait).poll(&mut cx), Poll::Pending));
    }
}
