use super::*;
use zcore_drivers::scheme::drm::{DrmCaps, DrmConnector, DrmCrtc, DrmPlane};
use zcore_drivers::scheme::Scheme;

struct Card;

impl Scheme for Card {
    fn name(&self) -> &str {
        "fake-exec-sched-queue"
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

/// One entity of its own (a fresh DRM file, channel 1), the file kept
/// alive by it.
pub(crate) struct Queue {
    key: (usize, u32),
    _file: Arc<drm::DrmFileState>,
}

impl Queue {
    pub(crate) fn new() -> Queue {
        let file = drm::DrmFileState::new();
        let key = (Arc::as_ptr(&file) as usize, 1);
        Queue { key, _file: file }
    }

    /// Queue a job of `pid`, its fence made as `exec_queue_inner` makes
    /// it. Returns the fence.
    pub(crate) fn push(&self, pid: u64) -> u32 {
        let fence = syncobj::create_scheduled(pid);
        let mut entities = ENTITIES.lock();
        let driver: Arc<dyn DrmScheme> = Arc::new(Card);
        entities
            .entry(self.key)
            .or_insert_with(|| Entity {
                active_pid: None,
                active_fence: None,
                jobs: VecDeque::new(),
                driver,
                _file: self._file.clone(),
            })
            .jobs
            .push_back(Job {
                msg: Vec::new(),
                cmd: 0,
                waits: (Vec::new(), Vec::new()),
                fence: Some(fence),
                pid,
                queued_us: 0,
            });
        IN_QUEUE.fetch_add(1, Ordering::Relaxed);
        fence
    }

    /// The task takes its next job: running, out of the queue.
    pub(crate) fn start(&self) -> u32 {
        let (job, _) = take_next(self.key).expect("a queued job");
        job.fence.expect("a fence")
    }

    /// The running job reached the driver (or failed): what `entity_task`
    /// does after `run`, the fence let go included.
    pub(crate) fn finish(&self, fence: u32) {
        finish_active(self.key);
        IN_QUEUE.fetch_sub(1, Ordering::Relaxed);
        let _ = syncobj::query(fence);
        syncobj::destroy(fence);
    }
}

impl Drop for Queue {
    fn drop(&mut self) {
        let left = ENTITIES
            .lock()
            .remove(&self.key)
            .map(|e| (e.jobs, e.active_fence));
        if let Some((jobs, active)) = left {
            IN_QUEUE.fetch_sub(jobs.len() + active.is_some() as usize, Ordering::Relaxed);
            for f in jobs.iter().filter_map(|j| j.fence).chain(active) {
                syncobj::destroy(f);
            }
        }
    }
}
