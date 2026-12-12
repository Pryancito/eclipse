//! The riscv64 half of `/dev/kvm`: `KVM_INTERRUPT` (the external interrupt
//! input user space's PLIC drives), the SBI the guest calls (base, timer,
//! IPI, remote fences, hart state management, system reset; the legacy
//! console goes to user space as `KVM_EXIT_RISCV_SBI`) and the timer
//! registers of `KVM_GET/SET_ONE_REG`.

use super::*;
use kernel_hal::vcpu::{self as hal, IRQ_VSEIP, IRQ_VSSIP, IRQ_VSTIP};

/// What the generic code keeps for riscv64 per vCPU.
#[derive(Debug)]
pub(super) struct State {
    /// The SBI timer's compare value in guest `time`; `u64::MAX`: off.
    timer_cmp: u64,
}

impl Default for State {
    fn default() -> Self {
        State {
            timer_cmp: u64::MAX,
        }
    }
}

/// Line bits of [`VcpuFd::lines`]: the external interrupt (a level), and an
/// IPI another hart sent (taken into `hvip` at the next entry).
const LINE_EXT: u64 = 1 << 0;
const LINE_IPI: u64 = 1 << 1;

/// `KVM_INTERRUPT_SET` / `KVM_INTERRUPT_UNSET`.
const INTERRUPT_SET: u32 = -1i32 as u32;
const INTERRUPT_UNSET: u32 = -2i32 as u32;

pub(super) fn check_extension(_cap: usize) -> usize {
    0
}

pub(super) fn vm_type_ok(kind: usize) -> bool {
    kind == 0
}

/// Hart 0 starts; the others wait for an SBI HART_START, as Linux's KVM
/// has them.
pub(super) fn starts_on(id: u32) -> bool {
    id == 0
}

pub(super) fn irq_line(_vm: &VmFd, _irq: u32, _level: bool) -> LxResult<usize> {
    // No in-kernel interrupt controller (AIA): `KVM_INTERRUPT` instead.
    Err(LxError::ENXIO)
}

pub(super) fn vm_ioctl(_vm: &VmFd, _cmd: u32, _arg: usize) -> LxResult<usize> {
    Err(LxError::ENOTTY)
}

pub(super) fn vcpu_ioctl(v: &VcpuFd, cmd: u32, arg: usize) -> LxResult<usize> {
    match cmd {
        // Called from another thread while the vCPU runs, as on Linux.
        ioc::INTERRUPT => {
            let irq: u32 = UserInPtr::<u32>::from(arg).read()?;
            match irq {
                INTERRUPT_SET => v.set_lines(LINE_EXT, true),
                INTERRUPT_UNSET => v.set_lines(LINE_EXT, false),
                _ => return Err(LxError::EINVAL),
            }
            Ok(0)
        }
        _ => Err(LxError::ENOTTY),
    }
}

/// The SBI extensions the guest is offered (`KVM_RISCV_SBI_EXT_*` ids):
/// v0.1, TIME, IPI, RFENCE, SRST, HSM.
const SBI_EXT_COUNT: u64 = 11;
fn sbi_ext_on(id: u64) -> bool {
    id <= 5
}

const TIMER_COMPARE: u64 = 2;
const TIMER_STATE: u64 = 3;

pub(super) fn get_reg(_v: &VcpuFd, st: &mut VcpuState, id: u64) -> Option<Vec<u8>> {
    let size = 1usize << ((id >> 52) & 0xf);
    let idx = id & 0xffff;
    let kind = id & (hal::REG_TYPE_MASK | hal::REG_SUBTYPE_MASK);
    let v: u64 = match (kind, idx) {
        (hal::REG_TIMER, TIMER_COMPARE) => st.arch.timer_cmp,
        (hal::REG_TIMER, TIMER_STATE) => (st.arch.timer_cmp != u64::MAX) as u64,
        (hal::REG_SBI_EXT, i) if i < SBI_EXT_COUNT => sbi_ext_on(i) as u64,
        _ => return st.hw.get_one_reg(id),
    };
    (size == 8).then(|| v.to_le_bytes().to_vec())
}

pub(super) fn set_reg(_v: &VcpuFd, st: &mut VcpuState, id: u64, bytes: &[u8]) -> bool {
    let idx = id & 0xffff;
    let kind = id & (hal::REG_TYPE_MASK | hal::REG_SUBTYPE_MASK);
    let value = || {
        let mut b = [0u8; 8];
        let n = bytes.len().min(8);
        b[..n].copy_from_slice(&bytes[..n]);
        u64::from_le_bytes(b)
    };
    match (kind, idx) {
        (hal::REG_TIMER, TIMER_COMPARE) if bytes.len() == 8 => {
            st.arch.timer_cmp = value();
            true
        }
        (hal::REG_TIMER, TIMER_STATE) if bytes.len() == 8 => {
            if value() == 0 {
                st.arch.timer_cmp = u64::MAX;
            }
            true
        }
        // Accepted as they are (turning one off is not kept: the guest
        // learns what it has from the device tree user space writes).
        (hal::REG_SBI_EXT, i) if i < SBI_EXT_COUNT && bytes.len() == 8 => value() <= 1,
        _ => st.hw.set_one_reg(id, bytes),
    }
}

pub(super) fn reg_list() -> Vec<u64> {
    let mut l = Vcpu::reg_list();
    for i in [TIMER_COMPARE, TIMER_STATE] {
        l.push(hal::REG_RISCV | hal::REG_SIZE_U64 | hal::REG_TIMER | i);
    }
    for i in 0..SBI_EXT_COUNT {
        l.push(hal::REG_RISCV | hal::REG_SIZE_U64 | hal::REG_SBI_EXT | i);
    }
    l
}

/// SBI HART_START reached this vCPU: reset, then `pc` in S-mode with a0 =
/// its hart id and a1 = `opaque`, paging and interrupts off.
pub(super) fn start(_v: &VcpuFd, st: &mut VcpuState, pc: u64, opaque: u64) {
    st.hw.reset();
    st.hw.set_pc(pc);
    st.hw.set_x(11, opaque);
    st.arch.timer_cmp = u64::MAX;
}

/// Before an entry: the external line, IPIs and the timer into `hvip`.
pub(super) fn before_entry(v: &VcpuFd, st: &mut VcpuState) -> LxResult<Option<Step>> {
    sync_irqs(v, st);
    Ok(None)
}

fn sync_irqs(v: &VcpuFd, st: &mut VcpuState) {
    let lines = v.lines.fetch_and(!LINE_IPI, Ordering::SeqCst);
    st.hw.set_irq(IRQ_VSEIP, lines & LINE_EXT != 0);
    if lines & LINE_IPI != 0 {
        st.hw.set_irq(IRQ_VSSIP, true);
    }
    let cmp = st.arch.timer_cmp;
    let now = st.hw.time();
    if cmp != u64::MAX && now >= cmp {
        st.hw.set_irq(IRQ_VSTIP, true);
        v.arm_timer(None);
    } else if cmp != u64::MAX {
        let hz = hal::timebase_hz().max(1);
        let ns = ((cmp - now) as u128 * 1_000_000_000 / hz as u128) as u64;
        v.arm_timer(Some(now_ns().saturating_add(ns)));
    } else {
        v.arm_timer(None);
    }
}

/// WFI: whether an interrupt the guest enabled is pending now (arms the
/// host timer for the sleep).
pub(super) fn wake_pending(v: &VcpuFd, st: &mut VcpuState) -> bool {
    sync_irqs(v, st);
    st.hw.interrupt_pending()
}

pub(super) fn step(v: &VcpuFd, st: &mut VcpuState, exit: Exit) -> LxResult<Step> {
    match exit {
        Exit::Ecall => sbi(v, st),
        _ => Ok(Step::Again),
    }
}

/// User space answered a forwarded SBI call: `ret[0]` and `ret[1]` to a0
/// and a1.
pub(super) fn hypercall_return(v: &VcpuFd, st: &mut VcpuState) -> LxResult {
    let a0 = v.get64(run::U + 64)?;
    let a1 = v.get64(run::U + 72)?;
    st.hw.set_x(10, a0);
    st.hw.set_x(11, a1);
    Ok(())
}

pub(super) fn fill_common(_v: &VcpuFd, _st: &mut VcpuState) -> LxResult {
    Ok(())
}

/// SBI error codes.
const ERR_FAILED: i64 = -1;
const ERR_NOT_SUPPORTED: i64 = -2;
const ERR_INVALID_PARAM: i64 = -3;
const ERR_ALREADY_AVAILABLE: i64 = -6;

/// SBI extension ids.
mod eid {
    pub const LEGACY_SET_TIMER: u64 = 0;
    pub const LEGACY_PUTCHAR: u64 = 1;
    pub const LEGACY_GETCHAR: u64 = 2;
    pub const LEGACY_CLEAR_IPI: u64 = 3;
    pub const LEGACY_SHUTDOWN: u64 = 8;
    pub const BASE: u64 = 0x10;
    pub const TIME: u64 = 0x5449_4d45;
    pub const IPI: u64 = 0x73_5049;
    pub const RFENCE: u64 = 0x5246_4e43;
    pub const HSM: u64 = 0x48_534d;
    pub const SRST: u64 = 0x5352_5354;
}

fn sbi_probe(id: u64) -> bool {
    use eid::*;
    matches!(
        id,
        LEGACY_SET_TIMER
            | LEGACY_PUTCHAR
            | LEGACY_GETCHAR
            | LEGACY_CLEAR_IPI
            | LEGACY_SHUTDOWN
            | BASE
            | TIME
            | IPI
            | RFENCE
            | HSM
            | SRST
    )
}

/// The vCPUs a hart mask names (`base` = -1: all of them).
fn harts(v: &VcpuFd, mask: u64, base: u64) -> Vec<Arc<VcpuFd>> {
    v.vm.vcpus()
        .into_iter()
        .filter(|o| {
            let id = o.id as u64;
            base == u64::MAX || (id >= base && id - base < 64 && mask & (1 << (id - base)) != 0)
        })
        .collect()
}

/// Set the SBI timer: the timer interrupt goes down, and up again when the
/// guest's `time` reaches `cmp`.
fn set_timer(v: &VcpuFd, st: &mut VcpuState, cmp: u64) {
    st.arch.timer_cmp = cmp;
    st.hw.set_irq(IRQ_VSTIP, false);
    sync_irqs(v, st);
}

fn sbi(v: &VcpuFd, st: &mut VcpuState) -> LxResult<Step> {
    use eid::*;
    let (ext, fid) = (st.hw.x(17), st.hw.x(16));
    let a: [u64; 6] = core::array::from_fn(|i| st.hw.x(10 + i));
    // (error, value); a legacy call answers in a0 alone.
    let (err, val): (i64, u64) = match ext {
        LEGACY_SET_TIMER => {
            set_timer(v, st, a[0]);
            st.hw.set_x(10, 0);
            return Ok(Step::Again);
        }
        LEGACY_CLEAR_IPI => {
            st.hw.set_irq(IRQ_VSSIP, false);
            st.hw.set_x(10, 0);
            return Ok(Step::Again);
        }
        LEGACY_SHUTDOWN => return v.system_event(run::SYSTEM_EVENT_SHUTDOWN),
        LEGACY_PUTCHAR | LEGACY_GETCHAR => {
            // The console is user space's: KVM_EXIT_RISCV_SBI.
            let mut b = [0u8; 80];
            b[0..8].copy_from_slice(&ext.to_le_bytes());
            b[8..16].copy_from_slice(&fid.to_le_bytes());
            for (i, x) in a.iter().enumerate() {
                b[16 + i * 8..24 + i * 8].copy_from_slice(&x.to_le_bytes());
            }
            b[64..72].copy_from_slice(&(ERR_NOT_SUPPORTED as u64).to_le_bytes());
            v.run.write(run::U, &b)?;
            v.put32(run::EXIT_REASON, run::EXIT_RISCV_SBI)?;
            st.pending = Pending::Hypercall;
            return Ok(Step::Exit);
        }
        BASE => match fid {
            0 => (0, 1 << 24), // spec 1.0
            1 => (0, 3),       // implementation: KVM
            2 => (0, 0),
            3 => (0, sbi_probe(a[0]) as u64),
            4..=6 => (0, 0), // mvendorid, marchid, mimpid
            _ => (ERR_NOT_SUPPORTED, 0),
        },
        TIME if fid == 0 => {
            set_timer(v, st, a[0]);
            (0, 0)
        }
        IPI if fid == 0 => {
            for o in harts(v, a[0], a[1]) {
                o.set_lines(LINE_IPI, true);
            }
            (0, 0)
        }
        // FENCE.I, SFENCE.VMA (with or without an ASID) on other harts: a
        // flush of the whole guest on every hart, waited for (the
        // flush on entry drops both stages and the instruction cache).
        RFENCE if fid <= 2 => {
            v.vm.guest.tlb().invalidate();
            (0, 0)
        }
        HSM => match fid {
            // HART_START(hartid, start_addr, opaque)
            0 => match v.vm.vcpus().into_iter().find(|o| o.id as u64 == a[0]) {
                None => (ERR_INVALID_PARAM, 0),
                Some(o) => {
                    if o.power_on(a[1], a[2]) {
                        (0, 0)
                    } else {
                        (ERR_ALREADY_AVAILABLE, 0)
                    }
                }
            },
            // HART_STOP
            1 => {
                v.power.lock().on = false;
                return Ok(Step::Again);
            }
            // HART_GET_STATUS(hartid): 0 started, 1 stopped, 2 start pending.
            2 => match v.vm.vcpus().into_iter().find(|o| o.id as u64 == a[0]) {
                None => (ERR_INVALID_PARAM, 0),
                Some(o) => {
                    let p = *o.power.lock();
                    (
                        0,
                        if p.start.is_some() {
                            2
                        } else if p.on {
                            0
                        } else {
                            1
                        },
                    )
                }
            },
            // HART_SUSPEND: a retentive suspend comes back like a WFI.
            3 => {
                st.hw.set_x(10, 0);
                st.hw.set_x(11, 0);
                return Ok(Step::Halt);
            }
            _ => (ERR_NOT_SUPPORTED, 0),
        },
        SRST if fid == 0 => match a[0] {
            0 => return v.system_event(run::SYSTEM_EVENT_SHUTDOWN),
            1 | 2 => return v.system_event(run::SYSTEM_EVENT_RESET),
            _ => (ERR_INVALID_PARAM, 0),
        },
        _ => (ERR_NOT_SUPPORTED, 0),
    };
    let _ = ERR_FAILED;
    st.hw.set_x(10, err as u64);
    st.hw.set_x(11, val);
    Ok(Step::Again)
}

/// No in-kernel interrupt controller yet (the guest's PLIC is user space's).
pub(super) struct Chip;

/// `KVM_CREATE_DEVICE`: no device type is offered.
pub(super) fn create_device(_vm: &Arc<VmFd>, _arg: usize) -> LxResult<Option<Arc<dyn FileLike>>> {
    Err(LxError::ENODEV)
}

pub(super) fn chip_ready(_vm: &VmFd) -> bool {
    false
}

pub(super) fn after_exit(_v: &VcpuFd, _st: &mut VcpuState) {}

pub(super) fn mmio_in_kernel(_v: &VcpuFd, _st: &mut VcpuState, _m: &hal::Mmio) -> bool {
    false
}

pub(super) fn irqfd_ok(_vm: &VmFd, _gsi: u32) -> bool {
    false
}

pub(super) fn irqfd_fire(_vm: &VmFd, _gsi: u32) {}
