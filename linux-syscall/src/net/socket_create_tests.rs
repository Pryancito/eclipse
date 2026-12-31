//! What `socket(2)` and `socketpair(2)` answer for a type or a family they
//! do not serve, as `__sock_create`, `unix_create`, `inet_create` and
//! `__sys_socketpair` answer it.

use super::*;
use crate::on_a_thread::on_a_thread;
use alloc::boxed::Box;
use rcore_fs_ramfs::RamFS;
use zircon_object::task::ROOT_JOB;

const AF_UNIX: usize = 1;
const AF_INET: usize = 2;
const AF_INET6: usize = 10;
/// A family number Linux has (`AF_APPLETALK`) that this kernel does not.
const AF_APPLETALK: usize = 5;
const SOCK_STREAM: usize = 1;
const SOCK_DGRAM: usize = 2;
const SOCK_RAW: usize = 3;
const SOCK_RDM: usize = 4;
const SOCK_SEQPACKET: usize = 5;
/// Past `SOCK_MAX`.
const NOT_A_TYPE: usize = 99;

fn a_process(pid: KoID) -> Arc<Process> {
    Process::create_with_fixed_id_ext(
        &ROOT_JOB,
        pid,
        "sockets",
        LinuxProcess::new(RamFS::new(), 0),
    )
    .unwrap()
}

fn own<'a>(sys: &Syscall<'a>) -> Syscall<'a> {
    Syscall {
        thread: sys.thread,
        thread_fn: sys.thread_fn,
        syscall_entry: sys.syscall_entry,
    }
}

#[test]
fn a_unix_raw_socket_is_a_datagram_socket_and_an_unknown_type_esocktnosupport() {
    let proc = a_process(43_110);
    on_a_thread(&proc, |sys| {
        Box::pin(async move {
            let mut s = own(sys);
            assert!(
                s.sys_socket(AF_UNIX, SOCK_RAW, 0).is_ok(),
                "unix_create takes SOCK_RAW"
            );
            assert_eq!(
                s.sys_socket(AF_UNIX, SOCK_RDM, 0),
                Err(LxError::ESOCKTNOSUPPORT)
            );
            assert_eq!(s.sys_socket(AF_UNIX, NOT_A_TYPE, 0), Err(LxError::EINVAL));
            assert_eq!(
                s.sys_socket(AF_INET, SOCK_SEQPACKET, 0),
                Err(LxError::ESOCKTNOSUPPORT)
            );
            assert_eq!(
                s.sys_socket(AF_INET6, SOCK_RDM, 0),
                Err(LxError::ESOCKTNOSUPPORT)
            );
        })
    });
}

#[test]
fn socketpair_of_a_family_without_one_is_eopnotsupp() {
    let proc = a_process(43_111);
    on_a_thread(&proc, |sys| {
        Box::pin(async move {
            let mut s = own(sys);
            let mut sv = [-1i32; 2];
            let addr = sv.as_mut_ptr() as usize;
            let at = || UserOutPtr::<i32>::from(addr);
            assert_eq!(
                s.sys_socketpair(AF_INET, SOCK_STREAM, 0, at()),
                Err(LxError::EOPNOTSUPP)
            );
            assert_eq!(
                s.sys_socketpair(AF_INET6, SOCK_DGRAM, 0, at()),
                Err(LxError::EOPNOTSUPP)
            );
            assert_eq!(
                s.sys_socketpair(AF_APPLETALK, SOCK_DGRAM, 0, at()),
                Err(LxError::EAFNOSUPPORT)
            );
            assert_eq!(
                s.sys_socketpair(AF_INET, NOT_A_TYPE, 0, at()),
                Err(LxError::EINVAL)
            );
            // What `inet_create` refuses comes first (LTP socketpair01).
            assert_eq!(
                s.sys_socketpair(AF_INET, SOCK_DGRAM, 6, at()),
                Err(LxError::EPROTONOSUPPORT)
            );
            assert_eq!(s.sys_socketpair(AF_UNIX, SOCK_RAW, 0, at()), Ok(0));
        })
    });
}

/// A `sockaddr_un` for `path`, and the length to pass with it.
fn sockaddr_un(path: &str) -> ([u8; 110], usize) {
    let mut sa = [0u8; 110];
    sa[..2].copy_from_slice(&(AF_UNIX as u16).to_ne_bytes());
    sa[2..2 + path.len()].copy_from_slice(path.as_bytes());
    (sa, 2 + path.len() + 1)
}

/// `connect(2)` of a unix datagram socket to a bound, non-listening one
/// names its destination (`unix_dgram_connect`); a stream connecting to
/// that address is `EPROTOTYPE` (`unix_find_other` matches the type).
#[test]
fn a_datagram_connect_reaches_a_bound_socket_and_a_stream_is_eprototype() {
    let proc = a_process(43_112);
    on_a_thread(&proc, |sys| {
        Box::pin(async move {
            let mut s = own(sys);
            let (sa, len) = sockaddr_un("/run/socket-create-dgram");
            let addr = sa.as_ptr() as usize;
            let rx = s.sys_socket(AF_UNIX, SOCK_DGRAM, 0).unwrap();
            assert_eq!(s.sys_bind(rx, addr.into(), len).await, Ok(0));
            let tx = s.sys_socket(AF_UNIX, SOCK_DGRAM, 0).unwrap();
            assert_eq!(s.sys_connect(tx, addr.into(), len).await, Ok(0));
            let stream = s.sys_socket(AF_UNIX, SOCK_STREAM, 0).unwrap();
            assert_eq!(
                s.sys_connect(stream, addr.into(), len).await,
                Err(LxError::EPROTOTYPE)
            );
        })
    });
}

/// `getsockopt(2)` in `__sys_getsockopt`'s order: the fd first, then
/// `optlen`, and a NULL `optval` is only a fault when something would be
/// copied into it.
#[test]
fn getsockopt_checks_the_fd_then_optlen_and_null_optval_is_a_copy_fault() {
    let proc = a_process(43_113);
    on_a_thread(&proc, |sys| {
        Box::pin(async move {
            let mut s = own(sys);
            const SOL_SOCKET: usize = 1;
            const SO_TYPE: usize = 3;
            const SOL_PACKET: usize = 263;
            let fd = s.sys_socket(AF_UNIX, SOCK_STREAM, 0).unwrap();
            let mut len = [4u32];
            let len_at = len.as_mut_ptr() as usize;
            let mut val = [0u32];
            let val_at = val.as_mut_ptr() as usize;
            // An unknown level on a closed fd is about the fd.
            assert_eq!(
                s.sys_getsockopt(
                    999,
                    SOL_PACKET,
                    1,
                    val_at.into(),
                    UserInOutPtr::<u32>::from(len_at)
                ),
                Err(LxError::EBADF)
            );
            // An AF_UNIX socket has no `ops->getsockopt`, so every level but
            // SOL_SOCKET is `-EOPNOTSUPP` (`do_sock_getsockopt`), and an
            // AF_INET one hands a level it does not keep to
            // `do_ip_getsockopt`, which is `-EOPNOTSUPP` for
            // `level != SOL_IP`. Only AF_INET6 (`ipv6_getsockopt`) and
            // netlink/AF_PACKET say `ENOPROTOOPT` for a foreign level.
            assert_eq!(
                s.sys_getsockopt(
                    fd,
                    SOL_PACKET,
                    1,
                    val_at.into(),
                    UserInOutPtr::<u32>::from(len_at)
                ),
                Err(LxError::EOPNOTSUPP)
            );
            for (domain, want) in [
                (AF_INET, LxError::EOPNOTSUPP),
                (AF_INET6, LxError::ENOPROTOOPT),
            ] {
                let inet = s.sys_socket(domain, SOCK_STREAM, 0).unwrap();
                assert_eq!(
                    s.sys_getsockopt(
                        inet,
                        SOL_PACKET,
                        1,
                        val_at.into(),
                        UserInOutPtr::<u32>::from(len_at)
                    ),
                    Err(want),
                    "{domain}"
                );
            }
            // NULL with room to copy into is EFAULT; with none it is fine.
            assert_eq!(
                s.sys_getsockopt(
                    fd,
                    SOL_SOCKET,
                    SO_TYPE,
                    0.into(),
                    UserInOutPtr::<u32>::from(len_at)
                ),
                Err(LxError::EFAULT)
            );
            let mut zero = [0u32];
            let zero_at = zero.as_mut_ptr() as usize;
            assert_eq!(
                s.sys_getsockopt(
                    fd,
                    SOL_SOCKET,
                    SO_TYPE,
                    0.into(),
                    UserInOutPtr::<u32>::from(zero_at)
                ),
                Ok(0)
            );
            // A negative optlen is EINVAL.
            let mut neg = [u32::MAX];
            let neg_at = neg.as_mut_ptr() as usize;
            assert_eq!(
                s.sys_getsockopt(
                    fd,
                    SOL_SOCKET,
                    SO_TYPE,
                    val_at.into(),
                    UserInOutPtr::<u32>::from(neg_at)
                ),
                Err(LxError::EINVAL)
            );
        })
    });
}

/// `recvmmsg(2)` stops waiting after the first datagram only under
/// `MSG_WAITFORONE`, and a timeout is checked like `do_recvmmsg` checks it:
/// a bad one is `EINVAL` before the fd, and what was left is written back.
#[test]
fn recvmmsg_waits_for_one_only_when_asked_and_takes_a_timeout() {
    let proc = a_process(43_114);
    on_a_thread(&proc, |sys| {
        Box::pin(async move {
            let mut s = own(sys);
            const MSG_WAITFORONE: usize = 0x1_0000;
            let mut sv = [-1i32; 2];
            let sv_at = sv.as_mut_ptr() as usize;
            assert_eq!(
                s.sys_socketpair(AF_UNIX, SOCK_DGRAM, 0, sv_at.into()),
                Ok(0)
            );
            let (a, b) = (sv[0] as usize, sv[1] as usize);
            let msg = *b"uno";
            let msg_at = msg.as_ptr() as usize;
            assert_eq!(s.sys_write(b.into(), msg_at.into(), 3).await, Ok(3));
            // Two `mmsghdr`s of 64 bytes, each with one 16-byte iovec.
            let mut bufs = [[0u8; 16]; 2];
            let mut iovs = [[0u64; 2]; 2];
            let mut hdrs = [[0u64; 8]; 2];
            for i in 0..2 {
                iovs[i] = [bufs[i].as_mut_ptr() as u64, 16];
                hdrs[i][2] = iovs[i].as_ptr() as u64;
                hdrs[i][3] = 1;
            }
            let hdrs_at = hdrs.as_mut_ptr() as usize;
            // A timeout with a bad tv_nsec, on a closed fd: the timeout first.
            let mut bad = [0u64, 1_000_000_000];
            let bad_at = bad.as_mut_ptr() as usize;
            assert_eq!(
                s.sys_recvmmsg(999, hdrs_at.into(), 2, 0, bad_at.into())
                    .await,
                Err(LxError::EINVAL)
            );
            let mut ts = [5u64, 0];
            let ts_at = ts.as_mut_ptr() as usize;
            assert_eq!(
                s.sys_recvmmsg(a, hdrs_at.into(), 2, MSG_WAITFORONE, ts_at.into())
                    .await,
                Ok(1)
            );
            assert_eq!(&bufs[0][..3], b"uno");
            assert_eq!(hdrs[0][7] as u32, 3, "msg_len");
            assert!(ts[0] <= 5, "what was left is written back");
        })
    });
}

/// The fd is looked at before the address (`__sys_connect`,
/// `__sys_bind`, `__sys_sendmmsg`), an address longer than a
/// `sockaddr_storage` is `EINVAL`, and `AF_UNSPEC` dissolves a datagram
/// socket's destination while a stream refuses it.
#[test]
fn the_fd_comes_before_the_address_and_af_unspec_disconnects_a_datagram() {
    let proc = a_process(43_115);
    on_a_thread(&proc, |sys| {
        Box::pin(async move {
            let mut s = own(sys);
            let (sa, len) = sockaddr_un("/run/socket-create-unspec");
            let addr = sa.as_ptr() as usize;
            // A bad fd and an address that is not even readable: EBADF.
            assert_eq!(
                s.sys_connect(999, 0x11.into(), len).await,
                Err(LxError::EBADF)
            );
            assert_eq!(s.sys_bind(999, 0x11.into(), len).await, Err(LxError::EBADF));
            assert_eq!(
                s.sys_sendmmsg(999, 0.into(), 0, 0).await,
                Err(LxError::EBADF)
            );
            let rx = s.sys_socket(AF_UNIX, SOCK_DGRAM, 0).unwrap();
            assert_eq!(s.sys_bind(rx, addr.into(), 200).await, Err(LxError::EINVAL));
            assert_eq!(s.sys_bind(rx, addr.into(), len).await, Ok(0));
            let tx = s.sys_socket(AF_UNIX, SOCK_DGRAM, 0).unwrap();
            assert_eq!(s.sys_connect(tx, addr.into(), len).await, Ok(0));
            let unspec = [0u8; 16];
            let unspec_at = unspec.as_ptr() as usize;
            assert_eq!(s.sys_connect(tx, unspec_at.into(), 16).await, Ok(0));
            let msg = *b"x";
            let msg_at = msg.as_ptr() as usize;
            assert_eq!(
                s.sys_write(tx.into(), msg_at.into(), 1).await,
                Err(LxError::ENOTCONN)
            );
            let stream = s.sys_socket(AF_UNIX, SOCK_STREAM, 0).unwrap();
            assert_eq!(
                s.sys_connect(stream, unspec_at.into(), 16).await,
                Err(LxError::EINVAL)
            );
        })
    });
}

// What root of a user namespace may do to the network namespace it made,
// as LTP's `tst_setup_netns` does before bind06, sendmsg03, sendto03 and
// setsockopt05-09: `unshare(CLONE_NEWUSER | CLONE_NEWNET)` as an ordinary
// user, then raw sockets and `SIOCSIF*` on its own `lo`. Linux asks
// `ns_capable(net->user_ns, CAP_NET_RAW)` in `inet_create` and
// `packet_create`, and `CAP_NET_ADMIN` the same way in `dev_ioctl`; the
// same user without a namespace of its own is refused both.

const AF_NETLINK: usize = 16;
const AF_PACKET: usize = 17;
const IPPROTO_ICMP: usize = 1;
const NETLINK_ROUTE: usize = 0;
const ETH_P_ALL_BE: usize = 0x0300;
const CLONE_NEWUSER: usize = 0x1000_0000;
const CLONE_NEWNET: usize = 0x4000_0000;
const SIOCGIFFLAGS: usize = 0x8913;
const SIOCSIFFLAGS: usize = 0x8914;
const SIOCGIFMTU: usize = 0x8921;
const SIOCSIFMTU: usize = 0x8922;
const IFF_UP: u16 = 1;

/// An `ifreq` for `lo` with `value` in its first union bytes (`ifr_flags`
/// or `ifr_mtu`).
fn lo_ifreq(value: &[u8]) -> [u8; 40] {
    let mut ifr = [0u8; 40];
    ifr[..2].copy_from_slice(b"lo");
    ifr[16..16 + value.len()].copy_from_slice(value);
    ifr
}

/// A `lo` in the machine's device list, as every boot has one, for as
/// long as the guard lives (the test binary has no cards of its own).
struct Lo(Option<zcore_drivers::Device>);

impl Lo {
    fn plug() -> Self {
        let has = kernel_hal::net::get_net_device()
            .iter()
            .any(|i| i.get_ifname() == "lo");
        if has {
            return Lo(None);
        }
        let dev = zcore_drivers::Device::Net(Arc::new(zcore_drivers::net::ShownLoopback::new()));
        kernel_hal::drivers::add_device_hosted(dev.clone());
        Lo(Some(dev))
    }
}

impl Drop for Lo {
    fn drop(&mut self) {
        if let Some(dev) = self.0.take() {
            kernel_hal::drivers::remove_device_hosted(&dev);
        }
    }
}

/// An ordinary user (uid 1000, no capabilities).
fn drop_to_user(sys: &Syscall<'_>) {
    let lp = sys.linux_process();
    lp.set_resgid(1000, 1000, 1000).unwrap();
    lp.set_resuid(1000, 1000, 1000).unwrap();
}

/// A raw socket of an ordinary user is refused in the machine's network
/// namespace and made in one of its own user namespace.
#[test]
fn root_of_a_user_namespace_makes_raw_sockets_in_its_own_network_namespace() {
    let proc = a_process(52_401);
    let steps = on_a_thread(&proc, |sys| {
        Box::pin(async move {
            let mut s = own(sys);
            drop_to_user(&s);
            let mut steps: Vec<(&'static str, SysResult)> = Vec::new();
            steps.push(("raw icmp", s.sys_socket(AF_INET, SOCK_RAW, IPPROTO_ICMP)));
            steps.push(("packet", s.sys_socket(AF_PACKET, SOCK_RAW, ETH_P_ALL_BE)));
            steps.push(("unshare", s.sys_unshare(CLONE_NEWUSER | CLONE_NEWNET)));
            steps.push((
                "raw icmp in ns",
                s.sys_socket(AF_INET, SOCK_RAW, IPPROTO_ICMP),
            ));
            steps.push((
                "packet in ns",
                s.sys_socket(AF_PACKET, SOCK_RAW, ETH_P_ALL_BE),
            ));
            steps
        })
    });
    assert_eq!(steps[0], ("raw icmp", Err(LxError::EPERM)), "{:?}", steps);
    assert_eq!(steps[1], ("packet", Err(LxError::EPERM)), "{:?}", steps);
    assert_eq!(steps[2], ("unshare", Ok(0)), "{:?}", steps);
    assert!(
        steps[3].1.is_ok(),
        "inet_create asks over the netns: {:?}",
        steps
    );
    assert!(
        steps[4].1.is_ok(),
        "packet_create asks over the netns: {:?}",
        steps
    );
}

/// `SIOCSIFFLAGS` and `SIOCSIFMTU` on the `lo` of a network namespace its
/// user namespace made: refused outside it, done inside, and read back by
/// `SIOCGIFFLAGS` and `SIOCGIFMTU`. Its `lo` starts down, at 64 KiB.
#[test]
fn root_of_a_user_namespace_brings_its_lo_up_and_sets_its_mtu() {
    let _lo = Lo::plug();
    let proc = a_process(52_402);
    let (outside, inside) = on_a_thread(&proc, |sys| {
        Box::pin(async move {
            let mut s = own(sys);
            drop_to_user(&s);
            let fd = s.sys_socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE).unwrap();
            let up = lo_ifreq(&IFF_UP.to_ne_bytes());
            let outside = (
                s.sys_ioctl(fd.into(), SIOCSIFFLAGS, up.as_ptr() as usize, 0, 0)
                    .await,
                s.sys_ioctl(
                    fd.into(),
                    SIOCSIFMTU,
                    lo_ifreq(&1280i32.to_ne_bytes()).as_ptr() as usize,
                    0,
                    0,
                )
                .await,
            );
            s.sys_unshare(CLONE_NEWUSER | CLONE_NEWNET).unwrap();
            let fd = s.sys_socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE).unwrap();
            let mut flags_before = lo_ifreq(&[]);
            let at = flags_before.as_mut_ptr() as usize;
            s.sys_ioctl(fd.into(), SIOCGIFFLAGS, at, 0, 0)
                .await
                .unwrap();
            let mut mtu_before = lo_ifreq(&[]);
            let at = mtu_before.as_mut_ptr() as usize;
            s.sys_ioctl(fd.into(), SIOCGIFMTU, at, 0, 0).await.unwrap();
            let set_up = s
                .sys_ioctl(fd.into(), SIOCSIFFLAGS, up.as_ptr() as usize, 0, 0)
                .await;
            let mtu = lo_ifreq(&1280i32.to_ne_bytes());
            let set_mtu = s
                .sys_ioctl(fd.into(), SIOCSIFMTU, mtu.as_ptr() as usize, 0, 0)
                .await;
            let negative = lo_ifreq(&(-1i32).to_ne_bytes());
            let set_negative = s
                .sys_ioctl(fd.into(), SIOCSIFMTU, negative.as_ptr() as usize, 0, 0)
                .await;
            let mut flags_after = lo_ifreq(&[]);
            let at = flags_after.as_mut_ptr() as usize;
            s.sys_ioctl(fd.into(), SIOCGIFFLAGS, at, 0, 0)
                .await
                .unwrap();
            let mut mtu_after = lo_ifreq(&[]);
            let at = mtu_after.as_mut_ptr() as usize;
            s.sys_ioctl(fd.into(), SIOCGIFMTU, at, 0, 0).await.unwrap();
            let word = |ifr: [u8; 40]| i32::from_ne_bytes(ifr[16..20].try_into().unwrap());
            let flags = |ifr: [u8; 40]| u16::from_ne_bytes([ifr[16], ifr[17]]);
            (
                outside,
                (
                    flags(flags_before) & IFF_UP,
                    word(mtu_before),
                    set_up,
                    set_mtu,
                    set_negative,
                    flags(flags_after) & IFF_UP,
                    word(mtu_after),
                ),
            )
        })
    });
    assert_eq!(outside, (Err(LxError::EPERM), Err(LxError::EPERM)));
    let (up_before, mtu_before, set_up, set_mtu, set_negative, up_after, mtu_after) = inside;
    assert_eq!(up_before, 0, "a new namespace's lo starts down");
    assert_eq!(mtu_before, 64 * 1024, "gen_lo_setup's MTU");
    assert_eq!(set_up, Ok(0), "dev_ioctl asks CAP_NET_ADMIN over the netns");
    assert_eq!(set_mtu, Ok(0));
    assert_eq!(set_negative, Err(LxError::EINVAL));
    assert_eq!(up_after, IFF_UP);
    assert_eq!(mtu_after, 1280);
}

/// Every option of every socket, with lengths and bytes nobody should send.
mod sockopt_sweep;

/// Three descriptors received into every control room from 0 to 48 bytes.
mod cmsg_room_sweep;
