#![cfg_attr(not(any(test, feature = "std")), no_std)]

extern crate alloc;
extern crate log;

use alloc::{
    collections::{BTreeMap, BTreeSet},
    string::{String, ToString},
    sync::{Arc, Weak},
    vec::Vec,
};
use core::any::Any;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use rcore_fs::vfs::*;
use spin::{Mutex, RwLock, RwLockWriteGuard};

/// tmpfs's `NAME_MAX`: a name of more than 255 bytes (as userspace wrote
/// them, an escaped non-UTF-8 byte being one) is `ENAMETOOLONG` for a
/// lookup and for every call that makes one (`simple_lookup`). Such names
/// were made, and kept a file no `NAME_MAX` buffer can name.
fn name_fits(name: &str) -> Result<()> {
    match rcore_fs::path_bytes::path_byte_len(name) > 255 {
        true => Err(FsError::NameTooLong),
        false => Ok(()),
    }
}

/// Size of a storage block. File content is kept as a list of independently
/// allocated blocks instead of one contiguous `Vec<u8>`, so that growing a
/// file (the common sequential-write case) only appends a block rather than
/// reallocating and copying the entire file each time it outgrows its
/// capacity. This mirrors how a real kernel keeps file data in page-sized
/// units and removes the O(n) realloc-copy that dominated large writes.
const BLOCK: usize = 4096;

/// Materialized ramfs/tmpfs/memfd bytes across every mount.
///
/// With [`set_page_backend`] installed (kernel boot), each block is a physical
/// frame — like Linux tmpfs — so `/tmp` can hold multi‑GB downloads without
/// densifying the fixed ~512 MiB kernel heap. Without a backend (tests),
/// blocks are heap `Box`es. Past [`bytes_cap`] a write answers
/// [`FsError::NoDeviceSpace`] instead of panicking the machine.
static RAMFS_LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);

/// The wall clock the inode times are read from, set once by the kernel
/// ([`set_clock`]). Without one every time is 0, which is what every time
/// was: a ramfs kept no time of its own, so `stat` on anything in `/tmp`,
/// `/run` or `/dev/shm` said 1970 for all three, whatever had been written
/// (open_posix `mmap/13-1`, `mmap/14-1`), and `make` over files there could
/// never tell old from new.
static CLOCK: spin::Once<fn() -> Timespec> = spin::Once::new();

/// Give every ramfs its clock: seconds and nanoseconds since the epoch.
/// Only the first call counts.
pub fn set_clock(clock: fn() -> Timespec) {
    CLOCK.call_once(|| clock);
}

/// The time now, or 0 when no clock was set.
fn now() -> Timespec {
    CLOCK
        .get()
        .map_or(Timespec { sec: 0, nsec: 0 }, |clock| clock())
}

/// How long an access time may lag behind before a read moves it again,
/// with nothing changed since: Linux's `relatime` day.
const RELATIME_SECS: i64 = 24 * 60 * 60;

/// Whether a read at `now` moves the access time, as `relatime` decides
/// (`relatime_need_update()`): when the last access is not later than the
/// last change, or a day old.
fn read_moves_atime(extra: &Metadata, now: Timespec) -> bool {
    !later(extra.atime, extra.mtime)
        || !later(extra.atime, extra.ctime)
        || now.sec - extra.atime.sec >= RELATIME_SECS
}

/// Whether `a` is strictly later than `b`.
fn later(a: Timespec, b: Timespec) -> bool {
    (a.sec, a.nsec) > (b.sec, b.nsec)
}

/// `inode_set_mtime_to_ts(inode, inode_set_ctime_current(inode))`: the
/// content (of a file, or the names in a directory) changed now.
fn modified(extra: &mut Metadata, now: Timespec) {
    extra.mtime = now;
    extra.ctime = now;
}

/// Shared ceiling for all ramfs content (`/tmp`, `/run`, `/dev/shm`, memfd).
/// Boot sets this to **MemTotal / 2** (Linux tmpfs default). Fallback before
/// that (and in unit tests) is 128 MiB.
static RAMFS_BYTES_CAP: AtomicUsize = AtomicUsize::new(128 * 1024 * 1024);

/// Override the live-bytes ceiling (boot: MemTotal/2; tests: small caps).
pub fn set_bytes_cap(bytes: usize) {
    RAMFS_BYTES_CAP.store(bytes, Ordering::Relaxed);
}

/// Current live-bytes ceiling (what `df` reports as total size).
pub fn bytes_cap() -> usize {
    RAMFS_BYTES_CAP.load(Ordering::Relaxed)
}

/// How many materialized ramfs bytes are live right now (tests / `df`).
pub fn ramfs_live_bytes() -> usize {
    RAMFS_LIVE_BYTES.load(Ordering::Relaxed)
}

/// Allocate a [`BLOCK`]-byte page for file data. Returns a writable pointer
/// (kernel virt) or `None` if out of frames.
pub type PageAllocFn = fn() -> Option<*mut u8>;
/// Free a page previously returned by the matching [`PageAllocFn`].
pub type PageFreeFn = fn(*mut u8);

struct PageBackend {
    alloc: PageAllocFn,
    free: PageFreeFn,
}

static PAGE_BACKEND: Mutex<Option<PageBackend>> = Mutex::new(None);
/// Mirrors `PAGE_BACKEND.is_some()` for readers that must not wait: the OOM
/// report asks it, and `RamBlock::alloc_zeroed` holds `PAGE_BACKEND` across a
/// frame allocation whose failure path logs, and logging allocates.
static PAGE_BACKEND_SET: AtomicBool = AtomicBool::new(false);

/// Install page alloc/free hooks (kernel: PhysFrame). Leave unset for heap Box.
/// Call once at boot before mounting tmpfs.
pub fn set_page_backend(alloc: PageAllocFn, free: PageFreeFn) {
    *PAGE_BACKEND.lock() = Some(PageBackend { alloc, free });
    PAGE_BACKEND_SET.store(true, Ordering::Release);
}

/// Clear the page backend (tests that need heap Box after a previous install).
#[cfg(test)]
pub fn clear_page_backend() {
    *PAGE_BACKEND.lock() = None;
    PAGE_BACKEND_SET.store(false, Ordering::Release);
}

/// Whether [`set_page_backend`] is installed (frames) vs heap `Box`.
///
/// Lock-free: see [`PAGE_BACKEND_SET`].
pub fn page_backend_installed() -> bool {
    PAGE_BACKEND_SET.load(Ordering::Acquire)
}

/// Cap that is safe when file pages are still `Box` on the kernel heap.
/// A MemTotal/2 ceiling without [`set_page_backend`] would densify the fixed
/// ~512 MiB heap until `alloc_error` — ENOSPC here is the lesser evil.
const HEAP_BACKEND_SAFE_CAP: usize = 128 * 1024 * 1024;

/// Ceiling used for charging: the configured cap, but never above
/// [`HEAP_BACKEND_SAFE_CAP`] while pages still come from the heap `Box` path.
fn effective_cap() -> usize {
    let cap = bytes_cap();
    if PAGE_BACKEND.lock().is_some() {
        cap
    } else {
        cap.min(HEAP_BACKEND_SAFE_CAP)
    }
}

fn charge_block() -> Result<()> {
    let mut cur = RAMFS_LIVE_BYTES.load(Ordering::Relaxed);
    let cap = effective_cap();
    loop {
        let Some(new) = cur.checked_add(BLOCK) else {
            return Err(FsError::NoDeviceSpace);
        };
        if new > cap {
            return Err(FsError::NoDeviceSpace);
        }
        match RAMFS_LIVE_BYTES.compare_exchange_weak(cur, new, Ordering::AcqRel, Ordering::Relaxed)
        {
            Ok(_) => return Ok(()),
            Err(actual) => cur = actual,
        }
    }
}

fn release_block() {
    RAMFS_LIVE_BYTES.fetch_sub(BLOCK, Ordering::Release);
}

/// The ceiling of ONE mount, `mount -t tmpfs -o size=...`, on top of the
/// pool every ramfs shares: Linux's `sbinfo->max_blocks`. A block is
/// charged here before the pool and given back to both.
pub struct Limit {
    cap: usize,
    used: AtomicUsize,
}

impl Limit {
    fn charge(&self) -> Result<()> {
        let mut cur = self.used.load(Ordering::Relaxed);
        loop {
            let new = cur.checked_add(BLOCK).ok_or(FsError::NoDeviceSpace)?;
            if new > self.cap {
                return Err(FsError::NoDeviceSpace);
            }
            match self
                .used
                .compare_exchange_weak(cur, new, Ordering::AcqRel, Ordering::Relaxed)
            {
                Ok(_) => return Ok(()),
                Err(actual) => cur = actual,
            }
        }
    }

    fn release(&self) {
        self.used.fetch_sub(BLOCK, Ordering::Release);
    }
}

/// A block charged to `limit` (if any) and then to the pool, or to neither.
fn charge_block_to(limit: &Option<Arc<Limit>>) -> Result<()> {
    if let Some(l) = limit {
        l.charge()?;
    }
    charge_block().map_err(|e| {
        if let Some(l) = limit {
            l.release();
        }
        e
    })
}

/// One file-data page: frame-backed when [`set_page_backend`] is installed,
/// otherwise a heap `Box` (tests / hosted).
struct RamBlock {
    kind: RamBlockKind,
    /// The mount's ceiling it was charged to.
    limit: Option<Arc<Limit>>,
}

enum RamBlockKind {
    Heap(alloc::boxed::Box<[u8]>),
    Page(*mut u8),
}

// Page pointers are only touched under the owning inode lock.
unsafe impl Send for RamBlock {}
unsafe impl Sync for RamBlock {}

impl RamBlock {
    fn alloc_zeroed(limit: &Option<Arc<Limit>>) -> Result<Self> {
        charge_block_to(limit)?;
        let release_block = || {
            release_block();
            if let Some(l) = limit {
                l.release();
            }
        };
        let backend = PAGE_BACKEND.lock();
        if let Some(ref b) = *backend {
            match (b.alloc)() {
                Some(ptr) => {
                    // Backend may already zero (PhysFrame::new_zero); be sure.
                    unsafe {
                        core::ptr::write_bytes(ptr, 0, BLOCK);
                    }
                    Ok(RamBlock {
                        kind: RamBlockKind::Page(ptr),
                        limit: limit.clone(),
                    })
                }
                None => {
                    release_block();
                    Err(FsError::NoDeviceSpace)
                }
            }
        } else {
            let mut v = Vec::new();
            if v.try_reserve_exact(BLOCK).is_err() {
                release_block();
                return Err(FsError::NoDeviceSpace);
            }
            v.resize(BLOCK, 0);
            Ok(RamBlock {
                kind: RamBlockKind::Heap(v.into_boxed_slice()),
                limit: limit.clone(),
            })
        }
    }

    fn alloc_from(src: &[u8], limit: &Option<Arc<Limit>>) -> Result<Self> {
        debug_assert_eq!(src.len(), BLOCK);
        let mut b = Self::alloc_zeroed(limit)?;
        b.as_mut_slice().copy_from_slice(src);
        Ok(b)
    }

    fn as_slice(&self) -> &[u8] {
        match &self.kind {
            RamBlockKind::Heap(b) => b.as_ref(),
            RamBlockKind::Page(ptr) => unsafe { core::slice::from_raw_parts(*ptr, BLOCK) },
        }
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
        match &mut self.kind {
            RamBlockKind::Heap(b) => b.as_mut(),
            RamBlockKind::Page(ptr) => unsafe { core::slice::from_raw_parts_mut(*ptr, BLOCK) },
        }
    }
}

impl Drop for RamBlock {
    fn drop(&mut self) {
        match &self.kind {
            RamBlockKind::Heap(_) => release_block(),
            RamBlockKind::Page(ptr) => {
                let p = *ptr;
                if let Some(ref b) = *PAGE_BACKEND.lock() {
                    (b.free)(p);
                }
                release_block();
            }
        }
        if let Some(l) = &self.limit {
            l.release();
        }
    }
}

/// Paged byte buffer: `len` logical bytes stored SPARSELY across `BLOCK`-sized
/// blocks — a block not in the map is a hole that reads back as zeros and costs no memory.
///
/// Sparseness is load-bearing, matching Linux tmpfs/memfd semantics: clients
/// size shm files far beyond what they touch. foot ftruncates its
/// wl_shm buffer pool memfd to 512 MiB and then writes only the few MiB it
/// actually renders; the previous eager zero-filled `resize` allocated all
/// 131k blocks from the kernel heap in that one call and OOM-panicked the
/// whole desktop. Blocks now materialize only when first written.
/// The blocks of one file, by block number: only the ones that hold data.
///
/// It was a vector with a slot for every block of the file's LENGTH, holes
/// included: 24 bytes of kernel heap per 4 KiB however little the file held,
/// so the slots needed a budget of their own, and a write of one byte 10 GB
/// into a file (xfstests generic/130) was ENOSPC on a tmpfs with room for
/// it. A hole is now nothing at all, wherever it is.
#[derive(Default)]
struct PagedBytes {
    blocks: BTreeMap<usize, RamBlock>,
    /// Blocks `fallocate` gave room to that nothing has written yet: they
    /// read as zeros and are holes to `SEEK_DATA` (an unwritten shmem
    /// folio is not uptodate), but the room is taken.
    unwritten: BTreeSet<usize>,
    len: usize,
    /// The ceiling of the mount the file is on, if it has one.
    limit: Option<Arc<Limit>>,
}

impl PagedBytes {
    /// How many blocks hold data: the length less its holes.
    fn resident_blocks(&self) -> usize {
        self.blocks.len()
    }

    /// Where `lseek(SEEK_DATA)` (`data`) or `lseek(SEEK_HOLE)` from `offset`
    /// lands, a block at a time as `mapping_seek_hole_data` goes a page at a
    /// time: `None` past the end, or when no data follows. The end of the
    /// file is a hole.
    fn seek_data_hole(&self, data: bool, offset: usize) -> Option<usize> {
        if offset >= self.len {
            return None;
        }
        let first = offset / BLOCK;
        let at = if data {
            let k = *self
                .blocks
                .range(first..)
                .find(|(k, _)| !self.unwritten.contains(k))?
                .0;
            k * BLOCK
        } else {
            let mut k = first;
            for (&key, _) in self.blocks.range(first..) {
                if key != k || self.unwritten.contains(&key) {
                    break;
                }
                k += 1;
            }
            k * BLOCK
        };
        let at = at.max(offset);
        match (data, at < self.len) {
            (true, true) => Some(at),
            (true, false) => None,
            (false, _) => Some(at.min(self.len)),
        }
    }

    /// Make `[offset, offset + len)` read as zeros, giving back every block
    /// wholly inside it (`shmem_fallocate` with `FALLOC_FL_PUNCH_HOLE`):
    /// the partial blocks at either edge are zeroed where they stand. Never
    /// past the end, and the length does not change.
    fn punch(&mut self, offset: usize, len: usize) {
        let end = offset.saturating_add(len).min(self.len);
        if offset >= end {
            return;
        }
        let first_full = offset.div_ceil(BLOCK);
        let last_full = end / BLOCK; // one past
        let mut zero = |bi: usize, from: usize, to: usize| {
            if let Some(b) = self.blocks.get_mut(&bi) {
                b.as_mut_slice()[from..to].fill(0);
            }
        };
        if first_full > last_full {
            // Inside one block.
            zero(
                offset / BLOCK,
                offset % BLOCK,
                end - (offset / BLOCK) * BLOCK,
            );
            return;
        }
        if offset % BLOCK != 0 {
            zero(offset / BLOCK, offset % BLOCK, BLOCK);
        }
        if end % BLOCK != 0 && end / BLOCK >= first_full {
            zero(end / BLOCK, 0, end % BLOCK);
        }
        let gone: Vec<usize> = self
            .blocks
            .range(first_full..last_full)
            .map(|(&k, _)| k)
            .collect();
        for k in gone {
            self.blocks.remove(&k);
            self.unwritten.remove(&k);
        }
    }

    /// `shmem_fallocate`: give room to every block of `[offset, offset +
    /// len)` that has none, past the end too, as unwritten blocks. All or
    /// nothing: on `NoDeviceSpace` the blocks this call took are given back.
    fn preallocate(&mut self, offset: usize, len: usize) -> Result<()> {
        let end = offset.checked_add(len).ok_or(FsError::NoDeviceSpace)?;
        let mut taken = Vec::new();
        for bi in offset / BLOCK..end.div_ceil(BLOCK) {
            if self.blocks.contains_key(&bi) {
                continue;
            }
            match RamBlock::alloc_zeroed(&self.limit) {
                Ok(b) => {
                    self.blocks.insert(bi, b);
                    self.unwritten.insert(bi);
                    taken.push(bi);
                }
                Err(e) => {
                    for bi in taken {
                        self.blocks.remove(&bi);
                        self.unwritten.remove(&bi);
                    }
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    /// An empty file charged to `limit`.
    fn limited(limit: Option<Arc<Limit>>) -> Self {
        Self {
            blocks: BTreeMap::new(),
            unwritten: BTreeSet::new(),
            len: 0,
            limit,
        }
    }

    #[inline]
    fn len(&self) -> usize {
        self.len
    }

    /// Resize to `new_len`. Growing exposes a hole (zeros, no allocation);
    /// shrinking drops unreachable [`RamBlock`]s (which release the charge)
    /// and zeroes the stale tail of the last partial block so a later grow
    /// does not resurrect old bytes.
    fn resize(&mut self, new_len: usize) {
        let nblocks = new_len.div_ceil(BLOCK);
        // Everything from block `nblocks` on is past the end now.
        drop(self.blocks.split_off(&nblocks));
        drop(self.unwritten.split_off(&nblocks));
        if new_len < self.len {
            let off = new_len % BLOCK;
            if off != 0 {
                if let Some(b) = self.blocks.get_mut(&(new_len / BLOCK)) {
                    for x in &mut b.as_mut_slice()[off..] {
                        *x = 0;
                    }
                }
            }
        }
        self.len = new_len;
    }

    fn read_at(&self, offset: usize, buf: &mut [u8]) -> usize {
        if offset >= self.len {
            return 0;
        }
        let n = buf.len().min(self.len - offset);
        let mut done = 0;
        while done < n {
            let pos = offset + done;
            let bi = pos / BLOCK;
            let bo = pos % BLOCK;
            let chunk = (BLOCK - bo).min(n - done);
            match self.blocks.get(&bi) {
                Some(b) => buf[done..done + chunk].copy_from_slice(&b.as_slice()[bo..bo + chunk]),
                // Hole: reads as zeros.
                None => buf[done..done + chunk].fill(0),
            }
            done += chunk;
        }
        n
    }

    /// Write `buf` at `offset`. Materializing a new block can refuse with
    /// [`FsError::NoDeviceSpace`] when the shared ramfs ceiling is hit or the
    /// page/heap backend cannot hold another page — never panic the machine.
    fn write_at(&mut self, offset: usize, buf: &[u8]) -> Result<usize> {
        self.write_at_as(offset, buf, false)
    }

    /// [`Self::write_at`]; `dense` gives a block to zeros too, as a
    /// `write(2)` of zeros takes room on a tmpfs (`shmem_write_begin`), so
    /// a disk filled with `dd if=/dev/zero` is full and `SEEK_DATA` finds
    /// what was written. Without it (writeback of a mapping) an all-zero
    /// block into a hole stays a hole.
    fn write_at_as(&mut self, offset: usize, buf: &[u8], dense: bool) -> Result<usize> {
        let end = offset
            .checked_add(buf.len())
            .ok_or(FsError::NoDeviceSpace)?;
        let mut done = 0;
        while done < buf.len() {
            let pos = offset + done;
            let bi = pos / BLOCK;
            let bo = pos % BLOCK;
            let chunk = (BLOCK - bo).min(buf.len() - done);
            match self.blocks.get_mut(&bi) {
                Some(b) => {
                    b.as_mut_slice()[bo..bo + chunk].copy_from_slice(&buf[done..done + chunk]);
                    if !self.unwritten.is_empty() {
                        self.unwritten.remove(&bi);
                    }
                }
                None => {
                    // First write materializes the block. A fully covered block
                    // skips the zero-fill. An all-zero write into a hole stays a
                    // hole (no allocation) — matches sparse file semantics and
                    // avoids densification from zero writeback.
                    if !dense && buf[done..done + chunk].iter().all(|&b| b == 0) {
                        done += chunk;
                        continue;
                    }
                    let b = if bo == 0 && chunk == BLOCK {
                        RamBlock::alloc_from(&buf[done..done + chunk], &self.limit)
                    } else {
                        RamBlock::alloc_zeroed(&self.limit).map(|mut b| {
                            b.as_mut_slice()[bo..bo + chunk]
                                .copy_from_slice(&buf[done..done + chunk]);
                            b
                        })
                    };
                    match b {
                        Ok(b) => {
                            self.blocks.insert(bi, b);
                        }
                        // What was written before the space ran out stays
                        // written, and is what the write says it did.
                        Err(e) if done == 0 => return Err(e),
                        Err(_) => break,
                    }
                }
            }
            done += chunk;
        }
        let _ = end;
        if offset + done > self.len {
            self.len = offset + done;
        }
        Ok(done)
    }
}

pub struct RamFS {
    root: Arc<LockedINode>,
    /// `size=`: what this mount may hold, apart from the shared pool.
    limit: Option<Arc<Limit>>,
    /// Held for the whole of a directory rename.
    ///
    /// Moving a directory has to check that the destination is not inside the
    /// directory being moved, and that check is worth nothing if another
    /// rename can run between it and the move: two threads swapping
    /// `a/b` and `b/a` would each see a legal destination and leave a cycle
    /// with no name, unreachable and unfreeable. Linux serialises
    /// cross-directory renames on `s_vfs_rename_mutex` for exactly this, and
    /// so does this. Taken before any inode lock, and by nothing else.
    rename: spin::Mutex<()>,
    /// Every inode of this mount by number, for `open_by_handle_at`
    /// (`shmem_fh_to_dentry`). Each one takes itself out as it goes.
    by_ino: Mutex<BTreeMap<usize, Weak<LockedINode>>>,
}

impl FileSystem for RamFS {
    fn sync(&self) -> Result<()> {
        Ok(())
    }

    fn root_inode(&self) -> Arc<dyn INode> {
        Arc::clone(&self.root) as _
    }

    fn info(&self) -> FsInfo {
        // One shared pool for every ramfs mount: `df /tmp` must show the
        // ceiling (MemTotal/2 after boot) so a download that landed here gets
        // ENOSPC with a visible reason, not a kernel panic.
        let (used, cap) = match &self.limit {
            // A mount with a size of its own shows that size, and what of it
            // is used, as `df` does for `size=` on Linux.
            Some(l) => (l.used.load(Ordering::Relaxed), l.cap.min(effective_cap())),
            None => (ramfs_live_bytes(), effective_cap()),
        };
        let total = cap / BLOCK;
        let free = cap.saturating_sub(used) / BLOCK;
        FsInfo {
            bsize: BLOCK,
            frsize: BLOCK,
            blocks: total,
            bfree: free,
            bavail: free,
            files: inode_cap(),
            ffree: inode_cap().saturating_sub(ramfs_inodes()),
            namemax: 255,
            ftype: rcore_fs::vfs::TMPFS_MAGIC,
        }
    }

    /// A read moves the access time here, under the mode it is given
    /// ([`INode::read_at_atime`]).
    fn updates_atime(&self) -> bool {
        true
    }
}

impl RamFS {
    /// A ramfs that holds at most `bytes` of file data (rounded up to a
    /// block), as `mount -t tmpfs -o size=` makes: past it a write is
    /// `ENOSPC` though the shared pool has room.
    pub fn new_limited(bytes: usize) -> Arc<Self> {
        let limit = Arc::new(Limit {
            cap: bytes.div_ceil(BLOCK).saturating_mul(BLOCK),
            used: AtomicUsize::new(0),
        });
        Self::with_limit(Some(limit))
    }

    pub fn new() -> Arc<Self> {
        Self::with_limit(None)
    }

    fn with_limit(limit: Option<Arc<Limit>>) -> Arc<Self> {
        let root = Arc::new(LockedINode(RwLock::new(RamFSINode {
            this: Weak::default(),
            parent: Weak::default(),
            children: BTreeMap::new(),
            content: PagedBytes::default(),
            extra: Metadata {
                // A ramfs is a device of its own, like every tmpfs.
                dev: anon_dev(),
                inode: new_inode_id(),
                size: 0,
                blk_size: 0,
                blocks: 0,
                atime: now(),
                mtime: now(),
                ctime: now(),
                type_: FileType::Dir,
                mode: 0o777,
                nlinks: 1,
                uid: 0,
                gid: 0,
                rdev: 0,
            },
            fs: Weak::default(),
            xattrs: BTreeMap::new(),
            flags: 0,
            btime: now(),
            _counted: InodeCount::root(),
        })));
        let fs = Arc::new(RamFS {
            root,
            limit,
            rename: spin::Mutex::new(()),
            by_ino: Mutex::new(BTreeMap::new()),
        });
        fs.by_ino
            .lock()
            .insert(fs.root.0.read().extra.inode, Arc::downgrade(&fs.root));
        let mut root = fs.root.0.write();
        root.parent = Arc::downgrade(&fs.root);
        root.this = Arc::downgrade(&fs.root);
        root.fs = Arc::downgrade(&fs);
        // The root's `extra.inode` is the id `new_inode_id()` gave it above.
        // It used to be overwritten here with
        // `Arc::into_raw(root.this.upgrade().unwrap()) as usize`, which is two
        // bugs in one line. The number is what `stat(2)` answers as `st_ino`,
        // so `stat /tmp` handed any unprivileged process a live kernel heap
        // ADDRESS -- on bare metal a higher-half one, which is as much of the
        // kernel's layout as KASLR exists to hide. And `Arc::into_raw` takes
        // the reference without ever giving it back: the strong count stayed
        // one too high forever, so the root node -- and through its `children`
        // map the whole filesystem -- could never be freed.
        //
        // Nothing wanted the pointer. What the id has to be is unique, which
        // the counter already guarantees, and [`lock_multiple`] now relies on
        // exactly that.
        drop(root);
        fs
    }
}

struct RamFSINode {
    /// Reference to parent INode
    parent: Weak<LockedINode>,
    /// Reference to myself
    this: Weak<LockedINode>,
    /// Reference to children INodes
    children: BTreeMap<String, Arc<LockedINode>>,
    /// Content of the file (paged storage; see [`PagedBytes`])
    content: PagedBytes,
    /// INode metadata
    extra: Metadata,
    /// Reference to FS
    fs: Weak<RamFS>,
    /// Extended attributes (`simple_xattrs` of a Linux tmpfs inode).
    xattrs: BTreeMap<String, Vec<u8>>,
    /// The `chattr` flags a tmpfs keeps (`FS_FL_USER_MODIFIABLE` of
    /// `shmem_fileattr_set`): immutable, append-only, nodump, noatime.
    flags: u32,
    /// When it was made (`statx` `STATX_BTIME`, as shmem's `i_crtime`).
    btime: Timespec,
    /// Its place among [`RAMFS_INODES`], given back when it goes.
    _counted: InodeCount,
}

impl Drop for RamFSINode {
    fn drop(&mut self) {
        if let Some(fs) = self.fs.upgrade() {
            fs.by_ino.lock().remove(&self.extra.inode);
        }
        if !self.xattrs.is_empty() {
            xattr_gone(self.extra.dev, self.extra.inode);
        }
    }
}

/// Inodes of every ramfs, files and directories. Each one is kernel heap (a
/// couple of hundred bytes and its name) however little it holds, and
/// nothing counted them: a loop of `open(O_CREAT)` in `/tmp` took the heap
/// a few hundred bytes at a time. Linux bounds a tmpfs by `nr_inodes`
/// (`ENOSPC` past it); this is that bound, shared by every mount.
static RAMFS_INODES: AtomicUsize = AtomicUsize::new(0);

/// How many inodes every ramfs together may hold: one for every four blocks
/// of the pool, and never fewer than 65536. Linux's default is one per two
/// pages of RAM, but its inodes do not come out of a heap an eighth of RAM.
pub fn inode_cap() -> usize {
    (bytes_cap() / BLOCK / 4).max(65536)
}

/// Inodes held by every ramfs right now.
pub fn ramfs_inodes() -> usize {
    RAMFS_INODES.load(Ordering::Relaxed)
}

/// One inode counted in [`RAMFS_INODES`].
struct InodeCount(());

impl InodeCount {
    /// Count one more inode, or refuse it (`ENOSPC`).
    fn take() -> Result<Self> {
        if RAMFS_INODES.fetch_add(1, Ordering::AcqRel) >= inode_cap() {
            RAMFS_INODES.fetch_sub(1, Ordering::AcqRel);
            return Err(FsError::NoDeviceSpace);
        }
        Ok(InodeCount(()))
    }

    /// Count a mount's root, which a mount cannot do without.
    fn root() -> Self {
        RAMFS_INODES.fetch_add(1, Ordering::AcqRel);
        InodeCount(())
    }
}

impl Drop for InodeCount {
    fn drop(&mut self) {
        RAMFS_INODES.fetch_sub(1, Ordering::AcqRel);
    }
}

struct LockedINode(RwLock<RamFSINode>);

/// Whether `inode` is one of a [`RamFS`], told by its type alone: nothing is
/// asked of the inode, which may belong to any filesystem.
pub fn is_ramfs_inode(inode: &dyn INode) -> bool {
    inode.downcast_ref::<LockedINode>().is_some()
}

impl LockedINode {
    fn write_as(&self, offset: usize, buf: &[u8], dense: bool) -> Result<usize> {
        let mut file = self.0.write();
        if file.extra.type_ == FileType::Dir {
            return Err(FsError::IsDir);
        }
        // Immutable: no write at all. Append-only: only at the end.
        if file.immutable() || (file.locked() && offset != file.content.len()) {
            return Err(FsError::NotPermitted);
        }
        let before = file.content.len();
        let n = file.content.write_at_as(offset, buf, dense)?;
        // `file_update_time()`; a write of nothing changes nothing.
        if n > 0 {
            modified(&mut file.extra, now());
        }
        // Growth telemetry: a ramfs file silently growing without bound is a
        // kernel-heap leak (each 4 KiB block is a heap allocation) — the
        // desktop OOM was ~456 MiB of such blocks with no obvious owner. Warn
        // each time a file crosses another 32 MiB boundary, with its inode id
        // so the writer can be identified.
        let after = file.content.len();
        const STEP: usize = 32 * 1024 * 1024;
        if after / STEP > before / STEP {
            log::warn!(
                "[ramfs] inode={} grew to {} MiB (write_at offset={})",
                file.extra.inode,
                after >> 20,
                offset
            );
        }
        Ok(n)
    }

    /// Move the directory `old_name` out of `self` and into `target` under
    /// `new_name`.
    ///
    /// The entry changes hands and the directory's `..` follows it, so the two
    /// `children` maps and the moved node's `parent` all have to change
    /// together. Three inodes at most, and `self` and `target` are the same one
    /// for a rename inside one directory, so the locks are taken through
    /// [`lock_multiple`] over the DISTINCT set -- see what that function needs
    /// from its callers.
    fn move_dir(&self, old_name: &str, target: &Arc<dyn INode>, new_name: &str) -> Result<()> {
        let target = target
            .downcast_ref::<LockedINode>()
            .ok_or(FsError::NotSameFs)?;
        // Serialise against every other directory rename in this filesystem
        // before looking at anything, so the loop check below still holds when
        // the move happens. See `RamFS::rename`.
        let fs = self.0.read().fs.upgrade().ok_or(FsError::EntryNotFound)?;
        let _rename = fs.rename.lock();

        let elem = match self.0.read().children.get(old_name) {
            Some(elem) => Arc::clone(elem),
            None => return Err(FsError::EntryNotFound),
        };
        if target.0.read().extra.type_ != FileType::Dir {
            return Err(FsError::NotDir);
        }
        // A directory cannot be moved into itself or into anything below it:
        // the subtree would have no name left, so nothing could reach it and
        // nothing could free it. Linux answers `EINVAL`; walk up from the
        // destination and refuse if the directory being moved is on the way.
        //
        // `ptr_eq` and not the inode id, because the id is only unique within
        // one filesystem and this walk cannot leave one anyway.
        let mut at = target.0.read().this.upgrade();
        while let Some(node) = at {
            if Arc::ptr_eq(&node, &elem) {
                return Err(FsError::InvalidParam);
            }
            let parent = node.0.read().parent.upgrade();
            at = match parent {
                // The root is its own parent, so stop there rather than
                // walking in place forever.
                Some(p) if !Arc::ptr_eq(&p, &node) => Some(p),
                _ => None,
            };
        }

        let same_dir = core::ptr::eq(self, target);
        let locks: &[&RwLock<RamFSINode>] = if same_dir {
            &[&self.0, &elem.0]
        } else {
            &[&self.0, &target.0, &elem.0]
        };
        let mut guards = lock_multiple(locks).into_iter();
        let mut from = guards.next().unwrap();
        if same_dir {
            let mut moved = guards.next().unwrap();
            // The caller cleared the destination before this lock was taken, so
            // say again under it that the name is free.
            if from.children.contains_key(new_name) {
                return Err(FsError::EntryExist);
            }
            // Whether the removal comes before or after the insert makes no
            // difference: `move_` returns early when the two names are the same
            // inode, so `old_name != new_name` holds here. Written down because
            // swapping the two lines is a mutation no test can catch, and the
            // reason is the guard above this function rather than anything in
            // it.
            from.children.remove(old_name);
            let this = moved.this.upgrade().ok_or(FsError::EntryNotFound)?;
            from.children.insert(String::from(new_name), this);
            // `..` did not change, but say so where a reader looks for it.
            moved.parent = Weak::clone(&from.this);
            // `simple_rename_timestamp()`.
            let at = now();
            modified(&mut from.extra, at);
            moved.extra.ctime = at;
        } else {
            let mut to = guards.next().unwrap();
            let mut moved = guards.next().unwrap();
            // A directory that has been removed takes nothing in; see `create2`.
            if to.extra.nlinks == 0 {
                return Err(FsError::DirRemoved);
            }
            if to.children.contains_key(new_name) {
                return Err(FsError::EntryExist);
            }
            from.children.remove(old_name);
            let this = moved.this.upgrade().ok_or(FsError::EntryNotFound)?;
            to.children.insert(String::from(new_name), this);
            moved.parent = Weak::clone(&to.this);
            let at = now();
            modified(&mut from.extra, at);
            modified(&mut to.extra, at);
            moved.extra.ctime = at;
        }
        Ok(())
    }
}

/// The most bytes (names and values) one inode keeps in extended
/// attributes. Linux's tmpfs charges them to the inode's share of
/// `nr_inodes` space; this is the same order, and it keeps a loop of
/// `setxattr` from taking the kernel heap.
pub const XATTR_SPACE_MAX: usize = 128 * 1024;

/// `FS_IMMUTABLE_FL`, `FS_APPEND_FL`, `FS_NODUMP_FL`, `FS_NOATIME_FL`: the
/// flags a tmpfs takes.
pub const FS_IMMUTABLE_FL: u32 = 0x10;
pub const FS_APPEND_FL: u32 = 0x20;
pub const FS_NODUMP_FL: u32 = 0x40;
pub const FS_NOATIME_FL: u32 = 0x80;
pub const FS_FLAGS_KEPT: u32 = FS_IMMUTABLE_FL | FS_APPEND_FL | FS_NODUMP_FL | FS_NOATIME_FL;

impl RamFSINode {
    /// `IS_IMMUTABLE`.
    fn immutable(&self) -> bool {
        self.flags & FS_IMMUTABLE_FL != 0
    }
    /// `IS_IMMUTABLE || IS_APPEND`: nothing but an append, and no name of
    /// it or in it taken away.
    fn locked(&self) -> bool {
        self.flags & (FS_IMMUTABLE_FL | FS_APPEND_FL) != 0
    }
}

impl INode for LockedINode {
    fn fs_flags(&self) -> Option<u32> {
        Some(self.0.read().flags)
    }

    fn birth_time(&self) -> Option<Timespec> {
        Some(self.0.read().btime)
    }

    fn find_by_ino(&self, ino: usize) -> Option<Result<Arc<dyn INode>>> {
        let fs = self.0.read().fs.upgrade()?;
        // The weak reference comes out before it is upgraded: the last
        // strong one dropped with the map locked would deadlock in `Drop`.
        let weak = fs.by_ino.lock().get(&ino).cloned();
        let found = weak.and_then(|w| w.upgrade());
        // `ilookup`: an inode still alive is found, a file unlinked but
        // held open too (generic/467); one nobody holds any more is stale.
        Some(
            found
                .map(|n| n as Arc<dyn INode>)
                .ok_or(FsError::EntryNotFound),
        )
    }

    fn set_fs_flags(&self, flags: u32) -> Option<Result<()>> {
        if flags & !FS_FLAGS_KEPT != 0 {
            return Some(Err(FsError::OpNotSupported));
        }
        let mut file = self.0.write();
        file.flags = flags;
        file.extra.ctime = now();
        Some(Ok(()))
    }

    fn xattr(&self, call: XattrCall<'_>) -> Option<Result<XattrOut>> {
        if matches!(call, XattrCall::Set { .. } | XattrCall::Remove(_)) && self.0.read().locked() {
            return Some(Err(FsError::NotPermitted));
        }
        Some(match call {
            XattrCall::Get(name) => {
                let file = self.0.read();
                file.xattrs
                    .get(name)
                    .map(|v| XattrOut::Value(v.clone()))
                    .ok_or(FsError::EntryNotFound)
            }
            XattrCall::List => {
                let file = self.0.read();
                let mut out = Vec::new();
                for name in file.xattrs.keys() {
                    out.extend_from_slice(name.as_bytes());
                    out.push(0);
                }
                Ok(XattrOut::Names(out))
            }
            XattrCall::Set { name, value, flags } => {
                let mut file = self.0.write();
                let old = file.xattrs.get(name).map(|v| v.len());
                if old.is_some() && flags & 1 != 0 {
                    return Some(Err(FsError::EntryExist));
                }
                if old.is_none() && flags & 2 != 0 {
                    return Some(Err(FsError::EntryNotFound));
                }
                let used: usize = file.xattrs.iter().map(|(n, v)| n.len() + v.len()).sum();
                let after = used - old.map_or(0, |o| o + name.len()) + name.len() + value.len();
                if after > XATTR_SPACE_MAX {
                    return Some(Err(FsError::NoDeviceSpace));
                }
                file.xattrs.insert(String::from(name), value.to_vec());
                file.extra.ctime = now();
                Ok(XattrOut::Done)
            }
            XattrCall::Remove(name) => {
                let mut file = self.0.write();
                match file.xattrs.remove(name) {
                    Some(_) => {
                        file.extra.ctime = now();
                        Ok(XattrOut::Done)
                    }
                    None => Err(FsError::EntryNotFound),
                }
            }
        })
    }

    fn device_number(&self) -> Option<usize> {
        let file = self.0.read();
        match file.extra.type_ {
            FileType::CharDevice | FileType::BlockDevice if file.extra.rdev != 0 => {
                Some(file.extra.rdev)
            }
            _ => None,
        }
    }

    fn preallocate(&self, offset: usize, len: usize) -> Option<Result<()>> {
        let mut file = self.0.write();
        if file.extra.type_ != FileType::File {
            return None;
        }
        if file.immutable() {
            return Some(Err(FsError::NotPermitted));
        }
        Some(file.content.preallocate(offset, len))
    }

    fn punch_hole(&self, offset: usize, len: usize) -> Option<Result<()>> {
        let mut file = self.0.write();
        if file.extra.type_ != FileType::File {
            return None;
        }
        if file.locked() {
            return Some(Err(FsError::NotPermitted));
        }
        file.content.punch(offset, len);
        let now = now();
        file.extra.mtime = now;
        file.extra.ctime = now;
        Some(Ok(()))
    }

    fn seek_data_hole(&self, data: bool, offset: usize) -> Option<Option<usize>> {
        let file = self.0.read();
        if file.extra.type_ != FileType::File {
            return None;
        }
        Some(file.content.seek_data_hole(data, offset))
    }

    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize> {
        self.read_at_atime(offset, buf, AtimeMode::Relatime)
    }

    fn read_at_atime(&self, offset: usize, buf: &mut [u8], atime: AtimeMode) -> Result<usize> {
        let file = self.0.read();
        if file.extra.type_ == FileType::Dir {
            return Err(FsError::IsDir);
        }
        let n = file.content.read_at(offset, buf);
        // `touch_atime()`: nothing on a `noatime` mount or through an
        // `O_NOATIME` descriptor, everything under `strictatime` but a time
        // that is already now, and under `relatime` (the default) most reads
        // move nothing, so the write lock is only taken for the one after a
        // change.
        let at = now();
        let moves = match atime {
            _ if file.flags & FS_NOATIME_FL != 0 => false,
            AtimeMode::Never => false,
            AtimeMode::Strict => file.extra.atime != at,
            AtimeMode::Relatime => read_moves_atime(&file.extra, at),
        };
        if moves {
            drop(file);
            self.0.write().extra.atime = at;
        }
        Ok(n)
    }

    fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize> {
        self.write_as(offset, buf, false)
    }

    fn write_at_dense(&self, offset: usize, buf: &[u8]) -> Result<usize> {
        self.write_as(offset, buf, true)
    }

    fn poll(&self) -> Result<PollStatus> {
        let file = self.0.read();
        if file.extra.type_ == FileType::Dir {
            return Err(FsError::IsDir);
        }
        Ok(PollStatus {
            read: true,
            write: true,
            error: false,
            hangup: false,
        })
    }

    fn metadata(&self) -> Result<Metadata> {
        let file = self.0.read();
        let mut metadata = file.extra.clone();
        metadata.size = file.content.len();
        // `st_blksize` and `st_blocks` as a tmpfs gives them: a page, and the
        // 512-byte units of the pages the file really holds (a hole holds
        // none). Both were 0, and gdbm sizes its buckets by `st_blksize`:
        // a database made on a tmpfs was "Malformed bucket header" at its
        // first store (xfstests generic/010).
        metadata.blk_size = BLOCK;
        metadata.blocks = file.content.resident_blocks() * (BLOCK / 512);
        Ok(metadata)
    }

    fn set_metadata(&self, metadata: &Metadata) -> Result<()> {
        let mut file = self.0.write();
        // `notify_change`: an immutable or append-only inode keeps its
        // mode, owner and group, and an immutable one its times too. The
        // access time alone moves (a read does that).
        if file.locked()
            && (metadata.mode != file.extra.mode
                || metadata.uid != file.extra.uid
                || metadata.gid != file.extra.gid
                || (file.immutable() && metadata.mtime != file.extra.mtime))
        {
            return Err(FsError::NotPermitted);
        }
        file.extra.atime = metadata.atime;
        file.extra.mtime = metadata.mtime;
        file.extra.ctime = metadata.ctime;
        file.extra.mode = metadata.mode;
        file.extra.uid = metadata.uid;
        file.extra.gid = metadata.gid;
        Ok(())
    }

    fn sync_all(&self) -> Result<()> {
        Ok(())
    }

    fn sync_data(&self) -> Result<()> {
        Ok(())
    }

    fn grow(&self, len: usize) -> Option<Result<()>> {
        let mut file = self.0.write();
        if file.extra.type_ != FileType::File {
            return None;
        }
        if file.locked() {
            return Some(Err(FsError::NotPermitted));
        }
        if len > file.content.len() {
            file.content.resize(len);
            modified(&mut file.extra, now());
        }
        Some(Ok(()))
    }

    fn resize(&self, len: usize) -> Result<()> {
        let mut file = self.0.write();
        if file.locked() {
            return Err(FsError::NotPermitted);
        }
        if file.extra.type_ == FileType::File {
            // See write_at: name any file resized past each 32 MiB boundary.
            const STEP: usize = 32 * 1024 * 1024;
            if len / STEP > file.content.len() / STEP {
                log::warn!(
                    "[ramfs] inode={} resized {} -> {} MiB",
                    file.extra.inode,
                    file.content.len() >> 20,
                    len >> 20
                );
            }
            file.content.resize(len);
            // `do_truncate()` asks for both times whatever the new size.
            modified(&mut file.extra, now());
            Ok(())
        } else {
            Err(FsError::NotFile)
        }
    }

    fn create2(
        &self,
        name: &str,
        type_: FileType,
        mode: u32,
        data: usize,
    ) -> Result<Arc<dyn INode>> {
        name_fits(name)?;
        let mut file = self.0.write();
        if file.extra.type_ == FileType::Dir {
            if name == "." || name == ".." {
                return Err(FsError::EntryExist);
            }
            // A directory that has been removed takes nothing in (`ENOENT`,
            // Linux's `IS_DEADDIR`), as SFS refuses with the same error. A
            // process can still be in one, or hold it open, and anything made
            // there would be a file no name leads to.
            if file.extra.nlinks == 0 {
                return Err(FsError::DirRemoved);
            }
            if file.children.contains_key(name) {
                return Err(FsError::EntryExist);
            }
            if file.immutable() {
                return Err(FsError::NotPermitted);
            }
            let counted = InodeCount::take()?;
            // `shmem_mknod()`: the new inode's three times, and the
            // directory's change, are one moment.
            let at = now();
            modified(&mut file.extra, at);
            let temp_file = Arc::new(LockedINode(RwLock::new(RamFSINode {
                parent: Weak::clone(&file.this),
                this: Weak::default(),
                children: BTreeMap::new(),
                content: PagedBytes::limited(file.fs.upgrade().and_then(|fs| fs.limit.clone())),
                extra: Metadata {
                    dev: file.extra.dev,
                    inode: new_inode_id(),
                    size: 0,
                    blk_size: 0,
                    blocks: 0,
                    atime: at,
                    mtime: at,
                    ctime: at,
                    type_,
                    mode: mode as u16,
                    nlinks: 1,
                    uid: 0,
                    gid: 0,
                    rdev: data,
                },
                fs: Weak::clone(&file.fs),
                xattrs: BTreeMap::new(),
                flags: 0,
                btime: at,
                _counted: counted,
            })));
            temp_file.0.write().this = Arc::downgrade(&temp_file);
            if let Some(fs) = file.fs.upgrade() {
                let ino = temp_file.0.read().extra.inode;
                fs.by_ino.lock().insert(ino, Arc::downgrade(&temp_file));
            }
            file.children
                .insert(String::from(name), Arc::clone(&temp_file));
            Ok(temp_file)
        } else {
            Err(FsError::NotDir)
        }
    }

    fn link(&self, name: &str, other: &Arc<dyn INode>) -> Result<()> {
        name_fits(name)?;
        let other = other
            .downcast_ref::<LockedINode>()
            .ok_or(FsError::NotSameFs)?;
        // `lock_multiple` write-locks every entry it is given, so naming one
        // inode twice is not an error it can report -- it waits for a lock the
        // same thread already holds, forever. `ln <dir> <dir>/name` does name
        // it twice, and `sys_linkat` hands the pair straight here, so that one
        // command spun a CPU inside the syscall with this inode's write lock
        // held, which made every later access to that directory spin too.
        //
        // The check that refuses it is the `IsDir` three lines below: the only
        // way `other` can BE the directory it is being linked into is that it
        // is a directory, and a hard link to one is not a thing. It just sat
        // one line the wrong side of the lock.
        if core::ptr::eq(self, other) {
            return Err(FsError::IsDir);
        }
        // EXDEV, which `downcast_ref` cannot give: every inode of every ramfs
        // is a `LockedINode`, so the cast succeeds between two DIFFERENT ramfs
        // and `NotSameFs` never fired. There are several mounted at once --
        // `/tmp`, `/run`, `/run/media/apk-cache` -- and `sys_linkat` hands any
        // pair of them straight here, so `ln /tmp/a /run/b` linked one
        // filesystem's inode into another's directory. Its `fs` back-pointer
        // still named the filesystem it was born in, which is a `Weak`: once
        // that ramfs was unmounted and dropped, `fs()` on the surviving name
        // unwrapped a dead `Weak` and took the kernel down.
        //
        // What names the filesystem an inode is in is that back-pointer.
        check_same_fs(self, other)?;
        // to make sure locking order.
        let mut locks = lock_multiple(&[&self.0, &other.0]).into_iter();

        let mut file = locks.next().unwrap();
        let mut other_l = locks.next().unwrap();

        if file.extra.type_ != FileType::Dir {
            return Err(FsError::NotDir);
        }
        if other_l.extra.type_ == FileType::Dir {
            return Err(FsError::IsDir);
        }
        // Nor a link; see `create2`.
        if file.extra.nlinks == 0 {
            return Err(FsError::DirRemoved);
        }
        if file.children.contains_key(name) {
            return Err(FsError::EntryExist);
        }
        if file.immutable() || other_l.locked() {
            return Err(FsError::NotPermitted);
        }

        file.children
            .insert(String::from(name), other_l.this.upgrade().unwrap());
        other_l.extra.nlinks += 1;
        // `shmem_link()`: a name more in the directory, a link more on the
        // inode.
        let at = now();
        modified(&mut file.extra, at);
        other_l.extra.ctime = at;
        Ok(())
    }

    fn unlink(&self, name: &str) -> Result<()> {
        let mut file = self.0.write();
        if file.extra.type_ != FileType::Dir {
            return Err(FsError::NotDir);
        }
        if name == "." || name == ".." {
            return Err(FsError::DirNotEmpty);
        }
        let other = file.children.get(name).ok_or(FsError::EntryNotFound)?;
        // `may_delete`: not out of an append-only or immutable directory,
        // and not an inode that is one.
        if file.locked() || other.0.read().locked() {
            return Err(FsError::NotPermitted);
        }
        if !other.0.read().children.is_empty() {
            return Err(FsError::DirNotEmpty);
        }
        // `shmem_unlink()`: the same moment on the inode and the directory.
        let at = now();
        {
            let mut other = other.0.write();
            other.extra.nlinks -= 1;
            other.extra.ctime = at;
        }
        file.children.remove(name);
        modified(&mut file.extra, at);
        Ok(())
    }

    fn move_(&self, old_name: &str, target: &Arc<dyn INode>, new_name: &str) -> Result<()> {
        name_fits(new_name)?;
        let elem = self.find(old_name)?;
        // `may_delete` of both names and `may_create` in the target.
        {
            let locked = |i: &Arc<dyn INode>| {
                i.downcast_ref::<LockedINode>()
                    .map_or(false, |l| l.0.read().locked())
            };
            let target_imm = target
                .downcast_ref::<LockedINode>()
                .map_or(false, |l| l.0.read().immutable());
            let replaced = target.find(new_name).ok();
            if self.0.read().locked()
                || target_imm
                || locked(&elem)
                || replaced.as_ref().map_or(false, |r| locked(r))
                || (replaced.is_some()
                    && target
                        .downcast_ref::<LockedINode>()
                        .map_or(false, |l| l.0.read().locked()))
            {
                return Err(FsError::NotPermitted);
            }
        }
        // EXDEV, for the same reason as in [`INode::link`] -- and here it is
        // worse, because the source name is removed once the destination is
        // linked, so `mv /tmp/x /run/x` did not copy the file across, it handed
        // `/run` an inode that `/tmp` still owns. Checked after the source is
        // looked up, so a missing source is still `ENOENT`, as `renameat(2)`
        // promises.
        check_same_fs(
            self,
            target
                .downcast_ref::<LockedINode>()
                .ok_or(FsError::NotSameFs)?,
        )?;
        // POSIX rename(2) atomically REPLACES an existing destination. Our
        // `link` below refuses an existing name with `EntryExist`, so a rename
        // over an existing file would fail with EEXIST — which breaks any tool
        // that writes-to-temp-then-renames (apk: "updating <repo>: File exists"
        // on every index refresh after the first, leaving the cache un-updated).
        // Remove the destination first, unless it is the very same inode as the
        // source (rename to itself is a no-op) or a non-empty directory
        // (ENOTEMPTY — never clobber a populated dir).
        if let Ok(existing) = target.find(new_name) {
            let same = matches!(
                (existing.metadata(), elem.metadata()),
                (Ok(a), Ok(b)) if a.dev == b.dev && a.inode == b.inode
            );
            if same {
                return Ok(());
            }
            // `unlink` below refuses a populated directory with the same
            // error, so this guard changes no answer a caller can see -- it
            // says the rule where a reader looks for it instead of leaving it
            // to a side effect two calls away. A mutation that breaks it
            // therefore survives on purpose.
            if existing.metadata()?.type_ == FileType::Dir && existing.get_entry(2).is_ok() {
                return Err(FsError::DirNotEmpty);
            }
            target.unlink(new_name)?;
        }
        // A directory cannot go through `link`, which refuses one outright --
        // a hard link to a directory is not a thing -- so this whole path
        // answered `EISDIR` for every `mv` of a directory in a ramfs, which is
        // `/tmp`, `/run` and `/dev/shm`. Linux does not route rename through
        // `->link` either: `simple_rename` moves the entry and fixes the
        // directory's `..` itself, which is what this does.
        if elem.metadata()?.type_ == FileType::Dir {
            return self.move_dir(old_name, target, new_name);
        }
        target.link(new_name, &elem)?;
        if let Err(err) = self.unlink(old_name) {
            // recover
            target.unlink(new_name)?;
            return Err(err);
        }
        Ok(())
    }

    fn exchange(&self, name: &str, target: &Arc<dyn INode>, target_name: &str) -> Result<()> {
        let target = target
            .downcast_ref::<LockedINode>()
            .ok_or(FsError::NotSameFs)?;
        check_same_fs(self, target)?;
        if target.0.read().extra.type_ != FileType::Dir {
            return Err(FsError::NotDir);
        }
        // Against every other directory rename, as `move_dir` is.
        let fs = self.0.read().fs.upgrade().ok_or(FsError::EntryNotFound)?;
        let _rename = fs.rename.lock();
        let a = self
            .0
            .read()
            .children
            .get(name)
            .cloned()
            .ok_or(FsError::EntryNotFound)?;
        let b = target
            .0
            .read()
            .children
            .get(target_name)
            .cloned()
            .ok_or(FsError::EntryNotFound)?;
        if Arc::ptr_eq(&a, &b) {
            return Ok(());
        }
        if self.0.read().locked()
            || target.0.read().locked()
            || a.0.read().locked()
            || b.0.read().locked()
        {
            return Err(FsError::NotPermitted);
        }
        // Neither may end up below itself: `a` must not be an ancestor of
        // `target`, nor `b` of `self` (`lock_rename`'s trap, `EINVAL`).
        let below = |dir: &LockedINode, of: &Arc<LockedINode>| {
            let mut at = dir.0.read().this.upgrade();
            while let Some(node) = at {
                if Arc::ptr_eq(&node, of) {
                    return true;
                }
                let parent = node.0.read().parent.upgrade();
                at = match parent {
                    Some(p) if !Arc::ptr_eq(&p, &node) => Some(p),
                    _ => None,
                };
            }
            false
        };
        if below(target, &a) || below(self, &b) {
            return Err(FsError::InvalidParam);
        }
        let same_dir = core::ptr::eq(self, target);
        let locks: Vec<&RwLock<RamFSINode>> = if same_dir {
            alloc::vec![&self.0, &a.0, &b.0]
        } else {
            alloc::vec![&self.0, &target.0, &a.0, &b.0]
        };
        let mut guards = lock_multiple(&locks).into_iter();
        let mut from = guards.next().unwrap();
        let at = now();
        if same_dir {
            let mut ga = guards.next().unwrap();
            let mut gb = guards.next().unwrap();
            from.children.insert(String::from(name), Arc::clone(&b));
            from.children
                .insert(String::from(target_name), Arc::clone(&a));
            modified(&mut from.extra, at);
            ga.extra.ctime = at;
            gb.extra.ctime = at;
        } else {
            let mut to = guards.next().unwrap();
            let mut ga = guards.next().unwrap();
            let mut gb = guards.next().unwrap();
            if to.extra.nlinks == 0 || from.extra.nlinks == 0 {
                return Err(FsError::DirRemoved);
            }
            from.children.insert(String::from(name), Arc::clone(&b));
            to.children
                .insert(String::from(target_name), Arc::clone(&a));
            ga.parent = Weak::clone(&to.this);
            gb.parent = Weak::clone(&from.this);
            modified(&mut from.extra, at);
            modified(&mut to.extra, at);
            ga.extra.ctime = at;
            gb.extra.ctime = at;
        }
        Ok(())
    }

    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        let file = self.0.read();
        if file.extra.type_ != FileType::Dir {
            return Err(FsError::NotDir);
        }
        //info!("find it: {} {}", name, file.parent.is_none());
        match name {
            "." => Ok(file.this.upgrade().ok_or(FsError::EntryNotFound)?),
            ".." => Ok(file.parent.upgrade().ok_or(FsError::EntryNotFound)?),
            name => {
                name_fits(name)?;
                let s = file.children.get(name).ok_or(FsError::EntryNotFound)?;
                Ok(Arc::clone(s) as Arc<dyn INode>)
            }
        }
    }

    fn get_entry(&self, id: usize) -> Result<String> {
        let file = self.0.read();
        if file.extra.type_ != FileType::Dir {
            return Err(FsError::NotDir);
        }

        match id {
            0 => Ok(String::from(".")),
            1 => Ok(String::from("..")),
            i => {
                if let Some(s) = file.children.keys().nth(i - 2) {
                    Ok(s.to_string())
                } else {
                    Err(FsError::EntryNotFound)
                }
            }
        }
    }

    /// The whole listing in one pass over `children`: `get_entry(i)` is
    /// `keys().nth(i - 2)`, and reading a directory one entry at a time that
    /// way cost the square of its size (`/tmp` with thousands of files).
    fn entries(&self) -> Option<Result<Arc<dyn ListedEntries>>> {
        let (this, parent, children) = {
            let file = self.0.read();
            if file.extra.type_ != FileType::Dir {
                return Some(Err(FsError::NotDir));
            }
            let children: Vec<(String, Arc<LockedINode>)> = file
                .children
                .iter()
                .map(|(name, child)| (name.clone(), child.clone()))
                .collect();
            (file.extra.inode, file.parent.upgrade(), children)
        };
        // Each child's lock is taken with the directory's let go, as `find`
        // and then `metadata` would take them.
        let listed = |name: String, inode: &LockedINode| {
            let child = inode.0.read();
            ListedEntry {
                inode: child.extra.inode,
                type_: child.extra.type_,
                name,
            }
        };
        let mut entries = Vec::with_capacity(children.len() + 2);
        entries.push(ListedEntry {
            inode: this,
            type_: FileType::Dir,
            name: String::from("."),
        });
        entries.push(match parent {
            Some(parent) => listed(String::from(".."), &parent),
            // What an open directory says of a `..` it cannot find.
            None => ListedEntry {
                inode: 0,
                type_: FileType::Dir,
                name: String::from(".."),
            },
        });
        for (name, child) in children {
            entries.push(listed(name, &child));
        }
        Some(Ok(Arc::new(entries)))
    }

    fn io_control(&self, _cmd: u32, _data: usize) -> Result<usize> {
        Err(FsError::NotSupported)
    }

    fn mmap(&self, _area: MMapArea) -> Result<()> {
        Err(FsError::NotSupported)
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        Weak::upgrade(&self.0.read().fs).unwrap()
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }
}

/// Refuse an operation that spans two filesystems, the way `rename(2)` and
/// `link(2)` promise to (`EXDEV`).
///
/// The filesystem an inode belongs to is the one thing that tells two ramfs
/// apart: the inode type does not (they share one), and neither does `dev`
/// (every ramfs inode reports 0). Both `fs` fields are `Weak`, and comparing
/// them as pointers is right even when one is dangling, which is the case this
/// exists to keep out of the kernel.
fn check_same_fs(a: &LockedINode, b: &LockedINode) -> Result<()> {
    let (a, b) = (a.0.read().fs.clone(), b.0.read().fs.clone());
    if Weak::ptr_eq(&a, &b) {
        Ok(())
    } else {
        Err(FsError::NotSameFs)
    }
}

/// Lock INodes order by their inode id
/// Write-lock every inode in `locks` and hand the guards back in the caller's
/// order, taking them in a canonical order so two threads locking the same two
/// inodes cannot each wait for the other's.
///
/// Two things it needs from its callers, both of which used to be unwritten.
/// The entries have to be DISTINCT: it takes one write lock per entry, so the
/// same inode twice is a thread waiting for itself. And `extra.inode` has to
/// be unique per inode, because that is the key the canonical order is built
/// from -- `sort_by_key` leaves entries with equal keys in the order they came
/// in, so two inodes sharing an id would be locked in one order by
/// `link(a, b)` and the other by `link(b, a)`. The id comes from
/// [`new_inode_id`] for every inode, root included, which is what makes that
/// true.
fn lock_multiple<'a>(locks: &[&'a RwLock<RamFSINode>]) -> Vec<RwLockWriteGuard<'a, RamFSINode>> {
    let mut order: Vec<usize> = (0..locks.len()).collect();
    let mut guards = BTreeMap::new();
    order.sort_by_key(|&i| locks[i].read().extra.inode);
    for i in order {
        guards.insert(i, locks[i].write());
    }
    let mut ret = Vec::new();
    for i in 0..locks.len() {
        ret.push(guards.remove(&i).unwrap());
    }
    ret
}

/// Generate a new inode id
fn new_inode_id() -> usize {
    use core::sync::atomic::*;
    static ID: AtomicUsize = AtomicUsize::new(1);
    ID.fetch_add(1, Ordering::SeqCst)
}

#[cfg(test)]
mod holes_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use core::time::Duration;

    /// Every ramfs of the test binary reads this clock: each reading is one
    /// second past the one before, so "later" is always tellable.
    fn ticking_clock() {
        static TICK: AtomicUsize = AtomicUsize::new(1_000_000);
        fn tick() -> Timespec {
            Timespec {
                sec: TICK.fetch_add(1, Ordering::SeqCst) as i64,
                nsec: 0,
            }
        }
        set_clock(tick);
    }

    fn times(n: &Arc<dyn INode>) -> (Timespec, Timespec, Timespec) {
        let m = n.metadata().unwrap();
        (m.atime, m.mtime, m.ctime)
    }

    #[test]
    fn a_new_file_has_its_three_times_and_its_directory_changes() {
        let _g = shared();
        ticking_clock();
        let fs = RamFS::new();
        let root = fs.root_inode();
        let (_, dir_m, _) = times(&root);
        let f = file_at(&root, "f");
        let (a, m, c) = times(&f);
        assert_ne!(m.sec, 0, "a file born in 1970");
        assert_eq!((a, m), (m, c), "one moment for all three");
        let (_, dir_m2, dir_c2) = times(&root);
        assert!(later(dir_m2, dir_m), "the directory got a name more");
        assert_eq!(dir_m2, dir_c2);
    }

    #[test]
    fn a_write_or_a_truncate_moves_mtime_and_ctime_and_not_atime() {
        let _g = shared();
        ticking_clock();
        let fs = RamFS::new();
        let f = file_at(&fs.root_inode(), "f");
        let (a0, m0, _) = times(&f);
        f.write_at(0, b"hi").unwrap();
        let (a1, m1, c1) = times(&f);
        assert!(later(m1, m0));
        assert_eq!(m1, c1);
        assert_eq!(a1, a0);
        f.resize(1).unwrap();
        let (_, m2, c2) = times(&f);
        assert!(later(m2, m1));
        assert_eq!(m2, c2);
        // A write of nothing changes nothing.
        f.write_at(0, b"").unwrap();
        assert_eq!(times(&f).1, m2);
    }

    #[test]
    fn a_read_moves_atime_once_after_a_change_as_relatime_does() {
        let _g = shared();
        ticking_clock();
        let fs = RamFS::new();
        let f = file_at(&fs.root_inode(), "f");
        f.write_at(0, b"hi").unwrap();
        let mut buf = [0u8; 2];
        f.read_at(0, &mut buf).unwrap();
        let (a1, m1, _) = times(&f);
        assert!(later(a1, m1), "the read after the write is an access");
        f.read_at(0, &mut buf).unwrap();
        assert_eq!(times(&f).0, a1, "and the next one is not, under relatime");
    }

    #[test]
    fn a_noatime_read_moves_nothing_and_a_strictatime_read_moves_every_time() {
        let _g = shared();
        ticking_clock();
        let fs = RamFS::new();
        assert!(fs.updates_atime());
        let f = file_at(&fs.root_inode(), "f");
        f.write_at(0, b"hi").unwrap();
        let mut buf = [0u8; 2];
        let (a0, m0, _) = times(&f);
        assert!(!later(a0, m0));
        // Relatime would move this one (atime <= mtime); noatime does not.
        f.read_at_atime(0, &mut buf, AtimeMode::Never).unwrap();
        assert_eq!(times(&f).0, a0, "noatime moved the atime");
        f.read_at(0, &mut buf).unwrap();
        let a1 = times(&f).0;
        assert!(later(a1, m0));
        // Relatime would not move it again; strictatime does.
        f.read_at_atime(0, &mut buf, AtimeMode::Strict).unwrap();
        assert!(later(times(&f).0, a1), "strictatime moved nothing");
    }

    #[test]
    fn unlink_and_link_change_the_directory_and_the_inode() {
        let _g = shared();
        ticking_clock();
        let fs = RamFS::new();
        let root = fs.root_inode();
        let f = file_at(&root, "f");
        let (_, _, c0) = times(&f);
        root.link("g", &f).unwrap();
        let (_, _, c1) = times(&f);
        assert!(later(c1, c0), "a link more is a change of the inode");
        assert_eq!(times(&root).1, c1, "and of the directory, at once");
        root.unlink("f").unwrap();
        let (_, _, c2) = times(&f);
        assert!(later(c2, c1));
        assert_eq!(times(&root).1, c2);
    }

    #[test]
    fn a_rename_changes_both_directories() {
        let _g = shared();
        ticking_clock();
        let fs = RamFS::new();
        let root = fs.root_inode();
        let a = dir_at(&root, "a");
        let b = dir_at(&root, "b");
        dir_at(&a, "d");
        let (_, bm0, _) = times(&b);
        a.move_("d", &b, "e").unwrap();
        let (_, am, _) = times(&a);
        let (_, bm, _) = times(&b);
        assert!(later(bm, bm0));
        assert_eq!(am, bm, "one moment for both");
    }

    #[test]
    fn a_punched_hole_gives_its_blocks_back_and_reads_as_zeros() {
        let _g = shared();
        // xfstests generic/539 (seek_sanity_test 21): three blocks of 'a',
        // the middle one punched, is data / hole / data.
        let fs = RamFS::new();
        let f = file_at(&fs.root_inode(), "punched");
        f.write_at(0, &[b'a'; 3 * BLOCK]).unwrap();
        f.punch_hole(BLOCK, BLOCK).unwrap().unwrap();
        assert_eq!(f.seek_data_hole(false, 0), Some(Some(BLOCK)));
        assert_eq!(f.seek_data_hole(true, BLOCK), Some(Some(2 * BLOCK)));
        assert_eq!(f.metadata().unwrap().size, 3 * BLOCK, "the size stays");
        let mut buf = [1u8; BLOCK];
        f.read_at(BLOCK, &mut buf).unwrap();
        assert!(buf.iter().all(|&b| b == 0));
        // An edge that does not cover a whole block is zeroed in place.
        f.punch_hole(2 * BLOCK + 10, 5).unwrap().unwrap();
        let mut b = [1u8; 20];
        f.read_at(2 * BLOCK, &mut b).unwrap();
        assert_eq!(&b[..10], &[b'a'; 10]);
        assert_eq!(&b[10..15], &[0; 5]);
        assert_eq!(&b[15..], &[b'a'; 5]);
        assert_eq!(f.seek_data_hole(true, 2 * BLOCK), Some(Some(2 * BLOCK)));
    }

    // ---------------------------------------------------------------- helpers

    /// How many of a file's blocks actually hold storage, as opposed to the
    /// holes that read back as zeros and cost nothing. Sparseness is the whole
    /// point of [`PagedBytes`], and it is invisible through the `INode` API.
    fn allocated(p: &PagedBytes) -> usize {
        p.blocks.len()
    }

    fn dir_at(at: &Arc<dyn INode>, name: &str) -> Arc<dyn INode> {
        at.create(name, FileType::Dir, 0o755).unwrap()
    }

    fn file_at(at: &Arc<dyn INode>, name: &str) -> Arc<dyn INode> {
        at.create(name, FileType::File, 0o644).unwrap()
    }

    #[test]
    fn exchange_swaps_two_names_and_the_moved_directory_follows() {
        let _g = shared();
        let fs = RamFS::new();
        let root = fs.root_inode();
        let a = dir_at(&root, "a");
        let b = dir_at(&root, "b");
        let f = file_at(&a, "f");
        let d = dir_at(&b, "d");
        a.exchange("f", &b, "d").unwrap();
        assert_eq!(ino(&a.find("f").unwrap()), ino(&d));
        assert_eq!(ino(&b.find("d").unwrap()), ino(&f));
        assert_eq!(ino(&d.find("..").unwrap()), ino(&a));
        // Inside one directory too.
        let g = file_at(&a, "g");
        a.exchange("f", &a, "g").unwrap();
        assert_eq!(ino(&a.find("f").unwrap()), ino(&g));
        assert_eq!(ino(&a.find("g").unwrap()), ino(&d));
        // A directory may not be swapped below itself, and both must exist.
        assert_eq!(root.exchange("a", &a, "g"), Err(FsError::InvalidParam));
        assert_eq!(a.exchange("f", &b, "nothing"), Err(FsError::EntryNotFound));
    }

    #[test]
    fn an_immutable_or_append_only_inode_refuses_what_its_flag_forbids() {
        let _g = shared();
        let fs = RamFS::new();
        let root = fs.root_inode();
        let f = file_at(&root, "f");
        f.write_at(0, b"abc").unwrap();
        assert_eq!(f.set_fs_flags(0x1000), Some(Err(FsError::OpNotSupported)));
        f.set_fs_flags(FS_APPEND_FL).unwrap().unwrap();
        assert_eq!(f.fs_flags(), Some(FS_APPEND_FL));
        assert_eq!(f.write_at(0, b"x"), Err(FsError::NotPermitted));
        assert_eq!(f.write_at(3, b"d").unwrap(), 1, "an append goes in");
        assert_eq!(f.resize(0), Err(FsError::NotPermitted));
        assert_eq!(root.unlink("f"), Err(FsError::NotPermitted));
        f.set_fs_flags(FS_IMMUTABLE_FL).unwrap().unwrap();
        assert_eq!(f.write_at(4, b"e"), Err(FsError::NotPermitted));
        let mut m = f.metadata().unwrap();
        m.mode ^= 0o7;
        assert_eq!(f.set_metadata(&m), Err(FsError::NotPermitted));
        assert_eq!(root.link("g", &f), Err(FsError::NotPermitted));
        f.set_fs_flags(0).unwrap().unwrap();
        root.unlink("f").unwrap();
        // An immutable directory takes no new name and loses none.
        let d = root.create("d", FileType::Dir, 0o755).unwrap();
        file_at(&d, "in");
        d.set_fs_flags(FS_IMMUTABLE_FL).unwrap().unwrap();
        assert_eq!(
            d.create("new", FileType::File, 0o644).err(),
            Some(FsError::NotPermitted)
        );
        assert_eq!(d.unlink("in"), Err(FsError::NotPermitted));
    }

    #[test]
    fn grow_only_lengthens() {
        let _g = shared();
        let fs = RamFS::new();
        let f = file_at(&fs.root_inode(), "f");
        f.write_at(0, &[1; 8192]).unwrap();
        // A fallocate of the first block after a write made the file longer
        // leaves the write's length (generic/586).
        assert_eq!(f.grow(4096), Some(Ok(())));
        assert_eq!(f.metadata().unwrap().size, 8192);
        assert_eq!(f.grow(10000), Some(Ok(())));
        assert_eq!(f.metadata().unwrap().size, 10000);
        assert_eq!(fs.root_inode().grow(1 << 20), None);
    }

    #[test]
    fn preallocated_room_is_taken_reads_zero_and_stays_a_hole_until_written() {
        let _g = shared();
        let fs = RamFS::new_limited(4 * BLOCK);
        let f = file_at(&fs.root_inode(), "f");
        f.resize(3 * BLOCK).unwrap();
        f.preallocate(0, 3 * BLOCK).unwrap().unwrap();
        assert_eq!(f.seek_data_hole(true, 0), Some(None), "unwritten is a hole");
        // Room for one more block only: a bigger ask takes nothing.
        let g = file_at(&fs.root_inode(), "g");
        assert_eq!(
            g.preallocate(0, 2 * BLOCK),
            Some(Err(FsError::NoDeviceSpace))
        );
        g.preallocate(0, BLOCK).unwrap().unwrap();
        // The room is there for the writes it was taken for.
        f.write_at_dense(BLOCK, &[7u8; BLOCK]).unwrap();
        assert_eq!(f.seek_data_hole(true, 0), Some(Some(BLOCK)));
        assert_eq!(f.seek_data_hole(false, BLOCK), Some(Some(2 * BLOCK)));
        let mut buf = [1u8; 8];
        f.read_at(0, &mut buf).unwrap();
        assert_eq!(buf, [0u8; 8]);
    }

    #[test]
    fn an_inode_is_found_by_its_number_while_someone_holds_it() {
        let _g = shared();
        let fs = RamFS::new();
        let root = fs.root_inode();
        let f = file_at(&root, "f");
        let n = ino(&f);
        assert_eq!(ino(&root.find_by_ino(n).unwrap().unwrap()), n);
        assert_eq!(
            ino(&f.find_by_ino(ino(&root)).unwrap().unwrap()),
            ino(&root)
        );
        root.unlink("f").unwrap();
        assert!(
            root.find_by_ino(n).unwrap().is_ok(),
            "held open, it is found"
        );
        drop(f);
        assert!(matches!(
            root.find_by_ino(n),
            Some(Err(FsError::EntryNotFound))
        ));
        assert!(
            fs.by_ino.lock().get(&n).is_none(),
            "a dropped inode leaves the map"
        );
        let other = RamFS::new();
        assert!(matches!(
            other.root_inode().find_by_ino(ino(&root)),
            Some(Err(_))
        ));
    }

    #[test]
    fn a_write_of_zeros_takes_room_but_their_writeback_does_not() {
        let _g = shared();
        let fs = RamFS::new();
        let f = file_at(&fs.root_inode(), "f");
        f.write_at(0, &[0u8; BLOCK]).unwrap();
        assert_eq!(
            f.seek_data_hole(true, 0),
            Some(None),
            "writeback stays a hole"
        );
        f.write_at_dense(BLOCK, &[0u8; BLOCK]).unwrap();
        assert_eq!(
            f.seek_data_hole(true, 0),
            Some(Some(BLOCK)),
            "write(2) is data"
        );
    }

    #[test]
    fn a_tmpfs_inode_keeps_its_attributes_and_refuses_past_its_room() {
        let _g = shared();
        let fs = RamFS::new();
        let f = file_at(&fs.root_inode(), "f");
        let set =
            |name, value: &[u8], flags| f.xattr(XattrCall::Set { name, value, flags }).unwrap();
        assert_eq!(set("user.a", b"1", 2), Err(FsError::EntryNotFound));
        assert_eq!(set("user.a", b"1", 1), Ok(XattrOut::Done));
        assert_eq!(set("user.a", b"2", 1), Err(FsError::EntryExist));
        assert_eq!(set("user.a", b"22", 2), Ok(XattrOut::Done));
        assert_eq!(
            f.xattr(XattrCall::Get("user.a")).unwrap(),
            Ok(XattrOut::Value(b"22".to_vec()))
        );
        assert_eq!(
            f.xattr(XattrCall::List).unwrap(),
            Ok(XattrOut::Names(b"user.a\0".to_vec()))
        );
        let big = alloc::vec![0u8; XATTR_SPACE_MAX];
        assert_eq!(set("user.b", &big, 0), Err(FsError::NoDeviceSpace));
        assert_eq!(
            f.xattr(XattrCall::Remove("user.a")).unwrap(),
            Ok(XattrOut::Done)
        );
        assert_eq!(
            f.xattr(XattrCall::Remove("user.a")).unwrap(),
            Err(FsError::EntryNotFound)
        );
    }

    fn ino(n: &Arc<dyn INode>) -> usize {
        n.metadata().unwrap().inode
    }

    fn kind(n: &Arc<dyn INode>) -> FileType {
        n.metadata().unwrap().type_
    }

    /// The names a directory lists, without `.` and `..`.
    fn entries(d: &Arc<dyn INode>) -> Vec<String> {
        let mut v = Vec::new();
        for i in 2.. {
            match d.get_entry(i) {
                Ok(name) => v.push(name),
                Err(_) => break,
            }
        }
        v
    }

    /// Run `f` on its own thread and fail if it does not finish.
    ///
    /// Every path in this module that takes more than one inode lock can, if the
    /// rule that keeps the set distinct is wrong, wait for a lock the same
    /// thread already holds -- forever, on a spinlock, with a directory's write
    /// lock held. A test that reaches such a path runs here instead, so the
    /// failure is a sentence rather than a hung CI job with no clue in it.
    ///
    /// A panic inside `f` is re-raised: its message is printed by the thread
    /// that raised it, and the `join` below fails this test.
    fn within<F>(what: &str, f: F)
    where
        F: FnOnce() + Send + 'static,
    {
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            f();
            let _ = tx.send(());
        });
        match rx.recv_timeout(Duration::from_secs(20)) {
            // Disconnected means `f` panicked and dropped the sender; `join`
            // turns that into this test's failure.
            Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                handle.join().expect("the body of the test failed");
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                panic!("{} never returned: it is spinning on a lock", what)
            }
        }
    }

    // ------------------------------------------------- PagedBytes: the holes

    /// A byte written far into a hole costs its own block and nothing for
    /// the hole: 10 GB in, as xfstests generic/130 writes, on a pool that
    /// could not hold a slot for every block before it.
    #[test]
    fn a_write_far_into_a_hole_costs_one_block() {
        let _g = shared();
        let mut p = PagedBytes::default();
        let far = 10_000_000_000usize;
        assert_eq!(p.write_at(far, b"x"), Ok(1));
        assert_eq!(p.len(), far + 1);
        assert_eq!(allocated(&p), 1);
        let mut buf = [9u8; 2];
        assert_eq!(p.read_at(far - 1, &mut buf), 2);
        assert_eq!(buf, [0, b'x']);
        p.resize(BLOCK);
        assert_eq!(allocated(&p), 0, "the cut took the far block with it");
    }

    #[test]
    fn growing_a_file_exposes_a_hole_and_allocates_nothing() {
        let _g = shared();
        let mut p = PagedBytes::default();
        p.resize(100 * BLOCK);
        assert_eq!(p.len(), 100 * BLOCK);
        assert_eq!(
            allocated(&p),
            0,
            "an ftruncate is a promise about length, not about memory: foot sizes \
             its wl_shm pool to 512 MiB and writes a few of them"
        );
        assert_eq!(p.blocks.len(), 0, "no storage: only a length");
    }

    #[test]
    fn a_hole_reads_back_as_zeros() {
        let _g = shared();
        let mut p = PagedBytes::default();
        p.resize(4 * BLOCK);
        let mut buf = [0xffu8; 64];
        assert_eq!(p.read_at(2 * BLOCK + 7, &mut buf), 64);
        assert!(buf.iter().all(|&b| b == 0));
        assert_eq!(allocated(&p), 0, "reading a hole must not materialize it");
    }

    #[test]
    fn a_write_of_nothing_but_zeros_into_a_hole_leaves_it_a_hole() {
        let _g = shared();
        let mut p = PagedBytes::default();
        p.resize(2 * BLOCK);
        p.write_at(0, &[0u8; BLOCK]).unwrap();
        assert_eq!(
            allocated(&p),
            0,
            "zero writeback is what densified the heap; a zero into a hole is \
             already there"
        );
        let mut buf = [0xffu8; 8];
        p.read_at(0, &mut buf);
        assert!(buf.iter().all(|&b| b == 0));
    }

    #[test]
    fn a_write_of_one_nonzero_byte_materializes_only_its_own_block() {
        let _g = shared();
        let mut p = PagedBytes::default();
        p.resize(10 * BLOCK);
        p.write_at(5 * BLOCK + 3, b"x").unwrap();
        assert_eq!(allocated(&p), 1);
        let mut buf = [0u8; 1];
        p.read_at(5 * BLOCK + 3, &mut buf);
        assert_eq!(&buf, b"x");
    }

    #[test]
    fn a_write_past_the_end_leaves_the_gap_between_a_hole() {
        let _g = shared();
        let mut p = PagedBytes::default();
        p.write_at(0, b"a").unwrap();
        p.write_at(3 * BLOCK, b"b").unwrap();
        assert_eq!(p.len(), 3 * BLOCK + 1);
        assert_eq!(allocated(&p), 2, "blocks 1 and 2 were never written");
        let mut buf = [0xffu8; 16];
        p.read_at(BLOCK, &mut buf);
        assert!(buf.iter().all(|&b| b == 0));
    }

    #[test]
    fn a_write_that_spans_three_blocks_reads_back_whole() {
        let _g = shared();
        let mut p = PagedBytes::default();
        let data: Vec<u8> = (0..2 * BLOCK + 4).map(|i| (i % 251) as u8).collect();
        p.write_at(BLOCK - 2, &data).unwrap();
        assert_eq!(p.len(), 3 * BLOCK + 2);
        let mut back = alloc::vec![0u8; data.len()];
        assert_eq!(p.read_at(BLOCK - 2, &mut back), data.len());
        assert_eq!(back, data);
        let mut before = [0xffu8; 1];
        p.read_at(BLOCK - 3, &mut before);
        assert_eq!(before[0], 0, "the byte before the write was never written");
    }

    #[test]
    fn a_block_written_end_to_end_reads_back_end_to_end() {
        let _g = shared();
        let mut p = PagedBytes::default();
        p.write_at(0, &[7u8; BLOCK]).unwrap();
        assert_eq!(p.len(), BLOCK);
        let mut back = [0u8; BLOCK];
        p.read_at(0, &mut back);
        assert!(back.iter().all(|&b| b == 7));
    }

    #[test]
    fn a_read_is_clipped_to_the_length_and_not_to_the_blocks() {
        let _g = shared();
        let mut p = PagedBytes::default();
        p.write_at(0, b"hello").unwrap();
        let mut buf = [0xffu8; 10];
        assert_eq!(p.read_at(0, &mut buf), 5);
        assert_eq!(&buf[..5], b"hello");
        assert_eq!(&buf[5..], &[0xffu8; 5], "nothing past the end is touched");
    }

    #[test]
    fn a_read_starting_past_the_end_reads_nothing() {
        let _g = shared();
        let mut p = PagedBytes::default();
        p.write_at(0, b"hello").unwrap();
        let mut buf = [0xffu8; 4];
        assert_eq!(p.read_at(5, &mut buf), 0);
        assert_eq!(p.read_at(9999, &mut buf), 0);
        assert_eq!(&buf, &[0xffu8; 4]);
    }

    #[test]
    fn shrinking_then_growing_does_not_resurrect_the_old_tail() {
        let _g = shared();
        let mut p = PagedBytes::default();
        p.write_at(0, &[0xaau8; 10]).unwrap();
        p.resize(4);
        p.resize(10);
        let mut back = [0xffu8; 10];
        p.read_at(0, &mut back);
        assert_eq!(&back[..4], &[0xaau8; 4]);
        assert_eq!(
            &back[4..],
            &[0u8; 6],
            "a truncate followed by a grow must expose zeros, not the bytes the \
             file used to hold"
        );
    }

    #[test]
    fn shrinking_frees_the_blocks_past_the_new_end() {
        let _g = shared();
        let mut p = PagedBytes::default();
        p.write_at(0, b"first").unwrap();
        p.write_at(3 * BLOCK, b"last").unwrap();
        assert_eq!(allocated(&p), 2);
        p.resize(BLOCK);
        assert_eq!(p.blocks.len(), 1);
        assert_eq!(allocated(&p), 1, "the block at 3*BLOCK is unreachable now");
    }

    #[test]
    fn shrinking_to_nothing_frees_everything() {
        let _g = shared();
        let mut p = PagedBytes::default();
        p.write_at(0, &[1u8; 3 * BLOCK]).unwrap();
        assert_eq!(allocated(&p), 3);
        p.resize(0);
        assert_eq!(p.len(), 0);
        assert_eq!(p.blocks.len(), 0);
        assert_eq!(allocated(&p), 0);
    }

    // ------------------------------------------- the root's own inode number

    #[test]
    fn the_root_inode_number_is_a_counter_value_and_not_its_own_address() {
        let _g = shared();
        let fs = RamFS::new();
        let root = fs.root_inode();
        let child = file_at(&root, "f");
        // The counter only goes up and the root drew from it first, so this
        // ordering holds for any RamFS in the process. It fails the moment the
        // id is an address instead.
        assert!(
            ino(&root) < ino(&child),
            "root ino {} should be below its child's {}: the root is older",
            ino(&root),
            ino(&child)
        );
        assert_ne!(
            ino(&root),
            Arc::as_ptr(&fs.root) as usize,
            "`st_ino` of /tmp used to BE the root node's kernel heap address, \
             which any unprivileged process could read with stat(2)"
        );
    }

    #[test]
    fn the_root_and_its_children_are_freed_with_the_filesystem() {
        let _g = shared();
        let fs = RamFS::new();
        let root_weak = Arc::downgrade(&fs.root);
        let child = file_at(&fs.root_inode(), "f");
        let child_weak = Arc::downgrade(&child);
        drop(child);
        drop(fs);
        assert!(
            root_weak.upgrade().is_none(),
            "the root leaked: `Arc::into_raw` took a reference and never gave it \
             back, so every ramfs ever mounted stayed in the kernel heap"
        );
        assert!(
            child_weak.upgrade().is_none(),
            "the root's `children` map holds the whole tree, so leaking the root \
             leaks the filesystem"
        );
    }

    #[test]
    fn every_inode_of_a_filesystem_has_an_id_of_its_own() {
        let _g = shared();
        let fs = RamFS::new();
        let root = fs.root_inode();
        let a = dir_at(&root, "a");
        let b = dir_at(&root, "b");
        let c = file_at(&a, "c");
        let mut ids = alloc::vec![ino(&root), ino(&a), ino(&b), ino(&c)];
        let before = ids.len();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(
            ids.len(),
            before,
            "`lock_multiple` orders locks by this id, so two inodes sharing one \
             would be locked in opposite orders by `link(a, b)` and `link(b, a)`"
        );
    }

    // ---------------------------------------------------------------- create

    #[test]
    fn a_created_file_is_found_under_its_name() {
        let _g = shared();
        let fs = RamFS::new();
        let root = fs.root_inode();
        let f = file_at(&root, "f");
        assert_eq!(ino(&root.find("f").unwrap()), ino(&f));
        assert_eq!(kind(&f), FileType::File);
        assert_eq!(f.metadata().unwrap().mode, 0o644);
        assert_eq!(f.metadata().unwrap().nlinks, 1);
    }

    #[test]
    fn a_created_directory_is_a_directory_and_starts_empty() {
        let _g = shared();
        let fs = RamFS::new();
        let d = dir_at(&fs.root_inode(), "d");
        assert_eq!(kind(&d), FileType::Dir);
        assert_eq!(entries(&d), Vec::<String>::new());
    }

    #[test]
    fn creating_a_name_that_is_taken_is_refused() {
        let _g = shared();
        let fs = RamFS::new();
        let root = fs.root_inode();
        file_at(&root, "f");
        assert_eq!(
            root.create("f", FileType::File, 0o644).err(),
            Some(FsError::EntryExist)
        );
    }

    #[test]
    fn dot_and_dotdot_can_never_be_created() {
        let _g = shared();
        let fs = RamFS::new();
        let root = fs.root_inode();
        assert_eq!(
            root.create(".", FileType::Dir, 0o755).err(),
            Some(FsError::EntryExist)
        );
        assert_eq!(
            root.create("..", FileType::Dir, 0o755).err(),
            Some(FsError::EntryExist)
        );
    }

    #[test]
    fn creating_inside_a_file_is_refused() {
        let _g = shared();
        let fs = RamFS::new();
        let f = file_at(&fs.root_inode(), "f");
        assert_eq!(
            f.create("x", FileType::File, 0o644).err(),
            Some(FsError::NotDir)
        );
    }

    #[test]
    fn create2_puts_its_data_in_the_raw_device_id() {
        let _g = shared();
        let fs = RamFS::new();
        let root = fs.root_inode();
        let node = root
            .create2("tty", FileType::CharDevice, 0o666, make_rdev(5, 0))
            .unwrap();
        assert_eq!(kind(&node), FileType::CharDevice);
        assert_eq!(node.metadata().unwrap().rdev, make_rdev(5, 0));
    }

    #[test]
    fn a_new_child_belongs_to_the_filesystem_that_created_it() {
        let _g = shared();
        let fs = RamFS::new();
        let root = fs.root_inode();
        let deep = file_at(&dir_at(&root, "a"), "b");
        assert!(Arc::ptr_eq(
            &(deep.fs().root_inode()),
            &(fs.root_inode() as Arc<dyn INode>)
        ));
    }

    // ------------------------------------------------------------ find, dots

    #[test]
    fn dot_is_the_directory_itself_and_dotdot_is_its_parent() {
        let _g = shared();
        let fs = RamFS::new();
        let root = fs.root_inode();
        let d = dir_at(&root, "d");
        assert_eq!(ino(&d.find(".").unwrap()), ino(&d));
        assert_eq!(ino(&d.find("..").unwrap()), ino(&root));
    }

    #[test]
    fn the_root_is_its_own_parent() {
        let _g = shared();
        let fs = RamFS::new();
        let root = fs.root_inode();
        assert_eq!(ino(&root.find("..").unwrap()), ino(&root));
        assert_eq!(ino(&root.find(".").unwrap()), ino(&root));
    }

    #[test]
    fn a_name_that_is_not_there_is_not_found() {
        let _g = shared();
        let fs = RamFS::new();
        assert_eq!(
            fs.root_inode().find("nope").err(),
            Some(FsError::EntryNotFound)
        );
    }

    #[test]
    fn find_inside_a_file_is_refused() {
        let _g = shared();
        let fs = RamFS::new();
        let f = file_at(&fs.root_inode(), "f");
        assert_eq!(f.find("x").err(), Some(FsError::NotDir));
        assert_eq!(f.find(".").err(), Some(FsError::NotDir));
    }

    // --------------------------------------------------------- get_entry

    #[test]
    fn a_directory_lists_dot_dotdot_and_then_its_children_in_order() {
        let _g = shared();
        let fs = RamFS::new();
        let root = fs.root_inode();
        file_at(&root, "beta");
        file_at(&root, "alpha");
        assert_eq!(root.get_entry(0).unwrap(), ".");
        assert_eq!(root.get_entry(1).unwrap(), "..");
        assert_eq!(root.get_entry(2).unwrap(), "alpha");
        assert_eq!(root.get_entry(3).unwrap(), "beta");
        assert_eq!(root.get_entry(4).err(), Some(FsError::EntryNotFound));
    }

    #[test]
    fn listing_a_file_is_refused() {
        let _g = shared();
        let fs = RamFS::new();
        let f = file_at(&fs.root_inode(), "f");
        assert_eq!(f.get_entry(0).err(), Some(FsError::NotDir));
    }

    // -------------------------------------------------------- read and write

    #[test]
    fn what_was_written_is_what_is_read_back() {
        let _g = shared();
        let fs = RamFS::new();
        let f = file_at(&fs.root_inode(), "f");
        assert_eq!(f.write_at(0, b"hola").unwrap(), 4);
        let mut buf = [0u8; 8];
        assert_eq!(f.read_at(0, &mut buf).unwrap(), 4);
        assert_eq!(&buf[..4], b"hola");
        assert_eq!(f.metadata().unwrap().size, 4);
    }

    #[test]
    fn reading_or_writing_a_directory_is_refused() {
        let _g = shared();
        let fs = RamFS::new();
        let d = dir_at(&fs.root_inode(), "d");
        assert_eq!(d.read_at(0, &mut [0u8; 4]).err(), Some(FsError::IsDir));
        assert_eq!(d.write_at(0, b"x").err(), Some(FsError::IsDir));
        assert_eq!(d.poll().err(), Some(FsError::IsDir));
    }

    #[test]
    fn a_file_is_always_ready_and_never_hung_up() {
        let _g = shared();
        let fs = RamFS::new();
        let f = file_at(&fs.root_inode(), "f");
        let p = f.poll().unwrap();
        assert!(p.read && p.write);
        assert!(!p.error && !p.hangup);
    }

    #[test]
    fn resizing_a_directory_is_refused() {
        let _g = shared();
        let fs = RamFS::new();
        let d = dir_at(&fs.root_inode(), "d");
        assert_eq!(d.resize(0).err(), Some(FsError::NotFile));
    }

    #[test]
    fn resize_moves_the_size_the_metadata_reports() {
        let _g = shared();
        let fs = RamFS::new();
        let f = file_at(&fs.root_inode(), "f");
        f.resize(5000).unwrap();
        assert_eq!(f.metadata().unwrap().size, 5000);
        f.resize(3).unwrap();
        assert_eq!(f.metadata().unwrap().size, 3);
    }

    #[test]
    fn set_metadata_changes_the_owner_and_the_mode_and_nothing_else() {
        let _g = shared();
        let fs = RamFS::new();
        let f = file_at(&fs.root_inode(), "f");
        let mut want = f.metadata().unwrap();
        want.mode = 0o600;
        want.uid = 1000;
        want.gid = 1000;
        want.mtime = Timespec { sec: 42, nsec: 7 };
        want.type_ = FileType::Dir;
        want.inode = 0xdead;
        f.set_metadata(&want).unwrap();
        let now = f.metadata().unwrap();
        assert_eq!((now.mode, now.uid, now.gid), (0o600, 1000, 1000));
        assert_eq!(now.mtime, Timespec { sec: 42, nsec: 7 });
        assert_eq!(now.type_, FileType::File, "a chmod cannot change the type");
        assert_ne!(now.inode, 0xdead, "nor the inode number");
    }

    /// Each ramfs is a device of its own, like each tmpfs, and everything
    /// made in it is on it: `/tmp`, `/run` and `/dev/shm` were all device 0.
    #[test]
    fn a_ramfs_is_a_device_of_its_own_and_all_of_it_is_on_it() {
        let _g = shared();
        let (one, two) = (RamFS::new(), RamFS::new());
        let root = one.root_inode();
        let dev = root.metadata().unwrap().dev;
        assert_ne!(dev, 0);
        assert_ne!(dev, two.root_inode().metadata().unwrap().dev);
        let d = dir_at(&root, "d");
        let f = file_at(&d, "f");
        for (what, node) in [("a directory", &d), ("a file in it", &f)] {
            assert_eq!(node.metadata().unwrap().dev, dev, "{}", what);
        }
        // A chmod hands `set_metadata` a whole `Metadata`, `dev` and all.
        let mut other = f.metadata().unwrap();
        other.dev = dev + 1;
        f.set_metadata(&other).unwrap();
        assert_eq!(f.metadata().unwrap().dev, dev, "a chmod moved the file");
    }

    // ------------------------------------------------------------------ link

    #[test]
    fn linking_a_directory_into_itself_is_refused_instead_of_spinning_forever() {
        let _g = shared();
        within("`ln <dir> <dir>/self`", || {
            let fs = RamFS::new();
            let d = dir_at(&fs.root_inode(), "d");
            assert_eq!(
                d.link("self", &d),
                Err(FsError::IsDir),
                "`lock_multiple` write-locks each entry it is given, so naming \
                 one inode twice is a thread waiting for itself"
            );
        });
    }

    #[test]
    fn linking_the_root_into_itself_is_refused_instead_of_spinning_forever() {
        let _g = shared();
        within("`ln / //self`", || {
            let fs = RamFS::new();
            let root = fs.root_inode();
            assert_eq!(root.link("self", &root), Err(FsError::IsDir));
        });
    }

    #[test]
    fn a_hard_link_to_a_directory_is_refused() {
        let _g = shared();
        let fs = RamFS::new();
        let root = fs.root_inode();
        let d = dir_at(&root, "d");
        assert_eq!(root.link("also_d", &d).err(), Some(FsError::IsDir));
    }

    #[test]
    fn a_hard_link_gives_one_inode_two_names_and_two_links() {
        let _g = shared();
        let fs = RamFS::new();
        let root = fs.root_inode();
        let f = file_at(&root, "f");
        f.write_at(0, b"shared").unwrap();
        root.link("g", &f).unwrap();
        assert_eq!(f.metadata().unwrap().nlinks, 2);
        let g = root.find("g").unwrap();
        assert_eq!(ino(&g), ino(&f));
        let mut buf = [0u8; 6];
        g.read_at(0, &mut buf).unwrap();
        assert_eq!(&buf, b"shared");
    }

    #[test]
    fn linking_into_a_file_is_refused() {
        let _g = shared();
        let fs = RamFS::new();
        let root = fs.root_inode();
        let a = file_at(&root, "a");
        let b = file_at(&root, "b");
        assert_eq!(a.link("x", &b).err(), Some(FsError::NotDir));
    }

    #[test]
    fn linking_over_a_name_that_is_taken_is_refused() {
        let _g = shared();
        let fs = RamFS::new();
        let root = fs.root_inode();
        let f = file_at(&root, "f");
        file_at(&root, "g");
        assert_eq!(root.link("g", &f).err(), Some(FsError::EntryExist));
        assert_eq!(
            f.metadata().unwrap().nlinks,
            1,
            "a refused link counts for nothing"
        );
    }

    #[test]
    fn linking_across_filesystems_is_refused() {
        let _g = shared();
        let one = RamFS::new();
        let two = RamFS::new();
        let f = file_at(&two.root_inode(), "f");
        let root = one.root_inode();
        // `downcast_ref` cannot refuse this: both sides are `LockedINode`. Two
        // ramfs are mounted at once in any running system, and `ln /tmp/a
        // /run/b` used to land an inode of one in the other's directory.
        assert_eq!(root.link("f", &f).err(), Some(FsError::NotSameFs));
        assert_eq!(root.find("f").err(), Some(FsError::EntryNotFound));
        assert_eq!(f.metadata().unwrap().nlinks, 1);
    }

    #[test]
    fn an_inode_linked_out_of_a_dropped_filesystem_would_have_no_filesystem() {
        let _g = shared();
        // Why the refusal above matters: `fs` is a `Weak`, and `fs()` unwraps
        // it. The link kept the inode alive; it did not keep the ramfs it named
        // alive, so the surviving name pointed at a filesystem that was gone.
        let f = {
            let two = RamFS::new();
            let f = file_at(&two.root_inode(), "f");
            drop(two);
            f
        };
        let locked = f.downcast_ref::<LockedINode>().unwrap();
        assert!(
            locked.0.read().fs.upgrade().is_none(),
            "this is the dead `Weak` that `fs()` used to unwrap"
        );
    }

    // ---------------------------------------------------------------- unlink

    #[test]
    fn unlinking_drops_the_name_and_the_link_count() {
        let _g = shared();
        let fs = RamFS::new();
        let root = fs.root_inode();
        let f = file_at(&root, "f");
        root.link("g", &f).unwrap();
        root.unlink("f").unwrap();
        assert_eq!(root.find("f").err(), Some(FsError::EntryNotFound));
        assert_eq!(f.metadata().unwrap().nlinks, 1);
        assert_eq!(ino(&root.find("g").unwrap()), ino(&f));
    }

    #[test]
    fn unlinking_a_name_that_is_not_there_is_refused() {
        let _g = shared();
        let fs = RamFS::new();
        assert_eq!(
            fs.root_inode().unlink("nope").err(),
            Some(FsError::EntryNotFound)
        );
    }

    #[test]
    fn unlinking_a_directory_that_still_holds_something_is_refused() {
        let _g = shared();
        let fs = RamFS::new();
        let root = fs.root_inode();
        let d = dir_at(&root, "d");
        file_at(&d, "inside");
        assert_eq!(root.unlink("d").err(), Some(FsError::DirNotEmpty));
        d.unlink("inside").unwrap();
        root.unlink("d").unwrap();
    }

    /// A directory that has been removed takes nothing in: not a new file,
    /// not a new directory, not a link, not a file or a directory moved in.
    /// Whoever is still in it, or holds it open, finds `DirRemoved`
    /// (`ENOENT`), as Linux answers for a dead directory.
    #[test]
    fn a_removed_directory_takes_nothing_in() {
        let _g = shared();
        let fs = RamFS::new();
        let root = fs.root_inode();
        let gone = dir_at(&root, "gone");
        let f = file_at(&root, "f");
        dir_at(&root, "d");
        root.unlink("gone").unwrap();
        assert_eq!(gone.metadata().unwrap().nlinks, 0);
        let refused = Some(FsError::DirRemoved);
        assert_eq!(gone.create("new", FileType::File, 0o644).err(), refused);
        assert_eq!(gone.create("sub", FileType::Dir, 0o755).err(), refused);
        assert_eq!(gone.create("l", FileType::SymLink, 0o777).err(), refused);
        assert_eq!(gone.link("f2", &f).err(), refused);
        assert_eq!(root.move_("f", &gone, "f3").err(), refused);
        assert_eq!(root.move_("d", &gone, "d").err(), refused);
        assert!(gone.get_entry(2).is_err(), "nothing went in");
        // What was refused stayed where it was.
        assert!(root.find("f").is_ok() && root.find("d").is_ok());
        assert_eq!(f.metadata().unwrap().nlinks, 1);
    }

    /// The same calls on a directory that is still there all succeed, so
    /// the refusal above is the removal's and not the calls'.
    #[test]
    fn a_directory_that_is_there_takes_all_of_it() {
        let _g = shared();
        let fs = RamFS::new();
        let root = fs.root_inode();
        let here = dir_at(&root, "here");
        let f = file_at(&root, "f");
        dir_at(&root, "d");
        file_at(&root, "g");
        here.create("new", FileType::File, 0o644).unwrap();
        here.create("sub", FileType::Dir, 0o755).unwrap();
        here.link("f2", &f).unwrap();
        root.move_("g", &here, "g3").unwrap();
        root.move_("d", &here, "d").unwrap();
        assert!(here.find("d").is_ok() && here.find("g3").is_ok());
    }

    #[test]
    fn unlinking_inside_a_file_is_refused() {
        let _g = shared();
        let fs = RamFS::new();
        let f = file_at(&fs.root_inode(), "f");
        assert_eq!(f.unlink("x").err(), Some(FsError::NotDir));
    }

    #[test]
    fn dot_and_dotdot_cannot_be_unlinked() {
        let _g = shared();
        let fs = RamFS::new();
        let root = fs.root_inode();
        assert_eq!(root.unlink(".").err(), Some(FsError::DirNotEmpty));
        assert_eq!(root.unlink("..").err(), Some(FsError::DirNotEmpty));
    }

    // ---------------------------------------------------- lock_multiple

    #[test]
    fn lock_multiple_hands_its_guards_back_in_the_order_it_was_asked() {
        let _g = shared();
        let fs = RamFS::new();
        let root = fs.root_inode();
        let a = dir_at(&root, "a");
        let b = dir_at(&root, "b");
        let (la, lb) = (
            a.downcast_ref::<LockedINode>().unwrap(),
            b.downcast_ref::<LockedINode>().unwrap(),
        );
        let (ia, ib) = (ino(&a), ino(&b));
        // `b` was made second, so it sorts after `a` and the canonical order is
        // not the caller's here.
        let guards = lock_multiple(&[&lb.0, &la.0]);
        assert_eq!(guards[0].extra.inode, ib);
        assert_eq!(guards[1].extra.inode, ia);
    }

    // ------------------------------------------------------- rename: a file

    #[test]
    fn renaming_a_file_within_one_directory_moves_the_name() {
        let _g = shared();
        let fs = RamFS::new();
        let root = fs.root_inode();
        let f = file_at(&root, "old");
        f.write_at(0, b"body").unwrap();
        root.move_("old", &root, "new").unwrap();
        assert_eq!(root.find("old").err(), Some(FsError::EntryNotFound));
        assert_eq!(ino(&root.find("new").unwrap()), ino(&f));
    }

    #[test]
    fn renaming_a_file_into_another_directory_moves_it() {
        let _g = shared();
        let fs = RamFS::new();
        let root = fs.root_inode();
        let to = dir_at(&root, "to");
        let f = file_at(&root, "f");
        root.move_("f", &to, "f").unwrap();
        assert_eq!(root.find("f").err(), Some(FsError::EntryNotFound));
        assert_eq!(ino(&to.find("f").unwrap()), ino(&f));
    }

    #[test]
    fn renaming_over_an_existing_file_replaces_it() {
        let _g = shared();
        let fs = RamFS::new();
        let root = fs.root_inode();
        let src = file_at(&root, "src");
        let dst = file_at(&root, "dst");
        let (i_src, i_dst) = (ino(&src), ino(&dst));
        // apk writes its index to a temp name and renames it over the old one on
        // every refresh; EEXIST here left the cache un-updated forever.
        root.move_("src", &root, "dst").unwrap();
        assert_eq!(ino(&root.find("dst").unwrap()), i_src);
        assert_ne!(i_src, i_dst);
    }

    #[test]
    fn renaming_a_name_onto_itself_is_a_no_op() {
        let _g = shared();
        let fs = RamFS::new();
        let root = fs.root_inode();
        let f = file_at(&root, "f");
        root.move_("f", &root, "f").unwrap();
        assert_eq!(ino(&root.find("f").unwrap()), ino(&f));
    }

    #[test]
    fn renaming_something_that_is_not_there_is_refused() {
        let _g = shared();
        let fs = RamFS::new();
        let root = fs.root_inode();
        assert_eq!(
            root.move_("nope", &root, "x").err(),
            Some(FsError::EntryNotFound)
        );
    }

    // -------------------------------------------------- rename: a directory

    #[test]
    fn renaming_a_directory_moves_it_instead_of_answering_that_it_is_a_directory() {
        let _g = shared();
        within("`mv /old /new` on a directory", || {
            let fs = RamFS::new();
            let root = fs.root_inode();
            let d = dir_at(&root, "old");
            let inner = file_at(&d, "inside");
            // The old path went through `link`, which refuses a directory
            // outright, so every `mv` of a directory under /tmp, /run or
            // /dev/shm gave EISDIR.
            root.move_("old", &root, "new").unwrap();
            assert_eq!(root.find("old").err(), Some(FsError::EntryNotFound));
            let moved = root.find("new").unwrap();
            assert_eq!(ino(&moved), ino(&d));
            assert_eq!(ino(&moved.find("inside").unwrap()), ino(&inner));
        });
    }

    #[test]
    fn a_directory_moved_to_another_parent_takes_its_subtree_with_it() {
        let _g = shared();
        let fs = RamFS::new();
        let root = fs.root_inode();
        let from = dir_at(&root, "from");
        let to = dir_at(&root, "to");
        let d = dir_at(&from, "d");
        let deep = file_at(&dir_at(&d, "sub"), "leaf");
        from.move_("d", &to, "d2").unwrap();
        assert_eq!(from.find("d").err(), Some(FsError::EntryNotFound));
        let moved = to.find("d2").unwrap();
        assert_eq!(ino(&moved), ino(&d));
        assert_eq!(
            ino(&moved.find("sub").unwrap().find("leaf").unwrap()),
            ino(&deep)
        );
    }

    #[test]
    fn a_moved_directory_points_its_dotdot_at_its_new_parent() {
        let _g = shared();
        let fs = RamFS::new();
        let root = fs.root_inode();
        let from = dir_at(&root, "from");
        let to = dir_at(&root, "to");
        let d = dir_at(&from, "d");
        from.move_("d", &to, "d").unwrap();
        assert_eq!(
            ino(&d.find("..").unwrap()),
            ino(&to),
            "`cd` into a moved directory and `cd ..` must arrive where the \
             directory now lives"
        );
    }

    #[test]
    fn a_directory_renamed_in_place_keeps_its_parent() {
        let _g = shared();
        within("`mv /p/old /p/new` on a directory", || {
            let fs = RamFS::new();
            let root = fs.root_inode();
            let parent = dir_at(&root, "p");
            let d = dir_at(&parent, "old");
            parent.move_("old", &parent, "new").unwrap();
            assert_eq!(entries(&parent), alloc::vec![String::from("new")]);
            assert_eq!(ino(&d.find("..").unwrap()), ino(&parent));
        });
    }

    #[test]
    fn a_directory_cannot_be_moved_into_itself() {
        let _g = shared();
        within("`mv /d /d/inside`", || {
            let fs = RamFS::new();
            let root = fs.root_inode();
            let d = dir_at(&root, "d");
            // Refused before the locks are taken, which matters twice over: the
            // destination and the directory being moved are the SAME inode here,
            // so `lock_multiple` would wait for a lock this thread already
            // holds.
            assert_eq!(
                root.move_("d", &d, "inside").err(),
                Some(FsError::InvalidParam),
                "the subtree would have no name left: nothing could reach it \
                 and nothing could free it"
            );
            assert_eq!(ino(&root.find("d").unwrap()), ino(&d));
        });
    }

    #[test]
    fn a_directory_cannot_be_moved_into_its_own_child() {
        let _g = shared();
        let fs = RamFS::new();
        let root = fs.root_inode();
        let d = dir_at(&root, "d");
        let child = dir_at(&d, "child");
        assert_eq!(
            root.move_("d", &child, "loop").err(),
            Some(FsError::InvalidParam)
        );
        assert_eq!(ino(&root.find("d").unwrap()), ino(&d));
        assert_eq!(entries(&child), Vec::<String>::new());
    }

    #[test]
    fn a_directory_cannot_be_moved_into_its_own_grandchild() {
        let _g = shared();
        let fs = RamFS::new();
        let root = fs.root_inode();
        let d = dir_at(&root, "d");
        let deep = dir_at(&dir_at(&d, "a"), "b");
        assert_eq!(
            root.move_("d", &deep, "loop").err(),
            Some(FsError::InvalidParam)
        );
    }

    #[test]
    fn moving_a_directory_up_to_the_root_terminates() {
        let _g = shared();
        // The walk that refuses a cycle climbs `parent` from the destination,
        // and the root is its own parent: without a stop there it walks in
        // place forever with the rename lock held.
        within("`mv /a/b /`", || {
            let fs = RamFS::new();
            let root = fs.root_inode();
            let a = dir_at(&root, "a");
            let b = dir_at(&a, "b");
            a.move_("b", &root, "b").unwrap();
            assert_eq!(ino(&root.find("b").unwrap()), ino(&b));
            assert_eq!(a.find("b").err(), Some(FsError::EntryNotFound));
        });
    }

    #[test]
    fn moving_a_directory_onto_a_name_held_by_a_full_directory_is_refused() {
        let _g = shared();
        let fs = RamFS::new();
        let root = fs.root_inode();
        let src = dir_at(&root, "src");
        let dst = dir_at(&root, "dst");
        file_at(&dst, "occupant");
        assert_eq!(
            root.move_("src", &root, "dst").err(),
            Some(FsError::DirNotEmpty)
        );
        assert_eq!(ino(&root.find("src").unwrap()), ino(&src));
        assert_eq!(ino(&root.find("dst").unwrap()), ino(&dst));
    }

    #[test]
    fn moving_a_directory_over_an_empty_directory_replaces_it() {
        let _g = shared();
        within("`mv /src /dst` over an empty directory", || {
            let fs = RamFS::new();
            let root = fs.root_inode();
            let src = dir_at(&root, "src");
            file_at(&src, "keep");
            dir_at(&root, "dst");
            root.move_("src", &root, "dst").unwrap();
            let now = root.find("dst").unwrap();
            assert_eq!(ino(&now), ino(&src));
            assert!(now.find("keep").is_ok());
            assert_eq!(entries(&root), alloc::vec![String::from("dst")]);
        });
    }

    #[test]
    fn moving_a_directory_into_something_that_is_not_a_directory_is_refused() {
        let _g = shared();
        let fs = RamFS::new();
        let root = fs.root_inode();
        let d = dir_at(&root, "d");
        let f = file_at(&root, "f");
        assert_eq!(root.move_("d", &f, "x").err(), Some(FsError::NotDir));
        assert_eq!(ino(&root.find("d").unwrap()), ino(&d));
    }

    #[test]
    fn moving_a_directory_out_of_a_tree_leaves_its_siblings_alone() {
        let _g = shared();
        let fs = RamFS::new();
        let root = fs.root_inode();
        let from = dir_at(&root, "from");
        let d = dir_at(&from, "d");
        file_at(&from, "sibling");
        dir_at(&from, "zsibling");
        let to = dir_at(&root, "to");
        from.move_("d", &to, "d").unwrap();
        assert_eq!(
            entries(&from),
            alloc::vec![String::from("sibling"), String::from("zsibling")]
        );
        assert_eq!(entries(&to), alloc::vec![String::from("d")]);
        assert_eq!(ino(&to.find("d").unwrap()), ino(&d));
    }

    #[test]
    fn renaming_a_directory_to_its_own_name_is_a_no_op() {
        let _g = shared();
        let fs = RamFS::new();
        let root = fs.root_inode();
        let d = dir_at(&root, "d");
        file_at(&d, "inside");
        root.move_("d", &root, "d").unwrap();
        assert_eq!(ino(&root.find("d").unwrap()), ino(&d));
        assert!(d.find("inside").is_ok());
    }

    #[test]
    fn renaming_into_another_filesystem_is_refused_and_leaves_the_source_alone() {
        let _g = shared();
        let one = RamFS::new();
        let two = RamFS::new();
        let root = one.root_inode();
        let d = dir_at(&root, "d");
        let f = file_at(&root, "f");
        let other_root = two.root_inode();
        assert_eq!(
            root.move_("d", &other_root, "d").err(),
            Some(FsError::NotSameFs)
        );
        assert_eq!(
            root.move_("f", &other_root, "f").err(),
            Some(FsError::NotSameFs)
        );
        // A rename unlinks the source once the destination is linked, so a
        // refusal that came too late would have moved the inode out of this
        // filesystem for good.
        assert_eq!(ino(&root.find("d").unwrap()), ino(&d));
        assert_eq!(ino(&root.find("f").unwrap()), ino(&f));
        assert_eq!(entries(&other_root), Vec::<String>::new());
    }

    #[test]
    fn a_missing_source_is_not_found_even_across_filesystems() {
        let _g = shared();
        let one = RamFS::new();
        let two = RamFS::new();
        // `renameat(2)` reports ENOENT for a source that is not there, whatever
        // else is wrong with the call, so the EXDEV check goes after the lookup.
        assert_eq!(
            one.root_inode().move_("nope", &two.root_inode(), "x").err(),
            Some(FsError::EntryNotFound)
        );
    }

    // ---------------------------------------------------------- the whole fs

    #[test]
    fn a_fresh_filesystem_is_an_empty_writable_root() {
        let _g = shared();
        let fs = RamFS::new();
        let root = fs.root_inode();
        assert_eq!(kind(&root), FileType::Dir);
        assert_eq!(root.metadata().unwrap().mode, 0o777);
        assert_eq!(entries(&root), Vec::<String>::new());
        assert!(fs.sync().is_ok());
        assert!(root.sync_all().is_ok());
        assert!(root.sync_data().is_ok());
    }

    /// The live-bytes counter, the ceiling and the page backend are shared
    /// by every test of the binary. A test that changes them holds this lock
    /// alone ([`with_ramfs_accounting`]); every other test holds it shared
    /// ([`shared`]), so none writes while another has lowered the ceiling
    /// under it (`NoDeviceSpace`) or counts its pages.
    static ACCOUNTING: spin::RwLock<()> = spin::RwLock::new(());

    /// Run alongside other ordinary tests, never during one that changes
    /// the shared accounting.
    pub(super) fn shared() -> spin::RwLockReadGuard<'static, ()> {
        ACCOUNTING.read()
    }

    /// Serialize tests that mutate the shared live-bytes / cap counters.
    fn with_ramfs_accounting<R>(f: impl FnOnce() -> R) -> R {
        let _g = ACCOUNTING.write();
        f()
    }

    #[test]
    fn a_ramfs_reports_the_shared_ceiling() {
        with_ramfs_accounting(|| {
            let fs = RamFS::new();
            let info = fs.info();
            assert_eq!(info.bsize, BLOCK);
            assert_eq!(info.blocks, bytes_cap() / BLOCK);
            assert!(info.bfree <= info.blocks);
            assert_eq!(info.bavail, info.bfree);
        });
    }

    /// A write that would push past the shared ceiling is `ENOSPC`, not a
    /// kernel panic.
    #[test]
    fn a_write_past_the_ramfs_ceiling_is_enospc() {
        with_ramfs_accounting(|| {
            clear_page_backend();
            let prev_cap = bytes_cap();
            // Cap at the current live total: no headroom. Parallel tests may
            // free under us, so re-sample immediately before the write.
            let fs = RamFS::new();
            let f = file_at(&fs.root_inode(), "fat");
            set_bytes_cap(ramfs_live_bytes());
            let err = f.write_at(0, &[0x5au8; BLOCK]);
            drop(f);
            drop(fs);
            set_bytes_cap(prev_cap);
            assert_eq!(
                err,
                Err(FsError::NoDeviceSpace),
                "a download into /tmp past the ceiling must be ENOSPC"
            );
        });
    }

    /// Cap can be raised above the old 128 MiB fixed policy; heap backend still
    /// charges and refuses only at the configured ceiling.
    #[test]
    fn a_configured_cap_allows_more_than_one_block_then_enospc() {
        with_ramfs_accounting(|| {
            clear_page_backend();
            let prev_cap = bytes_cap();
            let base = ramfs_live_bytes();
            // Plenty of room for three blocks of our own.
            set_bytes_cap(base.saturating_add(64 * BLOCK));
            let fs = RamFS::new();
            let f = file_at(&fs.root_inode(), "big");
            let chunk = [0xabu8; BLOCK];
            let err = (|| {
                f.write_at(0, &chunk)?;
                f.write_at(BLOCK, &chunk)?;
                f.write_at(2 * BLOCK, &chunk)?;
                // Snap the ceiling to "exactly full" so the next materialization
                // is ENOSPC even if peers freed under us.
                set_bytes_cap(ramfs_live_bytes());
                f.write_at(3 * BLOCK, &chunk)
            })();
            drop(f);
            drop(fs);
            set_bytes_cap(prev_cap);
            assert_eq!(err, Err(FsError::NoDeviceSpace));
        });
    }

    /// Custom page backend is used when installed; free is called on drop.
    #[test]
    fn a_page_backend_allocates_and_frees() {
        with_ramfs_accounting(|| {
            use core::sync::atomic::AtomicUsize;
            static ALLOCS: AtomicUsize = AtomicUsize::new(0);
            static FREES: AtomicUsize = AtomicUsize::new(0);
            fn alloc_page() -> Option<*mut u8> {
                ALLOCS.fetch_add(1, Ordering::SeqCst);
                let layout = alloc::alloc::Layout::from_size_align(BLOCK, BLOCK).unwrap();
                let p = unsafe { alloc::alloc::alloc_zeroed(layout) };
                if p.is_null() {
                    None
                } else {
                    Some(p)
                }
            }
            fn free_page(p: *mut u8) {
                FREES.fetch_add(1, Ordering::SeqCst);
                let layout = alloc::alloc::Layout::from_size_align(BLOCK, BLOCK).unwrap();
                unsafe { alloc::alloc::dealloc(p, layout) };
            }

            let prev_cap = bytes_cap();
            let base = ramfs_live_bytes();
            ALLOCS.store(0, Ordering::SeqCst);
            FREES.store(0, Ordering::SeqCst);
            set_page_backend(alloc_page, free_page);
            set_bytes_cap(base.saturating_add(2 * BLOCK));

            {
                let fs = RamFS::new();
                let f = file_at(&fs.root_inode(), "p");
                f.write_at(0, &[1u8; BLOCK]).unwrap();
                assert_eq!(ALLOCS.load(Ordering::SeqCst), 1);
                drop(f);
                drop(fs);
            }
            // Drop all Page blocks before clearing the backend so free runs.
            assert_eq!(FREES.load(Ordering::SeqCst), 1);
            assert_eq!(ramfs_live_bytes(), base);
            clear_page_backend();
            set_bytes_cap(prev_cap);
        });
    }

    #[test]
    fn a_ramfs_inode_supports_neither_ioctl_nor_mmap() {
        let _g = shared();
        let fs = RamFS::new();
        let f = file_at(&fs.root_inode(), "f");
        assert_eq!(f.io_control(0, 0).err(), Some(FsError::NotSupported));
        let area = MMapArea {
            start_vaddr: 0,
            end_vaddr: 0x1000,
            prot: 0,
            flags: 0,
            offset: 0,
        };
        assert_eq!(f.mmap(area).err(), Some(FsError::NotSupported));
    }

    #[test]
    fn a_big_sparse_file_costs_nothing_until_it_is_written() {
        let _g = shared();
        let fs = RamFS::new();
        let f = file_at(&fs.root_inode(), "pool");
        // What foot does to its wl_shm pool. The eager version allocated 131072
        // blocks from the kernel heap inside this one call.
        f.resize(512 * 1024 * 1024).unwrap();
        assert_eq!(f.metadata().unwrap().size, 512 * 1024 * 1024);
        let locked = f.downcast_ref::<LockedINode>().unwrap();
        assert_eq!(allocated(&locked.0.read().content), 0);
        f.write_at(256 * 1024 * 1024, b"rendered").unwrap();
        assert_eq!(allocated(&locked.0.read().content), 1);
        let mut buf = [0u8; 8];
        f.read_at(256 * 1024 * 1024, &mut buf).unwrap();
        assert_eq!(&buf, b"rendered");
    }

    /// `mount -t tmpfs -o size=32k`: eight blocks and no more, though the
    /// shared pool has room, `statfs` shows the eight, and a removed file
    /// gives its blocks back.
    #[test]
    fn a_limited_ramfs_is_full_at_its_size() {
        let _g = shared();
        let fs = RamFS::new_limited(8 * BLOCK);
        let root = fs.root_inode();
        let f = root.create("f", FileType::File, 0o644).unwrap();
        let block = [7u8; BLOCK];
        for i in 0..8 {
            f.write_at(i * BLOCK, &block).unwrap();
        }
        assert_eq!(f.write_at(8 * BLOCK, &block), Err(FsError::NoDeviceSpace));
        let info = fs.info();
        assert_eq!((info.blocks, info.bfree), (8, 0));
        let other = RamFS::new();
        other
            .root_inode()
            .create("g", FileType::File, 0o644)
            .unwrap()
            .write_at(0, &block)
            .expect("another ramfs is not charged to this one's size");
        drop(f);
        root.unlink("f").unwrap();
        assert_eq!(fs.info().bfree, 8, "the removed file's blocks came back");
    }

    /// `stat` on a tmpfs file: a page for `st_blksize`, and `st_blocks` the
    /// 512-byte units of the pages it holds, holes not counted.
    #[test]
    fn stat_gives_a_page_for_blksize_and_counts_only_written_pages() {
        let _g = shared();
        let fs = RamFS::new();
        let f = fs.root_inode().create("f", FileType::File, 0o644).unwrap();
        f.write_at(0, b"abc").unwrap();
        f.write_at(10 * BLOCK, b"x").unwrap();
        let m = f.metadata().unwrap();
        assert_eq!(m.blk_size, 4096);
        assert_eq!(m.blocks, 2 * (BLOCK / 512), "two pages written, nine holes");
    }
}
