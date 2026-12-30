//! The descriptors of the mount API (`fsopen(2)`'s filesystem context and
//! `fsmount(2)`'s detached mount). The system calls are in
//! `linux-syscall`'s `file/mount_api.rs`.

use crate::error::{LxError, LxResult};
use crate::fs::{FileLike, OpenFlags, PollEvents, PollStatus};
use crate::process::LinuxProcess;
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};
use lazy_static::lazy_static;
use lock::Mutex;
use rcore_fs::vfs::INode;
use rcore_fs_mountfs::MountFS;
use zircon_object::object::*;

/// What a mount made with this API becomes when it is attached.
#[derive(Clone, Debug)]
pub enum Pending {
    /// A new filesystem (`fsmount`).
    New {
        fstype: String,
        source: Option<String>,
        data: String,
        flags: usize,
        attrs: SetAttr,
    },
}

impl Pending {
    /// What `mount_setattr` asked of it so far, made when it is attached.
    pub fn attrs_mut(&mut self) -> &mut SetAttr {
        match self {
            Pending::New { attrs, .. } => attrs,
        }
    }
}

/// A `mount_setattr(2)` kept for a mount that is nowhere yet: the `mount(2)`
/// flags put on and taken off, and the propagation type (0 for none).
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct SetAttr {
    pub set: usize,
    pub clear: usize,
    pub propagation: usize,
}

impl SetAttr {
    /// Another `mount_setattr` on top of this one.
    pub fn and_then(&mut self, next: SetAttr) {
        self.set = (self.set & !next.clear) | next.set;
        self.clear = (self.clear & !next.set) | next.clear;
        if next.propagation != 0 {
            self.propagation = next.propagation;
        }
    }

    /// Whether it asks for nothing.
    pub fn is_empty(&self) -> bool {
        *self == SetAttr::default()
    }
}

/// Where a filesystem context is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Phase {
    /// Taking options.
    Config,
    /// `FSCONFIG_CMD_CREATE` made it: it waits for `fsmount`.
    Created,
    /// `fsmount` used it.
    Mounted,
    /// A step failed: nothing more can be done with it.
    Failed,
}

pub struct ContextInner {
    pub source: Option<String>,
    pub options: Vec<String>,
    pub phase: Phase,
}

/// The descriptor of `fsopen(2)` (`anon_inode:[fscontext]`).
pub struct FsContext {
    base: KObjectBase,
    pub fstype: String,
    pub inner: Mutex<ContextInner>,
    flags: Mutex<OpenFlags>,
}

impl_kobject!(FsContext);

impl FsContext {
    /// A context for `fstype`, as `fsopen(2)` makes it.
    pub fn new(fstype: String, inner: ContextInner) -> Self {
        FsContext {
            base: KObjectBase::new(),
            fstype,
            inner: Mutex::new(inner),
            flags: Mutex::new(OpenFlags::RDWR),
        }
    }
}

/// The descriptor of `fsmount(2)`: a mount nowhere yet.
///
/// It is made only when it is first used as a directory (an `openat` or a
/// `mkdirat` relative to it, as an overlay's layers are made in a fresh
/// tmpfs before it is mounted anywhere): until then `pending` says what it
/// will be, and `move_mount` makes it where it goes. Once made, it is
/// `built`, and `move_mount` puts that very mount there.
pub struct DetachedMount {
    base: KObjectBase,
    pub pending: Mutex<Option<Pending>>,
    pub built: Mutex<Option<Arc<Built>>>,
    /// Where `move_mount` made it, when it was not built first.
    pub placed: Mutex<Option<String>>,
    flags: Mutex<OpenFlags>,
}

impl_kobject!(DetachedMount);

impl DetachedMount {
    /// The descriptor of a mount that will be `pending` once attached.
    pub fn new(pending: Pending) -> Self {
        DetachedMount {
            base: KObjectBase::new(),
            pending: Mutex::new(Some(pending)),
            built: Mutex::new(None),
            placed: Mutex::new(None),
            flags: Mutex::new(OpenFlags::PATH),
        }
    }

    /// The root of the mount, made now if it is not yet, and the name the
    /// files found from it go by ([`detached_root_name`]): what a walk
    /// from this descriptor starts from. `ENOTDIR` for a mount this cannot
    /// make before it is put somewhere (an `open_tree` clone, a filesystem
    /// served by a process), which is what such a walk answered before.
    pub fn dir(&self, proc: &LinuxProcess) -> LxResult<(Arc<dyn INode>, String)> {
        // Made where it went: the descriptor is that mount's root.
        if self.built.lock().is_none() {
            if let Some(at) = self.placed.lock().clone() {
                return Ok((proc.lookup_inode(&at)?, at));
            }
        }
        match self.build(proc) {
            Ok(Some(built)) => built
                .root()
                .map(|root| (root, detached_root_name(built.id))),
            _ => Err(LxError::ENOTDIR),
        }
    }

    /// Make the mount now, nowhere yet, if it is not made: what the mount
    /// itself says of it (an overlay whose layers cannot be one), or `None`
    /// where this cannot make it before it is put somewhere (an `open_tree`
    /// clone, a filesystem served by a process, one already attached).
    pub fn build(&self, proc: &LinuxProcess) -> LxResult<Option<Arc<Built>>> {
        if let Some(built) = self.built.lock().clone() {
            return Ok(Some(built));
        }
        let Some(Pending::New {
            fstype,
            source,
            data,
            flags,
            ..
        }) = self.pending.lock().clone()
        else {
            return Ok(None);
        };
        let Some(built) =
            super::mount_ops::build_detached(proc, source.as_deref(), &fstype, flags, &data)?
        else {
            return Ok(None);
        };
        let mut slot = self.built.lock();
        // Two walks at once: the first one's mount is the one.
        Ok(Some(slot.get_or_insert(built).clone()))
    }
}

/// A tree of mounts nobody has put anywhere yet: a mount `fsmount` made,
/// or the copy `open_tree(OPEN_TREE_CLONE)` made. The tree itself while it
/// is nowhere, and the anonymous namespace whose table has its lines, with
/// the targets they have in the tree (`/` its root), until `move_mount`
/// puts them where it goes.
pub struct Built {
    pub id: u64,
    mount: Mutex<Option<Arc<MountFS>>>,
    /// Kept for the root, after the mount went to its place.
    at: Arc<MountFS>,
    /// The namespace nobody is in that it was made in: its table is the
    /// tree's lines while it is nowhere, and who made it is its origin.
    pub(super) ns: Arc<super::mnt_ns::MountNamespace>,
}

static NEXT_DETACHED: AtomicU64 = AtomicU64::new(1);

lazy_static! {
    /// Every tree nowhere yet, by its number, while something holds it.
    static ref TREES: Mutex<BTreeMap<u64, alloc::sync::Weak<Built>>> =
        Mutex::new(BTreeMap::new());
}

impl Built {
    pub(super) fn new(mount: Arc<MountFS>, ns: Arc<super::mnt_ns::MountNamespace>) -> Arc<Self> {
        let id = NEXT_DETACHED.fetch_add(1, Ordering::Relaxed);
        let mut known = KNOWN.lock();
        // The ones no file holds any longer go.
        known.retain(|_, (root, _)| root.alive());
        known.insert(id, (Root::Mount(Arc::downgrade(&mount)), None));
        drop(known);
        let built = Arc::new(Built {
            id,
            mount: Mutex::new(Some(mount.clone())),
            at: mount,
            ns,
        });
        let mut trees = TREES.lock();
        trees.retain(|_, b| b.strong_count() > 0);
        trees.insert(id, Arc::downgrade(&built));
        built
    }

    /// Its root.
    fn root(&self) -> LxResult<Arc<dyn INode>> {
        Ok(self.root_node())
    }

    /// Its root, as the node a walk in it starts from: the top of what is
    /// mounted on it, as a mount put on it goes on top of it.
    pub(super) fn root_node(&self) -> Arc<rcore_fs_mountfs::MNode> {
        top_of(self.at.mountpoint_root_inode())
    }

    /// Whether `move_mount` put it somewhere already.
    pub fn is_attached(&self) -> bool {
        self.mount.lock().is_none()
    }

    /// Whether `ns` is the namespace that made it, the only one that may
    /// copy from it or put it anywhere.
    pub fn made_in(&self, ns: &Arc<super::mnt_ns::MountNamespace>) -> bool {
        self.ns.origin().is_some_and(|o| Arc::ptr_eq(&o, ns))
    }

    /// The namespace of its own it is in while it is nowhere, whose table
    /// has its lines.
    pub fn namespace(&self) -> &Arc<super::mnt_ns::MountNamespace> {
        &self.ns
    }

    /// Its root and the path the files found from it go by: what an
    /// `O_PATH` descriptor of it is made of.
    pub fn opened(&self) -> (Arc<dyn INode>, String) {
        (self.root_node(), detached_root_name(self.id))
    }

    /// Whether the caller's namespace made it.
    pub fn made_here(&self) -> bool {
        self.made_in(&super::mnt_ns::current())
    }

    /// The user namespace of whoever made it.
    pub fn user_ns(&self) -> Arc<crate::process::UserNamespace> {
        self.ns.user_ns().clone()
    }

    /// The mount, for `move_mount` to put somewhere: `None` once it was.
    pub(crate) fn take_mount(&self) -> Option<Arc<MountFS>> {
        self.mount.lock().take()
    }

    /// A move that failed gives it back.
    pub(crate) fn put_back(&self, mount: Arc<MountFS>) {
        *self.mount.lock() = Some(mount);
    }
}

/// What a walk from `node` starts from: the root of the last of the mounts
/// on it, each on the one before.
pub(super) fn top_of(mut node: Arc<rcore_fs_mountfs::MNode>) -> Arc<rcore_fs_mountfs::MNode> {
    while let Some(up) = node.mounted_root() {
        node = up;
    }
    node
}

/// Whether `inode` is in the caller's namespace's tree: a descriptor kept
/// from before an `unshare(CLONE_NEWNS)` is in the tree that was left.
pub fn in_caller_tree(inode: &Arc<dyn INode>) -> bool {
    let Some(node) = (&**inode as &dyn core::any::Any).downcast_ref::<rcore_fs_mountfs::MNode>()
    else {
        return true;
    };
    match super::mnt_ns::current().root() {
        Some(root) => Arc::ptr_eq(&node.vfs().top(), &root.vfs().top()),
        None => true,
    }
}

/// The tree nowhere yet numbered `id`, while something holds it.
pub fn tree(id: u64) -> Option<Arc<Built>> {
    TREES.lock().get(&id)?.upgrade()
}

/// The tree nowhere yet that `node` is in, if it is in one (a layer of an
/// overlay given from a copied tree).
pub fn tree_of(node: &rcore_fs_mountfs::MNode) -> Option<Arc<Built>> {
    let top = node.vfs().top();
    TREES
        .lock()
        .values()
        .filter_map(|b| b.upgrade())
        .find(|b| !b.is_attached() && Arc::ptr_eq(&b.at, &top))
}

lazy_static! {
    /// Each mount `fsmount` made, by its number, and where it was put: for
    /// as long as anything (its descriptor, a file opened in it) holds it.
    static ref KNOWN: Mutex<BTreeMap<u64, (Root, Option<String>)>> =
        Mutex::new(BTreeMap::new());
}

/// What a detached mount's paths start from.
enum Root {
    /// A mount `fsmount` made, or the top of a tree `open_tree` copied.
    Mount(alloc::sync::Weak<MountFS>),
}

impl Root {
    fn alive(&self) -> bool {
        match self {
            Root::Mount(m) => m.strong_count() > 0,
        }
    }

    fn get(&self) -> Option<Arc<dyn INode>> {
        match self {
            // What is mounted on the root is what a walk from it sees.
            Root::Mount(m) => Some(top_of(m.upgrade()?.mountpoint_root_inode())),
        }
    }
}

/// The id of a detached root path, `/\0mnt:<id>` and anything below.
pub fn detached_id(path: &str) -> Option<u64> {
    let rest = path.strip_prefix(MARK)?;
    rest.split('/').next()?.parse().ok()
}

/// `options` with every path of a detached mount in it named from where
/// that mount is now, and an overlay's kept `override_creds=<caps>` as the
/// bare flag, for the table's line.
pub fn shown(options: &str) -> alloc::borrow::Cow<'_, str> {
    if !options.contains(MARK) && !options.contains("override_creds=") {
        return alloc::borrow::Cow::Borrowed(options);
    }
    let words: Vec<String> = options
        .split(',')
        .map(|w| match w.find(MARK) {
            Some(i) => format!("{}{}", &w[..i], path_now(&w[i..])),
            // The credentials `fsconfig` kept for an overlay are its own
            // business: the line says the flag, as Linux's does.
            None if w.starts_with("override_creds=") => String::from("override_creds"),
            None => String::from(w),
        })
        .collect();
    alloc::borrow::Cow::Owned(words.join(","))
}

/// Whether `path` names a file found from a mount `fsmount` made.
pub fn is_detached_path(path: &str) -> bool {
    path.starts_with(MARK)
}

/// The file `path` ([`is_detached_path`]) names, found from the mount
/// itself and not by a walk from any root: a mount that is nowhere has no
/// path to it. `None` once nothing holds it.
pub fn lookup_detached(path: &str) -> Option<Arc<dyn INode>> {
    let rest = path.strip_prefix(MARK)?;
    let (id, below) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i + 1..]),
        None => (rest, ""),
    };
    let root = KNOWN.lock().get(&id.parse::<u64>().ok()?)?.0.get()?;
    if below.is_empty() {
        return Some(root);
    }
    root.lookup(below).ok()
}

/// The first name of the paths of files found from a detached mount: no
/// name a directory can have (it starts with a NUL), so a walk by that path
/// finds nothing, and [`path_now`] knows it for what it is.
fn detached_root_name(id: u64) -> String {
    format!("{}{}", MARK, id)
}

/// The marker [`detached_root_name`] puts first.
const MARK: &str = "/\0mnt:";

/// Built `id` is now at `target`.
pub fn note_attached(id: u64, target: &str) {
    if let Some((_, at)) = KNOWN.lock().get_mut(&id) {
        *at = Some(String::from(target));
    }
}

/// The path the kernel keeps for the file at `path` (an overlay's layer):
/// where it is now if that is somewhere, else the path the kernel finds it
/// by from its detached mount ([`lookup_detached`]).
pub fn kept_path(path: &str) -> String {
    let mut path = String::from(path);
    // A tree put on another tree that is nowhere is named from that one.
    for _ in 0..16 {
        let Some(rest) = path.strip_prefix(MARK) else {
            break;
        };
        let (id, below) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, ""),
        };
        let at = id
            .parse::<u64>()
            .ok()
            .and_then(|id| KNOWN.lock().get(&id).and_then(|(_, at)| at.clone()));
        let Some(at) = at else {
            break;
        };
        path = match below {
            "" => at,
            below if at == "/" => String::from(below),
            below => at + below,
        };
    }
    path
}

/// Where the file whose path is `path` is now (`d_path`): a path from a
/// detached mount names it from where the mount has since been put, or from
/// the mount's own root (`/name`) while it is nowhere. Any other path is
/// what it was.
pub fn path_now(path: &str) -> String {
    let path = kept_path(path);
    let Some(rest) = path.strip_prefix(MARK) else {
        return path;
    };
    match rest.find('/') {
        Some(i) => String::from(&rest[i..]),
        None => String::from("/"),
    }
}

/// The tree nowhere yet a kept path ([`kept_path`]) is in, and the path in
/// it (`/` its root).
pub fn in_tree(path: &str) -> Option<(Arc<Built>, String)> {
    let rest = path.strip_prefix(MARK)?;
    let (id, below) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let built = tree(id.parse().ok()?)?;
    Some((built, String::from(below)))
}

macro_rules! anon_file {
    ($t:ty, $name:expr) => {
        #[async_trait::async_trait]
        impl FileLike for $t {
            fn flags(&self) -> OpenFlags {
                *self.flags.lock()
            }
            fn set_flags(&self, f: OpenFlags) -> LxResult {
                self.flags.lock().take_settable(f);
                Ok(())
            }
            fn link_name(&self) -> String {
                String::from($name)
            }
            async fn read(&self, _buf: &mut [u8]) -> LxResult<usize> {
                Err(LxError::EINVAL)
            }
            fn write(&self, _buf: &[u8]) -> LxResult<usize> {
                Err(LxError::EINVAL)
            }
            async fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> LxResult<usize> {
                Err(LxError::EINVAL)
            }
            fn write_at(&self, _offset: u64, _buf: &[u8]) -> LxResult<usize> {
                Err(LxError::EINVAL)
            }
            fn poll(&self, _events: PollEvents) -> LxResult<PollStatus> {
                Ok(PollStatus {
                    read: false,
                    write: false,
                    error: false,
                    hangup: false,
                })
            }
            async fn async_poll(&self, events: PollEvents) -> LxResult<PollStatus> {
                self.poll(events)
            }
        }
    };
}

anon_file!(FsContext, "anon_inode:[fscontext]");
anon_file!(DetachedMount, "anon_inode:[mount]");

/// The roots of the trees `open_tree(OPEN_TREE_CLONE)` copied, with the
/// user namespace of the caller that copied each. A copy is lazy here (its
/// descriptor stands on the original tree), so an overlay given one as a
/// layer asks this to tell it from a path of another mount namespace.
static CLONE_ROOTS: Mutex<
    Vec<(
        alloc::sync::Weak<dyn rcore_fs::vfs::INode>,
        alloc::sync::Arc<crate::process::UserNamespace>,
    )>,
> = Mutex::new(Vec::new());

/// Note that `root` is the root of a copied tree, made by a caller in `ns`.
pub fn note_clone_root(
    root: &alloc::sync::Arc<dyn rcore_fs::vfs::INode>,
    ns: alloc::sync::Arc<crate::process::UserNamespace>,
) {
    let mut roots = CLONE_ROOTS.lock();
    roots.retain(|(w, _)| w.strong_count() > 0);
    roots.push((alloc::sync::Arc::downgrade(root), ns));
}

/// The user namespace that copied the tree `inode` is the root of, if it is one.
pub fn clone_root_owner(
    inode: &alloc::sync::Arc<dyn rcore_fs::vfs::INode>,
) -> Option<alloc::sync::Arc<crate::process::UserNamespace>> {
    let roots = CLONE_ROOTS.lock();
    roots.iter().find_map(|(w, ns)| {
        let r = w.upgrade()?;
        let same = core::ptr::eq(
            alloc::sync::Arc::as_ptr(&r) as *const u8,
            alloc::sync::Arc::as_ptr(inode) as *const u8,
        ) || match (r.metadata(), inode.metadata()) {
            (Ok(a), Ok(b)) => (a.dev, a.inode) == (b.dev, b.inode),
            _ => false,
        };
        same.then(|| ns.clone())
    })
}
