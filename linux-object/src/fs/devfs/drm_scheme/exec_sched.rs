//! The nouveau `EXEC` as Linux runs it: the ioctl hands the job to a queue
//! and returns, and the job reaches the ring once its dependencies have
//! signaled (`drm_sched`: one entity per channel, a job per submit, its
//! `finished` fence in the caller's signal syncobjs at once).
//!
//! Before this, an `EXEC` that waited for another context's fence -- the
//! compositor releasing a client's buffer, every frame of a Vulkan or zink
//! client; since #3196 every wait on another channel -- held the caller in
//! the ioctl until the fence landed ([`DrmDev::exec_wait_sleep`]), and the
//! ACQUIREs left to the GPU were the only waits that did not. Now:
//!
//! - An `EXEC` whose waits have all landed, or whose waits the GPU takes
//!   all by itself, still goes to the driver from the ioctl, as before:
//!   nothing is held back, and errors are answered as before.
//! - Any other `EXEC` on a card whose driver is a process (`udrv-nvidia`)
//!   is kept as its message ([`ioctl::message_with`]) in the queue of its
//!   entity, the (DRM file, channel) it was sent on, and the ioctl answers
//!   0. Every signal the caller asked for is linked to the job's own fence
//!   (a kernel syncobj, [`syncobj::create_scheduled`]), so a wait on one
//!   waits for the job, a later `EXEC` waiting on it finds a fence there
//!   (`without_fence`), and `WAIT_AVAILABLE` / `LAST_SUBMITTED` see it
//!   submitted from the ioctl on, as Linux's scheduler fence is.
//! - Each entity with jobs has a task of the kernel's that runs them in
//!   order: it waits until every dependency has a fence, then for the
//!   ones the GPU cannot ACQUIRE ([`DrmScheme::exec_cpu_waits_message`]),
//!   and sends the job, whose fence the driver then attaches to the ring.
//!   A job behind another waits for it, as a GPFIFO runs in order.
//! - A dependency that has not landed after [`JOB_WAIT_US`] (the 10 s the
//!   ioctl waited before) or a job the driver refuses signals its fence
//!   with an error, as a failed job's does in Linux.
//!
//! The queue holds the DRM file, so a file closed with jobs queued closes
//! once they have run (`drm_sched_entity_flush`). `GEM_CPU_PREP` and a
//! dma-buf's `EXPORT_SYNC_FILE` first wait for the caller's queued jobs
//! ([`drain_pid`]): Linux has their fences in the buffers' reservations
//! from the ioctl on.
//!
//! `nvidia.exec_sched=off` turns it off without a rebuild: then every
//! `EXEC` waits in the ioctl as before.

use super::*;
use alloc::collections::{BTreeMap, VecDeque};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU8, AtomicUsize};
use zcore_drivers::scheme::drm_remote::{exec_msg, ioctl};
use zcore_drivers::scheme::syncobj::{self, WaitOutcome};
use zcore_drivers::scheme::DrmScheme;

/// On unless `nvidia.exec_sched=off`.
static ENABLED: AtomicBool = AtomicBool::new(true);

/// `nvidia.exec_sched=off` (zCore's `main`): every `EXEC` waits in its
/// ioctl, as before this queue.
pub fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::Relaxed);
}

pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// How long a queued job waits for its dependencies before its fence is
/// signaled with an error: what the ioctl waited before (`exec_wait_sleep`).
pub const JOB_WAIT_US: u64 = 10_000_000;

/// How long [`drain_pid`] waits at most: a job's wait, and a margin for
/// its trip to the driver.
const DRAIN_US: u64 = JOB_WAIT_US + 1_000_000;

/// One `EXEC` kept until its dependencies have signaled.
struct Job {
    /// The request as the driver takes it, its signals replaced by `fence`.
    msg: Vec<u8>,
    cmd: u32,
    waits: (Vec<u32>, Vec<u64>),
    /// The job's own fence, every signal of the caller's linked to it (and
    /// the job's one signal when the caller asked for none). `None` only in
    /// a test's job.
    fence: Option<u32>,
    pid: u64,
    queued_us: u64,
    /// [`JobState`], shared with [`Entity::active_state`] while the job
    /// runs, so [`release_pid`] can cancel it before it is sent.
    state: Arc<AtomicU8>,
    /// Its place on the channel ([`Entity::next_seq`]), taken when the
    /// ioctl decided to queue it, before the job was built.
    seq: u64,
}

/// Where a job is, for [`release_pid`] and [`run`] to agree on which of
/// them finishes it. Moved by compare-and-swap only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum JobState {
    /// Queued or waiting for its dependencies: not the driver's yet.
    Waiting = 0,
    /// [`run`] took it to the driver: whatever happens to the process now
    /// happens to a job it had submitted, as to an `EXEC` the ioctl sent.
    Sending = 1,
    /// Its process exited first: never sent, its fence failed.
    Cancelled = 2,
}

impl Job {
    /// [`run`]'s claim before the driver gets the job: `false` once its
    /// process has exited ([`release_pid`]), and then it must not be sent.
    fn claim_send(&self) -> bool {
        self.state
            .compare_exchange(
                JobState::Waiting as u8,
                JobState::Sending as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    fn cancelled(&self) -> bool {
        self.state.load(Ordering::Acquire) == JobState::Cancelled as u8
    }
}

/// A fresh job's [`Job::state`].
fn waiting() -> Arc<AtomicU8> {
    Arc::new(AtomicU8::new(JobState::Waiting as u8))
}

/// A channel's queue (`drm_sched_entity`).
///
/// It is keyed by (DRM file, channel), and a file is shared across `fork()`
/// (or `SCM_RIGHTS`), so jobs of several processes can sit in one entity:
/// which process a job is for is the job's own [`Job::pid`], never the
/// entity's. [`has_jobs`] once compared a single pid fixed by whoever made
/// the entity, and a `GEM_CPU_PREP` or `EXPORT_SYNC_FILE` of the other
/// process did not wait for its own queued work.
struct Entity {
    /// The process of the job [`entity_task`] took out of [`Self::jobs`]
    /// and is running now, until it has reached the driver: popped, it is
    /// no longer in the queue, but it has not been sent either.
    active_pid: Option<u64>,
    /// That job's fence ([`Job::fence`]), for [`job_fences_of`]: it is on
    /// no ring until the job has reached the driver either.
    active_fence: Option<u32>,
    /// That job's [`Job::state`].
    active_state: Option<Arc<AtomicU8>>,
    /// In [`Job::seq`] order.
    jobs: VecDeque<Job>,
    /// The places taken by ioctls that decided to queue a job and are still
    /// building it ([`Reservation`]): a job behind one of them waits for it,
    /// whichever is pushed first.
    pending: Vec<u64>,
    /// The next place on the channel.
    next_seq: u64,
    /// `EXEC`s sent straight from the ioctl ([`ExecPath::Now`]) that have
    /// not reached the driver yet ([`NowTicket`]). Taken only on an idle
    /// channel, so every job queued while one is out was decided after it,
    /// and waits for it before it is sent ([`wait_for_now_sends`]).
    now_inflight: usize,
    /// Whether [`entity_task`] runs for it.
    task_running: bool,
    driver: Arc<dyn DrmScheme>,
    /// Held while jobs are queued: the file closes behind them.
    _file: Arc<drm::DrmFileState>,
}

impl Entity {
    fn new(driver: Arc<dyn DrmScheme>, file: Arc<drm::DrmFileState>) -> Entity {
        Entity {
            active_pid: None,
            active_fence: None,
            active_state: None,
            jobs: VecDeque::new(),
            pending: Vec::new(),
            next_seq: 0,
            now_inflight: 0,
            task_running: false,
            driver,
            _file: file,
        }
    }

    /// Nothing on the channel: no job queued, running, being built or being
    /// sent from an ioctl. Only then may an `EXEC` skip the queue.
    fn idle(&self) -> bool {
        self.jobs.is_empty()
            && self.active_pid.is_none()
            && self.pending.is_empty()
            && self.now_inflight == 0
    }

    /// Whether nothing keeps the entry: idle, and no task of its own.
    fn unused(&self) -> bool {
        self.idle() && !self.task_running
    }

    fn take_seq(&mut self) -> u64 {
        let seq = self.next_seq;
        self.next_seq += 1;
        seq
    }

    /// Put `job` at its place. Returns whether a task has to be spawned.
    fn insert(&mut self, job: Job) -> bool {
        let at = self.jobs.partition_point(|j| j.seq < job.seq);
        self.jobs.insert(at, job);
        MAX_DEPTH.fetch_max(self.jobs.len() as u64, Ordering::Relaxed);
        let spawn = !self.task_running;
        self.task_running = true;
        spawn
    }
}

/// What an `EXEC` on a served card does, decided in ONE take of
/// [`ENTITIES`] for its (DRM file, channel) ([`decide`]). The look at the
/// channel and the choice used to be two: an `EXEC` that found the channel
/// empty and went straight to the driver could overtake one that had found
/// it empty a moment earlier and was about to queue -- two threads of a
/// process, or two processes sharing the file after a `fork()`.
enum Decision {
    /// Straight to the driver, holding the channel's ticket until it is
    /// there.
    Now(NowTicket),
    /// Queued, at the place this holds until the job is pushed.
    Queue(Reservation),
}

/// [`Decision::Now`]'s hold on the channel: dropped once the `EXEC` went
/// through the driver (or failed), which lets the jobs queued behind it go.
#[derive(Debug)]
pub struct NowTicket {
    key: (usize, u32),
}

impl Drop for NowTicket {
    fn drop(&mut self) {
        let mut entities = ENTITIES.lock();
        if let Some(e) = entities.get_mut(&self.key) {
            e.now_inflight = e.now_inflight.saturating_sub(1);
            if e.unused() {
                entities.remove(&self.key);
            }
        }
    }
}

/// [`Decision::Queue`]'s place on the channel, until the job is pushed;
/// given back if the ioctl refuses the job instead, so that nothing behind
/// it waits for a job that never comes.
struct Reservation {
    key: (usize, u32),
    seq: u64,
    pushed: bool,
}

impl Reservation {
    /// The job takes the place. Spawns the entity's task if none runs.
    fn push(mut self, mut job: Job) {
        job.seq = self.seq;
        let spawn = {
            let mut entities = ENTITIES.lock();
            let e = entities
                .get_mut(&self.key)
                .expect("a reservation keeps its entity");
            e.pending.retain(|&s| s != self.seq);
            IN_QUEUE.fetch_add(1, Ordering::Relaxed);
            e.insert(job)
        };
        self.pushed = true;
        QUEUED.fetch_add(1, Ordering::Relaxed);
        if spawn {
            kernel_hal::thread::spawn(entity_task(self.key));
        }
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if self.pushed {
            return;
        }
        let mut entities = ENTITIES.lock();
        if let Some(e) = entities.get_mut(&self.key) {
            e.pending.retain(|&s| s != self.seq);
            if e.unused() {
                entities.remove(&self.key);
            }
        }
    }
}

/// [`Decision`] for an `EXEC` on channel `key`, `now_ok` when nothing it
/// waits for is left for the CPU. Straight to the driver only on an idle
/// channel ([`Entity::idle`]); anything else queues behind what is there.
fn decide(
    key: (usize, u32),
    now_ok: bool,
    driver: &Arc<dyn DrmScheme>,
    file: &Arc<drm::DrmFileState>,
) -> Decision {
    let mut entities = ENTITIES.lock();
    let e = entities
        .entry(key)
        .or_insert_with(|| Entity::new(driver.clone(), file.clone()));
    if now_ok && e.idle() {
        e.now_inflight += 1;
        Decision::Now(NowTicket { key })
    } else {
        let seq = e.take_seq();
        e.pending.push(seq);
        Decision::Queue(Reservation {
            key,
            seq,
            pushed: false,
        })
    }
}

/// Wait, before job of channel `key` is sent, for the `EXEC`s that went
/// straight from the ioctl ahead of it to reach the driver: they were
/// decided first ([`Entity::now_inflight`]). Returns `false` if the job's
/// process exits meanwhile.
async fn wait_for_now_sends(key: (usize, u32), job: &Job) -> bool {
    loop {
        if job.cancelled() {
            return false;
        }
        let out = ENTITIES.lock().get(&key).map_or(0, |e| e.now_inflight);
        if out == 0 {
            return true;
        }
        kernel_hal::thread::yield_now().await;
    }
}

/// The entities with work, by (DRM file, channel). One is here from its
/// first queued job until its task finds the queue empty, the job it is
/// running included, so that an `EXEC` sent meanwhile queues behind it.
static ENTITIES: Mutex<BTreeMap<(usize, u32), Entity>> = Mutex::new(BTreeMap::new());

/// Jobs queued and not yet sent: the cheap look of [`drain_pid`].
static IN_QUEUE: AtomicUsize = AtomicUsize::new(0);

static QUEUED: AtomicU64 = AtomicU64::new(0);
static SENT: AtomicU64 = AtomicU64::new(0);
static FAILED: AtomicU64 = AtomicU64::new(0);
static TIMED_OUT: AtomicU64 = AtomicU64::new(0);
static CANCELLED: AtomicU64 = AtomicU64::new(0);
static MAX_DEPTH: AtomicU64 = AtomicU64::new(0);
static MAX_HELD_US: AtomicU64 = AtomicU64::new(0);
static HELD_US: AtomicU64 = AtomicU64::new(0);

/// dmesg lines for failed or timed-out jobs at most.
const MAX_REPORTS: u64 = 8;

fn now_us() -> u64 {
    kernel_hal::timer::timer_now().as_micros() as u64
}

/// The `/proc/gpudbg` line.
pub fn stats_line() -> alloc::string::String {
    let sent = SENT.load(Ordering::Relaxed);
    alloc::format!(
        "[gpudbg]  exec queue (drm_sched): {} -- queued={} sent={} failed={} \
         timed-out={} cancelled-on-exit={} waiting-now={} max-depth={} held avg={} us max={} us",
        if enabled() {
            "on"
        } else {
            "off (nvidia.exec_sched=off: EXEC waits in the ioctl)"
        },
        QUEUED.load(Ordering::Relaxed),
        sent,
        FAILED.load(Ordering::Relaxed),
        TIMED_OUT.load(Ordering::Relaxed),
        CANCELLED.load(Ordering::Relaxed),
        IN_QUEUE.load(Ordering::Relaxed),
        MAX_DEPTH.load(Ordering::Relaxed),
        HELD_US.load(Ordering::Relaxed) / sent.max(1),
        MAX_HELD_US.load(Ordering::Relaxed),
    )
}

/// Whether every one of `handles` has reached its point (`all`) or carries
/// a fence for it (`available`): the probe, without waiting.
fn ready(
    handles: &[u32],
    points: &[u64],
    available: bool,
) -> Option<core::result::Result<u32, WaitOutcome>> {
    if available {
        syncobj::wait_available_ready(handles, Some(points), true, u64::MAX)
    } else {
        syncobj::wait_ready(handles, Some(points), true, u64::MAX)
    }
}

/// Wait, asleep, for [`ready`] until `deadline_us`: `Ok` once it is (or a
/// handle is gone, which the driver answers), `Err` past the deadline.
///
/// `Err` as well, at once, for a job whose process has exited meanwhile
/// ([`release_pid`]): what it waits for no longer matters.
async fn wait_for(
    job: &Job,
    handles: &[u32],
    points: &[u64],
    available: bool,
    deadline_us: u64,
) -> bool {
    use zcore_drivers::scheme::syncobj::{fence_poll_step_at, PollStep};
    let start = now_us();
    let mut probes = 0u32;
    loop {
        if job.cancelled() {
            return false;
        }
        match ready(handles, points, available) {
            Some(Ok(_)) | Some(Err(WaitOutcome::Invalid)) => return true,
            _ => {}
        }
        let now = now_us();
        if now >= deadline_us {
            return false;
        }
        match fence_poll_step_at(probes, now - start) {
            PollStep::Yield => kernel_hal::thread::yield_now().await,
            PollStep::Sleep { us } => {
                let Some(wake) = next_poll_wake(
                    Duration::from_micros(now),
                    Duration::from_micros(deadline_us),
                    Duration::from_micros(us),
                ) else {
                    return false;
                };
                kernel_hal::thread::sleep_until(wake).await;
            }
        }
        probes = probes.saturating_add(1);
    }
}

/// The job could not be sent: its fence (and every signal linked to it)
/// is signaled with an error.
fn fail(job: &Job, why: core::fmt::Arguments) {
    if let Some(fence) = job.fence {
        syncobj::fail_point(fence, 1, true);
    }
    let n = FAILED.fetch_add(1, Ordering::Relaxed);
    if n < MAX_REPORTS {
        kernel_hal::klog_warn!(
            "[exec-sched] pid={}: queued EXEC not sent ({}); its signals carry an error{}",
            job.pid,
            why,
            if n + 1 == MAX_REPORTS {
                " -- further failures will not be reported"
            } else {
                ""
            }
        );
    }
}

/// Run one job: wait for its dependencies, then send it.
async fn run(key: (usize, u32), driver: &Arc<dyn DrmScheme>, job: &Job) {
    let start = now_us();
    let deadline = start + JOB_WAIT_US;
    let (handles, points) = (&job.waits.0, &job.waits.1);
    if !handles.is_empty() {
        // Every dependency submitted first: a wait-before-signal on a point
        // nobody has submitted yet. (A job still queued elsewhere counts as
        // submitted, its fence a scheduler fence; the driver's split below
        // finds no hardware fence behind it and waits for it on the CPU, as
        // `drm_sched` waits for another scheduler's finished fence.)
        if !wait_for(job, handles, points, true, deadline).await {
            if job.cancelled() {
                fail(job, format_args!("its process exited first"));
                return;
            }
            TIMED_OUT.fetch_add(1, Ordering::Relaxed);
            fail(
                job,
                format_args!(
                    "a dependency had no fence after {} us: {}",
                    JOB_WAIT_US,
                    syncobj::describe(handles, Some(points))
                ),
            );
            return;
        }
        // Then the ones the GPU cannot take as an ACQUIRE, on the CPU: the
        // driver's split, as the ioctl's pre-wait asked it.
        if !matches!(ready(handles, points, false), Some(Ok(_))) {
            if let Some((cpu_h, cpu_p)) = driver.exec_cpu_waits_message(&job.msg, job.pid) {
                if !cpu_h.is_empty() && !wait_for(job, &cpu_h, &cpu_p, false, deadline).await {
                    if job.cancelled() {
                        fail(job, format_args!("its process exited first"));
                        return;
                    }
                    TIMED_OUT.fetch_add(1, Ordering::Relaxed);
                    fail(
                        job,
                        format_args!(
                            "{} CPU wait(s) unsignaled after {} us: {}",
                            cpu_h.len(),
                            JOB_WAIT_US,
                            syncobj::describe(&cpu_h, Some(&cpu_p))
                        ),
                    );
                    return;
                }
                if !cpu_h.is_empty() && syncobj::reached_by_timeout(&cpu_h, Some(&cpu_p)) {
                    fail(
                        job,
                        format_args!(
                            "a dependency was reached by a timed-out fence: {}",
                            syncobj::describe(&cpu_h, Some(&cpu_p))
                        ),
                    );
                    return;
                }
            }
        }
    }
    // The EXECs that went straight to the driver before this job was
    // queued go first: they were decided first.
    if !wait_for_now_sends(key, job).await {
        fail(job, format_args!("its process exited first"));
        return;
    }
    // The last word on it: once claimed, the job is the driver's, as an
    // `EXEC` the ioctl sent is; a job whose process exited first is never
    // sent (its context is gone, and the pid may be someone else's soon).
    if !job.claim_send() {
        fail(job, format_args!("its process exited first"));
        return;
    }
    match driver.ioctl_message(job.cmd, &job.msg, job.pid) {
        Ok(_) => {
            SENT.fetch_add(1, Ordering::Relaxed);
            let held = now_us().saturating_sub(job.queued_us);
            HELD_US.fetch_add(held, Ordering::Relaxed);
            MAX_HELD_US.fetch_max(held, Ordering::Relaxed);
        }
        Err(errno) => fail(job, format_args!("the driver answered errno {}", errno)),
    }
}

/// The next job of entity `key`, now its running one ([`Entity::active_pid`]),
/// or `None` once the queue is empty (the entity is then gone).
#[cfg(test)]
fn take_next(key: (usize, u32)) -> Option<(Job, Arc<dyn DrmScheme>)> {
    match next_of(key) {
        Next::Job(job, driver) => Some((job, driver)),
        Next::Blocked | Next::Done => None,
    }
}

/// What entity `key`'s task finds.
enum Next {
    /// Its next job, now its running one.
    Job(Job, Arc<dyn DrmScheme>),
    /// A job is queued, but a place ahead of it is still being built
    /// ([`Entity::pending`]): wait for that one.
    Blocked,
    /// Nothing queued: the task ends (an `EXEC` queued later starts one).
    Done,
}

fn next_of(key: (usize, u32)) -> Next {
    let mut entities = ENTITIES.lock();
    let Some(entity) = entities.get_mut(&key) else {
        return Next::Done;
    };
    entity.active_pid = None;
    entity.active_fence = None;
    entity.active_state = None;
    let first_pending = entity.pending.iter().copied().min();
    match entity.jobs.front() {
        Some(front) if first_pending.is_some_and(|p| p < front.seq) => Next::Blocked,
        Some(_) => {
            let job = entity.jobs.pop_front().expect("a front");
            // Under the same lock as the pop: a `drain_pid` (or an export,
            // `job_fences_of`) never sees the job in neither place.
            entity.active_pid = Some(job.pid);
            entity.active_fence = job.fence;
            entity.active_state = Some(job.state.clone());
            Next::Job(job, entity.driver.clone())
        }
        None => {
            entity.task_running = false;
            if entity.unused() {
                entities.remove(&key);
            }
            Next::Done
        }
    }
}

/// The task of entity `key`: its jobs in order, until the queue is empty.
async fn entity_task(key: (usize, u32)) {
    loop {
        let (job, driver) = match next_of(key) {
            Next::Job(job, driver) => (job, driver),
            Next::Blocked => {
                // The place ahead is being built in an ioctl, with no wait
                // in it: a moment.
                kernel_hal::thread::yield_now().await;
                continue;
            }
            Next::Done => return,
        };
        run(key, &driver, &job).await;
        finish_active(key);
        IN_QUEUE.fetch_sub(1, Ordering::Relaxed);
        // The job's fence goes with the job: once the driver attached its
        // hardware fence, the table keeps it as long as a signal linked to
        // it still waits (an orphan), as it does a destroyed source.
        if let Some(fence) = job.fence {
            // Resolved first, so a signal linked to a fence that failed
            // takes its error before the fence goes.
            let _ = syncobj::query(fence);
            syncobj::destroy(fence);
        }
    }
}

/// The job entity `key` was running has reached the driver (or failed):
/// it no longer holds a [`drain_pid`] of its process.
fn finish_active(key: (usize, u32)) {
    if let Some(entity) = ENTITIES.lock().get_mut(&key) {
        entity.active_pid = None;
        entity.active_fence = None;
        entity.active_state = None;
    }
}

/// Fences of queued jobs ([`job_fences_of`]), each with a reference that
/// goes when this does: whatever links to them (a `sync_file`'s merge)
/// keeps what it still waits for, by the table's orphan rule.
pub struct JobFences(Vec<u32>);

impl JobFences {
    /// As `(syncobj, point)` dependencies: point 1, the job's end. A job's
    /// fence is a WRITE (nouveau's `EXEC` adds it with
    /// `DMA_RESV_USAGE_WRITE`), so a reader and a writer both wait for it.
    pub fn deps(&self) -> impl Iterator<Item = (u32, u64)> + '_ {
        self.0.iter().map(|&f| (f, 1))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether every job has finished on the GPU (or failed: an error is
    /// the waiter's to read off the fence, not a reason to wait on).
    pub fn all_done(&self) -> bool {
        let _ = syncobj::poll_pending();
        self.0
            .iter()
            .all(|&f| syncobj::query(f).is_none_or(|p| p >= 1))
    }
}

impl Drop for JobFences {
    fn drop(&mut self) {
        for &f in &self.0 {
            syncobj::destroy(f);
        }
    }
}

/// The fences of the jobs of processes `pids` the queue still holds, the
/// one an entity is running included: GPU work that is on no ring yet, so
/// no ring probe (`DrmScheme::queued_fences`) stands for it, and that
/// `DMA_BUF_IOCTL_EXPORT_SYNC_FILE` of a buffer those processes map has to
/// wait for all the same. In Linux the job's scheduler fence goes on the
/// reservation of every external object of the VM when the job is armed,
/// in the ioctl (`nouveau_exec_job_armed_submit`), not when it reaches the
/// ring.
///
/// Each fence comes with a reference of the caller's ([`syncobj::add_ref`],
/// taken under the queue's lock, before the job's task can let it go):
/// the caller links what it needs to it, then lets it go ([`JobFences`]).
pub fn job_fences_of(pids: &[u64]) -> JobFences {
    JobFences(job_fences_raw(pids))
}

/// [`job_fences_of`] the processes `pids` names, asked only when the queue
/// holds anything at all: naming them is a trip to the driver, on every
/// `CPU_PREP`, present and export, and the queue is empty nearly always
/// (and always with `nvidia.exec_sched=off`).
pub fn job_fences_with(pids: impl FnOnce() -> Vec<u64>) -> JobFences {
    if IN_QUEUE.load(Ordering::Relaxed) == 0 {
        return JobFences(Vec::new());
    }
    job_fences_of(&pids())
}

/// [`job_fences_of`] without the guard.
fn job_fences_raw(pids: &[u64]) -> Vec<u32> {
    if pids.is_empty() || IN_QUEUE.load(Ordering::Relaxed) == 0 {
        return Vec::new();
    }
    let entities = ENTITIES.lock();
    let mut out = Vec::new();
    for e in entities.values() {
        let active = e
            .active_pid
            .filter(|p| pids.contains(p))
            .and(e.active_fence);
        let queued = e
            .jobs
            .iter()
            .filter(|j| pids.contains(&j.pid))
            .filter_map(|j| j.fence);
        for fence in active.into_iter().chain(queued) {
            if syncobj::add_ref(fence) {
                out.push(fence);
            }
        }
    }
    out
}

/// Whether `entity` holds a job of process `pid`: running, or queued.
fn entity_has_pid(entity: &Entity, pid: u64) -> bool {
    entity.active_pid == Some(pid) || entity.jobs.iter().any(|j| j.pid == pid)
}

/// Whether process `pid` has jobs queued or running, in any entity: jobs
/// are counted per job, since one entity can hold several processes'.
fn has_jobs(pid: u64) -> bool {
    IN_QUEUE.load(Ordering::Relaxed) != 0
        && ENTITIES.lock().values().any(|e| entity_has_pid(e, pid))
}

/// Wait until process `pid`'s queued `EXEC`s have reached the driver (at
/// most [`DRAIN_US`]): for the ioctls that ask what work a buffer still
/// has, which only the driver knows of, and only once it has the job.
pub async fn drain_pid(pid: u64) {
    if !has_jobs(pid) {
        return;
    }
    let deadline = now_us() + DRAIN_US;
    while has_jobs(pid) && now_us() < deadline {
        kernel_hal::thread::sleep_until(Duration::from_micros(now_us() + 500)).await;
    }
}

/// Process `pid` is gone (`drm::release_process`, ahead of the drivers'
/// `nouveau_release_process`): none of its jobs still in the queue reaches
/// the driver. Linux kills an entity's queued jobs when its file goes
/// (`drm_sched_entity_kill`): their fences signal with an error, and the
/// jobs already pushed to the ring run out. Here the same, by process: the
/// GPU context the job's channel lives in is the process's, torn down right
/// after this, and the pid may be handed to a new process. A DRM file
/// `fork()` shared stays open in the heir, but the heir has a context of
/// its own: a job built for the dead one's channel and VM is not the
/// heir's to run, so its jobs are cancelled the same way.
///
/// Queued jobs go now: their fence fails (its signals see the error), and
/// the fence and the count go with them. The job an entity's task is
/// running is cancelled where it stands: its task sees it at the next look
/// at its dependencies, or at the latest before the send, and finishes it
/// the same way, so nothing is finished twice. A job already being sent is
/// left to the driver, as a submitted job is. Jobs of other processes in
/// the same entity are not touched. Returns how many were cancelled.
pub fn release_pid(pid: u64) -> usize {
    if pid == 0 || IN_QUEUE.load(Ordering::Relaxed) == 0 {
        return 0;
    }
    let (gone, active) = {
        let mut entities = ENTITIES.lock();
        let mut gone = Vec::new();
        let mut active = 0usize;
        for e in entities.values_mut() {
            let (mine, rest): (VecDeque<Job>, VecDeque<Job>) =
                e.jobs.drain(..).partition(|j| j.pid == pid);
            e.jobs = rest;
            gone.extend(mine);
            if e.active_pid == Some(pid) {
                if let Some(state) = &e.active_state {
                    if state
                        .compare_exchange(
                            JobState::Waiting as u8,
                            JobState::Cancelled as u8,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
                        active += 1;
                    }
                }
            }
        }
        (gone, active)
    };
    // Outside the lock: failing a fence resolves and wakes its waiters.
    for job in &gone {
        job.state
            .store(JobState::Cancelled as u8, Ordering::Release);
        fail(job, format_args!("its process exited first"));
        IN_QUEUE.fetch_sub(1, Ordering::Relaxed);
        if let Some(fence) = job.fence {
            let _ = syncobj::query(fence);
            syncobj::destroy(fence);
        }
    }
    let n = gone.len() + active;
    if n > 0 {
        CANCELLED.fetch_add(n as u64, Ordering::Relaxed);
        kernel_hal::klog_info!(
            "[exec-sched] pid={} exited: {} queued EXEC(s) cancelled ({} running), \
             their signals carry an error",
            pid,
            n,
            active
        );
    }
    n
}

/// [`drain_pid`] for the calling process.
pub async fn drain_current() {
    drain_pid(drm::current_pid()).await
}

/// Where [`DrmDev::exec_queue`] sends an `EXEC`.
#[derive(Debug)]
pub enum ExecPath {
    /// Queued: the ioctl answers 0.
    Queued,
    /// To the driver from the ioctl, with nothing to wait for on the CPU
    /// (asked already: no second trip to the driver). The ticket is the
    /// channel's ([`NowTicket`]): hold it until the driver has the `EXEC`,
    /// so a job queued meanwhile waits for it. `None` for the health probe,
    /// which pushes nothing.
    Now(Option<NowTicket>),
    /// To the driver from the ioctl as before this queue, its pre-wait
    /// first ([`DrmDev::exec_wait_sleep`]).
    AsBefore,
}

impl DrmDev {
    /// Queue nouveau `EXEC` `cmd` at `data` instead of waiting for its
    /// dependencies in the ioctl ([`ExecPath`]).
    pub fn exec_queue(&self, cmd: u32, data: usize) -> ExecPath {
        self.exec_queue_inner(cmd, data)
            .unwrap_or(ExecPath::AsBefore)
    }

    /// [`Self::exec_queue`]; `None` is [`ExecPath::AsBefore`].
    fn exec_queue_inner(&self, cmd: u32, data: usize) -> Option<ExecPath> {
        if !enabled()
            || !zcore_drivers::display::nouveau_uapi_enabled()
            || !zcore_drivers::display::is_exec_ioctl(cmd)
            || drm::console_bringup_unfinished()
        {
            return None;
        }
        let driver = self.driver()?;
        if !driver.takes_ioctl_messages() {
            return None;
        }
        if ucheck(data, zcore_drivers::display::EXEC_REQUEST_BYTES).is_err() {
            return None;
        }
        let file = self.file_owner();
        let read = |addr: usize, len: usize| {
            kernel_hal::user::UserInPtr::<u8>::from(addr)
                .read_array(len)
                .map_err(|_| ioctl::EFAULT)
        };
        let (msg, _) = ioctl::message_with(read, cmd, data, file).ok()?;
        let exec = exec_msg::parse(&msg)?;
        // The driver's own caps (64 pushes, 256 waits or signals): refused
        // from the ioctl, never queued.
        if exec.push_count > 64 || exec.waits.len() > 256 || exec.sigs.len() > 256 {
            return None;
        }
        let pid = drm::current_pid();
        let key = (file, exec.channel);
        let (handles, points) = exec.wait_lists();
        // What the driver refuses before anything happens (another file's
        // handle, a wait with no fence) it answers from the ioctl, queue or
        // not: a refused job pushes nothing, so it overtakes nobody.
        if syncobj::first_unusable_by(
            pid,
            handles
                .iter()
                .chain(exec.sigs.iter().map(|s| &s.handle))
                .copied(),
        )
        .is_some()
            || syncobj::without_fence(&handles, Some(&points)).is_some()
        {
            return None;
        }
        // The channel health probe pushes nothing and signals nothing: it
        // holds no place, as it did not before.
        if exec.push_count == 0 && exec.waits.is_empty() && exec.sigs.is_empty() {
            return Some(ExecPath::Now(None));
        }
        // Whether this EXEC has nothing left for the CPU to wait for: asked
        // (of the driver too) only when the channel looks idle, outside the
        // lock. The decision itself is taken under it ([`decide`]), and a
        // channel that stopped being idle meanwhile queues the job.
        let looks_idle = ENTITIES.lock().get(&key).is_none_or(|e| e.idle());
        let now_ok = looks_idle
            && (handles.is_empty()
                || matches!(ready(&handles, &points, false), Some(Ok(_)))
                || match driver.exec_cpu_waits_message(&msg, pid) {
                    None => return None,
                    Some((cpu_h, cpu_p)) => {
                        cpu_h.is_empty() || matches!(ready(&cpu_h, &cpu_p, false), Some(Ok(_)))
                    }
                });
        let reservation = match decide(key, now_ok, &driver, &self.file) {
            Decision::Now(ticket) => return Some(ExecPath::Now(Some(ticket))),
            Decision::Queue(r) => r,
        };
        // The job's fence, in the caller's signals now; a job with none
        // gets it as its one signal (`exec_msg::with_one_sig`), so that a
        // buffer wait of another process finds the job (`job_fences_of`).
        //
        // Nothing is linked to the fence until every step that can refuse
        // has passed: the message first, then ALL the signals in one take
        // of the table (`syncobj::transfer_all`). One at a time, a signal
        // refused after others were installed (its syncobj destroyed by
        // another thread since the check above) left those linked to the
        // fence, and the `destroy` below resolved them as reached: a job
        // never run, its signals done.
        let (msg, fence) = {
            let fence = syncobj::create_scheduled(pid);
            let Some(m) = exec_msg::with_one_sig(&msg, fence) else {
                syncobj::destroy(fence);
                return None;
            };
            let dsts: Vec<(u32, u64)> = exec
                .sigs
                .iter()
                .map(|s| (s.handle, if s.timeline { s.point } else { 0 }))
                .collect();
            if !syncobj::transfer_all(&dsts, fence, 1) {
                // Nothing links to it: it goes, and nothing moves.
                syncobj::destroy(fence);
                return None;
            }
            (m, Some(fence))
        };
        let job = Job {
            msg,
            cmd,
            waits: (handles, points),
            fence,
            pid,
            queued_us: now_us(),
            state: waiting(),
            seq: 0,
        };
        reservation.push(job);
        Some(ExecPath::Queued)
    }
}

#[cfg(test)]
mod drain_tests;

/// A queue the tests of other modules fill by hand, as `exec_queue_inner`
/// and `entity_task` would, with a real job fence each.
#[cfg(test)]
pub(crate) mod test_queue;

#[cfg(test)]
mod exit_tests;

#[cfg(test)]
mod order_tests;
