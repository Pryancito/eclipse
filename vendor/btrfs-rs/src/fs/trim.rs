//! `FITRIM` (`fstrim`): how much free space a range of the volume holds,
//! as `btrfs_trim_fs` counts it. The free space of each block group within
//! the range, in pieces of at least `minlen`, and the space of the device
//! no chunk uses. The device is told nothing: it has no discard to hear it,
//! and a discard is only a hint.

use super::Btrfs;
use crate::{Error, Result};

impl Btrfs {
    /// The bytes `fstrim` would discard in `[start, start + len)`, given in
    /// the volume's logical addresses. `Invalid` (`EINVAL`) for a
    /// range that starts at `u64::MAX` or wraps around, as on Linux.
    pub fn trim(&mut self, start: u64, len: u64, minlen: u64) -> Result<u64> {
        if start == u64::MAX {
            return Err(Error::Invalid);
        }
        let end = match len {
            u64::MAX => u64::MAX,
            len => start.checked_add(len).ok_or(Error::Invalid)?,
        };
        let minlen = minlen.max(self.vol.sectorsize as u64);
        let mut trimmed = 0u64;
        for (s, l) in self.alloc.free.iter_overlapping(start, end) {
            let from = s.max(start);
            let to = s.saturating_add(l).min(end);
            if to > from && to - from >= minlen {
                trimmed += to - from;
            }
        }
        // The device's space outside every chunk (`btrfs_trim_free_extents`),
        // past the area kept for the superblock.
        for (_, l) in self.alloc.dev_free.iter() {
            if l >= minlen {
                trimmed += l;
            }
        }
        Ok(trimmed)
    }
}
