//! EclipseFS filesystem driver (no_std + alloc).
//!
//! The on-disk successor of `eclipsefs-lib` from eclipse-old (v0.3.0), rebuilt
//! as a block-device filesystem that can be mounted read/write as a root.
//!
//! New filesystems use format v0.4 ([`cow`]): btrfs-style copy-on-write B+
//! trees ([`btree`]) keyed by `(objectid, type, offset)`, with lazy
//! reference counts ([`space`]) so trees and extents can be shared, CRC32C
//! on every node, small files inline in the tree, and atomic commits:
//! neither metadata nor file data is overwritten once committed, so a crash
//! leaves the previous or the next state, file contents included.
//!
//! Images in the older v0.3 format ([`v3`]: extent-mapped inode table,
//! allocation-group bitmaps, metadata journal, in-place updates) still
//! mount; [`EclipseFS`] picks the driver from the superblock.
//!
//! The public API ([`EclipseFS`], [`BlockDevice`], [`mkfs`], [`Error`],
//! [`FileKind`], [`InodeStat`], [`DirEntry`], [`FsStat`]) mirrors the one the
//! kernel and `xtask` use from the in-tree `btrfs` crate, so either can sit
//! behind the same mount adapter.

#![cfg_attr(not(feature = "std"), no_std)]
#![deny(warnings)]
// `cargo llvm-cov` measures the driver, not the tests that exercise it.
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]

extern crate alloc;

#[macro_use]
extern crate log;

pub mod blocks;
pub mod btree;
pub mod compress;
pub mod cow;
pub mod cowfmt;
pub mod crc;
pub mod crypt;
pub mod device;
pub mod extent;
pub mod format;
pub mod fs;
pub mod ioctl;
pub mod journal;
pub mod mkfs;
pub mod raid56;
pub mod space;
#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
pub(crate) mod testdisk;
pub mod v3;
pub mod volume;

// `cargo kani` from this directory: see `kani_proofs.rs`.
#[cfg(kani)]
mod kani_proofs;

#[cfg(all(test, coverage_nightly))]
extern crate self as eclipsefs;
#[cfg(all(test, coverage_nightly, feature = "std"))]
#[coverage(off)]
mod integration;

pub use compress::Compression;
pub use cow::{EncryptionPolicy, KeyStatus, OpenCheck, SendStats, NOT_PERMITTED};
pub use device::BlockDevice;
pub use format::FileKind;
pub use fs::{
    probe, BalanceReport, CheckReport, ChunkInfo, CompSize, DeviceInfo, DeviceProbe, DirEntry,
    EclipseFS, FileMapping, FsStat, InodeStat, QgroupInfo, RepairReport, ScrubReport, SubvolInfo,
};
pub use volume::{ChunkKind, Profile, Tier};

/// Largest file size (Linux's `MAX_LFS_FILESIZE` on 64-bit, as on btrfs):
/// a write, truncate, `fallocate` or reflink that would end past it fails
/// with [`Error::Invalid`] (`EFBIG` on Linux). It keeps every byte offset
/// of a file block, `(block + 1) * 4096` included, inside `u64`.
pub const MAX_FILE_SIZE: u64 = i64::MAX as u64;

/// End of the byte range `off..off+len`, if a file may reach it.
pub(crate) fn file_end(off: u64, len: u64) -> Result<u64> {
    off.checked_add(len)
        .filter(|&end| end <= MAX_FILE_SIZE)
        .ok_or(Error::Invalid)
}

/// Version of the on-disk format new filesystems get (v0.4.0).
pub const ECLIPSEFS_VERSION: u32 = cowfmt::VERSION4;

/// Crate-wide error type (the variants of `btrfs::Error`, plus the
/// `NoKey`, `CrossDevice` and `ReadOnly` that only EclipseFS returns).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// Device I/O failed.
    Io,
    /// Not an EclipseFS filesystem / bad superblock.
    BadSuperblock,
    /// On-disk structure is corrupt.
    Corrupt(&'static str),
    /// Unsupported feature or operation (newer format, read-only mount, ...).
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
    /// The encryption key of the file or directory has not been added
    /// (`ENOKEY`).
    NoKey,
    /// A link or rename between two places a name cannot move between in
    /// place (`EXDEV`): two subvolumes, or two encryption policies. Linux
    /// answers these with `EXDEV` (`btrfs_link`, `btrfs_rename`,
    /// `fscrypt_prepare_link`, `__fscrypt_prepare_rename`) precisely so
    /// that `mv` falls back to copy and unlink; any other errno makes it
    /// give up.
    CrossDevice,
    /// A change to a read-only subvolume (`EROFS`, as btrfs answers for a
    /// root with `BTRFS_ROOT_SUBVOL_RDONLY` set: `btrfs_root_readonly`), or
    /// to a filesystem mounted read-only (`EROFS`, as `mnt_want_write`
    /// answers). As `Unsupported` the second reached the kernel as `ENOSYS`.
    ReadOnly,
    /// A long operation stopped part way because its caller is being
    /// killed (`EINTR`): a reflink of many extents checks between batches,
    /// as btrfs's clone checks `fatal_signal_pending` (generic/297). What
    /// was done before it stays done.
    Interrupted,
}

pub type Result<T> = core::result::Result<T, Error>;
