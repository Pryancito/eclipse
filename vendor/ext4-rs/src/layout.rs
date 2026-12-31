//! Where things are in ext4's on-disk structures (Linux `fs/ext4/ext4.h`).

use crate::crc::{crc16, crc32c};
use crate::le;

pub const SUPER_OFFSET: u64 = 1024;
pub const SUPER_LEN: usize = 1024;
pub const MAGIC: u16 = 0xEF53;

// Superblock fields.
pub const S_INODES_COUNT: usize = 0x0;
pub const S_BLOCKS_COUNT_LO: usize = 0x4;
pub const S_R_BLOCKS_COUNT_LO: usize = 0x8;
pub const S_DEF_RESUID: usize = 0x50;
pub const S_DEF_RESGID: usize = 0x52;
pub const S_FREE_BLOCKS_LO: usize = 0xC;
pub const S_FREE_INODES: usize = 0x10;
pub const S_FIRST_DATA_BLOCK: usize = 0x14;
pub const S_LOG_BLOCK_SIZE: usize = 0x18;
pub const S_LOG_CLUSTER_SIZE: usize = 0x1C;
pub const S_BLOCKS_PER_GROUP: usize = 0x20;
pub const S_CLUSTERS_PER_GROUP: usize = 0x24;
pub const S_INODES_PER_GROUP: usize = 0x28;
pub const S_MTIME: usize = 0x2C;
pub const S_WTIME: usize = 0x30;
pub const S_MNT_COUNT: usize = 0x34;
pub const S_MAGIC: usize = 0x38;
pub const S_STATE: usize = 0x3A;
pub const S_REV_LEVEL: usize = 0x4C;
pub const S_FIRST_INO: usize = 0x54;
pub const S_INODE_SIZE: usize = 0x58;
pub const S_FEATURE_COMPAT: usize = 0x5C;
pub const S_FEATURE_INCOMPAT: usize = 0x60;
pub const S_FEATURE_RO_COMPAT: usize = 0x64;
pub const S_UUID: usize = 0x68;
pub const S_VOLUME_NAME: usize = 0x78;
pub const S_RESERVED_GDT_BLOCKS: usize = 0xCE;
pub const S_LAST_ORPHAN: usize = 0xE8;
pub const S_HASH_SEED: usize = 0xEC;
pub const S_DEF_HASH_VERSION: usize = 0xFC;
pub const S_DESC_SIZE: usize = 0xFE;
pub const S_BLOCK_GROUP_NR: usize = 0x5A;
pub const S_FIRST_META_BG: usize = 0x104;
pub const S_OVERHEAD_CLUSTERS: usize = 0x248;
pub const S_BLOCKS_COUNT_HI: usize = 0x150;
pub const S_R_BLOCKS_COUNT_HI: usize = 0x154;
pub const S_FREE_BLOCKS_HI: usize = 0x158;
pub const S_MIN_EXTRA_ISIZE: usize = 0x15C;
pub const S_WANT_EXTRA_ISIZE: usize = 0x15E;
pub const S_FLAGS: usize = 0x160;
pub const S_LOG_GROUPS_PER_FLEX: usize = 0x174;
pub const S_CHECKSUM_TYPE: usize = 0x175;
pub const S_KBYTES_WRITTEN: usize = 0x178;
/// The hidden quota files (`quota` feature): user, group, project.
pub const S_USR_QUOTA_INUM: usize = 0x240;
pub const S_GRP_QUOTA_INUM: usize = 0x244;
pub const S_PRJ_QUOTA_INUM: usize = 0x26C;
pub const S_ENCRYPT_ALGOS: usize = 0x254;
pub const S_ENCRYPT_PW_SALT: usize = 0x258;
pub const S_CHECKSUM_SEED: usize = 0x270;
pub const S_ENCODING: usize = 0x27C;
pub const S_ORPHAN_FILE_INUM: usize = 0x280;
pub const S_CHECKSUM: usize = 0x3FC;

pub const STATE_VALID: u16 = 1;

// Features.
pub const COMPAT_HAS_JOURNAL: u32 = 0x4;
pub const COMPAT_EXT_ATTR: u32 = 0x8;
pub const COMPAT_RESIZE_INODE: u32 = 0x10;
pub const COMPAT_DIR_INDEX: u32 = 0x20;
pub const COMPAT_SPARSE_SUPER2: u32 = 0x200;
pub const COMPAT_FAST_COMMIT: u32 = 0x400;
pub const COMPAT_STABLE_INODES: u32 = 0x800;
pub const COMPAT_ORPHAN_FILE: u32 = 0x1000;

pub const INCOMPAT_COMPRESSION: u32 = 0x1;
pub const INCOMPAT_FILETYPE: u32 = 0x2;
pub const INCOMPAT_RECOVER: u32 = 0x4;
pub const INCOMPAT_JOURNAL_DEV: u32 = 0x8;
pub const INCOMPAT_META_BG: u32 = 0x10;
pub const INCOMPAT_EXTENTS: u32 = 0x40;
pub const INCOMPAT_64BIT: u32 = 0x80;
pub const INCOMPAT_MMP: u32 = 0x100;
pub const INCOMPAT_FLEX_BG: u32 = 0x200;
pub const INCOMPAT_EA_INODE: u32 = 0x400;
pub const INCOMPAT_DIRDATA: u32 = 0x1000;
pub const INCOMPAT_CSUM_SEED: u32 = 0x2000;
pub const INCOMPAT_LARGEDIR: u32 = 0x4000;
pub const INCOMPAT_INLINE_DATA: u32 = 0x8000;
pub const INCOMPAT_ENCRYPT: u32 = 0x10000;
pub const INCOMPAT_CASEFOLD: u32 = 0x20000;

pub const RO_COMPAT_SPARSE_SUPER: u32 = 0x1;
pub const RO_COMPAT_LARGE_FILE: u32 = 0x2;
pub const RO_COMPAT_HUGE_FILE: u32 = 0x8;
pub const RO_COMPAT_GDT_CSUM: u32 = 0x10;
pub const RO_COMPAT_DIR_NLINK: u32 = 0x20;
pub const RO_COMPAT_EXTRA_ISIZE: u32 = 0x40;
pub const RO_COMPAT_QUOTA: u32 = 0x100;
pub const RO_COMPAT_BIGALLOC: u32 = 0x200;
pub const RO_COMPAT_METADATA_CSUM: u32 = 0x400;
pub const RO_COMPAT_READONLY: u32 = 0x1000;
pub const RO_COMPAT_PROJECT: u32 = 0x2000;
pub const RO_COMPAT_VERITY: u32 = 0x8000;
pub const RO_COMPAT_ORPHAN_PRESENT: u32 = 0x10000;

/// What this code reads and writes. A volume with an incompat feature
/// outside these is not mounted; with a ro_compat one outside them, only
/// read-only.
pub const INCOMPAT_KNOWN: u32 = INCOMPAT_FILETYPE
    | INCOMPAT_META_BG
    | INCOMPAT_MMP
    | INCOMPAT_RECOVER
    | INCOMPAT_EXTENTS
    | INCOMPAT_64BIT
    | INCOMPAT_FLEX_BG
    | INCOMPAT_CSUM_SEED
    | INCOMPAT_LARGEDIR
    | INCOMPAT_ENCRYPT;
pub const RO_COMPAT_KNOWN: u32 = RO_COMPAT_SPARSE_SUPER
    | RO_COMPAT_LARGE_FILE
    | RO_COMPAT_HUGE_FILE
    | RO_COMPAT_GDT_CSUM
    | RO_COMPAT_DIR_NLINK
    | RO_COMPAT_EXTRA_ISIZE
    | RO_COMPAT_METADATA_CSUM
    | RO_COMPAT_PROJECT
    | RO_COMPAT_QUOTA
    | RO_COMPAT_VERITY;

// Group descriptor fields.
pub const BG_BLOCK_BITMAP_LO: usize = 0x0;
pub const BG_INODE_BITMAP_LO: usize = 0x4;
pub const BG_INODE_TABLE_LO: usize = 0x8;
pub const BG_FREE_BLOCKS_LO: usize = 0xC;
pub const BG_FREE_INODES_LO: usize = 0xE;
pub const BG_USED_DIRS_LO: usize = 0x10;
pub const BG_FLAGS: usize = 0x12;
pub const BG_BLOCK_BITMAP_CSUM_LO: usize = 0x18;
pub const BG_INODE_BITMAP_CSUM_LO: usize = 0x1A;
pub const BG_ITABLE_UNUSED_LO: usize = 0x1C;
pub const BG_CHECKSUM: usize = 0x1E;
pub const BG_BLOCK_BITMAP_HI: usize = 0x20;
pub const BG_INODE_BITMAP_HI: usize = 0x24;
pub const BG_INODE_TABLE_HI: usize = 0x28;
pub const BG_FREE_BLOCKS_HI: usize = 0x2C;
pub const BG_FREE_INODES_HI: usize = 0x2E;
pub const BG_USED_DIRS_HI: usize = 0x30;
pub const BG_ITABLE_UNUSED_HI: usize = 0x32;
pub const BG_BLOCK_BITMAP_CSUM_HI: usize = 0x38;
pub const BG_INODE_BITMAP_CSUM_HI: usize = 0x3A;

pub const BG_INODE_UNINIT: u16 = 1;
pub const BG_BLOCK_UNINIT: u16 = 2;
pub const BG_INODE_ZEROED: u16 = 4;

// Inode fields.
pub const I_MODE: usize = 0x0;
pub const I_UID: usize = 0x2;
pub const I_SIZE_LO: usize = 0x4;
pub const I_ATIME: usize = 0x8;
pub const I_CTIME: usize = 0xC;
pub const I_MTIME: usize = 0x10;
pub const I_DTIME: usize = 0x14;
pub const I_GID: usize = 0x18;
pub const I_LINKS: usize = 0x1A;
pub const I_BLOCKS_LO: usize = 0x1C;
pub const I_FLAGS: usize = 0x20;
pub const I_VERSION: usize = 0x24;
pub const I_BLOCK: usize = 0x28;
pub const I_BLOCK_LEN: usize = 60;
pub const I_GENERATION: usize = 0x64;
pub const I_FILE_ACL_LO: usize = 0x68;
pub const I_SIZE_HIGH: usize = 0x6C;
pub const I_BLOCKS_HIGH: usize = 0x74;
pub const I_FILE_ACL_HIGH: usize = 0x76;
pub const I_UID_HIGH: usize = 0x78;
pub const I_GID_HIGH: usize = 0x7A;
pub const I_CHECKSUM_LO: usize = 0x7C;
pub const GOOD_OLD_INODE_SIZE: usize = 128;
pub const I_EXTRA_ISIZE: usize = 0x80;
pub const I_CHECKSUM_HI: usize = 0x82;
pub const I_CTIME_EXTRA: usize = 0x84;
pub const I_MTIME_EXTRA: usize = 0x88;
pub const I_ATIME_EXTRA: usize = 0x8C;
pub const I_CRTIME: usize = 0x90;
pub const I_CRTIME_EXTRA: usize = 0x94;
pub const I_VERSION_HI: usize = 0x98;
pub const I_PROJID: usize = 0x9C;

// Inode flags.
pub const FL_SECRM: u32 = 0x1;
pub const FL_UNRM: u32 = 0x2;
pub const FL_COMPR: u32 = 0x4;
pub const FL_SYNC: u32 = 0x8;
pub const FL_IMMUTABLE: u32 = 0x10;
pub const FL_APPEND: u32 = 0x20;
pub const FL_NODUMP: u32 = 0x40;
pub const FL_NOATIME: u32 = 0x80;
pub const FL_ENCRYPT: u32 = 0x800;
pub const FL_INDEX: u32 = 0x1000;
pub const FL_JOURNAL_DATA: u32 = 0x4000;
pub const FL_NOTAIL: u32 = 0x8000;
pub const FL_DIRSYNC: u32 = 0x10000;
pub const FL_TOPDIR: u32 = 0x20000;
pub const FL_HUGE_FILE: u32 = 0x40000;
pub const FL_EXTENTS: u32 = 0x80000;
pub const FL_VERITY: u32 = 0x100000;
pub const FL_EA_INODE: u32 = 0x200000;
pub const FL_DAX: u32 = 0x2000000;
pub const FL_INLINE_DATA: u32 = 0x10000000;
pub const FL_PROJINHERIT: u32 = 0x20000000;
pub const FL_CASEFOLD: u32 = 0x40000000;
/// What `FS_IOC_SETFLAGS` may change (`EXT4_FL_USER_MODIFIABLE`).
pub const FL_USER_MODIFIABLE: u32 = 0x604BC0FF;
/// What `FS_IOC_GETFLAGS` shows (`EXT4_FL_USER_VISIBLE`).
pub const FL_USER_VISIBLE: u32 = 0x705BDFFF;

// Special inodes.
pub const ROOT_INO: u32 = 2;
pub const RESIZE_INO: u32 = 7;
pub const JOURNAL_INO: u32 = 8;

pub const S_IFMT: u32 = 0o170000;
pub const S_IFSOCK: u32 = 0o140000;
pub const S_IFLNK: u32 = 0o120000;
pub const S_IFREG: u32 = 0o100000;
pub const S_IFBLK: u32 = 0o060000;
pub const S_IFDIR: u32 = 0o040000;
pub const S_IFCHR: u32 = 0o020000;
pub const S_IFIFO: u32 = 0o010000;

/// The checksum of a superblock (`ext4_superblock_csum`).
pub fn super_csum(sb: &[u8]) -> u32 {
    crc32c(!0, &sb[..S_CHECKSUM])
}

/// The checksum seed of a volume: `s_checksum_seed` when the volume keeps
/// one (`csum_seed`), else from its UUID.
pub fn csum_seed(sb: &[u8]) -> u32 {
    if le::u32(sb, S_FEATURE_INCOMPAT) & INCOMPAT_CSUM_SEED != 0 {
        le::u32(sb, S_CHECKSUM_SEED)
    } else {
        crc32c(!0, &sb[S_UUID..S_UUID + 16])
    }
}

/// The checksum of group descriptor `group` (`ext4_group_desc_csum`).
pub fn group_csum(sb: &[u8], seed: u32, group: u32, desc: &[u8]) -> u16 {
    let ro = le::u32(sb, S_FEATURE_RO_COMPAT);
    let g = group.to_le_bytes();
    if ro & RO_COMPAT_METADATA_CSUM != 0 {
        let mut c = crc32c(seed, &g);
        c = crc32c(c, &desc[..BG_CHECKSUM]);
        c = crc32c(c, &[0, 0]);
        if desc.len() > BG_CHECKSUM + 2 {
            c = crc32c(c, &desc[BG_CHECKSUM + 2..]);
        }
        (c & 0xFFFF) as u16
    } else if ro & RO_COMPAT_GDT_CSUM != 0 {
        let mut c = crc16(!0, &sb[S_UUID..S_UUID + 16]);
        c = crc16(c, &g);
        c = crc16(c, &desc[..BG_CHECKSUM]);
        if desc.len() > BG_CHECKSUM + 2 {
            c = crc16(c, &desc[BG_CHECKSUM + 2..]);
        }
        c
    } else {
        0
    }
}

/// Whether group `g` holds a copy of the superblock and descriptors
/// (`ext4_bg_has_super`): all with no `sparse_super`, else 0, 1 and the
/// powers of 3, 5 and 7; with `sparse_super2` 0 and the two backups the
/// superblock names.
/// The blocks at the start of group `g` that hold a copy of the
/// superblock, descriptor blocks and the blocks kept for more of them
/// (`ext4_num_base_meta_clusters`). `desc_blocks` is how many descriptor
/// blocks the volume has, `per` how many descriptors fit in one.
pub fn group_base_meta(sb: &[u8], g: u32, desc_blocks: u64, per: u64) -> u64 {
    let sup = group_has_super(sb, g) as u64;
    let meta_bg = le::u32(sb, S_FEATURE_INCOMPAT) & INCOMPAT_META_BG != 0;
    let first_meta = le::u32(sb, S_FIRST_META_BG) as u64;
    if !meta_bg || (g as u64) < first_meta * per {
        if sup == 0 {
            return 0;
        }
        let gdb = if meta_bg { first_meta } else { desc_blocks };
        1 + gdb + le::u16(sb, S_RESERVED_GDT_BLOCKS) as u64
    } else {
        // `meta_bg`: each run of `per` groups keeps its own descriptor
        // block in its first group, with copies in the second and last.
        let r = g as u64 % per;
        sup + (r == 0 || r == 1 || r == per - 1) as u64
    }
}

/// Where descriptor block `i` is (`descriptor_loc`): after the superblock,
/// or with `meta_bg` past `s_first_meta_bg`, in the first group of the
/// groups it describes.
pub fn gdt_block_at(sb: &[u8], i: u64, first_data_block: u64, bpg: u64, per: u64) -> u64 {
    let meta_bg = le::u32(sb, S_FEATURE_INCOMPAT) & INCOMPAT_META_BG != 0;
    if !meta_bg || i < le::u32(sb, S_FIRST_META_BG) as u64 {
        return first_data_block + 1 + i;
    }
    let g = i * per;
    first_data_block + g * bpg + group_has_super(sb, g as u32) as u64
}

pub fn group_has_super(sb: &[u8], g: u32) -> bool {
    if g == 0 {
        return true;
    }
    if le::u32(sb, S_FEATURE_COMPAT) & COMPAT_SPARSE_SUPER2 != 0 {
        return g == le::u32(sb, 0x24C) || g == le::u32(sb, 0x250);
    }
    if le::u32(sb, S_FEATURE_RO_COMPAT) & RO_COMPAT_SPARSE_SUPER == 0 {
        return true;
    }
    if g == 1 {
        return true;
    }
    for p in [3u32, 5, 7] {
        let mut n = p;
        while n < g {
            n = match n.checked_mul(p) {
                Some(n) => n,
                None => break,
            };
        }
        if n == g {
            return true;
        }
    }
    false
}

/// Seconds and nanoseconds as ext4 keeps them: the low 32 bits of the
/// seconds, and an extra word with two more bits of them (the "epoch")
/// and the nanoseconds.
pub fn encode_time(secs: i64, nsec: u32) -> (u32, u32) {
    let lo = secs as u32;
    let epoch = ((secs - (lo as i32 as i64)) >> 32) as u32 & 3;
    (lo, epoch | (nsec << 2))
}

pub fn decode_time(lo: u32, extra: Option<u32>) -> (i64, u32) {
    let base = lo as i32 as i64;
    match extra {
        Some(x) => (base + (((x & 3) as i64) << 32), x >> 2),
        None => (base, 0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_round_trip() {
        for s in [
            0i64,
            1,
            -1,
            0x7fff_ffff,
            0x8000_0000,
            0x3_7fff_ffff,
            -0x8000_0000,
        ] {
            let (lo, x) = encode_time(s, 123);
            assert_eq!(decode_time(lo, Some(x)), (s, 123), "{s:#x}");
        }
    }
}
