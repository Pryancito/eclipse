//! Fault-tolerant kernel accesses to user memory: an exception table.
//!
//! The rest of the kernel validates a user pointer against the VMAR
//! (`check_for`, `check_user_access`) and then dereferences it. Between the
//! check and the access a sibling thread can `munmap` or `mprotect` the page,
//! and the dereference is then a kernel page fault that the user VMAR cannot
//! resolve. On bare metal that fault is reported as a kernel bug and halts the
//! machine whenever a spin lock is held -- which is exactly where the futex
//! code reads its word.
//!
//! The primitives here do what Linux's `get_user`/`futex_atomic_cmpxchg_inatomic`
//! do. Each is a tiny leaf function written in assembly (`bare/uaccess.rs`);
//! every instruction in it that touches user memory is registered in the
//! `__ex_table` linker section as an [`ExEntry`]: (faulting instruction,
//! fixup address, kind). The kernel page-fault entry of every architecture
//! looks the faulting PC up with [`search`] before anything else:
//!
//! * [`ExKind::Resolve`]: the fault is first offered to the current process's
//!   VMAR (demand paging, copy-on-write), exactly as a plain dereference would
//!   be, and the instruction is retried if that resolved it. Only a fault the
//!   VMAR cannot fix resumes at the fixup, which makes the primitive return
//!   [`Fault`].
//! * [`ExKind::NoFault`]: the fault goes straight to the fixup. For callers
//!   that hold a spin lock: resolving a fault may allocate, take the VMAR's
//!   locks or even wait for a pager, none of which may happen there. Such a
//!   caller drops its locks on [`Fault`], faults the page in with a
//!   [`Resolve`](ExKind::Resolve) access ([`read_u32`],
//!   [`fault_in_writeable`]) and retries -- Linux's `pagefault_disable()` +
//!   `fault_in_user_writeable()` + retry.
//!
//! On a `libos` build guest memory is host memory: reads go through the host
//! (`user::try_read_u32`, a page the host no longer has reads as zero, which is
//! what a decommitted guest page promises), and the atomics are plain atomics.

#[cfg(feature = "libos")]
use core::sync::atomic::AtomicU32;

/// The access hit a page the current address space does not map with the
/// access it needs (or, for a `_nofault` primitive, one that is not present
/// right now). The user-space answer is `EFAULT`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fault;

/// What the page-fault handler does with a fault at an [`ExEntry`]'s
/// instruction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub enum ExKind {
    /// Try the user VMAR first; resume at the fixup only if it cannot help.
    Resolve = 0,
    /// Resume at the fixup at once; never resolve (spin-lock-held callers).
    NoFault = 1,
}

/// One `__ex_table` record. Three absolute words, written by the
/// `.quad`/`.dword` directives in `bare/uaccess.rs` -- the layout is that
/// assembly's, so it is `repr(C)` and must not change on one side alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct ExEntry {
    /// Address of the instruction that may fault.
    pub insn: usize,
    /// Where to resume when it does and the fault is not resolved.
    pub fixup: usize,
    /// An [`ExKind`] as a raw word.
    pub kind: usize,
}

impl ExEntry {
    /// The entry's kind. A word that names no kind is treated as
    /// [`ExKind::NoFault`], the one that never runs more code in the fault.
    pub fn kind(&self) -> ExKind {
        if self.kind == ExKind::Resolve as usize {
            ExKind::Resolve
        } else {
            ExKind::NoFault
        }
    }
}

/// The entry for the instruction at `pc`, if any.
///
/// A linear scan: the table holds a couple of dozen entries, and it is only
/// consulted for a kernel-mode page fault, which already costs far more than
/// the scan.
pub fn search(table: &[ExEntry], pc: usize) -> Option<&ExEntry> {
    table.iter().find(|e| e.insn == pc)
}

/// The kernel's own table: the records the linker collected between
/// `__ex_table_start` and `__ex_table_end` (see the arch linker scripts).
#[cfg(not(feature = "libos"))]
pub fn table() -> &'static [ExEntry] {
    unsafe extern "C" {
        static __ex_table_start: ExEntry;
        static __ex_table_end: ExEntry;
    }
    // SAFETY: the linker script brackets the `__ex_table` input sections,
    // which hold nothing but 8-byte-aligned `ExEntry` records, with these two
    // symbols; the range is read-only data for the life of the kernel.
    unsafe {
        let start = core::ptr::addr_of!(__ex_table_start);
        let end = core::ptr::addr_of!(__ex_table_end);
        let len = (end as usize - start as usize) / core::mem::size_of::<ExEntry>();
        core::slice::from_raw_parts(start, len)
    }
}

/// The host build has no table: no guest access faults in the kernel.
#[cfg(feature = "libos")]
pub fn table() -> &'static [ExEntry] {
    &[]
}

/// Called by every architecture's kernel page-fault entry with the faulting
/// PC: `Some(new_pc)` when the fault belongs to a primitive of this module and
/// has been dealt with -- either resolved through the user VMAR (`new_pc ==
/// pc`, retry the instruction) or turned into a [`Fault`] return (`new_pc` is
/// the fixup). `None` means it is not ours; report it as before.
#[cfg(not(feature = "libos"))]
pub(crate) fn fixup_kernel_fault(pc: usize, vaddr: usize, flags: crate::MMUFlags) -> Option<usize> {
    let entry = search(table(), pc)?;
    FIXUPS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    if entry.kind() == ExKind::Resolve
        && vaddr < USER_MAX
        && crate::KHANDLER.resolve_user_fault(vaddr, flags)
    {
        return Some(pc);
    }
    Some(entry.fixup)
}

/// Faults taken inside a primitive of this module (resolved or not).
static FIXUPS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// How many page faults the primitives of this module have taken since boot.
pub fn faults_taken() -> u64 {
    FIXUPS.load(core::sync::atomic::Ordering::Relaxed)
}

/// First address above the user half (see `user::USER_MAX`). The safe
/// primitives refuse anything at or above it: the kernel is mapped in every
/// address space, so a "user" pointer into it would not fault -- it would
/// read or write kernel memory.
const USER_MAX: usize = 0x0000_8000_0000_0000;

#[inline(always)]
fn user_range(addr: usize, len: usize) -> Result<(), Fault> {
    match addr.checked_add(len) {
        Some(end) if end <= USER_MAX => Ok(()),
        _ => Err(Fault),
    }
}

#[inline(always)]
fn user_word(addr: usize) -> Result<(), Fault> {
    if addr < USER_MAX && addr.is_multiple_of(4) {
        Ok(())
    } else {
        Err(Fault)
    }
}

/// What the assembly returns instead of a value when the access faulted: bit
/// 32 alone. Every value is a 32-bit word, zero- or (riscv64) sign-extended to
/// 64 bits, so its top half is all zeroes or all ones, never this.
pub const FAULT_WORD: u64 = 1 << 32;

#[inline(always)]
fn word(r: u64) -> Result<u32, Fault> {
    if r == FAULT_WORD {
        Err(Fault)
    } else {
        Ok(r as u32)
    }
}

#[inline(always)]
fn cas(r: u64, old: u32) -> Result<Result<u32, u32>, Fault> {
    let v = word(r)?;
    Ok(if v == old { Ok(v) } else { Err(v) })
}

macro_rules! raw_api {
    ($nofault:ident, $kind:literal) => {
        /// Raw entry points with no user-half check, for words the caller
        /// knows to be either a user address or a live kernel mapping (a
        /// process-shared futex reaches its word through the physmap).
        pub mod $nofault {
            use super::*;
            use crate::imp::uaccess as asm;

            /// Load the word at `addr` (`SeqCst`).
            ///
            /// # Safety
            /// `addr` is 4-byte aligned and either a user address or mapped
            /// kernel memory that may be read.
            #[inline]
            pub unsafe fn read_u32(addr: usize) -> Result<u32, Fault> {
                word(unsafe { asm::read_u32::<$kind>(addr) })
            }

            /// Store `val` into the word at `addr` (`SeqCst`).
            ///
            /// # Safety
            /// As [`read_u32`], and the word may be written.
            #[inline]
            pub unsafe fn write_u32(addr: usize, val: u32) -> Result<(), Fault> {
                word(unsafe { asm::write_u32::<$kind>(addr, val) }).map(|_| ())
            }

            /// Compare-and-swap the word at `addr`: `Ok(old)` when it held
            /// `old` and now holds `new`, `Err(found)` when it held `found`.
            ///
            /// # Safety
            /// As [`write_u32`].
            #[inline]
            pub unsafe fn cmpxchg_u32(
                addr: usize,
                old: u32,
                new: u32,
            ) -> Result<Result<u32, u32>, Fault> {
                cas(unsafe { asm::cmpxchg_u32::<$kind>(addr, old, new) }, old)
            }

            /// Atomically add `val` to the word at `addr` (wrapping) and
            /// return what it held. Always a write access, even for 0.
            ///
            /// # Safety
            /// As [`write_u32`].
            #[inline]
            pub unsafe fn fetch_add_u32(addr: usize, val: u32) -> Result<u32, Fault> {
                word(unsafe { asm::fetch_add_u32::<$kind>(addr, val) })
            }
        }
    };
}

raw_api!(raw, 0);
raw_api!(raw_nofault, 1);

/// Load the user word at `addr`, resolving demand paging / CoW as a plain
/// access would; [`Fault`] when the page is not mapped readable.
#[inline]
pub fn read_u32(addr: usize) -> Result<u32, Fault> {
    user_word(addr)?;
    // SAFETY: a user-half address; a fault there is caught by the table.
    unsafe { raw::read_u32(addr) }
}

/// [`read_u32`] for a spin-lock-held caller: never resolves a fault, so a
/// page that is simply not present yet is a [`Fault`] too (retry after
/// [`read_u32`] outside the lock).
#[inline]
pub fn read_u32_nofault(addr: usize) -> Result<u32, Fault> {
    user_word(addr)?;
    // SAFETY: as `read_u32`.
    unsafe { raw_nofault::read_u32(addr) }
}

/// Store `val` into the user word at `addr`.
#[inline]
pub fn write_u32(addr: usize, val: u32) -> Result<(), Fault> {
    user_word(addr)?;
    // SAFETY: as `read_u32`.
    unsafe { raw::write_u32(addr, val) }
}

/// [`write_u32`] that never resolves a fault.
#[inline]
pub fn write_u32_nofault(addr: usize, val: u32) -> Result<(), Fault> {
    user_word(addr)?;
    // SAFETY: as `read_u32`.
    unsafe { raw_nofault::write_u32(addr, val) }
}

/// Compare-and-swap the user word at `addr` (`SeqCst`).
#[inline]
pub fn cmpxchg_u32(addr: usize, old: u32, new: u32) -> Result<Result<u32, u32>, Fault> {
    user_word(addr)?;
    // SAFETY: as `read_u32`.
    unsafe { raw::cmpxchg_u32(addr, old, new) }
}

/// [`cmpxchg_u32`] that never resolves a fault.
#[inline]
pub fn cmpxchg_u32_nofault(addr: usize, old: u32, new: u32) -> Result<Result<u32, u32>, Fault> {
    user_word(addr)?;
    // SAFETY: as `read_u32`.
    unsafe { raw_nofault::cmpxchg_u32(addr, old, new) }
}

/// Atomically add `val` to the user word at `addr`, returning the old value.
#[inline]
pub fn fetch_add_u32(addr: usize, val: u32) -> Result<u32, Fault> {
    user_word(addr)?;
    // SAFETY: as `read_u32`.
    unsafe { raw::fetch_add_u32(addr, val) }
}

/// Make the user word at `addr` present and writable (resolving CoW), as
/// Linux's `fault_in_user_writeable`: an atomic add of zero, which is a write
/// access on every architecture whatever the word holds. A caller whose
/// `_nofault` store or CAS failed does this with its locks dropped and
/// retries; [`Fault`] here is a real `EFAULT`.
#[inline]
pub fn fault_in_writeable(addr: usize) -> Result<(), Fault> {
    fetch_add_u32(addr, 0).map(|_| ())
}

/// Copy `dst.len()` bytes from user address `src` into `dst`.
pub fn copy_from_user(dst: &mut [u8], src: usize) -> Result<(), Fault> {
    // SAFETY: `dst` is ours, valid for `dst.len()` bytes of writes.
    unsafe { copy_from_user_raw(dst.as_mut_ptr(), src, dst.len()) }
}

/// Copy `src` to user address `dst`.
pub fn copy_to_user(dst: usize, src: &[u8]) -> Result<(), Fault> {
    // SAFETY: `src` is ours, valid for `src.len()` bytes of reads.
    unsafe { copy_to_user_raw(dst, src.as_ptr(), src.len()) }
}

/// [`copy_from_user`] into a raw kernel destination, for a copy that lands
/// in memory that is not a `[u8]` yet (a `MaybeUninit<T>`, a `Vec`'s spare
/// capacity): making a `&mut [u8]` of uninitialised bytes would itself be
/// undefined behaviour. On [`Fault`] the bytes before the faulting one have
/// been written and the rest are untouched.
///
/// # Safety
/// `dst` is valid for `len` bytes of writes and does not overlap the user
/// range.
pub unsafe fn copy_from_user_raw(dst: *mut u8, src: usize, len: usize) -> Result<(), Fault> {
    if len == 0 {
        return Ok(());
    }
    user_range(src, len)?;
    // SAFETY: `src..src+len` is in the user half (a fault there is caught by
    // the table); `dst` is the caller's.
    let left = unsafe { crate::imp::uaccess::copy_bytes(dst as usize, src, len) };
    if left == 0 {
        Ok(())
    } else {
        Err(Fault)
    }
}

/// [`copy_to_user`] from a raw kernel source.
///
/// # Safety
/// `src` is valid for `len` bytes of reads and does not overlap the user
/// range.
pub unsafe fn copy_to_user_raw(dst: usize, src: *const u8, len: usize) -> Result<(), Fault> {
    if len == 0 {
        return Ok(());
    }
    user_range(dst, len)?;
    // SAFETY: `dst..dst+len` is in the user half; `src` is the caller's.
    let left = unsafe { crate::imp::uaccess::copy_bytes(dst, src as usize, len) };
    if left == 0 {
        Ok(())
    } else {
        Err(Fault)
    }
}

/// The plain-atomic view of a word, for the `libos` backend.
#[cfg(feature = "libos")]
#[inline(always)]
pub(crate) fn atomic_at(addr: usize) -> &'static AtomicU32 {
    // SAFETY: libos callers hand in a host address the guest maps.
    unsafe { &*(addr as *const AtomicU32) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::{AtomicU32, Ordering};

    fn e(insn: usize, fixup: usize, kind: ExKind) -> ExEntry {
        ExEntry {
            insn,
            fixup,
            kind: kind as usize,
        }
    }

    #[test]
    fn search_finds_exactly_the_registered_instruction() {
        let t = [
            e(0x1000, 0x1010, ExKind::Resolve),
            e(0x2004, 0x2020, ExKind::NoFault),
            e(0x1008, 0x1010, ExKind::Resolve),
        ];
        assert_eq!(search(&t, 0x2004).map(|e| e.fixup), Some(0x2020));
        assert_eq!(search(&t, 0x1008).map(|e| e.kind()), Some(ExKind::Resolve));
        // One byte off is a different instruction: never fixed up.
        assert!(search(&t, 0x2005).is_none());
        assert!(search(&t, 0x1004).is_none());
        assert!(search(&[], 0x1000).is_none());
    }

    #[test]
    fn an_unknown_kind_is_treated_as_nofault() {
        let mut x = e(1, 2, ExKind::Resolve);
        x.kind = 7;
        assert_eq!(x.kind(), ExKind::NoFault);
    }

    #[test]
    fn the_fault_sentinel_never_collides_with_a_value() {
        // Zero-extended (x86_64, aarch64) and sign-extended (riscv64) words.
        for v in [0u32, 1, 0x7fff_ffff, 0x8000_0000, u32::MAX] {
            assert_eq!(word(v as u64), Ok(v));
            assert_eq!(word(v as i32 as i64 as u64), Ok(v));
        }
        assert_eq!(word(FAULT_WORD), Err(Fault));
        assert_eq!(cas(5, 5), Ok(Ok(5)));
        assert_eq!(cas(6, 5), Ok(Err(6)));
        assert_eq!(cas(FAULT_WORD, 5), Err(Fault));
    }

    #[test]
    fn the_safe_primitives_refuse_kernel_and_misaligned_addresses() {
        assert_eq!(read_u32(USER_MAX), Err(Fault));
        assert_eq!(read_u32_nofault(usize::MAX & !3), Err(Fault));
        assert_eq!(cmpxchg_u32(0xffff_ff00_0000_0000, 0, 1), Err(Fault));
        assert_eq!(write_u32(0x1002, 0), Err(Fault));
    }

    #[test]
    fn the_libos_backend_reads_and_writes_host_words() {
        let w = alloc::boxed::Box::leak(alloc::boxed::Box::new(AtomicU32::new(5)));
        let a = w as *const AtomicU32 as usize;
        if a >= USER_MAX {
            return;
        }
        assert_eq!(read_u32(a), Ok(5));
        assert_eq!(read_u32_nofault(a), Ok(5));
        assert_eq!(cmpxchg_u32(a, 5, 6), Ok(Ok(5)));
        assert_eq!(cmpxchg_u32_nofault(a, 5, 7), Ok(Err(6)));
        assert_eq!(fetch_add_u32(a, 2), Ok(6));
        assert_eq!(write_u32_nofault(a, 1), Ok(()));
        assert_eq!(fault_in_writeable(a), Ok(()));
        assert_eq!(w.load(Ordering::SeqCst), 1);
        let mut buf = [0u8; 4];
        assert_eq!(copy_from_user(&mut buf, a), Ok(()));
        assert_eq!(u32::from_ne_bytes(buf), 1);
        assert_eq!(copy_to_user(a, &9u32.to_ne_bytes()), Ok(()));
        assert_eq!(w.load(Ordering::SeqCst), 9);
    }

    #[test]
    fn injected_faults_are_reported_once_each() {
        let w = alloc::boxed::Box::leak(alloc::boxed::Box::new(AtomicU32::new(3)));
        let a = w as *const AtomicU32 as usize;
        if a >= USER_MAX {
            return;
        }
        testing::inject(2, 1);
        assert_eq!(read_u32_nofault(a), Err(Fault));
        assert_eq!(cmpxchg_u32_nofault(a, 3, 4), Err(Fault));
        assert_eq!(read_u32_nofault(a), Ok(3));
        assert_eq!(read_u32(a), Err(Fault));
        assert_eq!(read_u32(a), Ok(3));
        testing::inject(0, 0);
    }
}

/// Fault injection for host tests of the callers' retry paths. A `libos`
/// guest access does not fault the way a bare-metal one does, so the
/// `_nofault` -> drop locks -> fault in -> retry paths (and their `EFAULT`
/// answer) could not otherwise be exercised off the machine.
#[cfg(feature = "libos")]
pub mod testing {
    use core::cell::Cell;

    std::thread_local! {
        static NOFAULT: Cell<u32> = const { Cell::new(0) };
        static RESOLVE: Cell<u32> = const { Cell::new(0) };
    }

    /// Make the next `nofault` `_nofault` accesses and the next `resolve`
    /// resolving accesses of THIS thread report [`Fault`](super::Fault)
    /// without touching memory. `inject(0, 0)` disarms.
    pub fn inject(nofault: u32, resolve: u32) {
        NOFAULT.with(|c| c.set(nofault));
        RESOLVE.with(|c| c.set(resolve));
    }

    /// Consume one injected fault of the given kind, if armed.
    pub(crate) fn take(nofault: bool) -> bool {
        let cell = if nofault { &NOFAULT } else { &RESOLVE };
        cell.with(|c| {
            let n = c.get();
            if n > 0 {
                c.set(n - 1);
                true
            } else {
                false
            }
        })
    }
}
