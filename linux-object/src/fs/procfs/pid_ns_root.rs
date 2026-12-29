//! A `/proc` mounted from inside a PID namespace of its own (bubblewrap's
//! `--unshare-pid --proc /proc`): the same files as the machine's, but its
//! process directories are the namespace's, named by their numbers there,
//! and `self` is the reader's number there (`proc_pid_readdir` and
//! `proc_pid_lookup` over `proc_pid_ns(sb)`).
//!
//! What is inside `/proc/<pid>` is still the machine's view: a `stat`
//! there gives KoIDs.

use super::*;
use crate::process::PidNamespace;

/// The filesystem: a procfs for one PID namespace.
pub struct ProcNsFS {
    root: Arc<ProcNsRoot>,
}

impl ProcNsFS {
    pub fn new(ns: Arc<PidNamespace>) -> Self {
        Self {
            root: Arc::new(ProcNsRoot { ns }),
        }
    }
}

impl FileSystem for ProcNsFS {
    fn sync(&self) -> Result<()> {
        Ok(())
    }

    fn root_inode(&self) -> Arc<dyn INode> {
        self.root.clone()
    }

    fn info(&self) -> FsInfo {
        ProcFS.info()
    }
}

/// Its root directory.
pub(super) struct ProcNsRoot {
    ns: Arc<PidNamespace>,
}

impl ProcNsRoot {
    /// The processes it has a directory for, by number.
    fn pids(&self) -> Vec<(u32, u64)> {
        self.ns
            .members()
            .into_iter()
            .filter(|&(_, koid)| crate::process::find_task(koid).is_some())
            .collect()
    }
}

impl INode for ProcNsRoot {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Err(FsError::IsDir)
    }

    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::IsDir)
    }

    fn poll(&self) -> Result<PollStatus> {
        PROC_ROOT.poll()
    }

    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(PROC_ROOT_INO, 4 + self.pids().len()))
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        Arc::new(ProcNsFS {
            root: Arc::new(ProcNsRoot {
                ns: self.ns.clone(),
            }),
        })
    }

    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." | ".." => Ok(Arc::new(ProcNsRoot {
                ns: self.ns.clone(),
            })),
            "self" => Ok(Arc::new(NsSelfLink {
                ns: self.ns.clone(),
                thread: false,
            })),
            "thread-self" => Ok(Arc::new(NsSelfLink {
                ns: self.ns.clone(),
                thread: true,
            })),
            name => match super::proc_name_to_int(name)
                .and_then(|n| <u32 as core::convert::TryFrom<u64>>::try_from(n).ok())
            {
                Some(nr) => {
                    let koid = self.ns.koid_of(nr).ok_or(FsError::EntryNotFound)?;
                    crate::process::find_task(koid).ok_or(FsError::EntryNotFound)?;
                    Ok(Arc::new(ProcPidDirINode { pid: koid }))
                }
                None => PROC_ROOT.find(name),
            },
        }
    }

    fn get_entry(&self, id: usize) -> Result<String> {
        let fixed = 2 + PROC_ROOT_STATIC.len();
        if id < fixed {
            return PROC_ROOT.get_entry(id);
        }
        self.pids()
            .get(id - fixed)
            .map(|(n, _)| alloc::format!("{}", n))
            .ok_or(FsError::EntryNotFound)
    }
}

/// `self` and `thread-self` there: the reader's numbers in the namespace,
/// and nothing to follow for a reader outside it (`proc_self_get_link`:
/// `ENOENT`).
struct NsSelfLink {
    ns: Arc<PidNamespace>,
    thread: bool,
}

impl NsSelfLink {
    fn target(&self) -> Result<String> {
        let thread = kernel_hal::thread::get_current_thread()
            .and_then(|t| t.downcast::<Thread>().ok())
            .ok_or(FsError::EntryNotFound)?;
        let pid = self
            .ns
            .number_of(thread.proc().id())
            .ok_or(FsError::EntryNotFound)?;
        if !self.thread {
            return Ok(alloc::format!("{}", pid));
        }
        let tid = self
            .ns
            .number_of(thread.id())
            .ok_or(FsError::EntryNotFound)?;
        Ok(alloc::format!("{}/task/{}", pid, tid))
    }
}

impl INode for NsSelfLink {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize> {
        slice_read_at(self.target()?.as_bytes(), offset, buf)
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
        Ok(link_metadata(if self.thread { 28 } else { 19 }, 0))
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        Arc::new(ProcNsFS::new(self.ns.clone()))
    }
}
