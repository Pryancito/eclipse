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
    const PIPE_MIN_SIZE: usize = 4096;
    const PIPE_MAX_SIZE: usize = 1024 * 1024;
    let arg = arg as u32 as usize;
    if arg > 1 << 31 {
        return Err(LxError::EINVAL);
    }
    // At most 2^31 here, whose next power of two is itself: no overflow.
    let size = arg.max(PIPE_MIN_SIZE).next_power_of_two();
    if size > current && size > PIPE_MAX_SIZE && !privileged {
        return Err(LxError::EPERM);
    }
    Ok(size)
}
