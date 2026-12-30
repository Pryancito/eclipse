//! The inode flags `chattr` sets (`BTRFS_INODE_*`), as Linux keeps them in
//! the inode item. What they forbid is the caller's to enforce.

use super::Btrfs;
use crate::structs::INODE_NODATACOW;
use crate::Result;

pub const INODE_SYNC: u64 = 1 << 5;
pub const INODE_IMMUTABLE: u64 = 1 << 6;
pub const INODE_APPEND: u64 = 1 << 7;
pub const INODE_NODUMP: u64 = 1 << 8;
pub const INODE_NOATIME: u64 = 1 << 9;
pub const INODE_DIRSYNC: u64 = 1 << 10;
pub const INODE_COMPRESS: u64 = 1 << 11;
pub const INODE_NOCOMPRESS: u64 = 1 << 3;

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
        self.commit(false)
    }
}
