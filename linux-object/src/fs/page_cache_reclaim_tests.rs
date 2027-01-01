//! What this reclaimer has to get right is not how much it frees, it is what
//! it refuses to free: a mapped entry (page tables point at those frames) and
//! a `MAP_SHARED` entry with no file behind it (the VMO *is* the storage).
//! Each has a test here, next to the ones for the writeback that must happen
//! before the frames go.
//!
//! Every test asserts DELTAS and IDENTITY, never a total: the registry is one
//! for the whole binary, and another module's test may well have an entry in
//! it.

extern crate std;

use super::*;
use crate::fs::file::{inode_cache_vmo, Share, REGISTRY_TEST_LOCK};
use core::sync::atomic::{AtomicUsize, Ordering};
use rcore_fs::vfs::{FileSystem, FileType, FsError, Metadata, PollStatus};
use rcore_fs_ramfs::RamFS;

/// A ramfs file that counts what was written back to it.
struct ProbeInode {
    inner: Arc<dyn INode>,
    writes: Arc<AtomicUsize>,
}

impl INode for ProbeInode {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize, FsError> {
        self.inner.read_at(offset, buf)
    }

    fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize, FsError> {
        self.writes.fetch_add(1, Ordering::SeqCst);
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

/// What `probe_file` hands back: the filesystem root (to unlink through), the
/// raw node (to read back through), the probe wrapper over it, and the probe's
/// write counter.
type ProbeFile = (
    Arc<dyn INode>,
    Arc<dyn INode>,
    Arc<dyn INode>,
    Arc<AtomicUsize>,
);

/// Drop idle caches left by earlier tests.
///
/// A private file cache now survives the process that filled it, which is
/// the point of the cache, and these tests share one registry. A pass that
/// measures "the one entry I just made" has to start from a registry those
/// leftovers are not still sitting in.
fn drain_idle() {
    let picked: EvictedVmos = {
        let registry = SHARED_FILE_VMOS.lock();
        registry
            .iter()
            .filter(|(_, (vmo, inode_weak, _))| {
                Arc::strong_count(vmo) <= 1 && inode_weak.strong_count() <= 1
            })
            .map(|(key, (vmo, _, _))| (*key, vmo.clone()))
            .collect()
    };
    finish_eviction(picked);
}

/// A fresh ramfs holding one file of `content`.
fn probe_file(content: &[u8]) -> ProbeFile {
    let fs = RamFS::new();
    let root = fs.root_inode();
    let node = root
        .create("f", FileType::File, 0o777)
        .expect("create failed");
    node.resize(content.len()).expect("resize failed");
    node.write_at(0, content).expect("write failed");
    let writes = Arc::new(AtomicUsize::new(0));
    let wrapper: Arc<dyn INode> = Arc::new(ProbeInode {
        inner: node.clone(),
        writes: writes.clone(),
    });
    (root, node, wrapper, writes)
}

/// Give `inode` a page cache with its first page resident, and drop the VMO
/// handle so that the registry holds the only reference: an entry nothing maps
/// any more, which is what this reclaimer is about.
///
/// `dirty` is written THROUGH the cache, so the page differs from the file and
/// only writeback can reconcile them.
fn cache_one_page(inode: &Arc<dyn INode>, shared: bool, dirty: Option<&[u8]>) {
    let size = inode.metadata().unwrap().size;
    let vmo = inode_cache_vmo(
        inode,
        "probe",
        size,
        0,
        PAGE_SIZE,
        if shared { Share::Writable } else { Share::Not },
    )
    .expect("the cache vmo should have been created");
    if let Some(bytes) = dirty {
        vmo.write(0, bytes).expect("dirtying the cache failed");
    } else {
        // A clean resident page still has to BE resident, or there is nothing
        // to reclaim and the test proves nothing.
        let mut buf = [0u8; 8];
        vmo.read(0, &mut buf).expect("faulting the page failed");
    }
    drop(vmo);
}

/// Clear out whatever earlier tests left prunable, and keep the registry from
/// shrinking again while this test measures.
///
/// `take_prunable` runs on EVERY registry access, so a test that reads a
/// figure, creates an entry and reads the figure again is also measuring the
/// dead entries its own creation pruned -- the first version of the test below
/// measured exactly zero that way. Touching an unrelated file first does the
/// pruning up front, and holding its handles means nothing of this one's is
/// prunable either.
fn settle_registry() -> (Arc<dyn INode>, Arc<VmObject>) {
    let (_root, _node, wrapper, _) = probe_file(b"settle");
    let vmo = inode_cache_vmo(&wrapper, "settle", 6, 0, PAGE_SIZE, Share::Not)
        .expect("the cache vmo should have been created");
    (wrapper, vmo)
}

/// An entry nobody maps is counted, and its figure is its resident pages --
/// not the length of the file it caches.
#[test]
fn an_unmapped_entry_is_counted_by_its_resident_pages() {
    let _g = REGISTRY_TEST_LOCK.lock();
    drain_idle();
    let _settled = settle_registry();
    let before = count();
    // Four pages long, one page resident.
    let (_root, _node, wrapper, _) = probe_file(&[7u8; 4 * PAGE_SIZE]);
    cache_one_page(&wrapper, false, None);
    assert_eq!(
        count() - before,
        PAGE_SIZE,
        "the count is not the resident bytes of the new entry"
    );
}

/// An entry something still maps is neither counted nor evicted. Those frames
/// are in a page table; handing them back is a use-after-free with the MMU as
/// the accomplice.
#[test]
fn an_entry_that_is_still_mapped_is_left_alone() {
    let _g = REGISTRY_TEST_LOCK.lock();
    drain_idle();
    let _settled = settle_registry();
    let before = count();
    let (_root, _node, wrapper, _) = probe_file(&[1u8; PAGE_SIZE]);
    let size = wrapper.metadata().unwrap().size;
    // The live handle IS the mapping, as far as the registry can tell.
    let mapped = inode_cache_vmo(&wrapper, "mapped", size, 0, PAGE_SIZE, Share::Not)
        .expect("the cache vmo should have been created");
    let mut buf = [0u8; 8];
    mapped.read(0, &mut buf).unwrap();

    assert_eq!(count(), before, "a mapped entry was counted as reclaimable");
    // `scan` may free other idle private caches — those are the page cache,
    // and they are supposed to be reclaimable. What this entry must not do
    // is be among them: something still maps it.
    let _ = scan(8 * PAGE_SIZE);
    assert!(
        crate::fs::file::cache_vmo_of(&wrapper).is_some(),
        "the mapped entry was taken out of the registry"
    );
    drop(mapped);
}

/// A `MAP_SHARED` entry whose file is unlinked is a memfd or an unlinked shm
/// pool: the VMO is its only storage, there is nowhere to write it back to,
/// and evicting it loses data instead of freeing memory. The wl_keyboard
/// keymap lives exactly there.
#[test]
fn a_shared_entry_with_no_file_behind_it_is_never_evicted() {
    let _g = REGISTRY_TEST_LOCK.lock();
    drain_idle();
    let _settled = settle_registry();
    let before = count();
    let (root, _node, wrapper, _) = probe_file(&[3u8; PAGE_SIZE]);
    cache_one_page(&wrapper, true, Some(b"KEYMAP"));
    root.unlink("f").expect("unlink failed");
    assert_eq!(
        wrapper.metadata().unwrap().nlinks,
        0,
        "this test needs an unlinked file"
    );

    assert_eq!(
        count(),
        before,
        "an unlinked shared entry was counted as reclaimable"
    );
    // Other idle private caches may be freed by this pass. This entry must
    // not be: its VMO is the only copy of an unlinked file.
    let _ = scan(8 * PAGE_SIZE);
    assert!(
        crate::fs::file::cache_vmo_of(&wrapper).is_some(),
        "the shared pages of an unlinked file were thrown away"
    );
}

/// The ordinary case: an entry nothing maps, whose file is still there, goes
/// out of the registry and its resident bytes are what the pass answers.
#[test]
fn an_unmapped_entry_of_a_live_file_is_evicted_and_its_bytes_reported() {
    let _g = REGISTRY_TEST_LOCK.lock();
    drain_idle();
    let (_root, _node, wrapper, _) = probe_file(&[9u8; 2 * PAGE_SIZE]);
    cache_one_page(&wrapper, false, None);
    assert!(
        crate::fs::file::cache_vmo_of(&wrapper).is_some(),
        "the entry under test was never registered"
    );

    let freed = scan(PAGE_SIZE);
    assert!(
        freed >= PAGE_SIZE,
        "the pass freed {} bytes, less than the one resident page it had",
        freed
    );
    assert!(
        crate::fs::file::cache_vmo_of(&wrapper).is_none(),
        "the entry was reported as freed but is still registered"
    );
}

/// Dirty pages reach the file BEFORE the frames go. Without this, reclaim
/// turns a `MAP_SHARED` store into silent corruption -- which is what makes
/// writeback the reason this cache cannot be a direct shrinker.
#[test]
fn a_dirty_entry_is_written_back_before_its_frames_go() {
    let _g = REGISTRY_TEST_LOCK.lock();
    drain_idle();
    let (_root, node, wrapper, writes) = probe_file(b"old content, to be overwritten..");
    cache_one_page(&wrapper, true, Some(b"NEW"));

    assert!(scan(PAGE_SIZE) >= PAGE_SIZE, "nothing was reclaimed at all");
    assert!(
        writes.load(Ordering::SeqCst) > 0,
        "the evicted entry was never written back"
    );
    let mut buf = [0u8; 3];
    node.read_at(0, &mut buf).unwrap();
    assert_eq!(&buf, b"NEW", "the reclaimed page never reached the file");
}

/// The pass stops once the target is met, rather than emptying the cache: a
/// 4 MiB shortage must not cost the machine its whole page cache.
#[test]
fn the_pass_stops_once_the_target_is_met() {
    let _g = REGISTRY_TEST_LOCK.lock();
    drain_idle();
    let files: Vec<_> = (0..3).map(|_| probe_file(&[5u8; PAGE_SIZE])).collect();
    for (_, _, wrapper, _) in files.iter() {
        cache_one_page(wrapper, false, None);
    }

    assert_eq!(
        scan(PAGE_SIZE),
        PAGE_SIZE,
        "the pass freed more than the one page it was asked for"
    );
    let left = files
        .iter()
        .filter(|(_, _, wrapper, _)| crate::fs::file::cache_vmo_of(wrapper).is_some())
        .count();
    assert_eq!(left, 2, "the pass emptied the cache instead of stopping");
}

/// The re-check under the lock, which is what makes planning outside it safe.
/// Only "this very VMO, and still nobody but the registry and the plan hold
/// it" may be taken out.
#[test]
fn only_an_entry_still_held_by_the_registry_alone_is_taken() {
    let _g = REGISTRY_TEST_LOCK.lock();
    let (_root, _node, wrapper, _) = probe_file(&[2u8; PAGE_SIZE]);
    cache_one_page(&wrapper, false, None);
    let key = crate::fs::file::cache_key(&wrapper);
    let vmo = crate::fs::file::cache_vmo_of(&wrapper).expect("not registered");

    let registry = SHARED_FILE_VMOS.lock();
    // The registry's reference plus the one the plan holds: the state a pass
    // may act on.
    assert!(
        still_unmapped(&registry, &key, &vmo),
        "the entry the plan holds was refused"
    );
    // One more holder is a mapping that appeared while the plan was being
    // made.
    let mapper = vmo.clone();
    assert!(
        !still_unmapped(&registry, &key, &vmo),
        "an entry somebody mapped after the plan was still taken"
    );
    drop(mapper);
    // A key that is no longer there, and a key whose entry is a different VMO.
    assert!(
        !still_unmapped(&registry, &(usize::MAX, usize::MAX), &vmo),
        "a key the registry does not hold was accepted"
    );
    let other = VmObject::new_paged(1);
    assert!(
        !still_unmapped(&registry, &key, &other),
        "a different VMO under the same key was accepted"
    );
}

/// The figure a pass answers with is what came OUT of the registry, not what
/// it planned to take. An entry somebody mapped while the plan was being made
/// stays, and its bytes are not memory anybody can use.
#[test]
fn the_bytes_reported_are_the_ones_that_came_out() {
    let _g = REGISTRY_TEST_LOCK.lock();
    let (_root, _node, wrapper, _) = probe_file(&[4u8; PAGE_SIZE]);
    cache_one_page(&wrapper, false, None);
    let vmo = crate::fs::file::cache_vmo_of(&wrapper).expect("not registered");
    let key = crate::fs::file::cache_key(&wrapper);

    let plan = alloc::vec![(key, PAGE_SIZE), ((usize::MAX, usize::MAX), 4 * PAGE_SIZE)];
    // Only the first one came out.
    assert_eq!(
        freed_bytes(&plan, &[key]),
        PAGE_SIZE,
        "bytes that stayed in the registry were reported as freed"
    );
    assert_eq!(
        freed_bytes(&plan, &[]),
        0,
        "a pass that took nothing out still reported bytes"
    );
    drop(vmo);
}

/// A cache nothing maps that holds no page, or whose file has no name any
/// more, goes on the next sweep, and lets its file go with it: mapped and
/// never touched (or cut to 0), closed and removed, a file was kept for
/// good, one more each time. A cache with pages of a file that has a name
/// is the page cache, and stays.
#[test]
fn caches_with_nothing_in_them_or_no_name_go_and_let_their_files_go() {
    let _g = REGISTRY_TEST_LOCK.lock();
    // Mapped, never touched, removed.
    let (root, node, wrapper, _) = probe_file(b"never touched");
    let size = wrapper.metadata().unwrap().size;
    drop(inode_cache_vmo(&wrapper, "empty", size, 0, PAGE_SIZE, Share::Not).unwrap());
    drop(wrapper);
    root.unlink("f").unwrap();
    let empty = Arc::downgrade(&node);
    drop(node);
    // Read, removed.
    let (root, node, wrapper, _) = probe_file(b"read once");
    cache_one_page(&wrapper, false, None);
    drop(wrapper);
    root.unlink("f").unwrap();
    let nameless = Arc::downgrade(&node);
    drop(node);
    // Read, still there.
    let (_root, _node, kept, _) = probe_file(b"a library");
    cache_one_page(&kept, false, None);
    let kept_key = crate::fs::file::cache_key(&kept);

    // Caches made one after another, as programs start, sweep in time.
    for _ in 0..4096 {
        if empty.strong_count() == 0 && nameless.strong_count() == 0 {
            break;
        }
        let (_root, _node, wrapper, _) = probe_file(b"x");
        drop(inode_cache_vmo(&wrapper, "x", 1, 0, PAGE_SIZE, Share::Not).unwrap());
    }
    assert_eq!(empty.strong_count(), 0, "an empty cache kept its file");
    assert_eq!(nameless.strong_count(), 0, "a removed file's cache kept it");
    assert!(SHARED_FILE_VMOS.lock().contains_key(&kept_key));
}

// ---------------------------------------------------------------------------
// Writeback of `MAP_SHARED` stores: what it must not lose, undo or redo.
// ---------------------------------------------------------------------------

/// What a [`HookInode`] runs inside its next `write_at`, before the write
/// itself: something that lands between the writeback's read of the cache
/// and its `inode.write_at`.
static HOOK: lock::Mutex<Option<alloc::boxed::Box<dyn FnOnce() + Send>>> = lock::Mutex::new(None);

/// The thread a [`HOOK`] started, for the test to wait for.
static RACER: lock::Mutex<Option<std::thread::JoinHandle<()>>> = lock::Mutex::new(None);

/// A ramfs file whose writes can fail, or run [`HOOK`] first.
struct HookInode {
    inner: Arc<dyn INode>,
    fail: core::sync::atomic::AtomicBool,
    /// `sync_data` fails: a filesystem that took the pages into its own
    /// buffer and finds the disk's error only when asked to sync.
    sync_fails: core::sync::atomic::AtomicBool,
}

impl INode for HookInode {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize, FsError> {
        self.inner.read_at(offset, buf)
    }
    fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize, FsError> {
        let hook = HOOK.lock().take();
        if let Some(hook) = hook {
            hook();
        }
        if self.fail.load(Ordering::SeqCst) {
            return Err(FsError::NoDeviceSpace);
        }
        self.inner.write_at(offset, buf)
    }
    fn resize(&self, len: usize) -> Result<(), FsError> {
        self.inner.resize(len)
    }
    fn poll(&self) -> Result<PollStatus, FsError> {
        self.inner.poll()
    }
    fn metadata(&self) -> Result<Metadata, FsError> {
        self.inner.metadata()
    }
    fn sync_data(&self) -> Result<(), FsError> {
        if self.sync_fails.load(Ordering::SeqCst) {
            return Err(FsError::DeviceError);
        }
        Ok(())
    }
    fn as_any_ref(&self) -> &dyn core::any::Any {
        self
    }
}

fn hook_file(content: &[u8]) -> (Arc<dyn INode>, Arc<dyn INode>, Arc<HookInode>) {
    let (root, node, _, _) = probe_file(content);
    let hook = Arc::new(HookInode {
        inner: node.clone(),
        fail: core::sync::atomic::AtomicBool::new(false),
        sync_fails: core::sync::atomic::AtomicBool::new(false),
    });
    (root, node, hook)
}

/// Make the next writeback of `inode` start `race` on another thread, an
/// open file of `inode` in hand, and give it time to run before the
/// writeback writes: a `write(2)` or `ftruncate(2)` from another process.
fn race_next_writeback(inode: &Arc<dyn INode>, race: fn(&crate::fs::File)) {
    let weak = Arc::downgrade(inode);
    *HOOK.lock() = Some(alloc::boxed::Box::new(move || {
        let inode = weak.upgrade().unwrap();
        let racer = std::thread::spawn(move || {
            let file = crate::fs::File::new(
                inode,
                crate::fs::OpenFlags::RDWR,
                alloc::string::String::from("/f"),
            );
            race(&file);
        });
        *RACER.lock() = Some(racer);
        std::thread::sleep(std::time::Duration::from_millis(50));
    }));
}

fn join_racer() {
    let racer = RACER.lock().take();
    racer.expect("the writeback never ran").join().unwrap();
}

fn evict(inode: &Arc<dyn INode>) -> usize {
    let me = Arc::as_ptr(inode) as *const () as usize;
    forget_where(&|i| Arc::as_ptr(i) as *const () as usize == me)
}

/// A page a program ZEROED through `MAP_SHARED` reaches the file. Every
/// all-zero page used to be skipped ("keep ramfs holes as holes"), and the
/// old bytes came back after eviction.
#[test]
fn a_page_zeroed_through_a_shared_mapping_reaches_the_file() {
    let _g = REGISTRY_TEST_LOCK.lock();
    drain_idle();
    let (_root, node, wrapper, _) = probe_file(&[7u8; PAGE_SIZE]);
    cache_one_page(&wrapper, true, Some(&[0u8; PAGE_SIZE]));
    assert_eq!(evict(&wrapper), 1, "the entry was not evicted");
    let mut buf = [0xffu8; 16];
    node.read_at(0, &mut buf).unwrap();
    assert_eq!(
        buf, [0u8; 16],
        "the zeroes stored through the mapping were lost"
    );
}

/// A writeback that FAILS (ENOSPC, EIO) keeps the entry, the only copy of
/// the `MAP_SHARED` stores, and a later one that succeeds writes them.
#[test]
fn a_failed_writeback_does_not_drop_the_dirty_pages() {
    let _g = REGISTRY_TEST_LOCK.lock();
    drain_idle();
    let (_root, node, hook) = hook_file(b"old content.....");
    let wrapper: Arc<dyn INode> = hook.clone();
    cache_one_page(&wrapper, true, Some(b"NEW"));
    hook.fail.store(true, Ordering::SeqCst);
    let evicted = evict(&wrapper);
    let mut buf = [0u8; 3];
    node.read_at(0, &mut buf).unwrap();
    assert_eq!(&buf, b"old", "precondition: the write really failed");
    assert_eq!(
        evicted, 0,
        "the entry was evicted although its dirty page never reached the file"
    );

    hook.fail.store(false, Ordering::SeqCst);
    assert_eq!(evict(&wrapper), 1, "the kept entry never went");
    node.read_at(0, &mut buf).unwrap();
    assert_eq!(
        &buf, b"NEW",
        "the kept stores were not written the second time"
    );
}

/// `msync` of a mapping whose pages cannot be written is that error, as on
/// Linux, not a silent success.
#[test]
fn msync_reports_a_failed_writeback() {
    let _g = REGISTRY_TEST_LOCK.lock();
    drain_idle();
    let (_root, _node, hook) = hook_file(b"old content.....");
    let wrapper: Arc<dyn INode> = hook.clone();
    let mapping = inode_cache_vmo(&wrapper, "m", 16, 0, PAGE_SIZE, Share::Writable).unwrap();
    mapping.write(0, b"NEW").unwrap();
    hook.fail.store(true, Ordering::SeqCst);
    assert!(crate::fs::sync_shared_file_vmo(&mapping).is_err());
    hook.fail.store(false, Ordering::SeqCst);
    assert_eq!(crate::fs::sync_shared_file_vmo(&mapping), Ok(()));
}

/// `msync(MS_SYNC)` puts the data on the disk (`vfs_fsync_range`), so the
/// disk's error is its answer even when the filesystem took the pages into
/// a buffer of its own without one (generic/283, over `dm-error`).
/// `MS_ASYNC` only hands the pages over.
#[test]
fn msync_sync_reports_the_disk_error_the_writeback_did_not_see() {
    let _g = REGISTRY_TEST_LOCK.lock();
    drain_idle();
    let (_root, _node, hook) = hook_file(b"old content.....");
    let wrapper: Arc<dyn INode> = hook.clone();
    let mapping = inode_cache_vmo(&wrapper, "m", 16, 0, PAGE_SIZE, Share::Writable).unwrap();
    mapping.write(0, b"NEW").unwrap();
    hook.sync_fails.store(true, Ordering::SeqCst);
    assert_eq!(
        crate::fs::msync_shared_file_vmo(&mapping, true),
        Err(crate::error::LxError::EIO),
        "MS_SYNC answered success over a disk that refused the data"
    );
    assert_eq!(crate::fs::msync_shared_file_vmo(&mapping, false), Ok(()));
    hook.sync_fails.store(false, Ordering::SeqCst);
    assert_eq!(crate::fs::msync_shared_file_vmo(&mapping, true), Ok(()));
}

/// A `write(2)` that lands while the reclaimer writes an entry back is not
/// overwritten by the page the writeback read before it. It was, and the
/// entry was then dropped: the write was lost for good.
#[test]
fn a_write_during_writeback_is_not_lost() {
    let _g = REGISTRY_TEST_LOCK.lock();
    drain_idle();
    let (_root, node, hook) = hook_file(b"old content.....");
    let wrapper: Arc<dyn INode> = hook.clone();
    cache_one_page(&wrapper, true, Some(b"MAP"));
    race_next_writeback(&wrapper, |file| {
        assert_eq!(crate::fs::FileLike::write_at(file, 0, b"APP"), Ok(3));
    });
    evict(&wrapper);
    join_racer();
    let mut buf = [0u8; 3];
    node.read_at(0, &mut buf).unwrap();
    assert_eq!(&buf, b"APP", "the write(2) made during writeback was lost");
}

/// An `ftruncate(0)` that lands while the reclaimer writes an entry back is
/// not undone. The writeback wrote the old page past the new end, and the
/// file grew back with the bytes just cut off.
#[test]
fn a_truncate_during_writeback_is_not_undone() {
    let _g = REGISTRY_TEST_LOCK.lock();
    drain_idle();
    let (_root, node, hook) = hook_file(b"secret content..");
    let wrapper: Arc<dyn INode> = hook.clone();
    cache_one_page(&wrapper, true, Some(b"MAP"));
    race_next_writeback(&wrapper, |file| {
        assert_eq!(file.set_len(0), Ok(()));
    });
    evict(&wrapper);
    join_racer();
    assert_eq!(
        node.metadata().unwrap().size,
        0,
        "the truncated bytes came back after the writeback"
    );
}

/// `fsync(2)` (`File::sync_all`) writes back the pages stored through a
/// `MAP_SHARED` mapping; it used to leave them to `msync` or eviction.
#[test]
fn fsync_writes_back_shared_mapping_stores() {
    let _g = REGISTRY_TEST_LOCK.lock();
    drain_idle();
    let (_root, node, wrapper, _) = probe_file(b"old content.....");
    let size = wrapper.metadata().unwrap().size;
    let mapping = inode_cache_vmo(&wrapper, "m", size, 0, PAGE_SIZE, Share::Writable).unwrap();
    mapping.write(0, b"NEW").unwrap();
    let file = crate::fs::File::new(
        wrapper.clone(),
        crate::fs::OpenFlags::RDWR,
        alloc::string::String::from("/m"),
    );
    // The probe has no sync_all of its own (ENOSYS); the page-cache half
    // of fsync is what is under test.
    let _ = file.sync_all();
    let mut buf = [0u8; 3];
    node.read_at(0, &mut buf).unwrap();
    drop(mapping);
    assert_eq!(
        &buf, b"NEW",
        "fsync left the mmap store only in the page cache"
    );
}

/// `sync(2)` writes back the stores of every shared mapping.
#[test]
fn sync_writes_back_shared_mapping_stores() {
    let _g = REGISTRY_TEST_LOCK.lock();
    drain_idle();
    let (_root, node, wrapper, _) = probe_file(b"old content.....");
    let mapping = inode_cache_vmo(&wrapper, "m", 16, 0, PAGE_SIZE, Share::Writable).unwrap();
    mapping.write(0, b"NEW").unwrap();
    assert_eq!(crate::fs::sync_page_cache(None), Ok(()));
    let mut buf = [0u8; 3];
    node.read_at(0, &mut buf).unwrap();
    drop(mapping);
    assert_eq!(
        &buf, b"NEW",
        "sync left the mmap store only in the page cache"
    );
}

/// A `MAP_SHARED` mapping that never stored anything (PROT_READ) does not
/// have its whole resident cache rewritten to the file on eviction.
#[test]
fn a_clean_shared_entry_is_not_rewritten() {
    let _g = REGISTRY_TEST_LOCK.lock();
    drain_idle();
    let (_root, _node, wrapper, writes) = probe_file(&[1u8; 4 * PAGE_SIZE]);
    let size = wrapper.metadata().unwrap().size;
    let vmo = inode_cache_vmo(&wrapper, "ro", size, 0, size, Share::Writable).unwrap();
    let mut buf = alloc::vec![0u8; size];
    vmo.read(0, &mut buf).unwrap();
    drop(vmo);
    assert_eq!(evict(&wrapper), 1);
    assert_eq!(
        writes.load(Ordering::SeqCst),
        0,
        "clean pages of a read-only shared mapping were written back"
    );
}

/// `read(2)` of a file whose cache was never handed out shared skips the
/// registry, and still sees a store once a shared mapping is made.
#[test]
fn a_read_sees_a_store_through_a_mapping_made_after_the_cache() {
    let _g = REGISTRY_TEST_LOCK.lock();
    drain_idle();
    let (_root, _node, wrapper, _) = probe_file(b"old content.....");
    let private = inode_cache_vmo(&wrapper, "p", 16, 0, PAGE_SIZE, Share::Not).unwrap();
    let mut buf = *b"from the inode..";
    crate::fs::cache_overlay_read(&*wrapper, 0, &mut buf);
    assert_eq!(
        &buf, b"from the inode..",
        "a private cache overrode the read"
    );
    let shared = inode_cache_vmo(&wrapper, "s", 16, 0, PAGE_SIZE, Share::Writable).unwrap();
    shared.write(0, b"NEW").unwrap();
    crate::fs::cache_overlay_read(&*wrapper, 0, &mut buf);
    assert_eq!(
        &buf[..3],
        b"NEW",
        "a read missed a store through the mapping"
    );
    drop((private, shared));
}

/// A pass that runs while somebody else holds the registry lock for a
/// moment -- every `read(2)` and `write(2)` takes it -- waits for it, instead
/// of answering "nothing to reclaim": reclaimd kills a process on that
/// answer.
#[test]
fn a_pass_waits_for_the_registry_instead_of_finding_nothing() {
    let _g = REGISTRY_TEST_LOCK.lock();
    drain_idle();
    let (_root, _node, wrapper, _) = probe_file(&[6u8; PAGE_SIZE]);
    cache_one_page(&wrapper, false, None);

    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || {
        let registry = SHARED_FILE_VMOS.lock();
        held_tx.send(()).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        drop(registry);
    });
    held_rx.recv().unwrap();
    let freed = scan(PAGE_SIZE);
    holder.join().unwrap();
    assert!(
        freed >= PAGE_SIZE,
        "a pass that met a held registry lock reclaimed {} bytes",
        freed
    );
}

/// The same entry once the last file of it is gone too: nothing can read
/// those pages again, so they are not "the only copy" of anything any more.
/// A memfd whose process died: stress-ng `memfd` left 150 MiB of them for
/// ~0.7 s after each OOM kill, and the killer took the shell and `timeout`
/// for RAM that was garbage.
#[test]
fn a_shared_entry_nothing_can_reach_is_evicted() {
    let _g = REGISTRY_TEST_LOCK.lock();
    drain_idle();
    let _settled = settle_registry();
    let before = count();
    let (root, node, wrapper, _) = probe_file(&[3u8; PAGE_SIZE]);
    cache_one_page(&wrapper, true, Some(b"GONE"));
    root.unlink("f").expect("unlink failed");
    let gone = Arc::downgrade(&wrapper);
    drop((root, node, wrapper));
    assert!(
        gone.upgrade().is_some(),
        "the cache's page source holds the file"
    );
    assert_eq!(
        count(),
        before + PAGE_SIZE,
        "the pages of a file nobody can reach are reclaimable"
    );
    assert!(scan(8 * PAGE_SIZE) >= PAGE_SIZE);
    assert!(
        gone.upgrade().is_none(),
        "the cache went, and the file with it"
    );
}

/// What the OOM path frees before it kills: the same unreachable pages, with
/// no writeback and nothing else touched.
#[test]
fn drop_unreachable_takes_only_what_nothing_can_reach() {
    let _g = REGISTRY_TEST_LOCK.lock();
    drain_idle();
    let _settled = settle_registry();
    // Still open: kept.
    let (kept_root, _kept_node, kept, _) = probe_file(&[4u8; PAGE_SIZE]);
    cache_one_page(&kept, true, Some(b"OPEN"));
    kept_root.unlink("f").expect("unlink failed");
    // Closed and nameless: goes.
    let (root, node, wrapper, writes) = probe_file(&[5u8; PAGE_SIZE]);
    cache_one_page(&wrapper, true, Some(b"GONE"));
    root.unlink("f").expect("unlink failed");
    let gone = Arc::downgrade(&wrapper);
    drop((root, node, wrapper));

    assert_eq!(drop_unreachable(), PAGE_SIZE);
    assert!(gone.upgrade().is_none());
    assert_eq!(writes.load(Ordering::SeqCst), 0, "nothing to write it to");
    assert!(
        crate::fs::file::cache_vmo_of(&kept).is_some(),
        "an unlinked file still open keeps its pages"
    );
}
