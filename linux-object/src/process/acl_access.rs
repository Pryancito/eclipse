//! The ACL half of `generic_permission`, the mode a new file asks for under
//! a default ACL, and two small accessors of [`LinuxProcess`].

use rcore_fs::vfs::{FileType, Metadata};

use super::{Credentials, LinuxProcess};
use crate::error::LxResult;

impl LinuxProcess {
    /// `generic_permission` of a file with an access ACL: the ACL in place
    /// of the group and other bits (`check_acl`), then the capabilities.
    pub(crate) fn acl_verdict(
        creds: &Credentials,
        acl: &crate::fs::acl::Acl,
        metadata: &Metadata,
        requested: u16,
        use_effective: bool,
    ) -> LxResult {
        let (uid, _) = Self::acting_fs_ids(creds, use_effective);
        let in_group = |gid| Self::acts_as_group(creds, gid, use_effective);
        if requested == 0
            || acl.permits(
                uid,
                in_group,
                metadata.uid as u32,
                metadata.gid as u32,
                metadata.mode,
                requested,
            )
        {
            return Ok(());
        }
        let is_dir = metadata.type_ == FileType::Dir;
        Self::dac_override(creds, metadata.mode, is_dir, requested, use_effective)
    }

    /// Its native AIO contexts.
    pub fn aio(&self) -> &crate::aio::AioContexts {
        &self.aio
    }

    /// Its registered io_uring descriptors (`IORING_REGISTER_RING_FDS`).
    pub fn io_uring_rings(&self) -> &crate::fs::io_uring::RegisteredRings {
        &self.io_uring_rings
    }

    /// `in_group_p()`: whether the caller acts as group `gid`.
    pub fn in_group(&self, gid: u32) -> bool {
        Self::acts_as_group(&self.credentials(), gid, true)
    }

    /// The permission bits a new file under `dir` asks for: `perm` less the
    /// umask, unless the directory has a default ACL, which takes the umask's
    /// place (`posix_acl_create`).
    pub fn create_mode(&self, dir: &Metadata, perm: u16) -> u16 {
        if crate::fs::acl::default_acl(dir.dev, dir.inode).is_some() {
            perm
        } else {
            self.apply_umask(perm)
        }
    }
}
