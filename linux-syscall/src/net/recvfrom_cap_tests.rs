//! `recv`/`recvfrom` of a message bigger than 64 KiB on a unix seqpacket or
//! datagram socket returns the whole message, as `recvmsg` does. It was
//! capped at `SYSCALL_IO_MAX`, so the first call got 64 KiB and the rest of
//! the message came out of the next one as if it were another.

use super::*;
use crate::on_a_thread::on_a_thread;
use alloc::boxed::Box;
use alloc::vec;
use rcore_fs_ramfs::RamFS;
use zircon_object::task::ROOT_JOB;

const AF_UNIX: usize = 1;
const SOCK_SEQPACKET: usize = 5;

#[test]
fn recvfrom_returns_a_message_past_64_kib_whole() {
    const BIG: usize = 100 * 1024;
    let proc = Process::create_with_fixed_id_ext(
        &ROOT_JOB,
        43_301,
        "recvfrom-cap",
        LinuxProcess::new(RamFS::new(), 0),
    )
    .unwrap();
    let (sent, got, again) = on_a_thread(&proc, |sys| {
        Box::pin(async move {
            let mut own = Syscall {
                thread: sys.thread,
                thread_fn: sys.thread_fn,
                syscall_entry: sys.syscall_entry,
            };
            let mut sv = [0i32; 2];
            own.sys_socketpair(
                AF_UNIX,
                SOCK_SEQPACKET,
                0,
                UserOutPtr::from(sv.as_mut_ptr() as usize),
            )
            .unwrap();
            let message = vec![7u8; BIG];
            let sent = own
                .sys_sendto(
                    sv[0] as usize,
                    UserInPtr::from(message.as_ptr() as usize),
                    BIG,
                    0,
                    UserInPtr::from(0),
                    0,
                )
                .await;
            let mut buf = vec![0u8; 2 * BIG];
            let got = own
                .sys_recvfrom(
                    sv[1] as usize,
                    UserOutPtr::from(buf.as_mut_ptr() as usize),
                    buf.len(),
                    0,
                    UserOutPtr::from(0),
                    UserInOutPtr::from(0),
                )
                .await;
            // Nothing is left over to pass for a second message.
            let again = own
                .sys_recvfrom(
                    sv[1] as usize,
                    UserOutPtr::from(buf.as_mut_ptr() as usize),
                    buf.len(),
                    MSG_DONTWAIT,
                    UserOutPtr::from(0),
                    UserInOutPtr::from(0),
                )
                .await;
            (sent, got, again)
        })
    });
    assert_eq!(sent, Ok(BIG));
    assert_eq!(got, Ok(BIG), "the whole message in one recvfrom");
    assert_eq!(again, Err(LxError::EAGAIN));
}
