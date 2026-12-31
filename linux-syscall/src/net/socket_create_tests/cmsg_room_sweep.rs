//! `recvmsg` of a message carrying three descriptors, with every control
//! room from none to more than enough, on each unix socket type. As
//! `scm_detach_fds`: what fits is installed and reported, the rest is
//! dropped with `MSG_CTRUNC`, the byte still arrives, and no descriptor
//! ends up in the table without the program being told of it.

use super::*;
use crate::net::{CMSG_HDR_LEN, MSG_CTRUNC, SCM_RIGHTS, SOL_SOCKET_LEVEL};
use alloc::vec::Vec;

#[test]
fn every_control_room_installs_exactly_the_descriptors_it_reports() {
    let proc = a_process(52_431);
    let bad = on_a_thread(&proc, |sys| {
        Box::pin(async move {
            let mut s = own(sys);
            let mut bad = Vec::new();
            for kind in [1usize, 2, 5] {
                for room in 0..=48usize {
                    let mut sv = [0i32; 2];
                    let mut pass = [0i32; 2];
                    for out in [&mut sv, &mut pass] {
                        s.sys_socketpair(1, kind, 0, UserOutPtr::from(out.as_mut_ptr() as usize))
                            .unwrap();
                    }
                    let fds = [pass[0], pass[1], sv[0]];
                    let mut cmsg = [0u8; 32];
                    cmsg[..8].copy_from_slice(&((CMSG_HDR_LEN + 12) as u64).to_ne_bytes());
                    cmsg[8..12].copy_from_slice(&SOL_SOCKET_LEVEL.to_ne_bytes());
                    cmsg[12..16].copy_from_slice(&SCM_RIGHTS.to_ne_bytes());
                    for (i, fd) in fds.iter().enumerate() {
                        cmsg[16 + i * 4..20 + i * 4].copy_from_slice(&fd.to_ne_bytes());
                    }
                    let byte = [b'x'];
                    let iov = [byte.as_ptr() as usize, 1];
                    let hdr = [
                        0,
                        0,
                        iov.as_ptr() as usize,
                        1,
                        cmsg.as_ptr() as usize,
                        CMSG_HDR_LEN + 12,
                        0,
                    ];
                    let sent = s
                        .sys_sendmsg(sv[0] as usize, UserInPtr::from(hdr.as_ptr() as usize), 0)
                        .await;
                    assert_eq!(sent, Ok(1), "kind {}", kind);

                    let before = s.linux_process().file_count();
                    let mut got = [0u8; 1];
                    let back = [got.as_mut_ptr() as usize, 1];
                    let mut ctrl = [0xa5u8; 64];
                    let mut rhdr = [
                        0,
                        0,
                        back.as_ptr() as usize,
                        1,
                        ctrl.as_mut_ptr() as usize,
                        room,
                        0,
                    ];
                    let ret = s
                        .sys_recvmsg(
                            sv[1] as usize,
                            UserInOutPtr::from(rhdr.as_mut_ptr() as usize),
                            0,
                        )
                        .await;
                    let added = s.linux_process().file_count() - before;
                    let fit = if room >= CMSG_HDR_LEN {
                        ((room - CMSG_HDR_LEN) / 4).min(3)
                    } else {
                        0
                    };
                    let ctrunc = rhdr[6] as i32 & MSG_CTRUNC != 0;
                    let said = if rhdr[5] >= CMSG_HDR_LEN {
                        let len = u64::from_ne_bytes(ctrl[..8].try_into().unwrap()) as usize;
                        (len.saturating_sub(CMSG_HDR_LEN)) / 4
                    } else {
                        0
                    };
                    let what = (kind, room, ret, got[0], added, said, ctrunc, rhdr[5]);
                    if ret != Ok(1)
                        || got[0] != b'x'
                        || added != fit
                        || said != fit
                        || ctrunc != (fit < 3)
                        || rhdr[5] > room
                        || ctrl[room..].iter().any(|&b| b != 0xa5)
                    {
                        bad.push(what);
                    }
                    // Each one reported is a live descriptor of this table.
                    for i in 0..said {
                        let at = 16 + i * 4;
                        let fd = i32::from_ne_bytes(ctrl[at..at + 4].try_into().unwrap());
                        if s.sys_close(FileDesc::from(fd as usize)).is_err() {
                            bad.push(what);
                        }
                    }
                    for fd in [sv[0], sv[1], pass[0], pass[1]] {
                        s.sys_close(FileDesc::from(fd as usize)).unwrap();
                    }
                }
            }
            bad
        })
    });
    assert_eq!(
        bad,
        [],
        "(kind, room, ret, byte, installed, reported, ctrunc, controllen)"
    );
}
