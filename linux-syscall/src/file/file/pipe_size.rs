//! `F_SETPIPE_SZ`'s rounding and refusals, split out of `file.rs` for the
//! size ratchet.

use super::*;

/// Round an `F_SETPIPE_SZ` request as Linux's `pipe_set_size` does, for a
/// pipe whose capacity is now `current`; `privileged` is
/// `capable(CAP_SYS_RESOURCE)`. Pure, so the rounding table is unit-testable.
///
/// * The argument is `pipe_fcntl`'s `unsigned int`: only its low 32 bits are
///   the request.
/// * `round_pipe_size`: `if (size > (1U << 31)) return 0;` -- zero slots,
///   which `pipe_set_size` answers with EINVAL -- `if (size < PAGE_SIZE)
///   return PAGE_SIZE;`, else the next power of two. So 0 is one page, as
///   fcntl(2) says ("silently rounded up to the page size"), not EINVAL.
/// * EPERM only for growing past `fs.pipe-max-size` (1 MiB, what
///   `/proc/sys/fs/pipe-max-size` advertises) without CAP_SYS_RESOURCE:
///   `nr_slots > pipe->max_usage && size > pipe_max_size &&
///   !capable(CAP_SYS_RESOURCE)`. Shrinking is always allowed.
///
/// This used to refuse 0 with EINVAL and everything past 1 MiB with EPERM,
/// root included.
pub(super) fn pipe_size_round(
    arg: usize,
    current: usize,
    privileged: bool,
) -> Result<usize, LxError> {
    let arg = arg as u32 as u64;
    let size = linux_object::sysctl::round_pipe_size(arg).ok_or(LxError::EINVAL)?;
    // `fs.pipe-max-size`, which `/proc/sys/fs/pipe-max-size` sets.
    if size > current && size > linux_object::sysctl::pipe_max_size() && !privileged {
        return Err(LxError::EPERM);
    }
    Ok(size)
}
