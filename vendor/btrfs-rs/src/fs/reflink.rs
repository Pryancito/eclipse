//! Shared data extents: reference counts, copy-on-write of a shared
//! extent, `FICLONE`/`FICLONERANGE` and `FIDEDUPERANGE`.
//!
//! A data extent is referenced from file extent items; the extent tree
//! holds, for each extent, an `EXTENT_ITEM` whose `refs` is the number of
//! file extent items pointing into it, and backrefs that say who they are:
//! `(root, inode, offset, count)` where `offset` is the file offset at which
//! byte 0 of the extent would sit (`key.offset - extent offset`, wrapping as
//! a `u64`, as Linux computes it) and `count` the number of items of that
//! inode with that offset. The first one is inline in the extent item (what
//! every extent this driver allocates starts with); later ones are keyed
//! items `(bytenr, EXTENT_DATA_REF_KEY, hash_extent_data_ref(..))`, Linux's
//! own layout, so a Linux kernel finds them when it frees the extent.
//!
//! Files here are `NODATACOW`: an extent referenced once is overwritten in
//! place. An extent referenced more than once (`refs > 1`, kept in
//! [`Btrfs::shared`] so the write path asks memory, not the extent tree) is
//! never written: the write goes to a new extent and only this file's
//! mapping moves there ([`Btrfs::cow_write`]), as Linux does for a shared
//! extent of a `nodatacow` file.

use super::*;

/// Size of an inline `EXTENT_DATA_REF` (type byte included).
const INLINE_DATA_REF_LEN: usize = 1 + 28;
/// Size of a keyed `EXTENT_DATA_REF` item.
const DATA_REF_ITEM_LEN: usize = 28;
/// `BTRFS_EXTENT_OWNER_REF_KEY` (simple quotas): an inline root, no count.
const EXTENT_OWNER_REF_KEY: u8 = 172;

/// Linux's `hash_extent_data_ref`: the key offset of a keyed data backref.
pub fn hash_extent_data_ref(root: u64, owner: u64, offset: u64) -> u64 {
    let high = crate::crc::crc32c_update(!0, &root.to_le_bytes());
    let low = crate::crc::crc32c_update(!0, &owner.to_le_bytes());
    let low = crate::crc::crc32c_update(low, &offset.to_le_bytes());
    ((high as u64) << 31) ^ low as u64
}

/// Where the inline data backref `(root, owner, offset)` is in extent item
/// `item`, if it is there: the position of its type byte.
fn find_inline_data_ref(item: &[u8], root: u64, owner: u64, offset: u64) -> Option<usize> {
    let mut p = EXTENT_ITEM_LEN;
    // A tree block's item carries a tree_block_info before its refs; a data
    // extent's does not.
    if get_u64(item, 16) & EXTENT_FLAG_DATA == 0 {
        return None;
    }
    while p < item.len() {
        let len = match item[p] {
            EXTENT_DATA_REF_KEY => {
                if p + INLINE_DATA_REF_LEN > item.len() {
                    return None;
                }
                if get_u64(item, p + 1) == root
                    && get_u64(item, p + 9) == owner
                    && get_u64(item, p + 17) == offset
                {
                    return Some(p);
                }
                INLINE_DATA_REF_LEN
            }
            SHARED_DATA_REF_KEY => 1 + 12,
            TREE_BLOCK_REF_KEY | SHARED_BLOCK_REF_KEY | EXTENT_OWNER_REF_KEY => 1 + 8,
            _ => return None,
        };
        p += len;
    }
    None
}

/// Whether extent item `item` is a data extent that a write must not
/// change in place (read at mount into [`Btrfs::shared`]): as Linux's
/// `check_committed_ref`, anything but one inline backref holding every
/// reference. Pieces of one mapping cut apart (a punched hole, a write into
/// preallocated space) share a backref and stay writable.
pub(super) fn shared_item(item: &[u8]) -> bool {
    if item.len() < EXTENT_ITEM_LEN || get_u64(item, 16) & EXTENT_FLAG_DATA == 0 {
        return false;
    }
    let refs = get_u64(item, 0);
    if refs <= 1 {
        return false;
    }
    let p = crate::squota::data_refs_start(item);
    !(item.len() == p + INLINE_DATA_REF_LEN
        && item[p] == EXTENT_DATA_REF_KEY
        && get_u32(item, p + 25) as u64 == refs)
}

/// A file extent item `raw` (regular or prealloc) mapping `num_bytes` from
/// extent offset `offset`, generation `generation`: the rest (disk extent,
/// compression, type, `ram_bytes`) stays as it was.
pub(super) fn remapped(raw: &[u8], generation: u64, offset: u64, num_bytes: u64) -> Vec<u8> {
    let mut d = raw[..FILE_EXTENT_REG_LEN].to_vec();
    put_u64(&mut d, 0, generation);
    // A plain extent's ram_bytes is its length on disk (older versions of
    // this driver set it to the mapping's length when cutting one).
    if d[16] == COMPRESS_NONE && get_u64(&d, 21) != 0 {
        let disk = get_u64(&d, 29);
        put_u64(&mut d, 8, disk);
    }
    put_u64(&mut d, 37, offset);
    put_u64(&mut d, 45, num_bytes);
    d
}

impl Btrfs {
    /// Whether data extent `bytenr` has more than one reference (a write
    /// must not land on it in place).
    pub(crate) fn is_shared(&self, bytenr: u64) -> bool {
        self.shared.contains(&bytenr)
    }

    /// Add one reference from inode `ino`, backref offset `off`, to data
    /// extent `[bytenr, bytenr + len)`.
    pub(crate) fn add_data_ref(&mut self, bytenr: u64, len: u64, ino: u64, off: u64) -> Result<()> {
        self.note_extent_touched(bytenr)?;
        // An extent allocated in this round has its item still queued.
        self.apply_pending()?;
        let key = Key::new(bytenr, EXTENT_ITEM_KEY, len);
        let item = {
            let mut t = self.tree();
            t.get(EXTENT_TREE, key)?
        }
        .ok_or(Error::Corrupt("shared data extent has no extent item"))?;
        if item.len() < EXTENT_ITEM_LEN {
            return Err(Error::Corrupt("extent item"));
        }
        let inline = find_inline_data_ref(&item, super::rt(ino), super::ob(ino), off);
        {
            let mut t = self.tree();
            t.update_in_place(EXTENT_TREE, key, |d| {
                put_u64(d, 0, get_u64(d, 0) + 1);
                if let Some(p) = inline {
                    put_u32(d, p + 25, get_u32(d, p + 25) + 1);
                }
            })?;
        }
        if inline.is_none() {
            self.bump_keyed_data_ref(bytenr, ino, off)?;
        }
        self.refresh_shared(key)?;
        self.apply_pending()
    }

    /// Note again whether the data extent of item `key` is shared.
    fn refresh_shared(&mut self, key: Key) -> Result<()> {
        let item = {
            let mut t = self.tree();
            t.get(EXTENT_TREE, key)?
        };
        if item.as_deref().is_some_and(shared_item) {
            self.shared.insert(key.objectid);
        } else {
            self.shared.remove(&key.objectid);
        }
        Ok(())
    }

    /// Count one more keyed backref `(super::rt(ino), super::ob(ino), off)` of extent
    /// `bytenr`, making the item if there is none. Hash collisions take the
    /// next key offset, as Linux does.
    fn bump_keyed_data_ref(&mut self, bytenr: u64, ino: u64, off: u64) -> Result<()> {
        let mut h = hash_extent_data_ref(super::rt(ino), super::ob(ino), off);
        loop {
            let key = Key::new(bytenr, EXTENT_DATA_REF_KEY, h);
            let mut t = self.tree();
            match t.get(EXTENT_TREE, key)? {
                Some(d) if d.len() >= DATA_REF_ITEM_LEN => {
                    if get_u64(&d, 0) == super::rt(ino)
                        && get_u64(&d, 8) == super::ob(ino)
                        && get_u64(&d, 16) == off
                    {
                        return t.update_in_place(EXTENT_TREE, key, |d| {
                            put_u32(d, 24, get_u32(d, 24) + 1);
                        });
                    }
                }
                Some(_) => return Err(Error::Corrupt("extent data ref")),
                None => {
                    let mut d = [0u8; DATA_REF_ITEM_LEN];
                    put_u64(&mut d, 0, super::rt(ino));
                    put_u64(&mut d, 8, super::ob(ino));
                    put_u64(&mut d, 16, off);
                    put_u32(&mut d, 24, 1);
                    return t.insert(EXTENT_TREE, key, &d);
                }
            }
            h = h.wrapping_add(1);
        }
    }

    /// Take away one reference from inode `ino`, backref offset `off`, to
    /// data extent `[bytenr, bytenr + len)`; the last one frees it and its
    /// checksums.
    pub(crate) fn drop_data_ref(
        &mut self,
        bytenr: u64,
        len: u64,
        ino: u64,
        off: u64,
    ) -> Result<()> {
        self.note_extent_touched(bytenr)?;
        self.apply_pending()?;
        let key = Key::new(bytenr, EXTENT_ITEM_KEY, len);
        let item = {
            let mut t = self.tree();
            t.get(EXTENT_TREE, key)?
        };
        let Some(item) = item.filter(|i| i.len() >= EXTENT_ITEM_LEN) else {
            // As before reference counts: a foreign image with the item
            // missing still gets its space back.
            warn!("btrfs: freed data extent {} has no extent item", bytenr);
            self.shared.remove(&bytenr);
            self.alloc.unreserve_data(bytenr, len)?;
            return Ok(());
        };
        let refs = get_u64(&item, 0);
        if refs <= 1 {
            {
                let mut t = self.tree();
                t.delete(EXTENT_TREE, key)?;
            }
            self.squota_data_freed(&item, len);
            self.drop_keyed_data_ref(bytenr, ino, off)?;
            self.shared.remove(&bytenr);
            self.alloc.unreserve_data(bytenr, len)?;
            // Whoever drops the last reference, the extent's checksums go
            // with it, as on Linux: a file without them may have shared it
            // with one that had them, and stale ones left for the next
            // owner of the room are "odd csum item" (btrfs/004).
            self.remove_csum_range(bytenr, bytenr + len)?;
            return self.apply_pending();
        }
        match find_inline_data_ref(&item, super::rt(ino), super::ob(ino), off) {
            Some(p) if get_u32(&item, p + 25) > 1 => {
                let mut t = self.tree();
                t.update_in_place(EXTENT_TREE, key, |d| {
                    put_u64(d, 0, refs - 1);
                    put_u32(d, p + 25, get_u32(d, p + 25) - 1);
                })?;
            }
            Some(p) => {
                // Its last count: the inline ref goes, the item shrinks.
                let mut d = item.clone();
                d.drain(p..p + INLINE_DATA_REF_LEN);
                put_u64(&mut d, 0, refs - 1);
                let mut t = self.tree();
                t.set_item(EXTENT_TREE, key, &d)?;
            }
            None => {
                if !self.drop_keyed_data_ref(bytenr, ino, off)? {
                    warn!(
                        "btrfs: data extent {} has no backref for inode {} offset {:#x}",
                        bytenr, ino, off
                    );
                }
                let mut t = self.tree();
                t.update_in_place(EXTENT_TREE, key, |d| put_u64(d, 0, refs - 1))?;
            }
        }
        self.refresh_shared(key)?;
        self.apply_pending()
    }

    /// Count one keyed backref `(super::rt(ino), super::ob(ino), off)` of extent `bytenr`
    /// less (the item goes with its last count). Whether there was one.
    fn drop_keyed_data_ref(&mut self, bytenr: u64, ino: u64, off: u64) -> Result<bool> {
        let mut h = hash_extent_data_ref(super::rt(ino), super::ob(ino), off);
        loop {
            let key = Key::new(bytenr, EXTENT_DATA_REF_KEY, h);
            let mut t = self.tree();
            match t.get(EXTENT_TREE, key)? {
                Some(d) if d.len() >= DATA_REF_ITEM_LEN => {
                    if get_u64(&d, 0) == super::rt(ino)
                        && get_u64(&d, 8) == super::ob(ino)
                        && get_u64(&d, 16) == off
                    {
                        if get_u32(&d, 24) > 1 {
                            t.update_in_place(EXTENT_TREE, key, |d| {
                                put_u32(d, 24, get_u32(d, 24) - 1);
                            })?;
                        } else {
                            t.delete(EXTENT_TREE, key)?;
                        }
                        return Ok(true);
                    }
                }
                _ => return Ok(false),
            }
            h = h.wrapping_add(1);
        }
    }

    /// Remove every mapping of file `ino` inside `[start, end)` (sector
    /// aligned, `end` may be `u64::MAX`): items across an edge are cut, a
    /// piece of extent left on both sides of the range is one more reference
    /// to it, a mapping that goes entirely is one less. Leaves a gap, which
    /// the caller fills (or not, on a `NO_HOLES` volume).
    pub(crate) fn unmap_range(
        &mut self,
        ino: u64,
        inode: &mut InodeItem,
        start: u64,
        end: u64,
    ) -> Result<()> {
        let generation = self.vol.transid;
        for (fo, ext, raw) in self.extents_in_range(ino, start, end)? {
            let key = Key::new(super::ob(ino), EXTENT_DATA_KEY, fo);
            match ext {
                FileExtent::Inline { ram_bytes, .. } => {
                    if start < ram_bytes.max(1) {
                        let mut t = self.tree();
                        t.delete(super::rt(ino), key)?;
                        inode.nbytes = inode.nbytes.saturating_sub(ram_bytes);
                    }
                }
                FileExtent::Regular {
                    disk_bytenr,
                    disk_num_bytes,
                    offset: eo,
                    num_bytes,
                    ..
                } => {
                    let fe = fo + num_bytes;
                    if fe <= start || fo >= end {
                        continue;
                    }
                    let head = fo < start;
                    let tail = fe > end;
                    {
                        let mut t = self.tree();
                        if head {
                            t.update_in_place(super::rt(ino), key, |d| put_u64(d, 45, start - fo))?;
                        } else {
                            t.delete(super::rt(ino), key)?;
                        }
                        if tail {
                            let d = remapped(&raw, generation, eo + (end - fo), fe - end);
                            t.insert(
                                super::rt(ino),
                                Key::new(super::ob(ino), EXTENT_DATA_KEY, end),
                                &d,
                            )?;
                        }
                    }
                    if disk_bytenr == 0 {
                        continue;
                    }
                    let gone = fe.min(end) - fo.max(start);
                    inode.nbytes = inode.nbytes.saturating_sub(gone);
                    let backref = fo.wrapping_sub(eo);
                    match (head, tail) {
                        (false, false) => {
                            self.drop_data_ref(disk_bytenr, disk_num_bytes, ino, backref)?
                        }
                        (true, true) => {
                            self.add_data_ref(disk_bytenr, disk_num_bytes, ino, backref)?
                        }
                        _ => {}
                    }
                }
            }
        }
        self.apply_pending()
    }

    /// Whether a store into `[offset, offset + len)` of file `ino` will find
    /// room when it is written: in place where the range is this file's
    /// own written or preallocated room, otherwise only while the volume
    /// has the space for new data (`page_mkwrite` on a full volume: a store
    /// to a reflinked range then has nowhere to go, generic/173).
    pub fn can_store(&mut self, ino: u64, offset: u64, len: u64) -> Result<bool> {
        let sector = self.vol.sectorsize as u64;
        let a = offset / sector * sector;
        let b = offset.saturating_add(len.max(1)).div_ceil(sector) * sector;
        let extents = self.extents_in_range(ino, a, b)?;
        let own_room = extents.iter().all(|(_, ext, raw)| match ext {
            FileExtent::Regular { disk_bytenr, .. } => {
                prealloc::is_prealloc(raw) && !self.is_shared(*disk_bytenr)
            }
            FileExtent::Inline { .. } => false,
        });
        if (!extents.is_empty() && own_room) || self.writable_in_place(&extents, a, b) {
            return Ok(true);
        }
        Ok(self.data_room() >= b - a)
    }

    /// Whether `[offset, end)` of file `ino` is mapped by extents this
    /// file alone may write in place: no gap, no hole, nothing shared or
    /// compressed. `extents` is `extents_in_range(ino, offset, end)`.
    pub(crate) fn writable_in_place(
        &self,
        extents: &[(u64, FileExtent, Vec<u8>)],
        offset: u64,
        end: u64,
    ) -> bool {
        let mut done = offset;
        for (fo, ext, raw) in extents {
            let FileExtent::Regular {
                disk_bytenr,
                num_bytes,
                compression,
                ..
            } = ext
            else {
                return false;
            };
            if prealloc::is_prealloc(raw) && fo + num_bytes > done {
                return false;
            }
            let fe = fo + num_bytes;
            if fe <= done {
                continue;
            }
            if *fo > done
                || *disk_bytenr == 0
                || *compression != COMPRESS_NONE
                || self.is_shared(*disk_bytenr)
            {
                return false;
            }
            done = fe;
            if done >= end {
                return true;
            }
        }
        done >= end
    }

    /// Write `data` at `offset` of file `ino` into new extents: the
    /// sectors it touches leave whatever mapped them (a shared extent, a
    /// hole, a compressed extent, nothing), and the bytes of those sectors
    /// outside `data` are carried over. ENOSPC changes nothing.
    pub(crate) fn cow_write(
        &mut self,
        ino: u64,
        inode: &mut InodeItem,
        offset: u64,
        data: &[u8],
    ) -> Result<()> {
        let sector = self.vol.sectorsize as u64;
        let end = offset + data.len() as u64;
        let s = offset / sector * sector;
        let e = end.div_ceil(sector) * sector;
        let mut buf = alloc::vec![0u8; (e - s) as usize];
        let sec = sector as usize;
        if s < offset {
            self.read(ino, s, &mut buf[..sec])?;
        }
        if end < e && (e - sector > s || s == offset) {
            let at = buf.len() - sec;
            self.read(ino, e - sector, &mut buf[at..])?;
        }
        buf[(offset - s) as usize..(end - s) as usize].copy_from_slice(data);
        // The file's partial last sector, when it is all that a shared
        // extent would keep mapped after this sector, comes along: it would
        // be an extent of its own, the one too many of generic/302.
        let e = if self.shared_eof_sector_at(ino, inode, e)? {
            let at = buf.len();
            buf.resize(at + sec, 0);
            self.read(ino, e, &mut buf[at..])?;
            e + sector
        } else {
            e
        };
        if self.qgroup_would_exceed(super::rt(ino), e - s) {
            return Err(Error::QuotaExceeded);
        }
        let _ = self.ensure_data_space(e - s);
        let mut got_all: Vec<(u64, u64)> = Vec::new();
        let mut total = 0;
        while total < e - s {
            match self.alloc.alloc_data(e - s - total) {
                Ok((bytenr, got)) => {
                    let got = got.min(e - s - total);
                    got_all.push((bytenr, got));
                    total += got;
                }
                Err(err) => {
                    for (bytenr, got) in got_all {
                        self.alloc.unreserve_data(bytenr, got)?;
                    }
                    return Err(err);
                }
            }
        }
        // The data goes to the device before the file's mapping changes: a
        // write the device refuses leaves the file as it was, its old
        // (shared) extents still mapped (xfstests generic/329).
        let mut at = 0usize;
        for &(bytenr, got) in &got_all {
            if let Err(err) = self.vol.write_logical(bytenr, &buf[at..at + got as usize]) {
                for (bytenr, got) in got_all {
                    self.alloc.unreserve_data(bytenr, got)?;
                }
                return Err(err);
            }
            at += got as usize;
        }
        self.unmap_range(ino, inode, s, e)?;
        let mut pos = s;
        for (bytenr, got) in got_all {
            self.alloc
                .note_data_extent(bytenr, got, super::rt(ino), super::ob(ino), pos);
            let ext = FileExtent::encode_regular(self.vol.transid, bytenr, got, 0, got);
            {
                let mut t = self.tree();
                t.insert(
                    super::rt(ino),
                    Key::new(super::ob(ino), EXTENT_DATA_KEY, pos),
                    &ext,
                )?;
            }
            inode.nbytes += got;
            pos += got;
        }
        self.apply_pending()
    }

    /// Whether the sector at `at` is the last, partial one of file `ino`,
    /// mapped by a shared extent that maps nothing of the file past it.
    fn shared_eof_sector_at(&mut self, ino: u64, inode: &InodeItem, at: u64) -> Result<bool> {
        let sector = self.vol.sectorsize as u64;
        if inode.size.is_multiple_of(sector) || inode.size.div_ceil(sector) * sector != at + sector
        {
            return Ok(false);
        }
        // The lookup may also give the extent that ends right at `at`.
        let extents = self.extents_in_range(ino, at, at + sector)?;
        let found = extents.iter().find(|(fo, ext, _)| match ext {
            FileExtent::Regular { num_bytes, .. } => *fo <= at && at < fo + num_bytes,
            FileExtent::Inline { .. } => false,
        });
        Ok(match found {
            Some((
                fo,
                FileExtent::Regular {
                    disk_bytenr,
                    num_bytes,
                    compression,
                    ..
                },
                raw,
            )) => {
                *disk_bytenr != 0
                    && *compression == COMPRESS_NONE
                    && !prealloc::is_prealloc(raw)
                    && *fo <= at
                    && fo + num_bytes >= at + sector
                    && self.is_shared(*disk_bytenr)
            }
            _ => false,
        })
    }

    /// Where the last mapping of file `ino` (hole items included) ends.
    pub(crate) fn mapped_end(&mut self, ino: u64) -> Result<u64> {
        let last = {
            let mut t = self.tree();
            t.prev_item(
                super::rt(ino),
                Key::new(super::ob(ino), EXTENT_DATA_KEY, u64::MAX),
            )?
        };
        Ok(match last {
            Some((key, data))
                if key.objectid == super::ob(ino) && key.item_type == EXTENT_DATA_KEY =>
            {
                match FileExtent::parse(&data) {
                    Some(FileExtent::Regular { num_bytes, .. }) => {
                        key.offset.saturating_add(num_bytes)
                    }
                    Some(FileExtent::Inline { ram_bytes, .. }) => ram_bytes,
                    None => return Err(Error::Corrupt("file extent")),
                }
            }
            _ => 0,
        })
    }

    fn no_holes(&self) -> bool {
        self.vol.sb.incompat_flags() & INCOMPAT_NO_HOLES != 0
    }

    /// An explicit hole item for `[start, end)` of `ino`, on a volume that
    /// needs them.
    pub(crate) fn insert_hole(&mut self, ino: u64, start: u64, end: u64) -> Result<()> {
        if self.no_holes() || end <= start {
            return Ok(());
        }
        let hole = FileExtent::encode_regular(self.vol.transid, 0, 0, 0, end - start);
        let mut t = self.tree();
        t.insert(
            super::rt(ino),
            Key::new(super::ob(ino), EXTENT_DATA_KEY, start),
            &hole,
        )
    }

    /// The checks of Linux's `generic_remap_checks` for a clone
    /// (`dedupe: false`) or a dedupe of `len` bytes from `src_off` of a
    /// file of `src_size` bytes to `dst_off` of one of `dst_size`: the
    /// bytes to share, and the length rounded up to the sector at the end
    /// of the source when the range runs to it. `None` for nothing to do.
    #[allow(clippy::too_many_arguments)]
    fn remap_checks(
        &self,
        same: bool,
        src_off: u64,
        src_size: u64,
        dst_off: u64,
        dst_size: u64,
        len: u64,
        dedupe: bool,
    ) -> Result<Option<(u64, u64)>> {
        let bs = self.vol.sectorsize as u64;
        let mut len = len;
        if len == 0 {
            // Zero length dedupe does nothing; a clone runs to the end.
            if dedupe || src_off == src_size {
                return Ok(None);
            }
            if src_off > src_size {
                return Err(Error::Invalid);
            }
            len = src_size - src_off;
        }
        if !src_off.is_multiple_of(bs) || !dst_off.is_multiple_of(bs) {
            return Err(Error::Invalid);
        }
        if src_off.checked_add(len).is_none() || dst_off.checked_add(len).is_none() {
            return Err(Error::Invalid);
        }
        if dedupe
            && (src_off >= src_size
                || src_off + len > src_size
                || dst_off >= dst_size
                || dst_off + len > dst_size)
        {
            return Err(Error::Invalid);
        }
        if src_off >= src_size {
            return Err(Error::Invalid);
        }
        let asked = len;
        len = len.min(src_size - src_off);
        let blen = if src_off + len == src_size && (!dedupe || dst_off + len == dst_size) {
            src_size.div_ceil(bs) * bs - src_off
        } else {
            len -= len % bs;
            len
        };
        if same && dst_off + blen > src_off && dst_off < src_off + blen {
            return Err(Error::Invalid);
        }
        // A clone's request may not be cut short: the caller could not tell.
        if !dedupe && len != asked {
            return Err(Error::Invalid);
        }
        // The partial block at the source's end may only land at or past
        // the destination's end, or the bytes past that end would appear
        // inside the destination.
        if blen != len && dst_off + len < dst_size {
            return Err(Error::Invalid);
        }
        if len == 0 {
            return Ok(None);
        }
        Ok(Some((len, blen)))
    }

    /// What [`Btrfs::clone_range`] would clone of the same arguments, or
    /// its error, changing nothing: for a caller that clones a long range
    /// in pieces ([`Btrfs::clone_range`] of each, in order), letting go of
    /// the volume between them so reads go on (generic/733).
    pub fn clone_len(
        &mut self,
        src: u64,
        src_off: u64,
        dst: u64,
        dst_off: u64,
        len: u64,
    ) -> Result<u64> {
        let (si, di) = (self.read_inode(src)?, self.read_inode(dst)?);
        regular(&si)?;
        regular(&di)?;
        Ok(self
            .remap_checks(src == dst, src_off, si.size, dst_off, di.size, len, false)?
            .map_or(0, |(len, _)| len))
    }

    /// `FICLONE`/`FICLONERANGE`: make `[dst_off, dst_off + len)` of file
    /// `dst` share the extents of `[src_off, src_off + len)` of `src`
    /// (`len` 0: to the end of `src`). Offsets are sector aligned, and so is
    /// `len` unless the range runs to the end of `src`. Returns the bytes
    /// cloned.
    pub fn clone_range(
        &mut self,
        src: u64,
        src_off: u64,
        dst: u64,
        dst_off: u64,
        len: u64,
    ) -> Result<u64> {
        self.remap(src, src_off, dst, dst_off, len, false)
    }

    /// `FIDEDUPERANGE` for one destination: if `[src_off, src_off + len)`
    /// of `src` and `[dst_off, dst_off + len)` of `dst` hold the same
    /// bytes, `dst` shares the extents of `src` there. `len` is cut to
    /// whole sectors (unless both ranges run to their file's end). Returns
    /// the bytes deduplicated (all of `len` when it runs to the source's
    /// end), `None` if they differ.
    pub fn dedupe_range(
        &mut self,
        src: u64,
        src_off: u64,
        dst: u64,
        dst_off: u64,
        len: u64,
    ) -> Result<Option<u64>> {
        let (si, di) = (self.read_inode(src)?, self.read_inode(dst)?);
        regular(&si)?;
        regular(&di)?;
        // A range that runs to the source's end is answered whole, though
        // its partial last block is only shared when the destination's
        // range also ends at its end (generic/517: "deduped 131172/131172"
        // into the middle of a file).
        let to_eof = len != 0 && src_off.checked_add(len) == Some(si.size);
        let Some((n, _)) =
            self.remap_checks(src == dst, src_off, si.size, dst_off, di.size, len, true)?
        else {
            return Ok(Some(if to_eof { len } else { 0 }));
        };
        const CHUNK: u64 = 1 << 20;
        let mut a = alloc::vec![0u8; CHUNK.min(n) as usize];
        let mut b = a.clone();
        let mut done = 0;
        while done < n {
            let take = CHUNK.min(n - done) as usize;
            self.read(src, src_off + done, &mut a[..take])?;
            self.read(dst, dst_off + done, &mut b[..take])?;
            if a[..take] != b[..take] {
                return Ok(None);
            }
            done += take as u64;
        }
        let done = self.remap(src, src_off, dst, dst_off, n, true)?;
        Ok(Some(if to_eof { len } else { done }))
    }

    fn remap(
        &mut self,
        src: u64,
        src_off: u64,
        dst: u64,
        dst_off: u64,
        len: u64,
        dedupe: bool,
    ) -> Result<u64> {
        self.prepare_mutation()?;
        let mut si = self.read_inode(src)?;
        let mut di = self.read_inode(dst)?;
        regular(&si)?;
        regular(&di)?;
        let Some((len, blen)) =
            self.remap_checks(src == dst, src_off, si.size, dst_off, di.size, len, dedupe)?
        else {
            return Ok(0);
        };
        // Both files' extents are shared from now on: neither may keep
        // checksums the other lacks (Linux refuses mixing the two).
        if si.flags & INODE_NODATASUM == 0 {
            self.set_nodatasum(src, &mut si)?;
            self.write_inode(src, &si)?;
        }
        if src != dst && di.flags & INODE_NODATASUM == 0 {
            self.set_nodatasum(dst, &mut di)?;
        }
        // One written with checksums (it compresses) keeps them: an empty
        // destination takes them too, as a file made on a `compress` mount
        // has them from the start on Linux; any other is `EINVAL`, as there
        // (btrfs/109).
        if src != dst && (si.flags ^ di.flags) & INODE_NODATASUM != 0 {
            if si.flags & INODE_NODATASUM == 0 && di.nbytes == 0 {
                di.flags &= !(INODE_NODATASUM | crate::structs::INODE_NODATACOW);
                self.write_inode(dst, &di)?;
            } else {
                return Err(Error::Invalid);
            }
        }
        if src == dst {
            di = si.clone();
        }
        // A destination still inline gets regular extents first: an inline
        // extent must be its file's only one.
        if dst_off > 0 {
            if let Some((0, FileExtent::Inline { .. }, _)) =
                self.extents_in_range(dst, 0, 1)?.first()
            {
                // One with checksums gets them on its new extent too
                // (btrfs/149: "some csum missing" otherwise).
                let done = if di.flags & INODE_NODATASUM == 0 && self.writes_csummed(dst, &di)? {
                    let mut head =
                        alloc::vec![0u8; di.size.min(self.vol.sectorsize as u64) as usize];
                    self.read(dst, 0, &mut head)?;
                    self.csummed_write(dst, &mut di, 0, &head)?
                } else {
                    false
                };
                if !done {
                    let size = di.size;
                    self.ensure_coverage(dst, &mut di, size, 0, 0)?;
                }
                self.write_inode(dst, &di)?;
            }
        }
        // A destination grown by the clone: the gap before it is a hole.
        if dst_off > di.size {
            let sector = self.vol.sectorsize as u64;
            let from = di.size.div_ceil(sector) * sector;
            self.unmap_range(dst, &mut di, from, dst_off)?;
            self.insert_hole(dst, from, dst_off)?;
        }
        let src_ext = self.extents_in_range(src, src_off, src_off + blen)?;
        self.unmap_range(dst, &mut di, dst_off, dst_off + blen)?;
        let generation = self.vol.transid;
        let mut copies: Vec<(u64, Vec<u8>)> = Vec::new();
        let mut cursor = dst_off;
        for (n, (fo, ext, raw)) in src_ext.into_iter().enumerate() {
            let stop = if n % 32 == 31 && self.interrupted() {
                Some(Error::Interrupted)
            } else if n > 0 && !self.room_for_step()? {
                // Linux clones extent by extent and answers ENOSPC with
                // what it cloned so far: the same, never half an extent.
                Some(Error::NoSpace)
            } else {
                None
            };
            if let Some(err) = stop {
                // What was cloned stays; the rest of the range is a hole.
                self.insert_hole(dst, cursor, dst_off + blen)?;
                di.size = di.size.max(cursor.min(dst_off + len));
                let now = self.now();
                di.mtime = now;
                di.ctime = now;
                self.write_inode(dst, &di)?;
                self.commit(false)?;
                return Err(err);
            }
            match ext {
                FileExtent::Inline { ram_bytes, .. } => {
                    // At most a sector, at offset 0: copied, not shared.
                    let n = ram_bytes.min(len) as usize;
                    let mut bytes = alloc::vec![0u8; n];
                    self.read(src, 0, &mut bytes)?;
                    copies.push((dst_off, bytes));
                }
                FileExtent::Regular {
                    disk_bytenr,
                    disk_num_bytes,
                    offset: eo,
                    num_bytes,
                    ..
                } => {
                    let lo = fo.max(src_off);
                    let hi = (fo + num_bytes).min(src_off + blen);
                    if lo >= hi {
                        continue;
                    }
                    let at = dst_off + (lo - src_off);
                    self.insert_hole(dst, cursor, at)?;
                    cursor = at + (hi - lo);
                    if disk_bytenr == 0 {
                        self.insert_hole(dst, at, cursor)?;
                        continue;
                    }
                    let new_eo = eo + (lo - fo);
                    let d = remapped(&raw, generation, new_eo, hi - lo);
                    {
                        let mut t = self.tree();
                        t.insert(
                            super::rt(dst),
                            Key::new(super::ob(dst), EXTENT_DATA_KEY, at),
                            &d,
                        )?;
                    }
                    di.nbytes += hi - lo;
                    self.add_data_ref(disk_bytenr, disk_num_bytes, dst, at.wrapping_sub(new_eo))?;
                }
            }
        }
        if copies.is_empty() {
            self.insert_hole(dst, cursor, dst_off + blen)?;
        }
        if dst_off + len > di.size {
            di.size = dst_off + len;
        }
        if !dedupe {
            let now = self.now();
            di.mtime = now;
            di.ctime = now;
        }
        self.write_inode(dst, &di)?;
        for (at, bytes) in copies {
            self.write(dst, at, &bytes)?;
        }
        self.commit(false)?;
        Ok(len)
    }
}

/// A regular file for a clone or dedupe (`IsDir`, else `Invalid`).
fn regular(inode: &InodeItem) -> Result<()> {
    match inode.kind() {
        FileKind::Regular => Ok(()),
        FileKind::Dir => Err(Error::IsDir),
        _ => Err(Error::Invalid),
    }
}
