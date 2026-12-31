//! `TCP_SYNCNT` as `do_tcp_setsockopt` and `do_tcp_getsockopt` have it:
//! 1 to `MAX_TCP_SYNCNT` (127) is kept, anything else is `EINVAL`, and
//! a socket never told reads back `tcp_syn_retries` (packetdrill's
//! syn-retries and the Fast Open scripts set it).

use super::*;
use crate::net::NET_TEST_LOCK as LOCK;

const TCP_SYNCNT: usize = 7;

#[test]
fn tcp_syncnt_keeps_one_to_127_and_reads_back_the_knob_until_set() {
    let _lock = LOCK.lock();
    let stack = super::super::tests::stack();
    let s = ServedTcpSocket::new(stack.link.clone(), false).unwrap();
    let get = |s: &ServedTcpSocket| {
        let v = s.tcp_getsockopt(TCP_SYNCNT).expect("answered").unwrap();
        i32::from_ne_bytes(v[..4].try_into().unwrap())
    };
    let default = super::super::sysctl::int("ipv4", "tcp_syn_retries").unwrap_or(6) as i32;
    assert_eq!(get(&s), default, "tcp_syn_retries until set");
    for bad in [0, -1, 128] {
        assert_eq!(
            Socket::setsockopt(&s, 6, TCP_SYNCNT, &i32::to_ne_bytes(bad)),
            Err(LxError::EINVAL),
            "{bad}"
        );
    }
    assert_eq!(get(&s), default, "a refused value changes nothing");
    for good in [1, 127, 3] {
        assert_eq!(
            Socket::setsockopt(&s, 6, TCP_SYNCNT, &i32::to_ne_bytes(good)),
            Ok(0)
        );
        assert_eq!(get(&s), good);
    }
    drop(s);
    while stack.told().is_some() {}
}
