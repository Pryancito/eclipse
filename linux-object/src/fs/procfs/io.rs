//! `/proc/<pid>/io` and `/proc/<pid>/task/<tid>/io`: the counters of
//! [`crate::thread::io_acct`], one thread's or the sum of a process's live
//! threads (`proc_tid_io_accounting` / `proc_tgid_io_accounting`).

use super::*;
use crate::thread::io_acct::IoTotals;
use crate::thread::ThreadExt;

/// The process directory's slot for `io` (see `pid_inode`): past the
/// namespace files.
pub(super) const PID_IO_SLOT: usize = 40;
/// The thread directory's slot for `io` (see `tid_inode`).
pub(super) const TID_IO_SLOT: usize = 4;

/// What `thread` has counted.
pub(super) fn thread_totals(thread: &Thread) -> IoTotals {
    thread
        .linux_ext()
        .map(|e| e.io.totals())
        .unwrap_or_default()
}

/// `/proc/<pid>/task/<tid>/io`.
pub(super) fn thread_text(thread: &Thread) -> String {
    thread_totals(thread).text()
}

/// `/proc/<pid>/io`: every live thread's, added up.
pub(super) fn process_text(proc: &Process) -> String {
    proc.threads()
        .iter()
        .fold(IoTotals::default(), |sum, t| sum + thread_totals(t))
        .text()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::LinuxProcess;
    use alloc::string::ToString;
    use rcore_fs_ramfs::RamFS;

    fn read_all(inode: &Arc<dyn INode>) -> String {
        let mut buf = [0u8; 512];
        let n = inode.read_at(0, &mut buf).unwrap();
        String::from_utf8_lossy(&buf[..n]).into_owned()
    }

    /// gVisor `PidTidIOAccounting` and `ProcPidStatusTest.HasBasicFields`:
    /// `/proc/<tid>` of a thread that is not the leader opens (it is not
    /// listed, but `proc_pid_lookup` finds any task), and each thread's
    /// `io` counts its own calls while `/proc/<pid>/io` adds them up.
    #[test]
    fn a_threads_tid_opens_under_proc_and_its_io_is_its_own() {
        let proc = Process::create_with_fixed_id_ext(
            &ROOT_JOB,
            9467,
            "io",
            LinuxProcess::new(RamFS::new(), 0),
        )
        .unwrap();
        let leader = Thread::create_linux(&proc).unwrap();
        let worker = Thread::create_linux(&proc).unwrap();
        assert_ne!(worker.id(), proc.id());
        worker.linux_ext().unwrap().io.write(1);
        worker.linux_ext().unwrap().io.write(1);
        leader.linux_ext().unwrap().io.read(5);

        let dir = PROC_ROOT.find(&worker.id().to_string()).unwrap();
        assert_eq!(dir.metadata().unwrap().inode, tid_inode(worker.id(), 0));
        let tid_io = read_all(&dir.find("io").unwrap());
        assert!(tid_io.contains("syscw: 2\n"), "{}", tid_io);
        assert!(tid_io.contains("syscr: 0\n"), "{}", tid_io);
        let pid_dir = PROC_ROOT.find(&proc.id().to_string()).unwrap();
        let pid_io = read_all(&pid_dir.find("io").unwrap());
        assert!(
            pid_io.starts_with("rchar: 5\nwchar: 2\nsyscr: 1\nsyscw: 2\n"),
            "{}",
            pid_io
        );
        // A number that is no task at all is still not there.
        assert!(PROC_ROOT.find("999999937").is_err());
        drop((leader, worker));
        proc.exit(0);
    }

    /// gVisor `RootInodeNumber`: `stat("/proc")` says inode 1.
    #[test]
    fn proc_itself_is_inode_one() {
        assert_eq!(PROC_ROOT.metadata().unwrap().inode, 1);
    }

    /// The slots are free: the process one past the namespace files and
    /// every other kind's, the thread one past `status`'s 3 and inside its
    /// block.
    #[test]
    fn io_slots_collide_with_nothing() {
        assert!(PID_IO_SLOT < PID_INODE_SLOTS);
        assert!(PID_IO_SLOT > PID_NS_DIR_SLOT + 8 + 2);
        assert!(TID_IO_SLOT < TID_INODE_SLOTS);
        assert!(TID_IO_SLOT > ProcTidFileKind::Status.slot());
    }
}
