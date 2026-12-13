//! Reclaim: the caches that can give memory back, and who asks them.
//!
//! Eclipse had none of this. Every cache in the kernel -- the ELF image cache,
//! the dentry cache, the block cache -- had its own fixed cap and nothing that
//! could make it give anything back, so the only answer to memory pressure was
//! to raise a cap: the kernel heap went from 256 MiB to 512 MiB because a
//! desktop session OOMed while its clients were still loading, which is a
//! cache that would not shrink, not a heap that was too small.
//!
//! This is Linux's shrinker interface, with the two calls that matter:
//! `count_objects` (what could be given back) and `scan_objects` (give some
//! back). Linux's `shrink_slab` walks the registered shrinkers and asks each
//! for a share of the target proportional to what it holds; so does [`shrink`].
//!
//! Three things are deliberately NOT like Linux, and each is a decision rather
//! than an omission:
//!
//! 1. **`kswapd` is one worker, and it is the only thing that may be slow.**
//!    Direct reclaim ([`shrink`]) runs on the thread whose allocation just
//!    failed, and can therefore only ask caches that free memory without
//!    allocating, waiting or writing to disk. The caches that cannot promise
//!    that -- the page cache, whose eviction writes dirty pages back through
//!    the filesystem -- register in the DEFERRED registry instead, which only
//!    the reclaim worker walks ([`reclaim_all`], which asks the direct
//!    caches too: a cache that is safe on the failure path is no less
//!    reclaimable on the worker's). There is no per-node
//!    `kswapd` and no watermark policy in here: the worker lives where the
//!    free-memory figures live, and this module only holds the standing
//!    demand it serves ([`request`]).
//! 2. **No shrinker list in a `Vec`.** The registry is a fixed array of
//!    `&'static` records, because its one caller is an allocation that has
//!    already failed: a `Vec` push on that path is the allocation that cannot
//!    be made.
//! 3. **No NUMA nodes or memcg.** There is one zone and one cgroup here.

use crate::common::cpu_topology::{percpu_slot, PERCPU_SLOTS};
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, AtomicUsize, Ordering};

/// A cache that can give memory back.
///
/// Both calls are plain `fn` pointers, not closures: the record is `'static`
/// and lives in the registering crate's `static`, so there is nothing to own
/// and nothing to allocate when it is registered.
pub struct Shrinker {
    /// For the reclaim log line and for `stats`. A cache nobody can name is a
    /// cache nobody will fix.
    pub name: &'static str,
    /// Bytes this cache could give back right now. Used to decide its share
    /// of a target, so an honest zero means "do not bother asking me".
    pub count: fn() -> usize,
    /// Give back up to `want` bytes and answer how many were actually freed.
    ///
    /// Freeing more than asked is allowed and expected -- a cache whose unit
    /// is a whole mapped image cannot free half of one -- and the caller
    /// counts what it is told.
    pub scan: fn(want: usize) -> usize,
}

/// Shrinkers the registry holds.
///
/// Eight, for the caches that exist plus room: the ELF image cache, the page
/// cache, the dentry cache, the block cache. A ninth registration is refused
/// and says so rather than growing an array on the allocation-failure path.
pub const MAX_SHRINKERS: usize = 8;

/// The least a shrinker is asked for once it is asked at all.
///
/// Without a floor, a cache holding a small share of the total gets a target
/// of a few bytes, frees a whole object anyway, and the proportional split
/// stops meaning anything. One page is the unit every cache here works in.
const MIN_SHARE: usize = 4096;

/// The shrinkers, and what asking them has cost.
///
/// A value rather than a module of statics, for the reason `cpu_topology`'s
/// registry is one: registration is irreversible, so a test that registered
/// into a global would change what every later test sees. The kernel's own
/// instance is [`REGISTRY`]; a test builds its own.
pub struct Registry {
    len: AtomicUsize,
    slots: [AtomicPtr<Shrinker>; MAX_SHRINKERS],
    /// Per-CPU "already reclaiming" flag. A shrinker frees through the same
    /// allocator that called it, so its own work can allocate and fail and
    /// land back here; without this the first real shortage is an infinite
    /// recursion on the failure path instead of an OOM report.
    busy: [AtomicBool; PERCPU_SLOTS],
    calls: AtomicU64,
    freed: AtomicU64,
    reentrant: AtomicU64,
}

impl Registry {
    pub const fn new() -> Self {
        Registry {
            len: AtomicUsize::new(0),
            slots: [const { AtomicPtr::new(core::ptr::null_mut()) }; MAX_SHRINKERS],
            busy: [const { AtomicBool::new(false) }; PERCPU_SLOTS],
            calls: AtomicU64::new(0),
            freed: AtomicU64::new(0),
            reentrant: AtomicU64::new(0),
        }
    }

    /// Add `s`, or `false` when the registry is full.
    ///
    /// The slot is claimed before it is filled and published with a `Release`
    /// store, so a reader that sees a non-null pointer sees a complete record.
    /// `len` is raised last for the same reason: a reader walks `0..len` and a
    /// slot still null inside that range is simply skipped.
    pub fn register(&self, s: &'static Shrinker) -> bool {
        let i = self.len.load(Ordering::Acquire);
        if i >= MAX_SHRINKERS {
            return false;
        }
        self.slots[i].store(s as *const Shrinker as *mut Shrinker, Ordering::Release);
        self.len.store(i + 1, Ordering::Release);
        true
    }

    /// How many are registered.
    pub fn registered(&self) -> usize {
        self.len.load(Ordering::Acquire)
    }

    fn get(&self, i: usize) -> Option<&'static Shrinker> {
        let p = self.slots[i].load(Ordering::Acquire);
        // SAFETY: the only writer is `register`, which stores the address of a
        // `&'static Shrinker`, so a non-null pointer here is a live record
        // that outlives every borrow of it.
        (!p.is_null()).then(|| unsafe { &*(p as *const Shrinker) })
    }

    /// Bytes every registered cache says it could give back.
    pub fn reclaimable(&self) -> usize {
        let mut total = 0usize;
        for i in 0..self.registered() {
            if let Some(s) = self.get(i) {
                total = total.saturating_add((s.count)());
            }
        }
        total
    }

    /// Ask the caches for `want` bytes and answer what they gave.
    ///
    /// `slot` is the per-CPU slot the re-entrancy flag belongs to; the public
    /// [`shrink`] passes this CPU's. Taken as an argument so a test can drive
    /// the flag without being the CPU.
    pub fn shrink_on(&self, slot: usize, want: usize) -> usize {
        if want == 0 || slot >= PERCPU_SLOTS {
            return 0;
        }
        // Not a lock: a failed exchange means THIS CPU is already inside a
        // shrinker, and the answer is to give up rather than wait, because the
        // thing we would be waiting for is ourselves.
        if self.busy[slot]
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            self.reentrant.fetch_add(1, Ordering::Relaxed);
            return 0;
        }
        let freed = self.scan_all(want);
        self.busy[slot].store(false, Ordering::Release);
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.freed.fetch_add(freed as u64, Ordering::Relaxed);
        freed
    }

    /// The walk itself, with the flag already held.
    fn scan_all(&self, want: usize) -> usize {
        let n = self.registered();
        // Proportional, like `shrink_slab`: a cache holding most of the
        // reclaimable memory takes most of the target. Asking each for the
        // whole target instead would empty whichever happened to register
        // first and leave the rest untouched.
        let total = self.reclaimable();
        if total == 0 {
            return 0;
        }
        let mut freed = 0usize;
        for i in 0..n {
            let Some(s) = self.get(i) else { continue };
            let held = (s.count)();
            if held == 0 {
                continue;
            }
            let remaining = want.saturating_sub(freed);
            if remaining == 0 {
                break;
            }
            // This cache's share of the target. Multiply first and divide
            // after, so a cache holding a small fraction is not rounded down
            // to nothing; `saturating_mul` because the honest product is what
            // the division wants and a saturated one still divides to
            // something sane. Both factors are bounded by the heap, so on a
            // 64-bit target the product does not come near saturating.
            let share = (want.saturating_mul(held) / total)
                .max(MIN_SHARE)
                .min(remaining);
            freed = freed.saturating_add((s.scan)(share));
        }
        // Second pass: rounding and caches that gave less than their share can
        // leave the target short while another cache still holds plenty. Ask
        // whoever is left for the rest, one at a time.
        for i in 0..n {
            let remaining = want.saturating_sub(freed);
            if remaining == 0 {
                break;
            }
            let Some(s) = self.get(i) else { continue };
            if (s.count)() == 0 {
                continue;
            }
            freed = freed.saturating_add((s.scan)(remaining));
        }
        freed
    }

    /// Reclaim attempts, bytes freed, and attempts refused because this CPU
    /// was already inside a shrinker.
    pub fn stats(&self) -> (u64, u64, u64) {
        (
            self.calls.load(Ordering::Relaxed),
            self.freed.load(Ordering::Relaxed),
            self.reentrant.load(Ordering::Relaxed),
        )
    }
}

impl Default for Registry {
    /// Only so `new` can stay the name the `static` below uses: a registry has
    /// no meaningful default beyond "empty", and `new` is `const` while this
    /// cannot be, so nothing here calls it.
    fn default() -> Self {
        Self::new()
    }
}

static REGISTRY: Registry = Registry::new();

/// Register a cache that can give memory back. `false` means the registry is
/// full, which is a build-time mistake: raise [`MAX_SHRINKERS`].
pub fn register(s: &'static Shrinker) -> bool {
    REGISTRY.register(s)
}

/// How many caches are registered.
pub fn registered() -> usize {
    REGISTRY.registered()
}

/// Bytes the registered caches say they could give back.
pub fn reclaimable() -> usize {
    REGISTRY.reclaimable()
}

/// Ask the caches for `want` bytes. Answers what they gave, which may be more
/// than asked or nothing at all.
///
/// Safe to call from an allocation that has just failed, which is its only
/// caller: it allocates nothing itself, and a shrinker whose own work lands
/// back here gets a zero rather than a recursion.
pub fn shrink(want: usize) -> usize {
    let freed = REGISTRY.shrink_on(percpu_slot(crate::cpu::cpu_id() as usize), want);
    spend_reclaimable(freed);
    // What the caches that may answer here could not give is what the worker
    // is for. Raising the demand costs a store, which is all this path can
    // afford, and the allocation in front of it still fails or does not on
    // what `freed` says -- the worker is for the NEXT one.
    request(want.saturating_sub(freed));
    freed
}

/// Reclaim attempts, bytes freed, and attempts refused as re-entrant.
pub fn stats() -> (u64, u64, u64) {
    REGISTRY.stats()
}

/// The caches whose reclaim cannot run in front of a failed allocation.
///
/// Same records, a separate registry, because the contract is the opposite
/// one: a shrinker in here MAY allocate, take filesystem locks and write to
/// disk. Evicting a page-cache entry writes its dirty pages back through
/// `inode.write_at` -- a filesystem write, a `vec![0u8; PAGE_SIZE]`, and the
/// page faults reading the VMO triggers -- which is exactly what an allocation
/// that has already failed cannot do. Registering such a cache in [`REGISTRY`]
/// would trade an OOM for a hang, so it goes here and only the reclaim worker
/// ([`reclaim_all`]) ever calls it.
///
/// Its own re-entrancy flags are what make that safe in the other direction
/// too: a deferred scan whose own work fails an allocation lands in [`shrink`],
/// which walks the OTHER registry and finds its flags free.
static DEFERRED: Registry = Registry::new();

/// Bytes the deferred caches have been asked for and have not yet been asked
/// to give. Written by [`request`] and by the shortfall of a direct reclaim,
/// read and cleared by the worker's passes.
static DEMAND: AtomicUsize = AtomicUsize::new(0);

/// Register a cache whose reclaim may allocate, wait or write to disk.
/// `false` means the deferred registry is full: raise [`MAX_SHRINKERS`].
pub fn register_deferred(s: &'static Shrinker) -> bool {
    DEFERRED.register(s)
}

/// How many deferred caches are registered.
pub fn registered_deferred() -> usize {
    DEFERRED.registered()
}

/// Bytes the deferred caches say they could give back.
///
/// Runs their `count`, which in the deferred registry may be as slow as their
/// `scan`: for the reclaim worker only.
pub fn deferred_reclaimable() -> usize {
    let bytes = DEFERRED.reclaimable();
    DEFERRED_COUNT.store(bytes, Ordering::Relaxed);
    DEFERRED_COUNTED_AT.store(now_ns().saturating_add(1), Ordering::Relaxed);
    bytes
}

/// [`deferred_reclaimable`] as last counted, `0` with [`DEFERRED_COUNTED_AT`]
/// at `0` for never.
static DEFERRED_COUNT: AtomicUsize = AtomicUsize::new(0);
/// When [`DEFERRED_COUNT`] was counted: the timer in ns, plus one so that `0`
/// can mean never, or that what it counted has since been reclaimed.
static DEFERRED_COUNTED_AT: AtomicU64 = AtomicU64::new(0);
/// How old a count [`deferred_reclaimable_recent`] still answers with.
pub const DEFERRED_COUNT_FRESH_NS: u64 = 1_000_000_000;

fn now_ns() -> u64 {
    crate::timer::timer_now().as_nanos() as u64
}

/// [`deferred_reclaimable`], counted at most once a second: for readers that
/// only report the figure (`/proc/meminfo`'s `Cached:`).
///
/// Counting walks every page-cache entry and asks each VMO for its resident
/// pages. `/proc/meminfo` counted on every read: 1.48 ms a read on hardware,
/// Linux 4 us, and `free`, `top` and every task manager read it again and
/// again.
pub fn deferred_reclaimable_recent() -> usize {
    let at = DEFERRED_COUNTED_AT.load(Ordering::Relaxed);
    if at != 0 && now_ns().saturating_sub(at - 1) < DEFERRED_COUNT_FRESH_NS {
        return DEFERRED_COUNT.load(Ordering::Relaxed);
    }
    deferred_reclaimable()
}

/// Ask the worker for `want` bytes, without doing any of the work.
///
/// This is the whole of waking `kswapd`: it stores a figure and returns, so it
/// is safe from a failed allocation and from a frame allocator holding its own
/// lock. The standing demand is the LARGEST request since the last pass, not
/// their sum -- ten failures asking 4 MiB each mean 4 MiB are missing ten
/// times over, not that 40 MiB are.
pub fn request(want: usize) {
    if want > 0 {
        DEMAND.fetch_max(want, Ordering::Relaxed);
    }
}

/// What the deferred caches are currently being asked for.
pub fn pending() -> usize {
    DEMAND.load(Ordering::Relaxed)
}

/// Serve the standing demand from the deferred caches only. The worker
/// itself calls [`reclaim_all`], which asks the direct caches as well.
///
/// Takes the demand before scanning, so a request that arrives while this runs
/// is served by the next pass instead of being lost. Answers what was freed.
pub fn run_deferred() -> usize {
    let want = DEMAND.swap(0, Ordering::Relaxed);
    if want == 0 {
        return 0;
    }
    let freed = DEFERRED.shrink_on(percpu_slot(crate::cpu::cpu_id() as usize), want);
    if freed > 0 {
        // What was counted has partly gone: the next reader counts again.
        DEFERRED_COUNTED_AT.store(0, Ordering::Relaxed);
    }
    freed
}

/// The reclaim worker's pass: serve `want`, or the standing demand when that
/// is larger, from EVERY cache -- the direct ones first, the deferred ones for
/// what they left short. Answers what was freed.
///
/// [`run_deferred`] alone never reached a cache registered only for direct
/// reclaim, and EclipseFS's kept blocks are one: half the machine's memory
/// that only a failed allocation could ever ask for. The worker then found
/// "nothing to reclaim" with gigabytes of clean blocks held and killed a
/// process for it. The direct caches go first because giving their memory
/// back costs nothing (a dropped buffer, a dropped `Arc`), while evicting a
/// page-cache entry may write it back; only what they could not give is
/// asked of the page cache.
pub fn reclaim_all(want: usize) -> usize {
    let want = DEMAND.swap(0, Ordering::Relaxed).max(want);
    let slot = percpu_slot(crate::cpu::cpu_id() as usize);
    let (direct, deferred) = serve(&REGISTRY, &DEFERRED, slot, want);
    spend_reclaimable(direct.saturating_add(deferred));
    if deferred > 0 {
        // What was counted has partly gone: the next reader counts again.
        DEFERRED_COUNTED_AT.store(0, Ordering::Relaxed);
    }
    direct.saturating_add(deferred)
}

/// [`reclaim_all`]'s walk over two given registries, for the tests: `want`
/// from `direct`, then what it left short from `deferred`. Answers what each
/// gave.
fn serve(direct: &Registry, deferred: &Registry, slot: usize, want: usize) -> (usize, usize) {
    if want == 0 {
        return (0, 0);
    }
    let from_direct = direct.shrink_on(slot, want);
    let rest = want.saturating_sub(from_direct);
    let from_deferred = if rest > 0 {
        deferred.shrink_on(slot, rest)
    } else {
        0
    };
    (from_direct, from_deferred)
}

/// Bytes every cache could give back, as the reclaim worker last counted
/// them ([`publish_reclaimable`]): `0` until it has, or while free memory is
/// plentiful and nobody needs the figure.
///
/// For the readers that cannot count -- the kernel heap's growth runs inside
/// `alloc`, where walking the page cache (a lock and a `Vec`) is the
/// allocation that cannot be made -- and that must not treat RAM the caches
/// hold as RAM taken. A 64 GiB desktop whose caches had filled it read as
/// "RAM committed": the heap stopped growing, the `mmap` gate refused, and the
/// OOM killer took claude-desktop, ollama and Xwayland while gigabytes sat in
/// clean cache.
static RECLAIMABLE_HINT: AtomicUsize = AtomicUsize::new(0);

/// Publish what the caches could give back now (the reclaim worker's count).
pub fn publish_reclaimable(bytes: usize) {
    RECLAIMABLE_HINT.store(bytes, Ordering::Relaxed);
}

/// [`RECLAIMABLE_HINT`]: one load, safe anywhere, inside `alloc` too.
pub fn reclaimable_hint() -> usize {
    RECLAIMABLE_HINT.load(Ordering::Relaxed)
}

/// Take `freed` off the published figure: what a pass gave back is no longer
/// there to promise. Saturating, and a no-op while nothing is published.
fn spend_reclaimable(freed: usize) {
    if freed == 0 {
        return;
    }
    let mut h = RECLAIMABLE_HINT.load(Ordering::Relaxed);
    while h != 0 {
        match RECLAIMABLE_HINT.compare_exchange_weak(
            h,
            h.saturating_sub(freed),
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => return,
            Err(now) => h = now,
        }
    }
}

/// The free-memory line under which reclaim is due, as last published by
/// [`set_low_line`]; `0` before the worker has run.
pub fn low_line() -> usize {
    LOW_LINE.load(Ordering::Relaxed)
}

/// Free bytes under which a cache that grows on its own (EclipseFS's kept
/// blocks) stops taking new frames: the reclaim worker's low watermark, as it
/// last published it ([`set_low_line`]). `0` until it has: no line.
static LOW_LINE: AtomicUsize = AtomicUsize::new(0);

/// Publish the free-memory line under which reclaim is due. The worker owns
/// the policy; this only lets a cache in another crate see it.
pub fn set_low_line(bytes: usize) {
    LOW_LINE.store(bytes, Ordering::Relaxed);
}

/// Whether free memory is under the reclaim worker's low watermark: a cache
/// that would grow should recycle what it holds instead. Two relaxed loads
/// and the allocator's counters.
pub fn memory_low() -> bool {
    let line = LOW_LINE.load(Ordering::Relaxed);
    if line == 0 {
        return false;
    }
    let (used, total) = crate::mem::memory_usage();
    below_line(used, total, line)
}

/// `used` of `total` leaves less than `line` free. A total of zero is an
/// allocator that has not said how big it is: never low.
fn below_line(used: usize, total: usize, line: usize) -> bool {
    line != 0 && total != 0 && total.saturating_sub(used) < line
}

/// Deferred reclaim passes, bytes freed, and passes refused as re-entrant.
pub fn deferred_stats() -> (u64, u64, u64) {
    DEFERRED.stats()
}

#[cfg(test)]
#[path = "shrinker_tests.rs"]
mod shrinker_tests;
