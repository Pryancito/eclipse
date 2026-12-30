//! The network hooks (`security/landlock/net.c`): `bind(2)`, `connect(2)`
//! and `sendmsg(2)` of TCP and UDP sockets, judged by the port.

use super::{access_net, current, KeyKind, LayerMasks, Masks};
use crate::error::{LxError, LxResult};
use alloc::string::String;
use core::fmt::Write;
use zcore_drivers::wire::IpAddress;

/// What the hooks see of the socket itself: its family, and its local and
/// remote addresses for the log (`lsm_audit`'s `sk` part).
#[derive(Clone, Copy, Debug, Default)]
pub struct Sock {
    pub family: u16,
    pub local: Option<(IpAddress, u16)>,
    pub remote: Option<(IpAddress, u16)>,
}

impl Sock {
    /// It has a local port (`inet_num`).
    pub fn bound(&self) -> bool {
        self.local.is_some_and(|(_, p)| p != 0)
    }
}

fn unspecified(a: &IpAddress) -> bool {
    match a {
        IpAddress::Ipv4(v) => v.0 == [0; 4],
        IpAddress::Ipv6(v) => v.0 == [0; 16],
        #[allow(unreachable_patterns)]
        _ => true,
    }
}

/// `print_ipv4_addr` / `print_ipv6_addr`: the address and port, each only
/// when it is not zero.
fn push_addr(out: &mut String, addr: &IpAddress, port: u16, name_addr: &str, name_port: &str) {
    if !unspecified(addr) {
        let _ = write!(out, " {}={}", name_addr, addr);
    }
    if port != 0 {
        let _ = write!(out, " {}={}", name_port, port);
    }
}

/// The address fields of a network denial (`LSM_AUDIT_DATA_NET`): the
/// socket's own addresses, then the one the call named, as a source for a
/// bind and as a destination for a connect or a send.
fn net_fields(sk: &Sock, family: u16, addr: &[u8], request: u32) -> String {
    let mut out = String::new();
    if let Some((a, p)) = &sk.local {
        push_addr(&mut out, a, *p, "laddr", "lport");
    }
    if let Some((a, p)) = &sk.remote {
        push_addr(&mut out, a, *p, "faddr", "fport");
    }
    let byte = |i: usize| addr.get(i).copied().unwrap_or(0);
    let port = u16::from_be_bytes([byte(2), byte(3)]);
    let ip = match family {
        AF_INET => Some(IpAddress::Ipv4(zcore_drivers::wire::Ipv4Address([
            byte(4),
            byte(5),
            byte(6),
            byte(7),
        ]))),
        AF_INET6 => {
            let mut b = [0u8; 16];
            for (i, x) in b.iter_mut().enumerate() {
                *x = byte(8 + i);
            }
            Some(IpAddress::Ipv6(zcore_drivers::wire::Ipv6Address(b)))
        }
        _ => None,
    };
    if let Some(ip) = ip {
        let bind = request == access_net::BIND_TCP || request == access_net::BIND_UDP;
        if bind {
            push_addr(&mut out, &ip, port, "saddr", "src");
        } else {
            push_addr(&mut out, &ip, port, "daddr", "dest");
        }
    }
    out
}

const AF_UNSPEC: u16 = 0;
const AF_INET: u16 = 2;
const AF_INET6: u16 = 10;
/// `SIN6_LEN_RFC2133`: an IPv6 address without its scope id.
const SIN6_LEN_RFC2133: usize = 24;
const SIN_LEN: usize = 16;

/// What kind of IP socket a check is about (`sk_is_tcp` / `sk_is_udp`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Proto {
    Tcp,
    Udp,
}

/// Whether the calling thread is in a domain that handles any of `net`.
pub fn handles(net: u32) -> bool {
    current().is_some_and(|s| s.applicable(Masks::net(net)).is_some())
}

/// `current_check_access_socket`: `addr` is the caller's address, as many
/// bytes of it as `addrlen` says (fewer than that when the buffer was
/// shorter: what is missing reads as zero), `sock_family` the socket's own.
pub fn check_socket(
    sk: &Sock,
    addr: &[u8],
    addrlen: usize,
    request: u32,
    connecting: bool,
) -> LxResult<()> {
    let sock_family = sk.family;
    let Some(sub) = current() else { return Ok(()) };
    let Some((domain, _)) = sub.applicable(Masks::net(request)) else {
        return Ok(());
    };
    if addrlen < 2 {
        return Err(LxError::EINVAL);
    }
    let byte = |i: usize| addr.get(i).copied().unwrap_or(0);
    let family = u16::from_ne_bytes([byte(0), byte(1)]);
    let mut masks = LayerMasks::default();
    let denied = |masks: &mut LayerMasks| {
        domain.init_masks(request, KeyKind::Net, masks);
        super::log::denied_net(
            &sub,
            masks,
            request,
            &net_fields(sk, AF_UNSPEC, addr, request),
        );
        Err(LxError::EACCES)
    };
    match family {
        AF_UNSPEC => {
            if request == access_net::CONNECT_TCP
                || (request == access_net::CONNECT_SEND_UDP && connecting)
            {
                // A disconnect is always allowed.
                return Ok(());
            } else if request == access_net::CONNECT_SEND_UDP {
                if sock_family == AF_INET6 {
                    return denied(&mut masks);
                }
            } else if request == access_net::BIND_TCP || request == access_net::BIND_UDP {
                if sock_family == AF_INET {
                    if addrlen < SIN_LEN {
                        return Err(LxError::EINVAL);
                    }
                    if (4..8).any(|i| byte(i) != 0) {
                        return Err(LxError::EAFNOSUPPORT);
                    }
                } else if addrlen < SIN6_LEN_RFC2133 {
                    return Err(LxError::EINVAL);
                } else {
                    return Err(LxError::EAFNOSUPPORT);
                }
            }
            if addrlen < SIN_LEN {
                return Err(LxError::EINVAL);
            }
        }
        AF_INET => {
            if addrlen < SIN_LEN {
                return Err(LxError::EINVAL);
            }
        }
        AF_INET6 => {
            if addrlen < SIN6_LEN_RFC2133 {
                return Err(LxError::EINVAL);
            }
        }
        _ => return Ok(()),
    }
    if family != sock_family && family != AF_UNSPEC {
        return Err(LxError::EINVAL);
    }
    let port = u16::from_be_bytes([byte(2), byte(3)]);
    if domain.init_masks(request, KeyKind::Net, &mut masks) == 0 {
        return Ok(());
    }
    if domain.unmask_net(port, &mut masks) {
        return Ok(());
    }
    super::log::denied_net(
        &sub,
        &masks,
        request,
        &net_fields(sk, family, addr, request),
    );
    Err(LxError::EACCES)
}

/// `current_check_autobind_udp_socket`: a UDP socket with no local port
/// that connects or sends gets one, which takes the right to `bind` port 0.
pub fn check_autobind_udp(sk: &Sock) -> LxResult<()> {
    if sk.bound() || !handles(access_net::BIND_UDP) {
        return Ok(());
    }
    let mut port0 = [0u8; 28];
    port0[..2].copy_from_slice(&sk.family.to_ne_bytes());
    check_socket(sk, &port0, port0.len(), access_net::BIND_UDP, false)
}

/// `hook_socket_bind`.
pub fn bind(proto: Proto, sk: &Sock, addr: &[u8], addrlen: usize) -> LxResult<()> {
    let request = match proto {
        Proto::Tcp => access_net::BIND_TCP,
        Proto::Udp => access_net::BIND_UDP,
    };
    check_socket(sk, addr, addrlen, request, false)
}

/// `hook_socket_connect`.
pub fn connect(proto: Proto, sk: &Sock, addr: &[u8], addrlen: usize) -> LxResult<()> {
    let request = match proto {
        Proto::Tcp => access_net::CONNECT_TCP,
        Proto::Udp => access_net::CONNECT_SEND_UDP,
    };
    check_socket(sk, addr, addrlen, request, true)?;
    let family = addr
        .get(..2)
        .map_or(AF_UNSPEC, |b| u16::from_ne_bytes([b[0], b[1]]));
    if proto == Proto::Udp && addrlen >= 2 && family != AF_UNSPEC {
        check_autobind_udp(sk)?;
    }
    Ok(())
}

/// `hook_socket_sendmsg`: `addr` is `None` for a send with no name.
pub fn sendmsg(
    proto: Proto,
    sk: &Sock,
    addr: Option<(&[u8], usize)>,
    fastopen: bool,
) -> LxResult<()> {
    if proto == Proto::Tcp {
        if let (true, Some((a, len))) = (fastopen, addr) {
            check_socket(sk, a, len, access_net::CONNECT_TCP, true)?;
        }
        return Ok(());
    }
    if let Some((a, len)) = addr {
        check_socket(sk, a, len, access_net::CONNECT_SEND_UDP, false)?;
    }
    check_autobind_udp(sk)
}
