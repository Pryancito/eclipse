use super::*;
use crate::file::{anon_fd_flags, ANON_CLOEXEC, ANON_NONBLOCK};
use crate::narrow::msghdr::CmsgLayout;
use crate::narrow::sockopt::OptOut;
use crate::outparams::hand_out_pair;
use alloc::vec::Vec;
use core::convert::TryInto;
use core::mem::size_of;
use kernel_hal::user::UserInOutPtr;
use linux_object::{
    fs::{split_path, FileLike, OpenFlags, PollEvents},
    net::*,
    thread::ThreadExt,
};

/// hunter's per-application firewall, asked by `connect`, `bind`, `sendto`
/// and `sendmsg` before they touch the socket.
mod hunter_firewall;

/// AF_UNIX pathnames: absolute registry keys, the socket's node, and the
/// permission to reach it.
mod unix_path;

/// `socketpair` of an inet family: `inet_create`'s refusal, or `EOPNOTSUPP`.
mod inet_pair;

/// `socket`/`socketpair` of a type or family that is not served.
#[cfg(test)]
mod socket_create_tests;

/// `recvfrom` takes a whole message as big as `recvmsg` does.
#[cfg(test)]
mod recvfrom_cap_tests;
/// `SCM_CREDENTIALS` sent, checked and received as Linux does.
#[cfg(test)]
mod scm_credentials_tests;
/// `sendmsg` on a stream sends past one 64 KiB kernel copy.
#[cfg(test)]
mod sendmsg_stream_chunk_tests;
#[cfg(test)]
mod sockopt_roundtrip_tests;
/// `MSG_OOB` on a unix socket is refused (Linux CVE-2025-38236).
#[cfg(test)]
mod unix_oob_tests;
use hunter::firewall::Direction as NetDirection;

const MSG_DONTWAIT: usize = 0x40;
/// `MSG_FASTOPEN`: a TCP send that opens the connection, with its data in
/// the SYN.
const MSG_FASTOPEN: usize = 0x2000_0000;
/// `MSG_OOB`: out-of-band data.
const MSG_OOB: usize = 0x1;
/// `MSG_WAITFORONE`: `recvmmsg` stops waiting once one datagram is in.
const MSG_WAITFORONE: usize = 0x1_0000;
#[cfg_attr(not(test), allow(dead_code))]
const MSG_PEEK: usize = 0x2;
const MSG_NOSIGNAL: usize = 0x4000;
/// Close-on-exec for fds installed from `SCM_RIGHTS` (`linux/socket.h`).
const MSG_CMSG_CLOEXEC: usize = 0x4000_0000;

/// Whether `recvmsg`/`recvmmsg` should mark SCM_RIGHTS fds `FD_CLOEXEC`.
fn scm_rights_cloexec(flags: usize) -> bool {
    flags & MSG_CMSG_CLOEXEC != 0
}

/// A socket whose `write` answers `EAGAIN` for "queue full": unix (bounded
/// peer buffer) and a stream socket of the stack that runs as a process
/// (what that stack still takes).
pub(crate) fn queue_is_bounded(file_like: &Arc<dyn FileLike>) -> bool {
    file_like.downcast_ref::<UnixSocketState>().is_some()
        || file_like
            .downcast_ref::<linux_object::net::user_stack::ServedTcpSocket>()
            .is_some()
}

/// How a `send`-family call treats the two things its flags decide.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SendMode {
    /// Wait for room in a full queue instead of answering `EAGAIN`.
    wait: bool,
    /// Pair `EPIPE` with `SIGPIPE`.
    sigpipe: bool,
}

/// `sock_sendmsg` flag handling. Waiting is for a socket whose `write`
/// queues into a bounded buffer and says `EAGAIN` when it is full (unix,
/// UDP, TCP) unless the fd is `O_NONBLOCK` or the call says
/// `MSG_DONTWAIT`. `SIGPIPE` is the
/// default for a dead peer, and `MSG_NOSIGNAL` is the one way to opt out.
///
/// Both flags used to be ignored: a blocking `sendto`/`sendmsg` on a full
/// unix socket came back `EAGAIN`, and `EPIPE` never killed anyone.
fn send_mode(flags: usize, fd_non_block: bool, bounded_queue: bool) -> SendMode {
    SendMode {
        wait: bounded_queue && !fd_non_block && flags & MSG_DONTWAIT == 0,
        sigpipe: flags & MSG_NOSIGNAL == 0,
    }
}

/// Whether an `EPIPE` of this socket comes with `SIGPIPE`: a stream's
/// does (`sk_stream_error`, `unix_stream_sendmsg`); a datagram socket's,
/// and a raw one's, is the answer alone (`sock_alloc_send_pskb`,
/// `unix_dgram_sendmsg`).
pub(crate) fn signals_epipe(socket: &dyn Socket) -> bool {
    !matches!(
        socket.socket_type(),
        Some(SocketType::SOCK_DGRAM | SocketType::SOCK_RAW)
    )
}

/// What Landlock's network hooks see of `socket`: TCP or UDP, and its
/// family (`sk_is_tcp`, `sk_is_udp`). Any other socket is not theirs.
fn landlock_proto(socket: &dyn Socket) -> Option<(linux_object::landlock::net::Proto, u16)> {
    use linux_object::landlock::net::Proto;
    let family = socket.so_domain()?;
    if family != 2 && family != 10 {
        return None;
    }
    let protocol = socket.so_protocol().unwrap_or(0);
    // `sk_is_tcp`: an MPTCP socket is not one.
    if protocol == 262 {
        return None;
    }
    if socket.is_tcp() {
        return Some((Proto::Tcp, family as u16));
    }
    match socket.socket_type()? {
        SocketType::SOCK_STREAM if matches!(protocol, 0 | 6) => Some((Proto::Tcp, family as u16)),
        SocketType::SOCK_DGRAM if matches!(protocol, 0 | 17 | 136) => {
            Some((Proto::Udp, family as u16))
        }
        _ => None,
    }
}

/// What Landlock's hooks see of `socket` itself: its family and addresses.
fn landlock_sock(socket: &dyn Socket, family: u16) -> linux_object::landlock::net::Sock {
    let ip = |e: Option<Endpoint>| match e {
        Some(Endpoint::Ip(ip)) => Some((ip.addr, ip.port)),
        _ => None,
    };
    linux_object::landlock::net::Sock {
        family,
        local: ip(socket.endpoint()),
        remote: ip(socket.remote_endpoint()),
    }
}

/// The bytes of an address read by [`read_sockaddr`].
fn sockaddr_bytes(sa: &SockAddr) -> &[u8] {
    #[allow(unsafe_code)]
    unsafe {
        core::slice::from_raw_parts(sa as *const SockAddr as *const u8, size_of::<SockAddr>())
    }
}

/// `hook_socket_sendmsg` for a send to `name` (`None`: no name given).
fn landlock_send(
    file_like: &Arc<dyn FileLike>,
    name: Option<(&SockAddr, usize)>,
    flags: usize,
) -> LxResult<()> {
    let Ok(socket) = file_like.as_socket() else {
        return Ok(());
    };
    let Some((proto, family)) = landlock_proto(socket) else {
        return Ok(());
    };
    if !linux_object::landlock::current().is_some() {
        return Ok(());
    }
    const MSG_FASTOPEN: usize = 0x2000_0000;
    linux_object::landlock::net::sendmsg(
        proto,
        &landlock_sock(socket, family),
        name.map(|(sa, len)| (sockaddr_bytes(sa), len)),
        flags & MSG_FASTOPEN != 0,
    )
}

/// What a send's name is to the socket's family, before it is read as an
/// address: `None` when the family ignores it, as if no name had been given.
///
/// - An IP stream takes a name only for Fast Open (`tcp_sendmsg`), so any
///   other name, short or of any family, is not looked at.
/// - UDP over IPv4 wants a whole `sockaddr_in` and reads `AF_UNSPEC` as
///   `AF_INET` (`udp_sendmsg`); over IPv6 `AF_UNSPEC` is no name at all
///   (`udpv6_sendmsg`).
/// - A unix stream refuses any name: `EISCONN` connected, `EOPNOTSUPP` not
///   (`unix_stream_sendmsg`), however short.
fn send_name(
    file_like: &Arc<dyn FileLike>,
    mut sa: SockAddr,
    len: usize,
    flags: usize,
) -> LxResult<Option<SockAddr>> {
    const MSG_FASTOPEN: usize = 0x2000_0000;
    let Ok(socket) = file_like.as_socket() else {
        return Ok(Some(sa));
    };
    #[allow(unsafe_code)]
    let family = unsafe { sa.family };
    let protocol = socket.so_protocol().unwrap_or(0);
    let udp = matches!(protocol, 0 | 17 | 136);
    match (socket.so_domain(), socket.socket_type()) {
        (Some(2) | Some(10), Some(SocketType::SOCK_STREAM))
            if socket.is_tcp() || matches!(protocol, 0 | 6 | 262) =>
        {
            Ok((flags & MSG_FASTOPEN != 0).then_some(sa))
        }
        (Some(2), Some(SocketType::SOCK_DGRAM)) if udp => {
            if len < 16 {
                return Err(LxError::EINVAL);
            }
            if family == AF_UNSPEC {
                sa.family = AF_INET;
            }
            Ok(Some(sa))
        }
        (Some(10), Some(SocketType::SOCK_DGRAM)) if udp => {
            if len < 2 {
                return Err(LxError::EINVAL);
            }
            Ok((family != AF_UNSPEC).then_some(sa))
        }
        (Some(1), Some(SocketType::SOCK_STREAM)) if len > 0 => {
            let connected = file_like
                .clone()
                .downcast_arc::<UnixSocketState>()
                .is_ok_and(|u| u.is_connected());
            Err(if connected {
                LxError::EISCONN
            } else {
                LxError::EOPNOTSUPP
            })
        }
        _ => Ok(Some(sa)),
    }
}

/// Read a `sockaddr` from user space, honoring the user-supplied `addrlen`.
///
/// `SockAddr` is a union whose alignment (4, coming from the `u32` fields of
/// the IP/netlink variants) is stricter than a C `struct sockaddr_un` (only
/// 2-byte aligned), and whose size (~110 B) is larger than most concrete
/// address structs. Reading it directly with `UserInPtr::<SockAddr>::read()`
/// therefore had two bugs:
///   (a) it rejected perfectly valid 2-byte-aligned `sockaddr_un` pointers with
///       `EFAULT` (the alignment `check()` requires 4-byte alignment) — this is
///       exactly why connecting to the X11 unix socket failed with
///       "unable to connect to X server: Bad address"; and
///   (b) it always read the full union size regardless of `addrlen`, over-
///       reading past a short user buffer that sits near the end of a mapping.
///
/// Copy exactly `addrlen` bytes (capped at the union size) byte-wise, at
/// 1-byte alignment, into a zeroed buffer instead, matching Linux
/// `move_addr_to_kernel` semantics.
#[allow(unsafe_code)]
fn read_sockaddr(addr: usize, addrlen: usize) -> Result<SockAddr, LxError> {
    // `move_addr_to_kernel`: a length that is negative as an `int` or longer
    // than a `sockaddr_storage` is `EINVAL`, and none at all copies nothing
    // -- the family's own check then refuses it (`sockaddr_to_endpoint`).
    let len = addrlen as u32 as i32;
    if !(0..=SOCKADDR_STORAGE_LEN).contains(&len) {
        return Err(LxError::EINVAL);
    }
    if len == 0 {
        return Ok(unsafe { core::mem::zeroed() });
    }
    if addr == 0 {
        return Err(LxError::EFAULT);
    }
    let n = addrlen.min(size_of::<SockAddr>());
    // Zeroed so any address bytes the user did not supply (`addrlen` shorter
    // than the concrete struct) read back as zero, as Linux does.
    let mut storage: SockAddr = unsafe { core::mem::zeroed() };
    if n > 0 {
        let bytes: UserInPtr<u8> = addr.into();
        let src = bytes.read_array(n)?;
        unsafe {
            core::ptr::copy_nonoverlapping(
                src.as_ptr(),
                &mut storage as *mut SockAddr as *mut u8,
                n,
            );
        }
    }
    Ok(storage)
}

/// A family `sockaddr_to_endpoint` parses.
fn known_family(family: u16) -> bool {
    matches!(family, 1 | 2 | 10 | 16 | 17)
}

/// `sizeof(struct sockaddr_storage)`: the most `move_addr_to_kernel` takes.
const SOCKADDR_STORAGE_LEN: i32 = 128;

/// `AF_UNSPEC`: to `connect(2)`, "dissolve the association".
const AF_UNSPEC: u16 = 0;
/// `AF_INET`, which `bind(2)` reads an any-address `AF_UNSPEC` as.
const AF_INET: u16 = 2;

/// Copy an option value out to a `getsockopt` caller.
///
/// `optlen` is a value-result argument (like Linux's `optlen`): the kernel must
/// write at most the caller-supplied `*optlen` bytes and then store the true
/// size back. Previously `optlen` was write-only and the input size was ignored,
/// so an option larger than the caller's buffer (e.g. the 12-byte SO_PEERCRED
/// `ucred` written into a 4-byte buffer) overflowed adjacent user memory.
/// `struct ucred` for `SO_PEERCRED`: `pid`, then the EFFECTIVE uid and gid of
/// the process it names (`cred_to_ucred`, which reads `euid`/`egid`). When
/// no such process exists any more the ids are `-1`, which is what Linux
/// reports for a peer whose credentials it does not hold (`overflowuid`).
fn ucred_of(pid: i32) -> [u8; 12] {
    let (uid, gid) = linux_object::process::find_process(pid as u64)
        .and_then(|p| p.try_linux().map(|lp| lp.credentials()))
        .map(|c| (c.euid, c.egid))
        .unwrap_or((u32::MAX, u32::MAX));
    let mut bytes = [0u8; 12];
    for (i, w) in [pid as u32, uid, gid].iter().enumerate() {
        bytes[i * 4..i * 4 + 4].copy_from_slice(&w.to_ne_bytes());
    }
    bytes
}

/// Bytes for `getsockopt(SO_PEERCRED)`: a live peer via [`ucred_of`], or
/// `{ pid 0, uid -1, gid -1 }` when there is no peer (unconnected, non-unix):
/// `cred_to_ucred` starts from `overflowuid`/`overflowgid` and only a peer
/// with credentials changes them. An all-zero answer said uid 0, root, to
/// anything that authorises by `SO_PEERCRED`; inventing pid 1 before that made
/// seatd treat random TCP sockets as init.
fn peercred_bytes(peer: Option<[u8; 12]>) -> [u8; 12] {
    match peer {
        Some(cred) => cred,
        None => {
            let mut bytes = [0u8; 12];
            bytes[4..8].copy_from_slice(&u32::MAX.to_ne_bytes());
            bytes[8..12].copy_from_slice(&u32::MAX.to_ne_bytes());
            bytes
        }
    }
}

/// The peer's `struct ucred` for `SO_PEERCRED` and the `SCM_CREDENTIALS`
/// fallback: the snapshot the socket took when it was wired (`sk_peer_cred`).
/// Reading the peer process's credentials at query time instead let a
/// client connect, `exec` a setuid binary, and be taken for root. Only an
/// end that could take no snapshot (wired outside any process) falls back
/// to its peer's creator.
fn peer_cred_of(socket: &dyn Socket) -> Option<[u8; 12]> {
    socket
        .peer_cred()
        .or_else(|| socket.peer_pid().map(ucred_of))
}

fn write_sockopt_out(
    out: OptOut,
    optval: UserOutPtr<u32>,
    mut optlen: UserInOutPtr<u32>,
    value: &[u8],
) -> SysResult {
    // The caller's width first, the caller's buffer second, and in that
    // order: a sixteen-byte `timeval` clamped to an eight-byte buffer would
    // write the low half of a native `tv_sec` and call it a whole structure.
    // See [`crate::narrow::sockopt`].
    let value = out.apply(value);
    let max = optlen.read()? as usize;
    let n = sockopt_out_len(max, value.len());
    if n > 0 {
        let mut dst: UserOutPtr<u8> = optval.as_addr().into();
        dst.write_array(&value[..n])?;
    }
    // Report the number of bytes actually written, not the option's full size.
    // `sock_getsockopt()` clamps (`if (len > lv) len = lv;`) before its
    // `put_user(len, optlen)`, and a caller that believes an `optlen` larger
    // than the buffer it supplied goes on to read bytes the kernel never
    // wrote — its own uninitialised stack.
    optlen.write(n as u32)?;
    Ok(0)
}

/// How many bytes of an option value `getsockopt` copies out, which is also
/// what it reports back through `optlen`.
///
/// `sock_getsockopt()` clamps (`if (len > lv) len = lv;`) before its
/// `put_user(len, optlen)`. Reporting the option's *full* size instead, which
/// is what this used to do, tells a caller with a smaller buffer that the
/// kernel wrote more than it did: the caller then reads its own uninitialised
/// stack as part of the answer. `SO_PEERCRED` into a 4-byte `int` is the case
/// that turns up, since a `struct ucred` is 12.
fn sockopt_out_len(requested: usize, actual: usize) -> usize {
    actual.min(requested)
}

/// `struct cmsghdr` is `{ size_t cmsg_len; int cmsg_level; int cmsg_type; }`:
/// 16 bytes on a 64-bit target, followed by the payload, with each message
/// `CMSG_ALIGN`ed to 8.
///
/// A 32-bit caller's is 12 bytes aligned to 4, and **both numbers move at
/// once**, so the walk and the builders below take a [`CmsgLayout`]: the
/// number itself lives there, in one place, as `NATIVE_CMSG.hdr_len`.
#[cfg(test)]
const CMSG_HDR_LEN: usize = crate::narrow::msghdr::NATIVE_CMSG.hdr_len;
/// The largest `msg_controllen` this kernel will read.
///
/// `msg_controllen` is entirely the caller's, and it sizes a `read_array`, so
/// an unbounded one is a multi-gigabyte allocation (an abort, not an error) or
/// a walk off the end of the caller's control buffer. Linux bounds the same
/// thing by `optmem_max`.
const CONTROL_MAX: usize = 64 * 1024;
/// How many `struct mmsghdr` entries one `sendmmsg` or `recvmmsg` walks.
///
/// It was written out twice, once inside `sys_sendmmsg` and once inside
/// `sys_recvmmsg`, which is the shape a drift arrives in: the two halves of
/// one limit, in two method bodies, with nothing comparing them.
const MMSG_MAX: usize = 64;

/// How many entries of the caller's `mmsghdr` array one batch call walks.
///
/// `vlen` is the caller's, and it is the bound of a loop that reads user
/// memory and sends on a socket on every turn, so an unclamped one is a
/// `sendmmsg` that never returns. Clamping rather than refusing is what
/// `sendmmsg(2)` describes: the call answers with how many it sent, and a
/// caller with more to send calls again.
fn mmsg_batch(vlen: usize) -> usize {
    vlen.min(MMSG_MAX)
}

/// The levels of the options only sockets of IPv6 and of ICMPv6 have,
/// which `getsockopt` leaves to the socket ([`Socket::getsockopt_own`]).
const SOL_IPV6: usize = 41;
const SOL_ICMPV6: usize = 58;
/// And the one of a raw socket's own (`IPV6_CHECKSUM`).
const SOL_RAW: usize = 255;
/// UDP's own level, which `udp_getsockopt` keeps for itself.
const SOL_UDP: usize = 17;

/// What `getsockopt` answers for a `level` this socket's family does not
/// handle: `EOPNOTSUPP` or `ENOPROTOOPT`, and Linux tells the two apart by
/// family, not by option.
///
/// - AF_UNIX has no `ops->getsockopt` at all, so `do_sock_getsockopt`
///   (net/socket.c) answers `-EOPNOTSUPP` for every level but `SOL_SOCKET`.
/// - AF_INET hands every level its protocol does not keep (`tcp_getsockopt`
///   keeps `SOL_TCP`, `udp_getsockopt` `SOL_UDP`, `raw_getsockopt` `SOL_RAW`)
///   to `ip_getsockopt`, and `do_ip_getsockopt` opens with
///   `if (level != SOL_IP) return -EOPNOTSUPP;`.
/// - AF_INET6 ends in `ipv6_getsockopt`'s `if (level != SOL_IPV6) return
///   -ENOPROTOOPT;`, and netlink and AF_PACKET refuse a level not their own
///   with `-ENOPROTOOPT` too (`netlink_getsockopt`, `packet_getsockopt`).
///
/// The difference is visible: "setsockopt TCP_NODELAY on a unix socket:
/// Operation not supported" is the message programs that probe a socket of
/// unknown kind are written against.
fn level_not_handled(sock: &dyn Socket, level: usize) -> LxError {
    match sock.so_domain() {
        Some(d) if d == Domain::AF_UNIX as u32 => LxError::EOPNOTSUPP,
        Some(d) if d == Domain::AF_INET as u32 => {
            let own = (level == SOL_UDP && sock.so_protocol() == Some(17))
                || (level == SOL_RAW && sock.socket_type() == Some(SocketType::SOCK_RAW));
            if own {
                LxError::ENOPROTOOPT
            } else {
                LxError::EOPNOTSUPP
            }
        }
        _ => LxError::ENOPROTOOPT,
    }
}

/// What to do with the `msg_control` of a `sendmsg`: read `SCM_RIGHTS` out of
/// it, ignore it, or refuse the call.
///
/// Both the floor and the ceiling used to be written inside `sendmsg_hdr`,
/// and the floor was a bare `16` -- a second copy of [`CMSG_HDR_LEN`], three
/// hundred lines from the first. A control buffer shorter than one header
/// carries no message, so it is ignored rather than refused: that is what
/// Linux does, and a caller that zeroes a `struct msghdr` and sets only
/// `msg_control` depends on it.
///
/// In `____sys_sendmsg`'s order: no length is no control data, a length past
/// the ceiling is `ENOBUFS` (`sock_kmalloc` refusing more than `optmem_max`),
/// and anything else is copied in, so a NULL `msg_control` with a length is
/// `EFAULT`. Both used to be quiet: NULL with any length was an ordinary
/// send and the ceiling was `EINVAL`.
fn scm_control_action(cmsg: CmsgLayout, is_null: bool, controllen: usize) -> LxResult<bool> {
    if controllen == 0 {
        return Ok(false);
    }
    if controllen > CONTROL_MAX {
        return Err(LxError::ENOBUFS);
    }
    if is_null {
        return Err(LxError::EFAULT);
    }
    Ok(controllen >= cmsg.hdr_len)
}
/// `SOL_SOCKET`, as it appears in `cmsg_level`.
const SOL_SOCKET_LEVEL: i32 = 1;
/// `SCM_RIGHTS`, as it appears in `cmsg_type`.
const SCM_RIGHTS: i32 = 1;
/// `SCM_CREDENTIALS`, as it appears in `cmsg_type`: a `struct ucred` the
/// KERNEL fills in, which is what makes it worth anything to the receiver.
const SCM_CREDENTIALS: i32 = 2;
/// `msg_flags`: ancillary data was dropped because the caller's control buffer
/// could not hold it.
const MSG_CTRUNC: i32 = 0x8;
/// `SOL_SOCKET`, as `setsockopt`/`getsockopt` take it in `level`.
const SOL_SOCKET: usize = 1;
/// `SO_PASSCRED`: attach the sender's credentials to every message read from
/// this socket.
const SO_PASSCRED: usize = 16;
/// `SO_PEERCRED`: `struct ucred { pid_t pid; uid_t uid; gid_t gid; }`, the
/// credentials of the process on the other end of a connected unix socket.
/// seatd reads it to authorize a Wayland client (labwc), and dbus-daemon,
/// polkit and logind decide who a client IS from the answer.
const SO_PEERCRED: usize = 17;
/// `SO_TYPE`: `SOCK_STREAM` / `SOCK_DGRAM` / ... Python's `ssl` asks it of
/// every socket it wraps and refuses the socket unless the answer is
/// `SOCK_STREAM`.
const SO_TYPE: usize = 3;
/// `SO_PEERSEC`: the peer's LSM security context. A kernel with no LSM
/// answers `ENOPROTOOPT`, which is what this one does.
const SO_PEERSEC: usize = 31;
/// `SO_PEERGROUPS`: the peer's supplementary groups. A kernel older than 4.13
/// answers `ENOPROTOOPT`, which is what this one does.
const SO_PEERGROUPS: usize = 59;
/// `net.core.{w,r}mem_default`: what Linux reports for a socket with no queue
/// of its own, which is every unix socket here.
///
/// A tuning number rather than an ABI one -- Linux lets a sysctl move it --
/// so what is fixed about it is that it is a whole number of pages and never
/// zero: a caller that sizes its writes by the answer, as Firefox does for
/// its own IPC channels, would write nothing at all.
const MEM_DEFAULT: usize = linux_object::net::MEM_DEFAULT;

/// The most one `sendmsg`/`recvmsg` moves in a single call on `file_like`.
///
/// `SYSCALL_IO_MAX` everywhere but on a message-oriented AF_UNIX socket,
/// which takes a whole message up to `MEM_DEFAULT`, the `SO_SNDBUF` it
/// reports. A caller sizes its messages by that answer: ipc-channel (Servo's
/// IPC) cuts fragments of `SO_SNDBUF` minus the control-message reserve,
/// about 207 KiB. With a 64 KiB gather every message past 64 KiB came back
/// `EMSGSIZE`, which ipc-channel treats as fatal, while Linux takes it.
///
/// `read`, `write`, `readv` and `writev` ask too: one message is one call
/// whichever way it goes, and a 64 KiB chunk cut a bigger one in two (gVisor
/// `RecvMsgTooLarge`). A write moves at most the writer's own `SO_SNDBUF`,
/// the biggest message it may send; a read at most the biggest a peer may
/// send without `SO_SNDBUFFORCE`, twice `wmem_max`.
pub(crate) fn message_io_cap(file_like: &Arc<dyn FileLike>) -> usize {
    message_io_cap_for(file_like, true)
}

/// [`message_io_cap`] for a read (`writing` false) or a write.
pub(crate) fn message_io_cap_for(file_like: &Arc<dyn FileLike>, writing: bool) -> usize {
    // A TUN or TAP packet is one write and one read, whole: the largest
    // with its headers is under 128 KiB.
    if file_like
        .downcast_ref::<linux_object::net::tun::TunFile>()
        .is_some()
    {
        return super::SYSCALL_IO_MAX.max(1 << 17);
    }
    let Some(unix) = file_like.downcast_ref::<UnixSocketState>() else {
        return super::SYSCALL_IO_MAX;
    };
    if !matches!(
        unix.sock_type(),
        SocketType::SOCK_SEQPACKET | SocketType::SOCK_DGRAM
    ) {
        return super::SYSCALL_IO_MAX;
    }
    let cap = if writing {
        Socket::get_buffer_capacity(unix).map_or(MEM_DEFAULT, |(_, snd)| snd)
    } else {
        2 * MEM_DEFAULT
    };
    cap.max(MEM_DEFAULT).max(super::SYSCALL_IO_MAX)
}

/// The two `SOL_SOCKET` options whose `ENOPROTOOPT` is the answer mainline
/// Linux gives too, so a `getsockopt` for one of them is not worth shouting
/// about.
///
/// dbus, polkit and logind ask every AF_UNIX peer for both on connect, and
/// logging those at `error!` filled the console with a repeating "invalid
/// optname: 31 / invalid optname: 59" that reads like a fault and is not one.
fn is_peer_identity_optname(optname: usize) -> bool {
    matches!(optname, SO_PEERSEC | SO_PEERGROUPS)
}

/// Most file descriptors one `sendmsg` may carry (`SCM_MAX_FD`,
/// include/net/scm.h). Linux answers `EINVAL` above it; without a cap, one
/// `sendmsg` with a 64 KiB control buffer asks the receiver to install 16000
/// descriptors.
const SCM_MAX_FD: usize = 253;

/// Walk a control buffer and return the file descriptor numbers its
/// `SCM_RIGHTS` messages carry, in order.
///
/// Everything here comes from userspace, including `cmsg_len`, so every step
/// is checked: a length that wraps past the end of the buffer, one shorter
/// than the header it claims to be, and an aligned step that would not move
/// forward all stop the walk instead of slicing out of range or spinning.
/// A malformed *tail* is simply where the walk ends, which is what
/// `__cmsg_nxthdr()` does; only the fd count is an error, because Linux makes
/// it one.
fn parse_scm_rights_fds(cmsg: CmsgLayout, ctrl: &[u8]) -> Result<Vec<i32>, LxError> {
    let mut fds: Vec<i32> = Vec::new();
    let mut off = 0usize;
    while off + cmsg.hdr_len <= ctrl.len() {
        let cmsg_len = match cmsg.read_len(&ctrl[off..]) {
            Some(len) => len,
            None => break,
        };
        let ints = off + cmsg.len_width;
        let level = i32::from_ne_bytes(ctrl[ints..ints + 4].try_into().unwrap());
        let typ = i32::from_ne_bytes(ctrl[ints + 4..ints + 8].try_into().unwrap());
        // `CMSG_OK`, which `__scm_send` asks of every message it walks: a
        // length shorter than its own header or past the end of the buffer
        // refuses the whole `sendmsg` with `EINVAL`. It used to end the walk
        // quietly and send the bytes anyway.
        let cmsg_end = match off.checked_add(cmsg_len) {
            Some(end) if cmsg_len >= cmsg.hdr_len && end <= ctrl.len() => end,
            _ => return Err(LxError::EINVAL),
        };
        if level == SOL_SOCKET_LEVEL && typ == SCM_RIGHTS {
            // A trailing partial fd is not one: `as_chunks` drops it, as the
            // kernel's `(cmsg_len - sizeof(cmsghdr)) / sizeof(int)` does.
            for chunk in ctrl[off + cmsg.hdr_len..cmsg_end].as_chunks::<4>().0 {
                if fds.len() == SCM_MAX_FD {
                    return Err(LxError::EINVAL);
                }
                fds.push(i32::from_ne_bytes(*chunk));
            }
        }
        // CMSG_ALIGN(cmsg_len); checked, and required to move forward so a
        // wrapped or zero step cannot spin forever.
        let step = match cmsg.align_up_checked(cmsg_len) {
            Some(s) if s > 0 => s,
            _ => break,
        };
        off = match off.checked_add(step) {
            Some(n) => n,
            None => break,
        };
    }
    Ok(fds)
}

/// The `struct ucred` of the last `SCM_CREDENTIALS` message in a `sendmsg`
/// control buffer, if there is one. A message whose length is not exactly
/// `CMSG_LEN(sizeof(struct ucred))` is `EINVAL` (`__scm_send`; gVisor
/// `NoDataCredPass`). The walk is [`parse_scm_rights_fds`]'s, which has
/// already refused a malformed buffer by the time this one matters.
fn parse_scm_credentials(cmsg: CmsgLayout, ctrl: &[u8]) -> LxResult<Option<[u8; 12]>> {
    let mut off = 0usize;
    let mut found = None;
    while off + cmsg.hdr_len <= ctrl.len() {
        let cmsg_len = match cmsg.read_len(&ctrl[off..]) {
            Some(len) => len,
            None => break,
        };
        let ints = off + cmsg.len_width;
        let level = i32::from_ne_bytes(ctrl[ints..ints + 4].try_into().unwrap());
        let typ = i32::from_ne_bytes(ctrl[ints + 4..ints + 8].try_into().unwrap());
        let end = match off.checked_add(cmsg_len) {
            Some(end) if cmsg_len >= cmsg.hdr_len && end <= ctrl.len() => end,
            _ => return Err(LxError::EINVAL),
        };
        if level == SOL_SOCKET_LEVEL && typ == SCM_CREDENTIALS {
            if cmsg_len != cmsg.hdr_len + 12 {
                return Err(LxError::EINVAL);
            }
            let mut rec = [0u8; 12];
            rec.copy_from_slice(&ctrl[off + cmsg.hdr_len..end]);
            found = Some(rec);
        }
        let step = match cmsg.align_up_checked(cmsg_len) {
            Some(s) if s > 0 => s,
            _ => break,
        };
        off = match off.checked_add(step) {
            Some(n) => n,
            None => break,
        };
    }
    Ok(found)
}

/// Build the single `SCM_RIGHTS` control message `recvmsg` hands back for
/// `fds`, in the layout [`parse_scm_rights_fds`] reads.
///
/// The two are the same 16-byte header written twice, once in each direction,
/// which is why the tests below round-trip them against each other rather than
/// each against a hand-written blob.
#[cfg(test)]
fn build_scm_rights_cmsg(cmsg: CmsgLayout, fds: &[i32]) -> Vec<u8> {
    build_cmsg(
        cmsg,
        SCM_RIGHTS,
        &fds.iter()
            .flat_map(|f| f.to_ne_bytes())
            .collect::<Vec<u8>>(),
    )
}

/// Build one `SOL_SOCKET` control message around `payload`.
///
/// `cmsg_len` counts the header and the payload and NOT the padding, exactly
/// as `CMSG_LEN` does; the padding that follows is what `CMSG_NXTHDR` steps
/// over to reach the next message. Writing the padded length into the header
/// instead would make a lone message look longer than it is and a reader
/// walking two of them land past the second.
#[cfg(test)]
fn build_cmsg(cmsg: CmsgLayout, typ: i32, payload: &[u8]) -> Vec<u8> {
    build_cmsg_at(cmsg, SOL_SOCKET_LEVEL, typ, payload)
}

/// Build one control message of `level` around `payload`, as
/// [`build_cmsg`] builds one of the socket's own.
#[cfg(test)]
fn build_cmsg_at(cmsg: CmsgLayout, level: i32, typ: i32, payload: &[u8]) -> Vec<u8> {
    let cmsg_len = cmsg.hdr_len + payload.len();
    let mut buf = Vec::with_capacity(cmsg.align_up(cmsg_len));
    cmsg.push_len(&mut buf, cmsg_len);
    buf.extend_from_slice(&level.to_ne_bytes());
    buf.extend_from_slice(&typ.to_ne_bytes());
    buf.extend_from_slice(payload);
    buf
}

/// The control buffer `recvmsg` fills, one message after another, as
/// Linux's `put_cmsg` and `scm_detach_fds` fill the caller's: `room` is
/// `msg_controllen` (0 for a NULL buffer), `used` what the messages took
/// (the `msg_controllen` the call reports) and `buf` the bytes to write
/// from the start of the buffer.
struct RecvControl {
    cmsg: CmsgLayout,
    room: usize,
    used: usize,
    buf: Vec<u8>,
    /// Something did not fit whole: `MSG_CTRUNC`.
    ctrunc: bool,
}

impl RecvControl {
    fn new(cmsg: CmsgLayout, room: usize) -> Self {
        RecvControl {
            cmsg,
            room,
            used: 0,
            buf: Vec::new(),
            ctrunc: false,
        }
    }

    /// `put_cmsg`: no room for a header is nothing written, and
    /// `MSG_CTRUNC`; room for less than the whole message is the message
    /// cut there, its `cmsg_len` saying how much of it there is, and
    /// `MSG_CTRUNC`. The message takes `CMSG_SPACE` of the room, or what
    /// is left of it. The padding before it is written as zeros.
    fn put(&mut self, level: i32, typ: i32, payload: &[u8]) {
        let left = self.room - self.used;
        let full = self.cmsg.hdr_len + payload.len();
        if left < self.cmsg.hdr_len {
            self.ctrunc = true;
            return;
        }
        let cmlen = if left < full {
            self.ctrunc = true;
            left
        } else {
            full
        };
        let mut one = Vec::with_capacity(cmlen);
        self.cmsg.push_len(&mut one, cmlen);
        one.extend_from_slice(&level.to_ne_bytes());
        one.extend_from_slice(&typ.to_ne_bytes());
        one.extend_from_slice(&payload[..cmlen - self.cmsg.hdr_len]);
        self.buf.resize(self.used, 0);
        self.buf.extend(one);
        self.used += self.cmsg.align_up(full).min(left);
    }

    /// How many descriptors `scm_detach_fds` installs with what is left:
    /// none unless there is room past a header.
    fn fd_room(&self) -> usize {
        let left = self.room - self.used;
        if left > self.cmsg.hdr_len {
            (left - self.cmsg.hdr_len) / 4
        } else {
            0
        }
    }
}

/// The control buffer `recvmsg` hands back with room for everything: the
/// sender's credentials when given, then the descriptors.
#[cfg(test)]
fn build_recv_cmsgs(cmsg: CmsgLayout, fds: &[i32], creds: Option<&[u8; 12]>) -> Vec<u8> {
    let mut ctl = RecvControl::new(cmsg, usize::MAX / 2);
    if let Some(creds) = creds {
        ctl.put(SOL_SOCKET_LEVEL, SCM_CREDENTIALS, creds);
    }
    if !fds.is_empty() {
        let bytes: Vec<u8> = fds.iter().flat_map(|fd| fd.to_ne_bytes()).collect();
        ctl.put(SOL_SOCKET_LEVEL, SCM_RIGHTS, &bytes);
    }
    ctl.buf
}

/// `NETLINK_AUDIT` (`include/uapi/linux/netlink.h`).
const NETLINK_AUDIT: usize = 9;
/// `NETLINK_GENERIC`.
const NETLINK_GENERIC: usize = 16;

impl Syscall<'_> {
    /// creates an endpoint for communication and returns a file descriptor that refers to that endpoint.
    pub fn sys_socket(&mut self, domain: usize, _type: usize, protocol: usize) -> SysResult {
        info!(
            "sys_socket: domain:{}, type:{}, protocol:{}",
            domain, _type, protocol
        );
        let domain = match Domain::try_from(domain) {
            Ok(domain) => domain,
            Err(_) => {
                warn!("sys_socket: invalid domain: {}", domain);
                return Err(LxError::EAFNOSUPPORT);
            }
        };
        let socket_type_val = _type & SOCKET_TYPE_MASK;
        let socket_type = match SocketType::try_from(socket_type_val) {
            Ok(t) => t,
            Err(_) => {
                warn!(
                    "sys_socket: invalid socket type: {:#x} (masked: {:#x})",
                    _type, socket_type_val
                );
                return Err(LxError::EINVAL);
            }
        };
        // Same trap as the old `pipe2` / `eventfd2` path: the high bits of
        // `type` are only SOCK_CLOEXEC | SOCK_NONBLOCK. Truncating let a
        // stray bit succeed, and worse, a bit that coincides with some other
        // `OpenFlags` name (APPEND, …) was applied to the new socket.
        let flags = anon_fd_flags(_type & !SOCKET_TYPE_MASK, ANON_CLOEXEC | ANON_NONBLOCK)?;
        let protocol_num = protocol;
        let protocol = Protocol::try_from(protocol_num).ok();

        info!(
            "sys_socket: domain:{:?}, type:{:?}, protocol:{:?}",
            domain, socket_type, protocol
        );
        // `inet_create` and `packet_create`: a socket that writes its own
        // packets, or hears everybody's, is for `CAP_NET_RAW`. The socket
        // that only pings (`SOCK_DGRAM` of ICMP) is not one of them.
        let raw = matches!(domain, Domain::AF_PACKET)
            || (matches!(domain, Domain::AF_INET | Domain::AF_INET6)
                && matches!(socket_type, SocketType::SOCK_RAW));
        if raw
            && !self
                .linux_process()
                .capable(linux_object::process::CAP_NET_RAW)
        {
            return Err(LxError::EPERM);
        }

        let socket: Arc<dyn FileLike> = match (domain, socket_type, protocol) {
            // `IPPROTO_MPTCP`: one TCP subflow, which is what a multipath
            // socket is to a peer that offers no more.
            (Domain::AF_INET | Domain::AF_INET6, SocketType::SOCK_STREAM, None)
                if protocol_num == 262 =>
            {
                use linux_object::net::user_stack;
                let link = linux_object::net::netns::current().link();
                let v6 = matches!(domain, Domain::AF_INET6);
                Arc::new(user_stack::ServedTcpSocket::new_mptcp(link, v6)?)
            }
            // Stream and datagram sockets are the stack's that runs as a
            // process, whether one runs yet or not: the kernel has none
            // of its own. The `AF_INET6` ones too, which carry IPv4 there.
            (
                Domain::AF_INET | Domain::AF_INET6,
                SocketType::SOCK_STREAM,
                Some(Protocol::IPPROTO_IP | Protocol::IPPROTO_TCP),
            ) => {
                use linux_object::net::user_stack;
                let link = linux_object::net::netns::current().link();
                let v6 = matches!(domain, Domain::AF_INET6);
                Arc::new(user_stack::ServedTcpSocket::new(link, v6)?)
            }
            // The same for its datagram sockets.
            (
                Domain::AF_INET | Domain::AF_INET6,
                SocketType::SOCK_DGRAM,
                Some(Protocol::IPPROTO_IP | Protocol::IPPROTO_UDP),
            ) => {
                use linux_object::net::user_stack;
                let link = linux_object::net::netns::current().link();
                let v6 = matches!(domain, Domain::AF_INET6);
                Arc::new(user_stack::ServedUdpSocket::new(link, v6)?)
            }
            // And for the sockets `ping` opens, the raw one and the one
            // that only pings: its echoes leave by the stack's card.
            (
                Domain::AF_INET,
                SocketType::SOCK_DGRAM | SocketType::SOCK_RAW,
                Some(Protocol::IPPROTO_ICMP),
            ) => {
                use linux_object::net::user_stack;
                let link = linux_object::net::netns::current().link();
                let raw = matches!(socket_type, SocketType::SOCK_RAW);
                Arc::new(user_stack::ServedIcmpSocket::new(link, raw)?)
            }
            // And the same two of ICMPv6, what `ping -6` opens.
            (
                Domain::AF_INET6,
                SocketType::SOCK_DGRAM | SocketType::SOCK_RAW,
                Some(Protocol::IPPROTO_ICMPV6),
            ) => {
                use linux_object::net::user_stack;
                let link = linux_object::net::netns::current().link();
                let raw = matches!(socket_type, SocketType::SOCK_RAW);
                Arc::new(user_stack::ServedIcmpSocket::new6(link, raw)?)
            }
            // And for its raw sockets of any other protocol of IPv4:
            // whole packets, which leave by the stack's card and are
            // heard off it.
            (Domain::AF_INET, SocketType::SOCK_RAW, _) => {
                use linux_object::net::user_stack;
                // `inet_create`: a raw socket is of a protocol.
                let protocol = match (protocol_num & 0xff) as u8 {
                    0 => return Err(LxError::EPROTONOSUPPORT),
                    protocol => protocol,
                };
                Arc::new(user_stack::ServedRawSocket::new(
                    linux_object::net::netns::current().link(),
                    protocol,
                )?)
            }
            // And the same of IPv6, where the protocol is not ICMPv6: what
            // the packets of its protocol carry, behind a header the
            // stack writes.
            (Domain::AF_INET6, SocketType::SOCK_RAW, _) => {
                use linux_object::net::user_stack;
                // `inet6_create`: a raw socket is of a protocol.
                let protocol = match (protocol_num & 0xff) as u8 {
                    0 => return Err(LxError::EPROTONOSUPPORT),
                    protocol => protocol,
                };
                Arc::new(user_stack::ServedRawSocket::new6(
                    linux_object::net::netns::current().link(),
                    protocol,
                )?)
            }
            // Device events (udev, libudev monitors): NETLINK_KOBJECT_UEVENT.
            (Domain::AF_NETLINK, SocketType::SOCK_RAW | SocketType::SOCK_DGRAM, _)
                if protocol_num == linux_object::net::uevent::NETLINK_KOBJECT_UEVENT =>
            {
                Arc::new(linux_object::net::uevent::UeventSocket::new(socket_type))
            }
            // `NETLINK_AUDIT`: the audit socket (libaudit, libpam's `su`, an
            // audit daemon), answered by `linux_object::net::audit`.
            (Domain::AF_NETLINK, SocketType::SOCK_RAW | SocketType::SOCK_DGRAM, _)
                if protocol_num == NETLINK_AUDIT =>
            {
                Arc::new(linux_object::net::audit::AuditSocket::new(socket_type))
            }
            // Generic netlink: the controller and `TASKSTATS`.
            (Domain::AF_NETLINK, SocketType::SOCK_RAW | SocketType::SOCK_DGRAM, _)
                if protocol_num == NETLINK_GENERIC =>
            {
                Arc::new(NetlinkSocketState::new_generic(socket_type))
            }
            // AF_NETLINK sockets for interface/address discovery (iproute-style)
            (Domain::AF_NETLINK, SocketType::SOCK_RAW, _)
            | (Domain::AF_NETLINK, SocketType::SOCK_DGRAM, _) => {
                // What it may change is decided by who opens it, as
                // `netlink_ns_capable` asks of the socket's opener.
                let admin = self
                    .linux_process()
                    .capable(linux_object::process::CAP_NET_ADMIN);
                Arc::new(NetlinkSocketState::new_of(socket_type, admin))
            }
            // AF_PACKET sockets (used by udhcpc for raw ethernet operations)
            (Domain::AF_PACKET, SocketType::SOCK_RAW, _)
            | (Domain::AF_PACKET, SocketType::SOCK_DGRAM, _) => {
                PacketSocketState::new(socket_type, u16::from_be(protocol_num as u16))?
            }
            // AF_UNIX sockets
            (Domain::AF_UNIX, _, _) => {
                // Same gate as `socketpair`: only STREAM/DGRAM/SEQPACKET.
                // This arm used to take every `SocketType` and implement them
                // all as a byte stream, so `socket(AF_UNIX, SOCK_RDM, 0)`
                // succeeded where Linux says `ESOCKTNOSUPPORT`.
                let socket_type = unix_socket_type(socket_type)?;
                unix_protocol(protocol_num)?;
                let s = UnixSocketState::new();
                // Record our PID so a peer (e.g. seatd) can read it via
                // SO_PEERCRED when it accepts our connection.
                s.set_owner_pid(self.zircon_process().id() as i32);
                // Record the request: `sendmsg` must not truncate an oversized
                // message on a socket the user created as a datagram or
                // seqpacket.
                s.set_socket_type(socket_type);
                s
            }
            // `inet_create` / `inet6_create`: a type with no protocol
            // registered for it at all (SEQPACKET without SCTP, RDM, DCCP,
            // PACKET) is `ESOCKTNOSUPPORT`; a known type with the wrong
            // protocol stays `EPROTONOSUPPORT`, below.
            (
                Domain::AF_INET | Domain::AF_INET6,
                SocketType::SOCK_SEQPACKET
                | SocketType::SOCK_RDM
                | SocketType::SOCK_DCCP
                | SocketType::SOCK_PACKET,
                _,
            ) => return Err(LxError::ESOCKTNOSUPPORT),
            (_, _, _) => {
                // A domain/type/protocol combo this kernel does not wire up
                // is `EPROTONOSUPPORT`, not `ENOSYS`. `ENOSYS` told callers
                // the *syscall* was missing (glibc then disables whole
                // families); Linux and busybox probe with this and expect
                // a protocol errno so they can fall back cleanly.
                info!(
                    "sys_socket: unsupported socket type: domain={:?}, type={:?}, protocol={:?}",
                    domain, socket_type, protocol_num
                );
                return Err(LxError::EPROTONOSUPPORT);
            }
        };

        socket.set_flags(flags)?;
        let fd = self.linux_process().add_socket(socket)?; // dyn FileLike
        Ok(fd.into())
    }

    ///  connects the socket referred to by the file descriptor sockfd to the address specified by addr.
    pub async fn sys_connect(
        &mut self,
        sockfd: usize,
        addr: UserInPtr<SockAddr>,
        addrlen: usize,
    ) -> SysResult {
        info!(
            "sys_connect: sockfd:{}, addr:{:?}, addrlen:{}",
            sockfd, addr, addrlen
        );
        // An interface a program just brought up is the stack's first.
        linux_object::net::tun::settle().await;
        // `__sys_connect` in its order: the fd, the address copied in, then
        // whether the fd is a socket at all, then the family's own checks.
        let proc = self.linux_process();
        let file_like = proc.get_file_like(sockfd.into())?;
        let sa = read_sockaddr(addr.as_addr(), addrlen)?;
        let socket = file_like.as_socket()?;
        // `security_socket_connect`, before the family looks at anything.
        if let Some((proto, fam)) = landlock_proto(socket) {
            linux_object::landlock::net::connect(
                proto,
                &landlock_sock(socket, fam),
                sockaddr_bytes(&sa),
                addrlen,
            )?;
        }
        #[allow(unsafe_code)]
        let family = unsafe { sa.family };
        // `AF_UNSPEC` takes a datagram socket's destination away
        // (`unix_dgram_connect`, `udp_disconnect`). It used to be `EINVAL`
        // for every socket.
        if addrlen >= size_of::<u16>() && family == AF_UNSPEC {
            return socket.disconnect();
        }
        let endpoint = match sockaddr_to_endpoint(sa, addrlen) {
            // An address of a family an IP socket does not speak is
            // `EAFNOSUPPORT` (`inet_dgram_connect`, `tcp_v4_connect`); a unix
            // socket checks the family as part of the address (`EINVAL`).
            Err(LxError::EINVAL)
                if addrlen >= size_of::<u16>()
                    && matches!(socket.so_domain(), Some(2) | Some(10))
                    && !known_family(family) =>
            {
                return Err(LxError::EAFNOSUPPORT);
            }
            r => r?,
        };
        self.hunter_net_gate(NetDirection::Out, &endpoint).await?;

        if let Endpoint::Unix(path) = &endpoint {
            // `unix_validate_addr`: the family alone names nobody to
            // connect to (it is only `bind(2)` that makes up a name).
            if path.is_empty() {
                return Err(LxError::EINVAL);
            }
            if let Ok(client) = file_like.clone().downcast_arc::<UnixSocketState>() {
                // The name as the registry keys it, once the caller may
                // reach the socket's node (`unix_find_bsd`).
                let key = self.unix_reach(path)?;
                let path = &key;
                // A datagram socket's connect only names a default
                // destination (`unix_dgram_connect`): no listener, no accept.
                if client.sock_type() == SocketType::SOCK_DGRAM {
                    client.connect_dgram(path)?;
                    return Ok(0);
                }
                // Type, state, errno split, backlog and the wiring itself:
                // one place, under the listener's lock.
                UnixSocketState::connect_stream(&client, path).await?;
                return Ok(0);
            }
        }

        file_like.clone().as_socket()?.connect(endpoint).await?;
        Ok(0)
    }

    /// set options for the socket referred to by the file descriptor sockfd.
    pub fn sys_setsockopt(
        &mut self,
        sockfd: usize,
        level: usize,
        optname: usize,
        optval: UserInPtr<u8>,
        optlen: usize,
    ) -> SysResult {
        info!(
            "sys_setsockopt: sockfd:{}, level:{}, optname:{}, optval:{:?} , optlen:{}",
            sockfd, level, optname, optval, optlen
        );
        // `optlen` is an `int` in the prototype, and `__sys_setsockopt`
        // refuses a negative one before it looks at anything else:
        //     if (optlen < 0) return -EINVAL;
        // Truncated to an `int` FIRST, which is what makes one rule serve
        // both ABIs: see `intarg::sockopt_len`. The check belongs here, at
        // the entry, and not inside the conversion below: it is a property
        // of the call's prototype, so every option gets it and no option can
        // be added without it.
        let optlen = crate::intarg::sockopt_len(optlen)?;
        let file_like = self.linux_process().get_file_like(sockfd.into())?;
        let socket = file_like.as_socket()?;
        // At the caller's width, not at this kernel's: `SO_RCVTIMEO`'s
        // `struct timeval` is eight bytes to a 32-bit program and sixteen
        // here. See [`crate::narrow::sockopt`].
        let data = self.sockopt_in(level, optname, optval, optlen)?;
        let data = data.as_ref();
        // `SO_PASSCRED` is answered here rather than inside a socket family,
        // because it is a generic `sock` flag in Linux too (`sock_setsockopt`)
        // and the matching `getsockopt` below has to read back exactly what
        // this stored. See `Socket::set_passcred` for why every family takes
        // it and only AF_UNIX acts on it.
        // `SO_SNDBUFFORCE` / `SO_RCVBUFFORCE` go past `net.core.*mem_max`,
        // which `sockopt_capable(CAP_NET_ADMIN)` keeps to a holder of the
        // capability in the initial user namespace: one gained by making a
        // namespace of one's own does not count.
        if level == SOL_SOCKET && matches!(optname, 32 | 33) {
            let proc = self.linux_process();
            if !(proc.capable(linux_object::process::CAP_NET_ADMIN)
                && proc.credentials().user_ns.is_initial())
            {
                return Err(LxError::EPERM);
            }
        }
        if level == SOL_SOCKET && optname == SO_PASSCRED {
            // `sock_setsockopt` reads the value as an `int` and refuses a
            // shorter one -- unlike the IP level, which falls back to a byte.
            if data.len() < 4 {
                return Err(LxError::EINVAL);
            }
            let on = u32::from_ne_bytes([data[0], data[1], data[2], data[3]]) != 0;
            return socket.set_passcred(on);
        }
        socket.setsockopt(level, optname, data)
    }

    /// Before a `getsockopt` that says how a TCP connection is doing
    /// (`TCP_INFO`, `TCP_MAXSEG`): have the socket ask where the
    /// connection is, so the answer is of now.
    pub async fn tcp_refresh(&self, sockfd: usize, level: usize, optname: usize) {
        const TCP_MAXSEG: usize = 2;
        const TCP_INFO: usize = 11;
        if level != 6 || !matches!(optname, TCP_MAXSEG | TCP_INFO) {
            return;
        }
        let Ok(file_like) = self.linux_process().get_file_like(sockfd.into()) else {
            return;
        };
        if let Ok(sock) = file_like.as_socket() {
            sock.tcp_refresh().await;
        }
    }

    /// get options for the socket referred to by the file descriptor sockfd.
    pub fn sys_getsockopt(
        &mut self,
        sockfd: usize,
        level: usize,
        optname: usize,
        optval: UserOutPtr<u32>,
        optlen: UserInOutPtr<u32>,
    ) -> SysResult {
        info!(
            "sys_getsockopt: sockfd:{}, level:{}, optname:{}, optval:{:?} , optlen:{:?}",
            sockfd, level, optname, optval, optlen
        );
        // Before `level` is shadowed by the enum, and before any early
        // return: what this option owes the caller's width, asked of the
        // process once. See [`crate::narrow::sockopt`].
        let out = self.sockopt_out(level, optname);
        // `__sys_getsockopt` in its order: the fd (`EBADF`, `ENOTSOCK`)
        // before the level or the name is looked at, then `optlen` (`EFAULT`,
        // negative `EINVAL`). An unknown level used to be `ENOPROTOOPT` on a
        // closed fd too.
        self.linux_process()
            .get_file_like(sockfd.into())?
            .as_socket()?;
        if (optlen.read()? as i32) < 0 {
            return Err(LxError::EINVAL);
        }
        let level = match Level::try_from(level) {
            Ok(level) => level,
            Err(_) => {
                // A level only sockets of some family have (IPv6's,
                // ICMPv6's, a raw socket's): the socket says what its option is, when it
                // has it.
                if matches!(level, SOL_IPV6 | SOL_ICMPV6 | SOL_RAW) {
                    let file_like = self.linux_process().get_file_like(sockfd.into())?;
                    let said = file_like.as_socket()?.getsockopt_own(level, optname);
                    if let Some(value) = said {
                        return write_sockopt_out(out, optval, optlen, &value);
                    }
                }
                // Unknown levels (SOL_PACKET, …) are refused the way the
                // socket's family refuses a level it does not handle
                // ([`level_not_handled`]). Returning a zeroed int used to
                // tell probes they got a real option value of 0.
                warn!("getsockopt: unsupported level: {}", level);
                let file_like = self.linux_process().get_file_like(sockfd.into())?;
                return Err(level_not_handled(file_like.as_socket()?, level));
            }
        };
        // A NULL `optval` is not refused up front: Linux copies out
        // `min(len, size)` bytes, so with `*optlen == 0` it succeeds and
        // otherwise the copy is `EFAULT` (`write_sockopt_out`). It used to be
        // `EINVAL` before anything else.
        match level {
            Level::SOL_SOCKET => {
                // SO_PEERCRED (17): `struct ucred { pid_t pid; uid_t uid;
                // gid_t gid; }` — the credentials of the process on the other end
                // of a connected (unix) socket. seatd reads this to authorize a
                // Wayland client (labwc); without it the call returned ENOPROTOOPT
                // ("invalid optname: 17") and seatd refused the client. The uid
                // and gid are the peer's own, not a constant: dbus-daemon,
                // polkit and logind decide who a client IS from this answer.
                if optname == SO_PEERCRED {
                    let file_like = self.linux_process().get_file_like(sockfd.into())?;
                    let peer = file_like.as_socket().ok().and_then(peer_cred_of);
                    return write_sockopt_out(out, optval, optlen, &peercred_bytes(peer));
                }
                // SO_TYPE (3): SOCK_STREAM / SOCK_DGRAM / ... Python's `ssl`
                // asks it of every socket it wraps (`SSLSocket._create` raises
                // unless the answer is SOCK_STREAM), so without it every HTTPS
                // request from Python -- `requests`, ytmusicapi -- failed with
                // OSError(92, 'Protocol not available').
                // SO_PASSCRED (16): the flag `setsockopt` stored. crashpad
                // READS it before setting it -- the handler may not be allowed
                // to set it and does not need to if the client already did
                // (`InstallClientSocket`) -- and a `getsockopt` that answers
                // ENOPROTOOPT there is a hard `return false`, so every
                // chromium process logged
                //     ERROR:exception_handler_server.cc:361 getsockopt:
                //     Protocol not available (92)
                // and started with no crash handler at all.
                if optname == SO_PASSCRED {
                    let file_like = self.linux_process().get_file_like(sockfd.into())?;
                    let on = u32::from(file_like.as_socket()?.passcred());
                    return write_sockopt_out(out, optval, optlen, &on.to_ne_bytes());
                }
                // SO_MEMINFO (55): `u32 [SK_MEMINFO_VARS]`, nine counters of
                // the socket's memory. Ours are not counted that way; the
                // answer is the shape, of zeros, and the buffer sizes.
                if optname == 55 {
                    let file_like = self.linux_process().get_file_like(sockfd.into())?;
                    let sock = file_like.as_socket()?;
                    let mut v = [0u32; 9];
                    if let Some((snd, rcv)) = sock.get_buffer_capacity() {
                        v[1] = rcv as u32; // SK_MEMINFO_RCVBUF
                        v[3] = snd as u32; // SK_MEMINFO_SNDBUF
                    }
                    let bytes: alloc::vec::Vec<u8> =
                        v.iter().flat_map(|w| w.to_ne_bytes()).collect();
                    return write_sockopt_out(out, optval, optlen, &bytes);
                }
                if optname == SO_TYPE {
                    let file_like = self.linux_process().get_file_like(sockfd.into())?;
                    let ty = file_like
                        .as_socket()?
                        .socket_type()
                        .ok_or(LxError::ENOPROTOOPT)?;
                    return write_sockopt_out(out, optval, optlen, &(ty as u32).to_ne_bytes());
                }
                let optname = match SolOptname::try_from(optname) {
                    Ok(optname) => optname,
                    Err(_) => {
                        // ENOPROTOOPT is the right answer, and for some of
                        // these it is the answer mainline Linux gives too --
                        // so do not shout about it. dbus, polkit and logind
                        // ask every AF_UNIX peer for its security context
                        // (SO_PEERSEC) and supplementary groups
                        // (SO_PEERGROUPS) on connect; a kernel with no LSM
                        // returns ENOPROTOOPT for the first and one older
                        // than 4.13 for the second, and every caller falls
                        // back cleanly. Logging those at `error!` filled the
                        // console with a repeating "invalid optname: 31 /
                        // invalid optname: 59" that reads like a fault and is
                        // not one.
                        if is_peer_identity_optname(optname) {
                            debug!(
                                "getsockopt: SOL_SOCKET optname {} (peer identity) not supported",
                                optname
                            );
                        } else {
                            warn!("getsockopt: unsupported SOL_SOCKET optname: {}", optname);
                        }
                        return Err(LxError::ENOPROTOOPT);
                    }
                };

                let file_like = self.linux_process().get_file_like(sockfd.into())?;
                // Only the buffer-size options need the capacities, and only
                // TCP and UDP report any: the trait default is `None`, so
                // asking unconditionally and unwrapping panicked the KERNEL on
                // a plain `getsockopt(SO_SNDBUF)` against a Unix socket --
                // which is what Firefox does to its own IPC channels.
                // Linux answers with net.core.{w,r}mem_default for a socket
                // with no queue of its own, so answer that.
                let buffer_capacity = || {
                    file_like
                        .clone()
                        .as_socket()
                        .ok()
                        .and_then(|s| s.get_buffer_capacity())
                        .unwrap_or((MEM_DEFAULT, MEM_DEFAULT))
                };

                match optname {
                    // `sock_getsockopt`'s answers for options this kernel
                    // keeps nowhere: the flags read 0, the low-water marks
                    // 1, and no socket is bound to a device (an empty name,
                    // `optlen` 0). They were `ENOPROTOOPT`, which Linux
                    // never answers for any of them.
                    SolOptname::DEBUG | SolOptname::DONTROUTE | SolOptname::OOBINLINE => {
                        write_sockopt_out(out, optval, optlen, &0u32.to_ne_bytes())
                    }
                    SolOptname::SNDLOWAT => {
                        write_sockopt_out(out, optval, optlen, &1u32.to_ne_bytes())
                    }
                    SolOptname::RCVLOWAT => {
                        let mark = file_like.clone().as_socket()?.so_rcvlowat();
                        write_sockopt_out(out, optval, optlen, &mark.to_ne_bytes())
                    }
                    SolOptname::NOCHECK => {
                        let on = file_like.clone().as_socket()?.so_no_check();
                        write_sockopt_out(out, optval, optlen, &u32::from(on).to_ne_bytes())
                    }
                    SolOptname::BINDTODEVICE => write_sockopt_out(out, optval, optlen, &[]),
                    SolOptname::TYPE => {
                        // `SO_TYPE` is mandatory on every socket; without it
                        // glibc and many libraries treat the fd as broken.
                        let ty = file_like
                            .clone()
                            .as_socket()?
                            .socket_type()
                            .ok_or(LxError::ENOPROTOOPT)? as u32;
                        write_sockopt_out(out, optval, optlen, &ty.to_ne_bytes())
                    }
                    SolOptname::SNDBUF => {
                        let (_, send_buf_ca) = buffer_capacity();
                        write_sockopt_out(out, optval, optlen, &(send_buf_ca as u32).to_ne_bytes())
                    }
                    SolOptname::RCVBUF => {
                        let (recv_buf_ca, _) = buffer_capacity();
                        write_sockopt_out(out, optval, optlen, &(recv_buf_ca as u32).to_ne_bytes())
                    }
                    SolOptname::REUSEADDR => {
                        // Report the flag `setsockopt` stored — hardcoding 1
                        // made `getsockopt` lie after `setsockopt(..., 0)` and
                        // disagreed with Linux's default of 0.
                        let on = file_like.clone().as_socket()?.so_reuseaddr();
                        write_sockopt_out(out, optval, optlen, &(u32::from(on)).to_ne_bytes())
                    }
                    SolOptname::BROADCAST => {
                        let on = file_like.clone().as_socket()?.so_broadcast();
                        write_sockopt_out(out, optval, optlen, &(u32::from(on)).to_ne_bytes())
                    }
                    SolOptname::KEEPALIVE => {
                        let on = file_like.clone().as_socket()?.so_keepalive();
                        write_sockopt_out(out, optval, optlen, &(u32::from(on)).to_ne_bytes())
                    }
                    SolOptname::ERROR => {
                        let err = file_like.clone().as_socket()?.take_so_error();
                        write_sockopt_out(out, optval, optlen, &(err as u32).to_ne_bytes())
                    }
                    SolOptname::LINGER => {
                        let (on, sec) = file_like.clone().as_socket()?.so_linger();
                        let mut bytes = [0u8; 8];
                        bytes[0..4].copy_from_slice(&(i32::from(on)).to_ne_bytes());
                        bytes[4..8].copy_from_slice(&sec.to_ne_bytes());
                        write_sockopt_out(out, optval, optlen, &bytes)
                    }
                    SolOptname::REUSEPORT => {
                        let on = file_like.clone().as_socket()?.so_reuseport();
                        write_sockopt_out(out, optval, optlen, &(u32::from(on)).to_ne_bytes())
                    }
                    SolOptname::RCVTIMEO => {
                        let tv = linux_object::net::sockopt_timeval_out(
                            file_like.clone().as_socket()?.so_rcvtimeo(),
                        );
                        write_sockopt_out(out, optval, optlen, &tv)
                    }
                    SolOptname::SNDTIMEO => {
                        let tv = linux_object::net::sockopt_timeval_out(
                            file_like.clone().as_socket()?.so_sndtimeo(),
                        );
                        write_sockopt_out(out, optval, optlen, &tv)
                    }
                    SolOptname::ACCEPTCONN => {
                        // Whether `listen(2)` put this socket in the passive
                        // state. Without the enum arm, `getsockopt` was
                        // ENOPROTOOPT even for a listening TCP/UNIX socket.
                        let on = file_like.clone().as_socket()?.is_listening();
                        write_sockopt_out(out, optval, optlen, &(u32::from(on)).to_ne_bytes())
                    }
                    SolOptname::PROTOCOL => {
                        let proto = file_like
                            .clone()
                            .as_socket()?
                            .so_protocol()
                            .ok_or(LxError::ENOPROTOOPT)?;
                        write_sockopt_out(out, optval, optlen, &proto.to_ne_bytes())
                    }
                    SolOptname::DOMAIN => {
                        let domain = file_like
                            .clone()
                            .as_socket()?
                            .so_domain()
                            .ok_or(LxError::ENOPROTOOPT)?;
                        write_sockopt_out(out, optval, optlen, &domain.to_ne_bytes())
                    }
                }
            }
            Level::IPPROTO_TCP => {
                let file_like = self.linux_process().get_file_like(sockfd.into())?;
                let sock = file_like.as_socket()?;
                // `do_tcp_getsockopt` — not STREAM alone (AF_UNIX is STREAM).
                // A socket that is not TCP never gets as far as the name:
                // its family refuses the level first ([`level_not_handled`]).
                if !sock.is_tcp() {
                    return Err(level_not_handled(sock, Level::IPPROTO_TCP as usize));
                }
                if let Some(said) = sock.tcp_getsockopt(optname) {
                    return write_sockopt_out(out, optval, optlen, &said?);
                }
                let optname = match TcpOptname::try_from(optname) {
                    Ok(optname) => optname,
                    Err(_) => {
                        warn!("getsockopt: unsupported IPPROTO_TCP optname: {}", optname);
                        return Err(LxError::ENOPROTOOPT);
                    }
                };
                match optname {
                    TcpOptname::NODELAY => {
                        let on = sock.tcp_nodelay();
                        write_sockopt_out(out, optval, optlen, &(u32::from(on)).to_ne_bytes())
                    }
                    TcpOptname::KEEPIDLE => {
                        let v = sock.tcp_keepidle().unwrap_or(7200);
                        write_sockopt_out(out, optval, optlen, &v.to_ne_bytes())
                    }
                    TcpOptname::KEEPINTVL => {
                        let v = sock.tcp_keepintvl().unwrap_or(75);
                        write_sockopt_out(out, optval, optlen, &v.to_ne_bytes())
                    }
                    TcpOptname::KEEPCNT => {
                        let v = sock.tcp_keepcnt().unwrap_or(9);
                        write_sockopt_out(out, optval, optlen, &v.to_ne_bytes())
                    }
                    TcpOptname::CONGESTION => {
                        // Linux returns a NUL-terminated CCA name. We have no
                        // pluggable congestion control; answer a fixed "reno"
                        // rather than Ok(0) with an untouched user buffer
                        // (and without requiring a socket → ENOTSOCK).
                        write_sockopt_out(out, optval, optlen, b"reno\0")
                    }
                }
            }
            Level::IPPROTO_IP => {
                let file_like = self.linux_process().get_file_like(sockfd.into())?;
                let sock = file_like.as_socket()?;
                // `do_ip_getsockopt` is inet-only (not UNIX/netlink/packet),
                // and the others refuse the level before the name is
                // looked at: AF_UNIX with `EOPNOTSUPP` (it has no
                // `getsockopt` of its own), netlink and AF_PACKET with
                // `ENOPROTOOPT` ([`level_not_handled`]).
                if !sock.is_inet() {
                    return Err(level_not_handled(sock, Level::IPPROTO_IP as usize));
                }
                let optname = match IpOptname::try_from(optname) {
                    Ok(optname) => optname,
                    Err(_) => {
                        warn!("getsockopt: unsupported IPPROTO_IP optname: {}", optname);
                        return Err(LxError::ENOPROTOOPT);
                    }
                };
                match optname {
                    IpOptname::TOS => {
                        write_sockopt_out(out, optval, optlen, &sock.ip_tos().to_ne_bytes())
                    }
                    IpOptname::TTL => {
                        write_sockopt_out(out, optval, optlen, &sock.ip_ttl().to_ne_bytes())
                    }
                    IpOptname::HDRINCL => {
                        // Every inet socket answers it: `do_ip_getsockopt`
                        // has `case IP_HDRINCL: val = inet_test_bit(HDRINCL,
                        // sk);` with no check of the type, so a TCP or UDP
                        // socket reads 0. Only the SET side is raw-only
                        // (`do_ip_setsockopt`: `if (sk->sk_type != SOCK_RAW)
                        // return -ENOPROTOOPT;`), and the trait default of
                        // `ip_hdrincl` is that 0.
                        let on = sock.ip_hdrincl();
                        write_sockopt_out(out, optval, optlen, &(u32::from(on)).to_ne_bytes())
                    }
                    IpOptname::MulticastIf => write_sockopt_out(
                        out,
                        optval,
                        optlen,
                        &sock.ip_multicast_if().to_ne_bytes(),
                    ),
                    IpOptname::MulticastTtl => write_sockopt_out(
                        out,
                        optval,
                        optlen,
                        &sock.ip_multicast_ttl().to_ne_bytes(),
                    ),
                    IpOptname::MulticastLoop => {
                        let on = u32::from(sock.ip_multicast_loop());
                        write_sockopt_out(out, optval, optlen, &on.to_ne_bytes())
                    }
                }
            }
        }
    }

    /// Queue `data` on the socket behind `file_like` the way
    /// `unix_stream_sendmsg` does for a caller that may block: every byte, or
    /// the count that went in before the error, and `SIGPIPE` with a bare
    /// `EPIPE` unless the call opted out.
    ///
    /// `fds` (`SCM_RIGHTS`) go with the first part of `data` that is queued,
    /// in the same call (`Socket::send_msg`); an attempt that queued nothing
    /// leaves them here for the next one.
    async fn send_all(
        &self,
        file_like: &Arc<dyn FileLike>,
        data: &[u8],
        endpoint: Option<Endpoint>,
        mode: SendMode,
        fds: &mut Vec<Arc<dyn FileLike>>,
        creds: Option<[u8; 12]>,
    ) -> SysResult {
        use crate::file::{after_write_error, sigpipe_due, AfterWriteError};
        let socket = file_like.as_socket()?;
        let mut sent = 0usize;
        loop {
            match socket.send_msg_as(&data[sent..], endpoint.clone(), fds, creds) {
                Ok(n) => {
                    sent += n;
                    if !mode.wait || n == 0 || sent >= data.len() {
                        return Ok(sent);
                    }
                }
                // The same three answers `write(2)` gives a pipe.
                Err(e) => match after_write_error(e, mode.wait, sent) {
                    // `sk_stream_wait_memory` ended by a signal or by
                    // `SO_SNDTIMEO`: what went in before is the answer
                    // (`tcp_sendmsg`'s `do_error`), or else the error.
                    //
                    // A socket that knows what room the rest of `data`
                    // needs (a unix message socket) waits for that much.
                    AfterWriteError::Wait => {
                        match Self::wait_room(file_like, socket, data.len() - sent).await {
                            // `data` is always a kernel copy now (`sendto`
                            // copies the caller's buffer first, as `sendmsg`
                            // always did), so nothing the caller unmaps
                            // during the wait can be read through it.
                            Ok(_) => {}
                            Err(_) if sent > 0 => return Ok(sent),
                            Err(e) => return Err(e),
                        }
                    }
                    AfterWriteError::Partial => return Ok(sent),
                    AfterWriteError::Fail => {
                        if sigpipe_due(e, mode.sigpipe) {
                            self.thread
                                .lock_linux()
                                .signals
                                .insert(linux_object::signal::Signal::SIGPIPE);
                        }
                        return Err(e);
                    }
                },
            }
        }
    }

    /// [`send_all`](Self::send_all), after what a send that opens a TCP
    /// connection does first ([`Socket::fastopen_send`]): a blocking one
    /// sends what its SYN did not carry as any send.
    #[allow(clippy::too_many_arguments)]
    async fn send_opening(
        &self,
        file_like: &Arc<dyn FileLike>,
        data: &[u8],
        endpoint: Option<Endpoint>,
        mode: SendMode,
        flags: usize,
        fds: &mut Vec<Arc<dyn FileLike>>,
        creds: Option<[u8; 12]>,
    ) -> SysResult {
        let socket = file_like.as_socket()?;
        let fastopen = flags & MSG_FASTOPEN != 0;
        if let Some(first) = socket
            .fastopen_send(data, endpoint.clone(), fastopen, !mode.wait)
            .await
        {
            let n = first?;
            if !mode.wait || n >= data.len() {
                return Ok(n);
            }
            return match self
                .send_all(file_like, &data[n..], endpoint, mode, fds, creds)
                .await
            {
                Ok(m) => Ok(n + m),
                Err(_) if n > 0 => Ok(n),
                Err(e) => Err(e),
            };
        }
        self.send_all(file_like, data, endpoint, mode, fds, creds)
            .await
    }

    /// Wait until `need` more bytes may go into `socket` without blocking:
    /// its own wait if it has one, `POLLOUT` otherwise.
    async fn wait_room(
        file_like: &Arc<dyn FileLike>,
        socket: &dyn Socket,
        need: usize,
    ) -> LxResult<()> {
        match socket.wait_send_room(need).await {
            Some(waited) => waited,
            None => file_like.async_poll(PollEvents::OUT).await.map(|_| ()),
        }
    }

    /// The send mode for `file_like` under `flags`.
    fn send_mode_for(&self, file_like: &Arc<dyn FileLike>, flags: usize) -> SendMode {
        let mut mode = send_mode(
            flags,
            file_like.flags().contains(OpenFlags::NON_BLOCK),
            queue_is_bounded(file_like),
        );
        mode.sigpipe &= file_like.as_socket().is_ok_and(signals_epipe);
        mode
    }

    /// `MSG_OOB` on a unix socket is `EOPNOTSUPP`, sent or received: what
    /// Linux answers on every unix datagram and seqpacket socket, and on a
    /// stream one in a kernel without `CONFIG_AF_UNIX_OOB`. It was taken for
    /// no flag at all: the out-of-band byte went into the stream as a plain
    /// one, a plain `recv` read it, and a `recv(MSG_OOB)` waited for ordinary
    /// data, for ever on a quiet socket (LTP `cve-2025-38236`). Before the
    /// buffers are looked at, as `unix_*_sendmsg`/`recvmsg` check first.
    fn refuse_unix_oob(file_like: &Arc<dyn FileLike>, flags: usize) -> LxResult<()> {
        const AF_UNIX: u32 = 1;
        if flags & MSG_OOB != 0 && file_like.as_socket()?.so_domain() == Some(AF_UNIX) {
            return Err(LxError::EOPNOTSUPP);
        }
        Ok(())
    }

    /// transmit a message to another socket
    pub async fn sys_sendto(
        &mut self,
        sockfd: usize,
        buf: UserInPtr<u8>,
        len: usize,
        flags: usize,
        dest_addr: UserInPtr<SockAddr>,
        addrlen: usize,
    ) -> SysResult {
        info!(
            "sys_sendto: sockfd:{:?}, buffer:{:?}, length:{:?}, flags:{:?} , optlen:{:?}, addrlen:{:?}",
            sockfd, buf, len, flags, dest_addr, addrlen
        );
        // `__sys_sendto`: the fd before the address.
        let file_like = self.linux_process().get_file_like(sockfd.into())?;
        // `tcp_sendmsg_fastopen`: no Fast Open to nowhere in particular.
        if flags & MSG_FASTOPEN != 0 && !dest_addr.is_null() && addrlen >= size_of::<u16>() {
            let sa = read_sockaddr(dest_addr.as_addr(), addrlen)?;
            #[allow(unsafe_code)]
            let family = unsafe { sa.family };
            if family == AF_UNSPEC && file_like.as_socket()?.is_tcp() {
                return Err(LxError::EOPNOTSUPP);
            }
        }
        let endpoint = if dest_addr.is_null() {
            landlock_send(&file_like, None, flags)?;
            None
        } else {
            let sa = read_sockaddr(dest_addr.as_addr(), addrlen)?;
            landlock_send(&file_like, Some((&sa, addrlen)), flags)?;
            match send_name(&file_like, sa, addrlen, flags)? {
                Some(sa) => {
                    let endpoint = sockaddr_to_endpoint(sa, addrlen)?;
                    info!("sys_sendto: sockfd:{:?}, endpoint:{:?}", sockfd, endpoint);
                    self.hunter_net_gate(NetDirection::Out, &endpoint).await?;
                    Some(self.unix_reach_endpoint(endpoint)?)
                }
                None => None,
            }
        };
        // Return the socket's ACTUAL queued byte count, not the full requested
        // `len`. TCP `write()` can perform a short write (queues min(len, free TX
        // space)); reporting `len` regardless makes the caller believe bytes it
        // never sent were delivered, silently truncating the stream.
        Self::refuse_unix_oob(&file_like, flags)?;
        let mode = self.send_mode_for(&file_like, flags);
        // Copied into the kernel first, as `sendmsg` copies its iovecs: the
        // socket used to be handed a `'static` slice of the caller's memory,
        // which a sibling thread could unmap while `send_all` waited for
        // room (the recheck after the wait narrowed that, but could not close
        // it). Fallible: `len` is the caller's.
        let data = buf.read_array(len)?;
        let written = self
            .send_opening(
                &file_like,
                &data,
                endpoint,
                mode,
                flags,
                &mut Vec::new(),
                None,
            )
            .await?;
        Ok(written)
    }

    /// receive messages from a socket
    pub async fn sys_recvfrom(
        &mut self,
        sockfd: usize,
        mut buf: UserOutPtr<u8>,
        len: usize,
        flags: usize,
        src_addr: UserOutPtr<SockAddr>,
        addrlen: UserInOutPtr<u32>,
    ) -> SysResult {
        linux_object::process::check_signals()?;
        info!(
            "sys_recvfrom: sockfd:{}, buffer:{:?}, length:{}, flags:{} , src_addr:{:?}, addrlen:{:?}",
            sockfd, buf, len, flags, src_addr, addrlen
        );
        let file_like = self.linux_process().get_file_like(sockfd.into())?;
        Self::refuse_unix_oob(&file_like, flags)?;
        // The same cap as `recvmsg`: a datagram or seqpacket message up to
        // `SO_SNDBUF` comes out whole. At 64 KiB a `recv` of a bigger one
        // got its first 64 KiB and the rest came out as a second message.
        let cap_len = len.min(message_io_cap_for(&file_like, false));
        // Fallible: same ceiling as `sys_read`. `vec![0; n]` here took the
        // machine down under heap pressure from a multi-GB download.
        let mut data = crate::RecvBuf::new(cap_len)?;
        let socket = file_like.as_socket()?;
        // Through `recv_msg`, which honours `MSG_TRUNC` as well as
        // `MSG_PEEK`: `recv(fd, NULL, 0, MSG_PEEK | MSG_TRUNC)` is how a
        // program sizes the next datagram. Descriptors that came with the
        // bytes have nowhere to go without a control buffer and are closed
        // here, as `scm_destroy` does after a `recvfrom`.
        // `MSG_DONTWAIT` rides in the flags: setting `O_NONBLOCK` on the
        // shared open file for the call, as this did, changed it for every
        // other thread reading it meanwhile, and raced their `fcntl`.
        let want = RecvFlags {
            nameless: src_addr.is_null(),
            ..RecvFlags::from_msg_flags(flags)
        };
        let (result, endpoint, _fds) = socket.recv_msg(data.buf(), want).await;
        if let Ok(received) = result {
            if !src_addr.is_null() {
                SockName::of_sender(endpoint)?.write_to(src_addr, addrlen)?;
            }
            // `received` can be the size of a datagram that did not fit
            // (`MSG_TRUNC`): what was written is at most the buffer.
            buf.write_array(data.wrote(received))?;
            Ok(received)
        } else {
            result
        }
    }

    /// Parse `SCM_RIGHTS` ancillary data and resolve the carried fd numbers to
    /// the sender's open files, ready to be queued on the peer.
    ///
    /// The byte walk is [`parse_scm_rights_fds`]; this half only turns numbers
    /// into files. An fd the sender does not have is `EBADF` for the **whole**
    /// `sendmsg`, as `scm_fp_copy()` does. Skipping it silently, which is what
    /// this used to do, is the worse answer by far: the receiver gets a short
    /// fd array with no indication, so a protocol that pairs the Nth fd with
    /// the Nth request — every one of them: DRI3, `wl_shm`, `wl_buffer` —
    /// silently pairs each fd with somebody else's request from there on.
    /// `scm_check_creds`, then the pid lookup of `__scm_send`: a process
    /// may say it is itself, and one with `CAP_SYS_ADMIN` any process there
    /// is (`ESRCH` for one there is not); the uid must be one of its real,
    /// effective and saved ones unless it has `CAP_SETUID`, and the gid
    /// likewise with `CAP_SETGID`. Anything else is `EPERM` (gVisor
    /// `CredPassDifferentPIDUnprivileged`, `CredPassNonexistentPID`).
    fn check_scm_credentials(&self, creds: &[u8; 12]) -> LxResult<()> {
        use linux_object::process::{CAP_SETGID, CAP_SETUID, CAP_SYS_ADMIN};
        let word = |at: usize| {
            u32::from_ne_bytes([creds[at], creds[at + 1], creds[at + 2], creds[at + 3]])
        };
        let (pid, uid, gid) = (word(0) as i32, word(4), word(8));
        let proc = self.linux_process();
        let c = proc.credentials();
        let own = pid as i64 == self.zircon_process().id() as i64;
        let pid_ok = own || proc.capable(CAP_SYS_ADMIN);
        let uid_ok = [c.ruid, c.euid, c.suid].contains(&uid) || proc.capable(CAP_SETUID);
        let gid_ok = [c.rgid, c.egid, c.sgid].contains(&gid) || proc.capable(CAP_SETGID);
        if !(pid_ok && uid_ok && gid_ok) {
            return Err(LxError::EPERM);
        }
        if !own && (pid <= 0 || linux_object::process::find_process(pid as u64).is_none()) {
            return Err(LxError::ESRCH);
        }
        Ok(())
    }

    fn collect_scm_rights_fds(&self, ctrl: &[u8]) -> Result<Vec<Arc<dyn FileLike>>, LxError> {
        let raw_fds = parse_scm_rights_fds(self.cmsg_layout(), ctrl)?;
        let proc = self.linux_process();
        let mut fds = Vec::with_capacity(raw_fds.len());
        for raw in raw_fds {
            if raw < 0 {
                return Err(LxError::EBADF);
            }
            fds.push(proc.get_file_like(FileDesc::from(raw as usize))?);
        }
        Ok(fds)
    }

    /// transmit a message to another socket
    #[allow(unsafe_code)]
    pub async fn sys_sendmsg(
        &mut self,
        sockfd: usize,
        msg: UserInPtr<MsgHdr>,
        flags: usize,
    ) -> SysResult {
        info!(
            "sys_sendmsg: sockfd:{:?}, msg:{:?}, flags:{}",
            sockfd, msg, flags
        );
        // At the CALLER's width: a 32-bit caller's envelope is 28 bytes, not
        // 56, and reading it natively does not fail --- it pairs the halves
        // of two fields into one. See [`crate::narrow::msghdr`].
        // `__sys_sendmsg`: the fd before the header.
        self.linux_process()
            .get_file_like(sockfd.into())?
            .as_socket()?;
        let hdr = self.read_msghdr(msg.as_addr())?;
        self.sendmsg_hdr(sockfd, &hdr, flags).await
    }

    /// Core of `sendmsg` for an already-read header (shared with `sendmmsg`).
    async fn sendmsg_hdr(&mut self, sockfd: usize, hdr: &MsgHdr, flags: usize) -> SysResult {
        let iov_ptr: UserInPtr<IoVecIn> = hdr.msg_iov.as_addr().into();
        let iovlen = hdr.msg_iovlen;
        let iovs = self.read_iovecs(iov_ptr, iovlen)?;
        let total = iovs.total_len();

        // Resolve the fd before gathering, so the socket's type can decide what
        // an oversized message means (and so EBADF/ENOTSOCK wins over a size
        // complaint, as it does on Linux).
        let file_like = self.linux_process().get_file_like(sockfd.into())?;
        Self::refuse_unix_oob(&file_like, flags)?;
        let sock_type = file_like.as_socket()?.socket_type();

        // A message longer than the bounded kernel buffer is NOT an error on a
        // stream socket. `sendmsg` may return a short count exactly like
        // `write`, and rejecting the whole call with `EINVAL` is what the
        // `sys_writev` doc block above describes killing every GLX client: xcb
        // saw errno 22, marked the connection dead and exited with "XIO: fatal
        // IO error 22 (Invalid argument)" right after its window appeared.
        // Firefox dies the same way, one layer up — its IPC channel treats any
        // `sendmsg` error as fatal and tears the channel down, so the browser
        // window opens and then immediately goes away.
        //
        // So gather only the first `SYSCALL_IO_MAX` bytes and report that count;
        // the caller resumes from it (Mozilla IPC, libwayland and stdio all
        // track a partial-write offset).
        //
        // Only for a socket we KNOW is a stream, though. Anything
        // message-oriented gets `EMSGSIZE`: a message boundary means a short
        // write would corrupt the message rather than short-change the writer,
        // and `EMSGSIZE` is what Linux returns for a message too large to send
        // atomically. `None` counts as message-oriented on purpose — it means
        // the socket does not report a type (netlink is one), and guessing
        // "stream" there would silently split, say, a netlink dump. Erring
        // toward a clean error beats erring toward silent corruption.
        // Always through a fallible, capped buffer — `read_to_vec` was an
        // infallible allocation of the full gather size (up to SYSCALL_IO_MAX
        // for the stream short path, and that path used `vec![0; IO_MAX]` too).
        let io_cap = message_io_cap(&file_like);
        let data = {
            let want = if total > io_cap {
                if !matches!(sock_type, Some(SocketType::SOCK_STREAM)) {
                    return Err(LxError::EMSGSIZE);
                }
                io_cap
            } else {
                total
            };
            let mut buf = crate::try_zeroed_buf(want)?;
            let n = iovs.read_bytes_at(0, &mut buf)?;
            buf.truncate(n);
            buf
        };

        // SCM_RIGHTS: resolve any attached fds before queueing the bytes.
        let (mut passed_fds, creds) = if scm_control_action(
            self.cmsg_layout(),
            hdr.msg_control.is_null(),
            hdr.msg_controllen,
        )? {
            let ctrl = hdr.msg_control.read_array(hdr.msg_controllen)?;
            // `__scm_send` walks the messages in order and gives up on the
            // first bad one: the credentials are checked before any
            // descriptor is looked at only when they come first, which is
            // the order callers write them in.
            let creds = parse_scm_credentials(self.cmsg_layout(), &ctrl)?;
            if let Some(creds) = creds.as_ref() {
                self.check_scm_credentials(creds)?;
            }
            (self.collect_scm_rights_fds(&ctrl)?, creds)
        } else {
            (Vec::new(), None)
        };

        let endpoint = if !hdr.msg_name.is_null() {
            let namelen = hdr.msg_namelen as usize;
            let sa = read_sockaddr(hdr.msg_name.as_addr(), namelen)?;
            landlock_send(&file_like, Some((&sa, namelen)), flags)?;
            match send_name(&file_like, sa, namelen, flags)? {
                Some(sa) => {
                    let endpoint = sockaddr_to_endpoint(sa, namelen)?;
                    self.hunter_net_gate(NetDirection::Out, &endpoint).await?;
                    Some(self.unix_reach_endpoint(endpoint)?)
                }
                None => None,
            }
        } else {
            landlock_send(&file_like, None, flags)?;
            None
        };

        // Return the actual queued byte count (a TCP short write can queue less
        // than `data.len()`); reporting the full length silently drops the tail.
        //
        // The SCM_RIGHTS fds go in WITH the bytes, in one call under the
        // target's lock, tagged with the byte offset of the FIRST byte of this
        // message: Linux builds one skb holding both (`scm_send` before
        // `skb_queue_tail` in `unix_dgram_sendmsg` / `unix_stream_sendmsg`)
        // and delivers a passed fd with the recvmsg that returns the first
        // accompanying data byte (seatd/libseat read a header first and the
        // body second). They used to be queued by a call of their own on the
        // connected peer before the write, which sent them to the wrong socket
        // when a datagram named another address, failed with `ENOTCONN` on an
        // unconnected one (`sd_notify` FDSTORE), and let another sender's
        // message land where they were tagged.
        //
        // A message that does not go in keeps its descriptors (`send_msg`
        // takes them only with the first byte), and they are dropped with
        // `passed_fds` when this returns, as the skb they rode on is freed on
        // Linux: the caller's retry of the same `sendmsg` (the normal answer
        // to EAGAIN) delivers them once. On a socket that is not unix,
        // SCM_RIGHTS fails the whole `sendmsg` with `EINVAL`.
        let mode = self.send_mode_for(&file_like, flags);
        let mut sent = self
            .send_opening(
                &file_like,
                &data,
                endpoint.clone(),
                mode,
                flags,
                &mut passed_fds,
                creds,
            )
            .await?;
        // A stream message past one kernel copy goes on in further copies of
        // at most `io_cap`, as `unix_stream_sendmsg` and `tcp_sendmsg` loop
        // until the whole message is in (waiting for room on a blocking
        // socket) or the socket takes no more. It used to stop at the first
        // 64 KiB: a blocking `sendmsg` of 1 MiB returned 65536, which is no
        // error but is not what a blocking stream send promises (gVisor
        // `SocketTest.UnixSCMRightsOnlyPassedOnce`). The descriptors went
        // with the first byte; what comes later carries none. A later copy
        // that fails, or is cut short by a signal or a timeout, ends the call
        // with what went in before it, and without `SIGPIPE`, which Linux
        // sends only when nothing was sent.
        let mut taken = data.len();
        let mut chunk = data;
        while sent == taken && sent < total {
            let want = (total - sent).min(io_cap);
            chunk.resize(want, 0);
            match iovs.read_bytes_at(sent, &mut chunk) {
                Ok(n) if n > 0 => chunk.truncate(n),
                _ => break,
            }
            let later = SendMode {
                sigpipe: false,
                ..mode
            };
            match self
                .send_all(
                    &file_like,
                    &chunk,
                    endpoint.clone(),
                    later,
                    &mut Vec::new(),
                    creds,
                )
                .await
            {
                Ok(n) => {
                    sent += n;
                    taken += chunk.len();
                }
                Err(_) => break,
            }
        }
        Ok(sent)
    }

    /// receive messages from a socket
    pub async fn sys_recvmsg(
        &mut self,
        sockfd: usize,
        msg: UserInOutPtr<MsgHdr>,
        flags: usize,
    ) -> SysResult {
        info!(
            "sys_recvmsg: sockfd:{}, msg:{:?}, flags:{}",
            sockfd, msg, flags
        );
        let msg_addr = msg.as_addr();
        // `__sys_recvmsg`: the fd before the header.
        self.linux_process()
            .get_file_like(sockfd.into())?
            .as_socket()?;
        // At the CALLER's width, as `sendmsg` does.
        let mut hdr = self.read_msghdr(msg_addr)?;
        let cmsg = self.cmsg_layout();

        let iov_ptr = hdr.msg_iov;
        let iovlen = hdr.msg_iovlen;
        let mut iovs = self.read_iovecs(iov_ptr, iovlen)?;
        let file_like = self.linux_process().get_file_like(sockfd.into())?;
        Self::refuse_unix_oob(&file_like, flags)?;
        let total_len = iovs.total_len().min(message_io_cap_for(&file_like, false));
        let mut data = crate::RecvBuf::new(total_len)?;

        let socket = file_like.as_socket()?;
        // The descriptors come with the bytes, from the same lock hold of
        // the socket: taken afterwards, a second reader could get between
        // the two and take or drop them.
        // `MSG_DONTWAIT` rides in the flags, as in `sys_recvfrom`.
        let want = RecvFlags {
            nameless: hdr.msg_name.is_null(),
            ..RecvFlags::from_msg_flags(flags)
        };
        let (result, endpoint, fds) = socket.recv_msg(data.buf(), want).await;

        let addr = hdr.msg_name;
        if let Ok(len) = result {
            iovs.write_from_buf(data.wrote(len))?;
            if !addr.is_null() {
                let sockaddr_in = SockName::of_sender(endpoint)?;
                // The address bytes, and then the length at the offset the
                // CALLER's ABI puts `msg_namelen` at --- which for a 32-bit
                // caller is 4 and not 8, and which the old whole-structure
                // write-back could not have got right.
                let full = sockaddr_in.write_name_to(addr, hdr.msg_namelen as usize)?;
                self.write_msg_namelen(msg_addr, full)?;
            }
            // SCM_RIGHTS: install any fds the peer attached, and SCM_CREDENTIALS
            // when this end asked for credentials, and emit the cmsgs.
            let mut ctrunc = false;
            // The descriptors that came with what was just read are taken
            // whether or not this call has room for them, as Linux detaches
            // `UNIXCB(skb).fp` from the skb it consumes: what is not
            // installed below is dropped -- closed -- with `MSG_CTRUNC`
            // (`scm_recv` with no control buffer, `scm_detach_fds` with too
            // small a one). Left on the socket they came out with the next
            // read's, beside the wrong message, and stayed open meanwhile.
            let mut fds = fds.into_iter();
            // `scm_recv`'s order: the credentials first (`put_cmsg`), then
            // the descriptors in the room that is left (`scm_detach_fds`),
            // then what the socket itself says of what was read. No control
            // buffer is no room at all.
            let room = if hdr.msg_control.is_null() {
                0
            } else {
                hdr.msg_controllen
            };
            let mut ctl = RecvControl::new(cmsg, room);
            {
                let creds = if socket.passcred() {
                    // The record stamped when the message was WRITTEN, which
                    // is the only one that answers "who sent this": the writer
                    // need not be whoever created the socket. chromium's
                    // zygote is that case -- it writes through a `socketpair`
                    // end inherited across `fork`, and a `socketpair` records
                    // no creator, so the endpoint's owner is pid 0.
                    //
                    // Falling back to the peer's owner covers a read of bytes
                    // that predate this option being turned on.
                    socket.recv_creds().or_else(|| peer_cred_of(socket))
                } else {
                    None
                };
                if let Some(creds) = creds.as_ref() {
                    ctl.put(SOL_SOCKET_LEVEL, SCM_CREDENTIALS, creds);
                }
                let max_fds = ctl.fd_room();
                let mut installed: Vec<i32> = Vec::with_capacity(fds.len().min(max_fds));
                if fds.len() > 0 {
                    let proc = self.linux_process();
                    // Same case as `dup`/`pidfd_getfd`: a new descriptor onto
                    // an already-open description. `add_file` would copy
                    // `O_CLOEXEC` from the FileLike (the sender's bit);
                    // Linux keys it off `MSG_CMSG_CLOEXEC` alone.
                    let cloexec = scm_rights_cloexec(flags);
                    for fl in fds.by_ref().take(max_fds) {
                        match proc.add_file_cloexec(fl, cloexec) {
                            Ok(fd) => installed.push(fd.into()),
                            // Out of descriptors (`EMFILE`) half-way: the
                            // bytes are already read and the first fds
                            // installed, so failing the call would lose
                            // both. `scm_detach_fds` stops there, reports
                            // what went in, and drops the rest with
                            // `MSG_CTRUNC` (below); `recvmsg` answers the
                            // byte count.
                            Err(_) => {
                                ctrunc = true;
                                break;
                            }
                        }
                    }
                }
                if !installed.is_empty() {
                    let bytes: Vec<u8> = installed.iter().flat_map(|fd| fd.to_ne_bytes()).collect();
                    ctl.put(SOL_SOCKET_LEVEL, SCM_RIGHTS, &bytes);
                }
                // What the socket itself says of what was read (how many
                // hops an ICMPv6 message had left), after those.
                for (level, typ, value) in socket.recv_cmsgs() {
                    ctl.put(level, typ, &value.to_ne_bytes());
                }
                ctrunc |= ctl.ctrunc;
                if !ctl.buf.is_empty() {
                    hdr.msg_control.write_array(&ctl.buf)?;
                }
            }
            // Linux ALWAYS reports how much ancillary data it wrote through
            // msg_controllen -- 0 when there is none, a NULL buffer included
            // (`____sys_recvmsg` writes back how far the control pointer
            // moved). Leaving the caller's IN value (the buffer CAPACITY)
            // there handed strict cmsg parsers a buffer's worth of stale user
            // memory to walk as if it were kernel-written control headers:
            // rustix (wayland-rs / lunarbg) read a garbage cmsg_len there and
            // panicked.
            //
            // At the caller's offset AND width: `msg_controllen` is a
            // `size_t`, so for a 32-bit caller it is four bytes at offset 20,
            // and writing eight there carried half the answer into
            // `msg_flags`. What it reports is the room each message took
            // ([`RecvControl::put`]).
            self.write_msg_controllen(msg_addr, ctl.used)?;
            if fds.len() > 0 {
                ctrunc = true;
                drop(fds);
            }
            // Report truncation (and any other recv flags) via msg_flags ---
            // at offset 24 for a 32-bit caller, where the native 48 is twenty
            // bytes past the end of its structure.
            let msg_flags = socket.take_msg_flags() | if ctrunc { MSG_CTRUNC } else { 0 };
            self.write_msg_flags(msg_addr, msg_flags)?;
        }

        result
    }

    /// assigns the address specified by addr to the socket referred to by the file descriptor sockfd
    pub async fn sys_bind(
        &mut self,
        sockfd: usize,
        addr: UserInPtr<SockAddr>,
        addrlen: usize,
    ) -> SysResult {
        info!(
            "sys_bind: sockfd:{:?}, addr:{:?}, addrlen:{}",
            sockfd, addr, addrlen
        );
        // An address on an interface a program just brought up is one
        // once the stack has the interface.
        linux_object::net::tun::settle().await;
        // `__sys_bind`: the socket before the address.
        let bind_file = self.linux_process().get_file_like(sockfd.into())?;
        let bind_socket = bind_file.as_socket()?;
        let sa = read_sockaddr(addr.as_addr(), addrlen)?;
        // `security_socket_bind`, before the family looks at the address.
        if let Some((proto, fam)) = landlock_proto(bind_socket) {
            linux_object::landlock::net::bind(
                proto,
                &landlock_sock(bind_socket, fam),
                sockaddr_bytes(&sa),
                addrlen,
            )?;
        }
        #[allow(unsafe_code)]
        let family = unsafe { sa.family };
        let mut sa = sa;
        if family == AF_UNSPEC {
            match bind_socket.so_domain() {
                // `inet_bind_sk`: an address too short for an IPv4 one is
                // `EINVAL`; then `AF_UNSPEC` stands for `AF_INET` when it
                // names no address at all, for the programs of old.
                Some(2) => {
                    if addrlen < 16 {
                        return Err(LxError::EINVAL);
                    }
                    let raw = sockaddr_bytes(&sa);
                    if raw[4..8] != [0, 0, 0, 0] {
                        return Err(LxError::EAFNOSUPPORT);
                    }
                    sa.family = AF_INET;
                }
                // `inet6_bind_sk`: past the length check, only `AF_INET6`.
                Some(10) => {
                    return Err(if addrlen < 24 {
                        LxError::EINVAL
                    } else {
                        LxError::EAFNOSUPPORT
                    });
                }
                _ => {}
            }
        }
        let endpoint = sockaddr_to_endpoint(sa, addrlen)?;
        debug!("sys_bind: fd:{} bind to {:?}", sockfd, endpoint);
        self.hunter_net_gate(NetDirection::In, &endpoint).await?;
        // `inet_bind`: a port below 1024 is for `CAP_NET_BIND_SERVICE`.
        if let Endpoint::Ip(ip) = &endpoint {
            if (1..1024).contains(&ip.port)
                && !self
                    .linux_process()
                    .capable(linux_object::process::CAP_NET_BIND_SERVICE)
            {
                return Err(LxError::EACCES);
            }
        }

        let proc = self.linux_process();
        if let Endpoint::Unix(path) = &endpoint {
            // An address of the family alone is `unix_autobind`: an abstract
            // name of five hex digits nobody holds (gVisor `AutoBindSuccess`,
            // `AutoBindAddrInUse`). Already bound is `EINVAL`, as for any bind.
            if path.is_empty() {
                let file_like = proc.get_file_like(sockfd.into())?;
                if let Ok(unix) = file_like.clone().downcast_arc::<UnixSocketState>() {
                    if !unix.bound_path().is_empty() {
                        return Err(LxError::EINVAL);
                    }
                    let owner = BindOwner {
                        uid: proc.euid(),
                        privileged: proc.capable(linux_object::process::CAP_SYS_ADMIN),
                    };
                    return unix.autobind(owner).map(|_| 0);
                }
            }
            if !path.is_empty() {
                // A pathname is keyed from the root, whatever the working
                // directory, and gets its node in the filesystem; an
                // abstract name (leading NUL, e.g. X11's
                // `\0/tmp/.X11-unix/X0`) lives in the registry alone.
                let key = self.unix_key(path);
                let file_like = proc.get_file_like(sockfd.into())?;
                if let Ok(unix) = file_like.clone().downcast_arc::<UnixSocketState>() {
                    // Already bound is `EINVAL`. `unix_bind_abstract` asks
                    // first; `unix_bind_bsd` makes the node first, so a
                    // taken path is `EADDRINUSE` even for a bound socket,
                    // and a node made for a name it will not get goes again.
                    let abstract_name = path.starts_with('\0');
                    if abstract_name && !unix.bound_path().is_empty() {
                        return Err(LxError::EINVAL);
                    }
                    let (node, made) = if abstract_name {
                        (None, false)
                    } else {
                        self.unix_bind_node(&key, unix.perm())?
                    };
                    if !unix.bound_path().is_empty() {
                        if made {
                            self.unix_unbind_node(&key);
                        }
                        return Err(LxError::EINVAL);
                    }
                    // Checked, registered and recorded as one step, so two
                    // concurrent binds of one socket cannot both take a
                    // name; counted to the binder's user (`BindOwner`).
                    let owner = BindOwner {
                        uid: proc.euid(),
                        privileged: proc.capable(linux_object::process::CAP_SYS_ADMIN),
                    };
                    if let Err(e) = unix.bind_path_at(key.clone(), owner, node) {
                        if made {
                            self.unix_unbind_node(&key);
                        }
                        return Err(e);
                    }
                    return Ok(0);
                }
            }
        }

        let file_like = proc.get_file_like(sockfd.into())?;
        file_like.clone().as_socket()?.bind(endpoint)
    }

    /// marks the socket referred to by sockfd as a passive socket,
    /// that is, as a socket that will be used to accept incoming connection
    pub fn sys_listen(&mut self, sockfd: usize, backlog: usize) -> SysResult {
        info!("sys_listen: fd:{}, backlog:{}", sockfd, backlog);
        // `__sys_listen`: the backlog is an `int` taken as unsigned and
        // clamped to `somaxconn`, so a negative one is the most.
        let backlog = (backlog as u32).min(SOMAXCONN) as u16;
        let file_like = self.linux_process().get_file_like(sockfd.into())?;
        let socket = file_like.as_socket()?;
        let ret = socket.listen_backlog(backlog)?;
        // hunter's network monitor hears of the listener now, not at the next
        // read of `/proc/hunter_net`. It only watches: the call has succeeded.
        linux_object::net::netmon::on_listen(self.zircon_process(), socket);
        Ok(ret)
    }

    /// shutdown a socket
    pub fn sys_shutdown(&mut self, sockfd: usize, howto: usize) -> SysResult {
        info!("sys_shutdown: sockfd:{}, howto:{}", sockfd, howto);
        // `__sys_shutdown_sock`: `how > SHUT_RDWR` is `EINVAL` before the
        // protocol handler runs. Netlink (and any other socket that used to
        // ignore `howto`) must not turn `shutdown(fd, 99)` into success.
        if howto > 2 {
            return Err(LxError::EINVAL);
        }
        let file_like = self.linux_process().get_file_like(sockfd.into())?;
        file_like.clone().as_socket()?.shutdown(howto)
    }

    /// accept() is used with connection-based socket types (SOCK_STREAM, SOCK_SEQPACKET).
    /// It extracts the first connection request on the queue of pending connections
    /// for the listening socket, sockfd, creates a new connected socket, and returns
    /// a new file descriptor referring to that socket.
    /// The newly created socket is not in the listening state.
    /// The original socket sockfd is unaffected by this call.
    pub async fn sys_accept(
        &mut self,
        sockfd: usize,
        addr: UserOutPtr<SockAddr>,
        addrlen: UserInOutPtr<u32>,
    ) -> SysResult {
        self.sys_accept4(sockfd, addr, addrlen, 0).await
    }

    /// Like [`Self::sys_accept`], but takes an extra `flags` argument that may
    /// carry `SOCK_NONBLOCK` (`0x800`) and/or `SOCK_CLOEXEC` (`0x80000`),
    /// applied to the newly accepted socket. These share the bit values of
    /// `O_NONBLOCK`/`O_CLOEXEC`, so they map directly onto [`OpenFlags`].
    pub async fn sys_accept4(
        &mut self,
        sockfd: usize,
        addr: UserOutPtr<SockAddr>,
        addrlen: UserInOutPtr<u32>,
        flags: usize,
    ) -> SysResult {
        info!(
            "sys_accept4: sockfd:{}, addr:{:?}, addrlen={:?}, flags={:#x}",
            sockfd, addr, addrlen, flags
        );
        // Validate flags BEFORE accept() consumes a connection from the queue.
        // SOCK_NONBLOCK / SOCK_CLOEXEC requested for the accepted socket; any
        // other bit is invalid (GLib's GDBus path only ever passes these two).
        // Previously this ran after accept(), so a bad flag accepted then
        // dropped an established client connection.
        let new_flags = anon_fd_flags(flags, ANON_CLOEXEC | ANON_NONBLOCK)?;

        // smoltcp tcp sockets do not support backlog
        // open multiple sockets for each connection
        let file_like = self.linux_process().get_file_like(sockfd.into())?;
        let (new_socket, remote_endpoint) = file_like.clone().as_socket()?.accept().await?;
        debug!(
            "FileLike{} flags: {:?}, New flags: {:?}",
            sockfd,
            file_like.flags(),
            new_socket.flags()
        );

        if new_flags.bits() != 0 {
            new_socket.set_flags(new_flags)?;
        }

        // Copy the peer address out BEFORE installing the fd, so a bad addr/
        // addrlen pointer fails the syscall (EFAULT) without leaking the
        // accepted fd into the process table (Linux copies the address out
        // before fd_install).
        if !addr.is_null() {
            SockName::of(remote_endpoint)?.write_to(addr, addrlen)?;
        }
        let new_fd = self.linux_process().add_socket(new_socket)?;
        Ok(new_fd.into())
    }

    /// returns the current address to which the socket sockfd is bound,
    /// in the buffer pointed to by addr.
    pub fn sys_getsockname(
        &mut self,
        sockfd: usize,
        addr: UserOutPtr<SockAddr>,
        addrlen: UserInOutPtr<u32>,
    ) -> SysResult {
        info!(
            "sys_getsockname: sockfd:{}, addr:{:?}, addrlen:{:?}",
            sockfd, addr, addrlen
        );
        if addr.is_null() {
            return Err(LxError::EINVAL);
        }
        let file_like = self.linux_process().get_file_like(sockfd.into())?;
        let endpoint = file_like
            .clone()
            .as_socket()?
            .endpoint()
            .ok_or(LxError::EINVAL)?;
        SockName::of(endpoint)?.write_to(addr, addrlen)?;
        Ok(0)
    }

    /// returns the address of the peer connected to the socket sockfd,
    /// in the buffer pointed to by addr.
    pub fn sys_getpeername(
        &mut self,
        sockfd: usize,
        addr: UserOutPtr<SockAddr>,
        addrlen: UserInOutPtr<u32>,
    ) -> SysResult {
        info!(
            "sys_getpeername: sockfd:{}, addr:{:?}, addrlen:{:?}",
            sockfd, addr, addrlen
        );
        // smoltcp tcp sockets do not support backlog
        // open multiple sockets for each connection
        if addr.is_null() {
            return Err(LxError::EINVAL);
        }
        let file_like = self.linux_process().get_file_like(sockfd.into())?;
        let remote_endpoint = peer_endpoint(file_like.clone().as_socket()?.remote_endpoint())?;
        SockName::of(remote_endpoint)?.write_to(addr, addrlen)?;
        Ok(0)
    }

    /// creates a pair of connected sockets in the specified domain, of the specified type,
    /// and using the optionally specified protocol.
    pub fn sys_socketpair(
        &mut self,
        domain: usize,
        _type: usize,
        protocol: usize,
        mut sv: UserOutPtr<i32>,
    ) -> SysResult {
        info!(
            "sys_socketpair: domain:{}, type:{}, protocol:{}",
            domain, _type, protocol
        );
        if domain != Domain::AF_UNIX as usize {
            // `__sys_socketpair` creates both sockets and then asks the
            // family: a family this kernel makes sockets of (inet, inet6,
            // netlink, packet) has no `socketpair` (`sock_no_socketpair`):
            // `EOPNOTSUPP`. A family it does not know is `EAFNOSUPPORT`, and
            // a type out of range is `EINVAL` before either.
            SocketType::try_from(_type & SOCKET_TYPE_MASK).map_err(|_| LxError::EINVAL)?;
            return Err(match Domain::try_from(domain) {
                Ok(family @ (Domain::AF_INET | Domain::AF_INET6)) => {
                    inet_pair::inet_socketpair_refusal(
                        matches!(family, Domain::AF_INET6),
                        _type & SOCKET_TYPE_MASK,
                        protocol,
                        self.linux_process()
                            .capable(linux_object::process::CAP_NET_RAW),
                    )
                }
                Ok(Domain::AF_NETLINK | Domain::AF_PACKET) => LxError::EOPNOTSUPP,
                _ => LxError::EAFNOSUPPORT,
            });
        }
        // Same gate as `sys_socket`: an unrecognized type is `EINVAL`, not a
        // silent SOCK_STREAM pair. AF_UNIX only knows STREAM/DGRAM/SEQPACKET
        // (`unix_create`), takes SOCK_RAW as a datagram, and anything else
        // named by `SocketType` is `ESOCKTNOSUPPORT`.
        let socket_type = unix_socketpair_type(_type & SOCKET_TYPE_MASK)?;
        // `unix_create`: non-zero protocol other than PF_UNIX is
        // `EPROTONOSUPPORT`. The argument used to be logged and ignored.
        unix_protocol(protocol)?;
        let proc = self.linux_process();
        let socket1 = Arc::new(UnixSocketState::default());
        let socket2 = Arc::new(UnixSocketState::default());
        // `unix_socketpair`: `init_peercred` on both ends, before they are
        // wired, so each shows the other the caller as it is now.
        socket1.snapshot_cred();
        socket2.snapshot_cred();
        UnixSocketState::connect_pair(&socket1, &socket2);
        socket1.set_socket_type(socket_type);
        socket2.set_socket_type(socket_type);
        // `unix_socketpair`: `init_peercred` on both ends, so `SO_PEERCRED`
        // on either names the caller. Neither end had an owner, and the
        // answer was pid 0 with no ids.
        let me = self.zircon_process().id() as i32;
        socket1.set_owner_pid(me);
        socket2.set_owner_pid(me);
        // The type argument packs SOCK_NONBLOCK / SOCK_CLOEXEC alongside the
        // socket type (same bit values as O_NONBLOCK / O_CLOEXEC, like
        // accept4). These used to be silently dropped, handing out BLOCKING
        // sockets to callers whose event loops assume nonblocking semantics —
        // Firefox's WaylandProxy (socketpair(AF_UNIX, SOCK_STREAM |
        // SOCK_NONBLOCK | SOCK_CLOEXEC)) drains with read-until-EAGAIN, so a
        // blocking pair wedged its forwarding thread and Wayland startup died
        // with "ProxiedConnection: broken source socket". Masking only the
        // two known bits also hid any other flag as success; validate like
        // `sys_socket` / `accept4`.
        let new_flags = anon_fd_flags(_type & !SOCKET_TYPE_MASK, ANON_CLOEXEC | ANON_NONBLOCK)?;
        if new_flags.bits() != 0 {
            socket1.set_flags(new_flags)?;
            socket2.set_flags(new_flags)?;
        }
        let fd1 = proc.add_socket(socket1)?;
        // Taken back if the caller never gets the numbers, like `pipe2`.
        hand_out_pair(
            fd1,
            || proc.add_socket(socket2),
            |fd1, fd2| {
                sv.write_array(&[fd1.into(), fd2.into()])?;
                Ok(())
            },
            |fd| {
                let _ = proc.close_file(fd);
            },
        )?;
        Ok(0)
    }

    /// `sendmmsg`: send an array of messages in one call. glibc's resolver
    /// fires its parallel A+AAAA DNS queries through this; without it every
    /// Firefox name lookup spammed `unknown syscall: SENDMMSG` and fell back.
    /// Sequential delegation to the sendmsg core; each entry's `msg_len` is
    /// written back. On error: fail if nothing was sent, else report the count.
    pub async fn sys_sendmmsg(
        &mut self,
        sockfd: usize,
        msgvec: UserInOutPtr<u8>,
        vlen: usize,
        flags: usize,
    ) -> SysResult {
        info!(
            "sys_sendmmsg: sockfd:{}, msgvec:{:?}, vlen:{}",
            sockfd, msgvec, vlen
        );
        // `__sys_sendmmsg`: the fd first, so a bad one is `EBADF` even
        // for an empty batch.
        self.linux_process()
            .get_file_like(sockfd.into())?
            .as_socket()?;
        let base = msgvec.as_addr();
        // The stride and the count's offset as the CALLER writes them: 32 and
        // 28 for a 32-bit caller against 64 and 56. See
        // [`crate::narrow::msghdr`] --- the strides are in a ratio of two and
        // the offsets are not, so neither can be derived from the other.
        let l = self.mmsghdr_layout();
        let stride = l.stride;
        let mut sent = 0usize;
        for i in 0..mmsg_batch(vlen) {
            // A header that cannot be read ends the batch like any other
            // error: what went before is the answer.
            let hdr = match self.read_msghdr(base + i * stride) {
                Ok(hdr) => hdr,
                Err(e) if sent == 0 => return Err(e),
                Err(_) => break,
            };
            match self.sendmsg_hdr(sockfd, &hdr, flags).await {
                Ok(n) => {
                    let mut len_ptr: UserOutPtr<u32> = (base + i * stride + l.len).into();
                    len_ptr.write(n as u32)?;
                    sent += 1;
                }
                Err(e) => {
                    if sent == 0 {
                        return Err(e);
                    }
                    break;
                }
            }
        }
        Ok(sent)
    }

    /// `recvmmsg`: receive up to `vlen` messages. The first receive honors the
    /// caller's blocking mode; subsequent ones are forced non-blocking so the
    /// call returns as soon as the queue drains (Linux semantics without the
    /// timeout extra, which the resolver does not rely on).
    pub async fn sys_recvmmsg(
        &mut self,
        sockfd: usize,
        msgvec: UserInOutPtr<u8>,
        vlen: usize,
        flags: usize,
        mut timeout: UserInOutPtr<linux_object::time::TimeSpec>,
    ) -> SysResult {
        info!(
            "sys_recvmmsg: sockfd:{}, msgvec:{:?}, vlen:{}",
            sockfd, msgvec, vlen
        );
        // `do_recvmmsg`, in its order. The timeout is checked before the fd
        // (`poll_select_set_timeout` is `EINVAL` for a bad one), and is a
        // deadline looked at only after each datagram -- Linux's own
        // documented limit: a receive that blocks is not cut short by it.
        let abi32 = self.narrow_abi();
        let deadline = if timeout.is_null() {
            None
        } else {
            let ts = crate::narrow::narrow_get(abi32, &timeout)?;
            Some(kernel_hal::timer::timer_now() + ts.try_into_duration()?)
        };
        self.linux_process()
            .get_file_like(sockfd.into())?
            .as_socket()?;
        let base = msgvec.as_addr();
        let l = self.mmsghdr_layout();
        let stride = l.stride;
        let mut received = 0usize;
        // Only `MSG_WAITFORONE` makes the receives after the first one
        // non-blocking. Every receive used to be, so a blocking batch came
        // back with whatever happened to be queued after the first datagram.
        let mut per_flags = flags;
        for i in 0..mmsg_batch(vlen) {
            let hdr_ptr: UserInOutPtr<MsgHdr> = (base + i * stride).into();
            match self.sys_recvmsg(sockfd, hdr_ptr, per_flags).await {
                Ok(n) => {
                    let mut len_ptr: UserOutPtr<u32> = (base + i * stride + l.len).into();
                    len_ptr.write(n as u32)?;
                    received += 1;
                }
                Err(e) => {
                    if received == 0 {
                        return Err(e);
                    }
                    break;
                }
            }
            if flags & MSG_WAITFORONE != 0 {
                per_flags |= MSG_DONTWAIT;
            }
            if let Some(deadline) = deadline {
                let left = deadline.saturating_sub(kernel_hal::timer::timer_now());
                // Written back as it goes, as `do_recvmmsg` does; the
                // caller learns what was left.
                crate::narrow::narrow_put(
                    abi32,
                    &mut timeout,
                    linux_object::time::TimeSpec::from_duration(left),
                )?;
                if left.is_zero() {
                    break;
                }
            }
        }
        Ok(received)
    }

    /// Eclipse-specific DNS/hosts lookup for userland shims (`libeclipse_dns.so`).
    pub async fn sys_eclipse_dns_query(
        &self,
        name: UserInPtr<u8>,
        name_len: usize,
        family: usize,
        out: UserOutPtr<linux_object::net::dns::DnsResultEntry>,
        out_max: usize,
    ) -> SysResult {
        use linux_object::fs::dns_vfs_root;
        use linux_object::net::dns::{self, DnsFamily};

        if out_max == 0 {
            return Ok(0);
        }
        if name_len == 0 || name_len > 253 {
            return Err(LxError::EINVAL);
        }
        let hostname = name.read_string(name_len).map_err(|_| LxError::EINVAL)?;
        let hostname = hostname.as_str();
        let root_inode = dns_vfs_root().ok_or(LxError::ENOENT)?;
        // The questions go by the stack that runs as a process.
        let stack = linux_object::net::user_stack::machine();
        let family = DnsFamily::from_usize(family);
        let addrs = dns::resolve_by(&root_inode, hostname, family, &stack).await?;
        let n = addrs.len().min(out_max);
        for (i, ip) in addrs.iter().take(n).enumerate() {
            out.add(i)
                .write(linux_object::net::dns::DnsResultEntry::from_ip(*ip))?;
        }
        Ok(n as _)
    }
}

/// AF_UNIX socket types as Linux's `unix_create` takes them: the three it
/// knows, `SOCK_RAW` made a `SOCK_DGRAM` (`sock->type = SOCK_DGRAM;
/// fallthrough`), and anything else `ESOCKTNOSUPPORT`.
fn unix_socket_type(t: SocketType) -> Result<SocketType, LxError> {
    match t {
        SocketType::SOCK_STREAM | SocketType::SOCK_DGRAM | SocketType::SOCK_SEQPACKET => Ok(t),
        SocketType::SOCK_RAW => Ok(SocketType::SOCK_DGRAM),
        _ => Err(LxError::ESOCKTNOSUPPORT),
    }
}

/// AF_UNIX `socketpair`'s type word (already stripped of SOCK_* flags): the
/// three Linux knows, or the errno it answers for anything else.
///
/// An unrecognized value used to be ignored and the pair born as
/// `SOCK_STREAM`, so `socketpair(AF_UNIX, 99, 0, sv)` succeeded where
/// `socket` and Linux say `EINVAL`. `socket(AF_UNIX, …)` used the same
/// silent fallback until it shared [`unix_socket_type`].
fn unix_socketpair_type(type_bits: usize) -> Result<SocketType, LxError> {
    let t = SocketType::try_from(type_bits).map_err(|_| LxError::EINVAL)?;
    unix_socket_type(t)
}

/// AF_UNIX protocol word (`unix_create`: `if (protocol && protocol !=
/// PF_UNIX) return -EPROTONOSUPPORT`). Zero and `PF_UNIX`/`AF_UNIX` are
/// the only values that mean anything; anything else used to succeed.
fn unix_protocol(protocol: usize) -> Result<(), LxError> {
    if protocol != 0 && protocol != Domain::AF_UNIX as usize {
        return Err(LxError::EPROTONOSUPPORT);
    }
    Ok(())
}

/// `getpeername(2)`: no peer is `ENOTCONN`, not `EINVAL` (that one is for a
/// bad `addr`/`addrlen`). Used to answer `EINVAL`, so callers that probe
/// before `connect` returns branched on the wrong errno.
fn peer_endpoint(ep: Option<Endpoint>) -> Result<Endpoint, LxError> {
    ep.ok_or(LxError::ENOTCONN)
}

/// The unix-socket control path: passing a file descriptor from one process to
/// another, which had no tests at all.
///
/// This is how a graphical desktop hands buffers around — DRI3 passes a GPU
/// buffer's fd over the X11 socket, `wl_shm` passes a memfd over the Wayland
/// one — so everything here runs thousands of times a second in a session and
/// never once in CI, which has no display.
///
/// Every field of a control buffer comes from userspace, `cmsg_len` included,
/// so the walk is written to survive whatever is in it. The round-trip test at
/// the end is the one that matters most: the 16-byte header is written in two
/// places, once by the parser and once by the builder, and nothing but that
/// test keeps them agreeing.
#[cfg(test)]
mod scm_rights_tests {
    use super::*;
    /// The native row of [`CmsgLayout`], which is the ABI these tests are
    /// about: a 16-byte header aligned to 8. The narrow row has its own
    /// tests, in `crate::narrow::msghdr`.
    const NATIVE: CmsgLayout = crate::narrow::msghdr::NATIVE_CMSG;

    /// A control buffer holding one cmsg with `level`, `typ` and `payload`,
    /// padded to `CMSG_ALIGN` so another can follow.
    fn cmsg(level: i32, typ: i32, payload: &[u8]) -> Vec<u8> {
        let cmsg_len = CMSG_HDR_LEN + payload.len();
        let mut b = Vec::new();
        b.extend_from_slice(&(cmsg_len as u64).to_ne_bytes());
        b.extend_from_slice(&level.to_ne_bytes());
        b.extend_from_slice(&typ.to_ne_bytes());
        b.extend_from_slice(payload);
        while b.len() % 8 != 0 {
            b.push(0);
        }
        b
    }

    /// The bytes of `fds` as a C `int` array.
    fn fd_bytes(fds: &[i32]) -> Vec<u8> {
        fds.iter().flat_map(|f| f.to_ne_bytes()).collect()
    }

    /// A cmsg with a hand-chosen `cmsg_len`, for the malformed cases.
    fn cmsg_raw(cmsg_len: u64, level: i32, typ: i32, payload: &[u8]) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(&cmsg_len.to_ne_bytes());
        b.extend_from_slice(&level.to_ne_bytes());
        b.extend_from_slice(&typ.to_ne_bytes());
        b.extend_from_slice(payload);
        b
    }

    #[test]
    fn one_message_yields_the_descriptors_it_carries() {
        let ctrl = cmsg(SOL_SOCKET_LEVEL, SCM_RIGHTS, &fd_bytes(&[7, 9, 11]));
        assert_eq!(parse_scm_rights_fds(NATIVE, &ctrl), Ok(vec![7, 9, 11]));
    }

    /// `MSG_CMSG_CLOEXEC` is the only bit that decides FD_CLOEXEC on the
    /// installed descriptors — not the sender's `O_CLOEXEC` on the FileLike.
    #[test]
    fn msg_cmsg_cloexec_is_the_install_bit() {
        assert!(!scm_rights_cloexec(0));
        assert!(!scm_rights_cloexec(MSG_DONTWAIT | MSG_PEEK));
        assert!(scm_rights_cloexec(MSG_CMSG_CLOEXEC));
        assert!(scm_rights_cloexec(MSG_CMSG_CLOEXEC | MSG_DONTWAIT));
        assert_eq!(MSG_CMSG_CLOEXEC, 0x4000_0000);
    }

    #[test]
    fn a_message_of_another_level_or_type_carries_no_descriptors() {
        // SCM_CREDENTIALS (type 2) and IPPROTO_IP (level 0) both hold plain
        // data; reading it as descriptor numbers would install whatever the
        // numbers happened to be.
        let creds = cmsg(SOL_SOCKET_LEVEL, 2, &fd_bytes(&[3, 4, 5]));
        assert_eq!(parse_scm_rights_fds(NATIVE, &creds), Ok(vec![]));
        let ip = cmsg(0, SCM_RIGHTS, &fd_bytes(&[3, 4, 5]));
        assert_eq!(parse_scm_rights_fds(NATIVE, &ip), Ok(vec![]));
    }

    #[test]
    fn several_messages_are_walked_in_order_across_the_padding() {
        // The first payload is 4 bytes, so its cmsg is 20 and the next one
        // starts at 24. Getting the alignment wrong reads the second header
        // out of the middle of the first message.
        let mut ctrl = cmsg(SOL_SOCKET_LEVEL, SCM_RIGHTS, &fd_bytes(&[3]));
        assert_eq!(ctrl.len(), 24);
        ctrl.extend(cmsg(SOL_SOCKET_LEVEL, 2, &fd_bytes(&[99])));
        ctrl.extend(cmsg(SOL_SOCKET_LEVEL, SCM_RIGHTS, &fd_bytes(&[5, 6])));
        assert_eq!(parse_scm_rights_fds(NATIVE, &ctrl), Ok(vec![3, 5, 6]));
    }

    /// `SO_PASSCRED` is why chromium's zygote works at all: the browser hands
    /// the zygote a `SOCK_SEQPACKET` pair, the forked child pings it, and the
    /// browser reads the child's REAL pid out of `SCM_CREDENTIALS`
    /// (`RecvMsgWithPid`). With no credentials message the pid stayed -1, the
    /// browser sent that -1 back, and the zygote answered
    ///     Zygote could not fork: process_type gpu-process numfds 6 child_pid -1
    /// after killing a child that had forked perfectly well.
    #[test]
    fn the_credentials_message_is_the_one_scm_rights_is_not() {
        let creds = ucred_of(1282);
        let buf = build_recv_cmsgs(NATIVE, &[], Some(&creds));
        assert_eq!(buf.len(), CMSG_HDR_LEN + 12);
        assert_eq!(
            i32::from_ne_bytes(buf[12..16].try_into().unwrap()),
            SCM_CREDENTIALS
        );
        assert_eq!(
            u64::from_ne_bytes(buf[0..8].try_into().unwrap()) as usize,
            CMSG_HDR_LEN + 12,
            "cmsg_len counts the header and the ucred, not the padding"
        );
        assert_eq!(buf[16..28], creds[..], "the ucred rides in the payload");
        // It is NOT a descriptor message, so the fd walk must not take it for
        // one -- a `ucred` read as fd numbers would install whatever pid, uid
        // and gid happened to be.
        assert_eq!(parse_scm_rights_fds(NATIVE, &buf), Ok(vec![]));
        // And with the option off there is no message at all, rather than an
        // empty one: Linux reports `msg_controllen` 0 there.
        assert!(build_recv_cmsgs(NATIVE, &[], None).is_empty());
    }

    /// Both messages in one buffer, in `scm_recv`'s order: the credentials
    /// (28 bytes, so 32 with their padding), then the descriptors at 32. A
    /// reader stepping by `CMSG_ALIGN(cmsg_len)` lands on the second
    /// header, and gVisor's `CredAndFDPass` reads the credentials first.
    #[test]
    fn credentials_come_first_and_descriptors_sit_on_the_alignment() {
        let creds = ucred_of(7);
        let buf = build_recv_cmsgs(NATIVE, &[9], Some(&creds));
        assert_eq!(buf.len(), 32 + CMSG_HDR_LEN + 4);
        assert_eq!(
            i32::from_ne_bytes(buf[12..16].try_into().unwrap()),
            SCM_CREDENTIALS
        );
        assert_eq!(buf[16..28], creds[..]);
        // The padding the alignment introduced is zero, not whatever the
        // kernel stack held.
        assert_eq!(&buf[28..32], &[0, 0, 0, 0]);
        // The fd walk skips the credentials and finds the descriptor.
        assert_eq!(parse_scm_rights_fds(NATIVE, &buf), Ok(vec![9]));
    }

    /// `put_cmsg` with less room than a message: what fits of it, its
    /// `cmsg_len` the length written, `MSG_CTRUNC`, and the room used up;
    /// with less than a header, nothing and `MSG_CTRUNC` (gVisor
    /// `CredPassTruncated`, `CredPassNoSpaceMsgCtrunc`). With room, the
    /// message takes its `CMSG_SPACE` (`CredPassNoMsgCtrunc`: 32, not 28).
    #[test]
    fn a_message_without_room_is_cut_where_the_room_ends() {
        let creds = ucred_of(7);
        let put = |room: usize| {
            let mut ctl = RecvControl::new(NATIVE, room);
            ctl.put(SOL_SOCKET_LEVEL, SCM_CREDENTIALS, &creds);
            ctl
        };
        let whole = put(32);
        assert_eq!((whole.used, whole.ctrunc, whole.buf.len()), (32, false, 28));
        let cut = put(20);
        assert_eq!((cut.used, cut.ctrunc, cut.buf.len()), (20, true, 20));
        assert_eq!(u64::from_ne_bytes(cut.buf[0..8].try_into().unwrap()), 20);
        assert_eq!(cut.buf[16..20], creds[..4]);
        let header = put(16);
        assert_eq!(
            (header.used, header.ctrunc, header.buf.len()),
            (16, true, 16)
        );
        let none = put(15);
        assert_eq!((none.used, none.ctrunc, none.buf.len()), (0, true, 0));
        // Descriptors go in the room past a header that is left.
        let mut ctl = RecvControl::new(NATIVE, 32 + 16 + 8);
        ctl.put(SOL_SOCKET_LEVEL, SCM_CREDENTIALS, &creds);
        assert_eq!(ctl.fd_room(), 2);
        assert_eq!(RecvControl::new(NATIVE, 16).fd_room(), 0);
        // And a NULL buffer is no room at all.
        assert_eq!(RecvControl::new(NATIVE, 0).fd_room(), 0);
    }

    /// What a socket says of what was read (the hops an ICMPv6 message had
    /// left) goes after the socket level's messages, each on the alignment a
    /// reader steps by.
    #[test]
    fn what_the_socket_says_follows_on_the_alignment() {
        let one = CMSG_HDR_LEN + 4;
        let mut ctl = RecvControl::new(NATIVE, 256);
        ctl.put(41, 52, &57i32.to_ne_bytes());
        ctl.put(41, 8, &57i32.to_ne_bytes());
        let mut said = cmsg(41, 52, &57i32.to_ne_bytes());
        said.extend_from_slice(&cmsg(41, 8, &57i32.to_ne_bytes())[..one]);
        assert_eq!(ctl.buf, said);
        assert_eq!(ctl.used, 48);
    }

    #[test]
    fn a_trailing_partial_descriptor_is_not_one() {
        // `cmsg_len` covering 6 bytes of payload is one `int` and a half; the
        // kernel divides and drops the remainder rather than reading past it.
        let ctrl = cmsg_raw(
            (CMSG_HDR_LEN + 6) as u64,
            SOL_SOCKET_LEVEL,
            SCM_RIGHTS,
            &[1, 0, 0, 0, 2, 0],
        );
        assert_eq!(parse_scm_rights_fds(NATIVE, &ctrl), Ok(vec![1]));
    }

    #[test]
    fn a_length_past_the_end_of_the_buffer_is_einval() {
        let ctrl = cmsg_raw(4096, SOL_SOCKET_LEVEL, SCM_RIGHTS, &fd_bytes(&[3, 4]));
        assert_eq!(parse_scm_rights_fds(NATIVE, &ctrl), Err(LxError::EINVAL));
    }

    #[test]
    fn a_length_that_wraps_the_address_space_is_einval() {
        // `off + cmsg_len` overflowing would land back under `ctrl.len()` and
        // then slice with start > end, which is a kernel panic.
        for len in [u64::MAX, u64::MAX - 7, (usize::MAX as u64) - 16] {
            let ctrl = cmsg_raw(len, SOL_SOCKET_LEVEL, SCM_RIGHTS, &fd_bytes(&[3, 4]));
            assert_eq!(
                parse_scm_rights_fds(NATIVE, &ctrl),
                Err(LxError::EINVAL),
                "cmsg_len {}",
                len
            );
        }
    }

    #[test]
    fn a_length_that_wraps_past_a_message_already_walked_is_einval() {
        // The wrap that actually bites. At offset 0 a huge `cmsg_len` lands
        // past the end of the buffer and is refused on size alone; it takes a
        // first, well-formed message to move the walk forward before
        // `off + cmsg_len` can come back around to a SMALL number that passes
        // the bounds check. The slice is then `ctrl[off+16..that]`, with the
        // start past the end — a kernel panic inside `sendmsg`, from a control
        // buffer any process can hand over.
        let mut ctrl = cmsg(SOL_SOCKET_LEVEL, SCM_RIGHTS, &fd_bytes(&[3]));
        assert_eq!(ctrl.len(), 24);
        ctrl.extend(cmsg_raw(u64::MAX - 20, SOL_SOCKET_LEVEL, SCM_RIGHTS, &[]));
        assert_eq!(ctrl.len(), 40);
        assert_eq!(parse_scm_rights_fds(NATIVE, &ctrl), Err(LxError::EINVAL));
    }

    #[test]
    fn a_length_shorter_than_its_own_header_is_einval() {
        for len in [0u64, 1, 8, 15] {
            let ctrl = cmsg_raw(len, SOL_SOCKET_LEVEL, SCM_RIGHTS, &fd_bytes(&[3, 4]));
            assert_eq!(
                parse_scm_rights_fds(NATIVE, &ctrl),
                Err(LxError::EINVAL),
                "cmsg_len {}",
                len
            );
        }
    }

    #[test]
    fn an_empty_message_is_stepped_over_rather_than_looped_on() {
        // `cmsg_len` 16 is a well-formed SCM_RIGHTS carrying nothing. The walk
        // has to step past it and find the next one.
        //
        // The `s > 0` guard on the step is a second lock on the same door: a
        // step can only be 0 if `cmsg_len` is, and a `cmsg_len` under 16 has
        // already ended the walk. It is kept because losing the length check
        // would otherwise turn into an unkillable loop inside a syscall rather
        // than a wrong answer, and no test can tell the two locks apart.
        let mut ctrl = cmsg_raw(16, SOL_SOCKET_LEVEL, SCM_RIGHTS, &[]);
        ctrl.extend(cmsg(SOL_SOCKET_LEVEL, SCM_RIGHTS, &fd_bytes(&[8])));
        assert_eq!(parse_scm_rights_fds(NATIVE, &ctrl), Ok(vec![8]));
    }

    #[test]
    fn a_buffer_too_short_for_a_header_carries_nothing() {
        for n in 0..CMSG_HDR_LEN {
            let ctrl = vec![0xffu8; n];
            assert_eq!(
                parse_scm_rights_fds(NATIVE, &ctrl),
                Ok(vec![]),
                "{} bytes",
                n
            );
        }
    }

    #[test]
    fn the_descriptor_cap_is_the_number_linux_uses() {
        // Every other test here builds its fd array *from* the constant, so
        // they all move with it and none of them would notice it changing.
        // This is an ABI number (`SCM_MAX_FD`, include/net/scm.h), not a knob.
        assert_eq!(SCM_MAX_FD, 253);
    }

    #[test]
    fn more_descriptors_than_linux_allows_is_einval() {
        // Without the cap, one sendmsg with the 64 KiB control buffer the
        // caller is allowed asks the receiver to install some 16000 fds.
        let ok = cmsg(
            SOL_SOCKET_LEVEL,
            SCM_RIGHTS,
            &fd_bytes(&(0..SCM_MAX_FD as i32).collect::<Vec<_>>()),
        );
        assert_eq!(
            parse_scm_rights_fds(NATIVE, &ok).map(|v| v.len()),
            Ok(SCM_MAX_FD)
        );

        let too_many = cmsg(
            SOL_SOCKET_LEVEL,
            SCM_RIGHTS,
            &fd_bytes(&(0..SCM_MAX_FD as i32 + 1).collect::<Vec<_>>()),
        );
        assert_eq!(
            parse_scm_rights_fds(NATIVE, &too_many),
            Err(LxError::EINVAL)
        );
    }

    #[test]
    fn the_cap_counts_across_messages_and_not_within_one() {
        // Two messages of 200 fds each is 400, which Linux refuses just the
        // same as one message of 400.
        let half = || fd_bytes(&(0..200i32).collect::<Vec<_>>());
        let mut ctrl = cmsg(SOL_SOCKET_LEVEL, SCM_RIGHTS, &half());
        ctrl.extend(cmsg(SOL_SOCKET_LEVEL, SCM_RIGHTS, &half()));
        assert_eq!(parse_scm_rights_fds(NATIVE, &ctrl), Err(LxError::EINVAL));
    }

    #[test]
    fn a_negative_descriptor_number_comes_back_as_it_was_written() {
        // The walk reports what is on the wire; `collect_scm_rights_fds` is
        // the half that turns a number into a file and answers EBADF.
        let ctrl = cmsg(SOL_SOCKET_LEVEL, SCM_RIGHTS, &fd_bytes(&[3, -1, 4]));
        assert_eq!(parse_scm_rights_fds(NATIVE, &ctrl), Ok(vec![3, -1, 4]));
    }

    #[test]
    fn what_recvmsg_writes_is_what_sendmsg_reads() {
        // The one that keeps the two halves of the header honest.
        for fds in [
            vec![],
            vec![0],
            vec![3, 4, 5],
            vec![i32::MAX, 1, 2, 3, 4, 5, 6, 7],
        ] {
            let built = build_scm_rights_cmsg(NATIVE, &fds);
            assert_eq!(
                parse_scm_rights_fds(NATIVE, &built),
                Ok(fds.clone()),
                "{:?}",
                fds
            );
        }
    }

    #[test]
    fn the_built_message_is_the_length_it_declares() {
        // A caller walks the buffer with `cmsg_len`, so a header that lies
        // about its own size sends it into the next message or off the end.
        let built = build_scm_rights_cmsg(NATIVE, &[3, 4, 5]);
        let declared = u64::from_ne_bytes(built[..8].try_into().unwrap()) as usize;
        assert_eq!(declared, built.len());
        assert_eq!(built.len(), CMSG_HDR_LEN + 3 * 4);
        assert_eq!(
            i32::from_ne_bytes(built[8..12].try_into().unwrap()),
            SOL_SOCKET_LEVEL
        );
        assert_eq!(
            i32::from_ne_bytes(built[12..16].try_into().unwrap()),
            SCM_RIGHTS
        );
    }

    #[test]
    fn getsockopt_reports_what_it_wrote_and_not_what_it_had() {
        // A `struct ucred` is 12 bytes; a caller asking SO_PEERCRED into an
        // `int` gets 4 and must be told 4, or it reads 8 bytes of its own
        // stack as if the kernel had filled them.
        assert_eq!(sockopt_out_len(4, 12), 4);
        assert_eq!(sockopt_out_len(12, 12), 12);
        assert_eq!(sockopt_out_len(64, 12), 12);
        assert_eq!(sockopt_out_len(0, 12), 0);
    }
}

#[cfg(test)]
mod send_mode_tests {
    //! `sock_sendmsg` flag handling for `sendto`/`sendmsg`/`sendmmsg`, which
    //! ignored `flags` altogether: `MSG_DONTWAIT` and `MSG_NOSIGNAL` are the
    //! two a stream client leans on (libwayland sends with both).

    use super::{send_mode, MSG_DONTWAIT, MSG_NOSIGNAL, MSG_PEEK};

    #[test]
    fn a_blocking_unix_socket_waits_and_gets_sigpipe_by_default() {
        let mode = send_mode(0, false, true);
        assert!(mode.wait);
        assert!(mode.sigpipe);
        // Unrelated flags change nothing.
        assert_eq!(send_mode(MSG_PEEK, false, true), mode);
    }

    #[test]
    fn dontwait_or_o_nonblock_or_another_family_means_no_waiting() {
        assert!(!send_mode(MSG_DONTWAIT, false, true).wait);
        assert!(!send_mode(0, true, true).wait);
        // TCP's `write` waits for window itself.
        assert!(!send_mode(0, false, false).wait);
        // None of that touches the signal.
        assert!(send_mode(MSG_DONTWAIT, true, false).sigpipe);
    }

    #[test]
    fn nosignal_is_the_one_way_out_of_sigpipe() {
        let mode = send_mode(MSG_NOSIGNAL, false, true);
        assert!(!mode.sigpipe);
        assert!(mode.wait, "MSG_NOSIGNAL says nothing about waiting");
        assert!(!send_mode(MSG_NOSIGNAL | MSG_DONTWAIT, false, true).wait);
    }
}

#[cfg(test)]
mod peercred_tests {
    //! `SO_PEERCRED` answered `uid 0, gid 0` for every peer, whoever it was.
    //! dbus-daemon, polkit and logind decide who a client IS from this
    //! answer, so every unprivileged client was root to them.

    use super::*;
    use rcore_fs_ramfs::RamFS;
    use zircon_object::task::ROOT_JOB;

    fn a_process(pid: KoID) -> Arc<Process> {
        Process::create_with_fixed_id_ext(
            &ROOT_JOB,
            pid,
            "peer",
            LinuxProcess::new(RamFS::new(), 0),
        )
        .unwrap()
    }

    fn words(bytes: [u8; 12]) -> [u32; 3] {
        let w = |i: usize| u32::from_ne_bytes(bytes[i * 4..i * 4 + 4].try_into().unwrap());
        [w(0), w(1), w(2)]
    }

    #[test]
    fn both_ends_of_a_socketpair_name_the_process_that_made_it() {
        use crate::on_a_thread::on_a_thread;
        use alloc::boxed::Box;
        const AF_UNIX: usize = 1;
        const SOCK_STREAM: usize = 1;
        const SOL_SOCKET: usize = 1;
        let proc = a_process(43_103);
        proc.linux().set_resuid(0, 1000, 0).unwrap();
        let got = on_a_thread(&proc, |sys| {
            Box::pin(async move {
                let mut own = Syscall {
                    thread: sys.thread,
                    thread_fn: sys.thread_fn,
                    syscall_entry: sys.syscall_entry,
                };
                let mut sv = [0i32; 2];
                own.sys_socketpair(
                    AF_UNIX,
                    SOCK_STREAM,
                    0,
                    UserOutPtr::from(sv.as_mut_ptr() as usize),
                )
                .unwrap();
                sv.map(|fd| {
                    let mut cred = [0u8; 12];
                    let mut len: u32 = 12;
                    own.sys_getsockopt(
                        fd as usize,
                        SOL_SOCKET,
                        SO_PEERCRED,
                        UserOutPtr::from(cred.as_mut_ptr() as usize),
                        UserInOutPtr::from(&mut len as *mut u32 as usize),
                    )
                    .unwrap();
                    cred
                })
            })
        });
        for cred in got {
            assert_eq!(
                words(cred)[0],
                43_103,
                "the pid of the process that made the pair"
            );
            assert_eq!(words(cred)[1], 1000, "its effective uid");
        }
    }

    #[test]
    fn the_ucred_carries_the_peer_s_effective_uid_and_gid() {
        // A root daemon running with EFFECTIVE uid 1000 / gid 100 and its
        // real and saved ids still 0: the effective pair is what
        // `cred_to_ucred` reports, not the real one.
        let peer = a_process(43_101);
        peer.linux().set_resgid(0, 100, 0).unwrap();
        peer.linux().set_resuid(0, 1000, 0).unwrap();
        assert_eq!(words(ucred_of(43_101)), [43_101, 1000, 100]);
    }

    #[test]
    fn a_peer_that_no_longer_exists_has_no_ids() {
        // Linux's `overflowuid`: the answer for credentials it does not hold.
        assert_eq!(words(ucred_of(43_102)), [43_102, u32::MAX, u32::MAX]);
    }

    #[test]
    fn no_peer_is_pid_0_and_no_ids_not_root_and_not_init() {
        // Fabricating pid 1 made seatd treat an unconnected socket as init,
        // and uid 0 said root. Linux (`cred_to_ucred`) answers no ids.
        assert_eq!(words(peercred_bytes(None)), [0, u32::MAX, u32::MAX]);
        // A known-but-gone pid still reports overflowuid, not zeros.
        assert_eq!(
            words(peercred_bytes(Some(ucred_of(43_102)))),
            [43_102, u32::MAX, u32::MAX]
        );
    }
}

/// `recvmsg` running out of descriptors while it installs `SCM_RIGHTS`
/// (`EMFILE`) used to fail the whole call after the bytes were consumed and
/// the first fds installed: the message was lost and the installed fds
/// leaked into a table the program did not know about. Linux's
/// `scm_detach_fds` installs what fits, sets `MSG_CTRUNC` and drops the rest.
#[cfg(test)]
mod scm_rights_emfile_tests {
    use super::*;
    use crate::on_a_thread::on_a_thread;
    use alloc::boxed::Box;
    use linux_object::process::{RLimit, RLIMIT_NOFILE};
    use rcore_fs_ramfs::RamFS;
    use zircon_object::task::ROOT_JOB;

    #[test]
    fn running_out_of_descriptors_installs_what_fits_and_truncates() {
        const AF_UNIX: usize = 1;
        const SOCK_STREAM: usize = 1;
        let proc = Process::create_with_fixed_id_ext(
            &ROOT_JOB,
            43_201,
            "emfile",
            LinuxProcess::new(RamFS::new(), 0),
        )
        .unwrap();
        let (ret, flags, ctrl, controllen, sv) = on_a_thread(&proc, |sys| {
            Box::pin(async move {
                let mut own = Syscall {
                    thread: sys.thread,
                    thread_fn: sys.thread_fn,
                    syscall_entry: sys.syscall_entry,
                };
                let mut sv = [0i32; 2];
                let mut extra = [0i32; 2];
                for out in [&mut sv, &mut extra] {
                    own.sys_socketpair(
                        AF_UNIX,
                        SOCK_STREAM,
                        0,
                        UserOutPtr::from(out.as_mut_ptr() as usize),
                    )
                    .unwrap();
                }
                // One cmsg carrying three descriptors.
                let mut cmsg = [0u8; 32];
                cmsg[..8].copy_from_slice(&((CMSG_HDR_LEN + 12) as u64).to_ne_bytes());
                cmsg[8..12].copy_from_slice(&(SOL_SOCKET as i32).to_ne_bytes());
                cmsg[12..16].copy_from_slice(&SCM_RIGHTS.to_ne_bytes());
                for (i, fd) in [extra[0], extra[1], sv[0]].iter().enumerate() {
                    cmsg[16 + i * 4..20 + i * 4].copy_from_slice(&fd.to_ne_bytes());
                }
                let byte = [b'x'];
                let iov = [byte.as_ptr() as usize, 1];
                let hdr = [
                    0,
                    0,
                    iov.as_ptr() as usize,
                    1,
                    cmsg.as_ptr() as usize,
                    CMSG_HDR_LEN + 12,
                    0,
                ];
                let sent = own
                    .sys_sendmsg(sv[0] as usize, UserInPtr::from(hdr.as_ptr() as usize), 0)
                    .await;
                assert_eq!(sent, Ok(1));
                // Room for exactly one more descriptor, by count (the
                // sockets sit at 1000 and up, past the limit set here) and
                // by number (the lowest free one is under it).
                let open = own.linux_process().file_count() as u64;
                let low = own.sys_dup(FileDesc::from(sv[1] as usize)).unwrap();
                own.sys_close(FileDesc::from(low)).unwrap();
                assert!((low as u64) < open);
                own.linux_process()
                    .rlimit(
                        RLIMIT_NOFILE,
                        Some(RLimit {
                            cur: open + 1,
                            max: 4096,
                        }),
                        false,
                    )
                    .unwrap();
                let mut got = [0u8; 1];
                let back = [got.as_mut_ptr() as usize, 1];
                let mut ctrl = [0u8; 64];
                let mut rhdr = [
                    0,
                    0,
                    back.as_ptr() as usize,
                    1,
                    ctrl.as_mut_ptr() as usize,
                    ctrl.len(),
                    0,
                ];
                let ret = own
                    .sys_recvmsg(
                        sv[1] as usize,
                        UserInOutPtr::from(rhdr.as_mut_ptr() as usize),
                        0,
                    )
                    .await;
                (ret, rhdr[6] as i32, ctrl, rhdr[5], sv)
            })
        });
        assert_eq!(ret, Ok(1), "the byte read is the answer, not EMFILE");
        assert_ne!(
            flags & MSG_CTRUNC,
            0,
            "and the descriptors left out are said"
        );
        let cmsg_len = u64::from_ne_bytes(ctrl[..8].try_into().unwrap()) as usize;
        assert_eq!(cmsg_len, CMSG_HDR_LEN + 4, "one descriptor went in");
        assert!(controllen >= cmsg_len);
        // `CMSG_SPACE(sizeof(int))`, the padding of the last message
        // included, as `scm_detach_fds` reports it.
        assert_eq!(
            controllen as usize, 24,
            "msg_controllen is CMSG_SPACE, not CMSG_LEN"
        );
        let fd = i32::from_ne_bytes(ctrl[16..20].try_into().unwrap());
        assert!(fd >= 0 && !sv.contains(&fd), "a new descriptor: {}", fd);
    }
}

#[cfg(test)]
mod message_io_cap_tests {
    //! A message-oriented unix socket takes a whole message as big as the
    //! `SO_SNDBUF` it reports; everything else keeps the 64 KiB gather.

    use super::*;

    fn unix(ty: SocketType) -> Arc<dyn FileLike> {
        let s = UnixSocketState::new();
        s.set_socket_type(ty);
        s
    }

    #[test]
    fn seqpacket_and_dgram_take_what_so_sndbuf_promises() {
        for ty in [SocketType::SOCK_SEQPACKET, SocketType::SOCK_DGRAM] {
            assert_eq!(message_io_cap(&unix(ty)), MEM_DEFAULT);
        }
        // ipc-channel's first fragment: SO_SNDBUF minus its 1 KiB reserve.
        assert!(message_io_cap(&unix(SocketType::SOCK_SEQPACKET)) > 200 * 1024);
    }

    #[test]
    fn a_stream_keeps_the_short_write_cap() {
        assert_eq!(
            message_io_cap(&unix(SocketType::SOCK_STREAM)),
            super::super::SYSCALL_IO_MAX
        );
    }
}

#[cfg(test)]
mod bounded_queue_tests {
    //! Which sockets a blocking `send` has to WAIT on: the ones whose `write`
    //! queues into a bounded buffer and answers `EAGAIN` when it is full.
    //! `send_mode`'s tests pass that answer in as a `bool`, so the question of
    //! which sockets it is true for had nobody asking it: with the two arms
    //! ANDed instead of ORed nothing is bounded at all, and a blocking
    //! `sendto` on a full unix socket goes back to answering `EAGAIN` --
    //! which is the bug this pair was written for.

    use super::*;

    #[test]
    fn a_unix_socket_queues_into_a_bounded_buffer() {
        let unix: Arc<dyn FileLike> = UnixSocketState::new();
        assert!(
            queue_is_bounded(&unix),
            "a unix socket writes into its peer's bounded buffer"
        );
    }
}

#[cfg(test)]
mod sockopt_out_tests {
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
}

#[cfg(test)]
#[allow(unsafe_code)]
mod read_sockaddr_tests {
    //! `move_addr_to_kernel`: copy exactly the `addrlen` the caller declared,
    //! at one-byte alignment, and leave the rest zero. Reading the whole
    //! `SockAddr` union instead had two bugs -- it needed 4-byte alignment,
    //! which a `sockaddr_un` does not have (this is what answered "unable to
    //! connect to X server: Bad address"), and it over-read past a short user
    //! buffer.

    use super::*;

    #[test]
    fn a_null_address_is_efault_only_when_there_is_something_to_copy() {
        // `move_addr_to_kernel`: no length copies nothing, so NULL with 0 is
        // not a fault; the family's own check refuses the empty address
        // (`bind(fd, NULL, 0)` is `EINVAL` on Linux, not a zeroed address).
        let empty = read_sockaddr(0, 0).expect("nothing to copy");
        assert_eq!(sockaddr_to_endpoint(empty, 0).err(), Some(LxError::EINVAL));
        for len in [1usize, 2, size_of::<SockAddr>()] {
            assert_eq!(
                read_sockaddr(0, len).err(),
                Some(LxError::EFAULT),
                "addrlen {}",
                len
            );
        }
        // Longer than a `sockaddr_storage`, or negative as an `int`.
        for len in [129usize, usize::MAX, u32::MAX as usize] {
            assert_eq!(
                read_sockaddr(0, len).err(),
                Some(LxError::EINVAL),
                "addrlen {}",
                len
            );
        }
    }

    #[test]
    fn only_the_bytes_the_caller_declared_are_copied() {
        // A caller that declares two bytes must not have the 106 bytes of
        // path that happen to follow them dragged in as its socket's name.
        let src = [0xAAu8; size_of::<SockAddr>()];
        let sa = read_sockaddr(src.as_ptr() as usize, 2).expect("two bytes are readable");
        let un = unsafe { sa.addr_un };
        assert_eq!(un.sun_family, 0xAAAA);
        assert!(
            un.sun_path.iter().all(|&b| b == 0),
            "the path came from memory the caller never declared"
        );
    }

    #[test]
    fn a_single_declared_byte_is_still_copied() {
        let src = [0x7Fu8; size_of::<SockAddr>()];
        let sa = read_sockaddr(src.as_ptr() as usize, 1).expect("one byte is readable");
        let family = unsafe { sa.family }.to_ne_bytes();
        assert_eq!(family[0], 0x7F, "the one byte declared never arrived");
        assert_eq!(family[1], 0, "a byte the caller did not declare arrived");
    }
}

#[cfg(test)]
mod socket_type_flag_tests {
    //! `socket` and `socketpair` pack SOCK_NONBLOCK/SOCK_CLOEXEC into the
    //! type word. The high bits used to go through `from_bits_truncate`, so a
    //! stray bit was success (or worse, an unrelated `OpenFlags` name).

    use super::*;
    use crate::file::{anon_fd_flags, ANON_CLOEXEC, ANON_NONBLOCK};

    const SOCK_FLAGS: usize = ANON_CLOEXEC | ANON_NONBLOCK;

    #[test]
    fn the_two_known_bits_survive_and_nothing_else() {
        let f = anon_fd_flags(ANON_CLOEXEC | ANON_NONBLOCK, SOCK_FLAGS).unwrap();
        assert!(f.close_on_exec() && f.non_block());
        let none = anon_fd_flags(0, SOCK_FLAGS).unwrap();
        assert!(!none.close_on_exec() && !none.non_block());
    }

    #[test]
    fn a_stray_high_bit_is_einval_not_a_working_socket() {
        // Bit that lands on `OpenFlags::APPEND` if truncated — the silent
        // mis-apply case, not just the silent-ignore case.
        const APPEND: usize = 0o2000;
        assert_eq!(
            anon_fd_flags(APPEND, SOCK_FLAGS),
            Err(LxError::EINVAL),
            "APPEND must not become a socket open flag"
        );
        assert_eq!(
            anon_fd_flags(1usize << 30, SOCK_FLAGS),
            Err(LxError::EINVAL)
        );
        assert_eq!(
            anon_fd_flags(APPEND | ANON_CLOEXEC, SOCK_FLAGS),
            Err(LxError::EINVAL),
            "a valid bit must not hide a stray one"
        );
    }

    #[test]
    fn the_type_nibble_is_stripped_before_the_flag_check() {
        // Callers pass `SOCK_STREAM | SOCK_NONBLOCK`; only the high bits
        // reach `anon_fd_flags`.
        let packed = (SocketType::SOCK_STREAM as usize) | ANON_NONBLOCK;
        let flag_bits = packed & !SOCKET_TYPE_MASK;
        let f = anon_fd_flags(flag_bits, SOCK_FLAGS).unwrap();
        assert!(f.non_block());
        assert!(!f.close_on_exec());
    }

    /// `socket` / `socketpair` on AF_UNIX used to accept every `SocketType`
    /// (or, for socketpair, swallow unknowns as SOCK_STREAM). The three
    /// Linux knows succeed, `SOCK_RAW` is a datagram socket as `unix_create`
    /// makes it, garbage is EINVAL, and named-but-unsupported types are
    /// `ESOCKTNOSUPPORT`.
    #[test]
    fn af_unix_refuses_a_type_that_is_not_a_unix_type() {
        assert_eq!(
            unix_socket_type(SocketType::SOCK_STREAM),
            Ok(SocketType::SOCK_STREAM)
        );
        assert_eq!(
            unix_socket_type(SocketType::SOCK_DGRAM),
            Ok(SocketType::SOCK_DGRAM)
        );
        assert_eq!(
            unix_socket_type(SocketType::SOCK_SEQPACKET),
            Ok(SocketType::SOCK_SEQPACKET)
        );
        assert_eq!(
            unix_socket_type(SocketType::SOCK_RAW),
            Ok(SocketType::SOCK_DGRAM)
        );
        assert_eq!(
            unix_socket_type(SocketType::SOCK_RDM),
            Err(LxError::ESOCKTNOSUPPORT)
        );
        assert_eq!(
            unix_socket_type(SocketType::SOCK_PACKET),
            Err(LxError::ESOCKTNOSUPPORT)
        );
        assert_eq!(unix_socketpair_type(99), Err(LxError::EINVAL));
        assert_eq!(unix_socketpair_type(0), Err(LxError::EINVAL));
        assert_eq!(
            unix_socketpair_type(SocketType::SOCK_STREAM as usize),
            Ok(SocketType::SOCK_STREAM)
        );
    }

    /// `unix_create` only accepts protocol 0 or `PF_UNIX`. Any other value
    /// used to succeed on both `socket` and `socketpair`.
    #[test]
    fn af_unix_refuses_a_protocol_that_is_not_unix() {
        assert_eq!(unix_protocol(0), Ok(()));
        assert_eq!(unix_protocol(Domain::AF_UNIX as usize), Ok(()));
        assert_eq!(unix_protocol(99), Err(LxError::EPROTONOSUPPORT));
        assert_eq!(unix_protocol(6), Err(LxError::EPROTONOSUPPORT)); // IPPROTO_TCP
    }

    /// `socket(AF_INET, SOCK_DGRAM, 99)` used to succeed as UDP because
    /// `Protocol::try_from` failed → `None` matched a "tolerant" arm.
    /// Linux says `EPROTONOSUPPORT`; only 0/`IPPROTO_UDP`/`IPPROTO_ICMP`
    /// are wired for datagram.
    #[test]
    fn an_unknown_inet_dgram_protocol_is_not_silently_udp() {
        assert!(Protocol::try_from(0usize).is_ok()); // IPPROTO_IP → UDP arm
        assert!(Protocol::try_from(17usize).is_ok()); // IPPROTO_UDP
        assert!(Protocol::try_from(1usize).is_ok()); // IPPROTO_ICMP (ping)
        assert!(
            Protocol::try_from(99usize).is_err(),
            "unknown protocol must not become None→UDP; catch-all is EPROTONOSUPPORT"
        );
    }

    /// `getpeername` with no peer must be `ENOTCONN`, not `EINVAL`.
    #[test]
    fn getpeername_without_a_peer_is_enotconn() {
        assert_eq!(peer_endpoint(None).err(), Some(LxError::ENOTCONN));
    }
}

/// The numbers on the wire: the layout of a `struct mmsghdr` and the
/// constants a caller writes into a control message.
///
/// These are the half the tests above cannot reach. Every one of them builds
/// its argument out of the same constant it then compares against, or
/// round-trips the builder against the parser -- which is the strongest test
/// there is of the two agreeing with EACH OTHER, and no test at all of either
/// agreeing with the uapi. Change `SOL_SOCKET_LEVEL` to 2 and the builder
/// writes a 2, the parser looks for a 2, and the whole module above stays
/// green while every real program's control messages stop being seen.
///
/// So the numbers here are written by hand, from the headers, and compared
/// against nothing in this file.
#[cfg(test)]
mod wire_numbers_tests {
    use super::*;
    // The struct-layout tests of `mmsghdr` moved next to its declaration, in
    // `crate::narrow::msghdr`: the stride and the count's offset belong to the
    // ABI table now, and there are two rows of them.

    #[test]
    fn the_control_message_numbers_are_the_ones_the_headers_give() {
        // `<asm-generic/socket.h>` and `<sys/socket.h>`. A control message
        // whose level or type does not match what the peer's libc wrote is
        // simply not seen: `recvmsg` hands back a buffer the caller walks and
        // finds nothing in, with no error anywhere.
        //
        // The header's size is the layout's business and is pinned there, in
        // two rows; what this one is about is the numbers inside it.
        assert_eq!(CMSG_HDR_LEN, size_of::<usize>() + 4 + 4);
        assert_eq!(SOL_SOCKET, 1);
        assert_eq!(SOL_SOCKET_LEVEL, 1, "SOL_SOCKET as cmsg_level");
        assert_eq!(
            SOL_SOCKET as i32, SOL_SOCKET_LEVEL,
            "and they are one level"
        );
        assert_eq!(SCM_RIGHTS, 1);
        assert_eq!(SCM_CREDENTIALS, 2);
        assert_eq!(SO_PASSCRED, 16);
        assert_eq!(SCM_MAX_FD, 253, "SCM_MAX_FD, the kernel's own cap");
    }

    /// The `SOL_SOCKET` options this layer answers by hand, each of which
    /// used to be declared inside `sys_getsockopt` -- where nothing could
    /// name it, and nothing could call the code around it either, since a
    /// `Syscall` needs a live process. `SO_PASSCRED`, pinned just above, is
    /// the only one of the five that had been hoisted out.
    ///
    /// Each number is the one `<asm-generic/socket.h>` gives, written out
    /// here rather than read back out of the tree. A wrong one is not an
    /// error anywhere: the option simply stops being answered, and the
    /// caller gets the `ENOPROTOOPT` that means "this kernel is too old".
    #[test]
    fn the_socket_option_numbers_are_the_ones_asm_generic_socket_h_gives() {
        for (name, actual, expected) in [
            ("SO_TYPE", SO_TYPE, 3),
            ("SO_PASSCRED", SO_PASSCRED, 16),
            ("SO_PEERCRED", SO_PEERCRED, 17),
            ("SO_PEERSEC", SO_PEERSEC, 31),
            ("SO_PEERGROUPS", SO_PEERGROUPS, 59),
        ] {
            assert_eq!(actual, expected, "{}", name);
        }
        // The two that sit next to each other in the header mean opposite
        // things: one is a flag the caller sets on its own socket, the other
        // is the peer's identity it reads back. seatd authorizes a Wayland
        // client on the second, so the two standing in for one another hands
        // an authorization decision the wrong answer.
        assert_ne!(SO_PASSCRED, SO_PEERCRED);
    }

    /// The two options whose `ENOPROTOOPT` is deliberate and quiet. Written
    /// as raw numbers, so that the two swapping with a neighbour is a
    /// failure here and not a rename.
    #[test]
    fn only_the_two_peer_identity_options_are_quiet_about_their_enoprotoopt() {
        assert!(is_peer_identity_optname(31), "SO_PEERSEC");
        assert!(is_peer_identity_optname(59), "SO_PEERGROUPS");
        // Everything else is a real "unsupported optname", worth a warning:
        // including the three this layer DOES answer, which never reach the
        // classifier at all, and the numbers either side of the two.
        for shouted in [0usize, 3, 16, 17, 30, 32, 58, 60, 7, 8] {
            assert!(!is_peer_identity_optname(shouted), "optname {}", shouted);
        }
    }

    /// `net.core.{w,r}mem_default` is a tuning number, not an ABI one, so
    /// what is pinned is its invariant rather than its value: Linux lets a
    /// sysctl move it, and a test on the exact figure would go red on a
    /// legitimate retune.
    ///
    /// Zero is the value that costs. `getsockopt(SO_SNDBUF)` on a unix
    /// socket is answered from here, and Firefox sizes the writes to its own
    /// IPC channels by the answer: a zero would have it write nothing, with
    /// no error anywhere to say why.
    #[test]
    fn the_default_buffer_size_is_a_whole_number_of_pages_and_never_zero() {
        assert!(MEM_DEFAULT > 0, "a zero buffer size is not a buffer size");
        assert_eq!(MEM_DEFAULT % 4096, 0, "a whole number of pages");
        assert!(MEM_DEFAULT >= 4096, "at least one page");
        // It stands in for both directions, so one number has to serve as
        // SO_SNDBUF and as SO_RCVBUF.
        assert_eq!((MEM_DEFAULT, MEM_DEFAULT), (MEM_DEFAULT, MEM_DEFAULT));
    }

    #[test]
    fn the_message_flags_are_the_bits_the_headers_give() {
        // Each of these is read off a `flags` word the caller passed, so a
        // wrong bit is a request honoured as a different one: a `MSG_PEEK`
        // taken for a `MSG_DONTWAIT` consumes the datagram it was asked to
        // leave alone.
        assert_eq!(MSG_PEEK, 0x2);
        assert_eq!(MSG_NOSIGNAL, 0x4000);
        assert_eq!(MSG_DONTWAIT, 0x40);
        assert_eq!(MSG_CMSG_CLOEXEC, 0x4000_0000);
        assert_eq!(MSG_CTRUNC, 0x8, "the one WRITTEN back, into msg_flags");
        // `MSG_NOSIGNAL` and `MSG_CMSG_CLOEXEC` are a factor of 0x10000
        // apart and both end in 0x4000; a digit dropped from the second
        // turns "install these descriptors close-on-exec" into "do not
        // raise SIGPIPE", which is a flag the send path reads.
        assert_ne!(MSG_CMSG_CLOEXEC, MSG_NOSIGNAL);
    }
}

#[cfg(test)]
mod benches {
    //! The socket syscalls' own work: the address a `bind`, `connect` or
    //! `sendto` was handed, the ancillary data `sendmsg` and `recvmsg` walk
    //! and build, and the flag words of `socket`, `socketpair` and the
    //! send path.
    //!
    //! The wire parsing is `smoltcp`'s and has its own benches; what is here
    //! is the boundary, which is where the untrusted bytes are.
    //! `parse_scm_rights_fds` is the one to read: it walks a control buffer
    //! whose every field -- including the step size -- comes from the sending
    //! process, and it comes as a family (1 / 16 / 253 descriptors) so the
    //! slope says what one attached descriptor costs the receiver.
    //!
    //! Every row black-boxes its inputs. Two cycles (~0.6 ns) is `b.iter`'s
    //! own loop; a row there with an opaque input is a real compare and
    //! branch, with a constant input it is a call that was folded away.

    use super::*;
    /// The native row of [`CmsgLayout`], which is the ABI these tests are
    /// about: a 16-byte header aligned to 8. The narrow row has its own
    /// tests, in `crate::narrow::msghdr`.
    const NATIVE: CmsgLayout = crate::narrow::msghdr::NATIVE_CMSG;
    use test::{black_box, Bencher};

    /// A control buffer carrying one `SCM_RIGHTS` message with `n`
    /// descriptors, in the layout a peer's `sendmsg` produces.
    fn rights_buffer(n: usize) -> Vec<u8> {
        let fds: Vec<i32> = (0..n as i32).map(|i| i + 3).collect();
        build_scm_rights_cmsg(NATIVE, &fds)
    }

    /// One descriptor passed over a Unix socket: the per-message cost.
    #[bench]
    fn parse_scm_rights_of_1_fd(b: &mut Bencher) {
        let ctrl = rights_buffer(1);
        b.iter(|| black_box(parse_scm_rights_fds(NATIVE, black_box(&ctrl))));
    }

    /// Sixteen, which is what a compositor or a sandbox launcher hands over
    /// in one message.
    #[bench]
    fn parse_scm_rights_of_16_fds(b: &mut Bencher) {
        let ctrl = rights_buffer(16);
        b.iter(|| black_box(parse_scm_rights_fds(NATIVE, black_box(&ctrl))));
    }

    /// `SCM_MAX_FD`, the most one `sendmsg` may carry. The cap is the reason
    /// this row has a ceiling at all: without it the length came from the
    /// sender.
    #[bench]
    fn parse_scm_rights_of_253_fds(b: &mut Bencher) {
        let ctrl = rights_buffer(253);
        b.iter(|| black_box(parse_scm_rights_fds(NATIVE, black_box(&ctrl))));
    }

    /// A control buffer one descriptor over the cap: `EINVAL`, and the walk
    /// has to get that far to know.
    #[bench]
    fn parse_scm_rights_over_the_cap(b: &mut Bencher) {
        let ctrl = rights_buffer(254);
        b.iter(|| black_box(parse_scm_rights_fds(NATIVE, black_box(&ctrl))));
    }

    /// A buffer whose `cmsg_len` is malformed: the walk stops, which is what
    /// `__cmsg_nxthdr` does, and it must stop rather than spin.
    #[bench]
    fn parse_scm_rights_of_a_malformed_buffer(b: &mut Bencher) {
        let mut ctrl = rights_buffer(4);
        ctrl[..8].copy_from_slice(&u64::MAX.to_ne_bytes());
        b.iter(|| black_box(parse_scm_rights_fds(NATIVE, black_box(&ctrl))));
    }

    /// The other direction: the control buffer `recvmsg` hands back with
    /// sixteen descriptors and the sender's credentials, which is two
    /// messages and the padding between them.
    #[bench]
    fn build_recv_cmsgs_of_16_fds_and_creds(b: &mut Bencher) {
        let fds: Vec<i32> = (3..19).collect();
        let creds = ucred_of(4242);
        b.iter(|| {
            black_box(build_recv_cmsgs(
                NATIVE,
                black_box(&fds),
                black_box(Some(&creds)),
            ))
        });
    }

    /// Credentials alone, which is what `SO_PASSCRED` costs per message
    /// received -- and chromium's zygote reads one per child.
    #[bench]
    fn build_recv_cmsgs_of_creds_only(b: &mut Bencher) {
        let creds = ucred_of(4242);
        b.iter(|| {
            black_box(build_recv_cmsgs(
                NATIVE,
                black_box(&[]),
                black_box(Some(&creds)),
            ))
        })
    }

    /// `struct ucred` for `SO_PEERCRED`, which looks the process up.
    #[bench]
    fn peercred_bytes_of_a_dead_peer(b: &mut Bencher) {
        b.iter(|| black_box(peercred_bytes(black_box(None))));
    }

    /// `CMSG_ALIGN`, which every step of both walks goes through.
    #[bench]
    fn cmsg_alignment(b: &mut Bencher) {
        b.iter(|| black_box(NATIVE.align_up(black_box(20))));
    }

    /// `getsockopt`'s value-result `optlen`, which is what stopped a 12-byte
    /// `ucred` from being written into a 4-byte buffer.
    #[bench]
    fn sockopt_out_length(b: &mut Bencher) {
        b.iter(|| black_box(sockopt_out_len(black_box(4), black_box(12))));
    }

    /// Whether a `send` on this socket may block, from the call's flags, the
    /// descriptor's and whether the queue has a bound at all.
    #[bench]
    fn send_mode_decision(b: &mut Bencher) {
        b.iter(|| black_box(send_mode(black_box(0), black_box(false), black_box(true))));
    }

    /// `MSG_CMSG_CLOEXEC` on a received descriptor.
    #[bench]
    fn scm_rights_cloexec_flag(b: &mut Bencher) {
        b.iter(|| black_box(scm_rights_cloexec(black_box(0x4000_0000))));
    }

    /// `socket(AF_UNIX, type, 0)`: the type word, where the two flag bits
    /// ride along with the kind.
    #[bench]
    fn unix_socket_type_arg(b: &mut Bencher) {
        b.iter(|| black_box(unix_socketpair_type(black_box(1))));
    }

    /// And its `protocol`, which must be 0 or `PF_UNIX`.
    #[bench]
    fn unix_protocol_arg(b: &mut Bencher) {
        b.iter(|| black_box(unix_protocol(black_box(0))));
    }
}

#[cfg(test)]
mod control_and_batch_bounds_tests {
    use super::*;
    /// The native row of [`CmsgLayout`], which is the ABI these tests are
    /// about: a 16-byte header aligned to 8. The narrow row has its own
    /// tests, in `crate::narrow::msghdr`.
    const NATIVE: CmsgLayout = crate::narrow::msghdr::NATIVE_CMSG;

    /// A control buffer too short to hold one header carries no message, and
    /// is ignored rather than refused.
    ///
    /// That is what Linux does, and a caller that zeroes a `struct msghdr`,
    /// sets only `msg_control` and leaves `msg_controllen` at 0 depends on it:
    /// refusing would break every ordinary `sendmsg` written that way. The
    /// floor is `sizeof(struct cmsghdr)`, which is the whole of a control
    /// message that has no payload.
    #[test]
    fn a_control_buffer_shorter_than_one_header_is_ignored_and_not_refused() {
        // A null pointer with no length is no control data; with a length,
        // Linux copies from it and faults.
        assert_eq!(scm_control_action(NATIVE, true, 0), Ok(false));
        assert_eq!(scm_control_action(NATIVE, true, 4096), Err(LxError::EFAULT));
        // A buffer too short to hold `struct cmsghdr`.
        assert_eq!(scm_control_action(NATIVE, false, 0), Ok(false));
        assert_eq!(scm_control_action(NATIVE, false, 8), Ok(false));
        assert_eq!(
            scm_control_action(NATIVE, false, CMSG_HDR_LEN - 1),
            Ok(false)
        );
        // Exactly one header is a message, payload or no payload.
        assert_eq!(scm_control_action(NATIVE, false, CMSG_HDR_LEN), Ok(true));
        assert_eq!(
            scm_control_action(NATIVE, false, CMSG_HDR_LEN + 1),
            Ok(true)
        );
    }

    /// The floor is the header length and not a number that happens to match
    /// it.
    ///
    /// It used to be a bare `16` inside `sendmsg_hdr`, three hundred lines
    /// from the `CMSG_HDR_LEN` it is a copy of. The day the ABI moves, one of
    /// the two moves.
    #[test]
    fn the_floor_is_the_header_length_itself() {
        // The relation, which holds on any target: the native header is a
        // `size_t` and two `int`. The 16 below is that relation's value where
        // this kernel is built for a 64-bit target, and nowhere else --- on a
        // 32-bit target the NATIVE header IS 12, which is the whole reason
        // this layout has two rows. Pinning the 16 unconditionally used to be
        // right when `CMSG_HDR_LEN` was a literal; now that it is derived it
        // would be a claim about the host, which Copilot caught.
        assert_eq!(CMSG_HDR_LEN, size_of::<usize>() + 4 + 4);
        #[cfg(target_pointer_width = "64")]
        assert_eq!(CMSG_HDR_LEN, 16, "sizeof(struct cmsghdr) on a 64-bit ABI");
        assert_eq!(scm_control_action(NATIVE, false, CMSG_HDR_LEN), Ok(true));
        assert_eq!(
            scm_control_action(NATIVE, false, CMSG_HDR_LEN - 1),
            Ok(false)
        );
    }

    /// The largest control buffer this kernel will read is 64 KiB.
    ///
    /// `msg_controllen` is entirely the caller's and it sizes a `read_array`,
    /// so the ceiling is what stands between one `sendmsg` and a multi-gigabyte
    /// allocation -- which is an abort, not an error. Linux bounds the same
    /// thing by `optmem_max`, whose default is this number.
    #[test]
    fn the_biggest_control_buffer_the_kernel_will_read_is_sixty_four_kib() {
        assert_eq!(CONTROL_MAX, 64 * 1024, "the optmem_max default");
        assert_eq!(scm_control_action(NATIVE, false, 64 * 1024), Ok(true));
        assert_eq!(
            scm_control_action(NATIVE, false, 64 * 1024 + 1),
            Err(LxError::ENOBUFS)
        );
        assert_eq!(
            scm_control_action(NATIVE, false, usize::MAX),
            Err(LxError::ENOBUFS)
        );
        // The ceiling has to clear the floor, or no control message could ever
        // pass at all.
        assert!(CONTROL_MAX > CMSG_HDR_LEN);
    }

    /// The ceiling is answered before the pointer, as `____sys_sendmsg`
    /// allocates before it copies: a NULL `msg_control` with a length past
    /// it is `ENOBUFS`, and with a length under it `EFAULT`.
    #[test]
    fn the_ceiling_is_answered_before_a_null_pointer() {
        assert_eq!(
            scm_control_action(NATIVE, true, usize::MAX),
            Err(LxError::ENOBUFS)
        );
        assert_eq!(
            scm_control_action(NATIVE, true, CONTROL_MAX + 1),
            Err(LxError::ENOBUFS)
        );
        assert_eq!(
            scm_control_action(NATIVE, true, CMSG_HDR_LEN),
            Err(LxError::EFAULT)
        );
    }

    /// One batch call walks at most 64 entries, whatever `vlen` says.
    ///
    /// `vlen` is the caller's, and it is the bound of a loop that reads user
    /// memory and sends on a socket on every turn: unclamped, `sendmmsg` with
    /// `vlen` of `usize::MAX` is a call that never comes back. Clamping rather
    /// than refusing is `sendmmsg(2)`'s own answer -- the call reports how many
    /// it sent and a caller with more to send calls again -- so the number is
    /// invisible to a correct caller and load-bearing for a hostile one.
    #[test]
    fn a_batch_call_walks_at_most_sixty_four_entries() {
        assert_eq!(mmsg_batch(0), 0);
        assert_eq!(mmsg_batch(1), 1);
        assert_eq!(mmsg_batch(63), 63);
        assert_eq!(mmsg_batch(64), 64, "the whole batch, not half of it");
        assert_eq!(mmsg_batch(65), 64);
        assert_eq!(mmsg_batch(usize::MAX), 64);
        // Bounded, and still making progress: a clamp of 0 would turn every
        // `sendmmsg` into `Ok(0)` and a caller looping until it had sent them
        // all into a caller looping forever.
        assert!(mmsg_batch(usize::MAX) > 0);
    }

    /// The walk the clamp allows stays inside an address.
    ///
    /// Both batch calls index with `base + i * stride`, so the clamp and the
    /// stride together are what keeps that arithmetic from wrapping. The
    /// native stride is the larger of the two, so it is the one to check.
    #[test]
    fn the_whole_batch_fits_in_an_address() {
        let stride = crate::narrow::msghdr::NATIVE_MMSG.stride;
        assert!(MMSG_MAX.checked_mul(stride).is_some());
        assert_eq!(MMSG_MAX * stride, 4096, "one page of entries");
    }
}

/// `net.core.somaxconn`: the most a `listen(2)` backlog is taken as.
const SOMAXCONN: u32 = 4096;
