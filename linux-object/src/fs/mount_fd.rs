//! The descriptors of the mount API (`fsopen(2)`'s filesystem context and
//! `fsmount(2)`'s detached mount). The system calls are in
//! `linux-syscall`'s `file/mount_api.rs`.

use crate::error::{LxError, LxResult};
use crate::fs::{FileLike, MountEntry, OpenFlags, PollEvents, PollStatus};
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
    /// A copy of the tree at `path` (`open_tree(OPEN_TREE_CLONE)`).
    Tree {
        path: String,
        recursive: bool,
        attrs: SetAttr,
    },
}

impl Pending {
    /// What `mount_setattr` asked of it so far, made when it is attached.
    pub fn attrs_mut(&mut self) -> &mut SetAttr {
        match self {
            Pending::New { attrs, .. } | Pending::Tree { attrs, .. } => attrs,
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
            flags: Mutex::new(OpenFlags::PATH),
        }
    }

    /// The root of the mount, made now if it is not yet, and the name the
    /// files found from it go by ([`detached_root_name`]): what a walk
    /// from this descriptor starts from. `ENOTDIR` for a mount this cannot
    /// make before it is put somewhere (an `open_tree` clone, a filesystem
    /// served by a process), which is what such a walk answered before.
    pub fn dir(&self, proc: &LinuxProcess) -> LxResult<(Arc<dyn INode>, String)> {
        if let Some(built) = self.built.lock().clone() {
            return built.root().map(|root| (root, detached_root_name(built.id)));
        }
        let pending = self.pending.lock().clone().ok_or(LxError::ENOTDIR)?;
        let Pending::New {
            fstype,
            source,
            data,
            flags,
            ..
        } = pending
        else {
            return Err(LxError::ENOTDIR);
        };
        let built = super::mount_ops::build_detached(proc, source.as_deref(), &fstype, flags, &data)
            .map_err(|_| LxError::ENOTDIR)?
            .ok_or(LxError::ENOTDIR)?;
        let built = Arc::new(built);
        let mut slot = self.built.lock();
        // Two walks at once: the first one's mount is the one.
        let built = slot.get_or_insert(built).clone();
        drop(slot);
        built.root().map(|root| (root, detached_root_name(built.id)))
    }
}

/// A mount `fsmount` made and nobody has put anywhere yet: the mount itself
/// while it is nowhere, and the line it gets in the table where it goes.
pub struct Built {
    pub id: u64,
    mount: Mutex<Option<Arc<MountFS>>>,
    /// Kept for the root, after the mount went to its place.
    at: Arc<MountFS>,
    pub(super) entry: MountEntry,
}

static NEXT_DETACHED: AtomicU64 = AtomicU64::new(1);

impl Built {
    pub(super) fn new(mount: Arc<MountFS>, entry: MountEntry) -> Self {
        let id = NEXT_DETACHED.fetch_add(1, Ordering::Relaxed);
        let mut known = KNOWN.lock();
        // The ones no file holds any longer go.
        known.retain(|_, (mount, _)| mount.strong_count() > 0);
        known.insert(id, (Arc::downgrade(&mount), None));
        drop(known);
        Built {
            id,
            mount: Mutex::new(Some(mount.clone())),
            at: mount,
            entry,
        }
    }

    /// Its root.
    fn root(&self) -> LxResult<Arc<dyn INode>> {
        Ok(self.at.mountpoint_root_inode())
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

lazy_static! {
    /// Each mount `fsmount` made, by its number, and where it was put: for
    /// as long as anything (its descriptor, a file opened in it) holds it.
    static ref KNOWN: Mutex<BTreeMap<u64, (alloc::sync::Weak<MountFS>, Option<String>)>> =
        Mutex::new(BTreeMap::new());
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
    let mount = KNOWN.lock().get(&id.parse::<u64>().ok()?)?.0.upgrade()?;
    let root: Arc<dyn INode> = mount.mountpoint_root_inode();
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
pub(crate) fn note_attached(id: u64, target: &str) {
    if let Some((_, at)) = KNOWN.lock().get_mut(&id) {
        *at = Some(String::from(target));
    }
}

/// Where the file whose path is `path` is now (`d_path`): a path from a
/// detached mount names it from where the mount has since been put, or from
/// the mount's own root (`/name`) while it is nowhere. Any other path is
/// what it was.
pub fn path_now(path: &str) -> String {
    let Some(rest) = path.strip_prefix(MARK) else {
        return String::from(path);
    };
    let (id, below) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    let at = id
        .parse::<u64>()
        .ok()
        .and_then(|id| KNOWN.lock().get(&id).and_then(|(_, at)| at.clone()));
    match (at, below) {
        (Some(at), "") => at,
        (Some(at), below) if at == "/" => String::from(below),
        (Some(at), below) => at + below,
        (None, "") => String::from("/"),
        (None, below) => String::from(below),
    }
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
