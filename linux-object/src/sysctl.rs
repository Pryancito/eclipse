//! The `/proc/sys` limits that are numbers the kernel reads where it
//! enforces them, and nothing more: no table of their own holds them.
//!
//! Each was a constant that its `/proc/sys` file only showed, so a write was
//! refused (`EACCES` from the file's mode) and every program or test that
//! tunes the machine before it runs -- LTP's `fcntl35`, `inotify06`,
//! `unshare03`, `syslog11`, `kmsg01` -- stopped there. Here each is a value
//! with Linux's default, the range `proc_dointvec_minmax` (or the knob's own
//! handler) takes, and the place that applies it reads it from here:
//!
//! * `fs.pipe-max-size`: `fcntl(F_SETPIPE_SZ)` and a new pipe's size
//!   without `CAP_SYS_RESOURCE`;
//! * `fs.nr_open`: `setrlimit(RLIMIT_NOFILE)`, and a descriptor table copied
//!   by `unshare(CLONE_FILES)`;
//! * `fs.inotify.*`: `inotify_init1` and `inotify_add_watch`;
//! * `kernel.printk`: the console log levels `syslog(2)` sets;
//! * `kernel.keys.*`: the key quotas, for `add_key` to charge;
//! * `vm.overcommit_memory` and `vm.overcommit_ratio`: `mmap`.
//!
//! The limits with a home elsewhere are set there: `kernel.pid_max` in the
//! pid pool (`zircon_object::object::set_pid_max`), the System V IPC ones
//! per IPC namespace ([`crate::ipc::IpcNamespace`]), `vm.min_free_kbytes` in
//! the frame allocator (`kernel_hal::mem::min_free`) and
//! `kernel.sched_rr_timeslice_ms` in the scheduler.

use core::sync::atomic::{AtomicI32, AtomicU64, AtomicUsize, Ordering};

use crate::error::{LxError, LxResult};

/// `proc_dointvec`'s reading of a write: integers separated by blanks (or
/// commas, which `proc_get_long` takes as separators too), at most `max` of
/// them, nothing else. `EINVAL` for anything that is not one.
pub fn parse_ints(text: &str, max: usize) -> LxResult<alloc::vec::Vec<i64>> {
    let mut out = alloc::vec::Vec::new();
    for word in text.split(|c: char| c.is_ascii_whitespace() || c == ',') {
        if word.is_empty() {
            continue;
        }
        if out.len() == max {
            return Err(LxError::EINVAL);
        }
        out.push(word.parse::<i64>().map_err(|_| LxError::EINVAL)?);
    }
    if out.is_empty() {
        return Err(LxError::EINVAL);
    }
    Ok(out)
}

/// One integer in `min..=max`, as `proc_dointvec_minmax` takes it.
pub fn parse_int_in(text: &str, min: i64, max: i64) -> LxResult<i64> {
    let v = parse_ints(text, 1)?[0];
    if v < min || v > max {
        return Err(LxError::EINVAL);
    }
    Ok(v)
}

/// `INT_MAX`, the top of most of these ranges.
pub const INT_MAX: i64 = i32::MAX as i64;

// ---------------------------------------------------------------------------
// fs.pipe-max-size

/// `pipe_max_size`'s default: 1 MiB.
pub const PIPE_MAX_SIZE_DEFAULT: usize = 1024 * 1024;

static PIPE_MAX_SIZE: AtomicUsize = AtomicUsize::new(PIPE_MAX_SIZE_DEFAULT);

/// `fs.pipe-max-size`: the most an unprivileged `F_SETPIPE_SZ` may ask
/// for, and the size of a new pipe of an unprivileged user when that is
/// below the default.
pub fn pipe_max_size() -> usize {
    PIPE_MAX_SIZE.load(Ordering::Relaxed)
}

/// `round_pipe_size`: one page at least, a power of two, and `None` past
/// 2^31 (what `pipe_set_size` and `proc_dopipe_max_size` answer `EINVAL`).
pub fn round_pipe_size(size: u64) -> Option<usize> {
    if size > 1 << 31 {
        return None;
    }
    Some((size as usize).max(4096).next_power_of_two())
}

/// `proc_dopipe_max_size`: an unsigned number, rounded as a pipe size is.
pub fn set_pipe_max_size(text: &str) -> LxResult<()> {
    let v = parse_ints(text, 1)?[0];
    if v < 0 {
        return Err(LxError::EINVAL);
    }
    let size = round_pipe_size(v as u64).ok_or(LxError::EINVAL)?;
    PIPE_MAX_SIZE.store(size, Ordering::Relaxed);
    Ok(())
}

// ---------------------------------------------------------------------------
// fs.nr_open

/// `sysctl_nr_open`'s default, `NR_OPEN` (1024 * 1024).
pub const NR_OPEN_DEFAULT: u64 = 1024 * 1024;
/// `sysctl_nr_open_min`: `BITS_PER_LONG`.
pub const NR_OPEN_MIN: i64 = 64;
/// `sysctl_nr_open_max`: `INT_MAX` rounded down to `BITS_PER_LONG`.
pub const NR_OPEN_MAX: i64 = INT_MAX & !63;

static NR_OPEN: AtomicU64 = AtomicU64::new(NR_OPEN_DEFAULT);

/// `fs.nr_open`: the most descriptors a table may have, and so the ceiling
/// of `RLIMIT_NOFILE`.
pub fn nr_open() -> u64 {
    NR_OPEN.load(Ordering::Relaxed)
}

/// Write `fs.nr_open`.
pub fn set_nr_open(text: &str) -> LxResult<()> {
    let v = parse_int_in(text, NR_OPEN_MIN, NR_OPEN_MAX)?;
    NR_OPEN.store(v as u64, Ordering::Relaxed);
    Ok(())
}

/// `alloc_fdtable`'s refusal: a copy of a table whose highest open
/// descriptor is `max_fd` needs `ALIGN(max_fd + 1, BITS_PER_LONG)` slots,
/// and more than `fs.nr_open` of them is `EMFILE`. What `fork` and
/// `unshare(CLONE_FILES)` answer once `nr_open` was lowered under a
/// descriptor already open.
pub fn fd_table_fits(max_fd: Option<usize>, nr_open: u64) -> bool {
    match max_fd {
        None => true,
        Some(fd) => ((fd as u64 + 1 + 63) & !63) <= nr_open,
    }
}

// ---------------------------------------------------------------------------
// fs.inotify

static INOTIFY_MAX_USER_INSTANCES: AtomicUsize = AtomicUsize::new(128);
static INOTIFY_MAX_USER_WATCHES: AtomicUsize = AtomicUsize::new(65536);
static INOTIFY_MAX_QUEUED_EVENTS: AtomicUsize = AtomicUsize::new(16384);

/// `fs.inotify.max_user_instances` (`EMFILE` past it).
pub fn inotify_max_user_instances() -> usize {
    INOTIFY_MAX_USER_INSTANCES.load(Ordering::Relaxed)
}

/// `fs.inotify.max_user_watches` (`ENOSPC` past it).
pub fn inotify_max_user_watches() -> usize {
    INOTIFY_MAX_USER_WATCHES.load(Ordering::Relaxed)
}

/// `fs.inotify.max_queued_events`.
pub fn inotify_max_queued_events() -> usize {
    INOTIFY_MAX_QUEUED_EVENTS.load(Ordering::Relaxed)
}

fn set_nonneg(knob: &AtomicUsize, text: &str) -> LxResult<()> {
    let v = parse_int_in(text, 0, INT_MAX)?;
    knob.store(v as usize, Ordering::Relaxed);
    Ok(())
}

/// Write `fs.inotify.max_user_instances`.
pub fn set_inotify_max_user_instances(text: &str) -> LxResult<()> {
    set_nonneg(&INOTIFY_MAX_USER_INSTANCES, text)
}

/// Write `fs.inotify.max_user_watches`.
pub fn set_inotify_max_user_watches(text: &str) -> LxResult<()> {
    set_nonneg(&INOTIFY_MAX_USER_WATCHES, text)
}

/// Write `fs.inotify.max_queued_events`.
pub fn set_inotify_max_queued_events(text: &str) -> LxResult<()> {
    set_nonneg(&INOTIFY_MAX_QUEUED_EVENTS, text)
}

// ---------------------------------------------------------------------------
// kernel.printk

/// `console_printk[]`: `console_loglevel`, `default_message_loglevel`,
/// `minimum_console_loglevel`, `default_console_loglevel`, Linux's
/// `CONSOLE_LOGLEVEL_DEFAULT` 7, `MESSAGE_LOGLEVEL_DEFAULT` 4, 1 and 7.
static PRINTK: [AtomicI32; 4] = [
    AtomicI32::new(7),
    AtomicI32::new(4),
    AtomicI32::new(1),
    AtomicI32::new(7),
];

/// The four numbers of `kernel.printk`.
pub fn printk() -> [i32; 4] {
    [0, 1, 2, 3].map(|i| PRINTK[i].load(Ordering::Relaxed))
}

/// `kernel.printk` as `/proc/sys/kernel/printk` prints it: tab-separated.
pub fn printk_text() -> alloc::string::String {
    let [a, b, c, d] = printk();
    alloc::format!("{}\t{}\t{}\t{}\n", a, b, c, d)
}

/// `proc_dointvec` on the four: as many as the write gives, from the first.
pub fn set_printk(text: &str) -> LxResult<()> {
    let values = parse_ints(text, 4)?;
    for (i, v) in values.iter().enumerate() {
        if *v < i32::MIN as i64 || *v > INT_MAX {
            return Err(LxError::EINVAL);
        }
        PRINTK[i].store(*v as i32, Ordering::Relaxed);
    }
    Ok(())
}

/// The level a `/dev/kmsg` line without `<N>` is logged at.
pub fn default_message_loglevel() -> i32 {
    PRINTK[1].load(Ordering::Relaxed)
}

/// `SYSLOG_ACTION_CONSOLE_LEVEL`: `console_loglevel = max(level,
/// minimum_console_loglevel)`. The caller has checked `1..=8`.
pub fn set_console_loglevel(level: i32) {
    let min = PRINTK[2].load(Ordering::Relaxed);
    PRINTK[0].store(level.max(min), Ordering::Relaxed);
}

/// The level `SYSLOG_ACTION_CONSOLE_OFF` saved, to put back on `ON`
/// (`saved_console_loglevel`, `LOGLEVEL_DEFAULT` = -1 for none).
static SAVED_CONSOLE_LOGLEVEL: AtomicI32 = AtomicI32::new(-1);

/// `SYSLOG_ACTION_CONSOLE_OFF`: remember the level, then
/// `minimum_console_loglevel`.
pub fn console_off() {
    if SAVED_CONSOLE_LOGLEVEL.load(Ordering::Relaxed) == -1 {
        SAVED_CONSOLE_LOGLEVEL.store(PRINTK[0].load(Ordering::Relaxed), Ordering::Relaxed);
    }
    PRINTK[0].store(PRINTK[2].load(Ordering::Relaxed), Ordering::Relaxed);
}

/// `SYSLOG_ACTION_CONSOLE_ON`: the level saved by `OFF`, if one was.
pub fn console_on() {
    let saved = SAVED_CONSOLE_LOGLEVEL.swap(-1, Ordering::Relaxed);
    if saved != -1 {
        PRINTK[0].store(saved, Ordering::Relaxed);
    }
}

// ---------------------------------------------------------------------------
// kernel.keys

/// `key_quota_maxkeys`, `key_quota_maxbytes`, `key_quota_root_maxkeys`,
/// `key_quota_root_maxbytes`, `key_gc_delay`, `persistent_keyring_expiry`.
static KEYS: [AtomicUsize; 6] = [
    AtomicUsize::new(200),
    AtomicUsize::new(20000),
    AtomicUsize::new(1_000_000),
    AtomicUsize::new(25_000_000),
    AtomicUsize::new(300),
    AtomicUsize::new(3 * 24 * 3600),
];

/// The files of `/proc/sys/kernel/keys`, in [`KEYS`]'s order.
pub const KEYS_FILES: [&str; 6] = [
    "maxkeys",
    "maxbytes",
    "root_maxkeys",
    "root_maxbytes",
    "gc_delay",
    "persistent_keyring_expiry",
];

/// The value of `/proc/sys/kernel/keys/<KEYS_FILES[i]>`.
pub fn keys_value(i: usize) -> usize {
    KEYS[i].load(Ordering::Relaxed)
}

/// Write `/proc/sys/kernel/keys/<KEYS_FILES[i]>` (`proc_dointvec_minmax`,
/// 0 to `INT_MAX`).
pub fn set_keys_value(i: usize, text: &str) -> LxResult<()> {
    set_nonneg(&KEYS[i], text)
}

/// The key quota of `uid`, `(keys, bytes)`: root's own, or every other
/// user's.
pub fn keys_quota(uid: u32) -> (usize, usize) {
    if uid == 0 {
        (keys_value(2), keys_value(3))
    } else {
        (keys_value(0), keys_value(1))
    }
}

/// `kernel.keys.gc_delay`, seconds.
pub fn keys_gc_delay_secs() -> u64 {
    keys_value(4) as u64
}

/// `kernel.keys.persistent_keyring_expiry`, seconds.
pub fn keys_persistent_keyring_expiry_secs() -> u64 {
    keys_value(5) as u64
}

// ---------------------------------------------------------------------------
// vm.overcommit_*

/// `OVERCOMMIT_GUESS`, `OVERCOMMIT_ALWAYS`, `OVERCOMMIT_NEVER`.
pub const OVERCOMMIT_GUESS: usize = 0;
pub const OVERCOMMIT_ALWAYS: usize = 1;
pub const OVERCOMMIT_NEVER: usize = 2;

static OVERCOMMIT_MEMORY: AtomicUsize = AtomicUsize::new(OVERCOMMIT_GUESS);
static OVERCOMMIT_RATIO: AtomicUsize = AtomicUsize::new(50);
static OVERCOMMIT_KBYTES: AtomicUsize = AtomicUsize::new(0);

/// `vm.overcommit_memory`.
pub fn overcommit_memory() -> usize {
    OVERCOMMIT_MEMORY.load(Ordering::Relaxed)
}

/// Write `vm.overcommit_memory` (0 to 2).
pub fn set_overcommit_memory(text: &str) -> LxResult<()> {
    let v = parse_int_in(text, 0, 2)?;
    OVERCOMMIT_MEMORY.store(v as usize, Ordering::Relaxed);
    Ok(())
}

/// `vm.overcommit_ratio`.
pub fn overcommit_ratio() -> usize {
    OVERCOMMIT_RATIO.load(Ordering::Relaxed)
}

/// Write `vm.overcommit_ratio`. Writing it clears `overcommit_kbytes`, as
/// `overcommit_ratio_handler` does.
pub fn set_overcommit_ratio(text: &str) -> LxResult<()> {
    let v = parse_int_in(text, 0, INT_MAX)?;
    OVERCOMMIT_RATIO.store(v as usize, Ordering::Relaxed);
    OVERCOMMIT_KBYTES.store(0, Ordering::Relaxed);
    Ok(())
}

/// `vm.overcommit_kbytes`.
pub fn overcommit_kbytes() -> usize {
    OVERCOMMIT_KBYTES.load(Ordering::Relaxed)
}

/// Write `vm.overcommit_kbytes`. A non-zero one clears the ratio, as
/// `overcommit_kbytes_handler` does.
pub fn set_overcommit_kbytes(text: &str) -> LxResult<()> {
    let v = parse_int_in(text, 0, i64::MAX)?;
    OVERCOMMIT_KBYTES.store(v as usize, Ordering::Relaxed);
    if v != 0 {
        OVERCOMMIT_RATIO.store(0, Ordering::Relaxed);
    }
    Ok(())
}

/// `vm_commit_limit`: what `OVERCOMMIT_NEVER` lets be promised, in bytes,
/// for `total` bytes of RAM and no swap.
pub fn commit_limit(total: usize) -> usize {
    match overcommit_kbytes() {
        0 => (total as u128 * overcommit_ratio() as u128 / 100) as usize,
        kb => kb.saturating_mul(1024),
    }
}

/// `__vm_enough_memory` for a private writable mapping of `len` bytes, with
/// `used` of `total` bytes of RAM in use, and the swap areas that are on
/// (`swapon`) counted with the RAM, as Linux counts `total_swap_pages` in
/// both the heuristic and the commit limit. Without that a `fork` of a
/// process bigger than RAM was `ENOMEM` with swap on: the child's copy
/// would have gone to swap.
///
/// * `OVERCOMMIT_ALWAYS`: yes.
/// * `OVERCOMMIT_GUESS`: no only for a single request larger than all of RAM
///   (`pages > totalram_pages() + total_swap_pages`).
/// * `OVERCOMMIT_NEVER`: no once what is promised would pass
///   [`commit_limit`]. Linux counts every private writable page promised
///   (`Committed_AS`); here the pages promised and already touched are what
///   is counted, the memory in use, so a mapping is refused when the RAM in
///   use and the mapping would together pass the limit.
///
/// `ENOMEM` for a no, as `mmap` answers.
pub fn enough_memory(len: usize, used: usize, total: usize) -> LxResult<()> {
    let swap = crate::fs::swap::counted_kb().0.saturating_mul(1024);
    enough_memory_with(len, used, total, swap)
}

/// [`enough_memory`] with `swap` bytes of swap areas on. Pure.
pub fn enough_memory_with(len: usize, used: usize, total: usize, swap: usize) -> LxResult<()> {
    if total == 0 {
        return Ok(());
    }
    let ok = match overcommit_memory() {
        OVERCOMMIT_ALWAYS => true,
        OVERCOMMIT_NEVER => used.saturating_add(len) <= commit_limit(total).saturating_add(swap),
        _ => len <= total.saturating_add(swap),
    };
    if ok {
        Ok(())
    } else {
        Err(LxError::ENOMEM)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ints_are_read_as_proc_dointvec_reads_them() {
        assert_eq!(parse_ints("4\n", 4), Ok(alloc::vec![4]));
        assert_eq!(parse_ints(" 4\t4 1 7", 4), Ok(alloc::vec![4, 4, 1, 7]));
        assert_eq!(parse_ints("1 2 3 4 5", 4), Err(LxError::EINVAL));
        assert_eq!(parse_ints("x", 1), Err(LxError::EINVAL));
        assert_eq!(parse_ints("", 1), Err(LxError::EINVAL));
        assert_eq!(
            parse_int_in("63", NR_OPEN_MIN, NR_OPEN_MAX),
            Err(LxError::EINVAL)
        );
        assert_eq!(parse_int_in("64", NR_OPEN_MIN, NR_OPEN_MAX), Ok(64));
    }

    #[test]
    fn a_pipe_size_rounds_to_a_page_and_a_power_of_two() {
        assert_eq!(round_pipe_size(0), Some(4096));
        assert_eq!(round_pipe_size(4097), Some(8192));
        assert_eq!(round_pipe_size(1 << 31), Some(1 << 31));
        assert_eq!(round_pipe_size((1 << 31) + 1), None);
    }

    #[test]
    fn a_table_fits_nr_open_by_whole_longs() {
        // LTP unshare03: descriptor 65 open, nr_open 64.
        assert!(!fd_table_fits(Some(65), 64));
        assert!(fd_table_fits(Some(63), 64));
        assert!(!fd_table_fits(Some(64), 64));
        assert!(fd_table_fits(None, 64));
        assert!(fd_table_fits(Some(100), 128));
    }

    #[test]
    fn root_and_users_have_their_own_key_quota() {
        assert_eq!(keys_quota(0), (1_000_000, 25_000_000));
        assert_eq!(keys_quota(1000), (200, 20000));
    }

    #[test]
    fn overcommit_policies_answer_as_linux() {
        const G: usize = 1 << 30;
        // The default, heuristic: only a request bigger than RAM is no.
        assert_eq!(enough_memory(G, 3 * G, 4 * G), Ok(()));
        assert_eq!(enough_memory(5 * G, 0, 4 * G), Err(LxError::ENOMEM));
        // A commit limit of half of RAM, as `overcommit_ratio` 50 sets.
        assert_eq!(commit_limit(4 * G), 2 * G);
        // Swap that is on counts with the RAM: a fork of 5 GiB on 4 GiB
        // of RAM and 2 GiB of zram goes, as on Linux.
        assert_eq!(enough_memory_with(5 * G, 0, 4 * G, 2 * G), Ok(()));
        assert_eq!(
            enough_memory_with(7 * G, 0, 4 * G, 2 * G),
            Err(LxError::ENOMEM)
        );
    }
}

/// `kernel.perf_event_paranoid`, Linux's default 2: without `CAP_PERFMON`
/// no event counts the kernel (2) or the whole machine (1); -1 lets anyone.
static PERF_EVENT_PARANOID: AtomicI32 = AtomicI32::new(2);

/// `kernel.perf_event_paranoid`.
pub fn perf_event_paranoid() -> i32 {
    PERF_EVENT_PARANOID.load(Ordering::Relaxed)
}

/// Write `kernel.perf_event_paranoid` (`proc_dointvec`: any `int`).
pub fn set_perf_event_paranoid(text: &str) -> LxResult<()> {
    let v = parse_int_in(text, i32::MIN as i64, INT_MAX)?;
    PERF_EVENT_PARANOID.store(v as i32, Ordering::Relaxed);
    Ok(())
}
