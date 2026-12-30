//! `MOUNT_ATTR_IDMAP` of `mount_setattr(2)` and `open_tree_attr(2)`: an
//! idmapped mount (`linux_object::fs::idmap`).
//!
//! Only a mount nobody sees yet takes an idmapping: the one `fsmount` made,
//! or the copy `open_tree(OPEN_TREE_CLONE)` made. The `fsmount` one is made
//! now and idmapped; the copy becomes a mount of its own, which the
//! descriptor holds from then on, and the mount it becomes when it is
//! attached is idmapped the same way.

use super::mount_api::{same_file, CLONES};
use super::*;
use alloc::sync::Weak;
use alloc::vec::Vec;
use linux_object::fs::idmap::MntIdmap;
use linux_object::fs::mount_fd::{DetachedMount, Pending};
use linux_object::process::UserNamespace;
use lock::Mutex;
use rcore_fs::vfs::FileSystem;

const MOUNT_ATTR_IDMAP: u64 = 0x0010_0000;
const MOUNT_ATTR_SIZE_VER0: usize = 32;

lazy_static::lazy_static! {
    /// The mount of its own each copy is, for as long as its descriptor.
    static ref CLONE_MOUNTS: Mutex<Vec<(Weak<dyn FileLike>, Arc<dyn FileSystem>)>> =
        Mutex::new(Vec::new());
    /// The copies given an idmapping, until they are attached.
    static ref CLONE_IDMAPS: Mutex<Vec<(Weak<dyn FileLike>, Arc<MntIdmap>)>> =
        Mutex::new(Vec::new());
}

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
    /// Idmap the detached mount `file` is (`fd` its descriptor, when the
    /// call named it by itself) through `map`. `EINVAL` for a mount that is
    /// somewhere already: what has been seen keeps the ids it showed.
    pub(super) fn idmap_on(
        &self,
        fd: Option<FileDesc>,
        file: Option<&Arc<dyn FileLike>>,
        map: Arc<UserNamespace>,
        recursive: bool,
    ) -> LxResult<()> {
        let proc = self.linux_process();
        let file = file.ok_or(LxError::EINVAL)?;
        if let Ok(d) = file.clone().downcast_arc::<DetachedMount>() {
            return linux_object::fs::idmap::idmap_detached(proc, &d, map);
        }
        let (path, tree_recursive) = {
            let clones = CLONES.lock();
            match clones.iter().find(|(w, _)| same_file(file, w)) {
                Some((
                    _,
                    Pending::Tree {
                        path, recursive, ..
                    },
                )) => (path.clone(), *recursive),
                _ => return Err(LxError::EINVAL),
            }
        };
        let _ = fd;
        let mount = {
            let mounts = CLONE_MOUNTS.lock();
            mounts
                .iter()
                .find(|(w, _)| same_file(file, w))
                .map(|(_, m)| m.clone())
                .ok_or(LxError::EINVAL)?
        };
        let m = linux_object::fs::idmap::idmap_clone(
            proc,
            &mount,
            &path,
            recursive && tree_recursive,
            map,
        )?;
        let mut maps = CLONE_IDMAPS.lock();
        maps.retain(|(w, _)| w.strong_count() > 0);
        maps.push((Arc::downgrade(file), m));
        Ok(())
    }
}

/// Keep the mount of its own the copy `file` is
/// (`linux_object::fs::idmap::clone_mount`) for as long as the descriptor.
pub(super) fn keep_clone_mount(file: &Arc<dyn FileLike>, mount: Arc<dyn FileSystem>) {
    let mut mounts = CLONE_MOUNTS.lock();
    mounts.retain(|(w, _)| w.strong_count() > 0);
    mounts.push((Arc::downgrade(file), mount));
}

/// The copy `file` was attached at `target`: the mount there shows its ids
/// as the copy did.
pub(super) fn attach(proc: &LinuxProcess, file: &Arc<dyn FileLike>, target: &str) {
    let m = {
        let mut maps = CLONE_IDMAPS.lock();
        let Some(i) = maps.iter().position(|(w, _)| same_file(file, w)) else {
            return;
        };
        maps.remove(i).1
    };
    linux_object::fs::idmap::attach_idmap(&proc.mnt_ns(), target, true, &m);
}
