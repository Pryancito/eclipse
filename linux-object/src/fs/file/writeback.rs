//! Writing the page cache back to its files, and keeping that apart from
//! `write(2)` and `truncate(2)`.
//!
//! `write(2)` goes to the inode, and the cache only copies it
//! (`cache_overlay_write`), so the only bytes of the cache the file does not
//! already hold are stores through a `MAP_SHARED` mapping. They reach the
//! file here, from eviction, `msync`, `fsync`, `sync`, `syncfs` and `umount`.
//!
//! A writeback reads a page of the cache and writes it to the inode. Done
//! with nothing held, a `write(2)` landing between the two was overwritten
//! with the page as it was before it, and a `ftruncate` there was undone by
//! the old pages written past the new end. Each file therefore has a lock,
//! by its cache key ([`lock`]), that a writeback holds for its whole pass and
//! that a `write(2)` or a resize of a file with a cache holds across both the
//! inode's change and the cache's: the writeback sees each of them whole or
//! not at all. It is held across filesystem I/O, so it is no spinlock: a
//! waiter gives the CPU away (`crate::fs::yielding`).

use alloc::collections::BTreeSet;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use rcore_fs::vfs::{FileSystem, FsError, INode, Metadata};
use spin::mutex::SpinMutex;
use zircon_object::vm::{VmObject, PAGE_SIZE};

use super::{cache_key, cache_key_from, forget_exec_image, SharedVmoMap, SHARED_FILE_VMOS};
use crate::error::{LxError, LxResult};

/// A registry key: `(filesystem, inode number)`, see `cache_key`.
pub(super) type Key = (usize, usize);

/// The page-cache registry: its entries, and the keys of those ever handed
/// out `MAP_SHARED`.
///
/// The set is what makes the questions only shared entries can answer cheap:
/// which entry may be evicted with a writeback (`take_prunable`, on every
/// `mmap`), which entry a mapping being `msync`ed is, which entries `sync`
/// has to write. They walked the whole registry, every library's cache
/// included. A key stays in it until its entry leaves the registry, also
/// while `finish_eviction` has the entry's flag down for a writeback.
pub(in crate::fs) struct Registry {
    map: SharedVmoMap,
    shared: BTreeSet<Key>,
    /// Shared entries known to hold what their file holds: written back
    /// whole while nothing mapped them, and not handed out since. Only a
    /// store through a mapping makes a cache differ from its file
    /// (`read(2)` and `write(2)` go to the file and are mirrored), so a
    /// `stat` or `fsync` of one has nothing to write.
    clean: BTreeSet<Key>,
    /// Shared entries handed out to a mapping that may store: of a file
    /// open for writing. A `MAP_SHARED` mapping of a read-only one can
    /// never be made writable (`VM_MAYWRITE`, see `sys_mmap`), so a cache
    /// only such mappings ever reached holds what its file holds, and a
    /// `stat` or `fsync` of it has nothing to compare. generic/670 reads a
    /// file through one such mapping while reflinks go into the file: each
    /// `xfs_io` that opened it read the whole cache back from btrfs to
    /// compare, longer as the reader faulted more of it in.
    stores: BTreeSet<Key>,
}

impl Registry {
    pub(super) fn new() -> Self {
        Self {
            map: SharedVmoMap::new(),
            shared: BTreeSet::new(),
            clean: BTreeSet::new(),
            stores: BTreeSet::new(),
        }
    }

    /// `key`'s entry was handed out `MAP_SHARED`, to a mapping that may
    /// store into it when `may_store`.
    pub(super) fn mark_shared(&mut self, key: Key, may_store: bool) {
        self.clean.remove(&key);
        if let Some((_, _, ever_shared)) = self.map.get_mut(&key) {
            *ever_shared = true;
            if may_store {
                self.stores.insert(key);
            }
            if self.shared.insert(key) {
                SHARED_KEYS.store(self.shared.len(), Ordering::Release);
                SHARED_BITS[bit(key) / 64].fetch_or(1 << (bit(key) % 64), Ordering::Release);
            }
        }
    }

    /// `key`'s entry is `vmo`, just written back whole: clean, unless
    /// something maps it (beyond the registry and the caller, it has more
    /// owners), which could store into it again at any moment.
    pub(super) fn mark_clean_if_unmapped(&mut self, key: Key, vmo: &Arc<VmObject>) {
        let ours = self
            .map
            .get(&key)
            .is_some_and(|(v, _, _)| Arc::ptr_eq(v, vmo));
        if ours && Arc::strong_count(vmo) <= 2 {
            self.clean.insert(key);
        }
    }

    /// Whether `key`'s entry is known to hold what its file holds: written
    /// back since it was last handed out, or never handed out to a mapping
    /// that may store.
    pub(super) fn is_clean(&self, key: &Key) -> bool {
        self.clean.contains(key) || !self.stores.contains(key)
    }

    /// The keys of the entries ever handed out `MAP_SHARED`.
    pub(super) fn shared_keys(&self) -> alloc::collections::btree_set::Iter<'_, Key> {
        self.shared.iter()
    }

    /// Take `key`'s entry out. The caller drops it with the lock down.
    pub(super) fn take(&mut self, key: &Key) -> Option<super::SharedVmoEntry> {
        let entry = self.map.remove(key)?;
        self.clean.remove(key);
        self.stores.remove(key);
        if self.shared.remove(key) {
            SHARED_KEYS.store(self.shared.len(), Ordering::Release);
            // Every word is written whole from the keys still shared, so a
            // reader never misses one of them (see `maybe_shared`).
            let mut words = [0u64; BITS / 64];
            for k in &self.shared {
                words[bit(*k) / 64] |= 1 << (bit(*k) % 64);
            }
            for (word, value) in SHARED_BITS.iter().zip(words) {
                word.store(value, Ordering::Release);
            }
        }
        Some(entry)
    }
}

impl Deref for Registry {
    type Target = SharedVmoMap;
    fn deref(&self) -> &SharedVmoMap {
        &self.map
    }
}

/// For lookups and in-place changes of an entry. Entries come in through
/// `insert` (never shared yet, or [`Registry::mark_shared`] after it) and go
/// out through [`Registry::take`], which keeps the shared set in step.
impl DerefMut for Registry {
    fn deref_mut(&mut self) -> &mut SharedVmoMap {
        &mut self.map
    }
}

/// The entries whose eviction writeback failed (`ENOSPC` on a full tmpfs,
/// `EIO`): when each may be tried again, and how many times in a row it
/// failed. Every `mmap` prunes, and an entry whose pages cannot reach its
/// full filesystem stayed prunable, so each `mmap` of every process
/// compared and rewrote every such cache again: 128 `fsstress` workers on
/// a full tmpfs kept both CPUs in that loop for good (xfstests
/// generic/269). The pages stay (they are the only copy); only the retry
/// from `take_prunable` waits, from 250 ms doubling to 30 s. `msync`,
/// `fsync` and `sync` still write at once.
static BACKOFF: SpinMutex<alloc::collections::BTreeMap<Key, (u64, u32)>> =
    SpinMutex::new(alloc::collections::BTreeMap::new());
static BACKOFF_LEN: AtomicUsize = AtomicUsize::new(0);

fn now_ns() -> u64 {
    kernel_hal::timer::timer_now().as_nanos() as u64
}

/// The eviction writeback of `key` succeeded (`ok`) or failed.
pub(super) fn note_eviction_writeback(key: Key, ok: bool) {
    if ok && BACKOFF_LEN.load(Ordering::Acquire) == 0 {
        return;
    }
    let mut map = BACKOFF.lock();
    if ok {
        map.remove(&key);
    } else {
        let fails = map.get(&key).map_or(0, |(_, n)| *n).saturating_add(1);
        let wait = (250_000_000u64 << fails.min(7)).min(30_000_000_000);
        map.insert(key, (now_ns() + wait, fails));
    }
    BACKOFF_LEN.store(map.len(), Ordering::Release);
}

/// `key` left the registry: nothing to retry.
pub(super) fn forget_backoff(key: Key) {
    if BACKOFF_LEN.load(Ordering::Acquire) != 0 {
        note_eviction_writeback(key, true);
    }
}

/// Whether `take_prunable` should leave `key` alone for now.
pub(super) fn backing_off(key: Key) -> bool {
    if BACKOFF_LEN.load(Ordering::Acquire) == 0 {
        return false;
    }
    let until = BACKOFF.lock().get(&key).map(|(until, _)| *until);
    until.is_some_and(|until| now_ns() < until)
}

/// How many keys the shared set holds, read with no lock: `fsync`, `sync`
/// and `syncfs` of a machine with no `MAP_SHARED` file mapping (most of the
/// time) skip the registry, and the question of the file's key, altogether.
static SHARED_KEYS: AtomicUsize = AtomicUsize::new(0);

/// A filter of the shared keys, read with no lock: `read(2)` asks it before
/// it takes the registry lock.
const BITS: usize = 4096;
static SHARED_BITS: [AtomicU64; BITS / 64] = [const { AtomicU64::new(0) }; BITS / 64];

fn bit(key: Key) -> usize {
    let h = (key.0 as u64)
        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        .wrapping_add(key.1 as u64)
        .wrapping_mul(0xBF58_476D_1CE4_E5B9);
    (h >> 40) as usize % BITS
}

/// Whether `key` may have an entry that was handed out `MAP_SHARED`. `false`
/// is certain: only a shared entry can hold bytes the file does not (a
/// private one is filled from the file and given every `write(2)`), so
/// `read(2)` has nothing to take from the cache then. The bit is set before
/// the mapping is handed out, so before any store through it.
pub(super) fn maybe_shared(key: Key) -> bool {
    SHARED_BITS[bit(key) / 64].load(Ordering::Acquire) & (1 << (bit(key) % 64)) != 0
}

/// Caches made so far: a `write(2)` that found no cache before it wrote
/// looks again only when one was made meanwhile (see [`write_mirrored`]).
static CACHES_MADE: AtomicUsize = AtomicUsize::new(0);

/// A cache was put in the registry. Under the registry lock.
pub(super) fn note_made() {
    CACHES_MADE.fetch_add(1, Ordering::AcqRel);
}

/// The cache of `key`, if there is one.
fn lookup(key: Key) -> Option<Arc<VmObject>> {
    SHARED_FILE_VMOS
        .lock()
        .get(&key)
        .map(|(vmo, _, _)| vmo.clone())
}

/// The keys whose lock is held. A handful at a time: one per writeback or
/// `write(2)` of a cached file under way.
static HELD: SpinMutex<Vec<Key>> = SpinMutex::new(Vec::new());

/// A file's writeback lock, held: let go when dropped.
#[must_use]
pub(super) struct Held(Key);

impl Drop for Held {
    fn drop(&mut self) {
        let mut held = HELD.lock();
        if let Some(at) = held.iter().position(|k| *k == self.0) {
            held.swap_remove(at);
        }
    }
}

/// The writeback lock of the file `key` names. Exact per file, not a slot
/// of a table: its holder waits for the filesystem, and on a filesystem
/// served from userspace the server's own write of another file that shared
/// the slot would wait for it in turn.
pub(super) fn lock(key: Key) -> Held {
    crate::fs::yielding::take(|| {
        let mut held = HELD.lock();
        if held.contains(&key) {
            None
        } else {
            held.push(key);
            Some(Held(key))
        }
    })
}

/// Zero the cache from `eof` to the end of its page: bytes a `MAP_SHARED`
/// mapping stored past the end of the file never were the file's, and the
/// file growing over them must read zeros there (Linux zeroes that tail
/// as `i_size` moves: fsx `-e`, xfstests generic/363). Only a committed
/// page holds anything to zero.
pub(super) fn zero_past_eof(vmo: &VmObject, eof: usize) {
    let page = eof / PAGE_SIZE;
    let end = ((page + 1) * PAGE_SIZE).min(vmo.len());
    if eof.is_multiple_of(PAGE_SIZE) || eof >= end || vmo.committed_paddr(page).is_none() {
        return;
    }
    let zeros = [0u8; PAGE_SIZE];
    let _ = vmo.write_mirror(eof, &zeros[..end - eof]);
}

/// The file grew from `old` bytes by a path that does not go through the
/// cache (a reflink clone or copy past its end): zero what a `MAP_SHARED`
/// store left in the cache past `old`, as [`zero_past_eof`] does for a
/// write (fsx clone past EOF, xfstests generic/363).
pub fn cache_grew(inode: &Arc<dyn INode>, old: usize) {
    let md = inode.metadata().ok();
    if md.as_ref().is_some_and(|m| m.size <= old) {
        return;
    }
    let key = cache_key_from(&**inode, md.as_ref());
    if let Some(vmo) = lookup(key) {
        let _held = lock(key);
        zero_past_eof(&vmo, old);
    }
}

/// Copy `buf`, just written to the file at `offset`, into every page of
/// `vmo` that is committed, so mappings that faulted those pages see it.
/// Pages not yet committed fill from the inode on their first fault.
pub(super) fn copy_into(vmo: &VmObject, offset: usize, buf: &[u8]) {
    if buf.is_empty() {
        return;
    }
    // The inode has the bytes now; a page of the cache being read from it
    // with no lock held may have read the old ones, and it is not committed
    // yet, so the loop below would not see it. It is read again.
    vmo.note_source_change();
    let end = offset + buf.len();
    // A write that made the file longer makes the cache as long: a
    // `MAP_SHARED` mapping that `mremap` grows over the new part is the
    // file's there, as on Linux, and not an anonymous tail that nobody
    // writes back (LTP `mremap01`).
    super::grow_cache_vmo(vmo, end.div_ceil(PAGE_SIZE) * PAGE_SIZE);
    let last = (end - 1) / PAGE_SIZE;
    for page in offset / PAGE_SIZE..=last {
        if page * PAGE_SIZE >= vmo.len() || vmo.committed_paddr(page).is_none() {
            continue;
        }
        let s = (page * PAGE_SIZE).max(offset);
        let e = ((page + 1) * PAGE_SIZE).min(end);
        let _ = vmo.write_mirror(s, &buf[s - offset..e - offset]);
    }
}

/// `write(2)` of `buf` at `offset` of `inode` by `write`, and the copy of
/// what it wrote into the file's cache, under the file's writeback lock when
/// it has a cache: a writeback sees both or neither. Two writers of one file
/// also copy into the cache in the order they wrote the inode.
///
/// A file with no cache takes no lock: no writeback can be running for it.
/// One made while the write runs is looked for again afterwards, as before
/// (its pages may have been read before the write), and is only looked for
/// when a cache was made meanwhile at all.
///
/// `md`: the attributes of `inode`, when the caller has just asked for them.
pub(super) fn write_mirrored(
    inode: &Arc<dyn INode>,
    offset: usize,
    buf: &[u8],
    md: Option<Metadata>,
    write: impl FnOnce(&[u8]) -> Result<usize, FsError>,
) -> Result<usize, FsError> {
    // One question to the inode for both caches: on a network filesystem it
    // is a round trip.
    let md = md.or_else(|| inode.metadata().ok());
    let key = cache_key_from(&**inode, md.as_ref());
    let made = CACHES_MADE.load(Ordering::Acquire);
    let cached = lookup(key);
    let held = cached.as_ref().map(|_| lock(key));
    // No program run from this file is appraised once while it changes.
    let _writing = crate::fs::exec_content::writing(md.as_ref());
    let n = write(buf)?;
    if n == 0 {
        return Ok(0);
    }
    forget_exec_image(md.as_ref());
    let cache = match cached {
        Some(vmo) if CACHES_MADE.load(Ordering::Acquire) == made => Some(vmo),
        _ if CACHES_MADE.load(Ordering::Acquire) != made => lookup(key),
        _ => None,
    };
    if let Some(vmo) = cache {
        let _held = held.unwrap_or_else(|| lock(key));
        if let Some(old) = md.as_ref().map(|m| m.size) {
            if offset + n > old {
                zero_past_eof(&vmo, old);
            }
        }
        copy_into(&vmo, offset, &buf[..n]);
    }
    Ok(n)
}

/// Resize `inode` to `len` and its cache with it (`ftruncate`, `truncate`,
/// `O_TRUNC`), under the file's writeback lock when it has a cache: a
/// writeback under way would otherwise write the pages past the new end back
/// and grow the file again with the bytes just cut off.
pub fn resize_cached(inode: &Arc<dyn INode>, len: usize) -> Result<(), FsError> {
    // One question to the inode and one registry lookup for both the lock
    // and the cache's resize (`cache_truncate` asks both again).
    let md = inode.metadata().ok();
    let key = cache_key_from(&**inode, md.as_ref());
    let cached = lookup(key);
    let _held = cached.as_ref().map(|_| lock(key));
    let _writing = crate::fs::exec_content::writing(md.as_ref());
    inode.resize(len)?;
    forget_exec_image(md.as_ref());
    if let Some(vmo) = cached {
        if let Some(old) = md.as_ref().map(|m| m.size) {
            zero_past_eof(&vmo, old.min(len));
        }
        super::truncate_cache_vmo(&vmo, len);
    }
    Ok(())
}

/// `fallocate(2)` growing `inode` to `len` when it is shorter, and its
/// cache with it: [`INode::grow`] where the filesystem judges and sets the
/// length in one step, else a compare and [`resize_cached`].
pub fn grow_cached(inode: &Arc<dyn INode>, len: usize) -> Result<(), FsError> {
    let md = inode.metadata().ok();
    let key = cache_key_from(&**inode, md.as_ref());
    let cached = lookup(key);
    let _held = cached.as_ref().map(|_| lock(key));
    match inode.grow(len) {
        Some(res) => res?,
        None => {
            drop(_held);
            if md.is_none_or(|m| len > m.size) {
                return resize_cached(inode, len);
            }
            return Ok(());
        }
    }
    if let Some(vmo) = cached {
        if let Some(old) = md.as_ref().map(|m| m.size) {
            if old < len {
                zero_past_eof(&vmo, old);
            }
        }
        // To the length the file has now: a write may have grown it further.
        let now = inode.metadata().map_or(len, |m| m.size.max(len));
        super::truncate_cache_vmo(&vmo, now);
    }
    Ok(())
}

/// `fallocate(FALLOC_FL_PUNCH_HOLE)` of `inode` and of its cache with it:
/// the cached pages of the range read as zeros too, or a read through
/// the cache (and a writeback) brought the punched bytes back (xfstests
/// generic/075, 091: fsx `PUNCH` then `READ BAD DATA`). `None` where the
/// filesystem does not punch.
pub fn punch_cached(inode: &Arc<dyn INode>, offset: usize, len: usize) -> Option<LxResult> {
    let md = inode.metadata().ok();
    let key = cache_key_from(&**inode, md.as_ref());
    let cached = lookup(key);
    let _held = cached.as_ref().map(|_| lock(key));
    let _writing = crate::fs::exec_content::writing(md.as_ref());
    if let Err(e) = inode.punch_hole(offset, len)? {
        return Some(Err(e.into()));
    }
    forget_exec_image(md.as_ref());
    if let Some(vmo) = cached {
        let end = offset.saturating_add(len).min(vmo.len());
        let zeros = [0u8; PAGE_SIZE];
        let mut at = offset;
        while at < end {
            let page_end = (at / PAGE_SIZE + 1) * PAGE_SIZE;
            let n = page_end.min(end) - at;
            // Only a page that is in the cache: one that is not is read
            // from the file, which has the hole now.
            if vmo.committed_paddr(at / PAGE_SIZE).is_some() {
                let _ = vmo.write_mirror(at, &zeros[..n]);
            }
            at += n;
        }
    }
    Some(Ok(()))
}

/// Read `buf.len()` bytes of `inode` at `offset`, zeros past its end.
/// `false` when the filesystem failed.
fn read_page(inode: &Arc<dyn INode>, offset: usize, buf: &mut [u8]) -> bool {
    buf.fill(0);
    let mut done = 0;
    while done < buf.len() {
        match inode.read_at(offset + done, &mut buf[done..]) {
            Ok(0) => break,
            Ok(k) => done += k,
            Err(_) => return false,
        }
    }
    true
}

fn write_page(inode: &Arc<dyn INode>, offset: usize, buf: &[u8]) -> Result<(), FsError> {
    let mut done = 0;
    while done < buf.len() {
        match inode.write_at(offset + done, &buf[done..]) {
            Ok(0) => return Err(FsError::DeviceError),
            Ok(k) => done += k,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Write the pages of `vmo`, the cache of `inode`, that differ from the file
/// back to it. The first error comes back, after every other page has been
/// tried: the caller must then keep the cache, which holds the only copy.
///
/// Only up to the file's size, read under the lock: the cache is rounded up
/// to whole pages and may be longer than the file, and writing those pages
/// would EXTEND it.
///
/// A page is written only when it differs from what the file holds, as
/// `cache_flush` does. A page zeroed through a mapping is written like any
/// other (it used to be skipped as "a hole", and the old bytes came back); a
/// hole that reads as zeros stays a hole, so a sparse ramfs pool is not
/// densified; and the clean pages of a mapping that never stored anything
/// (any `PROT_READ` `MAP_SHARED` one) are not all rewritten on every
/// eviction (`msync` writes the pages that are not all zeros
/// without reading the file: see `WriteBack`).
///
/// `key` is the entry's registry key, given rather than asked of the inode:
/// a file can outlive its filesystem object (ramfs holds it weakly), and
/// asking it for that then panics.
///
/// `WriteBack::Changed` compares every page with the file first: eviction,
/// `fsync`, `sync`, where a clean page rewritten is wasted I/O (a
/// `PROT_READ` model file of gigabytes). `WriteBack::NonZero` (`msync`, which
/// programs call often and on few pages) writes every page that is not all
/// zeros without reading it first, as before, and compares only the zero
/// pages: reading back each page doubled the cost of an `msync`.
pub(super) fn writeback_shared_vmo(
    key: Key,
    vmo: &Arc<VmObject>,
    inode: &Arc<dyn INode>,
    which: WriteBack,
) -> Result<(), FsError> {
    let pages = vmo.len() / PAGE_SIZE;
    if vmo.committed_pages_in_range(0, pages) == 0 {
        return Ok(());
    }
    let _held = lock(key);
    let md = inode.metadata()?;
    let size = md.size;
    let limit = pages.min(size.div_ceil(PAGE_SIZE));
    // The pages stored into since the last writeback, with `WRITE` taken
    // from every mapping of them: a store from now on marks its page again
    // for the next one. `msync` leaves them marked and writable: a program
    // calls it between its stores, and each page stored into again would
    // take a write fault (it wrote every committed page before). `None`:
    // the cache keeps no such set (something stores into it past the page
    // tables), and every page is compared.
    let dirty = vmo.take_dirty(limit, which == WriteBack::NonZero);
    let mut cached = alloc::vec![0u8; PAGE_SIZE];
    let mut on_disk = Vec::new();
    let mut failed = None;
    let mut wrote = false;
    let mut one = |idx: usize, marked: bool| {
        if vmo.committed_paddr(idx).is_none() {
            return;
        }
        let offset = idx * PAGE_SIZE;
        let n = PAGE_SIZE.min(size - offset);
        if vmo.read(offset, &mut cached[..n]).is_err() {
            if marked {
                vmo.mark_dirty(idx, idx + 1);
            }
            return;
        }
        // A marked page was stored into: written, unless it reads as zeros
        // (a hole of the file stays one). An unmarked one is compared when
        // nothing can tell (see above).
        let compare = match which {
            WriteBack::Changed if !marked => true,
            _ => cached[..n].iter().all(|b| *b == 0),
        };
        if compare {
            on_disk.resize(PAGE_SIZE, 0);
            if read_page(inode, offset, &mut on_disk[..n]) && cached[..n] == on_disk[..n] {
                return;
            }
        }
        match write_page(inode, offset, &cached[..n]) {
            Ok(()) => wrote = true,
            Err(e) => {
                // The only copy: the next writeback tries it again.
                if marked {
                    vmo.mark_dirty(idx, idx + 1);
                }
                failed.get_or_insert(e);
            }
        }
    };
    match &dirty {
        Some(runs) => {
            for &(first, count) in runs {
                for idx in first..first + count {
                    one(idx, true);
                }
            }
        }
        None => {
            for idx in 0..limit {
                one(idx, false);
            }
        }
    }
    if wrote {
        forget_exec_image(Some(&md));
    }
    failed.map_or(Ok(()), Err)
}

/// Which pages of a cache a writeback writes: see [`writeback_shared_vmo`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(in crate::fs) enum WriteBack {
    Changed,
    NonZero,
}

/// Write back a MAP_SHARED file VMO to its inode (`msync`).
///
/// No-op when the VMO is anonymous, private, or not registered — callers can
/// invoke this on every mapping in an `msync` range without filtering first.
/// A page that cannot be written is the error (`EIO`, `ENOSPC`), as on Linux.
pub fn sync_shared_file_vmo(vmo: &Arc<VmObject>) -> LxResult {
    msync_shared_file_vmo(vmo, false)
}

/// [`sync_shared_file_vmo`], and with `durable` (`MS_SYNC`) the file's data
/// then on the disk, as Linux's `msync` runs `vfs_fsync_range` for
/// `MS_SYNC`: a filesystem that buffers what it is given (EclipseFS, btrfs)
/// took the pages and answered `Ok`, and the disk's `EIO` was never seen
/// (generic/283 maps a file over `dm-error` and expects `msync -s` to fail).
pub fn msync_shared_file_vmo(vmo: &Arc<VmObject>, durable: bool) -> LxResult {
    if !vmo.is_shared_object() && !vmo.is_file_backed() {
        return Ok(());
    }
    // Only a shared entry can be what a `MAP_SHARED` mapping maps.
    let found = {
        let registry = SHARED_FILE_VMOS.lock();
        let found = registry.shared.iter().find_map(|key| {
            registry
                .get(key)
                .filter(|(cached, _, _)| Arc::ptr_eq(cached, vmo))
                .map(|(cached, inode_weak, _)| (*key, cached.clone(), inode_weak.clone()))
        });
        found
    };
    let Some((key, vmo, inode_weak)) = found else {
        return Ok(());
    };
    match super::entry_inode(&inode_weak, &vmo) {
        Some(inode) => {
            writeback_shared_vmo(key, &vmo, &inode, WriteBack::NonZero).map_err(LxError::from)?;
            if durable {
                inode.sync_data().map_err(LxError::from)?;
            }
            Ok(())
        }
        None => Ok(()),
    }
}

/// `stat` of a file mapped `MAP_SHARED`: the stores made through the mapping
/// reach the file first, so its size, blocks and (through the write)
/// `mtime`/`ctime` say they happened. Linux stamps the times at the first
/// write fault (`file_update_time` from `page_mkwrite`); this kernel has no
/// such fault, and a `stat` is the first place anyone can look (generic/080).
/// Cheap when nothing is mapped shared; an error is left for `msync`/`fsync`.
pub fn flush_before_stat(inode: &Arc<dyn INode>) {
    let _ = flush_inode(inode);
}

/// `fsync`/`fdatasync`: the stores made through `MAP_SHARED` mappings of
/// `inode` go to it first (`lld` writes its output so).
pub(super) fn flush_inode(inode: &Arc<dyn INode>) -> LxResult {
    // Set before the mapping is handed out, so before any store through it.
    if SHARED_KEYS.load(Ordering::Acquire) == 0 {
        return Ok(());
    }
    let key = cache_key(inode);
    if !maybe_shared(key) {
        return Ok(());
    }
    let vmo = {
        let registry = SHARED_FILE_VMOS.lock();
        match registry.shared.contains(&key) && !registry.is_clean(&key) {
            true => registry.get(&key).map(|(vmo, _, _)| vmo.clone()),
            false => None,
        }
    };
    let Some(vmo) = vmo else {
        return Ok(());
    };
    writeback_clean(key, &vmo, inode)
}

/// [`writeback_shared_vmo`] of every changed page, and the entry marked
/// clean if that wrote it all and nothing maps it: every later `stat` of
/// the file compared each cached page with the file's (one filesystem read
/// a page), and `fsx` stats its file at every step (generic/127 ran 8x
/// slower than on Linux on a file that had been mapped once).
fn writeback_clean(key: Key, vmo: &Arc<VmObject>, inode: &Arc<dyn INode>) -> LxResult {
    writeback_shared_vmo(key, vmo, inode, WriteBack::Changed).map_err(LxError::from)?;
    SHARED_FILE_VMOS.lock().mark_clean_if_unmapped(key, vmo);
    Ok(())
}

/// Write back every shared entry `pick` takes whose file is still linked
/// (a memfd's cache IS its storage). The first error comes back, after the
/// others were tried.
fn flush_where(pick: &dyn Fn(&Key) -> bool) -> LxResult {
    if SHARED_KEYS.load(Ordering::Acquire) == 0 {
        return Ok(());
    }
    // The vector is sized with the lock down and never grows under it: the
    // registry lock runs with interrupts off.
    let room = SHARED_FILE_VMOS.lock().shared.len();
    let mut todo = Vec::with_capacity(room);
    {
        let registry = SHARED_FILE_VMOS.lock();
        let dirty = |k: &&Key| pick(k) && !registry.is_clean(k);
        for key in registry.shared.iter().filter(dirty).take(room) {
            if let Some((vmo, inode_weak, _)) = registry.get(key) {
                todo.push((*key, vmo.clone(), inode_weak.clone()));
            }
        }
    }
    let mut result = Ok(());
    for (key, vmo, inode_weak) in todo {
        let Some(inode) = super::entry_inode(&inode_weak, &vmo) else {
            continue;
        };
        if inode.metadata().map_or(true, |m| m.nlinks == 0) {
            continue;
        }
        if let Err(e) = writeback_clean(key, &vmo, &inode) {
            if result.is_ok() {
                result = Err(e);
            }
        }
    }
    result
}

fn fs_ptr(fs: &Arc<dyn FileSystem>) -> usize {
    Arc::as_ptr(fs) as *const () as usize
}

/// `sync` (`None`) and `syncfs` (that filesystem): the stores made through
/// `MAP_SHARED` mappings go to their files, before the filesystems are asked
/// to write what they hold.
pub fn sync_page_cache(fs: Option<&Arc<dyn FileSystem>>) -> LxResult {
    match fs {
        None => flush_where(&|_| true),
        Some(fs) => {
            let fs = fs_ptr(fs);
            flush_where(&|key| key.1 != usize::MAX && key.0 == fs)
        }
    }
}

/// After the filesystems `fss` were unmounted: the caches of their files
/// that nothing maps go, those whose writeback failed too. Their pages were
/// kept as the only copy of what could not be written; with the mount gone
/// nothing can write them any more, and they held the filesystem, and the
/// disk under it (a mapped device that could not be removed, generic/475).
/// Linux drops them in `generic_shutdown_super` the same way.
pub(in crate::fs) fn forget_unmounted(fss: &[Arc<dyn FileSystem>]) {
    let ptrs: Vec<usize> = fss.iter().map(fs_ptr).collect();
    let room = SHARED_FILE_VMOS.lock().len();
    let mut keys: Vec<Key> = Vec::with_capacity(room);
    let mut gone = Vec::with_capacity(room);
    {
        let mut registry = SHARED_FILE_VMOS.lock();
        let ours = |key: &Key| key.1 != usize::MAX && ptrs.contains(&key.0);
        for (key, (vmo, _, _)) in registry.iter().filter(|(k, _)| ours(k)).take(room) {
            if Arc::strong_count(vmo) == 1 {
                keys.push(*key);
            }
        }
        for key in &keys {
            if let Some(entry) = registry.take(key) {
                gone.push(entry);
            }
        }
    }
    drop(gone);
    for key in keys {
        forget_backoff(key);
    }
}

/// Before the filesystems `fss` (a mount, and the filesystem it wraps) are
/// unmounted: their files' `MAP_SHARED` stores go to them, and the caches
/// nothing maps and no open file holds go, which otherwise held their
/// files (and the filesystem) for good. A store that cannot be written is the error, and the mount
/// stays, unless `force`.
pub(in crate::fs) fn before_umount(fss: &[Arc<dyn FileSystem>], force: bool) -> LxResult {
    let ptrs: Vec<usize> = fss.iter().map(fs_ptr).collect();
    let ours = |key: &Key| key.1 != usize::MAX && ptrs.contains(&key.0);
    let flushed = flush_where(&ours);
    // A tmpfs that a store cannot be written back to is full (a fill test
    // ran it to `ENOSPC`): on Linux those pages are the file and nothing
    // can fail here, so a store that does not fit must not keep the mount
    // up for good, which made every later test's `umount` `ENOSPC`.
    let tmpfs = fss
        .iter()
        .any(|fs| fs.info().ftype == rcore_fs::vfs::TMPFS_MAGIC);
    // Nor does a full disk: Linux reserved the room at write(2) and its
    // writeback cannot fail ENOSPC, so its umount never does (generic/013 on
    // a btrfs fsstress filled). What does not fit is lost, as the write that
    // Linux would have refused. An I/O error is returned: `umount_from`
    // then drops what could not be written, as Linux does. A qgroup at its
    // limit is the same as a full disk (btrfs charges at write(2)).
    let full = matches!(flushed, Err(LxError::ENOSPC) | Err(LxError::EDQUOT));
    // A filesystem shut down (`FS_IOC_SHUTDOWN`) takes no more writes:
    // they are lost, as on Linux, and its unmount goes on.
    let down = fss.iter().any(|fs| fs.is_shut_down());
    if full {
        warn!("umount: writeback found the filesystem full; dropping what did not fit");
    }
    if flushed.is_err() && !force && !tmpfs && !full && !down {
        return flushed;
    }
    // The caches of its files that nothing maps, by key: asking each
    // cache's file which filesystem it is on can panic (see
    // `writeback_shared_vmo`). `finish_eviction` checks each again under
    // the lock, and keeps one whose writeback fails.
    let room = SHARED_FILE_VMOS.lock().len();
    let mut picked = Vec::with_capacity(room);
    {
        let registry = SHARED_FILE_VMOS.lock();
        for (key, (vmo, inode_weak, _)) in registry.iter().filter(|(k, _)| ours(k)).take(room) {
            // Nothing maps it and no file of it is open: the rule of
            // `take_prunable`.
            if Arc::strong_count(vmo) == 1 && inode_weak.strong_count() <= 1 {
                picked.push((*key, vmo.clone()));
            }
        }
    }
    super::finish_eviction(picked);
    Ok(())
}
