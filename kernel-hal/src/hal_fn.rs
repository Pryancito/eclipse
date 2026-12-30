use alloc::{boxed::Box, string::String, sync::Arc, vec::Vec};
use core::{any::Any, future::Future, ops::Range, time::Duration};

use crate::drivers::prelude::{IrqHandler, IrqPolarity, IrqTriggerMode};
use crate::{common, HalResult, KernelConfig, KernelHandler, PhysAddr, VirtAddr};

hal_fn_def! {
    /// Bootstrap and initialization.
    pub mod boot {
        /// The kernel command line.
        ///
        /// TODO: use `&'a str` as return type.
        pub fn cmdline() -> String { String::new() }

        /// Returns the slice of the initial RAM disk, or `None` if not exist.
        pub fn init_ram_disk() -> Option<&'static mut [u8]> {
            None
        }

        /// Initialize the primary CPU at an early stage (before the physical frame allocator).
        pub fn primary_init_early(cfg: KernelConfig, handler: &'static impl KernelHandler) {}

        /// The main part of the primary CPU initialization.
        pub fn primary_init();

        /// Initialize the secondary CPUs.
        pub fn secondary_init() {}
    }

    /// CPU information.
    pub mod cpu {
        /// Current CPU ID.
        pub fn cpu_id() -> u8 { 0 }

        /// Get the number of online CPU cores.
        pub fn cpu_count() -> u8 { 1 }

        /// Current CPU frequency in MHz.
        pub fn cpu_frequency() -> u16 { 3000 }

        /// Get the CPU brand/model name.
        pub fn cpu_brand() -> String { String::new() }

        /// The vendor string `/proc/cpuinfo` calls `vendor_id` (CPUID leaf 0
        /// on x86: `GenuineIntel`, `AuthenticAMD`...), or empty when there
        /// is none to read.
        pub fn cpu_vendor() -> String { String::new() }

        /// CPUID leaf 1 `EAX` on x86 (family, model and stepping, packed),
        /// or 0 where there is none.
        pub fn cpu_signature() -> u32 { 0 }

        /// CPUID leaf `leaf` (subleaf 0) on x86, as `[eax, ebx, ecx, edx]`;
        /// zeros where there is none. `/proc/cpuinfo` reads its `cpuid
        /// level`, `clflush size` and `address sizes` from it.
        pub fn cpuid(_leaf: u32) -> [u32; 4] { [0; 4] }

        /// Space-separated `/proc/cpuinfo` `flags` tokens for this CPU: features
        /// the hardware has **and** the kernel has made usable in userspace.
        /// AVX/AVX2 appear only when XSAVE+XCR0 were enabled at boot (so a
        /// runner that keys off this line — Ollama — does not pick `cpu_avx2`
        /// and then die with SIGILL on a machine where YMM is not live).
        pub fn cpuinfo_flags() -> String { String::new() }

        /// This CPU's temperature in milli-degrees Celsius, read from the digital
        /// thermal sensor, or `None` when the hardware doesn't expose it.
        pub fn cpu_temperature_mc() -> Option<i32> { None }

        /// Adaptive P-state governor summary: `(throttled core count, cpu0's
        /// current P-state ceiling, cpu0's base ceiling)`, or `None` when no OS
        /// P-state control is active (non-HWP/CPPC parts, or under a hypervisor).
        pub fn pstate_governor_summary() -> Option<(u32, u8, u8)> { None }

        /// One line on how this boot drives the CPU clock (mechanism, EPP,
        /// turbo, thermal governor, idle instruction) for `/proc/perf/cpu`,
        /// or `None` where the OS does not (a VM, another architecture).
        pub fn cpu_trace_policy() -> Option<String> { None }

        /// Whether userspace may answer `getcpu` without a trap: the CPU has
        /// the instruction that reports it (`RDTSCP` on x86_64) and the kernel
        /// has written every CPU's own id where that instruction reads it.
        ///
        /// `false` everywhere else, and on hosted (libos) builds, so the vDSO
        /// declines and the C library falls back to the syscall.
        pub fn getcpu_usable() -> bool { false }

        /// Warm-reset the machine (reboot).
        pub fn reset() -> !;

        /// Power the machine off (ACPI S5 / equivalent). Platforms that cannot
        /// distinguish power-off from reset fall back to [`reset`].
        pub fn power_off() -> ! {
            Self::reset()
        }
    }

    /// Physical memory operations.
    pub mod mem: common::mem {
        /// Convert physical address to virtual address.
        pub fn phys_to_virt(paddr: PhysAddr) -> VirtAddr;

        /// Convert virtual address to physical address.
        pub fn virt_to_phys(vaddr: VirtAddr) -> PhysAddr;

        /// Returns all free physical memory regions.
        pub fn free_pmem_regions() -> Vec<Range<PhysAddr>>;

        /// Read physical memory from `paddr` to `buf`.
        pub fn pmem_read(paddr: PhysAddr, buf: &mut [u8]);

        /// Write physical memory to `paddr` from `buf`.
        pub fn pmem_write(paddr: PhysAddr, buf: &[u8]);

        /// Zero physical memory at `[paddr, paddr + len)`.
        pub fn pmem_zero(paddr: PhysAddr, len: usize);

        /// Copy content of physical memory `src` to `dst` with `len` bytes.
        pub fn pmem_copy(dst: PhysAddr, src: PhysAddr, len: usize);

        /// Flush the physical frame.
        pub fn frame_flush(target: PhysAddr);

        /// Get memory usage: (used_bytes, total_bytes)
        pub fn memory_usage() -> (usize, usize) {
            (0, 0)
        }

        /// Free RAM userspace may never take; see
        /// `KernelHandler::memory_reserve`.
        pub fn memory_reserve() -> usize {
            0
        }

        /// Kernel heap usage: (used_bytes, total_bytes). Frames are
        /// `memory_usage`; this is the fixed arena whose exhaustion panics.
        pub fn kernel_heap_usage() -> (usize, usize) {
            (0, 0)
        }

        /// `kernel_heap_usage`, with the used figure possibly behind by a
        /// small batch per CPU: one load instead of a sum over every CPU.
        pub fn kernel_heap_usage_approx() -> (usize, usize) {
            (0, 0)
        }

        /// The most the kernel heap can reach from here, in bytes, `0` when
        /// unknown. See `KernelHandler::kernel_heap_limit`.
        pub fn kernel_heap_limit() -> usize {
            0
        }

        /// Live kernel-heap attribution by size class, rendered on demand.
        pub fn kernel_heap_report() -> alloc::string::String {
            alloc::string::String::new()
        }

        /// The kernel heap in a few lines: see `KernelHandler::kernel_heap_brief`.
        pub fn kernel_heap_brief() -> alloc::string::String {
            alloc::string::String::new()
        }
    }

    /// Virtual memory operations.
    pub mod vm: common::vm {
        /// Read the current VM token, which is the page table root address on
        /// various architectures. (e.g. CR3, SATP, ...)
        pub fn current_vmtoken() -> PhysAddr;

        /// Activate the page table associated with the `vmtoken` by writing the
        /// page table root address.
        pub fn activate_paging(vmtoken: PhysAddr);

        /// Record the kernel page table root once at boot (BSP CR3 / kernel PT).
        pub fn pin_kernel_vmtoken() {}

        /// The kernel's own page-table root, or 0 while unknown. Used to keep
        /// TLB-shootdown target filtering away from kernel-table flushes.
        ///
        /// An architecture that leaves this default in place publishes nothing,
        /// and `crate::common::ipi::aspace_filter` then turns the filtering off
        /// for every table: correct, and silently worth nothing. It is half of
        /// a pair -- the other half is `note_active_vmtoken`, called from
        /// `activate_paging` -- and an arch that implements one without the
        /// other still filters nobody. aarch64 and riscv64 stored a kernel
        /// root that no reader ever asked for, and noted no active token at
        /// all, for exactly as long as this default was theirs.
        pub fn kernel_vmtoken() -> PhysAddr {
            0
        }

        /// Restore the kernel page table after running userspace on this CPU.
        ///
        /// The lazy-TLB restore point. The kernel leaves the process page table
        /// loaded across polls, so this is the one place that promises a CPU
        /// cannot go idle still holding an address space a concurrent process
        /// exit may free. Whether it has one to drop is
        /// [`crate::common::vm::should_restore_kernel_table`], which exists
        /// because the register to ask is not the same on all three
        /// architectures — and aarch64 asked the wrong one.
        pub fn activate_kernel_paging() {}

        /// The root of the user page table this CPU translates user
        /// addresses through, or 0 when it has none loaded: `TTBR0_EL1` on
        /// aarch64, and the one root register on x86_64 and riscv64, which
        /// then holds the kernel root and reads as that. 0 by default, which
        /// makes [`crate::common::vm::release_user_paging_for_idle`] drop
        /// whatever is loaded, as it always did.
        pub fn loaded_user_vmtoken() -> PhysAddr {
            0
        }

        /// Flush TLB by the associated `vaddr`, or flush the entire TLB. (`vaddr` is `None`).
        pub(crate) fn flush_tlb(vaddr: Option<VirtAddr>);

        /// Clone kernel space entries (top level only) from `src` page table to `dst` page table.
        pub(crate) fn pt_clone_kernel_space(dst_pt_root: PhysAddr, src_pt_root: PhysAddr);
    }

    /// Interrupts management.
    pub mod interrupt {
        /// Park the CPU until an interrupt arrives, service it, and return with
        /// the caller's interrupt-enable state exactly as it was.
        ///
        /// Both halves of that are load-bearing and both have been got wrong
        /// here. The wait must be entered with the interrupts *still* in the
        /// caller's state: every architecture's park instruction wakes on a
        /// pending interrupt whether or not it is masked, so unmasking first
        /// only opens a window where the interrupt meant to end the wait is
        /// taken before the wait begins — and then the CPU sleeps to the next
        /// periodic tick. And the state must be restored rather than chosen,
        /// because the one caller that matters (`zCore`'s idle loop) runs with
        /// interrupts enabled and keeps running after this returns.
        pub fn wait_for_interrupt() {
            core::hint::spin_loop();
        }

        /// Is a valid IRQ number.
        pub fn is_valid_irq(vector: usize) -> bool;

        /// Enable the interrupts
        pub fn intr_on();

        /// Disable the interrupts
        pub fn intr_off();

        /// Test weather interrupt is enabled
        pub fn intr_get() -> bool;

        /// Disable IRQ.
        pub fn mask_irq(vector: usize) -> HalResult;

        /// Enable IRQ.
        pub fn unmask_irq(vector: usize) -> HalResult;

        /// Configure the specified interrupt vector. If it is invoked, it must be
        /// invoked prior to interrupt registration.
        pub fn configure_irq(vector: usize, tm: IrqTriggerMode, pol: IrqPolarity) -> HalResult;

        /// Add an interrupt handler to an IRQ.
        pub fn register_irq_handler(vector: usize, handler: IrqHandler) -> HalResult;

        /// Remove the interrupt handler to an IRQ.
        pub fn unregister_irq_handler(vector: usize) -> HalResult;

        /// Handle IRQ.
        pub fn handle_irq(vector: usize);

        /// Method used for platform allocation of blocks of MSI and MSI-X compatible
        /// IRQ targets.
        pub fn msi_alloc_block(requested_irqs: usize) -> HalResult<Range<usize>>;

        /// Method used to free a block of MSI IRQs previously allocated by msi_alloc_block().
        /// This does not unregister IRQ handlers.
        pub fn msi_free_block(block: Range<usize>) -> HalResult;

        /// Register a handler function for a given msi_id within an msi_block_t. Passing a
        /// NULL handler will effectively unregister a handler for a given msi_id within the
        /// block.
        pub fn msi_register_handler(block: Range<usize>, msi_id: usize, handler: IrqHandler) -> HalResult;

        pub fn send_ipi(cpuid: usize, reason: usize) -> HalResult;

        /// Whether `send_ipi` could address `cpuid`: the same resolution,
        /// with nothing published. A CPU for which this is `false` must not
        /// come online (`common::ipi::admit_online`). Default: every id.
        pub fn ipi_addressable(_cpuid: usize) -> bool {
            true
        }

        /// Send a pure wake IPI to a halted CPU: no queue entry, no TLB work —
        /// the target's IPI handler sees an empty queue and simply returns,
        /// having broken the `hlt`. Used by the scheduler's reschedule kick.
        /// Default: no-op (arches without an implementation keep the old
        /// behaviour of waking on the next periodic tick).
        pub fn send_wake_ipi(_cpuid: usize) {}

        pub fn ipi_reason() -> Vec<usize>;
    }

    pub mod console {
        pub fn console_write_early(_s: &str) {}
        pub fn console_progress_early(_progress: u32) {}
        /// Prime the early GOP console from bootloader geometry *before*
        /// `KCONFIG` exists, so the kernel can paint 52% on entry. Without
        /// this the bar stays at rboot's 51% through `memory::init` / PIT
        /// calibration, which looks like a hang on real hardware.
        pub fn console_progress_prime(_fb_vaddr: usize, _width: usize, _height: usize, _stride_pixels: usize) {}
        /// Last-resort panic text appended raw to the framebuffer (no locks, no
        /// alloc). No-op where there is no direct framebuffer access.
        pub fn console_panic_write_str(_s: &str) {}
        /// Last-resort panic banner drawn raw to the framebuffer (no locks, no
        /// alloc). No-op where there is no direct framebuffer access.
        pub fn console_panic_banner(_s: &str) {}
    }

    /// Thread spawning.
    pub mod thread: common::thread {
        /// Spawn a new thread.
        pub fn spawn(future: impl Future<Output = ()> + Send + 'static);

        /// Spawn a new thread bound to a CPU affinity mask.
        ///
        /// Bit `i` of `affinity` set means the thread may run on logical CPU `i`.
        /// The mask is shared so it can be updated at runtime (e.g. via
        /// `sched_setaffinity`); the scheduler observes changes on its next
        /// placement or work-stealing decision. On hosted (libos) builds the
        /// mask is ignored.
        pub fn spawn_with_affinity(future: impl Future<Output = ()> + Send + 'static, affinity: Arc<core::sync::atomic::AtomicU64>);

        /// [`spawn_with_affinity`] of a thread whose scheduling class is the
        /// shared `rank` (see `executor::rank_of`): real-time ranks run before
        /// the fair one, which runs before `SCHED_IDLE`'s. Hosted (libos)
        /// builds ignore both.
        pub fn spawn_ranked(future: impl Future<Output = ()> + Send + 'static, affinity: Arc<core::sync::atomic::AtomicU64>, rank: Arc<core::sync::atomic::AtomicU8>);

        /// Write a shared scheduling rank: every write of one goes through
        /// here, so the scheduler knows whether any thread is outside the fair
        /// class. Hosted builds only store it.
        pub fn set_sched_rank(cell: &core::sync::atomic::AtomicU8, rank: u8) {
            cell.store(rank, core::sync::atomic::Ordering::Relaxed);
        }

        /// Whether a task ranked above `own` was woken onto this CPU and waits
        /// on the reschedule request pending here. Hosted builds: `false`.
        pub fn woken_rank_above(_own: u8) -> bool { false }

        /// A scheduler tick of a real-time thread at `now_ns`: charges this
        /// CPU's real-time budget (950 ms of each second) and answers whether
        /// it is spent, so the thread must give the CPU up. Hosted: `false`.
        pub fn rt_tick(_now_ns: u64) -> bool { false }

        /// A thread's affinity mask was just rewritten (`sched_setaffinity`).
        ///
        /// Lets the scheduler kick a CPU the new mask allows right away,
        /// instead of waiting for the owning CPU's next run-queue pass to
        /// refuse the task. No-op on hosted (libos) builds.
        pub fn affinity_changed(_mask: u64) {}

        /// A thread of this CPU is about to enter user mode: a quiescent
        /// point for the scheduler's retired-stack grace period, which does
        /// not wait for this CPU until [`left_user`]. No-op on hosted (libos)
        /// builds.
        pub fn entering_user() {}

        /// The thread [`entering_user`] announced is back in the kernel.
        /// No-op on hosted (libos) builds.
        pub fn left_user() {}

        /// Set tid and pid of current task.
        pub fn set_current_thread(thread: Option<Arc<dyn Any + Send + Sync>>) {}

        /// Get tid and pid of current task.
        pub fn get_current_thread() -> Option<Arc<dyn Any + Send + Sync>> { None }

        /// Consume this CPU's pending *wake-up preemption* request, if any.
        ///
        /// A task that became runnable on this CPU while a different thread was
        /// occupying it sets the request; the trap path calls this and yields so
        /// the woken task does not have to wait out the running thread's whole
        /// timeslice. Returns `true` exactly once per request. Hosted (libos)
        /// builds run on the host scheduler and always return `false`.
        pub fn take_need_resched() -> bool { false }

        /// Whether this CPU has a wake-up preemption request pending, without
        /// consuming it.
        ///
        /// The trap path has to know *that* a request exists before it can ask
        /// the running thread whether it may be preempted yet (see
        /// `Thread::sched_may_preempt_on_wake`): taking the request and then
        /// declining to yield would drop it, and the woken task would wait out
        /// the whole remaining timeslice -- exactly what the request exists to
        /// prevent. Hosted (libos) builds always return `false`.
        pub fn need_resched_pending() -> bool { false }

        /// [`need_resched_pending`], or a turn asked for a thread parked on
        /// this CPU (`kick_weak_turn`) that it has not given yet: what a
        /// vCPU looks at before entering its guest, where only the next
        /// host interrupt would bring the CPU back. Hosted builds: `false`.
        pub fn turn_owed_here() -> bool { false }

        /// Instantaneous run-queue length across every CPU: tasks queued ready
        /// to run plus the task each CPU is polling right now (Linux's
        /// `nr_running`). The caller, if it is itself an executor task, is
        /// included. Hosted (libos) builds have no visibility into the host
        /// scheduler and return 0.
        pub fn runnable_task_count() -> usize { 0 }
    }

    /// Time and clock functions.
    pub mod timer {
        /// Set the first time interrupt
        pub fn timer_enable();

        /// Get current time.
        /// TODO: use `Instant` as return type.
        pub fn timer_now() -> Duration;

        /// Get wall-clock time since the Unix epoch.
        pub fn timer_now_realtime() -> Duration { timer_now() }

        /// Converting from now-relative durations to absolute deadlines.
        pub fn deadline_after(dur: Duration) -> Duration {
            timer_now() + dur
        }

        /// Set a new timer. After `deadline`, the `callback` will be called.
        /// TODO: use `Instant` as the type of `deadline`.
        pub fn timer_set(deadline: Duration, callback: Box<dyn FnOnce(Duration) + Send + Sync>);

        /// [`timer_set`], for a timer its owner may not want any more: what
        /// comes back takes it out again with [`timer_cancel`]. `None` where
        /// timers cannot be taken out (the timer is set all the same, and
        /// runs at its deadline).
        pub fn timer_set_cancellable(
            deadline: Duration,
            callback: Box<dyn FnOnce(Duration) + Send + Sync>
        ) -> Option<crate::deadline::TimerId> {
            timer_set(deadline, callback);
            None
        }

        /// Take out a timer that [`timer_set_cancellable`] set, so that no
        /// CPU is interrupted for it. Its callback is dropped without
        /// running. Does nothing for a timer that already ran. It may also
        /// leave the timer where it is (another CPU's heap that is busy just
        /// now): whoever cancels still has to make the callback harmless.
        pub fn timer_cancel(_timer: crate::deadline::TimerId) {}

        /// Check timers, call when timer interrupt happened.
        pub(crate) fn timer_tick();

        /// Tickless-idle hook: called on a CPU that is about to halt with no
        /// runnable work. Implementations may stretch the periodic timer to the
        /// next pending deadline (capped) so a fully idle CPU stops taking the
        /// full-rate scheduler tick. Default: no-op (keep the periodic tick).
        pub fn timer_idle_enter() {}

        /// Tickless-idle hook: called when a CPU resumes real work, to restore
        /// the full-rate scheduler tick stretched by [`timer_idle_enter`].
        /// Default: no-op.
        pub fn timer_idle_exit() {}
    }

    /// Random number generator.
    pub mod rand {
        /// Fill random bytes to the buffer.
        ///
        /// One source for the whole tree, and the same one on every
        /// architecture: see [`common::rand`] for what it is made of and what
        /// it is not. One RDRAND yields 8 bytes; issuing it per *byte* made
        /// /dev/urandom ~1000 cycles/byte, which stalls library startups that
        /// read entropy in bulk, so the word is the unit throughout.
        pub fn fill_random(buf: &mut [u8]) {
            common::rand::fill_random(buf)
        }

        /// Mix bytes user space wrote to `/dev/random` or `/dev/urandom`
        /// into the generator.
        pub fn add_entropy(buf: &[u8]) {
            common::rand::add_entropy(buf)
        }
    }

    /// VDSO constants.
    pub mod vdso: common::vdso {
        /// Get platform specific information.
        pub fn vdso_constants() -> VdsoConstants {
            vdso_constants_template()
        }
    }
}
