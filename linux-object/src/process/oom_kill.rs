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

/// Every process on the machine that has not finished terminating, the
/// whole job tree walked once: the live ones and the ones that have exited
/// but whose last thread has not left yet. A process leaves its job only at
/// the end of `Process::terminate`, after its address space was cleared, so
/// being here is "its memory has not come back yet".
fn census() -> Vec<Arc<Process>> {
    fn collect(job: &Arc<Job>, out: &mut Vec<Arc<Process>>) {
        // `processes` and `children` under one lock each: `process_ids` and a
        // `find_process` per id was a quadratic walk of every job, and this
        // census runs on every `ps` and, under memory pressure, every 20 ms
        // per waiting thread.
        out.extend(job.processes());
        for child in job.children() {
            collect(&child, out);
        }
    }
    let mut out = Vec::new();
    collect(&ROOT_JOB, &mut out);
    out
}

/// Every live process on the machine, the whole job tree walked once.
///
/// `for_each_process`. One census, because two would drift: `/proc` reads this
/// same list for `ps`, for `/proc/loadavg` and for `/proc/memhogs`.
pub fn live_processes() -> Vec<Arc<Process>> {
    let mut out = census();
    out.retain(|proc| !matches!(proc.status(), Status::Exited(_)));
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

/// Every process [`kill_worst`] last signalled -- the victim and the rest of
/// its process group ([`job_of`]) -- and when.
///
/// `TIF_MEMDIE` in Linux, and for the same reason: the kill is asynchronous --
/// `SIGKILL` has to reach the process, every thread has to leave the kernel,
/// and only then do the pages come back. A second pass 200 ms later would
/// otherwise see the same shortage, pick the next process and kill that too,
/// and a machine briefly short of memory would lose every process it has in
/// the order of their size.
///
/// The whole group, not the victim alone: the group is what was killed, and
/// its members leave at their own pace. Watching only the victim's pid, a
/// victim that left in 5 ms while its group was still tearing down gigabytes
/// let the next shortage take a second, unrelated process.
static DYING: lock::Mutex<Dying> = lock::Mutex::new(Dying::NONE);

/// What [`DYING`] holds.
struct Dying {
    /// The pids signalled by the last kill, the victim first. Empty when
    /// nobody was killed yet.
    pids: Vec<KoID>,
    /// When they were, in milliseconds of `timer_now`.
    since_ms: u64,
    /// When the machine last got memory back while they were leaving: the
    /// kill itself, then every [`PROGRESS_STEP`] of RAM given back. The
    /// grace counts from here (see [`still_dying_at`]).
    progress_ms: u64,
    /// The least RAM in use seen since the kill, in bytes; `None` when the
    /// kill was recorded without a figure (the host tests).
    ram_low: Option<usize>,
    /// For a kill made for the kernel heap, the heap's room when it was made
    /// (see [`heap_kill_helped`]); `None` for a kill made for RAM.
    heap_room_at_kill: Option<usize>,
    /// Every pid that outlived the grace of a kill that signalled it, whoever
    /// the kills since took: `MMF_OOM_SKIP`, which Linux leaves on the mm for
    /// good. Remembering only the last kill's pids, the killer took two
    /// processes that no `SIGKILL` could end turn about, one every grace,
    /// for as long as the shortage lasted, and never the one filling memory.
    /// A pid leaves the list when its process leaves the census.
    skip: Vec<KoID>,
}

impl Dying {
    const NONE: Dying = Dying {
        pids: Vec::new(),
        since_ms: 0,
        progress_ms: 0,
        ram_low: None,
        heap_room_at_kill: None,
        skip: Vec::new(),
    };
}

/// Whether `pid` is one the killer last signalled (the victim or one of its
/// group). A faulting thread of such a process stops waiting for memory:
/// what it is waiting for is its own death, which comes on its way out of
/// the trap.
pub fn is_oom_victim(pid: KoID) -> bool {
    pid != 0 && DYING.lock().pids.contains(&pid)
}

/// How long a victim may take to give its memory back before the killer
/// stops waiting for it and picks another: Linux's oom_reaper gives a
/// victim's mm about a second (`MAX_OOM_REAP_RETRIES` at HZ/10) before it
/// sets `MMF_OOM_SKIP`. A victim with a thread stuck in a wait SIGKILL does
/// not end never leaves its job, and without a bound the killer waited for
/// it for the rest of the boot while every fault and `mmap` gave up.
///
/// One grace for the whole group, counted from the kill: a member stuck
/// past it no longer holds kills back, and is never picked again (see
/// [`select_and_kill`]).
pub const OOM_VICTIM_GRACE_MS: u64 = 2000;

/// The longest a kill is waited for while its victims keep giving memory
/// back: a victim tearing down tens of gigabytes takes longer than
/// [`OOM_VICTIM_GRACE_MS`], and it is not stuck while RAM keeps coming back.
pub const OOM_VICTIM_MAX_MS: u64 = 30_000;

/// RAM given back that counts as a victim's teardown moving: a megabyte, so
/// that the noise of other processes does not keep a stuck victim waited for.
pub const PROGRESS_STEP: usize = 1 << 20;

fn now_ms() -> u64 {
    kernel_hal::timer::timer_now().as_millis() as u64
}

/// Record `pids` (the victim and its group) as on their way out, as of
/// `now_ms`, in place of whoever the last kill took.
#[cfg(test)]
fn mark_dying(pids: Vec<KoID>, now_ms: u64) {
    mark_dying_at(pids, now_ms, None, None);
}

/// Record a kill, with the RAM in use at it (the start of the
/// progress [`still_dying_at`] watches) and, for a kill made for the
/// kernel heap, the heap's room then.
fn mark_dying_at(pids: Vec<KoID>, now_ms: u64, ram_used: Option<usize>, heap_room: Option<usize>) {
    let old = {
        let mut dying = DYING.lock();
        dying.since_ms = now_ms;
        dying.progress_ms = now_ms;
        dying.ram_low = ram_used;
        dying.heap_room_at_kill = heap_room;
        core::mem::replace(&mut dying.pids, pids)
    };
    // Freed outside the lock.
    drop(old);
}

/// Forget every kill.
#[cfg(test)]
fn clear_dying() {
    mark_dying(Vec::new(), 0);
    let old = core::mem::take(&mut DYING.lock().skip);
    drop(old);
}

/// The pids the last kill signalled and every pid stuck past an earlier
/// kill's grace, for [`select_and_kill`] to leave alone: a process already
/// signalled is not picked twice.
fn dying_pids() -> Vec<KoID> {
    let dying = DYING.lock();
    let mut pids = dying.pids.clone();
    pids.extend(
        dying
            .skip
            .iter()
            .copied()
            .filter(|p| !dying.pids.contains(p)),
    );
    pids
}

/// Whether a process this killer signalled is still on its way out, and so
/// whether a new kill must wait for it.
///
/// Any of them: the victim and every member of its group killed with it.
/// The victim leaving first is not the group's memory coming back.
///
/// `present` is every process that has not finished terminating
/// ([`census`]), the exited ones included: `SIGKILL` marks the victim
/// exited at once, and its pages come back only when its last thread has
/// left and `Process::terminate` cleared its address space. Asked of the
/// live ones only, the killer took the next process 20 ms after the first,
/// while the first was still giving its memory back.
///
/// Answered by the census rather than by a flag the dying process clears: the
/// process that is leaving cannot be relied on to say so, and a flag nothing
/// clears is a killer that kills once per boot. And for at most
/// [`OOM_VICTIM_GRACE_MS`]: a member that is not gone by then is stuck, and
/// waiting longer is a killer that kills once per boot too.
#[cfg(test)]
fn still_dying(present: impl IntoIterator<Item = KoID>, now_ms: u64) -> bool {
    still_dying_at(present, now_ms, None)
}

/// [`still_dying`], told how much RAM is in use now.
///
/// The grace counts from the last time the machine got memory back, not
/// from the kill: a victim whose teardown keeps giving RAM back is leaving,
/// not stuck. On real hardware ollama, then Xwayland and labwc, then etcher,
/// then the portal, gvfsd and the terminal were killed one after the other,
/// almost exactly [`OOM_VICTIM_GRACE_MS`] apart: each time the killer
/// stopped waiting for a victim that was still tearing down and took the
/// next. Still bounded by [`OOM_VICTIM_MAX_MS`] from the kill.
fn still_dying_at(
    present: impl IntoIterator<Item = KoID>,
    now_ms: u64,
    ram_used: Option<usize>,
) -> bool {
    let mut present: Vec<KoID> = present.into_iter().collect();
    present.sort_unstable();
    let present = |pid: &KoID| present.binary_search(pid).is_ok();
    let mut dying = DYING.lock();
    // A stuck pid whose process has gone is free for the next process.
    dying.skip.retain(|pid| present(pid));
    if dying.pids.is_empty() || !dying.pids.iter().any(present) {
        return false;
    }
    if let (Some(now), Some(low)) = (ram_used, dying.ram_low) {
        if now.saturating_add(PROGRESS_STEP) <= low {
            dying.ram_low = Some(now);
            dying.progress_ms = now_ms;
        }
    }
    if grace_left(dying.since_ms, dying.progress_ms, now_ms) {
        return true;
    }
    // Past the grace: whoever of the kill is still here is stuck, and stays
    // out of every ranking from now on.
    let Dying { pids, skip, .. } = &mut *dying;
    for pid in pids.iter().filter(|pid| present(pid)) {
        if !skip.contains(pid) {
            skip.push(*pid);
        }
    }
    false
}

/// Whether a kill made at `since_ms`, whose victims last gave memory back
/// at `progress_ms`, is still waited for at `now_ms`. Pure.
pub fn grace_left(since_ms: u64, progress_ms: u64, now_ms: u64) -> bool {
    now_ms.saturating_sub(progress_ms.max(since_ms)) < OOM_VICTIM_GRACE_MS
        && now_ms.saturating_sub(since_ms) < OOM_VICTIM_MAX_MS
}

/// Pick the worst process and kill it. Answers whom, or `None` when there was
/// nobody to pick or a previous victim is still leaving.
///
/// `reason` goes in the report, which is the whole point of having one: an OOM
/// kill that leaves no line is a process that "just vanished".
pub fn kill_worst(reason: &str) -> Option<Victim> {
    kill_worst_for(reason, Need::Ram)
}

/// [`kill_worst`] for the kernel heap: held back while kills are not
/// giving the heap any room (see [`heap_kill_helped`]).
pub fn kill_worst_for_heap(reason: &str) -> Option<Victim> {
    kill_worst_for(reason, Need::Heap)
}

fn kill_worst_for(reason: &str, need: Need) -> Option<Victim> {
    match locked_kill(reason, need)? {
        Kill::Killed(victim) => Some(victim),
        Kill::StillDying | Kill::Nobody => None,
    }
}

/// What a kill is for: the memory a fault or the reclaim worker could not
/// find, or room in the kernel heap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Need {
    Ram,
    Heap,
}

/// [`select_and_kill`] under [`OOM_LOCK`], or `None` when another CPU is
/// already choosing: what it frees is what this caller wanted.
fn locked_kill(reason: &str, need: Need) -> Option<Kill> {
    if OOM_LOCK
        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        return None;
    }
    let outcome = select_and_kill(reason, need);
    OOM_LOCK.store(false, Ordering::Release);
    Some(outcome)
}

/// The least room a kill made for the kernel heap must have given it, once
/// its victims are gone, for the next one to be worth making.
pub const HEAP_KILL_MIN_GAIN: usize = 8 << 20;

/// How long kills for the kernel heap are held back once one gave it no
/// room: what fills the heap is not a process the killer can take (the
/// kernel's own memory, a leak), and every further kill is a program lost
/// for nothing. `mmap` and `fork` fail with `ENOMEM` meanwhile, as Linux
/// fails them when its slab is gone; a fault for RAM still kills.
pub const HEAP_FUTILE_MS: u64 = 60_000;

/// Until when (milliseconds of `timer_now`) kills for the heap are held back.
static HEAP_FUTILE_UNTIL_MS: AtomicU64 = AtomicU64::new(0);

/// Whether a kill made for the kernel heap, with `before` bytes of room
/// then, gave it room: `after` is the room once its victims are gone.
/// Pure.
pub fn heap_kill_helped(before: usize, after: usize) -> bool {
    after >= before.saturating_add(HEAP_KILL_MIN_GAIN)
}

/// The kernel heap's room: what it can reach (`kmem::admit_heap`'s figure)
/// less what it uses. `None` when the heap's size is unknown.
fn heap_room() -> Option<usize> {
    let (used, total) = kernel_hal::mem::kernel_heap_usage_approx();
    if total == 0 {
        return None;
    }
    let reach = kernel_hal::mem::kernel_heap_limit().max(total);
    Some(reach.saturating_sub(used))
}

/// Whether kills for the heap are held back at `now_ms`, judging the last
/// one (whose victims are gone) if it was made for the heap.
fn heap_kills_futile(now_ms: u64) -> bool {
    if now_ms < HEAP_FUTILE_UNTIL_MS.load(Ordering::Relaxed) {
        return true;
    }
    let before = DYING.lock().heap_room_at_kill.take();
    let (Some(before), Some(after)) = (before, heap_room()) else {
        return false;
    };
    if heap_kill_helped(before, after) {
        return false;
    }
    HEAP_FUTILE_UNTIL_MS.store(now_ms + HEAP_FUTILE_MS, Ordering::Relaxed);
    zcore_drivers::klog_warn!(
        "[oom] kernel heap: the last kill gave it {} KiB of room ({} KiB now): what \
         fills it is not a process; no more kills for it for {} s, mmap/fork get ENOMEM\n{}",
        after.saturating_sub(before) / 1024,
        after / 1024,
        HEAP_FUTILE_MS / 1000,
        kernel_hal::mem::kernel_heap_brief(),
    );
    true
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

/// What a page fault that found no frame moves out to swap before it asks
/// the killer: Linux's `SWAP_CLUSTER_MAX` of 32 pages, times four for the
/// frames the fault and its neighbours are about to want.
const FAULT_SWAP_BYTES: usize = 128 * 4096;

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
    // Idle anonymous memory goes to swap before anyone dies, as Linux's
    // direct reclaim does before `out_of_memory`.
    let outs = zircon_object::vm::swap::swap_counts().0;
    let got = crate::swap_reclaim::reclaim(FAULT_SWAP_BYTES);
    if swap_moved(got, outs, zircon_object::vm::swap::swap_counts().0) {
        return FaultOom::Retry;
    }
    // And the pages of files nothing can reach any more: a memfd whose last
    // descriptor went with an earlier victim is RAM that victim never gave
    // back, and a kill now takes somebody else for it.
    if crate::fs::drop_unreachable_caches() > 0 {
        return FaultOom::Retry;
    }
    match locked_kill("page fault: out of memory", Need::Ram) {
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
    match locked_kill("kernel heap into its reserve", Need::Heap) {
        Some(outcome) => fault_oom_after(outcome),
        None => FaultOom::Retry,
    }
}

/// Whether memory went to swap while a fault reclaimed: its own `got`
/// bytes, or pages anyone moved out meanwhile (`outs` counted before and
/// after). The reclaim worker sweeping the same objects may take the very
/// pages the fault found idle; the fault's sweep then gives nothing though
/// frames were freed, and a kill then takes a process for a shortage that
/// was already being met.
fn swap_moved(got: usize, outs_before: u64, outs_after: u64) -> bool {
    got > 0 || outs_after > outs_before
}

/// The decision of [`pagefault_out_of_memory`] once the killer has run.
fn fault_oom_after(outcome: Kill) -> FaultOom {
    match outcome {
        Kill::Killed(_) | Kill::StillDying => FaultOom::Retry,
        Kill::Nobody => FaultOom::GiveUp,
    }
}

/// One line for the screen: the process holding the most kernel heap by
/// what it is charged (`crate::kmem`) and the one with the most mappings,
/// which cost heap no charge shows ([`MAPPING_HEAP_BYTES`] each). Printed
/// beside the refusals of a heap into its reserve.
pub fn heap_holders_brief() -> alloc::string::String {
    let mut by_kmem: Option<(usize, KoID, alloc::string::String)> = None;
    let mut by_maps: Option<(usize, KoID, alloc::string::String)> = None;
    for proc in census() {
        let Some(lp) = proc.try_linux() else { continue };
        let kmem = lp.kmem().charged();
        let maps = proc.vmar().map_count();
        if by_kmem.as_ref().is_none_or(|b| kmem > b.0) {
            by_kmem = Some((kmem, proc.id(), proc.name()));
        }
        if by_maps.as_ref().is_none_or(|b| maps > b.0) {
            by_maps = Some((maps, proc.id(), proc.name()));
        }
    }
    let mut s = alloc::string::String::new();
    if let (Some(k), Some(m)) = (by_kmem, by_maps) {
        s = alloc::format!(
            "  most kernel memory charged: pid {} ({}) {} KiB; most mappings: pid {} ({}) {}\n",
            k.1,
            k.2,
            k.0 / 1024,
            m.1,
            m.2,
            m.0,
        );
    }
    // The RM in the kernel: a CUDA, Vulkan or GL context costs it heap that
    // no process is charged for, so neither figure above shows it.
    #[cfg(target_arch = "x86_64")]
    {
        let rm = zcore_drivers::display::nvctl::rm_heap_bytes();
        if rm >= 1024 * 1024 {
            s.push_str(&alloc::format!(
                "  NVIDIA RM in the kernel holds {} MiB of it\n",
                rm / (1024 * 1024)
            ));
        }
    }
    s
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

fn select_and_kill(reason: &str, need: Need) -> Kill {
    let now = now_ms();
    let (ram_used, ram_total) = kernel_hal::mem::memory_usage();
    let ram_used = (ram_total != 0).then_some(ram_used);
    let mut live = census();
    if still_dying_at(live.iter().map(|p| p.id()), now, ram_used) {
        return Kill::StillDying;
    }
    if need == Need::Heap && heap_kills_futile(now) {
        return Kill::Nobody;
    }
    // A process signalled by the last kill and still here past its grace
    // (the victim or any of its group) is not picked again: it was
    // signalled, and what it holds is not coming back by killing it twice
    // (`MMF_OOM_SKIP`). Nor is a process that has exited (its memory is on
    // its way back), or one that is not a Linux process, which a `SIGKILL`
    // cannot reach and would hold every later kill back for its grace.
    let stuck = dying_pids();
    live.retain(|p| {
        !stuck.contains(&p.id())
            && p.try_linux().is_some()
            && !matches!(p.status(), Status::Exited(_))
    });
    drop(stuck);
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
    oom_kill_process(reason, need, &live, &victim, now, ram_used, total);
    Kill::Killed(victim)
}

/// `oom_kill_process()`: report and kill the chosen `victim` and its job.
/// Kept apart, under Linux's name, because it is where a kprobe on
/// `oom_kill_process` fires ([`crate::kprobe::OOM_KILL_PROCESS`]).
#[inline(never)]
fn oom_kill_process(
    reason: &str,
    need: Need,
    live: &[Arc<Process>],
    victim: &Victim,
    now: u64,
    ram_used: Option<usize>,
    total: usize,
) {
    crate::kprobe::OOM_KILL_PROCESS.hit();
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
    // Marked before any signal goes, and all of them: from the first
    // `SIGKILL` on, a fault of any of them is a fault of a process that is
    // dying, and the next kill waits until the last of them has left.
    let heap_room = match need {
        Need::Heap => heap_room(),
        Need::Ram => None,
    };
    mark_dying_at(
        signalled_by_kill(victim.pid, &job),
        now,
        ram_used,
        heap_room,
    );
    // Best effort: a process that has exited between the census and here is
    // one whose memory is already coming back, which is what was wanted.
    let _ = send_signal_to_process(victim.pid as usize, LinuxSignal::SIGKILL);
    for pid in job {
        let _ = send_signal_to_process(pid as usize, LinuxSignal::SIGKILL);
    }
}

/// Every pid one kill signals: the victim first, then its job.
fn signalled_by_kill(victim: KoID, job: &[KoID]) -> Vec<KoID> {
    let mut pids = Vec::with_capacity(job.len() + 1);
    pids.push(victim);
    pids.extend_from_slice(job);
    pids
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
///
/// And only a group of at least [`OOM_GROUP_MIN`] such members besides the
/// victim: the kill is for a program that has spread itself over many
/// processes. A few processes that share a group -- a test that forks a
/// child to fill memory and another to watch it, a pipeline -- are not that
/// program, and Linux, whose `memory.oom.group` is off by default, takes the
/// victim alone there (LTP `min_free_kbytes` waits for both of its children
/// and fails when the watcher is killed with the filler).
pub fn job_of(victim: KoID, members: impl IntoIterator<Item = JobMember>) -> Vec<KoID> {
    job_at_least(victim, members, OOM_GROUP_MIN)
}

/// Members of the victim's group besides it that make it a spread program,
/// whose group [`job_of`] kills.
pub const OOM_GROUP_MIN: usize = 8;

/// [`job_of`] with the least group it takes as `min`.
fn job_at_least(
    victim: KoID,
    members: impl IntoIterator<Item = JobMember>,
    min: usize,
) -> Vec<KoID> {
    let members: Vec<JobMember> = members.into_iter().collect();
    let own = |id: KoID, pid: KoID| if id == 0 { pid } else { id };
    let Some(group) = members
        .iter()
        .find(|m| m.pid == victim)
        .map(|m| own(m.pgid, m.pid))
    else {
        return Vec::new();
    };
    let job = members
        .iter()
        .filter(|m| m.pid != victim && m.killable)
        .filter(|m| own(m.pgid, m.pid) == group && own(m.sid, m.pid) != m.pid)
        .map(|m| m.pid)
        .collect::<Vec<_>>();
    if job.len() < min {
        return Vec::new();
    }
    job
}

#[cfg(test)]
#[path = "oom_kill_tests.rs"]
mod oom_kill_tests;
