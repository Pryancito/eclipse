//! `BTRFS_IOC_ENCODED_READ` / `BTRFS_IOC_ENCODED_WRITE` on a file of the
//! kernel's btrfs mount, by `ioctl(2)` or by io_uring's `URING_CMD`
//! (`btrfs_uring_cmd`): an extent read or written as its bytes on disk,
//! compressed, with what they stand for (`Btrfs::encoded_read`,
//! `Btrfs::encoded_write`). Here is the copy of the iovecs, the caller's
//! `CAP_SYS_ADMIN` and the file's mode, and the page cache.

use alloc::vec::Vec;
use core::convert::TryInto;

use btrfs::structs::{COMPRESS_LZO, COMPRESS_NONE, COMPRESS_ZLIB, COMPRESS_ZSTD};
use kernel_hal::user::{UserInPtr, UserOutPtr};

use super::btrfs_mount::btrfs_of;
use super::eclipsefs_ioctl::FsIoctlContext;
use super::file::cache_reload;
use super::{File, FileLike};
use crate::error::{LxError, LxResult};

/// `_IOR(0x94, 64, struct btrfs_ioctl_encoded_io_args)` and `_IOW`.
pub const BTRFS_IOC_ENCODED_READ: u32 = 0x8080_9440;
pub const BTRFS_IOC_ENCODED_WRITE: u32 = 0x4080_9440;
/// `sizeof(struct btrfs_ioctl_encoded_io_args)`: iov, iovcnt, offset,
/// flags, len, unencoded_len, unencoded_offset, compression, encryption,
/// 64 reserved bytes.
const ARGS: usize = 128;
const CAP_SYS_ADMIN: u32 = 21;
/// `BTRFS_MAX_COMPRESSED`: the most an encoded write takes.
const MAX_COMPRESSED: usize = 128 * 1024;
/// `BTRFS_ENCODED_IO_COMPRESSION_*`: the ioctl's numbers are not the
/// disk's (zstd 2, lzo with 4 KiB sectors 3).
const IO_ZLIB: u32 = 1;
const IO_ZSTD: u32 = 2;
const IO_LZO_4K: u32 = 3;

fn get64(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}
fn get32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

/// The ioctl `cmd` with the argument at `arg` on `file`: `None` when it is
/// neither encoded ioctl or the file is not on the kernel's btrfs mount.
pub fn btrfs_encoded_ioctl(
    file: &File,
    cmd: u32,
    arg: usize,
    ctx: &dyn FsIoctlContext,
) -> Option<LxResult<usize>> {
    if !matches!(cmd, BTRFS_IOC_ENCODED_READ | BTRFS_IOC_ENCODED_WRITE) {
        return None;
    }
    let inode = file.inode();
    let (fs, ino) = btrfs_of(&inode)?;
    Some((|| {
        if !ctx.capable(CAP_SYS_ADMIN) {
            return Err(LxError::EPERM);
        }
        let args = UserInPtr::<u8>::from(arg).read_array(ARGS)?;
        let (iov, iovcnt, offset) = (get64(&args, 0), get64(&args, 8), get64(&args, 16) as i64);
        if args[64..].iter().any(|&b| b != 0) || get64(&args, 24) != 0 || offset < 0 {
            return Err(LxError::EINVAL);
        }
        let iovs = read_iovecs(iov as usize, iovcnt as usize)?;
        if cmd == BTRFS_IOC_ENCODED_READ {
            if !file.flags().readable() {
                return Err(LxError::EBADF);
            }
            let e = fs.encoded_read(ino, offset as u64)?;
            let room: usize = iovs.iter().map(|v| v.1).sum();
            if e.data.len() > room {
                return Err(LxError::ENOBUFS);
            }
            let mut done = 0;
            for &(base, len) in &iovs {
                let n = len.min(e.data.len() - done);
                if n == 0 {
                    break;
                }
                UserOutPtr::<u8>::from(base).write_array(&e.data[done..done + n])?;
                done += n;
            }
            let mut out = [0u8; 32];
            out[..8].copy_from_slice(&e.len.to_le_bytes());
            out[8..16].copy_from_slice(&e.unencoded_len.to_le_bytes());
            out[16..24].copy_from_slice(&e.unencoded_offset.to_le_bytes());
            out[24..28].copy_from_slice(&io_compression(e.compression).to_le_bytes());
            UserOutPtr::<u8>::from(arg + 32).write_array(&out)?;
            Ok(e.data.len())
        } else {
            if !file.flags().writable() {
                return Err(LxError::EBADF);
            }
            if super::path_is_read_only(file.path()) {
                return Err(LxError::EROFS);
            }
            let (len, ulen, uoff) = (get64(&args, 32), get64(&args, 40), get64(&args, 48));
            let kind = match (get32(&args, 56), get32(&args, 60)) {
                (_, e) if e != 0 => return Err(LxError::EINVAL),
                (IO_ZLIB, _) => COMPRESS_ZLIB,
                (IO_ZSTD, _) => COMPRESS_ZSTD,
                (IO_LZO_4K, _) => COMPRESS_LZO,
                _ => return Err(LxError::EINVAL),
            };
            let total: usize = iovs.iter().map(|v| v.1).sum();
            if total > MAX_COMPRESSED {
                return Err(LxError::EINVAL);
            }
            let mut data = Vec::with_capacity(total);
            for &(base, n) in &iovs {
                data.extend_from_slice(&UserInPtr::<u8>::from(base).read_array(n)?);
            }
            let n = fs.encoded_write(ino, offset as u64, len, ulen, uoff, kind, &data)?;
            cache_reload(&inode, offset as usize, len as usize);
            Ok(n)
        }
    })())
}

/// The ioctl's number for the disk's compression.
fn io_compression(kind: u8) -> u32 {
    match kind {
        COMPRESS_ZLIB => IO_ZLIB,
        COMPRESS_ZSTD => IO_ZSTD,
        COMPRESS_LZO => IO_LZO_4K,
        COMPRESS_NONE | _ => 0,
    }
}

/// `iovcnt` iovecs at `iov`: (base, len) each (`UIO_MAXIOV` at most).
fn read_iovecs(iov: usize, iovcnt: usize) -> LxResult<Vec<(usize, usize)>> {
    if iovcnt > 1024 {
        return Err(LxError::EINVAL);
    }
    let raw = UserInPtr::<u8>::from(iov).read_array(iovcnt * 16)?;
    Ok(raw
        .chunks(16)
        .map(|c| (get64(c, 0) as usize, get64(c, 8) as usize))
        .collect())
}
