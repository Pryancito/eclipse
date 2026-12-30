//! `/dev/fuse` (char 10:229): the node, and the file every open of it is.
//!
//! A file opened from `/dev/fuse` is attached to no connection until a mount
//! names it (`fd=N`) or `FUSE_DEV_IOC_CLONE` gives it another file's. Until
//! then a read is `EPERM` and a poll says `POLLERR`, as Linux does. Once
//! attached, what the server reads is the connection's next request
//! ([`Conn::take`]) and what it writes is an answer ([`Conn::answer`]).
//! The last attached file closed aborts the connection: its files' callers
//! get errors instead of waiting for a server that has no way to answer.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use async_trait::async_trait;
use kernel_hal::user::UserInPtr;
use lock::Mutex;
use rcore_fs::vfs::{FileType, FsError, INode, Metadata, PollStatus as VfsPoll, Timespec};
use zircon_object::object::*;

use super::conn::Conn;
use crate::error::{LxError, LxResult};
use crate::fs::{FileLike, OpenFlags, PollEvents, PollStatus};
use crate::process::ProcessExt;
use crate::sync::Event;

/// `FUSE_DEV_IOC_CLONE`: attach this file to the connection of the file
/// whose descriptor the argument holds.
pub const FUSE_DEV_IOC_CLONE: usize = 0x8004_e500;

/// The `/dev/fuse` node; every open is a [`FuseDevFile`].
pub struct FuseDev {
    inode_id: usize,
}

impl FuseDev {
    pub fn new() -> Self {
        Self {
            inode_id: rcore_fs_devfs::DevFS::new_inode_id(),
        }
    }
}

impl Default for FuseDev {
    fn default() -> Self {
        Self::new()
    }
}

fn dev_metadata(inode: usize) -> Metadata {
    let zero = Timespec { sec: 0, nsec: 0 };
    Metadata {
        dev: rcore_fs::vfs::DEVFS_DEV,
        inode,
        size: 0,
        blk_size: 0,
        blocks: 0,
        atime: zero,
        mtime: zero,
        ctime: zero,
        type_: FileType::CharDevice,
        mode: 0o666,
        nlinks: 1,
        uid: 0,
        gid: 0,
        rdev: rcore_fs::vfs::make_rdev(10, 229),
    }
}

impl INode for FuseDev {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> rcore_fs::vfs::Result<usize> {
        Err(FsError::Errno(LxError::EPERM as i32))
    }

    fn write_at(&self, _offset: usize, _buf: &[u8]) -> rcore_fs::vfs::Result<usize> {
        Err(FsError::Errno(LxError::EPERM as i32))
    }

    fn poll(&self) -> rcore_fs::vfs::Result<VfsPoll> {
        Ok(VfsPoll {
            error: true,
            ..VfsPoll::default()
        })
    }

    fn metadata(&self) -> rcore_fs::vfs::Result<Metadata> {
        Ok(dev_metadata(self.inode_id))
    }

    fn as_any_ref(&self) -> &dyn core::any::Any {
        self
    }
}

/// One open of `/dev/fuse`.
pub struct FuseDevFile {
    base: KObjectBase,
    flags: Mutex<OpenFlags>,
    conn: Mutex<Option<Arc<Conn>>>,
    /// The connection's publication counts when this file was attached,
    /// by the masks `epoll` asks for: what an `EPOLLET` entry is measured
    /// against starts there, so an entry taken before the attach (on no
    /// connection, as Linux's never joins one's queue) sees no edge in it.
    seq_base: Mutex<Vec<(Event, u64)>>,
    inode_id: usize,
}

impl_kobject!(FuseDevFile);

impl FuseDevFile {
    pub fn new(flags: OpenFlags, node: &FuseDev) -> Arc<Self> {
        Arc::new(Self {
            base: KObjectBase::new(),
            flags: Mutex::new(flags),
            conn: Mutex::new(None),
            seq_base: Mutex::new(Vec::new()),
            inode_id: node.inode_id,
        })
    }

    /// The connection this file is attached to, if any.
    pub fn conn(&self) -> Option<Arc<Conn>> {
        self.conn.lock().clone()
    }

    /// A mount took this file: it is the connection's first one.
    /// `false` when it already has a connection.
    pub fn attach_new(&self, conn: &Arc<Conn>) -> bool {
        let mut c = self.conn.lock();
        if c.is_some() {
            return false;
        }
        *c = Some(conn.clone());
        self.take_base(conn);
        true
    }

    fn take_base(&self, conn: &Conn) {
        let bus = conn.bus.lock();
        *self.seq_base.lock() = [
            PollEvents::IN,
            PollEvents::OUT,
            PollEvents::IN | PollEvents::OUT,
        ]
        .iter()
        .map(|e| {
            let m = crate::fs::poll_events_to_bus_mask(*e);
            (m, bus.seq_for(m))
        })
        .collect();
    }

    /// `FUSE_DEV_IOC_CLONE` with `from`'s file.
    pub fn clone_from(&self, from: &Arc<dyn FileLike>) -> LxResult<usize> {
        let from = from
            .clone()
            .downcast_arc::<FuseDevFile>()
            .map_err(|_| LxError::EINVAL)?;
        let mut c = self.conn.lock();
        if c.is_some() {
            return Err(LxError::EINVAL);
        }
        let conn = from.conn().ok_or(LxError::EINVAL)?;
        if !conn.attach_dev() {
            return Err(LxError::EINVAL);
        }
        self.take_base(&conn);
        *c = Some(conn);
        Ok(0)
    }

    fn base_for(&self, mask: Event) -> u64 {
        self.seq_base
            .lock()
            .iter()
            .find(|(m, _)| *m == mask)
            .map_or(0, |(_, b)| *b)
    }

    fn status(&self) -> PollStatus {
        let none = PollStatus {
            read: false,
            write: false,
            error: true,
            hangup: false,
        };
        let Some(conn) = self.conn() else {
            return none;
        };
        if !conn.connected() {
            return none;
        }
        PollStatus {
            read: conn.has_requests(),
            write: true,
            error: false,
            hangup: false,
        }
    }
}

impl Drop for FuseDevFile {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.get_mut().take() {
            conn.detach_dev();
        }
    }
}

#[async_trait]
impl FileLike for FuseDevFile {
    fn flags(&self) -> OpenFlags {
        *self.flags.lock()
    }

    fn set_flags(&self, f: OpenFlags) -> LxResult {
        // `fuse_dev_fasync`: there is no connection to tell an unattached
        // file's owner about, and Linux says so.
        if f.contains(OpenFlags::ASYNC) && !self.flags().contains(OpenFlags::ASYNC) {
            let Some(conn) = self.conn() else {
                return Err(LxError::EPERM);
            };
            drop(conn);
        }
        self.flags.lock().take_settable(f);
        Ok(())
    }

    fn link_name(&self) -> String {
        String::from("/dev/fuse")
    }

    fn metadata(&self) -> LxResult<Metadata> {
        Ok(dev_metadata(self.inode_id))
    }

    fn is_char_device(&self) -> bool {
        true
    }

    async fn read(&self, buf: &mut [u8]) -> LxResult<usize> {
        loop {
            let conn = self.conn().ok_or(LxError::EPERM)?;
            if let Some(msg) = conn.take(buf.len())? {
                buf[..msg.len()].copy_from_slice(&msg);
                return Ok(msg.len());
            }
            if self.flags().non_block() {
                return Err(LxError::EAGAIN);
            }
            let bus = conn.bus.clone();
            drop(conn);
            crate::sync::wait_for_event(bus, Event::READABLE | Event::ERROR).await?;
        }
    }

    fn write(&self, buf: &[u8]) -> LxResult<usize> {
        let conn = self.conn().ok_or(LxError::EPERM)?;
        conn.answer(buf)
    }

    async fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> LxResult<usize> {
        Err(LxError::ESPIPE)
    }

    fn poll(&self, _events: PollEvents) -> LxResult<PollStatus> {
        Ok(self.status())
    }

    async fn async_poll(&self, events: PollEvents) -> LxResult<PollStatus> {
        loop {
            let status = self.status();
            if status.read || status.error || events.contains(PollEvents::OUT) {
                return Ok(status);
            }
            let Some(conn) = self.conn() else {
                return Ok(status);
            };
            let bus = conn.bus.clone();
            drop(conn);
            crate::sync::wait_for_event(bus, Event::READABLE | Event::ERROR).await?;
        }
    }

    fn subscribe_readiness(
        &self,
        events: PollEvents,
        waker: &core::task::Waker,
    ) -> Option<crate::sync::ReadinessSub> {
        let conn = self.conn()?;
        let mask = crate::fs::poll_events_to_bus_mask(events);
        Some(crate::sync::subscribe_readiness_on(&conn.bus, mask, waker))
    }

    fn readiness_seq(&self, events: PollEvents) -> Option<u64> {
        let Some(conn) = self.conn() else {
            return Some(0);
        };
        let mask = crate::fs::poll_events_to_bus_mask(events);
        let seq = conn.bus.lock().seq_for(mask);
        Some(seq.wrapping_sub(self.base_for(mask)))
    }

    fn edge_rearm(&self) -> bool {
        false
    }

    fn subscribe_edge(
        &self,
        events: PollEvents,
        waker: &core::task::Waker,
        seen: u64,
    ) -> Option<crate::sync::ReadinessSub> {
        let conn = self.conn()?;
        let mask = crate::fs::poll_events_to_bus_mask(events);
        Some(crate::sync::subscribe_edge_on(
            &conn.bus,
            mask,
            waker,
            seen.wrapping_add(self.base_for(mask)),
        ))
    }

    fn ioctl(&self, request: usize, arg1: usize, _arg2: usize, _arg3: usize) -> LxResult<usize> {
        if request != FUSE_DEV_IOC_CLONE {
            return Err(LxError::ENOTTY);
        }
        let fd: UserInPtr<u32> = arg1.into();
        let fd = fd.read()?;
        let proc = crate::cgroup::current_process().ok_or(LxError::EBADF)?;
        let from = proc
            .linux()
            .get_file_like(crate::fs::FileDesc::from(fd as usize))
            .map_err(|_| LxError::EBADF)?;
        self.clone_from(&from)
    }
}
