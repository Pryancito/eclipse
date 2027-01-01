use super::*;
use core::convert::TryInto;

/// The strings after the header (or the `ACTION@DEVPATH` line).
fn strings(body: &[u8]) -> Vec<String> {
    body.split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8(s.to_vec()).unwrap())
        .collect()
}

fn ev<'a>(devpath: &'a str, props: &'a [(&'a str, &'a str)]) -> Uevent<'a> {
    Uevent {
        action: "change",
        devpath,
        props,
    }
}

/// What udevd puts on group 2, field by field as libudev's
/// `device_monitor_receive_device` checks it: the "libudev" prefix, the
/// magic in network order, properties at the offset the header says and at
/// least 32 bytes past it, and ACTION, DEVPATH, SUBSYSTEM and SEQNUM there.
#[test]
fn the_udev_form_is_what_libudev_accepts() {
    // Tests elsewhere (TUN cards) broadcast too, under this lock.
    let _g = crate::net::NET_TEST_LOCK.lock();
    let props = [("SUBSYSTEM", "drm"), ("DEVNAME", "/dev/dri/card1")];
    let m = udev_message(&ev("/devices/virtual/drm/card1", &props), 7);
    assert_eq!(&m[..8], b"libudev\0");
    assert_eq!(
        u32::from_be_bytes(m[8..12].try_into().unwrap()),
        0xfeed_cafe
    );
    let off = u32::from_ne_bytes(m[16..20].try_into().unwrap()) as usize;
    let len = u32::from_ne_bytes(m[20..24].try_into().unwrap()) as usize;
    assert_eq!(off, 40);
    assert_eq!(off + len, m.len());
    assert!(off + 32 <= m.len());
    assert_eq!(
        strings(&m[off..]),
        [
            "ACTION=change",
            "DEVPATH=/devices/virtual/drm/card1",
            "SUBSYSTEM=drm",
            "DEVNAME=/dev/dri/card1",
            "SEQNUM=7",
        ]
    );
}

/// The kernel's own form, as `kobject_uevent_env` sends it: the
/// `ACTION@DEVPATH` line first, `DEVNAME` relative to /dev.
#[test]
fn the_kernel_form_leads_with_action_at_devpath() {
    let _g = crate::net::NET_TEST_LOCK.lock();
    let props = [("SUBSYSTEM", "drm"), ("DEVNAME", "/dev/dri/card0")];
    let m = kernel_message(&ev("/devices/virtual/drm/card0", &props), 3);
    let s = strings(&m);
    assert_eq!(s[0], "change@/devices/virtual/drm/card0");
    assert!(s.contains(&String::from("DEVNAME=dri/card0")));
    assert!(s.contains(&String::from("SEQNUM=3")));
}

fn mine(sock: &UeventSocket, devpath: &str) -> Vec<(Vec<u8>, u32)> {
    let mut found = Vec::new();
    let mut buf = [0u8; 2048];
    while let Some((n, group)) = sock.take(&mut buf, true) {
        if buf[..n]
            .windows(devpath.len())
            .any(|w| w == devpath.as_bytes())
        {
            found.push((buf[..n].to_vec(), group));
        }
    }
    found
}

/// A socket bound to the udev group gets the udev form and only that; one
/// bound to no group gets nothing; and each message comes with root's
/// credentials once SO_PASSCRED is on, from pid 0 and its group's mask.
#[test]
fn a_hotplug_reaches_the_sockets_bound_to_its_group() {
    let _g = crate::net::NET_TEST_LOCK.lock();
    let udev = UeventSocket::new(SocketType::SOCK_RAW);
    udev.bind(Endpoint::Netlink(NetlinkEndpoint::new(
        0,
        1 << (GROUP_UDEV - 1),
    )))
    .unwrap();
    let both = UeventSocket::new(SocketType::SOCK_RAW);
    both.bind(Endpoint::Netlink(NetlinkEndpoint::new(0, 0b11)))
        .unwrap();
    let none = UeventSocket::new(SocketType::SOCK_RAW);
    assert!(!udev.readable());

    let devpath = "/devices/virtual/drm/card9";
    broadcast(&ev(devpath, &[("SUBSYSTEM", "drm")]));

    let got = mine(&udev, devpath);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].1, GROUP_UDEV);
    assert_eq!(&got[0].0[..8], b"libudev\0");
    let groups: Vec<u32> = mine(&both, devpath).iter().map(|(_, g)| *g).collect();
    assert_eq!(groups, [GROUP_KERNEL, GROUP_UDEV]);
    assert!(mine(&none, devpath).is_empty());

    assert_eq!(udev.recv_creds(), None, "no credentials until asked");
    udev.set_passcred(true).unwrap();
    assert_eq!(udev.recv_creds(), Some([0; 12]));
    assert_eq!(Socket::write(&udev, b"x", None), Err(LxError::EPERM));
}

/// The DRM hotplug udevd would pass on: card, devnode and devnum where
/// wlroots looks for them (`sysname`, `DEVNAME`, `MAJOR`/`MINOR`).
#[test]
fn a_drm_hotplug_names_the_card_wlroots_opened() {
    let _g = crate::net::NET_TEST_LOCK.lock();
    let sock = UeventSocket::new(SocketType::SOCK_RAW);
    sock.bind(Endpoint::Netlink(NetlinkEndpoint::new(0, 2)))
        .unwrap();
    drm_hotplug(7, Some((0x65, 0, 0)));
    let devpath = "/devices/pci0000:00/0000:65:00.0/drm/card7";
    let got = mine(&sock, devpath);
    assert_eq!(got.len(), 1);
    let s = strings(&got[0].0[40..]);
    for want in [
        "ACTION=change",
        "SUBSYSTEM=drm",
        "HOTPLUG=1",
        "DEVNAME=/dev/dri/card7",
        "MAJOR=226",
        "MINOR=7",
    ] {
        assert!(s.contains(&String::from(want)), "{} missing: {:?}", want, s);
    }
}

#[test]
fn a_function_left_to_userspace_is_said_as_linux_says_a_pci_device() {
    let _g = crate::net::NET_TEST_LOCK.lock();
    let (devpath, props) = udevice_event("hda@1\tpci:0000:05:00.0\tid=8086:2668 class=040300");
    assert_eq!(devpath, "/devices/pci0000:00/0000:05:00.0");
    let get = |k: &str| props.iter().find(|(p, _)| *p == k).map(|(_, v)| v.as_str());
    assert_eq!(get("SUBSYSTEM"), Some("pci"));
    assert_eq!(get("PCI_ID"), Some("8086:2668"));
    assert_eq!(get("PCI_CLASS"), Some("40300"));
    assert_eq!(get("PCI_SLOT_NAME"), Some("0000:05:00.0"));
    assert_eq!(get("ECLIPSE_UDEVICE"), Some("hda@1"));
    // Somewhere else than PCI: a device of its own under platform.
    let (devpath, props) = udevice_event("i8042@0\tports:0x60");
    assert_eq!(devpath, "/devices/platform/eclipse-udevice/i8042@0");
    assert!(props.contains(&("ECLIPSE_UDEVICE", String::from("i8042@0"))));
}

extern crate std;

/// Every message on `sock`, taken until there are none: what is actually
/// queued, mine and anybody else's.
fn drain(sock: &UeventSocket) -> Vec<Vec<u8>> {
    let mut all = Vec::new();
    let mut buf = [0u8; 4096];
    while let Some((n, _)) = sock.take(&mut buf, true) {
        all.push(buf[..n].to_vec());
    }
    all
}

fn a_socket(groups: u32) -> UeventSocket {
    let sock = UeventSocket::new(SocketType::SOCK_RAW);
    sock.bind(Endpoint::Netlink(NetlinkEndpoint::new(0, groups)))
        .unwrap();
    sock
}

struct CountWaker(core::sync::atomic::AtomicUsize);

impl std::task::Wake for CountWaker {
    fn wake(self: std::sync::Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

/// `header_size`, the first word libudev reads after the magic: it refuses
/// a message whose header says it is shorter than the header it knows
/// (`device_monitor_receive_device`), and the properties offset the test
/// above checks is the word after it.
#[test]
fn the_header_says_how_long_a_header_is() {
    let _g = crate::net::NET_TEST_LOCK.lock();
    let m = udev_message(
        &ev("/devices/virtual/drm/card1", &[("SUBSYSTEM", "drm")]),
        7,
    );
    assert_eq!(
        u32::from_ne_bytes(m[12..16].try_into().unwrap()),
        UDEV_HEADER_LEN as u32,
        "header_size"
    );
}

/// A socket nobody reads keeps the newest messages and no more than
/// [`QUEUE_MAX`] of them: a hotplug that happened is worth more than one
/// from a minute ago, which is the way a full receive buffer drops them.
#[test]
fn a_socket_nobody_reads_keeps_the_newest_messages_and_no_more() {
    let _g = crate::net::NET_TEST_LOCK.lock();
    let sock = a_socket(1 << (GROUP_KERNEL - 1));
    let path = |i: usize| alloc::format!("/devices/virtual/t-full/{}", i);
    for i in 0..=QUEUE_MAX {
        broadcast(&ev(&path(i), &[("SUBSYSTEM", "test")]));
    }
    // The length of the queue itself, not of what a drain takes: another
    // test's broadcast lands while this one drains, and then the count is
    // of messages over time and not of a queue.
    let queued = sock.inner.queue.lock().len();
    assert!(
        queued <= QUEUE_MAX,
        "{} messages queued, {} is the most",
        queued,
        QUEUE_MAX
    );
    let all = drain(&sock);
    let has = |i: usize| {
        let want = path(i);
        all.iter()
            .any(|m| m.windows(want.len()).any(|w| w == want.as_bytes()))
    };
    assert!(has(QUEUE_MAX), "the newest message was the one dropped");
    assert!(!has(0), "the oldest message was kept");
}

/// A broadcast wakes whoever is waiting on the socket, and a reader that
/// takes one of two messages leaves it readable: the bus is what a `poll`
/// and the `NOHZ=1` read wait on, so a message that does not set it is a
/// `udevadm monitor` that never wakes up.
#[test]
fn a_broadcast_wakes_a_reader_and_one_message_of_two_leaves_it_readable() {
    let _g = crate::net::NET_TEST_LOCK.lock();
    let sock = a_socket(1 << (GROUP_KERNEL - 1));
    let count = std::sync::Arc::new(CountWaker(core::sync::atomic::AtomicUsize::new(0)));
    let waker = core::task::Waker::from(count.clone());
    let _sub = FileLike::subscribe_readiness(&sock, PollEvents::IN, &waker);
    broadcast(&ev("/devices/virtual/t-wake/0", &[("SUBSYSTEM", "test")]));
    assert!(
        count.0.load(Ordering::SeqCst) >= 1,
        "nothing woke the reader"
    );
    broadcast(&ev("/devices/virtual/t-wake/1", &[("SUBSYSTEM", "test")]));
    let mut buf = [0u8; 4096];
    assert!(sock.take(&mut buf, true).is_some());
    assert!(
        sock.inner.bus.lock().events().contains(Event::READABLE),
        "a message is still queued and the socket reads as empty"
    );
}

/// A datagram that did not fit says `MSG_TRUNC` and one that fitted exactly
/// says nothing: a reader is told what it lost, and not told it lost what
/// it got.
#[test]
fn a_message_says_it_was_cut_exactly_when_it_was() {
    let _g = crate::net::NET_TEST_LOCK.lock();
    let sock = a_socket(1 << (GROUP_KERNEL - 1));
    broadcast(&ev("/devices/virtual/t-trunc/0", &[("SUBSYSTEM", "test")]));
    let n = FileLike::readable_bytes(&sock).unwrap();
    assert!(n > 8);
    let mut exact = alloc::vec![0u8; n];
    assert_eq!(sock.take(&mut exact, true).map(|(n, _)| n), Some(n));
    assert_eq!(
        sock.take_msg_flags(),
        0,
        "a message that fitted exactly, called cut short"
    );
    broadcast(&ev("/devices/virtual/t-trunc/1", &[("SUBSYSTEM", "test")]));
    let mut small = [0u8; 8];
    assert_eq!(sock.take(&mut small, true).map(|(n, _)| n), Some(8));
    assert_eq!(sock.take_msg_flags(), 0x20, "MSG_TRUNC");
    assert_eq!(sock.take_msg_flags(), 0, "and only for the one message");
}

/// A bind to a port takes that port, and a bind to port 0 keeps the one the
/// kernel picked, which is never 0.
#[test]
fn binding_to_a_port_takes_it_and_binding_to_zero_keeps_the_kernels() {
    let _g = crate::net::NET_TEST_LOCK.lock();
    let sock = UeventSocket::new(SocketType::SOCK_RAW);
    let before = match sock.endpoint() {
        Some(Endpoint::Netlink(nl)) => nl.port_id,
        _ => panic!("a netlink endpoint"),
    };
    assert_ne!(before, 0, "the port the kernel picked");
    sock.bind(Endpoint::Netlink(NetlinkEndpoint::new(4242, 2)))
        .unwrap();
    match sock.endpoint() {
        Some(Endpoint::Netlink(nl)) => {
            assert_eq!(nl.port_id, 4242);
            assert_eq!(nl.multicast_groups_mask, 2);
        }
        _ => panic!("a netlink endpoint"),
    }
    sock.bind(Endpoint::Netlink(NetlinkEndpoint::new(0, 1)))
        .unwrap();
    match sock.endpoint() {
        Some(Endpoint::Netlink(nl)) => assert_eq!(nl.port_id, 4242, "port 0 is 'keep mine'"),
        _ => panic!("a netlink endpoint"),
    }
}

/// The socket is always writable, whatever it then does with a write: a
/// `poll` that says otherwise is a monitor that waits for a POLLOUT it will
/// never get.
#[test]
fn a_uevent_socket_is_always_writable() {
    let _g = crate::net::NET_TEST_LOCK.lock();
    let sock = a_socket(1 << (GROUP_KERNEL - 1));
    assert_eq!(Socket::poll(&sock, PollEvents::OUT), (false, true, false));
    broadcast(&ev("/devices/virtual/t-poll/0", &[("SUBSYSTEM", "test")]));
    assert_eq!(Socket::poll(&sock, PollEvents::OUT), (true, true, false));
    assert!(FileLike::poll(&sock, PollEvents::OUT).unwrap().write);
}

/// A card with no PCI function behind it is a virtual DRM minor, and every
/// card is a `drm_minor`: `DEVTYPE` is what libudev's
/// `udev_device_get_devtype` answers, and wlroots asks it apart.
#[test]
fn a_card_with_no_pci_function_is_a_virtual_drm_minor() {
    let _g = crate::net::NET_TEST_LOCK.lock();
    let sock = a_socket(1 << (GROUP_UDEV - 1));
    drm_hotplug(11, None);
    let got = mine(&sock, "/devices/virtual/drm/card11");
    assert_eq!(got.len(), 1);
    let s = strings(&got[0].0[UDEV_HEADER_LEN..]);
    for want in [
        "DEVPATH=/devices/virtual/drm/card11",
        "DEVTYPE=drm_minor",
        "DEVNAME=/dev/dri/card11",
    ] {
        assert!(s.contains(&String::from(want)), "{} missing: {:?}", want, s);
    }
}

/// `PCI_ID` and `PCI_CLASS` are upper case, as Linux writes them: the ids
/// of the test above are all digits, where upper case changes nothing.
#[test]
fn a_pci_id_is_said_in_upper_case() {
    let _g = crate::net::NET_TEST_LOCK.lock();
    let (_devpath, props) = udevice_event("gpu@0\tpci:0000:65:00.0\tid=10de:1f06 class=030000");
    let get = |k: &str| props.iter().find(|(p, _)| *p == k).map(|(_, v)| v.as_str());
    assert_eq!(get("PCI_ID"), Some("10DE:1F06"));
    assert_eq!(get("PCI_CLASS"), Some("30000"));
}
