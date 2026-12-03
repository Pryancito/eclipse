//! Pathnames as bytes, carried in a `str`: what [`UserPtr::as_c_path`]
//! and the `argv`/`envp` walk hand the kernel for a name that is not UTF-8.
//!
//! The map itself lives with the VFS that names files with `str`
//! (`rcore_fs::path_bytes`, whose documentation says how it works), because
//! the VFS needs it too: a symbolic link's target is bytes on the disk, and
//! the walk that follows it reads them back into a `str` the same way. One
//! copy keeps the two directions the same map.
//!
//! [`UserPtr::as_c_path`]: crate::user::UserPtr::as_c_path

pub use rcore_fs::path_bytes::*;
