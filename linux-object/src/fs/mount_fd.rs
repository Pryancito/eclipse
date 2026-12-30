//! The descriptors of the mount API (`fsopen(2)`'s filesystem context and
//! `fsmount(2)`'s detached mount). The system calls are in
//! `linux-syscall`'s `file/mount_api.rs`.

use crate::error::{LxError, LxResult};
use crate::fs::{FileLike, OpenFlags, PollEvents, PollStatus};
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use lock::Mutex;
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
    },
    /// A copy of the tree at `path` (`open_tree(OPEN_TREE_CLONE)`).
    Tree { path: String, recursive: bool },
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
pub struct DetachedMount {
    base: KObjectBase,
    pub pending: Mutex<Option<Pending>>,
    flags: Mutex<OpenFlags>,
}

impl_kobject!(DetachedMount);

impl DetachedMount {
    /// The descriptor of a mount that will be `pending` once attached.
    pub fn new(pending: Pending) -> Self {
        DetachedMount {
            base: KObjectBase::new(),
            pending: Mutex::new(Some(pending)),
            flags: Mutex::new(OpenFlags::PATH),
        }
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
