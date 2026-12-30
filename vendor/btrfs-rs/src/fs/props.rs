//! Properties (`btrfs.*` extended attributes), as Linux's `props.c` keeps
//! them: an `XATTR_ITEM` of that name, and what it means in the inode's
//! flags. The one there is is `btrfs.compression`: `zlib`, `lzo` or `zstd`
//! (with or without `:level`) sets `COMPRESS`, `no`/`none` sets
//! `NOCOMPRESS`, and an empty value takes both away with the attribute. A
//! file or directory made in a directory that has it gets it too.

use super::*;

pub const PROP_COMPRESSION: &[u8] = b"btrfs.compression";

/// The flags `value` of `btrfs.compression` means (`prop_compression_
/// validate`), `None` if it means nothing: `EINVAL`.
fn compression_flags(value: &[u8]) -> Option<u64> {
    if value == b"no" || value == b"none" {
        return Some(flags::INODE_NOCOMPRESS);
    }
    // `btrfs_compress_is_valid_type`: the name of one first.
    [&b"zlib"[..], b"lzo", b"zstd"]
        .iter()
        .any(|t| value.starts_with(t))
        .then_some(flags::INODE_COMPRESS)
}

impl Btrfs {
    /// Set property `name` of `ino` to `value` (empty: take it away). A
    /// name or value that means nothing is `Invalid`, before anything
    /// changes.
    pub fn set_prop(&mut self, ino: u64, name: &[u8], value: &[u8]) -> Result<()> {
        if name != PROP_COMPRESSION {
            return Err(Error::Invalid);
        }
        let new = if value.is_empty() {
            0
        } else {
            compression_flags(value).ok_or(Error::Invalid)?
        };
        let inode = self.read_inode(ino)?;
        if !matches!(inode.kind(), FileKind::Regular | FileKind::Dir) {
            return Err(Error::Invalid);
        }
        // A `chattr +C` file is never compressed: no value, not even `no`,
        // is taken (`btrfs_inode_can_compress`, btrfs/264).
        if !value.is_empty() && inode.flags & crate::structs::INODE_NODATACOW != 0 {
            return Err(Error::Invalid);
        }
        self.prepare_mutation()?;
        self.check_subvol_writable(ino)?;
        if value.is_empty() {
            match self.remove_xattr(ino, name) {
                Ok(()) | Err(Error::NotFound) => {}
                Err(e) => return Err(e),
            }
        } else {
            self.set_xattr(ino, name, value, 0)?;
        }
        let mut inode = self.read_inode(ino)?;
        inode.flags &= !(flags::INODE_COMPRESS | flags::INODE_NOCOMPRESS);
        inode.flags |= new;
        inode.ctime = self.now();
        self.write_inode(ino, &inode)?;
        self.commit(false)
    }

    /// A new file or directory `ino` in `dir` takes the properties `dir`
    /// has (`btrfs_inode_inherit_props`).
    pub(crate) fn inherit_props(&mut self, dir: u64, ino: u64) -> Result<()> {
        let Some(v) = self.get_xattr(dir, PROP_COMPRESSION)? else {
            return Ok(());
        };
        let Some(f) = compression_flags(&v) else {
            return Ok(());
        };
        self.set_xattr(ino, PROP_COMPRESSION, &v, 0)?;
        let mut inode = self.read_inode(ino)?;
        inode.flags &= !(flags::INODE_COMPRESS | flags::INODE_NOCOMPRESS);
        inode.flags |= f;
        self.write_inode(ino, &inode)
    }
}
