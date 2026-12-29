//! The two gates a waiting write looks at again, read off a socket's own
//! state: whether a connect parked on a full listener should look again,
//! and how much room the drain that wakes a message writer must make.

use super::*;

/// A listener holding `queued` connections, taking `backlog`.
fn listener_with(backlog: usize, queued: usize) -> Arc<UnixSocketState> {
    let server = UnixSocketState::new();
    {
        let mut inner = server.inner.lock();
        inner.is_listening = true;
        inner.backlog = backlog;
        for _ in 0..queued {
            inner.accept_queue.push_back(UnixSocketState::new());
        }
    }
    server
}

/// A connect parked on a full listener looks again once the queue has
/// room, and ALSO once there is no listener left to wait for: one that
/// stopped listening or shut its read side would never wake it
/// otherwise, and its next look is what answers with the errno.
#[test]
fn a_connect_looks_again_when_there_is_room_or_no_listener_left() {
    let full = listener_with(1, 2);
    assert!(
        !accept_room(&full.inner.lock()),
        "the queue is over its backlog"
    );

    let room = listener_with(1, 1);
    assert!(accept_room(&room.inner.lock()));

    let gone = listener_with(1, 2);
    gone.inner.lock().is_listening = false;
    assert!(accept_room(&gone.inner.lock()), "it stopped listening");

    let shut = listener_with(1, 2);
    shut.inner.lock().read_closed = true;
    assert!(accept_room(&shut.inner.lock()), "it shut its read side");
}

/// Several message writers park on one queue, each needing a whole
/// message's worth of room: what is kept is the SMALLEST need, so the
/// drain that makes room for the smallest message wakes them. Keeping
/// the first, or the largest, leaves that writer asleep on a queue that
/// has room for it.
#[test]
fn the_room_a_queue_is_asked_for_is_the_smallest_message_waiting() {
    let sock = UnixSocketState::new();
    let mut queue = sock.inner.lock();
    assert_eq!(queue.msg_room_need, 0);

    note_room_need(&mut queue, 100);
    assert_eq!(queue.msg_room_need, 100, "the first need is written down");

    note_room_need(&mut queue, 50);
    assert_eq!(queue.msg_room_need, 50, "a smaller message replaces it");

    note_room_need(&mut queue, 200);
    assert_eq!(queue.msg_room_need, 50, "a larger one does not");
}

/// `WRITABLE` is pulsed, not latched: whoever waits for room is woken
/// (the counter a fresh subscription compares against moves) and the bit
/// is left down, because a latched one turns the next wait into a loop
/// that never sleeps.
#[test]
fn room_is_pulsed_and_leaves_no_bit_behind() {
    let sock = UnixSocketState::new();
    let mut inner = sock.inner.lock();
    let was = inner.eventbus.seq_for(Event::WRITABLE);

    pulse_writable(&mut inner.eventbus);

    assert_eq!(inner.eventbus.seq_for(Event::WRITABLE), was + 1);
    assert!(!inner.eventbus.events().contains(Event::WRITABLE));
}

/// An unconnected datagram socket sends by address; one that has named a
/// default destination with `connect` sends through its peer instead, and
/// one left parked on a full target waits for the drain.
#[test]
fn only_an_unconnected_datagram_socket_sends_by_address() {
    let sock = UnixSocketState::new();
    sock.set_socket_type(SocketType::SOCK_DGRAM);
    assert!(sock.inner.lock().may_send_by_address());

    let target = UnixSocketState::new();
    sock.inner.lock().peer = Some(Arc::downgrade(&target.inner));
    assert!(
        !sock.inner.lock().may_send_by_address(),
        "it has a destination of its own"
    );

    sock.inner.lock().peer = None;
    sock.inner.lock().waiting_room = true;
    assert!(
        !sock.inner.lock().may_send_by_address(),
        "it waits for a full target to drain"
    );

    let stream = UnixSocketState::new();
    assert!(!stream.inner.lock().may_send_by_address());
}

/// The other end is gone when it said it will send no more, even though
/// it is still there, and when it is no longer there at all. A datagram
/// socket that named a destination with `connect` loses it too: only an
/// unconnected one has no other end to lose.
#[test]
fn the_other_end_is_gone_when_it_finished_or_when_it_is_no_longer_there() {
    // Still there, and it shut its write side.
    let a = UnixSocketState::new();
    let b = UnixSocketState::new();
    UnixSocketState::connect_pair(&a, &b);
    assert!(!a.inner.lock().peer_gone());
    Socket::shutdown(&*b, 1).unwrap();
    assert!(a.inner.lock().peer_gone(), "it will send no more");

    // A datagram socket whose named destination goes away: its drop left
    // no mark on us, because the connect was one way.
    let path = "/run/dgram-peer-gone-test";
    let target = UnixSocketState::new();
    target.set_socket_type(SocketType::SOCK_DGRAM);
    UnixSocketState::register(String::from(path), target.clone()).unwrap();
    let sender = UnixSocketState::new();
    sender.set_socket_type(SocketType::SOCK_DGRAM);
    sender.connect_dgram(path).unwrap();
    assert!(!sender.inner.lock().peer_gone());
    UnixSocketState::unregister(path);
    drop(target);
    assert!(!sender.inner.lock().peer_closed, "nobody marked us");
    assert!(sender.inner.lock().peer_gone(), "there is nobody there");

    // One that never connected receives from whoever sends to it.
    let open = UnixSocketState::new();
    open.set_socket_type(SocketType::SOCK_DGRAM);
    assert!(!open.inner.lock().peer_gone());
}

/// `READABLE` and `CLOSED` are taken down only when nothing backs them.
/// A shut read side and a lost peer both still back them: clearing them
/// there turns a blocked read or a poll into a loop that never sleeps,
/// because the bus is latched and a subscription fires at once on a set
/// bit.
#[test]
fn a_shut_read_side_and_a_lost_peer_keep_their_bits_up() {
    let readable = |sock: &Arc<UnixSocketState>| {
        sock.inner
            .lock()
            .eventbus
            .events()
            .contains(Event::READABLE)
    };

    // Nothing backs them: down they go.
    let plain = UnixSocketState::new();
    let other = UnixSocketState::new();
    UnixSocketState::connect_pair(&plain, &other);
    plain
        .inner
        .lock()
        .eventbus
        .set(Event::READABLE | Event::CLOSED);
    plain.inner.lock().clear_stale_readable();
    assert!(!readable(&plain));
    assert!(!plain.inner.lock().eventbus.events().contains(Event::CLOSED));

    // Its read side is shut: a reader must still be told the end.
    let shut = UnixSocketState::new();
    let peer = UnixSocketState::new();
    UnixSocketState::connect_pair(&shut, &peer);
    shut.inner.lock().read_closed = true;
    shut.inner.lock().eventbus.set(Event::READABLE);
    shut.inner.lock().clear_stale_readable();
    assert!(readable(&shut), "a shut read side reads as the end");

    // Its peer is gone.
    let orphan = UnixSocketState::new();
    let going = UnixSocketState::new();
    UnixSocketState::connect_pair(&orphan, &going);
    drop(going);
    orphan.inner.lock().eventbus.set(Event::READABLE);
    orphan.inner.lock().clear_stale_readable();
    assert!(readable(&orphan), "a lost peer reads as the end");
}

/// Waking the senders parked on a drained target both clears their wait
/// and pulses their room: clearing it without the pulse leaves them
/// asleep, and the pulse without clearing it leaves them unable to send.
#[test]
fn the_senders_a_drain_wakes_are_cleared_and_pulsed() {
    let sender = UnixSocketState::new();
    sender.set_socket_type(SocketType::SOCK_DGRAM);
    sender.inner.lock().waiting_room = true;
    let was = sender.inner.lock().eventbus.seq_for(Event::WRITABLE);

    wake_room_waiters(alloc::vec![Arc::downgrade(&sender.inner)]);

    let inner = sender.inner.lock();
    assert!(!inner.waiting_room, "it no longer waits for room");
    assert_eq!(inner.eventbus.seq_for(Event::WRITABLE), was + 1);
}

/// Only an unconnected datagram socket parks on a full target's list: one
/// that named a destination with `connect` sends through its peer, and
/// parking it there would leave it waiting for a drain of somebody
/// else's queue.
#[test]
fn a_socket_that_sends_through_a_peer_does_not_park_on_a_targets_list() {
    let target = UnixSocketState::new();
    target.set_socket_type(SocketType::SOCK_DGRAM);
    target.make_roomy();
    // With room, the park is undone at once: this one is full.
    target.inner.lock().buffer.push_back(0);

    let sender = UnixSocketState::new();
    sender.set_socket_type(SocketType::SOCK_DGRAM);
    let elsewhere = UnixSocketState::new();
    sender.inner.lock().peer = Some(Arc::downgrade(&elsewhere.inner));

    sender.wait_for_room(&target.inner, UNIX_STREAM_BUF_MAX, true);
    assert!(!sender.inner.lock().waiting_room);

    // Unconnected, it does park.
    sender.inner.lock().peer = None;
    sender.wait_for_room(&target.inner, UNIX_STREAM_BUF_MAX, true);
    assert!(sender.inner.lock().waiting_room);

    // And the park is undone at once against a target that has the room
    // after all: the drain may have run between the failed send and the
    // park, and its wake would be lost under our late park.
    // Exactly the room it needs is room enough.
    sender.inner.lock().waiting_room = false;
    target.inner.lock().buffer.clear();
    for _ in 0..UNIX_STREAM_BUF_MAX - 8 {
        target.inner.lock().buffer.push_back(0);
    }
    assert_eq!(target.inner.lock().send_space(), 8);
    sender.wait_for_room(&target.inner, 8, true);
    assert!(!sender.inner.lock().waiting_room, "there is room after all");
}

/// Bytes waiting to be read, and a connection waiting to be accepted,
/// both back `READABLE` too: taking the bit down over them loses the
/// wake for a reader or an `accept` that is already parked.
#[test]
fn queued_bytes_and_a_waiting_connection_keep_readable_up() {
    let readable = |sock: &Arc<UnixSocketState>| {
        sock.inner
            .lock()
            .eventbus
            .events()
            .contains(Event::READABLE)
    };

    let with_bytes = UnixSocketState::new();
    let peer = UnixSocketState::new();
    UnixSocketState::connect_pair(&with_bytes, &peer);
    with_bytes.inner.lock().buffer.push_back(7);
    with_bytes.inner.lock().eventbus.set(Event::READABLE);
    with_bytes.inner.lock().clear_stale_readable();
    assert!(readable(&with_bytes), "there are bytes to read");

    let listener = UnixSocketState::new();
    let other = UnixSocketState::new();
    UnixSocketState::connect_pair(&listener, &other);
    listener.inner.lock().is_listening = true;
    listener
        .inner
        .lock()
        .accept_queue
        .push_back(UnixSocketState::new());
    listener.inner.lock().eventbus.set(Event::READABLE);
    listener.inner.lock().clear_stale_readable();
    assert!(readable(&listener), "there is a connection to accept");
}

/// A datagram socket may always send to its OWN address, even when it
/// named another destination with `connect`: the rule that a socket
/// connected elsewhere refuses others is about the TARGET's peer, and
/// the target here is the sender itself.
#[async_std::test]
async fn a_datagram_socket_may_always_send_to_its_own_address() {
    let path = "/run/dgram-self-send-test";
    let me = UnixSocketState::new();
    me.set_socket_type(SocketType::SOCK_DGRAM);
    Socket::bind(&*me, Endpoint::Unix(path.into())).unwrap();
    UnixSocketState::register(String::from(path), me.clone()).unwrap();

    // It names somewhere else as its default destination.
    let elsewhere = UnixSocketState::new();
    elsewhere.set_socket_type(SocketType::SOCK_DGRAM);
    me.inner.lock().peer = Some(Arc::downgrade(&elsewhere.inner));

    assert_eq!(
        Socket::write(&*me, b"to myself", Some(Endpoint::Unix(path.into()))),
        Ok(9)
    );
    let mut buf = [0u8; 16];
    let got = Socket::read(&*me, &mut buf).await.0.expect("read");
    assert_eq!(&buf[..got], b"to myself");
    UnixSocketState::unregister(path);
}

/// `/proc/net/unix` lists the bound names in order of path, so that two
/// reads of the file agree: the registry itself hands them over in no
/// order of its own.
#[test]
fn the_listing_of_bound_names_is_sorted_by_path() {
    let tags = [
        "/run/zz-sort-test",
        "/run/aa-sort-test",
        "/run/mm-sort-test",
    ];
    let socks: alloc::vec::Vec<_> = tags
        .iter()
        .map(|path| {
            let sock = UnixSocketState::new();
            UnixSocketState::register(String::from(*path), sock.clone()).unwrap();
            sock
        })
        .collect();

    let listed: alloc::vec::Vec<String> = registry_snapshot()
        .into_iter()
        .map(|(path, ..)| path)
        .filter(|path| path.ends_with("-sort-test"))
        .collect();
    assert_eq!(
        listed,
        [
            "/run/aa-sort-test",
            "/run/mm-sort-test",
            "/run/zz-sort-test"
        ]
    );

    drop(socks);
    for path in tags {
        UnixSocketState::unregister(path);
    }
}
