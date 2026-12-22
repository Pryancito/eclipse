//! What a listening socket is for the stack: whether the stack is told
//! of it at all, and which `LISTEN` it is told.

use super::super::tests::stack;
use super::*;
use crate::net::NET_TEST_LOCK as LOCK;

/// A listener, of IPv6 when `v6`, bound to `bound`.
fn a_listener(v6: bool, bound: Option<IpAddress>) -> Arc<Stream> {
    let mut inner = Inner::new(Phase::Listening);
    inner.bound = bound;
    Stream::new(inner, v6)
}

/// Only a socket that listens is listened for, and only when it listens
/// for what comes from outside: one bound to `127.0.0.1` takes the
/// connections of this machine alone, which the stack is not told of.
#[test]
fn the_stack_is_told_of_a_listener_that_is_not_of_this_machine_alone() {
    let stream = a_listener(false, None);
    assert!(stream.listens_for_the_stack());

    stream.inner.lock().phase = Phase::Fresh;
    assert!(!stream.listens_for_the_stack(), "it is not listening yet");

    stream.inner.lock().phase = Phase::Listening;
    stream.inner.lock().here = Some(Ipv4Address::new(127, 0, 0, 1));
    assert!(!stream.listens_for_the_stack(), "of this machine alone");
}

/// An `AF_INET6` socket bound to an address of IPv4 (`::ffff:10.0.9.1`)
/// listens for IPv4 and is told so: the address that follows the message
/// is four bytes, and a `LISTEN` of IPv6 would read them as sixteen.
#[test]
fn a_v6_socket_bound_to_an_address_of_v4_listens_as_v4() {
    let at = Ipv4Address::new(10, 0, 9, 1);
    let stream = a_listener(true, Some(IpAddress::Ipv4(at)));

    let mut want = listen_message(7, 8080, LISTEN_BACKLOG, STREAM_WINDOW as u32);
    want.extend_from_slice(&at.0);
    assert_eq!(stream.listen_message(7, 8080), want);
}

/// With no address of its own, an `AF_INET6` socket listens for both
/// versions, and one told to carry IPv6 alone for that one.
#[test]
fn a_v6_socket_with_no_address_listens_for_what_it_was_told_to() {
    let stream = a_listener(true, None);
    assert_eq!(
        stream.listen_message(7, 8080),
        listen6_message(7, 8080, LISTEN_BACKLOG, STREAM_WINDOW as u32)
    );

    stream.inner.lock().only6 = true;
    assert_eq!(
        stream.listen_message(7, 8080),
        listen6only_message(7, 8080, LISTEN_BACKLOG, STREAM_WINDOW as u32)
    );
}

/// What `/proc/net/tcp` lists: a connection that is over is in no table
/// of the machine's, and a listener has no end to show, whatever the
/// connect that failed on it left behind.
#[test]
fn what_is_listed_leaves_out_what_is_over_and_a_listeners_far_end() {
    let _lock = LOCK.lock();
    let stack = stack();

    assert_eq!(
        Stream::new(Inner::new(Phase::Over), false).listed(&stack.link),
        None
    );
    assert_eq!(
        Stream::new(Inner::new(Phase::Fresh), false).listed(&stack.link),
        None
    );

    let mut inner = Inner::new(Phase::Listening);
    inner.port = Some(8080);
    inner.remote = Some(IpEndpoint::new(
        IpAddress::Ipv4(Ipv4Address::new(10, 0, 9, 1)),
        80,
    ));
    let listed = Stream::new(inner, false).listed(&stack.link).unwrap();
    assert_eq!(listed.state, TCP_LISTEN);
    assert_eq!(listed.remote, None, "a listener has no far end");
    assert_eq!(listed.local.port, 8080);
}
