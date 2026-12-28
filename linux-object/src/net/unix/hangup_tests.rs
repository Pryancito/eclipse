//! `POLLHUP`, `POLLOUT` with no peer, `getpeername` after the peer's close
//! and `send` after `shutdown` on a socket that never had a peer: what
//! sortix os-test's `unix` suite found different from Linux. Each answer is
//! Linux 6.18's (`unix_poll`, `unix_getname`, `unix_stream_sendmsg`).
use super::*;
use crate::fs::FileLike;

fn status(s: &UnixSocketState) -> (bool, bool, bool) {
    let st = FileLike::poll(s, PollEvents::IN | PollEvents::OUT).unwrap();
    (st.read, st.write, st.hangup)
}

fn pair() -> (Arc<UnixSocketState>, Arc<UnixSocketState>) {
    let a = UnixSocketState::new();
    let b = UnixSocketState::new();
    UnixSocketState::connect_pair(&a, &b);
    (a, b)
}

/// A stream socket in `TCP_CLOSE`: `POLLOUT | POLLHUP`, as `unix/poll` and
/// `unix/bind-poll` read it. It answered nothing at all, so a `poll` on it
/// slept out its whole timeout.
#[test]
fn a_stream_socket_that_never_connected_is_writable_and_hung_up() {
    let s = UnixSocketState::new();
    assert_eq!(status(&s), (false, true, true));
}

/// A listener is never writable; shut down both ways it is `POLLIN |
/// POLLHUP` (`unix/bind-listen-shutdown-rw-poll`).
#[test]
fn a_listener_shut_down_both_ways_is_readable_and_hung_up() {
    let s = UnixSocketState::new();
    s.inner.lock().is_listening = true;
    assert_eq!(status(&s), (false, false, false), "a quiet listener");
    Socket::shutdown(&*s, 2).unwrap();
    assert_eq!(status(&s), (true, false, true));
}

/// The peer's close shuts both directions of this end (`skpair->sk_shutdown
/// = SHUTDOWN_MASK`): `POLLIN | POLLOUT | POLLHUP`
/// (`unix/socketpair-server-close-client-poll`). It was `POLLIN` alone, and
/// an event loop waiting for the hangup never saw one.
#[test]
fn the_peers_close_is_a_hangup_and_still_writable() {
    let (a, b) = pair();
    assert_eq!(status(&a), (false, true, false));
    drop(b);
    assert_eq!(status(&a), (true, true, true));
}

/// One end's `SHUT_RDWR` hangs up both: its own two halves, and on the
/// other end the receive half (its `SHUT_WR`) and the send half (its
/// `SHUT_RD`).
#[test]
fn shutting_down_both_ways_hangs_up_both_ends() {
    let (a, b) = pair();
    Socket::shutdown(&*a, 2).unwrap();
    assert_eq!(status(&a), (true, true, true));
    assert_eq!(status(&b), (true, true, true));
}

/// Half a shutdown is not a hangup: the other end can still be read from.
#[test]
fn half_a_shutdown_is_no_hangup() {
    let (a, b) = pair();
    Socket::shutdown(&*a, 1).unwrap();
    assert!(!status(&a).2, "a can still read");
    assert_eq!(
        status(&b),
        (true, true, false),
        "b reads EOF and can still write"
    );
}

/// A datagram socket's hangup is its own `shutdown` only: a connected
/// peer's close is not one (`unix_dgram_poll`).
#[test]
fn a_datagram_socket_hangs_up_only_by_its_own_shutdown() {
    let (a, b) = pair();
    a.set_socket_type(SocketType::SOCK_DGRAM);
    b.set_socket_type(SocketType::SOCK_DGRAM);
    drop(b);
    assert!(!status(&a).2);
    Socket::shutdown(&*a, 2).unwrap();
    assert!(status(&a).2);
}

/// `unix_peer` outlives the peer: `getpeername` goes on naming it
/// (`unix/client-server-close-getpeername`), where it was `ENOTCONN`.
#[test]
fn getpeername_names_a_peer_that_has_closed() {
    let a = UnixSocketState::new();
    let b = UnixSocketState::new();
    b.inner.lock().path = String::from("/tmp/peer");
    UnixSocketState::connect_pair(&a, &b);
    drop(b);
    assert!(
        matches!(Socket::remote_endpoint(&*a), Some(Endpoint::Unix(p)) if p == "/tmp/peer"),
        "the closed peer is still named"
    );
    assert!(
        Socket::remote_endpoint(&*UnixSocketState::new()).is_none(),
        "never connected"
    );
}

/// `unix_stream_sendmsg` asks for a peer before it looks at
/// `SEND_SHUTDOWN`: `ENOTCONN` for a socket that never had one
/// (`unix/shutdown-rw-send`), `EPIPE` for one that did.
#[test]
fn a_send_after_shutdown_is_enotconn_without_a_peer_and_epipe_with_one() {
    let s = UnixSocketState::new();
    Socket::shutdown(&*s, 2).unwrap();
    assert_eq!(Socket::write(&*s, b"x", None), Err(LxError::ENOTCONN));
    let (a, _b) = pair();
    Socket::shutdown(&*a, 1).unwrap();
    assert_eq!(Socket::write(&*a, b"x", None), Err(LxError::EPIPE));
}
