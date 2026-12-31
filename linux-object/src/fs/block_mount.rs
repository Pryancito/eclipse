//! Block-backed and file-backed devices for mountable filesystems.

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use core::cmp::{max, min};

use lock::Mutex;

use super::yielding::YieldingMutex;
use rcore_fs::dev::{DevError, Device, Result as DevResult};
use rcore_fs::vfs::{FsError, INode, Result as VfsResult};
use zcore_drivers::{scheme::BlockScheme, DeviceResult};

use super::devfs::BlockDev;

/// 512-byte sector buffer aligned for AHCI DMA.
#[repr(align(4096))]
struct SectorBuf([u8; 512]);

const SECTOR: usize = 512;

/// Backing store for a mount operation.
pub enum MountBackend {
    Block(Arc<dyn BlockScheme>),
    File(Arc<dyn INode>),
}

impl MountBackend {
    pub fn from_inode(inode: Arc<dyn INode>) -> VfsResult<Self> {
        use rcore_fs::vfs::FileType;
        let ty = inode.metadata()?.type_;
        match ty {
            FileType::BlockDevice => {
                let dev = inode
                    .as_any_ref()
                    .downcast_ref::<BlockDev>()
                    .ok_or(FsError::NotSupported)?;
                Ok(Self::Block(dev.block_scheme()))
            }
            FileType::File => Ok(Self::File(inode)),
            _ => Err(FsError::NotSupported),
        }
    }
}

/// The device number of `inode` when it is a block device: the `st_dev` of
/// a filesystem Linux mounts from it (quota-tools find a mount by it).
pub fn rdev_of(inode: &Arc<dyn INode>) -> Option<usize> {
    let m = inode.metadata().ok()?;
    (m.type_ == rcore_fs::vfs::FileType::BlockDevice).then_some(m.rdev)
}

/// Whether `inode` is a block device whose disk is read-only.
pub fn is_read_only_disk(inode: &Arc<dyn INode>) -> bool {
    inode
        .as_any_ref()
        .downcast_ref::<BlockDev>()
        .is_some_and(|d| d.is_read_only())
}

/// The name of the disk behind `inode`, a block device node.
pub fn disk_name_of(inode: &Arc<dyn INode>) -> Option<alloc::string::String> {
    let dev = inode.as_any_ref().downcast_ref::<BlockDev>()?;
    Some(alloc::string::String::from(dev.disk_name()))
}

/// Byte-oriented device over a block driver.
///
/// Deliberately CACHE-FREE: in production this device exists only underneath
/// [`CachedDevice`] (see [`device_from_backend`]), whose sector cache fully
/// shadows anything cached here. The old internal `SectorCache` meant every
/// cold sector was boxed, BTreeMap-inserted and copied TWICE (once per layer)
/// — ~4,100 extra heap boxes and ~8,000 BTreeMap operations per cold MiB, all
/// inside IRQ-off filesystem lock sections, for a cache that could never be
/// hit (the layer above absorbs every repeat).
pub struct BlockByteDevice {
    block: Arc<dyn BlockScheme>,
}

impl BlockByteDevice {
    pub fn new(block: Arc<dyn BlockScheme>) -> Self {
        Self { block }
    }

    /// Read `buf.len() / 512` consecutive sectors starting at `block_id` in one
    /// device transfer. `buf.len()` must be a non-zero multiple of 512.
    fn read_sectors(&self, block_id: usize, buf: &mut [u8]) -> DeviceResult {
        self.block.read_block(block_id, buf)
    }

    /// Write `buf.len() / 512` consecutive sectors starting at `block_id` in
    /// one device transfer. `buf.len()` must be a non-zero multiple of 512.
    fn write_sectors(&self, block_id: usize, buf: &[u8]) -> DeviceResult {
        self.block.write_block(block_id, buf)
    }
}

impl Device for BlockByteDevice {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> DevResult<usize> {
        const BS: usize = 512;
        let mut temp = SectorBuf([0u8; 512]);
        let mut done = 0usize;

        // Partial leading sector.
        let head_off = offset % BS;
        if head_off != 0 && done < buf.len() {
            let take = min(buf.len(), BS - head_off);
            self.read_sectors(offset / BS, &mut temp.0)
                .map_err(|_| DevError)?;
            buf[..take].copy_from_slice(&temp.0[head_off..head_off + take]);
            done += take;
        }

        // Whole-sector middle: a single multi-sector transfer.
        let mid = ((buf.len() - done) / BS) * BS;
        if mid > 0 {
            let block_id = (offset + done) / BS;
            self.read_sectors(block_id, &mut buf[done..done + mid])
                .map_err(|e| {
                    warn!(
                        "blockdev: read_block(block_id={}, {} sectors) failed: {:?} \
                         (byte_off={:#x}, block_count={})",
                        block_id,
                        mid / BS,
                        e,
                        offset + done,
                        self.block.block_count(),
                    );
                    DevError
                })?;
            done += mid;
        }

        // Partial trailing sector.
        if done < buf.len() {
            let take = buf.len() - done;
            self.read_sectors((offset + done) / BS, &mut temp.0)
                .map_err(|_| DevError)?;
            buf[done..].copy_from_slice(&temp.0[..take]);
            done += take;
        }

        Ok(done)
    }

    fn write_at(&self, offset: usize, buf: &[u8]) -> DevResult<usize> {
        const BS: usize = 512;
        let mut temp = SectorBuf([0u8; 512]);
        let mut done = 0usize;

        // Partial leading sector: read-modify-write.
        let head_off = offset % BS;
        if head_off != 0 && done < buf.len() {
            let take = min(buf.len(), BS - head_off);
            let block_id = offset / BS;
            self.read_sectors(block_id, &mut temp.0)
                .map_err(|_| DevError)?;
            temp.0[head_off..head_off + take].copy_from_slice(&buf[..take]);
            self.write_sectors(block_id, &temp.0)
                .map_err(|_| DevError)?;
            done += take;
        }

        // Whole-sector middle: a single multi-sector transfer.
        let mid = ((buf.len() - done) / BS) * BS;
        if mid > 0 {
            let block_id = (offset + done) / BS;
            self.write_sectors(block_id, &buf[done..done + mid])
                .map_err(|e| {
                    warn!(
                        "blockdev: write_block(block_id={}, {} sectors) failed: {:?} \
                         (byte_off={:#x}, block_count={})",
                        block_id,
                        mid / BS,
                        e,
                        offset + done,
                        self.block.block_count(),
                    );
                    DevError
                })?;
            done += mid;
        }

        // Partial trailing sector: read-modify-write.
        if done < buf.len() {
            let take = buf.len() - done;
            let block_id = (offset + done) / BS;
            self.read_sectors(block_id, &mut temp.0)
                .map_err(|_| DevError)?;
            temp.0[..take].copy_from_slice(&buf[done..]);
            self.write_sectors(block_id, &temp.0)
                .map_err(|_| DevError)?;
            done += take;
        }

        Ok(done)
    }

    fn sync(&self) -> DevResult<()> {
        self.block.flush().map_err(|_| DevError)
    }
}

/// Byte-oriented device over a regular file inode (loop-less loop mounts).
pub struct FileByteDevice {
    inode: Arc<dyn INode>,
    len: usize,
}

impl FileByteDevice {
    pub fn new(inode: Arc<dyn INode>) -> VfsResult<Self> {
        Ok(Self {
            len: inode.metadata()?.size,
            inode,
        })
    }
}

impl Device for FileByteDevice {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> DevResult<usize> {
        if offset >= self.len {
            return Ok(0);
        }
        let take = min(buf.len(), self.len - offset);
        self.inode
            .read_at(offset, &mut buf[..take])
            .map_err(|_| DevError)
    }

    fn write_at(&self, offset: usize, buf: &[u8]) -> DevResult<usize> {
        if offset >= self.len {
            return Ok(0);
        }
        let take = min(buf.len(), self.len - offset);
        self.inode
            .write_at(offset, &buf[..take])
            .map_err(|_| DevError)
    }

    fn sync(&self) -> DevResult<()> {
        self.inode.sync_all().map_err(|_| DevError)
    }
}

/// Per-device buffer-cache budget. Entries are allocated lazily as sectors are
/// touched, so a freshly-mounted device uses nothing and grows up to this cap.
/// 8 MiB is generous enough to keep the hot working set (inode table, block
/// group descriptors, directory blocks, recently-read file data) resident while
/// staying well under the per-mount budget the exec/VMO cache already spends.
///
/// The figure above is what this cap was written for; the constant said 64 MiB
/// from the day it was born, and nothing ever measured that. It is a cap on
/// allocation *count* as much as on bytes: at 64 MiB of 512-byte lines that was
/// 131072 separate heap blocks plus some 24000 map nodes, and on a machine with
/// the heap over half full those blocks were the single largest size class in
/// the kernel's heap-pressure report. Lines are whole pages now (see
/// [`PAGE_SECTORS`]), so the same 8 MiB is 2048 blocks rather than 16384.
const CACHE_CAPACITY_SECTORS: usize = 8 * 1024 * 1024 / SECTOR;

/// Sectors per cache line: one 4 KiB page.
///
/// The cache used to keep one line per 512-byte sector, and its bookkeeping —
/// not the disk — became the ceiling. Every resident sector cost a `BTreeMap`
/// lookup to prove it was there, another to copy it out and two more to move
/// it in the LRU index, so a 4 KiB hit was 32 tree operations and a 1 MiB
/// read-ahead window was over 12000 of them, every one under the cache lock.
/// Measured on the host against an in-memory disk, that capped the layer at
/// about 690 MB/s cold and 1.7 GB/s warm — below what an NVMe drive delivers
/// on its own. Filesystems ask in 4 KiB pages (ext2/FAT clusters, btrfs nodes,
/// demand paging) and read-ahead brings whole pages in, so grouping eight
/// sectors under one line divides all of that by eight while a per-sector
/// valid mask keeps the sector-exact coherence rules below unchanged.
const PAGE_SECTORS: usize = 8;
const PAGE_BYTES: usize = PAGE_SECTORS * SECTOR;

/// Forward read-ahead window. On a cache miss for a request smaller than this,
/// the backing device is read this far past the request in one command and the
/// extra sectors are cached. Sequential access — the dominant pattern during
/// boot (init/service files) and demand-paging of executables/libraries —
/// then hits the cache instead of issuing one synchronous device command per
/// piece, which is the dominant cost on high-latency media (USB/SATA, polled
/// AHCI). Sized to roughly one AHCI command so the prefetch is ~free latency-wise.
const READAHEAD_BYTES: usize = 1024 * 1024;

/// One cached page plus its LRU timestamp.
struct CacheLine {
    data: Box<[u8; PAGE_BYTES]>,
    /// Bit `i` set: sector `i` of this page is resident and matches the disk.
    /// The bytes of a sector whose bit is clear are meaningless (left over
    /// from a recycled line) and are never read.
    valid: u8,
    /// Monotonic tick of the last access; the smallest tick is the LRU victim.
    tick: u64,
}

/// Fallible `Box::new([0u8; PAGE_BYTES])`. The first fill of a cold cache (and
/// every fill when the recycle path has nothing to reuse) used to panic the
/// kernel under heap pressure mid multi-GB write.
fn try_page_box() -> Option<Box<[u8; PAGE_BYTES]>> {
    use core::alloc::Layout;
    let layout = Layout::new::<[u8; PAGE_BYTES]>();
    // SAFETY: layout is for one page; null means OOM.
    let raw = unsafe { alloc::alloc::alloc_zeroed(layout) };
    if raw.is_null() {
        return None;
    }
    // SAFETY: raw is a zeroed allocation of exactly `[u8; PAGE_BYTES]`.
    Some(unsafe { Box::from_raw(raw as *mut [u8; PAGE_BYTES]) })
}

/// Page holding `sector`, and the sector's bit within that page's mask.
#[inline]
fn page_of(sector: u64) -> (u64, u8) {
    (
        sector / PAGE_SECTORS as u64,
        1u8 << (sector % PAGE_SECTORS as u64),
    )
}

/// Mask of the sectors of `page` that the byte span `[start, end)` touches.
/// The span must overlap the page.
#[inline]
fn span_mask(page: u64, start: usize, end: usize) -> u8 {
    let base = page as usize * PAGE_BYTES;
    let lo = (max(start, base) - base) / SECTOR;
    let hi = (min(end, base + PAGE_BYTES) - 1 - base) / SECTOR;
    run_mask(lo, hi - lo + 1)
}

/// Mask of `n` consecutive sectors starting at sector `first` of a page.
#[inline]
fn run_mask(first: usize, n: usize) -> u8 {
    debug_assert!(n >= 1 && first + n <= PAGE_SECTORS);
    ((((1u16 << n) - 1) << first) & 0xFF) as u8
}

/// A write-through, page-granular LRU buffer cache with sector-exact validity.
///
/// Every on-disk filesystem in the kernel (ext2 via `Synced`/editor, btrfs via
/// the device adapter) funnels *all* of its reads and writes through a single
/// `Arc<dyn Device>`. Without a cache each `read_at` reaches the AHCI/virtio
/// driver, so a workload re-reads the same inode-table sector on every `stat`,
/// re-scans directory blocks on every path lookup, and re-fetches file data on
/// every re-open. This decorator keeps recently-touched sectors in RAM:
///
/// * **Reads** are served from the cache when every sector of the request is
///   resident (the common case for hot metadata and re-read data); otherwise a
///   single backing read of the sector-aligned span fills both the caller's
///   buffer and the cache.
/// * **Writes** go straight through to the backing device first (so a crash can
///   never lose acknowledged data) and then update the cache so a subsequent
///   read never observes a stale sector.
///
/// Correctness rests on one invariant: a sector whose valid bit is set always
/// holds exactly what is on disk. Write-through plus the post-write update below
/// maintains it. This assumes the wrapped device is reached *only* through this
/// cache (the normal one-`CachedDevice`-per-mount case); it is not a coherent
/// cache across two independent handles to the same disk.
///
/// Lines, eviction and LRU order are per page; residency is per sector. A page
/// leaves the cache when it is the LRU victim or when its last valid sector is
/// invalidated.
struct BlockCache {
    /// Resident pages keyed by page index (`sector / PAGE_SECTORS`).
    lines: BTreeMap<u64, CacheLine>,
    /// LRU index: tick -> page index. The first entry is the eviction victim.
    lru: BTreeMap<u64, u64>,
    /// Monotonic access counter feeding `CacheLine::tick`.
    clock: u64,
    /// Budget in sectors, as configured. Only `max_pages` governs eviction;
    /// this is kept so tests can ask what budget a mount was given.
    #[cfg(test)]
    capacity: usize,
    /// Maximum number of resident pages: the sector budget rounded up to whole
    /// pages, and never zero.
    max_pages: usize,
}

impl BlockCache {
    fn new(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        Self {
            lines: BTreeMap::new(),
            lru: BTreeMap::new(),
            clock: 1,
            #[cfg(test)]
            capacity,
            max_pages: capacity.div_ceil(PAGE_SECTORS),
        }
    }

    #[cfg(test)]
    fn contains(&self, sector: u64) -> bool {
        let (page, bit) = page_of(sector);
        self.lines.get(&page).is_some_and(|l| l.valid & bit != 0)
    }

    /// Hand out the next monotonic access tick. Kept tiny and borrow-free so
    /// callers can take it *before* borrowing `lines`, never holding a `lines`
    /// borrow across the `lru` bookkeeping below.
    fn next_tick(&mut self) -> u64 {
        let t = self.clock;
        self.clock = self.clock.wrapping_add(1);
        t
    }

    /// Copy `dst.len()` bytes starting at `off` within `sector` out of the
    /// cache, marking its page most-recently-used. Returns `false` on a miss.
    #[cfg(test)]
    fn read_into(&mut self, sector: u64, off: usize, dst: &mut [u8]) -> bool {
        debug_assert!(off + dst.len() <= SECTOR);
        let start = sector as usize * SECTOR + off;
        self.read_span(start, dst)
    }

    /// Copy the byte span `[start, start + dst.len())` out of the cache if
    /// every sector it touches is resident, marking each page it touches
    /// most-recently-used once. Returns `false`, having copied nothing that
    /// matters and left the LRU order alone, on a miss.
    fn read_span(&mut self, start: usize, dst: &mut [u8]) -> bool {
        if dst.is_empty() {
            return true;
        }
        let end = start + dst.len();
        let first = (start / PAGE_BYTES) as u64;
        let last = ((end - 1) / PAGE_BYTES) as u64;

        // Residency first, in one walk over the range rather than a lookup
        // per page, so a miss leaves the LRU order exactly as it was.
        let mut expect = first;
        for (&page, line) in self.lines.range(first..=last) {
            let need = span_mask(page, start, end);
            if page != expect || line.valid & need != need {
                return false;
            }
            expect += 1;
        }
        if expect != last + 1 {
            return false;
        }

        let mut tick = self.clock;
        let lru = &mut self.lru;
        for (&page, line) in self.lines.range_mut(first..=last) {
            let base = page as usize * PAGE_BYTES;
            let lo = max(start, base);
            let hi = min(end, base + PAGE_BYTES);
            dst[lo - start..hi - start].copy_from_slice(&line.data[lo - base..hi - base]);
            let old = core::mem::replace(&mut line.tick, tick);
            lru.remove(&old);
            lru.insert(tick, page);
            tick = tick.wrapping_add(1);
        }
        self.clock = tick;
        true
    }

    /// Insert or replace a full sector. `data` must be exactly one sector.
    fn insert(&mut self, sector: u64, data: &[u8]) {
        debug_assert_eq!(data.len(), SECTOR);
        self.insert_run(sector, data);
    }

    /// Insert or replace `data.len() / SECTOR` consecutive whole sectors
    /// starting at `sector`, one page at a time.
    fn insert_run(&mut self, sector: u64, data: &[u8]) {
        debug_assert!(data.len().is_multiple_of(SECTOR));
        let mut sector = sector;
        let mut off = 0;
        while off < data.len() {
            let in_page = (sector % PAGE_SECTORS as u64) as usize;
            let n = min(PAGE_SECTORS - in_page, (data.len() - off) / SECTOR);
            let bytes = n * SECTOR;
            self.fill_page(
                sector / PAGE_SECTORS as u64,
                in_page,
                &data[off..off + bytes],
            );
            off += bytes;
            sector += n as u64;
        }
    }

    /// Store `src` (whole sectors) at sector `first` of `page`, creating the
    /// page — and evicting the LRU victim if at capacity — when it is not
    /// resident.
    ///
    /// When at capacity the victim's `Box` is reused for the newcomer: a
    /// streaming multi-GB write (Ollama model download, `apk` extracting
    /// libLLVM) otherwise does `drop`+`Box::new` once per line — millions of
    /// heap churn events that left the buddy freelist unable to satisfy even a
    /// 16-byte `epoll` subscription and panicking the kernel.
    fn fill_page(&mut self, page: u64, first: usize, src: &[u8]) {
        let bits = run_mask(first, src.len() / SECTOR);
        let at = first * SECTOR;
        let new_tick = self.next_tick();
        // Update in place if the page is already resident.
        if let Some(line) = self.lines.get_mut(&page) {
            line.data[at..at + src.len()].copy_from_slice(src);
            line.valid |= bits;
            let old = core::mem::replace(&mut line.tick, new_tick);
            self.lru.remove(&old);
            self.lru.insert(new_tick, page);
            return;
        }
        // Fresh page: evict the least-recently-used until under capacity,
        // keeping one victim buffer to refill instead of allocating again.
        let mut recycled: Option<Box<[u8; PAGE_BYTES]>> = None;
        while self.lines.len() >= self.max_pages {
            let Some((_, victim)) = self.lru.pop_first() else {
                break;
            };
            if let Some(line) = self.lines.remove(&victim) {
                recycled = Some(line.data);
            }
        }
        let mut data = match recycled {
            Some(b) => b,
            None => match try_page_box() {
                Some(b) => b,
                // Heap full: skip the cache line. Write-through already put
                // the bytes on disk; the next read fetches them. Better than
                // `alloc_error` mid-model-download (the Ollama OOM class).
                None => return,
            },
        };
        data[at..at + src.len()].copy_from_slice(src);
        self.lines.insert(
            page,
            CacheLine {
                data,
                valid: bits,
                tick: new_tick,
            },
        );
        self.lru.insert(new_tick, page);
    }

    /// Forget a sector whose on-disk contents are no longer known, so the next
    /// read fetches it from the device instead of trusting a copy that may not
    /// match the disk.
    #[cfg(test)]
    fn invalidate(&mut self, sector: u64) {
        self.invalidate_span(sector, sector);
    }

    /// Forget sectors `first..=last`. A page left with no valid sector is
    /// dropped from both indexes together: an `lru` key left behind names a
    /// page that is no longer resident, so it costs the eviction loop a wasted
    /// round for as long as it sits there, and the two maps stop agreeing on
    /// how much is cached.
    fn invalidate_span(&mut self, first: u64, last: u64) {
        let p_first = first / PAGE_SECTORS as u64;
        let p_last = last / PAGE_SECTORS as u64;
        let start = first as usize * SECTOR;
        let end = (last as usize + 1) * SECTOR;
        let mut emptied: Option<alloc::vec::Vec<u64>> = None;
        for (&page, line) in self.lines.range_mut(p_first..=p_last) {
            line.valid &= !span_mask(page, start, end);
            if line.valid == 0 {
                self.lru.remove(&line.tick);
                emptied.get_or_insert_with(alloc::vec::Vec::new).push(page);
            }
        }
        for page in emptied.into_iter().flatten() {
            self.lines.remove(&page);
        }
    }

    /// Patch `src` into a *resident* sector at byte offset `off`. No-op if the
    /// sector is not cached: write-through already put the bytes on disk, so the
    /// next read will fetch them fresh.
    fn patch(&mut self, sector: u64, off: usize, src: &[u8]) {
        let (page, bit) = page_of(sector);
        if let Some(line) = self.lines.get_mut(&page) {
            if line.valid & bit != 0 {
                let at = (sector % PAGE_SECTORS as u64) as usize * SECTOR + off;
                line.data[at..at + src.len()].copy_from_slice(src);
            }
        }
    }
}

/// A [`Device`] decorator adding the [`BlockCache`] above to any backing device.
pub struct CachedDevice {
    inner: Arc<dyn Device>,
    /// Waits by giving the CPU away ([`super::yielding`]): a holder may be
    /// waiting for the device, which may be a disk served from userspace.
    cache: YieldingMutex<BlockCache>,
    /// One past the last addressable byte, rounded up to a sector. Read-ahead is
    /// clamped to this so a prefetch never runs off the end of the device.
    dev_end: usize,
    /// Independent sequential-read streams, for read-ahead detection. One
    /// shared "last read end" is not enough: btrfs interleaves a
    /// btree-node metadata read between consecutive file-data reads, so a single
    /// flag ping-pongs between the data offset and the far-away metadata offset
    /// and the byte-exact continuation test never holds during streaming —
    /// read-ahead simply never fires, which is why sequential btrfs read sat at
    /// ~10 MB/s while raw device read does 108. With per-stream state the data
    /// stream survives the metadata detour (it lives in its own slot), so a
    /// pure streaming read is recognised and collapses into one big command per
    /// window, while a random walk still matches no stream and prefetches
    /// nothing (preserving the random-4K win). Behind a `Mutex` because the
    /// critical section is a single hashed lookup and btrfs already serialises
    /// device I/O behind its own lock; never held across the backing read.
    streams: Mutex<StreamTable>,
    /// Whether a short write keeps a copy of what it wrote. Not under a
    /// cache of its own that keeps them already (EclipseFS's
    /// `BufferCache`): there the copy was a twentieth of a 4 KiB rewrite,
    /// and the block it held was never read from here.
    keeps_writes: bool,
}

/// Read-ahead stream tracker: a direct-mapped table of in-flight sequential
/// streams, keyed by the device offset each one will read next.
///
/// This was a small ring scanned linearly, and it had a capacity cliff. Once
/// more sequential readers interleaved than there were slots, LRU eviction
/// meant every slot was replaced before its own stream came back, no stream
/// ever reached `CONF_THRESH`, read-ahead stopped firing **entirely**, and
/// every 4 KiB request became its own device command. On the polled AHCI/NVMe
/// drivers that is a synchronous round trip with interrupts disabled and one
/// command in flight, so the cliff is the difference between a fast boot and
/// an unusable one.
///
/// Measured against N interleaved 1 MiB streams of 4 KiB reads
/// (`concurrent_demand_paging_stays_batched`), device commands per 1000 pages
/// with the 8-slot ring were 7, 7, 7 for 1/4/8 streams and then **1000** for
/// 12 — a 128x jump for one extra reader. That is not a corner case: demand
/// paging `libxul.so` and dozens of shared objects across a browser's parent,
/// GPU, socket and content processes is dozens of streams at once, plus
/// btrfs's own metadata stream. It is also invisible under QEMU, whose root is
/// a RAM-backed image that issues no device commands at all.
///
/// Raising the slot count only moves the cliff, so the lookup is keyed instead
/// of scanned: a stream is stored at `idx(last_end)` and looked up at
/// `idx(aligned_start)`, which collide exactly when `last_end == aligned_start`
/// — the same byte-exact continuation test as before, now in O(1). A collision
/// costs one stream its slot (it restarts unproven), never correctness. With
/// [`StreamTable::SLOTS`] entries the table holds far more concurrent streams
/// than any plausible workload, at 32 bytes each.
///
/// Random access is unaffected by design: an isolated read continues nothing,
/// so it matches no entry, stays at confidence 0 and prefetches nothing. That
/// gate is what keeps a 1 MiB window from evicting the metadata the next
/// random op needs, and it is untouched here.
struct StreamTable {
    slots: [Stream; Self::SLOTS],
}

#[derive(Clone, Copy)]
struct Stream {
    valid: bool,
    /// Device offset one past this stream's most recent backing read. This is
    /// also the key: the entry lives at `idx(last_end)`.
    last_end: usize,
    /// Exact-continuation count; prefetch only once a stream has proven itself
    /// (see `CONF_THRESH`), so a brand-new stream — including every isolated
    /// random read — never triggers the window that would thrash the cache.
    confidence: u32,
}

/// What `plan` decided, and what `commit` needs to record the stream at the
/// offset the backing read actually reached.
struct Plan {
    read_end: usize,
    confidence: u32,
}

impl StreamTable {
    /// 1024 entries, 32 bytes each = 32 KiB per mount. Sized to be far beyond
    /// any realistic concurrent-stream count rather than to be tight: the
    /// whole point is that exceeding it is a cliff, and the table is only
    /// consulted on a cache MISS.
    const SLOTS: usize = 1024;
    /// Two continuations, not one. The ring this replaced kept so few streams
    /// that an entry was almost always evicted before an unrelated read could
    /// happen to start exactly where it ended, so one continuation was proof
    /// enough. A table that remembers a thousand streams for a long time makes
    /// that coincidence common: over a random 4 KiB walk, accidental
    /// `last_end == aligned_start` matches fired 1 MiB windows and dragged in
    /// 13x the bytes, evicting the working set
    /// (`random_4k_walk_does_not_prefetch` pins this). Two consecutive
    /// continuations cost a real sequential reader one extra 4 KiB command
    /// before its first window and make the coincidence vanish.
    const CONF_THRESH: u32 = 2;

    fn new() -> Self {
        StreamTable {
            slots: [Stream {
                valid: false,
                last_end: 0,
                confidence: 0,
            }; Self::SLOTS],
        }
    }

    /// Bucket for a device offset. Offsets are sector-aligned, so the low 9
    /// bits carry no information; mix the rest so that streams walking the
    /// device in step (several processes reading several files laid out near
    /// each other) do not pile into one bucket.
    #[inline]
    fn idx(offset: usize) -> usize {
        let h = (offset as u64 / SECTOR as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        ((h >> 32) as usize) % Self::SLOTS
    }

    /// Decide the read span for a request whose sector-aligned bounds are
    /// `[aligned_start, aligned_end)`. `read_end` is `aligned_end` for
    /// non-prefetch, or extended by `window` for a proven sequential stream.
    fn plan(
        &mut self,
        aligned_start: usize,
        aligned_end: usize,
        buf_len: usize,
        window: usize,
        dev_end: usize,
    ) -> Plan {
        let i = Self::idx(aligned_start);
        let slot = &mut self.slots[i];
        if slot.valid && slot.last_end == aligned_start {
            let confidence = slot.confidence.saturating_add(1);
            // The entry is about to move to a new key (`commit` re-inserts it
            // at `idx(actual_end)`), so vacate it here rather than leaving a
            // stale duplicate behind.
            slot.valid = false;
            let read_end = if buf_len < window && confidence >= Self::CONF_THRESH {
                (aligned_end + window).min(dev_end).max(aligned_end)
            } else {
                aligned_end
            };
            Plan {
                read_end,
                confidence,
            }
        } else {
            // Nothing continues here: this is a fresh, unproven stream (which
            // is also what every isolated random read looks like). Prefetch
            // nothing; `commit` will record where it ended.
            Plan {
                read_end: aligned_end,
                confidence: 0,
            }
        }
    }

    /// Record the stream at the offset the backing read actually reached. The
    /// plan's `read_end` is only a prediction — a read at end-of-device comes
    /// back short — and the key must be where the *next* read will start.
    fn commit(&mut self, plan: &Plan, actual_end: usize) {
        self.slots[Self::idx(actual_end)] = Stream {
            valid: true,
            last_end: actual_end,
            confidence: plan.confidence,
        };
    }
}

impl CachedDevice {
    pub fn new(inner: Arc<dyn Device>, size_bytes: usize) -> Self {
        Self::with_capacity(inner, size_bytes, CACHE_CAPACITY_SECTORS)
    }

    fn with_capacity(inner: Arc<dyn Device>, size_bytes: usize, capacity_sectors: usize) -> Self {
        let dev_end = size_bytes.div_ceil(SECTOR) * SECTOR;
        // Never budget for more sectors than the device can ever hold. A small
        // backing store -- an EFI partition, a loopback image -- would otherwise
        // carry the same ceiling as a multi-terabyte disk, and every mount pays
        // this budget separately. The cache grows lazily, so this changes
        // nothing for a device larger than the cap; it only stops a tiny one
        // from reserving a ceiling it can never reach.
        let capacity = capacity_sectors.min(dev_end / SECTOR);
        Self {
            inner,
            cache: YieldingMutex::new(BlockCache::new(capacity)),
            dev_end,
            streams: Mutex::new(StreamTable::new()),
            keeps_writes: true,
        }
    }

    /// The same, but a write forgets what it covered instead of keeping a
    /// copy (see `keeps_writes`).
    pub fn forgetting_writes(mut self) -> Self {
        self.keeps_writes = false;
        self
    }

    /// Fill the cache from a sector-aligned buffer that was just read from the
    /// backing device. Only fully-read sectors (`valid_len` may be short at
    /// end-of-device) are inserted.
    fn populate(&self, first_sector: u64, data: &[u8], valid_len: usize) {
        let whole = min(valid_len, data.len()) / SECTOR * SECTOR;
        if whole > 0 {
            self.cache.lock().insert_run(first_sector, &data[..whole]);
        }
    }
}

impl Device for CachedDevice {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> DevResult<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let end = offset + buf.len();
        let first = (offset / SECTOR) as u64;
        let last = ((end - 1) / SECTOR) as u64;

        // Fast path: every sector is resident -> serve entirely from RAM with no
        // device I/O. This is what turns repeated stat/lookup/re-read traffic
        // into pure memory copies.
        if self.cache.lock().read_span(offset, buf) {
            return Ok(buf.len());
        }
        // Lock released before touching the (slow) backing device.

        let aligned_start = (first as usize) * SECTOR;
        let aligned_end = (last as usize + 1) * SECTOR;

        // Read-ahead, but ONLY when this request continues where the last one
        // ended. Sequential streams (boot files, demand-paged libraries, a
        // large file read straight through) then collapse into one big command
        // per window; random access (a btree walk, scattered 4 KiB reads)
        // fetches just what it asked for and leaves the cache full of the
        // metadata it will re-touch, instead of a window's worth of neighbours
        // it never will. Applying the window unconditionally was measured to
        // barely move random 4 KiB reads (a 1 MiB prefetch per 4 KiB op evicts
        // the very metadata the next op needs) while helping sequential; gating
        // it on sequentiality keeps the sequential win and stops the random
        // thrash.
        // Read-ahead only for a PROVEN sequential stream (byte-exact
        // continuation, tracked per-stream so btrfs's interleaved metadata reads
        // do not break the data stream's continuity — see `StreamTable`). A
        // random walk matches no stream and prefetches nothing, preserving the
        // random-4K win; a streaming read matches its stream and extends by the
        // window, collapsing hundreds of 4 KiB reads into one command.
        let plan = {
            let mut streams = self.streams.lock();
            streams.plan(
                aligned_start,
                aligned_end,
                buf.len(),
                READAHEAD_BYTES,
                self.dev_end,
            )
        };
        let read_len = plan.read_end - aligned_start;

        // No read-ahead and already sector-aligned: read straight into the
        // caller's buffer and cache from it — no temporary allocation.
        if plan.read_end == aligned_end && offset == aligned_start && buf.len() == read_len {
            let n = self.inner.read_at(aligned_start, buf)?;
            self.populate(first, buf, n);
            self.streams.lock().commit(&plan, aligned_start + n);
            return Ok(n);
        }

        // Otherwise read the (possibly read-ahead-extended) span once, cache
        // whole sectors, then return just the requested slice.
        let mut tmp = vec![0u8; read_len];
        let n = self.inner.read_at(aligned_start, &mut tmp)?;
        self.populate(first, &tmp, n);
        self.streams.lock().commit(&plan, aligned_start + n);
        let skip = offset - aligned_start;
        let avail = n.saturating_sub(skip);
        let copy = min(buf.len(), avail);
        buf[..copy].copy_from_slice(&tmp[skip..skip + copy]);
        Ok(copy)
    }

    fn write_at(&self, offset: usize, buf: &[u8]) -> DevResult<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        // The sectors this request spans; used below to drop cached copies whose
        // on-disk contents the write left unknown.
        let req_first = (offset / SECTOR) as u64;
        let req_last = ((offset + buf.len() - 1) / SECTOR) as u64;

        // Write-through first: the disk is authoritative and acknowledged bytes
        // survive a crash regardless of cache state.
        let n = match self.inner.write_at(offset, buf) {
            Ok(n) => n,
            Err(e) => {
                // A failed write is NOT a write that did not happen. The layer
                // below writes sector by sector (and read-modify-writes the
                // partial head and tail), so an error on any one of them leaves
                // the earlier ones on disk. Keeping the old copies cached would
                // break the one invariant this cache rests on — a resident
                // sector holds exactly what is on disk — and every later read
                // would be served the pre-write bytes from RAM, silently, with
                // the filesystem above having already been told the write
                // failed. Forget the whole span instead: the next read pays one
                // device command and sees the truth.
                self.cache.lock().invalidate_span(req_first, req_last);
                return Err(e);
            }
        };
        if n == 0 {
            return Ok(0);
        }
        // Then reconcile the cache with exactly the bytes that landed on disk.
        let end = offset + n;
        let first = offset / SECTOR;
        let last = (end - 1) / SECTOR;
        let mut cache = self.cache.lock();
        // A streaming write (model download, package extract) spans many
        // sectors once and is almost never re-read from this cache: stuffing
        // every sector in would only thrash the LRU. Invalidate the span so
        // a later reader fetches from disk; metadata writes stay small and
        // still update in place below.
        const STREAMING_WRITE: usize = 64 * 1024;
        if n >= STREAMING_WRITE || !self.keeps_writes {
            cache.invalidate_span(first as u64, last as u64);
        } else {
            for sector in first..=last {
                let s_start = sector * SECTOR;
                let s_end = s_start + SECTOR;
                let cov_start = max(s_start, offset);
                let cov_end = min(s_end, end);
                if cov_start == s_start && cov_end == s_end {
                    // Whole sector overwritten: store the authoritative copy.
                    cache.insert(sector as u64, &buf[cov_start - offset..cov_end - offset]);
                } else {
                    // Partial sector: patch a resident copy so it cannot go stale;
                    // if absent, leave it out (disk already has the new bytes).
                    cache.patch(
                        sector as u64,
                        cov_start - s_start,
                        &buf[cov_start - offset..cov_end - offset],
                    );
                }
            }
        }
        // A short write is the same story on a smaller scale: the bytes past `n`
        // were not acknowledged, yet the sectors holding them may have been
        // touched (the tail sector is read-modify-written before the error
        // surfaces). Anything the reconciliation above did not account for is
        // therefore of unknown content and must not stay cached.
        if n < buf.len() {
            cache.invalidate_span((end / SECTOR) as u64, req_last);
        }
        Ok(n)
    }

    fn sync(&self) -> DevResult<()> {
        // Write-through keeps the cache clean, so flushing the backing device is
        // sufficient.
        self.inner.sync()
    }

    /// Write-through: nothing kept here is newer than the device, so it can
    /// go. Someone else may have written the device since (a `mkfs`).
    fn forget(&self, offset: usize, len: usize) {
        if len == 0 {
            return;
        }
        let first = (offset / SECTOR) as u64;
        let last = ((offset + len - 1) / SECTOR) as u64;
        self.cache.lock().invalidate_span(first, last);
    }
}

/// Size in bytes of a mount's backing store.
pub fn backend_size(backend: &MountBackend) -> VfsResult<u64> {
    match backend {
        MountBackend::Block(block) => Ok(block.block_count() as u64 * SECTOR as u64),
        MountBackend::File(file) => Ok(file.metadata()?.size as u64),
    }
}

/// The largest transfer the mount's disk wants in one request, if it says
/// ([`BlockScheme::max_transfer`]): a file has no say.
pub fn backend_max_transfer(backend: &MountBackend) -> Option<usize> {
    match backend {
        MountBackend::Block(block) => block.max_transfer(),
        MountBackend::File(_) => None,
    }
}

/// [`device_from_backend`] for a filesystem that keeps what it writes in a
/// cache of its own: the block cache under it forgets what it writes
/// ([`CachedDevice::forgetting_writes`]) and keeps what it reads.
pub fn device_under_own_cache(backend: &MountBackend) -> VfsResult<Arc<dyn Device>> {
    let (raw, size_bytes) = raw_device(backend)?;
    Ok(Arc::new(
        CachedDevice::new(raw, size_bytes).forgetting_writes(),
    ))
}

/// The backend as bytes, with no cache, and its size.
fn raw_device(backend: &MountBackend) -> VfsResult<(Arc<dyn Device>, usize)> {
    Ok(match backend {
        MountBackend::Block(block) => (
            Arc::new(BlockByteDevice::new(block.clone())) as Arc<dyn Device>,
            block.block_count() * 512,
        ),
        MountBackend::File(file) => {
            let dev = FileByteDevice::new(file.clone())?;
            let size = dev.len;
            (Arc::new(dev) as Arc<dyn Device>, size)
        }
    })
}

pub fn device_from_backend(backend: &MountBackend) -> VfsResult<Arc<dyn Device>> {
    let (raw, size_bytes) = raw_device(backend)?;
    // Wrap every mount's backing device in the buffer cache. ext2 and btrfs both
    // reach disk exclusively through this handle, so the cache accelerates all
    // of their metadata and data traffic transparently, and read-ahead collapses
    // sequential boot/exec reads into far fewer (synchronous) device commands.
    Ok(Arc::new(CachedDevice::new(raw, size_bytes)))
}

#[cfg(test)]
mod block_byte_tests {
    //! Host tests for the byte<->sector translation in `BlockByteDevice` — the
    //! kernel layer that sits between btrfs and the AHCI driver. btrfs is
    //! exonerated by the `btrfs` crate's own suites; this exercises the layer
    //! below it (partial-sector read-modify-write, multi-sector bulk, and
    //! end-of-device bounds) against an in-memory reference so a translation bug
    //! is caught on the host instead of only on hardware.
    use super::*;
    use alloc::sync::Arc;
    use alloc::vec;
    use alloc::vec::Vec;
    use core::sync::atomic::{AtomicUsize, Ordering};
    use rcore_fs::dev::Device;
    use zcore_drivers::scheme::{BlockScheme, Scheme};
    use zcore_drivers::{DeviceError, DeviceResult};

    /// In-memory 512-byte-sector block device. Records every `write_block`
    /// length so the test can also assert how the byte layer chunked the I/O,
    /// and counts sectors fetched via `read_block` so cache tests can prove a
    /// repeat read touched the device zero times.
    struct MockBlock {
        sectors: Mutex<Vec<u8>>,
        nsec: usize,
        sectors_read: AtomicUsize,
        commands: AtomicUsize,
    }
    impl MockBlock {
        fn new(nsec: usize) -> Arc<Self> {
            Arc::new(Self {
                sectors: Mutex::new(vec![0u8; nsec * 512]),
                nsec,
                sectors_read: AtomicUsize::new(0),
                commands: AtomicUsize::new(0),
            })
        }
        /// Total sectors transferred out of the device via `read_block`.
        fn sectors_read(&self) -> usize {
            self.sectors_read.load(Ordering::Relaxed)
        }
        /// Read commands issued to the device. On the polled AHCI/NVMe drivers
        /// each one is a synchronous round trip with interrupts disabled and
        /// only one command in flight, so this — not the byte count — is what
        /// a demand-paging workload actually pays for.
        fn commands(&self) -> usize {
            self.commands.load(Ordering::Relaxed)
        }
    }
    impl Scheme for MockBlock {
        fn name(&self) -> &str {
            "mockblock"
        }
    }
    impl BlockScheme for MockBlock {
        fn read_block(&self, block_id: usize, buf: &mut [u8]) -> DeviceResult {
            if buf.is_empty() || buf.len() % 512 != 0 {
                return Err(DeviceError::InvalidParam);
            }
            let start = block_id * 512;
            let d = self.sectors.lock();
            if start + buf.len() > d.len() {
                return Err(DeviceError::InvalidParam);
            }
            buf.copy_from_slice(&d[start..start + buf.len()]);
            self.sectors_read
                .fetch_add(buf.len() / 512, Ordering::Relaxed);
            self.commands.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
        fn write_block(&self, block_id: usize, buf: &[u8]) -> DeviceResult {
            if buf.is_empty() || buf.len() % 512 != 0 {
                return Err(DeviceError::InvalidParam);
            }
            let start = block_id * 512;
            let mut d = self.sectors.lock();
            if start + buf.len() > d.len() {
                return Err(DeviceError::InvalidParam);
            }
            d[start..start + buf.len()].copy_from_slice(buf);
            Ok(())
        }
        fn flush(&self) -> DeviceResult {
            Ok(())
        }
        fn block_count(&self) -> usize {
            self.nsec
        }
    }

    fn pat(i: usize) -> u8 {
        (i.wrapping_mul(2654435761) >> 13) as u8
    }

    /// Write through the byte device at many aligned/unaligned offsets and
    /// sizes, mirror into a reference buffer, then read every byte back two ways
    /// and require an exact match. Catches off-by-one / partial-sector RMW bugs.
    #[test]
    fn byte_sector_roundtrip() {
        let nsec = 2048; // 1 MiB device
        let dev = MockBlock::new(nsec);
        let bbd = BlockByteDevice::new(dev.clone());
        let total = nsec * 512;
        let mut reference = vec![0u8; total];

        // (offset, len): aligned, unaligned head, unaligned tail, sub-sector,
        // multi-sector spanning, and right up to the last byte.
        let cases = [
            (0usize, 512usize),
            (1, 10),
            (511, 2),
            (500, 100),
            (0, 4096),
            (1234, 5000),
            (512 * 100 + 7, 9000),
            (total - 10, 10),
            (total - 513, 513),
            (777, 1),
        ];
        for (k, &(off, len)) in cases.iter().enumerate() {
            let payload: Vec<u8> = (0..len).map(|i| pat(off + i + k)).collect();
            let w = bbd.write_at(off, &payload).unwrap();
            assert_eq!(w, len, "short write off={off} len={len}");
            reference[off..off + len].copy_from_slice(&payload);
        }

        // Read back the whole device in one call.
        let mut got = vec![0u8; total];
        let mut p = 0;
        while p < total {
            let n = bbd.read_at(p, &mut got[p..]).unwrap();
            assert!(n > 0);
            p += n;
        }
        assert_eq!(got, reference, "full-device readback mismatch");

        // Read back in awkward unaligned slices too.
        for &(off, len) in &cases {
            let mut buf = vec![0u8; len];
            let mut q = 0;
            while q < len {
                let n = bbd.read_at(off + q, &mut buf[q..]).unwrap();
                assert!(n > 0);
                q += n;
            }
            assert_eq!(buf, &reference[off..off + len], "slice readback off={off}");
        }
    }

    /// A large contiguous write (bigger than any single AHCI command would do)
    /// must land correctly sector-for-sector.
    #[test]
    fn large_contiguous_write() {
        let nsec = 4096; // 2 MiB
        let dev = MockBlock::new(nsec);
        let bbd = BlockByteDevice::new(dev.clone());
        let len = 1_500_000usize; // ~1.4 MiB, spans hundreds of sectors
        let payload: Vec<u8> = (0..len).map(pat).collect();
        assert_eq!(bbd.write_at(2048, &payload).unwrap(), len);
        let mut got = vec![0u8; len];
        let mut p = 0;
        while p < len {
            p += bbd.read_at(2048 + p, &mut got[p..]).unwrap();
        }
        assert_eq!(got, payload);
    }

    // ---- CachedDevice (buffer cache) tests ----

    /// Build a buffer-cached device over a fresh `BlockByteDevice` on `dev`.
    fn cached(dev: Arc<MockBlock>, cap_sectors: usize) -> CachedDevice {
        let size = dev.block_count() * 512;
        CachedDevice::with_capacity(Arc::new(BlockByteDevice::new(dev)), size, cap_sectors)
    }

    /// What another writer put on the disk behind the cache (a `mkfs`
    /// through the device node) is read once the range is forgotten.
    #[test]
    fn forget_reads_what_someone_else_wrote() {
        let dev = MockBlock::new(64);
        let raw = BlockByteDevice::new(dev.clone());
        raw.write_at(0, &[1u8; 4096]).unwrap();
        let cache = cached(dev.clone(), 64);
        let mut b = [0u8; 4096];
        cache.read_at(0, &mut b).unwrap();
        raw.write_at(0, &[2u8; 4096]).unwrap();
        cache.read_at(0, &mut b).unwrap();
        assert_eq!(b[0], 1, "the cache keeps what it read");
        cache.forget(0, 4096);
        cache.read_at(0, &mut b).unwrap();
        assert!(b.iter().all(|&x| x == 2));
    }

    /// Read-ahead is gated on a PROVEN sequential stream (see `StreamTable`):
    /// the first cold read fetches exactly what was asked — an isolated random
    /// read must never trigger a window that would thrash the cache — and once
    /// byte-exact continuations prove the stream, the window fires and further
    /// sequential reads inside it never touch the device.
    ///
    /// (This test originally asserted a prefetch on the FIRST cold read, the
    /// pre-gating behavior; it predated the confidence gate and could not run
    /// in this environment until the hosted build of the stack was fixed.)
    #[test]
    fn cache_readahead_prefetches_sequential() {
        let dev = MockBlock::new(2048); // 1 MiB
        let raw = BlockByteDevice::new(dev.clone());
        let total = 2048 * 512;
        let data: Vec<u8> = (0..total).map(pat).collect();
        raw.write_at(0, &data).unwrap();

        let cache = cached(dev.clone(), 4096);
        // Cold, unproven stream: exactly the requested sector, no window.
        let mut b0 = [0u8; 512];
        cache.read_at(0, &mut b0).unwrap();
        assert_eq!(&b0[..], &data[0..512]);
        assert_eq!(
            dev.sectors_read(),
            1,
            "an unproven stream must not prefetch (isolated random reads would thrash)"
        );
        // Two byte-exact continuations: whichever of them crosses the
        // confidence threshold, a window has fired by the end of them.
        let mut b1 = [0u8; 512];
        cache.read_at(512, &mut b1).unwrap();
        assert_eq!(&b1[..], &data[512..1024]);
        let mut b2 = [0u8; 512];
        cache.read_at(1024, &mut b2).unwrap();
        assert_eq!(&b2[..], &data[1024..1536]);
        let after_seq = dev.sectors_read();
        assert!(
            after_seq > 3,
            "a proven sequential stream should have prefetched a window (got {} sectors)",
            after_seq
        );
        // Follow-up inside the prefetched window: served from cache only.
        let mut b3 = [0u8; 512];
        cache.read_at(1536, &mut b3).unwrap();
        assert_eq!(&b3[..], &data[1536..2048]);
        assert_eq!(
            dev.sectors_read(),
            after_seq,
            "a sequential read within the prefetch window must not touch the device"
        );
    }

    /// Several mapped files demand-paged at once — a desktop session start, or
    /// a browser bringing up its content processes — must stay batched. This
    /// is the regression test for `StreamTable`'s predecessor, a fixed ring
    /// whose LRU eviction collapsed completely one stream past its capacity:
    /// at 8 slots, 8 interleaved streams cost 7 device commands per 1000 pages
    /// and 12 streams cost 1000, one per 4 KiB page.
    #[test]
    fn concurrent_demand_paging_stays_batched() {
        let nsec = 64 * 1024; // 32 MiB
        for nstreams in [1usize, 8, 12, 64, 200] {
            let dev = MockBlock::new(nsec);
            let cache = cached(dev.clone(), nsec);
            // Give each stream a page-aligned span of its own and walk them
            // round-robin, one 4 KiB page at a time, as concurrent faulting
            // processes do.
            let span = ((nsec * 512) / nstreams) / 4096 * 4096;
            let pages = 64usize;
            let mut buf = [0u8; 4096];
            for p in 0..pages {
                for st in 0..nstreams {
                    cache.read_at(st * span + p * 4096, &mut buf).unwrap();
                }
            }
            let total_pages = pages * nstreams;
            let per_1000 = dev.commands() * 1000 / total_pages;
            assert!(
                per_1000 <= 100,
                "{nstreams} interleaved streams: {} commands for {total_pages} pages \
                 ({per_1000} per 1000) — read-ahead stopped firing",
                dev.commands(),
            );
        }
    }

    /// The counter-test: a random 4 KiB walk must still prefetch nothing, so a
    /// re-visited working set that fits in the cache is served entirely from
    /// RAM. An unconditional read-ahead floor (tried, and reverted) turned the
    /// second pass here from 0 device commands into one per page, because each
    /// 4 KiB read dragged in enough neighbours to evict the whole set.
    #[test]
    fn random_4k_walk_does_not_prefetch() {
        let nsec = 512 * 1024; // 256 MiB device
        let dev = MockBlock::new(nsec);
        let cache = cached(dev.clone(), 64 * 1024 * 1024 / 512);
        let mut buf = [0u8; 4096];
        let pages = nsec * 512 / 4096;
        let pick = |i: usize| ((i.wrapping_mul(2654435761) >> 7) % pages) * 4096;
        let ws = 4096usize; // 16 MiB working set, comfortably inside the cache
        for i in 0..ws {
            cache.read_at(pick(i), &mut buf).unwrap();
        }
        let cold = dev.commands();
        for i in 0..ws {
            cache.read_at(pick(i), &mut buf).unwrap();
        }
        assert_eq!(
            dev.commands(),
            cold,
            "a random working set that fits in the cache must survive its own \
             first pass; read-ahead evicted it"
        );
    }

    /// Once a span is resident, repeat reads must not touch the device at all.
    #[test]
    fn cache_serves_repeat_reads() {
        let dev = MockBlock::new(2048);
        let cache = cached(dev.clone(), 4096);
        // Seed disk through the cache (write-through); 8 aligned sectors.
        let data: Vec<u8> = (0..4096).map(pat).collect();
        assert_eq!(cache.write_at(0, &data).unwrap(), 4096);
        let base = dev.sectors_read();
        for _ in 0..16 {
            let mut buf = vec![0u8; 4096];
            assert_eq!(cache.read_at(0, &mut buf).unwrap(), 4096);
            assert_eq!(buf, data);
        }
        assert_eq!(
            dev.sectors_read(),
            base,
            "repeat reads of a resident span must be served from cache"
        );
    }

    /// A cold read fetches from disk and populates the cache; the next identical
    /// read is free.
    #[test]
    fn cache_cold_then_warm() {
        let dev = MockBlock::new(2048);
        // Seed disk directly (bypass cache) so the cache starts cold.
        let raw = BlockByteDevice::new(dev.clone());
        let data: Vec<u8> = (0..8192).map(pat).collect();
        raw.write_at(0, &data).unwrap();

        let cache = cached(dev.clone(), 4096);
        let r0 = dev.sectors_read();
        let mut buf = vec![0u8; 8192];
        cache.read_at(0, &mut buf).unwrap();
        assert_eq!(buf, data);
        let r1 = dev.sectors_read();
        assert!(r1 > r0, "cold read should hit the device");
        cache.read_at(0, &mut buf).unwrap();
        assert_eq!(dev.sectors_read(), r1, "warm read should be cache-only");
        assert_eq!(buf, data);
    }

    /// With a cache far smaller than the working set, every read must still
    /// return exactly what is on disk — eviction never serves stale/corrupt data.
    #[test]
    fn cache_eviction_preserves_correctness() {
        let nsec = 256;
        let dev = MockBlock::new(nsec);
        let cache = cached(dev.clone(), 8); // 8-sector cache vs 256-sector device
        let total = nsec * 512;
        let data: Vec<u8> = (0..total).map(pat).collect();
        assert_eq!(cache.write_at(0, &data).unwrap(), total);
        for k in 0..nsec {
            let s = (k * 397) % nsec; // odd stride -> visits every sector, churns LRU
            let mut buf = [0u8; 512];
            cache.read_at(s * 512, &mut buf).unwrap();
            assert_eq!(&buf[..], &data[s * 512..s * 512 + 512], "sector {s}");
        }
    }

    /// A sub-sector write must update a resident cached sector in place so a
    /// later cache hit reflects the new bytes, and the disk must agree.
    #[test]
    fn cache_partial_write_consistency() {
        let dev = MockBlock::new(64);
        let cache = cached(dev.clone(), 4096);
        // Make sector 0 resident.
        let mut warm = [0u8; 512];
        cache.read_at(0, &mut warm).unwrap();
        // Patch 10 bytes in the middle of sector 0.
        let patch = [0xABu8; 10];
        assert_eq!(cache.write_at(100, &patch).unwrap(), 10);
        // Cache hit must see the patch and leave neighbours untouched.
        let mut got = [0u8; 512];
        cache.read_at(0, &mut got).unwrap();
        assert_eq!(&got[100..110], &patch);
        assert_eq!(got[99], 0);
        assert_eq!(got[110], 0);
        // Disk (read via an independent uncached handle) must agree.
        let raw = BlockByteDevice::new(dev.clone());
        let mut disk = [0u8; 512];
        raw.read_at(0, &mut disk).unwrap();
        assert_eq!(
            &disk[100..110],
            &patch,
            "write-through lost the partial write"
        );
    }

    /// Drive a mix of aligned/unaligned writes through the cache (small cache to
    /// force eviction), then require a full readback through the cache to equal a
    /// full readback taken straight from the backing store. Proves write-through
    /// plus the post-write cache reconciliation stay coherent.
    #[test]
    fn cache_write_through_matches_disk() {
        let nsec = 512;
        let dev = MockBlock::new(nsec);
        let cache = cached(dev.clone(), 64);
        let total = nsec * 512;
        let mut reference = vec![0u8; total];

        let cases = [
            (0usize, 512usize),
            (1, 10),
            (511, 2),
            (500, 100),
            (0, 4096),
            (1234, 5000),
            (512 * 100 + 7, 9000),
            (total - 10, 10),
            (total - 513, 513),
            (777, 1),
        ];
        for (k, &(off, len)) in cases.iter().enumerate() {
            let payload: Vec<u8> = (0..len).map(|i| pat(off + i + k * 31)).collect();
            assert_eq!(cache.write_at(off, &payload).unwrap(), len);
            reference[off..off + len].copy_from_slice(&payload);
        }
        // Readback via the cache.
        let mut via_cache = vec![0u8; total];
        let mut p = 0;
        while p < total {
            let n = cache.read_at(p, &mut via_cache[p..]).unwrap();
            assert!(n > 0);
            p += n;
        }
        assert_eq!(via_cache, reference, "cache readback mismatch");
        // Readback straight from disk via a fresh uncached handle.
        let raw = BlockByteDevice::new(dev.clone());
        let mut via_disk = vec![0u8; total];
        let mut q = 0;
        while q < total {
            let n = raw.read_at(q, &mut via_disk[q..]).unwrap();
            assert!(n > 0);
            q += n;
        }
        assert_eq!(
            via_disk, reference,
            "disk content mismatch (write-through failed)"
        );
    }

    /// Unaligned reads spanning sector boundaries must return the right bytes
    /// whether served cold (from disk) or warm (from cache).
    #[test]
    fn cache_unaligned_reads() {
        let dev = MockBlock::new(64);
        let warm_cache = cached(dev.clone(), 4096);
        let total = 64 * 512;
        let data: Vec<u8> = (0..total).map(pat).collect();
        warm_cache.write_at(0, &data).unwrap(); // populates sectors 0..64 in warm_cache
        for &(off, len) in &[(1usize, 600usize), (511, 3), (1000, 2048), (5, 5000)] {
            // Cold: a fresh cache must reconstruct the span from disk.
            let fresh = cached(dev.clone(), 4096);
            let mut cold = vec![0u8; len];
            fresh.read_at(off, &mut cold).unwrap();
            assert_eq!(cold, data[off..off + len], "cold off={off} len={len}");
            // Warm: the same span served from cache must match.
            let mut warm = vec![0u8; len];
            warm_cache.read_at(off, &mut warm).unwrap();
            assert_eq!(warm, data[off..off + len], "warm off={off} len={len}");
        }
    }

    // ---- BlockCache (LRU buffer cache) unit tests ----
    //
    // These poke the cache directly rather than through `CachedDevice`, pinning
    // the eviction policy and the read/patch/insert bookkeeping that the
    // higher-level coherence tests above rely on.

    /// First sector of page `p`, so unit tests can name distinct lines.
    fn pg(p: u64) -> u64 {
        p * PAGE_SECTORS as u64
    }

    #[test]
    fn cache_lru_evicts_least_recently_used() {
        let mut c = BlockCache::new(2 * PAGE_SECTORS);
        c.insert(pg(0), &[0xAA; SECTOR]);
        c.insert(pg(1), &[0xBB; SECTOR]);
        assert!(c.contains(pg(0)) && c.contains(pg(1)));
        // Touch page 0 -> page 1 becomes the least-recently-used victim.
        let mut buf = [0u8; SECTOR];
        assert!(c.read_into(pg(0), 0, &mut buf));
        assert_eq!(buf[0], 0xAA);
        c.insert(pg(2), &[0xCC; SECTOR]);
        assert!(c.contains(pg(0)), "recently-read page 0 stays resident");
        assert!(c.contains(pg(2)), "freshly inserted page 2 present");
        assert!(!c.contains(pg(1)), "LRU page 1 evicted");
    }

    #[test]
    fn sectors_of_one_page_share_a_line_but_not_their_validity() {
        let mut c = BlockCache::new(PAGE_SECTORS);
        c.insert(3, &[0x33; SECTOR]);
        assert!(c.contains(3));
        // Same line, but nothing has vouched for its neighbours: a hit on
        // them would hand out whatever a recycled buffer held.
        assert!(!c.contains(2) && !c.contains(4));
        let mut buf = [0u8; SECTOR];
        assert!(!c.read_into(2, 0, &mut buf));
        c.insert(4, &[0x44; SECTOR]);
        assert_eq!(c.lines.len(), 1, "two sectors of one page are one line");
        let mut two = [0u8; 2 * SECTOR];
        assert!(c.read_span(3 * SECTOR, &mut two));
        assert!(two[..SECTOR].iter().all(|&b| b == 0x33));
        assert!(two[SECTOR..].iter().all(|&b| b == 0x44));
        // A span that reaches one sector further is a miss as a whole.
        let mut three = [0u8; 3 * SECTOR];
        assert!(!c.read_span(3 * SECTOR, &mut three));
    }

    #[test]
    fn a_span_with_a_missing_page_in_the_middle_is_a_miss() {
        let mut c = BlockCache::new(4 * PAGE_SECTORS);
        c.insert_run(pg(0), &[1u8; PAGE_BYTES]);
        c.insert_run(pg(2), &[3u8; PAGE_BYTES]);
        let mut buf = vec![0u8; 3 * PAGE_BYTES];
        assert!(!c.read_span(0, &mut buf));
        c.insert_run(pg(1), &[2u8; PAGE_BYTES]);
        assert!(c.read_span(0, &mut buf));
        assert_eq!(buf[PAGE_BYTES], 2);
        assert_eq!(buf[3 * PAGE_BYTES - 1], 3);
    }

    #[test]
    fn a_run_that_straddles_pages_lands_in_both() {
        let mut c = BlockCache::new(4 * PAGE_SECTORS);
        // Sectors 6..11: the last two of page 0 and the first four of page 1.
        let data: Vec<u8> = (0..6 * SECTOR).map(pat).collect();
        c.insert_run(6, &data);
        for s in 6..12 {
            assert!(c.contains(s), "sector {} missing", s);
        }
        assert!(!c.contains(5) && !c.contains(12));
        let mut got = vec![0u8; 6 * SECTOR];
        assert!(c.read_span(6 * SECTOR, &mut got));
        assert_eq!(got, data);
    }

    #[test]
    fn invalidating_the_last_valid_sector_drops_the_line() {
        let mut c = BlockCache::new(4 * PAGE_SECTORS);
        c.insert_run(0, &[7u8; 2 * PAGE_BYTES]);
        c.invalidate_span(3, 9);
        assert!(c.contains(2) && !c.contains(3) && !c.contains(9) && c.contains(10));
        assert_eq!(c.lines.len(), 2);
        c.invalidate_span(0, 15);
        assert_eq!(c.lines.len(), 0);
        assert_eq!(c.lru.len(), 0);
    }

    #[test]
    fn patch_never_revives_a_sector_that_is_not_valid() {
        let mut c = BlockCache::new(PAGE_SECTORS);
        c.insert(0, &[0u8; SECTOR]);
        // Sector 1 shares the line but is not resident.
        c.patch(1, 0, &[9, 9]);
        assert!(!c.contains(1));
    }

    #[test]
    fn cache_read_into_misses_when_absent() {
        let mut c = BlockCache::new(4);
        let mut buf = [0u8; SECTOR];
        assert!(!c.read_into(7, 0, &mut buf));
    }

    #[test]
    fn cache_patch_on_resident_updates_in_place() {
        let mut c = BlockCache::new(4);
        c.insert(3, &[0u8; SECTOR]);
        c.patch(3, 100, &[0x9, 0x9, 0x9]);
        let mut buf = [0u8; SECTOR];
        assert!(c.read_into(3, 0, &mut buf));
        assert_eq!(&buf[100..103], &[0x9, 0x9, 0x9]);
        assert_eq!(buf[99], 0);
    }

    #[test]
    fn cache_patch_on_absent_is_noop() {
        let mut c = BlockCache::new(4);
        c.patch(9, 0, &[1, 2, 3]); // must not create an entry
        assert!(!c.contains(9));
    }

    #[test]
    fn cache_insert_updates_in_place_without_growing() {
        let mut c = BlockCache::new(2);
        c.insert(5, &[0x11; SECTOR]);
        c.insert(5, &[0x22; SECTOR]); // overwrite, not a new entry
        let mut buf = [0u8; SECTOR];
        assert!(c.read_into(5, 0, &mut buf));
        assert_eq!(buf[0], 0x22);
        // Still room for exactly one more before eviction.
        c.insert(6, &[0x33; SECTOR]);
        assert!(c.contains(5) && c.contains(6));
    }

    #[test]
    fn cache_insert_at_capacity_never_grows_past_the_ceiling() {
        let mut c = BlockCache::new(4 * PAGE_SECTORS);
        for i in 0..200u64 {
            c.insert(i * 3, &[(i as u8).wrapping_mul(3); SECTOR]);
            assert!(
                c.lines.len() <= 4 && c.lru.len() == c.lines.len(),
                "insert #{i} left lines={} lru={}",
                c.lines.len(),
                c.lru.len()
            );
        }
        assert_eq!(c.lines.len(), 4);
    }

    #[test]
    fn a_streaming_write_does_not_stuff_the_sector_cache() {
        let dev = MockBlock::new(512); // 256 KiB
        let cd = cached(dev, 64);
        let big = vec![0x5au8; 128 * 1024]; // past STREAMING_WRITE
        assert_eq!(cd.write_at(0, &big).unwrap(), big.len());
        assert_eq!(
            cd.cache.lock().lines.len(),
            0,
            "a multi-sector streaming write must invalidate, not densify"
        );
        // A small metadata-sized write still warms the cache.
        assert_eq!(cd.write_at(0, &[0x11; SECTOR]).unwrap(), SECTOR);
        assert!(cd.cache.lock().contains(0));
    }

    #[test]
    fn a_device_forgetting_writes_keeps_no_copy_and_reads_the_disk() {
        let dev = MockBlock::new(512);
        let cd = cached(dev.clone(), 64).forgetting_writes();
        // A copy it held from a read goes, and the write leaves none.
        let mut buf = [0u8; SECTOR];
        cd.read_at(0, &mut buf).unwrap();
        assert!(cd.cache.lock().contains(0));
        assert_eq!(cd.write_at(0, &[0x11; SECTOR]).unwrap(), SECTOR);
        assert!(!cd.cache.lock().contains(0));
        // What a read brings is still what is on the disk.
        cd.read_at(0, &mut buf).unwrap();
        assert_eq!(buf, [0x11; SECTOR]);
        assert!(cd.cache.lock().contains(0));
    }

    /// A backing device that stops part-way: everything below `fail_from` lands
    /// on disk, and a write reaching past it writes the part that fits and then
    /// reports the failure — which is how the layer below actually behaves, one
    /// sector (or one read-modify-write) at a time.
    struct PartialWriteDevice {
        data: Mutex<Vec<u8>>,
        fail_from: usize,
    }
    impl Device for PartialWriteDevice {
        fn read_at(&self, offset: usize, buf: &mut [u8]) -> DevResult<usize> {
            let d = self.data.lock();
            let take = min(buf.len(), d.len().saturating_sub(offset));
            buf[..take].copy_from_slice(&d[offset..offset + take]);
            Ok(take)
        }
        fn write_at(&self, offset: usize, buf: &[u8]) -> DevResult<usize> {
            let mut d = self.data.lock();
            let take = min(buf.len(), self.fail_from.saturating_sub(offset));
            d[offset..offset + take].copy_from_slice(&buf[..take]);
            if take < buf.len() {
                Err(DevError)
            } else {
                Ok(take)
            }
        }
        fn sync(&self) -> DevResult<()> {
            Ok(())
        }
    }

    /// A backing device that writes everything but only *acknowledges* a prefix,
    /// the short-write shape a file-backed mount produces at end-of-file.
    struct ShortWriteDevice {
        data: Mutex<Vec<u8>>,
        ack: usize,
    }
    impl Device for ShortWriteDevice {
        fn read_at(&self, offset: usize, buf: &mut [u8]) -> DevResult<usize> {
            let d = self.data.lock();
            let take = min(buf.len(), d.len().saturating_sub(offset));
            buf[..take].copy_from_slice(&d[offset..offset + take]);
            Ok(take)
        }
        fn write_at(&self, offset: usize, buf: &[u8]) -> DevResult<usize> {
            let mut d = self.data.lock();
            d[offset..offset + buf.len()].copy_from_slice(buf);
            Ok(min(buf.len(), self.ack))
        }
        fn sync(&self) -> DevResult<()> {
            Ok(())
        }
    }

    /// A write that FAILS is not a write that did not happen: the sectors before
    /// the failure are already on disk. If the cache keeps its old copies, every
    /// later read of those sectors is served the pre-write bytes out of RAM,
    /// silently disagreeing with the disk for as long as the mount lives — and
    /// the filesystem above was told the write failed, so it will never rewrite
    /// them. The span must be forgotten instead.
    #[test]
    fn a_failed_write_does_not_leave_the_cache_lying_about_the_disk() {
        let dev = Arc::new(PartialWriteDevice {
            data: Mutex::new(vec![0xAA; 4 * SECTOR]),
            fail_from: SECTOR, // sector 0 lands, sector 1 fails
        });
        let cd = CachedDevice::with_capacity(dev.clone(), 4 * SECTOR, 64);

        // Warm sector 0 into the cache.
        let mut buf = vec![0u8; SECTOR];
        assert_eq!(cd.read_at(0, &mut buf).unwrap(), SECTOR);
        assert_eq!(buf[0], 0xAA);

        // Two sectors: the first lands on disk, the second fails.
        let payload = vec![0xBBu8; 2 * SECTOR];
        assert!(
            cd.write_at(0, &payload).is_err(),
            "the write must report the failure"
        );
        assert_eq!(
            dev.data.lock()[0],
            0xBB,
            "sector 0 really is on disk despite the error"
        );

        // The cache must not answer with the bytes the disk no longer holds.
        let mut back = vec![0u8; SECTOR];
        cd.read_at(0, &mut back).unwrap();
        assert_eq!(
            back[0], 0xBB,
            "a cached sector survived a failed write and now disagrees with the disk"
        );
    }

    /// Same hole, one size down: the bytes past a short write were never
    /// acknowledged, but the sectors holding them may already have been touched,
    /// so the reconciliation cannot describe them and they must not stay cached.
    #[test]
    fn the_tail_of_a_short_write_is_not_left_cached() {
        let dev = Arc::new(ShortWriteDevice {
            data: Mutex::new(vec![0xAA; 4 * SECTOR]),
            ack: SECTOR, // only the first sector is acknowledged
        });
        let cd = CachedDevice::with_capacity(dev.clone(), 4 * SECTOR, 64);

        // Warm sectors 0 and 1.
        let mut buf = vec![0u8; 2 * SECTOR];
        assert_eq!(cd.read_at(0, &mut buf).unwrap(), 2 * SECTOR);

        let payload = vec![0xBBu8; 2 * SECTOR];
        assert_eq!(cd.write_at(0, &payload).unwrap(), SECTOR, "short write");

        let mut back = vec![0u8; SECTOR];
        cd.read_at(SECTOR, &mut back).unwrap();
        assert_eq!(
            back[0], 0xBB,
            "the unacknowledged tail sector stayed cached with its old bytes"
        );
    }

    /// A backing device that only holds `data`, so a read reaching past it
    /// comes back SHORT -- the end-of-device shape, and the one case where
    /// what the read-ahead planned and what the device delivered differ.
    struct ShortReadDevice {
        data: Mutex<Vec<u8>>,
    }
    impl Device for ShortReadDevice {
        fn read_at(&self, offset: usize, buf: &mut [u8]) -> DevResult<usize> {
            let d = self.data.lock();
            let start = min(offset, d.len());
            let take = min(buf.len(), d.len() - start);
            buf[..take].copy_from_slice(&d[start..start + take]);
            Ok(take)
        }
        fn write_at(&self, _offset: usize, buf: &[u8]) -> DevResult<usize> {
            Ok(buf.len())
        }
        fn sync(&self) -> DevResult<()> {
            Ok(())
        }
    }

    /// `bytes` bytes of `pat` on a fresh ramfs.
    fn ram_file(bytes: usize) -> Arc<dyn INode> {
        use rcore_fs::vfs::{FileSystem, FileType};
        let fs = rcore_fs_ramfs::RamFS::new();
        let inode = fs
            .root_inode()
            .create("img", FileType::File, 0o644)
            .unwrap();
        let data: Vec<u8> = (0..bytes).map(pat).collect();
        inode.write_at(0, &data).unwrap();
        inode
    }

    // ── what a mount may be backed by, and how big it is ───────────────

    #[test]
    fn a_mount_is_backed_by_a_block_device_or_a_plain_file_and_nothing_else() {
        use alloc::string::String;
        use rcore_fs::vfs::{FileSystem, FileType};
        // A loop-less loop mount: a regular file is a legal image.
        let file = ram_file(1024);
        assert!(matches!(
            MountBackend::from_inode(file).unwrap(),
            MountBackend::File(_)
        ));
        // And a node of `/dev` that really is a disk.
        let disk: Arc<dyn INode> = Arc::new(BlockDev::new(
            0,
            MockBlock::new(8),
            String::from("mockblock"),
        ));
        assert!(matches!(
            MountBackend::from_inode(disk).unwrap(),
            MountBackend::Block(_)
        ));
        // A directory is neither, and saying so is what turns a mistyped
        // `mount` argument into an error instead of a parse of whatever the
        // node happens to read as.
        let fs = rcore_fs_ramfs::RamFS::new();
        assert!(matches!(
            MountBackend::from_inode(fs.root_inode()),
            Err(FsError::NotSupported)
        ));
        let dir = fs.root_inode().create("d", FileType::Dir, 0o755).unwrap();
        assert!(matches!(
            MountBackend::from_inode(dir),
            Err(FsError::NotSupported)
        ));
    }

    #[test]
    fn a_backing_store_is_measured_in_bytes_and_not_in_sectors() {
        // This is the number the filesystem lays its superblock out against;
        // 512 times too small and every image looks truncated.
        let blk = MockBlock::new(8);
        assert_eq!(
            backend_size(&MountBackend::Block(blk.clone())).unwrap(),
            8 * 512
        );
        let file = ram_file(1234);
        assert_eq!(backend_size(&MountBackend::File(file)).unwrap(), 1234);
    }

    #[test]
    fn the_device_a_mount_gets_knows_where_the_disk_really_ends() {
        // The size handed to the cache is what clamps read-ahead. Measured in
        // sectors instead of bytes it lands 512 times short of the real end,
        // so the window never extends past the first sector and a sequential
        // read pays one device command per piece all the way down the disk --
        // which on polled AHCI is a synchronous round trip each.
        let blk = MockBlock::new(8);
        let d = device_from_backend(&MountBackend::Block(blk.clone())).unwrap();
        let mut buf = [0u8; SECTOR];
        // Three continuations prove the stream and fire the window.
        for s in 0..3 {
            d.read_at(s * SECTOR, &mut buf).unwrap();
        }
        let after_window = blk.commands();
        for s in 3..8 {
            d.read_at(s * SECTOR, &mut buf).unwrap();
        }
        assert_eq!(
            blk.commands(),
            after_window,
            "read-ahead stopped short of the end of the device"
        );
    }

    // ── a file-backed mount stops at the end of its file ───────────────

    #[test]
    fn a_file_backed_mount_is_clipped_to_the_image_it_was_given() {
        let inode = ram_file(1000);
        let d = FileByteDevice::new(inode.clone()).unwrap();
        assert_eq!(
            d.len, 1000,
            "the image's length is its size, not its blocks"
        );
        let mut buf = [0u8; 16];
        assert_eq!(d.read_at(0, &mut buf).unwrap(), 16);
        assert_eq!(buf[0], pat(0));
        // A read that straddles the end comes back with what is there.
        assert_eq!(d.read_at(992, &mut buf).unwrap(), 8);
        assert_eq!(d.read_at(1000, &mut buf).unwrap(), 0);
        // And a write is clipped the same way: a mount must not be able to
        // grow the file it was mounted from.
        assert_eq!(d.write_at(992, &[0xEE; 16]).unwrap(), 8);
        assert_eq!(
            inode.metadata().unwrap().size,
            1000,
            "the image grew under the mount"
        );
        assert_eq!(d.write_at(1000, &[0xEE; 16]).unwrap(), 0);
    }

    // ── the read-ahead stream table ────────────────────────────────────

    #[test]
    fn a_stream_that_has_been_taken_up_stops_claiming_the_key_it_left() {
        // `plan` vacates the entry because `commit` re-files it at the offset
        // the next read will start from. Left behind, it answers a LATER read
        // that happens to start there -- a re-read, not a continuation -- and
        // hands it the confidence of a stream that has moved on, so a random
        // access drags in a megabyte window and evicts the working set.
        let dev = MockBlock::new(2048);
        let raw = BlockByteDevice::new(dev.clone());
        let data: Vec<u8> = (0..2048 * SECTOR).map(pat).collect();
        raw.write_at(0, &data).unwrap();
        let cd = cached(dev.clone(), 4096);
        let mut buf = vec![0u8; SECTOR];
        cd.read_at(0, &mut buf).unwrap();
        cd.read_at(SECTOR, &mut buf).unwrap();
        let st = cd.streams.lock();
        assert!(
            !st.slots.iter().any(|s| s.valid && s.last_end == SECTOR),
            "a stale entry still names an offset its stream has moved off"
        );
        assert!(
            st.slots.iter().any(|s| s.valid && s.last_end == 2 * SECTOR),
            "the stream was not recorded where it actually ended"
        );
    }

    #[test]
    fn a_short_read_files_the_stream_where_the_next_read_will_start() {
        // The plan's `read_end` is a prediction; a read at the end of the
        // device comes back short. Filing the stream under what was asked for
        // rather than what arrived means the next read looks in a bucket that
        // is empty, or finds an entry naming an offset it will never reach,
        // and a sequential reader never proves itself again.
        let dev = Arc::new(ShortReadDevice {
            data: Mutex::new((0..3 * SECTOR).map(pat).collect()),
        });
        let cd = CachedDevice::with_capacity(dev.clone(), 4 * SECTOR, 64);

        // The aligned path: asks for two sectors from 1024, gets one.
        let mut buf = vec![0u8; 2 * SECTOR];
        assert_eq!(cd.read_at(2 * SECTOR, &mut buf).unwrap(), SECTOR);
        {
            let st = cd.streams.lock();
            let slot = st.slots[StreamTable::idx(3 * SECTOR)];
            assert!(slot.valid, "nothing is filed where the next read will look");
            assert_eq!(slot.last_end, 3 * SECTOR, "filed under what was asked for");
        }
        // And the sector that never arrived is not in the cache pretending to
        // be the zeros the buffer still held.
        assert!(
            !cd.cache.lock().contains(3),
            "a sector the device never delivered was cached anyway"
        );

        // The unaligned path, which reads through a temporary: 500 bytes from
        // 1100, of which only 436 are on the device.
        let cd = CachedDevice::with_capacity(dev.clone(), 4 * SECTOR, 64);
        let mut small = vec![0u8; 500];
        assert_eq!(cd.read_at(2 * SECTOR + 76, &mut small).unwrap(), 436);
        assert_eq!(small[0], pat(2 * SECTOR + 76));
        assert_eq!(small[435], pat(3 * SECTOR - 1));
        let st = cd.streams.lock();
        let slot = st.slots[StreamTable::idx(3 * SECTOR)];
        assert!(slot.valid && slot.last_end == 3 * SECTOR);
    }

    #[test]
    fn read_ahead_past_the_end_of_the_device_still_names_a_span_going_forwards() {
        // A filesystem can ask for a sector beyond the device -- a truncated
        // image, a corrupt extent. Clamping the window to the device's end
        // without holding it at the request's own end gives a span that ends
        // BEFORE it starts, and the subtraction that measures it wraps.
        let dev = Arc::new(ShortReadDevice {
            data: Mutex::new(vec![0u8; 4 * SECTOR]),
        });
        let cd = CachedDevice::with_capacity(dev, 4 * SECTOR, 64);
        let mut buf = vec![0u8; SECTOR];
        // Three reads at the same past-the-end offset: each one continues the
        // last (a short read ends where it started), so by the third the
        // stream is proven and the window fires.
        for _ in 0..3 {
            assert_eq!(cd.read_at(8 * SECTOR, &mut buf).unwrap(), 0);
        }
    }

    #[test]
    fn the_end_of_the_device_is_rounded_up_to_a_whole_sector() {
        // An image whose length is not a multiple of 512 still has that last
        // partial sector on the disk, and read-ahead has to be allowed to
        // fetch it; rounding the end DOWN leaves it out of every window, so
        // the tail of every such image is one device command of its own.
        let dev = Arc::new(ShortReadDevice {
            data: Mutex::new((0..4 * SECTOR).map(pat).collect()),
        });
        let cd = CachedDevice::with_capacity(dev, 3 * SECTOR + 100, 64);
        let mut buf = vec![0u8; SECTOR];
        for s in 0..3 {
            cd.read_at(s * SECTOR, &mut buf).unwrap();
        }
        assert!(
            cd.cache.lock().contains(3),
            "the window stopped short of the image's last, partial sector"
        );
    }

    #[test]
    fn a_failed_write_forgets_its_own_span_and_not_a_sector_more() {
        // Both halves matter. A sector of the span left cached disagrees with
        // the disk for as long as the mount lives; a sector outside it thrown
        // away costs a device command for nothing, and on a polled driver that
        // is a synchronous round trip.
        let dev = Arc::new(PartialWriteDevice {
            data: Mutex::new(vec![0xAA; 4 * SECTOR]),
            fail_from: SECTOR, // sector 0 lands, sector 1 fails
        });
        let cd = CachedDevice::with_capacity(dev.clone(), 4 * SECTOR, 64);
        let mut warm = vec![0u8; 3 * SECTOR];
        assert_eq!(cd.read_at(0, &mut warm).unwrap(), 3 * SECTOR);
        for s in 0..3 {
            assert!(cd.cache.lock().contains(s), "sector {} did not warm", s);
        }
        assert!(cd.write_at(0, &vec![0xBBu8; 2 * SECTOR]).is_err());
        assert!(!cd.cache.lock().contains(0));
        assert!(
            !cd.cache.lock().contains(1),
            "the last sector of the failed span kept its old bytes"
        );
        assert!(
            cd.cache.lock().contains(2),
            "a sector the write never reached was dropped with it"
        );
    }

    #[test]
    fn cache_invalidate_clears_both_indexes() {
        let mut c = BlockCache::new(4);
        c.insert(0, &[0xAA; SECTOR]);
        c.insert(1, &[0xBB; SECTOR]);
        c.invalidate(0);
        assert!(!c.contains(0));
        assert!(c.contains(1), "the other sector is untouched");
        // The LRU index must shrink with the line table: a key naming a sector
        // that is no longer resident costs the eviction loop a wasted round.
        assert_eq!(
            c.lru.len(),
            c.lines.len(),
            "invalidate left a stale LRU key behind"
        );
    }

    #[test]
    fn the_default_budget_is_the_one_its_own_paragraph_claims() {
        // The constant and the paragraph above it disagreed by 8x from the day
        // they were written, and the only thing that caught it was a heap
        // report on a running machine. Pin the figure so prose and code cannot
        // drift apart again silently.
        assert_eq!(
            CACHE_CAPACITY_SECTORS * SECTOR,
            8 * 1024 * 1024,
            "the per-device budget must stay the 8 MiB its doc comment states"
        );
        assert_eq!(CACHE_CAPACITY_SECTORS, 16384);
    }

    /// A backing device of a given size and nothing else: these tests only ask
    /// what ceiling the cache was built with, which depends on the size alone.
    fn device_of(len: usize) -> Arc<dyn Device> {
        Arc::new(PartialWriteDevice {
            data: Mutex::new(vec![0u8; len]),
            fail_from: usize::MAX,
        })
    }

    #[test]
    fn a_device_smaller_than_the_budget_does_not_reserve_the_whole_budget() {
        // 8 sectors of backing store, asked for a 64-sector ceiling.
        let cd = CachedDevice::with_capacity(device_of(8 * SECTOR), 8 * SECTOR, 64);
        assert_eq!(
            cd.cache.lock().capacity,
            8,
            "a tiny device must not carry a ceiling it can never reach"
        );
    }

    #[test]
    fn a_device_larger_than_the_budget_keeps_the_budget() {
        let cd = CachedDevice::with_capacity(device_of(4096 * SECTOR), 4096 * SECTOR, 64);
        assert_eq!(
            cd.cache.lock().capacity,
            64,
            "the cap, not the device, is what bounds a device larger than it"
        );
    }

    #[test]
    fn a_partial_last_sector_still_counts_as_a_whole_one() {
        // 3 full sectors and 100 bytes: the device holds 4 addressable sectors,
        // so the budget may cover 4 -- clamping to 3 would leave the tail
        // uncacheable forever.
        let cd = CachedDevice::with_capacity(device_of(3 * SECTOR + 100), 3 * SECTOR + 100, 64);
        assert_eq!(cd.cache.lock().capacity, 4);
    }

    #[test]
    fn cache_capacity_zero_is_clamped_to_one() {
        let mut c = BlockCache::new(0);
        c.insert(0, &[1; SECTOR]);
        assert!(c.contains(0));
        c.insert(pg(1), &[2; SECTOR]);
        assert!(c.contains(pg(1)));
        assert!(!c.contains(0), "capacity floored at 1 -> one resident page");
    }
}
