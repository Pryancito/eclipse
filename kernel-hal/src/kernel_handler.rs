//! Handlers implemented in kernel and called by HAL.

use alloc::sync::Arc;
use core::any::Any;

use crate::{utils::init_once::InitOnce, MMUFlags, PhysAddr, VirtAddr};

/// Functions implemented in the kernel and used by HAL funtions.
pub trait KernelHandler: Send + Sync + 'static {
    /// Allocate one physical frame.
    fn frame_alloc(&self) -> Option<PhysAddr> {
        unimplemented!()
    }

    /// Allocate one physical frame for a user mapping or a page cache page:
    /// the kernel may refuse it to keep RAM back for itself.
    fn frame_alloc_user(&self) -> Option<PhysAddr> {
        self.frame_alloc()
    }

    /// Allocate contiguous `frame_count` physical frames.
    fn frame_alloc_contiguous(&self, _frame_count: usize, _align_log2: usize) -> Option<PhysAddr> {
        unimplemented!()
    }

    /// Allocate contiguous `frame_count` physical frames that end at or below
    /// `limit`, for a device that drives fewer address bits than the machine
    /// has. The default asks [`frame_alloc_contiguous`] and gives back what
    /// does not fit; the kernel's keeps memory below 4 GiB for it.
    ///
    /// [`frame_alloc_contiguous`]: Self::frame_alloc_contiguous
    fn frame_alloc_contiguous_below(
        &self,
        frame_count: usize,
        align_log2: usize,
        limit: usize,
    ) -> Option<PhysAddr> {
        let base = self.frame_alloc_contiguous(frame_count, align_log2)?;
        let fits = base
            .checked_add(frame_count * crate::PAGE_SIZE)
            .is_some_and(|end| end <= limit);
        if fits {
            return Some(base);
        }
        for i in 0..frame_count {
            self.frame_dealloc(base + i * crate::PAGE_SIZE);
        }
        None
    }

    /// Deallocate a physical frame.
    fn frame_dealloc(&self, _paddr: PhysAddr) {
        unimplemented!()
    }

    /// Handle kernel mode page fault.
    fn handle_page_fault(&self, _fault_vaddr: VirtAddr, _access_flags: MMUFlags) {}

    /// Try to resolve a fault a [`uaccess`](crate::uaccess) primitive took on
    /// user address `fault_vaddr` through the current process's VMAR (demand
    /// paging, copy-on-write), as [`handle_page_fault`](Self::handle_page_fault)
    /// would for a plain dereference -- but report instead of halting: `false`
    /// sends the primitive to its fixup, which returns `EFAULT`.
    fn resolve_user_fault(&self, _fault_vaddr: VirtAddr, _access_flags: MMUFlags) -> bool {
        false
    }

    /// A thread that gave the CPU back from the middle of its poll
    /// ([`SyncWait`](crate::thread::SyncWait)) has it again: load its
    /// address space on this CPU, as the start of a poll does.
    ///
    /// `away` is how long it was without the CPU: time of its poll that it
    /// did not run, and that the poll must not count as CPU time of its own.
    ///
    /// Defaults to nothing, for a handler with one address space (libos,
    /// tests).
    fn resume_thread(&self, _thread: &Arc<dyn Any + Send + Sync>, _away: core::time::Duration) {}

    /// `thread`, the CPU's current one, is put down in the middle of its
    /// poll by a [`crate::thread::SyncWait`], until [`resume_thread`]: count
    /// the CPU time its poll has had so far. Defaults to nothing.
    ///
    /// [`resume_thread`]: Self::resume_thread
    fn put_down_thread(&self, _thread: &Arc<dyn Any + Send + Sync>) {}

    /// Get memory usage: (used_bytes, total_bytes)
    fn memory_usage(&self) -> (usize, usize) {
        (0, 0)
    }

    /// Bytes of the free RAM in [`memory_usage`](Self::memory_usage) that
    /// userspace may never take (the kernel's frame reserve). Free, but not
    /// available: `MemAvailable` leaves it out, as Linux leaves out
    /// `totalreserve_pages`.
    fn memory_reserve(&self) -> usize {
        0
    }

    /// Kernel HEAP usage: `(used_bytes, total_bytes)`.
    ///
    /// Distinct from [`memory_usage`](KernelHandler::memory_usage), which is
    /// physical frames. The heap is a fixed arena, and exhausting it kills the
    /// machine through `alloc_error` — on hardware:
    ///
    /// ```text
    /// [PANIC] cpu=10 ... memory allocation of 24576 bytes failed
    /// ```
    ///
    /// Nothing in `/proc` showed that number, so the growth could only be seen
    /// as the crash. `/proc/meminfo` and `/proc/kheap` report it now.
    fn kernel_heap_usage(&self) -> (usize, usize) {
        (0, 0)
    }

    /// The most the kernel heap can reach from here, in bytes: what it holds
    /// now plus what it may still grow into. `0` means "unknown", and turns
    /// off every check built on it (the host build has no kernel heap).
    ///
    /// The heap of every architecture but x86_64 is a fixed arena, so this
    /// is its size. x86_64 grows its heap out of RAM up to a ceiling, and a
    /// heap at 90 % of what it holds now may still be far from its end.
    /// [`Self::kernel_heap_usage`] read cheaply: the used figure may be
    /// behind by a small batch per CPU. For checks made on hot paths.
    fn kernel_heap_usage_approx(&self) -> (usize, usize) {
        self.kernel_heap_usage()
    }

    fn kernel_heap_limit(&self) -> usize {
        self.kernel_heap_usage().1
    }

    /// Where the kernel heap went: the same live-by-size-class attribution the
    /// OOM handler prints, on demand. Read it twice while the desktop runs —
    /// the class that grows between reads is the leak.
    fn kernel_heap_report(&self) -> alloc::string::String {
        alloc::string::String::new()
    }

    /// The kernel heap in a few lines a photograph of the screen can hold:
    /// its size, what it can reach, RAM in use and in the caches, why its
    /// growth was last refused, and its biggest holders. Printed beside the
    /// refusals of a heap into its reserve, which said only that it was.
    fn kernel_heap_brief(&self) -> alloc::string::String {
        alloc::string::String::new()
    }

    /// Whether `[vaddr, vaddr + len)` is covered by a mapping in the CURRENT
    /// process's address space.
    ///
    /// `UserPtr::check` could only ask whether an address is in the user half,
    /// which says nothing about whether anything is mapped there. So every
    /// user-pointer access in every syscall dereferenced straight into the user
    /// address space and relied on the page being resolvable. When it is not —
    /// a wild pointer from a library, a freed mapping — the kernel takes a page
    /// fault it has no fixup for and the machine dies:
    ///
    /// ```text
    /// [KERNEL PAGE FAULT] vaddr=0x7125048a65 rip=<sys_futex...>
    ///         (unresolved by the user vmar)
    /// ```
    ///
    /// which is a kernel DoS reachable from any syscall, by any process.
    ///
    /// This asks the question `check` could not. It is about MAPPINGS, not
    /// present pages: demand paging must keep working, so a mapped-but-uncommitted
    /// range answers `true` and faults in as usual. Only a range with no mapping
    /// at all — the case that is fatal — answers `false`.
    ///
    /// Defaults to `true` so a handler that does not implement it (libos, tests)
    /// behaves exactly as before.
    fn check_user_range(&self, _vaddr: VirtAddr, _len: usize) -> bool {
        true
    }

    /// [`check_user_range`](KernelHandler::check_user_range), and every page
    /// of the range also allows `access` (`READ` for a copy from the user,
    /// `WRITE` for a copy to it).
    ///
    /// Being mapped is not enough to be touched. A `write(2)` from a
    /// `PROT_NONE` page, or a `clock_gettime` into a `PROT_READ` one, passed
    /// the mapping check, and the copy took a page fault the user's address
    /// space refuses to resolve. Linux turns that fault into `EFAULT` through
    /// its exception table; this kernel has none, so it either killed the
    /// caller as an oops or, with a lock held, halted:
    ///
    /// ```text
    /// [KERNEL PAGE FAULT] vaddr=0x608000 ... flags=READ rip=<memcpy+0x30>
    /// [oops] kernel #PF unresolved by user vmar NOT contained
    ///        (the CPU holds 1 kernel lock(s)) — halting
    /// ```
    ///
    /// Defaults to the mapping check alone, so a handler that knows nothing
    /// about permissions answers as before.
    fn check_user_access(&self, vaddr: VirtAddr, len: usize, _access: MMUFlags) -> bool {
        self.check_user_range(vaddr, len)
    }
}

#[allow(dead_code)]
pub(crate) struct DummyKernelHandler;

#[cfg(feature = "libos")]
pub(crate) static KHANDLER: InitOnce<&dyn KernelHandler> =
    InitOnce::new_with_default(&DummyKernelHandler);

#[cfg(not(feature = "libos"))]
pub(crate) static KHANDLER: InitOnce<&dyn KernelHandler> = InitOnce::new();
