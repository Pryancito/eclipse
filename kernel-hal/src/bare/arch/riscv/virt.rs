//! Hardware virtualization on RISC-V: the H extension.
//!
//! With H the kernel already runs in HS-mode (S-mode of a hart that has H),
//! so nothing has to be switched on: a guest runs in VS-mode, its physical
//! addresses go through the G-stage table in `hgatp`, and its traps that are
//! not delegated (`hedeleg`, zero here) come back to HS-mode.
//!
//! As on x86_64 (`kvm.selftest`), the boot only reads the device tree and
//! prints one `[kvm]` line; `kvm.selftest` runs a 3-instruction guest
//! (`li a0, 0x1234; ecall`) on the boot hart and checks it came back on the
//! VS-mode `ecall` with the right value.

use crate::common::cmdline;
pub use crate::common::hwvirt::TestGuest;
use crate::common::stage2::{run_test_loop, GuestRunError, GuestTlb, Stage2Format, TestExit};
use crate::mem::{phys_to_virt, PhysFrame};
use crate::{MMUFlags, PhysAddr};

/// Whether every hart's `riscv,isa` names H, read once at boot.
static H: spin::Once<bool> = spin::Once::new();
static OFF: spin::Once<bool> = spin::Once::new();
/// Whether every hart's `riscv,isa` names Sstc (so `vstimecmp` exists).
static SSTC: spin::Once<bool> = spin::Once::new();
/// Whether every hart's `riscv,isa` names Ssaia (so the guest's AIA CSRs
/// exist, and trap when no guest interrupt file backs them).
static SSAIA: spin::Once<bool> = spin::Once::new();

/// Read the harts' ISA strings and print one line.
pub(super) fn probe(harts: &[zcore_drivers::utils::devicetree::RiscvHart<'_>]) {
    use zcore_drivers::utils::devicetree::isa_has_hypervisor;
    let all = !harts.is_empty()
        && harts
            .iter()
            .all(|h| h.isa.map(isa_has_hypervisor).unwrap_or(false));
    H.call_once(|| all);
    use zcore_drivers::utils::devicetree::isa_has_sstc;
    let sstc = !harts.is_empty()
        && harts
            .iter()
            .all(|h| h.isa.map(isa_has_sstc).unwrap_or(false));
    SSTC.call_once(|| sstc);
    use zcore_drivers::utils::devicetree::isa_has_ssaia;
    let ssaia = !harts.is_empty()
        && harts
            .iter()
            .all(|h| h.isa.map(isa_has_ssaia).unwrap_or(false));
    SSAIA.call_once(|| ssaia);
}

/// Whether the harts have Ssaia: then a guest can be given an emulated
/// IMSIC (its `vstopei` and IMSIC `vsireg` accesses trap here).
pub(crate) fn has_ssaia() -> bool {
    SSAIA.get().copied().unwrap_or(false)
}

/// Whether the harts have Sstc: then `vstimecmp` exists and drives the
/// guest's timer interrupt on its own (see `Vcpu::run`).
pub(crate) fn has_sstc() -> bool {
    SSTC.get().copied().unwrap_or(false)
}

/// Print the boot line, once the command line is known.
pub(super) fn report(cmdline_str: &str) {
    let off = cmdline::is_off(cmdline_str, "kvm");
    OFF.call_once(|| off);
    if off {
        info!("[kvm] no hardware virtualization: kvm=off on the kernel command line");
    } else if available() {
        info!("[kvm] RISC-V H extension available (Sv39x4 G-stage)");
    } else {
        info!("[kvm] no hardware virtualization: the harts lack the H extension");
    }
}

/// Whether guests can run here.
pub fn available() -> bool {
    H.get().copied().unwrap_or(false) && !OFF.get().copied().unwrap_or(false)
}

/// What the self-test saw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelftestResult {
    /// The guest ran `li a0, 0x1234; ecall` and trapped back on the
    /// VS-mode `ecall` with a0 = 0x1234.
    Passed,
    /// It came back another way (scause, a0).
    WrongExit(u64, u64),
    /// No H extension (or `kvm=off`).
    Unsupported,
    /// No memory for the guest's pages.
    NoMemory,
}

/// Guest-physical address of the code.
const GUEST_CODE: u64 = 0x1000;
/// `lui a0, 0x1; addi a0, a0, 0x234; ecall`.
const GUEST_INSNS: [u32; 3] = [0x0000_1537, 0x2345_0513, 0x0000_0073];
/// scause of an `ecall` from VS-mode.
const CAUSE_VS_ECALL: u64 = 10;
/// G-stage leaf: V | R | W | X | U | A | D (G-stage accesses are U-mode).
const G_LEAF: u64 = 0xdf;
const G_TABLE: u64 = 0x1;

/// Run the self-test guest on this hart.
pub fn selftest() -> SelftestResult {
    if !available() {
        return SelftestResult::Unsupported;
    }
    // Sv39x4: the root is 16 KiB (2048 entries) and 16 KiB aligned. The
    // alignment is log2 in PAGES (2 = four pages = 16 KiB), not in bytes.
    let root = PhysFrame::new_contiguous(4, 2);
    let (l1, l0, code) = match (
        PhysFrame::new_zero(),
        PhysFrame::new_zero(),
        PhysFrame::new_zero(),
    ) {
        (Some(a), Some(b), Some(c)) if !root.is_empty() => (a, b, c),
        _ => return SelftestResult::NoMemory,
    };
    let root_pa = root[0].paddr() as u64;
    unsafe {
        core::ptr::write_bytes(phys_to_virt(root_pa as PhysAddr) as *mut u8, 0, 4 * 4096);
        let put = |table: u64, index: usize, value: u64| {
            ((phys_to_virt(table as PhysAddr) + index * 8) as *mut u64).write_volatile(value)
        };
        let pte = |pa: u64, flags: u64| (pa >> 12) << 10 | flags;
        put(root_pa, 0, pte(l1.paddr() as u64, G_TABLE));
        put(l1.paddr() as u64, 0, pte(l0.paddr() as u64, G_TABLE));
        put(
            l0.paddr() as u64,
            (GUEST_CODE >> 12) as usize,
            pte(code.paddr() as u64, G_LEAF),
        );
        let dst = phys_to_virt(code.paddr()) as *mut u32;
        for (i, insn) in GUEST_INSNS.iter().enumerate() {
            dst.add(i).write_volatile(*insn);
        }
        core::arch::asm!("fence.i");
    }
    // No host interrupt may end this one-shot trip early: mask them all.
    let (cause, _, a0, _) = unsafe {
        let sie: usize;
        core::arch::asm!("csrrw {}, sie, zero", out(reg) sie);
        let r = run_guest((8u64 << 60) | (root_pa >> 12), GUEST_CODE, 0, true);
        core::arch::asm!("csrw sie, {}", in(reg) sie);
        r
    };
    drop((root, l1, l0, code));
    if cause == CAUSE_VS_ECALL && a0 == 0x1234 {
        SelftestResult::Passed
    } else {
        SelftestResult::WrongExit(cause, a0)
    }
}

/// Enter VS-mode at `pc` with `a0`, on the G-stage root `hgatp` (flushing
/// the G-stage TLB first when `flush`), and come back on the first trap:
/// returns `(scause, sepc, a0, htval)`.
///
/// `sie` stays as the host had it: while V=1, HS-level interrupts are taken
/// whatever `sstatus.SIE` says, so a host interrupt (a kick, the timer) ends
/// the trip here, on the temporary `stvec`, and stays pending for the host
/// to take once the caller turns interrupts back on.
unsafe fn run_guest(hgatp: u64, pc: u64, a0: u64, flush: bool) -> (u64, u64, u64, u64) {
    let cause: u64;
    let sepc: u64;
    let htval: u64;
    let a0_out: u64;
    core::arch::asm!(
        // Save what the trip changes.
        "csrr {s_stvec}, stvec",
        "csrr {s_sstatus}, sstatus",
        "csrr {s_hstatus}, hstatus",
        "csrr {s_hgatp}, hgatp",
        // G-stage, guest's own paging off.
        "csrw hgatp, {hgatp}",
        "beqz {flush}, 1f",
        ".word 0x62000073", // hfence.gvma zero, zero (assembler lacks H)
        "1:",
        "csrw vsatp, zero",
        // sret goes to VS-mode: hstatus.SPV = 1, SPVP = 1; sstatus.SPP = 1.
        "li {t}, (1 << 7) | (1 << 8)",
        "csrs hstatus, {t}",
        "li {t}, 1 << 8",
        "csrs sstatus, {t}",
        "csrw sepc, {entry}",
        "la {t}, 2f",
        "csrw stvec, {t}",
        "sret",
        ".balign 4",
        "2:",
        "csrr {cause}, scause",
        "csrr {sepc}, sepc",
        "csrr {htval}, htval",
        "csrw stvec, {s_stvec}",
        "csrw hgatp, {s_hgatp}",
        "csrw hstatus, {s_hstatus}",
        "csrw sstatus, {s_sstatus}",
        hgatp = in(reg) hgatp,
        flush = in(reg) flush as u64,
        entry = in(reg) pc,
        t = out(reg) _,
        s_stvec = out(reg) _,
        s_sstatus = out(reg) _,
        s_hstatus = out(reg) _,
        s_hgatp = out(reg) _,
        cause = out(reg) cause,
        sepc = out(reg) sepc,
        htval = out(reg) htval,
        inout("a0") a0 => a0_out,
    );
    (cause, sepc, a0_out, htval)
}

/// The second-stage format of this machine, or `None` without H (or with
/// `kvm=off`).
pub fn stage2_format() -> Option<Stage2Format> {
    available().then_some(Stage2Format::Sv39x4)
}

/// The memory test guest (`zircon_object::hypervisor::selftest`): VS-mode
/// code at 0x1000, its own paging off, that loads the word at 0x3000 into a0
/// and makes an `ecall`.
pub const TEST_GUEST: TestGuest = TestGuest {
    // lui a0, 0x3; lw a0, 0(a0); ecall
    code: &[
        0x37, 0x35, 0x00, 0x00, 0x03, 0x25, 0x05, 0x00, 0x73, 0x00, 0x00, 0x00,
    ],
    code_gpa: GUEST_CODE as usize,
    data_gpa: 0x3000,
    aux: None,
};

/// Guest-page faults: instruction, load, store/AMO.
const CAUSE_FETCH_GUEST_PF: u64 = 20;
const CAUSE_LOAD_GUEST_PF: u64 = 21;
const CAUSE_STORE_GUEST_PF: u64 = 23;
const CAUSE_INTERRUPT: u64 = 1 << 63;

/// Run [`TEST_GUEST`] on the G-stage table `root` until its `ecall`, and
/// return its a0. Every guest-page fault goes to `on_fault`, as on x86.
pub fn run_test_guest(
    root: PhysAddr,
    tlb: &GuestTlb,
    on_fault: &mut dyn FnMut(usize, MMUFlags) -> bool,
) -> Result<u64, GuestRunError> {
    if !available() {
        return Err(GuestRunError::Unsupported);
    }
    let hgatp = (8u64 << 60) | (root as u64 >> 12);
    let mut pc = GUEST_CODE;
    let mut a0 = 0u64;
    run_test_loop(root, tlb, on_fault, |flush| {
        let (cause, sepc, a0_out, htval) = unsafe { run_guest(hgatp, pc, a0, flush) };
        pc = sepc;
        a0 = a0_out;
        let gpa = (htval << 2) as usize;
        Ok(match cause {
            CAUSE_VS_ECALL => TestExit::Done(a0),
            c if c & CAUSE_INTERRUPT != 0 => TestExit::Interrupt,
            CAUSE_FETCH_GUEST_PF => TestExit::Fault(gpa, MMUFlags::EXECUTE),
            CAUSE_LOAD_GUEST_PF => TestExit::Fault(gpa, MMUFlags::READ),
            CAUSE_STORE_GUEST_PF => TestExit::Fault(gpa, MMUFlags::READ | MMUFlags::WRITE),
            c => TestExit::Other(c, sepc),
        })
    })
}

/// `kvm.selftest` on the command line: run it on the boot hart and print.
pub(super) fn selftest_at_boot(cmdline_str: &str) {
    if !cmdline::flag(cmdline_str, "kvm.selftest") {
        return;
    }
    match selftest() {
        SelftestResult::Passed => warn!("[kvm] selftest: guest ran and trapped back: PASS"),
        r => warn!("[kvm] selftest: FAIL {r:?}"),
    }
}
