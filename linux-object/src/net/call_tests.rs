//! What a call's own arguments mean: the flags of a read, the timeout of a
//! socket, the length of an interface request, and how much interrupt work
//! one tick of a wait does.

use super::*;
extern crate std;
use core::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

/// The three bits of `recv*` that the read itself honours, each at its own
/// number and each meaning its own thing: `MSG_PEEK` (2) leaves the bytes
/// on the queue, `MSG_TRUNC` (0x20) says how long the datagram was, and
/// `MSG_DONTWAIT` (0x40) refuses to wait. Swapped, a peek would eat the
/// datagram it was only looking at.
#[test]
fn each_flag_of_a_read_is_its_own_bit() {
    let f = RecvFlags::from_msg_flags(0x2);
    assert_eq!((f.peek, f.trunc, f.dontwait), (true, false, false));
    let f = RecvFlags::from_msg_flags(0x20);
    assert_eq!((f.peek, f.trunc, f.dontwait), (false, true, false));
    let f = RecvFlags::from_msg_flags(0x40);
    assert_eq!((f.peek, f.trunc, f.dontwait), (false, false, true));
    let f = RecvFlags::from_msg_flags(0x62);
    assert_eq!(
        (f.peek, f.trunc, f.dontwait),
        (true, true, true),
        "all three"
    );

    // Every other bit of the argument is for the kernel's own use or for
    // `send`, and none of them is one of these.
    for other in [0x1usize, 0x4, 0x8, 0x10, 0x80, 0x100, 0x4000, 0x8000] {
        let f = RecvFlags::from_msg_flags(other);
        assert_eq!(
            (f.peek, f.trunc, f.dontwait),
            (false, false, false),
            "{other:#x}"
        );
    }

    // `MSG_CMSG_CLOEXEC` and the rest never say "no name wanted": that is
    // the kernel's own, for a read that has nowhere to put one.
    assert!(!RecvFlags::from_msg_flags(0xffff).nameless);
    assert!(!RecvFlags::from_msg_flags(0).nameless);
    assert_eq!((RecvFlags::NONE.peek, RecvFlags::PEEK.peek), (false, true));
}

/// `SO_RCVTIMEO` as a deadline: zero is no deadline at all, and the two
/// halves of a `struct timeval` are seconds first and microseconds second
/// --- read the other way round, a one-second timeout would be a
/// microsecond's and every receive would come back empty.
#[test]
fn a_socket_timeout_is_seconds_then_microseconds() {
    let tv = |sec: i64, usec: i64| {
        let mut raw = [0u8; 16];
        raw[0..8].copy_from_slice(&sec.to_ne_bytes());
        raw[8..16].copy_from_slice(&usec.to_ne_bytes());
        raw
    };
    assert_eq!(sockopt_deadline(&tv(0, 0)), None, "the default waits");

    let now = kernel_hal::timer::timer_now();
    let after = |raw: &[u8; 16]| sockopt_deadline(raw).expect("a deadline") - now;
    // Each half alone is a timeout: a second, or a tenth of one.
    assert!(after(&tv(1, 0)) >= core::time::Duration::from_millis(1000));
    assert!(after(&tv(0, 100_000)) >= core::time::Duration::from_millis(100));
    // And the shortest one a caller can name is a whole millisecond, as
    // Linux rounds up to its own tick: libc-test sets `tv_usec = 1` and a
    // datagram the loopback has already queued is still found.
    assert!(after(&tv(0, 1)) >= core::time::Duration::from_millis(1));
    // Rounded UP, never down: 1001 microseconds is two milliseconds.
    assert!(after(&tv(0, 1001)) >= core::time::Duration::from_millis(2));
}

/// How many bytes of the caller's each request reads and writes. The list
/// `SIOCGIFCONF` fills is longer than one request of it, and a request
/// that sets writes nothing back: a `SIOCSIFADDR` that wrote would stamp
/// over whatever else the caller keeps beside its `ifreq`.
#[test]
fn each_request_says_its_own_length_and_whether_it_answers() {
    assert_eq!(
        net_ioctl_arg(SIOCGIFCONF, false),
        Some((size_of::<IfConf>(), true))
    );
    assert_eq!(
        net_ioctl_arg(SIOCGIFADDR, false),
        Some((size_of::<IfReq>(), true))
    );
    for sets in [SIOCSIFFLAGS, SIOCSIFADDR, SIOCSIFBRDADDR, SIOCSIFNETMASK] {
        assert_eq!(
            net_ioctl_arg(sets, false),
            Some((size_of::<IfReq>(), false))
        );
    }
    assert_eq!(net_ioctl_arg(SIOCGARP, false), Some((ARPREQ_LEN, true)));
    assert_eq!(net_ioctl_arg(SIOCSARP, false), Some((ARPREQ_LEN, false)));
    assert_eq!(net_ioctl_arg(SIOCDARP, false), Some((ARPREQ_LEN, false)));
    // A route is one structure over IPv4 and another over IPv6, and the
    // family is the socket's, not the request's number.
    assert_eq!(
        net_ioctl_arg(SIOCADDRT, true),
        Some((size_of::<In6RtMsg>(), false))
    );
    assert_eq!(
        net_ioctl_arg(SIOCADDRT, false),
        Some((size_of::<RtEntry>(), false))
    );
}

/// And which of them change the machine's network, which is what the
/// caller asks `CAP_NET_ADMIN` for: forgetting one lets any program on the
/// machine forget a neighbour or move an address.
#[test]
fn every_request_that_changes_the_network_says_so() {
    for changes in [
        SIOCSIFFLAGS,
        SIOCSIFMTU,
        SIOCSIFADDR,
        SIOCSIFBRDADDR,
        SIOCSIFNETMASK,
        SIOCADDRT,
        SIOCDELRT,
        SIOCSARP,
        SIOCDARP,
    ] {
        assert!(net_ioctl_changes(changes), "{:#x}", changes);
    }
    for asks in [
        SIOCGIFCONF,
        SIOCGIFINDEX,
        SIOCGIFFLAGS,
        SIOCGIFADDR,
        SIOCGIFNETMASK,
        SIOCGIFHWADDR,
        SIOCGARP,
    ] {
        assert!(!net_ioctl_changes(asks), "{:#x}", asks);
    }
}

/// One tick of a wait on sockets runs the interrupt work left over, more
/// of it the more of it waits, and never more than the ceiling: a tick
/// that drained the whole queue would hold the waiting task for as long as
/// the queue was, which is the pile-up the ceiling is there to stop.
#[test]
fn a_tick_runs_at_most_its_ceiling_of_deferred_work() {
    let _lock = crate::net::NET_TEST_LOCK.lock();
    kernel_hal::deferred_job::drain_deferred_jobs();
    let ran = alloc::sync::Arc::new(AtomicUsize::new(0));
    let queued = 20;
    for _ in 0..queued {
        let ran = ran.clone();
        kernel_hal::deferred_job::push_deferred_job(alloc::boxed::Box::new(move || {
            ran.fetch_add(1, AtomicOrdering::Relaxed);
        }));
    }
    io_wait_tick(true, false);
    assert_eq!(
        ran.load(AtomicOrdering::Relaxed),
        DEFERRED_JOBS_PER_TICK_MAX,
        "the ceiling, with more waiting than fits under it"
    );
    // And the ceiling is above the floor, or there would be no "more of it
    // the more of it waits" at all.
    const _: () = assert!(DEFERRED_JOBS_PER_TICK < DEFERRED_JOBS_PER_TICK_MAX);
    kernel_hal::deferred_job::drain_deferred_jobs();
}

/// A wait with nothing much waiting runs its floor: the four of a tick,
/// and no more for a queue that is shorter than the room above it.
#[test]
fn a_tick_with_little_waiting_runs_what_there_is() {
    let _lock = crate::net::NET_TEST_LOCK.lock();
    kernel_hal::deferred_job::drain_deferred_jobs();
    let ran = alloc::sync::Arc::new(AtomicUsize::new(0));
    for _ in 0..3 {
        let ran = ran.clone();
        kernel_hal::deferred_job::push_deferred_job(alloc::boxed::Box::new(move || {
            ran.fetch_add(1, AtomicOrdering::Relaxed);
        }));
    }
    io_wait_tick(true, false);
    // The queue is the machine's, and a test elsewhere in the binary that
    // drains it (a sound or packet test) may have taken one of these three
    // and still be running it when the tick returns: it is counted when
    // that drainer is done, a moment later. A tick that left one queued
    // leaves it uncounted for good.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
    while ran.load(AtomicOrdering::Relaxed) < 3 && std::time::Instant::now() < deadline {
        std::thread::yield_now();
    }
    assert_eq!(ran.load(AtomicOrdering::Relaxed), 3);
}

/// The seven fields a 32-bit caller's `struct msghdr` gives, widened, each
/// landing in its own: a `msg_namelen` that did not arrive is a `recvfrom`
/// that writes no address back, and the caller reads the sender of
/// whatever was in its buffer before.
#[test]
fn every_field_of_a_widened_msghdr_lands_in_its_own() {
    let hdr = MsgHdr::from_parts(0x1000, 16, 0x2000, 3, 0x3000, 24, 0x40);
    assert_eq!(hdr.msg_namelen, 16);
    assert_eq!(hdr.msg_iovlen, 3);
    assert_eq!(hdr.msg_controllen, 24);
    assert_eq!(hdr.msg_flags, 0x40);
    // And a message with no name at all keeps its zero.
    let none = MsgHdr::from_parts(0, 0, 0x2000, 1, 0, 0, 0);
    assert_eq!(none.msg_namelen, 0);
    assert_eq!(none.msg_controllen, 0);
    assert_eq!(none.msg_iovlen, 1);
}

/// A caller that loses the exchange re-reads the stamp and judges again
/// instead of going home: the stamp the winner wrote may itself be old
/// enough that this caller is owed a turn of its own. Going home on the
/// first loss makes one old stamp swallow every turn behind it.
#[test]
fn a_loser_is_owed_the_turn_when_the_stamp_it_lost_to_is_old_itself() {
    use core::sync::atomic::{AtomicU64, Ordering};
    // The stamp says 1000 by the time this caller gets there, and this
    // caller read it when it said 0. At 10_000, with a turn every 1000,
    // both of those are long past.
    let slot = AtomicU64::new(1_000);
    assert!(
        super::claim_interval_seen(&slot, 0, 10_000, 1_000),
        "the stamp it lost to is itself older than the interval"
    );
    assert_eq!(slot.load(Ordering::Relaxed), 10_000, "and it moved it");

    // Where the stamp it lost to IS of this interval, it goes home.
    let slot = AtomicU64::new(9_500);
    assert!(!super::claim_interval_seen(&slot, 0, 10_000, 1_000));
    assert_eq!(slot.load(Ordering::Relaxed), 9_500, "untouched");
}

/// Every network ioctl with requests no program should send.
mod ioctl_sweep;
