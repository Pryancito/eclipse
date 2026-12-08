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
//! EL2 runs with its MMU and caches off and its code touches no memory: the
//! world switch keeps everything it saves in registers x9..x13, which the
//! caller gives up for the call. A guest runs at EL1 with its MMU off under
//! a stage-2 table (`VTTBR_EL2`); its `hvc` comes back here.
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

core::arch::global_asm!(
    "
    .section .text.el2, \"ax\"
    .balign 2048
    .global eclipse_el2_vectors
eclipse_el2_vectors:
    .rept 8
    b .
    .balign 128
    .endr
    // Lower EL, AArch64, synchronous: an hvc from the kernel or a guest, or
    // a guest's stage-2 fault.
    b eclipse_el2_sync
    .balign 128
    // Lower EL, AArch64, IRQ and FIQ: only while a guest runs
    // (HCR_EL2.IMO/FMO are set for the trip): the host's interrupt ends it.
    b eclipse_el2_irq
    .balign 128
    b eclipse_el2_irq
    .balign 128
    .rept 5
    b .
    .balign 128
    .endr

eclipse_el2_sync:
    mrs x17, hcr_el2
    tbnz x17, #0, 3f            // HCR_EL2.VM set: the guest came back
    cbz x0, 1f                  // set vectors again
    movz x17, #0x4d00
    movk x17, #0x4b56, lsl #16
    cmp x0, x17
    b.eq 2f
    .inst 0xd4000003            // smc #0: a firmware call, to EL3
    eret
1:  msr vbar_el2, x1
    isb
    eret

    // Run a guest: x1 = VTTBR_EL2, x2 = guest PC, x3 = VTCR_EL2,
    // x4 = guest x0, x5 = flush the guest's TLB first when nonzero.
    // Saved: x9 SCTLR_EL1, x10 ELR_EL2, x11 SPSR_EL2, x13 HCR_EL2.
2:  mrs x13, hcr_el2
    mrs x9, sctlr_el1
    mrs x10, elr_el2
    mrs x11, spsr_el2
    msr vtcr_el2, x3
    msr S3_4_C2_C1_0, x1        // vttbr_el2
    isb
    cbz x5, 4f
    tlbi vmalls12e1is
    dsb ish
4:  movz x12, #0x0800           // SCTLR_EL1 RES1 bits: MMU, caches off
    movk x12, #0x30d0, lsl #16
    msr sctlr_el1, x12
    movz x12, #0x19             // HCR_EL2: VM | FMO | IMO | RW
    movk x12, #0x8000, lsl #16
    msr hcr_el2, x12
    msr elr_el2, x2
    mov x12, #0x3c5             // EL1h, D A I F masked
    msr spsr_el2, x12
    mov x0, x4
    isb
    eret

    // Back from the guest: x0 is the guest's, x1 = ESR_EL2 (all ones: an
    // interrupt), x2 = HPFAR_EL2, x3 = the guest's PC, x4 = FAR_EL2.
eclipse_el2_irq:
    mov x1, #-1
    b 5f
3:  mrs x1, esr_el2
5:  mrs x2, S3_4_C6_C0_4        // hpfar_el2
    mrs x3, elr_el2
    mrs x4, far_el2
    msr hcr_el2, x13
    msr sctlr_el1, x9
    msr elr_el2, x10
    msr spsr_el2, x11
    msr S3_4_C2_C1_0, xzr       // vttbr_el2
    isb
    eret
    .global eclipse_el2_vectors_end
eclipse_el2_vectors_end:
    "
);

extern "C" {
    fn eclipse_el2_vectors();
    fn eclipse_el2_vectors_end();
}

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
    unsafe { core::arch::asm!("dsb sy", "ic iallu", "dsb sy", "isb") };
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
const EC_HVC64: u64 = 0x16;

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
    let vtcr = vtcr();
    let vttbr = (1u64 << 48) | l1; // VMID 1
    let (x0, esr): (u64, u64);
    unsafe {
        let daif: u64;
        core::arch::asm!("mrs {}, daif", "msr daifset, #0xf", out(reg) daif);
        core::arch::asm!(
            "hvc #0",
            inout("x0") HVC_RUN_GUEST => x0,
            inout("x1") vttbr => esr,
            inout("x2") GUEST_CODE => _,
            inout("x3") vtcr => _,
            inout("x4") 0u64 => _,
            in("x5") 1u64,
            out("x9") _, out("x10") _, out("x11") _, out("x12") _, out("x13") _,
            out("x17") _,
        );
        core::arch::asm!("msr daif, {}", in(reg) daif);
    }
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
fn vtcr() -> u64 {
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
const EC_IABT_LOW: u64 = 0x20;
const EC_DABT_LOW: u64 = 0x24;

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
    let vtcr = vtcr();
    let vttbr = (1u64 << 48) | root as u64; // VMID 1
    let mut pc = GUEST_CODE;
    let mut x0 = 0u64;
    run_test_loop(root, tlb, on_fault, |flush| {
        let (x0_out, esr, hpfar, elr, far): (u64, u64, u64, u64, u64);
        unsafe {
            core::arch::asm!(
                "hvc #0",
                inout("x0") HVC_RUN_GUEST => x0_out,
                inout("x1") vttbr => esr,
                inout("x2") pc => hpfar,
                inout("x3") vtcr => elr,
                inout("x4") x0 => far,
                in("x5") flush as u64,
                out("x9") _, out("x10") _, out("x11") _, out("x12") _, out("x13") _,
                out("x17") _,
            );
        }
        pc = elr;
        x0 = x0_out;
        if esr == u64::MAX {
            return Ok(TestExit::Interrupt);
        }
        let gpa = (((hpfar >> 4) << 12) | (far & 0xfff)) as usize;
        Ok(match (esr >> 26) & 0x3f {
            EC_HVC64 => TestExit::Done(x0),
            EC_IABT_LOW => TestExit::Fault(gpa, MMUFlags::EXECUTE),
            EC_DABT_LOW if esr & (1 << 6) != 0 => {
                TestExit::Fault(gpa, MMUFlags::READ | MMUFlags::WRITE)
            }
            EC_DABT_LOW => TestExit::Fault(gpa, MMUFlags::READ),
            _ => TestExit::Other(esr, elr),
        })
    })
}
