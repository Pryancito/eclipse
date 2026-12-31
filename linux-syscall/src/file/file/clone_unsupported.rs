//! What `FICLONE`, `FICLONERANGE` and `FIDEDUPERANGE` answer on a file no
//! filesystem took them for.
//!
//! Linux checks the file before it asks the filesystem
//! (`generic_file_rw_checks`, then `remap_file_range` missing): a
//! directory is `EISDIR`, any other file that is not regular (a FIFO, a
//! device node) `EINVAL`, and only a regular file of a filesystem that
//! cannot share blocks is `EOPNOTSUPP`, which `cp --reflink=auto` takes as
//! "copy the bytes instead".

use linux_object::error::LxError;
use rcore_fs::vfs::{FileType, Result};

/// The errno for a clone ioctl on a file whose type is `kind`.
pub(super) fn clone_unsupported(kind: Result<FileType>) -> LxError {
    match kind {
        Ok(FileType::Dir) => LxError::EISDIR,
        Ok(FileType::File) | Err(_) => LxError::EOPNOTSUPP,
        Ok(_) => LxError::EINVAL,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// generic/157: a reflink into a FIFO is EINVAL, as into a device; it
    /// was EOPNOTSUPP, the answer for a regular file that cannot share.
    #[test]
    fn a_fifo_or_device_is_einval_and_a_regular_file_eopnotsupp() {
        for kind in [
            FileType::NamedPipe,
            FileType::CharDevice,
            FileType::BlockDevice,
        ] {
            assert_eq!(clone_unsupported(Ok(kind)), LxError::EINVAL, "{kind:?}");
        }
        assert_eq!(clone_unsupported(Ok(FileType::Dir)), LxError::EISDIR);
        assert_eq!(clone_unsupported(Ok(FileType::File)), LxError::EOPNOTSUPP);
    }
}
