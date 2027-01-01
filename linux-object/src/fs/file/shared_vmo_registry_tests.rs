//! The registry lock is a ticket spinlock held with interrupts off, so
//! what may run under it is the whole story. A KERNEL STOP on real
//! hardware (build `c7bdfaf`) caught the holder of this lock parked in
//! `GlobalAlloc::dealloc` while eight other CPUs spun on `cache_vmo_of`:
//! eviction used to write back to the filesystem and free the evicted
//! VMO's frames from *inside* the critical section.
//!
//! These tests pin the two halves of the fix: the writeback still happens,
//! and it happens with the lock down.

use super::*;
use core::sync::atomic::{AtomicUsize, Ordering};
use rcore_fs::vfs::{FileSystem, FsError, Metadata, PollStatus};
use rcore_fs_ramfs::RamFS;

/// Serializes the tests of this module, with the page-cache reclaimer's
/// (see [`super::REGISTRY_TEST_LOCK`]).
use super::REGISTRY_TEST_LOCK;

/// What the probe saw, kept by the test: the probe inode itself must die
/// with the registry entry, so it cannot hold the counters.
#[derive(Default)]
struct Probe {
    writes: AtomicUsize,
    /// `write_at` calls that found the registry lock already held.
    writes_under_lock: AtomicUsize,
    /// The registry key of the file, once the test has set it (`watch`).
    key_fs: AtomicUsize,
    key_ino: AtomicUsize,
    watch: core::sync::atomic::AtomicBool,
    /// `write_at` calls made while the file's cache was NOT registered:
    /// a reader in that window would have read the file without it.
    writes_unregistered: AtomicUsize,
}

/// A ramfs file that reports, on every `write_at`, whether the registry
/// lock was free at that moment.
struct ProbeInode {
    inner: Arc<dyn INode>,
    probe: Arc<Probe>,
}

impl INode for ProbeInode {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize, FsError> {
        self.inner.read_at(offset, buf)
    }

    fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize, FsError> {
        self.probe.writes.fetch_add(1, Ordering::SeqCst);
        match SHARED_FILE_VMOS.try_lock() {
            // Free: taking and releasing it here is exactly what a real
            // filesystem write may end up doing underneath us.
            Some(guard) => {
                if self.probe.watch.load(Ordering::SeqCst) {
                    let key = (
                        self.probe.key_fs.load(Ordering::SeqCst),
                        self.probe.key_ino.load(Ordering::SeqCst),
                    );
                    if !guard.contains_key(&key) {
                        self.probe
                            .writes_unregistered
                            .fetch_add(1, Ordering::SeqCst);
                    }
                }
                drop(guard)
            }
            None => {
                self.probe.writes_under_lock.fetch_add(1, Ordering::SeqCst);
            }
        }
        self.inner.write_at(offset, buf)
    }

    fn poll(&self) -> Result<PollStatus, FsError> {
        self.inner.poll()
    }

    fn metadata(&self) -> Result<Metadata, FsError> {
        self.inner.metadata()
    }

    fn as_any_ref(&self) -> &dyn core::any::Any {
        self
    }
}

/// A fresh ramfs file of `content`. Returns the raw ramfs node (to read
/// back through, since the probe will be gone) and the probe wrapper.
fn probe_file(content: &[u8]) -> (Arc<dyn INode>, Arc<dyn INode>, Arc<Probe>) {
    let fs = RamFS::new();
    let root = fs.root_inode();
    let node = root
        .create("f", FileType::File, 0o777)
        .expect("create failed");
    node.resize(content.len()).expect("resize failed");
    node.write_at(0, content).expect("write failed");
    let probe = Arc::new(Probe::default());
    let wrapper: Arc<dyn INode> = Arc::new(ProbeInode {
        inner: node.clone(),
        probe: probe.clone(),
    });
    (node, wrapper, probe)
}

/// Register a cache for `wrapper`, dirty its first page, and consume every
/// reference to it so the registry's own cycle is all that keeps it alive:
/// the state `take_prunable` evicts.
///
/// Takes `wrapper` BY VALUE on purpose. The eviction rule is "nothing maps
/// the VMO and no fd is still open", and a second `Arc<dyn INode>` in the
/// test is indistinguishable from an open fd.
fn register_dirty_cache(wrapper: Arc<dyn INode>, dirty: &[u8]) {
    let size = wrapper.metadata().unwrap().size;
    let vmo = inode_cache_vmo(&wrapper, "probe", size, 0, PAGE_SIZE, Share::Writable)
        .expect("the cache vmo should have been created");
    vmo.write(0, dirty).expect("dirtying the cache failed");
    // Both handles go; the registry entry stays, holding the only strong
    // reference to the VMO and -- through the VMO's FrameFiller -- the only
    // strong reference to the inode.
    drop(vmo);
    drop(wrapper);
}

/// The evicted entry's dirty pages still reach the file. This is the whole
/// point of eviction-time writeback: a `MAP_SHARED` store must survive the
/// writer's `munmap`, which is what the wl_keyboard keymap depends on.
#[test]
fn eviction_writes_the_dirty_cache_back_to_the_file() {
    let _g = REGISTRY_TEST_LOCK.lock();
    let (node, wrapper, probe) = probe_file(b"old content, to be overwritten..");
    register_dirty_cache(wrapper, b"NEW");

    // Any later registry access prunes. Use an unrelated file so nothing
    // about this call can resurrect the entry under test.
    let (_other_node, other, _) = probe_file(b"x");
    let _ = inode_cache_vmo(&other, "other", 1, 0, PAGE_SIZE, Share::Not);

    assert!(
        probe.writes.load(Ordering::SeqCst) > 0,
        "writeback never called the inode"
    );
    let mut buf = [0u8; 3];
    node.read_at(0, &mut buf).unwrap();
    assert_eq!(&buf, b"NEW", "the evicted cache was not written back");
}

/// ... and no part of that writeback runs under the registry lock. This is
/// the regression: with the lock held, a filesystem write reaches inode
/// locks that `read(2)` and `write(2)` already hold when they come the
/// other way round through `cache_overlay_read` -- an AB-BA -- and any
/// allocation it makes parks the holder on the heap lock with interrupts
/// off.
#[test]
fn eviction_writeback_runs_with_the_registry_lock_down() {
    let _g = REGISTRY_TEST_LOCK.lock();
    let (_node, wrapper, probe) = probe_file(b"old content, to be overwritten..");
    register_dirty_cache(wrapper, b"NEW");

    let (_other_node, other, _) = probe_file(b"x");
    let _ = inode_cache_vmo(&other, "other", 1, 0, PAGE_SIZE, Share::Not);

    assert!(
        probe.writes.load(Ordering::SeqCst) > 0,
        "writeback never ran, so this test proved nothing"
    );
    assert_eq!(
        probe.writes_under_lock.load(Ordering::SeqCst),
        0,
        "writeback ran inside the registry's critical section"
    );
}

/// The cache stays registered while its dirty pages are written back,
/// so whoever opens the file in the meantime still reads them.
///
/// Regression: eviction took the entry out of the registry FIRST. A
/// `rustc` that opened a freshly linked proc-macro `.so` while the
/// writeback was still on its way to the served filesystem read the
/// zeros of the linker's `ftruncate` for every page not yet written --
/// "no `.rustc` section" (E0786), compiling vstd inside Eclipse.
#[test]
fn the_cache_stays_registered_until_its_writeback_is_done() {
    let _g = REGISTRY_TEST_LOCK.lock();
    let content = alloc::vec![0u8; 3 * PAGE_SIZE];
    let (node, wrapper, probe) = probe_file(&content);
    let key = cache_key(&wrapper);
    probe.key_fs.store(key.0, Ordering::SeqCst);
    probe.key_ino.store(key.1, Ordering::SeqCst);
    // Three dirty pages, the way a linker leaves its output: the
    // section table is the last one.
    let size = wrapper.metadata().unwrap().size;
    let vmo = inode_cache_vmo(&wrapper, "lib.so", size, 0, 3 * PAGE_SIZE, Share::Writable)
        .expect("the cache vmo should have been created");
    for page in 0..3 {
        vmo.write(page * PAGE_SIZE, &[page as u8 + 1; 16]).unwrap();
    }
    drop(vmo);
    drop(wrapper);
    probe.watch.store(true, Ordering::SeqCst);

    let (_other_node, other, _) = probe_file(b"x");
    let _ = inode_cache_vmo(&other, "other", 1, 0, PAGE_SIZE, Share::Not);

    assert_eq!(
        probe.writes.load(Ordering::SeqCst),
        3,
        "every dirty page should have been written back once"
    );
    assert_eq!(
        probe.writes_unregistered.load(Ordering::SeqCst),
        0,
        "the cache left the registry before its writeback was done"
    );
    assert!(
        !SHARED_FILE_VMOS.lock().contains_key(&key),
        "the written-back entry was not taken out afterwards"
    );
    let mut last = [0u8; 16];
    node.read_at(2 * PAGE_SIZE, &mut last).unwrap();
    assert_eq!(last, [3u8; 16], "the last page never reached the file");
}

/// `take_prunable` keeps what is still in use and takes only the dead,
/// handing the entries out alive so the caller drops them outside the
/// lock.
#[test]
fn take_prunable_keeps_live_entries_and_hands_dead_ones_out_alive() {
    let _g = REGISTRY_TEST_LOCK.lock();
    let (_live_node, live, _) = probe_file(b"still mapped");
    let live_vmo = inode_cache_vmo(&live, "live", 12, 0, PAGE_SIZE, Share::Not)
        .expect("the cache vmo should have been created");

    let (_dead_node, dead, dead_probe) = probe_file(b"nobody holds this");
    register_dirty_cache(dead, b"Z");

    let evicted = {
        let registry = SHARED_FILE_VMOS.lock();
        take_prunable(&registry)
    };
    // What is asserted is IDENTITY, not how many rows the registry had:
    // another module's test may have left a dead entry of its own in it,
    // and a count would make this test about that instead.
    assert!(!evicted.is_empty(), "nothing was taken at all");
    for (key, vmo) in &evicted {
        assert_eq!(
            Arc::strong_count(vmo),
            2,
            "a picked VMO is the registry's and the caller's, nobody else's"
        );
        assert!(
            SHARED_FILE_VMOS.lock().contains_key(key),
            "a picked entry left the registry before its writeback"
        );
    }
    let keys: alloc::vec::Vec<_> = evicted.iter().map(|(key, _)| *key).collect();
    let removed = finish_eviction(evicted);
    assert_eq!(removed, keys, "an entry nobody touched did not come out");

    // That THIS test's dead entry is one of the taken ones, asserted
    // through its own probe: the writeback of an evicted entry goes to
    // its inode, so a write the probe saw is that entry having been
    // evicted and no other.
    assert!(
        dead_probe.writes.load(Ordering::SeqCst) > 0,
        "the dead entry of this test was not among the ones taken"
    );

    // The live one is untouched and still registered.
    assert!(
        cache_vmo_of(&live).is_some(),
        "a mapped cache was pruned out from under its mapper"
    );
    drop(live_vmo);
}

/// A library mapped `MAP_PRIVATE`, then unmapped when the process exits,
/// has to still be here for the next process. `take_prunable` runs on the
/// next `mmap`; dropping the cache there is a full re-read of every
/// shared object on every program start.
#[test]
fn an_idle_private_file_cache_is_kept() {
    let _g = REGISTRY_TEST_LOCK.lock();
    let (_node, wrapper, _) = probe_file(b"library bytes");
    let size = wrapper.metadata().unwrap().size;
    let key = cache_key(&wrapper);
    let vmo = inode_cache_vmo(&wrapper, "libc.so", size, 0, PAGE_SIZE, Share::Not)
        .expect("the cache vmo should have been created");
    // Nothing maps it, and no fd holds the inode: the state a process
    // leaves its libraries in when it exits.
    drop(vmo);
    drop(wrapper);

    let evicted = {
        let registry = SHARED_FILE_VMOS.lock();
        let evicted = take_prunable(&registry);
        assert!(
            registry.contains_key(&key),
            "an idle private file cache was dropped; the next exec re-reads it from disk"
        );
        evicted
    };
    finish_eviction(evicted);
    assert!(
        SHARED_FILE_VMOS.lock().contains_key(&key),
        "dropping the shared entries that WERE pruned took the library cache with them"
    );
}

/// One handle on a ramfs file, as a filesystem that makes a new one for
/// each lookup (btrfs) hands out: two of them name the same file and the
/// same cache.
struct Handle(Arc<dyn INode>);

impl INode for Handle {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize, FsError> {
        self.0.read_at(offset, buf)
    }

    fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize, FsError> {
        self.0.write_at(offset, buf)
    }

    fn poll(&self) -> Result<PollStatus, FsError> {
        self.0.poll()
    }

    fn metadata(&self) -> Result<Metadata, FsError> {
        self.0.metadata()
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        self.0.fs()
    }

    fn as_any_ref(&self) -> &dyn core::any::Any {
        self
    }
}

/// A file mapped, closed, opened again through a new handle and stored into
/// through a mapping of that one: once both handles are closed, eviction
/// still writes those stores to the file. The registry's weak handle names
/// the latest opener's, which died at its close; the cache's own source
/// still has the first one. Evicted with no writeback, the stores were lost
/// and the file read back as it was before them (xfstests generic/074, the
/// second round of `fstest -m` on btrfs).
#[test]
fn eviction_after_a_reopen_through_a_new_handle_still_writes_back() {
    let _g = REGISTRY_TEST_LOCK.lock();
    let fs = RamFS::new();
    let node = fs
        .root_inode()
        .create("f", FileType::File, 0o644)
        .expect("create failed");
    node.write_at(0, b"old").expect("write failed");

    let first: Arc<dyn INode> = Arc::new(Handle(node.clone()));
    let vmo =
        inode_cache_vmo(&first, "h", 3, 0, PAGE_SIZE, Share::Writable).expect("first mapping");
    drop(vmo);
    drop(first);

    let again: Arc<dyn INode> = Arc::new(Handle(node.clone()));
    let vmo =
        inode_cache_vmo(&again, "h", 3, 0, PAGE_SIZE, Share::Writable).expect("second mapping");
    vmo.write(0, b"NEW").expect("store through the mapping");
    drop(vmo);
    drop(again);

    // Any later registry access prunes.
    let (_other_node, other, _) = probe_file(b"x");
    let _ = inode_cache_vmo(&other, "other", 1, 0, PAGE_SIZE, Share::Not);

    let key = (
        Arc::as_ptr(&fs) as *const () as usize,
        node.metadata().unwrap().inode,
    );
    assert!(
        !SHARED_FILE_VMOS.lock().contains_key(&key),
        "the cache was not evicted, so this proves nothing"
    );
    let mut buf = [0u8; 3];
    node.read_at(0, &mut buf).unwrap();
    assert_eq!(&buf, b"NEW", "the stores of the second mapping were lost");
}

/// A ramfs file that counts its reads.
struct CountingHandle(Arc<dyn INode>, Arc<AtomicUsize>);

impl INode for CountingHandle {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize, FsError> {
        self.1.fetch_add(1, Ordering::SeqCst);
        self.0.read_at(offset, buf)
    }

    fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize, FsError> {
        self.0.write_at(offset, buf)
    }

    fn poll(&self) -> Result<PollStatus, FsError> {
        self.0.poll()
    }

    fn metadata(&self) -> Result<Metadata, FsError> {
        self.0.metadata()
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        self.0.fs()
    }

    fn as_any_ref(&self) -> &dyn core::any::Any {
        self
    }
}

/// Once a cache that was stored into through a mapping has been written
/// back with nothing mapping it, a `stat` (or `fsync`) has nothing left to
/// write and must not read the file to find that out: every `stat` read the
/// whole file back to compare it with the cache, and `fsx`, which stats its
/// file at every step, ran 8x slower than on Linux on a file it had mapped
/// once (xfstests generic/127). A new mapping makes the cache a candidate
/// again.
#[test]
fn a_cache_written_back_while_unmapped_is_not_compared_again() {
    let _g = REGISTRY_TEST_LOCK.lock();
    let fs = RamFS::new();
    let node = fs
        .root_inode()
        .create("f", FileType::File, 0o644)
        .expect("create failed");
    node.write_at(0, &[b'o'; 3 * PAGE_SIZE])
        .expect("write failed");
    let reads = Arc::new(AtomicUsize::new(0));
    let file: Arc<dyn INode> = Arc::new(CountingHandle(node.clone(), reads.clone()));
    let len = 3 * PAGE_SIZE;

    let vmo = inode_cache_vmo(&file, "c", len, 0, len, Share::Writable).expect("mapping");
    vmo.write(0, b"NEW").expect("store through the mapping");
    drop(vmo);
    writeback::flush_inode(&file).expect("first flush");
    let mut buf = [0u8; 3];
    node.read_at(0, &mut buf).unwrap();
    assert_eq!(&buf, b"NEW", "the first flush wrote the store");

    let before = reads.load(Ordering::SeqCst);
    for _ in 0..4 {
        writeback::flush_inode(&file).expect("later flush");
    }
    assert_eq!(
        reads.load(Ordering::SeqCst),
        before,
        "a clean cache was compared with its file again"
    );

    let vmo = inode_cache_vmo(&file, "c", len, 0, len, Share::Writable).expect("mapping again");
    vmo.write(PAGE_SIZE, b"TWO")
        .expect("store through the new mapping");
    drop(vmo);
    writeback::flush_inode(&file).expect("flush after the new mapping");
    node.read_at(PAGE_SIZE, &mut buf).unwrap();
    assert_eq!(&buf, b"TWO", "a store after a new mapping was not written");
    drop(file);
}

/// A cache that only `MAP_SHARED` mappings of a read-only open reached
/// cannot differ from its file: such a mapping can never be made
/// writable. So a `stat` or `fsync` while one maps it reads nothing of the
/// file. Each one compared the whole cache with the file, a read per page,
/// and generic/670, which reads a file through such a mapping while
/// reflinks go into it, ran over 3x slower than on Linux.
#[test]
fn a_cache_mapped_only_read_only_is_not_compared() {
    let _g = REGISTRY_TEST_LOCK.lock();
    let fs = RamFS::new();
    let node = fs
        .root_inode()
        .create("ro", FileType::File, 0o644)
        .expect("create failed");
    node.write_at(0, &[b'r'; 4 * PAGE_SIZE])
        .expect("write failed");
    let reads = Arc::new(AtomicUsize::new(0));
    let file: Arc<dyn INode> = Arc::new(CountingHandle(node.clone(), reads.clone()));
    let len = 4 * PAGE_SIZE;

    let mapped = inode_cache_vmo(&file, "ro", len, 0, len, Share::ReadOnly).expect("mapping");
    let mut page = alloc::vec![0u8; len];
    mapped.read(0, &mut page).expect("fault the pages in");
    let before = reads.load(Ordering::SeqCst);
    for _ in 0..4 {
        writeback::flush_inode(&file).expect("flush");
    }
    assert_eq!(
        reads.load(Ordering::SeqCst),
        before,
        "a cache no mapping can store into was compared with its file"
    );

    // A writable mapping as well: a store can come, and is written.
    let writable = inode_cache_vmo(&file, "ro", len, 0, len, Share::Writable).expect("mapping");
    writable.write(PAGE_SIZE, b"NEW").expect("store");
    writeback::flush_inode(&file).expect("flush after the store");
    let mut buf = [0u8; 3];
    node.read_at(PAGE_SIZE, &mut buf).unwrap();
    assert_eq!(
        &buf, b"NEW",
        "the store through the writable mapping was lost"
    );
    drop((mapped, writable));
    drop(file);
}

/// Page caches keep the set of their stored pages while this is alive (off
/// by default in libos, where nothing faults).
struct DirtyPagesOn(bool);

impl DirtyPagesOn {
    fn new() -> Self {
        let was = zircon_object::vm::dirty_pages_enabled();
        zircon_object::vm::set_dirty_pages(true);
        DirtyPagesOn(was)
    }
}

impl Drop for DirtyPagesOn {
    fn drop(&mut self) {
        zircon_object::vm::set_dirty_pages(self.0);
    }
}

/// A cache that a writable `MAP_SHARED` mapping still maps, stored into at
/// one page: a `stat` or `fsync` writes that page and reads nothing of the
/// file. It compared every cached page with the file, a filesystem read
/// per page, at every `stat` while the mapping lived (xfstests generic/670
/// and 671 map their file read-write and read it while reflinks and direct
/// writes change it: 1599 and 2382 s under TCG, Linux 483 and 356).
#[test]
fn a_writeback_of_a_mapped_cache_writes_the_stored_pages_and_reads_nothing() {
    let _g = REGISTRY_TEST_LOCK.lock();
    let _on = DirtyPagesOn::new();
    let fs = RamFS::new();
    let node = fs
        .root_inode()
        .create("f", FileType::File, 0o644)
        .expect("create failed");
    node.write_at(0, &[b'o'; 3 * PAGE_SIZE])
        .expect("write failed");
    let reads = Arc::new(AtomicUsize::new(0));
    let file: Arc<dyn INode> = Arc::new(CountingHandle(node.clone(), reads.clone()));
    let len = 3 * PAGE_SIZE;

    let vmo = inode_cache_vmo(&file, "d", len, 0, len, Share::Writable).expect("mapping");
    assert!(vmo.tracks_dirty());
    // Every page in the cache, as a reader of the mapping leaves it.
    let mut page = alloc::vec![0u8; PAGE_SIZE];
    for i in 0..3 {
        vmo.read(i * PAGE_SIZE, &mut page).unwrap();
    }
    vmo.write(PAGE_SIZE, b"NEW")
        .expect("store through the mapping");

    let before = reads.load(Ordering::SeqCst);
    writeback::flush_inode(&file).expect("flush");
    let mut buf = [0u8; 3];
    node.read_at(PAGE_SIZE, &mut buf).unwrap();
    assert_eq!(&buf, b"NEW", "the store was not written");
    for _ in 0..4 {
        writeback::flush_inode(&file).expect("later flush");
    }
    assert_eq!(
        reads.load(Ordering::SeqCst),
        before,
        "the writebacks compared the cache with its file"
    );

    // A later store is written by the next one.
    vmo.write(2 * PAGE_SIZE + 8, b"TWO").expect("second store");
    writeback::flush_inode(&file).expect("flush after the second store");
    node.read_at(2 * PAGE_SIZE + 8, &mut buf).unwrap();
    assert_eq!(&buf, b"TWO", "the second store was not written");
    drop(vmo);
    drop(file);
}
