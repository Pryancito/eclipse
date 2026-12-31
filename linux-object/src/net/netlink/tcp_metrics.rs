//! The generic netlink family `tcp_metrics` (`net/ipv4/tcp_metrics.c`):
//! what is kept of the peers TCP talked to, which here is the Fast Open
//! cookies of the servers (`ip tcp_metrics show`, `ip tcp_metrics flush`).

use super::genl::{attrs, put_attr, reply};
use super::*;

/// The id the family is given (`genl_register_family` hands them out).
pub const TCP_METRICS_FAMILY_ID: u16 = 0x17;
/// `TCP_METRICS_GENL_VERSION`.
pub const TCP_METRICS_VERSION: u32 = 1;
/// `TCP_METRICS_ATTR_MAX`.
pub const TCP_METRICS_MAXATTR: u32 = 13;

const CMD_GET: u8 = 1;
const CMD_DEL: u8 = 2;
const ATTR_ADDR_IPV4: u16 = 1;
const ATTR_ADDR_IPV6: u16 = 2;
const ATTR_FOPEN_MSS: u16 = 7;
const ATTR_FOPEN_COOKIE: u16 = 10;

/// The address an `ADDR_IPV4` or `ADDR_IPV6` attribute of `body` names.
fn addr_of(body: &[u8]) -> Result<Option<IpAddress>, i32> {
    let mut found = None;
    for (ty, p) in attrs(body) {
        match ty {
            ATTR_ADDR_IPV4 => {
                let b: [u8; 4] = core::convert::TryInto::try_into(p).map_err(|_| errno::EINVAL)?;
                found = Some(IpAddress::Ipv4(Ipv4Address(b)));
            }
            ATTR_ADDR_IPV6 => {
                let b: [u8; 16] = core::convert::TryInto::try_into(p).map_err(|_| errno::EINVAL)?;
                found = Some(IpAddress::Ipv6(Ipv6Address(b)));
            }
            _ => {}
        }
    }
    Ok(found)
}

/// The attributes of one peer (`tcp_metrics_fill_info`).
fn entry(at: &IpAddress, mss: u16, cookie: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    match at {
        IpAddress::Ipv4(a) => put_attr(&mut body, ATTR_ADDR_IPV4, &a.0),
        IpAddress::Ipv6(a) => put_attr(&mut body, ATTR_ADDR_IPV6, &a.0),
        #[allow(unreachable_patterns)]
        _ => {}
    }
    if mss != 0 {
        put_attr(&mut body, ATTR_FOPEN_MSS, &mss.to_ne_bytes());
    }
    if !cookie.is_empty() {
        put_attr(&mut body, ATTR_FOPEN_COOKIE, cookie);
    }
    body
}

/// A request to the family: `GET` of a peer or of all of them, `DEL` of a
/// peer or, with no address, of all (`tcp_metrics_flush_all`), which is
/// for `CAP_NET_ADMIN`.
pub(super) fn handle(
    header: &NetlinkMessageHeader,
    cmd: u8,
    body: &[u8],
    nl_pid: u32,
    admin: bool,
    buffer: &mut Vec<Vec<u8>>,
) -> Result<(), i32> {
    let version = TCP_METRICS_VERSION as u8;
    match cmd {
        CMD_GET if header.nlmsg_flags.contains(NetlinkMessageFlags::DUMP) => {
            let multi = NetlinkMessageFlags::MULTI.bits();
            for (at, mss, cookie) in crate::net::user_stack::fastopen_kept() {
                let body = entry(&at, mss, &cookie);
                let msg = reply(
                    header,
                    nl_pid,
                    TCP_METRICS_FAMILY_ID,
                    multi,
                    CMD_GET,
                    version,
                    &body,
                );
                push_netlink_rx(buffer, msg);
            }
            let mut done = Vec::new();
            done.push_ext(NetlinkMessageHeader {
                nlmsg_len: 20,
                nlmsg_type: NetlinkMessageType::Done.into(),
                nlmsg_flags: NetlinkMessageFlags::MULTI,
                nlmsg_seq: header.nlmsg_seq,
                nlmsg_pid: nl_pid,
            });
            done.push_ext(0i32);
            push_netlink_rx(buffer, done);
            Ok(())
        }
        CMD_GET => {
            let at = addr_of(body)?.ok_or(errno::EINVAL)?;
            let kept = crate::net::user_stack::fastopen_kept();
            let (at, mss, cookie) = kept.iter().find(|(a, ..)| *a == at).ok_or(errno::ESRCH)?;
            let body = entry(at, *mss, cookie);
            let msg = reply(
                header,
                nl_pid,
                TCP_METRICS_FAMILY_ID,
                0,
                CMD_GET,
                version,
                &body,
            );
            push_netlink_rx(buffer, msg);
            Ok(())
        }
        CMD_DEL if !admin => Err(errno::EPERM),
        CMD_DEL => match addr_of(body)? {
            None => {
                crate::net::user_stack::forget_fastopen_cookies();
                Ok(())
            }
            Some(at) if crate::net::user_stack::forget_fastopen_cookie(at) => Ok(()),
            Some(_) => Err(errno::ESRCH),
        },
        _ => Err(errno::EOPNOTSUPP),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(flags: u16, cmd: u8, admin: bool, attrs_: &[(u16, &[u8])]) -> (Result<(), i32>, usize) {
        let mut body = Vec::new();
        for (t, p) in attrs_ {
            put_attr(&mut body, *t, p);
        }
        let req = NetlinkMessageHeader {
            nlmsg_len: 0,
            nlmsg_type: TCP_METRICS_FAMILY_ID,
            nlmsg_flags: NetlinkMessageFlags::from_bits_truncate(flags),
            nlmsg_seq: 3,
            nlmsg_pid: 0,
        };
        let mut out = Vec::new();
        let r = handle(&req, cmd, &body, 5, admin, &mut out);
        (r, out.len())
    }

    #[test]
    fn a_flush_is_for_the_admin_and_a_peer_not_kept_is_esrch() {
        assert_eq!(ask(1, CMD_DEL, false, &[]).0, Err(errno::EPERM));
        assert_eq!(ask(1, CMD_DEL, true, &[]).0, Ok(()));
        let none = [192, 0, 2, 9];
        assert_eq!(
            ask(1, CMD_DEL, true, &[(ATTR_ADDR_IPV4, &none)]).0,
            Err(errno::ESRCH)
        );
        assert_eq!(
            ask(1, CMD_GET, false, &[(ATTR_ADDR_IPV4, &none)]).0,
            Err(errno::ESRCH)
        );
        assert_eq!(
            ask(1, CMD_GET, false, &[(ATTR_ADDR_IPV4, &[1, 2])]).0,
            Err(errno::EINVAL)
        );
        assert_eq!(ask(1, 9, true, &[]).0, Err(errno::EOPNOTSUPP));
    }

    #[test]
    fn a_dump_ends_with_done() {
        let (r, n) = ask(1 | 0x300, CMD_GET, false, &[]);
        assert_eq!(r, Ok(()));
        assert!(n >= 1);
    }

    #[test]
    fn an_entry_says_the_address_the_mss_and_the_cookie() {
        let at = IpAddress::Ipv4(Ipv4Address([192, 0, 2, 1]));
        let body = entry(&at, 1460, &[1, 2, 3, 4]);
        let a = attrs(&body);
        assert_eq!(a[0], (ATTR_ADDR_IPV4, &[192u8, 0, 2, 1][..]));
        assert_eq!(a[1], (ATTR_FOPEN_MSS, &1460u16.to_ne_bytes()[..]));
        assert_eq!(a[2], (ATTR_FOPEN_COOKIE, &[1u8, 2, 3, 4][..]));
    }
}
