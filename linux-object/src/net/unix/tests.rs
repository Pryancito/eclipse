use super::*;
use alloc::string::String;

/// `SIOCINQ`/`FIONREAD` on a listening socket is `EINVAL`.
#[test]
fn a_listening_socket_reports_is_listening() {
    let s = UnixSocketState::new();
    assert!(!Socket::is_listening(&*s));
    Socket::bind(&*s, Endpoint::Unix(String::from("/tmp/inq.sock"))).unwrap();
    Socket::listen(&*s).unwrap();
    assert!(Socket::is_listening(&*s));
}

/// FIOASYNC / F_SETFL(O_ASYNC) used to "succeed" on sockets while the
/// hand-rolled `set_flags` never copied the bit — same silent lie as
/// the missing ASYNC in take_settable before that was fixed.
#[test]
fn set_flags_keeps_o_async_on_a_socket() {
    let s = UnixSocketState::new();
    assert!(!s.flags().contains(OpenFlags::ASYNC));
    let mut f = s.flags();
    f.set(OpenFlags::ASYNC, true);
    s.set_flags(f).unwrap();
    assert!(
        s.flags().contains(OpenFlags::ASYNC),
        "O_ASYNC must survive set_flags so F_GETFL can see it"
    );
    f.set(OpenFlags::ASYNC, false);
    s.set_flags(f).unwrap();
    assert!(!s.flags().contains(OpenFlags::ASYNC));
}

/// A credential record only comes out once the bytes it was stamped on
/// have been read, the earliest applicable one is the one reported, and a
/// `recvmsg` that reads nothing new still gets the last answer -- the same
/// byte/ancillary synchronization `pending_fds` uses.
#[test]
fn credentials_follow_the_bytes_they_were_stamped_on() {
    let s = UnixSocketState::new();
    let first = [1u8; 12];
    let second = [2u8; 12];
    {
        let mut inner = s.inner.lock();
        // Two messages of four bytes each, as `write` would tag them: the
        // offset is the index of the message's FIRST byte.
        inner.pending_creds.push_back((0, first));
        inner.pending_creds.push_back((4, second));
        inner.total_written = 8;
    }
    assert_eq!(
        Socket::recv_creds(&*s),
        None,
        "nothing has been read yet, so no message's credentials are due"
    );
    s.inner.lock().total_read = 4;
    assert_eq!(
        Socket::recv_creds(&*s),
        Some(first),
        "only the first message's bytes are consumed"
    );
    assert_eq!(
        Socket::recv_creds(&*s),
        Some(first),
        "a read that advances nothing keeps the connection's last answer"
    );
    s.inner.lock().total_read = 8;
    assert_eq!(Socket::recv_creds(&*s), Some(second));
    assert!(s.inner.lock().pending_creds.is_empty());
}

/// `listen` / `accept` on `SOCK_DGRAM` is `EOPNOTSUPP` (`unix_listen` /
/// `unix_accept`). They used to succeed (listen) or hang (accept).
#[test]
fn listen_and_accept_refuse_datagram() {
    let s = UnixSocketState::new();
    s.set_socket_type(SocketType::SOCK_DGRAM);
    Socket::bind(&*s, Endpoint::Unix(String::from("/tmp/dgram.sock"))).unwrap();
    assert_eq!(Socket::listen(&*s), Err(LxError::EOPNOTSUPP));
}

#[async_std::test]
async fn accept_on_datagram_is_eopnotsupp() {
    let s = UnixSocketState::new();
    s.set_socket_type(SocketType::SOCK_DGRAM);
    assert_eq!(Socket::accept(&*s).await.err(), Some(LxError::EOPNOTSUPP));
}

/// `listen` without `bind` must be `EINVAL` (`unix_listen`: no local
/// address). It used to mark the socket listening with an empty path.
#[test]
fn listen_without_bind_is_einval() {
    let s = UnixSocketState::new();
    assert_eq!(Socket::listen(&*s), Err(LxError::EINVAL));
    Socket::bind(&*s, Endpoint::Unix(String::from("/tmp/listen.sock"))).unwrap();
    assert!(Socket::listen(&*s).is_ok());
    assert!(s.is_listening());
}

/// Unbound `getsockname` must succeed with an empty path (`unix_getname`
/// returns just `AF_UNIX`). `endpoint()` used to yield `None` → `EINVAL`.
#[test]
fn unbound_endpoint_is_empty_unix_not_none() {
    let s = UnixSocketState::new();
    match s.endpoint() {
        Some(Endpoint::Unix(p)) => assert!(p.is_empty(), "unnamed: empty path"),
        other => panic!("expected Some(Unix(\"\")), got {:?}", other),
    }
    Socket::bind(&*s, Endpoint::Unix(String::from("/tmp/named.sock"))).unwrap();
    match s.endpoint() {
        Some(Endpoint::Unix(p)) => assert_eq!(p, "/tmp/named.sock"),
        other => panic!("expected Some(Unix(/tmp/named.sock)), got {:?}", other),
    }
}

/// `SO_PASSCRED` is off until someone asks for it, it survives being asked
/// for, and it is PER END: chromium's browser turns it on for its own end
/// of the pair and never touches the end it hands to the zygote, so a flag
/// that leaked across would have the child's `recvmsg` carrying
/// credentials nobody asked it to carry.
#[test]
fn passcred_is_off_by_default_and_belongs_to_one_end() {
    let mine = UnixSocketState::new();
    let theirs = UnixSocketState::new();
    UnixSocketState::connect_pair(&mine, &theirs);
    assert!(!Socket::passcred(&*mine));
    assert!(!Socket::passcred(&*theirs));

    assert_eq!(Socket::set_passcred(&*mine, true), Ok(0));
    assert!(Socket::passcred(&*mine));
    assert!(
        !Socket::passcred(&*theirs),
        "the peer never asked for credentials"
    );

    // And it can be turned back off, which is what a zero `optval` means.
    assert_eq!(Socket::set_passcred(&*mine, false), Ok(0));
    assert!(!Socket::passcred(&*mine));
}

/// `SO_TYPE` must report what `socket`/`socketpair` asked for. The default
/// is STREAM; DGRAM/SEQPACKET survive `set_socket_type`.
#[test]
fn socket_type_reports_what_was_asked_for() {
    let s = UnixSocketState::new();
    assert_eq!(Socket::socket_type(&*s), Some(SocketType::SOCK_STREAM));
    s.set_socket_type(SocketType::SOCK_DGRAM);
    assert_eq!(Socket::socket_type(&*s), Some(SocketType::SOCK_DGRAM));
    s.set_socket_type(SocketType::SOCK_SEQPACKET);
    assert_eq!(Socket::socket_type(&*s), Some(SocketType::SOCK_SEQPACKET));
}

/// A second `bind` on an already-bound socket is `EINVAL` (`unix_bind`).
/// It used to overwrite the path and leave the first registry entry.
/// What `sys_connect` relies on to give the client the server's pid for
/// `SO_PEERCRED`: the listener's owner can be read back and copied.
#[test]
fn owner_pid_reads_back_for_the_server_end() {
    let listener = UnixSocketState::new();
    listener.set_owner_pid(42);
    let server_side = UnixSocketState::new();
    assert_eq!(server_side.owner_pid(), 0);
    server_side.set_owner_pid(listener.owner_pid());
    let client = UnixSocketState::new();
    UnixSocketState::connect_pair(&client, &server_side);
    assert_eq!(client.peer_pid(), Some(42));
}

/// `SO_PEERCRED` answers the credentials each end had when the two were
/// wired (`sk_peer_cred`), not the peer's as they are when asked: a client
/// that connected and then `exec`ed a setuid binary used to be seen with
/// the new effective uid, root. The snapshot also outlives the peer.
#[test]
fn peer_credentials_are_the_ones_taken_at_connect() {
    let user = ucred_bytes((4_001, 1_000, 100));
    let root = ucred_bytes((4_001, 0, 0));
    let daemon = ucred_bytes((1, 0, 0));
    let path = "\0peercred-test/snapshot";
    let listener = UnixSocketState::new();
    listener
        .bind_path(String::from(path), BindOwner::KERNEL)
        .unwrap();
    Socket::listen(&*listener).unwrap();
    listener.inner.lock().cred = Some(daemon);
    let client = UnixSocketState::new();
    client.inner.lock().cred = Some(user);
    async_std::task::block_on(UnixSocketState::connect_stream(&client, path)).unwrap();
    let (server_side, _) = async_std::task::block_on(Socket::accept(&*listener)).unwrap();
    let server_side = server_side.as_socket().unwrap();
    assert_eq!(
        client.peer_cred(),
        Some(daemon),
        "the listener's, from listen"
    );
    assert_eq!(server_side.peer_cred(), Some(user));
    // The client's process changes who it is (a setuid exec): the server
    // still sees the credentials it connected with.
    client.inner.lock().cred = Some(root);
    assert_eq!(server_side.peer_cred(), Some(user));
    drop(client);
    assert_eq!(
        server_side.peer_cred(),
        Some(user),
        "kept after the peer goes"
    );
}

#[test]
fn binding_twice_is_einval() {
    let s = UnixSocketState::new();
    Socket::bind(&*s, Endpoint::Unix(String::from("/tmp/once.sock"))).unwrap();
    assert_eq!(
        Socket::bind(&*s, Endpoint::Unix(String::from("/tmp/twice.sock"))),
        Err(LxError::EINVAL)
    );
    assert_eq!(s.bound_path(), "/tmp/once.sock");
}

/// `accept` on a socket that never listened is `EINVAL`. It used to
/// wait (or `EAGAIN`) as if a queue existed.
#[async_std::test]
async fn accept_without_listen_is_einval() {
    let s = UnixSocketState::new();
    assert_eq!(Socket::accept(&*s).await.err(), Some(LxError::EINVAL));
    Socket::bind(&*s, Endpoint::Unix(String::from("/tmp/accept.sock"))).unwrap();
    // Bound but not listening is still EINVAL.
    assert_eq!(Socket::accept(&*s).await.err(), Some(LxError::EINVAL));
}

/// A second `connect` on an already-wired socket is `EISCONN`. It used
/// to rewire the peer and queue another accept. A listening one is
/// `EINVAL`: `unix_stream_connect` answers `EISCONN` only for
/// `TCP_ESTABLISHED`, and every state but `TCP_CLOSE` and that one
/// (`TCP_LISTEN` among them) falls to its `default: err = -EINVAL`.
#[test]
fn a_second_connect_is_eisconn() {
    let fresh = UnixSocketState::new();
    assert!(fresh.may_connect().is_ok());
    let (a, b) = (UnixSocketState::new(), UnixSocketState::new());
    UnixSocketState::connect_pair(&a, &b);
    assert_eq!(a.may_connect(), Err(LxError::EISCONN));
    assert!(a.is_connected());
    let listener = UnixSocketState::new();
    Socket::bind(
        &*listener,
        Endpoint::Unix(String::from("/tmp/eisconn.sock")),
    )
    .unwrap();
    Socket::listen(&*listener).unwrap();
    assert_eq!(listener.may_connect(), Err(LxError::EINVAL));
}

/// Reproduces the X11 connection-setup race: an X client writes its first
/// bytes (the connection setup) immediately after `connect()`, before the
/// server calls `accept()`. With connect-time wiring those bytes must be
/// buffered for the server, not rejected with `ENOTCONN`.
#[test]
fn client_write_before_accept_is_buffered() {
    let server = UnixSocketState::new();
    server.inner.lock().is_listening = true;

    // Simulate what sys_connect now does: create the server-side endpoint,
    // wire it to the client, and queue it for accept().
    let client = UnixSocketState::new();
    let server_side = UnixSocketState::new();
    server_side.set_path(String::from("\0/tmp/.X11-unix/X0"));
    UnixSocketState::connect_pair(&client, &server_side);
    server.push_accept(server_side.clone());

    // Client sends the handshake before the server has accepted.
    let n = Socket::write(&*client, b"x11-setup", None).expect("write before accept");
    assert_eq!(n, 9);

    // The bytes are waiting on the server side; the connection is queued.
    assert_eq!(server_side.inner.lock().buffer.len(), 9);
    assert_eq!(server.inner.lock().accept_queue.len(), 1);
}

/// connect() errno split, as Linux: a PATHNAME nobody bound is ENOENT
/// (no socket file exists); an ABSTRACT name nobody bound is
/// ECONNREFUSED (no file to speak of, "no listener"); a bound-but-not-
/// listening socket is ECONNREFUSED; a listener resolves. The pathname
/// ENOENT is what PulseAudio's stale-socket check needs -- ECONNREFUSED
/// made it unlink a phantom file and refuse to create /run/pulse/native.
#[test]
fn connect_resolution_is_enoent_then_econnrefused_then_ok() {
    let path = String::from("/run/pulse/native-test-resolve");
    assert!(matches!(
        UnixSocketState::resolve_listener(&path),
        Err(LxError::ENOENT)
    ));
    let abstract_name = String::from("\0/tmp/.X11-unix/Xtest-resolve");
    assert!(matches!(
        UnixSocketState::resolve_listener(&abstract_name),
        Err(LxError::ECONNREFUSED)
    ));
    let s = UnixSocketState::new();
    UnixSocketState::register(path.clone(), s.clone()).unwrap();
    assert!(matches!(
        UnixSocketState::resolve_listener(&path),
        Err(LxError::ECONNREFUSED)
    ));
    s.inner.lock().is_listening = true;
    assert!(UnixSocketState::resolve_listener(&path).is_ok());
}

/// A socket with no peer must report `ENOTCONN` on write.
#[test]
fn write_without_peer_is_enotconn() {
    let lone = UnixSocketState::new();
    assert!(matches!(
        Socket::write(&*lone, b"x", None),
        Err(LxError::ENOTCONN)
    ));
}

/// bind registry: register/lookup and duplicate-bind refusal; unregister
/// is identity-checked, so a dying same-path sibling (an accepted socket
/// carries the listener's path, dup() handles do too) can NEVER evict a
/// live listener — that eviction was exactly the bug that made Wayland
/// clients get ECONNREFUSED as soon as the compositor closed its first
/// accepted connection.
#[test]
fn register_lookup_roundtrip() {
    let path = String::from("\0/tmp/.X11-unix/Xtest-reg");
    let s = UnixSocketState::new();
    UnixSocketState::register(path.clone(), s.clone()).unwrap();
    assert!(UnixSocketState::lookup(&path).is_some());

    let s2 = UnixSocketState::new();
    assert!(matches!(
        UnixSocketState::register(path.clone(), s2),
        Err(LxError::EADDRINUSE)
    ));

    // A same-path sibling dying (its Drop calls unregister) must not
    // remove the live listener's entry.
    let sibling = UnixSocketState::new();
    sibling.set_path(path.clone());
    drop(sibling);
    assert!(UnixSocketState::lookup(&path).is_some());

    // Explicit unregister while the listener is alive is a no-op too.
    UnixSocketState::unregister(&path);
    assert!(UnixSocketState::lookup(&path).is_some());

    // Once the listener itself dies, the entry goes with it.
    drop(s);
    assert!(UnixSocketState::lookup(&path).is_none());
}

/// A reader blocked on an empty socket is woken by the peer's write (no
/// retry timer involved — the eventbus subscription must fire).
#[async_std::test]
async fn blocked_read_wakes_on_peer_write() {
    let a = UnixSocketState::new();
    let b = UnixSocketState::new();
    UnixSocketState::connect_pair(&a, &b);

    let reader = {
        let b = b.clone();
        async_std::task::spawn(async move {
            let mut buf = [0u8; 8];
            let (r, _) = Socket::read(&*b, &mut buf).await;
            (r.unwrap(), buf)
        })
    };
    // Give the reader a chance to park on the eventbus first.
    async_std::task::sleep(core::time::Duration::from_millis(20)).await;
    Socket::write(&*a, b"hola", None).unwrap();
    let (n, buf) = reader.await;
    assert_eq!(&buf[..n], b"hola");
}

/// Dropping the last handle of one end must wake and EOF a blocked reader
/// on the other end, even without an explicit shutdown().
#[async_std::test]
async fn blocked_read_eofs_when_peer_drops() {
    let a = UnixSocketState::new();
    let b = UnixSocketState::new();
    UnixSocketState::connect_pair(&a, &b);

    let reader = {
        let b = b.clone();
        async_std::task::spawn(async move {
            let mut buf = [0u8; 8];
            let (r, _) = Socket::read(&*b, &mut buf).await;
            r.unwrap()
        })
    };
    async_std::task::sleep(core::time::Duration::from_millis(20)).await;
    drop(a);
    assert_eq!(reader.await, 0, "peer drop must read as EOF");
}

/// End-to-end: after the server accepts, it reads what the client wrote
/// before the accept, and its reply reaches the client (full duplex).
#[async_std::test]
async fn accept_then_full_duplex() {
    let server = UnixSocketState::new();
    server.inner.lock().is_listening = true;

    let client = UnixSocketState::new();
    let server_side = UnixSocketState::new();
    UnixSocketState::connect_pair(&client, &server_side);
    server.push_accept(server_side);
    Socket::write(&*client, b"ping", None).unwrap();

    let (accepted, _ep) = Socket::accept(&*server).await.unwrap();

    // Server reads the bytes the client sent before accept.
    let mut buf = [0u8; 16];
    let n = accepted.read(&mut buf).await.unwrap();
    assert_eq!(&buf[..n], b"ping");

    // Reply path: server -> client.
    accepted.write(b"pong").unwrap();
    let mut cbuf = [0u8; 16];
    let (r, _) = Socket::read(&*client, &mut cbuf).await;
    assert_eq!(&cbuf[..r.unwrap()], b"pong");
}

/// connect_pair must NOT latch WRITABLE. Even if something else sets it,
/// async_poll(POLLIN) on an empty connected socket must stay Pending
/// without a synchronous wake — otherwise every poll/epoll re-scan busy-
/// spins (or leaked wakers before Drop unsubscribed).
#[test]
fn poll_in_empty_connected_does_not_spuriously_wake() {
    use core::sync::atomic::{AtomicBool, Ordering};
    use core::task::{RawWaker, RawWakerVTable, Waker};

    static WOKE: AtomicBool = AtomicBool::new(false);

    fn raw(ptr: *const ()) -> RawWaker {
        fn clone(ptr: *const ()) -> RawWaker {
            raw(ptr)
        }
        fn wake(_: *const ()) {
            WOKE.store(true, Ordering::SeqCst);
        }
        fn wake_by_ref(_: *const ()) {
            WOKE.store(true, Ordering::SeqCst);
        }
        fn drop(_: *const ()) {}
        RawWaker::new(ptr, &RawWakerVTable::new(clone, wake, wake_by_ref, drop))
    }

    WOKE.store(false, Ordering::SeqCst);
    let a = UnixSocketState::new();
    let b = UnixSocketState::new();
    UnixSocketState::connect_pair(&a, &b);
    assert!(
        a.inner.lock().buffer.is_empty(),
        "precondition: empty receive buffer"
    );
    // Simulate the old connect_pair latch — POLLIN must still ignore it.
    a.inner.lock().eventbus.set(Event::WRITABLE);

    let waker = unsafe { Waker::from_raw(raw(core::ptr::null())) };
    let mut cx = Context::from_waker(&waker);
    let mut fut = UnixPollWait {
        sock: &a,
        events: PollEvents::IN,
        sub_id: None,
        until: None,
        timer: None,
        need: 0,
    };
    match Pin::new(&mut fut).poll(&mut cx) {
        Poll::Pending => {}
        Poll::Ready(Ok(_status)) => {
            panic!("POLLIN on empty connected socket must be Pending, got Ready")
        }
        Poll::Ready(Err(e)) => panic!("unexpected err {:?}", e),
    }
    assert!(
        !WOKE.load(Ordering::SeqCst),
        "latched WRITABLE must not wake a POLLIN-only waiter"
    );
    assert!(
        fut.sub_id.is_some(),
        "POLLIN waiter must retain a bus subscription while Pending"
    );
    let n_after_park = a.inner.lock().eventbus.get_callback_len();
    assert!(n_after_park >= 1, "subscription must be on the bus");

    // Dropping the future (as poll/epoll do every re-scan) must unsubscribe
    // — otherwise each scan leaks a callback and fills the bus.
    drop(fut);
    assert_eq!(
        a.inner.lock().eventbus.get_callback_len(),
        n_after_park - 1,
        "Drop must unsubscribe the parked POLLIN waker"
    );

    // POLLOUT on a connected socket is ready immediately (writable).
    let mut fut_out = UnixPollWait {
        sock: &a,
        events: PollEvents::OUT,
        sub_id: None,
        until: None,
        timer: None,
        need: 0,
    };
    match Pin::new(&mut fut_out).poll(&mut cx) {
        Poll::Ready(Ok(status)) => {
            assert!(status.write, "connected peer ⇒ writable");
        }
        other => panic!("POLLOUT expected Ready(write), got {:?}", other),
    }
}

/// `POLLRDNORM` alone is the streams spelling of "readable". Using
/// `contains(IN)` made `want_read` false, so the
/// `(!want_read && !want_write)` fallback answered Ready on an empty
/// socket — the wait never blocked.
#[test]
fn poll_rdnorm_empty_connected_stays_pending() {
    use core::task::{RawWaker, RawWakerVTable, Waker};

    fn raw(ptr: *const ()) -> RawWaker {
        fn clone(ptr: *const ()) -> RawWaker {
            raw(ptr)
        }
        fn wake(_: *const ()) {}
        fn wake_by_ref(_: *const ()) {}
        fn drop(_: *const ()) {}
        RawWaker::new(ptr, &RawWakerVTable::new(clone, wake, wake_by_ref, drop))
    }

    let a = UnixSocketState::new();
    let b = UnixSocketState::new();
    UnixSocketState::connect_pair(&a, &b);
    let waker = unsafe { Waker::from_raw(raw(core::ptr::null())) };
    let mut cx = Context::from_waker(&waker);
    let mut fut = UnixPollWait {
        sock: &a,
        events: PollEvents::RDNORM,
        sub_id: None,
        until: None,
        timer: None,
        need: 0,
    };
    match Pin::new(&mut fut).poll(&mut cx) {
        Poll::Pending => {}
        Poll::Ready(Ok(_)) => {
            panic!("POLLRDNORM on empty connected socket must be Pending, not Ready")
        }
        Poll::Ready(Err(e)) => panic!("unexpected err {:?}", e),
    }
    assert!(
        fut.sub_id.is_some(),
        "RDNORM waiter must park on READABLE like IN"
    );
}

/// `unix_stream_read_generic`: `if (sk->sk_state != TCP_ESTABLISHED)
/// return -EINVAL;`. A read on a socket that was never connected used to
/// park on the eventbus forever (nothing can ever write to it), or answer
/// EAGAIN on a non-blocking one -- "try again" for a condition that no
/// retry can change. Blocking or not, the answer is EINVAL.
#[async_std::test]
async fn read_on_a_never_connected_socket_is_einval() {
    let lone = UnixSocketState::new();
    let mut buf = [0u8; 8];
    let (r, _) = Socket::read(&*lone, &mut buf).await;
    assert!(matches!(r, Err(LxError::EINVAL)), "blocking: {:?}", r);

    lone.inner.lock().flags |= OpenFlags::NON_BLOCK;
    let (r, _) = Socket::read(&*lone, &mut buf).await;
    assert!(matches!(r, Err(LxError::EINVAL)), "non-blocking: {:?}", r);

    // A listener is not a stream either.
    let listener = UnixSocketState::new();
    listener.inner.lock().is_listening = true;
    let (r, _) = Socket::read(&*listener, &mut buf).await;
    assert!(matches!(r, Err(LxError::EINVAL)), "listener: {:?}", r);
}

/// Linux reports `RCV_SHUTDOWN` as EOF only once the receive queue is
/// empty: bytes the peer sent before `shutdown(SHUT_RD)` are still
/// delivered. Answering 0 straight away dropped them on the floor.
#[async_std::test]
async fn shutdown_rd_delivers_what_was_already_queued_before_eof() {
    let a = UnixSocketState::new();
    let b = UnixSocketState::new();
    UnixSocketState::connect_pair(&a, &b);
    Socket::write(&*a, b"queued", None).unwrap();

    assert!(Socket::shutdown(&*b, 0).is_ok(), "SHUT_RD");
    let mut buf = [0u8; 16];
    let (r, _) = Socket::read(&*b, &mut buf).await;
    assert_eq!(r.unwrap(), 6, "the queued bytes come out first");
    assert_eq!(&buf[..6], b"queued");
    let (r, _) = Socket::read(&*b, &mut buf).await;
    assert_eq!(r.unwrap(), 0, "then EOF, without blocking");
}

/// `unix_shutdown`: `if (mode < SHUT_RD || mode > SHUT_RDWR) return
/// -EINVAL;`. Any other value used to match neither half and return Ok
/// with both halves still open.
#[test]
fn shutdown_refuses_a_how_that_is_not_a_how() {
    let a = UnixSocketState::new();
    let b = UnixSocketState::new();
    UnixSocketState::connect_pair(&a, &b);

    for bogus in [3usize, 0x2a, usize::MAX] {
        assert!(
            matches!(Socket::shutdown(&*a, bogus), Err(LxError::EINVAL)),
            "how={:#x}",
            bogus
        );
    }
    let ai = a.inner.lock();
    assert!(!ai.read_closed && !ai.write_closed, "nothing was shut down");
    drop(ai);
    // The three real values still act: SHUT_WR on one side, and
    // SHUT_RDWR (2, the upper bound of the check) on the other closes
    // both halves at once.
    assert!(Socket::shutdown(&*a, 1).is_ok());
    assert!(a.inner.lock().write_closed);
    assert!(matches!(
        Socket::write(&*a, b"x", None),
        Err(LxError::EPIPE)
    ));
    assert!(Socket::shutdown(&*b, 2).is_ok(), "SHUT_RDWR is a how");
    let bi = b.inner.lock();
    assert!(bi.read_closed && bi.write_closed, "SHUT_RDWR closes both");
}

/// `shutdown(SHUT_RD)` on a listener, then `accept`: Linux answers
/// `EINVAL` (`unix_accept`: no skb and err 0). `shutdown` latches
/// READABLE on the listener's bus, and an `accept` that did not look at
/// `read_closed` found its wait Ready at once and the queue empty, and went
/// round inside one `poll` for ever.
#[test]
fn accept_after_shutdown_rd_returns_instead_of_spinning() {
    extern crate std;
    let server = UnixSocketState::new();
    Socket::bind(
        &*server,
        Endpoint::Unix(String::from("/tmp/accept-shut.sock")),
    )
    .unwrap();
    Socket::listen(&*server).unwrap();
    Socket::shutdown(&*server, 0).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let s2 = server.clone();
    std::thread::spawn(move || {
        let r = async_std::task::block_on(Socket::accept(&*s2)).map(|_| ());
        let _ = tx.send(r);
    });
    let r = rx.recv_timeout(std::time::Duration::from_secs(2));
    assert!(
        r.is_ok(),
        "accept on a shut-down listener never returned (spinning)"
    );
    assert_eq!(r.unwrap().err(), Some(LxError::EINVAL));
}
