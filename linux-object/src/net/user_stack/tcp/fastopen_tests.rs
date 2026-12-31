//! Fast Open as the stream socket says it to the stack: what a
//! `sendto(MSG_FASTOPEN)` and a deferred connect send before their
//! connect, and what the stack's word of a SYN-ACK leaves for the next.

extern crate std;

use super::super::tests::{at, stack, Stack, HOST};
use super::fastopen::*;
use super::*;
use crate::net::NET_TEST_LOCK as LOCK;

fn stream(stack: &Stack) -> ServedTcpSocket {
    let s = ServedTcpSocket::new(stack.link.clone(), false).unwrap();
    FileLike::set_flags(&s, OpenFlags::NON_BLOCK).unwrap();
    s
}

fn send_fastopen(s: &ServedTcpSocket, data: &[u8]) -> Option<SysResult> {
    let to = Some(Endpoint::Ip(at(HOST, 80)));
    async_std::task::block_on(Socket::fastopen_send(s, data, to, true, true))
}

fn int(v: i32) -> [u8; 4] {
    v.to_ne_bytes()
}

/// The stack's word that the SYN-ACK of `sock` came with `cookie`, then
/// that the connection is made.
fn synack(stack: &Stack, sock: u64, mss: u32, cookie: &[u8]) {
    let mut bytes = alloc::vec![0u8, 0];
    bytes.extend_from_slice(cookie);
    let mut m = events_message();
    push_event(&mut m, sock, EV_FASTOPEN, mss, &bytes);
    push_event(&mut m, sock, EV_CONNECTED, 1000, &[]);
    stack.say(m);
}

#[test]
fn the_first_sendto_asks_for_a_cookie_and_the_next_carries_its_data() {
    let _lock = LOCK.lock();
    reset_for_tests();
    let stack = stack();

    // No cookie for this server yet: the SYN asks for one, with no data.
    let s = stream(&stack);
    assert_eq!(send_fastopen(&s, b"hola"), Some(Err(LxError::EINPROGRESS)));
    let told = stack.told().unwrap();
    let (op, sock) = parse_header(&told).unwrap();
    assert_eq!(op, OP_FASTOPEN);
    assert_eq!(told, fastopen_message(sock, Some((&[], false)), b"", false));
    assert_eq!(parse_header(&stack.told().unwrap()).unwrap().0, OP_CONNECT);
    // One under way, not waited for: EALREADY.
    assert_eq!(send_fastopen(&s, b"hola"), Some(Err(LxError::EALREADY)));
    synack(&stack, sock, 1460, &[1, 2, 3, 4, 5, 6, 7, 8]);
    // Made, by no connect: this send finds it so and goes as any.
    assert_eq!(send_fastopen(&s, b"hola"), None);
    assert_eq!(send_fastopen(&s, b"hola"), Some(Err(LxError::EISCONN)));
    drop(s);
    while stack.told().is_some() {}

    // The cookie it gave goes in the next SYN, with the data.
    let s = stream(&stack);
    assert_eq!(send_fastopen(&s, b"hola"), Some(Ok(4)));
    let told = stack.told().unwrap();
    let (_, sock) = parse_header(&told).unwrap();
    assert_eq!(
        told,
        fastopen_message(
            sock,
            Some((&[1, 2, 3, 4, 5, 6, 7, 8], false)),
            b"hola",
            false
        )
    );
    assert_eq!(parse_header(&stack.told().unwrap()).unwrap().0, OP_CONNECT);
    reset_for_tests();
}

#[test]
fn a_deferred_connect_sends_its_syn_with_the_first_write() {
    let _lock = LOCK.lock();
    reset_for_tests();
    let stack = stack();
    let s = stream(&stack);
    assert_eq!(
        Socket::setsockopt(&s, 6, TCP_FASTOPEN_CONNECT, &int(1)),
        Ok(0)
    );
    assert_eq!(
        Socket::tcp_getsockopt(&s, TCP_FASTOPEN_CONNECT),
        Some(Ok(int(1).to_vec()))
    );

    // No cookie: the connect is no different from any.
    let c = async_std::task::block_on(Socket::connect(&s, Endpoint::Ip(at(HOST, 80))));
    assert_eq!(c, Err(LxError::EINPROGRESS));
    let told = stack.told().unwrap();
    let (op, sock) = parse_header(&told).unwrap();
    assert_eq!(op, OP_FASTOPEN);
    assert_eq!(parse_header(&stack.told().unwrap()).unwrap().0, OP_CONNECT);
    synack(&stack, sock, 1460, &[9; 8]);
    drop(s);
    while stack.told().is_some() {}

    // A cookie: connect says it is made, and nothing goes until a write.
    let s = stream(&stack);
    assert_eq!(
        Socket::setsockopt(&s, 6, TCP_FASTOPEN_CONNECT, &int(1)),
        Ok(0)
    );
    let c = async_std::task::block_on(Socket::connect(&s, Endpoint::Ip(at(HOST, 80))));
    assert_eq!(c, Ok(0));
    assert_eq!(stack.told(), None);
    assert!(FileLike::poll(&s, PollEvents::OUT).unwrap().write);
    let again = async_std::task::block_on(Socket::connect(&s, Endpoint::Ip(at(HOST, 80))));
    assert_eq!(again, Err(LxError::EISCONN));
    assert_eq!(Socket::write(&s, b"hola", None), Ok(4));
    let told = stack.told().unwrap();
    let (_, sock) = parse_header(&told).unwrap();
    assert_eq!(
        told,
        fastopen_message(sock, Some((&[9; 8], false)), b"hola", false)
    );
    assert_eq!(parse_header(&stack.told().unwrap()).unwrap().0, OP_CONNECT);
    reset_for_tests();
}

/// A blocking write of more than the SYN carries waits for the
/// connection, and the stack is told so: the rest goes with the
/// handshake's ACK (`sk_write_pending`), as with a blocking `sendto`.
#[test]
fn a_blocking_deferred_write_says_it_waits() {
    let _lock = LOCK.lock();
    reset_for_tests();
    let stack = stack();
    let s = stream(&stack);
    Socket::setsockopt(&s, 6, TCP_FASTOPEN_CONNECT, &int(1)).unwrap();
    let c = async_std::task::block_on(Socket::connect(&s, Endpoint::Ip(at(HOST, 80))));
    assert_eq!(c, Err(LxError::EINPROGRESS));
    let told = stack.told().unwrap();
    let (_, sock) = parse_header(&told).unwrap();
    synack(&stack, sock, 1460, &[9; 8]);
    drop(s);
    while stack.told().is_some() {}

    let s = ServedTcpSocket::new(stack.link.clone(), false).unwrap();
    Socket::setsockopt(&s, 6, TCP_FASTOPEN_CONNECT, &int(1)).unwrap();
    let c = async_std::task::block_on(Socket::connect(&s, Endpoint::Ip(at(HOST, 80))));
    assert_eq!(c, Ok(0));
    let data = [7u8; 4000];
    assert_eq!(Socket::write(&s, &data, None), Err(LxError::EAGAIN));
    let told = stack.told().unwrap();
    let (_, sock) = parse_header(&told).unwrap();
    let said = |waits| {
        (0..data.len())
            .any(|k| told == fastopen_message(sock, Some((&[9; 8], false)), &data[..k], waits))
    };
    assert!(said(true), "the stack is told the writer waits");
    reset_for_tests();
}

#[test]
fn the_options_of_fast_open_are_checked_as_linux_checks_them() {
    let _lock = LOCK.lock();
    let stack = stack();
    let s = stream(&stack);
    assert_eq!(
        Socket::setsockopt(&s, 6, TCP_FASTOPEN, &int(-1)),
        Err(LxError::EINVAL)
    );
    assert_eq!(Socket::setsockopt(&s, 6, TCP_FASTOPEN, &int(5)), Ok(0));
    assert_eq!(
        Socket::tcp_getsockopt(&s, TCP_FASTOPEN),
        Some(Ok(int(5).to_vec()))
    );
    assert_eq!(
        Socket::setsockopt(&s, 6, TCP_FASTOPEN_CONNECT, &int(2)),
        Err(LxError::EINVAL)
    );
    assert_eq!(
        Socket::setsockopt(&s, 6, TCP_FASTOPEN_NO_COOKIE, &int(2)),
        Err(LxError::EINVAL)
    );
    assert_eq!(
        Socket::setsockopt(&s, 6, TCP_FASTOPEN_KEY, &[0; 15]),
        Err(LxError::EINVAL)
    );
    assert_eq!(Socket::setsockopt(&s, 6, TCP_FASTOPEN_KEY, &[7; 32]), Ok(0));
    assert_eq!(
        Socket::tcp_getsockopt(&s, TCP_FASTOPEN_KEY),
        Some(Ok([7; 32].to_vec()))
    );
}

#[test]
fn tcp_maxseg_goes_before_the_syn_and_unread_bytes_reset_at_close() {
    let _lock = LOCK.lock();
    reset_for_tests();
    let stack = stack();
    let s = stream(&stack);
    assert_eq!(Socket::setsockopt(&s, 6, 2, &int(1040)), Ok(0));
    let c = async_std::task::block_on(Socket::connect(&s, Endpoint::Ip(at(HOST, 80))));
    assert_eq!(c, Err(LxError::EINPROGRESS));
    let told = stack.told().unwrap();
    let (op, sock) = parse_header(&told).unwrap();
    assert_eq!(told, sockopt_message(sock, 6, 2, 1040), "{op}");
    assert_eq!(parse_header(&stack.told().unwrap()).unwrap().0, OP_CONNECT);
    while stack.told().is_some() {}
    let mut m = events_message();
    push_event(&mut m, sock, EV_CONNECTED, 1000, &[]);
    push_event(&mut m, sock, EV_BYTES, 0, b"unread");
    stack.say(m);
    drop(s);
    assert_eq!(stack.told(), Some(sockopt_message(sock, 1, 13, 0)));
    assert_eq!(stack.told(), Some(close_message(sock)));
}

/// A blocking write that sends the SYN of a `TCP_FASTOPEN_CONNECT`
/// connect waits for the connection (`__inet_stream_connect`): it says
/// `EAGAIN` to the system call, which waits, and once the connection is
/// made it is what the SYN took; when the connection fails, its error
/// (packetdrill's blocking-connect-bypass-errno and cookie-less-sendto).
#[test]
fn a_blocking_fast_open_write_waits_for_its_connection() {
    let _lock = LOCK.lock();
    reset_for_tests();
    let stack = stack();
    let cookie = [7u8; 8];
    // A cookie for HOST, as the first connection would have brought it.
    let s = stream(&stack);
    assert_eq!(send_fastopen(&s, b"x"), Some(Err(LxError::EINPROGRESS)));
    let (_, sock) = parse_header(&stack.told().unwrap()).unwrap();
    stack.told();
    synack(&stack, sock, 1460, &cookie);
    drop(s);
    while stack.told().is_some() {}

    let blocking = |stack: &Stack| {
        let s = ServedTcpSocket::new(stack.link.clone(), false).unwrap();
        assert_eq!(
            Socket::setsockopt(&s, 6, TCP_FASTOPEN_CONNECT, &int(1)),
            Ok(0)
        );
        let c = async_std::task::block_on(Socket::connect(&s, Endpoint::Ip(at(HOST, 80))));
        assert_eq!(c, Ok(0));
        s
    };

    // All of it fits the SYN: the stack is not told the writer waits.
    let s = blocking(&stack);
    assert_eq!(Socket::write(&s, b"hola", None), Err(LxError::EAGAIN));
    let told = stack.told().unwrap();
    let (_, sock) = parse_header(&told).unwrap();
    assert_eq!(
        told,
        fastopen_message(sock, Some((&cookie, false)), b"hola", false)
    );
    while stack.told().is_some() {}
    synack(&stack, sock, 1460, &[]);
    assert_eq!(Socket::write(&s, b"hola", None), Ok(4), "what the SYN took");
    assert_eq!(stack.told(), None, "and nothing goes again");
    drop(s);
    while stack.told().is_some() {}

    // Another whose connection is refused: the write that waited says so.
    let s = blocking(&stack);
    assert_eq!(Socket::write(&s, b"hola", None), Err(LxError::EAGAIN));
    let (_, sock) = parse_header(&stack.told().unwrap()).unwrap();
    while stack.told().is_some() {}
    let mut m = events_message();
    push_event(&mut m, sock, EV_FAILED, WHY_REFUSED, &[]);
    stack.say(m);
    assert_eq!(Socket::write(&s, b"hola", None), Err(LxError::ECONNREFUSED));
    drop(s);
    while stack.told().is_some() {}
    reset_for_tests();
}
