//! Reads through `&self`, so that several can run at once.
//!
//! Everything else in [`CowFs`] takes `&mut self`: lookups fill the node
//! cache, a subvolume switch swaps roots, a bad block read from one copy is
//! rewritten from another. The calls here touch none of that. They read the
//! node cache as it stands, keep the nodes they fetch in a side cache of
//! their own (`Store::get_shared`), and leave everything that would write or
//! needs state they cannot reach to the exclusive path by answering
//! `Ok(None)`:
//!
//! - an inode of a subvolume whose root is not at hand;
//! - compressed extents (they decompress into the one-entry `zcache`);
//! - encrypted files whose keys are not derived yet;
//! - a block that fails its checksum (the exclusive read repairs it from
//!   another copy, or reports it);
//! - names in an encrypted directory (they need its keys, which the
//!   exclusive path derives);
//! - the parent of a subvolume's root (found through the root tree's
//!   backrefs, which load subvolumes).
//!
//! The caller holds the filesystem shared (a read lock), so nothing changes
//! underneath; an `Ok(None)` means "ask again holding it exclusively", and
//! gives the same answer the exclusive call would have.

use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use super::{check_name, stat_of, CowFs, Ext, BS, WRITE_CHUNK};
use crate::btree::{Key, Root};
use crate::cowfmt::*;
use crate::crc::crc32c;
use crate::crypt::FileKeys;
use crate::format::FileKind;
use crate::fs::{DirEntry, InodeStat};
use crate::{Error, Result};

impl CowFs {
    /// The tree root of subvolume `sv`, if this side of the lock has it.
    fn root_shared(&self, sv: u64) -> Option<(&Root, &RootItem)> {
        if sv == self.subvol {
            Some((&self.fs_root, &self.fs_item))
        } else {
            self.subvols.get(&sv).map(|(r, i)| (r, i))
        }
    }

    fn inode_shared(&self, sv: u64, root: &Root, item: &RootItem, ino: u64) -> Result<InodeItem> {
        if ino < FIRST_INO || ino >= item.next_ino {
            return Err(Error::NotFound);
        }
        let kept = self.inodes.get(sv, ino);
        if let (Some(i), false) = (&kept, cfg!(debug_assertions)) {
            return Ok(i.clone());
        }
        let i = self
            .st
            .get_shared_with(root, &Key::new(ino, INODE_ITEM, 0), InodeItem::decode)?
            .ok_or(Error::NotFound)?;
        assert!(kept.is_none_or(|k| k == i), "inode {ino} kept stale");
        self.inodes.keep(sv, ino, &i);
        Ok(i)
    }

    /// [`stat`](Self::stat) through `&self`; `None` when the inode's
    /// subvolume is not loaded.
    pub fn stat_shared(&self, h: u64) -> Result<Option<InodeStat>> {
        let (sv, ino) = split(h);
        let Some((root, item)) = self.root_shared(sv) else {
            return Ok(None);
        };
        let i = self.inode_shared(sv, root, item, ino)?;
        let mut s = stat_of(ino, &i);
        s.ino = h;
        Ok(Some(s))
    }

    /// [`get_flags`](Self::get_flags) through `&self`; `None` when the
    /// inode's subvolume is not loaded.
    pub fn get_flags_shared(&self, h: u64) -> Result<Option<u32>> {
        let (sv, ino) = split(h);
        let Some((root, item)) = self.root_shared(sv) else {
            return Ok(None);
        };
        let i = self.inode_shared(sv, root, item, ino)?;
        Ok(Some(i.flags as u32 & (FL_SETTABLE | FL_ENCRYPT)))
    }

    /// [`get_xattr`](Self::get_xattr) through `&self`: `Some(None)` when
    /// the file has no attribute `name`, `None` when the inode's subvolume
    /// is not loaded.
    pub fn get_xattr_shared(&self, h: u64, name: &str) -> Result<Option<Option<Vec<u8>>>> {
        let n = Self::check_xattr_name(name)?;
        let (sv, ino) = split(h);
        let Some((root, item)) = self.root_shared(sv) else {
            return Ok(None);
        };
        self.inode_shared(sv, root, item, ino)?;
        let key = Key::new(ino, XATTR_ITEM, name_hash(n));
        let bare = self.inodes.is_bare(sv, ino);
        if bare && !cfg!(debug_assertions) {
            return Ok(Some(None));
        }
        let Some(list) = self.st.get_shared_with(root, &key, decode_xattrs)? else {
            let (lo, hi) = (
                Key::new(ino, XATTR_ITEM, 0),
                Key::new(ino, XATTR_ITEM, u64::MAX),
            );
            if !bare && self.st.range_shared(root, &lo, &hi, 1)?.is_empty() {
                self.inodes.keep_bare(sv, ino);
            }
            return Ok(Some(None));
        };
        assert!(!bare, "inode {ino} has an attribute after all");
        Ok(Some(list.into_iter().find(|(k, _)| k == n).map(|(_, v)| v)))
    }

    /// [`atomic_write_supported`](Self::atomic_write_supported) through
    /// `&self`; `None` when the inode's subvolume is not loaded.
    pub fn atomic_write_supported_shared(&self, h: u64) -> Result<Option<bool>> {
        let (sv, ino) = split(h);
        let Some((root, item)) = self.root_shared(sv) else {
            return Ok(None);
        };
        let i = self.inode_shared(sv, root, item, ino)?;
        Ok(Some(
            i.kind() == FileKind::Regular && i.flags & FL_NOCOW as u64 == 0,
        ))
    }

    /// Move the nodes the shared calls read into the node cache, which they
    /// read without a lock (see `Store::adopt_shared`).
    pub fn adopt_shared(&mut self) {
        self.st.adopt_shared();
    }

    /// The size of regular file `h` if a write of `len` bytes at `offset`
    /// would pass every check [`write`](Self::write) makes before it
    /// changes anything; `None` when it might not (a file that is not
    /// regular, immutable or append-only, a read-only mount or subvolume,
    /// an end past the largest file, a subvolume not loaded, quotas on). For a
    /// caller that keeps the bytes and writes them later: the write is
    /// then refused or done the way the exclusive call would, and `None`
    /// sends it there now. Space is the caller's to keep in reserve.
    pub fn write_check_shared(&self, h: u64, offset: u64, len: u64) -> Result<Option<u64>> {
        let (sv, ino) = split(h);
        // A quota is charged at the write: a write kept for later could not
        // be refused there.
        if self.read_only || self.quota_on() {
            return Ok(None);
        }
        let Some((root, item)) = self.root_shared(sv) else {
            return Ok(None);
        };
        if item.flags & ROOT_FLAG_RDONLY != 0 || crate::file_end(offset, len).is_err() {
            return Ok(None);
        }
        let i = self.inode_shared(sv, root, item, ino)?;
        if i.kind() != FileKind::Regular || super::frozen(&i) {
            return Ok(None);
        }
        // The rest of what `write` refuses before it changes anything: a
        // write kept for later must not be found wrong only at the flush,
        // where its error has no caller to go to and the bytes are lost.
        // An encrypted file whose keys are not at hand (`NoKey`, or keys
        // the exclusive path derives first), a metadata reserve down to
        // the commit's half (`NoSpace` from `growable`), and a mount that
        // aborted its transaction (`Io`).
        if self.aborted
            || !self.sp.meta_headroom_now()
            || (i.flags & FL_ENCRYPT as u64 != 0 && !self.keyring.files.contains_key(&(sv, ino)))
        {
            return Ok(None);
        }
        Ok(Some(i.size))
    }

    /// Bytes file data may take now, the metadata reserve left out: what a
    /// caller keeping writes for later (see
    /// [`write_check_shared`](Self::write_check_shared)) keeps them under.
    pub fn data_room_bytes(&self) -> u64 {
        self.sp.data_room() * BS
    }

    /// Whether names in directory `d` are stored encrypted, which only
    /// the exclusive path can read or find.
    fn names_encrypted(&self, d: &InodeItem) -> bool {
        self.sb.features & FEAT_ENCRYPT != 0 && d.flags & FL_ENCRYPT as u64 != 0
    }

    /// [`lookup`](Self::lookup) through `&self`; `None` when the
    /// directory's subvolume is not loaded or its names are encrypted.
    pub fn lookup_shared(&self, h: u64, name: &[u8]) -> Result<Option<u64>> {
        let (sv, dir) = split(h);
        let Some((root, item)) = self.root_shared(sv) else {
            return Ok(None);
        };
        // In the order `lookup_l` finds things wrong: with encryption on,
        // the name is checked (as `disk_name` does) before the directory.
        if self.sb.features & FEAT_ENCRYPT != 0 {
            if check_name(name).is_err() {
                return Err(Error::NotFound);
            }
            if self.names_encrypted(&self.inode_shared(sv, root, item, dir)?) {
                return Ok(None);
            }
        }
        let d = self.inode_shared(sv, root, item, dir)?;
        if d.kind() != FileKind::Dir {
            return Err(Error::NotDir);
        }
        let key = Key::new(dir, DIR_ITEM, name_hash(name));
        let found = self
            .st
            .get_shared_with(root, &key, |d| find_dir_item(d, name))?
            .flatten();
        let (ino, ..) = found.ok_or(Error::NotFound)?;
        Ok(Some(out_of(sv, ino)))
    }

    /// [`readdir`](Self::readdir) through `&self`; `None` as for
    /// [`lookup_shared`](Self::lookup_shared).
    pub fn readdir_shared(&self, h: u64) -> Result<Option<Vec<DirEntry>>> {
        let (sv, dir) = split(h);
        let Some((root, item)) = self.root_shared(sv) else {
            return Ok(None);
        };
        let d = self.inode_shared(sv, root, item, dir)?;
        if d.kind() != FileKind::Dir {
            return Err(Error::NotDir);
        }
        if self.names_encrypted(&d) {
            return Ok(None);
        }
        let (lo, hi) = (
            Key::new(dir, DIR_INDEX, 0),
            Key::new(dir, DIR_INDEX, u64::MAX),
        );
        let items = self.st.range_shared(root, &lo, &hi, usize::MAX)?;
        let mut out = Vec::with_capacity(items.len());
        for (_, d) in items {
            let e = decode_pair(&d)?;
            // As `readdir_l`: what is no path component is left out.
            if !crate::format::is_component_name(&e.name) {
                warn!(
                    "eclipsefs: dir {}: an entry name that is no path component is left out: {:x?}",
                    dir, e.name
                );
                continue;
            }
            out.push(DirEntry::new(out_of(sv, e.ino), e.name, e.kind));
        }
        Ok(Some(out))
    }

    /// [`parent`](Self::parent) through `&self`; `None` for a subvolume's
    /// root (see the module documentation) or a subvolume not loaded.
    pub fn parent_shared(&self, h: u64) -> Result<Option<u64>> {
        let (sv, ino) = split(h);
        if ino == FIRST_INO {
            return Ok(None);
        }
        let Some((root, item)) = self.root_shared(sv) else {
            return Ok(None);
        };
        if ino == item.root_dir {
            return Ok(Some(h));
        }
        match self.inode_shared(sv, root, item, ino)?.parent {
            0 => Err(Error::NotFound),
            p => Ok(Some(out_of(sv, p))),
        }
    }

    /// [`read`](Self::read) through `&self`; `None` when this read needs
    /// the exclusive path (see the module documentation).
    pub fn read_shared(&self, h: u64, offset: u64, buf: &mut [u8]) -> Result<Option<usize>> {
        let (sv, ino) = split(h);
        let Some((root, item)) = self.root_shared(sv) else {
            return Ok(None);
        };
        let i = self.inode_shared(sv, root, item, ino)?;
        if i.kind() == FileKind::Dir {
            return Err(Error::IsDir);
        }
        if offset >= i.size || buf.is_empty() {
            return Ok(Some(0));
        }
        let keys = if i.flags & FL_ENCRYPT as u64 != 0 {
            match self.keyring.files.get(&(sv, ino)) {
                Some((k, _)) => Some(k.clone()),
                None => return Ok(None),
            }
        } else {
            None
        };
        let n = (buf.len() as u64).min(i.size - offset) as usize;
        let buf = &mut buf[..n];
        if i.size <= INLINE_MAX as u64 {
            if let Some(d) = self.st.get_shared(root, &Self::ext_key(ino, 0))? {
                if let FileExtent::Inline(v) = FileExtent::decode(&d)? {
                    // As in `read_inode_data`: past the inline bytes is a
                    // hole, whatever the inode's size says.
                    let tail = v.get(offset as usize..).unwrap_or(&[]);
                    let avail = tail.len().min(n);
                    buf[..avail].copy_from_slice(&tail[..avail]);
                    buf[avail..].fill(0);
                    return Ok(Some(n));
                }
            }
        }
        let sums = i.flags & FL_NOCOW as u64 == 0;
        let done = self.read_blocks_shared(root, ino, sums, keys, offset, buf)?;
        Ok(done.then_some(n))
    }

    /// The extents of `ino` overlapping file blocks `from..to`, at most
    /// `limit` past the first (see `extents_upto`); `None` if one is
    /// compressed.
    fn extents_shared(
        &self,
        root: &Root,
        ino: u64,
        from: u64,
        to: u64,
        limit: usize,
    ) -> Result<Option<Vec<Ext>>> {
        let mut out = Vec::new();
        let mut packed = false;
        let hi = Key::new(ino, EXTENT_DATA, to * BS - 1);
        let at = Self::ext_key(ino, from);
        self.st.around_shared(root, &at, &hi, limit, |k, d| {
            // What comes before may be anything else.
            if packed || k.objectid != ino || k.ty != EXTENT_DATA {
                return Ok(());
            }
            let (disk, blocks, prealloc) = match FileExtent::decode(d)? {
                FileExtent::Reg { disk, blocks } => (disk, blocks, false),
                FileExtent::Prealloc { disk, blocks } => (disk, blocks, true),
                FileExtent::Comp(_) => {
                    packed = true;
                    return Ok(());
                }
                FileExtent::Inline(_) => return Ok(()),
            };
            if k.offset % BS != 0 {
                return Err(Error::Corrupt("unaligned file extent"));
            }
            // As `extents_upto`.
            if disk
                .checked_add(blocks)
                .is_none_or(|end| end > self.sp.alloc.end())
            {
                return Err(Error::Corrupt("file extent past the end"));
            }
            let e = Ext {
                lblk: k.offset / BS,
                pblk: disk,
                blocks,
                prealloc,
                z: None,
            };
            if e.lblk + e.blocks > from && e.lblk < to {
                out.push(e);
            }
            Ok(())
        })?;
        Ok((!packed).then_some(out))
    }

    /// `read_blocks_with` through `&self`, a batch of extents at a time;
    /// `false` when the exclusive path has to do it.
    fn read_blocks_shared(
        &self,
        root: &Root,
        ino: u64,
        sums: bool,
        keys: Option<Arc<FileKeys>>,
        off: u64,
        buf: &mut [u8],
    ) -> Result<bool> {
        let end = off + buf.len() as u64;
        let last = end.div_ceil(BS);
        let mut zeroed_to = off;
        let mut cur = off / BS;
        while cur < last {
            let Some(batch) = self.extents_shared(root, ino, cur, last, super::EXTENT_BATCH)?
            else {
                return Ok(false);
            };
            let Some(tail) = batch.last() else {
                break;
            };
            cur = tail.lblk + tail.blocks;
            for e in batch {
                if e.prealloc {
                    continue;
                }
                let s = (e.lblk * BS).max(off);
                let t = ((e.lblk + e.blocks) * BS).min(end);
                // Extents in the batch overlap the blocks of `off..end`.
                debug_assert!(s < t);
                if s > zeroed_to {
                    buf[(zeroed_to - off) as usize..(s - off) as usize].fill(0);
                }
                zeroed_to = zeroed_to.max(t);
                let mut pos = s;
                while pos < t {
                    let b0 = pos / BS;
                    let b1 = t.div_ceil(BS).min(b0 + WRITE_CHUNK);
                    let upto = (b1 * BS).min(t);
                    let p0 = e.pblk + (b0 - e.lblk);
                    let dst = &mut buf[(pos - off) as usize..(upto - off) as usize];
                    if pos.is_multiple_of(BS) && upto.is_multiple_of(BS) {
                        if !self.read_data_shared(p0, dst, sums)? {
                            return Ok(false);
                        }
                        if let Some(k) = &keys {
                            k.decrypt_blocks(b0, dst, BS as usize);
                        }
                    } else {
                        let mut tmp = vec![0u8; ((b1 - b0) * BS) as usize];
                        if !self.read_data_shared(p0, &mut tmp, sums)? {
                            return Ok(false);
                        }
                        if let Some(k) = &keys {
                            k.decrypt_blocks(b0, &mut tmp, BS as usize);
                        }
                        let o = (pos - b0 * BS) as usize;
                        let len = dst.len();
                        dst.copy_from_slice(&tmp[o..o + len]);
                    }
                    pos = upto;
                }
            }
        }
        if zeroed_to < end {
            buf[(zeroed_to - off) as usize..].fill(0);
        }
        Ok(true)
    }

    /// Disk blocks from `pblk` on into `buf`, checked if `sums`; `false`
    /// if a block fails (the exclusive read repairs or reports it).
    fn read_data_shared(&self, pblk: u64, buf: &mut [u8], sums: bool) -> Result<bool> {
        if !sums {
            self.raw.read_at(pblk * BS, buf)?;
            return Ok(true);
        }
        // Blocks the device kept in memory since they were last checked are
        // not checked again: on a warm read that was most of its time.
        if self.raw.read_verified(pblk * BS, buf)? {
            return Ok(true);
        }
        let want = self.csums_shared(pblk, buf.len() as u64 / BS)?;
        let ok = want
            .into_iter()
            .zip(buf.chunks(BS as usize))
            .all(|(c, b)| c == Some(crc32c(b)));
        if ok {
            self.raw.mark_verified(pblk * BS, buf);
        }
        Ok(ok)
    }

    /// `csums` through `&self`.
    fn csums_shared(&self, start: u64, n: u64) -> Result<Vec<Option<u32>>> {
        let mut out = vec![None; n as usize];
        let mut bucket = start / CSUM_BUCKET * CSUM_BUCKET;
        while bucket < start + n {
            if let Some(d) = self
                .st
                .get_shared(&self.csum_root, &Key::new(bucket, CSUM_ITEM, 0))?
            {
                let from = start.max(bucket);
                let to = (start + n).min(bucket + CSUM_BUCKET);
                for b in from..to {
                    out[(b - start) as usize] = CsumBucket::lookup(&d, (b - bucket) as usize)?;
                }
            }
            bucket += CSUM_BUCKET;
        }
        for (s, l) in self.sp.csums_freed.within(start, start + n) {
            for b in s..s + l {
                out[(b - start) as usize] = None;
            }
        }
        for (&b, &c) in self.sp.csums.range(start..start + n) {
            out[(b - start) as usize] = c;
        }
        Ok(out)
    }
}

/// The handle of entry target or local inode `ino` of subvolume `sv`, as
/// `CowFs::out` gives it with `sv` entered.
fn out_of(sv: u64, ino: u64) -> u64 {
    if is_link(ino) {
        ino
    } else {
        handle(sv, ino)
    }
}
