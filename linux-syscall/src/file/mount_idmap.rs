//! `MOUNT_ATTR_IDMAP` of `mount_setattr(2)` and `open_tree_attr(2)`: an
//! idmapped mount (`linux_object::fs::idmap`).
//!
//! Only a mount nobody sees yet takes an idmapping: the one `fsmount` made,
//! or the copy `open_tree(OPEN_TREE_CLONE)` made, whose mounts keep it where
//! `move_mount` puts them.

use super::*;
use alloc::string::String;
use linux_object::fs::mount_fd::{in_tree, kept_path, DetachedMount};
use linux_object::process::UserNamespace;

const MOUNT_ATTR_IDMAP: u64 = 0x0010_0000;
const MOUNT_ATTR_SIZE_VER0: usize = 32;

/// The user namespace `struct mount_attr` at `uattr` asks the mount to be
/// idmapped through, `None` when it does not (`build_mount_idmapped`). Read
/// after [`super::mount_api`]'s checks of the rest of it.
pub(super) fn read_idmap(
    sc: &Syscall<'_>,
    uattr: UserInPtr<u8>,
    size: usize,
) -> LxResult<Option<Arc<UserNamespace>>> {
    if !(MOUNT_ATTR_SIZE_VER0..=4096).contains(&size) {
        return Ok(None);
    }
    let bytes = uattr.read_array(MOUNT_ATTR_SIZE_VER0)?;
    let word = |i: usize| {
        u64::from_ne_bytes(core::convert::TryInto::try_into(&bytes[i * 8..i * 8 + 8]).unwrap())
    };
    let (set, clr, userns_fd) = (word(0), word(1), word(3));
    if (set | clr) & MOUNT_ATTR_IDMAP == 0 {
        return Ok(None);
    }
    // An idmapping is given, never taken away.
    if clr & MOUNT_ATTR_IDMAP != 0 {
        return Err(LxError::EINVAL);
    }
    if userns_fd > i32::MAX as u64 {
        return Err(LxError::EINVAL);
    }
    let file = sc
        .linux_process()
        .get_file_like(FileDesc::from(userns_fd as usize))?;
    let inode = file.downcast_ref::<File>().map(|f| f.inode());
    match inode.as_ref().and_then(linux_object::fs::nsfs_target) {
        Some(linux_object::fs::NsRef::User(ns)) => Ok(Some(ns)),
        _ => Err(LxError::EINVAL),
    }
}

impl Syscall<'_> {
    /// Idmap through `map` the detached mount `file` is, or the mount at
    /// `target` (a path in a copy nowhere yet; empty for `file` itself).
    /// `EINVAL` for a mount that is somewhere already: what has been seen
    /// keeps the ids it showed.
    pub(super) fn idmap_on(
        &self,
        target: &str,
        file: Option<&Arc<dyn FileLike>>,
        map: Arc<UserNamespace>,
        recursive: bool,
    ) -> LxResult<()> {
        let proc = self.linux_process();
        let mut path = String::from(target);
        if let Some(f) = file {
            if let Ok(d) = f.clone().downcast_arc::<DetachedMount>() {
                return linux_object::fs::idmap::idmap_detached(proc, &d, map);
            }
            if target.is_empty() {
                let f = f
                    .clone()
                    .downcast_arc::<File>()
                    .map_err(|_| LxError::EINVAL)?;
                path = kept_path(f.path());
            }
        }
        let (built, below) = in_tree(&path).ok_or(LxError::EINVAL)?;
        linux_object::fs::idmap::idmap_tree(proc, &built, &below, recursive, map)
    }
}
