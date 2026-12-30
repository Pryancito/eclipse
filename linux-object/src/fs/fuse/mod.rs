//! FUSE: filesystems served by a program through `/dev/fuse`.
//!
//! A program opens `/dev/fuse` ([`dev`]) and mounts `-t fuse` with the file
//! as `fd=` (`mount_ops::fuse_mount`): from then on what is asked of the
//! mount is a request the program reads, and the answer the program writes
//! is what the caller gets ([`conn`]). The wire is Linux's (protocol 7.41,
//! [`abi`]), so libfuse and the servers built on it work unchanged.
//!
//! The filesystems served by Eclipse's own servers (`served`) speak a
//! protocol of their own, by paths through a FIFO and a shared window, and
//! are mounted by the kernel's helpers; FUSE is the other way in, whose ABI
//! is fixed. What both share is how a caller waits for a process: without a
//! lock held, letting the CPU sleep until the answer kicks it (`SyncWait`).
//!
//! A server that dies or never answers does not hold anybody: a fatal
//! signal ends the wait of a caller at once (its request is forgotten, or
//! its answer thrown away when it comes), the last `/dev/fuse` file closed
//! aborts the connection, and from then on every request of the mount fails
//! (`ENOTCONN`) instead of waiting.

pub mod abi;
pub mod conn;
pub mod ctl;
pub mod dev;
pub mod node;
mod notify;
pub mod open;

use alloc::collections::BTreeMap;
use alloc::sync::Arc;

use lock::Mutex;
use rcore_fs::vfs::{FsInfo, INode};

use crate::error::{LxError, LxResult};
use node::Node;
use open::{FuseOpen, Opened};

/// Whether any FUSE connection is alive: every hook is free until then.
pub fn any_mounted() -> bool {
    conn::live() != 0
}

/// The FUSE node `inode` is, through the mount's wrappers.
fn node_of(inode: &dyn INode) -> Option<Arc<Node>> {
    let any = inode.as_any_ref();
    if let Some(n) = any.downcast_ref::<Node>() {
        return Some(n.arc());
    }
    any.downcast_ref::<FuseOpen>().map(|o| o.node.clone())
}

fn open_of(inode: &dyn INode) -> Option<&FuseOpen> {
    inode.as_any_ref().downcast_ref::<FuseOpen>()
}

/// Whether `inode` is a FUSE mount's.
pub fn is_fuse_inode(inode: &Arc<dyn INode>) -> bool {
    any_mounted() && node_of(&**inode).is_some()
}

fn current_tid() -> u64 {
    kernel_hal::thread::get_current_thread()
        .and_then(|t| t.downcast::<zircon_object::task::Thread>().ok())
        .map_or(0, |t| zircon_object::object::KernelObject::id(&*t))
}

/// An `open(O_CREAT)` this thread is making: its flags, for `CREATE`, and
/// the file `CREATE` opened, for the open that follows.
struct Creating {
    flags: u32,
    umask: u32,
    opened: Option<(Arc<Node>, Opened)>,
}

static CREATING: Mutex<BTreeMap<u64, Creating>> = Mutex::new(BTreeMap::new());

/// While it lives, a creation in a FUSE directory by this thread is
/// `CREATE` with these `open(2)` flags (see [`create_flags`]).
pub struct CreateGuard(Option<u64>);

impl Drop for CreateGuard {
    fn drop(&mut self) {
        if let Some(tid) = self.0 {
            // A file `CREATE` opened that the open did not take (it failed
            // after): its handle goes back.
            let left = CREATING.lock().remove(&tid);
            if let Some(Creating {
                flags,
                opened: Some((node, o)),
                ..
            }) = left
            {
                open::release(&node, o.fh, flags, false, o.no_open);
            }
        }
    }
}

/// `open(2)` with `O_CREAT` and `flags` in `dir`, about to create.
pub fn creating(dir: &Arc<dyn INode>, flags: u32, umask: u32) -> CreateGuard {
    if !is_fuse_inode(dir) {
        return CreateGuard(None);
    }
    let tid = current_tid();
    CREATING.lock().insert(
        tid,
        Creating {
            flags,
            umask,
            opened: None,
        },
    );
    CreateGuard(Some(tid))
}

/// The open flags and umask of this thread's [`creating`], if any.
fn create_flags() -> Option<(u32, u32)> {
    CREATING
        .lock()
        .get(&current_tid())
        .map(|c| (c.flags, c.umask))
}

/// What `CREATE` opened for this thread's creation.
fn created_open(node: Arc<Node>, o: Opened) {
    if let Some(c) = CREATING.lock().get_mut(&current_tid()) {
        c.opened = Some((node, o));
    }
}

fn take_created(nodeid: u64) -> Option<Opened> {
    let mut map = CREATING.lock();
    let c = map.get_mut(&current_tid())?;
    match c.opened.take() {
        Some((n, o)) if n.nodeid == nodeid => Some(o),
        other => {
            c.opened = other;
            None
        }
    }
}

/// `open(2)` of `inode` with `flags`: a FUSE file is opened on its server,
/// and the open file is a [`FuseOpen`] holding the server's handle.
/// Anything else is `inode` itself.
pub fn opened(inode: Arc<dyn INode>, flags: u32) -> LxResult<Arc<dyn INode>> {
    if !any_mounted() || open_of(&*inode).is_some() {
        return Ok(inode);
    }
    let Some(node) = node_of(&*inode) else {
        return Ok(inode);
    };
    let dir = node.is_dir();
    let o = match take_created(node.nodeid) {
        Some(o) => o,
        None => open::open_fh(&node, flags, dir)?,
    };
    Ok(FuseOpen::new(inode, node, o, flags, dir))
}

/// `O_EXCL`: the name is looked up again, whatever was kept of it.
pub fn forget_name(dir: &Arc<dyn INode>, name: &str) {
    if let Some(node) = any_mounted().then(|| node_of(&**dir)).flatten() {
        node.drop_name(name);
    }
}

/// `close(2)` of a descriptor of `inode`: `FLUSH`.
pub fn flush(inode: &Arc<dyn INode>) -> LxResult<()> {
    match any_mounted().then(|| open_of(&**inode)).flatten() {
        Some(o) => o.flush(),
        None => Ok(()),
    }
}

/// `fallocate(2)` of an open FUSE file.
pub fn fallocate(inode: &Arc<dyn INode>, mode: u32, offset: u64, len: u64) -> Option<LxResult<()>> {
    let o = any_mounted().then(|| open_of(&**inode)).flatten()?;
    Some(o.fallocate(mode, offset, len))
}

/// `access(2)`, `faccessat(2)` and `chdir(2)` of a FUSE node (with no
/// `default_permissions`): the server decides, by `ACCESS`.
pub fn access(inode: &Arc<dyn INode>, mask: u32) -> Option<LxResult<()>> {
    let node = any_mounted().then(|| node_of(&**inode)).flatten()?;
    Some(node.access(mask))
}

/// `statfs(2)` of a FUSE node: `STATFS`.
pub fn statfs(inode: &Arc<dyn INode>) -> Option<LxResult<FsInfo>> {
    let node = any_mounted().then(|| node_of(&**inode)).flatten()?;
    Some(node.statfs())
}

/// `stat(2)`, `fstat(2)` and `statx(2)` of a FUSE node: what the server
/// says now (`GETATTR`), unless what it said last still holds. Everything
/// else reads what is kept, as Linux's VFS reads its inode: a walk, an
/// `umount` or a look at the mount table never waits for the server.
pub fn refresh(inode: &Arc<dyn INode>) -> LxResult<()> {
    if !any_mounted() {
        return Ok(());
    }
    if let Some(o) = open_of(&**inode) {
        return o.refresh().map(|_| ()).map_err(LxError::from);
    }
    match node_of(&**inode) {
        Some(node) => node.getattr(None).map(|_| ()).map_err(LxError::from),
        None => Ok(()),
    }
}

/// [`refresh`] of what an open file is, if it is a FUSE one.
pub fn refresh_file(file: &Arc<dyn crate::fs::FileLike>) -> LxResult<()> {
    if !any_mounted() {
        return Ok(());
    }
    match file.downcast_ref::<crate::fs::File>() {
        Some(f) => refresh(&f.inode()),
        None => Ok(()),
    }
}

/// `symlink(2)` in a FUSE directory: one `SYMLINK`.
pub fn symlink(dir: &Arc<dyn INode>, name: &str, target: &str) -> Option<LxResult<()>> {
    let node = any_mounted().then(|| node_of(&**dir)).flatten()?;
    Some(
        node.symlink(name, target)
            .map(|_| ())
            .map_err(LxError::from),
    )
}
