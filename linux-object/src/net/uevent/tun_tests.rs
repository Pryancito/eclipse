//! The uevents of a TUN interface, as LTP's uevent02 listens for them: a
//! program makes `tun` with `TUNSETIFF` and closes it, and the kernel group
//! hears the interface and its two queues come (`register_netdevice`: the
//! device, then `rx-0` and `tx-0`) and go (`unregister_netdevice`: the
//! queues first, the device last).

use super::*;
use crate::net::tun::{TunFile, IFF_TUN, TUNSETIFF};

/// The `ACTION@DEVPATH` line and the properties of every kernel-form
/// message on `sock` about `name`'s device or its queues.
fn heard_of(sock: &UeventSocket, name: &str) -> Vec<Vec<String>> {
    let devpath = alloc::format!("/devices/virtual/net/{}", name);
    let mut heard = Vec::new();
    let mut buf = [0u8; 4096];
    while let Some((n, _)) = sock.take(&mut buf, true) {
        let strings: Vec<String> = buf[..n]
            .split(|b| *b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8(s.to_vec()).unwrap())
            .collect();
        let about = strings
            .iter()
            .any(|s| s.starts_with("DEVPATH=") && s[8..].starts_with(devpath.as_str()));
        if about {
            heard.push(strings);
        }
    }
    heard
}

fn has(event: &[String], want: &str) -> bool {
    event.iter().any(|s| s == want)
}

#[test]
fn a_tun_interface_says_it_and_its_queues_come_and_go_in_linux_order() {
    let _g = crate::net::NET_TEST_LOCK.lock();
    kernel_hal::drivers::install_hotplug_sink();
    let sock = UeventSocket::new(SocketType::SOCK_RAW);
    sock.bind(Endpoint::Netlink(NetlinkEndpoint::new(
        0,
        1 << (GROUP_KERNEL - 1),
    )))
    .unwrap();
    let name = "tunuev7";
    let file = TunFile::new(crate::fs::OpenFlags::RDWR);
    let mut ifr = [0u8; 40];
    ifr[..name.len()].copy_from_slice(name.as_bytes());
    ifr[16..18].copy_from_slice(&IFF_TUN.to_ne_bytes());
    file.ioctl_as(TUNSETIFF, ifr.as_mut_ptr() as usize, true)
        .unwrap();
    let index = kernel_hal::net::get_net_device()
        .iter()
        .position(|i| i.get_ifname() == name)
        .expect("the interface is the machine's")
        + 1;
    let came = heard_of(&sock, name);
    drop(file);
    let went = heard_of(&sock, name);

    let dev = alloc::format!("/devices/virtual/net/{}", name);
    let lines =
        |events: &[Vec<String>]| -> Vec<String> { events.iter().map(|e| e[0].clone()).collect() };
    assert_eq!(
        lines(&came),
        [
            alloc::format!("add@{}", dev),
            alloc::format!("add@{}/queues/rx-0", dev),
            alloc::format!("add@{}/queues/tx-0", dev),
        ],
        "{:?}",
        came
    );
    assert_eq!(
        lines(&went),
        [
            alloc::format!("remove@{}/queues/rx-0", dev),
            alloc::format!("remove@{}/queues/tx-0", dev),
            alloc::format!("remove@{}", dev),
        ],
        "{:?}",
        went
    );
    for device in [&came[0], &went[2]] {
        assert!(has(device, "SUBSYSTEM=net"), "{:?}", device);
        assert!(
            has(device, &alloc::format!("INTERFACE={}", name)),
            "{:?}",
            device
        );
        assert!(
            has(device, &alloc::format!("IFINDEX={}", index)),
            "{:?}",
            device
        );
    }
    for queue in came[1..].iter().chain(&went[..2]) {
        assert!(has(queue, "SUBSYSTEM=queues"), "{:?}", queue);
    }
}
