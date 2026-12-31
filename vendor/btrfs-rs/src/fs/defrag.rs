//! `BTRFS_IOC_DEFRAG_RANGE`: a run of data extents that follow each other
//! in the file but not on the volume is written again into new space, as
//! one extent where the free space allows. Holes and preallocated room
//! stay as they are (a file that is only holes and lone extents does not
//! change), and so does a run that is one extent already.
//!
//! With compression asked for (`BTRFS_DEFRAG_RANGE_COMPRESS`, `btrfs
//! filesystem defragment -c`) every data extent of the range is written
//! again, compressed with that algorithm where it saves room. A file
//! without checksums takes that only for the whole file (it then gets them:
//! compressed extents need them); a `nodatacow` one is defragmented as
//! usual, uncompressed, as on Linux (`btrfs_inode_can_compress`).

use super::prealloc::is_prealloc;
use super::*;

/// The most of a run rewritten in one step (bytes held in memory).
const DEFRAG_STEP: u64 = 8 << 20;

impl Btrfs {
    /// [`Btrfs::defrag_range`], compressing as `compress` (algorithm,
    /// level) when it is given; algorithm `COMPRESS_NONE` writes every
    /// extent again uncompressed (`--nocomp`).
    pub fn defrag_range_compress(
        &mut self,
        ino: u64,
        start: u64,
        len: u64,
        extent_thresh: u64,
        compress: Option<(u8, u8)>,
    ) -> Result<()> {
        let Some(how) = compress else {
            return self.defrag_range(ino, start, len, extent_thresh);
        };
        self.prepare_mutation()?;
        let mut inode = self.read_inode(ino)?;
        match inode.kind() {
            FileKind::Dir => return Err(Error::IsDir),
            FileKind::Regular => {}
            _ => return Err(Error::Invalid),
        }
        let size = inode.size;
        let sector = self.vol.sectorsize as u64;
        let s = start / sector * sector;
        let end = start.saturating_add(len).min(size);
        let whole = s == 0 && end >= size;
        // `COMPRESS_NONE` (`--nocomp`): written again uncompressed, which a
        // file without checksums is already.
        let plain = how.0 == crate::structs::COMPRESS_NONE;
        if inode.flags & crate::structs::INODE_NODATACOW != 0
            || self.vol.sb.csum_type() != 0
            || (inode.flags & INODE_NODATASUM != 0 && (!whole || plain))
        {
            return self.defrag_range(ino, start, len, extent_thresh);
        }
        if s >= end {
            return Ok(());
        }
        // What holds data: holes and preallocated room stay.
        let mut pieces: Vec<(u64, u64)> = Vec::new();
        for (fo, ext, raw) in self.extents_in_range(ino, s, end)? {
            let (lo, hi) = match ext {
                FileExtent::Regular {
                    disk_bytenr,
                    num_bytes,
                    ..
                } if disk_bytenr != 0 && !is_prealloc(&raw) => (fo, fo + num_bytes),
                FileExtent::Inline { ram_bytes, .. } => (0, ram_bytes),
                _ => continue,
            };
            let (lo, hi) = (lo.max(s), hi.min(end));
            match pieces.last_mut() {
                Some(p) if p.1 == lo => p.1 = hi,
                _ if lo < hi => pieces.push((lo, hi)),
                _ => {}
            }
        }
        if inode.flags & INODE_NODATASUM != 0 {
            // The whole file is written again, with checksums.
            inode.flags &= !INODE_NODATASUM;
            self.write_inode(ino, &inode)?;
        }
        self.defrag_compress = Some(how);
        let r = (|| {
            for (lo, hi) in pieces {
                let mut at = lo;
                while at < hi {
                    let step = (hi - at).min(DEFRAG_STEP);
                    let mut buf = alloc::vec![0u8; step as usize];
                    self.read(ino, at, &mut buf)?;
                    if !self.csummed_write(ino, &mut inode, at, &buf)? {
                        return Err(Error::NoSpace);
                    }
                    at += step;
                }
            }
            Ok(())
        })();
        self.defrag_compress = None;
        r?;
        self.write_inode(ino, &inode)?;
        self.commit(false)
    }

    /// Defragment `[start, start + len)` of file `ino` (`len` may reach
    /// past the end). Extents of `extent_thresh` bytes or more (0: no
    /// limit) count as fine where they are. A shared extent rewritten this
    /// way stops being shared, as on Linux.
    pub fn defrag_range(
        &mut self,
        ino: u64,
        start: u64,
        len: u64,
        extent_thresh: u64,
    ) -> Result<()> {
        self.prepare_mutation()?;
        let mut inode = self.read_inode(ino)?;
        match inode.kind() {
            FileKind::Dir => return Err(Error::IsDir),
            FileKind::Regular => {}
            _ => return Err(Error::Invalid),
        }
        let size = inode.size;
        let sector = self.vol.sectorsize as u64;
        let end = start
            .saturating_add(len)
            .min(size.div_ceil(sector) * sector);
        if start >= end {
            return Ok(());
        }
        // Runs: (file start, file end, extents in it, all already one
        // physical stretch).
        let mut runs: Vec<(u64, u64, usize, bool)> = Vec::new();
        let mut last_phys_end = 0u64;
        for (fo, ext, raw) in self.extents_in_range(ino, start, end)? {
            let FileExtent::Regular {
                disk_bytenr,
                offset: eo,
                num_bytes,
                compression,
                ..
            } = ext
            else {
                continue;
            };
            if disk_bytenr == 0 || is_prealloc(&raw) {
                continue;
            }
            let (lo, hi) = (fo.max(start), (fo + num_bytes).min(end));
            if lo >= hi {
                continue;
            }
            let big = extent_thresh != 0 && num_bytes >= extent_thresh;
            let phys = disk_bytenr + eo;
            match runs.last_mut() {
                Some(r) if r.1 == fo && !big && compression == COMPRESS_NONE => {
                    if r.2 > 0 {
                        r.3 &= last_phys_end == phys;
                    }
                    r.1 = hi;
                    r.2 += 1;
                }
                _ if big || compression != COMPRESS_NONE => {}
                _ => runs.push((lo, hi, 1, true)),
            }
            last_phys_end = phys + num_bytes;
            if big || compression != COMPRESS_NONE {
                // Nothing continues a run past it.
                runs.push((hi, hi, 0, true));
            }
        }
        for (lo, hi, n, contiguous) in runs {
            if n < 2 || contiguous {
                continue;
            }
            let mut at = lo;
            while at < hi {
                let step = (hi - at).min(DEFRAG_STEP);
                let take = step.min(size.saturating_sub(at));
                if take == 0 {
                    break;
                }
                let mut buf = alloc::vec![0u8; take as usize];
                self.read(ino, at, &mut buf)?;
                self.cow_write(ino, &mut inode, at, &buf)?;
                at += step;
            }
        }
        self.write_inode(ino, &inode)?;
        self.commit(false)
    }
}
