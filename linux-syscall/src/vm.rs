use super::*;
use alloc::sync::Arc;
use alloc::vec::Vec;
use bitflags::bitflags;
use linux_object::error::LxResult;
use linux_object::loader::heap_base_for;
use linux_object::process::vm_attrs::LockKind;
use linux_object::process::{CAP_IPC_LOCK, RLIMIT_AS, RLIMIT_DATA, RLIMIT_MEMLOCK, RLIM_INFINITY};
use zircon_object::vm::{
    pages, round_down_pages, roundup_pages, MMUFlags, VmAddressRegion, VmObject, PAGE_SIZE,
    USER_ASPACE_BASE, USER_ASPACE_SIZE,
};

/// What a new mapping is taken to cost the kernel heap when it is admitted
/// (`kmem::admit_heap`): about a `VmMapping`, a VMO and their bookkeeping.
const MMAP_HEAP_COST: usize = 4096;

/// A new mapping takes kernel heap nobody is charged for (its `VmMapping`,
/// its VMO, their page bookkeeping): refused, as Linux refuses it when the
/// slab is gone, once the heap is into the kernel's reserve. A program that
/// maps without end gets `ENOMEM` instead of taking the kernel down
/// (`kmem::admit_heap`). Asked after every check that allocates nothing, so
/// `EOVERFLOW`, `EEXIST`, `EACCES` and the rest still win, and before the
/// first allocation.
fn mmap_heap_admit(len: usize) -> LxResult<()> {
    if linux_object::kmem::admit_heap(MMAP_HEAP_COST).is_ok() {
        return Ok(());
    }
    // One line per power of two of them: a program that retries must not
    // flood the console the shortage is read on.
    let n = MMAP_HEAP_REFUSED.fetch_add(1, core::sync::atomic::Ordering::Relaxed) + 1;
    if n.is_power_of_two() {
        error!(
            "mmap: len={:#x} refused with ENOMEM: the kernel heap is into its \
             reserve ({} such refusals since boot)",
            len, n
        );
    }
    Err(LxError::ENOMEM)
}

/// `mmap` calls [`MMAP_HEAP_COST`] refused since boot.
static MMAP_HEAP_REFUSED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// The largest length a single `mmap` / `brk` growth may ask for: what Linux
/// refuses, and nothing more.
///
/// `arch_get_unmapped_area()` makes exactly one length check —
/// `if (len > TASK_SIZE) return -ENOMEM;` — and `TASK_SIZE` on x86-64 is
/// `(1 << 47) - PAGE_SIZE`, which is [`USER_ASPACE_SIZE`]. A length that fits
/// in the address space is then accepted or refused by placement and by
/// `RLIMIT_AS` (`may_expand_vm()`), both of which this file already does:
/// `as_rlimit_allows` for the limit, `map_ext_min` for the hole.
///
/// This was an arbitrary number instead, and it was raised three times, each
/// time by whichever program had just been bounced: 128 MiB bounced `ld.so`
/// mapping the ~150 MiB LOAD span of `libLLVM.so`; 1 GiB bounced SpiderMonkey's
/// ~1.1 GiB JIT reservation (`js::jit::InitProcessExecutableMemory() failed`);
/// 2 GiB bounced Firefox 136's 16 GiB WASM huge-memory region; and 64 GiB
/// bounces V8, which opens by reserving **1 TiB** of `PROT_NONE` address space
/// for its sandbox and halves that until something is granted. Every raise
/// was a guess at the next program's appetite, and the next program was always
/// bigger. The address space is the only ceiling that is not a guess.
///
/// Nothing is committed by a large reservation: anonymous mappings are
/// demand-paged (see `sys_mmap`), the per-page protection of a mapping is
/// run-length encoded (`zircon_object::vm::page_flags`), and a VMO's frames
/// live in a `BTreeMap` keyed by the pages that were actually touched. A
/// terabyte of `PROT_NONE` therefore costs one VMAR entry and one VMO, the
/// same as a page of it.
const MAX_MMAP_LEN: usize = USER_ASPACE_SIZE as usize;

/// How much heap `brk` reserves at a time, instead of one VMO per call.
///
/// Glibc's malloc calls `brk` in 4-32 KiB increments, which the old code
/// turned into a fresh VMO and VMAR mapping each time: hundreds of VMAR
/// entries for one arena, and the allocator and TLB-shootdown pressure that
/// goes with them.
///
/// It was declared inside `sys_brk`, where nothing could name it. What has to
/// hold is not the number itself but its shape: a whole number of pages, or
/// the reservation and the `roundup_pages` the rest of `sys_brk` does would
/// describe different ends of the heap.
const BRK_CHUNK: usize = 1 << 20;

/// Linux `vm.mmap_min_addr` (default 64 KiB): floor for kernel-chosen mmap
/// placement. Without it the VMAR's first-fit search can hand a non-FIXED
/// `mmap(NULL, ...)` the address 0 — userspace then treats 0 as a valid
/// pointer and every syscall null-check bounces it with EFAULT (observed:
/// `dd bs=4096` failing "Bad address" because glibc placed its I/O buffer
/// there). Also restores NULL-dereference protection for user processes.
/// MAP_FIXED requests are exempt, matching Linux for privileged tooling.
pub(crate) const MMAP_MIN_ADDR: usize = 0x1_0000;

/// Where a 32-bit process's address space ENDS: the mirror of
/// [`MMAP_MIN_ADDR`], and the reason an i386 program's `mmap` cannot be left
/// to the native placement.
///
/// The number itself is `linux_object::loader`'s, re-exported here rather
/// than spelled again: the loader already places a 32-bit image, its stack
/// and its break under this same top (`task_top_for`), and an ABI number
/// that exists twice is one that can drift. What is here is the measurement
/// behind it.
///
/// `mmap2` returns its address in a 32-bit register, so a mapping placed
/// above 4 GiB is one the process cannot name --- the register holds the low
/// half and the pointer is somebody else's memory. And the top of the range
/// is the **errno band**: every libc reads a return in `[-4096, -1]`, which
/// is `[0xfffff000, 0xffffffff]`, as a failure, so a mapping placed there is
/// a success the ABI cannot express. Eclipse did exactly that --- an i386
/// program asking for two pages was handed `0xfffff000`, a mapping that both
/// crosses the 4 GiB line and looks like `ENOMEM` --- and step 56 of
/// `tools/i386-hello` is the probe that caught it.
///
/// The number is measured, not remembered. With an i386 program on this
/// container's Linux, `mmap2(MAP_FIXED)` answers:
///
/// | address | answer |
/// |---|---|
/// | `0xffffc000` | accepted |
/// | `0xffffd000` | accepted |
/// | `0xffffe000` | `ENOMEM` |
/// | `0xfffff000` | `ENOMEM` |
///
/// So the last page a 32-bit task may hold runs `0xffffd000..0xffffe000`, and
/// its address space ends at `0xffffe000` --- Linux's `IA32_PAGE_OFFSET`. The
/// two pages above that are reserved, which is what keeps a valid address out
/// of the errno band for good rather than by luck.
///
/// Measured for the record, on the same program: when nobody asks for an
/// address Linux places the mapping **top-down** from just under the stack
/// (`0xf7f95000`, then `0xf7f93000`). This kernel searches bottom-up, which
/// is a policy and not a bug, and is left alone here: what it may not do is
/// leave the space the process can address.
#[cfg(target_arch = "x86_64")]
pub(crate) use linux_object::loader::TASK_SIZE_32;

/// Syscalls for virtual memory.
///
/// # Menu
///
/// - [`mmap`](Self::sys_mmap)
/// - [`mprotect`](Self::sys_mprotect)
/// - [`munmap`](Self::sys_munmap)
///
/// Assert, at the point `mmap` is about to hand `addr` to userspace, that the
/// range it promises is actually installed in the VMAR.
///
/// Userspace is faulting with `[vmar-near] NO mapping within 0x20000 bytes --
/// the address was never mapped` at PAGE-ALIGNED addresses, inside musl
/// mallocng's `m->mem->meta = m` — the allocator writing the FIRST word of a
/// group it just got back from mmap. So either mmap returned a range it never
/// installed, or the range was installed and something removed it afterwards.
/// Those two need completely different fixes, and this check separates them:
/// it fires HERE only in the first case, and stays silent in the second (the
/// crash then proves the range was destroyed later).
///
/// `range_is_mapped` walks MAPPINGS rather than pages, so the cost is one
/// lookup for a range inside one mapping -- the case this check is about -- and
/// it cannot miss a hole in the middle. Probing only the first and last page,
/// as this did, stayed silent for a range installed with a gap in it, which is
/// one of the two failure modes it exists to tell apart.
fn verify_installed(
    vmar: &alloc::sync::Arc<zircon_object::vm::VmAddressRegion>,
    addr: usize,
    len: usize,
    kind: &str,
) {
    if !vmar.range_is_mapped(addr, len) {
        // The last BYTE, not `addr + len - PAGE_SIZE`: `find_mapping` takes any
        // address inside the page, and this cannot underflow for the `len >= 1`
        // that getting here implies (a zero `len` is mapped by definition).
        let last = addr + len - 1;
        kernel_hal::klog_info!(
            "[mmap-lost] {} mmap returned {:#x} len={:#x} but the range is NOT installed \
             end to end (first_page={}, last_page={})",
            kind,
            addr,
            len,
            if vmar.find_mapping(addr).is_some() {
                "ok"
            } else {
                "MISSING"
            },
            if vmar.find_mapping(last).is_some() {
                "ok"
            } else {
                "MISSING"
            },
        );
    }
}

impl Syscall<'_> {
    /// Map files or devices into memory
    /// (see [linux man mmap(2)](https://www.man7.org/linux/man-pages/man2/mmap.2.html)).
    ///
    /// `sys_mmap` creates a new mapping in the virtual address space of the calling process.
    ///
    /// The starting address for the new mapping is specified in `addr`.
    ///
    /// The `len` argument specifies the length of the mapping (which must be greater than 0).
    ///
    /// Arguments `fd` and `offset` specifies mapping file descriptor and offset in the file.
    ///
    /// The `prot` argument describes the desired memory protection of the mapping
    /// (and must not conflict with the open mode of the file).
    /// It is either 0 or the bitwise OR of one or more of the following flags:
    ///
    /// - **`MmapProt::READ`**
    ///
    ///   Pages may be read
    ///
    /// - **`MmapProt::WRITE`**
    ///
    ///   Pages may be written
    ///
    /// - **`MmapProt::EXEC`**
    ///
    ///   Pages may be executed
    ///
    /// The `flags` argument determines whether updates to the mapping are visible to other processes mapping the same region,
    /// and whether updates are carried through to the underlying file.
    /// This behavior is determined by including exactly one of the following values:
    ///
    /// - **`MmapFlags::SHARED`**
    ///
    ///   Share this mapping. Updates to the mapping are visible to other processes mapping the same region,
    ///   and (in the case of file-backed mappings) are carried through to the underlying file.
    ///   (To precisely control when updates are carried through to the underlying file requires the use of `msync`,
    ///   which has not been implemented in zcore).
    ///
    /// - **`MmapFlags::PRIVATE`**
    ///
    ///   Create a private copy-on-write mapping.
    ///   Updates to the mapping are not visible to other processes mapping the same file,
    ///   and are not carried through to the underlying file.
    ///   It is unspecified whether changes made to the file after the `sys_mmap` call are visible in the mapped region.
    ///
    /// - **`MmapFlags::FIXED`**
    ///
    ///   Don't interpret `addr` as a hint: place the mapping at exactly that address.
    ///   `addr` must be suitably aligned:
    ///   for most architectures a multiple of the page size is sufficient;
    ///   however, some architectures may impose additional restrictions.
    ///   If the memory region specified by `addr` and `len` overlaps pages of any existing mapping(s),
    ///   then the overlapped part of the existing mapping(s) will be discarded.
    ///   If the specified address cannot be used, `sys_mmap` will fail.
    ///
    /// - **`MmapFlags::ANONYMOUS`**
    ///
    ///   The mapping is not backed by any file; its contents are initialized to zero.
    ///   Both `fd` and `offset` arguments are ignored.
    ///   The use of `MmapFlags::ANONYMOUS` in conjunction with `MmapFlags::SHARED`
    ///   causes an [`EINVAL`](LxError::EINVAL) to be returned.
    pub async fn sys_mmap(
        &self,
        addr: usize,
        len: usize,
        prot: usize,
        flags: usize,
        fd: FileDesc,
        offset: u64,
    ) -> SysResult {
        // `do_mmap`: a mapping born locked -- `MAP_LOCKED`, or any once
        // `mlockall(MCL_FUTURE)` is on -- needs `can_do_mlock()` for the
        // flag (`EPERM`) and room under `RLIMIT_MEMLOCK` (`EAGAIN`).
        let map_locked = flags & MAP_LOCKED != 0;
        let future = self.linux_process().with_mm_attrs(|a| a.lock_future);
        if len != 0 && (map_locked || future.is_some()) {
            if map_locked {
                self.may_lock_memory()?;
            }
            self.mlock_future_ok(roundup_pages(len))?;
        }
        let at = self.mmap_map(addr, len, prot, flags, fd, offset).await?;
        let end = at + roundup_pages(len);
        let lock = self.linux_process().with_mm_attrs(|a| {
            a.mapped(at, end, map_locked);
            a.locked.get(at)
        });
        // `mm_populate`: a locked mapping (not `MCL_ONFAULT`) and a
        // `MAP_POPULATE` one are faulted in now, what cannot be ignored.
        if lock == Some(LockKind::Locked) || flags & MAP_POPULATE != 0 {
            let _ = populate(&self.zircon_process().vmar(), at, end);
        }
        Ok(at)
    }

    /// [`Self::sys_mmap`] less what it does about locks.
    async fn mmap_map(
        &self,
        addr: usize,
        len: usize,
        prot: usize,
        flags: usize,
        fd: FileDesc,
        offset: u64,
    ) -> SysResult {
        let prot = MmapProt::from_bits_truncate(prot);
        // Linux's order: the offset's alignment (the arch `sys_mmap`), then
        // the descriptor (`ksys_mmap_pgoff`'s `fget`, `EBADF`), and only then
        // what `do_mmap` judges -- the length, the mapping type, the flags.
        // A bad fd used to lose to all of those.
        if !offset.is_multiple_of(PAGE_SIZE as u64) {
            return Err(LxError::EINVAL);
        }
        if flags & MMAP_ANONYMOUS == 0 {
            self.linux_process().get_open_file_like(fd)?;
        }
        let shared = mmap_shared(flags, flags & MMAP_ANONYMOUS != 0)?;
        shared_validate_flags(flags)?;
        // No hugepages here. `MAP_HUGETLB` is in `LEGACY_MAP_MASK` so
        // `MAP_SHARED_VALIDATE` does not refuse it, and `from_bits_truncate`
        // then dropped the bit and handed back a normal mapping — probes
        // that asked for huge pages thought they got them.
        mmap_no_hugetlb(flags)?;
        let flags = MmapFlags::from_bits_truncate(flags);
        info!(
            "mmap: addr={:#x}, size={:#x}, prot={:?}, flags={:?}, fd={:?}, offset={:#x}",
            addr, len, prot, flags, fd, offset
        );
        if let Err(e) = mmap_len_check(len) {
            // Log a refused length, zero (EINVAL) or over the cap (ENOMEM):
            // the early-return is the one mmap failure path with no other
            // trace, and a silently-rejected giant reservation (e.g. a JIT
            // engine's executable pool) otherwise looks like a spontaneous
            // userspace crash with nothing in the kernel log.
            //
            // `error!`, not `warn!`, and the same for every other failure
            // reported in this file: the shipped command line is
            // `LOG=error` (zCore/rboot.conf), so a `warn!` here is not a
            // quieter message -- it is no message. A whole round of chasing
            // Firefox's startup crash went past a possible allocation failure
            // for exactly that reason, with the kernel's own best diagnostic
            // written and switched off. A syscall that fails and takes a
            // process down is not a warning.
            if len == 0 {
                error!(
                    "mmap: rejecting a zero length with {:?} prot={:?} flags={:?} fd={:?}",
                    e, prot, flags, fd
                );
            } else {
                error!(
                    "mmap: rejecting len={:#x} over the cap {:#x} with {:?} prot={:?} flags={:?} fd={:?}",
                    len, MAX_MMAP_LEN, e, prot, flags, fd
                );
            }
            return Err(e);
        }
        // Linux UAPI: `len` is rounded UP to whole pages by the kernel for
        // mmap/munmap/mprotect; only `addr` must be page-aligned (and only
        // for MAP_FIXED). glibc's ld.so depends on this — its zero-fill
        // mmap passes the raw unaligned segment length, and our former
        // aligned-length requirement bounced it with EINVAL, killing every
        // glibc binary at load with "cannot map zero-fill pages" (musl
        // rounds in userspace, which hid the gap for years).
        let placement = mmap_placement(flags);
        if placement != Placement::Hint && !addr.is_multiple_of(PAGE_SIZE) {
            return Err(LxError::EINVAL);
        }
        let len = roundup_pages(len);
        // `offset` is the sixth raw machine word from userspace, and nothing
        // below treats it as anything but a trustworthy byte offset -- see
        // `validate_mmap_offset` for what that cost.
        let offset = validate_mmap_offset(offset, len, flags.contains(MmapFlags::ANONYMOUS))?;
        // hunter W^X: reject (or audit) simultaneously writable+executable maps.
        if !hunter::check_mmap(
            self.zircon_process().id(),
            prot.contains(MmapProt::WRITE),
            prot.contains(MmapProt::EXEC),
        ) {
            return Err(LxError::EACCES);
        }

        let proc = self.zircon_process();
        let pid = proc.id();
        let vmar = proc.vmar();
        // The ceiling this process may be placed under, asked of the process
        // and not of the call site. See `Syscall::task_max`.
        let task_max = self.task_max();
        // A `MAP_FIXED` or `MAP_FIXED_NOREPLACE` placement that does not fit
        // under the top of the address space is `ENOMEM`: Linux
        // `__get_unmapped_area` (mm/mmap.c), once `get_area()` has handed
        // the fixed address back unchanged, does `if (addr > TASK_SIZE -
        // len) return -ENOMEM;` before anything else judges it. The top is
        // the 32-bit ceiling for a 32-bit process and the end of the root
        // VMAR (this kernel's `TASK_SIZE`) otherwise. Asked here, and not
        // left to `map_ext_within`, because that is `zx_vmar_map`'s check
        // too, and Zircon's answer to a placement outside the VMAR is
        // `ZX_ERR_INVALID_ARGS`, which reaches a Linux program as `EINVAL`:
        // "your arguments are malformed", where Linux says "not here" and a
        // program probing downwards from the top tries lower.
        if placement != Placement::Hint
            && addr
                .checked_add(len)
                .is_none_or(|end| end > task_max.min(vmar.end_addr()))
        {
            error!(
                "mmap: rejecting a fixed placement addr={:#x} len={:#x} past the top {:#x} with ENOMEM",
                addr,
                len,
                task_max.min(vmar.end_addr())
            );
            return Err(LxError::ENOMEM);
        }
        let want_write = prot.contains(MmapProt::WRITE);

        // mmap_lock (see `LinuxProcess::aspace_lock`): every layout mutation
        // below runs under it, so a concurrent `fork` can never clone a
        // half-updated mapping list. Taken before any `inner` access (fd
        // lookups in the file-backed arm) — that is the global lock order.
        // The kernel heap in its reserve: have the OOM killer make room
        // and wait for it, before any lock is taken. Whether the mapping
        // may go in is still `mmap_heap_admit`'s answer, below, in the
        // order Linux gives its errors.
        self.wait_for_heap_room(MMAP_HEAP_COST).await;
        let _aspace = self.linux_process().aspace_lock().lock();
        // `MAP_FIXED_NOREPLACE` is placed like `MAP_FIXED` and replaces
        // nothing. The range is read under `aspace_lock`, which every layout
        // mutation holds (see above), so nothing can take the hole between
        // this answer and the mapping below.
        //
        // Only a range that IS inside this address space can be "already
        // taken": one that falls outside it is not EEXIST but a placement
        // failure, and `map_ext_min` reports that one a few lines down. Linux
        // orders it the same way -- `get_unmapped_area` runs first and the
        // EEXIST test after it.
        let in_vmar = addr >= vmar.addr()
            && addr
                .checked_add(len)
                .is_some_and(|end| end <= vmar.end_addr());
        if placement == Placement::FixedNoReplace && in_vmar && !vmar.range_is_free(addr, len) {
            return Err(LxError::EEXIST);
        }
        let overwrite = placement == Placement::Fixed;
        if overwrite {
            // hunter: the range is about to be replaced, so drop its W^X
            // writable-history. (The unmap itself now happens INSIDE
            // map_ext_min -- see `overwrite` below.)
            hunter::check_munmap(pid, addr, len);
        }
        // MAP_FIXED must be ATOMIC. This used to call vmar.unmap() here, before
        // trying to place the new mapping: the range was destroyed first, and
        // if the mapping then failed for any reason the process was simply left
        // without the memory it had -- mmap returned an error, userspace kept
        // its own view of the old allocation, and the next touch took a SIGSEGV
        // on an address with no mapping at all. Caught live: xfce4-session
        // faulting at 0x4db2000 with
        //   [vmar-unmapped-by] removed by mmap_fixed_preunmap of [0x4db2000, 0x4f7c000)
        //   [vmar-near] NO mapping within 0x20000 bytes -- never mapped
        // i.e. the pre-unmap ran and nothing replaced it. Linux never does
        // this: on MAP_FIXED failure the old mapping stays untouched.
        //
        // `map_ext_min`'s `overwrite` does the same removal under the SAME VMAR
        // lock, immediately before inserting the replacement, so the range is
        // never left destroyed-and-empty.
        //
        // A hint is read under `aspace_lock` too, so the range it found free
        // is still free when the mapping goes in.
        let vmar_offset = mmap_offset(placement, addr, len, &vmar, task_max);
        // What a `MAP_FIXED` replaces is not new to the address space, so
        // `RLIMIT_AS` counts only the rest (`count_vma_pages_range()`).
        let replaced = (placement == Placement::Fixed).then_some((addr, addr.saturating_add(len)));
        if flags.contains(MmapFlags::ANONYMOUS) {
            self.as_rlimit_allows(&vmar, len, replaced)?;
            if !self.heap_reserve_is_ours() {
                mmap_heap_admit(len)?;
            }
            let vmo = VmObject::new_paged(pages(len));
            // MAP_SHARED | MAP_ANONYMOUS: the region must be one object shared
            // with every future child, not a per-process copy. Without the
            // marker, fork privatized it and preforked pools (nginx, postgres,
            // any parent-child counter page) silently stopped sharing.
            if shared {
                vmo.set_share_on_fork();
            } else {
                // Only its mappings reach it: what they all let go of goes
                // back to the allocator (`VmObject::discard_unseen`).
                vmo.set_anon_private();
            }
            // Demand-page anonymous memory (`map_range = false`) instead of
            // committing a zero frame for every page up front. Linux mmap does
            // not commit anonymous pages until first touch, and some programs
            // rely on that: SpiderMonkey reserves ~1.1 GiB of `PROT_NONE` JIT
            // address space in a single call and only ever touches the slices
            // it turns into code — eagerly committing the whole reservation
            // would burn >1 GiB of RAM (and, before the cap was raised, OOM).
            // The permission ceiling is RXW so a later `mprotect` can raise a
            // slice to executable (JIT), matching the file-mapping path. Both
            // user- and kernel-mode faults on these pages resolve through
            // `Vmar::handle_page_fault`, so a lazily-mapped buffer handed to a
            // syscall (e.g. `read`) still faults in correctly on the kernel
            // store.
            let addr = vmar
                .map_ext_within(
                    vmar_offset,
                    vmo.clone(),
                    0,
                    vmo.len(),
                    MMUFlags::RXW | MMUFlags::USER,
                    prot.to_flags(),
                    overwrite,
                    false,
                    false,
                    MMAP_MIN_ADDR,
                    task_max,
                )
                .inspect_err(|e| {
                    error!(
                        "mmap(anon) FAILED: {:?} addr={:#x} len={:#x} prot={:?} flags={:?}",
                        e, addr, len, prot, flags
                    );
                })?;
            // hunter P3: remember a writable mapping so a later mprotect(EXEC)
            // over it is recognised as the two-step W^X bypass.
            hunter::record_mapping(pid, addr, len, want_write);
            verify_installed(&vmar, addr, len, "anon");
            Ok(addr)
        } else {
            let file_like = self.linux_process().get_open_file_like(fd)?;
            mmap_file_access(shared, want_write, file_like.flags())?;
            if let Ok(meta) = file_like.metadata() {
                file_mmap_ok(meta.type_, offset, len)?;
            }
            if !self.heap_reserve_is_ours() {
                mmap_heap_admit(len)?;
            }
            // After the descriptor's own errors, as in Linux, where `EBADF`
            // and `EACCES` come before `mmap_region()` looks at the limit.
            self.as_rlimit_allows(&vmar, len, replaced)?;
            // A device a process serves answers the mapping itself: its VMO,
            // where the window starts in it, and whether it is read-only.
            let served = served_map(&file_like, offset, len, shared, want_write)?;
            let served_read_only = served.as_ref().is_some_and(|s| s.2);
            // MAP_SHARED must hand every mapper of the file the SAME VmObject
            // (stores propagate between processes — the wl_shm pixel path);
            // MAP_PRIVATE keeps the per-call demand-paged snapshot.
            let (vmo, vmo_offset) = if let Some((vmo, at, _)) = served {
                if shared {
                    vmo.set_share_on_fork();
                }
                (vmo, at)
            } else if shared {
                let (vmo, off) = file_like
                    .get_vmo_shared(offset, len)
                    .inspect_err(|e| {
                        // Name the failing fd. `File` carries a path (the
                        // device/file node); anything else has none, which
                        // itself pins the kind.
                        let path = file_like
                            .downcast_ref::<linux_object::fs::File>()
                            .map(|f| f.path().clone())
                            .unwrap_or_else(|| alloc::string::String::from("<non-File FileLike>"));
                        // alsa-lib PROBES the mmap of a PCM's status (0x8000_0000)
                        // and control (0x8100_0000) pages, and on any failure
                        // sets `mmap_*_fallbacked` and drives the device through
                        // SNDRV_PCM_IOCTL_SYNC_PTR instead — which this kernel
                        // implements and PulseAudio plays through fine. So that
                        // ENOSYS is an EXPECTED, handled fallback, not a failure:
                        // log it at info so it stops reading as a compositor
                        // crash. Every other shared-mmap ENOSYS is still an error.
                        const PCM_MMAP_STATUS: usize = 0x8000_0000;
                        const PCM_MMAP_CONTROL: usize = 0x8100_0000;
                        let alsa_syncptr_probe = path.contains("/dev/snd/pcm")
                            && (offset == PCM_MMAP_STATUS || offset == PCM_MMAP_CONTROL);
                        if alsa_syncptr_probe {
                            info!(
                                "mmap(pcm status/control) unsupported (proc={} fd={:?} path={} offset={:#x}) — alsa-lib falls back to SYNC_PTR, expected",
                                self.zircon_process().name(),
                                fd,
                                path,
                                offset
                            );
                        } else {
                            error!(
                                "mmap(file,shared) get_vmo_shared FAILED: {:?} proc={} fd={:?} path={} offset={:#x} len={:#x}",
                                e,
                                self.zircon_process().name(),
                                fd,
                                path,
                                offset,
                                len
                            );
                        }
                    })?;
                // Same rule as anonymous MAP_SHARED: fork must share, not copy.
                vmo.set_share_on_fork();
                (vmo, off)
            } else {
                let vmo = file_like.get_vmo(offset, len).inspect_err(|e| {
                    error!(
                        "mmap(file) get_vmo FAILED: {:?} fd={:?} offset={:#x} len={:#x}",
                        e, fd, offset, len
                    );
                })?;
                (vmo, 0)
            };
            // Permission ceiling = full RXW: Linux lets mprotect raise a file
            // mapping to any R/W/X combination, and the dynamic linker relies on
            // it — ld.so mprotect()s a library's *executable* text segment to RW
            // to apply text relocations / DT_TEXTREL and to set up GNU_RELRO
            // (seen with libxul). A W^X-preserving ceiling that strips WRITE from
            // exec maps made that mprotect fail; the syscall layer then swallowed
            // the error, leaving GOT entries unrelocated (== 0) and Firefox
            // crashing on a store through a NULL pointer. W^X is still audited by
            // hunter::check_mprotect (Report mode by default) — it just isn't
            // enforced by capping the mapping here.
            let ceiling = MMUFlags::RXW | MMUFlags::USER;
            // `VM_MAYWRITE` (`do_mmap`): a shared mapping of a file not open
            // for writing can never become writable. Without this,
            // `mmap(PROT_READ, MAP_SHARED)` of a read-only fd and then
            // `mprotect(PROT_WRITE)` wrote straight into the file's page
            // cache -- the one `read(2)` and every `execve` of it borrow
            // from -- and on to disk: any user could rewrite `/usr/bin/su`.
            let ceiling = shared_file_ceiling(ceiling, shared, file_like.flags());
            // nv-mmap.c: a mapping the RM granted read-only (an NVIDIA open's)
            // is installed read-only whatever was asked, and can never be
            // made writable, so WRITE leaves the ceiling too.
            #[cfg(target_arch = "x86_64")]
            let (ceiling, prot) = if Self::nvidia_mmap_read_only(&file_like) {
                (ceiling - MMUFlags::WRITE, prot - MmapProt::WRITE)
            } else {
                (ceiling, prot)
            };
            // The same for a served device whose server handed a VMO it
            // may not write (`ServedOpen::map`).
            let (ceiling, prot) = if served_read_only {
                (ceiling - MMUFlags::WRITE, prot - MmapProt::WRITE)
            } else {
                (ceiling, prot)
            };
            // `seal_check_write` (mm/memfd.c, from `shmem_mmap`): a memfd
            // sealed against writes cannot be mapped shared and writable
            // (`EPERM`), and a shared mapping of it loses `VM_MAYWRITE`, so
            // `mprotect` cannot make it writable later (`EACCES`). Without
            // this a sealed buffer a receiver trusts could change under it.
            // An unsealed one that may be written is held as pending until
            // this mapping is in, so `F_SEAL_WRITE` cannot slip in between.
            let may_write = ceiling.contains(MMUFlags::WRITE);
            let memfd_map = match file_like.downcast_ref::<linux_object::fs::File>() {
                Some(f) if shared => Some(linux_object::fs::memfd_shared_map(
                    &f.inode(),
                    want_write,
                    may_write,
                )?),
                _ => None,
            };
            let ceiling = match memfd_map.as_ref().is_some_and(|m| m.write_sealed) {
                true => ceiling - MMUFlags::WRITE,
                false => ceiling,
            };
            // A Zircon VMO held by an fd (`HandleFd`): its handle's rights
            // are the ceiling, and a `prot` past them is `EACCES`, as for a
            // read-only file mapped shared and writable.
            let ceiling = match file_like
                .downcast_ref::<linux_object::fs::HandleFd>()
                .and_then(|h| h.map_ceiling())
            {
                Some(rights) if !rights.contains(prot.to_flags()) => {
                    return Err(LxError::EACCES);
                }
                Some(rights) => ceiling & rights,
                None => ceiling,
            };
            // Map without committing the range up front (`map_range = false`):
            // the VMO returned by `get_vmo` is demand-paged from the file, so its
            // pages are read in on the faults that first touch them. Eagerly
            // mapping the whole range here would defeat that and re-introduce the
            // full-file read that froze the machine on `perf` (libLLVM ~150 MiB).
            // For a shared full-file VMO the requested window starts at
            // `vmo_offset` inside it; snapshots bake the offset in and use 0.
            let map_len = file_map_len(len, vmo.len(), vmo_offset);
            let addr = if map_len < len {
                // The file cannot back the whole request (mmap past EOF, or a
                // PT_LOAD segment whose memsz exceeds its filesz). Linux STILL
                // maps the full `len`: the bytes past the file read as zero and
                // the region exists for its entire length. Mapping only
                // `map_len` -- which is what this did -- handed userspace a
                // region that ENDS EARLY. Nothing reports an error: mmap
                // returns success and the caller's own length, so the allocator
                // or loader happily uses the tail, and the first touch past the
                // truncation point takes a SIGSEGV with NOT_FOUND (no VmMapping
                // covers it). Observed as musl mallocng writing through the end
                // of a group, and every XFCE component dying that way.
                //
                // Reserve the full range with an anonymous VMO first, then
                // overwrite its head with the file window, so the tail is
                // demand-zero exactly like Linux.
                let anon = VmObject::new_paged(pages(len));
                let base = vmar
                    .map_ext_within(
                        vmar_offset,
                        anon,
                        0,
                        len,
                        ceiling,
                        prot.to_flags(),
                        overwrite,
                        false,
                        false,
                        MMAP_MIN_ADDR,
                        task_max,
                    )
                    .inspect_err(|e| {
                        error!(
                            "mmap(file) reserve FAILED: {:?} len={:#x} map_len={:#x}",
                            e, len, map_len
                        );
                    })?;
                vmar.map_ext_within(
                    Some(base - vmar.addr()),
                    vmo.clone(),
                    vmo_offset,
                    map_len,
                    ceiling,
                    prot.to_flags(),
                    true,
                    false,
                    false,
                    MMAP_MIN_ADDR,
                    task_max,
                )
                .inspect_err(|e| {
                    error!(
                        "mmap(file) overlay FAILED: {:?} base={:#x} map_len={:#x} vmo_len={:#x}",
                        e,
                        base,
                        map_len,
                        vmo.len()
                    );
                })?;
                base
            } else {
                vmar.map_ext_within(
                    vmar_offset,
                    vmo.clone(),
                    vmo_offset,
                    map_len,
                    ceiling,
                    prot.to_flags(),
                    overwrite,
                    false,
                    false,
                    MMAP_MIN_ADDR,
                    task_max,
                )
                .inspect_err(|e| {
                    error!(
                        "mmap(file) map_ext FAILED: {:?} addr={:#x} len={:#x} vmo_len={:#x} prot={:?} flags={:?} offset={:#x}",
                        e, addr, len, vmo.len(), prot, flags, offset
                    );
                })?
            };
            hunter::record_mapping(pid, addr, len, prot.contains(MmapProt::WRITE));
            verify_installed(&vmar, addr, len, "file");
            Ok(addr)
        }
    }

    /// The highest address this process may hold, as an offset into its
    /// VMAR: Linux's `TASK_SIZE`.
    ///
    /// Asked of the **process** and not of the call site, like every other
    /// width in this kernel (`in_compat_syscall()`): `mmap`, `mremap`, `brk`
    /// and `shmat` all place memory, and each of them gets the right ceiling
    /// without having to remember that a second ABI exists.
    ///
    /// `usize::MAX` for a native process is not a limit at all --- the VMAR
    /// clamps it to its own size --- which is deliberate: the native path's
    /// behaviour must not change, and the ceiling exists for the one ABI that
    /// cannot name an address above it. See `TASK_SIZE_32` above (spelled
    /// without a link because the constant is x86_64's).
    ///
    /// The VMAR takes its bounds as **offsets** into the region, and this is
    /// an absolute address. The two are the same number for a Linux process,
    /// whose VMAR starts at `USER_ASPACE_BASE == 0` --- which
    /// `linux_object::loader` asserts rather than assumes --- and that is
    /// already what [`MMAP_MIN_ADDR`] relies on.
    pub(crate) fn task_max(&self) -> usize {
        #[cfg(target_arch = "x86_64")]
        if self.linux_process().abi().is_32bit() {
            return TASK_SIZE_32;
        }
        usize::MAX
    }

    /// `may_expand_vm()` for `RLIMIT_AS`: whether this address space can take
    /// `grow` more bytes of mappings, net of the `[start, end)` that the same
    /// call frees (a `MAP_FIXED` or `MREMAP_FIXED` over mapped pages).
    ///
    /// What is counted is every mapping whole, committed or not -- the
    /// `VmSize` of `/proc/<pid>/status`, so a program that sizes its limit
    /// from that line gets what it measured. Unlimited, the usual case, costs
    /// one read of the limit; only a finite one walks the mappings.
    pub(crate) fn may_expand_vm(
        &self,
        vmar: &Arc<VmAddressRegion>,
        grow: usize,
        freed: Option<(usize, usize)>,
    ) -> bool {
        let limit = self
            .linux_process()
            .rlimit(RLIMIT_AS, None, false)
            .map(|l| l.cur)
            .unwrap_or(RLIM_INFINITY);
        if limit == RLIM_INFINITY {
            return true;
        }
        let freed = freed.map_or(0, |(start, end)| vmar.mapped_bytes_in(start, end));
        let mapped = vmar.mapped_bytes_in(0, usize::MAX) - freed;
        within_as_rlimit(mapped, grow, limit)
    }

    /// [`Self::may_expand_vm`] as `mmap(2)` answers it: `ENOMEM`.
    fn as_rlimit_allows(
        &self,
        vmar: &Arc<VmAddressRegion>,
        len: usize,
        replaced: Option<(usize, usize)>,
    ) -> LxResult<()> {
        if self.may_expand_vm(vmar, len, replaced) {
            return Ok(());
        }
        info!("mmap: {:#x} more bytes would pass RLIMIT_AS", len);
        Err(LxError::ENOMEM)
    }

    /// Change the location of the program break
    /// (see [linux man brk(2)](https://www.man7.org/linux/man-pages/man2/brk.2.html)).
    ///
    /// `sys_brk` sets the end of the process data segment (the program break) to `new_brk`.
    /// If `new_brk` is 0, the current break is returned unchanged (query mode).
    /// If `new_brk` is below the current break, the heap is shrunk and the freed pages are
    /// unmapped.  If `new_brk` is above the current break, new anonymous pages are mapped and
    /// the new break value is returned.
    /// On failure the current break is returned (Linux semantics: never returns -1).
    ///
    /// The initial program break is set during ELF loading (end of all loaded segments) and
    /// stored on the process via `LinuxProcess::set_brk`.  A value of 0 means not yet
    /// initialized (e.g. the process called `brk` before any ELF was loaded).
    pub fn sys_brk(&self, new_brk: usize) -> SysResult {
        // mmap_lock: brk grows/shrinks the heap mapping — a layout mutation.
        let _aspace = self.linux_process().aspace_lock().lock();
        // Reserve heap pages in 1 MiB chunks instead of issuing one VMO per
        // user-visible call. Glibc malloc typically calls `brk` in 4–32 KiB
        // increments, which the old code translated into a fresh VMO + VMAR
        // mapping each time — hundreds of VMAR entries for a single arena
        // and a corresponding bump in allocator / TLB-shootdown pressure.
        let proc = self.linux_process();
        let current_brk = proc.brk();
        // Lazy init: the loader populates `brk` directly before the first
        // sys_brk, so the mapped end matches it.
        let mapped_brk = {
            let m = proc.mapped_brk();
            if m == 0 {
                roundup_pages(current_brk)
            } else {
                m
            }
        };
        info!(
            "brk: new_brk={:#x}, current_brk={:#x}, mapped_brk={:#x}",
            new_brk, current_brk, mapped_brk
        );

        // brk(0) → return current break unchanged (query).
        if new_brk == 0 {
            return Ok(current_brk);
        }

        let vmar = self.zircon_process().vmar();

        // Below where the heap starts is not a shrink, it is a bad argument,
        // and Linux answers it by returning the old break (`if (brk <
        // mm->start_brk) goto out;`). Without this the shrink branch below
        // accepts it and moves the break into the middle of the loaded image,
        // so the next grow tries to map over the program's own text: the
        // `/oscomp/brk` case does exactly that, because it prints and
        // round-trips the break through a 32-bit int and the heap base is a
        // round power of two whose low 32 bits are zero.
        // `check_data_rlimit()`, and Linux runs it before the "same page"
        // shortcut, so it governs every break the caller names and not only a
        // grow that reaches for new pages. `RLIMIT_DATA` was stored, reported
        // back by `prlimit64`, and enforced nowhere: `ulimit -d` was a number
        // the shell could set and the kernel ignored, so the malloc-failure
        // path of everything run under it -- a CI budget, a fuzzer, a
        // `ulimit`-sandboxed script -- never once fired.
        let data_rlimit = proc
            .rlimit(RLIMIT_DATA, None, false)
            .map(|l| l.cur)
            .unwrap_or(RLIM_INFINITY);
        // The heap base is the process's own, not a 64-bit one: a 32-bit
        // process's heap starts a quarter of the way up ITS address space (1
        // GiB), and asking for the 64-bit answer here put it at 32 TiB. Every
        // break an i386 program can even name is below that, so `brk_target`
        // read each one as "below where the heap starts" and `brk` handed back
        // the old break for ever: a malloc that grows the heap through `brk`
        // never grew it once. Same `in_compat_syscall()` rule as the ceiling
        // below --- ask the process.
        let heap = heap_base_for(&vmar, proc.abi());
        if !brk_within_data_rlimit(new_brk, heap, data_rlimit) {
            info!(
                "brk: {:#x} would take the data segment past RLIMIT_DATA ({}), keeping {:#x}",
                new_brk, data_rlimit, current_brk
            );
            return Ok(current_brk);
        }
        // And past the end of the address space this process can name. The
        // heap is the third place a 32-bit program can be handed memory it
        // cannot reach (`mmap` and `mremap` are the other two); here the
        // break would simply walk off the top. Keeping the old break rather
        // than answering an errno is what Linux does for a `brk` it will not
        // grant, and what the two refusals around this one already do.
        let task_max = self.task_max();
        if new_brk > task_max {
            info!(
                "brk: {:#x} is past the top of a {}-bit address space ({:#x}), keeping {:#x}",
                new_brk,
                if task_max == usize::MAX { 64 } else { 32 },
                task_max,
                current_brk
            );
            return Ok(current_brk);
        }
        let Some(plan) = brk_plan(new_brk, current_brk, heap) else {
            info!(
                "brk: {:#x} is not a break this address space can take, keeping {:#x}",
                new_brk, current_brk
            );
            return Ok(current_brk);
        };
        // The break the caller asked for is what is stored and returned
        // (`mm->brk = brk; return brk;`); only the mapping is page-aligned.
        // Storing the aligned one made `sbrk(100)` move the break by 4096.
        let new_brk_aligned = plan.mapped_end;

        match plan.moved {
            BrkMove::Shrink => {
                // Shrink: unmap what the break no longer covers, as
                // `__do_sys_brk` does (`do_vmi_align_munmap(..., newbrk,
                // oldbrk, ...)`). Keeping the pages mapped "to reuse them on
                // the next grow" is what this did before, and it is wrong for
                // a reason that has nothing to do with the address space:
                // memory a program gets from `brk` HAS to read as zero, and
                // the only thing that makes it so is that the unmap threw the
                // pages away.
                //
                // glibc's `calloc` depends on exactly that. Under
                // `MORECORE_CLEARS` it clears only the part of the block that
                // came from the OLD top chunk --
                //
                //     if (p == oldtop && csz > oldtopsize) csz = oldtopsize;
                //
                // -- and leaves the freshly-`sbrk`ed tail alone, because the
                // kernel is supposed to have zeroed it. With the pages kept,
                // that tail came back holding the program's own freed heap:
                // `calloc` returning non-zero memory, which is a bug nobody
                // debugs in the allocator. And glibc DOES shrink the break --
                // `systrim()` calls `MORECORE(-extra)` from `free()` whenever
                // the top chunk passes the 128 KiB trim threshold -- so
                // "glibc essentially never shrinks brk" was the part that was
                // not true.
                //
                // The unmap covers everything above the new break, the
                // reserved-ahead chunk included: that is the only way the
                // next grow reaches `map_at` and gets fresh pages. If it
                // fails the reservation stays where it was, so `mapped_brk`
                // only moves down when it really moved.
                let pages_released = if mapped_brk > plan.mapped_end {
                    match vmar.unmap_why(
                        plan.mapped_end,
                        mapped_brk - plan.mapped_end,
                        "sys_brk shrink",
                    ) {
                        Ok(()) => {
                            proc.set_mapped_brk(plan.mapped_end);
                            proc.with_mm_attrs(|a| a.unmapped(plan.mapped_end, mapped_brk));
                            true
                        }
                        Err(e) => {
                            warn!(
                                "brk: shrink to {:#x} could not unmap [{:#x}, {:#x}): {:?}, \
                                 keeping {:#x}",
                                plan.brk, plan.mapped_end, mapped_brk, e, current_brk
                            );
                            false
                        }
                    }
                } else {
                    // Nothing above the new break was mapped, so there is
                    // nothing to release and the shrink stands.
                    true
                };
                let brk = shrunk_brk(plan.brk, current_brk, pages_released);
                proc.set_brk(brk);
                info!("brk: shrunk to {:#x}", brk);
                return Ok(brk);
            }
            BrkMove::WithinPage => {
                // Same last page as before: bookkeeping only.
                proc.set_brk(plan.brk);
                return Ok(plan.brk);
            }
            BrkMove::Grow => {}
        }
        // Inside the already-reserved heap region — bookkeeping only.
        if new_brk_aligned <= mapped_brk {
            proc.set_brk(plan.brk);
            info!(
                "brk: extended to {:#x} (within reserved mapping up to {:#x})",
                plan.brk, mapped_brk
            );
            return Ok(plan.brk);
        }
        // Extend the mapping. Round the request up to BRK_CHUNK so a
        // burst of small grows is satisfied by a single map_at.
        let want = new_brk_aligned - mapped_brk;
        let size = want
            .checked_next_multiple_of(BRK_CHUNK)
            .unwrap_or(want)
            .max(BRK_CHUNK);
        if size > MAX_MMAP_LEN {
            return Ok(current_brk);
        }
        let flags = MMUFlags::READ | MMUFlags::WRITE | MMUFlags::USER;
        // Reserving ahead is only an optimization, so it must never cost a
        // grow that would otherwise have fit. The rounded-up chunk can run
        // into whatever the loader placed after the heap -- glibc's first
        // brk on Firefox asked for a few KiB, got rounded to 1 MiB, and hit
        // the next mapping -- so on failure fall back to the exact amount
        // asked for. Linux reserves nothing ahead and never has this
        // problem; this keeps the batching and its failure mode both.
        let mut last_err = None;
        for size in [size, roundup_pages(want)] {
            // The reservation runs AHEAD of the break, so it is one more
            // place a 32-bit process's address space can be left behind: the
            // break itself is bounded above, but rounding the growth up to
            // `BRK_CHUNK` maps a megabyte past it, which for a break near the
            // top is memory above 4 GiB. Skipping the chunk leaves the exact
            // growth below to be tried, which is the same fallback a chunk
            // that runs into a neighbour already takes.
            match mapped_brk.checked_add(size) {
                Some(end) if end <= task_max => {}
                _ => {
                    info!(
                        "brk: reserving {:#x} from {:#x} would pass the top of \
                         the address space ({:#x})",
                        size, mapped_brk, task_max
                    );
                    continue;
                }
            }
            // `RLIMIT_AS` (`may_expand_vm()` in `do_brk_flags()`): a chunk
            // the limit has no room for falls back to the exact amount, and
            // that one failing keeps the old break.
            if !self.may_expand_vm(&vmar, size, None) {
                info!(
                    "brk: {:#x} more bytes would pass RLIMIT_AS, keeping {:#x}",
                    size, current_brk
                );
                continue;
            }
            let vmo = VmObject::new_paged(pages(size));
            // `map_at` takes an offset into the VMAR, not an address:
            // `addr()` is 0 for a bare-metal user address space but not for
            // the window a libos process gets, where passing the absolute
            // break made every growth INVALID_ARGS. Same conversion
            // `sys_mmap` does for MAP_FIXED.
            match vmar.map_at(mapped_brk - vmar.addr(), vmo, 0, size, flags) {
                Ok(_) => {
                    let new_mapped_brk = mapped_brk + size;
                    proc.set_brk(plan.brk);
                    proc.set_mapped_brk(new_mapped_brk);
                    info!(
                        "brk: extended to {:#x}, mapping reserved up to {:#x}",
                        plan.brk, new_mapped_brk
                    );
                    return Ok(plan.brk);
                }
                Err(e) => last_err = Some((size, e)),
            }
        }
        if let Some((size, e)) = last_err {
            error!(
                "brk: failed to map {:#x} bytes at {:#x}: {:?}",
                size, mapped_brk, e
            );
        }
        // Return current break on failure (Linux semantics).
        Ok(current_brk)
    }

    /// Set protection on a region of memory
    /// (see [linux man mprotect(2)](https://www.man7.org/linux/man-pages/man2/mprotect.2.html)).
    ///
    /// `sys_mprotect` changes the access protections for the calling process's memory pages
    /// containing any part of the address range in the interval `[addr, addr+len-1]`.
    /// `addr` must be aligned to a page boundary.
    ///
    /// If the calling process tries to access memory in a manner that violates the protections,
    /// then the kernel generates a SIGSEGV signal for the process.
    ///
    /// `prot` is a combination of the following access flags:
    /// 0 or a bitwise-or of the other values in the following list:
    ///
    /// - **`MmapProt::READ`**
    ///
    ///   The memory can be read.
    ///
    /// - **`MmapProt::WRITE`**
    ///
    ///   The memory can be modified.
    ///
    /// - **`MmapProt::EXEC`**
    ///
    ///   The memory can be executed.
    ///
    /// If `prot` is 0, the memory cannot be accessed at all.
    pub fn sys_mprotect(&self, addr: usize, len: usize, prot: usize) -> SysResult {
        // mmap_lock: mprotect SPLITS mappings (`cut`) — the exact mutation
        // that, racing a fork's copy loop, gave the child an address space
        // that never existed (llvmpipe's W^X churn vs the Xwayland fork).
        let _aspace = self.linux_process().aspace_lock().lock();
        info!(
            "mprotect: addr={:#x}, size={:#x}, prot={:#x}",
            addr, len, prot
        );
        // `do_mprotect_pkey` in its order: both grow bits, the address, an
        // empty range (0) and one that wraps (ENOMEM), and only then the
        // protection bits themselves (`arch_validate_prot`). They used to
        // be judged first, so `mprotect(p, 0, junk)` was EINVAL.
        if prot & PROT_GROWSDOWN != 0 && prot & PROT_GROWSUP != 0 {
            return Err(LxError::EINVAL);
        }
        // Linux UAPI: addr must be page-aligned; len is rounded up to pages.
        let Some(len) = mprotect_args(addr, len)? else {
            // `if (!len) return 0;` (mm/mprotect.c), before Linux has looked at
            // a single VMA. Falling through instead reached
            // `VmAddressRegion::protect`, which refuses a zero length, so an
            // empty `mprotect` logged an INCOMPLETE-transition error -- and
            // under W^X enforcement answered `EINVAL`.
            return Ok(0);
        };
        let prot = mprotect_prot(prot)?;
        // hunter W^X: reject (or audit) transitions to writable+executable,
        // including the two-step mmap(W)-then-mprotect(X) bypass (it tracks the
        // ever-writable history of this exact range).
        let pid = self.zircon_process().id();
        if !hunter::check_mprotect(
            pid,
            addr,
            len,
            prot.contains(MmapProt::WRITE),
            prot.contains(MmapProt::EXEC),
        ) {
            return Err(LxError::EACCES);
        }
        let proc = self.zircon_process();
        let vmar = proc.vmar();
        let flags = prot.to_flags();
        // Attempt the real permission change. Normally a range that overlaps
        // sub-regions (Zircon's protect() restriction) is treated as a benign
        // no-op. But under W^X *enforcement* a failed *narrowing* that leaves
        // pages more permissive than requested would be a silent bypass, so we
        // surface the error instead of swallowing it.
        match vmar.protect(addr, len, flags) {
            Ok(()) => Ok(0),
            Err(e) => {
                // Never return success on a failed protect. Swallowing the
                // error told SpiderMonkey/Firefox their mprotect(RX) worked
                // when part (or all) of the range still lacked EXECUTE, and
                // the next indirect call instruction-fetched a non-executable
                // page. Surface the real failure: NOT_FOUND → ENOMEM (Linux
                // for a hole in the range), ACCESS_DENIED → EACCES, else EINVAL.
                error!(
                    "mprotect: addr={:#x} len={:#x} flags={:?} → {:?}",
                    addr, len, flags, e
                );
                Err(match e {
                    zircon_object::ZxError::NOT_FOUND => LxError::ENOMEM,
                    zircon_object::ZxError::ACCESS_DENIED => LxError::EACCES,
                    zircon_object::ZxError::INVALID_ARGS => LxError::EINVAL,
                    _ => LxError::EINVAL,
                })
            }
        }
    }

    /// Unmap files or devices into memory
    /// (see [linux man munmap(2)](https://www.man7.org/linux/man-pages/man2/munmap.2.html)).
    ///
    /// Deletes the mappings for the specified address range, and causes further references to addresses
    /// within the range to generate invalid memory references.
    ///
    /// The `sys_munmap` system call deletes the mappings for the specified address range,
    /// and causes further references to addresses within the range to generate invalid memory references.
    /// The region is also automatically unmapped when the process is terminated.
    /// On the other hand, closing the file descriptor does not unmap the region.
    ///
    /// Both `addr` and `len` must be aligned to the page size, additionally, `len` must greater than 0.
    /// Otherwise, an [`EINVAL`](LxError::EINVAL) is returned.
    pub fn sys_munmap(&self, addr: usize, len: usize) -> SysResult {
        // mmap_lock: removal is a layout mutation (see sys_mmap).
        let _aspace = self.linux_process().aspace_lock().lock();
        info!("munmap: addr={:#x}, size={:#x}", addr, len);
        // Linux UAPI: addr must be page-aligned; len is rounded up to pages.
        let len = munmap_args(addr, len)?;
        let proc = self.thread.proc();
        // hunter P3: the range is gone, so drop its W^X writable-history.
        hunter::check_munmap(proc.id(), addr, len);
        let vmar = proc.vmar();
        // Tagged so the fault dump can tell a real userspace munmap apart
        // from MAP_FIXED's pre-unmap. Two giant unmaps were seen destroying
        // live memory: [0x23cb000,0x4f7e000) (~44 MiB) and
        // [0x23e3000,0x3c3e000) (~24 MiB), the second starting exactly at the
        // address mallocng had just been handed by mmap.
        vmar.unmap_why(addr, len, "sys_munmap")?;
        self.linux_process()
            .with_mm_attrs(|a| a.unmapped(addr, addr + len));
        Ok(0)
    }

    /// `mremap` with an `old_len` of zero: a second mapping, `new_len` long,
    /// of the same shared object from where `old_addr` maps it, the first
    /// left as it is. Only a shared mapping may be duplicated (`EINVAL`
    /// otherwise); with no `MREMAP_MAYMOVE` there is nowhere to put it
    /// (`ENOMEM`).
    fn mremap_duplicate(
        &self,
        old_addr: usize,
        new_len: usize,
        may_move: bool,
        fixed: Option<usize>,
    ) -> SysResult {
        if !old_addr.is_multiple_of(PAGE_SIZE) {
            return Err(LxError::EINVAL);
        }
        let new_len = match user_range(0, new_len) {
            UserRange::Pages(len) => len,
            _ => return Err(LxError::EINVAL),
        };
        if let Some(to) = fixed {
            if !to.is_multiple_of(PAGE_SIZE) {
                return Err(LxError::EINVAL);
            }
        }
        let proc = self.zircon_process();
        let vmar = proc.vmar();
        // `mremap_to`: what is at the destination goes first, and only then
        // is the source looked up, so a copy onto the source unmaps it and
        // then finds nothing there (`EFAULT`).
        if let Some(to) = fixed {
            if to < MMAP_MIN_ADDR
                || to
                    .checked_add(new_len)
                    .is_none_or(|end| end > self.task_max())
            {
                return Err(LxError::EINVAL);
            }
            let _ = vmar.unmap_why(to, new_len, "mremap_dup_dest");
            self.linux_process()
                .with_mm_attrs(|a| a.unmapped(to, to + new_len));
        }
        let mapping = vmar.find_mapping(old_addr).ok_or(LxError::EFAULT)?;
        let (vmo, vmo_offset, _, ceiling) = mapping.vmo_span(old_addr).ok_or(LxError::EFAULT)?;
        if !vmo.is_shared_object() {
            return Err(LxError::EINVAL);
        }
        if !may_move {
            return Err(LxError::ENOMEM);
        }
        let flags = mapping.get_flags(old_addr).map_err(|_| LxError::EFAULT)?;
        let freed = fixed.map(|to| (to, to.saturating_add(new_len)));
        if !self.may_expand_vm(&vmar, new_len, freed) {
            return Err(LxError::ENOMEM);
        }
        let len = new_len.min(vmo.len().saturating_sub(vmo_offset));
        if len == 0 {
            return Err(LxError::ENOMEM);
        }
        let ret = vmar
            .map_ext_within(
                fixed.map(|to| to - vmar.addr()),
                vmo,
                vmo_offset,
                len,
                ceiling,
                flags,
                fixed.is_some(),
                false,
                false,
                MMAP_MIN_ADDR,
                self.task_max(),
            )
            .map_err(|_| LxError::ENOMEM)?;
        self.linux_process()
            .with_mm_attrs(|a| a.mapped(ret, ret + len, false));
        hunter::record_mapping(proc.id(), ret, len, flags.contains(MMUFlags::WRITE));
        Ok(ret)
    }

    /// Remap a virtual memory address
    /// (see [linux man mremap(2)](https://www.man7.org/linux/man-pages/man2/mremap.2.html)).
    ///
    /// Expands or shrinks the mapping containing `[old_addr, old_addr+old_len)`,
    /// moving it when the space after it is taken (only if `MREMAP_MAYMOVE` is
    /// set, else `ENOMEM`) or to the exact address in `new_addr` with
    /// `MREMAP_FIXED`. Contents are preserved: the kernel re-maps the same
    /// backing object at the new range, and pages added by growth read back as
    /// zero. This is the allocator fast-path (musl and glibc `realloc` try
    /// mremap first for large chunks), so answering it for real — instead of the
    /// former unconditional `ENOMEM` — saves a malloc+memcpy+free per grow.
    ///
    /// `MREMAP_DONTUNMAP` (Linux ≥ 5.7) is not supported and returns `EINVAL`,
    /// which is exactly what a pre-5.7 kernel says.
    pub fn sys_mremap(
        &self,
        old_addr: usize,
        old_len: usize,
        new_len: usize,
        flags: usize,
        new_addr: usize,
    ) -> SysResult {
        // mmap_lock: remap moves/resizes mappings (see sys_mmap).
        let _aspace = self.linux_process().aspace_lock().lock();
        info!(
            "mremap: old_addr={:#x}, old_len={:#x}, new_len={:#x}, flags={:#x}, new_addr={:#x}",
            old_addr, old_len, new_len, flags, new_addr
        );
        let (may_move, at_new_addr) = mremap_flags(flags)?;
        if old_len == 0 {
            return self.mremap_duplicate(
                old_addr,
                new_len,
                may_move,
                at_new_addr.then_some(new_addr),
            );
        }
        // Linux: old_addr must be page-aligned; lengths round up to pages. A
        // zero old_len (the MAP_SHARED duplication trick) is not supported.
        // `mremap_args` has already bounded `new_len` against the whole address
        // space (it is not anchored anywhere yet, so that is the only bound
        // there is). A `new_len > MAX_MMAP_LEN` test stood here as well, and it
        // meant something only while `MAX_MMAP_LEN` was an arbitrary number
        // BELOW the address space; now that it is the address space, the two
        // refuse exactly the same lengths and the second one can never fire.
        let (old_len, new_len) = mremap_args(old_addr, old_len, new_len, at_new_addr)?;

        let proc = self.zircon_process();
        let pid = proc.id();
        let vmar = proc.vmar();
        // Whether the range was ever writable, for hunter's W^X history on the
        // range the pages land in. Read before the move invalidates old_addr.
        let writable = vmar
            .find_mapping(old_addr)
            .and_then(|m| m.get_flags(old_addr).ok())
            .map(|f| f.contains(MMUFlags::WRITE))
            .unwrap_or(true);
        let fixed = at_new_addr.then_some(new_addr);
        // `vma_to_resize()`: a locked range grows only as far as
        // `RLIMIT_MEMLOCK` lets it (`mlock_future_ok`), `EAGAIN` past it.
        let was_locked = self
            .linux_process()
            .with_mm_attrs(|a| a.locked.get(old_addr));
        if was_locked.is_some() && new_len > old_len {
            self.mlock_future_ok(new_len - old_len)?;
        }
        // `RLIMIT_AS` (`vma_to_resize()`): a grow adds `new_len - old_len`,
        // and a move to a fixed address first frees what was mapped there.
        // A destination over the old range is `EINVAL`, and `remap` says so.
        let freed = fixed
            .map(|to| (to, to.saturating_add(new_len)))
            .filter(|&(to, end)| end <= old_addr || to >= old_addr + old_len);
        if new_len > old_len && !self.may_expand_vm(&vmar, new_len - old_len, freed) {
            info!(
                "mremap: growing {:#x} by {:#x} would pass RLIMIT_AS",
                old_addr,
                new_len - old_len
            );
            return Err(LxError::ENOMEM);
        }
        let ret = vmar
            .remap_within(
                old_addr,
                old_len,
                new_len,
                may_move,
                fixed,
                MMAP_MIN_ADDR,
                self.task_max(),
            )
            .map_err(|e| match e {
                zircon_object::ZxError::NOT_FOUND => LxError::EFAULT,
                zircon_object::ZxError::INVALID_ARGS => LxError::EINVAL,
                _ => LxError::ENOMEM,
            })?;
        self.linux_process()
            .with_mm_attrs(|a| a.moved(old_addr, old_len, ret, new_len));
        if was_locked == Some(LockKind::Locked) && new_len > old_len {
            // `mremap`'s `mm_populate(new_addr + old_len, new_len - old_len)`.
            let _ = populate(&vmar, ret + old_len, ret + new_len);
        }
        if ret == old_addr {
            // Resized in place: retire the dropped tail from hunter's history or
            // record the grown one, depending on the direction.
            if new_len < old_len {
                hunter::check_munmap(pid, old_addr + new_len, old_len - new_len);
            } else if new_len > old_len {
                hunter::record_mapping(pid, old_addr + old_len, new_len - old_len, writable);
            }
        } else {
            hunter::check_munmap(pid, old_addr, old_len);
            hunter::record_mapping(pid, ret, new_len, writable);
        }
        Ok(ret)
    }

    /// Synchronize a file with a memory map
    /// (see [linux man msync(2)](https://www.man7.org/linux/man-pages/man2/msync.2.html)).
    ///
    /// Argument checking follows the man page exactly (`EINVAL` for a misaligned
    /// address, unknown flags or `MS_SYNC|MS_ASYNC` together; `ENOMEM` when the
    /// range touches unmapped pages). Shared file mappings then flush committed
    /// pages back to their inode ([`linux_object::fs::sync_shared_file_vmo`]) so
    /// SQLite / Firefox profile writes survive past eviction — Stage A writeback.
    pub fn sys_msync(&self, addr: usize, len: usize, flags: usize) -> SysResult {
        info!(
            "msync: addr={:#x}, len={:#x}, flags={:#x}",
            addr, len, flags
        );
        let Some(len) = msync_args(addr, len, flags)? else {
            return Ok(0);
        };
        // `MS_INVALIDATE` over a locked page is `EBUSY`: the page cannot be
        // dropped (`if ((flags & MS_INVALIDATE) && (vma->vm_flags &
        // VM_LOCKED))`).
        if flags & MS_INVALIDATE != 0
            && self
                .linux_process()
                .with_mm_attrs(|a| a.locked.any_in(addr, addr + len))
        {
            return Err(LxError::EBUSY);
        }
        // `msync_args` proved this sum fits. It used to be
        // `addr + roundup_pages(len)`: for a `len` in the last page of the
        // address space the round-up wrapped to zero and the walk below ran
        // zero times, so `msync(p, -1, MS_SYNC)` reported success over a range
        // it never looked at; for a `len` just below that the sum itself
        // wrapped, to an `end` under `addr`, with the same result.
        let vmar = self.zircon_process().vmar();
        walk_mapped_msync(&vmar, addr, addr + len)
    }

    /// Determine whether pages are resident in memory
    /// (see [linux man mincore(2)](https://www.man7.org/linux/man-pages/man2/mincore.2.html)).
    ///
    /// Writes one byte per page into `vec`; bit 0 set means the page is resident.
    /// Residency is answered from the page table: a demand-paged page that has
    /// never been touched has no PTE and reports non-resident, exactly the
    /// distinction Linux draws. `ENOMEM` when the range includes unmapped pages,
    /// which some allocators use to probe address-space layout.
    pub fn sys_mincore(&self, addr: usize, len: usize, vec: UserOutPtr<u8>) -> SysResult {
        info!("mincore: addr={:#x}, len={:#x}", addr, len);
        let pages_count = mincore_args(addr, len)?;
        let vmar = self.zircon_process().vmar();
        // A page of kernel buffer at a time, which is what `__get_free_page`
        // in `mm/mincore.c` gives `do_mincore` and the reason Linux answers
        // this syscall in chunks at all. The one-shot version reserved
        // `pages.min(PAGE_SIZE)` and then pushed `pages` bytes into it, so the
        // cap was on the reservation and not on the Vec: `MAX_MMAP_LEN` allows
        // a 64 GiB anonymous mapping, and one `mincore` over it grew a 16 MiB
        // kernel allocation inside the syscall. Several such mappings scale
        // it linearly, out of a fixed kernel heap.
        let mut written = 0;
        while written < pages_count {
            let chunk = (pages_count - written).min(MINCORE_CHUNK_PAGES);
            let residency = mincore_residency(&vmar, addr + written * PAGE_SIZE, chunk)?;
            vec.add(written).write_array(&residency)?;
            written += chunk;
        }
        Ok(0)
    }

    /// Lock part of the calling process's memory into RAM (see mlock(2) and
    /// Documentation/mm/unevictable-lru.rst).
    ///
    /// This kernel has no swap and never evicts anonymous pages; the lock
    /// is recorded and the pages faulted in (see [`Self::do_mlock`]).
    pub fn sys_mlock(&self, addr: usize, len: usize) -> SysResult {
        info!("mlock: addr={:#x}, len={:#x}", addr, len);
        self.do_mlock(addr, len, LockKind::Locked)
    }

    /// `do_mlock`: lock `[addr, addr + len)` as `kind` says.
    ///
    /// What was asked counts against `RLIMIT_MEMLOCK` together with what is
    /// locked already, less what of it is in the range (`ENOMEM` past it
    /// without `CAP_IPC_LOCK`). The mapped ranges up to the first hole are
    /// marked locked (`apply_vma_lock_flags`), a hole is `ENOMEM`, and a
    /// `MLOCK_ONFAULT`-less lock then faults every page in (`__mm_populate`):
    /// a page that cannot be, a `PROT_NONE` one, is `ENOMEM` with the range
    /// still locked. No page here is ever evicted, so the lock keeps nothing
    /// else from happening to it; what it changes is what `msync`, `madvise`,
    /// `mremap`, `mincore` and `/proc` report and allow.
    fn do_mlock(&self, addr: usize, len: usize, kind: LockKind) -> SysResult {
        self.may_lock_memory()?;
        let Some((start, end)) = mlock_args(addr, len)? else {
            return Ok(0);
        };
        let proc = self.linux_process();
        let limit = proc.rlimit(RLIMIT_MEMLOCK, None, false)?;
        let (total, here) =
            proc.with_mm_attrs(|a| (a.locked.total(), a.locked.bytes_in(start, end)));
        mlock_within_limit(
            (end - start + total - here) / PAGE_SIZE,
            limit.cur,
            proc.capable(CAP_IPC_LOCK),
        )?;
        let vmar = self.zircon_process().vmar();
        let (mapped_end, hole) = {
            let _aspace = proc.aspace_lock().lock();
            let (mapped_end, hole) = mapped_prefix(&vmar, start, end);
            proc.with_mm_attrs(|a| a.locked.set(start, mapped_end, Some(kind)));
            (mapped_end, hole)
        };
        if hole {
            return Err(LxError::ENOMEM);
        }
        if kind == LockKind::Locked {
            populate(&vmar, start, mapped_end)?;
        }
        Ok(0)
    }

    /// `mlock_future_ok`: whether `bytes` more of locked memory fit under
    /// `RLIMIT_MEMLOCK`, for a mapping that will be born locked -- `EAGAIN`
    /// when they do not and the caller lacks `CAP_IPC_LOCK`.
    fn mlock_future_ok(&self, bytes: usize) -> LxResult<()> {
        let proc = self.linux_process();
        if proc.capable(CAP_IPC_LOCK) {
            return Ok(());
        }
        let limit = proc.rlimit(RLIMIT_MEMLOCK, None, false)?;
        let locked = proc.with_mm_attrs(|a| a.locked.total());
        if ((locked + bytes) / PAGE_SIZE) as u64 <= limit.cur / PAGE_SIZE as u64 {
            Ok(())
        } else {
            Err(LxError::EAGAIN)
        }
    }

    /// `can_do_mlock()`, asked before anything else `mlock`, `mlock2` and
    /// `mlockall` look at but their flags: `EPERM` for a caller with neither
    /// `CAP_IPC_LOCK` nor an `RLIMIT_MEMLOCK` above 0 (open_posix
    /// `mlock/12-1`, `mlockall/15-1`).
    fn may_lock_memory(&self) -> LxResult<()> {
        let proc = self.linux_process();
        let limit = proc.rlimit(RLIMIT_MEMLOCK, None, false)?;
        mlock_permitted(limit.cur, proc.capable(CAP_IPC_LOCK))
    }

    /// `mlock2` = mlock plus a `flags` word; the only defined flag is
    /// `MLOCK_ONFAULT` (see mlock2(2)), which locks without faulting in.
    pub fn sys_mlock2(&self, addr: usize, len: usize, flags: usize) -> SysResult {
        info!(
            "mlock2: addr={:#x}, len={:#x}, flags={:#x}",
            addr, len, flags
        );
        mlock2_flags(flags)?;
        let kind = if flags & MLOCK_ONFAULT != 0 {
            LockKind::OnFault
        } else {
            LockKind::Locked
        };
        self.do_mlock(addr, len, kind)
    }

    /// Unlock previously locked pages (see mlock(2)); range rules match
    /// `sys_mlock`, and the mapped part before a hole is unlocked.
    pub fn sys_munlock(&self, addr: usize, len: usize) -> SysResult {
        info!("munlock: addr={:#x}, len={:#x}", addr, len);
        let Some((start, end)) = mlock_args(addr, len)? else {
            return Ok(0);
        };
        let proc = self.linux_process();
        let vmar = self.zircon_process().vmar();
        let _aspace = proc.aspace_lock().lock();
        let (mapped_end, hole) = mapped_prefix(&vmar, start, end);
        proc.with_mm_attrs(|a| a.locked.set(start, mapped_end, None));
        if hole {
            return Err(LxError::ENOMEM);
        }
        Ok(0)
    }

    /// Lock the whole address space (see mlockall(2)): `MCL_CURRENT` locks
    /// every mapping there is, `ENOMEM` when they are more than
    /// `RLIMIT_MEMLOCK` and the caller lacks `CAP_IPC_LOCK`; `MCL_FUTURE`
    /// makes every later one born locked, and its absence stops that;
    /// `MCL_ONFAULT` locks without faulting in.
    pub fn sys_mlockall(&self, flags: usize) -> SysResult {
        info!("mlockall: flags={:#x}", flags);
        check_mlockall_flags(flags)?;
        self.may_lock_memory()?;
        let proc = self.linux_process();
        let vmar = self.zircon_process().vmar();
        if flags & MCL_CURRENT != 0 && !proc.capable(CAP_IPC_LOCK) {
            let limit = proc.rlimit(RLIMIT_MEMLOCK, None, false)?;
            let total_vm = vmar.mapped_bytes_in(0, usize::MAX);
            if (total_vm / PAGE_SIZE) as u64 > limit.cur / PAGE_SIZE as u64 {
                return Err(LxError::ENOMEM);
            }
        }
        let kind = if flags & MCL_ONFAULT != 0 {
            LockKind::OnFault
        } else {
            LockKind::Locked
        };
        let rows = vmar.try_mappings_dump().ok_or(LxError::ENOMEM)?;
        proc.with_mm_attrs(|a| {
            a.lock_future = (flags & MCL_FUTURE != 0).then_some(kind);
            if flags & MCL_CURRENT != 0 {
                for m in &rows {
                    a.locked.set(m.start, m.end, Some(kind));
                }
            }
        });
        if flags & MCL_CURRENT != 0 && kind == LockKind::Locked {
            // `mm_populate(0, TASK_SIZE)` ignores what cannot be faulted in.
            for m in &rows {
                let _ = populate(&vmar, m.start, m.end);
            }
        }
        Ok(0)
    }

    /// Undo `mlockall` (see munlockall(2)): every range unlocked, and new
    /// mappings no longer born locked.
    pub fn sys_munlockall(&self) -> SysResult {
        info!("munlockall");
        self.linux_process().with_mm_attrs(|a| {
            a.locked.clear();
            a.lock_future = None;
        });
        Ok(0)
    }

    /// Give advice about use of memory
    /// (see [linux man madvise(2)](https://www.man7.org/linux/man-pages/man2/madvise.2.html)).
    ///
    /// `madvise` is advisory: the kernel is free to ignore the hint. zCore does
    /// not yet act on any advice, so a recognised request succeeds without
    /// changing the mapping. An unrecognised advice value, or a start address
    /// that is not page-aligned, is rejected with `EINVAL` as on Linux — which
    /// is stricter (and more correct) than the previous stub that accepted any
    /// value, including garbage, with success.
    pub fn sys_madvise(&self, addr: usize, len: usize, advice: usize) -> SysResult {
        info!(
            "madvise: addr={:#x}, len={:#x}, advice={}",
            addr, len, advice
        );
        if UNHONOURED_MADVISE.contains(&advice) {
            // Loud on purpose: the caller is about to fall back to something
            // slower (a DRBG that reseeds every call, say), and this line is
            // the only place that says why.
            info!(
                "madvise: advice {} is not honoured by this kernel, refused",
                advice
            );
            return Err(LxError::EINVAL);
        }
        let Some(len) = madvise_args(addr, len, advice)? else {
            return Ok(0);
        };
        // MADV_DONTNEED (4) / MADV_FREE (8) must actually DISCARD the pages:
        // Linux guarantees the range reads back as zero on next access. Memory
        // allocators rely on this — they decommit a region with MADV_DONTNEED
        // and later REUSE it assuming it is zeroed. Treating it as a pure no-op
        // leaves STALE data, which corrupts allocator metadata on reuse:
        //   * apk's mimalloc aborts ("trying to free from an invalid arena")
        //     mid-`apk update`, killing every package operation;
        //   * Firefox's mozjemalloc red-black tree corrupts (the earlier crash).
        // We DISCARD the range for real (see `Vmar::madv_dontneed`): unmap the
        // PTEs and drop the VMO frames, so the next touch faults in a fresh zero
        // page. An earlier version only zeroed page-table-visible pages, which
        // silently skipped a page whose frame the VMO still held but whose PTE
        // had been dropped/PROT_NONE'd — mimalloc reused exactly such a page and
        // found its old bytes, hence the deterministic "corrupted free list
        // entry" abort during `apk update`.
        // `madvise_dontneed_free_valid_vma` and `madvise_remove`: a locked
        // page is not thrown away, `EINVAL` (`MADV_DONTNEED_LOCKED` is the
        // one meant for them).
        if matches!(advice, 4 | 8 | 9)
            && self
                .linux_process()
                .with_mm_attrs(|a| a.locked.any_in(addr, addr + len))
        {
            return Err(LxError::EINVAL);
        }
        let proc = self.zircon_process();
        let vmar = proc.vmar();
        if madvise_discards(advice) {
            // Zero the committed pages in the range THROUGH THE VMO so they read
            // back as zero on next access — including pages whose PTE was dropped
            // or turned PROT_NONE, which a page-table walk cannot see (that gap
            // let mimalloc reuse a stale frame and abort). Done in place, leaving
            // the mapping and frames intact (an earlier unmap+decommit variant
            // turned the abort into a SIGSEGV).
            vmar.madv_dontneed(addr, len);
        }
        if matches!(advice, MADV_DONTDUMP | MADV_DODUMP) {
            // `VM_DONTDUMP`, which `/proc/<pid>/smaps` shows as `dd`.
            let mark = (advice == MADV_DONTDUMP).then_some(());
            let (mapped_end, _) = mapped_prefix(&vmar, addr, addr + len);
            self.linux_process()
                .with_mm_attrs(|a| a.dontdump.set(addr, mapped_end, mark));
        }
        if matches!(advice, MADV_DONTFORK | MADV_DOFORK) {
            // `VM_DONTCOPY` on the mapped part; a hole is ENOMEM below.
            let mark = (advice == MADV_DONTFORK).then_some(());
            let (mapped_end, _) = mapped_prefix(&vmar, addr, addr + len);
            self.linux_process()
                .with_mm_attrs(|a| a.dontfork.set(addr, mapped_end, mark));
        }
        // A hole in the range is ENOMEM (`madvise_walk_vmas`'s
        // `unmapped_error`, mm/madvise.c), and Linux answers it AFTER having
        // applied the advice to the VMAs it did find: the gap is reported,
        // not refused. That order is the part worth being careful about. A
        // discard that bailed out at the hole would leave stale bytes in the
        // pages that WERE mapped, and an allocator that decommits a
        // partially-unmapped span and later reuses it reads them back --
        // which is the mimalloc abort described above, reached by another
        // road.
        //
        // Until this walk was here, `madvise` was the one call in this file
        // that reported success for a range it had never looked at: the four
        // around it (`mlock`, `munlock`, `msync`, `mincore`) all check theirs
        // with this same helper, and `MADV_DONTNEED` over a span half of
        // which had already been unmapped came back 0.
        walk_mapped(&vmar, addr, addr + len)
    }
}

/// How much of a file-backed mapping the file itself can back.
///
/// `get_vmo_shared` promises a VMO that reaches `vmo_offset + len`, but it is a
/// trait method any file-like can implement, so the promise is not enforceable
/// here. A plain `vmo_len - vmo_offset` turns a broken promise into an
/// underflow: a panic in a debug build, and in a release one (no
/// `overflow-checks`) a length near 2^64 that `min` then hands straight to the
/// mapper.
///
/// Saturating instead degrades to `0`, which is the honest reading -- the file
/// backs none of this window -- and takes the caller's demand-zero path,
/// exactly like a mapping that begins past end-of-file.
fn file_map_len(len: usize, vmo_len: usize, vmo_offset: usize) -> usize {
    len.min(vmo_len.saturating_sub(vmo_offset))
}

/// Validate the `offset` argument of `mmap(2)`.
///
/// Two separate rules, because Linux applies them to different calls:
///
/// 1. **Page alignment, for every `mmap`.** x86-64's `SYSCALL_DEFINE6(mmap)`
///    opens with `if (off & ~PAGE_MASK) return -EINVAL;`, before it has even
///    looked at the flags, so an anonymous mapping is held to it too. Nothing
///    that works on Linux can fail this check.
///
/// 2. **`offset + len` must not overflow, for a file-backed `mmap`.** Linux
///    checks the same thing in page units (`do_mmap`: `if ((pgoff + (len >>
///    PAGE_SHIFT)) < pgoff) return -EOVERFLOW;`); this kernel carries the
///    offset in *bytes* all the way down -- `get_vmo(offset, len)` and the page
///    cache both add `offset + len` -- so bytes are the unit that has to be
///    checked here, and the errno is the one Linux uses for it.
///
/// Rule 2 is not theoretical. `offset` arrives as the sixth raw machine word
/// and went unchecked into `FileLike::get_vmo{,_shared}`, so
///
/// ```c
/// mmap(NULL, 4096, PROT_READ, MAP_SHARED, fd, 0xFFFFFFFFFFFFF000);
/// ```
///
/// -- page-aligned, so it passed the one check that did exist -- reached
/// `inode_cache_vmo`, where `offset + len` wraps to 0. In a debug build that
/// addition is a kernel panic from an unprivileged process. In a release build
/// (no `overflow-checks`) it wraps instead, the "does the cache cover this
/// window?" test reads `0 > vmo.len()` and says yes, and the caller then
/// computes `vmo.len() - offset`, which underflows in turn.
///
/// Returns the offset as a `usize`, which is what every layer below wants.
fn validate_mmap_offset(
    offset: u64,
    len: usize,
    anonymous: bool,
) -> linux_object::error::LxResult<usize> {
    if !offset.is_multiple_of(PAGE_SIZE as u64) {
        return Err(LxError::EINVAL);
    }
    // 32-bit targets: an offset a `usize` cannot even name is an overflow by
    // definition. On 64-bit this conversion cannot fail.
    let offset = usize::try_from(offset).map_err(|_| LxError::EOVERFLOW)?;
    if !anonymous && offset.checked_add(len).is_none() {
        return Err(LxError::EOVERFLOW);
    }
    Ok(offset)
}

/// `file_mmap_ok`: a regular file, a block device or a socket is at most
/// `MAX_LFS_FILESIZE` (`LLONG_MAX`) long, so a window that ends past it is
/// `EOVERFLOW`; on any other file only the wrap [`validate_mmap_offset`]
/// refuses is (`file_mmap_size_max` is `ULONG_MAX` there).
fn file_mmap_ok(
    type_: rcore_fs::vfs::FileType,
    offset: usize,
    len: usize,
) -> linux_object::error::LxResult<()> {
    use rcore_fs::vfs::FileType;
    const MAX_LFS_FILESIZE: usize = i64::MAX as usize;
    let bounded = matches!(
        type_,
        FileType::File | FileType::BlockDevice | FileType::Socket
    );
    if bounded && (len > MAX_LFS_FILESIZE || offset > MAX_LFS_FILESIZE - len) {
        return Err(LxError::EOVERFLOW);
    }
    Ok(())
}

/// `do_mmap`'s two refusals of a length, in its order: `if (!len) return
/// -EINVAL;` first, then the size cap (`ENOMEM`, what Linux answers when the
/// page-aligned length overflows or the address space cannot hold it).
///
/// A zero length was `ENOMEM`. A reader that maps a file whole (grep and
/// ripgrep, ld.so's `_dl_map_segments` probes) meets an empty file, gets
/// "Cannot allocate memory" instead of `EINVAL`, and the code that takes the
/// empty-file path on `EINVAL` reports an allocation failure instead.
fn mmap_len_check(len: usize) -> LxResult<()> {
    if len == 0 {
        return Err(LxError::EINVAL);
    }
    if len > MAX_MMAP_LEN {
        return Err(LxError::ENOMEM);
    }
    Ok(())
}

/// `madvise(2)` advice values this kernel accepts. All of zCore's target arches
/// (x86_64/aarch64/riscv64) share this (asm-generic) numbering:
///   0 NORMAL, 1 RANDOM, 2 SEQUENTIAL, 3 WILLNEED, 4 DONTNEED, 8 FREE,
///   12 MERGEABLE, 13 UNMERGEABLE, 14 HUGEPAGE, 15 NOHUGEPAGE, 16 DONTDUMP,
///   17 DODUMP, 20 COLD, 21 PAGEOUT, 100 HWPOISON, 101 SOFT_OFFLINE.
/// Each of these is either honoured (4 and 8 discard the pages) or a hint a
/// kernel may ignore without anyone being able to tell.
const KNOWN_MADVISE: &[usize] = &[
    0, 1, 2, 3, 4, 8, 10, 11, 12, 13, 14, 15, 16, 17, 20, 21, 100, 101,
];

/// `MADV_DONTFORK`: a forked child gets none of the range.
const MADV_DONTFORK: usize = 10;
/// `MADV_DOFORK`: undoes [`MADV_DONTFORK`].
const MADV_DOFORK: usize = 11;
/// `MADV_DONTDUMP`: the range is left out of a core dump.
const MADV_DONTDUMP: usize = 16;
/// `MADV_DODUMP`: undoes [`MADV_DONTDUMP`].
const MADV_DODUMP: usize = 17;

/// The advice values Linux knows and this kernel cannot honour, refused with
/// `EINVAL` exactly as a kernel from before they existed would (`MADV_REMOVE`
/// 9, `MADV_WIPEONFORK` 18, `MADV_KEEPONFORK` 19). They are not hints: each
/// changes what a `fork` or the backing store does afterwards, and a caller
/// that hears 0 relies on it.
///
/// They were accepted and ignored. BoringSSL and AWS-LC (`fork_detect.c`,
/// behind rustls' default backend) ask for `MADV_WIPEONFORK` on a page and,
/// told yes, trust that page to read as zero in a child: here the child kept
/// it, so parent and child went on producing the same DRBG output after a
/// fork, and repeated nonces and keys. Told `EINVAL`, as on a kernel older
/// than 4.14, they fall back to detecting the fork another way.
const UNHONOURED_MADVISE: &[usize] = &[9, 18, 19];

/// Whether `advice` is a `madvise(2)` value this kernel accepts. Pure, so the
/// classification is unit-testable independently of the syscall plumbing.
fn madvise_advice_known(advice: usize) -> bool {
    KNOWN_MADVISE.contains(&advice)
}

/// `MADV_DONTNEED`: the caller is done with the range's contents.
const MADV_DONTNEED: usize = 4;
/// `MADV_FREE`: the caller is done with them and the kernel may take the
/// pages whenever it likes.
const MADV_FREE: usize = 8;

/// Whether this advice has to DISCARD the range rather than be noted and
/// ignored, which is the one `madvise` promise an allocator builds on.
///
/// Pure, and the two numbers it is made of are the whole reason it exists:
/// every other advice here may be a no-op, so a value that drifted would not
/// fail anything -- it would quietly hand back stale bytes to a caller that
/// decommitted the range and later reused it. That is the mimalloc / mozjemalloc
/// corruption described on `sys_madvise`, which has no error message of its own.
fn madvise_discards(advice: usize) -> bool {
    advice == MADV_DONTNEED || advice == MADV_FREE
}

/// `MLOCK_ONFAULT`: lock the pages as they are faulted in, not now. The only
/// flag `mlock2(2)` defines.
const MLOCK_ONFAULT: usize = 1;

/// `mlock2(2)`'s flag word: `MLOCK_ONFAULT` or nothing. Pure, so the number is
/// pinned without a range to lock.
fn mlock2_flags(flags: usize) -> LxResult<()> {
    if flags & !MLOCK_ONFAULT != 0 {
        return Err(LxError::EINVAL);
    }
    Ok(())
}

/// The first address no user mapping can reach.
///
/// Linux calls it `TASK_SIZE`, and every memory syscall bounds `addr + len`
/// against it before it looks at a single mapping -- `access_ok(start, len)` in
/// `mm/mincore.c`, `len > TASK_SIZE - start` in `mm/mmap.c`. Here it is the
/// span of the root user VMAR, which `VmAddressRegion::new_root` builds from
/// exactly these two constants, so a range that ends past it cannot name a
/// mapping however far it is walked.
const USER_ASPACE_END: usize = (USER_ASPACE_BASE + USER_ASPACE_SIZE) as usize;

/// What the `(addr, len)` pair a memory syscall was handed actually asks about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UserRange {
    /// `len` is zero: the call names no page at all.
    Empty,
    /// `[addr, addr + len)`, with `len` rounded up to whole pages, non-zero,
    /// and wholly inside the user address space.
    Pages(usize),
    /// The range runs off the end of the user address space.
    Beyond,
}

/// Resolve the raw `(addr, len)` of a memory syscall into the range it names.
///
/// Every one of them takes that pair straight from userspace and has to answer
/// the same three questions before it touches a mapping. The only thing that
/// differs between them is the errno each puts on the two bad answers -- that
/// difference is real and comes from the man pages, so it stays with the
/// callers and the rule lives here.
///
/// Two traps, and both were open on every caller:
///
/// * **The round-up wraps.** [`roundup_pages`] is `ceil`, and `ceil` rounds
///   with `wrapping_add` on purpose, so every `len` from `usize::MAX - 4094` to
///   `usize::MAX` comes back as **zero** -- 4095 lengths that each name most of
///   the address space and each arrived looking like an empty range. Linux
///   rounds and then asks the same question out loud: `if (len_in && !len)
///   return -EINVAL;` (`mm/madvise.c`).
/// * **The sum overflows.** For a `len` near `usize::MAX - 4095` the round-up
///   does *not* wrap -- it is `2^64 - 4096` -- and `addr + len` does. The kernel
///   is built without `overflow-checks`, so that sum wraps to an end below
///   `addr` and the page walk behind it runs zero times; a test build panics on
///   the same line instead.
///
/// Both land in the same place: a call that names most of the address space
/// looks like one that names nothing, and the syscall reports success over a
/// range it never looked at.
fn user_range(addr: usize, len: usize) -> UserRange {
    if len == 0 {
        return UserRange::Empty;
    }
    let rounded = roundup_pages(len);
    if rounded == 0 {
        return UserRange::Beyond;
    }
    match addr.checked_add(rounded) {
        Some(end) if end <= USER_ASPACE_END => UserRange::Pages(rounded),
        _ => UserRange::Beyond,
    }
}

/// What `munmap(2)` answers for its `(addr, len)` before it touches a mapping
/// (`do_vmi_munmap`, `mm/mmap.c`): a misaligned address, an empty range and a
/// range past the end of the address space are all `EINVAL`.
fn munmap_args(addr: usize, len: usize) -> LxResult<usize> {
    if !addr.is_multiple_of(PAGE_SIZE) {
        return Err(LxError::EINVAL);
    }
    match user_range(addr, len) {
        UserRange::Pages(len) => Ok(len),
        UserRange::Empty | UserRange::Beyond => Err(LxError::EINVAL),
    }
}

/// What `mprotect(2)` answers (`mm/mprotect.c`): `EINVAL` for a misaligned
/// address, plain success for an empty range, `ENOMEM` for one past the end.
///
/// `Ok(None)` is the empty range, and it is not cosmetic:
/// `VmAddressRegion::protect` refuses a zero length with `INVALID_ARGS`, so
/// `mprotect(p, 0, prot)` -- which Linux answers with 0 before looking at a
/// single VMA -- reached the failure arm of the caller.
fn mprotect_args(addr: usize, len: usize) -> LxResult<Option<usize>> {
    if !addr.is_multiple_of(PAGE_SIZE) {
        return Err(LxError::EINVAL);
    }
    match user_range(addr, len) {
        UserRange::Empty => Ok(None),
        UserRange::Pages(len) => Ok(Some(len)),
        UserRange::Beyond => Err(LxError::ENOMEM),
    }
}

/// The low four bits of `mmap`'s flag word (`MAP_TYPE`), which name the
/// mapping's kind and are not a bitmask: exactly one of three values.
const MAP_TYPE: usize = 0x0f;
/// `MAP_SHARED`: stores reach every other mapper of the object.
const MAP_SHARED: usize = 0x01;
/// `MAP_PRIVATE`: stores stay in this address space.
const MAP_PRIVATE: usize = 0x02;
/// `MAP_SHARED_VALIDATE`: `MAP_SHARED`, but with the rest of the flag word
/// checked rather than ignored. It is the value 3, not a third bit.
const MAP_SHARED_VALIDATE: usize = 0x03;

/// Whether a mapping is shared, or `EINVAL` if the caller named no kind at
/// all -- or one that does not exist.
///
/// `MAP_TYPE` is a small enum living in a flag word, and `do_mmap` reads it
/// with a `switch` whose `default` is `-EINVAL`. Read as a bitmask, which is
/// what `MmapFlags::contains(SHARED)` does, `mmap(..., MAP_ANONYMOUS, ...)`
/// with neither bit set is a private mapping the caller never asked for, and
/// a kind of 4, 5 or 15 is whatever the low bits happen to spell.
///
/// `MAP_SHARED_VALIDATE` is shared for a file mapping and `EINVAL` for an
/// anonymous one: Linux runs a second `switch` in the anonymous arm, and it
/// knows only `MAP_SHARED` and `MAP_PRIVATE`.
fn mmap_shared(flags: usize, anonymous: bool) -> LxResult<bool> {
    match flags & MAP_TYPE {
        MAP_SHARED => Ok(true),
        MAP_PRIVATE => Ok(false),
        MAP_SHARED_VALIDATE if !anonymous => Ok(true),
        _ => Err(LxError::EINVAL),
    }
}

/// The flags `MAP_SHARED_VALIDATE` does not have to validate: Linux's
/// `LEGACY_MAP_MASK`, the flag word as it stood before `MAP_SHARED_VALIDATE`
/// existed. What is outside it (`MAP_SYNC`, `MAP_FIXED_NOREPLACE`, and every
/// bit not yet given a meaning) is exactly what the kind exists to refuse.
const LEGACY_MAP_MASK: usize = MAP_SHARED
    | MAP_PRIVATE
    | MAP_FIXED
    | MMAP_ANONYMOUS
    | MAP_DENYWRITE
    | MAP_EXECUTABLE
    | MAP_GROWSDOWN
    | MAP_LOCKED
    | MAP_NORESERVE
    | MAP_POPULATE
    | MAP_NONBLOCK
    | MAP_STACK
    | MAP_HUGETLB
    | MAP_32BIT
    | MAP_HUGE_2MB
    | MAP_HUGE_1GB;
const MAP_FIXED: usize = 0x10;
const MAP_DENYWRITE: usize = 0x800;
const MAP_EXECUTABLE: usize = 0x1000;
const MAP_GROWSDOWN: usize = 0x100;
const MAP_LOCKED: usize = 0x2000;
const MAP_NORESERVE: usize = 0x4000;
const MAP_POPULATE: usize = 0x8000;
const MAP_NONBLOCK: usize = 0x10000;
const MAP_STACK: usize = 0x20000;
const MAP_HUGETLB: usize = 0x40000;
/// `MAP_32BIT` exists on x86_64 only; elsewhere `<linux/mman.h>` defines it
/// as 0 for this mask, so bit 6 is an unknown flag there.
#[cfg(target_arch = "x86_64")]
const MAP_32BIT: usize = 0x40;
#[cfg(not(target_arch = "x86_64"))]
const MAP_32BIT: usize = 0;
const MAP_HUGE_2MB: usize = 21 << 26;
const MAP_HUGE_1GB: usize = 30 << 26;

/// `do_mmap`'s `MAP_SHARED_VALIDATE` arm: `flags & ~LEGACY_MAP_MASK` is
/// `EOPNOTSUPP`. That answer is the whole point of the kind. A program asks
/// for `MAP_SHARED_VALIDATE | MAP_SYNC` precisely so that a kernel which
/// does not know `MAP_SYNC` (or the file's backing store does not support
/// it) refuses instead of quietly handing back a mapping without the
/// guarantee: with plain `MAP_SHARED` unknown bits are ignored, and the
/// caller cannot tell.
///
/// The kind was accepted as a plain `MAP_SHARED` and the rest of the word
/// never looked at, so PMDK, the DAX users and `MAP_SYNC` probes got a
/// mapping without the persistence they were validating for, and a
/// `MAP_SHARED_VALIDATE | MAP_FIXED_NOREPLACE` got the placement where
/// Linux says the combination is unsupported.
fn shared_validate_flags(flags: usize) -> LxResult<()> {
    if flags & MAP_TYPE == MAP_SHARED_VALIDATE && flags & !LEGACY_MAP_MASK != 0 {
        return Err(LxError::EOPNOTSUPP);
    }
    Ok(())
}

/// This kernel has no hugepage pool. `MAP_HUGETLB` must be `EINVAL`, not a
/// silently truncated anonymous/file mapping (`ksys_mmap_pgoff` fails the
/// same way when no `hstate` exists for the request).
fn mmap_no_hugetlb(flags: usize) -> LxResult<()> {
    if flags & MAP_HUGETLB != 0 {
        return Err(LxError::EINVAL);
    }
    Ok(())
}

/// `mmap` of an open of a device a process serves
/// (`linux_object::fs::devfs::served`): the server's VMO, where the window
/// starts in it, and whether it is read-only. `None` for any other file.
fn served_map(
    file_like: &Arc<dyn linux_object::fs::FileLike>,
    offset: usize,
    len: usize,
    shared: bool,
    want_write: bool,
) -> LxResult<Option<(Arc<VmObject>, usize, bool)>> {
    use linux_object::fs::devfs::served::ServedOpen;
    let Some(file) = file_like.downcast_ref::<linux_object::fs::File>() else {
        return Ok(None);
    };
    let inode = file.inode();
    let Some(open) = inode.downcast_ref::<ServedOpen>() else {
        return Ok(None);
    };
    open.map(offset, len, shared, want_write).map(Some)
}

/// `do_mmap`'s check of the descriptor's open mode against the mapping
/// asked for: a shared mapping with `PROT_WRITE` needs the file open for
/// writing (`!(file->f_mode & FMODE_WRITE)` is `EACCES`), and any file
/// mapping, shared or private, needs it open for reading (the `MAP_PRIVATE`
/// arm the shared one falls through to).
///
/// Nothing looked. A file a process could only read (`O_RDONLY` on a
/// root-owned configuration, say) could be mapped `MAP_SHARED|PROT_WRITE`
/// and written through the mapping, and the shared VMO's writeback carried
/// the stores to the file; and an `O_WRONLY` descriptor mapped where Linux
/// says `EACCES`.
/// The ceiling of a file mapping without `WRITE` when it is shared and the
/// file is not open for writing: Linux's `VM_MAYWRITE`, cleared in
/// `do_mmap` for a `MAP_SHARED` mapping of a file without `FMODE_WRITE`, so
/// `mprotect` answers `EACCES`. A private mapping keeps it: writing one
/// copies the page, the file never sees it.
fn shared_file_ceiling(
    ceiling: MMUFlags,
    shared: bool,
    open: linux_object::fs::OpenFlags,
) -> MMUFlags {
    if shared && !open.writable() {
        ceiling - MMUFlags::WRITE
    } else {
        ceiling
    }
}

fn mmap_file_access(
    shared: bool,
    want_write: bool,
    open: linux_object::fs::OpenFlags,
) -> LxResult<()> {
    if shared && want_write && !open.writable() {
        return Err(LxError::EACCES);
    }
    if !open.readable() {
        return Err(LxError::EACCES);
    }
    Ok(())
}

/// Where `mmap` must put the mapping.
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
enum Placement {
    /// `addr` is a hint: taken when the range it names is free, and
    /// otherwise the kernel places the mapping where it likes.
    Hint,
    /// `MAP_FIXED`: at exactly `addr`, over whatever is already there.
    Fixed,
    /// `MAP_FIXED_NOREPLACE`: at exactly `addr`, or `EEXIST`.
    FixedNoReplace,
}

/// How the flag word asks for the mapping to be placed.
///
/// `MAP_FIXED_NOREPLACE` used to be dropped by
/// `MmapFlags::from_bits_truncate`, so a caller asking for "this range or
/// nothing" got a hint instead: the mapping landed wherever there was room,
/// the call reported success, and the one thing the flag exists to prevent --
/// silently ending up somewhere else -- is what happened.
///
/// It implies `MAP_FIXED` (`do_mmap` sets the bit itself) and wins over it:
/// with both set the mapping still refuses to replace anything.
fn mmap_placement(flags: MmapFlags) -> Placement {
    if flags.contains(MmapFlags::FIXED_NOREPLACE) {
        Placement::FixedNoReplace
    } else if flags.contains(MmapFlags::FIXED) {
        Placement::Fixed
    } else {
        Placement::Hint
    }
}

/// Where in `vmar` the mapping goes, as an offset into it, or `None` to let
/// the VMAR choose.
///
/// A fixed placement goes at `addr`. A hint is taken when the range it names
/// is free, as Linux's `get_unmapped_area` takes it, and otherwise the VMAR
/// chooses. Hints used to be ignored outright, which a program only notices
/// when it checks where its mapping landed. libcuda lays its unified address
/// space out at addresses it asks for, and that is the suspect behind
/// `cuInit` failing on real hardware with CUDA_ERROR_OUT_OF_MEMORY.
///
/// `max` is the top of the address space the calling process may use (see
/// [`Syscall::task_max`]), and a hint above it is **dropped** rather than
/// refused: a hint is a suggestion, and Linux's `get_unmapped_area` answers
/// one it cannot honour by choosing an address itself. Refusing it instead
/// would turn a 32-bit program's harmless hint --- any address its own
/// bookkeeping suggests, which for a program that has been running a while
/// is easily near the top of its space --- into an `ENOMEM` with room to
/// spare below. A FIXED placement is not a suggestion and keeps the ceiling's
/// error.
fn mmap_offset(
    placement: Placement,
    addr: usize,
    len: usize,
    vmar: &VmAddressRegion,
    max: usize,
) -> Option<usize> {
    let at = match placement {
        Placement::Hint => mmap_hint(addr)
            .filter(|&hint| hint.checked_add(len).is_some_and(|end| end <= max))
            .filter(|&hint| vmar.range_is_free(hint, len))
            // Nor one that reaches into the gap under the stack: Linux
            // drops it there too (`vm_start_gap`), and places the mapping
            // itself.
            .filter(|&hint| !vmar.in_stack_gap(hint, len))?,
        Placement::Fixed | Placement::FixedNoReplace => addr,
    };
    Some(at - vmar.addr())
}

/// The address an `mmap` hint names, or `None` for no hint at all (0).
///
/// `round_hint_to_min`: the hint is rounded down to its page, and one below
/// `MMAP_MIN_ADDR` is raised to it rather than dropped.
fn mmap_hint(addr: usize) -> Option<usize> {
    let hint = round_down_pages(addr);
    (hint != 0).then(|| hint.max(MMAP_MIN_ADDR))
}

/// `PROT_SEM`, which this kernel does not act on but Linux accepts.
const PROT_SEM: usize = 0x8;
/// `PROT_GROWSDOWN`: apply to the whole of a growing-down mapping.
const PROT_GROWSDOWN: usize = 0x0100_0000;
/// `PROT_GROWSUP`: the same, upwards.
const PROT_GROWSUP: usize = 0x0200_0000;

/// The protection `mprotect(2)` was asked for, or `EINVAL`.
///
/// `do_mprotect_pkey` rejects a bit it does not know (`arch_validate_prot`)
/// and the two growth directions together, and only then masks the growth
/// bits off. Truncating instead, which is what this used to do, turned
/// `mprotect(p, len, PROT_READ | 0x40)` into a plain read-only mapping --
/// the caller asked for something this kernel cannot do and was told it had
/// it.
///
/// `mmap` does NOT validate `prot`: `do_mmap` never looks at the unknown
/// bits, so a flag word that `mprotect` refuses is legal there. The two
/// differ on purpose, which is why this is not shared with the mmap path.
fn mprotect_prot(prot: usize) -> LxResult<MmapProt> {
    const KNOWN: usize = MmapProt::READ.bits()
        | MmapProt::WRITE.bits()
        | MmapProt::EXEC.bits()
        | PROT_SEM
        | PROT_GROWSDOWN
        | PROT_GROWSUP;
    if prot & !KNOWN != 0 {
        return Err(LxError::EINVAL);
    }
    if prot & PROT_GROWSDOWN != 0 && prot & PROT_GROWSUP != 0 {
        return Err(LxError::EINVAL);
    }
    Ok(MmapProt::from_bits_truncate(prot))
}

/// `msync(2)` flags (`mm/msync.c`).
const MS_ASYNC: usize = 1;
/// See [`MS_ASYNC`].
const MS_INVALIDATE: usize = 2;
/// See [`MS_ASYNC`].
const MS_SYNC: usize = 4;

/// What `msync(2)` answers for `(addr, len, flags)` before it walks a single
/// mapping (`mm/msync.c`): unknown flags, `MS_SYNC` and `MS_ASYNC` together and
/// a misaligned address are `EINVAL`; an empty range is success (`if (end ==
/// start) goto out;`, reached with `error = 0`); a range past the end of the
/// address space is `ENOMEM`.
fn msync_args(addr: usize, len: usize, flags: usize) -> LxResult<Option<usize>> {
    if flags & !(MS_ASYNC | MS_INVALIDATE | MS_SYNC) != 0
        || (flags & MS_SYNC != 0 && flags & MS_ASYNC != 0)
        || !addr.is_multiple_of(PAGE_SIZE)
    {
        return Err(LxError::EINVAL);
    }
    // `len = (len + ~PAGE_MASK) & PAGE_MASK`, wrapping as Linux's does: a
    // length within a page of `SIZE_MAX` rounds to nothing, and msync
    // answers 0 for it (`if (end == start) goto out;` with `error = 0`).
    if len.wrapping_add(PAGE_SIZE - 1) & !(PAGE_SIZE - 1) == 0 {
        return Ok(None);
    }
    match user_range(addr, len) {
        UserRange::Empty => Ok(None),
        UserRange::Pages(len) => Ok(Some(len)),
        UserRange::Beyond => Err(LxError::ENOMEM),
    }
}

/// How many pages `mincore(2)` was asked about (`mm/mincore.c`): `EINVAL` for a
/// misaligned address, `ENOMEM` for a range `access_ok` would refuse.
///
/// The upper bound is what keeps the caller's reservation honest. `len` is a
/// raw machine word and the byte vector was sized from it, so
/// `mincore(p, 1 << 63, v)` asked the fixed kernel heap for 2 PiB -- an
/// infallible allocation, and therefore a panic of the whole machine from an
/// unprivileged process.
fn mincore_args(addr: usize, len: usize) -> LxResult<usize> {
    if !addr.is_multiple_of(PAGE_SIZE) {
        return Err(LxError::EINVAL);
    }
    match user_range(addr, len) {
        UserRange::Empty => Ok(0),
        UserRange::Pages(len) => Ok(len / PAGE_SIZE),
        UserRange::Beyond => Err(LxError::ENOMEM),
    }
}

/// What `madvise(2)` answers for `(addr, len, advice)` (`mm/madvise.c`):
/// unrecognised advice and a misaligned address are `EINVAL`, and so is a
/// length whose round-up wrapped -- Linux spells that one out on its own line,
/// `if (len_in && !len) return -EINVAL;`, and an end that wraps below the
/// start is too. An empty range succeeds. A range that does not wrap but
/// runs past the address space reaches the VMA walk, which finds a hole
/// there: `ENOMEM`, as for any unmapped part. It used to be `EINVAL`.
fn madvise_args(addr: usize, len: usize, advice: usize) -> LxResult<Option<usize>> {
    if !madvise_advice_known(advice) || !addr.is_multiple_of(PAGE_SIZE) {
        return Err(LxError::EINVAL);
    }
    match user_range(addr, len) {
        UserRange::Empty => Ok(None),
        UserRange::Pages(len) => Ok(Some(len)),
        UserRange::Beyond => {
            let rounded = roundup_pages(len);
            if rounded == 0 || addr.checked_add(rounded).is_none() {
                Err(LxError::EINVAL)
            } else {
                Err(LxError::ENOMEM)
            }
        }
    }
}

/// The page range `mlock(2)` and `munlock(2)` validate, as `[start, end)`, or
/// `None` when there is nothing to validate.
///
/// These two round the address DOWN and stretch the length to cover the rest of
/// its page (`len = PAGE_ALIGN(len + offset_in_page(start)); start &=
/// PAGE_MASK;`, `mm/mlock.c`), so what has to stay inside the address space is
/// the SUM, not the length: with an unaligned `addr` the range is a page longer
/// than `roundup_pages(len)`.
///
/// Rounding the sum was already the shape here, but in the other order --
/// `addr.checked_add(len).map(roundup_pages)` -- which caught the addition and
/// then let the round-up wrap to zero. An `end` of zero is below every `start`,
/// so the walk ran zero times and `mlock` reported the whole address space
/// locked.
///
/// The arithmetic is Linux's own, wrapping included (`do_mlock`, then
/// `apply_vma_lock_flags`): a length that rounds to nothing is success, an
/// end that wraps below the start is `EINVAL`, and one past the address
/// space finds no VMA (`ENOMEM`). `mlock(p, SIZE_MAX)` is therefore 0 on
/// Linux, and so it is here.
fn mlock_args(addr: usize, len: usize) -> LxResult<Option<(usize, usize)>> {
    let off = addr & (PAGE_SIZE - 1);
    let start = addr - off;
    let len = len.wrapping_add(off).wrapping_add(PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
    let end = start.wrapping_add(len);
    if end < start {
        return Err(LxError::EINVAL);
    }
    if end == start {
        return Ok(None);
    }
    if end > USER_ASPACE_END {
        return Err(LxError::ENOMEM);
    }
    Ok(Some((start, end)))
}

/// The two lengths `mremap(2)` works with (`mm/mremap.c`). `old_addr` must be
/// page-aligned, and neither length may be empty or run off the end of the
/// address space. A zero `old_len` is the `MAP_SHARED` duplication trick, which
/// this kernel does not support.
///
/// A `new_len` too long for the address space has two answers, and which one
/// depends on `fixed`, whether the call named its destination. The only
/// length check of `mremap` itself that is `EINVAL` is
/// `if (!PAGE_ALIGN(new_len))`, a length that rounds to nothing. "The new
/// length is silly" (`new_len > TASK_SIZE`, `EINVAL`) is asked only on the
/// way to a named address (`mremap_to`, or `vrm_implies_new_addr` from 6.15).
/// A plain grow, `MREMAP_MAYMOVE` or not, fails in `get_unmapped_area()`,
/// which answers `-ENOMEM` for `len > TASK_SIZE`. mremap(2) says the same
/// ("ENOMEM: the area cannot be expanded"). Allocators depend on the
/// difference: a realloc path reads EINVAL as "my arguments are wrong",
/// and reads ENOMEM as a reason to fall back to malloc and copy.
fn mremap_args(
    old_addr: usize,
    old_len: usize,
    new_len: usize,
    fixed: bool,
) -> LxResult<(usize, usize)> {
    let old_len = match user_range(old_addr, old_len) {
        UserRange::Pages(len) => len,
        UserRange::Empty | UserRange::Beyond => return Err(LxError::EINVAL),
    };
    if !old_addr.is_multiple_of(PAGE_SIZE) {
        return Err(LxError::EINVAL);
    }
    // The new length is not anchored anywhere yet -- `may_move` can place it
    // where it likes -- so it is bounded against the address space as a whole.
    let new_len = match user_range(0, new_len) {
        UserRange::Pages(len) => len,
        UserRange::Empty => return Err(LxError::EINVAL),
        // `!PAGE_ALIGN(new_len)`: it rounds (wrapping) to nothing.
        UserRange::Beyond if roundup_pages(new_len) == 0 => return Err(LxError::EINVAL),
        UserRange::Beyond if fixed => return Err(LxError::EINVAL),
        UserRange::Beyond => return Err(LxError::ENOMEM),
    };
    Ok((old_len, new_len))
}

/// `MREMAP_MAYMOVE`: the mapping may be moved rather than grown in place.
const MREMAP_MAYMOVE: usize = 1;
/// `MREMAP_FIXED`: put it at `new_addr`, replacing whatever is there.
const MREMAP_FIXED: usize = 2;
/// `MREMAP_DONTUNMAP`: move it and leave the old range mapped (Linux >= 5.7).
const MREMAP_DONTUNMAP: usize = 4;

/// What `mremap(2)`'s flag word asks for: whether the mapping may move, and
/// whether `new_addr` is where it has to land. `EINVAL` for a word this kernel
/// cannot answer.
///
/// Pure, so the three rules and the three numbers are testable without a
/// mapping to move. `MREMAP_FIXED` without `MREMAP_MAYMOVE` is Linux's own
/// refusal (`mm/mremap.c`): naming an address and forbidding the move at the
/// same time asks for two things at once.
fn mremap_flags(flags: usize) -> LxResult<(bool, bool)> {
    if flags & !(MREMAP_MAYMOVE | MREMAP_FIXED | MREMAP_DONTUNMAP) != 0 {
        return Err(LxError::EINVAL);
    }
    // Not supported: the caller is told so rather than handed a move that
    // unmapped the old range behind its back.
    if flags & MREMAP_DONTUNMAP != 0 {
        return Err(LxError::EINVAL);
    }
    if flags & MREMAP_FIXED != 0 && flags & MREMAP_MAYMOVE == 0 {
        return Err(LxError::EINVAL);
    }
    Ok((flags & MREMAP_MAYMOVE != 0, flags & MREMAP_FIXED != 0))
}

/// Where `brk(2)` should move the program break, or `None` to leave it where it
/// is -- which is Linux's answer to a break it cannot satisfy (`if (brk <
/// mm->start_brk) goto out;` returns the old one).
///
/// The upper bound is the one that was missing. `roundup_pages` wraps (see
/// [`user_range`]), so a `new_brk` in the last page of the address space came
/// back as **zero**; zero is below the current break, so the shrink branch took
/// it and moved the program's heap end to address 0, inside its own image.
/// `brk(-1)` is one line of C.
fn brk_target(new_brk: usize, heap_base: usize) -> Option<usize> {
    if new_brk < heap_base || new_brk > USER_ASPACE_END {
        return None;
    }
    Some(roundup_pages(new_brk))
}

/// Which way `brk(2)` moves the heap's mapping, page for page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BrkMove {
    /// The new break ends on an earlier page.
    Shrink,
    /// The new break ends on a later page.
    Grow,
    /// The new break ends on the same page as the old one: nothing to map
    /// or unmap (`if (oldbrk == newbrk) { mm->brk = brk; goto success; }`).
    WithinPage,
}

/// What `brk(2)` does with a break it can reach, as `__do_sys_brk` does it:
/// the number STORED, and RETURNED, is the one the caller asked for
/// (`mm->brk = brk; ... return brk;`); the page-aligned one only says where
/// the mapping ends. This kernel used to store and return the aligned one,
/// so glibc's `sbrk(100)`, which keeps the syscall's answer as `__curbrk`,
/// moved the break by 4096, and `sbrk(0)` never agreed with `start + n`.
#[derive(Debug, PartialEq, Eq)]
struct BrkPlan {
    /// The break to store and return: what was asked for.
    brk: usize,
    /// Where the heap mapping must end for it: the break rounded up to a
    /// page.
    mapped_end: usize,
    /// How the mapping moves relative to the old break's page.
    moved: BrkMove,
}

/// The break a shrink may report, given whether the pages above the new one
/// were actually released.
///
/// `brk(2)` answers with the break it managed to set, and the only reason this
/// kernel unmaps on a shrink is the twenty lines above: memory a later grow
/// hands back has to read as zero, and the unmap is what makes it so. When the
/// unmap fails the pages are still there holding the program's old heap -- and
/// the next grow takes the `new_brk_aligned <= mapped_brk` path, bookkeeping
/// only, no fresh pages -- so committing the lower break is a promise the next
/// `calloc` breaks, quietly, in the allocator. The break moves down only when
/// the pages did.
fn shrunk_brk(asked: usize, current: usize, pages_released: bool) -> usize {
    if pages_released {
        asked
    } else {
        current
    }
}

/// `check_data_rlimit()`: whether `RLIMIT_DATA` leaves room for a break at
/// `new_brk`.
///
/// ```c
/// if (rlim < RLIM_INFINITY) {
///         if (((new - start) + (end_data - start_data)) > rlim)
///                 return -ENOSPC;
/// }
/// ```
///
/// `RLIM_INFINITY` is `u64::MAX` and Linux spells the comparison `rlim <
/// RLIM_INFINITY`, so the limit is off only at that exact value -- one below
/// it is a real limit no address space can reach, which is the answer a
/// program that set it asked for. `end_data - start_data`, the ELF data
/// segment, is not tracked here, so the budget this measures is the heap
/// alone: too generous by a fixed amount, never too tight.
///
/// The failure Linux reports is not an errno the caller sees: `__do_sys_brk`
/// jumps to `out`, which returns the OLD break, and that is how `brk` says no
/// to everything.
/// Whether an address space with `mapped` bytes in it stays within an
/// `RLIMIT_AS` of `limit` after `grow` more. Linux counts pages and rounds
/// the limit down to one (`mm->total_vm + npages > rlimit(RLIMIT_AS) >>
/// PAGE_SHIFT` is the refusal), so the last partial page of a limit that is
/// not a whole number of them is never usable.
fn within_as_rlimit(mapped: usize, grow: usize, limit: u64) -> bool {
    limit == RLIM_INFINITY
        || (pages(mapped) as u64).saturating_add(pages(grow) as u64) <= limit / PAGE_SIZE as u64
}

fn brk_within_data_rlimit(new_brk: usize, heap_base: usize, rlimit_data: u64) -> bool {
    rlimit_data == RLIM_INFINITY || new_brk.saturating_sub(heap_base) as u64 <= rlimit_data
}

fn brk_plan(new_brk: usize, current_brk: usize, heap_base: usize) -> Option<BrkPlan> {
    let mapped_end = brk_target(new_brk, heap_base)?;
    let current_end = roundup_pages(current_brk);
    let moved = match mapped_end.cmp(&current_end) {
        core::cmp::Ordering::Less => BrkMove::Shrink,
        core::cmp::Ordering::Greater => BrkMove::Grow,
        core::cmp::Ordering::Equal => BrkMove::WithinPage,
    };
    Some(BrkPlan {
        brk: new_brk,
        mapped_end,
        moved,
    })
}

/// Every page of `[start, end)` must belong to a mapping, else `ENOMEM`.
///
/// This is the address-range validation `msync(2)` and `mlock(2)`/`munlock(2)`
/// owe their callers, and it was written out twice -- once each -- for a check
/// neither of them varies. The walk stops at the first hole, so it never scans
/// beyond the mapped span plus one page.
fn walk_mapped(vmar: &Arc<VmAddressRegion>, start: usize, end: usize) -> SysResult {
    let mut page = start;
    while page < end {
        if vmar.find_mapping(page).is_none() {
            return Err(LxError::ENOMEM);
        }
        page += PAGE_SIZE;
    }
    Ok(0)
}

/// How far from `start` the mappings run unbroken, up to `end`, and whether
/// they stop short of it at a hole.
fn mapped_prefix(vmar: &Arc<VmAddressRegion>, start: usize, end: usize) -> (usize, bool) {
    let mut at = start;
    while at < end {
        match vmar.find_mapping(at).and_then(|m| m.vmo_span(at)) {
            Some((_, _, rest, _)) if rest > 0 => at = at.saturating_add(rest).min(end),
            _ => return (at, true),
        }
    }
    (end, false)
}

/// `__mm_populate`: fault every page of `[start, end)` in, as a read, or as
/// a write where the page cannot be read. A page no access is allowed to
/// (`PROT_NONE`), or one that cannot be faulted in, is `ENOMEM`, as the
/// `EFAULT` of `get_user_pages` is in `__mlock_posix_error_return`; the pages
/// before it stay in.
fn populate(vmar: &Arc<VmAddressRegion>, start: usize, end: usize) -> LxResult<()> {
    let mut page = start;
    while page < end {
        let flags = vmar
            .find_mapping(page)
            .and_then(|m| m.get_flags(page).ok())
            .ok_or(LxError::ENOMEM)?;
        let access = if flags.contains(MMUFlags::READ) {
            MMUFlags::READ
        } else if flags.contains(MMUFlags::WRITE) {
            MMUFlags::WRITE
        } else if flags.contains(MMUFlags::EXECUTE) {
            MMUFlags::EXECUTE
        } else {
            return Err(LxError::ENOMEM);
        };
        vmar.handle_page_fault(page, access | MMUFlags::USER)
            .map_err(|_| LxError::ENOMEM)?;
        page += PAGE_SIZE;
    }
    Ok(())
}

/// The objects `[start, end)` touches, each one once, in the order the walk
/// meets them -- or `ENOMEM` at the first page that is not mapped, like
/// [`walk_mapped`].
///
/// "Each one once" is the whole of what [`walk_mapped_msync`] decides, and the
/// writeback it drives is invisible from outside: a first page skipped is an
/// `msync(MS_SYNC)` that never writes the file back, and a repeat is the whole
/// object written again for every page of it. Neither shows up in the value the
/// syscall returns, so the list is what a test can ask for.
fn distinct_vmos(
    vmar: &Arc<VmAddressRegion>,
    start: usize,
    end: usize,
) -> LxResult<Vec<Arc<VmObject>>> {
    use alloc::collections::BTreeSet;
    let mut page = start;
    let mut seen: BTreeSet<usize> = BTreeSet::new();
    let mut objects = Vec::new();
    while page < end {
        let Some(mapping) = vmar.find_mapping(page) else {
            return Err(LxError::ENOMEM);
        };
        let vmo = mapping.vmo();
        if seen.insert(Arc::as_ptr(vmo) as usize) {
            objects.push(vmo.clone());
        }
        page += PAGE_SIZE;
    }
    Ok(objects)
}

/// Like [`walk_mapped`], but also writebacks each distinct MAP_SHARED
/// file-backed VMO touched by the range (Firefox / SQLite `msync(MS_SYNC)`).
fn walk_mapped_msync(vmar: &Arc<VmAddressRegion>, start: usize, end: usize) -> SysResult {
    // Every mapping is written back; the first that failed is the answer
    // (`EIO`, `ENOSPC`), as on Linux.
    let mut result = Ok(0);
    for vmo in distinct_vmos(vmar, start, end)? {
        if let Err(e) = linux_object::fs::sync_shared_file_vmo(&vmo) {
            if result.is_ok() {
                result = Err(e);
            }
        }
    }
    result
}

/// How many pages' worth of `mincore(2)` answers this kernel holds at once:
/// `PAGE_SIZE` of them, one byte each, which is the page `do_mincore` works
/// out of.
const MINCORE_CHUNK_PAGES: usize = PAGE_SIZE;

/// One byte per page of `[addr, addr + pages * PAGE_SIZE)` for `mincore(2)`,
/// bit 0 set when the page is resident, `ENOMEM` at the first page that is not
/// mapped.
///
/// Resident means "has a page-table entry": a demand-paged page nobody has
/// touched yet reports non-resident, which is exactly the distinction
/// `mincore` draws, and the one allocators use to probe address-space layout.
///
/// `addr + i * PAGE_SIZE` is safe here only because the caller bounded the
/// range first (see [`mincore_args`]).
///
/// The reservation is a page at most, and that is a floor, not a ceiling: a
/// `Vec` grows past `with_capacity` on `push`, so what really keeps this
/// allocation bounded is that [`Syscall::sys_mincore`] hands the range over a
/// page's worth of answers at a time, the way `do_mincore` does with its
/// single `__get_free_page` (mm/mincore.c). Sized straight from `len` instead,
/// this was a function of a raw machine word: `mincore(p, 1 << 63, v)` asked
/// the fixed kernel heap for 2 PiB, and that allocation cannot fail, only
/// abort the machine.
fn mincore_residency(vmar: &Arc<VmAddressRegion>, addr: usize, pages: usize) -> LxResult<Vec<u8>> {
    let mut residency = Vec::with_capacity(pages.min(MINCORE_CHUNK_PAGES));
    for i in 0..pages {
        let page = addr + i * PAGE_SIZE;
        let mapping = vmar.find_mapping(page).ok_or(LxError::ENOMEM)?;
        residency.push(mapping.query_vaddr(page).is_ok() as u8);
    }
    Ok(residency)
}

mod mempolicy;

#[cfg(test)]
mod as_rlimit_tests;

/// The eight calls that work on a range the process already has (`msync`,
/// `mincore`, the four `mlock`s and `madvise`), asked through the syscall:
/// which range each one validates, the order it judges its arguments in, and
/// what of the answer reaches the caller's buffer.
#[cfg(test)]
mod held_range_wiring_tests;

#[cfg(test)]
mod mmap_offset_tests;
#[cfg(test)]
mod stack_gap_hint_tests;

#[cfg(test)]
mod madvise_tests;

bitflags! {
    /// for the flag argument in mmap()
    pub struct MmapFlags: usize {
        #[allow(clippy::identity_op)]
        /// Changes are shared.
        const SHARED = 1 << 0;
        /// Changes are private.
        const PRIVATE = 1 << 1;
        /// Place the mapping at the exact address
        const FIXED = 1 << 4;
        /// Place the mapping at the exact address, or fail with `EEXIST`
        /// rather than replace what is already there.
        const FIXED_NOREPLACE = 1 << 20;
        /// The mapping is not backed by any file. (non-POSIX)
        const ANONYMOUS = MMAP_ANONYMOUS;
    }
}

/// MmapFlags `MMAP_ANONYMOUS` depends on arch
#[cfg(target_arch = "mips")]
const MMAP_ANONYMOUS: usize = 0x800;
#[cfg(not(target_arch = "mips"))]
const MMAP_ANONYMOUS: usize = 1 << 5;

bitflags! {
    /// for the prot argument in mmap()
    pub struct MmapProt: usize {
        #[allow(clippy::identity_op)]
        /// Data can be read
        const READ = 1 << 0;
        /// Data can be written
        const WRITE = 1 << 1;
        /// Data can be executed
        const EXEC = 1 << 2;
    }
}

impl MmapProt {
    /// convert MmapProt to MMUFlags
    fn to_flags(self) -> MMUFlags {
        // PROT_NONE (no READ/WRITE/EXEC): USER only. The arch `From<MMUFlags>`
        // conversion refuses to stamp PRESENT without R/W/X, so the PTE
        // stays absent — USER here is a mapping tag, not a hardware bit.
        //
        // Empty flags (the previous choice) broke musl's mallocng / pthread
        // stacks / ld.so: they `mmap(PROT_NONE)` then `mprotect` a slice to
        // RW. `VmMapping::protect` only copies RXW, so the raised pages had
        // READ|WRITE but no USER; the #PF error code is WRITE|USER and
        // `flags.contains(access_flags)` then ACCESS_DENIED — SIGSEGV on
        // the first store (`init` at 0x473000, `[anon]+0x1000`).
        let mut flags = MMUFlags::USER;
        if self.contains(MmapProt::READ) {
            flags |= MMUFlags::READ;
        }
        if self.contains(MmapProt::WRITE) {
            flags |= MMUFlags::WRITE;
        }
        if self.contains(MmapProt::EXEC) {
            flags |= MMUFlags::EXECUTE;
        }
        flags
    }
}

#[cfg(test)]
mod mmap_file_access_tests {
    //! The open mode a file mapping needs, which was never asked.

    use super::*;
    use linux_object::fs::OpenFlags;

    /// `MAP_SHARED|PROT_WRITE` needs a descriptor open for writing; a
    /// private writable mapping (copy on write) does not.
    #[test]
    fn a_shared_writable_mapping_needs_the_file_open_for_writing() {
        assert_eq!(
            mmap_file_access(true, true, OpenFlags::RDONLY),
            Err(LxError::EACCES)
        );
        assert_eq!(mmap_file_access(true, true, OpenFlags::RDWR), Ok(()));
        assert_eq!(
            mmap_file_access(false, true, OpenFlags::RDONLY),
            Ok(()),
            "private: copy on write"
        );
        assert_eq!(
            mmap_file_access(true, false, OpenFlags::RDONLY),
            Ok(()),
            "shared read-only"
        );
    }

    /// Every file mapping needs the descriptor open for reading, `O_WRONLY`
    /// included, whatever the protection asked for.
    #[test]
    fn every_file_mapping_needs_the_file_open_for_reading() {
        for (shared, want_write) in [(false, false), (false, true), (true, false), (true, true)] {
            assert_eq!(
                mmap_file_access(shared, want_write, OpenFlags::WRONLY),
                Err(LxError::EACCES),
                "shared={} write={}",
                shared,
                want_write
            );
        }
        assert_eq!(mmap_file_access(false, false, OpenFlags::RDONLY), Ok(()));
        // `VM_MAYWRITE`: a read-only file's shared mapping can never be
        // made writable; a private one, or a file open for writing, can.
        let full = MMUFlags::RXW | MMUFlags::USER;
        assert!(!shared_file_ceiling(full, true, OpenFlags::RDONLY).contains(MMUFlags::WRITE));
        assert!(shared_file_ceiling(full, false, OpenFlags::RDONLY).contains(MMUFlags::WRITE));
        assert!(shared_file_ceiling(full, true, OpenFlags::RDWR).contains(MMUFlags::WRITE));
        assert_eq!(
            mmap_file_access(true, true, OpenFlags::RDWR | OpenFlags::APPEND),
            Ok(())
        );
    }

    /// A dma-buf exported without `DRM_RDWR` is `O_RDONLY`, so mapping it
    /// `MAP_SHARED | PROT_WRITE` is `EACCES` as on Linux; with the flag the
    /// mapping goes through. The fd used to be `O_RDWR` whatever the export
    /// asked for.
    #[test]
    fn a_dma_buf_exported_without_drm_rdwr_cannot_be_mapped_writable() {
        use linux_object::fs::devfs::drm_scheme::{DRM_CLOEXEC, DRM_RDWR};
        use linux_object::fs::{DmaBuf, FileLike};
        use zircon_object::vm::VmObject;
        let ro = DmaBuf::from_prime(1, 0, 4096, VmObject::new_paged(1), DRM_CLOEXEC);
        assert_eq!(
            mmap_file_access(true, true, ro.flags()),
            Err(LxError::EACCES)
        );
        assert_eq!(mmap_file_access(true, false, ro.flags()), Ok(()));
        let rw = DmaBuf::from_prime(1, 0, 4096, VmObject::new_paged(1), DRM_CLOEXEC | DRM_RDWR);
        assert_eq!(mmap_file_access(true, true, rw.flags()), Ok(()));
    }
}

#[cfg(test)]
mod mmap_len_tests {
    //! `do_mmap`'s answer to a length it will not map.

    use super::*;

    /// Zero is `EINVAL` (the empty file every whole-file reader meets), the
    /// cap is `ENOMEM`, and everything between maps.
    #[test]
    fn a_zero_length_is_einval_and_only_the_cap_is_enomem() {
        assert_eq!(mmap_len_check(0), Err(LxError::EINVAL));
        assert_eq!(mmap_len_check(1), Ok(()));
        assert_eq!(mmap_len_check(PAGE_SIZE), Ok(()));
        assert_eq!(mmap_len_check(MAX_MMAP_LEN), Ok(()));
        assert_eq!(mmap_len_check(MAX_MMAP_LEN + 1), Err(LxError::ENOMEM));
        assert_eq!(mmap_len_check(usize::MAX), Err(LxError::ENOMEM));
    }
}

#[cfg(test)]
mod mmap_prot_tests {
    use super::*;
    use zircon_object::vm::MMUFlags;

    #[test]
    fn prot_none_is_no_access() {
        let flags = MmapProt::empty().to_flags();
        assert!(
            !flags.contains(MMUFlags::READ) && !flags.contains(MMUFlags::WRITE),
            "PROT_NONE must not install RW (got {:?})",
            flags
        );
        assert!(
            !flags.intersects(MMUFlags::READ | MMUFlags::WRITE | MMUFlags::EXECUTE),
            "PROT_NONE must have no access bits: {:?}",
            flags
        );
        assert!(
            flags.contains(MMUFlags::USER),
            "PROT_NONE must keep USER so a later mprotect(RW) can raise access (got {:?})",
            flags
        );
    }

    #[test]
    fn prot_read_is_user_readable_not_writable() {
        let flags = MmapProt::READ.to_flags();
        assert!(flags.contains(MMUFlags::USER | MMUFlags::READ));
        assert!(!flags.contains(MMUFlags::WRITE));
        assert!(!flags.contains(MMUFlags::EXECUTE));
    }

    #[test]
    fn prot_rx_does_not_imply_write() {
        let flags = (MmapProt::READ | MmapProt::EXEC).to_flags();
        assert!(flags.contains(MMUFlags::USER | MMUFlags::READ | MMUFlags::EXECUTE));
        assert!(!flags.contains(MMUFlags::WRITE));
    }
}

/// mlockall(2) `MCL_CURRENT`: lock all currently mapped pages.
const MCL_CURRENT: usize = 1;
/// mlockall(2) `MCL_FUTURE`: lock everything mapped from now on.
const MCL_FUTURE: usize = 2;
/// mlockall(2) `MCL_ONFAULT`: lock pages as they are faulted in.
const MCL_ONFAULT: usize = 4;

/// Validate an mlockall(2) `flags` word. Pure, so the matrix is unit-testable:
/// empty or unknown flags are `EINVAL`, and `MCL_ONFAULT` is only meaningful
/// alongside `MCL_CURRENT`/`MCL_FUTURE` — the exact rules from the man page.
/// `can_do_mlock()`: a nonzero `RLIMIT_MEMLOCK` soft limit, or
/// `CAP_IPC_LOCK`.
fn mlock_permitted(limit_cur: u64, cap_ipc_lock: bool) -> LxResult<()> {
    if limit_cur != 0 || cap_ipc_lock {
        Ok(())
    } else {
        Err(LxError::EPERM)
    }
}

/// `do_mlock`'s `locked > lock_limit && !capable(CAP_IPC_LOCK)`: `pages`
/// against the limit in pages, which `RLIM_INFINITY` never reaches.
fn mlock_within_limit(pages: usize, limit_cur: u64, cap_ipc_lock: bool) -> LxResult<()> {
    if cap_ipc_lock || pages as u64 <= limit_cur / PAGE_SIZE as u64 {
        Ok(())
    } else {
        Err(LxError::ENOMEM)
    }
}

fn check_mlockall_flags(flags: usize) -> SysResult {
    if flags == 0 || flags & !(MCL_CURRENT | MCL_FUTURE | MCL_ONFAULT) != 0 {
        return Err(LxError::EINVAL);
    }
    if flags == MCL_ONFAULT {
        return Err(LxError::EINVAL);
    }
    Ok(0)
}

#[cfg(test)]
mod mlockall_flag_tests;

#[cfg(test)]
mod user_range_tests {
    //! `(addr, len)` is the pair every memory syscall takes straight from
    //! userspace, and `roundup_pages` -- the first thing each of them did with
    //! it -- rounds with a wrapping add. So the lengths that name almost the
    //! whole address space are precisely the ones that arrived looking like an
    //! empty range, and an empty range is what every one of these calls answers
    //! with success.

    use super::{roundup_pages, user_range, UserRange, USER_ASPACE_END};

    const PAGE: usize = 4096;

    #[test]
    fn a_length_of_zero_names_no_page() {
        assert_eq!(user_range(0x1000, 0), UserRange::Empty);
        assert_eq!(user_range(0, 0), UserRange::Empty);
        assert_eq!(user_range(USER_ASPACE_END, 0), UserRange::Empty);
    }

    #[test]
    fn a_length_rounds_up_to_whole_pages() {
        assert_eq!(user_range(0x1000, 1), UserRange::Pages(PAGE));
        assert_eq!(user_range(0x1000, PAGE), UserRange::Pages(PAGE));
        assert_eq!(user_range(0x1000, PAGE + 1), UserRange::Pages(2 * PAGE));
    }

    #[test]
    fn every_length_whose_round_up_wraps_is_out_of_range_and_not_empty() {
        // `ceil` is `x.wrapping_add(align - 1) / align`, so the last page's
        // worth of lengths -- 4095 of them -- all round to zero. Each one names
        // essentially the whole address space, and each one used to walk zero
        // pages and report success.
        for len in (usize::MAX - 4094)..=usize::MAX {
            assert_eq!(roundup_pages(len), 0, "roundup_pages({:#x})", len);
            assert_eq!(
                user_range(0x1000, len),
                UserRange::Beyond,
                "len = {:#x}",
                len
            );
        }
    }

    #[test]
    fn the_largest_length_that_rounds_up_cleanly_still_runs_off_the_end() {
        // One below the wrapping set, the round-up is exact -- 2^64 - 4096 --
        // and it is the addition that goes over. A release kernel wraps it to
        // an end below `addr`; a test build panics on the same line.
        let len = usize::MAX - 4095;
        assert_eq!(roundup_pages(len), len);
        assert_eq!(0x1000usize.checked_add(len), None);
        assert_eq!(user_range(0x1000, len), UserRange::Beyond);
    }

    #[test]
    fn a_range_that_ends_exactly_at_the_top_of_the_address_space_is_taken() {
        assert_eq!(
            user_range(USER_ASPACE_END - PAGE, PAGE),
            UserRange::Pages(PAGE)
        );
    }

    #[test]
    fn a_range_that_ends_one_byte_past_the_top_is_not() {
        assert_eq!(
            user_range(USER_ASPACE_END - PAGE, PAGE + 1),
            UserRange::Beyond
        );
        assert_eq!(user_range(USER_ASPACE_END, PAGE), UserRange::Beyond);
    }

    #[test]
    fn the_end_that_is_bounded_is_the_rounded_one() {
        // The round-up is what the caller's pages actually cover, so it is the
        // number that has to fit -- not the raw `len`. The two only come apart
        // for an address that is not page-aligned, which is what `mremap` hands
        // over before it checks alignment and what `mlock`'s stretched span is
        // built from; bounding `len` instead lets a range in whose last page is
        // off the end, and the walk behind it then runs past the address space.
        let odd = USER_ASPACE_END - PAGE + 1;
        assert_eq!(user_range(odd, PAGE - 1), UserRange::Beyond);
        // A page lower down, the same unaligned address is fine: it is the
        // rounded end running off the top that refuses the one above, not the
        // alignment.
        assert_eq!(user_range(odd - PAGE, PAGE - 1), UserRange::Pages(PAGE));
    }

    #[test]
    fn a_length_the_round_up_survives_can_still_be_absurd() {
        // 2^63 rounds cleanly and adds cleanly; what refuses it is the address
        // space. `mincore` sized a `Vec` from exactly this: 2^51 pages, from an
        // allocation that cannot fail, only abort.
        assert_eq!(roundup_pages(1 << 63), 1 << 63);
        assert!(0x1000usize.checked_add(1 << 63).is_some());
        assert_eq!(user_range(0x1000, 1 << 63), UserRange::Beyond);
    }
}

#[cfg(test)]
mod mm_range_tests {
    //! The same hostile `(addr, len)` asked of every memory syscall that takes
    //! one. The errnos differ between them -- that is the man pages, not an
    //! accident -- but "success over a range I never looked at" is not among
    //! them anywhere.

    use super::{
        brk_target, madvise_args, mincore_args, mlock_args, mprotect_args, mremap_args, msync_args,
        munmap_args, roundup_pages, USER_ASPACE_END,
    };
    use alloc::vec::Vec;
    use linux_object::error::LxError;

    const PAGE: usize = 4096;
    const MS_ASYNC: usize = 1;
    const MS_INVALIDATE: usize = 2;
    const MS_SYNC: usize = 4;
    const MADV_NORMAL: usize = 0;
    const MADV_DONTNEED: usize = 4;

    /// The lengths that used to arrive looking like an empty range, plus the
    /// one whose round-up is clean and whose addition is not, plus one that
    /// survives both and is still bigger than the address space.
    const HOSTILE: [usize; 4] = [usize::MAX, usize::MAX - 4094, usize::MAX - 4095, 1 << 63];

    /// Every taker of a `(addr, len)` pair, by name, so a syscall left out of
    /// the rule shows up as a name rather than as a line number.
    fn answers(addr: usize, len: usize) -> Vec<(&'static str, Result<(), LxError>)> {
        vec![
            ("munmap", munmap_args(addr, len).map(|_| ())),
            ("mprotect", mprotect_args(addr, len).map(|_| ())),
            ("msync", msync_args(addr, len, MS_SYNC).map(|_| ())),
            ("mincore", mincore_args(addr, len).map(|_| ())),
            (
                "madvise",
                madvise_args(addr, len, MADV_DONTNEED).map(|_| ()),
            ),
            ("mlock", mlock_args(addr, len).map(|_| ())),
            ("mremap", mremap_args(addr, len, len, false).map(|_| ())),
        ]
    }

    #[test]
    fn no_memory_syscall_takes_a_length_that_names_the_whole_address_space() {
        for len in HOSTILE {
            for (name, answer) in answers(0x1000, len) {
                // msync and mlock round with a wrapping add, as Linux does,
                // and a length within a page of `SIZE_MAX` rounds to nothing:
                // success, on Linux too. See the test below.
                let wraps_to_nothing = len.wrapping_add(PAGE - 1) & !(PAGE - 1) == 0;
                if matches!(name, "msync" | "mlock") && wraps_to_nothing {
                    assert_eq!(answer, Ok(()), "{} len={:#x}", name, len);
                    continue;
                }
                assert!(answer.is_err(), "{} accepted len={:#x}", name, len);
            }
        }
    }

    #[test]
    fn msync_and_mlock_round_the_length_with_linuxs_wrapping_add() {
        // `mm/msync.c`: `len = (len + ~PAGE_MASK) & PAGE_MASK;` and an empty
        // range is 0. `mm/mlock.c` the same, and an end below the start is
        // EINVAL (`apply_vma_lock_flags`).
        assert_eq!(msync_args(0x1000, usize::MAX, MS_SYNC), Ok(None));
        assert_eq!(mlock_args(0x1000, usize::MAX), Ok(None));
        assert_eq!(
            msync_args(0x1000, usize::MAX - 4095, MS_SYNC),
            Err(LxError::ENOMEM)
        );
        assert_eq!(mlock_args(0x1000, usize::MAX - 4095), Err(LxError::EINVAL));
        // An unaligned address with no length still covers its page.
        assert_eq!(mlock_args(0x1001, 0), Ok(Some((0x1000, 0x2000))));
    }

    #[test]
    fn madvise_past_the_address_space_is_a_hole_and_a_wrap_is_einval() {
        // `do_madvise`: a length whose round-up wraps, or an end below the
        // start, is EINVAL; a range that merely runs past the top finds a
        // hole in the VMA walk, which is ENOMEM.
        assert_eq!(
            madvise_args(0x1000, usize::MAX, MADV_DONTNEED),
            Err(LxError::EINVAL)
        );
        assert_eq!(
            madvise_args(0x1000, usize::MAX - 4095, MADV_DONTNEED),
            Err(LxError::EINVAL)
        );
        assert_eq!(
            madvise_args(0x1000, 1 << 63, MADV_DONTNEED),
            Err(LxError::ENOMEM)
        );
    }

    #[test]
    fn each_one_refuses_it_the_way_its_own_man_page_does() {
        let len = usize::MAX;
        assert_eq!(munmap_args(0x1000, len), Err(LxError::EINVAL));
        assert_eq!(mprotect_args(0x1000, len), Err(LxError::ENOMEM));
        assert_eq!(msync_args(0x1000, len, MS_SYNC), Ok(None));
        assert_eq!(mincore_args(0x1000, len), Err(LxError::ENOMEM));
        assert_eq!(
            madvise_args(0x1000, len, MADV_DONTNEED),
            Err(LxError::EINVAL)
        );
        assert_eq!(mlock_args(0x1000, len), Ok(None));
        assert_eq!(mlock_args(0x1000, 1 << 63), Err(LxError::ENOMEM));
        assert_eq!(mremap_args(0x1000, len, PAGE, false), Err(LxError::EINVAL));
        // `usize::MAX` rounds to nothing, which `!PAGE_ALIGN(new_len)` refuses
        // whether or not a destination was named.
        assert_eq!(mremap_args(0x1000, PAGE, len, false), Err(LxError::EINVAL));
        assert_eq!(mremap_args(0x1000, PAGE, len, true), Err(LxError::EINVAL));
    }

    #[test]
    fn an_empty_range_is_a_bad_argument_only_to_the_two_that_must_move_something() {
        assert_eq!(munmap_args(0x1000, 0), Err(LxError::EINVAL));
        assert_eq!(mremap_args(0x1000, 0, PAGE, false), Err(LxError::EINVAL));
        assert_eq!(mremap_args(0x1000, PAGE, 0, false), Err(LxError::EINVAL));
        // The rest answer an honest zero. `mprotect` in particular: Linux
        // returns before it looks at a single VMA, and the VMAR below refuses
        // a zero-length protect, so this is the difference between 0 and a
        // logged incomplete transition -- or a hard EINVAL under W^X enforce.
        assert_eq!(mprotect_args(0x1000, 0), Ok(None));
        assert_eq!(msync_args(0x1000, 0, MS_SYNC), Ok(None));
        assert_eq!(mincore_args(0x1000, 0), Ok(0));
        assert_eq!(madvise_args(0x1000, 0, MADV_DONTNEED), Ok(None));
        assert_eq!(mlock_args(0x1000, 0), Ok(None));
    }

    #[test]
    fn an_unaligned_address_is_einval_everywhere_but_mlock() {
        for (name, answer) in answers(0x1001, PAGE) {
            if name == "mlock" {
                // mlock(2) rounds the address DOWN instead of refusing it.
                assert!(answer.is_ok(), "mlock refused an unaligned address");
                continue;
            }
            assert_eq!(
                answer,
                Err(LxError::EINVAL),
                "{} on an unaligned address",
                name
            );
        }
    }

    #[test]
    fn an_address_aligned_to_less_than_a_page_is_still_unaligned() {
        // The check is `addr % PAGE_SIZE`, and every case above hands over an
        // ODD address -- so a check that had decayed to "is it even" would pass
        // the lot. Half a page is what a caller gets from an 8- or 2048-byte
        // alignment and hands straight to `mprotect`.
        for (name, answer) in answers(0x1000 + PAGE / 2, PAGE) {
            if name == "mlock" {
                // mlock(2) rounds the address DOWN instead of refusing it.
                assert!(answer.is_ok(), "mlock refused an unaligned address");
                continue;
            }
            assert_eq!(
                answer,
                Err(LxError::EINVAL),
                "{} on an address aligned to half a page",
                name
            );
        }
    }

    #[test]
    fn mremaps_new_length_is_not_measured_from_the_old_address() {
        // `may_move` places the new mapping wherever it likes, so the new
        // length is bounded against the address space as a whole. Anchored at
        // `old_addr` instead, a grow of a mapping near the top of the space is
        // refused for a room problem that moving it is there to solve.
        let old = USER_ASPACE_END - PAGE;
        assert_eq!(
            mremap_args(old, PAGE, 16 * PAGE, false),
            Ok((PAGE, 16 * PAGE))
        );
    }

    #[test]
    fn mlock_rounds_the_address_down_and_stretches_the_length_over_it() {
        // `mlock(0x1001, PAGE)` covers two pages on Linux, not one:
        // `len = PAGE_ALIGN(len + offset_in_page(start))`.
        assert_eq!(mlock_args(0x1001, PAGE), Ok(Some((0x1000, 0x3000))));
        assert_eq!(mlock_args(0x1000, PAGE), Ok(Some((0x1000, 0x2000))));
        assert_eq!(mlock_args(0x1fff, 1), Ok(Some((0x1000, 0x2000))));
    }

    #[test]
    fn mlock_bounds_the_sum_and_not_only_the_length() {
        // The old order rounded AFTER the addition -- `checked_add(len).map(
        // roundup_pages)` -- so a sum of `usize::MAX` gave an end of zero,
        // which is below every start: the walk that proves the range is mapped
        // ran zero times and `mlock` reported the whole space locked.
        let addr = 0x1000;
        assert_eq!(roundup_pages(addr + (usize::MAX - addr)), 0);
        // On Linux that end wraps below the start, which is EINVAL.
        assert_eq!(mlock_args(addr, usize::MAX - addr), Err(LxError::EINVAL));
    }

    #[test]
    fn the_last_page_of_the_address_space_is_still_usable() {
        let top = USER_ASPACE_END - PAGE;
        assert_eq!(munmap_args(top, PAGE), Ok(PAGE));
        assert_eq!(mprotect_args(top, PAGE), Ok(Some(PAGE)));
        assert_eq!(msync_args(top, PAGE, MS_SYNC), Ok(Some(PAGE)));
        assert_eq!(mincore_args(top, PAGE), Ok(1));
        assert_eq!(madvise_args(top, PAGE, MADV_DONTNEED), Ok(Some(PAGE)));
        assert_eq!(mlock_args(top, PAGE), Ok(Some((top, USER_ASPACE_END))));
        assert_eq!(mremap_args(top, PAGE, PAGE, false), Ok((PAGE, PAGE)));
    }

    #[test]
    fn mincore_counts_pages_and_not_bytes() {
        assert_eq!(mincore_args(0x1000, 1), Ok(1));
        assert_eq!(mincore_args(0x1000, PAGE), Ok(1));
        assert_eq!(mincore_args(0x1000, PAGE + 1), Ok(2));
    }

    #[test]
    fn msync_keeps_the_flag_rules_it_already_had() {
        assert_eq!(msync_args(0x1000, PAGE, 8), Err(LxError::EINVAL));
        assert_eq!(
            msync_args(0x1000, PAGE, MS_SYNC | MS_ASYNC),
            Err(LxError::EINVAL)
        );
        assert_eq!(msync_args(0x1000, PAGE, 0), Ok(Some(PAGE)));
        assert_eq!(msync_args(0x1000, PAGE, MS_INVALIDATE), Ok(Some(PAGE)));
    }

    #[test]
    fn madvise_keeps_rejecting_advice_it_does_not_know() {
        assert_eq!(madvise_args(0x1000, PAGE, 7), Err(LxError::EINVAL));
        assert_eq!(madvise_args(0x1000, PAGE, MADV_NORMAL), Ok(Some(PAGE)));
    }

    #[test]
    fn brk_keeps_the_old_break_for_one_it_cannot_reach() {
        let heap = 0x40_0000;
        // The whole of it in one line: `roundup_pages(usize::MAX)` is 0, zero
        // is below the current break, so the shrink branch took `brk(-1)` and
        // moved the program's heap end to address 0 -- under its own text.
        assert_eq!(roundup_pages(usize::MAX), 0);
        assert_eq!(brk_target(usize::MAX, heap), None);
        assert_eq!(brk_target(USER_ASPACE_END + 1, heap), None);
        assert_eq!(brk_target(heap - 1, heap), None);
    }

    #[test]
    fn brk_rounds_a_break_it_can_reach_up_to_a_page() {
        let heap = 0x40_0000;
        assert_eq!(brk_target(heap, heap), Some(heap));
        assert_eq!(brk_target(heap + 1, heap), Some(heap + PAGE));
        assert_eq!(brk_target(USER_ASPACE_END, heap), Some(USER_ASPACE_END));
    }
}

#[cfg(test)]
mod brk_data_rlimit_tests {
    //! `RLIMIT_DATA` against the break the caller names. The limit was stored
    //! and reported and never once consulted, so these pin that it is.

    use super::*;

    const HEAP: usize = 0x40_0000;

    #[test]
    fn the_default_limit_allows_any_break() {
        for brk in [HEAP, HEAP + PAGE_SIZE, HEAP + (1 << 40), usize::MAX] {
            assert!(
                brk_within_data_rlimit(brk, HEAP, RLIM_INFINITY),
                "brk {:#x} under no limit",
                brk
            );
        }
    }

    #[test]
    fn a_break_inside_the_budget_is_allowed_and_one_past_it_is_not() {
        // `ulimit -d 64`, which is 64 KiB of heap.
        let rlim = 64 * 1024;
        assert!(brk_within_data_rlimit(HEAP, HEAP, rlim));
        assert!(brk_within_data_rlimit(HEAP + rlim as usize, HEAP, rlim));
        assert!(!brk_within_data_rlimit(
            HEAP + rlim as usize + 1,
            HEAP,
            rlim
        ));
    }

    #[test]
    fn only_rlim_infinity_itself_turns_the_limit_off() {
        // Linux spells it `if (rlim < RLIM_INFINITY)`, so one below the
        // sentinel is a real limit -- and one no heap can reach, which is
        // what a program that set it wants.
        // The heap base has to be 0 for a size that big to exist at all.
        assert!(!brk_within_data_rlimit(usize::MAX, 0, RLIM_INFINITY - 1));
        assert!(brk_within_data_rlimit(usize::MAX, 0, RLIM_INFINITY));
    }

    #[test]
    fn a_break_below_where_the_heap_starts_does_not_wrap_the_subtraction() {
        // `brk_plan` refuses it afterwards; this only has to not wrap into a
        // huge "size" that every limit rejects (a build with overflow checks
        // would panic here instead).
        assert!(brk_within_data_rlimit(HEAP - PAGE_SIZE, HEAP, 0));
    }

    #[test]
    fn a_zero_limit_allows_only_an_empty_heap() {
        assert!(brk_within_data_rlimit(HEAP, HEAP, 0));
        assert!(!brk_within_data_rlimit(HEAP + 1, HEAP, 0));
    }
}

#[cfg(test)]
mod brk_plan_tests {
    //! The number `brk(2)` stores and returns, against the page it maps.

    use super::*;

    const HEAP: usize = 0x40_0000;

    /// `sbrk(100)`: the break moves by 100, the mapping by a page.
    #[test]
    fn the_break_stored_is_the_one_asked_for_not_the_page() {
        let plan = brk_plan(HEAP + 100, HEAP, HEAP).unwrap();
        assert_eq!(plan.brk, HEAP + 100);
        assert_eq!(plan.mapped_end, HEAP + PAGE_SIZE);
        assert_eq!(plan.moved, BrkMove::Grow);
    }

    /// A move that stays on the last page, up or down, maps nothing and
    /// still moves the break.
    #[test]
    fn a_move_within_the_last_page_is_bookkeeping_only() {
        let plan = brk_plan(HEAP + 200, HEAP + 100, HEAP).unwrap();
        assert_eq!((plan.brk, plan.moved), (HEAP + 200, BrkMove::WithinPage));
        let plan = brk_plan(HEAP + 50, HEAP + 100, HEAP).unwrap();
        assert_eq!((plan.brk, plan.moved), (HEAP + 50, BrkMove::WithinPage));
        assert_eq!(plan.mapped_end, HEAP + PAGE_SIZE);
        // Exactly on the page boundary, from an unaligned break on it.
        let plan = brk_plan(HEAP + PAGE_SIZE, HEAP + 100, HEAP).unwrap();
        assert_eq!(plan.moved, BrkMove::WithinPage);
    }

    /// Across pages, the mapping shrinks or grows, and the break is still
    /// the number asked for.
    #[test]
    fn across_a_page_the_mapping_moves_with_it() {
        let plan = brk_plan(HEAP + 100, HEAP + 2 * PAGE_SIZE, HEAP).unwrap();
        assert_eq!((plan.brk, plan.moved), (HEAP + 100, BrkMove::Shrink));
        assert_eq!(plan.mapped_end, HEAP + PAGE_SIZE);
        let plan = brk_plan(HEAP + PAGE_SIZE + 1, HEAP + 100, HEAP).unwrap();
        assert_eq!(plan.moved, BrkMove::Grow);
        assert_eq!(plan.mapped_end, HEAP + 2 * PAGE_SIZE);
        assert_eq!(brk_plan(HEAP - 1, HEAP, HEAP), None);
    }

    /// A shrink whose unmap failed must not report the lower break.
    ///
    /// Copilot raised this on the #1475 review, after the merge. The pages
    /// above the break are the ones a later grow hands straight back --
    /// `new_brk_aligned <= mapped_brk` is bookkeeping only -- so a break
    /// reported as lower over pages that are still mapped is exactly the
    /// non-zero `calloc` this whole branch exists to prevent, and silent.
    #[test]
    fn a_shrink_whose_unmap_failed_keeps_the_old_break() {
        assert_eq!(
            shrunk_brk(HEAP + 100, HEAP + 2 * PAGE_SIZE, true),
            HEAP + 100
        );
        assert_eq!(
            shrunk_brk(HEAP + 100, HEAP + 2 * PAGE_SIZE, false),
            HEAP + 2 * PAGE_SIZE,
            "the pages are still there, so the break has not moved"
        );
    }
}

#[cfg(test)]
mod mm_walk_tests {
    //! `msync`, `mlock`/`munlock` and `mincore` all answer the same question --
    //! "is every page of this range mapped?" -- and all three walked it
    //! themselves. A real root VMAR fits in a unit test in this crate, so the
    //! walk can be asked rather than reasoned about.

    use super::{
        distinct_vmos, mincore_residency, mlock_args, walk_mapped, walk_mapped_msync, PAGE_SIZE,
    };
    use alloc::sync::Arc;
    use linux_object::error::LxError;
    use zircon_object::vm::{MMUFlags, VmAddressRegion, VmObject};

    /// A root VMAR with `pages` pages mapped at `base`, and nothing after
    /// them.
    ///
    /// Every caller passes a `base` of its own. Under libos a root VMAR is
    /// backed by the *host* process's address space, so two of these tests
    /// running at once at the same base fight over the same host mapping --
    /// and `cargo test` runs them at once while the CI job pins
    /// `--test-threads=1`, which is the one arrangement where that never
    /// shows. A base is also well clear of `vm.mmap_min_addr`, which is what a
    /// low test mapping runs into on a CI runner and not here.
    fn mapped(base: usize, pages: usize) -> (Arc<VmAddressRegion>, usize) {
        assert!(base >= 0x100_0000 && base.is_multiple_of(PAGE_SIZE));
        let vmar = VmAddressRegion::new_root();
        let addr = vmar.addr() + base;
        // `map_range: false` is what makes this an anonymous `mmap` and not
        // something else: `VmAddressRegion::map`/`map_at` pass `true` and
        // install a PTE for every page up front, so `mincore` over one of
        // those answers "resident" for pages nobody has ever touched and the
        // distinction it exists to draw never appears.
        vmar.map_ext_min(
            Some(base),
            VmObject::new_paged(pages),
            0,
            pages * PAGE_SIZE,
            MMUFlags::RXW,
            MMUFlags::READ | MMUFlags::WRITE | MMUFlags::USER,
            false,
            false,
            false,
            0,
        )
        .unwrap();
        assert!(
            vmar.find_mapping(addr + pages * PAGE_SIZE).is_none(),
            "the page after the mapping is mapped, so the hole tests below \
             would pass for the wrong reason"
        );
        (vmar, addr)
    }

    #[test]
    fn a_range_that_is_mapped_end_to_end_is_accepted() {
        let (vmar, addr) = mapped(0x100_0000, 3);
        assert_eq!(walk_mapped(&vmar, addr, addr + 3 * PAGE_SIZE), Ok(0));
    }

    #[test]
    fn the_walk_stops_at_the_first_page_that_is_not_mapped() {
        let (vmar, addr) = mapped(0x200_0000, 2);
        assert_eq!(
            walk_mapped(&vmar, addr, addr + 3 * PAGE_SIZE),
            Err(LxError::ENOMEM)
        );
        // And a range that starts in the hole, not just one that ends there.
        assert_eq!(
            walk_mapped(&vmar, addr + 2 * PAGE_SIZE, addr + 3 * PAGE_SIZE),
            Err(LxError::ENOMEM)
        );
    }

    #[test]
    fn an_empty_walk_is_vacuously_true() {
        let (vmar, addr) = mapped(0x300_0000, 1);
        assert_eq!(walk_mapped(&vmar, addr, addr), Ok(0));
        // Including one whose end is below its start, which is what the
        // wrapped `addr + roundup_pages(len)` used to hand it.
        assert_eq!(walk_mapped(&vmar, addr, 0), Ok(0));
    }

    #[test]
    fn mlock_validates_the_page_its_own_rounding_added() {
        // One page mapped. `mlock(addr + 1, PAGE_SIZE)` names bytes in two
        // pages, and mlock(2) rounds to cover both -- so the second one, which
        // is a hole, has to make this ENOMEM. Bounding `roundup_pages(len)`
        // instead of the sum would have let it through.
        let (vmar, addr) = mapped(0x400_0000, 1);
        let (start, end) = mlock_args(addr + 1, PAGE_SIZE).unwrap().unwrap();
        assert_eq!((start, end), (addr, addr + 2 * PAGE_SIZE));
        assert_eq!(walk_mapped(&vmar, start, end), Err(LxError::ENOMEM));

        // The same call one byte shorter stays inside the page it started in.
        let (start, end) = mlock_args(addr + 1, PAGE_SIZE - 1).unwrap().unwrap();
        assert_eq!((start, end), (addr, addr + PAGE_SIZE));
        assert_eq!(walk_mapped(&vmar, start, end), Ok(0));
    }

    #[test]
    fn mincore_calls_a_touched_page_resident_and_an_untouched_one_not() {
        // Nothing has been touched yet: the mapping exists, the pages are
        // demand-paged, and `mincore` draws exactly that distinction -- which
        // is what allocators use it for.
        let (vmar, addr) = mapped(0x500_0000, 2);
        assert_eq!(mincore_residency(&vmar, addr, 2), Ok(vec![0, 0]));
        vmar.handle_page_fault(addr, MMUFlags::READ).unwrap();
        assert_eq!(mincore_residency(&vmar, addr, 1), Ok(vec![1]));
        // Its neighbour reads resident too, and that is not a bug: a fault
        // here maps the pages around it (`fault_around`), so one touch really
        // does leave both present, and `mincore` is reporting what the page
        // tables say. The half that matters is the one above -- a mapping
        // nobody has touched reads as absent -- because that is the
        // distinction `mincore` exists to draw and the one allocators probe
        // for.
        assert_eq!(mincore_residency(&vmar, addr, 2), Ok(vec![1, 1]));
    }

    #[test]
    fn mincore_gives_up_at_the_first_page_that_is_not_mapped() {
        let (vmar, addr) = mapped(0x700_0000, 2);
        assert_eq!(mincore_residency(&vmar, addr, 2).map(|v| v.len()), Ok(2));
        assert_eq!(mincore_residency(&vmar, addr, 3), Err(LxError::ENOMEM));
    }

    #[test]
    fn mincore_says_enomem_at_the_first_hole_instead_of_reserving_for_the_rest() {
        // The page count here is what `mincore(0, TASK_SIZE, v)` produces after
        // the range check: 2^35 pages. Reserving one byte per page for it asks
        // the kernel heap for 32 GiB, from an allocation that cannot fail --
        // only abort the machine. The walk gives up on the first page.
        let (vmar, addr) = mapped(0x600_0000, 1);
        assert_eq!(
            mincore_residency(&vmar, addr, 1 << 35),
            Err(LxError::ENOMEM)
        );
    }

    /// A second object mapped straight behind the first, so a range can span
    /// two of them.
    fn map_another(vmar: &Arc<VmAddressRegion>, base: usize, pages: usize) {
        vmar.map_ext_min(
            Some(base),
            VmObject::new_paged(pages),
            0,
            pages * PAGE_SIZE,
            MMUFlags::RXW,
            MMUFlags::READ | MMUFlags::WRITE | MMUFlags::USER,
            false,
            false,
            false,
            0,
        )
        .unwrap();
    }

    #[test]
    fn every_object_the_range_touches_is_written_back_once() {
        // `msync(MS_SYNC)` over a span has to reach every object in it, and
        // reach each one once. Both halves are invisible from the value the
        // syscall returns: an object skipped is a file whose stores never
        // land -- Firefox's and SQLite's reason for calling this at all -- and
        // a repeat is the whole object written again for every page of it.
        let (vmar, addr) = mapped(0x700_0000, 2);
        map_another(&vmar, 0x700_0000 + 2 * PAGE_SIZE, 1);

        assert_eq!(
            distinct_vmos(&vmar, addr, addr + PAGE_SIZE).unwrap().len(),
            1
        );
        assert_eq!(
            distinct_vmos(&vmar, addr, addr + 2 * PAGE_SIZE)
                .unwrap()
                .len(),
            1,
            "two pages of one object are one writeback, not two"
        );
        assert_eq!(
            distinct_vmos(&vmar, addr, addr + 3 * PAGE_SIZE)
                .unwrap()
                .len(),
            2,
            "the second object in the range was not reached"
        );
        assert!(
            distinct_vmos(&vmar, addr, addr).unwrap().is_empty(),
            "an empty range touches nothing"
        );
        assert_eq!(walk_mapped_msync(&vmar, addr, addr + 3 * PAGE_SIZE), Ok(0));
    }

    #[test]
    fn the_writeback_walk_stops_at_a_hole_like_the_plain_one() {
        // `msync(2)` owes its caller the same ENOMEM as `mlock`: a range with
        // a hole is not a range this syscall succeeded over.
        let (vmar, addr) = mapped(0x800_0000, 2);
        assert_eq!(
            walk_mapped_msync(&vmar, addr, addr + 3 * PAGE_SIZE),
            Err(LxError::ENOMEM)
        );
        assert_eq!(
            distinct_vmos(&vmar, addr + 2 * PAGE_SIZE, addr + 3 * PAGE_SIZE).err(),
            Some(LxError::ENOMEM),
            "a range that starts in the hole"
        );
    }
}

#[cfg(test)]
mod mmap_flag_tests {
    //! `mmap`'s flag word carries two things that are not bitmasks: the kind
    //! of mapping, which is a small enum in the low four bits, and
    //! `MAP_FIXED_NOREPLACE`, which was not named at all and so was dropped.

    use super::*;

    /// `MAP_FIXED_NOREPLACE` means "exactly here, or fail". Dropped by
    /// `from_bits_truncate`, it left a plain hint: the mapping went wherever
    /// there was room and the call reported success, which is the one
    /// outcome the flag exists to rule out.
    #[test]
    fn fixed_noreplace_is_a_placement_and_not_a_hint() {
        let raw = MmapFlags::from_bits_truncate(0x10_0000);
        assert!(
            raw.contains(MmapFlags::FIXED_NOREPLACE),
            "the bit is being dropped again"
        );
        assert_eq!(mmap_placement(raw), Placement::FixedNoReplace);
    }

    /// It implies `MAP_FIXED` and wins over it: `do_mmap` sets the FIXED bit
    /// itself, and then refuses to replace anything all the same.
    #[test]
    fn fixed_noreplace_wins_over_fixed() {
        assert_eq!(
            mmap_placement(MmapFlags::FIXED | MmapFlags::FIXED_NOREPLACE),
            Placement::FixedNoReplace
        );
        assert_eq!(mmap_placement(MmapFlags::FIXED), Placement::Fixed);
        assert_eq!(mmap_placement(MmapFlags::empty()), Placement::Hint);
        assert_eq!(mmap_placement(MmapFlags::ANONYMOUS), Placement::Hint);
    }

    /// The bit is the one the uapi headers give it. If it drifts, the flag
    /// goes back to being dropped and nothing else complains.
    #[test]
    fn the_placement_bits_are_the_ones_userspace_sends() {
        assert_eq!(MmapFlags::FIXED.bits(), 0x10);
        assert_eq!(MmapFlags::FIXED_NOREPLACE.bits(), 0x10_0000);
    }

    /// `MAP_TYPE` is an enum, not a bitmask. Read with `contains(SHARED)` a
    /// word naming no kind at all came out private, which is a mapping the
    /// caller never asked for.
    #[test]
    fn a_mapping_that_names_no_kind_is_refused() {
        assert_eq!(mmap_shared(0, true), Err(LxError::EINVAL));
        assert_eq!(mmap_shared(0, false), Err(LxError::EINVAL));
        // ... including when the rest of the word is full of valid flags.
        assert_eq!(
            mmap_shared(MMAP_ANONYMOUS | MmapFlags::FIXED.bits(), true),
            Err(LxError::EINVAL)
        );
    }

    #[test]
    fn shared_and_private_are_the_two_ordinary_answers() {
        for anonymous in [true, false] {
            assert_eq!(mmap_shared(MAP_SHARED, anonymous), Ok(true));
            assert_eq!(mmap_shared(MAP_PRIVATE, anonymous), Ok(false));
            // The high bits of the word are not part of the kind.
            assert_eq!(
                mmap_shared(MAP_PRIVATE | MMAP_ANONYMOUS | 0x10_0000, anonymous),
                Ok(false)
            );
        }
    }

    /// `MAP_SHARED_VALIDATE` is the value 3, not a third bit, and it is a
    /// file-mapping answer: Linux's anonymous arm is a second `switch` that
    /// knows only `MAP_SHARED` and `MAP_PRIVATE`.
    #[test]
    fn the_kind_is_read_from_its_own_four_bits_and_not_from_the_rest() {
        // `MAP_TYPE` is the low four bits; `MAP_FIXED` (0x10) and everything
        // above it are ordinary flags that live outside it. Every case here
        // passes a bare kind, so a mask that reached one bit further would turn
        // the most ordinary call there is -- `mmap(.., MAP_SHARED | MAP_FIXED,
        // ..)`, which is how every loader places a segment -- into a kind
        // nobody named, and `EINVAL`.
        const MAP_FIXED: usize = 0x10;
        const MAP_ANONYMOUS: usize = 0x20;
        const MAP_NORESERVE: usize = 0x4000;
        for extra in [
            MAP_FIXED,
            MAP_ANONYMOUS,
            MAP_FIXED | MAP_ANONYMOUS,
            MAP_NORESERVE,
        ] {
            assert_eq!(
                mmap_shared(MAP_SHARED | extra, false),
                Ok(true),
                "shared with {:#x}",
                extra
            );
            assert_eq!(
                mmap_shared(MAP_PRIVATE | extra, true),
                Ok(false),
                "private with {:#x}",
                extra
            );
        }
    }

    #[test]
    fn shared_validate_is_a_file_mapping_answer_only() {
        assert_eq!(mmap_shared(MAP_SHARED_VALIDATE, false), Ok(true));
        assert_eq!(mmap_shared(MAP_SHARED_VALIDATE, true), Err(LxError::EINVAL));
    }

    /// `MAP_SHARED_VALIDATE` validates: a flag outside `LEGACY_MAP_MASK`
    /// (`MAP_SYNC`, `MAP_FIXED_NOREPLACE`, a bit nobody has defined) is
    /// `EOPNOTSUPP`, which is the answer the kind exists to give and the one
    /// a `MAP_SYNC` probe reads to learn the mapping would not be what it
    /// asked for.
    #[test]
    fn shared_validate_refuses_the_flags_it_does_not_know() {
        const MAP_SYNC: usize = 0x80000;
        const MAP_FIXED_NOREPLACE: usize = 0x100000;
        for unknown in [MAP_SYNC, MAP_FIXED_NOREPLACE, 1 << 25] {
            assert_eq!(
                shared_validate_flags(MAP_SHARED_VALIDATE | unknown),
                Err(LxError::EOPNOTSUPP),
                "{:#x}",
                unknown
            );
            // Plain MAP_SHARED and MAP_PRIVATE ignore the same bits, as they
            // always did: only the validating kind looks.
            assert_eq!(shared_validate_flags(MAP_SHARED | unknown), Ok(()));
            assert_eq!(shared_validate_flags(MAP_PRIVATE | unknown), Ok(()));
        }
    }

    /// The legacy flag word passes under `MAP_SHARED_VALIDATE` whole: the
    /// kind must not turn an ordinary `MAP_SHARED|MAP_FIXED|MAP_POPULATE`
    /// into `EOPNOTSUPP`, or the programs that validate get nothing at all.
    #[test]
    fn shared_validate_takes_the_whole_legacy_word() {
        assert_eq!(shared_validate_flags(MAP_SHARED_VALIDATE), Ok(()));
        assert_eq!(
            shared_validate_flags(MAP_SHARED_VALIDATE | LEGACY_MAP_MASK),
            Ok(())
        );
        for legacy in [
            MAP_FIXED,
            MAP_POPULATE,
            MAP_NORESERVE,
            MAP_HUGETLB | MAP_HUGE_2MB,
            MAP_LOCKED | MAP_STACK,
        ] {
            assert_eq!(
                shared_validate_flags(MAP_SHARED_VALIDATE | legacy),
                Ok(()),
                "{:#x}",
                legacy
            );
        }
    }

    /// A kind in the low four bits that names nothing is `EINVAL`, not
    /// whatever its bits happen to spell.
    #[test]
    fn a_kind_that_does_not_exist_is_refused() {
        for kind in 4..=15usize {
            assert_eq!(
                mmap_shared(kind, false),
                Err(LxError::EINVAL),
                "MAP_TYPE {}",
                kind
            );
        }
    }

    /// `MAP_HUGETLB` is a known legacy bit, but this kernel has no hugepages:
    /// it must be refused, not truncated into a normal mapping.
    #[test]
    fn hugetlb_is_einval_not_a_silent_normal_mapping() {
        assert_eq!(mmap_no_hugetlb(0), Ok(()));
        assert_eq!(mmap_no_hugetlb(MAP_PRIVATE | MMAP_ANONYMOUS), Ok(()));
        assert_eq!(
            mmap_no_hugetlb(MAP_PRIVATE | MMAP_ANONYMOUS | MAP_HUGETLB),
            Err(LxError::EINVAL)
        );
        assert_eq!(
            mmap_no_hugetlb(MAP_SHARED_VALIDATE | MAP_HUGETLB | MAP_HUGE_2MB),
            Err(LxError::EINVAL)
        );
        // Huge-size encodings alone are meaningless without MAP_HUGETLB;
        // Linux ignores them on a normal mmap, and so do we.
        assert_eq!(mmap_no_hugetlb(MAP_PRIVATE | MAP_HUGE_2MB), Ok(()));
    }
}

#[cfg(test)]
mod mmap_hint_tests {
    //! An `mmap` without `MAP_FIXED` names the address its caller would like,
    //! and Linux gives it that address whenever the range is free. libcuda
    //! reserves its address space that way and keeps the reservation only if
    //! it landed exactly where it asked: anywhere else, it unmaps it and
    //! `cuInit` fails with CUDA_ERROR_OUT_OF_MEMORY.

    use super::{mmap_hint, mmap_offset, Placement, MMAP_MIN_ADDR, PAGE_SIZE};
    use alloc::sync::Arc;
    use zircon_object::vm::{MMUFlags, VmAddressRegion, VmObject};

    /// Maps `pages` pages of `vmar` at `base`, an offset into it, and returns
    /// where they went.
    fn map(vmar: &VmAddressRegion, base: Option<usize>, pages: usize) -> usize {
        vmar.map_ext_min(
            base,
            VmObject::new_paged(pages),
            0,
            pages * PAGE_SIZE,
            MMUFlags::RXW,
            MMUFlags::READ | MMUFlags::WRITE | MMUFlags::USER,
            false,
            false,
            false,
            0,
        )
        .unwrap()
    }

    /// A root VMAR with `pages` pages mapped at `base`, and their address.
    /// Every caller passes a `base` of its own, for the reason
    /// `mm_walk_tests::mapped` gives.
    fn mapped(base: usize, pages: usize) -> (Arc<VmAddressRegion>, usize) {
        assert!(base >= 0x100_0000 && base.is_multiple_of(PAGE_SIZE));
        let vmar = VmAddressRegion::new_root();
        let addr = map(&vmar, Some(base), pages);
        assert_eq!(addr, vmar.addr() + base);
        (vmar, addr)
    }

    #[test]
    fn zero_is_no_hint_and_so_is_anything_in_the_first_page() {
        assert_eq!(mmap_hint(0), None);
        assert_eq!(mmap_hint(PAGE_SIZE - 1), None);
    }

    #[test]
    fn a_hint_is_rounded_down_to_its_page() {
        assert_eq!(mmap_hint(0x2000_0000), Some(0x2000_0000));
        assert_eq!(mmap_hint(0x2000_0123), Some(0x2000_0000));
    }

    /// `round_hint_to_min`: a low hint is not dropped, it is moved up to the
    /// lowest address a mapping may have.
    #[test]
    fn a_hint_below_mmap_min_addr_is_raised_to_it() {
        assert_eq!(mmap_hint(PAGE_SIZE), Some(MMAP_MIN_ADDR));
        assert_eq!(mmap_hint(MMAP_MIN_ADDR - 1), Some(MMAP_MIN_ADDR));
        assert_eq!(mmap_hint(MMAP_MIN_ADDR), Some(MMAP_MIN_ADDR));
    }

    #[test]
    fn a_free_hint_is_where_the_mapping_goes() {
        let (vmar, addr) = mapped(0x2000_0000, 1);
        let hint = addr + 4 * PAGE_SIZE;
        let at = mmap_offset(Placement::Hint, hint, 2 * PAGE_SIZE, &vmar, usize::MAX);
        assert_eq!(at, Some(hint - vmar.addr()));
        assert_eq!(
            mmap_offset(
                Placement::Hint,
                hint + 0x123,
                2 * PAGE_SIZE,
                &vmar,
                usize::MAX
            ),
            at,
            "an unaligned hint names the page it falls in"
        );
        assert_eq!(map(&vmar, at, 2), hint, "and the mapping lands there");
    }

    /// The VMAR, left to choose, puts a mapping just above the highest one,
    /// which is not where libcuda asked: this is the behaviour that failed
    /// `cuInit`.
    #[test]
    fn a_free_hint_is_not_where_the_vmar_would_have_put_it() {
        let (vmar, addr) = mapped(0x2100_0000, 1);
        let hint = addr + 0x10_0000;
        assert_ne!(map(&vmar, None, 1), hint);
        let at = mmap_offset(Placement::Hint, hint, PAGE_SIZE, &vmar, usize::MAX);
        assert_eq!(map(&vmar, at, 1), hint);
    }

    #[test]
    fn a_taken_hint_leaves_the_choice_to_the_vmar() {
        let (vmar, addr) = mapped(0x2200_0000, 4);
        let hint = |at: usize, pages: usize| {
            mmap_offset(Placement::Hint, at, pages * PAGE_SIZE, &vmar, usize::MAX)
        };
        assert_eq!(hint(addr, 1), None, "on the mapping");
        assert_eq!(hint(addr + 3 * PAGE_SIZE, 2), None, "running off its end");
        assert_eq!(hint(addr - PAGE_SIZE, 2), None, "running into its start");
        assert_eq!(
            hint(addr - PAGE_SIZE, 1),
            Some(addr - PAGE_SIZE - vmar.addr()),
            "the page just below it is free"
        );
        assert_eq!(
            hint(addr + 4 * PAGE_SIZE, 1),
            Some(addr + 4 * PAGE_SIZE - vmar.addr()),
            "and so is the page just above it"
        );
    }

    /// A hint the caller's own address space cannot hold is dropped, exactly
    /// like one that is outside the VMAR or already taken: the VMAR chooses.
    /// The ceiling is what a 32-bit process gets (`Syscall::task_max`), and
    /// the point of the test is that it drops the hint rather than refusing
    /// the call -- a hint is a suggestion, and the free-range test below it
    /// would have said yes.
    #[test]
    fn a_hint_above_the_callers_own_ceiling_is_dropped_too() {
        let (vmar, _) = mapped(0x2300_0000, 1);
        let ceiling = 0x4000_0000;
        assert_eq!(
            mmap_offset(Placement::Hint, ceiling, PAGE_SIZE, &vmar, ceiling),
            None,
            "a hint at the ceiling was taken"
        );
        assert_eq!(
            mmap_offset(
                Placement::Hint,
                ceiling - PAGE_SIZE,
                2 * PAGE_SIZE,
                &vmar,
                ceiling
            ),
            None,
            "a hint straddling the ceiling was taken"
        );
        assert_eq!(
            mmap_offset(
                Placement::Hint,
                ceiling - PAGE_SIZE,
                PAGE_SIZE,
                &vmar,
                ceiling
            ),
            Some(ceiling - PAGE_SIZE - vmar.addr()),
            "the hint ending exactly at the ceiling was dropped"
        );
        // And a FIXED placement is not a suggestion: it keeps its address,
        // and `map_ext_within` is what refuses it with ENOMEM.
        assert_eq!(
            mmap_offset(Placement::Fixed, ceiling, PAGE_SIZE, &vmar, ceiling),
            Some(ceiling - vmar.addr())
        );
    }

    /// libcuda probes for a 57-bit address space with a hint at 2^48, and on a
    /// 4-level machine takes whatever it is given instead.
    #[test]
    fn a_hint_outside_the_address_space_leaves_the_choice_to_the_vmar() {
        let (vmar, _) = mapped(0x2300_0000, 1);
        let end = vmar.end_addr();
        assert_eq!(
            mmap_offset(Placement::Hint, end, PAGE_SIZE, &vmar, usize::MAX),
            None
        );
        assert_eq!(
            mmap_offset(
                Placement::Hint,
                end - PAGE_SIZE,
                2 * PAGE_SIZE,
                &vmar,
                usize::MAX
            ),
            None,
            "a range that starts inside and ends past the end"
        );
        assert_eq!(
            mmap_offset(Placement::Hint, 1 << 48, PAGE_SIZE, &vmar, usize::MAX),
            None
        );
    }

    /// The answer is an offset into the VMAR, not an address. The two are the
    /// same number in a Linux address space, which starts at zero, and not in
    /// a Zircon one.
    #[test]
    fn the_answer_is_an_offset_into_the_vmar() {
        let vmar = VmAddressRegion::new_root_zircon();
        assert_ne!(vmar.addr(), 0);
        let hint = vmar.addr() + 0x2500_0000;
        let at = mmap_offset(Placement::Hint, hint, PAGE_SIZE, &vmar, usize::MAX);
        assert_eq!(at, Some(0x2500_0000));
        assert_eq!(map(&vmar, at, 1), hint);
        assert_eq!(
            mmap_offset(Placement::Fixed, hint, PAGE_SIZE, &vmar, usize::MAX),
            at
        );
    }

    /// `MAP_FIXED` replaces what is there, and `MAP_FIXED_NOREPLACE` has
    /// already been refused with `EEXIST` by the time the offset is asked
    /// for, so neither looks at whether the range is free.
    #[test]
    fn a_fixed_placement_is_taken_even_over_a_mapping() {
        let (vmar, addr) = mapped(0x2400_0000, 2);
        for placement in [Placement::Fixed, Placement::FixedNoReplace] {
            assert_eq!(
                mmap_offset(placement, addr, PAGE_SIZE, &vmar, usize::MAX),
                Some(addr - vmar.addr()),
                "{placement:?}"
            );
        }
    }
}

#[cfg(test)]
mod mmap_wire_numbers_tests {
    //! The numbers the memory syscalls are made of, written out here by hand
    //! from `<asm-generic/mman.h>`, `<asm-generic/mman-common.h>` and
    //! `<linux/mman.h>`, and compared against nothing else in this file.
    //!
    //! Every other test above assembles its flag word out of the same
    //! constants it then reads back through, so a word built from `MAP_STACK`
    //! agrees with whatever `MAP_STACK` is worth. Here the numbers are the
    //! interface -- userspace sends them -- and getting one wrong is not a
    //! no-op: `MAP_SHARED_VALIDATE` answers `EOPNOTSUPP` to every bit outside
    //! `LEGACY_MAP_MASK`, so a flag whose value drifted out of the mask turns
    //! an ordinary mapping into a refusal, and `mremap`/`mlock2` answer
    //! `EINVAL` to a word they no longer recognise.

    use super::*;

    /// Every flag `LEGACY_MAP_MASK` is built from, by the number userspace
    /// sends rather than by the name this file gives it.
    const LEGACY_FLAGS: &[(&str, usize)] = &[
        ("MAP_FIXED", 0x10),
        ("MAP_ANONYMOUS", 0x20),
        ("MAP_GROWSDOWN", 0x100),
        ("MAP_DENYWRITE", 0x800),
        ("MAP_EXECUTABLE", 0x1000),
        ("MAP_LOCKED", 0x2000),
        ("MAP_NORESERVE", 0x4000),
        ("MAP_POPULATE", 0x8000),
        ("MAP_NONBLOCK", 0x1_0000),
        ("MAP_STACK", 0x2_0000),
        ("MAP_HUGETLB", 0x4_0000),
        // Bit 26, which rides in on MAP_HUGE_2MB's lowest bit; Linux's macro
        // names it separately all the same.
        ("MAP_UNINITIALIZED", 0x400_0000),
        ("MAP_HUGE_2MB", 0x5400_0000),
        ("MAP_HUGE_1GB", 0x7800_0000),
    ];

    /// The validating kind has to let the whole legacy word through, one flag
    /// at a time: a bit that fell out of the mask becomes `EOPNOTSUPP` for a
    /// call every loader and allocator makes.
    #[test]
    fn the_validating_kind_tolerates_every_flag_the_headers_call_legacy() {
        for &(name, bit) in LEGACY_FLAGS {
            assert_eq!(
                shared_validate_flags(MAP_SHARED_VALIDATE | bit),
                Ok(()),
                "{} ({:#x}) fell out of LEGACY_MAP_MASK",
                name,
                bit
            );
        }
    }

    /// `MAP_32BIT` is x86_64's alone; `<linux/mman.h>` has it as 0 in this
    /// mask everywhere else, which makes bit 6 an unknown flag there.
    #[test]
    fn the_x86_64_only_flag_is_in_the_mask_on_x86_64_and_nowhere_else() {
        #[cfg(target_arch = "x86_64")]
        {
            assert_eq!(MAP_32BIT, 0x40);
            assert_eq!(shared_validate_flags(MAP_SHARED_VALIDATE | 0x40), Ok(()));
        }
        // Not reached on this host, where the suite runs; the arm is here so
        // the other half of the `cfg` is written down beside the constant.
        #[cfg(not(target_arch = "x86_64"))]
        {
            assert_eq!(MAP_32BIT, 0);
            assert_eq!(
                shared_validate_flags(MAP_SHARED_VALIDATE | 0x40),
                Err(LxError::EOPNOTSUPP)
            );
        }
    }

    /// The huge-page sizes are a `log2` of the page size sitting in bits
    /// 26..32, not flags. The whole word is written out here, so a size built
    /// from the wrong shift or the wrong exponent shows up instead of
    /// `21 << 26` being compared against `21 << 26`.
    #[test]
    fn the_huge_page_sizes_are_the_words_userspace_sends() {
        assert_eq!(MAP_HUGE_2MB, 0x5400_0000, "MAP_HUGE_2MB is 21 << 26");
        assert_eq!(MAP_HUGE_1GB, 0x7800_0000, "MAP_HUGE_1GB is 30 << 26");
    }

    /// And nothing the headers leave undefined is inside the mask, which is
    /// the whole value of `MAP_SHARED_VALIDATE`: a program asks for it so
    /// that a flag this kernel does not implement is refused rather than
    /// quietly dropped.
    #[test]
    fn no_bit_the_headers_leave_undefined_is_inside_the_mask() {
        // 0x4 and 0x8 are the rest of MAP_TYPE, an enum of three; 0x80, 0x200
        // and 0x400 were never given a meaning; 0x8_0000 is MAP_SYNC and
        // 0x10_0000 MAP_FIXED_NOREPLACE, the two the kind exists to refuse;
        // bits 21..26 sit below the huge-size field, and bit 31 would be a
        // huge size nobody asked for.
        for bit in [
            0x4usize,
            0x8,
            0x80,
            0x200,
            0x400,
            0x8_0000,
            0x10_0000,
            0x20_0000,
            0x40_0000,
            0x80_0000,
            0x100_0000,
            0x200_0000,
            0x8000_0000,
        ] {
            assert_eq!(LEGACY_MAP_MASK & bit, 0, "{:#x} is inside the mask", bit);
        }
    }

    /// `vm.mmap_min_addr`: the window a kernel-chosen mapping stays out of,
    /// so that address 0 goes on meaning "no pointer".
    #[test]
    fn the_floor_for_a_kernel_chosen_mapping_is_the_default_sysctl() {
        assert_eq!(MMAP_MIN_ADDR, 65536, "vm.mmap_min_addr is 64 KiB");
    }

    /// `mremap`'s three flags by number, and the words it refuses.
    #[test]
    fn the_mremap_flags_are_the_bits_the_headers_give() {
        const MAYMOVE: usize = 1;
        const FIXED: usize = 2;
        const DONTUNMAP: usize = 4;
        assert_eq!(mremap_flags(0), Ok((false, false)));
        assert_eq!(mremap_flags(MAYMOVE), Ok((true, false)));
        assert_eq!(mremap_flags(MAYMOVE | FIXED), Ok((true, true)));
        // Naming an address while forbidding the move asks for both at once.
        assert_eq!(mremap_flags(FIXED), Err(LxError::EINVAL));
        // Not implemented, and said so rather than moving the mapping and
        // leaving the caller to find the old range gone.
        assert_eq!(mremap_flags(DONTUNMAP), Err(LxError::EINVAL));
        assert_eq!(mremap_flags(MAYMOVE | DONTUNMAP), Err(LxError::EINVAL));
        // And a bit `mremap(2)` does not define at all.
        assert_eq!(mremap_flags(8), Err(LxError::EINVAL));
        assert_eq!(mremap_flags(MAYMOVE | 0x10), Err(LxError::EINVAL));
    }

    /// `mlock2`'s one flag by number: a word with anything else in it is
    /// `EINVAL`, and `MLOCK_ONFAULT` itself must not be.
    #[test]
    fn the_only_flag_mlock2_defines_is_the_bit_the_headers_give() {
        assert_eq!(mlock2_flags(0), Ok(()));
        assert_eq!(mlock2_flags(1), Ok(()), "MLOCK_ONFAULT");
        assert_eq!(mlock2_flags(2), Err(LxError::EINVAL));
        assert_eq!(mlock2_flags(3), Err(LxError::EINVAL));
    }

    /// The two advices that have to discard, by number. Every other advice
    /// this kernel accepts may be ignored, so these two are the only values
    /// whose drift has a consequence -- and the consequence is stale bytes
    /// handed back to an allocator that decommitted the range, with no error
    /// anywhere (see `sys_madvise`).
    #[test]
    fn the_advices_that_must_discard_are_the_two_numbers_the_headers_give() {
        assert!(madvise_discards(4), "MADV_DONTNEED");
        assert!(madvise_discards(8), "MADV_FREE");
        // MADV_NORMAL/RANDOM/SEQUENTIAL/WILLNEED, the KSM and dump hints,
        // MADV_COLD/PAGEOUT and the poisoning pair: none of them discards.
        for advice in [
            0usize, 1, 2, 3, 5, 9, 12, 13, 14, 15, 16, 17, 20, 21, 100, 101,
        ] {
            assert!(!madvise_discards(advice), "advice {} discards", advice);
        }
    }
}

#[cfg(test)]
mod mprotect_prot_tests;

#[cfg(test)]
mod benches;

#[cfg(test)]
mod brk_chunk_tests {
    use super::*;

    /// The `brk` reservation is a whole number of pages.
    ///
    /// It is not the number that matters but its shape: the rest of `sys_brk`
    /// rounds the caller's break up with `roundup_pages`, so a reservation
    /// that is not page-aligned and the break it is meant to cover describe
    /// different ends of the same heap, and the mapping comes out one page
    /// short of where the process is allowed to write.
    #[test]
    fn the_brk_reservation_is_a_whole_number_of_pages() {
        assert_eq!(BRK_CHUNK % PAGE_SIZE, 0);
        assert_eq!(roundup_pages(BRK_CHUNK), BRK_CHUNK);
        assert!(
            BRK_CHUNK >= PAGE_SIZE,
            "a reservation of no pages reserves nothing"
        );
    }

    /// And it is big enough to be worth the reservation.
    ///
    /// The point of reserving ahead is that glibc's malloc asks for 4 to 32
    /// KiB at a time: one reservation has to absorb many of those calls, or
    /// the VMAR fills with entries again and nothing was gained.
    #[test]
    fn one_reservation_absorbs_many_malloc_calls() {
        assert!(
            BRK_CHUNK / (32 * 1024) >= 32,
            "a 32 KiB malloc has to be answered from the reservation 32 times over"
        );
        assert_eq!(BRK_CHUNK, 1 << 20);
    }
}

#[cfg(test)]
mod brk_wiring_tests;

/// What `mprotect` and `mremap` answer when they refuse: the two matches
/// that turn a Zircon error into an errno, and the empty `mprotect` that
/// answers before a single mapping is consulted.
#[cfg(test)]
mod mprotect_mremap_tests;

/// What `mmap` of a file hands back -- one object per inode for `MAP_SHARED`
/// -- and the three refusals of `sys_mmap` that had never been asked for.
#[cfg(test)]
mod mmap_file_tests;

/// The 32-bit address-space ceiling, which only x86_64 has: `TASK_SIZE_32`
/// is defined for that target alone, because it is the only one this kernel
/// runs a 32-bit personality on.
#[cfg(all(test, target_arch = "x86_64"))]
mod task_size_tests;
