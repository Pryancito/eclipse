//! `/proc/sys/kernel/ns_last_pid`: the last pid handed out in the reader's
//! PID namespace, and, written, where the next search for a free one starts
//! (`pid_ns_ctl_handler`). CRIU uses it to give a restored task back its
//! pid; LTP `pidfd_send_signal03` to fork a second child under the pid of a
//! first one it has reaped.

use super::*;
use crate::process::{CAP_CHECKPOINT_RESTORE, CAP_SYS_ADMIN};

/// Its inode number.
pub(super) const INODE: usize = 322;

/// The namespace of the process asking: `task_active_pid_ns(current)`.
fn caller_ns() -> Arc<crate::process::PidNamespace> {
    current_process()
        .and_then(|p| p.try_linux().map(|lp| lp.pid_ns().clone()))
        .unwrap_or_else(crate::process::PidNamespace::initial)
}

fn generate() -> String {
    alloc::format!("{}\n", caller_ns().last_number())
}

/// `checkpoint_restore_ns_capable(pid_ns->user_ns)` first, then the number
/// as `proc_dointvec_minmax` takes it: `0..pid_max`, else `EINVAL`.
fn store(text: &str) -> Result<()> {
    let ns = caller_ns();
    let caller = current_process();
    if let Some(lp) = caller.as_ref().and_then(|p| p.try_linux()) {
        let creds = lp.credentials();
        if !creds.ns_capable(ns.user_ns(), CAP_SYS_ADMIN)
            && !creds.ns_capable(ns.user_ns(), CAP_CHECKPOINT_RESTORE)
        {
            return Err(FsError::NotPermitted);
        }
    }
    let last: i64 = text.trim().parse().map_err(|_| FsError::InvalidParam)?;
    let last =
        <u32 as core::convert::TryFrom<i64>>::try_from(last).map_err(|_| FsError::InvalidParam)?;
    ns.set_last_number(last).map_err(|_| FsError::InvalidParam)
}

/// The file, `0666` as in Linux: the capability is what a write is checked
/// against, in whichever user namespace owns the caller's PID namespace.
pub(super) struct ProcSysNsLastPidINode;

impl INode for ProcSysNsLastPidINode {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize> {
        seq_read_at(generate, offset, buf)
    }

    fn write_at(&self, _offset: usize, buf: &[u8]) -> Result<usize> {
        let text = core::str::from_utf8(buf).map_err(|_| FsError::InvalidParam)?;
        store(text.trim_end_matches('\n'))?;
        Ok(buf.len())
    }

    fn resize(&self, _len: usize) -> Result<()> {
        Ok(())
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
        Ok(file_metadata(INODE, 0o666))
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::procfs::proc_fs()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_reads_the_last_pid_and_takes_a_new_one() {
        let file = ProcSysNsLastPidINode;
        let mut buf = [0u8; 32];
        let n = file.read_at(0, &mut buf).unwrap();
        let shown: u64 = core::str::from_utf8(&buf[..n])
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(
            shown,
            u64::from(crate::process::PidNamespace::initial().last_number())
        );
        assert_eq!(file.metadata().unwrap().mode, 0o666);
        assert!(file.write_at(0, b"-1\n").is_err(), "below 0 is EINVAL");
        assert!(file.write_at(0, b"4194304\n").is_err(), "pid_max is EINVAL");
        assert!(file.write_at(0, b"x").is_err());
    }
}
