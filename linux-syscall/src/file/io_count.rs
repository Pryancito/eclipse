//! Which calls `/proc/<pid>/io` counts, and how.
//!
//! Linux counts in the read and write paths themselves (`ksys_read`,
//! `do_readv`, `ksys_pread64`, ...: `inc_syscr` always, `add_rchar` with
//! what moved). Here the dispatcher counts after the call, from its number
//! and its answer: one place for every read and write.

use crate::Sys;
use core::convert::TryFrom;

/// Whether a call reads or writes, for its thread's I/O counters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IoCall {
    Read,
    Write,
}

/// What `sys` counts as, if anything.
pub(crate) fn io_call(sys: Sys) -> Option<IoCall> {
    match sys {
        Sys::READ | Sys::PREAD64 | Sys::READV | Sys::PREADV | Sys::PREADV2 => Some(IoCall::Read),
        Sys::WRITE | Sys::PWRITE64 | Sys::WRITEV | Sys::PWRITEV | Sys::PWRITEV2 => {
            Some(IoCall::Write)
        }
        _ => None,
    }
}

/// Counts call `num`, which answered `ret`, in `counters`.
pub(crate) fn count(
    counters: &linux_object::thread::io_acct::IoCounters,
    num: u32,
    ret: &crate::SysResult,
) {
    let Some(kind) = Sys::try_from(num).ok().and_then(io_call) else {
        return;
    };
    let bytes = match ret {
        Ok(n) => *n,
        Err(_) => 0,
    };
    match kind {
        IoCall::Read => counters.read(bytes),
        IoCall::Write => counters.write(bytes),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use linux_object::error::LxError;
    use linux_object::thread::io_acct::IoCounters;

    /// gVisor `PidTidIOAccounting`: a write of one byte is one `syscw` and
    /// one `wchar`; a failed read is still a `syscr`; other calls count
    /// nothing.
    #[test]
    fn reads_and_writes_count_and_nothing_else_does() {
        let c = IoCounters::default();
        count(&c, Sys::WRITE as u32, &Ok(1));
        count(&c, Sys::PWRITEV2 as u32, &Ok(3));
        count(&c, Sys::READ as u32, &Err(LxError::EAGAIN));
        count(&c, Sys::GETPID as u32, &Ok(7));
        let t = c.totals();
        assert_eq!((t.syscw, t.wchar, t.syscr, t.rchar), (2, 4, 1, 0));
    }
}
