//! `IORING_OP_WAITID` (`io_uring/waitid.c`): one `waitid`, or with
//! `IORING_WAITID_MULTISHOT` a completion for each child state change until
//! no child is left (`-ECHILD`), a `WNOHANG` finds nothing (`0`) or the
//! provided buffers run out (`-ENOBUFS`).
//!
//! `IORING_WAITID_CQE32` puts the report in the 16 more bytes of a 32-byte
//! completion (`struct io_uring_waitid_info`); a multishot one without it
//! writes the `siginfo_t` (and with `IORING_WAITID_RUSAGE` the `struct
//! rusage` after it) into a provided buffer.

use super::*;
use crate::task::waitid_report;
use linux_object::signal::{child_si_code_and_status, SigInfo};
use linux_object::time::RUsage;

const IORING_WAITID_MULTISHOT: u32 = 1 << 0;
const IORING_WAITID_CQE32: u32 = 1 << 1;
const IORING_WAITID_RUSAGE: u32 = 1 << 2;
const WAITID_FLAGS: u32 = IORING_WAITID_MULTISHOT | IORING_WAITID_CQE32 | IORING_WAITID_RUSAGE;
const P_PID: i32 = 1;
const WNOHANG: u32 = 1;
const WNOWAIT: u32 = 0x0100_0000;
/// `sizeof(siginfo_t)`, the same at both widths.
const SI_LEN: usize = 128;

/// A child found: its pid as the caller sees it, status word, CPU times
/// and uid.
type Found = (usize, i32, linux_object::process::ChildCpu, u32);

/// `struct io_uring_waitid_info`: pid, uid, `si_status`, `si_code`.
fn info32(child: Option<&Found>) -> [u64; 2] {
    let Some(&(pid, status, _, uid)) = child else {
        return [0; 2];
    };
    let (code, st) = child_si_code_and_status(status);
    [
        pid as u32 as u64 | (uid as u64) << 32,
        st as u32 as u64 | (code.0 as u32 as u64) << 32,
    ]
}

impl Syscall<'_> {
    /// `waitid_find`, with the pid turned into the caller's namespace.
    async fn waitid_child(
        &self,
        idtype: i32,
        id: usize,
        options: u32,
        reap: Option<bool>,
    ) -> LxResult<Option<Found>> {
        let lp = self.linux_process();
        Ok(self
            .waitid_find(idtype, id, options, reap)
            .await?
            .map(|(koid, status, cpu, uid)| (lp.pid_vnr(koid), status, cpu, uid)))
    }

    pub(super) async fn issue_waitid(&mut self, ring: &Arc<Ring>, req: &Req) -> Issued {
        let sqe = req.sqe;
        let flags = sqe.op_flags();
        let (idtype, id, options) = (sqe.len() as i32, sqe.fd() as usize, sqe.file_index());
        let infop = sqe.off() as usize;
        let uru = sqe.addr() as usize;
        let select = sqe.flags() & IOSQE_BUFFER_SELECT != 0;
        let einval = Issued::Done(neg(LxError::EINVAL), 0);
        // `io_waitid_prep`.
        if sqe.addr3() != 0 || flags & !WAITID_FLAGS != 0 {
            return einval;
        }
        let cqe32 = flags & IORING_WAITID_CQE32 != 0;
        if cqe32
            && (ring.flags & (IORING_SETUP_CQE32 | IORING_SETUP_CQE_MIXED) == 0
                || select
                || infop != 0
                || flags & IORING_WAITID_RUSAGE != 0)
        {
            return einval;
        }
        let multi = flags & IORING_WAITID_MULTISHOT != 0;
        if multi {
            // `WNOWAIT` would report the same child over and over.
            if infop != 0 || uru != 0 || options & WNOWAIT != 0 || !cqe32 && !select {
                return einval;
            }
        } else if select || (uru == 0) != (flags & IORING_WAITID_RUSAGE == 0) {
            return einval;
        }
        if !select && sqe.buf_index() != 0 {
            return einval;
        }
        if !multi {
            return self.waitid_once(req, idtype, id, options, cqe32, uru).await;
        }
        let mixed = if ring.flags & IORING_SETUP_CQE_MIXED != 0 && cqe32 {
            IORING_CQE_F_32
        } else {
            0
        };
        let rusage = flags & IORING_WAITID_RUSAGE != 0;
        let abi32 = self.narrow_abi();
        let need = SI_LEN
            + if rusage {
                if abi32 {
                    72
                } else {
                    144
                }
            } else {
                0
            };
        loop {
            // Look first: with a provided buffer the child is reaped only
            // once there is one for its report, so `-ENOBUFS` loses none.
            let found = match self
                .waitid_child(idtype, id, options, select.then_some(false))
                .await
            {
                Ok(Some(f)) => f,
                Ok(None) => return Issued::Done(0, 0),
                Err(e) => return Issued::Done(neg(e), 0),
            };
            if cqe32 {
                let more = ring.post_more(Cqe {
                    user_data: req.user_data(),
                    res: 16,
                    flags: mixed | IORING_CQE_F_MORE,
                    big: info32(Some(&found)),
                });
                if !more {
                    *req.big.lock() = Some(info32(Some(&found)));
                    return Issued::Done(16, 0);
                }
                continue;
            }
            let pick = match pick_buffer(ring, sqe.buf_index(), 0) {
                Ok(p) if (p.len as usize) < need => {
                    recycle_buffer(ring, p);
                    return Issued::Done(neg(LxError::ENOBUFS), 0);
                }
                Ok(p) => p,
                Err(e) => return Issued::Done(neg(e), 0),
            };
            // The child looked at, reaped now; gone already (someone else
            // waited for it) means look again.
            let opts = options | WNOHANG;
            let found = match self.waitid_child(P_PID, found.0, opts, Some(true)).await {
                Ok(Some(f)) => f,
                Ok(None) | Err(LxError::ECHILD) => {
                    recycle_buffer(ring, pick);
                    continue;
                }
                Err(e) => {
                    recycle_buffer(ring, pick);
                    return Issued::Done(neg(e), 0);
                }
            };
            let report = waitid_report(Some((found.0 as i32, found.3, found.1, found.2)));
            let mut si = UserOutPtr::<SigInfo>::from(pick.addr as usize);
            let mut ru = UserOutPtr::<RUsage>::from(pick.addr as usize + SI_LEN);
            let w = crate::narrow::siginfo::siginfo_put_if_not_null(abi32, &mut si, report.info)
                .and_then(|_| match (rusage, report.rusage) {
                    (true, Some(r)) => crate::narrow::narrow_put_if_not_null(abi32, &mut ru, r),
                    _ => Ok(()),
                });
            if let Err(e) = w {
                recycle_buffer(ring, pick);
                return Issued::Done(neg(e), 0);
            }
            let f = commit_buffer(ring, &pick, need);
            let more = ring.post_more(Cqe {
                user_data: req.user_data(),
                res: need as i32,
                flags: f | IORING_CQE_F_MORE,
                big: [0; 2],
            });
            if !more {
                return Issued::Done(need as i32, f);
            }
        }
    }

    /// The single-shot `WAITID`: the `siginfo_t` at `addr2`, the `rusage` at
    /// `addr` (`IORING_WAITID_RUSAGE`), or with `IORING_WAITID_CQE32` the
    /// report in the completion, a pid of 0 when `WNOHANG` found nothing.
    #[allow(clippy::too_many_arguments)]
    async fn waitid_once(
        &mut self,
        req: &Req,
        idtype: i32,
        id: usize,
        options: u32,
        cqe32: bool,
        uru: usize,
    ) -> Issued {
        if cqe32 {
            return match self.waitid_child(idtype, id, options, None).await {
                Ok(f) => {
                    *req.big.lock() = Some(info32(f.as_ref()));
                    Issued::Done(0, 0)
                }
                Err(e) => Issued::Done(neg(e), 0),
            };
        }
        // `sys_waitid` writes the `siginfo_t` whatever the answer: a failed
        // wait leaves it zero (`io_waitid_finish`).
        let infop = req.sqe.off() as usize;
        let r = self
            .sys_waitid(idtype, id, infop.into(), options, uru.into())
            .await;
        Issued::Done(res_of(r.map(|_| 0)), 0)
    }
}
