//! File handle for process

use alloc::{boxed::Box, string::String, sync::Arc, vec::Vec};

use async_trait::async_trait;
use core::sync::atomic::{AtomicU64, Ordering};

use super::yielding::YieldingRwLock;

use rcore_fs::vfs::{FileType, FsError, INode, Metadata, PollStatus};
use zircon_object::object::*;
use zircon_object::vm::{pages, VmObject, PAGE_SIZE};

use super::FileLike;
use crate::error::{LxError, LxResult};

mod append;
mod atime;
mod dirlist;
mod fsize;
pub mod setid;
mod watch;
pub use watch::FileWatch;
pub(super) mod writeback;
use crate::sync::{TurnGate, TurnGuard};
pub use writeback::{
    flush_before_stat, grow_cached, punch_cached, resize_cached, sync_page_cache,
    sync_shared_file_vmo,
};

bitflags::bitflags! {
    /// File open flags
    pub struct OpenFlags: usize {
        /// read only
        const RDONLY = 0;
        /// write only
        const WRONLY = 1;
        /// read write
        const RDWR = 2;
        /// create file if it does not exist
        const CREATE = 1 << 6;
        /// error if CREATE and the file exists
        const EXCLUSIVE = 1 << 7;
        /// do not make this the controlling terminal
        const NOCTTY = 1 << 8;
        /// truncate file upon open
        const TRUNCATE = 1 << 9;
        /// append on each write
        const APPEND = 1 << 10;
        /// non block open
        const NON_BLOCK = 1 << 11;
        /// a write returns once the data is on the disk (`O_DSYNC`)
        const DSYNC = 1 << 12;
        /// signal-driven I/O
        const ASYNC = 1 << 13;
        /// bypass the page cache
        const DIRECT = 1 << 14;
        /// allow a size that does not fit a 32-bit `off_t`; meaningless here
        const LARGEFILE = 1 << 15;
        /// `ENOTDIR` unless the path names a directory
        const DIRECTORY = 1 << 16;
        /// `ELOOP` if the last component of the path is a symbolic link
        const NOFOLLOW = 1 << 17;
        /// do not update the access time on read
        const NOATIME = 1 << 18;
        /// close on exec
        const CLOEXEC = 1 << 19;
        /// a write returns once data AND metadata are on the disk.
        /// `O_SYNC` is `__O_SYNC | O_DSYNC` upstream, both bits together.
        const SYNC = (1 << 20) | (1 << 12);
        /// `O_PATH`: open the FILE ITSELF, not its contents. The descriptor
        /// names a place in the tree and nothing more -- it is neither
        /// readable nor writable -- and what it is for is `fstat`, `fchdir`
        /// and standing in as the `dirfd` of an `*at` call.
        ///
        /// It is also what `ps` opens: procps-ng's `look_up_our_self`
        /// (`library/readproc.c`) does
        /// `open("/proc/self", O_PATH|O_DIRECTORY)` and, when that fails,
        /// prints "Error, do this: mount -t proc proc /proc" and `_exit(47)`.
        /// Refusing the flag therefore took down every procps tool -- `ps`,
        /// `top`, `free`, `vmstat`, `w`, `uptime`, `pgrep`, `pkill` -- with a
        /// message about a filesystem that was mounted all along.
        const PATH = 1 << 21;
    }
}

impl OpenFlags {
    /// `O_PATH`: the descriptor names a place in the tree, not an open file.
    pub fn is_path(self) -> bool {
        self.contains(Self::PATH)
    }
    /// check if the OpenFlags is readable
    ///
    /// Never under `O_PATH`, whatever the access mode says. `O_RDONLY` is
    /// `0`, so an `O_PATH` open that named no mode at all would otherwise
    /// read as readable, and `read(2)` on such a descriptor is `EBADF` --
    /// which every reader here already answers off this one question.
    pub fn readable(self) -> bool {
        if self.is_path() {
            return false;
        }
        let b = self.bits() & 0b11;
        b == Self::RDONLY.bits() || b == Self::RDWR.bits()
    }
    /// check if the OpenFlags is writable
    pub fn writable(self) -> bool {
        if self.is_path() {
            return false;
        }
        let b = self.bits() & 0b11;
        b == Self::WRONLY.bits() || b == Self::RDWR.bits()
    }
    /// check if the OpenFlags caontains append
    pub fn is_append(self) -> bool {
        self.contains(Self::APPEND)
    }
    /// check if the OpenFlags caontains non-block
    pub fn non_block(self) -> bool {
        self.contains(Self::NON_BLOCK)
    }
    /// close on exec
    pub fn close_on_exec(self) -> bool {
        self.contains(Self::CLOEXEC)
    }
    /// The flags as `F_GETFL` and `/proc/<pid>/fdinfo` report them: without
    /// the ones that only mattered while opening. `build_open_flags` strips
    /// `O_CLOEXEC` and `do_dentry_open` strips `O_CREAT|O_EXCL|O_NOCTTY|O_TRUNC`
    /// before they reach `f_flags`. Here they stay in the stored flags (the
    /// `O_CLOEXEC` record seeds the descriptor's bit), so `F_GETFL` reported
    /// them all and a `F_GETFL == O_RDONLY` test on an `O_CLOEXEC` open failed.
    pub fn status(self) -> Self {
        self - (Self::CREATE | Self::EXCLUSIVE | Self::NOCTTY | Self::TRUNCATE | Self::CLOEXEC)
    }
    /// The bits `fcntl(F_SETFL)` may change: `SETFL_MASK` in `fs/fcntl.c`,
    /// the status flags. The access mode, the creation flags and `O_CLOEXEC`
    /// (per descriptor, `F_SETFD`) are not among them. Linux's mask is
    /// `O_APPEND|O_ASYNC|O_DIRECT|O_NOATIME|O_NONBLOCK`; without `DIRECT` and
    /// `NOATIME` here, `F_SETFL` could neither set nor clear them.
    fn setfl_mask() -> Self {
        Self::APPEND | Self::NON_BLOCK | Self::ASYNC | Self::DIRECT | Self::NOATIME
    }
    /// What an open file's flags become after `fcntl(F_SETFL, requested)`.
    /// Linux (`setfl`) copies only `SETFL_MASK` out of the argument and keeps
    /// everything else as it was, so `F_SETFL(O_NONBLOCK)` on a read-write
    /// file leaves its `O_CLOEXEC` record alone and `F_SETFL(O_CLOEXEC)`
    /// sets nothing. Handing the raw argument to `set_flags`, which copies
    /// that record, did both.
    pub fn after_setfl(current: Self, requested: Self) -> Self {
        (current - Self::setfl_mask()) | (requested & Self::setfl_mask())
    }
    /// Take from `requested` the bits [`FileLike::set_flags`] accepts: the
    /// status flags, and the creation-time `O_CLOEXEC` record that the dup
    /// paths clear before installing a copy. Every `set_flags` used to spell
    /// this out by hand, and the ones that spelled nothing (eventfd,
    /// signalfd, timerfd, inotify) silently dropped the request, so an
    /// `fcntl(F_SETFL, O_NONBLOCK)` on them changed nothing and the next read
    /// with nothing pending blocked for good.
    pub fn take_settable(&mut self, requested: Self) {
        for bit in [
            Self::APPEND,
            Self::NON_BLOCK,
            Self::ASYNC,
            Self::DIRECT,
            Self::NOATIME,
            Self::CLOEXEC,
        ] {
            self.set(bit, requested.contains(bit));
        }
    }
}

bitflags::bitflags! {
    pub struct PollEvents: u16 {
        /// There is data to read.
        const IN = 0x0001;
        /// There is urgent data to read: only a packet-mode pty master's
        /// status ([`FileLike::urgent`](super::FileLike::urgent)).
        const PRI = 0x0002;
        /// Writing is now possible.
        const OUT = 0x0004;
        /// Error condition (return only)
        const ERR = 0x0008;
        /// Hang up (return only)
        const HUP = 0x0010;
        /// Invalid request: fd not open (return only)
        const INVAL = 0x0020;
        /// Normal data may be read: the same condition as `IN`, under the
        /// name System V streams gave it. Linux reports the two together
        /// (`EPOLLIN | EPOLLRDNORM` in every `poll` method), so a caller
        /// that asks for this one alone is woken and told.
        const RDNORM = 0x0040;
        /// Priority band data may be read. Never reported, like `PRI`.
        const RDBAND = 0x0080;
        /// Normal data may be written: `OUT` under its streams name, and
        /// reported with it.
        const WRNORM = 0x0100;
        /// Priority data may be written. Never reported.
        const WRBAND = 0x0200;
        /// The peer of a stream socket will send no more: it closed, or shut
        /// down its writing half, or this end shut down reading
        /// (`POLLRDHUP` / `EPOLLRDHUP`, Linux's `RCV_SHUTDOWN`). Reported
        /// only when asked for, and only by the files that know
        /// ([`FileLike::read_hangup`](super::FileLike::read_hangup)).
        const RDHUP = 0x2000;
    }
}

impl PollEvents {
    /// Every bit that asks about reading: `IN` and its streams alias, plus
    /// the urgent-data pair, which a poller sets to be woken by the same
    /// readable transition.
    pub const READ_INTEREST: Self = Self::from_bits_truncate(
        Self::IN.bits() | Self::PRI.bits() | Self::RDNORM.bits() | Self::RDBAND.bits(),
    );
    /// Every bit that asks about writing. See [`READ_INTEREST`](Self::READ_INTEREST).
    pub const WRITE_INTEREST: Self =
        Self::from_bits_truncate(Self::OUT.bits() | Self::WRNORM.bits() | Self::WRBAND.bits());

    /// Whether this interest set asks about reading. Every reader that used
    /// to spell this `contains(IN)` answered "no" to a set of `RDNORM`
    /// alone, so a pidfd, an eventfd or a syncobj polled under the streams
    /// name was never reported and never woken.
    pub fn wants_read(self) -> bool {
        self.intersects(Self::READ_INTEREST)
    }

    /// Whether this interest set asks about writing. See
    /// [`wants_read`](Self::wants_read).
    pub fn wants_write(self) -> bool {
        self.intersects(Self::WRITE_INTEREST)
    }

    /// The readiness a [`PollStatus`] stands for, as the bits every Linux
    /// `poll` method returns for it before the caller's mask is applied:
    /// `IN | RDNORM` when there is something to read, `OUT | WRNORM` when a
    /// write would not block, `ERR` and `HUP` as they are.
    ///
    /// The `RDNORM`/`WRNORM` half used to be missing, so a `pollfd` asking
    /// for `POLLRDNORM` alone (the shape Windows-born code and the streams
    /// manuals use) never had its `revents` set: `poll` slept through the
    /// data and `epoll_wait` never reported the fd.
    pub fn ready(status: &PollStatus) -> Self {
        let mut ready = Self::empty();
        if status.read {
            ready |= Self::IN | Self::RDNORM;
        }
        if status.write {
            ready |= Self::OUT | Self::WRNORM;
        }
        if status.error {
            ready |= Self::ERR;
        }
        if status.hangup {
            ready |= Self::HUP;
        }
        ready
    }

    /// What `poll(2)` writes to `revents` for a status, given the `events`
    /// the caller asked for: [`ready`](Self::ready) masked by the request,
    /// except that `ERR` and `HUP` are reported whether asked for or not
    /// (`poll(2)`: "these bits are output only"). `epoll` does the same by
    /// forcing the two into every stored mask.
    pub fn revents(status: &PollStatus, events: Self) -> Self {
        Self::ready(status) & (events | Self::ERR | Self::HUP)
    }
}

/// file seek type
#[derive(Debug)]
pub enum SeekFrom {
    /// seek from start point
    Start(u64),
    /// seek from end
    End(i64),
    /// seek from current
    Current(i64),
}

/// file inner mut data struct
#[derive(Clone)]
struct FileInner {
    /// content offset on read/write
    offset: u64,
    /// file open options
    flags: OpenFlags,
    /// file INode
    inode: Arc<dyn INode>,
    /// The copy of a file written out when it is read that this open file
    /// reads, and where the last read of it ended: `seq_file`'s `buf` and
    /// `read_pos` (see [`File::seq_read`]).
    seq: Option<(Vec<u8>, u64)>,
    /// The inode said it is no such file, so no read asks it again.
    not_seq: bool,
    /// The listing a read of this directory started from (see `dirlist`).
    listing: Option<Arc<dirlist::Listing>>,
}

/// file implement struct
pub struct File {
    /// object base
    base: KObjectBase,
    /// file path
    path: String,
    /// file inner mut data. Held while its inode is asked something, and a
    /// filesystem on a disk served from userspace parks the caller until
    /// the driver answers: a lock that the park takes along, and that a
    /// second user of this open file waits for giving the CPU away
    /// (`super::yielding`).
    inner: YieldingRwLock<FileInner>,
    /// The turn of a `write(2)` to a file served from userspace, which is
    /// made with `inner` let go (see [`File::write`]): what keeps two
    /// writers of this open file from taking the same offset, as Linux's
    /// `f_pos_lock` does.
    served_write: TurnGate,
    /// Where its `inotify` events go (see [`FileWatch`]).
    watch: lock::Mutex<Option<FileWatch>>,
    /// The Landlock accesses it was opened with: what `ftruncate` and a
    /// device `ioctl` are judged by, whoever makes them
    /// (`landlock_file_security::allowed_access`). All of them for a file
    /// opened outside any domain.
    landlock_allowed: core::sync::atomic::AtomicU32,
    /// Who opened it and which layer refused `TRUNCATE` or `IOCTL_DEV`,
    /// for the log of a later refusal (`landlock_file_security::deny_masks`
    /// and the opener's credentials).
    landlock_denied: lock::Mutex<Option<Arc<crate::landlock::fs::OptionalDenied>>>,
}

impl_kobject!(File);

/// What [`File::served_write_turn`] holds for a `write(2)`: the open file's
/// turn, and an appending writer's turn at the file itself.
pub struct WriteTurn<'a>(
    #[allow(dead_code)] TurnGuard<'a>,
    #[allow(dead_code)] Option<TurnGuard<'static>>,
);

impl Drop for File {
    /// The last close of this open file description: the `flock(2)` locks
    /// it holds go with it (see `fs::flock`), which is what lets a process
    /// that took `LOCK_EX` and then exited, or just closed the fd, stop
    /// holding the file.
    fn drop(&mut self) {
        self.watch_closed();
        crate::fs::flock::release_owner(self as *const File as usize);
        crate::fs::record_lock::release_description(self as *const File as usize);
        super::served::closed(&*self.inner.get_mut().inode);
    }
}

/// Demand-paging source for a file-backed `mmap` (see [`get_vmo`]).
///
/// Reads one page from the backing inode the first time that page is touched,
/// so a large mapping (e.g. `libLLVM.so`) is paged in lazily instead of being
/// read into memory in full at map time.
///
/// [`get_vmo`]: File::get_vmo
struct FileFrameFiller {
    inode: Arc<dyn INode>,
    /// File offset that VMO offset 0 maps to.
    file_offset: usize,
    /// Upper bound on the readable bytes from `file_offset` (the mapping
    /// length for a private snapshot; unbounded for the page cache). The
    /// readable length itself is the inode's CURRENT size, read at fill time:
    /// a length frozen at creation left every page a file gained afterwards
    /// (ftruncate, write past EOF) reading as zero forever.
    max_len: usize,
    /// It holds a served file, whose bytes then stay on the server while
    /// it lives even when the file is removed (see `served::holds`).
    held: bool,
}

impl FileFrameFiller {
    fn new(inode: Arc<dyn INode>, file_offset: usize, max_len: usize) -> Self {
        let held = super::served::held(&*inode);
        FileFrameFiller {
            inode,
            file_offset,
            max_len,
            held,
        }
    }
}

impl Drop for FileFrameFiller {
    fn drop(&mut self) {
        if self.held {
            super::served::released(&*self.inode);
        }
    }
}

/// Per-inode file-VMO registry — the PAGE CACHE. Entry: `(cache VMO, weak
/// inode handle for pruning, ever_shared)`.
///
/// One VMO per inode serves BOTH mapping flavours: `MAP_SHARED` maps it
/// directly (stores propagate between processes), and `MAP_PRIVATE` creates a
/// borrower over it (`VmObject::new_paged_borrowing`) so clean pages are the
/// cache's frames and only dirtied pages are copied. `ever_shared` records
/// whether a MAP_SHARED mapping was ever handed out: only then can the cache's
/// pages differ from the file, so only then is eviction-time writeback needed
/// -- without the flag every library file would be rewritten with identical
/// bytes when its last user exits.
type SharedVmoMap = alloc::collections::BTreeMap<(usize, usize), SharedVmoEntry>;
type SharedVmoEntry = (Arc<VmObject>, alloc::sync::Weak<dyn INode>, bool);

#[path = "page_cache_reclaim.rs"]
pub(super) mod page_cache_reclaim;

/// Registry key for a file: `(filesystem identity, inode number)`.
///
/// The old key -- the inode ARC's data pointer -- deduplicated nothing across
/// `open()`s: the VFS builds a fresh `Arc<dyn INode>` per lookup, so eight
/// processes opening the same library produced eight distinct "shared" caches
/// (measured: 16 PagedSource VMOs / 512 MiB for 8 readers of one 32 MiB file).
/// It only ever worked when the SAME fd was inherited or SCM_RIGHTS-passed,
/// which is why wl_shm masked it. Files whose filesystem reports inode 0 fall
/// back to the Arc pointer: no cross-open dedup, but never a false merge.
///
/// Only a regular file can have a page cache, so `fs()` is asked of regular
/// files only. Every `read(2)`/`write(2)` consults the cache registry through
/// this key, and the inode behind a tty, a pipe, a socket or `/dev/null` may
/// not have a file system at all: the vendored default returns the `no_fs`
/// placeholder (recognised here), but `rcore-fs-devfs` overrides `fs()` with
/// `unimplemented!()` -- the `write(2)` to `/dev/null` that halted the
/// desktop. Anything that is not a regular file keys by its Arc pointer and
/// is never asked.
/// Whether `inode` is a file of `/proc` or `/sys`: text made when it is
/// read, with no pages to map. `mmap` of one is `ENODEV`, as on Linux.
///
/// It used to be given a page cache like a file on a disk, and that cache
/// then stood between every later `read(2)` of the file and its text: the
/// size of such a file is 0, so the page was zeros, and the cache's key
/// ([`cache_key`]) is made of the address of a file system object that
/// `/proc` and `/sys` make anew on each call, which the next file's lands
/// on. One `mmap` by anybody, and `/proc/meminfo` read as NULs for all.
fn made_when_read(inode: &Arc<dyn INode>) -> bool {
    match inode.metadata() {
        Ok(md) if md.inode != 0 && md.type_ == FileType::File => {
            let fs = inode.fs();
            !rcore_fs::vfs::is_no_fs(&fs)
                && matches!(
                    fs.info().ftype,
                    rcore_fs::vfs::PROC_SUPER_MAGIC | rcore_fs::vfs::SYSFS_MAGIC
                )
        }
        _ => false,
    }
}

fn cache_key(inode: &Arc<dyn INode>) -> (usize, usize) {
    cache_key_from(&**inode, inode.metadata().ok().as_ref())
}

/// [`cache_key`], from metadata already asked for.
/// By reference, so `read_as_vmo` finds the same cache: the pointer key is
/// the inode's address, which is what `Arc::as_ptr` gives.
fn cache_key_from(inode: &dyn INode, md: Option<&Metadata>) -> (usize, usize) {
    let by_pointer = (inode as *const dyn INode as *const () as usize, usize::MAX);
    match md {
        Some(md) if md.inode != 0 && md.type_ == FileType::File => {
            let fs = inode.fs();
            if rcore_fs::vfs::is_no_fs(&fs) {
                by_pointer
            } else {
                (Arc::as_ptr(&fs) as *const () as usize, md.inode)
            }
        }
        _ => by_pointer,
    }
}

lazy_static::lazy_static! {
    /// Per-inode shared VMOs for `MAP_SHARED` file mappings, keyed by the
    /// inode's Arc data pointer. Every mapper of the same file gets the SAME
    /// VmObject, so stores by one process are visible to all others — the
    /// wl_shm contract. Without this each mmap produced an independent
    /// demand-paged snapshot: foot rendered its terminal into its own copy
    /// while labwc composited an all-zeros copy — every client window and the
    /// lunarbg background showed pure black.
    ///
    /// The VMO is held with a STRONG ref, anchored to the *inode's* lifetime
    /// (a Weak<INode> alongside it), NOT to any one mapping's. This is what
    /// makes the wl_keyboard keymap work: wlroots writes the keymap into a
    /// memfd via mmap(MAP_SHARED)+memcpy and then *munmaps and closes the write
    /// fd* before sending the read fd — with a Weak VMO the shared pages would
    /// be freed on that munmap, so the client's later read (and the MAP_PRIVATE
    /// COW off this VMO) would see zeros and foot would SIGSEGV on the empty
    /// keymap. There is no MAP_SHARED->inode writeback path (msync is a no-op),
    /// so the shared VMO *is* the file's storage for as long as an fd keeps the
    /// inode alive. An idle `MAP_SHARED` entry whose last fd has closed is
    /// pruned on the next access. A private file cache — a library, an
    /// executable — is not: the next process that maps the same file reuses
    /// the pages already read, and the reclaim worker drops them only when
    /// memory is short. Dropping them here made every program start re-read
    /// every shared object from disk.
    ///
    /// LOCKING RULE: this is a ticket spinlock, held with interrupts off and
    /// not re-entrant. Under it, do refcount reads, pointer compares and map
    /// surgery -- nothing else. No filesystem call, no VMO creation or resize,
    /// and no VMO drop: see `take_prunable`.
    static ref SHARED_FILE_VMOS: lock::Mutex<writeback::Registry> =
        lock::Mutex::new(writeback::Registry::new());
}

/// Serializes every test that drives the shared-VMO registry, in this module
/// and in the page-cache reclaimer's.
///
/// They share ONE registry, and their assertions are about global state:
/// `writes_under_lock` counts "somebody held the registry lock", which in a
/// parallel run is as easily a neighbour test as the code under test, and a
/// `take_prunable` from one test evicts the entry another one just registered.
/// Between them they failed about one parallel run in three, always naming
/// whichever test lost the race rather than anything that was broken.
#[cfg(test)]
pub(crate) static REGISTRY_TEST_LOCK: lock::Mutex<()> = lock::Mutex::new(());

/// A store through a `MAP_SHARED` mapping of `inode`: in its page cache, not
/// the inode. Hands back the mapping and the registry lock (no pruning).
#[cfg(test)]
pub(crate) fn store_through_mapping(
    inode: &Arc<dyn INode>,
    offset: usize,
    bytes: &[u8],
) -> (Arc<VmObject>, lock::MutexGuard<'static, ()>) {
    let guard = REGISTRY_TEST_LOCK.lock();
    let size = inode.metadata().unwrap().size;
    let vmo = inode_cache_vmo(inode, "mapped", size, 0, size, true)
        .expect("the cache vmo should have been created");
    vmo.write(offset, bytes)
        .expect("storing through the mapping failed");
    (vmo, guard)
}

/// Entry count and committed bytes held by the MAP_SHARED file-VMO registry.
///
/// These VMOs are held with a STRONG ref and are NOT attributable to any
/// process: once every mapper has exited, the pages stay committed for as long
/// as the backing inode is alive. If a filesystem caches its inodes, "alive"
/// means forever, and this registry becomes a one-way memory sink. This is the
/// number that turns "physical RAM is exhausted and no process accounts for it"
/// into a specific answer, so `/proc/memhogs` reports it next to the per-process
/// totals.
pub fn shared_file_vmo_stats() -> (usize, u64) {
    let registry = SHARED_FILE_VMOS.lock();
    let mut bytes = 0u64;
    for (vmo, _, _) in registry.values() {
        let pages = vmo.len() / PAGE_SIZE;
        bytes += (vmo.committed_pages_in_range(0, pages) * PAGE_SIZE) as u64;
    }
    (registry.len(), bytes)
}

/// Reference-count histogram of the registry, for `/proc/memhogs`.
///
/// Returns `(entries, sole_vmo_holder, inode_refs_min, inode_refs_max)`:
/// how many entries exist, how many have the registry as the ONLY holder of
/// their VMO (i.e. nothing maps them any more), and the range of strong
/// references on their inodes.
///
/// These two counts decide what a correct eviction rule can look like. The
/// documented rule -- "pruned once the last fd closes" -- is unimplementable as
/// written, because the registry's own entry keeps the inode alive:
///
///   registry --Arc--> VmObject --Arc--> FileFrameFiller --Arc--> INode
///
/// so `inode_weak.strong_count()` can never reach zero while the entry exists.
/// What matters is how much of the count that cycle accounts for.
pub fn shared_file_vmo_refs() -> (usize, usize, usize, usize) {
    let registry = SHARED_FILE_VMOS.lock();
    let mut sole = 0;
    let mut lo = usize::MAX;
    let mut hi = 0;
    for (vmo, inode_weak, _) in registry.values() {
        if Arc::strong_count(vmo) == 1 {
            sole += 1;
        }
        let n = inode_weak.strong_count();
        lo = lo.min(n);
        hi = hi.max(n);
    }
    (
        registry.len(),
        sole,
        if lo == usize::MAX { 0 } else { lo },
        hi,
    )
}

/// The registry key of `inode`'s page cache, which `md` describes: for
/// [`may_be_shared`].
pub(crate) fn exec_cache_key(inode: &dyn INode, md: &Metadata) -> (usize, usize) {
    cache_key_from(inode, Some(md))
}

/// Whether the page cache under `key` may have been handed out `MAP_SHARED`
/// while it lives: then a store through a mapping can change its bytes with
/// no `write(2)`. `false` is certain.
pub(crate) fn may_be_shared(key: (usize, usize)) -> bool {
    writeback::maybe_shared(key)
}

/// The page cache of the regular file `inode`, for `execve` to run from as
/// Linux does: pages are read when the program first touches them, and are
/// the same frames every `mmap` and `read(2)` of the file see. `None` when the
/// file has no page cache to give (`/proc`, `/sys`).
pub(crate) fn exec_cache_vmo(
    inode: &Arc<dyn INode>,
    path: &str,
    size: usize,
) -> Option<Arc<VmObject>> {
    if made_when_read(inode) {
        return None;
    }
    inode_cache_vmo(inode, path, size, 0, size, false)
}

/// Evict registry entries that nothing can reach any more.
///
/// The rule this used to implement -- "drop entries whose backing inode has
/// been freed (all fds closed)" -- was unimplementable as written, because the
/// entry itself keeps the inode alive:
///
///   registry --Arc--> VmObject --Arc--> FileFrameFiller --Arc--> INode
///
/// `inode_weak.strong_count()` therefore never reached 0 and NOTHING was ever
/// pruned. Measured in QEMU: six `mmap(MAP_SHARED)` + munmap + close + unlink
/// cycles over an 8 MiB file left six entries holding 48 MiB, with no mapper
/// left and inode strong refs `1..1` -- that single reference being the cycle's
/// own. Thirty cycles held 240 MiB. Physical use tracked it exactly, and the
/// pages belong to no process, so nothing in per-process accounting showed
/// them. This is what exhausted RAM in the XFCE session (X11 MIT-SHM, Wayland
/// shm pools and font caches all map shared): `frame_alloc FAILED: 2561 MiB
/// used / 2561 MiB managed`, about two minutes in.
///
/// The cycle contributes exactly ONE strong inode reference, which is what
/// makes a correct rule expressible:
///
///   keep while  `Arc::strong_count(vmo) > 1`      something still maps it
///          or   `inode_weak.strong_count() > 1`   some fd is still open
///
/// Both halves matter. The second is what makes the wl_keyboard keymap work --
/// a writer that mmaps, writes, munmaps and closes its fd while the reader's fd
/// is already open keeps the entry, which is the case the strong ref was added
/// for in the first place.
///
/// Get-or-create the per-inode page-cache VMO, covering at least
/// `offset + len` bytes (grown to the file size). `mark_shared` records that a
/// MAP_SHARED mapping was handed out, which is what arms eviction-time
/// writeback. Returns `None` when an existing cache is too short for the
/// requested window (file grew after creation) -- the caller falls back to a
/// private snapshot exactly as before.
fn inode_cache_vmo(
    inode: &Arc<dyn INode>,
    path: &str,
    file_size: usize,
    offset: usize,
    len: usize,
    mark_shared: bool,
) -> Option<Arc<VmObject>> {
    // Every arm below adds `offset + len`, and `offset` is a byte offset that
    // came from userspace via `mmap`. Unchecked, the addition is a kernel panic
    // in debug and a wrap in release -- and a wrap is worse than the panic here,
    // because it makes the "does the cache cover this window?" test below answer
    // yes for a window the cache does not cover at all. The syscall layer
    // (`validate_mmap_offset`) rejects such an offset now, but `get_vmo_shared`
    // is a trait method, so the arithmetic defends itself too.
    let end = offset.checked_add(len)?;
    let key = cache_key(inode);

    // Pass 1: find a usable cache and collect what is prunable. Everything in
    // this block is a pointer compare or a refcount read -- see
    // `take_prunable` for why nothing heavier may happen under this lock.
    let (hit, evicted) = {
        let mut registry = SHARED_FILE_VMOS.lock();
        let evicted = take_prunable(&registry);
        let hit = registry.get_mut(&key).map(|(vmo, inode_weak, _)| {
            // Point the weak handle at the LATEST opener's Arc: the one
            // captured at creation dies with its fd even while other opens
            // keep the file busy, and eviction-time writeback needs a live
            // inode to write to.
            *inode_weak = Arc::downgrade(inode);
            vmo.clone()
        });
        if mark_shared {
            registry.mark_shared(key);
        }
        (hit, evicted)
    };
    finish_eviction(evicted);

    if let Some(vmo) = hit {
        // The file grew since the cache was made: grow the cache, so the new
        // window shares the very same pages as every earlier mapper and
        // `read(2)`. The old fallback (a private snapshot) was what made a
        // mapping of a grown memfd read zeros for its head.
        return grow_cache_vmo(&vmo, end).then_some(vmo);
    }

    // Miss. Build the cache VMO with NO lock held: `new_paged_cache` allocates,
    // and the registry lock runs with interrupts off.
    let vmo_len = file_size.max(end);
    let source: Arc<dyn zircon_object::vm::FrameFiller> =
        Arc::new(FileFrameFiller::new(inode.clone(), 0, usize::MAX));
    let vmo = VmObject::new_paged_cache(pages(vmo_len), source);
    vmo.set_name(path);

    // Pass 2: publish it, unless another CPU created one for this inode while
    // we were building ours. Whoever loses hands their VMO back as `loser` and
    // drops it below, outside the lock -- freeing its frames goes through the
    // heap, and that is exactly the dealloc the deadlock report caught a
    // registry holder sitting in.
    let (winner, loser) = {
        let mut registry = SHARED_FILE_VMOS.lock();
        let won = match registry.get_mut(&key) {
            Some((cached, inode_weak, _)) => {
                *inode_weak = Arc::downgrade(inode);
                (cached.clone(), Some(vmo))
            }
            None => {
                registry.insert(key, (vmo.clone(), Arc::downgrade(inode), false));
                writeback::note_made();
                (vmo, None)
            }
        };
        if mark_shared {
            registry.mark_shared(key);
        }
        won
    };
    let made = loser.is_none();
    drop(loser);
    if made {
        page_cache_reclaim::made();
    }

    grow_cache_vmo(&winner, end).then_some(winner)
}

/// Make `vmo` cover at least `end` bytes, growing only.
///
/// Called with no registry lock held, so two CPUs can be here at once for the
/// same VMO: the one that wants less can shrink the object under the one that
/// wants more (`set_len` sets an exact length). Re-reading after the resize is
/// what makes that benign -- the loser simply asks again. Bounded, because a
/// caller that keeps losing is being raced by `cache_truncate`, and then the
/// honest answer is "this cache does not cover your window" and the caller
/// falls back to a private snapshot.
fn grow_cache_vmo(vmo: &VmObject, end: usize) -> bool {
    for _ in 0..8 {
        if vmo.len() >= end {
            return true;
        }
        if vmo.set_len(end).is_err() {
            return false;
        }
    }
    vmo.len() >= end
}

/// The page cache of `inode`, if one exists. Never creates one.
pub(super) fn cache_vmo_of(inode: &Arc<dyn INode>) -> Option<Arc<VmObject>> {
    cache_vmo_of_ref(&**inode)
}

/// [`cache_vmo_of`], for a reader that holds the inode only by reference.
fn cache_vmo_of_ref(inode: &dyn INode) -> Option<Arc<VmObject>> {
    // The key first, with no lock held: it asks the inode for its
    // metadata, which on a network filesystem (or a served one) is a
    // question to somebody else that gives the CPU away while it waits.
    // Asked inside the lock, the next task to look a cache up spun on a
    // lock whose holder was waiting for a reply: the kernel stopped at the
    // second write of a `cp` onto an NFS mount.
    let key = cache_key_from(inode, inode.metadata().ok().as_ref());
    SHARED_FILE_VMOS
        .lock()
        .get(&key)
        .map(|(vmo, _, _)| vmo.clone())
}

/// `read(2)`/`pread(2)` on a file with a live page cache: bytes already
/// faulted into the cache -- and possibly written through a `MAP_SHARED`
/// mapping -- must be what the read returns. `buf` holds what the inode gave
/// for `[offset, offset + buf.len())`; every page the cache has committed
/// overrides it. Uncommitted pages are the inode's, so they are left alone.
///
/// Without this, mmap and read were two copies of the file: a store through
/// a mapping was invisible to `pread` until the cache was evicted
/// (`firefox-probe`: "pread() sees stores made through a mapping").
///
/// `execve` reads the image through here too (`read_as_vmo` and the
/// loader's preflight): a linker that writes its output through a
/// `MAP_SHARED` mapping (`lld` does by default) leaves the program in the
/// page cache, and the inode alone still held the zeros of the `ftruncate`,
/// so the exec answered ENOEXEC and the shell ran the binary as a script.
/// A read of `inode` that sees what a `read(2)` of it would: the inode, and
/// over it the stores a `MAP_SHARED` mapping left in the page cache. What a
/// loop device reads its backing file with (`fs::loopdev`).
pub(crate) fn backing_read(
    inode: &Arc<dyn INode>,
    offset: usize,
    buf: &mut [u8],
) -> Result<usize, FsError> {
    let n = inode.read_at(offset, buf)?;
    cache_overlay_read(&**inode, offset, &mut buf[..n]);
    Ok(n)
}

/// The write of a `pwrite(2)` to `inode`, page cache copy included, with no
/// open file around it: what a loop device writes its backing file with.
pub(crate) fn backing_write(
    inode: &Arc<dyn INode>,
    offset: usize,
    buf: &[u8],
) -> Result<usize, FsError> {
    writeback::write_mirrored(inode, offset, buf, |buf| inode.write_at_dense(offset, buf))
}

pub(crate) fn cache_overlay_read(inode: &dyn INode, offset: usize, buf: &mut [u8]) {
    if buf.is_empty() {
        return;
    }
    // Only a cache handed out `MAP_SHARED` can hold bytes the inode does
    // not: the common read, of a file never mapped so, takes no lock.
    let key = cache_key_from(inode, inode.metadata().ok().as_ref());
    if !writeback::maybe_shared(key) {
        return;
    }
    let Some(vmo) = SHARED_FILE_VMOS.lock().get(&key).map(|e| e.0.clone()) else {
        return;
    };
    let end = offset + buf.len();
    let last = (end - 1) / PAGE_SIZE;
    for page in offset / PAGE_SIZE..=last {
        if page * PAGE_SIZE >= vmo.len() || vmo.committed_paddr(page).is_none() {
            continue;
        }
        let s = (page * PAGE_SIZE).max(offset);
        let e = ((page + 1) * PAGE_SIZE).min(end);
        let _ = vmo.read(s, &mut buf[s - offset..e - offset]);
    }
}

/// `read(2)`/`pread(2)` of a file that a process serves
/// ([`served`](super::served)): from the file's page cache, the same one
/// its mappings use, so that bytes read once are not asked for again. `None`
/// for any other file, and for one whose cache does not cover the read.
///
/// The pages the cache lacks are read here, a server's window at a time,
/// and handed to it ([`supply`](zircon_object::vm::VMObjectTrait::supply)):
/// the cache's own fill runs with its lock held and turns a read that
/// failed into zeros, which a mapping has to live with and `read` does not.
fn served_read(
    inode: &Arc<dyn INode>,
    path: &str,
    offset: usize,
    buf: &mut [u8],
) -> Option<LxResult<usize>> {
    use super::served::wire::DATA_AREA;
    if !super::served::is_file(&**inode) {
        return None;
    }
    let size = match inode.metadata() {
        Ok(meta) => meta.size,
        Err(e) => return Some(Err(e.into())),
    };
    if buf.is_empty() || offset >= size {
        return Some(Ok(0));
    }
    let len = buf.len().min(size - offset);
    let vmo = inode_cache_vmo(inode, path, size, offset, len, false)?;
    let end = offset + len;
    let mut window = offset / DATA_AREA * DATA_AREA;
    let mut fetched = Vec::new();
    while window < end {
        // The pages of this window the read touches: if the cache has
        // them, the rest of the window is not this read's to fetch.
        let asked =
            window.max(offset) / PAGE_SIZE..(window + DATA_AREA).min(end).div_ceil(PAGE_SIZE);
        if asked.clone().any(|p| vmo.committed_paddr(p).is_none()) {
            // The whole window, or what the file has of it: whole pages,
            // zeros past the end of the file.
            let pages = window / PAGE_SIZE..(window + DATA_AREA).min(size).div_ceil(PAGE_SIZE);
            let token = super::served::read_token(&**inode);
            fetched.clear();
            fetched.resize(pages.len() * PAGE_SIZE, 0);
            let want = fetched.len().min(size - window);
            let mut done = 0;
            while done < want {
                match inode.read_at(window + done, &mut fetched[done..want]) {
                    // The file is shorter than its directory says: not
                    // zeros to keep as its bytes.
                    Ok(0) => return Some(Err(LxError::EIO)),
                    Ok(n) => done += n,
                    Err(e) => return Some(Err(e.into())),
                }
            }
            // Not kept when a write went by meanwhile: what was fetched
            // may be from before it. The read below then takes those pages
            // through the cache's own fill.
            if let Some(token) = token {
                super::served::if_unchanged(&**inode, token, || vmo.supply(pages.start, &fetched));
            }
        }
        window += DATA_AREA;
    }
    Some(
        vmo.read(offset, &mut buf[..len])
            .map(|()| len)
            .map_err(|_| LxError::EIO),
    )
}

/// The queues reads of a disk filesystem wait in, one per filesystem (by its
/// address; two that land on the same slot only share a queue).
static DISK_READ_GATES: [TurnGate; 8] = [const { TurnGate::new() }; 8];

/// The same for EclipseFS, whose readers share its lock (see
/// [`disk_read_slots`]), apart so that its gates are only ever asked with
/// that many slots.
static ECLIPSEFS_READ_GATES: [TurnGate; 8] = [const { TurnGate::new() }; 8];

/// The queue a read of `inode` waits in, when it is a file of a disk
/// filesystem.
///
/// btrfs, EclipseFS and FAT serve a read under one lock for the whole
/// filesystem, an interrupts-off spinlock held across the polled device
/// command. Another thread reading the same filesystem meanwhile spins for
/// that lock with interrupts off, so with as many readers as CPUs no CPU runs
/// anything else: no timer, no input, no compositor. ollama's engine loads a
/// model that way, one reader per CPU (`g.SetLimit(runtime.GOMAXPROCS(0))`
/// in `ml/backend/ggml/ggml.go`), and qwen3 froze the machine for the whole
/// load. Under QEMU with four CPUs, four threads reading one file on btrfs
/// kept a 10 ms sleep waiting 5.2 s; one thread, 52 ms at worst. A read that
/// waits here is a parked task instead, and the other CPUs stay free.
pub(super) fn disk_read_gate(inode: &Arc<dyn INode>) -> Option<&'static TurnGate> {
    let gates = if super::eclipsefs_mount::owns(&**inode) {
        &ECLIPSEFS_READ_GATES
    } else if super::btrfs_mount::owns(&**inode) {
        &DISK_READ_GATES
    } else {
        return None;
    };
    let fs = Arc::as_ptr(&inode.fs()) as *const () as usize;
    Some(&gates[(fs >> 4) % gates.len()])
}

/// How many reads of `inode`'s filesystem go through its gate at once.
///
/// EclipseFS reads hold its lock shared (`EclipseFS::read_shared`), so they
/// run side by side: one per CPU but one, which keeps a CPU free of them for
/// the timer and everything else. The others serve reads under an exclusive
/// lock, where a second reader through would only spin.
pub(super) fn disk_read_slots(inode: &Arc<dyn INode>) -> usize {
    if super::eclipsefs_mount::owns(&**inode) {
        kernel_hal::online_cpu_count().saturating_sub(1).max(1)
    } else {
        1
    }
}

/// Wait for the turn to read `inode` (see [`disk_read_gate`]); a file that
/// needs none gets `None` at once.
async fn disk_read_turn(inode: &Arc<dyn INode>) -> Option<TurnGuard<'static>> {
    match disk_read_gate(inode) {
        Some(gate) => Some(gate.turn_of(disk_read_slots(inode)).await),
        None => None,
    }
}

/// `write(2)`/`pwrite(2)` on a file with a live page cache: the bytes went to
/// the inode; copy them into every cache page that is already committed, so
/// mappings that faulted those pages see the write. Pages not yet committed
/// fill from the inode on their first fault and need nothing.
pub(crate) fn cache_overlay_write(inode: &Arc<dyn INode>, offset: usize, buf: &[u8]) {
    if buf.is_empty() {
        return;
    }
    // One question to the inode for both caches: on a network filesystem it
    // is a round trip.
    let md = inode.metadata().ok();
    forget_exec_image(md.as_ref());
    let key = cache_key_from(&**inode, md.as_ref());
    let Some(vmo) = SHARED_FILE_VMOS
        .lock()
        .get(&key)
        .map(|(vmo, _, _)| vmo.clone())
    else {
        return;
    };
    // Apart from a writeback of the file (see `writeback`).
    let _held = writeback::lock(key);
    writeback::copy_into(&vmo, offset, buf);
}

/// `[offset, offset + len)` of the file changed underneath the page cache
/// (a reflink, a punched hole, a deduplicated range): load every committed
/// page there again from the inode, so mappings and `read(2)` see what the
/// file now holds. Uncommitted pages fill from the inode anyway.
pub(crate) fn cache_reload(inode: &Arc<dyn INode>, offset: usize, len: usize) {
    if len == 0 {
        return;
    }
    forget_exec_image(inode.metadata().ok().as_ref());
    let Some(vmo) = cache_vmo_of(inode) else {
        return;
    };
    // Same as `cache_overlay_write`: a page being read meanwhile is read again.
    vmo.note_source_change();
    let end = offset.saturating_add(len).min(vmo.len());
    let mut page = alloc::vec![0u8; PAGE_SIZE];
    let mut at = offset / PAGE_SIZE * PAGE_SIZE;
    while at < end {
        if vmo.committed_paddr(at / PAGE_SIZE).is_some() {
            page.fill(0);
            let mut done = 0;
            while done < PAGE_SIZE {
                match inode.read_at(at + done, &mut page[done..]) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => done += n,
                }
            }
            let _ = vmo.write(at, &page);
        }
        at += PAGE_SIZE;
    }
}

/// Before the filesystem reads `[offset, offset + len)` of the file on its
/// own (to share its blocks with another file, or compare them): write back
/// every committed page there that differs from the inode, which only a
/// store through a `MAP_SHARED` mapping can have made. Pages that match
/// are left alone, so an unchanged page does not lose its sharing.
pub(crate) fn cache_flush(inode: &Arc<dyn INode>, offset: usize, len: usize) {
    if len == 0 {
        return;
    }
    let Some(vmo) = cache_vmo_of(inode) else {
        return;
    };
    let size = match inode.metadata() {
        Ok(m) => m.size,
        Err(_) => return,
    };
    let end = offset.saturating_add(len).min(vmo.len()).min(size);
    let mut cached = alloc::vec![0u8; PAGE_SIZE];
    let mut on_disk = alloc::vec![0u8; PAGE_SIZE];
    let mut at = offset / PAGE_SIZE * PAGE_SIZE;
    while at < end {
        if vmo.committed_paddr(at / PAGE_SIZE).is_some() {
            let n = PAGE_SIZE.min(size - at);
            on_disk[..n].fill(0);
            let mut done = 0;
            while done < n {
                match inode.read_at(at + done, &mut on_disk[done..n]) {
                    Ok(0) | Err(_) => break,
                    Ok(k) => done += k,
                }
            }
            if vmo.read(at, &mut cached[..n]).is_ok() && cached[..n] != on_disk[..n] {
                let _ = inode.write_at(at, &cached[..n]);
            }
        }
        at += PAGE_SIZE;
    }
}

/// The file was resized to `new_len` (ftruncate, O_TRUNC, truncate): drop
/// every cached page past the new end, and zero the tail of the last kept
/// page, exactly as the inode does. Otherwise the cache kept serving the old
/// bytes to mappings, and -- worse -- eviction-time writeback copied them
/// back over a file that had been rewritten in the meantime
/// (`firefox-probe`: "O_TRUNC rewrite of a once-mapped file survives").
pub fn cache_truncate(inode: &Arc<dyn INode>, new_len: usize) {
    forget_exec_image(inode.metadata().ok().as_ref());
    if let Some(vmo) = cache_vmo_of(inode) {
        truncate_cache_vmo(&vmo, new_len);
    }
}

/// [`cache_truncate`] of a cache already found.
fn truncate_cache_vmo(vmo: &VmObject, new_len: usize) {
    // A fault past the new end is `SIGBUS` from now on.
    vmo.note_eof(new_len);
    let keep = new_len.div_ceil(PAGE_SIZE) * PAGE_SIZE;
    // A file made longer is cached as long, as by a write past its end.
    grow_cache_vmo(vmo, keep);
    if keep < vmo.len() {
        let _ = vmo.decommit(keep, vmo.len() - keep);
    }
    let tail = keep - new_len;
    if tail > 0 && vmo.committed_paddr(new_len / PAGE_SIZE).is_some() {
        let zeros = [0u8; PAGE_SIZE];
        let _ = vmo.write(new_len, &zeros[..tail]);
    }
}

/// The file is removed, on a filesystem where its number is no other
/// file's afterwards: its page cache goes, and its place in the registry
/// with it. A cache that stayed would be memory nothing reads, and one more
/// entry for every `mmap` to walk past (`take_prunable`), for each file
/// ever removed. Whoever still maps the cache keeps it, on their own.
pub(crate) fn cache_forget(inode: &Arc<dyn INode>) {
    let key = cache_key(inode);
    let forgotten = SHARED_FILE_VMOS.lock().take(&key);
    // Dropped here, with the lock down: its frames go back through the
    // heap.
    drop(forgotten);
}

/// Entries picked for eviction: each one's key and a clone of its VMO.
///
/// They are still IN the registry. [`finish_eviction`] writes their dirty
/// pages back while they stay there, and only then takes them out.
type EvictedVmos = alloc::vec::Vec<((usize, usize), Arc<VmObject>)>;

/// The last name of `inode` is gone: if nothing maps its page cache or
/// holds it open any more, the cache goes now, and the file's room with it, as Linux frees an unlinked file at its last
/// close. It used to wait for the next `mmap` anywhere to prune it, so a
/// 256 MiB file removed after its mapping still filled a 512 MiB tmpfs
/// for the `posix_fallocate` that came next (xfstests generic/354).
pub fn release_removed_cache(inode: Arc<dyn INode>) {
    let key = cache_key(&inode);
    drop(inode);
    // Nothing maps the cache and no descriptor or name reaches the file:
    // nobody can read either again, so the pages need no writeback, and a
    // private cache (the last `mmap` was `MAP_PRIVATE`, so `take_prunable`
    // never picks it) goes too.
    let taken = {
        let mut registry = SHARED_FILE_VMOS.lock();
        match registry.get(&key) {
            Some((vmo, inode_weak, _))
                if Arc::strong_count(vmo) <= 1 && inode_weak.strong_count() <= 1 =>
            {
                registry.take(&key)
            }
            _ => None,
        }
    };
    // Dropped with the lock down: the inode's own drop frees its blocks.
    drop(taken);
}

/// Pick unreachable `MAP_SHARED` entries for eviction, without touching them
/// further: each comes back as its key and a clone of its VMO, and stays in
/// the registry until [`finish_eviction`] has written it back.
///
/// A private file cache that nothing maps any more stays. It is the page
/// cache: the next `exec` of a program that uses the same libraries faults
/// those pages out of RAM instead of reading them off the disk again. The
/// reclaim worker ([`page_cache_reclaim`]) is what gives the frames back,
/// and only when memory is short. Pruning them on this path — which runs on
/// every `mmap` — is what made opening a program take seconds.
///
/// An idle `MAP_SHARED` entry is different. Once nothing maps it and no fd
/// remains, a memfd or an unlinked shm pool can never be opened again, and a
/// still-linked one has to be written back before its frames go. Both are
/// this function's. `ever_shared` is the distinction, and it is a flag in
/// the entry, so the decision stays a refcount compare: this lock is a
/// ticket spinlock held with interrupts off.
///
/// Called under the registry lock. That is why this does nothing but compare
/// refcounts and clone: the version that pruned in place called
/// `writeback_shared_vmo` -- `inode.write_at`, a whole filesystem write, plus
/// the page faults `vmo.read` triggers back into `inode.read_at` -- from
/// inside the critical section, and dropped the evicted VMOs (and all their
/// frames) there too. That is the KERNEL STOP Moebius photographed: the holder
/// of this lock parked in `GlobalAlloc::dealloc` while every other CPU spun on
/// `cache_vmo_of`. It is also a genuine AB-BA, because a filesystem write
/// takes inode locks that `read(2)`/`write(2)` already hold when they come the
/// other way round through `cache_overlay_read` / `cache_overlay_write`.
///
/// The returned vector is the only allocation left here, and only when there
/// IS something to evict: an empty `collect` does not allocate.
///
/// Only the shared entries are walked (`Registry::shared_keys`): walking
/// every library's private cache on every `mmap`, `exec` and served read
/// to find the few shared ones was most of what this cost.
fn take_prunable(registry: &writeback::Registry) -> EvictedVmos {
    registry
        .shared_keys()
        .filter_map(|key| Some((key, registry.get(key)?)))
        .filter(|(_, (vmo, inode_weak, ever_shared))| {
            // The cycle contributes exactly ONE strong reference to each, so
            // an entry is live while something still maps the VMO or some fd
            // is still open. Both halves matter -- see `inode_cache_vmo`.
            // Private caches fail the `ever_shared` test and stay.
            *ever_shared && Arc::strong_count(vmo) <= 1 && inode_weak.strong_count() <= 1
        })
        .filter(|(key, _)| !writeback::backing_off(**key))
        .map(|(key, (vmo, _, _))| (*key, vmo.clone()))
        .collect()
}

/// One entry [`finish_eviction`] is writing back: its key, its VMO, its
/// file, whether it had been shared out, and whether its pages reached the
/// file (`None`: no writeback was tried, `Some(false)`: it failed).
type InWriteback = (
    (usize, usize),
    Arc<VmObject>,
    alloc::sync::Weak<dyn INode>,
    bool,
    Option<bool>,
);

/// What [`finish_eviction`] does with one picked entry once its pages are
/// written back.
enum AfterWriteback {
    /// Nobody mapped it or shared it again: out of the registry.
    Remove,
    /// It was shared out again, or mapped: it stays, and if its dirty pages
    /// had nowhere to go, it is marked shared again so that nothing drops
    /// them as clean.
    Keep { reshare: bool },
    /// The entry is gone or is another VMO now: nothing to do.
    Gone,
}

/// Write back, then take out of the registry, the entries `picked` names.
/// Returns the keys that came out. MUST be called with the registry lock
/// down.
///
/// The order is the point. Each entry stays registered while its dirty
/// pages go to the file, so everybody who looks the file up in the
/// meantime -- `read(2)` through `cache_overlay_read`, the next `mmap`, an
/// `execve` -- still finds the cache and its bytes. The version that took
/// the entry out FIRST and wrote it back after left a window in which the
/// file read as whatever the inode held: on a served filesystem a writeback
/// is one round trip per page, a freshly linked 5 MiB proc-macro `.so` is
/// some 1300 of them, and the `rustc` that opened it in that window read
/// the zeros of the linker's `ftruncate` for every page not yet written --
/// the section table at the end first among them ("no `.rustc` section",
/// E0786, compiling vstd inside Eclipse on real hardware). Worse, the cache
/// it built from those zeros stayed, because the writeback writes the
/// inode, not the new cache.
///
/// 1. Under the lock: each entry still held by the registry and our clone
///    alone has its `ever_shared` cleared, so a new `MAP_SHARED` handout
///    while the writeback runs shows up as the flag set again.
/// 2. With the lock down: the pages of each entry that was shared go to its
///    file, when it still has one with a name.
/// 3. Under the lock: an entry nobody mapped or shared again in between comes
///    out. One that was shared again keeps its flag and its pages, for a
///    later pass; one whose pages had nowhere to go (a memfd that is still
///    mapped) gets its flag back.
fn finish_eviction(picked: EvictedVmos) -> alloc::vec::Vec<(usize, usize)> {
    if picked.is_empty() {
        return alloc::vec::Vec::new();
    }
    // Every vector this needs is sized up front, so nothing allocates under
    // the lock, and every clone that may be the last reference is dropped
    // after it: freeing frames goes through the heap.
    let mut work: alloc::vec::Vec<InWriteback> = alloc::vec::Vec::with_capacity(picked.len());
    let mut skipped: alloc::vec::Vec<Arc<VmObject>> = alloc::vec::Vec::with_capacity(picked.len());
    {
        let mut registry = SHARED_FILE_VMOS.lock();
        for (key, vmo) in picked {
            if !page_cache_reclaim::still_unmapped(&registry, &key, &vmo) {
                skipped.push(vmo);
                continue;
            }
            if let Some((_, inode_weak, ever_shared)) = registry.get_mut(&key) {
                let was_shared = *ever_shared;
                *ever_shared = false;
                work.push((key, vmo, inode_weak.clone(), was_shared, None));
            }
        }
    }
    drop(skipped);

    for (key, vmo, inode_weak, was_shared, wrote) in work.iter_mut() {
        // Writeback is only for durable (still-linked) files so a later open
        // sees MAP_SHARED writes.
        //
        // memfd / unlinked shm (`nlinks == 0`) dies with the inode --
        // densifying into ramfs first doubles residency (VMO frames still held
        // + one heap 4KiB block per page) and was the desktop-start OOM
        // (`4096B x ~99000`, leaktrace -> `PagedBytes::write_at`).
        if *was_shared {
            if let Some(inode) = inode_weak.upgrade() {
                let nlinks = inode.metadata().map(|m| m.nlinks).unwrap_or(0);
                if nlinks > 0 {
                    let ok = writeback::writeback_shared_vmo(
                        *key,
                        vmo,
                        &inode,
                        writeback::WriteBack::Changed,
                    )
                    .is_ok();
                    writeback::note_eviction_writeback(*key, ok);
                    *wrote = Some(ok);
                }
            }
        }
    }

    let mut removed = alloc::vec::Vec::with_capacity(work.len());
    let mut taken = alloc::vec::Vec::with_capacity(work.len());
    {
        let mut registry = SHARED_FILE_VMOS.lock();
        for (key, vmo, _, was_shared, wrote) in work.iter() {
            let next = match registry.get(key) {
                // A writeback that failed (EIO, ENOSPC) keeps the entry: its
                // pages are the only copy of those stores. It used to be
                // removed all the same.
                Some((cached, _, ever_shared)) if Arc::ptr_eq(cached, vmo) => {
                    if page_cache_reclaim::still_unmapped(&registry, key, vmo)
                        && !*ever_shared
                        && *wrote != Some(false)
                    {
                        AfterWriteback::Remove
                    } else {
                        AfterWriteback::Keep {
                            reshare: *was_shared && *wrote != Some(true),
                        }
                    }
                }
                _ => AfterWriteback::Gone,
            };
            match next {
                AfterWriteback::Remove => {
                    if let Some(entry) = registry.take(key) {
                        taken.push(entry);
                        removed.push(*key);
                    }
                }
                AfterWriteback::Keep { reshare: true } => registry.mark_shared(*key),
                AfterWriteback::Keep { reshare: false } | AfterWriteback::Gone => {}
            }
        }
    }
    // Our clones first, so that `taken` holds the last references and
    // dropping it is what frees the frames -- lock-free.
    drop(work);
    drop(taken);
    for key in &removed {
        writeback::forget_backoff(*key);
    }
    removed
}

/// The bytes of the file `md` describes changed (a write, a truncate, a
/// writeback, a range swapped underneath): an executable image cached from
/// the old ones is not this file any more.
///
/// The executable cache is keyed by `(dev, ino, size, mtime)`, and a write
/// of the same length followed by `utimensat` putting the `mtime` back left
/// all four as they were, so the next `execve` ran the bytes the file used
/// to hold.
fn forget_exec_image(md: Option<&Metadata>) {
    super::exec_content::changed(md);
    if let Some(md) = md.filter(|md| md.type_ == FileType::File) {
        super::forget_cached_exec_image(md.dev, md.inode);
    }
}

impl zircon_object::vm::FrameFiller for FileFrameFiller {
    fn source_len(&self) -> usize {
        let size = self.inode.metadata().map(|m| m.size).unwrap_or(0);
        size.saturating_sub(self.file_offset).min(self.max_len)
    }

    /// A file mapping is `SIGBUS` past the file's end. Not past the window
    /// (`max_len`): that is the end of the object, not of the file.
    fn eof(&self) -> Option<usize> {
        let size = self.inode.metadata().ok()?.size;
        Some(size.saturating_sub(self.file_offset))
    }

    fn fill_page(&self, offset: usize, buf: &mut [u8]) {
        self.fill_range(offset, buf);
    }

    /// One `read_at` for the whole range (the inode reads as much as it can
    /// per call; the loop only covers a short read). This is the read a page
    /// fault's 16-page window costs now: one filesystem walk and one block
    /// cache lookup, instead of one per page.
    fn fill_range(&self, offset: usize, buf: &mut [u8]) {
        let source_len = self.source_len();
        if offset >= source_len {
            return;
        }
        let want = (source_len - offset).min(buf.len());
        let file_pos = self.file_offset + offset;
        let mut done = 0;
        while done < want {
            match self.inode.read_at(file_pos + done, &mut buf[done..want]) {
                Ok(0) => break,
                Ok(n) => done += n,
                // A read error mid-mapping leaves the rest zero-filled; the
                // faulting access proceeds rather than wedging the kernel.
                Err(_) => break,
            }
        }
    }
}

// NOTE: the former `VmoFrameFiller` (a MAP_PRIVATE copy sourced from a live
// MAP_SHARED VMO — the wl_keyboard keymap coherence path) is gone: private
// mappings now BORROW from the same per-inode cache VMO the shared mappings
// write into, so they read those writes directly instead of copying them.

impl FileInner {
    /// write to file
    fn write(&mut self, buf: &[u8]) -> LxResult<usize> {
        if self.flags.is_append() {
            // The size and the write under the file's append lock: another
            // open file of it appending meanwhile would write at the same end.
            let inode = self.inode.clone();
            return append::locked(&*inode, |size| {
                let offset = size.ok_or(LxError::EIO)?;
                let len = self.write_at(offset, buf)?;
                self.offset = offset + len as u64;
                Ok(len)
            });
        }
        let offset = self.offset;
        let len = self.write_at(offset, buf)?;
        self.offset = offset + len as u64;
        Ok(len)
    }

    /// write to file at given offset, as far as the caller's `RLIMIT_FSIZE`
    /// lets it (see `fsize`)
    fn write_at(&mut self, offset: u64, buf: &[u8]) -> LxResult<usize> {
        self.write_at_limited(offset, buf, true)
    }

    fn write_at_limited(&mut self, offset: u64, buf: &[u8], limited: bool) -> LxResult<usize> {
        write_to_inode(&self.inode, self.flags, offset, buf, limited)
    }
}

/// The write of `buf` at `offset` into `inode`, opened with `flags`: what
/// every write(2)/pwrite(2)/writev(2) of a [`File`] comes down to, with
/// `RLIMIT_FSIZE` (`limited`), the memfd seals and `/dev/dsp` seen to. It
/// takes no lock of the open file, so a write that waits (a file served from
/// userspace, see [`File::write`]) can be made with that lock let go.
fn write_to_inode(
    inode: &Arc<dyn INode>,
    flags: OpenFlags,
    offset: u64,
    buf: &[u8],
    limited: bool,
) -> LxResult<usize> {
    if !flags.writable() {
        return Err(LxError::EBADF);
    }
    let buf = if limited {
        &buf[..fsize::fsize_room(inode, offset, buf.len())?]
    } else {
        buf
    };
    // A memfd sealed against writes refuses them here, at the one
    // chokepoint every write(2)/pwrite(2)/writev(2) passes through
    // (fcntl(2), F_SEAL_WRITE / F_SEAL_FUTURE_WRITE).
    if !crate::fs::memfd_write_allowed(inode) {
        return Err(LxError::EPERM);
    }
    // And one sealed against growing refuses a write past its end
    // (`shmem_write_begin`), which used to grow it.
    if !buf.is_empty() && !crate::fs::memfd_grow_allowed(inode, offset + buf.len() as u64) {
        return Err(LxError::EPERM);
    }
    // `/dev/dsp`: the OSS write needs the fd's O_NONBLOCK, which the
    // `INode::write_at` contract cannot carry (the same reason the ALSA
    // PCM ioctl is routed with its flags in `File::ioctl`).
    use super::devfs::DspDev;
    if let Some(dsp) = inode.downcast_ref::<DspDev>() {
        return dsp
            .write_pcm(buf, flags.non_block())
            .map_err(|e| fs_grow_error(inode, e));
    }
    // `file_remove_privs`, before the data goes in.
    if !buf.is_empty() {
        setid::remove_privs_on_write(inode);
    }
    // The write and its copy into the page cache, apart from a writeback.
    writeback::write_mirrored(inode, offset as usize, buf, |buf| {
        inode.write_at_dense(offset as usize, buf)
    })
    .map_err(|e| fs_grow_error(inode, e))
}

/// Errno for a failed write/resize. A regular file that cannot grow is
/// ENOSPC, as on Linux. The blanket `FsError -> LxError` table says ENOMEM,
/// which is right for the device nodes that reuse `NoDeviceSpace` for a
/// failed buffer allocation (DRM CREATE_DUMB) but wrong for a file: a writer
/// told "out of memory" backs off and retries, one told "no space left on
/// device" stops. Shared by write(2)/pwrite(2), ftruncate(2) and truncate(2).
pub fn fs_grow_error(inode: &Arc<dyn INode>, e: FsError) -> LxError {
    match e {
        FsError::NoDeviceSpace
            if matches!(inode.metadata().map(|m| m.type_), Ok(FileType::File)) =>
        {
            LxError::ENOSPC
        }
        e => e.into(),
    }
}

/// How many distinct paths an ENOSPC report is spent on. One slot per path,
/// so a writer retrying the same file does not use up the budget of the
/// others; the whole table has to stay inside one cache line, because both
/// scans below run on the write path with the filesystem locks held.
const ENOSPC_SLOTS: usize = 8;

/// The FNV-1a 64-bit offset basis.
const ENOSPC_FNV_BASIS: u64 = 0xcbf2_9ce4_8422_2325;

/// The FNV-1a 64-bit prime. It has to be **odd**: multiplying mod 2^64 by an
/// even number is not injective, so two paths that had reached different
/// states could merge from there on and share one slot, and only the first of
/// the two would ever be named.
const ENOSPC_FNV_PRIME: u64 = 0x0100_0000_01b3;

/// FNV-1a of the path with the low bit forced on.
///
/// **Zero is the free marker of the slot table**, so a key may never be zero:
/// a path whose hash came out zero would read as already present in every
/// free slot, and the one file that filled the disk would be the one file
/// never named. The low bit is what guarantees that for every path, whatever
/// its hash.
fn enospc_key(path: &str) -> u64 {
    path.bytes().fold(ENOSPC_FNV_BASIS, |h, b| {
        (h ^ b as u64).wrapping_mul(ENOSPC_FNV_PRIME)
    }) | 1
}

/// Claim a slot for `key`; true only the first time that key is seen.
///
/// False for a retry of a path already in the table, and false once the table
/// is full, which is what bounds the console flood.
fn claim_enospc_slot(seen: &[AtomicU64], key: u64) -> bool {
    seen.iter().all(|s| s.load(Ordering::Relaxed) != key)
        && seen.iter().any(|s| {
            s.compare_exchange(0, key, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        })
}

/// Say which file filled the disk. The root image is an SFS sized with ~40%
/// headroom over its payload, so when it fills the interesting fact is WHAT
/// filled it -- a runaway log, a browser cache, a leak in the allocator -- and
/// nothing else in the log answers that. Printed for the first few distinct
/// paths only; a writer that keeps retrying would otherwise flood the console.
fn report_enospc(path: &str, offset: u64, len: usize, size: Option<u64>) {
    static SEEN: [AtomicU64; ENOSPC_SLOTS] = [const { AtomicU64::new(0) }; ENOSPC_SLOTS];
    if claim_enospc_slot(&SEEN, enospc_key(path)) {
        error!(
            "[enospc] write of {} bytes at offset {:#x} to {} refused: no space left on device              (file is {} bytes now)",
            len,
            offset,
            path,
            size.map_or_else(|| String::from("?"), |s| alloc::format!("{s}")),
        );
    }
}

impl File {
    /// `FIONREAD` of a regular file as Linux writes it: `i_size - f_pos`,
    /// which is negative once the position is past the end. `None` for
    /// anything else.
    pub fn regular_bytes_left(&self) -> Option<i64> {
        let inner = self.inner.read();
        if inner.inode.downcast_ref::<super::pipe::Pipe>().is_some() {
            return None;
        }
        let metadata = inner.inode.metadata().ok()?;
        (metadata.type_ == FileType::File)
            .then(|| (metadata.size as i64).wrapping_sub(inner.offset as i64))
    }

    /// `FIOQSIZE`: the bytes a directory, a regular file or a symlink
    /// occupies; `None`, which is `ENOTTY`, for anything else.
    ///
    /// `do_vfs_ioctl` (fs/ioctl.c) answers it with `inode_get_bytes()`,
    /// which is `i_blocks * 512 + i_bytes` -- the space the quota code
    /// charges, not `i_size`. It used to be the size, which a ten-byte file
    /// on tmpfs (4096 on Linux) or a sparse one (less than its size) does
    /// not answer. `Metadata::blocks` is `st_blocks`, in 512-byte units, and
    /// there is no `i_bytes` remainder below it here.
    pub fn quantity_size(&self) -> Option<i64> {
        let inner = self.inner.read();
        if inner.inode.downcast_ref::<super::pipe::Pipe>().is_some() {
            return None;
        }
        let metadata = inner.inode.metadata().ok()?;
        matches!(
            metadata.type_,
            FileType::File | FileType::Dir | FileType::SymLink
        )
        .then_some((metadata.blocks as i64).saturating_mul(512))
    }

    /// create a file struct
    pub fn new(inode: Arc<dyn INode>, flags: OpenFlags, path: String) -> Arc<Self> {
        super::served::opened(&*inode);
        Arc::new(File {
            base: KObjectBase::new(),
            path,
            inner: YieldingRwLock::new(FileInner {
                offset: 0,
                flags,
                inode,
                seq: None,
                not_seq: false,
                listing: None,
            }),
            served_write: TurnGate::new(),
            watch: lock::Mutex::new(None),
            landlock_allowed: core::sync::atomic::AtomicU32::new(u32::MAX),
            landlock_denied: lock::Mutex::new(None),
        })
    }

    /// The Landlock accesses it was opened with.
    pub fn landlock_allowed(&self) -> u32 {
        self.landlock_allowed
            .load(core::sync::atomic::Ordering::Relaxed)
    }

    /// Record the Landlock accesses it was opened with.
    pub fn set_landlock_allowed(&self, allowed: u32) {
        self.landlock_allowed
            .store(allowed, core::sync::atomic::Ordering::Relaxed);
    }

    /// Record what Landlock answered its open with.
    pub fn set_landlock_grant(&self, grant: &crate::landlock::fs::OpenGrant) {
        self.set_landlock_allowed(grant.allowed);
        *self.landlock_denied.lock() = grant.denied.clone();
    }

    /// `hook_file_truncate` / `hook_file_ioctl`: whether `access`
    /// (`TRUNCATE` or `IOCTL_DEV`) was allowed when it was opened; a
    /// refusal is logged against the opener's domain. `ioctl` is the
    /// request, for an `IOCTL_DEV` refusal.
    pub fn landlock_optional(&self, access: u32, ioctl: Option<u32>) -> bool {
        if self.landlock_allowed() & access != 0 {
            return true;
        }
        if let Some(d) = self.landlock_denied.lock().clone() {
            d.log(access, &self.path(), ioctl);
        }
        false
    }

    /// Returns the file path.
    pub fn path(&self) -> &String {
        &self.path
    }

    /// True for a `pipe2` pipe or a FIFO node — not seekable / not
    /// `pread`/`pwrite`-able (`ESPIPE`).
    fn is_pipe_or_fifo(&self) -> bool {
        let inner = self.inner.read();
        inner.inode.downcast_ref::<super::pipe::Pipe>().is_some()
            || matches!(
                inner.inode.metadata(),
                Ok(m) if m.type_ == FileType::NamedPipe
            )
    }

    /// seek from given type and offset
    pub fn seek(&self, pos: SeekFrom) -> LxResult<u64> {
        // Pipes and FIFOs are not seekable (`ESPIPE`); `fallocate` already
        // refuses them the same way. Without this, `lseek(pipe_fd, 0, SEEK_SET)`
        // "succeeds" and advances a phantom offset that nothing else uses.
        // A terminal is the same: `tty_fops` has `.llseek = no_llseek`, so
        // Linux answers `ESPIPE` to every seek on a tty or a pty end. bash and
        // coreutils ask `lseek(0, 0, SEEK_CUR)` to learn whether stdin can be
        // re-read from an offset, and a terminal answering 0 said it could.
        if self.is_pipe_or_fifo() || self.is_terminal() {
            return Err(LxError::ESPIPE);
        }
        if super::seeks_to_zero(&*self.inner.read().inode) {
            self.inner.write().offset = 0;
            return Ok(0);
        }
        // A file written out when it is read has no end to seek from
        // (`seq_lseek`). Asked with no lock held: writing out
        // `/proc/self/fdinfo/N` of this very descriptor reads its flags.
        if let SeekFrom::End(_) = pos {
            let inode = self.inner.read().inode.clone();
            if inode.seq_text().is_some() || super::procfs::is_pid_mem(&*inode) {
                return Err(LxError::EINVAL);
            }
        }
        let mut inner = self.inner.write();
        // Compute the new offset with checked arithmetic and reject results
        // that would be negative; otherwise a negative relative seek would wrap
        // to a huge `u64` and let later reads/writes use an out-of-range offset.
        let new_offset: i64 = match pos {
            SeekFrom::Start(offset) => offset as i64,
            SeekFrom::End(offset) => (inner.inode.metadata()?.size as i64)
                .checked_add(offset)
                .ok_or(LxError::EINVAL)?,
            SeekFrom::Current(offset) => (inner.offset as i64)
                .checked_add(offset)
                .ok_or(LxError::EINVAL)?,
        };
        if new_offset < 0 {
            return Err(LxError::EINVAL);
        }
        inner.offset = new_offset as u64;
        Ok(inner.offset)
    }

    /// resize the file
    pub fn set_len(&self, len: u64) -> LxResult {
        // Resized with no lock held: a file served from userspace waits for
        // its server, see `write`.
        let (flags, inode) = {
            let inner = self.inner.read();
            (inner.flags, inner.inode.clone())
        };
        if !flags.writable() {
            return Err(LxError::EBADF);
        }
        resize_cached(&inode, len as usize).map_err(|e| fs_grow_error(&inode, e))
    }

    /// Whether nobody holds this open file's lock: what a fake server in
    /// the tests asks while it answers.
    #[cfg(test)]
    pub(crate) fn lock_is_free(&self) -> bool {
        self.inner.try_write().is_some()
    }

    /// The turn [`write`](FileLike::write) of a file served from userspace
    /// needs, taken asleep for the whole `write(2)`: its offset is read and
    /// set again with the lock let go, and a second writer of this open file
    /// between the two would write at the same place. `None` for every
    /// other file, whose write holds the lock throughout.
    ///
    /// An `O_APPEND` writer also takes the file's append turn, which keeps
    /// the writers of its OTHER open files from reading the same size (see
    /// `append`).
    pub async fn served_write_turn(&self) -> Option<WriteTurn<'_>> {
        let (served, append, inode) = {
            let inner = self.inner.read();
            (
                super::served::is_file(&*inner.inode),
                inner.flags.is_append(),
                inner.inode.clone(),
            )
        };
        if !served {
            return None;
        }
        let own = self.served_write.turn().await;
        let append = match append {
            true => append::turn(&*inode).await,
            false => None,
        };
        Some(WriteTurn(own, append))
    }

    /// Sync all data and metadata
    pub fn sync_all(&self) -> LxResult {
        // With the lock let go: a served filesystem waits for its server,
        // see `write`.
        let inode = self.inner.read().inode.clone();
        // The stores made through `MAP_SHARED` mappings first: they are in
        // the page cache only.
        writeback::flush_inode(&inode)?;
        inode.sync_all()?;
        Ok(())
    }

    /// Sync data (not include metadata)
    pub fn sync_data(&self) -> LxResult {
        let inode = self.inner.read().inode.clone();
        writeback::flush_inode(&inode)?;
        inode.sync_data()?;
        Ok(())
    }

    /// Write `buf` at `offset` past the caller's `RLIMIT_FSIZE`: for what
    /// the kernel writes that is not a write, `fallocate`'s zeroing, which
    /// Linux checks against the limit only when it grows the file (and then
    /// before it writes anything).
    pub fn fill_at(&self, offset: u64, buf: &[u8]) -> LxResult<usize> {
        self.inner.write().write_at_limited(offset, buf, false)
    }

    /// get metadata of file
    /// fstat
    pub fn metadata(&self) -> LxResult<Metadata> {
        // Asked with the file's lock let go: a filesystem on a disk served
        // from userspace may park the caller until its driver answers.
        let inode = self.inner.read().inode.clone();
        Ok(inode.metadata()?)
    }

    /// lookup the file following the link
    pub fn lookup_follow(&self, path: &str, max_follow: usize) -> LxResult<Arc<dyn INode>> {
        // With the lock let go: a served directory may ask its server.
        let inode = self.inner.read().inode.clone();
        Ok(inode.lookup_follow(path, max_follow)?)
    }

    /// get the name of dir entry
    pub fn read_entry(&self) -> LxResult<String> {
        Ok(self.read_entry_with_metadata()?.1)
    }

    /// A read of a file written out when it is read ([`INode::seq_text`]),
    /// as `seq_read` does one: from the copy the last read left when it
    /// starts where that one ended (`kept` says there is one), else from a
    /// new copy, which the next read goes on from; `advance` moves the file
    /// position, as `read` does and `pread` does not. `None` for any other
    /// file, which the open file then remembers: asking cost every other
    /// `read` some 70 instructions.
    ///
    /// Each `read` wrote the whole file out again. A read in pieces, as
    /// stdio's is with a buffer of `st_blksize` (1024 in `/proc`), could mix
    /// two states of the process and paid for the whole file at each piece.
    /// The copy is written out with no lock held, for the reason
    /// [`Self::seek`] gives.
    fn seq_read(
        &self,
        inode: &Arc<dyn INode>,
        kept: bool,
        offset: u64,
        buf: &mut [u8],
        advance: bool,
    ) -> Option<LxResult<usize>> {
        let copy = match kept {
            true => self.inner.write().seq.take(),
            false => None,
        };
        let text = match copy {
            Some((text, end)) if end == offset => text,
            _ => match inode.seq_text() {
                Some(Ok(text)) => text,
                Some(Err(e)) => return Some(Err(e.into())),
                None => {
                    self.inner.write().not_seq = true;
                    return None;
                }
            },
        };
        let from = text.len().min(offset as usize);
        let len = (text.len() - from).min(buf.len());
        buf[..len].copy_from_slice(&text[from..from + len]);
        let mut inner = self.inner.write();
        inner.seq = Some((text, offset + len as u64));
        if advance {
            inner.offset += len as u64;
        }
        Some(Ok(len))
    }

    /// Hand back the entry [`read_entry_with_metadata`](Self::read_entry_with_metadata)
    /// just returned, so the next read yields it again.
    ///
    /// `getdents64` reads an entry before it knows whether the record fits
    /// in what is left of the caller's buffer, and the one that did not fit
    /// used to be gone for good: consumed from the directory position, never
    /// written out, absent from every later call. A listing that took more
    /// than one buffer lost one name per buffer.
    pub fn unread_entry(&self) {
        let mut inner = self.inner.write();
        inner.offset = inner.offset.saturating_sub(1);
    }

    /// The directory position after the entry
    /// [`read_entry_with_metadata`](Self::read_entry_with_metadata) just
    /// returned: what `lseek(fd, pos, SEEK_SET)` takes to resume right after
    /// it, and therefore what `getdents64` has to report as that entry's
    /// `d_off`.
    ///
    /// It was reported as 0 for every entry. glibc's `telldir` is the `d_off`
    /// of the last entry `readdir` handed out, and `seekdir` is an `lseek` to
    /// it, so `seekdir(dir, telldir(dir))`, the way a program marks a place
    /// in a listing and comes back to it, rewound to the start instead.
    pub fn dir_position(&self) -> u64 {
        self.inner.read().offset
    }

    /// The next directory entry: its name, and what `getdents` tells of it
    /// (`inode` and `type_` of the metadata; the rest is not filled in).
    pub fn read_entry_with_metadata(&self) -> LxResult<(Metadata, String)> {
        // A served directory is read by places, which stay where they are
        // while its entries are removed; and with no lock held, because its
        // listing may be the server's to give (see `write`).
        let (flags, inode, offset) = {
            let inner = self.inner.read();
            (inner.flags, inner.inode.clone(), inner.offset as usize)
        };
        if !flags.readable() {
            return Err(LxError::EBADF);
        }
        let by_place = super::served::entry_at(&*inode, offset)
            .or_else(|| super::procfs::root_entry_at(&*inode, offset));
        if let Some(entry) = by_place {
            let (meta, name, next) = entry?;
            self.inner.write().offset = next as u64;
            return Ok((meta, name));
        }
        // Every other directory is read from a copy of its listing taken
        // when the read starts at 0 (see `dirlist`), with no lock held: the
        // filesystem may have to read the disk for it.
        let kept = match offset {
            0 => None,
            _ => self.inner.read().listing.clone(),
        };
        let listing = match kept {
            Some(listing) => listing,
            None => {
                let listing = Arc::new(dirlist::Listing::take(&*inode)?);
                self.inner.write().listing = Some(listing.clone());
                listing
            }
        };
        let mut inner = self.inner.write();
        let pos = inner.offset as usize;
        let entry = listing.at(pos);
        match entry {
            Ok(_) => inner.offset += 1,
            // The filesystem failed there: the next read asks it again.
            Err(_) if listing.failed_at(pos) => inner.listing = None,
            Err(_) => {}
        }
        entry
    }

    /// get INode of this file
    pub fn inode(&self) -> Arc<dyn INode> {
        self.inner.read().inode.clone()
    }

    /// `pwritev2(RWF_ATOMIC)`: all of `buf` at `offset` or nothing, on a
    /// filesystem that can (EclipseFS); `EOPNOTSUPP` on the others. A write
    /// that `RLIMIT_FSIZE` would cut short is `EFBIG` instead.
    pub fn write_atomic_at(&self, offset: u64, buf: &[u8]) -> LxResult<usize> {
        let inner = self.inner.write();
        if !inner.flags.writable() {
            return Err(LxError::EBADF);
        }
        if fsize::fsize_room(&inner.inode, offset, buf.len())? < buf.len() {
            return Err(LxError::EFBIG);
        }
        // No program run from this file is appraised once while it changes.
        let _writing = super::exec_content::writing(inner.inode.metadata().ok().as_ref());
        let n =
            super::eclipsefs_ioctl::eclipsefs_write_atomic(&inner.inode, &self.path, offset, buf)
                .ok_or(LxError::EOPNOTSUPP)??;
        cache_overlay_write(&inner.inode, offset as usize, &buf[..n]);
        Ok(n)
    }
}

impl File {
    /// `pwrite` on the node of a disk that answers asynchronously (one
    /// served by a process), the task asleep until the answer: `None` for
    /// everything else, which is written with
    /// [`write_at`](FileLike::write_at).
    ///
    /// What makes the difference is who is waiting. The process that
    /// writes to such a disk is often a filesystem server with a client's
    /// request open, and the client waits for it giving its CPU away turn
    /// by turn: a server that waited for its disk the same way was a wait
    /// inside a wait, and each of those sets a fresh executor up.
    pub async fn write_at_asleep(&self, offset: u64, buf: &[u8]) -> Option<LxResult<usize>> {
        let (flags, inode) = {
            let inner = self.inner.read();
            (inner.flags, inner.inode.clone())
        };
        let dev = inode.downcast_ref::<super::devfs::BlockDev>()?;
        // Whole sectors in one transfer; anything else (a GPT header, an odd
        // `dd bs`) as the read-modify-write, asleep all the same: the
        // synchronous `write_at` waits with this file's lock held.
        let written = if let Some(write) = dev.write_at_async(offset as usize, buf) {
            if !flags.writable() {
                return Some(Err(LxError::EBADF));
            }
            write.await
        } else {
            let write = dev.write_at_partial_async(offset as usize, buf)?;
            if !flags.writable() {
                return Some(Err(LxError::EBADF));
            }
            write.await
        };
        let written = written.map_err(LxError::from);
        if let Ok(n) = written {
            // As after `write_at`: the mappings of the node see the write.
            cache_overlay_write(&inode, offset as usize, &buf[..n]);
        }
        Some(written)
    }

    /// Whether this is the node of a disk (`/dev/nvme0n1`, a partition of
    /// one): what `write(2)` asks once, before it tries
    /// [`write_asleep`](Self::write_asleep) on every chunk.
    pub fn is_block_dev(&self) -> bool {
        self.inner
            .read()
            .inode
            .downcast_ref::<super::devfs::BlockDev>()
            .is_some()
    }

    /// `write` on the node of a disk served by a process, at the file's
    /// offset, asleep as [`write_at_asleep`](Self::write_at_asleep) is:
    /// `None` for everything else, which is written with
    /// [`write`](FileLike::write).
    ///
    /// `write` itself waits for the disk with the file's lock held, which
    /// is the hazard `block_serve` warns about. The offset is read, the
    /// lock let go for the wait, and the offset set after it, as Linux
    /// leaves a disk's (no `FMODE_ATOMIC_POS` but on files and
    /// directories). `O_APPEND` keeps the synchronous path.
    pub async fn write_asleep(&self, buf: &[u8]) -> Option<LxResult<usize>> {
        let (append, offset) = {
            let inner = self.inner.read();
            (inner.flags.is_append(), inner.offset)
        };
        if append {
            return None;
        }
        let written = self.write_at_asleep(offset, buf).await?;
        if let Ok(n) = written {
            self.inner.write().offset = offset + n as u64;
        }
        Some(written)
    }

    /// `fsync` on such a node, on the same terms.
    pub async fn sync_asleep(&self) -> Option<LxResult<()>> {
        let inode = self.inner.read().inode.clone();
        let dev = inode.downcast_ref::<super::devfs::BlockDev>()?;
        let sync = dev.sync_async()?;
        Some(sync.await.map_err(LxError::from))
    }
}

#[async_trait]
impl FileLike for File {
    fn flags(&self) -> OpenFlags {
        self.inner.read().flags
    }

    fn urgent(&self) -> bool {
        let inode = self.inner.read().inode.clone();
        inode
            .downcast_ref::<super::pty::PtyMaster>()
            .is_some_and(|m| m.packet_status_pending())
    }

    /// A regular file or a directory has no `poll` operation on any disk
    /// filesystem, so `epoll_ctl` on one is `EPERM`. procfs and sysfs are
    /// the exception Linux itself makes: `sysfs_notify` and `mounts_poll`
    /// give their nodes a real poll, so those stay pollable here. Every
    /// other kind of node (a device, a FIFO, a socket) polls.
    fn can_epoll(&self) -> bool {
        let type_ = match self.inner.read().inode.metadata() {
            Ok(m) => m.type_,
            Err(_) => return true,
        };
        if type_ != FileType::File && type_ != FileType::Dir {
            return true;
        }
        self.path.starts_with("/proc/") || self.path.starts_with("/sys/")
    }

    fn set_flags(&self, f: OpenFlags) -> LxResult {
        self.inner.write().flags.take_settable(f);
        Ok(())
    }

    fn metadata(&self) -> LxResult<Metadata> {
        // `fstat`: see `flush_before_stat`.
        let inode = self.inner.read().inode.clone();
        writeback::flush_before_stat(&inode);
        File::metadata(self)
    }

    /// The path it was opened by, with ` (deleted)` once no name is left
    /// for it (`d_path` of an unlinked dentry): a file unlinked while it is
    /// open, and a memfd, which no directory holds.
    fn link_name(&self) -> String {
        let inode = self.inner.read().inode.clone();
        match inode.metadata() {
            Ok(m) if m.nlinks == 0 => alloc::format!("{} (deleted)", self.path),
            _ => self.path.clone(),
        }
    }

    fn seek(&self, pos: SeekFrom) -> LxResult<u64> {
        // Delegate to the inherent offset-tracking seek (UFCS avoids recursing
        // into this trait method).
        File::seek(self, pos)
    }

    async fn read(&self, buf: &mut [u8]) -> LxResult<usize> {
        let (offset, flags, inode, kept, not_seq) = {
            let inner = self.inner.read();
            (
                inner.offset,
                inner.flags,
                inner.inode.clone(),
                inner.seq.is_some(),
                inner.not_seq,
            )
        };

        if !flags.readable() {
            return Err(LxError::EBADF);
        }
        if !not_seq {
            if let Some(len) = self.seq_read(&inode, kept, offset, buf, true) {
                return len;
            }
        }
        if let Some(read) = served_read(&inode, &self.path, offset as usize, buf) {
            let len = read?;
            self.inner.write().offset += len as u64;
            return Ok(len);
        }

        // A disk served by a process, as in `read_at`: the task sleeps on
        // the answer. A synchronous wait here would be a wait inside the
        // syscall's own, which costs a whole executor made and torn down
        // per read.
        if let Some(dev) = inode.downcast_ref::<super::devfs::BlockDev>() {
            if let Some(read) = dev.read_at_async(offset as usize, buf) {
                let len = read.await?;
                self.inner.write().offset += len as u64;
                return Ok(len);
            }
        }

        let atime = atime::read_atime(&inode, &self.path, flags);
        let len = if !flags.non_block() {
            // block
            loop {
                let read = {
                    let _turn = disk_read_turn(&inode).await;
                    inode.read_at_atime(offset as usize, buf, atime)
                };
                match read {
                    Ok(read_len) => break read_len,
                    Err(FsError::Again) => {
                        // DRM card fd: park on the shared eventbus directly.
                        // Going through INode::async_poll Box::pin's another
                        // async loop on top of this already-boxed File::read
                        // future — deep enough under page-flip storms to
                        // contribute to coroutine stack overflow at labwc start.
                        use super::devfs::DrmDev;
                        if let Some(drmdev) = inode.downcast_ref::<DrmDev>() {
                            let bus = drmdev.file_state().eventbus();
                            crate::sync::wait_for_event(bus, crate::sync::Event::READABLE).await?;
                        } else {
                            // Interruptible: the pipe's own future waits on a
                            // bus only a writer or a close ever fires, so a
                            // blocking `read` took no signal at all. See
                            // `process::interruptible`.
                            crate::process::interruptible(inode.async_poll()).await??;
                        }
                    }
                    Err(err) => return Err(err.into()),
                }
            }
        } else {
            let _turn = disk_read_turn(&inode).await;
            inode.read_at_atime(offset as usize, buf, atime)?
        };
        cache_overlay_read(&*inode, offset as usize, &mut buf[..len]);

        let mut inner = self.inner.write();
        inner.offset += len as u64;
        Ok(len)
    }

    fn write(&self, buf: &[u8]) -> LxResult<usize> {
        let mut inner = self.inner.write();
        // A `/proc` setting is stored with the file's lock let go: it
        // ignores the offset, and its store may read a disk served from
        // userspace (`/proc/switch_root` reads the installed root's
        // superblock). A wait for that disk with a kernel lock held can hang
        // the CPU its driver needs.
        if inner
            .inode
            .downcast_ref::<super::procfs::ProcSysWritableINode>()
            .is_some()
        {
            if !inner.flags.writable() {
                return Err(LxError::EBADF);
            }
            let inode = inner.inode.clone();
            drop(inner);
            let n = inode.write_at(0, buf)?;
            let mut inner = self.inner.write();
            inner.offset += n as u64;
            return Ok(n);
        }
        // A file served from userspace is written with the lock let go. The
        // server answers while this CPU gives itself to other tasks turn by
        // turn (`SyncWait`), and one of them writing to this same open file
        // (the `make -j4` whose jobs all have one `t.out` as stdout) spun on
        // the lock under the very wait that held it: the CPU never got back
        // to the holder. Two writers' offsets are kept apart by
        // `served_write_turn` instead, which `write(2)` takes asleep.
        if super::served::is_file(&*inner.inode) {
            let (flags, inode) = (inner.flags, inner.inode.clone());
            let offset = if flags.is_append() {
                inode
                    .metadata()
                    .map(|m| m.size as u64)
                    .unwrap_or(inner.offset)
            } else {
                inner.offset
            };
            drop(inner);
            let r = write_to_inode(&inode, flags, offset, buf, true);
            match r {
                Ok(n) => self.inner.write().offset = offset + n as u64,
                Err(LxError::ENOSPC) => {
                    let size = inode.metadata().ok().map(|m| m.size as u64);
                    report_enospc(&self.path, offset, buf.len(), size);
                }
                Err(_) => {}
            }
            return r;
        }
        // The offset `FileInner::write` will actually try (O_APPEND writes at
        // the current end, not at `inner.offset`).
        let offset = if inner.flags.is_append() {
            inner
                .inode
                .metadata()
                .map(|m| m.size as u64)
                .unwrap_or(inner.offset)
        } else {
            inner.offset
        };
        let r = inner.write(buf);
        if matches!(r, Err(LxError::ENOSPC)) {
            let size = inner.inode.metadata().ok().map(|m| m.size as u64);
            report_enospc(&self.path, offset, buf.len(), size);
        }
        r
    }

    async fn read_at(&self, offset: u64, buf: &mut [u8]) -> LxResult<usize> {
        // `pread` on a pipe is `ESPIPE`, same as `lseek` (Linux `pipe_read`
        // has no `FMODE_PREAD` path that succeeds). Nor has a terminal
        // (`tty_open` is `nonseekable_open`).
        if self.is_pipe_or_fifo() || self.is_terminal() {
            return Err(LxError::ESPIPE);
        }
        let (flags, inode, kept, not_seq) = {
            let inner = self.inner.read();
            (
                inner.flags,
                inner.inode.clone(),
                inner.seq.is_some(),
                inner.not_seq,
            )
        };

        if !flags.readable() {
            return Err(LxError::EBADF);
        }
        if !not_seq {
            if let Some(len) = self.seq_read(&inode, kept, offset, buf, false) {
                return len;
            }
        }
        if let Some(read) = served_read(&inode, &self.path, offset as usize, buf) {
            return read;
        }

        // A disk that answers asynchronously (one served by a process): the
        // task sleeps on the answer instead of holding its CPU.
        if let Some(dev) = inode.downcast_ref::<super::devfs::BlockDev>() {
            if let Some(read) = dev.read_at_async(offset as usize, buf) {
                return Ok(read.await?);
            }
        }

        let atime = atime::read_atime(&inode, &self.path, flags);
        if !flags.non_block() {
            // block
            loop {
                let read = {
                    let _turn = disk_read_turn(&inode).await;
                    inode.read_at_atime(offset as usize, buf, atime)
                };
                match read {
                    Ok(read_len) => {
                        cache_overlay_read(&*inode, offset as usize, &mut buf[..read_len]);
                        return Ok(read_len);
                    }
                    Err(FsError::Again) => {
                        use super::devfs::DrmDev;
                        if let Some(drmdev) = inode.downcast_ref::<DrmDev>() {
                            let bus = drmdev.file_state().eventbus();
                            crate::sync::wait_for_event(bus, crate::sync::Event::READABLE).await?;
                        } else {
                            // Interruptible: the pipe's own future waits on a
                            // bus only a writer or a close ever fires, so a
                            // blocking `read` took no signal at all. See
                            // `process::interruptible`.
                            crate::process::interruptible(inode.async_poll()).await??;
                        }
                    }
                    Err(err) => return Err(err.into()),
                }
            }
        }
        let len = {
            let _turn = disk_read_turn(&inode).await;
            inode.read_at_atime(offset as usize, buf, atime)?
        };
        cache_overlay_read(&*inode, offset as usize, &mut buf[..len]);
        Ok(len)
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> LxResult<usize> {
        // `pwrite` on a pipe or a terminal is `ESPIPE`, same as `lseek`/`pread`.
        if self.is_pipe_or_fifo() || self.is_terminal() {
            return Err(LxError::ESPIPE);
        }
        let mut inner = self.inner.write();
        // Served from userspace: with the lock let go, as in `write`.
        let r = if super::served::is_file(&*inner.inode) {
            let (flags, inode) = (inner.flags, inner.inode.clone());
            drop(inner);
            let r = write_to_inode(&inode, flags, offset, buf, true);
            if matches!(r, Err(LxError::ENOSPC)) {
                let size = inode.metadata().ok().map(|m| m.size as u64);
                report_enospc(&self.path, offset, buf.len(), size);
            }
            return r;
        } else if inner.flags.is_append() {
            // `pwrite(2)` BUGS: on an `O_APPEND` file the data goes at the
            // end whatever `offset` says, and the file offset stays put.
            let inode = inner.inode.clone();
            append::locked(&*inode, |end| inner.write_at(end.ok_or(LxError::EIO)?, buf))
        } else {
            inner.write_at(offset, buf)
        };
        if matches!(r, Err(LxError::ENOSPC)) {
            let size = inner.inode.metadata().ok().map(|m| m.size as u64);
            report_enospc(&self.path, offset, buf.len(), size);
        }
        r
    }

    fn poll(&self, _events: PollEvents) -> LxResult<PollStatus> {
        let inner = self.inner.read();
        // A FIFO node opened from the fs has no pipe-buffer / writer tracking
        // here, so a reader polling an empty FIFO (e.g. a control FIFO that
        // never gets a writer) would spin: the node reads as an
        // empty regular file (0 bytes = EOF) yet polls "readable". Treat it as
        // readable only when it actually holds bytes, so the reader blocks
        // instead of busy-looping on repeated 0-byte reads.
        //
        // Use metadata() best-effort: some fds (sockets, special devices) don't
        // implement it and return ENOSYS — those must fall through to the inode's
        // own poll(), NOT propagate the error (that regressed `poll()` on packet
        // sockets, e.g. udhcpc, to "Function not implemented").
        if let Some(status) = fifo_node_poll(&inner.inode) {
            return Ok(status);
        }
        Ok(inner.inode.poll()?)
    }

    async fn async_poll(&self, _events: PollEvents) -> LxResult<PollStatus> {
        let inode = self.inner.read().inode.clone();

        // See `poll`: special-case an empty FIFO so the reader blocks, but only
        // when metadata() is available — sockets/special devices return ENOSYS
        // and must fall through to the inode's own async_poll() rather than
        // failing the whole poll() syscall.
        if let Some(status) = fifo_node_poll(&inode) {
            return Ok(status);
        }

        // `INode::async_poll` takes no events, so every inode that implements it
        // waits for READABLE whatever the caller asked about: `PtyReadFuture`
        // subscribes to the bus and re-checks `slave_read_ready`, the DRM wait
        // waits for a vblank. A caller that asked only about writability then
        // parks until something arrives to *read* -- on a terminal nobody is
        // typing into, that is for ever, and it is the wait `sys_write` uses to
        // hold a blocking writer until there is room.
        //
        // So ask the synchronous `poll`, which does answer both halves, before
        // parking on the wrong one. This was done for `DrmDev` alone, by name;
        // every other inode fell through. `poll` is best-effort here for the
        // same reason as in `poll` below: a socket answers `ENOSYS` to
        // `metadata` and must still reach its own `async_poll`. And after the
        // FIFO answer above, not before: that one contradicts the node's own
        // `poll`, which calls a FIFO readable whether or not it holds bytes.
        let want_read = _events.wants_read();
        let want_write = _events.wants_write();
        if want_read != want_write {
            if let Ok(status) = inode.poll() {
                if (want_read && status.read) || (want_write && status.write) {
                    return Ok(status);
                }
            }
        }
        // A FIFO opened `O_RDWR` is both ends of its pipe, and its own
        // `async_poll` waits to read, as every one does: a writer parked on
        // a full one would be told at once that its bytes are still there.
        if let Some(pipe) = inode.downcast_ref::<super::pipe::Pipe>() {
            return Ok(pipe.async_poll_for(_events).await?);
        }
        // A served node's open has its readiness on a bus of its own, both
        // directions: a writer waits for room, not for something to read.
        if let Some(served) = inode.downcast_ref::<super::devfs::ServedOpen>() {
            let mask = super::poll_events_to_bus_mask(_events);
            crate::sync::wait_for_event(served.bus(), mask).await?;
            return Ok(inode.poll()?);
        }
        Ok(inode.async_poll().await?)
    }

    fn subscribe_readiness(
        &self,
        events: PollEvents,
        waker: &core::task::Waker,
    ) -> Option<crate::sync::ReadinessSub> {
        let inode = self.inner.read().inode.clone();
        // DRM card fd: park on the shared DRM event bus (same detection the
        // blocking-read path uses above).
        use super::devfs::DrmDev;
        if let Some(drmdev) = inode.downcast_ref::<DrmDev>() {
            let bus = drmdev.file_state().eventbus();
            let mask = super::poll_events_to_bus_mask(events);
            return Some(crate::sync::subscribe_readiness_on(&bus, mask, waker));
        }
        if let Some(pipe) = inode.downcast_ref::<super::pipe::Pipe>() {
            return Some(pipe.subscribe_readiness(events, waker));
        }
        // An open of a node a process serves: its readiness is what the
        // server last said, on the open's own bus.
        if let Some(served) = inode.downcast_ref::<super::devfs::ServedOpen>() {
            let mask = super::poll_events_to_bus_mask(events);
            return Some(crate::sync::subscribe_readiness_on(
                &served.bus(),
                mask,
                waker,
            ));
        }
        // An NVIDIA open waiting for an OS event the RM posts to it.
        #[cfg(target_arch = "x86_64")]
        if let Some(nvidia) = inode.downcast_ref::<super::devfs::NvidiaOpen>() {
            return Some(nvidia.subscribe_readiness(events, waker));
        }
        // A profiler waiting for its queue of UVM events to fill up.
        #[cfg(target_arch = "x86_64")]
        if let Some(tools) = inode.downcast_ref::<super::devfs::nvidia_uvm::ToolsOpen>() {
            return Some(tools.subscribe_readiness(events, waker));
        }
        if let Some(master) = inode.downcast_ref::<super::pty::PtyMaster>() {
            return Some(master.subscribe_readiness(events, waker));
        }
        if let Some(slave) = inode.downcast_ref::<super::pty::PtySlave>() {
            return Some(slave.subscribe_readiness(events, waker));
        }
        // A VT terminal: `/dev/ttyN`, and `/dev/tty0`/`/dev/console` too --
        // `CurrentVtTty::as_any_ref` delegates to its inner `Stdin`, so one arm
        // covers both. Until this was here a shell parked in `poll(stdin)` on a
        // console kept the 4 ms backstop and polled the xHCI 250 times a second
        // for nothing; see `Stdin::subscribe_readiness` for why the long
        // backstop is safe for a terminal.
        if let Some(stdin) = inode.downcast_ref::<super::stdio::Stdin>() {
            return Some(stdin.subscribe_readiness(events, waker));
        }
        // A keyboard, mouse or touchpad: the frame interrupt fires the input
        // waker list, so a wait parked here is told the moment a reader has
        // something to take.
        use super::devfs::{EventDev, MiceDev};
        if inode.downcast_ref::<EventDev>().is_some() || inode.downcast_ref::<MiceDev>().is_some() {
            return super::devfs::input::wait::subscribe_input(waker);
        }
        // Regular files / directories are always ready (poll never parks on
        // them), and everything else — device nodes without an event bus,
        // FIFOs resolved through the fs — keeps the caller's short re-poll
        // backstop by reporting "not subscribable".
        None
    }

    fn readiness_seq(&self, events: PollEvents) -> Option<u64> {
        let inode = self.inner.read().inode.clone();
        if let Some(pipe) = inode.downcast_ref::<super::pipe::Pipe>() {
            return Some(pipe.readiness_seq(events));
        }
        super::procfs::mount_table_seq(&*inode)
    }

    /// A mount table's counter is its content, so it sees every edge: no
    /// re-report after `EDGE_REARM`. Reported every 250 ms, libmount's
    /// monitor (which trusts the kernel entry without checking) told GLib
    /// the mounts had changed four times a second, and every GIO program
    /// re-read them and every volume monitor re-queried udisks.
    fn edge_rearm(&self) -> bool {
        let inode = self.inner.read().inode.clone();
        super::procfs::mount_table_seq(&*inode).is_none()
    }

    fn subscribe_edge(
        &self,
        events: PollEvents,
        waker: &core::task::Waker,
        seen: u64,
    ) -> Option<crate::sync::ReadinessSub> {
        let inode = self.inner.read().inode.clone();
        inode
            .downcast_ref::<super::pipe::Pipe>()
            .map(|pipe| pipe.subscribe_edge(events, waker, seen))
    }

    fn ioctl(&self, request: usize, arg1: usize, _arg2: usize, _arg3: usize) -> LxResult<usize> {
        // ioctl syscall
        // A served node's `ioctl` returns what its server answers, which
        // is waited for without this file's lock.
        let inode = self.inner.read().inode.clone();
        if let Some(served) = inode.downcast_ref::<super::devfs::ServedOpen>() {
            return served.ioctl(request as u32, arg1);
        }
        // A disk's too: `BLKRRPART` reads the partition table, from the
        // driver's process when the disk is served, and a wait for it with
        // this lock held is the hazard `block_serve` warns about. No disk
        // ioctl looks at the file's flags or offset.
        if inode.downcast_ref::<super::devfs::BlockDev>().is_some() {
            inode.io_control(request as u32, arg1)?;
            return Ok(0);
        }
        let inner = self.inner.read();
        use super::devfs::PcmDev;
        if let Some(pcm) = inner.inode.downcast_ref::<PcmDev>() {
            pcm.io_control_with_flags(request as u32, arg1, inner.flags)?;
        } else if inner
            .inode
            .downcast_ref::<super::devfs::EventDev>()
            .is_some()
        {
            // evdev's string and bitmap ioctls (`EVIOCGNAME`, `EVIOCGBIT`,
            // `EVIOCGKEY`, ...) return the bytes they copied (`str_to_user`,
            // `bits_to_user`), and libevdev reads that length.
            return Ok(inner.inode.io_control(request as u32, arg1)?);
        } else if super::procfs::nsfs_target(&inner.inode).is_some() {
            // nsfs answers in the return value (`NS_GET_NSTYPE`).
            return Ok(inner.inode.io_control(request as u32, arg1)?);
        } else {
            inner.inode.io_control(request as u32, arg1)?;
        }
        Ok(0)
    }

    fn is_input_device(&self) -> bool {
        use super::devfs::{EventDev, MiceDev};
        let inner = self.inner.read();
        let inode = &inner.inode;
        inode.downcast_ref::<MiceDev>().is_some() || inode.downcast_ref::<EventDev>().is_some()
    }

    fn is_char_device(&self) -> bool {
        self.metadata()
            .map(|m| m.type_ == FileType::CharDevice)
            .unwrap_or(false)
    }

    /// `FIONREAD` on a regular file: what is left between the position and
    /// the end (`file_ioctl`, fs/ioctl.c: `i_size_read(inode) - filp->f_pos`).
    /// It fell through to the inode's `io_control`, which knows no ioctl, so
    /// the answer was ENOTTY: bash's `read -t 0` (`input_avail`), which asks
    /// this first, took a redirected file for a terminal with nothing typed.
    ///
    /// A pipe answers the same way Linux `pipe_ioctl` does: the shared
    /// buffer's occupancy (either end). Without this, `FIONREAD` on a pipe
    /// also fell through to ENOTTY.
    fn readable_bytes(&self) -> Option<usize> {
        let inner = self.inner.read();
        if let Some(pipe) = inner.inode.downcast_ref::<super::pipe::Pipe>() {
            return Some(pipe.buffered_len());
        }
        let metadata = inner.inode.metadata().ok()?;
        regular_file_readable_bytes(metadata.type_, metadata.size, inner.offset)
    }

    fn is_terminal(&self) -> bool {
        use super::devfs::UartDev;
        use super::stdio::{CurrentVtTty, Stdin, Stdout};
        let inner = self.inner.read();
        let inode = &inner.inode;
        inode.downcast_ref::<Stdin>().is_some()
            || inode.downcast_ref::<Stdout>().is_some()
            || inode.downcast_ref::<CurrentVtTty>().is_some()
            || inode.downcast_ref::<UartDev>().is_some()
            || inode.downcast_ref::<super::pty::PtyMaster>().is_some()
            || inode.downcast_ref::<super::pty::PtySlave>().is_some()
            || inode
                .downcast_ref::<super::devfs::pty::PtyMaster>()
                .is_some()
            || inode
                .downcast_ref::<super::devfs::pty::PtySlave>()
                .is_some()
    }

    /// Returns the [`VmObject`] representing the file with given `offset` and `len`.
    fn get_vmo(&self, offset: usize, len: usize) -> LxResult<Arc<VmObject>> {
        // The inode, with the file's lock let go: its metadata and its page
        // cache are asked of the filesystem, which, on a disk served from
        // userspace, parks the caller until the driver answers. Parked with
        // this lock (a kernel lock, masking interrupts and counted on the
        // CPU, not on the task) the CPU went on running other tasks at lock
        // depth 1: an `mmap` of a library of an installed root did it on
        // every boot.
        let inode = self.inner.read().inode.clone();
        if made_when_read(&inode) {
            return Err(LxError::ENODEV);
        }
        match inode.metadata()?.type_ {
            FileType::File => {
                // Back the file mapping with a *paged* (non-contiguous) VMO that
                // is demand-paged from the file: each page is read in on the
                // page fault that first touches it, instead of reading the whole
                // mapping up front.
                //
                // Eagerly reading the whole mapping used to stall the machine:
                // the dynamic linker maps a library's entire LOAD span in one
                // `mmap`, and the ~150 MiB `libLLVM.so` pulled in by `perf`
                // forced ~9.6k synchronous 16 KiB reads plus a full commit of
                // every page before the syscall returned — on real hardware that
                // looked like a hard freeze (couldn't even switch VT). A non-PIE
                // program only touches a fraction of such a library, so paging it
                // in on demand reads (and commits) only what is actually used.
                //
                // The source captures the file inode and the file offset; bytes
                // past end-of-file stay zero (the BSS tail of a file mapping).
                let file_size = inode.metadata()?.size;

                // MAP_PRIVATE borrows from the per-inode page cache: clean
                // pages resolve to the cache's frames (shared by every process
                // mapping this file) and the first write copies just that page.
                // This is what keeps N GTK processes from holding N private
                // copies of libgtk/libglib -- the failure measured as three
                // 266 MiB processes and OOM half a minute into the session.
                // It also subsumes the old coherence special-case for files
                // with a live MAP_SHARED VMO: the borrower reads the very same
                // cache those writes land in.
                //
                // An unaligned offset cannot borrow (frames are page-grained);
                // a cache too short for the window (file grew) declines. Both
                // fall back to the private demand-paged snapshot below.
                if offset.is_multiple_of(PAGE_SIZE) {
                    if let Some(cache) =
                        inode_cache_vmo(&inode, &self.path, file_size, offset, len, false)
                    {
                        let vmo = VmObject::new_paged_borrowing(pages(len), cache, offset);
                        vmo.set_name(&self.path);
                        vmo.set_file_offset(offset);
                        return Ok(vmo);
                    }
                }

                let source_len = file_size.saturating_sub(offset).min(len);
                if len >= 16 * 1024 * 1024 {
                    info!(
                        "get_vmo: demand-paged file map len={} MiB offset={:#x} source={} MiB",
                        len / (1024 * 1024),
                        offset,
                        source_len / (1024 * 1024),
                    );
                }
                let source: Arc<dyn zircon_object::vm::FrameFiller> =
                    Arc::new(FileFrameFiller::new(inode.clone(), offset, len));
                // Name the VMO after the file it is paged from. The name is what
                // `/proc/<pid>/maps` shows, and what turns a bare crash address
                // into "<library>+<offset>" in the [exit]/[crash-bt] dumps — a
                // constant `pc=0x499f8c` is useless on its own, but
                // `libglib-2.0.so.0+0x…` can be fed straight to addr2line.
                let vmo = VmObject::new_paged_with_source(pages(len), source);
                vmo.set_name(&self.path);
                // The mapping is created at `vmo_offset == 0` over this window,
                // so the file offset lives here; `/proc/<pid>/maps` and the
                // crash reports add it back.
                vmo.set_file_offset(offset);
                Ok(vmo)
            }
            FileType::CharDevice => {
                use super::devfs::{DrmDev, FbDev};
                if let Some(fbdev) = inode.downcast_ref::<FbDev>() {
                    fbdev.get_vmo(offset, len)
                } else if let Some(drmdev) = inode.downcast_ref::<DrmDev>() {
                    drmdev.get_vmo(offset, len).map_err(Into::into)
                } else {
                    #[cfg(target_arch = "x86_64")]
                    if let Some(nvidia) = inode.downcast_ref::<super::devfs::NvidiaOpen>() {
                        return nvidia.get_vmo(offset, len);
                    }
                    // `uvm_mmap` takes only MAP_SHARED, which is
                    // `get_vmo_shared`'s.
                    #[cfg(target_arch = "x86_64")]
                    if inode
                        .downcast_ref::<super::devfs::nvidia_uvm::UvmOpen>()
                        .is_some()
                    {
                        return Err(LxError::EINVAL);
                    }
                    // `mmap_zero`: a mapping of /dev/zero is fresh anonymous
                    // memory, private or shared (`shmem_zero_setup` makes a
                    // new object per call, which a fork then shares).
                    if inode
                        .downcast_ref::<rcore_fs_devfs::special::ZeroINode>()
                        .is_some()
                    {
                        return Ok(VmObject::new_paged(pages(len)));
                    }
                    // A device with no `mmap` method: `ENODEV` (`do_mmap`).
                    Err(LxError::ENODEV)
                }
            }
            // Pipes, FIFOs, directories and links have no `mmap` either.
            _ => Err(LxError::ENODEV),
        }
    }

    fn get_vmo_shared(&self, offset: usize, len: usize) -> LxResult<(Arc<VmObject>, usize)> {
        // With the file's lock let go, as in `get_vmo`.
        let inode = self.inner.read().inode.clone();
        if inode.metadata()?.type_ != FileType::File {
            // A semaphore pool of /dev/nvidia-uvm is the one device mapping
            // only MAP_SHARED reaches.
            #[cfg(target_arch = "x86_64")]
            if let Some(uvm) = inode.downcast_ref::<super::devfs::nvidia_uvm::UvmOpen>() {
                return uvm.get_vmo(offset, len).map(|vmo| (vmo, 0));
            }
            // Devices keep their own get_vmo (fb/drm are inherently shared).
            return self.get_vmo(offset, len).map(|vmo| (vmo, 0));
        }
        if made_when_read(&inode) {
            return Err(LxError::ENODEV);
        }
        if !offset.is_multiple_of(4096) {
            return Err(LxError::EINVAL);
        }
        let file_size = inode.metadata()?.size;
        // One VMO per inode, shared with the MAP_PRIVATE borrowers; marking it
        // `shared` is what arms eviction-time writeback (a MAP_SHARED mapping
        // can dirty the cache's own pages; borrowers cannot). Held STRONG,
        // anchored to the inode's lifetime (see SHARED_FILE_VMOS) so MAP_SHARED
        // writes survive the writer's munmap — the wl_keyboard keymap depends
        // on this.
        if let Some(vmo) = inode_cache_vmo(&inode, &self.path, file_size, offset, len, true) {
            return Ok((vmo, offset));
        }
        // Mapping reaches past the cache VMO (file grew after creation). Rare;
        // fall back to a snapshot rather than silently truncating — but warn,
        // because writes through this mapping will NOT be visible to other
        // mappers.
        warn!(
            "get_vmo_shared: mapping {:#x}+{:#x} exceeds the cache vmo for {} — snapshot fallback",
            offset,
            len,
            self.path()
        );
        self.get_vmo(offset, len).map(|vmo| (vmo, 0))
    }
}

/// What `poll` says of a FIFO node opened from the fs, which has no pipe
/// buffer or writer count behind it here: readable only once it holds bytes,
/// or a reader that never gets a writer spins on 0-byte reads. A pipe from
/// `pipe2` is a FIFO to `fstat` as well, and answers for itself.
fn fifo_node_poll(inode: &Arc<dyn INode>) -> Option<PollStatus> {
    if inode.downcast_ref::<super::pipe::Pipe>().is_some() {
        return None;
    }
    let meta = inode.metadata().ok()?;
    (meta.type_ == FileType::NamedPipe).then_some(PollStatus {
        read: meta.size > 0,
        write: true,
        error: false,
        hangup: false,
    })
}

/// The `FIONREAD` answer of a `File` over an inode of `type_`: bytes from
/// `offset` to `size` for a regular file (a position past the end is 0,
/// not a wrap), and `None`, which hands the request to the inode's own
/// `ioctl`, for anything else (a directory is ENOTTY; a device answers for
/// itself).
fn regular_file_readable_bytes(type_: FileType, size: usize, offset: u64) -> Option<usize> {
    match type_ {
        FileType::File => Some((size as u64).saturating_sub(offset) as usize),
        _ => None,
    }
}

#[cfg(test)]
mod proc_write_tests;
#[cfg(test)]
mod seq_tests;

#[cfg(test)]
mod fionread_tests {
    //! `FIONREAD` on a regular file, which was ENOTTY.

    use super::*;
    use rcore_fs::vfs::FileSystem;
    use rcore_fs_ramfs::RamFS;

    /// A regular file answers with what is left; anything else does not
    /// answer, so its own `ioctl` decides.
    #[test]
    fn a_regular_file_reports_what_is_left_after_the_position() {
        assert_eq!(regular_file_readable_bytes(FileType::File, 10, 0), Some(10));
        assert_eq!(regular_file_readable_bytes(FileType::File, 10, 4), Some(6));
        assert_eq!(regular_file_readable_bytes(FileType::File, 10, 10), Some(0));
        assert_eq!(
            regular_file_readable_bytes(FileType::File, 10, 11),
            Some(0),
            "past the end"
        );
        assert_eq!(regular_file_readable_bytes(FileType::File, 0, 0), Some(0));
        for other in [
            FileType::Dir,
            FileType::CharDevice,
            FileType::BlockDevice,
            FileType::SymLink,
        ] {
            assert_eq!(
                regular_file_readable_bytes(other, 10, 0),
                None,
                "{:?}",
                other
            );
        }
    }

    /// Through the `File` itself, over a ramfs: the position `lseek` set is
    /// the one the answer counts from.
    #[test]
    fn the_file_counts_from_its_own_position() {
        let fs = RamFS::new();
        let root = fs.root_inode();
        let inode = root.create("f", FileType::File, 0o644).unwrap();
        inode.write_at(0, &[7u8; 10]).unwrap();
        let file = File::new(inode, OpenFlags::RDWR, String::from("/f"));
        assert_eq!(FileLike::readable_bytes(&*file), Some(10));
        file.seek(SeekFrom::Start(4)).unwrap();
        assert_eq!(FileLike::readable_bytes(&*file), Some(6));
        file.seek(SeekFrom::Start(40)).unwrap();
        assert_eq!(FileLike::readable_bytes(&*file), Some(0));
        let dir = File::new(root, OpenFlags::RDONLY, String::from("/"));
        assert_eq!(FileLike::readable_bytes(&*dir), None);
    }

    /// `FIONREAD` on a pipe must report buffer occupancy, not fall through
    /// to ENOTTY via a missing `metadata`/`io_control`.
    #[test]
    fn a_pipe_reports_how_many_bytes_are_queued() {
        let (r, w) = crate::fs::Pipe::create_pair();
        let reader = File::new(Arc::new(r), OpenFlags::RDONLY, String::from("pipe:[r]"));
        let writer = File::new(Arc::new(w), OpenFlags::WRONLY, String::from("pipe:[w]"));
        assert_eq!(FileLike::readable_bytes(&*reader), Some(0));
        assert_eq!(FileLike::readable_bytes(&*writer), Some(0));
        writer.write(&[1, 2, 3, 4, 5]).unwrap();
        assert_eq!(FileLike::readable_bytes(&*reader), Some(5));
        assert_eq!(
            FileLike::readable_bytes(&*writer),
            Some(5),
            "Linux reports the same occupancy on either end"
        );
    }
}

#[cfg(test)]
mod pipe_seek_tests {
    use super::*;

    /// A pipe is a FIFO to `fstat`, and still polls for itself: readable once
    /// it holds bytes, writable while it has room. The FIFO-node answer is
    /// for a node from `mkfifo`, whose size is what it holds; a pipe's size
    /// is 0 whatever it holds, so taken for one it never read as readable.
    #[test]
    fn a_pipe_polls_for_itself_and_not_as_a_fifo_node() {
        let (r, w) = crate::fs::Pipe::create_pair();
        let reader = File::new(Arc::new(r), OpenFlags::RDONLY, String::from("pipe:[r]"));
        let writer = File::new(Arc::new(w), OpenFlags::WRONLY, String::from("pipe:[w]"));
        let ready = |f: &Arc<File>| {
            let s = FileLike::poll(&**f, PollEvents::IN | PollEvents::OUT).unwrap();
            (s.read, s.write)
        };
        assert_eq!(ready(&reader), (false, false));
        assert_eq!(ready(&writer), (false, true));
        writer.write(b"x").unwrap();
        assert_eq!(ready(&reader), (true, false));
        use async_std::task::block_on;
        let s = block_on(FileLike::async_poll(&*reader, PollEvents::IN)).unwrap();
        assert!(s.read, "and the same when a poll waits");
    }

    /// `lseek` on a pipe must be `ESPIPE`, not a silent success.
    #[test]
    fn seeking_a_pipe_is_espipe() {
        let (r, w) = crate::fs::Pipe::create_pair();
        let reader = File::new(Arc::new(r), OpenFlags::RDONLY, String::from("pipe:[r]"));
        let _writer = File::new(Arc::new(w), OpenFlags::WRONLY, String::from("pipe:[w]"));
        assert_eq!(
            FileLike::seek(&*reader, SeekFrom::Start(0)),
            Err(LxError::ESPIPE)
        );
        assert_eq!(
            FileLike::seek(&*reader, SeekFrom::Current(0)),
            Err(LxError::ESPIPE)
        );
    }

    /// `pread`/`pwrite` on a pipe must be `ESPIPE` too (same as Linux).
    #[test]
    fn positioned_io_on_a_pipe_is_espipe() {
        use async_std::task::block_on;
        let (r, w) = crate::fs::Pipe::create_pair();
        let reader = File::new(Arc::new(r), OpenFlags::RDONLY, String::from("pipe:[r]"));
        let writer = File::new(Arc::new(w), OpenFlags::WRONLY, String::from("pipe:[w]"));
        let mut buf = [0u8; 4];
        assert_eq!(
            block_on(FileLike::read_at(&*reader, 0, &mut buf)),
            Err(LxError::ESPIPE)
        );
        assert_eq!(
            FileLike::write_at(&*writer, 0, &[1, 2, 3, 4]),
            Err(LxError::ESPIPE)
        );
    }
}

#[cfg(test)]
mod readdir_unlink_tests;
#[cfg(test)]
mod seek_tests;

#[cfg(test)]
mod access_tests;

#[cfg(test)]
mod cache_tests;

#[cfg(test)]
mod setfl_tests {
    //! `fcntl(F_SETFL)` used to hand its whole argument to `set_flags`, and
    //! `set_flags` took the bits it knew from it. What Linux's `setfl` does is
    //! narrower: `SETFL_MASK` in, everything else as it was.

    use super::OpenFlags;

    #[test]
    fn setfl_changes_only_the_status_flags() {
        let rw = OpenFlags::RDWR | OpenFlags::CLOEXEC;
        // The common call: make an existing fd non-blocking. The access mode
        // and the close-on-exec record survive it.
        let after = OpenFlags::after_setfl(rw, OpenFlags::NON_BLOCK);
        assert_eq!(after, rw | OpenFlags::NON_BLOCK);
        assert!(after.readable() && after.writable());
        // The next common call: `F_SETFL(fcntl(F_GETFL) & ~O_NONBLOCK)`,
        // which glibc spells as the flags word with the bit cleared.
        let back = OpenFlags::after_setfl(after, after - OpenFlags::NON_BLOCK);
        assert_eq!(back, rw);
        // An argument of 0 clears the status flags and nothing else: it does
        // not turn the file read-only (`RDONLY` is 0) or drop CLOEXEC.
        let cleared = OpenFlags::after_setfl(
            rw | OpenFlags::APPEND | OpenFlags::NON_BLOCK | OpenFlags::ASYNC,
            OpenFlags::empty(),
        );
        assert_eq!(cleared, rw);
        // O_ASYNC is a status flag too (FASYNC / ioctl FIOASYNC).
        let async_on = OpenFlags::after_setfl(rw, OpenFlags::ASYNC);
        assert_eq!(async_on, rw | OpenFlags::ASYNC);
        // O_DIRECT and O_NOATIME are in Linux's SETFL_MASK; without them
        // here, F_SETFL could neither set nor clear either bit.
        let direct = OpenFlags::after_setfl(rw, OpenFlags::DIRECT | OpenFlags::NOATIME);
        assert_eq!(direct, rw | OpenFlags::DIRECT | OpenFlags::NOATIME);
        let cleared_direct = OpenFlags::after_setfl(direct, OpenFlags::NON_BLOCK);
        assert_eq!(
            cleared_direct,
            rw | OpenFlags::NON_BLOCK,
            "F_SETFL(O_NONBLOCK) must clear O_DIRECT|O_NOATIME that were set"
        );
    }

    #[test]
    fn setfl_cannot_set_what_is_not_a_status_flag() {
        let ro = OpenFlags::RDONLY;
        // `F_SETFL(O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC)`: none of it
        // takes. The access mode is fixed at open, creation flags are for
        // `open`, and close-on-exec is `F_SETFD`'s.
        let asked =
            OpenFlags::WRONLY | OpenFlags::CREATE | OpenFlags::TRUNCATE | OpenFlags::CLOEXEC;
        let after = OpenFlags::after_setfl(ro, asked);
        assert_eq!(after, ro);
        assert!(!after.writable() && !after.close_on_exec());
        // While APPEND rides along with NON_BLOCK.
        let after = OpenFlags::after_setfl(ro, asked | OpenFlags::APPEND);
        assert_eq!(after, ro | OpenFlags::APPEND);
    }

    #[test]
    fn take_settable_is_the_status_bits_every_set_flags_used_to_copy_by_hand() {
        let mut flags = OpenFlags::RDWR | OpenFlags::NON_BLOCK;
        flags.take_settable(
            OpenFlags::APPEND
                | OpenFlags::ASYNC
                | OpenFlags::DIRECT
                | OpenFlags::NOATIME
                | OpenFlags::CLOEXEC,
        );
        assert_eq!(
            flags,
            OpenFlags::RDWR
                | OpenFlags::APPEND
                | OpenFlags::ASYNC
                | OpenFlags::DIRECT
                | OpenFlags::NOATIME
                | OpenFlags::CLOEXEC
        );
        // Bits it does not own are left alone in both directions.
        flags.take_settable(OpenFlags::WRONLY | OpenFlags::CREATE);
        assert_eq!(flags, OpenFlags::RDWR);
    }

    #[test]
    fn each_status_flag_is_asked_about_by_its_own_name() {
        // Every one of the three questions is answered by its own bit and
        // never by a neighbour. Making `is_append` read `O_NONBLOCK` passed
        // the whole suite green, and `O_APPEND` is what sends a write to the
        // end of the file: every shell `>>` and every log line would have
        // landed at the current offset instead, while a non-blocking socket
        // would have appended.
        let append = OpenFlags::RDWR | OpenFlags::APPEND;
        assert!(append.is_append(), "O_APPEND was not seen");
        assert!(!append.non_block(), "O_APPEND answered for O_NONBLOCK");
        assert!(!append.close_on_exec(), "O_APPEND answered for O_CLOEXEC");

        let non_block = OpenFlags::RDWR | OpenFlags::NON_BLOCK;
        assert!(non_block.non_block(), "O_NONBLOCK was not seen");
        assert!(!non_block.is_append(), "O_NONBLOCK answered for O_APPEND");
        assert!(
            !non_block.close_on_exec(),
            "O_NONBLOCK answered for O_CLOEXEC"
        );

        let cloexec = OpenFlags::RDWR | OpenFlags::CLOEXEC;
        assert!(cloexec.close_on_exec(), "O_CLOEXEC was not seen");
        assert!(!cloexec.is_append(), "O_CLOEXEC answered for O_APPEND");
        assert!(!cloexec.non_block(), "O_CLOEXEC answered for O_NONBLOCK");

        // And a plain `open(path, O_RDONLY)` is none of the three.
        let plain = OpenFlags::RDONLY;
        assert!(!plain.is_append() && !plain.non_block() && !plain.close_on_exec());
    }

    #[test]
    fn the_access_mode_is_the_low_two_bits_read_as_a_number() {
        // `O_RDONLY`, `O_WRONLY` and `O_RDWR` are 0, 1 and 2: one number in
        // the low two bits, not three independent flags. That is why masking
        // with `0b1` instead of `0b11` answers the same for all four values
        // -- `RDWR & 0b1` is 0, which is `RDONLY` -- and why no test can tell
        // the two masks apart. The table is what makes that true, so it is
        // pinned here rather than left to be rediscovered.
        let cases = [
            (OpenFlags::RDONLY, true, false),
            (OpenFlags::WRONLY, false, true),
            (OpenFlags::RDWR, true, true),
            // 3 is `O_ACCMODE`, which upstream `open` refuses; nothing here
            // calls it readable or writable either.
            (OpenFlags::from_bits_truncate(3), false, false),
        ];
        for (flags, readable, writable) in cases {
            assert_eq!(flags.readable(), readable, "readable() for {flags:?}");
            assert_eq!(flags.writable(), writable, "writable() for {flags:?}");
            // Nothing above the access mode changes either answer.
            let dressed = flags | OpenFlags::CLOEXEC | OpenFlags::APPEND | OpenFlags::TRUNCATE;
            assert_eq!(dressed.readable(), readable, "readable() for {dressed:?}");
            assert_eq!(dressed.writable(), writable, "writable() for {dressed:?}");
        }
    }
}

#[cfg(test)]
mod poll_events_tests {
    //! `poll(2)` on `POLLERR` and `POLLHUP`: "these bits are output only, and
    //! are ignored in `events`". They are reported whether the caller asked
    //! for them or not, and `epoll` gets there by forcing the two into every
    //! stored mask. Dropping either one from the pair `revents` forces in
    //! passed the whole suite green.

    use super::{PollEvents, PollStatus};

    fn status(read: bool, write: bool, error: bool, hangup: bool) -> PollStatus {
        PollStatus {
            read,
            write,
            error,
            hangup,
        }
    }

    #[test]
    fn a_hangup_and_an_error_are_reported_whether_they_were_asked_for_or_not() {
        // The caller asked about reading only. `poll` still has to tell it the
        // other end is gone, or it goes back to sleep on a pipe nobody will
        // ever write to again: that is a shell pipeline hanging instead of
        // seeing end-of-file.
        let hung_up = status(false, false, false, true);
        assert_eq!(
            PollEvents::revents(&hung_up, PollEvents::IN),
            PollEvents::HUP,
            "POLLHUP was not reported to a caller that only asked to read"
        );
        let broken = status(false, false, true, false);
        assert_eq!(
            PollEvents::revents(&broken, PollEvents::OUT),
            PollEvents::ERR,
            "POLLERR was not reported to a caller that only asked to write"
        );
        // Both at once, to a caller that asked for neither.
        let both = status(false, false, true, true);
        assert_eq!(
            PollEvents::revents(&both, PollEvents::empty()),
            PollEvents::ERR | PollEvents::HUP
        );
        // And a caller that did ask for them gets the same answer, so the
        // forcing is not what carries them.
        assert_eq!(
            PollEvents::revents(&both, PollEvents::ERR | PollEvents::HUP),
            PollEvents::ERR | PollEvents::HUP
        );
    }

    #[test]
    fn readiness_the_caller_did_not_ask_about_is_not_reported() {
        // The other half of the rule, which is what keeps the forced pair from
        // turning into "report everything": a poller waiting to write is not
        // woken because there is something to read.
        let both_ways = status(true, true, false, false);
        assert_eq!(
            PollEvents::revents(&both_ways, PollEvents::IN),
            PollEvents::IN
        );
        assert_eq!(
            PollEvents::revents(&both_ways, PollEvents::OUT),
            PollEvents::OUT
        );
        assert_eq!(
            PollEvents::revents(&both_ways, PollEvents::empty()),
            PollEvents::empty(),
            "a request for nothing was answered with something"
        );
        // Asking under the streams name gets the streams name back: `ready`
        // reports both names and the mask keeps the one that was asked for.
        assert_eq!(
            PollEvents::revents(&both_ways, PollEvents::RDNORM),
            PollEvents::RDNORM
        );
        assert_eq!(
            PollEvents::revents(&both_ways, PollEvents::IN | PollEvents::RDNORM),
            PollEvents::IN | PollEvents::RDNORM
        );
    }
}

#[cfg(test)]
mod poll_number_tests {
    //! The bits of `poll(2)` themselves, which nothing above can check.
    //!
    //! Every assertion in [`poll_events_tests`] -- and in `fs::epoll`, and in
    //! `linux-syscall`'s `poll` and `select` -- names the bit it expects
    //! (`PollEvents::IN`) on both sides of the question: the interest mask the
    //! test hands in and the `revents` it compares against are built from the
    //! same constant, so they agree with each other whatever that constant
    //! says. Userspace does not agree by construction. It sends the NUMBER --
    //! `0x001` for `POLLIN`, out of its own `asm-generic/poll.h` -- in the
    //! `events` field of a `pollfd`, and `epoll_ctl` hands its `events` word
    //! straight to `PollEvents::from_bits_truncate`.
    //!
    //! Giving `IN` the `0x004` of `OUT` and `OUT` the `0x001` of `IN` -- one
    //! transposition in a hand-written list -- passed every test of this
    //! crate and of `linux-syscall`. What it does to a running system is turn
    //! every `poll(POLLIN)` into a question about writability: a reader is
    //! woken on a socket with nothing in it, and sleeps on one that is full.
    //!
    //! So the numbers below are written from the header userspace compiles
    //! against and not read back out of the table, which would only prove the
    //! table agrees with itself.

    use super::{PollEvents, PollStatus};

    /// Every bit the table carries, with the number `poll.h` gives it.
    const EVERY_BIT: [(PollEvents, u16); 11] = [
        (PollEvents::IN, 0x0001),
        (PollEvents::PRI, 0x0002),
        (PollEvents::OUT, 0x0004),
        (PollEvents::ERR, 0x0008),
        (PollEvents::HUP, 0x0010),
        (PollEvents::INVAL, 0x0020),
        (PollEvents::RDNORM, 0x0040),
        (PollEvents::RDBAND, 0x0080),
        (PollEvents::WRNORM, 0x0100),
        (PollEvents::WRBAND, 0x0200),
        (PollEvents::RDHUP, 0x2000),
    ];

    fn status(read: bool, write: bool) -> PollStatus {
        PollStatus {
            read,
            write,
            error: false,
            hangup: false,
        }
    }

    #[test]
    fn every_bit_carries_the_number_userspace_sends() {
        for (bit, n) in EVERY_BIT {
            assert_eq!(
                bit.bits(),
                n,
                "a poll bit is {:#06x} where userspace sends {:#06x}",
                bit.bits(),
                n
            );
        }
    }

    #[test]
    fn the_table_above_leaves_no_bit_out() {
        // `PollEvents` is a bitflags struct, not an enum, so a bit added
        // without a number here cannot be made to fail to compile the way a
        // new `LxError` variant can. What it can be made to do is fail here:
        // `all()` grows the moment someone adds a bit and the or of the table
        // does not.
        let named = EVERY_BIT.iter().fold(0u16, |acc, (_, n)| acc | n);
        assert_eq!(
            PollEvents::all().bits(),
            named,
            "a bit was added to PollEvents without a number of its own above"
        );
        assert_eq!(
            named, 0x23ff,
            "the ten bits of poll.h and POLLRDHUP are not what is named"
        );
    }

    #[test]
    fn the_two_interest_masks_are_the_numbers_they_claim() {
        // These two decide which direction a request is about, so a wrong bit
        // in either sends a waiter to the other side of the file. They are
        // built from the names above, which is why the numbers are spelled
        // out again here.
        assert_eq!(
            PollEvents::READ_INTEREST.bits(),
            0x0001 | 0x0002 | 0x0040 | 0x0080,
            "the read-interest mask is not POLLIN|POLLPRI|POLLRDNORM|POLLRDBAND"
        );
        assert_eq!(
            PollEvents::WRITE_INTEREST.bits(),
            0x0004 | 0x0100 | 0x0200,
            "the write-interest mask is not POLLOUT|POLLWRNORM|POLLWRBAND"
        );
        assert_eq!(
            PollEvents::READ_INTEREST.bits() & PollEvents::WRITE_INTEREST.bits(),
            0,
            "a bit asks about reading and about writing at once"
        );
    }

    #[test]
    fn a_raw_interest_word_is_answered_in_raw_numbers() {
        // The path `epoll_ctl` takes, and the one a `pollfd` takes: a number
        // chosen by userspace, truncated into the table, answered with bits
        // that go back out as numbers. Asked with `0x001` about a file that
        // is readable and not writable, the answer is `0x001`; asked the same
        // about a file that is only writable, it is nothing.
        let readable = status(true, false);
        let writable = status(false, true);
        let pollin = PollEvents::from_bits_truncate(0x0001);
        let pollout = PollEvents::from_bits_truncate(0x0004);
        assert_eq!(
            PollEvents::revents(&readable, pollin).bits(),
            0x0001,
            "0x001 on a readable file did not come back as 0x001"
        );
        assert_eq!(
            PollEvents::revents(&writable, pollout).bits(),
            0x0004,
            "0x004 on a writable file did not come back as 0x004"
        );
        assert_eq!(
            PollEvents::revents(&writable, pollin).bits(),
            0x0000,
            "0x001 was answered about a file that was only writable"
        );
        assert_eq!(
            PollEvents::revents(&readable, pollout).bits(),
            0x0000,
            "0x004 was answered about a file that was only readable"
        );
        // And the streams names, whose numbers no test reached either.
        assert_eq!(
            PollEvents::revents(&readable, PollEvents::from_bits_truncate(0x0040)).bits(),
            0x0040,
            "0x040 (POLLRDNORM) on a readable file did not come back as 0x040"
        );
        assert_eq!(
            PollEvents::revents(&writable, PollEvents::from_bits_truncate(0x0100)).bits(),
            0x0100,
            "0x100 (POLLWRNORM) on a writable file did not come back as 0x100"
        );
    }
}

#[cfg(test)]
mod async_poll_tests {
    //! `INode::async_poll` takes no events, so the inodes that override it all
    //! wait for readability whatever was asked. A caller that asked only about
    //! writability must not be parked on that wait: on a terminal nobody is
    //! typing into it never fires.

    use super::*;
    use core::sync::atomic::{AtomicBool, Ordering};
    use core::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

    fn flag_waker(flag: &'static AtomicBool) -> Waker {
        fn raw(ptr: *const ()) -> RawWaker {
            unsafe fn clone(ptr: *const ()) -> RawWaker {
                raw(ptr)
            }
            unsafe fn wake(ptr: *const ()) {
                (*(ptr as *const AtomicBool)).store(true, Ordering::SeqCst);
            }
            unsafe fn wake_by_ref(ptr: *const ()) {
                (*(ptr as *const AtomicBool)).store(true, Ordering::SeqCst);
            }
            unsafe fn drop(_: *const ()) {}
            RawWaker::new(ptr, &RawWakerVTable::new(clone, wake, wake_by_ref, drop))
        }
        unsafe { Waker::from_raw(raw(flag as *const AtomicBool as *const ())) }
    }

    /// One poll of the future, so a regression is a failed assertion rather
    /// than a test that never returns.
    fn poll_once(file: &Arc<dyn FileLike>, events: PollEvents) -> Poll<LxResult<PollStatus>> {
        static WOKE: AtomicBool = AtomicBool::new(false);
        let waker = flag_waker(&WOKE);
        let mut cx = Context::from_waker(&waker);
        let mut fut = FileLike::async_poll(&**file, events);
        core::future::Future::poll(fut.as_mut(), &mut cx)
    }

    /// A terminal with nothing typed into it, through the `File` a process
    /// actually holds.
    fn a_terminal() -> Arc<dyn FileLike> {
        use crate::fs::pty::{alloc_ptmx, open_pts, PtyMaster};
        let master = alloc_ptmx(0);
        let id = master
            .downcast_ref::<PtyMaster>()
            .expect("alloc_ptmx gives a master")
            .pty_id();
        // The master is left alive on purpose: dropping it hangs the pair up,
        // and a hung-up terminal answers every poll at once for the wrong
        // reason. `core::mem::forget` rather than a binding, because
        // `Drop for PtyMaster` reaches into the global map.
        // `unlockpt(3)`: a new pair's slave does not open until then.
        let unlock = 0i32;
        master
            .io_control(
                crate::fs::ioctl::TIOCSPTLCK as u32,
                &unlock as *const i32 as usize,
            )
            .expect("unlockpt");
        core::mem::forget(master);
        let slave = open_pts(id).expect("the pair is registered");
        File::new(slave, OpenFlags::RDWR, String::from("/dev/pts/x"))
    }

    #[test]
    fn asking_a_terminal_about_writability_does_not_wait_for_something_to_read() {
        // The terminal is writable at once -- its output queue is empty -- and
        // nothing is queued to read. This used to park on `PtyReadFuture`,
        // which subscribes to the bus and re-checks `slave_read_ready`, so the
        // answer arrived when somebody typed, or never. The same wait is what
        // `sys_write` uses to hold a blocking writer until there is room.
        let f = a_terminal();
        assert!(!f.poll(PollEvents::IN).unwrap().read, "nothing typed");
        assert!(f.poll(PollEvents::OUT).unwrap().write, "room to print");
        match poll_once(&f, PollEvents::OUT) {
            Poll::Ready(Ok(s)) => assert!(s.write),
            other => panic!("parked on readability instead: {:?}", other.is_pending()),
        }
    }

    #[test]
    fn an_empty_fifo_keeps_its_own_answer_and_not_the_nodes() {
        // The FIFO case above the fast path says `read: meta.size > 0`, and the
        // ramfs node's own `poll` says a file is always readable. The order
        // decides which one a reader hears, and hearing "readable" over an
        // empty FIFO is the 0-byte read the FIFO case exists to stop.
        use rcore_fs::vfs::FileSystem;
        use rcore_fs_ramfs::RamFS;
        let fs = RamFS::new();
        let inode = fs
            .root_inode()
            .create("fifo", FileType::NamedPipe, 0o644)
            .unwrap();
        core::mem::forget(fs);
        assert!(inode.poll().unwrap().read, "the node says readable");
        let f: Arc<dyn FileLike> = File::new(inode, OpenFlags::RDWR, String::from("/fifo"));
        match poll_once(&f, PollEvents::IN) {
            Poll::Ready(Ok(s)) => assert!(!s.read, "empty, so not readable"),
            other => panic!("unexpected: pending={}", other.is_pending()),
        }
    }

    #[test]
    fn asking_about_readability_still_waits() {
        // The other half: the fast path must not answer a reader that has
        // nothing to read, or a blocking `read` turns into a spin.
        let f = a_terminal();
        assert!(
            poll_once(&f, PollEvents::IN).is_pending(),
            "a reader with nothing to read waits"
        );
    }
}

#[cfg(test)]
mod prefill_tests {
    //! What a page fault on a library costs the file system and the disk.
    //!
    //! A fault on a file mapping used to read its page and then the fifteen
    //! after it (`fault_around`) one `read_at` each: sixteen filesystem walks
    //! and, on the polled AHCI/NVMe drivers, one synchronous command per page
    //! before the block cache's read-ahead even started. `libxul.so` is
    //! ~150 MiB of that. Now the fault makes the whole window resident with
    //! ONE read (`VmObject::prefill` -> `FrameFiller::fill_range`), and these
    //! tests pin the count at every layer: the filler, the page cache behind
    //! `mmap`, and a real btrfs on a fake disk that counts its commands.
    use super::*;
    use alloc::vec;
    use alloc::vec::Vec;
    use core::sync::atomic::{AtomicUsize, Ordering};
    use lock::Mutex;
    use rcore_fs::vfs::Timespec;
    use zircon_object::vm::FrameFiller;

    /// A regular file whose byte at `i` is the low byte of its page number,
    /// that counts its reads and serves at most `per_call` bytes per read.
    struct CountingInode {
        size: usize,
        per_call: usize,
        reads: AtomicUsize,
        /// `(offset, len asked)` of every read, in order.
        log: Mutex<Vec<(usize, usize)>>,
    }

    impl CountingInode {
        fn new(size: usize, per_call: usize) -> Arc<Self> {
            Arc::new(Self {
                size,
                per_call,
                reads: AtomicUsize::new(0),
                log: Mutex::new(Vec::new()),
            })
        }
        fn reads(&self) -> usize {
            self.reads.load(Ordering::Relaxed)
        }
        fn log(&self) -> Vec<(usize, usize)> {
            self.log.lock().clone()
        }
    }

    fn page_byte(offset: usize) -> u8 {
        (offset / PAGE_SIZE) as u8
    }

    impl INode for CountingInode {
        fn read_at(&self, offset: usize, buf: &mut [u8]) -> rcore_fs::vfs::Result<usize> {
            self.reads.fetch_add(1, Ordering::Relaxed);
            self.log.lock().push((offset, buf.len()));
            if offset >= self.size {
                return Ok(0);
            }
            let n = buf.len().min(self.size - offset).min(self.per_call);
            for (i, b) in buf[..n].iter_mut().enumerate() {
                *b = page_byte(offset + i);
            }
            Ok(n)
        }
        fn write_at(&self, _offset: usize, _buf: &[u8]) -> rcore_fs::vfs::Result<usize> {
            Err(FsError::NotSupported)
        }
        fn poll(&self) -> rcore_fs::vfs::Result<PollStatus> {
            Ok(PollStatus {
                read: true,
                write: false,
                error: false,
                hangup: false,
            })
        }
        fn metadata(&self) -> rcore_fs::vfs::Result<Metadata> {
            Ok(Metadata {
                dev: 1,
                inode: 7,
                size: self.size,
                blk_size: 4096,
                blocks: self.size.div_ceil(512),
                atime: Timespec { sec: 0, nsec: 0 },
                mtime: Timespec { sec: 0, nsec: 0 },
                ctime: Timespec { sec: 0, nsec: 0 },
                type_: FileType::File,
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

    fn filler(inode: Arc<CountingInode>, file_offset: usize, max_len: usize) -> FileFrameFiller {
        FileFrameFiller::new(inode, file_offset, max_len)
    }

    /// The whole window in one read, and the bytes are the file's.
    #[test]
    fn fill_range_reads_a_window_with_one_read() {
        let inode = CountingInode::new(64 * PAGE_SIZE, usize::MAX);
        let f = filler(inode.clone(), 0, usize::MAX);
        let mut buf = vec![0u8; 16 * PAGE_SIZE];
        f.fill_range(3 * PAGE_SIZE, &mut buf);
        assert_eq!(inode.log(), vec![(3 * PAGE_SIZE, 16 * PAGE_SIZE)]);
        for page in 0..16 {
            assert_eq!(buf[page * PAGE_SIZE], (3 + page) as u8, "page {page}");
            assert_eq!(buf[page * PAGE_SIZE + PAGE_SIZE - 1], (3 + page) as u8);
        }
        // A single page is a single read of a page, as before.
        let mut one = vec![0u8; PAGE_SIZE];
        f.fill_page(9 * PAGE_SIZE, &mut one);
        assert_eq!(inode.log()[1], (9 * PAGE_SIZE, PAGE_SIZE));
        assert_eq!(one[0], 9);
    }

    /// An inode that serves short reads is read until the window is full,
    /// each read picking up where the last stopped: bytes land where they
    /// belong, never shifted.
    #[test]
    fn a_short_read_is_continued_not_taken_for_the_end() {
        let inode = CountingInode::new(64 * PAGE_SIZE, PAGE_SIZE + 100);
        let f = filler(inode.clone(), 0, usize::MAX);
        let mut buf = vec![0u8; 4 * PAGE_SIZE];
        f.fill_range(PAGE_SIZE, &mut buf);
        let log = inode.log();
        assert_eq!(log[0], (PAGE_SIZE, 4 * PAGE_SIZE));
        assert_eq!(log[1], (2 * PAGE_SIZE + 100, 3 * PAGE_SIZE - 100));
        assert_eq!(log.len(), 4);
        for (i, b) in buf.iter().enumerate() {
            assert_eq!(*b, page_byte(PAGE_SIZE + i), "byte {i}");
        }
    }

    /// The read stops at the end of the file, and at the mapping's own
    /// bound (`max_len`) counted from where the mapping starts in the file
    /// (`file_offset`): a 16-page window at the tail of a library must not
    /// ask the file system for bytes past EOF.
    #[test]
    fn fill_range_is_clipped_to_the_file_and_the_mapping() {
        let inode = CountingInode::new(5 * PAGE_SIZE, usize::MAX);
        let f = filler(inode.clone(), 0, usize::MAX);
        let mut buf = vec![0xffu8; 16 * PAGE_SIZE];
        f.fill_range(2 * PAGE_SIZE, &mut buf);
        assert_eq!(inode.log(), vec![(2 * PAGE_SIZE, 3 * PAGE_SIZE)]);
        assert_eq!(buf[3 * PAGE_SIZE - 1], 4, "last byte of the file");
        assert_eq!(buf[3 * PAGE_SIZE], 0xff, "past EOF is the caller's");
        // Entirely past the end: no read at all.
        f.fill_range(5 * PAGE_SIZE, &mut buf);
        assert_eq!(inode.reads(), 1);

        let inode = CountingInode::new(64 * PAGE_SIZE, usize::MAX);
        let f = filler(inode.clone(), 2 * PAGE_SIZE, 4 * PAGE_SIZE);
        let mut buf = vec![0u8; 16 * PAGE_SIZE];
        f.fill_range(0, &mut buf);
        assert_eq!(inode.log(), vec![(2 * PAGE_SIZE, 4 * PAGE_SIZE)]);
        assert_eq!(buf[0], 2, "VMO offset 0 is file page 2");
    }

    /// Through `mmap`'s own objects: `get_vmo` hands out a borrower over the
    /// per-inode page cache, and prefilling a window through the borrower
    /// costs the inode ONE read; the page fault's commits after it are hits.
    #[test]
    fn a_private_mapping_prefills_its_page_cache_with_one_read() {
        let _g = REGISTRY_TEST_LOCK.lock();
        let inode = CountingInode::new(64 * PAGE_SIZE, usize::MAX);
        let file = File::new(inode.clone(), OpenFlags::RDONLY, String::from("/libxul.so"));
        let vmo = FileLike::get_vmo(&*file, 0, 32 * PAGE_SIZE).unwrap();
        assert!(vmo.is_borrower());
        vmo.prefill(4, 16);
        assert_eq!(inode.log(), vec![(4 * PAGE_SIZE, 16 * PAGE_SIZE)]);
        for page in 4..20 {
            vmo.commit_page(page, zircon_object::vm::MMUFlags::READ)
                .unwrap();
        }
        assert_eq!(inode.reads(), 1, "the window's faults are hits");
        let mut b = [0u8; 1];
        vmo.read(19 * PAGE_SIZE, &mut b).unwrap();
        assert_eq!(b[0], 19);
        // The next page is outside the window: it is read, on its own.
        vmo.commit_page(20, zircon_object::vm::MMUFlags::READ)
            .unwrap();
        assert_eq!(inode.log()[1], (20 * PAGE_SIZE, PAGE_SIZE));
    }

    /// In-memory 512-byte-sector disk that counts the read commands it is
    /// given. On the polled AHCI/NVMe drivers each one is a synchronous
    /// round trip with one command in flight, so this, not the byte count,
    /// is what demand paging pays for.
    struct MockBlock {
        sectors: Mutex<Vec<u8>>,
        commands: AtomicUsize,
        /// `(sector, sectors)` of every read command, in order.
        log: Mutex<Vec<(usize, usize)>>,
    }

    impl MockBlock {
        fn new(bytes: usize) -> Arc<Self> {
            Arc::new(Self {
                sectors: Mutex::new(vec![0u8; bytes]),
                commands: AtomicUsize::new(0),
                log: Mutex::new(Vec::new()),
            })
        }
        fn commands(&self) -> usize {
            self.commands.load(Ordering::Relaxed)
        }
        fn reset(&self) {
            self.commands.store(0, Ordering::Relaxed);
            self.log.lock().clear();
        }
    }

    impl zcore_drivers::scheme::Scheme for MockBlock {
        fn name(&self) -> &str {
            "mockblock"
        }
    }

    impl zcore_drivers::scheme::BlockScheme for MockBlock {
        fn read_block(&self, block_id: usize, buf: &mut [u8]) -> zcore_drivers::DeviceResult {
            let start = block_id * 512;
            let d = self.sectors.lock();
            if buf.is_empty() || buf.len() % 512 != 0 || start + buf.len() > d.len() {
                return Err(zcore_drivers::DeviceError::InvalidParam);
            }
            buf.copy_from_slice(&d[start..start + buf.len()]);
            self.commands.fetch_add(1, Ordering::Relaxed);
            self.log.lock().push((block_id, buf.len() / 512));
            Ok(())
        }
        fn write_block(&self, block_id: usize, buf: &[u8]) -> zcore_drivers::DeviceResult {
            let start = block_id * 512;
            let mut d = self.sectors.lock();
            if buf.is_empty() || buf.len() % 512 != 0 || start + buf.len() > d.len() {
                return Err(zcore_drivers::DeviceError::InvalidParam);
            }
            d[start..start + buf.len()].copy_from_slice(buf);
            Ok(())
        }
        fn flush(&self) -> zcore_drivers::DeviceResult {
            Ok(())
        }
        fn block_count(&self) -> usize {
            self.sectors.lock().len() / 512
        }
    }

    /// `mkfs` writes straight into the disk's bytes, outside the count.
    struct Formatter(Arc<MockBlock>);

    impl btrfs::BlockDevice for Formatter {
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> btrfs::Result<()> {
            let d = self.0.sectors.lock();
            let o = offset as usize;
            buf.copy_from_slice(&d[o..o + buf.len()]);
            Ok(())
        }
        fn write_at(&self, offset: u64, buf: &[u8]) -> btrfs::Result<()> {
            let mut d = self.0.sectors.lock();
            let o = offset as usize;
            d[o..o + buf.len()].copy_from_slice(buf);
            Ok(())
        }
        fn sync(&self) -> btrfs::Result<()> {
            Ok(())
        }
        fn size(&self) -> u64 {
            self.0.sectors.lock().len() as u64
        }
    }

    fn mkfs_opts() -> btrfs::mkfs::MkfsOptions {
        let mut seed = 0x1234_5678_9abc_def0u64;
        let mut uuid = || {
            let mut u = [0u8; 16];
            for b in u.iter_mut() {
                seed = seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                *b = (seed >> 33) as u8;
            }
            u[6] = (u[6] & 0x0f) | 0x40;
            u[8] = (u[8] & 0x3f) | 0x80;
            u
        };
        btrfs::mkfs::MkfsOptions {
            label: String::from("libxul"),
            fsid: uuid(),
            chunk_uuid: uuid(),
            dev_uuid: uuid(),
            subvol_uuid: uuid(),
            now: (1_700_000_000, 0),
        }
    }

    /// The real chain, end to end: a btrfs on a disk that counts its
    /// commands, a `File` over it, the page cache `mmap` uses, and a window
    /// made resident through it. A cold 16-page window is one command, not
    /// sixteen page reads (which the block cache turns into two 4 KiB
    /// commands and then a megabyte of read-ahead).
    #[test]
    fn a_cold_window_of_a_library_on_btrfs_is_one_disk_command() {
        let _g = REGISTRY_TEST_LOCK.lock();
        use super::super::block_mount::MountBackend;
        use super::super::btrfs_mount::BtrfsMountFs;
        use rcore_fs::vfs::FileSystem;
        use zircon_object::vm::MMUFlags;

        const LIB_PAGES: usize = 2048; // 8 MiB
        let disk = MockBlock::new(32 * 1024 * 1024);
        btrfs::mkfs::format(&Formatter(disk.clone()), &mkfs_opts()).unwrap();
        let backend = MountBackend::Block(disk.clone());
        {
            let fs = BtrfsMountFs::open(&backend, false).unwrap();
            let lib = fs
                .root_inode()
                .create("libxul.so", FileType::File, 0o755)
                .unwrap();
            let mut chunk = vec![0u8; 64 * PAGE_SIZE];
            for at in (0..LIB_PAGES * PAGE_SIZE).step_by(chunk.len()) {
                for (i, b) in chunk.iter_mut().enumerate() {
                    *b = page_byte(at + i) ^ 0x5a;
                }
                assert_eq!(lib.write_at(at, &chunk).unwrap(), chunk.len());
            }
            lib.sync_all().unwrap();
            fs.sync().unwrap();
        }

        // A fresh mount: nothing of the file in any cache.
        let fs = BtrfsMountFs::open(&backend, true).unwrap();
        let lib = fs.root_inode().find("libxul.so").unwrap();
        assert_eq!(lib.metadata().unwrap().size, LIB_PAGES * PAGE_SIZE);
        let file = File::new(lib, OpenFlags::RDONLY, String::from("/usr/lib/libxul.so"));
        let vmo = FileLike::get_vmo(&*file, 0, LIB_PAGES * PAGE_SIZE).unwrap();
        // The first touch of a file pays for its extent walk too; the fault
        // in the middle of the library is the steady state.
        vmo.prefill(0, 16);
        disk.reset();

        vmo.prefill(1024, 16);
        assert_eq!(
            disk.commands(),
            1,
            "one 64 KiB command for the window: {:?}",
            disk.log.lock()
        );
        assert_eq!(disk.log.lock()[0].1, 16 * PAGE_SIZE / 512);
        // The commits the fault then makes are hits, and carry the file.
        for page in 1024..1040 {
            vmo.commit_page(page, MMUFlags::READ).unwrap();
        }
        assert_eq!(disk.commands(), 1);
        let mut b = [0u8; 2];
        vmo.read(1039 * PAGE_SIZE + PAGE_SIZE - 2, &mut b).unwrap();
        assert_eq!(b, [page_byte(1039 * PAGE_SIZE) ^ 0x5a; 2]);

        // The old way, for the record: the same window page by page.
        disk.reset();
        for page in 1536..1552 {
            vmo.commit_page(page, MMUFlags::READ).unwrap();
        }
        assert!(
            disk.commands() > 1,
            "page by page was {} commands",
            disk.commands()
        );
    }
}

#[cfg(test)]
mod shared_vmo_registry_tests;

#[cfg(test)]
mod terminal_subscription_tests {
    //! A terminal fd must answer `subscribe_readiness` with a subscription.
    //!
    //! This is the arm that decides whether a `poll(stdin)` is "covered": an
    //! fd that answers `None` keeps the 4 ms re-scan backstop for the whole
    //! set, and every one of those re-scans polls the xHCI. A VT answered
    //! `None` until this arm existed, which on an idle machine was 244 of the
    //! 353 wakeups a second -- about 19,5 % of a host core doing nothing.

    use super::*;
    use core::task::{RawWaker, RawWakerVTable, Waker};

    fn dummy_waker() -> Waker {
        fn raw(_: *const ()) -> RawWaker {
            unsafe fn clone(p: *const ()) -> RawWaker {
                raw(p)
            }
            unsafe fn nop(_: *const ()) {}
            RawWaker::new(
                core::ptr::null(),
                &RawWakerVTable::new(clone, nop, nop, nop),
            )
        }
        unsafe { Waker::from_raw(raw(core::ptr::null())) }
    }

    /// A `/dev/ttyN` fd.
    #[test]
    fn a_vt_terminal_is_subscribable() {
        let f = File::new(
            super::super::stdio::vt_stdin(0),
            OpenFlags::RDONLY,
            String::from("/dev/tty1"),
        );
        assert!(
            f.subscribe_readiness(PollEvents::IN, &dummy_waker())
                .is_some(),
            "a terminal that cannot park a waker holds the whole poll set at the 4 ms backstop"
        );
    }

    /// `/dev/tty0` and `/dev/console` are a `CurrentVtTty`, a different inode
    /// type -- but its `as_any_ref` delegates to the inner `Stdin`, so the one
    /// arm covers both. Pinned here because that delegation is the only reason
    /// it does, and it is not visible at the dispatch.
    #[test]
    fn the_current_vt_control_node_is_subscribable_too() {
        let f = File::new(
            super::super::stdio::current_vt_tty(),
            OpenFlags::RDONLY,
            String::from("/dev/console"),
        );
        assert!(
            f.subscribe_readiness(PollEvents::IN, &dummy_waker())
                .is_some(),
            "/dev/console is where an init shell's stdin usually points"
        );
    }
}

#[cfg(test)]
mod enospc_report_tests {
    //! The filter that keeps a full disk from flooding the console: one
    //! report per distinct path, for the first few paths only. Nothing
    //! reached it before, because `report_enospc` only logs -- a mutant in
    //! any of its three decisions survived the whole suite.

    use super::*;

    fn fresh_table() -> [AtomicU64; ENOSPC_SLOTS] {
        [const { AtomicU64::new(0) }; ENOSPC_SLOTS]
    }

    fn occupied(table: &[AtomicU64]) -> usize {
        table
            .iter()
            .filter(|s| s.load(Ordering::Relaxed) != 0)
            .count()
    }

    /// Zero is the free marker of the slot table, so a key may never be
    /// zero, and the low bit is what guarantees it whatever the hash came
    /// out. Without it a path that hashed to zero would read as already
    /// present in every free slot: the one file that filled the disk would
    /// be the one file never named, which is the whole point of the report.
    #[test]
    fn a_key_can_never_be_the_zero_that_marks_a_free_slot() {
        for path in [
            "",
            "/",
            "/dev/null",
            "/var/log/messages",
            "/var/log/eclipse/journal.log",
            "/home/moebius/.cache/mozilla/firefox/blob",
        ] {
            let key = enospc_key(path);
            assert_ne!(key, 0, "{:?} would read as a free slot", path);
            assert_eq!(key & 1, 1, "{:?} must carry the low bit", path);
        }
        // And that is why it matters: a zero key cannot be claimed at all,
        // not even in an empty table.
        let table = fresh_table();
        assert!(
            !claim_enospc_slot(&table, 0),
            "zero means free, so it can never be a key"
        );
        assert_eq!(occupied(&table), 0, "and it claimed nothing");
    }

    /// The multiplier has to be invertible mod 2^64, which for a power-of-two
    /// modulus means odd. With an even one the fold's step stops being
    /// injective -- two paths that had reached states differing only in the
    /// top bit merge from there on and share a slot, so one of the two files
    /// is never named however different the paths are.
    #[test]
    fn the_multiplier_of_the_hash_has_to_be_invertible() {
        assert_eq!(
            ENOSPC_FNV_PRIME & 1,
            1,
            "an even multiplier is not injective mod 2^64"
        );
        let step = |h: u64| (h ^ b'/' as u64).wrapping_mul(ENOSPC_FNV_PRIME);
        let states = [
            0u64,
            1,
            2,
            u64::MAX,
            1 << 63,
            (1 << 63) + 1,
            ENOSPC_FNV_BASIS,
        ];
        for (i, &a) in states.iter().enumerate() {
            for &b in &states[i + 1..] {
                assert_ne!(
                    step(a),
                    step(b),
                    "{:#x} and {:#x} merged into one state",
                    a,
                    b
                );
            }
        }
    }

    /// A writer that keeps retrying the same write is the normal shape of a
    /// full disk, and it must not use up the budget of the others: one slot
    /// for the path, and the report once.
    #[test]
    fn the_same_file_is_reported_once_however_often_the_write_retries() {
        let table = fresh_table();
        let key = enospc_key("/var/log/eclipse/journal.log");
        assert!(claim_enospc_slot(&table, key), "the first refused write");
        for n in 0..6 {
            assert!(
                !claim_enospc_slot(&table, key),
                "retry {} is not a new file",
                n
            );
        }
        assert_eq!(occupied(&table), 1, "and it spent exactly one slot");
    }

    /// Distinct paths each get a slot, and when the table is full the report
    /// stops: that is what bounds the flood. The budget is more than one on
    /// purpose, because naming only the first file to fail says nothing
    /// about which one filled the disk.
    #[test]
    fn the_budget_is_spent_on_distinct_files_and_then_it_is_gone() {
        assert!(ENOSPC_SLOTS > 1, "one name is not an answer");
        let table = fresh_table();
        for i in 0..ENOSPC_SLOTS {
            let path = alloc::format!("/var/log/app-{i}.log");
            assert!(claim_enospc_slot(&table, enospc_key(&path)), "{}", path);
        }
        assert_eq!(occupied(&table), ENOSPC_SLOTS, "every slot taken");
        assert!(
            !claim_enospc_slot(&table, enospc_key("/tmp/one-too-many")),
            "the table is full and the budget is gone"
        );
    }

    /// Two scans of the table on every refused write, with the filesystem
    /// locks held, so the whole table has to be one cache line.
    #[test]
    fn the_whole_table_is_one_cache_line() {
        assert!(
            ENOSPC_SLOTS * core::mem::size_of::<u64>() <= 64,
            "{} slots do not fit in one cache line, so each scan is several misses",
            ENOSPC_SLOTS
        );
    }

    /// Two log files in the same directory are two files: a long shared
    /// prefix is what real paths look like, and the slot is keyed by the
    /// hash alone.
    #[test]
    fn two_files_in_the_same_directory_do_not_share_a_slot() {
        let table = fresh_table();
        let a = "/var/log/eclipse/session/attempt-a.log";
        let b = "/var/log/eclipse/session/attempt-b.log";
        assert_ne!(enospc_key(a), enospc_key(b), "same key for two files");
        assert!(claim_enospc_slot(&table, enospc_key(a)));
        assert!(
            claim_enospc_slot(&table, enospc_key(b)),
            "the second file is still worth naming"
        );
        assert_eq!(occupied(&table), 2);
    }
}
