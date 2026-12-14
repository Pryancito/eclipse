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

use super::{dev, link_metadata, owner, pid_inode, ProcFS, PID_NS_DIR_SLOT};
use crate::process::ProcessExt;

/// The links, in the order Linux lists them, with the number of the
/// machine's namespace of each kind (`include/linux/proc_ns.h`; `net` and
/// the initial `mnt` are not fixed there, and these are the numbers a Linux
/// boot gives them).
const KINDS: [(&str, u64); 7] = [
    ("cgroup", 0xEFFF_FFFB),
    ("ipc", 0xEFFF_FFFF),
    ("mnt", 0),
    ("net", 0xF000_0000),
    ("pid", 0xEFFF_FFFC),
    ("user", 0xEFFF_FFFD),
    ("uts", 0xEFFF_FFFE),
];

/// `/proc/<pid>/ns`.
pub(super) struct NsDir {
    pid: u64,
}

impl NsDir {
    pub(super) fn new(pid: u64) -> Self {
        NsDir { pid }
    }
}

/// The number of `pid`'s namespace of kind `name`, or `None` for a process
/// that is gone.
fn inum_of(pid: u64, name: &str) -> Option<u64> {
    let proc = crate::process::find_task(pid as _)?;
    let (_, fixed) = KINDS.iter().find(|(n, _)| *n == name)?;
    match name {
        "mnt" => proc.try_linux().map(|lp| lp.mnt_ns().inum()),
        "user" => proc.try_linux().map(|lp| lp.user_ns().inum()),
        "pid" => proc.try_linux().map(|lp| lp.pid_ns().inum()),
        "uts" => proc.try_linux().map(|lp| lp.nsproxy().uts.inum()),
        "ipc" => proc.try_linux().map(|lp| lp.nsproxy().ipc.inum()),
        "cgroup" => proc.try_linux().map(|lp| lp.nsproxy().cgroup),
        _ => Some(*fixed),
    }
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
                let proc =
                    crate::process::find_task(self.pid as _).ok_or(FsError::EntryNotFound)?;
                super::check_innards_of(&proc)?;
                Ok(Arc::new(NsLink {
                    pid: self.pid,
                    name: KINDS[slot].0,
                    slot: PID_NS_DIR_SLOT + 1 + slot,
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
        Arc::new(ProcFS)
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
        Ok(format!("{}:[{}]", self.name, inum))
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
            let inum = inum_of(self.pid, self.name).unwrap_or(0);
            (Arc::new(NsFile { inum }) as Arc<dyn INode>, text)
        }))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
}

/// A namespace, as the nsfs inode a link leads to: a file that reads
/// nothing, whose inode number is the namespace's.
struct NsFile {
    inum: u64,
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
        assert_eq!(names, ["cgroup", "ipc", "mnt", "net", "pid", "user", "uts"]);
        assert_eq!(KINDS[5].1, 4026531837, "user: PROC_USER_INIT_INO");
        assert_eq!(KINDS[4].1, 4026531836, "pid: PROC_PID_INIT_INO");
        // The dir and the seven links fit in a process's inode slots.
        assert!(PID_NS_DIR_SLOT + KINDS.len() < super::super::PID_INODE_SLOTS);
    }
}
