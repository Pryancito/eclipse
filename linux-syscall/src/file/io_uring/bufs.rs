//! Requests that take their buffers from a group (`IOSQE_BUFFER_SELECT`):
//! classic provided buffers and buffer rings, bundles and multishot receives.

use super::*;

impl Syscall<'_> {
    /// A read with `IOSQE_BUFFER_SELECT`: into a buffer the kernel was given
    /// (`IORING_OP_PROVIDE_BUFFERS`), named in the completion.
    pub(super) async fn issue_selected(
        &mut self,
        ring: &Arc<Ring>,
        req: &Req,
        fd: FileDesc,
        inline: bool,
    ) -> Issued {
        let sqe = req.sqe;
        let file = req.file.clone().unwrap();
        // On the worker, wait for the file first: a request that waits
        // holding its buffer would leave the next one without it.
        if !inline && can_wait(&file) && !file.flags().non_block() {
            let r = Ready::new(&file, PollEvents::IN).await;
            let _ = r;
        }
        // The most the transfer may take: the one iovec's length for
        // `READV` and `RECVMSG` (`io_iov_buffer_select_prep`), else `len`.
        let want = match sqe.opcode() {
            op::READV => {
                if sqe.len() != 1 {
                    return Issued::Done(neg(LxError::EINVAL), 0);
                }
                match UserInPtr::<[u64; 2]>::from(sqe.addr() as usize).read() {
                    Ok(v) => v[1] as usize,
                    Err(e) => return Issued::Done(neg(e.into()), 0),
                }
            }
            op::RECVMSG => 0,
            _ => sqe.len() as usize,
        };
        let pick = match pick_buffer(ring, sqe.buf_index(), want) {
            Ok(p) => p,
            Err(e) => return Issued::Done(neg(e), 0),
        };
        let (addr, len) = (pick.addr as usize, pick.len as usize);
        let r = match sqe.opcode() {
            op::READ | op::READV => self.plain_read(fd, addr, len, sqe.off()).await,
            op::RECV => {
                self.sys_recvfrom(
                    fd.into(),
                    addr.into(),
                    len,
                    sqe.op_flags() as usize,
                    0.into(),
                    0.into(),
                )
                .await
            }
            op::RECVMSG => {
                self.recvmsg_picked(fd, sqe.addr() as usize, addr, len, sqe.op_flags() as usize)
                    .await
            }
            _ => Err(LxError::EINVAL),
        };
        match r {
            Ok(n) => Issued::Done(n as i32, commit_buffer(ring, &pick, n)),
            Err(e) => {
                recycle_buffer(ring, pick);
                Issued::Done(neg(e), 0)
            }
        }
    }

    /// Receive into the buffers of a bundle, in order, as one `recvmsg`.
    pub(super) async fn recv_into_bundle(
        &mut self,
        fd: FileDesc,
        picks: &[Pick],
        flags: usize,
    ) -> SysResult {
        let parts: Vec<(usize, usize)> = picks
            .iter()
            .map(|p| (p.addr as usize, p.len as usize))
            .collect();
        let iovs = kernel_hal::user::IoVecs::parts(&parts);
        let h = linux_object::net::MsgHdr::from_parts(0, 0, 0, 0, 0, 0, 0);
        self.recvmsg_into(fd.into(), None, h, iovs, flags, &mut [0; 3])
            .await
    }

    /// A `RECV` bundle (`IORING_RECVSEND_BUNDLE`): one receive into every
    /// buffer the group has, the first's id in the completion.
    pub(super) async fn issue_recv_bundle(
        &mut self,
        ring: &Arc<Ring>,
        req: &Req,
        fd: FileDesc,
        inline: bool,
    ) -> Issued {
        let sqe = req.sqe;
        let file = req.file.clone().unwrap();
        let dontwait = sqe.op_flags() as usize & MSG_DONTWAIT != 0;
        loop {
            // On the worker, wait for data first, holding no buffer; an
            // O_NONBLOCK socket waits too, only MSG_DONTWAIT does not.
            if !inline && !dontwait && can_wait(&file) {
                let _ = Ready::new(&file, PollEvents::IN).await;
            }
            let picks = match pick_bundle(ring, sqe.buf_index(), sqe.len() as usize) {
                Ok(p) => p,
                Err(e) => return Issued::Done(neg(e), 0),
            };
            let flags = sqe.op_flags() as usize | MSG_DONTWAIT;
            return match self.recv_into_bundle(fd, &picks, flags).await {
                Ok(n) => {
                    let (f, _) = commit_bundle(ring, &picks, n);
                    Issued::Done(n as i32, f)
                }
                Err(LxError::EAGAIN) if !dontwait => {
                    recycle_bundle(ring, picks);
                    if inline {
                        Issued::WouldBlock
                    } else {
                        continue;
                    }
                }
                Err(e) => {
                    recycle_bundle(ring, picks);
                    Issued::Done(neg(e), 0)
                }
            };
        }
    }

    /// `SEND` with a selected buffer: the buffer's bytes, its id in the
    /// completion. A bundle (`IORING_RECVSEND_BUNDLE`) sends every buffer
    /// the group has, whole (`MSG_WAITALL`), and goes on, flagged
    /// `IORING_CQE_F_MORE`, while more are put in; the completion without
    /// it comes when the group is empty (`io_send_finish`).
    pub(super) async fn issue_send_selected(
        &mut self,
        ring: &Arc<Ring>,
        req: &Req,
        fd: usize,
        inline: bool,
    ) -> Issued {
        let sqe = req.sqe;
        let bundle = sqe.ioprio() as u32 & IORING_RECVSEND_BUNDLE != 0;
        let rflags = sqe.ioprio() as u32;
        if rflags & !(IORING_RECVSEND_POLL_FIRST | IORING_RECVSEND_BUNDLE) != 0 || sqe.addr() != 0 {
            return Issued::Done(neg(LxError::EINVAL), 0);
        }
        let group = sqe.buf_index();
        let mut flags = sqe.op_flags() as usize;
        if bundle {
            flags |= MSG_WAITALL;
        }
        if inline {
            flags |= MSG_DONTWAIT;
        }
        let (dest, dlen) = (sqe.off() as usize, sqe.addr_len() as usize);
        loop {
            let picks = if bundle {
                pick_bundle(ring, group, sqe.len() as usize)
            } else {
                pick_buffer(ring, group, sqe.len() as usize).map(|p| alloc::vec![p])
            };
            let picks = match picks {
                Ok(p) => p,
                Err(e) => return Issued::Done(neg(e), 0),
            };
            let mut sent = 0usize;
            let mut err = None;
            for p in picks.iter() {
                let mut off = 0usize;
                while off < p.len as usize {
                    let r = self
                        .sys_sendto(
                            fd,
                            (p.addr as usize + off).into(),
                            p.len as usize - off,
                            flags,
                            dest.into(),
                            dlen,
                        )
                        .await;
                    match r {
                        Ok(n) if n > 0 => off += n,
                        Ok(_) => break,
                        Err(e) => {
                            err = Some(e);
                            break;
                        }
                    }
                    if !bundle {
                        break;
                    }
                }
                sent += off;
                if err.is_some() || off < p.len as usize {
                    break;
                }
            }
            if sent == 0 {
                recycle_bundle(ring, picks);
                return match err {
                    Some(LxError::EAGAIN) if inline => Issued::WouldBlock,
                    Some(e) => Issued::Done(neg(e), 0),
                    None => Issued::Done(0, 0),
                };
            }
            let (f, empty) = commit_bundle(ring, &picks, sent);
            // A bundle goes on while its group has buffers (`io_send_finish`):
            // what went out is posted with `IORING_CQE_F_MORE`, and the rest
            // waits for room in the socket, in the worker when this ran
            // inline.
            let again = matches!(err, None | Some(LxError::EAGAIN));
            if !bundle || empty || !again {
                return Issued::Done(sent as i32, f);
            }
            let more = ring.post_more(Cqe {
                user_data: req.user_data(),
                res: sent as i32,
                flags: f | IORING_CQE_F_MORE,
                big: [0; 2],
            });
            if !more {
                return Issued::Done(sent as i32, f);
            }
            if inline {
                return Issued::WouldBlock;
            }
        }
    }

    /// A `recvmsg` whose bytes go to a picked buffer: the header is the
    /// caller's (name, control, flags), its iovec at most one entry whose
    /// address is not used.
    pub(super) async fn recvmsg_picked(
        &mut self,
        fd: FileDesc,
        msg: usize,
        addr: usize,
        len: usize,
        flags: usize,
    ) -> SysResult {
        let hdr = self.read_msghdr(msg)?;
        if hdr.msg_iovlen > 1 {
            return Err(LxError::EINVAL);
        }
        let iovs = kernel_hal::user::IoVecs::single(addr, len);
        self.recvmsg_into(fd.into(), Some(msg), hdr, iovs, flags, &mut [0; 3])
            .await
    }

    /// One shot of a multishot `RECVMSG` into the picked buffer at `buf`:
    /// `struct io_uring_recvmsg_out { u32 namelen, controllen, payloadlen,
    /// flags; }`, then `namelen` bytes of room for the name, `controllen` of
    /// room for the control messages, then the payload
    /// (`io_recvmsg_multishot`). The byte count of all of it and whether no
    /// payload came (which ends the multishot), or the error.
    pub(super) async fn recvmsg_out(
        &mut self,
        fd: FileDesc,
        user: &linux_object::net::MsgHdr,
        buf: usize,
        len: usize,
        flags: usize,
    ) -> LxResult<(usize, bool)> {
        let (nl, cl) = (user.msg_namelen as usize, user.msg_controllen);
        let hdr = 16 + nl + cl;
        if len < hdr {
            return Err(LxError::EFAULT);
        }
        let name = if nl > 0 { buf + 16 } else { 0 };
        let ctl = if cl > 0 { buf + 16 + nl } else { 0 };
        let h = linux_object::net::MsgHdr::from_parts(name, nl as u32, 0, 0, ctl, cl, 0);
        let iovs = kernel_hal::user::IoVecs::single(buf + hdr, len - hdr);
        let mut rec = [0usize; 3];
        // `payloadlen` is a datagram's whole length, past what fits: the
        // receive is asked with `MSG_TRUNC`, as `io_recvmsg_multishot` does.
        // A stream's would throw its bytes away.
        let dgram = self
            .linux_process()
            .get_file_like(fd)
            .ok()
            .and_then(|f| f.as_socket().ok().map(|s| s.socket_type()))
            .is_some_and(|t| !matches!(t, Some(linux_object::net::SocketType::SOCK_STREAM)));
        let flags = if dgram { flags | 0x20 } else { flags };
        let n = self
            .recvmsg_into(fd.into(), None, h, iovs, flags, &mut rec)
            .await?;
        let out: [u32; 4] = [
            if nl > 0 { rec[0] as u32 } else { 0 },
            rec[1] as u32,
            n as u32,
            rec[2] as u32,
        ];
        // Bytes: what is left of an incrementally used buffer need not be
        // aligned.
        let mut bytes = [0u8; 16];
        for (i, w) in out.iter().enumerate() {
            bytes[i * 4..i * 4 + 4].copy_from_slice(&w.to_ne_bytes());
        }
        UserOutPtr::<u8>::from(buf).write_array(&bytes)?;
        Ok((hdr + n.min(len - hdr), n == 0))
    }

    /// `IORING_RECV_MULTISHOT` and `IORING_OP_READ_MULTISHOT`: a picked buffer
    /// for each arrival, posted with `IORING_CQE_F_MORE`, until the peer is
    /// done (a last `0`), the buffers run out (`-ENOBUFS`) or an error.
    pub(super) async fn issue_multishot(
        &mut self,
        ring: &Arc<Ring>,
        req: &Req,
        fd: FileDesc,
    ) -> Issued {
        let sqe = req.sqe;
        let file = req.file.clone().unwrap();
        let inf = req.inflight.clone().unwrap();
        let recv = sqe.opcode() == op::RECV;
        let msg = if sqe.opcode() == op::RECVMSG {
            // The caller's `msghdr` is read once (`io_recvmsg_prep_setup`):
            // its name and control lengths size each shot's header. Its iov
            // has no part in a selected buffer.
            match self.read_msghdr(sqe.addr() as usize) {
                Ok(h) if h.msg_iovlen <= 1 => Some(h),
                Ok(_) => return Issued::Done(neg(LxError::EINVAL), 0),
                Err(e) => return Issued::Done(neg(e), 0),
            }
        } else {
            None
        };
        let want = if msg.is_some() { 0 } else { sqe.len() as usize };
        // `optlen`: how many bytes the whole multishot receive takes at
        // most; the shot that reaches it is the last (`mshot_total_len`).
        // `MULTISHOT_MAX_RETRY`: after 32 shots in a row the receive lets the
        // other requests on the worker have a turn; one capped by a `len` of
        // its own (`IORING_RECV_MSHOT_CAP`) after every shot.
        let turn = if want != 0 { 1 } else { 32 };
        let mut shots = 0u32;
        let mut left = if recv && sqe.file_index() != 0 {
            Some(sqe.file_index() as usize)
        } else {
            None
        };
        let cap = |want: usize, left: Option<usize>| match (want, left) {
            (w, None) => w,
            (0, Some(l)) => l,
            (w, Some(l)) => w.min(l),
        };
        loop {
            {
                let seen = inf.notify.gen();
                let wait = Ready::new(&file, PollEvents::IN);
                futures::pin_mut!(wait);
                if let Either::Right(_) = select(wait, inf.notify.changed(seen)).await {
                    if let Some(r) = inf.is_cancelled() {
                        return Issued::Done(r, 0);
                    }
                    continue;
                }
            }
            if recv && sqe.ioprio() as u32 & IORING_RECVSEND_BUNDLE != 0 {
                let picks = match pick_bundle(ring, sqe.buf_index(), cap(want, left)) {
                    Ok(p) => p,
                    Err(e) => return Issued::Done(neg(e), 0),
                };
                let flags = sqe.op_flags() as usize | MSG_DONTWAIT;
                match self.recv_into_bundle(fd, &picks, flags).await {
                    Ok(0) => {
                        recycle_bundle(ring, picks);
                        return Issued::Done(0, 0);
                    }
                    Ok(n) => {
                        let (f, empty) = commit_bundle(ring, &picks, n);
                        let done = left.map(|l| {
                            left = Some(l.saturating_sub(n));
                            l <= n
                        });
                        // A bundle with no buffers left to go on with is
                        // the request's last (`REQ_F_BL_EMPTY`).
                        if empty || done == Some(true) {
                            return Issued::Done(n as i32, f);
                        }
                        let more = ring.post_more(Cqe {
                            user_data: req.user_data(),
                            res: n as i32,
                            flags: f | IORING_CQE_F_MORE,
                            big: [0; 2],
                        });
                        if !more {
                            return Issued::Done(n as i32, f);
                        }
                        shots += 1;
                        if shots.is_multiple_of(turn) {
                            kernel_hal::thread::yield_now().await;
                        }
                    }
                    Err(LxError::EAGAIN) => recycle_bundle(ring, picks),
                    Err(e) => {
                        recycle_bundle(ring, picks);
                        return Issued::Done(neg(e), 0);
                    }
                }
                continue;
            }
            let min = msg
                .as_ref()
                .map_or(0, |h| 16 + h.msg_namelen as usize + h.msg_controllen);
            let pick = match pick_buffer_min(ring, sqe.buf_index(), cap(want, left), min) {
                Ok(p) => p,
                Err(e) => return Issued::Done(neg(e), 0),
            };
            let (addr, mut len) = (pick.addr as usize, pick.len as usize);
            if let Some(l) = left {
                len = len.min(l);
            }
            let mut last = false;
            let r = if let Some(h) = msg.as_ref() {
                let flags = sqe.op_flags() as usize | MSG_DONTWAIT;
                self.recvmsg_out(fd, h, addr, len, flags)
                    .await
                    .map(|(n, end)| {
                        last = end;
                        n
                    })
            } else if recv {
                let flags = sqe.op_flags() as usize | MSG_DONTWAIT;
                self.sys_recvfrom(fd.into(), addr.into(), len, flags, 0.into(), 0.into())
                    .await
            } else if ready_now(&file, PollEvents::IN).is_empty() {
                Err(LxError::EAGAIN)
            } else {
                self.plain_read(fd, addr, len, u64::MAX).await
            };
            match r {
                Ok(0) => {
                    recycle_buffer(ring, pick);
                    return Issued::Done(0, 0);
                }
                Ok(n) => {
                    let f = commit_buffer(ring, &pick, n);
                    if let Some(l) = left {
                        left = Some(l.saturating_sub(n));
                        last |= l <= n;
                    }
                    // The last shot, or one the CQ has no room for, is the
                    // request's own completion (`io_recv_finish`).
                    if last {
                        return Issued::Done(n as i32, f);
                    }
                    let more = ring.post_more(Cqe {
                        user_data: req.user_data(),
                        res: n as i32,
                        flags: f | IORING_CQE_F_MORE,
                        big: [0; 2],
                    });
                    if !more {
                        return Issued::Done(n as i32, f);
                    }
                    shots += 1;
                    if shots.is_multiple_of(turn) {
                        kernel_hal::thread::yield_now().await;
                    }
                }
                Err(LxError::EAGAIN) => recycle_buffer(ring, pick),
                Err(e) => {
                    recycle_buffer(ring, pick);
                    return Issued::Done(neg(e), 0);
                }
            }
        }
    }
}

/// A buffer taken from a group for one request.
#[derive(Clone, Copy)]
pub(super) struct Pick {
    group: u16,
    pub(super) addr: u64,
    pub(super) len: u32,
    bid: u16,
    /// Its place in a buffer ring; `None` for a classic buffer.
    at: Option<u16>,
}

/// Take a buffer of group `group` for a transfer of up to `want` bytes (`0`
/// for the whole buffer): `ENOBUFS` when there is none
/// (`io_buffer_select`). A ring's head moves on at once, unless its buffers
/// are used up a piece at a time, so a request that waits does not leave
/// its buffer to the next one.
pub(super) fn pick_buffer(ring: &Ring, group: u16, want: usize) -> LxResult<Pick> {
    pick_buffer_min(ring, group, want, 0)
}

/// [`pick_buffer`] for a shot that needs `min` bytes at least: what is
/// left of an incrementally used buffer that is shorter is retired, and the
/// next one taken (`io_recvmsg_prep_multishot` and the INC ring).
pub(super) fn pick_buffer_min(ring: &Ring, group: u16, want: usize, min: usize) -> LxResult<Pick> {
    if let Some(b) = ring.buf_rings.lock().get_mut(&group) {
        let tail = b.tail()?;
        loop {
            if b.head == tail {
                return Err(LxError::ENOBUFS);
            }
            let (_, len, _) = b.get(b.head)?;
            if b.inc && (len as usize) < min {
                b.head = b.head.wrapping_add(1);
                continue;
            }
            break;
        }
        let at = b.head;
        let (addr, mut len, bid) = b.get(at)?;
        if want != 0 && (want as u64) < len as u64 {
            len = want as u32;
        }
        if !b.inc {
            b.head = b.head.wrapping_add(1);
        }
        return Ok(Pick {
            group,
            addr,
            len,
            bid,
            at: Some(at),
        });
    }
    let mut p = ring.provided.lock();
    let buf = p
        .get_mut(&group)
        .and_then(|q| q.pop_front())
        .ok_or(LxError::ENOBUFS)?;
    let len = if want == 0 {
        buf.len
    } else {
        (want as u64).min(buf.len as u64) as u32
    };
    Ok(Pick {
        group,
        addr: buf.addr,
        len,
        bid: buf.bid,
        at: None,
    })
}

/// `used` bytes went into `p`: the completion's buffer flags, with what is
/// left of an incrementally used ring buffer kept for the next one
/// (`io_kbuf_inc_commit`: `IORING_CQE_F_BUF_MORE`).
pub(super) fn commit_buffer(ring: &Ring, p: &Pick, used: usize) -> u32 {
    let mut f = IORING_CQE_F_BUFFER | (p.bid as u32) << IORING_CQE_BUFFER_SHIFT;
    let Some(at) = p.at else {
        return f;
    };
    let mut rings = ring.buf_rings.lock();
    let Some(b) = rings.get_mut(&p.group) else {
        return f;
    };
    if !b.inc {
        return f;
    }
    let Ok((addr, len, _)) = b.get(at) else {
        return f;
    };
    let mut take = (used as u64).min(len as u64) as u32;
    if b.inc_align > 1 && take > 0 {
        take = take
            .div_ceil(b.inc_align)
            .saturating_mul(b.inc_align)
            .min(len);
    }
    let left = len - take;
    if take == 0 || (left > 0 && left >= b.min_left) {
        let _ = b.set(at, addr + take as u64, left);
        f |= IORING_CQE_F_BUF_MORE;
    } else {
        let _ = b.set(at, addr + take as u64, 0);
        b.head = at.wrapping_add(1);
    }
    f
}

/// `p` went unused: it goes back where it came from (`io_kbuf_recycle`).
pub(super) fn recycle_buffer(ring: &Ring, p: Pick) {
    match p.at {
        None => ring
            .provided
            .lock()
            .entry(p.group)
            .or_default()
            .push_front(ProvidedBuf {
                addr: p.addr,
                len: p.len,
                bid: p.bid,
            }),
        Some(at) => {
            if let Some(b) = ring.buf_rings.lock().get_mut(&p.group) {
                if !b.inc && b.head == at.wrapping_add(1) {
                    b.head = at;
                }
            }
        }
    }
}

/// The buffers a bundle takes: every one a ring group has, from its head,
/// up to `max` bytes (`0` for no limit), without moving the head
/// (`io_ring_buffers_peek`); a classic group gives one. `ENOBUFS` when
/// there is none.
pub(super) fn pick_bundle(ring: &Ring, group: u16, max: usize) -> LxResult<Vec<Pick>> {
    let mut out = Vec::new();
    if let Some(b) = ring.buf_rings.lock().get_mut(&group) {
        let tail = b.tail()?;
        let mut at = b.head;
        let mut left = if max == 0 { usize::MAX } else { max };
        while at != tail && left > 0 && out.len() < 1024 {
            let (addr, len, bid) = b.get(at)?;
            if len == 0 && b.inc {
                at = at.wrapping_add(1);
                continue;
            }
            let len = (len as usize).min(left) as u32;
            left -= len as usize;
            out.push(Pick {
                group,
                addr,
                len,
                bid,
                at: Some(at),
            });
            at = at.wrapping_add(1);
        }
        if out.is_empty() {
            return Err(LxError::ENOBUFS);
        }
        return Ok(out);
    }
    Ok(alloc::vec![pick_buffer(ring, group, max)?])
}

/// `used` bytes went into the bundle `picks`: the buffers they filled are
/// used up, what is left of the last of an incrementally used ring stays
/// (`io_kbuf_commit`). The completion's buffer flags (the first buffer's
/// id), and whether the group has no buffer left (`REQ_F_BL_EMPTY`).
pub(super) fn commit_bundle(ring: &Ring, picks: &[Pick], used: usize) -> (u32, bool) {
    let first = picks[0];
    let mut f = IORING_CQE_F_BUFFER | (first.bid as u32) << IORING_CQE_BUFFER_SHIFT;
    if first.at.is_none() {
        let empty = ring
            .provided
            .lock()
            .get(&first.group)
            .is_none_or(|q| q.is_empty());
        return (f, empty);
    }
    let mut rings = ring.buf_rings.lock();
    let Some(b) = rings.get_mut(&first.group) else {
        return (f, true);
    };
    let mut left = used;
    for p in picks {
        let at = p.at.unwrap();
        if left == 0 {
            break;
        }
        let take = left.min(p.len as usize);
        left -= take;
        if b.inc {
            let Ok((addr, len, _)) = b.get(at) else {
                break;
            };
            // What a use takes is rounded up to `inc_align`, and a rest
            // under `min_left` is not kept, as in `commit_buffer`.
            let mut take = take as u32;
            if b.inc_align > 1 && take > 0 {
                take = take
                    .div_ceil(b.inc_align)
                    .saturating_mul(b.inc_align)
                    .min(len);
            }
            let rest = len - take;
            if take == 0 || (rest > 0 && rest >= b.min_left) {
                let _ = b.set(at, addr + take as u64, rest);
                b.head = at;
                f |= IORING_CQE_F_BUF_MORE;
                break;
            }
            let _ = b.set(at, addr + len as u64, 0);
        }
        b.head = at.wrapping_add(1);
    }
    let empty = b.tail().map_or(true, |t| t == b.head);
    (f, empty)
}

/// A bundle went unused: its buffers stay for the next request.
pub(super) fn recycle_bundle(ring: &Ring, picks: Vec<Pick>) {
    for p in picks.into_iter().rev() {
        if p.at.is_none() {
            recycle_buffer(ring, p);
        }
    }
}

pub(super) fn provide_buffers(ring: &Arc<Ring>, sqe: &Sqe) -> SysResult {
    let nbufs = sqe.fd();
    if nbufs <= 0 || nbufs > u16::MAX as i32 || sqe.op_flags() != 0 || sqe.splice_fd_in() != 0 {
        return Err(LxError::EINVAL);
    }
    if ring.buf_rings.lock().contains_key(&sqe.buf_index()) {
        return Err(LxError::EINVAL);
    }
    let len = sqe.len();
    let bid = sqe.off();
    if bid > u16::MAX as u64 || len == 0 {
        return Err(LxError::EINVAL);
    }
    let total = (len as u64)
        .checked_mul(nbufs as u64)
        .ok_or(LxError::EOVERFLOW)?;
    if sqe.addr().checked_add(total).is_none() {
        return Err(LxError::EOVERFLOW);
    }
    if bid + nbufs as u64 > u16::MAX as u64 + 1 {
        return Err(LxError::EINVAL);
    }
    let mut p = ring.provided.lock();
    let q = p.entry(sqe.buf_index()).or_default();
    for i in 0..nbufs as u64 {
        q.push_back(ProvidedBuf {
            addr: sqe.addr() + i * len as u64,
            len,
            bid: (bid + i) as u16,
        });
    }
    Ok(0)
}

pub(super) fn remove_buffers(ring: &Arc<Ring>, sqe: &Sqe) -> SysResult {
    let n = sqe.fd();
    if n <= 0
        || n > u16::MAX as i32
        || sqe.addr() != 0
        || !sqe.is_empty()
        || sqe.off() != 0
        || sqe.op_flags() != 0
    {
        return Err(LxError::EINVAL);
    }
    if ring.buf_rings.lock().contains_key(&sqe.buf_index()) {
        return Err(LxError::EINVAL);
    }
    let mut p = ring.provided.lock();
    let Some(q) = p.get_mut(&sqe.buf_index()) else {
        return Err(LxError::ENOENT);
    };
    let take = (n as usize).min(q.len());
    q.drain(..take);
    if q.is_empty() {
        p.remove(&sqe.buf_index());
    }
    Ok(take)
}
