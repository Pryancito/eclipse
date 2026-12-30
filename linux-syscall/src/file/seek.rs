//! The order `lseek` refuses in: a file that cannot seek at all is `ESPIPE`
//! whatever position it was asked for.
//!
//! Linux's `ksys_lseek` checks the whence first (`whence > SEEK_MAX` is
//! `EINVAL`), and then `vfs_llseek` refuses a file without `FMODE_LSEEK`
//! (pipes, FIFOs, sockets, terminals) with `ESPIPE` before the offset is
//! looked at; only a file that can seek gets to `vfs_setpos`, which answers
//! `EINVAL` for a negative position (`fs/read_write.c`). `sys_lseek` turns
//! the whence and offset into a `SeekFrom` before it asks the file, so
//! `lseek(pipe, -1, SEEK_SET)` came back `EINVAL` from that translation and
//! never reached the pipe's `ESPIPE`.

use alloc::sync::Arc;
use linux_object::error::{LxError, LxResult};
use linux_object::fs::{FileLike, SeekFrom};

/// `SEEK_END`, the largest whence `ksys_lseek` lets past (`SEEK_DATA` and
/// `SEEK_HOLE` are answered before this is reached).
const SEEK_END: usize = 2;

/// `translated` (the whence and offset as a position), unless it is a
/// refusal of a known whence on a file that cannot seek at all: that is
/// `ESPIPE`, as `vfs_llseek` answers before `vfs_setpos` could object.
/// Asking the file where it is now is how it tells: it moves nothing, and a
/// file that cannot seek answers `ESPIPE` to it.
pub(super) fn espipe_first(
    file: &Arc<dyn FileLike>,
    whence: usize,
    translated: LxResult<SeekFrom>,
) -> LxResult<SeekFrom> {
    match translated {
        Err(_) if whence <= SEEK_END && file.seek(SeekFrom::Current(0)) == Err(LxError::ESPIPE) => {
            Err(LxError::ESPIPE)
        }
        // A device that answers every seek itself (`/dev/null`,
        // `/dev/urandom`) never reaches `vfs_setpos`'s negative check.
        Err(_)
            if whence <= SEEK_END
                && file
                    .downcast_ref::<linux_object::fs::File>()
                    .is_some_and(|f| f.seek_ignores_offset()) =>
        {
            Ok(SeekFrom::Current(0))
        }
        other => other,
    }
}
