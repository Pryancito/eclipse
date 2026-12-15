//! Where the time of an X11 frame goes, told from the DRM ioctls.
//!
//! Under Xwayland an X11 GL client (glmark2 through zink -> Vulkan WSI x11)
//! flips (see [`super::x11_present`]) and still runs at ~19 ms a frame,
//! while the same client on Wayland runs at 0.17 ms. Every party in the
//! pipeline -- the client, Xwayland and the compositor -- blocks in DRM
//! ioctls when it waits for another: the client waits for a free image
//! (`TIMELINE_WAIT` with `WAIT_AVAILABLE` on the release points), its own
//! GPU work (`SYNCOBJ_WAIT`/`TIMELINE_WAIT`, `GEM_CPU_PREP`) or an `EXEC`
//! whose waits go to the CPU; the compositor waits for the client's acquire
//! point through `SYNCOBJ_EVENTFD`.
//!
//! While an X11 client is flipping (an Xwayland import of a client buffer in
//! the last [`ACTIVE_US`]), this adds up, per process, the wall time spent
//! inside DRM ioctls by kind, and the delay of every `SYNCOBJ_EVENTFD` from
//! registration to delivery. Every [`WINDOW_US`] it prints one
//! `[x11-pace]` line per process that spent noticeable time blocked, plus
//! one line for the eventfds. Out of a 5 s window, the kind that holds the
//! ~19 ms names the stage that paces the frames. Nothing here changes what
//! any ioctl does.

use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};
use kernel_hal::sync::Mutex;

/// How long after the last Xwayland import of an X11 client's buffer the
/// accounting stays on.
const ACTIVE_US: u64 = 60_000_000;

/// The length of one accounting window.
const WINDOW_US: u64 = 5_000_000;

/// Processes remembered per window at most.
const MAX_PROCS: usize = 32;

/// Processes printed per window at most (the ones blocked longest).
const MAX_LINES: usize = 4;

/// A process is printed only past this much blocked time in the window.
const MIN_PRINT_US: u64 = 50_000;

/// Until when (µs of `timer_now`) the accounting is on; 0: off.
static ACTIVE_UNTIL_US: AtomicU64 = AtomicU64::new(0);

/// What a DRM ioctl was, for the accounting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// `SYNCOBJ_WAIT` / `SYNCOBJ_TIMELINE_WAIT` (whole ioctl).
    SyncobjWait,
    /// nouveau `EXEC` (whole ioctl, its CPU waits included).
    Exec,
    /// nouveau `GEM_CPU_PREP`.
    CpuPrep,
    /// Any other DRM ioctl.
    Other,
}

#[derive(Default, Clone)]
struct Totals {
    calls: u64,
    us: u64,
    max_us: u64,
}

impl Totals {
    fn add(&mut self, us: u64) {
        self.calls += 1;
        self.us += us;
        self.max_us = self.max_us.max(us);
    }
}

#[derive(Default, Clone)]
struct Proc {
    pid: u64,
    comm: String,
    wait: Totals,
    /// The part of `wait` that was a `WAIT_AVAILABLE` wait: a Vulkan WSI
    /// waiting for a free image (a release point to be submitted).
    wait_available: Totals,
    exec: Totals,
    cpu_prep: Totals,
    other: Totals,
}

impl Proc {
    fn blocked_us(&self) -> u64 {
        self.wait.us + self.exec.us + self.cpu_prep.us + self.other.us
    }
}

#[derive(Default)]
struct Pace {
    window_start_us: u64,
    procs: Vec<Proc>,
    eventfd: Totals,
}

impl Pace {
    fn proc(&mut self, pid: u64, comm: impl FnOnce() -> String) -> Option<&mut Proc> {
        if let Some(i) = self.procs.iter().position(|p| p.pid == pid) {
            return self.procs.get_mut(i);
        }
        if self.procs.len() >= MAX_PROCS {
            return None;
        }
        self.procs.push(Proc {
            pid,
            comm: comm(),
            ..Proc::default()
        });
        self.procs.last_mut()
    }

    /// The lines of a window that ended at `now_us`, and a fresh window.
    fn roll(&mut self, now_us: u64) -> Vec<String> {
        if self.window_start_us == 0 {
            self.window_start_us = now_us;
            return Vec::new();
        }
        let len = now_us.saturating_sub(self.window_start_us);
        if len < WINDOW_US {
            return Vec::new();
        }
        let mut procs = core::mem::take(&mut self.procs);
        let eventfd = core::mem::take(&mut self.eventfd);
        self.window_start_us = now_us;
        procs.retain(|p| p.blocked_us() >= MIN_PRINT_US);
        procs.sort_by(|a, b| b.blocked_us().cmp(&a.blocked_us()));
        procs.truncate(MAX_LINES);
        let mut lines: Vec<String> = procs.iter().map(|p| proc_line(p, len)).collect();
        if eventfd.calls > 0 {
            lines.push(alloc::format!(
                "[x11-pace] {} ms window: SYNCOBJ_EVENTFD (compositor waiting for a client's \
                 frame) {} delivered, {} after registration on average, longest {}",
                len / 1000,
                eventfd.calls,
                ms(eventfd.us / eventfd.calls),
                ms(eventfd.max_us),
            ));
        }
        lines
    }
}

fn ms(us: u64) -> String {
    alloc::format!("{}.{:02} ms", us / 1000, (us % 1000) / 10)
}

fn totals(t: &Totals) -> String {
    if t.calls == 0 {
        return String::from("0");
    }
    alloc::format!(
        "{} in {} calls (avg {}, max {})",
        ms(t.us),
        t.calls,
        ms(t.us / t.calls),
        ms(t.max_us)
    )
}

fn proc_line(p: &Proc, len_us: u64) -> String {
    alloc::format!(
        "[x11-pace] {} ms window: pid {} ({}) blocked {} in DRM ioctls -- syncobj waits {} \
         [of which waiting for a free image (WAIT_AVAILABLE) {}], EXEC {}, CPU_PREP {}, other {}",
        len_us / 1000,
        p.pid,
        p.comm,
        ms(p.blocked_us()),
        totals(&p.wait),
        totals(&p.wait_available),
        totals(&p.exec),
        totals(&p.cpu_prep),
        totals(&p.other),
    )
}

static PACE: Mutex<Option<Pace>> = Mutex::new(None);

fn now_us() -> u64 {
    kernel_hal::timer::timer_now().as_micros() as u64
}

fn emit(lines: Vec<String>) {
    for line in lines {
        kernel_hal::klog_warn!("{}", line);
    }
}

/// Whether the accounting is on now. One relaxed load: the gate on every
/// DRM ioctl.
pub fn active() -> bool {
    let until = ACTIVE_UNTIL_US.load(Ordering::Relaxed);
    until != 0 && now_us() < until
}

/// Xwayland imported an X11 client's buffer: keep the accounting on for
/// [`ACTIVE_US`] more.
pub fn activate() {
    ACTIVE_UNTIL_US.store(now_us().saturating_add(ACTIVE_US), Ordering::Relaxed);
}

/// The time of one DRM ioctl, recorded when dropped. Made only while
/// [`active`], by `sys_ioctl`, around the whole ioctl (its sleeps
/// included).
pub struct IoctlSpan {
    pid: u64,
    kind: Kind,
    start_us: u64,
}

impl IoctlSpan {
    /// `None` while the accounting is off.
    pub fn begin(pid: u64, kind: Kind) -> Option<Self> {
        if !active() {
            return None;
        }
        Some(Self {
            pid,
            kind,
            start_us: now_us(),
        })
    }
}

impl Drop for IoctlSpan {
    fn drop(&mut self) {
        let now = now_us();
        let us = now.saturating_sub(self.start_us);
        let (pid, kind) = (self.pid, self.kind);
        emit(with(|p| {
            if let Some(pr) = p.proc(pid, || comm_of(pid)) {
                match kind {
                    Kind::SyncobjWait => pr.wait.add(us),
                    Kind::Exec => pr.exec.add(us),
                    Kind::CpuPrep => pr.cpu_prep.add(us),
                    Kind::Other => pr.other.add(us),
                }
            }
            p.roll(now)
        }));
    }
}

/// The sleep of a `WAIT_AVAILABLE` syncobj wait (a Vulkan WSI waiting for a
/// free image), recorded when dropped; the whole ioctl is in an
/// [`IoctlSpan`] as well.
pub struct WaitAvailableSpan {
    pid: u64,
    start_us: u64,
}

impl WaitAvailableSpan {
    /// `None` while the accounting is off or for a wait that is not
    /// `WAIT_AVAILABLE`.
    pub fn begin(pid: u64, available: bool) -> Option<Self> {
        if !available || !active() {
            return None;
        }
        Some(Self {
            pid,
            start_us: now_us(),
        })
    }
}

impl Drop for WaitAvailableSpan {
    fn drop(&mut self) {
        let us = now_us().saturating_sub(self.start_us);
        let pid = self.pid;
        with(|p| {
            if let Some(pr) = p.proc(pid, || comm_of(pid)) {
                pr.wait_available.add(us);
            }
        });
    }
}

/// A `SYNCOBJ_EVENTFD` registered `us` ago was delivered.
pub fn eventfd_delivered(us: u64) {
    if !active() {
        return;
    }
    with(|p| p.eventfd.add(us));
}

/// µs now, for the callers that time something themselves; 0 while off,
/// so they skip the clock read in the common case.
pub fn stamp() -> u64 {
    if active() {
        now_us()
    } else {
        0
    }
}

/// µs since `stamp` (0 for a stamp taken while off).
pub fn since(stamp: u64) -> u64 {
    if stamp == 0 {
        0
    } else {
        now_us().saturating_sub(stamp)
    }
}

fn with<R>(f: impl FnOnce(&mut Pace) -> R) -> R {
    let mut g = PACE.lock();
    f(g.get_or_insert_with(Pace::default))
}

fn comm_of(pid: u64) -> String {
    use zircon_object::object::KernelObject;
    let cur = kernel_hal::thread::get_current_thread()
        .and_then(|t| t.downcast::<zircon_object::task::Thread>().ok());
    match cur {
        Some(t) if t.proc().id() == pid => t.proc().name(),
        _ => String::from("?"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proc_with<'a>(pace: &'a mut Pace, pid: u64, comm: &str) -> &'a mut Proc {
        pace.proc(pid, || String::from(comm)).unwrap()
    }

    #[test]
    fn nothing_is_printed_before_a_window_ends() {
        let mut p = Pace::default();
        assert!(p.roll(1_000).is_empty());
        proc_with(&mut p, 1, "glmark2").wait.add(4_000_000);
        assert!(p.roll(1_000 + WINDOW_US - 1).is_empty());
        let lines = p.roll(1_000 + WINDOW_US);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("pid 1 (glmark2) blocked 4000.00 ms"));
        // The window starts over.
        assert!(p.roll(1_000 + WINDOW_US + 1).is_empty());
        assert!(p.procs.is_empty());
    }

    #[test]
    fn the_longest_blocked_come_first_and_the_idle_are_left_out() {
        let mut p = Pace::default();
        p.roll(1);
        proc_with(&mut p, 1, "labwc").exec.add(100_000);
        proc_with(&mut p, 2, "glmark2").wait.add(4_500_000);
        proc_with(&mut p, 2, "glmark2")
            .wait_available
            .add(4_400_000);
        proc_with(&mut p, 3, "idle").other.add(MIN_PRINT_US - 1);
        let lines = p.roll(1 + WINDOW_US);
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("(glmark2)"));
        assert!(lines[0].contains("WAIT_AVAILABLE) 4400.00 ms in 1 calls"));
        assert!(lines[1].contains("(labwc)"));
    }

    #[test]
    fn eventfd_delays_get_their_own_line() {
        let mut p = Pace::default();
        p.roll(1);
        p.eventfd.add(300);
        p.eventfd.add(17_000);
        let lines = p.roll(1 + WINDOW_US);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("2 delivered, 8.65 ms after registration on average"));
        assert!(lines[0].contains("longest 17.00 ms"));
    }

    #[test]
    fn the_process_table_is_bounded() {
        let mut p = Pace::default();
        for pid in 0..MAX_PROCS as u64 {
            assert!(p.proc(pid, String::new).is_some());
        }
        assert!(p.proc(MAX_PROCS as u64, String::new).is_none());
        assert!(p.proc(0, String::new).is_some());
    }
}
