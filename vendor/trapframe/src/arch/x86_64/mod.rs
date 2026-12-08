#[cfg(any(target_os = "linux", target_os = "macos"))]
mod fncall;
mod fpown;
#[cfg(any(target_os = "none", target_os = "uefi"))]
mod gdt;
#[cfg(any(target_os = "none", target_os = "uefi"))]
mod idt;
#[cfg(feature = "ioport_bitmap")]
#[cfg(any(target_os = "none", target_os = "uefi"))]
pub mod ioport;
#[cfg(any(target_os = "none", target_os = "uefi"))]
mod syscall;
#[cfg(any(target_os = "none", target_os = "uefi"))]
mod trap;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use fncall::{fault_fn_entry, syscall_fn_entry, FAULT_FRAME_WORDS};
#[cfg(any(target_os = "none", target_os = "uefi"))]
pub use gdt::{
    compat_tls_index, compat_tls_selector, enable_user_fsgsbase, load_compat_tls,
    logical_cpu_id_valid, read_cpu_local, read_logical_cpu_id, user_fsgsbase_enabled,
    write_cpu_local, write_logical_cpu_id, COMPAT_TLS_ENTRIES,
};
#[cfg(any(target_os = "none", target_os = "uefi"))]
pub use syscall::dbg_save_addr;
#[cfg(any(target_os = "none", target_os = "uefi"))]
pub use trap::TrapFrame;

/// Initialize interrupt handling on x86_64.
///
/// # Safety
///
/// This function will:
///
/// - Disable interrupt.
/// - Switch to a new [GDT], extend 7 more entries from the current one.
/// - Switch to a new [TSS], set `GSBASE` to its base address.
/// - Switch to a new [IDT], override the current one.
/// - Enable [`syscall`] instruction.
///     - set `EFER::SYSTEM_CALL_EXTENSIONS`
///
/// [GDT]: https://wiki.osdev.org/GDT
/// [IDT]: https://wiki.osdev.org/IDT
/// [TSS]: https://wiki.osdev.org/Task_State_Segment
/// [`syscall`]: https://www.felixcloutier.com/x86/syscall
///
/// Non-zero once this CPU has enabled XSAVE + AVX state (CR4.OSXSAVE + XCR0);
/// the value is the XCR0 feature mask (low dword) that [`UserContext::run`]
/// hands to XSAVE/XRSTOR. Zero means the CPU has no XSAVE/AVX and the plain
/// FXSAVE/FXRSTOR path is used. Every CPU runs `init_fpu`, so all agree.
#[cfg(any(target_os = "none", target_os = "uefi"))]
pub(crate) static XSAVE_MASK: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// Whether [`UserContext::run`] saves with XSAVEOPT instead of XSAVE: set
/// when the CPU has it (`CPUID.(EAX=0DH,ECX=1):EAX[0]`) and XSAVE is in use.
///
/// XSAVEOPT skips the components the program has not touched since the
/// XRSTOR that loaded them from this same buffer, and those in their initial
/// state; a syscall loop that never touches AVX no longer writes the whole
/// save area back on every return to the kernel. What it needs is that the
/// buffer and the registers agree when the thread goes out to user mode, so
/// that a component it does not write is one the buffer already has. `run`
/// goes out either right after an XRSTOR of the buffer or, when it skips
/// that, because the registers are known to be what the buffer holds (see
/// [`FpOwner`](fpown::FpOwner)), and there is nothing but user code between
/// there and the save. The buffer is only ever read back by XRSTOR (and
/// copied whole on fork), which honours XSTATE_BV, so the bytes left unwritten
/// for an initial-state component are never seen.
#[cfg(any(target_os = "none", target_os = "uefi"))]
pub(crate) static XSAVEOPT: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// Set by the kernel (before `init`) to force the FXSAVE path even on a CPU that
/// supports XSAVE + AVX. A boot-time escape hatch (e.g. `noavx` on the kernel
/// command line) for isolating AVX enablement while debugging.
#[cfg(any(target_os = "none", target_os = "uefi"))]
static AVX_DISABLED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Set by the kernel (before `init`) to disable AVX-512 while keeping AVX/AVX2 enabled.
/// A boot-time escape hatch (e.g. `noavx512` on the kernel command line).
#[cfg(any(target_os = "none", target_os = "uefi"))]
static AVX512_DISABLED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Force the plain FXSAVE path (disable XSAVE/AVX enablement in `init_fpu`).
/// Must be called before `init`/`init_ap` run on any CPU.
#[cfg(any(target_os = "none", target_os = "uefi"))]
pub fn set_avx_disabled(disabled: bool) {
    AVX_DISABLED.store(disabled, core::sync::atomic::Ordering::Relaxed);
}

/// Force disabling AVX-512 while keeping AVX/AVX2 enabled.
/// Must be called before `init`/`init_ap` run on any CPU.
#[cfg(any(target_os = "none", target_os = "uefi"))]
pub fn set_avx512_disabled(disabled: bool) {
    AVX512_DISABLED.store(disabled, core::sync::atomic::Ordering::Relaxed);
}

/// Whether this CPU enabled XSAVE + AVX for user space (256-bit vector width for
/// llvmpipe and other AVX code). False when the CPU lacks it or `set_avx_disabled`
/// forced the FXSAVE path.
#[cfg(any(target_os = "none", target_os = "uefi"))]
pub fn xsave_avx_enabled() -> bool {
    (XSAVE_MASK.load(core::sync::atomic::Ordering::Relaxed) & (1 << 2)) != 0
}

/// Whether this CPU enabled XSAVE + AVX-512 for user space (512-bit vector width for
/// Skylake-X/IceLake runners and other AVX-512 code). False when the CPU lacks it
/// or `set_avx512_disabled` forced AVX2-only.
#[cfg(any(target_os = "none", target_os = "uefi"))]
pub fn xsave_avx512_enabled() -> bool {
    const AVX512_MASK: u32 = (1 << 5) | (1 << 6) | (1 << 7);
    (XSAVE_MASK.load(core::sync::atomic::Ordering::Relaxed) & AVX512_MASK) == AVX512_MASK
}

/// Enable x87 + SSE (and AVX / AVX-512, when the CPU has it) on this CPU.
///
/// The BSP inherits a usable FPU state from the firmware; APs arrive from the
/// INIT/SIPI trampoline with CR0.TS set, so the first SSE instruction in Rust
/// kernel code raises #NM → unhandled trap in `trap_handler`.
///
/// AVX and AVX-512 need more: the CPU advertising them in CPUID is not enough
/// to USE them — the OS must set CR4.OSXSAVE, enable the AVX and AVX-512 bits in
/// XCR0 (XSETBV), and save/restore the YMM/ZMM registers across the user/kernel
/// boundary (see `run`).
#[cfg(any(target_os = "none", target_os = "uefi"))]
fn init_fpu() {
    use x86_64::registers::control::{Cr0, Cr0Flags, Cr4, Cr4Flags};

    unsafe {
        Cr4::update(|cr4| {
            cr4.insert(Cr4Flags::OSFXSR);
            cr4.insert(Cr4Flags::OSXMMEXCPT_ENABLE);
        });
        Cr0::update(|cr0| {
            cr0.remove(Cr0Flags::EMULATE_COPROCESSOR);
            cr0.remove(Cr0Flags::TASK_SWITCHED);
        });
        core::arch::asm!("fninit", options(nostack, preserves_flags));
        const MXCSR_DEFAULT: u32 = 0x1F80;
        let mxcsr = MXCSR_DEFAULT;
        core::arch::asm!(
            "ldmxcsr [{mxcsr}]",
            mxcsr = in(reg) &mxcsr,
            options(nostack, preserves_flags),
        );

        // Enable XSAVE + AVX (and AVX-512 when the CPU supports it) for user space.
        // Order matters: CR4.OSXSAVE must be set before XSETBV (XCr0::write), which
        // reads XCR0 first. Runs on the BSP and every AP, so every CPU ends up
        // with the same XCR0 and the same XSAVE_MASK.
        let leaf1 = core::arch::x86_64::__cpuid(1);
        let has_xsave = leaf1.ecx & (1 << 26) != 0;
        let has_avx = leaf1.ecx & (1 << 28) != 0;
        let disabled = AVX_DISABLED.load(core::sync::atomic::Ordering::Relaxed);
        if !disabled && has_xsave && has_avx {
            use x86_64::registers::xcontrol::{XCr0, XCr0Flags};
            Cr4::update(|cr4| cr4.insert(Cr4Flags::OSXSAVE));
            let mut flags = XCr0Flags::X87 | XCr0Flags::SSE | XCr0Flags::AVX;

            // Probe for AVX-512 support
            let leaf7 = core::arch::x86_64::__cpuid_count(7, 0);
            let has_avx512f = leaf7.ebx & (1 << 16) != 0;
            let leaf_d0 = core::arch::x86_64::__cpuid_count(0xd, 0);
            const AVX512_XCR0_BITS: u32 = (1 << 5) | (1 << 6) | (1 << 7);
            let has_xsave_avx512 = (leaf_d0.eax & AVX512_XCR0_BITS) == AVX512_XCR0_BITS;
            let avx512_disabled = AVX512_DISABLED.load(core::sync::atomic::Ordering::Relaxed);

            if !avx512_disabled && has_avx512f && has_xsave_avx512 {
                flags |= XCr0Flags::OPMASK | XCr0Flags::ZMM_HI256 | XCr0Flags::HI16_ZMM;
            }

            XCr0::write(flags);
            XSAVE_MASK.store(flags.bits() as u32, core::sync::atomic::Ordering::Relaxed);
            let leaf_d1 = core::arch::x86_64::__cpuid_count(0xd, 1);
            XSAVEOPT.store(leaf_d1.eax & 1 != 0, core::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// Set up the BSP's GDT/TSS, IDT and FPU state and install the trap handlers.
///
/// # Safety
/// Must run once, early, with interrupts disabled, before any trap can be
/// taken on this CPU; it replaces the descriptor tables the CPU is using.
#[cfg(any(target_os = "none", target_os = "uefi"))]
pub unsafe fn init() {
    x86_64::instructions::interrupts::disable();
    init_fpu();
    gdt::init();
    idt::init();
    syscall::init();
}

/// Per-AP counterpart of [`init`]: loads the shared IDT and this CPU's own
/// GDT/TSS.
///
/// # Safety
/// Same contract as [`init`], and only after `init` has run on the BSP so
/// the shared IDT exists.
#[cfg(any(target_os = "none", target_os = "uefi"))]
pub unsafe fn init_ap() {
    x86_64::instructions::interrupts::disable();
    init_fpu();
    gdt::init_ap();
    // Load the shared IDT on this AP.  Each CPU's IDTR is a private register;
    // without this call the AP's IDTR is at its reset-default (base = 0),
    // causing any interrupt or exception to immediately triple-fault.
    idt::init_ap();
    // Configure syscall MSRs (EFER::SCE, LSTAR, SFMASK) — all per-CPU.
    syscall::init();
}

/// The `RFLAGS` bits the CPU clears on every `syscall` (written to `SFMASK`).
///
/// `TF|IF|DF|IOPL|NT|AC`, the set Linux uses. Two of them are not comfort:
/// **`IF`** means the kernel entry stub runs with interrupts off until it has
/// swapped to the kernel stack -- an interrupt taken on the user stack with
/// the kernel `GS` half-swapped is not recoverable -- and **`DF`** means the
/// kernel's `rep movs`/`stos` (every `memcpy` in it) count upwards, whatever
/// direction the user program left the flag in. A `syscall` from a program
/// that set `DF` would otherwise run the kernel's string ops backwards.
///
/// Defined here rather than inside [`syscall::init`] so a test can read it:
/// nothing else in the build would notice a bit falling out of it.
pub const SYSCALL_RFLAGS_MASK: u64 = 0x4_7700;

/// User space context
#[derive(Debug, Default, Clone, Copy, Eq, PartialEq)]
#[repr(C)]
pub struct UserContext {
    pub general: GeneralRegs,
    pub trap_num: usize,
    pub error_code: usize,
    /// Non-zero when this context belongs to a 32-bit (i386) thread, which
    /// `syscall_return` has to send back to **compatibility mode** instead of
    /// 64-bit mode: `iretq` to a code selector whose descriptor has `L=0` and
    /// `D/B=1`, which is what `UCODE32` (see `gdt.rs`) is.
    ///
    /// It is the saved `CS` of Linux's `struct pt_regs`, reduced to the one bit
    /// this frame actually needs. `iretq` is the only way back for such a
    /// thread -- `sysretq` always returns to 64-bit mode -- so this flag also
    /// takes the `sysret` fast path out of play, whatever `trap_num` says.
    ///
    /// Read by `syscall.S` at `[rsp + 6*8]` once the sixteen general registers
    /// have been popped, which is this field's offset in the frame; the
    /// `OFFSET` assertion below is what keeps the two in step.
    pub compat32: usize,
    /// The selector a 32-bit thread has in `%gs`, which is where i386 keeps
    /// its thread pointer.
    ///
    /// It has to be restored on the way out, and the hardware will not do it:
    /// `iretq` reloads `CS` and `SS` and leaves `DS`, `ES`, `FS` and `GS`
    /// alone. In 64-bit mode nothing notices, because the segment a data
    /// access uses is ignored; a thread running in compatibility mode notices
    /// immediately, because `mov %gs:0x0, %eax` is how it reads its own TLS
    /// and the kernel's `%gs` is not its.
    ///
    /// Zero means "no thread area yet", and then the data selector is used:
    /// that is the state a thread starts in, before `set_thread_area`, and a
    /// `%gs` of zero in compatibility mode faults on the first TLS access
    /// rather than reading somebody else's.
    ///
    /// Read by `syscall.S` at `[rsp + 7*8]` from the slot of `rip`, the slot
    /// after [`compat32`](Self::compat32).
    pub compat_gs: usize,
    /// This thread's three 32-bit TLS descriptors, as `set_thread_area` built
    /// them, to be written into the running CPU's GDT on the way to user mode
    /// (`gdt::load_compat_tls`, Linux's `load_TLS`).
    ///
    /// They live with the thread and not with the CPU: the GDT slots are
    /// scratch space for whoever is running now, and a thread can be resumed
    /// on a CPU that last held another thread's. A descriptor of zero is a
    /// slot its owner never claimed.
    ///
    /// Not read by the assembly --- the kernel loads them before entering ---
    /// so this one carries no offset assertion.
    pub compat_tls: [u64; 3],
    /// This thread's x87/SSE/AVX registers, as they were at its last entry to
    /// the kernel: `run` saves them there on every way in, so what is here is
    /// always what the thread has.
    ///
    /// On the way out they are loaded back only when the CPU's registers hold
    /// something else -- another thread's, or this one's from before the area
    /// was written. The kernel itself is built without x87, SSE or AVX (see
    /// the check next to [`FpState`]), so a thread that comes in and goes back
    /// out with no other thread in between finds its registers as it left
    /// them. See [`FpOwner`](fpown::FpOwner).
    pub fpstate: FpState,
}

/// Extended-state save area for this thread (see `UserContext::fpstate`).
///
/// 2688 bytes, 64-byte aligned: XSAVE requires 64-byte alignment, and 2688
/// covers:
/// - Legacy x87/SSE region: 512 bytes (bytes 0..511)
/// - XSAVE header: 64 bytes (bytes 512..575)
/// - AVX YMM_Hi: 256 bytes (bytes 576..831)
/// - AVX-512 opmask: 64 bytes (bytes 1088..1151)
/// - AVX-512 ZMM_Hi256: 512 bytes (bytes 1152..1663)
/// - AVX-512 Hi16_ZMM: 1024 bytes (bytes 1664..2687)
/// Total = 2688 bytes (64-byte aligned).
///
/// CPUs with only AVX/AVX2 use bytes 0..832; CPUs without XSAVE use only the
/// legacy 512 bytes.
///
/// Behind the area goes the stamp of the save that filled it (see
/// [`FpOwner`](fpown::FpOwner)): it is copied with the area and dropped when
/// the area is written by hand, so it never says more than the bytes do.
#[derive(Clone, Copy)]
#[repr(C, align(64))]
pub struct FpState {
    area: [u8; 2688],
    /// Which save left `area` as it is, or [`fpown::NO_STAMP`] when no save
    /// did: a fresh thread's, or one somebody has written registers into.
    stamp: u64,
}

/// Two areas are the same when they hold the same registers, whichever save
/// put them there.
impl PartialEq for FpState {
    fn eq(&self, other: &Self) -> bool {
        self.area == other.area
    }
}
impl Eq for FpState {}

// `run` leaves a thread's registers in the CPU across its time in the kernel.
// That holds only while no kernel code touches them: with SSE on, the compiler
// is free to copy a structure through `xmm0` anywhere.
#[cfg(all(target_os = "none", target_feature = "sse"))]
compile_error!(
    "the kernel must be built without SSE (soft-float): UserContext::run keeps user \
     vector registers live while the kernel runs"
);

impl core::fmt::Debug for FpState {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("FpState(..)")
    }
}

impl FpState {
    /// The save area as the CPU laid it out: the 512-byte legacy FXSAVE
    /// region, the XSAVE header at 512 (`XSTATE_BV` first) and the extended
    /// components at their standard-format offsets (AVX `YMM_Hi128` at 576).
    ///
    /// For a debugger's `zx_thread_read_state`, which picks the x87 and SSE
    /// registers out of it. A component whose `XSTATE_BV` bit is clear is in
    /// its initial state and its bytes here may be stale: see
    /// [`xsave_components`].
    pub fn as_bytes(&self) -> &[u8; 2688] {
        &self.area
    }

    /// The save area, to write registers into before the next XRSTOR.
    ///
    /// A component written here is only loaded if its `XSTATE_BV` bit is set
    /// too, and `XRSTOR` faults (#GP) on a bit set for a component the CPU
    /// has not enabled in `XCR0`: set only bits of [`xsave_components`].
    ///
    /// The area stops being what any CPU's registers hold, so the thread's
    /// next way out loads it whatever ran in between.
    pub fn as_bytes_mut(&mut self) -> &mut [u8; 2688] {
        self.stamp = fpown::NO_STAMP;
        &mut self.area
    }
}

/// Something other than a user context's way out -- a virtual machine's
/// guest -- wrote this CPU's x87/SSE/AVX registers: the next way out to user
/// space on this CPU must load its area instead of trusting the registers.
///
/// # Safety
///
/// Call on the CPU whose registers were written, with interrupts off.
#[cfg(any(target_os = "none", target_os = "uefi"))]
pub unsafe fn fp_registers_clobbered() {
    let mut owner = gdt::fp_owner();
    owner.forget();
    gdt::set_fp_owner(owner);
}

/// The `XSAVE` components this kernel saves and restores in [`FpState`]:
/// the `XCR0` mask it hands to `XSAVE`/`XRSTOR`, or zero when it runs the
/// `FXSAVE` path, in which case the legacy region is always current and the
/// header is never written.
pub fn xsave_components() -> u32 {
    #[cfg(any(target_os = "none", target_os = "uefi"))]
    {
        XSAVE_MASK.load(core::sync::atomic::Ordering::Relaxed)
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        fncall::hosted_xsave_mask()
    }
}

impl Default for FpState {
    fn default() -> Self {
        let mut s = [0u8; 2688];
        // Legacy area (read by FXRSTOR, and the legacy half of the XSAVE area):
        // FCW = 0x037F (default x87 control word).
        s[0] = 0x7F;
        s[1] = 0x03;
        // MXCSR = 0x1F80 (default; all SSE exceptions masked) at offset 24.
        s[24] = 0x80;
        s[25] = 0x1F;
        // The XSAVE header (bytes 512..576) stays zero: XSTATE_BV = 0 (every
        // component in its init state) and XCOMP_BV = 0 (standard, non-compacted
        // format). A fresh thread's first XRSTOR then loads init x87/SSE/AVX/AVX-512.
        FpState {
            area: s,
            stamp: fpown::NO_STAMP,
        }
    }
}

/// General registers
#[derive(Debug, Default, Clone, Copy, Eq, PartialEq)]
#[repr(C)]
pub struct GeneralRegs {
    pub rax: usize,
    pub rbx: usize,
    pub rcx: usize,
    pub rdx: usize,
    pub rsi: usize,
    pub rdi: usize,
    pub rbp: usize,
    pub rsp: usize,
    pub r8: usize,
    pub r9: usize,
    pub r10: usize,
    pub r11: usize,
    pub r12: usize,
    pub r13: usize,
    pub r14: usize,
    pub r15: usize,
    pub rip: usize,
    pub rflags: usize,
    pub fsbase: usize,
    pub gsbase: usize,
}

/// `syscall.S` and `trap.S` address this frame by hand: `add rsp, 22*8` is
/// "one past `error_code`", the pushes below it land on `trap_num` and
/// `error_code`, and the `iret` path reads [`UserContext::compat32`] at
/// `[rsp + 6*8]` from the slot of `rip`. All three are the same three numbers,
/// and nothing in the build would notice a field falling in between them.
const _: () = {
    assert!(core::mem::size_of::<GeneralRegs>() == 20 * 8);
    assert!(core::mem::offset_of!(UserContext, trap_num) == 20 * 8);
    assert!(core::mem::offset_of!(UserContext, error_code) == 21 * 8);
    assert!(core::mem::offset_of!(UserContext, compat32) == 22 * 8);
    assert!(core::mem::offset_of!(UserContext, compat_gs) == 23 * 8);
};

impl UserContext {
    /// Get number of syscall
    pub fn get_syscall_num(&self) -> usize {
        self.general.rax
    }

    /// Get return value of syscall
    pub fn get_syscall_ret(&self) -> usize {
        self.general.rax
    }

    /// Set return value of syscall
    pub fn set_syscall_ret(&mut self, ret: usize) {
        self.general.rax = ret;
    }

    /// Get syscall args
    pub fn get_syscall_args(&self) -> [usize; 6] {
        [
            self.general.rdi,
            self.general.rsi,
            self.general.rdx,
            self.general.r10,
            self.general.r8,
            self.general.r9,
        ]
    }

    /// Set instruction pointer
    pub fn set_ip(&mut self, ip: usize) {
        self.general.rip = ip;
    }

    /// Set stack pointer
    pub fn set_sp(&mut self, sp: usize) {
        self.general.rsp = sp;
    }

    /// Get stack pointer
    pub fn get_sp(&self) -> usize {
        self.general.rsp
    }

    /// Set tls pointer
    pub fn set_tls(&mut self, tls: usize) {
        self.general.fsbase = tls;
    }
}

#[cfg(test)]
mod layout_tests {
    //! The contract between these structs and the assembly that fills them.
    //!
    //! `syscall.S` and `trap.S` build a [`UserContext`] on the stack by pushing
    //! registers in a fixed order and then addressing the result by hardcoded
    //! slot numbers -- `[rsp + 18*8]` for `fsbase`, `add rsp, 22*8` to step
    //! over the whole frame, `gs:4` and `gs:12` for the kernel and scratch
    //! stack pointers in the TSS. Nothing in the build checks any of it: add a
    //! field to `GeneralRegs`, reorder two, or take a dependency bump that
    //! moves a field in the `x86_64` crate's TSS, and the assembly keeps
    //! compiling and starts writing the wrong register on every syscall.
    //!
    //! These tests are that check. They are cheap and they are the only thing
    //! standing between the two halves.

    use super::*;
    use core::mem::{align_of, offset_of, size_of};

    /// Every `GeneralRegs` field, in the order the entry stubs push them, with
    /// the slot number the assembly uses to reach it.
    const SLOTS: [(&str, usize, usize); 20] = [
        ("rax", offset_of!(GeneralRegs, rax), 0),
        ("rbx", offset_of!(GeneralRegs, rbx), 1),
        ("rcx", offset_of!(GeneralRegs, rcx), 2),
        ("rdx", offset_of!(GeneralRegs, rdx), 3),
        ("rsi", offset_of!(GeneralRegs, rsi), 4),
        ("rdi", offset_of!(GeneralRegs, rdi), 5),
        ("rbp", offset_of!(GeneralRegs, rbp), 6),
        ("rsp", offset_of!(GeneralRegs, rsp), 7),
        ("r8", offset_of!(GeneralRegs, r8), 8),
        ("r9", offset_of!(GeneralRegs, r9), 9),
        ("r10", offset_of!(GeneralRegs, r10), 10),
        ("r11", offset_of!(GeneralRegs, r11), 11),
        ("r12", offset_of!(GeneralRegs, r12), 12),
        ("r13", offset_of!(GeneralRegs, r13), 13),
        ("r14", offset_of!(GeneralRegs, r14), 14),
        ("r15", offset_of!(GeneralRegs, r15), 15),
        ("rip", offset_of!(GeneralRegs, rip), 16),
        ("rflags", offset_of!(GeneralRegs, rflags), 17),
        ("fsbase", offset_of!(GeneralRegs, fsbase), 18),
        ("gsbase", offset_of!(GeneralRegs, gsbase), 19),
    ];

    #[test]
    fn every_general_register_sits_in_the_slot_the_assembly_reaches_for() {
        for (name, offset, slot) in SLOTS {
            assert_eq!(
                offset,
                slot * 8,
                "{} esta en el byte {} y el ensamblador lo lee en el {}",
                name,
                offset,
                slot * 8
            );
        }
        // The two the stubs name outright: `mov [rsp + 18*8], eax` writes the
        // low half of `FSBASE` and `[rsp + 19*8]` the low half of `KERNEL_GS`.
        assert_eq!(offset_of!(GeneralRegs, fsbase), 18 * 8);
        assert_eq!(offset_of!(GeneralRegs, gsbase), 19 * 8);
        assert_eq!(
            size_of::<GeneralRegs>(),
            SLOTS.len() * 8,
            "hay un hueco o un campo de mas: el marco ya no son {} slots",
            SLOTS.len()
        );
    }

    #[test]
    fn the_trap_frame_is_the_twenty_two_slots_the_stubs_step_over() {
        // Both stubs do `add rsp, 22*8` to get from the bottom of the frame to
        // its top, and push `error_code` then `trap_num` on top of the general
        // registers. A frame of any other size leaves `rsp` inside it.
        assert_eq!(offset_of!(UserContext, general), 0);
        assert_eq!(offset_of!(UserContext, trap_num), 20 * 8);
        assert_eq!(offset_of!(UserContext, error_code), 21 * 8);
        assert_eq!(
            offset_of!(UserContext, error_code) + 8,
            22 * 8,
            "el `add rsp, 22*8` de syscall.S y trap.S ya no salta el marco entero"
        );
        // Y lo que hay DESPUES del marco: los dos campos del compat de 32
        // bits, en las ranuras que `syscall.S` lee con un desplazamiento
        // escrito a mano. Las entradas no los pisan --- ponen `rsp` en la
        // ranura 22 y empujan hacia ABAJO --- asi que sobreviven al viaje, y
        // es justo eso lo que les permite llevar estado del hilo.
        assert_eq!(offset_of!(UserContext, compat32), 22 * 8);
        assert_eq!(
            offset_of!(UserContext, compat_gs),
            23 * 8,
            "el `[rsp + 7*8]` del camino del iret ya no lee compat_gs"
        );
    }

    #[test]
    fn the_stack_pointers_are_where_gs_4_and_gs_12_point() {
        // `swapgs` puts this CPU's TSS at `gs`, and the entry stub does
        // `mov gs:12, rsp` (stash the user stack in the unused ring-1 slot)
        // and `mov rsp, gs:4` (load the ring-0 stack). Both are offsets into
        // the `x86_64` crate's TSS, which is a dependency we do not own.
        use x86_64::structures::tss::TaskStateSegment;
        assert_eq!(
            offset_of!(TaskStateSegment, privilege_stack_table),
            4,
            "gs:4 ya no es el puntero de pila de anillo 0"
        );
        // `privilege_stack_table[1]`, the ring-1 slot the stub borrows.
        assert_eq!(
            offset_of!(TaskStateSegment, privilege_stack_table) + 8,
            12,
            "gs:12 ya no es el hueco donde se guarda la pila de usuario"
        );
        assert_eq!(
            size_of::<TaskStateSegment>(),
            104,
            "un TSS de 64 bits son 104 bytes, y `iomap_base` se calcula con eso"
        );
    }

    #[test]
    fn the_extended_state_area_is_where_xsave_may_write_it() {
        // `UserContext::run` issues `xsave`/`xrstor` straight at `self.fpstate`.
        // Both fault with #GP on an address that is not 64-byte aligned, so
        // this is not a preference: it is the instruction's precondition, and
        // the alignment has to survive `UserContext` being moved or boxed.
        assert_eq!(align_of::<FpState>(), 64);
        assert_eq!(align_of::<UserContext>(), 64);
        assert_eq!(
            offset_of!(FpState, area),
            0,
            "the instructions are given the address of the whole FpState"
        );
        assert_eq!(
            offset_of!(UserContext, fpstate) % 64,
            0,
            "xsave sobre este contexto lanza #GP"
        );
        // Legacy x87/SSE region (512) + XSAVE header (64) + YMM_Hi (256)
        // + AVX-512 (opmask 64 + ZMM_Hi256 512 + Hi16_ZMM 1024) = 2688 bytes.
        assert!(
            size_of::<FpState>() >= 2688,
            "el area no cubre AVX-512 y XSAVE escribe fuera"
        );
    }

    #[test]
    fn a_fresh_context_starts_with_the_control_words_the_cpu_demands() {
        let fresh = UserContext::default();
        let area = fresh.fpstate.as_bytes();
        // FXRSTOR and XRSTOR load these straight into the CPU. A zeroed FCW
        // unmasks every x87 exception and a zeroed MXCSR unmasks every SSE
        // one, so the first user floating-point instruction traps.
        assert_eq!(
            u16::from_le_bytes([area[0], area[1]]),
            0x037F,
            "el FCW de un hilo nuevo no es el que deja `fninit`"
        );
        assert_eq!(
            u16::from_le_bytes([area[24], area[25]]),
            0x1F80,
            "el MXCSR de un hilo nuevo desenmascara excepciones de SSE"
        );
        // The XSAVE header: XSTATE_BV = 0 (every component in its init state)
        // and XCOMP_BV = 0 (standard layout). Bit 63 of XCOMP_BV would ask for
        // the compacted format, which is not what `run` writes.
        assert!(
            area[512..576].iter().all(|&b| b == 0),
            "la cabecera XSAVE de un hilo nuevo no esta en blanco"
        );
    }

    #[test]
    fn the_syscall_mask_clears_the_two_flags_the_kernel_cannot_run_with() {
        const TF: u64 = 1 << 8;
        const IF: u64 = 1 << 9;
        const DF: u64 = 1 << 10;
        const IOPL: u64 = 3 << 12;
        const NT: u64 = 1 << 14;
        const AC: u64 = 1 << 18;
        assert_eq!(
            SYSCALL_RFLAGS_MASK & IF,
            IF,
            "el stub de entrada corre con interrupciones puestas"
        );
        assert_eq!(
            SYSCALL_RFLAGS_MASK & DF,
            DF,
            "un programa que deje DF puesto hace que el kernel copie hacia atras"
        );
        assert_eq!(SYSCALL_RFLAGS_MASK, TF | IF | DF | IOPL | NT | AC);
    }

    #[test]
    fn a_syscalls_arguments_come_out_of_the_registers_the_abi_names() {
        // The fourth one is `r10`, not `rcx`: `syscall` puts the return
        // address in `rcx` before the kernel ever sees the frame.
        let mut cx = UserContext::default();
        cx.general.rdi = 1;
        cx.general.rsi = 2;
        cx.general.rdx = 3;
        cx.general.r10 = 4;
        cx.general.r8 = 5;
        cx.general.r9 = 6;
        cx.general.rcx = 0xdead_beef;
        assert_eq!(cx.get_syscall_args(), [1, 2, 3, 4, 5, 6]);
        cx.general.rax = 42;
        assert_eq!(cx.get_syscall_num(), 42);
        cx.set_syscall_ret(7);
        assert_eq!(cx.get_syscall_ret(), 7);
        assert_eq!(cx.general.rax, 7, "el valor de retorno no vuelve en rax");
    }
}
