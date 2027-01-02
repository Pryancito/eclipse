//! `memfd_create(2)` and the seals of a memfd (`fcntl(2)` `F_ADD_SEALS` /
//! `F_GET_SEALS`): the hidden ramfs the files live in and the registry of
//! the live ones with their seals. Linux keeps the same things in
//! mm/memfd.c; here they moved out of `fs/mod.rs` when that file reached
//! its size ceiling.

use super::*;

lazy_static! {
    /// Dedicated, never-mounted ramfs backing `memfd_create(2)`. Kept alive for
    /// the kernel's lifetime so the anonymous inodes' `Weak<RamFS>` back-refs
    /// always upgrade (rcore-fs ramfs panics on a dropped fs).
    static ref MEMFD_FS: Arc<RamFS> = RamFS::new();
}
static MEMFD_SEQ: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

lazy_static! {
    /// Weak refs to every memfd inode ever created, for leak diagnostics: the
    /// desktop OOM traced to ~456 MiB of LIVE ramfs page blocks reachable only
    /// from memfd files that should have been freed on close. `memfd_stats`
    /// prunes dead entries and reports how many inodes are still alive and how
    /// many bytes they pin.
    static ref MEMFD_LIVE: Mutex<Vec<MemfdEntry>> = Mutex::new(Vec::new());
}

/// Registry size at which `new_memfd` next prunes the dead entries. It starts
/// at `MEMFD_PRUNE_MIN` and, after each prune, is twice what survived (never
/// under the minimum), so the pruning is amortised O(1) per creation and the
/// registry stays within about twice the number of memfds actually alive.
///
/// It used to be pruned only by `memfd_stats`, from the OOM report: every
/// memfd ever created stayed in the list until then, and `memfd_seals`
/// walks the whole list, upgrading every weak ref, from the `write_at`
/// chokepoint of EVERY file (`memfd_write_allowed`) and from `ftruncate`.
/// A desktop creates memfds without end (a wl_shm pool per resize, a segment
/// per Firefox IPC message, a scratch file per cursor), so each `write(2)`
/// on any file cost as many atomic upgrades as memfds had ever existed, and
/// the list itself grew for as long as the machine stayed up.
static MEMFD_PRUNE_AT: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(MEMFD_PRUNE_MIN);
pub(super) const MEMFD_PRUNE_MIN: usize = 64;

/// Drop the entries whose inode is gone and re-arm the threshold. Runs under
/// the registry lock and allocates nothing (`retain` works in place), which
/// is the rule for that lock: see `new_memfd`.
fn prune_dead_memfds(live: &mut Vec<MemfdEntry>) {
    live.retain(|(_, w, ..)| w.strong_count() > 0);
    MEMFD_PRUNE_AT.store(
        (live.len() * 2).max(MEMFD_PRUNE_MIN),
        core::sync::atomic::Ordering::Relaxed,
    );
}

/// One live memfd: its creation sequence, a weak ref to its inode, its
/// seals, and how many `mmap`s that may write it are under way (see
/// [`memfd_shared_map`]).
///
/// Seals belong to the file, not to a descriptor: `dup`, `fork` and an fd sent
/// over `SCM_RIGHTS` must all observe the same set, which is why they live
/// beside the inode here rather than in the `File`.
type MemfdEntry = (usize, alloc::sync::Weak<dyn INode>, u32, u32);

/// `fcntl(2)` file seals (`linux/fcntl.h`).
pub const F_SEAL_SEAL: u32 = 0x0001;
pub const F_SEAL_SHRINK: u32 = 0x0002;
pub const F_SEAL_GROW: u32 = 0x0004;
pub const F_SEAL_WRITE: u32 = 0x0008;
pub const F_SEAL_FUTURE_WRITE: u32 = 0x0010;
/// Linux 6.3: the execute bits of the mode may no longer change.
pub const F_SEAL_EXEC: u32 = 0x0020;
const F_SEAL_ALL: u32 =
    F_SEAL_SEAL | F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE | F_SEAL_FUTURE_WRITE | F_SEAL_EXEC;

fn same_inode(a: &Arc<dyn INode>, b: &Arc<dyn INode>) -> bool {
    Arc::as_ptr(a) as *const u8 == Arc::as_ptr(b) as *const u8
}

/// The seals on `inode`, or `None` when it is not a memfd.
///
/// `fcntl(F_GET_SEALS)` used to answer a blanket 0 ("no seals") for every fd.
/// That is not a harmless simplification: Firefox seals every shared-memory
/// segment against shrinking and then, in `Platform::IsSafeToMap`, REFUSES to
/// map any segment whose `F_GET_SEALS` does not report `F_SEAL_SHRINK`. A
/// kernel that accepts the seal and then denies having it fails that check on
/// every IPC buffer and every frame -- so the answer has to be real.
pub fn memfd_seals(inode: &Arc<dyn INode>) -> Option<u32> {
    if !is_memfd_inode(inode) {
        return None;
    }
    let live = MEMFD_LIVE.lock();
    live.iter()
        .find_map(|(_, w, seals, _)| w.upgrade().filter(|i| same_inode(i, inode)).map(|_| *seals))
}

/// Whether `inode` can be a memfd at all: a regular file of [`MEMFD_FS`].
///
/// Asked before the registry is walked, because the walk is the expensive
/// part -- the global lock and one `Weak::upgrade` per live memfd -- and
/// `memfd_write_allowed` puts it on the `write_at` chokepoint of EVERY file.
/// A desktop keeps hundreds of memfds alive (a `wl_shm` pool per window, a
/// segment per Firefox IPC message), and with 256 of them a one-byte write to
/// `/dev/null` cost 2.2 us against 51 ns with none (`benches/vfs.rs`,
/// `pwrite_dev_null*`). Its type first, which asks the filesystem nothing:
/// every write asks this twice, and the attributes of a file on a disk are a
/// lookup there. Only a file of a ramfs is asked for its `fs()`: a devfs inode
/// answers it with `unimplemented!()`.
fn is_memfd_inode(inode: &Arc<dyn INode>) -> bool {
    if !rcore_fs_ramfs::is_ramfs_inode(&**inode) {
        return false;
    }
    let fs = inode.fs();
    Arc::as_ptr(&fs) as *const () == Arc::as_ptr(&*MEMFD_FS) as *const ()
        && inode.metadata().is_ok_and(|md| md.type_ == FileType::File)
}

/// Add seals to a memfd, with Linux's rules: unknown bits and non-memfds are
/// `EINVAL`, and a file already carrying `F_SEAL_SEAL` refuses everything with
/// `EPERM`.
///
/// `F_SEAL_WRITE` is also `EBUSY` while the file may be written through a
/// mapping: `memfd_add_seals` (mm/memfd.c) calls `mapping_deny_writable()`,
/// which fails while `i_mmap_writable` -- the count of `VM_SHARED |
/// VM_MAYWRITE` mappings -- is above zero. Here every mapping of a memfd's
/// page cache VMO is a shared one (`MAP_PRIVATE` maps a borrowing copy of
/// its own), and a mapping whose ceiling holds `WRITE` is the
/// `VM_MAYWRITE` one, so a `PROT_READ` view of a descriptor open for
/// writing counts too: `mprotect` could make it writable later. An `mmap`
/// that has checked the seals and not yet installed its mapping counts as
/// well (the entry's pending count), or the seal could go on between the
/// two and the mapping land after it. Without this a sender could keep a
/// writable view and change the "sealed" buffer under a receiver that
/// trusts the seal (journald, sd-bus, a browser's IPC).
///
/// Pages pinned for I/O (`memfd_wait_for_pins`, which waits a while for
/// GUP pins to drop and then answers `EBUSY` too) are not looked at: a
/// `Pmt` pin of the cache is not tracked per file.
///
/// `F_SEAL_FUTURE_WRITE` leaves existing mappings alone and is never busy.
///
/// Lock order: the registry, then `SHARED_FILE_VMOS` (`cache_vmo_of`), then
/// the VMO's own lock; nothing takes them the other way round. The mapping
/// list is copied out of the VMO under its lock, the one allocation made
/// under the registry's; the OOM reports only `try_lock` the registry, so
/// they skip it rather than wait on it.
pub fn memfd_add_seals(inode: &Arc<dyn INode>, add: u32) -> LxResult {
    if add & !F_SEAL_ALL != 0 {
        return Err(LxError::EINVAL);
    }
    let mut live = MEMFD_LIVE.lock();
    for (_, w, seals, pending) in live.iter_mut() {
        match w.upgrade() {
            Some(i) if same_inode(&i, inode) => {
                if *seals & F_SEAL_SEAL != 0 {
                    return Err(LxError::EPERM);
                }
                if add & F_SEAL_WRITE != 0
                    && *seals & F_SEAL_WRITE == 0
                    && (*pending > 0
                        || super::file::cache_vmo_of(&i).is_some_and(|v| v.has_writable_mapping()))
                {
                    return Err(LxError::EBUSY);
                }
                *seals |= add;
                return Ok(());
            }
            _ => {}
        }
    }
    Err(LxError::EINVAL)
}

/// An `mmap(MAP_SHARED)` of a memfd between its seal check and the moment
/// its mapping is installed: see [`memfd_shared_map`].
pub struct MemfdSharedMap {
    /// Whether the file is sealed against writes: the mapping's ceiling
    /// must then lose `WRITE`.
    pub write_sealed: bool,
    /// The registry sequence of the memfd whose pending count this holds up,
    /// `None` when it holds up none.
    pending_on: Option<usize>,
}

impl Drop for MemfdSharedMap {
    fn drop(&mut self) {
        let Some(seq) = self.pending_on else {
            return;
        };
        let mut live = MEMFD_LIVE.lock();
        if let Some((.., pending)) = live.iter_mut().find(|(s, ..)| *s == seq) {
            *pending = pending.saturating_sub(1);
        }
    }
}

/// The seal side of `mmap(MAP_SHARED)` of `inode`, for a mapping whose
/// ceiling would hold `WRITE` when `may_write` (`VM_MAYWRITE`) and that asks
/// for it now when `want_write` (`VM_WRITE`).
///
/// `seal_check_write` (include/linux/mm.h, from `shmem_mmap`): a memfd
/// sealed with `F_SEAL_WRITE` or `F_SEAL_FUTURE_WRITE` cannot be mapped
/// shared and writable (`EPERM`), and a shared mapping of it loses
/// `VM_MAYWRITE` (`write_sealed`), so `mprotect` cannot make it writable
/// later (`EACCES`). Otherwise a mapping that may write counts as pending
/// until the returned value is dropped -- which the caller does once its
/// mapping is installed and visible to [`memfd_add_seals`] -- so a
/// concurrent `F_SEAL_WRITE` is `EBUSY` instead of slipping in between.
/// Linux gets the same from `mapping_map_writable()` in `mmap_region`,
/// taken before the VMA is linked in. Not a memfd: nothing to do.
pub fn memfd_shared_map(
    inode: &Arc<dyn INode>,
    want_write: bool,
    may_write: bool,
) -> LxResult<MemfdSharedMap> {
    let mut map = MemfdSharedMap {
        write_sealed: false,
        pending_on: None,
    };
    if !is_memfd_inode(inode) {
        return Ok(map);
    }
    let mut live = MEMFD_LIVE.lock();
    let entry = live
        .iter_mut()
        .find(|(_, w, ..)| w.upgrade().is_some_and(|i| same_inode(&i, inode)));
    if let Some((seq, _, seals, pending)) = entry {
        if *seals & (F_SEAL_WRITE | F_SEAL_FUTURE_WRITE) != 0 {
            if want_write {
                return Err(LxError::EPERM);
            }
            map.write_sealed = true;
        } else if may_write {
            *pending += 1;
            map.pending_on = Some(*seq);
        }
    }
    Ok(map)
}

/// Whether a resize of `inode` to `new_len` is allowed by its seals.
/// Non-memfds are unsealed and always allowed.
pub fn memfd_resize_allowed(inode: &Arc<dyn INode>, new_len: u64) -> bool {
    let Some(seals) = memfd_seals(inode) else {
        return true;
    };
    let cur = inode.metadata().map(|m| m.size as u64).unwrap_or(0);
    if new_len < cur && seals & F_SEAL_SHRINK != 0 {
        return false;
    }
    if new_len > cur && seals & F_SEAL_GROW != 0 {
        return false;
    }
    true
}

/// Whether writes to `inode` are allowed by its seals.
pub fn memfd_write_allowed(inode: &Arc<dyn INode>) -> bool {
    memfd_seals(inode).is_none_or(|s| s & (F_SEAL_WRITE | F_SEAL_FUTURE_WRITE) == 0)
}

/// Whether a new `mode` is allowed by the seals of `inode`: `F_SEAL_EXEC`
/// refuses any change of the three execute bits (`shmem_setattr`).
pub fn memfd_mode_allowed(inode: &Arc<dyn INode>, mode: u16) -> bool {
    match memfd_seals(inode) {
        Some(s) if s & F_SEAL_EXEC != 0 => {
            inode.metadata().is_ok_and(|m| (m.mode ^ mode) & 0o111 == 0)
        }
        _ => true,
    }
}

/// Whether a write or an allocation that ends at `end` is allowed by the
/// seals of `inode`: `F_SEAL_GROW` refuses anything past the current size
/// (`shmem_write_begin`, `shmem_fallocate`). Non-memfds are unsealed.
pub fn memfd_grow_allowed(inode: &Arc<dyn INode>, end: u64) -> bool {
    match memfd_seals(inode) {
        Some(s) if s & F_SEAL_GROW != 0 => {
            end <= inode.metadata().map(|m| m.size as u64).unwrap_or(0)
        }
        _ => true,
    }
}

/// `(created_total, live_count)` for memfd inodes, touching no inode.
///
/// For the callers that run inside the kernel heap's own `alloc` (the
/// `[heap-pressure]` report) or inside `alloc_error`. [`memfd_stats`] reads
/// each inode's size through `metadata()`, which takes that inode's spin
/// `RwLock`: a memfd `write_at` or `ftruncate` holds it for writing while it
/// grows the file -- a heap allocation -- so the report that allocation
/// triggers spun on a lock its own CPU held, for good. Upgrading a weak ref
/// there could also run the inode's `Drop` inside the allocator. Only weak
/// counts are read here; the registry is not pruned.
pub fn memfd_counts() -> (usize, usize) {
    let created = MEMFD_SEQ.load(core::sync::atomic::Ordering::Relaxed);
    let Some(live) = MEMFD_LIVE.try_lock() else {
        return (created, 0);
    };
    let count = live
        .iter()
        .filter(|(_, w, ..)| w.strong_count() > 0)
        .count();
    (created, count)
}

/// (created_total, live_count, live_bytes) for memfd inodes.
///
/// Not from inside the allocator or the OOM handler: see [`memfd_counts`].
///
/// Uses `try_lock`: this is called from the OOM handler, and a concurrent
/// `new_memfd` registration (or a caller further up the stack) may hold the
/// registry lock — blocking here would wedge the OOM report (seen in the lab:
/// both CPUs froze mid-report). Returns zeros for live/bytes if contended.
pub fn memfd_stats() -> (usize, usize, usize) {
    let created = MEMFD_SEQ.load(core::sync::atomic::Ordering::Relaxed);
    let mut live = match MEMFD_LIVE.try_lock() {
        Some(guard) => guard,
        None => return (created, 0, 0),
    };
    live.retain(|(_, w, ..)| w.strong_count() > 0);
    let mut bytes = 0usize;
    let count = live.len();
    for (_, w, ..) in live.iter() {
        if let Some(inode) = w.upgrade() {
            if let Ok(m) = inode.metadata() {
                bytes += m.size;
            }
        }
    }
    (created, count, bytes)
}

/// Shared ramfs/tmpfs/memfd pool for OOM dumps: `(live_bytes, cap_bytes,
/// page_backend)`. `page_backend == false` with a large cap densifies the
/// kernel heap — see `install_tmpfs_frame_backend`.
pub fn ramfs_oom_stats() -> (usize, usize, bool) {
    (
        rcore_fs_ramfs::ramfs_live_bytes(),
        rcore_fs_ramfs::bytes_cap(),
        rcore_fs_ramfs::page_backend_installed(),
    )
}

/// One line per live memfd (seq, size, inode strong count), newest first,
/// up to `max` entries — enough to tell leaked wl_shm pools (MiB-sized, extra
/// strong refs) from cursor-sized scratch files.
pub fn memfd_dump_live(max: usize) {
    let live = match MEMFD_LIVE.try_lock() {
        Some(guard) => guard,
        None => return,
    };
    let (created, count) = (
        MEMFD_SEQ.load(core::sync::atomic::Ordering::Relaxed),
        live.iter()
            .filter(|(_, w, ..)| w.strong_count() > 0)
            .count(),
    );
    warn!("[memfd] created={} live={}", created, count);
    for (seq, w, ..) in live.iter().rev().take(max) {
        if let Some(inode) = w.upgrade() {
            let size = inode.metadata().map(|m| m.size).unwrap_or(0);
            // strong_count includes our temporary upgrade — report without it.
            warn!(
                "[memfd]   seq={} size={} strong={}",
                seq,
                size,
                alloc::sync::Weak::strong_count(w).saturating_sub(1)
            );
        }
    }
}

/// Create an anonymous in-RAM file for `memfd_create(2)`. The inode lives in a
/// hidden ramfs and is immediately unlinked, so it has no name in any mounted
/// namespace and is freed once the last fd referring to it closes — while
/// `mmap`/`ftruncate`/`read`/`write` reuse the regular-file machinery. Wayland
/// (`os_create_anonymous_file`), wlroots and Mesa use this to share xkb keymaps
/// and shm pools.
/// `memfd_create(2)` flags. `MFD_HUGETLB` makes a file of the internal
/// hugetlbfs mount (`hugetlbfs::internal_file`), 2 MiB pages from the pool;
/// a size other than 2 MiB is `EINVAL`. `MFD_NOEXEC_SEAL` implies sealing is available
/// (Linux 6.3) and is otherwise a no-op here, since a memfd is never executed.
pub const MFD_CLOEXEC: usize = 0x0001;
/// See [`MFD_CLOEXEC`].
pub const MFD_ALLOW_SEALING: usize = 0x0002;
/// See [`MFD_CLOEXEC`].
pub const MFD_HUGETLB: usize = 0x0004;
/// See [`MFD_CLOEXEC`].
pub const MFD_NOEXEC_SEAL: usize = 0x0008;
/// See [`MFD_CLOEXEC`].
pub const MFD_EXEC: usize = 0x0010;

/// Longest name `memfd_create(2)` accepts: `NAME_MAX` less the `"memfd:"`
/// Linux prefixes it with, so the name the file ends up carrying still fits a
/// directory entry.
pub const MFD_NAME_MAX_LEN: usize = 255 - "memfd:".len();

/// The flag word `memfd_create(2)` will act on, or the error Linux reports for
/// the request.
///
/// Two things were taken on trust before. The flag word was read for three
/// bits and the rest ignored, so a program probing for a feature this kernel
/// does not have -- `MFD_EXEC`, say, or a huge-page size encoding -- was told
/// it got what it asked for. And the name was not measured at all: it arrives
/// through a C string bounded only by `MAX_C_STR_LEN`, and it is then built
/// into a directory entry AND into the file's path string, so a four-megabyte
/// name was two four-megabyte kernel allocations for a file nothing can name.
///
/// `flags` is narrowed to 32 bits first because the syscall's argument is an
/// `unsigned int`: the bits above it never reached `memfd_create` on Linux, so
/// they cannot be rejected here either.
pub fn memfd_args(name: &str, flags: usize) -> LxResult<usize> {
    const MFD_ALL_FLAGS: usize =
        MFD_CLOEXEC | MFD_ALLOW_SEALING | MFD_NOEXEC_SEAL | MFD_EXEC | MFD_HUGETLB;

    let flags = flags & u32::MAX as usize;
    // The size encoding in bits 26..31 only goes with `MFD_HUGETLB`, and
    // only 2 MiB pages are there.
    let flags = if flags & MFD_HUGETLB != 0 {
        if !crate::hugetlb::size_ok(flags) {
            return Err(LxError::EINVAL);
        }
        flags & !(0x3f << 26)
    } else {
        flags
    };
    if flags & !MFD_ALL_FLAGS != 0 {
        return Err(LxError::EINVAL);
    }
    // "executable" and "sealed shut against ever becoming executable" are not
    // two requests that can both be granted.
    if flags & MFD_EXEC != 0 && flags & MFD_NOEXEC_SEAL != 0 {
        return Err(LxError::EINVAL);
    }
    if name.len() > MFD_NAME_MAX_LEN {
        return Err(LxError::EINVAL);
    }
    Ok(flags)
}

pub fn new_memfd(name: &str, flags: usize) -> LxResult<Arc<File>> {
    use rcore_fs::vfs::FileType;
    let flags = memfd_args(name, flags)?;

    let root = MEMFD_FS.root_inode();
    let seq = MEMFD_SEQ.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    // The user's name is the path the fd shows (`/memfd:<name>`), not this
    // hidden entry's: with it in, a name of `MFD_NAME_MAX_LEN` bytes made
    // an entry past `NAME_MAX`, which the ramfs refuses.
    let backing = alloc::format!(".memfd.{}", seq);
    let inode = if flags & MFD_HUGETLB != 0 {
        super::hugetlbfs::internal_file()?
    } else {
        let inode = root.create(&backing, FileType::File, 0o600)?;
        // Detach the directory entry: the open fd is the sole owner now, so a
        // close frees the RAM and nothing can resolve the (hidden) name.
        let _ = root.unlink(&backing);
        inode
    };
    {
        // Never allocate while holding the registry lock: a Vec growth OOMing
        // under it self-deadlocks the OOM reporter (which takes this lock).
        // Grow by building a bigger buffer OUTSIDE the lock and swapping it in
        // (drain+extend under the lock is a plain memcpy, no allocation).
        // Linux: a memfd created WITHOUT MFD_ALLOW_SEALING starts out sealed
        // shut, so no seal can ever be added to it.
        let initial = if flags & (MFD_ALLOW_SEALING | MFD_NOEXEC_SEAL) != 0 {
            0
        } else {
            F_SEAL_SEAL
        };
        let mut elem = Some((seq, alloc::sync::Arc::downgrade(&inode), initial, 0));
        loop {
            let cap = {
                let mut live = MEMFD_LIVE.lock();
                if live.len() >= MEMFD_PRUNE_AT.load(core::sync::atomic::Ordering::Relaxed) {
                    prune_dead_memfds(&mut live);
                }
                if live.len() < live.capacity() {
                    live.push(elem.take().unwrap());
                    break;
                }
                live.capacity()
            };
            let mut spare = Vec::with_capacity((cap * 2).max(64));
            let mut live = MEMFD_LIVE.lock();
            if live.len() < spare.capacity() {
                spare.extend(live.drain(..));
                spare.push(elem.take().unwrap());
                *live = spare;
                break;
            }
            // Raced with another grower that filled even the doubled size;
            // retry with the fresh capacity.
        }
    }

    // `memfd_create` sets `O_LARGEFILE` on the file itself, as `open` does.
    let mut open_flags = OpenFlags::RDWR | OpenFlags::LARGEFILE;
    if flags & MFD_CLOEXEC != 0 {
        open_flags |= OpenFlags::CLOEXEC;
    }
    Ok(File::new(
        inode,
        open_flags,
        alloc::format!("/memfd:{name}"),
    ))
}

#[cfg(test)]
#[path = "memfd_registry_tests.rs"]
mod memfd_registry_tests;

#[cfg(test)]
#[path = "memfd_seal_tests.rs"]
mod memfd_seal_tests;

#[cfg(test)]
#[path = "memfd_args_tests.rs"]
mod memfd_args_tests;
