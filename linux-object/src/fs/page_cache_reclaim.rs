//! The page cache, as a cache that can give memory back.
//!
//! `SHARED_FILE_VMOS` is the largest discretionary allocation in the kernel:
//! one VMO per inode, holding every page of the file anything has ever read
//! or mapped, with a STRONG reference. Until now its only eviction rule was
//! "the backing inode is gone", so a file that stays open keeps its pages for
//! as long as the machine runs, and the pages belong to no process -- the
//! `frame_alloc FAILED: 2561 MiB used / 2561 MiB managed` of the XFCE session
//! is this registry.
//!
//! It is registered in the DEFERRED registry, not with the shrinkers direct
//! reclaim walks, and that is the whole reason this module exists separately
//! from `elf_vmo_shrinker`. Evicting an entry runs `finish_eviction`:
//! `inode.write_at` for every dirty page, a `vec![0u8; PAGE_SIZE]`, and the
//! page faults that reading the VMO triggers back into `inode.read_at`. An
//! allocation that has already failed can do none of that, and a filesystem
//! write takes inode locks that `read(2)` already holds coming the other way
//! through `cache_overlay_read` -- a genuine AB-BA. Called from the reclaim
//! worker, on its own thread, with no allocator lock held, all of it is
//! ordinary work.
//!
//! What may be evicted, and why each half matters:
//!
//! * **Nothing maps the VMO** (`Arc::strong_count == 1`, the registry's own).
//!   A mapper holds page table entries pointing at those frames; handing them
//!   back under it is a use-after-free with the MMU as the accomplice.
//! * **Either the entry was never handed out as `MAP_SHARED`, or its file is
//!   still linked.** A `MAP_SHARED` entry whose inode has `nlinks == 0` is a
//!   memfd or an unlinked shm pool: there is no writeback path for it because
//!   the VMO *is* its storage, and evicting it does not free memory, it loses
//!   data. The wl_keyboard keymap lives exactly there.
//!
//! An entry that is still open but unmapped is fair game, which is the point:
//! a clean page is re-read from the inode on its next fault, and a dirty one
//! is written back first. That is what makes this a cache rather than a sink.

use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};
use rcore_fs::vfs::INode;
use zircon_object::vm::VmObject;

use super::{finish_eviction, EvictedVmos, SharedVmoMap, PAGE_SIZE, SHARED_FILE_VMOS};

/// A registry entry this pass may be able to evict: its key, the VMO (cloned,
/// so the entry cannot go away underneath), the weak inode handle and whether
/// a `MAP_SHARED` mapping was ever handed out of it.
type Candidate = ((usize, usize), Arc<VmObject>, Weak<dyn INode>, bool);

/// Every entry nothing maps any more, cloned out of the registry.
///
/// Two short lock sections rather than one, so that the only allocation this
/// makes -- the vector -- happens with the registry lock DOWN. That lock is a
/// ticket spinlock held with interrupts off, and a `Vec` growing inside it is
/// the holder parked in the heap allocator while every other CPU spins on
/// `cache_vmo_of`: the KERNEL STOP of the eviction-in-place version.
///
/// `lock`, not `try_lock`: nothing here runs on a failed allocation (this is
/// the DEFERRED registry, `/proc/meminfo` and the key-removal ioctls), and
/// every `read(2)`/`write(2)` takes this lock for a moment, so on a busy
/// machine a `try_lock` came back empty-handed now and then: a pass that
/// "found nothing" made reclaimd kill a process with the page cache full,
/// and a key removal left the plaintext pages of its files cached.
fn candidates() -> Vec<Candidate> {
    let room = SHARED_FILE_VMOS.lock().len();
    let mut out = Vec::with_capacity(room);
    let registry = SHARED_FILE_VMOS.lock();
    // `take(room)`, not the whole walk: the registry may have grown between
    // the two sections, and a push past the capacity reserved above is a
    // `Vec` growing inside the critical section -- the allocation this split
    // exists to avoid. Entries past it are the next pass's business.
    for (key, (vmo, inode_weak, ever_shared)) in registry.iter().take(room) {
        if Arc::strong_count(vmo) != 1 {
            continue;
        }
        out.push((*key, vmo.clone(), inode_weak.clone(), *ever_shared));
    }
    out
}

/// Bytes of `vmo` that are actually resident, which is what evicting it gives
/// back. A cache VMO is as long as its file; only faulted pages hold frames.
fn committed_bytes(vmo: &Arc<VmObject>) -> usize {
    vmo.committed_pages_in_range(0, vmo.len() / PAGE_SIZE) * PAGE_SIZE
}

/// Whether this entry may be dropped at all -- the `MAP_SHARED`-without-a-file
/// half of the rule. Asks the filesystem, so never under the registry lock.
fn may_evict(inode_weak: &Weak<dyn INode>, vmo: &Arc<VmObject>, ever_shared: bool) -> bool {
    if !ever_shared {
        // Never handed out shared: every page is a clean copy of the file's,
        // because `cache_overlay_write` only mirrors writes that already went
        // to the inode. Nothing to write back, nothing to lose.
        return true;
    }
    if unreachable(inode_weak) {
        // Nothing can read these pages again: no name, no open file, no
        // mapping. On Linux they went with the inode at its last `fput`.
        return true;
    }
    match super::entry_inode(inode_weak, vmo) {
        // A live, still-linked file: `finish_eviction` writes the dirty pages
        // back to it before the frames go.
        Some(inode) => inode.metadata().map(|m| m.nlinks > 0).unwrap_or(false),
        // Nowhere to write back to, so nothing here may be thrown away. The
        // registry's own entry holds the inode through the VMO's
        // `FileFrameFiller` (the cycle `take_prunable` is written around),
        // and `entry_inode` falls back on that handle when the weak one, the
        // latest opener's, is gone. It is here because a cache may have no
        // such source, and a reclaim that guessed would be guessing about a
        // filesystem write.
        None => false,
    }
}

/// Whether the file of an entry nothing maps can never be reached again: it
/// has no name, and no open file holds it -- the one strong reference left is
/// the cache's own page source (the cycle `take_prunable` is written around).
///
/// A memfd, an unlinked shm pool or `O_TMPFILE` whose last descriptor went:
/// its pages were the file, and they are garbage now. They were kept as "the
/// only copy" until the next `mmap` anywhere happened to prune them, and the
/// reclaimer refused them: stress-ng `memfd`, its two workers killed by the
/// OOM killer for 153 MiB each, left that RAM in caches for ~0.7 s, so the
/// killer, finding no memory back and its victims gone, took the shell, the
/// `timeout` and a server one after the other, 20 ms apart.
fn unreachable(inode_weak: &Weak<dyn INode>) -> bool {
    if inode_weak.strong_count() > 1 {
        return false;
    }
    inode_weak
        .upgrade()
        .is_some_and(|inode| inode.metadata().is_ok_and(|m| m.nlinks == 0))
}

/// Drop the shared caches whose file nothing can reach any more (see
/// [`unreachable`]); the bytes they gave back. Nothing is written: they have
/// no file to go to. For the OOM path, before it kills: a dead memfd's pages
/// are memory nobody needs, and its victim's are only that once it is gone.
pub fn drop_unreachable() -> usize {
    let mut sizes = Vec::new();
    let mut drop_these: EvictedVmos = Vec::new();
    for (key, vmo, inode_weak, ever_shared) in candidates() {
        if ever_shared && unreachable(&inode_weak) {
            sizes.push((key, committed_bytes(&vmo)));
            drop_these.push((key, vmo));
        }
    }
    if drop_these.is_empty() {
        return 0;
    }
    let removed = finish_eviction(drop_these);
    freed_bytes(&sizes, &removed)
}

/// Bytes the page cache could give back right now.
///
/// Counts only entries that pass the eviction rule, and only their resident
/// pages. Promising reclaim memory that cannot be freed is worse than
/// promising none: the retry built on it fails a second time, and the
/// proportional split hands this cache a share of the target that the caches
/// which COULD have given something never get asked for.
pub fn count() -> usize {
    let mut total = 0usize;
    for (_, vmo, inode_weak, ever_shared) in candidates() {
        if may_evict(&inode_weak, &vmo, ever_shared) {
            total = total.saturating_add(committed_bytes(&vmo));
        }
    }
    total
}

/// Evict unmapped page-cache entries until `want` bytes have been given back.
pub fn scan(want: usize) -> usize {
    // Plan outside the lock: this is where the filesystem is asked and where
    // the resident pages are counted.
    let mut plan: Vec<((usize, usize), Arc<VmObject>, usize)> = Vec::new();
    let mut planned = 0usize;
    for (key, vmo, inode_weak, ever_shared) in candidates() {
        if planned >= want {
            break;
        }
        let bytes = committed_bytes(&vmo);
        // One with no resident page frees nothing, but goes too: it holds
        // its file, and the file's blocks once it is removed (see `sweep`).
        if !may_evict(&inode_weak, &vmo, ever_shared) {
            continue;
        }
        planned += bytes;
        plan.push((key, vmo, bytes));
    }
    if plan.is_empty() {
        return 0;
    }

    // Write them back and take them out. `finish_eviction` re-checks each
    // under the lock, because the plan above ran unlocked: a mapping created
    // in between raises the refcount, and that entry stays.
    // Moved, not cloned: the re-check counts exactly one holder besides the
    // registry.
    let sizes: Vec<((usize, usize), usize)> =
        plan.iter().map(|(key, _, bytes)| (*key, *bytes)).collect();
    let picked: EvictedVmos = plan.into_iter().map(|(key, vmo, _)| (key, vmo)).collect();
    let removed = finish_eviction(picked);
    freed_bytes(&sizes, &removed)
}

/// Bytes of `plan` that actually came out of the registry.
///
/// What was freed is what came out, never what was planned: the re-check
/// under the lock leaves behind any entry that got mapped while the plan was
/// being made, and counting those would report memory nobody can use -- the
/// retry built on that figure fails a second time.
fn freed_bytes(plan: &[((usize, usize), usize)], removed: &[(usize, usize)]) -> usize {
    plan.iter()
        .filter(|(key, _)| removed.contains(key))
        .map(|(_, bytes)| *bytes)
        .sum()
}

/// Is `key` still the entry we planned to evict, and does still nobody map it?
/// `finish_eviction` asks this of every entry it is handed.
pub(super) fn still_unmapped(
    registry: &SharedVmoMap,
    key: &(usize, usize),
    vmo: &Arc<VmObject>,
) -> bool {
    match registry.get(key) {
        Some((cached, _, _)) => Arc::ptr_eq(cached, vmo) && Arc::strong_count(cached) == 2,
        None => false,
    }
}

/// How many caches have been made since the last [`sweep`], and how many
/// make the next one: the registry's size at the last sweep, at least
/// [`SWEEP_MIN`], so that a sweep costs a few refcount reads per cache made.
static MADE: AtomicUsize = AtomicUsize::new(0);
static SWEEP_AT: AtomicUsize = AtomicUsize::new(SWEEP_MIN);
const SWEEP_MIN: usize = 64;

/// A cache was made: every so often, the caches nothing can use any more
/// go ([`sweep`]). With no registry lock held.
pub(super) fn made() {
    if MADE.fetch_add(1, Ordering::Relaxed) + 1 >= SWEEP_AT.load(Ordering::Relaxed) {
        MADE.store(0, Ordering::Relaxed);
        sweep();
    }
}

/// Drop the private caches that nothing maps and that hold nothing, or
/// whose file has no name left.
///
/// `take_prunable` keeps every private cache, for the next `exec` to find,
/// and the reclaimer skipped those with no resident page. But a cache keeps
/// its file alive (its page source holds the inode), so a file that was
/// mapped and never touched, or cut to 0, then closed and removed, was kept
/// with its blocks for good, one more each time: on a ramfs, its bytes. A
/// cache with no page holds nothing worth keeping, and one of a file with
/// no name can never be found again. Both are clean (nothing ever mapped
/// them shared), so dropping them loses nothing: an open file of it makes
/// another on its next read or `mmap`.
pub(super) fn sweep() {
    let mut drop_these: EvictedVmos = Vec::new();
    for (key, vmo, inode_weak, ever_shared) in candidates() {
        if ever_shared {
            if unreachable(&inode_weak) {
                drop_these.push((key, vmo));
            }
            continue;
        }
        let unreachable = committed_bytes(&vmo) == 0
            || inode_weak
                .upgrade()
                .is_some_and(|inode| inode.metadata().is_ok_and(|m| m.nlinks == 0));
        if unreachable {
            drop_these.push((key, vmo));
        }
    }
    // `finish_eviction` re-checks each under the lock: only one that still
    // nobody but the registry and this list holds comes out.
    finish_eviction(drop_these);
    let left = SHARED_FILE_VMOS.lock().len();
    SWEEP_AT.store(left.max(SWEEP_MIN), Ordering::Relaxed);
}

/// Drop the caches nothing maps whose file `which` picks, writing dirty
/// pages back first; how many went. With no registry lock held, and never
/// with a filesystem lock held either: the writeback is a filesystem write.
///
/// For the files whose encryption key is going (`FS_IOC_REMOVE_ENCRYPTION_KEY`):
/// their pages are plaintext, and Linux evicts the page cache of the key's
/// unused inodes with them (`try_to_lock_encrypted_files` ->
/// `evict_dentries_for_decrypted_inodes`). A cache also holds its file (the
/// page source has the inode), which the filesystem would otherwise count as
/// a user of the key for ever. A mapped cache stays: its mapper is a user,
/// on Linux too. One whose weak handle no longer upgrades cannot be asked
/// about and stays as well (see [`may_evict`]).
pub(crate) fn forget_where(which: &dyn Fn(&Arc<dyn INode>) -> bool) -> usize {
    let mut drop_these: EvictedVmos = Vec::new();
    for (key, vmo, inode_weak, ever_shared) in candidates() {
        let picked = super::entry_inode(&inode_weak, &vmo).is_some_and(|inode| which(&inode));
        if picked && may_evict(&inode_weak, &vmo, ever_shared) {
            drop_these.push((key, vmo));
        }
    }
    if drop_these.is_empty() {
        return 0;
    }
    finish_eviction(drop_these).len()
}

/// The record the reclaim worker walks. DEFERRED, never direct: see the module
/// documentation for what evicting an entry runs.
pub static RECLAIMER: kernel_hal::shrinker::Shrinker = kernel_hal::shrinker::Shrinker {
    name: "page-cache",
    count,
    scan,
};

#[cfg(test)]
#[path = "page_cache_reclaim_tests.rs"]
mod page_cache_reclaim_tests;
