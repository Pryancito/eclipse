//! The OOM killer's half of `mm/oom_kill.c`: whose memory to take when there
//! is none left, and taking it.
//!
//! Until now `oom_score_adj` was a number programs could set and nothing read
//! (systemd's `OOMScoreAdjust=`, `choom`, a browser ranking its renderers),
//! because there was no killer. What happened instead was
//! `#[alloc_error_handler]`: a report of who held the memory, and then the
//! machine stopped. That handler is `-> !` and runs on a heap that is already
//! gone, so nothing can be chosen or killed from it -- by the time it runs the
//! machine is lost, and every process dies, not the worst one.
//!
//! So the caller is the reclaim worker, which is where Linux's is: after
//! reclaim has failed, on a thread that can still allocate, take locks and
//! send a signal. [`kill_worst`] is the whole of it.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use super::*;

/// The page the badness is counted in, which is the page `/proc` reports in
/// (`PROC_PAGE_SIZE`): the score is a number userspace reads, so it is counted
/// in the unit userspace reads it in.
const BADNESS_PAGE: u64 = 4096;

/// `oom_badness`, as `proc_oom_score` scales it: the pages a process holds
/// (resident, swapped out and in page tables) plus `adj` thousandths of all
/// memory, as a share of all memory, on a scale where a process of no size and
/// no adjustment is 666 and the top is 2000.
///
/// 0 for `init` and for `OOM_SCORE_ADJ_MIN`, which an OOM killer never picks
/// -- the two cases this function exists to make unpickable rather than merely
/// unlikely. Never below 0: `adj` thousandths of `total_pages`, thousands
/// taken whole, are less than all of it.
pub fn oom_badness(pid: KoID, adj: i16, held_pages: u64, total_pages: u64) -> u64 {
    if pid == INIT_PID || adj == OOM_SCORE_ADJ_MIN {
        return 0;
    }
    let total = total_pages.max(1) as i64;
    let badness = held_pages as i64 + i64::from(adj) * (total / 1000);
    ((1000 + badness * 1000 / total) * 2 / 3) as u64
}

/// Every live process on the machine, the whole job tree walked once.
///
/// `for_each_process`. One census, because two would drift: `/proc` reads this
/// same list for `ps`, for `/proc/loadavg` and for `/proc/memhogs`.
pub fn live_processes() -> Vec<Arc<Process>> {
    fn collect(job: &Arc<Job>, out: &mut Vec<Arc<Process>>) {
        for id in job.process_ids() {
            if let Some(proc) = job.find_process(id) {
                if !matches!(proc.status(), Status::Exited(_)) {
                    out.push(proc);
                }
            }
        }
        for child_id in job.children_ids() {
            if let Ok(child) = job.get_child(child_id) {
                if let Ok(child_job) = child.downcast_arc::<Job>() {
                    collect(&child_job, out);
                }
            }
        }
    }
    let mut out = Vec::new();
    collect(&ROOT_JOB, &mut out);
    out
}

/// What a kill would take: who, how badly they scored, and how much of the
/// machine's memory goes back when they die.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Victim {
    /// The process id, which for a thread group is its leader's.
    pub pid: KoID,
    /// Its `oom_badness`.
    pub score: u64,
    /// Bytes it holds: resident, shared and its page tables.
    pub held_bytes: u64,
}

/// Rank `rows` the way `select_bad_process` does and answer the worst.
///
/// Taken as rows rather than walking the census itself so that the ranking can
/// be tested without a machine full of processes. Ties go to the one holding
/// more, and then to the higher pid: a tie broken by whichever order the job
/// tree happened to be walked in would make the kill unrepeatable, and an OOM
/// report nobody can reproduce is the one thing worse than no report.
pub fn worst_of(rows: impl IntoIterator<Item = Victim>) -> Option<Victim> {
    rows.into_iter()
        .filter(|v| v.score > 0)
        .max_by_key(|v| (v.score, v.held_bytes, v.pid))
}

/// Kernel heap one mapping costs, about: a `VmMapping` (336 bytes) on a
/// 512-byte block, its VMO and the VMAR tree's node. Counted in the badness
/// (see [`select_and_kill`]); the slab's classes, not a measurement of each.
pub const MAPPING_HEAP_BYTES: u64 = 1024;

/// Whether the OOM killer never picks the process: init, or one at
/// `OOM_SCORE_ADJ_MIN` (the drivers and servers init starts). Such a process
/// may use the kernel heap's reserve: nobody can be killed to make room for
/// it, and its death is the machine's.
pub fn oom_unkillable(pid: KoID, adj: i16) -> bool {
    oom_badness(pid, adj, 0, 1) == 0
}

/// The pid [`kill_worst`] last signalled, or 0.
///
/// `TIF_MEMDIE` in Linux, and for the same reason: the kill is asynchronous --
/// `SIGKILL` has to reach the process, every thread has to leave the kernel,
/// and only then do the pages come back. A second pass 200 ms later would
/// otherwise see the same shortage, pick the next process and kill that too,
/// and a machine briefly short of memory would lose every process it has in
/// the order of their size.
static DYING: AtomicU64 = AtomicU64::new(0);

/// Whether `pid` is the victim the killer last chose. A faulting thread of
/// the victim stops waiting for memory: what it is waiting for is its own
/// death, which comes on its way out of the trap.
pub fn is_oom_victim(pid: KoID) -> bool {
    pid != 0 && DYING.load(Ordering::Relaxed) == pid
}

/// Whether a process this killer signalled is still on its way out, and so
/// whether a new kill must wait for it.
///
/// Answered by the census rather than by a flag the dying process clears: the
/// process that is leaving cannot be relied on to say so, and a flag nothing
/// clears is a killer that kills once per boot.
fn still_dying(live: impl IntoIterator<Item = KoID>) -> bool {
    let dying = DYING.load(Ordering::Relaxed);
    dying != 0 && live.into_iter().any(|pid| pid == dying)
}

/// Pick the worst process and kill it. Answers whom, or `None` when there was
/// nobody to pick or a previous victim is still leaving.
///
/// `reason` goes in the report, which is the whole point of having one: an OOM
/// kill that leaves no line is a process that "just vanished".
pub fn kill_worst(reason: &str) -> Option<Victim> {
    match locked_kill(reason)? {
        Kill::Killed(victim) => Some(victim),
        Kill::StillDying | Kill::Nobody => None,
    }
}

/// [`select_and_kill`] under [`OOM_LOCK`], or `None` when another CPU is
/// already choosing: what it frees is what this caller wanted.
fn locked_kill(reason: &str) -> Option<Kill> {
    if OOM_LOCK
        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        return None;
    }
    let outcome = select_and_kill(reason);
    OOM_LOCK.store(false, Ordering::Release);
    Some(outcome)
}

/// What one go of the OOM killer did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kill {
    /// It signalled this victim.
    Killed(Victim),
    /// The last victim is still on its way out: its memory is coming.
    StillDying,
    /// Nothing on the machine may be killed.
    Nobody,
}

/// `oom_lock`: one OOM killer at a time. Two CPUs faulting at once would
/// both see no victim dying and both kill, and a machine short by one page
/// would lose two processes.
static OOM_LOCK: AtomicBool = AtomicBool::new(false);

/// What a user page fault that found no memory should do next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaultOom {
    /// Wait a little and fault again: a victim is dying, or another CPU is
    /// choosing one.
    Retry,
    /// Nothing can be freed: the fault fails as it did before.
    GiveUp,
}

/// How many times a faulting thread waits for the killer before giving up.
/// With the 20 ms the loader waits between tries, about 4 s: an exit that
/// takes longer than that is stuck, and the thread is better off failing.
pub const FAULT_OOM_RETRIES: u32 = 200;

/// `pagefault_out_of_memory`: a user page fault found no frame. In Linux the
/// fault does not fail; the OOM killer frees memory by badness and the fault
/// is taken again. Before this the thread that happened to touch the page got
/// SIGSEGV, whoever held the memory: a 16 MiB process at `oom_score_adj`
/// 1000 kept its pages, and whichever process was unlucky died (often the
/// shell or the desktop, the ones that touch memory most).
///
/// Answers whether the caller should wait and fault again. The caller is the
/// trap path of a user thread, which holds no kernel lock and may allocate.
pub fn pagefault_out_of_memory(attempt: u32) -> FaultOom {
    if attempt >= FAULT_OOM_RETRIES {
        return FaultOom::GiveUp;
    }
    match locked_kill("page fault: out of memory") {
        Some(outcome) => fault_oom_after(outcome),
        None => FaultOom::Retry,
    }
}

/// How many times an `mmap` or a `fork` waits for the killer to bring the
/// kernel heap out of its reserve: about 4 s with the 20 ms the caller waits
/// between tries, as long as a faulting thread waits. Then the call fails
/// with `ENOMEM`, as it did before. It was 1 s, and in QEMU a `fork` that
/// came in while other callers held the killer, and its victim was still
/// leaving, used its second up and failed a second before the heap had
/// room again.
pub const HEAP_OOM_RETRIES: u32 = FAULT_OOM_RETRIES;

/// [`pagefault_out_of_memory`] for the kernel heap: a system call that
/// needs heap (an `mmap`: a mapping and its VMO) found it in its reserve.
///
/// Before, the call failed with `ENOMEM`, whoever held the heap: on a real
/// machine every Firefox process whose `malloc` hit it died of a null
/// dereference, the network stack with them, and under a heap filler in
/// QEMU so did init. Linux does not fail a small kernel allocation there:
/// the OOM killer frees memory by badness and the allocation is tried
/// again. Same here, from the system call, which holds no kernel lock yet.
pub fn heap_out_of_memory(attempt: u32) -> FaultOom {
    if attempt >= HEAP_OOM_RETRIES {
        return FaultOom::GiveUp;
    }
    match locked_kill("kernel heap into its reserve") {
        Some(outcome) => fault_oom_after(outcome),
        None => FaultOom::Retry,
    }
}

/// The decision of [`pagefault_out_of_memory`] once the killer has run.
fn fault_oom_after(outcome: Kill) -> FaultOom {
    match outcome {
        Kill::Killed(_) | Kill::StillDying => FaultOom::Retry,
        Kill::Nobody => FaultOom::GiveUp,
    }
}

/// What a process holds for its badness, in bytes: its pages, its page
/// tables, what
/// it has queued in the kernel's heap, and [`MAPPING_HEAP_BYTES`] for each
/// of its mappings. Saturating: a sum that wrapped would make the process
/// that holds the most look like one that holds nothing.
pub fn held_bytes(page_bytes: u64, page_table_bytes: u64, kmem: u64, mappings: u64) -> u64 {
    page_bytes
        .saturating_add(page_table_bytes)
        .saturating_add(kmem)
        .saturating_add(mappings.saturating_mul(MAPPING_HEAP_BYTES))
}

fn select_and_kill(reason: &str) -> Kill {
    let live = live_processes();
    if still_dying(live.iter().map(|p| p.id())) {
        return Kill::StillDying;
    }
    let (_, total) = kernel_hal::mem::memory_usage();
    let total_pages = total as u64 / BADNESS_PAGE;
    let rows = live.iter().map(|proc| {
        let vmar = proc.vmar();
        let stats = vmar.get_task_stats();
        // Plus what it has queued in the kernel's heap (`crate::kmem`): a
        // process holding a gigabyte in unread socket buffers is the one to
        // kill, though its own pages are few.
        let kmem = proc.try_linux().map_or(0, |lp| lp.kmem().charged()) as u64;
        // And its mappings, which are kernel heap no page shows: a process
        // of 65 000 untouched one-page mappings held ~0 pages and scored like
        // an empty one, so a heap filler was the last to be picked.
        let held = held_bytes(
            stats.private_bytes() + stats.shared_bytes(),
            vmar.page_table_bytes() as u64,
            kmem,
            vmar.map_count() as u64,
        );
        Victim {
            pid: proc.id(),
            score: oom_badness(
                proc.id(),
                proc.try_linux()
                    .map(LinuxProcess::oom_adj)
                    .unwrap_or_default()
                    .adj,
                held / BADNESS_PAGE,
                total_pages,
            ),
            held_bytes: held,
        }
    });
    let victim = match worst_of(rows) {
        Some(victim) => victim,
        None => return Kill::Nobody,
    };

    // The report goes out BEFORE the signal: the kill frees memory, and the
    // first thing that happens with freed memory is that something else
    // allocates. A line written after that can be a line that never gets
    // written.
    let name = live
        .iter()
        .find(|p| p.id() == victim.pid)
        .map(|p| p.name())
        .unwrap_or_default();
    zcore_drivers::klog_warn!(
        "[oom] {}: killing pid {} ({}), score {}, holding {} MiB of {} MiB",
        reason,
        victim.pid,
        name,
        victim.score,
        victim.held_bytes / (1024 * 1024),
        total / (1024 * 1024),
    );
    DYING.store(victim.pid, Ordering::Relaxed);
    // Best effort: a process that has exited between the census and here is
    // one whose memory is already coming back, which is what was wanted.
    let _ = send_signal_to_process(victim.pid as usize, LinuxSignal::SIGKILL);
    // Its job goes with it (see `job_of`).
    let members = live.iter().filter_map(|p| {
        let lp = p.try_linux()?;
        Some(JobMember {
            pid: p.id(),
            pgid: lp.pgid_raw(),
            sid: lp.sid_raw(),
            killable: !oom_unkillable(p.id(), lp.oom_adj().adj),
        })
    });
    let job = job_of(victim.pid, members);
    if !job.is_empty() {
        zcore_drivers::klog_warn!(
            "[oom] and {} more of pid {}'s process group",
            job.len(),
            victim.pid
        );
    }
    for pid in job {
        let _ = send_signal_to_process(pid as usize, LinuxSignal::SIGKILL);
    }
    Kill::Killed(victim)
}

/// A live process, as [`job_of`] sees it: its ids as stored (`0` is its own
/// pid) and whether the killer may take it at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JobMember {
    /// The process id.
    pub pid: KoID,
    /// Its process group, `0` for its own pid.
    pub pgid: KoID,
    /// Its session, `0` for its own pid.
    pub sid: KoID,
    /// Not init, not at `OOM_SCORE_ADJ_MIN`.
    pub killable: bool,
}

/// Whom the victim's death takes with it: the rest of its process group,
/// the job a shell started, `memory.oom.group` in Linux. Killed one at a
/// time, a program that spreads itself over 300 children was killed 13 and
/// 48 times in QEMU while it kept filling the heap, and services that needed
/// memory meanwhile failed.
///
/// Never a session leader (a shell, a compositor, the main process of a
/// service, which init starts in a session of its own): a job started from
/// it shares its group when the shell has no job control, and the leader is
/// not the job. Never a process the killer may not take. Not the victim,
/// who is killed already.
pub fn job_of(victim: KoID, members: impl IntoIterator<Item = JobMember>) -> Vec<KoID> {
    let members: Vec<JobMember> = members.into_iter().collect();
    let own = |id: KoID, pid: KoID| if id == 0 { pid } else { id };
    let Some(group) = members
        .iter()
        .find(|m| m.pid == victim)
        .map(|m| own(m.pgid, m.pid))
    else {
        return Vec::new();
    };
    members
        .iter()
        .filter(|m| m.pid != victim && m.killable)
        .filter(|m| own(m.pgid, m.pid) == group && own(m.sid, m.pid) != m.pid)
        .map(|m| m.pid)
        .collect()
}

#[cfg(test)]
#[path = "oom_kill_tests.rs"]
mod oom_kill_tests;
