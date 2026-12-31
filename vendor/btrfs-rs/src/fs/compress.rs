//! Compressed writes, only when they are asked for: a mount with
//! `compress=` / `compress-force=`, or a file (or the directory it was made
//! in) with the `COMPRESS` flag (`chattr +c`, the `btrfs.compression`
//! property). Otherwise writes go as before, in place.
//!
//! Data goes out as Linux's extents of the algorithm asked for (zlib, lzo
//! or zstd, [`crate::codec`]): each piece of at most 128 KiB is compressed
//! on its own, padded to whole sectors on disk. A piece that does not shrink
//! by at least a sector is written plain, as Linux does. The algorithm is
//! the file's `btrfs.compression` property's when it has one, else the
//! mount's (`compress_file_range`); the first lzo or zstd extent sets that
//! algorithm's incompat flag.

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

/// The algorithm and level (0: its default) a `btrfs.compression` value
/// names (`zstd:5`), if it names one.
pub(crate) fn kind_of_prop(v: &[u8]) -> Option<(u8, u8)> {
    let (name, level) = match v.iter().position(|&c| c == b':') {
        Some(i) => (
            &v[..i],
            core::str::from_utf8(&v[i + 1..]).ok()?.parse::<u8>().ok()?,
        ),
        None => (v, 0),
    };
    let kind = match name {
        b"zlib" => COMPRESS_ZLIB,
        b"lzo" => COMPRESS_LZO,
        b"zstd" => COMPRESS_ZSTD,
        _ => return None,
    };
    Some((kind, level))
}

impl Btrfs {
    /// The mount's `compress=` (None: off).
    pub fn set_compression(&mut self, c: Option<Compression>) {
        self.compression = c;
    }

    pub fn compression(&self) -> Option<Compression> {
        self.compression
    }

    /// The algorithm and level writes to `inode` compress with, if they
    /// do: the file's property, else the mount's, else zlib (`chattr +c`
    /// with no property).
    pub(crate) fn compress_for(&mut self, ino: u64, inode: &InodeItem) -> Result<Option<(u8, u8)>> {
        if let Some(d) = self.defrag_compress {
            return Ok(Some(d));
        }
        let c = self.compression;
        let force = c.is_some_and(|c| c.force);
        if !force && inode.flags & flags::INODE_NOCOMPRESS != 0 {
            return Ok(None);
        }
        if inode.flags & flags::INODE_COMPRESS != 0 {
            if let Some(p) = self.get_xattr(ino, super::props::PROP_COMPRESSION)? {
                if let Some((kind, level)) = kind_of_prop(&p) {
                    // The mount's level goes with the mount's algorithm.
                    let level = match c {
                        Some(c) if level == 0 && c.kind == kind => c.level,
                        _ => level,
                    };
                    return Ok(Some((kind, level)));
                }
            }
        }
        if let Some(c) = c {
            return Ok(Some((c.kind, c.level)));
        }
        Ok((inode.flags & flags::INODE_COMPRESS != 0).then_some((COMPRESS_ZLIB, 0)))
    }

    /// Whether writes compress at all (no property read: the flags say).
    pub(crate) fn compresses(&self, inode: &InodeItem) -> bool {
        let c = self.compression;
        if c.is_some_and(|c| c.force) {
            return true;
        }
        inode.flags & flags::INODE_NOCOMPRESS == 0
            && (c.is_some() || inode.flags & flags::INODE_COMPRESS != 0)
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
        if self.compresses(inode) {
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
        let sector = self.vol.sectorsize as u64;
        // An inline extent is the file's only one: written out as a regular
        // extent first when the write lands past its sector.
        if offset >= sector {
            if let [(0, FileExtent::Inline { ram_bytes, .. }, _)] =
                self.extents_in_range(ino, 0, sector)?.as_slice()
            {
                let mut head = alloc::vec![0u8; *ram_bytes as usize];
                self.read(ino, 0, &mut head)?;
                if !self.csummed_write(ino, inode, 0, &head)? {
                    return Ok(false);
                }
            }
        }
        let how = self.compress_for(ino, inode)?;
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
        let mut pieces: Vec<(u64, u64, Option<Vec<u8>>)> = Vec::new(); // (file pos, len, packed)
        let mut pos = s;
        while pos < e {
            let len = COMPRESSED_PIECE.min(e - pos);
            let at = (pos - s) as usize;
            let plain = &buf[at..at + len as usize];
            let z = how.and_then(|(k, l)| crate::codec::pack(k, l, plain, sec));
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
        if let Some((kind, _)) = how.filter(|_| pieces.iter().any(|p| p.2.is_some())) {
            self.note_compress_kind(kind);
        }
        for (p, (bytenr, dlen)) in pieces.iter().zip(room) {
            let (pos, len) = (p.0, p.1);
            let at = (pos - s) as usize;
            let (item, out) = match &p.2 {
                Some(z) => {
                    let mut out = z.clone();
                    out.resize(dlen as usize, 0);
                    let kind = how.map_or(COMPRESS_ZLIB, |h| h.0);
                    (
                        encode_compressed(self.vol.transid, len, bytenr, dlen, kind),
                        out,
                    )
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

    /// An lzo or zstd extent is about to be written: the volume says it
    /// has them (`btrfs_set_fs_incompat`), on the next commit.
    pub(crate) fn note_compress_kind(&mut self, kind: u8) {
        let bit = match kind {
            COMPRESS_LZO => crate::structs::INCOMPAT_COMPRESS_LZO,
            COMPRESS_ZSTD => crate::structs::INCOMPAT_COMPRESS_ZSTD,
            _ => return,
        };
        let flags = self.vol.sb.incompat_flags();
        self.vol.sb.set_incompat_flags(flags | bit);
    }

    /// The crc32c of each sector of `data`, written at `bytenr`, in the
    /// checksum tree (one item: at most 32 sectors here).
    pub(crate) fn insert_csums(&mut self, bytenr: u64, data: &[u8]) -> Result<()> {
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

/// A compressed `EXTENT_DATA` item: `len` file bytes in `dlen` disk bytes
/// at `bytenr`, as `kind`.
fn encode_compressed(generation: u64, len: u64, bytenr: u64, dlen: u64, kind: u8) -> [u8; 53] {
    let mut b = FileExtent::encode_regular(generation, bytenr, dlen, 0, len);
    put_u64(&mut b, 8, len); // ram_bytes
    b[16] = kind;
    b
}
