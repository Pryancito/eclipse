//! The `btrfs.*` extended attributes of a file on the kernel's btrfs
//! mount: its properties (`btrfs property get/set`), which the volume
//! validates and turns into inode flags (`btrfs::fs::props`). Any other
//! filesystem has no such namespace (`EOPNOTSUPP`).

use alloc::sync::Arc;
use alloc::vec::Vec;

use rcore_fs::vfs::INode;

use crate::error::{LxError, LxResult};

/// What a `*xattr` call on a `btrfs.` name asks.
pub enum PropRequest<'a> {
    Get,
    Set(&'a [u8]),
    Remove,
}

/// An empty value is no value (the VFS passes none for size 0): the
/// property goes away, as `btrfs property set ... ''` asks.
///
/// `name` (a `btrfs.` one) of `inode`: `Some(value)` for a get, `None`
/// once set or removed. Whether the caller may change it is the caller's.
pub fn btrfs_prop(
    inode: &Arc<dyn INode>,
    name: &str,
    req: PropRequest<'_>,
) -> LxResult<Option<Vec<u8>>> {
    let (_, ino) = super::btrfs_mount::btrfs_of(inode).ok_or(LxError::EOPNOTSUPP)?;
    let errno = |e| LxError::from(super::btrfs_mount::map_err(e));
    super::btrfs_mount::with_volume(&**inode, |fs| match req {
        PropRequest::Get => match fs.get_xattr(ino, name.as_bytes()).map_err(errno)? {
            Some(v) => Ok(Some(v)),
            None => Err(LxError::ENODATA),
        },
        PropRequest::Set(v) => fs
            .set_prop(ino, name.as_bytes(), v)
            .map(|()| None)
            .map_err(errno),
        PropRequest::Remove => {
            if fs.get_xattr(ino, name.as_bytes()).map_err(errno)?.is_none() {
                return Err(LxError::ENODATA);
            }
            fs.set_prop(ino, name.as_bytes(), b"")
                .map(|()| None)
                .map_err(errno)
        }
    })
    .unwrap_or(Err(LxError::EIO))
}
