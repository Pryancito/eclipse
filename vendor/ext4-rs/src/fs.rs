//! The volume: superblock, group descriptors, bitmaps, inodes and the
//! blocks they are in. What is changed stays in memory until
//! [`Ext4::sync`] writes it.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use crate::crc::crc32c;
use crate::device::BlockDevice;
use crate::extent::ExtMap;
use crate::layout::*;
use crate::{le, Error, Result};

/// The kind of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    Regular,
    Dir,
    Symlink,
    CharDevice,
    BlockDevice,
    Fifo,
    Socket,
}

impl FileKind {
    pub fn from_mode(mode: u32) -> Option<Self> {
        Some(match mode & S_IFMT {
            S_IFREG => FileKind::Regular,
            S_IFDIR => FileKind::Dir,
            S_IFLNK => FileKind::Symlink,
            S_IFCHR => FileKind::CharDevice,
            S_IFBLK => FileKind::BlockDevice,
            S_IFIFO => FileKind::Fifo,
            S_IFSOCK => FileKind::Socket,
            _ => return None,
        })
    }

    pub fn mode_bits(self) -> u32 {
        match self {
            FileKind::Regular => S_IFREG,
            FileKind::Dir => S_IFDIR,
            FileKind::Symlink => S_IFLNK,
            FileKind::CharDevice => S_IFCHR,
            FileKind::BlockDevice => S_IFBLK,
            FileKind::Fifo => S_IFIFO,
            FileKind::Socket => S_IFSOCK,
        }
    }

    /// The type byte of a directory entry (`filetype`).
    pub fn dirent_type(self) -> u8 {
        match self {
            FileKind::Regular => 1,
            FileKind::Dir => 2,
            FileKind::CharDevice => 3,
            FileKind::BlockDevice => 4,
            FileKind::Fifo => 5,
            FileKind::Socket => 6,
            FileKind::Symlink => 7,
        }
    }
}

/// An entry of a directory.
#[derive(Debug, Clone)]
pub struct DirEntry {
    pub ino: u64,
    /// The name as text (lossy when it is not UTF-8).
    pub name: String,
    /// The name as it is on the disk.
    pub name_bytes: Vec<u8>,
    pub kind: FileKind,
}

/// What `stat` says of an inode.
#[derive(Debug, Clone)]
pub struct InodeStat {
    pub ino: u64,
    pub kind: FileKind,
    pub mode: u32,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    /// 512-byte units.
    pub blocks: u64,
    pub rdev: u64,
    pub atime: (i64, u32),
    pub mtime: (i64, u32),
    pub ctime: (i64, u32),
    pub crtime: (i64, u32),
    pub flags: u32,
    pub generation: u32,
    pub projid: u32,
}

/// `statfs`.
#[derive(Debug, Clone, Copy)]
pub struct FsStat {
    pub block_size: u64,
    pub blocks: u64,
    pub free_blocks: u64,
    pub avail_blocks: u64,
    pub files: u64,
    pub free_files: u64,
    /// For callers that think in bytes.
    pub total_bytes: u64,
    pub bytes_used: u64,
}

/// A block of metadata in memory.
struct Cached {
    data: Vec<u8>,
    dirty: bool,
}

/// An inode in memory: its bytes as they are on the disk, and its block
/// map once it was read.
pub(crate) struct Node {
    pub raw: Vec<u8>,
    pub map: Option<ExtMap>,
    pub dirty: bool,
    /// For a big directory, where each name is: block and offset.
    pub names: Option<alloc::collections::BTreeMap<Vec<u8>, (u64, u32)>>,
}

/// The blocks of metadata kept in memory before clean ones are dropped.
const CACHE_MAX: usize = 16384;
/// The inodes kept in memory before clean ones are dropped.
const NODES_MAX: usize = 32768;

pub struct Ext4 {
    pub(crate) dev: Arc<dyn BlockDevice>,
    pub(crate) sb: Vec<u8>,
    pub(crate) bs: usize,
    pub(crate) first_data_block: u64,
    pub(crate) blocks_count: u64,
    pub(crate) bpg: u32,
    pub(crate) ipg: u32,
    pub(crate) isz: usize,
    pub(crate) desc_size: usize,
    pub(crate) groups: u32,
    pub(crate) gdt: Vec<u8>,
    pub(crate) gdt_start: u64,
    dirty_groups: BTreeSet<u32>,
    pub(crate) csum: bool,
    pub(crate) seed: u32,
    pub(crate) read_only: bool,
    cache: BTreeMap<u64, Cached>,
    pub(crate) nodes: BTreeMap<u32, Node>,
    clock: fn() -> (u64, u32),
    next_generation: u32,
    /// Where the last directory went, so the next goes elsewhere.
    dir_rotor: u32,
    prepared: bool,
    /// The flex group size, in groups.
    pub(crate) flex: u32,
    pub(crate) has_extents: bool,
    pub(crate) overhead: u64,
    /// Inodes the caller holds open.
    pub(crate) open: BTreeSet<u32>,
    /// Inodes on the orphan list.
    pub(crate) orphans: BTreeSet<u32>,
    /// Disk quota, while some is on.
    pub(crate) quota: crate::quota::Quotas,
    /// Whether the caller may take the blocks kept for `s_def_resuid` /
    /// `s_def_resgid` (theirs, or `CAP_SYS_RESOURCE`), asked with them.
    reserve_ok: fn(u32, u32) -> bool,
    /// Writing out block maps: their blocks come from the reserve too.
    flushing: bool,
    /// `statfs` counts every block, metadata too (`minixdf`).
    minixdf: bool,
    /// Metadata blocks whose checksum was checked when first read from the
    /// disk (extent tree and xattr blocks); what this volume writes it seals.
    pub(crate) csum_ok: BTreeSet<u64>,
    /// Groups whose bitmap did not match its checksum: nothing is taken
    /// from them (`EXT4_GROUP_INFO_*BITMAP_CORRUPT`, ext4/010).
    pub(crate) bad_groups: BTreeSet<u32>,
}

fn no_clock() -> (u64, u32) {
    (0, 0)
}

impl Ext4 {
    /// Mount the volume on `dev`.
    pub fn mount(dev: Arc<dyn BlockDevice>, read_only: bool) -> Result<Self> {
        let mut sb = vec![0u8; SUPER_LEN];
        dev.read_at(SUPER_OFFSET, &mut sb)?;
        if le::u16(&sb, S_MAGIC) != MAGIC {
            return Err(Error::BadSuperblock);
        }
        let log = le::u32(&sb, S_LOG_BLOCK_SIZE);
        if log > 6 {
            return Err(Error::BadSuperblock);
        }
        let bs = 1024usize << log;
        let incompat = le::u32(&sb, S_FEATURE_INCOMPAT);
        let ro_compat = le::u32(&sb, S_FEATURE_RO_COMPAT);
        if incompat & !INCOMPAT_KNOWN != 0 {
            log::warn!("ext4: incompat features {:#x}", incompat & !INCOMPAT_KNOWN);
            return Err(Error::Unsupported("incompat feature"));
        }
        let mut read_only = read_only;
        if !read_only && (ro_compat & !RO_COMPAT_KNOWN != 0 || incompat & INCOMPAT_RECOVER != 0) {
            log::warn!(
                "ext4: ro_compat {:#x} / needs recovery {}: read-only",
                ro_compat & !RO_COMPAT_KNOWN,
                incompat & INCOMPAT_RECOVER != 0
            );
            return Err(Error::ReadOnly);
        }
        if ro_compat & RO_COMPAT_READONLY != 0 {
            read_only = true;
        }
        let csum = ro_compat & RO_COMPAT_METADATA_CSUM != 0;
        if csum && le::u32(&sb, S_CHECKSUM) != super_csum(&sb) {
            return Err(Error::Corrupt("superblock checksum"));
        }
        let is64 = incompat & INCOMPAT_64BIT != 0;
        let mut blocks_count = le::u32(&sb, S_BLOCKS_COUNT_LO) as u64;
        if is64 {
            blocks_count |= (le::u32(&sb, S_BLOCKS_COUNT_HI) as u64) << 32;
        }
        let bpg = le::u32(&sb, S_BLOCKS_PER_GROUP);
        let ipg = le::u32(&sb, S_INODES_PER_GROUP);
        let first_data_block = le::u32(&sb, S_FIRST_DATA_BLOCK) as u64;
        let isz = if le::u32(&sb, S_REV_LEVEL) == 0 {
            128
        } else {
            le::u16(&sb, S_INODE_SIZE) as usize
        };
        if bpg == 0 || ipg == 0 || isz < 128 || isz > bs || bpg as usize > bs * 8 {
            return Err(Error::BadSuperblock);
        }
        if le::u32(&sb, S_LOG_CLUSTER_SIZE) != log {
            return Err(Error::Unsupported("bigalloc"));
        }
        let desc_size = if is64 {
            le::u16(&sb, S_DESC_SIZE) as usize
        } else {
            32
        };
        if desc_size < 32 || desc_size > bs {
            return Err(Error::BadSuperblock);
        }
        let groups = blocks_count
            .saturating_sub(first_data_block)
            .div_ceil(bpg as u64) as u32;
        let gdt_start = first_data_block + 1;
        let gdt_len = (groups as usize * desc_size).div_ceil(bs) * bs;
        let mut gdt = vec![0u8; gdt_len];
        let per = (bs / desc_size) as u64;
        for (i, chunk) in gdt.chunks_mut(bs).enumerate() {
            let at = gdt_block_at(&sb, i as u64, first_data_block, bpg as u64, per);
            dev.read_at(at * bs as u64, chunk)?;
        }
        let seed = csum_seed(&sb);
        let flex = if incompat & INCOMPAT_FLEX_BG != 0 {
            1u32 << sb[S_LOG_GROUPS_PER_FLEX].min(31)
        } else {
            1
        };
        let fs = Ext4 {
            dev,
            sb,
            bs,
            first_data_block,
            blocks_count,
            bpg,
            ipg,
            isz,
            desc_size,
            groups,
            gdt,
            gdt_start,
            dirty_groups: BTreeSet::new(),
            csum,
            seed,
            read_only,
            cache: BTreeMap::new(),
            nodes: BTreeMap::new(),
            clock: no_clock,
            next_generation: 0,
            dir_rotor: 0,
            prepared: false,
            flex,
            has_extents: incompat & INCOMPAT_EXTENTS != 0,
            overhead: 0,
            open: BTreeSet::new(),
            orphans: BTreeSet::new(),
            quota: Default::default(),
            reserve_ok: |_, _| true,
            flushing: false,
            minixdf: false,
            csum_ok: BTreeSet::new(),
            bad_groups: BTreeSet::new(),
        };
        let mut fs = fs;
        for g in 0..fs.groups.min(4) {
            let d = fs.desc(g);
            let want = group_csum(&fs.sb, fs.seed, g, d);
            if (fs.csum || fs.ro_compat() & RO_COMPAT_GDT_CSUM != 0)
                && le::u16(d, BG_CHECKSUM) != want
            {
                return Err(Error::Corrupt("group descriptor checksum"));
            }
        }
        fs.check_journal()?;
        if !fs.read_only {
            fs.mmp_claim()?;
        }
        fs.overhead = fs.count_overhead()?;
        // Quota before the orphans, whose blocks it counts.
        fs.load_hidden_quota()?;
        if !fs.read_only {
            fs.process_orphans()?;
        }
        Ok(fs)
    }

    /// `ext4_load_journal`: a volume that says it has a journal in an inode
    /// mounts only if that journal's superblock is there (`jbd2_journal_load`
    /// checks its magic), even though this crate does not write to it: a
    /// zapped journal is for e2fsck to rebuild (ext4/012).
    fn check_journal(&mut self) -> Result<()> {
        let ino = le::u32(&self.sb, 0xE0);
        if self.compat() & COMPAT_HAS_JOURNAL == 0 || ino == 0 {
            return Ok(());
        }
        const JBD2_MAGIC: u32 = 0xC03B_3998;
        let bad = Error::Corrupt("journal superblock");
        let pblk = match self
            .map(ino)
            .map_err(|_| Error::Corrupt("journal inode"))?
            .lookup(0)
        {
            crate::extent::Mapping::Mapped { pblk, .. } => pblk,
            _ => return Err(bad),
        };
        if pblk >= self.blocks_count {
            return Err(bad);
        }
        let b = self.block(pblk)?;
        if u32::from_be_bytes([b[0], b[1], b[2], b[3]]) != JBD2_MAGIC {
            return Err(bad);
        }
        Ok(())
    }

    pub fn set_clock(&mut self, clock: fn() -> (u64, u32)) {
        self.clock = clock;
        let (s, n) = clock();
        self.next_generation = (s as u32) ^ n.rotate_left(13);
    }

    pub(crate) fn now(&self) -> (i64, u32) {
        let (s, n) = (self.clock)();
        (s as i64, n)
    }

    pub fn block_size(&self) -> usize {
        self.bs
    }

    pub fn root_ino(&self) -> u64 {
        ROOT_INO as u64
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    pub fn uuid(&self) -> [u8; 16] {
        self.sb[S_UUID..S_UUID + 16].try_into().unwrap()
    }

    pub fn label(&self) -> Vec<u8> {
        let l = &self.sb[S_VOLUME_NAME..S_VOLUME_NAME + 16];
        let end = l.iter().position(|&b| b == 0).unwrap_or(16);
        l[..end].to_vec()
    }

    pub(crate) fn incompat(&self) -> u32 {
        le::u32(&self.sb, S_FEATURE_INCOMPAT)
    }

    pub(crate) fn ro_compat(&self) -> u32 {
        le::u32(&self.sb, S_FEATURE_RO_COMPAT)
    }

    pub(crate) fn compat(&self) -> u32 {
        le::u32(&self.sb, S_FEATURE_COMPAT)
    }

    /// Set the incompat features (`encrypt`, when the first policy is set).
    pub fn set_incompat(&mut self, bits: u32) -> Result<()> {
        self.write_check()?;
        let v = self.incompat() | bits;
        le::put32(&mut self.sb, S_FEATURE_INCOMPAT, v);
        Ok(())
    }

    /// Multiple mount protection (`mmp`): the mount stamps a block.
    pub fn has_feature_mmp(&self) -> bool {
        self.incompat() & INCOMPAT_MMP != 0
    }

    pub fn has_feature_encrypt(&self) -> bool {
        self.incompat() & INCOMPAT_ENCRYPT != 0
    }

    /// The superblock's bytes (for what reads fields of it).
    pub fn superblock(&self) -> &[u8] {
        &self.sb
    }

    pub(crate) fn write_check(&mut self) -> Result<()> {
        if self.read_only {
            return Err(Error::ReadOnly);
        }
        if !self.prepared {
            self.prepared = true;
            let (s, _) = (self.clock)();
            le::put32(&mut self.sb, S_MTIME, s as u32);
            let n = le::u16(&self.sb, S_MNT_COUNT).wrapping_add(1);
            le::put16(&mut self.sb, S_MNT_COUNT, n);
        }
        Ok(())
    }

    // ---- group descriptors ----

    pub(crate) fn desc(&self, g: u32) -> &[u8] {
        let o = g as usize * self.desc_size;
        &self.gdt[o..o + self.desc_size]
    }

    pub(crate) fn desc_mut(&mut self, g: u32) -> &mut [u8] {
        self.dirty_groups.insert(g);
        let o = g as usize * self.desc_size;
        &mut self.gdt[o..o + self.desc_size]
    }

    fn lohi(&self, g: u32, lo: usize, hi: usize) -> u64 {
        let d = self.desc(g);
        let mut v = le::u32(d, lo) as u64;
        if self.desc_size >= hi + 4 {
            v |= (le::u32(d, hi) as u64) << 32;
        }
        v
    }

    pub(crate) fn lohi16(&self, g: u32, lo: usize, hi: usize) -> u32 {
        let d = self.desc(g);
        let mut v = le::u16(d, lo) as u32;
        if self.desc_size >= hi + 2 {
            v |= (le::u16(d, hi) as u32) << 16;
        }
        v
    }

    pub(crate) fn set_lohi16(&mut self, g: u32, lo: usize, hi: usize, v: u32) {
        let big = self.desc_size >= hi + 2;
        let d = self.desc_mut(g);
        le::put16(d, lo, v as u16);
        if big {
            le::put16(d, hi, (v >> 16) as u16);
        }
    }

    pub(crate) fn block_bitmap_of(&self, g: u32) -> u64 {
        self.lohi(g, BG_BLOCK_BITMAP_LO, BG_BLOCK_BITMAP_HI)
    }

    pub(crate) fn inode_bitmap_of(&self, g: u32) -> u64 {
        self.lohi(g, BG_INODE_BITMAP_LO, BG_INODE_BITMAP_HI)
    }

    pub(crate) fn inode_table_of(&self, g: u32) -> u64 {
        self.lohi(g, BG_INODE_TABLE_LO, BG_INODE_TABLE_HI)
    }

    pub(crate) fn group_free_blocks(&self, g: u32) -> u32 {
        self.lohi16(g, BG_FREE_BLOCKS_LO, BG_FREE_BLOCKS_HI)
    }

    fn group_free_inodes(&self, g: u32) -> u32 {
        self.lohi16(g, BG_FREE_INODES_LO, BG_FREE_INODES_HI)
    }

    fn group_used_dirs(&self, g: u32) -> u32 {
        self.lohi16(g, BG_USED_DIRS_LO, BG_USED_DIRS_HI)
    }

    fn group_itable_unused(&self, g: u32) -> u32 {
        self.lohi16(g, BG_ITABLE_UNUSED_LO, BG_ITABLE_UNUSED_HI)
    }

    pub(crate) fn group_flags(&self, g: u32) -> u16 {
        le::u16(self.desc(g), BG_FLAGS)
    }

    pub(crate) fn set_group_flags(&mut self, g: u32, f: u16) {
        le::put16(self.desc_mut(g), BG_FLAGS, f);
    }

    /// Whether the groups' lazy initialisation is in use (`uninit_bg`,
    /// `metadata_csum`).
    pub(crate) fn lazy_groups(&self) -> bool {
        self.ro_compat() & (RO_COMPAT_GDT_CSUM | RO_COMPAT_METADATA_CSUM) != 0
    }

    pub(crate) fn group_first(&self, g: u32) -> u64 {
        self.first_data_block + g as u64 * self.bpg as u64
    }

    pub(crate) fn group_len(&self, g: u32) -> u32 {
        let first = self.group_first(g);
        (self.blocks_count - first).min(self.bpg as u64) as u32
    }

    pub(crate) fn group_of_block(&self, b: u64) -> u32 {
        ((b.saturating_sub(self.first_data_block)) / self.bpg as u64) as u32
    }

    pub(crate) fn gdt_blocks(&self) -> u64 {
        (self.groups as u64 * self.desc_size as u64).div_ceil(self.bs as u64)
    }

    /// The descriptor blocks right after the superblock: all of them, but
    /// with `meta_bg` those before `s_first_meta_bg`.
    fn contiguous_gdt_blocks(&self) -> u64 {
        if self.incompat() & INCOMPAT_META_BG != 0 {
            self.gdt_blocks()
                .min(le::u32(&self.sb, S_FIRST_META_BG) as u64)
        } else {
            self.gdt_blocks()
        }
    }

    /// Where descriptor block `i` is on the disk.
    fn gdt_block_loc(&self, i: u64) -> u64 {
        let per = (self.bs / self.desc_size) as u64;
        gdt_block_at(&self.sb, i, self.first_data_block, self.bpg as u64, per)
    }

    /// The blocks at the start of group `g` its superblock copy and
    /// descriptor blocks take.
    pub(crate) fn group_base_meta(&self, g: u32) -> u64 {
        let per = (self.bs / self.desc_size) as u64;
        group_base_meta(&self.sb, g, self.gdt_blocks(), per)
    }

    // ---- the metadata block cache ----

    fn trim_cache(&mut self) {
        if self.cache.len() <= CACHE_MAX {
            return;
        }
        let want = self.cache.len() - CACHE_MAX / 2;
        if self.cache.values().filter(|c| !c.dirty).count() < want {
            // Mostly dirty: written out now (as `sync` would, with no
            // journal to order), or each new block scanned them all.
            for (&b, c) in self.cache.iter_mut().filter(|(_, c)| c.dirty) {
                if self.dev.write_at(b * self.bs as u64, &c.data).is_ok() {
                    c.dirty = false;
                }
            }
        }
        let clean: Vec<u64> = self
            .cache
            .iter()
            .filter(|(_, c)| !c.dirty)
            .map(|(&b, _)| b)
            .take(want)
            .collect();
        for b in clean {
            self.cache.remove(&b);
        }
    }

    fn check_block(&self, b: u64) -> Result<()> {
        if b >= self.blocks_count || b < self.gdt_start + self.contiguous_gdt_blocks() {
            return Err(Error::Corrupt("block number"));
        }
        Ok(())
    }

    pub(crate) fn block(&mut self, b: u64) -> Result<&[u8]> {
        self.check_block(b)?;
        if !self.cache.contains_key(&b) {
            self.trim_cache();
            let mut data = vec![0u8; self.bs];
            self.dev.read_at(b * self.bs as u64, &mut data)?;
            self.cache.insert(b, Cached { data, dirty: false });
        }
        Ok(&self.cache.get(&b).unwrap().data)
    }

    pub(crate) fn block_mut(&mut self, b: u64) -> Result<&mut [u8]> {
        if self.read_only {
            return Err(Error::ReadOnly);
        }
        self.block(b)?;
        let c = self.cache.get_mut(&b).unwrap();
        c.dirty = true;
        Ok(&mut c.data)
    }

    /// A block whose old bytes do not matter: zeroed, to be written.
    pub(crate) fn block_new(&mut self, b: u64) -> Result<&mut [u8]> {
        self.check_block(b)?;
        self.trim_cache();
        let bs = self.bs;
        let c = self.cache.entry(b).or_insert_with(|| Cached {
            data: vec![0u8; bs],
            dirty: true,
        });
        c.data.fill(0);
        c.dirty = true;
        Ok(&mut c.data)
    }

    /// Forget a block (freed, or about to be written as data).
    #[allow(dead_code)]
    pub(crate) fn forget_block(&mut self, b: u64) {
        self.cache.remove(&b);
    }

    pub(crate) fn forget_blocks(&mut self, start: u64, len: u64) {
        if self.cache.is_empty() {
            return;
        }
        let gone: Vec<u64> = self
            .cache
            .range(start..start + len)
            .map(|(&b, _)| b)
            .collect();
        for b in gone {
            self.cache.remove(&b);
        }
    }

    // ---- bitmaps ----

    /// The block bitmap of `g`, made in memory when the group was never
    /// used (`BLOCK_UNINIT`): what its own metadata and the metadata of
    /// the groups whose tables are in it take.
    pub(crate) fn load_block_bitmap(&mut self, g: u32) -> Result<u64> {
        let b = self.block_bitmap_of(g);
        if self.lazy_groups() && self.group_flags(g) & BG_BLOCK_UNINIT != 0 {
            let bits = self.uninit_block_bitmap(g);
            self.block_new(b)?.copy_from_slice(&bits);
            let f = self.group_flags(g) & !BG_BLOCK_UNINIT;
            self.set_group_flags(g, f);
            // Made here: its checksum is written at the next seal.
            self.csum_ok.insert(b);
        } else {
            self.block(b)?;
            let n = self.bpg as usize / 8;
            self.check_bitmap(g, b, n, BG_BLOCK_BITMAP_CSUM_LO, BG_BLOCK_BITMAP_CSUM_HI)?;
        }
        Ok(b)
    }

    /// `ext4_*_bitmap_csum_verify`, once, when the bitmap is first read: a
    /// group whose bitmap does not match is left alone from then on.
    fn check_bitmap(&mut self, g: u32, b: u64, n: usize, lo: usize, hi: usize) -> Result<()> {
        if self.bad_groups.contains(&g) {
            return Err(Error::Corrupt("group bitmap checksum"));
        }
        if !self.csum || self.csum_ok.contains(&b) {
            return Ok(());
        }
        let c = crc32c(self.seed, &self.block(b)?[..n]);
        let mask = if self.desc_size >= hi + 2 {
            u32::MAX
        } else {
            0xFFFF
        };
        if c & mask != self.lohi16(g, lo, hi) {
            log::warn!("ext4: group {g} bitmap at block {b} does not match its checksum");
            self.bad_groups.insert(g);
            return Err(Error::Corrupt("group bitmap checksum"));
        }
        self.csum_ok.insert(b);
        Ok(())
    }

    fn uninit_block_bitmap(&self, g: u32) -> Vec<u8> {
        let mut bits = vec![0u8; self.bs];
        let first = self.group_first(g);
        let len = self.group_len(g) as u64;
        let mut mark = |blk: u64, n: u64| {
            for x in blk..blk + n {
                if x >= first && x < first + len {
                    let i = (x - first) as usize;
                    bits[i / 8] |= 1 << (i % 8);
                }
            }
        };
        // The superblock (block 0 of the group, or 1 with 1 KiB blocks
        // where the first data block is 1), the descriptors and the blocks
        // kept for their growth.
        mark(first, self.group_base_meta(g));
        let itable_blocks = (self.ipg as u64 * self.isz as u64).div_ceil(self.bs as u64);
        for h in 0..self.groups {
            mark(self.block_bitmap_of(h), 1);
            mark(self.inode_bitmap_of(h), 1);
            mark(self.inode_table_of(h), itable_blocks);
        }
        for i in len as usize..self.bs * 8 {
            bits[i / 8] |= 1 << (i % 8);
        }
        bits
    }

    fn load_inode_bitmap(&mut self, g: u32) -> Result<u64> {
        let b = self.inode_bitmap_of(g);
        if self.lazy_groups() && self.group_flags(g) & BG_INODE_UNINIT != 0 {
            let ipg = self.ipg as usize;
            let bits = self.block_new(b)?;
            for i in ipg..bits.len() * 8 {
                bits[i / 8] |= 1 << (i % 8);
            }
            let f = self.group_flags(g) & !BG_INODE_UNINIT;
            self.set_group_flags(g, f);
            self.csum_ok.insert(b);
        } else {
            self.block(b)?;
            let n = self.ipg as usize / 8;
            self.check_bitmap(g, b, n, BG_INODE_BITMAP_CSUM_LO, BG_INODE_BITMAP_CSUM_HI)?;
        }
        Ok(b)
    }

    fn bitmap_csums(&mut self, g: u32) -> Result<()> {
        if !self.csum {
            return Ok(());
        }
        let flags = self.group_flags(g);
        if flags & BG_BLOCK_UNINIT == 0 {
            let b = self.block_bitmap_of(g);
            let n = self.bpg as usize / 8;
            let c = crc32c(self.seed, &self.block(b)?[..n]);
            self.set_lohi16(g, BG_BLOCK_BITMAP_CSUM_LO, BG_BLOCK_BITMAP_CSUM_HI, c);
        }
        if flags & BG_INODE_UNINIT == 0 {
            let b = self.inode_bitmap_of(g);
            let n = self.ipg as usize / 8;
            let c = crc32c(self.seed, &self.block(b)?[..n]);
            self.set_lohi16(g, BG_INODE_BITMAP_CSUM_LO, BG_INODE_BITMAP_CSUM_HI, c);
        }
        Ok(())
    }

    // ---- block allocation ----

    pub(crate) fn free_blocks_total(&self) -> u64 {
        (0..self.groups)
            .map(|g| self.group_free_blocks(g) as u64)
            .sum()
    }

    /// Up to `want` free blocks in a row, from `goal` on: where they start
    /// and how many.
    /// `minixdf` (`true`) or `bsddf`: whether `statfs` says the volume's
    /// size whole, or less what its metadata takes (the default).
    pub fn set_minixdf(&mut self, on: bool) {
        self.minixdf = on;
    }

    /// Who may take the reserved blocks (`resuid=`/`resgid=` and root's
    /// share, `ext4_has_free_clusters`): `ok(resuid, resgid)` answers for
    /// the caller. Without it everyone may.
    pub fn set_reserve_check(&mut self, ok: fn(u32, u32) -> bool) {
        self.reserve_ok = ok;
    }

    fn reserved_blocks(&self) -> u64 {
        let mut r = le::u32(&self.sb, S_R_BLOCKS_COUNT_LO) as u64;
        if self.incompat() & INCOMPAT_64BIT != 0 {
            r |= (le::u32(&self.sb, S_R_BLOCKS_COUNT_HI) as u64) << 32;
        }
        r
    }

    pub(crate) fn alloc_blocks(&mut self, goal: u64, want: u32) -> Result<(u64, u32)> {
        self.write_check()?;
        let mut want = want.max(1);
        let reserved = self.reserved_blocks();
        if reserved != 0 && !self.flushing {
            let (uid, gid) = (
                le::u16(&self.sb, S_DEF_RESUID) as u32,
                le::u16(&self.sb, S_DEF_RESGID) as u32,
            );
            if !(self.reserve_ok)(uid, gid) {
                let usable = self.free_blocks_total().saturating_sub(reserved);
                if usable == 0 {
                    return Err(Error::NoSpace);
                }
                want = want.min(usable.min(u32::MAX as u64) as u32);
            }
        }
        let goal = if goal >= self.first_data_block && goal < self.blocks_count {
            goal
        } else {
            self.first_data_block
        };
        let g0 = self.group_of_block(goal);
        for k in 0..=self.groups {
            let g = (g0 + k) % self.groups;
            if self.group_free_blocks(g) == 0 {
                continue;
            }
            let start_bit = if k == 0 {
                (goal - self.group_first(g)) as usize
            } else {
                0
            };
            let len = self.group_len(g) as usize;
            let bb = match self.load_block_bitmap(g) {
                Err(Error::Corrupt(_)) => continue,
                r => r?,
            };
            let bits = self.block(bb)?;
            let found = find_zero(bits, start_bit, len).or_else(|| {
                if start_bit > 0 {
                    find_zero(bits, 0, start_bit)
                } else {
                    None
                }
            });
            let Some(i) = found else {
                continue;
            };
            let mut n = 1usize;
            while n < want as usize && i + n < len && bits[(i + n) / 8] & (1 << ((i + n) % 8)) == 0
            {
                n += 1;
            }
            let bits = self.block_mut(bb)?;
            for x in i..i + n {
                bits[x / 8] |= 1 << (x % 8);
            }
            let free = self.group_free_blocks(g) - n as u32;
            self.set_lohi16(g, BG_FREE_BLOCKS_LO, BG_FREE_BLOCKS_HI, free);
            let start = self.group_first(g) + i as u64;
            self.forget_blocks(start, n as u64);
            return Ok((start, n as u32));
        }
        Err(Error::NoSpace)
    }

    pub(crate) fn free_blocks(&mut self, mut start: u64, mut len: u64) -> Result<()> {
        self.forget_blocks(start, len);
        // What was checked there is not any more: the blocks go.
        let mut tail = self.csum_ok.split_off(&start);
        let mut after = tail.split_off(&start.saturating_add(len));
        self.csum_ok.append(&mut after);
        while len > 0 {
            let g = self.group_of_block(start);
            let first = self.group_first(g);
            let i = (start - first) as usize;
            let n = len.min(self.group_len(g) as u64 - i as u64) as usize;
            // A group whose bitmap is corrupt is not written to: what it
            // would free stays taken until e2fsck (`ext4_free_blocks`).
            let bb = match self.load_block_bitmap(g) {
                Err(Error::Corrupt(_)) => {
                    start += n as u64;
                    len -= n as u64;
                    continue;
                }
                r => r?,
            };
            let bits = self.block_mut(bb)?;
            let mut freed = 0;
            for x in i..i + n {
                if bits[x / 8] & (1 << (x % 8)) != 0 {
                    bits[x / 8] &= !(1 << (x % 8));
                    freed += 1;
                } else {
                    log::warn!("ext4: block {} freed twice", first + x as u64);
                }
            }
            let free = self.group_free_blocks(g) + freed;
            self.set_lohi16(g, BG_FREE_BLOCKS_LO, BG_FREE_BLOCKS_HI, free);
            start += n as u64;
            len -= n as u64;
        }
        Ok(())
    }

    // ---- inodes ----

    fn inode_place(&self, ino: u32) -> Result<(u64, usize)> {
        if ino == 0 || ino > le::u32(&self.sb, S_INODES_COUNT) {
            return Err(Error::Corrupt("inode number"));
        }
        let g = (ino - 1) / self.ipg;
        let i = ((ino - 1) % self.ipg) as usize;
        let byte = i * self.isz;
        Ok((
            self.inode_table_of(g) + (byte / self.bs) as u64,
            byte % self.bs,
        ))
    }

    fn trim_nodes(&mut self) -> Result<()> {
        if self.nodes.len() <= NODES_MAX {
            return Ok(());
        }
        let want = self.nodes.len() - NODES_MAX / 2;
        let evictable = |n: &Node| n.names.is_none() && n.map.as_ref().is_none_or(|m| !m.dirty);
        let clean = self
            .nodes
            .values()
            .filter(|n| !n.dirty && evictable(n))
            .count();
        if clean < want {
            // Thousands of new inodes and no sync: their bytes go to their
            // table blocks, or every new inode scanned them all again.
            let dirty: Vec<u32> = self
                .nodes
                .iter()
                .filter(|(_, n)| n.dirty && evictable(n))
                .map(|(&i, _)| i)
                .collect();
            for ino in dirty {
                self.store_inode(ino)?;
            }
        }
        let clean: Vec<u32> = self
            .nodes
            .iter()
            .filter(|(_, n)| !n.dirty && evictable(n))
            .map(|(&i, _)| i)
            .take(want)
            .collect();
        for i in clean {
            self.nodes.remove(&i);
        }
        Ok(())
    }

    /// The inode `ino`, read once.
    pub(crate) fn node(&mut self, ino: u32) -> Result<&mut Node> {
        if !self.nodes.contains_key(&ino) {
            self.trim_nodes()?;
            let (b, o) = self.inode_place(ino)?;
            let isz = self.isz;
            let raw = self.block(b)?[o..o + isz].to_vec();
            self.nodes.insert(
                ino,
                Node {
                    raw,
                    map: None,
                    dirty: false,
                    names: None,
                },
            );
        }
        Ok(self.nodes.get_mut(&ino).unwrap())
    }

    pub(crate) fn inode_csum_seed(&self, ino: u32, generation: u32) -> u32 {
        let c = crc32c(self.seed, &ino.to_le_bytes());
        crc32c(c, &generation.to_le_bytes())
    }

    fn inode_csum(&self, ino: u32, raw: &[u8]) -> u32 {
        let gen = le::u32(raw, I_GENERATION);
        let mut c = self.inode_csum_seed(ino, gen);
        c = crc32c(c, &raw[..I_CHECKSUM_LO]);
        c = crc32c(c, &[0, 0]);
        c = crc32c(c, &raw[I_CHECKSUM_LO + 2..GOOD_OLD_INODE_SIZE]);
        if raw.len() > GOOD_OLD_INODE_SIZE {
            let extra = le::u16(raw, I_EXTRA_ISIZE) as usize;
            if extra >= 4 {
                c = crc32c(c, &raw[GOOD_OLD_INODE_SIZE..I_CHECKSUM_HI]);
                c = crc32c(c, &[0, 0]);
                c = crc32c(c, &raw[I_CHECKSUM_HI + 2..]);
            } else {
                c = crc32c(c, &raw[GOOD_OLD_INODE_SIZE..]);
            }
        }
        c
    }

    /// Write inode `ino`'s bytes to its block, with its checksum.
    pub(crate) fn store_inode(&mut self, ino: u32) -> Result<()> {
        let mut raw = core::mem::take(&mut self.nodes.get_mut(&ino).unwrap().raw);
        if self.csum {
            let c = self.inode_csum(ino, &raw);
            le::put16(&mut raw, I_CHECKSUM_LO, c as u16);
            if raw.len() > GOOD_OLD_INODE_SIZE && le::u16(&raw, I_EXTRA_ISIZE) >= 4 {
                le::put16(&mut raw, I_CHECKSUM_HI, (c >> 16) as u16);
            }
        }
        let (b, o) = self.inode_place(ino)?;
        let r = self
            .block_mut(b)
            .map(|blk| blk[o..o + raw.len()].copy_from_slice(&raw));
        let n = self.nodes.get_mut(&ino).unwrap();
        n.raw = raw;
        n.dirty = false;
        r
    }

    /// A free inode, near `parent`'s group for a file, in a group with
    /// room for a directory.
    pub(crate) fn alloc_inode(&mut self, parent: u32, dir: bool) -> Result<u32> {
        self.write_check()?;
        let pg = (parent.max(1) - 1) / self.ipg;
        let start = if dir {
            // Spread directories over the flex groups, as Orlov does.
            let avg = (0..self.groups)
                .map(|g| self.group_free_inodes(g) as u64)
                .sum::<u64>()
                / self.groups as u64;
            let mut pick = None;
            for k in 0..self.groups {
                let g = (self.dir_rotor + k) % self.groups;
                if self.group_free_inodes(g) as u64 >= avg.max(1) {
                    pick = Some(g);
                    break;
                }
            }
            let g = pick.unwrap_or(pg);
            self.dir_rotor = (g + self.flex) % self.groups;
            g
        } else {
            pg
        };
        let first_ino = le::u32(&self.sb, S_FIRST_INO);
        for k in 0..self.groups {
            let g = (start + k) % self.groups;
            if self.group_free_inodes(g) == 0 {
                continue;
            }
            let ib = match self.load_inode_bitmap(g) {
                Err(Error::Corrupt(_)) => continue,
                r => r?,
            };
            let low = if g == 0 { first_ino as usize - 1 } else { 0 };
            let ipg = self.ipg as usize;
            let bits = self.block(ib)?;
            let Some(i) = find_zero(bits, low, ipg) else {
                continue;
            };
            self.block_mut(ib)?[i / 8] |= 1 << (i % 8);
            let free = self.group_free_inodes(g) - 1;
            self.set_lohi16(g, BG_FREE_INODES_LO, BG_FREE_INODES_HI, free);
            if dir {
                let d = self.group_used_dirs(g) + 1;
                self.set_lohi16(g, BG_USED_DIRS_LO, BG_USED_DIRS_HI, d);
            }
            if self.lazy_groups() {
                let unused = self.group_itable_unused(g);
                let used = self.ipg - unused;
                if i as u32 >= used {
                    self.set_lohi16(
                        g,
                        BG_ITABLE_UNUSED_LO,
                        BG_ITABLE_UNUSED_HI,
                        self.ipg - i as u32 - 1,
                    );
                }
            }
            let ino = g * self.ipg + i as u32 + 1;
            let fresh = vec![0u8; self.isz];
            self.nodes.insert(
                ino,
                Node {
                    raw: fresh,
                    map: None,
                    dirty: true,
                    names: None,
                },
            );
            return Ok(ino);
        }
        Err(Error::NoSpace)
    }

    pub(crate) fn free_inode_bit(&mut self, ino: u32, dir: bool) -> Result<()> {
        let g = (ino - 1) / self.ipg;
        let i = ((ino - 1) % self.ipg) as usize;
        let ib = match self.load_inode_bitmap(g) {
            Err(Error::Corrupt(_)) => return Ok(()),
            r => r?,
        };
        let bits = self.block_mut(ib)?;
        if bits[i / 8] & (1 << (i % 8)) == 0 {
            log::warn!("ext4: inode {ino} freed twice");
            return Ok(());
        }
        bits[i / 8] &= !(1 << (i % 8));
        let free = self.group_free_inodes(g) + 1;
        self.set_lohi16(g, BG_FREE_INODES_LO, BG_FREE_INODES_HI, free);
        if dir {
            let d = self.group_used_dirs(g).saturating_sub(1);
            self.set_lohi16(g, BG_USED_DIRS_LO, BG_USED_DIRS_HI, d);
        }
        Ok(())
    }

    pub(crate) fn new_generation(&mut self) -> u32 {
        self.next_generation = self
            .next_generation
            .wrapping_mul(1_103_515_245)
            .wrapping_add(12345);
        self.next_generation
    }

    // ---- writing it all out ----

    /// The last of a mount: everything to the disk, and the volume marked
    /// as no host's (multiple mount protection).
    pub fn unmount(&mut self) -> Result<()> {
        self.sync()?;
        self.mmp_release()
    }

    /// Everything changed goes to the disk.
    pub fn sync(&mut self) -> Result<()> {
        if self.read_only {
            return Ok(());
        }
        // Block maps first: they may take or give back blocks.
        let mapped: Vec<u32> = self
            .nodes
            .iter()
            .filter(|(_, n)| n.map.as_ref().is_some_and(|m| m.dirty))
            .map(|(&i, _)| i)
            .collect();
        self.flushing = true;
        let flushed = mapped.into_iter().try_for_each(|ino| self.flush_map(ino));
        self.flushing = false;
        flushed?;
        let dirty: Vec<u32> = self
            .nodes
            .iter()
            .filter(|(_, n)| n.dirty)
            .map(|(&i, _)| i)
            .collect();
        for ino in dirty {
            // Best effort, as Linux: an inode that cannot grow is written
            // as it is.
            let _ = self.expand_extra_isize(ino);
            self.store_inode(ino)?;
        }
        let groups: Vec<u32> = self.dirty_groups.iter().copied().collect();
        for &g in &groups {
            self.bitmap_csums(g)?;
        }
        let blocks: Vec<u64> = self
            .cache
            .iter()
            .filter(|(_, c)| c.dirty)
            .map(|(&b, _)| b)
            .collect();
        for b in blocks {
            let c = self.cache.get_mut(&b).unwrap();
            self.dev.write_at(b * self.bs as u64, &c.data)?;
            c.dirty = false;
        }
        if !groups.is_empty() || self.prepared {
            let mut gdt_blocks = BTreeSet::new();
            for &g in &groups {
                let o = g as usize * self.desc_size;
                let d = self.desc(g).to_vec();
                let c = group_csum(&self.sb, self.seed, g, &d);
                le::put16(&mut self.gdt[o..], BG_CHECKSUM, c);
                gdt_blocks.insert(o / self.bs);
            }
            for i in gdt_blocks {
                let bytes = &self.gdt[i * self.bs..(i + 1) * self.bs];
                self.dev
                    .write_at(self.gdt_block_loc(i as u64) * self.bs as u64, bytes)?;
            }
            self.dirty_groups.clear();
            self.write_super()?;
        }
        self.dev.sync()
    }

    fn write_super(&mut self) -> Result<()> {
        let free_blocks = self.free_blocks_total();
        let free_inodes: u64 = (0..self.groups)
            .map(|g| self.group_free_inodes(g) as u64)
            .sum();
        le::put32(&mut self.sb, S_FREE_BLOCKS_LO, free_blocks as u32);
        if self.incompat() & INCOMPAT_64BIT != 0 {
            le::put32(&mut self.sb, S_FREE_BLOCKS_HI, (free_blocks >> 32) as u32);
        }
        le::put32(&mut self.sb, S_FREE_INODES, free_inodes as u32);
        let (s, _) = (self.clock)();
        le::put32(&mut self.sb, S_WTIME, s as u32);
        if self.csum {
            let c = super_csum(&self.sb);
            le::put32(&mut self.sb, S_CHECKSUM, c);
        }
        self.dev.write_at(SUPER_OFFSET, &self.sb)
    }

    pub fn fsinfo(&self) -> FsStat {
        let free = self.free_blocks_total();
        let r = self.reserved_blocks();
        let free_files: u64 = (0..self.groups)
            .map(|g| self.group_free_inodes(g) as u64)
            .sum();
        // What metadata takes is not counted as the disk's (Linux's
        // `s_overhead`): the groups' tables and the copies of the
        // superblock.
        let overhead = if self.minixdf { 0 } else { self.overhead };
        let blocks = self.blocks_count - overhead;
        FsStat {
            block_size: self.bs as u64,
            blocks,
            free_blocks: free,
            avail_blocks: free.saturating_sub(r),
            files: le::u32(&self.sb, S_INODES_COUNT) as u64,
            free_files,
            total_bytes: blocks * self.bs as u64,
            bytes_used: (blocks - free.min(blocks)) * self.bs as u64,
        }
    }

    pub(crate) fn count_overhead(&mut self) -> Result<u64> {
        let ov = le::u32(&self.sb, 0x248) as u64;
        if ov != 0 {
            return Ok(ov);
        }
        let itable_blocks = (self.ipg as u64 * self.isz as u64).div_ceil(self.bs as u64);
        let mut n = self.first_data_block;
        for g in 0..self.groups {
            n += self.group_base_meta(g) + 2 + itable_blocks;
        }
        // The journal is a file, and Linux counts it too.
        if self.compat() & COMPAT_HAS_JOURNAL != 0 && le::u32(&self.sb, 0xE0) == JOURNAL_INO {
            let size = crate::ops::inode_size(&self.node(JOURNAL_INO)?.raw);
            n += size / self.bs as u64;
        }
        Ok(n)
    }
}

/// The first clear bit in `bits` in `[from, to)`.
fn find_zero(bits: &[u8], from: usize, to: usize) -> Option<usize> {
    let mut i = from;
    while i < to {
        if i.is_multiple_of(8) && i + 8 <= to && bits[i / 8] == 0xFF {
            i += 8;
            continue;
        }
        if bits[i / 8] & (1 << (i % 8)) == 0 {
            return Some(i);
        }
        i += 1;
    }
    None
}
