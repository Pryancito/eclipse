//! `/proc/<pid>/ns`: one magic link per namespace the process is in.
//!
//! What a program reads them for is the number: `readlink` says
//! `mnt:[4026531841]`, and `stat` through the link says the same number as
//! `st_ino`, so two processes are in one namespace exactly when their links
//! agree. bubblewrap reads its child's (`namespace_ids_read`) right after the
//! `clone` that made the child's namespaces, and gives up if the directory is
//! not there.
//!
//! The mount namespace is each process's own; every other kind has only the
//! machine's one, with the number Linux gives it (`PROC_*_INIT_INO`).

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use core::any::Any;

use rcore_fs::vfs::{FileSystem, FileType, FsError, INode, Metadata, PollStatus, Result};

use super::{dev, link_metadata, owner, pid_inode, PID_NS_DIR_SLOT};
use crate::process::ProcessExt;

/// The links, in the order Linux lists them, with the number of the
/// machine's namespace of each kind (`include/linux/proc_ns.h`; `net` and
/// the initial `mnt` are not fixed there, and these are the numbers a Linux
/// boot gives them).
const KINDS: [(&str, u64); 9] = [
    ("cgroup", 0xEFFF_FFFB),
    ("ipc", 0xEFFF_FFFF),
    ("mnt", 0),
    ("net", 0xF000_0000),
    ("pid", 0xEFFF_FFFC),
    ("user", 0xEFFF_FFFD),
    ("uts", 0xEFFF_FFFE),
    // After the seven older ones, so their inode slots stay where they were.
    ("time", 0xEFFF_FFFA),
    ("time_for_children", 0xEFFF_FFFA),
];

/// The inode slot of the link of `KINDS[i]`: the seven first right after
/// the directory, the two time ones past the id maps.
fn link_slot(i: usize) -> usize {
    if i < 7 {
        PID_NS_DIR_SLOT + 1 + i
    } else {
        PID_NS_DIR_SLOT + 11 + (i - 7)
    }
}

/// `/proc/<pid>/ns`.
pub(super) struct NsDir {
    pid: u64,
}

impl NsDir {
    pub(super) fn new(pid: u64) -> Self {
        NsDir { pid }
    }
}

/// A namespace, as an nsfs file holds it: what `setns(2)` moves into.
#[derive(Clone)]
pub enum NsRef {
    /// A cgroup namespace, which is only its number here.
    Cgroup(u64),
    Ipc(Arc<crate::ipc::IpcNamespace>),
    Mnt(Arc<crate::fs::MountNamespace>),
    Net(Arc<crate::net::netns::NetNamespace>),
    Pid(Arc<crate::process::PidNamespace>),
    User(Arc<crate::process::UserNamespace>),
    Uts(Arc<crate::uname::UtsNamespace>),
    /// A time namespace, which is only its number here.
    Time(u64),
}

impl NsRef {
    /// Its `CLONE_NEW*` flag (`NS_GET_NSTYPE`).
    pub fn clone_flag(&self) -> u32 {
        match self {
            NsRef::Cgroup(_) => 0x0200_0000,
            NsRef::Ipc(_) => 0x0800_0000,
            NsRef::Mnt(_) => 0x0002_0000,
            NsRef::Net(_) => 0x4000_0000,
            NsRef::Pid(_) => 0x2000_0000,
            NsRef::User(_) => 0x1000_0000,
            NsRef::Uts(_) => 0x0400_0000,
            NsRef::Time(_) => 0x0000_0080,
        }
    }

    pub fn inum(&self) -> u64 {
        match self {
            NsRef::Cgroup(n) => *n,
            NsRef::Ipc(ns) => ns.inum(),
            NsRef::Mnt(ns) => ns.inum(),
            NsRef::Net(ns) => ns.inum(),
            NsRef::Pid(ns) => ns.inum(),
            NsRef::User(ns) => ns.inum(),
            NsRef::Uts(ns) => ns.inum(),
            NsRef::Time(n) => *n,
        }
    }
}

/// The namespaces of task `pid` (a process, or one of its threads: the
/// UTS, IPC and cgroup ones can be a thread's own), or `None` for one that
/// is gone.
pub fn namespaces_of(pid: u64) -> Option<alloc::vec::Vec<NsRef>> {
    let (proc, thread) = match crate::process::find_thread(pid as _) {
        Some((proc, thread)) => (proc, Some(thread)),
        None => (crate::process::find_task(pid as _)?, None),
    };
    let lp = proc.try_linux()?;
    let proxy = thread
        .as_deref()
        .and_then(crate::process::thread_nsproxy)
        .unwrap_or_else(|| lp.nsproxy());
    Some(alloc::vec![
        NsRef::Cgroup(proxy.cgroup),
        NsRef::Ipc(proxy.ipc),
        NsRef::Mnt(lp.mnt_ns()),
        NsRef::Net(proxy.net),
        NsRef::Pid(lp.pid_ns().clone()),
        NsRef::User(lp.user_ns()),
        NsRef::Uts(proxy.uts),
        NsRef::Time(proxy.time),
        NsRef::Time(proxy.time_for_children),
    ])
}

/// `pid`'s namespace of kind `name`, in [`KINDS`]'s order.
fn ns_of(pid: u64, name: &str) -> Option<NsRef> {
    let slot = KINDS.iter().position(|(n, _)| *n == name)?;
    namespaces_of(pid)?.into_iter().nth(slot)
}

/// The number of `pid`'s namespace of kind `name`, or `None` for a process
/// that is gone.
fn inum_of(pid: u64, name: &str) -> Option<u64> {
    ns_of(pid, name).map(|ns| ns.inum())
}

/// The namespace an open nsfs file (`/proc/<pid>/ns/<kind>`, opened through
/// the link) holds.
pub fn nsfs_target(inode: &Arc<dyn INode>) -> Option<NsRef> {
    inode
        .as_any_ref()
        .downcast_ref::<NsFile>()
        .and_then(|f| f.ns.clone())
}

impl INode for NsDir {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Err(FsError::IsDir)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::IsDir)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        let metadata = Metadata {
            type_: FileType::Dir,
            mode: 0o511,
            nlinks: 2,
            ..link_metadata(pid_inode(self.pid, PID_NS_DIR_SLOT), 0)
        };
        Ok(owner::of_pid(self.pid, metadata))
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(Arc::new(NsDir { pid: self.pid })),
            ".." => super::ProcFS::new()
                .root_inode()
                .find(&format!("{}", self.pid)),
            _ => {
                let slot = KINDS
                    .iter()
                    .position(|(n, _)| *n == name)
                    .ok_or(FsError::EntryNotFound)?;
                let proc = crate::process::find_task(self.pid as _)
                    .or_else(|| crate::process::find_thread(self.pid as _).map(|(p, _)| p))
                    .ok_or(FsError::EntryNotFound)?;
                super::check_innards_of(&proc)?;
                Ok(Arc::new(NsLink {
                    pid: self.pid,
                    name: KINDS[slot].0,
                    slot: link_slot(slot),
                }))
            }
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        match id {
            0 => Ok(String::from(".")),
            1 => Ok(String::from("..")),
            _ => KINDS
                .get(id - 2)
                .map(|(n, _)| String::from(*n))
                .ok_or(FsError::EntryNotFound),
        }
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::procfs::proc_fs()
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
}

/// `/proc/<pid>/ns/<kind>`: its text is `<kind>:[<number>]`, and it leads to
/// the namespace itself, a file whose inode number is that number.
struct NsLink {
    pid: u64,
    name: &'static str,
    slot: usize,
}

impl NsLink {
    fn text(&self) -> Result<String> {
        let inum = inum_of(self.pid, self.name).ok_or(FsError::EntryNotFound)?;
        // `time_for_children` names a time namespace like `time` does.
        let kind = self.name.strip_suffix("_for_children").unwrap_or(self.name);
        Ok(format!("{}:[{}]", kind, inum))
    }
}

impl INode for NsLink {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize> {
        let text = self.text()?;
        let bytes = text.as_bytes();
        let start = offset.min(bytes.len());
        let n = (bytes.len() - start).min(buf.len());
        buf[..n].copy_from_slice(&bytes[start..start + n]);
        Ok(n)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        let metadata = link_metadata(pid_inode(self.pid, self.slot), 0);
        Ok(owner::of_pid(self.pid, metadata))
    }
    fn jump(&self) -> Option<Result<(Arc<dyn INode>, String)>> {
        Some(self.text().map(|text| {
            let ns = ns_of(self.pid, self.name);
            let inum = ns.as_ref().map_or(0, |ns| ns.inum());
            (Arc::new(NsFile { inum, ns }) as Arc<dyn INode>, text)
        }))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
}

/// A namespace, as the nsfs inode a link leads to: a file that reads
/// nothing, whose inode number is the namespace's, and that holds the
/// namespace for `setns(2)`.
struct NsFile {
    inum: u64,
    ns: Option<NsRef>,
}

impl INode for NsFile {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Err(FsError::InvalidParam)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::InvalidParam)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: false,
            write: false,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(Metadata {
            type_: FileType::File,
            mode: 0o444,
            dev: dev(),
            ..link_metadata(self.inum as usize, 0)
        })
    }
    /// `NS_GET_NSTYPE` answers the kind; the other nsfs requests
    /// (`NS_GET_USERNS`, `NS_GET_PARENT`, ...) are not here, and anything
    /// else is not an nsfs request (`ENOTTY`).
    fn io_control(&self, cmd: u32, data: usize) -> Result<usize> {
        const NS_GET_NSTYPE: u32 = 0xb703;
        // `_IOR(0xb7, 0xd, __u64)`: the namespace's id, as the audit
        // records name it (its inode number here, unique as Linux's is).
        const NS_GET_ID: u32 = 0x8008_b70d;
        match (cmd, &self.ns) {
            (NS_GET_NSTYPE, Some(ns)) => Ok(ns.clone_flag() as usize),
            (NS_GET_ID, Some(ns)) => {
                kernel_hal::user::UserOutPtr::<u64>::from(data)
                    .write(ns.inum())
                    .map_err(|_| FsError::InvalidParam)?;
                Ok(0)
            }
            _ => Err(FsError::NotSupported),
        }
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_links_are_the_seven_kinds_with_linuxs_fixed_numbers() {
        let names: alloc::vec::Vec<&str> = KINDS.iter().map(|(n, _)| *n).collect();
        assert_eq!(
            names,
            [
                "cgroup",
                "ipc",
                "mnt",
                "net",
                "pid",
                "user",
                "uts",
                "time",
                "time_for_children"
            ]
        );
        assert_eq!(KINDS[5].1, 4026531837, "user: PROC_USER_INIT_INO");
        assert_eq!(KINDS[4].1, 4026531836, "pid: PROC_PID_INIT_INO");
        // The dir and the seven links fit in a process's inode slots.
        assert!(PID_NS_DIR_SLOT + 7 < super::super::PID_INODE_SLOTS);
        // The time ones between the id maps (dir + 8 ..= dir + 10) and the
        // io file.
        assert_eq!(link_slot(7), PID_NS_DIR_SLOT + 11);
        assert!(link_slot(8) < crate::fs::procfs::io::PID_IO_SLOT);
    }
}
