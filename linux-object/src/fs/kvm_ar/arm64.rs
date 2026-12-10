//! The aarch64 half of `/dev/kvm`: `KVM_ARM_VCPU_INIT`, the CPU interrupt
//! lines of `KVM_IRQ_LINE`, PSCI, and the virtual timer's output for user
//! space's GIC (`KVM_CAP_ARM_USER_IRQ`).

use super::*;
use kernel_hal::vcpu as hal;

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

pub(super) fn get_reg(_v: &VcpuFd, st: &mut VcpuState, id: u64) -> Option<Vec<u8>> {
    st.hw.get_one_reg(id)
}

pub(super) fn set_reg(_v: &VcpuFd, st: &mut VcpuState, id: u64, bytes: &[u8]) -> bool {
    st.hw.set_one_reg(id, bytes)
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
