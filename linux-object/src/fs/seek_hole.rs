//! `lseek(SEEK_DATA)` and `lseek(SEEK_HOLE)` on a filesystem that knows its
//! holes (a tmpfs: [`INode::seek_data_hole`]), as `shmem_file_llseek` answers
//! them. Without it every file was data to its end, and the tests that look
//! for a hole they made (xfstests generic/285, 436, 445) failed.

use super::{file::cache_flush, File};
use crate::error::{LxError, LxResult};

/// Where `SEEK_DATA` (`data`) or `SEEK_HOLE` from `offset` lands in `file`,
/// or `None` when its filesystem cannot tell, for the caller to treat the
/// whole file as data.
pub fn seek_data_hole_of(file: &File, data: bool, offset: i64) -> Option<LxResult<u64>> {
    let inode = file.inode();
    if offset < 0 {
        // Asked only so a filesystem that cannot tell keeps its own answer.
        return inode.seek_data_hole(data, 0).map(|_| Err(LxError::ENXIO));
    }
    // A store through a shared mapping is data the inode has not seen yet.
    if let Ok(m) = inode.metadata() {
        cache_flush(&inode, 0, m.size);
    }
    let found = inode.seek_data_hole(data, offset as usize)?;
    Some(found.map(|at| at as u64).ok_or(LxError::ENXIO))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::OpenFlags;
    use alloc::string::String;
    use rcore_fs::vfs::{FileSystem, FileType};
    use rcore_fs_ramfs::RamFS;

    const BLOCK: usize = 4096;

    /// A file of four blocks with data in the second and the fourth: a hole,
    /// data, a hole, data.
    /// The filesystem comes back too: a file outliving it has no `fs()`.
    fn a_file_with_holes() -> (alloc::sync::Arc<RamFS>, alloc::sync::Arc<File>) {
        let fs = RamFS::new();
        let inode = fs.root_inode().create("f", FileType::File, 0o644).unwrap();
        inode.write_at(BLOCK, &[1u8; BLOCK]).unwrap();
        inode.write_at(3 * BLOCK, &[1u8; 10]).unwrap();
        (fs, File::new(inode, OpenFlags::RDWR, String::from("/f")))
    }

    #[test]
    fn data_and_holes_are_found_where_they_were_written() {
        let (_fs, f) = a_file_with_holes();
        let end = (3 * BLOCK + 10) as u64;
        let seek = |data, at| seek_data_hole_of(&f, data, at).unwrap();
        assert_eq!(seek(true, 0), Ok(BLOCK as u64), "the first data");
        assert_eq!(seek(false, 0), Ok(0), "a hole at the start");
        assert_eq!(
            seek(false, BLOCK as i64 + 5),
            Ok(2 * BLOCK as u64),
            "the hole after it"
        );
        assert_eq!(
            seek(true, 2 * BLOCK as i64),
            Ok(3 * BLOCK as u64),
            "the last data"
        );
        assert_eq!(
            seek(true, 3 * BLOCK as i64 + 1),
            Ok(3 * BLOCK as u64 + 1),
            "inside data"
        );
        assert_eq!(
            seek(false, 3 * BLOCK as i64),
            Ok(end),
            "the end of file is a hole"
        );
        assert_eq!(seek(true, end as i64), Err(LxError::ENXIO), "at the end");
        assert_eq!(seek(false, end as i64), Err(LxError::ENXIO), "at the end");
        assert_eq!(seek(true, -1), Err(LxError::ENXIO), "a negative offset");
    }

    #[test]
    fn past_the_last_data_a_truncated_extension_is_a_hole() {
        let (_fs, f) = a_file_with_holes();
        f.inode().resize(10 * BLOCK).unwrap();
        let seek = |data, at| seek_data_hole_of(&f, data, at).unwrap();
        assert_eq!(
            seek(true, 4 * BLOCK as i64),
            Err(LxError::ENXIO),
            "no data follows"
        );
        assert_eq!(seek(false, 4 * BLOCK as i64), Ok(4 * BLOCK as u64));
    }
}
