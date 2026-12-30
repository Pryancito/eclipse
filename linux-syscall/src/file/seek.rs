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

use linux_object::fs::{File, FileLike, SeekFrom};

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

/// `SEEK_DATA` (3) and `SEEK_HOLE` (4), the whences `lseek` hands here.
pub(super) const SEEK_DATA: usize = 3;
pub(super) const SEEK_HOLE: usize = 4;

/// `lseek` with [`SEEK_DATA`] or [`SEEK_HOLE`]: the new position.
pub(super) fn data_or_hole(
    file_like: &Arc<dyn FileLike>,
    whence: usize,
    offset: i64,
) -> LxResult<usize> {
    // `/dev/kmsg` (`devkmsg_llseek`): `SEEK_DATA` with offset 0 is "after
    // the last `SYSLOG_ACTION_CLEAR`".
    if let Some(kmsg) = file_like.downcast_ref::<linux_object::fs::kmsg::KmsgFile>() {
        if offset != 0 {
            return Err(LxError::ESPIPE);
        }
        if whence == SEEK_DATA {
            kmsg.seek_data();
            return Ok(0);
        }
    }
    let file = file_like.downcast_ref::<File>().ok_or(LxError::EINVAL)?;
    // `null_lseek`/`noop_llseek` answer every whence `ksys_lseek` lets by.
    if file.seek_ignores_offset() {
        return Ok(file.seek(SeekFrom::Current(0))? as usize);
    }
    // A pipe or a FIFO has no `llseek` at all, so `vfs_llseek` fails
    // before the `whence` is looked at and all five answer ESPIPE.
    // Asking the file where it is now is how `File::seek` already
    // answers that, and it moves nothing. Without it these two
    // whences computed a position from an inode size of zero, which
    // puts every offset at or past the end, and answered ENXIO --
    // which a caller reads as "this is a seekable file and there is
    // no data from here on", so it treats the pipe as fully sparse
    // and stops reading it.
    file.seek(SeekFrom::Current(0))?;
    let pos = match linux_object::fs::eclipsefs_seek(file, whence, offset) {
        Some(r) => r?,
        None => {
            match linux_object::fs::seek_data_hole_of(file, whence == SEEK_DATA, offset) {
                Some(r) => r?,
                None => {
                    seek_data_hole_generic(file.metadata()?.size as u64, whence, offset)?
                }
            }
        }
    };
    file.seek(SeekFrom::Start(pos))?;
    Ok(pos as usize)
}

/// SEEK_DATA (3) and SEEK_HOLE (4) on a filesystem that cannot tell holes
/// from data, as `generic_file_llseek_size` answers them: the whole file
/// is data and the end of file is the only hole.
pub(super) fn seek_data_hole_generic(
    size: u64,
    whence: usize,
    offset: i64,
) -> linux_object::error::LxResult<u64> {
    if offset < 0 || offset as u64 >= size {
        return Err(LxError::ENXIO);
    }
    Ok(if whence == SEEK_DATA {
        offset as u64
    } else {
        size
    })
}

