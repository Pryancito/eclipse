//! The root queueing discipline of each interface, as rtnetlink's
//! `RTM_NEWQDISC`, `RTM_DELQDISC` and `RTM_GETQDISC` say it
//! (`net/sched/sch_api.c`): what `tc qdisc` adds, replaces, deletes and
//! shows. What a discipline does to the frames that leave is the card's
//! stack's: it is told the one its card has ([`crate::net::set_queue`]).

use super::genl::{attrs, put_attr};
use super::*;
use alloc::collections::BTreeMap;
use alloc::string::String;

pub const RTM_NEWQDISC: u16 = 36;
pub const RTM_DELQDISC: u16 = 37;
pub const RTM_GETQDISC: u16 = 38;
const TCA_KIND: u16 = 1;
const TCA_OPTIONS: u16 = 2;
/// `TC_H_ROOT`, `TC_H_INGRESS`.
const TC_H_ROOT: u32 = 0xFFFF_FFFF;
/// `sizeof(struct tcmsg)`.
const TCMSG_LEN: usize = 20;
/// The kinds this kernel knows (`qdisc_lookup_ops`).
const KINDS: &[&str] = &[
    "pfifo",
    "bfifo",
    "pfifo_head_drop",
    "pfifo_fast",
    "fq",
    "fq_codel",
    "noqueue",
];
/// `pfifo_fast`'s `struct tc_prio_qopt`: 3 bands and `prio2band`.
const PRIO_QOPT: [u8; 20] = [3, 0, 0, 0, 1, 2, 2, 2, 1, 2, 0, 0, 1, 1, 1, 1, 1, 1, 1, 1];

/// An interface's root discipline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Qdisc {
    pub kind: String,
    /// `8001:` and so on; 0 for the one an interface starts with.
    pub handle: u32,
    /// What `TCA_OPTIONS` says, as the discipline keeps it.
    pub options: Vec<u8>,
}

impl Qdisc {
    /// What a FIFO holds at most, in packets (`pfifo`): `None` of the
    /// kinds that do not drop on their own here.
    pub fn limit(&self) -> Option<u32> {
        match self.kind.as_str() {
            "pfifo" | "pfifo_head_drop" | "bfifo" if self.options.len() >= 4 => {
                Some(u32::from_ne_bytes([
                    self.options[0],
                    self.options[1],
                    self.options[2],
                    self.options[3],
                ]))
            }
            _ => None,
        }
    }
}

/// The disciplines set by hand, by interface (its `Arc`'s address): the
/// rest have the one they started with.
static SET: Mutex<BTreeMap<usize, Qdisc>> = Mutex::new(BTreeMap::new());

fn key(iface: &Arc<dyn zcore_drivers::scheme::NetScheme>) -> usize {
    Arc::as_ptr(iface) as *const () as usize
}

/// `tx_queue_len` (`ip link` says `qlen`).
const QLEN: u32 = 1000;

/// What `iface` starts with (`attach_default_qdiscs`): nothing to queue on
/// the loopback, `net.core.default_qdisc` on the rest.
fn default_of(iface: &Arc<dyn zcore_drivers::scheme::NetScheme>) -> Qdisc {
    if iface.is_loopback() {
        return Qdisc {
            kind: "noqueue".into(),
            handle: 0,
            options: Vec::new(),
        };
    }
    let kind =
        crate::net::sysctl::get("core", "default_qdisc").unwrap_or_else(|| "pfifo_fast".into());
    let options = match kind.as_str() {
        "pfifo_fast" => PRIO_QOPT.to_vec(),
        "pfifo" => QLEN.to_ne_bytes().to_vec(),
        _ => Vec::new(),
    };
    Qdisc {
        kind,
        handle: 0,
        options,
    }
}

/// The root discipline of `iface` now.
pub fn of(iface: &Arc<dyn zcore_drivers::scheme::NetScheme>) -> Qdisc {
    let set = SET.lock();
    set.get(&key(iface))
        .cloned()
        .unwrap_or_else(|| default_of(iface))
}

/// The options a new discipline keeps of what was asked (`fifo_init`: a
/// FIFO without a limit holds `tx_queue_len` packets, or that many of
/// the MTU in bytes).
fn options_of(kind: &str, given: Option<&[u8]>, mtu: usize) -> Result<Vec<u8>, i32> {
    match kind {
        "pfifo" | "pfifo_head_drop" | "bfifo" => match given {
            Some(p) if p.len() >= 4 => Ok(p[..4].to_vec()),
            Some(_) => Err(errno::EINVAL),
            None if kind == "bfifo" => Ok((QLEN * mtu as u32).to_ne_bytes().to_vec()),
            None => Ok(QLEN.to_ne_bytes().to_vec()),
        },
        "pfifo_fast" => Ok(PRIO_QOPT.to_vec()),
        _ => Ok(given.map(<[u8]>::to_vec).unwrap_or_default()),
    }
}

struct Asked<'a> {
    ifindex: i32,
    handle: u32,
    parent: u32,
    kind: Option<String>,
    options: Option<&'a [u8]>,
}

fn parse(data: &[u8]) -> Option<Asked<'_>> {
    let hdr = size_of::<NetlinkMessageHeader>();
    let tc = data.get(hdr..hdr + TCMSG_LEN)?;
    let word = |i: usize| u32::from_ne_bytes([tc[i], tc[i + 1], tc[i + 2], tc[i + 3]]);
    let mut asked = Asked {
        ifindex: word(4) as i32,
        handle: word(8),
        parent: word(12),
        kind: None,
        options: None,
    };
    for (ty, p) in attrs(&data[hdr + TCMSG_LEN..]) {
        match ty {
            TCA_KIND => {
                let name = p.split(|&b| b == 0).next().unwrap_or(&[]);
                asked.kind = Some(String::from_utf8_lossy(name).into_owned());
            }
            TCA_OPTIONS => asked.options = Some(p),
            _ => {}
        }
    }
    Some(asked)
}

/// The `RTM_NEWQDISC` that says `q`, the root of interface `ifindex`.
fn message(
    req: &NetlinkMessageHeader,
    nl_pid: u32,
    flags: u16,
    ifindex: u32,
    q: &Qdisc,
) -> Vec<u8> {
    let mut msg = Vec::new();
    msg.push_ext(NetlinkMessageHeader {
        nlmsg_len: 0,
        nlmsg_type: RTM_NEWQDISC,
        nlmsg_flags: NetlinkMessageFlags::from_bits_truncate(flags),
        nlmsg_seq: req.nlmsg_seq,
        nlmsg_pid: nl_pid,
    });
    msg.extend_from_slice(&[0, 0, 0, 0]);
    msg.extend_from_slice(&ifindex.to_ne_bytes());
    msg.extend_from_slice(&q.handle.to_ne_bytes());
    msg.extend_from_slice(&TC_H_ROOT.to_ne_bytes());
    // `tcm_info`: the references, 2 of a root as Linux counts them.
    msg.extend_from_slice(&2u32.to_ne_bytes());
    let mut kind = Vec::from(q.kind.as_bytes());
    kind.push(0);
    put_attr(&mut msg, TCA_KIND, &kind);
    if !q.options.is_empty() || q.kind != "noqueue" {
        put_attr(&mut msg, TCA_OPTIONS, &q.options);
    }
    msg.set_ext(0, msg.len() as u32);
    msg
}

/// The next handle of a discipline (`qdisc_alloc_handle`: `8001:`, ...).
fn next_handle(set: &BTreeMap<usize, Qdisc>) -> u32 {
    let most = set.values().map(|q| q.handle >> 16).max().unwrap_or(0x8000);
    (most.max(0x8000) + 1) << 16
}

/// A message of `ty` to rtnetlink: what it asked of the disciplines,
/// with its answer on `buffer`.
pub(super) fn handle(
    ty: u16,
    header: &NetlinkMessageHeader,
    data: &[u8],
    nl_pid: u32,
    admin: bool,
    buffer: &mut Vec<Vec<u8>>,
) {
    let flags = header.nlmsg_flags;
    if ty == RTM_GETQDISC && flags.contains(NetlinkMessageFlags::DUMP) {
        let multi = NetlinkMessageFlags::MULTI.bits();
        // Of one interface when the request names it.
        let only = parse(data).map_or(0, |a| a.ifindex);
        for (i, iface) in get_net_device().iter().enumerate() {
            let ifindex = i as u32 + 1;
            if only > 0 && only as u32 != ifindex {
                continue;
            }
            push_netlink_rx(buffer, message(header, nl_pid, multi, ifindex, &of(iface)));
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
        return push_netlink_rx(buffer, done);
    }
    let answer = answer(ty, header, data, nl_pid, admin, buffer);
    push_ack(buffer, header, nl_pid, answer.err().unwrap_or(0));
}

fn answer(
    ty: u16,
    header: &NetlinkMessageHeader,
    data: &[u8],
    nl_pid: u32,
    admin: bool,
    buffer: &mut Vec<Vec<u8>>,
) -> Result<(), i32> {
    if ty != RTM_GETQDISC && !admin {
        return Err(errno::EPERM);
    }
    let asked = parse(data).ok_or(errno::EINVAL)?;
    let iface = crate::net::iface_by_linux_ifindex(asked.ifindex.max(0) as u32)
        .map_err(|_| errno::ENODEV)?;
    // Only the root here: a class of it is nothing there is, and the
    // ingress side has no discipline to add.
    if asked.parent != TC_H_ROOT {
        return Err(if asked.parent == 0xFFFF_FFF1 {
            errno::EOPNOTSUPP
        } else {
            errno::ENOENT
        });
    }
    let now = of(&iface);
    match ty {
        RTM_GETQDISC => {
            push_netlink_rx(
                buffer,
                message(header, nl_pid, 0, asked.ifindex as u32, &now),
            );
            Ok(())
        }
        RTM_DELQDISC => {
            // `Cannot delete qdisc with handle of zero.`
            if now.handle == 0 {
                return Err(errno::ENOENT);
            }
            SET.lock().remove(&key(&iface));
            crate::net::set_queue(&iface, &of(&iface));
            Ok(())
        }
        _ => {
            let create = header.nlmsg_flags.contains(NetlinkMessageFlags::CREATE);
            let replace = header.nlmsg_flags.contains(NetlinkMessageFlags::REPLACE);
            let excl = header.nlmsg_flags.contains(NetlinkMessageFlags::EXCL);
            let kind = asked.kind.clone().ok_or(errno::EINVAL)?;
            // `Specified qdisc kind is unknown.`
            if !KINDS.contains(&kind.as_str()) {
                return Err(errno::ENOENT);
            }
            let options = options_of(&kind, asked.options, iface.get_mtu())?;
            let mut set = SET.lock();
            let had = now.handle != 0;
            if had && kind == now.kind && !replace && !excl {
                // A change of the one there.
                set.insert(
                    key(&iface),
                    Qdisc {
                        options,
                        ..now.clone()
                    },
                );
            } else {
                if !create {
                    return Err(errno::ENOENT);
                }
                // `Exclusivity flag on, cannot modify.`
                if had && excl {
                    return Err(errno::EEXIST);
                }
                let handle = match asked.handle {
                    0 => next_handle(&set),
                    h => h,
                };
                set.insert(
                    key(&iface),
                    Qdisc {
                        kind,
                        handle,
                        options,
                    },
                );
            }
            let q = set.get(&key(&iface)).cloned().unwrap_or(now);
            drop(set);
            crate::net::set_queue(&iface, &q);
            Ok(())
        }
    }
}

/// Forget what was set of the interfaces that are gone.
pub fn prune() {
    let alive: Vec<usize> = get_net_device().iter().map(key).collect();
    SET.lock().retain(|k, _| alive.contains(k));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fifo_keeps_its_limit_or_the_queue_length() {
        assert_eq!(
            options_of("pfifo", Some(&0u32.to_ne_bytes()), 1500),
            Ok(0u32.to_ne_bytes().to_vec())
        );
        assert_eq!(
            options_of("pfifo", None, 1500),
            Ok(1000u32.to_ne_bytes().to_vec())
        );
        assert_eq!(
            options_of("bfifo", None, 1500),
            Ok(1_500_000u32.to_ne_bytes().to_vec())
        );
        assert_eq!(options_of("pfifo", Some(&[1]), 1500), Err(errno::EINVAL));
        let q = Qdisc {
            kind: "pfifo".into(),
            handle: 0x8001_0000,
            options: 0u32.to_ne_bytes().to_vec(),
        };
        assert_eq!(q.limit(), Some(0));
        let fq = Qdisc {
            kind: "fq".into(),
            handle: 0x8001_0000,
            options: Vec::new(),
        };
        assert_eq!(fq.limit(), None);
    }

    #[test]
    fn handles_count_from_8001() {
        let mut set = BTreeMap::new();
        assert_eq!(next_handle(&set), 0x8001_0000);
        set.insert(
            1,
            Qdisc {
                kind: "fq".into(),
                handle: 0x8001_0000,
                options: Vec::new(),
            },
        );
        assert_eq!(next_handle(&set), 0x8002_0000);
    }
}
