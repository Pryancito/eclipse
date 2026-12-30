//! Small files kept inline, as Linux's `cow_file_range_inline` does: a
//! file whose bytes all fit in `max_inline` (2048 by default) and in less
//! than a sector has them in its one file extent item, in the tree,
//! instead of a data extent of its own. A write that makes it bigger turns
//! the item into a regular extent (`ensure_coverage`).
//!
//! A file that compresses keeps its bytes inline compressed when they come
//! to at most a sector and squeeze into `max_inline` and into less than
//! they are (`can_cow_file_range_inline`, btrfs/246, btrfs/354); bytes that
//! do not shrink are kept inline as they are, if they fit.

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
        let how = match self.compresses(inode) {
            true => self.compress_for(ino, inode)?,
            false => None,
        };
        // Compressed, a whole sector may go inline (btrfs/310); as it is,
        // less than one.
        let sector = self.vol.sectorsize as u64;
        if (how.is_none() && (new_size > MAX_INLINE || new_size >= sector)) || new_size > sector {
            return Ok(None);
        }
        let (mut buf, had_inline) = match self.extents_in_range(ino, 0, u64::MAX)?.as_slice() {
            [] => (Vec::new(), false),
            [(0, FileExtent::Inline { .. }, _)] => {
                let mut b = alloc::vec![0u8; inode.size as usize];
                self.read(ino, 0, &mut b)?;
                (b, true)
            }
            _ => return Ok(None),
        };
        buf.resize(new_size as usize, 0);
        buf[offset as usize..end as usize].copy_from_slice(data);
        let sec = self.vol.sectorsize as usize;
        let packed = how
            .and_then(|(k, l)| Some((k, crate::codec::pack(k, l, &buf, sec)?)))
            .filter(|(_, z)| z.len() < buf.len() && z.len() as u64 <= MAX_INLINE);
        let item = match &packed {
            Some((kind, z)) => {
                let mut item = FileExtent::encode_inline(self.generation, z);
                put_u64(&mut item, 8, buf.len() as u64); // ram_bytes
                item[16] = *kind;
                item
            }
            None if new_size > MAX_INLINE => return Ok(None),
            None => FileExtent::encode_inline(self.generation, &buf),
        };
        if let Some((kind, _)) = &packed {
            self.note_compress_kind(*kind);
        }
        {
            let mut t = self.tree();
            if had_inline {
                t.delete(super::rt(ino), Key::new(super::ob(ino), EXTENT_DATA_KEY, 0))?;
            }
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
