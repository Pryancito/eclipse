//! `MSG_ZEROCOPY` sends and the `MSG_ERRQUEUE` that tells of them on IP
//! sockets (`ip_recv_error`), and reads into buffers that cannot be
//! written; and the wait after a TCP `setsockopt` for what it makes.

use super::*;
use linux_object::net::MsgHdr;

/// A read from a socket into `len` bytes at `addr`: `Ok` when they can
/// be written (or there are none), else the read's error. Linux copies out
/// of the queue and faults on the copy, so the bytes stay there for the
/// next read: `EFAULT` once something can be read, and until then what any
/// read waits for (`EAGAIN` when it does not wait;
/// `syscall-invalid-buf-ptr.pkt`). Consumed first, they were lost, and the
/// next read waited for bytes that had come.
pub(crate) async fn recv_buf_ok(
    file_like: &Arc<dyn FileLike>,
    addr: usize,
    len: usize,
    dontwait: bool,
) -> LxResult<()> {
    if len == 0 || file_like.as_socket().is_err() {
        return Ok(());
    }
    if kernel_hal::user::user_range_ok_to_write(addr, len) {
        return Ok(());
    }
    let status = file_like.poll(PollEvents::IN)?;
    if !(status.read || status.error || status.hangup) {
        if dontwait || file_like.flags().contains(OpenFlags::NON_BLOCK) {
            return Err(LxError::EAGAIN);
        }
        file_like.async_poll(PollEvents::IN).await?;
    }
    Err(LxError::EFAULT)
}

/// `MSG_ERRQUEUE`.
const MSG_ERRQUEUE: usize = 0x2000;

/// Where a `MSG_ZEROCOPY` send of `len` bytes gathered from `iovs`
/// (`skip` of them left out) on a stream that lends its pages begins a new
/// skb: after each `MAX_SKB_FRAGS` (17) elements, one frag each
/// (`tcp_sendmsg_locked`, `skb_zerocopy_iter_stream`).
pub(super) fn zerocopy_cuts<P: kernel_hal::user::Policy>(
    file_like: &Arc<dyn FileLike>,
    flags: usize,
    skip: usize,
    iovs: &kernel_hal::user::IoVecs<P>,
    len: usize,
) -> Vec<usize> {
    const MSG_ZEROCOPY: usize = 0x400_0000;
    const MAX_SKB_FRAGS: usize = 17;
    let mut cuts = Vec::new();
    let stream = file_like.as_socket().is_ok_and(|s| s.zerocopy_frags());
    if flags & MSG_ZEROCOPY == 0 || skip != 0 || !stream {
        return cuts;
    }
    let (mut at, mut frags) = (0, 0);
    for n in iovs.lens().filter(|&n| n > 0) {
        if frags == MAX_SKB_FRAGS {
            if at >= len {
                break;
            }
            cuts.push(at);
            frags = 0;
        }
        at += n;
        frags += 1;
    }
    cuts
}

impl Syscall<'_> {
    /// [`send_opening`](Self::send_opening) of `data`, gathered from
    /// `iovs` past `skip`: a `MSG_ZEROCOPY` send on a stream whose
    /// elements are frags goes in parts that each end an skb
    /// ([`zerocopy_cuts`]), each but the last pushed and a record of its
    /// own (`tcp_mark_push`). A part not taken whole ends it.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn send_cut<P: kernel_hal::user::Policy>(
        &self,
        file_like: &Arc<dyn FileLike>,
        (data, iovs, skip): (&[u8], &kernel_hal::user::IoVecs<P>, usize),
        endpoint: Option<Endpoint>,
        mode: SendMode,
        flags: usize,
        fds: &mut Vec<Arc<dyn FileLike>>,
        creds: Option<[u8; 12]>,
    ) -> SysResult {
        let mut done = 0;
        for cut in zerocopy_cuts(file_like, flags, skip, iovs, data.len()) {
            let part = &data[done..cut];
            done += self
                .send_opening_now(file_like, part, endpoint.clone(), mode, flags, fds, creds)
                .await?;
            if done != cut {
                return Ok(done);
            }
            file_like.as_socket()?.send_eor();
        }
        let rest = &data[done..];
        Ok(done
            + self
                .send_opening(file_like, rest, endpoint, mode, flags, fds, creds)
                .await?)
    }

    /// After a `setsockopt` of TCP, or of `SO_SNDBUF`: the socket's
    /// `tcp_settle`.
    pub async fn tcp_settle(&self, sockfd: usize, level: usize, optname: usize) {
        if level != 6 && (level, optname) != (1, 7) {
            return;
        }
        let Ok(file_like) = self.linux_process().get_file_like(sockfd.into()) else {
            return;
        };
        if let Ok(sock) = file_like.as_socket() {
            sock.tcp_settle(level, optname).await;
        }
    }

    /// `MSG_ZEROCOPY` on a socket that takes it: a send that queued
    /// something is told of once the peer has it (`tcp_sendmsg_locked`
    /// gives it its number only then).
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn send_opening(
        &self,
        file_like: &Arc<dyn FileLike>,
        data: &[u8],
        endpoint: Option<Endpoint>,
        mode: SendMode,
        flags: usize,
        fds: &mut Vec<Arc<dyn FileLike>>,
        creds: Option<[u8; 12]>,
    ) -> SysResult {
        const MSG_ZEROCOPY: usize = 0x400_0000;
        let sent = self
            .send_opening_now(file_like, data, endpoint, mode, flags, fds, creds)
            .await;
        if flags & MSG_ZEROCOPY != 0 && matches!(sent, Ok(n) if n > 0) {
            file_like.as_socket()?.send_zerocopy();
        }
        sent
    }

    /// `recvmsg` with `MSG_ERRQUEUE` on an IPv4 or IPv6 socket
    /// (`ip_recv_error`): the error queue's oldest, as a control message
    /// and no bytes; `EAGAIN` when it is empty. `None` for any other
    /// `recvmsg`.
    pub(super) fn recv_errqueue(
        &self,
        socket: &dyn Socket,
        msg_addr: Option<usize>,
        hdr: &mut MsgHdr,
        cmsg: CmsgLayout,
        flags: usize,
        rec: &mut [usize; 3],
    ) -> Option<SysResult> {
        if flags & MSG_ERRQUEUE == 0 || !matches!(socket.so_domain(), Some(2) | Some(10)) {
            return None;
        }
        Some(self.recv_errqueue_now(socket, msg_addr, hdr, cmsg, rec))
    }

    fn recv_errqueue_now(
        &self,
        socket: &dyn Socket,
        msg_addr: Option<usize>,
        hdr: &mut MsgHdr,
        cmsg: CmsgLayout,
        rec: &mut [usize; 3],
    ) -> SysResult {
        let Some((messages, cut)) = socket.recv_err_all() else {
            return Err(LxError::EAGAIN);
        };
        let room = if hdr.msg_control.is_null() {
            0
        } else {
            hdr.msg_controllen
        };
        let mut ctl = RecvControl::new(cmsg, room);
        for (level, typ, bytes) in &messages {
            ctl.put(*level, *typ, bytes);
        }
        if !ctl.buf.is_empty() {
            hdr.msg_control.write_array(&ctl.buf)?;
        }
        let ctrunc = if ctl.ctrunc { MSG_CTRUNC } else { 0 };
        // The packet a stamp came with is not read (`MSG_TRUNC`).
        let trunc = if cut { 0x20 } else { 0 };
        let msg_flags = MSG_ERRQUEUE as i32 | ctrunc | trunc;
        (rec[1], rec[2]) = (ctl.used, msg_flags as usize);
        if let Some(m) = msg_addr {
            self.write_msg_controllen(m, ctl.used)?;
            self.write_msg_flags(m, msg_flags)?;
        }
        Ok(0)
    }
}
