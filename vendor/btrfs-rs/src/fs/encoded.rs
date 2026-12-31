//! Encoded I/O (`BTRFS_IOC_ENCODED_READ` / `_WRITE`, `btrfs_encoded_read`
//! and `btrfs_do_encoded_write` in Linux's `inode.c`): a compressed extent
//! read or written as the bytes it has on disk, with what they stand for.
//! The data of a write is not looked at: it is the caller's word that it is
//! what it says it is.

use super::prealloc::is_prealloc;
use super::*;

/// `BTRFS_MAX_UNCOMPRESSED` and `BTRFS_MAX_COMPRESSED`.
const MAX_EXTENT: u64 = 128 * 1024;

/// One encoded read's answer.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Encoded {
    /// File bytes from the offset read the data stands for.
    pub len: u64,
    /// The length of the whole unencoded extent.
    pub unencoded_len: u64,
    /// Where in it the offset read is.
    pub unencoded_offset: u64,
    /// The on-disk compression (`COMPRESS_*`).
    pub compression: u8,
    /// The bytes.
    pub data: Vec<u8>,
}

impl Btrfs {
    /// The extent of `ino` at `pos` as it is on disk (compressed), or the
    /// file's bytes from `pos` to the end of that extent (uncompressed, a
    /// hole, preallocated room). At the end of the file: nothing.
    pub fn encoded_read(&mut self, ino: u64, pos: u64) -> Result<Encoded> {
        let inode = self.read_inode(ino)?;
        match inode.kind() {
            FileKind::Dir => return Err(Error::IsDir),
            FileKind::Regular => {}
            _ => return Err(Error::Invalid),
        }
        let size = inode.size;
        if pos >= size {
            return Ok(Encoded::default());
        }
        let found = self
            .extents_in_range(ino, pos, pos + 1)?
            .into_iter()
            .find(|(fo, e, _)| *fo <= pos && pos < fo + e_len(e));
        let plain = |fs: &mut Self, end: u64| -> Result<Encoded> {
            let len = end.min(size) - pos;
            let mut data = alloc::vec![0u8; len as usize];
            fs.read(ino, pos, &mut data)?;
            Ok(Encoded {
                len,
                unencoded_len: len,
                unencoded_offset: 0,
                compression: COMPRESS_NONE,
                data,
            })
        };
        let Some((fo, ext, raw)) = found else {
            // A hole up to the next extent (or the end).
            let next = self
                .extents_in_range(ino, pos, size)?
                .iter()
                .map(|(f, _, _)| *f)
                .filter(|&f| f > pos)
                .min()
                .unwrap_or(size);
            return plain(self, next);
        };
        match ext {
            FileExtent::Inline {
                ram_bytes,
                data_off,
                compression,
            } => {
                if compression == COMPRESS_NONE || pos != 0 {
                    return plain(self, ram_bytes);
                }
                Ok(Encoded {
                    len: ram_bytes.min(size),
                    unencoded_len: ram_bytes,
                    unencoded_offset: 0,
                    compression,
                    data: raw[data_off..].to_vec(),
                })
            }
            FileExtent::Regular {
                disk_bytenr,
                disk_num_bytes,
                offset,
                num_bytes,
                ram_bytes,
                compression,
            } => {
                let end = fo + num_bytes;
                if disk_bytenr == 0 || is_prealloc(&raw) || compression == COMPRESS_NONE {
                    return plain(self, end);
                }
                if disk_num_bytes > MAX_EXTENT * 8 {
                    return Err(Error::Corrupt("compressed extent too large"));
                }
                let mut data = alloc::vec![0u8; disk_num_bytes as usize];
                self.vol.read_logical(disk_bytenr, &mut data)?;
                Ok(Encoded {
                    len: end.min(size) - pos,
                    unencoded_len: ram_bytes,
                    unencoded_offset: pos - fo + offset,
                    compression,
                    data,
                })
            }
        }
    }

    /// Write `data`, compressed as `kind` already, as the extent at `pos`
    /// of `ino`: `len` file bytes of an unencoded extent of `unencoded_len`
    /// bytes, from `unencoded_offset` in it. Inline when it can be (the
    /// whole extent, from 0, small enough). Returns the bytes taken.
    #[allow(clippy::too_many_arguments)]
    pub fn encoded_write(
        &mut self,
        ino: u64,
        pos: u64,
        len: u64,
        unencoded_len: u64,
        unencoded_offset: u64,
        kind: u8,
        data: &[u8],
    ) -> Result<usize> {
        let sector = self.vol.sectorsize as u64;
        let count = data.len() as u64;
        if !matches!(kind, COMPRESS_ZLIB | COMPRESS_LZO | COMPRESS_ZSTD)
            || unencoded_offset > unencoded_len
            || len > unencoded_len - unencoded_offset
            || unencoded_len > MAX_EXTENT
            || count > MAX_EXTENT
            || count >= unencoded_len
            || len == 0
            || !pos.is_multiple_of(sector)
            || !unencoded_offset.is_multiple_of(sector)
        {
            return Err(Error::Invalid);
        }
        self.prepare_mutation()?;
        self.check_subvol_writable(ino)?;
        let mut inode = self.read_inode(ino)?;
        match inode.kind() {
            FileKind::Dir => return Err(Error::IsDir),
            FileKind::Regular => {}
            _ => return Err(Error::Invalid),
        }
        // Only the end of the file may be unaligned.
        if pos + len < inode.size && !(pos + len).is_multiple_of(sector) {
            return Err(Error::Invalid);
        }
        // Compressed extents carry checksums: a file without them takes one
        // only while it has no data.
        if inode.flags & INODE_NODATASUM != 0 {
            if inode.nbytes != 0 || inode.flags & crate::structs::INODE_NODATACOW != 0 {
                return Err(Error::Invalid);
            }
            inode.flags &= !INODE_NODATASUM;
        }
        if self.vol.sb.csum_type() != 0 {
            return Err(Error::Unsupported("encoded write without crc32c"));
        }
        let num_bytes = len.div_ceil(sector) * sector;
        let ram_bytes = unencoded_len.div_ceil(sector) * sector;
        let end = pos + num_bytes;
        let inline = pos == 0
            && unencoded_offset == 0
            && unencoded_len == len
            && len < sector
            && count <= super::inline::MAX_INLINE
            && inode.size <= len
            && self.extents_in_range(ino, len, u64::MAX)?.is_empty();
        self.note_compress_kind(kind);
        if inline {
            self.unmap_range(ino, &mut inode, 0, end)?;
            let mut item = FileExtent::encode_inline(self.vol.transid, data);
            put_u64(&mut item, 8, len); // ram_bytes
            item[16] = kind;
            self.tree()
                .insert(rt(ino), Key::new(ob(ino), EXTENT_DATA_KEY, 0), &item)?;
            inode.nbytes += len;
        } else {
            let dlen = count.div_ceil(sector) * sector;
            if self.qgroup_would_exceed(rt(ino), dlen) {
                return Err(Error::QuotaExceeded);
            }
            let _ = self.ensure_data_space(dlen);
            let bytenr = match self.alloc.alloc_data(dlen)? {
                (b, got) if got >= dlen => b,
                (b, got) => {
                    self.alloc.unreserve_data(b, got)?;
                    return Err(Error::NoSpace);
                }
            };
            // An inline extent cannot be followed by others: it goes out
            // as a regular one first.
            if pos > 0 {
                if let [(0, FileExtent::Inline { ram_bytes: r, .. }, _)] =
                    self.extents_in_range(ino, 0, sector)?.as_slice()
                {
                    let mut head = alloc::vec![0u8; *r as usize];
                    self.read(ino, 0, &mut head)?;
                    if !self.csummed_write(ino, &mut inode, 0, &head)? {
                        self.alloc.unreserve_data(bytenr, dlen)?;
                        return Err(Error::NoSpace);
                    }
                }
            }
            self.unmap_range(ino, &mut inode, pos, end)?;
            let mut out = data.to_vec();
            out.resize(dlen as usize, 0);
            self.vol.write_logical(bytenr, &out)?;
            self.insert_csums(bytenr, &out)?;
            self.alloc.note_data_extent(
                bytenr,
                dlen,
                rt(ino),
                ob(ino),
                pos.wrapping_sub(unencoded_offset),
            );
            let mut item = FileExtent::encode_regular(
                self.vol.transid,
                bytenr,
                dlen,
                unencoded_offset,
                num_bytes,
            );
            put_u64(&mut item, 8, ram_bytes);
            item[16] = kind;
            self.tree()
                .insert(rt(ino), Key::new(ob(ino), EXTENT_DATA_KEY, pos), &item)?;
            inode.nbytes += num_bytes;
        }
        if pos + len > inode.size {
            inode.size = pos + len;
        }
        let now = self.now();
        inode.mtime = now;
        inode.ctime = now;
        self.write_inode(ino, &inode)?;
        self.apply_pending()?;
        self.commit(false)?;
        Ok(data.len())
    }
}

/// The file bytes an extent item covers.
fn e_len(e: &FileExtent) -> u64 {
    match *e {
        FileExtent::Inline { ram_bytes, .. } => ram_bytes.max(1),
        FileExtent::Regular { num_bytes, .. } => num_bytes,
    }
}
