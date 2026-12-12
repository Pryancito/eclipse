//! The accept queue of a unix listener is bounded by its `listen` backlog,
//! as `unix_recvq_full` bounds it. It used to take every connection, so a
//! loop of connect-and-close against a listener that never accepts grew the
//! kernel heap without bound.

extern crate std;

use super::*;

fn listener(path: &str, backlog: u16) -> Arc<UnixSocketState> {
    let server = UnixSocketState::new();
    server
        .bind_path(String::from(path), BindOwner::KERNEL)
        .unwrap();
    Socket::listen_backlog(&*server, backlog).unwrap();
    server
}

fn nonblocking_client() -> Arc<UnixSocketState> {
    let c = UnixSocketState::new();
    FileLike::set_flags(&*c, OpenFlags::RDWR | OpenFlags::NON_BLOCK).unwrap();
    c
}

#[test]
fn a_full_queue_refuses_a_nonblocking_connect_with_eagain() {
    let path = "\0backlog-test/eagain";
    let server = listener(path, 1);
    let connect = |c: &Arc<UnixSocketState>| {
        async_std::task::block_on(UnixSocketState::connect_stream(c, path))
    };
    let (a, b, c) = (
        nonblocking_client(),
        nonblocking_client(),
        nonblocking_client(),
    );
    // Linux takes backlog + 1 before the queue counts as full.
    assert_eq!(connect(&a), Ok(()));
    assert_eq!(connect(&b), Ok(()));
    assert_eq!(connect(&c), Err(LxError::EAGAIN));
    assert!(!c.is_connected(), "a refused connect wires nothing");
    assert_eq!(server.inner.lock().accept_queue.len(), 2);
    // An accept makes room again.
    async_std::task::block_on(Socket::accept(&*server)).unwrap();
    assert_eq!(connect(&c), Ok(()));
}

#[test]
fn a_blocking_connect_waits_for_an_accept() {
    let path = "\0backlog-test/wait";
    let server = listener(path, 0);
    let first = UnixSocketState::new();
    async_std::task::block_on(UnixSocketState::connect_stream(&first, path)).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let second = UnixSocketState::new();
    let waiting = second.clone();
    std::thread::spawn(move || {
        let r = async_std::task::block_on(UnixSocketState::connect_stream(&waiting, path));
        let _ = tx.send(r);
    });
    assert!(
        rx.recv_timeout(std::time::Duration::from_millis(200))
            .is_err(),
        "a connect to a full queue went in"
    );
    async_std::task::block_on(Socket::accept(&*server)).unwrap();
    let r = rx.recv_timeout(std::time::Duration::from_secs(5));
    assert_eq!(
        r,
        Ok(Ok(())),
        "the accept did not let the waiting connect in"
    );
    assert!(second.is_connected());
}

#[test]
fn a_waiting_connect_learns_that_the_listener_went() {
    let path = "\0backlog-test/gone";
    let server = listener(path, 0);
    let first = UnixSocketState::new();
    async_std::task::block_on(UnixSocketState::connect_stream(&first, path)).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let second = UnixSocketState::new();
        let r = async_std::task::block_on(UnixSocketState::connect_stream(&second, path));
        let _ = tx.send(r);
    });
    std::thread::sleep(std::time::Duration::from_millis(100));
    drop(server);
    let r = rx.recv_timeout(std::time::Duration::from_secs(5));
    assert_eq!(r, Ok(Err(LxError::ECONNREFUSED)));
    // The unaccepted connection went with the listener.
    let mut buf = [0u8; 1];
    let (n, _) = async_std::task::block_on(Socket::read(&*first, &mut buf));
    assert_eq!(n, Ok(0));
}
