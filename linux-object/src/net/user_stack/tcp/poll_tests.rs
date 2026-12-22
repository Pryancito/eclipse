//! What a stream socket answers a poll with, and what its receive queue
//! keeps: the parts that are read off an `Inner` directly, where a socket
//! against the stack cannot be put in the phase that is asked about.

use super::*;

/// An `Inner` in `phase`, with nothing in it.
fn inner_in(phase: Phase) -> Inner {
    Inner::new(phase)
}

/// A connection that arrived and nobody accepted yet.
fn a_waiting_connection() -> (u64, Arc<Stream>) {
    (7, Stream::new(Inner::new(Phase::Open), false))
}

/// A listener is readable when a connection is there to accept, and not
/// when the queue is empty: an `accept` on an idle listener waits.
#[test]
fn a_listener_is_readable_only_once_a_connection_is_waiting() {
    let mut inner = inner_in(Phase::Listening);
    assert!(
        !readable(&inner),
        "an idle listener says a read would not wait"
    );
    inner.waiting.push_back(a_waiting_connection());
    assert!(readable(&inner));
    inner.waiting.pop_front();
    assert!(!readable(&inner));
}

/// A connected socket has room when the stack still takes bytes, and
/// also once this end said it sends no more: then a write answers
/// `EPIPE` instead of waiting for credit that will never come.
#[test]
fn a_connected_socket_has_room_with_credit_or_with_its_write_side_closed() {
    let mut inner = inner_in(Phase::Open);
    assert!(!writable(&inner), "no credit and the write side open");

    inner.credit = 1;
    assert!(writable(&inner));

    inner.credit = 0;
    inner.write_closed = true;
    assert!(writable(&inner), "a closed write side must not wait");
}

/// Each phase answers for itself: a socket whose `CONNECT` is still out
/// has no room (a write waits), and one that was never connected or is
/// over has, so a write answers at once.
#[test]
fn the_phases_that_have_room_are_the_ones_that_answer_a_write_at_once() {
    assert!(!writable(&inner_in(Phase::Connecting)));
    assert!(!writable(&inner_in(Phase::Listening)));
    assert!(writable(&inner_in(Phase::Fresh)));
    assert!(writable(&inner_in(Phase::Over)));
}

/// A socket that is connecting answers that a read would wait, whatever
/// is in it: what arrives before the answer does not make it readable.
#[test]
fn a_connecting_socket_is_not_readable_even_with_bytes_in_it() {
    let mut inner = inner_in(Phase::Connecting);
    inner.queue(b"too early");
    inner.eof = true;
    assert!(!readable(&inner));
}

/// The stack is told what it may send half a window at a time, by the
/// bytes that left the queue, not by the number of reads.
#[test]
fn the_window_is_told_by_the_bytes_read_not_by_the_reads() {
    let mut inner = inner_in(Phase::Open);
    let half = STREAM_WINDOW / 2;
    assert_eq!(inner.consumed(half - 1), None);
    assert_eq!(inner.consumed(1), Some(half as u32));
    // And it starts over from nothing.
    assert_eq!(inner.consumed(1), None);
    assert_eq!(inner.unsaid, 1);
}

/// The piece kept empty for the bytes that come next is the FIRST small
/// one read whole, not the last: the one already kept is not thrown away
/// for another.
#[test]
fn the_spare_piece_is_the_first_one_kept_not_the_last() {
    let mut inner = inner_in(Phase::Open);
    inner.queue(b"ab");
    inner.queue(b"cdefg");
    let mut buf = [0u8; 16];
    assert_eq!(inner.copy_out(&mut buf, true), 7);
    assert_eq!(&buf[..7], b"abcdefg");
    assert_eq!(inner.spare.as_ref().map(Vec::capacity), Some(2));
}

/// What is kept is the piece, not what was in it: the bytes that come
/// next are the ones that come out.
#[test]
fn the_spare_piece_is_kept_empty() {
    let mut inner = inner_in(Phase::Open);
    inner.queue(b"ab");
    let mut buf = [0u8; 16];
    assert_eq!(inner.copy_out(&mut buf, true), 2);
    assert_eq!(inner.spare.as_ref().map(Vec::len), Some(0));

    inner.queue(b"xy");
    assert_eq!(inner.queued, 2);
    assert_eq!(inner.chunks[0].len(), 2);
    assert_eq!(inner.copy_out(&mut buf, true), 2);
    assert_eq!(&buf[..2], b"xy");
}

/// The address a socket's port is held at: the one of this machine it
/// was bound to when it was, and the card's otherwise. A socket bound to
/// `127.0.0.1` holds its port there, not at the card, so another socket
/// can have the same port at the card.
#[test]
fn a_port_is_held_at_the_loopback_address_before_the_cards() {
    let home = Ipv4Address::new(127, 0, 0, 1);
    let card = IpAddress::Ipv4(Ipv4Address::new(10, 0, 9, 1));

    let mut inner = inner_in(Phase::Fresh);
    assert_eq!(whose(&inner), None);

    inner.bound = Some(card);
    assert_eq!(whose(&inner), Some(card));

    inner.here = Some(home);
    assert_eq!(
        whose(&inner),
        Some(IpAddress::Ipv4(home)),
        "the loopback comes first"
    );

    inner.bound = None;
    assert_eq!(whose(&inner), Some(IpAddress::Ipv4(home)));
}

/// What the bus says comes from the socket, bit by bit: what a read
/// answers is `READABLE`, what a write answers is `WRITABLE`, and an
/// error of its own is `ERROR`. Swap two of them and a program waiting
/// to write waits for bytes instead.
#[test]
fn the_bus_says_one_bit_for_each_thing_the_socket_answers() {
    let mut inner = Inner::new(Phase::Open);
    inner.queue(b"hi");
    inner.credit = 0;
    inner.error = Some(LxError::ECONNRESET);
    let stream = Stream::new(inner, false);
    assert_eq!(stream.bus.lock().events(), Event::READABLE | Event::ERROR);

    let mut inner = Inner::new(Phase::Open);
    inner.credit = 8;
    let stream = Stream::new(inner, false);
    assert_eq!(stream.bus.lock().events(), Event::WRITABLE);
}

/// Bytes that land on a socket that already had some do not move the
/// level, and an edge-triggered waiter is still owed an event for them:
/// what just happened is said again, and what did not is not said twice.
#[test]
fn what_just_happened_is_published_again_and_nothing_else_is() {
    let mut inner = Inner::new(Phase::Open);
    inner.queue(b"first");
    let stream = Stream::new(inner, false);
    let said = |stream: &Arc<Stream>| stream.bus.lock().seq_for(Event::READABLE);
    let was = said(&stream);

    // Said over with nothing new: the level did not move and neither does
    // the counter an edge-triggered waiter reads.
    stream.sync(&stream.inner.lock(), Event::empty());
    assert_eq!(said(&stream), was, "nothing new was published");

    // More bytes on a socket that was readable already: said again.
    stream.inner.lock().queue(b"more");
    stream.sync(&stream.inner.lock(), Event::READABLE);
    assert_eq!(said(&stream), was + 1);
    assert_eq!(stream.bus.lock().events(), Event::READABLE);
}

/// A read that starts part way into the first piece and runs on into the
/// next takes the next whole: where the first piece was read up to is not
/// where the next one starts.
#[test]
fn a_read_across_two_pieces_starts_the_second_one_at_its_beginning() {
    let mut inner = Inner::new(Phase::Open);
    inner.queue(b"abc");
    inner.queue(b"de");
    let mut buf = [0u8; 8];
    assert_eq!(inner.copy_out(&mut buf[..2], true), 2);
    assert_eq!(&buf[..2], b"ab");

    assert_eq!(inner.copy_out(&mut buf, true), 3);
    assert_eq!(&buf[..3], b"cde");
    assert_eq!(inner.queued, 0);
}
