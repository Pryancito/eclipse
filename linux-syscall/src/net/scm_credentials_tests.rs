//! `SCM_CREDENTIALS` on a unix socket, sent and received as Linux's
//! `__scm_send`, `scm_check_creds`, `maybe_add_creds` and `scm_recv` do:
//! what a sender may say it is, what a message says when its sender said
//! nothing, and where the credentials sit in what `recvmsg` hands back.

use super::*;
use crate::on_a_thread::on_a_thread;
use alloc::boxed::Box;
use alloc::vec::Vec;
use rcore_fs_ramfs::RamFS;
use zircon_object::task::ROOT_JOB;

const AF_UNIX: usize = 1;
const SOCK_STREAM: usize = 1;
const SOL_SOCKET: usize = 1;

fn ucred(pid: i32, uid: u32, gid: u32) -> [u8; 12] {
    let mut rec = [0u8; 12];
    rec[..4].copy_from_slice(&pid.to_ne_bytes());
    rec[4..8].copy_from_slice(&uid.to_ne_bytes());
    rec[8..].copy_from_slice(&gid.to_ne_bytes());
    rec
}

/// A control buffer of one `SCM_CREDENTIALS` message carrying `payload`.
fn creds_cmsg(payload: &[u8]) -> Vec<u8> {
    let mut ctrl = Vec::new();
    ctrl.extend_from_slice(&((CMSG_HDR_LEN + payload.len()) as u64).to_ne_bytes());
    ctrl.extend_from_slice(&(SOL_SOCKET as i32).to_ne_bytes());
    ctrl.extend_from_slice(&SCM_CREDENTIALS.to_ne_bytes());
    ctrl.extend_from_slice(payload);
    ctrl.resize((ctrl.len() + 7) & !7, 0);
    ctrl
}

async fn send(s: &mut Syscall<'_>, fd: i32, ctrl: &[u8]) -> SysResult {
    let byte = [b'x'];
    let iov = [byte.as_ptr() as usize, 1];
    let hdr = [
        0,
        0,
        iov.as_ptr() as usize,
        1,
        if ctrl.is_empty() {
            0
        } else {
            ctrl.as_ptr() as usize
        },
        ctrl.len(),
        0,
    ];
    s.sys_sendmsg(fd as usize, UserInPtr::from(hdr.as_ptr() as usize), 0)
        .await
}

/// `recvmsg` of one byte with a 64-byte control buffer: the bytes it says
/// it wrote there, and the `msg_controllen` it reported.
async fn recv(s: &mut Syscall<'_>, fd: i32, room: usize) -> (Vec<u8>, usize) {
    let mut got = [0u8; 1];
    let iov = [got.as_mut_ptr() as usize, 1];
    let mut ctrl = [0u8; 64];
    let mut hdr = [
        0,
        0,
        iov.as_ptr() as usize,
        1,
        ctrl.as_mut_ptr() as usize,
        room,
        0,
    ];
    s.sys_recvmsg(
        fd as usize,
        UserInOutPtr::from(hdr.as_mut_ptr() as usize),
        0,
    )
    .await
    .unwrap();
    (ctrl[..hdr[5].min(64)].to_vec(), hdr[5])
}

fn passcred(s: &mut Syscall<'_>, fd: i32) {
    let on = 1i32.to_ne_bytes();
    s.sys_setsockopt(
        fd as usize,
        SOL_SOCKET,
        SO_PASSCRED,
        UserInPtr::from(on.as_ptr() as usize),
        4,
    )
    .unwrap();
}

fn run<T: Send + 'static>(
    pid: u64,
    f: impl FnOnce(
            Syscall<'_>,
            [i32; 2],
        ) -> core::pin::Pin<Box<dyn core::future::Future<Output = T> + Send + '_>>
        + Send
        + 'static,
) -> T {
    let proc = Process::create_with_fixed_id_ext(
        &ROOT_JOB,
        pid,
        "scm-creds",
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
            f(own, sv).await
        })
    })
}

/// What a sender may say it is: itself always; another pid that exists
/// with `CAP_SYS_ADMIN`, and `ESRCH` for one that does not; a message of
/// the wrong length is `EINVAL` (gVisor `CredPassNonexistentPID`,
/// `NoDataCredPass`). Without the capability, another pid is `EPERM`
/// (`CredPassDifferentPIDUnprivileged`).
#[test]
fn a_sender_may_name_itself_or_with_cap_sys_admin_a_process_that_exists() {
    let answers = run(43_601, |mut s, sv| {
        Box::pin(async move {
            let me = ucred(43_601, 0, 0);
            let other = ucred(43_602, 0, 0);
            let nobody = ucred(-1, 0, 0);
            let _other = Process::create_with_fixed_id_ext(
                &ROOT_JOB,
                43_602,
                "other",
                LinuxProcess::new(RamFS::new(), 0),
            )
            .unwrap();
            let a = send(&mut s, sv[0], &creds_cmsg(&me)).await;
            let b = send(&mut s, sv[0], &creds_cmsg(&other)).await;
            let c = send(&mut s, sv[0], &creds_cmsg(&nobody)).await;
            let d = send(&mut s, sv[0], &creds_cmsg(&[])).await;
            s.linux_process()
                .change_capabilities(|caps| {
                    caps.effective &= !(1u64 << linux_object::process::CAP_SYS_ADMIN);
                    Ok(())
                })
                .unwrap();
            let e = send(&mut s, sv[0], &creds_cmsg(&other)).await;
            let f = send(&mut s, sv[0], &creds_cmsg(&me)).await;
            [a, b, c, d, e, f]
        })
    });
    assert_eq!(
        answers,
        [
            Ok(1),
            Ok(1),
            Err(LxError::ESRCH),
            Err(LxError::EINVAL),
            Err(LxError::EPERM),
            Ok(1)
        ]
    );
}

/// The receiver reads the credentials the sender gave, first in the
/// control buffer and on `CMSG_SPACE` (gVisor `BasicCredPassDifferentPID`,
/// `CredPassNoMsgCtrunc`); bytes written while neither end had
/// `SO_PASSCRED` say pid 0 and the overflow ids
/// (`SendNullCredsBeforeSoPassCredRecvEnd`); and a buffer with room for
/// the header alone gets the header, cut (`CredPassNoSpaceMsgCtrunc`).
#[test]
fn the_receiver_reads_what_was_given_or_nobody() {
    let (given, quiet, cut) = run(43_611, |mut s, sv| {
        Box::pin(async move {
            send(&mut s, sv[0], &[]).await.unwrap();
            passcred(&mut s, sv[1]);
            let quiet = recv(&mut s, sv[1], 64).await;
            let _other = Process::create_with_fixed_id_ext(
                &ROOT_JOB,
                43_612,
                "other",
                LinuxProcess::new(RamFS::new(), 0),
            )
            .unwrap();
            send(&mut s, sv[0], &creds_cmsg(&ucred(43_612, 0, 0)))
                .await
                .unwrap();
            let given = recv(&mut s, sv[1], 64).await;
            send(&mut s, sv[0], &[]).await.unwrap();
            let cut = recv(&mut s, sv[1], 16).await;
            (given, quiet, cut)
        })
    });
    assert_eq!(given.1, 32, "CMSG_SPACE of a ucred");
    assert_eq!(given.0[16..28], ucred(43_612, 0, 0));
    assert_eq!(quiet.0[16..28], ucred(0, 65534, 65534));
    assert_eq!(cut.1, 16);
    assert_eq!(u64::from_ne_bytes(cut.0[..8].try_into().unwrap()), 16);
}
