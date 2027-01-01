//! The filesystem a FUSE server serves, as the VFS sees it: one [`Node`]
//! per node id the server gave, with what the server said of it for as long
//! as it said that holds.
//!
//! What the kernel keeps is what Linux keeps. A name looked up stays the
//! node it was for `entry_valid` (a name that names nothing, for as long
//! too, if the server gave it a time); a node's attributes for
//! `attr_valid`. Past that the server is asked again. A node the kernel lets
//! go of is forgotten (`FORGET`, with how many lookups gave it), so the
//! server can let go of it too. Nothing of a file's contents is kept: every
//! read and write is the server's (`direct_io`, in effect), so two openers,
//! or the server's own changes, are never out of step.

use alloc::collections::BTreeMap;
use alloc::string::{String, ToString};
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::any::Any;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use lock::Mutex;
use rcore_fs::vfs::{
    FileSystem, FileType, FsError, FsInfo, INode, ListedEntry, Metadata, PollStatus, Result,
    Timespec, XattrCall, XattrOut,
};

use super::abi::{self, Attr, AttrOut, Body, EntryOut};
use super::conn::Conn;
use crate::error::LxError;
use crate::process::ProcessExt;

/// `FUSE_SUPER_MAGIC`.
pub const FUSE_SUPER_MAGIC: u64 = 0x6573_5546;

/// The most parent links [`Node::has_ancestor`] follows: deeper than any
/// path (`PATH_MAX` of one-byte names) could go.
const MAX_DEPTH: usize = 4096;

pub(super) fn now_ms() -> u64 {
    kernel_hal::timer::timer_now().as_millis() as u64
}

/// The VFS's error for `e`: the named one where there is one, else the
/// number itself.
pub fn fs_err(e: LxError) -> FsError {
    match e {
        LxError::ENOENT => FsError::EntryNotFound,
        LxError::EEXIST => FsError::EntryExist,
        LxError::ENOTDIR => FsError::NotDir,
        LxError::EISDIR => FsError::IsDir,
        LxError::EINVAL => FsError::InvalidParam,
        LxError::EIO => FsError::DeviceError,
        LxError::ENOSPC => FsError::NoDeviceSpace,
        LxError::ENOMEM => FsError::NoMemory,
        LxError::ENOTEMPTY => FsError::DirNotEmpty,
        LxError::EXDEV => FsError::NotSameFs,
        LxError::EINTR => FsError::Interrupted,
        LxError::EACCES => FsError::NoPermission,
        LxError::EPERM => FsError::NotPermitted,
        LxError::ELOOP => FsError::SymLoop,
        LxError::ENAMETOOLONG => FsError::NameTooLong,
        LxError::EROFS => FsError::ReadOnly,
        LxError::EBUSY => FsError::Busy,
        LxError::EAGAIN => FsError::Again,
        LxError::EOPNOTSUPP => FsError::OpNotSupported,
        LxError::ENODEV => FsError::NoDevice,
        LxError::ESTALE => FsError::StaleHandle,
        e => FsError::Errno(e as i32),
    }
}

fn file_type(mode: u32) -> FileType {
    match mode & 0o170000 {
        0o040000 => FileType::Dir,
        0o120000 => FileType::SymLink,
        0o020000 => FileType::CharDevice,
        0o060000 => FileType::BlockDevice,
        0o010000 => FileType::NamedPipe,
        0o140000 => FileType::Socket,
        _ => FileType::File,
    }
}

pub(super) fn type_bits(t: FileType) -> u32 {
    match t {
        FileType::File => 0o100000,
        FileType::Dir => 0o040000,
        FileType::SymLink => 0o120000,
        FileType::CharDevice => 0o020000,
        FileType::BlockDevice => 0o060000,
        FileType::NamedPipe => 0o010000,
        FileType::Socket => 0o140000,
    }
}

/// What a node's attributes are, and until when they hold.
#[derive(Clone, Copy)]
struct AttrCache {
    attr: Attr,
    until: u64,
}

/// One name of a directory as the server last said it: a node, or nothing
/// there, until `until`.
struct Dentry {
    node: Option<Arc<Node>>,
    until: u64,
}

/// A node id of the server's, while the kernel holds it.
pub struct Node {
    pub(super) fs: Weak<FuseFs>,
    pub(super) conn: Arc<Conn>,
    pub nodeid: u64,
    generation: u64,
    /// The lookups that gave it, which its `FORGET` says.
    nlookup: AtomicU64,
    attr: Mutex<AttrCache>,
    children: Mutex<BTreeMap<String, Dentry>>,
    parent: Mutex<Weak<Node>>,
    /// Its type changed under it (`fuse_is_bad`): everything is `EIO`.
    bad: AtomicBool,
    me: Weak<Node>,
}

impl Drop for Node {
    fn drop(&mut self) {
        if self.nodeid == abi::ROOT_ID {
            return;
        }
        self.conn
            .forget(self.nodeid, self.nlookup.load(Ordering::Relaxed));
        if let Some(fs) = self.fs.upgrade() {
            let mut nodes = fs.nodes.lock();
            if nodes
                .get(&self.nodeid)
                .is_some_and(|w| core::ptr::eq(w.as_ptr(), self))
            {
                nodes.remove(&self.nodeid);
            }
        }
    }
}

/// The filesystem of one FUSE mount (a superblock).
pub struct FuseFs {
    pub conn: Arc<Conn>,
    root: Arc<Node>,
    nodes: Mutex<BTreeMap<u64, Weak<Node>>>,
    pub subtype: Option<String>,
    me: Weak<FuseFs>,
}

impl Drop for FuseFs {
    /// The last mount of it is gone: so is the connection, as when Linux
    /// kills a FUSE superblock.
    fn drop(&mut self) {
        self.conn.abort();
    }
}

impl FuseFs {
    pub fn new(conn: Arc<Conn>, rootmode: u32, subtype: Option<String>) -> Arc<Self> {
        let fs = Arc::new_cyclic(|me: &Weak<FuseFs>| {
            let root = Arc::new_cyclic(|rme| Node {
                fs: me.clone(),
                conn: conn.clone(),
                nodeid: abi::ROOT_ID,
                generation: 0,
                nlookup: AtomicU64::new(0),
                attr: Mutex::new(AttrCache {
                    attr: Attr {
                        ino: abi::ROOT_ID,
                        mode: rootmode,
                        nlink: 2,
                        uid: conn.user_id,
                        gid: conn.group_id,
                        ..Attr::default()
                    },
                    until: 0,
                }),
                children: Mutex::new(BTreeMap::new()),
                parent: Mutex::new(Weak::new()),
                bad: AtomicBool::new(false),
                me: rme.clone(),
            });
            FuseFs {
                conn: conn.clone(),
                root,
                nodes: Mutex::new(BTreeMap::new()),
                subtype,
                me: me.clone(),
            }
        });
        *conn.fs.lock() = Arc::downgrade(&fs);
        fs
    }

    pub fn root(&self) -> Arc<Node> {
        self.root.clone()
    }

    /// `fuse_allow_current_process`: without `allow_other` only a caller
    /// whose every id is the mount owner's may use the mount.
    pub(super) fn allowed(&self) -> Result<()> {
        if self.conn.allow_other {
            return Ok(());
        }
        let Some(proc) = crate::cgroup::current_process() else {
            return Ok(());
        };
        let Some(lp) = proc.try_linux() else {
            return Ok(());
        };
        let c = lp.credentials();
        let (u, g) = (self.conn.user_id, self.conn.group_id);
        if c.euid == u && c.suid == u && c.ruid == u && c.egid == g && c.sgid == g && c.rgid == g {
            Ok(())
        } else {
            Err(FsError::NoPermission)
        }
    }

    /// The node an entry reply names, one lookup more: the one held for
    /// that id if it is the same node, else a new one.
    ///
    /// A directory the server names under `parent` when it is `parent`
    /// itself or one of its ancestors is refused (`ELOOP`, as
    /// `d_splice_alias` refuses a directory alias above its new place):
    /// kept, it would make the parent chain a ring, which the walks up it
    /// (a rename's check, `..`) would never leave, and a `children` entry
    /// holding its own directory, which would never be freed.
    fn node_for(
        self: &Arc<Self>,
        e: &EntryOut,
        parent: &Arc<Node>,
    ) -> core::result::Result<Arc<Node>, LxError> {
        let until = now_ms().saturating_add(abi::valid_ms(e.attr_valid, e.attr_valid_nsec));
        // The node held for that id is looked at with the table unlocked:
        // its parent links are walked, and the last reference to a node
        // dropped here would take the table's lock again (`Node::drop`).
        let held = self.nodes.lock().get(&e.nodeid).and_then(Weak::upgrade);
        if let Some(n) = held {
            let same_type = (n.attr.lock().attr.mode ^ e.attr.mode) & 0o170000 == 0;
            if n.generation == e.generation && same_type {
                if n.is_dir() && parent.has_ancestor(&n) {
                    return Err(LxError::ELOOP);
                }
                n.nlookup.fetch_add(1, Ordering::Relaxed);
                *n.attr.lock() = AttrCache {
                    attr: e.attr,
                    until,
                };
                *n.parent.lock() = Arc::downgrade(parent);
                return Ok(n);
            }
            n.bad.store(true, Ordering::Relaxed);
        }
        let n = Arc::new_cyclic(|me| Node {
            fs: self.me.clone(),
            conn: self.conn.clone(),
            nodeid: e.nodeid,
            generation: e.generation,
            nlookup: AtomicU64::new(1),
            attr: Mutex::new(AttrCache {
                attr: e.attr,
                until,
            }),
            children: Mutex::new(BTreeMap::new()),
            parent: Mutex::new(Arc::downgrade(parent)),
            bad: AtomicBool::new(false),
            me: me.clone(),
        });
        self.nodes.lock().insert(e.nodeid, Arc::downgrade(&n));
        Ok(n)
    }

    /// Every name of every directory forgotten: a notification said so.
    pub(super) fn node(&self, nodeid: u64) -> Option<Arc<Node>> {
        if nodeid == abi::ROOT_ID {
            return Some(self.root.clone());
        }
        self.nodes.lock().get(&nodeid).and_then(Weak::upgrade)
    }
}

impl FileSystem for FuseFs {
    fn sync(&self) -> Result<()> {
        Ok(())
    }

    fn root_inode(&self) -> Arc<dyn INode> {
        self.root.clone()
    }

    /// Without asking the server, which only `statfs(2)` does
    /// ([`super::statfs`]): this is asked of every file system on paths
    /// that cannot wait for a process.
    fn info(&self) -> FsInfo {
        FsInfo {
            bsize: 4096,
            frsize: 4096,
            blocks: 0,
            bfree: 0,
            bavail: 0,
            files: 0,
            ffree: 0,
            namemax: 255,
            ftype: FUSE_SUPER_MAGIC,
        }
    }

    fn as_any_ref(&self) -> Option<&dyn Any> {
        Some(self)
    }
}

/// What an entry reply says, checked as `fuse_lookup_name` and
/// `create_new_entry` check it.
fn entry_of(payload: &[u8]) -> core::result::Result<EntryOut, LxError> {
    EntryOut::parse(payload).ok_or(LxError::EIO)
}

impl Node {
    pub(super) fn fs(&self) -> Result<Arc<FuseFs>> {
        self.fs
            .upgrade()
            .ok_or(FsError::Errno(LxError::ENOTCONN as i32))
    }

    pub(super) fn arc(&self) -> Arc<Node> {
        self.me.upgrade().expect("a node is asked through an Arc")
    }

    fn check(&self) -> Result<Arc<FuseFs>> {
        if self.bad.load(Ordering::Relaxed) {
            return Err(FsError::DeviceError);
        }
        let fs = self.fs()?;
        fs.allowed()?;
        Ok(fs)
    }

    /// Whether `other` is this node or above it, by the parent links. The
    /// walk is bounded: a chain longer than any path could be is taken as
    /// a ring.
    pub(super) fn has_ancestor(&self, other: &Arc<Node>) -> bool {
        if core::ptr::eq(self, Arc::as_ptr(other)) {
            return true;
        }
        let mut at = self.parent.lock().upgrade();
        let mut steps = 0;
        while let Some(n) = at {
            if Arc::ptr_eq(&n, other) || steps >= MAX_DEPTH {
                return true;
            }
            steps += 1;
            at = n.parent.lock().upgrade();
        }
        false
    }

    pub(super) fn is_dir(&self) -> bool {
        self.attr.lock().attr.mode & 0o170000 == 0o040000
    }

    pub(super) fn cached_attr(&self) -> Attr {
        self.attr.lock().attr
    }

    pub(super) fn meta_of(&self, a: &Attr) -> Metadata {
        Metadata {
            dev: self.conn.dev,
            inode: a.ino as usize,
            size: a.size as usize,
            blk_size: if a.blksize != 0 {
                a.blksize as usize
            } else {
                4096
            },
            blocks: a.blocks as usize,
            atime: Timespec {
                sec: a.atime as i64,
                nsec: a.atimensec as i32,
            },
            mtime: Timespec {
                sec: a.mtime as i64,
                nsec: a.mtimensec as i32,
            },
            ctime: Timespec {
                sec: a.ctime as i64,
                nsec: a.ctimensec as i32,
            },
            type_: file_type(a.mode),
            mode: (a.mode & 0o7777) as u16,
            nlinks: a.nlink as usize,
            uid: a.uid as usize,
            gid: a.gid as usize,
            rdev: a.rdev as usize,
        }
    }

    /// What the kernel holds of it, without asking (`AT_STATX_DONT_SYNC`).
    pub fn cached_metadata(&self) -> Metadata {
        self.meta_of(&self.cached_attr())
    }

    /// The attributes a reply gave, kept for as long as it says.
    pub(super) fn took_attr(&self, out: &AttrOut) -> Result<Attr> {
        if out.attr.invalid() || (out.attr.mode ^ self.cached_attr().mode) & 0o170000 != 0 {
            self.bad.store(true, Ordering::Relaxed);
            return Err(FsError::DeviceError);
        }
        let until = now_ms().saturating_add(abi::valid_ms(out.attr_valid, out.attr_valid_nsec));
        *self.attr.lock() = AttrCache {
            attr: out.attr,
            until,
        };
        Ok(out.attr)
    }

    /// What it is said to be now: kept, or asked (`GETATTR`), of the open
    /// file `fh` if there is one.
    pub(super) fn getattr(&self, fh: Option<u64>) -> Result<Metadata> {
        self.check()?;
        {
            let c = self.attr.lock();
            // The root before `INIT` is answered is what the mount said
            // (`rootmode`, `user_id`, `group_id`): the mount itself, and
            // whatever looks at the new mount, does not wait for a server
            // that may be about to answer only after it.
            if c.until > now_ms() || (self.nodeid == abi::ROOT_ID && !self.conn.initialized()) {
                return Ok(self.meta_of(&c.attr));
            }
        }
        let body = Body::new()
            .u32(if fh.is_some() { abi::GETATTR_FH } else { 0 })
            .u32(0)
            .u64(fh.unwrap_or(0));
        let p = self
            .conn
            .call(abi::GETATTR, self.nodeid, body.0, abi::ATTR_OUT, false)
            .map_err(fs_err)?;
        let out = AttrOut::parse(&p).ok_or(FsError::DeviceError)?;
        let a = self.took_attr(&out)?;
        Ok(self.meta_of(&a))
    }

    /// A call made the file at least `end` long: kept so without asking,
    /// and the next look that may ask does.
    pub(super) fn grew_to(&self, end: u64) {
        let mut c = self.attr.lock();
        if end > c.attr.size {
            c.attr.size = end;
        }
        c.until = 0;
    }

    /// The attributes are old now: the next look asks.
    pub(super) fn stale(&self) {
        self.attr.lock().until = 0;
    }

    /// Change what `valid` says (`SETATTR`), of the open file `fh` if one.
    pub(super) fn setattr(&self, fh: Option<u64>, valid: u32, a: &Attr) -> Result<()> {
        self.check()?;
        let mut valid = valid;
        if fh.is_some() {
            valid |= abi::FATTR_FH;
        }
        let body = Body::new()
            .u32(valid)
            .u32(0)
            .u64(fh.unwrap_or(0))
            .u64(a.size)
            .u64(0) // lock_owner
            .u64(a.atime)
            .u64(a.mtime)
            .u64(a.ctime)
            .u32(a.atimensec)
            .u32(a.mtimensec)
            .u32(a.ctimensec)
            .u32(a.mode)
            .u32(0)
            .u32(a.uid)
            .u32(a.gid)
            .u32(0);
        let p = self
            .conn
            .call(abi::SETATTR, self.nodeid, body.0, abi::ATTR_OUT, false)
            .map_err(fs_err)?;
        let out = AttrOut::parse(&p).ok_or(FsError::DeviceError)?;
        self.took_attr(&out)?;
        Ok(())
    }

    pub(super) fn set_size(&self, fh: Option<u64>, len: usize) -> Result<()> {
        let a = Attr {
            size: len as u64,
            ..Attr::default()
        };
        self.setattr(fh, abi::FATTR_SIZE, &a)
    }

    /// Forget what is kept of `name` here (an `O_EXCL` open looks it up
    /// again, as `LOOKUP_EXCL` revalidates).
    pub(super) fn drop_name(&self, name: &str) {
        self.children.lock().remove(name);
    }

    /// Every name kept here, and the attributes: a notification said the
    /// node changed.
    pub(super) fn drop_all(&self) {
        self.children.lock().clear();
        self.stale();
    }

    /// `name` here: the node it is, or `None` for nothing there.
    pub(super) fn lookup(&self, name: &str) -> Result<Option<Arc<Node>>> {
        let fs = self.check()?;
        if name.len() > abi::NAME_MAX {
            return Err(FsError::NameTooLong);
        }
        let now = now_ms();
        if let Some(d) = self.children.lock().get(name) {
            if d.until > now {
                return Ok(d.node.clone());
            }
        }
        let reply = self.conn.call(
            abi::LOOKUP,
            self.nodeid,
            Body::new().name(name).0,
            abi::ENTRY_OUT,
            false,
        );
        let p = match reply {
            Err(LxError::ENOENT) => {
                self.children.lock().remove(name);
                return Ok(None);
            }
            Err(e) => return Err(fs_err(e)),
            Ok(p) => p,
        };
        let e = entry_of(&p).map_err(fs_err)?;
        let until = now.saturating_add(abi::valid_ms(e.entry_valid, e.entry_valid_nsec));
        if e.nodeid == 0 {
            let mut ch = self.children.lock();
            if until > now {
                ch.insert(String::from(name), Dentry { node: None, until });
            } else {
                ch.remove(name);
            }
            return Ok(None);
        }
        if e.attr.invalid() || e.nodeid == abi::ROOT_ID {
            if e.nodeid != abi::ROOT_ID {
                self.conn.forget(e.nodeid, 1);
            }
            return Err(FsError::DeviceError);
        }
        let node = match fs.node_for(&e, &self.arc()) {
            Ok(n) => n,
            Err(err) => {
                self.conn.forget(e.nodeid, 1);
                self.children.lock().remove(name);
                return Err(fs_err(err));
            }
        };
        let mut ch = self.children.lock();
        if until > now {
            ch.insert(
                String::from(name),
                Dentry {
                    node: Some(node.clone()),
                    until,
                },
            );
        } else {
            ch.remove(name);
        }
        Ok(Some(node))
    }

    /// A node the server made here (`MKNOD`, `MKDIR`, `SYMLINK`, `LINK`,
    /// `CREATE`): checked, counted, and kept under its name.
    pub(super) fn made(&self, name: &str, p: &[u8], want_type: Option<u32>) -> Result<Arc<Node>> {
        let fs = self.fs()?;
        let e = entry_of(p).map_err(fs_err)?;
        let bad = e.nodeid == 0
            || e.nodeid == abi::ROOT_ID
            || e.attr.invalid()
            || want_type.is_some_and(|t| (e.attr.mode & 0o170000) != t);
        if bad {
            if e.nodeid != 0 && e.nodeid != abi::ROOT_ID {
                self.conn.forget(e.nodeid, 1);
            }
            return Err(FsError::DeviceError);
        }
        let node = match fs.node_for(&e, &self.arc()) {
            Ok(n) => n,
            Err(err) => {
                self.conn.forget(e.nodeid, 1);
                return Err(fs_err(err));
            }
        };
        let now = now_ms();
        let until = now.saturating_add(abi::valid_ms(e.entry_valid, e.entry_valid_nsec));
        let mut ch = self.children.lock();
        if until > now {
            ch.insert(
                String::from(name),
                Dentry {
                    node: Some(node.clone()),
                    until,
                },
            );
        } else {
            ch.remove(name);
        }
        drop(ch);
        self.stale();
        Ok(node)
    }

    pub(super) fn mknod(&self, name: &str, mode: u32, rdev: u32, umask: u32) -> Result<Arc<Node>> {
        self.check()?;
        let body = Body::new().u32(mode).u32(rdev).u32(umask).u32(0).name(name);
        let p = self
            .conn
            .call(abi::MKNOD, self.nodeid, body.0, abi::ENTRY_OUT, false)
            .map_err(fs_err)?;
        self.made(name, &p, Some(mode & 0o170000))
    }

    pub(super) fn mkdir(&self, name: &str, mode: u32, umask: u32) -> Result<Arc<Node>> {
        self.check()?;
        let body = Body::new().u32(mode & 0o7777).u32(umask).name(name);
        let p = self
            .conn
            .call(abi::MKDIR, self.nodeid, body.0, abi::ENTRY_OUT, false)
            .map_err(fs_err)?;
        self.made(name, &p, Some(0o040000))
    }

    /// `ACCESS` with `mask` (`R_OK` 4, `W_OK` 2, `X_OK` 1; 0 is `F_OK`).
    pub(super) fn access(&self, mask: u32) -> core::result::Result<(), LxError> {
        self.check().map_err(LxError::from)?;
        if self.conn.default_permissions || self.conn.no_access.load(Ordering::Relaxed) {
            return Ok(());
        }
        let body = Body::new().u32(mask).u32(0);
        match self.conn.call(abi::ACCESS, self.nodeid, body.0, 0, false) {
            Err(LxError::ENOSYS) => {
                self.conn.no_access.store(true, Ordering::Relaxed);
                Ok(())
            }
            r => r.map(|_| ()),
        }
    }

    /// `STATFS`.
    pub(super) fn statfs(&self) -> core::result::Result<FsInfo, LxError> {
        self.check().map_err(LxError::from)?;
        let p = match self
            .conn
            .call(abi::STATFS, self.nodeid, Vec::new(), abi::KSTATFS, false)
        {
            // `fuse_statfs`: a server that does not say gives zeros.
            Err(LxError::ENOSYS) => alloc::vec![0u8; abi::KSTATFS],
            r => r?,
        };
        let u64_at = |at| abi::u64_at(&p, at).unwrap_or(0) as usize;
        let u32_at = |at| abi::u32_at(&p, at).unwrap_or(0) as usize;
        let bsize = u32_at(40);
        let frsize = u32_at(48);
        Ok(FsInfo {
            bsize,
            frsize: if frsize == 0 { bsize } else { frsize },
            blocks: u64_at(0),
            bfree: u64_at(8),
            bavail: u64_at(16),
            files: u64_at(24),
            ffree: u64_at(32),
            namemax: u32_at(44),
            ftype: FUSE_SUPER_MAGIC,
        })
    }

    pub(super) fn symlink(&self, name: &str, target: &str) -> Result<Arc<Node>> {
        self.check()?;
        let body = Body::new().name(name).name(target);
        let p = self
            .conn
            .call(abi::SYMLINK, self.nodeid, body.0, abi::ENTRY_OUT, false)
            .map_err(fs_err)?;
        self.made(name, &p, Some(0o120000))
    }

    /// `FUSE_CREATE`: make `name` and open it, in one request. `None` when
    /// the server does not take it (`ENOSYS`, from then on).
    pub(super) fn create_open(
        &self,
        name: &str,
        mode: u32,
        flags: u32,
        umask: u32,
    ) -> Result<Option<(Arc<Node>, abi::OpenOut)>> {
        self.check()?;
        if self.conn.no_create.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let body = Body::new()
            .u32(flags)
            .u32(mode)
            .u32(umask)
            .u32(0)
            .name(name);
        let reply = self.conn.call(
            abi::CREATE,
            self.nodeid,
            body.0,
            abi::ENTRY_OUT + abi::OPEN_OUT,
            false,
        );
        let p = match reply {
            Err(LxError::ENOSYS) => {
                self.conn.no_create.store(true, Ordering::Relaxed);
                return Ok(None);
            }
            Err(e) => return Err(fs_err(e)),
            Ok(p) => p,
        };
        let open = abi::OpenOut::parse(&p[abi::ENTRY_OUT..]).ok_or(FsError::DeviceError)?;
        match self.made(name, &p[..abi::ENTRY_OUT], Some(0o100000)) {
            Ok(node) => Ok(Some((node, open))),
            Err(e) => Err(e),
        }
    }

    fn other_node(other: &Arc<dyn INode>) -> Result<Arc<Node>> {
        if let Some(n) = other.downcast_ref::<Node>() {
            return Ok(n.arc());
        }
        if let Some(o) = other.downcast_ref::<super::open::FuseOpen>() {
            return Ok(o.node.clone());
        }
        Err(FsError::NotSameFs)
    }

    fn same_conn(&self, other: &Node) -> Result<()> {
        if Arc::ptr_eq(&self.conn, &other.conn) {
            Ok(())
        } else {
            Err(FsError::NotSameFs)
        }
    }

    /// `RENAME`/`RENAME2` of `old` here to `new` in `to`.
    pub(super) fn rename(
        &self,
        old: &str,
        to: &Arc<dyn INode>,
        new: &str,
        flags: u32,
    ) -> Result<()> {
        self.check()?;
        let to = Self::other_node(to)?;
        self.same_conn(&to)?;
        let moved = self.lookup(old)?.ok_or(FsError::EntryNotFound)?;
        // A directory into itself or below it: the server is never asked
        // (`lock_rename`'s `EINVAL`, which the VFS answers on Linux).
        if moved.is_dir() && to.has_ancestor(&moved) {
            return Err(FsError::InvalidParam);
        }
        // The name it goes to is looked up first: an error there is the
        // rename's.
        let replaced = to.lookup(new)?;
        let reply = if flags == 0 {
            let body = Body::new().u64(to.nodeid).name(old).name(new);
            self.conn.call(abi::RENAME, self.nodeid, body.0, 0, false)
        } else {
            if self.conn.no_rename2.load(Ordering::Relaxed) {
                return Err(FsError::InvalidParam);
            }
            let body = Body::new()
                .u64(to.nodeid)
                .u32(flags)
                .u32(0)
                .name(old)
                .name(new);
            let r = self.conn.call(abi::RENAME2, self.nodeid, body.0, 0, false);
            if r == Err(LxError::ENOSYS) {
                self.conn.no_rename2.store(true, Ordering::Relaxed);
                return Err(FsError::InvalidParam);
            }
            r
        };
        reply.map_err(fs_err)?;
        self.drop_name(old);
        to.drop_name(new);
        moved.stale();
        if let Some(r) = replaced {
            r.stale();
        }
        *moved.parent.lock() = Arc::downgrade(&to);
        self.stale();
        to.stale();
        Ok(())
    }

    /// A transient open for a read or write made without an open file (an
    /// `exec`, a path-based read): `OPEN`, the call, `RELEASE`.
    fn with_open<T>(&self, write: bool, f: impl FnOnce(u64) -> Result<T>) -> Result<T> {
        let flags = if write { 1 } else { 0 };
        let open = super::open::open_fh(self, flags, false)?;
        let r = f(open.fh);
        super::open::release(self, open.fh, flags, false, open.no_open);
        r
    }

    pub(super) fn read_fh(
        &self,
        fh: u64,
        offset: usize,
        buf: &mut [u8],
        flags: u32,
    ) -> Result<usize> {
        self.check()?;
        let max_read = self.conn.init().max_read as usize;
        let mut done = 0;
        while done < buf.len() {
            let want = (buf.len() - done).min(max_read.max(4096));
            let body = Body::new()
                .u64(fh)
                .u64((offset + done) as u64)
                .u32(want as u32)
                .u32(0)
                .u64(0)
                .u32(flags)
                .u32(0);
            let p = self
                .conn
                .call(abi::READ, self.nodeid, body.0, want, true)
                .map_err(fs_err)?;
            buf[done..done + p.len()].copy_from_slice(&p);
            done += p.len();
            if p.len() < want {
                break;
            }
        }
        Ok(done)
    }

    pub(super) fn write_fh(&self, fh: u64, offset: usize, buf: &[u8], flags: u32) -> Result<usize> {
        self.check()?;
        let max_write = self.conn.init().max_write as usize;
        let mut done = 0;
        while done < buf.len() || buf.is_empty() {
            let n = (buf.len() - done).min(max_write);
            let body = Body::new()
                .u64(fh)
                .u64((offset + done) as u64)
                .u32(n as u32)
                .u32(0)
                .u64(0)
                .u32(flags)
                .u32(0)
                .bytes(&buf[done..done + n]);
            let p = self
                .conn
                .call(abi::WRITE, self.nodeid, body.0, 8, false)
                .map_err(fs_err)?;
            let wrote = abi::u32_at(&p, 0).ok_or(FsError::DeviceError)? as usize;
            if wrote > n {
                return Err(FsError::DeviceError);
            }
            done += wrote;
            if buf.is_empty() || wrote < n {
                break;
            }
        }
        // The size and times moved, as the server keeps them.
        let mut c = self.attr.lock();
        let end = (offset + done) as u64;
        if end > c.attr.size {
            c.attr.size = end;
        }
        c.until = 0;
        Ok(done)
    }

    pub(super) fn readlink(&self) -> Result<Vec<u8>> {
        self.check()?;
        self.conn
            .call(abi::READLINK, self.nodeid, Vec::new(), 4096, true)
            .map_err(fs_err)
    }

    /// `READDIR` of the open directory `fh`, from its start to its end.
    pub(super) fn readdir_fh(&self, fh: u64) -> Result<Vec<ListedEntry>> {
        self.check()?;
        let mut out = Vec::new();
        let mut off = 0u64;
        loop {
            let body = Body::new()
                .u64(fh)
                .u64(off)
                .u32(4096)
                .u32(0)
                .u64(0)
                .u32(0)
                .u32(0);
            let p = self
                .conn
                .call(abi::READDIR, self.nodeid, body.0, 4096, true)
                .map_err(fs_err)?;
            let ents = abi::dirents(&p);
            if ents.is_empty() {
                break;
            }
            for (ino, next, typ, name) in ents {
                off = next;
                let name = String::from_utf8_lossy(name).to_string();
                let type_ = match typ {
                    4 => FileType::Dir,
                    10 => FileType::SymLink,
                    2 => FileType::CharDevice,
                    6 => FileType::BlockDevice,
                    1 => FileType::NamedPipe,
                    12 => FileType::Socket,
                    _ => FileType::File,
                };
                out.push(ListedEntry {
                    inode: ino as usize,
                    type_,
                    name,
                });
            }
            if out.len() > 1 << 20 {
                break;
            }
        }
        Ok(out)
    }

    pub(super) fn xattr_call(&self, call: XattrCall<'_>) -> Result<XattrOut> {
        self.check()?;
        let no = || FsError::OpNotSupported;
        if self.conn.no_xattr.load(Ordering::Relaxed) {
            return Err(no());
        }
        let ask = |op: u32, body: Vec<u8>, out: usize, var: bool| {
            let r = self.conn.call(op, self.nodeid, body, out, var);
            if r == Err(LxError::ENOSYS) {
                self.conn.no_xattr.store(true, Ordering::Relaxed);
                return Err(no());
            }
            r.map_err(|e| match e {
                LxError::ENODATA => FsError::EntryNotFound,
                e => fs_err(e),
            })
        };
        match call {
            XattrCall::Get(name) => {
                let p = ask(
                    abi::GETXATTR,
                    Body::new().u32(0).u32(0).name(name).0,
                    8,
                    false,
                )?;
                let size = abi::u32_at(&p, 0).ok_or(FsError::DeviceError)?;
                if size == 0 {
                    return Ok(XattrOut::Value(Vec::new()));
                }
                let v = ask(
                    abi::GETXATTR,
                    Body::new().u32(size).u32(0).name(name).0,
                    size as usize,
                    true,
                )?;
                Ok(XattrOut::Value(v))
            }
            XattrCall::List => {
                let p = ask(abi::LISTXATTR, Body::new().u32(0).u32(0).0, 8, false)?;
                let size = abi::u32_at(&p, 0).ok_or(FsError::DeviceError)?;
                if size == 0 {
                    return Ok(XattrOut::Names(Vec::new()));
                }
                let v = ask(
                    abi::LISTXATTR,
                    Body::new().u32(size).u32(0).0,
                    size as usize,
                    true,
                )?;
                Ok(XattrOut::Names(v))
            }
            XattrCall::Set { name, value, flags } => {
                let body = Body::new()
                    .u32(value.len() as u32)
                    .u32(flags)
                    .name(name)
                    .bytes(value);
                ask(abi::SETXATTR, body.0, 0, false)?;
                self.stale();
                Ok(XattrOut::Done)
            }
            XattrCall::Remove(name) => {
                ask(abi::REMOVEXATTR, Body::new().name(name).0, 0, false)?;
                self.stale();
                Ok(XattrOut::Done)
            }
        }
    }
}

impl INode for Node {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize> {
        if self.is_dir() {
            return Err(FsError::IsDir);
        }
        if self.cached_attr().mode & 0o170000 == 0o120000 {
            let t = self.readlink()?;
            let t = t.get(offset..).unwrap_or(&[]);
            let n = t.len().min(buf.len());
            buf[..n].copy_from_slice(&t[..n]);
            return Ok(n);
        }
        self.with_open(false, |fh| self.read_fh(fh, offset, buf, 0))
    }

    fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize> {
        if self.is_dir() {
            return Err(FsError::IsDir);
        }
        self.with_open(true, |fh| self.write_fh(fh, offset, buf, 1))
    }

    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: true,
            error: false,
            hangup: false,
        })
    }

    /// What is kept of it: as Linux's inode, which the VFS reads as it is
    /// and only `stat(2)` and the like refresh (see [`super::refresh`]).
    fn metadata(&self) -> Result<Metadata> {
        if self.bad.load(Ordering::Relaxed) {
            return Err(FsError::DeviceError);
        }
        Ok(self.cached_metadata())
    }

    fn set_metadata(&self, m: &Metadata) -> Result<()> {
        let cur = self.cached_attr();
        let mut valid = 0;
        let mut a = cur;
        if m.mode as u32 != cur.mode & 0o7777 {
            valid |= abi::FATTR_MODE;
            a.mode = (cur.mode & 0o170000) | (m.mode as u32 & 0o7777);
        }
        if m.uid as u32 != cur.uid {
            valid |= abi::FATTR_UID;
            a.uid = m.uid as u32;
        }
        if m.gid as u32 != cur.gid {
            valid |= abi::FATTR_GID;
            a.gid = m.gid as u32;
        }
        if (m.atime.sec as u64, m.atime.nsec as u32) != (cur.atime, cur.atimensec) {
            valid |= abi::FATTR_ATIME;
            a.atime = m.atime.sec as u64;
            a.atimensec = m.atime.nsec as u32;
        }
        if (m.mtime.sec as u64, m.mtime.nsec as u32) != (cur.mtime, cur.mtimensec) {
            valid |= abi::FATTR_MTIME;
            a.mtime = m.mtime.sec as u64;
            a.mtimensec = m.mtime.nsec as u32;
        }
        if valid == 0 {
            return Ok(());
        }
        self.setattr(None, valid, &a)
    }

    fn sync_all(&self) -> Result<()> {
        Ok(())
    }

    fn sync_data(&self) -> Result<()> {
        Ok(())
    }

    fn resize(&self, len: usize) -> Result<()> {
        self.set_size(None, len)
    }

    fn create2(
        &self,
        name: &str,
        type_: FileType,
        mode: u32,
        data: usize,
    ) -> Result<Arc<dyn INode>> {
        let (flags, umask) = super::create_flags().unwrap_or((0, 0));
        if type_ == FileType::File && super::create_flags().is_some() {
            // `open(O_CREAT)`: made and opened by one `CREATE`, unless the
            // server does not take it (then `MKNOD`, and `OPEN` after).
            if let Some((node, o)) =
                self.create_open(name, mode & 0o7777 | 0o100000, flags, umask)?
            {
                super::created_open(
                    node.clone(),
                    super::open::Opened {
                        fh: o.fh,
                        open_flags: o.open_flags,
                        no_open: false,
                    },
                );
                return Ok(node);
            }
        }
        match type_ {
            FileType::Dir => Ok(self.mkdir(name, mode, umask)?),
            FileType::SymLink => Err(FsError::NotSupported),
            t => Ok(self.mknod(name, type_bits(t) | (mode & 0o7777), data as u32, umask)?),
        }
    }

    fn link(&self, name: &str, other: &Arc<dyn INode>) -> Result<()> {
        self.check()?;
        let other = Self::other_node(other)?;
        self.same_conn(&other)?;
        let body = Body::new().u64(other.nodeid).name(name);
        let p = self
            .conn
            .call(abi::LINK, self.nodeid, body.0, abi::ENTRY_OUT, false)
            .map_err(fs_err)?;
        self.made(name, &p, None)?;
        other.stale();
        Ok(())
    }

    fn unlink(&self, name: &str) -> Result<()> {
        self.check()?;
        let node = self.lookup(name)?.ok_or(FsError::EntryNotFound)?;
        let op = if node.is_dir() {
            abi::RMDIR
        } else {
            abi::UNLINK
        };
        self.conn
            .call(op, self.nodeid, Body::new().name(name).0, 0, false)
            .map_err(fs_err)?;
        self.drop_name(name);
        node.stale();
        self.stale();
        Ok(())
    }

    fn move_(&self, old: &str, target: &Arc<dyn INode>, new: &str) -> Result<()> {
        self.rename(old, target, new, 0)
    }

    fn exchange(&self, name: &str, target: &Arc<dyn INode>, target_name: &str) -> Result<()> {
        self.rename(name, target, target_name, 2)
    }

    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        if !self.is_dir() {
            return Err(FsError::NotDir);
        }
        match name {
            "" | "." => {
                self.check()?;
                Ok(self.arc())
            }
            ".." => {
                self.check()?;
                if let Some(p) = self.parent.lock().upgrade() {
                    return Ok(p);
                }
                if self.nodeid == abi::ROOT_ID {
                    return Ok(self.arc());
                }
                Ok(self.lookup("..")?.ok_or(FsError::EntryNotFound)?)
            }
            _ => Ok(self.lookup(name)?.ok_or(FsError::EntryNotFound)?),
        }
    }

    fn get_entry(&self, id: usize) -> Result<String> {
        let list = self.entries_now()?;
        list.get(id)
            .map(|e| e.name.clone())
            .ok_or(FsError::EntryNotFound)
    }

    fn entries(&self) -> Option<Result<Arc<dyn rcore_fs::vfs::ListedEntries>>> {
        Some(
            self.entries_now()
                .map(|v| Arc::new(v) as Arc<dyn rcore_fs::vfs::ListedEntries>),
        )
    }

    fn io_control(&self, _cmd: u32, _data: usize) -> Result<usize> {
        Err(FsError::Errno(LxError::ENOTTY as i32))
    }

    fn xattr(&self, call: XattrCall<'_>) -> Option<Result<XattrOut>> {
        Some(self.xattr_call(call))
    }

    /// Always: without the `LISTXATTR` round trip to the server the default
    /// would send before every attribute call.
    fn keeps_xattrs(&self) -> bool {
        true
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        match self.fs.upgrade() {
            Some(fs) => fs,
            None => rcore_fs::vfs::no_fs(),
        }
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }
}

impl Node {
    /// The listing of the directory through a transient `OPENDIR`.
    fn entries_now(&self) -> Result<Vec<ListedEntry>> {
        if !self.is_dir() {
            return Err(FsError::NotDir);
        }
        let open = super::open::open_fh(self, 0, true)?;
        let r = self.readdir_fh(open.fh);
        super::open::release(self, open.fh, 0, true, open.no_open);
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir_entry(nodeid: u64) -> EntryOut {
        EntryOut {
            nodeid,
            generation: 1,
            entry_valid: 60,
            attr_valid: 60,
            entry_valid_nsec: 0,
            attr_valid_nsec: 0,
            attr: Attr {
                ino: nodeid,
                mode: 0o040755,
                nlink: 2,
                ..Attr::default()
            },
        }
    }

    fn fs() -> Arc<FuseFs> {
        FuseFs::new(Conn::new(0, 0, false, false, u32::MAX), 0o040755, None)
    }

    #[test]
    fn a_directory_named_under_itself_is_refused() {
        let fs = fs();
        let root = fs.root();
        let a = fs.node_for(&dir_entry(5), &root).unwrap();
        // The server answers a lookup in `a` with `a` again.
        assert_eq!(fs.node_for(&dir_entry(5), &a).err(), Some(LxError::ELOOP));
        // `a` still hangs from the root, and a walk up from it ends.
        assert!(Arc::ptr_eq(&a.parent.lock().upgrade().unwrap(), &root));
        let other = fs.node_for(&dir_entry(6), &root).unwrap();
        assert!(!a.has_ancestor(&other));
    }

    #[test]
    fn a_directory_named_under_its_own_child_is_refused() {
        let fs = fs();
        let root = fs.root();
        let a = fs.node_for(&dir_entry(5), &root).unwrap();
        let b = fs.node_for(&dir_entry(6), &a).unwrap();
        let c = fs.node_for(&dir_entry(7), &b).unwrap();
        // `a` looked up again two levels below itself: a ring a -> c -> b -> a.
        assert_eq!(fs.node_for(&dir_entry(5), &c).err(), Some(LxError::ELOOP));
        assert!(c.has_ancestor(&a));
        assert!(!a.has_ancestor(&c));
        // The same directory met elsewhere is fine: it moved there.
        let d = fs.node_for(&dir_entry(8), &root).unwrap();
        let moved = fs.node_for(&dir_entry(7), &d).unwrap();
        assert!(Arc::ptr_eq(&moved, &c));
        assert!(c.has_ancestor(&d));
    }

    #[test]
    fn a_ring_of_parent_links_ends_the_walk() {
        let fs = fs();
        let root = fs.root();
        let a = fs.node_for(&dir_entry(5), &root).unwrap();
        let b = fs.node_for(&dir_entry(6), &a).unwrap();
        // However one came to be, a walk up a ring stops.
        *a.parent.lock() = Arc::downgrade(&b);
        let stranger = fs.node_for(&dir_entry(9), &root).unwrap();
        *stranger.parent.lock() = Weak::new();
        assert!(b.has_ancestor(&stranger));
    }
}
