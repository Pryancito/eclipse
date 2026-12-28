//! `MSG_OOB` on a unix socket is `EOPNOTSUPP`, as in a Linux kernel without
//! `CONFIG_AF_UNIX_OOB` and on every unix datagram and seqpacket socket.
//!
//! LTP `cve-2025-38236` (Linux 32ca245464e1, "af_unix: Don't leave
//! consecutive consumed OOB skbs") sends one byte `MSG_OOB` and expects a
//! plain `recv` not to see it. Here the flag was not looked at: the byte went
//! into the stream as an ordinary one, the plain `recv` read it, and the
//! `recv(MSG_OOB)` after it waited for ordinary data for ever.

use super::*;
use crate::on_a_thread::on_a_thread;
use alloc::boxed::Box;
use rcore_fs_ramfs::RamFS;
use zircon_object::task::ROOT_JOB;

const AF_UNIX: usize = 1;
const SOCK_STREAM: usize = 1;
const SOCK_DGRAM: usize = 2;
const SOCK_SEQPACKET: usize = 5;

/// For a socketpair of `ty`: `send(MSG_OOB)`, `recv(MSG_OOB)` on an empty
/// socket, `recvmsg(MSG_OOB)`, `sendmsg(MSG_OOB)`, and then what a plain
/// non-blocking `recv` finds (nothing: the refused byte was not queued).
fn oob_on(ty: usize, id: u64) -> [SysResult; 5] {
    let proc = Process::create_with_fixed_id_ext(
        &ROOT_JOB,
        id,
        "unix-oob",
        LinuxProcess::new(RamFS::new(), 0),
    )
    .unwrap();
    on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            let mut own = Syscall {
                thread: sys.thread,
                thread_fn: sys.thread_fn,
                syscall_entry: sys.syscall_entry,
            };
            let mut sv = [0i32; 2];
            own.sys_socketpair(AF_UNIX, ty, 0, UserOutPtr::from(sv.as_mut_ptr() as usize))
                .unwrap();
            let (a, b) = (sv[0] as usize, sv[1] as usize);
            let byte = [b'C'];
            let mut buf = [0u8; 8];
            let send = own
                .sys_sendto(
                    a,
                    UserInPtr::from(byte.as_ptr() as usize),
                    1,
                    MSG_OOB,
                    UserInPtr::from(0),
                    0,
                )
                .await;
            let recv = own
                .sys_recvfrom(
                    b,
                    UserOutPtr::from(buf.as_mut_ptr() as usize),
                    buf.len(),
                    MSG_OOB,
                    UserOutPtr::from(0),
                    UserInOutPtr::from(0),
                )
                .await;
            // A native `struct msghdr` and `struct iovec`, byte for byte.
            let iov = [byte.as_ptr() as usize, 1];
            let hdr = [0, 0, iov.as_ptr() as usize, 1, 0, 0, 0usize];
            let sendmsg = own
                .sys_sendmsg(a, UserInPtr::from(hdr.as_ptr() as usize), MSG_OOB)
                .await;
            let mut out = [0u8; 8];
            let oiov = [out.as_mut_ptr() as usize, out.len()];
            let mut rhdr = [0, 0, oiov.as_ptr() as usize, 1, 0, 0, 0usize];
            let recvmsg = own
                .sys_recvmsg(b, UserInOutPtr::from(rhdr.as_mut_ptr() as usize), MSG_OOB)
                .await;
            let plain = own
                .sys_recvfrom(
                    b,
                    UserOutPtr::from(buf.as_mut_ptr() as usize),
                    buf.len(),
                    MSG_DONTWAIT,
                    UserOutPtr::from(0),
                    UserInOutPtr::from(0),
                )
                .await;
            [send, recv, sendmsg, recvmsg, plain]
        })
    })
}

#[test]
fn msg_oob_on_a_unix_stream_is_refused_and_queues_nothing() {
    let [send, recv, sendmsg, recvmsg, plain] = oob_on(SOCK_STREAM, 43_401);
    assert_eq!(send, Err(LxError::EOPNOTSUPP), "send(MSG_OOB)");
    // Not a wait for ordinary data that never comes.
    assert_eq!(recv, Err(LxError::EOPNOTSUPP), "recv(MSG_OOB)");
    assert_eq!(sendmsg, Err(LxError::EOPNOTSUPP), "sendmsg(MSG_OOB)");
    assert_eq!(recvmsg, Err(LxError::EOPNOTSUPP), "recvmsg(MSG_OOB)");
    // The out-of-band byte did not slip into the stream.
    assert_eq!(plain, Err(LxError::EAGAIN), "a plain recv finds nothing");
}

#[test]
fn msg_oob_on_unix_datagram_and_seqpacket_is_refused() {
    for (ty, id) in [(SOCK_DGRAM, 43_402), (SOCK_SEQPACKET, 43_403)] {
        let [send, recv, sendmsg, recvmsg, plain] = oob_on(ty, id);
        assert_eq!(send, Err(LxError::EOPNOTSUPP), "type {} send", ty);
        assert_eq!(recv, Err(LxError::EOPNOTSUPP), "type {} recv", ty);
        assert_eq!(sendmsg, Err(LxError::EOPNOTSUPP), "type {} sendmsg", ty);
        assert_eq!(recvmsg, Err(LxError::EOPNOTSUPP), "type {} recvmsg", ty);
        assert_eq!(plain, Err(LxError::EAGAIN), "type {} nothing queued", ty);
    }
}
