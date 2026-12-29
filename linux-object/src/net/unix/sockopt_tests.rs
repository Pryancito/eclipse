//! The `SOL_SOCKET` options a unix socket keeps, as Linux's `sock_setsockopt`
//! keeps them for every family: `SO_REUSEADDR` reads back what was set, and
//! `SO_RCVTIMEO` / `SO_SNDTIMEO` end a read, an `accept` or a write that
//! found no room with `EAGAIN` once they run out (`sock_rcvtimeo`,
//! `sock_sndtimeo`), where they used to be taken and forgotten and the wait
//! went on for good.

extern crate std;

use super::*;
use core::time::Duration;

const SOL_SOCKET: usize = 1;
const SO_REUSEADDR: usize = 2;
const SO_RCVTIMEO: usize = 20;
const SO_SNDTIMEO: usize = 21;

fn timeval(sec: i64, usec: i64) -> [u8; 16] {
    let mut tv = [0u8; 16];
    tv[..8].copy_from_slice(&sec.to_ne_bytes());
    tv[8..].copy_from_slice(&usec.to_ne_bytes());
    tv
}

fn pair() -> (Arc<UnixSocketState>, Arc<UnixSocketState>) {
    let a = UnixSocketState::new();
    let b = UnixSocketState::new();
    UnixSocketState::connect_pair(&a, &b);
    (a, b)
}

/// `SO_KEEPALIVE` and `SO_BROADCAST` are kept as on any socket, and
/// `SO_REUSEPORT` on is `EOPNOTSUPP` for one that is not inet (off is fine).
#[test]
fn the_other_flags_are_kept_and_reuseport_is_inets() {
    let (a, _b) = pair();
    for (opt, get) in [
        (9usize, Socket::so_keepalive as fn(&UnixSocketState) -> bool),
        (6, Socket::so_broadcast),
    ] {
        assert!(!get(&a), "{}", opt);
        assert_eq!(
            Socket::setsockopt(&*a, SOL_SOCKET, opt, &1i32.to_ne_bytes()),
            Ok(0)
        );
        assert!(get(&a), "{}", opt);
        assert_eq!(
            Socket::setsockopt(&*a, SOL_SOCKET, opt, &0i32.to_ne_bytes()),
            Ok(0)
        );
        assert!(!get(&a), "{}", opt);
    }
    assert_eq!(
        Socket::setsockopt(&*a, SOL_SOCKET, 15, &1i32.to_ne_bytes()),
        Err(LxError::EOPNOTSUPP)
    );
    assert_eq!(
        Socket::setsockopt(&*a, SOL_SOCKET, 15, &0i32.to_ne_bytes()),
        Ok(0)
    );
    assert!(!Socket::so_reuseport(&*a));
}

/// `SO_REUSEADDR` reads back what was set, per end, and off by default.
#[test]
fn reuseaddr_reads_back_what_was_set_on_that_end() {
    let (a, b) = pair();
    assert!(!Socket::so_reuseaddr(&*a));
    assert_eq!(
        Socket::setsockopt(&*a, SOL_SOCKET, SO_REUSEADDR, &1i32.to_ne_bytes()),
        Ok(0)
    );
    assert!(Socket::so_reuseaddr(&*a));
    assert!(!Socket::so_reuseaddr(&*b), "the peer never asked");
    assert_eq!(
        Socket::setsockopt(&*a, SOL_SOCKET, SO_REUSEADDR, &0i32.to_ne_bytes()),
        Ok(0)
    );
    assert!(!Socket::so_reuseaddr(&*a));
    // An int, or EINVAL, as before.
    assert_eq!(
        Socket::setsockopt(&*a, SOL_SOCKET, SO_REUSEADDR, &[1u8]),
        Err(LxError::EINVAL)
    );
}

/// The two timeouts read back as the `struct timeval` that was set, and a
/// `tv_usec` outside `0..1000000` is `EDOM` (`sock_set_timeout`).
#[test]
fn the_timeouts_read_back_as_set_and_a_bad_usec_is_edom() {
    let (a, _b) = pair();
    assert_eq!(Socket::so_rcvtimeo(&*a), [0; 16]);
    assert_eq!(Socket::so_sndtimeo(&*a), [0; 16]);
    let tv = timeval(2, 500_000);
    assert_eq!(Socket::setsockopt(&*a, SOL_SOCKET, SO_RCVTIMEO, &tv), Ok(0));
    assert_eq!(Socket::so_rcvtimeo(&*a), tv);
    assert_eq!(Socket::so_sndtimeo(&*a), [0; 16], "the other one is apart");
    let tv2 = timeval(0, 7);
    assert_eq!(
        Socket::setsockopt(&*a, SOL_SOCKET, SO_SNDTIMEO, &tv2),
        Ok(0)
    );
    assert_eq!(Socket::so_sndtimeo(&*a), tv2);
    assert_eq!(
        Socket::setsockopt(&*a, SOL_SOCKET, SO_RCVTIMEO, &timeval(1, 1_000_000)),
        Err(LxError::EDOM)
    );
    assert_eq!(
        Socket::so_rcvtimeo(&*a),
        tv,
        "a refused one changes nothing"
    );
}

/// A read with nothing coming ends with `EAGAIN` once `SO_RCVTIMEO` runs
/// out, not before, and data that is there is read whatever the timeout.
#[test]
fn a_read_with_nothing_coming_ends_when_its_timeout_does() {
    let (a, b) = pair();
    Socket::setsockopt(&*a, SOL_SOCKET, SO_RCVTIMEO, &timeval(0, 50_000)).unwrap();
    let started = std::time::Instant::now();
    let mut buf = [0u8; 4];
    let (r, _) = async_std::task::block_on(Socket::read(&*a, &mut buf));
    let took = started.elapsed();
    assert_eq!(r, Err(LxError::EAGAIN));
    assert!(
        took >= Duration::from_millis(50),
        "gave up after {:?}",
        took
    );
    assert!(took < Duration::from_secs(5), "waited {:?}", took);

    Socket::write(&*b, b"hi", None).unwrap();
    let (r, _) = async_std::task::block_on(Socket::read(&*a, &mut buf));
    assert_eq!(r, Ok(2));
}

/// An `accept` with no client ends with `EAGAIN` once `SO_RCVTIMEO` runs
/// out (`inet_csk_accept` and `unix_accept` both wait `sock_rcvtimeo`).
#[test]
fn an_accept_with_no_client_ends_when_its_timeout_does() {
    let l = UnixSocketState::new();
    Socket::bind(&*l, Endpoint::Unix(String::from("/tmp/timeo-accept.sock"))).unwrap();
    Socket::listen(&*l).unwrap();
    Socket::setsockopt(&*l, SOL_SOCKET, SO_RCVTIMEO, &timeval(0, 30_000)).unwrap();
    let started = std::time::Instant::now();
    let r = async_std::task::block_on(Socket::accept(&*l)).map(|_| ());
    let took = started.elapsed();
    assert_eq!(r.err(), Some(LxError::EAGAIN));
    assert!(
        took >= Duration::from_millis(30),
        "gave up after {:?}",
        took
    );
}

/// A write that found the peer's queue full waits for room until
/// `SO_SNDTIMEO` runs out, then the wait answers `EAGAIN`.
#[test]
fn a_write_wait_for_room_ends_when_its_timeout_does() {
    let (a, _b) = pair();
    let chunk = alloc::vec![7u8; 1 << 20];
    while Socket::write(&*a, &chunk, None).is_ok() {}
    Socket::setsockopt(&*a, SOL_SOCKET, SO_SNDTIMEO, &timeval(0, 30_000)).unwrap();
    let started = std::time::Instant::now();
    let r = async_std::task::block_on(FileLike::async_poll(&*a, PollEvents::OUT));
    let took = started.elapsed();
    assert_eq!(r.err(), Some(LxError::EAGAIN));
    assert!(
        took >= Duration::from_millis(30),
        "gave up after {:?}",
        took
    );
}

/// With no timeout set the waits are what they were: a wait for room that
/// gets it resolves with the socket writable.
#[test]
fn with_no_timeout_a_wait_for_room_still_ends_on_room() {
    let (a, b) = pair();
    let chunk = alloc::vec![7u8; 1 << 20];
    while Socket::write(&*a, &chunk, None).is_ok() {}
    let drain = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(20));
        let mut buf = alloc::vec![0u8; 1 << 16];
        let _ = async_std::task::block_on(Socket::read(&*b, &mut buf));
        b
    });
    let r = async_std::task::block_on(FileLike::async_poll(&*a, PollEvents::OUT));
    assert!(r.unwrap().write);
    drop(drain.join().unwrap());
}

fn int(v: i32) -> [u8; 4] {
    v.to_ne_bytes()
}

/// `SO_SNDBUF` and `SO_RCVBUF` read back twice what was set, held to
/// `net.core.*mem_max` and to the `SOCK_MIN_*BUF` floor, as Linux's
/// `__sock_set_sndbuf` / `__sock_set_rcvbuf` keep them (gVisor
/// `SetSocketSendBuf`, `GetSocketRcvbufOption`); they used to read
/// 212992 whatever was set. The `*FORCE` ones skip the ceiling.
#[test]
fn buffer_sizes_read_back_doubled_between_the_floor_and_the_ceiling() {
    let (a, _b) = pair();
    let sizes = |s: &UnixSocketState| Socket::get_buffer_capacity(s).unwrap();
    assert_eq!(sizes(&a), (212_992, 212_992));
    a.setsockopt(SOL_SOCKET, SO_SNDBUF, &int(i32::MAX)).unwrap();
    a.setsockopt(SOL_SOCKET, SO_RCVBUF, &int(-1)).unwrap();
    assert_eq!(sizes(&a), (425_984, 425_984));
    a.setsockopt(SOL_SOCKET, SO_SNDBUF, &int(0)).unwrap();
    a.setsockopt(SOL_SOCKET, SO_RCVBUF, &int(0)).unwrap();
    assert_eq!(sizes(&a), (2304, 4608));
    a.setsockopt(SOL_SOCKET, SO_SNDBUF, &int(100_000)).unwrap();
    assert_eq!(sizes(&a).1, 200_000);
    a.setsockopt(SOL_SOCKET, SO_RCVBUFFORCE, &int(212_993))
        .unwrap();
    assert_eq!(sizes(&a).0, 425_986);
    a.setsockopt(SOL_SOCKET, SO_SNDBUFFORCE, &int(-5)).unwrap();
    assert_eq!(sizes(&a).1, 4608);
}

/// The writer's `SO_SNDBUF` bounds what it can have queued and unread:
/// lowered below what is queued, a non-blocking write is `EAGAIN`
/// (gVisor `SendBufferOverflow`); raised again, it goes in, and a writer
/// waiting for room is told (`IncreasedSocketSendBufUnblocksWrites`). The
/// queue used to hold 4 MiB whatever the option said.
#[test]
fn the_writers_sndbuf_bounds_its_queue_and_raising_it_makes_room() {
    let (a, b) = pair();
    assert_eq!(Socket::write(&*a, &[1u8; 16_384], None), Ok(16_384));
    a.setsockopt(SOL_SOCKET, SO_SNDBUF, &int(4096)).unwrap();
    assert_eq!(
        Socket::write(&*a, &[1u8; 16_384], None),
        Err(LxError::EAGAIN)
    );
    assert!(!Socket::poll(&*a, PollEvents::OUT).1);
    a.setsockopt(SOL_SOCKET, SO_SNDBUF, &int(212_992)).unwrap();
    assert!(Socket::poll(&*a, PollEvents::OUT).1);
    assert_eq!(Socket::write(&*a, &[1u8; 16_384], None), Ok(16_384));
    // The default bound is `net.core.wmem_default`: a write takes what fits.
    let (c, _d) = pair();
    assert_eq!(
        Socket::write(&*c, &alloc::vec![0u8; 300_000], None),
        Ok(crate::net::MEM_DEFAULT)
    );
    drop(b);
}

/// A message socket is bounded by the writer's `SO_SNDBUF` too: a message
/// bigger than it is `EMSGSIZE`, a full queue `EAGAIN` until the bound is
/// raised (gVisor `IncreasedSocketSendBufUnblocksWrites`).
#[test]
fn the_writers_sndbuf_bounds_a_message_socket_too() {
    let (a, b) = pair();
    a.set_socket_type(SocketType::SOCK_SEQPACKET);
    b.set_socket_type(SocketType::SOCK_SEQPACKET);
    let msg = alloc::vec![1u8; 53_248];
    // Four fill the default 212992 exactly.
    for _ in 0..4 {
        assert_eq!(Socket::write(&*a, &msg, None), Ok(msg.len()));
    }
    assert_eq!(Socket::write(&*a, &msg, None), Err(LxError::EAGAIN));
    assert_eq!(
        Socket::write(&*a, &alloc::vec![0u8; crate::net::MEM_DEFAULT], None),
        Err(LxError::EMSGSIZE)
    );
    a.setsockopt(SOL_SOCKET, SO_SNDBUF, &int(212_992)).unwrap();
    assert_eq!(Socket::write(&*a, &msg, None), Ok(msg.len()));
}

/// `SO_LINGER`, `SO_RCVLOWAT` and `SO_NO_CHECK` read back what was set
/// (gVisor `SetAndGetSocketLinger`, `GetSetSocketRcvlowatOption`,
/// `SetAndGetBooleanSocketOptions`), and a level above `SOL_SOCKET` is
/// `EOPNOTSUPP`, a unix socket having no options of its own there
/// (`InvalidSetSockOptLevel`).
#[test]
fn linger_rcvlowat_and_no_check_read_back_and_other_levels_are_refused() {
    let (a, _b) = pair();
    assert_eq!(Socket::so_linger(&*a), (false, 0));
    let mut linger = [0u8; 8];
    linger[..4].copy_from_slice(&int(1));
    linger[4..].copy_from_slice(&int(5));
    a.setsockopt(SOL_SOCKET, SO_LINGER, &linger).unwrap();
    assert_eq!(Socket::so_linger(&*a), (true, 5));
    assert_eq!(Socket::so_rcvlowat(&*a), 1);
    a.setsockopt(SOL_SOCKET, SO_RCVLOWAT, &int(100)).unwrap();
    assert_eq!(Socket::so_rcvlowat(&*a), 100);
    a.setsockopt(SOL_SOCKET, SO_RCVLOWAT, &int(0)).unwrap();
    assert_eq!(Socket::so_rcvlowat(&*a), 1);
    assert!(!Socket::so_no_check(&*a));
    a.setsockopt(SOL_SOCKET, SO_NO_CHECK, &int(1)).unwrap();
    assert!(Socket::so_no_check(&*a));
    // SOL_PACKET's PACKET_AUXDATA, and TCP_NODELAY.
    assert_eq!(a.setsockopt(263, 16, &int(1)), Err(LxError::EOPNOTSUPP));
    assert_eq!(a.setsockopt(6, 1, &int(1)), Err(LxError::EOPNOTSUPP));
}

/// A negative `tv_sec` is a timeout of nothing (`sock_set_timeout` stores
/// 0): a read with nothing coming is `EAGAIN` at once, where it used to
/// wait for good as if no timeout had been set (gVisor
/// `RecvTimeoutNegSecRead`), and `getsockopt` reads `{0, 0}` back.
#[test]
fn a_negative_timeout_means_no_wait_at_all() {
    let (a, b) = pair();
    Socket::setsockopt(&*a, SOL_SOCKET, SO_RCVTIMEO, &timeval(-1, 0)).unwrap();
    let mut buf = [0u8; 4];
    let (r, _) = async_std::task::block_on(Socket::read(&*a, &mut buf));
    assert_eq!(r, Err(LxError::EAGAIN));
    assert_eq!(
        crate::net::sockopt_timeval_out(Socket::so_rcvtimeo(&*a)),
        [0; 16]
    );
    Socket::write(&*b, b"hi", None).unwrap();
    let (r, _) = async_std::task::block_on(Socket::read(&*a, &mut buf));
    assert_eq!(r, Ok(2));
}

/// `TIOCOUTQ` is what this end sent and its peer has not read yet, and 0
/// once the peer is gone (gVisor `TIOCOUTQSucceeds`,
/// `TIOCOUTQAfterPeerClose`). It was `ENOTTY`.
#[test]
fn outq_is_what_the_peer_has_not_read() {
    let (a, b) = pair();
    assert_eq!(a.unread_by_peer(), 0);
    Socket::write(&*a, b"dangerzone\0", None).unwrap();
    Socket::write(&*a, b"dangerzone\0", None).unwrap();
    assert_eq!(a.unread_by_peer(), 22);
    let mut buf = [0u8; 5];
    async_std::task::block_on(Socket::read(&*b, &mut buf))
        .0
        .unwrap();
    assert_eq!(a.unread_by_peer(), 17);
    drop(b);
    assert_eq!(a.unread_by_peer(), 0);
}

/// A stream end closed with bytes it never read resets its peer: the
/// peer's next read that finds nothing is `ECONNRESET`, once, before the
/// EOF (gVisor `ReadOneSideClosedWithUnreadData`). A close with nothing
/// unread is a plain EOF.
#[test]
fn closing_with_unread_bytes_resets_the_peer_once() {
    let (a, b) = pair();
    Socket::write(&*b, &[0u8; 10], None).unwrap();
    drop(a);
    let mut buf = [0u8; 10];
    let read =
        |s: &UnixSocketState, buf: &mut [u8]| async_std::task::block_on(Socket::read(s, buf)).0;
    assert!(Socket::poll(&*b, PollEvents::IN).2, "POLLERR");
    assert_eq!(read(&b, &mut buf), Err(LxError::ECONNRESET));
    assert_eq!(read(&b, &mut buf), Ok(0));

    let (c, d) = pair();
    Socket::write(&*d, &[0u8; 10], None).unwrap();
    async_std::task::block_on(Socket::read(&*c, &mut buf))
        .0
        .unwrap();
    drop(c);
    assert_eq!(read(&d, &mut buf), Ok(0));
    assert_eq!(Socket::take_so_error(&*d), 0);
}
