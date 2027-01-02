// 来自用户空间的裸指针
//! Raw pointer from user land.

use crate::{MMUFlags, VirtAddr, PAGE_SIZE};
use alloc::{borrow::Cow, string::String, vec::Vec};
use core::{
    fmt::{Debug, Formatter},
    marker::PhantomData,
    ops::{Deref, DerefMut},
};

/// DEBUG: escanea los bytes que el kernel está a punto de copiar a memoria de
/// usuario buscando el patrón LE `00 80 ff ff` (= la mitad alta `0xffff8000` de
/// un puntero physmap del kernel). Si aparece, el kernel está FILTRANDO un
/// puntero de kernel a usuario — la causa de que apk acabe con `rbp =
/// 0xffff8000_xxxxxxxx`. Escaneo acotado a 4 KiB para no frenar copias grandes.
///
/// Gated behind the `uleak-scan` feature: the scan is a byte-stride pass over
/// up to 4 KiB on the return path of EVERY data-returning syscall (read,
/// readv, getdents64, fstat, recvfrom, ...), which is far too expensive to
/// leave in the default build now that the original leak is fixed. Re-enable
/// the feature to chase a regression.
#[cfg(all(not(feature = "libos"), feature = "uleak-scan"))]
fn dbg_scan_physmap_leak(bytes: &[u8], dst: usize, who: &str) {
    let n = bytes.len().min(4096);
    let mut i = 0;
    while i + 4 <= n {
        if bytes[i] == 0x00 && bytes[i + 1] == 0x80 && bytes[i + 2] == 0xff && bytes[i + 3] == 0xff
        {
            warn!(
                "[uleak] physmap-high 0xffff8000 -> usuario dst={:#x} off={} via={} len={}",
                dst,
                i,
                who,
                bytes.len()
            );
            return;
        }
        i += 1;
    }
}

// 来自用户空间的裸指针
/// Raw pointer from user land.
#[repr(transparent)]
#[derive(Copy, Clone)]
pub struct UserPtr<T, P: Policy>(*mut T, PhantomData<P>);

// 标识用户指针功能的基特征。
/// Base trait for Markers of user pointer policy.
pub trait Policy {}

// 标记一个用于输入的指针。
/// Marks a pointer used to read.
pub trait Read: Policy {}

// 标记一个用于输出的指针。
/// Marks a pointer used to write.
pub trait Write: Policy {}

// 输入指针的类型参数。
/// Type argument for user pointer used to read.
pub struct In;

// 输出指针的类型参数。
/// Type argument for user pointer used to write.
pub struct Out;

// 既用于输入有用于输出的指针的类型参数。
/// Type argument for user pointer used to both read and write.
pub struct InOut;

impl Policy for In {}
impl Policy for Out {}
impl Policy for InOut {}
impl Read for In {}
impl Write for Out {}
impl Read for InOut {}
impl Write for InOut {}

pub type UserInPtr<T> = UserPtr<T, In>;
pub type UserOutPtr<T> = UserPtr<T, Out>;
pub type UserInOutPtr<T> = UserPtr<T, InOut>;

// 用户指针操作的异常类型。
/// The error type which is returned from user pointer operation.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Error {
    InvalidUtf8,
    InvalidPointer,
    BufferTooSmall,
    InvalidLength,
    InvalidVectorAddress,
    /// The kernel heap could not hold the copy. Every copy whose size the
    /// caller chose is asked for fallibly: an infallible one that does not
    /// fit is `alloc_error`, which is a kernel panic, so one process's
    /// oversized argument took the machine.
    NoMemory,
    /// An `argv`/`envp` walk ran over its [`ArgBudget`]: `E2BIG`.
    TooBig,
}

// 本模块用到的只是用户指针操作结果的类型。
type Result<T> = core::result::Result<T, Error>;

impl<T, P: Policy> Debug for UserPtr<T, P> {
    fn fmt(&self, f: &mut Formatter<'_>) -> core::fmt::Result {
        // 打印用户指针就是打印裸指针
        write!(f, "{:?}", self.0)
    }
}

/// First address above the user half. Canonical x86_64 splits at
/// `0x0000_8000_0000_0000`, and Sv39/Sv48/aarch64 user ranges all sit below it,
/// so one constant covers every bare-metal target.
const USER_MAX: usize = 0x0000_8000_0000_0000;

/// Whether `[addr, addr + bytes)` fits below `max` without wrapping.
///
/// Split out of [`in_user_half`] so the arithmetic — which is the part that
/// can regress — is compiled and unit-tested on the host, where the only
/// buildable configuration is `libos` and [`in_user_half`] itself is a
/// constant `true`.
#[inline]
fn range_within(addr: usize, bytes: usize, max: usize) -> bool {
    match addr.checked_add(bytes) {
        Some(end) => end <= max,
        None => false,
    }
}

/// Whether `[addr, addr + bytes)` lies entirely in the user half.
///
/// The kernel is mapped into EVERY address space, so a pointer that arrived
/// from userspace naming a kernel address is not a fault waiting to happen —
/// it resolves, and the copy lands in kernel memory. `check()` previously
/// tested only null and alignment, which made every syscall out-pointer an
/// arbitrary kernel-memory write and every in-pointer an arbitrary kernel-memory
/// read. Linux rejects these with EFAULT via `access_ok()`; so do we.
///
/// `libos` builds run in a host process where "user" addresses are ordinary
/// host addresses, so the bound does not apply there.
#[inline]
pub fn in_user_half(addr: usize, bytes: usize) -> bool {
    // `cfg!` rather than `#[cfg]` so the bare-metal arm is type-checked in
    // every configuration -- including the only one that builds on a
    // developer's host and in the unit-test job, which is `libos`. The
    // constant makes it fold away there.
    in_user_half_with(cfg!(feature = "libos") && !strict_user_half(), addr, bytes)
}

// `libos` only: the user-half bound applied on the calling thread as it is
// on bare metal, so a host test can watch an ioctl refuse a kernel pointer
// with EFAULT instead of reading through it. Off by default -- host
// addresses are not user-half addresses -- and per thread, so a test that
// turns it on changes nothing for the tests beside it. Seam BELOW what is
// tested: the arms under test keep calling `user_range_ok`.
#[cfg(feature = "libos")]
std::thread_local! {
    static STRICT_USER_HALF: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
}

/// Apply (`true`) or lift (`false`) the user-half bound on the calling
/// thread. `libos` only; see [`in_user_half`].
#[cfg(feature = "libos")]
pub fn set_strict_user_half(on: bool) {
    STRICT_USER_HALF.with(|c| c.set(on));
}

#[cfg(feature = "libos")]
#[inline]
fn strict_user_half() -> bool {
    STRICT_USER_HALF.with(|c| c.get())
}

#[cfg(not(feature = "libos"))]
#[inline(always)]
fn strict_user_half() -> bool {
    false
}

/// [`in_user_half`] with the exemption as an argument rather than a `cfg!`.
///
/// The exemption is the whole decision, and the only build this suite can
/// compile is the one that takes it: with the flag folded in, every host test
/// sees a constant `true` and nothing can tell an exemption from a bound that
/// simply never fires. Passed in, both answers are reachable from a test.
#[inline]
fn in_user_half_with(libos: bool, addr: usize, bytes: usize) -> bool {
    libos || range_within(addr, bytes, USER_MAX)
}

/// `access_ok()` for a raw `(addr, bytes)` pair that a device ioctl is about
/// to dereference directly: non-null when `bytes > 0`, and entirely inside
/// the user half (see [`in_user_half`]). Device `io_control` handlers receive
/// the ioctl argument as a bare `usize` and used to cast it straight to a
/// `&mut T`, which made every ioctl an arbitrary kernel-memory read/write for
/// a caller that passed a kernel address (and a kernel #PF for a NULL one).
/// Alignment is deliberately not required here: userspace structs arrive
/// however libdrm laid them out, and the callers read them with plain loads
/// on x86_64 where unaligned access is legal.
///
/// And mapped for reading: in the user half says nothing about anything
/// being there, and the handler is about to dereference it with no fault
/// fixup behind it (see `KernelHandler::check_user_access`). An ioctl on an
/// address nothing is mapped at, or a `PROT_NONE` one, was a kernel page
/// fault the user's address space refuses to resolve. A handler that only
/// writes asks [`user_range_ok_to_write`].
pub fn user_range_ok(addr: usize, bytes: usize) -> bool {
    user_range_allows(addr, bytes, MMUFlags::READ)
}

/// [`user_range_ok`] for a range the handler is about to write: every page
/// of it must allow that, or the write is the same unresolvable fault.
pub fn user_range_ok_to_write(addr: usize, bytes: usize) -> bool {
    user_range_allows(addr, bytes, MMUFlags::WRITE)
}

fn user_range_allows(addr: usize, bytes: usize, access: MMUFlags) -> bool {
    if bytes == 0 {
        return true;
    }
    addr != 0 && in_user_half(addr, bytes) && crate::KHANDLER.check_user_access(addr, bytes, access)
}

// FIXME: this is a workaround for `clear_child_tid`.
unsafe impl<T, P: Policy> Send for UserPtr<T, P> {}
unsafe impl<T, P: Policy> Sync for UserPtr<T, P> {}

impl<T, P: Policy> From<usize> for UserPtr<T, P> {
    fn from(ptr: usize) -> Self {
        UserPtr(ptr as _, PhantomData)
    }
}

impl<T, P: Policy> UserPtr<T, P> {
    // 检查 `size` 是否足够放下一个 `T` 的值，
    // 并从 `addr` 构造一个用户指针。
    /// Checks if `size` is enough to save a value of `T`,
    /// then constructs a user pointer from its value `addr`.
    pub fn from_addr_size(addr: usize, size: usize) -> Result<Self> {
        if size >= core::mem::size_of::<T>() {
            Ok(Self::from(addr))
        } else {
            Err(Error::BufferTooSmall)
        }
    }

    // 如果指针为空，返回 `true`。
    /// Returns `true` if the pointer is null.
    pub fn is_null(&self) -> bool {
        self.0.is_null()
    }

    // 偏移指针。
    // `count` 表示 `T` 的数量；
    // 例如，`count` 为 3 表示将指针移动 `3 * size_of::<T>()` 个字节。
    /// Calculates the offset from a pointer.
    /// `count` is in units of `T`;
    /// e.g., a `count` of 3 represents a pointer offset of `3 * size_of::<T>()` bytes.
    ///
    /// Plain address arithmetic: nothing here says the result points into
    /// the same mapping, or anywhere at all, so this is `wrapping_add`, not
    /// `pointer::add` (whose precondition, staying inside one allocation,
    /// a user address can never promise). Every access through the result
    /// checks it as it would any other user pointer.
    pub fn add(&self, count: usize) -> Self {
        Self(self.0.wrapping_add(count), PhantomData)
    }

    // 返回指针对应的虚地址。
    /// Returns the virtual address represented by the pointer.
    pub fn as_addr(&self) -> VirtAddr {
        self.0 as _
    }

    // 检查用户指针是否合法。
    //
    // 如果指针非空且对齐则返回 `OK(())`。
    /// Checks avaliability of the user pointer.
    ///
    /// Returns [`Ok(())`] if it is neither null nor unaligned, and lies in the
    /// user half of the address space.
    pub fn check(&self) -> Result<()> {
        self.check_len(1)
    }

    /// [`check`](Self::check) for a run of `count` elements starting here, so a
    /// slice that STARTS in the user half cannot run off its top end into the
    /// kernel.
    pub fn check_len(&self, count: usize) -> Result<()> {
        let bytes = self.user_bytes(count)?;
        // Being in the user half says nothing about anything being mapped
        // there, and this pointer is about to be dereferenced with no fault
        // fixup behind it. Ask the address space. See
        // `KernelHandler::check_user_range` for why an unmapped range here
        // used to kill the machine rather than return EFAULT.
        if !crate::KHANDLER.check_user_range(self.0 as usize, bytes) {
            return Err(Error::InvalidPointer);
        }
        Ok(())
    }

    /// [`check`](Self::check) for a value the caller is about to `access`
    /// through something other than this pointer's own `read` and `write`
    /// (a futex word, loaded and stored as an atomic): mapped is not enough
    /// for that, the page must allow it.
    pub fn check_for(&self, access: MMUFlags) -> Result<()> {
        self.check_len_for(1, access)
    }

    /// [`check_len`](Self::check_len) for a copy that is about to `access`
    /// the run: `READ` from the user, `WRITE` to it. Mapped is not enough,
    /// the pages must allow the access too; see
    /// `KernelHandler::check_user_access`.
    fn check_len_for(&self, count: usize, access: MMUFlags) -> Result<()> {
        let bytes = self.user_bytes(count)?;
        if !crate::KHANDLER.check_user_access(self.0 as usize, bytes, access) {
            return Err(Error::InvalidPointer);
        }
        Ok(())
    }

    /// [`check_len_for`](Self::check_len_for) without the alignment
    /// requirement: for a copy that goes through bytes and so has none.
    ///
    /// One question to the address space, as `check_len_for` asks:
    /// `check_user_access` already answers `false` for a range with any byte
    /// unmapped (every handler's is `check_user_range` and more). This also
    /// asked `check_user_range` after it, a second walk of the vmar that
    /// could never refuse; since native `rt_sigprocmask` copies go through
    /// here (1aed1cd93) the two walks made it ~20 % slower.
    fn check_len_for_unaligned(&self, count: usize, access: MMUFlags) -> Result<()> {
        let bytes = self.user_bytes_with(count, 1)?;
        if !crate::KHANDLER.check_user_access(self.0 as usize, bytes, access) {
            return Err(Error::InvalidPointer);
        }
        Ok(())
    }

    /// The bytes `count` elements from here take, when the pointer is
    /// neither null nor unaligned and they all lie in the user half.
    fn user_bytes(&self, count: usize) -> Result<usize> {
        self.user_bytes_with(count, core::mem::align_of::<T>())
    }

    /// [`user_bytes`](Self::user_bytes) with the alignment named, so that a
    /// copy that goes through bytes can ask for 1 --- which is what
    /// `copy_to_user` requires, and all it requires.
    ///
    /// The alignment this type needs is not the alignment the CALLER's ABI
    /// gives it: on i386 a `long long` is aligned to 4, so a 32-bit
    /// program's `struct rlimit64 *` or `struct statx *` is 4-aligned where
    /// the same structure here is 8-aligned. Insisting would answer `EFAULT`
    /// to a pointer Linux accepts. See `linux_syscall::narrow`.
    fn user_bytes_with(&self, count: usize, align: usize) -> Result<usize> {
        let bytes = count
            .checked_mul(core::mem::size_of::<T>())
            .ok_or(Error::InvalidLength)?;
        if !self.0.is_null()
            && (self.0 as usize).is_multiple_of(align)
            && in_user_half(self.0 as usize, bytes)
        {
            Ok(bytes)
        } else {
            Err(Error::InvalidPointer)
        }
    }

    /// Whether this element starts a page the run has not been checked on:
    /// the first one, or one at a page boundary. A scan that does not know
    /// its length checks each page as it reaches it.
    fn starts_a_page(&self, index: usize) -> bool {
        index == 0 || (self.0 as usize).is_multiple_of(PAGE_SIZE)
    }
}

/// Copy `len` bytes from the user address `src` into kernel memory at `dst`
/// through the fault-tolerant [`uaccess`](crate::uaccess) copy.
///
/// The checks in this module (`check_len_for` and friends) ask the address
/// space whether the range is mapped and allows the access, and then
/// something touches it. Between the two a sibling thread can `munmap` or
/// `mprotect` it. A plain dereference there was a kernel page fault the
/// user's address space would not resolve, which ended the machine; this
/// copy's instructions are in the exception table, so the same race is
/// [`Error::InvalidPointer`] -- `EFAULT` -- for the caller. A page that is
/// merely not present yet (demand paging, CoW) is resolved and the copy
/// carries on, as a plain access would have.
///
/// # Safety
/// `dst` is valid for `len` bytes of writes.
#[inline]
unsafe fn copy_in(dst: *mut u8, src: usize, len: usize) -> Result<()> {
    // SAFETY: the caller's.
    unsafe { crate::uaccess::copy_from_user_raw(dst, src, len) }.map_err(|_| Error::InvalidPointer)
}

/// [`copy_in`] the other way: `len` bytes from kernel `src` to user `dst`.
///
/// # Safety
/// `src` is valid for `len` bytes of reads.
#[inline]
unsafe fn copy_out(dst: usize, src: *const u8, len: usize) -> Result<()> {
    #[cfg(all(not(feature = "libos"), feature = "uleak-scan"))]
    dbg_scan_physmap_leak(
        // SAFETY: the caller's.
        unsafe { core::slice::from_raw_parts(src, len) },
        dst,
        "copy_out",
    );
    // SAFETY: the caller's.
    unsafe { crate::uaccess::copy_to_user_raw(dst, src, len) }.map_err(|_| Error::InvalidPointer)
}

impl<T, P: Policy> UserPtr<T, P> {
    /// Copy `count` elements from here into `dst`, with no check first: the
    /// copy itself answers [`Error::InvalidPointer`] for a range that is not
    /// there. For callers that checked the range (or the page) already.
    ///
    /// # Safety
    /// `dst` is valid for `count` elements of writes, and any bit pattern
    /// the user leaves there is a valid `T` (every `T` this module copies is
    /// plain data).
    #[inline]
    unsafe fn copy_to_kernel(&self, dst: *mut T, count: usize) -> Result<()> {
        let bytes = count
            .checked_mul(core::mem::size_of::<T>())
            .ok_or(Error::InvalidLength)?;
        // SAFETY: the caller's.
        unsafe { copy_in(dst as *mut u8, self.0 as usize, bytes) }
    }

    /// One `T` copied out of user memory, unchecked as
    /// [`copy_to_kernel`](Self::copy_to_kernel).
    #[inline]
    fn copy_one(&self) -> Result<T> {
        let mut v = core::mem::MaybeUninit::<T>::uninit();
        // SAFETY: `v` holds one `T`; on success every byte was written.
        unsafe {
            self.copy_to_kernel(v.as_mut_ptr(), 1)?;
            Ok(v.assume_init())
        }
    }
}

impl<T, P: Read> UserPtr<T, P> {
    // 取出指针值的引用（不要用于小于 8 字节的类型）。
    /// Converts to reference, with **no** check at all.
    ///
    /// # Safety
    /// This is a Rust reference to memory the user owns: nothing checked
    /// that it is mapped, in the user half or even non-null, and the user
    /// can unmap it or change it while the reference lives (which is
    /// undefined behaviour for a `&T`). Use [`read`](Self::read), which
    /// copies. The caller must know the memory is the kernel's to borrow
    /// for `'static` -- in practice, never; nothing in the tree calls this.
    #[allow(clippy::should_implement_trait)]
    pub unsafe fn as_ref(&self) -> &'static T {
        unsafe { &*self.0 }
    }

    // 读取但不移动指针所指的值（通过逐字节拷贝，但不需要 `Copy` 特征）。
    // 指针所指的值保持不变。
    /// Reads the value from `self` without moving it.
    /// This leaves the memory in self unchanged.
    ///
    /// A copy through [`uaccess`](crate::uaccess): a page the user unmaps
    /// or protects after the check is [`Error::InvalidPointer`], not a
    /// kernel page fault.
    pub fn read(&self) -> Result<T> {
        self.check_len_for(1, MMUFlags::READ)?;
        self.copy_one()
    }

    /// [`read`](Self::read) with **no** alignment requirement, which is
    /// what `copy_from_user` has.
    ///
    /// For a structure a 32-bit process passes: the same layout, aligned to
    /// 4 rather than to 8, because on i386 a `long long` aligns to 4. The
    /// aligned `read` answers `EFAULT` for such a pointer, which Linux
    /// accepts. See `linux_syscall::narrow`.
    pub fn read_unaligned(&self) -> Result<T> {
        self.check_len_for_unaligned(1, MMUFlags::READ)?;
        // A byte copy has no alignment requirement on the user side, and
        // lands in a properly aligned `MaybeUninit` on ours.
        self.copy_one()
    }

    // 和读取一样，
    // 但若指针为空，返回 `None`。
    /// Same as [`read`](Self::read),
    /// but returns [`None`] when pointer is null.
    pub fn read_if_not_null(&self) -> Result<Option<T>> {
        if !self.0.is_null() {
            Ok(Some(self.read()?))
        } else {
            Ok(None)
        }
    }

    // 构造一个从指针指向开始，长度为 `len` 的切片。
    /// Forms a slice from a user pointer and a `len`: a Rust reference
    /// **into user memory**, checked once.
    ///
    /// # Safety
    /// The check is a snapshot. The slice is `'static` and nothing pins the
    /// mapping behind it: a sibling thread can unmap it (and the next read
    /// through the slice is a kernel page fault with no fixup), remap
    /// something else there, or write it while the kernel reads (a data
    /// race on a `&[T]`). The caller must guarantee none of that can happen
    /// for as long as the slice is used -- the memory is not the user's
    /// (the libos host tests), or the process cannot run. Everything else
    /// copies: [`read_array`](Self::read_array),
    /// [`read_into`](Self::read_into).
    pub unsafe fn as_slice(&self, len: usize) -> Result<&'static [T]> {
        if len == 0 {
            Ok(&[])
        } else {
            self.check_len_for(len, MMUFlags::READ)?;
            Ok(unsafe { core::slice::from_raw_parts(self.0, len) })
        }
    }

    // 拷贝对象来构造一个 `Vec`。
    //
    // `len` 是成员的数量，而不是字节数。
    /// Copies elements into a new [`Vec`].
    ///
    /// The `len` argument is the number of **elements**, not the number of bytes.
    #[allow(clippy::uninit_vec)]
    pub fn read_array(&self, len: usize) -> Result<Vec<T>> {
        if len == 0 {
            Ok(Vec::default())
        } else {
            self.check_len_for(len, MMUFlags::READ)?;
            // The total number of bytes to copy must not overflow `usize`,
            // otherwise the allocation would be smaller than `set_len` claims
            // and the following copy would write out of bounds.
            len.checked_mul(core::mem::size_of::<T>())
                .ok_or(Error::InvalidLength)?;
            // `len` is the caller's: `with_capacity` would be `alloc_error`
            // when it does not fit, and that is a kernel panic.
            let mut ret = Vec::<T>::new();
            ret.try_reserve_exact(len).map_err(|_| Error::NoMemory)?;
            // SAFETY: the spare capacity holds `len` elements; the length is
            // set only once every byte of them was copied.
            unsafe {
                self.copy_to_kernel(ret.as_mut_ptr(), len)?;
                ret.set_len(len);
            }
            Ok(ret)
        }
    }

    /// Copy `dst.len()` elements from here into `dst`: the safe
    /// replacement of [`as_slice`](Self::as_slice) for a caller that has a
    /// kernel buffer to fill. Checked as [`read_array`](Self::read_array),
    /// and a range the user unmaps after the check is
    /// [`Error::InvalidPointer`]; `dst` is then partly written.
    pub fn read_into(&self, dst: &mut [T]) -> Result<()> {
        if dst.is_empty() {
            return Ok(());
        }
        self.check_len_for(dst.len(), MMUFlags::READ)?;
        // SAFETY: `dst` is ours and holds `dst.len()` `T`s.
        unsafe { self.copy_to_kernel(dst.as_mut_ptr(), dst.len()) }
    }
}

impl<P: Read> UserPtr<u8, P> {
    // 构造一个从指针指向开始，长度为 `len` 的字符切片。
    /// Forms an utf-8 string slice from a user pointer and a `len`.
    ///
    /// # Safety
    /// As [`as_slice`](UserPtr::as_slice). Use
    /// [`read_string`](Self::read_string), which copies.
    pub unsafe fn as_str(&self, len: usize) -> Result<&'static str> {
        // SAFETY: the caller's.
        core::str::from_utf8(unsafe { self.as_slice(len)? }).map_err(|_| Error::InvalidUtf8)
    }

    /// The `len` bytes from here, copied, as a UTF-8 [`String`]:
    /// [`Error::InvalidUtf8`] when they are not.
    pub fn read_string(&self, len: usize) -> Result<String> {
        String::from_utf8(self.read_array(len)?).map_err(|_| Error::InvalidUtf8)
    }

    // 从一个 C 风格的零结尾字符串构造一个字符切片。
    /// Forms a zero-terminated string slice from a user pointer to a c style string.
    ///
    /// The scan for the terminating `'\0'` is bounded by [`MAX_C_STR_LEN`] so a
    /// malicious or buggy user pointer that is not null-terminated cannot make
    /// the kernel walk an unbounded amount of memory (and the previous
    /// `unwrap()` could panic the kernel).
    ///
    /// The scan does not know how far it goes, so it checks each page as it
    /// reaches it. Checking only the first byte, it walked off the end of a
    /// mapping into whatever came next, and a name that ran into a hole (or a
    /// `PROT_NONE` page) without its `'\0'` was a kernel page fault: an
    /// `open` of it took the machine. Linux's `strncpy_from_user` answers
    /// `EFAULT` there.
    ///
    /// This is for strings that are text (an xattr name, a filesystem type,
    /// a message queue name): bytes that are not UTF-8 are
    /// [`Error::InvalidUtf8`]. A pathname is not text but bytes, and is read
    /// with [`as_c_path`](Self::as_c_path).
    ///
    /// The string is copied (see [`as_c_bytes`](Self::as_c_bytes)): what
    /// comes back is the kernel's, and the user changing or unmapping the
    /// memory afterwards changes nothing in it.
    pub fn as_c_str(&self) -> Result<String> {
        let bytes = self.as_c_bytes()?;
        String::from_utf8(bytes).map_err(|_| Error::InvalidUtf8)
    }

    /// The bytes of a zero-terminated string, without the NUL, scanned as
    /// [`as_c_str`](Self::as_c_str) describes, **copied** into the kernel:
    /// Linux's `strncpy_from_user`.
    ///
    /// The scan used to dereference each byte in place and then hand back a
    /// `'static` slice of the user's memory, which the user could unmap or
    /// rewrite under the kernel after the check (a `'static` reference that
    /// dangles, and a name that changes between the lookup and its use).
    /// Now it copies in pieces that never cross a page, through the
    /// fault-tolerant copy, so a page unmapped mid-scan is
    /// [`Error::InvalidPointer`] and the bytes returned are the ones looked
    /// at.
    pub fn as_c_bytes(&self) -> Result<Vec<u8>> {
        /// Bytes copied per step. Small, because most strings are paths of
        /// a few dozen bytes and the copy of what follows the NUL is waste.
        const CHUNK: usize = 128;
        let base = self.0 as usize;
        let mut out: Vec<u8> = Vec::new();
        let mut buf = [0u8; CHUNK];
        let mut off = 0usize;
        while off < MAX_C_STR_LEN {
            let at: UserPtr<u8, P> = UserPtr::from(base.wrapping_add(off));
            if at.starts_a_page(off) {
                at.check_len_for(1, MMUFlags::READ)?;
            }
            let addr = at.0 as usize;
            let to_page_end = PAGE_SIZE - (addr % PAGE_SIZE);
            let n = CHUNK.min(to_page_end).min(MAX_C_STR_LEN - off);
            // SAFETY: `buf` holds `CHUNK >= n` bytes. The page was checked
            // when the scan reached it; the copy is fault-tolerant anyway.
            unsafe { at.copy_to_kernel(buf.as_mut_ptr(), n)? };
            let piece = &buf[..n];
            let nul = piece.iter().position(|&b| b == 0);
            let take = nul.unwrap_or(n);
            out.try_reserve(take).map_err(|_| Error::NoMemory)?;
            out.extend_from_slice(&piece[..take]);
            if nul.is_some() {
                return Ok(out);
            }
            off += n;
        }
        Err(Error::InvalidLength)
    }

    /// A zero-terminated pathname, as the `str` the VFS names files with.
    ///
    /// Linux takes any bytes but NUL in a pathname (`getname()` ->
    /// `strncpy_from_user`); one that is not UTF-8 is carried with the
    /// escapes of [`user_path`](crate::user_path), which give its bytes back
    /// where it leaves the kernel. A valid name is borrowed as it is, so
    /// nothing changes for it. This used to be `as_c_str`, and every name
    /// that was not UTF-8 was `EINVAL`: `tar` could not make the Latin-1 file
    /// of an old archive, and nobody could `rm` one that was already there.
    ///
    /// Copied, as [`as_c_bytes`](Self::as_c_bytes): always
    /// [`Cow::Owned`].
    pub fn as_c_path(&self) -> Result<Cow<'static, str>> {
        let bytes = self.as_c_bytes()?;
        // `bytes_to_path` borrows a name it leaves as it is: then the copy
        // already holds it, and is handed over rather than copied again.
        let escaped = match crate::user_path::bytes_to_path(&bytes) {
            Cow::Owned(s) => Some(s),
            Cow::Borrowed(_) => None,
        };
        Ok(Cow::Owned(match escaped {
            Some(s) => s,
            // Borrowed means valid UTF-8 kept byte for byte.
            None => String::from_utf8(bytes)
                .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()),
        }))
    }
}

/// Upper bound for the length of a C string read from user space.
const MAX_C_STR_LEN: usize = 4 * 1024 * 1024;

/// Upper bound for the number of entries in a user-supplied pointer array
/// (e.g. `argv`/`envp`), to bound kernel work and allocations.
const MAX_C_STR_ARRAY_LEN: usize = 1 << 20;

/// What an `argv`/`envp` walk may still copy, in the bytes Linux counts
/// against `ARG_MAX`: each string with its NUL, and one pointer for it.
///
/// The walk is where the kernel allocates for the strings, so it is where the
/// limits have to be: checking them once both arrays were copied, as
/// `execve` did, let an `argv` of a thousand pointers to one 4 MiB string ask
/// the heap for 4 GiB before anything said `E2BIG`, and the heap's answer to
/// that is a kernel panic. Linux counts as it copies (`copy_strings`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArgBudget {
    /// The longest one string may be, its NUL included (`MAX_ARG_STRLEN`).
    pub max_str: usize,
    /// What the strings and their pointers may still take.
    pub left: usize,
}

impl ArgBudget {
    /// No limit but the walk's own ([`MAX_C_STR_LEN`] a string).
    pub const UNLIMITED: Self = Self {
        max_str: usize::MAX,
        left: usize::MAX,
    };

    /// Takes one string of `len` bytes (its NUL not counted) and its
    /// `pointer`-byte entry, or says `E2BIG`.
    fn take(&mut self, len: usize, pointer: usize) -> Result<()> {
        let with_nul = len.checked_add(1).ok_or(Error::TooBig)?;
        if with_nul > self.max_str {
            return Err(Error::TooBig);
        }
        let cost = with_nul.checked_add(pointer).ok_or(Error::TooBig)?;
        self.left = self.left.checked_sub(cost).ok_or(Error::TooBig)?;
        Ok(())
    }
}

/// One string of an `argv`/`envp` copied fallibly, after the budget took it.
///
/// The string is bytes, as Linux's `copy_strings` takes it: one that is not
/// UTF-8 is carried with the escapes of [`user_path`](crate::user_path) and
/// written back onto the new program's stack as the bytes it was (the
/// loader's `push_str`). The budget counts the bytes, not the escapes.
/// Asking for UTF-8 here made `execve` of `find -exec rm {}` over a Latin-1
/// name `EINVAL`.
fn copy_arg(
    bytes: &[u8],
    pointer: usize,
    budget: &mut ArgBudget,
    out: &mut Vec<String>,
) -> Result<()> {
    budget.take(bytes.len(), pointer)?;
    let s = crate::user_path::bytes_to_path(bytes);
    out.try_reserve(1).map_err(|_| Error::NoMemory)?;
    let mut owned = String::new();
    owned
        .try_reserve_exact(s.len())
        .map_err(|_| Error::NoMemory)?;
    owned.push_str(&s);
    out.push(owned);
    Ok(())
}

impl<P: 'static + Read> UserPtr<UserPtr<u8, P>, P> {
    // 拷贝一组 C 风格的零结尾字符串到 `String`，
    // 并收集到一个 `Vec` 中。
    /// Copies a group of zero-terminated string into [`String`]s,
    /// and collect them into a [`Vec`].
    ///
    /// Each page of the array is checked as the walk reaches it, as in
    /// [`as_c_str`](UserPtr::as_c_str): an `argv` with no `NULL` before the
    /// end of its mapping used to be read on past it.
    pub fn read_cstring_array(&self) -> Result<Vec<String>> {
        let mut budget = ArgBudget::UNLIMITED;
        self.read_cstring_array_within(&mut budget)
    }

    /// [`read_cstring_array`](Self::read_cstring_array) that takes what it
    /// copies out of `budget`, and stops with [`Error::TooBig`] where it runs
    /// out -- before allocating for the string that would not fit.
    pub fn read_cstring_array_within(&self, budget: &mut ArgBudget) -> Result<Vec<String>> {
        let mut result = Vec::new();
        for i in 0..MAX_C_STR_ARRAY_LEN {
            let at = self.add(i);
            if at.starts_a_page(i) {
                at.check_len_for(1, MMUFlags::READ)?;
            }
            // Copied: the page was checked as the walk reached it, and a
            // page unmapped since is `EFAULT` from the copy.
            let sptr = at.copy_one()?;
            if sptr.is_null() {
                return Ok(result);
            }
            copy_arg(
                &sptr.as_c_bytes()?,
                core::mem::size_of::<usize>(),
                budget,
                &mut result,
            )?;
        }
        Err(Error::InvalidLength)
    }

    /// [`read_cstring_array`](Self::read_cstring_array) for a 32-bit
    /// process, whose `argv` and `envp` are arrays of **4-byte** pointers.
    ///
    /// Reading one of those at the native width does not fail --- the same
    /// thing that makes the narrow `iovec` dangerous (see
    /// [`read_iovecs32`](UserPtr::read_iovecs32)) --- it pairs the halves
    /// wrongly: entry 0 comes out as `argv[0]` with `argv[1]` in its high
    /// half, which is an address nothing in the array named, and the `NULL`
    /// that ends a two-entry array is read as part of entry 1 rather than as
    /// the terminator. What `execve` then builds for the new program is
    /// whatever `as_c_str` finds at an address the caller never wrote.
    ///
    /// Each pointer is zero-extended, like `compat_ptr`: a 32-bit address is
    /// an address in the low 4 GiB and never a negative offset from the top
    /// of the address space.
    ///
    /// The array is walked one entry at a time rather than read whole,
    /// because its length is the position of the `NULL` and the walk must
    /// not read past it: an `argv` with no terminator before the end of its
    /// mapping is `EFAULT`, not a walk into whatever comes next. That is
    /// what the per-page check does, exactly as in the native version.
    pub fn read_cstring_array32(&self) -> Result<Vec<String>> {
        let mut budget = ArgBudget::UNLIMITED;
        self.read_cstring_array32_within(&mut budget)
    }

    /// [`read_cstring_array32`](Self::read_cstring_array32) against
    /// `budget`, each entry costing the 4 bytes of a 32-bit pointer.
    pub fn read_cstring_array32_within(&self, budget: &mut ArgBudget) -> Result<Vec<String>> {
        let mut result = Vec::new();
        let base: UserPtr<u32, P> = UserPtr::from(self.0 as usize);
        for i in 0..MAX_C_STR_ARRAY_LEN {
            let at = base.add(i);
            if at.starts_a_page(i) {
                at.check_len_for(1, MMUFlags::READ)?;
            }
            let sptr = at.copy_one()?;
            if sptr == 0 {
                return Ok(result);
            }
            let string: UserPtr<u8, P> = UserPtr::from(sptr as usize);
            copy_arg(&string.as_c_bytes()?, 4, budget, &mut result)?;
        }
        Err(Error::InvalidLength)
    }
}

impl<T, P: Write> UserPtr<T, P> {
    // 用指定的值覆盖指针位置。
    // 旧的值直接被覆盖，不会调用释放逻辑。
    /// Overwrites a memory location with the given `value`
    /// **without** reading or dropping the old value.
    ///
    /// A copy through [`uaccess`](crate::uaccess), as [`read`](UserPtr::read):
    /// a page the user unmaps or write-protects after the check is
    /// [`Error::InvalidPointer`].
    pub fn write(&mut self, value: T) -> Result<()> {
        self.check_len_for(1, MMUFlags::WRITE)?;
        self.copy_one_out(value)
    }

    /// `value`'s bytes copied here, unchecked; the value is moved into user
    /// memory, so it is not dropped here (as `pointer::write`).
    #[inline]
    fn copy_one_out(&mut self, value: T) -> Result<()> {
        let value = core::mem::ManuallyDrop::new(value);
        // SAFETY: `value` is one live `T` on our stack.
        unsafe {
            copy_out(
                self.0 as usize,
                &*value as *const T as *const u8,
                core::mem::size_of::<T>(),
            )
        }
    }

    /// [`write`](Self::write) with **no** alignment requirement, which is
    /// what `copy_to_user` has. The counterpart of
    /// [`read_unaligned`](UserPtr::read_unaligned); see it for why.
    pub fn write_unaligned(&mut self, value: T) -> Result<()> {
        self.check_len_for_unaligned(1, MMUFlags::WRITE)?;
        self.copy_one_out(value)
    }

    /// The checks [`write`](Self::write) makes before its store, without the
    /// store: whether one value could be written here now.
    ///
    /// For a word the caller must only find written once something exists
    /// that is not cheap to take back, asked before making it: `clone`'s
    /// pidfd word names a process that does not exist yet, and a word that
    /// cannot be written must make no process at all.
    pub fn check_writable(&self) -> Result<()> {
        self.check_len_for(1, MMUFlags::WRITE)
    }

    /// The `len` elements from here, to write into, checked once as a
    /// run: the counterpart of [`as_slice`](UserPtr::as_slice), for a
    /// caller that writes many small pieces into one region and would
    /// otherwise pay [`write_array`](Self::write_array)'s check for each.
    ///
    /// # Safety
    /// As [`as_slice`](UserPtr::as_slice), and worse: a store through the
    /// slice after the user unmapped or write-protected the page is a
    /// kernel page fault, and one after the user remapped it lands in the
    /// new mapping. Write into a kernel buffer and
    /// [`write_array`](Self::write_array) it instead.
    pub unsafe fn as_mut_slice(&mut self, len: usize) -> Result<&'static mut [T]> {
        if len == 0 {
            Ok(&mut [])
        } else {
            self.check_len_for(len, MMUFlags::WRITE)?;
            Ok(unsafe { core::slice::from_raw_parts_mut(self.0, len) })
        }
    }

    // 类似于写，
    // 但指针为空时返回 `Ok(())`。
    /// Same as [`write`](Self::write),
    /// but does nothing and returns [`Ok`] when pointer is null.
    pub fn write_if_not_null(&mut self, value: T) -> Result<()> {
        if !self.0.is_null() {
            self.write(value)
        } else {
            Ok(())
        }
    }

    /// [`write_if_not_null`](Self::write_if_not_null) with **no** alignment
    /// requirement: the pair of
    /// [`write_unaligned`](UserPtr::write_unaligned) for an out-parameter
    /// that a caller is allowed to leave out.
    ///
    /// Every structure a 32-bit process passes is reachable at any offset ---
    /// Linux's `put_user` asks `access_ok` and nothing about alignment, and a
    /// `struct sigaction` one byte off a word boundary is accepted there and
    /// was `EFAULT` here. Measured on a Linux host, for all three of the
    /// narrow signal structures: see `linux_syscall::compat32::signal`.
    pub fn write_if_not_null_unaligned(&mut self, value: T) -> Result<()> {
        if !self.0.is_null() {
            self.write_unaligned(value)
        } else {
            Ok(())
        }
    }

    // 写入 `values.len() * size_of<T>` 字节到指针位置。
    // 写入的区间与目标区间不可重叠。
    /// Copies `values.len() * size_of<T>` bytes from `values` to `self`.
    /// The source and destination may not overlap.
    pub fn write_array(&mut self, values: &[T]) -> Result<()> {
        if !values.is_empty() {
            self.check_len_for(values.len(), MMUFlags::WRITE)?;
            // SAFETY: `values` is ours.
            unsafe {
                copy_out(
                    self.0 as usize,
                    values.as_ptr() as *const u8,
                    core::mem::size_of_val(values),
                )?
            };
        }
        Ok(())
    }
}

impl<P: Write> UserPtr<u8, P> {
    // 拷贝指定字符串到目标位置并写入一个 `\0` 来模拟 C 风格零结尾字符串。
    /// Copies `s` to `self`, then write a `'\0'` for c style string.
    pub fn write_cstring(&mut self, s: &str) -> Result<()> {
        let bytes = s.as_bytes();
        // +1: the NUL below is written past the array, so it must be bounded too.
        let with_nul = bytes.len().checked_add(1).ok_or(Error::InvalidLength)?;
        self.check_len_for(with_nul, MMUFlags::WRITE)?;
        // SAFETY: both sources are ours.
        unsafe {
            copy_out(self.0 as usize, bytes.as_ptr(), bytes.len())?;
            copy_out(self.0 as usize + bytes.len(), [0u8].as_ptr(), 1)
        }
    }
}

#[repr(C)]
pub struct IoVec<P: Policy> {
    /// Starting address
    ptr: UserPtr<u8, P>,
    /// Number of bytes to transfer
    len: usize,
}

impl<P: Policy> core::fmt::Debug for IoVec<P> {
    fn fmt(&self, f: &mut Formatter) -> core::fmt::Result {
        write!(f, "IoVec ptr:{:?} len :{:?}", self.ptr.0, self.len)
    }
}
pub type IoVecIn = IoVec<In>;
pub type IoVecOut = IoVec<Out>;
pub type IoVecsOut = IoVecs<Out>;

/// A valid IoVecs request from user
pub struct IoVecs<P: 'static + Policy> {
    vec: IoVecList<P>,
}

/// How many entries a list holds without the heap: a message header and its
/// payload, or the three buffers of an X client's flush. `readv`, `writev`,
/// `sendmsg` and `recvmsg` asked the heap for 16 bytes on every call.
const FEW_IOVECS: usize = 4;

enum IoVecList<P: 'static + Policy> {
    Few([IoVec<P>; FEW_IOVECS], usize),
    Many(Vec<IoVec<P>>),
}

impl<P: Policy> IoVecList<P> {
    fn empty() -> Self {
        let none = || IoVec {
            ptr: UserPtr::from(0),
            len: 0,
        };
        Self::Few(core::array::from_fn(|_| none()), 0)
    }
}

impl<P: Policy> Deref for IoVecList<P> {
    type Target = [IoVec<P>];

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Few(list, n) => &list[..*n],
            Self::Many(list) => list,
        }
    }
}

impl<P: Policy> DerefMut for IoVecList<P> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        match self {
            Self::Few(list, n) => &mut list[..*n],
            Self::Many(list) => list,
        }
    }
}

impl<P: Policy> Debug for IoVecs<P> {
    fn fmt(&self, f: &mut Formatter) -> core::fmt::Result {
        write!(f, "IoVec len :{:?}", self.vec.len())
    }
}

// `IoVecs::<Out>::new` used to live here: a constructor that did
// `read_iovecs(count).unwrap()`. Every one of `read_iovecs`'s errors comes
// from userspace -- a null pointer, more than `IOV_MAX` entries, lengths that
// sum past `usize` -- so that `unwrap` was a kernel panic reachable from any
// `readv`-shaped syscall that happened to use it. Nothing did, which is why it
// never fired. It is removed rather than fixed: `read_iovecs` is the same call
// with the error kept, and an infallible-looking constructor over fallible
// user input is a trap for whoever reaches for it next.
/// `sizeof(struct iovec)` for a 32-bit process: a 4-byte pointer and a 4-byte
/// `size_t`, where the native one is two 8-byte words.
pub const IOVEC32_SIZE: usize = 8;

impl<P: Policy> UserInPtr<IoVec<P>> {
    pub fn read_iovecs(&self, count: usize) -> Result<IoVecs<P>> {
        if self.0.is_null() {
            return Err(Error::InvalidPointer);
        }
        let vec = Self::checked_count(count).and_then(|()| self.read_list(count))?;
        Self::validate(vec)
    }

    /// The `count` entries from here, as the program wrote them.
    fn read_list(&self, count: usize) -> Result<IoVecList<P>> {
        if count > FEW_IOVECS {
            return self.read_array(count).map(IoVecList::Many);
        }
        let mut few = IoVecList::empty();
        if let IoVecList::Few(list, n) = &mut few {
            self.read_into(&mut list[..count])?;
            *n = count;
        }
        Ok(few)
    }

    /// The same list as a 32-bit process passes it: `struct iovec` entries of
    /// **eight** bytes, a 4-byte `iov_base` and a 4-byte `iov_len`, widened
    /// here.
    ///
    /// Reading them as native sixteen-byte entries does not fail, which is
    /// the danger: it pairs the halves wrongly. The first buffer's address
    /// comes out as entry 0's base with entry 0's **length** in its high
    /// half, and its length as entry 1's base with entry 1's length in its
    /// high half --- an address nothing in the list named, and a length of
    /// hundreds of gigabytes.
    ///
    /// Each half is zero-extended rather than sign-extended: a length is
    /// unsigned, and a 32-bit address is an address in the low 4 GiB, never a
    /// negative offset from the top of the address space. This is Linux's
    /// `compat_import_iovec` / `compat_ptr`.
    ///
    /// A length above `i32::MAX` is `EINVAL`, even though the wire field is
    /// unsigned. Linux's `copy_compat_iovec_from_user` reads each one into a
    /// *signed* `compat_ssize_t` and refuses it if it came out negative, so
    /// the field's range and the ABI's range are not the same thing.
    /// **Measured** on this container's Linux with an i386 `writev`:
    ///
    /// | `iov_len` | i386 `writev(2)` says |
    /// |---|---|
    /// | `0x7fffffff` | accepted (a short write of what was mapped) |
    /// | `0x80000000` | **`EINVAL`**, nothing transferred |
    /// | `0xffffffff` | **`EINVAL`**, nothing transferred |
    ///
    /// Widening it as a plain number instead lets the request through, and
    /// then the transfer happens: a program that passes `(size_t)-1` by
    /// mistake gets bytes moved where Linux would have told it no.
    pub fn read_iovecs32(&self, count: usize) -> Result<IoVecs<P>> {
        if self.0.is_null() {
            return Err(Error::InvalidPointer);
        }
        Self::checked_count(count)?;
        let raw: UserInPtr<u8> = UserInPtr::from(self.0 as usize);
        let bytes = raw.read_array(count * IOVEC32_SIZE)?;
        let mut vec = Vec::with_capacity(count);
        // `as_chunks`, not `chunks_exact`: the length is `count *
        // IOVEC32_SIZE` exactly, so there is no remainder, and clippy asks
        // for the form that says the chunk size is a constant.
        let (entries, _) = bytes.as_chunks::<IOVEC32_SIZE>();
        for entry in entries {
            let base = u32::from_le_bytes([entry[0], entry[1], entry[2], entry[3]]);
            let len = u32::from_le_bytes([entry[4], entry[5], entry[6], entry[7]]);
            // `compat_ssize_t`, not `size_t`: see the table above.
            if len > i32::MAX as u32 {
                return Err(Error::InvalidLength);
            }
            vec.push(IoVec {
                ptr: UserPtr::from(base as usize),
                len: len as usize,
            });
        }
        Self::validate(IoVecList::Many(vec))
    }

    /// Linux caps the number of iovecs at `IOV_MAX` (1024); reject anything
    /// larger so a huge `count` cannot trigger an unbounded allocation.
    fn checked_count(count: usize) -> Result<()> {
        if count > 1024 {
            return Err(Error::InvalidLength);
        }
        Ok(())
    }

    /// The sum of the lengths must not overflow. Shared by both widths, so
    /// the 32-bit path cannot be the one that forgets.
    fn validate(vec: IoVecList<P>) -> Result<IoVecs<P>> {
        let mut total_count = 0usize;
        for io_vec in vec.iter() {
            let (result, overflow) = total_count.overflowing_add(io_vec.len());
            if overflow {
                return Err(Error::InvalidLength);
            }
            total_count = result;
        }
        Ok(IoVecs { vec })
    }
}

/// Linux's `MAX_RW_COUNT`: the most one `read`/`write`-shaped call moves.
pub const MAX_RW_COUNT: usize = 0x7fff_f000;

impl<P: Policy> UserInPtr<IoVec<P>> {
    /// [`read_iovecs`](Self::read_iovecs) with Linux's rules, for `readv`,
    /// `writev`, `sendmsg` and the rest (`iovec_from_user` /
    /// `import_iovec`), which differ from Zircon's `zx_stream_*v`:
    ///
    /// - the count is checked first: more than `IOV_MAX` is `EINVAL` even
    ///   for a null array;
    /// - an empty list is never read, so `readv(fd, NULL, 0)` is 0, not
    ///   `EFAULT`;
    /// - a length negative as a `ssize_t` is `EINVAL`;
    /// - a total past `MAX_RW_COUNT` is not refused: the entries past it are
    ///   shortened (`iov_len` rewritten) so the sum is `MAX_RW_COUNT`.
    pub fn read_iovecs_linux(&self, count: usize) -> Result<IoVecs<P>> {
        Self::checked_count(count)?;
        if count == 0 {
            return Ok(IoVecs {
                vec: IoVecList::empty(),
            });
        }
        if self.0.is_null() {
            return Err(Error::InvalidPointer);
        }
        Self::linux_limits(self.read_list(count)?)
    }

    /// [`read_iovecs_linux`](Self::read_iovecs_linux) for a 32-bit process
    /// (`compat_import_iovec`).
    pub fn read_iovecs32_linux(&self, count: usize) -> Result<IoVecs<P>> {
        Self::checked_count(count)?;
        if count == 0 {
            return Ok(IoVecs {
                vec: IoVecList::empty(),
            });
        }
        Self::linux_limits(self.read_iovecs32(count)?.vec)
    }

    fn linux_limits(mut vec: IoVecList<P>) -> Result<IoVecs<P>> {
        if vec.iter().any(|v| v.len > isize::MAX as usize) {
            return Err(Error::InvalidLength);
        }
        let mut total = 0usize;
        for io_vec in vec.iter_mut() {
            io_vec.len = io_vec.len.min(MAX_RW_COUNT - total);
            total += io_vec.len;
        }
        Ok(IoVecs { vec })
    }
}

impl<P: Policy> IoVecs<P> {
    /// One buffer the kernel picked, `len` bytes at `addr` of the current
    /// address space (an io_uring provided buffer).
    pub fn single(addr: usize, len: usize) -> Self {
        Self::parts(&[(addr, len)])
    }

    /// Buffers the kernel picked, in order (an io_uring bundle).
    pub fn parts(parts: &[(usize, usize)]) -> Self {
        let vec = parts
            .iter()
            .map(|&(addr, len)| IoVec {
                ptr: addr.into(),
                len,
            })
            .collect();
        Self {
            vec: IoVecList::Many(vec),
        }
    }

    pub fn total_len(&self) -> usize {
        self.vec.iter().map(|vec| vec.len).sum()
    }

    /// The length of each element, in order.
    pub fn lens(&self) -> impl Iterator<Item = usize> + '_ {
        self.vec.iter().map(|vec| vec.len)
    }
}

impl<P: Read> IoVecs<P> {
    /// The whole gathered stream, copied into one kernel buffer, asked for
    /// fallibly (its size is the caller's).
    pub fn read_to_vec(&self) -> Result<Vec<u8>> {
        let total = self.total_len();
        let mut buf = Vec::new();
        buf.try_reserve_exact(total).map_err(|_| Error::NoMemory)?;
        buf.resize(total, 0);
        let mut at = 0;
        for vec in self.vec.iter() {
            vec.ptr.read_into(&mut buf[at..at + vec.len])?;
            at += vec.len;
        }
        Ok(buf)
    }

    /// Copy up to `buf.len()` bytes of the gathered iovec byte-stream into
    /// `buf`, starting at stream offset `offset`. Returns the number of bytes
    /// copied — 0 only at end-of-stream. Zero-length iovecs are legal and
    /// contribute nothing (POSIX).
    ///
    /// This is what lets `writev` process an arbitrarily large gather list
    /// through a bounded kernel buffer, the way Linux iterates the iov array
    /// with a bounded copy per step, instead of `read_to_vec`'s
    /// caller-controlled single allocation of the full total.
    pub fn read_bytes_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize> {
        let mut skip = offset;
        let mut copied = 0usize;
        for vec in self.vec.iter() {
            if copied == buf.len() {
                break;
            }
            if skip >= vec.len {
                skip -= vec.len;
                continue;
            }
            let n = (vec.len - skip).min(buf.len() - copied);
            vec.ptr.add(skip).read_into(&mut buf[copied..copied + n])?;
            copied += n;
            skip = 0;
        }
        Ok(copied)
    }
}

impl<P: Write> IoVecs<P> {
    /// Scatter `buf` into the iovec byte-stream from stream offset
    /// `offset` on: the twin of [`read_bytes_at`](IoVecs::read_bytes_at),
    /// so a scatter read fills an iovec list of any size through a bounded
    /// kernel buffer. Returns the number of bytes placed.
    pub fn write_from_buf_at(&mut self, offset: usize, buf: &[u8]) -> Result<usize> {
        let (placed, r) = self.write_from_buf_at_partial(offset, buf);
        r.map(|_| placed)
    }

    /// [`Self::write_from_buf_at`] that also says how many bytes went to
    /// the segments before the one that faulted: `readv(2)` returns those.
    pub fn write_from_buf_at_partial(&mut self, offset: usize, buf: &[u8]) -> (usize, Result<()>) {
        let mut skip = offset;
        let mut placed = 0usize;
        for vec in self.vec.iter_mut() {
            if placed == buf.len() {
                break;
            }
            if skip >= vec.len {
                skip -= vec.len;
                continue;
            }
            let n = (vec.len - skip).min(buf.len() - placed);
            if let Err(e) = vec.ptr.add(skip).write_array(&buf[placed..placed + n]) {
                return (placed, Err(e));
            }
            placed += n;
            skip = 0;
        }
        (placed, Ok(()))
    }

    pub fn write_from_buf(&mut self, mut buf: &[u8]) -> Result<usize> {
        let buf_len = buf.len();
        for vec in self.vec.iter_mut() {
            let copy_len = vec.len.min(buf.len());
            if copy_len == 0 {
                continue;
            }
            vec.ptr.write_array(&buf[..copy_len])?;
            buf = &buf[copy_len..];
        }
        Ok(buf_len - buf.len())
    }
}

impl<P: Policy> Deref for IoVecs<P> {
    type Target = [IoVec<P>];

    fn deref(&self) -> &Self::Target {
        &self.vec
    }
}

impl<P: Write> DerefMut for IoVecs<P> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.vec
    }
}

impl<P: Policy> IoVec<P> {
    pub fn addr(&self) -> VirtAddr {
        self.ptr.as_addr()
    }

    pub fn is_null(&self) -> bool {
        self.ptr.is_null()
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn check(&self) -> Result<()> {
        self.ptr.check()
    }

    /// The buffer as a slice of user memory, **unchecked**.
    ///
    /// # Safety
    /// Nothing checks that the range is mapped or in the user half, and
    /// nothing keeps it so; see [`UserPtr::as_slice`]. Copy with
    /// [`IoVecs::read_bytes_at`] / [`IoVecs::write_from_buf`] instead.
    pub unsafe fn as_slice(&self) -> Result<&[u8]> {
        if self.len == 0 {
            Ok(&[])
        } else if !self.ptr.is_null() {
            Ok(unsafe { core::slice::from_raw_parts(self.ptr.0, self.len) })
        } else {
            Err(Error::InvalidVectorAddress)
        }
    }

    /// [`as_slice`](Self::as_slice) for writing.
    ///
    /// # Safety
    /// As [`as_slice`](Self::as_slice).
    pub unsafe fn as_mut_slice(&mut self) -> Result<&mut [u8]> {
        if self.len == 0 {
            Ok(&mut [])
        } else if !self.ptr.is_null() {
            Ok(unsafe { core::slice::from_raw_parts_mut(self.ptr.0, self.len) })
        } else {
            Err(Error::InvalidVectorAddress)
        }
    }
}

/// Read the 32-bit word at `vaddr` out of the *current* address space without
/// letting a missing page take the kernel down with it.
///
/// This exists because of a crash that is not a race the kernel can close by
/// being careful. Measured in a libos build in this container, from
/// `FutexTest.WaitExitRace` of the Zircon core tests (reproducible on every
/// run):
///
/// ```text
/// Thread 5 received signal SIGSEGV
/// zircon_object::signal::futex::...::poll at signal/futex.rs:288
/// 288   let value = futex.value.load(Ordering::SeqCst);
/// si_addr = 0x14d0271000   <- the futex word itself
/// ```
///
/// Nobody unmapped that page. A `munmap` breakpoint conditioned on the
/// address named the real caller: the GUEST issuing
/// `zx_vmo_op_range(ZX_VMO_OP_DECOMMIT)` on the futex page while a waiter
/// sleeps on it, which `VMObjectPaged::unmap_released` turns into a host
/// `munmap`. On real hardware that is legal and harmless -- decommit releases
/// the contents and the next access faults the page back in as zeroes -- but a
/// libos guest has no page-fault path, so the page is simply absent from the
/// host process and the kernel's own load dies on it. `libos::fault_bridge`
/// cannot save it either: it deliberately bridges faults from GUEST code only
/// and hands a kernel fault straight back to the host.
///
/// Pre-committing the page before the read does not fix it: that test
/// decommits concurrently, on purpose, so the window is open however early the
/// read happens. The read itself has to be able to fail.
///
/// `None` means "the host has no page here". A caller looking at memory that
/// is still mapped in the guest's VMAR should read that as the zeroes decommit
/// promises, which is what the futex does.
#[cfg(feature = "libos")]
pub fn try_read_u32(vaddr: VirtAddr) -> Option<u32> {
    use nix::libc;
    let mut out: u32 = 0;
    let local = libc::iovec {
        iov_base: (&mut out) as *mut u32 as *mut libc::c_void,
        iov_len: core::mem::size_of::<u32>(),
    };
    let remote = libc::iovec {
        iov_base: vaddr as *mut libc::c_void,
        iov_len: core::mem::size_of::<u32>(),
    };
    // SAFETY: both iovecs describe four bytes. `local` is this frame's own
    // slot. `remote` is never dereferenced here: the host kernel reads it on
    // our behalf and answers EFAULT -- a short count -- instead of raising a
    // signal, which is the whole point of going through a syscall. Reading
    // one's own process needs no privilege: `__ptrace_may_access` lets a task
    // through unconditionally when it is the target.
    let read = unsafe { libc::process_vm_readv(libc::getpid(), &local, 1, &remote, 1, 0) };
    (read == core::mem::size_of::<u32>() as isize).then_some(out)
}

/// Read the 32-bit word at `vaddr` out of the current address space.
///
/// On hardware the page-fault path is real, so this is the plain atomic load
/// it has always been and the answer is always `Some`. The fallible shape is
/// there for the libos build above, where it is not.
///
/// # Safety
///
/// `vaddr` must be a 4-byte-aligned address the caller has already validated
/// as readable in the current address space.
///
/// On bare metal this is [`uaccess::read_u32`](crate::uaccess::read_u32):
/// a user-half word read through the exception table, so a page that is gone
/// is `None` here too. It used to be a plain load of whatever `vaddr` named,
/// from a safe function (MK-04).
#[cfg(not(feature = "libos"))]
pub fn try_read_u32(vaddr: VirtAddr) -> Option<u32> {
    crate::uaccess::read_u32(vaddr).ok()
}

#[cfg(all(test, feature = "libos"))]
mod try_read_u32_tests {
    use super::try_read_u32;

    /// The fallible read is only useful if it still reads. A probe that
    /// answered `None` for everything -- a denied `process_vm_readv`, say --
    /// would look exactly like a decommitted page to every caller, and the
    /// futex would then see zeroes where the guest had written a value.
    #[test]
    fn a_word_that_is_there_comes_back() {
        let word: u32 = 0xfeed_face;
        assert_eq!(
            try_read_u32(&word as *const u32 as usize),
            Some(0xfeed_face)
        );
    }

    /// And the case it exists for: a page the host does not have. Mapped and
    /// then taken away, so the address is a plausible one rather than a
    /// never-valid constant.
    ///
    /// Taken away with `PROT_NONE`, not `munmap`: the suite runs its tests
    /// on parallel threads, and an unmapped page is one any of them can get
    /// back from the host's next `mmap`, after which the probe read a fresh
    /// zero where it should have failed (seen here, 1 in ~1230 host tests).
    /// A mapping with no permissions stays this test's own and still answers
    /// `EFAULT`, which is what a decommitted guest page looks like too.
    #[test]
    fn a_page_the_host_no_longer_has_answers_none() {
        use nix::libc;
        let len = 4096;
        // SAFETY: an anonymous private mapping of our own, read nowhere else.
        let page = unsafe {
            libc::mmap(
                core::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        assert_ne!(page, libc::MAP_FAILED, "could not get a page to take away");
        let addr = page as usize;
        assert_eq!(try_read_u32(addr), Some(0), "a fresh page reads as zero");
        // SAFETY: the mapping this very test made, with nothing left in it.
        assert_eq!(unsafe { libc::mprotect(page, len, libc::PROT_NONE) }, 0);
        assert_eq!(try_read_u32(addr), None);
        // SAFETY: still ours, and nothing reads it after this.
        assert_eq!(unsafe { libc::munmap(page, len) }, 0);
    }
}

#[cfg(test)]
mod tests {
    //! Host tests for the user-pointer copy primitives.
    //!
    //! Every syscall that moves bytes between the kernel and a process goes
    //! through this module, so a regression here is either an arbitrary
    //! kernel-memory read/write reachable from userspace (the bound checks) or
    //! silent data corruption in `read`/`write`/`readv`/`writev` (the copy
    //! helpers). Both are invisible until something far away misbehaves, which
    //! is exactly what a unit test is for.
    //!
    //! The host's own heap and stack live below `USER_MAX`
    //! (`0x0000_8000_0000_0000`) on x86_64 Linux, so a plain `Vec` is a valid
    //! stand-in for a user buffer and the copies below run for real.

    use super::*;

    /// A list as short as most are is kept in place; a longer one reads the
    /// same from the heap.
    #[test]
    fn a_short_gather_list_stays_off_the_heap() {
        for count in 1..=2 * FEW_IOVECS {
            let list: Vec<IoVec<In>> = (1..=count)
                .map(|i| IoVec {
                    ptr: UserPtr::from(0x1000 * i),
                    len: i,
                })
                .collect();
            let at: UserInPtr<IoVec<In>> = UserInPtr::from(list.as_ptr() as usize);
            for got in [at.read_iovecs(count), at.read_iovecs_linux(count)] {
                let got = got.unwrap();
                assert_eq!(
                    matches!(got.vec, IoVecList::Few(..)),
                    count <= FEW_IOVECS,
                    "{count}"
                );
                assert_eq!(got.total_len(), count * (count + 1) / 2);
                assert!(got
                    .iter()
                    .zip(&list)
                    .all(|(a, b)| a.ptr.0 == b.ptr.0 && a.len == b.len));
            }
        }
    }

    /// `check()` consults `KHANDLER`, which has no default outside `libos`.
    /// `init_once_by` is a `call_once`, so every test may call this -- and
    /// because it is a `call_once`, the whole test binary shares whichever
    /// handler lands first. So there is exactly one, in
    /// [`crate::utils::test_frames`], and it answers frame allocations too.
    fn init_handler() {
        crate::utils::test_frames::install();
    }

    // ---- bounds ---------------------------------------------------------

    /// The bound arithmetic itself. `in_user_half` is a constant `true` under
    /// `libos`, the only configuration `kernel-hal` builds in on the host, so
    /// the bare-metal behaviour is tested through [`range_within`] — the
    /// function `in_user_half` delegates to when the bound applies.
    #[test]
    fn range_within_refuses_to_cross_or_wrap_past_the_limit() {
        // Wholly below the limit.
        assert!(range_within(0x1000, 0x100, USER_MAX));
        // The last byte is in; the first byte above it is out.
        assert!(range_within(USER_MAX - 1, 1, USER_MAX));
        assert!(!range_within(USER_MAX, 1, USER_MAX));
        // A zero-length range exactly at the limit still fits.
        assert!(range_within(USER_MAX, 0, USER_MAX));
        // A range that STARTS below the limit but runs past it is rejected as
        // a whole -- the case that made every syscall out-pointer an
        // arbitrary kernel-memory write.
        assert!(range_within(USER_MAX - 8, 8, USER_MAX));
        assert!(!range_within(USER_MAX - 8, 9, USER_MAX));
        // `addr + bytes` must not be allowed to wrap around back into range.
        assert!(!range_within(usize::MAX, 1, USER_MAX));
        assert!(!range_within(0x1000, usize::MAX, USER_MAX));
        // A kernel-half address, which is what a malicious pointer looks like.
        assert!(!range_within(0xffff_8000_0000_0000, 1, USER_MAX));
    }

    #[test]
    fn user_range_ok_lets_zero_length_through_but_never_a_null_pointer() {
        // A zero-length range is always fine, even from a null pointer: that
        // is what `read(fd, buf, 0)` and an empty ioctl payload pass.
        assert!(user_range_ok(0, 0));
        // A null pointer with bytes to move is not.
        assert!(!user_range_ok(0, 1));
        // An ordinary buffer is.
        let buf = [0u8; 16];
        assert!(user_range_ok(buf.as_ptr() as usize, buf.len()));
        // The bound itself only applies on bare metal; assert it where it does.
        #[cfg(not(feature = "libos"))]
        {
            assert!(!user_range_ok(USER_MAX, 1));
            assert!(!user_range_ok(USER_MAX - 8, 9));
        }
    }

    /// Under `libos` the bound is lifted, so a kernel pointer passes; with
    /// the strict switch on it is refused as on bare metal, on this thread
    /// only, and the host's own buffers still pass. Off again, it passes.
    #[cfg(feature = "libos")]
    #[test]
    fn the_strict_switch_applies_the_user_half_bound_on_this_thread_only() {
        const KERNEL_PTR: usize = 0xffff_8000_0000_0000;
        let buf = [0u8; 16];
        assert!(user_range_ok(KERNEL_PTR, 8), "lifted by default");
        set_strict_user_half(true);
        assert!(!user_range_ok(KERNEL_PTR, 8));
        assert!(!user_range_ok(USER_MAX - 8, 9));
        assert!(user_range_ok(USER_MAX - 8, 8));
        assert!(user_range_ok(buf.as_ptr() as usize, buf.len()));
        assert!(user_range_ok(KERNEL_PTR, 0), "nothing to read: no bound");
        let other = std::thread::spawn(|| user_range_ok(KERNEL_PTR, 8));
        assert!(other.join().unwrap(), "another thread is not strict");
        set_strict_user_half(false);
        assert!(user_range_ok(KERNEL_PTR, 8));
    }

    #[test]
    fn check_rejects_null_and_unaligned_pointers() {
        init_handler();
        assert_eq!(
            UserInPtr::<u64>::from(0).check().err(),
            Some(Error::InvalidPointer)
        );
        // Aligned: fine.
        let v = [0u64; 2];
        let p = UserInPtr::<u64>::from(v.as_ptr() as usize);
        assert_eq!(p.check(), Ok(()));
        // Same buffer off by one byte: `u64` needs 8-byte alignment.
        assert_eq!(
            UserInPtr::<u64>::from(v.as_ptr() as usize + 1)
                .check()
                .err(),
            Some(Error::InvalidPointer)
        );
        // A kernel-half address is refused however well aligned it is.
        #[cfg(not(feature = "libos"))]
        assert_eq!(
            UserInPtr::<u64>::from(0xffff_8000_0000_0000).check().err(),
            Some(Error::InvalidPointer)
        );
    }

    #[test]
    fn check_len_refuses_a_count_whose_byte_size_overflows() {
        init_handler();
        // `count * size_of::<T>()` must not be allowed to wrap: a count that
        // overflows is a length error, never a pass.
        let v = [0u32; 4];
        let p = UserInPtr::<u32>::from(v.as_ptr() as usize);
        assert_eq!(p.check_len(4), Ok(()));
        assert_eq!(p.check_len(usize::MAX).err(), Some(Error::InvalidLength));
        // And an array that runs off the top of the user half is refused.
        #[cfg(not(feature = "libos"))]
        {
            let top = UserInPtr::<u32>::from(USER_MAX - 0x1000);
            assert_eq!(top.check_len(0x400), Ok(()));
            assert_eq!(top.check_len(0x401).err(), Some(Error::InvalidPointer));
        }
    }

    #[test]
    fn from_addr_size_requires_room_for_the_whole_value() {
        // `size` is the buffer userspace offered, in bytes.
        assert!(UserInPtr::<u64>::from_addr_size(0x1000, 8).is_ok());
        assert!(UserInPtr::<u64>::from_addr_size(0x1000, 9).is_ok());
        assert_eq!(
            UserInPtr::<u64>::from_addr_size(0x1000, 7).err(),
            Some(Error::BufferTooSmall)
        );
    }

    // ---- the unaligned pair ---------------------------------------------

    /// A structure whose alignment the caller's ABI does not give it. On
    /// i386 a `long long` aligns to 4, so a 32-bit program's
    /// `struct rlimit64 *` or `struct statx *` is 4-aligned where the same
    /// structure is 8-aligned here, and `copy_to_user` accepts it.
    #[derive(Debug, Copy, Clone, PartialEq, Eq)]
    #[repr(C)]
    struct TwoWords {
        first: u64,
        second: u64,
    }

    /// An address inside `room` that is a multiple of 4 and not of 8 ---
    /// which is exactly the pointer a 32-bit program hands over.
    fn four_aligned(room: &mut [u32]) -> usize {
        let base = room.as_mut_ptr() as usize;
        let at = if base.is_multiple_of(8) {
            base + 4
        } else {
            base
        };
        assert!(at.is_multiple_of(4) && !at.is_multiple_of(8));
        at
    }

    #[test]
    fn the_unaligned_pair_writes_and_reads_where_the_typed_one_refuses() {
        init_handler();
        let mut room = [0u32; 8];
        let at = four_aligned(&mut room);
        let value = TwoWords {
            first: 1234,
            second: u64::MAX,
        };

        let mut typed = UserInOutPtr::<TwoWords>::from(at);
        assert_eq!(
            typed.write(value),
            Err(Error::InvalidPointer),
            "the typed store has to insist on align_of::<T>()"
        );
        assert_eq!(typed.read(), Err(Error::InvalidPointer), "and so does it");

        typed
            .write_unaligned(value)
            .expect("copy_to_user requires no alignment");
        assert_eq!(
            typed.read_unaligned(),
            Ok(value),
            "and the value comes back whole"
        );

        // The native layout, not a repacked one: sixteen bytes with the
        // second word eight along.
        let bytes = UserInPtr::<u8>::from(at).read_array(16).unwrap();
        assert_eq!(&bytes[0..8], &1234u64.to_ne_bytes());
        assert_eq!(&bytes[8..16], &u64::MAX.to_ne_bytes());
    }

    /// The alignment is the only check it drops: a null pointer and one
    /// outside the user half are refused exactly as before.
    ///
    /// The second half needs the strict switch turned on, because this suite
    /// runs under `libos`, where the user-half bound is lifted by default so
    /// the host's own buffers can be addressed. Without it the kernel
    /// pointer would pass for a reason that has nothing to do with these two
    /// methods, and the test would be claiming a check it never made.
    ///
    /// The check it pins is the `in_user_half` inside
    /// [`user_bytes_with`](Self::user_bytes_with) --- checked by mutation:
    /// dropping that one makes this test fail, while dropping either
    /// `KHANDLER` call in `check_len_for_unaligned` does not, because those
    /// two ask the handler about access flags and its own ranges and answer
    /// yes for both of these addresses under `libos`. So this is the shared
    /// bound, which is what makes it worth pinning from the unaligned side:
    /// the split into `user_bytes_with` is where it could have been lost.
    ///
    /// The
    /// switch is per-thread (see
    /// `the_strict_switch_applies_the_user_half_bound_on_this_thread_only`)
    /// and is put back before anything is asserted, so a failing assertion
    /// cannot leave it on for whatever this thread runs next.
    #[test]
    fn the_unaligned_pair_still_refuses_a_null_and_a_kernel_pointer() {
        init_handler();
        let zero = TwoWords {
            first: 0,
            second: 0,
        };
        let mut null = UserOutPtr::<TwoWords>::from(0);
        assert_eq!(null.write_unaligned(zero), Err(Error::InvalidPointer));
        assert_eq!(
            UserInPtr::<TwoWords>::from(0).read_unaligned(),
            Err(Error::InvalidPointer)
        );

        // A kernel-half address, and one whose START is in the user half but
        // whose sixteen bytes run past the end: the check is over the whole
        // range and not over the first byte.
        #[cfg(feature = "libos")]
        {
            const KERNEL_PTR: usize = 0xffff_8000_0000_0000;
            let crossing = USER_MAX - 8;
            set_strict_user_half(true);
            let answers = [
                UserOutPtr::<TwoWords>::from(KERNEL_PTR).write_unaligned(zero),
                UserOutPtr::<TwoWords>::from(crossing).write_unaligned(zero),
            ];
            let reads = [
                UserInPtr::<TwoWords>::from(KERNEL_PTR).read_unaligned(),
                UserInPtr::<TwoWords>::from(crossing).read_unaligned(),
            ];
            set_strict_user_half(false);
            for (at, got) in [KERNEL_PTR, crossing].iter().zip(answers.iter()) {
                assert_eq!(*got, Err(Error::InvalidPointer), "write at {:#x}", at);
            }
            for (at, got) in [KERNEL_PTR, crossing].iter().zip(reads.iter()) {
                assert_eq!(
                    got.as_ref().err(),
                    Some(&Error::InvalidPointer),
                    "read at {:#x}",
                    at
                );
            }
        }
    }

    // ---- copies ---------------------------------------------------------

    #[test]
    fn as_mut_slice_writes_where_the_pointer_says() {
        init_handler();
        let mut dst = alloc::vec![0u8; 16];
        let mut p = UserOutPtr::<u8>::from(dst.as_mut_ptr() as usize);
        let run = unsafe { p.as_mut_slice(16) }.unwrap();
        run[3..6].copy_from_slice(b"abc");
        assert_eq!(&dst[2..7], b"\0abc\0");
        // Nothing to write is legal, and asks nothing of the pointer.
        assert!(unsafe { UserOutPtr::<u8>::from(0).as_mut_slice(0) }
            .unwrap()
            .is_empty());
        // A null pointer is refused as any write through it is.
        assert!(unsafe { UserOutPtr::<u8>::from(0).as_mut_slice(1) }.is_err());
    }

    #[test]
    fn read_array_and_as_slice_copy_the_requested_elements() {
        init_handler();
        let src: Vec<u32> = (0..16).collect();
        let p = UserInPtr::<u32>::from(src.as_ptr() as usize);
        assert_eq!(p.read_array(4).unwrap(), [0, 1, 2, 3]);
        assert_eq!(unsafe { p.add(12).as_slice(4) }.unwrap(), &[12, 13, 14, 15]);
        // A zero-length read is legal and allocates nothing, even though the
        // pointer is never checked on that path.
        assert!(p.read_array(0).unwrap().is_empty());
        assert!(unsafe { UserInPtr::<u32>::from(0).as_slice(0) }
            .unwrap()
            .is_empty());
    }

    #[test]
    fn as_c_str_stops_at_the_nul_and_validates_utf8() {
        init_handler();
        let s = b"hola\0resto ignorado\0";
        let p = UserInPtr::<u8>::from(s.as_ptr() as usize);
        assert_eq!(p.as_c_str().unwrap(), "hola");
        // An empty C string is a valid one.
        let empty = b"\0";
        assert_eq!(
            UserInPtr::<u8>::from(empty.as_ptr() as usize)
                .as_c_str()
                .unwrap(),
            ""
        );
        // Bytes that are not UTF-8 are rejected rather than transmuted.
        let bad = b"\xff\xfe\0";
        assert_eq!(
            UserInPtr::<u8>::from(bad.as_ptr() as usize).as_c_str(),
            Err(Error::InvalidUtf8)
        );
    }

    #[test]
    fn write_cstring_bounds_the_trailing_nul() {
        init_handler();
        let mut buf = [0xAAu8; 8];
        let mut p = UserOutPtr::<u8>::from(buf.as_mut_ptr() as usize);
        p.write_cstring("abc").unwrap();
        assert_eq!(&buf[..5], b"abc\0\xAA");
    }

    #[test]
    fn read_cstring_array_stops_at_the_null_entry() {
        init_handler();
        let a = b"uno\0";
        let b = b"dos\0";
        // argv-shaped: pointers to C strings, terminated by a null pointer.
        let argv: Vec<usize> = vec![a.as_ptr() as usize, b.as_ptr() as usize, 0];
        let p = UserInPtr::<UserInPtr<u8>>::from(argv.as_ptr() as usize);
        assert_eq!(p.read_cstring_array().unwrap(), vec!["uno", "dos"]);
    }

    /// A pathname is bytes: `as_c_path` takes one that is not UTF-8 and
    /// carries it as `user_path` escapes, where `as_c_str` (text) refuses it.
    #[test]
    fn as_c_path_takes_bytes_that_are_not_utf8() {
        init_handler();
        let bad = b"/tmp/caf\xe9\0";
        let p = UserInPtr::<u8>::from(bad.as_ptr() as usize);
        let path = p.as_c_path().unwrap();
        assert_eq!(path, "/tmp/caf\u{10FFE9}");
        assert_eq!(&*crate::user_path::path_to_bytes(&path), b"/tmp/caf\xe9");
        let good = b"/tmp/a\0";
        let p = UserInPtr::<u8>::from(good.as_ptr() as usize);
        // A copy, valid or not (MK-04): never a borrow of the user's bytes.
        let path = p.as_c_path().unwrap();
        assert_eq!(path, "/tmp/a");
        assert!(matches!(path, alloc::borrow::Cow::Owned(_)));
    }

    /// `execve` takes any bytes in `argv` and `envp` (`copy_strings`), and
    /// counts them against `ARG_MAX` as the bytes they are.
    #[test]
    fn read_cstring_array_takes_bytes_that_are_not_utf8() {
        init_handler();
        let a = b"\xff\0";
        let b = b"ok\0";
        let argv: Vec<usize> = vec![a.as_ptr() as usize, b.as_ptr() as usize, 0];
        let p = UserInPtr::<UserInPtr<u8>>::from(argv.as_ptr() as usize);
        let mut budget = ArgBudget {
            max_str: usize::MAX,
            left: 100,
        };
        let got = p.read_cstring_array_within(&mut budget).unwrap();
        assert_eq!(got, vec!["\u{10FFFF}", "ok"]);
        assert_eq!(budget.left, 100 - (2 + 8) - (3 + 8), "one byte, not four");
    }

    // ---- iovecs ---------------------------------------------------------

    /// Build a user-visible `struct iovec[]` over `slices` and read it back
    /// through the same path `readv`/`writev` use. The returned `Vec` must
    /// outlive the `IoVecs`, hence the tuple.
    fn iovecs_over<P: Policy>(slices: &[(usize, usize)]) -> (Vec<IoVec<P>>, IoVecs<P>) {
        let raw: Vec<IoVec<P>> = slices
            .iter()
            .map(|&(ptr, len)| IoVec {
                ptr: UserPtr::from(ptr),
                len,
            })
            .collect();
        let vecs = UserInPtr::<IoVec<P>>::from(raw.as_ptr() as usize)
            .read_iovecs(raw.len())
            .unwrap();
        (raw, vecs)
    }

    #[test]
    fn read_iovecs_enforces_iov_max_and_a_non_overflowing_total() {
        init_handler();
        // A null iov array is EFAULT-shaped, not an empty gather list.
        assert_eq!(
            UserInPtr::<IoVecIn>::from(0).read_iovecs(0).err(),
            Some(Error::InvalidPointer)
        );
        let one = [0u8; 1];
        let raw = vec![IoVecIn {
            ptr: UserPtr::from(one.as_ptr() as usize),
            len: 1,
        }];
        let p = UserInPtr::<IoVecIn>::from(raw.as_ptr() as usize);
        // IOV_MAX is 1024; a larger count is refused before any allocation.
        assert_eq!(p.read_iovecs(1025).err(), Some(Error::InvalidLength));
        // Two iovecs whose lengths sum past `usize` are refused too: the sum
        // is what the caller sizes its kernel buffer with.
        let huge = vec![
            IoVecIn {
                ptr: UserPtr::from(one.as_ptr() as usize),
                len: usize::MAX,
            },
            IoVecIn {
                ptr: UserPtr::from(one.as_ptr() as usize),
                len: 2,
            },
        ];
        assert_eq!(
            UserInPtr::<IoVecIn>::from(huge.as_ptr() as usize)
                .read_iovecs(2)
                .err(),
            Some(Error::InvalidLength)
        );
    }

    /// Linux's `iovec_from_user`: the count is checked before the pointer,
    /// an empty list is never read (`readv(fd, NULL, 0)` is 0), a length
    /// negative as a `ssize_t` is EINVAL and a large total is shortened to
    /// MAX_RW_COUNT, not refused. Zircon's `read_iovecs` keeps its own rules.
    #[test]
    fn the_linux_iovec_read_follows_iovec_from_user() {
        init_handler();
        let null = UserInPtr::<IoVecIn>::from(0);
        assert_eq!(null.read_iovecs_linux(0).unwrap().total_len(), 0);
        assert_eq!(null.read_iovecs32_linux(0).unwrap().total_len(), 0);
        assert_eq!(null.read_iovecs_linux(1).err(), Some(Error::InvalidPointer));
        assert_eq!(
            null.read_iovecs32_linux(1).err(),
            Some(Error::InvalidPointer)
        );
        assert_eq!(
            null.read_iovecs_linux(1025).err(),
            Some(Error::InvalidLength)
        );
        assert_eq!(
            null.read_iovecs32_linux(1025).err(),
            Some(Error::InvalidLength)
        );
        let one = [0u8; 1];
        let negative = [IoVecIn {
            ptr: UserPtr::from(one.as_ptr() as usize),
            len: usize::MAX,
        }];
        assert_eq!(
            UserInPtr::<IoVecIn>::from(negative.as_ptr() as usize)
                .read_iovecs_linux(1)
                .err(),
            Some(Error::InvalidLength)
        );
        let big: Vec<IoVecIn> = (0..3)
            .map(|_| IoVecIn {
                ptr: UserPtr::from(one.as_ptr() as usize),
                len: isize::MAX as usize,
            })
            .collect();
        let vecs = UserInPtr::<IoVecIn>::from(big.as_ptr() as usize)
            .read_iovecs_linux(3)
            .unwrap();
        assert_eq!(vecs.total_len(), MAX_RW_COUNT);
        assert_eq!(vecs[0].len(), MAX_RW_COUNT);
        assert_eq!(vecs[1].len(), 0);
        let many = iovec32_bytes(&vec![(0x1000, i32::MAX as usize); 1024]);
        let p = UserInPtr::<IoVecIn>::from(many.as_ptr() as usize);
        assert_eq!(
            p.read_iovecs32_linux(1024).unwrap().total_len(),
            MAX_RW_COUNT
        );
    }

    /// A 32-bit `struct iovec` array, eight bytes an entry.
    fn iovec32_bytes(entries: &[(usize, usize)]) -> Vec<u8> {
        let mut out = Vec::with_capacity(entries.len() * IOVEC32_SIZE);
        for &(base, len) in entries {
            out.extend_from_slice(&(base as u32).to_le_bytes());
            out.extend_from_slice(&(len as u32).to_le_bytes());
        }
        out
    }

    /// The narrow list read at the narrow width: each entry widened.
    ///
    /// The host's own addresses do not fit in 32 bits, so the bases here are
    /// small constants rather than real buffers --- what is under test is the
    /// decoding of the eight bytes, and `read_iovecs32` does not dereference
    /// them.
    #[test]
    fn read_iovecs32_widens_each_four_byte_half() {
        init_handler();
        // Every half here has all four of its bytes non-zero and distinct,
        // so a decoder that drops or misplaces one cannot pass.
        // The long length is `0x7edc_ba98` and not `0xfedc_ba98`: the top
        // bit of a length is what `compat_ssize_t` refuses (see
        // `read_iovecs32_refuses_a_length_that_does_not_fit_a_signed_word`),
        // so a length with it set cannot double as a decoding fixture. The
        // four bytes are still non-zero and distinct, which is what this test
        // needs.
        let bytes = iovec32_bytes(&[(0x0804_8000, 64), (0xbfff_f000, 0x7edc_ba98), (1, 0)]);
        let p = UserInPtr::<IoVecIn>::from(bytes.as_ptr() as usize);
        let vecs = p.read_iovecs32(3).unwrap();
        assert_eq!(vecs.len(), 3);
        assert_eq!(vecs[0].addr(), 0x0804_8000);
        assert_eq!(vecs[0].len(), 64);
        // A base with the top bit of the 32-bit word set is an address in the
        // third gigabyte, not a negative offset from the top of the address
        // space: the halves are zero-extended, as `compat_ptr` does.
        assert_eq!(vecs[1].addr(), 0xbfff_f000);
        assert_eq!(vecs[1].len(), 0x7edc_ba98);
        // A zero-length entry is legal and contributes nothing (POSIX).
        assert_eq!(vecs[2].len(), 0);
        assert_eq!(vecs.total_len(), 64 + 0x7edc_ba98);
    }

    /// And the reason this function exists: reading the same bytes at the
    /// NATIVE width does not fail. It answers, and it answers nonsense.
    ///
    /// Four entries of eight bytes read as two of sixteen pair up the halves
    /// wrongly: the first buffer's *address* becomes entry 0's base with
    /// entry 0's **length** in its high half, and its *length* becomes entry
    /// 1's base with entry 1's length in its high half. So the address is one
    /// nothing in the list named and the length is hundreds of gigabytes.
    ///
    /// There is no error to propagate and no assertion inside the kernel that
    /// would catch it, which is why the width is decided from the process's
    /// ABI rather than guessed.
    #[test]
    fn the_same_bytes_at_the_native_width_answer_nonsense_rather_than_failing() {
        init_handler();
        let bytes = iovec32_bytes(&[
            (0x0804_8000, 64),
            (0xbfff_f000, 64),
            (0x0804_9000, 64),
            (0xbfff_e000, 64),
        ]);
        let p = UserInPtr::<IoVecIn>::from(bytes.as_ptr() as usize);

        let narrow = p.read_iovecs32(4).unwrap();
        assert_eq!(narrow.len(), 4);
        assert_eq!(narrow.total_len(), 4 * 64);

        // The same memory, two native entries. It succeeds.
        let wide = p.read_iovecs(2).unwrap();
        assert_eq!(wide.len(), 2);
        // base 0 with length 0 (64) sitting in its high half.
        assert_eq!(wide[0].addr(), 0x0000_0040_0804_8000);
        // base 1 with length 1 in its high half, as a LENGTH: 277 GiB.
        assert_eq!(wide[0].len(), 0x0000_0040_bfff_f000);
        // Neither is anything the program named.
        for &(base, len) in &[(0x0804_8000usize, 64usize), (0xbfff_f000, 64)] {
            assert_ne!(wide[0].addr(), base);
            assert_ne!(wide[0].len(), len);
        }
        assert_ne!(wide.total_len(), narrow.total_len());
    }

    /// The caps are the same for both widths, which is the point of their
    /// living in one place: `IOV_MAX` and a total that does not overflow.
    #[test]
    fn read_iovecs32_enforces_the_same_caps_as_the_native_width() {
        init_handler();
        let bytes = iovec32_bytes(&[(0x1000, 1)]);
        let p = UserInPtr::<IoVecIn>::from(bytes.as_ptr() as usize);
        assert_eq!(p.read_iovecs32(1025).err(), Some(Error::InvalidLength));
        assert_eq!(
            UserInPtr::<IoVecIn>::from(0).read_iovecs32(0).err(),
            Some(Error::InvalidPointer)
        );
        // The overflow check cannot be reached through four-byte lengths ---
        // 1024 entries of at most `i32::MAX` sum to about 2 TiB, which fits a
        // `usize` --- so what this half asserts is that a huge but legal
        // total is accepted here and left for the caller to bound, exactly as
        // the native width leaves it.
        let biggest = i32::MAX as usize;
        let many = iovec32_bytes(&vec![(0x1000, biggest); 1024]);
        let p = UserInPtr::<IoVecIn>::from(many.as_ptr() as usize);
        assert_eq!(p.read_iovecs32(1024).unwrap().total_len(), 1024 * biggest);
    }

    /// A length the unsigned wire field holds but the ABI does not: Linux
    /// reads each one into a signed `compat_ssize_t` and answers `EINVAL` for
    /// a negative, which is `0x80000000` and up. **Measured** against this
    /// container's Linux with an i386 `writev`; the table is in
    /// `read_iovecs32`'s documentation.
    ///
    /// The boundary is asserted from both sides, because the interesting part
    /// is that it is `i32::MAX` and not a round number: `0x7fffffff` is a
    /// legal length and `0x80000000` is not.
    #[test]
    fn read_iovecs32_refuses_a_length_that_does_not_fit_a_signed_word() {
        init_handler();
        for (len, expected) in [
            (0x7fff_ffffusize, None),
            (0x8000_0000, Some(Error::InvalidLength)),
            (0xffff_ffff, Some(Error::InvalidLength)),
        ] {
            let bytes = iovec32_bytes(&[(0x1000, len)]);
            let p = UserInPtr::<IoVecIn>::from(bytes.as_ptr() as usize);
            assert_eq!(p.read_iovecs32(1).err(), expected, "iov_len {:#x}", len);
        }
        // And it is the entry's OWN length that is refused, not the total: a
        // legal entry beside an illegal one still fails, so a list cannot
        // smuggle one through by being mostly fine.
        let bytes = iovec32_bytes(&[(0x1000, 16), (0x2000, 0x8000_0000)]);
        let p = UserInPtr::<IoVecIn>::from(bytes.as_ptr() as usize);
        assert_eq!(p.read_iovecs32(2).err(), Some(Error::InvalidLength));
    }

    #[test]
    fn read_bytes_at_walks_the_gather_list_through_a_bounded_buffer() {
        init_handler();
        let a = b"abcd";
        let empty: [u8; 0] = [];
        let b = b"efghij";
        // A zero-length iovec in the middle is legal and contributes nothing.
        let (_raw, vecs) = iovecs_over::<In>(&[
            (a.as_ptr() as usize, a.len()),
            (empty.as_ptr() as usize, 0),
            (b.as_ptr() as usize, b.len()),
        ]);
        assert_eq!(vecs.total_len(), 10);
        assert_eq!(vecs.read_to_vec().unwrap(), b"abcdefghij");

        // Whole stream through a buffer smaller than any single iovec.
        let mut out = Vec::new();
        let mut off = 0;
        loop {
            let mut chunk = [0u8; 3];
            let n = vecs.read_bytes_at(off, &mut chunk).unwrap();
            if n == 0 {
                break;
            }
            out.extend_from_slice(&chunk[..n]);
            off += n;
        }
        assert_eq!(out, b"abcdefghij");

        // An offset that lands inside the second non-empty iovec.
        let mut chunk = [0u8; 4];
        assert_eq!(vecs.read_bytes_at(6, &mut chunk).unwrap(), 4);
        assert_eq!(&chunk, b"ghij");
        // Past the end of the stream is 0 bytes, not an error.
        assert_eq!(vecs.read_bytes_at(10, &mut chunk).unwrap(), 0);
        assert_eq!(vecs.read_bytes_at(99, &mut chunk).unwrap(), 0);
    }

    #[test]
    fn write_from_buf_scatters_and_reports_what_it_placed() {
        init_handler();
        let mut a = [0u8; 4];
        let mut b = [0u8; 4];
        let (_raw, mut vecs) =
            iovecs_over::<Out>(&[(a.as_mut_ptr() as usize, 4), (b.as_mut_ptr() as usize, 4)]);
        // A buffer shorter than the scatter list fills it partially and
        // reports the bytes actually placed.
        assert_eq!(vecs.write_from_buf(b"12345").unwrap(), 5);
        assert_eq!(&a, b"1234");
        assert_eq!(&b[..1], b"5");
        // A buffer longer than the scatter list stops at its capacity.
        assert_eq!(vecs.write_from_buf(b"ABCDEFGHIJ").unwrap(), 8);
        assert_eq!(&a, b"ABCD");
        assert_eq!(&b, b"EFGH");
    }

    #[test]
    fn the_user_half_bound_is_what_libos_turns_off_and_nothing_else() {
        // On bare metal the kernel is mapped into EVERY address space, so a
        // pointer that arrived from userspace naming a kernel address is not
        // a fault waiting to happen: it resolves, and the copy lands in
        // kernel memory. `libos` runs in a host process where "user"
        // addresses are ordinary host addresses, so the bound does not apply
        // there -- and that exemption is the only build this suite compiles,
        // which is why nothing here could ever see the bound refuse anything.
        const KERNEL: usize = 0xffff_8000_0000_0000;
        assert!(
            !in_user_half_with(false, KERNEL, 8),
            "una direccion de kernel paso el limite"
        );
        assert!(in_user_half_with(false, 0x1000, 8));
        assert!(
            !in_user_half_with(false, USER_MAX - 4, 8),
            "un rango a caballo del limite paso entero"
        );
        // Under the exemption every address clears it, kernel ones included.
        assert!(in_user_half_with(true, KERNEL, 8));
        assert!(in_user_half_with(true, usize::MAX, usize::MAX));
        // ...and the build this suite runs in is the exempt one, which is
        // what lets the tests below use host addresses as user pointers.
        assert!(in_user_half(KERNEL, 8));
    }

    #[test]
    fn a_range_the_address_space_does_not_map_is_refused_before_it_is_read() {
        // Being in the user half says nothing about anything being mapped
        // there, and the pointer is about to be dereferenced with no fault
        // fixup behind it: an unmapped range is a kernel page fault the
        // machine does not survive, reachable from any syscall by any
        // process. `check_user_range` is the question that turns it into
        // EFAULT, and every handler answers it `true` by default -- so until
        // one could say `false`, nothing told whether it was asked.
        init_handler();
        let buf = [0u8; 32];
        let addr = buf.as_ptr() as usize;
        let ptr = UserInPtr::<u8>::from(addr);
        assert!(ptr.check_len(32).is_ok());
        crate::utils::test_frames::refuse_user_range(addr, 32);
        assert_eq!(
            ptr.check_len(32).err(),
            Some(Error::InvalidPointer),
            "el rango sin mapear paso la comprobacion"
        );
        crate::utils::test_frames::allow_user_range(addr, 32);
        assert!(ptr.check_len(32).is_ok());
    }

    #[test]
    fn a_zero_length_read_is_legal_even_from_a_null_pointer() {
        // `read(fd, NULL, 0)` is a legal call and a zero-length iovec is a
        // legal entry, and neither touches the pointer. Checked like a
        // one-element read they become EFAULT, and the caller did nothing
        // wrong.
        init_handler();
        assert!(UserInPtr::<u8>::from(0).read_array(0).unwrap().is_empty());
        assert!(unsafe { UserInPtr::<u8>::from(0).as_slice(0) }
            .unwrap()
            .is_empty());
        // Not even the alignment matters with no elements to align.
        assert!(UserInPtr::<u64>::from(1).read_array(0).is_ok());
    }

    #[test]
    fn a_null_pointer_is_refused_before_anything_walks_it() {
        // Both of these walk memory with raw reads and no fault fixup behind
        // them, so the check is not a formality: without it a NULL path or a
        // NULL `argv` is a kernel page fault, from any process, on purpose.
        init_handler();
        assert_eq!(
            UserInPtr::<u8>::from(0).as_c_str().err(),
            Some(Error::InvalidPointer)
        );
        assert_eq!(
            UserInPtr::<UserInPtr<u8>>::from(0)
                .read_cstring_array()
                .err(),
            Some(Error::InvalidPointer)
        );
    }

    #[test]
    fn the_gather_list_stops_exactly_at_iov_max() {
        // 1024 is `IOV_MAX`, and the count is what sizes the kernel's own
        // allocation before a single byte is copied. The test above asks for
        // 1025 entries out of an array of one, so the lengths it reads are
        // whatever follows in memory and their sum overflows: the SAME error
        // the bound gives, from the other mechanism, whatever the bound says.
        // Here the array really has 1025 entries, so only the bound can
        // refuse it.
        init_handler();
        let one = [0u8; 1];
        let raw: Vec<IoVecIn> = (0..1025)
            .map(|_| IoVecIn {
                ptr: UserPtr::from(one.as_ptr() as usize),
                len: 1,
            })
            .collect();
        let p = UserInPtr::<IoVecIn>::from(raw.as_ptr() as usize);
        assert_eq!(
            p.read_iovecs(1024).unwrap().total_len(),
            1024,
            "IOV_MAX entero tiene que pasar"
        );
        assert_eq!(
            p.read_iovecs(1025).err(),
            Some(Error::InvalidLength),
            "una entrada mas que IOV_MAX"
        );
    }
}

#[cfg(test)]
mod access_tests;

#[cfg(all(test, feature = "libos"))]
mod copy_tests;

#[cfg(all(test, feature = "libos"))]
mod narrow_array_tests;

#[cfg(kani)]
mod kani_proofs;

#[cfg(test)]
mod benches {
    //! What the copies cost.
    //!
    //! Three batches of syscall rows ended on the same sentence: what a
    //! syscall costs is "the entry, the copies and the subsystem". The
    //! subsystem has rows and the argument work turned out to be free, but
    //! **the copies are this module** and had never been measured, so that
    //! sentence was a budget with its largest line item missing. These rows
    //! are that line item.
    //!
    //! Under `libos` a host `Vec` is a valid user buffer (the module comment
    //! on the tests above says why), so every copy here runs for real.
    //!
    //! Two things about this harness are worth knowing before reading a
    //! number, both in `docs/README-benchmarks.md`: `black_box` goes around
    //! the **inputs**, not only the result, or the compiler folds the work
    //! away; and a row of the shape "out-of-line call returning a `Result`"
    //! has a floor of about 6.4 ns that is the harness and not work.
    //!
    //! One caveat specific to this module, and it is a real limit on what
    //! these rows can say: **`in_user_half` is a constant `true` under
    //! `libos`**, which is the only configuration `kernel-hal` builds in on
    //! the host. So no row here measures the bare-metal user-half bound. The
    //! rows that ask about it call [`in_user_half_with`] with the exemption
    //! passed in, which is the seam the code already grew for the tests.

    use super::*;
    use test::{black_box, Bencher};

    /// `check_len` consults `KHANDLER`, which has no default outside `libos`;
    /// without this every row below returns `InvalidPointer` instead of
    /// copying, and the whole module would read as a few nanoseconds of
    /// nothing.
    fn init_handler() {
        crate::utils::test_frames::install();
    }

    /// A host buffer of `bytes` bytes, and the user pointer that names it.
    /// Leaked on purpose: `UserPtr` hands out `&'static` slices, and a row
    /// that freed its buffer each iteration would be measuring the allocator.
    fn user_buf(bytes: usize) -> UserInPtr<u8> {
        let buf = alloc::vec![0xa5u8; bytes].leak();
        UserInPtr::from(buf.as_ptr() as usize)
    }

    // ---- the bound arithmetic -------------------------------------------

    /// The bare-metal bound, with the `libos` exemption passed in as `false`
    /// so the arithmetic actually runs. This is the only row here that says
    /// anything about what a bare-metal build pays to reject a kernel
    /// pointer.
    #[bench]
    fn in_user_half_bare_metal_accepts(b: &mut Bencher) {
        b.iter(|| {
            black_box(in_user_half_with(
                black_box(false),
                black_box(0x1000usize),
                black_box(4096usize),
            ))
        });
    }

    /// The same bound refusing a kernel-half pointer: the case that used to
    /// make every syscall out-pointer an arbitrary kernel-memory write.
    #[bench]
    fn in_user_half_bare_metal_refuses_a_kernel_pointer(b: &mut Bencher) {
        b.iter(|| {
            black_box(in_user_half_with(
                black_box(false),
                black_box(0xffff_8000_0000_0000usize),
                black_box(4096usize),
            ))
        });
    }

    /// What a `libos` build pays for the same question, which is the
    /// exemption folding: the contrast with the two rows above is the whole
    /// cost of the bound.
    #[bench]
    fn in_user_half_under_libos(b: &mut Bencher) {
        b.iter(|| {
            black_box(in_user_half_with(
                black_box(true),
                black_box(0x1000usize),
                black_box(4096usize),
            ))
        });
    }

    /// `user_range_ok` is what a device `io_control` handler calls before
    /// dereferencing an ioctl argument, so it is on the hot path of every
    /// DRM/KMS ioctl the compositor issues.
    #[bench]
    fn user_range_ok_accepts(b: &mut Bencher) {
        b.iter(|| black_box(user_range_ok(black_box(0x1000usize), black_box(4096usize))));
    }

    // ---- the per-call check ---------------------------------------------

    /// `check_len` is the part of every copy that is NOT the copy: the null
    /// and alignment tests, the bound, and then an indirect call into the
    /// address space (`KHANDLER.check_user_range`) to ask whether anything is
    /// mapped there. Every row below pays this once; `as_c_str` pays it
    /// twice. This row is what to subtract.
    #[bench]
    fn check_len_of_one_byte(b: &mut Bencher) {
        init_handler();
        let ptr = user_buf(4096);
        b.iter(|| black_box(black_box(&ptr).check_len(black_box(1))));
    }

    /// The same check over a 4 KiB range. If this matches the row above, the
    /// address-space question is O(1) in the length and the check is a fixed
    /// cost per call rather than per byte.
    #[bench]
    fn check_len_of_4_kib(b: &mut Bencher) {
        init_handler();
        let ptr = user_buf(4096);
        b.iter(|| black_box(black_box(&ptr).check_len(black_box(4096))));
    }

    /// The refusal, which costs whatever the tests before the address-space
    /// question cost.
    #[bench]
    fn check_len_refuses_a_null_pointer(b: &mut Bencher) {
        init_handler();
        let ptr = UserInPtr::<u8>::from(0usize);
        b.iter(|| black_box(black_box(&ptr).check_len(black_box(1))));
    }

    // ---- one value ------------------------------------------------------

    /// The single-value read at the bottom of almost every syscall: one
    /// `timespec`, one `sockaddr`, one `int`. If this is dominated by the
    /// check above rather than by the eight bytes, then the cost of a small
    /// copy is the permission question and not the memory.
    #[bench]
    fn read_one_u64(b: &mut Bencher) {
        init_handler();
        let buf = alloc::vec![0u64; 1].leak();
        let ptr = UserInPtr::<u64>::from(buf.as_ptr() as usize);
        b.iter(|| black_box(black_box(&ptr).read()));
    }

    /// The matching write, which is every syscall's out-parameter.
    #[bench]
    fn write_one_u64(b: &mut Bencher) {
        init_handler();
        let buf = alloc::vec![0u64; 1].leak();
        let mut ptr = UserOutPtr::<u64>::from(buf.as_mut_ptr() as usize);
        b.iter(|| black_box(black_box(&mut ptr).write(black_box(0x1234_5678u64))));
    }

    // ---- a buffer: the copy, and the copy that need not happen ----------

    /// `read_array` allocates a `Vec` and copies into it. This family says
    /// what a `write(2)`-sized buffer costs, and the slope says how much of
    /// it is per byte.
    fn bench_read_array(b: &mut Bencher, bytes: usize) {
        init_handler();
        let ptr = user_buf(bytes);
        b.iter(|| black_box(black_box(&ptr).read_array(black_box(bytes))));
    }

    #[bench]
    fn read_array_of_64_bytes(b: &mut Bencher) {
        bench_read_array(b, 64);
    }

    #[bench]
    fn read_array_of_4_kib(b: &mut Bencher) {
        bench_read_array(b, 4096);
    }

    #[bench]
    fn read_array_of_64_kib(b: &mut Bencher) {
        bench_read_array(b, 64 * 1024);
    }

    /// `as_slice` answers the same question -- "give me these bytes" -- with
    /// no allocation and no copy: it checks the range and forms a slice over
    /// the caller's own memory. Against `read_array` at the same length, the
    /// difference is everything a syscall pays for taking a copy it may not
    /// need.
    fn bench_as_slice(b: &mut Bencher, bytes: usize) {
        init_handler();
        let ptr = user_buf(bytes);
        b.iter(|| black_box(unsafe { black_box(&ptr).as_slice(black_box(bytes)) }));
    }

    #[bench]
    fn as_slice_of_64_bytes(b: &mut Bencher) {
        bench_as_slice(b, 64);
    }

    #[bench]
    fn as_slice_of_4_kib(b: &mut Bencher) {
        bench_as_slice(b, 4096);
    }

    #[bench]
    fn as_slice_of_64_kib(b: &mut Bencher) {
        bench_as_slice(b, 64 * 1024);
    }

    /// The write side of a buffer, which is what `read(2)` ends in.
    fn bench_write_array(b: &mut Bencher, bytes: usize) {
        init_handler();
        let src = alloc::vec![0x5au8; bytes];
        let dst = alloc::vec![0u8; bytes].leak();
        let mut ptr = UserOutPtr::<u8>::from(dst.as_mut_ptr() as usize);
        b.iter(|| black_box(black_box(&mut ptr).write_array(black_box(&src))));
    }

    #[bench]
    fn write_array_of_64_bytes(b: &mut Bencher) {
        bench_write_array(b, 64);
    }

    #[bench]
    fn write_array_of_4_kib(b: &mut Bencher) {
        bench_write_array(b, 4096);
    }

    #[bench]
    fn write_array_of_64_kib(b: &mut Bencher) {
        bench_write_array(b, 64 * 1024);
    }

    // ---- a path string --------------------------------------------------

    /// A NUL-terminated user buffer holding `len` bytes of name.
    fn user_c_str(len: usize) -> UserInPtr<u8> {
        let mut buf = alloc::vec![b'a'; len];
        buf.push(0);
        let buf = buf.leak();
        UserInPtr::from(buf.as_ptr() as usize)
    }

    /// `as_c_str` is how every path-taking syscall gets its path, so this is
    /// on the hot path of `open`, `stat`, `execve` and the rest.
    ///
    /// It is three passes over the same bytes, not one: `check()` for the
    /// first byte, a byte-at-a-time scan for the NUL, then `as_str` ->
    /// `as_slice` -> a SECOND `check_len` over the length just found, and
    /// `from_utf8` walking the bytes again to validate them. This family's
    /// slope is what that costs per byte of name.
    fn bench_as_c_str(b: &mut Bencher, len: usize) {
        init_handler();
        let ptr = user_c_str(len);
        b.iter(|| black_box(black_box(&ptr).as_c_str()));
    }

    /// About the length of a real path: `/usr/lib/libvulkan.so.1`.
    #[bench]
    fn as_c_str_of_24_bytes(b: &mut Bencher) {
        bench_as_c_str(b, 24);
    }

    /// `PATH_MAX`-ish, which is what a deep build tree hands in.
    #[bench]
    fn as_c_str_of_256_bytes(b: &mut Bencher) {
        bench_as_c_str(b, 256);
    }

    /// Not a path any more, but it is what the slope needs to be readable,
    /// and `MAX_C_STR_LEN` allows four megabytes of it.
    #[bench]
    fn as_c_str_of_4_kib(b: &mut Bencher) {
        bench_as_c_str(b, 4096);
    }

    /// `as_str` with the length already known: `as_c_str` minus the scan for
    /// the NUL, so the pair says what finding the terminator costs against
    /// validating the bytes.
    #[bench]
    fn as_str_of_256_bytes_with_the_length_known(b: &mut Bencher) {
        init_handler();
        let ptr = user_c_str(256);
        b.iter(|| black_box(unsafe { black_box(&ptr).as_str(black_box(256)) }));
    }

    /// `execve`'s `argv`: a user array of pointers to C strings, each one
    /// read with the three passes above. The question is whether the per-
    /// entry cost is the string or the array walk.
    fn bench_cstring_array(b: &mut Bencher, count: usize) {
        init_handler();
        let mut ptrs: alloc::vec::Vec<UserInPtr<u8>> = (0..count).map(|_| user_c_str(24)).collect();
        ptrs.push(UserInPtr::from(0usize));
        let ptrs = ptrs.leak();
        let argv = UserInPtr::<UserInPtr<u8>>::from(ptrs.as_ptr() as usize);
        b.iter(|| black_box(black_box(&argv).read_cstring_array()));
    }

    /// What a shell hands `execve`.
    #[bench]
    fn read_cstring_array_of_8_entries(b: &mut Bencher) {
        bench_cstring_array(b, 8);
    }

    /// What a build system hands it.
    #[bench]
    fn read_cstring_array_of_256_entries(b: &mut Bencher) {
        bench_cstring_array(b, 256);
    }

    // ---- the gather list ------------------------------------------------

    /// A user `iovec` array of `count` entries, each naming `each` bytes.
    fn user_iovecs(count: usize, each: usize) -> UserInPtr<IoVec<In>> {
        let vecs: alloc::vec::Vec<IoVec<In>> = (0..count)
            .map(|_| IoVec {
                ptr: user_buf(each),
                len: each,
            })
            .collect();
        let vecs = vecs.leak();
        UserInPtr::from(vecs.as_ptr() as usize)
    }

    /// `read_iovecs` is `readv`/`writev`/`sendmsg`'s door: one `read_array`
    /// of the descriptor array, then a second pass over it summing the
    /// lengths to refuse an overflow. Two walks of the same array, so the
    /// slope should be twice the array's own cost.
    fn bench_read_iovecs(b: &mut Bencher, count: usize) {
        init_handler();
        let ptr = user_iovecs(count, 64);
        b.iter(|| black_box(black_box(&ptr).read_iovecs(black_box(count))));
    }

    #[bench]
    fn read_iovecs_of_1_entry(b: &mut Bencher) {
        bench_read_iovecs(b, 1);
    }

    #[bench]
    fn read_iovecs_of_16_entries(b: &mut Bencher) {
        bench_read_iovecs(b, 16);
    }

    /// `IOV_MAX`, which `read_iovecs` is what enforces.
    #[bench]
    fn read_iovecs_of_1024_entries(b: &mut Bencher) {
        bench_read_iovecs(b, 1024);
    }

    /// `read_to_vec` gathers the whole list into one allocation whose size
    /// userspace chooses. This is the call `read_bytes_at` was added to
    /// avoid, so it is the baseline that decides whether avoiding it helped.
    fn bench_read_to_vec(b: &mut Bencher, count: usize) {
        init_handler();
        let ptr = user_iovecs(count, 64);
        let iovecs = ptr.read_iovecs(count).expect("a well-formed gather list");
        b.iter(|| black_box(black_box(&iovecs).read_to_vec()));
    }

    #[bench]
    fn read_to_vec_of_16_entries(b: &mut Bencher) {
        bench_read_to_vec(b, 16);
    }

    #[bench]
    fn read_to_vec_of_1024_entries(b: &mut Bencher) {
        bench_read_to_vec(b, 1024);
    }

    /// One `read_bytes_at` at the START of the stream, where the walk has
    /// nothing to skip. This is the cheap end, and the baseline for the row
    /// below.
    fn bench_read_bytes_at_front(b: &mut Bencher, count: usize) {
        init_handler();
        let ptr = user_iovecs(count, 64);
        let iovecs = ptr.read_iovecs(count).expect("a well-formed gather list");
        let mut buf = alloc::vec![0u8; 64];
        b.iter(|| black_box(black_box(&iovecs).read_bytes_at(black_box(0), black_box(&mut buf))));
    }

    #[bench]
    fn read_bytes_at_the_front_of_16_entries(b: &mut Bencher) {
        bench_read_bytes_at_front(b, 16);
    }

    #[bench]
    fn read_bytes_at_the_front_of_1024_entries(b: &mut Bencher) {
        bench_read_bytes_at_front(b, 1024);
    }

    /// The same call asking for the LAST entry's bytes, which is the
    /// question that matters: `read_bytes_at` restarts its walk at `vec[0]`
    /// every time and skips forward, so reaching entry *n* walks the *n*
    /// entries before it. A `writev` driven through a bounded buffer -- the
    /// very thing this function exists for -- makes one such call per step,
    /// so if this row grows with the list then the bounded loop is
    /// **quadratic** in the number of iovecs and the unbounded
    /// `read_to_vec` it replaced was linear.
    fn bench_read_bytes_at_back(b: &mut Bencher, count: usize) {
        init_handler();
        let ptr = user_iovecs(count, 64);
        let iovecs = ptr.read_iovecs(count).expect("a well-formed gather list");
        let mut buf = alloc::vec![0u8; 64];
        let last = (count - 1) * 64;
        b.iter(|| {
            black_box(black_box(&iovecs).read_bytes_at(black_box(last), black_box(&mut buf)))
        });
    }

    #[bench]
    fn read_bytes_at_the_back_of_16_entries(b: &mut Bencher) {
        bench_read_bytes_at_back(b, 16);
    }

    #[bench]
    fn read_bytes_at_the_back_of_1024_entries(b: &mut Bencher) {
        bench_read_bytes_at_back(b, 1024);
    }

    /// `total_len` is the sum `read_iovecs` already computed once to check
    /// for overflow and then threw away, so every caller that wants it pays
    /// a third walk of the array.
    #[bench]
    fn total_len_of_1024_entries(b: &mut Bencher) {
        init_handler();
        let ptr = user_iovecs(1024, 64);
        let iovecs = ptr.read_iovecs(1024).expect("a well-formed gather list");
        b.iter(|| black_box(black_box(&iovecs).total_len()));
    }

    /// The whole point, measured rather than fitted: drain the entire gather
    /// list through a bounded buffer, which is what `read_bytes_at` was
    /// added to let `writev` do, and compare against `read_to_vec` of the
    /// same list. One call per step, each restarting the walk at `vec[0]`.
    ///
    /// Against `read_to_vec_of_1024_entries` this is the answer to "did the
    /// bounded buffer help": it bounds the ALLOCATION, which was the point,
    /// and the walk is what it costs.
    fn bench_drain_through_bounded_buf(b: &mut Bencher, count: usize) {
        init_handler();
        let ptr = user_iovecs(count, 64);
        let iovecs = ptr.read_iovecs(count).expect("a well-formed gather list");
        let total = count * 64;
        // One iovec's worth, so the number of steps is the number of
        // entries: the shape a bounded kernel buffer actually has.
        let mut buf = alloc::vec![0u8; 64];
        b.iter(|| {
            let mut offset = 0usize;
            while offset < black_box(total) {
                let n = black_box(&iovecs)
                    .read_bytes_at(black_box(offset), black_box(&mut buf))
                    .expect("the list is well-formed");
                if n == 0 {
                    break;
                }
                offset += n;
            }
            black_box(offset)
        });
    }

    #[bench]
    fn drain_16_entries_through_a_bounded_buf(b: &mut Bencher) {
        bench_drain_through_bounded_buf(b, 16);
    }

    #[bench]
    fn drain_1024_entries_through_a_bounded_buf(b: &mut Bencher) {
        bench_drain_through_bounded_buf(b, 1024);
    }
}
