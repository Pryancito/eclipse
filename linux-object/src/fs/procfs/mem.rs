//! `/proc/<pid>/mem`: the process's memory, at the offset that is the
//! address, read and written as a debugger does (`FOLL_FORCE`, through
//! [`crate::process::ptrace::peek`] and [`crate::process::ptrace::poke`]).
//!
//! The caller must be one that could `PTRACE_ATTACH` to the process
//! (`mm_access(task, PTRACE_MODE_ATTACH_FSCREDS)`), Yama included.

use super::*;
use crate::process::{ptrace, LinuxProcess, ProcessExt, CAP_SYS_PTRACE};
use zircon_object::vm::PAGE_SIZE;

/// The file's slot among the inode numbers of `/proc/<pid>`.
pub(super) const PID_MEM_SLOT: usize = 46;

/// `/proc/<pid>/mem`.
pub(super) struct ProcPidMemINode {
    pub(super) pid: u64,
    /// The image the process's memory held when the file was looked up
    /// (`proc_mem_open` takes the `mm`): after an `execve` the file reads
    /// and writes nothing, as Linux's of an `mm` that is gone.
    pub(super) image: Option<u64>,
}

/// Whether `caller` may reach the memory of `target`.
fn may_access(caller: Option<&Arc<Process>>, target: &Arc<Process>) -> bool {
    // The kernel reading its own procfs.
    let Some(caller) = caller else {
        return true;
    };
    if caller.id() == target.id() {
        return true;
    }
    let (Some(cl), Some(tl)) = (caller.try_linux(), target.try_linux()) else {
        return false;
    };
    let creds = cl.credentials();
    LinuxProcess::may_attach_to(&creds, &tl.credentials(), false, tl.dumpable())
        && ptrace::yama::may_attach(caller, target, creds.capable(CAP_SYS_PTRACE))
        && crate::landlock::may_ptrace_process(target)
}

/// Whether `inode` is a `/proc/<pid>/mem`, which has no end to seek from
/// (`mem_lseek`: `SEEK_END` is `EINVAL`).
pub(crate) fn is_pid_mem(inode: &dyn INode) -> bool {
    inode.as_any_ref().is::<ProcPidMemINode>()
}

impl ProcPidMemINode {
    /// The file of process `pid`, on the image its memory holds now.
    pub(super) fn new(pid: u64) -> Self {
        let image = crate::process::find_task(pid as _)
            .and_then(|p| p.try_linux().and_then(LinuxProcess::mem_image));
        ProcPidMemINode { pid, image }
    }

    /// The process, or `None` once it is gone or holds another image: its
    /// memory then reads and writes as nothing at all, as Linux's does once
    /// the `mm` is gone.
    fn live_target(&self) -> Result<Option<Arc<Process>>> {
        let Some(target) = crate::process::find_task(self.pid as _) else {
            return Ok(None);
        };
        if matches!(target.status(), zircon_object::task::Status::Exited(_)) {
            return Ok(None);
        }
        let now = target.try_linux().and_then(LinuxProcess::mem_image);
        if now.is_none() || now != self.image {
            return Ok(None);
        }
        if !may_access(current_process().as_ref(), &target) {
            return Err(FsError::NoPermission);
        }
        Ok(Some(target))
    }
}

impl INode for ProcPidMemINode {
    /// As much as can be read from `offset` on, a page at a time: a short
    /// read ends at the first page that is not there, and none at all is
    /// `EIO`.
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize> {
        let Some(target) = self.live_target()? else {
            return Ok(0);
        };
        let vmar = target.vmar();
        let mut done = 0;
        while done < buf.len() {
            let at = offset.checked_add(done).ok_or(FsError::InvalidParam)?;
            let n = (buf.len() - done).min(PAGE_SIZE - at % PAGE_SIZE);
            if !ptrace::peek(&vmar, at, &mut buf[done..done + n]) {
                break;
            }
            done += n;
        }
        if done == 0 && !buf.is_empty() {
            return Err(FsError::DeviceError);
        }
        Ok(done)
    }

    fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize> {
        let Some(target) = self.live_target()? else {
            return Ok(0);
        };
        let vmar = target.vmar();
        let mut done = 0;
        while done < buf.len() {
            let at = offset.checked_add(done).ok_or(FsError::InvalidParam)?;
            let n = (buf.len() - done).min(PAGE_SIZE - at % PAGE_SIZE);
            if !ptrace::poke(&vmar, at, &buf[done..done + n]) {
                break;
            }
            done += n;
        }
        if done == 0 && !buf.is_empty() {
            return Err(FsError::DeviceError);
        }
        Ok(done)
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
        let proc = crate::process::find_task(self.pid as _).ok_or(FsError::EntryNotFound)?;
        let metadata = file_metadata(pid_inode(self.pid, PID_MEM_SLOT), 0o600);
        Ok(owner::of(&proc, metadata))
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::procfs::proc_fs()
    }
}

/// What #3452 fixed from gVisor's `proc_test`: the memory of a process that
/// is gone reads and writes as nothing (Linux's once the `mm` is gone), and
/// the file has no end to seek from (`mem_lseek`: `SEEK_END` is `EINVAL`).
///
/// Fixed pids live in 63_74x here.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::LxError;
    use crate::fs::{File, OpenFlags, SeekFrom};
    use crate::thread::ThreadExt;
    use rcore_fs_ramfs::RamFS;
    use zircon_object::task::ROOT_JOB;

    #[test]
    fn a_pid_nobody_has_reads_and_writes_nothing() {
        let mem = ProcPidMemINode::new(63_749);
        let mut buf = [7u8; 16];
        assert_eq!(mem.read_at(0x1000, &mut buf), Ok(0));
        assert_eq!(buf, [7u8; 16], "and nothing was written into the buffer");
        assert_eq!(mem.write_at(0x1000, &buf), Ok(0));
    }

    #[test]
    fn a_process_that_has_exited_reads_and_writes_nothing() {
        // A child its parent has not waited for yet: a zombie, still found.
        let parent = Process::create_linux(&ROOT_JOB, RamFS::new(), 0, None, 63_740).unwrap();
        let proc = Process::fork_from(&parent).unwrap();
        zircon_object::task::Thread::create_linux(&proc).unwrap();
        proc.exit(0);
        assert!(
            crate::process::find_task(proc.id()).is_some(),
            "the premise: the dead process is still found"
        );
        let mem = ProcPidMemINode::new(proc.id() as u64);
        let mut buf = [7u8; 16];
        assert_eq!(mem.read_at(0x1000, &mut buf), Ok(0));
        assert_eq!(mem.write_at(0x1000, &buf), Ok(0));
    }

    #[test]
    fn a_file_opened_before_an_exec_reaches_nothing_of_the_new_image() {
        // The Mempodipper trick: a process opens its own `mem`, makes it
        // its stderr and execs a set-user-ID program, whose error messages
        // would then land in its own memory at the file's offset.
        let parent = Process::create_linux(&ROOT_JOB, RamFS::new(), 0, None, 63_745).unwrap();
        let proc = Process::fork_from(&parent).unwrap();
        zircon_object::task::Thread::create_linux(&proc).unwrap();
        let before = ProcPidMemINode::new(proc.id() as u64);
        assert!(before.image.is_some(), "the premise: a live image");
        assert!(matches!(before.live_target(), Ok(Some(_))));
        proc.linux().unshare_mm();
        assert!(matches!(before.live_target(), Ok(None)));
        let after = ProcPidMemINode::new(proc.id() as u64);
        assert!(
            matches!(after.live_target(), Ok(Some(_))),
            "a new open reaches it"
        );
    }

    #[test]
    fn seek_from_the_end_is_einval() {
        let inode: Arc<dyn INode> = Arc::new(ProcPidMemINode::new(63_748));
        assert!(is_pid_mem(&*inode));
        let f = File::new(inode, OpenFlags::RDONLY, String::from("/proc/63748/mem"));
        assert_eq!(f.seek(SeekFrom::End(0)), Err(LxError::EINVAL));
        assert_eq!(f.seek(SeekFrom::Start(0x4000)), Ok(0x4000));
    }
}
