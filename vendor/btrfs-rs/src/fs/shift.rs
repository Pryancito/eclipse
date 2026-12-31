//! `fallocate(FALLOC_FL_COLLAPSE_RANGE)` and `(FALLOC_FL_INSERT_RANGE)`:
//! the mappings after a point move down over a range taken out, or up past
//! a hole put in, as XFS and ext4 do them (Linux btrfs has neither; the
//! tests ask for them all the same). A moved mapping keeps its extent; its
//! backref, which is its file offset less its extent offset, moves with it.

use super::reflink::remapped;
use super::*;

impl Btrfs {
    /// Take `[offset, offset + len)` out of file `ino`: what follows comes
    /// `len` bytes closer, the size shrinks by `len`. Both sector aligned,
    /// the range wholly inside the file (`EINVAL` otherwise).
    pub fn collapse_range(&mut self, ino: u64, offset: u64, len: u64) -> Result<()> {
        let mut inode = self.shift_prepare(ino, offset, len)?;
        let end = offset.checked_add(len).ok_or(Error::Invalid)?;
        if end >= inode.size {
            return Err(Error::Invalid);
        }
        self.unmap_range(ino, &mut inode, offset, end)?;
        // In key order: each lands in room the ones before it left.
        for (fo, ext, raw) in self.extents_in_range(ino, end, u64::MAX)? {
            if fo < end {
                continue;
            }
            self.move_mapping(ino, fo, fo - len, &ext, &raw)?;
        }
        inode.size -= len;
        self.shift_finish(ino, &mut inode)
    }

    /// Put a hole of `len` bytes into file `ino` at `offset`: what was
    /// there and after moves `len` bytes further, the size grows by `len`.
    /// Both sector aligned, `offset` inside the file (`EINVAL` otherwise).
    pub fn insert_range(&mut self, ino: u64, offset: u64, len: u64) -> Result<()> {
        let mut inode = self.shift_prepare(ino, offset, len)?;
        if offset >= inode.size {
            return Err(Error::Invalid);
        }
        let new_size = inode.size.checked_add(len).ok_or(Error::Invalid)?;
        if new_size > i64::MAX as u64 {
            return Err(Error::Invalid);
        }
        // A mapping across `offset` is cut there first (one more reference
        // to its extent, from the same backref).
        let generation = self.vol.transid;
        for (fo, ext, raw) in self.extents_in_range(ino, offset, offset + 1)? {
            if let FileExtent::Regular {
                disk_bytenr,
                disk_num_bytes,
                offset: eo,
                num_bytes,
                ..
            } = ext
            {
                if fo < offset && offset < fo + num_bytes {
                    let tail = remapped(
                        &raw,
                        generation,
                        eo + (offset - fo),
                        fo + num_bytes - offset,
                    );
                    {
                        let mut t = self.tree();
                        t.update_in_place(rt(ino), Key::new(ob(ino), EXTENT_DATA_KEY, fo), |d| {
                            put_u64(d, 45, offset - fo)
                        })?;
                        t.insert(rt(ino), Key::new(ob(ino), EXTENT_DATA_KEY, offset), &tail)?;
                    }
                    if disk_bytenr != 0 {
                        self.add_data_ref(disk_bytenr, disk_num_bytes, ino, fo.wrapping_sub(eo))?;
                    }
                }
            }
        }
        // Last first: each moves into room past the one after it.
        let mut items = self.extents_in_range(ino, offset, u64::MAX)?;
        items.retain(|(fo, _, _)| *fo >= offset);
        for (fo, ext, raw) in items.into_iter().rev() {
            self.move_mapping(ino, fo, fo + len, &ext, &raw)?;
        }
        self.insert_hole(ino, offset, offset + len)?;
        inode.size = new_size;
        self.shift_finish(ino, &mut inode)
    }

    fn shift_prepare(&mut self, ino: u64, offset: u64, len: u64) -> Result<InodeItem> {
        self.prepare_mutation()?;
        self.check_subvol_writable(ino)?;
        self.qgroup_reserve_meta(ino)?;
        let mut inode = self.read_inode(ino)?;
        match inode.kind() {
            FileKind::Dir => return Err(Error::IsDir),
            FileKind::Regular => {}
            _ => return Err(Error::Invalid),
        }
        let sector = self.vol.sectorsize as u64;
        if len == 0 || !offset.is_multiple_of(sector) || !len.is_multiple_of(sector) {
            return Err(Error::Invalid);
        }
        self.set_nodatasum(ino, &mut inode)?;
        // An inline extent becomes a regular one: only those move.
        if matches!(
            self.extents_in_range(ino, 0, 1)?.first(),
            Some((_, FileExtent::Inline { .. }, _))
        ) {
            let size = inode.size;
            self.ensure_coverage(ino, &mut inode, size.max(1), 0, 0)?;
        }
        Ok(inode)
    }

    fn shift_finish(&mut self, ino: u64, inode: &mut InodeItem) -> Result<()> {
        let now = self.now();
        inode.mtime = now;
        inode.ctime = now;
        self.write_inode(ino, inode)?;
        self.commit(false)
    }

    /// The mapping at file offset `from` (item `raw`) to file offset `to`.
    fn move_mapping(
        &mut self,
        ino: u64,
        from: u64,
        to: u64,
        ext: &FileExtent,
        raw: &[u8],
    ) -> Result<()> {
        {
            let mut t = self.tree();
            t.delete(rt(ino), Key::new(ob(ino), EXTENT_DATA_KEY, from))?;
            t.insert(rt(ino), Key::new(ob(ino), EXTENT_DATA_KEY, to), raw)?;
        }
        if let FileExtent::Regular {
            disk_bytenr,
            disk_num_bytes,
            offset: eo,
            ..
        } = *ext
        {
            if disk_bytenr != 0 {
                // The new reference first, so the extent is never let go.
                self.add_data_ref(disk_bytenr, disk_num_bytes, ino, to.wrapping_sub(eo))?;
                self.drop_data_ref(
                    disk_bytenr,
                    disk_num_bytes,
                    ino,
                    from.wrapping_sub(eo),
                    false,
                )?;
            }
        }
        self.apply_pending()
    }
}
