//! ext4 as Linux lays it out on the disk (no_std + alloc).
//!
//! What a volume `mkfs.ext4` made with its defaults holds can be read and
//! changed, and what is written passes `e2fsck -fn`: metadata checksums
//! (`metadata_csum`, or the older `gdt_csum`), 64-bit block numbers,
//! `flex_bg`, extents, extended attributes in the inode and in a block,
//! lazily made groups (`BLOCK_UNINIT`, `INODE_UNINIT`).
//!
//! The journal is left as `mkfs` made it: nothing is written through it,
//! and a volume whose journal needs replaying is mounted read-only. A
//! directory that Linux indexed (`dir_index`) is read as the linear one it
//! also is, and made linear the first time it is changed.

#![cfg_attr(not(feature = "std"), no_std)]
#![deny(warnings)]

extern crate alloc;

pub mod acl;
pub mod crc;
pub mod crypt;
mod defrag;
pub mod device;
mod dir;
mod extent;
mod fs;
pub mod htree;
pub mod layout;
mod mmp;
mod ops;
pub mod quota;
mod resize;
pub mod verity;
pub mod xattr;

pub use crypt::Crypt;
pub use device::BlockDevice;
pub use fs::{DirEntry, Ext4, FileKind, FsStat, InodeStat};
pub use ops::{linux_makedev, MappedExtent, LINK_MAX};

/// What can go wrong.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// The device failed.
    Io,
    /// Not ext4 (no magic, or numbers that cannot be).
    BadSuperblock,
    /// Something on the disk is not as it must be.
    Corrupt(&'static str),
    /// A feature this code does not write (or read).
    Unsupported(&'static str),
    NotFound,
    Exists,
    NotDir,
    IsDir,
    NotEmpty,
    NoSpace,
    Invalid,
    ReadOnly,
    NameTooLong,
    TooManyLinks,
    FileTooBig,
    NoData,
    Range,
    NotPermitted,
    /// A disk quota would be passed (`EDQUOT`).
    QuotaExceeded,
    /// Not across these two (`EXDEV`): another project.
    CrossDevice,
    /// In use (`EBUSY`).
    Busy,
    /// `EACCES`.
    Access,
    /// No quota of that type is on, or no such format (`ESRCH`).
    NoQuota,
}

impl Error {
    /// The Linux `errno`.
    pub fn errno(self) -> i32 {
        match self {
            Error::Io | Error::Corrupt(_) => 5,
            Error::BadSuperblock | Error::Invalid => 22,
            Error::Unsupported(_) => 95,
            Error::NotFound => 2,
            Error::Exists => 17,
            Error::NotDir => 20,
            Error::IsDir => 21,
            Error::NotEmpty => 39,
            Error::NoSpace => 28,
            Error::ReadOnly => 30,
            Error::NameTooLong => 36,
            Error::TooManyLinks => 31,
            Error::FileTooBig => 27,
            Error::NoData => 61,
            Error::Range => 34,
            Error::NotPermitted => 1,
            Error::QuotaExceeded => 122,
            Error::CrossDevice => 18,
            Error::Busy => 16,
            Error::Access => 13,
            Error::NoQuota => 3,
        }
    }
}

pub type Result<T> = core::result::Result<T, Error>;

/// Little-endian fields of on-disk structures.
#[allow(dead_code)]
pub(crate) mod le {
    #[inline]
    pub fn u16(b: &[u8], o: usize) -> u16 {
        u16::from_le_bytes([b[o], b[o + 1]])
    }
    #[inline]
    pub fn u32(b: &[u8], o: usize) -> u32 {
        u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
    }
    #[inline]
    pub fn u64(b: &[u8], o: usize) -> u64 {
        u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
    }
    #[inline]
    pub fn put16(b: &mut [u8], o: usize, v: u16) {
        b[o..o + 2].copy_from_slice(&v.to_le_bytes())
    }
    #[inline]
    pub fn put32(b: &mut [u8], o: usize, v: u32) {
        b[o..o + 4].copy_from_slice(&v.to_le_bytes())
    }
    #[inline]
    pub fn put64(b: &mut [u8], o: usize, v: u64) {
        b[o..o + 8].copy_from_slice(&v.to_le_bytes())
    }
}
