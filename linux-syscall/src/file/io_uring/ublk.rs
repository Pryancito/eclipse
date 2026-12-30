//! `IORING_OP_URING_CMD` on `/dev/ublk-control` and `/dev/ublkcN`
//! (`ublk_ctrl_uring_cmd`, `ublk_ch_uring_cmd`): the device is in
//! `linux_object::fs::ublk`.

use super::*;
use linux_object::fs::ublk::{self, Caller, CtrlCmd, IoCmd, UblkChar, UblkControl};

/// Where the command of an SQE starts (`sqe->cmd`).
const CMD_AT: usize = 48;

impl Syscall<'_> {
    /// A ublk command, or `None` when `req`'s file is no ublk node. On the
    /// submitter (`inline`) what waits says so, for the worker to run.
    pub(super) async fn ublk_cmd(
        &mut self,
        ring: &Arc<Ring>,
        req: &Req,
        inline: bool,
    ) -> Option<Issued> {
        let file = req.file.as_ref()?.downcast_ref::<File>()?;
        let inode = file.inode();
        let sqe = &req.sqe;
        let cmd_op = sqe.off() as u32;
        let done = |r: LxResult<usize>| Issued::Done(r.map_or_else(neg, |v| v as i32), 0);
        if inode.downcast_ref::<UblkControl>().is_some() {
            // The 32-byte command needs a 128-byte SQE.
            if ring.flags & IORING_SETUP_SQE128 == 0 {
                return Some(done(Err(LxError::EINVAL)));
            }
            let Some(nr) = ublk::cmd_nr(cmd_op) else {
                return Some(done(Err(LxError::EINVAL)));
            };
            let cmd = CtrlCmd::parse(&sqe.0[CMD_AT..CMD_AT + 32]);
            let proc = self.linux_process();
            let caller = Caller {
                uid: proc.euid(),
                gid: proc.egid(),
                admin: proc.capable(linux_object::process::CAP_SYS_ADMIN),
            };
            if ublk::control_waits(nr) {
                if inline {
                    return Some(Issued::WouldBlock);
                }
                return Some(done(ublk::control_wait(nr, &cmd, caller).await));
            }
            return Some(done(ublk::control_now(nr, &cmd, caller)));
        }
        let dev = inode.downcast_ref::<UblkChar>()?.device().clone();
        let cmd = IoCmd::parse(&sqe.0[CMD_AT..CMD_AT + 16]);
        let nr = match ublk::cmd_nr(cmd_op) {
            Some(n @ (ublk::IO_FETCH_REQ | ublk::IO_COMMIT_AND_FETCH_REQ)) => n,
            _ => return Some(done(Err(LxError::EINVAL))),
        };
        // The commit once, where the command is first run; the fetch waits
        // on the worker, in this process, where the request's data is
        // copied to the server's buffer.
        if nr == ublk::IO_COMMIT_AND_FETCH_REQ && req.done_io.swap(1, Ordering::AcqRel) == 0 {
            if let Err(e) = dev.commit(&cmd) {
                return Some(done(Err(e)));
            }
        }
        if inline {
            return Some(Issued::WouldBlock);
        }
        Some(Issued::Done(dev.fetch(cmd).await, 0))
    }
}
