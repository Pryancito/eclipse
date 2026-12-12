//! What `sync(2)` and a reboot write, split out of `file.rs` for the size
//! ratchet.

use super::*;

impl Syscall<'_> {
    /// What `sync` writes: the stores made through `MAP_SHARED` mappings,
    /// which are in the page cache only, then what the filesystem holds.
    /// A store that could not be written is not `sync`'s error, as on Linux.
    pub(crate) fn sync_all_filesystems(&self) -> LxResult {
        let _ = linux_object::fs::sync_page_cache(None);
        self.linux_process().root_inode().fs().sync()?;
        Ok(())
    }
}
