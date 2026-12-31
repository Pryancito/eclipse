//! Compressed writes, only when they are asked for: a mount with
//! `compress=` / `compress-force=`, or a file (or the directory it was made
//! in) with the `COMPRESS` flag (`chattr +c`, the `btrfs.compression`
//! property). Otherwise writes go as before, in place.
//!
//! Data goes out as Linux's zlib extents: each piece of at most 128 KiB is
//! one zlib stream, padded to whole sectors on disk. A piece that does not
//! shrink by at least a sector is written plain, as Linux does. lzo and
//! zstd, when asked for, are written as zlib: this volume has no encoder
//! for them, and zlib needs no incompat flag, so any btrfs reads it.

use super::*;

/// The most file bytes one compressed extent holds (`BTRFS_MAX_UNCOMPRESSED`).
pub const COMPRESSED_PIECE: u64 = 128 * 1024;

/// What a mount asks for (`compress=` / `compress-force=`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Compression {
    /// `COMPRESS_ZLIB`, `COMPRESS_LZO` or `COMPRESS_ZSTD`, as asked.
    pub kind: u8,
    /// The level asked for (0: the algorithm's default).
    pub level: u8,
    /// `compress-force`: also files marked `NOCOMPRESS`.
    pub force: bool,
}

/// zlib's level for one asked for: 3 by default (Linux's), at most 9.
fn zlib_level(c: Option<Compression>) -> u8 {
    match c {
        Some(Compression {
            kind: COMPRESS_ZLIB,
            level,
            ..
        }) if level > 0 => level.min(9),
        _ => 3,
    }
}

impl Btrfs {
    /// The mount's `compress=` (None: off).
    pub fn set_compression(&mut self, c: Option<Compression>) {
        self.compression = c;
    }

    pub fn compression(&self) -> Option<Compression> {
        self.compression
    }

    /// The zlib level writes to `inode` compress at, if they do.
    fn compress_level_for(&self, inode: &InodeItem) -> Option<u8> {
        let c = self.compression;
        if c.is_some_and(|c| c.force) {
            return Some(zlib_level(c));
        }
        if inode.flags & flags::INODE_NOCOMPRESS != 0 {
            return None;
        }
        if c.is_some() || inode.flags & flags::INODE_COMPRESS != 0 {
            return Some(zlib_level(c));
        }
        None
    }

    /// Whether writes to `inode` go as new extents with checksums
    /// ([`Btrfs::csummed_write`]) rather than in place: compression is
    /// asked for a file with no data yet or with checksums, or the file
    /// already has compressed extents (which a file without checksums may
    /// not hold, `btrfs check`: "bad file extent, some csum missing").
    pub(crate) fn writes_csummed(&mut self, ino: u64, inode: &InodeItem) -> Result<bool> {
        if self.vol.sb.csum_type() != 0 {
            return Ok(false); // crc32c only
        }
        let datasum = inode.flags & INODE_NODATASUM == 0;
        if self.compress_level_for(inode).is_some() {
            return Ok(datasum || inode.nbytes == 0);
        }
        Ok(datasum && self.has_compressed_extents(ino)?)
    }

    fn has_compressed_extents(&mut self, ino: u64) -> Result<bool> {
        Ok(self
            .extents_in_range(ino, 0, u64::MAX)?
            .iter()
            .any(|(_, e, _)| e.compression() != COMPRESS_NONE))
    }

    /// Write `data` at `offset` of `ino` as new extents with checksums,
    /// compressed when that is asked for and saves room: `Ok(false)`, with
    /// nothing changed, when the room cannot be had in one piece per
    /// extent (the caller then writes as usual). The sectors the write
    /// touches leave whatever mapped them; their bytes outside `data` are
    /// carried over.
    pub(crate) fn csummed_write(
        &mut self,
        ino: u64,
        inode: &mut InodeItem,
        offset: u64,
        data: &[u8],
    ) -> Result<bool> {
        let level = self.compress_level_for(inode);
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

        // Each piece, compressed if that saves a sector.
        let mut pieces: Vec<(u64, u64, Option<Vec<u8>>)> = Vec::new(); // (file pos, len, zlib)
        let mut pos = s;
        while pos < e {
            let len = COMPRESSED_PIECE.min(e - pos);
            let at = (pos - s) as usize;
            let plain = &buf[at..at + len as usize];
            let z = level.map(|l| miniz_oxide::deflate::compress_to_vec_zlib(plain, l));
            let z = z.filter(|z| (z.len() as u64).div_ceil(sector) * sector + sector <= len);
            pieces.push((pos, len, z));
            pos += len;
        }
        let disk_len = |p: &(u64, u64, Option<Vec<u8>>)| match &p.2 {
            Some(z) => (z.len() as u64).div_ceil(sector) * sector,
            None => p.1,
        };
        let total: u64 = pieces.iter().map(disk_len).sum();
        if self.qgroup_would_exceed(rt(ino), total) {
            return Err(Error::QuotaExceeded);
        }
        let _ = self.ensure_data_space(total);
        // Every extent in one piece of disk, or none of it.
        let mut room: Vec<(u64, u64)> = Vec::new();
        for p in &pieces {
            let want = disk_len(p);
            match self.alloc.alloc_data(want) {
                Ok((bytenr, got)) if got >= want => room.push((bytenr, want)),
                Ok((bytenr, got)) => {
                    self.alloc.unreserve_data(bytenr, got)?;
                    for (b, l) in room {
                        self.alloc.unreserve_data(b, l)?;
                    }
                    return Ok(false);
                }
                Err(_) => {
                    for (b, l) in room {
                        self.alloc.unreserve_data(b, l)?;
                    }
                    return Ok(false);
                }
            }
        }
        self.unmap_range(ino, inode, s, e)?;
        for (p, (bytenr, dlen)) in pieces.iter().zip(room) {
            let (pos, len) = (p.0, p.1);
            let at = (pos - s) as usize;
            let (item, out) = match &p.2 {
                Some(z) => {
                    let mut out = z.clone();
                    out.resize(dlen as usize, 0);
                    (encode_compressed(self.vol.transid, len, bytenr, dlen), out)
                }
                None => (
                    FileExtent::encode_regular(self.vol.transid, bytenr, len, 0, len),
                    buf[at..at + len as usize].to_vec(),
                ),
            };
            self.vol.write_logical(bytenr, &out)?;
            self.insert_csums(bytenr, &out)?;
            self.alloc
                .note_data_extent(bytenr, dlen, rt(ino), ob(ino), pos);
            {
                let mut t = self.tree();
                t.insert(rt(ino), Key::new(ob(ino), EXTENT_DATA_KEY, pos), &item)?;
            }
            inode.nbytes += len;
        }
        self.apply_pending()?;
        Ok(true)
    }

    /// The crc32c of each sector of `data`, written at `bytenr`, in the
    /// checksum tree (one item: at most 32 sectors here).
    fn insert_csums(&mut self, bytenr: u64, data: &[u8]) -> Result<()> {
        let sector = self.vol.sectorsize;
        self.remove_csum_range(bytenr, bytenr + data.len() as u64)?;
        let mut item = Vec::with_capacity(data.len() / sector * 4);
        for chunk in data.chunks(sector) {
            item.extend_from_slice(&crate::crc::checksum(chunk).to_le_bytes());
        }
        self.tree().insert(
            CSUM_TREE,
            Key::new(EXTENT_CSUM_OBJECTID, EXTENT_CSUM_KEY, bytenr),
            &item,
        )
    }
}

/// A zlib `EXTENT_DATA` item: `len` file bytes in `dlen` disk bytes at
/// `bytenr`.
fn encode_compressed(generation: u64, len: u64, bytenr: u64, dlen: u64) -> [u8; 53] {
    let mut b = FileExtent::encode_regular(generation, bytenr, dlen, 0, len);
    put_u64(&mut b, 8, len); // ram_bytes
    b[16] = COMPRESS_ZLIB;
    b
}
