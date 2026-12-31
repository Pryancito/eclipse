//! High-level filesystem operations over a mounted btrfs volume.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use crate::alloc_ext::{FreeSpace, PendingOp};
use crate::device::BlockDevice;
use crate::structs::*;
use crate::tree::{RootCache, Tree};
use crate::volume::Volume;
use crate::{Error, Result};

mod backref;
pub mod balance;
pub mod compress;
mod defrag;
pub mod encoded;
mod flags;
mod inline;
mod prealloc;
pub mod props;
mod reflink;
pub mod send;
mod shift;
mod subvol;
mod times;
mod trim;
pub mod uuid;
mod writable;
mod zero;
pub use reflink::hash_extent_data_ref;
mod xattr;
pub use flags::*;
pub use subvol::{ino_handle, ino_objectid, ino_root, SubvolInfo};
use subvol::{ob, rt};
pub use xattr::{XATTR_CREATE, XATTR_REPLACE};

/// One mapping of a file as [`Btrfs::file_extents`] reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MappedExtent {
    pub logical: u64,
    pub length: u64,
    pub physical: u64,
    pub inline: bool,
    pub compressed: bool,
    /// Another mapping also points at these bytes (`FIEMAP_EXTENT_SHARED`).
    pub shared: bool,
    /// Preallocated, no data written yet (`FIEMAP_EXTENT_UNWRITTEN`).
    pub unwritten: bool,
}

/// Reserved physical area at the start of the device (contains the primary
/// superblock at 64 KiB).
const DEV_RESERVED: u64 = 0x10_0000; // 1 MiB

/// Keep at least this many free metadata blocks before mutating; create a new
/// metadata chunk otherwise.
const META_RESERVE_BLOCKS: u64 = 64;

/// Metadata blocks an operation must find free before it starts. Every
/// block of a committed transaction an edit goes through is copied first,
/// so an operation needs room even to delete; one that started without it
/// could stop half done, with nothing left to undo the first half with.
/// Below this, an operation that adds is refused with `NoSpace` before it
/// changes anything (Linux reserves for each transaction up front).
const OP_RESERVE_BLOCKS: u64 = 32;

/// Metadata blocks kept for commits and for operations that free space
/// (unlink, truncate, punching, subvolume deletion): the room that lets a
/// full volume still commit, and be emptied (Linux's global block reserve).
const GLOBAL_RESERVE_BLOCKS: u64 = 16;

const DATA_CHUNK_SIZE: u64 = 256 * 1024 * 1024;
const META_CHUNK_SIZE: u64 = 64 * 1024 * 1024;
const SYS_CHUNK_SIZE: u64 = 32 * 1024 * 1024;
const MIN_CHUNK_SIZE: u64 = 4 * 1024 * 1024;
const SUPERBLOCK_COMMIT_INTERVAL: u32 = 256;

/// Directory entry returned by [`Btrfs::readdir`].
#[derive(Debug, Clone)]
pub struct DirEntry {
    pub ino: u64,
    /// The name as text, for showing it: [`name_bytes`](Self::name_bytes)
    /// when that is UTF-8, else a lossy copy that names no file (a lookup of
    /// it is `NotFound`).
    pub name: String,
    /// The name as it is on the disk. On Linux a name is bytes, and this is
    /// the one to look the entry up by.
    pub name_bytes: Vec<u8>,
    pub kind: FileKind,
}

/// Inode attributes.
#[derive(Debug, Clone)]
pub struct InodeStat {
    pub ino: u64,
    pub kind: FileKind,
    pub mode: u32,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub nbytes: u64,
    pub rdev: u64,
    pub atime: (u64, u32),
    pub mtime: (u64, u32),
    pub ctime: (u64, u32),
    /// When the inode was made (`otime`, statx's `btime`).
    pub otime: (u64, u32),
    /// `btrfs_inode_item::flags`, `ro_flags` in the top half
    /// (`INODE_RO_VERITY`).
    pub flags: u64,
}

/// statfs-style numbers.
#[derive(Debug, Clone, Copy)]
pub struct FsStat {
    pub block_size: u64,
    pub total_bytes: u64,
    pub bytes_used: u64,
}

/// Commit rounds after which the free space tree is given up (see `commit`).
const FST_MAX_ROUNDS: u32 = 64;

pub struct Btrfs {
    pub(crate) vol: Volume,
    pub(crate) roots: RootCache,
    pub(crate) alloc: FreeSpace,
    /// The volume has a free space tree and this mount keeps it in step
    /// (see `crate::fst`).
    pub(crate) fst_enabled: bool,
    /// Inodes the caller has open ([`Btrfs::set_open`]).
    open_inodes: alloc::collections::BTreeSet<u64>,
    /// Open inodes with no name left: purged at their last close.
    orphans: alloc::collections::BTreeSet<u64>,
    /// Data extents with more than one reference: never written in place
    /// (see `reflink`).
    shared: alloc::collections::BTreeSet<u64>,
    /// The caller's own answer to "is this inode open?", asked when one
    /// loses its last name, in place of [`Btrfs::set_open`] calls.
    open_check: Option<alloc::boxed::Box<dyn Fn(u64) -> bool + Send + Sync>>,
    /// Next free inode number of each subvolume tree, found on first use.
    next_ino: alloc::collections::BTreeMap<u64, u64>,
    /// The mount's `compress=` (`compress::Compression`): off unless asked.
    pub(crate) compression: Option<compress::Compression>,
    /// The algorithm and level a `defrag -c` in progress writes with
    /// (`inode->defrag_compress`): above the file's and the mount's.
    pub(crate) defrag_compress: Option<(u8, u8)>,
    pub(crate) read_only: bool,
    /// Quota groups, when quotas are on (`crate::qgroup`).
    pub(crate) quota: Option<alloc::boxed::Box<crate::qgroup::Quota>>,
    pub(crate) sb_dirty: bool,
    deferred_sb_commits: u32,
    /// The changes a superblock commit is put off for:
    /// [`SUPERBLOCK_COMMIT_INTERVAL`] unless [`Btrfs::set_commit_interval`]
    /// said otherwise.
    commit_interval: u32,
    clock: Option<fn() -> (u64, u32)>,
    /// The caller's "give up now" (a fatal signal), asked by long
    /// operations between steps: see [`Btrfs::set_interrupt`].
    interrupt: Option<fn() -> bool>,
    /// Read-side cache of recently read files: inode plus the extent list
    /// looked up so far, in LRU order (most recently used last). Sequential
    /// reads otherwise re-walk the fs tree (inode + extent lookups) on every
    /// call, which dominated read cost. Demand-paging faults interleave reads
    /// across many files (every mapped shared library at once), so a
    /// single-entry cache thrashed on every inode switch — hence a small LRU.
    /// Entries are keyed by the volume's write epoch so any mutation
    /// invalidates them.
    read_cache: Vec<ReadCacheEntry>,
    /// The most recently inflated compressed extent, so that a stream of small
    /// reads over one 128 KiB extent inflates it once instead of once per
    /// call. Keyed by the volume write epoch, like [`ReadCacheEntry`].
    decompressed: Option<DecompressedExtent>,
}

/// One inflated compressed extent (see [`Btrfs::decompressed`]).
struct DecompressedExtent {
    epoch: u64,
    disk_bytenr: u64,
    data: Vec<u8>,
}

/// Number of files whose extent maps are kept cached for reads. Demand paging
/// a large process touches its executable plus every mapped library in an
/// interleaved pattern; a few dozen entries keep all of them warm at a few
/// hundred bytes each.
const READ_CACHE_FILES: usize = 32;

/// Ceiling on the bytes one compressed extent may claim, compressed or not.
/// Linux caps an uncompressed extent at 128 KiB before compressing it
/// (`BTRFS_MAX_UNCOMPRESSED`), so this is generous; it is here only so that a
/// corrupt or hostile item cannot make us allocate an arbitrary buffer from
/// a field we read straight off the disk.
const MAX_COMPRESSED_EXTENT: u64 = 1 << 20;

/// Longest symlink target read or rewritten: Linux's `PATH_MAX`, as
/// EclipseFS's `MAX_SYMLINK_LEN`. A symlink's `size` comes off the disk and
/// is what its target buffer is allocated to, so a crafted one asked for
/// any length at all (a capacity-overflow panic at 2^64, an allocation the
/// kernel cannot satisfy well before that). This driver writes no target
/// longer than `MAX_NAME_LEN * 16`, which is below it.
const MAX_SYMLINK_LEN: u64 = 4096;

/// Inflate one compressed extent payload.
///
/// `ram_bytes` is what the extent item claims the result is, and doubles as
/// the output ceiling: a stream that wants to produce more than its own item
/// admits to is not something we should be allocating for.
fn inflate(compression: u8, src: &[u8], ram_bytes: u64, sectorsize: usize) -> Result<Vec<u8>> {
    if ram_bytes > MAX_COMPRESSED_EXTENT {
        return Err(Error::Corrupt("compressed extent too large"));
    }
    crate::codec::unpack(compression, src, ram_bytes as usize, sectorsize)
}

struct ReadCacheEntry {
    ino: u64,
    epoch: u64,
    inode: InodeItem,
    /// Extents looked up so far, in file-offset order.
    extents: Vec<(u64, FileExtent, Vec<u8>)>,
    /// The file range `[cached_start, cached_end)` over which `extents` is
    /// known COMPLETE — every extent overlapping that window is in the list.
    /// A read fully inside it can be served with no tree lookup; a read
    /// extending it forward appends only the newly-scanned extents; a read
    /// OUTSIDE it (a scattered jump, forward past a gap or backward below
    /// `cached_start`) rebuilds the list for exactly the window requested.
    ///
    /// The range used to be just `cached_end` (implicitly `[0, cached_end)`),
    /// and the jump path cleared `extents` while leaving that claim in place —
    /// so a later low-offset read (a library's ELF header re-read after a
    /// scattered mmap fault) was served from the emptied list as ZEROS. musl's
    /// ldso then failed every desktop library with ENOEXEC ("Exec format
    /// error") on the installed btrfs root. Tracking the start closes that
    /// hole: reads below `cached_start` rescan instead of trusting the cache.
    cached_start: u64,
    /// See [`Self::cached_start`].
    cached_end: u64,
}

impl Btrfs {
    // ------------------------------------------------------------------
    // Mount / setup
    // ------------------------------------------------------------------

    pub fn mount(dev: Arc<dyn BlockDevice>, read_only: bool) -> Result<Self> {
        let vol = Volume::open(dev)?;
        // A non-empty log tree comes from an unclean Linux shutdown. We do
        // not replay it, so writable mounts are unsafe until replay happens.
        let stale_log = vol.sb.log_root() != 0;
        if stale_log && !read_only {
            return Err(Error::Unsupported("log replay required for writable mount"));
        }
        let mut fs = Self {
            vol,
            roots: RootCache::new(),
            alloc: FreeSpace::default(),
            next_ino: Default::default(),
            compression: None,
            defrag_compress: None,
            read_only,
            quota: None,
            fst_enabled: false,
            open_inodes: Default::default(),
            orphans: Default::default(),
            shared: Default::default(),
            open_check: None,
            sb_dirty: false,
            deferred_sb_commits: 0,
            commit_interval: SUPERBLOCK_COMMIT_INTERVAL,
            read_cache: Vec::new(),
            decompressed: None,
            clock: None,
            interrupt: None,
        };
        fs.alloc.nodesize = fs.vol.nodesize as u64;
        fs.alloc.sectorsize = fs.vol.sectorsize as u64;
        // Data in a mixed group leaves what the next operation must find
        // free, not only the global reserve: else a volume filled with data
        // refuses every later write, and a remount that writes (generic/735).
        fs.alloc.meta_reserve =
            (OP_RESERVE_BLOCKS + GLOBAL_RESERVE_BLOCKS) * fs.vol.nodesize as u64;
        fs.load_space_info()?;
        fs.fst_enabled = !read_only && fs.has_free_space_tree();
        if !read_only {
            fs.reap_left_orphans()?;
        }
        fs.load_quota()?;
        Ok(fs)
    }

    /// Provide a wall-clock source for timestamps (secs, nanos).
    /// How many changes the tree blocks they dirtied and the superblock wait
    /// for before they are written: 256 by default. `u32::MAX` writes them
    /// only at [`sync`](Self::sync), which is what a caller that keeps its
    /// own record of the changes since the last one wants: nothing reaches
    /// the device's metadata between two of its syncs.
    pub fn set_commit_interval(&mut self, changes: u32) {
        self.commit_interval = changes;
    }

    /// What the first change of a mount does before it changes anything
    /// (`invalidate_free_space_tree`), done now: so that the caller can have
    /// it written when it chooses.
    pub fn prepare_writes(&mut self) -> Result<()> {
        self.begin_write()
    }

    pub fn set_clock(&mut self, clock: fn() -> (u64, u32)) {
        self.clock = Some(clock);
    }

    /// What a long clone asks between extents: `true` stops it with
    /// [`Error::Interrupted`], what it did so far kept (as Linux's
    /// `fatal_signal_pending` check in `btrfs_clone`).
    pub fn set_interrupt(&mut self, f: fn() -> bool) {
        self.interrupt = Some(f);
    }

    pub(crate) fn interrupted(&self) -> bool {
        self.interrupt.is_some_and(|f| f())
    }

    pub(crate) fn now(&self) -> (u64, u32) {
        self.clock.map(|f| f()).unwrap_or((0, 0))
    }

    /// Give the volume `label` (at most 255 bytes), on disk at once.
    pub fn set_label(&mut self, label: &[u8]) -> Result<()> {
        if label.len() > 255 {
            return Err(Error::Invalid);
        }
        self.prepare_mutation()?;
        let raw = &mut self.vol.sb.raw[sb::OFF_LABEL..sb::OFF_LABEL + 256];
        raw.fill(0);
        raw[..label.len()].copy_from_slice(label);
        self.sb_dirty = true;
        self.commit(true)
    }

    pub fn label(&self) -> String {
        self.vol.sb.label()
    }

    pub fn nodesize(&self) -> usize {
        self.vol.nodesize
    }

    pub fn sectorsize(&self) -> usize {
        self.vol.sectorsize
    }

    pub fn root_ino(&self) -> u64 {
        FIRST_FREE_OBJECTID
    }

    /// Whether the device's superblock is still the one this mount keeps:
    /// the same volume (fsid), not written since by anyone else (the same
    /// generation and features). A `mkfs` or a `btrfstune` between two
    /// mounts of the device makes it another volume.
    pub fn device_superblock_is_ours(&self) -> bool {
        let mut raw = alloc::vec![0u8; SUPERBLOCK_SIZE];
        if self
            .vol
            .dev
            .read_fresh(SUPERBLOCK_OFFSETS[0], &mut raw)
            .is_err()
        {
            return false;
        }
        let disk = Superblock { raw };
        let sb = &self.vol.sb;
        disk.fsid() == sb.fsid()
            && disk.generation() == sb.generation()
            && disk.incompat_flags() == sb.incompat_flags()
            && disk.compat_ro_flags() == sb.compat_ro_flags()
    }

    pub fn fsinfo(&self) -> FsStat {
        FsStat {
            block_size: self.vol.sectorsize as u64,
            total_bytes: self.vol.sb.total_bytes(),
            bytes_used: (self.vol.sb.bytes_used() as i64 + self.alloc.bytes_used_delta) as u64,
        }
    }

    /// Bytes still free in DATA block groups, and what new chunks could
    /// add: what a write that allocates can count on.
    pub fn data_room(&self) -> u64 {
        self.alloc.data_free() + self.alloc.dev_free.iter().map(|(_, l)| l).sum::<u64>()
    }

    fn writable(&self) -> Result<()> {
        if self.read_only {
            return Err(Error::ReadOnly);
        }
        let unknown_ro = self.vol.sb.compat_ro_flags()
            & !(COMPAT_RO_FREE_SPACE_TREE | COMPAT_RO_FREE_SPACE_TREE_VALID | COMPAT_RO_VERITY);
        if unknown_ro != 0 {
            return Err(Error::Unsupported("compat_ro flags"));
        }
        Ok(())
    }

    /// Gate for every mutation: check writability, then make sure a free space
    /// tree we are about to invalidate is marked for rebuild.
    pub(crate) fn begin_write(&mut self) -> Result<()> {
        self.writable()?;
        self.invalidate_free_space_tree()
    }

    /// Drop `FREE_SPACE_TREE_VALID` before the first mutation of a volume that
    /// carries a free space tree.
    ///
    /// We allocate and free extents in the extent tree but do not maintain the
    /// free space tree (`mkfs.btrfs` has enabled it by default since
    /// btrfs-progs 5.15, so this is the *common* case for a volume formatted on
    /// Linux). Leaving `VALID` set would tell Linux that the stale tree still
    /// describes free space, and it would hand out extents we already
    /// allocated — silent corruption of live data.
    ///
    /// `FREE_SPACE_TREE` without `FREE_SPACE_TREE_VALID` is exactly the state
    /// the kernel treats as "rebuild it at mount", and is what btrfs-progs
    /// leaves behind when it changes a filesystem without maintaining the tree.
    /// Clearing the bit costs one rebuild on the next Linux mount and keeps the
    /// allocator honest.
    fn invalidate_free_space_tree(&mut self) -> Result<()> {
        let flags = self.vol.sb.compat_ro_flags();
        if self.fst_enabled {
            // We keep this tree in step. One a writer left stale (an older
            // Eclipse cleared VALID) is rebuilt whole, then trusted again.
            if flags & COMPAT_RO_FREE_SPACE_TREE_VALID == 0 {
                let groups: alloc::vec::Vec<(u64, u64)> = self
                    .alloc
                    .bgs
                    .values()
                    .map(|bg| (bg.start, bg.len))
                    .collect();
                for (s, l) in groups {
                    self.alloc.fst_touched.insert(s, l);
                }
                self.vol
                    .sb
                    .set_compat_ro_flags(flags | COMPAT_RO_FREE_SPACE_TREE_VALID);
                self.sb_dirty = true;
            }
            return Ok(());
        }
        if flags & COMPAT_RO_FREE_SPACE_TREE == 0 || flags & COMPAT_RO_FREE_SPACE_TREE_VALID == 0 {
            return Ok(());
        }
        info!(
            "btrfs: clearing FREE_SPACE_TREE_VALID; Linux rebuilds the free space tree at its next mount"
        );
        self.vol
            .sb
            .set_compat_ro_flags(flags & !COMPAT_RO_FREE_SPACE_TREE_VALID);
        // Push it out now, before the mutation it guards. Superblock writes are
        // otherwise deferred (`SUPERBLOCK_COMMIT_INTERVAL`), and a crash between
        // the first allocation reaching disk and the next commit would leave a
        // volume whose extent tree moved while `VALID` still claimed the free
        // space tree described it. This runs once per mount.
        self.commit_super()
    }

    /// Write the superblock that commits the running transaction.
    ///
    /// Every tree block of the transaction goes to the device first, then a
    /// flush: the superblock must never reach the device before what it
    /// points at, and no cache below may reorder them. The same flush makes
    /// the previous commit's superblock durable, so what that commit freed
    /// (pinned, the trees before it still used it) can be handed out again.
    /// What this transaction freed stays pinned until the next flush.
    pub(crate) fn commit_super(&mut self) -> Result<()> {
        self.still_on_device()?;
        let new_trees = self.vol.has_dirty();
        if new_trees {
            // Every tree block written since the last commit carries this
            // generation, and the root tree's root among them: a mount
            // checks that root against the superblock's generation.
            self.cow_root_tree()?;
            self.vol.sb.set_generation(self.vol.transid);
        }
        let flushed = self.vol.flush_dirty().and_then(|()| self.vol.dev.sync());
        if let Err(e) = flushed {
            if new_trees {
                // Some of the new blocks may be on the device: from now on
                // they count as committed and are copied before any edit.
                self.vol.sb.set_generation(self.vol.transid - 1);
                self.vol.transid += 1;
                self.alloc.commit_failed();
            }
            return Err(e);
        }
        self.alloc.unpin_committed();
        let written = self.vol.write_superblock();
        if new_trees {
            self.vol.transid += 1;
            match written {
                Ok(()) => self.alloc.rotate_pins(),
                Err(_) => self.alloc.commit_failed(),
            }
        }
        written?;
        self.sb_dirty = false;
        self.deferred_sb_commits = 0;
        Ok(())
    }

    /// The root tree's root made a block of the running transaction, as the
    /// generation the superblock is about to carry demands. Only the
    /// superblock points at it, so no bookkeeping waits on it but the
    /// extent items of the copy and of the block it replaces.
    fn cow_root_tree(&mut self) -> Result<()> {
        let (root, _) = self.tree().root(ROOT_TREE)?;
        let gen = header::generation(&self.vol.read_block(root)?);
        if gen == self.vol.transid {
            return Ok(());
        }
        self.tree().cow_root(ROOT_TREE)?;
        // The copy's extent item, and the old block's freeing, are edits of
        // the extent tree, whose root item lives in the root tree, now new:
        // none of them copies the root tree's root again.
        self.apply_pending()?;
        self.commit_block_groups()
    }

    /// `Io` once the device holds another filesystem (a `mkfs` over it while
    /// this one was still alive, unmounted with files open): its trees and
    /// superblock would go over the new one's (btrfs/004 then 024). What
    /// was not written is dropped.
    fn still_on_device(&mut self) -> Result<()> {
        let mut raw = alloc::vec![0u8; SUPERBLOCK_SIZE];
        // A device that cannot be read (dm-error, a disk that died) is an
        // I/O error, not another filesystem: what is not written stays in
        // memory, where the trees this mount reads still point at it. With
        // the trees copied on write, dropping it would leave them pointing
        // at blocks that were never written (generic/648's umount then
        // failed on a stat of the root).
        self.vol.dev.read_fresh(SUPERBLOCK_OFFSETS[0], &mut raw)?;
        if (Superblock { raw }).fsid() == self.vol.sb.fsid() {
            return Ok(());
        }
        warn!("btrfs: the device holds another filesystem now; nothing more is written");
        self.vol.drop_dirty();
        Err(Error::Io)
    }

    pub(crate) fn tree(&mut self) -> Tree<'_> {
        Tree {
            vol: &mut self.vol,
            roots: &mut self.roots,
            alloc: &mut self.alloc,
        }
    }

    /// Scan the extent tree (block groups + allocated extents) and the dev
    /// tree (device extents) to build the in-memory allocator state.
    fn load_space_info(&mut self) -> Result<()> {
        let nodesize = self.vol.nodesize as u64;
        let mut bgs: Vec<(u64, u64, BlockGroupItem)> = Vec::new();
        let mut used: Vec<(u64, u64)> = Vec::new();
        let mut shared: Vec<u64> = Vec::new();
        {
            let mut t = self.tree();
            t.iter_from(EXTENT_TREE, Key::MIN, |key, data| {
                match key.item_type {
                    BLOCK_GROUP_ITEM_KEY => {
                        let item = BlockGroupItem::parse(data).ok_or(Error::Corrupt("bg item"))?;
                        bgs.push((key.objectid, key.offset, item));
                    }
                    EXTENT_ITEM_KEY => {
                        used.push((key.objectid, key.offset));
                        if reflink::shared_item(data) {
                            shared.push(key.objectid);
                        }
                    }
                    METADATA_ITEM_KEY => used.push((key.objectid, nodesize)),
                    _ => {}
                }
                Ok(true)
            })?;
        }
        self.shared.extend(shared);
        for (start, len, item) in &bgs {
            self.alloc.bgs.insert(
                *start,
                crate::alloc_ext::BlockGroup {
                    start: *start,
                    len: *len,
                    flags: item.flags,
                    used: item.used,
                    dirty: false,
                    pinned: 0,
                },
            );
            self.alloc.free.insert(*start, *len);
        }
        for (start, len) in &used {
            // Tolerate extents recorded outside any block group (corrupt
            // foreign images): they simply are not usable space.
            let _ = self.alloc.free.take(*start, *len);
        }
        // Superblock mirrors that fall inside a block group (64 MiB is inside
        // the first chunks `mkfs.btrfs` makes): no extent item covers them,
        // but writing there would be overwritten by the next superblock
        // write, and the superblock by the data.
        for (start, len) in self.super_stripes() {
            self.alloc.free.remove_overlap(start, len);
        }

        // Device free space: device minus dev extents minus reserved areas.
        let dev_item = self.vol.sb.dev_item().ok_or(Error::Corrupt("dev item"))?;
        self.alloc.dev_free.insert(
            DEV_RESERVED,
            dev_item.total_bytes.saturating_sub(DEV_RESERVED),
        );
        let mut dev_used: Vec<(u64, u64)> = Vec::new();
        {
            let mut t = self.tree();
            t.iter_from(DEV_TREE, Key::MIN, |key, data| {
                if key.item_type == DEV_EXTENT_KEY {
                    if let Some(ext) = DevExtent::parse(data) {
                        dev_used.push((key.offset, ext.length));
                    }
                }
                Ok(true)
            })?;
        }
        for (start, len) in dev_used {
            let _ = self.alloc.dev_free.take(start, len);
        }
        // Never allocate over superblock mirrors.
        for &off in SUPERBLOCK_OFFSETS.iter() {
            let _ = self.alloc.dev_free.take(off, SUPERBLOCK_SIZE as u64);
        }
        Ok(())
    }

    /// The next free inode number of subvolume tree `root`.
    fn next_ino_of(&mut self, root: u64) -> Result<u64> {
        if let Some(&n) = self.next_ino.get(&root) {
            return Ok(n);
        }
        let mut t = self.tree();
        let last = t.prev_item(root, Key::new(LAST_FREE_OBJECTID, u8::MAX, u64::MAX))?;
        let n = match last {
            Some((key, _)) if key.objectid >= FIRST_FREE_OBJECTID => key.objectid + 1,
            _ => FIRST_FREE_OBJECTID,
        };
        self.next_ino.insert(root, n);
        Ok(n)
    }

    /// Grow the filesystem to fill the whole device (used after the installer
    /// copies a small image onto a big partition). Returns true if grown.
    pub fn grow_to_device(&mut self) -> Result<bool> {
        self.begin_write()?;
        let dev_size = self.vol.dev.size() / 4096 * 4096;
        let dev_item = self.vol.sb.dev_item().ok_or(Error::Corrupt("dev item"))?;
        if dev_size <= dev_item.total_bytes {
            return Ok(false);
        }
        let old = dev_item.total_bytes;
        self.vol.sb.set_dev_item_total_bytes(dev_size);
        let total = self.vol.sb.total_bytes() + (dev_size - old);
        self.vol.sb.set_total_bytes(total);
        // DEV_ITEM in the chunk tree mirrors the superblock copy.
        {
            let mut t = self.tree();
            t.update_in_place(
                CHUNK_TREE,
                Key::new(DEV_ITEMS_OBJECTID, DEV_ITEM_KEY, 1),
                |data| put_u64(data, 8, dev_size),
            )?;
        }
        self.alloc.dev_free.insert(old, dev_size - old);
        for &off in SUPERBLOCK_OFFSETS.iter() {
            let _ = self.alloc.dev_free.take(off, SUPERBLOCK_SIZE as u64);
        }
        self.apply_pending()?;
        self.commit(true)?;
        warn!("btrfs: grown from {} to {} bytes", old, dev_size);
        Ok(true)
    }

    // ------------------------------------------------------------------
    // Pending extent-tree bookkeeping / commit
    // ------------------------------------------------------------------

    fn skinny_metadata(&self) -> bool {
        self.vol.sb.incompat_flags() & INCOMPAT_SKINNY_METADATA != 0
    }

    pub(crate) fn apply_pending(&mut self) -> Result<()> {
        // Applying ops can enqueue more (tree splits inside the extent tree).
        for _ in 0..64 {
            let ops = self.alloc.take_pending();
            if ops.is_empty() {
                return Ok(());
            }
            for op in ops {
                self.apply_one(op)?;
            }
        }
        Err(Error::Corrupt("extent bookkeeping did not converge"))
    }

    fn apply_one(&mut self, op: PendingOp) -> Result<()> {
        let nodesize = self.vol.nodesize as u64;
        let generation = self.vol.transid;
        let skinny = self.skinny_metadata();
        if self.quota.is_some() {
            let bytenr = match op {
                PendingOp::AddMeta { bytenr, .. }
                | PendingOp::DelMeta { bytenr, .. }
                | PendingOp::AddData { bytenr, .. }
                | PendingOp::DelData { bytenr, .. } => bytenr,
            };
            self.note_extent_touched(bytenr)?;
        }
        let mut t = self.tree();
        match op {
            PendingOp::AddMeta {
                bytenr,
                owner,
                level,
            } => {
                let (key, data) = if skinny {
                    let mut d = alloc::vec![0u8; EXTENT_ITEM_LEN + 9];
                    put_u64(&mut d, 0, 1); // refs
                    put_u64(&mut d, 8, generation);
                    put_u64(&mut d, 16, EXTENT_FLAG_TREE_BLOCK);
                    d[24] = TREE_BLOCK_REF_KEY;
                    put_u64(&mut d, 25, owner);
                    (Key::new(bytenr, METADATA_ITEM_KEY, level as u64), d)
                } else {
                    let mut d = alloc::vec![0u8; EXTENT_ITEM_LEN + 18 + 9];
                    put_u64(&mut d, 0, 1);
                    put_u64(&mut d, 8, generation);
                    put_u64(&mut d, 16, EXTENT_FLAG_TREE_BLOCK);
                    // tree_block_info: key (zeroed) + level
                    d[EXTENT_ITEM_LEN + 17] = level;
                    d[EXTENT_ITEM_LEN + 18] = TREE_BLOCK_REF_KEY;
                    put_u64(&mut d, EXTENT_ITEM_LEN + 19, owner);
                    (Key::new(bytenr, EXTENT_ITEM_KEY, nodesize), d)
                };
                t.insert(EXTENT_TREE, key, &data)?;
                if skinny {
                    self.squota_delta(owner, generation, nodesize, true);
                }
            }
            PendingOp::DelMeta {
                bytenr,
                level,
                owner,
            } => {
                let key = if skinny {
                    Key::new(bytenr, METADATA_ITEM_KEY, level as u64)
                } else {
                    Key::new(bytenr, EXTENT_ITEM_KEY, nodesize)
                };
                match t.get(EXTENT_TREE, key)? {
                    Some(data) if get_u64(&data, 0) > 1 => {
                        t.update_in_place(EXTENT_TREE, key, |d| {
                            let refs = get_u64(d, 0);
                            put_u64(d, 0, refs - 1);
                        })?;
                    }
                    Some(data) => {
                        t.delete(EXTENT_TREE, key)?;
                        // `btrfs check` counts skinny items only.
                        if skinny {
                            self.squota_delta(owner, get_u64(&data, 8), nodesize, false);
                        }
                    }
                    None => warn!("btrfs: freed tree block {} has no extent item", bytenr),
                }
            }
            PendingOp::AddData {
                bytenr,
                len,
                root,
                objectid,
                offset,
            } => {
                let d = self.new_data_extent_item(generation, root, objectid, offset);
                self.tree()
                    .insert(EXTENT_TREE, Key::new(bytenr, EXTENT_ITEM_KEY, len), &d)?;
                if crate::squota::data_owner(&d).is_some() {
                    self.squota_delta(root, generation, len, true);
                }
            }
            PendingOp::DelData { bytenr, len, .. } => {
                let key = Key::new(bytenr, EXTENT_ITEM_KEY, len);
                let last = match t.get(EXTENT_TREE, key)? {
                    Some(data) if get_u64(&data, 0) > 1 => {
                        // Another mapping still refers to it (a punched
                        // extent cut in two): one ref less, the space stays.
                        let p = crate::squota::data_refs_start(&data);
                        let one_inline = data.len() == p + 1 + 28 && data[p] == EXTENT_DATA_REF_KEY;
                        t.update_in_place(EXTENT_TREE, key, |d| {
                            let refs = get_u64(d, 0);
                            put_u64(d, 0, refs - 1);
                            if one_inline {
                                put_u32(d, p + 25, get_u32(d, p + 25).saturating_sub(1));
                            }
                        })?;
                        false
                    }
                    Some(data) => {
                        t.delete(EXTENT_TREE, key)?;
                        self.squota_data_freed(&data, len);
                        true
                    }
                    None => {
                        warn!("btrfs: freed data extent {} has no extent item", bytenr);
                        true
                    }
                };
                if last {
                    self.alloc.release_data(bytenr, len)?;
                }
            }
        }
        Ok(())
    }

    /// Flush dirty block-group items and (when needed) the superblock.
    pub(crate) fn commit(&mut self, force_sb: bool) -> Result<()> {
        self.apply_pending()?;
        self.qgroup_commit()?;
        self.commit_block_groups()?;
        if force_sb || (self.sb_dirty && self.deferred_sb_commits >= self.commit_interval) {
            self.commit_super()?;
        } else if self.sb_dirty {
            self.deferred_sb_commits = self.deferred_sb_commits.saturating_add(1);
        }
        Ok(())
    }

    /// Bring the block group items, the free space tree and the superblock's
    /// counters in line with the allocator.
    fn commit_block_groups(&mut self) -> Result<()> {
        let mut rounds = 0u32;
        loop {
            // Free space tree edits allocate and free blocks of their own:
            // run them inside the loop so that what they touch is written too.
            rounds += 1;
            if rounds > FST_MAX_ROUNDS && self.fst_enabled {
                // Never spin here: give the tree up as Linux would find a
                // stale one, marked for rebuild.
                warn!("btrfs: free space tree did not settle; marking it for rebuild");
                self.fst_enabled = false;
                self.alloc.fst_touched = Default::default();
                self.invalidate_free_space_tree()?;
            }
            if self.sync_free_space_tree()? {
                self.apply_pending()?;
            }
            let dirty = self.alloc.take_dirty_bgs();
            if dirty.is_empty() && self.alloc.fst_touched.is_empty() {
                break;
            }
            for (i, (start, len, item)) in dirty.iter().enumerate() {
                let mut t = self.tree();
                let done = t.set_item(
                    EXTENT_TREE,
                    Key::new(*start, BLOCK_GROUP_ITEM_KEY, *len),
                    &item.encode(),
                );
                if let Err(e) = done {
                    // As the free space tree: left to the next commit.
                    for (s, _, _) in &dirty[i..] {
                        if let Some(bg) = self.alloc.bgs.get_mut(s) {
                            bg.dirty = true;
                        }
                    }
                    return Err(e);
                }
            }
            self.apply_pending()?;
        }
        if self.alloc.bytes_used_delta != 0 {
            let used = (self.vol.sb.bytes_used() as i64 + self.alloc.bytes_used_delta) as u64;
            self.vol.sb.set_bytes_used(used);
            self.alloc.bytes_used_delta = 0;
            self.sb_dirty = true;
        }
        if self.alloc.dev_used_delta != 0 {
            let dev_item = self.vol.sb.dev_item().ok_or(Error::Corrupt("dev item"))?;
            let used = (dev_item.bytes_used as i64 + self.alloc.dev_used_delta) as u64;
            self.vol.sb.set_dev_item_bytes_used(used);
            // The chunk tree carries an authoritative copy of the dev item.
            let mut t = self.tree();
            t.update_in_place(
                CHUNK_TREE,
                Key::new(DEV_ITEMS_OBJECTID, DEV_ITEM_KEY, dev_item.devid),
                |d| put_u64(d, 16, used),
            )?;
            self.alloc.dev_used_delta = 0;
            self.sb_dirty = true;
        }
        Ok(())
    }

    /// Flush everything to the device.
    pub fn sync(&mut self) -> Result<()> {
        self.commit(true)?;
        self.vol.dev.sync()?;
        // The superblock just written is on the device: what the trees
        // before it used is free now.
        self.alloc.unpin_committed();
        Ok(())
    }

    // ------------------------------------------------------------------
    // Chunk management
    // ------------------------------------------------------------------

    /// Room for one more step of a long operation (a clone of many
    /// extents) with the reserve of a whole operation still left for what
    /// ends it: a new metadata chunk when short, but no commit, which would
    /// write the operation half done. `false`: stop here, while the end
    /// still fits, rather than fail in the middle of a step (generic/334:
    /// a backref without its file extent, nbytes wrong).
    pub(crate) fn room_for_step(&mut self) -> Result<bool> {
        let need = (OP_RESERVE_BLOCKS + GLOBAL_RESERVE_BLOCKS) * self.vol.nodesize as u64;
        if self.alloc.meta_free() >= need {
            return Ok(true);
        }
        match self.create_chunk(BLOCK_GROUP_METADATA, META_CHUNK_SIZE) {
            Ok(()) | Err(Error::NoSpace) => {}
            Err(e) => return Err(e),
        }
        Ok(self.alloc.meta_free() >= need)
    }

    fn ensure_metadata_space(&mut self) -> Result<()> {
        let nodesize = self.vol.nodesize as u64;
        if self.alloc.meta_free() >= META_RESERVE_BLOCKS * nodesize {
            return Ok(());
        }
        match self.create_chunk(BLOCK_GROUP_METADATA, META_CHUNK_SIZE) {
            Ok(()) | Err(Error::NoSpace) => {}
            Err(e) => return Err(e),
        }
        if self.alloc.meta_free() < META_RESERVE_BLOCKS * nodesize {
            self.reclaim_pinned(BLOCK_GROUP_METADATA)?;
        }
        Ok(())
    }

    /// Space of `flags` short: what is pinned comes back with a commit and
    /// a flush (Linux commits the transaction on ENOSPC for the same
    /// reason), before a new chunk is made for it.
    fn reclaim_pinned(&mut self, flags: u64) -> Result<()> {
        if self.alloc.pinned_in_groups(flags) == 0 || self.read_only {
            return Ok(());
        }
        self.sync()
    }

    /// Make room for `bytes` of new tree blocks in one go (a snapshot copies
    /// a whole tree): new metadata chunks until they fit or the device is
    /// full. Running short then is `NoSpace` before anything changed.
    pub(crate) fn ensure_metadata_for(&mut self, bytes: u64) -> Result<()> {
        let nodesize = self.vol.nodesize as u64;
        let want = bytes + META_RESERVE_BLOCKS * nodesize;
        let mut reclaimed = false;
        while self.alloc.meta_free() < want {
            let before = self.alloc.meta_free();
            match self.create_chunk(BLOCK_GROUP_METADATA, META_CHUNK_SIZE) {
                Ok(()) if self.alloc.meta_free() > before => {}
                Ok(()) | Err(Error::NoSpace) if !reclaimed => {
                    reclaimed = true;
                    self.reclaim_pinned(BLOCK_GROUP_METADATA)?;
                }
                Ok(()) | Err(Error::NoSpace) => return Err(Error::NoSpace),
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Make room for `want` bytes of data: new data chunks while the device
    /// has room, then what deletes freed (pinned until a commit) back with a
    /// commit, as Linux's `btrfs_alloc_data_chunk_ondemand` commits the
    /// transaction before it answers ENOSPC. `Ok` while any data space is
    /// left: callers take what there is and stop at `NoSpace` themselves.
    fn ensure_data_space(&mut self, want: u64) -> Result<()> {
        let mut reclaimed = false;
        while self.alloc.data_usable() < want {
            let before = self.alloc.data_usable();
            let size = (want - before).max(
                DATA_CHUNK_SIZE.min(
                    self.alloc
                        .dev_free
                        .largest_in(0, u64::MAX)
                        .map(|r| r.1)
                        .unwrap_or(0),
                ),
            );
            match self.create_chunk(BLOCK_GROUP_DATA, size) {
                Ok(()) if self.alloc.data_usable() > before => continue,
                Ok(()) | Err(Error::NoSpace) => {}
                Err(e) => return Err(e),
            }
            if reclaimed {
                break;
            }
            reclaimed = true;
            self.reclaim_pinned(BLOCK_GROUP_DATA)?;
        }
        if self.alloc.data_usable() > 0 {
            Ok(())
        } else {
            Err(Error::NoSpace)
        }
    }

    fn ensure_system_space(&mut self) -> Result<()> {
        let nodesize = self.vol.nodesize as u64;
        // O(#block-groups) via accounted `used`, not O(#free-fragments); see
        // `FreeSpace::free_in_groups`. Runs on every mutation, so the old
        // fragment sum made large writes quadratic.
        let free = self.alloc.free_in_groups(BLOCK_GROUP_SYSTEM);
        if free >= 8 * nodesize {
            return Ok(());
        }
        match self.create_chunk(BLOCK_GROUP_SYSTEM, SYS_CHUNK_SIZE) {
            Ok(()) | Err(Error::NoSpace) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Create a new chunk/block group of `flags`, sized `want` (shrunk to the
    /// largest free device range when needed).
    fn create_chunk(&mut self, flags: u64, want: u64) -> Result<()> {
        self.new_chunk(flags, want).map(|_| ())
    }

    /// A new chunk and its block group, `flags` saying its type and profile
    /// (single, or DUP: two copies on the one device): its logical start.
    pub(crate) fn new_chunk(&mut self, flags: u64, want: u64) -> Result<u64> {
        const ALIGN: u64 = 0x10_0000;
        let copies = if flags & BLOCK_GROUP_DUP != 0 { 2 } else { 1 };
        let (_, largest) = self
            .alloc
            .dev_free
            .largest_in(0, u64::MAX)
            .ok_or(Error::NoSpace)?;
        let size = want.min(largest) / ALIGN * ALIGN;
        if size < MIN_CHUNK_SIZE {
            return Err(Error::NoSpace);
        }
        let mut phys = Vec::new();
        for _ in 0..copies {
            match self.alloc.dev_free.alloc_in(0, u64::MAX, size, ALIGN) {
                Some(p) => phys.push(p),
                None => {
                    for &p in &phys {
                        self.alloc.dev_free.insert(p, size);
                    }
                    return Err(Error::NoSpace);
                }
            }
        }
        let logical = self.alloc.logical_end().max(
            self.vol
                .chunks()
                .iter()
                .map(|c| c.logical + c.length)
                .max()
                .unwrap_or(0),
        );
        let dev_item = self.vol.sb.dev_item().ok_or(Error::Corrupt("dev item"))?;
        let chunk = ChunkItem {
            length: size,
            owner: EXTENT_TREE,
            stripe_len: 65536,
            type_: flags,
            io_align: 65536,
            io_width: 65536,
            sector_size: self.vol.sectorsize as u32,
            sub_stripes: 1,
            stripes: phys
                .iter()
                .map(|&offset| Stripe {
                    devid: dev_item.devid,
                    offset,
                })
                .collect(),
        };
        warn!(
            "btrfs: new chunk flags={:#x} logical={:#x} phys={:x?} size={:#x}",
            flags, logical, phys, size
        );
        // Make the new space usable before editing trees, so those edits can
        // allocate from it if needed.
        self.vol.register_chunk(logical, &chunk)?;
        self.alloc.bgs.insert(
            logical,
            crate::alloc_ext::BlockGroup {
                start: logical,
                len: size,
                flags,
                used: 0,
                dirty: true,
                pinned: 0,
            },
        );
        self.alloc.free.insert(logical, size);
        for (s, l) in self.super_stripes() {
            if s >= logical && s < logical + size {
                self.alloc.free.remove_overlap(s, l);
            }
        }
        self.alloc.fst_touched.insert(logical, size);
        self.alloc.dev_used_delta += (size * copies) as i64;

        let chunk_key = Key::new(FIRST_CHUNK_TREE_OBJECTID, CHUNK_ITEM_KEY, logical);
        let chunk_data = chunk.encode(&dev_item.uuid);
        let dev_ext = DevExtent {
            chunk_offset: logical,
            length: size,
        };
        let chunk_tree_uuid = self.vol.chunk_tree_uuid;
        {
            let mut t = self.tree();
            t.insert(CHUNK_TREE, chunk_key, &chunk_data)?;
            for &p in &phys {
                t.insert(
                    DEV_TREE,
                    Key::new(dev_item.devid, DEV_EXTENT_KEY, p),
                    &dev_ext.encode(&chunk_tree_uuid),
                )?;
            }
            t.insert(
                EXTENT_TREE,
                Key::new(logical, BLOCK_GROUP_ITEM_KEY, size),
                &BlockGroupItem { used: 0, flags }.encode(),
            )?;
        }
        if flags & BLOCK_GROUP_SYSTEM != 0 {
            self.append_sys_chunk(&chunk_key, &chunk_data)?;
        }
        self.sb_dirty = true;
        self.apply_pending()?;
        Ok(logical)
    }

    fn append_sys_chunk(&mut self, key: &Key, chunk_data: &[u8]) -> Result<()> {
        let cur = get_u32(&self.vol.sb.raw, sb::OFF_SYS_CHUNK_ARRAY_SIZE) as usize;
        let need = KEY_SIZE + chunk_data.len();
        if cur + need > sb::SYS_CHUNK_ARRAY_LEN {
            return Err(Error::NoSpace);
        }
        let base = sb::OFF_SYS_CHUNK_ARRAY + cur;
        key.write(&mut self.vol.sb.raw, base);
        self.vol.sb.raw[base + KEY_SIZE..base + need].copy_from_slice(chunk_data);
        put_u32(
            &mut self.vol.sb.raw,
            sb::OFF_SYS_CHUNK_ARRAY_SIZE,
            (cur + need) as u32,
        );
        Ok(())
    }

    /// Reserve space ahead of a mutating operation.
    pub(crate) fn prepare_mutation(&mut self) -> Result<()> {
        self.prepare_with(OP_RESERVE_BLOCKS + GLOBAL_RESERVE_BLOCKS)
    }

    /// [`Self::prepare_mutation`] for an operation that frees space: it may
    /// use the global reserve, so that a full volume can still be emptied.
    pub(crate) fn prepare_release(&mut self) -> Result<()> {
        self.prepare_with(GLOBAL_RESERVE_BLOCKS / 2)
    }

    fn prepare_with(&mut self, blocks: u64) -> Result<()> {
        self.begin_write()?;
        self.ensure_system_space()?;
        self.ensure_metadata_space()?;
        self.apply_pending()?;
        let need = blocks * self.vol.nodesize as u64;
        if self.alloc.meta_free() < need {
            self.reclaim_pinned(BLOCK_GROUP_METADATA)?;
            if self.alloc.meta_free() < need {
                return Err(Error::NoSpace);
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------------
    // Inodes
    // ------------------------------------------------------------------

    pub fn read_inode(&mut self, ino: u64) -> Result<InodeItem> {
        let mut t = self.tree();
        let data = t
            .get(rt(ino), Key::new(ob(ino), INODE_ITEM_KEY, 0))?
            .ok_or(Error::NotFound)?;
        InodeItem::parse(&data).ok_or(Error::Corrupt("inode item"))
    }

    pub(crate) fn write_inode(&mut self, ino: u64, inode: &InodeItem) -> Result<()> {
        let enc = inode.encode();
        let mut t = self.tree();
        t.update_in_place(rt(ino), Key::new(ob(ino), INODE_ITEM_KEY, 0), |d| {
            d[..INODE_ITEM_LEN].copy_from_slice(&enc)
        })
    }

    pub fn stat(&mut self, ino: u64) -> Result<InodeStat> {
        let i = self.read_inode(ino)?;
        Ok(InodeStat {
            ino,
            kind: i.kind(),
            mode: i.mode,
            nlink: i.nlink,
            uid: i.uid,
            gid: i.gid,
            size: i.size,
            nbytes: i.nbytes,
            rdev: i.rdev,
            atime: i.atime,
            mtime: i.mtime,
            ctime: i.ctime,
            otime: i.otime,
            flags: i.flags,
        })
    }

    pub fn set_attr(
        &mut self,
        ino: u64,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        atime: Option<(u64, u32)>,
        mtime: Option<(u64, u32)>,
    ) -> Result<()> {
        self.begin_write()?;
        self.check_subvol_writable(ino)?;
        self.qgroup_reserve_meta(ino)?;
        let mut inode = self.read_inode(ino)?;
        if let Some(mode) = mode {
            // Keep the file-type bits.
            inode.mode = (inode.mode & S_IFMT) | (mode & !S_IFMT);
        }
        if let Some(uid) = uid {
            inode.uid = uid;
        }
        if let Some(gid) = gid {
            inode.gid = gid;
        }
        if let Some(t) = atime {
            inode.atime = t;
        }
        if let Some(t) = mtime {
            inode.mtime = t;
        }
        inode.ctime = self.now();
        self.write_inode(ino, &inode)?;
        self.commit(false)
    }

    /// A read moved `ino`'s access time to `t` (`touch_atime()`): unlike
    /// [`Self::set_attr`] the change time stays.
    pub fn touch_atime(&mut self, ino: u64, t: (u64, u32)) -> Result<()> {
        self.begin_write()?;
        // Over a qgroup limit the access time stays, as Linux's
        // `touch_atime` gives up when it cannot start a transaction.
        if self.qgroup_reserve_meta(ino).is_err() || self.check_subvol_writable(ino).is_err() {
            return Ok(());
        }
        let mut inode = self.read_inode(ino)?;
        inode.atime = t;
        self.write_inode(ino, &inode)?;
        self.commit(false)
    }

    // ------------------------------------------------------------------
    // Directories
    // ------------------------------------------------------------------

    pub fn lookup(&mut self, dir: u64, name: &(impl AsRef<[u8]> + ?Sized)) -> Result<u64> {
        let name = check_name(name)?;
        let hash = crate::crc::name_hash(name);
        let mut t = self.tree();
        let item = t.get(rt(dir), Key::new(ob(dir), DIR_ITEM_KEY, hash))?;
        let item = match item {
            Some(i) => i,
            None => {
                // Distinguish "no such entry" from "not a directory".
                let inode = self.read_inode(dir)?;
                if inode.kind() != FileKind::Dir {
                    return Err(Error::NotDir);
                }
                return Err(Error::NotFound);
            }
        };
        for (_, entry) in parse_dir_entries(&item) {
            if entry.name == name {
                return subvol::entry_target(dir, &entry.location);
            }
        }
        Err(Error::NotFound)
    }

    pub fn readdir(&mut self, dir: u64) -> Result<Vec<DirEntry>> {
        let inode = self.read_inode(dir)?;
        if inode.kind() != FileKind::Dir {
            return Err(Error::NotDir);
        }
        let mut out = Vec::new();
        let mut t = self.tree();
        t.iter_from(rt(dir), Key::new(ob(dir), DIR_INDEX_KEY, 0), |key, data| {
            if key.objectid != ob(dir) || key.item_type != DIR_INDEX_KEY {
                return Ok(false);
            }
            for (_, e) in parse_dir_entries(data) {
                let Ok(ino) = subvol::entry_target(dir, &e.location) else {
                    continue;
                };
                if !is_component_name(&e.name) {
                    warn!(
                        "btrfs: dir {}: an entry name that is no path component is left out: {:x?}",
                        dir, e.name
                    );
                    continue;
                }
                out.push(DirEntry {
                    ino,
                    name: String::from_utf8_lossy(&e.name).into_owned(),
                    name_bytes: e.name.clone(),
                    kind: match e.dir_type {
                        FT_DIR => FileKind::Dir,
                        FT_SYMLINK => FileKind::Symlink,
                        FT_CHRDEV => FileKind::CharDevice,
                        FT_BLKDEV => FileKind::BlockDevice,
                        FT_FIFO => FileKind::Fifo,
                        FT_SOCK => FileKind::Socket,
                        _ => FileKind::Regular,
                    },
                });
            }
            Ok(true)
        })?;
        Ok(out)
    }

    fn dir_is_empty(&mut self, dir: u64) -> Result<bool> {
        let mut empty = true;
        let mut t = self.tree();
        t.iter_from(rt(dir), Key::new(ob(dir), DIR_ITEM_KEY, 0), |key, _| {
            if key.objectid == ob(dir)
                && (key.item_type == DIR_ITEM_KEY || key.item_type == DIR_INDEX_KEY)
            {
                empty = false;
            }
            Ok(false)
        })?;
        Ok(empty)
    }

    fn next_dir_index(&mut self, dir: u64) -> Result<u64> {
        let mut t = self.tree();
        match t.prev_item(rt(dir), Key::new(ob(dir), DIR_INDEX_KEY, u64::MAX))? {
            Some((key, _)) if key.objectid == ob(dir) && key.item_type == DIR_INDEX_KEY => {
                Ok(key.offset + 1)
            }
            _ => Ok(2),
        }
    }

    /// Add name → ino entries (DIR_ITEM, DIR_INDEX, INODE_REF) and grow the
    /// parent size. Does not touch nlink.
    fn add_entry(&mut self, dir: u64, name: &[u8], ino: u64, dir_type: u8) -> Result<u64> {
        if rt(dir) != rt(ino) {
            return Err(Error::CrossDevice);
        }
        let index = self.next_dir_index(dir)?;
        let generation = self.vol.transid;
        let tr = rt(dir);
        let entry = DirEntryRaw {
            location: Key::new(ob(ino), INODE_ITEM_KEY, 0),
            transid: generation,
            dir_type,
            name: name.to_vec(),
            data: Vec::new(),
        };
        let enc = entry.encode();
        let hash = crate::crc::name_hash(name);
        // A directory entry is three items that only make sense together. Any
        // of the three inserts can fail -- with NoSpace once metadata is
        // genuinely exhausted, since a leaf split needs a tree block -- so a
        // failed one is undone before returning. Without this, a create that
        // ran out of space left a DIR_ITEM with no DIR_INDEX and no
        // INODE_REF: `btrfs check` reports it as `unresolved ref ... no dir
        // index, no inode ref`, and the name is neither usable nor
        // removable. Unwinding only ever shrinks or deletes items that were
        // just written, which never needs an allocation of its own.
        {
            let dir_key = Key::new(ob(dir), DIR_ITEM_KEY, hash);
            let ref_key = Key::new(ob(ino), INODE_REF_KEY, ob(dir));
            let index_key = Key::new(ob(dir), DIR_INDEX_KEY, index);
            let ref_entry = encode_inode_ref(index, name);
            let extref = self.vol.sb.incompat_flags() & INCOMPAT_EXTENDED_IREF != 0;

            let mut t = self.tree();
            // DIR_ITEM (append on hash collision).
            let dir_item_was = t.get(tr, dir_key)?;
            match &dir_item_was {
                Some(existing) => {
                    let mut grown = existing.clone();
                    grown.extend_from_slice(&enc);
                    t.set_item(tr, dir_key, &grown)?;
                }
                None => t.insert(tr, dir_key, &enc)?,
            }
            // DIR_INDEX.
            if let Err(e) = t.insert(tr, index_key, &enc) {
                undo_item(&mut t, tr, dir_key, dir_item_was.as_deref());
                return Err(e);
            }
            // INODE_REF.
            let inode_ref_was = match t.get(tr, ref_key) {
                Ok(v) => v,
                Err(e) => {
                    let _ = t.delete(tr, index_key);
                    undo_item(&mut t, tr, dir_key, dir_item_was.as_deref());
                    return Err(e);
                }
            };
            let room = t.leaf_capacity() - ITEM_SIZE;
            let wrote_ref = match &inode_ref_was {
                // A name that no longer fits the item of its directory goes
                // in an extended ref of its own, as Linux does on volumes
                // with `extended-iref` (btrfs/272: thousands of links).
                Some(existing) if existing.len() + ref_entry.len() > room && extref => {
                    let key = Key::new(ob(ino), INODE_EXTREF_KEY, extref_hash(ob(dir), name));
                    let entry = encode_inode_extref(ob(dir), index, name);
                    match t.get(tr, key) {
                        Ok(Some(mut v)) if v.len() + entry.len() <= room => {
                            v.extend_from_slice(&entry);
                            t.set_item(tr, key, &v)
                        }
                        Ok(Some(_)) => Err(Error::Invalid),
                        Ok(None) => t.insert(tr, key, &entry),
                        Err(e) => Err(e),
                    }
                }
                Some(existing) if existing.len() + ref_entry.len() > room => Err(Error::Invalid),
                Some(existing) => {
                    let mut grown = existing.clone();
                    grown.extend_from_slice(&ref_entry);
                    t.set_item(tr, ref_key, &grown)
                }
                None => t.insert(tr, ref_key, &ref_entry),
            };
            if let Err(e) = wrote_ref {
                let _ = t.delete(tr, index_key);
                undo_item(&mut t, tr, dir_key, dir_item_was.as_deref());
                return Err(e);
            }
        }
        // Directory size grows by name_len for each of DIR_ITEM and DIR_INDEX.
        let mut parent = self.read_inode(dir)?;
        parent.size += 2 * name.len() as u64;
        let now = self.now();
        parent.mtime = now;
        parent.ctime = now;
        self.write_inode(dir, &parent)?;
        Ok(index)
    }

    /// Remove the entries for `name` from `dir`; returns (ino, dir_type).
    fn remove_entry(&mut self, dir: u64, name: &[u8]) -> Result<(u64, u8)> {
        let hash = crate::crc::name_hash(name);
        let tr = rt(dir);
        let dir_key = Key::new(ob(dir), DIR_ITEM_KEY, hash);
        let (ino, dir_type) = {
            let mut t = self.tree();
            let item = t.get(tr, dir_key)?.ok_or(Error::NotFound)?;
            let entries = parse_dir_entries(&item);
            let found = entries
                .iter()
                .find(|(_, e)| e.name == name)
                .ok_or(Error::NotFound)?;
            let (range, entry) = (found.0.clone(), found.1.clone());
            if entries.len() == 1 {
                t.delete(tr, dir_key)?;
            } else {
                let mut rest = Vec::with_capacity(item.len() - range.len());
                rest.extend_from_slice(&item[..range.start]);
                rest.extend_from_slice(&item[range.end..]);
                t.set_item(tr, dir_key, &rest)?;
            }
            (subvol::entry_target(dir, &entry.location)?, entry.dir_type)
        };
        // INODE_REF (find the index there, then drop the DIR_INDEX).
        let ref_key = Key::new(ob(ino), INODE_REF_KEY, ob(dir));
        let mut index = None;
        {
            let mut t = self.tree();
            if let Some(item) = t.get(tr, ref_key)? {
                let refs = parse_inode_refs(&item);
                if let Some((range, idx, _)) = refs.iter().find(|(_, _, n)| n == name) {
                    index = Some(*idx);
                    if refs.len() == 1 {
                        t.delete(tr, ref_key)?;
                    } else {
                        let mut rest = Vec::with_capacity(item.len() - range.len());
                        rest.extend_from_slice(&item[..range.start]);
                        rest.extend_from_slice(&item[range.end..]);
                        t.set_item(tr, ref_key, &rest)?;
                    }
                }
            }
            if index.is_none() {
                // An extended ref (a name that did not fit the ref item).
                let key = Key::new(ob(ino), INODE_EXTREF_KEY, extref_hash(ob(dir), name));
                if let Some(item) = t.get(tr, key)? {
                    let refs = parse_inode_extrefs(&item);
                    if let Some((range, _, idx, _)) =
                        refs.iter().find(|(_, p, _, n)| *p == ob(dir) && n == name)
                    {
                        index = Some(*idx);
                        if refs.len() == 1 {
                            t.delete(tr, key)?;
                        } else {
                            let mut rest = Vec::with_capacity(item.len() - range.len());
                            rest.extend_from_slice(&item[..range.start]);
                            rest.extend_from_slice(&item[range.end..]);
                            t.set_item(tr, key, &rest)?;
                        }
                    }
                }
            }
        }
        let index = match index {
            Some(i) => Some(i),
            None => {
                // Fallback: scan DIR_INDEX items for the name.
                let mut found = None;
                let mut t = self.tree();
                t.iter_from(tr, Key::new(ob(dir), DIR_INDEX_KEY, 0), |key, data| {
                    if key.objectid != ob(dir) || key.item_type != DIR_INDEX_KEY {
                        return Ok(false);
                    }
                    for (_, e) in parse_dir_entries(data) {
                        if e.name == name {
                            found = Some(key.offset);
                            return Ok(false);
                        }
                    }
                    Ok(true)
                })?;
                found
            }
        };
        if let Some(index) = index {
            let mut t = self.tree();
            match t.delete(tr, Key::new(ob(dir), DIR_INDEX_KEY, index)) {
                Ok(()) | Err(Error::NotFound) => {}
                Err(e) => return Err(e),
            }
        }
        let mut parent = self.read_inode(dir)?;
        parent.size = parent.size.saturating_sub(2 * name.len() as u64);
        let now = self.now();
        parent.mtime = now;
        parent.ctime = now;
        self.write_inode(dir, &parent)?;
        Ok((ino, dir_type))
    }

    // ------------------------------------------------------------------
    // Create / link / unlink / rename
    // ------------------------------------------------------------------

    pub fn create(
        &mut self,
        dir: u64,
        name: &(impl AsRef<[u8]> + ?Sized),
        kind: FileKind,
        mode: u32,
        rdev: u64,
    ) -> Result<u64> {
        let name = check_name(name)?;
        self.prepare_mutation()?;
        let parent = self.read_inode(dir)?;
        if parent.kind() != FileKind::Dir {
            return Err(Error::NotDir);
        }
        self.check_subvol_writable(dir)?;
        self.qgroup_reserve_meta(dir)?;
        if self.lookup_raw(dir, name)?.is_some() {
            return Err(Error::Exists);
        }
        let tr = rt(dir);
        let obj = self.next_ino_of(tr)?;
        if obj >= LAST_FREE_OBJECTID || obj >= 1 << subvol::SUBVOL_SHIFT {
            return Err(Error::NoSpace);
        }
        self.next_ino.insert(tr, obj + 1);
        let ino = ino_handle(tr, obj);
        let now = self.now();
        // Without checksums (this driver writes in place), but not
        // NODATACOW: that one is `chattr +C`, the user's to set, and what
        // `lsattr` shows as `C` (btrfs/264).
        let flags = if kind == FileKind::Regular {
            INODE_NODATASUM
        } else {
            0
        };
        // What the directory says of compression and of copy-on-write, its
        // files and directories say too (Linux's `btrfs_inherit_iflags`).
        let flags = flags | parent.flags & (flags::INODE_COMPRESS | flags::INODE_NOCOMPRESS);
        let flags = if parent.flags & INODE_NODATACOW != 0 {
            flags
                | INODE_NODATACOW
                | if kind == FileKind::Regular {
                    INODE_NODATASUM
                } else {
                    0
                }
        } else {
            flags
        };
        let inode = InodeItem {
            generation: self.vol.transid,
            transid: self.vol.transid,
            size: 0,
            nbytes: 0,
            block_group: 0,
            nlink: 1,
            uid: 0,
            gid: 0,
            mode: kind.mode_bits() | (mode & !S_IFMT),
            rdev,
            flags,
            sequence: 0,
            atime: now,
            ctime: now,
            mtime: now,
            otime: now,
        };
        {
            let mut t = self.tree();
            if let Err(e) = t.insert(tr, Key::new(obj, INODE_ITEM_KEY, 0), &inode.encode()) {
                self.next_ino.insert(tr, obj);
                return Err(e);
            }
        }
        // An inode with no name is an orphan `btrfs check` reports and
        // nothing can reach or delete; drop it if the entry does not land.
        if let Err(e) = self.add_entry(dir, name, ino, kind.dir_type()) {
            {
                let mut t = self.tree();
                let _ = t.delete(tr, Key::new(obj, INODE_ITEM_KEY, 0));
            }
            self.next_ino.insert(tr, obj);
            return Err(e);
        }
        if matches!(kind, FileKind::Regular | FileKind::Dir) {
            self.inherit_props(dir, ino)?;
        }
        self.commit(false)?;
        Ok(ino)
    }

    pub fn symlink(
        &mut self,
        dir: u64,
        name: &(impl AsRef<[u8]> + ?Sized),
        target: &[u8],
    ) -> Result<u64> {
        if target.is_empty()
            || target.len() as u64 > MAX_SYMLINK_LEN
            || target.len() + FILE_EXTENT_HDR_LEN + ITEM_SIZE > self.vol.nodesize - HEADER_SIZE
        {
            return Err(Error::Invalid);
        }
        let ino = self.create(dir, name, FileKind::Symlink, 0o777, 0)?;
        let ext = FileExtent::encode_inline(self.vol.transid, target);
        {
            let mut t = self.tree();
            t.insert(rt(ino), Key::new(ob(ino), EXTENT_DATA_KEY, 0), &ext)?;
        }
        let mut inode = self.read_inode(ino)?;
        inode.size = target.len() as u64;
        inode.nbytes = target.len() as u64;
        self.write_inode(ino, &inode)?;
        self.commit(false)?;
        Ok(ino)
    }

    /// Splice `data` into a symlink's target at `offset` (the rcore-fs VFS
    /// creates symlinks empty and fills the target through `write_at`).
    pub fn write_symlink(&mut self, ino: u64, offset: u64, data: &[u8]) -> Result<usize> {
        self.prepare_mutation()?;
        let mut inode = self.read_inode(ino)?;
        if inode.kind() != FileKind::Symlink {
            return Err(Error::Invalid);
        }
        if inode.size > MAX_SYMLINK_LEN {
            return Err(Error::Corrupt("symlink too long"));
        }
        let mut target = alloc::vec![0u8; inode.size as usize];
        self.read(ino, 0, &mut target)?;
        let end = offset as usize + data.len();
        if end > MAX_NAME_LEN * 16 {
            return Err(Error::Invalid);
        }
        if end > target.len() {
            target.resize(end, 0);
        }
        target[offset as usize..end].copy_from_slice(data);
        let enc = FileExtent::encode_inline(self.vol.transid, &target);
        {
            let mut t = self.tree();
            t.set_item(rt(ino), Key::new(ob(ino), EXTENT_DATA_KEY, 0), &enc)?;
        }
        inode.size = target.len() as u64;
        inode.nbytes = target.len() as u64;
        let now = self.now();
        inode.mtime = now;
        inode.ctime = now;
        self.write_inode(ino, &inode)?;
        self.commit(false)?;
        Ok(data.len())
    }

    pub fn read_link(&mut self, ino: u64) -> Result<Vec<u8>> {
        let inode = self.read_inode(ino)?;
        if inode.kind() != FileKind::Symlink {
            return Err(Error::Invalid);
        }
        if inode.size > MAX_SYMLINK_LEN {
            return Err(Error::Corrupt("symlink too long"));
        }
        let mut buf = alloc::vec![0u8; inode.size as usize];
        let n = self.read(ino, 0, &mut buf)?;
        buf.truncate(n);
        Ok(buf)
    }

    /// Parent directory of `ino`: the offset of its first INODE_REF item
    /// (btrfs keys back-references as `(ino, INODE_REF, parent_dir)`). The
    /// subvolume root refers to itself, so the parent of `/` is `/`.
    pub fn parent(&mut self, ino: u64) -> Result<u64> {
        if let Some(up) = self.subvol_parent(ino)? {
            return Ok(up);
        }
        let mut parent = None;
        let mut t = self.tree();
        t.iter_from(rt(ino), Key::new(ob(ino), INODE_REF_KEY, 0), |k, _| {
            if k.objectid == ob(ino) && k.item_type == INODE_REF_KEY {
                parent = Some(ino_handle(rt(ino), k.offset));
            }
            Ok(false)
        })?;
        parent.ok_or(Error::NotFound)
    }

    pub fn link(&mut self, dir: u64, name: &(impl AsRef<[u8]> + ?Sized), ino: u64) -> Result<()> {
        let name = check_name(name)?;
        self.prepare_mutation()?;
        let mut inode = self.read_inode(ino)?;
        if inode.kind() == FileKind::Dir {
            return Err(Error::IsDir);
        }
        self.check_subvol_writable(dir)?;
        self.qgroup_reserve_meta(dir)?;
        if self.lookup_raw(dir, name)?.is_some() {
            return Err(Error::Exists);
        }
        self.add_entry(dir, name, ino, inode.kind().dir_type())?;
        // An open file with no name (an `O_TMPFILE`, or one unlinked while
        // open) that gets one again is no longer an orphan.
        if inode.nlink == 0 && self.orphans.remove(&ino) {
            match self
                .tree()
                .delete(rt(ino), Key::new(ORPHAN_OBJECTID, ORPHAN_ITEM_KEY, ob(ino)))
            {
                Ok(()) | Err(Error::NotFound) => {}
                Err(e) => return Err(e),
            }
        }
        inode.nlink += 1;
        inode.ctime = self.now();
        self.write_inode(ino, &inode)?;
        self.commit(false)
    }

    pub fn unlink(&mut self, dir: u64, name: &(impl AsRef<[u8]> + ?Sized)) -> Result<()> {
        let name = check_name(name)?;
        self.prepare_release()?;
        self.check_subvol_writable(dir)?;
        let ino = self.lookup_raw(dir, name)?.ok_or(Error::NotFound)?;
        if rt(ino) != rt(dir) {
            // `rmdir` of an empty subvolume deletes it, as Linux's
            // `btrfs_rmdir` does.
            if !self.dir_is_empty(ino)? {
                return Err(Error::NotEmpty);
            }
            return self.subvol_delete_entry(dir, name, rt(ino));
        }
        let mut inode = self.read_inode(ino)?;
        if inode.kind() == FileKind::Dir && !self.dir_is_empty(ino)? {
            return Err(Error::NotEmpty);
        }
        self.remove_entry(dir, name)?;
        if inode.nlink > 1 {
            inode.nlink -= 1;
            inode.ctime = self.now();
            self.write_inode(ino, &inode)?;
        } else {
            self.drop_last_link(ino, &inode)?;
        }
        self.commit(false)
    }

    /// The caller has `ino` open (`true`) or no longer (`false`). An inode
    /// that loses its last name while open stays, with no link and an
    /// orphan item, until it is let go here: `fstat` and I/O through an
    /// open descriptor keep working, as on Linux (generic/035).
    pub fn set_open(&mut self, ino: u64, open: bool) -> Result<()> {
        if open {
            self.open_inodes.insert(ino);
            return Ok(());
        }
        self.open_inodes.remove(&ino);
        if !self.orphans.contains(&ino) || self.read_only {
            return Ok(());
        }
        // Freeing the inode frees space: it may use the global reserve, or
        // a full volume could never get back what an unlinked file held
        // (generic/735). Refused, the orphan stays for the next try.
        self.prepare_release()?;
        self.orphans.remove(&ino);
        self.reap_orphan(ino)?;
        self.commit(false)
    }

    /// Ask `f` whether an inode is open when it loses its last name; the
    /// caller then reports each last close with `set_open(ino, false)`.
    pub fn set_open_check(&mut self, f: alloc::boxed::Box<dyn Fn(u64) -> bool + Send + Sync>) {
        self.open_check = Some(f);
    }

    /// Whether `ino` has lost its last name and waits for its last close.
    pub fn is_orphan(&self, ino: u64) -> bool {
        self.orphans.contains(&ino)
    }

    fn drop_last_link(&mut self, ino: u64, inode: &InodeItem) -> Result<()> {
        let open =
            self.open_inodes.contains(&ino) || self.open_check.as_ref().is_some_and(|f| f(ino));
        if !open {
            return self.purge_inode(ino, inode);
        }
        let mut i = inode.clone();
        i.nlink = 0;
        i.ctime = self.now();
        self.write_inode(ino, &i)?;
        let mut t = self.tree();
        match t.insert(
            rt(ino),
            Key::new(ORPHAN_OBJECTID, ORPHAN_ITEM_KEY, ob(ino)),
            &[],
        ) {
            Ok(()) | Err(Error::Exists) => {}
            Err(e) => return Err(e),
        }
        self.orphans.insert(ino);
        Ok(())
    }

    fn reap_orphan(&mut self, ino: u64) -> Result<()> {
        let mut t = self.tree();
        match t.delete(rt(ino), Key::new(ORPHAN_OBJECTID, ORPHAN_ITEM_KEY, ob(ino))) {
            Ok(()) | Err(Error::NotFound) => {}
            Err(e) => return Err(e),
        }
        match self.read_inode(ino) {
            Ok(inode) if inode.nlink == 0 => self.purge_inode(ino, &inode),
            Ok(_) | Err(Error::NotFound) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Orphans a previous mount left (it ended with them open): gone now,
    /// as Linux's orphan cleanup does at mount.
    fn reap_left_orphans(&mut self) -> Result<()> {
        let mut left = Vec::new();
        for root in self.subvolume_ids()? {
            self.tree().iter_from(
                root,
                Key::new(ORPHAN_OBJECTID, ORPHAN_ITEM_KEY, 0),
                |k, _| {
                    if k.objectid != ORPHAN_OBJECTID || k.item_type != ORPHAN_ITEM_KEY {
                        return Ok(false);
                    }
                    left.push(ino_handle(root, k.offset));
                    Ok(true)
                },
            )?;
        }
        if left.is_empty() {
            return Ok(());
        }
        // As in `set_open`: freeing may use the global reserve, or a full
        // volume with an orphan would not mount (ENOSPC).
        self.prepare_release()?;
        for ino in left {
            self.reap_orphan(ino)?;
        }
        self.commit(true)
    }

    /// Remove every item belonging to `ino`, freeing its data extents.
    fn purge_inode(&mut self, ino: u64, _inode: &InodeItem) -> Result<()> {
        // Collect all keys of this object plus the extents to free.
        let mut keys = Vec::new();
        let mut extents = Vec::new();
        {
            let mut t = self.tree();
            t.iter_from(rt(ino), Key::new(ob(ino), 0, 0), |key, data| {
                if key.objectid != ob(ino) {
                    return Ok(false);
                }
                keys.push(*key);
                if key.item_type == EXTENT_DATA_KEY {
                    if let Some(FileExtent::Regular {
                        disk_bytenr,
                        disk_num_bytes,
                        offset,
                        ..
                    }) = FileExtent::parse(data)
                    {
                        if disk_bytenr != 0 {
                            extents.push((
                                disk_bytenr,
                                disk_num_bytes,
                                key.offset.wrapping_sub(offset),
                            ));
                        }
                    }
                }
                Ok(true)
            })?;
        }
        for key in keys {
            let mut t = self.tree();
            t.delete(rt(ino), key)?;
        }
        for (bytenr, len, backref) in extents {
            self.drop_data_ref(bytenr, len, ino, backref)?;
        }
        self.apply_pending()
    }

    /// `renameat2(RENAME_EXCHANGE)`: `dir_a/name_a` and `dir_b/name_b`,
    /// both there, trade what they name. Three renames under the one lock
    /// the caller holds, through a name nothing else can see in between.
    pub fn exchange(
        &mut self,
        dir_a: u64,
        name_a: &(impl AsRef<[u8]> + ?Sized),
        dir_b: u64,
        name_b: &(impl AsRef<[u8]> + ?Sized),
    ) -> Result<()> {
        let (name_a, name_b) = (name_a.as_ref(), name_b.as_ref());
        let a = self.lookup(dir_a, name_a)?;
        self.lookup(dir_b, name_b)?;
        if dir_a == dir_b && name_a == name_b {
            return Ok(());
        }
        let tmp = alloc::format!(".~exchange~{}", a);
        if self.lookup(dir_b, tmp.as_bytes()).is_ok() {
            return Err(Error::Exists);
        }
        self.rename(dir_a, name_a, dir_b, tmp.as_bytes())?;
        if let Err(e) = self.rename(dir_b, name_b, dir_a, name_a) {
            let _ = self.rename(dir_b, tmp.as_bytes(), dir_a, name_a);
            return Err(e);
        }
        self.rename(dir_b, tmp.as_bytes(), dir_b, name_b)
    }

    pub fn rename(
        &mut self,
        old_dir: u64,
        old_name: &(impl AsRef<[u8]> + ?Sized),
        new_dir: u64,
        new_name: &(impl AsRef<[u8]> + ?Sized),
    ) -> Result<()> {
        let old_name = check_name(old_name)?;
        let new_name = check_name(new_name)?;
        self.prepare_mutation()?;
        let ino = self.lookup_raw(old_dir, old_name)?.ok_or(Error::NotFound)?;
        if old_dir == new_dir && old_name == new_name {
            return Ok(());
        }
        self.check_subvol_writable(old_dir)?;
        self.check_subvol_writable(new_dir)?;
        self.qgroup_reserve_meta(new_dir)?;
        // Replace an existing destination (like rename(2)).
        if let Some(existing) = self.lookup_raw(new_dir, new_name)? {
            if existing == ino {
                return Ok(());
            }
            let target = self.read_inode(existing)?;
            if target.kind() == FileKind::Dir && !self.dir_is_empty(existing)? {
                return Err(Error::NotEmpty);
            }
            self.remove_entry(new_dir, new_name)?;
            if target.nlink > 1 {
                let mut t2 = target.clone();
                t2.nlink -= 1;
                self.write_inode(existing, &t2)?;
            } else {
                self.drop_last_link(existing, &target)?;
            }
        }
        // Write the new name first and only then drop the old one. Adding is
        // the step that can fail -- NoSpace, once metadata is exhausted --
        // and `add_entry` leaves nothing behind when it does, so the file
        // keeps the name it had. The other order lost the file outright: the
        // old name was already gone, and putting it back needed the very
        // space that had just run out. Removing an entry only deletes items,
        // so it cannot fail for want of space.
        let dir_type = self.read_inode(ino)?.kind().dir_type();
        self.add_entry(new_dir, new_name, ino, dir_type)?;
        if let Err(e) = self.remove_entry(old_dir, old_name) {
            let _ = self.remove_entry(new_dir, new_name);
            return Err(e);
        }
        let mut inode = self.read_inode(ino)?;
        inode.ctime = self.now();
        self.write_inode(ino, &inode)?;
        self.commit(false)
    }

    fn lookup_raw(&mut self, dir: u64, name: &[u8]) -> Result<Option<u64>> {
        let hash = crate::crc::name_hash(name);
        let mut t = self.tree();
        if let Some(item) = t.get(rt(dir), Key::new(ob(dir), DIR_ITEM_KEY, hash))? {
            for (_, entry) in parse_dir_entries(&item) {
                if entry.name == name {
                    return subvol::entry_target(dir, &entry.location).map(Some);
                }
            }
        }
        Ok(None)
    }

    // ------------------------------------------------------------------
    // File data
    // ------------------------------------------------------------------

    /// All file extents of `ino` overlapping `[start, end)` as
    /// (file_offset, extent).
    /// `fallocate(FALLOC_FL_PUNCH_HOLE)`: `[offset, offset + len)` reads
    /// as zeros, its whole sectors become a hole and give their space back
    /// when nothing else maps it (a shared extent stays for its other
    /// sharers); the size stays. `Unsupported` (nothing changed) for an
    /// inline extent in the range.
    pub fn punch_hole(&mut self, ino: u64, offset: u64, len: u64) -> Result<()> {
        if len == 0 {
            return Ok(());
        }
        self.prepare_release()?;
        let size = self.read_inode(ino)?.size;
        let end = offset.saturating_add(len).min(size);
        if offset >= end {
            return Ok(());
        }
        let sector = self.vol.sectorsize as u64;
        let a = offset.div_ceil(sector) * sector;
        // A cut that reaches the end takes the end's partial sector too.
        let b = if end == size {
            end.div_ceil(sector) * sector
        } else {
            end / sector * sector
        };
        if a < b {
            for (file_off, ext, _) in self.extents_in_range(ino, a, b)? {
                if let FileExtent::Inline { ram_bytes, .. } = ext {
                    if file_off + ram_bytes > a {
                        return Err(Error::Unsupported("punch into an inline extent"));
                    }
                }
            }
        }
        // The partial sectors at the edges: zeros, where there are bytes.
        for (lo, hi) in [(offset, a.min(end)), (b.max(offset).max(a), end)] {
            // (An inline extent holds bytes too.)
            if lo < hi && self.holds_data(ino, lo, hi)? {
                self.write(ino, lo, &alloc::vec![0u8; (hi - lo) as usize])?;
            }
        }
        let mut inode = self.read_inode(ino)?;
        if a < b {
            self.unmap_range(ino, &mut inode, a, b)?;
            self.insert_hole(ino, a, b)?;
        }
        let now = self.now();
        inode.mtime = now;
        inode.ctime = now;
        self.write_inode(ino, &inode)?;
        self.commit(false)
    }

    /// Where `[logical, logical + len)` of the volume is on its device:
    /// runs of (device offset, length), in order. `None` when a part of it
    /// is in more than one place (a DUP or RAID chunk): a swap file must
    /// be in one (`btrfs_swap_activate` takes single profiles only).
    pub fn device_runs(&self, logical: u64, len: u64) -> Result<Option<Vec<(u64, u64)>>> {
        let mut out = Vec::new();
        let mut done = 0;
        while done < len {
            let (stripes, avail) = self.vol.map_logical(logical + done, len - done)?;
            let [at] = stripes[..] else {
                return Ok(None);
            };
            if avail == 0 {
                return Err(Error::Corrupt("empty chunk mapping"));
            }
            out.push((at, avail));
            done += avail;
        }
        Ok(Some(out))
    }

    /// The extents of `ino` that map `[start, end)`, for `FS_IOC_FIEMAP`,
    /// neighbours that follow each other on the volume merged. The address
    /// is the volume's logical one, as Linux btrfs reports it; an inline
    /// extent has none (0). Holes are not reported.
    pub fn file_extents(&mut self, ino: u64, start: u64, end: u64) -> Result<Vec<MappedExtent>> {
        let size = self.read_inode(ino)?.size;
        let mut out = Vec::new();
        for (file_off, ext, raw) in self.extents_in_range(ino, start, end)? {
            let unwritten = prealloc::is_prealloc(&raw);
            let (len, physical, inline, compressed, shared) = match ext {
                FileExtent::Inline {
                    ram_bytes,
                    compression,
                    ..
                } => (ram_bytes, 0, true, compression != COMPRESS_NONE, false),
                FileExtent::Regular {
                    disk_bytenr,
                    offset,
                    num_bytes,
                    compression,
                    ..
                } if disk_bytenr != 0 => (
                    num_bytes,
                    disk_bytenr + offset,
                    false,
                    compression != COMPRESS_NONE,
                    self.is_shared(disk_bytenr),
                ),
                _ => continue,
            };
            if file_off + len <= start || file_off >= end {
                continue;
            }
            // Speculative room past the end is not the file's (room
            // preallocated past it is, as on Linux).
            let eof = size.div_ceil(self.vol.sectorsize as u64) * self.vol.sectorsize as u64;
            if !unwritten && file_off >= eof {
                continue;
            }
            let len = if unwritten || inline {
                len
            } else {
                len.min(eof - file_off)
            };
            // Cut at the end, it may no longer reach the range asked for: a
            // one-block query past the end got the block before it
            // (generic/225, fiemap-tester).
            if file_off + len <= start {
                continue;
            }
            match out.last_mut() {
                Some(MappedExtent {
                    logical,
                    length,
                    physical: p,
                    inline: false,
                    compressed: false,
                    shared: s,
                    unwritten: u,
                }) if !inline
                    && !compressed
                    && *s == shared
                    && *u == unwritten
                    && *logical + *length == file_off
                    && *p + *length == physical =>
                {
                    *length += len
                }
                _ => out.push(MappedExtent {
                    logical: file_off,
                    length: len,
                    physical,
                    inline,
                    compressed,
                    shared,
                    unwritten,
                }),
            }
        }
        Ok(out)
    }

    /// `lseek(SEEK_DATA)` (`data`) or `lseek(SEEK_HOLE)` from `offset`:
    /// where the next data or hole starts, or `None` (`ENXIO`) at or past
    /// the end. Data is what an extent with bytes maps (inline included);
    /// the end of the file is always a hole.
    pub fn seek_data_hole(&mut self, ino: u64, data: bool, offset: u64) -> Result<Option<u64>> {
        let size = self.read_inode(ino)?.size;
        if offset >= size {
            return Ok(None);
        }
        let mut ranges: Vec<(u64, u64)> = Vec::new();
        for (start, ext, raw) in self.extents_in_range(ino, offset, size)? {
            let end = match ext {
                FileExtent::Inline { ram_bytes, .. } => start + ram_bytes,
                // Preallocated space holds no data yet: a hole, as Linux
                // reports it (with no dirty pages over it).
                FileExtent::Regular {
                    disk_bytenr,
                    num_bytes,
                    ..
                } if disk_bytenr != 0 && !prealloc::is_prealloc(&raw) => start + num_bytes,
                _ => continue,
            };
            let end = end.min(size);
            if end <= offset || start >= end {
                continue;
            }
            match ranges.last_mut() {
                Some(last) if last.1 >= start => last.1 = last.1.max(end),
                _ => ranges.push((start, end)),
            }
        }
        if data {
            return Ok(ranges.first().map(|&(start, _)| start.max(offset)));
        }
        let mut pos = offset;
        for &(start, end) in &ranges {
            if start > pos {
                break;
            }
            pos = pos.max(end);
        }
        Ok(Some(pos.min(size)))
    }

    /// Whether a regular extent with bytes on disk maps file offset `off`
    /// (a hole or an inline extent does not).
    fn has_disk_bytes_at(&mut self, ino: u64, off: u64) -> Result<bool> {
        Ok(self
            .extents_in_range(ino, off, off + 1)?
            .iter()
            .any(|(start, ext, raw)| match ext {
                FileExtent::Regular {
                    disk_bytenr,
                    num_bytes,
                    ..
                } => {
                    *disk_bytenr != 0
                        && !prealloc::is_prealloc(raw)
                        && *start <= off
                        && off < start + num_bytes
                }
                _ => false,
            }))
    }

    pub(crate) fn extents_in_range(
        &mut self,
        ino: u64,
        start: u64,
        end: u64,
    ) -> Result<Vec<(u64, FileExtent, Vec<u8>)>> {
        let mut out = Vec::new();
        let from = {
            let mut t = self.tree();
            match t.prev_item(rt(ino), Key::new(ob(ino), EXTENT_DATA_KEY, start))? {
                Some((key, _)) if key.objectid == ob(ino) && key.item_type == EXTENT_DATA_KEY => {
                    key.offset
                }
                _ => 0,
            }
        };
        let mut t = self.tree();
        t.iter_from(
            rt(ino),
            Key::new(ob(ino), EXTENT_DATA_KEY, from),
            |key, data| {
                if key.objectid != ob(ino) || key.item_type != EXTENT_DATA_KEY || key.offset >= end
                {
                    return Ok(false);
                }
                // Skipping an item we cannot parse leaves a gap that `read`
                // fills with zeros, so an encrypted or truncated extent used
                // to read back as silent garbage. Fail the read instead.
                match FileExtent::parse(data) {
                    // Where a mapping ends in the file is `key.offset +
                    // num_bytes`, which every reader of this list computes:
                    // a sum that wraps is no extent of any file.
                    Some(FileExtent::Regular { num_bytes, .. })
                        if key.offset.checked_add(num_bytes).is_none() =>
                    {
                        return Err(Error::Corrupt("file extent end"))
                    }
                    Some(ext) => out.push((key.offset, ext, data.to_vec())),
                    None => return Err(Error::Corrupt("file extent")),
                }
                Ok(true)
            },
        )?;
        Ok(out)
    }

    pub fn read(&mut self, ino: u64, offset: u64, buf: &mut [u8]) -> Result<usize> {
        // Locate (or rebuild) this file's read-cache entry and move it to the
        // MRU slot (the vector's tail): the code below always works on
        // `read_cache.last()`. Entries predating the last volume write are
        // dropped wholesale — a CoW mutation anywhere may have relocated any
        // file's extents.
        let epoch = self.vol.write_epoch();
        self.read_cache.retain(|c| c.epoch == epoch);
        match self.read_cache.iter().position(|c| c.ino == ino) {
            Some(i) => {
                let entry = self.read_cache.remove(i);
                self.read_cache.push(entry);
            }
            None => {
                let inode = self.read_inode(ino)?;
                if inode.kind() == FileKind::Dir {
                    return Err(Error::IsDir);
                }
                if self.read_cache.len() >= READ_CACHE_FILES {
                    self.read_cache.remove(0);
                }
                self.read_cache.push(ReadCacheEntry {
                    ino,
                    epoch,
                    inode,
                    extents: Vec::new(),
                    cached_start: 0,
                    cached_end: 0,
                });
            }
        }
        let size = self.read_cache.last().unwrap().inode.size;
        if offset >= size {
            return Ok(0);
        }
        let want = (buf.len() as u64).min(size - offset) as usize;
        let buf = &mut buf[..want];
        buf.fill(0);
        let end = offset + want as u64;
        // Make `extents` complete over the requested window, doing only the
        // tree lookups that window needs. Three cases against the cached
        // complete range `[cached_start, cached_end)`:
        //
        //  * fully inside — serve straight from the cache, no lookup;
        //  * forward extension (starts inside/at the boundary, ends past it) —
        //    scan only `[cached_end, end)` and append the NEW extents. The
        //    `e.0 >= cached_end` filter is the dedup for the one extent that
        //    merely spans the boundary: by the completeness invariant it is
        //    already in the list;
        //  * a scattered jump (forward past a gap, or backward below
        //    `cached_start` — the exact shape of demand-paged `mmap`: ld.so's
        //    page faults land scattered across a library, then its ELF header
        //    is re-read at offset 0). Rebuild the list for exactly the window
        //    requested, keeping EVERY extent `extents_in_range` returns —
        //    including the one that starts before `offset` but spans into the
        //    window (that is why it does the `prev_item` probe). The old code
        //    filtered that covering extent out after clearing the list, so the
        //    window silently read back as zeros — and the stale
        //    `[0, cached_end)` claim then served later low-offset reads from
        //    the emptied list as zeros too ("Exec format error" on every
        //    desktop library on the installed btrfs root; see
        //    tests/scattered_reads.rs).
        //
        // A jump still costs work proportional to the window actually
        // requested, not to how far it is from the last one — the goal of the
        // original optimization — it just no longer lies about coverage.
        let (cs, ce) = {
            let c = self.read_cache.last().unwrap();
            (c.cached_start, c.cached_end)
        };
        if offset >= cs && end <= ce {
            // Fully cached: nothing to look up.
        } else if offset >= cs && offset <= ce {
            // Forward extension of the cached run.
            let mut found = self.extents_in_range(ino, ce, end)?;
            let c = self.read_cache.last_mut().unwrap();
            for e in found.drain(..) {
                if e.0 >= ce {
                    c.extents.push(e);
                }
            }
            c.cached_end = end;
        } else {
            // Scattered jump: rebuild for this window, keep the covering extent.
            let mut found = self.extents_in_range(ino, offset, end)?;
            let c = self.read_cache.last_mut().unwrap();
            c.extents.clear();
            c.extents.append(&mut found);
            c.cached_start = offset;
            c.cached_end = end;
        }
        // Uncompressed extents are served here, straight into `buf`, without
        // cloning anything out of the read cache. Compressed ones need
        // `&mut self` (they inflate through `self.decompressed`), which the
        // borrow on `self.read_cache` rules out, so they are set aside and
        // handled in a second pass. Compression is rare enough that paying a
        // clone for it keeps the common path allocation-free.
        let mut compressed: Vec<(u64, FileExtent, Vec<u8>)> = Vec::new();
        let cache = self.read_cache.last().unwrap();
        // The list is in file order and may hold the whole file: start at
        // the last extent that begins at or before `offset` (the one that
        // can cover it), and stop at the first past `end`, so a read costs
        // the extents it touches, not every extent read so far.
        let first = cache
            .extents
            .partition_point(|e| e.0 <= offset)
            .saturating_sub(1);
        for (file_off, ext, raw) in cache.extents[first..].iter() {
            let file_off = *file_off;
            if file_off >= end {
                break;
            }
            if ext.compression() != COMPRESS_NONE {
                compressed.push((file_off, ext.clone(), raw.clone()));
                continue;
            }
            match ext {
                FileExtent::Inline {
                    ram_bytes,
                    data_off,
                    ..
                } => {
                    let data = &raw[*data_off..];
                    let len = (*ram_bytes as usize).min(data.len());
                    // Inline extents always start at file offset 0.
                    let lo = offset.max(file_off) as usize;
                    let hi = (end as usize).min(len);
                    if lo < hi {
                        buf[lo - offset as usize..hi - offset as usize]
                            .copy_from_slice(&data[lo..hi]);
                    }
                }
                FileExtent::Regular {
                    disk_bytenr,
                    offset: ext_off,
                    num_bytes,
                    ..
                } => {
                    if *disk_bytenr == 0 || prealloc::is_prealloc(raw) {
                        continue; // hole, or preallocated: zeros
                    }
                    // Extents past the requested range can be skipped (the list
                    // covers the whole file).
                    if file_off >= end || file_off + *num_bytes <= offset {
                        continue;
                    }
                    let lo = offset.max(file_off);
                    let hi = end.min(file_off + *num_bytes);
                    if lo >= hi {
                        continue;
                    }
                    let disk = disk_bytenr + ext_off + (lo - file_off);
                    self.vol.read_logical(
                        disk,
                        &mut buf[(lo - offset) as usize..(hi - offset) as usize],
                    )?;
                }
            }
        }
        for (file_off, ext, raw) in compressed {
            self.read_compressed_extent(file_off, &ext, &raw, offset, end, buf)?;
        }
        Ok(want)
    }

    /// Copy the part of one compressed extent that falls inside
    /// `[offset, end)` into `buf` (which starts at file offset `offset`).
    fn read_compressed_extent(
        &mut self,
        file_off: u64,
        ext: &FileExtent,
        raw: &[u8],
        offset: u64,
        end: u64,
        buf: &mut [u8],
    ) -> Result<()> {
        match *ext {
            FileExtent::Inline {
                ram_bytes,
                data_off,
                compression,
            } => {
                // An inline extent is the whole file and always starts at
                // offset 0, so the decompressed buffer is indexed by file
                // offset directly. They are at most one sector, so there is
                // nothing worth caching.
                let plain = inflate(
                    compression,
                    &raw[data_off..],
                    ram_bytes,
                    self.vol.sectorsize,
                )?;
                let lo = offset.max(file_off) as usize;
                let hi = (end as usize).min(plain.len());
                if lo < hi {
                    buf[lo - offset as usize..hi - offset as usize].copy_from_slice(&plain[lo..hi]);
                }
                Ok(())
            }
            FileExtent::Regular {
                disk_bytenr,
                disk_num_bytes,
                offset: ext_off,
                num_bytes,
                ram_bytes,
                compression,
            } => {
                if disk_bytenr == 0 {
                    return Ok(()); // hole; cannot be compressed, but be safe
                }
                if file_off >= end || file_off + num_bytes <= offset {
                    return Ok(());
                }
                let lo = offset.max(file_off);
                let hi = end.min(file_off + num_bytes);
                if lo >= hi {
                    return Ok(());
                }
                // `offset` and `num_bytes` index the DECOMPRESSED extent, so
                // the whole thing has to be inflated even for a 4 KiB read.
                let epoch = self.vol.write_epoch();
                let hit = matches!(
                    &self.decompressed,
                    Some(d) if d.epoch == epoch && d.disk_bytenr == disk_bytenr
                );
                if !hit {
                    if disk_num_bytes > MAX_COMPRESSED_EXTENT {
                        return Err(Error::Corrupt("compressed extent too large"));
                    }
                    let mut raw_extent = alloc::vec![0u8; disk_num_bytes as usize];
                    self.vol.read_logical(disk_bytenr, &mut raw_extent)?;
                    let data = inflate(compression, &raw_extent, ram_bytes, self.vol.sectorsize)?;
                    self.decompressed = Some(DecompressedExtent {
                        epoch,
                        disk_bytenr,
                        data,
                    });
                }
                let plain = &self.decompressed.as_ref().unwrap().data;
                let from = (ext_off + (lo - file_off)) as usize;
                let to = from + (hi - lo) as usize;
                if to > plain.len() {
                    // The extent decompressed to less than its own item claims.
                    return Err(Error::Corrupt("short compressed extent"));
                }
                buf[(lo - offset) as usize..(hi - offset) as usize]
                    .copy_from_slice(&plain[from..to]);
                Ok(())
            }
        }
    }

    /// Allocate, zero and record one data extent for `[pos, pos+len)`.
    fn install_data_extent(
        &mut self,
        ino: u64,
        inode: &mut InodeItem,
        pos: u64,
        bytenr: u64,
        len: u64,
        skip_file_ranges: &[(u64, u64)],
    ) -> Result<()> {
        self.alloc
            .note_data_extent(bytenr, len, rt(ino), ob(ino), pos);
        let extent_start = pos;
        let extent_end = pos + len;
        let mut covered = Vec::new();
        for &(start, end) in skip_file_ranges {
            if end <= start || end <= extent_start || start >= extent_end {
                continue;
            }
            covered.push((start.max(extent_start), end.min(extent_end)));
        }
        covered.sort_unstable_by_key(|(start, _)| *start);
        let mut merged = Vec::new();
        for (start, end) in covered {
            if let Some((_, prev_end)) = merged.last_mut() {
                if start <= *prev_end {
                    *prev_end = (*prev_end).max(end);
                    continue;
                }
            }
            merged.push((start, end));
        }
        let zeros = alloc::vec![0u8; 64 * 1024];
        let mut cursor = extent_start;
        for (start, end) in merged {
            if cursor < start {
                let mut z = cursor - extent_start;
                let stop = start - extent_start;
                while z < stop {
                    let take = zeros.len().min((stop - z) as usize);
                    self.vol.write_logical(bytenr + z, &zeros[..take])?;
                    z += take as u64;
                }
            }
            cursor = cursor.max(end);
        }
        if cursor < extent_end {
            let mut z = cursor - extent_start;
            while z < len {
                let take = zeros.len().min((len - z) as usize);
                self.vol.write_logical(bytenr + z, &zeros[..take])?;
                z += take as u64;
            }
        }
        let ext = FileExtent::encode_regular(self.vol.transid, bytenr, len, 0, len);
        {
            let mut t = self.tree();
            t.insert(rt(ino), Key::new(ob(ino), EXTENT_DATA_KEY, pos), &ext)?;
        }
        inode.nbytes += len;
        self.apply_pending()
    }

    /// Make sure the file has allocated extents covering `[0, end)`; newly
    /// allocated space is zeroed on disk. Flips the inode to NODATASUM first
    /// (a structural change invalidates any pre-existing checksums) and
    /// converts inline extents to regular ones.
    ///
    /// Returns the byte offset covered by extents afterwards. On disk-full
    /// this is smaller than requested (POSIX-style short writes); the
    /// filesystem stays consistent.
    fn ensure_coverage(
        &mut self,
        ino: u64,
        inode: &mut InodeItem,
        end: u64,
        write_start: u64,
        write_end: u64,
    ) -> Result<u64> {
        let sector = self.vol.sectorsize as u64;
        let mut target = end.div_ceil(sector) * sector;
        // Current coverage: end of the last extent.
        let mut covered = 0u64;
        // Where on disk the last real extent's mapping ends: a file that
        // grows goes on right there when that space is free, so its data
        // stays one run (generic/302 counts the clone's extents against
        // its blocks: a last partial sector placed elsewhere is one more).
        let mut disk_next = None;
        let mut inline = None;
        {
            // Scan backward past any hole extents (disk_bytenr == 0) to find
            // the last *real* extent.  Holes do not constitute actual on-disk
            // coverage; counting them as coverage would cause write_extents to
            // hit a "write into hole" error for every write following a
            // truncate-up (the common ftruncate + write pattern used by apk).
            let mut search_bound = u64::MAX;
            loop {
                let result = {
                    let mut t = self.tree();
                    t.prev_item(rt(ino), Key::new(ob(ino), EXTENT_DATA_KEY, search_bound))?
                };
                match result {
                    Some((key, data))
                        if key.objectid == ob(ino) && key.item_type == EXTENT_DATA_KEY =>
                    {
                        match FileExtent::parse(&data) {
                            Some(FileExtent::Regular {
                                num_bytes,
                                disk_bytenr,
                                offset,
                                compression,
                                ..
                            }) => {
                                if disk_bytenr != 0 {
                                    covered = key
                                        .offset
                                        .checked_add(num_bytes)
                                        .ok_or(Error::Corrupt("file extent end"))?;
                                    if compression == 0 {
                                        disk_next = Some(disk_bytenr + offset + num_bytes);
                                    }
                                    break;
                                }
                                // Hole extent (disk_bytenr == 0): keep scanning
                                // backward for a real extent.
                                if key.offset == 0 {
                                    break;
                                }
                                search_bound = key.offset - 1;
                            }
                            Some(FileExtent::Inline { ram_bytes, .. }) => {
                                inline = Some(ram_bytes as usize);
                                break;
                            }
                            None => return Err(Error::Corrupt("file extent")),
                        }
                    }
                    _ => break,
                }
            }
        }
        if let Some(inline_len) = inline {
            // Inline → regular conversion must not lose data on ENOSPC:
            // reserve the whole replacement up front, and only then drop the
            // inline item.
            target = target.max((inline_len as u64).div_ceil(sector) * sector);
            if self.qgroup_would_exceed(rt(ino), target) {
                return Err(Error::QuotaExceeded);
            }
            let _ = self.ensure_data_space(target);
            let mut reserved: Vec<(u64, u64)> = Vec::new();
            let mut got_total = 0u64;
            while got_total < target {
                match self.alloc.alloc_data(target - got_total) {
                    Ok((bytenr, got)) => {
                        reserved.push((bytenr, got));
                        got_total += got;
                    }
                    Err(Error::NoSpace) => {
                        for (bytenr, got) in reserved {
                            self.alloc.unreserve_data(bytenr, got)?;
                        }
                        return Err(Error::NoSpace);
                    }
                    Err(e) => return Err(e),
                }
            }
            let mut data = alloc::vec![0u8; inline_len];
            self.read(ino, 0, &mut data)?;
            {
                let mut t = self.tree();
                t.delete(rt(ino), Key::new(ob(ino), EXTENT_DATA_KEY, 0))?;
            }
            inode.nbytes = 0;
            self.set_nodatasum(ino, inode)?;
            let mut pos = 0u64;
            let inline_skip = (0, inline_len as u64);
            let write_skip = (write_start, write_end);
            for (bytenr, got) in reserved {
                self.install_data_extent(ino, inode, pos, bytenr, got, &[inline_skip, write_skip])?;
                pos += got;
            }
            if !data.is_empty() && !self.write_extents(ino, 0, &data)? {
                return Err(Error::Corrupt("uncovered write range"));
            }
            return Ok(pos);
        }
        if covered >= target {
            return Ok(covered);
        }
        self.set_nodatasum(ino, inode)?;
        // Linux-style speculative preallocation. A naive driver records one
        // extent — and runs one synchronous metadata commit — per write(), so
        // extracting a big package in 4 KiB chunks (libarchive) costs tens of
        // thousands of tree updates and stalls for seconds. Instead, when a file
        // grows, allocate a *geometrically growing* contiguous run past the
        // requested range (up to MAX_PREALLOC) and record it as one extent. The
        // following stream of small sequential writes then lands in already
        // covered space (`covered >= target` on entry) and only writes data —
        // no per-write extent insert. The speculative tail is zeroed like any
        // freshly allocated space and sits beyond i_size until later writes fill
        // it, so reads and `btrfs check` stay correct.
        const MAX_PREALLOC: u64 = 1024 * 1024;
        let prealloc = covered.min(MAX_PREALLOC);
        // Only room past the end of the file is speculative: a write into a
        // hole inside it maps what it writes and no more, so the rest stays
        // a hole (xfstests generic/012 "hole -> data").
        let eof = inode.size.div_ceil(sector) * sector;
        let mut alloc_target = if target < eof {
            target
        } else {
            let want = covered.saturating_add((target - covered).max(prealloc));
            (want.div_ceil(sector) * sector).max(target)
        };
        // A write past the end of the data leaves what lies between as a
        // hole, as Linux does: a NO_HOLES volume needs no item for it, so
        // `SEEK_HOLE` finds it and it costs no space (generic/285). Older
        // layouts keep every byte up to the end mapped.
        // Inside the file, what lies between is a hole item there already.
        let from = if self.vol.sb.incompat_flags() & INCOMPAT_NO_HOLES != 0 || target < eof {
            covered.max(write_start / sector * sector)
        } else {
            covered
        };
        // A qgroup limit: allocate only what it leaves room for (no
        // speculative tail past it). Nothing at all is `EDQUOT`; a short run
        // is a short write, and the next one gets `EDQUOT`.
        if let Some(room) = self.qgroup_room(rt(ino)) {
            let room = room / sector * sector;
            if room == 0 {
                return Err(Error::QuotaExceeded);
            }
            alloc_target = alloc_target.min(from.saturating_add(room));
        }
        let _ = self.ensure_data_space(alloc_target.saturating_sub(from));
        // On a nearly full volume the speculative tail takes at most half
        // of what the write itself leaves free: else an append of a few
        // blocks swallows the last free space, and the next write that
        // needs a block of its own (a COW of a shared extent) finds none
        // (generic/735: 1 MiB freed, 8 KiB appended, then a 4 KiB write).
        if target >= eof && alloc_target > target {
            let end = target.div_ceil(sector) * sector;
            let spare = self
                .alloc
                .data_usable()
                .saturating_sub(end.saturating_sub(from));
            let tail = spare / 2 / sector * sector;
            alloc_target = alloc_target.min(end.saturating_add(tail)).max(target);
        }
        let mut pos = from;
        while pos < alloc_target {
            let got = match disk_next.take() {
                Some(at) if pos == covered && target >= eof => {
                    let slack = alloc_target.min(MAX_PREALLOC);
                    // Room for the next growth too, in a new chunk if need
                    // be, as Linux's allocator takes one rather than split.
                    let _ = self.ensure_data_space(alloc_target - pos + slack);
                    self.alloc.alloc_data_growing(at, alloc_target - pos, slack)
                }
                _ => self.alloc.alloc_data(alloc_target - pos),
            };
            match got {
                Ok((bytenr, got)) => {
                    // Hole items there (a grow by truncate, a clone of a
                    // hole) give way, cut where they reach past it.
                    self.unmap_range(ino, inode, pos, pos + got)?;
                    self.install_data_extent(
                        ino,
                        inode,
                        pos,
                        bytenr,
                        got,
                        &[(write_start, write_end)],
                    )?;
                    pos += got;
                }
                // Disk full: stop. The needed prefix (up to `target`) is tried
                // first since allocation starts at `covered`, so the write still
                // succeeds for whatever was covered; the speculative tail is
                // simply skipped.
                Err(Error::NoSpace) => break,
                Err(e) => return Err(e),
            }
        }
        Ok(pos)
    }

    /// Set NODATASUM on the inode, dropping any stale checksums.
    fn set_nodatasum(&mut self, ino: u64, inode: &mut InodeItem) -> Result<()> {
        // A file written with checksums (it compresses, or has compressed
        // extents) keeps them: its writes go through `csummed_write`, and a
        // preallocation, a shift or a shared extent needs none dropped
        // (btrfs/037).
        if inode.flags & INODE_NODATASUM != 0 || self.writes_csummed(ino, inode)? {
            return Ok(());
        }
        self.drop_datasum(ino, inode)
    }

    /// [`Btrfs::set_nodatasum`] even for a file written with checksums: the
    /// data is about to be written in place.
    fn drop_datasum(&mut self, ino: u64, inode: &mut InodeItem) -> Result<()> {
        if inode.flags & INODE_NODATASUM != 0 {
            return Ok(());
        }
        inode.flags |= INODE_NODATASUM;
        let extents = self.extents_in_range(ino, 0, u64::MAX)?;
        for (_, ext, _) in extents {
            if let FileExtent::Regular {
                disk_bytenr,
                disk_num_bytes,
                ..
            } = ext
            {
                if disk_bytenr != 0 {
                    self.remove_csum_range(disk_bytenr, disk_bytenr + disk_num_bytes)?;
                }
            }
        }
        Ok(())
    }

    /// Write `data` into already-covered extents, in place. `false`, with
    /// nothing written, when some of the range may not be written in place
    /// (see [`Btrfs::writable_in_place`]).
    fn write_extents(&mut self, ino: u64, offset: u64, data: &[u8]) -> Result<bool> {
        let end = offset + data.len() as u64;
        let extents = self.extents_in_range(ino, offset, end)?;
        if !self.writable_in_place(&extents, offset, end) {
            return Ok(false);
        }
        let extent_count = extents.len();
        let mut done = offset;
        for (file_off, ext, _) in extents {
            // `disk_bytenr + ext_off` addresses COMPRESSED bytes on a
            // compressed extent, so writing plaintext there would destroy the
            // stream and every other mapping into it. We only ever create
            // uncompressed extents, so this is about foreign volumes written
            // by Linux with `compress=zlib`: they stay readable, not writable.
            if ext.compression() != COMPRESS_NONE {
                return Err(Error::Unsupported("write to a compressed extent"));
            }
            if let FileExtent::Regular {
                disk_bytenr,
                offset: ext_off,
                num_bytes,
                ..
            } = ext
            {
                if disk_bytenr == 0 {
                    // A hole extent intersects the write range: ensure_coverage
                    // should have filled it. Log the geometry so a large-file
                    // EIO (e.g. `libLLVM.so` extraction) can be pinned to the
                    // btrfs coverage path rather than the block device.
                    warn!(
                        "btrfs: write_extents hole in range ino={} off={:#x} end={:#x} \
                         done={:#x} hole@{:#x} num_bytes={:#x} extents={}",
                        ino, offset, end, done, file_off, num_bytes, extent_count,
                    );
                    return Err(Error::Corrupt("write into hole"));
                }
                let lo = done.max(file_off);
                let hi = end.min(file_off + num_bytes);
                if lo >= hi {
                    continue;
                }
                let disk = disk_bytenr + ext_off + (lo - file_off);
                self.vol
                    .write_logical(disk, &data[(lo - offset) as usize..(hi - offset) as usize])?;
                done = hi;
            }
        }
        if done < end {
            warn!(
                "btrfs: write_extents uncovered ino={} off={:#x} end={:#x} done={:#x} \
                 (gap={:#x}) extents={}",
                ino,
                offset,
                end,
                done,
                end - done,
                extent_count,
            );
            return Err(Error::Corrupt("uncovered write range"));
        }
        Ok(true)
    }

    pub fn write(&mut self, ino: u64, offset: u64, data: &[u8]) -> Result<usize> {
        if data.is_empty() {
            return Ok(0);
        }
        self.prepare_mutation()?;
        self.check_subvol_writable(ino)?;
        let mut inode = self.read_inode(ino)?;
        match inode.kind() {
            FileKind::Dir => return Err(Error::IsDir),
            FileKind::Regular => {}
            _ => return Err(Error::Invalid),
        }
        let end = offset + data.len() as u64;
        // A file that compresses is written as new extents with checksums
        // (`csummed_write`); it has them from its first write on.
        let csummed = self.writes_csummed(ino, &inode)?;
        if csummed && inode.flags & INODE_NODATASUM != 0 {
            inode.flags &= !(INODE_NODATASUM | INODE_NODATACOW);
            self.write_inode(ino, &inode)?;
        }
        // Any other write through this driver invalidates pre-existing data
        // checksums (in place, we do not keep them up), so make the inode
        // NODATASUM up front.
        if !csummed && inode.flags & INODE_NODATASUM == 0 {
            self.set_nodatasum(ino, &mut inode)?;
            self.write_inode(ino, &inode)?;
        }
        if let Some(n) = self.write_inline(ino, &mut inode, offset, data)? {
            return Ok(n);
        }
        // Skipped past the end: what lay between is a hole, not room.
        let sector = self.vol.sectorsize as u64;
        let (eof, skip_to) = (
            inode.size.div_ceil(sector) * sector,
            offset / sector * sector,
        );
        if skip_to > eof {
            self.trim_room(ino, &mut inode, eof, skip_to)?;
        }
        // Compressed when asked for (`compress=`, `chattr +c`, the
        // `btrfs.compression` property): new extents, never in place.
        if csummed && self.csummed_write(ino, &mut inode, offset, data)? {
            if end > inode.size {
                inode.size = end;
            }
            let now = self.now();
            inode.mtime = now;
            inode.ctime = now;
            self.write_inode(ino, &inode)?;
            self.commit(false)?;
            return Ok(data.len());
        }
        if csummed {
            // No room in one piece: written in place after all.
            self.drop_datasum(ino, &mut inode)?;
        }
        let covered = match self.ensure_coverage(ino, &mut inode, end, offset, end) {
            Ok(covered) => covered,
            Err(e) => {
                // Keep nbytes consistent with whatever extents were added.
                warn!(
                    "btrfs: write ino={} off={:#x} len={} ensure_coverage failed: {:?}",
                    ino,
                    offset,
                    data.len(),
                    e,
                );
                let _ = self.write_inode(ino, &inode);
                let _ = self.commit(false);
                return Err(e);
            }
        };
        // Disk-full can leave the coverage short: do a POSIX-style partial
        // write of the covered prefix.
        let write_end = end.min(covered);
        if write_end <= offset {
            self.write_inode(ino, &inode)?;
            self.commit(false)?;
            // Short because of a qgroup limit, not the disk: `EDQUOT`.
            let sector = self.vol.sectorsize as u64;
            if self.qgroup_room(rt(ino)).is_some_and(|room| room < sector) {
                return Err(Error::QuotaExceeded);
            }
            return Err(Error::NoSpace);
        }
        let part = &data[..(write_end - offset) as usize];
        let written = match self.write_extents(ino, offset, part) {
            Ok(true) => Ok(()),
            // Preallocated room under the write becomes data in place;
            // what is still not writable there (a shared extent, a hole, a
            // compressed extent) gets new extents (see `reflink`).
            Ok(false) => self
                .convert_prealloc(ino, &mut inode, offset, part)
                .and_then(|all| match all {
                    true => Ok(true),
                    false => self.write_extents(ino, offset, part),
                })
                .and_then(|done| match done {
                    true => Ok(()),
                    false => self.cow_write(ino, &mut inode, offset, part),
                }),
            Err(e) => Err(e),
        };
        if let Err(e) = written {
            warn!(
                "btrfs: write ino={} off={:#x} len={} write_extents failed: {:?}",
                ino,
                offset,
                data.len(),
                e,
            );
            let _ = self.write_inode(ino, &inode);
            let _ = self.commit(false);
            return Err(e);
        }
        if write_end > inode.size {
            inode.size = write_end;
        }
        let now = self.now();
        inode.mtime = now;
        inode.ctime = now;
        self.write_inode(ino, &inode)?;
        if let Err(e) = self.commit(false) {
            warn!(
                "btrfs: write ino={} off={:#x} len={} commit failed: {:?}",
                ino,
                offset,
                data.len(),
                e,
            );
            return Err(e);
        }
        Ok((write_end - offset) as usize)
    }

    pub fn truncate(&mut self, ino: u64, new_size: u64) -> Result<()> {
        self.prepare_release()?;
        self.check_subvol_writable(ino)?;
        let mut inode = self.read_inode(ino)?;
        match inode.kind() {
            FileKind::Dir => return Err(Error::IsDir),
            FileKind::Regular => {}
            _ => return Err(Error::Invalid),
        }
        if new_size == inode.size {
            // A truncate to the size it has still gives back what is
            // mapped past the end: preallocated room (`fallocate -k`) and
            // speculative room, as Linux's truncate does (generic/092).
            let sector = self.vol.sectorsize as u64;
            let keep = new_size.div_ceil(sector) * sector;
            let end = self.mapped_end(ino)?;
            if end > keep {
                self.unmap_range(ino, &mut inode, keep, end)?;
                self.write_inode(ino, &inode)?;
                self.commit(false)?;
            }
            return Ok(());
        }
        // A cut inside a sector keeps that sector's extent, and with it the
        // old bytes past the new end: a later grow would show them again
        // (fsx "READ BAD DATA", xfstests generic/091). Zero them first.
        let sector = self.vol.sectorsize as u64;
        if new_size < inode.size
            && !new_size.is_multiple_of(sector)
            && self.has_disk_bytes_at(ino, new_size)?
        {
            let tail_end = (new_size.div_ceil(sector) * sector).min(inode.size);
            let zeros = alloc::vec![0u8; (tail_end - new_size) as usize];
            self.write(ino, new_size, &zeros).map_err(|e| match e {
                Error::Unsupported("write to a compressed extent") => {
                    Error::Unsupported("truncate inside a compressed extent")
                }
                e => e,
            })?;
            inode = self.read_inode(ino)?;
        }
        if new_size > inode.size {
            let sector = self.vol.sectorsize as u64;
            let eof = inode.size.div_ceil(sector) * sector;
            self.trim_room(ino, &mut inode, eof, new_size.div_ceil(sector) * sector)?;
            // NO_HOLES filesystems read missing ranges as zeros; for older
            // layouts insert an explicit hole extent.
            if self.vol.sb.incompat_flags() & INCOMPAT_NO_HOLES == 0 {
                self.set_nodatasum(ino, &mut inode)?;
                let sector = self.vol.sectorsize as u64;
                // Past whatever is mapped already: a speculative tail
                // beyond the old size, or a hole an earlier grow left.
                let start = (inode.size.div_ceil(sector) * sector).max(self.mapped_end(ino)?);
                let end = new_size.div_ceil(sector) * sector;
                if end > start {
                    let mut hole = [0u8; FILE_EXTENT_REG_LEN];
                    hole.copy_from_slice(&FileExtent::encode_regular(
                        self.vol.transid,
                        0,
                        0,
                        0,
                        end - start,
                    ));
                    let mut t = self.tree();
                    t.insert(rt(ino), Key::new(ob(ino), EXTENT_DATA_KEY, start), &hole)?;
                }
            }
        } else {
            // Shrinking keeps what stays as it was: a file written with
            // checksums keeps them (and its compressed extents).
            if !self.writes_csummed(ino, &inode)? {
                self.set_nodatasum(ino, &mut inode)?;
            }
            let sector = self.vol.sectorsize as u64;
            let keep = new_size.div_ceil(sector) * sector;
            let extents = self.extents_in_range(ino, 0, u64::MAX)?;
            for (file_off, ext, _) in extents {
                match ext {
                    FileExtent::Inline { ram_bytes, .. } => {
                        if new_size == 0 {
                            let mut t = self.tree();
                            t.delete(rt(ino), Key::new(ob(ino), EXTENT_DATA_KEY, 0))?;
                            inode.nbytes = inode.nbytes.saturating_sub(ram_bytes);
                        } else if new_size < ram_bytes {
                            let mut data = alloc::vec![0u8; new_size as usize];
                            self.read(ino, 0, &mut data)?;
                            let enc = FileExtent::encode_inline(self.vol.transid, &data);
                            let mut t = self.tree();
                            t.set_item(rt(ino), Key::new(ob(ino), EXTENT_DATA_KEY, 0), &enc)?;
                            inode.nbytes = new_size;
                        }
                    }
                    FileExtent::Regular {
                        disk_bytenr,
                        disk_num_bytes,
                        offset: ext_off,
                        num_bytes,
                        ..
                    } => {
                        if file_off >= keep {
                            // Fully beyond: drop and free.
                            {
                                let mut t = self.tree();
                                t.delete(rt(ino), Key::new(ob(ino), EXTENT_DATA_KEY, file_off))?;
                            }
                            if disk_bytenr != 0 {
                                self.drop_data_ref(
                                    disk_bytenr,
                                    disk_num_bytes,
                                    ino,
                                    file_off.wrapping_sub(ext_off),
                                )?;
                            }
                            // A hole maps no bytes: `nbytes` never counted it.
                            if disk_bytenr != 0 {
                                inode.nbytes = inode.nbytes.saturating_sub(num_bytes);
                            }
                        } else if file_off + num_bytes > keep {
                            // Straddling: shrink the mapping (the disk extent
                            // stays allocated in full). A compressed one too,
                            // as Linux does: `ram_bytes` keeps telling how far
                            // the extent inflates, `num_bytes` how much of it
                            // the file maps.
                            let new_len = keep - file_off;
                            let mut t = self.tree();
                            t.update_in_place(
                                rt(ino),
                                Key::new(ob(ino), EXTENT_DATA_KEY, file_off),
                                // ram_bytes stays the whole extent's: a
                                // mapping that starts inside it (a punch's
                                // tail) must still end within it.
                                |d| put_u64(d, 45, new_len), // num_bytes
                            )?;
                            if disk_bytenr != 0 {
                                inode.nbytes = inode.nbytes.saturating_sub(num_bytes - new_len);
                            }
                        }
                    }
                }
            }
            self.apply_pending()?;
        }
        inode.size = new_size;
        let now = self.now();
        inode.mtime = now;
        inode.ctime = now;
        self.write_inode(ino, &inode)?;
        self.commit(false)
    }

    // ------------------------------------------------------------------
    // Checksum-tree cleanup (foreign images only)
    // ------------------------------------------------------------------

    /// Remove EXTENT_CSUM coverage for the logical byte range `[start, end)`.
    pub(crate) fn remove_csum_range(&mut self, start: u64, end: u64) -> Result<()> {
        let sector = self.vol.sectorsize as u64;
        loop {
            // Find a csum item overlapping the range.
            let found = {
                let mut t = self.tree();
                let prev = t.prev_item(
                    CSUM_TREE,
                    Key::new(EXTENT_CSUM_OBJECTID, EXTENT_CSUM_KEY, end - 1),
                )?;
                match prev {
                    Some((key, data))
                        if key.objectid == EXTENT_CSUM_OBJECTID
                            && key.item_type == EXTENT_CSUM_KEY =>
                    {
                        let covered = key.offset + (data.len() as u64 / 4) * sector;
                        if covered > start {
                            Some((key, data))
                        } else {
                            None
                        }
                    }
                    _ => None,
                }
            };
            let (key, data) = match found {
                Some(x) => x,
                None => return Ok(()),
            };
            let item_start = key.offset;
            let item_end = item_start + (data.len() as u64 / 4) * sector;
            let mut t = self.tree();
            if item_start >= start && item_end <= end {
                t.delete(CSUM_TREE, key)?;
            } else if item_start < start && item_end > end {
                // Split: keep head and tail.
                let head = &data[..((start - item_start) / sector * 4) as usize];
                let tail = &data[((end - item_start) / sector * 4) as usize..];
                let head = head.to_vec();
                let tail = tail.to_vec();
                t.set_item(CSUM_TREE, key, &head)?;
                t.insert(
                    CSUM_TREE,
                    Key::new(EXTENT_CSUM_OBJECTID, EXTENT_CSUM_KEY, end),
                    &tail,
                )?;
            } else if item_start < start {
                // Keep head only.
                let head = data[..((start - item_start) / sector * 4) as usize].to_vec();
                t.set_item(CSUM_TREE, key, &head)?;
            } else {
                // item_end > end: keep tail, re-keyed at `end`.
                let tail = data[((end - item_start) / sector * 4) as usize..].to_vec();
                t.delete(CSUM_TREE, key)?;
                t.insert(
                    CSUM_TREE,
                    Key::new(EXTENT_CSUM_OBJECTID, EXTENT_CSUM_KEY, end),
                    &tail,
                )?;
            }
            self.apply_pending()?;
        }
    }
}

/// Put an item back the way it was before a just-attempted edit: restore its
/// previous bytes, or delete it if it did not exist. Both shrink the leaf, so
/// neither can fail for want of space; a failure here would mean the tree is
/// already damaged, and there is nothing better to do than report the error
/// that caused the unwind.
fn undo_item(t: &mut Tree<'_>, tree: u64, key: Key, was: Option<&[u8]>) {
    let _ = match was {
        Some(prev) => t.set_item(tree, key, prev),
        None => t.delete(tree, key),
    };
}

/// A name is bytes, as on Linux (`btrfs_lookup` compares them): anything
/// but `/` and NUL, not `.` or `..`. It is not asked to be UTF-8, so a
/// Latin-1 name made by Linux is found, renamed and removed here too.
fn check_name<N: AsRef<[u8]> + ?Sized>(name: &N) -> Result<&[u8]> {
    let b = name.as_ref();
    if b.is_empty() || b.len() > MAX_NAME_LEN || b.contains(&b'/') || b.contains(&0) {
        return Err(Error::Invalid);
    }
    if b == b"." || b == b".." {
        return Err(Error::Invalid);
    }
    Ok(b)
}

// ---------------------------------------------------------------------------
// Compressed-extent tests
// ---------------------------------------------------------------------------
//
// These live inside the crate rather than in `tests/` because building a
// compressed extent needs the private tree and allocator APIs: nothing in
// this driver ever *writes* compression, and nothing in this container can
// mount btrfs to have Linux write one for us (no btrfs module, no privileged
// mount). So the item is hand-built here -- and then handed to btrfs-progs,
// which parses it with the real `struct btrfs_file_extent_item`, as an
// independent check that the layout is right rather than merely
// self-consistent.
#[cfg(all(test, feature = "std"))]
mod compressed_tests {
    use super::*;
    use crate::device::FileDevice;
    use crate::mkfs;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    pub(super) fn tmpfile(name: &str, size: u64) -> PathBuf {
        let path =
            std::env::temp_dir().join(std::format!("btrfs-zlib-{}-{}", std::process::id(), name));
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        f.set_len(size).unwrap();
        path
    }

    pub(super) fn open_dev(path: &Path) -> Arc<dyn BlockDevice> {
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .unwrap();
        Arc::new(FileDevice::open(f).unwrap())
    }

    pub(super) fn opts() -> mkfs::MkfsOptions {
        let mut seed = 0x0bad_c0de_dead_beefu64;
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
        mkfs::MkfsOptions {
            label: "eclipse".into(),
            fsid: uuid(),
            chunk_uuid: uuid(),
            dev_uuid: uuid(),
            subvol_uuid: uuid(),
            now: (1_700_000_000, 0),
        }
    }

    fn have_progs() -> bool {
        Command::new("btrfs")
            .arg("version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    /// Data that compresses well but is not a constant run, so a decoder that
    /// silently produced zeros (or dropped a block) cannot pass by accident.
    fn payload(len: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(len);
        let mut seed = 1u32;
        while out.len() < len {
            seed = seed.wrapping_mul(1103515245).wrapping_add(12345);
            let word = std::format!("word{} ", (seed >> 20) % 64);
            out.extend_from_slice(word.as_bytes());
        }
        out.truncate(len);
        out
    }

    fn zlib(data: &[u8]) -> Vec<u8> {
        miniz_oxide::deflate::compress_to_vec_zlib(data, 6)
    }

    /// Same field layout as [`FileExtent::encode_regular`], plus compression.
    fn encode_compressed_regular(
        generation: u64,
        disk_bytenr: u64,
        disk_num_bytes: u64,
        offset: u64,
        num_bytes: u64,
        ram_bytes: u64,
    ) -> [u8; FILE_EXTENT_REG_LEN] {
        let mut b = [0u8; FILE_EXTENT_REG_LEN];
        put_u64(&mut b, 0, generation);
        put_u64(&mut b, 8, ram_bytes);
        b[16] = COMPRESS_ZLIB;
        b[20] = FILE_EXTENT_REG;
        put_u64(&mut b, 21, disk_bytenr);
        put_u64(&mut b, 29, disk_num_bytes);
        put_u64(&mut b, 37, offset);
        put_u64(&mut b, 45, num_bytes);
        b
    }

    fn encode_compressed_inline(generation: u64, ram_bytes: u64, zdata: &[u8]) -> Vec<u8> {
        let mut b = alloc::vec![0u8; FILE_EXTENT_HDR_LEN + zdata.len()];
        put_u64(&mut b, 0, generation);
        put_u64(&mut b, 8, ram_bytes);
        b[16] = COMPRESS_ZLIB;
        b[20] = FILE_EXTENT_INLINE;
        b[FILE_EXTENT_HDR_LEN..].copy_from_slice(zdata);
        b
    }

    /// Create `name` under the root and give it one zlib-compressed regular
    /// extent holding `plain`, the way `compress=zlib` on Linux would.
    fn install_zlib_file(fs: &mut Btrfs, name: &str, plain: &[u8]) -> u64 {
        let root = fs.root_ino();
        let ino = fs.create(root, name, FileKind::Regular, 0o644, 0).unwrap();
        let sector = fs.vol.sectorsize as u64;
        let z = zlib(plain);
        let disk_len = (z.len() as u64).div_ceil(sector) * sector;

        fs.ensure_data_space(disk_len).unwrap();
        let (bytenr, got) = fs.alloc.alloc_data(disk_len).unwrap();
        assert_eq!(got, disk_len, "allocator split the extent");
        // The tail of the last sector is padding; zero it so the image is
        // deterministic, then lay the stream down.
        let mut sectors = alloc::vec![0u8; disk_len as usize];
        sectors[..z.len()].copy_from_slice(&z);
        fs.vol.write_logical(bytenr, &sectors).unwrap();
        fs.alloc.note_data_extent(bytenr, disk_len, FS_TREE, ino, 0);

        let item = encode_compressed_regular(
            fs.vol.transid,
            bytenr,
            disk_len,
            0,
            plain.len() as u64,
            plain.len() as u64,
        );
        fs.tree()
            .insert(FS_TREE, Key::new(ino, EXTENT_DATA_KEY, 0), &item)
            .unwrap();
        fs.apply_pending().unwrap();

        // Linux always checksums compressed data, and btrfs-progs enforces it:
        // `check_file_extent` raises I_ERR_BAD_FILE_EXTENT for
        // `compression && nodatasum`, and I_ERR_SOME_CSUM_MISSING unless the
        // csums cover disk_num_bytes (the COMPRESSED length). This driver
        // creates every file NODATASUM|NODATACOW, so an image that is to pass
        // `btrfs check` has to undo that here and lay the csums down itself.
        install_csums(fs, bytenr, &sectors);

        let mut inode = fs.read_inode(ino).unwrap();
        inode.size = plain.len() as u64;
        // btrfs accounts a file's nbytes in DECOMPRESSED bytes: `btrfs check`
        // sums the extents' `num_bytes`, not what they occupy on disk.
        inode.nbytes = plain.len() as u64;
        inode.flags &= !(INODE_NODATASUM | INODE_NODATACOW);
        fs.write_inode(ino, &inode).unwrap();
        fs.commit(true).unwrap();
        ino
    }

    /// Checksum every sector of `data` (which lives at logical `bytenr`) into
    /// one EXTENT_CSUM item, the way Linux would for a compressed extent.
    fn install_csums(fs: &mut Btrfs, bytenr: u64, data: &[u8]) {
        let sector = fs.vol.sectorsize;
        assert_eq!(data.len() % sector, 0);
        let mut item = Vec::with_capacity(data.len() / sector * 4);
        for chunk in data.chunks(sector) {
            item.extend_from_slice(&crate::crc::checksum(chunk).to_le_bytes());
        }
        fs.tree()
            .insert(
                CSUM_TREE,
                Key::new(EXTENT_CSUM_OBJECTID, EXTENT_CSUM_KEY, bytenr),
                &item,
            )
            .unwrap();
    }

    #[test]
    fn regular_zlib_extent_reads_back() {
        let path = tmpfile("regular", 64 * 1024 * 1024);
        let dev = open_dev(&path);
        mkfs::format(&*dev, &opts()).unwrap();
        let mut fs = Btrfs::mount(dev, false).unwrap();
        let plain = payload(96 * 1024);
        let ino = install_zlib_file(&mut fs, "z", &plain);
        drop(fs);

        // Re-mount: nothing may be served out of a cache built while writing.
        let mut fs = Btrfs::mount(open_dev(&path), true).unwrap();
        let mut got = alloc::vec![0u8; plain.len()];
        assert_eq!(fs.read(ino, 0, &mut got).unwrap(), plain.len());
        assert_eq!(got, plain, "whole-file read");

        // Partial reads: the mapping is indexed in DECOMPRESSED bytes, so an
        // implementation that seeks into the compressed stream lands wrong.
        for &(off, len) in &[
            (0u64, 4096usize),
            (4096, 4096),
            (40_000, 1234),
            (95_000, 1000),
        ] {
            let mut got = alloc::vec![0u8; len];
            let n = fs.read(ino, off, &mut got).unwrap();
            assert_eq!(n, len, "short read at {}", off);
            assert_eq!(
                got,
                &plain[off as usize..off as usize + len],
                "mismatch at offset {}",
                off
            );
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn inline_zlib_extent_reads_back() {
        let path = tmpfile("inline", 64 * 1024 * 1024);
        let dev = open_dev(&path);
        mkfs::format(&*dev, &opts()).unwrap();
        let mut fs = Btrfs::mount(dev, false).unwrap();
        let root = fs.root_ino();
        let ino = fs
            .create(root, "small", FileKind::Regular, 0o644, 0)
            .unwrap();
        let plain = payload(2000);
        let z = zlib(&plain);
        let item = encode_compressed_inline(fs.vol.transid, plain.len() as u64, &z);
        fs.tree()
            .insert(FS_TREE, Key::new(ino, EXTENT_DATA_KEY, 0), &item)
            .unwrap();
        let mut inode = fs.read_inode(ino).unwrap();
        inode.size = plain.len() as u64;
        inode.nbytes = plain.len() as u64;
        inode.flags &= !(INODE_NODATASUM | INODE_NODATACOW);
        fs.write_inode(ino, &inode).unwrap();
        fs.commit(true).unwrap();
        drop(fs);

        let mut fs = Btrfs::mount(open_dev(&path), true).unwrap();
        let mut got = alloc::vec![0u8; plain.len()];
        assert_eq!(fs.read(ino, 0, &mut got).unwrap(), plain.len());
        assert_eq!(got, plain);
        let mut tail = alloc::vec![0u8; 500];
        assert_eq!(fs.read(ino, 1500, &mut tail).unwrap(), 500);
        assert_eq!(tail, &plain[1500..2000]);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn writing_over_a_compressed_extent_lands_in_a_new_one() {
        let path = tmpfile("rw", 64 * 1024 * 1024);
        let dev = open_dev(&path);
        mkfs::format(&*dev, &opts()).unwrap();
        let mut fs = Btrfs::mount(dev, false).unwrap();
        let plain = payload(96 * 1024);
        let ino = install_zlib_file(&mut fs, "z", &plain);
        drop(fs);

        let mut fs = Btrfs::mount(open_dev(&path), false).unwrap();
        // Overwriting in place would scribble plaintext into the middle of
        // the deflate stream and destroy the whole extent: the sector goes
        // to a new extent, the rest still maps the compressed one.
        assert_eq!(fs.write(ino, 8192, b"hello").unwrap(), 5);
        let mut want = plain.clone();
        want[8192..8197].copy_from_slice(b"hello");
        let mut got = alloc::vec![0u8; plain.len()];
        assert_eq!(fs.read(ino, 0, &mut got).unwrap(), plain.len());
        let bad = got.iter().zip(&want).position(|(a, b)| a != b);
        assert_eq!(bad, None, "first differing byte");
        // A cut inside it zeroes the rest of its sector the same way.
        fs.truncate(ino, 40_000).unwrap();
        let mut got = alloc::vec![0u8; 40_000];
        assert_eq!(fs.read(ino, 0, &mut got).unwrap(), 40_000);
        let bad = got.iter().zip(&want).position(|(a, b)| a != b);
        assert_eq!(bad, None, "first differing byte after the cut");
        fs.sync().unwrap();
        drop(fs);
        let mut fs = Btrfs::mount(open_dev(&path), false).unwrap();
        let mut got = alloc::vec![0u8; 40_000];
        assert_eq!(fs.read(ino, 0, &mut got).unwrap(), 40_000);
        let bad = got.iter().zip(&want).position(|(a, b)| a != b);
        assert_eq!(bad, None, "first differing byte after a mount");
        let _ = std::fs::remove_file(&path);
    }

    /// The layout oracle: btrfs-progs parses the item we built with the real
    /// `struct btrfs_file_extent_item`. If any field sat at the wrong offset,
    /// `btrfs check` would reject the image and the dump would not report a
    /// zlib extent of the right size.
    #[test]
    fn btrfs_progs_agrees_with_our_compressed_item() {
        if !have_progs() {
            std::eprintln!("btrfs-progs not available; skipping");
            return;
        }
        let path = tmpfile("progs", 64 * 1024 * 1024);
        let dev = open_dev(&path);
        mkfs::format(&*dev, &opts()).unwrap();
        let mut fs = Btrfs::mount(dev, false).unwrap();
        let plain = payload(96 * 1024);
        install_zlib_file(&mut fs, "z", &plain);
        drop(fs);

        let out = Command::new("btrfs")
            .args(["check", "--force"])
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "btrfs check failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );

        let out = Command::new("btrfs")
            .args(["inspect-internal", "dump-tree", "-t", "5"])
            .arg(&path)
            .output()
            .unwrap();
        let dump = String::from_utf8_lossy(&out.stdout);
        // Every one of these lines is btrfs-progs reading a field of our item
        // through the real `struct btrfs_file_extent_item`; each would read
        // as garbage if we had put that field at the wrong offset.
        for expect in [
            "extent data disk byte 13631488 nr 20480",
            "extent data offset 0 nr 98304 ram 98304",
            "extent compression 1 (zlib)",
        ] {
            assert!(
                dump.lines().any(|l| l.trim() == expect),
                "btrfs-progs did not read back {:?}; dump:\n{}",
                expect,
                dump
            );
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn an_extent_claiming_exactly_the_inflate_ceiling_still_reads() {
        let path = tmpfile("ceiling", 64 * 1024 * 1024);
        let dev = open_dev(&path);
        mkfs::format(&*dev, &opts()).unwrap();
        let mut fs = Btrfs::mount(dev, false).unwrap();
        let root = fs.root_ino();

        // MAX_COMPRESSED_EXTENT is the largest result this driver will
        // allocate for, taken from a field it reads straight off the disk.
        // It is a ceiling, not the first size refused: an extent whose item
        // claims exactly that much is legal and has to come back whole.
        let plain = payload(MAX_COMPRESSED_EXTENT as usize);
        let ino = install_zlib_file(&mut fs, "atcap", &plain);

        // Lay a second stream down by hand, so its item can claim a
        // ram_bytes the stream does not have. Its COMPRESSED length stays
        // well under the ceiling, which is checked separately before the
        // read even looks at the stream: what is on trial here is the claim.
        let small = payload(8192);
        let z = zlib(&small);
        let sector = fs.vol.sectorsize as u64;
        let disk_len = (z.len() as u64).div_ceil(sector) * sector;
        assert!(
            disk_len < MAX_COMPRESSED_EXTENT,
            "the stream itself is too big"
        );
        fs.ensure_data_space(disk_len).unwrap();
        let (bytenr, got) = fs.alloc.alloc_data(disk_len).unwrap();
        assert_eq!(got, disk_len, "allocator split the extent");
        let mut sectors = alloc::vec![0u8; disk_len as usize];
        sectors[..z.len()].copy_from_slice(&z);
        fs.vol.write_logical(bytenr, &sectors).unwrap();
        fs.alloc.note_data_extent(bytenr, disk_len, FS_TREE, 0, 0);
        let over = fs
            .create(root, "overcap", FileKind::Regular, 0o644, 0)
            .unwrap();
        let item = encode_compressed_regular(
            fs.vol.transid,
            bytenr,
            disk_len,
            0,
            small.len() as u64,
            MAX_COMPRESSED_EXTENT + 1,
        );
        fs.tree()
            .insert(FS_TREE, Key::new(over, EXTENT_DATA_KEY, 0), &item)
            .unwrap();
        fs.apply_pending().unwrap();
        install_csums(&mut fs, bytenr, &sectors);
        let mut inode = fs.read_inode(over).unwrap();
        inode.size = small.len() as u64;
        inode.nbytes = small.len() as u64;
        inode.flags &= !(INODE_NODATASUM | INODE_NODATACOW);
        fs.write_inode(over, &inode).unwrap();
        fs.commit(true).unwrap();
        drop(fs);

        // Re-mount so nothing is served out of a cache built while writing.
        let mut fs = Btrfs::mount(open_dev(&path), true).unwrap();
        let mut back = alloc::vec![0u8; plain.len()];
        assert_eq!(
            fs.read(ino, 0, &mut back).unwrap(),
            plain.len(),
            "an extent at the ceiling was not read whole"
        );
        assert_eq!(back, plain, "an extent at the ceiling did not read back");

        let mut back = alloc::vec![0u8; small.len()];
        assert_eq!(
            fs.read(over, 0, &mut back),
            Err(Error::Corrupt("compressed extent too large")),
            "an extent claiming one byte past the ceiling was inflated anyway"
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_compressed_mapping_whose_offset_wraps_is_corrupt_not_a_slice_panic() {
        let path = tmpfile("wrapoff", 64 * 1024 * 1024);
        let dev = open_dev(&path);
        mkfs::format(&*dev, &opts()).unwrap();
        let mut fs = Btrfs::mount(dev, false).unwrap();
        let root = fs.root_ino();

        // An honest stream, and an item whose `offset` into what it
        // decompresses to is 4 KiB short of 2^64. `from` was that offset and
        // `to` was `from + len`, which wraps below `from`: a slice with its
        // start past its end, and a panic inside whatever parses the image.
        let plain = payload(16 * 1024);
        let z = zlib(&plain);
        let sector = fs.vol.sectorsize as u64;
        let disk_len = (z.len() as u64).div_ceil(sector) * sector;
        fs.ensure_data_space(disk_len).unwrap();
        let (bytenr, got) = fs.alloc.alloc_data(disk_len).unwrap();
        assert_eq!(got, disk_len, "allocator split the extent");
        let mut sectors = alloc::vec![0u8; disk_len as usize];
        sectors[..z.len()].copy_from_slice(&z);
        fs.vol.write_logical(bytenr, &sectors).unwrap();
        fs.alloc.note_data_extent(bytenr, disk_len, FS_TREE, 0, 0);
        let ino = fs
            .create(root, "wrap", FileKind::Regular, 0o644, 0)
            .unwrap();
        let item = encode_compressed_regular(
            fs.vol.transid,
            bytenr,
            disk_len,
            0u64.wrapping_sub(4096),
            plain.len() as u64,
            plain.len() as u64,
        );
        fs.tree()
            .insert(FS_TREE, Key::new(ino, EXTENT_DATA_KEY, 0), &item)
            .unwrap();
        fs.apply_pending().unwrap();
        install_csums(&mut fs, bytenr, &sectors);
        let mut inode = fs.read_inode(ino).unwrap();
        inode.size = plain.len() as u64;
        inode.nbytes = plain.len() as u64;
        inode.flags &= !(INODE_NODATASUM | INODE_NODATACOW);
        fs.write_inode(ino, &inode).unwrap();
        fs.commit(true).unwrap();
        drop(fs);

        let mut fs = Btrfs::mount(open_dev(&path), true).unwrap();
        let mut back = alloc::vec![0u8; 8192];
        assert_eq!(
            fs.read(ino, 0, &mut back),
            Err(Error::Corrupt("file extent"))
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_mapping_whose_end_in_the_file_wraps_is_corrupt_not_a_read_of_zeros() {
        let path = tmpfile("wrapend", 64 * 1024 * 1024);
        let dev = open_dev(&path);
        mkfs::format(&*dev, &opts()).unwrap();
        let mut fs = Btrfs::mount(dev, false).unwrap();
        let root = fs.root_ino();
        let ino = fs.create(root, "far", FileKind::Regular, 0o644, 0).unwrap();

        // A plain extent keyed 8 KiB short of 2^64 and 16 KiB long: where it
        // ends in the file, `key.offset + num_bytes`, wraps to 8 KiB, so the
        // read took it for an extent entirely before the window and served
        // zeros -- and a write through it would land wherever the wrapped
        // arithmetic pointed.
        let at = 0u64.wrapping_sub(8192);
        let item = FileExtent::encode_regular(fs.vol.transid, 13 * 1024 * 1024, 16384, 0, 16384);
        fs.tree()
            .insert(FS_TREE, Key::new(ino, EXTENT_DATA_KEY, at), &item)
            .unwrap();
        let mut inode = fs.read_inode(ino).unwrap();
        inode.size = u64::MAX;
        fs.write_inode(ino, &inode).unwrap();
        fs.commit(true).unwrap();
        drop(fs);

        let mut fs = Btrfs::mount(open_dev(&path), true).unwrap();
        let mut back = alloc::vec![0u8; 4096];
        assert_eq!(
            fs.read(ino, at, &mut back),
            Err(Error::Corrupt("file extent end"))
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_symlink_whose_size_is_past_path_max_is_corrupt_not_an_allocation() {
        let path = tmpfile("biglink", 64 * 1024 * 1024);
        let dev = open_dev(&path);
        mkfs::format(&*dev, &opts()).unwrap();
        let mut fs = Btrfs::mount(dev, false).unwrap();
        let root = fs.root_ino();
        let ok = fs
            .symlink(root, "ok", &[b'a'; MAX_SYMLINK_LEN as usize])
            .unwrap();
        assert_eq!(
            fs.symlink(root, "over", &[b'a'; MAX_SYMLINK_LEN as usize + 1]),
            Err(Error::Invalid),
            "a target this driver would refuse to read back was written"
        );
        let ino = fs.symlink(root, "big", b"target").unwrap();
        // The target buffer is allocated to the inode's size before a byte
        // of it is read: 2^64 - 1 was a capacity-overflow panic.
        let mut inode = fs.read_inode(ino).unwrap();
        inode.size = u64::MAX;
        fs.write_inode(ino, &inode).unwrap();
        fs.commit(true).unwrap();
        drop(fs);

        let mut fs = Btrfs::mount(open_dev(&path), false).unwrap();
        assert_eq!(fs.read_link(ino), Err(Error::Corrupt("symlink too long")));
        assert_eq!(
            fs.write_symlink(ino, 0, b"x"),
            Err(Error::Corrupt("symlink too long"))
        );
        // PATH_MAX itself is a length, not the first one refused.
        assert_eq!(
            fs.read_link(ok).unwrap(),
            alloc::vec![b'a'; MAX_SYMLINK_LEN as usize]
        );
        let _ = std::fs::remove_file(&path);
    }
}

// What a directory listing hands a VFS: names, each taken as one path
// component by whatever walks the listing.
#[cfg(all(test, feature = "std"))]
mod dir_name_tests {
    use super::compressed_tests::{open_dev, opts, tmpfile};
    use super::*;
    use crate::mkfs;

    #[test]
    fn a_listing_leaves_out_names_that_are_not_one_path_component() {
        let path = tmpfile("names", 64 * 1024 * 1024);
        let dev = open_dev(&path);
        mkfs::format(&*dev, &opts()).unwrap();
        let mut fs = Btrfs::mount(dev, false).unwrap();
        let root = fs.root_ino();
        fs.create(root, "keep", FileKind::Regular, 0o644, 0)
            .unwrap();
        // Each created under an honest name of the same length, then
        // rewritten in its DIR_INDEX item the way a prepared image has it.
        let crafted: [(&str, &[u8]); 4] = [
            ("pp", b".."),
            ("q", b"."),
            ("aqb", b"a/b"),
            ("cqd", b"c\0d"),
        ];
        for (honest, _) in crafted {
            fs.create(root, honest, FileKind::Dir, 0o755, 0).unwrap();
        }
        let mut keys = Vec::new();
        fs.tree()
            .iter_from(FS_TREE, Key::new(root, DIR_INDEX_KEY, 0), |k, data| {
                if k.objectid != root || k.item_type != DIR_INDEX_KEY {
                    return Ok(false);
                }
                let (_, e) = &parse_dir_entries(data)[0];
                keys.push((*k, e.name.clone()));
                Ok(true)
            })
            .unwrap();
        for (k, name) in keys {
            let Some((_, to)) = crafted.iter().find(|(h, _)| h.as_bytes() == name) else {
                continue;
            };
            fs.tree()
                .update_in_place(FS_TREE, k, |d| {
                    d[DIR_ITEM_HDR_LEN..DIR_ITEM_HDR_LEN + to.len()].copy_from_slice(to)
                })
                .unwrap();
        }
        fs.commit(true).unwrap();
        drop(fs);

        let mut fs = Btrfs::mount(open_dev(&path), true).unwrap();
        let names: Vec<String> = fs
            .readdir(fs.root_ino())
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(names, ["keep"], "the listing handed on a crafted name");
        let _ = std::fs::remove_file(&path);
    }
}

// The other half of the B-tree engine's contract, the half that has to write.
// `tests/btree_contract.rs` asks the engine everything that can be asked of a
// tree someone else built; these two cannot be asked from there, because
// inserting needs an allocator that knows where the free space is and the
// scan that loads one is private to `Btrfs`. So they mount a real image and
// borrow the pieces `Tree` wants, which is what every write in this file
// already does.
#[cfg(all(test, feature = "std"))]
mod tree_contract_tests {
    use super::compressed_tests::{open_dev, opts, tmpfile};
    use super::*;
    use crate::mkfs;

    /// An item type nothing in this driver interprets. The engine does not
    /// look at item types at all -- it orders keys and moves bytes -- and
    /// these images are never mounted again after the test, so the items below
    /// need not be anything a filesystem would recognise.
    const SYNTHETIC: u8 = 254;

    #[test]
    fn the_largest_item_the_format_allows_is_accepted_and_one_byte_more_is_not() {
        let path = tmpfile("biggest", 24 * 1024 * 1024);
        let dev = open_dev(&path);
        mkfs::format(&*dev, &opts()).unwrap();
        drop(dev);
        let mut fs = Btrfs::mount(open_dev(&path), false).unwrap();

        // What a leaf has room for once its header is paid for, and what is
        // left of that after the item's own row in the table.
        let nodesize = fs.vol.nodesize;
        let biggest = nodesize - HEADER_SIZE - ITEM_SIZE;

        // Above every key mkfs wrote, so the insert appends and the split
        // leaves this item a leaf of its own rather than trying to pack it
        // next to something else.
        let key = Key::new(LAST_FREE_OBJECTID, SYNTHETIC, 0);
        let data = alloc::vec![0xa5u8; biggest];
        fs.tree().insert(FS_TREE, key, &data).unwrap_or_else(|e| {
            panic!(
                "the largest item a {}-byte leaf can hold is {} bytes, and it \
                 was refused with {:?}",
                nodesize, biggest, e
            )
        });
        assert_eq!(
            fs.tree().get(FS_TREE, key).unwrap().as_deref(),
            Some(&data[..]),
            "the item that fills a leaf exactly has to read back whole"
        );

        // One byte more does not fit in any leaf, so it is refused outright
        // instead of being split into halves that still will not hold it.
        let one_more = alloc::vec![0xa5u8; biggest + 1];
        assert_eq!(
            fs.tree().insert(
                FS_TREE,
                Key::new(LAST_FREE_OBJECTID, SYNTHETIC, 1),
                &one_more
            ),
            Err(Error::Invalid),
            "an item one byte past what a leaf can hold"
        );

        fs.sync().unwrap();
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_node_fills_to_the_capacity_its_format_allows_before_the_tree_grows() {
        let path = tmpfile("capacity", 64 * 1024 * 1024);
        let dev = open_dev(&path);
        mkfs::format(&*dev, &opts()).unwrap();
        drop(dev);
        let mut fs = Btrfs::mount(open_dev(&path), false).unwrap();

        let capacity = fs.vol.nodesize - HEADER_SIZE;
        let room = node::max_items(fs.vol.nodesize);
        // One item per leaf: each insert fills a leaf exactly, so it splits
        // and the root gains exactly one pointer. That walks a node up to its
        // last slot in as few writes as the format allows.
        let data = alloc::vec![0x5au8; capacity - ITEM_SIZE];

        let mut widest = 0usize;
        let mut i = 0u64;
        let grown = loop {
            fs.tree()
                .insert(FS_TREE, Key::new(LAST_FREE_OBJECTID, SYNTHETIC, i), &data)
                .unwrap_or_else(|e| panic!("insert #{} failed with {:?}", i, e));
            let (root, level) = fs.tree().root(FS_TREE).unwrap();
            if level > 1 {
                break level;
            }
            if level == 1 {
                let block = fs.vol.read_block(root).unwrap();
                widest = widest.max(header::nritems(&block) as usize);
            }
            i += 1;
            assert!(
                (i as usize) < room * 4,
                "the root is still at level {} after {} leaves, so it is not \
                 splitting where it should",
                level,
                i
            );
        };

        assert_eq!(grown, 2, "the root grew straight past level 2");
        assert_eq!(
            widest, room,
            "a node of this size holds {} pointers, and the tree grew a level \
             with only {} in the root",
            room, widest
        );

        fs.sync().unwrap();
        let _ = std::fs::remove_file(&path);
    }
}

// ---------------------------------------------------------------------------
// Inline-extent tests
// ---------------------------------------------------------------------------
//
// This driver never writes an inline extent for a regular file: `symlink` and
// `write_symlink` are its only producers, and `truncate` only re-encodes one
// that is already there. `mkfs.btrfs` does write them -- a file small enough
// to fit in its own leaf is stored inline -- and the Eclipse installer mounts
// images it did not create, so the conversion back to a regular extent runs on
// real images and on none of ours. The item is therefore hand-built here, the
// same way the compressed ones above are.
#[cfg(all(test, feature = "std"))]
mod inline_tests {
    use super::compressed_tests::{open_dev, opts, tmpfile};
    use super::*;
    use crate::mkfs;

    /// Give `name` one uncompressed inline extent holding `plain`, the way a
    /// filesystem made by `mkfs.btrfs` arrives.
    fn install_inline_file(fs: &mut Btrfs, name: &str, plain: &[u8]) -> u64 {
        let root = fs.root_ino();
        let ino = fs.create(root, name, FileKind::Regular, 0o644, 0).unwrap();
        let item = FileExtent::encode_inline(fs.vol.transid, plain);
        fs.tree()
            .insert(FS_TREE, Key::new(ino, EXTENT_DATA_KEY, 0), &item)
            .unwrap();
        fs.apply_pending().unwrap();
        let mut inode = fs.read_inode(ino).unwrap();
        inode.size = plain.len() as u64;
        inode.nbytes = plain.len() as u64;
        fs.write_inode(ino, &inode).unwrap();
        fs.commit(true).unwrap();
        ino
    }

    #[test]
    fn a_write_past_a_small_inline_file_reserves_room_for_both() {
        let path = tmpfile("inline-grow", 24 * 1024 * 1024);
        let dev = open_dev(&path);
        mkfs::format(&*dev, &opts()).unwrap();
        drop(dev);
        let mut fs = Btrfs::mount(open_dev(&path), false).unwrap();

        let plain: Vec<u8> = (0..32u8).collect();
        let ino = install_inline_file(&mut fs, "small", &plain);
        assert_eq!(fs.stat(ino).unwrap().size, plain.len() as u64);

        // The write starts past the sector the inline bytes occupy, so the
        // conversion has to reserve the whole of [0, 4096+16) rounded up: what
        // was inline, plus the range being written. Reserving only enough for
        // the inline bytes leaves the coverage short of the offset, and a
        // short write with nothing written is reported as a full disk -- on a
        // filesystem with eleven megabytes free.
        let far = [0x5au8; 16];
        assert_eq!(
            fs.write(ino, 4096, &far).unwrap(),
            far.len(),
            "writing past a 32-byte inline file did not write its bytes"
        );

        let mut got = alloc::vec![0u8; 4096 + far.len()];
        assert_eq!(fs.read(ino, 0, &mut got).unwrap(), got.len());
        assert_eq!(
            &got[..plain.len()],
            &plain[..],
            "the bytes that were inline did not survive the conversion"
        );
        assert!(
            got[plain.len()..4096].iter().all(|&b| b == 0),
            "the gap between the inline bytes and the write is not zeroed"
        );
        assert_eq!(&got[4096..], &far[..], "the write did not read back");

        fs.sync().unwrap();
        let _ = std::fs::remove_file(&path);
    }
}

// A change to a read-only mount is `EROFS`, as Linux answers it
// (`mnt_want_write`, `btrfs_root_readonly`). As `Unsupported` it reached the
// kernel as `ENOSYS` ("Function not implemented") and the btrfs server as
// `EOPNOTSUPP`.
#[cfg(all(test, feature = "std"))]
mod read_only_tests {
    use super::compressed_tests::{open_dev, opts, tmpfile};
    use super::*;
    use crate::mkfs;

    #[test]
    fn a_change_to_a_read_only_mount_is_read_only() {
        let path = tmpfile("read-only", 24 * 1024 * 1024);
        let dev = open_dev(&path);
        mkfs::format(&*dev, &opts()).unwrap();
        drop(dev);
        let mut fs = Btrfs::mount(open_dev(&path), true).unwrap();
        let root = fs.root_ino();
        assert_eq!(
            fs.create(root, "x", FileKind::Regular, 0o644, 0).err(),
            Some(Error::ReadOnly)
        );
    }
}
