//! Preallocated ("unwritten") extents: `fallocate` reserves space for a
//! range as `FILE_EXTENT_PREALLOC` items, which read as zeros, cost nothing
//! to make (no zeroing) and are reported unwritten by `FS_IOC_FIEMAP`. A
//! write into one turns the sectors it touches into a regular extent in
//! place, cutting the item around them, as Linux's NOCOW write path does.

use super::reflink::remapped;
use super::*;

/// Whether file extent item `raw` is a preallocated one.
pub(crate) fn is_prealloc(raw: &[u8]) -> bool {
    raw.get(20) == Some(&FILE_EXTENT_PREALLOC)
}

impl Btrfs {
    /// `fallocate(mode 0 or FALLOC_FL_KEEP_SIZE)`: space for every sector
    /// of `[offset, offset + len)` that has none (a hole, nothing), as
    /// preallocated extents; what has data stays as it is. The size grows
    /// to the end of the range unless `keep_size`. ENOSPC changes nothing.
    pub fn fallocate(&mut self, ino: u64, offset: u64, len: u64, keep_size: bool) -> Result<()> {
        if len == 0 {
            return Err(Error::Invalid);
        }
        let end = offset.checked_add(len).ok_or(Error::Invalid)?;
        self.prepare_mutation()?;
        let mut inode = self.read_inode(ino)?;
        match inode.kind() {
            FileKind::Dir => return Err(Error::IsDir),
            FileKind::Regular => {}
            _ => return Err(Error::Invalid),
        }
        let sector = self.vol.sectorsize as u64;
        let a = offset / sector * sector;
        let b = end.div_ceil(sector) * sector;
        self.set_nodatasum(ino, &mut inode)?;
        // An inline extent becomes a regular one first (a file's data is
        // inline only when it is all there is).
        if matches!(
            self.extents_in_range(ino, 0, 1)?.first(),
            Some((_, FileExtent::Inline { .. }, _))
        ) {
            let size = inode.size;
            self.ensure_coverage(ino, &mut inode, size.max(1), 0, 0)?;
        }
        // Speculative room past the end (never written) is no one's data:
        // what is asked for there becomes preallocated room like a hole
        // would (generic/094: a later FIEMAP finds it unwritten).
        let eof = inode.size.div_ceil(sector) * sector;
        if b > eof {
            self.trim_room(ino, &mut inode, a.max(eof), b)?;
        }
        // What was trimmed is gone from the tree whatever comes next: the
        // inode's nbytes goes with it now, not only when the fallocate
        // succeeds (an ENOSPC below left nbytes counting the room it no
        // longer had: "nbytes wrong", generic/083).
        self.write_inode(ino, &inode)?;
        let mut gaps: Vec<(u64, u64)> = Vec::new();
        let mut pos = a;
        for (fo, ext, _) in self.extents_in_range(ino, a, b)? {
            if let FileExtent::Regular {
                disk_bytenr,
                num_bytes,
                ..
            } = ext
            {
                if disk_bytenr == 0 {
                    continue;
                }
                if fo > pos {
                    gaps.push((pos, fo.min(b)));
                }
                pos = pos.max(fo + num_bytes);
            }
        }
        if pos < b {
            gaps.push((pos, b));
        }
        let total: u64 = gaps.iter().map(|(s, e)| e - s).sum();
        if self.qgroup_would_exceed(super::rt(ino), total) {
            return Err(Error::QuotaExceeded);
        }
        let _ = self.ensure_data_space(total);
        let mut got_all: Vec<(u64, u64, u64)> = Vec::new();
        for &(s, e) in &gaps {
            let mut at = s;
            while at < e {
                match self.alloc.alloc_data(e - at) {
                    Ok((bytenr, got)) => {
                        let got = got.min(e - at);
                        got_all.push((at, bytenr, got));
                        at += got;
                    }
                    Err(err) => {
                        for (_, bytenr, got) in got_all {
                            self.alloc.unreserve_data(bytenr, got)?;
                        }
                        return Err(err);
                    }
                }
            }
        }
        // Older layouts map every byte up to the last extent.
        let mapped = self.mapped_end(ino)?;
        if mapped < a {
            self.insert_hole(ino, mapped, a)?;
        }
        for (at, bytenr, got) in got_all {
            self.unmap_range(ino, &mut inode, at, at + got)?;
            self.alloc
                .note_data_extent(bytenr, got, super::rt(ino), super::ob(ino), at);
            let mut ext = FileExtent::encode_regular(self.vol.transid, bytenr, got, 0, got);
            ext[20] = FILE_EXTENT_PREALLOC;
            {
                let mut t = self.tree();
                t.insert(
                    super::rt(ino),
                    Key::new(super::ob(ino), EXTENT_DATA_KEY, at),
                    &ext,
                )?;
            }
            inode.nbytes += got;
        }
        self.apply_pending()?;
        let now = self.now();
        if !keep_size && end > inode.size {
            inode.size = end;
            inode.mtime = now;
        }
        inode.ctime = now;
        self.write_inode(ino, &inode)?;
        self.commit(false)
    }

    /// Before a write of `data` at `offset`: the sectors of it that an
    /// unshared preallocated extent maps become regular, the bytes of those
    /// sectors outside the write zeroed, so the write goes there in place.
    /// A shared one is left for the write to copy.
    ///
    /// The sectors get their bytes (`data`, zeros around it) before the
    /// extent is marked written: a write the device refuses leaves the
    /// room preallocated, reading zeros, as it was (generic/250). True
    /// when that was the whole write.
    pub(crate) fn convert_prealloc(
        &mut self,
        ino: u64,
        inode: &mut InodeItem,
        offset: u64,
        data: &[u8],
    ) -> Result<bool> {
        let end = offset + data.len() as u64;
        let sector = self.vol.sectorsize as u64;
        let a = offset / sector * sector;
        let b = end.div_ceil(sector) * sector;
        let generation = self.vol.transid;
        let _ = inode;
        let mut changed = false;
        let mut done = 0;
        for (fo, ext, raw) in self.extents_in_range(ino, a, b)? {
            if !is_prealloc(&raw) {
                continue;
            }
            let FileExtent::Regular {
                disk_bytenr,
                disk_num_bytes,
                offset: eo,
                num_bytes,
                ..
            } = ext
            else {
                continue;
            };
            if disk_bytenr == 0 || self.is_shared(disk_bytenr) {
                continue;
            }
            let fe = fo + num_bytes;
            let lo = fo.max(a);
            let hi = fe.min(b);
            if lo >= hi {
                continue;
            }
            let at = |f: u64| disk_bytenr + eo + (f - fo);
            let mut bytes = alloc::vec![0u8; (hi - lo) as usize];
            let (s, e) = (lo.max(offset), hi.min(end));
            if s < e {
                bytes[(s - lo) as usize..(e - lo) as usize]
                    .copy_from_slice(&data[(s - offset) as usize..(e - offset) as usize]);
            }
            self.vol.write_logical(at(lo), &bytes)?;
            done += hi - lo;
            let key = Key::new(super::ob(ino), EXTENT_DATA_KEY, fo);
            let mut pieces = 1;
            {
                let mut t = self.tree();
                if lo > fo {
                    t.update_in_place(super::rt(ino), key, |d| put_u64(d, 45, lo - fo))?;
                    let mut d = remapped(&raw, generation, eo + (lo - fo), hi - lo);
                    d[20] = FILE_EXTENT_REG;
                    t.insert(
                        super::rt(ino),
                        Key::new(super::ob(ino), EXTENT_DATA_KEY, lo),
                        &d,
                    )?;
                    pieces += 1;
                } else {
                    t.update_in_place(super::rt(ino), key, |d| {
                        put_u64(d, 0, generation);
                        d[20] = FILE_EXTENT_REG;
                        put_u64(d, 45, hi - fo);
                    })?;
                }
                if hi < fe {
                    let d = remapped(&raw, generation, eo + (hi - fo), fe - hi);
                    t.insert(
                        super::rt(ino),
                        Key::new(super::ob(ino), EXTENT_DATA_KEY, hi),
                        &d,
                    )?;
                    pieces += 1;
                }
            }
            for _ in 1..pieces {
                self.add_data_ref(disk_bytenr, disk_num_bytes, ino, fo.wrapping_sub(eo))?;
            }
            changed = true;
        }
        if changed {
            self.apply_pending()?;
        }
        // Every sector of the write had its bytes written here.
        Ok(done == b - a)
    }
}

impl Btrfs {
    /// Give back the speculative room (zeroed data extents `ensure_coverage`
    /// laid past the end) inside `[from, to)` (sector aligned, past the
    /// old end): a grow that skips over it leaves a hole there, as on
    /// Linux, not zeros that `SEEK_HOLE` and `FIEMAP` see as data
    /// (generic/225). Preallocated room stays.
    pub(crate) fn trim_room(
        &mut self,
        ino: u64,
        inode: &mut InodeItem,
        from: u64,
        to: u64,
    ) -> Result<()> {
        if from >= to {
            return Ok(());
        }
        let mut cuts: Vec<(u64, u64)> = Vec::new();
        for (fo, ext, raw) in self.extents_in_range(ino, from, to)? {
            if let FileExtent::Regular {
                disk_bytenr,
                num_bytes,
                ..
            } = ext
            {
                if disk_bytenr == 0 || is_prealloc(&raw) {
                    continue;
                }
                let (lo, hi) = (fo.max(from), (fo + num_bytes).min(to));
                if lo < hi {
                    cuts.push((lo, hi));
                }
            }
        }
        for (lo, hi) in cuts {
            self.unmap_range(ino, inode, lo, hi)?;
            self.insert_hole(ino, lo, hi)?;
        }
        Ok(())
    }
}
