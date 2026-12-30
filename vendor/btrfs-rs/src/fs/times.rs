//! Times a caller decides: a write the caller kept in memory and hands
//! over later happened when it was made, not when it reached the volume.

use super::Btrfs;
use crate::Result;

impl Btrfs {
    /// Put `ino`'s modification and change times at `t`, the time of a
    /// write made earlier (and reported by `stat` since): the write itself
    /// stamped the time it reached the volume.
    pub fn stamp_write_time(&mut self, ino: u64, t: (u64, u32)) -> Result<()> {
        self.begin_write()?;
        let mut inode = self.read_inode(ino)?;
        if inode.mtime == t && inode.ctime == t {
            return Ok(());
        }
        inode.mtime = t;
        inode.ctime = t;
        self.write_inode(ino, &inode)?;
        self.commit(false)
    }
}
