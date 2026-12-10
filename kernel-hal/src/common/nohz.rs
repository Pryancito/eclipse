//! `NOHZ=1`: fewer timer interrupts on a machine that has nothing to do.
//!
//! Off by default, like every scheduler and timer experiment in this kernel,
//! until it wins in simulation. What the switch turns on is spread over the
//! places that arm the timers it removes; this module holds the switch and
//! the arithmetic they share.
//!
//! The measurement that chose them (`/proc/perf/kernel` "timer why", QEMU,
//! 4 CPUs, an idle shell): 562 timer interrupts a second, of which 205 were
//! the boot CPU's full-rate tick, 181 a `NETLINK_KOBJECT_UEVENT` reader
//! polling its queue every 5 ms, and ~125 the 100 ms "insurance" ticks of
//! waits that have a real wake-up (poll, epoll, the event bus), each on its
//! own instant. With the switch:
//!
//! 1. a uevent reader waits on its socket's event bus (`net/uevent.rs`);
//! 2. insurance ticks land on a shared [`BACKSTOP_GRID_NS`] grid, so the
//!    insurance of every wait parked on a CPU costs that CPU one interrupt
//!    per grid step instead of one per wait (Linux rounds such timeouts with
//!    `round_jiffies` for the same reason). Their period is NOT stretched:
//!    at a second, a wake lost in the readiness wiring froze the GPU desktop
//!    (see `sync::LOST_WAKE_TICK_MS`);
//! 3. an idle CPU stretches its tick to [`IDLE_CAP_NS`] instead of 50 ms, and
//!    is a quiescent state for the stack grace period while it halts, so a
//!    long sleep does not hold every freed stack;
//! 4. the timekeeper CPU stretches too when the machine work it ticks for is
//!    not there: no kernel-driven xHCI to poll, no text console blinking.

use core::sync::atomic::{AtomicU32, Ordering};
use core::time::Duration;

/// The parts of the set that are on, one bit each. 0 = `NOHZ` off.
static NOHZ: AtomicU32 = AtomicU32::new(0);

/// Part 1: uevent readers wait on their bus.
pub const UEVENT: u32 = 1 << 0;
/// Part 2: insurance ticks on the shared grid.
pub const GRID: u32 = 1 << 1;
/// Part 3: 1 s idle stretch, idle halt quiescent for the stack grace period.
pub const IDLE_CAP: u32 = 1 << 2;
/// Part 4: the timekeeper stretches when it has no machine work.
pub const TIMEKEEPER: u32 = 1 << 3;
/// Every part: what `NOHZ=1` turns on.
pub const ALL: u32 = UEVENT | GRID | IDLE_CAP | TIMEKEEPER;

/// The parts of the set on for this boot: [`ALL`] for `NOHZ=1`, less any
/// turned off one by one (`NOHZ.uevent=0`, `NOHZ.grid=0`, `NOHZ.cap=0`,
/// `NOHZ.tk=0`) to tell which part a measurement owes to which.
pub fn set_parts(parts: u32) {
    NOHZ.store(parts & ALL, Ordering::Relaxed);
}

/// Turn the whole `NOHZ=1` set on or off for this boot.
pub fn set(on: bool) {
    set_parts(if on { ALL } else { 0 });
}

/// Whether any of `NOHZ=1` is on.
#[inline]
pub fn on() -> bool {
    NOHZ.load(Ordering::Relaxed) != 0
}

/// Whether `part` of the set is on.
#[inline]
pub fn part(part: u32) -> bool {
    NOHZ.load(Ordering::Relaxed) & part != 0
}

/// The parts on, for `/proc/perf/kernel`.
pub fn parts() -> u32 {
    NOHZ.load(Ordering::Relaxed)
}

/// The grid insurance ticks are rounded up to.
pub const BACKSTOP_GRID_NS: u64 = 50_000_000;

/// [`BACKSTOP_GRID_NS`] as a `Duration`, for callers that must not let the
/// rounding carry a tick past a deadline of their own.
pub const BACKSTOP_GRID: Duration = Duration::from_nanos(BACKSTOP_GRID_NS);

/// How long an idle CPU may sleep with nothing pending, with the switch on.
pub const IDLE_CAP_NS: u64 = 1_000_000_000;

/// The first point of a `grid_ns` grid at or after `now_ns + after_ns`.
///
/// Never earlier than asked, at most one grid step later, and the same answer
/// for every caller whose `now + after` falls in the same step: that is what
/// puts their timers on one interrupt and lets a re-poll keep the deadline it
/// armed (`ensure_timer_waker` refreshes in place when the deadline matches).
pub fn grid_deadline_ns(now_ns: u64, after_ns: u64, grid_ns: u64) -> u64 {
    let at = now_ns.saturating_add(after_ns);
    if grid_ns == 0 {
        return at;
    }
    match at % grid_ns {
        0 => at,
        r => at.saturating_add(grid_ns - r),
    }
}

/// The deadline of an insurance tick `after` from now: on the grid with the
/// switch on, exactly `now + after` with it off.
pub fn backstop_after(after: Duration) -> Duration {
    let now = crate::timer::timer_now();
    if !part(GRID) {
        return now + after;
    }
    let now_ns = crate::deadline::duration_to_ns(now);
    let after_ns = crate::deadline::duration_to_ns(after);
    Duration::from_nanos(grid_deadline_ns(now_ns, after_ns, BACKSTOP_GRID_NS))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_rounds_up_never_down() {
        let g = BACKSTOP_GRID_NS;
        assert_eq!(grid_deadline_ns(0, 100_000_000, g), 100_000_000);
        assert_eq!(grid_deadline_ns(1, 100_000_000, g), 150_000_000);
        assert_eq!(grid_deadline_ns(49_999_999, 100_000_000, g), 150_000_000);
        assert_eq!(grid_deadline_ns(50_000_000, 100_000_000, g), 150_000_000);
        for now in [0u64, 7, 12_345_678, 999_999_999_999] {
            let d = grid_deadline_ns(now, 100_000_000, g);
            assert!(d >= now + 100_000_000);
            assert!(d < now + 100_000_000 + g);
            assert_eq!(d % g, 0);
        }
    }

    #[test]
    fn same_step_same_deadline() {
        let g = BACKSTOP_GRID_NS;
        let a = grid_deadline_ns(1_000_000_001, 100_000_000, g);
        let b = grid_deadline_ns(1_049_000_000, 100_000_000, g);
        assert_eq!(a, b);
    }

    #[test]
    fn no_grid_no_rounding() {
        assert_eq!(grid_deadline_ns(5, 7, 0), 12);
        assert_eq!(grid_deadline_ns(u64::MAX, 7, 0), u64::MAX);
    }
}
