//! The riscv64 half of `/dev/kvm`: `KVM_INTERRUPT` (the external interrupt
//! input user space's PLIC drives), the SBI the guest calls (base, timer,
//! IPI, remote fences, hart state management, system reset; the legacy
//! console goes to user space as `KVM_EXIT_RISCV_SBI`) and the timer
//! registers of `KVM_GET/SET_ONE_REG`.

use super::*;
use crate::fs::riscv_aia::{self, Aplic, ImsicFile, Layout, Msi};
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

pub(super) fn check_extension(cap: usize) -> usize {
    match cap {
        // IRQCHIP, DEVICE_CTRL, IRQFD, SIGNAL_MSI: the in-kernel AIA
        // (APLIC + IMSICs in software), where the harts have Ssaia.
        0 | 89 | 32 | 77 => hal::aia_available() as usize,
        _ => 0,
    }
}

pub(super) fn vm_type_ok(kind: usize) -> bool {
    kind == 0
}

/// Hart 0 starts; the others wait for an SBI HART_START, as Linux's KVM
/// has them.
pub(super) fn starts_on(id: u32) -> bool {
    id == 0
}

/// `KVM_IRQ_LINE`: an APLIC source (the in-kernel AIA's); without one
/// user space uses `KVM_INTERRUPT`.
pub(super) fn irq_line(vm: &VmFd, irq: u32, level: bool) -> LxResult<usize> {
    let chip = vm.chip.lock().clone().ok_or(LxError::ENXIO)?;
    let mut s = chip.s.lock();
    let aia = s.on.as_mut().ok_or(LxError::EBUSY)?;
    let aplic = aia.aplic.as_mut().ok_or(LxError::ENODEV)?;
    if irq == 0 || irq > aplic.nr_sources() {
        return Err(LxError::ENODEV);
    }
    let msi = aplic.set_line(irq, level);
    aia.deliver(vm, msi);
    Ok(0)
}

/// `KVM_SIGNAL_MSI`.
const SIGNAL_MSI: u32 = 0x4020_aea5;

pub(super) fn vm_ioctl(vm: &VmFd, cmd: u32, arg: usize) -> LxResult<usize> {
    match cmd {
        SIGNAL_MSI => {
            // `struct kvm_msi { u32 address_lo, address_hi, data, flags,
            // devid; u8 pad[12]; }`
            let m: [u32; 5] = UserInPtr::<[u32; 5]>::from(arg).read()?;
            if m[3] != 0 {
                return Err(LxError::EINVAL);
            }
            let chip = vm.chip.lock().clone().ok_or(LxError::ENODEV)?;
            let mut s = chip.s.lock();
            let layout = s.layout;
            let aia = s.on.as_mut().ok_or(LxError::EBUSY)?;
            let addr = (m[1] as u64) << 32 | m[0] as u64;
            Ok(aia.msi_write(vm, layout, addr, m[2]) as usize)
        }
        _ => Err(LxError::ENOTTY),
    }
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
pub(super) fn start(v: &VcpuFd, st: &mut VcpuState, pc: u64, opaque: u64) {
    // A reset hart's interrupt file starts empty, as on Linux.
    if let Some(chip) = v.vm.chip.lock().clone() {
        if let Some(f) = chip
            .s
            .lock()
            .on
            .as_mut()
            .and_then(|a| a.files.get_mut(&v.id))
        {
            f.file.clear();
        }
        v.set_lines(LINE_EXT, false);
    }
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
        Exit::Csr { csr, value, mask } => {
            aia_csr(v, st, csr, value, mask);
            Ok(Step::Again)
        }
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

// ------------------------------------------------ the in-kernel AIA

/// `KVM_DEV_TYPE_RISCV_AIA`.
const DEV_RISCV_AIA: u32 = 11;
/// `KVM_CREATE_DEVICE_TEST`.
const CREATE_DEVICE_TEST: u32 = 1;

/// `KVM_DEV_RISCV_AIA_GRP_*` and their attributes.
mod grp {
    pub const CONFIG: u32 = 0;
    pub const ADDR: u32 = 1;
    pub const CTRL: u32 = 2;
    pub const APLIC: u32 = 3;
    pub const IMSIC: u32 = 4;
}
mod config {
    pub const MODE: u64 = 0;
    pub const IDS: u64 = 1;
    pub const SRCS: u64 = 2;
    pub const GROUP_BITS: u64 = 3;
    pub const GROUP_SHIFT: u64 = 4;
    pub const HART_BITS: u64 = 5;
    pub const GUEST_BITS: u64 = 6;
}
/// The only mode here: everything emulated (no guest interrupt files).
const MODE_EMUL: u32 = 0;
const ADDR_APLIC: u64 = 0;
const CTRL_INIT: u64 = 0;
/// `KVM_DEV_RISCV_AIA_IDS_MIN`/`_MAX`, `SRCS_MAX`, the group and hart
/// bit limits.
const IDS_MIN: u32 = 63;
const IDS_MAX: u32 = 2048;
const SRCS_MAX: u32 = 1024;
const GROUP_BITS_MAX: u32 = 8;
const GROUP_SHIFT_MIN: u32 = 24;
const GROUP_SHIFT_MAX: u32 = 56;
const HART_BITS_MAX: u32 = 16;
const GUEST_BITS_MAX: u32 = 8;
/// The IMSIC register-select bits of a `GRP_IMSIC` attribute.
const IMSIC_ISEL_BITS: u32 = 12;

/// The in-kernel AIA of a VM.
pub(super) struct Chip {
    s: Mutex<ChipState>,
}

struct ChipState {
    nr_ids: u32,
    nr_sources: u32,
    layout: Layout,
    aplic_addr: Option<u64>,
    /// Each vCPU's IMSIC page, by vCPU id.
    imsic_addr: BTreeMap<u32, u64>,
    /// Once `KVM_DEV_RISCV_AIA_CTRL_INIT`.
    on: Option<Aia>,
}

struct Aia {
    aplic: Option<Aplic>,
    aplic_addr: u64,
    files: BTreeMap<u32, VcpuFile>,
}

/// A vCPU's interrupt file and where it is.
struct VcpuFile {
    /// Its hart index (what an APLIC target names).
    hart: u32,
    /// Its IMSIC page.
    page: u64,
    file: ImsicFile,
}

impl Aia {
    /// Send `msi` (from the APLIC) to the file of the hart it names.
    fn deliver(&mut self, vm: &VmFd, msi: impl IntoIterator<Item = Msi>) {
        for m in msi {
            if m.guest != 0 {
                continue;
            }
            if let Some((&id, f)) = self.files.iter_mut().find(|(_, f)| f.hart == m.hart) {
                f.file.inject(m.eiid);
                Self::update(vm, id, f);
            }
        }
    }

    /// A write of `data` to the guest-physical `addr`: an MSI when that is
    /// a `seteipnum` of an IMSIC page. Whether it was one.
    fn msi_write(&mut self, vm: &VmFd, layout: Layout, addr: u64, data: u32) -> bool {
        let (guest, addr) = layout.split_guest(addr);
        let off = addr & 0xfff;
        let iid = match off {
            0 => data,
            4 => data.swap_bytes(),
            _ => return false,
        };
        match self.files.iter_mut().find(|(_, f)| f.page == addr & !0xfff) {
            Some((&id, f)) if guest == 0 => {
                f.file.inject(iid);
                Self::update(vm, id, f);
                true
            }
            _ => false,
        }
    }

    /// The vCPU's external interrupt follows its file (under the chip's
    /// lock, so two updates land in order).
    fn update(vm: &VmFd, id: u32, f: &VcpuFile) {
        let on = f.file.ext_pending();
        if let Some(v) = vm.vcpus().into_iter().find(|v| v.id == id) {
            v.set_lines(LINE_EXT, on);
        }
    }
}

/// The device's descriptor.
pub struct ChipFd {
    base: KObjectBase,
    pub(super) flags: Mutex<OpenFlags>,
    vm: Arc<VmFd>,
    chip: Arc<Chip>,
}

impl_kobject!(ChipFd);

/// `KVM_CREATE_DEVICE`: the AIA (`KVM_DEV_TYPE_RISCV_AIA`), where the
/// harts have Ssaia.
pub(super) fn create_device(vm: &Arc<VmFd>, arg: usize) -> LxResult<Option<Arc<dyn FileLike>>> {
    // `struct kvm_create_device { u32 type; u32 fd; u32 flags; }`
    let d: [u32; 3] = UserInPtr::<[u32; 3]>::from(arg).read()?;
    if d[0] != DEV_RISCV_AIA || !hal::aia_available() {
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
        s: Mutex::new(ChipState {
            nr_ids: IDS_MAX - 1,
            nr_sources: 0,
            layout: Layout {
                group_bits: 0,
                group_shift: GROUP_SHIFT_MIN,
                hart_bits: 0,
                guest_bits: 0,
            },
            aplic_addr: None,
            imsic_addr: BTreeMap::new(),
            on: None,
        }),
    });
    *slot = Some(chip.clone());
    Ok(Some(Arc::new(ChipFd {
        base: KObjectBase::new(),
        flags: Mutex::new(OpenFlags::RDWR | OpenFlags::CLOEXEC),
        vm: vm.clone(),
        chip,
    })))
}

/// Whether the AIA is set up (no more vCPUs then).
pub(super) fn chip_ready(vm: &VmFd) -> bool {
    vm.chip
        .lock()
        .as_ref()
        .is_some_and(|c| c.s.lock().on.is_some())
}

pub(super) fn after_exit(_v: &VcpuFd, _st: &mut VcpuState) {}

/// A guest access to the APLIC or to an IMSIC page, answered here.
pub(super) fn mmio_in_kernel(v: &VcpuFd, st: &mut VcpuState, m: &hal::Mmio) -> bool {
    let Some(chip) = v.vm.chip.lock().clone() else {
        return false;
    };
    let mut s = chip.s.lock();
    let layout = s.layout;
    let Some(aia) = s.on.as_mut() else {
        return false;
    };
    let base = aia.aplic_addr;
    if aia.aplic.is_some() && (base..base + riscv_aia::APLIC_SIZE).contains(&m.gpa) {
        let off = (m.gpa - base) as u32;
        let aplic = aia.aplic.as_mut().unwrap();
        if m.write {
            if m.len == 4 {
                if let Some(msi) = aplic.write(off, m.data as u32) {
                    aia.deliver(&v.vm, msi);
                }
            }
        } else {
            let val = if m.len == 4 {
                aplic.read(off).unwrap_or(0)
            } else {
                0
            };
            st.hw.complete_mmio_read(val as u64);
        }
        return true;
    }
    let (_, page) = layout.split_guest(m.gpa & !0xfff);
    if !aia.files.values().any(|f| f.page == page) {
        return false;
    }
    if m.write {
        if m.len == 4 {
            aia.msi_write(&v.vm, layout, m.gpa, m.data as u32);
        }
    } else {
        st.hw.complete_mmio_read(0);
    }
    true
}

pub(super) fn irqfd_ok(vm: &VmFd, gsi: u32) -> bool {
    vm.chip.lock().as_ref().is_some_and(|c| {
        let s = c.s.lock();
        gsi != 0 && gsi <= s.nr_sources
    })
}

/// An irqfd fired: its APLIC source goes high and low again, as Linux's
/// irqfd does.
pub(super) fn irqfd_fire(vm: &VmFd, gsi: u32) {
    let _ = irq_line(vm, gsi, true);
    let _ = irq_line(vm, gsi, false);
}

/// A trapped `vsireg` (the register `vsiselect` names) or `vstopei`
/// access, on the vCPU's interrupt file.
fn aia_csr(v: &VcpuFd, st: &mut VcpuState, csr: u16, value: u64, mask: u64) {
    let Some(chip) = v.vm.chip.lock().clone() else {
        st.hw.fail_csr();
        return;
    };
    let mut s = chip.s.lock();
    let Some(f) = s.on.as_mut().and_then(|a| a.files.get_mut(&v.id)) else {
        st.hw.fail_csr();
        return;
    };
    let old = match csr {
        hal::CSR_STOPEI => {
            let top = f.file.topei();
            if mask != 0 {
                f.file.claim_top();
            }
            Some(top)
        }
        _ => {
            let isel = st.hw.vsiselect();
            if (riscv_aia::ISEL_IPRIO0..=riscv_aia::ISEL_IPRIO15).contains(&isel) {
                // No VS-level interrupt priorities: read zero, ignore writes.
                Some(0)
            } else {
                f.file.rmw(isel, value, mask).ok()
            }
        }
    };
    match old {
        Some(old) => st.hw.complete_csr(old),
        None => st.hw.fail_csr(),
    }
    let on = f.file.ext_pending();
    v.set_lines(LINE_EXT, on);
    st.hw.set_irq(IRQ_VSEIP, on);
}

impl ChipFd {
    /// `KVM_SET_DEVICE_ATTR`, `KVM_GET_DEVICE_ATTR`, `KVM_HAS_DEVICE_ATTR`:
    /// `struct kvm_device_attr { u32 flags; u32 group; u64 attr; u64 addr; }`.
    pub(super) fn chip_ioctl(&self, cmd: u32, arg: usize) -> LxResult<usize> {
        let a: [u64; 3] = UserInPtr::<[u64; 3]>::from(arg).read()?;
        let (group, attr, addr) = ((a[0] >> 32) as u32, a[1], a[2] as usize);
        match cmd {
            ioc::HAS_DEVICE_ATTR => self.has_attr(group, attr).map(|_| 0),
            ioc::SET_DEVICE_ATTR => self.attr(group, attr, addr, true).map(|_| 0),
            ioc::GET_DEVICE_ATTR => self.attr(group, attr, addr, false).map(|_| 0),
            _ => Err(LxError::ENOTTY),
        }
    }

    fn nr_vcpus(&self) -> u64 {
        self.vm.vcpus().len() as u64
    }

    fn has_attr(&self, group: u32, attr: u64) -> LxResult {
        let s = self.chip.s.lock();
        let ok = match group {
            grp::CONFIG => attr <= config::GUEST_BITS,
            grp::ADDR => attr == ADDR_APLIC || attr < 1 + self.nr_vcpus(),
            grp::CTRL => attr == CTRL_INIT,
            grp::APLIC => {
                let aplic = s.on.as_ref().and_then(|a| a.aplic.as_ref());
                return match aplic {
                    None => Err(LxError::ENODEV),
                    Some(p) if p.read(attr as u32).is_some() => Ok(()),
                    Some(_) => Err(LxError::ENXIO),
                };
            }
            grp::IMSIC => {
                let aia = s.on.as_ref().ok_or(LxError::ENODEV)?;
                let id = (attr >> IMSIC_ISEL_BITS) as u32;
                let isel = attr & ((1 << IMSIC_ISEL_BITS) - 1);
                let f = aia.files.get(&id).ok_or(LxError::ENODEV)?;
                return if f.file.has(isel) {
                    Ok(())
                } else {
                    Err(LxError::EINVAL)
                };
            }
            _ => false,
        };
        if ok {
            Ok(())
        } else {
            Err(LxError::ENXIO)
        }
    }

    fn attr(&self, group: u32, attr: u64, addr: usize, write: bool) -> LxResult {
        let nr_vcpus = self.nr_vcpus();
        let mut s = self.chip.s.lock();
        match group {
            grp::CONFIG => {
                let p = UserInPtr::<u32>::from(addr);
                if !write {
                    let l = &s.layout;
                    let v = match attr {
                        config::MODE => MODE_EMUL,
                        config::IDS => s.nr_ids,
                        config::SRCS => s.nr_sources,
                        config::GROUP_BITS => l.group_bits,
                        config::GROUP_SHIFT => l.group_shift,
                        config::HART_BITS => l.hart_bits,
                        config::GUEST_BITS => l.guest_bits,
                        _ => return Err(LxError::ENXIO),
                    };
                    UserOutPtr::<u32>::from(addr).write(v)?;
                    return Ok(());
                }
                let n = p.read()?;
                if s.on.is_some() {
                    return Err(LxError::EBUSY);
                }
                let bad = match attr {
                    // No guest interrupt files: no hardware acceleration.
                    config::MODE => n != MODE_EMUL,
                    config::IDS => !(IDS_MIN..IDS_MAX).contains(&n) || n & IDS_MIN != IDS_MIN,
                    config::SRCS => n >= SRCS_MAX || n >= IDS_MAX,
                    config::GROUP_BITS => n >= GROUP_BITS_MAX,
                    config::GROUP_SHIFT => !(GROUP_SHIFT_MIN..GROUP_SHIFT_MAX).contains(&n),
                    config::HART_BITS => n >= HART_BITS_MAX,
                    config::GUEST_BITS => n >= GUEST_BITS_MAX,
                    _ => return Err(LxError::ENXIO),
                };
                if bad {
                    return Err(LxError::EINVAL);
                }
                match attr {
                    config::IDS => s.nr_ids = n,
                    config::SRCS => s.nr_sources = n,
                    config::GROUP_BITS => s.layout.group_bits = n,
                    config::GROUP_SHIFT => s.layout.group_shift = n,
                    config::HART_BITS => s.layout.hart_bits = n,
                    config::GUEST_BITS => s.layout.guest_bits = n,
                    _ => {}
                }
                Ok(())
            }
            grp::ADDR => {
                let vcpu = match attr {
                    ADDR_APLIC => None,
                    a if a < 1 + nr_vcpus => Some((a - 1) as u32),
                    _ => return Err(LxError::ENXIO),
                };
                if !write {
                    let at = match vcpu {
                        None => s.aplic_addr,
                        Some(id) => s.imsic_addr.get(&id).copied(),
                    };
                    // Not set yet: "undefined" (~0), as Linux answers.
                    UserOutPtr::<u64>::from(addr).write(at.unwrap_or(u64::MAX))?;
                    return Ok(());
                }
                let at: u64 = UserInPtr::<u64>::from(addr).read()?;
                if s.on.is_some() {
                    return Err(LxError::EBUSY);
                }
                if !at.is_multiple_of(PAGE_SIZE as u64) {
                    return Err(LxError::EINVAL);
                }
                match vcpu {
                    None => s.aplic_addr = Some(at),
                    Some(id) => {
                        s.imsic_addr.insert(id, at);
                    }
                }
                Ok(())
            }
            grp::CTRL if attr == CTRL_INIT && write => self.init(&mut s),
            grp::APLIC => {
                let aplic =
                    s.on.as_mut()
                        .and_then(|a| a.aplic.as_mut())
                        .ok_or(LxError::ENODEV)?;
                if write {
                    let v: u32 = UserInPtr::<u32>::from(addr).read()?;
                    let msi = aplic.write(attr as u32, v).ok_or(LxError::ENXIO)?;
                    s.on.as_mut().unwrap().deliver(&self.vm, msi);
                } else {
                    let v = aplic.read(attr as u32).ok_or(LxError::ENXIO)?;
                    UserOutPtr::<u32>::from(addr).write(v)?;
                }
                Ok(())
            }
            grp::IMSIC => {
                let aia = s.on.as_mut().ok_or(LxError::ENODEV)?;
                let id = (attr >> IMSIC_ISEL_BITS) as u32;
                let isel = attr & ((1 << IMSIC_ISEL_BITS) - 1);
                let f = aia.files.get_mut(&id).ok_or(LxError::ENODEV)?;
                if write {
                    let v: u64 = UserInPtr::<u64>::from(addr).read()?;
                    f.file.rmw(isel, v, u64::MAX).map_err(|_| LxError::EINVAL)?;
                    Aia::update(&self.vm, id, f);
                } else {
                    let v = f.file.rmw(isel, 0, 0).map_err(|_| LxError::EINVAL)?;
                    UserOutPtr::<u64>::from(addr).write(v)?;
                }
                Ok(())
            }
            _ => Err(LxError::ENXIO),
        }
    }

    /// `KVM_DEV_RISCV_AIA_CTRL_INIT`: the APLIC and one interrupt file per
    /// vCPU, at the addresses user space gave.
    fn init(&self, s: &mut ChipState) -> LxResult {
        if s.on.is_some() {
            return Err(LxError::EBUSY);
        }
        if s.nr_ids < s.nr_sources {
            return Err(LxError::EINVAL);
        }
        let aplic_addr = match (s.nr_sources, s.aplic_addr) {
            (0, a) => a.unwrap_or(u64::MAX),
            (_, Some(a)) => a,
            (_, None) => return Err(LxError::EINVAL),
        };
        let mut files = BTreeMap::new();
        let mut base = None;
        for v in self.vm.vcpus() {
            let at = *s.imsic_addr.get(&v.id).ok_or(LxError::EINVAL)?;
            let ppn = s.layout.base_ppn(at);
            if *base.get_or_insert(ppn) != ppn {
                return Err(LxError::EINVAL);
            }
            files.insert(
                v.id,
                VcpuFile {
                    hart: s.layout.hart_index(at),
                    page: at,
                    file: ImsicFile::new(s.nr_ids),
                },
            );
        }
        s.on = Some(Aia {
            aplic: (s.nr_sources != 0).then(|| Aplic::new(s.nr_sources)),
            aplic_addr,
            files,
        });
        Ok(())
    }
}
