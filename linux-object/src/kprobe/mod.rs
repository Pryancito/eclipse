//! Kprobe events: the probes `kprobe_events` in tracefs makes, and the
//! trace they write (`kernel/trace/trace_kprobe.c`).
//!
//! **What is probed.** Linux puts a breakpoint over the first instruction of
//! any kernel function a probe names. Eclipse's functions are Rust's, under
//! names no Linux tool knows, so a probe here names a *probe point*: a
//! [`Site`] at the entry of the Eclipse function that does what the Linux
//! function of that name does, listed in [`SITES`] under the Linux name.
//! `oom_kill_process` is the OOM killer's kill, after it has chosen a victim
//! (`process::oom_kill`), exactly where Linux's runs. A name that is not on
//! the list is `ENOENT`, as an unknown symbol is.
//!
//! **What it costs.** A site with no probe enabled on it is one relaxed load
//! and a branch that is not taken: the kernel's text is never patched, and
//! nothing is allocated until a probe is enabled. Firing a probe never waits
//! and never allocates (it may run in the OOM killer itself): it takes the
//! trace's lock only if it is free, and counts a miss otherwise, as Linux
//! counts a probe that hit while another ran.
//!
//! **What it records.** Who hit it (pid, CPU, time) and nothing of the probed
//! function's registers or memory: fetch arguments are refused, so a probe
//! shows no kernel data, and only root (`0640` files) makes or reads them.

pub mod command;
#[cfg(test)]
mod tests;

use crate::error::{LxError, LxResult};
use alloc::string::String;
use alloc::vec::Vec;
use command::Command;
use core::fmt::Write;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use lock::Mutex;

/// A probe point: the entry of the Eclipse function that is Linux's `name`.
pub struct Site {
    /// The Linux function's name, which a probe names it by.
    pub name: &'static str,
    /// Probes enabled on it.
    armed: AtomicU32,
    /// Hits that found the trace busy and were not recorded.
    missed: AtomicU64,
}

impl Site {
    /// A site no probe is on.
    pub const fn new(name: &'static str) -> Self {
        Site {
            name,
            armed: AtomicU32::new(0),
            missed: AtomicU64::new(0),
        }
    }

    /// The probed function was entered: fire the probes enabled on it, of
    /// which there are usually none.
    #[inline(always)]
    pub fn hit(&'static self) {
        if self.armed.load(Ordering::Relaxed) != 0 {
            fire(self);
        }
    }

    /// Whether a probe is enabled on it.
    pub fn is_armed(&self) -> bool {
        self.armed.load(Ordering::Relaxed) != 0
    }
}

/// `oom_kill_process()`: the OOM killer kills the victim it has chosen.
pub static OOM_KILL_PROCESS: Site = Site::new("oom_kill_process");
/// `kernel_clone()`: `fork`, `vfork`, `clone` and `clone3` make a task.
pub static KERNEL_CLONE: Site = Site::new("kernel_clone");

/// Every probe point, as `available_filter_functions` lists them.
pub static SITES: [&Site; 2] = [&OOM_KILL_PROCESS, &KERNEL_CLONE];

/// The probe point `name` is.
pub fn site_named(name: &str) -> Option<&'static Site> {
    SITES.iter().copied().find(|s| s.name == name)
}

/// The first id a probe's event gets (`/events/<grp>/<ev>/id`): after the
/// ones Linux's static events take, so a tool never mistakes one for those.
const FIRST_ID: u32 = 2000;
/// At most this many probes at once: each is a few hundred bytes of kernel
/// heap, and root asks for them, but a loop of writes should not be able to
/// fill the heap.
pub const MAX_PROBES: usize = 256;
/// Entries the trace keeps; the oldest goes first, as in Linux's default
/// overwrite mode. Allocated when the first probe is enabled.
pub const RING_ENTRIES: usize = 4096;

/// One probe, as `kprobe_events` made it.
struct Probe {
    group: String,
    event: String,
    site: &'static Site,
    id: u32,
    enabled: bool,
    hits: u64,
}

/// One entry of the trace.
#[derive(Clone, Copy)]
struct Entry {
    nanos: u64,
    /// The task (thread), as Linux's trace shows it.
    tid: u64,
    /// Its process, whose name the trace shows.
    tgid: u64,
    cpu: u32,
    id: u32,
}

/// Fixed-size ring of entries.
struct Ring {
    entries: Vec<Entry>,
    /// Where the next one goes.
    head: usize,
    /// Entries ever written, overwritten ones included.
    written: u64,
}

impl Ring {
    fn push(&mut self, e: Entry) {
        if self.entries.len() < self.entries.capacity() {
            self.entries.push(e);
        } else if !self.entries.is_empty() {
            self.entries[self.head] = e;
        } else {
            return;
        }
        self.head = (self.head + 1) % self.entries.capacity().max(1);
        self.written += 1;
    }

    /// Oldest first.
    fn in_order(&self) -> impl Iterator<Item = &Entry> {
        let n = self.entries.len();
        let start = if n < self.entries.capacity() {
            0
        } else {
            self.head
        };
        (0..n).map(move |i| &self.entries[(start + i) % n])
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.head = 0;
        self.written = 0;
    }
}

struct State {
    probes: Vec<Probe>,
    next_id: u32,
    ring: Option<Ring>,
}

/// Tests that change the probe table take turns.
#[cfg(test)]
pub(crate) static TEST_SERIAL: Mutex<()> = Mutex::new(());

static STATE: Mutex<State> = Mutex::new(State {
    probes: Vec::new(),
    next_id: FIRST_ID,
    ring: None,
});

/// `tracing_on`: whether hits are written to the trace (they are counted
/// either way).
static TRACING_ON: AtomicBool = AtomicBool::new(true);

#[cold]
#[inline(never)]
fn fire(site: &'static Site) {
    let Some(mut st) = STATE.try_lock() else {
        site.missed.fetch_add(1, Ordering::Relaxed);
        return;
    };
    let (tid, tgid) = current_task();
    let entry = Entry {
        nanos: kernel_hal::timer::timer_now().as_nanos() as u64,
        tid,
        tgid,
        cpu: kernel_hal::cpu::cpu_id() as u32,
        id: 0,
    };
    let on = TRACING_ON.load(Ordering::Relaxed);
    let State { probes, ring, .. } = &mut *st;
    for p in probes
        .iter_mut()
        .filter(|p| p.enabled && core::ptr::eq(p.site, site))
    {
        p.hits += 1;
        if on {
            if let Some(ring) = ring.as_mut() {
                ring.push(Entry { id: p.id, ..entry });
            }
        }
    }
}

/// The thread on this CPU and its process; 0 for none (the kernel's own
/// work). Allocates nothing.
fn current_task() -> (u64, u64) {
    use zircon_object::object::KernelObject;
    kernel_hal::thread::get_current_thread()
        .and_then(|t| t.downcast::<zircon_object::task::Thread>().ok())
        .map_or((0, 0), |t| (t.id(), t.proc().id()))
}

/// Run every command of one write to `kprobe_events`, in order; the first
/// that fails stops the rest and is the write's error.
pub fn write_events(text: &str) -> LxResult<()> {
    for line in command::lines(text) {
        run(command::parse(line)?)?;
    }
    Ok(())
}

fn run(cmd: Command) -> LxResult<()> {
    let mut st = STATE.lock();
    match cmd {
        Command::Add {
            group,
            event,
            symbol,
        } => {
            let site = site_named(&symbol).ok_or(LxError::ENOENT)?;
            if st
                .probes
                .iter()
                .any(|p| p.group == group && p.event == event)
            {
                return Err(LxError::EEXIST);
            }
            if st.probes.len() >= MAX_PROBES {
                return Err(LxError::ENOSPC);
            }
            st.probes.try_reserve(1).map_err(|_| LxError::ENOMEM)?;
            let id = st.next_id;
            st.next_id += 1;
            st.probes.push(Probe {
                group,
                event,
                site,
                id,
                enabled: false,
                hits: 0,
            });
            Ok(())
        }
        Command::Remove { group, event } => {
            let at = st
                .probes
                .iter()
                .position(|p| p.event == event && group.as_ref().map_or(true, |g| *g == p.group))
                .ok_or(LxError::ENOENT)?;
            if st.probes[at].enabled {
                return Err(LxError::EBUSY);
            }
            st.probes.remove(at);
            Ok(())
        }
    }
}

/// `open(kprobe_events, O_TRUNC)`: every probe goes, `EBUSY` and none if one
/// is enabled.
pub fn remove_all() -> LxResult<()> {
    let mut st = STATE.lock();
    if st.probes.iter().any(|p| p.enabled) {
        return Err(LxError::EBUSY);
    }
    st.probes.clear();
    Ok(())
}

/// `kprobe_events` read back.
pub fn events_text() -> String {
    let st = STATE.lock();
    let mut s = String::new();
    for p in &st.probes {
        let _ = writeln!(s, "p:{}/{} {}", p.group, p.event, p.site.name);
    }
    s
}

/// `kprobe_profile`: each probe's hits and misses.
pub fn profile_text() -> String {
    let st = STATE.lock();
    let mut s = String::new();
    for p in &st.probes {
        let _ = writeln!(
            s,
            "  {:<44} {:>15} {:>15}",
            p.event,
            p.hits,
            p.site.missed.load(Ordering::Relaxed)
        );
    }
    s
}

/// Which probes a path of `events/` reaches.
#[derive(Clone, Copy)]
pub enum Scope<'a> {
    All,
    Group(&'a str),
    Event(&'a str, &'a str),
}

impl Scope<'_> {
    fn has(&self, p: &Probe) -> bool {
        match *self {
            Scope::All => true,
            Scope::Group(g) => p.group == g,
            Scope::Event(g, e) => p.group == g && p.event == e,
        }
    }
}

/// An `enable` file read: `1`, `0`, or `X` for a mix (and `0` for none).
pub fn enabled_text(scope: Scope) -> &'static str {
    let st = STATE.lock();
    let mut on = false;
    let mut off = false;
    for p in st.probes.iter().filter(|p| scope.has(p)) {
        if p.enabled {
            on = true;
        } else {
            off = true;
        }
    }
    match (on, off) {
        (true, true) => "X\n",
        (true, false) => "1\n",
        _ => "0\n",
    }
}

/// An `enable` file written: `1` or `0`.
pub fn set_enabled(scope: Scope, text: &str) -> LxResult<()> {
    let on = match text.trim() {
        "1" => true,
        "0" => false,
        _ => return Err(LxError::EINVAL),
    };
    let mut st = STATE.lock();
    if let Scope::Event(..) = scope {
        if !st.probes.iter().any(|p| scope.has(p)) {
            return Err(LxError::ENOENT);
        }
    }
    if on && st.ring.is_none() && st.probes.iter().any(|p| scope.has(p)) {
        let mut entries = Vec::new();
        entries
            .try_reserve_exact(RING_ENTRIES)
            .map_err(|_| LxError::ENOMEM)?;
        st.ring = Some(Ring {
            entries,
            head: 0,
            written: 0,
        });
    }
    for p in st
        .probes
        .iter_mut()
        .filter(|p| scope.has(p) && p.enabled != on)
    {
        p.enabled = on;
        if on {
            p.site.armed.fetch_add(1, Ordering::Relaxed);
        } else {
            p.site.armed.fetch_sub(1, Ordering::Relaxed);
        }
    }
    Ok(())
}

/// The groups that have probes, for `events/`.
pub fn groups() -> Vec<String> {
    let st = STATE.lock();
    let mut g: Vec<String> = Vec::new();
    for p in &st.probes {
        if !g.contains(&p.group) {
            g.push(p.group.clone());
        }
    }
    g
}

/// The events of `group`, for `events/<group>/`.
pub fn events_of(group: &str) -> Vec<String> {
    let st = STATE.lock();
    st.probes
        .iter()
        .filter(|p| p.group == group)
        .map(|p| p.event.clone())
        .collect()
}

/// The id of `group/event`.
pub fn id_of(group: &str, event: &str) -> Option<u32> {
    let st = STATE.lock();
    st.probes
        .iter()
        .find(|p| p.group == group && p.event == event)
        .map(|p| p.id)
}

/// `events/<group>/<event>/format`.
pub fn format_text(group: &str, event: &str) -> Option<String> {
    let id = id_of(group, event)?;
    Some(format!(
        "name: {event}\nID: {id}\nformat:\n\
         \tfield:unsigned short common_type;\toffset:0;\tsize:2;\tsigned:0;\n\
         \tfield:unsigned char common_flags;\toffset:2;\tsize:1;\tsigned:0;\n\
         \tfield:unsigned char common_preempt_count;\toffset:3;\tsize:1;\tsigned:0;\n\
         \tfield:int common_pid;\toffset:4;\tsize:4;\tsigned:1;\n\n\
         print fmt: \"\"\n"
    ))
}

/// `available_events`: `group:event` of every probe.
pub fn available_events_text() -> String {
    let st = STATE.lock();
    let mut s = String::new();
    for p in &st.probes {
        let _ = writeln!(s, "{}:{}", p.group, p.event);
    }
    s
}

/// `available_filter_functions`: the functions a probe can name.
pub fn functions_text() -> String {
    let mut s = String::new();
    for site in SITES {
        s.push_str(site.name);
        s.push('\n');
    }
    s
}

/// `tracing_on` read.
pub fn tracing_on_text() -> &'static str {
    if TRACING_ON.load(Ordering::Relaxed) {
        "1\n"
    } else {
        "0\n"
    }
}

/// `tracing_on` written: any number, 0 is off.
pub fn set_tracing_on(text: &str) -> LxResult<()> {
    let n: u64 = text.trim().parse().map_err(|_| LxError::EINVAL)?;
    TRACING_ON.store(n != 0, Ordering::Relaxed);
    Ok(())
}

/// `trace` truncated: the trace is emptied.
pub fn clear_trace() {
    if let Some(ring) = STATE.lock().ring.as_mut() {
        ring.clear();
    }
}

/// `trace`: the header Linux's `nop` tracer prints and one line per entry,
/// oldest first. `comm` names a process, and is asked outside the lock.
pub fn trace_text(comm: impl Fn(u64) -> Option<String>, cpus: usize) -> String {
    let (lines, kept, written) = {
        let st = STATE.lock();
        let Some(ring) = st.ring.as_ref() else {
            return header(0, 0, cpus);
        };
        let lines: Vec<(Entry, Option<String>)> = ring
            .in_order()
            .map(|e| {
                let name = st
                    .probes
                    .iter()
                    .find(|p| p.id == e.id)
                    .map(|p| format!("{}: ({}+0x0)", p.event, p.site.name));
                (*e, name)
            })
            .collect();
        (lines, ring.entries.len(), ring.written)
    };
    let mut s = header(kept, written, cpus);
    for (e, what) in lines {
        let task = if e.tgid == 0 {
            String::from("<idle>")
        } else {
            comm(e.tgid).unwrap_or_else(|| String::from("<...>"))
        };
        let what = what.unwrap_or_else(|| format!("Unknown type {}", e.id));
        let _ = writeln!(
            s,
            "{:>16}-{:<7} [{:03}] ..... {:>5}.{:06}: {}",
            task,
            e.tid,
            e.cpu,
            e.nanos / 1_000_000_000,
            e.nanos % 1_000_000_000 / 1000,
            what
        );
    }
    s
}

fn header(kept: usize, written: u64, cpus: usize) -> String {
    format!(
        "# tracer: nop\n#\n# entries-in-buffer/entries-written: {kept}/{written}   #P:{cpus}\n#\n\
         #                                _-----=> irqs-off/BH-disabled\n\
         #                               / _----=> need-resched\n\
         #                              | / _---=> hardirq/softirq\n\
         #                              || / _--=> preempt-depth\n\
         #                              ||| / _-=> migrate-disable\n\
         #                              |||| /     delay\n\
         #           TASK-PID     CPU#  |||||  TIMESTAMP  FUNCTION\n\
         #              | |         |   |||||     |         |\n"
    )
}
