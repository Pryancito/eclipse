//! The aarch64 half of `/dev/kvm`: `KVM_ARM_VCPU_INIT`, `KVM_IRQ_LINE`,
//! PSCI, and the guest's GIC: either user space's, which gets the virtual
//! timer's output (`KVM_CAP_ARM_USER_IRQ`), or the kernel's
//! (`KVM_CREATE_DEVICE` of a `KVM_DEV_TYPE_ARM_VGIC_V2`), as Linux's vgic:
//! the distributor emulated here ([`crate::fs::vgic_v2`]) and the CPU
//! interface the GIC's own virtual one, fed through the list registers
//! (`kernel_hal::vcpu::vgic`).

use super::*;
use crate::fs::vgic_v2::{self, Dist};
use kernel_hal::vcpu as hal;
use kernel_hal::vcpu::vgic as hw_vgic;
use kernel_hal::MMUFlags;

/// What the generic code keeps for aarch64 per vCPU.
#[derive(Debug, Default)]
pub(super) struct State {
    /// `kvm_run.s.regs.device_irq_level` as user space last heard it:
    /// bit 0 the virtual timer.
    reported: u64,
}

/// `KVM_ARM_TARGET_GENERIC_V8`.
const TARGET_GENERIC_V8: u32 = 5;
/// `KVM_ARM_VCPU_POWER_OFF`, `KVM_ARM_VCPU_PSCI_0_2` (feature bits).
const FEATURE_POWER_OFF: u32 = 1 << 0;
const FEATURE_PSCI_0_2: u32 = 1 << 2;
/// `KVM_ARM_DEV_EL1_VTIMER`.
const DEV_VTIMER: u64 = 1 << 0;
/// The guest-physical address bits a VM has (`KVM_CAP_ARM_VM_IPA_SIZE`):
/// the stage-2 tables are 3-level from level 1 (`Stage2Format::ArmL1`).
const IPA_BITS: usize = 39;

/// Line bits of [`VcpuFd::lines`].
const LINE_IRQ: u64 = 1 << 0;
const LINE_FIQ: u64 = 1 << 1;

pub(super) fn check_extension(cap: usize) -> usize {
    match cap {
        // IRQCHIP, DEVICE_CTRL: the in-kernel GICv2, where the host GIC can
        // give guests a virtual CPU interface.
        0 | 89 => hw_vgic::available() as usize,
        // IRQFD: QEMU will not have the in-kernel GIC without it.
        32 => hw_vgic::available() as usize,
        87 => 1,         // ARM_PSCI
        102 => 1,        // ARM_PSCI_0_2
        144 => 1,        // ARM_USER_IRQ
        165 => IPA_BITS, // ARM_VM_IPA_SIZE
        _ => 0,
    }
}

/// `KVM_CREATE_VM`'s type: `KVM_VM_TYPE_ARM_IPA_SIZE(n)` in the low byte
/// (0: the default, 40 bits on Linux; the guest's RAM still has to fit in
/// [`IPA_BITS`], which QEMU checks against the capability).
pub(super) fn vm_type_ok(kind: usize) -> bool {
    let ipa = kind & 0xff;
    kind & !0xff == 0 && (ipa == 0 || (32..=IPA_BITS).contains(&ipa))
}

/// Every vCPU starts on unless `KVM_ARM_VCPU_INIT` says `POWER_OFF`.
pub(super) fn starts_on(_id: u32) -> bool {
    true
}

/// `KVM_IRQ_LINE`: `irq` = type << 24 | vcpu << 16 | number (and vcpu2
/// << 28 for vCPUs above 255). Only type CPU (the IRQ and FIQ inputs):
/// there is no in-kernel GIC for SPIs and PPIs.
pub(super) fn irq_line(vm: &VmFd, irq: u32, level: bool) -> LxResult<usize> {
    let kind = (irq >> 24) & 0xf;
    let vcpu = ((irq >> 16) & 0xff) | (((irq >> 28) & 0xf) << 8);
    let num = irq & 0xffff;
    if let Some(chip) = vm.chip.lock().clone() {
        return chip_irq_line(vm, &chip, kind, vcpu, num, level);
    }
    if kind != 0 {
        return Err(LxError::ENXIO);
    }
    let mask = match num {
        0 => LINE_IRQ,
        1 => LINE_FIQ,
        _ => return Err(LxError::EINVAL),
    };
    let v = vm
        .vcpus()
        .into_iter()
        .find(|v| v.id == vcpu)
        .ok_or(LxError::EINVAL)?;
    v.set_lines(mask, level);
    Ok(0)
}

pub(super) fn vm_ioctl(_vm: &VmFd, cmd: u32, arg: usize) -> LxResult<usize> {
    match cmd {
        ioc::ARM_PREFERRED_TARGET => {
            let mut init = [0u32; 8];
            init[0] = TARGET_GENERIC_V8;
            UserOutPtr::<[u32; 8]>::from(arg).write(init)?;
            Ok(0)
        }
        _ => Err(LxError::ENOTTY),
    }
}

pub(super) fn vcpu_ioctl(v: &VcpuFd, cmd: u32, arg: usize) -> LxResult<usize> {
    match cmd {
        ioc::ARM_VCPU_INIT => {
            let init: [u32; 8] = UserInPtr::<[u32; 8]>::from(arg).read()?;
            if init[0] != TARGET_GENERIC_V8
                || init[1] & !(FEATURE_POWER_OFF | FEATURE_PSCI_0_2) != 0
                || init[2..].iter().any(|&f| f != 0)
            {
                return Err(LxError::EINVAL);
            }
            v.with(|st| {
                st.hw.reset();
                st.pending = Pending::None;
                st.arch = State::default();
                Ok(())
            })?;
            let mut p = v.power.lock();
            p.on = init[1] & FEATURE_POWER_OFF == 0;
            p.start = None;
            Ok(0)
        }
        _ => Err(LxError::ENOTTY),
    }
}

/// `KVM_REG_ARM_TIMER_CNT` as a `KVM_{GET,SET}_ONE_REG` id.
const TIMER_CNT_ID: u64 =
    hal::REG_ARM64 | hal::REG_SIZE_U64 | hal::REG_SYSREG | hal::REG_TIMER_CNT as u64;

/// This vCPU takes the VM's counter offset, if one was set: Linux keeps
/// the virtual counter VM-wide, so every vCPU reads the same time.
fn sync_counter(v: &VcpuFd, st: &mut VcpuState) {
    if let Some(off) = *v.vm.counter_off.lock() {
        if st.hw.cntvoff() != off {
            st.hw.set_cntvoff(off);
        }
    }
}

pub(super) fn get_reg(v: &VcpuFd, st: &mut VcpuState, id: u64) -> Option<Vec<u8>> {
    sync_counter(v, st);
    st.hw.get_one_reg(id)
}

pub(super) fn set_reg(v: &VcpuFd, st: &mut VcpuState, id: u64, bytes: &[u8]) -> bool {
    if id != TIMER_CNT_ID {
        return st.hw.set_one_reg(id, bytes);
    }
    let mut off = v.vm.counter_off.lock();
    if !st.hw.set_one_reg(id, bytes) {
        return false;
    }
    *off = Some(st.hw.cntvoff());
    true
}

pub(super) fn reg_list() -> Vec<u64> {
    Vcpu::reg_list()
}

/// PSCI CPU_ON reached this vCPU: reset, then `pc` with x0 = `context`.
pub(super) fn start(_v: &VcpuFd, st: &mut VcpuState, pc: u64, context: u64) {
    st.hw.reset();
    st.hw.set_pc(pc);
    st.hw.set_x(0, context);
}

/// Before an entry: the interrupt lines in, and the timer: its output to
/// user space when it changed (`Some(Step::Intr)`).
pub(super) fn before_entry(v: &VcpuFd, st: &mut VcpuState) -> LxResult<Option<Step>> {
    sync_counter(v, st);
    if let Some(chip) = v.vm.chip.lock().clone() {
        chip_before_entry(v, &chip, st)?;
        return Ok(None);
    }
    let lines = v.lines.load(Ordering::SeqCst);
    st.hw
        .set_lines(lines & LINE_IRQ != 0, lines & LINE_FIQ != 0);
    let level = timer_output(v, st);
    if level != st.arch.reported {
        st.arch.reported = level;
        return Ok(Some(Step::Intr));
    }
    Ok(None)
}

/// The timer's output now (as `device_irq_level` bits), with the host
/// timer armed for its next expiry.
fn timer_output(v: &VcpuFd, st: &VcpuState) -> u64 {
    let level = if st.hw.vtimer_level() { DEV_VTIMER } else { 0 };
    let (ctl, cval, off) = st.hw.vtimer();
    let deadline = (ctl & 1 != 0 && ctl & 2 == 0 && level == 0).then(|| {
        let ticks = cval.saturating_sub(hal::counter().wrapping_sub(off));
        let hz = hal::counter_hz().max(1);
        now_ns().saturating_add((ticks as u128 * 1_000_000_000 / hz as u128) as u64)
    });
    v.arm_timer(deadline);
    level
}

/// WFI: whether it ends now (an interrupt input is up, or the timer's
/// output changed and user space must hear of it). Arms the host timer
/// for the sleep.
pub(super) fn wake_pending(v: &VcpuFd, st: &mut VcpuState) -> bool {
    if let Some(chip) = v.vm.chip.lock().clone() {
        return chip_wake_pending(v, &chip, st);
    }
    if v.lines.load(Ordering::SeqCst) & (LINE_IRQ | LINE_FIQ) != 0 {
        return true;
    }
    timer_output(v, st) != st.arch.reported
}

/// What the generic code does not handle: HVC / SMC (PSCI and SMCCC).
pub(super) fn step(v: &VcpuFd, st: &mut VcpuState, exit: Exit) -> LxResult<Step> {
    match exit {
        Exit::Hypercall { imm, .. } => {
            if imm != 0 {
                st.hw.set_x(0, NOT_SUPPORTED as u64);
                return Ok(Step::Again);
            }
            psci(v, st)
        }
        _ => Ok(Step::Again),
    }
}

pub(super) fn hypercall_return(_v: &VcpuFd, _st: &mut VcpuState) -> LxResult {
    Ok(())
}

/// What every exit carries: the timer's output.
pub(super) fn fill_common(v: &VcpuFd, st: &mut VcpuState) -> LxResult {
    v.put64(run::SYNC_REGS, st.arch.reported)
}

/// PSCI return codes.
const NOT_SUPPORTED: i64 = -1;
const INVALID_PARAMETERS: i64 = -2;
const ALREADY_ON: i64 = -4;

/// PSCI 1.0 and SMCCC 1.1 function ids (SMC32 and SMC64 forms).
mod fid {
    pub const PSCI_VERSION: u32 = 0x8400_0000;
    pub const CPU_SUSPEND: u32 = 0x8400_0001;
    pub const CPU_OFF: u32 = 0x8400_0002;
    pub const CPU_ON: u32 = 0x8400_0003;
    pub const AFFINITY_INFO: u32 = 0x8400_0004;
    pub const MIGRATE_INFO_TYPE: u32 = 0x8400_0006;
    pub const SYSTEM_OFF: u32 = 0x8400_0008;
    pub const SYSTEM_RESET: u32 = 0x8400_0009;
    pub const PSCI_FEATURES: u32 = 0x8400_000a;
    pub const SMC64: u32 = 0x4000_0000;
    pub const SMCCC_VERSION: u32 = 0x8000_0000;
    pub const SMCCC_ARCH_FEATURES: u32 = 0x8000_0001;
}

/// The PSCI functions answered here.
fn psci_supported(f: u32) -> bool {
    use fid::*;
    matches!(
        f & !SMC64,
        PSCI_VERSION
            | CPU_SUSPEND
            | CPU_OFF
            | CPU_ON
            | AFFINITY_INFO
            | MIGRATE_INFO_TYPE
            | SYSTEM_OFF
            | SYSTEM_RESET
            | PSCI_FEATURES
    ) || f == SMCCC_VERSION
}

/// The vCPU whose MPIDR is `target`.
fn by_mpidr(v: &VcpuFd, target: u64) -> Option<Arc<VcpuFd>> {
    let aff = target & 0xff_00ff_ffff;
    v.vm.vcpus()
        .into_iter()
        .find(|o| hal::mpidr_of(o.id) & 0xff_00ff_ffff == aff)
}

fn psci(v: &VcpuFd, st: &mut VcpuState) -> LxResult<Step> {
    use fid::*;
    let f = st.hw.x(0) as u32;
    let (a1, a2, a3) = (st.hw.x(1), st.hw.x(2), st.hw.x(3));
    let ret: i64 = match f & !SMC64 {
        PSCI_VERSION if f == PSCI_VERSION => hal::PSCI_VERSION as i64,
        CPU_SUSPEND => {
            // A power-down state is allowed to come back like a WFI.
            st.hw.set_x(0, 0);
            return Ok(Step::Halt);
        }
        CPU_OFF if f == CPU_OFF => {
            v.power.lock().on = false;
            return Ok(Step::Again);
        }
        CPU_ON => match by_mpidr(v, a1) {
            None => INVALID_PARAMETERS,
            Some(o) => {
                if o.power_on(a2, a3) {
                    0
                } else {
                    ALREADY_ON
                }
            }
        },
        AFFINITY_INFO => {
            if a2 != 0 {
                INVALID_PARAMETERS
            } else {
                match by_mpidr(v, a1) {
                    None => INVALID_PARAMETERS,
                    Some(o) => (!o.powered()) as i64,
                }
            }
        }
        // No trusted OS that would need migrating.
        MIGRATE_INFO_TYPE if f == MIGRATE_INFO_TYPE => 2,
        SYSTEM_OFF if f == SYSTEM_OFF => return v.system_event(run::SYSTEM_EVENT_SHUTDOWN),
        SYSTEM_RESET if f == SYSTEM_RESET => return v.system_event(run::SYSTEM_EVENT_RESET),
        PSCI_FEATURES if f == PSCI_FEATURES => {
            if psci_supported(a1 as u32) {
                0
            } else {
                NOT_SUPPORTED
            }
        }
        _ if f == SMCCC_VERSION => 0x1_0001,
        _ if f == SMCCC_ARCH_FEATURES => NOT_SUPPORTED,
        _ => NOT_SUPPORTED,
    };
    st.hw.set_x(0, ret as u64);
    Ok(Step::Again)
}

// ------------------------------------------------- the in-kernel GICv2

/// `KVM_DEV_TYPE_ARM_VGIC_V2`.
const DEV_VGIC_V2: u32 = 5;
/// `KVM_CREATE_DEVICE_TEST`.
const CREATE_DEVICE_TEST: u32 = 1;
/// `KVM_DEV_ARM_VGIC_GRP_*`.
mod grp {
    pub const ADDR: u32 = 0;
    pub const DIST_REGS: u32 = 1;
    pub const CPU_REGS: u32 = 2;
    pub const NR_IRQS: u32 = 3;
    pub const CTRL: u32 = 4;
}
/// `KVM_VGIC_V2_ADDR_TYPE_DIST` / `_CPU`.
const ADDR_DIST: u64 = 0;
const ADDR_CPU: u64 = 1;
/// `KVM_DEV_ARM_VGIC_CTRL_INIT`.
const CTRL_INIT: u64 = 0;
/// The distributor's page and the CPU interface's two.
const DIST_SIZE: u64 = 0x1000;
const CPU_SIZE: usize = 0x2000;
/// Linux's `VGIC_NR_IRQS_LEGACY`: the interrupt ids when user space sets none.
const NR_IRQS_DEFAULT: u32 = 256;
/// The virtual timer's PPI.
const VTIMER_PPI: u32 = 27;
/// `KVM_ARM_IRQ_TYPE_SPI` / `_PPI` of `KVM_IRQ_LINE`.
const IRQ_TYPE_SPI: u32 = 1;
const IRQ_TYPE_PPI: u32 = 2;

/// One VM's in-kernel GIC.
pub(super) struct Chip {
    s: Mutex<ChipState>,
}

#[derive(Default)]
struct ChipState {
    /// `KVM_DEV_ARM_VGIC_GRP_NR_IRQS`; 0 until set.
    nr_irqs: u32,
    dist_base: Option<u64>,
    cpu_base: Option<u64>,
    /// Once `KVM_DEV_ARM_VGIC_CTRL_INIT` (or the first register access).
    dist: Option<Dist>,
    /// The virtual CPU interface is mapped at `cpu_base`.
    mapped: bool,
}

/// The device's descriptor.
pub struct ChipFd {
    base: KObjectBase,
    pub(super) flags: Mutex<OpenFlags>,
    vm: Arc<VmFd>,
    chip: Arc<Chip>,
}

impl_kobject!(ChipFd);

pub(super) fn create_device(vm: &Arc<VmFd>, arg: usize) -> LxResult<Option<Arc<dyn FileLike>>> {
    // `struct kvm_create_device { u32 type; u32 fd; u32 flags; }`
    let d: [u32; 3] = UserInPtr::<[u32; 3]>::from(arg).read()?;
    if d[0] != DEV_VGIC_V2 || !hw_vgic::available() {
        return Err(LxError::ENODEV);
    }
    if d[2] & !CREATE_DEVICE_TEST != 0 {
        return Err(LxError::EINVAL);
    }
    if d[2] & CREATE_DEVICE_TEST != 0 {
        return Ok(None);
    }
    let mut slot = vm.chip.lock();
    if slot.is_some() {
        return Err(LxError::EEXIST);
    }
    let chip = Arc::new(Chip {
        s: Mutex::new(ChipState::default()),
    });
    *slot = Some(chip.clone());
    Ok(Some(Arc::new(ChipFd {
        base: KObjectBase::new(),
        flags: Mutex::new(OpenFlags::RDWR | OpenFlags::CLOEXEC),
        vm: vm.clone(),
        chip,
    })))
}

pub(super) fn chip_ready(vm: &VmFd) -> bool {
    vm.chip
        .lock()
        .as_ref()
        .is_some_and(|c| c.s.lock().dist.is_some())
}

/// Kick the vCPUs whose ids are set in `mask`.
fn kick(vm: &VmFd, mask: u64) {
    if mask == 0 {
        return;
    }
    for v in vm.vcpus() {
        if v.id < 64 && mask & (1 << v.id) != 0 {
            v.kick_me();
        }
    }
}

/// Set the distributor up for the vCPUs there are, and give each the
/// virtual CPU interface.
fn init(vm: &VmFd, s: &mut ChipState) -> LxResult {
    if s.dist.is_some() {
        return Ok(());
    }
    let vcpus = vm.vcpus();
    let n = vcpus.len();
    if n == 0 || n > vgic_v2::MAX_CPUS || vcpus.iter().any(|v| v.id as usize >= n) {
        return Err(LxError::EINVAL);
    }
    for v in &vcpus {
        v.with(|st| {
            if st.hw.enable_vgic() {
                Ok(())
            } else {
                Err(LxError::ENODEV)
            }
        })?;
    }
    let nr = if s.nr_irqs == 0 {
        NR_IRQS_DEFAULT
    } else {
        s.nr_irqs
    };
    s.dist = Some(Dist::new(nr, n));
    Ok(())
}

/// Map the GIC's virtual CPU interface where the guest has its GICC.
fn map_cpu_interface(vm: &VmFd, s: &mut ChipState) -> LxResult {
    if s.mapped {
        return Ok(());
    }
    let (Some(at), Some(pa)) = (s.cpu_base, hw_vgic::gicv_base()) else {
        return Err(LxError::ENXIO);
    };
    let vmo = VmObject::new_physical(pa, CPU_SIZE / PAGE_SIZE)?;
    vmo.set_cache_policy(kernel_hal::CachePolicy::UncachedDevice)?;
    vm.guest.vmar().map_ext(
        Some(at as usize),
        vmo,
        0,
        CPU_SIZE,
        MMUFlags::READ | MMUFlags::WRITE,
        MMUFlags::READ | MMUFlags::WRITE,
        false,
        true,
        false,
    )?;
    s.mapped = true;
    Ok(())
}

fn chip_irq_line(
    vm: &VmFd,
    chip: &Chip,
    kind: u32,
    vcpu: u32,
    num: u32,
    level: bool,
) -> LxResult<usize> {
    let mask = {
        let mut s = chip.s.lock();
        let Some(d) = s.dist.as_mut() else {
            return Err(LxError::ENXIO);
        };
        match kind {
            IRQ_TYPE_SPI if (vgic_v2::NR_PRIVATE..d.nr_irqs()).contains(&num) => {
                d.set_line(0, num, level)
            }
            IRQ_TYPE_PPI
                if (16..vgic_v2::NR_PRIVATE).contains(&num) && (vcpu as usize) < d.nr_cpus() =>
            {
                d.set_line(vcpu as usize, num, level)
            }
            // Type CPU drives the lines the GIC owns now.
            _ => return Err(LxError::EINVAL),
        }
    };
    kick(vm, mask);
    Ok(0)
}

/// Whether `KVM_IRQFD` can deliver GSI `gsi`: an SPI of the in-kernel GIC.
pub(super) fn irqfd_ok(vm: &VmFd, gsi: u32) -> bool {
    match vm.chip.lock().as_ref() {
        Some(c) => {
            let s = c.s.lock();
            let nr = s.dist.as_ref().map_or(
                if s.nr_irqs == 0 {
                    NR_IRQS_DEFAULT
                } else {
                    s.nr_irqs
                },
                |d| d.nr_irqs(),
            );
            gsi < nr - vgic_v2::NR_PRIVATE
        }
        None => false,
    }
}

/// An irqfd fired: an edge on SPI `gsi + 32`.
pub(super) fn irqfd_fire(vm: &VmFd, gsi: u32) {
    let Some(chip) = vm.chip.lock().clone() else {
        return;
    };
    let spi = gsi + vgic_v2::NR_PRIVATE;
    let _ = chip_irq_line(vm, &chip, IRQ_TYPE_SPI, 0, spi, true);
    let _ = chip_irq_line(vm, &chip, IRQ_TYPE_SPI, 0, spi, false);
}

/// The virtual timer's output into PPI 27, and the host timer armed for
/// its next expiry.
fn timer_into_chip(v: &VcpuFd, st: &VcpuState, d: &mut Dist) {
    let level = st.hw.vtimer_level();
    d.set_line(v.id as usize, VTIMER_PPI, level);
    let (ctl, cval, off) = st.hw.vtimer();
    let deadline = (ctl & 1 != 0 && ctl & 2 == 0 && !level).then(|| {
        let ticks = cval.saturating_sub(hal::counter().wrapping_sub(off));
        let hz = hal::counter_hz().max(1);
        now_ns().saturating_add((ticks as u128 * 1_000_000_000 / hz as u128) as u64)
    });
    v.arm_timer(deadline);
}

/// Before a trip: the list registers filled from the distributor.
fn chip_before_entry(v: &VcpuFd, chip: &Chip, st: &mut VcpuState) -> LxResult {
    let mut s = chip.s.lock();
    if s.dist.is_none() {
        // Linux sets the GIC up on the first run when user space did not.
        init(&v.vm, &mut s)?;
    }
    map_cpu_interface(&v.vm, &mut s)?;
    let d = s.dist.as_mut().unwrap();
    timer_into_chip(v, st, d);
    st.hw.set_lines(false, false);
    let nr = hw_vgic::nr_lr();
    let Some(g) = st.hw.vgic_mut() else {
        return Err(LxError::ENXIO);
    };
    let overflow = d.fill(v.id as usize, &mut g.lr[..nr]);
    g.hcr = hw_vgic::HCR_EN | if overflow { hw_vgic::HCR_UIE } else { 0 };
    Ok(())
}

/// After a trip: the list registers back into the distributor.
pub(super) fn after_exit(v: &VcpuFd, st: &mut VcpuState) {
    let Some(chip) = v.vm.chip.lock().clone() else {
        return;
    };
    let nr = hw_vgic::nr_lr();
    let Some(g) = st.hw.vgic() else {
        return;
    };
    let mut s = chip.s.lock();
    if let Some(d) = s.dist.as_mut() {
        d.sync(v.id as usize, &g.lr[..nr]);
    }
}

fn chip_wake_pending(v: &VcpuFd, chip: &Chip, st: &mut VcpuState) -> bool {
    let mut s = chip.s.lock();
    let Some(d) = s.dist.as_mut() else {
        return false;
    };
    timer_into_chip(v, st, d);
    let pmr = st.hw.vgic().map_or(0, |g| vgic_v2::pmr_of_vmcr(g.vmcr));
    d.deliverable(v.id as usize, pmr)
}

/// A guest access to the distributor's page, answered here.
pub(super) fn mmio_in_kernel(v: &VcpuFd, st: &mut VcpuState, m: &hal::Mmio) -> bool {
    let Some(chip) = v.vm.chip.lock().clone() else {
        return false;
    };
    let mask = {
        let mut s = chip.s.lock();
        let Some(base) = s.dist_base else {
            return false;
        };
        if !(base..base + DIST_SIZE).contains(&m.gpa) {
            return false;
        }
        let off = (m.gpa - base) as u32;
        let Some(d) = s.dist.as_mut() else {
            if !m.write {
                st.hw.complete_mmio_read(0);
            }
            return true;
        };
        if m.write {
            d.write(v.id as usize, off, m.len as u32, m.data as u32)
        } else {
            st.hw
                .complete_mmio_read(d.read(v.id as usize, off, m.len as u32) as u64);
            0
        }
    };
    kick(&v.vm, mask & !(1 << v.id));
    true
}

impl ChipFd {
    /// `KVM_SET_DEVICE_ATTR`, `KVM_GET_DEVICE_ATTR`, `KVM_HAS_DEVICE_ATTR`:
    /// `struct kvm_device_attr { u32 flags; u32 group; u64 attr; u64 addr; }`.
    pub(super) fn chip_ioctl(&self, cmd: u32, arg: usize) -> LxResult<usize> {
        let a: [u64; 3] = UserInPtr::<[u64; 3]>::from(arg).read()?;
        let (group, attr, addr) = ((a[0] >> 32) as u32, a[1], a[2] as usize);
        match cmd {
            ioc::HAS_DEVICE_ATTR => match (group, attr) {
                (grp::ADDR, ADDR_DIST | ADDR_CPU)
                | (grp::DIST_REGS | grp::CPU_REGS | grp::NR_IRQS, _)
                | (grp::CTRL, CTRL_INIT) => Ok(0),
                _ => Err(LxError::ENXIO),
            },
            ioc::SET_DEVICE_ATTR => self.set_attr(group, attr, addr),
            ioc::GET_DEVICE_ATTR => self.get_attr(group, attr, addr),
            _ => Err(LxError::ENOTTY),
        }
    }

    fn set_attr(&self, group: u32, attr: u64, addr: usize) -> LxResult<usize> {
        let vm = &self.vm;
        let mut s = self.chip.s.lock();
        match group {
            grp::ADDR => {
                let at: u64 = UserInPtr::<u64>::from(addr).read()?;
                if !at.is_multiple_of(PAGE_SIZE as u64) {
                    return Err(LxError::EINVAL);
                }
                let slot = match attr {
                    ADDR_DIST => &mut s.dist_base,
                    ADDR_CPU => &mut s.cpu_base,
                    _ => return Err(LxError::ENXIO),
                };
                if slot.is_some() {
                    return Err(LxError::EEXIST);
                }
                *slot = Some(at);
                Ok(0)
            }
            grp::NR_IRQS => {
                let n: u32 = UserInPtr::<u32>::from(addr).read()?;
                if s.dist.is_some() {
                    return Err(LxError::EBUSY);
                }
                if !n.is_multiple_of(32) || !(64..=1024).contains(&n) {
                    return Err(LxError::EINVAL);
                }
                s.nr_irqs = n;
                Ok(0)
            }
            grp::CTRL if attr == CTRL_INIT => init(vm, &mut s).map(|_| 0),
            grp::DIST_REGS => {
                let val: u32 = UserInPtr::<u32>::from(addr).read()?;
                init(vm, &mut s)?;
                let d = s.dist.as_mut().unwrap();
                let (cpu, off) = (((attr >> 32) & 0xff) as usize, attr as u32);
                if cpu >= d.nr_cpus() || !off.is_multiple_of(4) || off as u64 >= DIST_SIZE {
                    return Err(LxError::EINVAL);
                }
                let mask = d.write(cpu, off, 4, val);
                drop(s);
                kick(vm, mask);
                Ok(0)
            }
            grp::CPU_REGS => {
                let val: u32 = UserInPtr::<u32>::from(addr).read()?;
                init(vm, &mut s)?;
                drop(s);
                self.cpu_reg(attr, Some(val)).map(|_| 0)
            }
            _ => Err(LxError::ENXIO),
        }
    }

    fn get_attr(&self, group: u32, attr: u64, addr: usize) -> LxResult<usize> {
        let vm = &self.vm;
        let mut s = self.chip.s.lock();
        match group {
            grp::ADDR => {
                let at = match attr {
                    ADDR_DIST => s.dist_base,
                    ADDR_CPU => s.cpu_base,
                    _ => return Err(LxError::ENXIO),
                };
                // Linux answers an address not set yet as "undefined" (~0).
                UserOutPtr::<u64>::from(addr).write(at.unwrap_or(u64::MAX))?;
                Ok(0)
            }
            grp::NR_IRQS => {
                let n = s.dist.as_ref().map_or(s.nr_irqs, |d| d.nr_irqs());
                UserOutPtr::<u32>::from(addr).write(n)?;
                Ok(0)
            }
            grp::DIST_REGS => {
                init(vm, &mut s)?;
                let d = s.dist.as_ref().unwrap();
                let (cpu, off) = (((attr >> 32) & 0xff) as usize, attr as u32);
                if cpu >= d.nr_cpus() || !off.is_multiple_of(4) || off as u64 >= DIST_SIZE {
                    return Err(LxError::EINVAL);
                }
                let val = d.read(cpu, off, 4);
                UserOutPtr::<u32>::from(addr).write(val)?;
                Ok(0)
            }
            grp::CPU_REGS => {
                init(vm, &mut s)?;
                drop(s);
                let val = self.cpu_reg(attr, None)?;
                UserOutPtr::<u32>::from(addr).write(val)?;
                Ok(0)
            }
            _ => Err(LxError::ENXIO),
        }
    }

    /// A vCPU's CPU interface register (`GICC_*` at offset `attr[31:0]`
    /// of vCPU `attr[39:32]`), read, or written with `set`.
    fn cpu_reg(&self, attr: u64, set: Option<u32>) -> LxResult<u32> {
        let (id, off) = (((attr >> 32) & 0xff) as u32, attr as u32);
        let v = self
            .vm
            .vcpus()
            .into_iter()
            .find(|v| v.id == id)
            .ok_or(LxError::EINVAL)?;
        v.with(|st| {
            let g = st.hw.vgic_mut().ok_or(LxError::ENXIO)?;
            match (off, set) {
                // GICC_APRn: one active-priorities word on a GICv2 with 5
                // priority bits; the others read as zero.
                (0xd0, Some(val)) => g.apr = val,
                (0xd0, None) => return Ok(g.apr),
                (0xd4..=0xdc, Some(_)) => {}
                (0xd4..=0xdc, None) => return Ok(0),
                (off, Some(val)) => {
                    g.vmcr = vgic_v2::vmcr_with_cpu_reg(g.vmcr, off, val).ok_or(LxError::EINVAL)?
                }
                (off, None) => {
                    return vgic_v2::cpu_reg_from_vmcr(g.vmcr, off).ok_or(LxError::EINVAL)
                }
            }
            Ok(0)
        })
    }
}
