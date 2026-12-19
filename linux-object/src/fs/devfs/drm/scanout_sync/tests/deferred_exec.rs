//! A job the DRM core's `EXEC` queue still holds is on no ring, so no ring
//! probe stands for it; the buffer waits take its fence instead, for the
//! processes whose rings they probe. In Linux the job's scheduler fence is
//! on the reservation of every external object of the VM from the ioctl
//! on (`nouveau_exec_job_armed_submit`), so an `EXPORT_SYNC_FILE`, a
//! `CPU_PREP` and a scanout of a shared buffer all wait for it, even while
//! the job waits for its own dependencies.

use super::*;
use crate::fs::devfs::drm_scheme::exec_sched::{self, test_queue::Queue};

/// The two rings of [`Card`] passed: whatever is still unready is the
/// queue's.
fn land_rings(card: &Card) {
    let (owner, mapper) = card.zones();
    // SAFETY: the leaked landing zones `Card::attach` made.
    unsafe {
        core::ptr::write_volatile(owner as *mut u32, 1);
        core::ptr::write_volatile(mapper as *mut u32, 1);
    }
}

fn ready(f: &crate::fs::SyncobjHandle) -> bool {
    let _ = syncobj::poll_pending();
    syncobj::query(f.handle).is_some_and(|p| p >= f.sync_file_point.unwrap())
}

fn dmabuf(phys: u64) -> Arc<crate::fs::DmaBuf> {
    crate::fs::DmaBuf::from_prime(
        H,
        phys,
        4096,
        VmObject::new_paged(1),
        crate::fs::devfs::drm_scheme::DRM_RDWR,
    )
}

/// A landing zone the test lands by hand.
struct Zone(alloc::boxed::Box<u32>);

impl Zone {
    fn new() -> Zone {
        Zone(alloc::boxed::Box::new(0))
    }
    fn va(&self) -> usize {
        &*self.0 as *const u32 as usize
    }
    fn land(&mut self, v: u32) {
        // SAFETY: our own box.
        unsafe { core::ptr::write_volatile(&mut *self.0 as *mut u32, v) };
    }
}

/// B (a mapper) has a job queued on the buffer; A exports it, read and
/// write alike. The `sync_file` stays unsignaled while the job is queued,
/// while it runs, after it reached the ring, and until the GPU is done.
#[test]
fn an_export_waits_for_a_mappers_job_still_in_the_queue() {
    let _serial = crate::fs::syncobj_eventfd::hardware_fence_tests::TEST_SERIAL.lock();
    let _serialised = super::test_globals::lock();
    let card = Card::attach();
    land_rings(&card);
    let d = dmabuf(0x9_2000_0000);
    assert!(ready(&d.export_sync_file(true)), "the rings are idle");
    let q = Queue::new();
    let fence = q.push(MAPPER_PID);
    let read = d.export_sync_file(false);
    let write = d.export_sync_file(true);
    assert!(!ready(&read), "a reader waits for an EXEC: it is a write");
    assert!(!ready(&write));
    // The task takes it (running, out of the queue): an export now still
    // sees it.
    assert_eq!(q.start(), fence);
    let running = d.export_sync_file(true);
    assert!(!ready(&running));
    // It reaches the ring and the queue lets its fence go.
    let mut zone = Zone::new();
    assert!(syncobj::attach_hw_fence(fence, 1, zone.va(), 0, 4, 0, true));
    q.finish(fence);
    assert!(!ready(&read) && !ready(&write) && !ready(&running));
    zone.land(4);
    assert!(
        ready(&read) && ready(&write) && ready(&running),
        "the GPU is done"
    );
    drop(d);
    drop(card);
}

/// The other way round: the job is the allocator's. Linux's export waits
/// for the VMs that MAP the buffer, so the allocator's job counts where its
/// ring does: under `drm.export_sync_file=queued`, which probes the
/// allocator's ring too, and not in the Linux mode, where the allocator
/// does not map it.
#[test]
fn the_allocators_job_counts_where_its_ring_does() {
    let _serial = crate::fs::syncobj_eventfd::hardware_fence_tests::TEST_SERIAL.lock();
    let _serialised = super::test_globals::lock();
    let card = Card::attach();
    land_rings(&card);
    let d = dmabuf(0x9_3000_0000);
    let q = Queue::new();
    let fence = q.push(OWNER_PID);
    assert!(
        ready(&d.export_sync_file(true)),
        "linux: the allocator does not map it"
    );
    set_export_mode(ExportMode::Queued);
    let queued = d.export_sync_file(true);
    assert!(!ready(&queued), "queued: the allocator's ring, and its job");
    assert!(syncobj::timeline_signal(fence, 1));
    assert!(ready(&queued));
    set_export_mode(ExportMode::Linux);
    drop(q);
    drop(d);
    drop(card);
}

/// A job of a process with no mapping of the buffer holds no export back;
/// and `drm.export_sync_file=imported` leaves the queue out as it leaves
/// the rings out.
#[test]
fn a_job_of_nobody_mapping_the_buffer_holds_nothing_back() {
    let _serial = crate::fs::syncobj_eventfd::hardware_fence_tests::TEST_SERIAL.lock();
    let _serialised = super::test_globals::lock();
    let card = Card::attach();
    land_rings(&card);
    let d = dmabuf(0x9_4000_0000);
    let q = Queue::new();
    q.push(STRANGER_PID);
    assert!(ready(&d.export_sync_file(true)));
    q.push(MAPPER_PID);
    assert!(!ready(&d.export_sync_file(true)));
    set_export_mode(ExportMode::Imported);
    assert!(ready(&d.export_sync_file(true)), "imported: no GPU work");
    set_export_mode(ExportMode::Linux);
    drop(q);
    drop(d);
    drop(card);
}

/// A queued job that fails (its dependency timed out, or the driver
/// refused it) leaves the export reached WITH the error, not as a clean
/// completion.
#[test]
fn a_failed_job_reaches_the_export_with_its_error() {
    let _serial = crate::fs::syncobj_eventfd::hardware_fence_tests::TEST_SERIAL.lock();
    let _serialised = super::test_globals::lock();
    let card = Card::attach();
    land_rings(&card);
    let d = dmabuf(0x9_5000_0000);
    let q = Queue::new();
    let fence = q.push(MAPPER_PID);
    let f = d.export_sync_file(false);
    assert!(!ready(&f));
    assert_eq!(q.start(), fence);
    assert!(syncobj::fail_point(fence, 1, true));
    q.finish(fence);
    assert!(ready(&f), "its waiters move on");
    assert!(
        syncobj::reached_by_timeout(&[f.handle], Some(&[1])),
        "and see the error"
    );
    drop(d);
    drop(card);
}

/// A scanout and a `CPU_PREP` name the processes whose rings they probe:
/// the scanout the allocator and the mappers, the prep the mappers (the
/// caller's own jobs are drained first). Their jobs' fences are what those
/// waits take beside the probes; a job of nobody's is not among them.
#[test]
fn a_scanout_and_a_cpu_prep_name_the_jobs_they_wait_for() {
    let _serialised = super::test_globals::lock();
    let card = Card::attach();
    let fb = framebuffer();
    assert_eq!(scanout_job_pids(fb), [OWNER_PID, MAPPER_PID]);
    assert_eq!(scanout_job_pids(fb + 1000), [], "not a framebuffer");
    assert_eq!(job_pids(9404, false), [MAPPER_PID]);
    let q = Queue::new();
    let owners = q.push(OWNER_PID);
    let mappers = q.push(MAPPER_PID);
    q.push(STRANGER_PID);
    let scanout = exec_sched::job_fences_with(|| scanout_job_pids(fb));
    let mut got: Vec<(u32, u64)> = scanout.deps().collect();
    got.sort_unstable();
    let mut want = alloc::vec![(owners, 1), (mappers, 1)];
    want.sort_unstable();
    assert_eq!(got, want);
    assert!(!scanout.all_done());
    let prep = exec_sched::job_fences_with(|| job_pids(9404, false));
    assert_eq!(prep.deps().collect::<Vec<_>>(), [(mappers, 1)]);
    assert!(!prep.all_done(), "a NOWAIT prep answers busy");
    assert!(syncobj::timeline_signal(mappers, 1));
    assert!(prep.all_done());
    assert!(!scanout.all_done(), "the allocator's job is still queued");
    drop((scanout, prep, q));
    drop(card);
}

/// No process named, nothing taken: a buffer nobody maps waits for no job.
#[test]
fn no_process_named_takes_no_job() {
    let _serialised = super::test_globals::lock();
    let q = Queue::new();
    q.push(STRANGER_PID);
    assert!(exec_sched::job_fences_of(&[]).is_empty());
    assert!(exec_sched::job_fences_with(Vec::new).is_empty());
    drop(q);
}
