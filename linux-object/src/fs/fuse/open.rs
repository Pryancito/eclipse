//! A file or directory of a FUSE mount, opened: the server's handle (`fh`)
//! for it, which every read, write and listing names, and which goes back
//! to the server (`RELEASE`) when the last holder of the open file lets go.
//!
//! The open file's inode is a [`FuseOpen`]: it answers what needs the
//! handle and leaves the rest to the node as the mount shows it (its flags'
//! wrapper), so a lookup from an open directory, its device number and its
//! identity are the node's.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::any::Any;
use core::sync::atomic::Ordering;

use lock::Mutex;
use rcore_fs::vfs::{
    FileSystem, FileType, FsError, INode, ListedEntries, ListedEntry, Metadata, PollStatus, Result,
    XattrCall, XattrOut,
};

use super::abi::{self, Body};
use super::node::{fs_err, Node};
use crate::error::LxError;

/// What `OPEN` gave.
pub(super) struct Opened {
    pub fh: u64,
    pub open_flags: u32,
    /// The server does not take `OPEN`: nothing to release.
    pub no_open: bool,
}

/// `OPEN` or `OPENDIR` of `node` with the `open(2)` flags `flags`.
pub(super) fn open_fh(node: &Node, flags: u32, dir: bool) -> Result<Opened> {
    let conn = &node.conn;
    let no = if dir { &conn.no_opendir } else { &conn.no_open };
    if no.load(Ordering::Relaxed) {
        return Ok(Opened {
            fh: 0,
            open_flags: 0,
            no_open: true,
        });
    }
    // `fuse_open_common`: what only mattered for the lookup goes.
    let flags = flags & !(0o100 | 0o200 | 0o400); // O_CREAT, O_EXCL, O_NOCTTY
    let op = if dir { abi::OPENDIR } else { abi::OPEN };
    let r = conn.call(
        op,
        node.nodeid,
        Body::new().u32(flags).u32(0).0,
        abi::OPEN_OUT,
        false,
    );
    match r {
        Err(LxError::ENOSYS) => {
            no.store(true, Ordering::Relaxed);
            Ok(Opened {
                fh: 0,
                open_flags: 0,
                no_open: true,
            })
        }
        Err(e) => Err(fs_err(e)),
        Ok(p) => {
            let o = abi::OpenOut::parse(&p).ok_or(FsError::DeviceError)?;
            Ok(Opened {
                fh: o.fh,
                open_flags: o.open_flags,
                no_open: false,
            })
        }
    }
}

/// `RELEASE` or `RELEASEDIR` of `fh`, which nobody waits for.
pub(super) fn release(node: &Node, fh: u64, flags: u32, dir: bool, no_open: bool) {
    if no_open {
        return;
    }
    let op = if dir { abi::RELEASEDIR } else { abi::RELEASE };
    let body = Body::new().u64(fh).u32(flags).u32(0).u64(0);
    node.conn.send_background(op, node.nodeid, body.0);
}

/// An open file of a FUSE mount: see the module doc.
pub struct FuseOpen {
    /// The node as the mount shows it.
    outer: Arc<dyn INode>,
    pub node: Arc<Node>,
    pub fh: u64,
    /// The `open(2)` flags it was opened with.
    pub flags: u32,
    pub open_flags: u32,
    dir: bool,
    no_open: bool,
    /// The listing a read of the directory from its start took.
    listing: Mutex<Option<Arc<Vec<ListedEntry>>>>,
}

impl Drop for FuseOpen {
    fn drop(&mut self) {
        release(&self.node, self.fh, self.flags, self.dir, self.no_open);
    }
}

impl FuseOpen {
    pub(super) fn new(
        outer: Arc<dyn INode>,
        node: Arc<Node>,
        o: Opened,
        flags: u32,
        dir: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            outer,
            node,
            fh: o.fh,
            flags,
            open_flags: o.open_flags,
            dir,
            no_open: o.no_open,
            listing: Mutex::new(None),
        })
    }

    /// `GETATTR` of the open file, unless what is kept still holds.
    pub(super) fn refresh(&self) -> Result<Metadata> {
        self.node
            .getattr((!self.no_open && !self.dir).then_some(self.fh))
    }

    /// `FLUSH`, at each `close(2)` of a descriptor of it.
    pub fn flush(&self) -> core::result::Result<(), LxError> {
        let conn = &self.node.conn;
        if self.dir || self.no_open || conn.no_flush.load(Ordering::Relaxed) || !conn.connected() {
            return Ok(());
        }
        let body = Body::new().u64(self.fh).u32(0).u32(0).u64(0);
        match conn.call(abi::FLUSH, self.node.nodeid, body.0, 0, false) {
            Err(LxError::ENOSYS) => {
                conn.no_flush.store(true, Ordering::Relaxed);
                Ok(())
            }
            r => r.map(|_| ()),
        }
    }

    /// `FALLOCATE` of the open file.
    pub fn fallocate(&self, mode: u32, offset: u64, len: u64) -> core::result::Result<(), LxError> {
        let conn = &self.node.conn;
        if conn.no_fallocate.load(Ordering::Relaxed) {
            return Err(LxError::EOPNOTSUPP);
        }
        let body = Body::new()
            .u64(self.fh)
            .u64(offset)
            .u64(len)
            .u32(mode)
            .u32(0);
        match conn.call(abi::FALLOCATE, self.node.nodeid, body.0, 0, false) {
            Err(LxError::ENOSYS) => {
                conn.no_fallocate.store(true, Ordering::Relaxed);
                Err(LxError::EOPNOTSUPP)
            }
            Err(e) => Err(e),
            Ok(_) => {
                // `FALLOC_FL_KEEP_SIZE` (1) keeps the size; anything else
                // may have grown it, which the kernel knows without asking.
                self.node
                    .grew_to(if mode & 1 == 0 { offset + len } else { 0 });
                Ok(())
            }
        }
    }
}

impl INode for FuseOpen {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize> {
        if self.dir {
            return Err(FsError::IsDir);
        }
        self.node.read_fh(self.fh, offset, buf, self.flags)
    }

    fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize> {
        if self.dir {
            return Err(FsError::IsDir);
        }
        self.node.write_fh(self.fh, offset, buf, self.flags)
    }

    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: true,
            error: false,
            hangup: false,
        })
    }

    fn metadata(&self) -> Result<Metadata> {
        self.node.metadata()
    }

    fn set_metadata(&self, m: &Metadata) -> Result<()> {
        self.outer.set_metadata(m)
    }

    fn sync_all(&self) -> Result<()> {
        let conn = &self.node.conn;
        if self.no_open || conn.no_fsync.load(Ordering::Relaxed) {
            return Ok(());
        }
        let op = if self.dir { abi::FSYNCDIR } else { abi::FSYNC };
        let body = Body::new().u64(self.fh).u32(0).u32(0);
        match conn.call(op, self.node.nodeid, body.0, 0, false) {
            Err(LxError::ENOSYS) => {
                conn.no_fsync.store(true, Ordering::Relaxed);
                Ok(())
            }
            r => r.map(|_| ()).map_err(fs_err),
        }
    }

    fn sync_data(&self) -> Result<()> {
        self.sync_all()
    }

    fn resize(&self, len: usize) -> Result<()> {
        self.node.set_size((!self.no_open).then_some(self.fh), len)
    }

    fn create2(
        &self,
        name: &str,
        type_: FileType,
        mode: u32,
        data: usize,
    ) -> Result<Arc<dyn INode>> {
        self.outer.create2(name, type_, mode, data)
    }

    fn link(&self, name: &str, other: &Arc<dyn INode>) -> Result<()> {
        self.outer.link(name, other)
    }

    fn unlink(&self, name: &str) -> Result<()> {
        self.outer.unlink(name)
    }

    fn move_(&self, old: &str, target: &Arc<dyn INode>, new: &str) -> Result<()> {
        self.outer.move_(old, target, new)
    }

    fn exchange(&self, name: &str, target: &Arc<dyn INode>, target_name: &str) -> Result<()> {
        self.outer.exchange(name, target, target_name)
    }

    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        self.outer.find(name)
    }

    fn get_entry(&self, id: usize) -> Result<String> {
        let list = self.list()?;
        list.get(id)
            .map(|e| e.name.clone())
            .ok_or(FsError::EntryNotFound)
    }

    fn entries(&self) -> Option<Result<Arc<dyn ListedEntries>>> {
        if !self.dir {
            return Some(Err(FsError::NotDir));
        }
        // A listing from the start: the server is asked again.
        *self.listing.lock() = None;
        Some(self.list().map(|l| l as Arc<dyn ListedEntries>))
    }

    fn io_control(&self, _cmd: u32, _data: usize) -> Result<usize> {
        Err(FsError::Errno(LxError::ENOTTY as i32))
    }

    fn xattr(&self, call: XattrCall<'_>) -> Option<Result<XattrOut>> {
        self.outer.xattr(call)
    }

    fn keeps_xattrs(&self) -> bool {
        self.outer.keeps_xattrs()
    }

    fn preallocate(&self, _offset: usize, _len: usize) -> Option<Result<()>> {
        None
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        self.outer.fs()
    }

    fn node_identity(&self) -> Option<(usize, usize)> {
        self.outer.node_identity()
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }
}

impl FuseOpen {
    fn list(&self) -> Result<Arc<Vec<ListedEntry>>> {
        if let Some(l) = self.listing.lock().clone() {
            return Ok(l);
        }
        let l = Arc::new(if self.no_open {
            let o = open_fh(&self.node, 0, true)?;
            let r = self.node.readdir_fh(o.fh);
            release(&self.node, o.fh, 0, true, o.no_open);
            r?
        } else {
            self.node.readdir_fh(self.fh)?
        });
        *self.listing.lock() = Some(l.clone());
        Ok(l)
    }
}
