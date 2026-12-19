//! A process's jobs do not outlive it ([`release_pid`]).
//!
//! A job can sit in the queue for up to [`JOB_WAIT_US`] waiting for its
//! dependencies. Its process exiting meanwhile tore down the GPU context
//! the job was built for (`nouveau_release_process`), and the job was still
//! sent afterwards, with a pid that had no context any more -- or that a
//! new process had been given.

use super::test_queue::Queue;
use super::*;
use zcore_drivers::scheme::drm::{DrmCaps, DrmConnector, DrmCrtc, DrmPlane};
use zcore_drivers::scheme::Scheme;

const A: u64 = 0x7e00_0001;
const B: u64 = 0x7e00_0002;

/// A driver that counts the jobs it is sent.
#[derive(Default)]
struct Counting {
    sent: AtomicUsize,
}

impl Scheme for Counting {
    fn name(&self) -> &str {
        "fake-exec-sched-counting"
    }
}

impl DrmScheme for Counting {
    fn get_caps(&self) -> DrmCaps {
        DrmCaps {
            has_3d: false,
            has_cursor: false,
            max_width: 0,
            max_height: 0,
        }
    }
    fn ioctl_message(&self, _: u32, _: &[u8], _: u64) -> core::result::Result<usize, i32> {
        self.sent.fetch_add(1, Ordering::Relaxed);
        Ok(0)
    }
    fn create_fb(&self, _: u32, _: u32, _: u32, _: u32) -> Option<u32> {
        None
    }
    fn page_flip(&self, _: u32) -> bool {
        false
    }
    fn set_cursor(&self, _: u32, _: i32, _: i32, _: u32, _: u32) -> bool {
        false
    }
    fn wait_vblank(&self, _: u32) -> bool {
        false
    }
    fn get_resources(&self) -> (Vec<u32>, Vec<u32>, Vec<u32>) {
        (Vec::new(), Vec::new(), Vec::new())
    }
    fn get_connector(&self, _: u32) -> Option<DrmConnector> {
        None
    }
    fn get_crtc(&self, _: u32) -> Option<DrmCrtc> {
        None
    }
    fn get_plane(&self, _: u32) -> Option<DrmPlane> {
        None
    }
    fn get_planes(&self) -> Vec<u32> {
        Vec::new()
    }
    #[allow(clippy::too_many_arguments)]
    fn set_plane(
        &self,
        _: u32,
        _: u32,
        _: u32,
        _: i32,
        _: i32,
        _: u32,
        _: u32,
        _: u32,
        _: u32,
        _: u32,
        _: u32,
    ) -> bool {
        false
    }
}

/// These tests share the global queue with each other.
static SERIAL: Mutex<()> = Mutex::new(());

fn failed(fence: u32) -> bool {
    let _ = syncobj::poll_pending();
    syncobj::query(fence) == Some(1) && syncobj::reached_by_timeout(&[fence], Some(&[1]))
}

/// A signal of the caller's, linked to the job's fence as the queue links
/// them: what a waiter on the job sees.
fn signal_of(fence: u32) -> u32 {
    let sig = syncobj::create(false);
    assert!(syncobj::transfer_all(&[(sig, 0)], fence, 1));
    sig
}

fn run_now(driver: &Arc<dyn DrmScheme>, job: &Job) {
    // No entity at this key: nothing sent straight from an ioctl to wait for.
    async_std::task::block_on(run((0, u32::MAX), driver, job));
}

/// A queued its jobs and exited, with nobody to inherit them: none reaches
/// the driver, every one's signals see an error, the queue is empty.
#[test]
fn an_exited_process_s_queued_jobs_are_cancelled() {
    let _g = SERIAL.lock();
    let q = Queue::new();
    let never = syncobj::create(false);
    let sigs: Vec<u32> = (0..3)
        .map(|_| signal_of(q.push_waiting_on(A, never)))
        .collect();
    assert_eq!(release_pid(A), 3);
    assert_eq!(q.pids(), (Vec::new(), None));
    for sig in &sigs {
        assert!(failed(*sig), "an error, not a completion");
    }
    assert!(!has_jobs(A));
    assert_eq!(release_pid(A), 0, "nothing twice");
    for sig in sigs {
        syncobj::destroy(sig);
    }
    syncobj::destroy(never);
}

/// A exits while its job is running (waiting for a dependency): the task
/// finds it cancelled, finishes it with the error, and never sends it.
#[test]
fn the_running_job_is_cancelled_where_it_waits() {
    let _g = SERIAL.lock();
    let driver = Arc::new(Counting::default());
    let as_scheme: Arc<dyn DrmScheme> = driver.clone();
    let q = Queue::new();
    let never = syncobj::create(false);
    let fence = q.push_waiting_on(A, never);
    let sig = signal_of(fence);
    let job = q.start_job();
    assert_eq!(release_pid(A), 1, "the running one counts");
    assert_eq!(q.pids(), (Vec::new(), Some(A)), "its task still owns it");
    run_now(&as_scheme, &job);
    q.finish(fence);
    assert_eq!(driver.sent.load(Ordering::Relaxed), 0, "never sent");
    assert!(failed(sig));
    assert_eq!(q.pids(), (Vec::new(), None));
    syncobj::destroy(sig);
    syncobj::destroy(never);
}

/// A exits just before its job, with nothing left to wait for, is sent:
/// the claim before the send refuses it.
#[test]
fn a_job_about_to_be_sent_is_not_sent() {
    let _g = SERIAL.lock();
    let driver = Arc::new(Counting::default());
    let as_scheme: Arc<dyn DrmScheme> = driver.clone();
    let q = Queue::new();
    let fence = q.push(A);
    let sig = signal_of(fence);
    let job = q.start_job();
    assert_eq!(release_pid(A), 1);
    run_now(&as_scheme, &job);
    q.finish(fence);
    assert_eq!(driver.sent.load(Ordering::Relaxed), 0);
    assert!(failed(sig));
    syncobj::destroy(sig);
}

/// A job already being sent is the driver's, as an EXEC the ioctl sent:
/// the exit leaves it alone, and the job is not finished twice.
#[test]
fn a_job_being_sent_is_left_to_the_driver() {
    let _g = SERIAL.lock();
    let q = Queue::new();
    let fence = q.push(A);
    let job = q.start_job();
    assert!(job.claim_send(), "the task claimed it first");
    assert_eq!(release_pid(A), 0, "nothing to cancel");
    assert!(!job.cancelled());
    q.finish(fence);
}

/// Several processes share the entity (a `fork()`-shared DRM file): only
/// the exiting one's jobs go, in place, and the others keep their order.
/// The heir's own jobs are its own; the dead one's are not handed over:
/// they were built for its context.
#[test]
fn other_processes_jobs_in_the_entity_are_kept() {
    let _g = SERIAL.lock();
    let driver = Arc::new(Counting::default());
    let as_scheme: Arc<dyn DrmScheme> = driver.clone();
    let q = Queue::new();
    let b1 = q.push(B);
    let a1 = q.push(A);
    let b2 = q.push(B);
    let sig_a = signal_of(a1);
    assert_eq!(q.start(), b1, "B's first job is running");
    assert_eq!(release_pid(A), 1);
    assert_eq!(q.pids(), (alloc::vec![B], Some(B)));
    assert!(failed(sig_a));
    assert!(has_jobs(B));
    // B's jobs run and are sent.
    q.finish(b1);
    let job = q.start_job();
    assert_eq!(job.fence, Some(b2));
    run_now(&as_scheme, &job);
    q.finish(b2);
    assert_eq!(driver.sent.load(Ordering::Relaxed), 1);
    assert!(!has_jobs(B));
    syncobj::destroy(sig_a);
}

/// The pid is reused by a new process: the old process's job was cancelled
/// at its exit, and only the new process's job runs.
#[test]
fn a_reused_pid_runs_only_the_new_process_s_jobs() {
    let _g = SERIAL.lock();
    let driver = Arc::new(Counting::default());
    let as_scheme: Arc<dyn DrmScheme> = driver.clone();
    let q = Queue::new();
    let never = syncobj::create(false);
    let old = q.push_waiting_on(A, never);
    let sig_old = signal_of(old);
    assert_eq!(release_pid(A), 1);
    // A new process with the same pid queues a job of its own.
    let new = q.push(A);
    let sig_new = signal_of(new);
    let job = q.start_job();
    assert_eq!(job.fence, Some(new), "the old job is not there");
    run_now(&as_scheme, &job);
    q.finish(new);
    assert_eq!(driver.sent.load(Ordering::Relaxed), 1);
    assert!(failed(sig_old));
    assert!(
        !syncobj::reached_by_timeout(&[sig_new], Some(&[1])),
        "no error on the new one"
    );
    syncobj::destroy(sig_old);
    syncobj::destroy(sig_new);
    syncobj::destroy(never);
}

/// The process-exit path runs it, ahead of the drivers' teardown.
#[test]
fn the_exit_hook_cancels_them() {
    let _g = SERIAL.lock();
    const C: u64 = 0x7e00_0003;
    let q = Queue::new();
    let sig = signal_of(q.push(C));
    let _ = drm::release_process(C);
    assert_eq!(q.pids(), (Vec::new(), None));
    assert!(failed(sig));
    syncobj::destroy(sig);
}
