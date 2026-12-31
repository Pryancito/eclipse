//! Directories: blocks of entries, each with a checksum at its end
//! (`metadata_csum`). An indexed directory (`dir_index`, see `htree`) is
//! also a linear one, its index blocks entries that take a whole block
//! and name nothing: it is read as such. Names are added to it through
//! its index; one this code cannot keep (folded names, an unknown hash) is
//! made a plain linear one before it is first changed, which Linux reads
//! as well.

use alloc::vec::Vec;

use crate::crc::crc32c;
use crate::extent::Mapping;
use crate::fs::Ext4;
use crate::layout::*;
use crate::{le, Error, Result};

pub(crate) const NAME_MAX: usize = 255;
pub(crate) const TAIL: usize = 12;
const TAIL_FT: u8 = 0xDE;
/// From how many blocks a directory's names are kept in memory.
const INDEX_FROM: u64 = 4;

/// An entry found: where it is.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Found {
    pub ino: u32,
    #[allow(dead_code)]
    pub ftype: u8,
    pub lblk: u64,
    pub off: usize,
}

pub(crate) fn rec_len_from_disk(v: u16, bs: usize) -> usize {
    let v = v as usize;
    if bs >= 65536 && (v == 65535 || v == 0) {
        return 1 << 16;
    }
    (v & 65532) | ((v & 3) << 16)
}

pub(crate) fn rec_len_to_disk(len: usize, bs: usize) -> u16 {
    if bs >= 65536 && len == 65536 {
        return 65535;
    }
    ((len & 65532) | ((len >> 16) & 3)) as u16
}

pub(crate) fn entry_len(name_len: usize) -> usize {
    (8 + name_len + 3) & !3
}

/// One entry of a block, as read.
pub(crate) struct Raw {
    pub off: usize,
    pub ino: u32,
    pub rec: usize,
    pub name_len: usize,
    pub ftype: u8,
}

impl Ext4 {
    /// Where the entries of a directory block end: before the checksum
    /// tail when the volume keeps checksums.
    fn dir_area(&self, blk: &[u8]) -> usize {
        let bs = self.bs;
        if self.csum
            && le::u32(blk, bs - TAIL) == 0
            && le::u16(blk, bs - TAIL + 4) == TAIL as u16
            && blk[bs - TAIL + 7] == TAIL_FT
        {
            bs - TAIL
        } else if self.csum {
            // A block without its tail yet (being made): what it will
            // have.
            bs - TAIL
        } else {
            bs
        }
    }

    pub(crate) fn parse_block(&self, blk: &[u8]) -> Result<Vec<Raw>> {
        let end = self.dir_area(blk);
        let mut out = Vec::new();
        let mut off = 0;
        while off < end {
            if off + 8 > end {
                return Err(Error::Corrupt("directory entry"));
            }
            let ino = le::u32(blk, off);
            let rec = rec_len_from_disk(le::u16(blk, off + 4), self.bs);
            let name_len = blk[off + 6] as usize;
            if rec < 8
                || !rec.is_multiple_of(4)
                || off + rec > self.bs
                || (ino != 0 && 8 + name_len > rec)
            {
                return Err(Error::Corrupt("directory entry"));
            }
            out.push(Raw {
                off,
                ino,
                rec,
                name_len,
                ftype: blk[off + 7],
            });
            off += rec;
        }
        Ok(out)
    }

    /// The physical block of directory `dir`'s block `lblk`.
    pub(crate) fn dir_pblk(&mut self, dir: u32, lblk: u64) -> Result<u64> {
        match self.map(dir)?.lookup(lblk) {
            Mapping::Mapped { pblk, .. } => Ok(pblk),
            Mapping::Hole { .. } => Err(Error::Corrupt("hole in a directory")),
        }
    }

    pub(crate) fn dir_nblocks(&mut self, dir: u32) -> Result<u64> {
        let size = crate::ops::inode_size(&self.node(dir)?.raw);
        Ok(size / self.bs as u64)
    }

    /// Every entry of `dir`, `.` and `..` too: name, inode, type.
    pub(crate) fn dir_list(&mut self, dir: u32) -> Result<Vec<(Vec<u8>, u32, u8)>> {
        let n = self.dir_nblocks(dir)?;
        let mut out = Vec::new();
        for lblk in 0..n {
            let p = self.dir_pblk(dir, lblk)?;
            let blk = self.block(p)?.to_vec();
            for r in self.parse_block(&blk)? {
                if r.ino != 0 {
                    out.push((
                        blk[r.off + 8..r.off + 8 + r.name_len].to_vec(),
                        r.ino,
                        r.ftype,
                    ));
                }
            }
        }
        Ok(out)
    }

    pub(crate) fn dir_find(&mut self, dir: u32, name: &[u8]) -> Result<Option<Found>> {
        let n = self.dir_nblocks(dir)?;
        if n >= INDEX_FROM {
            return self.dir_find_indexed(dir, name, n);
        }
        for lblk in 0..n {
            let p = self.dir_pblk(dir, lblk)?;
            let blk = self.block(p)?;
            // A quick look for the name before the entries are parsed.
            if !name.is_empty() && memfind(blk, name).is_none() {
                continue;
            }
            let blk = blk.to_vec();
            for r in self.parse_block(&blk)? {
                if r.ino != 0
                    && r.name_len == name.len()
                    && &blk[r.off + 8..r.off + 8 + r.name_len] == name
                {
                    return Ok(Some(Found {
                        ino: r.ino,
                        ftype: r.ftype,
                        lblk,
                        off: r.off,
                    }));
                }
            }
        }
        Ok(None)
    }

    /// `dir_find` in a directory of `n` blocks, through the names kept in
    /// memory (built on the first look): a linear directory of thousands
    /// of names otherwise costs a read of every block per lookup.
    fn dir_find_indexed(&mut self, dir: u32, name: &[u8], n: u64) -> Result<Option<Found>> {
        if self.node(dir)?.names.is_none() {
            let mut names = alloc::collections::BTreeMap::new();
            for lblk in 0..n {
                let p = self.dir_pblk(dir, lblk)?;
                let blk = self.block(p)?.to_vec();
                for r in self.parse_block(&blk)? {
                    if r.ino != 0 {
                        names.insert(
                            blk[r.off + 8..r.off + 8 + r.name_len].to_vec(),
                            (lblk, r.off as u32),
                        );
                    }
                }
            }
            self.node(dir)?.names = Some(names);
        }
        let Some(&(lblk, off)) = self.node(dir)?.names.as_ref().and_then(|m| m.get(name)) else {
            return Ok(None);
        };
        let off = off as usize;
        let p = self.dir_pblk(dir, lblk)?;
        let blk = self.block(p)?;
        let ino = le::u32(blk, off);
        if ino == 0
            || blk[off + 6] as usize != name.len()
            || off + 8 + name.len() > blk.len()
            || &blk[off + 8..off + 8 + name.len()] != name
        {
            return Err(Error::Corrupt("directory name index"));
        }
        Ok(Some(Found {
            ino,
            ftype: blk[off + 7],
            lblk,
            off,
        }))
    }

    /// Keep the in-memory names of `dir`, if it has them, in step.
    pub(crate) fn note_name(
        &mut self,
        dir: u32,
        name: &[u8],
        at: Option<(u64, usize)>,
    ) -> Result<()> {
        if let Some(m) = self.node(dir)?.names.as_mut() {
            match at {
                Some((lblk, off)) => {
                    m.insert(name.to_vec(), (lblk, off as u32));
                }
                None => {
                    m.remove(name);
                }
            }
        }
        Ok(())
    }

    pub(crate) fn dir_is_empty(&mut self, dir: u32) -> Result<bool> {
        for (name, _, _) in self.dir_list(dir)? {
            if name != b"." && name != b".." {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The checksum tail of a directory block, made anew.
    pub(crate) fn seal_dir_block(&mut self, dir: u32, pblk: u64) -> Result<()> {
        if !self.csum {
            return Ok(());
        }
        if le::u32(&self.node(dir)?.raw, I_FLAGS) & FL_INDEX != 0 {
            let bs = self.bs;
            let blk = self.block(pblk)?;
            if let Some(at) = crate::htree::pairs_at(blk, bs) {
                return self.dx_seal(dir, pblk, at);
            }
        }
        let gen = le::u32(&self.node(dir)?.raw, I_GENERATION);
        let seed = self.inode_csum_seed(dir, gen);
        let bs = self.bs;
        let blk = self.block_mut(pblk)?;
        let t = bs - TAIL;
        le::put32(blk, t, 0);
        le::put16(blk, t + 4, TAIL as u16);
        blk[t + 6] = 0;
        blk[t + 7] = TAIL_FT;
        let c = crc32c(seed, &blk[..t]);
        le::put32(blk, t + 8, c);
        Ok(())
    }

    /// A directory Linux indexed, made linear: its index blocks emptied,
    /// the flag off.
    pub(crate) fn dir_unindex(&mut self, dir: u32) -> Result<()> {
        let flags = le::u32(&self.node(dir)?.raw, I_FLAGS);
        if flags & FL_INDEX == 0 {
            return Ok(());
        }
        let bs = self.bs;
        let area = if self.csum { bs - TAIL } else { bs };
        let root_p = self.dir_pblk(dir, 0)?;
        let root = self.block(root_p)?.to_vec();
        let levels = root[0x1E] as usize;
        let mut index_blocks = Vec::new();
        let mut frontier: Vec<(Vec<u8>, usize)> = alloc::vec![(root.clone(), 0x20)];
        for _ in 0..levels {
            let mut next = Vec::new();
            for (b, at) in frontier {
                let count = le::u16(&b, at + 2) as usize;
                for k in 0..count {
                    let blk = le::u32(&b, at + 4 + k * 8) as u64;
                    index_blocks.push(blk);
                    let p = self.dir_pblk(dir, blk)?;
                    next.push((self.block(p)?.to_vec(), 8));
                }
            }
            frontier = next;
        }
        // The root keeps `.` and `..`, which takes the rest.
        {
            let dot_rec = rec_len_from_disk(le::u16(&root, 4), bs);
            let blk = self.block_mut(root_p)?;
            for b in &mut blk[dot_rec + 12..] {
                *b = 0;
            }
            le::put16(blk, dot_rec + 4, rec_len_to_disk(area - dot_rec, bs));
        }
        self.seal_dir_block(dir, root_p)?;
        for lblk in index_blocks {
            let p = self.dir_pblk(dir, lblk)?;
            let blk = self.block_mut(p)?;
            blk.fill(0);
            le::put16(blk, 4, rec_len_to_disk(area, bs));
            self.seal_dir_block(dir, p)?;
        }
        let n = self.node(dir)?;
        le::put32(&mut n.raw, I_FLAGS, flags & !FL_INDEX);
        n.dirty = true;
        n.names = None;
        Ok(())
    }

    /// Put `name` into block `lblk` (at `p`) of `dir` if it has room.
    pub(crate) fn block_insert(
        &mut self,
        dir: u32,
        lblk: u64,
        p: u64,
        name: &[u8],
        ino: u32,
        ftype: u8,
    ) -> Result<bool> {
        let need = entry_len(name.len());
        let bs = self.bs;
        let blk = self.block(p)?.to_vec();
        for r in self.parse_block(&blk)? {
            let used = if r.ino == 0 { 0 } else { entry_len(r.name_len) };
            if r.rec < used || r.rec - used < need {
                continue;
            }
            let b = self.block_mut(p)?;
            let at = if used == 0 {
                r.off
            } else {
                le::put16(b, r.off + 4, rec_len_to_disk(used, bs));
                r.off + used
            };
            let rec = r.rec - used;
            write_entry(b, at, ino, rec_len_to_disk(rec, bs), name, ftype);
            self.seal_dir_block(dir, p)?;
            self.note_name(dir, name, Some((lblk, at)))?;
            return Ok(true);
        }
        Ok(false)
    }

    /// Add `name` for `ino` to `dir`.
    pub(crate) fn dir_add(&mut self, dir: u32, name: &[u8], ino: u32, ftype: u8) -> Result<()> {
        if name.len() > NAME_MAX {
            return Err(Error::NameTooLong);
        }
        let usable = self.dx_usable(dir)?;
        if !usable {
            self.dir_unindex(dir)?;
        }
        let bs = self.bs;
        let ftype = if self.incompat() & INCOMPAT_FILETYPE != 0 {
            ftype
        } else {
            0
        };
        if usable && le::u32(&self.node(dir)?.raw, I_FLAGS) & FL_INDEX != 0 {
            return self.dx_add(dir, name, ino, ftype);
        }
        let n = self.dir_nblocks(dir)?;
        // The last block first: where a new name usually fits.
        for lblk in (0..n).rev() {
            let p = self.dir_pblk(dir, lblk)?;
            if self.block_insert(dir, lblk, p, name, ino, ftype)? {
                return Ok(());
            }
        }
        // A full one-block directory becomes indexed, as Linux makes it.
        if usable && n == 1 && self.dx_make(dir)? {
            return self.dx_add(dir, name, ino, ftype);
        }
        // A new block.
        let (lblk, p) = self.dir_grow(dir)?;
        let area = if self.csum { bs - TAIL } else { bs };
        {
            let b = self.block_mut(p)?;
            write_entry(b, 0, ino, rec_len_to_disk(area, bs), name, ftype);
        }
        self.seal_dir_block(dir, p)?;
        self.note_name(dir, name, Some((lblk, 0)))?;
        Ok(())
    }

    /// Take the entry `name` out of `dir`: the inode it named.
    pub(crate) fn dir_remove(&mut self, dir: u32, name: &[u8]) -> Result<Found> {
        if !self.dx_usable(dir)? {
            self.dir_unindex(dir)?;
        }
        let f = self.dir_find(dir, name)?.ok_or(Error::NotFound)?;
        let p = self.dir_pblk(dir, f.lblk)?;
        let blk = self.block(p)?.to_vec();
        let entries = self.parse_block(&blk)?;
        let i = entries.iter().position(|r| r.off == f.off).unwrap();
        let bs = self.bs;
        let b = self.block_mut(p)?;
        if i == 0 {
            le::put32(b, f.off, 0);
            // A whole empty entry: nothing of the name stays.
            let rec = entries[0].rec;
            for x in &mut b[f.off + 8..f.off + rec.min(bs - f.off)] {
                *x = 0;
            }
            b[f.off + 6] = 0;
            b[f.off + 7] = 0;
        } else {
            let prev = &entries[i - 1];
            le::put16(
                b,
                prev.off + 4,
                rec_len_to_disk(prev.rec + entries[i].rec, bs),
            );
        }
        self.seal_dir_block(dir, p)?;
        self.note_name(dir, name, None)?;
        Ok(f)
    }

    /// Point the entry `name` of `dir` at `ino` instead.
    pub(crate) fn dir_retarget(
        &mut self,
        dir: u32,
        name: &[u8],
        ino: u32,
        ftype: u8,
    ) -> Result<u32> {
        if !self.dx_usable(dir)? {
            self.dir_unindex(dir)?;
        }
        let f = self.dir_find(dir, name)?.ok_or(Error::NotFound)?;
        let p = self.dir_pblk(dir, f.lblk)?;
        let ftype = if self.incompat() & INCOMPAT_FILETYPE != 0 {
            ftype
        } else {
            0
        };
        let b = self.block_mut(p)?;
        le::put32(b, f.off, ino);
        b[f.off + 7] = ftype;
        self.seal_dir_block(dir, p)?;
        Ok(f.ino)
    }

    /// The first block of a new directory: `.` and `..`.
    pub(crate) fn dir_init(&mut self, dir: u32, parent: u32) -> Result<()> {
        let bs = self.bs;
        self.quota_room(dir, 1)?;
        let (p, _) = self.alloc_blocks(self.inode_table_of((dir - 1) / self.ipg), 1)?;
        let area = if self.csum { bs - TAIL } else { bs };
        let ft = if self.incompat() & INCOMPAT_FILETYPE != 0 {
            2
        } else {
            0
        };
        {
            let b = self.block_new(p)?;
            write_entry(b, 0, dir, rec_len_to_disk(12, bs), b".", ft);
            write_entry(b, 12, parent, rec_len_to_disk(area - 12, bs), b"..", ft);
        }
        self.seal_dir_block(dir, p)?;
        self.map_insert(dir, 0, p, 1, false)?;
        self.add_blocks(dir, 1)?;
        self.node(dir)?.names = None;
        crate::ops::set_inode_size(&mut self.node(dir)?.raw, bs as u64);
        self.node(dir)?.dirty = true;
        Ok(())
    }
}

pub(crate) fn write_entry(b: &mut [u8], at: usize, ino: u32, rec: u16, name: &[u8], ftype: u8) {
    le::put32(b, at, ino);
    le::put16(b, at + 4, rec);
    b[at + 6] = name.len() as u8;
    b[at + 7] = ftype;
    b[at + 8..at + 8 + name.len()].copy_from_slice(name);
    // The padding after the name.
    let pad_end = at + entry_len(name.len());
    for x in &mut b[at + 8 + name.len()..pad_end] {
        *x = 0;
    }
}

fn memfind(hay: &[u8], needle: &[u8]) -> Option<usize> {
    let first = needle[0];
    let mut i = 0;
    while i + needle.len() <= hay.len() {
        {
            let k = hay[i..hay.len() - needle.len() + 1]
                .iter()
                .position(|&b| b == first)?;
            i += k;
            if &hay[i..i + needle.len()] == needle {
                return Some(i);
            }
            i += 1;
        }
    }
    None
}
