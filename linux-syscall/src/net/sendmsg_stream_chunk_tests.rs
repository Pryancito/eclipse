//! `sendmsg` of a stream message bigger than one kernel copy (64 KiB) sends
//! all of it, as `unix_stream_sendmsg` does. It used to send the first
//! 64 KiB and return that count, even on a blocking socket with room for the
//! whole message: gVisor `SocketTest.UnixSCMRightsOnlyPassedOnce` sends
//! 1 MiB in one blocking `sendmsg` and expects 1 MiB back.

use super::*;
use crate::on_a_thread::on_a_thread;
use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;
use rcore_fs_ramfs::RamFS;
use zircon_object::task::ROOT_JOB;

const AF_UNIX: usize = 1;
const SOCK_STREAM: usize = 1;

/// Three and a bit kernel copies, cut across two iovecs so that the copies
/// start in the middle of one.
const FIRST: usize = 90_000;
const SECOND: usize = 110_001;

fn byte_at(offset: usize) -> u8 {
    (offset % 251) as u8
}

fn send_big(flags: usize, pid: u64) -> (SysResult, Vec<u8>) {
    let proc = Process::create_with_fixed_id_ext(
        &ROOT_JOB,
        pid,
        "sendmsg-chunks",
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
            own.sys_socketpair(
                AF_UNIX,
                SOCK_STREAM,
                0,
                UserOutPtr::from(sv.as_mut_ptr() as usize),
            )
            .unwrap();
            let message: Vec<u8> = (0..FIRST + SECOND).map(byte_at).collect();
            let iov = [
                message.as_ptr() as usize,
                FIRST,
                message[FIRST..].as_ptr() as usize,
                SECOND,
            ];
            let hdr = [0usize, 0, iov.as_ptr() as usize, 2, 0, 0, 0];
            let sent = own
                .sys_sendmsg(
                    sv[0] as usize,
                    UserInPtr::from(hdr.as_ptr() as usize),
                    flags,
                )
                .await;
            let mut got = Vec::new();
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                match own
                    .sys_recvfrom(
                        sv[1] as usize,
                        UserOutPtr::from(buf.as_mut_ptr() as usize),
                        buf.len(),
                        MSG_DONTWAIT,
                        UserOutPtr::from(0),
                        UserInOutPtr::from(0),
                    )
                    .await
                {
                    Ok(n) if n > 0 => got.extend_from_slice(&buf[..n]),
                    _ => break,
                }
            }
            (sent, got)
        })
    })
}

#[test]
fn a_blocking_stream_sendmsg_past_one_kernel_copy_sends_it_all() {
    let (sent, got) = send_big(0, 43_311);
    assert_eq!(sent, Ok(FIRST + SECOND));
    assert_eq!(got.len(), FIRST + SECOND);
    assert!(got.iter().enumerate().all(|(i, b)| *b == byte_at(i)));
}

/// A non-blocking one takes what the queue has room for too, which here is
/// all of it: the 64 KiB copy is not a limit the caller can see.
#[test]
fn a_non_blocking_one_with_room_for_it_sends_it_all_too() {
    let (sent, got) = send_big(MSG_DONTWAIT, 43_312);
    assert_eq!(sent, Ok(FIRST + SECOND));
    assert!(got.iter().enumerate().all(|(i, b)| *b == byte_at(i)));
    assert_eq!(got.len(), FIRST + SECOND);
}
