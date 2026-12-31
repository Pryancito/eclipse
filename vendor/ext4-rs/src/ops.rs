//! What is done to files: the calls a filesystem has.

use alloc::collections::BTreeSet;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use crate::dir::NAME_MAX;
use crate::extent::{ExtMap, Mapping, EXT_MAGIC};
use crate::fs::{DirEntry, Ext4, FileKind, InodeStat};
use crate::layout::*;
use crate::{le, Error, Result};

/// Flags a new inode takes from its directory (`EXT4_FL_INHERITED`).
const FL_INHERITED: u32 = FL_SECRM
    | FL_UNRM
    | FL_COMPR
    | FL_SYNC
    | FL_NODUMP
    | FL_NOATIME
    | 0x400 // NOCOMPR
    | FL_JOURNAL_DATA
    | FL_NOTAIL
    | FL_DIRSYNC
    | FL_PROJINHERIT
    | FL_CASEFOLD
    | FL_DAX;
const FL_REG_MASK: u32 = !(FL_DIRSYNC | FL_TOPDIR | FL_CASEFOLD | FL_PROJINHERIT);
const FL_OTHER_MASK: u32 = FL_NODUMP | FL_NOATIME;
/// The most links an inode has (`EXT4_LINK_MAX`).
pub const LINK_MAX: u32 = 65000;

pub(crate) fn inode_size(raw: &[u8]) -> u64 {
    le::u32(raw, I_SIZE_LO) as u64 | (le::u32(raw, I_SIZE_HIGH) as u64) << 32
}

pub(crate) fn set_inode_size(raw: &mut [u8], v: u64) {
    le::put32(raw, I_SIZE_LO, v as u32);
    le::put32(raw, I_SIZE_HIGH, (v >> 32) as u32);
}

pub(crate) fn has_extra(raw: &[u8], field_end: usize) -> bool {
    raw.len() > GOOD_OLD_INODE_SIZE
        && GOOD_OLD_INODE_SIZE + le::u16(raw, I_EXTRA_ISIZE) as usize >= field_end
}

pub(crate) fn get_time(raw: &[u8], lo: usize, extra: usize) -> (i64, u32) {
    let x = has_extra(raw, extra + 4).then(|| le::u32(raw, extra));
    decode_time(le::u32(raw, lo), x)
}

pub(crate) fn set_time(raw: &mut [u8], lo: usize, extra: usize, s: i64, n: u32) {
    let (l, x) = encode_time(s, n);
    if lo + 4 > raw.len() || lo >= GOOD_OLD_INODE_SIZE && !has_extra(raw, lo + 4) {
        return;
    }
    le::put32(raw, lo, l);
    if has_extra(raw, extra + 4) {
        le::put32(raw, extra, x);
    }
}

pub(crate) fn i_blocks(raw: &[u8]) -> u64 {
    raw_blocks(raw)
}

fn raw_blocks(raw: &[u8]) -> u64 {
    le::u32(raw, I_BLOCKS_LO) as u64 | (le::u16(raw, I_BLOCKS_HIGH) as u64) << 32
}

/// A symlink whose target is in the inode (`ext4_inode_is_fast_symlink`).
pub(crate) fn is_fast_symlink(raw: &[u8], bs: usize) -> bool {
    let flags = le::u32(raw, I_FLAGS);
    if le::u16(raw, I_MODE) as u32 & S_IFMT != S_IFLNK || flags & FL_INLINE_DATA != 0 {
        return false;
    }
    if flags & FL_EA_INODE != 0 {
        let s = inode_size(raw);
        return s != 0 && s < I_BLOCK_LEN as u64;
    }
    let acl = le::u32(raw, I_FILE_ACL_LO) as u64 | (le::u16(raw, I_FILE_ACL_HIGH) as u64) << 32;
    let ea = if acl != 0 { bs as u64 / 512 } else { 0 };
    raw_blocks(raw) == ea
}

pub(crate) fn uid_of(raw: &[u8]) -> u32 {
    le::u16(raw, I_UID) as u32 | (le::u16(raw, I_UID_HIGH) as u32) << 16
}

pub(crate) fn gid_of(raw: &[u8]) -> u32 {
    le::u16(raw, I_GID) as u32 | (le::u16(raw, I_GID_HIGH) as u32) << 16
}

fn set_uid(raw: &mut [u8], v: u32) {
    le::put16(raw, I_UID, v as u16);
    le::put16(raw, I_UID_HIGH, (v >> 16) as u16);
}

fn set_gid(raw: &mut [u8], v: u32) {
    le::put16(raw, I_GID, v as u16);
    le::put16(raw, I_GID_HIGH, (v >> 16) as u16);
}

fn decode_rdev(raw: &[u8]) -> u64 {
    let b0 = le::u32(raw, I_BLOCK);
    let (major, minor) = if b0 != 0 {
        ((b0 >> 8) & 0xff, b0 & 0xff)
    } else {
        let b1 = le::u32(raw, I_BLOCK + 4);
        ((b1 & 0xfff00) >> 8, (b1 & 0xff) | ((b1 >> 12) & 0xfff00))
    };
    linux_makedev(major, minor)
}

/// Linux's `dev_t` as userspace sees it (glibc `makedev`).
pub fn linux_makedev(major: u32, minor: u32) -> u64 {
    let (ma, mi) = (major as u64, minor as u64);
    (ma & 0xfffff000) << 32 | (ma & 0xfff) << 8 | (mi & 0xffffff00) << 12 | (mi & 0xff)
}

fn split_dev(dev: u64) -> (u32, u32) {
    let major = ((dev >> 32) & 0xfffff000) | ((dev >> 8) & 0xfff);
    let minor = ((dev >> 12) & 0xffffff00) | (dev & 0xff);
    (major as u32, minor as u32)
}

impl Ext4 {
    /// A name `dir` may hold: in an encrypted directory names are
    /// ciphertext, any bytes but "." and "..".
    fn check_name<'n>(&mut self, dir: u64, name: &'n [u8]) -> Result<&'n [u8]> {
        if name.is_empty() || name == b"." || name == b".." {
            return Err(Error::Invalid);
        }
        if name.len() > NAME_MAX {
            return Err(Error::NameTooLong);
        }
        if (name.contains(&b'/') || name.contains(&0)) && !self.is_encrypted(dir).unwrap_or(false) {
            return Err(Error::Invalid);
        }
        Ok(name)
    }

    pub(crate) fn ino32(&self, ino: u64) -> Result<u32> {
        u32::try_from(ino).map_err(|_| Error::NotFound)
    }

    pub(crate) fn kind_of(&mut self, ino: u32) -> Result<FileKind> {
        let mode = le::u16(&self.node(ino)?.raw, I_MODE) as u32;
        FileKind::from_mode(mode).ok_or(Error::Corrupt("inode mode"))
    }

    /// The bytes of inode `ino` as they are on the disk.
    pub fn inode_raw(&mut self, ino: u64) -> Result<Vec<u8>> {
        let ino = self.ino32(ino)?;
        Ok(self.node(ino)?.raw.clone())
    }

    pub fn stat(&mut self, ino: u64) -> Result<InodeStat> {
        let i = self.ino32(ino)?;
        let bs = self.bs;
        let huge = self.ro_compat() & RO_COMPAT_HUGE_FILE != 0;
        let raw = &self.node(i)?.raw;
        let mode = le::u16(raw, I_MODE) as u32;
        if mode == 0 || le::u16(raw, I_LINKS) == 0 && le::u32(raw, I_DTIME) != 0 {
            return Err(Error::NotFound);
        }
        let kind = FileKind::from_mode(mode).ok_or(Error::Corrupt("inode mode"))?;
        let flags = le::u32(raw, I_FLAGS);
        let mut blocks = le::u32(raw, I_BLOCKS_LO) as u64;
        if huge {
            blocks |= (le::u16(raw, I_BLOCKS_HIGH) as u64) << 32;
            if flags & FL_HUGE_FILE != 0 {
                blocks *= bs as u64 / 512;
            }
        }
        let rdev = if matches!(kind, FileKind::CharDevice | FileKind::BlockDevice) {
            decode_rdev(raw)
        } else {
            0
        };
        Ok(InodeStat {
            ino,
            kind,
            mode,
            nlink: le::u16(raw, I_LINKS) as u32,
            uid: uid_of(raw),
            gid: gid_of(raw),
            size: inode_size(raw),
            blocks,
            rdev,
            atime: get_time(raw, I_ATIME, I_ATIME_EXTRA),
            mtime: get_time(raw, I_MTIME, I_MTIME_EXTRA),
            ctime: get_time(raw, I_CTIME, I_CTIME_EXTRA),
            crtime: if has_extra(raw, I_CRTIME_EXTRA + 4) {
                get_time(raw, I_CRTIME, I_CRTIME_EXTRA)
            } else {
                (0, 0)
            },
            flags,
            generation: le::u32(raw, I_GENERATION),
            projid: if has_extra(raw, I_PROJID + 4) {
                le::u32(raw, I_PROJID)
            } else {
                0
            },
        })
    }

    pub fn lookup(&mut self, dir: u64, name: &(impl AsRef<[u8]> + ?Sized)) -> Result<u64> {
        let d = self.ino32(dir)?;
        if self.kind_of(d)? != FileKind::Dir {
            return Err(Error::NotDir);
        }
        let name = name.as_ref();
        if name.len() > NAME_MAX {
            return Err(Error::NameTooLong);
        }
        match self.dir_find(d, name)? {
            Some(f) => Ok(f.ino as u64),
            None => Err(Error::NotFound),
        }
    }

    pub fn readdir(&mut self, dir: u64) -> Result<Vec<DirEntry>> {
        let d = self.ino32(dir)?;
        if self.kind_of(d)? != FileKind::Dir {
            return Err(Error::NotDir);
        }
        let mut out = Vec::new();
        for (name, ino, ft) in self.dir_list(d)? {
            if name == b"." || name == b".." {
                continue;
            }
            let kind = match ft {
                1 => FileKind::Regular,
                2 => FileKind::Dir,
                3 => FileKind::CharDevice,
                4 => FileKind::BlockDevice,
                5 => FileKind::Fifo,
                6 => FileKind::Socket,
                7 => FileKind::Symlink,
                _ => self.kind_of(ino)?,
            };
            out.push(DirEntry {
                ino: ino as u64,
                name: String::from_utf8_lossy(&name).into_owned(),
                name_bytes: name,
                kind,
            });
        }
        Ok(out)
    }

    /// The directory `dir` is in (its `..`).
    pub fn parent(&mut self, dir: u64) -> Result<u64> {
        let d = self.ino32(dir)?;
        match self.dir_find(d, b"..")? {
            Some(f) => Ok(f.ino as u64),
            None => Err(Error::Corrupt("directory without ..")),
        }
    }

    pub fn read(&mut self, ino: u64, offset: u64, buf: &mut [u8]) -> Result<usize> {
        let i = self.ino32(ino)?;
        match self.kind_of(i)? {
            FileKind::Dir => return Err(Error::IsDir),
            FileKind::Regular | FileKind::Symlink => {}
            _ => return Err(Error::Invalid),
        }
        let size = inode_size(&self.node(i)?.raw);
        if offset >= size {
            return Ok(0);
        }
        let n = buf.len().min((size - offset) as usize);
        self.read_blocks(i, offset, &mut buf[..n])?;
        Ok(n)
    }

    /// Bytes from the blocks the file maps, zeros where it maps none.
    pub(crate) fn read_blocks(&mut self, ino: u32, offset: u64, buf: &mut [u8]) -> Result<()> {
        let bs = self.bs as u64;
        let mut done = 0usize;
        while done < buf.len() {
            let pos = offset + done as u64;
            let lblk = pos / bs;
            let inner = pos % bs;
            let m = self.map(ino)?.lookup(lblk);
            let (len_blocks, at) = match m {
                Mapping::Mapped {
                    pblk,
                    len,
                    unwritten: false,
                } => (len as u64, Some(pblk)),
                Mapping::Mapped { len, .. } => (len as u64, None),
                Mapping::Hole { len } => (len, None),
            };
            let span = (len_blocks * bs - inner).min((buf.len() - done) as u64) as usize;
            let out = &mut buf[done..done + span];
            match at {
                Some(p) => self.dev.read_at(p * bs + inner, out)?,
                None => out.fill(0),
            }
            done += span;
        }
        Ok(())
    }

    /// The largest file (`s_maxbytes` with extents).
    pub fn max_file_size(&self) -> u64 {
        if self.has_extents {
            ((1u64 << 32) - 1) * self.bs as u64
        } else {
            // What the indirect tree reaches; i_blocks counts it all in
            // 512-byte sectors in 32 bits without huge_file.
            let reach = self.indirect_span() * self.bs as u64;
            if self.ro_compat() & RO_COMPAT_HUGE_FILE != 0 {
                reach
            } else {
                reach.min(((1u64 << 32) - 1) * 512)
            }
        }
    }

    pub fn write(&mut self, ino: u64, offset: u64, data: &[u8]) -> Result<usize> {
        let i = self.ino32(ino)?;
        self.write_check()?;
        match self.kind_of(i)? {
            FileKind::Dir => return Err(Error::IsDir),
            FileKind::Regular => {}
            _ => return Err(Error::Invalid),
        }
        if data.is_empty() {
            return Ok(0);
        }
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or(Error::FileTooBig)?;
        if end > self.max_file_size() {
            return Err(Error::FileTooBig);
        }
        // Up to where the disk quota allows (a short write, as Linux's).
        let fit = self.quota_fit(i, offset, data.len() as u64)? as usize;
        let data = &data[..fit];
        let mut end = offset + fit as u64;
        let mut done = offset;
        match self.write_blocks_from(i, offset, data, &mut done) {
            Ok(()) => {}
            // What was written before the disk filled stays, a short write.
            Err(Error::NoSpace) if done > offset => end = done,
            Err(e) => return Err(e),
        }
        let data = &data[..(end - offset) as usize];
        let (s, n) = self.now();
        let node = self.node(i)?;
        if end > inode_size(&node.raw) {
            set_inode_size(&mut node.raw, end);
        }
        set_time(&mut node.raw, I_MTIME, I_MTIME_EXTRA, s, n);
        set_time(&mut node.raw, I_CTIME, I_CTIME_EXTRA, s, n);
        node.dirty = true;
        Ok(data.len())
    }

    /// Write `data` at `offset` into the file's blocks, mapping new ones
    /// where it has none.
    pub(crate) fn write_blocks(&mut self, ino: u32, offset: u64, data: &[u8]) -> Result<()> {
        let mut pos = offset;
        self.write_blocks_from(ino, offset, data, &mut pos)
    }

    /// As [`Self::write_blocks`], leaving in `done` where the bytes
    /// written end, for when it stops short as the disk fills.
    fn write_blocks_from(
        &mut self,
        ino: u32,
        offset: u64,
        data: &[u8],
        done: &mut u64,
    ) -> Result<()> {
        let bs = self.bs as u64;
        let end = offset + data.len() as u64;
        let last = end.div_ceil(bs);
        let mut pos = offset;
        while pos < end {
            *done = pos;
            let lblk = pos / bs;
            let inner = pos % bs;
            match self.map(ino)?.lookup(lblk) {
                Mapping::Mapped {
                    pblk,
                    len,
                    unwritten: false,
                } => {
                    let stop = ((lblk + len as u64) * bs).min(end);
                    let src = &data[(pos - offset) as usize..(stop - offset) as usize];
                    self.dev.write_at(pblk * bs + inner, src)?;
                    pos = stop;
                }
                Mapping::Mapped { pblk, len, .. } => {
                    let run = (len as u64).min(last - lblk);
                    let stop = ((lblk + run) * bs).min(end);
                    self.write_fresh(pblk, lblk, run, offset, data, pos, stop)?;
                    self.map(ino)?.set_written(lblk, lblk + run, true);
                    pos = stop;
                }
                Mapping::Hole { len } => {
                    let want = len.min(last - lblk).min(u32::MAX as u64) as u32;
                    let goal = match self.map(ino)?.goal(lblk) {
                        Some(g) => g,
                        None => self.data_goal(ino),
                    };
                    let (p, got) = self.alloc_blocks(goal, want)?;
                    let stop = ((lblk + got as u64) * bs).min(end);
                    self.write_fresh(p, lblk, got as u64, offset, data, pos, stop)?;
                    self.map_insert(ino, lblk, p, got, false)?;
                    self.add_blocks(ino, got as i64)?;
                    pos = stop;
                }
            }
        }
        self.account_tree(ino)
    }

    /// Where the data of a file with none yet goes: its group.
    pub(crate) fn data_goal(&self, ino: u32) -> u64 {
        let g = (ino - 1) / self.ipg;
        self.group_first(g)
    }

    /// `run` whole blocks from `pblk` (logical `lblk`), zeros but for the
    /// bytes of `data` (at file offset `offset`) in `[pos, stop)`.
    #[allow(clippy::too_many_arguments)]
    fn write_fresh(
        &mut self,
        pblk: u64,
        lblk: u64,
        run: u64,
        offset: u64,
        data: &[u8],
        pos: u64,
        stop: u64,
    ) -> Result<()> {
        let bs = self.bs as u64;
        let base = lblk * bs;
        let full = run * bs;
        if pos == base && stop == base + full {
            return self.dev.write_at(
                pblk * bs,
                &data[(pos - offset) as usize..(stop - offset) as usize],
            );
        }
        let mut buf = vec![0u8; full as usize];
        buf[(pos - base) as usize..(stop - base) as usize]
            .copy_from_slice(&data[(pos - offset) as usize..(stop - offset) as usize]);
        self.dev.write_at(pblk * bs, &buf)
    }

    pub fn truncate(&mut self, ino: u64, new_size: u64) -> Result<()> {
        let i = self.ino32(ino)?;
        self.write_check()?;
        match self.kind_of(i)? {
            FileKind::Dir => return Err(Error::IsDir),
            FileKind::Regular => {}
            _ => return Err(Error::Invalid),
        }
        if new_size > self.max_file_size() {
            return Err(Error::FileTooBig);
        }
        let old = inode_size(&self.node(i)?.raw);
        if new_size < old {
            self.cut_blocks(i, new_size)?;
        }
        let (s, n) = self.now();
        let node = self.node(i)?;
        set_inode_size(&mut node.raw, new_size);
        set_time(&mut node.raw, I_MTIME, I_MTIME_EXTRA, s, n);
        set_time(&mut node.raw, I_CTIME, I_CTIME_EXTRA, s, n);
        node.dirty = true;
        Ok(())
    }

    /// Give back the blocks past byte `size`, and zero what the block it
    /// ends in holds after it.
    fn cut_blocks(&mut self, ino: u32, size: u64) -> Result<()> {
        let bs = self.bs as u64;
        let keep = size.div_ceil(bs);
        let freed = self.map(ino)?.remove(keep, 1 << 32);
        let mut total = 0;
        for (p, n) in freed {
            self.free_blocks(p, n)?;
            total += n;
        }
        self.add_blocks(ino, -(total as i64))?;
        self.account_tree(ino)?;
        // An encrypted file's tail is zeroed by its caller, in plaintext
        // (`truncate_crypt`): zeros here would be ciphertext of nothing.
        if !size.is_multiple_of(bs) && !self.encrypted32(ino)? {
            if let Mapping::Mapped {
                pblk,
                unwritten: false,
                ..
            } = self.map(ino)?.lookup(size / bs)
            {
                let zeros = vec![0u8; (bs - size % bs) as usize];
                self.dev.write_at(pblk * bs + size % bs, &zeros)?;
            }
        }
        Ok(())
    }

    /// Make a file in `dir`, owned by root.
    pub fn create(
        &mut self,
        dir: u64,
        name: &(impl AsRef<[u8]> + ?Sized),
        kind: FileKind,
        mode: u32,
        rdev: u64,
    ) -> Result<u64> {
        self.create_as(dir, name, kind, mode, rdev, 0, 0)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_as(
        &mut self,
        dir: u64,
        name: &(impl AsRef<[u8]> + ?Sized),
        kind: FileKind,
        mode: u32,
        rdev: u64,
        uid: u32,
        gid: u32,
    ) -> Result<u64> {
        let name = self.check_name(dir, name.as_ref())?;
        let d = self.ino32(dir)?;
        self.write_check()?;
        if self.kind_of(d)? != FileKind::Dir {
            return Err(Error::NotDir);
        }
        if le::u16(&self.node(d)?.raw, I_LINKS) == 0 {
            return Err(Error::NotFound);
        }
        if self.dir_find(d, name)?.is_some() {
            return Err(Error::Exists);
        }
        let is_dir = kind == FileKind::Dir;
        let parent_links = le::u16(&self.node(d)?.raw, I_LINKS) as u32;
        let dir_nlink = self.ro_compat() & RO_COMPAT_DIR_NLINK != 0;
        if is_dir && parent_links >= LINK_MAX && !dir_nlink {
            return Err(Error::TooManyLinks);
        }
        let prj = {
            let raw = &self.node(d)?.raw;
            if le::u32(raw, I_FLAGS) & FL_PROJINHERIT != 0 && has_extra(raw, I_PROJID + 4) {
                le::u32(raw, I_PROJID)
            } else {
                0
            }
        };
        self.quota_may_create([uid, gid, prj])?;
        let ino = self.alloc_inode(d, is_dir)?;
        let r = self.init_inode(ino, d, kind, mode, rdev, uid, gid);
        let r = r.and_then(|()| self.quota_inode(ino, 1));
        let r = r.and_then(|()| {
            if is_dir {
                self.dir_init(ino, d)?;
            }
            self.dir_add(d, name, ino, kind.dirent_type())
        });
        if let Err(e) = r {
            // Give back what was taken.
            let _ = self.evict(ino);
            return Err(e);
        }
        let (s, n) = self.now();
        let p = self.node(d)?;
        if is_dir {
            let links = le::u16(&p.raw, I_LINKS) as u32;
            let links = if links + 1 >= LINK_MAX || links == 1 {
                1
            } else {
                links + 1
            };
            le::put16(&mut p.raw, I_LINKS, links as u16);
        }
        set_time(&mut p.raw, I_MTIME, I_MTIME_EXTRA, s, n);
        set_time(&mut p.raw, I_CTIME, I_CTIME_EXTRA, s, n);
        p.dirty = true;
        Ok(ino as u64)
    }

    #[allow(clippy::too_many_arguments)]
    fn init_inode(
        &mut self,
        ino: u32,
        dir: u32,
        kind: FileKind,
        mode: u32,
        rdev: u64,
        uid: u32,
        gid: u32,
    ) -> Result<()> {
        let (s, n) = self.now();
        let pflags = le::u32(&self.node(dir)?.raw, I_FLAGS);
        let pproj = {
            let raw = &self.node(dir)?.raw;
            if has_extra(raw, I_PROJID + 4) {
                le::u32(raw, I_PROJID)
            } else {
                0
            }
        };
        let mut flags = pflags & FL_INHERITED;
        flags &= match kind {
            FileKind::Dir => !0,
            FileKind::Regular => FL_REG_MASK,
            _ => FL_OTHER_MASK,
        };
        let extents = self.has_extents
            && matches!(kind, FileKind::Regular | FileKind::Dir | FileKind::Symlink);
        if extents {
            flags |= FL_EXTENTS;
        }
        let generation = self.new_generation();
        let want_extra = (le::u16(&self.sb, S_WANT_EXTRA_ISIZE) as usize).max(32);
        let isz = self.isz;
        let node = self.node(ino)?;
        let raw = &mut node.raw;
        raw.fill(0);
        le::put16(raw, I_MODE, (kind.mode_bits() | (mode & 0o7777)) as u16);
        set_uid(raw, uid);
        set_gid(raw, gid);
        le::put16(raw, I_LINKS, if kind == FileKind::Dir { 2 } else { 1 });
        le::put32(raw, I_FLAGS, flags);
        le::put32(raw, I_GENERATION, generation);
        if isz > GOOD_OLD_INODE_SIZE {
            let extra = want_extra.min(isz - GOOD_OLD_INODE_SIZE) as u16;
            le::put16(raw, I_EXTRA_ISIZE, extra);
        }
        for (lo, x) in [
            (I_ATIME, I_ATIME_EXTRA),
            (I_CTIME, I_CTIME_EXTRA),
            (I_MTIME, I_MTIME_EXTRA),
            (I_CRTIME, I_CRTIME_EXTRA),
        ] {
            set_time(raw, lo, x, s, n);
        }
        if pflags & FL_PROJINHERIT != 0 && has_extra(raw, I_PROJID + 4) {
            le::put32(raw, I_PROJID, pproj);
        }
        if extents {
            le::put16(raw, I_BLOCK, EXT_MAGIC);
            le::put16(raw, I_BLOCK + 4, 4);
        }
        if matches!(kind, FileKind::CharDevice | FileKind::BlockDevice) {
            let (major, minor) = split_dev(rdev);
            if major < 256 && minor < 256 {
                le::put32(raw, I_BLOCK, major << 8 | minor);
            } else {
                le::put32(
                    raw,
                    I_BLOCK + 4,
                    (minor & 0xff) | (major << 8) | ((minor & !0xff) << 12),
                );
            }
        }
        node.dirty = true;
        node.map = Some(ExtMap::empty());
        Ok(())
    }

    /// A symlink to `target`.
    pub fn symlink(
        &mut self,
        dir: u64,
        name: &(impl AsRef<[u8]> + ?Sized),
        target: &[u8],
    ) -> Result<u64> {
        let ino = self.create(dir, name, FileKind::Symlink, 0o777, 0)?;
        if let Err(e) = self.write_symlink(ino, 0, target) {
            let _ = self.unlink(dir, name);
            return Err(e);
        }
        Ok(ino)
    }

    /// The target of symlink `ino`, written (`offset` past its end
    /// appends).
    pub fn write_symlink(&mut self, ino: u64, offset: u64, data: &[u8]) -> Result<usize> {
        let i = self.ino32(ino)?;
        self.write_check()?;
        if self.kind_of(i)? != FileKind::Symlink {
            return Err(Error::Invalid);
        }
        let mut target = self.read_link(ino)?;
        let at = (offset as usize).min(target.len());
        target.truncate(at);
        target.extend_from_slice(data);
        self.set_symlink_target(i, &target)?;
        Ok(data.len())
    }

    /// Store `target` as `ino`'s, in the inode when it is short enough.
    pub fn set_symlink_target(&mut self, i: u32, target: &[u8]) -> Result<()> {
        let bs = self.bs;
        if target.len() >= bs {
            return Err(Error::NameTooLong);
        }
        // What it had goes.
        let was_fast = is_fast_symlink(&self.node(i)?.raw, bs);
        if !was_fast {
            let freed = self.map(i)?.remove(0, 1 << 32);
            for (p, n) in freed {
                self.free_blocks(p, n)?;
                self.add_blocks(i, -(n as i64))?;
            }
        }
        if target.len() < I_BLOCK_LEN {
            let node = self.node(i)?;
            let raw = &mut node.raw;
            let f = le::u32(raw, I_FLAGS) & !FL_EXTENTS;
            le::put32(raw, I_FLAGS, f);
            raw[I_BLOCK..I_BLOCK + I_BLOCK_LEN].fill(0);
            raw[I_BLOCK..I_BLOCK + target.len()].copy_from_slice(target);
            set_inode_size(raw, target.len() as u64);
            node.map = Some(ExtMap::empty());
            node.dirty = true;
            return Ok(());
        }
        // The block first: a target refused for want of room or quota
        // leaves the inode as it was, not marked for a block it never got
        // (e2fsck: "Fast symlink has EXTENT_FL set", generic/233).
        let goal = self.data_goal(i);
        self.quota_room(i, 1)?;
        let (p, _) = self.alloc_blocks(goal, 1)?;
        if was_fast {
            let has_extents = self.has_extents;
            let node = self.node(i)?;
            let raw = &mut node.raw;
            raw[I_BLOCK..I_BLOCK + I_BLOCK_LEN].fill(0);
            if has_extents {
                let f = le::u32(raw, I_FLAGS) | FL_EXTENTS;
                le::put32(raw, I_FLAGS, f);
                le::put16(raw, I_BLOCK, EXT_MAGIC);
                le::put16(raw, I_BLOCK + 4, 4);
            }
            node.map = Some(ExtMap::empty());
        }
        let mut block = vec![0u8; bs];
        block[..target.len()].copy_from_slice(target);
        self.dev.write_at(p * bs as u64, &block)?;
        self.map_insert(i, 0, p, 1, false)?;
        self.add_blocks(i, 1)?;
        let node = self.node(i)?;
        set_inode_size(&mut node.raw, target.len() as u64);
        node.dirty = true;
        Ok(())
    }

    pub fn read_link(&mut self, ino: u64) -> Result<Vec<u8>> {
        let i = self.ino32(ino)?;
        if self.kind_of(i)? != FileKind::Symlink {
            return Err(Error::Invalid);
        }
        let bs = self.bs;
        let raw = self.node(i)?.raw.clone();
        let size = inode_size(&raw) as usize;
        if is_fast_symlink(&raw, bs) {
            return Ok(raw[I_BLOCK..I_BLOCK + size.min(I_BLOCK_LEN)].to_vec());
        }
        let mut buf = vec![0u8; size.min(bs)];
        self.read_blocks(i, 0, &mut buf)?;
        Ok(buf)
    }

    pub fn link(&mut self, dir: u64, name: &(impl AsRef<[u8]> + ?Sized), ino: u64) -> Result<()> {
        let name = self.check_name(dir, name.as_ref())?;
        let d = self.ino32(dir)?;
        let i = self.ino32(ino)?;
        self.write_check()?;
        if self.kind_of(d)? != FileKind::Dir {
            return Err(Error::NotDir);
        }
        self.project_barrier(d, i)?;
        let kind = self.kind_of(i)?;
        if kind == FileKind::Dir {
            return Err(Error::NotPermitted);
        }
        let links = le::u16(&self.node(i)?.raw, I_LINKS) as u32;
        if links >= LINK_MAX {
            return Err(Error::TooManyLinks);
        }
        if self.dir_find(d, name)?.is_some() {
            return Err(Error::Exists);
        }
        self.dir_add(d, name, i, kind.dirent_type())?;
        let (s, n) = self.now();
        let node = self.node(i)?;
        le::put16(&mut node.raw, I_LINKS, (links + 1) as u16);
        set_time(&mut node.raw, I_CTIME, I_CTIME_EXTRA, s, n);
        if links == 0 {
            // Back from the orphans (`O_TMPFILE` linked in).
            le::put32(&mut node.raw, I_DTIME, 0);
        }
        node.dirty = true;
        self.unorphan(i)?;
        let p = self.node(d)?;
        set_time(&mut p.raw, I_MTIME, I_MTIME_EXTRA, s, n);
        set_time(&mut p.raw, I_CTIME, I_CTIME_EXTRA, s, n);
        p.dirty = true;
        Ok(())
    }

    /// Remove `name` from `dir`: a file, or an empty directory.
    pub fn unlink(&mut self, dir: u64, name: &(impl AsRef<[u8]> + ?Sized)) -> Result<()> {
        let name = name.as_ref();
        if name == b"." {
            return Err(Error::Invalid);
        }
        if name == b".." {
            return Err(Error::NotEmpty);
        }
        let name = self.check_name(dir, name)?;
        let d = self.ino32(dir)?;
        self.write_check()?;
        if self.kind_of(d)? != FileKind::Dir {
            return Err(Error::NotDir);
        }
        let f = self.dir_find(d, name)?.ok_or(Error::NotFound)?;
        let kind = self.kind_of(f.ino)?;
        if kind == FileKind::Dir && !self.dir_is_empty(f.ino)? {
            return Err(Error::NotEmpty);
        }
        self.dir_remove(d, name)?;
        let (s, n) = self.now();
        if kind == FileKind::Dir {
            self.drop_dir_link(d)?;
            self.drop_link(f.ino, true)?;
        } else {
            self.drop_link(f.ino, false)?;
        }
        let p = self.node(d)?;
        set_time(&mut p.raw, I_MTIME, I_MTIME_EXTRA, s, n);
        set_time(&mut p.raw, I_CTIME, I_CTIME_EXTRA, s, n);
        p.dirty = true;
        Ok(())
    }

    /// `dir` loses a subdirectory's `..`.
    fn drop_dir_link(&mut self, dir: u32) -> Result<()> {
        let p = self.node(dir)?;
        let links = le::u16(&p.raw, I_LINKS);
        // 1 is "too many to count" (`dir_nlink`).
        if links > 2 {
            le::put16(&mut p.raw, I_LINKS, links - 1);
            p.dirty = true;
        }
        Ok(())
    }

    /// `ino` loses a name; with none left, and not open, it goes.
    fn drop_link(&mut self, ino: u32, dir: bool) -> Result<()> {
        let (s, n) = self.now();
        let node = self.node(ino)?;
        let links = le::u16(&node.raw, I_LINKS);
        let left = if dir { 0 } else { links.saturating_sub(1) };
        le::put16(&mut node.raw, I_LINKS, left);
        set_time(&mut node.raw, I_CTIME, I_CTIME_EXTRA, s, n);
        node.dirty = true;
        if left == 0 {
            if self.open.contains(&ino) {
                self.orphan(ino)?;
            } else {
                self.evict(ino)?;
            }
        }
        Ok(())
    }

    /// The caller holds `ino` open (`true`), or no longer (`false`): an
    /// inode that lost its last name while open goes when it is let go.
    pub fn set_open(&mut self, ino: u64, open: bool) -> Result<()> {
        let i = self.ino32(ino)?;
        if open {
            self.open.insert(i);
            return Ok(());
        }
        if self.open.remove(&i) && self.orphans.contains(&i) && !self.read_only {
            let links = le::u16(&self.node(i)?.raw, I_LINKS);
            if links == 0 {
                self.unorphan(i)?;
                self.evict(i)?;
            }
        }
        Ok(())
    }

    /// Put `ino` on the orphan list (`s_last_orphan`, chained through
    /// `i_dtime`), so that `e2fsck` or the next mount frees it if this one
    /// does not.
    fn orphan(&mut self, ino: u32) -> Result<()> {
        if !self.orphans.insert(ino) {
            return Ok(());
        }
        let head = le::u32(&self.sb, S_LAST_ORPHAN);
        let node = self.node(ino)?;
        le::put32(&mut node.raw, I_DTIME, head);
        node.dirty = true;
        le::put32(&mut self.sb, S_LAST_ORPHAN, ino);
        Ok(())
    }

    fn unorphan(&mut self, ino: u32) -> Result<()> {
        if !self.orphans.remove(&ino) {
            return Ok(());
        }
        // Unlink it from the chain.
        let next = le::u32(&self.node(ino)?.raw, I_DTIME);
        let head = le::u32(&self.sb, S_LAST_ORPHAN);
        if head == ino {
            le::put32(&mut self.sb, S_LAST_ORPHAN, next);
        } else {
            let mut cur = head;
            let mut seen = BTreeSet::new();
            while cur != 0 && seen.insert(cur) {
                let after = le::u32(&self.node(cur)?.raw, I_DTIME);
                if after == ino {
                    let n = self.node(cur)?;
                    le::put32(&mut n.raw, I_DTIME, next);
                    n.dirty = true;
                    break;
                }
                cur = after;
            }
        }
        let node = self.node(ino)?;
        le::put32(&mut node.raw, I_DTIME, 0);
        node.dirty = true;
        Ok(())
    }

    /// Free inode `ino` and all it holds.
    pub(crate) fn evict(&mut self, ino: u32) -> Result<()> {
        let kind = self.kind_of(ino)?;
        let bs = self.bs;
        let raw = self.node(ino)?.raw.clone();
        let mapped = !(kind == FileKind::Symlink && is_fast_symlink(&raw, bs))
            && !matches!(
                kind,
                FileKind::CharDevice | FileKind::BlockDevice | FileKind::Fifo | FileKind::Socket
            );
        if mapped {
            let freed = self.map(ino)?.remove(0, 1 << 32);
            for (p, n) in freed {
                self.free_blocks(p, n)?;
            }
            let m = self.map(ino)?;
            let tree = core::mem::take(&mut m.tree);
            let meta = m.indirect.take().unwrap_or_default();
            m.dirty = false;
            m.accounted = 0;
            for b in tree.into_iter().chain(meta) {
                self.free_blocks(b, 1)?;
            }
        }
        let acl =
            le::u32(&raw, I_FILE_ACL_LO) as u64 | (le::u16(&raw, I_FILE_ACL_HIGH) as u64) << 32;
        if acl != 0 {
            self.xattr_release(ino, acl)?;
        }
        let held = raw_blocks(&self.node(ino)?.raw) * 512;
        self.quota_space(ino, -(held as i64))?;
        self.quota_inode(ino, -1)?;
        let (s, _) = self.now();
        let node = self.node(ino)?;
        let raw = &mut node.raw;
        le::put16(raw, I_LINKS, 0);
        le::put32(raw, I_DTIME, s as u32);
        set_inode_size(raw, 0);
        le::put32(raw, I_BLOCKS_LO, 0);
        le::put16(raw, I_BLOCKS_HIGH, 0);
        if mapped && le::u32(raw, I_FLAGS) & FL_EXTENTS != 0 {
            raw[I_BLOCK..I_BLOCK + I_BLOCK_LEN].fill(0);
            le::put16(raw, I_BLOCK, EXT_MAGIC);
            le::put16(raw, I_BLOCK + 4, 4);
        }
        node.dirty = true;
        node.map = None;
        self.store_inode(ino)?;
        self.nodes.remove(&ino);
        self.free_inode_bit(ino, kind == FileKind::Dir)
    }

    /// `EXDEV` for `ino` going into `dir`, which hands its project down
    /// (`PROJINHERIT`) and has another one: project quota stays exact.
    fn project_barrier(&mut self, dir: u32, ino: u32) -> Result<()> {
        let proj = |raw: &[u8]| {
            if has_extra(raw, I_PROJID + 4) {
                le::u32(raw, I_PROJID)
            } else {
                0
            }
        };
        let draw = &self.node(dir)?.raw;
        if le::u32(draw, I_FLAGS) & FL_PROJINHERIT == 0 {
            return Ok(());
        }
        let dp = proj(draw);
        if dp != proj(&self.node(ino)?.raw) {
            return Err(Error::CrossDevice);
        }
        Ok(())
    }

    /// Whether `ino` is `dir` or under it.
    fn is_under(&mut self, mut ino: u32, dir: u32) -> Result<bool> {
        let mut seen = BTreeSet::new();
        loop {
            if ino == dir {
                return Ok(true);
            }
            if ino == ROOT_INO || !seen.insert(ino) {
                return Ok(false);
            }
            ino = self.parent(ino as u64)? as u32;
        }
    }

    /// `rename(2)`: `name` in `from` becomes `to_name` in `to`, replacing
    /// what was there.
    pub fn rename(
        &mut self,
        from: u64,
        name: &(impl AsRef<[u8]> + ?Sized),
        to: u64,
        to_name: &(impl AsRef<[u8]> + ?Sized),
    ) -> Result<()> {
        let name = self.check_name(from, name.as_ref())?;
        let to_name = self.check_name(to, to_name.as_ref())?;
        let (fd, td) = (self.ino32(from)?, self.ino32(to)?);
        self.write_check()?;
        if self.kind_of(fd)? != FileKind::Dir || self.kind_of(td)? != FileKind::Dir {
            return Err(Error::NotDir);
        }
        let src = self.dir_find(fd, name)?.ok_or(Error::NotFound)?;
        self.project_barrier(td, src.ino)?;
        let kind = self.kind_of(src.ino)?;
        let is_dir = kind == FileKind::Dir;
        if is_dir && fd != td && self.is_under(td, src.ino)? {
            return Err(Error::Invalid);
        }
        let dst = self.dir_find(td, to_name)?;
        if let Some(d) = dst {
            if d.ino == src.ino {
                return Ok(());
            }
            let dkind = self.kind_of(d.ino)?;
            match (is_dir, dkind == FileKind::Dir) {
                (true, false) => return Err(Error::NotDir),
                (false, true) => return Err(Error::IsDir),
                (true, true) if !self.dir_is_empty(d.ino)? => return Err(Error::NotEmpty),
                _ => {}
            }
        } else if is_dir && fd != td {
            let links = le::u16(&self.node(td)?.raw, I_LINKS) as u32;
            if links >= LINK_MAX && self.ro_compat() & RO_COMPAT_DIR_NLINK == 0 {
                return Err(Error::TooManyLinks);
            }
        }
        let (s, n) = self.now();
        match dst {
            Some(d) => {
                self.dir_retarget(td, to_name, src.ino, kind.dirent_type())?;
                let ddir = self.kind_of(d.ino)? == FileKind::Dir;
                if ddir {
                    self.drop_dir_link(td)?;
                }
                self.drop_link(d.ino, ddir)?;
            }
            None => self.dir_add(td, to_name, src.ino, kind.dirent_type())?,
        }
        self.dir_remove(fd, name)?;
        if is_dir && fd != td {
            self.dir_retarget(src.ino, b"..", td, 2)?;
            self.drop_dir_link(fd)?;
            let p = self.node(td)?;
            let links = le::u16(&p.raw, I_LINKS) as u32;
            if links != 1 {
                let links = if links + 1 >= LINK_MAX { 1 } else { links + 1 };
                le::put16(&mut p.raw, I_LINKS, links as u16);
            }
            p.dirty = true;
        }
        let node = self.node(src.ino)?;
        set_time(&mut node.raw, I_CTIME, I_CTIME_EXTRA, s, n);
        node.dirty = true;
        for d in [fd, td] {
            let p = self.node(d)?;
            set_time(&mut p.raw, I_MTIME, I_MTIME_EXTRA, s, n);
            set_time(&mut p.raw, I_CTIME, I_CTIME_EXTRA, s, n);
            p.dirty = true;
        }
        Ok(())
    }

    /// `renameat2(RENAME_EXCHANGE)`: the two names swap what they name.
    pub fn exchange(
        &mut self,
        a_dir: u64,
        a: &(impl AsRef<[u8]> + ?Sized),
        b_dir: u64,
        b: &(impl AsRef<[u8]> + ?Sized),
    ) -> Result<()> {
        let a = self.check_name(a_dir, a.as_ref())?;
        let b = self.check_name(b_dir, b.as_ref())?;
        let (ad, bd) = (self.ino32(a_dir)?, self.ino32(b_dir)?);
        self.write_check()?;
        let fa = self.dir_find(ad, a)?.ok_or(Error::NotFound)?;
        let fb = self.dir_find(bd, b)?.ok_or(Error::NotFound)?;
        self.project_barrier(bd, fa.ino)?;
        self.project_barrier(ad, fb.ino)?;
        if fa.ino == fb.ino {
            return Ok(());
        }
        let ka = self.kind_of(fa.ino)?;
        let kb = self.kind_of(fb.ino)?;
        if ad != bd {
            if ka == FileKind::Dir && self.is_under(bd, fa.ino)? {
                return Err(Error::Invalid);
            }
            if kb == FileKind::Dir && self.is_under(ad, fb.ino)? {
                return Err(Error::Invalid);
            }
        }
        self.dir_retarget(ad, a, fb.ino, kb.dirent_type())?;
        self.dir_retarget(bd, b, fa.ino, ka.dirent_type())?;
        if ad != bd {
            if ka == FileKind::Dir {
                self.dir_retarget(fa.ino, b"..", bd, 2)?;
            }
            if kb == FileKind::Dir {
                self.dir_retarget(fb.ino, b"..", ad, 2)?;
            }
            let delta = (ka == FileKind::Dir) as i32 - (kb == FileKind::Dir) as i32;
            for (d, k) in [(ad, -delta), (bd, delta)] {
                let p = self.node(d)?;
                let links = le::u16(&p.raw, I_LINKS) as i32;
                if links > 1 {
                    le::put16(&mut p.raw, I_LINKS, (links + k).max(2) as u16);
                    p.dirty = true;
                }
            }
        }
        let (s, n) = self.now();
        for i in [fa.ino, fb.ino, ad, bd] {
            let p = self.node(i)?;
            set_time(&mut p.raw, I_CTIME, I_CTIME_EXTRA, s, n);
            if i == ad || i == bd {
                set_time(&mut p.raw, I_MTIME, I_MTIME_EXTRA, s, n);
            }
            p.dirty = true;
        }
        Ok(())
    }

    /// Each that is given: permissions (the type bits stay), owner, group,
    /// access and modification times. The change time is now.
    pub fn set_attr(
        &mut self,
        ino: u64,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        atime: Option<(i64, u32)>,
        mtime: Option<(i64, u32)>,
    ) -> Result<()> {
        let i = self.ino32(ino)?;
        self.write_check()?;
        {
            let raw = &self.node(i)?.raw;
            let (ou, og) = (uid_of(raw), gid_of(raw));
            let prj = if has_extra(raw, I_PROJID + 4) {
                le::u32(raw, I_PROJID)
            } else {
                0
            };
            let (nu, ng) = (uid.unwrap_or(ou), gid.unwrap_or(og));
            if (nu, ng) != (ou, og) {
                self.quota_transfer(i, [nu, ng, prj])?;
            }
        }
        let (s, n) = self.now();
        let node = self.node(i)?;
        let raw = &mut node.raw;
        if let Some(m) = mode {
            let old = le::u16(raw, I_MODE) as u32;
            le::put16(raw, I_MODE, ((old & S_IFMT) | (m & 0o7777)) as u16);
        }
        if let Some(u) = uid {
            set_uid(raw, u);
        }
        if let Some(g) = gid {
            set_gid(raw, g);
        }
        if let Some((ts, tn)) = atime {
            set_time(raw, I_ATIME, I_ATIME_EXTRA, ts, tn);
        }
        if let Some((ts, tn)) = mtime {
            set_time(raw, I_MTIME, I_MTIME_EXTRA, ts, tn);
        }
        set_time(raw, I_CTIME, I_CTIME_EXTRA, s, n);
        node.dirty = true;
        Ok(())
    }

    /// The access time only (a read), the change time staying.
    pub fn touch_atime(&mut self, ino: u64, t: (i64, u32)) -> Result<()> {
        let i = self.ino32(ino)?;
        self.write_check()?;
        let node = self.node(i)?;
        set_time(&mut node.raw, I_ATIME, I_ATIME_EXTRA, t.0, t.1);
        node.dirty = true;
        Ok(())
    }

    /// The inode's flags (`i_flags`).
    pub fn inode_flags(&mut self, ino: u64) -> Result<u32> {
        let i = self.ino32(ino)?;
        Ok(le::u32(&self.node(i)?.raw, I_FLAGS))
    }

    pub fn set_inode_flags(&mut self, ino: u64, flags: u32) -> Result<()> {
        let i = self.ino32(ino)?;
        self.write_check()?;
        let (s, n) = self.now();
        let node = self.node(i)?;
        le::put32(&mut node.raw, I_FLAGS, flags);
        set_time(&mut node.raw, I_CTIME, I_CTIME_EXTRA, s, n);
        node.dirty = true;
        Ok(())
    }

    /// The project of `ino`.
    pub fn set_projid(&mut self, ino: u64, projid: u32) -> Result<()> {
        let i = self.ino32(ino)?;
        self.write_check()?;
        // `ext4_ioctl_setproject`: a volume without the feature has only
        // project 0.
        if !self.has_project_feature() {
            return if projid == 0 {
                Ok(())
            } else {
                Err(Error::Unsupported("no project feature"))
            };
        }
        let node = self.node(i)?;
        if !has_extra(&node.raw, I_PROJID + 4) {
            return if projid == 0 {
                Ok(())
            } else {
                Err(Error::Unsupported("no room for a project"))
            };
        }
        let (u, g) = (uid_of(&node.raw), gid_of(&node.raw));
        if le::u32(&node.raw, I_PROJID) != projid {
            self.quota_transfer(i, [u, g, projid])?;
        }
        let node = self.node(i)?;
        le::put32(&mut node.raw, I_PROJID, projid);
        node.dirty = true;
        Ok(())
    }
}

/// An extent of a file as `FS_IOC_FIEMAP` reports it, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MappedExtent {
    pub logical: u64,
    pub physical: u64,
    pub length: u64,
    pub unwritten: bool,
}

impl Ext4 {
    /// `fallocate(2)` mode 0 or `KEEP_SIZE`: unwritten blocks where the
    /// range has none, which read as zeros until written.
    pub fn fallocate(&mut self, ino: u64, offset: u64, len: u64, keep_size: bool) -> Result<()> {
        let i = self.ino32(ino)?;
        self.write_check()?;
        if self.kind_of(i)? != FileKind::Regular {
            return Err(Error::Invalid);
        }
        let end = offset.checked_add(len).ok_or(Error::FileTooBig)?;
        if end > self.max_file_size() {
            return Err(Error::FileTooBig);
        }
        // Indirect blocks have no unwritten state: the blocks are zeroed
        // on the disk instead, and none may lie past the end of the file.
        let indirect = self.maps_indirect(i)?;
        if indirect && keep_size && end > inode_size(&self.node(i)?.raw) {
            return Err(Error::Unsupported("preallocation past EOF without extents"));
        }
        let bs = self.bs as u64;
        let (first, last) = (offset / bs, end.div_ceil(bs));
        let mut lblk = first;
        let mut failed = None;
        while lblk < last {
            match self.map(i)?.lookup(lblk) {
                Mapping::Mapped { len, .. } => lblk += len as u64,
                Mapping::Hole { len } => {
                    let want = len
                        .min(last - lblk)
                        .min(crate::extent::MAX_UNWRITTEN as u64)
                        as u32;
                    let goal = match self.map(i)?.goal(lblk) {
                        Some(g) => g,
                        None => self.data_goal(i),
                    };
                    let want = match self.quota_room(i, want as u64) {
                        Ok(w) => w as u32,
                        Err(e) => {
                            failed = Some(e);
                            break;
                        }
                    };
                    let (p, got) = match self.alloc_blocks(goal, want) {
                        Ok(x) => x,
                        Err(e) => {
                            failed = Some(e);
                            break;
                        }
                    };
                    // Blocks freed by something else may hold its bytes:
                    // unwritten, they are never read.
                    if indirect {
                        let zeros = vec![0u8; bs as usize * 64];
                        let mut k = 0u64;
                        while k < got as u64 {
                            let n = (got as u64 - k).min(64);
                            self.dev
                                .write_at((p + k) * bs, &zeros[..(n * bs) as usize])?;
                            k += n;
                        }
                    }
                    if let Err(e) = self.map_insert(i, lblk, p, got, !indirect) {
                        failed = Some(e);
                        break;
                    }
                    self.add_blocks(i, got as i64)?;
                    lblk += got as u64;
                }
            }
        }
        self.account_tree(i)?;
        let (s, n) = self.now();
        let node = self.node(i)?;
        let grown = (end.min(lblk * bs)).max(offset);
        if !keep_size && grown > inode_size(&node.raw) {
            set_inode_size(&mut node.raw, grown);
        }
        set_time(&mut node.raw, I_CTIME, I_CTIME_EXTRA, s, n);
        if !keep_size {
            set_time(&mut node.raw, I_MTIME, I_MTIME_EXTRA, s, n);
        }
        node.dirty = true;
        match failed {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// `FALLOC_FL_PUNCH_HOLE`: the blocks wholly inside the range are
    /// given back, the bytes of the others zeroed.
    pub fn punch_hole(&mut self, ino: u64, offset: u64, len: u64) -> Result<()> {
        let i = self.ino32(ino)?;
        self.write_check()?;
        if self.kind_of(i)? != FileKind::Regular {
            return Err(Error::Invalid);
        }
        let size = inode_size(&self.node(i)?.raw);
        let bs = self.bs as u64;
        let end = offset.saturating_add(len);
        let (s0, e0) = (offset.div_ceil(bs), end / bs);
        // The edges: zeros over what is written there (for an encrypted
        // file, its caller's, through `zero_crypt`).
        let _ = size;
        let raw = !self.encrypted32(i)?;
        let zero = |fs: &mut Self, from: u64, to: u64| -> Result<()> {
            if from >= to || !raw {
                return Ok(());
            }
            if let Mapping::Mapped {
                pblk,
                unwritten: false,
                ..
            } = fs.map(i)?.lookup(from / bs)
            {
                let z = vec![0u8; (to - from) as usize];
                fs.dev.write_at(pblk * bs + from % bs, &z)?;
            }
            Ok(())
        };
        if s0 > e0 {
            // Inside one block.
            zero(self, offset, end)?;
        } else {
            zero(self, offset, (s0 * bs).min(end))?;
            if !end.is_multiple_of(bs) {
                zero(self, e0 * bs, end)?;
            }
            let freed = self.map(i)?.remove(s0, e0);
            let mut total = 0;
            for (p, n) in freed {
                self.free_blocks(p, n)?;
                total += n;
            }
            self.add_blocks(i, -(total as i64))?;
            self.account_tree(i)?;
        }
        let (s, n) = self.now();
        let node = self.node(i)?;
        set_time(&mut node.raw, I_MTIME, I_MTIME_EXTRA, s, n);
        set_time(&mut node.raw, I_CTIME, I_CTIME_EXTRA, s, n);
        node.dirty = true;
        Ok(())
    }

    /// `FALLOC_FL_ZERO_RANGE`: zeros, the whole blocks of the range made
    /// unwritten (allocated where they were not).
    pub fn zero_range(&mut self, ino: u64, offset: u64, len: u64, keep_size: bool) -> Result<()> {
        let i = self.ino32(ino)?;
        if self.maps_indirect(i)? {
            // No unwritten blocks: a hole, filled again with zeroed ones.
            self.punch_hole(ino, offset, len)?;
            return self.fallocate(ino, offset, len, keep_size);
        }
        let bs = self.bs as u64;
        let end = offset.saturating_add(len);
        let (s0, e0) = (offset.div_ceil(bs), end / bs);
        if s0 >= e0 {
            self.punch_hole(ino, offset, len)?;
        } else {
            self.punch_hole(ino, offset, s0 * bs - offset)?;
            self.punch_hole(ino, e0 * bs, end - e0 * bs)?;
            // Whole blocks: unwritten, so they read as zeros.
            self.map(i)?.set_written(s0, e0, false);
        }
        self.fallocate(ino, offset, len, keep_size)
    }

    /// `lseek(SEEK_DATA)` (`data`) or `SEEK_HOLE` from `offset`: where it
    /// lands, `None` past the end. Unwritten blocks are holes, as ext4
    /// says them.
    pub fn seek_data_hole(&mut self, ino: u64, data: bool, offset: u64) -> Result<Option<u64>> {
        let i = self.ino32(ino)?;
        let size = inode_size(&self.node(i)?.raw);
        if offset >= size {
            return Ok(None);
        }
        let bs = self.bs as u64;
        let mut pos = offset;
        while pos < size {
            let m = self.map(i)?.lookup(pos / bs);
            let (is_data, run) = match m {
                Mapping::Mapped { len, unwritten, .. } => (!unwritten, len as u64),
                Mapping::Hole { len } => (false, len),
            };
            if is_data == data {
                return Ok(Some(pos));
            }
            pos = (pos / bs + run) * bs;
        }
        Ok(if data { None } else { Some(size) })
    }

    /// The extents of `[start, end)` (bytes) of file `ino`.
    pub fn file_extents(&mut self, ino: u64, start: u64, end: u64) -> Result<Vec<MappedExtent>> {
        let i = self.ino32(ino)?;
        let bs = self.bs as u64;
        let m = self.map(i)?;
        Ok(m.list
            .iter()
            .filter(|e| e.lblk as u64 * bs < end && start < e.end() * bs)
            .map(|e| MappedExtent {
                logical: e.lblk as u64 * bs,
                physical: e.pblk * bs,
                length: e.len as u64 * bs,
                unwritten: e.unwritten,
            })
            .collect())
    }

    /// Whether `ino` has no name left but is kept for an open file.
    pub fn is_orphan(&self, ino: u64) -> bool {
        u32::try_from(ino).is_ok_and(|i| self.orphans.contains(&i))
    }

    /// The orphans a mount that ended without freeing them left: freed
    /// now, or cut to their size (a truncate that did not finish).
    pub(crate) fn process_orphans(&mut self) -> Result<()> {
        let mut ino = le::u32(&self.sb, S_LAST_ORPHAN);
        let mut seen = BTreeSet::new();
        if ino == 0 {
            return Ok(());
        }
        self.write_check()?;
        let first = if le::u32(&self.sb, S_REV_LEVEL) == 0 {
            11
        } else {
            le::u32(&self.sb, S_FIRST_INO)
        };
        let max = le::u32(&self.sb, S_INODES_COUNT);
        while ino != 0 && seen.insert(ino) {
            // `ext4_orphan_get`: a number no orphan can have (a reserved
            // inode, past the last) ends the list, which is dropped; the
            // volume still mounts (ext4/038).
            if ino < first || ino > max {
                log::warn!("ext4: bad orphan inode {ino}: list dropped");
                break;
            }
            let next = le::u32(&self.node(ino)?.raw, I_DTIME);
            let links = le::u16(&self.node(ino)?.raw, I_LINKS);
            le::put32(&mut self.node(ino)?.raw, I_DTIME, 0);
            self.node(ino)?.dirty = true;
            if links == 0 {
                self.evict(ino)?;
            } else if self.kind_of(ino)? == FileKind::Regular {
                let size = inode_size(&self.node(ino)?.raw);
                self.cut_blocks(ino, size)?;
            }
            ino = next;
        }
        le::put32(&mut self.sb, S_LAST_ORPHAN, 0);
        Ok(())
    }
}
