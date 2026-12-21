//! What becomes of a stream socket when the stack that served it dies:
//! the connection it was making is told to the next stack, the port it
//! held under that stack's numbers is let go of once, and the rest is
//! answered `ENETDOWN`.

use super::*;

/// A socket in `phase`, connecting to somewhere, with `redial` to tell
/// the next stack when there is one.
fn a_socket(phase: Phase, redial: Option<Vec<u8>>) -> Arc<Stream> {
    let mut inner = Inner::new(phase);
    inner.credit = 5;
    inner.remote = Some(IpEndpoint::new(
        IpAddress::Ipv4(Ipv4Address::new(10, 0, 9, 1)),
        80,
    ));
    inner.redial = redial;
    Stream::new(inner, false)
}

/// A `CONNECT` the dead stack never answered is kept for the next stack,
/// and nothing else moves: the socket is still connecting and has no
/// error, because the connection may still be made.
#[test]
fn a_connect_in_flight_is_kept_for_the_next_stack() {
    let stream = a_socket(Phase::Connecting, Some(vec![1, 2, 3]));
    stream.lose();
    let inner = stream.inner.lock();
    assert!(inner.stranded);
    assert_eq!(inner.phase, Phase::Connecting);
    assert_eq!(inner.error, None);
}

/// Without a `CONNECT` to tell again, the socket that was connecting
/// goes back to being new, not to being over: a `connect` on it is
/// allowed again. Its answer is `ENETDOWN` and it has no credit left.
#[test]
fn a_socket_connecting_with_nothing_to_tell_again_goes_back_to_new() {
    let stream = a_socket(Phase::Connecting, None);
    stream.lose();
    let inner = stream.inner.lock();
    assert!(!inner.stranded);
    assert_eq!(inner.phase, Phase::Fresh);
    assert_eq!(inner.remote, None);
    assert_eq!(inner.credit, 0, "the dead stack takes no more bytes");
    assert_eq!(inner.error, Some(LxError::ENETDOWN));
}

/// A connection that was made is over, and takes no more bytes.
#[test]
fn a_connected_socket_is_over_once_its_stack_is_gone() {
    let stream = a_socket(Phase::Open, None);
    stream.lose();
    let inner = stream.inner.lock();
    assert_eq!(inner.phase, Phase::Over);
    assert_eq!(inner.credit, 0);
    assert_eq!(inner.error, Some(LxError::ENETDOWN));
}

/// The port is let go of once: a second stack that dies must not free
/// the same port again, because by then it can be another socket's.
#[test]
fn a_port_is_let_go_of_once() {
    let stream = a_socket(Phase::Open, None);
    {
        let mut inner = stream.inner.lock();
        inner.port = Some(49152);
        inner.holds_port = true;
    }
    assert_eq!(stream.let_go_of_port(), Some(49152));
    assert_eq!(stream.let_go_of_port(), None);
    assert!(!stream.inner.lock().holds_port);
}

/// A socket that has a port number but does not hold it in the table
/// (a connection that arrived on a listener holds the listener's) lets
/// go of nothing.
#[test]
fn a_port_that_is_not_held_here_is_not_let_go_of() {
    let stream = a_socket(Phase::Open, None);
    {
        let mut inner = stream.inner.lock();
        inner.port = Some(49152);
        inner.holds_port = false;
    }
    assert_eq!(stream.let_go_of_port(), None);
}

/// The kept `CONNECT` goes to ONE stack: if that stack dies too, the
/// socket is stranded again by `lose`, not by what was left over.
#[test]
fn the_kept_connect_is_told_to_one_stack_only() {
    let stream = a_socket(Phase::Connecting, Some(vec![1, 2, 3]));
    stream.lose();
    assert_eq!(stream.redial_now(), Some(vec![1, 2, 3]));
    assert_eq!(stream.redial_now(), None);
    assert!(!stream.inner.lock().stranded);
}

/// A socket that is no longer connecting is told to no stack again, even
/// when it was stranded: its `connect` was answered in between.
#[test]
fn a_socket_that_stopped_connecting_is_not_told_again() {
    let stream = a_socket(Phase::Connecting, Some(vec![1, 2, 3]));
    stream.lose();
    stream.inner.lock().phase = Phase::Open;
    assert_eq!(stream.redial_now(), None);
    assert!(!stream.inner.lock().stranded);
}
