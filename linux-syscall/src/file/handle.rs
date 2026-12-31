//! `name_to_handle_at(2)` and `open_by_handle_at(2)` (exportfs): a file
//! named by its inode number in its filesystem, for a filesystem that can
//! find an inode by number (a tmpfs, as `shmem_export_ops`). Elsewhere the
//! first answers `EOPNOTSUPP`, which is what callers probe for.

use super::*;
use alloc::string::String;
use core::convert::TryInto;
use linux_object::fs::{File, OpenFlags};
use linux_object::process::CAP_DAC_READ_SEARCH;

/// `MAX_HANDLE_SZ`.
const MAX_HANDLE_SZ: u32 = 128;
/// What this kernel puts in `f_handle`: the inode number (8 bytes) and the
/// low half of the device (4), so a handle of another mount is stale.
const HANDLE_BYTES: u32 = 12;
/// `FILEID_INO32_GEN`, the type a tmpfs handle carries.
const HANDLE_TYPE: i32 = 1;

const AT_HANDLE_MNT_ID_UNIQUE: usize = 0x001;
const AT_HANDLE_CONNECTABLE: usize = 0x002;
const AT_HANDLE_FID: usize = 0x200;
const AT_SYMLINK_FOLLOW: usize = 0x400;
const AT_EMPTY_PATH: usize = 0x1000;

/// The bytes of a handle of `ino` on device `dev`.
pub(super) fn encode(ino: usize, dev: usize) -> [u8; HANDLE_BYTES as usize] {
    let mut out = [0u8; HANDLE_BYTES as usize];
    out[..8].copy_from_slice(&(ino as u64).to_ne_bytes());
    out[8..].copy_from_slice(&(dev as u32).to_ne_bytes());
    out
}

/// The inode number and device low half in `bytes`, if they are a handle.
pub(super) fn decode(bytes: &[u8]) -> Option<(usize, u32)> {
    if bytes.len() != HANDLE_BYTES as usize {
        return None;
    }
    let ino = u64::from_ne_bytes(bytes[..8].try_into().ok()?) as usize;
    let dev = u32::from_ne_bytes(bytes[8..].try_into().ok()?);
    Some((ino, dev))
}

impl Syscall<'_> {
    /// `name_to_handle_at(dirfd, path, handle, mount_id, flags)`.
    pub fn sys_name_to_handle_at(
        &self,
        dirfd: FileDesc,
        path: UserInPtr<u8>,
        handle: usize,
        mount_id: usize,
        flags: usize,
    ) -> SysResult {
        let known = AT_HANDLE_MNT_ID_UNIQUE
            | AT_HANDLE_CONNECTABLE
            | AT_HANDLE_FID
            | AT_SYMLINK_FOLLOW
            | AT_EMPTY_PATH;
        if flags & !known != 0 {
            return Err(LxError::EINVAL);
        }
        let proc = self.linux_process();
        let path = &*path.as_c_path()?;
        let inode = if flags & AT_EMPTY_PATH != 0 && path.is_empty() {
            super::dir::inode_of_dirfd(proc, dirfd)?
        } else {
            proc.lookup_inode_at(dirfd, path, flags & AT_SYMLINK_FOLLOW != 0)?
        };
        let meta = inode.metadata()?;
        // `exportfs_can_encode_fh`: a filesystem that cannot find its
        // inodes again has no handles.
        if inode.find_by_ino(meta.inode).is_none() {
            return Err(LxError::EOPNOTSUPP);
        }
        let room = UserInPtr::<u32>::from(handle).read()?;
        if room > MAX_HANDLE_SZ {
            return Err(LxError::EINVAL);
        }
        UserOutPtr::<u32>::from(handle).write(HANDLE_BYTES)?;
        if room < HANDLE_BYTES {
            return Err(LxError::EOVERFLOW);
        }
        UserOutPtr::<i32>::from(handle + 4).write(HANDLE_TYPE)?;
        linux_object::fs::overlayfs::before_handle(&inode)?;
        let dev = linux_object::fs::overlayfs::handle_dev(&inode).map_or(meta.dev, |d| d as usize);
        UserOutPtr::<u8>::from(handle + 8).write_array(&encode(meta.inode, dev))?;
        // The number `statx` gives as `stx_mnt_id`.
        let id = (meta.dev as u64).wrapping_add(1);
        if flags & AT_HANDLE_MNT_ID_UNIQUE != 0 {
            UserOutPtr::<u64>::from(mount_id).write(id)?;
        } else {
            UserOutPtr::<i32>::from(mount_id).write(id as i32)?;
        }
        Ok(0)
    }

    /// `open_by_handle_at(mount_fd, handle, flags)`.
    pub fn sys_open_by_handle_at(
        &self,
        mount_fd: FileDesc,
        handle: usize,
        flags: usize,
    ) -> SysResult {
        let proc = self.linux_process();
        // `may_decode_fh`: a handle skips every directory on the way.
        if !proc.capable(CAP_DAC_READ_SEARCH) {
            return Err(LxError::EPERM);
        }
        let mount = super::dir::inode_of_dirfd(proc, mount_fd)?;
        let size = UserInPtr::<u32>::from(handle).read()?;
        if size == 0 || size > MAX_HANDLE_SZ {
            return Err(LxError::EINVAL);
        }
        let bytes = UserInPtr::<u8>::from(handle + 8).read_array(size as usize)?;
        let (ino, dev) = decode(&bytes).ok_or(LxError::ESTALE)?;
        let mount_dev = match linux_object::fs::overlayfs::handle_dev(&mount) {
            Some(d) => d,
            None => mount.metadata()?.dev as u32,
        };
        if mount_dev != dev {
            return Err(LxError::ESTALE);
        }
        let inode = match mount.find_by_ino(ino) {
            Some(Ok(inode)) => inode,
            Some(Err(_)) => return Err(LxError::ESTALE),
            None => return Err(LxError::EOPNOTSUPP),
        };
        let flags = super::fd::open_flags(flags)?;
        let meta = inode.metadata()?;
        if meta.type_ == FileType::SymLink && !flags.is_path() {
            return Err(LxError::ELOOP);
        }
        if meta.type_ == FileType::Dir && flags.writable() {
            return Err(LxError::EISDIR);
        }
        if !flags.is_path() {
            if flags.readable() || flags.bits() & 0b11 == 0b11 {
                proc.check_access(&meta, 0o4, true)?;
            }
            if flags.writable() {
                proc.check_access(&meta, 0o2, true)?;
            }
        }
        if flags.contains(OpenFlags::TRUNCATE) && meta.type_ == FileType::File && flags.writable() {
            linux_object::fs::swap::deny_change(&*inode)?;
            linux_object::fs::resize_cached(&inode, 0)?;
        }
        let file = File::new(inode, flags, String::from("/"));
        let fd = proc.add_file(file)?;
        Ok(fd.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_handle_comes_back_as_the_inode_and_device_it_was_made_of() {
        let h = encode(0x1234_5678_9abc, 0x77);
        assert_eq!(decode(&h), Some((0x1234_5678_9abc, 0x77)));
        assert_eq!(decode(&h[..8]), None);
    }
}
