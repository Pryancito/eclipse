//! The collector of `SCM_RIGHTS` cycles (`gc`): a socket that only queues
//! keep alive -- its own, its peer's, through an epoll, or through a
//! listener's unaccepted connection -- goes, and one that anything else
//! holds stays. Without it every one of these leaked for good.
//!
//! Other tests in the binary may be collecting at the same moment (one
//! collector runs at a time and a second request leaves the work to it),
//! so a test asks again until what it expects happens or it is clear that
//! it never will.

extern crate std;

use super::*;
use crate::fs::{Epoll, EpollEvent};
use crate::net::unix::gc;

/// The collector is one for the whole kernel, and so for every test thread:
/// a collection run by one test purges another's garbage while that test
/// still looks at it (`a_scan_that_overlaps_a_change_is_thrown_away` saw its
/// socket purged under its own `EdgeChange`), or drops it on another thread
/// while this one already checks what its `Drop` does. These tests take
/// turns.
fn serial() -> std::sync::MutexGuard<'static, ()> {
    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

fn pair() -> (Arc<UnixSocketState>, Arc<UnixSocketState>) {
    let a = UnixSocketState::new();
    let b = UnixSocketState::new();
    UnixSocketState::connect_pair(&a, &b);
    (a, b)
}

/// Send `file` from `from` to its peer, as `sendmsg(SCM_RIGHTS)` does.
fn pass(from: &Arc<UnixSocketState>, file: Arc<dyn FileLike>) {
    let mut fds = vec![file];
    Socket::send_msg(&**from, b"x", None, &mut fds).expect("send_msg");
    assert!(fds.is_empty());
}

/// Collect until `done` holds, or give up after enough tries that a
/// concurrent collector cannot explain it.
fn collect_until(done: impl Fn() -> bool) -> bool {
    for _ in 0..200 {
        if done() {
            return true;
        }
        gc::collect();
        std::thread::yield_now();
    }
    done()
}

fn gone<T: ?Sized>(w: &Weak<T>) -> impl Fn() -> bool + '_ {
    move || w.strong_count() == 0
}

#[test]
fn a_socket_sent_into_its_own_queue_and_closed_is_collected() {
    let _serial = serial();
    let (a, b) = pair();
    pass(&a, b.clone());
    let wb = Arc::downgrade(&b);
    drop(b);
    assert!(collect_until(gone(&wb)), "the cycle was never broken");
    // Its peer sees it go, as after any last close.
    assert!(a.inner.lock().peer_gone());
}

#[test]
fn two_sockets_holding_each_other_are_collected() {
    let _serial = serial();
    let (a, b) = pair();
    let (c, d) = pair();
    // a sits in d's queue, c in b's: each end of one pair is held by the
    // queue of an end of the other.
    pass(&c, a.clone());
    pass(&a, c.clone());
    let (wa, wb, wc, wd) = (
        Arc::downgrade(&a),
        Arc::downgrade(&b),
        Arc::downgrade(&c),
        Arc::downgrade(&d),
    );
    drop((a, b, c, d));
    assert!(collect_until(|| wa.strong_count()
        + wb.strong_count()
        + wc.strong_count()
        + wd.strong_count()
        == 0));
}

#[test]
fn an_epoll_watching_the_socket_it_rides_in_is_collected() {
    let _serial = serial();
    let (a, b) = pair();
    let ep = Epoll::new(OpenFlags::empty());
    let watched: Arc<dyn FileLike> = b.clone();
    ep.ctl(
        1, // EPOLL_CTL_ADD
        crate::fs::FileDesc::from(3usize),
        EpollEvent {
            events: PollEvents::IN.bits() as u32,
            data: 0,
        },
        Some(watched),
    )
    .expect("EPOLL_CTL_ADD");
    pass(&a, ep.clone());
    let (wb, wep) = (Arc::downgrade(&b), Arc::downgrade(&ep));
    drop((b, ep));
    assert!(collect_until(|| wb.strong_count() + wep.strong_count() == 0));
    assert!(a.inner.lock().peer_gone());
}

#[test]
fn a_listener_in_its_unaccepted_connection_s_queue_is_collected() {
    let _serial = serial();
    let listener = UnixSocketState::new();
    listener.inner.lock().is_listening = true;
    let client = UnixSocketState::new();
    let server_side = UnixSocketState::new();
    UnixSocketState::connect_pair(&client, &server_side);
    listener.push_accept(server_side.clone());
    let ws = Arc::downgrade(&server_side);
    drop(server_side);
    // The client hands the listener to the connection nobody accepted.
    pass(&client, listener.clone());
    let wl = Arc::downgrade(&listener);
    drop(listener);
    assert!(collect_until(|| wl.strong_count() + ws.strong_count() == 0));
    assert!(client.inner.lock().peer_gone());
}

#[test]
fn a_socket_something_else_holds_is_left_alone() {
    let _serial = serial();
    let (a, b) = pair();
    pass(&a, b.clone());
    gc::collect();
    gc::collect();
    assert_eq!(
        b.inner.lock().pending_fds.len(),
        1,
        "b is held: not garbage"
    );
    // Received, it is the reader's like any passed descriptor.
    let mut buf = [0u8; 1];
    let (n, _, fds) = async_std::task::block_on(Socket::recv_msg(&*b, &mut buf, RecvFlags::NONE));
    assert_eq!((n.unwrap(), fds.len()), (1, 1));
}

#[test]
fn a_cycle_a_live_socket_can_still_reach_stays_until_it_cannot() {
    let _serial = serial();
    let (a, b) = pair();
    let (c, d) = pair();
    // d holds itself, and live b holds d too.
    pass(&c, d.clone());
    pass(&a, d.clone());
    let wd = Arc::downgrade(&d);
    drop(d);
    gc::collect();
    gc::collect();
    assert_eq!(wd.strong_count(), 2, "reachable through b: not garbage");
    assert!(!c.inner.lock().peer_gone());
    // Take it out of b and close it: now only its own queue holds it.
    let mut buf = [0u8; 1];
    let (_, _, fds) = async_std::task::block_on(Socket::recv_msg(&*b, &mut buf, RecvFlags::NONE));
    assert_eq!(fds.len(), 1);
    drop(fds);
    assert!(collect_until(gone(&wd)));
    assert!(c.inner.lock().peer_gone());
}

#[test]
fn a_peeked_copy_keeps_the_socket_alive() {
    let _serial = serial();
    let (a, b) = pair();
    pass(&a, b.clone());
    let mut buf = [0u8; 1];
    let (_, _, copies) =
        async_std::task::block_on(Socket::recv_msg(&*b, &mut buf, RecvFlags::PEEK));
    assert_eq!(copies.len(), 1);
    let wb = Arc::downgrade(&b);
    drop(b);
    gc::collect();
    gc::collect();
    assert!(
        wb.strong_count() > 0,
        "the peeked descriptor still holds it"
    );
    assert_eq!(
        copies[0]
            .downcast_ref::<UnixSocketState>()
            .unwrap()
            .inner
            .lock()
            .pending_fds
            .len(),
        1
    );
    drop(copies);
    assert!(collect_until(gone(&wb)));
}

#[test]
fn a_scan_that_overlaps_a_change_is_thrown_away() {
    let _serial = serial();
    let (a, b) = pair();
    pass(&a, b.clone());
    let wb = Arc::downgrade(&b);
    drop(b);
    {
        let _moving = gc::EdgeChange::begin();
        assert_eq!(gc::collect_once(), None);
        assert_eq!(wb.strong_count(), 1, "nothing purged on a stale scan");
    }
    assert!(collect_until(gone(&wb)));
}

#[test]
fn only_batches_with_sockets_or_epolls_are_counted_in_flight() {
    let _serial = serial();
    let (a, b) = pair();
    let plain: Arc<dyn FileLike> = crate::fs::EventFd::new(0, OpenFlags::empty());
    assert!(!gc::is_node(&plain));
    pass(&a, plain);
    assert!(
        b.inner.lock().pending_fds[0].3.is_none(),
        "no in-flight entry"
    );
    let sock: Arc<dyn FileLike> = UnixSocketState::new();
    let ep: Arc<dyn FileLike> = Epoll::new(OpenFlags::empty());
    assert!(gc::is_node(&sock) && gc::is_node(&ep));
    pass(&a, sock);
    assert!(b.inner.lock().pending_fds[1].3.is_some());
}

/// The trigger: `close(2)` of the last descriptor of a socket that sits in
/// its own queue collects it, with nobody calling the collector by hand.
#[test]
fn closing_the_last_descriptor_of_an_in_flight_socket_collects_it() {
    let _serial = serial();
    let proc = crate::process::LinuxProcess::new(rcore_fs_ramfs::RamFS::new(), 0);
    let (a, b) = pair();
    let fd = proc.add_file(b.clone()).unwrap();
    pass(&a, b.clone());
    let wb = Arc::downgrade(&b);
    drop(b);
    assert!(wb.strong_count() > 0);
    proc.close_file(fd).unwrap();
    // Another test's collection may be the one that runs this request.
    for _ in 0..1000 {
        if wb.strong_count() == 0 {
            break;
        }
        std::thread::yield_now();
    }
    assert_eq!(wb.strong_count(), 0, "close left the cycle behind");
    assert!(a.inner.lock().peer_gone());
}
