//! Why each timer interrupt fired. Measurement only: nothing here changes when
//! or how a timer is armed.
//!
//! The real-hardware capture of 2026-12-10 (i9-10900X, 20 CPUs, 92 % idle) took
//! 6,053 timer interrupts a second, and the per-CPU tick counts said where:
//! the seven CPUs running the desktop took 350-1,300 each, the thirteen idle
//! ones about 50 (the 20 Hz stretch cap). Nothing said *why* a fire happened,
//! so there was nothing to decide a fix from. This answers that, per CPU:
//!
//! - **callbacks**: the fire ran at least one due timer callback;
//! - **tick**: nothing was due, the CPU's scheduler tick was;
//! - **cap**: nothing was due, an idle CPU's stretched tick ran out (the
//!   50 ms ceiling of tickless idle);
//! - **empty**: nothing was due and neither was the tick: the count was left
//!   programmed for a timer that was cancelled, or armed early by the
//!   `MIN_ARM_NS` floor.
//!
//! And, over the whole machine, which callbacks ran: by the function the
//! callback box calls (a closure symbolizes to the `timer_set` site that made
//! it) or, for the cancellable wake-ups every blocking wait uses, by the
//! source line that armed them (`ensure_timer_waker` is `#[track_caller]`).

use core::fmt::Write;
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

use crate::config::MAX_CORE_NUM;

/// What a timer interrupt turned out to be for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Fire {
    /// At least one due callback ran.
    Callbacks = 0,
    /// The scheduler tick was due and nothing else.
    Tick = 1,
    /// An idle CPU's stretched tick ran out and nothing else.
    Cap = 2,
    /// Nothing was due at all.
    Empty = 3,
}

/// Columns per CPU: the four [`Fire`] kinds, then fires that interrupted a
/// halt, then callbacks run.
const COLS: usize = 6;
const COL_IDLE: usize = 4;
const COL_CBS: usize = 5;

static PER_CPU: [[AtomicU64; COLS]; MAX_CORE_NUM] =
    [const { [const { AtomicU64::new(0) }; COLS] }; MAX_CORE_NUM];

/// Classify one fire. `tick_due` and `idle_armed` are what the CPU was
/// programmed for when it fired; `ran` is how many callbacks it ran.
pub fn classify(ran: usize, tick_due: bool, idle_armed: bool) -> Fire {
    if ran > 0 {
        Fire::Callbacks
    } else if tick_due && idle_armed {
        Fire::Cap
    } else if tick_due {
        Fire::Tick
    } else {
        Fire::Empty
    }
}

/// Account one timer interrupt on `cpu`.
pub fn note_fire(cpu: usize, kind: Fire, ran: usize, interrupted_halt: bool) {
    let Some(row) = PER_CPU.get(cpu) else {
        return;
    };
    row[kind as usize].fetch_add(1, Relaxed);
    if interrupted_halt {
        row[COL_IDLE].fetch_add(1, Relaxed);
    }
    if ran > 0 {
        row[COL_CBS].fetch_add(ran as u64, Relaxed);
    }
}

/// Distinct callback sites remembered. Past this, counts go to `other`.
const SITES: usize = 64;

/// Site keys: a kernel text address (a callback's `call_once`), or a
/// `&'static Location` with [`LOCATION_TAG`] set in bit 0 (`Location` is
/// pointer-aligned, so bit 0 is free).
static SITE_KEY: [AtomicU64; SITES] = [const { AtomicU64::new(0) }; SITES];
static SITE_COUNT: [AtomicU64; SITES] = [const { AtomicU64::new(0) }; SITES];
static SITE_OTHER: AtomicU64 = AtomicU64::new(0);

const LOCATION_TAG: u64 = 1;

/// Find or claim `key`'s slot. Open addressing, lock-free: a slot's key is
/// written once (0 -> key) and never changes.
fn site_slot(key: u64) -> Option<usize> {
    if key == 0 {
        return None;
    }
    let start = (key.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 58) as usize % SITES;
    for i in 0..SITES {
        let s = (start + i) % SITES;
        let k = SITE_KEY[s].load(Relaxed);
        if k == key {
            return Some(s);
        }
        if k == 0 {
            match SITE_KEY[s].compare_exchange(0, key, Relaxed, Relaxed) {
                Ok(_) => return Some(s),
                Err(now) if now == key => return Some(s),
                Err(_) => continue,
            }
        }
    }
    None
}

fn note_key(key: u64) {
    match site_slot(key) {
        Some(s) => {
            SITE_COUNT[s].fetch_add(1, Relaxed);
        }
        None => {
            SITE_OTHER.fetch_add(1, Relaxed);
        }
    }
}

/// A callback box about to run, by its vtable: the `call_once` entry (word 3
/// of a `dyn FnOnce` vtable: drop, size, align, then the method) names the
/// closure, which names its `timer_set` call site.
pub fn note_callback_vtable(vtable: u64) {
    if vtable == 0 {
        return;
    }
    // SAFETY: the caller passes the vtable word of a live `Box<dyn FnOnce>`,
    // already checked by `dyn_fat_ptr_live`; a vtable is at least 4 words.
    let call_once = unsafe { *((vtable as *const u64).add(3)) };
    note_key(call_once);
}

/// A cancellable wake-up fired: count it by the line that armed it.
pub fn note_location(loc: &'static core::panic::Location<'static>) {
    note_key(loc as *const _ as u64 | LOCATION_TAG);
}

/// The `timer why` block of `/proc/perf/kernel`.
pub fn render(out: &mut dyn Write, uptime_s: f64) {
    let rate = |n: u64| {
        if uptime_s > 0.0 {
            n as f64 / uptime_s
        } else {
            0.0
        }
    };
    let _ = writeln!(
        out,
        "timer why:    NOHZ parts {:#x}; per CPU, a second: fires = callbacks + tick + cap + empty (in halt); callbacks run",
        crate::nohz::parts()
    );
    let mut tot = [0u64; COLS];
    for (cpu, row) in PER_CPU.iter().enumerate() {
        let v: [u64; COLS] = core::array::from_fn(|i| row[i].load(Relaxed));
        let fires = v[0] + v[1] + v[2] + v[3];
        if fires == 0 {
            continue;
        }
        for i in 0..COLS {
            tot[i] += v[i];
        }
        let _ = writeln!(
            out,
            "  cpu{}: {:.0} = {:.0} + {:.0} + {:.0} + {:.0} ({:.0}); {:.0}",
            cpu,
            rate(fires),
            rate(v[0]),
            rate(v[1]),
            rate(v[2]),
            rate(v[3]),
            rate(v[COL_IDLE]),
            rate(v[COL_CBS]),
        );
    }
    let fires = tot[0] + tot[1] + tot[2] + tot[3];
    let _ = writeln!(
        out,
        "  all:  {:.0} = {:.0} + {:.0} + {:.0} + {:.0} ({:.0}); {:.0}",
        rate(fires),
        rate(tot[0]),
        rate(tot[1]),
        rate(tot[2]),
        rate(tot[3]),
        rate(tot[COL_IDLE]),
        rate(tot[COL_CBS]),
    );
    // Sites, busiest first. A copy, so the sort takes no lock.
    let mut sites: [(u64, u64); SITES] = [(0, 0); SITES];
    for (s, slot) in sites.iter_mut().enumerate() {
        *slot = (SITE_KEY[s].load(Relaxed), SITE_COUNT[s].load(Relaxed));
    }
    sites.sort_unstable_by_key(|a| core::cmp::Reverse(a.1));
    let _ = writeln!(out, "timer callbacks by site (a second):");
    for &(key, count) in sites.iter().take(16) {
        if key == 0 || count == 0 {
            continue;
        }
        let _ = write!(out, "  {:>8.1}  ", rate(count));
        if key & LOCATION_TAG != 0 {
            // SAFETY: only `note_location` sets the tag, from a
            // `&'static Location`.
            let loc = unsafe { &*((key & !LOCATION_TAG) as *const core::panic::Location<'static>) };
            let _ = writeln!(out, "{}:{} (wake-up)", loc.file(), loc.line());
        } else {
            let _ = writeln!(out, "{}", crate::ksyms::Addr(key));
        }
    }
    let other = SITE_OTHER.load(Relaxed);
    if other > 0 {
        let _ = writeln!(out, "  {:>8.1}  (other sites)", rate(other));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_order() {
        assert_eq!(classify(1, true, true), Fire::Callbacks);
        assert_eq!(classify(0, true, true), Fire::Cap);
        assert_eq!(classify(0, true, false), Fire::Tick);
        assert_eq!(classify(0, false, true), Fire::Empty);
        assert_eq!(classify(0, false, false), Fire::Empty);
    }

    #[test]
    fn sites_dedupe() {
        let a = 0xffff_ff00_0010_0000u64;
        let s1 = site_slot(a).unwrap();
        let s2 = site_slot(a).unwrap();
        assert_eq!(s1, s2);
        assert_ne!(site_slot(a + 0x40), Some(s1));
        assert_eq!(site_slot(0), None);
    }
}
