//! What `socketpair(2)` of an inet family answers: `__sys_socketpair` makes
//! both sockets first, so whatever `inet_create` refuses (a protocol the type
//! has none of, a raw socket of no protocol, a raw socket without
//! `CAP_NET_RAW`) is that refusal; only a socket `inet_create` would make
//! gets as far as `sock_no_socketpair` and its `EOPNOTSUPP` (LTP
//! socketpair01).

use linux_object::error::LxError;

const IPPROTO_IP: usize = 0;
const IPPROTO_ICMP: usize = 1;
const IPPROTO_TCP: usize = 6;
const IPPROTO_UDP: usize = 17;
const IPPROTO_ICMPV6: usize = 58;
const IPPROTO_UDPLITE: usize = 136;
const IPPROTO_MPTCP: usize = 262;
const SOCK_STREAM: usize = 1;
const SOCK_DGRAM: usize = 2;
const SOCK_RAW: usize = 3;

/// The errno of `socketpair(AF_INET or AF_INET6, type_, protocol)`, the type
/// already masked of its flags and known to be one `SocketType` has.
pub(super) fn inet_socketpair_refusal(
    v6: bool,
    type_: usize,
    protocol: usize,
    cap_net_raw: bool,
) -> LxError {
    // `inetsw`/`inetsw6`: the protocols each type registers, `IPPROTO_IP`
    // standing for the first of them.
    let registered = match type_ {
        SOCK_STREAM => matches!(protocol, IPPROTO_IP | IPPROTO_TCP | IPPROTO_MPTCP),
        SOCK_DGRAM => {
            let ping = if v6 { IPPROTO_ICMPV6 } else { IPPROTO_ICMP };
            protocol == IPPROTO_IP
                || protocol == IPPROTO_UDP
                || protocol == IPPROTO_UDPLITE
                || protocol == ping
        }
        // `IPPROTO_IP` is the wildcard of the raw entry, and a wildcard
        // that names no protocol is no match: `EPROTONOSUPPORT`.
        SOCK_RAW => protocol != IPPROTO_IP,
        // SEQPACKET, RDM, DCCP, PACKET: no entry for the type at all.
        _ => return LxError::ESOCKTNOSUPPORT,
    };
    if !registered {
        return LxError::EPROTONOSUPPORT;
    }
    if type_ == SOCK_RAW && !cap_net_raw {
        return LxError::EPERM;
    }
    LxError::EOPNOTSUPP
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_inet_create_refuses_is_the_answer_and_eopnotsupp_only_after() {
        // socketpair01's three: raw of no protocol, TCP as a datagram, ICMP
        // as a stream.
        for (v6, type_, protocol) in [
            (false, SOCK_RAW, 0),
            (false, SOCK_DGRAM, IPPROTO_TCP),
            (false, SOCK_STREAM, IPPROTO_ICMP),
            (true, SOCK_DGRAM, IPPROTO_ICMP),
        ] {
            assert_eq!(
                inet_socketpair_refusal(v6, type_, protocol, true),
                LxError::EPROTONOSUPPORT,
                "v6={} type={} protocol={}",
                v6,
                type_,
                protocol
            );
        }
        // Sockets inet_create makes: then no socketpair.
        for (v6, type_, protocol) in [
            (false, SOCK_STREAM, 0),
            (false, SOCK_STREAM, IPPROTO_TCP),
            (false, SOCK_DGRAM, IPPROTO_UDP),
            (false, SOCK_DGRAM, IPPROTO_ICMP),
            (true, SOCK_DGRAM, IPPROTO_ICMPV6),
            (false, SOCK_RAW, IPPROTO_UDP),
        ] {
            assert_eq!(
                inet_socketpair_refusal(v6, type_, protocol, true),
                LxError::EOPNOTSUPP
            );
        }
        // A raw socket of a protocol, without the capability: `EPERM`, and
        // the protocol is asked first.
        assert_eq!(
            inet_socketpair_refusal(false, SOCK_RAW, IPPROTO_UDP, false),
            LxError::EPERM
        );
        assert_eq!(
            inet_socketpair_refusal(false, SOCK_RAW, 0, false),
            LxError::EPROTONOSUPPORT
        );
        assert_eq!(
            inet_socketpair_refusal(true, 5, 0, true),
            LxError::ESOCKTNOSUPPORT
        );
    }
}
