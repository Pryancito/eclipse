//! Idmapped mounts (`MOUNT_ATTR_IDMAP` of `mount_setattr(2)`).
//!
//! A mount can show the ids of its files through a user namespace of its
//! own, the way Linux's `mnt_idmap` does: a file the filesystem says is
//! owned by kernel id `k` is shown through the mount as
//! `idmap.down(fs.up(k))` (`make_vfsuid`), and an id written through it is
//! stored as `fs.down(idmap.up(v))` (`from_vfsuid`). `fs` is the user
//! namespace the filesystem was mounted in (`sb->s_user_ns`), the initial
//! one for anything the machine mounted.
//!
//! A kernel id the mapping leaves out is shown as the overflow id and cannot
//! be written: a create or a `chown` that would store it is `EOVERFLOW`.
//!
//! The ids are translated where every path to the filesystem passes, in the
//! mount's own inode wrapper (`flagged_fs`): `metadata`, `set_metadata`,
//! `create` and the ACL and file capability xattrs. Everything above it,
//! permission checks included, sees the ids as the mount shows them, which
//! is what Linux's `i_uid_into_vfsuid` gives its callers.

use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

use lock::Mutex;
use rcore_fs::vfs::{FileSystem, FsError, Metadata};

use crate::error::{LxError, LxResult};
use crate::process::{IdKind, UserNamespace};

/// What an idmapped mount shows for an id it does not map.
pub const INVALID_VFS_ID: u32 = u32::MAX;

/// A mount's idmapping: the namespace it shows ids through, and the one the
/// filesystem under it belongs to.
pub struct MntIdmap {
    pub map: Arc<UserNamespace>,
    pub fs: Arc<UserNamespace>,
}

impl core::fmt::Debug for MntIdmap {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "MntIdmap({:?} over {:?})", self.map, self.fs)
    }
}

impl MntIdmap {
    /// The id the filesystem's kernel id `kid` is shown as (`make_vfsuid`),
    /// if the mapping has it.
    pub fn to_vfs(&self, kind: IdKind, kid: u32) -> Option<u32> {
        let id = self.fs.up(kind, kid)?;
        self.map.down(kind, id)
    }

    /// The kernel id the filesystem stores for the shown id `vid`
    /// (`from_vfsuid`), if the mapping has it.
    pub fn from_vfs(&self, kind: IdKind, vid: u32) -> Option<u32> {
        let id = self.map.up(kind, vid)?;
        self.fs.down(kind, id)
    }

    /// [`Self::to_vfs`], or `INVALID_VFSUID` (`(u32)-1`) for one it does
    /// not map: no caller acts as it, and every namespace shows it as the
    /// overflow id ([`crate::process::LinuxProcess::view_metadata`]).
    pub fn shown(&self, kind: IdKind, kid: u32) -> u32 {
        self.to_vfs(kind, kid).unwrap_or(INVALID_VFS_ID)
    }

    /// `metadata` as the mount shows it.
    pub fn show(&self, mut md: Metadata) -> Metadata {
        md.uid = self.shown(IdKind::Uid, md.uid as u32) as usize;
        md.gid = self.shown(IdKind::Gid, md.gid as u32) as usize;
        md
    }

    /// The ids `wanted` (as the mount shows them) as the filesystem stores
    /// them, `now` being what it stores: an id left as it was shown stays
    /// what it is, even one the mapping does not have (a `chmod` of a file
    /// whose owner it does not map).
    pub fn store(&self, wanted: &Metadata, now: &Metadata) -> Result<(usize, usize), FsError> {
        let one = |kind, want: usize, have: usize| -> Result<usize, FsError> {
            if want as u32 == self.shown(kind, have as u32) {
                return Ok(have);
            }
            self.from_vfs(kind, want as u32)
                .map(|k| k as usize)
                .ok_or(FsError::ValueOverflow)
        };
        Ok((
            one(IdKind::Uid, wanted.uid, now.uid)?,
            one(IdKind::Gid, wanted.gid, now.gid)?,
        ))
    }

    /// `fsuidgid_has_mapping`: whether what the caller acts as can own a
    /// new file here.
    pub fn maps_caller(&self) -> bool {
        let (uid, gid) = crate::cgroup::current_fs_ids();
        self.from_vfs(IdKind::Uid, uid).is_some() && self.from_vfs(IdKind::Gid, gid).is_some()
    }

    /// Whether two mappings map every id the same way (`ovl` with
    /// `index=on` asks it of layers on one filesystem).
    pub fn same_as(&self, other: &MntIdmap) -> bool {
        (Arc::ptr_eq(&self.map, &other.map) || self.map.same_maps(&other.map))
            && Arc::ptr_eq(&self.fs, &other.fs)
    }
}

/// Where a mount keeps its idmapping: a flag read on every call through the
/// mount, the mapping itself only behind it.
#[derive(Default)]
pub struct Slot {
    set: AtomicBool,
    map: Mutex<Option<Arc<MntIdmap>>>,
}

impl core::fmt::Debug for Slot {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{:?}", self.get())
    }
}

impl Slot {
    pub fn is_set(&self) -> bool {
        self.set.load(Ordering::Acquire)
    }

    pub fn get(&self) -> Option<Arc<MntIdmap>> {
        if !self.is_set() {
            return None;
        }
        self.map.lock().clone()
    }

    pub fn set(&self, map: Arc<MntIdmap>) {
        *self.map.lock() = Some(map);
        self.set.store(true, Ordering::Release);
    }

    pub fn duplicate(&self) -> Self {
        let slot = Slot::default();
        if let Some(m) = self.get() {
            slot.set(m);
        }
        slot
    }
}

/// The mount line with `idmapped` in it for an idmapped mount, as Linux's
/// `show_mnt_opts` adds it.
pub fn with_idmapped_word(line: String, idmapped: bool) -> String {
    let has = line.split(',').any(|w| w == "idmapped");
    match (idmapped, has) {
        (true, false) if line.is_empty() => String::from("idmapped"),
        (true, false) => alloc::format!("{},idmapped", line),
        (false, true) => line
            .split(',')
            .filter(|w| *w != "idmapped")
            .collect::<Vec<_>>()
            .join(","),
        _ => line,
    }
}

lazy_static::lazy_static! {
    /// The user namespace each filesystem mounted from inside one belongs to
    /// (`sb->s_user_ns`); one that is not here belongs to the machine's.
    static ref OWNERS: Mutex<Vec<(Weak<dyn FileSystem>, Arc<UserNamespace>)>> =
        Mutex::new(Vec::new());
}

/// `fs` was made by a mount inside `ns`.
pub fn note_owner(fs: &Arc<dyn FileSystem>, ns: &Arc<UserNamespace>) {
    if ns.is_initial() {
        return;
    }
    let mut owners = OWNERS.lock();
    owners.retain(|(w, _)| w.strong_count() > 0);
    owners.push((Arc::downgrade(fs), ns.clone()));
}

/// The user namespace `fs` belongs to.
pub fn owner_of(fs: &Arc<dyn FileSystem>) -> Arc<UserNamespace> {
    let owners = OWNERS.lock();
    owners
        .iter()
        .find(|(w, _)| core::ptr::eq(Weak::as_ptr(w) as *const u8, Arc::as_ptr(fs) as *const u8))
        .map(|(_, ns)| ns.clone())
        .unwrap_or_else(UserNamespace::initial)
}

/// `FS_ALLOW_IDMAP`: the types whose mounts can be idmapped.
pub fn type_allows(fstype: &str) -> bool {
    matches!(
        fstype.to_ascii_lowercase().as_str(),
        "tmpfs" | "btrfs" | "overlay" | "ext4" | "xfs" | "vfat" | "msdos" | "eclipsefs"
    )
}

/// `build_mount_idmapped` + `can_idmap_mount`: the mapping the user
/// namespace `map` gives a mount of `fstype` over the filesystem `fs`,
/// asked by credentials that hold `CAP_SYS_ADMIN` over a namespace when
/// `admin` says so. `already` is whether the mount is idmapped already.
pub fn prepare(
    map: Arc<UserNamespace>,
    fs: &Arc<dyn FileSystem>,
    fstype: &str,
    already: bool,
    admin: &dyn Fn(&Arc<UserNamespace>) -> bool,
) -> LxResult<Arc<MntIdmap>> {
    // The initial idmapping is no idmapping.
    if map.is_initial() {
        return Err(LxError::EPERM);
    }
    if !admin(&map) {
        return Err(LxError::EPERM);
    }
    let owner = owner_of(fs);
    if Arc::ptr_eq(&owner, &map) {
        return Err(LxError::EINVAL);
    }
    if already {
        return Err(LxError::EPERM);
    }
    if !type_allows(fstype) {
        return Err(LxError::EINVAL);
    }
    if !admin(&owner) {
        return Err(LxError::EPERM);
    }
    Ok(Arc::new(MntIdmap { map, fs: owner }))
}

/// The mount of `table` a file at `path` is on: the last one recorded at
/// the longest target above it.
fn covering<'a>(table: &'a [super::MountEntry], path: &str) -> Option<&'a super::MountEntry> {
    table
        .iter()
        .filter(|m| super::path_is_under(path, &m.target))
        // The last recorded of the longest: what is on top there.
        .max_by_key(|m| m.target.len())
}

/// Credentials of `proc` hold `CAP_SYS_ADMIN` over `ns`.
fn admin_of(proc: &crate::process::LinuxProcess) -> impl Fn(&Arc<UserNamespace>) -> bool + '_ {
    move |ns| {
        proc.credentials()
            .ns_capable(ns, crate::process::CAP_SYS_ADMIN)
    }
}

/// `mount_setattr(MOUNT_ATTR_IDMAP)` of the mount `fsmount` made: made now
/// if it is not yet, and idmapped from now on.
pub fn idmap_detached(
    proc: &crate::process::LinuxProcess,
    d: &super::mount_fd::DetachedMount,
    map: Arc<UserNamespace>,
) -> LxResult<()> {
    let fstype = match d.pending.lock().clone() {
        Some(super::mount_fd::Pending::New { fstype, .. }) => fstype,
        _ => return Err(LxError::EINVAL),
    };
    let built = d.build(proc)?.ok_or(LxError::EINVAL)?;
    let fs = built.mount_fs().inner_fs();
    let state = super::flagged_fs::state_of(&fs).ok_or(LxError::EINVAL)?;
    let (raw, already) = super::flagged_fs::unwrap_chain(&fs);
    let m = prepare(map, &raw, &fstype, already, &admin_of(proc))?;
    state.set_idmap(m);
    Ok(())
}

/// The mount of its own `open_tree(OPEN_TREE_CLONE)` makes of the tree whose
/// root is `root`: no flags of its own, but another mount, so a link or a
/// rename between it and the tree it copies is `EXDEV`, and an idmapping
/// given to it is its own. The filesystem must be kept for as long as the
/// copy's descriptor is.
pub fn clone_mount(root: &Arc<dyn rcore_fs::vfs::INode>) -> Arc<dyn FileSystem> {
    let state = Arc::new(super::mount_state::MountState::from_options(0, ""));
    super::flagged_fs::wrap_fs_at(root.fs(), root.clone(), state)
}

/// `mount_setattr(MOUNT_ATTR_IDMAP)` of the copy `open_tree(OPEN_TREE_CLONE)`
/// made of the tree at `path`, `mount` being the copy's mount
/// ([`clone_mount`]): idmapped from now on. The mapping comes back for the
/// mount the copy becomes where it is attached.
pub fn idmap_clone(
    proc: &crate::process::LinuxProcess,
    mount: &Arc<dyn FileSystem>,
    path: &str,
    recursive: bool,
    map: Arc<UserNamespace>,
) -> LxResult<Arc<MntIdmap>> {
    let state = super::flagged_fs::state_of(mount).ok_or(LxError::EINVAL)?;
    let path = super::mount_ops::normalize_target(path);
    let (fstype, entry_idmapped) = {
        let mnt_ns = proc.mnt_ns();
        let table = mnt_ns.table().lock();
        let top = covering(&table, &path).ok_or(LxError::EINVAL)?;
        // `mount_setattr_prepare` asks it of every mount of the tree.
        if recursive
            && table.iter().any(|m| {
                m.target != path
                    && super::path_is_under(&m.target, &path)
                    && !type_allows(&m.fstype)
            })
        {
            return Err(LxError::EINVAL);
        }
        (top.fstype.clone(), top.state.is_idmapped())
    };
    // What the copy wraps is a node of the mount it copies.
    let inner = super::flagged_fs::inner_root(mount).ok_or(LxError::EINVAL)?;
    let node = (&*inner as &dyn core::any::Any)
        .downcast_ref::<rcore_fs_mountfs::MNode>()
        .ok_or(LxError::EINVAL)?;
    let (raw, chain_idmapped) = super::flagged_fs::unwrap_chain(&node.backing_fs());
    let m = prepare(
        map,
        &raw,
        &fstype,
        state.is_idmapped() || entry_idmapped || chain_idmapped,
        &admin_of(proc),
    )?;
    state.set_idmap(m.clone());
    Ok(m)
}

/// The copy attached at `target` shows its ids through `m`: the mount there
/// and, for a copy of a whole tree, every mount under it.
pub fn attach_idmap(ns: &super::MountNamespace, target: &str, recursive: bool, m: &Arc<MntIdmap>) {
    let target = super::mount_ops::normalize_target(target);
    let mut table = ns.table().lock();
    let Some(top) = table.iter().rposition(|e| e.target == target) else {
        return;
    };
    let mut picked = alloc::vec![top];
    if recursive {
        picked.extend(table.iter().enumerate().filter_map(|(i, e)| {
            (e.target != target && super::path_is_under(&e.target, &target)).then_some(i)
        }));
    }
    for i in picked {
        let e = &mut table[i];
        if !e.state.is_idmapped() {
            e.state.set_idmap(m.clone());
            e.options = with_idmapped_word(core::mem::take(&mut e.options), true);
        }
    }
}

/// The idmapping of the mount `inode` was reached through, if it has one.
pub fn idmap_of(inode: &Arc<dyn rcore_fs::vfs::INode>) -> Option<Arc<MntIdmap>> {
    let fs = match (&**inode as &dyn core::any::Any).downcast_ref::<rcore_fs_mountfs::MNode>() {
        Some(node) => node.backing_fs(),
        // Only a flagged inode is on a mount of its own; any other may have
        // outlived its filesystem.
        None if super::flagged_fs::inner_of(inode).is_some() => inode.fs(),
        None => return None,
    };
    super::flagged_fs::state_of(&fs)?.idmap()
}

/// `ovl_get_layers` with `index=on`: lower layers on one filesystem must
/// show its ids the same way.
pub fn check_index_layers(lowers: &[Arc<dyn rcore_fs::vfs::INode>]) -> LxResult<()> {
    let mut seen: Vec<(usize, Option<Arc<MntIdmap>>)> = Vec::new();
    for l in lowers {
        let dev = l.metadata()?.dev;
        let map = idmap_of(l);
        for (d, m) in &seen {
            let same = match (m, &map) {
                (None, None) => true,
                (Some(a), Some(b)) => a.same_as(b),
                _ => false,
            };
            if *d == dev && !same {
                return Err(LxError::EINVAL);
            }
        }
        seen.push((dev, map));
    }
    Ok(())
}

/// `FSCONFIG_CMD_CREATE` of an overlay context with `options`: what
/// [`check_index_layers`] refuses is refused there already, as Linux's
/// `vfs_get_tree` does it.
pub fn check_overlay_create(
    proc: &crate::process::LinuxProcess,
    fstype: &str,
    options: &[String],
) -> LxResult<()> {
    if !fstype.eq_ignore_ascii_case("overlay") || !options.iter().any(|o| o == "index=on") {
        return Ok(());
    }
    let mut lowers = Vec::new();
    for o in options {
        let paths: Vec<&str> = if let Some(p) = o.strip_prefix("lowerdir+=") {
            alloc::vec![p]
        } else if let Some(p) = o.strip_prefix("lowerdir=") {
            p.split(':').filter(|p| !p.is_empty()).collect()
        } else {
            continue;
        };
        for p in paths {
            lowers.push(proc.lookup_inode(p)?);
        }
    }
    check_index_layers(&lowers)
}

#[cfg(test)]
mod tests;
