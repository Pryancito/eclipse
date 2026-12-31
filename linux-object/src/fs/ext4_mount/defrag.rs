//! `EXT4_IOC_MOVE_EXT` (`e4defrag`) on a kernel-mounted ext4: the volume
//! code trades the blocks; here the page cache of both files is written
//! out before and read again after, as the donor's bytes change under it.

use alloc::sync::Arc;
use rcore_fs::vfs::INode;

use super::Ext4MountINode;
use crate::error::{LxError, LxResult};
use crate::fs::file::{cache_flush, cache_reload};

/// Move the blocks under `[orig_start, +len)` (blocks) of `orig` to where
/// `donor` has `[donor_start, ..)`: the blocks moved, and the error that
/// stopped it. `None` when `orig` is not ext4's.
pub fn ext4_move_extents(
    orig: &Arc<dyn INode>,
    donor: &Arc<dyn INode>,
    orig_start: u64,
    donor_start: u64,
    len: u64,
) -> Option<(u64, LxResult<()>)> {
    let o = orig.downcast_ref::<Ext4MountINode>()?;
    // Another file system, or another volume: `i_sb` differs.
    let Some(d) = donor.downcast_ref::<Ext4MountINode>() else {
        return Some((0, Err(LxError::EINVAL)));
    };
    if !Arc::ptr_eq(&o.fs, &d.fs) {
        return Some((0, Err(LxError::EINVAL)));
    }
    if crate::fs::swap::is_swap(&**orig) || crate::fs::swap::is_swap(&**donor) {
        return Some((0, Err(LxError::ETXTBSY)));
    }
    let sizes = (size_of(orig), size_of(donor));
    cache_flush(orig, 0, sizes.0);
    cache_flush(donor, 0, sizes.1);
    let mut fs = match o.lock() {
        Ok(fs) => fs,
        Err(e) => return Some((0, Err(e.into()))),
    };
    let (moved, r) = fs.move_extents(o.ino, d.ino, orig_start, donor_start, len);
    drop(fs);
    if moved > 0 {
        cache_reload(orig, 0, sizes.0);
        cache_reload(donor, 0, sizes.1);
    }
    Some((
        moved,
        r.map_err(|e| match e {
            ext4::Error::Unsupported(_) => LxError::EOPNOTSUPP,
            e => LxError::from_errno(e.errno()),
        }),
    ))
}

fn size_of(inode: &Arc<dyn INode>) -> usize {
    inode.metadata().map_or(0, |m| m.size)
}
