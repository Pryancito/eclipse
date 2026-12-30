//! `optlen` is a value-result argument: `sock_getsockopt()` clamps
//! (`if (len > lv) len = lv;`) before its `put_user(len, optlen)`. Telling
//! a caller the option's full size instead says the kernel filled bytes it
//! never touched, and the caller reads its own uninitialised stack as part
//! of the answer. `SO_PEERCRED` (a 12-byte `struct ucred`) into an `int`
//! is the case that turns up.

use super::*;

/// `SO_TYPE` is optname 3; it used to fall through as `ENOPROTOOPT`.
/// `SO_BROADCAST` is 6; without the enum arm, getsockopt was ENOPROTOOPT
/// after setsockopt accepted it.
#[test]
fn so_type_is_a_known_sol_socket_optname() {
    assert_eq!(SolOptname::try_from(3usize), Ok(SolOptname::TYPE));
    assert_eq!(SolOptname::TYPE as usize, 3);
    assert_eq!(SolOptname::try_from(6usize), Ok(SolOptname::BROADCAST));
    assert_eq!(SolOptname::try_from(9usize), Ok(SolOptname::KEEPALIVE));
    assert_eq!(SolOptname::try_from(15usize), Ok(SolOptname::REUSEPORT));
    assert_eq!(SolOptname::try_from(20usize), Ok(SolOptname::RCVTIMEO));
    assert_eq!(SolOptname::try_from(21usize), Ok(SolOptname::SNDTIMEO));
    assert_eq!(SolOptname::try_from(30usize), Ok(SolOptname::ACCEPTCONN));
    assert_eq!(SolOptname::try_from(38usize), Ok(SolOptname::PROTOCOL));
    assert_eq!(SolOptname::try_from(39usize), Ok(SolOptname::DOMAIN));
    assert_eq!(TcpOptname::try_from(1usize), Ok(TcpOptname::NODELAY));
    assert_eq!(TcpOptname::try_from(4usize), Ok(TcpOptname::KEEPIDLE));
    assert_eq!(TcpOptname::try_from(5usize), Ok(TcpOptname::KEEPINTVL));
    assert_eq!(TcpOptname::try_from(6usize), Ok(TcpOptname::KEEPCNT));
    assert_eq!(TcpOptname::try_from(13usize), Ok(TcpOptname::CONGESTION));
    assert_eq!(IpOptname::try_from(1usize), Ok(IpOptname::TOS));
    assert_eq!(IpOptname::try_from(2usize), Ok(IpOptname::TTL));
    assert_eq!(IpOptname::try_from(3usize), Ok(IpOptname::HDRINCL));
    assert_eq!(IpOptname::try_from(32usize), Ok(IpOptname::MulticastIf));
    assert_eq!(IpOptname::try_from(33usize), Ok(IpOptname::MulticastTtl));
    assert_eq!(IpOptname::try_from(34usize), Ok(IpOptname::MulticastLoop));
    assert!(IpOptname::try_from(35usize).is_err()); // ADD_MEMBERSHIP, set-only
}

/// A level this kernel does not wire up is `ENOPROTOOPT`, not a fake 0.
#[test]
fn unknown_getsockopt_levels_are_not_sol_socket_or_ip() {
    // The three `Level` knows; anything else used to succeed with 0.
    assert!(Level::try_from(1usize).is_ok()); // SOL_SOCKET
    assert!(Level::try_from(0usize).is_ok()); // IPPROTO_IP
    assert!(Level::try_from(6usize).is_ok()); // IPPROTO_TCP
    assert!(Level::try_from(263usize).is_err()); // SOL_PACKET
    assert!(Level::try_from(41usize).is_err()); // SOL_IPV6
    assert!(Level::try_from(99usize).is_err());
}

// `libos` addresses are ordinary host addresses, so a local buffer is a
// valid stand-in for the caller's and the copy below runs for real.
fn out(buf: &mut [u8]) -> UserOutPtr<u32> {
    UserOutPtr::from(buf.as_mut_ptr() as usize)
}
fn in_out(slot: &mut u32) -> UserInOutPtr<u32> {
    UserInOutPtr::from(slot as *mut u32 as usize)
}

#[test]
fn a_buffer_smaller_than_the_option_is_told_what_was_written() {
    let value = [1u8, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
    let mut buf = [0xEEu8; 16];
    let mut len = 4u32;
    let optlen = in_out(&mut len);
    assert_eq!(
        write_sockopt_out(OptOut::SAME_WIDTH, out(&mut buf), optlen, &value),
        Ok(0)
    );
    assert_eq!(len, 4, "the caller was told more than the kernel wrote");
    assert_eq!(buf[..4], value[..4]);
    assert_eq!(
        buf[4..],
        [0xEEu8; 12],
        "the kernel wrote past the buffer the caller supplied"
    );
}

#[test]
fn a_buffer_larger_than_the_option_is_told_the_option_s_size() {
    let value = [1u8, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
    let mut buf = [0xEEu8; 32];
    let mut len = 32u32;
    let optlen = in_out(&mut len);
    assert_eq!(
        write_sockopt_out(OptOut::SAME_WIDTH, out(&mut buf), optlen, &value),
        Ok(0)
    );
    assert_eq!(len, 12, "a roomy buffer is told the option's real size");
    assert_eq!(buf[..12], value[..]);
    assert_eq!(buf[12..], [0xEEu8; 20], "wrote past the option's value");
}

#[test]
fn a_buffer_of_no_length_is_not_written_at_all() {
    // `getsockopt(fd, ..., &val, &zero)` is how a caller asks only for the
    // size, and it must not take a single byte of `val`.
    let value = [1u8, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
    let mut buf = [0xEEu8; 16];
    let mut len = 0u32;
    let optlen = in_out(&mut len);
    assert_eq!(
        write_sockopt_out(OptOut::SAME_WIDTH, out(&mut buf), optlen, &value),
        Ok(0)
    );
    assert_eq!(len, 0);
    assert_eq!(buf, [0xEEu8; 16], "a zero-length buffer was written");
}
