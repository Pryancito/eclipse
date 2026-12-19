//! `get_user` / `put_user` / `copy_{from,to}_user` for the arrays and
//! buffers a DRM ioctl's struct points at, and for the async pre-sleeps that
//! read a request before its arm runs. Every one copies through `uaccess`:
//! a page the caller unmaps (or never mapped, or mapped read-only for a
//! reply) is EFAULT, never a kernel page fault. Out of `drm_scheme.rs` for
//! its size ceiling.

use rcore_fs::vfs::{FsError, Result};

/// `get_user` on element `i` of a user array: a copy through `uaccess`, so
/// a page the caller unmapped (or never mapped) is EFAULT, never a kernel
/// page fault. Linux reads nested arrays with `get_user`/`copy_from_user`,
/// which take any address and any alignment, and so does this.
pub(super) fn uget<T: Copy>(ptr: u64, i: usize) -> Result<T> {
    let at = elem_addr::<T>(ptr, i)?;
    super::super::ucopy::uread(at)
}

/// The address of element `i` of a user array of `T`s at `ptr`: EFAULT when
/// it does not fit the address space (no wrap into the kernel half).
fn elem_addr<T>(ptr: u64, i: usize) -> Result<usize> {
    i.checked_mul(core::mem::size_of::<T>())
        .and_then(|off| (ptr as usize).checked_add(off))
        .ok_or(FsError::BadAddress)
}

/// The `count` elements of a user array, copied into a kernel `Vec` that is
/// asked for fallibly: `memdup_array_user`, ENOMEM when the heap cannot hold
/// it. The count is the caller's -- a `u32`, so up to 16 GiB of `u32`s -- and
/// a `collect()` of it was an infallible allocation, which is `alloc_error`
/// and a kernel panic, not ENOMEM. One copy through `uaccess`: EFAULT for a
/// range the caller unmapped, even after `ucheck_n` passed it.
pub(super) fn uget_vec<T: Copy>(ptr: u64, count: usize) -> Result<alloc::vec::Vec<T>> {
    let mut out = alloc::vec::Vec::new();
    out.try_reserve_exact(count)
        .map_err(|_| FsError::NoMemory)?;
    // Cannot overflow: the reservation of `count` `T`s succeeded.
    let bytes = count * core::mem::size_of::<T>();
    // SAFETY: the spare capacity holds `count` `T`s (`bytes` bytes); the
    // length is set only once every byte of them was copied, and the uAPI
    // element types are plain integers, valid for any bit pattern.
    unsafe {
        kernel_hal::uaccess::copy_from_user_raw(out.as_mut_ptr() as *mut u8, ptr as usize, bytes)
            .map_err(|_| FsError::BadAddress)?;
        out.set_len(count);
    }
    Ok(out)
}

/// `put_user` of `v` as element `i` of a user array, through `uaccess`.
pub(super) fn uput<T: Copy>(ptr: u64, i: usize, v: T) -> Result<()> {
    let at = elem_addr::<T>(ptr, i)?;
    super::super::ucopy::uwrite(at, v)
}

/// `copy_to_user` of `vals` to a user array, through `uaccess`, so the
/// destination needs no alignment and a page unmapped under it is EFAULT.
pub(super) fn ucopy_out<T: Copy>(ptr: u64, vals: &[T]) -> Result<()> {
    ucopy_bytes_out(ptr as usize, kbytes(vals))
}

/// The bytes of a slice of plain uAPI values.
fn kbytes<T: Copy>(vals: &[T]) -> &[u8] {
    // SAFETY: `vals` is ours; reading its bytes is reading plain C structs.
    unsafe { core::slice::from_raw_parts(vals.as_ptr() as *const u8, core::mem::size_of_val(vals)) }
}

/// `copy_to_user` of raw bytes.
pub(super) fn ucopy_bytes_out(addr: usize, bytes: &[u8]) -> Result<()> {
    // SAFETY: `bytes` is ours.
    unsafe { kernel_hal::uaccess::copy_to_user_raw(addr, bytes.as_ptr(), bytes.len()) }
        .map_err(|_| FsError::BadAddress)
}

/// `bytes` of the caller's memory at `addr`, copied into a kernel buffer
/// aligned for any uAPI struct: what an async pre-sleep reads a request
/// from, so the driver helpers that take a struct's address are handed
/// kernel memory and never the caller's (which another thread may unmap
/// under them).
pub(super) fn ucopy_in(addr: usize, bytes: usize) -> Result<alloc::vec::Vec<u64>> {
    let words = bytes.div_ceil(8);
    let mut buf = alloc::vec::Vec::new();
    buf.try_reserve_exact(words)
        .map_err(|_| FsError::NoMemory)?;
    buf.resize(words, 0u64);
    // SAFETY: `buf` holds `words * 8 >= bytes` bytes we own.
    unsafe { kernel_hal::uaccess::copy_from_user_raw(buf.as_mut_ptr() as *mut u8, addr, bytes) }
        .map_err(|_| FsError::BadAddress)?;
    Ok(buf)
}
