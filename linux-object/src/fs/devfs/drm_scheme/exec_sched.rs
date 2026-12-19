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
use core::sync::atomic::AtomicUsize;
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
    /// The job's own fence, every signal of the caller's linked to it;
    /// `None` for a job that signals nothing.
    fence: Option<u32>,
    pid: u64,
    queued_us: u64,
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
    jobs: VecDeque<Job>,
    driver: Arc<dyn DrmScheme>,
    /// Held while jobs are queued: the file closes behind them.
    _file: Arc<drm::DrmFileState>,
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
         timed-out={} waiting-now={} max-depth={} held avg={} us max={} us",
        if enabled() {
            "on"
        } else {
            "off (nvidia.exec_sched=off: EXEC waits in the ioctl)"
        },
        QUEUED.load(Ordering::Relaxed),
        sent,
        FAILED.load(Ordering::Relaxed),
        TIMED_OUT.load(Ordering::Relaxed),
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
async fn wait_for(handles: &[u32], points: &[u64], available: bool, deadline_us: u64) -> bool {
    use zcore_drivers::scheme::syncobj::{fence_poll_step_at, PollStep};
    let start = now_us();
    let mut probes = 0u32;
    loop {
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
async fn run(driver: &Arc<dyn DrmScheme>, job: &Job) {
    let start = now_us();
    let deadline = start + JOB_WAIT_US;
    let (handles, points) = (&job.waits.0, &job.waits.1);
    if !handles.is_empty() {
        // Every dependency submitted first: a wait-before-signal on a point
        // nobody has submitted yet. (A job still queued elsewhere counts as
        // submitted, its fence a scheduler fence; the driver's split below
        // finds no hardware fence behind it and waits for it on the CPU, as
        // `drm_sched` waits for another scheduler's finished fence.)
        if !wait_for(handles, points, true, deadline).await {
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
                if !cpu_h.is_empty() && !wait_for(&cpu_h, &cpu_p, false, deadline).await {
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
fn take_next(key: (usize, u32)) -> Option<(Job, Arc<dyn DrmScheme>)> {
    let mut entities = ENTITIES.lock();
    let entity = entities.get_mut(&key)?;
    entity.active_pid = None;
    match entity.jobs.pop_front() {
        Some(job) => {
            // Under the same lock as the pop: a `drain_pid` never sees the
            // job in neither place.
            entity.active_pid = Some(job.pid);
            Some((job, entity.driver.clone()))
        }
        None => {
            entities.remove(&key);
            None
        }
    }
}

/// The task of entity `key`: its jobs in order, until the queue is empty.
async fn entity_task(key: (usize, u32)) {
    loop {
        let Some((job, driver)) = take_next(key) else {
            return;
        };
        run(&driver, &job).await;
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
    }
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

/// [`drain_pid`] for the calling process.
pub async fn drain_current() {
    drain_pid(drm::current_pid()).await
}

/// Where [`DrmDev::exec_queue`] sends an `EXEC`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecPath {
    /// Queued: the ioctl answers 0.
    Queued,
    /// To the driver from the ioctl, with nothing to wait for on the CPU
    /// (asked already: no second trip to the driver).
    Now,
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
        let behind = ENTITIES.lock().contains_key(&key);
        if !behind {
            // Nothing queued on the channel: straight to the driver when
            // nothing is to wait for on the CPU.
            if handles.is_empty() || matches!(ready(&handles, &points, false), Some(Ok(_))) {
                return Some(ExecPath::Now);
            }
            match driver.exec_cpu_waits_message(&msg, pid) {
                None => return None,
                Some((cpu_h, cpu_p)) => {
                    if cpu_h.is_empty() || matches!(ready(&cpu_h, &cpu_p, false), Some(Ok(_))) {
                        return Some(ExecPath::Now);
                    }
                }
            }
        } else if exec.push_count == 0 && exec.waits.is_empty() && exec.sigs.is_empty() {
            // The channel health probe: pushes nothing, signals nothing.
            return Some(ExecPath::Now);
        }
        // The job's fence, in the caller's signals now.
        let (msg, fence) = if exec.sigs.is_empty() {
            (msg, None)
        } else {
            let fence = syncobj::create_scheduled(pid);
            for s in &exec.sigs {
                let dst_point = if s.timeline { s.point } else { 0 };
                if !syncobj::transfer(s.handle, dst_point, fence, 1) {
                    syncobj::destroy(fence);
                    return None;
                }
            }
            match exec_msg::with_one_sig(&msg, fence) {
                Some(m) => (m, Some(fence)),
                None => {
                    syncobj::destroy(fence);
                    return None;
                }
            }
        };
        let job = Job {
            msg,
            cmd,
            waits: (handles, points),
            fence,
            pid,
            queued_us: now_us(),
        };
        let spawn = {
            let mut entities = ENTITIES.lock();
            let spawn = !entities.contains_key(&key);
            let entity = entities.entry(key).or_insert_with(|| Entity {
                active_pid: None,
                jobs: VecDeque::new(),
                driver,
                _file: self.file.clone(),
            });
            entity.jobs.push_back(job);
            MAX_DEPTH.fetch_max(entity.jobs.len() as u64, Ordering::Relaxed);
            IN_QUEUE.fetch_add(1, Ordering::Relaxed);
            spawn
        };
        QUEUED.fetch_add(1, Ordering::Relaxed);
        if spawn {
            kernel_hal::thread::spawn(entity_task(key));
        }
        Some(ExecPath::Queued)
    }
}

#[cfg(test)]
mod drain_tests;
