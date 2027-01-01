//! Anonymous memory out to swap when memory runs short.
//!
//! The reclaim worker and a page fault that found no frame ask this before
//! anyone is killed: the private anonymous objects of every live process
//! are swept for pages no mapping touched since the last sweep
//! (`VmObject::swap_out_idle`, a clock per object), and those go to the
//! swap store. With no store installed (no `swapon`) this gives nothing
//! and costs a load.
//!
//! Linux keeps active and inactive lists of anonymous pages; here each
//! object keeps a hand instead, and the page-table accessed bit is the
//! "referenced" mark: a page touched since the last sweep is passed over
//! once. Processes are taken in turn, from where the last call stopped, so
//! the same one is not always the first to lose pages.

use crate::process::ProcessExt;
use alloc::{
    sync::{Arc, Weak},
    vec::Vec,
};
use core::sync::atomic::{AtomicUsize, Ordering};
use zircon_object::vm::{swap, VmObject};

const PAGE: usize = 4096;

/// `vm.swappiness`: how readily anonymous memory goes to swap against the
/// page cache, 0 to 200. Linux's default.
pub static SWAPPINESS: AtomicUsize = AtomicUsize::new(60);

/// `vm.swappiness` now.
pub fn swappiness() -> usize {
    SWAPPINESS.load(Ordering::Relaxed)
}

/// Write `vm.swappiness` (0 to 200, checked by the caller).
pub fn set_swappiness(v: usize) {
    SWAPPINESS.store(v.min(200), Ordering::Relaxed);
}

/// The process the next call starts from.
static NEXT: AtomicUsize = AtomicUsize::new(0);

/// Sweeps of every object a call may make: the first may find every page
/// touched (and forget it), the second takes what stayed idle since.
const SWEEPS: usize = 2;

/// The private anonymous objects of every live process, held weakly: a
/// pass over all of them takes a while (seconds, with a lot to compress),
/// and a process that exits meanwhile must get its memory back at once,
/// not when the pass ends. Held strongly, the memory of a `fork` child
/// that exited under pressure stayed taken for as long as reclaim went on.
fn objects() -> Vec<Weak<VmObject>> {
    objects_of_live(true)
}

/// [`objects`], or with `may_go` false every private anonymous object of
/// every live process, the ones that may not go to swap included: what
/// `swapoff` brings back. One locked after some of its pages went (an
/// `MLOCK_ONFAULT` range is not faulted in), or a disk server that gave
/// pages to `MADV_PAGEOUT`, still has pages out there.
fn objects_of_live(may_go: bool) -> Vec<Weak<VmObject>> {
    let mut out = Vec::new();
    let live = crate::process::live_processes();
    let resident = if may_go { resident(&live) } else { Vec::new() };
    for proc in live {
        if resident.contains(&proc.birth()) {
            continue;
        }
        let mut theirs = Vec::new();
        let full = if may_go {
            let Some(linux) = proc.try_linux() else {
                continue;
            };
            let (locked, all) =
                linux.with_mm_attrs(|a| (a.locked.pieces(0, usize::MAX), a.lock_future.is_some()));
            unlocked_objects(&proc.vmar(), &locked, all, &mut theirs).is_err()
        } else {
            proc.vmar().anon_objects(&mut theirs).is_err()
        };
        if out.try_reserve(theirs.len()).is_err() {
            break;
        }
        out.extend(theirs.iter().map(Arc::downgrade));
        if full {
            break;
        }
    }
    out
}

/// The private anonymous objects of `vmar` that may go to swap, into
/// `out`: none of one a `locked` range (`mlock`) shows, and none at all with
/// `all` (`mlockall(MCL_FUTURE)`: whatever it maps is born locked). Linux
/// keeps locked pages off its LRU lists as unevictable: a key that `gpg` or
/// `ssh-agent` locked must not reach a swap disk.
fn unlocked_objects(
    vmar: &zircon_object::vm::VmAddressRegion,
    locked: &[(usize, usize, crate::process::vm_attrs::LockKind)],
    all: bool,
    out: &mut Vec<Arc<VmObject>>,
) -> zircon_object::ZxResult {
    if all {
        return Ok(());
    }
    vmar.anon_objects_except(out, &|start, end| {
        locked.iter().any(|&(s, e, _)| s < end && start < e)
    })
}

/// The processes that serve a disk (`block_serve`). None of their memory
/// goes to swap: reading it back from a disk could take the very process
/// that serves that disk -- in Linux the driver is the kernel's own, and
/// never paged out. By birth ([`Process::birth`]), not pid: a pid goes
/// back to the pool at reap, and the next process given it was kept out of
/// swap in the dead server's place until the next reclaim noticed.
///
/// [`Process::birth`]: zircon_object::task::Process::birth
static RESIDENT: lock::Mutex<Vec<u64>> = lock::Mutex::new(Vec::new());

/// Keep the memory of `proc` out of swap, for as long as it lives.
pub fn keep_resident(proc: &zircon_object::task::Process) {
    let birth = proc.birth();
    let mut r = RESIDENT.lock();
    if !r.contains(&birth) && r.try_reserve(1).is_ok() {
        r.push(birth);
    }
}

/// [`RESIDENT`] among `live`, the ones gone forgotten.
fn resident(live: &[Arc<zircon_object::task::Process>]) -> Vec<u64> {
    let mut r = RESIDENT.lock();
    r.retain(|birth| live.iter().any(|p| p.birth() == *birth));
    r.clone()
}

/// Move about `want` bytes of idle anonymous memory out to swap: the bytes
/// that went.
pub fn reclaim(want: usize) -> usize {
    if want == 0 || swap::store().is_none() {
        return 0;
    }
    reclaim_from(&objects(), want)
}

/// Room for a `fork` of `vmar` to copy its private anonymous memory in.
///
/// The copy takes a frame for every page of it in RAM (`VmObject::fork_copy`;
/// Linux shares them copy-on-write instead and needs none). With swap on and
/// too few frames free, idle pages go out first, the parent's among them,
/// which then reach the child as entries for the same slots and take no
/// frame. Without this a process bigger than half the RAM could not fork
/// with swap on, though the copy would have fitted in it.
pub fn make_room_for_fork(vmar: &zircon_object::vm::VmAddressRegion) {
    if swap::store().is_none() {
        return;
    }
    let mut objects = Vec::new();
    if vmar.anon_objects(&mut objects).is_err() {
        return;
    }
    let need = objects.iter().map(|v| v.resident_pages()).sum::<usize>() * PAGE;
    let (used, total) = kernel_hal::mem::memory_usage();
    let free = total
        .saturating_sub(used)
        .saturating_sub(kernel_hal::mem::memory_reserve());
    if let Some(short) = room_short(need, free) {
        reclaim(short);
    }
}

/// How much more than `free` a copy of `need` bytes takes, with a margin
/// for the page tables and the faults of the next moments: `None` when it
/// fits. Pure.
fn room_short(need: usize, free: usize) -> Option<usize> {
    const MARGIN: usize = 16 << 20;
    let want = need.saturating_add(MARGIN);
    (want > free).then(|| want - free)
}

/// [`reclaim`] over `objects`, taken in turn from [`NEXT`].
fn reclaim_from(objects: &[Weak<VmObject>], want: usize) -> usize {
    if objects.is_empty() {
        return 0;
    }
    let want = want.div_ceil(PAGE);
    let first = NEXT.load(Ordering::Relaxed) % objects.len();
    let mut gone = 0;
    let mut last = first;
    'sweeps: for _ in 0..SWEEPS {
        for i in 0..objects.len() {
            let at = (first + i) % objects.len();
            last = at;
            // An error is a page that could not come back for a fork or a
            // store that ran out of room: what went before still counts.
            let Some(vmo) = objects[at].upgrade() else {
                continue;
            };
            let Ok((out, _)) = vmo.swap_out_idle(want - gone) else {
                continue;
            };
            drop(vmo);
            gone += out;
            if gone >= want {
                break 'sweeps;
            }
        }
    }
    NEXT.store(last + 1, Ordering::Relaxed);
    gone * PAGE
}

/// Every page out in swap back in memory, as far as there is room: what
/// `swapoff` does before it lets an area go (`try_to_unuse`).
pub fn bring_back_all() {
    for vmo in objects_of_live(false).iter().filter_map(Weak::upgrade) {
        let _ = vmo.swap_in_all();
    }
}

/// What could go to swap, weighed by [`SWAPPINESS`] against the page cache
/// (which counts whole): Linux's `anon_prio` of 60 to the file side's 140,
/// as a share of the pages resident.
fn count() -> usize {
    if swap::store().is_none() {
        return 0;
    }
    let resident: usize = objects()
        .iter()
        .filter_map(Weak::upgrade)
        .map(|vmo| vmo.resident_pages())
        .sum();
    weigh(resident * PAGE, SWAPPINESS.load(Ordering::Relaxed))
}

/// `bytes` of anonymous memory as the share reclaim may take of them at
/// `swappiness`.
fn weigh(bytes: usize, swappiness: usize) -> usize {
    let anon = swappiness.min(200);
    let file = 200 - anon;
    if file == 0 {
        return bytes;
    }
    bytes / file * anon
}

/// The record the reclaim worker walks: DEFERRED, since a sweep takes page
/// table and family locks and the store may allocate.
pub static RECLAIMER: kernel_hal::shrinker::Shrinker = kernel_hal::shrinker::Shrinker {
    name: "anon-swap",
    count,
    scan: reclaim,
};

/// The swap store is one for the whole kernel: one test at a time, here
/// and in `fs::zram`, installs it.
#[cfg(test)]
pub(crate) static SERIAL: lock::Mutex<()> = lock::Mutex::new(());

#[cfg(test)]
#[path = "swap_reclaim_tests.rs"]
mod tests;
