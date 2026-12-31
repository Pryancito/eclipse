//! Generic netlink (`NETLINK_GENERIC`): the controller, `nlctrl`, which
//! names the families, and the families behind it: `TASKSTATS`
//! (`kernel/taskstats.c`), per-task and per-process statistics asked by
//! pid, and `tcp_metrics` ([`super::tcp_metrics`]).

use super::*;
use crate::process::ProcessExt;
use zircon_object::object::KoID;

/// `GENL_ID_CTRL`, the controller's own family id.
pub const GENL_ID_CTRL: u16 = 0x10;
/// The id `TASKSTATS` is given. Linux hands ids out from `GENL_START_ALLOC`
/// as families register; nothing may assume one, which is why `nlctrl` is
/// asked.
pub const TASKSTATS_FAMILY_ID: u16 = 0x16;

const CTRL_CMD_NEWFAMILY: u8 = 1;
const CTRL_CMD_GETFAMILY: u8 = 3;
const CTRL_ATTR_FAMILY_ID: u16 = 1;
const CTRL_ATTR_FAMILY_NAME: u16 = 2;
const CTRL_ATTR_VERSION: u16 = 3;
const CTRL_ATTR_HDRSIZE: u16 = 4;
const CTRL_ATTR_MAXATTR: u16 = 5;

const TASKSTATS_CMD_GET: u8 = 1;
const TASKSTATS_CMD_NEW: u8 = 2;
const TASKSTATS_CMD_ATTR_PID: u16 = 1;
const TASKSTATS_CMD_ATTR_TGID: u16 = 2;
const TASKSTATS_TYPE_PID: u16 = 1;
const TASKSTATS_TYPE_TGID: u16 = 2;
const TASKSTATS_TYPE_STATS: u16 = 3;
const TASKSTATS_TYPE_AGGR_PID: u16 = 4;
const TASKSTATS_TYPE_AGGR_TGID: u16 = 5;
/// `TASKSTATS_VERSION` of the layout below.
const TASKSTATS_VERSION: u16 = 17;
/// `sizeof(struct taskstats)` at version 17.
pub const TASKSTATS_LEN: usize = 688;
const NLA_F_NESTED: u16 = 1 << 15;
const NLA_TYPE_MASK: u16 = !(NLA_F_NESTED | (1 << 14));

/// `struct genlmsghdr`.
const GENL_HDRLEN: usize = 4;

/// A family: its name, id, version and highest attribute.
struct Family {
    name: &'static str,
    id: u16,
    version: u32,
    maxattr: u32,
}

const FAMILIES: [Family; 3] = [
    Family {
        name: "nlctrl",
        id: GENL_ID_CTRL,
        version: 2,
        maxattr: 10,
    },
    Family {
        name: "TASKSTATS",
        id: TASKSTATS_FAMILY_ID,
        version: 1,
        maxattr: 4,
    },
    Family {
        name: "tcp_metrics",
        id: super::tcp_metrics::TCP_METRICS_FAMILY_ID,
        version: super::tcp_metrics::TCP_METRICS_VERSION,
        maxattr: super::tcp_metrics::TCP_METRICS_MAXATTR,
    },
];

/// The attributes of `body`, `(type, payload)`, as `nla_for_each_attr`
/// walks them; a truncated one ends the walk.
pub(super) fn attrs(body: &[u8]) -> Vec<(u16, &[u8])> {
    let mut out = Vec::new();
    let mut off = 0;
    while body.len().saturating_sub(off) >= 4 {
        let len = u16::from_ne_bytes([body[off], body[off + 1]]) as usize;
        let ty = u16::from_ne_bytes([body[off + 2], body[off + 3]]) & NLA_TYPE_MASK;
        if len < 4 || off + len > body.len() {
            break;
        }
        out.push((ty, &body[off + 4..off + len]));
        off += (len + 3) & !3;
    }
    out
}

pub(super) fn put_attr(msg: &mut Vec<u8>, ty: u16, payload: &[u8]) {
    msg.extend_from_slice(&((4 + payload.len()) as u16).to_ne_bytes());
    msg.extend_from_slice(&ty.to_ne_bytes());
    msg.extend_from_slice(payload);
    msg.align4();
}

/// A message of family `ty` answering `req`, genl command `cmd`, with the
/// attributes `body` (already laid out).
pub(super) fn reply(
    req: &NetlinkMessageHeader,
    nl_pid: u32,
    ty: u16,
    flags: u16,
    cmd: u8,
    version: u8,
    body: &[u8],
) -> Vec<u8> {
    let mut msg = Vec::new();
    msg.push_ext(NetlinkMessageHeader {
        nlmsg_len: 0,
        nlmsg_type: ty,
        nlmsg_flags: NetlinkMessageFlags::from_bits_truncate(flags),
        nlmsg_seq: req.nlmsg_seq,
        nlmsg_pid: nl_pid,
    });
    msg.extend_from_slice(&[cmd, version, 0, 0]);
    msg.extend_from_slice(body);
    msg.align4();
    msg.set_ext(0, msg.len() as u32);
    msg
}

fn family_attrs(f: &Family) -> Vec<u8> {
    let mut body = Vec::new();
    let mut name = Vec::from(f.name.as_bytes());
    name.push(0);
    put_attr(&mut body, CTRL_ATTR_FAMILY_NAME, &name);
    put_attr(&mut body, CTRL_ATTR_FAMILY_ID, &f.id.to_ne_bytes());
    put_attr(&mut body, CTRL_ATTR_VERSION, &f.version.to_ne_bytes());
    put_attr(&mut body, CTRL_ATTR_HDRSIZE, &0u32.to_ne_bytes());
    put_attr(&mut body, CTRL_ATTR_MAXATTR, &f.maxattr.to_ne_bytes());
    body
}

/// One message `data` (header included) to a `NETLINK_GENERIC` socket: its
/// answers go on `buffer`.
pub(super) fn handle(
    header: &NetlinkMessageHeader,
    data: &[u8],
    nl_pid: u32,
    admin: bool,
    buffer: &mut Vec<Vec<u8>>,
) {
    let hdr = size_of::<NetlinkMessageHeader>();
    if data.len() < hdr + GENL_HDRLEN {
        return push_ack(buffer, header, nl_pid, errno::EINVAL);
    }
    let cmd = data[hdr];
    let body = &data[hdr + GENL_HDRLEN..];
    let answer = match header.nlmsg_type {
        GENL_ID_CTRL => control(header, cmd, body, nl_pid, buffer),
        TASKSTATS_FAMILY_ID => taskstats(header, cmd, body, nl_pid, buffer),
        super::tcp_metrics::TCP_METRICS_FAMILY_ID => {
            super::tcp_metrics::handle(header, cmd, body, nl_pid, admin, buffer)
        }
        // `genl_family_rcv_msg`: no such family.
        _ => Err(errno::ENOENT),
    };
    match answer {
        Ok(()) => push_ack(buffer, header, nl_pid, 0),
        Err(e) => push_ack(buffer, header, nl_pid, e),
    }
}

fn control(
    header: &NetlinkMessageHeader,
    cmd: u8,
    body: &[u8],
    nl_pid: u32,
    buffer: &mut Vec<Vec<u8>>,
) -> Result<(), i32> {
    if cmd != CTRL_CMD_GETFAMILY {
        return Err(errno::EOPNOTSUPP);
    }
    if header.nlmsg_flags.contains(NetlinkMessageFlags::DUMP) {
        let multi = NetlinkMessageFlags::MULTI.bits();
        for f in FAMILIES.iter() {
            let msg = reply(
                header,
                nl_pid,
                GENL_ID_CTRL,
                multi,
                CTRL_CMD_NEWFAMILY,
                2,
                &family_attrs(f),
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
        return Ok(());
    }
    let mut found = None;
    for (ty, payload) in attrs(body) {
        match ty {
            CTRL_ATTR_FAMILY_ID if payload.len() >= 2 => {
                let id = u16::from_ne_bytes([payload[0], payload[1]]);
                found = Some(FAMILIES.iter().find(|f| f.id == id).ok_or(errno::ENOENT)?);
            }
            CTRL_ATTR_FAMILY_NAME => {
                let name = payload.split(|&b| b == 0).next().unwrap_or(&[]);
                found = Some(
                    FAMILIES
                        .iter()
                        .find(|f| f.name.as_bytes() == name)
                        .ok_or(errno::ENOENT)?,
                );
            }
            _ => {}
        }
    }
    let f = found.ok_or(errno::EINVAL)?;
    let msg = reply(
        header,
        nl_pid,
        GENL_ID_CTRL,
        0,
        CTRL_CMD_NEWFAMILY,
        2,
        &family_attrs(f),
    );
    push_netlink_rx(buffer, msg);
    Ok(())
}

fn taskstats(
    header: &NetlinkMessageHeader,
    cmd: u8,
    body: &[u8],
    nl_pid: u32,
    buffer: &mut Vec<Vec<u8>>,
) -> Result<(), i32> {
    if cmd != TASKSTATS_CMD_GET {
        return Err(errno::EOPNOTSUPP);
    }
    let u32_of = |p: &[u8]| (p.len() >= 4).then(|| u32::from_ne_bytes([p[0], p[1], p[2], p[3]]));
    let mut ask = None;
    for (ty, payload) in attrs(body) {
        match ty {
            TASKSTATS_CMD_ATTR_PID => ask = Some((false, u32_of(payload).ok_or(errno::EINVAL)?)),
            TASKSTATS_CMD_ATTR_TGID => ask = Some((true, u32_of(payload).ok_or(errno::EINVAL)?)),
            _ => {}
        }
    }
    // A listener registering for exit records (`REGISTER_CPUMASK`) is not
    // here: nothing is sent at exit.
    let (whole, id) = ask.ok_or(errno::EINVAL)?;
    let stats = if whole {
        stats_of_tgid(id as KoID)
    } else {
        stats_of_pid(id as KoID)
    }
    .ok_or(errno::ESRCH)?;
    let (aggr, idty) = if whole {
        (TASKSTATS_TYPE_AGGR_TGID, TASKSTATS_TYPE_TGID)
    } else {
        (TASKSTATS_TYPE_AGGR_PID, TASKSTATS_TYPE_PID)
    };
    let mut nested = Vec::new();
    put_attr(&mut nested, idty, &id.to_ne_bytes());
    put_attr(&mut nested, TASKSTATS_TYPE_STATS, &stats);
    let mut body = Vec::new();
    put_attr(&mut body, aggr | NLA_F_NESTED, &nested);
    let msg = reply(
        header,
        nl_pid,
        TASKSTATS_FAMILY_ID,
        0,
        TASKSTATS_CMD_NEW,
        1,
        &body,
    );
    push_netlink_rx(buffer, msg);
    Ok(())
}

fn put_u32(b: &mut [u8], off: usize, v: u32) {
    b[off..off + 4].copy_from_slice(&v.to_ne_bytes());
}
fn put_u64(b: &mut [u8], off: usize, v: u64) {
    b[off..off + 8].copy_from_slice(&v.to_ne_bytes());
}

/// `fill_stats` of one thread: who it is and what it has run
/// (`bacct_add_tsk`); the delay counters are 0, as with delay accounting
/// off.
fn stats_of_pid(tid: KoID) -> Option<[u8; TASKSTATS_LEN]> {
    let (proc, thread) = crate::process::find_thread(tid)?;
    let lp = proc.try_linux()?;
    let mut b = [0u8; TASKSTATS_LEN];
    b[0..2].copy_from_slice(&TASKSTATS_VERSION.to_ne_bytes());
    if !lp.has_execed() {
        b[8] = 0x01; // AFORK
    }
    let (utime, stime) = (thread.get_time(), thread.get_sys_time());
    put_u64(&mut b, 64, utime + stime); // cpu_run_real_total
    put_u64(&mut b, 72, utime + stime); // cpu_run_virtual_total
    let comm = crate::fs::proc_comm(&proc);
    let n = comm.len().min(31);
    b[80..80 + n].copy_from_slice(&comm.as_bytes()[..n]);
    let creds = lp.credentials();
    put_u32(&mut b, 120, creds.ruid);
    put_u32(&mut b, 124, creds.rgid);
    put_u32(&mut b, 128, tid as u32);
    put_u32(&mut b, 132, lp.parent().map(|p| p.id() as u32).unwrap_or(0));
    let now = kernel_hal::timer::timer_now().as_nanos() as u64;
    let start = lp.start_time_ns();
    let boot = kernel_hal::timer::wall_clock_now()
        .saturating_sub(kernel_hal::timer::timer_now())
        .as_nanos() as u64;
    let btime = (boot + start) / 1_000_000_000;
    put_u32(&mut b, 136, btime as u32);
    put_u64(&mut b, 144, now.saturating_sub(start) / 1000); // ac_etime, usec
    put_u64(&mut b, 152, utime / 1000);
    put_u64(&mut b, 160, stime / 1000);
    put_u64(&mut b, 288, utime / 1000); // ac_utimescaled
    put_u64(&mut b, 296, stime / 1000);
    put_u64(&mut b, 304, utime + stime);
    put_u64(&mut b, 344, btime); // ac_btime64
    put_u32(&mut b, 368, proc.id() as u32); // ac_tgid
    Some(b)
}

/// `fill_stats_for_tgid`: what the threads of the process add up to.
fn stats_of_tgid(pid: KoID) -> Option<[u8; TASKSTATS_LEN]> {
    let proc = crate::process::find_task(pid)?;
    let mut b = [0u8; TASKSTATS_LEN];
    b[0..2].copy_from_slice(&TASKSTATS_VERSION.to_ne_bytes());
    let (utime, stime) = proc.cpu_time_ns();
    put_u64(&mut b, 64, utime + stime);
    put_u64(&mut b, 72, utime + stime);
    put_u64(&mut b, 152, utime / 1000);
    put_u64(&mut b, 160, stime / 1000);
    put_u64(&mut b, 288, utime / 1000);
    put_u64(&mut b, 296, stime / 1000);
    Some(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(ty: u16, flags: u16, cmd: u8, attrs_: &[(u16, &[u8])]) -> Vec<Vec<u8>> {
        let mut body = Vec::new();
        for (t, p) in attrs_ {
            put_attr(&mut body, *t, p);
        }
        let req = NetlinkMessageHeader {
            nlmsg_len: 0,
            nlmsg_type: ty,
            nlmsg_flags: NetlinkMessageFlags::from_bits_truncate(flags),
            nlmsg_seq: 9,
            nlmsg_pid: 0,
        };
        let msg = reply(&req, 0, ty, flags, cmd, 1, &body);
        let mut out = Vec::new();
        handle(&req, &msg, 77, true, &mut out);
        out
    }

    fn error_of(msg: &[u8]) -> Option<i32> {
        let ty = u16::from_ne_bytes([msg[4], msg[5]]);
        (ty == u16::from(NetlinkMessageType::Error))
            .then(|| i32::from_ne_bytes([msg[16], msg[17], msg[18], msg[19]]))
    }

    #[test]
    fn the_controller_names_taskstats_and_nothing_it_does_not_have() {
        let out = ask(
            GENL_ID_CTRL,
            1,
            CTRL_CMD_GETFAMILY,
            &[(CTRL_ATTR_FAMILY_NAME, b"TASKSTATS\0")],
        );
        assert_eq!(out.len(), 1);
        let body = &out[0][16 + GENL_HDRLEN..];
        assert_eq!(out[0][16], CTRL_CMD_NEWFAMILY);
        let id = attrs(body)
            .into_iter()
            .find(|(t, _)| *t == CTRL_ATTR_FAMILY_ID)
            .map(|(_, p)| u16::from_ne_bytes([p[0], p[1]]));
        assert_eq!(id, Some(TASKSTATS_FAMILY_ID));
        let out = ask(
            GENL_ID_CTRL,
            1,
            CTRL_CMD_GETFAMILY,
            &[(CTRL_ATTR_FAMILY_NAME, b"nope\0")],
        );
        assert_eq!(error_of(&out[0]), Some(-errno::ENOENT));
        let out = ask(GENL_ID_CTRL, 1 | 0x300, CTRL_CMD_GETFAMILY, &[]);
        assert_eq!(out.len(), 4, "three families and DONE");
    }

    #[test]
    fn taskstats_without_a_task_is_esrch_and_without_a_pid_einval() {
        let out = ask(
            TASKSTATS_FAMILY_ID,
            1,
            TASKSTATS_CMD_GET,
            &[(TASKSTATS_CMD_ATTR_PID, &0x7fff_fff0u32.to_ne_bytes())],
        );
        assert_eq!(error_of(&out[0]), Some(-errno::ESRCH));
        let out = ask(TASKSTATS_FAMILY_ID, 1, TASKSTATS_CMD_GET, &[]);
        assert_eq!(error_of(&out[0]), Some(-errno::EINVAL));
        let out = ask(0x55, 1, 1, &[]);
        assert_eq!(error_of(&out[0]), Some(-errno::ENOENT));
    }

    #[test]
    fn a_nested_attribute_is_walked_and_a_truncated_one_ends_the_walk() {
        let mut body = Vec::new();
        put_attr(&mut body, 1, &[1, 2, 3]);
        put_attr(&mut body, 2 | NLA_F_NESTED, &[9; 8]);
        body.extend_from_slice(&[40, 0, 3, 0]);
        let a = attrs(&body);
        assert_eq!(a.len(), 2);
        assert_eq!(a[0], (1, &[1u8, 2, 3][..]));
        assert_eq!(a[1].0, 2);
    }
}
