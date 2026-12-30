//! `fallocate(FALLOC_FL_ZERO_RANGE)` as Linux btrfs does it: the whole
//! sectors of the range become preallocated room (which reads as zeros and
//! stays allocated), room preallocated there already staying as it is; the
//! bytes of a sector the range only partly covers are written as zeros,
//! where that sector holds data. (`PUNCH_HOLE` is `Btrfs::punch_hole`.)

use super::prealloc::is_prealloc;
use super::*;

impl Btrfs {
    /// Zero `[offset, offset + len)` of file `ino` as preallocated room.
    /// The size does not change (the caller grows the file first for a
    /// `ZERO_RANGE` without `KEEP_SIZE`).
    pub fn zero_range(&mut self, ino: u64, offset: u64, len: u64) -> Result<()> {
        let end = offset.checked_add(len).ok_or(Error::Invalid)?;
        if len == 0 {
            return Err(Error::Invalid);
        }
        self.prepare_mutation()?;
        let inode = self.read_inode(ino)?;
        match inode.kind() {
            FileKind::Dir => return Err(Error::IsDir),
            FileKind::Regular => {}
            _ => return Err(Error::Invalid),
        }
        let sector = self.vol.sectorsize as u64;
        let size = inode.size;
        let a = offset.div_ceil(sector) * sector;
        let b = end / sector * sector;
        // The partly covered sectors first (through `write`, which also
        // turns an inline file into a regular one where it must).
        let edges = if a < b {
            [(offset, a), (b, end)]
        } else {
            [(offset, end), (end, end)]
        };
        for (lo, hi) in edges {
            let hi = hi.min(size);
            if lo < hi && self.holds_data(ino, lo, hi)? {
                self.write(ino, lo, &alloc::vec![0u8; (hi - lo) as usize])?;
            }
        }
        if a >= b {
            return self.touch_times(ino);
        }
        let mut inode = self.read_inode(ino)?;
        self.set_nodatasum(ino, &mut inode)?;
        if matches!(
            self.extents_in_range(ino, 0, 1)?.first(),
            Some((_, FileExtent::Inline { .. }, _))
        ) {
            let size = inode.size;
            self.ensure_coverage(ino, &mut inode, size.max(1), 0, 0)?;
        }
        self.trim_room(ino, &mut inode, a, b)?;
        self.write_inode(ino, &inode)?;
        self.commit(false)?;
        self.fallocate(ino, a, b - a, true)?;
        self.touch_times(ino)
    }

    /// Whether `[lo, hi)` of file `ino` maps any written data.
    pub(crate) fn holds_data(&mut self, ino: u64, lo: u64, hi: u64) -> Result<bool> {
        Ok(self
            .extents_in_range(ino, lo, hi)?
            .iter()
            .any(|(_, ext, raw)| match ext {
                FileExtent::Regular { disk_bytenr, .. } => *disk_bytenr != 0 && !is_prealloc(raw),
                FileExtent::Inline { .. } => true,
            }))
    }

    fn touch_times(&mut self, ino: u64) -> Result<()> {
        let mut inode = self.read_inode(ino)?;
        let now = self.now();
        inode.mtime = now;
        inode.ctime = now;
        self.write_inode(ino, &inode)?;
        self.commit(false)
    }
}
