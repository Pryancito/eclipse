//! Timeout removal and update, iovec arrays, and the guards a submission
//! and a hashed request hold.

use super::*;

pub(super) fn timeout_remove(ring: &Arc<Ring>, sqe: &Sqe) -> SysResult {
    let flags = sqe.op_flags();
    if sqe.buf_index() != 0 || !sqe.is_empty() || sqe.splice_fd_in() != 0 {
        return Err(LxError::EINVAL);
    }
    let update = flags & (IORING_TIMEOUT_UPDATE | IORING_LINK_TIMEOUT_UPDATE) != 0;
    // `io_timeout_remove_prep`: flags are checked before any lookup.
    if !update && flags != 0 {
        return Err(LxError::EINVAL);
    }
    if update {
        let known = IORING_TIMEOUT_UPDATE
            | IORING_LINK_TIMEOUT_UPDATE
            | IORING_TIMEOUT_ABS
            | IORING_TIMEOUT_CLOCK_MASK;
        // liburing's `io_uring_prep_timeout_update` always sets
        // `IORING_TIMEOUT_UPDATE`; `IORING_LINK_TIMEOUT_UPDATE` beside it
        // makes it the update of a linked timeout.
        if flags & !known != 0 || (flags & IORING_TIMEOUT_CLOCK_MASK).count_ones() > 1 {
            return Err(LxError::EINVAL);
        }
    }
    let target = sqe.addr();
    let want_op = if flags & IORING_LINK_TIMEOUT_UPDATE != 0 {
        op::LINK_TIMEOUT
    } else {
        op::TIMEOUT
    };
    let found = ring
        .inflight
        .lock()
        .values()
        .find(|i| {
            (i.opcode == want_op || (!update && i.opcode == op::LINK_TIMEOUT))
                && i.user_data.load(Ordering::Acquire) == target
        })
        .cloned();
    let Some(i) = found else {
        return Err(LxError::ENOENT);
    };
    if i.is_cancelled().is_some() {
        return Err(LxError::EALREADY);
    }
    if !update {
        if flags != 0 {
            return Err(LxError::EINVAL);
        }
        i.cancel(neg(LxError::ECANCELED));
        return Ok(0);
    }
    let ts = read_timespec(sqe.off())?;
    let tflags = flags & (IORING_TIMEOUT_ABS | IORING_TIMEOUT_CLOCK_MASK);
    *i.update.lock() = Some([ts.as_secs(), ts.subsec_nanos() as u64, tflags as u64, 0]);
    i.notify.notify();
    Ok(0)
}

/// The `struct iovec` array of a vectored request (`UIO_MAXIOV` at most).
pub(super) fn read_iovs(addr: usize, n: usize) -> LxResult<Vec<[u64; 2]>> {
    if n > 1024 {
        return Err(LxError::EINVAL);
    }
    Ok(UserInPtr::<[u64; 2]>::from(addr).read_array(n)?)
}

/// Each segment of `iovs` inside registered buffer `idx`: `-EFAULT` for one
/// that is not, or for a buffer that is not there.
pub(super) fn fixed_iovs(ring: &Arc<Ring>, idx: u16, iovs: &[[u64; 2]]) -> LxResult<()> {
    if (idx as usize) >= ring.buffers.lock().len() {
        return Err(LxError::EFAULT);
    }
    for v in iovs {
        if v[1] != 0 {
            fixed_range(ring, idx, v[0] as usize, v[1] as usize)?;
        }
    }
    Ok(())
}

/// Holds a worker's queue for one submission ([`Worker::hold`]).
pub(super) struct HoldWorker(pub(super) Arc<Worker>);

impl HoldWorker {
    pub(super) fn new(w: Arc<Worker>) -> Self {
        w.hold.fetch_add(1, Ordering::AcqRel);
        HoldWorker(w)
    }
}

impl Drop for HoldWorker {
    fn drop(&mut self) {
        // Never below zero: a futex wait in the submission let the holds
        // go while it waited for the worker.
        let _ = self
            .0
            .hold
            .try_update(Ordering::AcqRel, Ordering::Acquire, |h| h.checked_sub(1));
        self.0.notify.notify();
    }
}

/// Puts back the holds a futex wait let go ([`HoldWorker`]).
pub(super) struct Rehold(pub(super) Arc<Worker>, pub(super) u32);

impl Drop for Rehold {
    fn drop(&mut self) {
        self.0.hold.fetch_add(self.1, Ordering::AcqRel);
    }
}

/// A hashed request's turn on its file ([`Ring::hashed`]), given back when
/// it goes.
pub(super) struct HashTurn<'a>(pub(super) &'a Ring, pub(super) usize);

impl<'a> HashTurn<'a> {
    pub(super) async fn take(ring: &'a Ring, key: usize) -> HashTurn<'a> {
        loop {
            let seen = ring.hash_free.gen();
            if ring.hashed.lock().insert(key) {
                return HashTurn(ring, key);
            }
            ring.hash_free.changed(seen).await;
        }
    }
}

impl Drop for HashTurn<'_> {
    fn drop(&mut self) {
        self.0.hashed.lock().remove(&self.1);
        self.0.hash_free.notify();
    }
}

/// `BLOCK_URING_CMD_DISCARD`, `_IO(0x12, 0)`.
const BLOCK_URING_CMD_DISCARD: u32 = 0x1200;

/// `IORING_OP_URING_CMD` on the node of a disk (`blkdev_uring_cmd`):
/// `None` when `file` is not one, for the socket commands to answer.
pub(super) fn block_cmd(file: Option<&Arc<dyn FileLike>>, sqe: &Sqe) -> Option<SysResult> {
    use linux_object::fs::devfs::BlockDev;
    let file = file?.downcast_ref::<File>()?;
    let inode = file.inode();
    let dev = inode.downcast_ref::<BlockDev>()?;
    let cmd_op = sqe.off() as u32;
    let pad1 = (sqe.off() >> 32) as u32;
    if sqe.ioprio() != 0
        || pad1 != 0
        || !sqe.is_empty()
        || sqe.op_flags() != 0
        || sqe.file_index() != 0
    {
        return Some(Err(LxError::EINVAL));
    }
    Some(match cmd_op {
        BLOCK_URING_CMD_DISCARD => dev
            .discard(file.flags().writable(), sqe.addr(), sqe.addr3())
            .map(|()| 0),
        // `BLOCK_URING_CMD_ZONE_RESET_ALL` included: no disk here is zoned.
        _ => Err(LxError::EINVAL),
    })
}
