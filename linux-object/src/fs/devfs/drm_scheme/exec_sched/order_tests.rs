//! The order of a channel's `EXEC`s is the order they were decided in
//! ([`decide`]).
//!
//! The ioctl used to look at the channel (`ENTITIES.contains_key`) and
//! choose later: an `EXEC` A that found it empty and was about to queue
//! (its dependency unsignaled) could be overtaken by an `EXEC` B that found
//! it empty a moment after and went straight to the driver. Two threads of
//! a process, or two processes sharing a DRM file after a `fork()`: the
//! decision does not look at the pid, so the tests below stand for both.
//! Each step an ioctl takes is called here by hand, in the interleaving
//! the race needs, so the tests are deterministic.

extern crate std;

use super::*;
use zcore_drivers::scheme::drm::{DrmCaps, DrmConnector, DrmCrtc, DrmPlane};
use zcore_drivers::scheme::Scheme;

/// These tests share the global queue with each other.
static SERIAL: Mutex<()> = Mutex::new(());

/// The pid of every job these tests queue; no other test uses it.
const PID: u64 = 0x7b00_0001;

/// A driver that records the order of the jobs it is sent, by their `cmd`.
#[derive(Default)]
struct Recording {
    sent: Mutex<Vec<u32>>,
}

impl Scheme for Recording {
    fn name(&self) -> &str {
        "fake-exec-sched-recording"
    }
}

impl DrmScheme for Recording {
    fn get_caps(&self) -> DrmCaps {
        DrmCaps {
            has_3d: false,
            has_cursor: false,
            max_width: 0,
            max_height: 0,
        }
    }
    fn ioctl_message(&self, cmd: u32, _: &[u8], _: u64) -> core::result::Result<usize, i32> {
        self.sent.lock().push(cmd);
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

struct Channel {
    key: (usize, u32),
    file: Arc<drm::DrmFileState>,
    rec: Arc<Recording>,
    driver: Arc<dyn DrmScheme>,
}

impl Channel {
    fn new() -> Channel {
        let file = drm::DrmFileState::new();
        let rec = Arc::new(Recording::default());
        let driver: Arc<dyn DrmScheme> = rec.clone();
        Channel {
            key: (Arc::as_ptr(&file) as usize, 3),
            file,
            rec,
            driver,
        }
    }

    fn other_channel(&self) -> Channel {
        let rec = Arc::new(Recording::default());
        let driver: Arc<dyn DrmScheme> = rec.clone();
        Channel {
            key: (self.key.0, self.key.1 + 1),
            file: self.file.clone(),
            rec,
            driver,
        }
    }

    fn decide(&self, now_ok: bool) -> Decision {
        decide(self.key, now_ok, &self.driver, &self.file)
    }

    /// What the ioctl does with an `ExecPath::Now`: the driver gets it, then
    /// the ticket goes.
    fn send_now(&self, ticket: NowTicket, cmd: u32) {
        let _ = self.driver.ioctl_message(cmd, &[], PID);
        drop(ticket);
    }

    /// This test is the channel's task, and the only one: the entity is
    /// marked as having a task before anything is pushed, so the `push`
    /// inside the ioctl does not spawn a second runner on the executor
    /// ([`Entity::insert`] spawns one whenever none runs).
    ///
    /// Without this a test that pushes and then runs the task by hand has
    /// TWO runners on the same entity: each pops jobs under its own take of
    /// [`ENTITIES`] and sends them, so the order the driver records is
    /// whichever won the race. On its own the spawned one rarely got that
    /// far, but in a full suite run the executor has other work to
    /// interleave with and these tests failed one run in a few, reporting
    /// the two jobs the other way round.
    fn claim_task(&self) {
        ENTITIES
            .lock()
            .get_mut(&self.key)
            .expect("a channel that has decided has its entity")
            .task_running = true;
    }

    /// Run the channel's task to its end, as `entity_task` does, here on
    /// this thread.
    fn run_task(&self) {
        async_std::task::block_on(entity_task(self.key));
    }

    fn sent(&self) -> Vec<u32> {
        self.rec.sent.lock().clone()
    }

    fn gone(&self) -> bool {
        !ENTITIES.lock().contains_key(&self.key)
    }
}

/// A job tagged `cmd`, waiting for nothing.
fn job(cmd: u32) -> Job {
    Job {
        msg: Vec::new(),
        cmd,
        waits: (Vec::new(), Vec::new()),
        fence: None,
        // A pid of its own: other tests run `drm::release_process`, which
        // cancels the queued jobs of the pid it is given.
        pid: PID,
        queued_us: 0,
        state: waiting(),
        seq: 0,
    }
}

fn queued(d: Decision) -> Reservation {
    match d {
        Decision::Queue(r) => r,
        Decision::Now(_) => panic!("went straight to the driver"),
    }
}

fn now(d: Decision) -> NowTicket {
    match d {
        Decision::Now(t) => t,
        Decision::Queue(_) => panic!("queued"),
    }
}

/// The race: A decides to queue and stops before pushing its job; B, with
/// nothing to wait for, comes now. B queues behind A instead of going to
/// the driver, and even pushed first it is sent after A.
#[test]
fn a_later_exec_does_not_overtake_one_still_being_queued() {
    let _g = SERIAL.lock();
    let ch = Channel::new();
    let a = queued(ch.decide(false));
    let b = queued(ch.decide(true));
    ch.claim_task();
    // B is pushed first; its task finds A's place still being built.
    b.push(job(0xB));
    assert!(matches!(next_of(ch.key), Next::Blocked));
    a.push(job(0xA));
    ch.run_task();
    assert_eq!(ch.sent(), [0xA, 0xB]);
    assert!(ch.gone());
}

/// The other way round: B went straight to the driver and is not there
/// yet; A, decided after, queues, and its job waits for B before it goes.
#[test]
fn a_queued_job_waits_for_an_earlier_exec_sent_straight() {
    let _g = SERIAL.lock();
    let ch = Channel::new();
    let b = now(ch.decide(true));
    let a = queued(ch.decide(true));
    assert!(
        matches!(ch.decide(true), Decision::Queue(_)),
        "a channel with one out is not idle"
    );
    ch.claim_task();
    a.push(job(0xA));
    let key = ch.key;
    let rec = ch.rec.clone();
    let task = std::thread::spawn(move || async_std::task::block_on(entity_task(key)));
    std::thread::sleep(std::time::Duration::from_millis(50));
    assert!(rec.sent.lock().is_empty(), "A waits for B");
    ch.send_now(b, 0xB);
    task.join().unwrap();
    assert_eq!(ch.sent(), [0xB, 0xA]);
    assert!(ch.gone());
}

/// An idle channel still sends straight from the ioctl, and the ticket
/// gives the channel back.
#[test]
fn an_idle_channel_still_goes_straight_to_the_driver() {
    let _g = SERIAL.lock();
    let ch = Channel::new();
    let t = now(ch.decide(true));
    ch.send_now(t, 0x1);
    assert!(ch.gone());
    let t = now(ch.decide(true));
    ch.send_now(t, 0x2);
    assert_eq!(ch.sent(), [0x1, 0x2]);
    assert!(
        matches!(ch.decide(false), Decision::Queue(_)),
        "something to wait for: queued, as before"
    );
    assert!(ch.gone(), "a place given back leaves nothing behind");
}

/// Another channel of the same file is not held back by this one.
#[test]
fn another_channel_goes_on_in_parallel() {
    let _g = SERIAL.lock();
    let ch = Channel::new();
    let other = ch.other_channel();
    let a = queued(ch.decide(false));
    let t = now(other.decide(true));
    other.send_now(t, 0xC);
    assert_eq!(other.sent(), [0xC]);
    drop(a);
    assert!(ch.gone() && other.gone());
}

/// A refuses its job after deciding to queue it (a signal's syncobj gone,
/// say): its place is given back, and B behind it goes.
#[test]
fn a_refused_job_does_not_hold_the_channel() {
    let _g = SERIAL.lock();
    let ch = Channel::new();
    let a = queued(ch.decide(false));
    let b = queued(ch.decide(true));
    ch.claim_task();
    b.push(job(0xB));
    assert!(matches!(next_of(ch.key), Next::Blocked));
    drop(a);
    ch.run_task();
    assert_eq!(ch.sent(), [0xB]);
    assert!(ch.gone());
}

/// A queued job that fails (timed out, refused by the driver, its process
/// gone) lets the next one go, and every job is sent once.
#[test]
fn a_failed_job_lets_the_next_go_and_nothing_is_sent_twice() {
    let _g = SERIAL.lock();
    let ch = Channel::new();
    let a = queued(ch.decide(false));
    let b = queued(ch.decide(false));
    let c = queued(ch.decide(true));
    ch.claim_task();
    let failing = job(0xA);
    failing
        .state
        .store(JobState::Cancelled as u8, Ordering::Release);
    a.push(failing);
    c.push(job(0xC));
    b.push(job(0xB));
    ch.run_task();
    assert_eq!(
        ch.sent(),
        [0xB, 0xC],
        "A failed, B and C once each, in order"
    );
    assert!(ch.gone());
}
