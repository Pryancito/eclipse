//! overlayfs: one directory tree made of several (`Documentation/
//! filesystems/overlayfs.rst`).
//!
//! An overlay shows a stack of directories as one: the **upper** layer,
//! which takes every change, over one or more read-only **lower** layers.
//! A name is looked up from the top down. A regular file, a link or a
//! device is the topmost one found; a directory is *merged*: its listing is
//! the union of the directories of that name in every layer, down to one
//! that is marked opaque. A name the upper layer removed is a **whiteout**
//! there (a character device 0:0), which hides every layer below. A file of
//! a lower layer that is changed is first **copied up**: made in the upper
//! layer with the same data, owner, mode, times and extended attributes, and
//! everything from then on is the upper copy's.
//!
//! What is kept on the layers is what Linux keeps, so a tree written by one
//! is read the same way by the other: whiteouts are 0:0 character devices,
//! an opaque directory has `trusted.overlay.opaque` (`user.overlay.opaque`
//! with `userxattr`) set to `y`, and the scratch directory of the upper
//! layer is `<workdir>/work`.
//!
//! As with `redirect_dir=off` (Linux's default build), a directory that has
//! anything in a lower layer is not renamed: that is `EXDEV`, which `mv`
//! answers by copying.
//!
//! Numbers (`ovl_map_dev_ino`): when every layer is on one filesystem, an
//! object is the overlay's device and the number its file has there (the
//! lower file's, for one that was copied up). Otherwise a directory is the
//! overlay's device and a number of the overlay's own, and anything else is
//! the device and number of the file under it.
//!
//! The modules: [`node`] (the inodes and every operation on them),
//! [`copy_up`] and [`options`].

mod copy_up;
mod node;
mod options;
#[cfg(test)]
mod tests;

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use lock::Mutex;
use rcore_fs::vfs::{
    FileSystem, FileType, FsError, FsInfo, INode, Metadata, Result, XattrCall, XattrOut,
};

pub use node::OvlNode;
pub use options::{parse, OvlOptions};

/// `OVERLAYFS_SUPER_MAGIC`.
pub const OVERLAYFS_SUPER_MAGIC: u64 = 0x794c_7630;

/// `FILESYSTEM_MAX_STACK_DEPTH`: an overlay may have an overlay as a lower
/// layer, and that one none.
pub const MAX_STACK_DEPTH: usize = 2;

/// The layers of an overlay, looked up already.
pub struct Layers {
    pub upper: Option<Arc<dyn INode>>,
    /// The `workdir` the caller named (the overlay works in `work` below it).
    pub work: Option<Arc<dyn INode>>,
    pub lowers: Vec<Arc<dyn INode>>,
}

/// An overlay filesystem.
pub struct OvlFs {
    upper: Option<Arc<dyn INode>>,
    /// `<workdir>/work`.
    work: Option<Arc<dyn INode>>,
    /// How deep it stacks: 1 over ordinary filesystems.
    depth: usize,
    /// The device every directory of it (and, over one filesystem,
    /// everything) is.
    dev: usize,
    /// Every layer is on one filesystem.
    samefs: bool,
    /// `trusted.overlay.` or, with `userxattr`, `user.overlay.`.
    prefix: &'static str,
    /// Who the mounter was: whiteouts are theirs.
    owner: (usize, usize),
    /// Whether the mounter may write a `user.*` attribute of an upper
    /// directory with this metadata (`xattr_permission` for its
    /// credentials): with `userxattr` the overlay writes its own attributes
    /// as the mounter, so a sticky directory of somebody else refuses them.
    may_mark: spin::Once<MarkGuard>,
    /// Whether the credentials the overlay acts with (`override_creds`)
    /// hold CAP_MKNOD: device nodes are made in the upper layer with them.
    may_mknod: core::sync::atomic::AtomicBool,
    root: Arc<OvlNode>,
    /// The number of each object, by what it is in its layer
    /// (`node_identity`): a file copied up keeps the number it had.
    ids: Mutex<BTreeMap<(usize, usize), usize>>,
    /// The (dev, ino) each upper copy was made from (by the copy's
    /// identity): what its numbers stay, also once its node is gone and it
    /// is looked up again.
    origins: Mutex<BTreeMap<(usize, usize), (usize, usize)>>,
    next_id: AtomicUsize,
    /// Names of scratch files in `work`.
    tmp_seq: AtomicUsize,
    /// A `sync` of it is under way. The upper layer's mount holds this
    /// overlay as one of its own mounts more often than not, and its sync
    /// syncs every mount it holds: without this, each asked the other
    /// until the stack ran out.
    syncing: AtomicBool,
}

/// Why a set of layers cannot be an overlay: `EINVAL` (`ENOTDIR` for a
/// layer that is not a directory).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayerError {
    Invalid,
    NotDir,
}

fn is_dir(inode: &Arc<dyn INode>) -> bool {
    inode.metadata().map_or(false, |m| m.type_ == FileType::Dir)
}

/// The overlay below `inode`, if it is in one.
fn overlay_of(inode: &Arc<dyn INode>) -> Option<Arc<OvlFs>> {
    inode.downcast_ref::<OvlNode>().and_then(|n| n.ovl())
}

/// Is `below` the directory `above` or under it? Walked up by `..`.
fn is_under(below: &Arc<dyn INode>, above: &Arc<dyn INode>) -> bool {
    let Some(target) = above.node_identity() else {
        return false;
    };
    let mut at = below.clone();
    for _ in 0..4096 {
        if at.node_identity() == Some(target) {
            return true;
        }
        let Ok(up) = at.find("..") else {
            return false;
        };
        if up.node_identity() == at.node_identity() {
            return false;
        }
        at = up;
    }
    false
}

impl OvlFs {
    /// The overlay of `layers`, as `ovl_fill_super` checks and makes it.
    ///
    /// `owner` is the mounter's `(fsuid, fsgid)`.
    pub fn new(
        layers: Layers,
        opts: &OvlOptions,
        owner: (usize, usize),
    ) -> core::result::Result<Arc<Self>, LayerError> {
        if layers.lowers.is_empty() {
            return Err(LayerError::Invalid);
        }
        // Without an upper layer there have to be two layers below, data
        // ones counted (`ovl_fs_params_verify` counts every lower).
        if layers.upper.is_none() && layers.lowers.len() + opts.data.len() < 2 {
            return Err(LayerError::Invalid);
        }
        let all = layers.lowers.iter().chain(layers.upper.iter());
        for l in all.clone() {
            if !is_dir(l) {
                return Err(LayerError::NotDir);
            }
        }
        // `ovl_get_upper`: an overlay cannot take changes for another.
        if layers
            .upper
            .as_ref()
            .is_some_and(|u| overlay_of(u).is_some())
        {
            return Err(LayerError::Invalid);
        }
        let depth = all
            .clone()
            .filter_map(overlay_of)
            .map(|o| o.depth)
            .max()
            .unwrap_or(0)
            + 1;
        if depth > MAX_STACK_DEPTH {
            return Err(LayerError::Invalid);
        }
        let work = match (&layers.upper, &layers.work) {
            (Some(upper), Some(work)) => {
                if !is_dir(work) {
                    return Err(LayerError::NotDir);
                }
                // `ovl_get_workdir`: under the same mount, and neither in
                // the other.
                if !Arc::ptr_eq(&upper.fs(), &work.fs()) {
                    return Err(LayerError::Invalid);
                }
                if is_under(work, upper) || is_under(upper, work) {
                    return Err(LayerError::Invalid);
                }
                Some(work_dir(work).map_err(|_| LayerError::Invalid)?)
            }
            (Some(_), None) => return Err(LayerError::Invalid),
            // `workdir` without `upperdir` is ignored.
            (None, _) => None,
        };
        let devs: Vec<usize> = all
            .clone()
            .filter_map(|l| l.metadata().ok().map(|m| m.dev))
            .collect();
        let samefs = devs.windows(2).all(|w| w[0] == w[1]);
        let prefix = if opts.userxattr {
            "user.overlay."
        } else {
            "trusted.overlay."
        };
        let fs = Arc::new_cyclic(|me: &Weak<OvlFs>| {
            let root = OvlNode::root(me.clone(), layers.upper.clone(), layers.lowers.clone());
            OvlFs {
                upper: layers.upper.clone(),
                work,
                depth,
                dev: rcore_fs::vfs::anon_dev(),
                samefs,
                prefix,
                owner,
                may_mark: spin::Once::new(),
                may_mknod: core::sync::atomic::AtomicBool::new(true),
                root,
                ids: Mutex::new(BTreeMap::new()),
                origins: Mutex::new(BTreeMap::new()),
                next_id: AtomicUsize::new(2),
                tmp_seq: AtomicUsize::new(0),
                syncing: AtomicBool::new(false),
            }
        });
        // The root's lower directories are what they are, opaque or not.
        Ok(fs)
    }

    /// Whether the overlay takes changes at all.
    pub fn writable(&self) -> bool {
        self.upper.is_some()
    }

    /// The number of the object `identity` names in its layer, made when
    /// first asked.
    fn id_of(&self, identity: Option<(usize, usize)>) -> usize {
        let Some(key) = identity else {
            return self.next_id.fetch_add(1, Ordering::Relaxed);
        };
        let mut ids = self.ids.lock();
        *ids.entry(key)
            .or_insert_with(|| self.next_id.fetch_add(1, Ordering::Relaxed))
    }

    /// `identity` (a copy made in the upper layer) is the object `id`.
    fn alias_id(&self, identity: Option<(usize, usize)>, id: usize) {
        if let Some(key) = identity {
            self.ids.lock().insert(key, id);
        }
    }

    /// `identity` (an upper copy) was made from `origin`.
    fn set_origin(&self, identity: Option<(usize, usize)>, origin: (usize, usize)) {
        if let Some(key) = identity {
            self.origins.lock().insert(key, origin);
        }
    }

    /// `identity` is a new upper object: whatever an earlier one with the
    /// same numbers (now gone) was is not its own.
    fn forget(&self, identity: Option<(usize, usize)>) {
        if let Some(key) = identity {
            self.ids.lock().remove(&key);
            self.origins.lock().remove(&key);
        }
    }

    /// What the upper object `identity` was copied up from, if it was.
    fn origin_of(&self, identity: Option<(usize, usize)>) -> Option<(usize, usize)> {
        self.origins.lock().get(&identity?).copied()
    }

    fn xattr_name(&self, what: &str) -> String {
        let mut s = String::from(self.prefix);
        s.push_str(what);
        s
    }

    /// Is `name` one of the overlay's own attributes (any spelling of it)?
    fn own_xattr(&self, name: &str) -> bool {
        name.starts_with("trusted.overlay.") || name.starts_with(self.prefix)
    }

    /// Is `dir` (a directory of a layer) marked opaque?
    fn is_opaque(&self, dir: &Arc<dyn INode>) -> bool {
        matches!(
            dir.xattr(XattrCall::Get(&self.xattr_name("opaque"))),
            Some(Ok(XattrOut::Value(v))) if v.as_slice() == b"y"
        )
    }

    /// Mark `dir` (of the upper layer) opaque. A layer without attributes
    /// cannot be told, as on Linux with no xattr support.
    /// Whether the overlay's credentials may make device nodes.
    pub fn set_may_mknod(&self, may: bool) {
        self.may_mknod.store(may, Ordering::Relaxed);
    }

    pub(crate) fn may_mknod(&self) -> bool {
        self.may_mknod.load(Ordering::Relaxed)
    }

    /// Set what [`OvlFs::may_mark`] asks; once, at mount.
    pub fn set_mark_guard(&self, guard: MarkGuard) {
        self.may_mark.call_once(|| guard);
    }

    fn set_opaque(&self, dir: &Arc<dyn INode>) -> Result<()> {
        if self.prefix.starts_with("user.") {
            if let Some(may) = self.may_mark.get() {
                if !may(&dir.metadata()?) {
                    return Err(FsError::NotPermitted);
                }
            }
        }
        let name = self.xattr_name("opaque");
        match dir.xattr(XattrCall::Set {
            name: &name,
            value: b"y",
            flags: 0,
        }) {
            Some(Err(e)) => Err(e),
            _ => Ok(()),
        }
    }

    /// The scratch name of the next copy.
    fn tmp_name(&self) -> String {
        alloc::format!("#ovl{:x}", self.tmp_seq.fetch_add(1, Ordering::Relaxed))
    }
}

/// See [`OvlFs::set_mark_guard`].
pub type MarkGuard = alloc::boxed::Box<dyn Fn(&Metadata) -> bool + Send + Sync>;

/// `ovl_workdir_create`: `<workdir>/work`, made empty.
fn work_dir(workdir: &Arc<dyn INode>) -> Result<Arc<dyn INode>> {
    match workdir.find("work") {
        Ok(w) if is_dir(&w) => {
            clear_tree(&w)?;
            Ok(w)
        }
        Ok(_) => {
            workdir.unlink("work")?;
            workdir.create("work", FileType::Dir, 0)
        }
        Err(FsError::EntryNotFound) => workdir.create("work", FileType::Dir, 0),
        Err(e) => Err(e),
    }
}

/// Remove everything below `dir`.
fn clear_tree(dir: &Arc<dyn INode>) -> Result<()> {
    for name in names_of(dir)? {
        let child = dir.find(&name)?;
        if is_dir(&child) {
            clear_tree(&child)?;
        }
        dir.unlink(&name)?;
    }
    Ok(())
}

/// The names in `dir` but `.` and `..`, with what each is.
fn listing(dir: &Arc<dyn INode>) -> Result<Vec<(String, FileType, usize)>> {
    if let Some(entries) = dir.entries() {
        let entries = entries?;
        let mut out = Vec::with_capacity(entries.len());
        for i in 0..entries.len() {
            if let Some(e) = entries.get(i) {
                if e.name != "." && e.name != ".." {
                    out.push((e.name, e.type_, e.inode));
                }
            }
        }
        return Ok(out);
    }
    let mut out = Vec::new();
    for i in 2.. {
        match dir.get_entry_with_metadata(i) {
            Ok((m, name)) => {
                if name != "." && name != ".." {
                    out.push((name, m.type_, m.inode));
                }
            }
            Err(FsError::EntryNotFound) => break,
            Err(e) => return Err(e),
        }
    }
    Ok(out)
}

fn names_of(dir: &Arc<dyn INode>) -> Result<Vec<String>> {
    Ok(listing(dir)?.into_iter().map(|(n, _, _)| n).collect())
}

/// `ovl_is_whiteout`: a character device 0:0.
pub(crate) fn is_whiteout(m: &Metadata) -> bool {
    m.type_ == FileType::CharDevice && m.rdev == 0
}

impl FileSystem for OvlFs {
    fn sync(&self) -> Result<()> {
        let Some(u) = &self.upper else {
            return Ok(());
        };
        if self.syncing.swap(true, Ordering::Acquire) {
            return Ok(());
        }
        let done = u.fs().sync();
        self.syncing.store(false, Ordering::Release);
        done
    }

    fn root_inode(&self) -> Arc<dyn INode> {
        self.root.clone()
    }

    /// `ovl_statfs`: the upper layer's (the topmost lower one's without),
    /// as an overlay.
    fn info(&self) -> FsInfo {
        let top = self.root.top();
        let mut info = top.fs().info();
        info.ftype = OVERLAYFS_SUPER_MAGIC;
        info
    }

    fn updates_atime(&self) -> bool {
        self.upper.as_ref().is_some_and(|u| u.fs().updates_atime())
    }

    fn as_any_ref(&self) -> Option<&dyn core::any::Any> {
        Some(self)
    }
}

/// `ovl_open`: a regular file of an overlay opened for writing (or to be
/// truncated) is copied up now, even if nothing is ever written to it.
pub fn copy_up_for_write(inode: &Arc<dyn INode>) -> Result<()> {
    match inode.downcast_ref::<OvlNode>() {
        Some(n) => n.copy_up(),
        None => Ok(()),
    }
}

/// `ovl_set_or_remove_acl`: whether removing the attribute `name` of
/// `inode` is `ENODATA` because it is an overlay object that was never
/// copied up and its lower layer does not have it either. Removing an
/// absent ACL elsewhere does nothing and succeeds.
pub fn lower_only_lacks(inode: &Arc<dyn INode>, name: &str) -> bool {
    match inode.downcast_ref::<OvlNode>() {
        Some(n) => {
            n.upper().is_none() && !matches!(n.top().xattr(XattrCall::Get(name)), Some(Ok(_)))
        }
        None => false,
    }
}
