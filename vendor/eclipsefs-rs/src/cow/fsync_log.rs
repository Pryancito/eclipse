//! The fsync log: `fsync` of one file without committing the transaction,
//! as btrfs's tree-log or ext4's fast commits do.
//!
//! A commit writes every tree node the transaction changed and goes through
//! the journal, with three device flushes; `fsync` of a file that only had
//! its data or attributes changed needs much less. It writes one record to
//! the log area with what changed in that file since the last commit or
//! record (its inode item, and the extents of the file ranges that were
//! rewritten, with the CRC32C of every data block), and flushes once.
//!
//! ```text
//! record header (one block)
//! 0   "EFSL"            4   version             8   filesystem uuid [16]
//! 24  base generation   32  sequence number     40  payload blocks
//! 44  flags             48  payload bytes       56  CRC32C of the payload
//! 60  CRC32C of bytes 0..60
//! payload (the blocks after the header)
//!     subvolume u64, inode u64, inode item (len u32 + bytes), then tagged
//!     entries: 1 = range (first, end file block), 2 = extent (file block,
//!     disk block, blocks, prealloc u8, with sums u8, then a u32 CRC32C per
//!     block when with sums), 0 = end.
//! ```
//!
//! A record only counts on top of the committed state it was written
//! against (base generation) and in sequence. At mount the valid records
//! are read in order, each checked against its own CRC and the CRC32C of
//! every data block it points at: a record torn by a power cut fails one of
//! them and ends the log, so data and record need not be flushed apart. The
//! surviving records are merged per inode (the later one wins on each file
//! block), their blocks are claimed, the ranges are unmapped and remapped as
//! a write would, the inode items put back, and the result is committed.
//!
//! What may go to the log, and what keeps it safe:
//! - Only regular files whose changes since the last commit are their
//!   attributes and extents set up by writes, truncates and `fallocate`
//!   ([`CowFs::map`]/[`CowFs::unmap`]), with blocks this transaction
//!   allocated and nobody else shares. Anything else (a new inode, a name
//!   change, xattrs, flags, inline data, compression, reflinks...) marks the
//!   inode "full": its `fsync` commits. Directories always commit.
//! - Blocks a record points at stop being "fresh": they are never rewritten
//!   in place afterwards and a free only takes effect at commit, so their
//!   contents stay what the record's checksums describe until the next
//!   commit makes the log obsolete.
//! - The log area is a preallocated extent owned by the root tree (object
//!   [`LOG_TREE`]): fsck, the bitmap rebuild and relocation see it as any
//!   other owned block run. Resizing and balancing drop it first; the next
//!   `fsync` makes a new one.

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use super::{CowFs, BS, EXTENT_BATCH};
use crate::btree::{Key, Space};
use crate::cowfmt::*;
use crate::crc::{crc32c, crc32c_update};
use crate::device::BlockDevice;
use crate::format::{le32, le64, put32, put64, FileKind, GROUP_BLOCKS};
use crate::space::RangeSet;
use crate::volume::ChunkKind;
use crate::{Error, Result};

const LOG_MAGIC: u32 = u32::from_le_bytes(*b"EFSL");
const LOG_VERSION: u32 = 1;
const HDR_CRC: usize = 60;
/// The record holds blocks without checksums (no-COW files): data was
/// flushed before the header was written.
const FLAG_UNSUMMED: u32 = 1;

const TAG_END: u8 = 0;
const TAG_RANGE: u8 = 1;
const TAG_EXTENT: u8 = 2;

/// Blocks of the log area a filesystem of `total` blocks gets.
pub(super) fn area_blocks(total: u64) -> u64 {
    (total / 256).clamp(64, 4096)
}

/// What changed in one inode since the last commit or log record.
#[derive(Debug, Default)]
pub(crate) struct InoLog {
    /// File blocks whose mapping changed.
    ranges: RangeSet,
    /// Anything changed (attributes or extents) not yet in a record.
    dirty: bool,
    /// A change the log cannot carry: `fsync` commits.
    full: bool,
}

/// The open transaction's view of the fsync log.
#[derive(Debug, Default)]
pub(crate) struct LogState {
    inodes: BTreeMap<(u64, u64), InoLog>,
    /// Blocks of the area the records of this transaction take.
    pos: u64,
    seq: u64,
    /// Data blocks the records point at (no longer fresh).
    blocks: RangeSet,
    /// Inside [`CowFs::map`]/[`CowFs::unmap`]: their extent item changes
    /// are tracked by range.
    pub(super) in_extents: bool,
    /// No records until the next commit (a change the log cannot follow).
    off: bool,
    /// Records written since mount (statistics).
    pub(super) records: u64,
}

/// A record's extent as the log stores it.
#[derive(Debug, Clone)]
struct LogExt {
    pblk: u64,
    blocks: u64,
    prealloc: bool,
    sums: Option<Vec<u32>>,
}

/// One inode's surviving records, merged.
#[derive(Debug, Default)]
struct Replay {
    item: Vec<u8>,
    touched: RangeSet,
    exts: BTreeMap<u64, LogExt>,
}

impl Replay {
    /// Forget the mapping of file blocks `s..e`.
    fn cut(&mut self, s: u64, e: u64) {
        let hit: Vec<u64> = self
            .exts
            .range(..e)
            .filter(|(&l, x)| l + x.blocks > s)
            .map(|(&l, _)| l)
            .collect();
        for l in hit {
            let x = self.exts.remove(&l).unwrap();
            let end = l + x.blocks;
            let piece = |from: u64, to: u64| LogExt {
                pblk: x.pblk + (from - l),
                blocks: to - from,
                prealloc: x.prealloc,
                sums: x
                    .sums
                    .as_ref()
                    .map(|v| v[(from - l) as usize..(to - l) as usize].to_vec()),
            };
            if l < s {
                self.exts.insert(l, piece(l, s));
            }
            if end > e {
                self.exts.insert(e, piece(e, end));
            }
        }
    }
}

/// Writes a payload block by block, with its running CRC.
struct LogWriter {
    raw: Arc<dyn BlockDevice>,
    next: u64,
    end: u64,
    buf: Vec<u8>,
    len: u64,
    crc: u32,
}

impl LogWriter {
    fn put(&mut self, mut b: &[u8]) -> Result<bool> {
        while !b.is_empty() {
            let used = self.buf.len();
            let n = b.len().min(BS as usize - used);
            self.buf.extend_from_slice(&b[..n]);
            b = &b[n..];
            if self.buf.len() == BS as usize && !self.emit()? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn emit(&mut self) -> Result<bool> {
        if self.next >= self.end {
            return Ok(false);
        }
        self.crc = crc32c_update(self.crc, &self.buf);
        self.len += self.buf.len() as u64;
        self.buf.resize(BS as usize, 0);
        self.raw.write_at(self.next * BS, &self.buf)?;
        self.next += 1;
        self.buf.clear();
        Ok(true)
    }

    /// Write what is left of the last block, if anything. The CRC covers
    /// what was put, not the padding.
    fn finish(&mut self) -> Result<bool> {
        Ok(self.buf.is_empty() || self.emit()?)
    }
}

/// Reads a payload back.
struct LogReader {
    raw: Arc<dyn BlockDevice>,
    next: u64,
    end: u64,
    left: u64,
    buf: Vec<u8>,
    at: usize,
}

impl LogReader {
    fn take(&mut self, out: &mut [u8]) -> Result<()> {
        let mut done = 0;
        while done < out.len() {
            if self.at == self.buf.len() {
                if self.next >= self.end || self.left == 0 {
                    return Err(Error::Corrupt("fsync log record"));
                }
                self.buf.resize(BS as usize, 0);
                self.raw.read_at(self.next * BS, &mut self.buf)?;
                let n = (self.left as usize).min(BS as usize);
                self.buf.truncate(n);
                self.left -= n as u64;
                self.next += 1;
                self.at = 0;
            }
            let n = (out.len() - done).min(self.buf.len() - self.at);
            out[done..done + n].copy_from_slice(&self.buf[self.at..self.at + n]);
            self.at += n;
            done += n;
        }
        Ok(())
    }

    fn u8(&mut self) -> Result<u8> {
        let mut b = [0u8; 1];
        self.take(&mut b)?;
        Ok(b[0])
    }

    fn u32(&mut self) -> Result<u32> {
        let mut b = [0u8; 4];
        self.take(&mut b)?;
        Ok(u32::from_le_bytes(b))
    }

    fn u64(&mut self) -> Result<u64> {
        let mut b = [0u8; 8];
        self.take(&mut b)?;
        Ok(u64::from_le_bytes(b))
    }
}

/// A logged range of file blocks (first, end) and the extents in it.
type LoggedRange = (u64, u64, Vec<(u64, LogExt)>);

/// A record as read: subvolume, inode, inode item, ranges with extents.
type Record = (u64, u64, Vec<u8>, Vec<LoggedRange>);

impl CowFs {
    // -----------------------------------------------------------------------
    // Tracking what changed
    // -----------------------------------------------------------------------

    fn log_entry(&mut self, ino: u64) -> &mut InoLog {
        self.log.inodes.entry((self.subvol, ino)).or_default()
    }

    /// An item of the current subvolume changed.
    pub(super) fn log_item(&mut self, key: &Key) {
        let extents = key.ty == EXTENT_DATA && self.log.in_extents;
        let e = self.log_entry(key.objectid);
        if extents {
            e.dirty = true;
        } else {
            e.full = true;
        }
    }

    /// An inode item was rewritten.
    pub(super) fn log_attr(&mut self, ino: u64) {
        self.log_entry(ino).dirty = true;
    }

    /// File blocks `from..to` of `ino` were unmapped (and maybe mapped).
    pub(super) fn log_range(&mut self, ino: u64, from: u64, to: u64) {
        let e = self.log_entry(ino);
        e.dirty = true;
        e.ranges.insert(from, to.saturating_sub(from));
    }

    /// The log cannot carry the changes of `ino`.
    pub(super) fn log_full(&mut self, ino: u64) {
        self.log_entry(ino).full = true;
    }

    /// No records until the next commit.
    pub(crate) fn log_off(&mut self) {
        self.log.off = true;
    }

    /// The transaction committed: every record is obsolete.
    pub(super) fn log_committed(&mut self) {
        let records = self.log.records;
        self.log = LogState {
            records,
            ..Default::default()
        };
    }

    /// Records written since mount.
    pub fn log_records(&self) -> u64 {
        self.log.records
    }

    // -----------------------------------------------------------------------
    // The area
    // -----------------------------------------------------------------------

    fn log_key() -> Key {
        Key::new(LOG_TREE, EXTENT_DATA, 0)
    }

    /// The end of the block address space: on a volume a chunk made in
    /// the open transaction is past `sb.total_blocks` until the commit.
    fn blocks_end(&self) -> u64 {
        self.sb.total_blocks.max(self.sp.alloc.end())
    }

    /// Where the log area is (first block, blocks), if there is one.
    pub(super) fn log_area(&mut self) -> Result<Option<(u64, u64)>> {
        match self.st.get(&self.root_tree, &Self::log_key())? {
            Some(d) => match FileExtent::decode(&d)? {
                // Inside the filesystem and off the superblock and group
                // header (FS-012): records are read and written at
                // `disk + pos`, so a wild `disk` made fsync write over block
                // 0, and an area past the end failed every mount with EIO.
                FileExtent::Prealloc { disk, blocks }
                    if blocks >= 2
                        && disk >= 2
                        && disk
                            .checked_add(blocks)
                            .is_some_and(|end| end <= self.blocks_end()) =>
                {
                    Ok(Some((disk, blocks)))
                }
                _ => Err(Error::Corrupt("fsync log area")),
            },
            None => Ok(None),
        }
    }

    /// Make a log area (in the open transaction). False if there is no
    /// room for one.
    fn make_log_area(&mut self) -> Result<bool> {
        let kind = self.vol.as_ref().map(|_| ChunkKind::Metadata);
        let mut n = area_blocks(self.sb.total_blocks);
        let at = loop {
            let room = self
                .sp
                .alloc
                .free_blocks()
                .saturating_sub(self.sp.reserve * 2);
            if n <= room {
                // On a volume, any chunk will do when no metadata one has room.
                let alloc = &mut self.sp.alloc;
                let found = alloc
                    .allocate_run_for(None, n, kind)
                    .or_else(|| kind.and_then(|_| alloc.allocate_run_for(None, n, None)));
                if let Some(at) = found {
                    break at;
                }
            }
            if n <= 16 {
                return Ok(false);
            }
            n /= 4;
        };
        self.sp.fresh.insert(at, n);
        let item = FileExtent::Prealloc {
            disk: at,
            blocks: n,
        }
        .encode();
        self.st
            .insert(&mut self.sp, &mut self.root_tree, Self::log_key(), item)?;
        Ok(true)
    }

    /// Give the log area back (in the open transaction): before anything
    /// that moves blocks around.
    pub(crate) fn drop_log_area(&mut self) -> Result<()> {
        self.log_off();
        if let Some((at, n)) = self.log_area()? {
            self.st
                .delete(&mut self.sp, &mut self.root_tree, Self::log_key())?;
            Space::decref_data(&mut self.sp, at, n)?;
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // fsync
    // -----------------------------------------------------------------------

    /// Make what was written to file `h` durable: one log record and one
    /// device flush when the log can carry its changes, a commit otherwise.
    /// `fdatasync` is the same call.
    pub fn fsync(&mut self, h: u64) -> Result<()> {
        if self.read_only {
            return Ok(());
        }
        // A record is written against the last commit and replayed on top
        // of it; after an aborted commit nothing new may be promised.
        if self.aborted {
            return Err(Error::Io);
        }
        let (sv, ino) = split(h);
        let state = match self.log.inodes.get(&(sv, ino)) {
            // Nothing since the last commit or record, both flushed.
            None => return Ok(()),
            Some(s) => (s.full, s.dirty),
        };
        let area = self.log_area()?.is_some();
        match state {
            (false, false) => return Ok(()),
            (false, true) if !self.log.off && area => {}
            _ => {
                // A commit anyway: it takes a log area along for the next
                // ones if there is none.
                if !area && !self.log.off && !self.make_log_area()? {
                    self.log_off();
                }
                // The new area is a whole change: a commit the disk refuses
                // leaves the transaction open, not aborted (see `guard`).
                self.settled = self.st.mods;
                return self.sync();
            }
        }
        let cur = self.subvol;
        let r = self.write_record(sv, ino);
        self.enter(cur)?;
        match r {
            Ok(true) => Ok(()),
            Ok(false) => self.sync(),
            Err(e) => {
                // The record is not valid; nothing refers to it yet.
                warn!("eclipsefs: fsync log record failed ({:?}), committing", e);
                self.sync()
            }
        }
    }

    /// Write the record of `(sv, ino)`. False when it does not fit or the
    /// inode turns out not to be one the log can carry.
    fn write_record(&mut self, sv: u64, ino: u64) -> Result<bool> {
        self.enter(sv)?;
        let inode = self.inode(ino)?;
        if inode.kind() != FileKind::Regular {
            return Ok(false);
        }
        // A chunk made since the last commit is not in the chunk map on
        // disk, so data in it is nowhere after a power cut.
        if self.sp.chunks_dirty {
            return Ok(false);
        }
        // fsync saw the area and the inode's changes.
        let (area, area_n) = self.log_area()?.ok_or(Error::Corrupt("fsync log area"))?;
        let ranges = self.log.inodes[&(sv, ino)].ranges.clone();
        let start = area + self.log.pos;
        if self.log.pos + 2 > area_n {
            return Ok(false);
        }
        // Payload first, so a record is never seen before it is whole.
        let mut taken = RangeSet::default();
        let mut unsummed = false;
        let mut w = LogWriter {
            raw: self.raw.clone(),
            next: start + 1,
            end: area + area_n,
            buf: Vec::with_capacity(BS as usize),
            len: 0,
            crc: 0,
        };
        let mut head = Vec::with_capacity(20 + INODE_ITEM_SIZE);
        head.extend_from_slice(&sv.to_le_bytes());
        head.extend_from_slice(&ino.to_le_bytes());
        let item = inode.encode();
        head.extend_from_slice(&(item.len() as u32).to_le_bytes());
        head.extend_from_slice(&item);
        // Less than a block: it cannot reach the end of the area.
        let fits = w.put(&head)?;
        debug_assert!(fits);
        for (s, l) in ranges.iter() {
            let e = s.saturating_add(l);
            let mut tag = vec![TAG_RANGE];
            tag.extend_from_slice(&s.to_le_bytes());
            tag.extend_from_slice(&e.to_le_bytes());
            if !w.put(&tag)? {
                return Ok(false);
            }
            let mut cur = s;
            while cur < e {
                let batch = self.extents_upto(ino, cur, e, EXTENT_BATCH)?;
                let Some(last) = batch.last() else {
                    break;
                };
                cur = last.lblk + last.blocks;
                for x in batch {
                    if x.z.is_some() {
                        return Ok(false);
                    }
                    let from = x.lblk.max(s);
                    let to = (x.lblk + x.blocks).min(e);
                    let p = x.pblk + (from - x.lblk);
                    let n = to - from;
                    let private = (p..p + n).all(|b| self.sp.refs.get(b) == 1);
                    let ours = self.sp.fresh.covers(p, n) || self.log.blocks.covers(p, n);
                    if !private || !ours {
                        return Ok(false);
                    }
                    let mut b = Vec::with_capacity(34 + 4 * n as usize);
                    b.push(TAG_EXTENT);
                    b.extend_from_slice(&from.to_le_bytes());
                    b.extend_from_slice(&p.to_le_bytes());
                    b.extend_from_slice(&n.to_le_bytes());
                    b.push(x.prealloc as u8);
                    let mut sums = Vec::new();
                    if !x.prealloc {
                        for blk in p..p + n {
                            match self.sp.csums.get(&blk) {
                                Some(Some(c)) => sums.extend_from_slice(&c.to_le_bytes()),
                                Some(None) => {
                                    unsummed = true;
                                    sums.clear();
                                    break;
                                }
                                None => return Ok(false),
                            }
                        }
                    }
                    b.push(!sums.is_empty() as u8);
                    b.extend_from_slice(&sums);
                    if !w.put(&b)? {
                        return Ok(false);
                    }
                    taken.insert(p, n);
                }
            }
        }
        if !w.put(&[TAG_END])? || !w.finish()? {
            return Ok(false);
        }
        let blocks = w.next - (start + 1);
        let mut hdr = vec![0u8; BS as usize];
        put32(&mut hdr, 0, LOG_MAGIC);
        put32(&mut hdr, 4, LOG_VERSION);
        hdr[8..24].copy_from_slice(&self.sb.uuid);
        put64(&mut hdr, 24, self.sb.generation);
        put64(&mut hdr, 32, self.log.seq);
        put32(&mut hdr, 40, blocks as u32);
        put32(&mut hdr, 44, if unsummed { FLAG_UNSUMMED } else { 0 });
        put64(&mut hdr, 48, w.len);
        put32(&mut hdr, 56, w.crc);
        let c = crc32c(&hdr[..HDR_CRC]);
        put32(&mut hdr, HDR_CRC, c);
        if unsummed {
            // Data without checksums cannot prove itself at replay.
            self.raw.sync()?;
        }
        self.raw.write_at(start * BS, &hdr)?;
        self.raw.sync()?;
        self.log.pos += 1 + blocks;
        self.log.seq += 1;
        self.log.records += 1;
        for (s, l) in taken.iter() {
            self.sp.fresh.remove(s, l);
            self.log.blocks.insert(s, l);
        }
        if let Some(st) = self.log.inodes.get_mut(&(sv, ino)) {
            st.ranges.clear();
            st.dirty = false;
        }
        Ok(true)
    }

    // -----------------------------------------------------------------------
    // Replay
    // -----------------------------------------------------------------------

    /// Read the record at `at` (of an area ending at `end`) if it is the
    /// valid record number `seq`: (blocks it takes, the record).
    fn read_record(&mut self, at: u64, end: u64, seq: u64) -> Result<Option<(u64, Record)>> {
        let mut hdr = vec![0u8; BS as usize];
        self.raw.read_at(at * BS, &mut hdr)?;
        if le32(&hdr, 0) != LOG_MAGIC
            || le32(&hdr, 4) != LOG_VERSION
            || hdr[8..24] != self.sb.uuid
            || le64(&hdr, 24) != self.sb.generation
            || le64(&hdr, 32) != seq
            || crc32c(&hdr[..HDR_CRC]) != le32(&hdr, HDR_CRC)
        {
            return Ok(None);
        }
        let blocks = le32(&hdr, 40) as u64;
        let len = le64(&hdr, 48);
        if at + 1 + blocks > end || len > blocks * BS || len + BS <= blocks * BS {
            return Ok(None);
        }
        // The payload as written.
        let mut crc = 0;
        let mut buf = vec![0u8; BS as usize];
        let mut left = len;
        for b in 0..blocks {
            self.raw.read_at((at + 1 + b) * BS, &mut buf)?;
            let n = (left as usize).min(BS as usize);
            crc = crc32c_update(crc, &buf[..n]);
            left -= n as u64;
        }
        if crc != le32(&hdr, 56) {
            return Ok(None);
        }
        let mut r = LogReader {
            raw: self.raw.clone(),
            next: at + 1,
            end: at + 1 + blocks,
            left: len,
            buf: Vec::new(),
            at: 0,
        };
        let sv = r.u64()?;
        let ino = r.u64()?;
        let n = r.u32()? as usize;
        if n != INODE_ITEM_SIZE {
            return Err(Error::Corrupt("fsync log inode item"));
        }
        let mut item = vec![0u8; n];
        r.take(&mut item)?;
        InodeItem::decode(&item)?;
        let mut ranges: Vec<LoggedRange> = Vec::new();
        loop {
            match r.u8()? {
                TAG_END => break,
                TAG_RANGE => {
                    let s = r.u64()?;
                    let e = r.u64()?;
                    // Block numbers of a file: a truncate logs up to
                    // `u64::MAX / BS`, nothing goes past that.
                    if s >= e || e > u64::MAX / BS {
                        return Err(Error::Corrupt("fsync log range"));
                    }
                    ranges.push((s, e, Vec::new()));
                }
                TAG_EXTENT => {
                    let lb = r.u64()?;
                    let pblk = r.u64()?;
                    let n = r.u64()?;
                    let prealloc = r.u8()? != 0;
                    let summed = r.u8()? != 0;
                    let Some((s, e, exts)) = ranges.last_mut() else {
                        return Err(Error::Corrupt("fsync log extent"));
                    };
                    if n == 0
                        || n > MAX_EXTENT_BLOCKS
                        || lb < *s
                        // `lb` is a u64 of the record: `lb + n` could wrap
                        // below the range's end (FS-002).
                        || lb.checked_add(n).is_none_or(|t| t > *e)
                        || pblk.checked_add(n).is_none_or(|t| t > self.sb.total_blocks)
                    {
                        return Err(Error::Corrupt("fsync log extent"));
                    }
                    let sums = if summed {
                        let mut v = Vec::with_capacity(n as usize);
                        for _ in 0..n {
                            v.push(r.u32()?);
                        }
                        Some(v)
                    } else {
                        None
                    };
                    exts.push((
                        lb,
                        LogExt {
                            pblk,
                            blocks: n,
                            prealloc,
                            sums,
                        },
                    ));
                }
                _ => return Err(Error::Corrupt("fsync log tag")),
            }
        }
        // The data must be what the record says: a record whose data did
        // not all reach the disk is torn.
        let mut data = vec![0u8; (64 * BS) as usize];
        for (_, _, exts) in &ranges {
            for (_, x) in exts {
                let Some(sums) = &x.sums else {
                    continue;
                };
                let mut done = 0;
                while done < x.blocks {
                    let k = (x.blocks - done).min(64);
                    let buf = &mut data[..(k * BS) as usize];
                    self.raw.read_at((x.pblk + done) * BS, buf)?;
                    for (i, blk) in buf.chunks(BS as usize).enumerate() {
                        if crc32c(blk) != sums[(done as usize) + i] {
                            return Ok(None);
                        }
                    }
                    done += k;
                }
            }
        }
        Ok(Some((1 + blocks, (sv, ino, item, ranges))))
    }

    /// Apply what the fsync log holds on top of the committed state (at
    /// mount). Returns the number of records replayed.
    pub(super) fn replay_log(&mut self) -> Result<u64> {
        let Some((area, n)) = self.log_area()? else {
            return Ok(0);
        };
        let end = area + n;
        let mut merged: BTreeMap<(u64, u64), Replay> = BTreeMap::new();
        // Every block a record points at, the ones a later record replaced
        // included.
        let mut logged = RangeSet::default();
        let (mut pos, mut seq) = (0, 0);
        while pos + 2 <= n {
            let rec = match self.read_record(area + pos, end, seq) {
                Ok(Some(r)) => r,
                Ok(None) => break,
                // The device did not answer: that says nothing about the
                // record, which may be whole. Ending the log here would
                // replay only the records before it and commit, which makes
                // the rest obsolete: fsynced data lost to a transient read
                // error at boot. Fail the mount instead; the log is still
                // there for the next one.
                Err(Error::Io) => return Err(Error::Io),
                Err(e) => {
                    warn!("eclipsefs: fsync log record {} unreadable: {:?}", seq, e);
                    break;
                }
            };
            let (taken, (sv, ino, item, ranges)) = rec;
            let m = merged.entry((sv, ino)).or_default();
            m.item = item;
            for (s, e, exts) in ranges {
                m.touched.insert(s, e - s);
                m.cut(s, e);
                for (lb, x) in exts {
                    logged.insert(x.pblk, x.blocks);
                    m.exts.insert(lb, x);
                }
            }
            pos += taken;
            seq += 1;
        }
        if seq == 0 {
            return Ok(0);
        }
        // Claim every block the result points at: all of them were free
        // in the committed state.
        let mut claim = RangeSet::default();
        let mut twice = false;
        for m in merged.values() {
            for x in m.exts.values() {
                // Two extents on the same blocks (FS-012): each would be
                // mapped with one reference, and freeing either frees the
                // other's data. A log never holds that (blocks freed since
                // the commit are not reused before the next one), so the
                // log is damaged.
                twice |= claim.within(x.pblk, x.pblk + x.blocks).next().is_some();
                claim.insert(x.pblk, x.blocks);
            }
        }
        if twice {
            warn!("eclipsefs: fsync log maps blocks twice, not replayed");
            return Ok(0);
        }
        let cur = self.subvol;
        for &(sv, ino) in merged.keys() {
            self.enter(sv)?;
            match self.inode(ino) {
                Ok(_) => {}
                // Same as above: an inode the device could not read is not
                // a missing one, and judging the log invalid for it would
                // let the next commit throw the log away.
                Err(Error::Io) => return Err(Error::Io),
                Err(_) => {
                    warn!("eclipsefs: fsync log names a missing inode, not replayed");
                    self.enter(cur)?;
                    return Ok(0);
                }
            }
        }
        if claim
            .iter()
            .any(|(s, l)| (s..s + l).any(|b| self.sp.alloc.is_used(b)))
        {
            warn!("eclipsefs: fsync log points at blocks in use, not replayed");
            self.enter(cur)?;
            return Ok(0);
        }
        for (s, l) in claim.iter() {
            let mut b = s;
            while b < s + l {
                let g = &mut self.sp.alloc.groups_mut()[(b / GROUP_BLOCKS) as usize];
                let off = b % GROUP_BLOCKS;
                let k = (s + l - b).min(g.block_count - off);
                g.mark_used(off, k);
                b += k;
            }
            self.sp.fresh.insert(s, l);
        }
        // The blocks of records that a later one replaced (a write, then a
        // punched hole over it) are free in the result, but the log still
        // needs them until the replay commits: if that commit fails, the
        // next mount reads the whole log again, and a record whose data
        // the failed commit wrote tree nodes over is torn, which ends the
        // log there and loses every record after it. Hold them the way a
        // free of committed blocks is held: used until the commit is home.
        // (The claimed blocks are used by now, so only those are left.)
        let held: Vec<(u64, u64)> = logged.iter().collect();
        for (s, l) in held {
            let mut b = s;
            while b < s + l {
                let free = !self.sp.alloc.is_used(b);
                let mut e = b + 1;
                while e < s + l && !self.sp.alloc.is_used(e) == free {
                    e += 1;
                }
                if free {
                    let mut c = b;
                    while c < e {
                        let g = &mut self.sp.alloc.groups_mut()[(c / GROUP_BLOCKS) as usize];
                        let off = c % GROUP_BLOCKS;
                        let k = (e - c).min(g.block_count - off);
                        g.mark_used(off, k);
                        c += k;
                    }
                    self.sp.alloc.free(b, e - b)?;
                }
                b = e;
            }
        }
        for ((sv, ino), m) in merged {
            self.enter(sv)?;
            let mut i = self.inode(ino)?;
            for (s, l) in m.touched.iter() {
                self.unmap(ino, &mut i, s, s.saturating_add(l))?;
            }
            for (lb, x) in m.exts {
                self.map(ino, &mut i, lb, x.blocks, x.pblk, x.prealloc)?;
                for b in 0..x.blocks {
                    let c = x.sums.as_ref().map(|v| v[b as usize]);
                    self.sp.csums.insert(x.pblk + b, c);
                }
            }
            self.put_inode(ino, InodeItem::decode(&m.item)?)?;
        }
        self.enter(cur)?;
        Ok(seq)
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::super::split;
    use super::*;
    use crate::compress::Compression;
    use crate::testdisk::{clock, formatted, Ram, Rng};

    /// 1/256 of the filesystem, between 64 and 4096 blocks.
    #[test]
    fn the_log_area_scales_within_bounds() {
        assert_eq!(area_blocks(0), 64);
        assert_eq!(area_blocks(64 * 256), 64);
        assert_eq!(area_blocks(1000 * 256), 1000);
        assert_eq!(area_blocks(u64::MAX), 4096);
    }

    fn ext(pblk: u64, blocks: u64, sums: bool) -> LogExt {
        LogExt {
            pblk,
            blocks,
            prealloc: false,
            sums: sums.then(|| (0..blocks as u32).map(|i| 1000 + i).collect()),
        }
    }

    /// Cutting the middle of an extent leaves its two ends, each pointing at
    /// the right disk blocks and carrying the checksums of exactly those
    /// blocks. A later record that rewrites part of a file depends on it.
    #[test]
    fn a_cut_keeps_both_ends_with_their_sums() {
        let mut r = Replay::default();
        r.exts.insert(10, ext(500, 10, true));
        r.cut(13, 16);
        let got: Vec<(u64, u64, u64)> =
            r.exts.iter().map(|(&l, x)| (l, x.pblk, x.blocks)).collect();
        assert_eq!(got, vec![(10, 500, 3), (16, 506, 4)]);
        assert_eq!(r.exts[&10].sums.as_deref(), Some(&[1000, 1001, 1002][..]));
        assert_eq!(
            r.exts[&16].sums.as_deref(),
            Some(&[1006, 1007, 1008, 1009][..])
        );
    }

    #[test]
    fn a_cut_drops_what_it_covers_and_spares_its_neighbours() {
        let mut r = Replay::default();
        r.exts.insert(0, ext(100, 4, false));
        r.exts.insert(4, ext(200, 4, false));
        r.exts.insert(8, ext(300, 4, false));
        r.cut(4, 8);
        assert_eq!(r.exts.keys().copied().collect::<Vec<_>>(), vec![0, 8]);
        // Cutting where nothing is mapped is a no-op.
        r.cut(50, 60);
        assert_eq!(r.exts.len(), 2);
        // A cut across both trims each side.
        r.cut(2, 10);
        let got: Vec<(u64, u64, u64)> =
            r.exts.iter().map(|(&l, x)| (l, x.pblk, x.blocks)).collect();
        assert_eq!(got, vec![(0, 100, 2), (10, 302, 2)]);
    }

    /// Random cuts against a block-by-block model of the mapping.
    #[test]
    fn cuts_match_a_block_model() {
        let mut rng = Rng::new(31);
        for _ in 0..200 {
            let mut r = Replay::default();
            let mut model = [None::<u64>; 128];
            let mut at = 0;
            while at < 120 {
                let n = 1 + rng.below(8);
                if rng.below(3) > 0 {
                    let p = 1000 + rng.below(1000) * 16;
                    r.exts.insert(at, ext(p, n, true));
                    for i in 0..n {
                        model[(at + i) as usize] = Some(p + i);
                    }
                }
                at += n;
            }
            for _ in 0..4 {
                let s = rng.below(128);
                let e = s + rng.below(128 - s);
                r.cut(s, e);
                model[s as usize..e as usize].fill(None);
            }
            let mut seen = [None::<u64>; 128];
            for (&l, x) in &r.exts {
                assert!(x.blocks > 0);
                assert_eq!(x.sums.as_ref().unwrap().len() as u64, x.blocks);
                for i in 0..x.blocks {
                    seen[(l + i) as usize] = Some(x.pblk + i);
                }
            }
            assert_eq!(seen, model);
        }
    }

    fn writer(dev: &Arc<Ram>, start: u64, blocks: u64) -> LogWriter {
        LogWriter {
            raw: dev.clone(),
            next: start,
            end: start + blocks,
            buf: Vec::new(),
            len: 0,
            crc: 0,
        }
    }

    /// What the writer puts, in pieces of any size, the reader takes back,
    /// and the running CRC is the CRC of the payload (not of the padding).
    #[test]
    fn a_payload_reads_back_with_its_crc() {
        let dev = Ram::new(64 * BS as usize);
        let mut rng = Rng::new(4);
        let mut payload = vec![0u8; 3 * BS as usize + 123];
        rng.fill(&mut payload);
        let mut w = writer(&dev, 5, 10);
        let mut rest = &payload[..];
        while !rest.is_empty() {
            let n = (1 + rng.below(5000) as usize).min(rest.len());
            assert!(w.put(&rest[..n]).unwrap());
            rest = &rest[n..];
        }
        assert!(w.finish().unwrap());
        assert_eq!(w.len, payload.len() as u64);
        assert_eq!(w.next, 9);
        assert_eq!(w.crc, crc32c(&payload));

        let mut r = LogReader {
            raw: dev.clone(),
            next: 5,
            end: 15,
            left: payload.len() as u64,
            buf: Vec::new(),
            at: 0,
        };
        let mut back = vec![0u8; payload.len()];
        let (a, b) = back.split_at_mut(1000);
        r.take(a).unwrap();
        r.take(b).unwrap();
        assert_eq!(back, payload);
        // Past the payload is a corrupt record, not padding.
        assert!(matches!(r.u8(), Err(Error::Corrupt(_))));
    }

    #[test]
    fn the_reader_decodes_little_endian_fields() {
        let dev = Ram::new(16 * BS as usize);
        let mut w = writer(&dev, 0, 4);
        w.put(&[7]).unwrap();
        w.put(&0xDEAD_BEEFu32.to_le_bytes()).unwrap();
        w.put(&0x0102_0304_0506_0708u64.to_le_bytes()).unwrap();
        w.finish().unwrap();
        let mut r = LogReader {
            raw: dev,
            next: 0,
            end: 4,
            left: w.len,
            buf: Vec::new(),
            at: 0,
        };
        assert_eq!(r.u8().unwrap(), 7);
        assert_eq!(r.u32().unwrap(), 0xDEAD_BEEF);
        assert_eq!(r.u64().unwrap(), 0x0102_0304_0506_0708);
    }

    /// A payload larger than the area does not spill past it: the writer
    /// says no and the blocks after the area are untouched.
    #[test]
    fn the_writer_stops_at_the_end_of_the_area() {
        let dev = Ram::new(16 * BS as usize);
        let after = dev.peek(3 * BS as usize, BS as usize);
        let mut w = writer(&dev, 1, 2);
        assert!(w.put(&vec![1u8; 2 * BS as usize]).unwrap());
        assert!(w.finish().unwrap());
        assert!(!w.put(&vec![2u8; BS as usize]).unwrap());
        let mut w = writer(&dev, 1, 2);
        assert!(w.put(&vec![1u8; 2 * BS as usize]).unwrap());
        assert!(w.put(&[2u8; 10]).unwrap());
        assert!(!w.finish().unwrap());
        assert_eq!(dev.peek(3 * BS as usize, BS as usize), after);
    }

    /// A reader whose area ends before the payload does is reading a torn
    /// record.
    #[test]
    fn a_short_area_is_a_corrupt_record() {
        let dev = Ram::new(16 * BS as usize);
        let mut r = LogReader {
            raw: dev,
            next: 0,
            end: 1,
            left: 3 * BS,
            buf: Vec::new(),
            at: 0,
        };
        let mut b = vec![0u8; 2 * BS as usize];
        assert!(matches!(r.take(&mut b), Err(Error::Corrupt(_))));
    }

    fn mounted(mib: usize) -> (Arc<Ram>, CowFs) {
        let d = formatted(mib);
        let mut fs = CowFs::mount(d.clone(), false).unwrap();
        fs.set_clock(clock);
        (d, fs)
    }

    fn file(fs: &mut CowFs, name: &str, data: &[u8]) -> u64 {
        let h = fs
            .create(fs.root_ino(), name, FileKind::Regular, 0o644, 0)
            .unwrap();
        fs.write(h, 0, data).unwrap();
        h
    }

    /// A file committed, rewritten in place and with a log area: its next
    /// fsync writes a record.
    fn logged(mib: usize, blocks: u64) -> (Arc<Ram>, CowFs, u64) {
        let (d, mut fs) = mounted(mib);
        let h = file(&mut fs, "f", &vec![1; (blocks * BS) as usize]);
        fs.fsync(h).unwrap();
        assert!(fs.log_area().unwrap().is_some());
        fs.write(h, 0, &vec![2; (blocks * BS) as usize]).unwrap();
        (d, fs, h)
    }

    /// Room for the header and one payload block only.
    fn one_block_left(fs: &mut CowFs) {
        let (_, n) = fs.log_area().unwrap().unwrap();
        fs.log.pos = n - 2;
    }

    #[test]
    fn a_log_area_item_that_is_not_one_is_corrupt() {
        let (_, mut fs) = mounted(16);
        let bad = FileExtent::Prealloc {
            disk: 100,
            blocks: 1,
        }
        .encode();
        fs.root_insert(CowFs::log_key(), bad).unwrap();
        assert_eq!(fs.log_area().err(), Some(Error::Corrupt("fsync log area")));
        fs.root_delete(CowFs::log_key()).unwrap();
        // FS-012: an area that is not all inside the filesystem, or sits on
        // the superblock.
        let total = fs.sb.total_blocks;
        for disk in [u64::MAX - 1, total - 1, 0, 1] {
            let bad = FileExtent::Prealloc { disk, blocks: 2 }.encode();
            fs.root_insert(CowFs::log_key(), bad).unwrap();
            assert_eq!(
                fs.log_area().err(),
                Some(Error::Corrupt("fsync log area")),
                "{}",
                disk
            );
            fs.root_delete(CowFs::log_key()).unwrap();
        }
        let good = FileExtent::Prealloc {
            disk: total - 2,
            blocks: 2,
        }
        .encode();
        fs.root_insert(CowFs::log_key(), good).unwrap();
        assert_eq!(fs.log_area().unwrap(), Some((total - 2, 2)));
    }

    /// Short of room the area shrinks, and without any there is none: the
    /// fsync commits.
    #[test]
    fn the_log_area_takes_the_room_there_is() {
        let (_, mut fs) = mounted(16);
        let h = file(&mut fs, "f", b"x");
        let free = fs.sp.alloc.free_blocks();
        fs.sp.reserve = (free - 20) / 2;
        fs.fsync(h).unwrap();
        assert_eq!(fs.log_area().unwrap().unwrap().1, 16);

        let (_, mut fs) = mounted(16);
        let h = file(&mut fs, "f", b"x");
        fs.sp.reserve = fs.sp.alloc.free_blocks();
        fs.fsync(h).unwrap();
        assert_eq!(fs.log_area().unwrap(), None);
        assert_eq!(fs.log_records(), 0);
    }

    /// On a volume whose metadata chunks are full the area goes to a data
    /// chunk.
    #[test]
    fn the_log_area_of_a_volume_falls_back_to_any_chunk() {
        let devs: Vec<Arc<dyn BlockDevice>> = (0..2)
            .map(|_| Ram::new(64 << 20) as Arc<dyn BlockDevice>)
            .collect();
        crate::mkfs::format_devices(
            &devs,
            &crate::testdisk::opts(),
            crate::volume::Profile::Single,
            crate::volume::Profile::Single,
        )
        .unwrap();
        let mut fs = CowFs::mount_devices(devs, false, false).unwrap();
        fs.set_clock(clock);
        let h = file(&mut fs, "f", &vec![1; 300 * BS as usize]);
        fs.sp.reserve = 0;
        while fs
            .sp
            .alloc
            .allocate_for(None, u64::MAX, Some(ChunkKind::Metadata))
            .is_some()
        {}
        assert!(fs.make_log_area().unwrap());
        let (at, _) = fs.log_area().unwrap().unwrap();
        let g = &fs.sp.alloc.groups()[(at / GROUP_BLOCKS) as usize];
        assert_ne!(g.kind, ChunkKind::Metadata);
        let _ = h;
        // Room enough, but in pieces: no area.
        fs.drop_log_area().unwrap();
        let mut runs = Vec::new();
        while let Some(r) = fs.sp.alloc.allocate(None, u64::MAX) {
            runs.push(r);
        }
        for &(s, l) in &runs {
            for b in (s..s + l).step_by(2) {
                fs.sp.alloc.free_now(b, 1).unwrap();
            }
        }
        assert!(!fs.make_log_area().unwrap());
        // Less room than an area: a smaller one.
        while fs.sp.alloc.allocate(None, u64::MAX).is_some() {}
        let (s, _) = runs[0];
        fs.sp.alloc.free_now(s, 40).unwrap();
        assert!(fs.make_log_area().unwrap());
    }

    #[test]
    fn fsync_with_nothing_to_write() {
        let (d, mut fs, h) = logged(16, 2);
        fs.fsync(h).unwrap();
        assert_eq!(fs.log_records(), 1);
        // Nothing since that record.
        fs.fsync(h).unwrap();
        assert_eq!(fs.log_records(), 1);
        drop(fs);
        let mut ro = CowFs::mount(d, true).unwrap();
        ro.fsync(h).unwrap();
    }

    /// A directory, compressed or shared blocks, and blocks without a
    /// checksum known all commit instead.
    #[test]
    fn records_the_log_cannot_carry() {
        let (_, mut fs, h) = logged(16, 2);
        let root = fs.root_ino();
        fs.set_attr(root, Some(0o700), None, None, None, None)
            .unwrap();
        let (_, dir) = split(root);
        fs.log_attr(dir);
        fs.fsync(root).unwrap();
        assert_eq!(fs.log_records(), 0);

        // Blocks of the last commit.
        let (_, ino) = split(h);
        fs.write(h, 0, &[3; BS as usize]).unwrap();
        fs.log_range(ino, 1, 2);
        fs.fsync(h).unwrap();
        assert_eq!(fs.log_records(), 0);

        // Compressed data.
        let c = file(&mut fs, "c", &[0; 64 * BS as usize]);
        fs.defrag(c, 0, 64 * BS, 0, Some(Compression::Lz4)).unwrap();
        fs.sync().unwrap();
        let (_, cino) = split(c);
        assert!(fs.extents(cino, 0, 1).unwrap()[0].z.is_some());
        fs.log_range(cino, 0, 64);
        fs.fsync(c).unwrap();
        assert_eq!(fs.log_records(), 0);
        fs.check().unwrap();

        // A fresh block whose checksum is not known.
        fs.write(h, 0, &[4; BS as usize]).unwrap();
        let e = fs.extents(ino, 0, 1).unwrap()[0];
        fs.sp.csums.remove(&e.pblk);
        fs.fsync(h).unwrap();
        assert_eq!(fs.log_records(), 0);
    }

    /// Records that do not fit what is left of the area commit instead,
    /// whichever part of them reaches its end.
    #[test]
    fn records_larger_than_the_area_left() {
        // The extent's checksums run two blocks past it.
        let (_, mut fs, h) = logged(64, 2100);
        one_block_left(&mut fs);
        fs.fsync(h).unwrap();
        assert_eq!(fs.log_records(), 0);
        // The last bytes do.
        let (_, mut fs, h) = logged(64, 1000);
        one_block_left(&mut fs);
        fs.fsync(h).unwrap();
        assert_eq!(fs.log_records(), 0);
        // Ranges with no extents in them do.
        let (_, mut fs, h) = logged(16, 2);
        let ino = split(h).1;
        for b in 0..600 {
            fs.log_range(ino, 100 + 2 * b, 101 + 2 * b);
        }
        one_block_left(&mut fs);
        fs.fsync(h).unwrap();
        assert_eq!(fs.log_records(), 0);
        fs.check().unwrap();
    }

    /// Write a record by hand at the start of the log area: header (with
    /// `edit` applied before its CRC) and payload.
    fn put_record(fs: &mut CowFs, payload: &[u8], edit: impl FnOnce(&mut [u8])) {
        let (area, n) = fs.log_area().unwrap().unwrap();
        let mut w = LogWriter {
            raw: fs.raw.clone(),
            next: area + 1,
            end: area + n,
            buf: Vec::new(),
            len: 0,
            crc: 0,
        };
        assert!(w.put(payload).unwrap() && w.finish().unwrap());
        let mut hdr = vec![0u8; BS as usize];
        put32(&mut hdr, 0, LOG_MAGIC);
        put32(&mut hdr, 4, LOG_VERSION);
        hdr[8..24].copy_from_slice(&fs.sb.uuid);
        put64(&mut hdr, 24, fs.sb.generation);
        put64(&mut hdr, 32, 0);
        put32(&mut hdr, 40, (w.next - area - 1) as u32);
        put64(&mut hdr, 48, w.len);
        put32(&mut hdr, 56, w.crc);
        edit(&mut hdr);
        let c = crc32c(&hdr[..HDR_CRC]);
        put32(&mut hdr, HDR_CRC, c);
        fs.raw.write_at(area * BS, &hdr).unwrap();
    }

    fn payload(ino: u64, item_len: usize, rest: &[u8]) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&FS_TREE.to_le_bytes());
        p.extend_from_slice(&ino.to_le_bytes());
        p.extend_from_slice(&(item_len as u32).to_le_bytes());
        let item = InodeItem::new(FileKind::Regular, 0o644, clock(), 1).encode();
        p.extend_from_slice(&item[..item_len.min(item.len())]);
        p.resize(20 + item_len, 0);
        p.extend_from_slice(rest);
        p
    }

    fn range(s: u64, e: u64) -> Vec<u8> {
        let mut v = vec![TAG_RANGE];
        v.extend_from_slice(&s.to_le_bytes());
        v.extend_from_slice(&e.to_le_bytes());
        v
    }

    fn extent(lb: u64, pblk: u64, n: u64) -> Vec<u8> {
        let mut v = vec![TAG_EXTENT];
        v.extend_from_slice(&lb.to_le_bytes());
        v.extend_from_slice(&pblk.to_le_bytes());
        v.extend_from_slice(&n.to_le_bytes());
        v.extend_from_slice(&[0, 0]);
        v
    }

    /// Records whose header or payload do not hold together end the log
    /// at mount: nothing of them is replayed.
    #[test]
    fn damaged_records_are_not_replayed() {
        let (_, mut fs) = mounted(16);
        let h = file(&mut fs, "f", b"x");
        fs.fsync(h).unwrap();
        let ino = split(h).1;
        let (area, n) = fs.log_area().unwrap().unwrap();
        let free = fs.sp.alloc.allocate_run(None, 4).unwrap();
        fs.sp.alloc.free_now(free, 4).unwrap();
        let ok = |rest: &[u8]| payload(ino, INODE_ITEM_SIZE, rest);
        let end = [TAG_END];
        let corrupt: [(Vec<u8>, &str); 8] = [
            (
                ok(&[range(0, 10), extent(u64::MAX - 1, free, 4), end.to_vec()].concat()),
                "fsync log extent",
            ),
            (
                ok(&[range(0, u64::MAX), end.to_vec()].concat()),
                "fsync log range",
            ),
            (payload(ino, 3, &end), "fsync log inode item"),
            (ok(&[range(5, 5), end.to_vec()].concat()), "fsync log range"),
            (
                ok(&[extent(0, free, 1), end.to_vec()].concat()),
                "fsync log extent",
            ),
            (
                ok(&[range(0, 1), extent(0, free, 0), end.to_vec()].concat()),
                "fsync log extent",
            ),
            (ok(&[9]), "fsync log tag"),
            (ok(&[]), "fsync log record"),
        ];
        for (p, what) in corrupt {
            put_record(&mut fs, &p, |_| {});
            assert_eq!(
                fs.read_record(area, area + n, 0).err(),
                Some(Error::Corrupt(what))
            );
            assert_eq!(fs.replay_log().unwrap(), 0);
        }
        // Headers that do not fit their payload.
        let p = ok(&end);
        for edit in [
            (|h: &mut [u8]| put32(h, 40, 1 << 30)) as fn(&mut [u8]),
            |h| put64(h, 48, 3 * BS),
            |h| put32(h, 40, 3),
        ] {
            put_record(&mut fs, &p, edit);
            assert!(fs.read_record(area, area + n, 0).unwrap().is_none());
        }
        // A missing inode, blocks already in use.
        put_record(&mut fs, &payload(ino + 50, INODE_ITEM_SIZE, &end), |_| {});
        assert!(fs.read_record(area, area + n, 0).unwrap().is_some());
        assert_eq!(fs.replay_log().unwrap(), 0);
        let used = [range(0, 1), extent(0, area, 1), end.to_vec()].concat();
        put_record(&mut fs, &ok(&used), |_| {});
        assert!(fs.read_record(area, area + n, 0).unwrap().is_some());
        assert_eq!(fs.replay_log().unwrap(), 0);
        // The same blocks under two extents (FS-012): replaying that maps
        // them twice with one reference.
        let twice = [
            range(1, 3),
            extent(1, free, 1),
            extent(2, free, 1),
            end.to_vec(),
        ]
        .concat();
        put_record(&mut fs, &ok(&twice), |_| {});
        assert!(fs.read_record(area, area + n, 0).unwrap().is_some());
        assert_eq!(fs.replay_log().unwrap(), 0);
        // And a good one.
        let good = [range(1, 2), extent(1, free, 1), end.to_vec()].concat();
        put_record(&mut fs, &ok(&good), |_| {});
        assert_eq!(fs.replay_log().unwrap(), 1);
    }

    /// Blocks a record points at that a later range of the log cut out are
    /// free in the replayed state, but the log needs them until its replay
    /// commits: a failed commit leaves the log to be read again, and new
    /// tree nodes over its data would tear it. They stay used until then.
    #[test]
    fn replaced_record_blocks_are_held_until_the_replay_commits() {
        let (_, mut fs) = mounted(16);
        let h = file(&mut fs, "f", b"x");
        fs.fsync(h).unwrap();
        let ino = split(h).1;
        let free = fs.sp.alloc.allocate_run(None, 4).unwrap();
        fs.sp.alloc.free_now(free, 4).unwrap();
        let rec = [range(1, 5), extent(1, free, 4), range(2, 4), end_tag()].concat();
        put_record(&mut fs, &payload(ino, INODE_ITEM_SIZE, &rec), |_| {});
        assert_eq!(fs.replay_log().unwrap(), 1);
        for b in free..free + 4 {
            assert!(
                fs.sp.alloc.is_used(b),
                "block {} of the log is reusable",
                b - free
            );
        }
        fs.flush().unwrap();
        assert!(fs.sp.alloc.is_used(free) && fs.sp.alloc.is_used(free + 3));
        assert!(!fs.sp.alloc.is_used(free + 1) && !fs.sp.alloc.is_used(free + 2));
    }

    fn end_tag() -> Vec<u8> {
        vec![TAG_END]
    }
}
