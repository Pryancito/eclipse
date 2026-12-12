//! `/dev/kvm` on aarch64 and riscv64: Linux's KVM API over the kernel's own
//! vCPUs (EL2 on aarch64, the H extension on riscv64), the same design as
//! the x86_64 one (`fs/kvm/mod.rs`): `/dev/kvm` ([`KvmDev`]), a VM
//! ([`VmFd`]: a [`Guest`] and its memory slots) and its vCPUs ([`VcpuFd`]:
//! registers through `KVM_GET/SET_ONE_REG`, `KVM_RUN` and the `kvm_run`
//! page).
//!
//! The interrupt controller is user space's (QEMU's `kernel-irqchip=off`):
//! QEMU emulates the GIC (aarch64, GICv2) or the PLIC (riscv64) and drives
//! each vCPU's interrupt input with `KVM_IRQ_LINE` (type CPU) or
//! `KVM_INTERRUPT`. What stays in the kernel is what Linux's KVM keeps there
//! too: the timers (the aarch64 virtual timer, whose output goes to user
//! space in `kvm_run.s.regs.device_irq_level`, `KVM_CAP_ARM_USER_IRQ`; the
//! SBI timer on riscv64), WFI, PSCI and SBI (CPUs on and off, reset and
//! power-off as `KVM_EXIT_SYSTEM_EVENT`, IPIs and remote fences).
//!
//! A faulty guest never reaches further than its own vCPU: what the kernel
//! cannot handle ends `KVM_RUN` with `KVM_EXIT_INTERNAL_ERROR`, and the
//! hardware state that is not the guest's (EL1 of the host, HS-mode) is
//! saved and restored around every trip.

use super::kvm_common::{self, IoEvent, Slot};
pub use super::kvm_common::{IoEventFdArgs, MAX_SLOTS};
use super::*;
use crate::sync::{Event, EventBus};
use alloc::collections::BTreeMap;
use alloc::sync::Weak;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use kernel_hal::user::{UserInPtr, UserOutPtr};
use kernel_hal::vcpu::{Exit, Vcpu};
use lock::Mutex;
use zircon_object::hypervisor::Guest;
use zircon_object::object::*;
use zircon_object::vm::{VmObject, PAGE_SIZE};
use zircon_object::ZxError;

#[cfg(target_arch = "aarch64")]
#[path = "arm64.rs"]
mod arch;
#[cfg(target_arch = "riscv64")]
#[path = "riscv64.rs"]
mod arch;

/// The ioctl numbers (`KVMIO` = 0xAE) both architectures share.
pub mod ioc {
    pub const GET_API_VERSION: u32 = 0xae00;
    pub const CREATE_VM: u32 = 0xae01;
    pub const CHECK_EXTENSION: u32 = 0xae03;
    pub const GET_VCPU_MMAP_SIZE: u32 = 0xae04;
    pub const CREATE_VCPU: u32 = 0xae41;
    pub const GET_DIRTY_LOG: u32 = 0x4010_ae42;
    pub const SET_USER_MEMORY_REGION: u32 = 0x4020_ae46;
    pub const IRQ_LINE: u32 = 0x4008_ae61;
    pub const IRQFD: u32 = 0x4020_ae76;
    pub const IOEVENTFD: u32 = 0x4040_ae79;
    pub const RUN: u32 = 0xae80;
    pub const INTERRUPT: u32 = 0x4004_ae86;
    pub const SET_SIGNAL_MASK: u32 = 0x4004_ae8b;
    pub const GET_MP_STATE: u32 = 0x8004_ae98;
    pub const SET_MP_STATE: u32 = 0x4004_ae99;
    pub const ENABLE_CAP: u32 = 0x4068_aea3;
    pub const GET_ONE_REG: u32 = 0x4010_aeab;
    pub const SET_ONE_REG: u32 = 0x4010_aeac;
    pub const ARM_VCPU_INIT: u32 = 0x4020_aeae;
    pub const ARM_PREFERRED_TARGET: u32 = 0x8020_aeaf;
    pub const GET_REG_LIST: u32 = 0xc008_aeb0;
    pub const CREATE_DEVICE: u32 = 0xc00c_aee0;
    pub const SET_DEVICE_ATTR: u32 = 0x4018_aee1;
    pub const GET_DEVICE_ATTR: u32 = 0x4018_aee2;
    pub const HAS_DEVICE_ATTR: u32 = 0x4018_aee3;
}

/// `KVM_API_VERSION`.
pub const API_VERSION: usize = 12;

/// The bytes of the vCPU mapping: `struct kvm_run`.
pub const VCPU_MMAP_SIZE: usize = PAGE_SIZE;

/// The most vCPUs one VM may have (`KVM_CAP_NR_VCPUS`/`MAX_VCPUS`).
pub const MAX_VCPUS: usize = 64;

/// `KVM_CAP_*` both architectures answer, then the architecture's own.
fn check_extension(cap: usize) -> usize {
    match cap {
        3 => 1,                   // USER_MEMORY
        9 => MAX_VCPUS,           // NR_VCPUS
        10 => MAX_SLOTS as usize, // NR_MEMSLOTS
        14 => 1,                  // MP_STATE
        16 => 1,                  // SYNC_MMU
        21 => 1,                  // DESTROY_MEMORY_REGION_WORKS
        30 => 1,                  // JOIN_MEMORY_REGIONS_WORKS
        36 => 1,                  // IOEVENTFD
        40 => 1,                  // INTERNAL_ERROR_DATA
        66 => MAX_VCPUS,          // MAX_VCPUS
        70 => 1,                  // ONE_REG
        81 => 1,                  // READONLY_MEM
        105 => 1,                 // CHECK_EXTENSION_VM
        122 => 1,                 // IOEVENTFD_ANY_LENGTH
        128 => MAX_VCPUS,         // MAX_VCPU_ID
        136 => 1,                 // IMMEDIATE_EXIT
        c => arch::check_extension(c),
    }
}

/// `/dev/kvm`.
pub struct KvmDev {
    inode_id: usize,
}

impl KvmDev {
    pub fn new() -> Self {
        KvmDev {
            inode_id: rcore_fs_devfs::DevFS::new_inode_id(),
        }
    }

    /// Whether this machine can run guests: without, there is no
    /// `/dev/kvm`, as on Linux without the module.
    pub fn available() -> bool {
        kernel_hal::vcpu::available()
    }
}

impl Default for KvmDev {
    fn default() -> Self {
        Self::new()
    }
}

impl rcore_fs::vfs::INode for KvmDev {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> rcore_fs::vfs::Result<usize> {
        Err(rcore_fs::vfs::FsError::InvalidParam)
    }

    fn write_at(&self, _offset: usize, _buf: &[u8]) -> rcore_fs::vfs::Result<usize> {
        Err(rcore_fs::vfs::FsError::InvalidParam)
    }

    fn poll(&self) -> rcore_fs::vfs::Result<rcore_fs::vfs::PollStatus> {
        Ok(rcore_fs::vfs::PollStatus::default())
    }

    fn metadata(&self) -> rcore_fs::vfs::Result<rcore_fs::vfs::Metadata> {
        Ok(rcore_fs::vfs::Metadata {
            dev: rcore_fs::vfs::DEVFS_DEV,
            inode: self.inode_id,
            size: 0,
            blk_size: 0,
            blocks: 0,
            atime: rcore_fs::vfs::Timespec { sec: 0, nsec: 0 },
            mtime: rcore_fs::vfs::Timespec { sec: 0, nsec: 0 },
            ctime: rcore_fs::vfs::Timespec { sec: 0, nsec: 0 },
            type_: FileType::CharDevice,
            mode: 0o666,
            nlinks: 1,
            uid: 0,
            gid: 0,
            rdev: rcore_fs::vfs::make_rdev(10, 232),
        })
    }

    fn as_any_ref(&self) -> &dyn core::any::Any {
        self
    }
}

/// The `/dev/kvm` ioctls that need no fd table (all but `CREATE_VM`).
pub fn kvm_dev_ioctl(cmd: u32, arg: usize) -> LxResult<usize> {
    match cmd {
        ioc::GET_API_VERSION => Ok(API_VERSION),
        ioc::CHECK_EXTENSION => Ok(check_extension(arg)),
        ioc::GET_VCPU_MMAP_SIZE => Ok(VCPU_MMAP_SIZE),
        _ => Err(LxError::ENOTTY),
    }
}

/// `KVM_CREATE_VM` with machine type `kind` (aarch64: the IPA size in its
/// low byte, 0 for the default).
pub fn create_vm(kind: usize) -> LxResult<Arc<VmFd>> {
    if !arch::vm_type_ok(kind) {
        return Err(LxError::EINVAL);
    }
    VmFd::new()
}

// ------------------------------------------------------------- a VM

/// A VM's descriptor.
pub struct VmFd {
    base: KObjectBase,
    flags: Mutex<OpenFlags>,
    guest: Arc<Guest>,
    slots: Mutex<BTreeMap<u32, Slot>>,
    ioevents: Mutex<Vec<IoEvent>>,
    /// Every vCPU, by id.
    vcpu_fds: Mutex<Vec<Weak<VcpuFd>>>,
    /// The in-kernel interrupt controller (`KVM_CREATE_DEVICE`), if any.
    chip: Mutex<Option<Arc<arch::Chip>>>,
    /// `KVM_IRQFD`s: the eventfd, its GSI and its hook.
    irqfds: Mutex<Vec<(Arc<crate::fs::eventfd::EventFd>, u32, u64)>>,
    /// The guest's counter offset, VM-wide as in Linux (the last
    /// `KVM_REG_ARM_TIMER_CNT` written on any vCPU), if one was set.
    #[cfg_attr(target_arch = "riscv64", allow(dead_code))]
    counter_off: Mutex<Option<u64>>,
    me: Weak<VmFd>,
}

impl_kobject!(VmFd);

impl VmFd {
    fn new() -> LxResult<Arc<Self>> {
        let guest = Guest::new().map_err(|e| match e {
            ZxError::NOT_SUPPORTED => LxError::ENODEV,
            _ => LxError::ENOMEM,
        })?;
        Ok(Arc::new_cyclic(|me| VmFd {
            base: KObjectBase::new(),
            flags: Mutex::new(OpenFlags::RDWR | OpenFlags::CLOEXEC),
            guest,
            slots: Mutex::new(BTreeMap::new()),
            ioevents: Mutex::new(Vec::new()),
            vcpu_fds: Mutex::new(Vec::new()),
            chip: Mutex::new(None),
            irqfds: Mutex::new(Vec::new()),
            counter_off: Mutex::new(None),
            me: me.clone(),
        }))
    }

    pub fn guest(&self) -> &Arc<Guest> {
        &self.guest
    }

    /// `KVM_CREATE_DEVICE`: the device's object, for the caller to install
    /// (and to write its fd into the argument), or `None` for a
    /// `KVM_CREATE_DEVICE_TEST` that found the type supported.
    pub fn create_device(self: &Arc<Self>, arg: usize) -> LxResult<Option<Arc<dyn FileLike>>> {
        arch::create_device(self, arg)
    }

    /// `KVM_CREATE_VCPU`: the vCPU object, for the caller to install.
    pub fn create_vcpu(self: &Arc<Self>, id: usize) -> LxResult<Arc<VcpuFd>> {
        // As Linux: no vCPU joins once the interrupt controller is set up
        // for the ones there are.
        if arch::chip_ready(self) {
            return Err(LxError::EBUSY);
        }
        let mut list = self.vcpu_fds.lock();
        list.retain(|w| w.strong_count() > 0);
        if id >= MAX_VCPUS || list.len() >= MAX_VCPUS {
            return Err(LxError::EINVAL);
        }
        if list
            .iter()
            .filter_map(|w| w.upgrade())
            .any(|v| v.id == id as u32)
        {
            return Err(LxError::EEXIST);
        }
        let mut hw = Vcpu::new(self.guest.root(), id as u32).map_err(|e| match e {
            kernel_hal::vcpu::VcpuError::Unsupported => LxError::ENODEV,
            kernel_hal::vcpu::VcpuError::NoMemory => LxError::ENOMEM,
        })?;
        let kick = Arc::new(AtomicBool::new(false));
        hw.set_kick(kick.clone());
        let tag = hw.tag();
        let run = VmObject::new_paged(VCPU_MMAP_SIZE / PAGE_SIZE);
        let v = Arc::new_cyclic(|me| VcpuFd {
            base: KObjectBase::new(),
            flags: Mutex::new(OpenFlags::RDWR | OpenFlags::CLOEXEC),
            vm: self.clone(),
            id: id as u32,
            state: Mutex::new(Some(VcpuState {
                hw,
                pending: Pending::None,
                arch: arch::State::default(),
            })),
            run,
            run_sigmask: Mutex::new(None),
            power: Mutex::new(Power {
                on: arch::starts_on(id as u32),
                start: None,
            }),
            lines: AtomicU64::new(0),
            wake: EventBus::new(),
            kick,
            tag,
            timer: Mutex::new(None),
            me: me.clone(),
        });
        list.push(Arc::downgrade(&v));
        Ok(v)
    }

    /// Every live vCPU.
    fn vcpus(&self) -> Vec<Arc<VcpuFd>> {
        self.vcpu_fds
            .lock()
            .iter()
            .filter_map(|w| w.upgrade())
            .collect()
    }

    /// `KVM_IRQFD`: a write to the eventfd is an edge on GSI `gsi` of the
    /// in-kernel interrupt controller (aarch64: SPI `gsi + 32`, Linux's
    /// default routing). No resampling (`KVM_CAP_IRQFD_RESAMPLE` is 0).
    pub fn irqfd(
        &self,
        gsi: u32,
        flags: u32,
        efd: Option<Arc<crate::fs::eventfd::EventFd>>,
    ) -> LxResult<usize> {
        const DEASSIGN: u32 = 1;
        if flags & !DEASSIGN != 0 || !arch::irqfd_ok(self, gsi) {
            return Err(LxError::EINVAL);
        }
        let efd = efd.ok_or(LxError::EBADF)?;
        let mut list = self.irqfds.lock();
        if flags & DEASSIGN != 0 {
            list.retain(|(e, g, hook)| {
                let gone = Arc::ptr_eq(e, &efd) && *g == gsi;
                if gone {
                    e.remove_hook(*hook);
                }
                !gone
            });
            return Ok(0);
        }
        if list.iter().any(|(e, _, _)| Arc::ptr_eq(e, &efd)) {
            return Err(LxError::EBUSY);
        }
        let vm = self.me.clone();
        let weak_efd = Arc::downgrade(&efd);
        let hook: crate::fs::eventfd::Hook = Arc::new(move || {
            if let (Some(vm), Some(e)) = (vm.upgrade(), weak_efd.upgrade()) {
                if e.take() != 0 {
                    arch::irqfd_fire(&vm, gsi);
                }
            }
        });
        // Pushed before the hook can run for a count already there.
        let id = efd.add_hook(hook);
        list.push((efd, gsi, id));
        Ok(0)
    }

    /// `KVM_SET_USER_MEMORY_REGION`: see [`kvm_common::set_memory_region`].
    pub fn set_memory_region(
        &self,
        vmar: &Arc<zircon_object::vm::VmAddressRegion>,
        arg: usize,
    ) -> LxResult<usize> {
        kvm_common::set_memory_region(&self.guest, &self.slots, vmar, arg)
    }

    /// `KVM_IOEVENTFD`: see [`kvm_common::ioeventfd`]. MMIO only: there is
    /// no port I/O here.
    pub fn ioeventfd(
        &self,
        a: &IoEventFdArgs,
        efd: Option<Arc<crate::fs::eventfd::EventFd>>,
    ) -> LxResult<usize> {
        // KVM_IOEVENTFD_FLAG_PIO
        if a.flags & 2 != 0 {
            return Err(LxError::EINVAL);
        }
        kvm_common::ioeventfd(&self.ioevents, a, efd)
    }

    fn ioevent(&self, addr: u64, len: u32, value: u64) -> bool {
        kvm_common::ioevent(&self.ioevents, false, addr, len, value)
    }

    /// The VM ioctls that need no fd table.
    fn vm_ioctl(&self, cmd: u32, arg: usize) -> LxResult<usize> {
        match cmd {
            ioc::CHECK_EXTENSION => Ok(check_extension(arg)),
            ioc::GET_DIRTY_LOG => kvm_common::dirty_log(&self.slots, arg),
            ioc::IRQ_LINE => {
                // `struct kvm_irq_level { u32 irq; u32 level; }`
                let a: [u32; 2] = UserInPtr::<[u32; 2]>::from(arg).read()?;
                arch::irq_line(self, a[0], a[1] != 0)
            }
            ioc::ENABLE_CAP => Err(LxError::EINVAL),
            _ => arch::vm_ioctl(self, cmd, arg),
        }
    }
}

// ------------------------------------------------------------- a vCPU

/// What the last exit left for the next `KVM_RUN` to finish.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pending {
    None,
    /// An MMIO read: user space put the data in `kvm_run.mmio.data`.
    MmioRead,
    /// A call user space answered (riscv64 `KVM_EXIT_RISCV_SBI`).
    #[cfg_attr(target_arch = "aarch64", allow(dead_code))]
    Hypercall,
}

struct VcpuState {
    hw: Vcpu,
    pending: Pending,
    arch: arch::State,
}

/// Whether a vCPU runs (PSCI / SBI HSM), and where an `on` request starts
/// it.
#[derive(Debug, Clone, Copy)]
struct Power {
    on: bool,
    /// Started by another vCPU: (PC, the context argument).
    start: Option<(u64, u64)>,
}

/// Let go of a reference a timer callback took, in interrupt context (see
/// the x86_64 module).
fn release_outside_irq<T: Send + Sync + 'static>(a: Arc<T>) {
    if let Some(last) = Arc::into_inner(a) {
        kernel_hal::thread::spawn(async move { drop(last) });
    }
}

/// A vCPU's descriptor.
pub struct VcpuFd {
    base: KObjectBase,
    flags: Mutex<OpenFlags>,
    vm: Arc<VmFd>,
    id: u32,
    /// `None` while `KVM_RUN` has it.
    state: Mutex<Option<VcpuState>>,
    /// `struct kvm_run`.
    run: Arc<VmObject>,
    /// `KVM_SET_SIGNAL_MASK`: the signals blocked while `KVM_RUN` runs.
    run_sigmask: Mutex<Option<u64>>,
    power: Mutex<Power>,
    /// The interrupt inputs user space drives (`KVM_IRQ_LINE`,
    /// `KVM_INTERRUPT`), read at every entry: from another thread while
    /// `KVM_RUN` has the state.
    lines: AtomicU64,
    /// Set (`READABLE`) when the vCPU has something to do: what a vCPU in
    /// WFI, or powered off, sleeps on.
    wake: Arc<Mutex<EventBus>>,
    /// Stops the next guest entry (see `Vcpu::set_kick`).
    kick: Arc<AtomicBool>,
    /// The hardware vCPU's tag, to kick only the CPU it runs on.
    tag: u64,
    /// The host timer of the guest's timer.
    timer: Mutex<Option<(u64, kernel_hal::deadline::TimerId)>>,
    me: Weak<VcpuFd>,
}

impl_kobject!(VcpuFd);

impl Drop for VcpuFd {
    fn drop(&mut self) {
        if let Some((_, id)) = self.timer.get_mut().take() {
            kernel_hal::timer::timer_cancel(id);
        }
    }
}

/// `struct kvm_run` offsets.
mod run {
    pub const IMMEDIATE_EXIT: usize = 1;
    pub const EXIT_REASON: usize = 8;
    /// The exit's union.
    pub const U: usize = 32;
    /// `kvm_run.s.regs` (after the 256-byte union, `kvm_valid_regs` and
    /// `kvm_dirty_regs`).
    #[cfg_attr(target_arch = "riscv64", allow(dead_code))]
    pub const SYNC_REGS: usize = 32 + 256 + 16;

    pub const EXIT_MMIO: u32 = 6;
    pub const EXIT_INTR: u32 = 10;
    pub const EXIT_INTERNAL_ERROR: u32 = 17;
    pub const EXIT_SYSTEM_EVENT: u32 = 24;
    #[cfg_attr(target_arch = "aarch64", allow(dead_code))]
    pub const EXIT_RISCV_SBI: u32 = 35;

    /// `KVM_INTERNAL_ERROR_EMULATION`.
    pub const INTERNAL_EMULATION: u32 = 1;

    pub const SYSTEM_EVENT_SHUTDOWN: u32 = 1;
    pub const SYSTEM_EVENT_RESET: u32 = 2;
}

/// Why [`VcpuFd::step`] wants the loop to stop or go on.
enum Step {
    /// Back to user space with `kvm_run` filled.
    Exit,
    /// Back to user space with `-EINTR` and `KVM_EXIT_INTR` (aarch64: the
    /// timer's output changed).
    #[cfg_attr(target_arch = "riscv64", allow(dead_code))]
    Intr,
    /// Go back in.
    Again,
    /// A host interrupt: let the scheduler run, then go back in.
    Yield,
    /// WFI: sleep until there is something for the guest.
    Halt,
}

/// `KVM_MP_STATE_RUNNABLE` / `STOPPED`.
const MP_RUNNABLE: u32 = 0;
const MP_STOPPED: u32 = 5;

/// The host's monotonic clock in ns.
fn now_ns() -> u64 {
    kernel_hal::timer::timer_now().as_nanos() as u64
}

impl VcpuFd {
    pub fn id(&self) -> u32 {
        self.id
    }

    /// The signal mask `KVM_RUN` runs with, if `KVM_SET_SIGNAL_MASK` set
    /// one.
    pub fn run_sigmask(&self) -> Option<u64> {
        *self.run_sigmask.lock()
    }

    /// Make the vCPU look at its state again: out of the guest (an IPI to
    /// the CPU it runs on), out of its WFI or power-off sleep.
    fn kick_me(&self) {
        self.kick.store(true, Ordering::SeqCst);
        self.wake.lock().set(Event::READABLE);
        self.vm.guest.tlb().kick_vcpu(self.tag);
    }

    /// Set the interrupt input bits `mask` to `on`; kicks the vCPU when
    /// they changed.
    fn set_lines(&self, mask: u64, on: bool) {
        let old = if on {
            self.lines.fetch_or(mask, Ordering::SeqCst)
        } else {
            self.lines.fetch_and(!mask, Ordering::SeqCst)
        };
        if (old & mask != 0) != on {
            self.kick_me();
        }
    }

    /// PSCI CPU_ON / SBI HART_START from another vCPU: `false` when this
    /// one is already on.
    fn power_on(&self, pc: u64, arg: u64) -> bool {
        {
            let mut p = self.power.lock();
            if p.on || p.start.is_some() {
                return false;
            }
            p.start = Some((pc, arg));
        }
        self.kick_me();
        true
    }

    fn powered(&self) -> bool {
        let p = self.power.lock();
        p.on || p.start.is_some()
    }

    /// Arm (or move, or cancel with `None`) the host timer that kicks this
    /// vCPU when the guest's timer reaches `deadline` (host ns).
    fn arm_timer(&self, deadline: Option<u64>) {
        let mut t = self.timer.lock();
        if t.as_ref().map(|(d, _)| *d) == deadline {
            return;
        }
        if let Some((_, id)) = t.take() {
            kernel_hal::timer::timer_cancel(id);
        }
        let Some(deadline) = deadline else {
            return;
        };
        let me = self.me.clone();
        if let Some(id) = kernel_hal::timer::timer_set_cancellable(
            core::time::Duration::from_nanos(deadline),
            alloc::boxed::Box::new(move |_| {
                let Some(v) = me.upgrade() else {
                    return;
                };
                v.kick_me();
                release_outside_irq(v);
            }),
        ) {
            *t = Some((deadline, id));
        }
    }

    fn put32(&self, off: usize, v: u32) -> LxResult {
        self.run.write(off, &v.to_le_bytes())?;
        Ok(())
    }

    fn put64(&self, off: usize, v: u64) -> LxResult {
        self.run.write(off, &v.to_le_bytes())?;
        Ok(())
    }

    fn get8(&self, off: usize) -> LxResult<u8> {
        let mut b = [0u8; 1];
        self.run.read(off, &mut b)?;
        Ok(b[0])
    }

    fn get64(&self, off: usize) -> LxResult<u64> {
        let mut b = [0u8; 8];
        self.run.read(off, &mut b)?;
        Ok(u64::from_le_bytes(b))
    }

    /// `KVM_RUN`: run until something for user space, a signal, or
    /// `immediate_exit`.
    pub async fn run(&self) -> LxResult<usize> {
        let mut st = self.state.lock().take().ok_or(LxError::EBUSY)?;
        let r = self.run_loop(&mut st).await;
        *self.state.lock() = Some(st);
        r
    }

    async fn run_loop(&self, st: &mut VcpuState) -> LxResult<usize> {
        let guest = self.vm.guest.clone();
        match core::mem::replace(&mut st.pending, Pending::None) {
            Pending::None => {}
            Pending::MmioRead => {
                let v = self.get64(run::U + 8)?;
                st.hw.complete_mmio_read(v);
            }
            Pending::Hypercall => arch::hypercall_return(self, st)?,
        }
        loop {
            if self.get8(run::IMMEDIATE_EXIT)? != 0 {
                return self.intr(st);
            }
            if let Err(e) = crate::process::check_signals() {
                self.intr(st)?;
                return Err(e);
            }
            self.kick.store(false, Ordering::SeqCst);
            // Started by another vCPU, or off.
            let start = {
                let mut p = self.power.lock();
                match p.start.take() {
                    Some(s) => {
                        p.on = true;
                        Some(Some(s))
                    }
                    None if p.on => Some(None),
                    None => None,
                }
            };
            match start {
                None => {
                    // Cleared before the second look, so a wake-up between
                    // the look and the sleep is not lost.
                    self.wake.lock().clear(Event::READABLE);
                    if !self.powered() {
                        self.sleep(st).await?;
                    }
                    continue;
                }
                Some(Some((pc, arg))) => arch::start(self, st, pc, arg),
                Some(None) => {}
            }
            if let Some(step) = arch::before_entry(self, st)? {
                match step {
                    Step::Intr => return self.intr(st),
                    _ => return Ok(0),
                }
            }
            let exit = st.hw.run(guest.root(), guest.tlb());
            arch::after_exit(self, st);
            match self.step(st, &guest, exit)? {
                Step::Exit => {
                    arch::fill_common(self, st)?;
                    return Ok(0);
                }
                Step::Intr => return self.intr(st),
                Step::Again => {}
                Step::Yield => kernel_hal::thread::yield_now().await,
                Step::Halt => {
                    self.wake.lock().clear(Event::READABLE);
                    if !arch::wake_pending(self, st) {
                        self.sleep(st).await?;
                    }
                }
            }
        }
    }

    /// Sleep until kicked (or a signal).
    async fn sleep(&self, st: &mut VcpuState) -> LxResult {
        if let Err(e) = crate::sync::wait_for_event(self.wake.clone(), Event::READABLE).await {
            self.intr(st)?;
            return Err(e);
        }
        Ok(())
    }

    /// End `KVM_RUN` with `KVM_EXIT_INTR` and `-EINTR`.
    fn intr(&self, st: &mut VcpuState) -> LxResult<usize> {
        self.put32(run::EXIT_REASON, run::EXIT_INTR)?;
        arch::fill_common(self, st)?;
        Err(LxError::EINTR)
    }

    /// `KVM_EXIT_INTERNAL_ERROR`: something the kernel cannot do for the
    /// guest (`data` says what).
    fn internal_error(&self, data: [u64; 2]) -> LxResult<Step> {
        self.put32(run::EXIT_REASON, run::EXIT_INTERNAL_ERROR)?;
        self.put32(run::U, run::INTERNAL_EMULATION)?;
        self.put32(run::U + 4, 2)?;
        self.put64(run::U + 8, data[0])?;
        self.put64(run::U + 16, data[1])?;
        Ok(Step::Exit)
    }

    /// `struct kvm_run.mmio`: phys_addr, data[8], len, is_write.
    fn put_mmio(&self, gpa: u64, data: u64, len: u8, write: bool) -> LxResult {
        let mut m = [0u8; 24];
        m[0..8].copy_from_slice(&gpa.to_le_bytes());
        m[8..16].copy_from_slice(&data.to_le_bytes());
        m[16..20].copy_from_slice(&(len as u32).to_le_bytes());
        m[20] = write as u8;
        self.run.write(run::U, &m)?;
        self.put32(run::EXIT_REASON, run::EXIT_MMIO)
    }

    /// `KVM_EXIT_SYSTEM_EVENT` of `kind` (shutdown, reset).
    fn system_event(&self, kind: u32) -> LxResult<Step> {
        self.put32(run::EXIT_REASON, run::EXIT_SYSTEM_EVENT)?;
        self.put32(run::U, kind)?;
        self.put32(run::U + 4, 1)?;
        self.put64(run::U + 8, 0)?;
        Ok(Step::Exit)
    }

    fn step(&self, st: &mut VcpuState, guest: &Guest, exit: Exit) -> LxResult<Step> {
        match exit {
            Exit::Fault { gpa, access } => match guest.handle_fault(gpa as usize, access) {
                Ok(()) => Ok(Step::Again),
                // Nothing mapped there (MMIO), or a write to a read-only
                // slot: the access for user space.
                Err(_) => match st.hw.mmio() {
                    Some(m) if arch::mmio_in_kernel(self, st, &m) => Ok(Step::Again),
                    None => {
                        let pc = st.hw.pc();
                        warn!(
                            "[kvm] vcpu {}: cannot emulate the MMIO access at {:#x} (pc {:#x})",
                            self.id, gpa, pc
                        );
                        self.internal_error([gpa, pc])
                    }
                    Some(m) if m.write => {
                        if self.vm.ioevent(m.gpa, m.len as u32, m.data) {
                            return Ok(Step::Again);
                        }
                        self.put_mmio(m.gpa, m.data, m.len, true)?;
                        Ok(Step::Exit)
                    }
                    Some(m) => {
                        st.pending = Pending::MmioRead;
                        self.put_mmio(m.gpa, 0, m.len, false)?;
                        Ok(Step::Exit)
                    }
                },
            },
            Exit::Wfi => Ok(Step::Halt),
            Exit::Interrupt => Ok(Step::Yield),
            Exit::Unhandled { code, info } => {
                warn!(
                    "[kvm] vcpu {}: unhandled exit {:#x} at {:#x}",
                    self.id, code, info
                );
                self.internal_error([code, info])
            }
            other => arch::step(self, st, other),
        }
    }

    fn with<R>(&self, f: impl FnOnce(&mut VcpuState) -> LxResult<R>) -> LxResult<R> {
        let mut g = self.state.lock();
        let st = g.as_mut().ok_or(LxError::EBUSY)?;
        f(st)
    }

    /// `KVM_GET_ONE_REG` / `KVM_SET_ONE_REG`: `struct kvm_one_reg { u64 id;
    /// u64 addr; }`.
    fn one_reg(&self, arg: usize, set: bool) -> LxResult<usize> {
        let r: [u64; 2] = UserInPtr::<[u64; 2]>::from(arg).read()?;
        let (id, addr) = (r[0], r[1] as usize);
        let size = 1usize << ((id >> 52) & 0xf);
        if size > 16 {
            return Err(LxError::EINVAL);
        }
        if set {
            let bytes = UserInPtr::<u8>::from(addr).read_array(size)?;
            self.with(|st| {
                if arch::set_reg(self, st, id, &bytes) {
                    Ok(0)
                } else {
                    Err(LxError::EINVAL)
                }
            })
        } else {
            let bytes = self.with(|st| arch::get_reg(self, st, id).ok_or(LxError::EINVAL))?;
            UserOutPtr::<u8>::from(addr).write_array(&bytes)?;
            Ok(0)
        }
    }

    /// `KVM_GET_REG_LIST`: `struct kvm_reg_list { u64 n; u64 reg[]; }`.
    fn reg_list(&self, arg: usize) -> LxResult<usize> {
        let list = arch::reg_list();
        let n: u64 = UserInPtr::<u64>::from(arg).read()?;
        UserOutPtr::<u64>::from(arg).write(list.len() as u64)?;
        if (n as usize) < list.len() {
            return Err(LxError::E2BIG);
        }
        UserOutPtr::<u64>::from(arg + 8).write_array(&list)?;
        Ok(0)
    }

    /// The vCPU ioctls that need no fd table and do not sleep.
    fn vcpu_ioctl(&self, cmd: u32, arg: usize) -> LxResult<usize> {
        match cmd {
            ioc::GET_ONE_REG => self.one_reg(arg, false),
            ioc::SET_ONE_REG => self.one_reg(arg, true),
            ioc::GET_REG_LIST => self.reg_list(arg),
            ioc::GET_MP_STATE => {
                let s = if self.powered() {
                    MP_RUNNABLE
                } else {
                    MP_STOPPED
                };
                UserOutPtr::<u32>::from(arg).write(s)?;
                Ok(0)
            }
            ioc::SET_MP_STATE => {
                let s: u32 = UserInPtr::<u32>::from(arg).read()?;
                let mut p = self.power.lock();
                match s {
                    MP_RUNNABLE => p.on = true,
                    MP_STOPPED => {
                        p.on = false;
                        p.start = None;
                    }
                    _ => return Err(LxError::EINVAL),
                }
                drop(p);
                self.kick_me();
                Ok(0)
            }
            ioc::SET_SIGNAL_MASK => {
                // `struct kvm_signal_mask { u32 len; u8 sigset[]; }`
                if arg == 0 {
                    *self.run_sigmask.lock() = None;
                    return Ok(0);
                }
                let len: u32 = UserInPtr::<u32>::from(arg).read()?;
                if len != 8 {
                    return Err(LxError::EINVAL);
                }
                let mask: u64 = UserInPtr::<u64>::from(arg + 4).read()?;
                *self.run_sigmask.lock() = Some(mask);
                Ok(0)
            }
            _ => arch::vcpu_ioctl(self, cmd, arg),
        }
    }
}

// ------------------------------------------------------------- FileLike

macro_rules! anon_file {
    ($t:ty, $name:expr, $ioctl:ident, { $($extra:item)* }) => {
        #[async_trait]
        impl FileLike for $t {
            fn flags(&self) -> OpenFlags {
                *self.flags.lock()
            }
            fn link_name(&self) -> String {
                String::from($name)
            }
            fn set_flags(&self, f: OpenFlags) -> LxResult {
                self.flags.lock().take_settable(f);
                Ok(())
            }
            async fn read(&self, _buf: &mut [u8]) -> LxResult<usize> {
                Err(LxError::EINVAL)
            }
            fn write(&self, _buf: &[u8]) -> LxResult<usize> {
                Err(LxError::EINVAL)
            }
            async fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> LxResult<usize> {
                Err(LxError::EINVAL)
            }
            fn poll(&self, _events: PollEvents) -> LxResult<PollStatus> {
                Ok(PollStatus::default())
            }
            async fn async_poll(&self, events: PollEvents) -> LxResult<PollStatus> {
                self.poll(events)
            }
            fn ioctl(&self, request: usize, arg1: usize, _: usize, _: usize) -> LxResult<usize> {
                self.$ioctl(request as u32, arg1)
            }
            $($extra)*
        }
    };
}

anon_file!(VmFd, "anon_inode:kvm-vm", vm_ioctl, {});
#[cfg(target_arch = "aarch64")]
anon_file!(arch::ChipFd, "anon_inode:kvm-arm-vgic-v2", chip_ioctl, {});
#[cfg(target_arch = "riscv64")]
anon_file!(arch::ChipFd, "anon_inode:kvm-riscv-aia", chip_ioctl, {});
anon_file!(VcpuFd, "anon_inode:kvm-vcpu", vcpu_ioctl, {
    /// The `kvm_run` page (`mmap` of the vCPU fd).
    fn get_vmo(&self, offset: usize, len: usize) -> LxResult<Arc<VmObject>> {
        if offset != 0 || len > VCPU_MMAP_SIZE {
            return Err(LxError::EINVAL);
        }
        Ok(self.run.clone())
    }
    fn get_vmo_shared(&self, offset: usize, len: usize) -> LxResult<(Arc<VmObject>, usize)> {
        if !offset.is_multiple_of(PAGE_SIZE) || offset + len > VCPU_MMAP_SIZE {
            return Err(LxError::EINVAL);
        }
        Ok((self.run.clone(), offset))
    }
});
