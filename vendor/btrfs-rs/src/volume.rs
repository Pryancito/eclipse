//! Volume layer: superblock handling, chunk (logical→physical) mapping and
//! tree-block I/O with a small cache.

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;

use crate::device::BlockDevice;
use crate::structs::*;
use crate::{Error, Result};

/// Whether a superblock whose checksum does not match its bytes is refused.
///
/// On by default, and the only reason it can be turned off is recovery: a
/// volume whose superblock took a flipped bit is unmountable with the check
/// on, and the machine it was the root of does not boot. The kernel clears
/// this from `btrfs.sbcsum=off` on the command line so there is a way back in
/// without rebuilding, and `Volume::open` then warns on every mount instead
/// of refusing. Nothing in this crate writes a superblock without computing
/// its checksum, so with the check on no volume this driver made is turned
/// away.
static SB_CSUM_ENFORCED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(true);

/// Refuse (`true`, the default) or merely warn about (`false`) a superblock
/// whose checksum does not match. See [`SB_CSUM_ENFORCED`].
pub fn set_superblock_csum_enforced(on: bool) {
    SB_CSUM_ENFORCED.store(on, core::sync::atomic::Ordering::Relaxed);
}

/// Whether [`Volume::open`] currently refuses a bad superblock checksum.
pub fn superblock_csum_enforced() -> bool {
    SB_CSUM_ENFORCED.load(core::sync::atomic::Ordering::Relaxed)
}

/// One logical chunk and the physical stripes backing it. For SINGLE there is
/// one stripe; for DUP two (reads use the first, writes hit all of them).
#[derive(Debug, Clone)]
pub struct ChunkMapping {
    pub logical: u64,
    pub length: u64,
    pub type_: u64,
    pub stripes: Vec<Stripe>,
}

/// Cached tree block.
struct CachedBlock {
    data: Arc<Vec<u8>>,
    /// Monotonic counter for crude LRU eviction.
    last_use: u64,
    /// Written in memory but not yet flushed to the device (write-back). Dirty
    /// blocks are never evicted and are flushed (in `flush_dirty`) before the
    /// superblock is written, so on-disk metadata is always self-consistent.
    dirty: bool,
}

const CACHE_MAX_BLOCKS: usize = 256;

pub struct Volume {
    pub dev: Arc<dyn BlockDevice>,
    pub sb: Superblock,
    pub nodesize: usize,
    pub sectorsize: usize,
    /// Sorted by logical start.
    chunks: Vec<ChunkMapping>,
    /// chunk_tree_uuid taken from the chunk-root header (needed when
    /// initializing new tree blocks).
    pub chunk_tree_uuid: [u8; 16],
    cache: BTreeMap<u64, CachedBlock>,
    cache_tick: u64,
    /// Bumped on every device write. The fs read-side cache (inode + extents)
    /// keys off this so any mutation transparently invalidates it, without
    /// having to track every individual write site.
    write_epoch: core::sync::atomic::AtomicU64,
    /// The running transaction: the generation every tree block written
    /// now carries, one past the superblock's until the superblock that
    /// commits it is written. A block of an older generation is one some
    /// superblock on the device may point at, so it is never written over:
    /// [`crate::tree::Tree`] copies it first (Linux's
    /// `btrfs_cow_block`/`should_cow_block`), and [`Volume::write_block`]
    /// refuses it.
    pub transid: u64,
}

impl Volume {
    /// Monotonic counter incremented on each device write.
    pub fn write_epoch(&self) -> u64 {
        self.write_epoch.load(core::sync::atomic::Ordering::Relaxed)
    }
    #[inline]
    fn bump_write_epoch(&self) {
        self.write_epoch
            .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    }
}

impl Volume {
    pub fn open(dev: Arc<dyn BlockDevice>) -> Result<Self> {
        let mut raw = alloc::vec![0u8; SUPERBLOCK_SIZE];
        dev.read_at(SUPERBLOCK_OFFSETS[0], &mut raw)?;
        let sb = Superblock::parse(raw).ok_or(Error::BadSuperblock)?;
        if sb.csum_type() != 0 {
            return Err(Error::Unsupported("csum type != crc32c"));
        }
        // Every tree block is checked against its own checksum in
        // `read_block`; the superblock was the one block that was not, even
        // though `write_superblock` goes to the trouble of computing it. A
        // flipped bit here is not a bad read, it is a volume whose root
        // pointer, generation and chunk array are whatever the bit made them.
        // The stored and computed values both go in the message, because the
        // only thing the owner of an unmountable disk can do with this is tell
        // one flipped bit from a superblock that was never a superblock.
        let stored = get_u32(&sb.raw, 0);
        let computed = crate::crc::checksum(&sb.raw[CSUM_SIZE..]);
        if stored != computed {
            if superblock_csum_enforced() {
                error!(
                    "btrfs: superblock checksum mismatch: stored {:#010x}, computed {:#010x} \
                     (mount anyway with btrfs.sbcsum=off)",
                    stored, computed
                );
                return Err(Error::Corrupt("superblock checksum"));
            }
            warn!(
                "btrfs: superblock checksum mismatch: stored {:#010x}, computed {:#010x} \
                 -- mounting anyway because btrfs.sbcsum=off",
                stored, computed
            );
        }
        if sb.incompat_flags() & !INCOMPAT_SUPPORTED != 0 {
            return Err(Error::Unsupported("unknown incompat flags"));
        }
        if sb.num_devices() != 1 {
            return Err(Error::Unsupported("multi-device filesystems"));
        }
        if sb.log_root() != 0 {
            // A dirty log tree means an unclean shutdown from Linux; replay is
            // not supported, but ignoring it only loses the logged updates.
            warn!("btrfs: ignoring non-empty log tree");
        }
        let nodesize = sb.nodesize() as usize;
        let sectorsize = sb.sectorsize() as usize;
        if !(512..=65536).contains(&nodesize) || !(512..=65536).contains(&sectorsize) {
            return Err(Error::Corrupt("bad node/sector size"));
        }
        let mut vol = Self {
            dev,
            sb,
            nodesize,
            sectorsize,
            chunks: Vec::new(),
            chunk_tree_uuid: [0u8; 16],
            cache: BTreeMap::new(),
            cache_tick: 0,
            write_epoch: core::sync::atomic::AtomicU64::new(0),
            transid: 0,
        };
        vol.transid = vol.sb.generation() + 1;
        vol.bootstrap_chunks()?;
        vol.load_chunk_tree()?;
        Ok(vol)
    }

    /// Parse the superblock's sys_chunk_array (SYSTEM chunks, enough to read
    /// the chunk tree).
    fn bootstrap_chunks(&mut self) -> Result<()> {
        let arr = self.sb.sys_chunk_array().to_vec();
        let mut off = 0usize;
        while off + KEY_SIZE + CHUNK_ITEM_HDR_LEN <= arr.len() {
            let key = Key::read(&arr, off);
            off += KEY_SIZE;
            if key.item_type != CHUNK_ITEM_KEY {
                return Err(Error::Corrupt("sys_chunk_array entry"));
            }
            let chunk = ChunkItem::parse(&arr[off..]).ok_or(Error::Corrupt("sys chunk"))?;
            let len = CHUNK_ITEM_HDR_LEN + chunk.stripes.len() * STRIPE_LEN;
            self.add_chunk(key.offset, &chunk)?;
            off += len;
        }
        Ok(())
    }

    fn add_chunk(&mut self, logical: u64, chunk: &ChunkItem) -> Result<()> {
        let raid = chunk.type_ & BLOCK_GROUP_RAID_MASK;
        if raid != 0 && raid != BLOCK_GROUP_DUP {
            return Err(Error::Unsupported("RAID profile"));
        }
        let mapping = ChunkMapping {
            logical,
            length: chunk.length,
            type_: chunk.type_,
            stripes: chunk.stripes.clone(),
        };
        match self.chunks.binary_search_by_key(&logical, |c| c.logical) {
            Ok(i) => self.chunks[i] = mapping,
            Err(i) => self.chunks.insert(i, mapping),
        }
        Ok(())
    }

    /// Register a freshly created chunk (used by the allocator).
    pub fn register_chunk(&mut self, logical: u64, chunk: &ChunkItem) -> Result<()> {
        self.add_chunk(logical, chunk)
    }

    /// Walk the chunk tree and load every CHUNK_ITEM. Also records the
    /// chunk_tree_uuid from the chunk-root header.
    fn load_chunk_tree(&mut self) -> Result<()> {
        let root = self.sb.chunk_root();
        let root_block = self.read_block(root)?;
        self.chunk_tree_uuid = root_block
            [header::OFF_CHUNK_TREE_UUID..header::OFF_CHUNK_TREE_UUID + 16]
            .try_into()
            .unwrap();
        let level = header::level(&root_block);
        drop(root_block);
        self.load_chunk_node(root, level)
    }

    /// `max_level` is the highest level this block is allowed to claim: the
    /// root's own for the root, and the parent's minus one below it. Nothing
    /// else bounded this descent, so a crafted chunk tree whose node points
    /// back at itself recursed until the stack was gone -- and since
    /// `read_block` caches, not even slowly. A dead stack in a kernel is
    /// worse than a panic, because it leaves no message.
    ///
    /// The block's **own** level is what the walk then uses, and that is
    /// deliberate: it is also what [`check_block_bounds`] measured the item
    /// count against, so the two cannot disagree about which of the two
    /// tables this block holds. Taking the parent's word for it instead would
    /// let a block bounded as a node be read as a leaf, whose item extents
    /// were never checked. `Tree::search` bounds its own descent the same way
    /// and can afford the stricter `==` because it knows the level it wants.
    fn load_chunk_node(&mut self, logical: u64, max_level: u8) -> Result<()> {
        let block = self.read_block(logical)?;
        let level = header::level(&block);
        if level > max_level {
            return Err(Error::Corrupt("chunk tree level out of order"));
        }
        let n = header::nritems(&block) as usize;
        if level > 0 {
            let mut children = Vec::with_capacity(n);
            for slot in 0..n {
                children.push(node::blockptr(&block, slot));
            }
            drop(block);
            for child in children {
                self.load_chunk_node(child, level - 1)?;
            }
        } else {
            let mut found = Vec::new();
            for slot in 0..n {
                let key = leaf::key(&block, slot);
                if key.item_type == CHUNK_ITEM_KEY {
                    let chunk = ChunkItem::parse(leaf::data(&block, slot))
                        .ok_or(Error::Corrupt("chunk item"))?;
                    found.push((key.offset, chunk));
                }
            }
            drop(block);
            for (logical, chunk) in found {
                self.add_chunk(logical, &chunk)?;
            }
        }
        Ok(())
    }

    /// Map a logical range to physical stripes. Returns (stripes, length
    /// available at this logical offset within the chunk).
    pub fn map_logical(&self, logical: u64, len: u64) -> Result<(Vec<u64>, u64)> {
        let idx = match self.chunks.binary_search_by_key(&logical, |c| c.logical) {
            Ok(i) => i,
            Err(0) => {
                warn!(
                    "btrfs: map_logical {:#x} before first chunk (lowest chunk {:#x})",
                    logical,
                    self.chunks.first().map(|c| c.logical).unwrap_or(0),
                );
                return Err(Error::Corrupt("logical address before first chunk"));
            }
            Err(i) => i - 1,
        };
        let chunk = &self.chunks[idx];
        if logical >= chunk.logical + chunk.length {
            warn!(
                "btrfs: map_logical {:#x} in chunk hole (chunk [{:#x},{:#x}), next {:?})",
                logical,
                chunk.logical,
                chunk.logical + chunk.length,
                self.chunks.get(idx + 1).map(|c| c.logical),
            );
            return Err(Error::Corrupt("logical address in chunk hole"));
        }
        let within = logical - chunk.logical;
        let avail = (chunk.length - within).min(len);
        let phys = chunk.stripes.iter().map(|s| s.offset + within).collect();
        Ok((phys, avail))
    }

    /// Forget the chunk at `logical` (balance removed it), and every cached
    /// block in it: nothing maps there any more.
    pub fn unregister_chunk(&mut self, logical: u64) {
        if let Ok(i) = self.chunks.binary_search_by_key(&logical, |c| c.logical) {
            let end = logical + self.chunks[i].length;
            self.chunks.remove(i);
            self.cache.retain(|&l, _| l < logical || l >= end);
        }
    }

    pub fn chunks(&self) -> &[ChunkMapping] {
        &self.chunks
    }

    /// Read bytes at a logical address (no caching; used for file data).
    pub fn read_logical(&self, logical: u64, buf: &mut [u8]) -> Result<()> {
        let mut done = 0usize;
        while done < buf.len() {
            let (phys, avail) =
                self.map_logical(logical + done as u64, (buf.len() - done) as u64)?;
            let take = avail as usize;
            self.dev.read_at(phys[0], &mut buf[done..done + take])?;
            done += take;
        }
        Ok(())
    }

    /// Write bytes at a logical address, hitting every stripe (DUP).
    pub fn write_logical(&self, logical: u64, buf: &[u8]) -> Result<()> {
        self.bump_write_epoch();
        let mut done = 0usize;
        while done < buf.len() {
            let (phys, avail) =
                self.map_logical(logical + done as u64, (buf.len() - done) as u64)?;
            let take = avail as usize;
            for p in phys {
                self.dev.write_at(p, &buf[done..done + take])?;
            }
            done += take;
        }
        Ok(())
    }

    fn cache_evict_if_needed(&mut self) {
        if self.cache.len() <= CACHE_MAX_BLOCKS {
            return;
        }
        // Drop the least recently used half — but never a dirty (unflushed)
        // block, or its write-back data would be lost. Dirty blocks are bounded
        // by the live tree size between syncs.
        let mut uses: Vec<u64> = self
            .cache
            .values()
            .filter(|c| !c.dirty)
            .map(|c| c.last_use)
            .collect();
        if uses.is_empty() {
            return;
        }
        uses.sort_unstable();
        let cutoff = uses[uses.len() / 2];
        self.cache.retain(|_, c| c.dirty || c.last_use > cutoff);
    }

    /// Read a tree block (cached).
    pub fn read_block(&mut self, logical: u64) -> Result<Arc<Vec<u8>>> {
        self.cache_tick += 1;
        let tick = self.cache_tick;
        if let Some(c) = self.cache.get_mut(&logical) {
            c.last_use = tick;
            return Ok(c.data.clone());
        }
        let mut data = alloc::vec![0u8; self.nodesize];
        self.read_logical(logical, &mut data)?;
        if header::bytenr(&data) != logical {
            return Err(Error::Corrupt("tree block bytenr mismatch"));
        }
        if !header::csum_ok(&data) {
            return Err(Error::Corrupt("tree block checksum"));
        }
        // What the header says about its own contents, before anything walks
        // it: `nritems` and each item's extent come off the disk and index
        // into this buffer. See `structs::check_block_bounds`.
        check_block_bounds(&data, self.nodesize)?;
        let data = Arc::new(data);
        self.cache.insert(
            logical,
            CachedBlock {
                data: data.clone(),
                last_use: tick,
                dirty: false,
            },
        );
        self.cache_evict_if_needed();
        Ok(data)
    }

    /// Write a tree block: into the cache, dirty, for `flush_dirty` to sum
    /// and send to the device (all stripes).
    pub fn write_block(&mut self, logical: u64, data: Vec<u8>) -> Result<()> {
        debug_assert_eq!(data.len(), self.nodesize);
        // Only a block of the running transaction is written: one stamped
        // with an older generation may be what the superblock on the device
        // points at, and writing over it is how a power cut in the middle of
        // `flush_dirty` left a tree half old and half new (generic/648).
        if header::generation(&data) != self.transid {
            error!(
                "btrfs: refusing to write tree block {:#x} of generation {} in transaction {}",
                logical,
                header::generation(&data),
                self.transid
            );
            debug_assert!(false, "tree block written in place");
            return Err(Error::Corrupt(
                "tree block of an older generation written in place",
            ));
        }
        // The checksum is computed once, by `flush_dirty`, when the block
        // goes to the device: a leaf edited a hundred times between commits
        // was summed a hundred times (half of a write's cost in fsx).
        // Write-back: keep the block in the cache marked dirty instead of
        // writing it to the device now. A block is copied once per
        // transaction (the old one `forget_block`-ed) and then edited where
        // the copy lives, so `flush_dirty` writes each live block once at
        // commit time. This collapses the per-write metadata write storm.
        // The mutation still bumps the write epoch (it would have via
        // `write_logical`) so the fs read cache is invalidated.
        self.bump_write_epoch();
        self.cache_tick += 1;
        let tick = self.cache_tick;
        self.cache.insert(
            logical,
            CachedBlock {
                data: Arc::new(data),
                last_use: tick,
                dirty: true,
            },
        );
        self.cache_evict_if_needed();
        Ok(())
    }

    /// Flush every dirty (write-back) tree block to the device. Must be called
    /// before writing the superblock so it never references unwritten blocks.
    pub fn flush_dirty(&mut self) -> Result<()> {
        // Collect first to avoid holding an immutable borrow over write_logical.
        let dirty: Vec<(u64, Arc<Vec<u8>>)> = self
            .cache
            .iter()
            .filter(|(_, b)| b.dirty)
            .map(|(&l, b)| (l, b.data.clone()))
            .collect();
        for (logical, data) in dirty {
            let mut data = Arc::unwrap_or_clone(data);
            header::update_csum(&mut data);
            self.write_logical(logical, &data)?;
            if let Some(b) = self.cache.get_mut(&logical) {
                b.data = Arc::new(data);
                b.dirty = false;
            }
        }
        Ok(())
    }

    /// Whether any tree block waits for `flush_dirty`.
    pub fn has_dirty(&self) -> bool {
        self.cache.values().any(|b| b.dirty)
    }

    /// Forget every block not written yet: the device is not this
    /// volume's any more.
    pub fn drop_dirty(&mut self) {
        self.cache.retain(|_, b| !b.dirty);
    }

    /// Forget a cached block (after freeing it).
    pub fn forget_block(&mut self, logical: u64) {
        self.cache.remove(&logical);
    }

    /// Flush the (already csum-updated) superblock to every mirror that fits
    /// on the device.
    pub fn write_superblock(&mut self) -> Result<()> {
        self.sb.update_csum();
        let total = self.dev.size();
        for &off in SUPERBLOCK_OFFSETS.iter() {
            if off + SUPERBLOCK_SIZE as u64 <= total {
                // Mirrors must reflect their own bytenr.
                let mut copy = self.sb.raw.clone();
                put_u64(&mut copy, sb::OFF_BYTENR, off);
                let sum = crate::crc::checksum(&copy[CSUM_SIZE..]);
                copy[..CSUM_SIZE].fill(0);
                put_u32(&mut copy, 0, sum);
                self.dev.write_at(off, &copy)?;
            }
        }
        Ok(())
    }
}
