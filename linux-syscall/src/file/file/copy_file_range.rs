//! `copy_file_range(2)`, and the same copy for `IORING_OP_COPY_FILE_RANGE`.

use super::*;

impl Syscall<'_> {
    /// copies data between one file descriptor and anothe, read from specified offset and write new offset back
    pub async fn sys_copy_file_range(
        &self,
        in_fd: FileDesc,
        mut in_offset: UserInOutPtr<u64>,
        out_fd: FileDesc,
        mut out_offset: UserInOutPtr<u64>,
        count: usize,
        flags: usize,
    ) -> SysResult {
        info!(
            "copy_file_range: in={:?}, out={:?}, in_offset={:?}, out_offset={:?}, count={}, flags={}",
            in_fd, out_fd, in_offset, out_offset, count, flags
        );
        // `SYSCALL_DEFINE6(copy_file_range)`: both descriptors, then both
        // offsets copied in, then the flag word -- which Linux reserves, so
        // that the day one means something a program can tell a kernel that
        // honoured it from a kernel that dropped it.
        let proc = self.linux_process();
        let in_file = proc.get_open_file_like(in_fd)?;
        let out_file = proc.get_open_file_like(out_fd)?;
        let read_offset = if in_offset.is_null() {
            None
        } else {
            Some(in_offset.read()?)
        };
        let write_offset = if out_offset.is_null() {
            None
        } else {
            Some(out_offset.read()?)
        };
        self.copy_file_range_with(
            &in_file,
            &mut in_offset,
            read_offset,
            &out_file,
            &mut out_offset,
            write_offset,
            count,
            flags,
        )
        .await
    }

    /// `copy_file_range` once the descriptors and offsets are read: from
    /// the syscall, or from an io_uring request (`IORING_OP_COPY_FILE_RANGE`),
    /// which gives its offsets in the SQE and null places to write them.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn copy_file_range_with(
        &self,
        in_file: &Arc<dyn FileLike>,
        in_offset: &mut UserInOutPtr<u64>,
        read_offset: Option<u64>,
        out_file: &Arc<dyn FileLike>,
        out_offset: &mut UserInOutPtr<u64>,
        write_offset: Option<u64>,
        count: usize,
        flags: usize,
    ) -> SysResult {
        copy_file_range_flags(flags)?;
        // `generic_file_rw_checks`: a directory on either side is `EISDIR`,
        // anything but two regular files `EINVAL` (since 5.3 this call is
        // for files only; `sendfile` and `splice` are for the rest), then
        // the access modes and an `O_APPEND` output are `EBADF`.
        let kinds = [copy_file_kind(in_file)?, copy_file_kind(out_file)?];
        if kinds.contains(&Some(FileType::Dir)) {
            return Err(LxError::EISDIR);
        }
        if kinds.iter().any(|k| *k != Some(FileType::File)) {
            return Err(LxError::EINVAL);
        }
        if !in_file.flags().readable()
            || !out_file.flags().writable()
            || out_file.flags().is_append()
        {
            return Err(LxError::EBADF);
        }
        // Both offsets are `off_t` read from a user pointer, and both are
        // *walked* by the copy below, so each needs the window checked and not
        // just the starting position -- see `user_offset_end`. Unvalidated, a
        // negative one arrived here as a number near 2^64 and went straight
        // into `read_at`/`seek`, and the `+=` further down wrapped on top.
        // `rw_verify_area` asks this after the checks above.
        for &offset in [read_offset, write_offset].iter().flatten() {
            linux_object::fs::user_offset_end(offset, count)?;
        }
        if let (Some(src), Some(dst)) = (
            in_file.downcast_ref::<File>(),
            out_file.downcast_ref::<File>(),
        ) {
            // `generic_copy_file_checks`: neither side may be a swap area.
            linux_object::fs::swap::deny_change(&*src.inode())?;
            linux_object::fs::swap::deny_change(&*dst.inode())?;
            super::copy_checks::copy_file_checks(src, read_offset, dst, write_offset, count)?;
        }
        self.copy_files(
            in_file,
            in_offset,
            read_offset,
            out_file,
            out_offset,
            write_offset,
            count,
        )
        .await
    }
}
