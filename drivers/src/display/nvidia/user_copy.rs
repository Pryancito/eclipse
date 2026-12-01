//! Reading a nouveau ioctl's argument and the arrays it points at: the
//! `access_ok()` / `copy_from_user()` of `display::nvidia`'s ioctl arms.
//! Own file for the size ceiling (`xtask tamano`).

use alloc::vec::Vec;

/// `access_ok()` for a user array a nouveau ioctl is about to read directly:
/// `count` `T`s at `ptr` must lie in the user half (a zero count needs no
/// pointer at all, matching how the arms treat `*_count == 0`). Without this,
/// `op_ptr`/`push_ptr`/`wait_ptr`/`sig_ptr` were kernel-side reads at any
/// address the (0666) render node's caller chose.
pub(super) fn user_slice_ok<T>(ptr: u64, count: u32) -> bool {
    match (count as usize).checked_mul(core::mem::size_of::<T>()) {
        Some(bytes) => super::super::nouveau_uapi::user_range_ok(ptr as usize, bytes),
        None => false,
    }
}

/// `copy_from_user()` of a user array an ioctl looks at more than once:
/// `count` `T`s at `ptr`, checked as [`user_slice_ok`] checks them (EFAULT)
/// and read ONCE, so that what was checked (a sync's handle against its
/// owner, a push's length, a buffer's index) is what is used. Walking the
/// caller's memory each time let another of its threads change an entry
/// between the check and the use. The copy is made with `try_reserve`
/// (ENOMEM), never an infallible allocation; the callers cap `count` first.
pub(super) fn copy_user_slice<T: Copy>(ptr: u64, count: u32) -> Result<Vec<T>, i32> {
    use super::super::nouveau_uapi as nv;
    if !user_slice_ok::<T>(ptr, count) {
        return Err(nv::EFAULT);
    }
    let n = count as usize;
    let mut out: Vec<T> = Vec::new();
    out.try_reserve_exact(n).map_err(|_| nv::ENOMEM)?;
    let src = ptr as *const T;
    for i in 0..n {
        // SAFETY: `user_slice_ok` put the `n` elements in the user half, as
        // every reader of these arrays requires; unaligned because nothing
        // makes a caller align its arrays.
        out.push(unsafe { core::ptr::read_unaligned(src.add(i)) });
    }
    Ok(out)
}

/// One read of an ioctl's own struct at `arg`, taken before anything in it
/// is looked at: the arm then works on the copy, so a count or a pointer it
/// checked cannot change under it. `arg` is the caller's own memory when
/// the kernel's driver answers, and `drm_remote`'s copy in udrv-nvidia.
///
/// # Safety
/// `arg` points at `size_of::<T>()` readable bytes, as the arms'
/// `&*(arg as *const T)` always took it to.
pub(super) unsafe fn read_arg<T>(arg: usize) -> T {
    core::ptr::read_unaligned(arg as *const T)
}

/// `GEM_PUSHBUF`'s answer, written back into the caller's struct at `arg`:
/// the four fields the arm answers (`suffix0`, `suffix1`, `vram_available`,
/// `gart_available`), each only when the arm changed it from what it read
/// (`before`), as the arm's own stores into the caller's struct did before
/// it worked on a copy. Nothing else of the struct is written.
pub(super) fn pushbuf_answer_back(
    arg: usize,
    before: &super::super::nouveau_uapi::DrmNouveauGemPushbuf,
    after: &super::super::nouveau_uapi::DrmNouveauGemPushbuf,
) {
    use super::super::nouveau_uapi::DrmNouveauGemPushbuf as Pb;
    let at = arg as *mut Pb;
    // SAFETY: `arg` is the struct `read_arg` read, writable for an `_IOWR`
    // ioctl; each store is one field of it, unaligned as the read was.
    unsafe {
        if after.suffix0 != before.suffix0 {
            core::ptr::addr_of_mut!((*at).suffix0).write_unaligned(after.suffix0);
        }
        if after.suffix1 != before.suffix1 {
            core::ptr::addr_of_mut!((*at).suffix1).write_unaligned(after.suffix1);
        }
        if after.vram_available != before.vram_available {
            core::ptr::addr_of_mut!((*at).vram_available).write_unaligned(after.vram_available);
        }
        if after.gart_available != before.gart_available {
            core::ptr::addr_of_mut!((*at).gart_available).write_unaligned(after.gart_available);
        }
    }
}
