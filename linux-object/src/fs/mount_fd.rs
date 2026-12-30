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
