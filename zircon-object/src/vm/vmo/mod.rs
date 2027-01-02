use {
    self::{paged::*, physical::*, slice::*},
    super::*,
    crate::object::*,
    alloc::{
        sync::{Arc, Weak},
        vec::Vec,
    },
    bitflags::bitflags,
    core::ops::Deref,
    core::sync::atomic::{AtomicUsize, Ordering},
    kernel_hal::CachePolicy,
    lock::{Mutex, MutexGuard},
};

mod paged;

pub use paged::{
    cow_tree_stats, dirty_pages_enabled, family_lock_held_here, file_read_stats,
    mapping_list_stats, set_dirty_pages, unlocked_fill_stats,
};
mod physical;
mod runs;
pub use runs::RunSource;
mod slice;
mod watched;

pub use watched::{Keeper, Watched};

kcounter!(VMO_PAGE_ALLOC, "vmo.page_alloc");
kcounter!(VMO_PAGE_DEALLOC, "vmo.page_dealloc");

/// The amount of memory committed to VMOs.
pub fn vmo_page_bytes() -> usize {
    (VMO_PAGE_ALLOC.get() - VMO_PAGE_DEALLOC.get()) * PAGE_SIZE
}

/// A lazy backing source for a paged VMO (demand paging).
///
/// Lets a file-backed `mmap` be paged in on demand: instead of eagerly reading
/// the whole file into the VMO at map time (which, for a ~150 MiB library like
/// `libLLVM.so` pulled in by `perf`, stalls the machine reading hundreds of MiB
/// synchronously), each page is read from the source the first time it is
/// committed — i.e. on the page fault that first touches it. A process only
/// pays for the pages it actually uses.
pub trait FrameFiller: Send + Sync {
    /// Number of source bytes available from the start of the VMO. Pages whose
    /// start offset is `>= source_len()` are plain zero pages (e.g. the BSS tail
    /// of a file mapping that extends past end-of-file).
    fn source_len(&self) -> usize;

    /// Fill `buf` (exactly one page) with the source bytes starting at byte
    /// `offset` within the VMO. The buffer is pre-zeroed; any bytes past
    /// `source_len()` must be left as zero.
    fn fill_page(&self, offset: usize, buf: &mut [u8]);

    /// Fill `buf` (a whole number of pages, page-aligned `offset`) with the
    /// source bytes starting at byte `offset`, in as few source reads as the
    /// source can manage. Same contract as [`fill_page`](Self::fill_page) for
    /// the bytes past `source_len()`.
    ///
    /// This is what a fault-around cluster calls: sixteen `fill_page`s over a
    /// file mapping are sixteen reads that each walk the filesystem and the
    /// block cache on their own, and on the polled disk drivers the first ones
    /// are one synchronous device command each. A source that can read a
    /// range at once overrides this; the default is the page-by-page loop.
    fn fill_range(&self, offset: usize, buf: &mut [u8]) {
        let page = crate::vm::PAGE_SIZE;
        for (i, chunk) in buf.chunks_mut(page).enumerate() {
            self.fill_page(offset + i * page, chunk);
        }
    }

    /// Where the FILE this source reads ends, in bytes from the start of the
    /// object, for a source past whose end a user access is `SIGBUS` (a file
    /// mapping, `VM_FAULT_SIGBUS` from `filemap_fault`); `None` for one past
    /// whose end memory reads as zeros, or when the size could not be asked.
    fn eof(&self) -> Option<usize> {
        None
    }

    /// [`fill_page`](Self::fill_page), and whether the source could read
    /// it: `false` (a read error, a block that failed its check) leaves the
    /// page out of the object and the fault `SIGBUS`, as `filemap_fault`'s
    /// `VM_FAULT_SIGBUS` after a failed read.
    fn fill_page_checked(&self, offset: usize, buf: &mut [u8]) -> bool {
        self.fill_page(offset, buf);
        true
    }

    /// [`fill_range`](Self::fill_range), and whether the source could read
    /// all of it.
    fn fill_range_checked(&self, offset: usize, buf: &mut [u8]) -> bool {
        self.fill_range(offset, buf);
        true
    }

    /// Whether a store into the page at byte `offset` may be made: `false`
    /// when the file could not give it room on its volume (`page_mkwrite`
    /// failing), and a write fault there is `SIGBUS`.
    fn may_write(&self, _offset: usize) -> bool {
        true
    }

    /// The source itself, for its owner to recognise: a page cache asks its
    /// own source which file it reads, when every other handle on that file
    /// is gone.
    fn as_any(&self) -> Option<&dyn core::any::Any> {
        None
    }
}

/// Virtual Memory Object Trait
#[allow(clippy::len_without_is_empty)]
pub trait VMObjectTrait: Sync + Send {
    /// Read memory to `buf` from VMO at `offset`.
    fn read(&self, offset: usize, buf: &mut [u8]) -> ZxResult;

    /// Write memory from `buf` to VMO at `offset`.
    fn write(&self, offset: usize, buf: &[u8]) -> ZxResult;

    /// Resets the range of bytes in the VMO from `offset` to `offset+len` to 0.
    fn zero(&self, offset: usize, len: usize) -> ZxResult;

    /// Get the length of VMO.
    fn len(&self) -> usize;

    /// Set the length of VMO.
    fn set_len(&self, len: usize) -> ZxResult;

    /// Commit a page.
    fn commit_page(&self, page_idx: usize, flags: MMUFlags) -> ZxResult<PhysAddr>;

    /// [`commit_page`](Self::commit_page), but without reading anything
    /// from a backing source: `None` when the page would have to be read
    /// first. A borrower asks its page cache this with its own family lock
    /// held, and brings the page in with no lock held when the answer is
    /// `None`.
    fn try_commit_page(&self, page_idx: usize, flags: MMUFlags) -> ZxResult<Option<PhysAddr>> {
        self.commit_page(page_idx, flags).map(Some)
    }

    /// The frames a read fault on each page from `first` on would get,
    /// written to `out`, and how many: up to the first page that is not
    /// simply there, which the caller asks for on its own
    /// ([`fault_past_eof`](Self::fault_past_eof), then
    /// [`commit_page`](Self::commit_page)). `0` is always a right answer.
    fn resident_run(&self, _first: usize, _out: &mut [PhysAddr]) -> usize {
        0
    }

    /// The backing source may have changed where this object has no page
    /// yet (a `write(2)` to the file, after the inode has the bytes): a page
    /// being read from the source right now with no lock held is read again.
    fn note_source_change(&self) {}

    /// Commit pages with an external function f.
    /// the vmo is internally locked before it calls f,
    /// allowing `VmMapping` to avoid deadlock
    #[allow(clippy::type_complexity)]
    fn commit_pages_with(
        &self,
        f: &mut dyn FnMut(&mut dyn FnMut(usize, MMUFlags) -> ZxResult<PhysAddr>) -> ZxResult,
    ) -> ZxResult;

    /// Commit allocating physical memory.
    fn commit(&self, offset: usize, len: usize) -> ZxResult;

    /// Best effort: make the pages `[page_idx, page_idx + pages)` of a
    /// demand-paged object resident from its backing source with ONE source
    /// read for the whole run of missing pages, so that the `commit_page`s
    /// that follow (a page fault and its fault-around) hit. A borrower forwards
    /// to the page cache it borrows from. Never fails and never maps anything:
    /// a page it did not fill is simply left for `commit_page`, which reads it
    /// on its own as before. A no-op on objects with no backing source.
    fn prefill(&self, _page_idx: usize, _pages: usize) {}

    /// [`prefill`](Self::prefill) with the bytes already in hand: `data`,
    /// whole pages of the backing source from page `page_idx` on, becomes the
    /// pages of that run that are not resident yet. For a caller that reads
    /// the source itself -- where it can wait, and can tell a read that
    /// failed from zeros -- and leaves the object's lock out of the read.
    /// Pages already resident keep what they hold. A no-op on objects with
    /// no backing source.
    fn supply(&self, _page_idx: usize, _data: &[u8]) {}

    /// Decommit allocated physical memory.
    fn decommit(&self, offset: usize, len: usize) -> ZxResult;

    /// Create a child VMO.
    fn create_child(&self, offset: usize, len: usize) -> ZxResult<Arc<dyn VMObjectTrait>>;

    /// Append a mapping to the VMO's mapping list.
    fn append_mapping(&self, _mapping: Weak<VmMapping>) {}

    /// Remove a mapping from the VMO's mapping list.
    fn remove_mapping(&self, _mapping: Weak<VmMapping>) {}

    /// The live mappings of this object when it is private anonymous memory:
    /// paged RAM with no COW parent, no backing file, no borrowed page cache,
    /// not contiguous and nothing pinned. Then a page no mapping shows is a
    /// page nobody can ever read again, and its frame may go back to the
    /// allocator (see [`VmObject::discard_unseen`]). `None` for every other
    /// object, which keeps its frames.
    fn private_anon_mappings(&self) -> Option<Vec<Arc<VmMapping>>> {
        None
    }

    /// Whether this object is demand-paged from a file or memfd (it has a
    /// `FrameFiller` source). Such an object is a shared page cache: other
    /// mappings and `read(2)` see its pages, so they are never zeroed by one
    /// mapping's `madvise` and a read fault never maps the global zero page.
    fn is_file_backed(&self) -> bool {
        false
    }

    /// The source this object is demand-paged from, if it has one.
    fn frame_source(&self) -> Option<Arc<dyn FrameFiller>> {
        None
    }

    /// Whether any live mapping of this object passes `pred`. Objects that
    /// keep no list of their mappings answer `false`.
    fn any_mapping(&self, _pred: &dyn Fn(&VmMapping) -> bool) -> bool {
        false
    }

    /// Let go of the pages `[page_idx, page_idx + count)` (to the end for
    /// a count past it) and take them from the page tables that map them,
    /// so the next use asks again: what a truncation or a punched hole does
    /// to the mappings of a hugetlbfs file (see `runs.rs`). Other objects
    /// ignore it.
    fn forget_range(&self, _page_idx: usize, _count: usize) {}

    /// After an unmap: let go of what of pages `[first, end)` no mapping
    /// shows any more, when the object may (see `runs.rs`). `true` when it
    /// took the question; other objects answer `false`.
    fn forget_unseen(&self, _first: usize, _end: usize) -> bool {
        false
    }

    /// Have every page now, without counting it as used (see `runs.rs`):
    /// what a mapping made with its pages to come takes once it is in.
    fn fill_runs(&self) -> ZxResult {
        Ok(())
    }

    /// Whether this object borrows clean pages from a file page cache (the
    /// `MAP_PRIVATE` file-mapping shape).
    fn is_borrower(&self) -> bool {
        false
    }

    /// For a borrower ([`is_borrower`](Self::is_borrower)): the page cache,
    /// the cache offset of this object's first byte, and where the window
    /// it may see in the cache ends.
    fn borrowed_window(&self) -> Option<(Arc<VmObject>, usize, usize)> {
        None
    }

    /// Whether a user fault on page `page_idx` is past the end of the file
    /// this object maps, and so `SIGBUS` rather than a page
    /// ([`FrameFiller::eof`]).
    fn fault_past_eof(&self, _page_idx: usize) -> bool {
        false
    }

    /// Whether a write fault on page `page_idx` is refused by the file this
    /// object maps, for want of room for the store ([`FrameFiller::may_write`]):
    /// `SIGBUS`.
    fn fault_write_refused(&self, _page_idx: usize) -> bool {
        false
    }

    /// Take `WRITE` out of every page-table entry that maps this object,
    /// keeping each mapping's own permission: the next store through any of
    /// them faults again and is asked [`fault_write_refused`](Self::fault_write_refused).
    /// What `swapon` needs of a file's shared mappings, made writable before
    /// the file became swap.
    fn remove_write_all(&self) {}

    /// Keep the set of the pages stored into since their last writeback
    /// (`vmo/paged/dirty.rs`): a file's page cache, from its creation.
    fn start_dirty_tracking(&self) {}

    /// Whether this object keeps that set: its pages are then mapped
    /// writable only once marked ([`mark_dirty`](Self::mark_dirty)).
    /// Lock-free.
    fn tracks_dirty(&self) -> bool {
        false
    }

    /// Pages `[first, end)` were, or are about to be, stored into.
    fn mark_dirty(&self, _first: usize, _end: usize) {}

    /// Whether `page` is in the set; `true` when no set is kept.
    fn is_dirty(&self, _page: usize) -> bool {
        true
    }

    /// No set any more (something stores into the frames past every page
    /// table): each writeback compares every page with the file again.
    fn stop_dirty_tracking(&self) {}

    /// For a writeback: empty the set into runs `(first page, count)` below
    /// page `limit`, with `WRITE` taken away from every mapping of them
    /// before this returns, so a store from then on marks its page again.
    /// With `leave`, or on an object told [`keep_dirty`](Self::keep_dirty),
    /// the runs only: the set and the entries stay as they are. `None` when
    /// no set is kept: every page may differ.
    fn take_dirty(&self, _limit: usize, _leave: bool) -> Option<Vec<(usize, usize)>> {
        None
    }

    /// Writebacks leave the set and `WRITE` as they are (a file in memory:
    /// `vmo/paged/dirty.rs`).
    fn keep_dirty(&self) {}

    /// [`write`](Self::write) of bytes the object's file already holds (the
    /// copy of a `write(2)` into its page cache): the pages are not marked.
    fn write_mirror(&self, offset: usize, buf: &[u8]) -> ZxResult {
        self.write(offset, buf)
    }

    /// Move the committed pages of `first..end` that nothing pins out to the
    /// swap store ([`crate::vm::swap`]), taking them out of every mapping:
    /// how many went. The next touch brings each back. Only a plain
    /// anonymous object has pages to give; the rest answer 0.
    fn swap_out(&self, _first: usize, _end: usize) -> ZxResult<usize> {
        Ok(0)
    }

    /// Pages of this object out in swap.
    fn swapped_pages(&self) -> usize {
        0
    }

    /// Every page of this object out in swap back in memory: `NO_MEMORY`
    /// when one found no frame (those before it are back).
    fn swap_in_all(&self) -> ZxResult {
        Ok(())
    }

    /// Pages of this object in memory: [`Self::committed_pages_in_range`]
    /// over the whole object, in one step where it can be counted so.
    fn resident_pages(&self) -> usize {
        self.committed_pages_in_range(0, self.len() / PAGE_SIZE)
    }

    /// Up to `want` pages that no mapping touched since the last sweep out
    /// to swap, sweeping on from where the last one stopped: (pages that
    /// went, pages looked at). A page touched since is left, and looks idle
    /// to the next sweep unless touched again (a clock, Linux's
    /// second chance on the inactive list).
    fn swap_out_idle(&self, _want: usize) -> ZxResult<(usize, usize)> {
        Ok((0, 0))
    }

    /// The file this object caches is now `len` bytes long (a truncate).
    fn note_eof(&self, _len: usize) {}

    /// `is_file_backed() || is_borrower()`, asked once: the page-fault path
    /// wants exactly this, and an object that keeps both under one lock can
    /// answer it with one acquisition instead of two. A hint: it may stay
    /// true after the source has moved away (prefill then finds nothing).
    fn is_file_backed_or_borrower(&self) -> bool {
        self.is_file_backed() || self.is_borrower()
    }

    /// Mark the object as shared between address spaces (Linux `MAP_SHARED`
    /// anonymous memory across `fork`, or a file/memfd page cache): a read
    /// fault must then commit a real page, because a PTE to the global zero
    /// page in one mapping would never see a later write made through
    /// another; and `madvise(DONTNEED)` from one mapping must not touch the
    /// pages.
    fn set_shared(&self) {}

    /// Whether [`set_shared`](Self::set_shared) was called.
    fn is_shared(&self) -> bool {
        false
    }

    /// A mapping of a borrower of this page cache, with the cache page its
    /// page 0 borrows. The cache unmaps it when it decommits those pages.
    fn register_borrower_mapping(&self, _mapping: Weak<VmMapping>, _base_page: usize) {}

    /// Complete the VmoInfo.
    fn complete_info(&self, info: &mut VmoInfo);

    /// Get the cache policy.
    fn cache_policy(&self) -> CachePolicy;

    /// Set the cache policy.
    fn set_cache_policy(&self, policy: CachePolicy) -> ZxResult;

    /// Count committed pages of the VMO.
    fn committed_pages_in_range(&self, start_idx: usize, end_idx: usize) -> usize;

    /// Pin the given range of the VMO.
    fn pin(&self, _offset: usize, _len: usize) -> ZxResult {
        Err(ZxError::NOT_SUPPORTED)
    }

    /// Unpin the given range of the VMO.
    fn unpin(&self, _offset: usize, _len: usize) -> ZxResult {
        Err(ZxError::NOT_SUPPORTED)
    }

    /// Returns true if the object is backed by a contiguous range of physical memory.
    fn is_contiguous(&self) -> bool {
        false
    }

    /// Returns true if the object is backed by RAM.
    fn is_paged(&self) -> bool {
        false
    }

    /// Returns true if the object is a fixed window onto a specific physical
    /// range (device/BAR/contiguous buffer shared via `new_physical`), as
    /// opposed to owned RAM. Such an object must be SHARED across `fork`, never
    /// copied: it has no per-process contents, and eager-copying a device range
    /// page-by-page can wedge the machine.
    fn is_physical(&self) -> bool {
        false
    }

    /// Returns true if the object fills untouched pages lazily from a backing
    /// source (a file-backed mapping). Used to decide whether fault-around
    /// pre-commit is worthwhile.
    fn is_demand_paged(&self) -> bool {
        false
    }

    /// Physical address of `page_idx` IF it is already committed — WITHOUT
    /// committing it. Used by the lazy fork map: only committed pages get PTEs
    /// installed eagerly; untouched pages stay unmapped and demand-fault later
    /// (zero-fill or backing-source fill), exactly like the parent's did.
    /// Default `None` means "treat every page as uncommitted".
    fn committed_paddr(&self, _page_idx: usize) -> Option<PhysAddr> {
        None
    }

    /// How many objects hold the frame of committed page `page_idx`: 1 for
    /// one of its own, more for one a flat copy-on-write fork shares, 0
    /// when the page is not committed (or the object does not say).
    fn frame_holders(&self, _page_idx: usize) -> usize {
        0
    }

    /// The committed pages of `start..end`, in order, as `(page, paddr,
    /// shared)` into `out` until it is full: how many it holds, and the page
    /// to go on from (`end` when there is nothing left). One look at the
    /// object for many pages, where [`committed_paddr`](Self::committed_paddr)
    /// takes its lock for each. Never commits.
    ///
    /// `shared`: a frame a flat copy-on-write fork shares with another
    /// object, which must be mapped without `WRITE` (a write copies it);
    /// one that [`committed_paddr`](Self::committed_paddr) does not answer for.
    fn committed_paddrs(
        &self,
        start: usize,
        end: usize,
        out: &mut [(usize, PhysAddr, bool)],
    ) -> (usize, usize) {
        let mut n = 0;
        let mut at = start;
        while at < end && n < out.len() {
            if let Some(paddr) = self.committed_paddr(at) {
                out[n] = (at, paddr, false);
                n += 1;
            }
            at += 1;
        }
        (n, at)
    }

    /// Independent copy for Linux `fork`: committed pages are copied eagerly;
    /// pages never touched by the parent stay lazy in the child (refilled from
    /// the same backing source, or demand-zero). Implementations that cannot
    /// guarantee those semantics return `NOT_SUPPORTED` and the caller falls
    /// back to an eager full copy.
    ///
    /// `racing_writers`: other threads may be storing to the object's pages
    /// through their PTEs while it is copied; they have to be stopped first,
    /// or a page is copied half before and half after their stores.
    fn fork_copy(&self, _racing_writers: bool) -> ZxResult<Arc<dyn VMObjectTrait>> {
        Err(ZxError::NOT_SUPPORTED)
    }

    /// [`fork_copy`](Self::fork_copy) that shares the committed frames
    /// copy-on-write instead of copying them (`vmo/paged/flat_cow.rs`).
    fn fork_share(&self) -> ZxResult<Arc<dyn VMObjectTrait>> {
        Err(ZxError::NOT_SUPPORTED)
    }

    /// Sequence for fork/COW publication windows that must force racing write
    /// faults to retry before they install a writable PTE.
    fn cow_fault_seq(&self) -> u64 {
        0
    }

    /// Decommit generation as `(begin, end)`: two counters that only grow,
    /// with `begin` bumped before any frame of this object is released and
    /// `end` once every PTE pointing at those frames is gone. Objects that
    /// never release a frame under the caller's feet leave it at `(0, 0)`.
    ///
    /// Callers do not use this directly: see [`VmObject::decommit_snapshot`].
    fn decommit_seq(&self) -> (u64, u64) {
        (0, 0)
    }

    /// If contiguous, transmute vmo to a mutable buffer
    fn as_mut_buf(&self) -> ZxResult<(MutexGuard<'_, ()>, &mut [u8])> {
        Err(ZxError::NOT_SUPPORTED)
    }

    /// Mark as not contiguous
    fn unset_contiguous(&self) {}
}

/// What [`VmObject::discard_unseen`] did with a range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Discard {
    /// The frames went back to the allocator; the pages read as zero.
    Done,
    /// Another mapping still shows every page of the range: left alone.
    Seen,
    /// A zircon-style clone (a `FORKCOW` child) reads through this object:
    /// its frames stay, and the caller zeroes its own view with the
    /// copy-on-write aware [`VMObjectTrait::zero`].
    Cloned,
    /// Not private anonymous memory, or a page is pinned: left alone.
    Refused,
}

/// Virtual memory containers
///
/// ## SYNOPSIS
///
/// A Virtual Memory Object (VMO) represents a contiguous region of virtual memory
/// that may be mapped into multiple address spaces.
pub struct VmObject {
    base: KObjectBase,
    _counter: CountHelper,
    /// Backing kind, for the per-kind accounting `/proc/memhogs` reports.
    kind: VmoKind,
    /// Bytes this object contributed to `VMO_BYTES` at creation, subtracted
    /// verbatim on drop. Stored rather than recomputed via `self.trait_.len()`
    /// because `len()` takes the family lock — and `Drop for VmObject` can run
    /// INLINE while that very lock is already held (a last-strong-ref VMO dying
    /// inside `commit_page_internal`, whose family lock this CPU holds), so
    /// calling `len()` there re-acquires a non-reentrant ticket lock and
    /// self-deadlocks the CPU. Immutable after construction; `set_len` does not
    /// re-account `VMO_BYTES`, so this stays exactly the value that was added.
    accounted_bytes: usize,
    resizable: bool,
    /// `true` for objects with Linux `MAP_SHARED` semantics: `fork` must hand
    /// the child a mapping over the SAME object, never a copy. Set once when
    /// the mapping is established (anonymous MAP_SHARED, shared file mappings,
    /// SysV shm segments) and read by `clone_map`. An `AtomicBool` rather than
    /// a field of `inner` because `clone_map` reads it with no other reason to
    /// take the object lock.
    share_on_fork: core::sync::atomic::AtomicBool,
    /// `true` for the object of a Linux `mmap(MAP_PRIVATE | MAP_ANONYMOUS)`,
    /// and only for it: nothing but its mappings reaches it (no handle, no
    /// file, no loader keeping it to map again), so a page none of them
    /// shows can never be read again and its frame may go back
    /// ([`VmObject::discard_unseen`]). Every other object -- an ELF image,
    /// a handle's VMO a process can map or read later -- keeps its frames.
    anon_private: core::sync::atomic::AtomicBool,
    /// Byte offset into the backing FILE at which this object's contents
    /// start. A private file mapping bakes the `mmap` offset into its
    /// demand-paging source and maps the object at `vmo_offset == 0`, so
    /// without this the mapping alone cannot say which part of the file it
    /// shows: `/proc/<pid>/maps` and the crash reports' `lib+offset` would
    /// name the offset within the mapped segment, not within the file, and
    /// `addr2line` on the host would resolve the wrong function. Zero for
    /// anonymous objects and for whole-file objects mapped at an offset.
    file_offset: core::sync::atomic::AtomicUsize,
    unbounded: bool,
    trait_: Arc<dyn VMObjectTrait>,
    inner: Mutex<VmObjectInner>,
}

impl_kobject!(VmObject);
define_count_helper!(VmObject);

#[derive(Default)]
struct VmObjectInner {
    parent: Weak<VmObject>,
    children: Vec<Weak<VmObject>>,
    mapping_count: usize,
    content_size: usize,
}

/// What a VMO is backed by. Bookkeeping only -- it exists so `/proc/memhogs`
/// can say WHICH kind of object is holding physical memory when no process
/// accounts for it, which is the difference between a DRM buffer pool and an
/// orphaned file mapping and needs opposite fixes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum VmoKind {
    /// Ordinary demand-zero pages.
    Paged,
    /// Demand-paged from a `FrameFiller` (a file mapping).
    PagedSource,
    /// A window onto physical memory this VMO does not own.
    Physical,
    /// Physically contiguous pages (DRM/dumb buffers, DMA).
    Contiguous,
    /// A child or slice of another VMO.
    Child,
}

const VMO_KINDS: usize = 5;
static VMO_LIVE: [AtomicUsize; VMO_KINDS] = [
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
];
static VMO_BYTES: [AtomicUsize; VMO_KINDS] = [
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
];

/// Record a newly created VMO and hand its kind back for the struct field.
fn account_new(kind: VmoKind, bytes: usize) -> VmoKind {
    let i = kind_index(kind);
    VMO_LIVE[i].fetch_add(1, Ordering::Relaxed);
    VMO_BYTES[i].fetch_add(bytes, Ordering::Relaxed);
    kind
}

fn kind_index(kind: VmoKind) -> usize {
    match kind {
        VmoKind::Paged => 0,
        VmoKind::PagedSource => 1,
        VmoKind::Physical => 2,
        VmoKind::Contiguous => 3,
        VmoKind::Child => 4,
    }
}

/// Live VMO count and total declared size per kind, as
/// `[(kind, live, bytes); 5]`. Plain atomics, so it is safe to read from any
/// context -- unlike anything that walks the VMAR tree.
pub fn vmo_stats() -> [(VmoKind, usize, usize); VMO_KINDS] {
    let kinds = [
        VmoKind::Paged,
        VmoKind::PagedSource,
        VmoKind::Physical,
        VmoKind::Contiguous,
        VmoKind::Child,
    ];
    let mut out = [(VmoKind::Paged, 0, 0); VMO_KINDS];
    for (i, k) in kinds.iter().enumerate() {
        out[i] = (
            *k,
            VMO_LIVE[i].load(Ordering::Relaxed),
            VMO_BYTES[i].load(Ordering::Relaxed),
        );
    }
    out
}

impl VmObject {
    /// Create a new VMO backing on physical memory allocated in pages.
    pub fn new_paged(pages: usize) -> Arc<Self> {
        Self::new_paged_with_resizable(false, pages)
    }

    /// Create a new VMO, which can be resizable, backing on physical memory allocated in pages.
    pub fn new_paged_with_resizable(resizable: bool, pages: usize) -> Arc<Self> {
        Self::new_paged_inner(resizable, false, pages, 0)
    }

    /// Create a paged VMO with an initial stream size in bytes.
    /// Fresh backing is already zero-filled; initializing this metadata must
    /// not commit pages, even when the logical size exceeds physical memory.
    pub fn new_paged_with_options(
        resizable: bool,
        unbounded: bool,
        size: usize,
    ) -> ZxResult<Arc<Self>> {
        let backing_size = if unbounded {
            usize::MAX & !(PAGE_SIZE - 1)
        } else {
            size.checked_add(PAGE_SIZE - 1)
                .ok_or(ZxError::OUT_OF_RANGE)?
                & !(PAGE_SIZE - 1)
        };
        if size > backing_size {
            return Err(ZxError::OUT_OF_RANGE);
        }
        Ok(Self::new_paged_inner(
            resizable,
            unbounded,
            backing_size / PAGE_SIZE,
            size,
        ))
    }

    fn new_paged_inner(
        resizable: bool,
        unbounded: bool,
        pages: usize,
        content_size: usize,
    ) -> Arc<Self> {
        let base = KObjectBase::with_signal(Signal::VMO_ZERO_CHILDREN);
        Arc::new(VmObject {
            resizable,
            unbounded,
            _counter: CountHelper::new(),
            kind: account_new(VmoKind::Paged, pages * PAGE_SIZE),
            accounted_bytes: pages * PAGE_SIZE,
            share_on_fork: core::sync::atomic::AtomicBool::new(false),
            anon_private: core::sync::atomic::AtomicBool::new(false),
            file_offset: core::sync::atomic::AtomicUsize::new(0),
            trait_: VMObjectPaged::new(pages),
            inner: Mutex::new(VmObjectInner {
                content_size,
                ..VmObjectInner::default()
            }),
            base,
        })
    }

    /// Create a new paged VMO that is demand-paged from `source`.
    ///
    /// The VMO has `pages` pages; touching a page for the first time reads its
    /// contents from `source` (see [`FrameFiller`]) instead of returning zeros.
    /// Used for file-backed `mmap` so a large mapping is not read into memory up
    /// front.
    pub fn new_paged_with_source(pages: usize, source: Arc<dyn FrameFiller>) -> Arc<Self> {
        let base = KObjectBase::with_signal(Signal::VMO_ZERO_CHILDREN);
        Arc::new(VmObject {
            resizable: false,
            _counter: CountHelper::new(),
            kind: account_new(VmoKind::PagedSource, pages * PAGE_SIZE),
            accounted_bytes: pages * PAGE_SIZE,
            share_on_fork: core::sync::atomic::AtomicBool::new(false),
            anon_private: core::sync::atomic::AtomicBool::new(false),
            file_offset: core::sync::atomic::AtomicUsize::new(0),
            unbounded: false,
            trait_: VMObjectPaged::new_with_source(pages, source),
            inner: Mutex::new(VmObjectInner::default()),
            base,
        })
    }

    /// The per-inode PAGE CACHE: like [`new_paged_with_source`](Self::new_paged_with_source)
    /// but resizable, so a file that grows after it was first mapped keeps one
    /// cache (a later, longer mapping extends it) instead of a private
    /// snapshot that no other mapper or `read(2)` sees. It only ever grows:
    /// borrowers capture its length at borrow time and stay within it.
    pub fn new_paged_cache(pages: usize, source: Arc<dyn FrameFiller>) -> Arc<Self> {
        let base = KObjectBase::with_signal(Signal::VMO_ZERO_CHILDREN);
        let trait_ = VMObjectPaged::new_with_source(pages, source);
        // Every mapper and `read(2)` see these pages: shared semantics
        // (real page on a read fault, untouched by one mapping's DONTNEED).
        trait_.set_shared();
        // Nothing stored into it yet: a writeback writes what is marked.
        trait_.start_dirty_tracking();
        Arc::new(VmObject {
            resizable: true,
            _counter: CountHelper::new(),
            kind: account_new(VmoKind::PagedSource, pages * PAGE_SIZE),
            accounted_bytes: pages * PAGE_SIZE,
            share_on_fork: core::sync::atomic::AtomicBool::new(false),
            anon_private: core::sync::atomic::AtomicBool::new(false),
            file_offset: core::sync::atomic::AtomicUsize::new(0),
            unbounded: false,
            trait_,
            inner: Mutex::new(VmObjectInner::default()),
            base,
        })
    }

    /// Create a paged VMO that BORROWS clean pages from `cache` (the shared
    /// per-file page cache), starting at byte `base_offset` inside it.
    ///
    /// This is the `MAP_PRIVATE` file-mapping shape: reads resolve to the
    /// cache's frames (the fault handler maps them read-only), the first write
    /// to a page copies just that page into this VMO. N processes mapping the
    /// same library therefore cost one set of frames plus their dirtied pages,
    /// not N full copies -- which is what exhausted physical memory under the
    /// desktop (three GTK processes at 266 MiB private each).
    pub fn new_paged_borrowing(
        pages: usize,
        cache: Arc<VmObject>,
        base_offset: usize,
    ) -> Arc<Self> {
        let base = KObjectBase::with_signal(Signal::VMO_ZERO_CHILDREN);
        Arc::new(VmObject {
            resizable: false,
            _counter: CountHelper::new(),
            kind: account_new(VmoKind::PagedSource, pages * PAGE_SIZE),
            accounted_bytes: pages * PAGE_SIZE,
            share_on_fork: core::sync::atomic::AtomicBool::new(false),
            anon_private: core::sync::atomic::AtomicBool::new(false),
            file_offset: core::sync::atomic::AtomicUsize::new(0),
            unbounded: false,
            trait_: VMObjectPaged::new_borrowing(pages, cache, base_offset),
            inner: Mutex::new(VmObjectInner::default()),
            base,
        })
    }

    /// Like [`new_paged_borrowing`], but only `visible` bytes resolve into
    /// `cache`; the rest is demand-zero (ELF BSS / `p_memsz > p_filesz`).
    pub fn new_paged_borrowing_capped(
        pages: usize,
        cache: Arc<VmObject>,
        base_offset: usize,
        visible: usize,
    ) -> Arc<Self> {
        let base = KObjectBase::with_signal(Signal::VMO_ZERO_CHILDREN);
        Arc::new(VmObject {
            resizable: false,
            _counter: CountHelper::new(),
            kind: account_new(VmoKind::PagedSource, pages * PAGE_SIZE),
            accounted_bytes: pages * PAGE_SIZE,
            share_on_fork: core::sync::atomic::AtomicBool::new(false),
            anon_private: core::sync::atomic::AtomicBool::new(false),
            file_offset: core::sync::atomic::AtomicUsize::new(0),
            unbounded: false,
            trait_: VMObjectPaged::new_borrowing_capped(pages, cache, base_offset, visible),
            inner: Mutex::new(VmObjectInner::default()),
            base,
        })
    }

    /// Create a new VMO representing a piece of contiguous physical memory.
    ///
    /// `NO_MEMORY` when the kernel heap has no room to record the pin that
    /// keeps the frames out of the pool for the VMO's life: a physical VMO
    /// without it is one a DMA free can recycle under its mappings, so none
    /// is made.
    pub fn new_physical(paddr: PhysAddr, pages: usize) -> ZxResult<Arc<Self>> {
        Self::warn_if_phys_aliases_stack(paddr, pages);
        // Pin DMA/GEM frames for this VMO's lifetime so a concurrent
        // `drivers_dma_dealloc` (GEM_CLOSE while still mmap'd) cannot recycle
        // them into the frame pool under a live userspace mapping. Before
        // anything else: a pin that fails leaves nothing to undo.
        #[cfg(not(feature = "libos"))]
        kernel_hal::stack_guard::dma_pin_user(paddr, pages).map_err(|_| ZxError::NO_MEMORY)?;
        Ok(Arc::new(VmObject {
            base: KObjectBase::with_signal(Signal::VMO_ZERO_CHILDREN),
            resizable: false,
            unbounded: false,
            _counter: CountHelper::new(),
            kind: account_new(VmoKind::Physical, pages * PAGE_SIZE),
            accounted_bytes: pages * PAGE_SIZE,
            share_on_fork: core::sync::atomic::AtomicBool::new(false),
            anon_private: core::sync::atomic::AtomicBool::new(false),
            file_offset: core::sync::atomic::AtomicUsize::new(0),
            trait_: VMObjectPhysical::new(paddr, pages),
            inner: Mutex::new(VmObjectInner::default()),
        }))
    }

    /// [diag] A physical VMO maps an EXISTING physical range into userspace
    /// without going through `frame_alloc`, so it escapes the allocator's
    /// live-stack alias check (`frame_alias_check`). If that range is a live
    /// coroutine stack — a nouveau GEM CPU-mmap or any other physaddr window
    /// that landed on stack memory — the userspace mapping and the kernel stack
    /// then alias the same frames, and the next write on either side is the
    /// recurring SMP null-exec ("all-zeros usable region, no guard hit", no
    /// `[frame-alias]`, no `[dma-uaf]`). Name it here, at the instant the
    /// aliasing mapping is created, before anything writes through it.
    #[cfg(not(feature = "libos"))]
    fn warn_if_phys_aliases_stack(paddr: PhysAddr, pages: usize) {
        if kernel_hal::stack_guard::paddr_aliases_stack(paddr, pages * PAGE_SIZE) {
            kernel_hal::console::serial_write_fmt_spin(format_args!(
                "\n[vmo-phys-alias] new_physical is mapping a LIVE COROUTINE STACK into \
                 userspace: paddr={:#x} pages={} — a physaddr VMO (GEM CPU-mmap / device window) \
                 landed on kernel stack memory. THIS is the SMP null-exec corruptor; symbolize \
                 the new_physical caller in the backtrace that follows this line.\n",
                paddr, pages,
            ));
        }
    }

    #[cfg(feature = "libos")]
    fn warn_if_phys_aliases_stack(_paddr: PhysAddr, _pages: usize) {}

    /// Create a VM object referring to a specific contiguous range of physical frame.
    pub fn new_contiguous(pages: usize, align_log2: usize) -> ZxResult<Arc<Self>> {
        Self::new_contiguous_below(pages, align_log2, None)
    }

    /// [`new_contiguous`](Self::new_contiguous), all of it ending at or below
    /// `limit` when there is one (`zx_vmo_create_contiguous`'s Eclipse limit).
    pub fn new_contiguous_below(
        pages: usize,
        align_log2: usize,
        limit: Option<usize>,
    ) -> ZxResult<Arc<Self>> {
        let vmo = Arc::new(VmObject {
            base: KObjectBase::with_signal(Signal::VMO_ZERO_CHILDREN),
            resizable: false,
            unbounded: false,
            _counter: CountHelper::new(),
            kind: account_new(VmoKind::Contiguous, pages * PAGE_SIZE),
            accounted_bytes: pages * PAGE_SIZE,
            share_on_fork: core::sync::atomic::AtomicBool::new(false),
            anon_private: core::sync::atomic::AtomicBool::new(false),
            file_offset: core::sync::atomic::AtomicUsize::new(0),
            trait_: VMObjectPaged::new_contiguous_below(pages, align_log2, limit)?,
            inner: Mutex::new(VmObjectInner::default()),
        });
        Ok(vmo)
    }

    /// Create a child VMO.
    pub fn create_child(
        self: &Arc<Self>,
        resizable: bool,
        offset: usize,
        len: usize,
    ) -> ZxResult<Arc<Self>> {
        let base = KObjectBase::with_signal(Signal::VMO_ZERO_CHILDREN);
        base.set_name(&self.base.name());
        let trait_ = self.trait_.create_child(offset, len)?;
        let child = Arc::new(VmObject {
            base,
            resizable,
            unbounded: false,
            _counter: CountHelper::new(),
            kind: account_new(VmoKind::Child, len),
            accounted_bytes: len,
            share_on_fork: core::sync::atomic::AtomicBool::new(false),
            anon_private: core::sync::atomic::AtomicBool::new(false),
            file_offset: core::sync::atomic::AtomicUsize::new(0),
            trait_,
            inner: Mutex::new(VmObjectInner {
                parent: Arc::downgrade(self),
                content_size: len,
                ..VmObjectInner::default()
            }),
        });
        self.add_child(&child);
        Ok(child)
    }

    /// `pages` as memory whose bytes `keeper` may have somewhere else
    /// ([`Watched`]): the object to map, and the way to take its pages from
    /// the page tables before the bytes leave.
    pub fn new_watched(pages: Arc<VmObject>, keeper: Arc<dyn Keeper>) -> (Arc<Self>, Arc<Watched>) {
        let len = pages.len();
        let watched = Watched::new(pages, keeper);
        let object = Arc::new(VmObject {
            base: KObjectBase::with_signal(Signal::VMO_ZERO_CHILDREN),
            resizable: false,
            unbounded: false,
            _counter: CountHelper::new(),
            kind: account_new(VmoKind::Child, len),
            accounted_bytes: len,
            share_on_fork: core::sync::atomic::AtomicBool::new(false),
            anon_private: core::sync::atomic::AtomicBool::new(false),
            file_offset: core::sync::atomic::AtomicUsize::new(0),
            trait_: watched.clone(),
            inner: Mutex::new(VmObjectInner::default()),
        });
        (object, watched)
    }

    /// One object over `runs` laid end to end, each `run_pages` pages long
    /// and committed (see `runs.rs`): what a mapping of several huge pages
    /// maps. Each run stays held for as long as this object lives; a missing
    /// one is asked of `source` on its first use, and every first use is
    /// reported to it.
    pub fn new_runs(
        runs: Vec<Option<Arc<VmObject>>>,
        run_pages: usize,
        source: Option<Arc<dyn RunSource>>,
    ) -> ZxResult<Arc<Self>> {
        if run_pages == 0
            || runs
                .iter()
                .flatten()
                .any(|r| r.len() != run_pages * PAGE_SIZE)
        {
            return Err(ZxError::INVALID_ARGS);
        }
        let bytes = runs.len() * run_pages * PAGE_SIZE;
        Ok(Arc::new(VmObject {
            base: KObjectBase::with_signal(Signal::VMO_ZERO_CHILDREN),
            resizable: false,
            unbounded: false,
            _counter: CountHelper::new(),
            kind: account_new(VmoKind::Child, bytes),
            accounted_bytes: bytes,
            share_on_fork: core::sync::atomic::AtomicBool::new(false),
            anon_private: core::sync::atomic::AtomicBool::new(false),
            file_offset: core::sync::atomic::AtomicUsize::new(0),
            trait_: runs::VMObjectRuns::new(runs, run_pages, source),
            inner: Mutex::new(VmObjectInner::default()),
        }))
    }

    /// Create a child slice as an VMO
    pub fn create_slice(self: &Arc<Self>, offset: usize, p_size: usize) -> ZxResult<Arc<Self>> {
        let size = roundup_pages(p_size);
        // A slice's mappings store into these frames without this object's
        // write faults: no set of stored pages can be kept any more.
        self.trait_.stop_dirty_tracking();
        // why 32 * PAGE_SIZE? Refered to zircon source codes
        if size < p_size || size > usize::MAX & !(32 * PAGE_SIZE) {
            return Err(ZxError::OUT_OF_RANGE);
        }
        // child slice must be wholly contained
        let parent_size = self.trait_.len();
        if !page_aligned(offset) {
            return Err(ZxError::INVALID_ARGS);
        }
        if offset > parent_size || size > parent_size - offset {
            return Err(ZxError::INVALID_ARGS);
        }
        if self.resizable {
            return Err(ZxError::NOT_SUPPORTED);
        }
        if self.trait_.cache_policy() != CachePolicy::Cached && !self.trait_.is_contiguous() {
            return Err(ZxError::BAD_STATE);
        }
        let child = Arc::new(VmObject {
            base: KObjectBase::with(&self.base.name(), Signal::VMO_ZERO_CHILDREN),
            resizable: false,
            unbounded: false,
            _counter: CountHelper::new(),
            kind: account_new(VmoKind::Child, size),
            accounted_bytes: size,
            share_on_fork: core::sync::atomic::AtomicBool::new(false),
            anon_private: core::sync::atomic::AtomicBool::new(false),
            file_offset: core::sync::atomic::AtomicUsize::new(0),
            trait_: VMObjectSlice::new(self.trait_.clone(), offset, size),
            inner: Mutex::new(VmObjectInner {
                parent: Arc::downgrade(self),
                content_size: size,
                ..VmObjectInner::default()
            }),
        });
        self.add_child(&child);
        Ok(child)
    }

    /// Add child to the list and signal if ZeroChildren signal is active.
    /// If the number of children turns 0 to 1, signal it
    fn add_child(&self, child: &Arc<VmObject>) {
        let mut inner = self.inner.lock();
        inner.children.retain(|x| x.strong_count() != 0);
        inner.children.push(Arc::downgrade(child));
        if inner.children.len() == 1 {
            self.base.signal_clear(Signal::VMO_ZERO_CHILDREN);
        }
    }

    /// Set the length of this VMO if resizable.
    pub fn set_len(&self, len: usize) -> ZxResult {
        let size = roundup_pages(len);
        if size < len {
            return Err(ZxError::OUT_OF_RANGE);
        }
        if !self.resizable {
            return Err(ZxError::UNAVAILABLE);
        }
        let mut inner = self.inner.lock();
        let old_len = self.trait_.len();
        self.trait_.set_len(size)?;
        if inner.content_size == old_len || inner.content_size > size {
            inner.content_size = size;
        }
        Ok(())
    }

    /// Write through a stream, choosing the append offset and publishing the
    /// resulting content size under the same VMO lock for all stream objects.
    pub(super) fn write_stream(
        &self,
        offset: Option<usize>,
        data: &[u8],
    ) -> ZxResult<(usize, usize)> {
        let mut inner = self.inner.lock();
        let append = offset.is_none();
        let offset = offset.unwrap_or(inner.content_size);
        let end = offset.checked_add(data.len()).ok_or(if append {
            ZxError::OUT_OF_RANGE
        } else {
            ZxError::FILE_BIG
        })?;
        let limit = self.trait_.len();
        if offset >= limit {
            return Err(ZxError::OUT_OF_RANGE);
        }
        let end = end.min(limit);
        if offset > inner.content_size {
            self.trait_
                .zero(inner.content_size, offset - inner.content_size)?;
        }
        let count = end - offset;
        self.trait_.write(offset, &data[..count])?;
        inner.content_size = inner.content_size.max(end);
        Ok((offset, count))
    }

    /// Get the size of the content stored in the VMO in bytes.
    pub fn content_size(&self) -> usize {
        let inner = self.inner.lock();
        inner.content_size
    }

    /// Get the size of the content stored in the VMO in bytes.
    pub fn set_content_size(&self, size: usize) -> ZxResult {
        if size > self.trait_.len() {
            return Err(ZxError::OUT_OF_RANGE);
        }
        let mut inner = self.inner.lock();
        if size != inner.content_size {
            let start = size.min(inner.content_size);
            let len = size.max(inner.content_size) - start;
            self.trait_.zero(start, len)?;
        }
        inner.content_size = size;
        Ok(())
    }

    /// Set the stream size, growing an unbounded VMO when necessary.
    pub fn set_stream_size(&self, size: usize) -> ZxResult {
        if size > self.trait_.len() {
            if !self.unbounded {
                return Err(ZxError::OUT_OF_RANGE);
            }
            let old_content_size = self.content_size();
            self.grow_unbounded_backing(size)?;
            self.inner.lock().content_size = old_content_size;
        }
        self.set_content_size(size)
    }

    /// Whether a direct write reaching `end` can be served: it is inside the
    /// object, or the object is unbounded and grows to fit. The answer
    /// `grow_for_write` would give, without the growth: `zx_vmo_write`
    /// decides the range BEFORE it looks at the caller's buffer, as Zircon
    /// does (`OUT_OF_RANGE` for a length that leaves the object, whatever the
    /// buffer), and must not grow the object before the buffer is checked.
    pub fn can_write_to(&self, end: usize) -> bool {
        end <= self.trait_.len() || self.unbounded
    }

    /// Grow an unbounded VMO so a direct write can reach `end`.
    pub fn grow_for_write(&self, end: usize) -> ZxResult {
        if end <= self.trait_.len() {
            return Ok(());
        }
        if !self.unbounded {
            return Err(ZxError::OUT_OF_RANGE);
        }
        let old_content_size = self.content_size();
        self.grow_unbounded_backing(end)?;
        self.inner.lock().content_size = old_content_size;
        Ok(())
    }

    fn grow_unbounded_backing(&self, len: usize) -> ZxResult {
        let size = roundup_pages(len);
        if size < len {
            return Err(ZxError::OUT_OF_RANGE);
        }
        self.trait_.set_len(size)
    }

    /// Get information of this VMO.
    pub fn get_info(&self) -> VmoInfo {
        let inner = self.inner.lock();
        let mut ret = VmoInfo {
            koid: self.base.id,
            name: {
                let mut arr = [0u8; 32];
                let name = self.base.name();
                let length = name.len().min(32);
                arr[..length].copy_from_slice(&name.as_bytes()[..length]);
                arr
            },
            size: self.trait_.len() as u64,
            parent_koid: inner.parent.upgrade().map(|p| p.id()).unwrap_or(0),
            num_children: inner.children.len() as u64,
            flags: if self.resizable {
                VmoInfoFlags::RESIZABLE
            } else {
                VmoInfoFlags::empty()
            },
            cache_policy: self.trait_.cache_policy() as u32,
            share_count: inner.mapping_count as u64,
            ..Default::default()
        };
        self.trait_.complete_info(&mut ret);
        ret
    }

    /// Mark this object as Linux-`MAP_SHARED`: `fork` hands the child a
    /// mapping over this very object instead of a copy. One-way — nothing
    /// un-shares an object, matching the semantics of the flag.
    pub fn set_share_on_fork(&self) {
        self.share_on_fork
            .store(true, core::sync::atomic::Ordering::Relaxed);
        self.trait_.set_shared();
    }

    /// Mark this object as the private anonymous memory of one Linux
    /// `mmap`, reached only through its mappings (see the field).
    pub fn set_anon_private(&self) {
        self.anon_private
            .store(true, core::sync::atomic::Ordering::Relaxed);
    }

    /// Record the file offset this object's contents start at (see the
    /// field). Set once by the file mapping code right after creation.
    pub fn set_file_offset(&self, offset: usize) {
        self.file_offset
            .store(offset, core::sync::atomic::Ordering::Relaxed);
    }

    /// Byte offset into the backing file of this object's first byte; zero
    /// when the object is anonymous or spans the file from its start.
    pub fn file_offset(&self) -> usize {
        self.file_offset.load(core::sync::atomic::Ordering::Relaxed)
    }

    /// Whether other mappings, `read(2)` or a device can observe this
    /// object's pages: a shared-on-fork object, a file/memfd page cache, or
    /// physical/contiguous memory (a framebuffer, a GEM buffer).
    pub fn is_shared_object(&self) -> bool {
        self.is_share_on_fork()
            || self.trait_.is_shared()
            || self.is_physical()
            || self.is_contiguous()
    }

    /// Whether this object borrows clean pages from a file page cache.
    pub fn is_borrower(&self) -> bool {
        self.trait_.is_borrower()
    }

    /// Whether a user fault on page `page_idx` of this object is past the
    /// end of the file it maps: `SIGBUS`, not a page of zeros.
    pub fn fault_past_eof(&self, page_idx: usize) -> bool {
        self.trait_.fault_past_eof(page_idx)
    }

    /// Whether a write fault on page `page_idx` is refused by the file this
    /// object maps (no room for the store): `SIGBUS`.
    pub fn fault_write_refused(&self, page_idx: usize) -> bool {
        self.trait_.fault_write_refused(page_idx)
    }

    /// Every mapping of this object loses `WRITE` from its page-table
    /// entries (not from its permission): see [`VMObjectTrait::remove_write_all`].
    pub fn remove_write_all(&self) {
        self.trait_.remove_write_all()
    }

    /// Move pages `first..end` of private anonymous memory out to the swap
    /// store: see [`VMObjectTrait::swap_out`]. Anything else (a file's
    /// cache, memory shared with other processes, a zircon clone's parent,
    /// contiguous or physical memory) keeps its pages: 0.
    pub fn swap_out(&self, first: usize, end: usize) -> ZxResult<usize> {
        if !self.may_swap() {
            return Ok(0);
        }
        self.trait_.swap_out(first, end)
    }

    /// [`VMObjectTrait::swap_out_idle`], for private anonymous memory only
    /// (what [`Self::swap_out`] moves).
    pub fn swap_out_idle(&self, want: usize) -> ZxResult<(usize, usize)> {
        if !self.may_swap() {
            return Ok((0, 0));
        }
        self.trait_.swap_out_idle(want)
    }

    /// Whether this object's pages may go to swap at all.
    fn may_swap(&self) -> bool {
        self.anon_private
            .load(core::sync::atomic::Ordering::Relaxed)
            && !self.is_shared_object()
            && !self
                .inner
                .lock()
                .children
                .iter()
                .any(|c| c.strong_count() != 0)
    }

    /// Every page of this object out in swap back: `swapoff`.
    pub fn swap_in_all(&self) -> ZxResult {
        self.trait_.swap_in_all()
    }

    /// Pages of this object out in swap (`VmSwap`).
    pub fn swapped_pages(&self) -> usize {
        self.trait_.swapped_pages()
    }

    /// The file this object caches was cut or grown to `len` bytes.
    pub fn note_eof(&self, len: usize) {
        self.trait_.note_eof(len)
    }

    /// A private file object that goes on where this one ends, `pages`
    /// long: one more borrower of the same page cache, seeing the cache past
    /// this object's end as far as this object was allowed to see it, and
    /// zero beyond. `None` when this is no borrower or the cache window ends
    /// here. What an `mremap` grows a `MAP_PRIVATE` file mapping with: the
    /// grown part shows the file, as Linux's VMA extends over it.
    pub fn borrowing_continuation(&self, pages: usize) -> Option<Arc<VmObject>> {
        let (cache, base, window_end) = self.trait_.borrowed_window()?;
        let from = base.checked_add(self.len())?;
        let visible = window_end.checked_sub(from).filter(|&v| v > 0)?;
        let vmo = VmObject::new_paged_borrowing_capped(pages, cache, from, visible);
        vmo.set_name(&self.name());
        vmo.set_file_offset(self.file_offset() + self.len());
        Some(vmo)
    }

    /// Whether this object is demand-paged from a file (a page cache or a
    /// private snapshot of one).
    pub fn is_file_backed(&self) -> bool {
        self.trait_.is_file_backed()
    }

    /// See [`VMObjectTrait::frame_source`].
    pub fn frame_source(&self) -> Option<Arc<dyn FrameFiller>> {
        self.trait_.frame_source()
    }

    /// `is_file_backed() || is_borrower()`, in one question (see
    /// [`VMObjectTrait::is_file_backed_or_borrower`]).
    pub fn is_file_backed_or_borrower(&self) -> bool {
        self.trait_.is_file_backed_or_borrower()
    }

    /// See [`VMObjectTrait::register_borrower_mapping`].
    pub fn register_borrower_mapping(&self, mapping: Weak<VmMapping>, base_page: usize) {
        self.trait_.register_borrower_mapping(mapping, base_page);
    }

    /// Whether `fork` must share this object rather than copy it.
    pub fn is_share_on_fork(&self) -> bool {
        self.share_on_fork
            .load(core::sync::atomic::Ordering::Relaxed)
    }

    /// Set the cache policy.
    pub fn set_cache_policy(&self, policy: CachePolicy) -> ZxResult {
        let inner = self.inner.lock();
        if !inner.children.is_empty() {
            return Err(ZxError::BAD_STATE);
        }
        if inner.mapping_count != 0 {
            return Err(ZxError::BAD_STATE);
        }
        self.trait_.set_cache_policy(policy)
    }

    /// Append a mapping to the VMO's mapping list.
    pub fn append_mapping(&self, mapping: Weak<VmMapping>) {
        self.inner.lock().mapping_count += 1;
        self.trait_.append_mapping(mapping);
    }

    /// Whether some live mapping of this object may be written through,
    /// now or after an `mprotect`: its ceiling holds `WRITE`. The question
    /// Linux's `mapping_writably_mapped()` answers for a file, which
    /// `F_SEAL_WRITE` asks of a memfd's page cache before it goes on.
    pub fn has_writable_mapping(&self) -> bool {
        self.trait_
            .any_mapping(&|m| m.permissions().contains(MMUFlags::WRITE))
    }

    /// See [`VMObjectTrait::fill_runs`].
    pub fn fill_runs(&self) -> ZxResult {
        self.trait_.fill_runs()
    }

    /// See [`VMObjectTrait::forget_range`].
    pub fn forget_range(&self, page_idx: usize, count: usize) {
        self.trait_.forget_range(page_idx, count)
    }

    /// Remove a mapping from the VMO's mapping list.
    pub fn remove_mapping(&self, mapping: Weak<VmMapping>) {
        self.forget_mapping();
        self.trait_.remove_mapping(mapping);
    }

    /// Stop counting one mapping of this VMO, without pruning the per-kind
    /// mapping list.
    ///
    /// `Drop for VmMapping` calls this, and it is the whole reason the count is
    /// a count of live mappings: nothing called [`remove_mapping`], so
    /// `mapping_count` only ever went up. A VMO that had been mapped and
    /// unmapped ten times reported ten sharers with nothing mapped at all, and
    /// the two places that read it both wanted the live number --
    /// `set_cache_policy` refuses while anything is mapped (so it refused
    /// forever, for any object ever mapped), and [`share_count`] feeds
    /// `ZX_INFO_VMO`, the shared-bytes column of a task's memory stats, and the
    /// `> 1` guards a fork uses to decide what it may share.
    ///
    /// The list of `Weak<VmMapping>` is left exactly as it was, dead entries
    /// included: pruning it is a separate question, measured by the
    /// `MAP_LIST_*` counters in `paged.rs`, and not one this has to answer.
    ///
    /// [`remove_mapping`]: VmObject::remove_mapping
    /// [`share_count`]: VmObject::share_count
    pub fn forget_mapping(&self) {
        let mut inner = self.inner.lock();
        // Saturating, not wrapping: the count going below zero would be a bug
        // in the pairing, and `0 - 1` on a `usize` is a kernel panic.
        inner.mapping_count = inner.mapping_count.saturating_sub(1);
    }

    /// Give back the frames of pages `[first, end)` when this is private
    /// anonymous memory (see [`VMObjectTrait::private_anon_mappings`]) that
    /// no live mapping other than `except` shows at those pages.
    ///
    /// What Linux does when a process lets memory go: `madvise(MADV_DONTNEED)`
    /// or `MADV_FREE`, a `munmap` of part of a mapping, an `mmap(MAP_FIXED)`
    /// over part of one. Without it the frames stayed with the object until
    /// its LAST mapping went, so a browser that decommits continuously
    /// (mozjemalloc, the JS GC, the JIT) only ever grew, until the OOM killer.
    pub fn discard_unseen(&self, except: Option<&VmMapping>, first: usize, end: usize) -> Discard {
        // A huge-page object lets go of the huge pages an unmap left
        // unshown (`MADV_DONTNEED`, with a mapping still there, is not that).
        if except.is_none() && self.trait_.forget_unseen(first, end) {
            return Discard::Done;
        }
        let end = end.min(self.len() / PAGE_SIZE);
        if end <= first
            || self.is_shared_object()
            || !self
                .anon_private
                .load(core::sync::atomic::Ordering::Relaxed)
        {
            return Discard::Refused;
        }
        // A zircon-style clone reads through this object: its pages are seen.
        if self
            .inner
            .lock()
            .children
            .iter()
            .any(|c| c.strong_count() != 0)
        {
            return Discard::Cloned;
        }
        let Some(maps) = self.trait_.private_anon_mappings() else {
            return Discard::Refused;
        };
        // The pages of the range no other live mapping shows. A mapping that
        // shows only part of it (an `mremap` that moved and shrank, keeping
        // one page) protects that part, not the whole range.
        let shown: Vec<(usize, usize)> = maps
            .iter()
            .filter(|m| !except.is_some_and(|e| core::ptr::eq(e, &***m)))
            .filter_map(|m| m.vmo_pages())
            .collect();
        drop(maps);
        let unseen = unseen_runs(first, end, &shown);
        if unseen.is_empty() {
            return Discard::Seen;
        }
        for (a, b) in unseen {
            if self
                .trait_
                .decommit(a * PAGE_SIZE, (b - a) * PAGE_SIZE)
                .is_err()
            {
                return Discard::Refused;
            }
        }
        Discard::Done
    }

    /// Whether this object is the private anonymous memory of one Linux
    /// `mmap` (see [`VmObject::set_anon_private`]).
    pub fn is_anon_private(&self) -> bool {
        self.anon_private
            .load(core::sync::atomic::Ordering::Relaxed)
    }

    /// Returns an estimate of the number of unique VmAspaces that this object
    /// is mapped into.
    pub fn share_count(&self) -> usize {
        let inner = self.inner.lock();
        inner.mapping_count
    }

    /// Returns true if the object size can be changed.
    pub fn is_resizable(&self) -> bool {
        self.resizable
    }

    /// Returns true if the object is backed by a contiguous range of physical memory.
    pub fn is_contiguous(&self) -> bool {
        self.trait_.is_contiguous()
    }

    /// Returns true if this is a fixed physical-memory window (see
    /// [`VMObjectTrait::is_physical`]): shared, not copied, on `fork`.
    pub fn is_physical(&self) -> bool {
        self.trait_.is_physical()
    }

    pub fn cow_fault_seq(&self) -> u64 {
        self.trait_.cow_fault_seq()
    }

    /// `(begin, end)` of this object's decommit generation; see
    /// [`VMObjectTrait::decommit_seq`].
    pub(crate) fn decommit_seq(&self) -> (u64, u64) {
        self.trait_.decommit_seq()
    }

    /// Snapshot the decommit generation before a page fault commits a page.
    ///
    /// `commit_page` hands back a frame the object owns *at that instant*, but
    /// the fault publishes its PTE later, with no VMO lock held in between. A
    /// `decommit` landing in that gap frees the frame and unmaps every PTE
    /// that points at it -- every PTE that exists, which does not include the
    /// one still on its way. Pairing this snapshot with
    /// [`VmObject::decommit_seq_intact`] at publication time closes the gap:
    /// the fault gives up and lets the instruction retry.
    ///
    /// `None` means a decommit was already in flight when the snapshot was
    /// taken, which makes the re-check fail outright.
    pub fn decommit_snapshot(&self) -> Option<u64> {
        let (begin, end) = self.trait_.decommit_seq();
        if begin == end {
            Some(begin)
        } else {
            None
        }
    }

    /// Whether no decommit has run on this object since `snapshot` was taken
    /// with [`VmObject::decommit_snapshot`].
    pub fn decommit_seq_intact(&self, snapshot: Option<u64>) -> bool {
        matches!(snapshot, Some(begin) if begin == self.trait_.decommit_seq().0)
    }

    /// Returns true if this object is backed by ordinary RAM (a paged VMO).
    pub fn is_paged(&self) -> bool {
        self.trait_.is_paged()
    }

    /// Physical address of `page_idx` if already committed (never commits).
    pub fn committed_paddr(&self, page_idx: usize) -> Option<PhysAddr> {
        self.trait_.committed_paddr(page_idx)
    }

    /// See [`VMObjectTrait::frame_holders`].
    pub fn frame_holders(&self, page_idx: usize) -> usize {
        self.trait_.frame_holders(page_idx)
    }

    /// The committed pages of `start..end`, many at a time (see
    /// [`VMObjectTrait::committed_paddrs`]).
    pub fn committed_paddrs(
        &self,
        start: usize,
        end: usize,
        out: &mut [(usize, PhysAddr, bool)],
    ) -> (usize, usize) {
        self.trait_.committed_paddrs(start, end, out)
    }

    /// Independent copy for Linux `fork`: only committed pages are copied;
    /// untouched pages stay lazy (see [`VMObjectTrait::fork_copy`]). Returns
    /// `NOT_SUPPORTED` when the backing object cannot provide those semantics,
    /// in which case the caller must do an eager full copy.
    pub fn fork_copy(self: &Arc<Self>) -> ZxResult<Arc<Self>> {
        self.forked(self.trait_.fork_copy(false)?)
    }

    /// [`Self::fork_copy`] for a parent with other threads, which may be
    /// writing the pages through their mappings while they are copied: every
    /// page reaches the child as the parent held it at one instant (see
    /// [`VMObjectTrait::fork_copy`]).
    pub fn fork_copy_racing_writers(self: &Arc<Self>) -> ZxResult<Arc<Self>> {
        self.forked(self.trait_.fork_copy(true)?)
    }

    /// [`Self::fork_copy`] sharing the committed frames copy-on-write (see
    /// [`VMObjectTrait::fork_share`]).
    pub fn fork_share(self: &Arc<Self>) -> ZxResult<Arc<Self>> {
        self.forked(self.trait_.fork_share()?)
    }

    /// The child of a fork of this object, over `trait_`.
    fn forked(self: &Arc<Self>, trait_: Arc<dyn VMObjectTrait>) -> ZxResult<Arc<Self>> {
        let len = trait_.len();
        Ok(Arc::new(VmObject {
            base: KObjectBase::with_signal(Signal::VMO_ZERO_CHILDREN),
            resizable: false,
            _counter: CountHelper::new(),
            kind: account_new(VmoKind::Paged, len),
            accounted_bytes: len,
            share_on_fork: core::sync::atomic::AtomicBool::new(false),
            // An independent copy of the parent's private anonymous memory
            // is the child's private anonymous memory.
            anon_private: core::sync::atomic::AtomicBool::new(self.is_anon_private()),
            file_offset: core::sync::atomic::AtomicUsize::new(0),
            unbounded: false,
            trait_,
            inner: Mutex::new(VmObjectInner {
                content_size: self.inner.lock().content_size,
                ..VmObjectInner::default()
            }),
        }))
    }
}

impl Deref for VmObject {
    type Target = Arc<dyn VMObjectTrait>;

    fn deref(&self) -> &Self::Target {
        &self.trait_
    }
}

impl Drop for VmObject {
    fn drop(&mut self) {
        // Balance the per-kind accounting first: everything below can bail out
        // through early returns and deferred drops.
        let i = kind_index(self.kind);
        VMO_LIVE[i].fetch_sub(1, Ordering::Relaxed);
        // Subtract the STORED byte count — never `self.trait_.len()`, which takes
        // the family lock. This `Drop` can run inline while that lock is already
        // held on this CPU (a last-ref VMO going out of scope inside
        // `commit_page_internal`), and `len()` there is a single-CPU self-
        // deadlock on the non-reentrant ticket lock. See `accounted_bytes`.
        VMO_BYTES[i].fetch_sub(self.accounted_bytes, Ordering::Relaxed);
        // Release the DMA-user pin taken in `new_physical`. Use the STORED
        // page count (`accounted_bytes`), never `trait_.len()`, for the same
        // lock-reentry reason as the accounting subtract above.
        #[cfg(not(feature = "libos"))]
        if self.kind == VmoKind::Physical {
            if let Some(paddr) = self.trait_.committed_paddr(0) {
                let pages = self.accounted_bytes / PAGE_SIZE;
                kernel_hal::stack_guard::dma_unpin_user(paddr, pages);
            }
        }
        // Every `Arc<VmObject>` upgraded in here may turn out to be the LAST
        // strong reference to its object. Letting one of those go out of scope
        // inside a critical section runs its destructor INLINE, on this CPU,
        // still holding the lock — and this destructor's very next act is to
        // take the parent's lock, the one we are holding. `lock::Mutex` is a
        // non-reentrant, interrupt-disabling ticket lock with no timeout and no
        // same-CPU exemption (vendor/kernel-sync/src/ticket.rs), so that is a
        // permanent single-CPU self-deadlock: the lock is never released, every
        // later `fork` wedges behind it (it needs the same lock via
        // `share_count`/`add_child`), and each of those waiters also has
        // interrupts off. The machine stops, silently.
        //
        // The `None => continue` guard below was written for the *opposite*
        // race — a sibling already inside its own destructor, whose strong
        // count has reached zero so `upgrade` fails. That correctly kills the
        // two-CPU version. It cannot kill this one, because at `upgrade` time
        // the count is still >= 1; it reaches zero later, here, on this CPU.
        //
        // This was unreachable until copy-on-write `fork`: `fork_copy` built
        // children with `VmObjectInner::default()` (no parent), so this function
        // returned at the `None => return` below and never locked anything.
        // `create_child` is the only producer of a parented VMO, and the
        // concurrent last-reference release comes from the previous forked
        // child's address space being torn down (`Vmar::clear`) on another CPU
        // while the parent has already been reaped and forked again.
        //
        // So: park every upgraded `Arc` in `deferred` and let them die only
        // once all the guards are gone. Allocating here adds no new lock-order
        // edge — `children.append`/`retain` below already allocate under this
        // same lock.
        let mut deferred: Vec<Arc<VmObject>> = Vec::new();
        let parent = {
            let mut inner = self.inner.lock();
            let parent = match inner.parent.upgrade() {
                Some(parent) => parent,
                None => return,
            };
            for child in inner.children.iter() {
                if let Some(child) = child.upgrade() {
                    child.inner.lock().parent = Arc::downgrade(&parent);
                    deferred.push(child);
                }
            }
            let mut parent_inner = parent.inner.lock();
            let children = &mut parent_inner.children;
            children.append(&mut inner.children);
            children.retain(|c| c.strong_count() != 0);
            for child in children.iter() {
                // `retain` above filtered out dead weak refs, but on SMP another
                // CPU can drop the last strong ref between that check and this
                // `upgrade()` (concurrent process teardown of forked COW VMOs).
                // Skip the racing-away child instead of `unwrap()`-panicking.
                let child = match child.upgrade() {
                    Some(child) => child,
                    None => continue,
                };
                {
                    let mut child_inner = child.inner.lock();
                    child_inner.children.retain(|c| c.strong_count() != 0);
                    if child_inner.children.is_empty() {
                        child.base.signal_set(Signal::VMO_ZERO_CHILDREN);
                    }
                }
                deferred.push(child);
            }
            // Non-zero to zero?
            let became_childless = children.is_empty();
            drop(parent_inner);
            drop(inner);
            if became_childless {
                parent.base.signal_set(Signal::VMO_ZERO_CHILDREN);
            }
            parent
        };
        // Guards are all released; the deferred references (and our own handle
        // on the parent, which can equally be the last one) may now safely run
        // their destructors.
        drop(deferred);
        drop(parent);
    }
}

/// Describes a VMO.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct VmoInfo {
    /// The koid of this VMO.
    pub koid: KoID,
    /// The name of this VMO.
    pub name: [u8; 32],
    /// The size of this VMO; i.e., the amount of virtual address space it
    /// would consume if mapped.
    pub size: u64,
    /// If this VMO is a clone, the koid of its parent. Otherwise, zero.
    pub parent_koid: KoID,
    /// The number of clones of this VMO, if any.
    pub num_children: u64,
    /// The number of times this VMO is currently mapped into VMARs.
    pub num_mappings: u64,
    /// The number of unique address space we're mapped into.
    pub share_count: u64,
    /// Flags.
    pub flags: VmoInfoFlags,
    /// Padding.
    pub padding1: [u8; 4],
    /// If the type is `PAGED`, the amount of
    /// memory currently allocated to this VMO; i.e., the amount of physical
    /// memory it consumes. Undefined otherwise.
    pub committed_bytes: u64,
    /// If `flags & ZX_INFO_VMO_VIA_HANDLE`, the handle rights.
    /// Undefined otherwise.
    pub rights: Rights,
    /// VMO mapping cache policy.
    pub cache_policy: u32,
    /// Kernel bookkeeping bytes used by this VMO.
    pub metadata_bytes: u64,
    /// Number of kernel-initiated committed-byte changes.
    pub committed_change_events: u64,
    /// Bytes with tracked content, including non-resident content.
    pub populated_bytes: u64,
    /// Committed bytes private to this VMO.
    pub committed_private_bytes: u64,
    /// Populated bytes private to this VMO.
    pub populated_private_bytes: u64,
    /// Committed bytes weighted by their sharing count.
    pub committed_scaled_bytes: u64,
    /// Populated bytes weighted by their sharing count.
    pub populated_scaled_bytes: u64,
    /// Fractional remainder for committed scaled bytes.
    pub committed_fractional_scaled_bytes: u64,
    /// Fractional remainder for populated scaled bytes.
    pub populated_fractional_scaled_bytes: u64,
}

bitflags! {
    #[derive(Default)]
    /// Values used by ZX_INFO_PROCESS_VMOS.
    pub struct VmoInfoFlags: u32 {
        /// The VMO points to a physical address range, and does not consume memory.
        /// Typically used to access memory-mapped hardware.
        /// Mutually exclusive with TYPE_PAGED.
        const TYPE_PHYSICAL = 0;

        #[allow(clippy::identity_op)]
        /// The VMO is backed by RAM, consuming memory.
        /// Mutually exclusive with TYPE_PHYSICAL.
        const TYPE_PAGED    = 1 << 0;

        /// The VMO is resizable.
        const RESIZABLE     = 1 << 1;

        /// The VMO is a child, and is a copy-on-write clone.
        const IS_COW_CLONE  = 1 << 2;

        /// When reading a list of VMOs pointed to by a process, indicates that the
        /// process has a handle to the VMO, which isn't necessarily mapped.
        const VIA_HANDLE    = 1 << 3;

        /// When reading a list of VMOs pointed to by a process, indicates that the
        /// process maps the VMO into a VMAR, but doesn't necessarily have a handle to
        /// the VMO.
        const VIA_MAPPING   = 1 << 4;

        /// The VMO is a pager owned VMO created by zx_pager_create_vmo or is
        /// a clone of a VMO with this flag set. Will only be set on VMOs with
        /// the ZX_INFO_VMO_TYPE_PAGED flag set.
        const PAGER_BACKED  = 1 << 5;

        /// The VMO is contiguous.
        const CONTIGUOUS    = 1 << 6;

        /// The VMO can be discarded under memory pressure.
        const DISCARDABLE   = 1 << 7;

        /// The VMO is immutable.
        const IMMUTABLE     = 1 << 8;
    }
}

/// Different operations that `range_change` can perform against any VmMappings that are found.
#[allow(dead_code)]
#[derive(PartialEq, Eq, Clone, Copy)]
pub(super) enum RangeChangeOp {
    Unmap,
    RemoveWrite,
}

#[cfg(test)]
mod tests {
    /// A cache policy is a property of the pages themselves, so it may only
    /// be set while nobody else can be looking at them: no clone reading
    /// through this object, and no mapping of it in any address space. Both
    /// guards answer `BAD_STATE`, and neither had a test -- a cache policy
    /// set under a live mapping leaves that mapping's PTEs saying one thing
    /// and the object another.
    #[test]
    fn a_cache_policy_is_refused_while_a_child_or_a_mapping_can_see_the_pages() {
        use super::*;
        let vmo = VmObject::new_paged(2);
        assert_eq!(vmo.set_cache_policy(CachePolicy::Uncached), Ok(()));

        let with_child = VmObject::new_paged(2);
        let _child = with_child.create_child(false, 0, PAGE_SIZE).unwrap();
        assert_eq!(
            with_child.set_cache_policy(CachePolicy::Uncached),
            Err(ZxError::BAD_STATE),
            "a clone reads through this object's pages",
        );

        let with_mapping = VmObject::new_paged(2);
        with_mapping.append_mapping(Weak::new());
        assert_eq!(
            with_mapping.set_cache_policy(CachePolicy::Uncached),
            Err(ZxError::BAD_STATE),
            "a mapping shows this object's pages in an address space",
        );
        // And the count is a count: the mapping going takes the objection
        // with it.
        with_mapping.forget_mapping();
        assert_eq!(with_mapping.set_cache_policy(CachePolicy::Uncached), Ok(()));
    }

    /// `forget_mapping` saturates. An object whose mappings were all
    /// forgotten and then one forgotten once too often (a bug in the pairing
    /// somewhere else) must still read as "nobody has it mapped", not as
    /// `usize::MAX` mappings -- which is what a wrapping subtraction leaves,
    /// and which refuses every cache policy for the rest of the object's
    /// life.
    #[test]
    fn forgetting_a_mapping_that_was_never_appended_leaves_the_count_at_zero() {
        use super::*;
        let vmo = VmObject::new_paged(1);
        vmo.forget_mapping();
        assert_eq!(
            vmo.set_cache_policy(CachePolicy::Uncached),
            Ok(()),
            "the mapping count went below zero",
        );
    }

    #[test]
    fn initial_content_size_keeps_large_vmos_sparse() {
        use super::*;
        // This must remain a metadata operation even above physical memory.
        let size = (1usize << 40) + 3;
        for unbounded in [false, true] {
            let vmo = VmObject::new_paged_with_options(false, unbounded, size).unwrap();
            assert_eq!(vmo.content_size(), size);
            assert_eq!(vmo.committed_pages_in_range(0, 1), 0);
            assert_eq!(
                vmo.committed_pages_in_range(size / PAGE_SIZE, size / PAGE_SIZE + 1),
                0
            );
            assert_eq!(
                vmo.len(),
                if unbounded {
                    usize::MAX & !(PAGE_SIZE - 1)
                } else {
                    roundup_pages(size)
                }
            );
            let mut bytes = [1u8; 3];
            vmo.read(size - bytes.len(), &mut bytes).unwrap();
            assert_eq!(bytes, [0; 3]);
        }
        assert!(matches!(
            VmObject::new_paged_with_options(false, false, usize::MAX),
            Err(ZxError::OUT_OF_RANGE)
        ));
        assert!(matches!(
            VmObject::new_paged_with_options(false, true, usize::MAX),
            Err(ZxError::OUT_OF_RANGE)
        ));
    }

    use super::*;

    pub fn read_write(vmo: &VmObject) {
        let mut buf = [0u8; 4];
        vmo.write(0, &[0, 1, 2, 3]).unwrap();
        vmo.read(0, &mut buf).unwrap();
        assert_eq!(&buf, &[0, 1, 2, 3]);
    }

    /// The ELF loader's `padzero`: a partial `zero` of a page nobody has
    /// committed yet. On an anonymous VMO that page already reads as zeros,
    /// so `zero` skips it -- but a BORROWER's uncommitted page reads the
    /// CACHE, so the skip left the file's bytes exactly where zeros were
    /// asked for. That is a static binary's `.bss` head, and every process on
    /// the machine died in musl's `__init_tls` before reaching `main`.
    ///
    /// And it must copy up, not zero the cache: the cache is the shared exec
    /// image, so writing through it would corrupt every other borrower and
    /// every later exec of the same file.
    #[test]
    fn zeroing_part_of_a_borrowed_page_zeroes_the_borrower_not_the_cache() {
        let cache = VmObject::new_paged(2);
        cache.write(0, &[0xAA; PAGE_SIZE]).unwrap();
        let b = VmObject::new_paged_borrowing(2, cache.clone(), 0);

        // Nothing committed: the page reads the cache, as it should.
        assert_eq!(b.committed_pages_in_range(0, 2), 0);
        let mut buf = [0u8; 8];
        b.read(8, &mut buf).unwrap();
        assert_eq!(buf, [0xAA; 8], "a clean borrowed page reads the cache");

        // `padzero` over the tail of that same uncommitted page.
        b.zero(8, PAGE_SIZE - 8).unwrap();

        b.read(8, &mut buf).unwrap();
        assert_eq!(buf, [0; 8], "the zeroed tail still read the cache's bytes");
        b.read(0, &mut buf).unwrap();
        assert_eq!(
            buf, [0xAA; 8],
            "the bytes below the zeroed range must be untouched"
        );
        assert_eq!(
            b.committed_pages_in_range(0, 2),
            1,
            "the zero has to copy the page up, not write the cache"
        );

        // The cache -- the shared exec image -- is exactly as it was.
        let mut from_cache = [0u8; 8];
        cache.read(8, &mut from_cache).unwrap();
        assert_eq!(from_cache, [0xAA; 8], "the shared image was written to");
    }

    /// A borrower's clean page IS the cache's frame; only a written page is
    /// private. This is the mechanism that de-duplicates library mappings.
    #[test]
    fn borrower_shares_clean_pages_and_copies_on_write() {
        let cache = VmObject::new_paged(4);
        cache.write(0, &[0xAA; PAGE_SIZE]).unwrap();
        cache.write(PAGE_SIZE, &[0xBB; PAGE_SIZE]).unwrap();

        let b = VmObject::new_paged_borrowing(4, cache.clone(), 0);

        // Clean read resolves to the CACHE's frame -- same physical page, and
        // nothing gets committed in the borrower.
        let cache_paddr = cache.commit_page(0, MMUFlags::READ).unwrap();
        assert_eq!(b.commit_page(0, MMUFlags::READ).unwrap(), cache_paddr);
        assert_eq!(b.committed_pages_in_range(0, 4), 0);
        let mut buf = [0u8; 4];
        b.read(0, &mut buf).unwrap();
        assert_eq!(buf, [0xAA; 4]);

        // Write faults copy up: the borrower now owns a DIFFERENT frame for
        // page 0, with the cache's content as its starting point.
        let priv_paddr = b.commit_page(0, MMUFlags::WRITE).unwrap();
        assert_ne!(priv_paddr, cache_paddr);
        assert_eq!(b.committed_pages_in_range(0, 4), 1);
        b.write(0, &[0x11; 8]).unwrap();
        b.read(0, &mut buf).unwrap();
        assert_eq!(buf, [0x11; 4]);
        let mut tail = [0u8; 4];
        b.read(8, &mut tail).unwrap();
        assert_eq!(tail, [0xAA; 4], "copy-up must start from the cache content");

        // The cache is untouched by the borrower's write...
        cache.read(0, &mut buf).unwrap();
        assert_eq!(buf, [0xAA; 4]);
        // ...and page 1 is still borrowed, so a write INTO the cache is
        // visible through the borrower's clean page (Linux page-cache
        // semantics for unmodified MAP_PRIVATE pages).
        cache.write(PAGE_SIZE, &[0xCC; 4]).unwrap();
        b.read(PAGE_SIZE, &mut buf).unwrap();
        assert_eq!(buf, [0xCC; 4]);
    }

    /// A borrower window starting mid-cache reads the right pages.
    #[test]
    fn borrower_honours_base_offset() {
        let cache = VmObject::new_paged(4);
        cache.write(2 * PAGE_SIZE, &[0x77; 8]).unwrap();
        let b = VmObject::new_paged_borrowing(2, cache, 2 * PAGE_SIZE);
        let mut buf = [0u8; 8];
        b.read(0, &mut buf).unwrap();
        assert_eq!(buf, [0x77; 8]);
    }

    /// Pages beyond the cache window are ordinary demand-zero private pages
    /// (the BSS tail of a mapping), and writing them never touches the cache.
    #[test]
    fn borrower_tail_beyond_cache_is_demand_zero() {
        let cache = VmObject::new_paged(1);
        cache.write(0, &[0xAA; 4]).unwrap();
        let b = VmObject::new_paged_borrowing(3, cache.clone(), 0);
        // Assert demand-zero by IDENTITY (the shared zero frame), not by
        // content: `physical::tests::read_write` maps raw paddr 0x1000 and
        // writes through it, and in the libos mock allocator that address can
        // be the lazily-allocated global ZERO_FRAME itself -- a pre-existing
        // test-environment collision (`zero_page_write` sits ignored for the
        // same reason) that made a content check order-dependent.
        assert_eq!(
            b.commit_page(1, MMUFlags::READ).unwrap(),
            kernel_hal::mem::ZERO_FRAME.paddr(),
        );
        let mut buf = [0u8; 4];
        b.write(PAGE_SIZE, &[0x55; 4]).unwrap();
        b.read(PAGE_SIZE, &mut buf).unwrap();
        assert_eq!(buf, [0x55; 4]);
        assert_eq!(cache.committed_pages_in_range(0, 1), 1);
    }

    /// A capped borrower stops resolving into the cache past `visible`, so an
    /// ELF BSS window cannot leak the next bytes of the image file.
    #[test]
    fn borrower_capped_visible_hides_the_rest_of_the_cache() {
        let cache = VmObject::new_paged(2);
        cache.write(0, &[0xAA; 4]).unwrap();
        cache.write(PAGE_SIZE, &[0xBB; 4]).unwrap();
        let b = VmObject::new_paged_borrowing_capped(2, cache.clone(), 0, 8);
        let mut buf = [0u8; 4];
        b.read(0, &mut buf).unwrap();
        assert_eq!(buf, [0xAA; 4]);
        // Past the 8-byte window the second cache page must not appear.
        assert_eq!(
            b.commit_page(1, MMUFlags::READ).unwrap(),
            kernel_hal::mem::ZERO_FRAME.paddr(),
        );
    }

    /// fork keeps the borrow: the child's untouched pages still read the
    /// cache, its copied pages stay private.
    #[test]
    fn borrower_fork_copy_keeps_borrowing() {
        let cache = VmObject::new_paged(2);
        cache.write(0, &[0xAA; 4]).unwrap();
        cache.write(PAGE_SIZE, &[0xBB; 4]).unwrap();
        let b = VmObject::new_paged_borrowing(2, cache.clone(), 0);
        b.write(0, &[0x11; 4]).unwrap(); // dirty page 0

        let child = b.fork_copy().unwrap();
        let mut buf = [0u8; 4];
        child.read(0, &mut buf).unwrap();
        assert_eq!(buf, [0x11; 4], "dirtied page must be copied to the child");
        child.read(PAGE_SIZE, &mut buf).unwrap();
        assert_eq!(
            buf, [0xBB; 4],
            "clean page must still borrow from the cache"
        );
        // Writes in the child stay in the child.
        child.write(PAGE_SIZE, &[0x22; 4]).unwrap();
        b.read(PAGE_SIZE, &mut buf).unwrap();
        assert_eq!(buf, [0xBB; 4]);
    }

    /// The hidden-node snapshot tree must refuse borrowers: a hidden parent
    /// knows nothing of the cache and would resolve clean pages to zeros.
    #[test]
    fn borrower_refuses_create_child() {
        let cache = VmObject::new_paged(1);
        let b = VmObject::new_paged_borrowing(1, cache, 0);
        assert!(b.create_child(false, 0, PAGE_SIZE).is_err());
    }
}

/// The runs of `[first, end)` none of the windows `shown` (each a
/// `[start, end)` of pages) covers, in order.
pub(crate) fn unseen_runs(
    first: usize,
    end: usize,
    shown: &[(usize, usize)],
) -> Vec<(usize, usize)> {
    let mut covered: Vec<(usize, usize)> = shown
        .iter()
        .map(|&(a, b)| (a.max(first), b.min(end)))
        .filter(|&(a, b)| a < b)
        .collect();
    covered.sort_unstable();
    let mut runs = Vec::new();
    let mut at = first;
    for (a, b) in covered {
        if a > at {
            runs.push((at, a));
        }
        at = at.max(b);
    }
    if at < end {
        runs.push((at, end));
    }
    runs
}

#[cfg(test)]
mod size_tests;

#[cfg(test)]
mod slice_tests;
