//! Hardware virtualization on aarch64: EL2.
//!
//! The kernel runs at EL1. When the loader was entered at EL2 it leaves a
//! stub there (`rayboot/src/arch/aarch64/entry.rs`) and says so in the boot
//! info; the kernel then points `VBAR_EL2` at its own vector table below
//! with `hvc #0` (x0 = 0, x1 = physical address), the way Linux takes EL2
//! over from `__hyp_stub_vectors` in nVHE mode. That must happen before the
//! loader's memory is reused: [`take_el2`] is called from the entry code,
//! before memory is set up.
//!
//! EL2 runs with its MMU and caches off. The world switch reads and writes
//! one [`Ctx`] by physical address (its own frame, cleaned and invalidated
//! from the cache around the `hvc`): the guest's registers and EL1 system
//! registers in, the host's out, and the other way at the exit. While the
//! guest runs, `VBAR_EL2` is a second vector table whose every entry from a
//! lower EL saves x0/x1 and goes to the exit path. A guest runs at EL1 under
//! a stage-2 table (`VTTBR_EL2`), with ID registers, PMU, debug and cache
//! maintenance by set/way trapped (`HCR_EL2`, `MDCR_EL2`); the vCPU in
//! `vcpu.rs` answers those.
//!
//! Secondary CPUs started through PSCI come up at EL2 again: the SMP
//! trampoline (`smp.rs`) sets their EL2 up the same way and drops to EL1.
//!
//! Firmware calls the kernel makes with `hvc` (PSCI: CPU_ON, SYSTEM_OFF)
//! are passed on to EL3 with `smc`, where PSCI lives once EL2 exists.

use core::sync::atomic::{AtomicBool, Ordering};

use crate::common::cmdline;
pub use crate::common::hwvirt::TestGuest;
use crate::common::stage2::{run_test_loop, GuestRunError, GuestTlb, Stage2Format, TestExit};
use crate::mem::{phys_to_virt, PhysFrame};
use crate::{MMUFlags, PhysAddr};

/// `x0` of the `hvc` that runs a guest (outside the PSCI ranges).
const HVC_RUN_GUEST: u64 = 0x4b56_4d00;

/// The EL1 and EL0 system registers a world switch swaps, in the order of
/// [`Ctx::sys`] and [`Ctx::host_sys`]. The guest's virtual timer is among
/// them: the host does not use it (its tick is the physical timer), so the
/// host's copy is simply "off".
pub const SYS_REGS: usize = 22;
pub mod sys {
    pub const SCTLR: usize = 0;
    pub const TTBR0: usize = 1;
    pub const TTBR1: usize = 2;
    pub const TCR: usize = 3;
    pub const MAIR: usize = 4;
    pub const AMAIR: usize = 5;
    pub const VBAR: usize = 6;
    pub const CONTEXTIDR: usize = 7;
    pub const CPACR: usize = 8;
    pub const ESR: usize = 9;
    pub const FAR: usize = 10;
    pub const AFSR0: usize = 11;
    pub const AFSR1: usize = 12;
    pub const PAR: usize = 13;
    pub const TPIDR_EL0: usize = 14;
    pub const TPIDRRO_EL0: usize = 15;
    pub const TPIDR_EL1: usize = 16;
    pub const CNTKCTL: usize = 17;
    pub const CSSELR: usize = 18;
    pub const CNTV_CTL: usize = 19;
    pub const CNTV_CVAL: usize = 20;
}

/// One guest CPU's state as the EL2 world switch reads and writes it, with
/// its MMU off: by physical address, so it lives in one frame of its own,
/// and the kernel cleans it to the point of coherency around each trip
/// ([`world_switch`]). The byte offsets are spelled out in the assembly
/// below and checked against this struct.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Ctx {
    /// Guest x0..x30.
    pub x: [u64; 31],
    pub sp_el0: u64,
    /// Guest PC (ELR_EL2) and PSTATE (SPSR_EL2).
    pub pc: u64,
    pub pstate: u64,
    pub sp_el1: u64,
    pub elr_el1: u64,
    pub spsr_el1: u64,
    _pad0: u64,
    /// Guest EL1/EL0 system registers, see [`sys`].
    pub sys: [u64; SYS_REGS],
    /// HCR_EL2, VTTBR_EL2, VTCR_EL2, CNTVOFF_EL2, VMPIDR_EL2, VPIDR_EL2 and
    /// the MDCR_EL2 trap bits for the trip.
    pub hcr: u64,
    pub vttbr: u64,
    pub vtcr: u64,
    pub cntvoff: u64,
    pub vmpidr: u64,
    pub vpidr: u64,
    pub mdcr: u64,
    /// Nonzero: flush the guest's TLB before going in.
    pub flush: u64,
    /// Why the guest stopped: 0 synchronous, 1 IRQ, 2 FIQ, 3 SError; and
    /// ESR_EL2, FAR_EL2, HPFAR_EL2 of a synchronous one.
    pub kind: u64,
    pub esr: u64,
    pub far: u64,
    pub hpfar: u64,
    /// The host's side, saved by the switch.
    host_x18: [u64; 13],
    host_elr2: u64,
    host_spsr2: u64,
    host_sp0: u64,
    host_sp1: u64,
    host_elr1: u64,
    host_spsr1: u64,
    host_hcr: u64,
    host_mdcr: u64,
    host_cnthctl: u64,
    host_vmpidr: u64,
    host_vpidr: u64,
    _pad1: u64,
    host_sys: [u64; SYS_REGS],
}

impl Ctx {
    pub const fn zeroed() -> Self {
        Ctx {
            x: [0; 31],
            sp_el0: 0,
            pc: 0,
            pstate: 0,
            sp_el1: 0,
            elr_el1: 0,
            spsr_el1: 0,
            _pad0: 0,
            sys: [0; SYS_REGS],
            hcr: 0,
            vttbr: 0,
            vtcr: 0,
            cntvoff: 0,
            vmpidr: 0,
            vpidr: 0,
            mdcr: 0,
            flush: 0,
            kind: 0,
            esr: 0,
            far: 0,
            hpfar: 0,
            host_x18: [0; 13],
            host_elr2: 0,
            host_spsr2: 0,
            host_sp0: 0,
            host_sp1: 0,
            host_elr1: 0,
            host_spsr1: 0,
            host_hcr: 0,
            host_mdcr: 0,
            host_cnthctl: 0,
            host_vmpidr: 0,
            host_vpidr: 0,
            _pad1: 0,
            host_sys: [0; SYS_REGS],
        }
    }
}

const _: () = {
    use core::mem::{offset_of, size_of};
    assert!(offset_of!(Ctx, sp_el0) == 248);
    assert!(offset_of!(Ctx, pc) == 256);
    assert!(offset_of!(Ctx, pstate) == 264);
    assert!(offset_of!(Ctx, sp_el1) == 272);
    assert!(offset_of!(Ctx, elr_el1) == 280);
    assert!(offset_of!(Ctx, spsr_el1) == 288);
    assert!(offset_of!(Ctx, sys) == 304);
    assert!(offset_of!(Ctx, hcr) == 480);
    assert!(offset_of!(Ctx, vttbr) == 488);
    assert!(offset_of!(Ctx, vtcr) == 496);
    assert!(offset_of!(Ctx, cntvoff) == 504);
    assert!(offset_of!(Ctx, vmpidr) == 512);
    assert!(offset_of!(Ctx, vpidr) == 520);
    assert!(offset_of!(Ctx, mdcr) == 528);
    assert!(offset_of!(Ctx, flush) == 536);
    assert!(offset_of!(Ctx, kind) == 544);
    assert!(offset_of!(Ctx, esr) == 552);
    assert!(offset_of!(Ctx, far) == 560);
    assert!(offset_of!(Ctx, hpfar) == 568);
    assert!(offset_of!(Ctx, host_x18) == 576);
    assert!(offset_of!(Ctx, host_elr2) == 680);
    assert!(offset_of!(Ctx, host_sp0) == 696);
    assert!(offset_of!(Ctx, host_elr1) == 712);
    assert!(offset_of!(Ctx, host_hcr) == 728);
    assert!(offset_of!(Ctx, host_cnthctl) == 744);
    assert!(offset_of!(Ctx, host_vpidr) == 760);
    assert!(offset_of!(Ctx, host_sys) == 776);
    assert!(size_of::<Ctx>() == 952);
    assert!(size_of::<Ctx>() <= 4096);
};

/// The guest's floating-point and SIMD registers. The kernel itself uses
/// them (it is built with NEON), so they are loaded right before the `hvc`
/// and saved right after it, in the same assembly block; EL2 never touches
/// them.
#[repr(C, align(16))]
#[derive(Debug, Clone, Copy, Default)]
pub struct FpState {
    pub v: [u128; 32],
    pub fpsr: u64,
    pub fpcr: u64,
}

// Save and load the system registers of [`sys`] at `\base + \off` (x2:
// scratch). `\off` must leave every slot within the 32 KiB reach of an
// unsigned-offset `str`.
core::arch::global_asm!(
    "
    .macro ECL_SAVE_SYS base, off
    mrs x2, sctlr_el1
    str x2, [\\base, #(\\off + 0)]
    mrs x2, ttbr0_el1
    str x2, [\\base, #(\\off + 8)]
    mrs x2, ttbr1_el1
    str x2, [\\base, #(\\off + 16)]
    mrs x2, tcr_el1
    str x2, [\\base, #(\\off + 24)]
    mrs x2, mair_el1
    str x2, [\\base, #(\\off + 32)]
    mrs x2, amair_el1
    str x2, [\\base, #(\\off + 40)]
    mrs x2, vbar_el1
    str x2, [\\base, #(\\off + 48)]
    mrs x2, contextidr_el1
    str x2, [\\base, #(\\off + 56)]
    mrs x2, cpacr_el1
    str x2, [\\base, #(\\off + 64)]
    mrs x2, esr_el1
    str x2, [\\base, #(\\off + 72)]
    mrs x2, far_el1
    str x2, [\\base, #(\\off + 80)]
    mrs x2, afsr0_el1
    str x2, [\\base, #(\\off + 88)]
    mrs x2, afsr1_el1
    str x2, [\\base, #(\\off + 96)]
    mrs x2, par_el1
    str x2, [\\base, #(\\off + 104)]
    mrs x2, tpidr_el0
    str x2, [\\base, #(\\off + 112)]
    mrs x2, tpidrro_el0
    str x2, [\\base, #(\\off + 120)]
    mrs x2, tpidr_el1
    str x2, [\\base, #(\\off + 128)]
    mrs x2, cntkctl_el1
    str x2, [\\base, #(\\off + 136)]
    mrs x2, csselr_el1
    str x2, [\\base, #(\\off + 144)]
    mrs x2, cntv_ctl_el0
    str x2, [\\base, #(\\off + 152)]
    mrs x2, cntv_cval_el0
    str x2, [\\base, #(\\off + 160)]
    .endm

    .macro ECL_LOAD_SYS base, off
    ldr x2, [\\base, #(\\off + 0)]
    msr sctlr_el1, x2
    ldr x2, [\\base, #(\\off + 8)]
    msr ttbr0_el1, x2
    ldr x2, [\\base, #(\\off + 16)]
    msr ttbr1_el1, x2
    ldr x2, [\\base, #(\\off + 24)]
    msr tcr_el1, x2
    ldr x2, [\\base, #(\\off + 32)]
    msr mair_el1, x2
    ldr x2, [\\base, #(\\off + 40)]
    msr amair_el1, x2
    ldr x2, [\\base, #(\\off + 48)]
    msr vbar_el1, x2
    ldr x2, [\\base, #(\\off + 56)]
    msr contextidr_el1, x2
    ldr x2, [\\base, #(\\off + 64)]
    msr cpacr_el1, x2
    ldr x2, [\\base, #(\\off + 72)]
    msr esr_el1, x2
    ldr x2, [\\base, #(\\off + 80)]
    msr far_el1, x2
    ldr x2, [\\base, #(\\off + 88)]
    msr afsr0_el1, x2
    ldr x2, [\\base, #(\\off + 96)]
    msr afsr1_el1, x2
    ldr x2, [\\base, #(\\off + 104)]
    msr par_el1, x2
    ldr x2, [\\base, #(\\off + 112)]
    msr tpidr_el0, x2
    ldr x2, [\\base, #(\\off + 120)]
    msr tpidrro_el0, x2
    ldr x2, [\\base, #(\\off + 128)]
    msr tpidr_el1, x2
    ldr x2, [\\base, #(\\off + 136)]
    msr cntkctl_el1, x2
    ldr x2, [\\base, #(\\off + 144)]
    msr csselr_el1, x2
    // CVAL before CTL: never enable a timer on the old compare value.
    ldr x2, [\\base, #(\\off + 160)]
    msr cntv_cval_el0, x2
    ldr x2, [\\base, #(\\off + 152)]
    msr cntv_ctl_el0, x2
    .endm

    .section .text.el2, \"ax\"
    .balign 2048
    .global eclipse_el2_vectors
eclipse_el2_vectors:
    // The host's table: only its `hvc` comes here (no interrupt is routed
    // to EL2 while the host runs).
    .rept 8
    b .
    .balign 128
    .endr
    b eclipse_el2_host_sync
    .balign 128
    .rept 7
    b .
    .balign 128
    .endr

eclipse_el2_host_sync:
    cbz x0, 1f                  // set the vectors again
    movz x17, #0x4d00
    movk x17, #0x4b56, lsl #16
    cmp x0, x17
    b.eq eclipse_el2_run
    .inst 0xd4000003            // smc #0: a firmware call, to EL3
    eret
1:  msr vbar_el2, x1
    isb
    eret

    // Run a guest: x1 = the physical address of its `Ctx`. Everything the
    // host had at EL1 is saved there, the guest's is loaded, and EL2's
    // vectors become the guest table below, which comes back through
    // `eclipse_el2_exit` with SP_EL2 = the `Ctx`.
eclipse_el2_run:
    add x2, x1, #576
    stp x18, x19, [x2, #0]
    stp x20, x21, [x2, #16]
    stp x22, x23, [x2, #32]
    stp x24, x25, [x2, #48]
    stp x26, x27, [x2, #64]
    stp x28, x29, [x2, #80]
    str x30, [x2, #96]
    mrs x3, elr_el2
    str x3, [x1, #680]
    mrs x3, spsr_el2
    str x3, [x1, #688]
    mrs x3, sp_el0
    str x3, [x1, #696]
    mrs x3, sp_el1
    str x3, [x1, #704]
    mrs x3, elr_el1
    str x3, [x1, #712]
    mrs x3, spsr_el1
    str x3, [x1, #720]
    mrs x3, hcr_el2
    str x3, [x1, #728]
    mrs x3, mdcr_el2
    str x3, [x1, #736]
    mrs x3, cnthctl_el2
    str x3, [x1, #744]
    mrs x3, vmpidr_el2
    str x3, [x1, #752]
    mrs x3, vpidr_el2
    str x3, [x1, #760]
    ECL_SAVE_SYS x1, 776

    // The guest's stage 2, timer offset, identity and traps.
    ldr x3, [x1, #496]
    msr vtcr_el2, x3
    ldr x3, [x1, #488]
    msr S3_4_C2_C1_0, x3        // vttbr_el2
    isb
    ldr x3, [x1, #536]
    cbz x3, 2f
    tlbi vmalls12e1
    dsb nsh
2:  ldr x3, [x1, #504]
    msr cntvoff_el2, x3
    ldr x3, [x1, #512]
    msr vmpidr_el2, x3
    ldr x3, [x1, #520]
    msr vpidr_el2, x3
    ldr x3, [x1, #736]
    and x3, x3, #0x1f           // the host's HPMN
    ldr x4, [x1, #528]
    orr x3, x3, x4
    msr mdcr_el2, x3
    // The guest reads the counter, and traps on the physical timer (the
    // host's tick): EL1PCTEN = 1, EL1PCEN = 0.
    mrs x3, cnthctl_el2
    bic x3, x3, #2
    orr x3, x3, #1
    msr cnthctl_el2, x3
    ECL_LOAD_SYS x1, 304
    ldr x3, [x1, #248]
    msr sp_el0, x3
    ldr x3, [x1, #272]
    msr sp_el1, x3
    ldr x3, [x1, #280]
    msr elr_el1, x3
    ldr x3, [x1, #288]
    msr spsr_el1, x3
    ldr x3, [x1, #256]
    msr elr_el2, x3
    ldr x3, [x1, #264]
    msr spsr_el2, x3
    ldr x3, [x1, #480]
    msr hcr_el2, x3
    adr x3, eclipse_el2_guest_vectors
    msr vbar_el2, x3
    mov sp, x1
    isb
    ldp x2, x3, [x1, #16]
    ldp x4, x5, [x1, #32]
    ldp x6, x7, [x1, #48]
    ldp x8, x9, [x1, #64]
    ldp x10, x11, [x1, #80]
    ldp x12, x13, [x1, #96]
    ldp x14, x15, [x1, #112]
    ldp x16, x17, [x1, #128]
    ldp x18, x19, [x1, #144]
    ldp x20, x21, [x1, #160]
    ldp x22, x23, [x1, #176]
    ldp x24, x25, [x1, #192]
    ldp x26, x27, [x1, #208]
    ldp x28, x29, [x1, #224]
    ldr x30, [x1, #240]
    ldp x0, x1, [x1, #0]
    eret

    .balign 2048
    .global eclipse_el2_guest_vectors
eclipse_el2_guest_vectors:
    // Current EL: a bug in the switch itself.
    .rept 8
    b .
    .balign 128
    .endr
    // Lower EL, AArch64: SP_EL2 is the guest's `Ctx`.
    stp x0, x1, [sp, #0]
    mov x0, #0
    b eclipse_el2_exit
    .balign 128
    stp x0, x1, [sp, #0]
    mov x0, #1
    b eclipse_el2_exit
    .balign 128
    stp x0, x1, [sp, #0]
    mov x0, #2
    b eclipse_el2_exit
    .balign 128
    stp x0, x1, [sp, #0]
    mov x0, #3
    b eclipse_el2_exit
    .balign 128
    // Lower EL, AArch32: not run.
    .rept 4
    b .
    .balign 128
    .endr

eclipse_el2_exit:
    mov x1, sp
    stp x2, x3, [x1, #16]
    stp x4, x5, [x1, #32]
    stp x6, x7, [x1, #48]
    stp x8, x9, [x1, #64]
    stp x10, x11, [x1, #80]
    stp x12, x13, [x1, #96]
    stp x14, x15, [x1, #112]
    stp x16, x17, [x1, #128]
    stp x18, x19, [x1, #144]
    stp x20, x21, [x1, #160]
    stp x22, x23, [x1, #176]
    stp x24, x25, [x1, #192]
    stp x26, x27, [x1, #208]
    stp x28, x29, [x1, #224]
    str x30, [x1, #240]
    str x0, [x1, #544]
    mrs x3, esr_el2
    str x3, [x1, #552]
    mrs x3, far_el2
    str x3, [x1, #560]
    mrs x3, S3_4_C6_C0_4        // hpfar_el2
    str x3, [x1, #568]
    mrs x3, elr_el2
    str x3, [x1, #256]
    mrs x3, spsr_el2
    str x3, [x1, #264]
    mrs x3, sp_el0
    str x3, [x1, #248]
    mrs x3, sp_el1
    str x3, [x1, #272]
    mrs x3, elr_el1
    str x3, [x1, #280]
    mrs x3, spsr_el1
    str x3, [x1, #288]
    ECL_SAVE_SYS x1, 304

    // The host's again.
    ldr x3, [x1, #728]
    msr hcr_el2, x3
    ldr x3, [x1, #736]
    msr mdcr_el2, x3
    ldr x3, [x1, #744]
    msr cnthctl_el2, x3
    ldr x3, [x1, #752]
    msr vmpidr_el2, x3
    ldr x3, [x1, #760]
    msr vpidr_el2, x3
    msr cntvoff_el2, xzr
    msr S3_4_C2_C1_0, xzr       // vttbr_el2
    ECL_LOAD_SYS x1, 776
    ldr x3, [x1, #696]
    msr sp_el0, x3
    ldr x3, [x1, #704]
    msr sp_el1, x3
    ldr x3, [x1, #712]
    msr elr_el1, x3
    ldr x3, [x1, #720]
    msr spsr_el1, x3
    ldr x3, [x1, #680]
    msr elr_el2, x3
    ldr x3, [x1, #688]
    msr spsr_el2, x3
    adr x3, eclipse_el2_vectors
    msr vbar_el2, x3
    add x2, x1, #576
    ldp x18, x19, [x2, #0]
    ldp x20, x21, [x2, #16]
    ldp x22, x23, [x2, #32]
    ldp x24, x25, [x2, #48]
    ldp x26, x27, [x2, #64]
    ldp x28, x29, [x2, #80]
    ldr x30, [x2, #96]
    isb
    eret
    .global eclipse_el2_vectors_end
eclipse_el2_vectors_end:
    .text
    "
);

extern "C" {
    fn eclipse_el2_vectors();
    fn eclipse_el2_vectors_end();
}

/// HCR_EL2 of a guest trip: VM, SWIO, PTW, FMO, IMO, AMO, FB, BSU inner
/// shareable, TWI, TWE, TID3, TSC, TIDCP, TACR, TSW, RW. The virtual IRQ and
/// FIQ lines (VI, VF) are added per trip.
pub const HCR_GUEST: u64 = (1 << 0)
    | (1 << 1)
    | (1 << 2)
    | (1 << 3)
    | (1 << 4)
    | (1 << 5)
    | (1 << 9)
    | (1 << 10)
    | (1 << 13)
    | (1 << 14)
    | (1 << 18)
    | (1 << 19)
    | (1 << 20)
    | (1 << 21)
    | (1 << 22)
    | (1 << 31);
pub const HCR_VF: u64 = 1 << 6;
pub const HCR_VI: u64 = 1 << 7;
/// MDCR_EL2 of a guest trip: the PMU (TPMCR, TPM) and the debug registers
/// (TDA, TDOSA, TDRA) trap; the kernel answers them as RAZ/WI.
pub const MDCR_GUEST: u64 = (1 << 5) | (1 << 6) | (1 << 9) | (1 << 10) | (1 << 11);

/// Clean and invalidate `[start, start + len)` to the point of coherency.
fn clean_inval(start: usize, len: usize) {
    let mut a = start & !63;
    while a < start + len {
        unsafe { core::arch::asm!("dc civac, {}", in(reg) a) };
        a += 64;
    }
    unsafe { core::arch::asm!("dsb sy") };
}

/// Run the guest of `ctx` (a frame of its own, at `ctx_pa`) once, with
/// interrupts off, its FP registers from and back into `fp`. Returns when
/// the guest traps or an interrupt arrives (`ctx.kind`).
///
/// # Safety
/// `ctx` must be filled for a guest (stage 2 in `vttbr`/`vtcr`, `hcr` with
/// VM set) and the kernel must own EL2 ([`available`]).
pub unsafe fn world_switch(ctx: *mut Ctx, ctx_pa: PhysAddr, fp: *mut FpState) {
    let len = core::mem::size_of::<Ctx>();
    clean_inval(ctx as usize, len);
    core::arch::asm!(
        "ldp q0, q1, [x20, #0]",
        "ldp q2, q3, [x20, #32]",
        "ldp q4, q5, [x20, #64]",
        "ldp q6, q7, [x20, #96]",
        "ldp q8, q9, [x20, #128]",
        "ldp q10, q11, [x20, #160]",
        "ldp q12, q13, [x20, #192]",
        "ldp q14, q15, [x20, #224]",
        "ldp q16, q17, [x20, #256]",
        "ldp q18, q19, [x20, #288]",
        "ldp q20, q21, [x20, #320]",
        "ldp q22, q23, [x20, #352]",
        "ldp q24, q25, [x20, #384]",
        "ldp q26, q27, [x20, #416]",
        "ldp q28, q29, [x20, #448]",
        "ldp q30, q31, [x20, #480]",
        // The host's FPCR/FPSR (rounding mode, trap enables) across the
        // trip: x21/x22 are among the registers the switch keeps.
        "mrs x21, fpsr",
        "mrs x22, fpcr",
        "ldr x2, [x20, #512]",
        "ldr x3, [x20, #520]",
        "msr fpsr, x2",
        "msr fpcr, x3",
        "hvc #0",
        "stp q0, q1, [x20, #0]",
        "stp q2, q3, [x20, #32]",
        "stp q4, q5, [x20, #64]",
        "stp q6, q7, [x20, #96]",
        "stp q8, q9, [x20, #128]",
        "stp q10, q11, [x20, #160]",
        "stp q12, q13, [x20, #192]",
        "stp q14, q15, [x20, #224]",
        "stp q16, q17, [x20, #256]",
        "stp q18, q19, [x20, #288]",
        "stp q20, q21, [x20, #320]",
        "stp q22, q23, [x20, #352]",
        "stp q24, q25, [x20, #384]",
        "stp q26, q27, [x20, #416]",
        "stp q28, q29, [x20, #448]",
        "stp q30, q31, [x20, #480]",
        "mrs x2, fpsr",
        "mrs x3, fpcr",
        "str x2, [x20, #512]",
        "str x3, [x20, #520]",
        "msr fpsr, x21",
        "msr fpcr, x22",
        in("x20") fp,
        out("x21") _,
        out("x22") _,
        inout("x0") HVC_RUN_GUEST => _,
        inout("x1") ctx_pa as u64 => _,
        out("v8") _, out("v9") _, out("v10") _, out("v11") _,
        out("v12") _, out("v13") _, out("v14") _, out("v15") _,
        clobber_abi("C"),
    );
    clean_inval(ctx as usize, len);
}

const _: () = {
    assert!(core::mem::offset_of!(FpState, fpsr) == 512);
    assert!(core::mem::offset_of!(FpState, fpcr) == 520);
};

static OWNED: AtomicBool = AtomicBool::new(false);
static OFF: spin::Once<bool> = spin::Once::new();

/// Clean `[start, end)` to the point of coherency: EL2 fetches and reads
/// with its caches off.
fn clean_to_poc(start: usize, end: usize) {
    let mut a = start & !63;
    while a < end {
        unsafe { core::arch::asm!("dc cvac, {}", in(reg) a) };
        a += 64;
    }
    unsafe { core::arch::asm!("dsb sy", "ic ialluis", "dsb ish", "isb") };
}

/// Take EL2 over from the loader's stub. `phys_to_virt_offset` is the
/// kernel's linear offset (`Aarch64BootInfo::offset`). Call once, on the
/// boot CPU, only when the boot info says the stub is there, and before
/// the loader's memory is reused.
pub fn take_el2(phys_to_virt_offset: usize) {
    let start = eclipse_el2_vectors as *const () as usize;
    let end = eclipse_el2_vectors_end as *const () as usize;
    clean_to_poc(start, end);
    let pa = (start - phys_to_virt_offset) as u64;
    let ret: u64;
    unsafe {
        core::arch::asm!(
            "hvc #0",
            inout("x0") 0u64 => ret,
            in("x1") pa,
            out("x17") _,
        );
    }
    OWNED.store(ret == 0, Ordering::Release);
}

/// Physical address of the kernel's EL2 vectors, for a secondary core that
/// comes up at EL2; `None` when the kernel does not own EL2.
pub fn el2_vectors_pa() -> Option<u64> {
    OWNED.load(Ordering::Acquire).then(|| {
        (eclipse_el2_vectors as *const () as usize - crate::KCONFIG.phys_to_virt_offset) as u64
    })
}

/// Print the one boot line.
pub(super) fn report(cmdline_str: &str) {
    let off = cmdline::is_off(cmdline_str, "kvm");
    OFF.call_once(|| off);
    if off {
        info!("[kvm] no hardware virtualization: kvm=off on the kernel command line");
    } else if OWNED.load(Ordering::Acquire) {
        info!("[kvm] EL2 available (stage-2 translation, nVHE)");
    } else {
        info!(
            "[kvm] no hardware virtualization: the kernel was not given EL2 \
             (firmware started the loader at EL1)"
        );
    }
}

/// Whether guests can run here.
pub fn available() -> bool {
    OWNED.load(Ordering::Acquire) && !OFF.get().copied().unwrap_or(false)
}

/// What the self-test saw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelftestResult {
    /// The guest ran `mov x0, #0x1234; hvc #1` and came back on the HVC
    /// with x0 = 0x1234.
    Passed,
    /// It came back another way (ESR_EL2, x0).
    WrongExit(u64, u64),
    /// No EL2 (or `kvm=off`).
    Unsupported,
    /// No memory for the guest's pages.
    NoMemory,
}

const GUEST_CODE: u64 = 0x1000;
/// `movz x0, #0x1234; hvc #1`.
const GUEST_INSNS: [u32; 2] = [0xd282_4680, 0xd400_0022];
/// ESR_EL2.EC of an HVC from AArch64.
pub const EC_HVC64: u64 = 0x16;

/// A guest context on the stage-2 table `root`, at `pc`, EL1h with its
/// MMU off and every exception masked.
fn test_ctx(root: u64, pc: u64) -> Ctx {
    let mut c = Ctx::zeroed();
    c.pc = pc;
    c.pstate = PSTATE_RESET;
    c.sys[sys::SCTLR] = SCTLR_RESET;
    c.hcr = HCR_GUEST;
    c.vtcr = vtcr();
    c.vttbr = (1u64 << 48) | root; // VMID 1
    c.mdcr = MDCR_GUEST;
    c.vpidr = midr();
    c.vmpidr = 1 << 31;
    c
}

/// EL1h, D A I F masked: where a vCPU starts.
pub const PSTATE_RESET: u64 = 0x3c5;
/// SCTLR_EL1 at reset: the RES1 bits, MMU and caches off.
pub const SCTLR_RESET: u64 = 0x30d0_0800;

/// MIDR_EL1 of this CPU (as the guest will see it through VPIDR_EL2).
pub fn midr() -> u64 {
    let v: u64;
    unsafe { core::arch::asm!("mrs {}, midr_el1", out(reg) v) };
    v
}

/// A frame holding one [`Ctx`] and the [`FpState`] after it.
pub(super) struct CtxFrame(PhysFrame);

impl CtxFrame {
    pub fn new(init: Ctx) -> Option<Self> {
        let f = PhysFrame::new_zero()?;
        let me = CtxFrame(f);
        unsafe { me.ctx().write(init) };
        Some(me)
    }
    pub fn ctx(&self) -> *mut Ctx {
        phys_to_virt(self.0.paddr()) as *mut Ctx
    }
    pub fn fp(&self) -> *mut FpState {
        (phys_to_virt(self.0.paddr()) + 1024) as *mut FpState
    }
    /// One trip into the guest, interrupts already off.
    pub unsafe fn enter(&self, flush: bool) {
        (*self.ctx()).flush = flush as u64;
        world_switch(self.ctx(), self.0.paddr(), self.fp());
    }
}

const _: () = assert!(core::mem::size_of::<Ctx>() <= 1024);
const _: () = assert!(1024 + core::mem::size_of::<FpState>() <= 4096);

/// Run the self-test guest on this CPU.
pub fn selftest() -> SelftestResult {
    if !available() {
        return SelftestResult::Unsupported;
    }
    let mut frames: [Option<PhysFrame>; 4] = Default::default();
    for f in frames.iter_mut() {
        match PhysFrame::new_zero() {
            Some(x) => *f = Some(x),
            None => return SelftestResult::NoMemory,
        }
    }
    let pa = |i: usize| frames[i].as_ref().unwrap().paddr() as u64;
    let (l1, l2, l3, code) = (pa(0), pa(1), pa(2), pa(3));
    unsafe {
        let put = |table: u64, index: usize, value: u64| {
            ((phys_to_virt(table as PhysAddr) + index * 8) as *mut u64).write_volatile(value)
        };
        const TABLE: u64 = 0b11;
        // Page: AF | SH inner | S2AP read-write | MemAttr normal write-back.
        const PAGE: u64 = 0b11 | (1 << 10) | (3 << 8) | (3 << 6) | (0xf << 2);
        put(l1, 0, l2 | TABLE);
        put(l2, 0, l3 | TABLE);
        put(l3, (GUEST_CODE >> 12) as usize, code | PAGE);
        let dst = phys_to_virt(code as PhysAddr) as *mut u32;
        for (i, insn) in GUEST_INSNS.iter().enumerate() {
            dst.add(i).write_volatile(*insn);
        }
        // The guest fetches with its MMU and caches off.
        let va = phys_to_virt(code as PhysAddr);
        clean_to_poc(va, va + 4096);
    }
    let Some(cf) = CtxFrame::new(test_ctx(l1, GUEST_CODE)) else {
        return SelftestResult::NoMemory;
    };
    let (x0, esr) = unsafe {
        let daif: u64;
        core::arch::asm!("mrs {}, daif", "msr daifset, #0xf", out(reg) daif);
        cf.enter(true);
        core::arch::asm!("msr daif, {}", in(reg) daif);
        let c = &*cf.ctx();
        (c.x[0], if c.kind == 0 { c.esr } else { u64::MAX })
    };
    drop(frames);
    if (esr >> 26) & 0x3f == EC_HVC64 && x0 == 0x1234 {
        SelftestResult::Passed
    } else {
        SelftestResult::WrongExit(esr, x0)
    }
}

/// `kvm.selftest` on the command line: run it on the boot CPU and print.
pub(super) fn selftest_at_boot(cmdline_str: &str) {
    if !cmdline::flag(cmdline_str, "kvm.selftest") {
        return;
    }
    match selftest() {
        SelftestResult::Passed => warn!("[kvm] selftest: guest ran and trapped back: PASS"),
        r => warn!("[kvm] selftest: FAIL {r:?}"),
    }
}

/// VTCR_EL2: RES1 bit 31, PS = the CPU's PA size (capped at 48 bits), SH0
/// inner, ORGN0/IRGN0 write-back, SL0 = 1 (start at level 1), T0SZ = 25
/// (39-bit guest physical space), 4 KiB granule: [`Stage2Format::ArmL1`].
pub fn vtcr() -> u64 {
    let parange: u64;
    unsafe { core::arch::asm!("mrs {}, id_aa64mmfr0_el1", out(reg) parange) };
    let ps = (parange & 0xf).min(5);
    (1u64 << 31) | (ps << 16) | (3 << 12) | (1 << 10) | (1 << 8) | (1 << 6) | 25
}

/// The second-stage format of this machine, or `None` without EL2 (or with
/// `kvm=off`).
pub fn stage2_format() -> Option<Stage2Format> {
    available().then_some(Stage2Format::ArmL1)
}

/// Make a frame just mapped into a guest safe to run with the guest's caches
/// off: clean the data to the point of coherency and drop any instruction
/// lines, as Linux's KVM does when it maps a page without FEAT_S2FWB.
pub fn sync_guest_page(paddr: PhysAddr, len: usize) {
    let va = phys_to_virt(paddr);
    clean_to_poc(va, va + len);
}

/// The memory test guest (`zircon_object::hypervisor::selftest`): EL1 code
/// at 0x1000, MMU off, that loads the word at 0x3000 into x0 and makes an
/// `hvc #1`.
pub const TEST_GUEST: TestGuest = TestGuest {
    // movz x0, #0x3000; ldr w0, [x0]; hvc #1
    code: &[
        0x00, 0x00, 0x86, 0xd2, 0x00, 0x00, 0x40, 0xb9, 0x22, 0x00, 0x00, 0xd4,
    ],
    code_gpa: GUEST_CODE as usize,
    data_gpa: 0x3000,
    aux: None,
};

/// ESR_EL2.EC: instruction and data aborts from a lower EL.
pub const EC_IABT_LOW: u64 = 0x20;
pub const EC_DABT_LOW: u64 = 0x24;

/// Run [`TEST_GUEST`] on the stage-2 table `root` until its `hvc`, and
/// return its x0. Every stage-2 fault goes to `on_fault`, as on x86.
pub fn run_test_guest(
    root: PhysAddr,
    tlb: &GuestTlb,
    on_fault: &mut dyn FnMut(usize, MMUFlags) -> bool,
) -> Result<u64, GuestRunError> {
    if !available() {
        return Err(GuestRunError::Unsupported);
    }
    let cf = CtxFrame::new(test_ctx(root as u64, GUEST_CODE)).ok_or(GuestRunError::Unsupported)?;
    run_test_loop(root, tlb, on_fault, |flush| {
        let c = unsafe {
            cf.enter(flush);
            &mut *cf.ctx()
        };
        if c.kind != 0 {
            return Ok(TestExit::Interrupt);
        }
        let (esr, hpfar, far, elr) = (c.esr, c.hpfar, c.far, c.pc);
        let gpa = (((hpfar >> 4) << 12) | (far & 0xfff)) as usize;
        Ok(match (esr >> 26) & 0x3f {
            EC_HVC64 => TestExit::Done(c.x[0]),
            EC_IABT_LOW => TestExit::Fault(gpa, MMUFlags::EXECUTE),
            EC_DABT_LOW if esr & (1 << 6) != 0 => {
                TestExit::Fault(gpa, MMUFlags::READ | MMUFlags::WRITE)
            }
            EC_DABT_LOW => TestExit::Fault(gpa, MMUFlags::READ),
            _ => TestExit::Other(esr, elr),
        })
    })
}
