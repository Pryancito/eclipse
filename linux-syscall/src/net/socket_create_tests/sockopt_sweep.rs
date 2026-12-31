//! Every option number of every level, on every kind of socket, with
//! lengths and bytes no program should send: `setsockopt` and
//! `getsockopt` answer an error or take it, and never bring the kernel
//! down. Linux copies `optlen` bytes and checks what it reads; a handler
//! here that indexes the bytes it was given as if they were as long as
//! the option is a panic in the kernel (`ETHTOOL_SFEATURES` was one).

use super::*;
use alloc::vec::Vec;

/// The kinds of socket a program can make here, by `socket(2)`'s triple.
const KINDS: &[(usize, usize, usize)] = &[
    (1, 1, 0),      // AF_UNIX stream
    (1, 2, 0),      // AF_UNIX datagram
    (1, 5, 0),      // AF_UNIX seqpacket
    (2, 1, 0),      // TCP
    (2, 2, 0),      // UDP
    (2, 2, 1),      // ICMP ping
    (2, 3, 1),      // raw ICMP
    (2, 3, 255),    // raw IP
    (10, 1, 0),     // TCP over IPv6
    (10, 2, 0),     // UDP over IPv6
    (10, 3, 58),    // raw ICMPv6
    (16, 3, 0),     // NETLINK_ROUTE
    (16, 3, 15),    // NETLINK_KOBJECT_UEVENT
    (16, 3, 16),    // NETLINK_GENERIC
    (17, 3, 0x300), // AF_PACKET raw
    (17, 2, 0x300), // AF_PACKET datagram
    (21, 5, 0),     // AF_RDS
];

/// IP, SOL_SOCKET, TCP, UDP, IPv6, ICMPv6, RAW, PACKET, NETLINK, and one
/// nobody has.
const LEVELS: &[usize] = &[0, 1, 6, 17, 41, 58, 255, 263, 270, 276, 999];

const LENGTHS: &[usize] = &[0, 1, 2, 3, 4, 5, 7, 8, 12, 15, 16, 24, 31, 64, 300];

#[test]
fn no_option_of_any_socket_brings_the_kernel_down() {
    let proc = a_process(52_421);
    let tried = on_a_thread(&proc, |sys| {
        Box::pin(async move {
            let mut s = own(sys);
            let mut tried = 0usize;
            let mut made = Vec::new();
            let mut negative_ok = Vec::new();
            for &(domain, kind, protocol) in KINDS {
                let fd = match s.sys_socket(domain, kind | 0o4000, protocol) {
                    Ok(fd) => fd,
                    Err(_) => continue,
                };
                made.push((domain, kind, protocol));
                for &level in LEVELS {
                    for opt in 0..=100usize {
                        for &len in LENGTHS {
                            for fill in [0x00u8, 0xff, 0x7f] {
                                let mut val = alloc::vec![fill; len.max(1)];
                                let _ = s.sys_setsockopt(
                                    fd,
                                    level,
                                    opt,
                                    (val.as_mut_ptr() as usize).into(),
                                    len,
                                );
                                tried += 1;
                            }
                            let mut out = alloc::vec![0x5au8; 512];
                            let mut olen = len as u32;
                            let _ = s.sys_getsockopt(
                                fd,
                                level,
                                opt,
                                (out.as_mut_ptr() as usize).into(),
                                UserInOutPtr::<u32>::from(&mut olen as *mut u32 as usize),
                            );
                            assert!(
                                olen as usize <= len.max(out.len()),
                                "getsockopt({},{},{}) {}/{} said {} of {}",
                                domain,
                                kind,
                                protocol,
                                level,
                                opt,
                                olen,
                                len
                            );
                        }
                    }
                }
                // A negative length (`int optlen` < 0) is `EINVAL`, never an
                // answer that believes it.
                for &level in LEVELS {
                    for opt in 0..=100usize {
                        let mut out = alloc::vec![0x5au8; 512];
                        let mut olen = 0x8000_0000u32;
                        let r = s.sys_getsockopt(
                            fd,
                            level,
                            opt,
                            (out.as_mut_ptr() as usize).into(),
                            UserInOutPtr::<u32>::from(&mut olen as *mut u32 as usize),
                        );
                        if r.is_ok() {
                            negative_ok.push((domain, kind, protocol, level, opt));
                        }
                    }
                }
                let _ = s.sys_close(fd.into());
            }
            (tried, made, negative_ok)
        })
    });
    assert_eq!(tried.2, [], "a negative getsockopt length was believed");
    assert!(tried.0 > 0);
    assert!(tried.1.len() >= 5, "made: {:?}", tried.1);
}
