//! A process the boot code creates and then cannot start.

use super::*;

/// The process [`spawn`](super::spawn) is building, ended if the build
/// stops before its first thread starts.
///
/// `spawn` creates the process first and only then looks for its program,
/// checks it and loads it, and every one of those steps may give up. A
/// process abandoned there stayed in the root job for the rest of the
/// boot: a thread that never started cannot take a signal, so a `SIGKILL`
/// never ended it, and each VT shell whose program was missing was one
/// more such process (`SHELL=` pointing nowhere left six, pids 101-106).
/// The OOM killer, which sees processes and not programs, took them for
/// ordinary empty processes and killed them in turn, one every grace,
/// while the process filling memory went on.
pub(super) struct HalfBuilt(Option<Arc<Process>>);

impl HalfBuilt {
    /// Watch `proc` until [`Self::started`].
    pub(super) fn new(proc: &Arc<Process>) -> Self {
        HalfBuilt(Some(proc.clone()))
    }

    /// Its first thread is running: it is a process like any other now.
    pub(super) fn started(mut self) {
        self.0 = None;
    }
}

impl Drop for HalfBuilt {
    fn drop(&mut self) {
        if let Some(proc) = self.0.take() {
            // 127, the shell's "command not found".
            proc.exit(127);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use rcore_fs_ramfs::RamFS;

    /// A VT shell whose program is not there leaves no process behind.
    /// Before, the half-built process stayed in the root job for good, and
    /// no signal could end it.
    #[test]
    fn a_shell_whose_program_is_missing_leaves_no_process_behind() {
        const PID: KoID = 0x5100_0001;
        let shell = run_shell_on_vt(
            vec![String::from("/nonexistent")],
            Vec::new(),
            RamFS::new(),
            3,
            None,
            PID,
        );
        assert!(shell.is_none(), "a shell with no program cannot start");
        assert!(
            zircon_object::task::ROOT_JOB.find_process(PID).is_none(),
            "the half-built shell is still in the root job"
        );
    }
}
