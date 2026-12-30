//! Core dumps (`fs/coredump.c`, `fs/binfmt_elf.c`).
//!
//! A process killed by a signal whose default action is "core" -- `SIGQUIT`,
//! `SIGILL`, `SIGTRAP`, `SIGABRT`, `SIGBUS`, `SIGFPE`, `SIGSEGV`, `SIGXCPU`,
//! `SIGXFSZ`, `SIGSYS` -- leaves an ELF core of itself behind, written where
//! `/proc/sys/kernel/core_pattern` says ([`pattern`]), and its parent's
//! `wait` sees `WCOREDUMP`.
//!
//! What is here is the part that does not depend on how a thread runs: the
//! settings, the pattern, the socket protocol ([`proto`]), the writer
//! ([`emit`]) and the file layout ([`elf`]). The dying thread's side --
//! stopping the other threads, reading the registers, opening the target --
//! is the loader's (`loader/src/linux/coredump.rs`).

pub mod collect;
pub mod elf;
pub mod emit;
pub mod pattern;
pub mod proto;

use crate::signal::Signal;
use alloc::string::String;
use core::sync::atomic::{AtomicI32, AtomicU32, Ordering};
use lazy_static::lazy_static;
use lock::Mutex;

lazy_static! {
    /// `kernel.core_pattern`.
    static ref CORE_PATTERN: Mutex<String> = Mutex::new(String::from("core"));
}

/// `kernel.core_uses_pid`.
static CORE_USES_PID: AtomicI32 = AtomicI32::new(0);
/// `kernel.core_pipe_limit`: how many helpers may run at once, and with a
/// limit set the dying process waits for its helper to finish.
static CORE_PIPE_LIMIT: AtomicU32 = AtomicU32::new(0);
/// How many `|` helpers are reading a dump right now.
static CORE_PIPE_COUNT: AtomicU32 = AtomicU32::new(0);
/// `kernel.core_sort_vma`: dump the smallest mappings first.
static CORE_SORT_VMA: AtomicU32 = AtomicU32::new(0);
/// `kernel.core_file_note_size_limit`.
static CORE_FILE_NOTE_SIZE_LIMIT: AtomicU32 = AtomicU32::new(NOTE_SIZE_DEFAULT);

/// `CORE_FILE_NOTE_SIZE_DEFAULT`, which is also the sysctl's minimum.
pub const NOTE_SIZE_DEFAULT: u32 = 4 << 20;
/// `CORE_FILE_NOTE_SIZE_MAX`.
pub const NOTE_SIZE_MAX: u32 = 16 << 20;
/// `kernel.core_modes`: what `core_pattern` can name.
pub const CORE_MODES: &str = "file\npipe\nsocket";

/// The pattern as it is now.
pub fn core_pattern() -> String {
    CORE_PATTERN.lock().clone()
}

/// `proc_dostring_coredump`: store a written pattern, refused (`false`)
/// when it is a socket pattern no socket could be found by.
pub fn set_core_pattern(written: &[u8], initial_mnt_ns: bool) -> bool {
    let kept = pattern::stored_pattern(written);
    let Ok(text) = core::str::from_utf8(kept) else {
        return false;
    };
    if !pattern::check_socket_pattern(text, initial_mnt_ns) {
        return false;
    }
    *CORE_PATTERN.lock() = String::from(text);
    true
}

pub fn core_uses_pid() -> i32 {
    CORE_USES_PID.load(Ordering::Relaxed)
}
pub fn set_core_uses_pid(v: i32) {
    CORE_USES_PID.store(v, Ordering::Relaxed)
}
pub fn core_pipe_limit() -> u32 {
    CORE_PIPE_LIMIT.load(Ordering::Relaxed)
}
/// `false` for a value out of `0..=INT_MAX`.
pub fn set_core_pipe_limit(v: i64) -> bool {
    if !(0..=i32::MAX as i64).contains(&v) {
        return false;
    }
    CORE_PIPE_LIMIT.store(v as u32, Ordering::Relaxed);
    true
}
pub fn core_sort_vma() -> u32 {
    CORE_SORT_VMA.load(Ordering::Relaxed)
}
/// `false` for anything but 0 and 1.
pub fn set_core_sort_vma(v: i64) -> bool {
    if !(0..=1).contains(&v) {
        return false;
    }
    CORE_SORT_VMA.store(v as u32, Ordering::Relaxed);
    true
}
pub fn core_file_note_size_limit() -> u32 {
    CORE_FILE_NOTE_SIZE_LIMIT.load(Ordering::Relaxed)
}
/// `false` outside [`NOTE_SIZE_DEFAULT`]`..=`[`NOTE_SIZE_MAX`].
pub fn set_core_file_note_size_limit(v: i64) -> bool {
    if !(NOTE_SIZE_DEFAULT as i64..=NOTE_SIZE_MAX as i64).contains(&v) {
        return false;
    }
    CORE_FILE_NOTE_SIZE_LIMIT.store(v as u32, Ordering::Relaxed);
    true
}

/// A `|` helper slot, given back when dropped (`core_pipe_count`).
pub struct PipeSlot(());

impl PipeSlot {
    /// Take a slot; `None` when `core_pipe_limit` is set and that many
    /// helpers already run ("over core_pipe_limit, skipping core dump").
    pub fn take() -> Option<Self> {
        let n = CORE_PIPE_COUNT.fetch_add(1, Ordering::AcqRel) + 1;
        let limit = core_pipe_limit();
        let slot = PipeSlot(());
        if limit != 0 && limit < n {
            return None;
        }
        Some(slot)
    }
}

impl Drop for PipeSlot {
    fn drop(&mut self) {
        CORE_PIPE_COUNT.fetch_sub(1, Ordering::AcqRel);
    }
}

/// `sig_kernel_coredump`: the signals whose default action dumps core.
pub fn dumps_core(sig: Signal) -> bool {
    matches!(
        sig,
        Signal::SIGQUIT
            | Signal::SIGILL
            | Signal::SIGTRAP
            | Signal::SIGABRT
            | Signal::SIGBUS
            | Signal::SIGFPE
            | Signal::SIGSEGV
            | Signal::SIGXCPU
            | Signal::SIGXFSZ
            | Signal::SIGSYS
    )
}

/// `PIDFD_COREDUMPED`, `PIDFD_COREDUMP_SKIP`, `PIDFD_COREDUMP_USER`,
/// `PIDFD_COREDUMP_ROOT`: the `coredump_mask` a pidfd reports.
pub const PIDFD_COREDUMPED: u32 = 1 << 0;
pub const PIDFD_COREDUMP_SKIP: u32 = 1 << 1;
pub const PIDFD_COREDUMP_USER: u32 = 1 << 2;
pub const PIDFD_COREDUMP_ROOT: u32 = 1 << 3;

/// `pidfs_coredump_mask`: how a process of this dumpable mode would be
/// dumped (`SUID_DUMP_DISABLE`, `SUID_DUMP_USER`, `SUID_DUMP_ROOT`).
pub fn coredump_mask_of(dumpable: u8) -> u32 {
    match dumpable {
        0 => PIDFD_COREDUMP_SKIP,
        2 => PIDFD_COREDUMP_ROOT,
        _ => PIDFD_COREDUMP_USER,
    }
}

/// What a pidfd says of a dump that happened (`pidfs_coredump`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Dumped {
    /// [`PIDFD_COREDUMPED`] and how it was dumped.
    pub mask: u32,
    /// The signal that killed it and its `si_code`.
    pub signal: u32,
    pub code: i32,
    /// The thread that dumped: its own pidfd reports the dump as well.
    pub tid: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_core_signals_are_the_ones_signal7_lists() {
        for s in [
            Signal::SIGQUIT,
            Signal::SIGILL,
            Signal::SIGTRAP,
            Signal::SIGABRT,
            Signal::SIGBUS,
            Signal::SIGFPE,
            Signal::SIGSEGV,
            Signal::SIGXCPU,
            Signal::SIGXFSZ,
            Signal::SIGSYS,
        ] {
            assert!(dumps_core(s), "{:?}", s);
        }
        for s in [
            Signal::SIGKILL,
            Signal::SIGTERM,
            Signal::SIGINT,
            Signal::SIGPIPE,
        ] {
            assert!(!dumps_core(s), "{:?}", s);
        }
    }

    #[test]
    fn pipe_slots_are_held_to_the_limit() {
        assert!(set_core_pipe_limit(1));
        let a = PipeSlot::take();
        assert!(a.is_some());
        assert!(PipeSlot::take().is_none());
        drop(a);
        assert!(PipeSlot::take().is_some());
        assert!(set_core_pipe_limit(0));
        assert!(!set_core_pipe_limit(-1));
    }

    #[test]
    fn the_note_size_limit_has_its_bounds() {
        assert!(!set_core_file_note_size_limit(1));
        assert!(!set_core_file_note_size_limit(NOTE_SIZE_MAX as i64 + 1));
        assert!(set_core_file_note_size_limit(NOTE_SIZE_MAX as i64));
        assert!(set_core_file_note_size_limit(NOTE_SIZE_DEFAULT as i64));
    }

    #[test]
    fn pidfd_masks_follow_dumpable() {
        assert_eq!(coredump_mask_of(0), PIDFD_COREDUMP_SKIP);
        assert_eq!(coredump_mask_of(1), PIDFD_COREDUMP_USER);
        assert_eq!(coredump_mask_of(2), PIDFD_COREDUMP_ROOT);
    }
}
