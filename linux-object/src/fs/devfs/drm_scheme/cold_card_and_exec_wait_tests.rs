//! The two async holds `sys_ioctl` runs ahead of a nouveau ioctl, driven
//! with a fake card: [`DrmDev::console_bringup_sleep`] (park a call that
//! needs the RM while the console GPU's deferred bring-up runs) and
//! [`DrmDev::exec_wait_sleep`] (sleep on the waits of an `EXEC` that the
//! driver would otherwise spin on).
//!
//! Neither had run in a test before: `pre_wait_resolve_tests` reads their
//! source, and the hardware was the only place their decisions were taken.
//! What these pin is every early return (each must leave the ioctl exactly
//! as it was without the hold, and must not ask the card anything it need
//! not) and the one case each exists for: the call waits until the thing it
//! waits for happens, and not until its timeout.
extern crate std;
use super::gl_client_sequence_tests::Client;
use super::*;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize};
use core::time::Duration;
use lock::Mutex;
use zcore_drivers::scheme::drm::{DrmCaps, DrmConnector, DrmCrtc, DrmPlane};
use zcore_drivers::scheme::{syncobj, DrmScheme, Scheme};

/// `DRM_IOWR(DRM_COMMAND_BASE + DRM_NOUVEAU_GEM_NEW, struct drm_nouveau_gem_new)`.
const GEM_NEW: u32 = 0xC030_6480;
/// `DRM_IOWR(DRM_COMMAND_BASE + DRM_NOUVEAU_EXEC, struct drm_nouveau_exec)`.
const EXEC: u32 = 0xC028_6452;
/// `DRM_IOWR(DRM_COMMAND_BASE + DRM_NOUVEAU_GETPARAM, ...)`: a nouveau call
/// that needs no RM behind it.
const GETPARAM: u32 = 0xC010_6440;

/// `struct drm_nouveau_exec`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Exec {
    channel: u32,
    push_count: u32,
    wait_count: u32,
    sig_count: u32,
    wait_ptr: u64,
    sig_ptr: u64,
    push_ptr: u64,
}
const _: () = assert!(core::mem::size_of::<Exec>() == 40);

/// `struct drm_nouveau_sync`, of type `DRM_NOUVEAU_SYNC_SYNCOBJ` (0).
#[repr(C)]
#[derive(Clone, Copy)]
struct Sync {
    flags: u32,
    handle: u32,
    timeline_value: u64,
}
const _: () = assert!(core::mem::size_of::<Sync>() == 16);

fn binary_wait(handle: u32) -> Sync {
    Sync {
        flags: 0,
        handle,
        timeline_value: 0,
    }
}

/// A card that answers the two questions the holds ask, and counts them.
struct Card {
    /// `console_gpu_ready`: `None` for a card that is not the console's,
    /// else whether it is usable.
    console: Mutex<Option<bool>>,
    ready_asked: AtomicU32,
    /// `exec_cpu_waits`: the waits the arm would do on the CPU.
    cpu_waits: Mutex<Option<(Vec<u32>, Vec<u64>)>>,
    waits_asked: AtomicU32,
    /// The pointer `exec_cpu_waits` was handed last, and the `channel` it
    /// read there.
    waits_arg: AtomicUsize,
    waits_channel: AtomicU32,
    /// `takes_ioctl_messages`: a card served by a driver process.
    served: AtomicBool,
}

impl Card {
    fn new() -> Self {
        Card {
            console: Mutex::new(None),
            ready_asked: AtomicU32::new(0),
            cpu_waits: Mutex::new(None),
            waits_asked: AtomicU32::new(0),
            waits_arg: AtomicUsize::new(0),
            waits_channel: AtomicU32::new(0),
            served: AtomicBool::new(true),
        }
    }
}

impl Scheme for Card {
    fn name(&self) -> &str {
        "fake-cold-card"
    }
}

#[allow(unsafe_code)]
impl DrmScheme for Card {
    fn get_caps(&self) -> DrmCaps {
        DrmCaps {
            has_3d: true,
            has_cursor: false,
            max_width: 4096,
            max_height: 4096,
        }
    }
    fn console_gpu_ready(&self) -> Option<(bool, alloc::string::String)> {
        self.ready_asked.fetch_add(1, Ordering::SeqCst);
        self.console
            .lock()
            .map(|ready| (ready, alloc::string::String::from("fake card: rm=no\n")))
    }
    fn exec_cpu_waits(&self, arg: usize, _owner_pid: u64) -> Option<(Vec<u32>, Vec<u64>)> {
        self.waits_asked.fetch_add(1, Ordering::SeqCst);
        self.waits_arg.store(arg, Ordering::SeqCst);
        // SAFETY: the hold hands the request (the caller's or its kernel
        // copy), `EXEC_REQUEST_BYTES` of it.
        let channel = unsafe { (*(arg as *const Exec)).channel };
        self.waits_channel.store(channel, Ordering::SeqCst);
        self.cpu_waits.lock().clone()
    }
    fn takes_ioctl_messages(&self) -> bool {
        self.served.load(Ordering::SeqCst)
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

/// The card registered, the nouveau uAPI switch and the bring-up latches
/// set for the test, and all of it put back however the test ends. Declare
/// it AFTER `drm::test_globals::lock()`, so it drops before the lock does.
struct Rig {
    card: Arc<Card>,
    as_scheme: Arc<dyn DrmScheme>,
    nouveau_was: bool,
}

impl Rig {
    fn new(nouveau: bool) -> Rig {
        let card = Arc::new(Card::new());
        let as_scheme: Arc<dyn DrmScheme> = card.clone();
        drm::register_driver(as_scheme.clone());
        let nouveau_was = zcore_drivers::display::nouveau_uapi_enabled();
        zcore_drivers::display::set_nouveau_uapi_enabled(nouveau);
        drm::reset_console_bringup_for_test();
        Rig {
            card,
            as_scheme,
            nouveau_was,
        }
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        drm::set_console_bringup_expected(false);
        drm::reset_console_bringup_for_test();
        zcore_drivers::display::set_nouveau_uapi_enabled(self.nouveau_was);
        drm::unregister_driver(&self.as_scheme);
    }
}

/// How long `f` took, and what it answered.
fn timed<T>(f: impl FnOnce() -> T) -> (T, Duration) {
    let t0 = kernel_hal::timer::timer_now();
    let r = f();
    (r, kernel_hal::timer::timer_now() - t0)
}

/// A hold that has nothing to wait for answers well inside this.
const AT_ONCE: Duration = Duration::from_millis(200);
/// How long the other thread waits before it lets a parked call go.
const RELEASE_AFTER: Duration = Duration::from_millis(80);

fn bringup_sleep(c: &Client, cmd: u32) -> (LxResult<()>, Duration) {
    timed(|| async_std::task::block_on(c.dev().console_bringup_sleep(cmd)))
}

// --- console_bringup_sleep ---------------------------------------------------

#[test]
fn with_the_nouveau_uapi_off_no_call_is_held_and_the_card_is_not_asked() {
    let _serialised = drm::test_globals::lock();
    let rig = Rig::new(false);
    drm::set_console_bringup_expected(true);
    *rig.card.console.lock() = Some(false);
    let c = Client::open(0);
    let (r, took) = bringup_sleep(&c, GEM_NEW);
    assert_eq!(r, Ok(()));
    assert!(took < AT_ONCE, "{:?}", took);
    assert_eq!(rig.card.ready_asked.load(Ordering::SeqCst), 0);
}

#[test]
fn a_call_that_needs_no_rm_is_never_held() {
    let _serialised = drm::test_globals::lock();
    let rig = Rig::new(true);
    drm::set_console_bringup_expected(true);
    *rig.card.console.lock() = Some(false);
    let c = Client::open(0);
    let (r, took) = bringup_sleep(&c, GETPARAM);
    assert_eq!(r, Ok(()));
    assert!(took < AT_ONCE, "{:?}", took);
    assert_eq!(rig.card.ready_asked.load(Ordering::SeqCst), 0);
    assert!(!drm::cold_client_waiting());
}

#[test]
fn without_a_bring_up_scheduled_a_cold_card_is_not_waited_for() {
    // `nvidia.noconsole_gpu`, or a box with one card: nothing is coming, so
    // the call goes to the refusal it would have had at once.
    let _serialised = drm::test_globals::lock();
    let rig = Rig::new(true);
    drm::set_console_bringup_expected(false);
    *rig.card.console.lock() = Some(false);
    let c = Client::open(0);
    let (r, took) = bringup_sleep(&c, GEM_NEW);
    assert_eq!(r, Ok(()));
    assert!(took < AT_ONCE, "{:?}", took);
    assert_eq!(rig.card.ready_asked.load(Ordering::SeqCst), 0);
    assert!(!drm::cold_client_waiting());
}

#[test]
fn a_bring_up_that_already_ran_is_not_waited_for_again() {
    // It ran and failed: the card answers `rm=no` for the rest of the boot,
    // and every call would pay the whole minute otherwise.
    let _serialised = drm::test_globals::lock();
    let rig = Rig::new(true);
    drm::set_console_bringup_expected(true);
    drm::note_console_bringup_done();
    *rig.card.console.lock() = Some(false);
    let c = Client::open(0);
    let (r, took) = bringup_sleep(&c, GEM_NEW);
    assert_eq!(r, Ok(()));
    assert!(took < AT_ONCE, "{:?}", took);
    assert!(!drm::cold_client_waiting());
}

#[test]
fn a_card_that_is_not_the_consoles_or_is_already_up_is_not_waited_for() {
    // The compute card of a two-card box answers `None`: a `GEM_NEW` there
    // must never wait for the console card.
    let _serialised = drm::test_globals::lock();
    let rig = Rig::new(true);
    drm::set_console_bringup_expected(true);
    let c = Client::open(0);
    for console in [None, Some(true)] {
        *rig.card.console.lock() = console;
        let (r, took) = bringup_sleep(&c, GEM_NEW);
        assert_eq!(r, Ok(()), "{:?}", console);
        assert!(took < AT_ONCE, "{:?}: {:?}", console, took);
    }
    assert_eq!(rig.card.ready_asked.load(Ordering::SeqCst), 2);
    assert!(
        !drm::cold_client_waiting(),
        "nothing parked, so the bring-up is not told one did"
    );
}

#[test]
fn every_call_that_needs_the_rm_is_held_on_a_cold_console_card() {
    // GEM_NEW, VM_BIND, EXEC and CHANNEL_ALLOC: the four the sync arm
    // refuses (or answers with a discovery channel) on a cold card.
    let _serialised = drm::test_globals::lock();
    let rig = Rig::new(true);
    drm::set_console_bringup_expected(true);
    let c = Client::open(0);
    // `DRM_IOWR(0x40 + nr, size)` with the struct sizes `nouveau_drm.h`
    // gives them.
    for cmd in [GEM_NEW, 0xC028_6451u32, EXEC, 0xC058_6442u32] {
        *rig.card.console.lock() = Some(false);
        let card = rig.card.clone();
        let release = std::thread::spawn(move || {
            std::thread::sleep(RELEASE_AFTER);
            *card.console.lock() = Some(true);
        });
        let (r, took) = bringup_sleep(&c, cmd);
        release.join().unwrap();
        assert_eq!(r, Ok(()), "{:#x}", cmd);
        assert!(
            took >= RELEASE_AFTER - Duration::from_millis(20),
            "{:#x} was not held: {:?}",
            cmd,
            took
        );
    }
}

#[test]
fn a_parked_call_goes_through_the_moment_the_card_comes_up() {
    let _serialised = drm::test_globals::lock();
    let rig = Rig::new(true);
    drm::set_console_bringup_expected(true);
    *rig.card.console.lock() = Some(false);
    let c = Client::open(0);
    let card = rig.card.clone();
    let release = std::thread::spawn(move || {
        std::thread::sleep(RELEASE_AFTER);
        assert!(
            drm::cold_client_waiting(),
            "the bring-up is told a client is parked, before it is let go"
        );
        *card.console.lock() = Some(true);
    });
    let (r, took) = bringup_sleep(&c, GEM_NEW);
    release.join().unwrap();
    assert_eq!(r, Ok(()));
    assert!(
        took >= RELEASE_AFTER - Duration::from_millis(20),
        "{:?}",
        took
    );
    assert!(
        took < Duration::from_secs(5),
        "it went through on the card, not on the 60 s timeout: {:?}",
        took
    );
}

#[test]
fn a_parked_call_goes_through_when_the_bring_up_gives_up() {
    // The bring-up ran and failed: the card stays cold, and the call gets
    // the refusal it would have had at once instead of waiting a minute.
    let _serialised = drm::test_globals::lock();
    let rig = Rig::new(true);
    drm::set_console_bringup_expected(true);
    *rig.card.console.lock() = Some(false);
    let c = Client::open(0);
    let release = std::thread::spawn(move || {
        std::thread::sleep(RELEASE_AFTER);
        drm::note_console_bringup_done();
    });
    let (r, took) = bringup_sleep(&c, EXEC);
    release.join().unwrap();
    assert_eq!(r, Ok(()));
    assert!(
        took >= RELEASE_AFTER - Duration::from_millis(20),
        "{:?}",
        took
    );
    assert!(took < Duration::from_secs(5), "{:?}", took);
}

// --- exec_wait_sleep ---------------------------------------------------------

fn exec_sleep(c: &Client, cmd: u32, req: &Exec) -> (LxResult<()>, Duration) {
    timed(|| async_std::task::block_on(c.dev().exec_wait_sleep(cmd, req as *const Exec as usize)))
}

fn exec_waiting_on(waits: &[Sync]) -> Exec {
    Exec {
        channel: 0x77,
        wait_count: waits.len() as u32,
        wait_ptr: waits.as_ptr() as u64,
        ..Exec::default()
    }
}

#[test]
fn an_exec_is_not_held_with_the_nouveau_uapi_off_or_for_another_call() {
    let _serialised = drm::test_globals::lock();
    let rig = Rig::new(false);
    let pending = syncobj::create_for(drm::current_pid(), false);
    let waits = [binary_wait(pending)];
    let req = exec_waiting_on(&waits);
    *rig.card.cpu_waits.lock() = Some((alloc::vec![pending], alloc::vec![1]));
    let c = Client::open(0);

    let (r, took) = exec_sleep(&c, EXEC, &req);
    assert_eq!(r, Ok(()));
    assert!(took < AT_ONCE, "{:?}", took);

    zcore_drivers::display::set_nouveau_uapi_enabled(true);
    let (r, took) = exec_sleep(&c, GEM_NEW, &req);
    assert_eq!(r, Ok(()));
    assert!(took < AT_ONCE, "{:?}", took);
    assert_eq!(rig.card.waits_asked.load(Ordering::SeqCst), 0);
    syncobj::destroy(pending);
}

#[test]
fn an_exec_with_no_waits_or_too_many_is_left_to_the_arm() {
    let _serialised = drm::test_globals::lock();
    let rig = Rig::new(true);
    let c = Client::open(0);
    let none = exec_waiting_on(&[]);
    assert_eq!(exec_sleep(&c, EXEC, &none).0, Ok(()));
    // Past the arm's own cap: the arm refuses it, so nothing is read here.
    let mut many = exec_waiting_on(&[]);
    many.wait_count = zcore_drivers::display::EXEC_MAX_WAITS + 1;
    many.wait_ptr = 0x10;
    let (r, took) = exec_sleep(&c, EXEC, &many);
    assert_eq!(r, Ok(()));
    assert!(took < AT_ONCE);
    assert_eq!(rig.card.waits_asked.load(Ordering::SeqCst), 0);
}

#[test]
fn an_exec_whose_waits_have_all_landed_does_not_ask_the_card() {
    // The common frame: its waits are the frames before it. Asking a served
    // card costs a trip to its process.
    let _serialised = drm::test_globals::lock();
    let rig = Rig::new(true);
    let done = syncobj::create_for(drm::current_pid(), true);
    let waits = [binary_wait(done)];
    let req = exec_waiting_on(&waits);
    let c = Client::open(0);
    let (r, took) = exec_sleep(&c, EXEC, &req);
    assert_eq!(r, Ok(()));
    assert!(took < AT_ONCE, "{:?}", took);
    assert_eq!(rig.card.waits_asked.load(Ordering::SeqCst), 0);
    syncobj::destroy(done);
}

#[test]
fn an_exec_whose_waits_all_go_to_the_gpu_is_not_held() {
    // The card takes every wait as an ACQUIRE: nothing for the CPU.
    let _serialised = drm::test_globals::lock();
    let rig = Rig::new(true);
    let pending = syncobj::create_for(drm::current_pid(), false);
    let waits = [binary_wait(pending)];
    let req = exec_waiting_on(&waits);
    *rig.card.cpu_waits.lock() = None;
    let c = Client::open(0);
    let (r, took) = exec_sleep(&c, EXEC, &req);
    assert_eq!(r, Ok(()));
    assert!(took < AT_ONCE, "{:?}", took);
    assert_eq!(rig.card.waits_asked.load(Ordering::SeqCst), 1);
    assert_eq!(
        rig.card.waits_arg.load(Ordering::SeqCst),
        &req as *const Exec as usize,
        "a served card reads the caller's request itself"
    );
    syncobj::destroy(pending);
}

#[test]
fn the_kernels_own_driver_is_handed_a_kernel_copy_of_the_request() {
    let _serialised = drm::test_globals::lock();
    let rig = Rig::new(true);
    rig.card.served.store(false, Ordering::SeqCst);
    let pending = syncobj::create_for(drm::current_pid(), false);
    let waits = [binary_wait(pending)];
    let req = exec_waiting_on(&waits);
    *rig.card.cpu_waits.lock() = None;
    let c = Client::open(0);
    assert_eq!(exec_sleep(&c, EXEC, &req).0, Ok(()));
    assert_eq!(rig.card.waits_asked.load(Ordering::SeqCst), 1);
    assert_ne!(
        rig.card.waits_arg.load(Ordering::SeqCst),
        &req as *const Exec as usize,
        "the in-kernel driver must not read the caller's memory"
    );
    assert_eq!(
        rig.card.waits_channel.load(Ordering::SeqCst),
        0x77,
        "the copy holds the request"
    );
    syncobj::destroy(pending);
}

#[test]
fn an_exec_sleeps_until_its_cpu_wait_lands_and_then_goes_through() {
    let _serialised = drm::test_globals::lock();
    let rig = Rig::new(true);
    let pending = syncobj::create_for(drm::current_pid(), false);
    let waits = [binary_wait(pending)];
    let req = exec_waiting_on(&waits);
    *rig.card.cpu_waits.lock() = Some((alloc::vec![pending], alloc::vec![1]));
    let c = Client::open(0);
    let release = std::thread::spawn(move || {
        std::thread::sleep(RELEASE_AFTER);
        assert!(syncobj::signal(pending));
    });
    let (r, took) = exec_sleep(&c, EXEC, &req);
    release.join().unwrap();
    assert_eq!(r, Ok(()));
    assert!(
        took >= RELEASE_AFTER - Duration::from_millis(20),
        "the EXEC went on before its wait landed: {:?}",
        took
    );
    assert!(
        took < Duration::from_secs(5),
        "it went on with the signal, not the 10 s timeout: {:?}",
        took
    );
    assert_eq!(rig.card.waits_asked.load(Ordering::SeqCst), 1);
    syncobj::destroy(pending);
}

// --- exec_queue: where sys_ioctl sends an EXEC ------------------------------

use super::exec_sched::{self, ExecPath};

/// `struct drm_nouveau_exec_push`.
#[repr(C)]
#[derive(Clone, Copy)]
struct Push {
    va: u64,
    va_len: u32,
    flags: u32,
}
const _: () = assert!(core::mem::size_of::<Push>() == 16);

const ONE_PUSH: [Push; 1] = [Push {
    va: 0x10_0000,
    va_len: 64,
    flags: 0,
}];

/// The DRM EXEC queue's switch, on for the test and put back after.
struct SchedOn(bool);
impl SchedOn {
    fn new(on: bool) -> Self {
        let was = exec_sched::enabled();
        exec_sched::set_enabled(on);
        SchedOn(was)
    }
}
impl Drop for SchedOn {
    fn drop(&mut self) {
        exec_sched::set_enabled(self.0);
    }
}

fn path(c: &Client, cmd: u32, req: &Exec) -> ExecPath {
    c.dev().exec_queue(cmd, req as *const Exec as usize)
}

#[test]
fn an_exec_goes_as_before_whenever_the_queue_cannot_take_it() {
    let _serialised = drm::test_globals::lock();
    let rig = Rig::new(true);
    let _sched = SchedOn::new(true);
    let c = Client::open(0);
    let probe = exec_waiting_on(&[]);

    // Not an EXEC at all.
    assert!(matches!(path(&c, GEM_NEW, &probe), ExecPath::AsBefore));

    // The queue switched off (`nvidia.exec_sched=off`).
    exec_sched::set_enabled(false);
    assert!(matches!(path(&c, EXEC, &probe), ExecPath::AsBefore));
    exec_sched::set_enabled(true);

    // The console card still coming up: the hold before it decides.
    drm::set_console_bringup_expected(true);
    assert!(matches!(path(&c, EXEC, &probe), ExecPath::AsBefore));
    drm::set_console_bringup_expected(false);

    // A card whose driver is in the kernel: no message to keep.
    rig.card.served.store(false, Ordering::SeqCst);
    assert!(matches!(path(&c, EXEC, &probe), ExecPath::AsBefore));
    rig.card.served.store(true, Ordering::SeqCst);

    // With the nouveau uAPI off nothing is an EXEC.
    zcore_drivers::display::set_nouveau_uapi_enabled(false);
    assert!(matches!(path(&c, EXEC, &probe), ExecPath::AsBefore));
}

#[test]
fn the_channel_health_probe_goes_now_and_holds_no_place() {
    // NVK's probe: no pushes, waits or signals.
    let _serialised = drm::test_globals::lock();
    let _rig = Rig::new(true);
    let _sched = SchedOn::new(true);
    let c = Client::open(0);
    let probe = exec_waiting_on(&[]);
    assert!(matches!(path(&c, EXEC, &probe), ExecPath::Now(None)));
}

#[test]
fn an_exec_past_the_drivers_caps_is_left_to_the_arms_refusal() {
    let _serialised = drm::test_globals::lock();
    let _rig = Rig::new(true);
    let _sched = SchedOn::new(true);
    let c = Client::open(0);
    let pushes = [ONE_PUSH[0]; 65];
    let mut req = exec_waiting_on(&[]);
    req.push_count = pushes.len() as u32;
    req.push_ptr = pushes.as_ptr() as u64;
    assert!(matches!(path(&c, EXEC, &req), ExecPath::AsBefore));
}

#[test]
fn an_exec_whose_waits_have_landed_goes_now_and_its_ticket_holds_the_channel() {
    let _serialised = drm::test_globals::lock();
    let _rig = Rig::new(true);
    let _sched = SchedOn::new(true);
    let c = Client::open(0);
    let done = syncobj::create_for(drm::current_pid(), true);
    let waits = [binary_wait(done)];
    let mut req = exec_waiting_on(&waits);
    req.push_count = 1;
    req.push_ptr = ONE_PUSH.as_ptr() as u64;
    match path(&c, EXEC, &req) {
        ExecPath::Now(Some(ticket)) => drop(ticket),
        other => panic!("expected Now with a ticket, got {:?}", other),
    }
    // With no pushes in flight any more, the channel decides afresh.
    assert!(matches!(path(&c, EXEC, &req), ExecPath::Now(Some(_))));
    syncobj::destroy(done);
}

#[test]
fn an_exec_naming_a_syncobj_that_is_not_there_is_answered_from_the_ioctl() {
    // The driver refuses it before anything happens (Linux's
    // `drm_syncobj_find` -> ENOENT), so it must not hold a place in the
    // queue either. (The test thread is pid 0, the kernel, which may name
    // any live handle: a destroyed one is what it cannot.)
    let _serialised = drm::test_globals::lock();
    let _rig = Rig::new(true);
    let _sched = SchedOn::new(true);
    let c = Client::open(0);
    let gone = syncobj::create_for(drm::current_pid(), true);
    syncobj::destroy(gone);
    let waits = [binary_wait(gone)];
    let mut req = exec_waiting_on(&waits);
    req.push_count = 1;
    req.push_ptr = ONE_PUSH.as_ptr() as u64;
    assert!(matches!(path(&c, EXEC, &req), ExecPath::AsBefore));
}

#[test]
fn an_exec_waiting_on_a_syncobj_with_no_fence_is_answered_from_the_ioctl() {
    let _serialised = drm::test_globals::lock();
    let _rig = Rig::new(true);
    let _sched = SchedOn::new(true);
    let c = Client::open(0);
    let empty = syncobj::create_for(drm::current_pid(), false);
    let waits = [binary_wait(empty)];
    let mut req = exec_waiting_on(&waits);
    req.push_count = 1;
    req.push_ptr = ONE_PUSH.as_ptr() as u64;
    assert!(matches!(path(&c, EXEC, &req), ExecPath::AsBefore));
    syncobj::destroy(empty);
}
