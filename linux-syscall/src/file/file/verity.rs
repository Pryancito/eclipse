//! The fs-verity ioctls (`FS_IOC_ENABLE_VERITY`, `FS_IOC_MEASURE_VERITY`,
//! `FS_IOC_READ_VERITY_METADATA`) and `FS_IOC_FIEMAP` on a btrfs file:
//! Linux's `fs/verity/{enable,measure,read_metadata}.c` and
//! `btrfs_fiemap`, with the checks in their order.
//!
//! The tree and the digests are the `fsverity` crate's, where each block of
//! the file goes is the mount's (`linux_object::fs::BtrfsVerity`); here are
//! the user copies, who may do what, and the build loop, which gives the
//! CPU away between blocks and stops at a fatal signal, as Linux's does.

use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::convert::TryInto;

use fsverity::{
    EnableArg, Info, Params, ReadMetadataArg, TreeBuilder, ENABLE_ARG_SIZE,
    FS_IOC_ENABLE_VERITY, FS_IOC_MEASURE_VERITY, FS_IOC_READ_VERITY_METADATA,
    FS_VERITY_METADATA_TYPE_DESCRIPTOR, FS_VERITY_METADATA_TYPE_MERKLE_TREE,
    FS_VERITY_METADATA_TYPE_SIGNATURE, READ_METADATA_ARG_SIZE,
};
use kernel_hal::user::{UserInPtr, UserOutPtr};
use linux_object::error::{LxError, LxResult};
use linux_object::fs::{BtrfsVerity, File, FileLike};
use linux_object::process::LinuxProcess;
use rcore_fs::vfs::{FileType, INode};
use zircon_object::task::Thread;

/// `FS_IOC_FIEMAP`.
const FS_IOC_FIEMAP: u32 = 0xc020_660b;
const FIEMAP_HEADER: usize = 32;
const FIEMAP_EXTENT: usize = 56;
const FIEMAP_MAX_EXTENTS: usize = 1 << 16;
const FIEMAP_FLAG_SYNC: u32 = 0x1;
const FIEMAP_EXTENT_LAST: u32 = 0x1;
const FIEMAP_EXTENT_ENCODED: u32 = 0x8;
const FIEMAP_EXTENT_DATA_INLINE: u32 = 0x200;
const FIEMAP_EXTENT_NOT_ALIGNED: u32 = 0x100;
const FIEMAP_EXTENT_UNWRITTEN: u32 = 0x800;

/// Data blocks read (and hashed) in one go while building a tree.
const BUILD_CHUNK: usize = 64 * 1024;

fn errno(e: fsverity::Error) -> LxError {
    match e {
        fsverity::Error::Invalid => LxError::EINVAL,
        fsverity::Error::MsgSize => LxError::EMSGSIZE,
        fsverity::Error::TooBig => LxError::EFBIG,
        fsverity::Error::Overflow => LxError::EOVERFLOW,
        fsverity::Error::BadDescriptor => LxError::EINVAL,
    }
}

/// Whether `cmd` is one of these: the caller then awaits [`btrfs_ioctl`].
pub(super) fn is_btrfs_file_ioctl(cmd: u32) -> bool {
    matches!(
        cmd,
        FS_IOC_ENABLE_VERITY | FS_IOC_MEASURE_VERITY | FS_IOC_READ_VERITY_METADATA | FS_IOC_FIEMAP
    )
}

/// The ioctl on `file`, `None` when it is not a btrfs file (the caller then
/// goes on as before: `ENOTTY` for the verity ones, as on a filesystem
/// without verity).
pub(super) async fn btrfs_ioctl(
    proc: &LinuxProcess,
    thread: &Arc<Thread>,
    file: &File,
    cmd: u32,
    arg: usize,
) -> Option<LxResult<usize>> {
    let inode = file.inode();
    let target = linux_object::fs::btrfs_verity_target(&inode)?;
    Some(match cmd {
        FS_IOC_ENABLE_VERITY => enable(proc, thread, file, &inode, &target, arg).await,
        FS_IOC_MEASURE_VERITY => measure(&target, arg),
        FS_IOC_READ_VERITY_METADATA => read_metadata(&target, arg),
        FS_IOC_FIEMAP => fiemap(&inode, &target, arg),
        _ => return None,
    })
}

/// `fsverity_ioctl_enable`.
async fn enable(
    proc: &LinuxProcess,
    thread: &Arc<Thread>,
    file: &File,
    inode: &Arc<dyn INode>,
    target: &BtrfsVerity,
    arg: usize,
) -> LxResult<usize> {
    let raw = UserInPtr::<u8>::from(arg).read_array(ENABLE_ARG_SIZE)?;
    let arg = EnableArg::parse(&raw).map_err(errno)?;
    let meta = inode.metadata()?;
    let flags = inode.fs_flags().unwrap_or(0);
    // `file_permission(MAY_WRITE)`: write access by the mode, and never to
    // an immutable file.
    proc.check_access(&meta, 0o2, true)?;
    if flags & 0x10 != 0 {
        return Err(LxError::EPERM);
    }
    // The tree is built by reading the file: O_RDONLY (or O_RDWR, which the
    // writer count below then refuses), never an ioctl-only descriptor.
    if !FileLike::flags(file).readable() {
        return Err(LxError::EBADF);
    }
    if flags & 0x20 != 0 {
        return Err(LxError::EPERM);
    }
    match meta.type_ {
        FileType::Dir => return Err(LxError::EISDIR),
        FileType::File => {}
        _ => return Err(LxError::EINVAL),
    }
    if linux_object::fs::path_is_read_only(file.path()) {
        return Err(LxError::EROFS);
    }
    // `deny_write_access`.
    if target.writers() > 0 {
        return Err(LxError::ETXTBSY);
    }
    let salt = if arg.salt_size > 0 {
        UserInPtr::<u8>::from(arg.salt_ptr as usize).read_array(arg.salt_size as usize)?
    } else {
        Vec::new()
    };
    let sig = if arg.sig_size > 0 {
        UserInPtr::<u8>::from(arg.sig_ptr as usize).read_array(arg.sig_size as usize)?
    } else {
        Vec::new()
    };
    let size = meta.size as u64;
    let params = Params::new(
        arg.hash_algorithm,
        arg.block_size.trailing_zeros(),
        &salt,
        size,
        target.block_bits(),
        target.page_shift(),
    )
    .map_err(errno)?;
    if !sig.is_empty() {
        // Built-in signatures need the `.fs-verity` keyring, which this
        // kernel does not have: Linux without
        // CONFIG_FS_VERITY_BUILTIN_SIGNATURES answers the same.
        return Err(LxError::EINVAL);
    }
    target.begin(inode)?;
    match build(thread, target, &params).await {
        Ok(root) => {
            let desc = fsverity::descriptor(&params, &salt, &root, &sig);
            let info = match Info::from_descriptor(&desc, size, target.block_bits(), target.page_shift())
            {
                Ok(i) => i,
                Err(e) => {
                    target.rollback();
                    return Err(errno(e));
                }
            };
            target.finish(&desc, info)?;
            Ok(0)
        }
        Err(e) => {
            target.rollback();
            Err(e)
        }
    }
}

/// `build_merkle_tree`: every data block hashed, each tree block written as
/// it fills.
async fn build(thread: &Arc<Thread>, target: &BtrfsVerity, params: &Params) -> LxResult<[u8; 64]> {
    let size = params.data_size();
    let bs = params.block_size;
    let mut builder = TreeBuilder::new(params.clone());
    let mut write = |pos: u64, block: &[u8]| target.write_tree(size, pos, block);
    let mut chunk = vec![0u8; BUILD_CHUNK.max(bs)];
    let mut at = 0u64;
    while at < size {
        let want = ((size - at) as usize).min(chunk.len());
        let got = target.read_data(at, &mut chunk[..want])?;
        if got != want {
            // The file changed size under us, which the writer count rules
            // out, or a short read.
            return Err(LxError::EINVAL);
        }
        for block in chunk[..want].chunks(bs) {
            builder.push(block, &mut write)?;
        }
        at += want as u64;
        if linux_object::process::fatal_signal_pending(thread) {
            return Err(LxError::EINTR);
        }
        kernel_hal::thread::yield_now().await;
    }
    builder.finish(&mut write)
}

/// `fsverity_ioctl_measure`.
fn measure(target: &BtrfsVerity, arg: usize) -> LxResult<usize> {
    let Some(file) = target.info()? else {
        return Err(LxError::ENODATA);
    };
    let head = UserInPtr::<u8>::from(arg).read_array(4)?;
    let room = u16::from_ne_bytes([head[2], head[3]]);
    let out = file.info.measure(room).map_err(errno)?;
    UserOutPtr::<u8>::from(arg).write_array(&out)?;
    Ok(0)
}

/// `fsverity_ioctl_read_metadata`.
fn read_metadata(target: &BtrfsVerity, arg: usize) -> LxResult<usize> {
    let Some(file) = target.info()? else {
        return Err(LxError::ENODATA);
    };
    let raw = UserInPtr::<u8>::from(arg).read_array(READ_METADATA_ARG_SIZE)?;
    let arg = ReadMetadataArg::parse(&raw).map_err(errno)?;
    let out = || UserOutPtr::<u8>::from(arg.buf_ptr as usize);
    let from_buffer = |src: &[u8]| -> LxResult<usize> {
        if arg.offset >= src.len() as u64 {
            return Ok(0);
        }
        let src = &src[arg.offset as usize..];
        let n = arg.length.min(src.len());
        out().write_array(&src[..n])?;
        Ok(n)
    };
    match arg.metadata_type {
        FS_VERITY_METADATA_TYPE_MERKLE_TREE => {
            let tree = file.info.params.tree_size;
            let end = arg.offset.saturating_add(arg.length as u64).min(tree);
            if arg.offset >= end {
                return Ok(0);
            }
            let mut buf = Vec::new();
            buf.try_reserve_exact((end - arg.offset) as usize)
                .map_err(|_| LxError::ENOMEM)?;
            buf.resize((end - arg.offset) as usize, 0);
            let n = target.read_tree(arg.offset, &mut buf)?;
            // A gap in the items reads as zeros, as Linux's page does.
            let _ = n;
            out().write_array(&buf)?;
            Ok(buf.len())
        }
        FS_VERITY_METADATA_TYPE_DESCRIPTOR => from_buffer(&file.info.descriptor_without_signature()),
        FS_VERITY_METADATA_TYPE_SIGNATURE => {
            if file.info.signature().is_empty() {
                return Err(LxError::ENODATA);
            }
            from_buffer(file.info.signature())
        }
        _ => Err(LxError::EINVAL),
    }
}

fn get32(b: &[u8], off: usize) -> u32 {
    u32::from_ne_bytes(b[off..off + 4].try_into().unwrap())
}

fn get64(b: &[u8], off: usize) -> u64 {
    u64::from_ne_bytes(b[off..off + 8].try_into().unwrap())
}

/// `btrfs_fiemap`: the file's extents, `fe_physical` the btrfs logical
/// address as Linux gives it.
fn fiemap(inode: &Arc<dyn INode>, target: &BtrfsVerity, arg: usize) -> LxResult<usize> {
    let mut head = UserInPtr::<u8>::from(arg).read_array(FIEMAP_HEADER)?;
    let start = get64(&head, 0);
    let len = get64(&head, 8);
    let flags = get32(&head, 16);
    let room = (get32(&head, 24) as usize).min(FIEMAP_MAX_EXTENTS);
    head[20..24].fill(0);
    if flags & !FIEMAP_FLAG_SYNC != 0 {
        head[16..20].copy_from_slice(&(flags & !FIEMAP_FLAG_SYNC).to_ne_bytes());
        UserOutPtr::<u8>::from(arg).write_array(&head)?;
        return Err(LxError::EBADR);
    }
    if len == 0 {
        return Err(LxError::EINVAL);
    }
    let meta = inode.metadata()?;
    // What is only in the page cache is mapped once written down.
    linux_object::fs::flush_cached_pages(inode);
    if flags & FIEMAP_FLAG_SYNC != 0 {
        target.sync()?;
    }
    let map = if meta.type_ == FileType::File {
        target.extents(start, len)?
    } else {
        Vec::new()
    };
    let count = map.len();
    if room == 0 {
        head[20..24].copy_from_slice(&(count as u32).to_ne_bytes());
        UserOutPtr::<u8>::from(arg).write_array(&head)?;
        return Ok(0);
    }
    let n = count.min(room);
    let mut out = vec![0u8; FIEMAP_HEADER + n * FIEMAP_EXTENT];
    out[..FIEMAP_HEADER].copy_from_slice(&head);
    out[20..24].copy_from_slice(&(n as u32).to_ne_bytes());
    for (i, m) in map.iter().take(n).enumerate() {
        let e = &mut out[FIEMAP_HEADER + i * FIEMAP_EXTENT..][..FIEMAP_EXTENT];
        e[0..8].copy_from_slice(&m.logical.to_ne_bytes());
        e[8..16].copy_from_slice(&m.physical.to_ne_bytes());
        e[16..24].copy_from_slice(&m.len.to_ne_bytes());
        let mut fl = 0u32;
        if m.encoded {
            fl |= FIEMAP_EXTENT_ENCODED;
            if m.physical == 0 {
                fl |= FIEMAP_EXTENT_DATA_INLINE | FIEMAP_EXTENT_NOT_ALIGNED;
            }
        }
        if m.unwritten {
            fl |= FIEMAP_EXTENT_UNWRITTEN;
        }
        // The last extent of the file (not just of the range).
        if i + 1 == count && m.logical + m.len >= meta.size as u64 {
            fl |= FIEMAP_EXTENT_LAST;
        }
        e[40..44].copy_from_slice(&fl.to_ne_bytes());
    }
    UserOutPtr::<u8>::from(arg).write_array(&out)?;
    Ok(0)
}
