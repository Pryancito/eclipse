//! A driver-private ioctl for a driver that runs IN the kernel, answered on
//! kernel copies of its argument, the way a served card's driver gets it.
//!
//! The core's own ioctls are copied by [`drm_ioctl_reconciled`]; a
//! driver-private one went to the driver with the caller's own pointer, and
//! the NVIDIA driver's nouveau arms read the struct and the arrays it names
//! (`EXEC`'s pushes, waits and signals, `VM_BIND`'s ops, `GEM_PUSHBUF`'s
//! buffers) straight out of the caller's memory after checking the range.
//! Another thread of the caller can unmap that memory between the check and
//! the read, and the read is then a kernel page fault inside the GPU driver,
//! with its locks held. A served card never had this: the DRM core builds
//! its message (`drm_remote::ioctl::message_with`) by copying the struct and
//! every nested array through `uaccess`, and its driver answers on copies
//! (`drm_remote::ioctl::unpacked`). The kernel's driver now answers the same
//! way, on the same two functions.
//!
//! [`drm_ioctl_reconciled`]: super::drm_ioctl_reconciled

use alloc::vec::Vec;
use rcore_fs::vfs::{FsError, Result};
use zcore_drivers::scheme::drm_remote::ioctl;

/// The caller's `len` bytes at `addr`, through `uaccess`: EFAULT for a range
/// it does not have, or unmaps under the copy.
fn read_user(addr: usize, len: usize) -> core::result::Result<Vec<u8>, i32> {
    kernel_hal::user::UserInPtr::<u8>::from(addr)
        .read_array(len)
        .map_err(|_| ioctl::EFAULT)
}

/// Driver-private ioctl `cmd` on the caller's `data`, by DRM file `file`:
/// `f` is handed the address of a kernel copy of the struct (with its nested
/// arrays copied too and its pointers aimed at the copies, or the argument
/// word itself for a command with no struct) and the file. What `f` changed
/// in the struct is copied back to the caller, with the caller's own
/// pointers; a struct `f` left alone is not written, so an `_IOW` argument
/// on a read-only page stays fine.
///
/// `Err` is an errno: EFAULT for memory the caller does not have, E2BIG past
/// the message ceiling a served card has too.
pub(super) fn on_kernel_copy<R>(
    cmd: u32,
    data: usize,
    file: usize,
    f: impl FnOnce(usize) -> R,
) -> core::result::Result<(R, usize), i32> {
    let (msg, top) = ioctl::message_with(read_user, cmd, data, file)?;
    let mut at_seen = 0usize;
    let (ret, after) = ioctl::unpacked(cmd, &msg, |at, _file| {
        at_seen = at;
        f(at)
    })?;
    if after != top {
        kernel_hal::user::UserOutPtr::<u8>::from(data)
            .write_array(&after)
            .map_err(|_| ioctl::EFAULT)?;
    }
    Ok((ret, at_seen))
}

/// The driver's errno as the VFS error the DRM core hands back.
pub(super) fn driver_errno(e: i32) -> FsError {
    match e {
        2 => FsError::EntryNotFound, // ENOENT
        12 => FsError::NoMemory,     // ENOMEM
        14 => FsError::BadAddress,   // EFAULT
        16 => FsError::Busy,         // EBUSY
        19 => FsError::NoDevice,     // ENODEV
        22 => FsError::InvalidParam, // EINVAL
        38 => FsError::NotSupported, // ENOSYS
        95 => FsError::NotSupported, // EOPNOTSUPP
        _ => FsError::DeviceError,
    }
}

/// `driver.ioctl_file` for a driver in the kernel, on kernel copies. A
/// `GEM_NEW` handle the driver noted under the copy's address
/// (`scheme::drm::gem_new_made`) is noted again under the caller's, which
/// is what `after_driver_ioctl` looks it up by.
pub(super) fn kernel_driver_ioctl(
    driver: &dyn zcore_drivers::scheme::DrmScheme,
    cmd: u32,
    data: usize,
    pid: u64,
    file: usize,
) -> Result<usize> {
    let (ret, at) = on_kernel_copy(cmd, data, file, |at| driver.ioctl_file(cmd, at, pid, file))
        .map_err(driver_errno)?;
    if at != data {
        if let Some(handle) = zcore_drivers::scheme::drm::take_gem_new_made(pid, at) {
            zcore_drivers::scheme::drm::gem_new_made(pid, data, handle);
        }
    }
    ret.map_err(driver_errno)
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::convert::TryInto;

    /// A struct with no nested array reaches `f` as a kernel copy, and what
    /// `f` writes into it comes back to the caller.
    #[test]
    fn the_struct_is_a_copy_and_the_answer_comes_back() {
        // DRM_IOWR(0x40 + 0x40, 16 bytes): GEM_NEW's number, no arrays.
        let cmd = (3u32 << 30) | (16 << 16) | (0x64 << 8) | 0x80;
        let mut user = [1u64, 2u64];
        let data = user.as_mut_ptr() as usize;
        let (ret, at) = on_kernel_copy(cmd, data, 0, |at| {
            assert_ne!(at, data, "the driver is handed a copy");
            // SAFETY: `at` is the copy, 16 bytes, aligned.
            unsafe {
                assert_eq!(*(at as *const u64), 1);
                *(at as *mut u64).add(1) = 9;
            }
            5
        })
        .unwrap();
        assert_eq!(ret, 5);
        assert_ne!(at, 0);
        assert_eq!(user, [1, 9]);
    }

    /// `EXEC`'s wait array is copied too, and the caller's pointer is what
    /// comes back in the struct, not the copy's.
    #[test]
    fn a_nested_array_is_copied_and_the_pointer_restored() {
        let cmd = ioctl::exec_cmd();
        let size = ioctl::ioc_size(cmd);
        let waits = [7u64, 0, 8, 0];
        let mut req = alloc::vec![0u8; size];
        req[8..12].copy_from_slice(&2u32.to_le_bytes()); // wait_count
        req[16..24].copy_from_slice(&(waits.as_ptr() as u64).to_le_bytes()); // wait_ptr
        let data = req.as_mut_ptr() as usize;
        let (seen, _) = on_kernel_copy(cmd, data, 0, |at| {
            // SAFETY: the copy of the struct, `size` bytes.
            let ptr = unsafe { core::ptr::read_unaligned((at + 16) as *const u64) };
            assert_ne!(ptr, waits.as_ptr() as u64, "the array is a copy");
            // SAFETY: the copy of two 16-byte entries.
            unsafe { core::ptr::read_unaligned(ptr as *const [u64; 4]) }
        })
        .unwrap();
        assert_eq!(seen, waits);
        assert_eq!(
            u64::from_le_bytes(req[16..24].try_into().unwrap()),
            waits.as_ptr() as u64
        );
    }

    #[test]
    fn memory_the_caller_does_not_have_is_efault() {
        let cmd = (3u32 << 30) | (16 << 16) | (0x64 << 8) | 0x80;
        assert_eq!(
            on_kernel_copy(cmd, 0, 0, |_| ()).map(|_| ()),
            Err(ioctl::EFAULT)
        );
    }
}
