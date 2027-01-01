//! zram: a block device whose pages live compressed in memory, `/dev/zram0`.
//!
//! Set up as Linux's is: `echo 1G > /sys/block/zram0/disksize`, then
//! `mkswap /dev/zram0` and `swapon /dev/zram0`, or a file system on it.
//! Each 4 KiB page written is compressed ([`Algo`]: LZ4 unless
//! `comp_algorithm` asked for LZO first) and kept in the [`pool`]; a page of zeros is kept as a mark and no bytes. Reads give the
//! page back. `echo 1 > reset` lets everything go (and the size), refused
//! while the device is swap or mounted.
//!
//! As swap ([`ZramSwap`], installed by `swapon`): a page reclaim moves out
//! is written straight into a free slot of the area (its header's pages,
//! but page 0 and the bad ones), and read back from it on the next touch.
//! The page cache is not in that path, as Linux's `swap_writepage` goes
//! past it to `zram_bvec_write`.

use alloc::{boxed::Box, string::String, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicUsize, Ordering};
use kernel_hal::PhysAddr;
use lock::Mutex;
use zcore_drivers::{scheme::BlockScheme, scheme::Scheme, DeviceError, DeviceResult};
use zircon_object::{vm::swap::SwapStore, ZxError, ZxResult};

use crate::error::{LxError, LxResult};

mod lz4;
mod pool;
use pool::{Handle, Pool, PAGE};

/// How a device packs its pages (`comp_algorithm`, chosen before
/// `disksize`).
///
/// LZ4 by default: `lzokay` packs as LZO1X-999 does, searching long hash
/// chains for the best match, and took about 1 ms for a page of a regular
/// pattern on a host CPU (3 ms in QEMU) where LZ4 takes 3 us. Reclaim
/// packs with the object's lock held, so each page out stopped that
/// process's faults as long: filling past the RAM fell to 0.35 MB/s, and a
/// fault waiting behind it gave up and called the OOM killer with most of
/// the swap still free. Linux's LZO backends are LZO1X-1, one pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Algo {
    Lz4,
    /// `lzo` or `lzo-rle`, as written: both read back as LZO1X here.
    Lzo(bool),
}

impl Algo {
    /// The names `comp_algorithm` lists, in its order.
    pub const NAMES: [&'static str; 3] = ["lzo", "lzo-rle", "lz4"];

    pub fn name(self) -> &'static str {
        match self {
            Algo::Lz4 => "lz4",
            Algo::Lzo(false) => "lzo",
            Algo::Lzo(true) => "lzo-rle",
        }
    }

    pub fn by_name(name: &str) -> Option<Algo> {
        match name {
            "lz4" => Some(Algo::Lz4),
            "lzo" => Some(Algo::Lzo(false)),
            "lzo-rle" => Some(Algo::Lzo(true)),
            _ => None,
        }
    }
}

/// zram's block major: the first one `register_blkdev(0, ..)` hands out
/// after the ones Linux reserves, which is what a desktop's `ls -l
/// /dev/zram0` shows.
pub const ZRAM_MAJOR: usize = 252;

/// A page never written: reads as zeros, holds nothing.
const EMPTY: u64 = 0;
/// A page of zeros written: Linux's `ZRAM_SAME` with a fill of 0.
const ZERO: u64 = u64::MAX;

/// What `mm_stat` and `io_stat` report.
#[derive(Default, Clone, Copy)]
pub struct Stats {
    /// Pages holding data, zero pages included (`orig_data_size` / 4096).
    pub pages: usize,
    /// Bytes of compressed data (`compr_data_size`).
    pub compressed: usize,
    /// Pages of zeros, kept as a mark (`same_pages`).
    pub zero_pages: usize,
    /// Pages kept uncompressed (`huge_pages`).
    pub whole_pages: usize,
    /// The most frames the pool ever held (`mem_used_max`, in pages).
    pub max_frames: usize,
    pub failed_reads: usize,
    pub failed_writes: usize,
}

struct Inner {
    /// Per page of the device: [`EMPTY`], [`ZERO`] or a pool handle.
    table: Vec<u64>,
    pool: Pool,
    stats: Stats,
    /// Most bytes the pool may hold, 0 for no bound (`mem_limit`).
    mem_limit: usize,
    /// The compressor's scratch and the buffers of one page in and out,
    /// made with the device (`disksize`): nothing is allocated per page.
    work: Option<Work>,
    algo: Algo,
    /// A page that does not compress is kept whole for reclaim too: the
    /// front of a disk area, which writes it out soon after.
    whole_ok: bool,
}

struct Work {
    /// LZO's dictionary, with [`Algo::Lzo`].
    dict: Option<Box<lzokay::compress::Dict>>,
    /// LZ4's table of positions ([`lz4::TABLE`] entries).
    table: Vec<u16>,
    page: Vec<u8>,
    out: Vec<u8>,
}

/// A zram device.
pub struct Zram {
    index: usize,
    inner: Mutex<Inner>,
    /// Bytes, 0 until set (`initstate` 0).
    disksize: AtomicUsize,
}

static DEVICES: Mutex<Vec<Arc<Zram>>> = Mutex::new(Vec::new());

/// `zram<index>`, made at boot: Linux's `num_devices=1`.
pub fn device(index: usize) -> Option<Arc<Zram>> {
    let mut devices = DEVICES.lock();
    if devices.is_empty() {
        devices.push(Arc::new(Zram::new(0)));
    }
    devices.get(index).cloned()
}

/// The device of a `/dev` name: `zram0`.
pub fn by_name(name: &str) -> Option<Arc<Zram>> {
    device(name.strip_prefix("zram")?.parse().ok()?)
}

/// Names of the zram devices, for `/sys/block`.
pub fn names() -> Vec<String> {
    device(0);
    DEVICES.lock().iter().map(|d| d.name()).collect()
}

/// `/dev/zram0`.
pub fn init_nodes(root: &rcore_fs_devfs::DevINode) {
    if let Some(dev) = device(0) {
        let node = super::devfs::blockdev::BlockDev::new(0, dev.clone(), dev.name());
        let _ = root.add(&dev.name(), Arc::new(node));
    }
}

/// Bytes from `memparse`'s spelling: a number with an optional K, M, G, T
/// (any case), as `disksize` and `mem_limit` take them.
pub fn memparse(text: &str) -> Option<usize> {
    let t = text.trim();
    let (digits, shift) = match t.as_bytes().last()? {
        b'k' | b'K' => (&t[..t.len() - 1], 10),
        b'm' | b'M' => (&t[..t.len() - 1], 20),
        b'g' | b'G' => (&t[..t.len() - 1], 30),
        b't' | b'T' => (&t[..t.len() - 1], 40),
        _ => (t, 0),
    };
    let n: usize = if let Some(hex) = digits.strip_prefix("0x") {
        usize::from_str_radix(hex, 16).ok()?
    } else {
        digits.parse().ok()?
    };
    n.checked_mul(1 << shift)
}

impl Zram {
    fn new(index: usize) -> Self {
        Zram {
            index,
            inner: Mutex::new(Inner {
                table: Vec::new(),
                pool: Pool::new(),
                stats: Stats::default(),
                mem_limit: 0,
                work: None,
                algo: Algo::Lz4,
                whole_ok: false,
            }),
            disksize: AtomicUsize::new(0),
        }
    }

    pub fn name(&self) -> String {
        alloc::format!("zram{}", self.index)
    }

    pub fn index(&self) -> usize {
        self.index
    }

    pub fn disksize(&self) -> usize {
        self.disksize.load(Ordering::Acquire)
    }

    /// `comp_algorithm`.
    pub fn algo(&self) -> Algo {
        self.inner.lock().algo
    }

    /// `comp_algorithm` written: `EBUSY` once the size is set, as Linux's
    /// `comp_algorithm_store`.
    pub fn set_algo(&self, algo: Algo) -> LxResult<()> {
        let mut inner = self.inner.lock();
        if self.disksize() != 0 {
            return Err(LxError::EBUSY);
        }
        inner.algo = algo;
        Ok(())
    }

    /// `disksize`: `EBUSY` once set, `ENOMEM` when its page table cannot be
    /// had. Rounded up to a page, as `disksize_store` does.
    pub fn set_disksize(&self, bytes: usize) -> LxResult<()> {
        let bytes = bytes
            .checked_next_multiple_of(PAGE)
            .ok_or(LxError::EINVAL)?;
        let mut inner = self.inner.lock();
        if self.disksize() != 0 {
            return Err(LxError::EBUSY);
        }
        if bytes == 0 {
            return Err(LxError::EINVAL);
        }
        let pages = bytes / PAGE;
        let mut table = Vec::new();
        table
            .try_reserve_exact(pages)
            .map_err(|_| LxError::ENOMEM)?;
        table.resize(pages, EMPTY);
        let mut page = Vec::new();
        let mut out = Vec::new();
        page.try_reserve_exact(PAGE).map_err(|_| LxError::ENOMEM)?;
        let worst = lzokay::compress::compress_worst_size(PAGE).max(lz4::worst_size(PAGE));
        out.try_reserve_exact(worst).map_err(|_| LxError::ENOMEM)?;
        page.resize(PAGE, 0);
        out.resize(worst, 0);
        let mut positions = Vec::new();
        positions
            .try_reserve_exact(lz4::TABLE)
            .map_err(|_| LxError::ENOMEM)?;
        positions.resize(lz4::TABLE, 0);
        inner.work = Some(Work {
            dict: matches!(inner.algo, Algo::Lzo(_)).then(lzokay::compress::Dict::new),
            table: positions,
            page,
            out,
        });
        inner.table = table;
        self.disksize.store(bytes, Ordering::Release);
        Ok(())
    }

    /// `reset`: every page and the size go. `EBUSY` while the device is
    /// swap or mounted.
    pub fn reset(&self) -> LxResult<()> {
        let name = self.name();
        if super::swap::is_swap_disk(&name) || super::mount_ops::disk_is_mounted(&name) {
            return Err(LxError::EBUSY);
        }
        let mut inner = self.inner.lock();
        let table = core::mem::take(&mut inner.table);
        for raw in table {
            if raw != EMPTY && raw != ZERO {
                inner.pool.drop_handle(Handle::from_raw(raw));
            }
        }
        inner.work = None;
        inner.stats = Stats::default();
        self.disksize.store(0, Ordering::Release);
        Ok(())
    }

    pub fn stats(&self) -> Stats {
        self.inner.lock().stats
    }

    /// Bytes the pool holds now (`mem_used_total`).
    pub fn mem_used(&self) -> usize {
        self.inner.lock().pool.frames() * PAGE
    }

    pub fn mem_limit(&self) -> usize {
        self.inner.lock().mem_limit
    }

    pub fn set_mem_limit(&self, bytes: usize) {
        self.inner.lock().mem_limit = bytes;
    }

    /// `mem_used_max` written 0: start counting again from now.
    pub fn reset_max(&self) {
        let mut inner = self.inner.lock();
        inner.stats.max_frames = inner.pool.frames();
    }

    /// Page `idx` from `src` (a physical page reclaim moves out),
    /// compressed. `false` when the pool has no room for it, or the page
    /// does not compress: kept whole it would take the frame it frees, out
    /// of what the kernel keeps for itself, and gain nothing. The page
    /// holds what it held.
    fn store_phys(&self, idx: usize, src: PhysAddr) -> bool {
        let mut inner = self.inner.lock();
        let Some(work) = inner.work.as_mut() else {
            return false;
        };
        kernel_hal::mem::pmem_read(src, &mut work.page);
        inner.store_page(idx, true)
    }

    /// Page `idx` to `dst` (a physical page).
    fn load_phys(&self, idx: usize, dst: PhysAddr) -> ZxResult {
        let mut inner = self.inner.lock();
        inner.load_page(idx).map_err(|_| ZxError::IO)?;
        let work = inner.work.as_ref().ok_or(ZxError::IO)?;
        kernel_hal::mem::pmem_write(dst, &work.page);
        Ok(())
    }

    /// Page `idx` holds nothing any more (a slot let go of, a discard).
    pub(super) fn discard(&self, idx: usize) {
        let mut inner = self.inner.lock();
        inner.set(idx, EMPTY);
    }

    /// A device of `bytes` no node shows: the compressed pages a swap area
    /// on a disk keeps until they are written to it (`super::swap_disk`),
    /// at most `limit` bytes of frames.
    pub(super) fn hidden(bytes: usize, limit: usize) -> LxResult<Arc<Zram>> {
        let dev = Arc::new(Zram::new(usize::MAX));
        dev.inner.lock().whole_ok = true;
        dev.set_disksize(bytes)?;
        dev.set_mem_limit(limit);
        Ok(dev)
    }

    /// [`store_phys`](Self::store_phys), for another store.
    pub(super) fn keep_phys(&self, idx: usize, src: PhysAddr) -> bool {
        self.store_phys(idx, src)
    }

    /// Page `idx` to `dst` if this device holds it: `None` when it holds
    /// nothing there (it went to the disk), in one take of the lock, so a
    /// page is either read here or known to be gone.
    pub(super) fn load_held(&self, idx: usize, dst: PhysAddr) -> Option<ZxResult> {
        let mut inner = self.inner.lock();
        if inner.table.get(idx).is_none_or(|&raw| raw == EMPTY) {
            return None;
        }
        if inner.load_page(idx).is_err() {
            return Some(Err(ZxError::IO));
        }
        let work = inner.work.as_ref()?;
        kernel_hal::mem::pmem_write(dst, &work.page);
        Some(Ok(()))
    }

    /// Page `idx` into `buf` (a page) if this device holds it.
    pub(super) fn read_held(&self, idx: usize, buf: &mut [u8]) -> bool {
        let mut inner = self.inner.lock();
        if inner.table.get(idx).is_none_or(|&raw| raw == EMPTY) || inner.load_page(idx).is_err() {
            return false;
        }
        match inner.work.as_ref() {
            Some(work) => {
                buf.copy_from_slice(&work.page);
                true
            }
            None => false,
        }
    }

    /// Whether this device holds page `idx`.
    pub(super) fn holds(&self, idx: usize) -> bool {
        self.inner
            .lock()
            .table
            .get(idx)
            .is_some_and(|&raw| raw != EMPTY)
    }
}

impl Inner {
    /// Replace page `idx` with `raw`, letting go of what it held.
    fn set(&mut self, idx: usize, raw: u64) {
        let Some(old) = self.table.get_mut(idx) else {
            return;
        };
        let old = core::mem::replace(old, raw);
        match old {
            EMPTY => {}
            ZERO => {
                self.stats.zero_pages -= 1;
                self.stats.pages -= 1;
            }
            raw => {
                let h = Handle::from_raw(raw);
                self.stats.compressed -= h.len();
                self.stats.whole_pages -= h.is_whole() as usize;
                self.stats.pages -= 1;
                self.pool.drop_handle(h);
            }
        }
        match raw {
            EMPTY => {}
            ZERO => {
                self.stats.zero_pages += 1;
                self.stats.pages += 1;
            }
            raw => {
                let h = Handle::from_raw(raw);
                self.stats.compressed += h.len();
                self.stats.whole_pages += h.is_whole() as usize;
                self.stats.pages += 1;
            }
        }
    }

    /// `work.page` into page `idx`. `false` (page `idx` unchanged) when
    /// the pool cannot take it. `reclaim`: a page reclaim moves out (see
    /// [`Zram::store_phys`]).
    fn store_page(&mut self, idx: usize, reclaim: bool) -> bool {
        if idx >= self.table.len() {
            return false;
        }
        let work = self.work.as_mut().unwrap();
        if work.page.iter().all(|&b| b == 0) {
            self.set(idx, ZERO);
            return true;
        }
        let packed = match work.dict.as_mut() {
            Some(dict) => lzokay::compress::compress_no_alloc(&work.page, &mut work.out, dict).ok(),
            None => lz4::compress(&work.page, &mut work.out, &mut work.table),
        }
        .filter(|&n| n <= pool::MAX_PACKED);
        // Kept whole for reclaim it frees nothing -- unless it is only
        // waiting to be written to a disk (`whole_ok`), which frees it then.
        if reclaim && packed.is_none() && !self.whole_ok {
            return false;
        }
        if self.mem_limit != 0 && (self.pool.frames() + 1) * PAGE > self.mem_limit {
            self.stats.failed_writes += 1;
            return false;
        }
        let work = self.work.as_ref().unwrap();
        let data = match packed {
            Some(n) => &work.out[..n],
            None => &work.page[..],
        };
        let Some(h) = self.pool.put(data, reclaim) else {
            self.stats.failed_writes += 1;
            return false;
        };
        self.set(idx, h.raw());
        self.stats.max_frames = self.stats.max_frames.max(self.pool.frames());
        true
    }

    /// Page `idx` into `work.page`.
    fn load_page(&mut self, idx: usize) -> Result<(), ()> {
        let raw = *self.table.get(idx).ok_or(())?;
        let work = self.work.as_mut().ok_or(())?;
        match raw {
            EMPTY | ZERO => work.page.fill(0),
            raw => {
                let h = Handle::from_raw(raw);
                if h.is_whole() {
                    self.pool.get(h, &mut work.page);
                } else {
                    self.pool.get(h, &mut work.out);
                    let got = match work.dict {
                        Some(_) => {
                            lzokay::decompress::decompress(&work.out[..h.len()], &mut work.page)
                                .ok()
                        }
                        None => lz4::decompress(&work.out[..h.len()], &mut work.page),
                    };
                    match got {
                        Some(PAGE) => {}
                        _ => {
                            self.stats.failed_reads += 1;
                            return Err(());
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

impl Scheme for Zram {
    fn name(&self) -> &str {
        "zram"
    }
}

impl BlockScheme for Zram {
    fn read_block(&self, block_id: usize, buf: &mut [u8]) -> DeviceResult {
        let mut inner = self.inner.lock();
        let mut done = 0;
        while done < buf.len() {
            let byte = block_id * 512 + done;
            let (idx, off) = (byte / PAGE, byte % PAGE);
            let n = (PAGE - off).min(buf.len() - done);
            inner.load_page(idx).map_err(|_| DeviceError::IoError)?;
            let work = inner.work.as_ref().unwrap();
            buf[done..done + n].copy_from_slice(&work.page[off..off + n]);
            done += n;
        }
        Ok(())
    }

    fn write_block(&self, block_id: usize, buf: &[u8]) -> DeviceResult {
        let mut inner = self.inner.lock();
        let mut done = 0;
        while done < buf.len() {
            let byte = block_id * 512 + done;
            let (idx, off) = (byte / PAGE, byte % PAGE);
            let n = (PAGE - off).min(buf.len() - done);
            if n < PAGE {
                inner.load_page(idx).map_err(|_| DeviceError::IoError)?;
            }
            let work = inner.work.as_mut().ok_or(DeviceError::IoError)?;
            work.page[off..off + n].copy_from_slice(&buf[done..done + n]);
            if !inner.store_page(idx, false) {
                return Err(DeviceError::NoResources);
            }
            done += n;
        }
        Ok(())
    }

    fn flush(&self) -> DeviceResult {
        Ok(())
    }

    fn block_count(&self) -> usize {
        self.disksize() / 512
    }

    fn logical_block_size(&self) -> usize {
        PAGE
    }
}

/// A zram device as the swap store: the pages of its area, page 0 (the
/// header) and the bad ones excepted, given out as slots.
pub struct ZramSwap {
    dev: Arc<Zram>,
    slots: Mutex<Slots>,
}

pub(super) struct Slots {
    /// A bit per page of the area, set when the slot is taken (or not
    /// one: page 0, a bad page).
    taken: Vec<u64>,
    /// Pages of the area, `last_page + 1`.
    len: usize,
    /// Where the next search starts.
    next: usize,
    used: usize,
    usable: usize,
}

impl ZramSwap {
    /// The store of an area of `dev` whose header gives `last_page` and
    /// `bad` pages. `ENOMEM` when the slot map cannot be had.
    pub fn new(dev: Arc<Zram>, last_page: usize, bad: &[usize]) -> LxResult<Self> {
        let len = (last_page + 1).min(dev.disksize() / PAGE);
        Ok(ZramSwap {
            dev,
            slots: Mutex::new(Slots::new(len, bad)?),
        })
    }

    /// Slots of the area, and how many are taken.
    pub fn usage(&self) -> (usize, usize) {
        self.slots.lock().usage()
    }

    pub fn device(&self) -> &Arc<Zram> {
        &self.dev
    }
}

impl Slots {
    /// The slots of an area of `len` pages: every page but the header
    /// (page 0) and the `bad` ones. `ENOMEM` when the map cannot be had.
    pub(super) fn new(len: usize, bad: &[usize]) -> LxResult<Slots> {
        let mut taken = Vec::new();
        taken
            .try_reserve_exact(len.div_ceil(64))
            .map_err(|_| LxError::ENOMEM)?;
        taken.resize(len.div_ceil(64), 0);
        let mut mark = |i: usize| taken[i / 64] |= 1 << (i % 64);
        if len > 0 {
            mark(0);
        }
        let mut usable = len.saturating_sub(1);
        for &b in bad {
            if b > 0 && b < len {
                mark(b);
                usable -= 1;
            }
        }
        Ok(Slots {
            taken,
            len,
            next: 1,
            used: 0,
            usable,
        })
    }

    /// Slots of the area, and how many are taken.
    pub(super) fn usage(&self) -> (usize, usize) {
        (self.usable, self.used)
    }

    pub(super) fn take(&mut self) -> Option<usize> {
        if self.used == self.usable {
            return None;
        }
        for i in (self.next..self.len).chain(1..self.next) {
            let (w, b) = (i / 64, i % 64);
            if self.taken[w] & 1 << b == 0 {
                self.taken[w] |= 1 << b;
                self.used += 1;
                self.next = i + 1;
                return Some(i);
            }
        }
        None
    }

    pub(super) fn put(&mut self, i: usize) {
        let (w, b) = (i / 64, i % 64);
        assert!(
            self.taken[w] & 1 << b != 0,
            "zram: a swap slot let go of twice"
        );
        self.taken[w] &= !(1 << b);
        self.used -= 1;
    }
}

/// Whether the kernel heap is too short for another page out: `used` of
/// `total` now, `limit` the most it can grow to (0 unknown). Each page out
/// costs the heap about 32 bytes (its entry in the object, this device's
/// table word, the pool's lists), so a full device of half the RAM costs
/// some 0.4 % of RAM; but the heap does not grow on every machine (riscv64
/// has a fixed 80 MiB). Its last eighth is the reserve the processes that
/// must not stop are charged into (`kmem`): once room is down to that, the
/// store takes nothing more and memory runs short as with no swap, where
/// the OOM killer frees it, rather than the heap running out. Pure.
pub(super) fn heap_short(used: usize, total: usize, limit: usize) -> bool {
    if total == 0 {
        return false;
    }
    let reach = limit.max(total);
    reach.saturating_sub(used) < reach / 8
}

impl SwapStore for ZramSwap {
    fn store(&self, src: PhysAddr) -> Option<u64> {
        let (used, total) = kernel_hal::mem::kernel_heap_usage_approx();
        if heap_short(used, total, kernel_hal::mem::kernel_heap_limit()) {
            return None;
        }
        let slot = self.slots.lock().take()?;
        if self.dev.store_phys(slot, src) {
            Some(slot as u64)
        } else {
            self.slots.lock().put(slot);
            None
        }
    }

    fn load(&self, slot: u64, dst: PhysAddr) -> ZxResult {
        self.dev.load_phys(slot as usize, dst)
    }

    fn free(&self, slot: u64) {
        self.dev.discard(slot as usize);
        self.slots.lock().put(slot as usize);
    }
}

#[cfg(test)]
mod tests;
