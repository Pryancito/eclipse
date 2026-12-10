//! Hardware virtualization on x86_64: finding VT-x / AMD-V, switching it on
//! for one CPU, and a self-test guest that proves the switch works.
//!
//! Phase 1 of `/dev/kvm` (plan: "Plan: KVM en Eclipse OS"). Nothing here runs
//! unless asked: the boot only *reads* CPUID and a few MSRs, once, to print a
//! line and to decide the `/proc/cpuinfo` flag. Switching the extension on is
//! per CPU and lazy, the way Linux's `kvm` does it on first use, so a machine
//! that never starts a guest never runs in VMX root operation (where INIT is
//! blocked and a careless reboot path can hang).
//!
//! `kvm.selftest` on the command line runs a 6-byte guest
//! (`mov eax, 0x1234; hlt`, 32-bit paged protected mode) on the boot CPU and prints whether it came back
//! with the right value, on AMD (VMCB + NPT) and on Intel (VMCS + EPT).
//! QEMU's TCG emulates SVM with nested paging, so the AMD side is tested
//! without hardware; TCG has no VMX, so the Intel side needs a real CPU or
//! nested KVM.

use core::sync::atomic::{AtomicU64, AtomicU8, Ordering};

use x86_64::registers::control::{Cr4, Cr4Flags};
use x86_64::registers::model_specific::Msr;

use crate::common::cpu_topology::{percpu_slot, PERCPU_SLOTS};
pub use crate::common::hwvirt::TestGuest;
use crate::common::hwvirt::{self, HwVirt, NoHwVirt};
use crate::common::stage2::{run_test_loop, GuestRunError, GuestTlb, Stage2Format, TestExit};
use crate::mem::{phys_to_virt, PhysFrame};
use crate::{MMUFlags, PhysAddr};

const IA32_FEATURE_CONTROL: u32 = 0x3a;
pub(super) const IA32_VMX_BASIC: u32 = 0x480;
pub(super) const IA32_VMX_PROCBASED_CTLS: u32 = 0x482;
pub(super) const IA32_VMX_PROCBASED_CTLS2: u32 = 0x48b;
pub(super) const IA32_VMX_CR0_FIXED0: u32 = 0x486;
pub(super) const IA32_VMX_CR0_FIXED1: u32 = 0x487;
pub(super) const IA32_VMX_CR4_FIXED0: u32 = 0x488;
pub(super) const IA32_VMX_CR4_FIXED1: u32 = 0x489;
const IA32_EFER: u32 = 0xc000_0080;
const EFER_SVME: u64 = 1 << 12;
const VM_CR: u32 = 0xc001_0114;
const VM_HSAVE_PA: u32 = 0xc001_0117;

pub(super) fn rdmsr(msr: u32) -> u64 {
    // SAFETY: every caller reads an MSR that CPUID said exists.
    unsafe { Msr::new(msr).read() }
}

/// Probe result, computed once on the boot CPU.
static PROBE: spin::Once<Result<HwVirt, NoHwVirt>> = spin::Once::new();

fn read_cpu() -> Result<HwVirt, NoHwVirt> {
    use core::arch::x86_64::__cpuid;
    let leaf1 = __cpuid(1);
    if leaf1.ecx & hwvirt::CPUID1_ECX_VMX != 0 {
        let fc = rdmsr(IA32_FEATURE_CONTROL);
        let basic = rdmsr(IA32_VMX_BASIC);
        let proc1 = (rdmsr(IA32_VMX_PROCBASED_CTLS) >> 32) as u32;
        let proc2 = if proc1 & hwvirt::PROCBASED_SECONDARY != 0 {
            (rdmsr(IA32_VMX_PROCBASED_CTLS2) >> 32) as u32
        } else {
            0
        };
        return hwvirt::decide_vmx(fc, basic, proc1, proc2);
    }
    let max_ext = __cpuid(0x8000_0000).eax;
    if max_ext >= 0x8000_0001 && __cpuid(0x8000_0001).ecx & hwvirt::CPUID81_ECX_SVM != 0 {
        let (ebx, edx) = if max_ext >= 0x8000_000a {
            let l = __cpuid(0x8000_000a);
            (l.ebx, l.edx)
        } else {
            (0, 0)
        };
        return hwvirt::decide_svm(rdmsr(VM_CR), ebx, edx);
    }
    Err(NoHwVirt::Absent)
}

/// What this machine offers, read once (on the boot CPU, from
/// [`probe_at_boot`]). `kvm=off` answers [`NoHwVirt::TurnedOff`].
pub fn support() -> Result<HwVirt, NoHwVirt> {
    PROBE.get().copied().unwrap_or(Err(NoHwVirt::Absent))
}

/// Read the CPU and print one line saying whether guests can run here.
pub fn probe_at_boot(cmdline: &str) {
    let r = if crate::common::cmdline::is_off(cmdline, "kvm") {
        Err(NoHwVirt::TurnedOff)
    } else {
        read_cpu()
    };
    let r = *PROBE.call_once(|| r);
    match r {
        Ok(HwVirt::Vmx { revision, .. }) => {
            info!("[kvm] Intel VT-x with EPT available (VMCS revision {revision:#x})")
        }
        Ok(HwVirt::Svm { asids }) => {
            info!("[kvm] AMD-V with nested paging available ({asids} ASIDs)")
        }
        Err(e) => info!("[kvm] no hardware virtualization: {}", e.reason()),
    }
}

/// The `/proc/cpuinfo` token (`vmx` / `svm`), only when usable.
pub fn cpuinfo_flag() -> Option<&'static str> {
    hwvirt::cpuinfo_flag(&support())
}

/// Physical address of this CPU's VMXON region / SVM host save area, or 0
/// while the extension is off on that CPU. The frame is kept for the life of
/// the kernel once allocated (4 KiB per CPU), so switching off and on again
/// allocates nothing.
static REGION: [AtomicU64; PERCPU_SLOTS] = [const { AtomicU64::new(0) }; PERCPU_SLOTS];
static ON: [AtomicU8; PERCPU_SLOTS] = [const { AtomicU8::new(0) }; PERCPU_SLOTS];

/// Why switching on failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnableError {
    /// [`support`] said no.
    Unsupported(NoHwVirt),
    /// No memory for the 4 KiB region.
    NoMemory,
    /// CR0/CR4 hold a bit VMX operation forbids (or lacks one it needs).
    FixedBits,
    /// VMXON failed (VMfailInvalid / VMfailValid).
    VmxonFailed,
}

fn this_slot() -> usize {
    percpu_slot(crate::cpu::cpu_id() as usize)
}

fn region_for(slot: usize) -> Result<PhysAddr, EnableError> {
    let pa = REGION[slot].load(Ordering::Acquire) as PhysAddr;
    if pa != 0 {
        return Ok(pa);
    }
    let frame = PhysFrame::new_zero().ok_or(EnableError::NoMemory)?;
    let pa = frame.paddr();
    core::mem::forget(frame);
    REGION[slot].store(pa as u64, Ordering::Release);
    Ok(pa)
}

/// Switch the extension on for the CPU this runs on. Call with interrupts
/// off (or otherwise pinned): the answer is about *this* CPU.
pub fn enable_this_cpu() -> Result<HwVirt, EnableError> {
    let v = support().map_err(EnableError::Unsupported)?;
    let slot = this_slot();
    if ON[slot].load(Ordering::Acquire) != 0 {
        return Ok(v);
    }
    let pa = region_for(slot)?;
    match v {
        HwVirt::Vmx {
            revision,
            must_lock_feature_control,
        } => unsafe { vmxon(pa, revision, must_lock_feature_control)? },
        HwVirt::Svm { .. } => unsafe {
            Msr::new(VM_HSAVE_PA).write(pa as u64);
            let mut efer = Msr::new(IA32_EFER);
            efer.write(efer.read() | EFER_SVME);
        },
    }
    ON[slot].store(1, Ordering::Release);
    Ok(v)
}

/// Switch it off again for this CPU (reboot, kexec, or a test). No-op when
/// it was not on.
pub fn disable_this_cpu() {
    let slot = this_slot();
    if ON[slot].swap(0, Ordering::AcqRel) == 0 {
        return;
    }
    match support() {
        Ok(HwVirt::Vmx { .. }) => unsafe {
            core::arch::asm!("vmxoff", options(nostack));
            Cr4::update(|f| f.remove(Cr4Flags::VIRTUAL_MACHINE_EXTENSIONS));
        },
        Ok(HwVirt::Svm { .. }) => unsafe {
            let mut efer = Msr::new(IA32_EFER);
            efer.write(efer.read() & !EFER_SVME);
            Msr::new(VM_HSAVE_PA).write(0);
        },
        Err(_) => {}
    }
}

/// Whether this CPU is in VMX root operation / has `EFER.SVME` set.
pub fn enabled_on_this_cpu() -> bool {
    ON[this_slot()].load(Ordering::Acquire) != 0
}

unsafe fn vmxon(region: PhysAddr, revision: u32, lock: bool) -> Result<(), EnableError> {
    if lock {
        let mut fc = Msr::new(IA32_FEATURE_CONTROL);
        let v = fc.read();
        if v & hwvirt::feature_control::LOCK == 0 {
            fc.write(v | hwvirt::feature_control::LOCK | hwvirt::feature_control::VMX_OUTSIDE_SMX);
        }
    }
    let mut cr0: u64;
    core::arch::asm!("mov {}, cr0", out(reg) cr0, options(nomem, nostack));
    let (f0, f1) = (rdmsr(IA32_VMX_CR0_FIXED0), rdmsr(IA32_VMX_CR0_FIXED1));
    // CR0.NE (bit 5) is the one fixed-to-1 bit a CPU may run without (an AP
    // started by an older trampoline, or firmware that left it clear). Setting
    // it only selects native x87 error reporting, which the kernel expects.
    const CR0_NE: u64 = 1 << 5;
    if f0 & CR0_NE != 0 && cr0 & CR0_NE == 0 {
        cr0 |= CR0_NE;
        core::arch::asm!("mov cr0, {}", in(reg) cr0, options(nostack));
    }
    if cr0 & f0 != f0 || cr0 & !f1 != 0 {
        return Err(EnableError::FixedBits);
    }
    Cr4::update(|f| f.insert(Cr4Flags::VIRTUAL_MACHINE_EXTENSIONS));
    let cr4 = Cr4::read_raw();
    let (f0, f1) = (rdmsr(IA32_VMX_CR4_FIXED0), rdmsr(IA32_VMX_CR4_FIXED1));
    if cr4 & f0 != f0 || cr4 & !f1 != 0 {
        Cr4::update(|f| f.remove(Cr4Flags::VIRTUAL_MACHINE_EXTENSIONS));
        return Err(EnableError::FixedBits);
    }
    (phys_to_virt(region) as *mut u32).write_volatile(revision);
    let pa: u64 = region as u64;
    let flags: u64;
    core::arch::asm!(
        "vmxon [{pa}]",
        "pushfq",
        "pop {fl}",
        pa = in(reg) &pa,
        fl = lateout(reg) flags,
    );
    // CF = VMfailInvalid, ZF = VMfailValid.
    if flags & ((1 << 0) | (1 << 6)) != 0 {
        Cr4::update(|f| f.remove(Cr4Flags::VIRTUAL_MACHINE_EXTENSIONS));
        return Err(EnableError::VmxonFailed);
    }
    Ok(())
}

/// What the self-test saw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelftestResult {
    /// The guest ran `mov eax, 0x1234; hlt` and came back on the HLT exit
    /// with EAX = 0x1234.
    Passed,
    /// The guest came back another way (exit code, guest RAX).
    WrongExit(u64, u64),
    /// A VMX instruction failed (`VMfailValid` carries the VM-instruction
    /// error number; `VMfailInvalid` reads as 0). The first field names the
    /// step.
    VmxFailed(&'static str, u64),
    /// Could not switch the extension on.
    Enable(EnableError),
    /// No memory for the guest's pages.
    NoMemory,
}

/// Run the self-test guest on this CPU, switching the extension on for the
/// test and off again afterwards if it was off before.
pub fn selftest() -> SelftestResult {
    x86_64::instructions::interrupts::without_interrupts(|| {
        let was_on = enabled_on_this_cpu();
        let v = match enable_this_cpu() {
            Ok(v) => v,
            Err(e) => return SelftestResult::Enable(e),
        };
        let r = match v {
            HwVirt::Svm { .. } => unsafe { svm_selftest() },
            HwVirt::Vmx { revision, .. } => unsafe { vmx_selftest(revision) },
        };
        if !was_on {
            disable_this_cpu();
        }
        r
    })
}

/// Guest-physical (and guest-virtual) address of the self-test code.
const GUEST_CODE: u64 = 0x1000;
/// Guest-physical address of the guest's own page directory.
const GUEST_PD: u64 = 0x2000;
/// `mov eax, 0x1234; hlt`, 32-bit code.
const GUEST_BYTES: [u8; 6] = [0xb8, 0x34, 0x12, 0x00, 0x00, 0xf4];

mod vmcb {
    pub const INTERCEPT_MISC1: usize = 0x00c;
    pub const INTERCEPT_MISC2: usize = 0x010;
    pub const GUEST_ASID: usize = 0x058;
    pub const TLB_CONTROL: usize = 0x05c;
    pub const EXITCODE: usize = 0x070;
    pub const NP_ENABLE: usize = 0x090;
    pub const N_CR3: usize = 0x0b0;
    pub const ES: usize = 0x400;
    pub const CS: usize = 0x410;
    pub const SS: usize = 0x420;
    pub const DS: usize = 0x430;
    pub const FS: usize = 0x440;
    pub const GS: usize = 0x450;
    pub const GDTR: usize = 0x460;
    pub const LDTR: usize = 0x470;
    pub const IDTR: usize = 0x480;
    pub const TR: usize = 0x490;
    pub const EFER: usize = 0x4d0;
    pub const CR4: usize = 0x548;
    pub const CR3: usize = 0x550;
    pub const CR0: usize = 0x558;
    pub const DR7: usize = 0x560;
    pub const DR6: usize = 0x568;
    pub const RFLAGS: usize = 0x570;
    pub const RIP: usize = 0x578;
    pub const RSP: usize = 0x5d8;
    pub const RAX: usize = 0x5f8;
    pub const G_PAT: usize = 0x668;

    pub const MISC1_INTR: u32 = 1 << 0;
    pub const MISC1_NMI: u32 = 1 << 1;
    pub const MISC1_HLT: u32 = 1 << 24;
    pub const MISC1_SHUTDOWN: u32 = 1 << 31;
    pub const MISC2_VMRUN: u32 = 1 << 0;

    pub const EXITINFO1: usize = 0x078;
    pub const EXITINFO2: usize = 0x080;

    pub const EXIT_HLT: u64 = 0x78;
    pub const EXIT_INTR: u64 = 0x60;
    pub const EXIT_NMI: u64 = 0x61;
    pub const EXIT_NPF: u64 = 0x400;
}

/// The guest's world: a VMCB, a 4-level nested page table that maps guest
/// pages 0x1000 (code) and 0x2000 (the guest's page directory) to host
/// frames, and those frames.
///
/// The guest runs with its own paging on (32-bit, one 4 MiB identity page)
/// rather than in real mode: QEMU's TCG (8.2) skips nested paging for a
/// guest with `CR0.PG = 0` and would read *host* physical 0x1000, so a
/// real-mode guest only proves anything on hardware. A paged guest goes
/// through both stages everywhere.
unsafe fn svm_selftest() -> SelftestResult {
    let mut frames: [Option<PhysFrame>; 7] = Default::default();
    for f in frames.iter_mut() {
        match PhysFrame::new_zero() {
            Some(x) => *f = Some(x),
            None => return SelftestResult::NoMemory,
        }
    }
    let pa = |i: usize| frames[i].as_ref().unwrap().paddr() as u64;
    let (vmcb_pa, pml4, pdpt, pd, pt, code) = (pa(0), pa(1), pa(2), pa(3), pa(4), pa(5));
    let guest_pd = pa(6);

    // Nested tables: present + writable + user (nested walks are user
    // accesses), so guest-physical 0x1000 -> `code`.
    const NPT_FLAGS: u64 = 0b111;
    let put = |table: u64, index: usize, value: u64| {
        ((phys_to_virt(table as PhysAddr) + index * 8) as *mut u64).write_volatile(value)
    };
    put(pml4, 0, pdpt | NPT_FLAGS);
    put(pdpt, 0, pd | NPT_FLAGS);
    put(pd, 0, pt | NPT_FLAGS);
    put(pt, (GUEST_CODE >> 12) as usize, code | NPT_FLAGS);
    put(pt, (GUEST_PD >> 12) as usize, guest_pd | NPT_FLAGS);
    // The guest's own directory: entry 0 = 4 MiB page at 0, present,
    // writable, PS. 32-bit entries.
    (phys_to_virt(guest_pd as PhysAddr) as *mut u32).write_volatile(0x83);
    core::ptr::copy_nonoverlapping(
        GUEST_BYTES.as_ptr(),
        phys_to_virt(code as PhysAddr) as *mut u8,
        GUEST_BYTES.len(),
    );

    svm_vmcb_setup(vmcb_pa, pml4);
    let base = phys_to_virt(vmcb_pa as PhysAddr);
    let r64 = |off: usize| ((base + off) as *const u64).read_volatile();
    // A host interrupt during the test ends the trip early: take it and go
    // back in.
    let mut flush = true;
    for _ in 0..crate::common::stage2::MAX_TEST_EXITS {
        svm_enter(vmcb_pa, flush);
        flush = false;
        match r64(vmcb::EXITCODE) {
            vmcb::EXIT_INTR | vmcb::EXIT_NMI => crate::common::stage2::take_pending_interrupt(),
            _ => break,
        }
    }
    let exit = r64(vmcb::EXITCODE);
    let rax = r64(vmcb::RAX);
    drop(frames);
    if exit == vmcb::EXIT_HLT && rax & 0xffff_ffff == 0x1234 {
        SelftestResult::Passed
    } else {
        SelftestResult::WrongExit(exit, rax)
    }
}

/// Fill the VMCB at `vmcb_pa` for the 32-bit paged test guest (code at
/// [`GUEST_CODE`], its page directory at [`GUEST_PD`]) on the nested table
/// `n_cr3`. HLT, interrupts, NMIs and shutdown exit; RAX starts at 0.
unsafe fn svm_vmcb_setup(vmcb_pa: u64, n_cr3: u64) {
    let base = phys_to_virt(vmcb_pa as PhysAddr);
    let w32 = |off: usize, v: u32| ((base + off) as *mut u32).write_volatile(v);
    let w64 = |off: usize, v: u64| ((base + off) as *mut u64).write_volatile(v);
    // selector, attrib (compressed access byte), limit, base
    let seg = |off: usize, attrib: u16, limit: u32| {
        ((base + off) as *mut u16).write_volatile(0);
        ((base + off + 2) as *mut u16).write_volatile(attrib);
        ((base + off + 4) as *mut u32).write_volatile(limit);
        ((base + off + 8) as *mut u64).write_volatile(0);
    };

    w32(
        vmcb::INTERCEPT_MISC1,
        vmcb::MISC1_INTR | vmcb::MISC1_NMI | vmcb::MISC1_HLT | vmcb::MISC1_SHUTDOWN,
    );
    w32(vmcb::INTERCEPT_MISC2, vmcb::MISC2_VMRUN);
    w32(vmcb::GUEST_ASID, 1);
    w64(vmcb::NP_ENABLE, 1);
    w64(vmcb::N_CR3, n_cr3);

    // Flat 4 GiB segments: access byte | D/B (bit 10) | G (bit 11).
    seg(vmcb::CS, 0x0c9b, 0xffff_ffff);
    for off in [vmcb::ES, vmcb::SS, vmcb::DS, vmcb::FS, vmcb::GS] {
        seg(off, 0x0c93, 0xffff_ffff);
    }
    seg(vmcb::LDTR, 0x0082, 0xffff);
    seg(vmcb::TR, 0x008b, 0xffff);
    seg(vmcb::GDTR, 0, 0xffff);
    seg(vmcb::IDTR, 0, 0xffff);
    w64(vmcb::EFER, EFER_SVME); // VMRUN refuses a guest without it
    w64(vmcb::CR0, 0x8000_0011); // PG | ET | PE
    w64(vmcb::CR3, GUEST_PD);
    w64(vmcb::CR4, 1 << 4); // PSE: 4 MiB pages
    w64(vmcb::DR6, 0xffff_0ff0);
    w64(vmcb::DR7, 0x400);
    w64(vmcb::RFLAGS, 0x2);
    w64(vmcb::RIP, GUEST_CODE);
    w64(vmcb::RSP, 0);
    w64(vmcb::RAX, 0);
    w64(vmcb::G_PAT, 0x0007_0406_0007_0406);
}

/// Run the guest of the VMCB at `vmcb_pa` until its next exit, flushing the
/// whole TLB first when `flush`. Interrupts must be off.
///
/// Host FS/GS/TR/LDTR and the syscall MSRs stay loaded: without VMLOAD the
/// guest never gets its own, and this guest touches none of them. GIF is
/// cleared around VMRUN so no host interrupt lands between the two; one that
/// arrives in the guest makes it exit, and is taken once interrupts are on.
unsafe fn svm_enter(vmcb_pa: u64, flush: bool) {
    let base = phys_to_virt(vmcb_pa as PhysAddr);
    ((base + vmcb::TLB_CONTROL) as *mut u8).write_volatile(flush as u8);
    core::arch::asm!(
        "clgi",
        "vmrun rax",
        "stgi",
        in("rax") vmcb_pa,
        clobber_abi("C"),
    );
}

/// `kvm.selftest` on the command line: run the self-test on the boot CPU and
/// print the outcome.
pub fn selftest_at_boot(cmdline: &str) {
    if !crate::common::cmdline::flag(cmdline, "kvm.selftest") {
        return;
    }
    match selftest() {
        SelftestResult::Passed => warn!("[kvm] selftest: guest ran and halted: PASS"),
        r => warn!("[kvm] selftest: FAIL {r:?}"),
    }
}

/// VMCS field encodings used by the self-test (Intel SDM vol. 3, app. B).
pub(super) mod vmcs {
    pub const PIN_CONTROLS: u64 = 0x4000;
    pub const PROC_CONTROLS: u64 = 0x4002;
    pub const EXCEPTION_BITMAP: u64 = 0x4004;
    pub const CR3_TARGET_COUNT: u64 = 0x400a;
    pub const EXIT_CONTROLS: u64 = 0x400c;
    pub const EXIT_MSR_STORE_COUNT: u64 = 0x400e;
    pub const EXIT_MSR_LOAD_COUNT: u64 = 0x4010;
    pub const ENTRY_CONTROLS: u64 = 0x4012;
    pub const ENTRY_MSR_LOAD_COUNT: u64 = 0x4014;
    pub const ENTRY_INTR_INFO: u64 = 0x4016;
    pub const PROC_CONTROLS2: u64 = 0x401e;
    pub const VM_INSTRUCTION_ERROR: u64 = 0x4400;
    pub const EXIT_REASON: u64 = 0x4402;
    pub const CR0_MASK: u64 = 0x6000;
    pub const CR4_MASK: u64 = 0x6002;
    pub const CR0_SHADOW: u64 = 0x6004;
    pub const CR4_SHADOW: u64 = 0x6006;
    pub const EPT_POINTER: u64 = 0x201a;
    pub const LINK_POINTER: u64 = 0x2800;
    pub const GUEST_EFER: u64 = 0x2806;
    pub const HOST_EFER: u64 = 0x2c02;

    // Guest segments: selector 0x0800+2i, limit 0x4800+2i, access 0x4814+2i,
    // base 0x6806+2i, for i = ES CS SS DS FS GS LDTR TR.
    pub const GUEST_ES_SEL: u64 = 0x0800;
    pub const GUEST_ES_LIMIT: u64 = 0x4800;
    pub const GUEST_ES_AR: u64 = 0x4814;
    pub const GUEST_ES_BASE: u64 = 0x6806;
    pub const GUEST_GDTR_LIMIT: u64 = 0x4810;
    pub const GUEST_IDTR_LIMIT: u64 = 0x4812;
    pub const GUEST_GDTR_BASE: u64 = 0x6816;
    pub const GUEST_IDTR_BASE: u64 = 0x6818;
    pub const GUEST_INTERRUPTIBILITY: u64 = 0x4824;
    pub const GUEST_ACTIVITY: u64 = 0x4826;
    pub const GUEST_SYSENTER_CS: u64 = 0x482a;
    pub const GUEST_CR0: u64 = 0x6800;
    pub const GUEST_CR3: u64 = 0x6802;
    pub const GUEST_CR4: u64 = 0x6804;
    pub const GUEST_DR7: u64 = 0x681a;
    pub const GUEST_RSP: u64 = 0x681c;
    pub const GUEST_RIP: u64 = 0x681e;
    pub const GUEST_RFLAGS: u64 = 0x6820;
    pub const GUEST_PENDING_DBG: u64 = 0x6822;
    pub const GUEST_SYSENTER_ESP: u64 = 0x6824;
    pub const GUEST_SYSENTER_EIP: u64 = 0x6826;

    pub const HOST_ES_SEL: u64 = 0x0c00;
    pub const HOST_CS_SEL: u64 = 0x0c02;
    pub const HOST_SS_SEL: u64 = 0x0c04;
    pub const HOST_DS_SEL: u64 = 0x0c06;
    pub const HOST_FS_SEL: u64 = 0x0c08;
    pub const HOST_GS_SEL: u64 = 0x0c0a;
    pub const HOST_TR_SEL: u64 = 0x0c0c;
    pub const HOST_SYSENTER_CS: u64 = 0x4c00;
    pub const HOST_CR0: u64 = 0x6c00;
    pub const HOST_CR3: u64 = 0x6c02;
    pub const HOST_CR4: u64 = 0x6c04;
    pub const HOST_FS_BASE: u64 = 0x6c06;
    pub const HOST_GS_BASE: u64 = 0x6c08;
    pub const HOST_TR_BASE: u64 = 0x6c0a;
    pub const HOST_GDTR_BASE: u64 = 0x6c0c;
    pub const HOST_IDTR_BASE: u64 = 0x6c0e;
    pub const HOST_SYSENTER_ESP: u64 = 0x6c10;
    pub const HOST_SYSENTER_EIP: u64 = 0x6c12;
    pub const HOST_RSP: u64 = 0x6c14;
    pub const HOST_RIP: u64 = 0x6c16;

    pub const PIN_EXT_INTR: u32 = 1 << 0;
    pub const PIN_NMI: u32 = 1 << 3;
    pub const PROC_HLT: u32 = 1 << 7;
    pub const PROC_SECONDARY: u32 = 1 << 31;
    pub const PROC2_EPT: u32 = 1 << 1;
    pub const PROC2_UNRESTRICTED: u32 = 1 << 7;
    pub const EXIT_HOST_64: u32 = 1 << 9;
    pub const EXIT_SAVE_EFER: u32 = 1 << 20;
    pub const EXIT_LOAD_EFER: u32 = 1 << 21;
    pub const ENTRY_LOAD_EFER: u32 = 1 << 15;

    pub const EXIT_REASON_HLT: u64 = 12;
    pub const EXIT_REASON_EXT_INTR: u64 = 1;
    pub const EXIT_REASON_EPT_VIOLATION: u64 = 48;
    pub const EXIT_QUALIFICATION: u64 = 0x6400;
    pub const GUEST_PHYS_ADDR: u64 = 0x2400;
}

pub(super) const IA32_VMX_PINBASED_CTLS: u32 = 0x481;
pub(super) const IA32_VMX_EXIT_CTLS: u32 = 0x483;
pub(super) const IA32_VMX_ENTRY_CTLS: u32 = 0x484;
pub(super) const IA32_VMX_TRUE_PINBASED_CTLS: u32 = 0x48d;
pub(super) const IA32_VMX_TRUE_PROCBASED_CTLS: u32 = 0x48e;
pub(super) const IA32_VMX_TRUE_EXIT_CTLS: u32 = 0x48f;
pub(super) const IA32_VMX_TRUE_ENTRY_CTLS: u32 = 0x490;
pub(super) const IA32_VMX_EPT_VPID_CAP: u32 = 0x48c;
const IA32_SYSENTER_CS: u32 = 0x174;
const IA32_SYSENTER_ESP: u32 = 0x175;
const IA32_SYSENTER_EIP: u32 = 0x176;
const IA32_FS_BASE: u32 = 0xc000_0100;
const IA32_GS_BASE: u32 = 0xc000_0101;

/// Carry or zero flag after a VMX instruction = it failed.
pub(super) const VMX_FAIL_FLAGS: u64 = (1 << 0) | (1 << 6);

pub(super) unsafe fn vmwrite(field: u64, value: u64) -> Result<(), u64> {
    let flags: u64;
    core::arch::asm!(
        "vmwrite {f}, {v}",
        "pushfq",
        "pop {fl}",
        f = in(reg) field,
        v = in(reg) value,
        fl = lateout(reg) flags,
    );
    if flags & VMX_FAIL_FLAGS != 0 {
        Err(field)
    } else {
        Ok(())
    }
}

pub(super) unsafe fn vmread(field: u64) -> u64 {
    let value: u64;
    core::arch::asm!("vmread {v}, {f}", f = in(reg) field, v = out(reg) value);
    value
}

unsafe fn vmx_insn_error() -> u64 {
    vmread(vmcs::VM_INSTRUCTION_ERROR)
}

#[repr(C, packed)]
struct DescPtr {
    limit: u16,
    base: u64,
}

/// The guest's world on Intel: a VMCS, a 4-level EPT mapping guest pages
/// 0x1000 (code) and 0x2000 (its page directory), and the same 32-bit paged
/// guest as the AMD test. HLT, external interrupts, NMIs and every exception
/// exit to us.
unsafe fn vmx_selftest(revision: u32) -> SelftestResult {
    let mut frames: [Option<PhysFrame>; 7] = Default::default();
    for f in frames.iter_mut() {
        match PhysFrame::new_zero() {
            Some(x) => *f = Some(x),
            None => return SelftestResult::NoMemory,
        }
    }
    let pa = |i: usize| frames[i].as_ref().unwrap().paddr() as u64;
    let (vmcs_pa, pml4, pdpt, pd, pt, code, guest_pd) =
        (pa(0), pa(1), pa(2), pa(3), pa(4), pa(5), pa(6));

    let ept_cap = rdmsr(IA32_VMX_EPT_VPID_CAP);
    // Memory type: write-back when the CPU allows it in EPT, else uncached.
    let mt: u64 = if ept_cap & (1 << 14) != 0 { 6 } else { 0 };
    let put = |table: u64, index: usize, value: u64| {
        ((phys_to_virt(table as PhysAddr) + index * 8) as *mut u64).write_volatile(value)
    };
    const RWX: u64 = 0b111;
    put(pml4, 0, pdpt | RWX);
    put(pdpt, 0, pd | RWX);
    put(pd, 0, pt | RWX);
    put(pt, (GUEST_CODE >> 12) as usize, code | RWX | (mt << 3));
    put(pt, (GUEST_PD >> 12) as usize, guest_pd | RWX | (mt << 3));
    (phys_to_virt(guest_pd as PhysAddr) as *mut u32).write_volatile(0x83);
    core::ptr::copy_nonoverlapping(
        GUEST_BYTES.as_ptr(),
        phys_to_virt(code as PhysAddr) as *mut u8,
        GUEST_BYTES.len(),
    );

    (phys_to_virt(vmcs_pa as PhysAddr) as *mut u32).write_volatile(revision);
    let vmcs_ref: u64 = vmcs_pa;
    let flags: u64;
    core::arch::asm!(
        "vmclear [{p}]",
        "vmptrld [{p}]",
        "pushfq",
        "pop {fl}",
        p = in(reg) &vmcs_ref,
        fl = lateout(reg) flags,
    );
    if flags & VMX_FAIL_FLAGS != 0 {
        return SelftestResult::VmxFailed("vmptrld", 0);
    }

    let r = vmx_setup_and_run(pml4, mt);

    core::arch::asm!("vmclear [{p}]", p = in(reg) &vmcs_ref);
    drop(frames);
    r
}

unsafe fn vmx_setup_and_run(ept_root: u64, mt: u64) -> SelftestResult {
    let host = match vmx_setup(ept_root, mt) {
        Ok(h) => h,
        Err(e) => return e,
    };
    // A host interrupt during the test ends the trip early: take it and go
    // back in (VMRESUME from there).
    let mut r = vmx_enter(&host, false, 0);
    for _ in 0..crate::common::stage2::MAX_TEST_EXITS {
        match r {
            Ok((reason, rax)) if reason & 0xffff == vmcs::EXIT_REASON_EXT_INTR => {
                crate::common::stage2::take_pending_interrupt();
                r = vmx_enter(&host, true, rax);
            }
            _ => break,
        }
    }
    match r {
        Err(e) => e,
        Ok((reason, guest_rax)) => {
            if reason & 0xffff == vmcs::EXIT_REASON_HLT && guest_rax & 0xffff_ffff == 0x1234 {
                SelftestResult::Passed
            } else {
                SelftestResult::WrongExit(reason, guest_rax)
            }
        }
    }
}

/// What a VM exit clobbers of the host and [`vmx_enter`] puts back.
pub(super) struct VmxHost {
    gdtr: DescPtr,
    idtr: DescPtr,
    tr: u16,
    tr_desc: *mut u8,
    tr_limit: u64,
}

/// Fill the current VMCS for the 32-bit paged test guest on `ept_root`.
unsafe fn vmx_setup(ept_root: u64, mt: u64) -> Result<VmxHost, SelftestResult> {
    let true_ctls = rdmsr(IA32_VMX_BASIC) & (1 << 55) != 0;
    let cap = |plain: u32, tru: u32| rdmsr(if true_ctls { tru } else { plain });
    let pin = hwvirt::vmx_adjust(
        vmcs::PIN_EXT_INTR | vmcs::PIN_NMI,
        cap(IA32_VMX_PINBASED_CTLS, IA32_VMX_TRUE_PINBASED_CTLS),
    );
    let proc1 = hwvirt::vmx_adjust(
        vmcs::PROC_HLT | vmcs::PROC_SECONDARY,
        cap(IA32_VMX_PROCBASED_CTLS, IA32_VMX_TRUE_PROCBASED_CTLS),
    );
    let proc2 = hwvirt::vmx_adjust(
        vmcs::PROC2_EPT | vmcs::PROC2_UNRESTRICTED,
        rdmsr(IA32_VMX_PROCBASED_CTLS2),
    );
    let exit = hwvirt::vmx_adjust(
        vmcs::EXIT_HOST_64 | vmcs::EXIT_SAVE_EFER | vmcs::EXIT_LOAD_EFER,
        cap(IA32_VMX_EXIT_CTLS, IA32_VMX_TRUE_EXIT_CTLS),
    );
    let entry = hwvirt::vmx_adjust(
        vmcs::ENTRY_LOAD_EFER,
        cap(IA32_VMX_ENTRY_CTLS, IA32_VMX_TRUE_ENTRY_CTLS),
    );

    let host = vmx_write_host().map_err(|f| SelftestResult::VmxFailed("vmwrite", f))?;

    // Guest CR0/CR4 must sit inside the fixed bits; unrestricted guest
    // frees PE and PG, which this guest sets anyway.
    let fix = |v: u64, f0: u32, f1: u32| (v | rdmsr(f0)) & rdmsr(f1);
    let guest_cr0 = fix(0x8000_0031, IA32_VMX_CR0_FIXED0, IA32_VMX_CR0_FIXED1);
    let guest_cr4 = fix(1 << 4, IA32_VMX_CR4_FIXED0, IA32_VMX_CR4_FIXED1);

    let fields: &[(u64, u64)] = &[
        (vmcs::PIN_CONTROLS, pin as u64),
        (vmcs::PROC_CONTROLS, proc1 as u64),
        (vmcs::PROC_CONTROLS2, proc2 as u64),
        (vmcs::EXIT_CONTROLS, exit as u64),
        (vmcs::ENTRY_CONTROLS, entry as u64),
        (vmcs::EXCEPTION_BITMAP, 0xffff_ffff),
        (vmcs::CR3_TARGET_COUNT, 0),
        (vmcs::EXIT_MSR_STORE_COUNT, 0),
        (vmcs::EXIT_MSR_LOAD_COUNT, 0),
        (vmcs::ENTRY_MSR_LOAD_COUNT, 0),
        (vmcs::ENTRY_INTR_INFO, 0),
        (vmcs::CR0_MASK, 0),
        (vmcs::CR4_MASK, 0),
        (vmcs::CR0_SHADOW, guest_cr0),
        (vmcs::CR4_SHADOW, guest_cr4),
        // EPT: memory type, 4-level walk (3 = levels - 1).
        (vmcs::EPT_POINTER, ept_root | mt | (3 << 3)),
        (vmcs::LINK_POINTER, u64::MAX),
        // Guest: 32-bit flat protected mode with its own paging.
        (vmcs::GUEST_CR0, guest_cr0),
        (vmcs::GUEST_CR3, GUEST_PD),
        (vmcs::GUEST_CR4, guest_cr4),
        (vmcs::GUEST_EFER, 0),
        (vmcs::GUEST_DR7, 0x400),
        (vmcs::GUEST_RSP, 0),
        (vmcs::GUEST_RIP, GUEST_CODE),
        (vmcs::GUEST_RFLAGS, 0x2),
        (vmcs::GUEST_PENDING_DBG, 0),
        (vmcs::GUEST_INTERRUPTIBILITY, 0),
        (vmcs::GUEST_ACTIVITY, 0),
        (vmcs::GUEST_SYSENTER_CS, 0),
        (vmcs::GUEST_SYSENTER_ESP, 0),
        (vmcs::GUEST_SYSENTER_EIP, 0),
        (vmcs::GUEST_GDTR_BASE, 0),
        (vmcs::GUEST_GDTR_LIMIT, 0xffff),
        (vmcs::GUEST_IDTR_BASE, 0),
        (vmcs::GUEST_IDTR_LIMIT, 0xffff),
    ];
    for &(f, v) in fields {
        if vmwrite(f, v).is_err() {
            return Err(SelftestResult::VmxFailed("vmwrite", f));
        }
    }
    // ES CS SS DS FS GS LDTR TR: selector, limit, access rights, base 0.
    // Access rights: access byte | D/B (bit 14) | G (bit 15); bit 16 =
    // unusable.
    let segs: [(u64, u64, u64); 8] = [
        (0x10, 0xffff_ffff, 0xc093),
        (0x08, 0xffff_ffff, 0xc09b),
        (0x10, 0xffff_ffff, 0xc093),
        (0x10, 0xffff_ffff, 0xc093),
        (0x10, 0xffff_ffff, 0xc093),
        (0x10, 0xffff_ffff, 0xc093),
        (0, 0, 1 << 16),
        (0x18, 0x67, 0x8b),
    ];
    for (i, &(s, limit, ar)) in segs.iter().enumerate() {
        let i = i as u64 * 2;
        for (f, v) in [
            (vmcs::GUEST_ES_SEL + i, s),
            (vmcs::GUEST_ES_LIMIT + i, limit),
            (vmcs::GUEST_ES_AR + i, ar),
            (vmcs::GUEST_ES_BASE + i, 0),
        ] {
            if vmwrite(f, v).is_err() {
                return Err(SelftestResult::VmxFailed("vmwrite", f));
            }
        }
    }

    Ok(host)
}

/// Write this CPU's host state into the current VMCS, all of it but
/// HOST_RSP and HOST_RIP, and return what a VM exit leaves wrong for
/// [`vmx_restore_host`].
pub(super) unsafe fn vmx_write_host() -> Result<VmxHost, u64> {
    // Host state: what this CPU runs with right now.
    let mut gdtr = DescPtr { limit: 0, base: 0 };
    let mut idtr = DescPtr { limit: 0, base: 0 };
    core::arch::asm!("sgdt [{}]", in(reg) &mut gdtr, options(nostack));
    core::arch::asm!("sidt [{}]", in(reg) &mut idtr, options(nostack));
    let (cs, ss, ds, es, fs, gs, tr): (u16, u16, u16, u16, u16, u16, u16);
    core::arch::asm!(
        "mov {0:x}, cs", "mov {1:x}, ss", "mov {2:x}, ds", "mov {3:x}, es",
        "mov {4:x}, fs", "mov {5:x}, gs", "str {6:x}",
        out(reg) cs, out(reg) ss, out(reg) ds, out(reg) es,
        out(reg) fs, out(reg) gs, out(reg) tr,
        options(nomem, nostack),
    );
    let gdt_base = gdtr.base;
    let tr_desc = (gdt_base + (tr as u64 & !7)) as *mut u8;
    let tr_base = (tr_desc.add(2) as *const u16).read_unaligned() as u64
        | (tr_desc.add(4).read() as u64) << 16
        | (tr_desc.add(7).read() as u64) << 24
        | ((tr_desc.add(8) as *const u32).read_unaligned() as u64) << 32;
    let tr_limit = (tr_desc as *const u16).read_unaligned() as u64
        | ((tr_desc.add(6).read() & 0xf) as u64) << 16;
    let (cr0, cr3, cr4): (u64, u64, u64);
    core::arch::asm!(
        "mov {}, cr0", "mov {}, cr3", "mov {}, cr4",
        out(reg) cr0, out(reg) cr3, out(reg) cr4,
        options(nomem, nostack),
    );

    let sel = |s: u16| (s & !7) as u64;
    for (f, v) in [
        (vmcs::HOST_CR0, cr0),
        (vmcs::HOST_CR3, cr3),
        (vmcs::HOST_CR4, cr4),
        (vmcs::HOST_CS_SEL, sel(cs)),
        (vmcs::HOST_SS_SEL, sel(ss)),
        (vmcs::HOST_DS_SEL, sel(ds)),
        (vmcs::HOST_ES_SEL, sel(es)),
        (vmcs::HOST_FS_SEL, sel(fs)),
        (vmcs::HOST_GS_SEL, sel(gs)),
        (vmcs::HOST_TR_SEL, sel(tr)),
        (vmcs::HOST_FS_BASE, rdmsr(IA32_FS_BASE)),
        (vmcs::HOST_GS_BASE, rdmsr(IA32_GS_BASE)),
        (vmcs::HOST_TR_BASE, tr_base),
        (vmcs::HOST_GDTR_BASE, gdtr.base),
        (vmcs::HOST_IDTR_BASE, idtr.base),
        (vmcs::HOST_SYSENTER_CS, rdmsr(IA32_SYSENTER_CS)),
        (vmcs::HOST_SYSENTER_ESP, rdmsr(IA32_SYSENTER_ESP)),
        (vmcs::HOST_SYSENTER_EIP, rdmsr(IA32_SYSENTER_EIP)),
        (vmcs::HOST_EFER, rdmsr(IA32_EFER)),
    ] {
        vmwrite(f, v)?;
    }
    Ok(VmxHost {
        gdtr,
        idtr,
        tr,
        tr_desc,
        tr_limit,
    })
}

/// Put back what a VM exit leaves wrong: GDTR/IDTR limits (0xffff) and the
/// TR limit (0x67; this kernel's TSS carries an I/O bitmap past it: clear
/// the busy bit, then reload TR).
pub(super) unsafe fn vmx_restore_host(host: &VmxHost) {
    core::arch::asm!("lgdt [{}]", in(reg) &host.gdtr, options(nostack));
    core::arch::asm!("lidt [{}]", in(reg) &host.idtr, options(nostack));
    if host.tr_limit > 0x67 {
        let access = host.tr_desc.add(5);
        access.write(access.read() & !0x02);
        core::arch::asm!("ltr {0:x}", in(reg) host.tr, options(nostack));
    }
}

/// Enter the guest of the current VMCS (`VMLAUNCH` the first time, then
/// `VMRESUME`) with `rax`, and return the exit reason and the guest's RAX.
///
/// HOST_RSP/HOST_RIP are written right here so the exit lands on label 2
/// with this exact stack. VMX restores RSP/RIP and the host state of the
/// VMCS, not the other registers: the test guest touches RAX only.
unsafe fn vmx_enter(
    host: &VmxHost,
    launched: bool,
    rax: u64,
) -> Result<(u64, u64), SelftestResult> {
    let failed: u64;
    let guest_rax: u64;
    core::arch::asm!(
        "lea {t}, [rip + 2f]",
        "vmwrite {frip}, {t}",
        "vmwrite {frsp}, rsp",
        "test {l}, {l}",
        "jnz 4f",
        "vmlaunch",
        "jmp 5f",
        "4:",
        "vmresume",
        "5:",
        "mov {t}, 1",
        "jmp 3f",
        "2:",
        "xor {t}, {t}",
        "3:",
        t = out(reg) failed,
        l = in(reg) launched as u64,
        frip = in(reg) vmcs::HOST_RIP,
        frsp = in(reg) vmcs::HOST_RSP,
        inout("rax") rax => guest_rax,
    );

    vmx_restore_host(host);

    if failed != 0 {
        return Err(SelftestResult::VmxFailed(
            if launched { "vmresume" } else { "vmlaunch" },
            vmx_insn_error(),
        ));
    }
    Ok((vmread(vmcs::EXIT_REASON), guest_rax))
}

// ------------------------------------------------------------------------
// Phase 2: a guest whose memory is a second-stage table built by a VMAR.

/// The second-stage format of this machine, or `None` without VT-x / AMD-V
/// (or with `kvm=off`).
pub fn stage2_format() -> Option<Stage2Format> {
    match support() {
        Ok(HwVirt::Vmx { .. }) => Some(Stage2Format::Ept4),
        Ok(HwVirt::Svm { .. }) => Some(Stage2Format::Npt4),
        Err(_) => None,
    }
}

/// EPT probe (`kvm.eptprobe`, temporary): how the VT-x test guest flushes.
/// 0 = as normal (INVEPT of the CPU's best type when `GuestTlb` says so),
/// 1 = never, 2 = all-context when due, 3 = single then all-context when
/// due, 4 = INVEPT on every entry.
pub static PROBE_MODE: AtomicU8 = AtomicU8::new(0);
pub static PROBE_ENTRIES: AtomicU64 = AtomicU64::new(0);
pub static PROBE_FLUSHES: AtomicU64 = AtomicU64::new(0);
pub static PROBE_INVEPTS: AtomicU64 = AtomicU64::new(0);
pub static PROBE_INVEPT_FAILS: AtomicU64 = AtomicU64::new(0);
/// Mode 6 (VPID 1 + INVVPID all-context when due) got VPID.
pub static PROBE_VPID_ON: AtomicU64 = AtomicU64::new(0);

/// IA32_VMX_EPT_VPID_CAP, for the probe's report.
pub fn probe_ept_cap() -> u64 {
    match support() {
        Ok(HwVirt::Vmx { .. }) => rdmsr(IA32_VMX_EPT_VPID_CAP),
        _ => 0,
    }
}

/// The memory test guest (`zircon_object::hypervisor::selftest`): 32-bit
/// paged code at 0x1000 that loads the word at 0x3000 into EAX and halts,
/// its page directory (one 4 MiB identity page) at 0x2000.
pub const TEST_GUEST: TestGuest = TestGuest {
    // mov eax, [0x3000]; hlt
    code: &[0xa1, 0x00, 0x30, 0x00, 0x00, 0xf4],
    code_gpa: GUEST_CODE as usize,
    data_gpa: 0x3000,
    aux: Some((GUEST_PD as usize, &[0x83, 0, 0, 0])),
};

/// Run [`TEST_GUEST`] on the second-stage table `root` until it halts, and
/// return the EAX it halted with. Every second-stage fault goes to
/// `on_fault(guest-physical address, access)`, which maps the page (or
/// returns `false` to give up); the guest then retries the access.
///
/// The guest stays on this CPU from start to end (the caller runs it before
/// the scheduler starts, or pinned), so the VMCS is loaded once.
pub fn run_test_guest(
    root: PhysAddr,
    tlb: &GuestTlb,
    on_fault: &mut dyn FnMut(usize, MMUFlags) -> bool,
) -> Result<u64, GuestRunError> {
    let v = x86_64::instructions::interrupts::without_interrupts(enable_this_cpu)
        .map_err(|_| GuestRunError::Unsupported)?;
    let frame = PhysFrame::new_zero().ok_or(GuestRunError::NoMemory)?;
    let page = frame.paddr() as u64;
    match v {
        HwVirt::Svm { .. } => unsafe { svm_run_test(page, root as u64, tlb, on_fault) },
        HwVirt::Vmx { revision, .. } => unsafe {
            vmx_run_test(page, revision, root as u64, tlb, on_fault)
        },
    }
}

/// A second-stage fault's access, from bits that say write and fetch.
fn access(write: bool, fetch: bool) -> MMUFlags {
    if write {
        MMUFlags::WRITE | MMUFlags::READ
    } else if fetch {
        MMUFlags::EXECUTE
    } else {
        MMUFlags::READ
    }
}

unsafe fn svm_run_test(
    vmcb_pa: u64,
    root: u64,
    tlb: &GuestTlb,
    on_fault: &mut dyn FnMut(usize, MMUFlags) -> bool,
) -> Result<u64, GuestRunError> {
    svm_vmcb_setup(vmcb_pa, root);
    let base = phys_to_virt(vmcb_pa as PhysAddr);
    let r64 = |off: usize| ((base + off) as *const u64).read_volatile();
    run_test_loop(root as PhysAddr, tlb, on_fault, |flush| {
        svm_enter(vmcb_pa, flush);
        Ok(match r64(vmcb::EXITCODE) {
            vmcb::EXIT_HLT => TestExit::Done(r64(vmcb::RAX)),
            vmcb::EXIT_INTR | vmcb::EXIT_NMI => TestExit::Interrupt,
            vmcb::EXIT_NPF => {
                let err = r64(vmcb::EXITINFO1);
                TestExit::Fault(
                    r64(vmcb::EXITINFO2) as usize,
                    access(err & 2 != 0, err & 16 != 0),
                )
            }
            code => TestExit::Other(code, r64(vmcb::EXITINFO1)),
        })
    })
}

fn hw(e: SelftestResult) -> GuestRunError {
    match e {
        SelftestResult::VmxFailed(step, code) => GuestRunError::Hw(step, code),
        SelftestResult::NoMemory => GuestRunError::NoMemory,
        SelftestResult::WrongExit(a, b) => GuestRunError::Exit(a, b),
        _ => GuestRunError::Hw("vmx", 0),
    }
}

unsafe fn vmx_run_test(
    vmcs_pa: u64,
    revision: u32,
    root: u64,
    tlb: &GuestTlb,
    on_fault: &mut dyn FnMut(usize, MMUFlags) -> bool,
) -> Result<u64, GuestRunError> {
    let ept_cap = rdmsr(IA32_VMX_EPT_VPID_CAP);
    let mt: u64 = if ept_cap & (1 << 14) != 0 { 6 } else { 0 };
    let eptp = root | mt | (3 << 3);
    // INVEPT: single-context when the CPU has it, else all contexts.
    let invept_type: u64 = if ept_cap & (1 << 25) != 0 { 1 } else { 2 };
    let vmcs_ref: u64 = vmcs_pa;

    let host = x86_64::instructions::interrupts::without_interrupts(|| {
        (phys_to_virt(vmcs_pa as PhysAddr) as *mut u32).write_volatile(revision);
        let flags: u64;
        core::arch::asm!(
            "vmclear [{p}]",
            "vmptrld [{p}]",
            "pushfq",
            "pop {fl}",
            p = in(reg) &vmcs_ref,
            fl = lateout(reg) flags,
        );
        if flags & VMX_FAIL_FLAGS != 0 {
            return Err(GuestRunError::Hw("vmptrld", 0));
        }
        let h = vmx_setup(root, mt).map_err(hw)?;
        if PROBE_MODE.load(Ordering::Relaxed) == 6 {
            let allowed = (rdmsr(IA32_VMX_PROCBASED_CTLS2) >> 32) as u32;
            if allowed & (1 << 5) != 0 {
                let p2 = vmread(vmcs::PROC_CONTROLS2) | (1 << 5);
                vmwrite(vmcs::PROC_CONTROLS2, p2).map_err(|f| GuestRunError::Hw("vmwrite", f))?;
                vmwrite(0x0000, 1).map_err(|f| GuestRunError::Hw("vmwrite", f))?;
                PROBE_VPID_ON.store(1, Ordering::Relaxed);
            } else {
                PROBE_VPID_ON.store(0, Ordering::Relaxed);
            }
        }
        Ok(h)
    })?;
    let mut launched = false;
    let mut rax = 0u64;
    let r = run_test_loop(root as PhysAddr, tlb, on_fault, |flush| {
        PROBE_ENTRIES.fetch_add(1, Ordering::Relaxed);
        let mode = PROBE_MODE.load(Ordering::Relaxed);
        if flush {
            PROBE_FLUSHES.fetch_add(1, Ordering::Relaxed);
        }
        let desc: [u64; 2] = [eptp, 0];
        let mut types: [u64; 2] = [0, 0];
        match mode {
            0 if flush => types[0] = invept_type,
            1 => {}
            2 if flush => types[0] = 2,
            3 if flush => types = [1, 2],
            4 => types[0] = invept_type,
            5 | 6 if flush => types[0] = invept_type,
            _ => {}
        }
        if mode == 6 && flush && PROBE_VPID_ON.load(Ordering::Relaxed) != 0 {
            // INVVPID all-context (type 2): linear and combined mappings.
            let vdesc: [u64; 2] = [1, 0];
            let fl: u64;
            core::arch::asm!(
                "invvpid {t}, [{d}]",
                "pushfq",
                "pop {fl}",
                t = in(reg) 2u64,
                d = in(reg) &vdesc,
                fl = lateout(reg) fl,
            );
            PROBE_INVEPTS.fetch_add(100, Ordering::Relaxed);
            if fl & VMX_FAIL_FLAGS != 0 {
                PROBE_INVEPT_FAILS.fetch_add(100, Ordering::Relaxed);
            }
        }
        for t in types.iter().copied().filter(|&t| t != 0) {
            let fl: u64;
            core::arch::asm!(
                "invept {t}, [{d}]",
                "pushfq",
                "pop {fl}",
                t = in(reg) t,
                d = in(reg) &desc,
                fl = lateout(reg) fl,
            );
            PROBE_INVEPTS.fetch_add(1, Ordering::Relaxed);
            if fl & VMX_FAIL_FLAGS != 0 {
                PROBE_INVEPT_FAILS.fetch_add(1, Ordering::Relaxed);
            }
        }
        let (reason, guest_rax) = vmx_enter(&host, launched, rax).map_err(hw)?;
        launched = true;
        rax = guest_rax;
        Ok(match reason & 0xffff {
            vmcs::EXIT_REASON_HLT => TestExit::Done(rax),
            vmcs::EXIT_REASON_EXT_INTR => TestExit::Interrupt,
            vmcs::EXIT_REASON_EPT_VIOLATION => {
                let q = vmread(vmcs::EXIT_QUALIFICATION);
                TestExit::Fault(
                    vmread(vmcs::GUEST_PHYS_ADDR) as usize,
                    access(q & 2 != 0, q & 4 != 0),
                )
            }
            _ => TestExit::Other(reason, vmread(vmcs::EXIT_QUALIFICATION)),
        })
    });
    core::arch::asm!("vmclear [{p}]", p = in(reg) &vmcs_ref);
    r
}
