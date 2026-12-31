//! What a connection to another program of this machine holds unread
//! before a write waits: 1 MiB, as a Linux connection on `lo` that nobody
//! reads lets it (its buffers do not grow). liburing's
//! recvsend_bundle-inc fills a connection until `EAGAIN` and reads it all
//! back into exactly 1 MiB of buffers; with 4 MiB its read overflowed
//! (`ENOBUFS`).

use super::super::tests::{any, at, stack};
use super::*;
use crate::net::NET_TEST_LOCK as LOCK;

const MIB: usize = 1024 * 1024;

fn stream(link: &Arc<StackLink>) -> ServedTcpSocket {
    let s = ServedTcpSocket::new(link.clone(), false).unwrap();
    FileLike::set_flags(&s, OpenFlags::NON_BLOCK).unwrap();
    s
}

#[test]
fn a_connection_within_this_machine_takes_a_mebibyte_unread_and_no_more() {
    let _lock = LOCK.lock();
    let stack = stack();
    let l = stream(&stack.link);
    assert_eq!(Socket::bind(&l, any(8181)), Ok(0));
    assert_eq!(Socket::listen(&l), Ok(0));
    while stack.told().is_some() {}
    let c = stream(&stack.link);
    let to = Endpoint::Ip(at([127, 0, 0, 1], 8181));
    assert_eq!(
        async_std::task::block_on(Socket::connect(&c, to)),
        Err(LxError::EINPROGRESS)
    );
    let (s, _) = async_std::task::block_on(Socket::accept(&l)).unwrap();

    // One write of 1 MiB before the peer reads goes in whole...
    let whole = alloc::vec![5u8; MIB];
    assert_eq!(Socket::write(&c, &whole, None), Ok(MIB));
    // ...and nothing more does.
    assert_eq!(Socket::write(&c, &[5u8], None), Err(LxError::EAGAIN));
    drop((c, s, l));
    while stack.told().is_some() {}
}
