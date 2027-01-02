//! `/proc/<tid>` for a thread that is not its process's leader: not listed
//! in `/proc`, but found, as `proc_pid_lookup` finds any task. It is the
//! thread's own directory (`/proc/<pid>/task/<tid>`, its `status` says its
//! own `Pid:`) with the process's `task` besides, as Linux's has: gVisor
//! `ProcTask.ChildTaskDir` lists `/proc/<tid>/task`.

use super::*;

/// `/proc/<tid>` of thread `tid` of process `pid`.
pub(super) fn of(pid: u64, tid: u64) -> Arc<dyn INode> {
    Arc::new(TidTop(ProcTidDirINode { pid, tid }))
}

struct TidTop(ProcTidDirINode);

impl INode for TidTop {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize> {
        self.0.read_at(offset, buf)
    }

    fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize> {
        self.0.write_at(offset, buf)
    }

    fn poll(&self) -> Result<PollStatus> {
        self.0.poll()
    }

    fn metadata(&self) -> Result<Metadata> {
        self.0.metadata()
    }

    fn walk_metadata(&self) -> Result<Metadata> {
        self.0.walk_metadata()
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        self.0.fs()
    }

    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(of(self.0.pid, self.0.tid)),
            ".." => Ok(PROC_ROOT.clone()),
            "task" => {
                self.0.find(".")?;
                Ok(Arc::new(ProcPidTaskDirINode { pid: self.0.pid }))
            }
            _ => self.0.find(name),
        }
    }

    fn get_entry(&self, id: usize) -> Result<String> {
        match self.0.get_entry(id) {
            Err(FsError::EntryNotFound) if id == ProcTidDirINode::entries().len() => {
                Ok("task".into())
            }
            other => other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::LinuxProcess;
    use crate::thread::ThreadExt;
    use alloc::string::ToString;
    use rcore_fs_ramfs::RamFS;

    /// `/proc/<tid>/task` holds the thread, and `/proc/<pid>/task/<tid>`
    /// has what gVisor's `VerifyPidDir` asks of it and no `task`.
    #[test]
    fn a_threads_own_top_directory_has_the_task_list_and_its_task_entry_not() {
        let proc = Process::create_with_fixed_id_ext(
            &ROOT_JOB,
            9473,
            "tidtop",
            LinuxProcess::new(RamFS::new(), 0),
        )
        .unwrap();
        let _leader = Thread::create_linux(&proc).unwrap();
        let worker = Thread::create_linux(&proc).unwrap();
        let tid = worker.id().to_string();
        let top = PROC_ROOT.find(&tid).unwrap();
        assert!(top.find("task").unwrap().find(&tid).is_ok());
        let names: Vec<String> = (0..).map_while(|i| top.get_entry(i).ok()).collect();
        assert_eq!(names.last().map(String::as_str), Some("task"));
        let inner = pid_dir_inode(proc.id())
            .find("task")
            .unwrap()
            .find(&tid)
            .unwrap();
        for name in ["exe", "fd", "io", "maps", "ns", "stat", "status"] {
            assert!(inner.find(name).is_ok(), "{}", name);
        }
        assert!(inner.find("task").is_err());
        proc.exit(0);
    }
}
