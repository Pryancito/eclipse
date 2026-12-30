//! The checks `copy_file_range` makes once both sides are files.

use super::*;

/// The rest of `generic_copy_file_checks`, on the copy as it will be once
/// cut at the end of the input: a destination it would carry past the
/// largest file there can be is `EFBIG`, and a copy within one file whose
/// two ranges overlap is `EINVAL`.
pub(super) fn copy_file_checks(
    src: &File,
    read_offset: Option<u64>,
    dst: &File,
    write_offset: Option<u64>,
    count: usize,
) -> LxResult {
    let pos_in = match read_offset {
        Some(off) => off,
        None => src.seek(SeekFrom::Current(0))?,
    };
    let pos_out = match write_offset {
        Some(off) => off,
        None => dst.seek(SeekFrom::Current(0))?,
    };
    let (md_in, md_out) = (src.metadata()?, dst.metadata()?);
    let size_in = md_in.size as u64;
    let count = if pos_in >= size_in {
        0
    } else {
        (count as u64).min(size_in - pos_in)
    };
    // `MAX_LFS_FILESIZE`, the `s_maxbytes` of every filesystem here.
    const MAX_FILE: u64 = i64::MAX as u64;
    if count > 0 && pos_out.checked_add(count).is_none_or(|end| end > MAX_FILE) {
        return Err(LxError::EFBIG);
    }
    if md_in.dev == md_out.dev
        && md_in.inode == md_out.inode
        && pos_out + count > pos_in
        && pos_out < pos_in + count
    {
        return Err(LxError::EINVAL);
    }
    Ok(())
}
