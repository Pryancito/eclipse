//! Extended attributes: those in the inode after its fixed part, and
//! those in one block of the volume (`i_file_acl`), which inodes may share.

use alloc::vec;
use alloc::vec::Vec;

use crate::crc::crc32c;
use crate::fs::Ext4;
use crate::layout::*;
use crate::{le, Error, Result};

pub const MAGIC: u32 = 0xEA02_0000;
const HEADER: usize = 32;
const ENTRY: usize = 16;

pub const INDEX_USER: u8 = 1;
pub const INDEX_POSIX_ACL_ACCESS: u8 = 2;
pub const INDEX_POSIX_ACL_DEFAULT: u8 = 3;
pub const INDEX_TRUSTED: u8 = 4;
pub const INDEX_LUSTRE: u8 = 5;
pub const INDEX_SECURITY: u8 = 6;
pub const INDEX_SYSTEM: u8 = 7;
pub const INDEX_RICHACL: u8 = 8;
pub const INDEX_ENCRYPTION: u8 = 9;
pub const INDEX_HURD: u8 = 10;

pub const XATTR_CREATE: u32 = 1;
pub const XATTR_REPLACE: u32 = 2;

/// One attribute: its name's index (the prefix), the rest of its name,
/// its value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Xattr {
    pub index: u8,
    pub name: Vec<u8>,
    pub value: Vec<u8>,
}

/// The prefixes Linux names by index (`fs/ext4/xattr.c`), longest first
/// where one starts another.
const PREFIXES: &[(&[u8], u8)] = &[
    (b"system.posix_acl_access", INDEX_POSIX_ACL_ACCESS),
    (b"system.posix_acl_default", INDEX_POSIX_ACL_DEFAULT),
    (b"system.richacl", INDEX_RICHACL),
    (b"user.", INDEX_USER),
    (b"trusted.", INDEX_TRUSTED),
    (b"security.", INDEX_SECURITY),
    (b"system.", INDEX_SYSTEM),
    (b"lustre.", INDEX_LUSTRE),
    (b"gnu.", INDEX_HURD),
];

/// A full name (`user.foo`) as index and the rest; `None` for a prefix
/// ext4 has no index for.
pub fn split_name(full: &[u8]) -> Option<(u8, &[u8])> {
    for &(p, i) in PREFIXES {
        if let Some(rest) = full.strip_prefix(p) {
            if matches!(
                i,
                INDEX_POSIX_ACL_ACCESS | INDEX_POSIX_ACL_DEFAULT | INDEX_RICHACL
            ) && !rest.is_empty()
            {
                continue;
            }
            return Some((i, rest));
        }
    }
    None
}

/// The full name of an attribute (`None` for those only the filesystem
/// sees, such as the encryption context).
pub fn full_name(index: u8, name: &[u8]) -> Option<Vec<u8>> {
    let p = PREFIXES.iter().find(|&&(_, i)| i == index)?.0;
    let mut v = p.to_vec();
    v.extend_from_slice(name);
    Some(v)
}

fn pad(n: usize) -> usize {
    (n + 3) & !3
}

fn entry_size(name_len: usize) -> usize {
    pad(ENTRY + name_len)
}

/// `ext4_xattr_hash_entry`.
pub fn entry_hash(name: &[u8], value: &[u8]) -> u32 {
    let mut h = 0u32;
    for &c in name {
        h = (h << 5) ^ (h >> 27) ^ c as u32;
    }
    let mut padded = value.to_vec();
    padded.resize(pad(value.len()), 0);
    for w in padded.chunks(4) {
        h = (h << 16) ^ (h >> 16) ^ u32::from_le_bytes(w.try_into().unwrap());
    }
    h
}

fn parse_entries(b: &[u8], start: usize, value_base: usize, end: usize) -> Result<Vec<Xattr>> {
    let mut out = Vec::new();
    let mut e = start;
    while e + 4 <= end && le::u32(b, e) != 0 {
        if e + ENTRY > end {
            return Err(Error::Corrupt("xattr entry"));
        }
        let name_len = b[e] as usize;
        let index = b[e + 1];
        let offs = le::u16(b, e + 2) as usize;
        let inum = le::u32(b, e + 4);
        let size = le::u32(b, e + 8) as usize;
        if inum != 0 {
            return Err(Error::Unsupported("xattr in an inode"));
        }
        if e + ENTRY + name_len > end || value_base + offs + size > end {
            return Err(Error::Corrupt("xattr entry"));
        }
        out.push(Xattr {
            index,
            name: b[e + ENTRY..e + ENTRY + name_len].to_vec(),
            value: b[value_base + offs..value_base + offs + size].to_vec(),
        });
        e += entry_size(name_len);
    }
    Ok(out)
}

/// The bytes `list` takes in a region: entries, the end mark, values.
fn region_len(list: &[Xattr]) -> usize {
    list.iter()
        .map(|x| entry_size(x.name.len()) + pad(x.value.len()))
        .sum::<usize>()
        + 4
}

/// Lay `list` out in `b[start..end]`: entries from `start`, values from
/// `end` down, their offsets from `value_base`.
fn write_entries(b: &mut [u8], start: usize, value_base: usize, end: usize, list: &[Xattr]) {
    for x in &mut b[start..end] {
        *x = 0;
    }
    let mut e = start;
    let mut v = end;
    for x in list {
        let vlen = pad(x.value.len());
        let offs = if x.value.is_empty() {
            0
        } else {
            v -= vlen;
            b[v..v + x.value.len()].copy_from_slice(&x.value);
            v - value_base
        };
        b[e] = x.name.len() as u8;
        b[e + 1] = x.index;
        le::put16(b, e + 2, offs as u16);
        le::put32(b, e + 4, 0);
        le::put32(b, e + 8, x.value.len() as u32);
        le::put32(b, e + 12, entry_hash(&x.name, &x.value));
        b[e + ENTRY..e + ENTRY + x.name.len()].copy_from_slice(&x.name);
        e += entry_size(x.name.len());
    }
}

impl Ext4 {
    fn ibody_range(&self, raw: &[u8]) -> Option<(usize, usize)> {
        if self.isz <= GOOD_OLD_INODE_SIZE {
            return None;
        }
        let extra = le::u16(raw, I_EXTRA_ISIZE) as usize;
        let start = GOOD_OLD_INODE_SIZE + extra;
        if start + 4 + 4 > self.isz {
            return None;
        }
        Some((start, self.isz))
    }

    fn xattr_block_nr(raw: &[u8]) -> u64 {
        le::u32(raw, I_FILE_ACL_LO) as u64 | (le::u16(raw, I_FILE_ACL_HIGH) as u64) << 32
    }

    /// Every attribute of `ino`, those in the inode first.
    pub fn xattr_list(&mut self, ino: u64) -> Result<Vec<Xattr>> {
        let ino = ino as u32;
        let raw = self.node(ino)?.raw.clone();
        let mut out = Vec::new();
        if let Some((start, end)) = self.ibody_range(&raw) {
            if le::u32(&raw, start) == MAGIC {
                out = parse_entries(&raw, start + 4, start + 4, end)?;
            }
        }
        let b = Self::xattr_block_nr(&raw);
        if b != 0 {
            let blk = self.block(b)?.to_vec();
            if le::u32(&blk, 0) != MAGIC {
                return Err(Error::Corrupt("xattr block"));
            }
            self.check_xattr_block(b, &blk)?;
            out.extend(parse_entries(&blk, HEADER, 0, self.bs)?);
        }
        Ok(out)
    }

    pub fn xattr_get(&mut self, ino: u64, index: u8, name: &[u8]) -> Result<Vec<u8>> {
        self.xattr_list(ino)?
            .into_iter()
            .find(|x| x.index == index && x.name == name)
            .map(|x| x.value)
            .ok_or(Error::NoData)
    }

    /// Set (or with `None` remove) an attribute. `flags`: `XATTR_CREATE`,
    /// `XATTR_REPLACE`.
    pub fn xattr_set(
        &mut self,
        ino: u64,
        index: u8,
        name: &[u8],
        value: Option<&[u8]>,
        flags: u32,
    ) -> Result<()> {
        if name.len() > 255 {
            return Err(Error::Range);
        }
        self.write_check()?;
        let mut list = self.xattr_list(ino)?;
        let at = list.iter().position(|x| x.index == index && x.name == name);
        match (at, value) {
            (Some(_), _) if flags & XATTR_CREATE != 0 => return Err(Error::Exists),
            (None, _) if flags & XATTR_REPLACE != 0 => return Err(Error::NoData),
            (None, None) => return Err(Error::NoData),
            (Some(i), None) => {
                list.remove(i);
            }
            (Some(i), Some(v)) => list[i].value = v.to_vec(),
            (None, Some(v)) => list.push(Xattr {
                index,
                name: name.to_vec(),
                value: v.to_vec(),
            }),
        }
        self.xattr_store(ino as u32, list)?;
        let (s, n) = self.now();
        crate::ops::set_time(
            &mut self.node(ino as u32)?.raw,
            I_CTIME,
            I_CTIME_EXTRA,
            s,
            n,
        );
        Ok(())
    }

    /// Write `list` as `ino`'s attributes: in the inode those that fit, in
    /// order, the rest in a block of its own.
    pub(crate) fn xattr_store(&mut self, ino: u32, list: Vec<Xattr>) -> Result<()> {
        if !list.is_empty() && self.compat() & COMPAT_EXT_ATTR == 0 {
            let c = self.compat() | COMPAT_EXT_ATTR;
            le::put32(&mut self.sb, S_FEATURE_COMPAT, c);
        }
        let raw = self.node(ino)?.raw.clone();
        let mut inner = Vec::new();
        let mut outer = Vec::new();
        let room = self.ibody_range(&raw).map_or(0, |(s, e)| e - s - 4);
        for x in list {
            let mut try_in = inner.clone();
            try_in.push(x.clone());
            if outer.is_empty() && region_len(&try_in) <= room {
                inner = try_in;
            } else {
                outer.push(x);
            }
        }
        // Refused before anything changes: what is in the inode stays.
        if !outer.is_empty() && region_len(&outer) + HEADER > self.bs {
            return Err(Error::NoSpace);
        }
        // The inode's own.
        if let Some((start, end)) = self.ibody_range(&raw) {
            let n = self.node(ino)?;
            if inner.is_empty() {
                for b in &mut n.raw[start..end] {
                    *b = 0;
                }
            } else {
                le::put32(&mut n.raw, start, MAGIC);
                write_entries(&mut n.raw, start + 4, start + 4, end, &inner);
            }
            n.dirty = true;
        }
        // The block.
        outer.sort_by(|a, b| {
            (a.index, a.name.len(), &a.name).cmp(&(b.index, b.name.len(), &b.name))
        });
        let old = Self::xattr_block_nr(&raw);
        if outer.is_empty() {
            if old != 0 {
                self.xattr_release(ino, old)?;
            }
            return Ok(());
        }
        if region_len(&outer) + HEADER > self.bs {
            return Err(Error::NoSpace);
        }
        let mut b = old;
        if b != 0 && le::u32(self.block(b)?, 4) > 1 {
            // Shared with other inodes: this one gets a copy.
            self.xattr_release(ino, b)?;
            b = 0;
        }
        if b == 0 {
            let goal = self.inode_table_of((ino - 1) / self.ipg);
            self.quota_room(ino, 1)?;
            b = self.alloc_blocks(goal, 1)?.0;
            self.block_new(b)?;
            self.add_blocks(ino, 1)?;
            let n = self.node(ino)?;
            le::put32(&mut n.raw, I_FILE_ACL_LO, b as u32);
            le::put16(&mut n.raw, I_FILE_ACL_HIGH, (b >> 32) as u16);
            n.dirty = true;
        }
        let bs = self.bs;
        let mut data = vec![0u8; bs];
        le::put32(&mut data, 0, MAGIC);
        le::put32(&mut data, 4, 1);
        le::put32(&mut data, 8, 1);
        write_entries(&mut data, HEADER, 0, bs, &outer);
        let mut h = 0u32;
        for x in &outer {
            let eh = entry_hash(&x.name, &x.value);
            h = (h << 16) ^ (h >> 16) ^ eh;
        }
        le::put32(&mut data, 12, h);
        self.seal_xattr_block(b, &mut data);
        self.block_new(b)?.copy_from_slice(&data);
        Ok(())
    }

    /// `ext4_expand_extra_isize`: an inode written with less room for the
    /// newer inode fields than the volume wants (`s_want_extra_isize`)
    /// gets it, its attributes moved on to its block as they must; where
    /// the block cannot take them, `s_min_extra_isize` is tried, else the
    /// inode stays as it is.
    pub(crate) fn expand_extra_isize(&mut self, ino: u32) -> Result<()> {
        if self.isz <= GOOD_OLD_INODE_SIZE || self.ro_compat() & RO_COMPAT_EXTRA_ISIZE == 0 {
            return Ok(());
        }
        let room = self.isz - GOOD_OLD_INODE_SIZE;
        let want = (le::u16(&self.sb, S_WANT_EXTRA_ISIZE) as usize).max(32);
        let min = le::u16(&self.sb, S_MIN_EXTRA_ISIZE) as usize;
        let raw = &self.node(ino)?.raw;
        let cur = le::u16(raw, I_EXTRA_ISIZE) as usize;
        if le::u16(raw, I_LINKS) == 0 || le::u16(raw, I_MODE) == 0 {
            return Ok(());
        }
        if cur >= want || want > room || !want.is_multiple_of(4) {
            return Ok(());
        }
        let list = self.xattr_list(ino as u64)?;
        for target in [want, min] {
            if target <= cur || target > room || !target.is_multiple_of(4) {
                continue;
            }
            let saved = self.node(ino)?.raw.clone();
            {
                let raw = &mut self.node(ino)?.raw;
                raw[GOOD_OLD_INODE_SIZE + cur..].fill(0);
                le::put16(raw, I_EXTRA_ISIZE, target as u16);
            }
            match self.xattr_store(ino, list.clone()) {
                Ok(()) => {
                    self.node(ino)?.dirty = true;
                    return Ok(());
                }
                Err(_) => self.node(ino)?.raw = saved,
            }
        }
        Ok(())
    }

    /// `ext4_xattr_block_csum_verify`, once per block read from the disk:
    /// a block that does not match is corrupt, and nothing is added to it
    /// (ext4/018).
    fn check_xattr_block(&mut self, b: u64, blk: &[u8]) -> Result<()> {
        if !self.csum || self.csum_ok.contains(&b) {
            return Ok(());
        }
        let mut data = blk.to_vec();
        let want = le::u32(&data, 16);
        self.seal_xattr_block(b, &mut data);
        if le::u32(&data, 16) != want {
            return Err(Error::Corrupt("xattr block checksum"));
        }
        self.csum_ok.insert(b);
        Ok(())
    }

    fn seal_xattr_block(&self, b: u64, data: &mut [u8]) {
        if !self.csum {
            return;
        }
        le::put32(data, 16, 0);
        let mut c = crc32c(self.seed, &b.to_le_bytes());
        c = crc32c(c, data);
        le::put32(data, 16, c);
    }

    /// `ino` lets go of its attribute block `b`.
    pub(crate) fn xattr_release(&mut self, ino: u32, b: u64) -> Result<()> {
        let mut data = self.block(b)?.to_vec();
        let refs = le::u32(&data, 4);
        if refs <= 1 {
            self.free_blocks(b, 1)?;
        } else {
            le::put32(&mut data, 4, refs - 1);
            self.seal_xattr_block(b, &mut data);
            self.block_mut(b)?.copy_from_slice(&data);
        }
        self.add_blocks(ino, -1)?;
        let n = self.node(ino)?;
        le::put32(&mut n.raw, I_FILE_ACL_LO, 0);
        le::put16(&mut n.raw, I_FILE_ACL_HIGH, 0);
        n.dirty = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(split_name(b"user.foo"), Some((INDEX_USER, &b"foo"[..])));
        assert_eq!(
            split_name(b"system.posix_acl_access"),
            Some((INDEX_POSIX_ACL_ACCESS, &b""[..]))
        );
        assert_eq!(
            split_name(b"system.data"),
            Some((INDEX_SYSTEM, &b"data"[..]))
        );
        assert_eq!(split_name(b"bogus.x"), None);
        assert_eq!(
            full_name(INDEX_SECURITY, b"selinux").unwrap(),
            b"security.selinux"
        );
    }
}
