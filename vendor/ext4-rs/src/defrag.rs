//! `EXT4_IOC_MOVE_EXT` (`e4defrag`): the blocks under a range of one file
//! trade places with those under a range of another, the "donor", and the
//! first file's data moves with them, so it reads the same from blocks
//! that were the donor's.

use alloc::vec;

use crate::extent::Mapping;
use crate::fs::{Ext4, FileKind};
use crate::layout::*;
use crate::{le, Error, Result};

/// The most blocks copied at once.
const CHUNK: u64 = 256;
/// `EXT_MAX_BLOCKS`.
const MAX_BLOCKS: u64 = 0xffff_ffff;

impl Ext4 {
    /// Move the blocks of `[orig_start, orig_start + len)` (in blocks) of
    /// `orig` to where `donor` has `[donor_start, ..)`, as Linux's
    /// `ext4_move_extents`: holes of `orig` stay holes, both ranges are cut
    /// at either file's end. The blocks moved, and the error that stopped
    /// the move, if one did (some may have moved before it).
    pub fn move_extents(
        &mut self,
        orig: u64,
        donor: u64,
        orig_start: u64,
        donor_start: u64,
        len: u64,
    ) -> (u64, Result<()>) {
        let mut moved = 0;
        let r = self.move_extents_in(orig, donor, orig_start, donor_start, len, &mut moved);
        (moved, r)
    }

    fn move_extents_in(
        &mut self,
        orig: u64,
        donor: u64,
        orig_start: u64,
        donor_start: u64,
        len: u64,
        moved: &mut u64,
    ) -> Result<()> {
        let (o, d) = (self.ino32(orig)?, self.ino32(donor)?);
        self.write_check()?;
        if self.ro_compat() & RO_COMPAT_BIGALLOC != 0 {
            return Err(Error::Unsupported("online defrag with bigalloc"));
        }
        if o == d {
            return Err(Error::Invalid);
        }
        if self.kind_of(o)? != FileKind::Regular || self.kind_of(d)? != FileKind::Regular {
            return Err(Error::Invalid);
        }
        let of = le::u32(&self.node(o)?.raw, I_FLAGS);
        let df = le::u32(&self.node(d)?.raw, I_FLAGS);
        if (of | df) & FL_ENCRYPT != 0 {
            return Err(Error::Unsupported("moving the blocks of an encrypted file"));
        }
        // `mext_check_arguments`, in its order.
        if le::u16(&self.node(d)?.raw, I_MODE) as u32 & 0o6000 != 0 {
            return Err(Error::Invalid);
        }
        if df & (FL_IMMUTABLE | FL_APPEND) != 0 {
            return Err(Error::NotPermitted);
        }
        if of & FL_EXTENTS == 0 || df & FL_EXTENTS == 0 {
            return Err(Error::Unsupported(
                "moving the blocks of a file without extents",
            ));
        }
        let osize = crate::ops::inode_size(&self.node(o)?.raw);
        let dsize = crate::ops::inode_size(&self.node(d)?.raw);
        if osize == 0 || dsize == 0 {
            return Err(Error::Invalid);
        }
        let bs = self.bs as u64;
        // Both starts at the same place in a page.
        let per_page = (4096 / bs).max(1);
        if orig_start % per_page != donor_start % per_page {
            return Err(Error::Invalid);
        }
        if orig_start >= MAX_BLOCKS
            || donor_start >= MAX_BLOCKS
            || len > MAX_BLOCKS
            || donor_start + len >= MAX_BLOCKS
            || orig_start + len >= MAX_BLOCKS
        {
            return Err(Error::Invalid);
        }
        let mut len = len;
        let (oeof, deof) = (osize.div_ceil(bs), dsize.div_ceil(bs));
        if oeof <= orig_start {
            len = 0;
        } else if oeof < (orig_start + len).saturating_sub(1) {
            len = oeof - orig_start;
        }
        if deof <= donor_start {
            len = 0;
        } else if deof < (donor_start + len).saturating_sub(1) {
            len = deof - donor_start;
        }
        if len == 0 {
            return Err(Error::Invalid);
        }
        let (mut os, mut ds) = (orig_start, donor_start);
        let end = orig_start + len;
        while os < end {
            let (op, on, ou) = match self.map(o)?.lookup(os) {
                Mapping::Mapped {
                    pblk,
                    len,
                    unwritten,
                } => (pblk, len as u64, unwritten),
                Mapping::Hole { len: hole } => {
                    // Past the last extent, Linux says there is no data,
                    // whatever moved before.
                    if self.map(o)?.end() <= os {
                        return Err(Error::NoData);
                    }
                    let skip = hole.min(end - os);
                    os += skip;
                    ds += skip;
                    continue;
                }
            };
            let (dp, dn, du) = match self.map(d)?.lookup(ds) {
                Mapping::Mapped {
                    pblk,
                    len,
                    unwritten,
                } => (pblk, len as u64, unwritten),
                Mapping::Hole { .. } => return Err(Error::NoData),
            };
            let n = on.min(dn).min(end - os).min(CHUNK);
            // Two unwritten runs just trade places; otherwise the data of
            // `orig` (zeros where unwritten) goes into the donor's blocks
            // first.
            let both_unwritten = ou && du;
            if !both_unwritten {
                let mut buf = vec![0u8; (n * bs) as usize];
                if !ou {
                    self.dev.read_at(op * bs, &mut buf)?;
                }
                self.dev.write_at(dp * bs, &buf)?;
                self.forget_blocks(dp, n);
            }
            let m = self.map(o)?;
            m.remove(os, os + n);
            m.insert(os, dp, n as u32, both_unwritten);
            let m = self.map(d)?;
            m.remove(ds, ds + n);
            m.insert(ds, op, n as u32, ou);
            self.account_tree(o)?;
            self.account_tree(d)?;
            *moved += n;
            os += n;
            ds += n;
        }
        Ok(())
    }
}
