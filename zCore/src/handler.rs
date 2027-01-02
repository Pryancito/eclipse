use kernel_hal::fault_diag::{DiagTurn, FaultDiagLatch};
use kernel_hal::{KernelHandler, MMUFlags};
use zircon_object::object::KernelObject;
use zircon_object::task::Thread;

use super::memory;

/// Prints which CPU has this address published as a live deadline, or nothing.
///
/// Only the hit is worth a clause. A miss means the word is not one of the
/// tick's published deadlines, which is already what the reader assumes of a
/// faulting address; saying "no match" would invite them to think a match was
/// on the table for every pointer that faults.
///
/// Only the unresolved-fault report uses it, and that report does not exist
/// under `libos`; ungated, the libos build failed on dead code.
#[cfg(not(feature = "libos"))]
struct LiveDeadline(Option<usize>);

#[cfg(not(feature = "libos"))]
impl core::fmt::Display for LiveDeadline {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self.0 {
            Some(cpu) => write!(
                f,
                ", AND the deadline CPU{} has published right now, so this is \
                 the tick's own stray-sweep residue and not a writer",
                cpu
            ),
            None => Ok(()),
        }
    }
}

/// The registers in `mask` (bit `i` is `GPR_NAMES[i]`), as `rax/rcx/r8`.
///
/// Several registers often hold the same value -- a zero, or one pointer copied
/// into an argument register -- and one line per value says that at a glance
/// where one line per register would only repeat it.
struct RegNames(u16);

impl core::fmt::Display for RegNames {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let mut sep = "";
        for (i, name) in kernel_hal::kstats::GPR_NAMES.iter().enumerate() {
            if self.0 & (1 << i) != 0 {
                write!(f, "{}{}", sep, name)?;
                sep = "/";
            }
        }
        Ok(())
    }
}

/// The registers in `mask` with their values, as `rbx=0x.. r12=0x..`: for a
/// list of registers that hold *different* values, where [`RegNames`]'s
/// `rax/rcx` would read as one value held twice.
struct RegValues<'a> {
    mask: u16,
    gprs: &'a [u64; 16],
}

impl core::fmt::Display for RegValues<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let mut sep = "";
        for (i, name) in kernel_hal::kstats::GPR_NAMES.iter().enumerate() {
            if self.mask & (1 << i) != 0 {
                write!(f, "{}{}={:#x}", sep, name, self.gprs[i])?;
                sep = " ";
            }
        }
        Ok(())
    }
}

/// What one register value says about the fault, as the clauses after its
/// names on a `[kfault-regs]` line. See [`print_fault_registers`].
struct RegSays {
    value: u64,
    fault_vaddr: u64,
    /// Whether the fault was an instruction fetch, whose address is a branch
    /// target rather than something computed from a base.
    execute: bool,
    now_ns: u64,
}

impl RegSays {
    fn role(&self) -> kernel_hal::kaddr::RegRole {
        kernel_hal::kaddr::register_role(self.value, self.fault_vaddr, self.execute)
    }

    fn clock(&self) -> kernel_hal::kaddr::ClockShape {
        kernel_hal::kaddr::clock_shape(self.value, self.now_ns)
    }

    /// Whether any clause below applies. A register that is none of these
    /// gets no line of its own: its value is on the raw lines already.
    fn worth_a_line(&self) -> bool {
        self.role() != kernel_hal::kaddr::RegRole::Unrelated
            || self.clock() != kernel_hal::kaddr::ClockShape::NotAClock
            || kernel_hal::kaddr::is_kernel_text(self.value)
    }
}

impl core::fmt::Display for RegSays {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        use kernel_hal::kaddr::{ClockShape, RegRole};
        let mut sep = "";
        match self.role() {
            RegRole::IsTarget => {
                write!(f, "the faulting address itself")?;
                sep = "; ";
            }
            RegRole::BaseOf(d) if d > 0 => {
                write!(
                    f,
                    "the faulting address - {:#x} (a candidate base: [this + {:#x}])",
                    d, d
                )?;
                sep = "; ";
            }
            RegRole::BaseOf(d) => {
                let d = d.unsigned_abs();
                write!(
                    f,
                    "the faulting address + {:#x} (a candidate base: [this - {:#x}])",
                    d, d
                )?;
                sep = "; ";
            }
            RegRole::Unrelated => {}
        }
        let clock = self.clock();
        if clock != ClockShape::NotAClock {
            write!(f, "{}{}", sep, clock.as_str())?;
            // A register is not a stack slot, so a match here is not the
            // stray-sweep residue `LiveDeadline` names: it says the value is
            // one this kernel published, which is a lead on where it came from.
            if let Some(cpu) = kernel_hal::timer::deadline_cpu_matching(self.value) {
                write!(
                    f,
                    ", equal to the deadline CPU{} has published right now",
                    cpu
                )?;
            }
            sep = "; ";
        }
        if kernel_hal::kaddr::is_kernel_text(self.value) {
            write!(f, "{}{}", sep, kernel_hal::ksyms::Addr(self.value))?;
        }
        Ok(())
    }
}

pub struct ZcoreKernelHandler;

/// One line naming any logical cpu id that GS reported and SMP bring-up never
/// registered (see `lock::bogus_cpu_id_events`). Silent when there were none,
/// which is the expected state; allocation- and lock-free either way, so it is
/// safe from the fault path.
fn report_bogus_cpu_id_events() {
    let (last, count) = lock::bogus_cpu_id_events();
    if count == 0 {
        return;
    }
    kernel_hal::console::serial_write_fmt_spin(format_args!(
        "[cpuid-bogus] GS reported logical cpu {} ({} time(s)) naming no CPU that \
         SMP bring-up registered — this CPU ran with a GS that lied about who it \
         is, so push_off/pop_off nested on a foreign per-CPU slot. Suspect every \
         IRQ-off critical section in that window.\n",
        last, count,
    ));
}

/// Set while this machine is already diagnosing a kernel #PF (null-range OR an
/// address the user vmar cannot resolve). A second fault during
/// `format_args!` / a console write / `panic!` (heap or vtable already
/// smashed, or the graphic framebuffer torn down mid-redraw) must NOT recurse
/// into another formatted dump -- that was the infinite `[KERNEL PAGE FAULT]`
/// cascade after the first null fn-ptr, especially under DRM redraw storms
/// (QEMU resize). Both the null-range path and `report_unresolved_kernel_fault`
/// go through it, so a re-fault in EITHER diagnosis halts with a single
/// literal serial line instead of scrolling for ever.
///
/// Telling a re-entry from a peer, and why the two need opposite answers, is
/// `kernel_hal::fault_diag`.
static FAULT_DIAG: FaultDiagLatch = FaultDiagLatch::new();

/// How long this CPU waits for a peer's diagnosis before reporting anyway.
const PEER_DIAG_BUDGET: core::time::Duration = core::time::Duration::from_secs(2);

/// Take the diagnosis latch on behalf of this CPU.
fn take_fault_diag_latch() -> DiagTurn {
    FAULT_DIAG.take(kernel_hal::cpu::cpu_id() as usize)
}

/// Release the latch taken by [`take_fault_diag_latch`].
fn release_fault_diag_latch() {
    FAULT_DIAG.release();
}

/// Wait for a peer CPU's diagnosis to finish, then report anyway.
fn wait_for_peer_fault_diag() {
    FAULT_DIAG.wait_for_peer(
        PEER_DIAG_BUDGET,
        kernel_hal::timer::timer_now,
        // Lock-free, allocation-free queue work: this runs from a fault with
        // interrupts off, and two seconds is a very long time to be deaf to a
        // TLB-shootdown IPI.
        lock::pump,
    );
}

/// Write a literal to the serial console, waiting for the lock rather than
/// dropping the line.
///
/// `serial_write_str` is a single `try_lock`: on a busy console it discards
/// the message, which is how the freeze above left no trace at all. Every
/// caller here is about to halt a CPU, so its one line is the entire record
/// and must not be thrown away for a lock that is held for microseconds.
fn serial_literal_spin(s: &str) {
    kernel_hal::console::serial_write_fmt_spin(format_args!("{}", s));
}

impl KernelHandler for ZcoreKernelHandler {
    fn frame_alloc(&self) -> Option<usize> {
        memory::frame_alloc(1, 0)
    }

    fn frame_alloc_user(&self) -> Option<usize> {
        memory::frame_alloc_user()
    }

    fn frame_alloc_contiguous(&self, frame_count: usize, align_log2: usize) -> Option<usize> {
        memory::frame_alloc(frame_count, align_log2)
    }

    #[cfg(not(feature = "libos"))]
    fn frame_alloc_contiguous_below(
        &self,
        frame_count: usize,
        align_log2: usize,
        limit: usize,
    ) -> Option<usize> {
        memory::frame_alloc_below(frame_count, align_log2, limit)
    }

    fn frame_dealloc(&self, paddr: usize) {
        memory::frame_dealloc(paddr)
    }

    fn resume_thread(
        &self,
        thread: &alloc::sync::Arc<dyn core::any::Any + Send + Sync>,
        away: core::time::Duration,
    ) {
        if let Some(thread) = thread.downcast_ref::<Thread>() {
            thread.resume_on_this_cpu(away);
        }
    }

    fn put_down_thread(&self, thread: &alloc::sync::Arc<dyn core::any::Any + Send + Sync>) {
        if let Some(thread) = thread.downcast_ref::<Thread>() {
            thread.charge_poll_so_far();
        }
    }

    fn handle_page_fault(&self, fault_vaddr: usize, access_flags: MMUFlags) {
        // Unmapped coroutine stack guard: overflow hit the hard guard instead of
        // smashing heap into a later null fn-ptr (`rip=0x3`). Report and halt —
        // do not attempt VMAR resolution.
        //
        // Deliberately neither `panic!` nor `oops::try_contain`, unlike every
        // other fault below. Both would run a lot of code — formatting through
        // the panic hook, the frame walk, `Process::exit` — on a stack that by
        // definition has just run out: the probe that faulted was the *next*
        // page down, so what is left below RSP is only whatever this frame had
        // not yet claimed. Growing into the guard again while RSP is already
        // inside it means the CPU cannot even push the fault frame, which is a
        // double fault (`#PF` has no IST here, unlike `#DF` and `#GP`).
        // Containing an overflow properly needs the fault handler to run on its
        // own stack first; until then this is a clean, diagnosable halt rather
        // than a gamble.
        #[cfg(not(feature = "libos"))]
        if kernel_hal::stack_guard::is_guard_fault(fault_vaddr) {
            let rip = kernel_hal::kstats::last_fault_rip();
            kernel_hal::console::serial_write_fmt_spin(format_args!(
                "\n[stack-guard] COROUTINE STACK OVERFLOW: fault_vaddr={:#x} \
                 access={:?} fault_rip={:#x} — growth hit an unmapped \
                 bottom/top guard around the executor stack (prevented heap smash) \
                 — halting\n",
                fault_vaddr, access_flags, rip
            ));
            kernel_hal::console::graphic_console_write_fmt_spin(format_args!(
                "\n[stack-guard] COROUTINE STACK OVERFLOW @ {:#x} rip={:#x} — halting\n",
                fault_vaddr, rip
            ));
            loop {
                core::hint::spin_loop();
            }
        }
        // Freed-stack quarantine hit (STACKQUARANTINE=1): a WRITE landed in a
        // coroutine stack that was freed and is being held write-protected. That
        // write is the use-after-free that smashes transient-executor stacks —
        // and here we have it AT THE WRITER'S rip, before the damage. Report the
        // writer and its call chain, then halt: this is the evidence the whole
        // hunt was missing, and it must survive intact.
        #[cfg(not(feature = "libos"))]
        if kernel_hal::stack_guard::is_quarantine_fault(fault_vaddr) {
            let rip = kernel_hal::kstats::last_fault_rip();
            kernel_hal::console::serial_write_fmt_spin(format_args!(
                "\n[stack-uaf] WRITE into a FREED (quarantined) coroutine stack: \
                 target={:#x} access={:?} writer_rip={:#x} — THIS is the \
                 use-after-free writer: a dangling pointer scribbling on freed \
                 stack memory. Call chain:\n",
                fault_vaddr, access_flags, rip,
            ));
            print_fault_backtrace(access_flags);
            kernel_hal::console::serial_write_str(
                "[stack-uaf] symbolize writer_rip + chain: \
                 llvm-addr2line -e <zcore.elf> -fCi <rip ...>\n\
                 \n[KERNEL BUG] halting (diag rev 10 — stack-uaf writer pinned)\n",
            );
            kernel_hal::console::graphic_console_write_fmt_spin(format_args!(
                "\n[stack-uaf] freed-stack UAF writer @ rip={:#x} target={:#x} — halting\n",
                rip, fault_vaddr,
            ));
            loop {
                core::hint::spin_loop();
            }
        }
        // Guard: very low addresses (null-pointer dereference with a field offset)
        // are never valid user or kernel mappings — they indicate a use-after-free
        // or corrupted pointer somewhere. Attempting to resolve them through the
        // thread's vmar will itself fault (the vmar/process may be the freed
        // object), causing re-entrant page faults that cascade across all CPUs.
        // Catch them early and report without touching any thread/process state.
        if fault_vaddr < 0x1000 {
            // Re-entrant path: formatting the first fault already corrupted the
            // heap enough that `format_args!`/`Write` vtables are NULL. A second
            // entry must halt with a literal string only — no fmt, no panic!.
            match take_fault_diag_latch() {
                DiagTurn::Mine => {}
                DiagTurn::ReEntry => {
                    // Genuine re-entry on this CPU: the first diagnosis itself
                    // faulted, so formatting anything more would cascade.
                    serial_literal_spin(
                        "\n[KERNEL PAGE FAULT] re-entrant null-range while diagnosing — halting\n",
                    );
                    loop {
                        core::hint::spin_loop();
                    }
                }
                DiagTurn::PeerBusy => {
                    // A PEER is diagnosing. Wait for it and report too.
                    wait_for_peer_fault_diag();
                    let _ = take_fault_diag_latch();
                }
            }
            let in_timer = kernel_hal::timer::in_timer_callback();
            // ONLY the spin serial writer: `console_write_fmt` goes through the
            // graphic console trait object and was observed to #PF again
            // (null vtable) while diagnosing — the
            // "re-entrant null-range while diagnosing" loop.
            kernel_hal::console::serial_write_fmt_spin(format_args!(
                "\n[KERNEL BUG] null-range #PF vaddr={:#x} flags={:?} rip={} \
                 (kernel-context fault — not a userspace SIGSEGV; \
                 in_timer_callback={}; not retriable)\n",
                fault_vaddr,
                access_flags,
                kernel_hal::ksyms::Addr(kernel_hal::kstats::last_fault_rip()),
                in_timer,
            ));
            // Did this CPU run with a GS that lied about who it is? A bogus
            // logical id makes `push_off`/`pop_off` nest on a FOREIGN per-CPU
            // slot, so interrupts come back on inside someone's critical
            // section — which manufactures exactly the wild writes and
            // re-entrant acquires this fault is the tail end of. Printed here
            // because a crash log is the only place anyone will look for it.
            report_bogus_cpu_id_events();
            #[cfg(not(feature = "libos"))]
            report_heap_lock_held();
            // Name the interrupted thread via serial only (never graphic fmt).
            //
            // `name()` returns a String, i.e. it ALLOCATES -- and this fault may
            // well have been taken inside the allocator itself, with the heap
            // lock held by this very CPU. The ticket mutex is not reentrant, so
            // asking for a name there wedges the CPU on a lock it already owns,
            // which the detector reported as
            //   cpu=5 at memory_x86_64.rs:766 / HOLDER cpu=5 at ...:849
            // (alloc waiting, dealloc holding, one CPU) right after this very
            // line printed. So: ids only here; names belong to post-mortem
            // userspace logs, not the fault path.
            if let Some(thread) = kernel_hal::thread::get_current_thread() {
                if let Ok(thread) = thread.downcast::<Thread>() {
                    let in_timer_note = if in_timer {
                        " — KERNEL BUG in timer callback, not this process"
                    } else {
                        ""
                    };
                    kernel_hal::console::serial_write_fmt_spin(format_args!(
                        "[diag] interrupted thread (coincidental if IRQ/timer): \
                         {:?} in process koid {} (names omitted on the fault path: \
                         object names allocate Strings, and this fault may have been \
                         taken inside the allocator){}\n",
                        thread.id(),
                        thread.proc().id(),
                        in_timer_note,
                    ));
                }
            } else {
                kernel_hal::console::serial_write_str(
                    "[diag] no current thread (IRQ / early boot / private kernel)\n",
                );
            }
            // Note: historical `[rsp0]=0x13446` / `0x13486` logs were often
            // RFLAGS|RF misread as a return address (trap.S stored &rflags in
            // tf.rsp). After the fix, rsp0 is the real faulting RSP; truncated
            // .text residue here is genuine smash — do not walk that chain.
            print_fault_registers(fault_vaddr, access_flags);
            print_fault_backtrace(access_flags);
            // Prefer a literal halt over `panic!` here: `panic!` formats through
            // the global panic handler and can #PF again on a smashed heap,
            // which only produces the re-entrant spin with less context.
            kernel_hal::console::serial_write_str(if in_timer {
                "\n[KERNEL BUG] null-range #PF inside timer path \
                 (not caused by the interrupted userspace process)\n"
            } else {
                "\n[KERNEL BUG] null-range kernel #PF \
                 (not a userspace-caused fault)\n"
            });
            // The diagnosis above is complete, so the fault no longer has to be
            // fatal to the machine: if it happened inside one task's call chain
            // (and none of `oops`'s safety conditions is violated) that task
            // dies and the rest of the system carries on. Deliberately NOT
            // `panic!` even now — the panic handler formats through the global
            // hook, which is precisely what re-faulted on a smashed heap and
            // buried this report. `try_contain` only uses the spin writer.
            // Diagnosis is printed; release the diagnose-re-entrancy latch so a
            // LATER null-range fault (after we isolate this one and keep running)
            // can diagnose too. Without this the second contained fault would hit
            // the "re-entrant null-range while diagnosing" halt above and defeat
            // the whole point of staying up. `oops::try_contain` has its own
            // per-CPU re-entrancy guard for a fault *during* isolation.
            release_fault_diag_latch();
            #[cfg(not(feature = "libos"))]
            crate::oops::try_contain("null-range kernel #PF", None);
            // If `try_contain` returned, isolation was declined (a lock was held,
            // no coroutine to abandon, or the budget is spent) — halt as before.
            // The rev tag answers "which kernel produced this paste?" from the
            // crash text alone — klog lines are invisible at LOG=warn, and two
            // hunts have already stalled on exactly that ambiguity.
            // Onto the stop screen as well, for the same reason as the
            // unresolved-vmar path below: on a box with a monitor and no
            // serial capture, a halt that printed only to serial is a silent
            // freeze. After `try_contain`, so a contained fault leaves the
            // live desktop alone.
            #[cfg(not(feature = "libos"))]
            {
                use core::fmt::Write;
                let mut b = crate::lang::StackBuf::new();
                let _ = write!(
                    b,
                    "KERNEL NULL-RANGE PAGE FAULT cpu={} vaddr={:#x} flags={:?} \
                     [build {}]\nrip={}\n\
                     in_timer={} (not a userspace-caused fault){}",
                    kernel_hal::cpu::cpu_id(),
                    fault_vaddr,
                    access_flags,
                    env!("ECLIPSE_BUILD_ID"),
                    kernel_hal::ksyms::Addr(kernel_hal::kstats::last_fault_rip()),
                    in_timer,
                    heap_lock_banner_note(crate::memory::heap_held_by_current_cpu()),
                );
                #[cfg(target_arch = "x86_64")]
                write_stop_screen_callers(&mut b);
                #[cfg(target_arch = "x86_64")]
                write_stop_screen_registers(&mut b, fault_vaddr, access_flags);
                kernel_hal::console::panic_banner(b.valid_str());
            }
            serial_literal_spin("\n[KERNEL BUG] halting (diag rev 10)\n");
            loop {
                core::hint::spin_loop();
            }
        }

        if let Some(thread) = kernel_hal::thread::get_current_thread() {
            if let Ok(thread) = thread.downcast::<Thread>() {
                // Ring-0 EXECUTE at a RIP that is not kernel `.text` is
                // corrupt control flow. Demand-paging the userspace address
                // would map a page and then run it in kernel mode.
                let kernel_exec_smash = access_flags.contains(MMUFlags::EXECUTE)
                    && kernel_hal::kstats::last_fault_from_kernel()
                    && kernel_hal::kaddr::kernel_exec_is_corrupt_control_flow(
                        kernel_hal::kstats::last_fault_rip(),
                    );
                if !kernel_exec_smash {
                    let vmar = thread.proc().vmar();
                    if vmar.handle_page_fault(fault_vaddr, access_flags).is_ok() {
                        // Demand paging resolved it — the overwhelmingly common
                        // case. Return WITHOUT touching the diagnosis latch, so
                        // concurrent legitimate faults on other CPUs are never
                        // serialized behind it or turned into false halts.
                        // It is the thread's minor fault, as Linux counts the
                        // one a `copy_to_user` takes for the task.
                        thread.note_minor_fault();
                        return;
                    }
                }
                // Unresolved by the user vmar: a kernel-side bug — a driver
                // dereferencing an unmapped/mismapped pointer (e.g. the vendored
                // NVIDIA RM touching torn MMIO), or a corrupted fn-ptr/vtable.
                // Report on SERIAL ONLY (never the graphic console, which may be
                // the very mapping that faulted) and try to contain.
                #[cfg(not(feature = "libos"))]
                report_unresolved_kernel_fault(fault_vaddr, access_flags, true);
                #[cfg(feature = "libos")]
                panic!(
                    "handle kernel page fault error: vaddr(0x{:x}) flags({:?})",
                    fault_vaddr, access_flags
                );
            }
        } else {
            #[cfg(not(feature = "libos"))]
            report_unresolved_kernel_fault(fault_vaddr, access_flags, false);
            #[cfg(feature = "libos")]
            panic!(
                "page fault from kernel private address 0x{:x}, flags = {:?}",
                fault_vaddr, access_flags
            );
        }
    }

    /// A fault a `kernel_hal::uaccess` primitive took on a user address: the
    /// same VMAR resolution `handle_page_fault` gives a plain dereference
    /// (demand paging, copy-on-write), but a failure is the primitive's
    /// `EFAULT`, not a kernel bug to report.
    fn resolve_user_fault(&self, fault_vaddr: usize, access_flags: MMUFlags) -> bool {
        let Some(thread) = kernel_hal::thread::get_current_thread() else {
            return false;
        };
        let Ok(thread) = thread.downcast::<Thread>() else {
            return false;
        };
        if thread
            .proc()
            .vmar()
            .handle_page_fault(fault_vaddr, access_flags)
            .is_ok()
        {
            thread.note_minor_fault();
            true
        } else {
            false
        }
    }

    fn memory_usage(&self) -> (usize, usize) {
        memory::stats()
    }

    fn memory_reserve(&self) -> usize {
        memory::frame_reserve()
    }

    /// The fixed kernel heap, the arena whose exhaustion ends the machine:
    ///
    ///     [PANIC] cpu=10 ... memory allocation of 24576 bytes failed
    ///       <linux_syscall::Syscall>::sys_read::{closure#0}
    ///
    /// Nothing in `/proc` carried this number, so its growth could only be
    /// observed as that crash. `/proc/meminfo` reports it now.
    fn kernel_heap_usage(&self) -> (usize, usize) {
        (memory::heap_used(), memory::heap_total())
    }

    fn kernel_heap_usage_approx(&self) -> (usize, usize) {
        (memory::heap_used_approx(), memory::heap_total())
    }

    fn kernel_heap_limit(&self) -> usize {
        memory::heap_limit()
    }

    /// The heap in four lines, for the screen: see the trait. Allocates a
    /// string of a few hundred bytes, which a heap in its reserve still has.
    #[cfg(all(target_arch = "x86_64", not(feature = "libos")))]
    fn kernel_heap_brief(&self) -> alloc::string::String {
        use core::fmt::Write;
        const MIB: usize = 1024 * 1024;
        let mut s = alloc::string::String::with_capacity(768);
        let (used, total) = (memory::heap_used_approx(), memory::heap_total());
        let (ram_used, ram) = memory::stats();
        let (refused, why, _, _, ceiling) = memory::heap_grow_status();
        let (vlive, _, _, _, _) = kernel_hal::vmalloc::stats();
        let _ = writeln!(
            s,
            "  heap {}/{} MiB held, reach {} MiB (emergency {}, ceiling {}), vmalloc {} MiB",
            used / MIB,
            total / MIB,
            memory::heap_limit() / MIB,
            memory::heap_limit_emergency() / MIB,
            ceiling / MIB,
            vlive / MIB,
        );
        let _ = writeln!(
            s,
            "  RAM {}/{} MiB used, caches could give {} MiB; heap growth refused {}x, last: {}",
            ram_used / MIB,
            ram / MIB,
            kernel_hal::shrinker::reclaimable_hint() / MIB,
            refused,
            why,
        );
        // The two frames past the allocator itself name the holder; a whole
        // symbol is a line on its own, so each keeps only its end (the
        // function and the offset), without the address in front.
        let short = |f: usize| {
            let t = alloc::format!("{}", kernel_hal::ksyms::Addr(f as u64));
            let sym = t.find('<').map_or(t.as_str(), |i| &t[i..]);
            let mut start = sym.len().saturating_sub(56);
            while !sym.is_char_boundary(start) {
                start += 1;
            }
            alloc::string::String::from(&sym[start..])
        };
        let (rows, missed, scale) = memory::heap_alloc_sites();
        let mut shown = 0;
        for (live, bytes, frames) in rows.iter().filter(|r| r.0 > 0).take(3) {
            let _ = write!(
                s,
                "  holder ~{} MiB in ~{} blocks:",
                (bytes * scale) / MIB,
                live * scale
            );
            for f in frames.iter().filter(|f| **f != 0).take(2) {
                let _ = write!(s, " {}", short(*f));
            }
            let _ = writeln!(s);
            shown += 1;
        }
        // The size classes that hold the most, whoever holds them: the
        // histogram counts every live block, sampled or not, so it names
        // the shape of the heap even where the site table cannot name the
        // owner.
        // Top three by bytes, picked without allocating: this runs with the
        // heap at its ceiling.
        let mut top = [(0usize, 0usize, 0usize); 3];
        for (i, n) in memory::heap_live_histogram().iter().enumerate() {
            let c = (n.saturating_mul(1usize << i), 1usize << i, *n);
            if let Some(at) = top.iter().position(|t| c.0 > t.0) {
                top.copy_within(at..2, at + 1);
                top[at] = c;
            }
        }
        if top[0].0 > 0 {
            let _ = write!(s, "  heaviest classes:");
            for (bytes, size, n) in top.iter().filter(|t| t.0 > 0) {
                let _ = write!(s, " <={}B x{} ({} MiB)", size, n, bytes / MIB);
            }
            let _ = writeln!(s);
        }
        // The vmalloc blocks under 2 MiB, which no other table names.
        let (vrows, _) = memory::heap_vmalloc_sites();
        if let Some((live, bytes, frames)) = vrows.iter().find(|r| r.0 > 0) {
            let _ = write!(
                s,
                "  vmalloc <2 MiB ~{} MiB in {} blocks:",
                bytes / MIB,
                live
            );
            for f in frames.iter().filter(|f| **f != 0).take(2) {
                let _ = write!(s, " {}", short(*f));
            }
            let _ = writeln!(s);
        }
        let (big, _) = memory::heap_big_blocks();
        let big_bytes: usize = big.iter().map(|b| b.0).sum();
        if let Some(top) = big.iter().max_by_key(|b| b.0).filter(|b| b.0 > 0) {
            let _ = writeln!(
                s,
                "  blocks >= 2 MiB: {} MiB, biggest {} MiB at {}",
                big_bytes / MIB,
                top.0 / MIB,
                short(top.1[0]),
            );
        }
        if shown == 0 {
            let _ = writeln!(s, "  holders: none sampled yet (`cat /proc/kheap`)");
        }
        if missed > 0 {
            let _ = writeln!(
                s,
                "  ({} samples found no room: the holders above are under)",
                missed
            );
        }
        s
    }

    /// `/proc/kheap`: where the heap went, by size class, live right now —
    /// the same attribution the OOM handler prints, readable before the OOM.
    /// Read it twice a few minutes apart: the class that grew is the leak.
    #[cfg(all(target_arch = "x86_64", not(feature = "libos")))]
    fn kernel_heap_report(&self) -> alloc::string::String {
        use core::fmt::Write;
        let mut s = alloc::string::String::with_capacity(1024);
        let (used, total) = (memory::heap_used(), memory::heap_total());
        let _ = writeln!(
            s,
            "KernelHeapUsed:  {:>10} kB\nKernelHeapTotal: {:>10} kB",
            used / 1024,
            total / 1024
        );
        // What the heap grew into and then gave back once it no longer used
        // it. A heap that grows and never shows this is one whose growth is
        // still held, or held in pieces too small to give back.
        let _ = writeln!(
            s,
            "KernelHeapGivenBack: {:>6} kB",
            memory::heap_released_total() / 1024
        );
        // Fragmentation: what the buddy has handed out against what was
        // asked of it, what it could still give back, and the largest block
        // it could hand out right now. `-` while the heap lock is busy.
        let busy = |v: Option<usize>| v.map_or("-".into(), |v| alloc::format!("{}", v / 1024));
        let free_blocks = memory::heap_free_blocks();
        let largest =
            free_blocks.map(|f| f.iter().rposition(|&n| n > 0).map_or(0, |i| 1usize << i));
        let _ = writeln!(
            s,
            "KernelHeapRounded: {:>8} kB",
            busy(memory::heap_alloc_actual())
        );
        let _ = writeln!(
            s,
            "KernelHeapFrontCache: {:>5} kB",
            memory::heap_front_cached() / 1024
        );
        // Slab pages (`memory::page_slab`): what they hold, and the part of
        // that in live objects. A big gap is pages pinned by a few objects.
        let _ = writeln!(
            s,
            "KernelHeapSlab: {:>11} kB",
            memory::heap_slab_bytes() / 1024
        );
        let _ = writeln!(
            s,
            "KernelHeapSlabLive: {:>7} kB",
            memory::heap_slab_live() / 1024
        );
        let _ = writeln!(s, "KernelHeapGrown: {:>10} kB", memory::heap_grown() / 1024);
        let _ = writeln!(
            s,
            "KernelHeapReleasable: {:>5} kB",
            memory::heap_releasable() / 1024
        );
        let _ = writeln!(s, "KernelHeapLimit: {:>10} kB", memory::heap_limit() / 1024);
        let _ = writeln!(s, "KernelHeapLargestFree: {:>4} kB", busy(largest));
        // Large blocks mapped from scattered frames (`kernel_hal::vmalloc`):
        // live, and freed but still mapped for reuse until `reclaimd` purges.
        let (vlive, vcached, vreused, vfailed, vpurged) = kernel_hal::vmalloc::stats();
        let _ = writeln!(s, "KernelHeapVmalloc: {:>8} kB", vlive / 1024);
        let _ = writeln!(s, "KernelHeapVmallocCached: {:>2} kB", vcached / 1024);
        let _ = writeln!(
            s,
            "VmallocReused: {} VmallocFailed: {} VmallocPurged: {} kB",
            vreused,
            vfailed,
            vpurged / 1024
        );
        let (grow_refused, why, _, _, _) = memory::heap_grow_status();
        let _ = writeln!(s, "KernelHeapGrowRefusals: {} ({})", grow_refused, why);
        // RAM userspace may not take, so that the heap can still grow and
        // the OOM killer still run once processes have eaten the rest.
        let _ = writeln!(
            s,
            "FramesKeptForKernel: {:>6} kB",
            memory::frame_reserve() / 1024
        );
        let _ = writeln!(s, "UserFrameRefusals: {}", memory::user_frame_refusals());
        let (fu, fk) = kernel_hal::mem::failpage::stats();
        let _ = writeln!(s, "FailPageInjected: user {} kernel {}", fu, fk);
        if let Some(free) = free_blocks {
            let _ = writeln!(s, "free blocks by size:");
            for (i, n) in free.iter().enumerate() {
                if *n > 0 {
                    let _ = writeln!(s, "  {:>10}B x {}", 1usize << i, n);
                }
            }
        }
        let refused = memory::heap_reentrancy_events();
        if refused > 0 {
            let _ = writeln!(s, "ReentrancyRefusals: {}", refused);
        }
        // The elastic heap: how many separate regions the buddy is holding,
        // and where they are. A `[heap-wild]` refusal is judged against this
        // list, so a reader chasing one needs to see it -- and seeing it here
        // costs no crash, which is the whole point of this file. The regions
        // are printed in the order they were taken: the first is the static
        // arena in `.bss`, the rest are growths out of physical RAM.
        let regions = memory::heap_regions_list();
        let shown = regions.iter().filter(|(s, _)| *s != 0).count();
        let _ = writeln!(
            s,
            "heap regions: {} on record{}",
            memory::heap_regions_count(),
            if memory::heap_regions_unregistered() > 0 {
                " (AND SOME THAT DID NOT FIT: a wild-block verdict is no longer evidence)"
            } else {
                ""
            },
        );
        for (i, (start, end)) in regions.iter().enumerate() {
            if *start == 0 {
                continue;
            }
            let _ = writeln!(
                s,
                "  #{:<3} [{:#018x}, {:#018x})  {} MiB",
                i,
                start,
                end,
                (end - start) >> 20
            );
        }
        if memory::heap_regions_count() > shown {
            let _ = writeln!(
                s,
                "  ({} more not printed)",
                memory::heap_regions_count() - shown
            );
        }
        let wild = memory::heap_wild_blocks();
        if wild > 0 {
            let _ = writeln!(
                s,
                "WILD BLOCKS REFUSED AND LEAKED: {} ({} KiB) -- see [heap-wild] in dmesg",
                wild,
                memory::heap_wild_bytes() >> 10,
            );
        }
        let _ = writeln!(s, "live by size class:");
        for (i, count) in memory::heap_live_histogram().iter().enumerate() {
            if *count > 0 {
                let size = 1usize << i;
                let _ = writeln!(
                    s,
                    "  <={:>10}B x {:<8} (<= {} MiB)",
                    size,
                    count,
                    (count * size) >> 20
                );
            }
        }
        // The 4 KiB class is where ramfs file pages and memfd (wl_shm pool)
        // backing live, and those are the ones that grow with a desktop
        // session. Name them here as the OOM report does, so a reader does
        // not have to guess what 4096B x N means.
        #[cfg(feature = "linux")]
        {
            let (created, live, bytes) = linux_object::fs::memfd_stats();
            let _ = writeln!(
                s,
                "memfd: created={} live={} live_bytes={} MiB",
                created,
                live,
                bytes >> 20
            );
        }
        // WHO holds the big blocks. The size-class histogram says "7 blocks of
        // <=8 MiB"; this says which code asked for them, which is the question
        // a leak hunt actually has. Live ≥2 MiB blocks, biggest first.
        let (big, missed) = memory::heap_big_blocks();
        if big.iter().any(|(sz, _)| *sz > 0) {
            let _ = writeln!(s, "live blocks >= 2 MiB, by allocating call site:");
            for (sz, site) in big.iter() {
                if *sz == 0 {
                    continue;
                }
                let _ = write!(s, "  {:>5} KiB <-", sz >> 10);
                for f in site.iter() {
                    if *f != 0 {
                        let _ = write!(s, " {}", kernel_hal::ksyms::Addr(*f as u64));
                    }
                }
                let _ = writeln!(s);
            }
            if missed > 0 {
                let _ = writeln!(
                    s,
                    "  ({} more were not tracked: the table holds 128 live blocks)",
                    missed
                );
            }
        }
        // WHO holds the SMALL blocks. The histogram above says "132437 live
        // blocks of <= 1 KiB"; this says which code asked for them, which is
        // the question a leak hunt actually has and the one the big-block
        // table (>= 2 MiB) cannot reach. Sampled, and collecting only once
        // the heap holds an eighth of its ceiling -- before that it is empty
        // on purpose and says so.
        let (sites, missed, scale) = memory::heap_alloc_sites();
        if sites.iter().any(|(live, _, _)| *live > 0) {
            let _ = writeln!(
                s,
                "live blocks by allocating call site (1 in {} sampled, so x{}):",
                scale, scale
            );
            for (live, bytes, frames) in sites {
                if live == 0 {
                    continue;
                }
                let _ = write!(
                    s,
                    "  ~{:>6} KiB in ~{} blocks <-",
                    (bytes * scale) >> 10,
                    live * scale
                );
                for f in frames.iter() {
                    if *f != 0 {
                        let _ = write!(s, " {}", kernel_hal::ksyms::Addr(*f as u64));
                    }
                }
                let _ = writeln!(s);
            }
            if missed > 0 {
                let _ = writeln!(s, "  ({} samples found no slot)", missed);
            }
        } else {
            let _ = writeln!(
                s,
                "call sites: no sampled block is live (sampling arms once the heap holds an \
                 eighth of its ceiling)"
            );
        }
        // The vmalloc blocks under 2 MiB, every one of them: neither table
        // above reaches them.
        let (vrows, vmissed) = memory::heap_vmalloc_sites();
        if vrows.iter().any(|r| r.0 > 0) {
            let _ = writeln!(s, "live vmalloc blocks under 2 MiB by call site (exact):");
            for (live, bytes, frames) in vrows.iter().filter(|r| r.0 > 0) {
                let _ = write!(s, "  {:>8} KiB in {} blocks <-", bytes >> 10, live);
                for f in frames.iter().filter(|f| **f != 0) {
                    let _ = write!(s, " {}", kernel_hal::ksyms::Addr(*f as u64));
                }
                let _ = writeln!(s);
            }
            if vmissed > 0 {
                let _ = writeln!(s, "  ({} blocks found no slot)", vmissed);
            }
        }
        let _ = writeln!(s, "hot exact sizes:");
        for (size, live) in memory::heap_hot_sizes() {
            if size != 0 && live > 0 {
                let _ = writeln!(s, "  {}B x {} ({} MiB)", size, live, (size * live) >> 20);
            }
        }
        s
    }

    /// See [`KernelHandler::check_user_range`]: does the current process map
    /// anything over `[vaddr, vaddr + len)`?
    ///
    /// Deliberately conservative about WHOSE range it is: with no current
    /// thread, or a thread this kernel did not make, there is no user address
    /// space to ask and the answer is `true` -- the access is not a user-pointer
    /// access at all. A false `false` would turn a working syscall into a
    /// spurious EFAULT, which is worse than the fault this is here to prevent.
    ///
    /// Once there IS a vmar, though, the question is answered properly, by
    /// [`VmAddressRegion::range_is_mapped`]. This used to check the first and
    /// last byte and nothing between, on the stated grounds that "a mapping is
    /// page-granular and contiguous, so a range that starts and ends inside one
    /// cannot have a hole" -- which is true of ONE mapping and says nothing
    /// about two. A buffer whose ends land in different mappings with a gap
    /// between them, which is the shape of every address space with libraries in
    /// it, passed. And an overflowing `len` answered `true`: an overflow in a
    /// bounds check is the one failure mode it must not have.
    fn check_user_range(&self, vaddr: usize, len: usize) -> bool {
        let Some(thread) = kernel_hal::thread::get_current_thread() else {
            return true;
        };
        let Ok(thread) = thread.downcast::<Thread>() else {
            return true;
        };
        thread.proc().vmar().range_is_mapped(vaddr, len)
    }

    /// See [`KernelHandler::check_user_access`]: does the current process map
    /// `[vaddr, vaddr + len)` with every page allowing `access`? Whose range it
    /// is, as for [`Self::check_user_range`].
    fn check_user_access(&self, vaddr: usize, len: usize, access: MMUFlags) -> bool {
        let Some(thread) = kernel_hal::thread::get_current_thread() else {
            return true;
        };
        let Ok(thread) = thread.downcast::<Thread>() else {
            return true;
        };
        thread.proc().vmar().range_allows(vaddr, len, access)
    }
}

/// One line saying whether this CPU was inside the kernel heap's critical
/// section when it faulted -- printed on every kernel-side fault report,
/// because it changes what the report means and nothing said it.
///
/// Holding that lock makes the fault unrecoverable here and unreportable
/// through anything that allocates, and it wedges every other CPU that
/// reaches the allocator: the eight-second deadlock reports with a HOLDER
/// "now at handle_page_fault" are this fault, seen from the CPUs it stranded.
/// See `memory::heap_held_by_current_cpu`.
#[cfg(not(feature = "libos"))]
fn report_heap_lock_held() {
    if crate::memory::heap_held_by_current_cpu() {
        kernel_hal::oops_log::report_str(
            "[diag] THIS CPU WAS HOLDING THE KERNEL HEAP LOCK when it faulted. The fault \
             is therefore inside the allocator (its free lists are intrusive, so a wild \
             write into them faults on the next walk), it cannot be contained on this CPU, \
             and every other CPU that reaches the heap from here on spins until the \
             deadlock detector reports it eight seconds later with this CPU as HOLDER. \
             Treat any such report as a consequence of THIS fault, not a second bug.\n",
        );
    }
}

/// Report a kernel page fault the faulting thread's user vmar could not
/// resolve, then contain it (retire just the faulting coroutine) or halt
/// cleanly. Never returns.
///
/// SERIAL ONLY, and behind the `FAULT_DIAG` re-entrancy latch — this is
/// the fix for the infinite `[KERNEL PAGE FAULT]` cascade. The previous version
/// logged through `console_write_fmt`, i.e. the *graphic* console trait object.
/// When the faulting address was itself a torn framebuffer mapping — routine
/// during a DRM redraw / QEMU window resize, where `vt_console_write_str` writes
/// into `0xffff_8000_c000_0000` — that write faulted, re-entered this handler,
/// logged again, faulted again, forever, burying every crash under an endless
/// scroll. The latch turns the *second* such fault into one literal serial line
/// and a halt; the spin serial writer never depends on a live framebuffer. This
/// is the same discipline the null-range path above already uses, sharing the
/// same latch so a re-fault that crosses between the two paths is also caught.
#[cfg(not(feature = "libos"))]
fn report_unresolved_kernel_fault(
    fault_vaddr: usize,
    access_flags: MMUFlags,
    have_thread: bool,
) -> ! {
    let rip = kernel_hal::kstats::last_fault_rip();
    // A fault while we were already reporting one (classically the graphic
    // console write itself — now removed — but also any re-fault in the walk):
    // one literal line, then halt. Never recurse into another formatted dump.
    match take_fault_diag_latch() {
        DiagTurn::Mine => {}
        DiagTurn::ReEntry => {
            serial_literal_spin(
                "\n[KERNEL PAGE FAULT] re-entrant fault while diagnosing — halting\n",
            );
            loop {
                core::hint::spin_loop();
            }
        }
        DiagTurn::PeerBusy => {
            wait_for_peer_fault_diag();
            let _ = take_fault_diag_latch();
        }
    }
    // An EXECUTE fault's `vaddr` IS the branch target, so saying what shape of
    // word it is answers the first question anyone reading the report asks.
    // Without it a capture like `vaddr=0x1076f0000 flags=EXECUTE` is just a
    // number: it is a *user-half* address reached from ring 0, which is a
    // different bug from a null and from `.text` residue.
    //
    // For every access kind, not only EXECUTE. A capture came back as
    // `vaddr=0xb3ae09dd67 flags=WRITE rip=<BTreeMap<usize, PageState>::insert>`
    // with no shape named at all, and that address is a nanosecond reading of
    // this boot's monotonic clock -- a BTreeMap storing into a timestamp, which
    // is the same writer class as the EXECUTE captures and said nothing about
    // itself. A faulting address is worth classifying whichever way the access
    // went.
    let target_shape = kernel_hal::kaddr::word_shape(fault_vaddr as u64).as_str();
    // And the clock question on the faulting address too, since that is what
    // turned the EXECUTE captures from "a user-half word" into "an instant".
    let clock = kernel_hal::kaddr::clock_shape(
        fault_vaddr as u64,
        kernel_hal::deadline::duration_to_ns(kernel_hal::timer::timer_now()),
    );
    // "An absolute deadline" on its own is half an answer, and this is the half
    // that decides. `timer_tick` builds the per-CPU deadline table on its own
    // stack every tick for the stray sweep, so a deadline-shaped word can be
    // that table's residue rather than anything a writer put there. On the
    // soft-smash path, where this probe already runs, a capture settled exactly
    // that way: "AND is the deadline CPU0 has published right now, so this is
    // the tick's own stray-sweep residue and not a writer". The next capture
    // came back through *this* line instead, which named the shape and never
    // asked the question, so the same word had to be argued about again.
    let live_deadline = match clock {
        kernel_hal::kaddr::ClockShape::NotAClock => None,
        _ => kernel_hal::timer::deadline_cpu_matching(fault_vaddr as u64),
    };
    kernel_hal::oops_log::report(format_args!(
        "\n[KERNEL PAGE FAULT] vaddr={:#x}{}{} ({}{}) flags={:?} rip={} have_thread={} \
         (unresolved by the user vmar — a kernel-side bug, not a userspace \
         SIGSEGV; the text console is skipped so a torn graphic console cannot \
         re-fault us)\n",
        fault_vaddr,
        if target_shape.is_empty() { "" } else { " is " },
        target_shape,
        clock.as_str(),
        LiveDeadline(live_deadline),
        access_flags,
        kernel_hal::ksyms::Addr(rip),
        have_thread,
    ));
    // The raw register file before anything that could fault again. On
    // riscv64 every capture of this job's heap-walk `#PF` ended one line
    // later in "re-entrant fault while diagnosing", with no register and no
    // caller printed, so the walk below is bracketed with one literal line per
    // step: whichever line is the last one out names the step that re-faulted.
    {
        let gprs = kernel_hal::kstats::last_fault_gprs();
        for row in 0..4 {
            kernel_hal::console::serial_write_fmt_spin(format_args!(
                "[kfault-raw] {}={:#x} {}={:#x} {}={:#x} {}={:#x}\n",
                kernel_hal::kstats::GPR_NAMES[row * 4],
                gprs[row * 4],
                kernel_hal::kstats::GPR_NAMES[row * 4 + 1],
                gprs[row * 4 + 1],
                kernel_hal::kstats::GPR_NAMES[row * 4 + 2],
                gprs[row * 4 + 2],
                kernel_hal::kstats::GPR_NAMES[row * 4 + 3],
                gprs[row * 4 + 3],
            ));
        }
        kernel_hal::console::serial_write_fmt_spin(format_args!(
            "[kfault-raw] sp={:#x} fp={:#x}\n",
            kernel_hal::kstats::last_fault_rsp(),
            kernel_hal::kstats::last_fault_rbp(),
        ));
    }
    serial_literal_spin("[kfault-step] heap lock\n");
    report_heap_lock_held();
    serial_literal_spin("[kfault-step] registers\n");
    print_fault_registers(fault_vaddr, access_flags);
    serial_literal_spin("[kfault-step] backtrace\n");
    print_fault_backtrace(access_flags);
    serial_literal_spin("[kfault-step] containment\n");
    // Release the latch before containment: a successful `try_contain` retires
    // just this coroutine and resumes scheduling, so a LATER fault must be free
    // to diagnose. `try_contain` keeps its own per-CPU guard for a fault
    // *during* isolation. Deliberately not `panic!` — the panic hook formats
    // through the same global path that re-faulted on a smashed heap and buried
    // earlier reports; `try_contain` only uses the spin writer.
    release_fault_diag_latch();
    crate::oops::try_contain("kernel #PF unresolved by user vmar", None);
    // Containment declined (a lock was held, no coroutine to abandon, or the
    // budget is spent): halt with the single diagnosis above — no cascade.
    //
    // Put that diagnosis on the stop screen too, which on a machine with a
    // monitor and no serial capture is the only place anybody will ever read
    // it. The report above is serial-only, and the reasoning for that ("a torn
    // framebuffer mapping re-faults us") is about the GRAPHIC CONSOLE --
    // `vt_console_write_str`, with its cell cache and its locks.
    // `panic_banner` is the other thing entirely: raw pixel writes to the GOP
    // framebuffer behind atomics, no locks, no allocation, which is exactly why
    // the panic handler reaches for it first. Without it, a kernel #PF that
    // stranded a lock showed the owner nothing but the deadlock detector's
    // banner eight seconds later -- a convoy of CPUs stuck on a lock, and no
    // sign of the fault that stranded it.
    //
    // AFTER `try_contain`, not before: a contained fault leaves the machine
    // running, and a full-screen "the machine is halted" over a live desktop
    // would be a lie that costs the user their session.
    {
        use core::fmt::Write;
        let mut b = crate::lang::StackBuf::new();
        let _ = write!(
            b,
            "KERNEL PAGE FAULT cpu={} vaddr={:#x} flags={:?} [build {}]\nrip={}\n\
             have_thread={} \
             (unresolved by the user vmar: a kernel-side bug, not a userspace SIGSEGV){}",
            kernel_hal::cpu::cpu_id(),
            fault_vaddr,
            access_flags,
            env!("ECLIPSE_BUILD_ID"),
            kernel_hal::ksyms::Addr(rip),
            have_thread,
            heap_lock_banner_note(crate::memory::heap_held_by_current_cpu()),
        );
        #[cfg(target_arch = "x86_64")]
        write_stop_screen_callers(&mut b);
        #[cfg(target_arch = "x86_64")]
        write_stop_screen_registers(&mut b, fault_vaddr, access_flags);
        kernel_hal::console::panic_banner(b.valid_str());
    }
    serial_literal_spin("\n[KERNEL BUG] halting (diag rev 11)\n");
    loop {
        core::hint::spin_loop();
    }
}

/// Callers the stop screen names.
#[cfg(all(target_arch = "x86_64", not(feature = "libos")))]
const STOP_SCREEN_CALLERS: usize = 6;

/// The words of a stack that a `CALL` pushed, in the order given.
///
/// `tail(w)` is the eight bytes before `w` when `w` is in `.text`, and `None`
/// when it is not. A return address is a `.text` word whose bytes before it
/// end in a `CALL`; a function pointer or vtable entry left in a local is not,
/// and the stop screen has no room for those. The bytes are not decoded from
/// an instruction boundary, so an `E8` inside an immediate passes too: one
/// more reason the screen calls them possible callers.
#[cfg(any(test, all(target_arch = "x86_64", not(feature = "libos"))))]
fn pick_return_addresses(
    words: impl IntoIterator<Item = u64>,
    tail: impl Fn(u64) -> Option<[u8; 8]>,
    out: &mut [u64],
) -> usize {
    let mut n = 0;
    for w in words {
        if n == out.len() {
            break;
        }
        if tail(w).is_some_and(|t| kernel_hal::kaddr::ends_with_call(&t)) {
            out[n] = w;
            n += 1;
        }
    }
    n
}

/// Return addresses on the faulting stack, nearest first.
///
/// Not the frame-pointer walk: that stops at the first frame built without
/// one, and the NVIDIA RM's C is built without them -- `_mapInsertBase` does
/// not even set one up -- so a fault inside the driver walked off into
/// whatever its caller kept in `rbp`. The words above the faulting `rsp` hold
/// the return addresses of every live frame whoever built it -- and, between
/// them, return addresses an earlier call left in a frame's dead slots, which
/// can come before the live one. So these are possible callers, not a chain,
/// and the screen says so. Each read is gated on the page table, asked
/// without logging (`PageTable::is_present`), and the scan stops at the
/// first word off a present page: the stack does not go on past it.
#[cfg(all(target_arch = "x86_64", not(feature = "libos")))]
fn faulting_stack_callers(out: &mut [u64]) -> usize {
    use kernel_hal::vm::PageTable;
    const WORDS: u64 = 1024;
    let pt = PageTable::from_current();
    let mapped = |a: u64| pt.is_present(a as usize);
    let (text_lo, _) = kernel_hal::kaddr::kernel_text();
    let start = kernel_hal::kstats::last_fault_rsp() & !0x7;
    let words = (0..WORDS)
        .map(|i| start.wrapping_add(i * 8))
        .take_while(|&a| kernel_hal::kaddr::is_kernel_stack_addr(a) && mapped(a))
        // SAFETY: on a present page of the kernel half, just asked.
        .map(|a| unsafe { core::ptr::read_volatile(a as *const u64) });
    let tail = |w: u64| {
        if w < text_lo + 8 || !kernel_hal::kaddr::is_kernel_text(w) {
            return None;
        }
        let mut t = [0u8; 8];
        for (i, b) in t.iter_mut().enumerate() {
            // SAFETY: `[w - 8, w)` is inside kernel `.text`, which is mapped
            // and never unmapped.
            *b = unsafe { core::ptr::read_volatile((w - 8 + i as u64) as *const u8) };
        }
        Some(t)
    };
    let n = pick_return_addresses(words, tail, out);
    core::mem::forget(pt); // from_current() must not free the live CR3 table
    n
}

/// The possible callers of the faulting function, for a stop screen.
///
/// A halt prints the whole backtrace to the serial port and the oops buffer,
/// and both are gone on a machine with only a monitor: the buffer does not
/// survive the reboot. A capture of `_mapInsertBase+0x2c` reading `0x1` came
/// back as three lines, and the function that owned the map -- the one thing
/// that says which of the RM's maps holds a `1` where a node belongs -- was on
/// the serial port only.
#[cfg(all(target_arch = "x86_64", not(feature = "libos")))]
fn write_stop_screen_callers(b: &mut impl core::fmt::Write) {
    let mut rets = [0u64; STOP_SCREEN_CALLERS];
    let n = faulting_stack_callers(&mut rets);
    if n == 0 {
        let _ = write!(b, "\nno return address found on the faulting stack");
        return;
    }
    let _ = write!(
        b,
        "\npossible callers, nearest first (return addresses read off the \
         stack, not a verified chain: any line may be a stale one):"
    );
    for r in &rets[..n] {
        let _ = write!(b, "\n  {}", kernel_hal::ksyms::Addr(*r));
    }
}

/// The registers of `gprs` that say something about `fault_vaddr`, one bit per
/// register.
///
/// Narrower than [`RegSays::worth_a_line`] on purpose: that one also names
/// clock values and code pointers, which earn their line in a serial report
/// that may run to thirty of them and crowd out the one line that matters on a
/// screen somebody is photographing. What a photograph has to carry is which
/// register held the base and at what offset -- the first question of every
/// capture.
#[cfg(any(all(target_arch = "x86_64", not(feature = "libos")), test))]
fn base_candidate_mask(gprs: &[u64; 16], fault_vaddr: u64, execute: bool) -> u16 {
    let mut out: u16 = 0;
    for (i, &value) in gprs.iter().enumerate() {
        if kernel_hal::kaddr::register_role(value, fault_vaddr, execute)
            != kernel_hal::kaddr::RegRole::Unrelated
        {
            out |= 1 << i;
        }
    }
    out
}

/// What the register file says about the faulting address, for a stop screen.
///
/// The same argument as [`write_stop_screen_callers`], one step further. The
/// `[kfault-regs]` block has named the base register and its offset since
/// #1794, and the capture of 2026-10-12 --
///
/// ```text
/// KERNEL NULL-RANGE PAGE FAULT cpu=4 vaddr=0x71 flags=WRITE
/// rip=<zircon_object::task::process::Process>::exit+0xb9
/// ```
///
/// -- arrived without a single one of its lines, because a halt is where they
/// are most certainly lost: the oops buffer is `.bss` and says so itself
/// ("contents are lost on reboot"), the drainer that writes
/// `/var/log/oops.log` is a userspace process that is no longer running, and
/// the machine has no serial capture. The screen is the whole record, and what
/// is not on it did not happen.
///
/// Order is by what a reader needs first: the base register, then DF, then the
/// raw file, then the instruction's own bytes. The banner truncates from the
/// end.
#[cfg(all(target_arch = "x86_64", not(feature = "libos")))]
fn write_stop_screen_registers(
    b: &mut impl core::fmt::Write,
    fault_vaddr: usize,
    access_flags: MMUFlags,
) {
    let gprs = kernel_hal::kstats::last_fault_gprs();
    if gprs.iter().all(|&r| r == 0) {
        let _ = write!(b, "\nno register file was recorded for this fault");
        return;
    }
    let execute = access_flags.contains(MMUFlags::EXECUTE);
    let now_ns = kernel_hal::deadline::duration_to_ns(kernel_hal::timer::timer_now());
    let mask = base_candidate_mask(&gprs, fault_vaddr as u64, execute);
    if mask == 0 && execute {
        // The serial twin has said this since #1794 and the screen did not:
        // for a branch no register holds, "an index register or a larger
        // displacement formed it" is the one reading that cannot apply. A
        // branch target is not an effective address with a displacement; it
        // came out of memory, which for `vaddr=0` means a zeroed function
        // pointer, vtable slot or return slot. The capture of 2026-11-24 put
        // that sentence on a photograph of a `rip=0x0` fault.
        let _ = write!(
            b,
            "\nno register holds the branch target, so it came from memory: a ret, \
             or a call/jmp through a pointer in memory{}",
            if fault_vaddr == 0 {
                " — at vaddr=0, that pointer was zero"
            } else {
                ""
            },
        );
    } else if mask == 0 {
        let _ = write!(
            b,
            "\nno register holds the faulting address or a base within {:#x} of it: \
             an index register or a larger displacement formed it; the bytes at rip \
             say which",
            kernel_hal::kaddr::MAX_PLAUSIBLE_DISPLACEMENT,
        );
    } else {
        let _ = write!(b, "\nwhere the address came from:");
        let mut done: u16 = 0;
        for (i, &value) in gprs.iter().enumerate() {
            if mask & (1 << i) == 0 || done & (1 << i) != 0 {
                continue;
            }
            let mut same: u16 = 0;
            for (j, &v) in gprs.iter().enumerate().skip(i) {
                if v == value {
                    same |= 1 << j;
                }
            }
            done |= same;
            let _ = write!(
                b,
                "\n  {} = {:#x}: {}",
                RegNames(same),
                value,
                RegSays {
                    value,
                    fault_vaddr: fault_vaddr as u64,
                    execute,
                    now_ns,
                },
            );
        }
    }
    let rflags = kernel_hal::kstats::last_fault_rflags();
    if rflags & kernel_hal::kaddr::RFLAGS_DF != 0 {
        let _ = write!(
            b,
            "\nrflags={:#x}: DF IS SET — every memcpy/memset of this kernel context \
             ran BACKWARDS",
            rflags,
        );
    } else if rflags != 0 {
        let _ = write!(b, "\nrflags={:#x} (DF clear)", rflags);
    }
    let _ = write!(
        b,
        "\nrax={:#x} rbx={:#x} rcx={:#x} rdx={:#x}\nrsi={:#x} rdi={:#x} rbp={:#x} rsp={:#x}\n\
         r8={:#x} r9={:#x} r10={:#x} r11={:#x}\nr12={:#x} r13={:#x} r14={:#x} r15={:#x}",
        gprs[0],
        gprs[1],
        gprs[2],
        gprs[3],
        gprs[4],
        gprs[5],
        gprs[6],
        gprs[7],
        gprs[8],
        gprs[9],
        gprs[10],
        gprs[11],
        gprs[12],
        gprs[13],
        gprs[14],
        gprs[15],
    );
    // The instruction itself, so a reader can decode which operand took the
    // fault instead of inferring it from `exit+0xb9`. Only from inside
    // `.text`, where the CPU was just fetching.
    let rip = kernel_hal::kstats::last_fault_rip();
    if kernel_hal::kaddr::is_kernel_text(rip) && kernel_hal::kaddr::is_kernel_text(rip + 15) {
        let mut bytes = [0u8; 16];
        for (k, byte) in bytes.iter_mut().enumerate() {
            // SAFETY: inside kernel `.text`, which is mapped and never unmapped.
            *byte = unsafe { core::ptr::read_volatile((rip + k as u64) as *const u8) };
        }
        let _ = write!(b, "\nbytes at rip:");
        for byte in bytes.iter() {
            let _ = write!(b, " {:02x}", byte);
        }
    }
}

/// [diag] The register file at the faulting instruction, and what each value
/// says about the address that faulted.
///
/// The header names where the fault was; this names with what. It exists for
/// the recurring WRITE from `BTreeMap<usize, PageState>::insert` to a reading
/// of this boot's clock: three captures of it named the victim and not one
/// operand, so nobody could say which register carried the bad value, at what
/// offset into the object, or which register still pointed at the map itself
/// -- the heap cell a write-watch would need.
///
/// Values only, never what they point at: a kernel-half register can just as
/// well be a device BAR in the physmap, and reading a read-to-clear status
/// register from here would be a diagnosis that changes what it diagnoses. The
/// bytes at `rip` are the one exception, because the CPU was executing them.
fn print_fault_registers(fault_vaddr: usize, access_flags: MMUFlags) {
    let execute = access_flags.contains(MMUFlags::EXECUTE);
    let gprs = kernel_hal::kstats::last_fault_gprs();
    if gprs.iter().all(|&r| r == 0) {
        kernel_hal::oops_log::report(format_args!(
            "[kfault-regs] no register file was recorded for this fault\n"
        ));
        return;
    }
    // Raw values first, in the layout of the `[null-exec] regs:` block so the
    // two can be read side by side. Labelled from `GPR_NAMES`, never from
    // literals: this block spelled the sixteen x86 names inline, so on riscv64
    // and aarch64 -- where the slots hold `a0`, `s0`, `x29` -- it would have
    // printed every value under the name of a register that does not exist on
    // the machine that faulted.
    for row in 0..4 {
        kernel_hal::oops_log::report(format_args!(
            "[kfault-regs] {}={:#x} {}={:#x} {}={:#x} {}={:#x}\n",
            kernel_hal::kstats::GPR_NAMES[row * 4],
            gprs[row * 4],
            kernel_hal::kstats::GPR_NAMES[row * 4 + 1],
            gprs[row * 4 + 1],
            kernel_hal::kstats::GPR_NAMES[row * 4 + 2],
            gprs[row * 4 + 2],
            kernel_hal::kstats::GPR_NAMES[row * 4 + 3],
            gprs[row * 4 + 3],
        ));
    }
    // RFLAGS, and the one bit of it that has turned out to matter most. Every
    // RFLAGS the long hunt printed had DF set, in a raw hex value nobody
    // decoded, while the kernel's memcpy/memset were running backwards.
    let rflags = kernel_hal::kstats::last_fault_rflags();
    if rflags & kernel_hal::kaddr::RFLAGS_DF != 0 {
        kernel_hal::oops_log::report(format_args!(
            "[kfault-regs] rflags={:#x}: {}\n",
            rflags,
            kernel_hal::kaddr::DF_SET_NOTE,
        ));
    } else if rflags != 0 {
        kernel_hal::oops_log::report(format_args!(
            "[kfault-regs] rflags={:#x} (DF clear)\n",
            rflags
        ));
    }
    let now_ns = kernel_hal::deadline::duration_to_ns(kernel_hal::timer::timer_now());
    // Then one line per distinct value that says something: which register the
    // address came from and at what offset, which ones hold clock values, and
    // which ones are code.
    let mut seen: u16 = 0;
    let mut explained = false;
    for (i, &value) in gprs.iter().enumerate() {
        if seen & (1 << i) != 0 {
            continue;
        }
        let mut mask: u16 = 0;
        for (j, &v) in gprs.iter().enumerate().skip(i) {
            if v == value {
                mask |= 1 << j;
            }
        }
        seen |= mask;
        let says = RegSays {
            value,
            fault_vaddr: fault_vaddr as u64,
            execute,
            now_ns,
        };
        if !says.worth_a_line() {
            continue;
        }
        explained |= says.role() != kernel_hal::kaddr::RegRole::Unrelated;
        kernel_hal::oops_log::report(format_args!(
            "[kfault-regs]   {} = {:#x}: {}\n",
            RegNames(mask),
            value,
            says,
        ));
    }
    if !explained && execute {
        kernel_hal::oops_log::report(format_args!(
            "[kfault-regs]   no register holds the branch target, so it came from \
             memory: a ret, or a call/jmp through a pointer in memory\n"
        ));
    } else if !explained {
        kernel_hal::oops_log::report(format_args!(
            "[kfault-regs]   no register holds the faulting address or a base within \
             {:#x} of it: it was formed with an index register or a larger \
             displacement; the bytes at rip tell which\n",
            kernel_hal::kaddr::MAX_PLAUSIBLE_DISPLACEMENT,
        ));
    }
    // The pointers the faulting code had in hand: kernel-half, not `.text`, and
    // not the stack or frame pointer. One of them is the object the bad value
    // was loaded from.
    let mut objects: u16 = 0;
    for (i, &v) in gprs.iter().enumerate() {
        let stack_or_frame = kernel_hal::kstats::gpr_is_stack_or_frame(i);
        if !stack_or_frame
            && kernel_hal::kaddr::word_shape(v) == kernel_hal::kaddr::WordShape::KernelNonText
        {
            objects |= 1 << i;
        }
    }
    if objects != 0 {
        kernel_hal::oops_log::report(format_args!(
            "[kfault-regs]   kernel data pointers in hand: {}\n",
            RegValues {
                mask: objects,
                gprs: &gprs,
            },
        ));
    }
    // The instruction itself, so the operands above can be matched to its
    // encoding exactly instead of guessed from `insert+0x1b4`. Only from inside
    // `.text`, where the CPU was just fetching.
    #[cfg(not(feature = "libos"))]
    {
        let rip = kernel_hal::kstats::last_fault_rip();
        if kernel_hal::kaddr::is_kernel_text(rip)
            && kernel_hal::kaddr::is_kernel_text(rip.wrapping_add(15))
        {
            let mut b = [0u8; 16];
            for (k, byte) in b.iter_mut().enumerate() {
                *byte = unsafe { core::ptr::read_volatile((rip + k as u64) as *const u8) };
            }
            kernel_hal::oops_log::report(format_args!(
                "[kfault-regs]   bytes at rip: {:02x} {:02x} {:02x} {:02x} {:02x} {:02x} \
                 {:02x} {:02x} {:02x} {:02x} {:02x} {:02x} {:02x} {:02x} {:02x} {:02x}\n",
                b[0],
                b[1],
                b[2],
                b[3],
                b[4],
                b[5],
                b[6],
                b[7],
                b[8],
                b[9],
                b[10],
                b[11],
                b[12],
                b[13],
                b[14],
                b[15],
            ));
        }
    }
}

/// The one sentence that classifies a fault taken with the kernel heap lock
/// held, for the stop screen.
///
/// [`report_heap_lock_held`] has said this on the serial console since #1671,
/// and the owner of the machine this diagnoses has no serial capture: he
/// photographs the screen. The capture of 2026-10-09 is the whole case --
/// cpu0 faulted inside `dealloc`, three other cpus then piled up in `alloc`
/// behind the lock it never gave back, and the screen showed four DEADLOCK
/// blocks and no hint that they were all the same event. A reader who does
/// not already know that is left with four bugs instead of one.
///
/// Returns `""` when the lock was not held, so the caller can always write it.
#[cfg_attr(feature = "libos", allow(dead_code))]
fn heap_lock_banner_note(held: bool) -> &'static str {
    if held {
        "\nTHIS CPU HELD THE KERNEL HEAP LOCK when it faulted: the fault is inside \
         the allocator and that lock is never given back, so every DEADLOCK report \
         after this one names this cpu as HOLDER as a CONSEQUENCE, not a second bug."
    } else {
        ""
    }
}

/// [diag] Walk the frame-pointer chain from the faulting instruction and print
/// the return addresses, then fall back to a raw stack scan for kernel code
/// pointers. The wild write reproduced by `cat /proc/self/exe` faulted inside
/// compiler_builtins `set_bytes` (memset) writing to a corrupted kernel
/// destination; its own frame has no useful name, so the CALLER chain printed
/// here is what names the code that handed memset the bad pointer/length.
/// Same idea applies to an RIP that lands outside `.text` entirely (a
/// corrupted function pointer/vtable): the faulting frame itself is garbage,
/// but its caller's return address on the stack usually still is not. Uses
/// the spin/blocking serial writer so this survives even as the panic that
/// follows re-faults on a corrupted stack. rbp==0 or a scan that leaves the
/// plausible kernel range simply stops the walk.
fn print_fault_backtrace(access_flags: MMUFlags) {
    let rbp0 = kernel_hal::kstats::last_fault_rbp();
    let rsp0 = kernel_hal::kstats::last_fault_rsp();
    // Every dereference below is gated on THIS, not on address-range heuristics:
    // ask the live page table whether the address is actually readable. This is
    // what makes it safe to walk a possibly-corrupt frame chain from inside the
    // fault handler — a #PF here would re-enter the diagnosis and bury the
    // report (or double-fault: this path can run with almost no stack left).
    // `from_current` reads CR3, which in kernel-fault context is always a valid
    // table (the kernel half is shared by every address space).
    // Empty flags mean "entry present in the tables but no permissions" — that
    // is exactly how `stack_guard` takes pages away, and reading one faults
    // like any unmapped page. Hence the `!is_empty` on top of the query.
    #[cfg(all(target_arch = "x86_64", not(feature = "libos")))]
    let mapped = {
        use kernel_hal::vm::{GenericPageTable, PageTable};
        let pt = PageTable::from_current();
        move |a: u64| {
            pt.query(a as usize)
                .map(|(_, flags, _)| !flags.is_empty())
                .unwrap_or(false)
        }
    };
    #[cfg(not(all(target_arch = "x86_64", not(feature = "libos"))))]
    let mapped = |_a: u64| true;
    // Early diagnosis: after trap.S fix, rsp0 is the faulting RSP value and
    // [rsp0] is the top-of-stack qword (CALL return for null EXECUTE). A
    // truncated .text low32 with high word zero used to be blamed on stack
    // overflow — but before the fix, tf.rsp was *&rflags* and RFLAGS|RF
    // (often 0x13xxx) falsely matched the same pattern. Skip RFLAGS-shaped
    // values; with hard guards, real truncated residue means in-stack smash
    // or heap corruption, not growth past unmapped guards.
    {
        // Align with an explicit u64 mask — `rsp0` is u64; `!(0x7usize)` would
        // be a type error against it.
        let sp0 = rsp0 & !0x7u64;
        if kernel_hal::kaddr::is_kernel_stack_qword(sp0) && mapped(sp0) {
            let top = unsafe { core::ptr::read_volatile(sp0 as *const u64) };
            // `kaddr`, not a literal window. This used to ask the question
            // itself -- "low half in 64 KiB..16 MiB and not RFLAGS-shaped" --
            // against a range three times the image's real `.text` (which
            // ends around 5.7 MiB). Everything between `etext` and 16 MiB was
            // therefore read as a half-overwritten return address, and this
            // branch does not merely print: inside a timer callback it sets
            // the sticky smash flag and **halts the machine on purpose**. A
            // wrong `.text` bound here turns a recoverable fault into a hang.
            if kernel_hal::kaddr::looks_truncated_text(top) {
                // Soft-smash (NOT unmapped [stack-guard] #PF): sticky + mode proof.
                #[cfg(not(feature = "libos"))]
                {
                    executor::note_heap_smash_suspected();
                    let (hard, soft) = executor::hard_guard_executor_counts();
                    if hard > 0 {
                        kernel_hal::oops_log::report(format_args!(
                            "[diag] truncated return residue (rsp0={:#x} [rsp0]={:#x}); \
                             hard guards not hit — likely in-stack buffer smash or \
                             heap fn-ptr corruption (NOT coroutine stack overflow)\n",
                            sp0, top,
                        ));
                    } else {
                        kernel_hal::oops_log::report(format_args!(
                            "[diag] likely coroutine stack overflow — return address high \
                             word was zeroed (rsp0={:#x} [rsp0]={:#x}); the growing stack \
                             overwrote its own return-address slot with the low half of a \
                             kernel .text pointer\n",
                            sp0, top,
                        ));
                    }
                    kernel_hal::oops_log::report(format_args!(
                        "[soft-smash] hooks_registered={} hard_guard_executors={} \
                         soft_guard_executors={}\n",
                        executor::stack_guard_hooks_registered(),
                        hard,
                        soft,
                    ));
                    report_soft_smash_stack_attr(rsp0 as usize, rbp0 as usize);
                    // Do not halt inside the timer: the skip-repair already
                    // tried to resume, and isolation (without killing the
                    // interrupted pid) is strictly better than freezing.
                    if kernel_hal::timer::in_timer_callback() {
                        kernel_hal::timer::note_timer_callback_skipped();
                    }
                }
                #[cfg(feature = "libos")]
                {
                    kernel_hal::oops_log::report(format_args!(
                        "[diag] truncated return residue (rsp0={:#x} [rsp0]={:#x})\n",
                        sp0, top,
                    ));
                }
            }
        }
    }
    // Say it once when the addresses below have no names: an unpatched kernel
    // (built without `tools/gen_ksyms.py`) is indistinguishable from a
    // backtrace whose frames all fall outside the table, and only one of those
    // is worth investigating.
    if !kernel_hal::ksyms::available() {
        use core::sync::atomic::{AtomicBool, Ordering as O};
        static NOTED: AtomicBool = AtomicBool::new(false);
        if !NOTED.swap(true, O::Relaxed) {
            kernel_hal::oops_log::report_str(
                "[kfault-bt] (no in-kernel symbol table in this build — addresses \
                 are bare; symbolize with `make sym ADDRS=\"...\"` where this \
                 kernel was built)\n",
            );
        }
    }
    kernel_hal::oops_log::report(format_args!(
        "[kfault-bt] rbp={:#x} rsp={:#x} walking frames:\n",
        rbp0, rsp0,
    ));
    // Two separate bounds, deliberately different widths:
    //  - `plausible` (rbp walk): widened from the original 256 MiB to match
    //    `plausible_sp`. That bound predates the 512 MiB kernel heap, and every
    //    coroutine stack allocated out of its upper half sits ABOVE it -- a
    //    real capture (`rbp=0xffffff0021512200`, ~525 MiB in) was rejected by
    //    the very first iteration, so for those stacks this walk could not
    //    produce a single frame. Wandering off a corrupt `saved_rbp` is now
    //    prevented by something stronger than a narrow range anyway: `mapped`
    //    below asks the page table before each dereference.
    //  - `plausible_sp` (below): only ever applied to `rsp0` itself and small
    //    fixed offsets from it (the stack scan advances by 8 bytes at a time,
    //    at most 4 KiB total) -- addresses that stay local to a known-live
    //    pointer regardless of how wide this bound is.
    // `kaddr::is_kernel_stack_addr` is that bound, written once: the kernel
    // window and every other window a stack can live in. `is_kernel_addr`
    // alone is the kernel window only, and a coroutine stack is a ~2.6 MiB
    // heap block, which the heap serves out of the large-block window
    // (`kaddr::VMALLOC_LO`) whenever `vmap_stack` has declined -- so on the
    // capture of 2026-11-24 (`rsp=0xfffffe803827d218`) the walk below stopped
    // on its first iteration and the report named nobody. Every dereference
    // is gated on `mapped` regardless.
    let plausible = kernel_hal::kaddr::is_kernel_stack_addr;
    // The frame-pointer walk runs FIRST, and unconditionally.
    //
    // It used to be skipped whenever `[rsp0]` looked like smash residue -- which
    // is precisely the case where it is the only evidence left. A null call
    // through a corrupted pointer leaves `[rsp0]=0` and no usable stack scan, so
    // "skip the walk" meant every one of those crashes reported nothing at all
    // about who made the call. The re-entrant-#PF worry that motivated the skip
    // is handled properly now by `mapped`.
    let mut rbp = rbp0;
    let mut i = 0usize;
    while i < 24 && plausible(rbp) && (rbp & 0x7) == 0 && mapped(rbp) && mapped(rbp + 8) {
        // SAFETY: rbp is 8-aligned, inside the kernel range, and both words of
        // the frame were just confirmed to be on present pages -- so these
        // reads cannot fault even if the chain itself is garbage. A frame is
        // [saved_rbp, return_addr].
        let saved_rbp = unsafe { core::ptr::read_volatile(rbp as *const u64) };
        let ret = unsafe { core::ptr::read_volatile((rbp + 8) as *const u64) };
        if ret < 0x1000 {
            kernel_hal::oops_log::report(format_args!(
                "[kfault-bt]   #{:02} ret={} (rbp={:#x}) — abort walk (corrupt frame)\n",
                i,
                kernel_hal::ksyms::Addr(ret),
                rbp,
            ));
            break;
        }
        kernel_hal::oops_log::report(format_args!(
            "[kfault-bt]   #{:02} ret={} (rbp={:#x})\n",
            i,
            kernel_hal::ksyms::Addr(ret),
            rbp,
        ));
        if saved_rbp <= rbp {
            break; // frame pointers must strictly increase up the stack
        }
        rbp = saved_rbp;
        i += 1;
    }
    // Also raw-scan the stack for kernel code pointers as a fallback when the
    // frame chain is broken (memset is a leaf that may omit rbp).
    kernel_hal::oops_log::report_str("[kfault-bt] raw stack scan from rsp:\n");
    let mut sp = rsp0 & !0x7u64;
    // Wider bound for everything below: `sp` only ever advances by 8 bytes at
    // a time from `rsp0` (at most 4 KiB total across the whole scan loop), so
    // it stays local to a known-live pointer no matter how wide this bound
    // is -- unlike the rbp walk above, widening it doesn't risk chasing an
    // untrusted value far off into unmapped memory. `plausible(w)` below
    // never dereferences `w`, only reports it, so it's equally safe to use
    // here. See the top-of-function comment for why this needed widening at
    // all: two real captures showed a live rsp being rejected by the
    // original 256 MiB bound.
    let plausible_sp = kernel_hal::kaddr::is_kernel_stack_addr;
    // [diag] The single most reliable value here, but its interpretation
    // depends on the fault type:
    //   EXECUTE fault (indirect `call` through a null/corrupted fn-ptr):
    //     The CPU pushes the return address BEFORE loading the bad RIP, so
    //     [rsp0] = the return site of the bad call (names the caller).
    //   READ/WRITE fault (null dereference in kernel data path):
    //     No push occurs; [rsp0] = the return address of the *faulting*
    //     function itself. If this is a non-kernel value (e.g. 0x13406) the
    //     return-address slot has been overwritten — likely by a coroutine
    //     stack overflow that also corrupted a heap pointer to NULL.
    // Still gated on `plausible_sp(sp)` + `mapped(sp)` (the ADDRESS, not the
    // value) though: sp itself came from the trap frame, but if the underlying
    // bug corrupts more than just one fn-ptr, rsp could be garbage too, and
    // dereferencing an unmapped address here would fault again while already
    // handling a fault -- an #PF-during-#PF is one of the CPU's own
    // double-fault triggers (see the Double Fault this exact bug produced once
    // already).
    if plausible_sp(sp) && mapped(sp) {
        let top = unsafe { core::ptr::read_volatile(sp as *const u64) };
        let label = if access_flags.contains(MMUFlags::EXECUTE) {
            "return address pushed by bad call (caller of the null fn-ptr)"
        } else {
            "return address of the faulting function (non-kernel value = stack corruption)"
        };
        kernel_hal::oops_log::report(format_args!(
            "[kfault-bt]   [rsp0]={:#x} <- {}\n",
            top, label,
        ));
    } else {
        kernel_hal::oops_log::report(format_args!(
            "[kfault-bt]   rsp0={:#x} is itself out of the plausible kernel range -- \
             not dereferencing it (avoids a #PF-during-#PF -> double fault)\n",
            sp,
        ));
    }
    let mut found = 0usize;
    let mut scanned = 0usize;
    while found < 20 && scanned < 512 && plausible_sp(sp) && mapped(sp) {
        let w = unsafe { core::ptr::read_volatile(sp as *const u64) };
        if plausible_sp(w) {
            kernel_hal::oops_log::report(format_args!("[kfault-bt]   @{:#x} = {:#x}\n", sp, w,));
            found += 1;
        }
        sp += 8;
        scanned += 1;
    }
}

/// [diag] Walk every executor (try_lock) and print whether fault rsp/rbp sit on
/// a coroutine stack, in a guard VA, or outside all stacks.
#[cfg(not(feature = "libos"))]
fn report_soft_smash_stack_attr(rsp: usize, rbp: usize) {
    let attr = executor::attribute_fault_stack_ptrs(rsp, rbp);
    let fmt_hit = |label: &str, hit: Option<executor::StackAttrHit>| match hit {
        Some(h) => kernel_hal::oops_log::report(format_args!(
            "[soft-smash] {}={:#x} -> CPU{} exec={} task={} stack_base={:#x} region={}\n",
            label,
            if label == "rsp" { rsp } else { rbp },
            h.cpu,
            h.executor_id,
            h.task_id,
            h.stack_base,
            h.region.as_str(),
        )),
        None => kernel_hal::oops_log::report(format_args!(
            "[soft-smash] {}={:#x} -> OUTSIDE all executor stacks \
                 (walked {} CPUs, skipped {}, {} executors)\n",
            label,
            if label == "rsp" { rsp } else { rbp },
            attr.cpus_walked,
            attr.cpus_skipped,
            attr.executors_seen,
        )),
    };
    fmt_hit("rsp", attr.rsp);
    fmt_hit("rbp", attr.rbp);

    // Dense .text-range scan up the victim coroutine stack. The smash zeroes
    // only the deepest 24 B (the immediate return slot), so the CALLER chain
    // above it — executor loop -> task poll -> the ioctl/driver path that led
    // here (nvidia.rs under GL=1) — is intact. The default backtrace walks the
    // rbp chain and stops at the zeroed frame; this instead sweeps every 8 B
    // qword of the used stack and prints those that fall in the kernel .text
    // range, i.e. return addresses. Symbolize them (llvm-addr2line -e zcore
    // -fCi <ret ...>) to name the function that overran its stack. Small
    // scalars, RFLAGS residue and heap/data pointers are all outside .text and
    // skipped. Best-effort and allocation-free; each read is page-table gated.
    #[cfg(all(target_arch = "x86_64", not(feature = "libos")))]
    {
        use kernel_hal::vm::{GenericPageTable, PageTable};
        // The window is the image's own `stext`..`etext`, via `kaddr`. It was
        // a pair of literals whose comment named the `etext` of one single
        // build ("~= 0x...005b_bb27"), rounded up to 6 MiB: the next build
        // that grows past that bound silently stops naming return addresses,
        // which is the one thing this scan exists to do.
        let pt = PageTable::from_current();
        let mapped = |a: u64| {
            pt.query(a as usize)
                .map(|(_, f, _)| !f.is_empty())
                .unwrap_or(false)
        };
        kernel_hal::oops_log::report_str(
            "[kchain] .text return-address chain up the victim stack \
             (symbolize: llvm-addr2line -e zcore -fCi <ret ...>):\n",
        );
        let base = (rsp as u64) & !0x7;
        let end = base.saturating_add(0x4000); // 16 KiB: covers the ioctl chain
        let (mut a, mut printed) = (base, 0u32);
        while a < end && printed < 60 {
            if mapped(a) {
                let v = unsafe { core::ptr::read_volatile(a as *const u64) };
                if kernel_hal::kaddr::is_kernel_text(v) {
                    kernel_hal::oops_log::report(format_args!(
                        "[kchain]   @{:#x} ret={}\n",
                        a,
                        kernel_hal::ksyms::Addr(v),
                    ));
                    printed += 1;
                }
            }
            a = a.saturating_add(8);
        }
        core::mem::forget(pt); // from_current() must not free the live CR3 table
        kernel_hal::oops_log::report(format_args!(
            "[kchain] end — {} .text words in [{:#x},{:#x})\n",
            printed, base, end,
        ));
    }
}

/// The guard in front of every user-pointer dereference.
///
/// `UserPtr::check_len` asks this before handing a raw pointer to a syscall,
/// and a wrong `true` is a kernel page fault with no fixup behind it -- which
/// is to say, a kernel DoS reachable from any syscall by any process. The
/// interesting cases live with the walk itself, in
/// `VmAddressRegion::range_is_mapped`; what is pinned here is the wiring.
#[cfg(test)]
mod check_user_range_tests {
    use super::*;
    use alloc::sync::Arc;
    use kernel_hal::MMUFlags;
    use zircon_object::task::{Job, Process};
    use zircon_object::vm::{VmAddressRegion, VmObject};

    const USER_RW: MMUFlags = MMUFlags::from_bits_truncate(
        MMUFlags::READ.bits() | MMUFlags::WRITE.bits() | MMUFlags::USER.bits(),
    );

    /// Run `f` inside an `async_std` task, which is where the current-thread
    /// slot lives: `kernel_hal`'s libos `set_current_thread` writes a
    /// `task_local!`, so outside a task it has nowhere to go and
    /// `get_current_thread` answers `None`.
    fn in_a_task(f: impl FnOnce()) {
        async_std::task::block_on(async move { f() });
    }

    /// A process whose address space has two mapped pages with an unmapped one
    /// between them, made the current thread's.
    fn a_process_with_a_hole_in_its_address_space() -> (Arc<VmAddressRegion>, usize) {
        let proc = Process::create(&Job::root(), "check_user_range").unwrap();
        let thread = Thread::create(&proc, "t").unwrap();
        kernel_hal::thread::set_current_thread(Some(thread));
        let vmar = proc.vmar();
        let base = vmar.addr();
        let vmo = VmObject::new_paged(1);
        vmar.map_at(0, vmo.clone(), 0, 0x1000, USER_RW).unwrap();
        vmar.map_at(0x2000, vmo, 0, 0x1000, USER_RW).unwrap();
        (vmar, base)
    }

    /// With no current thread there is no user address space to ask, so the
    /// access is not a user-pointer access and the answer is yes. A `false`
    /// here would turn every kernel-internal access into a spurious EFAULT.
    #[test]
    fn with_no_current_thread_there_is_nothing_to_refuse() {
        assert!(
            kernel_hal::thread::get_current_thread().is_none(),
            "a plain #[test] runs outside any task, which is the case under test"
        );
        assert!(ZcoreKernelHandler.check_user_range(0, 0));
        assert!(ZcoreKernelHandler.check_user_range(0xdead_beef, 0x1000));
    }

    #[test]
    fn a_range_the_process_maps_is_allowed() {
        in_a_task(|| {
            let (_vmar, base) = a_process_with_a_hole_in_its_address_space();
            assert!(ZcoreKernelHandler.check_user_range(base, 1));
            assert!(ZcoreKernelHandler.check_user_range(base, 0x1000));
        });
    }

    #[test]
    fn a_range_the_process_does_not_map_is_refused() {
        in_a_task(|| {
            let (_vmar, base) = a_process_with_a_hole_in_its_address_space();
            assert!(!ZcoreKernelHandler.check_user_range(base + 0x1000, 1));
            assert!(!ZcoreKernelHandler.check_user_range(base + 0x8000, 0x1000));
        });
    }

    /// The bug this guard had: both ends of the range are mapped and the page
    /// between them is not, and the old first-and-last-byte check said yes.
    #[test]
    fn a_range_that_spans_a_hole_is_refused() {
        in_a_task(|| {
            let (vmar, base) = a_process_with_a_hole_in_its_address_space();
            assert!(
                vmar.find_mapping(base).is_some(),
                "the first byte is mapped"
            );
            assert!(
                vmar.find_mapping(base + 0x2000).is_some(),
                "and so is the last"
            );
            assert!(
                !ZcoreKernelHandler.check_user_range(base, 0x2001),
                "a buffer spanning an unmapped page must not get a green light"
            );
        });
    }

    /// An overflowing length is refused rather than waved through: this is a
    /// bounds check, and it used to answer `true` here.
    #[test]
    fn a_length_that_wraps_the_address_space_is_refused() {
        in_a_task(|| {
            let (_vmar, base) = a_process_with_a_hole_in_its_address_space();
            assert!(!ZcoreKernelHandler.check_user_range(base, usize::MAX));
            assert!(!ZcoreKernelHandler.check_user_range(usize::MAX, 2));
        });
    }

    /// `check_user_access` asks the pages' flags, through
    /// `VmAddressRegion::range_allows`: a read-only page of the current
    /// process may be read and not written, and with no current thread there
    /// is nothing to refuse, as for the mapping check.
    #[test]
    fn a_read_only_page_may_be_read_and_not_written() {
        assert!(ZcoreKernelHandler.check_user_access(0xdead_beef, 8, MMUFlags::WRITE));
        in_a_task(|| {
            let (vmar, base) = a_process_with_a_hole_in_its_address_space();
            vmar.protect(base, 0x1000, MMUFlags::READ | MMUFlags::USER)
                .unwrap();
            assert!(ZcoreKernelHandler.check_user_access(base, 8, MMUFlags::READ));
            assert!(
                !ZcoreKernelHandler.check_user_access(base, 8, MMUFlags::WRITE),
                "a write into a read-only page got a green light"
            );
            assert!(ZcoreKernelHandler.check_user_access(base + 0x2000, 8, MMUFlags::WRITE));
            assert!(!ZcoreKernelHandler.check_user_access(base + 0x1000, 1, MMUFlags::READ));
        });
    }

    /// A zero-length access touches no byte, so it needs no mapping -- what a
    /// zero-length `read` or `write` relies on.
    #[test]
    fn a_zero_length_access_needs_no_mapping() {
        in_a_task(|| {
            let (_vmar, base) = a_process_with_a_hole_in_its_address_space();
            assert!(ZcoreKernelHandler.check_user_range(base + 0x1000, 0));
        });
    }
}

/// The stop screen names the callers of a faulting function by reading the
/// stack, because the frame-pointer walk cannot cross the NVIDIA RM's C.
#[cfg(test)]
mod stop_screen_caller_tests {
    use super::pick_return_addresses;

    /// `call rel32`, then the return address.
    const AFTER_DIRECT_CALL: [u8; 8] = [0x48, 0x89, 0xc7, 0xe8, 0x10, 0x20, 0x30, 0x40];
    /// `call *%rax` (`ff d0`).
    const AFTER_INDIRECT_CALL: [u8; 8] = [0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0xff, 0xd0];
    /// The end of a `mov` -- a function's address taken, not a call.
    const AFTER_A_MOV: [u8; 8] = [0x90, 0x90, 0x90, 0x48, 0x8b, 0x45, 0xf8, 0x90];

    const TEXT: u64 = 0xffff_ff00_0010_0000;

    fn tail(w: u64) -> Option<[u8; 8]> {
        match w {
            w if w == TEXT + 0x10 => Some(AFTER_DIRECT_CALL),
            w if w == TEXT + 0x20 => Some(AFTER_A_MOV),
            w if w == TEXT + 0x30 => Some(AFTER_INDIRECT_CALL),
            _ => None,
        }
    }

    /// Only the words a CALL pushed, in stack order: not the `1`, not a heap
    /// pointer, and not a `.text` word that is a function pointer in a local.
    #[test]
    fn only_words_a_call_pushed_are_named() {
        let stack = [
            0x1,
            TEXT + 0x10,
            0xffff_ff00_2193_0380,
            TEXT + 0x20,
            TEXT + 0x30,
        ];
        let mut out = [0; 6];
        let n = pick_return_addresses(stack, tail, &mut out);
        assert_eq!(&out[..n], &[TEXT + 0x10, TEXT + 0x30]);
    }

    /// The screen has room for so many; the nearest callers are the ones kept.
    #[test]
    fn the_nearest_callers_are_kept_when_there_are_more() {
        let stack = [TEXT + 0x30, TEXT + 0x10, TEXT + 0x30, TEXT + 0x10];
        let mut out = [0; 2];
        assert_eq!(pick_return_addresses(stack, tail, &mut out), 2);
        assert_eq!(out, [TEXT + 0x30, TEXT + 0x10]);
    }

    #[test]
    fn a_stack_without_return_addresses_names_nobody() {
        let mut out = [0; 6];
        assert_eq!(
            pick_return_addresses([0, 0x1, TEXT + 0x20], tail, &mut out),
            0
        );
    }
}

/// The judged lines of the fault reporter, on the host.
#[cfg(test)]
mod tests {
    use super::*;

    /// A stop screen the owner photographs has no serial console behind it, so
    /// the sentence that turns four DEADLOCK blocks into one event has to be in
    /// the banner itself.
    #[test]
    fn a_fault_with_the_heap_lock_held_says_so_on_the_screen() {
        let note = heap_lock_banner_note(true);
        assert!(
            note.starts_with('\n'),
            "it is appended to a line: {:?}",
            note
        );
        assert!(note.contains("HELD THE KERNEL HEAP LOCK"));
        assert!(
            note.contains("CONSEQUENCE"),
            "the point is that the DEADLOCK reports that follow are not a second bug"
        );
    }

    /// And costs the ordinary fault nothing: no stray blank line, no sentence
    /// about a lock nobody held.
    #[test]
    fn a_fault_without_the_lock_adds_nothing_at_all() {
        assert_eq!(heap_lock_banner_note(false), "");
    }

    /// A null base with the field offset on it is the shape every one of these
    /// captures has had -- `vaddr=0x71` from `Process::exit+0xb9`, which is a
    /// `lock incq (%rdx)` through a smashed thread-list entry. The screen has
    /// to name the register that held it.
    #[test]
    fn a_register_holding_the_base_of_the_fault_is_named() {
        let mut gprs = [0u64; 16];
        // Everything but one register holds something unrelated, so a mask
        // that named them all would pass this by accident.
        for (i, r) in gprs.iter_mut().enumerate() {
            *r = 0xffff_ff00_0040_0000 + (i as u64 + 1) * 0x1_0000;
        }
        gprs[3] = 0; // rdx: the null base
        let mask = base_candidate_mask(&gprs, 0x71, false);
        assert_eq!(mask, 1 << 3, "solo rdx explica una direccion de 0x71");
    }

    /// And says nothing when nothing in the file explains the address: a
    /// candidate base invented out of an unrelated value sends the reader
    /// after the wrong object.
    #[test]
    fn registers_that_explain_nothing_are_not_named() {
        let mut gprs = [0u64; 16];
        for (i, r) in gprs.iter_mut().enumerate() {
            // Small values: counts and lengths, which line up against a
            // near-null fault address only by coincidence.
            *r = i as u64 + 1;
        }
        assert_eq!(base_candidate_mask(&gprs, 0x71, false), 0);
    }

    /// The banner is a fixed stack buffer whose writer truncates silently, so a
    /// note long enough to push the lines after it off the screen would trade
    /// one lost finding for another.
    #[test]
    fn the_note_cannot_crowd_the_rest_of_the_banner_out() {
        assert!(
            heap_lock_banner_note(true).len() < 256,
            "note is {} B of a {} B banner",
            heap_lock_banner_note(true).len(),
            crate::lang::BANNER_BYTES,
        );
    }
}
