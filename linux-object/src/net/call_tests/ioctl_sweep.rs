//! Every network ioctl number, on a machine with cards, with requests no
//! program should send: names with no end, an empty one, every byte 0 or
//! 0xff (whose pointers are the kernel's, `EFAULT`), and every
//! `SIOCETHTOOL` command with small sizes. Each answers or refuses, and
//! none brings the kernel down (`ETHTOOL_SFEATURES` read past what it
//! was given and was a panic).

use super::*;

const NAMES: &[&[u8]] = &[b"eth0", b"lo", b"", b"0123456789abcdefXYZ", b"nosuch0"];

fn ifreq(name: &[u8], fill: u8) -> alloc::vec::Vec<u8> {
    let mut r = alloc::vec![fill; 4096];
    let n = name.len().min(16);
    r[..n].copy_from_slice(&name[..n]);
    if n < 16 {
        r[n] = 0;
    }
    r
}

struct Strict;

impl Strict {
    fn on() -> Self {
        kernel_hal::user::set_strict_user_half(true);
        Strict
    }
}

impl Drop for Strict {
    fn drop(&mut self) {
        kernel_hal::user::set_strict_user_half(false);
    }
}

#[test]
fn no_network_ioctl_brings_the_kernel_down() {
    let _plugged = crate::net::test_card::a_machine();
    let _strict = Strict::on();
    let mut answered = 0;
    for request in 0x8900..=0x89ffusize {
        for name in NAMES {
            for fill in [0x00u8, 0xff] {
                for ipv6 in [false, true] {
                    let mut req = ifreq(name, fill);
                    if handle_net_ioctl(request, req.as_mut_ptr() as usize, 0, 0, ipv6).is_ok() {
                        answered += 1;
                    }
                }
            }
        }
    }
    assert!(answered > 10, "the cards answered something: {}", answered);

    // `SIOCETHTOOL`: every command, its structure of small numbers.
    for cmd in 0..=0x70u32 {
        for name in [&b"eth0"[..], b"lo", b"nosuch0"] {
            for fill in [0x00u8, 0x01, 0x02, 0x10] {
                let mut data = alloc::vec![fill; 65536];
                data[..4].copy_from_slice(&cmd.to_ne_bytes());
                let mut req = ifreq(name, 0);
                req[16..24].copy_from_slice(&(data.as_mut_ptr() as usize).to_ne_bytes());
                let _ =
                    handle_net_ioctl(ethtool::SIOCETHTOOL, req.as_mut_ptr() as usize, 0, 0, false);
                // And a data pointer of the kernel's.
                req[16..24].copy_from_slice(&usize::MAX.to_ne_bytes());
                assert_eq!(
                    handle_net_ioctl(ethtool::SIOCETHTOOL, req.as_mut_ptr() as usize, 0, 0, false),
                    Err(LxError::EFAULT)
                );
            }
        }
    }
}
