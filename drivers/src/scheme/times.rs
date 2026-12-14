//! Where a driver's time goes inside one request, by phase: what
//! `/proc/gpulink` shows as its `drv <phase>` rows.
//!
//! A driver in a process sums each phase here and hands the sums to the
//! kernel about once a second, in one call of the syncobj gateway
//! ([`super::syncobj::wire::TIMES`]): no call of its own per request. In
//! the kernel the sums are kept and never read.

use core::sync::atomic::{AtomicU64, Ordering};

/// The phases, by number: what the kernel names them by.
pub const PHASES: [&str; 15] = [
    "exec answer",
    "exec flags",
    "exec checks",
    "exec waits",
    "exec implicit",
    "exec reap",
    "exec submit",
    "exec legacy",
    "exec partition",
    "exec peer map",
    "exec cpu wait",
    "gem new",
    "vm bind",
    "gem close",
    "deferred free",
];
/// A card's whole answer to an EXEC, from its request to its reply.
pub const EXEC_ANSWER: usize = 0;
/// The card's flags, sent with every reply.
pub const EXEC_FLAGS: usize = 1;
/// From the EXEC's start to its arrays and syncs checked.
pub const EXEC_CHECKS: usize = 2;
/// Its waits: what goes to the GPU and what the CPU waits for.
pub const EXEC_WAITS: usize = 3;
/// The wait for the other programs whose buffers it uses (implicit sync).
pub const EXEC_IMPLICIT: usize = 4;
/// Freeing the contexts nothing waits on any more.
pub const EXEC_REAP: usize = 5;
/// The direct submit and its fences attached.
pub const EXEC_SUBMIT: usize = 6;
/// The RM's submit, when the direct one is not there.
pub const EXEC_LEGACY: usize = 7;
/// Inside [`EXEC_WAITS`]: sorting the waits into GPU ACQUIREs and CPU waits.
pub const EXEC_PARTITION: usize = 8;
/// Inside [`EXEC_PARTITION`]: each ask of the RM for another context's
/// fence semaphore, which a mapping it gave is not asked again for.
pub const EXEC_PEER_MAP: usize = 9;
/// Inside [`EXEC_WAITS`]: the CPU wait for the waits left to it.
pub const EXEC_CPU_WAIT: usize = 10;
/// A whole `GEM_NEW`: the quota, the RM's allocation and its mapping.
pub const GEM_NEW: usize = 11;
/// A whole `VM_BIND`, every op of it in the RM.
pub const VM_BIND: usize = 12;
/// A nouveau object's close: its probes appended, or its mappings and
/// memory handed back to the RM at once.
pub const GEM_CLOSE: usize = 13;
/// One closed object freed once its rings passed it (`reap_deferred_frees`),
/// which runs inside whichever request reaps: an EXEC of any process, a
/// close, a context allocation.
pub const DEFERRED_FREE: usize = 14;

static COUNT: [AtomicU64; PHASES.len()] = [const { AtomicU64::new(0) }; PHASES.len()];
static US: [AtomicU64; PHASES.len()] = [const { AtomicU64::new(0) }; PHASES.len()];

/// Now, in µs of the driver's clock.
pub fn now() -> u64 {
    // SAFETY: the clock its host provides.
    unsafe { crate::bus::drivers_timer_now_as_micros() }
}

/// Phase `phase` took from `since` to now.
pub fn note(phase: usize, since: u64) {
    if phase < PHASES.len() {
        let took = now().saturating_sub(since);
        COUNT[phase].fetch_add(1, Ordering::Relaxed);
        US[phase].fetch_add(took, Ordering::Relaxed);
        if took >= SLOW_US {
            report_slow(phase, took);
        }
    }
}

/// A phase of one request this long is a frame lost on its own (two at
/// 60 Hz): worth a line in `dmesg` without anyone asking `/proc/gpulink`.
pub const SLOW_US: u64 = 20_000;

/// Between two such lines for the same phase, at least this long: a phase
/// that is slow on every frame gives one line a second, with how many it
/// stood for, not one per frame.
const SLOW_REPORT_GAP_US: u64 = 1_000_000;

static SLOW_LAST: [AtomicU64; PHASES.len()] = [const { AtomicU64::new(0) }; PHASES.len()];
static SLOW_SINCE: [AtomicU64; PHASES.len()] = [const { AtomicU64::new(0) }; PHASES.len()];

/// Whether a slow phase seen at `now` gets its line, given when the last one
/// went (`last`, 0 for never).
fn slow_line_due(last: u64, now: u64) -> bool {
    last == 0 || now.saturating_sub(last) >= SLOW_REPORT_GAP_US
}

fn report_slow(phase: usize, took: u64) {
    let unreported = SLOW_SINCE[phase].fetch_add(1, Ordering::Relaxed) + 1;
    let at = now().max(1);
    let last = SLOW_LAST[phase].load(Ordering::Relaxed);
    if !slow_line_due(last, at)
        || SLOW_LAST[phase]
            .compare_exchange(last, at, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
    {
        return;
    }
    SLOW_SINCE[phase].store(0, Ordering::Relaxed);
    crate::klog_warn!(
        "[gpulink] slow {}: {} us in one request ({} such since the last line)",
        PHASES[phase],
        took,
        unreported
    );
}

/// A phase that ends where this goes, by whichever way its code is left.
pub struct Span(usize, u64);

/// Phase `phase`, from now to the end of the scope that keeps what this
/// gives.
pub fn span(phase: usize) -> Span {
    Span(phase, now())
}

impl Drop for Span {
    fn drop(&mut self) {
        note(self.0, self.1);
    }
}

/// What every phase summed since the last take, emptied: three words a
/// phase that ran, `[phase, count, us]`.
pub fn take() -> alloc::vec::Vec<u64> {
    let mut words = alloc::vec::Vec::new();
    for p in 0..PHASES.len() {
        let count = COUNT[p].swap(0, Ordering::Relaxed);
        let us = US[p].swap(0, Ordering::Relaxed);
        if count > 0 {
            words.extend([p as u64, count, us]);
        }
    }
    words
}

#[cfg(feature = "process")]
static SENT_AT: AtomicU64 = AtomicU64::new(0);

/// Hand the sums to the kernel when a second went since the last time.
#[cfg(feature = "process")]
pub fn send_due() {
    let now = now();
    let last = SENT_AT.load(Ordering::Relaxed);
    if now.saturating_sub(last) < 1_000_000
        || SENT_AT
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
    {
        return;
    }
    let words = take();
    if !words.is_empty() {
        let _ = super::syncobj::remote::call(super::syncobj::wire::TIMES, &words, &mut []);
    }
}

/// In the kernel nothing is handed on.
#[cfg(not(feature = "process"))]
pub fn send_due() {}

#[cfg(test)]
mod tests {
    use super::*;

    /// One at a time: a take empties what the other counts.
    static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn a_span_notes_its_phase_where_its_scope_ends() {
        let _one = ONE.lock().unwrap_or_else(|p| p.into_inner());
        let before = COUNT[EXEC_LEGACY].load(Ordering::Relaxed);
        let left_early = |early: bool| -> Result<(), ()> {
            let _span = span(EXEC_LEGACY);
            if early {
                return Err(());
            }
            Ok(())
        };
        assert!(left_early(true).is_err());
        assert!(COUNT[EXEC_LEGACY].load(Ordering::Relaxed) > before);
        assert!(left_early(false).is_ok());
        assert!(COUNT[EXEC_LEGACY].load(Ordering::Relaxed) > before + 1);
    }

    #[test]
    fn a_take_says_each_phase_that_ran_once_and_empties_them() {
        let _one = ONE.lock().unwrap_or_else(|p| p.into_inner());
        take();
        COUNT[EXEC_WAITS].fetch_add(2, Ordering::Relaxed);
        US[EXEC_WAITS].fetch_add(70, Ordering::Relaxed);
        assert_eq!(take(), alloc::vec![EXEC_WAITS as u64, 2, 70]);
        assert!(take().is_empty());
    }
}

#[cfg(test)]
mod slow_tests {
    use super::*;

    #[test]
    fn the_first_slow_phase_is_reported_and_then_one_a_second() {
        assert!(slow_line_due(0, 5));
        assert!(!slow_line_due(1_000_000, 1_500_000));
        assert!(slow_line_due(1_000_000, 2_000_000));
    }

    #[test]
    fn slow_means_more_than_a_frame_at_60_hz() {
        assert!(SLOW_US > 1_000_000 / 60);
    }
}
