//! A driver-private ioctl for a driver that runs IN the kernel, answered on
//! a kernel copy of its struct.
//!
//! The core's own ioctls are copied by [`drm_ioctl_reconciled`]; a
//! driver-private one went to the driver with the caller's own pointer, and
//! the NVIDIA driver's nouveau arms read the struct straight out of the
//! caller's memory after checking the range. Another thread of the caller
//! can unmap that memory between the check and the read, and the read is
//! then a kernel page fault inside the GPU driver, with its locks held. The
//! struct is now copied in through `uaccess` and the driver answers on the
//! copy, as `drm_ioctl()` hands a handler `kdata`.
//!
//! Only the struct. The arrays it names (`EXEC`'s pushes, waits and
//! signals, `VM_BIND`'s ops, `GEM_PUSHBUF`'s buffers) keep the caller's
//! pointers, and the driver copies each one ONCE itself
//! (`display::nvidia::user_copy::copy_user_slice`) after its `access_ok()`
//! (`user_slice_ok`), as nouveau's `u_memcpya` does. Copying them here too
//! and aiming the struct at the kernel copies, as a served card's message
//! does (`drm_remote::ioctl::unpacked`), broke every `EXEC`, `VM_BIND` and
//! `GEM_PUSHBUF` of the kernel's driver on real hardware: a kernel heap
//! address is in the upper half, `user_slice_ok` refuses it, and the ioctl
//! was EFAULT. The unit tests did not see it, because under `libos` the
//! "kernel" heap is a host user address that passes the check. On the
//! served card the copies live in udrv-nvidia's own (user) memory, so the
//! same check passes there.
//!
//! [`drm_ioctl_reconciled`]: super::drm_ioctl_reconciled

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};
use rcore_fs::vfs::{FsError, Result};
use zcore_drivers::scheme::drm_remote::ioctl;

/// Driver-private ioctl `cmd` on the caller's `data`: `f` is handed the
/// address of a kernel copy of the struct (or the argument word itself for
/// a command with no struct). The struct's pointers are the caller's, not
/// copies (see the module doc). What `f` changed in the struct is copied
/// back to the caller; a struct `f` left alone is not written, so an `_IOW`
/// argument on a read-only page stays fine.
///
/// `Err` is an errno: EFAULT for memory the caller does not have.
pub(super) fn on_kernel_copy<R>(
    cmd: u32,
    data: usize,
    f: impl FnOnce(usize) -> R,
) -> core::result::Result<(R, usize), i32> {
    let size = ioctl::ioc_size(cmd);
    if size == 0 {
        // No struct: the argument word is the argument.
        return Ok((f(data), data));
    }
    // Through `uaccess`: EFAULT for a range the caller does not have, or
    // unmaps under the copy.
    let top = kernel_hal::user::UserInPtr::<u8>::from(data)
        .read_array(size)
        .map_err(|_| ioctl::EFAULT)?;
    // u64s, so the copy is aligned for every struct the arms cast it to.
    let words = size.div_ceil(8);
    let mut buf: Vec<u64> = Vec::new();
    buf.try_reserve_exact(words).map_err(|_| ENOMEM)?;
    buf.resize(words, 0);
    let at = buf.as_mut_ptr() as *mut u8;
    // SAFETY: `buf` holds `words * 8 >= size` bytes we own; `top` is `size`
    // bytes of ours.
    unsafe { core::ptr::copy_nonoverlapping(top.as_ptr(), at, size) };
    let ret = f(at as usize);
    // SAFETY: the first `size` bytes of `buf`; `f` is done with the copy.
    let after = unsafe { core::slice::from_raw_parts(at, size) };
    if after != &top[..] {
        kernel_hal::user::UserOutPtr::<u8>::from(data)
            .write_array(after)
            .map_err(|_| ioctl::EFAULT)?;
    }
    Ok((ret, at as usize))
}

/// `ENOMEM`, for a copy the heap cannot hold.
const ENOMEM: i32 = 12;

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

/// How many EFAULTs of the kernel's driver are still told in the klog.
static EFAULT_LOGS_LEFT: AtomicU32 = AtomicU32::new(16);

/// `driver.ioctl_file` for a driver in the kernel, on a kernel copy of the
/// struct. A `GEM_NEW` handle the driver noted under the copy's address
/// (`scheme::drm::gem_new_made`) is noted again under the caller's, which
/// is what `after_driver_ioctl` looks it up by.
///
/// An EFAULT, from the copy or from the driver, is told in the klog (the
/// first [`EFAULT_LOGS_LEFT`] of them): a desktop that does not come up
/// because every submit was refused shows up in one dmesg line, which
/// mesa's DEVICE_LOST or a compositor that just exits does not say.
pub(super) fn kernel_driver_ioctl(
    driver: &dyn zcore_drivers::scheme::DrmScheme,
    cmd: u32,
    data: usize,
    pid: u64,
    file: usize,
) -> Result<usize> {
    let copied = on_kernel_copy(cmd, data, |at| driver.ioctl_file(cmd, at, pid, file));
    let ret = match copied {
        Ok((ret, at)) => {
            if at != data {
                if let Some(handle) = zcore_drivers::scheme::drm::take_gem_new_made(pid, at) {
                    zcore_drivers::scheme::drm::gem_new_made(pid, data, handle);
                }
            }
            ret
        }
        Err(e) => Err(e),
    };
    if ret == Err(ioctl::EFAULT) && take_efault_log() {
        kernel_hal::klog_warn!(
            "[drm-driver-copy] pid={} ioctl nr={:#x} size={} arg={:#x}: EFAULT del driver del kernel",
            pid,
            cmd & 0xff,
            ioctl::ioc_size(cmd),
            data
        );
    }
    ret.map_err(driver_errno)
}

/// Whether one more EFAULT may be logged, counting it.
fn take_efault_log() -> bool {
    EFAULT_LOGS_LEFT
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
        .is_ok()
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
        let (ret, at) = on_kernel_copy(cmd, data, |at| {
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

    /// `EXEC`'s struct is a copy, but its wait array keeps the caller's
    /// pointer: the driver copies the array itself after its `access_ok()`
    /// (`user_slice_ok`), which refuses a kernel address. Aimed at a kernel
    /// copy, every `EXEC` of the kernel's driver was EFAULT on hardware.
    #[test]
    fn a_nested_array_keeps_the_callers_pointer() {
        let cmd = ioctl::exec_cmd();
        let size = ioctl::ioc_size(cmd);
        let waits = [7u64, 0, 8, 0];
        let mut req = alloc::vec![0u8; size];
        req[8..12].copy_from_slice(&2u32.to_le_bytes()); // wait_count
        req[16..24].copy_from_slice(&(waits.as_ptr() as u64).to_le_bytes()); // wait_ptr
        let data = req.as_mut_ptr() as usize;
        let (seen, at) = on_kernel_copy(cmd, data, |at| {
            assert_ne!(at, data, "the struct is a copy");
            // SAFETY: the copy of the struct, `size` bytes.
            unsafe { core::ptr::read_unaligned((at + 16) as *const u64) }
        })
        .unwrap();
        assert_ne!(at, data);
        assert_eq!(seen, waits.as_ptr() as u64, "the array is the caller's");
        assert_eq!(
            u64::from_le_bytes(req[16..24].try_into().unwrap()),
            waits.as_ptr() as u64,
            "a struct the driver left alone is as it was"
        );
    }

    /// A command with no struct hands the driver the argument word itself.
    #[test]
    fn no_struct_is_the_argument_word() {
        // DRM_IO(0x40 + 0x03): no size.
        let cmd = (0x64 << 8) | 0x43;
        let (seen, at) = on_kernel_copy(cmd, 0x1234, |at| at).unwrap();
        assert_eq!((seen, at), (0x1234, 0x1234));
    }

    #[test]
    fn memory_the_caller_does_not_have_is_efault() {
        let cmd = (3u32 << 30) | (16 << 16) | (0x64 << 8) | 0x80;
        assert_eq!(
            on_kernel_copy(cmd, 0, |_| ()).map(|_| ()),
            Err(ioctl::EFAULT)
        );
    }
}
