//! `preadv` and `pwritev`: scatter and gather at an offset of the caller's,
//! each through a bounded kernel buffer, chunk after chunk.

use super::*;

impl Syscall<'_> {
    /// read multiple buffers from a file descriptor at a given offset
    /// (see [linux man preadv(2)](https://www.man7.org/linux/man-pages/man2/preadv.2.html)).
    ///
    /// Combines `readv` scatter semantics with `pread`'s stateless offset: the
    /// file position is left untouched, which is what makes it safe under
    /// concurrent readers (glibc's stdio unlocked paths and various databases
    /// pick it over `lseek`+`readv` precisely for that atomicity).
    pub async fn sys_preadv(
        &self,
        fd: FileDesc,
        iov_ptr: UserInPtr<IoVecOut>,
        iov_count: usize,
        offset: u64,
    ) -> SysResult {
        info!(
            "preadv: fd={:?}, iov={:?}, count={}, offset={}",
            fd, iov_ptr, iov_count, offset
        );
        // `do_preadv`: the offset, then the descriptor, then the iovecs.
        let offset = linux_object::fs::user_offset(offset)?;
        let proc = self.linux_process();
        let file_like = proc.get_file_like(fd)?;
        let mut iovs = self.read_iovecs(iov_ptr, iov_count)?;
        // Through a bounded buffer, chunk after chunk, as `pread` and
        // `pwritev`: the whole request, not its first 64 KiB. One read of
        // the first chunk only was a short read of every larger request,
        // which fsx takes for a broken file (xfstests generic/091).
        let total = iovs.total_len();
        linux_object::fs::user_rw_window(offset, total)?;
        let mut buf = crate::try_zeroed_buf(total.min(super::SYSCALL_IO_MAX))?;
        let mut done = 0usize;
        while done < total {
            let want = (total - done).min(buf.len());
            let n = match file_like
                .read_at(offset + done as u64, &mut buf[..want])
                .await
            {
                Ok(n) => n,
                Err(_) if done > 0 => break,
                Err(e) => return Err(e),
            };
            if n == 0 {
                break;
            }
            // A segment that faults ends the read with what came before it,
            // as `readv(2)` returns.
            let (placed, r) = iovs.write_from_buf_at_partial(done, &buf[..n]);
            done += placed;
            if let Err(e) = r {
                return if done > 0 { Ok(done) } else { Err(e.into()) };
            }
            if n < want {
                break;
            }
        }
        Ok(done)
    }

    /// write multiple buffers to a file descriptor at a given offset
    /// (see [linux man pwritev(2)](https://www.man7.org/linux/man-pages/man2/pwritev.2.html)).
    ///
    /// Gather-output twin of [`sys_preadv`](Self::sys_preadv); the file position
    /// is not changed.
    pub async fn sys_pwritev(
        &self,
        fd: FileDesc,
        iov_ptr: UserInPtr<IoVecIn>,
        iov_count: usize,
        offset: u64,
    ) -> SysResult {
        info!(
            "pwritev: fd={:?}, iov={:?}, count={}, offset={}",
            fd, iov_ptr, iov_count, offset
        );
        // `do_pwritev`: the offset, then the descriptor, then the iovecs.
        let offset = linux_object::fs::user_offset(offset)?;
        let proc = self.linux_process();
        let file_like = proc.get_file_like(fd)?;
        let iovs = self.read_iovecs(iov_ptr, iov_count)?;
        // Same chunked gather as sys_writev — no artificial total cap, short
        // write on a mid-stream failure — with the position carried in the
        // explicit offset instead of the file cursor.
        let total = iovs.total_len();
        let mut buf = crate::try_zeroed_buf(total.min(super::SYSCALL_IO_MAX))?;
        let mut written = 0usize;
        while written < total {
            let n = iovs.read_bytes_at(written, &mut buf)?;
            if n == 0 {
                break;
            }
            if !self.hunter_allows_write(&file_like, &buf[..n]) {
                // hunter refused (ransomware, see `hunter_gate`): what was
                // already written stands, as for any mid-stream failure.
                if written > 0 {
                    break;
                }
                return Err(LxError::EPERM);
            }
            // A disk served by a process is written asleep: see
            // `File::write_at_asleep`.
            let at = offset + written as u64;
            let asleep = match file_like.downcast_ref::<File>() {
                Some(file) => file.write_at_asleep(at, &buf[..n]).await,
                None => None,
            };
            match asleep.unwrap_or_else(|| file_like.write_at(at, &buf[..n])) {
                Ok(w) => {
                    written += w;
                    if w < n {
                        break;
                    }
                }
                Err(_) if written > 0 => break,
                Err(e) => return Err(e),
            }
        }
        Ok(written)
    }
}
