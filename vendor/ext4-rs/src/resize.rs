//! Growing a mounted volume (`EXT4_IOC_RESIZE_FS`, what `resize2fs` asks
//! of a mounted ext4): the last group is filled out, and new groups are
//! laid out after it, each with its own bitmaps and inode table, and a
//! copy of the superblock and descriptors where `sparse_super` puts one.
//! The descriptors must still fit in the blocks they have.

use alloc::vec;

use crate::fs::Ext4;
use crate::layout::*;
use crate::{le, Error, Result};

impl Ext4 {
    /// Grow the volume to `new_blocks` blocks. A last group too small to
    /// hold its own tables and some room is left off, as `resize2fs` does.
    pub fn grow(&mut self, new_blocks: u64) -> Result<()> {
        self.write_check()?;
        if self.incompat() & INCOMPAT_META_BG != 0 {
            return Err(Error::Unsupported("online resize of meta_bg"));
        }
        let is64 = self.incompat() & INCOMPAT_64BIT != 0;
        if !is64 && new_blocks > u32::MAX as u64 {
            return Err(Error::FileTooBig);
        }
        let bs = self.bs as u64;
        if new_blocks
            .checked_mul(bs)
            .is_none_or(|b| b > self.dev.size())
        {
            return Err(Error::Invalid);
        }
        let itable_blocks = (self.ipg as u64 * self.isz as u64).div_ceil(bs);
        let resv = if self.compat() & COMPAT_RESIZE_INODE != 0 {
            le::u16(&self.sb, S_RESERVED_GDT_BLOCKS) as u64
        } else {
            0
        };
        let old_blocks = self.blocks_count;
        let old_groups = self.groups;
        let gdt_blocks = self.gdt_blocks();
        let mut new_blocks = new_blocks;
        let groups_for = |n: u64, s: &Self| (n - s.first_data_block).div_ceil(s.bpg as u64) as u32;
        // The last new group: dropped if it cannot hold its tables.
        let last = groups_for(new_blocks, self) - 1;
        if last >= old_groups {
            let rem = new_blocks - self.group_first(last);
            let meta = if group_has_super(&self.sb, last) {
                1 + gdt_blocks + resv
            } else {
                0
            } + 2
                + itable_blocks;
            if rem < meta + 50 {
                new_blocks = self.group_first(last);
            }
        }
        if new_blocks <= old_blocks {
            return if new_blocks == old_blocks {
                Ok(())
            } else {
                Err(Error::Invalid)
            };
        }
        let new_groups = groups_for(new_blocks, self);
        if (new_groups as u64 * self.desc_size as u64).div_ceil(bs) > gdt_blocks {
            // More descriptor blocks: taken from the reserved ones in Linux.
            return Err(Error::Unsupported(
                "online resize past the descriptor blocks",
            ));
        }
        let inodes = le::u32(&self.sb, S_INODES_COUNT) as u64
            + (new_groups - old_groups) as u64 * self.ipg as u64;
        if inodes > u32::MAX as u64 {
            return Err(Error::FileTooBig);
        }
        // The last old group's bitmap, read while its length is the old one.
        let tail = old_groups - 1;
        let old_len = self.group_len(tail);
        let tail_bitmap = self.load_block_bitmap(tail)?;

        // From here the volume is the new size.
        self.blocks_count = new_blocks;
        self.groups = new_groups;
        let grown = self.group_len(tail) - old_len;
        if grown > 0 {
            let bits = self.block_mut(tail_bitmap)?;
            for i in old_len as usize..(old_len + grown) as usize {
                bits[i / 8] &= !(1 << (i % 8));
            }
            let free = self.group_free_blocks(tail) + grown;
            self.set_lohi16(tail, BG_FREE_BLOCKS_LO, BG_FREE_BLOCKS_HI, free);
        }
        let lazy = self.lazy_groups();
        let mut overhead = 0u64;
        for g in old_groups..new_groups {
            let first = self.group_first(g);
            let len = self.group_len(g) as u64;
            let meta = if group_has_super(&self.sb, g) {
                1 + gdt_blocks + resv
            } else {
                0
            };
            let bb = first + meta;
            let (ib, it) = (bb + 1, bb + 2);
            let used = meta + 2 + itable_blocks;
            overhead += used;
            self.desc_mut(g).fill(0);
            self.set_lohi32(g, BG_BLOCK_BITMAP_LO, BG_BLOCK_BITMAP_HI, bb);
            self.set_lohi32(g, BG_INODE_BITMAP_LO, BG_INODE_BITMAP_HI, ib);
            self.set_lohi32(g, BG_INODE_TABLE_LO, BG_INODE_TABLE_HI, it);
            self.set_lohi16(g, BG_FREE_BLOCKS_LO, BG_FREE_BLOCKS_HI, (len - used) as u32);
            self.set_lohi16(g, BG_FREE_INODES_LO, BG_FREE_INODES_HI, self.ipg);
            // The inode table is zeroed now, so it needs no lazy init.
            let zeros = vec![0u8; self.bs * 64];
            let mut k = 0;
            while k < itable_blocks {
                let n = (itable_blocks - k).min(64);
                self.dev
                    .write_at((it + k) * bs, &zeros[..(n * bs) as usize])?;
                k += n;
            }
            if lazy {
                self.set_group_flags(g, BG_INODE_UNINIT | BG_INODE_ZEROED);
                self.set_lohi16(g, BG_ITABLE_UNUSED_LO, BG_ITABLE_UNUSED_HI, self.ipg);
            } else {
                let ipg = self.ipg as usize;
                let bits = self.block_new(ib)?;
                for i in ipg..bits.len() * 8 {
                    bits[i / 8] |= 1 << (i % 8);
                }
            }
            let bits = self.block_new(bb)?;
            for i in (0..used as usize).chain(len as usize..bits.len() * 8) {
                bits[i / 8] |= 1 << (i % 8);
            }
            self.csum_ok.insert(bb);
            self.csum_ok.insert(ib);
            if meta > 0 && resv > 0 {
                self.add_resize_backup(g, gdt_blocks, resv)?;
            }
        }
        // The superblock: sizes, root's share of the new blocks in
        // proportion, and the overhead it keeps (`s_overhead_clusters`).
        let added = new_blocks - old_blocks;
        let r = {
            let mut r = le::u32(&self.sb, S_R_BLOCKS_COUNT_LO) as u64;
            if is64 {
                r |= (le::u32(&self.sb, S_R_BLOCKS_COUNT_HI) as u64) << 32;
            }
            r + (added as u128 * r as u128 / old_blocks as u128) as u64
        };
        let sb = &mut self.sb;
        le::put32(sb, S_BLOCKS_COUNT_LO, new_blocks as u32);
        le::put32(sb, S_R_BLOCKS_COUNT_LO, r as u32);
        if is64 {
            le::put32(sb, S_BLOCKS_COUNT_HI, (new_blocks >> 32) as u32);
            le::put32(sb, S_R_BLOCKS_COUNT_HI, (r >> 32) as u32);
        }
        le::put32(sb, S_INODES_COUNT, inodes as u32);
        let ov = le::u32(sb, S_OVERHEAD_CLUSTERS);
        if ov != 0 {
            le::put32(sb, S_OVERHEAD_CLUSTERS, ov + overhead as u32);
        }
        self.overhead += overhead;
        self.sync()?;
        // The copies of the superblock and descriptors in the new groups.
        for g in old_groups..new_groups {
            if group_has_super(&self.sb, g) {
                self.write_backup(g, gdt_blocks)?;
            }
        }
        self.dev.sync()
    }

    fn set_lohi32(&mut self, g: u32, lo: usize, hi: usize, v: u64) {
        let big = self.desc_size >= hi + 4;
        let d = self.desc_mut(g);
        le::put32(d, lo, v as u32);
        if big {
            le::put32(d, hi, (v >> 32) as u32);
        }
    }

    /// The reserved descriptor blocks of new group `g` join the resize
    /// inode: each primary reserved block lists its copies, one per group
    /// with a superblock, in group order (what e2fsck checks).
    fn add_resize_backup(&mut self, g: u32, gdt_blocks: u64, resv: u64) -> Result<()> {
        let per = self.bs / 4;
        // Which copy this is: the groups past 0 with a superblock before it.
        let nth = (1..g).filter(|&h| group_has_super(&self.sb, h)).count();
        if nth >= per {
            return Err(Error::Unsupported("resize inode full"));
        }
        let first = self.group_first(0);
        for j in 0..resv {
            let primary = first + 1 + gdt_blocks + j;
            let copy = primary + self.group_first(g) - first;
            let ind = self.block_mut(primary)?;
            le::put32(ind, nth * 4, copy as u32);
        }
        self.add_blocks(RESIZE_INO, resv as i64)?;
        Ok(())
    }

    /// A copy of the superblock and the descriptors at the start of `g`.
    fn write_backup(&mut self, g: u32, gdt_blocks: u64) -> Result<()> {
        let bs = self.bs as u64;
        let first = self.group_first(g);
        let mut sb = self.sb.clone();
        le::put16(&mut sb, S_BLOCK_GROUP_NR, g as u16);
        if self.csum {
            let c = super_csum(&sb);
            le::put32(&mut sb, S_CHECKSUM, c);
        }
        // A copy starts its group's first block (only the primary is 1 KiB
        // into the disk).
        self.dev.write_at(first * bs, &sb)?;
        let gdt = self.gdt[..(gdt_blocks * bs) as usize].to_vec();
        self.dev.write_at((first + 1) * bs, &gdt)
    }
}
