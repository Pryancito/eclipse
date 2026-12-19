//! Implicit synchronisation for buffers shared between processes: see the
//! `mod implicit_sync;` doc in `nvidia.rs`.

use super::NvidiaGpu;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// OFF by default, as on Linux: nouveau's `EXEC` (the VM_BIND uAPI) adds no
/// implicit dependency at all, and userspace does implicit sync itself
/// through the dma-buf's reservation (`DMA_BUF_IOCTL_IMPORT_SYNC_FILE` on
/// present, `EXPORT_SYNC_FILE` before reading a buffer another process
/// wrote), which this kernel implements; or it speaks
/// `linux-drm-syncobj-v1`.
///
/// What this path waits for is coarser than a reservation: the producer's
/// LATEST fence, not the fence of the job that wrote the buffer. With
/// explicit sync that is a cycle. glmark2 under Xwayland: its next frame
/// waits for the release point of an image the compositor still reads; the
/// compositor signals that release after its own render; and that render,
/// through this path, waited for glmark2's latest fence -- the very frame
/// waiting for the release. With the wait on the CPU the 50 ms budget broke
/// the cycle (slow frames); with the wait on the GPU (ACQUIRE) nothing does,
/// and both rings sat until the 10 s timeout and `VK_ERROR_DEVICE_LOST`.
///
/// `nvidia.implicit_sync=on` turns it back on without a rebuild.
static IMPLICIT_SYNC: AtomicBool = AtomicBool::new(false);

pub fn set_enabled(v: bool) {
    IMPLICIT_SYNC.store(v, Ordering::Relaxed);
}

pub fn enabled() -> bool {
    IMPLICIT_SYNC.load(Ordering::Relaxed)
}

/// Whether a wait on ANOTHER context's fence becomes a GPU ACQUIRE in front
/// of the submission (`partition_exec_waits`), or is waited for on the CPU
/// before the push. OFF by default, as on Linux: nouveau never puts one
/// channel's wait for another's fence into the ring -- the DRM scheduler
/// holds the job until its dependencies have signaled, then pushes it.
///
/// On the GPU the wait is an `ACQ_CIRC_GEQ` with `ACQUIRE_SWITCH_TSG`: an
/// acquire that fails makes the host switch TSGs, a GR context save and
/// restore in the middle of the waiter's work. glmark2 under Xwayland (its
/// frames wait for the release points of the compositor's renders) left
/// FECS stuck in RESTORE (`CTXSW_STATUS=2`, GR idle, the PBDMA frozen with
/// the channel not runlist-resident) on two contexts at once, both primed
/// OK: every ring on the card stopped, 10 s fence timeouts, device lost.
///
/// `nvidia.cross_ctx_acquire=on` puts the ACQUIREs back without a rebuild.
static CROSS_CTX_ACQUIRE: AtomicBool = AtomicBool::new(false);

/// Cross-context waits sent to the CPU because [`CROSS_CTX_ACQUIRE`] is off.
static CROSS_CTX_ON_CPU: AtomicU64 = AtomicU64::new(0);

pub fn set_cross_ctx_acquire(v: bool) {
    CROSS_CTX_ACQUIRE.store(v, Ordering::Relaxed);
}

pub fn cross_ctx_acquire() -> bool {
    CROSS_CTX_ACQUIRE.load(Ordering::Relaxed)
}

/// Asked once per fence of another context an EXEC waits for: whether it
/// may be an ACQUIRE in the ring. When not, the wait joins the CPU list
/// (waited for before the push, the 10 s deadline as always) and is counted.
pub(super) fn cross_ctx_wait_on_gpu() -> bool {
    let on = cross_ctx_acquire();
    if !on {
        CROSS_CTX_ON_CPU.fetch_add(1, Ordering::Relaxed);
    }
    on
}

/// EXECs that had at least one foreign buffer bound in their VA space.
static EXECS_WITH_DEPS: AtomicU64 = AtomicU64::new(0);
/// Dependencies this path actually blocked on.
static WAITED: AtomicU64 = AtomicU64::new(0);
/// Microseconds spent blocked.
static WAIT_US: AtomicU64 = AtomicU64::new(0);
/// Dependencies that needed no wait: the producer's fence had already landed.
/// The normal case for a client that speaks `linux-drm-syncobj-v1`, whose
/// explicit wait this EXEC already honoured before reaching here.
static ALREADY_LANDED: AtomicU64 = AtomicU64::new(0);
/// Producers skipped because they are a dead process whose ring is still
/// draining. See the zombie note in [`wait_for_foreign_producers`].
static ZOMBIE_PRODUCER: AtomicU64 = AtomicU64::new(0);
/// Producers with no fence to wait on: no ready context, a wedged one, or a
/// ring that has never fenced. Nothing in flight, or nothing that will land.
static NO_FENCE: AtomicU64 = AtomicU64::new(0);
/// Dependencies the GPU waited for instead of the CPU: an ACQUIRE of the
/// producer's semaphore in front of the submission's pushes.
static ON_GPU: AtomicU64 = AtomicU64::new(0);
/// Dependencies given up on at the deadline. The submission goes ahead, so a
/// nonzero number here is a frame that MAY tear -- and a hang somewhere else,
/// because the budget is three frames' worth.
static TIMED_OUT: AtomicU64 = AtomicU64::new(0);

/// How long a submission will block for a producer it shares a buffer with.
///
/// 50 ms is three frames at 60 Hz: long enough that a producer merely late
/// with this frame is waited for, short enough that a producer that is not
/// coming back cannot hold the compositor. Past it the submission goes
/// ahead -- the old behaviour, counted.
const WAIT_BUDGET_US: u64 = 50_000;

/// Backstop for a clock that does not advance: with nothing but a deadline,
/// a timer that has stalled -- or a unit-test clock that only moves when a
/// test moves it -- turns this into an infinite spin. Whichever bound is hit
/// first ends the wait, and both count as the same give-up.
const MAX_SPINS: u32 = 1_000_000;

/// One line for `/proc/gpudbg`, next to the rest of the EXEC profile.
///
/// `timed-out` is the one to read: every other number can be healthy while it
/// grows, and a dependency given up on is exactly the tear this path exists
/// to stop.
pub(crate) fn profile_line() -> alloc::string::String {
    use core::fmt::Write;
    let mut s = alloc::string::String::new();
    let _ = write!(
        s,
        "[gpudbg]  implicit sync: {} -- execs with foreign buffers={} waited={} ({}us) already-landed={} no-fence={} zombie-producer={} TIMED-OUT={} on-gpu={}",
        if enabled() {
            "ON"
        } else {
            "OFF (default, as on Linux; nvidia.implicit_sync=on enables it)"
        },
        EXECS_WITH_DEPS.load(Ordering::Relaxed),
        WAITED.load(Ordering::Relaxed),
        WAIT_US.load(Ordering::Relaxed),
        ALREADY_LANDED.load(Ordering::Relaxed),
        NO_FENCE.load(Ordering::Relaxed),
        ZOMBIE_PRODUCER.load(Ordering::Relaxed),
        TIMED_OUT.load(Ordering::Relaxed),
        ON_GPU.load(Ordering::Relaxed),
    );
    s
}

/// The `/proc/gpudbg` line under [`profile_line`]: where a wait on another
/// context's fence is waited for, and how many went to the CPU.
pub(crate) fn cross_ctx_line() -> alloc::string::String {
    alloc::format!(
        "[gpudbg]  cross-context waits: {} -- sent to the CPU={}",
        if cross_ctx_acquire() {
            "GPU ACQUIRE (nvidia.cross_ctx_acquire=on)"
        } else {
            "CPU before the push (default, as on Linux)"
        },
        CROSS_CTX_ON_CPU.load(Ordering::Relaxed),
    )
}

/// The distinct pids other than `me` that ALLOCATED a GEM object currently
/// bound in `me`'s GPU address space -- Linux's "external objects" of a VM,
/// the set `drm_gpuvm_exec_lock` walks to add a submission's implicit
/// dependencies -- in the order `me` bound them.
///
/// `maps` is `(gem_handle, pid whose VA space holds the mapping)` and `gems`
/// is `(gem_handle, pid that allocated it)`. A mapping of a buffer whose
/// allocator is `me` is not external: its writes are already ordered by the
/// one ring that issues them. A mapping whose handle no longer has an object
/// is skipped rather than guessed at.
///
/// Runs on every `EXEC` of every process, so its cost is per frame. It
/// looked each of `me`'s mappings up with a linear search of every object
/// on the card: `M x G` steps, ~300 mappings of a zink client against a few
/// thousand objects on the card (compositor, bar, terminal, browser and the
/// client itself) is close to a million comparisons per submit -- a few
/// hundred microseconds on every frame of every program, growing with each
/// buffer anyone allocates. Now `me`'s handles are sorted once and every
/// lookup is a binary search: `(M + G) log M`.
pub(super) fn foreign_owners(maps: &[(u32, u64)], gems: &[(u32, u64)], me: u64) -> Vec<u64> {
    let mut mine: Vec<u32> = maps.iter().filter(|m| m.1 == me).map(|m| m.0).collect();
    if mine.is_empty() {
        return Vec::new();
    }
    mine.sort_unstable();
    mine.dedup();
    // The objects behind `me`'s mappings, first one per handle (what the
    // linear search found): a stable sort keeps `gems`' order within a
    // handle, and the dedup keeps the first of each.
    let mut lent: Vec<(u32, u64)> = gems
        .iter()
        .copied()
        .filter(|g| mine.binary_search(&g.0).is_ok())
        .collect();
    lent.sort_by_key(|g| g.0);
    lent.dedup_by_key(|g| g.0);
    let mut out: Vec<u64> = Vec::new();
    for &(handle, vas_pid) in maps {
        if vas_pid != me {
            continue;
        }
        let Ok(i) = lent.binary_search_by_key(&handle, |g| g.0) else {
            continue;
        };
        let allocator = lent[i].1;
        if allocator == me || out.contains(&allocator) {
            continue;
        }
        out.push(allocator);
    }
    out
}

/// The context `pid` submits on, or `None` when it has nothing in flight that
/// could land.
///
/// Deliberately the same rule [`NvidiaGpu::ring_idle_probe`] applies, minus
/// its zombie arm: a pid with no ready entry of its own is NOT routed to
/// context 0, because that is the compositor's ring and waiting on it for a
/// client that has queued nothing would be a wait on the wrong process
/// entirely. Only the owner of the RM channel legitimately answers 0.
fn producer_ctx(dev: &NvidiaGpu, pid: u64) -> Option<u32> {
    let entry = dev
        .nouveau_pid_ctx
        .lock()
        .iter()
        .find(|t| t.0 == pid)
        .map(|t| (t.1, t.4));
    match entry {
        Some((ctx, true)) => Some(ctx),
        Some((_, false)) => None,
        None if dev.nouveau_owns_rm_channel(pid) => Some(0),
        None => None,
    }
}

/// Block until every process that lent `owner_pid` a buffer has landed the
/// last fence its ring issued, so an EXEC by `owner_pid` cannot read a buffer
/// another process is still writing.
///
/// This is the dependency Linux takes from a buffer's `dma_resv`, which this
/// driver does not have: a `NouveauGemObject` carries no fence, and `EXEC`
/// carries only the syncobjs its client named. Without it a compositor
/// sampling a client's just-rendered frame waited for nothing at all unless
/// both sides spoke `linux-drm-syncobj-v1` -- and a frame read while the
/// client was still drawing it comes out with everything the client had not
/// got to yet missing, which on a text window is its text.
///
/// Three deliberate choices, each a limit worth knowing:
///
/// * The fence waited for is the LAST ONE THE PRODUCER'S RING ISSUED, read
///   where it already lies, not a fresh probe appended to that ring the way
///   `scanout_render_fence` and `GEM_CPU_PREP` do. A probe would be exact
///   about the tail but it writes to someone else's ring on every submit of
///   ours, and a consumer's bookkeeping has no business doing that. What this
///   misses is an unfenced tail; NVK fences essentially every submit, and a
///   frame a client hands over is fenced by construction -- that fence is how
///   it signals the syncobj it hands over with.
/// * This function waits on the CPU. The `EXEC` arm no longer calls it: it
///   takes [`foreign_fences`] and puts each one on the GPU as an ACQUIRE
///   through a peer mapping (as Linux's scheduler waits for a job's
///   dependencies), spinning here ([`spin_for`]) only for one the ring has
///   no room for or no mapping can be made for. The peer mapping is what
///   decides when a dead producer's context can be reaped, as for an
///   explicit cross-process wait.
/// * It waits per PRODUCER, not per buffer -- the producer's whole ring, not
///   the work that touches this buffer. That is all the granularity this
///   driver publishes, and it is the same overshoot `GEM_CPU_PREP` has.
///
/// A ZOMBIE producer -- a process that exited with work still queued -- is
/// left alone. Its park landed its last payload from the CPU, so the fence
/// this reads says nothing about its ring, and the honest answer needs the
/// probe this deliberately does not append. What covers such a buffer is what
/// covered it before: `GEM_CLOSE` defers the free behind the ring, and a
/// CPU-side `GEM_CPU_PREP` waits for it.
#[cfg(test)]
pub(super) fn wait_for_foreign_producers(dev: &NvidiaGpu, ctx_idx: u32, owner_pid: u64) {
    for dep in foreign_fences(dev, ctx_idx, owner_pid) {
        spin_for(owner_pid, ctx_idx, &dep);
    }
}

/// A fence of another process's ring that an `EXEC` of ours depends on:
/// the last one that ring issued, not landed yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ForeignFence {
    pub(super) pid: u64,
    /// The producer's context.
    pub(super) ctx: u32,
    /// Its landing zone, as the CPU reads it.
    pub(super) fence_va: usize,
    /// The same semaphore in the producer's GPU VA space, for a peer
    /// mapping into ours (0 = unknown, CPU wait only).
    pub(super) fence_gpu_va: u64,
    pub(super) payload: u32,
}

/// What [`wait_for_foreign_producers`] would wait for, without waiting: the
/// not-yet-landed last fence of every producer that lent `owner_pid` a
/// buffer and submits on a ring other than `ctx_idx`. The `EXEC` arm puts
/// these on the GPU as ACQUIREs in front of its pushes when it can (Linux's
/// scheduler dependency: the submit returns at once and the GPU waits), and
/// spins on the CPU ([`spin_for`]) for the rest.
pub(super) fn foreign_fences(dev: &NvidiaGpu, ctx_idx: u32, owner_pid: u64) -> Vec<ForeignFence> {
    let mut deps = Vec::new();
    if !enabled() {
        return deps;
    }
    // Both snapshots taken and the guards dropped before anything else: the
    // order documented in `nouveau_release_process` never holds `nouveau_gem`
    // across the locks below.
    //
    // Only this process's own mappings are copied, and only the objects
    // behind them: copying every mapping and every object on the card was
    // two allocations the size of the whole card on every submit.
    let maps: Vec<(u32, u64)> = dev
        .nouveau_vm_mappings
        .lock()
        .iter()
        .filter(|m| m.owner_pid == owner_pid)
        .map(|m| (m.gem_handle, m.owner_pid))
        .collect();
    if maps.is_empty() {
        return deps;
    }
    let mut mine: Vec<u32> = maps.iter().map(|m| m.0).collect();
    mine.sort_unstable();
    mine.dedup();
    let gems: Vec<(u32, u64)> = dev
        .nouveau_gem
        .lock()
        .iter()
        .filter(|o| mine.binary_search(&o.handle).is_ok())
        .map(|o| (o.handle, o.owner_pid))
        .collect();
    let foreign = foreign_owners(&maps, &gems, owner_pid);
    if foreign.is_empty() {
        return deps;
    }
    EXECS_WITH_DEPS.fetch_add(1, Ordering::Relaxed);
    for pid in foreign {
        if dev.nouveau_zombies.lock().iter().any(|z| z.pid == pid) {
            ZOMBIE_PRODUCER.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        let Some(pctx) = producer_ctx(dev, pid) else {
            NO_FENCE.fetch_add(1, Ordering::Relaxed);
            continue;
        };
        if pctx == ctx_idx {
            // The producer submits on the very ring this EXEC goes to, so the
            // ring itself orders them.
            continue;
        }
        if pctx >= 1 && super::super::nouveau_uapi::ctx_is_wedged(pctx) {
            // Nothing on a jammed ring will ever land; nouveau answers the
            // same way, counting a fence signaled with an error as signaled.
            NO_FENCE.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        let Some((fence_va, fence_gpu_va, payload)) = last_issued_fence(dev, pctx) else {
            NO_FENCE.fetch_add(1, Ordering::Relaxed);
            continue;
        };
        if crate::scheme::syncobj::hw_fence_landed(fence_va, payload) {
            ALREADY_LANDED.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        deps.push(ForeignFence {
            pid,
            ctx: pctx,
            fence_va,
            fence_gpu_va,
            payload,
        });
    }
    deps
}

/// Note that `dep` went to the GPU as an ACQUIRE instead of [`spin_for`].
pub(super) fn note_acquired_on_gpu() {
    ON_GPU.fetch_add(1, Ordering::Relaxed);
}

/// Spin on the CPU until `dep` lands, up to [`WAIT_BUDGET_US`]: what every
/// implicit dependency cost before the ACQUIRE, and what one still costs
/// when the ring has no room for it or no peer mapping can be made.
pub(super) fn spin_for(owner_pid: u64, ctx_idx: u32, dep: &ForeignFence) {
    let ForeignFence {
        pid,
        ctx: pctx,
        fence_va,
        payload,
        ..
    } = *dep;
    {
        WAITED.fetch_add(1, Ordering::Relaxed);
        let start = unsafe { crate::bus::drivers_timer_now_as_micros() };
        let mut spins = 0u32;
        loop {
            if crate::scheme::syncobj::hw_fence_landed(fence_va, payload) {
                break;
            }
            let waited = unsafe { crate::bus::drivers_timer_now_as_micros() }.wrapping_sub(start);
            spins += 1;
            if waited >= WAIT_BUDGET_US || spins >= MAX_SPINS {
                TIMED_OUT.fetch_add(1, Ordering::Relaxed);
                crate::klog_warn!(
                    "[nouveau-uapi] implicit sync: pid={} submitting on ctx{} gave up after {}us \
                     ({} spins) on ctx{} (pid {}), which lent it a buffer and has not landed \
                     payload {} -- submitting anyway, so this frame may read a buffer still \
                     being written",
                    owner_pid,
                    ctx_idx,
                    waited,
                    spins,
                    pctx,
                    pid,
                    payload
                );
                break;
            }
            super::gpu_spin();
        }
        WAIT_US.fetch_add(
            unsafe { crate::bus::drivers_timer_now_as_micros() }.wrapping_sub(start),
            Ordering::Relaxed,
        );
    }
}

impl NvidiaGpu {
    /// The ring probes `DMA_BUF_IOCTL_EXPORT_SYNC_FILE` (and a scanout,
    /// `queued_fences`) takes for the buffer `handle` allocated by
    /// `owner_pid`: as Linux's reservation sees it. nouveau's `EXEC` adds
    /// its fence with `DMA_RESV_USAGE_WRITE` to every external object
    /// mapped in the submitting VM (`nouveau_exec_job_init`,
    /// `drm_gpuvm_exec_resv_add_fence`), so the reservation of a shareable
    /// buffer holds the work of every process that maps it -- a VM_BIND
    /// or a `GEM_PUSHBUF` mapping here -- and nothing of an allocator that
    /// does not. `drm.export_sync_file=queued`
    /// (`scheme::resv::ExportMode::Queued`) probes the allocator's ring
    /// as well, as this used to ([`Self::buffer_ring_probes`]).
    pub(super) fn export_ring_probes(&self, handle: u32, owner_pid: u64) -> Vec<super::RingProbe> {
        if crate::scheme::resv::export_owner_ring() {
            return self.buffer_ring_probes(handle, owner_pid);
        }
        self.buffer_mappers(handle)
            .iter()
            .filter_map(|&pid| self.ring_idle_probe(pid))
            .collect()
    }

    /// The submitters (pids, or per-file keys) with a mapping of `handle`
    /// (a VM_BIND or a `GEM_PUSHBUF` one): whose rings
    /// [`Self::export_ring_probes`] probes. Sorted, once each.
    pub(super) fn buffer_mappers(&self, handle: u32) -> Vec<u64> {
        let mut pids: Vec<u64> = self
            .nouveau_vm_mappings
            .lock()
            .iter()
            .filter(|m| m.gem_handle == handle)
            .map(|m| m.owner_pid)
            .collect();
        pids.sort_unstable();
        pids.dedup();
        pids
    }
}

/// `(fence landing zone, payload)` of the last fence context `ctx` issued, as
/// [`NvidiaGpu::ring_idle_probe`]'s own ring-full fallback reads it. `None`
/// when that context has never fenced.
fn last_issued_fence(dev: &NvidiaGpu, ctx: u32) -> Option<(usize, u64, u32)> {
    match dev.nouveau_fast.lock().get(ctx as usize) {
        Some(super::FastSlot::Ready(f)) if f.fenced > 0 => Some((
            f.fence_sem_va,
            f.buf_gpu_va + f.fence_sem_off as u64,
            f.next_payload.wrapping_sub(1),
        )),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_buffer_of_my_own_is_not_an_external_object() {
        let maps = [(7u32, 100u64)];
        let gems = [(7u32, 100u64)];
        assert!(foreign_owners(&maps, &gems, 100).is_empty());
    }

    #[test]
    fn a_buffer_another_process_allocated_is() {
        let maps = [(7u32, 100u64)];
        let gems = [(7u32, 42u64)];
        assert_eq!(foreign_owners(&maps, &gems, 100), alloc::vec![42]);
    }

    #[test]
    fn a_mapping_in_someone_elses_address_space_is_not_mine() {
        // The compositor's own mapping of its own buffer says nothing about
        // what THIS client's submission has to wait for.
        let maps = [(7u32, 42u64)];
        let gems = [(7u32, 42u64)];
        assert!(foreign_owners(&maps, &gems, 100).is_empty());
    }

    #[test]
    fn the_same_producer_is_named_once_however_many_buffers_it_lent() {
        let maps = [(7u32, 100u64), (8u32, 100u64), (9u32, 100u64)];
        let gems = [(7u32, 42u64), (8u32, 42u64), (9u32, 42u64)];
        assert_eq!(foreign_owners(&maps, &gems, 100), alloc::vec![42]);
    }

    #[test]
    fn two_producers_are_both_named_in_bind_order() {
        let maps = [(9u32, 100u64), (7u32, 100u64)];
        let gems = [(7u32, 42u64), (9u32, 43u64)];
        assert_eq!(foreign_owners(&maps, &gems, 100), alloc::vec![43, 42]);
    }

    #[test]
    fn many_mappings_against_many_objects_name_only_the_lenders() {
        // The shape of a real card: thousands of objects, a client with
        // hundreds of mappings, two of them lent by other processes, bound
        // in the order 43 then 42.
        let me = 100u64;
        let mut gems: Vec<(u32, u64)> = (1..4000u32).map(|h| (h, 200 + u64::from(h % 7))).collect();
        let mut maps: Vec<(u32, u64)> = Vec::new();
        for h in 4000..4300u32 {
            gems.push((h, me));
            maps.push((h, me));
        }
        maps.insert(10, (17, me));
        gems.iter_mut().find(|g| g.0 == 17).unwrap().1 = 43;
        maps.push((5, me));
        gems.iter_mut().find(|g| g.0 == 5).unwrap().1 = 42;
        // Another process's mappings of the same objects say nothing.
        maps.push((6, 300));
        assert_eq!(foreign_owners(&maps, &gems, me), alloc::vec![43, 42]);
    }

    #[test]
    fn a_handle_listed_twice_takes_the_first_object_as_the_search_did() {
        let maps = [(7u32, 100u64)];
        let gems = [(7u32, 42u64), (7u32, 43u64)];
        assert_eq!(foreign_owners(&maps, &gems, 100), alloc::vec![42]);
    }

    #[test]
    fn a_mapping_whose_object_is_gone_is_skipped_not_guessed_at() {
        // GEM_CLOSE can defer the free behind a ring, so a mapping can
        // outlive the lookup; an unknown handle must not become a wait on
        // some other process.
        let maps = [(7u32, 100u64)];
        let gems = [(8u32, 42u64)];
        assert!(foreign_owners(&maps, &gems, 100).is_empty());
    }

    #[test]
    fn the_switch_is_off_by_default_as_on_linux() {
        // Under the lock every test that flips `ENABLED` takes: read
        // without it, this failed whenever it ran inside another test's
        // window with the hatch off (CI's `--test-threads=1` hid it).
        let _g = crate::test_globals::LOCK.lock();
        assert!(!enabled());
    }

    #[test]
    fn the_spin_backstop_is_there_for_a_clock_that_does_not_move() {
        // The unit-test clock only advances when a test advances it, so a
        // deadline alone would hang the suite rather than fail it -- which is
        // how this bound came to exist.
        assert!(MAX_SPINS > 0);
    }

    #[test]
    fn the_budget_is_three_frames_at_60_hz() {
        // Not a round number for its own sake: the comparison that matters is
        // against a frame, because the thing being waited for is one.
        assert_eq!(WAIT_BUDGET_US, 3 * 1_000_000 / 60 + 50_000 - 50_000);
        assert!(WAIT_BUDGET_US > 1_000_000 / 60);
    }

    /// The line `/proc/gpudbg` prints: the switch spelled out, then the
    /// seven counters in the order their doc comments above give them.
    #[test]
    fn the_profile_line_names_the_switch_and_every_counter_in_order() {
        let _serialised = crate::test_globals::LOCK.lock();
        let was = enabled();
        let counters: [(&AtomicU64, u64); 7] = [
            (&EXECS_WITH_DEPS, 7),
            (&WAITED, 6),
            (&WAIT_US, 5),
            (&ALREADY_LANDED, 4),
            (&NO_FENCE, 3),
            (&ZOMBIE_PRODUCER, 2),
            (&TIMED_OUT, 1),
        ];
        for (c, v) in counters.iter() {
            c.store(*v, Ordering::Relaxed);
        }
        set_enabled(true);
        assert_eq!(
            profile_line(),
            "[gpudbg]  implicit sync: ON -- execs with foreign buffers=7 waited=6 (5us) \
             already-landed=4 no-fence=3 zombie-producer=2 TIMED-OUT=1 on-gpu=0"
        );
        set_enabled(false);
        assert_eq!(
            profile_line(),
            "[gpudbg]  implicit sync: OFF (default, as on Linux; nvidia.implicit_sync=on enables \
             it) -- execs with foreign buffers=7 waited=6 (5us) already-landed=4 no-fence=3 zombie-producer=2 TIMED-OUT=1 \
             on-gpu=0"
        );
        set_enabled(was);
        for (c, _) in counters.iter() {
            c.store(0, Ordering::Relaxed);
        }
    }
}
