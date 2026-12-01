//! Linux file objects

mod block_mount;
mod btrfs_mount;
pub(crate) mod dcache;
pub mod devfs;
mod dmabuf;
mod eclipsefs_ioctl;
mod eclipsefs_mount;
pub(crate) mod epoll;
/// System-wide `epoll_wait(2)` usage counters, for `/proc/perf/kernel`.
pub use epoll::stats as epoll_stats;
mod drm_bring_up;
mod eventfd;
mod file;
mod flagged_fs;
pub mod flock;
mod fstab_line;
mod handle_fd;
pub mod hunter_config;
pub mod hunter_feeds;
pub(crate) mod inotify;
pub mod ioctl;
mod kbd_layout;
mod late_root;
mod mount_ops;
mod mount_state;
mod mountinfo;
pub mod nfs;
mod perf;
mod pidfd;
mod pipe;
mod proc_self;
mod procfs;
mod pseudo;
pub mod pty;
pub mod rcore_fs_wrapper;
pub mod record_lock;
mod search;
pub mod served;
mod signalfd;
pub mod stdio;
mod syncobj_eventfd;
mod syncobj_file;
mod sysfs;
mod timerfd;
mod yielding;

#[cfg(feature = "mock-disk")]
pub mod mock;

#[cfg(feature = "mock-disk")]
/// Start simulating the disk
pub fn mocking_block(initrd: &'static mut [u8]) -> ! {
    mock::mocking(initrd)
}

#[cfg(feature = "mock-disk")]
/// Drivers for the mock disk
pub fn mock_block() -> mock::MockBlock {
    mock::MockBlock::new()
}

use alloc::{
    boxed::Box, collections::BTreeMap, string::String, string::ToString, sync::Arc, vec::Vec,
};
use core::convert::TryFrom;

use async_trait::async_trait;
use lazy_static::lazy_static;
use lock::Mutex;

use kernel_hal::drivers;
use rcore_fs::vfs::{FileSystem, FileType, INode, Result, Walked};
use rcore_fs_devfs::{
    special::{FullINode, NullINode, ZeroINode},
    DevFS, DevINode,
};
use rcore_fs_mountfs::{MNode, MountFS};
use rcore_fs_ramfs::RamFS;

lazy_static! {
    pub(crate) static ref DEVFS_ROOT: Mutex<Option<Arc<DevINode>>> = Mutex::new(None);
}

#[cfg(test)]
lazy_static! {
    /// The one `/dev` of the whole test binary, kept alive. See
    /// [`devfs_root_once`] for why there is only one.
    static ref TEST_DEVFS: Mutex<Option<(Arc<DevFS>, Arc<DevINode>)>> = Mutex::new(None);
}
use zircon_object::{object::KernelObject, vm::VmObject};

use crate::error::{LxError, LxResult};

/// A file offset as userspace supplied it, or `EINVAL`.
///
/// `off_t` is **signed** in the uAPI, but the syscall ABI hands arguments
/// over as raw machine words, so a negative offset arrives with its sign bit
/// set and reads as an enormous positive number. Linux checks `pos < 0` and
/// returns `EINVAL` before it touches the file; without that check a
/// `pwrite(fd, buf, 1, -1)` reaches the filesystem as an offset of
/// 2^64 - 1, and the filesystem below will try to honour it.
pub fn user_offset(raw: u64) -> LxResult<u64> {
    if (raw as i64) < 0 {
        Err(LxError::EINVAL)
    } else {
        Ok(raw)
    }
}

/// A file length as userspace supplied it, or `EINVAL`. Same reasoning as
/// [`user_offset`]: `ftruncate(fd, -1)` would otherwise ask the filesystem
/// to grow the file to sixteen exabytes.
pub fn user_len(raw: usize) -> LxResult<usize> {
    if (raw as isize) < 0 {
        Err(LxError::EINVAL)
    } else {
        Ok(raw)
    }
}

/// The exclusive end of a `[offset, offset + len)` window userspace named
/// with an `off_t` and a count, or an error.
///
/// [`user_offset`] alone is not enough once a syscall *walks* a window rather
/// than touching one position: `copy_file_range(2)` and `sendfile(2)` advance
/// the offset by what they copied, and an offset that is a valid `off_t` on
/// its own can still leave `off_t` before the copy ends. Linux checks both,
/// with two different errnos (`generic_copy_file_checks`):
///
/// ```c
/// if (unlikely(pos_in < 0 || pos_out < 0))                     return -EINVAL;
/// if (unlikely((pos_in + count) < pos_in ||
///              (pos_out + count) < pos_out))                   return -EOVERFLOW;
/// ```
///
/// The wrap test is Linux's exactly, and it is **not** a ceiling of
/// `i64::MAX`. A ceiling there would be stricter than Linux:
/// `copy_file_range(in, &0, out, &0, SIZE_MAX, 0)` -- "copy everything" --
/// passes the wrap test, and `generic_copy_file_checks` then shortens the
/// count to what the input holds before `rw_verify_area` ever sees it. The
/// offset is already non-negative by then, so what the wrap test actually
/// catches is a `count` with its top bit set: the same signed-argument hole
/// again, this time in the length.
///
/// `sendfile` is stricter than this and has to say so itself:
/// `do_sendfile` calls `rw_verify_area` on the count as given, and that
/// refuses `(ssize_t) count < 0` with `EINVAL`, so `sendfile(.., SIZE_MAX)`
/// is `EINVAL` on Linux and `SSIZE_MAX` is the idiom that works there (it is
/// clamped to `MAX_RW_COUNT` after the check). `sys_sendfile` adds
/// [`user_len`] for that.
pub fn user_offset_end(offset: u64, len: usize) -> LxResult<u64> {
    let offset = user_offset(offset)?;
    offset.checked_add(len as u64).ok_or(LxError::EOVERFLOW)
}

use crate::net::Socket;
use crate::process::LinuxProcess;
use devfs::RandomINode;
/// What opening a `/proc/<pid>` file asks beyond its mode.
pub use procfs::open_check as proc_open_check;
use procfs::ProcFS;
use pseudo::Pseudo;
use sysfs::SysFS;

pub use dmabuf::{
    sync_file_usage, DmaBuf, DMA_BUF_IOCTL_EXPORT_SYNC_FILE, DMA_BUF_IOCTL_IMPORT_SYNC_FILE,
};
pub use eclipsefs_ioctl::{
    eclipsefs_atomic_write_unit, eclipsefs_copy_reflink, eclipsefs_fallocate, eclipsefs_ioctl,
    eclipsefs_seek, eclipsefs_xattr, is_vfs_clone_ioctl, FsIoctlContext, XattrReply, XattrRequest,
    EFS_IOC_RECEIVE, FICLONE, FICLONERANGE, FIDEDUPERANGE, FS_IOC_FIEMAP,
};
pub use epoll::{Epoll, EpollEvent};
pub use proc_self::{fd_permission, FdObject};
pub(crate) use search::Searches;
pub use search::{set_mode, Walker};

/// If `f` is a DRM-related fd (a /dev/dri device File, a PRIME dma-buf, or
/// an exported syncobj), return a short description for diagnostics; None
/// otherwise.
///
/// Used by the fd close paths to make every removal of a DRM fd visible on the
/// console: the labwc bring-up failed with a PRIME ioctl arriving on an fd
/// that was NOT in the fd table, and without close-side logging it is
/// undecidable who removed it (or which process the stale number belonged to).
pub fn drm_fd_desc(f: &alloc::sync::Arc<dyn FileLike>) -> Option<alloc::string::String> {
    if f.downcast_ref::<DmaBuf>().is_some() {
        return Some(alloc::string::String::from("dmabuf"));
    }
    if let Some(s) = f.downcast_ref::<SyncobjHandle>() {
        return Some(alloc::format!("syncobj(handle={})", s.handle));
    }
    if let Some(file) = f.downcast_ref::<File>() {
        let p = file.path();
        if p.starts_with("/dev/dri") {
            return Some(p.clone());
        }
    }
    None
}
pub use eventfd::{wait_for_write_room, EventFd};
pub use file::{
    cache_truncate, fs_grow_error, sync_shared_file_vmo, File, OpenFlags, PollEvents, SeekFrom,
    WriteTurn,
};
pub use handle_fd::HandleFd;
pub use inotify::{inotify_mask_contradiction, inotify_watch_lookup, Inotify, WatchLookup};
pub use perf::{sample_user as perf_sample_user, PerfEvent};
pub use pidfd::{PidFd, PIDFD_THREAD};
pub use pipe::{FifoPartner, Pipe, PIPE_BUF, PIPE_DEFAULT_CAPACITY};
pub use rcore_fs::vfs::{self, PollStatus};
pub use signalfd::SignalFd;
pub use stdio::{STDIN, STDOUT};
pub use syncobj_eventfd::{init as syncobj_eventfd_init, register as register_syncobj_eventfd};
pub use syncobj_file::SyncobjHandle;
pub use timerfd::TimerFd;

#[derive(Clone)]
struct MountEntry {
    /// Its number in `/proc/<pid>/mountinfo`, given once when it is recorded
    /// and never again to another mount.
    id: usize,
    /// The number of the mount it was put on: see [`mountinfo::parent_of`].
    parent: usize,
    source: String,
    target: String,
    /// The directory of its filesystem it shows, `/` for the whole of it: a
    /// bind of a directory inside a mount shows only that directory.
    root: String,
    fstype: String,
    options: String,
    state: Arc<mount_state::MountState>,
    /// Whether the kernel mounted a filesystem for it. A pseudo-filesystem
    /// `mount(2)` acknowledges without mounting, and `/dev/shm`, which lives
    /// inside devfs, are lines only: unmounting one takes the line and
    /// touches no tree.
    backed: bool,
}

lazy_static! {
    static ref MOUNT_TABLE: Mutex<Vec<MountEntry>> = Mutex::new(Vec::new());
}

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
const MEMFD_PRUNE_MIN: usize = 64;

/// Drop the entries whose inode is gone and re-arm the threshold. Runs under
/// the registry lock and allocates nothing (`retain` works in place), which
/// is the rule for that lock: see `new_memfd`.
fn prune_dead_memfds(live: &mut Vec<MemfdEntry>) {
    live.retain(|(_, w, _)| w.strong_count() > 0);
    MEMFD_PRUNE_AT.store(
        (live.len() * 2).max(MEMFD_PRUNE_MIN),
        core::sync::atomic::Ordering::Relaxed,
    );
}

/// One live memfd: its creation sequence, a weak ref to its inode, and its
/// seals.
///
/// Seals belong to the file, not to a descriptor: `dup`, `fork` and an fd sent
/// over `SCM_RIGHTS` must all observe the same set, which is why they live
/// beside the inode here rather than in the `File`.
type MemfdEntry = (usize, alloc::sync::Weak<dyn INode>, u32);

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
        .find_map(|(_, w, seals)| w.upgrade().filter(|i| same_inode(i, inode)).map(|_| *seals))
}

/// Whether `inode` can be a memfd at all: a regular file of [`MEMFD_FS`].
///
/// Asked before the registry is walked, because the walk is the expensive
/// part -- the global lock and one `Weak::upgrade` per live memfd -- and
/// `memfd_write_allowed` puts it on the `write_at` chokepoint of EVERY file.
/// A desktop keeps hundreds of memfds alive (a `wl_shm` pool per window, a
/// segment per Firefox IPC message), and with 256 of them a one-byte write to
/// `/dev/null` cost 2.2 us against 51 ns with none (`benches/vfs.rs`,
/// `pwrite_dev_null*`). `fs()` is only asked of a regular file, for the reason
/// `cache_key` gives: a devfs inode answers it with `unimplemented!()`.
fn is_memfd_inode(inode: &Arc<dyn INode>) -> bool {
    match inode.metadata() {
        Ok(md) if md.type_ == FileType::File => {}
        _ => return false,
    }
    let fs = inode.fs();
    Arc::as_ptr(&fs) as *const () == Arc::as_ptr(&*MEMFD_FS) as *const ()
}

/// Add seals to a memfd, with Linux's rules: unknown bits and non-memfds are
/// `EINVAL`, and a file already carrying `F_SEAL_SEAL` refuses everything with
/// `EPERM`.
pub fn memfd_add_seals(inode: &Arc<dyn INode>, add: u32) -> LxResult {
    if add & !F_SEAL_ALL != 0 {
        return Err(LxError::EINVAL);
    }
    let mut live = MEMFD_LIVE.lock();
    for (_, w, seals) in live.iter_mut() {
        match w.upgrade() {
            Some(i) if same_inode(&i, inode) => {
                if *seals & F_SEAL_SEAL != 0 {
                    return Err(LxError::EPERM);
                }
                *seals |= add;
                return Ok(());
            }
            _ => {}
        }
    }
    Err(LxError::EINVAL)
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
    let count = live.iter().filter(|(_, w, _)| w.strong_count() > 0).count();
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
    live.retain(|(_, w, _)| w.strong_count() > 0);
    let mut bytes = 0usize;
    let count = live.len();
    for (_, w, _) in live.iter() {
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
        live.iter().filter(|(_, w, _)| w.strong_count() > 0).count(),
    );
    warn!("[memfd] created={} live={}", created, count);
    for (seq, w, _) in live.iter().rev().take(max) {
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

lazy_static! {
    /// Writable ramfs exposed as the `/dev/shm` directory so POSIX `shm_open()`
    /// can create files there (e.g. wlroots' xkb keymap fd). It is inserted
    /// straight into devfs (not mounted via MountFS): `/dev/*` lookups take the
    /// `lookup_virtual_fs` fast path, which resolves against the raw `DEVFS_ROOT`
    /// and never consults the MountFS overlay — so a RamFS *mounted* on a devfs
    /// `shm` dir would be invisible. Kept alive for the kernel's lifetime so the
    /// inodes' `Weak<RamFS>` back-refs always upgrade.
    static ref DEV_SHM_FS: Arc<RamFS> = RamFS::new();
}

/// Create an anonymous in-RAM file for `memfd_create(2)`. The inode lives in a
/// hidden ramfs and is immediately unlinked, so it has no name in any mounted
/// namespace and is freed once the last fd referring to it closes — while
/// `mmap`/`ftruncate`/`read`/`write` reuse the regular-file machinery. Wayland
/// (`os_create_anonymous_file`), wlroots and Mesa use this to share xkb keymaps
/// and shm pools.
/// `memfd_create(2)` flags. `MFD_HUGETLB` is refused (`EINVAL`): there are
/// no huge pages to back the file with — same answer as `MAP_HUGETLB` /
/// `SHM_HUGETLB` here. `MFD_NOEXEC_SEAL` implies sealing is available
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
    const MFD_ALL_FLAGS: usize = MFD_CLOEXEC | MFD_ALLOW_SEALING | MFD_NOEXEC_SEAL | MFD_EXEC;

    let flags = flags & u32::MAX as usize;
    // No hugepage pool. Accepting `MFD_HUGETLB` used to hand back a normal
    // ramfs memfd, so a probe thought it got huge pages (same trap as
    // `MAP_HUGETLB` / `SHM_HUGETLB` before those were refused). The size
    // encoding in bits 26..31 is only meaningful with that bit, so it falls
    // out of the allowed mask with it.
    if flags & MFD_HUGETLB != 0 {
        return Err(LxError::EINVAL);
    }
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
    let backing = alloc::format!(".memfd.{}.{}", seq, name);
    let inode = root.create(&backing, FileType::File, 0o600)?;
    // Detach the directory entry: the open fd is the sole owner now, so a close
    // frees the RAM and nothing can resolve the (hidden) name.
    let _ = root.unlink(&backing);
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
        let mut elem = Some((seq, alloc::sync::Arc::downgrade(&inode), initial));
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

fn reset_mount_table() {
    MOUNT_TABLE.lock().clear();
}

/// True for a root pivoted onto an installed block-device filesystem
/// (EclipseFS, the default, or btrfs) rather than the boot medium.
fn is_installed_block_root(root_fstype: &str) -> bool {
    matches!(root_fstype, "eclipsefs" | "btrfs")
}

/// Resolve a top-level mount directory on the pivoted block-device root
/// (EclipseFS/btrfs) without `MNode::find` overlay/metadata overhead (VBox disk
/// boot).
fn boot_resolve_mount_dir(
    rootfs: &Arc<MountFS>,
    root: &Arc<MNode>,
    name: &str,
    mode: u32,
) -> Arc<MNode> {
    warn!("[boot] lookup /{} on backing", name);
    if let Ok(inode) = rootfs.inner_fs().root_inode().find(name) {
        warn!("[boot] found /{}", name);
        return MNode::from_backing(rootfs.clone(), inode);
    }
    warn!("[boot] mkdir /{}", name);
    root.create(name, FileType::Dir, mode)
        .expect("failed to mkdir")
}

fn resolve_mount_dir(
    rootfs: &Arc<MountFS>,
    root: &Arc<MNode>,
    root_fstype: &str,
    name: &str,
    mode: u32,
) -> Arc<MNode> {
    if is_installed_block_root(root_fstype) {
        boot_resolve_mount_dir(rootfs, root, name, mode)
    } else {
        root.find(true, name).unwrap_or_else(|_| {
            root.create(name, FileType::Dir, mode)
                .expect("failed to mkdir")
        })
    }
}

/// Walk `rel` from `root`, creating missing directories, and mount a fresh
/// RamFS on the last component. PulseAudio `--system` chowns `/var/run/pulse`
/// and `/var/lib/pulse` before dropping to user `pulse`; on a squashfs live
/// root those paths are EROFS and the daemon exits in ~150 ms (eclipse-init
/// then reports a crash loop). Userspace `mount -t tmpfs` is a no-op here, so
/// the kernel has to install the ramfs.
fn mount_ramfs_at(root: &Arc<MNode>, rel: &str, target: &str) {
    let mut cur = root.clone();
    let comps: Vec<&str> = rel.split('/').filter(|s| !s.is_empty()).collect();
    for (i, comp) in comps.iter().enumerate() {
        let last = i + 1 == comps.len();
        cur = match cur.find(true, comp) {
            Ok(n) => n,
            Err(_) => match cur.create(comp, FileType::Dir, 0o755) {
                Ok(n) => n,
                Err(e) => {
                    warn!("[boot] mkdir /{rel}: {e:?}");
                    return;
                }
            },
        };
        if last {
            match cur.mount(RamFS::new()) {
                Ok(_) => {
                    register_mount("tmpfs", target, "tmpfs", &tmpfs_mount_opts(), None);
                    warn!("[boot] tmpfs on {target}");
                }
                Err(e) => warn!("[boot] mount {target} failed: {e:?}"),
            }
        }
    }
}

/// The audio devices in ALSA card order: the order `/dev/snd/controlC<n>` +
/// `pcmC<n>D0p` and `/dev/dsp<n>` are created in (best `default_score` first,
/// probe order as the tie-break). Every consumer that labels a device with a
/// card number must use this, not `all_audio()`'s raw probe order: on a
/// dual-GPU board the Intel PCH codec probed first while the NVIDIA HDMI codec
/// with the monitor scored as `hw:0`, and `/proc/gpusnd`'s "card 0" block then
/// described a different device than `/dev/snd/pcmC0D0p` played to.
pub(crate) fn audio_cards_alsa_order() -> Vec<Arc<dyn zcore_drivers::scheme::AudioScheme>> {
    let guard = drivers::all_audio().as_vec();
    let mut v: Vec<(i32, usize, _)> = guard
        .iter()
        .cloned()
        .enumerate()
        .map(|(i, a)| (a.default_score(), i, a))
        .collect();
    v.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    v.into_iter().map(|(_, _, a)| a).collect()
}

/// The card number the kernel's first audio card took at boot
/// ([`choose_first_kernel_card`]), for whoever labels its cards later
/// (`/proc/gpusnd`).
static FIRST_KERNEL_CARD: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// The card number the kernel's first audio card takes.
pub(crate) fn first_kernel_audio_card() -> usize {
    FIRST_KERNEL_CARD.load(core::sync::atomic::Ordering::Relaxed)
}

/// What `HdaInner::default_score` (`drivers/src/audio/hda.rs`) gives a card whose
/// HDMI/DP pin has a display that hears it (present: 2, HDMI/DP and
/// present: 4).
const LIVE_HDMI_SCORE: i32 = 6;

/// Which card number the kernel's first audio card takes, once at boot:
/// `best_score` is that card's `default_score`, `left_to_userspace` what
/// the buses left to userspace, as `/proc/udrivers` lists it.
///
/// With no HD Audio controller left to userspace, 0. With one (the board's
/// codec, served by `udrv-hda`), the kernel's card is still card 0 when it
/// is a GPU's HDMI/DP with a display that hears it -- the default the user
/// wants, and the one the kernel's own ordering had -- and `udrv-hda` takes
/// the next free card (1); else the kernel's cards start at 1 and the
/// board's codec is card 0, as Linux numbers it. Either way the two never
/// ask for the same names: when they did, `udrv-hda` died at every start
/// with `dev_serve /dev/dsp: -26`.
fn choose_first_kernel_card<S: AsRef<str>>(
    left_to_userspace: &[S],
    best_score: Option<i32>,
) -> usize {
    let served = left_to_userspace
        .iter()
        .any(|left| left.as_ref().starts_with("hda@"));
    let live_hdmi = best_score.is_some_and(|s| s >= LIVE_HDMI_SCORE);
    usize::from(served && !live_hdmi)
}

#[cfg(test)]
mod first_card_tests {
    use super::choose_first_kernel_card as first;

    #[test]
    fn a_monitor_that_hears_keeps_card_0_else_the_served_codec_has_it() {
        let served = ["e1000e@0", "hda@1", "ahci@0"];
        // The NVIDIA HDMI pin with a monitor: present + HDMI + ELD = 7.
        assert_eq!(first(&served, Some(7)), 0);
        assert_eq!(first(&served, Some(6)), 0);
        // No display on it: the board's codec is card 0.
        assert_eq!(first(&served, Some(1)), 1);
        assert_eq!(first(&served, None), 1);
        // Nothing served: the kernel's cards start at 0 whatever they are.
        assert_eq!(first(&["e1000e@0", "ahci@0"], Some(0)), 0);
        assert_eq!(first::<&str>(&[], None), 0);
    }
}

/// Where udev's database is (`/run/udev/data`, and the `seat` and `seat0`
/// tags), for the records of input devices a process serves.
struct UdevInputDirs {
    data: Arc<dyn INode>,
    seat: Option<Arc<dyn INode>>,
    seat0: Option<Arc<dyn INode>>,
}

lazy_static! {
    static ref UDEV_INPUT_DIRS: Mutex<Option<UdevInputDirs>> = Mutex::new(None);
}

/// The record udev would write for `/dev/input/event<id>`, a device a
/// process serves (`devfs::served::input`): its `ID_INPUT_*` properties,
/// from what it can report, as the boot writes them for the kernel's own.
pub(crate) fn udev_input_record(id: usize, caps: &devfs::served::input::Caps) {
    use rcore_fs::vfs::FileType;
    let dirs = UDEV_INPUT_DIRS.lock();
    let Some(dirs) = dirs.as_ref() else {
        return;
    };
    let mut body = String::from("I:1\n");
    for line in sysfs::input_class_props(&|c| caps.has_key(c), &|c| caps.has_rel(c), &|c| {
        caps.has_abs(c)
    })
    .lines()
    {
        body.push_str("E:");
        body.push_str(line);
        body.push('\n');
    }
    body.push_str("G:seat\nQ:seat\nV:1\n");
    let name = alloc::format!("c13:{}", 64 + id);
    match dirs.data.create(&name, FileType::File, 0o644) {
        Ok(f) => {
            let _ = f.write_at(0, body.as_bytes());
        }
        Err(e) => warn!("udev db {}: {:?}", name, e),
    }
    for tag in dirs.seat.iter().chain(dirs.seat0.iter()) {
        let _ = tag.create(&name, FileType::File, 0o644);
    }
}

/// Its server is gone: take its record away.
pub(crate) fn udev_input_forget(id: usize) {
    let dirs = UDEV_INPUT_DIRS.lock();
    let Some(dirs) = dirs.as_ref() else {
        return;
    };
    let name = alloc::format!("c13:{}", 64 + id);
    let _ = dirs.data.unlink(&name);
    for tag in dirs.seat.iter().chain(dirs.seat0.iter()) {
        let _ = tag.unlink(&name);
    }
}

/// Record a mount in the table `/proc/mounts` is read from.
///
/// `state` is the live [`MountState`](mount_state::MountState) the mounted
/// filesystem is already wrapped in, when there is one. When there is not --
/// every pseudo-filesystem the kernel provides itself -- the state is built
/// **from the very options string being recorded**, so the line a program
/// reads and the behaviour it gets come from one place. They did not before:
/// `/dev`, `/tmp`, `/run`, `/proc` and `/sys` have always been registered
/// `nosuid` and given a state that had never heard of the word.
pub(crate) fn register_mount(
    source: &str,
    target: &str,
    fstype: &str,
    options: &str,
    state: Option<Arc<mount_state::MountState>>,
) {
    record_mount(
        &mut MOUNT_TABLE.lock(),
        new_mount_entry(source, target, fstype, options, state),
    );
}

/// [`register_mount`] for a mount the kernel records and does not make: see
/// [`MountEntry::backed`].
pub(crate) fn register_line(source: &str, target: &str, fstype: &str, options: &str) {
    record_mount(
        &mut MOUNT_TABLE.lock(),
        line_entry(source, target, fstype, options),
    );
}

/// The entry [`register_line`] records.
fn line_entry(source: &str, target: &str, fstype: &str, options: &str) -> MountEntry {
    MountEntry {
        backed: false,
        ..new_mount_entry(source, target, fstype, options, None)
    }
}

/// Put `entry` in `mounts`, on the mount it goes on.
fn record_mount(mounts: &mut Vec<MountEntry>, mut entry: MountEntry) {
    entry.parent = mountinfo::parent_of(&entry.target, mounts.iter());
    mounts.push(entry);
}

/// The entry `register_mount` records, built apart from the table so that the
/// part worth checking -- that a mount with no live state gets one read from
/// the very options being recorded -- can be checked without mounting.
fn new_mount_entry(
    source: &str,
    target: &str,
    fstype: &str,
    options: &str,
    state: Option<Arc<mount_state::MountState>>,
) -> MountEntry {
    MountEntry {
        id: mountinfo::next_id(),
        parent: mountinfo::ROOT_PARENT,
        source: source.to_string(),
        target: target.to_string(),
        root: String::from("/"),
        fstype: fstype.to_string(),
        options: options.to_string(),
        state: state.unwrap_or_else(|| Arc::new(mount_state::MountState::from_options(0, options))),
        backed: true,
    }
}

/// The source, type, root and options a bind of `path` shows: the source,
/// type and options of the mount `path` is on, the top one at the longest
/// mount point holding it as [`mountinfo::parent_of`] finds it, and that
/// mount's root with the rest of `path` after it: with `/tmp/d` bound at
/// `/b`, a bind of `/b/x` shows `/d/x` of the filesystem at `/tmp`.
fn origin_in(mounts: &[MountEntry], path: &str) -> Option<(String, String, String, String)> {
    let path = normalize_mount_target(path);
    let on = mounts
        .iter()
        .filter(|m| path_is_under(&path, &m.target))
        .max_by_key(|m| m.target.len())?;
    let inside = match on.target.as_str() {
        "/" => path.as_str(),
        target => &path[target.len()..],
    };
    let root = match inside {
        "" | "/" => on.root.clone(),
        _ if on.root == "/" => String::from(inside),
        _ => alloc::format!("{}{}", on.root, inside),
    };
    Some((
        on.source.clone(),
        on.fstype.clone(),
        root,
        on.options.clone(),
    ))
}

/// Whether a mount is recorded at `target`, and if so whether the top one
/// there is [`MountEntry::backed`].
fn top_backed(mounts: &[MountEntry], target: &str) -> Option<bool> {
    let target = normalize_mount_target(target);
    mounts
        .iter()
        .rev()
        .find(|m| m.target == target)
        .map(|m| m.backed)
}

/// What an `umount` of a point takes down: the top mount there and, for a
/// lazy one, every mount under it.
struct Unmount {
    /// Whether the top one is [`MountEntry::backed`].
    backed: bool,
    /// The lines that go.
    ids: Vec<usize>,
}

/// What an `umount` of `target` takes down, read off `mounts`.
///
/// It used to drop every line at the point, so where init had mounted over
/// one of the kernel's, one `umount` took both lines and left a filesystem
/// mounted with none.
fn unmount_in(mounts: &[MountEntry], target: &str, detach: bool) -> LxResult<Unmount> {
    let target = normalize_mount_target(target);
    // Every process's root, whatever the table says: Linux answers `EBUSY`.
    if target == "/" {
        return Err(LxError::EBUSY);
    }
    let top = mounts
        .iter()
        .rev()
        .find(|m| m.target == target)
        .ok_or(LxError::EINVAL)?;
    let mut ids = descendants(mounts, top.id);
    // `do_umount`: a mount with others on it is busy, unless the caller asked
    // for the lot to go (`MNT_DETACH`, `umount -l`).
    if !ids.is_empty() && !detach {
        return Err(LxError::EBUSY);
    }
    ids.push(top.id);
    Ok(Unmount {
        backed: top.backed,
        ids,
    })
}

/// The ids of every mount hung under the mount `id`, however deep.
fn descendants(mounts: &[MountEntry], id: usize) -> Vec<usize> {
    let mut found = Vec::new();
    let mut parents = alloc::vec![id];
    while let Some(parent) = parents.pop() {
        for m in mounts.iter().filter(|m| m.parent == parent) {
            found.push(m.id);
            parents.push(m.id);
        }
    }
    found
}

pub(crate) fn remount_flags(target: &str, flags: usize, data: &str) -> LxResult<()> {
    remount_entry(&mut MOUNT_TABLE.lock(), target, flags, data)
}

/// `mount -o remount`, over the table it is given.
fn remount_entry(
    mounts: &mut [MountEntry],
    target: &str,
    flags: usize,
    data: &str,
) -> LxResult<()> {
    let target = normalize_mount_target(target);
    // The top one where several are stacked, as `do_remount` takes the mount
    // the path leads to, and as the flags are read: init mounts `/proc`,
    // `/sys`, `/dev`, `/run` and `/tmp` over the kernel's own, and a remount
    // that went to the one underneath changed a line and nothing else.
    let entry = mounts
        .iter_mut()
        .rev()
        .find(|m| m.target == target)
        .ok_or(LxError::EINVAL)?;
    // A filesystem opened read-only stays so: `reconfigure_super` fails
    // rather than say rw over a volume that refuses every write. A
    // `remount,bind` changes only the mount's flags (`do_reconfigure_mnt`),
    // which Linux allows, and the filesystem still refuses the write.
    if entry.state.is_opened_read_only()
        && flags & mount_state::MS_BIND == 0
        && !mount_state::flags_read_only(flags, data)
    {
        return Err(LxError::EROFS);
    }
    // `do_remount()` sets the mount's attributes from the flags it was given,
    // so a remount REPLACES the options rather than adding to them -- which is
    // why `mount -o remount` reads the current line out of `/proc/mounts` and
    // passes the whole set back. Both bits move together with the line.
    entry.state.apply_options(flags, data);
    entry.options = mount_state::build_options_string(flags, data);
    Ok(())
}

/// `MS_MOVE`, over the table it is given.
fn move_entry(mounts: &mut [MountEntry], old_target: &str, new_target: &str) -> LxResult<()> {
    let old_target = normalize_mount_target(old_target);
    let new_target = normalize_mount_target(new_target);
    let at = mounts
        .iter()
        .rposition(|m| m.target == old_target)
        .ok_or(LxError::EINVAL)?;
    // It hangs from whatever is at its new place now (`attach_mnt`), and it
    // cannot be its own parent.
    let parent = mountinfo::parent_of(
        &new_target,
        mounts
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != at)
            .map(|(_, m)| m),
    );
    // What hangs under it goes with it (`attach_recursive_mnt`), and keeps
    // the place it had under it.
    let below = descendants(mounts, mounts[at].id);
    for m in mounts.iter_mut().filter(|m| below.contains(&m.id)) {
        if let Some(rest) = m.target.strip_prefix(old_target.as_str()) {
            m.target = alloc::format!("{}{}", new_target.trim_end_matches('/'), rest);
        }
    }
    let entry = &mut mounts[at];
    entry.target = new_target;
    entry.parent = parent;
    Ok(())
}

fn normalize_mount_target(path: &str) -> String {
    let path = path.trim();
    if path.is_empty() || path == "/" {
        String::from("/")
    } else {
        String::from(path.trim_end_matches('/'))
    }
}

/// Whether `path` lives on a mount that was mounted `nosuid`.
///
/// Answered from the mount table rather than from the inode, because the inode
/// does not know: the per-mount state rides on the filesystem wrapper, and by
/// the time a lookup has walked through MountFS what comes back is an `MNode`
/// that delegates to it without exposing it. The table is the same record
/// `/proc/mounts` is printed from, so a program that reads `nosuid` there and
/// the kernel that enforces it are reading one thing.
///
/// A relative path matches only the root mount, which is the answer it had
/// before this existed; callers with a `cwd` should make it absolute first.
pub fn path_is_nosuid(path: &str) -> bool {
    mount_flag_at(path, |s| s.is_nosuid())
}

/// Whether `path` lives on a mount that is read-only now (`MS_RDONLY`, or a
/// remount to it): `mnt_want_write()`, which the ioctls that change a
/// filesystem answer `EROFS` for.
pub fn path_is_read_only(path: &str) -> bool {
    mount_flag_at(path, |s| s.is_read_only())
}

/// Whether `execve` must refuse an image at `path`: `path_noexec()`, which
/// `do_open_execat()` answers `EACCES` for.
pub fn path_is_noexec(path: &str) -> bool {
    mount_flag_at(path, |s| s.is_noexec())
}

/// Whether `open` must refuse a device node at `path`: `may_open_dev()`, which
/// `may_open()` answers `EACCES` for.
pub fn path_is_nodev(path: &str) -> bool {
    mount_flag_at(path, |s| s.is_nodev())
}

/// `statfs(2)`'s `f_flags` for the mount `path` is on: `calculate_f_flags()`,
/// `ST_VALID` and that mount's flags.
///
/// Asked of the table, by the rule [`path_is_nosuid`] and its neighbours use,
/// so that what `statfs` says of a mount is what the kernel enforces on it.
/// The filesystem cannot answer: one filesystem can be mounted, or bound, in
/// two places with different flags.
pub fn statfs_flags_at(path: &str) -> usize {
    let mounts = MOUNT_TABLE.lock();
    let on = mount_at(path, mounts.iter().map(|m| (m.target.as_str(), &m.state)));
    mount_state::ST_VALID | on.map_or(0, |state| state.statfs_flags())
}

/// Ask one mount flag of the mount `path` is on.
///
/// One implementation for the three questions, because the part that can be
/// wrong is not the flag -- it is working out which mount a path is on, and
/// three copies of that would be three chances to get it wrong differently.
fn mount_flag_at(path: &str, flag: impl Fn(&mount_state::MountState) -> bool) -> bool {
    let mounts = MOUNT_TABLE.lock();
    mount_flag_from(
        path,
        mounts.iter().map(|m| (m.target.as_str(), flag(&m.state))),
    )
}

/// The rule behind [`path_is_nosuid`] and its two neighbours, over the mount
/// points it is given rather than over the one live table -- so the part that
/// can be wrong (which mount a path is on) can be tested without a test having
/// to mount anything.
fn mount_flag_from<'a>(path: &str, mounts: impl Iterator<Item = (&'a str, bool)>) -> bool {
    mount_at(path, mounts).unwrap_or(false)
}

/// What goes with the mount `path` is on, of the mount points it is given.
///
/// Longest match wins, which is what makes a mount inside another mount mean
/// anything at all; and when two entries name the same mount point, the last
/// registered one does, because that is the one whose filesystem a lookup
/// reaches.
fn mount_at<'a, T>(path: &str, mounts: impl Iterator<Item = (&'a str, T)>) -> Option<T> {
    let path = normalize_mount_target(path);
    mounts
        .filter(|(target, _)| path_is_under(&path, target))
        .max_by_key(|(target, _)| target.len())
        .map(|(_, it)| it)
}

/// Whether `path` is `mount` itself or something inside it.
///
/// The component boundary is the whole of it: a plain `starts_with` puts
/// `/mnthing/x` on the mount at `/mnt`, and the mount it lands on is what
/// decides whether a set-user-ID bit there is honoured.
fn path_is_under(path: &str, mount: &str) -> bool {
    if mount == "/" || path == mount {
        return true;
    }
    path.len() > mount.len() && path.starts_with(mount) && path.as_bytes()[mount.len()] == b'/'
}

/// `/proc/mounts`, and every process's `mounts`: see [`mountinfo::mounts_text`].
pub(crate) fn proc_mounts_content() -> String {
    mountinfo::mounts_text(&MOUNT_TABLE.lock())
}

/// EventBus mask matching a poll interest set: readable/writable as
/// requested, plus error/close — a hangup must always wake a poller
/// regardless of what it asked for (POLLERR/POLLHUP semantics).
pub fn poll_events_to_bus_mask(events: PollEvents) -> crate::sync::Event {
    use crate::sync::Event;
    let mut mask = Event::ERROR | Event::CLOSED;
    if events.wants_read() {
        mask |= Event::READABLE;
    }
    if events.wants_write() {
        mask |= Event::WRITABLE;
    }
    if !events.wants_read() && !events.wants_write() {
        // Error/hup-only interest (or an empty set): any transition may
        // matter to the poller's re-scan.
        mask |= Event::READABLE | Event::WRITABLE;
    }
    mask
}

/// `fstat(2)` metadata for a descriptor with no inode behind it.
///
/// Linux can stat EVERY descriptor: a socket reports `S_IFSOCK`, and the
/// anonymous kernel objects (eventfd, epoll, timerfd, signalfd, inotify) report
/// a regular file on `anon_inodefs`. Answering `EBADF` for those instead is not
/// a small gap -- musl implements `fstat` as `fstatat(fd, "", AT_EMPTY_PATH)`,
/// so it makes `fstat` fail on any socket, and Firefox stats the descriptors it
/// receives over its IPC channels before using them.
///
/// Its `st_dev` is that of the filesystem Linux keeps the object on: pipefs
/// for a pipe, sockfs for a socket, anon_inodefs for the rest. It was 0, the
/// device `/` was on.
pub fn anon_metadata(type_: FileType, inode: usize) -> rcore_fs::vfs::Metadata {
    use rcore_fs::vfs::Timespec;
    lazy_static! {
        static ref PIPEFS_SOCKFS_ANON_INODEFS: [usize; 3] = [
            rcore_fs::vfs::anon_dev(),
            rcore_fs::vfs::anon_dev(),
            rcore_fs::vfs::anon_dev(),
        ];
    }
    let [pipefs, sockfs, anon_inodefs] = *PIPEFS_SOCKFS_ANON_INODEFS;
    rcore_fs::vfs::Metadata {
        dev: match type_ {
            FileType::NamedPipe => pipefs,
            FileType::Socket => sockfs,
            _ => anon_inodefs,
        },
        inode,
        size: 0,
        blk_size: 0,
        blocks: 0,
        atime: Timespec { sec: 0, nsec: 0 },
        mtime: Timespec { sec: 0, nsec: 0 },
        ctime: Timespec { sec: 0, nsec: 0 },
        type_,
        mode: 0o600,
        nlinks: 1,
        uid: 0,
        gid: 0,
        rdev: 0,
    }
}

#[async_trait]
/// Generic file interface
///
/// - Normal file, Directory
/// - Socket
/// - Epoll instance
pub trait FileLike: KernelObject + downcast_rs::DowncastSync {
    /// Returns open flags.
    fn flags(&self) -> OpenFlags;
    /// The flags as `F_GETFL` and `fdinfo` say them: `f_flags`, without what
    /// only mattered while opening ([`OpenFlags::status`]).
    fn status_flags(&self) -> OpenFlags {
        self.flags().status()
    }
    /// `fstat(2)` metadata. The default describes an anonymous kernel object,
    /// which is what `fstat` reports for eventfd/epoll/timerfd/signalfd on
    /// Linux; descriptors with something better to say (a file's inode, a
    /// socket's `S_IFSOCK`) override it.
    fn metadata(&self) -> LxResult<rcore_fs::vfs::Metadata> {
        Ok(anon_metadata(FileType::File, self.id() as usize))
    }
    /// `readlink` of `/proc/<pid>/fd/N`: the name Linux's `d_path` gives
    /// the open file. The default serves every socket; a file and each
    /// anonymous object answer with their own.
    fn link_name(&self) -> String {
        proc_self::default_link_name(self.metadata(), self.type_name())
    }
    /// What `/proc/<pid>/fdinfo/N` prints after `pos`, `flags`, `mnt_id` and
    /// `ino`: each kind's `show_fdinfo`. Nothing, for one that has none.
    fn fdinfo(&self) -> String {
        String::new()
    }
    /// Set open flags.
    fn set_flags(&self, f: OpenFlags) -> LxResult;
    /// read to buffer
    async fn read(&self, buf: &mut [u8]) -> LxResult<usize>;
    /// write from buffer
    fn write(&self, buf: &[u8]) -> LxResult<usize>;
    /// read to buffer at given offset
    async fn read_at(&self, offset: u64, buf: &mut [u8]) -> LxResult<usize>;
    /// write from buffer at given offset. Default: not seekable (`ESPIPE`),
    /// like a pipe/socket — the same answer as [`seek`](Self::seek). It used
    /// to be `ENOSYS`, which told callers the *syscall* was missing.
    fn write_at(&self, _offset: u64, _buf: &[u8]) -> LxResult<usize> {
        Err(LxError::ESPIPE)
    }
    /// reposition the file offset. Default: not seekable (`ESPIPE`), like a
    /// pipe/socket. Seekable objects (regular files, dma-bufs whose size Mesa
    /// probes with `lseek(SEEK_END)`) override this.
    fn seek(&self, _pos: SeekFrom) -> LxResult<u64> {
        Err(LxError::ESPIPE)
    }
    /// `file_can_poll`: whether this file has a poll operation at all.
    /// `epoll_ctl` refuses one that does not with `EPERM`, for every op,
    /// before it looks at anything else about the request; `poll(2)` and
    /// `select(2)` do not refuse it, they report it always ready. Only a
    /// regular file or a directory of an ordinary filesystem says no.
    fn can_epoll(&self) -> bool {
        true
    }
    /// wait for some event on a file descriptor
    fn poll(&self, events: PollEvents) -> LxResult<PollStatus>;
    /// wait for some event on a file descriptor use async
    async fn async_poll(&self, events: PollEvents) -> LxResult<PollStatus>;
    /// Park `waker` to fire on this file's next readiness transition relevant
    /// to `events` (data arriving, buffer space freeing, error/hangup) — a
    /// flat, synchronous registration on the file's event source.
    ///
    /// Returns `None` when this file type has no subscribable event source;
    /// poll/select/epoll must then keep their short re-poll backstop for the
    /// set containing it, exactly as before this method existed. `Some(sub)`
    /// guarantees a wake on the next transition — or an immediate wake when
    /// the events were already pending (the EventBus latches its flags and
    /// fires at subscribe time, making check-then-subscribe race-free) — and
    /// dropping `sub` unregisters the waker.
    ///
    /// This is deliberately NOT `async_poll`: nesting one boxed readiness
    /// future per watched fd inside poll/select/epoll overflowed the
    /// coroutine stack when the desktop started (see `PollFuture` and
    /// `Epoll::wait`).
    fn subscribe_readiness(
        &self,
        events: PollEvents,
        waker: &core::task::Waker,
    ) -> Option<crate::sync::ReadinessSub> {
        let _ = (events, waker);
        None
    }
    /// How many times this file's producer has published readiness *in the
    /// directions `events` names*: the
    /// [`crate::sync::EventBus::seq_for`] of its event source. It moves on
    /// every write to an eventfd, every message to a socket, every pipe write
    /// -- including the ones that find the file already readable.
    ///
    /// `events` is not a filter for tidiness. The whole-bus counter moves for
    /// a publication in *either* direction, and producers publish one
    /// direction to wake waiters on it alone: a unix socket pulses `WRITABLE`
    /// on its peer's bus when a reader drains a full queue, and an eventfd
    /// publishes `WRITABLE` on every `read` that empties it. An `EPOLLIN`
    /// entry measured against that re-reported the readable level
    /// `epoll_wait` had already delivered -- the spin `EPOLLET` exists to
    /// stop.
    ///
    /// This is what `EPOLLET` is measured against. `None` (the default) means
    /// the file has no such counter, and `epoll` keeps reporting it by level
    /// even when edge-triggered: a spurious event costs a wakeup, a missed
    /// one hangs the program.
    fn readiness_seq(&self, events: PollEvents) -> Option<u64> {
        let _ = events;
        None
    }
    /// Park `waker` until this file's producer next publishes an event
    /// relevant to `events`, ignoring the flags already set; or fire at once
    /// if [`FileLike::readiness_seq`] has moved past `seen`. See
    /// [`crate::sync::EventBus::subscribe_edge`]. Offered exactly by the files
    /// that offer `readiness_seq`.
    fn subscribe_edge(
        &self,
        events: PollEvents,
        waker: &core::task::Waker,
        seen: u64,
    ) -> Option<crate::sync::ReadinessSub> {
        let _ = (events, waker, seen);
        None
    }
    /// manipulates the underlying device parameters of special files
    fn ioctl(&self, _request: usize, _arg1: usize, _arg2: usize, _arg3: usize) -> LxResult<usize> {
        Err(LxError::ENOSYS)
    }
    /// True if this fd is an input device node (`/dev/input/mice`, `event*`).
    ///
    /// These are char devices, not terminals, so the generic `TIOCGWINSZ`
    /// fallback must not synthesize a window size for them — otherwise
    /// `isatty()` (implemented in musl as a `TIOCGWINSZ` probe) wrongly
    /// reports a tty, and kdrive/TinyX then treats the mouse as a serial
    /// port and loops forever over serial mouse protocols.
    fn is_input_device(&self) -> bool {
        false
    }
    /// True if this fd is a socket of any family (INET, UNIX, NETLINK,
    /// PACKET, ...).
    ///
    /// poll/select/epoll ask this to decide whether a wait has to pump the
    /// network stack. They used to ask the fd NUMBER instead -- sockets are
    /// handed out from [`crate::net::SOCKET_FD`] (1000) up, so "fd >= 1000"
    /// stood in for "is a socket". That is why the number mattered at all,
    /// and the number is exactly what a process with a small
    /// `RLIMIT_NOFILE` cannot have: PulseAudio drops its own limit to 256
    /// and every socket it asked for was `EMFILE` with three fds open. With
    /// the question asked here instead, a socket that lands on a low
    /// descriptor is still a socket.
    ///
    /// Answered from [`FileLike::as_socket`] and not overridden anywhere, so
    /// there is one definition of "is a socket" and not two: a file that
    /// hands out a `&dyn Socket` IS one. A second, hand-written list is a
    /// list the eighth socket type gets left off -- and the cost of being
    /// left off is a `poll` on that socket that never pumps the stack
    /// underneath it, which is the hardest kind of bug to see.
    fn is_socket(&self) -> bool {
        self.as_socket().is_ok()
    }
    /// True if the underlying inode is a character device (`S_IFCHR`).
    ///
    /// Used to scope tty-ish ioctl fallbacks (e.g. `TIOCGWINSZ`) so pipes,
    /// sockets and regular files get `ENOTTY` instead of a fake success that
    /// makes `isatty()` lie.
    fn is_char_device(&self) -> bool {
        false
    }
    /// True if this fd is a terminal: a VT (`/dev/tty*`, `/dev/console`, the
    /// stdin/stdout of a console shell), the serial UART node or a pty end.
    ///
    /// poll/select use it to recognise the one wait they slow down — a shell
    /// parked in `poll(stdin)` on a *background* VT (see `io_wait_interval`
    /// in linux-syscall). Every other fd, device nodes included, must keep
    /// the fast re-scan: PulseAudio's ALSA sink thread polls `[pcm, timer]`
    /// from a process that is never on the active VT, and demoting that to
    /// 100 ms underran its 108 ms buffer on every wake.
    fn is_terminal(&self) -> bool {
        false
    }
    /// Bytes immediately readable, for `FIONREAD` (`SIOCINQ`/`TIOCINQ`).
    ///
    /// `None` means "I cannot answer", and the request falls through to this
    /// object's own `ioctl`. Linux answers `FIONREAD` per object kind -- a
    /// socket reports its receive queue, a pipe its buffer -- rather than
    /// generically, so this is where each kind says what it has.
    fn readable_bytes(&self) -> Option<usize> {
        None
    }
    /// Whether the peer will send no more: what `EPOLLRDHUP` / `POLLRDHUP`
    /// report (`sk_shutdown & RCV_SHUTDOWN` in Linux's `tcp_poll` and
    /// `unix_poll`). Only stream sockets know; everything else says no, as
    /// a pipe does in Linux.
    ///
    /// nginx tests for it at start (`ngx_epoll_test_rdhup`, a socketpair
    /// whose other end is closed) and, without it, reads every connection
    /// until `EAGAIN`: a keepalive connection whose next request is already
    /// there is served again and again from nginx's posted-event queue, and
    /// the others wait for it with their requests unread.
    fn read_hangup(&self) -> bool {
        false
    }
    /// Returns the [`VmObject`] representing the file with given `offset` and `len`.
    fn get_vmo(&self, _offset: usize, _len: usize) -> LxResult<Arc<VmObject>> {
        Err(LxError::ENOSYS)
    }
    /// Like [`get_vmo`](Self::get_vmo), but for `MAP_SHARED` mappings: every
    /// mapper of the same file must receive the SAME `VmObject`, so stores by
    /// one process are visible to every other mapper (the wl_shm contract —
    /// clients render into a mapped memfd and the compositor reads the pixels
    /// through its own mapping). Returns `(vmo, vmo_offset)`: the vmo may span
    /// the whole file with the caller mapping at `vmo_offset`.
    ///
    /// The default falls back to the per-call snapshot; `File` overrides it
    /// with a per-inode registry.
    fn get_vmo_shared(&self, offset: usize, len: usize) -> LxResult<(Arc<VmObject>, usize)> {
        self.get_vmo(offset, len).map(|vmo| (vmo, 0))
    }
    /// Casting between trait objects, or use crate: cast_trait_object
    fn as_socket(&self) -> LxResult<&dyn Socket> {
        Err(LxError::ENOTSOCK)
    }
}

downcast_rs::impl_downcast!(sync FileLike);

/// file descriptor wrapper
#[derive(Debug, Copy, Clone, Ord, PartialOrd, Eq, PartialEq, Hash)]
pub struct FileDesc(i32);

impl FileDesc {
    /// Pathname is interpreted relative to the current working directory(CWD)
    pub const CWD: Self = FileDesc(-100);
}

impl From<usize> for FileDesc {
    fn from(x: usize) -> Self {
        FileDesc(x as i32)
    }
}

impl From<i32> for FileDesc {
    fn from(x: i32) -> Self {
        FileDesc(x)
    }
}

impl TryFrom<&str> for FileDesc {
    type Error = LxError;
    fn try_from(name: &str) -> LxResult<Self> {
        let x: i32 = name.parse().map_err(|_| LxError::EINVAL)?;
        Ok(FileDesc(x))
    }
}

impl From<FileDesc> for usize {
    fn from(f: FileDesc) -> Self {
        f.0 as _
    }
}

impl From<FileDesc> for i32 {
    fn from(f: FileDesc) -> Self {
        f.0
    }
}

#[cfg(test)]
mod abi_number_tests;

/// Character major of the input core, and the minor `/dev/input/eventN`
/// starts at (`Documentation/admin-guide/devices.txt`).
///
/// The input core gives each device type 32 minors: `jsN` at 0, `mouseN` at
/// 32, the unified `mice` at 63, and the event queues from 64 up. So the
/// base is not a free choice: one minor lower is `mice`, and a node named
/// `c13:63` would be the unified mouse rather than `event0`.
///
/// These numbers are also written in `sysfs.rs`, which builds the
/// `/sys/class/input` tree from them, and they have to agree: udev records
/// and sysfs nodes naming different devices is exactly how labwc's libinput
/// backend came to find zero input devices with the tree fully populated.
/// They used to be declared inside `create_root_fs`'s body, where no test
/// could see them.
const EVDEV_MAJOR: usize = 13;
/// See [`EVDEV_MAJOR`].
const EVDEV_EVENT_MINOR_BASE: usize = 64;

/// Install frame-backed tmpfs pages and a Linux-style size cap (MemTotal/2)
/// before any RamFS mount materializes file data.
/// The wall clock, as the inode times of a ramfs carry it.
fn ramfs_wall_clock() -> rcore_fs::vfs::Timespec {
    let now = kernel_hal::timer::wall_clock_now();
    rcore_fs::vfs::Timespec {
        sec: now.as_secs() as i64,
        nsec: now.subsec_nanos() as i32,
    }
}

fn install_tmpfs_frame_backend() {
    fn alloc_page() -> Option<*mut u8> {
        let frame = kernel_hal::mem::PhysFrame::new_zero()?;
        let ptr = frame.as_mut_ptr();
        core::mem::forget(frame);
        Some(ptr)
    }
    fn free_page(ptr: *mut u8) {
        // Safety: ptr came from alloc_page / PhysFrame::as_mut_ptr above.
        unsafe {
            drop(kernel_hal::mem::PhysFrame::from_virt_owned(ptr as usize));
        }
    }
    rcore_fs_ramfs::set_page_backend(alloc_page, free_page);
    // If the frame probe fails, keep the 128 MiB heap-safe ceiling: raising
    // MemTotal/2 while pages still densify the fixed kernel heap is what
    // turns a download into `alloc_error` of a few dozen bytes elsewhere
    // (e.g. `UserPin` growth inside `epoll_pwait`).
    let probe_ok = match alloc_page() {
        Some(p) => {
            free_page(p);
            true
        }
        None => false,
    };
    let (_used, total) = kernel_hal::mem::memory_usage();
    let cap = if probe_ok && total > 0 {
        total / 2
    } else {
        128 * 1024 * 1024
    };
    rcore_fs_ramfs::set_bytes_cap(cap);
    if probe_ok {
        warn!(
            "[boot] tmpfs: frame-backed, size={} MiB (MemTotal/2)",
            cap >> 20
        );
    } else {
        warn!(
            "[boot] tmpfs: frame probe FAILED — heap-safe cap {} MiB (not MemTotal/2)",
            cap >> 20
        );
    }
}

/// Options string for a tmpfs mount, including the live size= cap.
fn tmpfs_mount_opts() -> String {
    alloc::format!("rw,nosuid,nodev,size={}", rcore_fs_ramfs::bytes_cap())
}

/// create root filesystem, mount DevFS and RamFS
/// The `/dev` of this process, and the `DevFS` that has to stay alive for it.
///
/// `DEVFS_ROOT` is process-wide and it is what every `/dev` lookup resolves
/// against ([`lookup_virtual_fs`] goes straight to it, because `/dev` is not in
/// the mount tree at all). The kernel builds it once, from
/// [`create_root_fs`], for init's root.
///
/// The test binary is the other story, and it is the same one the DRM
/// bring-up had ([`drm_bring_up::bring_up_drm_globals`]) and the syncobj hook
/// had ([`syncobj_eventfd::init_at_boot`]): 428 call sites make a process with
/// `LinuxProcess::new`, which does call `create_root_fs`, and the harness runs
/// them in parallel. Each one used to build a BRAND NEW `DevFS` and store it
/// here, so a test standing in `/dev` had the whole filesystem swapped under
/// it by another thread: its working directory was still a real directory, but
/// no longer the one `/dev` named, and `/dev` is a virtual top you cannot
/// climb out of -- which is `cwd::tests::a_working_directory_in_dev_or_proc...`
/// reading `None` where it had just put `Some("/dev")`.
///
/// So under `cfg(test)` there is ONE `/dev` for the whole binary, and every
/// call after the first gets it back. The `Arc<DevFS>` goes with it because
/// `DevINode` holds its filesystem by `Weak`.
#[cfg(not(test))]
fn devfs_root_once() -> (Arc<DevFS>, Arc<DevINode>) {
    let devfs = DevFS::new();
    let root = devfs.root();
    *DEVFS_ROOT.lock() = Some(root.clone());
    (devfs, root)
}

/// See [`devfs_root_once`].
#[cfg(test)]
fn devfs_root_once() -> (Arc<DevFS>, Arc<DevINode>) {
    // The check and the store under ONE lock, or two threads both build.
    let mut kept = TEST_DEVFS.lock();
    if let Some((fs, root)) = kept.as_ref() {
        return (fs.clone(), root.clone());
    }
    let devfs = DevFS::new();
    let root = devfs.root();
    *DEVFS_ROOT.lock() = Some(root.clone());
    *kept = Some((devfs.clone(), root.clone()));
    (devfs, root)
}

/// `mknod` into `/dev`, where a node that is already there is not an error.
///
/// In a test build every `create_root_fs` after the first walks this list over
/// the `/dev` the first one built ([`devfs_root_once`]), so it finds each node
/// made. In the kernel it runs once and this never fires; anything else is
/// still fatal, as it was.
///
/// In the kernel it keeps the old behaviour exactly: a node that is already
/// there means `create_root_fs` ran twice, which it must not, so it still
/// panics. Only the test build tolerates it, and only because there the
/// second run is the point.
#[cfg(not(test))]
fn devfs_mknod(root: &DevINode, name: &str, dev: Arc<dyn INode>) {
    root.add(name, dev)
        .unwrap_or_else(|e| panic!("failed to mknod /dev/{}: {:?}", name, e));
}

/// See [`devfs_mknod`].
#[cfg(test)]
fn devfs_mknod(root: &DevINode, name: &str, dev: Arc<dyn INode>) {
    match root.add(name, dev) {
        Ok(()) | Err(rcore_fs::vfs::FsError::EntryExist) => {}
        Err(e) => panic!("failed to mknod /dev/{}: {:?}", name, e),
    }
}

pub fn create_root_fs(rootfs: Arc<dyn FileSystem>) -> Arc<dyn INode> {
    warn!("[boot] create_root_fs: begin");
    // Pages for /tmp, /run, /dev/shm come from the frame allocator (not the
    // fixed kernel heap), with a shared MemTotal/2 ceiling — like Linux tmpfs.
    install_tmpfs_frame_backend();
    // And their clock: without it every time in a ramfs is 0, and `stat` on
    // anything in `/tmp` said 1970 (see `rcore_fs_ramfs::set_clock`).
    rcore_fs_ramfs::set_clock(ramfs_wall_clock);
    // Filesystem from the boot medium (initrd / SFS). We use it to read the boot
    // `/etc/fstab` and, when an installed btrfs/ext2 ROOT partition is
    // detected, to pivot the real root onto it (similar to an initramfs
    // `switch_root`).
    let boot_mountfs = MountFS::new(rootfs);
    let boot_root = boot_mountfs.mountpoint_root_inode();

    // Block devices / partitions registered in DevFS, used to locate the root.
    let mut block_candidates: Vec<(String, Arc<dyn INode>)> = Vec::new();

    // create DevFS
    let (devfs, devfs_root) = devfs_root_once();
    devfs_mknod(&devfs_root, "null", Arc::new(NullINode::new()));
    devfs_mknod(&devfs_root, "zero", Arc::new(ZeroINode::new()));
    devfs_mknod(&devfs_root, "full", Arc::new(FullINode::new()));
    devfs_mknod(&devfs_root, "random", Arc::new(RandomINode::new(false)));
    devfs_mknod(&devfs_root, "urandom", Arc::new(RandomINode::new(true)));
    // `/dev/shm` is a POSIX shared-memory tmpfs *directory*, not a device node:
    // `shm_open(name, O_CREAT, ...)` (used by wlroots to allocate the keyboard
    // keymap fd, and by any program using POSIX shm) creates files under
    // `/dev/shm/`. Backing it with a single RandomINode made every such create
    // fail with ENOTDIR, and a plain `add_dir` gives a *read-only* devfs dir
    // (create → ENOSYS, "cannot set keymap"). Expose a real writable RamFS by
    // inserting its root inode directly as the `shm` entry: `/dev/shm/<name>`
    // lookups then traverse into the RamFS where create/write work. (Mounting
    // via MountFS does not work here because `/dev/*` resolution uses the
    // `lookup_virtual_fs` fast path against the raw `DEVFS_ROOT`.)
    match devfs_root.add("shm", DEV_SHM_FS.root_inode()) {
        // Unique marker so a running kernel can be confirmed fresh:
        // `dmesg | grep SHM_RAMFS_V2`. If absent, an older kernel is booted.
        Ok(()) => warn!("[boot] /dev/shm: writable ramfs ready (SHM_RAMFS_V2)"),
        Err(e) => warn!("failed to mknod /dev/shm: {:?}", e),
    }
    // The links into `/proc/self/fd` that every Linux `/dev` has (udev and
    // OpenRC make them), and `echo x > /dev/stderr` or `cat /dev/stdin` in a
    // script count on.
    for (name, to) in [
        ("fd", "/proc/self/fd"),
        ("stdin", "/proc/self/fd/0"),
        ("stdout", "/proc/self/fd/1"),
        ("stderr", "/proc/self/fd/2"),
    ] {
        if let Err(e) = devfs_root.add(
            name,
            Arc::new(Pseudo::new(to, FileType::SymLink).on(rcore_fs::vfs::DEVFS_DEV)),
        ) {
            warn!("failed to link /dev/{}: {:?}", name, e);
        }
    }
    devfs_mknod(&devfs_root, "tty", stdio::STDIN.clone());
    // `/dev/tty0` (current VT) and `/dev/console`: an X server / seatd opens
    // `/dev/tty0` to query/allocate a VT (VT_OPENQRY) and to drive the whole
    // VT-switch handshake (VT_SETMODE(VT_PROCESS), KDSETMODE, VT_RELDISP).
    // Those ioctls MUST act on the active VT, not a fixed one, or seatd
    // registers its handshake owner on VT 0 while the compositor lives on tty7
    // and libseat never activates the session (labwc runs but never presents).
    // `current_vt_tty()` backs both nodes by the first VT's stdin for I/O but
    // routes their ioctls through the active VT — Linux's `/dev/tty0` semantics.
    if let Err(e) = devfs_root.add("tty0", stdio::current_vt_tty()) {
        warn!("failed to mknod /dev/tty0: {:?}", e);
    }
    if let Err(e) = devfs_root.add("console", stdio::current_vt_tty()) {
        warn!("failed to mknod /dev/console: {:?}", e);
    }
    // One device node per virtual terminal: /dev/tty1 .. /dev/ttyN.
    for vt in 0..kernel_hal::console::NUM_VTS {
        let name = alloc::format!("tty{}", vt + 1);
        if let Err(e) = devfs_root.add(&name, stdio::vt_stdin(vt)) {
            warn!("failed to mknod /dev/{}: {:?}", name, e);
        }
    }
    // Pseudo-terminals (`fs/pty.rs`). An absolute open of `/dev/ptmx` is
    // special-cased in `openat`; `/dev/pts` is devpts, which lists and finds
    // the slaves of the live pairs. Do not also register `devfs::PtmxINode` /
    // `PtsDir` (a different registry).
    if let Err(e) = devfs_root.add("ptmx", Arc::new(pty::PtmxINode)) {
        warn!("failed to mknod /dev/ptmx: {:?}", e);
    }
    if let Err(e) = devfs_root.add("pts", pty::devpts::root()) {
        warn!("failed to mount /dev/pts: {:?}", e);
    }
    if let Some(display) = drivers::all_display().first() {
        use devfs::FbDev;

        // Add framebuffer device at `/dev/fb0`
        if let Err(e) = devfs_root.add("fb0", Arc::new(FbDev::new(display.clone()))) {
            warn!("failed to mknod /dev/fb0: {:?}", e);
        }
    }

    // Linux-style cards: Intel PCH analog + one NVIDIA HDMI (the monitor
    // GPU). HDMI only becomes card 0 when the pin has presence/ELD — the
    // same rule Pulse/PipeWire uses. Push ELD first so a live display wins.
    zcore_drivers::display::kick_hdmi_audio();
    let audio_cards = audio_cards_alsa_order();
    if audio_cards.is_empty() {
        // VirtualBox is configured with `--audio-driver none`; QEMU needs
        // `-device intel-hda -device hda-output`. This is not a boot failure —
        // do not log at error!: LOG=error paints it in red as the only GOP
        // line and looks like a hang.
        warn!(
            "[audio] no HDA codec probed — /dev/snd will be empty (aplay -l: no soundcards). \
             QEMU: -device intel-hda -device hda-output; VirtualBox: expected with audio-driver none"
        );
    }

    // One single-client claim per audio device, shared below by BOTH front
    // ends onto it: `/dev/dsp<N>` and `/dev/snd/pcmC<N>D0p`. They drive the
    // same unmixed hardware ring, so the second opener must get EBUSY (as on
    // Linux, where one substream sits behind both nodes).
    // Card 0 is the served driver's when one was left an HD Audio
    // controller: the kernel's are numbered after it.
    let best_score = audio_cards.first().map(|a| a.default_score());
    let first_card = choose_first_kernel_card(&zcore_drivers::user::reserved(), best_score);
    FIRST_KERNEL_CARD.store(first_card, core::sync::atomic::Ordering::Relaxed);
    if !audio_cards.is_empty() {
        info!(
            "[audio] the kernel's {} card(s) start at card {} (its first scores {:?}; an HDMI/DP display that hears keeps card 0, else the served HD Audio card has it)",
            audio_cards.len(),
            first_card,
            best_score
        );
    }
    let audio_claims: Vec<devfs::AudioClaim> = audio_cards
        .iter()
        .map(|_| devfs::new_audio_claim())
        .collect();

    // Add the OSS nodes: `/dev/dsp` + `/dev/audio` + `/dev/mixer` for card
    // 0, `/dev/dsp1` etc. for the rest (typically remaining analog or extra
    // HDMI functions). `audio` is the µ-law variant of the same PCM node and
    // shares its claim; the mixer is the OSS view of the card's gain.
    {
        use devfs::{DspDev, MixerDev, OssDefaults};
        for (idx, audio) in audio_cards.iter().enumerate() {
            let card = idx + first_card;
            let suffix = if card == 0 {
                String::new()
            } else {
                card.to_string()
            };
            let fname = format!("dsp{}", suffix);
            info!("/dev/{} -> audio device '{}'", fname, audio.name());
            let dsp = DspDev::with_claim(audio.clone(), card, audio_claims[idx].clone());
            if let Err(e) = devfs_root.add(&fname, Arc::new(dsp)) {
                warn!("failed to mknod /dev/{}: {:?}", fname, e);
            }
            let fname = format!("audio{}", suffix);
            let sun = DspDev::with_defaults(
                audio.clone(),
                card,
                audio_claims[idx].clone(),
                OssDefaults::Audio,
            );
            if let Err(e) = devfs_root.add(&fname, Arc::new(sun)) {
                warn!("failed to mknod /dev/{}: {:?}", fname, e);
            }
            let fname = format!("mixer{}", suffix);
            if let Err(e) = devfs_root.add(&fname, Arc::new(MixerDev::new(audio.clone(), card))) {
                warn!("failed to mknod /dev/{}: {:?}", fname, e);
            }
        }
    }

    // Native ALSA nodes at `/dev/snd/`: one controlC<card> + pcmC<card>D0p
    // pair per HDA controller, in the same card order as /dev/dsp<N>. This is
    // what alsa-lib (aplay, SDL, mpg123, …) talks to; /etc/asound.conf sets
    // "default" to hw:0,0 (S16LE stereo). Use `plug` for format conversion.
    {
        use devfs::{CtlDev, PcmDev, TimerDev};
        // Made even with no card of the kernel's: a served card
        // (`udrv-hda`) puts its own nodes in this directory, and its
        // PulseAudio sink needs `/dev/snd/timer` all the same.
        {
            match devfs_root.add_dir("snd") {
                Ok(snd_dir) => {
                    let mut pcms: Vec<Arc<PcmDev>> = Vec::with_capacity(audio_cards.len());
                    for (idx, audio) in audio_cards.iter().enumerate() {
                        let card = idx + first_card;
                        let ctl = format!("controlC{}", card);
                        let pcm = format!("pcmC{}D0p", card);
                        info!(
                            "/dev/snd/{{{},{}}} -> audio device '{}'",
                            ctl,
                            pcm,
                            audio.name()
                        );
                        if let Err(e) =
                            snd_dir.add(&ctl, Arc::new(CtlDev::new(audio.clone(), card)))
                        {
                            warn!("failed to mknod /dev/snd/{}: {:?}", ctl, e);
                        }
                        let pcm_dev = Arc::new(PcmDev::with_claim(
                            audio.clone(),
                            card,
                            audio_claims[idx].clone(),
                        ));
                        pcms.push(pcm_dev.clone());
                        if let Err(e) = snd_dir.add(&pcm, pcm_dev) {
                            warn!("failed to mknod /dev/snd/{}: {:?}", pcm, e);
                        }
                    }
                    // `/dev/snd/timer`: the PCM period timers alsa-lib binds
                    // for `period_event` (PulseAudio's tsched=0 sinks open
                    // it from snd_pcm_sw_params). One node, one instance per
                    // open — see `TimerDev`.
                    if let Err(e) = snd_dir.add("timer", Arc::new(TimerDev::new(pcms, first_card)))
                    {
                        warn!("failed to mknod /dev/snd/timer: {:?}", e);
                    }
                }
                Err(e) => warn!("failed to mkdir /dev/snd: {:?}", e),
            }
        }
    }

    // Add input devices at `/dev/input/`
    {
        use devfs::{EventDev, MiceDev};
        if !drivers::all_input().as_vec().is_empty() {
            if let Ok(input_dev) = devfs_root.add_dir("input") {
                // Add mouse devices at `/dev/input/mouseX` and `/dev/input/mice`
                for (id, m) in MiceDev::from_input_devices(&drivers::all_input().as_vec()) {
                    let fname = id.map_or("mice".to_string(), |id| format!("mouse{}", id));
                    if let Err(e) = input_dev.add(&fname, Arc::new(m)) {
                        warn!("failed to mknod /dev/input/{}: {:?}", &fname, e);
                    }
                }

                // Add input event devices at `/dev/input/eventX`
                for (id, i) in drivers::all_input().as_vec().iter().enumerate() {
                    let fname = format!("event{}", id);
                    if let Err(e) = input_dev.add(&fname, Arc::new(EventDev::new(i.clone(), id))) {
                        warn!("failed to mknod /dev/input/{}: {:?}", &fname, e);
                    }
                }
            } else {
                warn!("failed to mkdir /dev/input");
            }
        }
    }

    // Register DRM drivers and add DRM devices
    {
        // Reclaim a process's GEM/dumb buffers when it dies. Nothing else does:
        // the buffer pool is only shrunk by an explicit DESTROY_DUMB/GEM_CLOSE
        // ioctl, so a crashed or killed client leaked every buffer it had
        // allocated -- contiguous physical memory, up to 64 MiB apiece, charged
        // to no address space. Registered here because this is the one place
        // that already knows the DRM subsystem exists.
        fn drm_release_on_exit(pid: zircon_object::object::KoID) {
            let _ = devfs::drm::release_process(pid);
            // Same reclaim, for driver-private resources the generic GEM
            // handle table above doesn't know about (currently: NvidiaGpu's
            // nouveau-uAPI channel + everything VM_BIND'd/GEM_NEW'd into it
            // -- see `DrmScheme::nouveau_release_process`'s doc).
            if let Some(driver) = devfs::drm::get_primary_driver() {
                driver.nouveau_release_process(pid);
            }
            // What that freed leaves no CPU-map cache entry pinning it.
            devfs::drm::nouveau_cpu_vmos_sweep();
        }
        zircon_object::task::set_process_exit_hook(drm_release_on_exit);

        // Wire SYNCOBJ_EVENTFD delivery into the syncobj layer's point-advance
        // upcall, so an eventfd registered against a not-yet-reached point is
        // signaled when the syncobj advances (from an ioctl or a driver EXEC
        // completion). Unconditional: the syncobj table exists even on the
        // software-KMS path, and the hook is a no-op until an eventfd registers.
        syncobj_eventfd::init_at_boot();

        // Register DRM drivers from kernel-hal, then decide which GPU owns
        // which `/dev/dri` node. Both are process-wide, so they live in one
        // place; see [`bring_up_drm_globals`].
        drm_bring_up::bring_up_drm_globals();

        // Expose /dev/dri/card0 when there is a real DRM/GPU driver OR just a
        // framebuffer display. In the latter case the DRM scheme provides a
        // software KMS path (synthetic CRTC/connector/encoder + dumb-buffer
        // scanout) so wlroots/labwc can drive the framebuffer via legacy KMS.
        let have_drm = !drivers::all_drm().as_vec().is_empty();
        let have_display = drivers::all_display().first().is_some();
        debug!(
            "[drm] graphics inventory: drm_drivers={} display={}",
            drivers::all_drm().as_vec().len(),
            have_display
        );
        // The plain-Xorg desktop (desktop=xorg) drives the framebuffer through
        // the fbdev X driver on /dev/fb0 and needs no DRM. Worse, Xorg's platform
        // bus enumerates /dev/dri/card0 and probes it, and on this kernel's
        // software-KMS that probe HANGS — the server stalls at "Platform probe
        // for /sys/class/drm/card0" and never starts, so startx times out and
        // init respawns it forever. So when the boot selects the Xorg session,
        // do NOT create the card0 KMS node: Xorg's DRM enumeration then finds no
        // card and stays on the configured fbdev screen. The render node
        // (renderD128) is still created for software GL, and the labwc/Wayland
        // session (which genuinely drives KMS) does not set desktop=xorg and
        // keeps card0.
        //
        // Which GPU owns which node was decided above, in
        // [`bring_up_drm_globals`], before any of them is created: the devfs
        // nodes below and the `/sys/class/drm` identities read the same table,
        // so they cannot drift apart.
        // `/dev/nvidiactl` and `/dev/nvidia<N>`, for NVIDIA's own user-mode
        // driver (`nvidia.nvidiactl`, default off).
        #[cfg(target_arch = "x86_64")]
        devfs::nvidia::create_nodes(&devfs_root);
        // `/dev/nvidia-uvm` beside them (`nvidia.uvm`, default off).
        #[cfg(target_arch = "x86_64")]
        devfs::nvidia_uvm::create_node(&devfs_root);
        if have_drm || have_display {
            if let Ok(dri_dev) = devfs_root.add_dir("dri") {
                if let Err(e) = dri_dev.add("card0", Arc::new(devfs::DrmDev::new(0))) {
                    warn!("failed to mknod /dev/dri/card0: {:?}", e);
                } else {
                    debug!("[drm] /dev/dri/card0 created (sw_kms path available)");
                }
                // Render node (major 226, minor 128) — Mesa/EGL opens this for
                // GPU-less GL/Vulkan (llvmpipe/lavapipe via the swrast DRI).
                if let Err(e) = dri_dev.add("renderD128", Arc::new(devfs::DrmDev::new(128))) {
                    warn!("failed to mknod /dev/dri/renderD128: {:?}", e);
                } else {
                    debug!("[drm] /dev/dri/renderD128 created (render node)");
                }
                // Compute-only nodes, one pair per compute GPU: the same GPUs
                // auto_bringup_compute state-loads, advertised as driver name
                // "eclipse-compute" so Mesa/NVK skip them. `ecl-compute` opens
                // card1 (or renderD129). A single-GPU (console-only) box has
                // no entry past index 0 and stays at card0, exactly as before;
                // a box with three or more cards now gets card2/renderD130 and
                // up instead of the kernel knowing about GPUs userspace has no
                // way to open.
                for node in devfs::drm::gpu_nodes().iter().skip(1) {
                    for minor in [node.card_minor(), node.render_minor()] {
                        let name = devfs::drm::node_name(minor);
                        if let Err(e) = dri_dev.add(&name, Arc::new(devfs::DrmDev::new(minor))) {
                            warn!("failed to mknod /dev/dri/{}: {:?}", name, e);
                        } else {
                            debug!("[drm] /dev/dri/{} created (NVIDIA compute)", name);
                        }
                    }
                }
                // On the NVIDIA/nouveau experiment, dump which PCI device the
                // render node backs onto: if it is not the RTX (vendor 0x10de),
                // NVK's vendor filter skips the node and finds 0 Vulkan GPUs
                // without issuing a single nouveau ioctl. Gated so the QEMU path
                // stays silent.
                if zcore_drivers::display::nouveau_uapi_enabled() {
                    sysfs::log_drm_pci_backing();
                }
            } else {
                warn!("failed to mkdir /dev/dri");
            }
        } else {
            warn!("[drm] no display and no DRM driver — /dev/dri/card0 NOT created");
        }
    }

    // Add uart devices at `/dev/ttyS{i}`
    for (i, uart) in drivers::all_uart().as_vec().iter().enumerate() {
        let fname = format!("ttyS{}", i);
        if let Err(e) = devfs_root.add(&fname, Arc::new(devfs::UartDev::new(i, uart.clone()))) {
            warn!("failed to mknod /dev/{}: {:?}", fname, e);
        }
    }

    warn!("[boot] create_root_fs: devfs ready");

    // Add block devices at `/dev/` using Linux naming conventions
    let blocks = drivers::all_block().as_vec();
    warn!(
        "[boot] create_root_fs: scanning {} block device(s)",
        blocks.len()
    );
    for (i, block) in blocks.iter().enumerate() {
        let name = block.name();
        // Un solo sitio decide el nombre, compartido con `/sys/block` y con el
        // camino de hotplug: tres copias de esta cuenta habían empezado a decir
        // cosas distintas a partir de 26 discos.
        let names_before: Vec<&str> = blocks[..i].iter().map(|b| b.name()).collect();
        let fname = devfs::blockdev::disk_node_name(&names_before, name);
        // Use i * MINORS_PER_DISK as the base index for minor numbers to leave
        // room for partitions
        let base_index = i * devfs::blockdev::MINORS_PER_DISK;
        // Que el hotplug sepa que esta letra está cogida, y no se la dé luego a
        // un pendrive por encima de este disco; y que sepa cuál es este disco,
        // para poder quitarle los nodos si resulta ser extraíble y se va.
        devfs::blockhotplug::note_boot_disk(&fname, block, base_index);
        let dev = Arc::new(devfs::BlockDev::new(
            base_index,
            block.clone(),
            fname.clone(),
        ));
        let dev_dyn: Arc<dyn INode> = dev.clone();
        if let Err(e) = devfs_root.add(&fname, dev) {
            warn!("failed to mknod /dev/{}: {:?}", &fname, e);
        } else {
            eclipsefs_mount::register_block_device(&fname, block.clone());
            block_candidates.push((fname.clone(), dev_dyn));
        }

        // Scan for partitions on this block device
        let partitions = devfs::blockdev::scan_partitions(block);
        warn!(
            "[boot] create_root_fs: /dev/{} has {} partition(s)",
            fname,
            partitions.len()
        );
        if partitions.len() > devfs::blockdev::MAX_PARTITIONS {
            warn!(
                "[boot] /dev/{}: {} particiones, sólo las {} primeras tienen nodo",
                fname,
                partitions.len(),
                devfs::blockdev::MAX_PARTITIONS
            );
        }
        for (part_idx, &(start_block, block_count)) in partitions
            .iter()
            .take(devfs::blockdev::MAX_PARTITIONS)
            .enumerate()
        {
            let part_num = part_idx + 1;
            let part_name = devfs::blockdev::partition_node_name(&fname, part_num);
            let partition_driver = Arc::new(devfs::blockdev::PartitionBlock::new(
                block.clone(),
                format!("{}-part{}", name, part_num),
                start_block,
                block_count,
            ));
            eclipsefs_mount::register_block_device(&part_name, partition_driver.clone());
            let part_dev_index = base_index + part_num;
            let part = Arc::new(devfs::BlockDev::new(
                part_dev_index,
                partition_driver,
                part_name.clone(),
            ));
            let part_dyn: Arc<dyn INode> = part.clone();
            if let Err(e) = devfs_root.add(&part_name, part) {
                warn!("failed to mknod /dev/{}: {:?}", &part_name, e);
            } else {
                info!(
                    "Registered partition /dev/{} (start: {}, count: {})",
                    part_name, start_block, block_count
                );
                block_candidates.push((part_name.clone(), part_dyn));
            }
        }
    }

    // A partir de aquí, un disco que llegue se entera `/dev`. Se engancha
    // después del recorrido de arriba a propósito: los nodos de los discos que
    // ya estaban puestos existen, así que ninguno se anuncia dos veces y el
    // primer aviso que llegue es de verdad una novedad. Un pendrive enchufado
    // antes de este punto queda dado de alta en `kernel-hal` y sin nodo, que
    // es el agujero que esto cierra.
    devfs::blockhotplug::install();
    // A device left to userspace that comes or goes from now on (a card in
    // a hot-plug slot) is said on the uevent socket: init's watcher starts
    // or stops its driver.
    kernel_hal::drivers::user::set_on_change(|action, line| {
        crate::net::uevent::udevice_changed(action, line);
    });

    // Decide the real root filesystem: pivot from the boot medium onto an
    // installed btrfs/ext2 ROOT partition when one is available, otherwise
    // keep the boot medium as `/`.
    warn!(
        "[boot] create_root_fs: determine_real_root ({} candidate(s))",
        block_candidates.len()
    );
    // `ROOTKEEP=1` keeps the boot medium as `/` and skips the auto-pivot
    // entirely. Without it, ANY whole-disk btrfs/ext2 among the block devices
    // is grabbed as root — which is right for an installed system but wrong the
    // moment a data disk is attached (a benchmark scratch disk, a second
    // volume): it would hijack `/`. With the flag the extra disk stays
    // unmounted for userspace to `mount` where it wants.
    let keep_boot = kernel_hal::boot::cmdline()
        .split(':')
        .any(|o| o.trim().eq_ignore_ascii_case("ROOTKEEP=1"));
    let pivot = if keep_boot {
        warn!("[boot] create_root_fs: ROOTKEEP=1, keeping boot medium as /");
        None
    } else {
        determine_real_root(&boot_root, &block_candidates)
    };
    let (rootfs, root_source, root_fstype) = match pivot {
        Some((fs, source, fstype)) => {
            warn!("[boot] create_root_fs: pivot onto {} ({})", source, fstype);
            (MountFS::new(fs), source, fstype)
        }
        None => {
            warn!("[boot] create_root_fs: keep boot medium as /");
            (boot_mountfs, String::from("rootfs"), "rootfs")
        }
    };
    // The pseudo filesystems every root wears. Made here, once: a root that
    // comes later (`late_root`) wears these same ones, so what was written
    // to /run and /tmp before it came is still there after.
    let tmp_ramfs = RamFS::new();
    // RamFS at /run (essential for DHCP clients and other daemons)
    let run_ramfs = RamFS::new();
    fill_udev_db(&run_ramfs);
    let root = dress_root(
        &rootfs,
        &root_source,
        root_fstype,
        devfs.clone(),
        tmp_ramfs.clone(),
        run_ramfs.clone(),
    );
    if root_source == "rootfs" {
        late_root::note_boot_root(
            &root,
            late_root::Pseudo {
                devfs,
                tmp: tmp_ramfs,
                run: run_ramfs,
            },
        );
    }
    warn!("[boot] create_root_fs: done");
    root
}

/// Write the synthetic udev database for the input devices into `/run`.
fn fill_udev_db(run_ramfs: &Arc<RamFS>) {
    // Emulate udevd's database so libudev/libinput treat the input devices as
    // initialized and seat-assigned. With no udevd running there is no
    // /run/udev/data, and libudev's enumerate (MATCH_INITIALIZED_COMPAT)
    // excludes every device that has a /dev node but lacks an "initialized"
    // (`I:`) marker — which is why labwc's libinput backend found zero input
    // devices despite /sys/class/input being fully populated. Write the same
    // records udevd would: the `I:` initialized line plus the `seat` tag, one
    // per `/dev/input/eventN` (char major 13, minor 64+N).
    {
        use kernel_hal::drivers::prelude::CapabilityType;
        use rcore_fs::vfs::FileType;
        let devs = drivers::all_input().as_vec();
        let n_input = devs.len();
        // Made with no kernel input device too: a process may serve one
        // later (`devfs::served::input`), and its record goes here.
        {
            let run_root = run_ramfs.root_inode();
            let udev_dir = run_root.create("udev", FileType::Dir, 0o755);
            let data_dir = udev_dir
                .as_ref()
                .ok()
                .and_then(|u| u.create("data", FileType::Dir, 0o755).ok());
            let tags_dir = udev_dir
                .as_ref()
                .ok()
                .and_then(|u| u.create("tags", FileType::Dir, 0o755).ok());
            let seat_tag_dir = tags_dir
                .as_ref()
                .and_then(|t| t.create("seat", FileType::Dir, 0o755).ok());
            let seat0_tag_dir = tags_dir
                .as_ref()
                .and_then(|t| t.create("seat0", FileType::Dir, 0o755).ok());
            if let Some(ref data_dir) = data_dir {
                *UDEV_INPUT_DIRS.lock() = Some(UdevInputDirs {
                    data: data_dir.clone(),
                    seat: seat_tag_dir.clone(),
                    seat0: seat0_tag_dir.clone(),
                });
            }
            if let Some(data_dir) = data_dir.filter(|_| n_input > 0) {
                for (id, dev) in devs.iter().enumerate() {
                    // libinput's `evdev_configure_device` ignores any device
                    // tagged only `ID_INPUT` with no subtype ("not tagged as
                    // supported input device") — it assigns capabilities from
                    // the udev `ID_INPUT_*` properties, not from the evdev bits
                    // alone. Mirror udev's `input_id` builtin carefully:
                    //
                    // QEMU's `usb-tablet` is an *absolute mouse* (ABS_X/Y +
                    // BTN_LEFT, no stylus). Tagging it `ID_INPUT_TABLET` sends
                    // libinput down the digitizer path, which waits for
                    // BTN_TOOL_PEN proximity that never arrives — pointer
                    // dead while `/proc/usbhid` still shows reports. Real
                    // tablets advertise BTN_TOOL_PEN (0x140); only those get
                    // `ID_INPUT_TABLET`.
                    let keys = dev.capability(CapabilityType::Key);
                    let rel = dev.capability(CapabilityType::RelAxis);
                    let abs = dev.capability(CapabilityType::AbsAxis);
                    // The same classification `/sys/class/input/*/uevent`
                    // answers with: one copy, so the db and the uevent cannot
                    // drift apart (they had, by one copy of a dead fallback).
                    let mut body = String::from("I:1\n");
                    for line in sysfs::input_class_props(
                        &|c| keys.contains(c),
                        &|c| rel.contains(c),
                        &|c| abs.contains(c),
                    )
                    .lines()
                    {
                        body.push_str("E:");
                        body.push_str(line);
                        body.push('\n');
                    }
                    body.push_str("G:seat\nQ:seat\nV:1\n");
                    let name = alloc::format!("c{}:{}", EVDEV_MAJOR, EVDEV_EVENT_MINOR_BASE + id);
                    match data_dir.create(&name, FileType::File, 0o644) {
                        Ok(f) => {
                            let _ = f.write_at(0, body.as_bytes());
                        }
                        Err(e) => warn!("[boot] udev db {}: {:?}", name, e),
                    }
                    if let Some(ref tag) = seat_tag_dir {
                        let _ = tag.create(&name, FileType::File, 0o644);
                    }
                    if let Some(ref tag) = seat0_tag_dir {
                        let _ = tag.create(&name, FileType::File, 0o644);
                    }
                    warn!(
                        "[boot] udev db event{}: {}",
                        id,
                        body.lines()
                            .filter_map(|l| l.strip_prefix("E:ID_INPUT_"))
                            .collect::<Vec<_>>()
                            .join(" ")
                    );
                }
                warn!(
                    "[boot] wrote {} udev db record(s) for input devices",
                    n_input
                );
            }
        }
    }
}

/// Mount on `root` (of `rootfs`, from `root_source`, of type `root_fstype`)
/// what every root carries -- /dev, /tmp, /run, /proc, /sys and the rest --
/// register it all in the mount table, and make it the VFS root.
fn dress_root(
    rootfs: &Arc<MountFS>,
    root_source: &str,
    root_fstype: &'static str,
    devfs: Arc<DevFS>,
    tmp_ramfs: Arc<RamFS>,
    run_ramfs: Arc<RamFS>,
) -> Arc<MNode> {
    warn!("[boot] create_root_fs: root inode");
    let root = rootfs.mountpoint_root_inode();
    reset_mount_table();
    register_mount(root_source, "/", root_fstype, "rw", None);

    // mount DevFS at /dev
    let dev = resolve_mount_dir(rootfs, &root, root_fstype, "dev", 0o666);
    warn!("[boot] create_root_fs: mount devfs on /dev");
    if let Err(e) = dev.mount(devfs) {
        warn!("[boot] create_root_fs: mount /dev failed: {:?}", e);
    } else {
        register_mount("devfs", "/dev", "devtmpfs", "rw,nosuid", None);
        // `/dev/shm` is served by a RamFS inserted directly into devfs (see the
        // `add("shm", ...)` above); it is not a MountFS mount, because `/dev/*`
        // lookups bypass MountFS via the `lookup_virtual_fs` fast path. Register
        // it in the mount table only so `/proc/mounts` reflects reality.
        register_line("tmpfs", "/dev/shm", "tmpfs", &tmpfs_mount_opts());
        // The same for `/dev/pts`, with the options it behaves as having.
        register_line(
            "devpts",
            "/dev/pts",
            "devpts",
            "rw,nosuid,noexec,relatime,gid=5,mode=620,ptmxmode=000",
        );
    }

    // mount RamFS at /tmp — frame-backed pages, shared MemTotal/2 ceiling with
    // `/run`, `/dev/shm` and memfd (see `install_tmpfs_frame_backend`).
    warn!("[boot] create_root_fs: mount /tmp");
    let tmp = resolve_mount_dir(rootfs, &root, root_fstype, "tmp", 0o666);
    if let Err(e) = tmp.mount(tmp_ramfs) {
        warn!("[boot] create_root_fs: mount /tmp failed: {:?}", e);
    } else {
        register_mount("tmpfs", "/tmp", "tmpfs", &tmpfs_mount_opts(), None);
    }

    warn!("[boot] create_root_fs: mount /run");
    let run = resolve_mount_dir(rootfs, &root, root_fstype, "run", 0o755);
    if let Err(e) = run.mount(run_ramfs) {
        warn!("[boot] create_root_fs: mount /run failed: {:?}", e);
    } else {
        register_mount("tmpfs", "/run", "tmpfs", &tmpfs_mount_opts(), None);
    }

    // PulseAudio `--system` (change_user) always mkdir+chowns these two
    // paths. They must be writable ramfs even on a squashfs live root;
    // `/run` already is, but the compiled-in system paths are under `/var`.
    mount_ramfs_at(&root, "var/run/pulse", "/var/run/pulse");
    mount_ramfs_at(&root, "var/lib/pulse", "/var/lib/pulse");

    // Ensure /var/run exists. Skip while pivoting onto an installed block
    // root (EclipseFS/btrfs): scanning /var during early boot has stalled
    // some VBox/VDI setups, and /run is already a dedicated tmpfs mount above.
    if !is_installed_block_root(root_fstype) {
        if let Ok(var) = root.find(true, "var") {
            if var.find(true, "run").is_err() {
                var.create("run", FileType::Dir, 0o755).ok();
            }
        }
        // Keep apk's download cache off the small initramfs SFS: edge indexes
        // plus .apk blobs can exceed the free space left after zip_dir.
        warn!("[boot] create_root_fs: mount /var/cache/apk on tmpfs");
        if let Ok(var) = root.find(true, "var") {
            let cache = var.find(true, "cache").unwrap_or_else(|_| {
                var.create("cache", FileType::Dir, 0o755)
                    .expect("failed to mkdir /var/cache")
            });
            let apk_cache = cache.find(true, "apk").unwrap_or_else(|_| {
                cache
                    .create("apk", FileType::Dir, 0o755)
                    .expect("failed to mkdir /var/cache/apk")
            });
            if apk_cache.mount(RamFS::new()).is_ok() {
                register_mount(
                    "tmpfs",
                    "/var/cache/apk",
                    "tmpfs",
                    &tmpfs_mount_opts(),
                    None,
                );
            } else {
                warn!("[boot] create_root_fs: mount /var/cache/apk failed");
            }
        }
    }

    // mount ProcFS at /proc
    warn!("[boot] create_root_fs: mount /proc");
    let proc = resolve_mount_dir(rootfs, &root, root_fstype, "proc", 0o755);
    if let Err(e) = proc.mount(Arc::new(ProcFS::new())) {
        warn!("[boot] create_root_fs: mount /proc failed: {:?}", e);
    } else {
        register_mount(
            "proc",
            "/proc",
            "proc",
            "rw,nosuid,nodev,noexec,relatime",
            None,
        );
    }

    // mount SysFS at /sys
    warn!("[boot] create_root_fs: mount /sys");
    let sys = resolve_mount_dir(rootfs, &root, root_fstype, "sys", 0o755);
    if let Err(e) = sys.mount(Arc::new(SysFS::new())) {
        warn!("[boot] create_root_fs: mount /sys failed: {:?}", e);
    } else {
        register_mount(
            "sysfs",
            "/sys",
            "sysfs",
            "rw,nosuid,nodev,noexec,relatime",
            None,
        );
    }

    mount_ops::set_vfs_root(root.clone());
    // Defer non-root fstab mounts (/boot vfat, /home, …) until after init starts.
    // Mounting them here can stall disk boot (AHCI + SMP) before the shell appears.
    root
}

/// Choose the real root filesystem, pivoting from the boot medium onto an
/// installed EclipseFS (the default) or btrfs ROOT partition when one is
/// available.
///
/// Resolution order:
/// 1. `ROOT=<dev>` on the kernel command line (e.g. `ROOT=/dev/sda2`) when it
///    resolves to a real EclipseFS/btrfs device — a deterministic, explicit pivot.
/// 2. The root (`/`) entry of the boot medium's `/etc/fstab`, when it names a
///    real, resolvable device.
/// 3. Auto-detection: the first partition block device that passes the
///    EclipseFS or btrfs superblock probe and mounts cleanly (typically `/dev/sda2` on an
///    AHCI install with EFI on `sda1`).  We intentionally avoid walking
///    installed root directories here — that has stalled some VBox/VDI
///    setups.
///
/// An unresolved `ROOT=` (for instance the unpatched placeholder baked into a
/// live medium's `rboot.conf`) is ignored and we fall through to auto-detection
/// instead of staying on the boot medium.
///
/// Returns the filesystem to use as `/` together with its device path, or
/// `None` to keep the boot medium as the root.
fn determine_real_root(
    boot_root: &Arc<MNode>,
    candidates: &[(String, Arc<dyn INode>)],
) -> Option<(Arc<dyn FileSystem>, String, &'static str)> {
    // 1. An explicit `ROOT=<dev>` that resolves to a real device wins.
    let cmdline = kernel_hal::boot::cmdline();
    if let Some(dev) = parse_root_cmdline(&cmdline) {
        if let Some(inode) = lookup_candidate(candidates, dev) {
            if let Some((fs, fstype)) = open_block_root(inode) {
                info!("create_root_fs: root via ROOT={} ({})", dev, fstype);
                return Some((fs, String::from(dev), fstype));
            }
            warn!(
                "create_root_fs: ROOT={} no es un EclipseFS/btrfs montable",
                dev
            );
        } else {
            info!(
                "create_root_fs: ROOT={} sin resolver; se intenta fstab/auto-detección",
                dev
            );
        }
    }

    // 2. The boot medium's fstab root entry, if it names a real device.
    warn!("[boot] determine_real_root: boot fstab");
    if let Some(res) = root_fs_from_fstab(boot_root, candidates) {
        return Some(res);
    }

    // 3. First mountable EclipseFS/btrfs partition (vfat EFI on sda1 fails the
    //    probes).
    for (name, inode) in root_mount_candidates(candidates) {
        warn!("[boot] determine_real_root: probe /dev/{}", name);
        if let Some((fs, fstype)) = open_block_root(inode.clone()) {
            warn!(
                "[boot] determine_real_root: pivot /dev/{} ({})",
                name, fstype
            );
            return Some((fs, format!("/dev/{}", name), fstype));
        }
    }
    None
}

/// Extract the `ROOT=` device from the kernel command line.
///
/// The installer substitutes `__ECLIPSE_CMDROOTDEV` for the real partition;
/// on the live medium it is left as written, and an unsubstituted placeholder
/// is not a device.
fn parse_root_cmdline(cmdline: &str) -> Option<&str> {
    let val = kernel_hal::cmdline::value(cmdline, "ROOT")?;
    (!val.is_empty() && !val.starts_with("__ECLIPSE_") && val != "/dev/__ECLIPSE_CMDROOTDEV")
        .then_some(val)
}

/// True for partition nodes (`sda2`, `nvme0n1p3`, …), false for whole disks (`sda`).
fn is_partition_candidate(name: &str) -> bool {
    name.chars().last().is_some_and(|c| c.is_ascii_digit())
}

/// Prefer partition devices when GPT/MBR children exist; probing whole disks is
/// slow and often matches garbage superblocks on protective-MBR layouts.
fn root_mount_candidates(
    candidates: &[(String, Arc<dyn INode>)],
) -> impl Iterator<Item = &(String, Arc<dyn INode>)> {
    let prefer_partitions = candidates
        .iter()
        .any(|(name, _)| is_partition_candidate(name));
    candidates
        .iter()
        .filter(move |(name, _)| !prefer_partitions || is_partition_candidate(name))
}

/// Find a registered block device whose name matches the basename of `dev`
/// (e.g. `/dev/sda2` -> `sda2`).
fn lookup_candidate(candidates: &[(String, Arc<dyn INode>)], dev: &str) -> Option<Arc<dyn INode>> {
    let want = dev.trim().rsplit('/').next()?;
    candidates
        .iter()
        .find(|(n, _)| n.as_str() == want)
        .map(|(_, i)| i.clone())
}

/// Open a block-device (or loop file) inode as a root filesystem, if possible:
/// EclipseFS (the installed default) or btrfs. ext2 was removed.
/// Returns the filesystem together with its fstype name.
fn open_block_root(inode: Arc<dyn INode>) -> Option<(Arc<dyn FileSystem>, &'static str)> {
    let backend = block_mount::MountBackend::from_inode(inode).ok()?;
    let fstype = match &backend {
        block_mount::MountBackend::Block(block) => {
            if eclipsefs_mount::probe_eclipsefs_superblock(block) {
                "eclipsefs"
            } else if btrfs_mount::probe_btrfs_superblock(block) {
                "btrfs"
            } else {
                return None;
            }
        }
        // A loop file has no cheap probe: try EclipseFS, then btrfs.
        block_mount::MountBackend::File(file) => {
            return ["eclipsefs", "btrfs"].iter().copied().find_map(|fstype| {
                let backend = block_mount::MountBackend::File(file.clone());
                let fs = mount_ops::open_filesystem(backend, fstype, false, "").ok()?;
                Some((fs, fstype))
            });
        }
    };
    let fs = mount_ops::open_filesystem(backend, fstype, false, "").ok()?;
    Some((fs, fstype))
}

/// Open the root declared by the `/` entry of the boot medium's fstab, when
/// that entry names a real, resolvable device.
fn root_fs_from_fstab(
    boot_root: &Arc<MNode>,
    candidates: &[(String, Arc<dyn INode>)],
) -> Option<(Arc<dyn FileSystem>, String, &'static str)> {
    let etc = boot_root.find(true, "etc").ok()?;
    let fstab = etc.find(true, "fstab").ok()?;
    let fstab_dyn: Arc<dyn INode> = fstab;
    let content_vec = fstab_dyn.read_as_vec().ok()?;
    let content = core::str::from_utf8(&content_vec).ok()?;
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 3 || parts[1] != "/" {
            continue;
        }
        // Only btrfs and EclipseFS block-device roots can be mounted here.
        let fstype = mount_ops::parse_fstype(parts[2]).ok()?;
        if fstype != "btrfs" && fstype != "eclipsefs" {
            return None;
        }
        let inode = lookup_candidate(candidates, parts[0])?;
        let (fs, fstype) = open_block_root(inode)?;
        return Some((fs, String::from(parts[0]), fstype));
    }
    None
}

fn resolve_or_create_dir(root: &Arc<MNode>, path: &str) -> LxResult<Arc<MNode>> {
    let mut cur = root.clone();
    for comp in path.split('/').filter(|s| !s.is_empty()) {
        cur = match cur.find(true, comp) {
            Ok(node) => node,
            Err(_) => cur
                .create(comp, FileType::Dir, 0o755)
                .map_err(LxError::from)?,
        };
    }
    Ok(cur)
}

/// Mount entries from `/etc/fstab` (except `/`). Call after init is up.
pub async fn mount_vfs_fstab(root: &Arc<MNode>) {
    mount_fstab(root).await;
}

/// Process `/etc/fstab` using the VFS root remembered by `create_root_fs`.
///
/// Intended to be called *after* init has started (e.g. spawned as a kernel
/// task), since mounting extra filesystems (/boot/efi vfat, /home, …) does
/// blocking block-device I/O that must not run on the early-boot path before
/// the shell appears.
///
/// `async` for its callers, which run it inside an executor. A network
/// line is not the kernel's: `eclipse-fs-mounts` mounts it, with a server.
pub async fn mount_fstab_deferred() {
    match mount_ops::vfs_root() {
        Some(root) => {
            warn!("[boot] mount_fstab_deferred: processing /etc/fstab");
            mount_fstab(&root).await;
        }
        None => warn!("[boot] mount_fstab_deferred: no VFS root set; skipping"),
    }
}

use fstab_line::{fstab_flags, fstab_line_action, left_to_server, FstabAction, FS_MOUNTS_SERVICE};

async fn mount_fstab(root: &Arc<MNode>) {
    info!("mount_fstab: parsing /etc/fstab");
    // The FAT lines are a server process's, started by a service of this
    // root filesystem: the kernel has no FAT. So are the btrfs, EclipseFS
    // and NFS lines, on a root that has the service, unless the boot says
    // `ufs=kernel`.
    let root_dyn: Arc<dyn INode> = root.clone();
    let has_fs_service = root_dyn.lookup_follow(FS_MOUNTS_SERVICE, 4).is_ok();
    let cmdline = kernel_hal::boot::cmdline();
    let ufs = kernel_hal::cmdline::value(&cmdline, "ufs");
    if let Ok(etc) = root.find(true, "etc") {
        if let Ok(fstab_inode) = etc.find(true, "fstab") {
            let fstab_dyn: Arc<dyn INode> = fstab_inode;
            if let Ok(content_vec) = fstab_dyn.read_as_vec() {
                if let Ok(content) = core::str::from_utf8(&content_vec) {
                    for line in content.lines() {
                        let line = line.trim();
                        if line.is_empty() || line.starts_with('#') {
                            continue;
                        }
                        let parts: Vec<&str> = line.split_whitespace().collect();
                        if parts.len() < 3 {
                            continue;
                        }
                        let source = parts[0];
                        let target = parts[1];
                        let fstype = parts[2];
                        let options = parts.get(3).copied().unwrap_or("defaults");

                        // What the line means, decided in one place so it
                        // can be tested without a root filesystem and an
                        // fstab in it: see `fstab_line_action`.
                        let fstype_parsed = match fstab_line_action(target, fstype, options) {
                            FstabAction::Skip(why) => {
                                info!("mount_fstab: skipping {:?} ({})", target, why);
                                continue;
                            }
                            FstabAction::Unsupported(e) => {
                                warn!("mount_fstab: unsupported fstype {:?}: {:?}", fstype, e);
                                continue;
                            }
                            FstabAction::Network(fstype_parsed) => fstype_parsed,
                            FstabAction::Block(fstype_parsed) => fstype_parsed,
                        };
                        if left_to_server(fstype_parsed, options, ufs, has_fs_service) {
                            if has_fs_service {
                                info!("mount_fstab: {:?} is left to its server", target);
                            } else {
                                warn!(
                                    "mount_fstab: {:?} is {}, and this root has no {} to mount it",
                                    target, fstype_parsed, FS_MOUNTS_SERVICE
                                );
                            }
                            continue;
                        }

                        // Resolve the source inode using coerced root_dyn
                        let source_rel = source.trim_start_matches('/');

                        if source_rel.starts_with("__ECLIPSE_") {
                            // Unsubstituted placeholders: skip silently.
                            info!(
                                "mount_fstab: skipping unsubstituted placeholder source {:?} -> {:?}",
                                source, target
                            );
                            continue;
                        }
                        let effective_source = source_rel;
                        let effective_source_rel = effective_source.trim_start_matches('/');
                        let root_dyn: Arc<dyn INode> = root.clone();
                        let source_inode = match root_dyn.lookup_follow(effective_source_rel, 4) {
                            Ok(inode) => inode,
                            Err(e) => {
                                warn!(
                                    "mount_fstab: failed to lookup source {:?}: {:?}",
                                    effective_source, e
                                );
                                continue;
                            }
                        };

                        let backend = match block_mount::MountBackend::from_inode(source_inode) {
                            Ok(b) => b,
                            Err(e) => {
                                warn!(
                                    "mount_fstab: failed to create MountBackend for {:?}: {:?}",
                                    effective_source, e
                                );
                                continue;
                            }
                        };

                        let target_node = match resolve_or_create_dir(root, target) {
                            Ok(node) => node,
                            Err(e) => {
                                warn!(
                                    "mount_fstab: failed to resolve/create target {:?}: {:?}",
                                    target, e
                                );
                                continue;
                            }
                        };

                        if target_node.is_mountpoint() {
                            warn!("mount_fstab: target {:?} is already a mountpoint", target);
                            continue;
                        }

                        let flags = fstab_flags(options);

                        let fs = match mount_ops::open_filesystem(
                            backend,
                            fstype_parsed,
                            mount_state::flags_read_only(flags, options),
                            options,
                        ) {
                            Ok(f) => f,
                            Err(e) => {
                                warn!(
                                    "mount_fstab: failed to open filesystem for {:?}: {:?}",
                                    effective_source, e
                                );
                                continue;
                            }
                        };

                        let (fs, state) = mount_ops::prepare_fs(fs, flags, options);
                        if let Err(e) = target_node.mount(fs) {
                            warn!(
                                "mount_fstab: failed to mount {:?} to {:?}: {:?}",
                                effective_source, target, e
                            );
                            continue;
                        }

                        let mount_source = source;
                        let opts = mount_state::build_options_string(flags, options);
                        register_mount(mount_source, target, fstype_parsed, &opts, Some(state));
                        info!(
                            "mount_fstab: successfully mounted {:?} to {:?}",
                            mount_source, target
                        );
                    }
                }
            }
        }
    }
}

pub use mount_ops::{
    mount_fs, nfs_host_to_resolve, umount_fs, with_addr_option, with_resolved_addr,
};
pub use mount_state::{
    check_umount_flags, MS_BIND, MS_MOVE, MS_REMOUNT, ST_VALID, UMOUNT_NOFOLLOW,
};

/// VFS root for kernel services that need to read `/etc/*` (e.g. DNS/hosts).
pub fn dns_vfs_root() -> Option<Arc<dyn INode>> {
    mount_ops::vfs_root().map(|root| root as Arc<dyn INode>)
}

/// Per-inode cache of executable file images, keyed by inode identity.
///
/// [`INodeExt::read_as_vmo`] reads a whole file off the filesystem and copies it
/// into a freshly allocated VMO. On the `execve` hot path that runs for *every*
/// spawn, so a shell launching commands — or `apk` running hundreds of helper
/// processes — re-reads and re-copies the same handful of binaries (plus the
/// `ld-musl` interpreter, loaded on every dynamically-linked exec) over and over.
/// Each load is CPU work proportional to the binary size; on real hardware this
/// pegged every core for hours during a large `apk` transaction.
///
/// [`INodeExt::read_as_vmo_cached`] memoises the image so a repeatedly-exec'd
/// binary is read once and shared thereafter. Every caller (ELF parsing + the
/// loader's segment copy-*out*) treats the VMO as read-only, so handing the same
/// `Arc<VmObject>` to many processes is safe. The key includes the file size and
/// mtime, so a file replaced or rewritten behind the kernel's back is read
/// again; but a rewrite of the same length with the mtime put back by
/// `utimensat` keeps all four, so every change made through an open file also
/// drops the file's entries ([`forget_cached_exec_image`]).
type ElfVmoKey = (usize, usize, usize, i64, i32); // (dev, inode, size, mtime.sec, mtime.nsec)

/// Skip caching files larger than this. Sized for Firefox content-process
/// execs: the ESR stub plus `ld-musl` fit easily, and a warm cache avoids
/// re-reading hundreds of MiB across E10S spawns. Above this, fall through to
/// a fresh uncached read so one giant one-shot binary cannot pin the heap.
const ELF_VMO_CACHE_FILE_MAX: usize = 64 * 1024 * 1024;
/// Total committed bytes the cache may hold; the oldest entries are evicted
/// (FIFO) once a new insert would exceed it. Holds a few warm executables
/// (firefox + ld.so + shell helpers) under concurrent E10S launches.
const ELF_VMO_CACHE_MAX_BYTES: usize = 128 * 1024 * 1024;

struct ElfVmoCache {
    map: BTreeMap<ElfVmoKey, Arc<VmObject>>,
    fifo: Vec<ElfVmoKey>,
    bytes: usize,
}

impl ElfVmoCache {
    fn get(&self, key: &ElfVmoKey) -> Option<Arc<VmObject>> {
        self.map.get(key).cloned()
    }

    fn insert(&mut self, key: ElfVmoKey, vmo: Arc<VmObject>) {
        if self.map.contains_key(&key) {
            return;
        }
        let size = key.2;
        // Evict oldest entries until this one fits within the byte budget.
        while self.bytes + size > ELF_VMO_CACHE_MAX_BYTES && !self.fifo.is_empty() {
            let old = self.fifo.remove(0);
            if self.map.remove(&old).is_some() {
                self.bytes = self.bytes.saturating_sub(old.2);
            }
        }
        self.fifo.push(key);
        self.map.insert(key, vmo);
        self.bytes += size;
    }

    /// Drop every entry of the file `(dev, ino)`, whatever size and `mtime`
    /// it was cached at.
    fn forget(&mut self, dev: usize, ino: usize) {
        let first = (dev, ino, 0, i64::MIN, i32::MIN);
        let last = (dev, ino, usize::MAX, i64::MAX, i32::MAX);
        let stale: Vec<ElfVmoKey> = self.map.range(first..=last).map(|(k, _)| *k).collect();
        for key in stale {
            self.map.remove(&key);
            self.fifo.retain(|k| *k != key);
            self.bytes = self.bytes.saturating_sub(key.2);
        }
    }
}

/// The file `(dev, ino)` was written to or resized: no `execve` may load an
/// image of it cached before. See `file::forget_exec_image`.
pub(crate) fn forget_cached_exec_image(dev: usize, ino: usize) {
    ELF_VMO_CACHE.lock().forget(dev, ino);
}

lazy_static! {
    static ref ELF_VMO_CACHE: Mutex<ElfVmoCache> = Mutex::new(ElfVmoCache {
        map: BTreeMap::new(),
        fifo: Vec::new(),
        bytes: 0,
    });
}

#[path = "elf_vmo_shrinker.rs"]
mod elf_vmo_shrinker;

#[cfg(test)]
#[path = "elf_shrinker_tests.rs"]
mod elf_shrinker_tests;

/// Register the caches that can give memory back under pressure.
///
/// Called once from the kernel's boot path, after the allocator has its
/// regions. Idempotent in the sense that matters: registering twice would
/// take two of the registry's eight slots and ask the same cache twice, so
/// this says in its answer whether the registration was taken.
pub fn register_shrinkers() -> bool {
    // Two registries, and which one a cache goes in is its contract, not a
    // preference: the ELF image cache frees by dropping an `Arc`, so direct
    // reclaim may call it in front of a failed allocation; evicting a
    // page-cache entry writes dirty pages back through the filesystem, so only
    // the reclaim worker may.
    let direct = kernel_hal::shrinker::register(&elf_vmo_shrinker::SHRINKER);
    let deferred = kernel_hal::shrinker::register_deferred(&file::page_cache_reclaim::RECLAIMER);
    direct && deferred
}

/// extension for INode
pub trait INodeExt {
    /// similar to read, but return a u8 vector
    fn read_as_vec(&self) -> Result<Vec<u8>>;
    /// read to VmObject
    fn read_as_vmo(&self) -> Result<Arc<VmObject>>;
    /// Like [`read_as_vmo`](Self::read_as_vmo), but returns a shared, cached
    /// image for repeatedly-loaded executables. The returned VMO MUST be treated
    /// as read-only by the caller.
    fn read_as_vmo_cached(&self) -> Result<Arc<VmObject>>;
}

impl INodeExt for dyn INode {
    #[allow(unsafe_code, clippy::uninit_vec)]
    fn read_as_vec(&self) -> Result<Vec<u8>> {
        let size = self.metadata()?.size;
        let mut buf = Vec::with_capacity(size);
        unsafe {
            buf.set_len(size);
        }
        self.read_at(0, buf.as_mut_slice())?;
        Ok(buf)
    }

    fn read_as_vmo(&self) -> Result<Arc<VmObject>> {
        let size = self.metadata()?.size;
        // Create the VMO with its content size already set to the file size.
        // `VmObject::set_content_size` zero-fills the range between the old
        // and the new content size (Zircon semantics), so calling it AFTER
        // the file has been copied in -- on a VMO whose content size started
        // at 0 -- wiped the whole image: every ELF the kernel loaded came back
        // as zeros, hunter rejected it ("unrecognized executable format"), no
        // shell or init could start and boot sat at the 100% logo forever.
        // Setting the size at creation is a pure metadata operation on fresh
        // (already zero) backing, so the bytes written below are kept.
        let vmo = VmObject::new_paged_with_options(false, false, size)
            .map_err(|_| rcore_fs::vfs::FsError::DeviceError)?;
        let mut offset = 0;
        // Heap, not stack: a 16 KiB local here sits on the guard-page-less
        // coroutine stack during every execve ELF load (labwc/lunarbar bring-up
        // loads many binaries). That frame alone was a prime stack-smash
        // contributor — see docs/README-crash-repro.md.
        let mut buf = alloc::vec![0u8; 16384];
        while offset < size {
            let len = (size - offset).min(buf.len());
            let read_len = self.read_at(offset, &mut buf[..len])?;
            // A mid-file EOF used to return a VMO whose tail was still demand
            // zero. Exec then borrowed that image: the ELF header and early
            // `.text` were fine, but later `.rodata` (busybox ash's
            // `varinit_data` at ~0x17b000) read as zeros, so `initvar` called
            // `hashvar(NULL)` and every `/bin/sh` died with SIGSEGV @ 0x0.
            if read_len == 0 {
                error!("read_as_vmo: unexpected EOF at {:#x}/{:#x}", offset, size);
                return Err(rcore_fs::vfs::FsError::DeviceError);
            }
            vmo.write(offset, &buf[..read_len])
                .map_err(|_| rcore_fs::vfs::FsError::DeviceError)?;
            offset += read_len;
        }
        Ok(vmo)
    }

    fn read_as_vmo_cached(&self) -> Result<Arc<VmObject>> {
        let m = self.metadata()?;
        // Only cache regular files of a sane size; devices, pipes, empty and
        // oversized files fall through to a fresh, uncached read.
        if m.type_ != FileType::File || m.size == 0 || m.size > ELF_VMO_CACHE_FILE_MAX {
            return self.read_as_vmo();
        }
        let key: ElfVmoKey = (m.dev, m.inode, m.size, m.mtime.sec, m.mtime.nsec);
        if let Some(vmo) = ELF_VMO_CACHE.lock().get(&key) {
            return Ok(vmo);
        }
        // Read outside the cache lock so a slow filesystem read never serialises
        // other loads. A concurrent double-miss just reads twice and the second
        // `insert` is a no-op — both callers get a VMO with identical bytes.
        let vmo = self.read_as_vmo()?;
        ELF_VMO_CACHE.lock().insert(key, vmo.clone());
        Ok(vmo)
    }
}

impl LinuxProcess {
    /// Lookup INode from the process.
    ///
    /// - If `path` is relative, then it is interpreted relative to the directory
    ///   referred to by the file descriptor `dirfd`.
    ///
    /// - If the `dirfd` is the special value `AT_FDCWD`, then the directory is
    ///   current working directory of the process.
    ///
    /// - If `path` is absolute, then `dirfd` is ignored.
    ///
    /// - If `follow` is true, then dereference `path` if it is a symbolic link.
    pub fn lookup_inode_at(
        &self,
        dirfd: FileDesc,
        path: &str,
        follow: bool,
    ) -> LxResult<Arc<dyn INode>> {
        self.lookup_inode_at_by(dirfd, path, follow, Walker::Caller)
    }

    /// [`Self::lookup_inode_at`], searching each directory on the way as
    /// `walker` may.
    pub fn lookup_inode_at_by(
        &self,
        dirfd: FileDesc,
        path: &str,
        follow: bool,
        walker: Walker,
    ) -> LxResult<Arc<dyn INode>> {
        let mut walked = self.walked_by(walker);
        self.lookup_inode_at_inner(dirfd, path, follow, FOLLOW_MAX_DEPTH, &mut walked)
    }

    /// [`Self::lookup_inode_at`], and where the walk ended: what Linux names
    /// the file by (`d_path`), from the root, through no link, and with the
    /// pid in place of `/proc/self`.
    pub fn lookup_inode_walked(
        &self,
        dirfd: FileDesc,
        path: &str,
        follow: bool,
    ) -> LxResult<(Arc<dyn INode>, Walked)> {
        self.lookup_inode_walked_by(dirfd, path, follow, Walker::Caller)
    }

    /// [`Self::lookup_inode_walked`], searching each directory on the way
    /// as `walker` may.
    pub fn lookup_inode_walked_by(
        &self,
        dirfd: FileDesc,
        path: &str,
        follow: bool,
        walker: Walker,
    ) -> LxResult<(Arc<dyn INode>, Walked)> {
        let mut walked = self.walked_by(walker);
        let inode =
            self.lookup_inode_at_inner(dirfd, path, follow, FOLLOW_MAX_DEPTH, &mut walked)?;
        Ok((inode, walked))
    }

    fn lookup_inode_at_inner(
        &self,
        dirfd: FileDesc,
        path: &str,
        follow: bool,
        proc_self_exe_budget: usize,
        walked: &mut Walked,
    ) -> LxResult<Arc<dyn INode>> {
        debug!(
            "lookup_inode_at: dirfd: {:?}, cwd: {:?}, path: {:?}, follow: {:?}",
            dirfd,
            // Not the checked path: checking it is a lookup of its own.
            self.working_directory_as_entered(),
            path,
            follow
        );
        // `getname_flags`: an empty path is `ENOENT` unless the syscall asked
        // for `LOOKUP_EMPTY` (`AT_EMPTY_PATH`), and the callers that did
        // resolve the descriptor themselves before coming here. The VFS walk
        // below takes "" as "this directory", so `stat("")`, `open("")`,
        // `access("")`, `chdir("")` and `execve("")` all named the current
        // directory (or `dirfd`): `[ -e "$unset" ]` was true in every shell.
        if path.is_empty() {
            return Err(LxError::ENOENT);
        }
        // A trailing slash is `LOOKUP_DIRECTORY | LOOKUP_FOLLOW` on the last
        // component (`path_init`: `if (*s == '/') ... nd->flags |=
        // LOOKUP_DIRECTORY` via `link_path_walk`'s `nd->last.name[len]`):
        // what it names must be a directory, `ENOTDIR` otherwise, and a
        // symlink there is followed even by `lstat` and `O_NOFOLLOW`. The
        // walk skips empty components, so `stat("f/")` on a regular file
        // used to succeed and `lstat("l/")` returned the link itself.
        let trailing_slash = path.ends_with('/');
        let follow = follow || trailing_slash;
        let inode = self.lookup_inode_at_walk(dirfd, path, follow, proc_self_exe_budget, walked)?;
        if trailing_slash && inode.metadata()?.type_ != FileType::Dir {
            return Err(LxError::ENOTDIR);
        }
        Ok(inode)
    }

    /// The walk itself, on a path already known to be non-empty.
    fn lookup_inode_at_walk(
        &self,
        dirfd: FileDesc,
        path: &str,
        follow: bool,
        proc_self_exe_budget: usize,
        walked: &mut Walked,
    ) -> LxResult<Arc<dyn INode>> {
        // An absolute link starts over at this process's root, from `/proc`
        // or `/dev` as from anywhere.
        let root = self.root_inode();
        walked.root = Some(root.clone());
        // The special paths below are each in `/proc/<pid>`, where `self` is
        // the calling process, as `fd` takes it.
        let in_proc_self = |walked: &mut Walked, rest: core::fmt::Arguments| {
            let pid = kernel_hal::thread::get_current_thread()
                .and_then(|t| t.downcast::<zircon_object::task::Thread>().ok())
                .map_or(0, |t| t.proc().id());
            walked.set(&format!("/proc/{}/{}", pid, rest));
            pid
        };
        // hard code special path
        if path == "/proc/self/exe" {
            if follow {
                let exe = self.execute_path();
                // Recursion guard: if execute_path is itself the magic link
                // (a binary exec'd via execve("/proc/self/exe") before the
                // execve-side canonicalization existed, or any future path
                // that reintroduces it), recursing here would never terminate
                // — the runaway recursion overflows the guard-page-less
                // coroutine stack into neighbouring heap allocations (the
                // root cause of the `timeout -s TERM 1 sleep 5` corruption;
                // see docs/README-crash-repro.md). Fail with ELOOP like a
                // real symlink cycle instead.
                if proc_self_exe_budget == 0 || exe.is_empty() || exe == "/proc/self/exe" {
                    return Err(LxError::ELOOP);
                }
                // A magic link: nothing on the way to the program is searched.
                let search = walked.search.take();
                let exe = self.lookup_inode_at_inner(
                    FileDesc::CWD,
                    &exe,
                    true,
                    proc_self_exe_budget - 1,
                    walked,
                );
                walked.search = search;
                return exe;
            }
            let pid = in_proc_self(walked, format_args!("exe"));
            return Ok(Arc::new(proc_self::ProcessLink::new(
                pid,
                proc_self::Held::Program,
                &self.execute_path(),
            )));
        }
        if path == "/proc/self/fd" || path == "/proc/self/fd/" {
            // "/proc/self" is the CALLING process. This used to take the Linux
            // parent's Process (via a misnamed helper that did
            // `parent.upgrade().unwrap()`). So readdir("/proc/self/fd") listed
            // the parent's descriptors: verified in QEMU, where
            //   sh -c 'exec 7>/tmp/f; ls /proc/self/fd'
            // printed 0 1 2 plus stale numbers, omitting the fd 7 that the
            // same shell could demonstrably still write through. Worse, for a
            // process that was never forked `parent` is Weak::default(), so
            // that unwrap would have panicked the kernel.
            //
            // Every caller reaches here from a syscall on behalf of the
            // current thread, so the current thread's process IS `self`; take
            // it from the HAL, which is the same pattern the signal code uses.
            // This matters beyond `ls`: libdbus's
            // _dbus_fd_set_all_close_on_exec() walks /proc/self/fd and applies
            // fcntl (or, in its _dbus_close_all() form, close) to every number
            // it reads back -- against a foreign listing that acts on the
            // wrong descriptors.
            let proc = kernel_hal::thread::get_current_thread()
                .and_then(|t| t.downcast::<zircon_object::task::Thread>().ok())
                .map(|t| t.proc().clone())
                .ok_or(LxError::ENOENT)?;
            in_proc_self(walked, format_args!("fd"));
            return Ok(Arc::new(proc_self::ProcSelfFdDir { process: proc }));
        }
        let (fd_dir_path, fd_name) = split_path(path);
        if fd_dir_path == "/proc/self/fd" {
            // A name that is no open descriptor is not in the directory:
            // `ENOENT`, as its listing and Linux say, not `EBADF` or `EINVAL`.
            let fd = FileDesc::try_from(fd_name).map_err(|_| LxError::ENOENT)?;
            let file = self.get_file_like(fd).map_err(|_| LxError::ENOENT)?;
            let pid = in_proc_self(walked, format_args!("fd/{}", i32::from(fd)));
            if !follow {
                return Ok(Arc::new(proc_self::FdLink::of(pid, fd, &file)));
            }
            // Magic link: resolve to the open file itself (like Linux), so
            // execve("/proc/self/fd/N") runs the file, not the symlink's path
            // text, and the walk ends where the file is (`nd_jump_link`). A
            // descriptor that is no file leads to its object.
            let (inode, name) = proc_self::fd_target(file);
            walked.jump_to(&name);
            return Ok(inode);
        }

        let follow_max_depth = if follow { FOLLOW_MAX_DEPTH } else { 0 };
        if path.starts_with('/') {
            if let Some(result) = lookup_virtual_fs(path, follow_max_depth, walked) {
                return result;
            }
            // Absolute path on the real filesystem: the base inode is
            // irrelevant (`lookup_follow` jumps straight to the fs root for a
            // leading '/'), so skip the CWD walk entirely — it re-resolved the
            // whole working directory from the root on every lookup only to
            // throw the result away — and serve repeats from the path cache.
            // The dynamic linker and xkb/fontconfig setup of a desktop session
            // do hundreds of absolute open/stat calls over the same library
            // and data paths per process start; each was a full per-component
            // VFS walk (two String allocations + a directory scan per
            // component on SFS) before this. A miss is cached too: ld.so
            // probes `/lib/<soname>` (ENOENT) before `/usr/lib/<soname>` for
            // every library of every process, and that probe was a disk walk
            // each time.
            if follow {
                if let Some(inode) = dcache::get(&root, path, walked) {
                    return Ok(inode);
                }
                if dcache::is_absent(&root, path) {
                    return Err(LxError::ENOENT);
                }
            }
            // The epoch from before the walk. A name created or removed
            // while it ran must not be published as the answer.
            let seen = dcache::epoch();
            let inode = match root.lookup_walked(path, follow_max_depth, Some(walked)) {
                Ok(inode) => inode,
                Err(rcore_fs::vfs::FsError::EntryNotFound) if follow => {
                    dcache::note_absent(seen, &root, path, walked);
                    return Err(LxError::ENOENT);
                }
                Err(e) => return Err(e.into()),
            };
            if follow {
                dcache::remember(seen, &root, path, &inode, walked);
            }
            return Ok(inode);
        }
        if dirfd == FileDesc::CWD && follow {
            if let Some(found) = self.lookup_from_cwd_cached(&root, path, follow_max_depth, walked)
            {
                return found;
            }
        }
        // The walk goes on from where the directory is, by its name.
        let (start, from) = if dirfd == FileDesc::CWD {
            self.working_directory()?
        } else {
            // `path_init`: a `dirfd` open on a socket or an eventfd is
            // `ENOTDIR`, as one open on a regular file is.
            let file = self.get_file_or(dirfd, LxError::ENOTDIR)?;
            (file.inode(), file.path().clone())
        };
        walked.set(&from);
        Ok(start.lookup_walked(path, follow_max_depth, Some(walked))?)
    }

    /// Lookup INode from the process.
    ///
    /// see `lookup_inode_at`
    pub fn lookup_inode(&self, path: &str) -> LxResult<Arc<dyn INode>> {
        self.lookup_inode_at(FileDesc::CWD, path, true)
    }
}

/// The two ends of a path the VFS walk read wrongly: the empty path, which
/// it took for "this directory" and `getname_flags` refuses, and a trailing
/// slash, which it skipped and Linux reads as "must be a directory".
#[cfg(test)]
mod path_ending_tests;

// ---------------------------------------------------------------------------
// Path (dentry) cache for absolute lookups on the real filesystem: `dcache.rs`
// ---------------------------------------------------------------------------

/// Drop every cached path→inode mapping. Call after any operation that
/// creates, removes, renames or re-mounts anything in the file namespace.
pub fn dcache_invalidate() {
    dcache::invalidate();
}

/// Split a `path` str to `(base_path, file_name)`
pub fn split_path(path: &str) -> (&str, &str) {
    let path = path.trim_end_matches('/');
    match path.rsplit_once('/') {
        Some(("", file_name)) => ("/", file_name),
        Some((dir_path, file_name)) => (dir_path, file_name),
        None => (".", path),
    }
}

#[cfg(test)]
mod devfs_once_tests;

#[cfg(test)]
mod mount_lookup_tests;

#[cfg(test)]
mod udev_db_tests;

#[cfg(test)]
mod tests {
    use super::split_path;

    /// `file_can_poll`: a regular file or a directory has no poll operation
    /// unless it is a procfs or sysfs node; anything else polls.
    #[test]
    fn only_plain_files_and_directories_outside_proc_and_sys_cannot_be_epolled() {
        use super::{File, FileLike, OpenFlags};
        use alloc::string::String;
        use alloc::sync::Arc;
        use rcore_fs::vfs::{FileType, FsError, INode, Metadata, PollStatus, Timespec};

        struct Typed(FileType);
        impl INode for Typed {
            fn read_at(&self, _: usize, _: &mut [u8]) -> rcore_fs::vfs::Result<usize> {
                Err(FsError::NotSupported)
            }
            fn write_at(&self, _: usize, buf: &[u8]) -> rcore_fs::vfs::Result<usize> {
                Ok(buf.len())
            }
            fn poll(&self) -> rcore_fs::vfs::Result<PollStatus> {
                Err(FsError::NotSupported)
            }
            fn metadata(&self) -> rcore_fs::vfs::Result<Metadata> {
                Ok(Metadata {
                    dev: 1,
                    inode: 9,
                    size: 0,
                    blk_size: 4096,
                    blocks: 0,
                    atime: Timespec { sec: 0, nsec: 0 },
                    mtime: Timespec { sec: 0, nsec: 0 },
                    ctime: Timespec { sec: 0, nsec: 0 },
                    type_: self.0,
                    mode: 0o644,
                    nlinks: 1,
                    uid: 0,
                    gid: 0,
                    rdev: 0,
                })
            }
            fn as_any_ref(&self) -> &dyn core::any::Any {
                self
            }
        }
        let open = |type_: FileType, path: &str| {
            File::new(
                Arc::new(Typed(type_)),
                OpenFlags::RDONLY,
                String::from(path),
            )
        };
        assert!(!open(FileType::File, "/var/log/messages").can_epoll());
        assert!(!open(FileType::Dir, "/etc").can_epoll());
        assert!(open(FileType::NamedPipe, "/run/ctl.fifo").can_epoll());
        assert!(open(FileType::CharDevice, "/dev/input/event0").can_epoll());
        assert!(open(FileType::Socket, "/run/x.sock").can_epoll());
        assert!(open(FileType::File, "/proc/self/mounts").can_epoll());
        assert!(open(FileType::File, "/sys/class/drm/card0/status").can_epoll());
        assert!(open(FileType::Dir, "/sys/class/drm").can_epoll());
    }

    /// Only terminals are terminals: the poll/select slow tick keys on this,
    /// and a device node (ALSA pcm/timer, DRM, input) classified as one put
    /// PulseAudio's sink thread on a 100 ms re-scan.
    #[test]
    fn only_terminal_inodes_are_terminals() {
        use super::{File, FileLike, OpenFlags};
        use alloc::string::String;
        use alloc::sync::Arc;
        use rcore_fs::vfs::{FileType, FsError, INode, Metadata, PollStatus, Timespec};

        struct Plain;
        impl INode for Plain {
            fn read_at(&self, _: usize, _: &mut [u8]) -> rcore_fs::vfs::Result<usize> {
                Err(FsError::NotSupported)
            }
            fn write_at(&self, _: usize, buf: &[u8]) -> rcore_fs::vfs::Result<usize> {
                Ok(buf.len())
            }
            fn poll(&self) -> rcore_fs::vfs::Result<PollStatus> {
                Err(FsError::NotSupported)
            }
            fn metadata(&self) -> rcore_fs::vfs::Result<Metadata> {
                Ok(Metadata {
                    dev: 1,
                    inode: 7,
                    size: 0,
                    blk_size: 4096,
                    blocks: 0,
                    atime: Timespec { sec: 0, nsec: 0 },
                    mtime: Timespec { sec: 0, nsec: 0 },
                    ctime: Timespec { sec: 0, nsec: 0 },
                    type_: FileType::CharDevice,
                    mode: 0o666,
                    nlinks: 1,
                    uid: 0,
                    gid: 0,
                    rdev: 0,
                })
            }
            fn as_any_ref(&self) -> &dyn core::any::Any {
                self
            }
        }

        let dev = File::new(
            Arc::new(Plain),
            OpenFlags::RDWR,
            String::from("/dev/snd/timer"),
        );
        assert!(dev.is_char_device());
        assert!(dev.can_epoll(), "a device node polls");
        assert!(
            !dev.is_terminal(),
            "a char device is not a terminal by itself"
        );
        let ptmx = File::new(
            Arc::new(super::pty::PtmxINode),
            OpenFlags::RDWR,
            String::from("/dev/ptmx"),
        );
        assert!(!ptmx.is_terminal(), "the cloning node is not a pty end");
        let tty = File::new(
            super::stdio::STDOUT.clone(),
            OpenFlags::WRONLY,
            String::from("/dev/tty1"),
        );
        assert!(tty.is_terminal());
        let vt = File::new(
            super::stdio::current_vt_tty(),
            OpenFlags::RDWR,
            String::from("/dev/console"),
        );
        assert!(vt.is_terminal());
    }

    /// `write(2)` to a terminal took the kernel down: the page-cache lookup
    /// keyed the inode by `fs()`, whose default was `unimplemented!()`; then
    /// `write(2)` to `/dev/null` did the same, because `rcore-fs-devfs`
    /// overrides `fs()` with its own `unimplemented!()`. Inodes that are not
    /// regular files must be looked up -- and never found -- without `fs()`
    /// being called at all.
    #[test]
    fn cache_lookups_survive_an_inode_without_a_filesystem() {
        use alloc::sync::Arc;
        use rcore_fs::vfs::{FileSystem, FileType, FsError, INode, Metadata, PollStatus, Timespec};

        struct Tty;
        impl INode for Tty {
            fn fs(&self) -> Arc<dyn FileSystem> {
                unimplemented!("a device node's fs() must never be asked")
            }
            fn read_at(&self, _: usize, _: &mut [u8]) -> rcore_fs::vfs::Result<usize> {
                Err(FsError::NotSupported)
            }
            fn write_at(&self, _: usize, buf: &[u8]) -> rcore_fs::vfs::Result<usize> {
                Ok(buf.len())
            }
            fn poll(&self) -> rcore_fs::vfs::Result<PollStatus> {
                Err(FsError::NotSupported)
            }
            fn metadata(&self) -> rcore_fs::vfs::Result<Metadata> {
                Ok(Metadata {
                    dev: 1,
                    inode: 5,
                    size: 0,
                    blk_size: 4096,
                    blocks: 0,
                    atime: Timespec { sec: 0, nsec: 0 },
                    mtime: Timespec { sec: 0, nsec: 0 },
                    ctime: Timespec { sec: 0, nsec: 0 },
                    type_: FileType::CharDevice,
                    mode: 0o620,
                    nlinks: 1,
                    uid: 0,
                    gid: 0,
                    rdev: 0,
                })
            }
            fn as_any_ref(&self) -> &dyn core::any::Any {
                self
            }
        }

        let tty: Arc<dyn INode> = Arc::new(Tty);
        let mut buf = [0u8; 16];
        super::file::cache_overlay_read(&tty, 0, &mut buf);
        super::file::cache_overlay_write(&tty, 0, b"hello, world");
        super::file::cache_truncate(&tty, 0);
        assert_eq!(buf, [0u8; 16]);
    }

    /// The page cache IS the file: what a `MAP_SHARED` mapping stores,
    /// `read(2)` returns; what `write(2)` stores, mappings see; the cache
    /// grows with the file and forgets what truncate removed. These are the
    /// `firefox-probe` "mapping coherence" checks that all failed in the guest.
    #[async_std::test]
    async fn page_cache_is_the_file() {
        use super::{new_memfd, FileLike};
        use alloc::sync::Arc;
        let f = new_memfd("coherence", 0).unwrap();
        f.set_len(3 * 4096).unwrap();
        let (vmo, off) = f.get_vmo_shared(0, 3 * 4096).unwrap();
        assert_eq!(off, 0);
        // A store through the mapping is what pread must return.
        vmo.write(100, &[0x5a]).unwrap();
        let mut b = [0u8; 1];
        assert_eq!(f.read_at(100, &mut b).await.unwrap(), 1);
        assert_eq!(b[0], 0x5a, "pread must see a mapping store");
        // Page 1 not yet faulted: the write goes to the inode and the first
        // fault fills from it.
        f.write_at(4096, &[0x77]).unwrap();
        let mut c = [0u8; 1];
        vmo.read(4096, &mut c).unwrap();
        assert_eq!(c[0], 0x77);
        // Now the page is committed: pwrite must land in it.
        f.write_at(4096, &[0x78]).unwrap();
        vmo.read(4096, &mut c).unwrap();
        assert_eq!(
            c[0], 0x78,
            "a mapping must see a pwrite into a faulted page"
        );
        // Growth keeps ONE cache: a longer mapping extends it.
        f.set_len(64 * 4096).unwrap();
        let (vmo2, _) = f.get_vmo_shared(0, 64 * 4096).unwrap();
        assert!(
            Arc::ptr_eq(&vmo, &vmo2),
            "a longer mapping must extend the cache, not snapshot it"
        );
        assert!(vmo2.len() >= 64 * 4096);
        vmo2.read(100, &mut b).unwrap();
        assert_eq!(b[0], 0x5a);
        vmo2.write(40 * 4096, &[0x99]).unwrap();
        assert_eq!(f.read_at(40 * 4096, &mut b).await.unwrap(), 1);
        assert_eq!(b[0], 0x99, "pread must see a store into the grown tail");
        // Truncate forgets cached pages; nothing comes back after a regrow.
        f.set_len(0).unwrap();
        assert_eq!(vmo.committed_pages_in_range(0, 64), 0);
        f.set_len(4096).unwrap();
        vmo.read(100, &mut b).unwrap();
        assert_eq!(b[0], 0, "nothing comes back from before the truncate");
    }

    /// `mmap`'s offset is a raw machine word from userspace, and it arrives
    /// here in bytes, where the page cache adds it to the mapping length.
    ///
    /// `mmap(NULL, 4096, PROT_READ, MAP_SHARED, fd, 0xFFFFFFFFFFFFF000)` is
    /// page-aligned, so the one check this path had let it through, and
    /// `offset + len` wrapped to zero: a kernel panic in debug, and in release
    /// a cache that claimed to cover a window it does not.
    ///
    /// The syscall layer rejects that offset now, but `get_vmo_shared` is a
    /// trait method, so the invariant it owes its caller is asserted here:
    /// whatever it returns, `off + len` must fit inside the VMO, because
    /// `sys_mmap` computes `vmo.len() - off` from it.
    #[async_std::test]
    async fn a_mapping_offset_that_wraps_is_refused_not_wrapped() {
        use super::{new_memfd, FileLike};
        const PAGE: usize = 4096;
        let f = new_memfd("hostile-offset", 0).unwrap();
        f.set_len(4 * PAGE as u64).unwrap();
        // Make the cache exist first: the wrap used to be *worse* on this arm,
        // where a registered cache is returned for a window it cannot cover.
        let (_warm, _) = f.get_vmo_shared(0, PAGE).unwrap();

        for offset in [
            usize::MAX - PAGE + 1,     // sum wraps to exactly 0
            usize::MAX - 2 * PAGE + 1, // sum wraps to PAGE
            usize::MAX / PAGE * PAGE,  // the highest page-aligned offset there is
        ] {
            assert_eq!(offset % PAGE, 0, "the offsets under test are aligned");
            if let Ok((vmo, off)) = f.get_vmo_shared(offset, PAGE) {
                assert!(
                    off.checked_add(PAGE).is_some_and(|end| end <= vmo.len()),
                    "get_vmo_shared({:#x}) returned off={:#x} for a vmo of {:#x}: \
                     sys_mmap computes vmo.len() - off and would underflow",
                    offset,
                    off,
                    vmo.len()
                );
            }
        }
    }

    /// A read fault on a shared object commits a real page (so a later write
    /// through another mapping is seen); a private one still gets the global
    /// zero frame.
    #[test]
    fn shared_object_read_fault_commits_a_page() {
        use kernel_hal::MMUFlags;
        use zircon_object::vm::VmObject;
        let private = VmObject::new_paged(2);
        let p = private.commit_page(0, MMUFlags::READ).unwrap();
        assert_eq!(p, kernel_hal::mem::ZERO_FRAME.paddr());
        assert!(private.committed_paddr(0).is_none());
        let shared = VmObject::new_paged(2);
        shared.set_share_on_fork();
        let q = shared.commit_page(0, MMUFlags::READ).unwrap();
        assert_ne!(q, kernel_hal::mem::ZERO_FRAME.paddr());
        assert_eq!(shared.committed_paddr(0), Some(q));
    }

    #[test]
    fn split_paths() {
        assert_eq!(split_path("file"), (".", "file"));
        assert_eq!(split_path("dir/file"), ("dir", "file"));
        assert_eq!(split_path("/file"), ("/", "file"));
        assert_eq!(split_path("dir/file/"), ("dir", "file"));
        assert_eq!(split_path("/"), (".", ""));
    }

    /// Regression: `read_as_vmo` must hand back the file's bytes. It used to
    /// call `VmObject::set_content_size` after copying the file in, and that
    /// now zero-fills the range between the old (0) and the new content size,
    /// wiping every ELF image the kernel loaded (boot stuck at the logo with
    /// no shell or init). Spans several pages plus a partial tail page so both
    /// the whole-page and partial-page zeroing paths would show a regression.
    /// The executable cache is keyed by `(dev, ino, size, mtime)`. A
    /// rewrite of the same length with the `mtime` put back by `utimensat`
    /// left the key as it was, and the next `execve` loaded the old bytes --
    /// a script's old `#!` line among them. Every way a file's bytes change
    /// through an open file (`write`, `ftruncate`) forgets what was cached.
    #[test]
    fn a_rewritten_file_is_not_served_from_the_exec_cache() {
        use super::{File, FileLike, INodeExt, OpenFlags};
        use rcore_fs::vfs::{FileSystem, FileType};
        use rcore_fs_ramfs::RamFS;

        let fs = RamFS::new();
        let inode = fs
            .root_inode()
            .create("prog", FileType::File, 0o755)
            .unwrap();
        inode.write_at(0, b"#!/bin/sh\n").unwrap();
        let bytes_of = |inode: &alloc::sync::Arc<dyn rcore_fs::vfs::INode>| {
            let vmo = inode.read_as_vmo_cached().unwrap();
            let mut back = alloc::vec![0u8; vmo.content_size()];
            vmo.read(0, &mut back).unwrap();
            back
        };
        assert_eq!(bytes_of(&inode), b"#!/bin/sh\n");
        let before = inode.metadata().unwrap();
        let put_mtime_back = || {
            let mut m = inode.metadata().unwrap();
            m.mtime = before.mtime;
            inode.set_metadata(&m).unwrap();
        };

        let file = File::new(inode.clone(), OpenFlags::WRONLY, "/prog".into());
        file.write_at(0, b"#!/sec/et\n").unwrap();
        put_mtime_back();
        assert_eq!(inode.metadata().unwrap().size, before.size);
        assert_eq!(bytes_of(&inode), b"#!/sec/et\n");

        // `ftruncate` down and back up: the same size, all zeros.
        file.set_len(0).unwrap();
        file.set_len(before.size as u64).unwrap();
        put_mtime_back();
        assert_eq!(bytes_of(&inode), alloc::vec![0u8; before.size]);
    }

    #[test]
    fn read_as_vmo_keeps_file_bytes() {
        use super::INodeExt;
        use rcore_fs::vfs::{FileSystem, FileType};
        use rcore_fs_ramfs::RamFS;

        let fs = RamFS::new();
        let file = fs
            .root_inode()
            .create("elf", FileType::File, 0o644)
            .unwrap();
        let data: alloc::vec::Vec<u8> =
            (0..(3 * 4096 + 123)).map(|i| (i % 251) as u8 + 1).collect();
        file.write_at(0, &data).unwrap();
        assert_eq!(file.metadata().unwrap().size, data.len());

        let vmo = file.read_as_vmo().unwrap();
        assert_eq!(vmo.content_size(), data.len());
        let mut back = alloc::vec![0u8; data.len()];
        vmo.read(0, &mut back).unwrap();
        assert!(back == data, "read_as_vmo returned different bytes");
    }

    /// Mid-file EOF must fail the exec image read, not hand back a VMO whose
    /// unread tail is demand-zero. That shape let smoke tests pass the ELF
    /// header while busybox ash's `varinit_data` stayed NULL → SIGSEGV @ 0x0.
    #[test]
    fn read_as_vmo_rejects_mid_file_eof() {
        use super::INodeExt;
        use alloc::{string::String, sync::Arc};
        use rcore_fs::vfs::*;
        use rcore_fs_ramfs::RamFS;

        /// Reports a large size but only serves the first `cap` bytes.
        struct ShortFile {
            inner: Arc<dyn INode>,
            cap: usize,
            size: usize,
        }

        impl INode for ShortFile {
            fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize> {
                if offset >= self.cap {
                    return Ok(0);
                }
                let n = (self.cap - offset).min(buf.len());
                self.inner.read_at(offset, &mut buf[..n])
            }
            fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize> {
                self.inner.write_at(offset, buf)
            }
            fn poll(&self) -> Result<PollStatus> {
                self.inner.poll()
            }
            fn metadata(&self) -> Result<Metadata> {
                let mut m = self.inner.metadata()?;
                m.size = self.size;
                Ok(m)
            }
            fn set_metadata(&self, metadata: &Metadata) -> Result<()> {
                self.inner.set_metadata(metadata)
            }
            fn sync_all(&self) -> Result<()> {
                self.inner.sync_all()
            }
            fn sync_data(&self) -> Result<()> {
                self.inner.sync_data()
            }
            fn resize(&self, len: usize) -> Result<()> {
                self.inner.resize(len)
            }
            fn create(&self, name: &str, type_: FileType, mode: u32) -> Result<Arc<dyn INode>> {
                self.inner.create(name, type_, mode)
            }
            fn create2(
                &self,
                name: &str,
                type_: FileType,
                mode: u32,
                data: usize,
            ) -> Result<Arc<dyn INode>> {
                self.inner.create2(name, type_, mode, data)
            }
            fn link(&self, name: &str, other: &Arc<dyn INode>) -> Result<()> {
                self.inner.link(name, other)
            }
            fn unlink(&self, name: &str) -> Result<()> {
                self.inner.unlink(name)
            }
            fn move_(&self, old: &str, target: &Arc<dyn INode>, new: &str) -> Result<()> {
                self.inner.move_(old, target, new)
            }
            fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
                self.inner.find(name)
            }
            fn get_entry(&self, id: usize) -> Result<String> {
                self.inner.get_entry(id)
            }
            fn io_control(&self, cmd: u32, data: usize) -> Result<usize> {
                self.inner.io_control(cmd, data)
            }
            fn mmap(&self, area: MMapArea) -> Result<()> {
                self.inner.mmap(area)
            }
            fn fs(&self) -> Arc<dyn FileSystem> {
                self.inner.fs()
            }
            fn as_any_ref(&self) -> &dyn core::any::Any {
                self.inner.as_any_ref()
            }
        }

        let fs = RamFS::new();
        let inner = fs
            .root_inode()
            .create("short", FileType::File, 0o644)
            .unwrap();
        let payload = alloc::vec![0xABu8; 8000];
        inner.write_at(0, &payload).unwrap();
        let short: Arc<dyn INode> = Arc::new(ShortFile {
            inner,
            cap: 8000,
            size: 40_000, // claims more than `cap` can deliver
        });
        assert!(
            short.read_as_vmo().is_err(),
            "a mid-file EOF must not yield a half-zero exec image"
        );
    }
}

/// Max number of symlinks to follow when resolving a single path. Linux uses
/// 40 (`MAXSYMLINKS`). It was 1, which is enough for a lone symlink but breaks
/// any path that chains several — notably the DRM sysfs hierarchy libdrm/Mesa
/// walk (`/sys/dev/char/226:0/device` -> PCI dir -> `subsystem`/`drm` symlinks).
/// When the budget ran out, `lookup_follow` left a symlink inode in place and
/// the next component failed with ENOTDIR ("Failed to get DRM device: Not a
/// directory").
///
/// It is public because the syscall layer walks links of its own against the
/// same budget: `real_path` in `linux-syscall`, which answers
/// `/proc/self/exe`, follows a path's links itself rather than asking the
/// lookup to. Two budgets that can drift apart would let an exec run a
/// program through more links than `/proc/self/exe` can name, so that one
/// derives from this one instead of repeating the number.
pub const FOLLOW_MAX_DEPTH: usize = 40;

/// Fast path for virtual filesystems mounted at `/proc`, `/sys`, and `/dev`.
/// Avoids ext2 directory scans on every access (VBox AHCI can stall there).
/// Which of the file systems that absolute paths reach without the mounts
/// `path` is in.
pub(crate) fn virtual_fs_top(path: &str) -> Option<&'static str> {
    ["/proc", "/sys", "/dev"].iter().copied().find(|top| {
        path.strip_prefix(*top)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    })
}

fn lookup_virtual_fs(
    path: &str,
    follow_times: usize,
    walked: &mut Walked,
) -> Option<LxResult<Arc<dyn INode>>> {
    let path = path.trim_end_matches('/');
    let top = virtual_fs_top(path)?;
    // Until there is a devfs, `/dev` is a directory of the root.
    let dev = match top {
        "/dev" => Some(DEVFS_ROOT.lock().clone()?),
        _ => None,
    };
    walked.set(top);
    let walked = Some(walked);
    let found = match dev {
        Some(root) if path == "/dev" => Ok(root as Arc<dyn INode>),
        Some(root) => {
            (root as Arc<dyn INode>).lookup_walked(&path["/dev/".len()..], follow_times, walked)
        }
        None if top == "/proc" => procfs::lookup_path(path, follow_times, walked),
        None => sysfs::lookup_path(path, follow_times, walked),
    };
    Some(found.map_err(LxError::from))
}

/// Rescans and registers partitions for a block device in devfs.
pub fn rescan_partitions(
    fname: &str,
    block: &Arc<dyn zcore_drivers::scheme::BlockScheme>,
    base_index: usize,
) -> LxResult<()> {
    // The `Arc` out of the lock before any I/O: a disk whose reads sleep (one
    // served by a process) gives the CPU away in the middle of the scan, and
    // whoever runs next and touches `/dev` would spin on this lock forever.
    let root = DEVFS_ROOT.lock().clone();
    if let Some(devfs_root) = root.as_ref() {
        // First, remove existing partition nodes (e.g. sda1..=sda15)
        for part_num in 1..=devfs::blockdev::MAX_PARTITIONS {
            let part_name = devfs::blockdev::partition_node_name(fname, part_num);
            let _ = devfs_root.remove(&part_name);
            eclipsefs_mount::forget_block_device(&part_name);
        }

        // Now, scan partitions. `scan_partitions` lee hasta 512 entradas GPT,
        // pero el minor de la partición `n` es `base_index + n` y cada disco
        // tiene reservadas dieciséis: la decimosexta caería sobre el minor base
        // del disco siguiente, y el barrido de arriba no la borraría nunca.
        let partitions = devfs::blockdev::scan_partitions(block);
        if partitions.len() > devfs::blockdev::MAX_PARTITIONS {
            warn!(
                "/dev/{}: {} particiones, sólo las {} primeras tienen nodo",
                fname,
                partitions.len(),
                devfs::blockdev::MAX_PARTITIONS
            );
        }
        for (part_idx, &(start_block, block_count)) in partitions
            .iter()
            .take(devfs::blockdev::MAX_PARTITIONS)
            .enumerate()
        {
            let part_num = part_idx + 1;
            let part_name = devfs::blockdev::partition_node_name(fname, part_num);
            let partition_driver = Arc::new(devfs::blockdev::PartitionBlock::new(
                block.clone(),
                format!("{}-part{}", fname, part_num),
                start_block,
                block_count,
            ));
            let part_dev_index = base_index + part_num;
            // El mismo registro que apunta el recorrido del arranque: sin esto,
            // una partición que apareciera en un re-escaneo (un `BLKRRPART`, o
            // un disco enchufado en caliente) no la encontraba `volume_members`
            // y el volumen EclipseFS que viviera en ella no se podía montar.
            eclipsefs_mount::register_block_device(&part_name, partition_driver.clone());
            if let Err(e) = devfs_root.add(
                &part_name,
                Arc::new(devfs::BlockDev::new(
                    part_dev_index,
                    partition_driver,
                    part_name.clone(),
                )),
            ) {
                warn!("failed to mknod /dev/{} during rescan: {:?}", &part_name, e);
            } else {
                info!(
                    "Rescanned and registered partition /dev/{} (start: {}, count: {})",
                    part_name, start_block, block_count
                );
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod user_argument_tests {
    //! The syscall ABI hands every argument over as a raw machine word, so a
    //! value that is **signed** in the uAPI arrives here with no sign left:
    //! `-1` reads as `0xFFFF_FFFF_FFFF_FFFF`. Linux checks each of these for
    //! a negative value and returns `EINVAL` before it touches the file.
    //! Letting one through means a `pwrite` at offset 2^64 - 1 or an
    //! `ftruncate` to sixteen exabytes, and the filesystem below will try to
    //! honour it.

    use super::*;

    #[test]
    fn a_negative_offset_is_refused() {
        // These are the bit patterns userspace gets from passing -1, -2 and
        // LONG_MIN as an `off_t`.
        assert!(user_offset(u64::MAX).is_err());
        assert!(user_offset(u64::MAX - 1).is_err());
        assert!(user_offset(1u64 << 63).is_err());
    }

    #[test]
    fn a_window_that_starts_negative_is_einval_not_eoverflow() {
        // The start is checked first, and with the same errno as everywhere
        // else: `copy_file_range` with a negative offset is a bad argument,
        // not an arithmetic accident.
        assert!(matches!(user_offset_end(u64::MAX, 1), Err(LxError::EINVAL)));
        assert!(matches!(
            user_offset_end(1u64 << 63, 0),
            Err(LxError::EINVAL)
        ));
    }

    #[test]
    fn a_window_whose_length_wraps_it_is_eoverflow() {
        // This is the case `user_offset` alone cannot see: the start is a
        // perfectly legal `off_t` and the *length* is what is hostile. Since
        // the offset is already non-negative here, a sum that wraps a `u64`
        // means a `count` with its top bit set -- the signed-argument hole
        // again, moved from the offset to the length. Linux answers EOVERFLOW,
        // a different errno on purpose: the offset was fine, the window is
        // not.
        assert!(matches!(
            user_offset_end(4096, usize::MAX),
            Err(LxError::EOVERFLOW)
        ));
        assert!(matches!(
            user_offset_end(1, usize::MAX),
            Err(LxError::EOVERFLOW)
        ));
        // Exactly no wrap is still accepted: the boundary is the wrap itself.
        assert_eq!(user_offset_end(1, usize::MAX - 1).unwrap(), u64::MAX);
    }

    #[test]
    fn a_huge_but_finite_window_is_not_refused() {
        // Deliberately NOT stricter than Linux. `copy_file_range(.., &0, ..,
        // &0, SIZE_MAX, 0)` passes `generic_copy_file_checks`' wrap test and
        // has its count shortened to the input's size after it, so a window
        // that ends above `i64::MAX` without wrapping has to be accepted
        // here too. (`sendfile` refuses a count above `SSIZE_MAX` on its own,
        // in `rw_verify_area`; that check is `user_len`, not this one.)
        let start = i64::MAX as u64 - 4096;
        assert!(user_offset_end(start, 1 << 20).is_ok());
        assert!(user_offset_end(i64::MAX as u64, 1).is_ok());
    }

    #[test]
    fn an_ordinary_window_comes_back_as_its_end() {
        assert_eq!(user_offset_end(0, 0).unwrap(), 0);
        assert_eq!(user_offset_end(0, 4096).unwrap(), 4096);
        assert_eq!(user_offset_end(1000, 24).unwrap(), 1024);
    }

    #[test]
    fn the_refusal_is_einval() {
        // `pread` returning the wrong errno sends libc down a different
        // path; EBADF in particular would have a caller close the fd.
        assert!(matches!(user_offset(u64::MAX), Err(LxError::EINVAL)));
        assert!(matches!(user_len(usize::MAX), Err(LxError::EINVAL)));
    }

    #[test]
    fn every_offset_a_file_can_really_have_is_accepted() {
        // The boundary is the sign bit, not some smaller cap: a file offset
        // is allowed all 63 bits.
        assert_eq!(user_offset(0).unwrap(), 0);
        assert_eq!(user_offset(1).unwrap(), 1);
        assert_eq!(
            user_offset(i64::MAX as u64).unwrap(),
            i64::MAX as u64,
            "the largest offset an off_t can name"
        );
        assert!(user_offset((1u64 << 63) - 1).is_ok());
    }

    #[test]
    fn a_negative_length_is_refused() {
        assert!(user_len(usize::MAX).is_err());
        assert!(user_len(1usize << 63).is_err());
    }

    #[test]
    fn a_zero_length_is_not_negative() {
        // `ftruncate(fd, 0)` empties a file and is the single most common
        // call; only `fallocate` treats zero as an error, and it does that
        // itself.
        assert_eq!(user_len(0).unwrap(), 0);
    }

    #[test]
    fn every_length_a_file_can_really_have_is_accepted() {
        assert_eq!(user_len(1).unwrap(), 1);
        assert_eq!(user_len(isize::MAX as usize).unwrap(), isize::MAX as usize);
    }

    #[test]
    fn the_two_checks_draw_the_line_in_the_same_place() {
        // One is for `u64` and the other for `usize`, and on a 64-bit target
        // they must agree, or a `pwrite` and an `ftruncate` would disagree
        // about the same number.
        for shift in 0..64u32 {
            let v = 1u64 << shift;
            assert_eq!(
                user_offset(v).is_ok(),
                user_len(v as usize).is_ok(),
                "1 << {}",
                shift
            );
        }
    }
}

#[cfg(test)]
mod memfd_registry_tests;

#[cfg(test)]
mod memfd_seal_tests;

#[cfg(test)]
mod memfd_args_tests;

#[cfg(test)]
mod root_probe_tests;

#[cfg(test)]
mod unmount_tests;
