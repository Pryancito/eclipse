//! [`drain_pid`] counts jobs per job, not per entity.
//!
//! An entity is (DRM file, channel), and a file is shared by `fork()`: a
//! job of process B can sit in the entity process A made, and the other
//! way round. `GEM_CPU_PREP` and `EXPORT_SYNC_FILE` both reach
//! [`drain_current`], which asks [`has_jobs`] for the caller; that once
//! compared the pid of whoever made the entity, so B did not wait for its
//! own job. The job [`entity_task`] is running is out of the queue and not
//! yet at the driver, so it has to count too.

use super::*;
use zcore_drivers::scheme::drm::{DrmCaps, DrmConnector, DrmCrtc, DrmPlane};
use zcore_drivers::scheme::Scheme;

const A: u64 = 0x7a00_0001;
const B: u64 = 0x7a00_0002;
const C: u64 = 0x7a00_0003;

/// These tests share the global queue.
static SERIAL: Mutex<()> = Mutex::new(());

struct Card;

impl Scheme for Card {
    fn name(&self) -> &str {
        "fake-exec-sched"
    }
}

impl DrmScheme for Card {
    fn get_caps(&self) -> DrmCaps {
        DrmCaps {
            has_3d: false,
            has_cursor: false,
            max_width: 0,
            max_height: 0,
        }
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

fn job(pid: u64) -> Job {
    Job {
        msg: Vec::new(),
        cmd: 0,
        waits: (Vec::new(), Vec::new()),
        fence: None,
        pid,
        queued_us: 0,
        state: waiting(),
    }
}

/// A file of its own, and the key of channel `channel` on it.
fn file(channel: u32) -> (Arc<drm::DrmFileState>, (usize, u32)) {
    let file = drm::DrmFileState::new();
    let key = (Arc::as_ptr(&file) as usize, channel);
    (file, key)
}

/// Queue a job of `pid` on entity `key`, as `exec_queue_inner` does.
fn queue(file: &Arc<drm::DrmFileState>, key: (usize, u32), pid: u64) {
    let mut entities = ENTITIES.lock();
    let driver: Arc<dyn DrmScheme> = Arc::new(Card);
    entities
        .entry(key)
        .or_insert_with(|| Entity {
            active_pid: None,
            active_fence: None,
            active_state: None,
            jobs: VecDeque::new(),
            driver,
            _file: file.clone(),
        })
        .jobs
        .push_back(job(pid));
    IN_QUEUE.fetch_add(1, Ordering::Relaxed);
}

/// What `entity_task` does once a job reached the driver.
fn sent(key: (usize, u32)) {
    finish_active(key);
    IN_QUEUE.fetch_sub(1, Ordering::Relaxed);
}

/// Run entity `key` to its end, as its task would.
fn run_out(key: (usize, u32)) {
    while take_next(key).is_some() {
        sent(key);
    }
}

#[test]
fn a_job_in_an_entity_another_process_made_is_waited_for() {
    let _g = SERIAL.lock();
    let (f, key) = file(1);
    queue(&f, key, A);
    queue(&f, key, B);
    assert!(has_jobs(A));
    assert!(has_jobs(B), "B's job sits in A's entity");
    run_out(key);
    assert!(!has_jobs(A) && !has_jobs(B));
}

#[test]
fn and_the_other_way_round() {
    let _g = SERIAL.lock();
    let (f, key) = file(1);
    queue(&f, key, B);
    queue(&f, key, A);
    assert!(has_jobs(A), "A's job sits in B's entity");
    assert!(has_jobs(B));
    run_out(key);
    assert!(!has_jobs(A) && !has_jobs(B));
}

#[test]
fn the_running_job_counts_and_ends_on_its_own() {
    let _g = SERIAL.lock();
    let (f, key) = file(1);
    queue(&f, key, B);
    queue(&f, key, A);
    queue(&f, key, A);
    let (running, _) = take_next(key).expect("B's job first");
    assert_eq!(running.pid, B);
    assert!(has_jobs(B), "out of the queue, not yet at the driver");
    assert!(has_jobs(A));
    sent(key);
    assert!(!has_jobs(B), "B's drain ends with A's jobs still queued");
    assert!(has_jobs(A));
    let (running, _) = take_next(key).expect("A's first job");
    assert_eq!(running.pid, A);
    assert!(has_jobs(A));
    assert!(!has_jobs(B));
    sent(key);
    run_out(key);
    assert!(!has_jobs(A));
}

#[test]
fn other_channels_and_files_do_not_hold_a_drain() {
    let _g = SERIAL.lock();
    let (f, key) = file(1);
    let other_channel = (key.0, 2);
    let (g, other_file) = file(1);
    queue(&f, other_channel, A);
    queue(&g, other_file, C);
    assert!(!has_jobs(B), "B has no job anywhere");
    queue(&f, key, B);
    assert!(has_jobs(B));
    run_out(key);
    assert!(!has_jobs(B), "A's and C's jobs elsewhere are not B's");
    assert!(has_jobs(A) && has_jobs(C));
    run_out(other_channel);
    run_out(other_file);
    assert!(!has_jobs(A) && !has_jobs(C));
}

/// The entry both `GEM_CPU_PREP` and `DMA_BUF_IOCTL_EXPORT_SYNC_FILE`
/// take: [`drain_pid`] returns at once when the process has nothing
/// queued, whatever other processes have in a shared entity.
#[test]
fn drain_pid_returns_once_the_processs_own_jobs_are_sent() {
    let _g = SERIAL.lock();
    let (f, key) = file(1);
    queue(&f, key, B);
    queue(&f, key, A);
    let (_, _) = take_next(key).expect("B's job");
    sent(key);
    // A's job is still queued: B's drain does not wait for it.
    let start = now_us();
    async_std::task::block_on(drain_pid(B));
    assert!(now_us() - start < DRAIN_US / 2);
    run_out(key);
}
