//! `fusectl`: one directory per FUSE connection, named by the minor of its
//! mount's `st_dev`, with the files of `fs/fuse/control.c`:
//!
//! - `abort`: any write aborts the connection, as closing the last
//!   `/dev/fuse` file does; what waits gets `ECONNABORTED`.
//! - `waiting`: how many requests wait for their answer.
//! - `max_background`, `congestion_threshold`: numbers kept and shown.
//!
//! The tree is served at `/sys/fs/fuse/connections`, where it is mounted
//! on Linux, and `mount -t fusectl` anywhere else mounts it again.

use alloc::format;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::any::Any;
use core::sync::atomic::{AtomicU32, Ordering};

use lazy_static::lazy_static;
use rcore_fs::vfs::*;

use super::conn::{self, Conn};

/// `FUSE_CTL_SUPER_MAGIC`.
const FUSE_CTL_SUPER_MAGIC: u64 = 0x6573_5543;

lazy_static! {
    /// The `st_dev` of every `fusectl` node: one superblock, as Linux's
    /// `fuse_control_sb` is one.
    static ref CTL_DEV: usize = anon_dev();
    static ref CTL_FS: Arc<FuseCtlFs> = Arc::new(FuseCtlFs);
}

/// The minor of a connection's `st_dev`: its directory's name.
fn minor_of(dev: usize) -> usize {
    (dev & 0xff) | ((dev >> 12) & !0xff)
}

fn zero() -> Timespec {
    Timespec { sec: 0, nsec: 0 }
}

fn meta(inode: usize, type_: FileType, mode: u16, uid: u32, gid: u32) -> Metadata {
    Metadata {
        dev: *CTL_DEV,
        inode,
        size: 0,
        blk_size: 4096,
        blocks: 0,
        atime: zero(),
        mtime: zero(),
        ctime: zero(),
        type_,
        mode,
        nlinks: if type_ == FileType::Dir { 2 } else { 1 },
        uid: uid as usize,
        gid: gid as usize,
        rdev: 0,
    }
}

/// The connections alive, by name.
fn conns() -> Vec<(usize, Arc<Conn>)> {
    let mut all: Vec<_> = conn::all()
        .into_iter()
        .map(|c| (minor_of(c.dev), c))
        .collect();
    all.sort_by_key(|(m, _)| *m);
    all
}

/// The filesystem, for `mount -t fusectl`.
pub struct FuseCtlFs;

/// The one `fusectl` filesystem.
pub fn fs() -> Arc<FuseCtlFs> {
    CTL_FS.clone()
}

/// Its root, for `/sys/fs/fuse/connections`.
pub fn root() -> Arc<dyn INode> {
    Arc::new(CtlRoot)
}

impl FileSystem for FuseCtlFs {
    fn sync(&self) -> Result<()> {
        Ok(())
    }

    fn root_inode(&self) -> Arc<dyn INode> {
        root()
    }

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
            ftype: FUSE_CTL_SUPER_MAGIC,
        }
    }

    fn as_any_ref(&self) -> Option<&dyn Any> {
        Some(self)
    }
}

fn not_file() -> PollStatus {
    PollStatus {
        read: true,
        write: false,
        error: false,
        hangup: false,
    }
}

struct CtlRoot;

impl INode for CtlRoot {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Err(FsError::IsDir)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::IsDir)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(not_file())
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(meta(1, FileType::Dir, 0o755, 0, 0))
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        fs()
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        if matches!(name, "" | "." | "..") {
            return Ok(root());
        }
        let minor: usize = name.parse().map_err(|_| FsError::EntryNotFound)?;
        if format!("{minor}") != name {
            return Err(FsError::EntryNotFound);
        }
        conns()
            .into_iter()
            .find(|(m, _)| *m == minor)
            .map(|(_, c)| Arc::new(CtlDir(Arc::downgrade(&c))) as Arc<dyn INode>)
            .ok_or(FsError::EntryNotFound)
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        match id {
            0 => Ok(String::from(".")),
            1 => Ok(String::from("..")),
            i => conns()
                .get(i - 2)
                .map(|(m, _)| format!("{m}"))
                .ok_or(FsError::EntryNotFound),
        }
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
}

/// The files of a connection's directory, in `fuse_ctl_add_conn`'s order.
const FILES: [(&str, u16); 4] = [
    ("waiting", 0o400),
    ("abort", 0o200),
    ("max_background", 0o600),
    ("congestion_threshold", 0o600),
];

fn ino_of(conn: &Conn, slot: usize) -> usize {
    (minor_of(conn.dev) << 3) + 2 + slot
}

struct CtlDir(Weak<Conn>);

impl CtlDir {
    fn conn(&self) -> Result<Arc<Conn>> {
        self.0.upgrade().ok_or(FsError::EntryNotFound)
    }
}

impl INode for CtlDir {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Err(FsError::IsDir)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::IsDir)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(not_file())
    }
    fn metadata(&self) -> Result<Metadata> {
        let c = self.conn()?;
        Ok(meta(
            ino_of(&c, 0),
            FileType::Dir,
            0o500,
            c.user_id,
            c.group_id,
        ))
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        fs()
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "" | "." => Ok(Arc::new(CtlDir(self.0.clone()))),
            ".." => Ok(root()),
            _ => {
                let slot = FILES
                    .iter()
                    .position(|(n, _)| *n == name)
                    .ok_or(FsError::EntryNotFound)?;
                self.conn()?;
                Ok(Arc::new(CtlFile {
                    conn: self.0.clone(),
                    slot,
                }))
            }
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        match id {
            0 => Ok(String::from(".")),
            1 => Ok(String::from("..")),
            i => FILES
                .get(i - 2)
                .map(|(n, _)| String::from(*n))
                .ok_or(FsError::EntryNotFound),
        }
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
}

struct CtlFile {
    conn: Weak<Conn>,
    slot: usize,
}

impl CtlFile {
    fn conn(&self) -> Result<Arc<Conn>> {
        // `fuse_ctl_file_conn_get`: a connection gone is `ENOTCONN`.
        self.conn.upgrade().ok_or(FsError::Errno(107))
    }

    fn limit<'a>(&self, c: &'a Conn) -> Option<&'a AtomicU32> {
        match FILES[self.slot].0 {
            "max_background" => Some(&c.max_background),
            "congestion_threshold" => Some(&c.congestion_threshold),
            _ => None,
        }
    }
}

impl INode for CtlFile {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize> {
        let c = self.conn()?;
        let n = match FILES[self.slot].0 {
            "waiting" => c.waiting.load(Ordering::Relaxed),
            "abort" => return Err(FsError::Errno(22)),
            _ => self.limit(&c).map_or(0, |l| l.load(Ordering::Relaxed)),
        };
        let text = format!("{n}\n");
        let bytes = text.as_bytes();
        if offset >= bytes.len() {
            return Ok(0);
        }
        let len = buf.len().min(bytes.len() - offset);
        buf[..len].copy_from_slice(&bytes[offset..offset + len]);
        Ok(len)
    }

    fn write_at(&self, _offset: usize, buf: &[u8]) -> Result<usize> {
        let c = self.conn()?;
        if FILES[self.slot].0 == "abort" {
            c.abort();
            return Ok(buf.len());
        }
        let limit = self.limit(&c).ok_or(FsError::Errno(22))?;
        // `fuse_conn_limit_write`: an unsigned number that fits in 16 bits.
        let text = core::str::from_utf8(buf).map_err(|_| FsError::Errno(22))?;
        let n: u32 = text.trim().parse().map_err(|_| FsError::Errno(22))?;
        if n > u16::MAX as u32 {
            return Err(FsError::Errno(22));
        }
        limit.store(n, Ordering::Relaxed);
        Ok(buf.len())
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
        let c = self.conn()?;
        let mode = FILES[self.slot].1;
        Ok(meta(
            ino_of(&c, self.slot + 1),
            FileType::File,
            mode,
            c.user_id,
            c.group_id,
        ))
    }

    fn resize(&self, _len: usize) -> Result<()> {
        Ok(())
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        fs()
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_connection_has_its_directory_and_abort_ends_it() {
        let c = Conn::new(0, 0, false, false, 4096);
        let name = format!("{}", minor_of(c.dev));
        let dir = root().find(&name).expect("the connection's directory");
        let mut names = Vec::new();
        for i in 2.. {
            match dir.get_entry(i) {
                Ok(n) => names.push(n),
                Err(_) => break,
            }
        }
        assert_eq!(
            names,
            ["waiting", "abort", "max_background", "congestion_threshold"]
        );
        let mut buf = [0u8; 16];
        let n = dir
            .find("max_background")
            .unwrap()
            .read_at(0, &mut buf)
            .unwrap();
        assert_eq!(&buf[..n], b"12\n");
        assert!(c.connected());
        dir.find("abort").unwrap().write_at(0, b"1").unwrap();
        assert!(!c.connected());
        let bad = dir
            .find("congestion_threshold")
            .unwrap()
            .write_at(0, b"70000");
        assert!(bad.is_err());
    }

    #[test]
    fn a_name_that_is_not_a_connection_is_not_there() {
        assert!(root().find("abc").is_err());
        assert!(root().find("0999999").is_err());
    }
}
