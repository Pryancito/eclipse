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
mod marks;
#[cfg(test)]
mod marks_tests;
mod node;
mod options;
#[cfg(test)]
mod tests;

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::convert::TryInto;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use lock::Mutex;
use rcore_fs::vfs::{
    FileSystem, FileType, FsError, FsInfo, INode, Metadata, Result, XattrCall, XattrOut,
};

pub use node::OvlNode;
pub use options::{parse, OvlOptions, Redirect};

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
    /// The data-only layers (`datadir+=`, `::`), below the lower ones:
    /// only a metacopy file's data is looked up in them.
    pub data: Vec<Arc<dyn INode>>,
}

/// What is kept by the `(dev, ino)` of a real object.
type ByIdentity<T> = Mutex<BTreeMap<(usize, usize), T>>;

/// An upper or work directory in use, by `(dev, ino)`, and its overlay.
type InUse = ((usize, usize), Weak<OvlFs>);

/// An overlay filesystem.
pub struct OvlFs {
    upper: Option<Arc<dyn INode>>,
    /// `<workdir>/work`.
    work: Option<Arc<dyn INode>>,
    /// `<workdir>/index` (`index=on`): the upper copies of lower hard
    /// links, by the hex of their origin, and the shared whiteout.
    index: Option<Arc<dyn INode>>,
    /// How deep it stacks: 1 over ordinary filesystems.
    depth: usize,
    /// The device every directory of it (and, over one filesystem,
    /// everything) is.
    dev: usize,
    /// Every layer is on one filesystem.
    samefs: bool,
    /// The filesystems of the layers, upper first (`ofs->fs`), each with
    /// the device number its files show when their numbers cannot be put
    /// in the overlay's own space (`pseudo_dev`).
    fsids: Vec<(usize, usize)>,
    /// `xino=`: the numbers of every layer are put in the overlay's space,
    /// the layer's place in [`Self::fsids`] in the high bits.
    xino: bool,
    /// The nodes found last, kept while nothing else holds them, as
    /// dentries stay cached until memory is wanted or `drop_caches` asks:
    /// a name whose real file was removed behind the overlay's back is
    /// still what it was until then (`ESTALE` when it is removed).
    kept: Mutex<alloc::collections::VecDeque<Arc<OvlNode>>>,
    /// With `nfs_export=on`, the upper directories it copied up, by their
    /// identity: the ones the index knows (`OVL_INDEX` of a directory).
    indexed_dirs: Mutex<alloc::collections::BTreeSet<(usize, usize)>>,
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
    /// What each (dev, ino) it showed in a `stat` is in its top layer, so
    /// that an ACL (kept by the real object's numbers) is found by the
    /// numbers the overlay shows (`ovl_get_acl` asks the real inode).
    shown: Mutex<BTreeMap<(usize, usize), (usize, usize)>>,
    /// The uuid origin handles carry for the lower layers' filesystem.
    lower_uuid: [u8; 16],
    /// Its own identity (`uuid=`), if it has one: `f_fsid` comes from it.
    uuid: Option<[u8; 16]>,
    /// `redirect_dir=`.
    redirect: options::Redirect,
    /// `metacopy=on`: a change of metadata alone copies up no data.
    metacopy: bool,
    /// [`Layers::data`].
    data: Vec<Arc<dyn INode>>,
    /// The nodes of lower hard links (`index=on`), by their `(dev, ino)`:
    /// one copy-up gives every name of it the index entry, as one inode
    /// shared by the names does on Linux.
    aliases: ByIdentity<Vec<Weak<OvlNode>>>,
    /// The directories in use, by the `(dev, ino)` of their origin.
    dir_origins: Mutex<BTreeMap<(usize, usize), Weak<OvlNode>>>,
    /// The roots of its layers, which no lookup in it may lead to
    /// (`ovl_setup_trap`).
    traps: Vec<(usize, usize)>,
    /// `nfs_export=on`.
    nfs_export: bool,
    /// With `nfs_export=on`, the objects shown so far, by the number they
    /// were shown with: what a file handle finds while they are in use.
    exported: Mutex<BTreeMap<usize, Weak<OvlNode>>>,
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
    /// `ESTALE`: with `index=on`, the layers are not the ones the upper
    /// layer and the index were made with (`ovl_verify_origin`).
    Stale,
    /// `EBUSY`: with `index=on`, its upper or work directory is another
    /// overlay's (`ovl_inuse_trylock`), or one of its layers is in one.
    Busy,
    /// `ELOOP`: a layer is another one, or in it (`ovl_check_layer`).
    Loop,
}

fn is_dir(inode: &Arc<dyn INode>) -> bool {
    inode.metadata().is_ok_and(|m| m.type_ == FileType::Dir)
}

/// The overlay below `inode`, if it is in one.
fn overlay_of(inode: &Arc<dyn INode>) -> Option<Arc<OvlFs>> {
    inode.downcast_ref::<OvlNode>().and_then(|n| n.ovl())
}

/// Is `below` the directory `above` or under it? Walked up by `..`.
pub(super) fn is_under(below: &Arc<dyn INode>, above: &Arc<dyn INode>) -> bool {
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
                // `ovl_make_workdir`: a work directory that takes nothing
                // (immutable, say) leaves the overlay read-only.
                work_dir(work).ok()
            }
            (Some(_), None) => return Err(LayerError::Invalid),
            // `workdir` without `upperdir` is ignored.
            (None, _) => None,
        };
        // `ovl_check_layer`: no layer is another, or in it or above it.
        // (The upper and work directories have been checked already.)
        {
            let named: Vec<&Arc<dyn INode>> = layers
                .upper
                .iter()
                .chain(layers.work.iter())
                .chain(layers.lowers.iter())
                .chain(layers.data.iter())
                .collect();
            let upper_and_work = layers.upper.is_some() && layers.work.is_some();
            for (i, a) in named.iter().enumerate() {
                for (j, b) in named.iter().enumerate().skip(i + 1) {
                    if upper_and_work && (i, j) == (0, 1) {
                        continue;
                    }
                    if is_under(a, b) || is_under(b, a) {
                        return Err(LayerError::Loop);
                    }
                }
            }
            // With `index=on`, none is in the upper or work directory of
            // another overlay.
            if opts.index && named.iter().any(|l| in_use_above(l)) {
                return Err(LayerError::Busy);
            }
        }
        let devs: Vec<usize> = all
            .clone()
            .filter_map(|l| l.metadata().ok().map(|m| m.dev))
            .collect();
        let samefs = devs.windows(2).all(|w| w[0] == w[1]);
        let mut fsids: Vec<(usize, usize)> = Vec::new();
        for d in layers
            .upper
            .iter()
            .chain(layers.lowers.iter())
            .chain(layers.data.iter())
            .filter_map(|l| l.metadata().ok().map(|m| m.dev))
        {
            if !fsids.iter().any(|&(f, _)| f == d) {
                fsids.push((d, rcore_fs::vfs::anon_dev()));
            }
        }
        let xino = !samefs && opts.xino != options::Xino::Off;
        let prefix = if opts.userxattr {
            "user.overlay."
        } else {
            "trusted.overlay."
        };
        let index = match (&layers.upper, &layers.work, opts.index) {
            (Some(u), Some(w), true) if work.is_some() => {
                Some(index_dir(u, w, &layers.lowers[0], prefix)?)
            }
            _ => None,
        };
        let uuid = match (&layers.upper, opts.uuid) {
            (Some(u), options::Uuid::Auto | options::Uuid::On) => {
                own_uuid(u, prefix, opts.uuid == options::Uuid::On)
            }
            _ => None,
        };
        let traps: Vec<(usize, usize)> = layers
            .upper
            .iter()
            .chain(layers.work.iter())
            .chain(layers.lowers.iter())
            .chain(layers.data.iter())
            .filter_map(|l| l.node_identity())
            .collect();
        let fs = Arc::new_cyclic(|me: &Weak<OvlFs>| {
            let root = OvlNode::root(me.clone(), layers.upper.clone(), layers.lowers.clone());
            OvlFs {
                upper: layers.upper.clone(),
                work,
                index,
                depth,
                dev: stable_dev(&layers),
                samefs,
                fsids,
                xino,
                kept: Mutex::new(alloc::collections::VecDeque::new()),
                indexed_dirs: Mutex::new(alloc::collections::BTreeSet::new()),
                prefix,
                owner,
                may_mark: spin::Once::new(),
                may_mknod: core::sync::atomic::AtomicBool::new(true),
                root,
                ids: Mutex::new(BTreeMap::new()),
                origins: Mutex::new(BTreeMap::new()),
                next_id: AtomicUsize::new(2),
                shown: Mutex::new(BTreeMap::new()),
                lower_uuid: [0; 16],
                uuid,
                // `metacopy=on` makes redirects too.
                redirect: match opts.redirect {
                    options::Redirect::Off if opts.metacopy => options::Redirect::On,
                    r => r,
                },
                metacopy: opts.metacopy,
                data: layers.data.clone(),
                aliases: Mutex::new(BTreeMap::new()),
                dir_origins: Mutex::new(BTreeMap::new()),
                traps: traps.clone(),
                nfs_export: opts.nfs_export,
                exported: Mutex::new(BTreeMap::new()),
                tmp_seq: AtomicUsize::new(0),
                syncing: AtomicBool::new(false),
            }
        });
        // The root's lower directories are what they are, opaque or not.
        // Every overlay takes its upper and work directories; only one of
        // the index kind refuses ones already taken.
        {
            let mut busy = IN_USE.lock();
            for d in [fs.upper.as_ref(), layers.work.as_ref()].iter().flatten() {
                if let Ok(m) = d.metadata() {
                    busy.push(((m.dev, m.inode), Arc::downgrade(&fs)));
                }
            }
        }
        fs.clean_index();
        let mut all = OVERLAYS.write();
        all.retain(|w| w.strong_count() > 0);
        all.push(Arc::downgrade(&fs));
        Ok(fs)
    }

    /// `ovl_is_trap`: whether `dir`, found by a lookup, is the root of one
    /// of its layers (moved into another one after the mount): `ELOOP`.
    fn check_trap(&self, dir: &Arc<dyn INode>) -> Result<()> {
        match dir.node_identity() {
            Some(id) if self.traps.contains(&id) => Err(FsError::SymLoop),
            _ => Ok(()),
        }
    }

    /// Whether a metacopy file's data is looked for: with `metacopy=on`,
    /// or data-only layers to find it in.
    fn follows_metacopy(&self) -> bool {
        self.metacopy || !self.data.is_empty()
    }

    /// Whether the overlay takes changes at all.
    pub fn writable(&self) -> bool {
        self.upper.is_some() && self.work.is_some()
    }

    /// What a real `(dev, ino)` is shown as, when the layers are not on one
    /// filesystem (`ovl_map_dev_ino`): with `xino`, the overlay's device
    /// and the number with the layer's place in its high bits; else, or
    /// when the number is too big for that, `None`.
    pub(super) fn xino_numbers(&self, dev: usize, ino: usize) -> Option<(usize, usize)> {
        const SHIFT: u32 = 32;
        let fsid = self.fsids.iter().position(|&(f, _)| f == dev)?;
        if !self.xino || (ino as u64) >> SHIFT != 0 {
            return None;
        }
        Some((self.dev, ino | (fsid << (SHIFT + 1))))
    }

    /// The device number shown by a file of the filesystem `dev` whose
    /// number is not in the overlay's space (`pseudo_dev`).
    pub(super) fn pseudo_dev(&self, dev: usize) -> usize {
        self.fsids
            .iter()
            .find(|&&(f, _)| f == dev)
            .map_or(dev, |&(_, p)| p)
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

    /// Is `name`, of an object of a layer, one of the overlay's own marks
    /// (`ovl_is_private_xattr`)? An escaped one is the user's.
    fn own_xattr(&self, name: &str) -> bool {
        name.strip_prefix(self.prefix)
            .is_some_and(|rest| !rest.starts_with("overlay."))
    }

    /// `ovl_xattr_escape`: what attribute `name`, asked of the overlay, is
    /// kept as in its layers (one of the overlay's names is escaped).
    fn escape_xattr(&self, name: &str) -> Option<String> {
        name.strip_prefix(self.prefix)
            .map(|rest| alloc::format!("{}overlay.{}", self.prefix, rest))
    }

    /// How attribute `real` of an object of a layer is listed through the
    /// overlay: an escaped one by its name, a mark of the overlay not.
    fn shown_xattr<'a>(&self, real: &'a str) -> Option<alloc::borrow::Cow<'a, str>> {
        match real.strip_prefix(self.prefix) {
            None => Some(alloc::borrow::Cow::Borrowed(real)),
            Some(rest) => rest
                .strip_prefix("overlay.")
                .map(|r| alloc::borrow::Cow::Owned(alloc::format!("{}{}", self.prefix, r))),
        }
    }

    /// Is `dir` (a directory of a layer) marked opaque?
    fn is_opaque(&self, dir: &Arc<dyn INode>) -> bool {
        matches!(
            dir.xattr(XattrCall::Get(&self.xattr_name("opaque"))),
            Some(Ok(XattrOut::Value(v))) if v.as_slice() == b"y"
        )
    }

    /// `ovl_dentry_has_xwhiteouts`: `<prefix>opaque` of `dir` is `x`, so
    /// some of its empty files are whiteouts (`ovl_path_check_xwhiteout`).
    fn has_xwhiteouts(&self, dir: &Arc<dyn INode>) -> bool {
        matches!(
            dir.xattr(XattrCall::Get(&self.xattr_name("opaque"))),
            Some(Ok(XattrOut::Value(v))) if v.as_slice() == b"x"
        )
    }

    /// Is `file` (with metadata `m`) a whiteout of the other kind: an empty
    /// file with `<prefix>whiteout`? (Only in a directory that says it has
    /// some.)
    fn is_xwhiteout(&self, file: &Arc<dyn INode>, m: &Metadata) -> bool {
        m.type_ == FileType::File
            && m.size == 0
            && file
                .xattr(XattrCall::Get(&self.xattr_name("whiteout")))
                .is_some_and(|r| r.is_ok())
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

/// `ovl_get_indexdir`: `<workdir>/index`, made if new. The upper root
/// says which lower root it goes with (its `origin`) and the index which
/// upper root (its `upper`): another one is `ESTALE`. A directory another
/// overlay of the index kind already uses is `EBUSY`.
fn index_dir(
    upper: &Arc<dyn INode>,
    workdir: &Arc<dyn INode>,
    lower: &Arc<dyn INode>,
    prefix: &str,
) -> core::result::Result<Arc<dyn INode>, LayerError> {
    let ident = |i: &Arc<dyn INode>| i.metadata().map(|m| (m.dev, m.inode)).ok();
    {
        let mut busy = IN_USE.lock();
        busy.retain(|(_, w)| w.strong_count() > 0);
        let taken = [ident(upper), ident(workdir)];
        if busy.iter().any(|(id, _)| taken.contains(&Some(*id))) {
            return Err(LayerError::Busy);
        }
    }
    let mark = |i: &Arc<dyn INode>, what: &str, of: &Arc<dyn INode>| {
        let name = alloc::format!("{prefix}{what}");
        let (dev, ino) = ident(of).ok_or(LayerError::Invalid)?;
        let want = marks::encode_origin(dev, ino, &[0; 16]);
        match i.xattr(XattrCall::Get(&name)) {
            Some(Ok(XattrOut::Value(v))) if v != want => Err(LayerError::Stale),
            Some(Ok(XattrOut::Value(_))) => Ok(()),
            _ => {
                let _ = i.xattr(XattrCall::Set {
                    name: &name,
                    value: &want,
                    flags: 0,
                });
                Ok(())
            }
        }
    };
    mark(upper, "origin", lower)?;
    let index = match workdir.find("index") {
        Ok(d) => d,
        Err(FsError::EntryNotFound) => workdir
            .create("index", FileType::Dir, 0)
            .map_err(|_| LayerError::Invalid)?,
        Err(_) => return Err(LayerError::Invalid),
    };
    mark(&index, "upper", upper)?;
    Ok(index)
}

/// Whether `layer` is, or is in, the upper or work directory of an overlay.
fn in_use_above(layer: &Arc<dyn INode>) -> bool {
    let busy: Vec<(usize, usize)> = {
        let mut b = IN_USE.lock();
        b.retain(|(_, w)| w.strong_count() > 0);
        b.iter().map(|(id, _)| *id).collect()
    };
    if busy.is_empty() {
        return false;
    }
    let mut at = layer.clone();
    for _ in 0..4096 {
        let Ok(m) = at.metadata() else {
            return false;
        };
        if busy.contains(&(m.dev, m.inode)) {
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

/// The upper and work directories of the overlays there are
/// (`ovl_inuse_trylock`), by `(dev, ino)`.
static IN_USE: Mutex<Vec<InUse>> = Mutex::new(Vec::new());

/// `ovl_init_uuid_xattr`: the overlay's own uuid, kept in the upper root
/// as `<prefix>uuid`. With `uuid=auto` a new overlay is given one; one whose
/// upper root is already impure (it was used without) stays without.
fn own_uuid(upper: &Arc<dyn INode>, prefix: &str, on: bool) -> Option<[u8; 16]> {
    let name = alloc::format!("{prefix}uuid");
    if let Some(Ok(XattrOut::Value(v))) = upper.xattr(XattrCall::Get(&name)) {
        return v.as_slice().try_into().ok();
    }
    let impure = alloc::format!("{prefix}impure");
    if !on && matches!(upper.xattr(XattrCall::Get(&impure)), Some(Ok(_))) {
        return None;
    }
    let mut uuid = [0u8; 16];
    kernel_hal::rand::fill_random(&mut uuid);
    let _ = upper.xattr(XattrCall::Set {
        name: &name,
        value: &uuid,
        flags: 0,
    });
    Some(uuid)
}

/// The `f_fsid` of a file of an overlay, if `inode` is one: from its own
/// uuid (`uuid_to_fsid`), or else its upper (or top lower) filesystem's,
/// as `ovl_statfs` takes it.
pub fn fsid_of(inode: &Arc<dyn INode>) -> Option<(i32, i32)> {
    // Asked of the node: the mount wrappers around it answer for it.
    let ovl = inode.downcast_ref::<OvlNode>()?.ovl()?;
    if let Some(u) = &ovl.uuid {
        let w = |i: usize| u32::from_le_bytes(u[i..i + 4].try_into().unwrap());
        return Some(((w(0) ^ w(4)) as i32, (w(8) ^ w(12)) as i32));
    }
    let real = ovl.root.top().metadata().ok()?;
    Some(crate::fs::fanotify::fsid_of(real.dev))
}

/// The device numbers given to overlays, by the identity of their top
/// layer (upper, else topmost lower) and of their lower ones.
static DEVS: Mutex<BTreeMap<Vec<(usize, usize)>, usize>> = Mutex::new(BTreeMap::new());

/// The device number of a new overlay of `layers`: the one an earlier
/// mount of the same layers had, when no overlay mounted now has it, so
/// that what was recorded of its objects (an origin in an overlay above
/// it, a file handle) still names them after a remount. Linux records
/// file handles and the overlay's uuid instead of numbers.
fn stable_dev(layers: &Layers) -> usize {
    let key: Vec<(usize, usize)> = layers
        .upper
        .iter()
        .chain(layers.lowers.iter())
        .filter_map(|l| l.node_identity())
        .collect();
    let mut devs = DEVS.lock();
    if let Some(&d) = devs.get(&key) {
        let live = OVERLAYS
            .read()
            .iter()
            .filter_map(Weak::upgrade)
            .any(|o| o.dev == d);
        if !live {
            return d;
        }
    }
    let d = rcore_fs::vfs::anon_dev();
    devs.insert(key, d);
    d
}

/// Every overlay there is (see [`real_identity`]).
static OVERLAYS: spin::RwLock<Vec<Weak<OvlFs>>> = spin::RwLock::new(Vec::new());

/// How many nodes an overlay keeps found ([`OvlFs::kept`]).
const KEPT_NODES: usize = 256;

impl OvlFs {
    /// Note that upper directory `d` was copied up (see
    /// [`OvlFs::indexed_dirs`]).
    pub(super) fn note_indexed_dir(&self, d: &Arc<dyn INode>) {
        if let Some(id) = d.node_identity() {
            self.indexed_dirs.lock().insert(id);
        }
    }

    pub(super) fn is_indexed_dir(&self, d: &Arc<dyn INode>) -> bool {
        d.node_identity()
            .is_some_and(|id| self.indexed_dirs.lock().contains(&id))
    }

    /// Forget `node` as kept: it was removed, and only what holds it
    /// (an open file) keeps it now, as a dentry is dropped at unlink.
    pub(super) fn unkeep(&self, node: &OvlNode) {
        let mut kept = self.kept.lock();
        let gone: Vec<Arc<OvlNode>> = {
            let mut out = Vec::new();
            kept.retain(|n| {
                let same = core::ptr::eq(&**n, node);
                if same {
                    out.push(n.clone());
                }
                !same
            });
            out
        };
        drop(kept);
        drop(gone);
    }

    /// Keep `node` found for a while (see [`OvlFs::kept`]).
    pub(super) fn keep(&self, node: &Arc<OvlNode>) {
        let mut kept = self.kept.lock();
        if kept.len() >= KEPT_NODES {
            // Dropped outside the lock: the node's last reference may let
            // go of a real file.
            let old = kept.pop_front();
            kept.push_back(node.clone());
            drop(kept);
            drop(old);
        } else {
            kept.push_back(node.clone());
        }
    }
}

/// `drop_caches` 2: every overlay forgets the nodes it kept found.
pub fn drop_kept() {
    let all: Vec<Arc<OvlFs>> = OVERLAYS.read().iter().filter_map(Weak::upgrade).collect();
    for fs in all {
        let kept = core::mem::take(&mut *fs.kept.lock());
        drop(kept);
    }
}

/// What `(dev, ino)`, as an overlay showed it, is in that overlay's top
/// layer, if an overlay showed it as something else.
pub fn real_identity(dev: usize, ino: usize) -> Option<(usize, usize)> {
    let all = OVERLAYS.read();
    if all.is_empty() {
        return None;
    }
    all.iter()
        .filter_map(Weak::upgrade)
        .find_map(|fs| fs.shown.lock().get(&(dev, ino)).copied())
}

impl OvlFs {
    /// With `nfs_export=on`: note `node` as the object numbered `ino`.
    pub(super) fn note_exported(&self, ino: usize, node: &Arc<OvlNode>) {
        let mut map = self.exported.lock();
        let known = map
            .get(&ino)
            .and_then(Weak::upgrade)
            .is_some_and(|n| Arc::ptr_eq(&n, node));
        if !known {
            map.retain(|_, w| w.strong_count() > 0);
            map.insert(ino, Arc::downgrade(node));
        }
    }

    /// `ovl_fh_to_dentry`: the object a file handle numbered `ino` was
    /// made for. One still in use is found at once (even if it has no name
    /// left: an open file); otherwise the tree is searched for it.
    /// `EntryNotFound` (`ESTALE`) when it is gone.
    pub(super) fn exported(&self, ino: usize) -> Result<Arc<dyn INode>> {
        // An object still in use is found, removed or not (an open file
        // whose names are all gone): `ovl_obtain_alias` of a cached inode.
        if let Some(n) = self.exported.lock().get(&ino).and_then(Weak::upgrade) {
            return Ok(n);
        }
        let root = self.root.clone();
        if root.metadata()?.inode == ino {
            return Ok(root);
        }
        let mut dirs = alloc::vec![root];
        let mut budget = 1usize << 20;
        while let Some(dir) = dirs.pop() {
            for (name, type_, _) in dir.merged()? {
                if budget == 0 {
                    return Err(FsError::EntryNotFound);
                }
                budget -= 1;
                let Ok(c) = dir.child(&name) else {
                    continue;
                };
                if c.metadata()?.inode == ino {
                    return Ok(c);
                }
                if type_ == FileType::Dir {
                    dirs.push(c);
                }
            }
        }
        Err(FsError::EntryNotFound)
    }

    /// Note that `shown` stands for `real` (see [`OvlFs::shown`]).
    pub(super) fn note_shown(&self, shown: (usize, usize), real: (usize, usize)) {
        if shown != real {
            let mut map = self.shown.lock();
            if map.get(&shown) != Some(&real) {
                map.insert(shown, real);
            }
        }
    }
}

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
/// What a file handle of `inode` names its overlay by, when it is an
/// overlay object: the device of the overlay's top layer, which another
/// mount of the same layers has too (Linux puts the upper layer's
/// identity in its handles), where the overlay's own device is new each
/// mount and its files may show another one. `None` for any other inode.
pub fn handle_dev(inode: &Arc<dyn INode>) -> Option<u32> {
    let ovl = inode.downcast_ref::<OvlNode>()?.ovl()?;
    let dev = ovl.root.top().metadata().ok()?.dev;
    Some((dev as u32) ^ 0x794c_7630)
}

/// What must be done before a handle of `inode` is made (`ovl_encode_fh`).
pub fn before_handle(inode: &Arc<dyn INode>) -> Result<()> {
    match inode.downcast_ref::<OvlNode>() {
        Some(n) => n.connect_for_handle(),
        None => Ok(()),
    }
}

pub fn copy_up_for_write(inode: &Arc<dyn INode>) -> Result<()> {
    match inode.downcast_ref::<OvlNode>() {
        Some(n) => n.copy_up_data(),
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
