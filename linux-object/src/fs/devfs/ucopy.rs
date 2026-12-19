//! `copy_from_user` / `copy_to_user` for an ioctl's argument struct.
//!
//! The device ioctls used to check the user range (`user_range_ok`) and then
//! turn the address into a Rust reference (`&mut *(data as *mut T)`) and
//! work on the user's memory directly. The check is only a snapshot:
//!
//! * another thread of the caller can `munmap` or `mprotect` the page between
//!   the check and the access, and the access is then a kernel page fault
//!   with no fixup;
//! * `user_range_ok` asks for READ, so a struct on a read-only page passed
//!   the check and the handler's store into it faulted every time.
//!
//! When that fault happens with one of the device's spin locks held (the
//! ALSA timer answers with its lock taken), it cannot be contained and the
//! kernel halts. Here the struct is copied into the kernel, the handler works
//! on the copy, and the answer is copied back, both copies going through
//! `uaccess`, whose faults are `EFAULT`.

use kernel_hal::user::{UserInPtr, UserOutPtr};
use rcore_fs::vfs::{FsError, Result};

/// One `T` copied in from the user address `addr` (no alignment required,
/// as `copy_from_user`). `EFAULT` when any byte of it is not readable.
pub(crate) fn uread<T: Copy>(addr: usize) -> Result<T> {
    UserInPtr::<T>::from(addr)
        .read_unaligned()
        .map_err(|_| FsError::BadAddress)
}

/// `value` copied out to the user address `addr` (no alignment required).
/// `EFAULT` when any byte of it is not writable.
pub(crate) fn uwrite<T: Copy>(addr: usize, value: T) -> Result<()> {
    UserOutPtr::<T>::from(addr)
        .write_unaligned(value)
        .map_err(|_| FsError::BadAddress)
}

/// An `_IOWR` argument: the struct at `addr` copied in, `f` run on the
/// kernel copy, and the copy written back when `f` succeeds. An error from
/// `f` writes nothing back.
///
/// The write-back happens after `f` returned, so after every lock `f` took
/// is released: a fault there costs the caller `EFAULT` and nothing else.
pub(crate) fn uinout<T: Copy, R>(addr: usize, f: impl FnOnce(&mut T) -> Result<R>) -> Result<R> {
    let mut value = uread::<T>(addr)?;
    let ret = f(&mut value)?;
    uwrite(addr, value)?;
    Ok(ret)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    #[repr(C)]
    struct Pair {
        a: u32,
        b: u64,
    }

    #[test]
    fn inout_writes_back_only_on_success() {
        let mut p = Pair { a: 1, b: 2 };
        let addr = &mut p as *mut Pair as usize;
        let r = uinout::<Pair, _>(addr, |k| {
            k.a = 10;
            Ok(7)
        });
        assert_eq!(r, Ok(7));
        assert_eq!(p, Pair { a: 10, b: 2 });
        let r = uinout::<Pair, usize>(addr, |k| {
            k.b = 99;
            Err(FsError::InvalidParam)
        });
        assert_eq!(r, Err(FsError::InvalidParam));
        assert_eq!(
            p,
            Pair { a: 10, b: 2 },
            "a failed handler writes nothing back"
        );
    }

    #[test]
    fn read_and_write_need_no_alignment() {
        let mut buf = [0u8; 32];
        let addr = buf.as_mut_ptr() as usize + 1;
        uwrite(addr, 0x1122_3344u32).unwrap();
        assert_eq!(uread::<u32>(addr).unwrap(), 0x1122_3344);
        assert_eq!(&buf[1..5], &0x1122_3344u32.to_ne_bytes());
    }

    #[test]
    fn null_is_efault_not_a_fault() {
        assert_eq!(uread::<u32>(0), Err(FsError::BadAddress));
        assert_eq!(uwrite(0, 1u32), Err(FsError::BadAddress));
        assert_eq!(
            uinout::<u32, ()>(0, |_| panic!("must not run")),
            Err(FsError::BadAddress)
        );
    }
}
