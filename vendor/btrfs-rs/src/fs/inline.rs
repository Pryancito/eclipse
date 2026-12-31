//! Small files kept inline, as Linux's `cow_file_range_inline` does: a
//! file whose bytes all fit in `max_inline` (2048 by default) and in less
//! than a sector has them in its one file extent item, in the tree,
//! instead of a data extent of its own. A write that makes it bigger turns
//! the item into a regular extent (`ensure_coverage`).

use super::*;

/// `BTRFS_DEFAULT_MAX_INLINE`.
pub(crate) const MAX_INLINE: u64 = 2048;

impl Btrfs {
    /// `data` at `offset` of file `ino`, kept inline when the whole file
    /// still fits there afterwards and has no other extent: `Some(len)`
    /// then, `None` to take the regular path.
    pub(crate) fn write_inline(
        &mut self,
        ino: u64,
        inode: &mut InodeItem,
        offset: u64,
        data: &[u8],
    ) -> Result<Option<usize>> {
        let end = offset + data.len() as u64;
        let new_size = inode.size.max(end);
        if new_size > MAX_INLINE || new_size >= self.vol.sectorsize as u64 {
            return Ok(None);
        }
        let mut buf = match self.extents_in_range(ino, 0, u64::MAX)?.as_slice() {
            [] => Vec::new(),
            [(0, FileExtent::Inline { .. }, _)] => {
                let mut b = alloc::vec![0u8; inode.size as usize];
                self.read(ino, 0, &mut b)?;
                let mut t = self.tree();
                t.delete(super::rt(ino), Key::new(super::ob(ino), EXTENT_DATA_KEY, 0))?;
                b
            }
            _ => return Ok(None),
        };
        // The old item's bytes leave nbytes with it.
        inode.nbytes = 0;
        buf.resize(new_size as usize, 0);
        buf[offset as usize..end as usize].copy_from_slice(data);
        let item = FileExtent::encode_inline(self.vol.transid, &buf);
        {
            let mut t = self.tree();
            t.insert(
                super::rt(ino),
                Key::new(super::ob(ino), EXTENT_DATA_KEY, 0),
                &item,
            )?;
        }
        inode.nbytes = new_size;
        inode.size = new_size;
        let now = self.now();
        inode.mtime = now;
        inode.ctime = now;
        self.write_inode(ino, inode)?;
        self.commit(false)?;
        Ok(Some(data.len()))
    }
}
