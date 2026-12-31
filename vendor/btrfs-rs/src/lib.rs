//! btrfs filesystem driver (no_std + alloc).
//!
//! Provides:
//! - read/write access to btrfs volumes through a [`device::BlockDevice`]
//!   (in-place editing, no copy-on-write; generations are left untouched so
//!   parent pointers stay consistent),
//! - an image builder ([`mkfs`]) producing filesystems mountable by Linux,
//! - auto-grow of the filesystem to the underlying device size.
//!
//! Data checksums are avoided by creating every file with the
//! `NODATASUM|NODATACOW` inode flags (also set on first write to foreign
//! files), so only tree-block checksums need to be maintained.

#![cfg_attr(not(feature = "std"), no_std)]
#![deny(warnings)]

extern crate alloc;

#[macro_use]
extern crate log;

pub mod alloc_ext;
pub mod codec;
pub mod crc;
pub mod device;
pub mod fs;
pub mod fst;
pub mod ioctl;
pub mod mkfs;
pub mod qgroup;
mod squota;
pub mod structs;
pub mod tree;
pub mod verity;
pub mod volume;

// `cargo kani` from this directory: see `kani_proofs.rs`.
#[cfg(kani)]
mod kani_proofs;

pub use device::BlockDevice;
pub use fs::{ino_handle, ino_objectid, ino_root, Btrfs, DirEntry, FsStat, InodeStat, SubvolInfo};
pub use structs::FileKind;
pub use verity::VerityItems;

/// Crate-wide error type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// Device I/O failed.
    Io,
    /// Not a btrfs filesystem / bad superblock.
    BadSuperblock,
    /// On-disk structure is corrupt or unsupported.
    Corrupt(&'static str),
    /// Unsupported feature (RAID profile, csum type, ...).
    Unsupported(&'static str),
    /// Entry not found.
    NotFound,
    /// Entry already exists.
    Exists,
    /// Not a directory.
    NotDir,
    /// Is a directory.
    IsDir,
    /// Directory not empty.
    NotEmpty,
    /// No space left on device.
    NoSpace,
    /// Invalid argument (name too long, bad offset, ...).
    Invalid,
    /// A change to a filesystem mounted read-only: `EROFS`, as Linux's
    /// `mnt_want_write` answers. It used to be `Unsupported`, which the
    /// kernel turns into `ENOSYS` ("Function not implemented").
    ReadOnly,
    /// A quota operation with quotas off: Linux's `ENOTCONN`.
    NotConfigured,
    /// The object is in use (a qgroup with members, or of a live
    /// subvolume): `EBUSY`.
    Busy,
    /// A write past the limit of a qgroup it counts in: `EDQUOT`.
    QuotaExceeded,
    /// A link or rename between two subvolumes: `EXDEV`.
    CrossDevice,
    /// Stopped part way by the caller's interrupt check (`EINTR`).
    Interrupted,
    /// Refused whoever asks, such as deleting the default subvolume: `EPERM`.
    NotPermitted,
}

pub type Result<T> = core::result::Result<T, Error>;
