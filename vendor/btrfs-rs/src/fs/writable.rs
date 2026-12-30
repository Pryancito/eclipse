//! A volume mounted read-only that is remounted read-write.

use super::Btrfs;
use crate::{Error, Result};

impl Btrfs {
    /// Start taking changes (`mount -o remount,rw`): what a read-write
    /// mount does at mount time is done now, the free space tree kept from
    /// here on and the orphans a previous mount left freed (generic/417).
    pub fn make_writable(&mut self) -> Result<()> {
        if !self.read_only {
            return Ok(());
        }
        if self.vol.sb.log_root() != 0 {
            return Err(Error::Unsupported("log replay required for writable mount"));
        }
        self.read_only = false;
        self.fst_enabled = self.has_free_space_tree();
        self.reap_left_orphans()
    }
}

impl Btrfs {
    /// The volume's fsid, from the superblock.
    pub fn volume_fsid(&self) -> [u8; 16] {
        self.vol.sb.fsid()
    }
}
