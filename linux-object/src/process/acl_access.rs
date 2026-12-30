//! The ACL half of `generic_permission`, the mode a new file asks for under
//! a default ACL (through the idmap of the mount a file was reached by), and
//! two small accessors of [`LinuxProcess`].

use alloc::sync::Arc;
use rcore_fs::vfs::{FileType, INode, Metadata};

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
        let owner = (metadata.uid as u32, metadata.gid as u32);
        Self::dac_override(
            creds,
            owner,
            metadata.mode,
            is_dir,
            requested,
            use_effective,
        )
    }

    /// [`Self::check_access`] of a file reached as `inode`: an idmapped
    /// mount shows the ACL's ids the way it shows the owner's.
    pub fn check_access_of(
        &self,
        inode: &Arc<dyn INode>,
        metadata: &Metadata,
        requested: u16,
        use_effective: bool,
    ) -> LxResult {
        let map = crate::fs::idmap::idmap_of(inode);
        self.check_access_through(metadata, map.as_deref(), requested, use_effective)
    }

    pub(super) fn check_access_through(
        &self,
        metadata: &Metadata,
        map: Option<&crate::fs::idmap::MntIdmap>,
        requested: u16,
        use_effective: bool,
    ) -> LxResult {
        let creds = self.credentials();
        if let Some(acl) = crate::fs::acl::access_acl(metadata.dev, metadata.inode) {
            let acl = match map {
                Some(m) => Arc::new(acl.through(m)),
                None => acl,
            };
            return Self::acl_verdict(&creds, &acl, metadata, requested, use_effective);
        }
        Self::access_verdict(
            &creds,
            metadata.uid as u32,
            metadata.gid as u32,
            metadata.mode,
            metadata.type_ == FileType::Dir,
            requested,
            use_effective,
        )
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
        // `vfs_prepare_mode`: `mode_strip_sgid` comes BEFORE the umask, so
        // `S_ISGID | S_IXGRP` asked for in a set-group-ID directory by a
        // caller outside its group loses `S_ISGID` even when the umask then
        // takes `S_IXGRP` (xfstests generic/696). `initialize_created_metadata`
        // only sees the mode after the mask.
        let perm = if perm & 0o2010 == 0o2010 && dir.mode & 0o2000 != 0 {
            let creds = self.credentials();
            if Self::acts_as_group(&creds, dir.gid as u32, true) || creds.capable(super::CAP_FSETID)
            {
                perm
            } else {
                perm & !0o2000
            }
        } else {
            perm
        };
        if crate::fs::acl::default_acl(dir.dev, dir.inode).is_some() {
            perm
        } else {
            self.apply_umask(perm)
        }
    }
}
