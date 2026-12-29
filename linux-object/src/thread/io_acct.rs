//! Per-thread I/O accounting: the `rchar`, `wchar`, `syscr` and `syscw` of
//! `/proc/<pid>/io` and `/proc/<pid>/task/<tid>/io` (Linux's
//! `task_io_accounting`, `add_rchar`/`add_wchar`/`inc_syscr`/`inc_syscw`).
//!
//! Atomics outside the thread's lock: every `read` and `write` of every
//! thread counts here, and nothing else needs them to agree with each other.

use alloc::string::String;
use core::sync::atomic::{AtomicU64, Ordering};

/// What one thread has read and written through system calls.
#[derive(Default)]
pub struct IoCounters {
    rchar: AtomicU64,
    wchar: AtomicU64,
    syscr: AtomicU64,
    syscw: AtomicU64,
}

/// A copy of [`IoCounters`], or the sum of several.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IoTotals {
    /// Bytes read by `read`-like calls.
    pub rchar: u64,
    /// Bytes written by `write`-like calls.
    pub wchar: u64,
    /// `read`-like calls.
    pub syscr: u64,
    /// `write`-like calls.
    pub syscw: u64,
}

impl IoCounters {
    /// A `read`-like call that moved `bytes` (0 for one that failed: Linux
    /// counts the call either way, `inc_syscr` before the result).
    pub fn read(&self, bytes: usize) {
        self.syscr.fetch_add(1, Ordering::Relaxed);
        self.rchar.fetch_add(bytes as u64, Ordering::Relaxed);
    }

    /// A `write`-like call that moved `bytes`.
    pub fn write(&self, bytes: usize) {
        self.syscw.fetch_add(1, Ordering::Relaxed);
        self.wchar.fetch_add(bytes as u64, Ordering::Relaxed);
    }

    /// What has been counted so far.
    pub fn totals(&self) -> IoTotals {
        IoTotals {
            rchar: self.rchar.load(Ordering::Relaxed),
            wchar: self.wchar.load(Ordering::Relaxed),
            syscr: self.syscr.load(Ordering::Relaxed),
            syscw: self.syscw.load(Ordering::Relaxed),
        }
    }
}

impl core::ops::Add for IoTotals {
    type Output = IoTotals;
    fn add(self, o: IoTotals) -> IoTotals {
        IoTotals {
            rchar: self.rchar + o.rchar,
            wchar: self.wchar + o.wchar,
            syscr: self.syscr + o.syscr,
            syscw: self.syscw + o.syscw,
        }
    }
}

impl IoTotals {
    /// The text of an `io` file, as `do_io_accounting` prints it. Storage
    /// bytes are not tracked: 0.
    pub fn text(&self) -> String {
        alloc::format!(
            "rchar: {}\nwchar: {}\nsyscr: {}\nsyscw: {}\nread_bytes: 0\nwrite_bytes: 0\ncancelled_write_bytes: 0\n",
            self.rchar, self.wchar, self.syscr, self.syscw
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// gVisor `PidTidIOAccounting`: each call counts once, failed or not,
    /// and the bytes it moved; the file has Linux's seven lines.
    #[test]
    fn calls_and_bytes_are_counted_and_printed_as_linux_prints_them() {
        let c = IoCounters::default();
        c.write(1);
        c.write(0);
        c.read(10);
        let t = c.totals();
        assert_eq!((t.rchar, t.wchar, t.syscr, t.syscw), (10, 1, 1, 2));
        let sum = t + t;
        assert_eq!(sum.syscw, 4);
        let text = t.text();
        assert!(text.starts_with("rchar: 10\nwchar: 1\nsyscr: 1\nsyscw: 2\n"));
        assert_eq!(text.lines().count(), 7);
    }
}
