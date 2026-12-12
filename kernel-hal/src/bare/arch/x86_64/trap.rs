use crate::context::TrapReason;
use core::fmt::Write as _;
use trapframe::TrapFrame;

pub(super) const X86_INT_LOCAL_APIC_BASE: usize = 0xf0;
pub(super) const _X86_INT_APIC_SPURIOUS: usize = X86_INT_LOCAL_APIC_BASE;
pub(super) const X86_INT_APIC_TIMER: usize = X86_INT_LOCAL_APIC_BASE + 0x1;
pub(super) const _X86_INT_APIC_ERROR: usize = X86_INT_LOCAL_APIC_BASE + 0x2;

// ISA IRQ numbers
pub(super) const _X86_ISA_IRQ_PIT: usize = 0;
pub(super) const X86_ISA_IRQ_KEYBOARD: usize = 1;
pub(super) const _X86_ISA_IRQ_PIC2: usize = 2;
pub(super) const X86_ISA_IRQ_COM2: usize = 3;
pub(super) const X86_ISA_IRQ_COM1: usize = 4;
pub(super) const _X86_ISA_IRQ_CMOSRTC: usize = 8;
pub(super) const X86_ISA_IRQ_MOUSE: usize = 12;
pub(super) const _X86_ISA_IRQ_IDE: usize = 14;

fn breakpoint() {
    panic!("\nEXCEPTION: Breakpoint");
}

#[cfg(target_arch = "x86_64")]
fn kernel_trap_name(trap_num: usize) -> &'static str {
    match trap_num {
        0x0 => "#DE divide error",
        0x1 => "#DB debug",
        0x3 => "#BP breakpoint",
        0x4 => "#OF overflow",
        0x5 => "#BR bound range",
        0x6 => "#UD invalid opcode",
        0x7 => "#NM device not available (FPU/SSE?)",
        0x8 => "#DF double fault",
        0x9 => "#MC coprocessor segment overrun",
        0xa => "#TS invalid TSS",
        0xb => "#NP segment not present",
        0xc => "#SS stack fault",
        0xd => "#GP general protection",
        0xe => "#PF page fault",
        0x10 => "#MF x87 FP exception",
        0x11 => "#AC alignment check",
        0x13 => "#XF SIMD FP exception",
        0x100 => "syscall",
        _ => "unknown",
    }
}

pub(super) fn super_timer() {
    crate::timer::timer_tick();
    // Ten times a second, on the timekeeper only: one status read. The
    // counter was shared by every CPU's tick, so with N CPUs the console was
    // polled N times as often (and N CPUs fought over its drain lock).
    // The timekeeper never stretches its tick unless `NOHZ` asks, which is
    // what other per-machine tick work relies on too.
    if crate::cpu::cpu_id() as usize != crate::deadline::TIMEKEEPER_CPU {
        return;
    }
    static TICKS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
    if TICKS
        .fetch_add(1, core::sync::atomic::Ordering::Relaxed)
        .is_multiple_of(25)
    {
        super::drivers::poll_console_rx();
    }
}

/// Resume after skipping a corrupt timer callback: the faulting `call` already
/// pushed its return address; after `iretq` RSP points at that slot, so a
/// single `ret` pops it and continues the `timer_tick` loop.
#[unsafe(naked)]
unsafe extern "C" fn timer_cb_fault_recover() {
    core::arch::naked_asm!("ret");
}

/// `[rsp]` was null (corrupt CALL return). Unused: pop-null recover was
/// removed after it #PF-looped on zero-chains (+0x80). Kept as a labelled
/// stub for crash-site searches.
#[unsafe(naked)]
#[allow(dead_code)]
unsafe extern "C" fn null_slot_fault_recover() {
    core::arch::naked_asm!("ud2",);
}

/// Whether `ret` is a `.text` address at all — the bounds come from the
/// linker's own `stext`/`etext` (see [`crate::kaddr`]), not from a literal.
///
/// An RFLAGS-shaped value cannot reach here: RF is bit 16, so a saved RFLAGS
/// has a zero top half and this window does not. The guard that used to be
/// spelled out alongside is load-bearing only in the companion question, on
/// a word whose top half is already gone — [`crate::kaddr::truncated_text`].
#[inline]
fn looks_like_kernel_text_ret(ret: u64) -> bool {
    crate::kaddr::is_kernel_text(ret)
}

/// Whether the instruction ending at `ret` is a CALL — i.e. whether `ret` can
/// be a genuine return address at all, rather than a stack qword that merely
/// *ranges* like `.text`.
///
/// The distinction is what separates the two faults this recovery path can be
/// invoked for, and only one of them is repairable:
///
///  * a `call` through a corrupt fn-ptr — the CPU pushed the true return
///    address, `[rsp]` holds it, and resuming there skips exactly one call;
///  * a `ret` that popped garbage (stack overwritten / RSP desynced) — `[rsp]`
///    now holds whatever the *next* stack slot contained. Symbolizing a real
///    capture (ret=0xffffff0000073bf2, three occurrences) against a
///    reproduced ELF put that value in the **middle of a `je`** in
///    `timer_tick`: it was never pushed by any call. "Resuming" at it
///    executes from a byte offset the compiler never emitted — clc/add
///    garbage until the decoder resyncs — which corrupts flags/registers and
///    manufactures the very cascade (three escalating repairs, then a
///    zero-chain crash) the repair exists to prevent.
///
/// A return address is by definition preceded by its CALL, so decode
/// backwards: direct `call rel32` (E8, 5 bytes) or the FF /2 indirect family
/// with optional REX — the encodings rustc emits for `fn` and vtable calls.
/// False negatives (an exotic prefix) leave the repair declined and the fault
/// reported, which is the safe direction; a false positive needs the exact
/// bytes of a CALL immediately before an address the corrupted stack happens
/// to name — vanishingly unlikely, and no worse than today's behaviour.
///
/// `ret` must already have passed [`looks_like_kernel_text_ret`], so the
/// bytes read here are inside mapped, read-only kernel `.text`.
fn preceded_by_call(ret: u64) -> bool {
    let (text_lo, _) = crate::kaddr::kernel_text();
    if ret < text_lo + 8 {
        return false;
    }
    let mut tail = [0u8; 8];
    for (i, b) in tail.iter_mut().enumerate() {
        // SAFETY: `ret - 8 + i` is within [ret - 8, ret), inside mapped kernel
        // .text (caller contract above); .text is never unmapped.
        *b = unsafe { core::ptr::read_volatile((ret - 8 + i as u64) as *const u8) };
    }
    crate::kaddr::ends_with_call(&tail)
}

// ── Idle-halt stack seal ────────────────────────────────────────────────────
//
// Four crash captures share one shape: a CPU parked in `Executor::run` →
// `hal_cpu_idle` → `hlt` resumes and a `ret` pops zero from a return slot that
// was overwritten behind its back — `rip=0x0` EXECUTE, `in_timer_callback=
// false`, no current thread, always at the same in-stack depth, on whichever
// executor happened to be parked. A first-generation detector scanned the
// resume window at wake-up for "any `.text` pointer" and stayed silent through
// a full crash: stale call residue above the destroyed slot satisfies it, and
// corruption that happens *after* the wake IRQ (inside the tick work that runs
// on this very stack) postdates the scan entirely.
//
// This is the exact version: **seal** the window above RSP on the way into the
// halt (copy the qwords aside), **verify** it against the copy on the wake IRQ.
// Nothing may legitimately write above a halted CPU's RSP — the wake IRQ's own
// frame goes below — so any difference IS the corruption, reported as
// addr/old/new pairs with the resume point marked. The diff's shape (aligned
// block? object-sized span? ASCII?) is the writer's fingerprint, and "no diff
// during the halt, crash anyway" is equally decisive: it moves the corruption
// window to the wake path itself.
//
// Healthy cost: one 320-byte copy per halt entry and one compare per idle-wake
// IRQ — a few hundred loads/sec per idle CPU.

/// Sealed qwords above the halted RSP. Deliberately larger than the observed
/// zero-span start (the victim slot sits within ~0x30 of the halted RSP).
const IDLE_SEAL_QWORDS: usize = 40; // 320 B

/// One seal per CPU: the snapshot base RSP (0 = disarmed) and the saved window.
/// Single-writer per CPU (its own idle path); the compare runs on the same CPU
/// from the wake IRQ, so `Relaxed` word stores under an acquire/release flag
/// are enough.
struct IdleSeal {
    rsp: core::sync::atomic::AtomicU64,
    words: [core::sync::atomic::AtomicU64; IDLE_SEAL_QWORDS],
}

static IDLE_SEALS: [IdleSeal; 64] = [const {
    IdleSeal {
        rsp: core::sync::atomic::AtomicU64::new(0),
        words: [const { core::sync::atomic::AtomicU64::new(0) }; IDLE_SEAL_QWORDS],
    }
}; 64];

/// Copy the window from `anchor` upward into this CPU's seal.
///
/// Called by `hal_cpu_idle` immediately before its `sti; hlt`, with `anchor`
/// the address of a local variable in `hal_cpu_idle`'s own frame. That choice
/// of base is load-bearing, learned from a live false positive: the first
/// version sealed from this function's RSP, which is one push below the slot
/// where `hal_cpu_idle`'s outgoing `call`s store their return addresses. A
/// second wake IPI (vector 0xf3) that arrived while `call idle_stack_unseal`
/// was re-using that slot compared it against the stale copy and reported the
/// legitimate 7-byte call-site difference (`sti`+`hlt`+`call` = 7 bytes) as
/// corruption — which latched the smash flag and halted an otherwise healthy
/// machine. SysV locals live at or above the frame's RSP while `call` pushes
/// go below it, so an anchor local is on the stable side of that line by ABI,
/// not by compiler mood.
///
/// Everything in `[anchor, anchor + 320)` is genuinely constant while armed:
/// `hal_cpu_idle`'s locals and saved registers (written in its prologue,
/// consumed after disarm), its return slot, and its callers' frames. The only
/// code that runs between seal and disarm is `sti; hlt`, the wake IRQs (whose
/// frames go below the halted RSP), and the `call idle_stack_unseal` push —
/// all below `anchor`.
///
/// Reading 320 bytes upward is in-bounds by construction on the executor idle
/// path: every capture puts the halted RSP ~0x510 below the coroutine stack's
/// top, and the frames of `run_executor`/`Executor::run` above are live
/// mapped stack.
#[inline(never)]
pub(super) fn idle_stack_seal(anchor: usize) {
    use core::sync::atomic::Ordering;
    let cpu = super::cpu::cpu_id() as usize;
    if cpu >= 64 {
        return;
    }
    let base = (anchor as u64) & !7;
    let seal = &IDLE_SEALS[cpu];
    for (i, w) in seal.words.iter().enumerate() {
        let a = base + (i as u64) * 8;
        // SAFETY: 8-aligned, within the live region of this CPU's current
        // stack (see the doc comment).
        w.store(
            unsafe { core::ptr::read_volatile(a as *const u64) },
            Ordering::Relaxed,
        );
    }
    seal.rsp.store(base, Ordering::Release);
}

/// Disarm this CPU's seal — the halt is over and the stack is live again.
///
/// Verifies the window one last time BEFORE disarming. The wake-IRQ check
/// (`check_idle_seal`) runs before that wake's tick work; this one runs after
/// all of it, back in `hal_cpu_idle` — so a diff that appears only here was
/// written by code the halt's wakes executed on this very stack (or by
/// another CPU racing the halt's tail). The seal's own design note called
/// this exact gap out ("corruption that happens *after* the wake IRQ …
/// postdates the scan entirely"): every crash capture shows the fatal `ret`
/// firing after a clean wake check, which is only possible if the zeroing
/// lands in this window. And since the fatal `ret` is still ahead of us at
/// this point, the report gets out BEFORE the crash it explains.
pub(super) fn idle_stack_unseal() {
    use core::sync::atomic::Ordering;
    let cpu = super::cpu::cpu_id() as usize;
    if cpu >= 64 {
        return;
    }
    verify_idle_seal(cpu, 0, 0, 0, true);
    IDLE_SEALS[cpu].rsp.store(0, Ordering::Release);
}

/// Verify the sealed window on a wake IRQ. Any qword at or above the halted
/// RSP (`tf.rsp`) that differs from its sealed copy was written while the CPU
/// slept — report every such slot while the evidence is fresh.
fn check_idle_seal(tf: &TrapFrame) {
    let cpu = super::cpu::cpu_id() as usize;
    if cpu >= 64 {
        return;
    }
    verify_idle_seal(cpu, tf.rsp as u64, tf.rip, tf.trap_num, false);
}

/// Shared seal-vs-memory diff for both probes: the wake-IRQ check
/// (`at_unseal=false`, with the trap's rsp/rip/vector) and the unseal check
/// (`at_unseal=true`, after the tick work). Separate one-shot report latches:
/// a wake report must not eat the more-decisive unseal report, and vice
/// versa.
fn verify_idle_seal(cpu: usize, resume: u64, rip: usize, vector: usize, at_unseal: bool) {
    use core::sync::atomic::{AtomicBool, Ordering};
    let seal = &IDLE_SEALS[cpu];
    let base = seal.rsp.load(Ordering::Acquire);
    if base == 0 {
        return;
    }
    let mut diffs = 0usize;
    for (i, w) in seal.words.iter().enumerate() {
        let a = base + (i as u64) * 8;
        if a < resume {
            continue; // below the halted RSP: the wake IRQ frame lives here
        }
        // SAFETY: sealed addresses were readable at seal time and are on this
        // CPU's own parked stack.
        let now = unsafe { core::ptr::read_volatile(a as *const u64) };
        let then = w.load(Ordering::Relaxed);
        if now == then {
            continue;
        }
        if diffs == 0 {
            ::executor::note_heap_smash_suspected();
            static REPORTED_WAKE: AtomicBool = AtomicBool::new(false);
            static REPORTED_UNSEAL: AtomicBool = AtomicBool::new(false);
            let latch = if at_unseal {
                &REPORTED_UNSEAL
            } else {
                &REPORTED_WAKE
            };
            if latch.swap(true, Ordering::SeqCst) {
                return; // one full report per probe is enough; stay quiet afterwards
            }
            let attr = ::executor::attribute_fault_stack_ptrs(base as usize, 0);
            let exec = attr.rsp.map(|h| h.executor_id).unwrap_or(0);
            crate::console::serial_write_fmt_spin(format_args!(
                "\n[idle-smash{}] CPU{} exec={} stack overwritten {}: \
                 sealed_base={:#x} resume_rsp={:#x} resume_rip={:#x} \
                 wake_vector={:#x} — diffs (addr: sealed -> now):\n",
                if at_unseal { "-late" } else { "" },
                cpu,
                exec,
                if at_unseal {
                    "DURING THIS HALT'S TICK WORK (post-wake-check, pre-return \
                     — the writer just ran on this CPU, or another CPU raced \
                     the halt's tail)"
                } else {
                    "WHILE HALTED"
                },
                base,
                resume,
                rip,
                vector,
            ));
        }
        diffs += 1;
        crate::console::serial_write_fmt_spin(format_args!(
            "[idle-smash]   @{:#x}: {:#018x} -> {:#018x}{}\n",
            a,
            then,
            now,
            if resume != 0 && a == resume {
                "  <-- resume rsp"
            } else {
                ""
            },
        ));
    }
    if diffs > 0 {
        crate::console::serial_write_fmt_spin(format_args!(
            "[idle-smash] {} qword(s) changed during one halt on CPU{} ({})\n",
            diffs,
            cpu,
            if at_unseal {
                "caught at unseal"
            } else {
                "caught at wake"
            },
        ));
    }
}

/// One-shot: trap vector + error + first 4 stack qwords (CALL vs RET-of-null).
fn dump_null_execute_stack_once(tf: &TrapFrame, sp: u64, slot0: u64) {
    use core::sync::atomic::{AtomicBool, Ordering};
    static DUMPED: AtomicBool = AtomicBool::new(false);
    if DUMPED.swap(true, Ordering::SeqCst) {
        return;
    }
    let mut q = [slot0, 0u64, 0u64, 0u64];
    for (i, slot) in q.iter_mut().enumerate().skip(1) {
        let a = sp + (i * 8) as u64;
        if crate::kaddr::is_kernel_stack_qword(a) {
            // SAFETY: a is 8-aligned in the kernel stack VA window.
            *slot = unsafe { core::ptr::read_volatile(a as *const u64) };
        }
    }
    crate::oops_log::report(format_args!(
        "\n[null-exec] trap_num={:#x} error_code={:#x} fault_rsp={:#x} \
         [0]={:#x} [1]={:#x} [2]={:#x} [3]={:#x} \
         (CALL→null keeps return at [0]; RET-of-0 already popped → [0] is next)\n",
        tf.trap_num, tf.error_code, sp, q[0], q[1], q[2], q[3],
    ));
    // The victim's registers at the fatal jump. rbp=0 with a `pop rbp; ret`
    // epilogue means the saved-rbp slot was zeroed along with the return
    // slot; rbx/r12-r15 restored to 0 extend the wipe's known reach one
    // callee-saved pop each. The arg/scratch registers still point at the
    // objects the dying call chain was touching — the victim's identity.
    crate::oops_log::report(format_args!(
        "[null-exec] regs: rax={:#x} rbx={:#x} rcx={:#x} rdx={:#x} rsi={:#x} rdi={:#x}\n\
         [null-exec]       rbp={:#x} r8={:#x} r9={:#x} r10={:#x} r11={:#x}\n\
         [null-exec]       r12={:#x} r13={:#x} r14={:#x} r15={:#x} rflags={:#x}\n",
        tf.rax,
        tf.rbx,
        tf.rcx,
        tf.rdx,
        tf.rsi,
        tf.rdi,
        tf.rbp,
        tf.r8,
        tf.r9,
        tf.r10,
        tf.r11,
        tf.r12,
        tf.r13,
        tf.r14,
        tf.r15,
        tf.rflags,
    ));
    if tf.rflags as u64 & crate::kaddr::RFLAGS_DF != 0 {
        crate::oops_log::report(format_args!(
            "[null-exec] rflags={:#x}: {}\n",
            tf.rflags,
            crate::kaddr::DF_SET_NOTE,
        ));
    }
    // The writer's fingerprint is the SHAPE of the zero run, not just the slot
    // that faulted: where it starts and ends, how long it is, and how it is
    // aligned. A page-aligned 0x1000 run is a zeroed frame (a device DMA / a
    // freshly-scrubbed GPU buffer written over a stack); a ~0x400 run is a
    // specific sized buffer; a run that starts mid-qword is a `memset` with a
    // computed length. Scan the contiguous zeros around the fault slot (bounded,
    // 8-aligned reads in the stack window only) and report the extent so a photo
    // of ONE crash is enough to classify the writer without another boot.
    let readable = crate::kaddr::is_kernel_stack_qword;
    let read8 = |a: u64| -> Option<u64> {
        // SAFETY: caller-guaranteed 8-aligned address inside the mapped kernel
        // coroutine-stack window; a stray read there cannot fault (the guard
        // pages are outside the kernel-half window, and this is diagnostic-only).
        readable(a).then(|| unsafe { core::ptr::read_volatile(a as *const u64) })
    };
    // Nothing under this boundary is evidence: the CPU wrote it delivering this
    // very fault (see `kaddr::exception_frame_top`). Walking down into it used
    // to count the SS slot -- always zero in kernel mode -- as part of the run,
    // and to report the saved RSP under it as the writer's "fingerprint".
    let frame_top = crate::kaddr::exception_frame_top(sp);
    if read8(sp) == Some(0) {
        // Walk down (toward stack_base, as far as the exception frame) and up
        // (toward stack_top) over zeros.
        let mut lo = sp;
        let mut steps = 0u64;
        while steps < 1024 {
            let prev = lo.wrapping_sub(8);
            if prev >= frame_top && read8(prev) == Some(0) {
                lo = prev;
                steps += 1;
            } else {
                break;
            }
        }
        let mut hi = sp;
        steps = 0;
        while steps < 1024 {
            let next = hi.wrapping_add(8);
            if read8(next) == Some(0) {
                hi = next;
                steps += 1;
            } else {
                break;
            }
        }
        let run_len = hi + 8 - lo;
        crate::oops_log::report(format_args!(
            "[null-exec] zero-run [{:#x}..{:#x}] len={:#x} ({} B) \
             start_align={:#x} (4K-aligned start={}); the bracketing non-zero \
             words below name the buffer edges\n",
            lo,
            hi + 8,
            run_len,
            run_len,
            lo & 0xfff,
            (lo & 0xfff) == 0,
        ));
        // The two words that BRACKET the run (first non-zero on each side) are
        // the survivors the writer did NOT touch — their values often identify
        // the neighbouring live frame (a return address, an Arc, poison). Below
        // the run, only when the run stopped above the exception frame: when it
        // reaches it, the word under it is the CPU's, and where the run really
        // started was overwritten by this fault's own delivery.
        if lo == frame_top {
            crate::oops_log::report(format_args!(
                "[null-exec]   below: the run reaches the frame the CPU pushed for \
                 this fault at {:#x} (SS=0, then the faulting RSP); where it \
                 started is not recoverable{}\n",
                frame_top,
                if slot0 == 0 && tf.rip == 0 {
                    ", and the slot the ret popped held 0 (that is where rip=0 came from)"
                } else {
                    ""
                },
            ));
        } else if let Some(below) = read8(lo.wrapping_sub(8)) {
            crate::oops_log::report(format_args!(
                "[null-exec]   below @{:#x} = {:#018x}\n",
                lo - 8,
                below,
            ));
        }
        if let Some(above) = read8(hi + 8) {
            crate::oops_log::report(format_args!(
                "[null-exec]   above @{:#x} = {:#018x}\n",
                hi + 8,
                above
            ));
        }
        // Auto-arm a hardware write-watch on the run's HIGHEST word: the one
        // furthest up the stack, in the oldest frame, which normal stack use
        // rewrites least often. (It used to take the lowest, which was the SS
        // slot of this fault's own exception frame: the stack's most recently
        // written word, and rewritten by the next event delivered at this
        // depth.) The machine now survives this fault
        // (contained; the single-core TLB wedge is fixed), the desktop respawns
        // and re-triggers the same deterministic corruption, and the write-watch
        // then traps at the writer's EXACT rip — the datum this whole hunt has
        // been missing. Non-invasive: a #DB is delivered after the store retires,
        // so the corruption still lands and the handler only reports; it
        // self-disarms after a few hits (see watchpoint::handle_debug) so it can
        // never storm even if the chosen word turns out to be legitimately
        // written. Costs nothing until it fires.
        if crate::watchpoint::watch_write(hi as usize, 8) {
            crate::oops_log::report(format_args!(
                "[null-exec] ARMED write-watch on 8B at {:#x} (top of the zero \
                 run); the writer's NEXT strike traps with its rip — \
                 symbolize [watchpoint] rip with llvm-addr2line -e zcore\n",
                hi,
            ));
        }
    }
    report_dma_uaf_if_recycled(sp);
}

/// Smoking-gun test for the device/mapping use-after-free: was the physical
/// frame backing the faulting stack address a DMA buffer freed recently?
///
/// The physmap stack guard catches a CPU physmap write that aliases a stack,
/// but not a DEVICE DMA or a userspace `VmObject::new_physical` mapping that
/// writes a physical block after `drivers_dma_dealloc` returned it to the pool
/// and `frame_alloc` re-handed it to this coroutine stack. `dma_free_note`
/// records every freed DMA block; if the corrupted stack frame is one of them,
/// this names the writer class the null-execute fault could not otherwise
/// explain. Best-effort and allocation-free — safe on the fault path.
fn report_dma_uaf_if_recycled(sp: u64) {
    use crate::vm::{GenericPageTable, PageTable};
    let va = sp as usize;
    if !crate::kaddr::is_kernel_stack_addr(va as u64) {
        return;
    }
    let pt = PageTable::from_current();
    let paddr = match pt.query(va) {
        Ok((pa, _, _)) => pa,
        Err(_) => {
            core::mem::forget(pt);
            return;
        }
    };
    core::mem::forget(pt);
    if let Some(frees_ago) = crate::stack_guard::paddr_recently_freed_dma(paddr) {
        crate::oops_log::report(format_args!(
            "[dma-uaf] the corrupted stack frame pa={:#x} was a DMA buffer freed \
             {} DMA-free(s) ago — a device descriptor or a userspace \
             VmObject::new_physical mapping wrote it AFTER free: THIS is the \
             zero-writer (a freed GEM/ring recycled into a live coroutine stack)\n",
            paddr, frees_ago,
        ));
    }
}

/// Prints "= this address + N" when a word points just past its own slot.
///
/// Prints the result of the live-deadline probe as a clause, or nothing.
///
/// A `Display` rather than an `if`/`else` pair in the call because the clause
/// has three outcomes (a hit, a miss, and "the word is not a clock value so
/// the question does not arise") and only the third one must print nothing at
/// all -- a report that says "no match" about a pointer invites the reader to
/// believe a match was possible.
struct MatchedDeadline(Option<usize>);

impl core::fmt::Display for MatchedDeadline {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self.0 {
            Some(cpu) => write!(
                f,
                " AND is the deadline CPU{} has published right now, \
                 so this is the tick's own stray-sweep residue and not a writer",
                cpu
            ),
            None => Ok(()),
        }
    }
}

/// Try to contain a null-range EXECUTE #PF from a bad `call` (corrupt fn-ptr /
/// vtable). Returns `true` if the trap frame was rewritten to skip the call
/// (caller must `return` from `trap_handler` without panicking).
///
/// Safe when `[tf.rsp]` still holds a full kernel `.text` return address
/// (the qword the CALL pushed). A smashed `[rsp]` is not repaired by
/// scanning for some other CALL return — that longjmp resumed
/// `TicketMutex::lock` with dead registers (READ #PF at `lock+0x9f`).
/// Truncated residues return false and isolation contains the fault.
///
/// `tf.rsp` must be the **faulting RSP value** (see trap.S `__from_kernel`);
/// historically it was `&rflags`, which made RFLAGS|RF (e.g. `0x13446`) look
/// like truncated `.text` and false-triggered soft-smash.
fn try_skip_null_execute_call(tf: &mut TrapFrame, fault_vaddr: usize) -> bool {
    // For same-CPL kernel #PF on `call`, CPU-saved RSP points at the return
    // address the CALL pushed before loading the bad RIP.
    let sp = tf.rsp as u64;
    if !crate::kaddr::is_kernel_stack_qword(sp) {
        return false;
    }
    // SAFETY: sp is the faulting RSP from the hardware iret frame (trap.S),
    // 8-aligned and in the kernel heap/stack range.
    let ret = unsafe { core::ptr::read_volatile(sp as *const u64) };

    // Null return slot: the CALL's return was overwritten. Scanning up the
    // stack for some other `.text` CALL return and `ret`'ing there is a
    // longjmp (capture: planted `ItimerSlot` TicketMutex::lock+0x98 from
    // +216, then #PF READ at lock+0x9f). Isolate without killing the
    // interrupted pid; do not skip.
    if ret == 0 {
        dump_null_execute_stack_once(tf, sp, ret);
        ::executor::note_heap_smash_suspected();
        use core::sync::atomic::{AtomicBool, Ordering};
        static LOGGED_NULL: AtomicBool = AtomicBool::new(false);
        if !LOGGED_NULL.swap(true, Ordering::SeqCst) {
            let (hard, soft) = ::executor::hard_guard_executor_counts();
            let event = crate::oops_log::next_event();
            crate::oops_log::report(format_args!(
                "\n[soft-smash #{}] null return slot [fault_rsp]={:#x} — \
                 hooks_registered={} hard_guard_executors={} soft_guard_executors={}\n",
                event,
                sp,
                ::executor::stack_guard_hooks_registered(),
                hard,
                soft,
            ));
            let attr = ::executor::attribute_fault_stack_ptrs(tf.rsp, tf.rbp);
            if let Some(h) = attr.rsp {
                crate::oops_log::report(format_args!(
                    "[soft-smash #{}] rsp={:#x} -> CPU{} exec={} region={}\n",
                    event,
                    tf.rsp,
                    h.cpu,
                    h.executor_id,
                    h.region.as_str(),
                ));
            }
        }
        return false;
    }

    // `[rsp]` is a kernel `.text` CALL return: skip the bad target and RET
    // there. Anything else — userspace, truncated `.text`, a heap pointer —
    // is a `ret` that already popped garbage. A distant stack scan used to
    // plant one of those and longjmp into `TicketMutex::lock` with smashed
    // registers; refuse and let isolation contain the fault.
    if !looks_like_kernel_text_ret(ret) {
        let shape = crate::kaddr::word_shape(ret);
        // The shapes that PROVE a smash rather than merely look wrong: a word
        // in the first 64 KiB, and a `.text` address missing its top half.
        // Nothing stores either in a code slot on purpose.
        let proves_smash = matches!(
            shape,
            crate::kaddr::WordShape::TruncatedText | crate::kaddr::WordShape::NearNull
        );
        // Is this word the clock? Three captures put a user-half word of the
        // right order of magnitude for a nanosecond uptime in this slot, which
        // is a guess until something measures it -- and the kernel holds the
        // one number that can. One clock read, once, on a path that is already
        // printing.
        //
        // The third capture is why this asks `clock_shape` and not
        // `plausible_uptime_ns`: its word sat 28 ms **above** the reading
        // printed beside it, so the reading test said "not a clock" about a
        // word that is a clock value computed as `now + interval`. That is a
        // deadline, and saying so names the timer and poll paths instead of
        // sending the reader back to a pointer hunt.
        let now_ns = crate::deadline::duration_to_ns(crate::timer::timer_now());
        let clock = crate::kaddr::clock_shape(ret, now_ns);
        // The gap goes in the report whatever the answer is: it is what makes
        // the claim checkable by hand from the two numbers printed.
        let (gap_ns, gap_dir) = if ret >= now_ns {
            (ret - now_ns, "ahead of")
        } else {
            (now_ns - ret, "behind")
        };
        // And if it is a deadline, is it one this kernel published? `timer_tick`
        // materialises the per-CPU deadline table on its own stack every tick
        // for the stray sweep, so a deadline-shaped word in a stack slot on the
        // timer path can be that array's residue rather than a smashed code
        // pointer. A hit names the CPU and closes the question; a miss leaves
        // the writer worth hunting, which is the whole difference.
        let residue_cpu = match clock {
            crate::kaddr::ClockShape::NotAClock => None,
            _ => crate::timer::deadline_cpu_matching(ret),
        };
        // Every shape gets the report, not only the two this used to know.
        // A capture came back with `[rsp0]=0x1cb0a4fb0e` -- a user-half word
        // in a kernel code slot -- and this path returned in silence, so the
        // one qword that names the writer class had no line at all. The
        // sticky flag stays with the shapes that prove a smash: latching on a
        // user-half word would stop every IRQ and timer dyn dispatch in the
        // system over a pointer that may simply have been mis-stored.
        if proves_smash {
            ::executor::note_heap_smash_suspected();
        }
        {
            use core::sync::atomic::{AtomicU32, Ordering};
            // One report per *shape*, not one per boot.
            //
            // A capture came back carrying a `[soft-smash]` group and a
            // `[null-exec]` group with different `fault_rsp` values, and they
            // read as one fault because each group fires once ever: the first
            // soft smash of the boot was still the only one on record minutes
            // later, so its `value=` got attributed to a later, different
            // fault. A bit per shape keeps the record bounded -- eight shapes,
            // so at most eight reports -- while letting a second fault of a
            // *different* shape say so, and the serial says which fault each
            // group belongs to.
            static LOGGED_SHAPES: AtomicU32 = AtomicU32::new(0);
            let bit = 1u32 << (shape as u32 & 31);
            if LOGGED_SHAPES.fetch_or(bit, Ordering::SeqCst) & bit == 0 {
                let event = crate::oops_log::next_event();
                let (hard, soft) = ::executor::hard_guard_executor_counts();
                crate::oops_log::report(format_args!(
                    "\n[soft-smash #{}] [fault_rsp]={:#x} value={:#x} is {} and is {} \
                     (uptime now {} ns; the word is {} ns {} it){} — \
                     hooks_registered={} \
                     hard_guard_executors={} soft_guard_executors={}\n",
                    event,
                    sp,
                    ret,
                    shape.as_str(),
                    clock.as_str(),
                    now_ns,
                    gap_ns,
                    gap_dir,
                    MatchedDeadline(residue_cpu),
                    ::executor::stack_guard_hooks_registered(),
                    hard,
                    soft,
                ));
                let attr = ::executor::attribute_fault_stack_ptrs(tf.rsp, tf.rbp);
                let report =
                    |label: &str, addr: usize, hit: Option<::executor::StackAttrHit>| match hit {
                        Some(h) => crate::oops_log::report(format_args!(
                            "[soft-smash #{}] {}={:#x} -> CPU{} exec={} task={} \
                             stack_base={:#x} region={}\n",
                            event,
                            label,
                            addr,
                            h.cpu,
                            h.executor_id,
                            h.task_id,
                            h.stack_base,
                            h.region.as_str(),
                        )),
                        None => crate::oops_log::report(format_args!(
                            "[soft-smash #{}] {}={:#x} -> OUTSIDE all executor stacks \
                             (walked {} CPUs, skipped {}, {} executors)\n",
                            event,
                            label,
                            addr,
                            attr.cpus_walked,
                            attr.cpus_skipped,
                            attr.executors_seen,
                        )),
                    };
                report("rsp", tf.rsp, attr.rsp);
                report("rbp", tf.rbp, attr.rbp);
            }
        }
        return false;
    }

    // Range-plausible is not enough — the value must be a return address some
    // CALL actually produced. The three-repair cascade symbolized in
    // `preceded_by_call`'s doc came through here: a RET popped garbage, the
    // "return" this read was the *next* stack slot (mid-instruction residue),
    // and resuming at it executed byte salad from inside a `je`. When the
    // check fails, the fault is a corrupted-stack RET, and there is no
    // instruction stream to resume — report it as what it is and let the
    // fall-through diagnostics + halt handle it.
    if !preceded_by_call(ret) {
        use core::sync::atomic::{AtomicBool, Ordering};
        ::executor::note_heap_smash_suspected();
        static LOGGED_RESIDUE: AtomicBool = AtomicBool::new(false);
        if !LOGGED_RESIDUE.swap(true, Ordering::SeqCst) {
            crate::oops_log::report(format_args!(
                "\n[null-exec] [fault_rsp]={:#x} ranges like .text but is NOT \
                 preceded by a CALL — a RET went through a corrupted stack slot \
                 (RSP desync / stack overwrite), not a bad fn-ptr call. \
                 Refusing to resume at residue (vaddr={:#x} rip={:#x}).\n",
                ret, fault_vaddr, tf.rip,
            ));
        }
        return false;
    }

    use core::sync::atomic::{AtomicUsize, Ordering};
    static REPORTS: AtomicUsize = AtomicUsize::new(0);
    let n = REPORTS.fetch_add(1, Ordering::Relaxed);
    if n < 64 {
        crate::oops_log::report(format_args!(
            "\n[KERNEL BUG] null-range EXECUTE #PF (vaddr={:#x} rip={:#x}); \
             skipping bad call -> ret={:#x} (in_timer_callback={}). \
             Interrupted userspace thread name is coincidental — NOT a \
             userspace-caused halt.\n",
            fault_vaddr,
            tf.rip,
            ret,
            crate::timer::in_timer_callback(),
        ));
    }
    if crate::timer::in_timer_callback() {
        crate::timer::note_timer_callback_skipped();
    }
    tf.rip = timer_cb_fault_recover as *const () as usize;
    true
}
/// Say what a kernel `#UD` actually is, before the panic prints a register dump
/// nobody can interpret.
///
/// rustc plants a bare `ud2` after every call to a `-> !` function as a safety
/// net that should be unreachable. Landing on one therefore does not mean the
/// CPU met a bad instruction — it means **a function that must never return
/// did**, which on this kernel is either a stale coroutine resume (a `ret` onto
/// the address a `call panic_fmt` left behind) or a corrupted return address.
/// That is a completely different bug from decoding garbage as code, and the
/// two were indistinguishable from the panic text:
///
///     CPU EXCEPTION on CPU0: Invalid Opcode (#UD) at RIP=0xffffff000001b62f
///
/// which turned out to be exactly that `ud2`, inside `handle_page_fault`, one
/// instruction past its `call core::panicking::panic_fmt`.
///
/// Reads only mapped kernel `.text` (the faulting RIP is by definition in it),
/// prints through the spin writer and allocates nothing.
fn report_ud_shape(rip: u64) {
    // Say each RIP once. A `#UD` at a corrupt pointer panics, and a panic whose
    // own reporting path faults comes straight back here with the same RIP: a
    // capture from hardware carries `[#UD] RIP 0xa0002` fifteen times, one per
    // turn of that loop, with the report those lines exist to explain scrolled
    // off the top. The loop itself is fixed where it starts, in the panic
    // handler, but a diagnostic that repeats verbatim is noise whatever drives
    // it, and the one case worth hearing twice -- a *different* RIP -- still is
    // heard. One slot, because the interesting value is the one that is
    // repeating right now.
    {
        use core::sync::atomic::{AtomicU64, Ordering};
        static LAST_RIP: AtomicU64 = AtomicU64::new(u64::MAX);
        if LAST_RIP.swap(rip, Ordering::Relaxed) == rip {
            return;
        }
    }
    // A RIP outside kernel .text is the loudest case of all and used to print
    // nothing: `#UD at RIP=0x21` means execution branched through a null or
    // scribbled function pointer and the CPU decoded whatever lives at address
    // 0x21 — the same corrupt-pointer family as the null-range #PFs, not an
    // instruction problem. Reading bytes there is not safe, so say it and stop.
    let (text_lo, text_hi) = crate::kaddr::kernel_text();
    if !(text_lo + 8..text_hi.saturating_sub(1)).contains(&rip) {
        crate::console::serial_write_fmt_spin(format_args!(
            "[#UD] RIP {:#x} is outside kernel .text — execution branched \
             through a corrupt function pointer and is decoding whatever is at \
             that address. Same family as the null-range #PFs, not a bad \
             instruction.\n",
            rip,
        ));
        return;
    }
    let byte = |a: u64| -> u8 {
        // SAFETY: within [rip - 8, rip + 2), inside mapped kernel .text.
        unsafe { core::ptr::read_volatile(a as *const u8) }
    };
    if byte(rip) != 0x0f || byte(rip + 1) != 0x0b {
        // Not a `ud2` at all: genuinely undecodable bytes, i.e. execution has
        // wandered off into data.
        crate::console::serial_write_fmt_spin(format_args!(
            "[#UD] {} is not a `ud2` ({:#04x} {:#04x}) — execution left .text \
             and is decoding data as code\n",
            crate::ksyms::Addr(rip),
            byte(rip),
            byte(rip + 1),
        ));
        return;
    }
    if !preceded_by_call(rip) {
        crate::console::serial_write_fmt_spin(format_args!(
            "[#UD] {} is a compiler `ud2` not preceded by a CALL — reached by a \
             jump or a corrupted branch, not by a returning callee\n",
            crate::ksyms::Addr(rip),
        ));
        return;
    }
    crate::console::serial_write_fmt_spin(format_args!(
        "[#UD] {} is the `ud2` rustc plants after a `-> !` call: the callee \
         RETURNED. Not a bad instruction — either a stale coroutine resume (a \
         `ret` onto the address that CALL pushed) or a corrupted return \
         address. The function named above is where it was supposed to diverge.\n",
        crate::ksyms::Addr(rip),
    ));
}

#[no_mangle]
pub extern "C" fn trap_handler(tf: &mut TrapFrame) {
    // [diag] NMI (vector 2) is used only as a "where are you stuck?" probe: it is
    // delivered even to a core spinning with interrupts disabled. Record the
    // interrupted RIP and return — do NOT fall through to the GernelFault panic.
    if tf.trap_num == 2 {
        // The frame pointer goes with the RIP: one frame cannot tell "slow
        // under the lock" from "wedged under the lock", and the deadlock
        // banner walks this chain to print the holder's callers. Only from
        // ring 0 -- a user `rbp` is not a chain this kernel walks.
        let rbp = if tf.cs & 3 == 0 { tf.rbp as u64 } else { 0 };
        crate::kstats::note_nmi_rip(tf.rip as u64, rbp);
        // If a peer escalated to NMI because this CPU was starving its TLB
        // shootdown (wedged IRQs-off or lost in a fault so no 0xf3 IPI landed),
        // service the queue now — the NMI reached us where a maskable IPI could
        // not. No-ops when nothing is pending, and skips a drain already in
        // flight, so it is safe on every NMI (it is also our only rip probe).
        crate::common::ipi::tlb_shootdown_ack_nmi();
        return;
    }

    trace!(
        "Interrupt: {:#x} @ CPU{}",
        tf.trap_num,
        super::cpu::cpu_id()
    );

    // [diag] A data watchpoint (DR0-DR3) reports as #DB. It is a *trap*: the
    // store has already retired, so once the hit is reported the interrupted
    // code resumes. Checked before the generic breakpoint panic below, which
    // would otherwise kill the machine on the very fault we armed to observe.
    //
    // Any other kernel-mode #DB is a stray (nothing in this kernel
    // single-steps it or arms a register the watchpoint module does not
    // know): a hypervisor that leaves the host's or another vCPU's DR0-DR3
    // in the CPU produces exactly that. It used to fall through to
    // `breakpoint()` below and panic the kernel on an exception that only
    // reports and never needs handling; now DR6 is cleared and it is noted.
    if tf.trap_num == 0x1 && tf.cs & 3 == 0 {
        if !crate::watchpoint::handle_debug_trap(tf.rip as u64, tf.rsp as u64, tf.rbp as u64) {
            crate::watchpoint::stray_debug_trap(tf.rip as u64);
        }
        return;
    }

    match TrapReason::from(tf.trap_num, tf.error_code) {
        TrapReason::HardwareBreakpoint | TrapReason::SoftwareBreakpoint => breakpoint(),
        TrapReason::PageFault(vaddr, flags) => {
            // [diag] Stash the faulting instruction pointer so the kernel-side
            // page-fault handler can name the exact code that faulted (the
            // handler only receives vaddr+flags, not the trap frame). Read
            // back in ZcoreKernelHandler::handle_page_fault before it panics.
            // Cheap: one relaxed store per fault, overwritten on the next.
            // Capture rbp/rsp too so the handler can walk the faulting call
            // chain (e.g. name the caller of a wild `memset`, tf.rip resolving
            // into compiler_builtins set_bytes).
            let _fault_scope = crate::kstats::note_fault_regs(
                tf.rip as u64,
                tf.rbp as u64,
                tf.rsp as u64,
                tf.cs as u64,
            );
            // ...and the rest of the register file. The kernel #PF report used
            // to know where the fault was and never with what: three captures
            // of a WRITE from `BTreeMap<usize, PageState>::insert` to a clock
            // reading named the victim and not one operand. The registers say
            // which one carried the bad address, and the others still point at
            // the objects the faulting call had in hand. In `kstats::GPR_NAMES`
            // order, which is also the trap frame's.
            crate::kstats::note_fault_gprs(&[
                tf.rax as u64,
                tf.rbx as u64,
                tf.rcx as u64,
                tf.rdx as u64,
                tf.rsi as u64,
                tf.rdi as u64,
                tf.rbp as u64,
                tf.rsp as u64,
                tf.r8 as u64,
                tf.r9 as u64,
                tf.r10 as u64,
                tf.r11 as u64,
                tf.r12 as u64,
                tf.r13 as u64,
                tf.r14 as u64,
                tf.r15 as u64,
            ]);
            crate::kstats::note_fault_rflags(tf.rflags as u64);
            // Containment: ring-0 EXECUTE #PF at a RIP that is not kernel
            // `.text` is a `call`/`ret` through garbage (null, userspace
            // `0x1045f0000`, truncated residue). Skip when a CALL return is
            // still on the stack — at `[rsp]` or within a short scan. User
            // EXECUTE faults (CS.RPL == 3) still go to the VMAR.
            if (tf.cs & 0b11) == 0
                && flags.contains(crate::MMUFlags::EXECUTE)
                && crate::kaddr::kernel_exec_is_corrupt_control_flow(tf.rip as u64)
                && try_skip_null_execute_call(tf, vaddr)
            {
                return;
            }
            // A fault inside a `uaccess` primitive: resolved through the user
            // VMAR and retried, or turned into an `EFAULT` return at its fixup
            // (see `common/uaccess.rs`). Never a kernel bug, never reported.
            if let Some(pc) = crate::uaccess::fixup_kernel_fault(tf.rip, vaddr, flags) {
                tf.rip = pc;
                return;
            }
            crate::KHANDLER.handle_page_fault(vaddr, flags)
        }
        TrapReason::Interrupt(vector) => {
            crate::irq_inflight::note_taken(vector, false, tf.rip as u64);
            // [diag] Attribute the scheduler tick to the context it interrupted:
            // ring 3 (CS low 2 bits == 3) means a user thread was running; ring 0
            // means kernel (idle hlt / syscall / kernel spin). Localises a pegged
            // core's busy time to user vs kernel for /proc/perf.
            if vector == X86_INT_APIC_TIMER {
                crate::kstats::note_tick_context(tf.cs & 0b11 == 0b11, tf.rip as u64);
                // Kernel CPU profile (`/proc/perf/ktop`): a tick that caught
                // ring 0 doing work, as opposed to halted in the idle loop.
                if tf.cs & 0b11 == 0b00 {
                    if crate::kstats::current_cpu_in_idle() {
                        crate::ktop::note_idle_tick();
                    } else if executor::current_cpu_halt_polling() {
                        crate::ktop::note_poll_tick();
                    } else {
                        crate::ktop::note_kernel_tick(tf.rip as u64, tf.rbp as u64);
                    }
                }
            }
            // Woke a halted idle executor: verify its resume path is still a
            // callable return chain BEFORE running any tick work on it (and
            // long before the doomed `ret` would execute). See the function's
            // doc for the crash shape this catches at the earliest possible
            // observation point.
            if tf.cs & 0b11 == 0b00 && crate::kstats::current_cpu_in_idle() {
                check_idle_seal(tf);
            }
            // Coroutine-stack tripwires on *every* IRQ, not only the APIC
            // timer: PS/2 / UART / xHCI nest on the same executor stack and
            // were the path to `rip=0` / `[rsp0]=0x13446` with
            // `in_timer_callback=false` after a silent overflow between ticks.
            // Soft canary is a no-op under hard_guard; proximity still fires.
            executor::check_current_executor_canary();
            if tf.cs & 0b11 == 0b00 {
                executor::check_current_executor_stack_proximity(tf.rsp);
            }
            crate::interrupt::handle_irq(vector);
            // Second seal check, AFTER the IRQ work. The entry check above
            // covers "overwritten while halted"; this one covers "overwritten
            // by this very interrupt's own work" — the tick machinery (net
            // poll, input poll, event listeners, timer callbacks) runs right
            // here on the parked executor's stack, below the sealed window. A
            // diff that appears only now was written by something this tick
            // executed, which narrows the writer to one interrupt's worth of
            // code instead of a whole halt.
            if tf.cs & 0b11 == 0b00 && crate::kstats::current_cpu_in_idle() {
                check_idle_seal(tf);
            }
            // Timer preemption is handled in the thread trap path (e.g.
            // `loader/src/linux.rs` calls `yield_now` on TIMER). Never call
            // `executor::handle_timeout()` here: it context-switches from IRQ
            // context and abandons the trap frame → triple fault (QEMU/VBox).
        }
        TrapReason::GernelFault(vec) => {
            // [mitigation] Recover the executor-stack return-address corruption
            // reproduced by `timeout -s TERM 1 sleep 5`. A `ret`/jump lands on a
            // saved kernel code pointer (0xffffff00_00xxxxxx) whose top byte was
            // overwritten (ff -> 01/0a/...): the target is non-canonical, raising
            // #GP with tf.rip = the mangled address. This handler runs on the
            // dedicated #GP IST stack (idt.rs vector 13), so it executes despite
            // the corrupt stack. Un-mangle the top byte and resume: the `ret`
            // then effectively lands where it was meant to, with the rest of the
            // (otherwise intact) stack. Signature is tight — the 0xffff00 middle
            // pattern of a real kernel pointer AND a low32 inside .text — so it
            // never fires on a genuine #GP or user address.
            if vec == 13 {
                let rip = tf.rip as u64;
                if let Some(fixed) =
                    crate::kaddr::unmangle_kernel_text(crate::kaddr::kernel_text(), rip)
                {
                    use core::sync::atomic::{AtomicUsize, Ordering};
                    static REPAIRS: AtomicUsize = AtomicUsize::new(0);
                    let n = REPAIRS.fetch_add(1, Ordering::Relaxed);
                    if n < 64 {
                        crate::console::serial_write_fmt_spin(format_args!(
                            "\n[#GP-repair #{}] mangled kernel RIP {:#x} -> {:#x}; resuming\n",
                            n, rip, fixed,
                        ));
                    }
                    tf.rip = fixed as usize;
                    return;
                }
            }
            // x86 CPU exception — translate the vector to a readable name so
            // the panic message is immediately actionable without a debugger.
            // The table lives in `context` because the panic handler needs the
            // same name for the summary it prints after the backtrace.
            let name = crate::context::x86_vector_name(vec);
            // Stash the faulting frame BEFORE panicking. A #DF (and #GP) runs
            // on its own IST stack, so by the time `oops` looks at the current
            // SP it can no longer tell which coroutine stack actually faulted.
            // This is what lets containment abandon that executor from the IST
            // stack instead of halting the machine.
            // [df-sp] A #DF raised inside `__from_user`'s register-push window
            // is recoverable even though the frame looks unusable.
            //
            // That window used to be where issue #1131 detonated: `__from_user`
            // sourced the hardware trap frame from `[TSS.RSP0]`, which is wrong
            // for the vectors `idt.rs` gives an IST stack to (#DF=8, #GP=13),
            // so a ring3 #GP read its frame off the IST stack, built an
            // unusable rsp, and the first push escalated to #DF. That is fixed
            // in trap.S; this path stays as the net under it, because a #DF
            // reported with a destroyed rsp is otherwise uncontainable.
            //
            // `fault_sp_abandonable` rejects the destroyed rsp, which is why
            // such a fault ended in "cannot isolate - halting". Inside this
            // window `rax` holds the ENTRY frame the CPU switched to. On an
            // ordinary RSP0 entry that is an address inside the faulting
            // thread's own kernel stack, so handing it to the isolation
            // machinery recovers the cpu like any other contained fault.
            //
            // Substituting it cannot retire the wrong executor. `fault_sp` is
            // never a lookup key: both `fault_sp_abandonable` and
            // `abandon_executor_for_sp` take `runtime.current_executor` for THIS
            // cpu and use the sp only as a `stack_contains` guard on it. An IST
            // entry therefore declines (no executor owns an IST stack) instead
            // of abandoning something it should not, and so does a stack that
            // was recycled to another executor. It fails safe in exactly the
            // cases that would make it dangerous.
            let mut fault_sp = tf.rsp;
            if vec == 8 {
                extern "C" {
                    fn __from_user_regs_push();
                    fn __from_user_regs_push_end();
                }
                let lo = __from_user_regs_push as *const () as usize;
                let hi = __from_user_regs_push_end as *const () as usize;
                // rsp below one page can only be a destroyed stack pointer: the
                // real one is always a kernel-half address.
                if (lo..hi).contains(&tf.rip) && tf.rsp < 0x1000 {
                    crate::console::serial_write_fmt_spin(format_args!(
                        "\n[df-sp] #DF inside __alltraps/__from_user with rsp={:#x}. Isolating on \
                         the entry frame {:#x} (rax) instead of the wrecked rsp. If this fires at \
                         all, __from_user built an unusable trapframe pointer again — see \
                         issue #1131.\n",
                        tf.rsp, tf.rax,
                    ));
                    fault_sp = tf.rax;
                }
            }
            let _fault_scope = crate::kstats::note_fault_regs(
                tf.rip as u64,
                tf.rbp as u64,
                fault_sp as u64,
                tf.cs as u64,
            );
            // The two lines after the frame are deliberately last *in the
            // message*: the header above scrolls off a 25-line console long
            // before anyone can photograph it, and the frame alone carries
            // neither a symbol for `rip` nor any reading of `error_code`.
            //
            // The message is not the end of the output, though — the panic
            // handler prints up to 32 backtrace lines after it, and the early
            // framebuffer console clears the screen instead of scrolling when
            // it fills, so a deep backtrace takes the message off the glass
            // with it. This arms the same summary for the handler to print
            // once more *after* the backtrace, where nothing follows it.
            crate::kstats::note_exception(vec, tf.error_code, tf.rip as u64);
            // Only for a #GP whose error code is zero: a non-zero one names the
            // descriptor the CPU refused, which `X86TrapErrorCode` reads out
            // below, and such a fault need not involve a memory address at all.
            // Running a pointer verdict over it would print a confident reading
            // of registers the fault never touched.
            //
            // A #GP(0) names no descriptor, so the trap frame above is the only
            // evidence there is -- and the register that may have stopped being
            // an address is the one thing in it worth a sentence. Reading
            // sixteen hex columns off a photograph is what this cost last time.
            // Candidates, not a verdict: see `X86NonCanonical`. Also names the
            // argument registers when the faulting RIP is inside a byte-moving
            // routine, so the next reader does not go looking for a bug in
            // compiler-builtins.
            //
            // Built before the `panic!` rather than inside it so it is on the
            // serial log even if formatting the (much longer) panic message is
            // what faults next.
            if vec == 13 && tf.error_code == 0 {
                let regs = [
                    ("rdi", tf.rdi as u64),
                    ("rsi", tf.rsi as u64),
                    ("rdx", tf.rdx as u64),
                    ("rax", tf.rax as u64),
                    ("rbx", tf.rbx as u64),
                    ("rcx", tf.rcx as u64),
                    ("r8", tf.r8 as u64),
                    ("r9", tf.r9 as u64),
                    ("r10", tf.r10 as u64),
                    ("r11", tf.r11 as u64),
                    ("r12", tf.r12 as u64),
                    ("r13", tf.r13 as u64),
                    ("r14", tf.r14 as u64),
                    ("r15", tf.r15 as u64),
                    ("rbp", tf.rbp as u64),
                    ("rsp", tf.rsp as u64),
                ];
                // Rendered whole before anything is written. Writing the
                // `Display` straight at the console took the UART's ticket
                // mutex once per `write!` inside it -- see `SpinBuf`, and the
                // stop screen that died with this very report one line in.
                // 2 KiB on the #GP handler's own 16 KiB IST stack.
                let mut buf = crate::context::SpinBuf::<2048>::new();
                let diag = crate::context::X86NonCanonical { regs: &regs };
                let _ = write!(buf, "\n{}", diag);
                if let Some((sym, _)) = crate::ksyms::lookup(tf.rip as u64) {
                    if let Some(operands) = crate::context::mem_routine_operands(sym) {
                        let _ = writeln!(
                            buf,
                            "[#GP] hint: rip is inside {}, where the pointers are \
                             usually the caller's rather than the routine's own \
                             ({}) -- look there before compiler-builtins",
                            sym, operands,
                        );
                    }
                }
                // One `write_str` per console: `Display for str` is a single
                // fragment, so this is one lock acquire each.
                crate::console::serial_write_fmt_spin(format_args!("{}", buf.as_str()));
                crate::console::graphic_console_write_fmt_spin(format_args!("{}", buf.as_str()));
            }
            panic!(
                "\nCPU EXCEPTION on CPU{}: {} (vec={:#x})\n\
                 error_code={:#x}\n{:#x?}\n\
                 {} at rip={}\n{}",
                super::cpu::cpu_id(),
                name,
                vec,
                tf.error_code,
                tf,
                name,
                crate::ksyms::Addr(tf.rip as u64),
                crate::context::X86TrapErrorCode {
                    vec,
                    error_code: tf.error_code,
                },
            );
        }
        TrapReason::UndefinedInstruction => {
            // Same family as the non-text EXECUTE #PF: ring 0 decoding
            // userspace/null as instructions. Skip if a CALL return is still
            // on the stack; otherwise the panic below is the record.
            if (tf.cs & 0b11) == 0
                && crate::kaddr::kernel_exec_is_corrupt_control_flow(tf.rip as u64)
                && try_skip_null_execute_call(tf, tf.rip)
            {
                return;
            }
            report_ud_shape(tf.rip as u64);
            // Symbol repeated after the frame, and armed for after the
            // backtrace, for the same reasons as the GernelFault arm above.
            crate::kstats::note_exception(6, tf.error_code, tf.rip as u64);
            panic!(
                "\nCPU EXCEPTION on CPU{}: Invalid Opcode (#UD) at RIP={}\n{:#x?}\n\
                 Invalid Opcode (#UD) at rip={}",
                super::cpu::cpu_id(),
                crate::ksyms::Addr(tf.rip as u64),
                tf,
                crate::ksyms::Addr(tf.rip as u64),
            )
        }
        TrapReason::UnalignedAccess => panic!(
            "\nCPU EXCEPTION on CPU{}: Alignment Check (#AC) at RIP={:#x}\n{:#x?}",
            super::cpu::cpu_id(),
            tf.rip,
            tf
        ),
        TrapReason::Syscall => panic!(
            "\nCPU EXCEPTION on CPU{}: Syscall trap in kernel context at RIP={:#x}\n{:#x?}",
            super::cpu::cpu_id(),
            tf.rip,
            tf
        ),
    }
}
