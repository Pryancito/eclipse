//! The inode flags `chattr` sets (`BTRFS_INODE_*`), as Linux keeps them in
//! the inode item. What they forbid is the caller's to enforce.

use super::Btrfs;
use crate::structs::INODE_NODATACOW;
use crate::Result;

pub use crate::structs::{
    INODE_APPEND, INODE_COMPRESS, INODE_DIRSYNC, INODE_IMMUTABLE, INODE_NOATIME, INODE_NOCOMPRESS,
    INODE_NODUMP, INODE_SYNC,
};

/// The flags `chattr` may change; the rest are the driver's.
pub const CHATTR_FLAGS: u64 = INODE_SYNC
    | INODE_IMMUTABLE
    | INODE_APPEND
    | INODE_NODUMP
    | INODE_NOATIME
    | INODE_DIRSYNC
    | INODE_COMPRESS
    | INODE_NOCOMPRESS
    | INODE_NODATACOW;

impl Btrfs {
    /// The inode's `BTRFS_INODE_*` flags.
    pub fn inode_flags(&mut self, ino: u64) -> Result<u64> {
        Ok(self.read_inode(ino)?.flags)
    }

    /// Set the [`CHATTR_FLAGS`] part of the inode's flags to `flags`.
    pub fn set_inode_flags(&mut self, ino: u64, flags: u64) -> Result<()> {
        self.prepare_mutation()?;
        self.check_subvol_writable(ino)?;
        let mut inode = self.read_inode(ino)?;
        inode.flags = (inode.flags & !CHATTR_FLAGS) | (flags & CHATTR_FLAGS);
        inode.ctime = self.now();
        self.write_inode(ino, &inode)?;
        // `chattr +c` is the `btrfs.compression` property too, set to the
        // mount's compression (zlib if none); `-c` or `+m` takes it away
        // (`btrfs_fileattr_set`: btrfs/059).
        if matches!(
            inode.kind(),
            crate::FileKind::Regular | crate::FileKind::Dir
        ) {
            let prop = super::props::PROP_COMPRESSION;
            if inode.flags & INODE_COMPRESS != 0 && inode.flags & INODE_NOCOMPRESS == 0 {
                let name: &[u8] = match self.compression().map(|c| c.kind) {
                    Some(crate::structs::COMPRESS_LZO) => b"lzo",
                    Some(crate::structs::COMPRESS_ZSTD) => b"zstd",
                    _ => b"zlib",
                };
                self.set_xattr(ino, prop, name, 0)?;
            } else {
                match self.remove_xattr(ino, prop) {
                    Ok(()) | Err(crate::Error::NotFound) => {}
                    Err(e) => return Err(e),
                }
            }
        }
        self.commit(false)
    }
}
