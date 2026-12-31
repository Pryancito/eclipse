//! `BTRFS_IOC_LOGICAL_INO(_V2)` and `BTRFS_IOC_INO_PATHS` on a file of the
//! kernel's btrfs mount (`btrfs inspect-internal logical-resolve` and
//! `inode-resolve`, btrfs/004): the walks are `Btrfs::logical_ino` and
//! `Btrfs::ino_paths`; here they are packed into the caller's
//! `btrfs_data_container`.

use alloc::vec::Vec;
use core::convert::TryInto;

use kernel_hal::user::{UserInPtr, UserOutPtr};

use super::btrfs_mount::{btrfs_of, with_volume};
use super::eclipsefs_ioctl::FsIoctlContext;
use super::File;
use crate::error::{LxError, LxResult};

/// `_IOWR(0x94, 35/36/59, 56 bytes)`.
const BTRFS_IOC_INO_PATHS: u32 = 0xc038_9423;
const BTRFS_IOC_LOGICAL_INO: u32 = 0xc038_9424;
const BTRFS_IOC_LOGICAL_INO_V2: u32 = 0xc038_943b;
/// `BTRFS_LOGICAL_INO_ARGS_IGNORE_OFFSET`.
const IGNORE_OFFSET: u64 = 1;
const ARGS: usize = 56;
const CAP_SYS_ADMIN: u32 = 21;
/// `bytes_left`, `bytes_missing`, `elem_cnt`, `elem_missed`.
const HEADER: usize = 16;

fn get64(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

/// The ioctl on `file`: `None` when it is none of these or the file is not
/// on the kernel's btrfs mount.
pub fn btrfs_inspect_ioctl(
    file: &File,
    cmd: u32,
    arg: usize,
    ctx: &dyn FsIoctlContext,
) -> Option<LxResult<usize>> {
    if !matches!(
        cmd,
        BTRFS_IOC_INO_PATHS | BTRFS_IOC_LOGICAL_INO | BTRFS_IOC_LOGICAL_INO_V2
    ) {
        return None;
    }
    let inode = file.inode();
    let (_, ino) = btrfs_of(&inode)?;
    Some((|| {
        if !ctx.capable(CAP_SYS_ADMIN) {
            return Err(LxError::EPERM);
        }
        let args = UserInPtr::<u8>::from(arg).read_array(ARGS)?;
        let size = get64(&args, 8) as usize;
        let out = get64(&args, 48) as usize;
        let map = |e: btrfs::Error| match e {
            btrfs::Error::NotFound => LxError::ENOENT,
            _ => LxError::EIO,
        };
        if cmd == BTRFS_IOC_INO_PATHS {
            // Its `reserved` words are not looked at: btrfs-progs leaves
            // them as the stack had them.
            let size = size.min(64 << 10);
            let root = btrfs::ino_root(ino);
            let paths = with_volume(&*inode, |fs| fs.ino_paths(root, get64(&args, 0)))
                .ok_or(LxError::ENOTTY)?
                .map_err(map)?;
            write_paths(out, size, &paths)?;
        } else {
            let v2 = cmd == BTRFS_IOC_LOGICAL_INO_V2;
            // Version 1 looks at neither `reserved` nor `flags`.
            let flags = if v2 { get64(&args, 40) } else { 0 };
            if v2 && (args[16..40].iter().any(|&b| b != 0) || flags & !IGNORE_OFFSET != 0) {
                return Err(LxError::EINVAL);
            }
            let size = if v2 {
                if size > 16 << 20 {
                    return Err(LxError::EINVAL);
                }
                size
            } else {
                size.min(64 << 10)
            };
            let ignore = flags & IGNORE_OFFSET != 0;
            let refs = with_volume(&*inode, |fs| fs.logical_ino(get64(&args, 0), ignore))
                .ok_or(LxError::ENOTTY)?
                .map_err(map)?;
            let vals: Vec<u64> = refs.iter().flat_map(|&(i, o, r)| [i, o, r]).collect();
            write_container(out, size, &vals, &[], 3)?;
        }
        Ok(0)
    })())
}

/// A `btrfs_data_container` of `size` bytes at `out`: as many groups of
/// `per` values of `vals` as fit, then `tail` (the strings `val` points
/// into), the rest counted missing.
fn write_container(out: usize, size: usize, vals: &[u64], tail: &[u8], per: usize) -> LxResult<()> {
    if size < HEADER {
        return Err(LxError::EINVAL);
    }
    let room = (size - HEADER) / 8 / per * per;
    let n = vals.len().min(room);
    let mut buf = Vec::with_capacity(HEADER + n * 8 + tail.len());
    let left = size - HEADER - n * 8 - tail.len();
    buf.extend_from_slice(&(left as u32).to_le_bytes());
    buf.extend_from_slice(&(((vals.len() - n) * 8) as u32).to_le_bytes());
    buf.extend_from_slice(&(n as u32).to_le_bytes());
    buf.extend_from_slice(&((vals.len() - n) as u32).to_le_bytes());
    for v in &vals[..n] {
        buf.extend_from_slice(&v.to_le_bytes());
    }
    buf.extend_from_slice(tail);
    UserOutPtr::<u8>::from(out).write_array(&buf)?;
    Ok(())
}

/// The paths as `inode_to_path` leaves them: `val[i]` is where string `i`
/// starts, counted from `val`; each ends in a NUL.
fn write_paths(out: usize, size: usize, paths: &[Vec<u8>]) -> LxResult<()> {
    if size < HEADER {
        return Err(LxError::EINVAL);
    }
    let mut fit = 0;
    let mut used = 0;
    for p in paths {
        if HEADER + (fit + 1) * 8 + used + p.len() + 1 > size {
            break;
        }
        fit += 1;
        used += p.len() + 1;
    }
    let mut vals = Vec::with_capacity(fit);
    let mut tail = Vec::with_capacity(used);
    for p in &paths[..fit] {
        vals.push((fit * 8 + tail.len()) as u64);
        tail.extend_from_slice(p);
        tail.push(0);
    }
    let missed = paths.len() - fit;
    write_container(out, size.min(HEADER + fit * 8 + used), &vals, &tail, 1)?;
    if missed > 0 {
        // The counts of what did not fit.
        let mut head = [0u8; 8];
        head[..4].copy_from_slice(&((missed * 8) as u32).to_le_bytes());
        head[4..].copy_from_slice(&(fit as u32).to_le_bytes());
        UserOutPtr::<u8>::from(out + 4).write_array(&head)?;
        UserOutPtr::<u8>::from(out + 12).write_array(&(missed as u32).to_le_bytes())?;
    }
    Ok(())
}
