//! `SCM_RIGHTS` on unix datagram sockets: the descriptors ride the message
//! they were sent with, wherever that message goes.
//!
//! `unix_dgram_sendmsg` builds one skb that holds the bytes and, through
//! `scm_send`, the fds (`UNIXCB(skb).fp`) and the credentials, and queues it
//! on `msg_name`'s socket when an address is given, on the connected peer
//! otherwise. Here the fds used to be queued first, on the connected peer
//! only, and the bytes after, under a second lock:
//! - an unconnected socket sending by address got `ENOTCONN`
//!   (`sd_pid_notify_with_fds`, `FDSTORE=1` to `$NOTIFY_SOCKET`);
//! - a connected socket sending to another address sent the bytes there
//!   and the fds to its peer, riding whatever message came next;
//! - with several senders to one receiver, a second sender's message could
//!   land at the offset the first sender's fds were tagged with and carry
//!   them away.

extern crate std;

use super::*;
use alloc::vec;
use core::convert::TryInto;

fn bound(path: &str) -> Arc<UnixSocketState> {
    let s = dgram();
    Socket::bind(&*s, Endpoint::Unix(path.into())).unwrap();
    UnixSocketState::register(path.into(), s.clone()).unwrap();
    s
}

fn dgram() -> Arc<UnixSocketState> {
    let s = UnixSocketState::new();
    s.set_socket_type(SocketType::SOCK_DGRAM);
    s
}

fn to(path: &str) -> Option<Endpoint> {
    Some(Endpoint::Unix(path.into()))
}

/// A file to pass that says who sent it: a socket whose owner pid is `tag`.
fn tagged(tag: i32) -> Arc<dyn FileLike> {
    let s = UnixSocketState::new();
    s.set_owner_pid(tag);
    s
}

fn tag_of(f: &Arc<dyn FileLike>) -> i32 {
    f.downcast_ref::<UnixSocketState>()
        .expect("a passed socket")
        .owner_pid()
}

/// `recvmsg`: a message, and the descriptors that came with it.
async fn recvmsg(at: &Arc<UnixSocketState>) -> (Vec<u8>, Vec<Arc<dyn FileLike>>) {
    let mut buf = vec![0u8; 64];
    let (got, _, fds) = Socket::recv_msg(&**at, &mut buf, RecvFlags::NONE).await;
    buf.truncate(got.expect("recvmsg"));
    (buf, fds)
}

#[async_std::test]
async fn unconnected_dgram_passes_fds_by_address() {
    let rx = bound("/run/scm-dgram-a");
    let tx = dgram();
    let mut fds = vec![tagged(7)];
    assert_eq!(
        Socket::send_msg(&*tx, b"x", to("/run/scm-dgram-a"), &mut fds),
        Ok(1)
    );
    assert!(fds.is_empty(), "the socket took them");
    let (msg, got) = recvmsg(&rx).await;
    assert_eq!(msg, b"x");
    assert_eq!(got.len(), 1);
    assert_eq!(tag_of(&got[0]), 7);
    UnixSocketState::unregister("/run/scm-dgram-a");
}

#[async_std::test]
async fn connected_dgram_sendto_other_address_sends_fds_there() {
    let b = bound("/run/scm-dgram-b");
    let c = bound("/run/scm-dgram-c");
    let a = dgram();
    a.connect_dgram("/run/scm-dgram-b").unwrap();
    let mut fds = vec![tagged(9)];
    assert_eq!(
        Socket::send_msg(&*a, b"to-c", to("/run/scm-dgram-c"), &mut fds),
        Ok(4)
    );
    // B is A's peer but was not the destination: it gets nothing, not even
    // when it reads a message of its own afterwards.
    assert!(b.inner.lock().pending_fds.is_empty());
    assert_eq!(Socket::write(&*a, b"to-b", None), Ok(4));
    let (msg, got) = recvmsg(&b).await;
    assert_eq!(msg, b"to-b");
    assert!(got.is_empty());

    let (msg, got) = recvmsg(&c).await;
    assert_eq!(msg, b"to-c");
    assert_eq!(got.len(), 1);
    assert_eq!(tag_of(&got[0]), 9);
    UnixSocketState::unregister("/run/scm-dgram-b");
    UnixSocketState::unregister("/run/scm-dgram-c");
}

#[async_std::test]
async fn full_target_keeps_fds_for_retry() {
    let rx = bound("/run/scm-dgram-d");
    let tx = dgram();
    rx.make_roomy();
    tx.make_roomy();
    let big = vec![0u8; UNIX_STREAM_BUF_MAX - 4];
    assert_eq!(
        Socket::write(&*tx, &big, to("/run/scm-dgram-d")),
        Ok(big.len())
    );
    let mut fds = vec![tagged(3)];
    assert_eq!(
        Socket::send_msg(&*tx, b"12345678", to("/run/scm-dgram-d"), &mut fds),
        Err(LxError::EAGAIN)
    );
    assert_eq!(fds.len(), 1, "a message that did not go in keeps its fds");
    assert!(rx.inner.lock().pending_fds.is_empty());

    let mut buf = vec![0u8; big.len()];
    let (got, _, none) = Socket::recv_msg(&*rx, &mut buf, RecvFlags::NONE).await;
    assert_eq!(got, Ok(big.len()));
    assert!(none.is_empty());
    assert_eq!(
        Socket::send_msg(&*tx, b"12345678", to("/run/scm-dgram-d"), &mut fds),
        Ok(8)
    );
    let (msg, got) = recvmsg(&rx).await;
    assert_eq!(msg, b"12345678");
    assert_eq!(got.len(), 1, "delivered exactly once");
    assert_eq!(tag_of(&got[0]), 3);
    assert!(rx.inner.lock().pending_fds.is_empty());
    UnixSocketState::unregister("/run/scm-dgram-d");
}

#[test]
fn a_message_too_big_ever_keeps_its_fds() {
    let _rx = bound("/run/scm-dgram-e");
    let tx = dgram();
    let huge = vec![0u8; UNIX_STREAM_BUF_MAX + 1];
    let mut fds = vec![tagged(1)];
    assert_eq!(
        Socket::send_msg(&*tx, &huge, to("/run/scm-dgram-e"), &mut fds),
        Err(LxError::EMSGSIZE)
    );
    assert_eq!(fds.len(), 1);
    UnixSocketState::unregister("/run/scm-dgram-e");
}

/// Several threads send to one bound socket at once. All but one pass a
/// descriptor tagged with their own id and message number; the last passes
/// none.
/// Every message must come out with exactly its own descriptors.
fn several_senders(path: &'static str, connected: bool) {
    const SENDERS: i32 = 4;
    const EACH: i32 = 2000;
    let rx = bound(path);
    let mut threads = Vec::new();
    for id in 0..SENDERS {
        threads.push(std::thread::spawn(move || {
            let tx = dgram();
            if connected {
                tx.connect_dgram(path).unwrap();
            }
            let dest = if connected { None } else { to(path) };
            for seq in 0..EACH {
                let tag = (id + 1) * 10_000 + seq;
                let mut fds = if id != SENDERS - 1 {
                    vec![tagged(tag)]
                } else {
                    Vec::new()
                };
                let msg = tag.to_ne_bytes();
                loop {
                    match Socket::send_msg(&*tx, &msg, dest.clone(), &mut fds) {
                        Ok(4) => break,
                        Err(LxError::EAGAIN) => std::thread::yield_now(),
                        other => panic!("send: {:?}", other),
                    }
                }
                assert!(fds.is_empty());
            }
        }));
    }
    let reader = {
        let rx = rx.clone();
        std::thread::spawn(move || {
            for _ in 0..SENDERS * EACH {
                let (msg, got) = async_std::task::block_on(recvmsg(&rx));
                assert_eq!(msg.len(), 4);
                let tag = i32::from_ne_bytes(msg[..4].try_into().unwrap());
                let id = tag / 10_000 - 1;
                if id != SENDERS - 1 {
                    assert_eq!(got.len(), 1, "message {} lost its fd", tag);
                    assert_eq!(tag_of(&got[0]), tag, "message {} got another's fd", tag);
                } else {
                    assert!(
                        got.is_empty(),
                        "fd-less message {} carried {:?}",
                        tag,
                        got.iter().map(tag_of).collect::<Vec<_>>()
                    );
                }
            }
        })
    };
    for t in threads {
        t.join().unwrap();
    }
    reader.join().unwrap();
    assert!(rx.inner.lock().pending_fds.is_empty());
    UnixSocketState::unregister(path);
}

/// Several threads `recvmsg` on one socket at once, as the workers of a
/// server sharing a listening fd's connection do. The descriptors used to
/// be taken by a second call after the read, with the lock let go in
/// between: another reader's read could get there first and close them (a
/// read drops what an earlier read reached and nobody took), or its
/// `recvmsg` could take them, beside the wrong message.
#[test]
fn several_readers_each_get_their_own_message_s_fds() {
    const READERS: i32 = 4;
    const EACH: i32 = 2000;
    let rx = bound("/run/scm-dgram-h");
    let readers: Vec<_> = (0..READERS)
        .map(|_| {
            let rx = rx.clone();
            std::thread::spawn(move || {
                for _ in 0..EACH {
                    let (msg, got) = async_std::task::block_on(recvmsg(&rx));
                    let tag = i32::from_ne_bytes(msg[..4].try_into().unwrap());
                    assert_eq!(got.len(), 1, "message {} lost its fd", tag);
                    assert_eq!(tag_of(&got[0]), tag, "message {} got another's fd", tag);
                }
            })
        })
        .collect();
    let tx = dgram();
    for tag in 0..READERS * EACH {
        let mut fds = vec![tagged(tag)];
        loop {
            match Socket::send_msg(&*tx, &tag.to_ne_bytes(), to("/run/scm-dgram-h"), &mut fds) {
                Ok(4) => break,
                Err(LxError::EAGAIN) => std::thread::yield_now(),
                other => panic!("send: {:?}", other),
            }
        }
    }
    for r in readers {
        r.join().unwrap();
    }
    assert!(rx.inner.lock().pending_fds.is_empty());
    UnixSocketState::unregister("/run/scm-dgram-h");
}

#[test]
fn two_senders_do_not_swap_fds_by_address() {
    several_senders("/run/scm-dgram-f", false);
}

#[test]
fn two_senders_do_not_swap_fds_when_connected() {
    several_senders("/run/scm-dgram-g", true);
}

/// The stream path keeps "the fd arrives with the first byte": a message
/// split by a full queue hands its fds over with the part that went in,
/// once, and the rest of the message carries none.
#[async_std::test]
async fn a_stream_hands_its_fds_to_the_first_part_only() {
    let a = UnixSocketState::new();
    let b = UnixSocketState::new();
    UnixSocketState::connect_pair(&a, &b);
    let filler = vec![0u8; crate::net::MEM_DEFAULT - 2];
    assert_eq!(Socket::write(&*a, &filler, None), Ok(filler.len()));
    let mut fds = vec![tagged(5)];
    assert_eq!(Socket::send_msg(&*a, b"wxyz", None, &mut fds), Ok(2));
    assert!(fds.is_empty());
    let mut buf = vec![0u8; filler.len()];
    let (got, _, none) = Socket::recv_msg(&*b, &mut buf, RecvFlags::NONE).await;
    assert_eq!(got, Ok(filler.len()));
    assert!(none.is_empty());
    assert_eq!(Socket::send_msg(&*a, b"yz", None, &mut fds), Ok(2));
    let mut two = [0u8; 2];
    let (got, _, fds) = Socket::recv_msg(&*b, &mut two, RecvFlags::NONE).await;
    assert_eq!(got, Ok(2));
    assert_eq!(fds.len(), 1);
    assert_eq!(tag_of(&fds[0]), 5);
    let (got, _, fds) = Socket::recv_msg(&*b, &mut two, RecvFlags::NONE).await;
    assert_eq!(got, Ok(2));
    assert!(fds.is_empty());
}
