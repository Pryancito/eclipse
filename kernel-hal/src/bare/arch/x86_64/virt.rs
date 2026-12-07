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
//! with the right value. Only the AMD side has a guest yet: QEMU's TCG
//! emulates SVM with nested paging, so it can be tested without hardware;
//! the Intel guest comes with the VMCS code of the next step.

use core::sync::atomic::{AtomicU64, AtomicU8, Ordering};

use x86_64::registers::control::{Cr4, Cr4Flags};
use x86_64::registers::model_specific::Msr;

use crate::common::cpu_topology::{percpu_slot, PERCPU_SLOTS};
use crate::common::hwvirt::{self, HwVirt, NoHwVirt};
use crate::mem::{phys_to_virt, PhysFrame};
use crate::PhysAddr;

const IA32_FEATURE_CONTROL: u32 = 0x3a;
const IA32_VMX_BASIC: u32 = 0x480;
const IA32_VMX_PROCBASED_CTLS: u32 = 0x482;
const IA32_VMX_PROCBASED_CTLS2: u32 = 0x48b;
const IA32_VMX_CR0_FIXED0: u32 = 0x486;
const IA32_VMX_CR0_FIXED1: u32 = 0x487;
const IA32_VMX_CR4_FIXED0: u32 = 0x488;
const IA32_VMX_CR4_FIXED1: u32 = 0x489;
const IA32_EFER: u32 = 0xc000_0080;
const EFER_SVME: u64 = 1 << 12;
const VM_CR: u32 = 0xc001_0114;
const VM_HSAVE_PA: u32 = 0xc001_0117;

fn rdmsr(msr: u32) -> u64 {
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
    let cr0: u64;
    core::arch::asm!("mov {}, cr0", out(reg) cr0, options(nomem, nostack));
    let (f0, f1) = (rdmsr(IA32_VMX_CR0_FIXED0), rdmsr(IA32_VMX_CR0_FIXED1));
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
    /// No guest for this extension yet (Intel, until the VMCS step).
    NotYet,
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
            HwVirt::Vmx { .. } => SelftestResult::NotYet,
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

    pub const EXIT_HLT: u64 = 0x78;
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

    let base = phys_to_virt(vmcb_pa as PhysAddr);
    let w32 = |off: usize, v: u32| ((base + off) as *mut u32).write_volatile(v);
    let w64 = |off: usize, v: u64| ((base + off) as *mut u64).write_volatile(v);
    let r64 = |off: usize| ((base + off) as *const u64).read_volatile();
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
    ((base + vmcb::TLB_CONTROL) as *mut u8).write_volatile(1); // flush everything
    w64(vmcb::NP_ENABLE, 1);
    w64(vmcb::N_CR3, pml4);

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

    // Host FS/GS/TR/LDTR and the syscall MSRs stay loaded: without VMLOAD the
    // guest never gets its own, and this guest touches none of them. GIF is
    // cleared around VMRUN so no host interrupt lands between the two.
    core::arch::asm!(
        "clgi",
        "vmrun rax",
        "stgi",
        in("rax") vmcb_pa,
        clobber_abi("C"),
    );

    let exit = r64(vmcb::EXITCODE);
    let rax = r64(vmcb::RAX);
    drop(frames);
    if exit == vmcb::EXIT_HLT && rax & 0xffff_ffff == 0x1234 {
        SelftestResult::Passed
    } else {
        SelftestResult::WrongExit(exit, rax)
    }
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
