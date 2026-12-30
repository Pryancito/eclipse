//! `IORING_OP_URING_CMD` on an NVMe namespace's `ngXnY` (`nvme_ns_uring_cmd`)
//! and `BLOCK_URING_CMD_ZONE_RESET_ALL` on a zoned disk.

use super::*;
use kernel_hal::drivers::scheme::BlockScheme;
use linux_object::fs::devfs::nvme::{self as dev, NvmeGeneric};
use linux_object::fs::devfs::BlockDev;

/// `BLOCK_URING_CMD_ZONE_RESET_ALL`, `_IO(0x12, 1)`.
const BLOCK_URING_CMD_ZONE_RESET_ALL: u32 = 0x1201;
/// `IORING_URING_CMD_FIXED`: the data is in registered buffer `buf_index`.
const IORING_URING_CMD_FIXED: u32 = 1 << 0;
/// `IORING_URING_CMD_MASK`: the command flags there are.
const IORING_URING_CMD_MASK: u32 = IORING_URING_CMD_FIXED | 1 << 1;
/// Where the command's own bytes start in the entry (`sqe->cmd`).
const CMD_AT: usize = 48;

/// Whether this module answers `req`: anything on an `ngXnY`, and a reset
/// of every zone on a disk.
pub(super) fn claims(req: &Req) -> bool {
    let Some(file) = req.file.as_ref().and_then(|f| f.downcast_ref::<File>()) else {
        return false;
    };
    let inode = file.inode();
    inode.downcast_ref::<NvmeGeneric>().is_some()
        || (req.sqe.off() as u32 == BLOCK_URING_CMD_ZONE_RESET_ALL
            && inode.downcast_ref::<BlockDev>().is_some())
}

impl Syscall<'_> {
    pub(super) async fn nvme_uring_cmd(&self, ring: &Arc<Ring>, req: &Req) -> Issued {
        let file = req.file.as_ref().unwrap().downcast_ref::<File>().unwrap();
        let inode = file.inode();
        let r = if let Some(ng) = inode.downcast_ref::<NvmeGeneric>() {
            let block = ng.block().clone();
            self.nvme_io(ring, req, file, &block).await
        } else {
            let dev = inode.downcast_ref::<BlockDev>().unwrap();
            zone_reset_all(file, dev, &req.sqe).await.map(|()| 0)
        };
        Issued::Done(r.unwrap_or_else(neg), 0)
    }

    /// `NVME_URING_CMD_IO` and `_IO_VEC` (`nvme_uring_cmd_io`): the
    /// command in the 80 bytes of a 128-byte entry, its status the CQE's
    /// result and its dwords 0 and 1 the big CQE's first word.
    async fn nvme_io(
        &self,
        ring: &Arc<Ring>,
        req: &Req,
        file: &File,
        block: &Arc<dyn BlockScheme>,
    ) -> LxResult<i32> {
        let sqe = &req.sqe;
        let cmd_op = sqe.off() as u32;
        let vectored = match cmd_op {
            dev::NVME_URING_CMD_IO => false,
            dev::NVME_URING_CMD_IO_VEC => true,
            // The admin ones are the controller's node's (`/dev/nvmeN`).
            _ => return Err(LxError::ENOTTY),
        };
        let flags = sqe.op_flags();
        if flags & !IORING_URING_CMD_MASK != 0 {
            return Err(LxError::EINVAL);
        }
        // `nvme_uring_cmd_checks`: a big entry and a big completion.
        let big_sqe = ring.flags & IORING_SETUP_SQE128 != 0 || sqe.opcode() == op::URING_CMD128;
        let big_cqe = ring.flags & (IORING_SETUP_CQE32 | IORING_SETUP_CQE_MIXED) != 0;
        if !big_sqe || !big_cqe {
            return Err(LxError::EOPNOTSUPP);
        }
        let cmd = dev::UserCmd::parse(&sqe.0[CMD_AT..CMD_AT + 72]);
        let segs = dev::segments(cmd.addr, cmd.data_len, vectored)?;
        if flags & IORING_URING_CMD_FIXED != 0 {
            let iovs: Vec<[u64; 2]> = segs.iter().map(|&(a, l)| [a as u64, l as u64]).collect();
            fixed_iovs(ring, sqe.buf_index(), &iovs)?;
        }
        let who = dev::Asker {
            sys_admin: self
                .linux_process()
                .capable(linux_object::process::CAP_SYS_ADMIN),
            writable: file.flags().writable(),
        };
        let a = dev::run(block, false, &cmd, &segs, who).await?;
        *req.big.lock() = Some([a.result, 0]);
        Ok(a.status as i32)
    }
}

/// `BLOCK_URING_CMD_ZONE_RESET_ALL`: every zone of a zoned disk back to
/// empty, checked as a discard is (`EBADF` on a read-only descriptor,
/// `EPERM` on a read-only disk, `EOPNOTSUPP` on a disk with no zones).
async fn zone_reset_all(file: &File, dev: &BlockDev, sqe: &Sqe) -> LxResult<()> {
    if sqe.ioprio() != 0
        || (sqe.off() >> 32) != 0
        || !sqe.is_empty()
        || sqe.op_flags() != 0
        || sqe.file_index() != 0
        || sqe.addr() != 0
        || sqe.addr3() != 0
    {
        return Err(LxError::EINVAL);
    }
    if !file.flags().writable() {
        return Err(LxError::EBADF);
    }
    if dev.read_only() {
        return Err(LxError::EPERM);
    }
    let block = dev.block().clone();
    let g = dev::zone_geometry(&block)
        .await
        .ok_or(LxError::EOPNOTSUPP)?;
    dev::zone_send(&block, &g, dev::ZoneAction::Reset, 0, true).await
}
