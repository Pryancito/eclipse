//! `BTRFS_IOC_SEND`: the stream `linux_object::fs::btrfs_send_begin` plans,
//! written to the caller's `send_fd` a piece at a time (a pipe that
//! `btrfs send` drains in a thread of its own while the ioctl runs).

use super::*;

pub(super) const BTRFS_IOC_SEND: u32 = linux_object::fs::BTRFS_IOC_SEND;

pub(super) async fn write_out(
    proc: &LinuxProcess,
    mut job: linux_object::fs::BtrfsSend,
) -> SysResult {
    let out = proc.get_open_file_like(job.fd.into())?;
    if !out.flags().writable() {
        return Err(LxError::EBADF);
    }
    loop {
        let piece = job.next()?;
        if piece.is_empty() {
            return Ok(0);
        }
        let mut done = 0usize;
        while done < piece.len() {
            match out.write(&piece[done..]) {
                Ok(0) => return Err(LxError::EPIPE),
                Ok(n) => done += n,
                Err(LxError::EAGAIN) => wait_for_write_room(&out).await?,
                Err(e) => return Err(e),
            }
        }
    }
}
