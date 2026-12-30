//! `/dev/kvm`: Linux's KVM API over the kernel's own vCPUs (phase 3 of
//! "Plan: KVM en Eclipse OS", design B).
//!
//! Three kinds of descriptor, as in Linux:
//!
//! - `/dev/kvm` itself ([`KvmDev`]): version, capabilities, the CPUID the
//!   machine can offer, and `KVM_CREATE_VM`.
//! - a VM ([`VmFd`]): a [`Guest`] (its physical address space, a VMAR whose
//!   second-stage faults the kernel answers), memory slots, `KVM_CREATE_VCPU`.
//! - a vCPU ([`VcpuFd`]): registers, CPUID, MSRs, `KVM_RUN`, and the
//!   `struct kvm_run` page user space maps to see why the guest stopped.
//!
//! What needs the fd table or has to sleep (`CREATE_VM`, `CREATE_VCPU`,
//! `RUN`) is dispatched by `sys_ioctl` in linux-syscall; the rest is here.
//!
//! A memory slot maps the VMOs behind the caller's address range into the
//! guest's VMAR, lazily: guest RAM and the process's mapping of it are the
//! same pages, as with Linux's KVM. What the process maps at that address
//! later does not follow (Linux would follow it through the MMU notifier);
//! QEMU does not remap guest RAM behind a slot.
//!
//! x86_64 only for now, the first `/dev/kvm` port; AMD and Intel.

use super::x86_hyperv as hv;
use super::x86_irqchip::{Ioapic, Pic, Pit};
use super::x86_lapic::{self as lapic, Effect, Lapic, Message};
use super::*;
use crate::sync::{Event, EventBus};
use alloc::collections::BTreeMap;
use alloc::sync::Weak;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use kernel_hal::user::{UserInPtr, UserOutPtr};
use kernel_hal::vcpu::{CpuidEntry, Exit, GuestDr, Regs, Sregs, Vcpu};
use kernel_hal::MMUFlags;
use lock::Mutex;
use zircon_object::hypervisor::Guest;
use zircon_object::object::*;
use zircon_object::vm::{VmObject, PAGE_SIZE};
use zircon_object::ZxError;

mod emulate;
mod insn;
pub use super::kvm_common::IoEventFdArgs;
use super::kvm_common::{self, IoEvent, Slot};
/// The state-ioctl layouts and the capability and routing tables: declared
/// in `fs` too, so the host build has them and their tests run (see
/// `fs::kvm_state`).
use crate::fs::kvm_state as state;
pub use crate::fs::kvm_tables::MAX_VCPUS;
use crate::fs::kvm_tables::{self as tables, default_routes, Route, MAX_ROUTES};
use emulate::Pending;

/// The ioctl numbers (`KVMIO` = 0xAE).
pub mod ioc {
    pub const CREATE_DEVICE: u32 = 0xc00c_aee0;
    pub const GET_API_VERSION: u32 = 0xae00;
    pub const CREATE_VM: u32 = 0xae01;
    pub const GET_MSR_INDEX_LIST: u32 = 0xc004_ae02;
    pub const CHECK_EXTENSION: u32 = 0xae03;
    pub const GET_VCPU_MMAP_SIZE: u32 = 0xae04;
    pub const GET_SUPPORTED_CPUID: u32 = 0xc008_ae05;
    pub const CREATE_VCPU: u32 = 0xae41;
    pub const SET_USER_MEMORY_REGION: u32 = 0x4020_ae46;
    pub const SET_TSS_ADDR: u32 = 0xae47;
    pub const SET_IDENTITY_MAP_ADDR: u32 = 0x4008_ae48;
    pub const RUN: u32 = 0xae80;
    pub const GET_REGS: u32 = 0x8090_ae81;
    pub const SET_REGS: u32 = 0x4090_ae82;
    pub const GET_SREGS: u32 = 0x8138_ae83;
    pub const SET_SREGS: u32 = 0x4138_ae84;
    pub const GET_MSRS: u32 = 0xc008_ae88;
    pub const SET_MSRS: u32 = 0x4008_ae89;
    pub const SET_CPUID2: u32 = 0x4008_ae90;
    pub const GET_CPUID2: u32 = 0xc008_ae91;
    pub const INTERRUPT: u32 = 0x4004_ae86;
    pub const GET_FPU: u32 = 0x81a0_ae8c;
    pub const SET_FPU: u32 = 0x41a0_ae8d;
    pub const GET_MP_STATE: u32 = 0x8004_ae98;
    pub const SET_MP_STATE: u32 = 0x4004_ae99;
    pub const GET_VCPU_EVENTS: u32 = 0x8040_ae9f;
    pub const SET_VCPU_EVENTS: u32 = 0x4040_aea0;
    pub const GET_XSAVE: u32 = 0x9000_aea4;
    pub const SET_XSAVE: u32 = 0x5000_aea5;
    pub const GET_XCRS: u32 = 0x8188_aea6;
    pub const SET_XCRS: u32 = 0x4188_aea7;
    pub const SET_SIGNAL_MASK: u32 = 0x4004_ae8b;
    pub const GET_TSC_KHZ: u32 = 0xaea3;
    pub const GET_DEBUGREGS: u32 = 0x8080_aea1;
    pub const SET_DEBUGREGS: u32 = 0x4080_aea2;
    pub const X86_SETUP_MCE: u32 = 0x4008_ae9c;
    pub const X86_GET_MCE_CAP_SUPPORTED: u32 = 0x8008_ae9d;
    pub const IOEVENTFD: u32 = 0x4040_ae79;
    pub const GET_DIRTY_LOG: u32 = 0x4010_ae42;
    pub const GET_CLOCK: u32 = 0x8030_ae7c;
    pub const ENABLE_CAP: u32 = 0x4068_aea3;
    pub const SET_GSI_ROUTING: u32 = 0x4008_ae6a;
    pub const IRQ_LINE: u32 = 0x4008_ae61;
    pub const SIGNAL_MSI: u32 = 0x4020_aea5;
    pub const IRQFD: u32 = 0x4020_ae76;
    pub const GET_LAPIC: u32 = 0x8400_ae8e;
    pub const SET_LAPIC: u32 = 0x4400_ae8f;
    pub const NMI: u32 = 0xae9a;
    pub const TPR_ACCESS_REPORTING: u32 = 0xc028_ae92;
    pub const SET_VAPIC_ADDR: u32 = 0x4008_ae93;
    pub const SET_CLOCK: u32 = 0x4030_ae7b;
    pub const CREATE_IRQCHIP: u32 = 0xae60;
    pub const GET_IRQCHIP: u32 = 0xc208_ae62;
    pub const SET_IRQCHIP: u32 = 0x8208_ae63;
    pub const CREATE_PIT2: u32 = 0x4040_ae77;
    pub const GET_PIT2: u32 = 0x8070_ae9f;
    pub const SET_PIT2: u32 = 0x4070_aea0;
    pub const REINJECT_CONTROL: u32 = 0xae71;
    pub const GET_SUPPORTED_HV_CPUID: u32 = 0xc008_aec1;
    pub const HYPERV_EVENTFD: u32 = 0x4018_aebd;
}

/// `KVM_API_VERSION`.
pub const API_VERSION: usize = 12;

/// The bytes of the vCPU mapping: `struct kvm_run` in the first page, the
/// data of port I/O in the second (KVM's `KVM_PIO_PAGE_OFFSET`).
pub const VCPU_MMAP_SIZE: usize = 2 * PAGE_SIZE;
const PIO_OFFSET: usize = PAGE_SIZE;

/// The most memory slots (`KVM_CAP_NR_MEMSLOTS`).
pub use super::kvm_common::MAX_SLOTS;

/// The bytes of `struct kvm_irqchip`.
const IRQCHIP_SIZE: usize = 520;

// ------------------------------------------------------------- /dev/kvm

/// The `/dev/kvm` node (char 10:232).
pub struct KvmDev {
    inode_id: usize,
}

impl KvmDev {
    pub fn new() -> Self {
        KvmDev {
            inode_id: rcore_fs_devfs::DevFS::new_inode_id(),
        }
    }

    /// Whether this machine can run guests (VT-x or AMD-V, not `kvm=off`):
    /// without, there is no `/dev/kvm`, as on Linux without the module.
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
        ioc::CHECK_EXTENSION => Ok(tables::check_extension(arg, MAX_SLOTS as usize)),
        ioc::GET_VCPU_MMAP_SIZE => Ok(VCPU_MMAP_SIZE),
        ioc::GET_SUPPORTED_CPUID => write_cpuid2(arg, &supported_cpuid()),
        ioc::GET_MSR_INDEX_LIST => {
            let list: Vec<u32> = SAVED_MSRS.iter().copied().chain(hv::msr_list()).collect();
            write_msr_list(arg, &list)
        }
        ioc::GET_SUPPORTED_HV_CPUID => write_cpuid2(arg, &hv_cpuid()),
        ioc::X86_GET_MCE_CAP_SUPPORTED => {
            UserOutPtr::<u64>::from(arg).write(tables::mce_cap_supported())?;
            Ok(0)
        }
        _ => Err(LxError::ENOTTY),
    }
}

/// `KVM_GET_SUPPORTED_HV_CPUID`: the Hyper-V leaves.
fn hv_cpuid() -> Vec<CpuidEntry> {
    hv::supported_cpuid(MAX_VCPUS as u32)
        .iter()
        .map(|&(function, eax, ebx, ecx, edx)| CpuidEntry {
            function,
            index: 0,
            flags: 0,
            eax,
            ebx,
            ecx,
            edx,
            padding: [0; 3],
        })
        .collect()
}

/// The MSRs user space saves and restores (`KVM_GET_MSR_INDEX_LIST`).
const SAVED_MSRS: &[u32] = &[
    0x174,
    0x175,
    0x176,       // SYSENTER
    0x277,       // PAT
    0xc000_0080, // EFER
    0xc000_0081,
    0xc000_0082,
    0xc000_0083,
    0xc000_0084, // STAR LSTAR CSTAR SFMASK
    0xc000_0102, // KERNEL_GS_BASE
    0xc000_0103, // TSC_AUX
    0x10,        // TSC
];

/// `struct kvm_msr_list { u32 nmsrs; u32 indices[]; }`: `E2BIG` (with the
/// count written) when the caller's array is too small.
fn write_msr_list(arg: usize, list: &[u32]) -> LxResult<usize> {
    let room: u32 = UserInPtr::<u32>::from(arg).read()?;
    UserOutPtr::<u32>::from(arg).write(list.len() as u32)?;
    if (room as usize) < list.len() {
        return Err(LxError::E2BIG);
    }
    UserOutPtr::<u32>::from(arg + 4).write_array(list)?;
    Ok(0)
}

/// `struct kvm_cpuid2 { u32 nent; u32 padding; struct kvm_cpuid_entry2
/// entries[]; }`, written.
fn write_cpuid2(arg: usize, entries: &[CpuidEntry]) -> LxResult<usize> {
    let room: u32 = UserInPtr::<u32>::from(arg).read()?;
    if (room as usize) < entries.len() {
        UserOutPtr::<u32>::from(arg).write(entries.len() as u32)?;
        return Err(LxError::E2BIG);
    }
    UserOutPtr::<u32>::from(arg).write(entries.len() as u32)?;
    UserOutPtr::<CpuidEntry>::from(arg + 8).write_array(entries)?;
    Ok(0)
}

fn read_cpuid2(arg: usize) -> LxResult<Vec<CpuidEntry>> {
    let n: u32 = UserInPtr::<u32>::from(arg).read()?;
    if n as usize > 256 {
        return Err(LxError::E2BIG);
    }
    Ok(UserInPtr::<CpuidEntry>::from(arg + 8).read_array(n as usize)?)
}

/// The CPUID a guest may be given: the host's, without what this kernel
/// does not virtualize (VMX/SVM, MONITOR, x2APIC, the TSC deadline timer,
/// Intel PT, SGX, MPX, AMX, ...: [`super::x86_cpuid`]) and with the
/// hypervisor bit.
fn supported_cpuid() -> Vec<CpuidEntry> {
    use core::arch::x86_64::__cpuid_count;
    let mut out = Vec::new();
    let mut push = |function: u32, index: u32, indexed: bool| {
        let r = __cpuid_count(function, index);
        out.push(CpuidEntry {
            function,
            index,
            flags: if indexed {
                kernel_hal::vcpu::CPUID_FLAG_SIGNIFICANT_INDEX
            } else {
                0
            },
            eax: r.eax,
            ebx: r.ebx,
            ecx: r.ecx,
            edx: r.edx,
            padding: [0; 3],
        });
    };
    let max = __cpuid_count(0, 0).eax.min(0xd);
    for leaf in 0..=max {
        match leaf {
            4 => {
                for sub in 0..8 {
                    push(leaf, sub, true);
                }
            }
            7 | 0xb => {
                push(leaf, 0, true);
                push(leaf, 1, true);
            }
            0xd => {
                for sub in 0..64 {
                    push(leaf, sub, true);
                }
            }
            _ => push(leaf, 0, false),
        }
    }
    let max_ext = __cpuid_count(0x8000_0000, 0).eax.min(0x8000_0008);
    for leaf in 0x8000_0000..=max_ext {
        push(leaf, 0, false);
    }
    // SVM's own leaf, for a nested guest (AMD-V hosts only).
    if __cpuid_count(0x8000_0000, 0).eax >= 0x8000_000a
        && __cpuid_count(0x8000_0001, 0).ecx & (1 << 2) != 0
    {
        push(0x8000_000a, 0, false);
    }
    // Only what this kernel virtualizes (no Intel PT, SGX, MPX, AMX, ...):
    // see `x86_cpuid`.
    out.retain_mut(|e| {
        let mut r = [e.eax, e.ebx, e.ecx, e.edx];
        let keep = super::x86_cpuid::mask_supported(e.function, e.index, &mut r);
        // The virtual PMU, only when the host has a PMU of its own.
        if let Some(caps) = kernel_hal::vcpu::vpmu_caps() {
            super::x86_cpuid::offer_pmu(e.function, &mut r, &caps);
        }
        [e.eax, e.ebx, e.ecx, e.edx] = r;
        keep
    });
    // KVM's own leaves: the "KVMKVMKVM" signature and the paravirtual
    // features offered: CLOCKSOURCE (0, kvmclock on the old MSRs),
    // NOP_IO_DELAY (1), CLOCKSOURCE2 (3, the new MSRs) and
    // CLOCKSOURCE_STABLE_BIT (24).
    let sig = *b"KVMKVMKVM\0\0\0";
    let word = |i: usize| u32::from_le_bytes([sig[i], sig[i + 1], sig[i + 2], sig[i + 3]]);
    out.push(CpuidEntry {
        function: KVM_CPUID_SIGNATURE,
        index: 0,
        flags: 0,
        eax: KVM_CPUID_FEATURES,
        ebx: word(0),
        ecx: word(4),
        edx: word(8),
        padding: [0; 3],
    });
    out.push(CpuidEntry {
        function: KVM_CPUID_FEATURES,
        index: 0,
        flags: 0,
        // CLOCKSOURCE, NOP_IO_DELAY, CLOCKSOURCE2, ASYNC_PF, ASYNC_PF_INT,
        // CLOCKSOURCE_STABLE_BIT.
        eax: (1 << 0) | (1 << 1) | (1 << 3) | (1 << 4) | (1 << 14) | (1 << 24),
        ebx: 0,
        ecx: 0,
        edx: 0,
        padding: [0; 3],
    });
    out
}

const KVM_CPUID_SIGNATURE: u32 = 0x4000_0000;
const KVM_CPUID_FEATURES: u32 = 0x4000_0001;

// ------------------------------------------------------------- a VM

/// A VM's descriptor.
pub struct VmFd {
    base: KObjectBase,
    flags: Mutex<OpenFlags>,
    guest: Arc<Guest>,
    slots: Mutex<BTreeMap<u32, Slot>>,
    vcpus: Mutex<Vec<u32>>,
    ioevents: Mutex<Vec<IoEvent>>,
    /// `KVM_SET_CLOCK`: what to add to the host's monotonic clock (ns) for
    /// the guest's `kvmclock`.
    clock_offset: Mutex<i64>,
    /// The last IA32_TSC user space wrote (value, host TSC then, offset
    /// given): a vCPU written the same value within a second gets the same
    /// offset, so the vCPUs' TSCs agree (KVM's `kvm_synchronize_tsc`).
    tsc_sync: Mutex<Option<(u64, u64, u64)>>,
    /// `KVM_CAP_SPLIT_IRQCHIP` is on: the local APICs are the kernel's.
    split: AtomicBool,
    /// `KVM_CREATE_IRQCHIP`: the PICs and the IOAPIC (and the local APICs)
    /// are the kernel's.
    chips: Mutex<Option<Chips>>,
    /// `chips` is there (read without its lock).
    full: AtomicBool,
    /// `KVM_CREATE_PIT2`: the PIT, and the host timer of its channel 0.
    pit: Mutex<Option<Pit>>,
    pit_timer: Mutex<Option<kernel_hal::deadline::TimerId>>,
    /// The IOAPIC's pins in user space: GSIs below this whose EOI user space
    /// must hear of (`KVM_EXIT_IOAPIC_EOI`).
    ioapic_pins: AtomicU32,
    /// Every vCPU, for interrupt delivery.
    vcpu_fds: Mutex<Vec<Weak<VcpuFd>>>,
    /// `KVM_SET_GSI_ROUTING`: where each GSI goes.
    routes: Mutex<BTreeMap<u32, Vec<Route>>>,
    /// `KVM_IRQFD`s: eventfd, GSI, the hook on the eventfd, and the
    /// resample eventfd (`KVM_IRQFD_FLAG_RESAMPLE`).
    irqfds: Mutex<Vec<Irqfd>>,
    /// The Hyper-V partition MSRs.
    hv: Mutex<hv::Partition>,
    /// `KVM_HYPERV_EVENTFD`: the eventfd of each connection id that
    /// HvSignalEvent signals in the kernel.
    hv_events: Mutex<BTreeMap<u32, Arc<crate::fs::eventfd::EventFd>>>,
    me: Weak<VmFd>,
}

impl_kobject!(VmFd);

/// One `KVM_IRQFD`.
struct Irqfd {
    efd: Arc<crate::fs::eventfd::EventFd>,
    gsi: u32,
    hook: u64,
    resample: Option<Arc<crate::fs::eventfd::EventFd>>,
}

impl Drop for VmFd {
    fn drop(&mut self) {
        if let Some(id) = self.pit_timer.get_mut().take() {
            kernel_hal::timer::timer_cancel(id);
        }
    }
}

/// The full irqchip's PICs and IOAPIC.
struct Chips {
    pic: Pic,
    ioapic: Ioapic,
}

/// Who drives a chip pin (each pin is the OR of its sources).
const SRC_USER: u32 = 1 << 0;
const SRC_PIT: u32 = 1 << 1;
const SRC_IRQFD: u32 = 1 << 2;

/// `KVM_CREATE_VM`: machine type 0 only.
pub fn create_vm(kind: usize) -> LxResult<Arc<VmFd>> {
    if kind != 0 {
        return Err(LxError::EINVAL);
    }
    VmFd::new()
}

impl VmFd {
    /// `KVM_CREATE_VM` with machine type 0.
    pub fn new() -> LxResult<Arc<Self>> {
        let guest = Guest::new().map_err(|e| match e {
            ZxError::NOT_SUPPORTED => LxError::ENODEV,
            _ => LxError::ENOMEM,
        })?;
        Ok(Arc::new_cyclic(|me| VmFd {
            base: KObjectBase::new(),
            flags: Mutex::new(OpenFlags::RDWR | OpenFlags::CLOEXEC),
            guest,
            slots: Mutex::new(BTreeMap::new()),
            vcpus: Mutex::new(Vec::new()),
            ioevents: Mutex::new(Vec::new()),
            clock_offset: Mutex::new(0),
            tsc_sync: Mutex::new(None),
            split: AtomicBool::new(false),
            chips: Mutex::new(None),
            full: AtomicBool::new(false),
            pit: Mutex::new(None),
            pit_timer: Mutex::new(None),
            ioapic_pins: AtomicU32::new(0),
            vcpu_fds: Mutex::new(Vec::new()),
            routes: Mutex::new(BTreeMap::new()),
            irqfds: Mutex::new(Vec::new()),
            hv: Mutex::new(hv::Partition::new(kernel_hal::cpu::tsc_hz())),
            hv_events: Mutex::new(BTreeMap::new()),
            me: me.clone(),
        }))
    }

    pub fn guest(&self) -> &Arc<Guest> {
        &self.guest
    }

    /// `KVM_CREATE_DEVICE`: no device type is offered here (the interrupt
    /// controllers are `KVM_CREATE_IRQCHIP`'s).
    pub fn create_device(self: &Arc<Self>, _arg: usize) -> LxResult<Option<Arc<dyn FileLike>>> {
        Err(LxError::ENODEV)
    }

    /// `KVM_CREATE_VCPU`: the vCPU object, for the caller to install.
    pub fn create_vcpu(self: &Arc<Self>, id: usize) -> LxResult<Arc<VcpuFd>> {
        let mut ids = self.vcpus.lock();
        if id >= MAX_VCPUS || ids.len() >= MAX_VCPUS {
            return Err(LxError::EINVAL);
        }
        if ids.contains(&(id as u32)) {
            return Err(LxError::EEXIST);
        }
        let hw = Vcpu::new(self.guest.root()).map_err(|e| match e {
            kernel_hal::vcpu::VcpuError::Unsupported => LxError::ENODEV,
            kernel_hal::vcpu::VcpuError::NoMemory => LxError::ENOMEM,
        })?;
        let mut hw = hw;
        let kick = Arc::new(AtomicBool::new(false));
        hw.set_kick(kick.clone());
        let tag = hw.tag();
        let hv_insn = hw.hypercall_insn();
        let tsc_off = hw.tsc_offset();
        let run = VmObject::new_paged(VCPU_MMAP_SIZE / PAGE_SIZE);
        ids.push(id as u32);
        let v = Arc::new_cyclic(|me| VcpuFd {
            base: KObjectBase::new(),
            flags: Mutex::new(OpenFlags::RDWR | OpenFlags::CLOEXEC),
            vm: self.clone(),
            id: id as u32,
            state: Mutex::new(Some(VcpuState {
                hw,
                pending: Pending::None,
                ext: None,
                user_window: false,
                clock_version: 0,
                emul_log: Vec::new(),
                mmio_writes: Vec::new(),
                nested_exit: false,
                vmcb_buf: Vec::new(),
                vmcb12: Vec::new(),
                retry_rip: None,
                npt02: None,
            })),
            run,
            run_sigmask: Mutex::new(None),
            apic: Mutex::new(Lapic::new(id as u32)),
            wake: EventBus::new(),
            kick,
            tag,
            timer: Mutex::new(None),
            hv: Mutex::new(hv::VpHv::new(id as u32)),
            hv_timer: Mutex::new(None),
            tsc_off: AtomicU64::new(tsc_off),
            hv_vp: AtomicU32::new(id as u32),
            hv_insn,
            me: me.clone(),
        });
        let mut list = self.vcpu_fds.lock();
        list.retain(|w| w.strong_count() > 0);
        list.push(Arc::downgrade(&v));
        Ok(v)
    }

    /// The local APICs are in the kernel: a split or a full irqchip.
    pub fn lapic_in_kernel(&self) -> bool {
        self.split.load(Ordering::Relaxed) || self.full()
    }

    /// `KVM_CREATE_IRQCHIP` was done: PICs and IOAPIC here too.
    fn full(&self) -> bool {
        self.full.load(Ordering::Relaxed)
    }

    /// Send an interrupt message to the local APICs it is for; `from` is
    /// the sender of an IPI (for the "self" shorthands). Returns how many
    /// took it.
    fn deliver(&self, m: Message, from: Option<u32>) -> usize {
        if m.mode == lapic::mode::INIT && m.deassert {
            return 0;
        }
        let vcpus: Vec<Arc<VcpuFd>> = self
            .vcpu_fds
            .lock()
            .iter()
            .filter_map(|w| w.upgrade())
            .collect();
        let mut n = 0;
        for v in vcpus {
            let to = match m.shorthand {
                1 => from == Some(v.id),
                2 => true,
                3 => from != Some(v.id),
                _ => v.apic.lock().matches(m.dest, m.logical),
            };
            if to && v.accept(&m) {
                n += 1;
                // Lowest priority: the first that takes it is enough.
                if m.mode == lapic::mode::LOWEST {
                    break;
                }
            }
        }
        n
    }

    /// `source` drives GSI `gsi` to `level`: its MSIs go out when it is
    /// raised, its chip pins follow it. Returns how many local APICs took
    /// an interrupt.
    fn set_gsi(&self, gsi: u32, source: u32, level: bool) -> usize {
        let routes: Vec<Route> = self.routes.lock().get(&gsi).cloned().unwrap_or_default();
        let mut msgs: Vec<(Option<usize>, Message)> = Vec::new();
        let mut sints: Vec<(u32, u8)> = Vec::new();
        let mut pic_up = false;
        {
            let mut chips = self.chips.lock();
            for r in routes {
                match (r, chips.as_mut()) {
                    (Route::Msi(a, d), _) => {
                        if level {
                            msgs.push((None, Message::msi(a, d)));
                        }
                    }
                    (Route::Pic(pin), Some(c)) => pic_up |= c.pic.set_irq(pin, source, level),
                    (Route::Ioapic(pin), Some(c)) => {
                        if let Some((p, m)) = c.ioapic.set_irq(pin as usize, source, level) {
                            msgs.push((Some(p), m));
                        }
                    }
                    (Route::HvSint(vp, sint), _) => {
                        if level {
                            sints.push((vp, sint));
                        }
                    }
                    _ => {}
                }
            }
        }
        if pic_up {
            self.kick_pic();
        }
        let mut n = 0;
        for (vp, sint) in sints {
            if let Some(v) = self.vcpu_by_vp(vp) {
                n += v.hv_sint(sint) as usize;
            }
        }
        n + self.send(msgs)
    }

    /// The vCPU whose Hyper-V VP index is `vp`.
    fn vcpu_by_vp(&self, vp: u32) -> Option<Arc<VcpuFd>> {
        self.vcpu_fds
            .lock()
            .iter()
            .filter_map(|w| w.upgrade())
            .find(|v| v.hv.lock().vp_index == vp)
    }

    /// SINT `sint` of VP `vp` was acknowledged: the irqfds on GSIs routed
    /// to it resample (QEMU sends a waiting message then).
    fn hv_acked(&self, vp: u32, sint: u8) {
        let gsis: Vec<u32> = self
            .routes
            .lock()
            .iter()
            .filter(|(_, r)| r.contains(&Route::HvSint(vp, sint)))
            .map(|(g, _)| *g)
            .collect();
        if gsis.is_empty() {
            return;
        }
        let fds: Vec<Arc<crate::fs::eventfd::EventFd>> = self
            .irqfds
            .lock()
            .iter()
            .filter(|i| gsis.contains(&i.gsi))
            .filter_map(|i| i.resample.clone())
            .collect();
        for f in fds {
            f.signal(1);
        }
    }

    /// `KVM_HYPERV_EVENTFD`: connection `conn`'s HvSignalEvent signals
    /// `efd` (or no longer, with `KVM_HYPERV_EVENTFD_DEASSIGN`).
    pub fn hyperv_eventfd(
        &self,
        conn: u32,
        flags: u32,
        efd: Option<Arc<crate::fs::eventfd::EventFd>>,
    ) -> LxResult<usize> {
        if conn as u64 & !hv::CONN_ID_MASK != 0 || flags & !1 != 0 {
            return Err(LxError::EINVAL);
        }
        let mut map = self.hv_events.lock();
        if flags & 1 != 0 {
            return match map.remove(&conn) {
                Some(_) => Ok(0),
                None => Err(LxError::ENOENT),
            };
        }
        let efd = efd.ok_or(LxError::EBADF)?;
        if map.contains_key(&conn) {
            return Err(LxError::EEXIST);
        }
        map.insert(conn, efd);
        Ok(0)
    }

    /// Deliver what the chips or MSIs sent; an IOAPIC interrupt no local
    /// APIC took frees its pin.
    fn send(&self, msgs: Vec<(Option<usize>, Message)>) -> usize {
        let mut n = 0;
        for (pin, m) in msgs {
            let got = self.deliver(m, None);
            if got == 0 {
                if let (Some(p), Some(c)) = (pin, self.chips.lock().as_mut()) {
                    c.ioapic.undelivered(p);
                }
            }
            n += got;
        }
        n
    }

    /// The PIC's INTR went up: look at it, every vCPU whose LINT0 takes it.
    fn kick_pic(&self) {
        let vcpus: Vec<Arc<VcpuFd>> = self
            .vcpu_fds
            .lock()
            .iter()
            .filter_map(|w| w.upgrade())
            .collect();
        for v in vcpus {
            if v.apic.lock().accepts_pic() {
                v.kick_me();
            }
        }
    }

    /// `gpa` is in the IOAPIC's window.
    fn ioapic_at(&self, gpa: u64) -> bool {
        self.chips
            .lock()
            .as_ref()
            .is_some_and(|c| c.ioapic.handles(gpa))
    }

    /// The PIC's INTR line (full irqchip).
    fn pic_output(&self) -> bool {
        self.chips.lock().as_ref().is_some_and(|c| c.pic.output())
    }

    /// INTA: the PIC's vector.
    fn pic_ack(&self) -> Option<u8> {
        self.chips.lock().as_mut().map(|c| c.pic.ack())
    }

    /// A local APIC ended a level-triggered `vector`: the IOAPIC here frees
    /// its pins and sends again those still high.
    fn ioapic_eoi(&self, vector: u8) {
        let again: Vec<(Option<usize>, Message)> = match self.chips.lock().as_mut() {
            Some(c) => c
                .ioapic
                .eoi(vector)
                .into_iter()
                .map(|(p, m)| (Some(p), m))
                .collect(),
            None => return,
        };
        self.send(again);
    }

    /// A guest access to the PICs' or the PIT's ports: the value of an
    /// `in`, `None` when the port is not theirs (user space has it).
    fn chip_io(&self, port: u16, out: bool, value: u8) -> Option<u8> {
        if Pic::handles(port) && self.full() {
            let (v, up) = {
                let mut g = self.chips.lock();
                let pic = &mut g.as_mut()?.pic;
                if out {
                    (0, pic.write(port, value))
                } else {
                    (pic.read(port), pic.output())
                }
            };
            if up {
                self.kick_pic();
            }
            return Some(v);
        }
        if Pit::handles(port) {
            let mut g = self.pit.lock();
            let pit = g.as_mut()?;
            let now = now_ns();
            if !out {
                return Some(pit.read(port, now));
            }
            if pit.write(port, value, now) {
                self.arm_pit(pit);
            }
            return Some(0);
        }
        None
    }

    /// Set the host timer of PIT channel 0 as `pit` has it now (call with
    /// the PIT's lock held, so its generation is the current one).
    fn arm_pit(&self, pit: &Pit) {
        let old = self.pit_timer.lock().take();
        if let Some(id) = old {
            kernel_hal::timer::timer_cancel(id);
        }
        let Some(deadline) = pit.deadline(now_ns()) else {
            return;
        };
        let gen = pit.gen;
        let me = self.me.clone();
        let id = kernel_hal::timer::timer_set_cancellable(
            core::time::Duration::from_nanos(deadline),
            alloc::boxed::Box::new(move |_| {
                let Some(vm) = me.upgrade() else {
                    return;
                };
                let fire = {
                    let mut g = vm.pit.lock();
                    match g.as_mut() {
                        Some(p) => {
                            let fire = p.fire(gen);
                            // Periodic: the next round (a one-shot has none).
                            if fire {
                                vm.arm_pit(p);
                            }
                            fire
                        }
                        None => false,
                    }
                };
                if fire {
                    vm.set_gsi(0, SRC_PIT, true);
                    vm.set_gsi(0, SRC_PIT, false);
                }
                release_outside_irq(vm);
            }),
        );
        *self.pit_timer.lock() = id;
    }

    /// The IOAPIC in user space must hear of the EOI of `vector`: a
    /// level-triggered route of one of its pins sends it.
    fn ioapic_handles(&self, vector: u8) -> bool {
        let pins = self.ioapic_pins.load(Ordering::Relaxed);
        tables::eoi_to_user(&self.routes.lock(), pins, vector)
    }

    /// `KVM_IRQFD`, with the eventfd its `fd` names already looked up.
    ///
    /// With `KVM_IRQFD_FLAG_RESAMPLE`, `resample` is signalled when the
    /// guest acknowledges the interrupt: a Hyper-V SINT's EOM or EOI; any
    /// other route at once (it is an edge here).
    pub fn irqfd(
        &self,
        gsi: u32,
        flags: u32,
        efd: Option<Arc<crate::fs::eventfd::EventFd>>,
        resample: Option<Arc<crate::fs::eventfd::EventFd>>,
    ) -> LxResult<usize> {
        const DEASSIGN: u32 = 1;
        const RESAMPLE: u32 = 2;
        if flags & !(DEASSIGN | RESAMPLE) != 0
            || !self.lapic_in_kernel()
            || gsi as usize >= MAX_ROUTES
        {
            return Err(LxError::EINVAL);
        }
        let efd = efd.ok_or(LxError::EBADF)?;
        let mut list = self.irqfds.lock();
        if flags & DEASSIGN != 0 {
            list.retain(|i| {
                let gone = Arc::ptr_eq(&i.efd, &efd) && i.gsi == gsi;
                if gone {
                    i.efd.remove_hook(i.hook);
                }
                !gone
            });
            return Ok(0);
        }
        let resample = if flags & RESAMPLE != 0 {
            Some(resample.ok_or(LxError::EBADF)?)
        } else {
            None
        };
        if list.iter().any(|i| Arc::ptr_eq(&i.efd, &efd)) {
            return Err(LxError::EBUSY);
        }
        let weak_resample = resample.as_ref().map(Arc::downgrade);
        let vm = self.me.clone();
        let weak_efd = Arc::downgrade(&efd);
        let hook: crate::fs::eventfd::Hook = Arc::new(move || {
            if let (Some(vm), Some(e)) = (vm.upgrade(), weak_efd.upgrade()) {
                if e.take() != 0 {
                    vm.set_gsi(gsi, SRC_IRQFD, true);
                    vm.set_gsi(gsi, SRC_IRQFD, false);
                    let sint = vm
                        .routes
                        .lock()
                        .get(&gsi)
                        .map_or(false, |r| r.iter().any(|r| matches!(r, Route::HvSint(..))));
                    if !sint {
                        if let Some(r) = weak_resample.as_ref().and_then(|w| w.upgrade()) {
                            r.signal(1);
                        }
                    }
                }
            }
        });
        // Pushed before the hook can run for a count already there.
        let id = efd.add_hook(hook);
        list.push(Irqfd {
            efd,
            gsi,
            hook: id,
            resample,
        });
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

    /// `KVM_IOEVENTFD`: see [`kvm_common::ioeventfd`].
    pub fn ioeventfd(
        &self,
        a: &IoEventFdArgs,
        efd: Option<Arc<crate::fs::eventfd::EventFd>>,
    ) -> LxResult<usize> {
        kvm_common::ioeventfd(&self.ioevents, a, efd)
    }

    /// Signal the eventfd a guest write is registered for.
    fn ioevent(&self, pio: bool, addr: u64, len: u32, value: u64) -> bool {
        kvm_common::ioevent(&self.ioevents, pio, addr, len, value)
    }

    /// `KVM_GET_DIRTY_LOG`: see [`kvm_common::dirty_log`].
    fn dirty_log(&self, arg: usize) -> LxResult<usize> {
        kvm_common::dirty_log(&self.slots, arg)
    }

    /// The VM ioctls that need no fd table.
    fn vm_ioctl(&self, cmd: u32, arg: usize) -> LxResult<usize> {
        match cmd {
            ioc::CHECK_EXTENSION => Ok(tables::check_extension(arg, MAX_SLOTS as usize)),
            ioc::GET_DIRTY_LOG => self.dirty_log(arg),
            ioc::ENABLE_CAP => {
                // `struct kvm_enable_cap { u32 cap; u32 flags; u64 args[4];
                // u8 pad[64]; }`
                let c: [u64; 3] = UserInPtr::<[u64; 3]>::from(arg).read()?;
                let (cap, flags, pins) = (c[0] as u32, (c[0] >> 32) as u32, c[1]);
                if cap != 121 || flags != 0 || pins > 256 {
                    return Err(LxError::EINVAL);
                }
                // Before any vCPU, as KVM.
                if !self.vcpus.lock().is_empty() || self.lapic_in_kernel() {
                    return Err(LxError::EINVAL);
                }
                self.ioapic_pins.store(pins as u32, Ordering::Relaxed);
                self.split.store(true, Ordering::Relaxed);
                Ok(0)
            }
            ioc::SET_GSI_ROUTING => {
                // `struct kvm_irq_routing { u32 nr; u32 flags; struct
                // kvm_irq_routing_entry entries[]; }`, 48 bytes an entry:
                // gsi, type, flags, pad, then for an MSI address_lo,
                // address_hi, data.
                let nr: u32 = UserInPtr::<u32>::from(arg).read()?;
                let flags: u32 = UserInPtr::<u32>::from(arg + 4).read()?;
                if nr as usize > MAX_ROUTES || flags != 0 {
                    return Err(LxError::EINVAL);
                }
                let words: Vec<u32> =
                    UserInPtr::<u32>::from(arg + 8).read_array(nr as usize * 12)?;
                let routes = tables::parse_routes(&words, self.full())?;
                *self.routes.lock() = routes;
                Ok(0)
            }
            ioc::IRQ_LINE => {
                // `struct kvm_irq_level { u32 irq; u32 level; }`: a device
                // line (full irqchip), or the IOAPIC in user space raising
                // a pin (split), through the GSI's routes.
                let l: [u32; 2] = UserInPtr::<[u32; 2]>::from(arg).read()?;
                if !self.lapic_in_kernel() {
                    return Err(LxError::ENXIO);
                }
                self.set_gsi(l[0], SRC_USER, l[1] != 0);
                Ok(0)
            }
            ioc::SIGNAL_MSI => {
                // `struct kvm_msi { u32 address_lo, address_hi, data,
                // flags; u32 devid; u8 pad[12]; }`
                let m: [u32; 4] = UserInPtr::<[u32; 4]>::from(arg).read()?;
                if !self.lapic_in_kernel() {
                    return Err(LxError::ENXIO);
                }
                if m[3] != 0 {
                    return Err(LxError::EINVAL);
                }
                let addr = m[0] as u64 | (m[1] as u64) << 32;
                Ok(self.deliver(Message::msi(addr, m[2]), None))
            }
            // `struct kvm_clock_data { u64 clock; u32 flags; u32 pad0; u64
            // realtime; u64 host_tsc; u32 pad[4]; }`: flags 0 (no
            // realtime, no host TSC), as an old KVM.
            ioc::GET_CLOCK => {
                let now = kernel_hal::timer::timer_now().as_nanos() as i64;
                let mut d = [0u64; 6];
                d[0] = now.wrapping_add(*self.clock_offset.lock()) as u64;
                UserOutPtr::<[u64; 6]>::from(arg).write(d)?;
                Ok(0)
            }
            ioc::SET_CLOCK => {
                let d: [u64; 6] = UserInPtr::<[u64; 6]>::from(arg).read()?;
                let now = kernel_hal::timer::timer_now().as_nanos() as i64;
                *self.clock_offset.lock() = (d[0] as i64).wrapping_sub(now);
                Ok(0)
            }
            ioc::CREATE_IRQCHIP => {
                let mut chips = self.chips.lock();
                if chips.is_some() || self.lapic_in_kernel() {
                    return Err(LxError::EEXIST);
                }
                if !self.vcpus.lock().is_empty() {
                    return Err(LxError::EINVAL);
                }
                *chips = Some(Chips {
                    pic: Pic::new(),
                    ioapic: Ioapic::new(),
                });
                *self.routes.lock() = default_routes();
                self.full.store(true, Ordering::Relaxed);
                Ok(0)
            }
            // `struct kvm_irqchip { u32 chip_id; u32 pad; union { char
            // dummy[512]; kvm_pic_state; kvm_ioapic_state; } }`.
            ioc::GET_IRQCHIP => {
                let id: u32 = UserInPtr::<u32>::from(arg).read()?;
                let mut out = [0u8; IRQCHIP_SIZE];
                out[0..4].copy_from_slice(&id.to_le_bytes());
                {
                    let g = self.chips.lock();
                    let c = g.as_ref().ok_or(LxError::ENXIO)?;
                    match id {
                        0 | 1 => out[8..8 + super::x86_irqchip::PIC_STATE_SIZE]
                            .copy_from_slice(&c.pic.chips[id as usize].state()),
                        2 => out[8..8 + super::x86_irqchip::IOAPIC_STATE_SIZE]
                            .copy_from_slice(&c.ioapic.state()),
                        _ => return Err(LxError::EINVAL),
                    }
                }
                UserOutPtr::<u8>::from(arg).write_array(&out)?;
                Ok(0)
            }
            ioc::SET_IRQCHIP => {
                let b: Vec<u8> = UserInPtr::<u8>::from(arg).read_array(IRQCHIP_SIZE)?;
                let id = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
                let (up, msgs) = {
                    let mut g = self.chips.lock();
                    let c = g.as_mut().ok_or(LxError::ENXIO)?;
                    match id {
                        0 | 1 => {
                            let mut st = [0u8; super::x86_irqchip::PIC_STATE_SIZE];
                            let n = st.len();
                            st.copy_from_slice(&b[8..8 + n]);
                            (c.pic.set_chip_state(id as usize, &st), Vec::new())
                        }
                        2 => {
                            let mut st = [0u8; super::x86_irqchip::IOAPIC_STATE_SIZE];
                            let n = st.len();
                            st.copy_from_slice(&b[8..8 + n]);
                            let m: Vec<(Option<usize>, Message)> = c
                                .ioapic
                                .set_state(&st)
                                .into_iter()
                                .map(|(p, m)| (Some(p), m))
                                .collect();
                            (false, m)
                        }
                        _ => return Err(LxError::EINVAL),
                    }
                };
                if up {
                    self.kick_pic();
                }
                self.send(msgs);
                Ok(0)
            }
            // `struct kvm_pit_config { u32 flags; u32 pad[15]; }`: no
            // `KVM_PIT_SPEAKER_DUMMY`, port 0x61 is user space's anyway.
            ioc::CREATE_PIT2 => {
                let mut pit = self.pit.lock();
                if pit.is_some() {
                    return Err(LxError::EEXIST);
                }
                *pit = Some(Pit::new(now_ns()));
                Ok(0)
            }
            ioc::GET_PIT2 => {
                let st = self.pit.lock().as_ref().ok_or(LxError::ENXIO)?.state();
                UserOutPtr::<u8>::from(arg).write_array(&st)?;
                Ok(0)
            }
            ioc::SET_PIT2 => {
                let b: Vec<u8> =
                    UserInPtr::<u8>::from(arg).read_array(super::x86_irqchip::PIT_STATE_SIZE)?;
                let mut st = [0u8; super::x86_irqchip::PIT_STATE_SIZE];
                st.copy_from_slice(&b);
                let mut g = self.pit.lock();
                let pit = g.as_mut().ok_or(LxError::ENXIO)?;
                pit.set_state(&st, now_ns());
                self.arm_pit(pit);
                Ok(0)
            }
            // Lost PIT ticks are never re-injected here (QEMU's
            // `lost_tick_policy=discard`).
            ioc::REINJECT_CONTROL => {
                if self.pit.lock().is_none() {
                    return Err(LxError::ENXIO);
                }
                Ok(0)
            }
            // Real-mode emulation scratch pages for old VT-x without
            // unrestricted guest; not needed here (it is required).
            ioc::SET_TSS_ADDR | ioc::SET_IDENTITY_MAP_ADDR => Ok(0),
            _ => Err(LxError::ENOTTY),
        }
    }
}

// ------------------------------------------------------------- a vCPU

struct VcpuState {
    hw: Vcpu,
    /// What the last exit left for the next `KVM_RUN` to finish.
    pending: Pending,
    /// Split irqchip: the PIC's vector user space raised (`KVM_INTERRUPT`),
    /// to go in when the local APIC lets it (LINT0 ExtINT) and the guest
    /// can take it.
    ext: Option<u8>,
    /// `kvm_run.request_interrupt_window` of this `KVM_RUN`.
    user_window: bool,
    /// The version of the last kvmclock record written (even).
    clock_version: u32,
    /// The MMIO accesses the instruction being emulated has done so far
    /// (see [`Pending::Emul`]).
    emul_log: Vec<crate::fs::x86_emul::MmioRec>,
    /// MMIO writes still to go out (gpa, data, length), the last first.
    mmio_writes: Vec<(u64, u64, u8)>,
    /// An interrupt or NMI for L1 ends L2 before the next entry (the exit
    /// is made, the #VMEXIT into L1's VMCB still to do).
    nested_exit: bool,
    /// A page for L1's VMCB on its way in or out (kept: one per VMRUN
    /// and #VMEXIT otherwise).
    vmcb_buf: Vec<u8>,
    /// L1's VMCB for the L2 that runs, as VMRUN read it: the #VMEXIT
    /// writes into it and back only what it changes (L1 must leave it
    /// alone meanwhile, APM 15.5).
    vmcb12: Vec<u8>,
    /// The instruction the emulator did not know, left to the CPU once.
    retry_rip: Option<u64>,
    /// The shadow of L1's nested page table that L2 runs on.
    npt02: Option<Npt02>,
}

/// The shadow of L1's nested page table (AMD-V NPT) that L2 runs on: L2's
/// guest-physical pages straight to host frames, filled on L2's #NPFs by
/// walking L1's table. It is kept from one VMRUN to the next while L1's
/// table root, its paging bits, every entry it was built from, and our own
/// table for L1 stay as they were; otherwise it starts again empty.
struct Npt02 {
    table: kernel_hal::stage2::GuestPageTable,
    ncr3: u64,
    nxe: bool,
    smep: bool,
    gbpages: bool,
    maxphy: u32,
    /// Our table for L1's generation the shadow follows.
    gen: u64,
    /// L1's entries read: guest-physical address -> (host virtual address,
    /// value).
    deps: BTreeMap<u64, (usize, u64)>,
}

impl Npt02 {
    fn new(ncr3: u64, nxe: bool, smep: bool, gbpages: bool, maxphy: u32, gen: u64) -> Option<Self> {
        let format = kernel_hal::virt::stage2_format()?;
        Some(Self {
            table: kernel_hal::stage2::GuestPageTable::new(format)?,
            ncr3,
            nxe,
            smep,
            gbpages,
            maxphy,
            gen,
            deps: BTreeMap::new(),
        })
    }

    /// Still a shadow of L1's table as it is now.
    fn valid(&self, ncr3: u64, nxe: bool, smep: bool, gen: u64) -> bool {
        self.ncr3 == ncr3
            && self.nxe == nxe
            && self.smep == smep
            && self.gen == gen
            // SAFETY: each address is in the kernel's map of all physical
            // memory: of a frame of L1's that our table still maps (its
            // generation is unchanged), at worst one just freed.
            && self
                .deps
                .values()
                .all(|&(hva, v)| unsafe { (hva as *const u64).read_volatile() } == v)
    }

    /// L1's guest-physical address for L2's `gpa`, by L1's table.
    fn l1_addr(&self, guest: &Guest, gpa: u64) -> Option<u64> {
        use kernel_hal::hwvirt::{npt_walk, NptAccess};
        let acc = NptAccess {
            write: false,
            fetch: false,
            nxe: self.nxe,
            smep: self.smep,
            gbpages: self.gbpages,
            maxphyaddr: self.maxphy,
        };
        let mem = guest.vmar();
        let w = npt_walk(self.ncr3, gpa, acc, |a| {
            let mut b = [0u8; 8];
            mem.read_memory(a as usize, &mut b).ok()?;
            Some(u64::from_le_bytes(b))
        })
        .ok()?;
        Some(w.page | (gpa & 0xfff))
    }

    /// Start again empty.
    fn clear(&mut self, gen: u64) -> bool {
        let Some(format) = kernel_hal::virt::stage2_format() else {
            return false;
        };
        let Some(t) = kernel_hal::stage2::GuestPageTable::new(format) else {
            return false;
        };
        self.table = t;
        self.deps.clear();
        self.gen = gen;
        true
    }
}

/// Let go of a reference a timer callback took, in interrupt context.
///
/// The VM or vCPU can be closed while its timer fires: then the callback's
/// reference is the last one, and its drop would run the object's whole
/// teardown -- cancelling the timer that is calling, freeing the guest's
/// memory and its page tables -- with interrupts off, inside the timer
/// interrupt. The last reference is handed to a task instead, which drops
/// it in task context like any other close.
/// The low `len` bytes of an MMIO datum.
fn lenmask(len: u8) -> u64 {
    if len >= 8 {
        u64::MAX
    } else {
        (1u64 << (8 * len as u32)) - 1
    }
}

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
    /// `struct kvm_run` and the I/O page.
    run: Arc<VmObject>,
    /// `KVM_SET_SIGNAL_MASK`: the signals blocked while `KVM_RUN` runs.
    run_sigmask: Mutex<Option<u64>>,
    /// The local APIC (used when the VM's irqchip is split).
    apic: Mutex<Lapic>,
    /// Set (`READABLE`) when the vCPU has something to do: what a halted
    /// vCPU sleeps on.
    wake: Arc<Mutex<EventBus>>,
    /// Stops the next guest entry (see `Vcpu::set_kick`).
    kick: Arc<AtomicBool>,
    /// The hardware vCPU's tag, to kick only the CPU it runs on.
    tag: u64,
    /// The host timer of the APIC timer.
    timer: Mutex<Option<kernel_hal::deadline::TimerId>>,
    /// Hyper-V: VP index, SynIC and synthetic timers.
    hv: Mutex<hv::VpHv>,
    /// The host timer of the synthetic timers, and the reference time it
    /// is set for.
    hv_timer: Mutex<Option<(kernel_hal::deadline::TimerId, u64)>>,
    /// The guest's TSC offset as of the last entry (for the reference
    /// counter outside the vCPU's own thread).
    tsc_off: AtomicU64,
    /// `hv.vp_index`, readable while `hv` is locked.
    hv_vp: AtomicU32,
    /// The vendor's hypercall instruction.
    hv_insn: [u8; 3],
    me: Weak<VcpuFd>,
}

impl_kobject!(VcpuFd);

impl Drop for VcpuFd {
    fn drop(&mut self) {
        if let Some(id) = self.timer.get_mut().take() {
            kernel_hal::timer::timer_cancel(id);
        }
        if let Some((id, _)) = self.hv_timer.get_mut().take() {
            kernel_hal::timer::timer_cancel(id);
        }
    }
}

/// The Hyper-V code's view of one vCPU ([`hv::Env`]).
struct HvEnv<'a> {
    vcpu: &'a VcpuFd,
    scale: u64,
    insn: [u8; 3],
    /// Kick the vCPU when its APIC takes an interrupt (not from its own
    /// thread before an entry).
    kick: bool,
}

impl hv::Env for HvEnv<'_> {
    fn now(&self) -> u64 {
        let tsc = unsafe { core::arch::x86_64::_rdtsc() }
            .wrapping_add(self.vcpu.tsc_off.load(Ordering::Relaxed));
        ((tsc as u128 * self.scale as u128) >> 64) as u64
    }

    fn read(&mut self, gpa: u64, buf: &mut [u8]) -> bool {
        self.vcpu
            .vm
            .guest
            .vmar()
            .read_memory(gpa as usize, buf)
            .is_ok()
    }

    fn write(&mut self, gpa: u64, buf: &[u8]) -> bool {
        use crate::fs::x86_emul::Bus;
        insn::GuestBus(&self.vcpu.vm.guest).ram_write(gpa, buf)
    }

    fn irq(&mut self, vector: u8) -> bool {
        let ok = self.vcpu.apic.lock().set_irq(vector, false);
        if ok && self.kick {
            self.vcpu.kick_me();
        }
        ok
    }

    fn acked(&mut self, sint: u8) {
        let vp = self.vcpu.hv_vp.load(Ordering::Relaxed);
        self.vcpu.vm.hv_acked(vp, sint);
    }

    fn hypercall_insn(&self) -> [u8; 3] {
        self.insn
    }
}

/// `struct kvm_run` offsets (x86).
mod run {
    pub const REQUEST_INTERRUPT_WINDOW: usize = 0;
    pub const IMMEDIATE_EXIT: usize = 1;
    pub const READY_FOR_INTERRUPT_INJECTION: usize = 12;
    pub const EXIT_REASON: usize = 8;
    pub const IF_FLAG: usize = 13;
    pub const CR8: usize = 16;
    pub const APIC_BASE: usize = 24;
    /// The exit's union.
    pub const U: usize = 32;

    pub const EXIT_UNKNOWN: u32 = 0;
    pub const EXIT_IO: u32 = 2;
    pub const EXIT_HLT: u32 = 5;
    pub const EXIT_MMIO: u32 = 6;
    pub const EXIT_IRQ_WINDOW_OPEN: u32 = 7;
    pub const EXIT_SHUTDOWN: u32 = 8;
    pub const EXIT_FAIL_ENTRY: u32 = 9;
    pub const EXIT_INTR: u32 = 10;
    pub const EXIT_INTERNAL_ERROR: u32 = 17;
    pub const EXIT_IOAPIC_EOI: u32 = 26;
    pub const EXIT_HYPERV: u32 = 27;
    pub const HYPERV_SYNIC: u32 = 1;
    pub const HYPERV_HCALL: u32 = 2;

    /// `KVM_INTERNAL_ERROR_EMULATION`.
    pub const INTERNAL_EMULATION: u32 = 1;
}

/// Why [`VcpuFd::step`] wants the loop to stop or go on.
enum Step {
    /// Back to user space with `kvm_run` filled.
    Exit,
    /// Go back in.
    Again,
    /// A host interrupt: let the scheduler run, then go back in.
    Yield,
}

/// `IA32_APIC_BASE`.
const MSR_APIC_BASE: u32 = 0x1b;

/// The host's monotonic clock in ns: the APIC timer's.
fn now_ns() -> u64 {
    kernel_hal::timer::timer_now().as_nanos() as u64
}

/// What INIT does to a vCPU's registers (the x86 reset state; the APIC
/// itself is reset by the caller).
fn init_reset(hw: &mut Vcpu) {
    use kernel_hal::vcpu::Segment;
    let seg = |selector: u16, base: u64, type_: u8, s: u8| Segment {
        base,
        limit: 0xffff,
        selector,
        type_,
        present: 1,
        s,
        ..Default::default()
    };
    let mut sr = hw.get_sregs();
    sr.cs = seg(0xf000, 0xffff_0000, 0xb, 1);
    sr.ds = seg(0, 0, 3, 1);
    sr.es = sr.ds;
    sr.fs = sr.ds;
    sr.gs = sr.ds;
    sr.ss = sr.ds;
    sr.tr = seg(0, 0, 0xb, 0);
    sr.ldt = seg(0, 0, 2, 0);
    sr.gdt.base = 0;
    sr.gdt.limit = 0xffff;
    sr.idt = sr.gdt;
    sr.cr0 = 0x6000_0010;
    sr.cr2 = 0;
    sr.cr3 = 0;
    sr.cr4 = 0;
    sr.cr8 = 0;
    sr.efer = 0;
    hw.set_sregs(&sr);
    let regs = Regs {
        rflags: 2,
        rip: 0xfff0,
        rdx: 0x600,
        ..Default::default()
    };
    hw.set_regs(&regs);
}

/// What the split-irqchip bookkeeping before an entry decided.
enum Prep {
    /// Go into the guest.
    Run,
    /// Nothing to run (halted, or waiting for a SIPI): sleep until woken.
    Wait,
}

/// `IA32_MCG_CAP`; `MCG_STATUS` and `MCG_CTL` follow it.
const MSR_MCG_CAP: u32 = 0x179;

impl VcpuFd {
    pub fn id(&self) -> u32 {
        self.id
    }

    /// Give this vCPU's local APIC an interrupt message; `false` when it
    /// did not take it.
    fn accept(&self, m: &Message) -> bool {
        let ok = {
            let mut a = self.apic.lock();
            match m.mode {
                lapic::mode::FIXED | lapic::mode::LOWEST => a.set_irq(m.vector, m.level),
                lapic::mode::NMI => {
                    a.queue_nmi();
                    true
                }
                lapic::mode::INIT => {
                    a.init = true;
                    true
                }
                // Latched: it counts only once the vCPU has acted on an
                // INIT (`prepare`), which may still be on its way.
                lapic::mode::SIPI => {
                    a.sipi_vector = m.vector;
                    a.sipi = true;
                    true
                }
                // SMI, ExtINT through a message: not modelled.
                _ => false,
            }
        };
        if ok {
            self.kick_me();
        }
        ok
    }

    /// Make the vCPU look at its APIC: wake it if it sleeps, stop its
    /// entry or kick it out of the guest if it runs.
    fn kick_me(&self) {
        self.kick.store(true, Ordering::SeqCst);
        self.wake.lock().set(Event::READABLE);
        self.vm.guest.tlb().kick_vcpu(self.tag);
    }

    /// Set the host timer for the APIC timer as `a` has it now (call with
    /// the APIC's lock held, so the generation is the current one).
    fn arm_timer(&self, a: &Lapic) {
        let now = now_ns();
        let deadline = a.timer_deadline(now);
        let gen = a.timer_gen;
        let old = self.timer.lock().take();
        if let Some(id) = old {
            kernel_hal::timer::timer_cancel(id);
        }
        let Some(deadline) = deadline else {
            return;
        };
        let me = self.me.clone();
        let id = kernel_hal::timer::timer_set_cancellable(
            core::time::Duration::from_nanos(deadline),
            alloc::boxed::Box::new(move |_| {
                let Some(v) = me.upgrade() else {
                    return;
                };
                let raised = {
                    let mut a = v.apic.lock();
                    let raised = a.timer_fire(gen, now_ns().max(deadline));
                    // Periodic: the next round, unless re-programmed since.
                    if a.timer_gen == gen && a.timer_deadline(now_ns()).is_some() {
                        v.arm_timer(&a);
                    }
                    raised
                };
                if raised {
                    v.kick_me();
                }
                release_outside_irq(v);
            }),
        );
        *self.timer.lock() = id;
    }

    /// The signal mask `KVM_RUN` runs with, if `KVM_SET_SIGNAL_MASK` set
    /// one.
    pub fn run_sigmask(&self) -> Option<u64> {
        *self.run_sigmask.lock()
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
        if let Pending::Emul { skip, read } = st.pending {
            st.pending = Pending::None;
            if let Some(mut rec) = read {
                let mut b = [0u8; 8];
                self.run.read(run::U + 8, &mut b)?;
                rec.data = u64::from_le_bytes(b) & lenmask(rec.len);
                st.emul_log.push(rec);
            }
            if let Step::Exit = self.emulate_insn(st, &guest, skip)? {
                self.fill_common(st)?;
                return Ok(0);
            }
        }
        self.finish_pending(st, &guest)?;
        if let Some((gpa, data, len)) = st.mmio_writes.pop() {
            self.put_mmio(gpa, data, len, true)?;
            self.fill_common(st)?;
            return Ok(0);
        }
        st.user_window = self.get8(run::REQUEST_INTERRUPT_WINDOW)? != 0;
        st.hw.set_window_request(st.user_window);
        let split = self.vm.lapic_in_kernel();
        // Looked at once, on entry, as KVM does: a signal ends the loop
        // below.
        if self.get8(run::IMMEDIATE_EXIT)? != 0 {
            self.put32(run::EXIT_REASON, run::EXIT_INTR)?;
            return Err(LxError::EINTR);
        }
        // Signals are looked at after every host interrupt (a signal's kick
        // is one) and every 16th entry otherwise: the look is a few hundred
        // instructions, and nested guests exit a lot.
        let mut since_check = 0u32;
        loop {
            if since_check == 0 {
                if let Err(e) = crate::process::check_signals() {
                    self.put32(run::EXIT_REASON, run::EXIT_INTR)?;
                    return Err(e);
                }
            }
            since_check = (since_check + 1) % 16;
            if split {
                self.kick.store(false, Ordering::SeqCst);
                if let Prep::Wait = self.prepare(st) {
                    // Cleared before the second look, so a wake-up between
                    // the look and the sleep is not lost.
                    self.wake.lock().clear(Event::READABLE);
                    if let Prep::Wait = self.prepare(st) {
                        if let Err(e) =
                            crate::sync::wait_for_event(self.wake.clone(), Event::READABLE).await
                        {
                            self.put32(run::EXIT_REASON, run::EXIT_INTR)?;
                            return Err(e);
                        }
                    }
                    since_check = 0;
                    continue;
                }
            }
            if split {
                // The TPR is one register with two doors: CR8, which the
                // guest moves without an exit, and the APIC page. The CPU
                // gets the APIC's before an entry and the APIC the CPU's
                // after (KVM's `sync_lapic_to_cr8` / `sync_cr8_to_lapic`):
                // a `mov cr8` was invisible at 0xfee00080 and to the
                // priority check (kvm-unit-tests apic_disable).
                let tpr = self.apic.lock().read(lapic::reg::TPR, 0);
                st.hw.set_cr8((tpr >> 4) as u64);
            }
            // Our table for L1 changed under the shadow L2 runs on: its
            // frames may be gone.
            if let Some(n) = st.npt02.as_mut() {
                let gen = guest.tlb().generation();
                if n.gen != gen && st.hw.in_l2() {
                    use kernel_hal::vm::GenericPageTable;
                    if n.clear(gen) {
                        st.hw.nested_set_ncr3(n.table.table_phys());
                    }
                }
            }
            if core::mem::take(&mut st.nested_exit) {
                self.nested_vmexit(st, &guest);
                continue;
            }
            let exit = st.hw.run(guest.root(), guest.tlb());
            // A guest counter overflowed: its LVTPC interrupt (the PMU is
            // only offered with the APIC in the kernel's hands).
            if st.hw.take_pmi() && split {
                self.apic.lock().perf_irq();
            }
            if split {
                let cr8 = st.hw.cr8() as u32;
                let mut a = self.apic.lock();
                if a.read(lapic::reg::TPR, 0) >> 4 != cr8 {
                    a.write(lapic::reg::TPR, cr8 << 4, now_ns());
                }
            }
            match self.step(st, &guest, exit)? {
                Step::Exit => {
                    self.fill_common(st)?;
                    return Ok(0);
                }
                Step::Again => {}
                Step::Yield => {
                    since_check = 0;
                    kernel_hal::thread::yield_now().await
                }
            }
        }
    }

    /// What the previous exit left: the data of an `in` or an INS, now
    /// that user space has put it in `kvm_run`.
    fn finish_pending(&self, st: &mut VcpuState, guest: &Guest) -> LxResult {
        match core::mem::replace(&mut st.pending, Pending::None) {
            Pending::None => {}
            Pending::IoIn(size) => {
                let mut b = [0u8; 4];
                self.run.read(PIO_OFFSET, &mut b[..size as usize])?;
                st.hw.complete_in(u32::from_le_bytes(b));
            }
            Pending::Emul { .. } => {}
            Pending::HvHcall { long } => {
                let mut b = [0u8; 8];
                self.run.read(run::U + 16, &mut b)?;
                Self::hv_result(st, long, u64::from_le_bytes(b));
            }
            Pending::StringIn { lin, bytes } => {
                let mut data = alloc::vec![0u8; bytes];
                self.run.read(PIO_OFFSET, &mut data)?;
                let s = st.hw.get_sregs();
                // What lands on MMIO (an INS into a device's memory) goes
                // out as MMIO writes, one exit each, before the guest runs.
                match emulate::write_linear_split(guest, &s, lin, &data) {
                    Some(w) => st.mmio_writes = w,
                    None => warn!("[kvm] vcpu {}: INS to unmapped {:#x}", self.id, lin),
                }
            }
        }
        Ok(())
    }

    /// `struct kvm_run.io`: direction, size, port, count, data_offset.
    fn put_io(&self, port: u16, size: u8, out: bool, count: u32) -> LxResult {
        let mut io = [0u8; 16];
        io[0] = out as u8;
        io[1] = size;
        io[2..4].copy_from_slice(&port.to_le_bytes());
        io[4..8].copy_from_slice(&count.to_le_bytes());
        io[8..16].copy_from_slice(&(PIO_OFFSET as u64).to_le_bytes());
        self.run.write(run::U, &io)?;
        self.put32(run::EXIT_REASON, run::EXIT_IO)
    }

    /// `KVM_EXIT_INTERNAL_ERROR` / `KVM_INTERNAL_ERROR_EMULATION`: an
    /// instruction the kernel cannot emulate touched `gpa`.
    fn emulation_failure(&self, gpa: u64, access: MMUFlags) -> LxResult<Step> {
        self.put32(run::EXIT_REASON, run::EXIT_INTERNAL_ERROR)?;
        self.put32(run::U, run::INTERNAL_EMULATION)?;
        self.put32(run::U + 4, 2)?;
        self.put64(run::U + 8, gpa)?;
        self.put64(run::U + 16, access.bits() as u64)?;
        Ok(Step::Exit)
    }

    /// Split irqchip, before an entry: act on INIT and SIPI, leave HLT when
    /// there is something to take, and put the next interrupt in.
    fn prepare(&self, st: &mut VcpuState) -> Prep {
        self.hv_prepare(st);
        let mut a = self.apic.lock();
        if let Some(b) = st.hw.get_msr(MSR_APIC_BASE) {
            if a.base != b {
                a.set_base(b);
            }
        }
        if a.init {
            a.init = false;
            a.nmi = 0;
            st.hw.set_nmi_masked(false);
            let id = a.id();
            a.reset(id);
            a.mp_state = lapic::mp::INIT_RECEIVED;
            st.ext = None;
            st.pending = Pending::None;
            st.hw.init_events();
            init_reset(&mut st.hw);
            self.arm_timer(&a);
        }
        if core::mem::take(&mut a.sipi) && a.mp_state == lapic::mp::INIT_RECEIVED {
            a.mp_state = lapic::mp::SIPI_RECEIVED;
        }
        if a.mp_state == lapic::mp::SIPI_RECEIVED {
            let v = a.sipi_vector;
            let mut sr = st.hw.get_sregs();
            sr.cs.selector = (v as u16) << 8;
            sr.cs.base = (v as u64) << 12;
            st.hw.set_sregs(&sr);
            let mut r = st.hw.get_regs();
            r.rip = 0;
            st.hw.set_regs(&r);
            a.mp_state = lapic::mp::RUNNABLE;
        }
        // The PIC's INTR: user space's vector (split) or the PIC here.
        let full = self.vm.full();
        let ext_up = if full {
            self.vm.pic_output()
        } else {
            st.ext.is_some()
        };
        let ext = ext_up && a.accepts_pic();
        match a.mp_state {
            lapic::mp::UNINITIALIZED | lapic::mp::INIT_RECEIVED => return Prep::Wait,
            lapic::mp::HALTED => {
                let iflag = st.hw.intr_if();
                if !(a.nmi > 0 || (iflag && (ext || a.deliverable().is_some()))) {
                    return Prep::Wait;
                }
                a.mp_state = lapic::mp::RUNNABLE;
            }
            _ => {}
        }
        // While one is being handled only one more can wait.
        if st.hw.nmi_masked() {
            a.nmi = a.nmi.min(1);
        }
        // L2 runs: what L1 intercepts ends L2 (a #VMEXIT for L1 to see)
        // instead of going in.
        if st.hw.in_l2() {
            let intr = ext || a.deliverable().is_some();
            if st.hw.nested_event_exit(intr, a.nmi > 0) {
                st.nested_exit = true;
                return Prep::Run;
            }
            if st.hw.nested_holds_intr() {
                if a.nmi > 0 && st.hw.inject_nmi() {
                    a.nmi -= 1;
                }
                st.hw.set_window_request(false);
                return Prep::Run;
            }
        }
        if a.nmi > 0 && st.hw.inject_nmi() {
            a.nmi -= 1;
        }
        if st.hw.ready_for_interrupt() {
            if ext {
                let v = if full {
                    self.vm.pic_ack()
                } else {
                    st.ext.take()
                };
                if let Some(v) = v {
                    st.hw.queue_interrupt(v);
                }
            } else if let Some(v) = a.deliverable() {
                a.ack(v);
                st.hw.queue_interrupt(v);
            }
        }
        let ext_up = if full {
            self.vm.pic_output()
        } else {
            st.ext.is_some()
        };
        // An NMI held back by a shadow needs the window to try again (a
        // masked one waits for the step over the IRET instead).
        let nmi_waiting = a.nmi > 0 && !st.hw.nmi_masked();
        let waiting = nmi_waiting
            || (st.hw.pending_interrupt().is_none()
                && ((ext_up && a.accepts_pic()) || a.deliverable().is_some()));
        // User space's window only when its interrupt could go in then:
        // with one of its own still waiting, or LINT0 shut, the window exit
        // would only bounce off user space and back (KVM's
        // `kvm_cpu_accept_dm_intr`).
        let user = st.user_window && st.ext.is_none() && a.accepts_pic();
        st.hw.set_window_request(user || waiting);
        Prep::Run
    }

    /// The page of a VMRUN, VMLOAD or VMSAVE (at RAX): `None` after the
    /// #GP for CPL > 0 or a misaligned address.
    fn svm_page(&self, st: &mut VcpuState) -> Option<u64> {
        let (cpl, long) = st.hw.svm_cpl_long()?;
        let rax = st.hw.get_regs().rax;
        let rax = if long { rax } else { rax & 0xffff_ffff };
        if cpl != 0 || rax & 0xfff != 0 {
            st.hw.queue_exception(13, Some(0));
            return None;
        }
        Some(rax)
    }

    /// VMRUN: enter L2 as the VMCB at RAX says (the nested part of AMD-V,
    /// done here: L2 runs on its own VMCB with L1's intercepts and ours).
    fn vmrun(&self, st: &mut VcpuState, guest: &Guest) {
        let Some(gpa) = self.svm_page(st) else {
            return;
        };
        let mem = guest.vmar();
        let mut v12 = core::mem::take(&mut st.vmcb_buf);
        v12.resize(4096, 0);
        if mem.read_memory(gpa as usize, &mut v12).is_err() {
            st.hw.queue_exception(13, Some(0));
            return;
        }
        // L2 starts in PAE paging (no nested paging here): its PDPTEs are
        // loaded, and checked, at VMRUN.
        let rd = |o: usize| {
            let mut b = [0u8; 8];
            b.copy_from_slice(&v12[o..o + 8]);
            u64::from_le_bytes(b)
        };
        let (cr0, cr3, cr4, efer) = (rd(0x558), rd(0x550), rd(0x548), rd(0x4d0));
        // Nested paging, when the guest's CPUID offers it (else NP_ENABLE
        // is ignored, as KVM does): L2 runs on a shadow of L1's table.
        let (has_npt, gbpages, maxphy) = st.hw.guest_npt_caps();
        let mut npt_ok = true;
        let npt_root = if has_npt && rd(0x90) & 1 != 0 {
            use kernel_hal::vm::GenericPageTable;
            let ncr3 = rd(0xb0);
            let (l1_efer, l1_cr4) = st.hw.svm_efer_cr4();
            let (nxe, smep) = (l1_efer & (1 << 11) != 0, l1_cr4 & (1 << 20) != 0);
            let gen = guest.tlb().generation();
            if ncr3 >> maxphy != 0 {
                npt_ok = false;
            } else if !st
                .npt02
                .as_ref()
                .is_some_and(|n| n.valid(ncr3, nxe, smep, gen))
            {
                st.npt02 = Npt02::new(ncr3, nxe, smep, gbpages, maxphy, gen);
            }
            match &st.npt02 {
                Some(n) => Some(n.table.table_phys()),
                None => {
                    npt_ok = false;
                    None
                }
            }
        } else {
            None
        };
        let pdptes = (npt_root.is_none()
            && cr0 & (1 << 31) != 0
            && cr4 & (1 << 5) != 0
            && efer & (1 << 10) == 0)
            .then(|| {
                let mut b = [0u8; 32];
                let _ = mem.read_memory((cr3 & 0xffff_ffe0) as usize, &mut b);
                let mut p = [0u64; 4];
                for (i, e) in p.iter_mut().enumerate() {
                    let mut w = [0u8; 8];
                    w.copy_from_slice(&b[i * 8..i * 8 + 8]);
                    *e = u64::from_le_bytes(w);
                }
                p
            });
        if npt_ok && st.hw.nested_vmrun(&v12, gpa, pdptes, npt_root) {
            st.vmcb_buf = core::mem::replace(&mut st.vmcb12, v12);
            return;
        }
        // VMEXIT_INVALID: L1 goes on after its VMRUN.
        v12[0x70..0x78].copy_from_slice(&u64::MAX.to_le_bytes());
        v12[0x78..0x90].fill(0);
        let _ = mem.write_memory(gpa as usize + 0x70, &v12[0x70..0x90]);
        st.hw.skip_insn(3);
        st.vmcb_buf = v12;
    }

    /// L2 faulted on the shadow of L1's nested page table: walk L1's
    /// table, then map the page into the shadow, or give L1 the #NPF.
    fn nested_npf(
        &self,
        st: &mut VcpuState,
        guest: &Guest,
        gpa: u64,
        info1: u64,
    ) -> LxResult<Step> {
        use kernel_hal::hwvirt::{npt_walk, NptAccess};
        use kernel_hal::vm::{GenericPageTable, Page, PageSize};
        let Some(n) = st.npt02.as_mut() else {
            return Ok(Step::Again);
        };
        let mem = guest.vmar();
        let write = info1 & 2 != 0;
        let acc = NptAccess {
            write,
            fetch: info1 & 0x10 != 0,
            nxe: n.nxe,
            smep: n.smep,
            gbpages: n.gbpages,
            maxphyaddr: n.maxphy,
        };
        let read = |a: u64| {
            let mut b = [0u8; 8];
            mem.read_memory(a as usize, &mut b).ok()?;
            Some(u64::from_le_bytes(b))
        };
        let w = match npt_walk(n.ncr3, gpa, acc, read) {
            Ok(w) => w,
            Err(code) => {
                st.hw.nested_npf_exit(code | (info1 & (3 << 32)), gpa);
                self.nested_vmexit(st, guest);
                return Ok(Step::Again);
            }
        };
        // Accessed (and dirty) bits into L1's entries, and each entry
        // remembered as the shadow's ground.
        for &(a, v) in &w.entries[..w.levels] {
            if read(a) != Some(v) {
                let _ = mem.write_memory(a as usize, &v.to_le_bytes());
            }
            if let Ok((pa, _, _)) = mem.query_vaddr(a as usize & !0xfff) {
                let hva = kernel_hal::mem::phys_to_virt(pa) + (a as usize & 0xfff);
                n.deps.insert(a, (hva, v));
            }
        }
        // L1's page in our table for L1 (committed now if need be).
        let need = if write {
            MMUFlags::READ | MMUFlags::WRITE
        } else {
            MMUFlags::READ
        };
        let page = w.page as usize;
        let l0 = match mem.query_vaddr(page) {
            Ok((pa, f, _)) if f.contains(need) => Some((pa, f)),
            _ => match guest.handle_fault(page, need) {
                Ok(()) => mem.query_vaddr(page).ok().map(|(pa, f, _)| (pa, f)),
                Err(_) => None,
            },
        };
        let Some((pa, f0)) = l0 else {
            // MMIO of L1's (its APIC, say) through L1's table, or a write
            // to a read-only slot: emulate L2's instruction.
            st.emul_log.clear();
            return self.emulate_insn(st, guest, 0);
        };
        // A frame of L1's moved meanwhile (our fault above): the shadow
        // starts again.
        let gen = guest.tlb().generation();
        if n.gen != gen {
            if !n.clear(gen) {
                return Ok(Step::Again);
            }
            st.hw.nested_set_ncr3(n.table.table_phys());
        }
        let mut flags = MMUFlags::READ | MMUFlags::USER;
        // Writable once dirty: the first write faults, and sets it.
        if w.write && w.dirty && f0.contains(MMUFlags::WRITE) {
            flags |= MMUFlags::WRITE;
        }
        if w.exec && f0.contains(MMUFlags::EXECUTE) {
            flags |= MMUFlags::EXECUTE;
        }
        let l2 = gpa as usize & !0xfff;
        let done = if n.table.query(l2).is_ok() {
            n.table.update(l2, Some(pa), Some(flags)).is_ok()
        } else {
            n.table
                .map(Page::new_aligned(l2, PageSize::Size4K), pa, flags)
                .is_ok()
        };
        if !done {
            warn!("[kvm] no memory for L2's shadow page table");
        }
        Ok(Step::Again)
    }

    /// A #GP with `kvm.enable_vmware_backdoor`: IN / OUT of the backdoor
    /// ports go through whatever the guest's IOPL and I/O map say, and
    /// RDPMC of VMware's pseudo counters is answered (KVM's
    /// `is_vmware_backdoor_opcode`, `kvm_pmu_rdpmc_vmware`). Anything else
    /// is the guest's #GP.
    fn vmware_backdoor(&self, st: &mut VcpuState, guest: &Guest, error: u32) -> LxResult<Step> {
        const PORT: u16 = 0x5658;
        const PORT_HB: u16 = 0x5659;
        let gp = |st: &mut VcpuState| {
            st.hw.queue_exception(13, Some(error));
            Ok(Step::Again)
        };
        if st.hw.in_l2() {
            return gp(st);
        }
        let mut r = st.hw.get_regs();
        let s = st.hw.get_sregs();
        let lin = if emulate::long_code(&s) {
            r.rip
        } else {
            s.cs.base.wrapping_add(r.rip) & 0xffff_ffff
        };
        let mut b = [0u8; 4];
        let n = emulate::read_linear(guest, &s, lin, &mut b);
        let (opsize16, at) = if n > 0 && b[0] == 0x66 {
            (true, 1)
        } else {
            (false, 0)
        };
        // 16-bit code: 0x66 means 32-bit operands.
        let big = if s.cs.db != 0 || emulate::long_code(&s) {
            !opsize16
        } else {
            opsize16
        };
        let wide = if big { 4 } else { 2 };
        let (port, size, out, len) = match b.get(at..n.max(at)).unwrap_or(&[]) {
            [0xe4, imm, ..] => (*imm as u16, 1, false, 2),
            [0xe5, imm, ..] => (*imm as u16, wide, false, 2),
            [0xe6, imm, ..] => (*imm as u16, 1, true, 2),
            [0xe7, imm, ..] => (*imm as u16, wide, true, 2),
            [0xec, ..] => (r.rdx as u16, 1, false, 1),
            [0xed, ..] => (r.rdx as u16, wide, false, 1),
            [0xee, ..] => (r.rdx as u16, 1, true, 1),
            [0xef, ..] => (r.rdx as u16, wide, true, 1),
            [0x0f, 0x33, ..] if at == 0 => {
                let v = match r.rcx as u32 {
                    0x10000 => unsafe { core::arch::x86_64::_rdtsc() },
                    0x10001 => now_ns(),
                    0x10002 => now_ns(),
                    _ => return gp(st),
                };
                r.rax = v & 0xffff_ffff;
                r.rdx = v >> 32;
                st.hw.set_regs(&r);
                st.hw.skip_insn(2);
                return Ok(Step::Again);
            }
            _ => return gp(st),
        };
        if port != PORT && port != PORT_HB {
            return gp(st);
        }
        st.hw.skip_insn(len + at as u64);
        let value = (r.rax & 0xffff_ffff) as u32;
        self.step(
            st,
            guest,
            Exit::Io {
                port,
                size,
                out,
                value,
            },
        )
    }

    /// VMLOAD / VMSAVE of the VMCB at RAX.
    fn vmloadsave(&self, st: &mut VcpuState, guest: &Guest, save: bool) {
        let Some(gpa) = self.svm_page(st) else {
            return;
        };
        let mem = guest.vmar();
        let mut page = core::mem::take(&mut st.vmcb_buf);
        page.resize(4096, 0);
        if mem.read_memory(gpa as usize, &mut page).is_err() {
            st.hw.queue_exception(13, Some(0));
            return;
        }
        if save {
            st.hw.vmsave(&mut page);
            let _ = mem.write_memory(gpa as usize, &page);
        } else {
            st.hw.vmload(&page);
        }
        st.hw.skip_insn(3);
        st.vmcb_buf = page;
    }

    /// #VMEXIT from L2: its state and the exit go into L1's VMCB, and L1
    /// runs on from its VMRUN.
    fn nested_vmexit(&self, st: &mut VcpuState, guest: &Guest) {
        let Some(gpa) = st.hw.nested_gpa() else {
            return;
        };
        let mem = guest.vmar();
        let mut v12 = core::mem::take(&mut st.vmcb12);
        if v12.len() != 4096 {
            v12.resize(4096, 0);
            let _ = mem.read_memory(gpa as usize, &mut v12);
        }
        st.hw.nested_vmexit(&mut v12);
        // From the control fields the exit fills (V_TPR on) to the end of
        // the save area's registers, in one write.
        let _ = mem.write_memory(gpa as usize + 0x60, &v12[0x60..0x648]);
        st.vmcb12 = v12;
    }

    /// The guest moved a register into CR4 (AMD-V intercepts it): decode
    /// which, and let the vCPU check and do it.
    fn cr4_write(&self, st: &mut VcpuState, guest: &Guest) -> LxResult<Step> {
        let regs = st.hw.get_regs();
        let s = st.hw.get_sregs();
        let m = emulate::mode(&s);
        let lin = if m.long {
            regs.rip
        } else {
            s.cs.base.wrapping_add(regs.rip) & 0xffff_ffff
        };
        let mut bytes = [0u8; 15];
        let n = emulate::read_linear(guest, &s, lin, &mut bytes);
        match crate::fs::x86_insn::mov_to_cr4(&bytes[..n], m) {
            Some((reg, len)) => {
                let v = emulate::gprs(&regs)[reg];
                let v = if m.long { v } else { v & 0xffff_ffff };
                st.hw.write_cr4(v, len as u64);
                Ok(Step::Again)
            }
            None => {
                warn!(
                    "[kvm] vcpu {}: CR4 write not decoded at rip {:#x}",
                    self.id, regs.rip
                );
                self.emulation_failure(lin, MMUFlags::EXECUTE)
            }
        }
    }

    /// The Hyper-V code's access to this vCPU.
    fn hv_env(&self, scale: u64, kick: bool) -> HvEnv<'_> {
        HvEnv {
            vcpu: self,
            scale,
            insn: self.hv_insn,
            kick,
        }
    }

    /// A GSI routed to SINT `sint` of this vCPU went up.
    fn hv_sint(&self, sint: u8) -> bool {
        let scale = self.vm.hv.lock().scale;
        let mut env = self.hv_env(scale, true);
        self.hv.lock().set_irq(sint, &mut env)
    }

    /// The local APIC ended `vector`: the SINTs on it are acknowledged.
    fn hv_eoi(&self, vector: u8) {
        let scale = self.vm.hv.lock().scale;
        let mut env = self.hv_env(scale, false);
        let mut h = self.hv.lock();
        if h.active {
            h.eoi(vector, &mut env);
        }
    }

    /// Before an entry: hypercalls on or off, the APIC's auto-EOI vectors,
    /// and the synthetic timers that are due.
    fn hv_prepare(&self, st: &mut VcpuState) {
        self.tsc_off.store(st.hw.tsc_offset(), Ordering::Relaxed);
        let part = *self.vm.hv.lock();
        st.hw.set_hv_hypercalls(part.hypercalls());
        let mut h = self.hv.lock();
        if !h.active {
            return;
        }
        self.apic.lock().auto_eoi = h.vectors().1;
        if !h.timers_on() && self.hv_timer.lock().is_none() {
            return;
        }
        let mut env = self.hv_env(part.scale, false);
        let next = h.process(&mut env);
        drop(h);
        let now = hv::Env::now(&env);
        self.hv_arm(next, now);
    }

    /// Set the host timer for the synthetic timer due at reference time
    /// `next` (`now` is the reference time now).
    fn hv_arm(&self, next: Option<u64>, now: u64) {
        let mut t = self.hv_timer.lock();
        if t.map(|(_, d)| d) == next {
            return;
        }
        if let Some((id, _)) = t.take() {
            kernel_hal::timer::timer_cancel(id);
        }
        let Some(d) = next else {
            return;
        };
        let at = now_ns() + d.saturating_sub(now).saturating_mul(100);
        let me = self.me.clone();
        let id = kernel_hal::timer::timer_set_cancellable(
            core::time::Duration::from_nanos(at),
            alloc::boxed::Box::new(move |_| {
                if let Some(v) = me.upgrade() {
                    v.kick_me();
                    release_outside_irq(v);
                }
            }),
        );
        *t = id.map(|id| (id, d));
    }

    /// The guest's RDMSR / WRMSR of a Hyper-V MSR.
    fn hv_msr(&self, st: &mut VcpuState, msr: u32, write: Option<u64>) -> LxResult<Step> {
        self.tsc_off.store(st.hw.tsc_offset(), Ordering::Relaxed);
        let mut part = self.vm.hv.lock();
        let mut env = self.hv_env(part.scale, false);
        let mut h = self.hv.lock();
        let Some(v) = write else {
            match h.get_msr(&part, msr, false, &env) {
                Some(v) => st.hw.finish_msr_read(v),
                None => st.hw.fail_msr(),
            }
            return Ok(Step::Again);
        };
        match h.set_msr(&mut part, msr, v, false, &mut env) {
            None => st.hw.fail_msr(),
            Some(w) => {
                st.hw.finish_msr_write();
                if let hv::Wrote::SynicExit(m) = w {
                    self.put32(run::EXIT_REASON, run::EXIT_HYPERV)?;
                    self.put32(run::U, run::HYPERV_SYNIC)?;
                    self.put32(run::U + 4, 0)?;
                    self.put32(run::U + 8, m)?;
                    self.put32(run::U + 12, 0)?;
                    self.put64(run::U + 16, h.control)?;
                    self.put64(run::U + 24, h.evt_page)?;
                    self.put64(run::U + 32, h.msg_page)?;
                    return Ok(Step::Exit);
                }
            }
        }
        Ok(Step::Again)
    }

    /// A Hyper-V hypercall (RIP already past it): done here, or a
    /// `KVM_EXIT_HYPERV_HCALL` for user space.
    fn hv_hypercall(&self, st: &mut VcpuState, guest: &Guest) -> LxResult<Step> {
        let s = st.hw.get_sregs();
        let mut r = st.hw.get_regs();
        // Only from ring 0 in protected mode; else a #UD at the instruction.
        if s.cr0 & 1 == 0 || s.ss.dpl != 0 {
            r.rip = r.rip.wrapping_sub(3);
            st.hw.set_regs(&r);
            st.hw.queue_exception(6, None);
            return Ok(Step::Again);
        }
        let long = emulate::long_code(&s);
        let lo = |x: u64| x & 0xffff_ffff;
        let mut h = if long {
            hv::Hcall {
                param: r.rcx,
                ingpa: r.rdx,
                outgpa: r.r8,
            }
        } else {
            hv::Hcall {
                param: lo(r.rdx) << 32 | lo(r.rax),
                ingpa: lo(r.rbx) << 32 | lo(r.rcx),
                outgpa: lo(r.rdi) << 32 | lo(r.rsi),
            }
        };
        let synic = self.hv.lock().active;
        let mut read = |gpa: u64| {
            let mut b = [0u8; 8];
            guest
                .vmar()
                .read_memory(gpa as usize, &mut b)
                .ok()
                .map(|_| u64::from_le_bytes(b))
        };
        let res = match hv::hypercall(&mut h, synic, &mut read) {
            hv::HcallDo::Result(v) => v,
            hv::HcallDo::SignalEvent(conn) => {
                let e = self.vm.hv_events.lock().get(&conn).cloned();
                match (e, hv::post(synic)) {
                    (Some(e), _) => {
                        e.signal(1);
                        hv::status::SUCCESS
                    }
                    (None, hv::HcallDo::Result(v)) => v,
                    (None, _) => return self.hv_user_call(st, &h, long),
                }
            }
            hv::HcallDo::User => return self.hv_user_call(st, &h, long),
        };
        Self::hv_result(st, long, res);
        Ok(Step::Again)
    }

    /// A hypercall's result in RAX (EDX:EAX outside long mode).
    fn hv_result(st: &mut VcpuState, long: bool, v: u64) {
        let mut r = st.hw.get_regs();
        if long {
            r.rax = v;
        } else {
            r.rdx = v >> 32;
            r.rax = v & 0xffff_ffff;
        }
        st.hw.set_regs(&r);
    }

    /// `KVM_EXIT_HYPERV_HCALL`: user space does it; its result comes back
    /// at the next `KVM_RUN` ([`Pending::HvHcall`]).
    fn hv_user_call(&self, st: &mut VcpuState, h: &hv::Hcall, long: bool) -> LxResult<Step> {
        self.put32(run::EXIT_REASON, run::EXIT_HYPERV)?;
        self.put32(run::U, run::HYPERV_HCALL)?;
        self.put32(run::U + 4, 0)?;
        self.put64(run::U + 8, h.param)?;
        self.put64(run::U + 16, 0)?;
        self.put64(run::U + 24, h.ingpa)?;
        self.put64(run::U + 32, h.outgpa)?;
        st.pending = Pending::HvHcall { long };
        Ok(Step::Exit)
    }

    /// The guest's RDMSR / WRMSR of an x2APIC register.
    fn x2apic_msr(&self, st: &mut VcpuState, msr: u32, write: Option<u64>) -> LxResult<Step> {
        let now = now_ns();
        let Some(val) = write else {
            match self.apic.lock().x2apic_read(msr, now) {
                Some(v) => st.hw.finish_msr_read(v),
                None => st.hw.fail_msr(),
            }
            return Ok(Step::Again);
        };
        let effect = {
            let mut a = self.apic.lock();
            let e = a.x2apic_write(msr, val, now);
            if e == Some(Effect::Timer) {
                self.arm_timer(&a);
            }
            e
        };
        let Some(effect) = effect else {
            st.hw.fail_msr();
            return Ok(Step::Again);
        };
        st.hw.finish_msr_write();
        if let Effect::Eoi { vector, .. } = effect {
            self.hv_eoi(vector);
        }
        Ok(match effect {
            Effect::Ipi(m) => {
                self.vm.deliver(m, Some(self.id));
                Step::Again
            }
            Effect::Eoi {
                vector,
                level: true,
            } if self.vm.full() => {
                self.vm.ioapic_eoi(vector);
                Step::Again
            }
            Effect::Eoi { vector, level } if level && self.vm.ioapic_handles(vector) => {
                self.put32(run::EXIT_REASON, run::EXIT_IOAPIC_EOI)?;
                self.run.write(run::U, &[vector])?;
                Step::Exit
            }
            _ => Step::Again,
        })
    }

    /// Run the instruction at RIP in the emulator (after `skip` bytes of
    /// force-emulation prefix), doing its MMIO accesses: the kernel's own
    /// devices answer here, user space's end the trip with
    /// `KVM_EXIT_MMIO` and [`Pending::Emul`] (the next `KVM_RUN` comes
    /// back here with the accesses so far in `st.emul_log`). A REP string
    /// instruction goes on for a while here before the guest runs again.
    fn emulate_insn(&self, st: &mut VcpuState, guest: &Guest, mut skip: u8) -> LxResult<Step> {
        use crate::fs::x86_emul::{emulate, Outcome};
        let mut rounds = 0u32;
        loop {
            let cpu = insn::cpu_from(&st.hw);
            // L2 on L1's nested page table: its addresses go through it.
            let npt = st.npt02.as_ref().filter(|_| st.hw.nested_npt());
            let l1 = |gpa: u64| npt.and_then(|n| n.l1_addr(guest, gpa));
            let out = if npt.is_some() {
                emulate(
                    &cpu,
                    &mut insn::NestedBus { guest, l1: &l1 },
                    &st.emul_log,
                    skip as usize,
                )
            } else {
                emulate(
                    &cpu,
                    &mut insn::GuestBus(guest),
                    &st.emul_log,
                    skip as usize,
                )
            };
            // An MMIO access of L2's is one of L1's address; the log keeps
            // L2's, as the emulator sees it.
            let out = match out {
                Outcome::Mmio(rec) if npt.is_some() => match l1(rec.gpa) {
                    Some(p) => {
                        let mut r1 = rec;
                        r1.gpa = p;
                        match self.kernel_mmio(&mut r1)? {
                            Some(exit_now) => {
                                let mut r = rec;
                                r.data = r1.data;
                                st.emul_log.push(r);
                                if exit_now {
                                    st.pending = Pending::Emul { skip, read: None };
                                    return Ok(Step::Exit);
                                }
                                continue;
                            }
                            None => {
                                warn!("[kvm] L2's MMIO at L1's {:#x} for user space: not done", p);
                                st.emul_log.clear();
                                return self
                                    .emulation_failure(st.hw.get_regs().rip, MMUFlags::READ);
                            }
                        }
                    }
                    None => {
                        st.emul_log.clear();
                        return self.emulation_failure(st.hw.get_regs().rip, MMUFlags::READ);
                    }
                },
                o => o,
            };
            match out {
                Outcome::Done(c, eff) => {
                    // L2's access to a register L1 intercepts: L1's exit,
                    // the instruction not done.
                    if let Some((dr, n, write, kind)) = eff.ctl {
                        if let Some(code) =
                            st.hw.nested_ctl_exit(dr, n, write, kind, cpu.cr0, c.cr0)
                        {
                            st.emul_log.clear();
                            st.hw.nested_exit_with(code, 0, 0);
                            self.nested_vmexit(st, guest);
                            return Ok(Step::Again);
                        }
                    }
                    insn::apply(&mut st.hw, &cpu, &c, &eff);
                    st.emul_log.clear();
                    if eff.hlt {
                        if self.vm.lapic_in_kernel() {
                            if !st.hw.exception_pending() {
                                self.apic.lock().mp_state = lapic::mp::HALTED;
                            }
                            return Ok(Step::Again);
                        }
                        self.put32(run::EXIT_REASON, run::EXIT_HLT)?;
                        return Ok(Step::Exit);
                    }
                    rounds += 1;
                    if eff.rep_more && rounds < 1024 && !eff.single_step {
                        skip = 0;
                        continue;
                    }
                    return Ok(Step::Again);
                }
                Outcome::Mmio(mut rec) => match self.kernel_mmio(&mut rec)? {
                    Some(exit_now) => {
                        st.emul_log.push(rec);
                        if exit_now {
                            st.pending = Pending::Emul { skip, read: None };
                            return Ok(Step::Exit);
                        }
                    }
                    None => {
                        self.put_mmio(rec.gpa, rec.data, rec.len, rec.write)?;
                        if rec.write {
                            st.emul_log.push(rec);
                            st.pending = Pending::Emul { skip, read: None };
                        } else {
                            st.pending = Pending::Emul {
                                skip,
                                read: Some(rec),
                            };
                        }
                        return Ok(Step::Exit);
                    }
                },
                Outcome::Exception { vector, error, cr2 } => {
                    st.emul_log.clear();
                    if skip > 0 {
                        // The fault is the instruction's, past the prefix.
                        let mut r = st.hw.get_regs();
                        r.rip = emulate::advance(&st.hw.get_sregs(), r.rip, skip as u64);
                        st.hw.set_regs(&r);
                    }
                    if let Some(a) = cr2 {
                        let mut s = st.hw.get_sregs();
                        s.cr2 = a;
                        st.hw.set_sregs(&s);
                    }
                    st.hw.queue_exception(vector, error);
                    return Ok(Step::Again);
                }
                Outcome::Debug { dr6, dr7 } => {
                    st.emul_log.clear();
                    let mut r = st.hw.get_regs();
                    if skip > 0 {
                        r.rip = emulate::advance(&st.hw.get_sregs(), r.rip, skip as u64);
                        st.hw.set_regs(&r);
                    }
                    let (mut d, _) = st.hw.debug_regs();
                    d.dr6 = dr6;
                    st.hw.set_debug_regs(d, dr7);
                    st.hw.queue_exception(1, None);
                    return Ok(Step::Again);
                }
                Outcome::Unhandled => {
                    st.emul_log.clear();
                    let mut r = st.hw.get_regs();
                    if skip > 0 {
                        // Forced emulation of an instruction the emulator
                        // does not know: the CPU runs it.
                        r.rip = emulate::advance(&st.hw.get_sregs(), r.rip, skip as u64);
                        st.hw.set_regs(&r);
                        return Ok(Step::Again);
                    }
                    let s = st.hw.get_sregs();
                    let lin = if emulate::long_code(&s) {
                        r.rip
                    } else {
                        s.cs.base.wrapping_add(r.rip) & 0xffff_ffff
                    };
                    // The instruction may have changed under the exit (another
                    // vCPU wrote it, kvm-unit-tests' cr3 intercept bypass):
                    // let the CPU run it once more, as KVM retries, before
                    // giving up on it.
                    if st.retry_rip != Some(lin) {
                        st.retry_rip = Some(lin);
                        return Ok(Step::Again);
                    }
                    st.retry_rip = None;
                    let mut b = [0u8; 15];
                    let n = emulate::read_linear(guest, &s, lin, &mut b);
                    warn!(
                        "[kvm] vcpu {}: cannot emulate the instruction at rip {:#x}: {:02x?}",
                        self.id,
                        r.rip,
                        &b[..n]
                    );
                    return self.emulation_failure(lin, MMUFlags::EXECUTE);
                }
            }
        }
    }

    /// An emulated MMIO access to a device in the kernel: the local APIC,
    /// the IOAPIC (full irqchip), an ioeventfd. `None` when it is user
    /// space's; `Some(true)` when it is done but user space must see an
    /// exit now (an EOI for its IOAPIC, already in `kvm_run`).
    fn kernel_mmio(&self, rec: &mut crate::fs::x86_emul::MmioRec) -> LxResult<Option<bool>> {
        let gpa = rec.gpa;
        if self.vm.lapic_in_kernel() && self.apic.lock().mmio_base() == gpa & !0xfff {
            let off = (gpa & 0xfff) as usize;
            if !rec.write {
                let a = self.apic.lock();
                let v = if a.mmio_hole() {
                    u64::MAX
                } else {
                    a.read(off & !3, now_ns()) as u64 >> ((off & 3) * 8)
                };
                rec.data = v & lenmask(rec.len);
                return Ok(Some(false));
            }
            let effect = {
                let mut a = self.apic.lock();
                if a.mmio_hole() {
                    return Ok(Some(false));
                }
                let e = a.write(off, rec.data as u32, now_ns());
                if e == Effect::Timer {
                    self.arm_timer(&a);
                }
                e
            };
            if let Effect::Eoi { vector, .. } = effect {
                self.hv_eoi(vector);
            }
            return Ok(Some(match effect {
                Effect::Ipi(m) => {
                    self.vm.deliver(m, Some(self.id));
                    false
                }
                Effect::Eoi {
                    vector,
                    level: true,
                } if self.vm.full() => {
                    self.vm.ioapic_eoi(vector);
                    false
                }
                Effect::Eoi { vector, level } if level && self.vm.ioapic_handles(vector) => {
                    self.put32(run::EXIT_REASON, run::EXIT_IOAPIC_EOI)?;
                    self.run.write(run::U, &[vector])?;
                    true
                }
                _ => false,
            }));
        }
        if self.vm.full() && self.vm.ioapic_at(gpa) {
            let base = self.vm.chips.lock().as_ref().map_or(0, |c| c.ioapic.base);
            let off = gpa.wrapping_sub(base);
            if !rec.write {
                let v = self
                    .vm
                    .chips
                    .lock()
                    .as_ref()
                    .map_or(0, |c| c.ioapic.read(off & !3)) as u64;
                rec.data = (v >> ((off & 3) * 8)) & lenmask(rec.len);
                return Ok(Some(false));
            }
            let sent = self
                .vm
                .chips
                .lock()
                .as_mut()
                .and_then(|c| c.ioapic.write(off & !3, rec.data as u32));
            if let Some((p, m)) = sent {
                self.vm.send(alloc::vec![(Some(p), m)]);
            }
            return Ok(Some(false));
        }
        if rec.write && self.vm.ioevent(false, gpa, rec.len as u32, rec.data) {
            return Ok(Some(false));
        }
        Ok(None)
    }

    fn step(&self, st: &mut VcpuState, guest: &Guest, exit: Exit) -> LxResult<Step> {
        if self.vm.lapic_in_kernel() {
            // The guest may have moved or turned on its APIC in the trip
            // that ended here (a `wrmsr` the vCPU handles without an exit),
            // and the access that ended it be to the page it moved to: read
            // the base from the vCPU now, not at the next entry. Stale, a
            // disable / re-enable / SPIV write went to user space as an MSI
            // write and came back as vector 0xff (kvm-unit-tests apic).
            if let Some(b) = st.hw.get_msr(MSR_APIC_BASE) {
                let mut a = self.apic.lock();
                if a.base != b {
                    a.set_base(b);
                }
            }
            match exit {
                Exit::Cr4Write => return self.cr4_write(st, guest),
                Exit::X2apicMsr { msr, write } => {
                    return self.x2apic_msr(st, msr, write);
                }
                Exit::Fault { gpa, .. } => {
                    // The page stays the APIC's while it is disabled or in
                    // x2APIC mode too, as a hole (KVM_X86_QUIRK_LAPIC_MMIO_HOLE):
                    // it must not fall through to user space, where it is
                    // the MSI window.
                    let page = Some(self.apic.lock().mmio_base());
                    if page == Some(gpa & !0xfff) || (self.vm.full() && self.vm.ioapic_at(gpa)) {
                        st.emul_log.clear();
                        return self.emulate_insn(st, guest, 0);
                    }
                }
                Exit::Hlt => {
                    // A single-step #DB from the HLT goes in first.
                    if !st.hw.exception_pending() {
                        self.apic.lock().mp_state = lapic::mp::HALTED;
                    }
                    return Ok(Step::Again);
                }
                Exit::Io {
                    port,
                    size: 1,
                    out,
                    value,
                } => {
                    if let Some(v) = self.vm.chip_io(port, out, value as u8) {
                        if !out {
                            st.hw.complete_in(v as u32);
                        }
                        return Ok(Step::Again);
                    }
                }
                Exit::InterruptWindow => {
                    let ready = st.user_window
                        && st.ext.is_none()
                        && st.hw.ready_for_interrupt()
                        && self.apic.lock().accepts_pic();
                    if !ready {
                        return Ok(Step::Again);
                    }
                }
                _ => {}
            }
        }
        Ok(match exit {
            Exit::Fault { gpa, access } => match guest.handle_fault(gpa as usize, access) {
                Ok(()) => Step::Again,
                // Nothing mapped there (MMIO), or a write to a read-only
                // slot: emulate the access for user space.
                Err(_) => {
                    st.emul_log.clear();
                    return self.emulate_insn(st, guest, 0);
                }
            },
            Exit::StringIo {
                port,
                size,
                out,
                rep,
                addr_size,
                seg,
                len,
            } => match emulate::string_io(guest, &mut st.hw, size, out, rep, addr_size, seg, len) {
                None => {
                    let rip = st.hw.get_regs().rip;
                    return self.emulation_failure(rip, MMUFlags::READ);
                }
                Some(c) if c.count == 0 => Step::Again,
                Some(c) => {
                    if out {
                        self.run.write(PIO_OFFSET, &c.out_data)?;
                    }
                    st.pending = c.pending;
                    self.put_io(port, size, out, c.count)?;
                    Step::Exit
                }
            },
            Exit::InterruptWindow => {
                self.put32(run::EXIT_REASON, run::EXIT_IRQ_WINDOW_OPEN)?;
                Step::Exit
            }
            Exit::Io {
                port,
                size,
                out,
                value,
            } => {
                if out
                    && self
                        .vm
                        .ioevent(true, port as u64, size as u32, value as u64)
                {
                    return Ok(Step::Again);
                }
                if out {
                    self.run
                        .write(PIO_OFFSET, &value.to_le_bytes()[..size as usize])?;
                } else {
                    st.pending = Pending::IoIn(size);
                }
                self.put_io(port, size, out, 1)?;
                Step::Exit
            }
            Exit::Hlt => {
                self.put32(run::EXIT_REASON, run::EXIT_HLT)?;
                Step::Exit
            }
            Exit::Interrupt => Step::Yield,
            // A local APIC in user space (or none): x2APIC is the in-kernel
            // APIC's, and without it its MSRs do not exist.
            Exit::X2apicMsr { .. } => {
                st.hw.fail_msr();
                Step::Again
            }
            Exit::Cr4Write => return self.cr4_write(st, guest),
            Exit::Vmrun => {
                self.vmrun(st, guest);
                Step::Again
            }
            Exit::VmLoadSave { save } => {
                self.vmloadsave(st, guest, save);
                Step::Again
            }
            Exit::NestedExit => {
                self.nested_vmexit(st, guest);
                Step::Again
            }
            Exit::NestedNpf { gpa, info1 } => return self.nested_npf(st, guest, gpa, info1),
            Exit::GifSet => Step::Again,
            Exit::NestedMap {
                map,
                io,
                info1,
                msr,
            } => {
                use kernel_hal::hwvirt as hw;
                let mem = guest.vmar();
                let byte = |i: usize| {
                    let mut b = [0u8];
                    mem.read_memory(map as usize + i, &mut b).ok().map(|_| b[0])
                };
                let hit = if io {
                    hw::svm_iopm_hit_at(byte, info1)
                } else {
                    hw::svm_msrpm_hit_at(byte, msr, info1 & 1 != 0)
                };
                if hit {
                    self.nested_vmexit(st, guest);
                    Step::Again
                } else {
                    match st.hw.nested_pass() {
                        Some(exit) => return self.step(st, guest, exit),
                        None => Step::Again,
                    }
                }
            }
            Exit::HvMsr { msr, write } => return self.hv_msr(st, msr, write),
            Exit::HvHypercall => return self.hv_hypercall(st, guest),
            Exit::Gp { error } => return self.vmware_backdoor(st, guest, error),
            Exit::Ud => {
                let r = st.hw.get_regs();
                let s = st.hw.get_sregs();
                let lin = if emulate::long_code(&s) {
                    r.rip
                } else {
                    s.cs.base.wrapping_add(r.rip) & 0xffff_ffff
                };
                let mut b = [0u8; 5];
                let n = emulate::read_linear(guest, &s, lin, &mut b);
                if crate::fs::x86_emul::is_fep(&b[..n]) {
                    st.emul_log.clear();
                    return self.emulate_insn(st, guest, 5);
                }
                st.hw.queue_exception(6, None);
                Step::Again
            }
            Exit::ClockMsr { msr, value } => {
                self.kvm_clock(st, guest, msr, value);
                Step::Again
            }
            Exit::Shutdown => {
                let (r, sr) = (st.hw.get_regs(), st.hw.get_sregs());
                warn!(
                    "[kvm] vcpu {}: triple fault at {:04x}:{:#x} (cs base {:#x}) cr0 {:#x} cr4 {:#x} efer {:#x} rflags {:#x}",
                    self.id, sr.cs.selector, r.rip, sr.cs.base, sr.cr0, sr.cr4, sr.efer, r.rflags
                );
                self.put32(run::EXIT_REASON, run::EXIT_SHUTDOWN)?;
                Step::Exit
            }
            Exit::Unhandled { code, info } => {
                warn!(
                    "[kvm] vcpu {}: unhandled exit {:#x} ({:#x})",
                    self.id, code, info
                );
                if code == kernel_hal::vcpu::UNHANDLED_ENABLE || code >= 0x1_0000 {
                    self.put32(run::EXIT_REASON, run::EXIT_FAIL_ENTRY)?;
                    self.put64(run::U, code)?;
                    self.put32(run::U + 8, kernel_hal::cpu::cpu_id() as u32)?;
                } else {
                    self.put32(run::EXIT_REASON, run::EXIT_UNKNOWN)?;
                    self.put64(run::U, code)?;
                }
                Step::Exit
            }
        })
    }

    /// The guest's clock now (ns): the host's monotonic clock plus what
    /// `KVM_SET_CLOCK` asked for.
    fn guest_clock_ns(&self) -> u64 {
        now_ns().wrapping_add(*self.vm.clock_offset.lock() as u64)
    }

    /// The guest wrote a kvmclock MSR: fill the record it points at.
    fn kvm_clock(&self, st: &mut VcpuState, guest: &Guest, msr: u32, value: u64) {
        use super::x86_pvclock as pv;
        st.clock_version = st.clock_version.wrapping_add(2) & !1;
        let version = st.clock_version;
        match msr {
            // Wall clock: the wall time when the guest's clock read 0. At
            // address 0 nothing is written, as KVM's `kvm_write_wall_clock`
            // (a guest writing back what it read, 0, would otherwise lose
            // its real-mode page: kvm-unit-tests msr_intercept_check, then
            // svm_init_startup_test's SIPI at vector 0).
            0x11 | 0x4b56_4d00 if value == 0 => {}
            0x11 | 0x4b56_4d00 => {
                let wall = kernel_hal::timer::wall_clock_now().as_nanos() as u64;
                let at_zero = wall.saturating_sub(self.guest_clock_ns());
                let rec = pv::wall_clock(
                    version,
                    (at_zero / 1_000_000_000) as u32,
                    (at_zero % 1_000_000_000) as u32,
                );
                let _ = guest.vmar().write_memory(value as usize, &rec);
            }
            // Async page faults switched on, delivered as an interrupt
            // (KVM_ASYNC_PF_ENABLED | KVM_ASYNC_PF_DELIVERY_AS_INT): the
            // guest is first told to wake up everything waiting (token
            // ~0), as KVM's `kvm_async_pf_wakeup_all`. Pages are never
            // "not present" here otherwise: guest memory faults in without
            // sleeping on I/O.
            0x4b56_4d02 => {
                if value & 1 != 0 && value & 8 != 0 {
                    let vector = st.hw.get_msr(0x4b56_4d06).unwrap_or(0) as u8;
                    let token_at = (value & !0x3f) as usize + 4;
                    let _ = guest.vmar().write_memory(token_at, &u32::MAX.to_le_bytes());
                    if vector >= 32 && self.vm.lapic_in_kernel() {
                        self.vm.deliver(
                            Message {
                                vector,
                                mode: 0,
                                logical: false,
                                level: false,
                                shorthand: 1,
                                dest: 0,
                                deassert: false,
                            },
                            Some(self.id),
                        );
                    }
                }
            }
            // System time: enabled by bit 0. One record for the whole run:
            // the guest's TSC is the host's, and the host's TSCs agree.
            _ => {
                if value & 1 == 0 {
                    return;
                }
                let gpa = (value & !1) as usize;
                // Odd while it is being written, as KVM.
                let _ = guest
                    .vmar()
                    .write_memory(gpa, &version.wrapping_sub(1).to_le_bytes());
                let tsc = st.hw.guest_tsc();
                let now = self.guest_clock_ns();
                let rec = pv::time_info(
                    version,
                    tsc,
                    now,
                    kernel_hal::cpu::tsc_hz(),
                    pv::FLAG_TSC_STABLE,
                );
                if guest.vmar().write_memory(gpa, &rec).is_err() {
                    warn!(
                        "[kvm] vcpu {}: kvmclock at {:#x} is not guest RAM",
                        self.id, gpa
                    );
                }
            }
        }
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

    /// The fields every exit carries: IF, CR8, APIC base.
    fn fill_common(&self, st: &VcpuState) -> LxResult {
        let regs = st.hw.get_regs();
        let sregs = st.hw.get_sregs();
        self.run
            .write(run::IF_FLAG, &[((regs.rflags >> 9) & 1) as u8])?;
        let (ready, cr8, apic_base) = if self.vm.lapic_in_kernel() {
            let a = self.apic.lock();
            (
                st.hw.ready_for_interrupt() && st.ext.is_none() && a.accepts_pic(),
                (a.read(lapic::reg::TPR, 0) >> 4) as u64,
                a.base,
            )
        } else {
            (st.hw.ready_for_interrupt(), sregs.cr8, sregs.apic_base)
        };
        self.run
            .write(run::READY_FOR_INTERRUPT_INJECTION, &[ready as u8])?;
        self.put64(run::CR8, cr8)?;
        self.put64(run::APIC_BASE, apic_base)?;
        Ok(())
    }

    fn with<R>(&self, f: impl FnOnce(&mut VcpuState) -> LxResult<R>) -> LxResult<R> {
        let mut g = self.state.lock();
        let st = g.as_mut().ok_or(LxError::EBUSY)?;
        f(st)
    }

    /// The vCPU ioctls that need no fd table and do not sleep.
    fn vcpu_ioctl(&self, cmd: u32, arg: usize) -> LxResult<usize> {
        match cmd {
            ioc::GET_REGS => {
                let r = self.with(|st| Ok(st.hw.get_regs()))?;
                UserOutPtr::<Regs>::from(arg).write(r)?;
                Ok(0)
            }
            ioc::SET_REGS => {
                let r: Regs = UserInPtr::<Regs>::from(arg).read()?;
                self.with(|st| {
                    st.hw.set_regs(&r);
                    st.pending = Pending::None;
                    Ok(0)
                })
            }
            ioc::GET_SREGS => {
                let mut s = self.with(|st| Ok(st.hw.get_sregs()))?;
                if self.vm.lapic_in_kernel() {
                    let a = self.apic.lock();
                    s.cr8 = (a.read(lapic::reg::TPR, 0) >> 4) as u64;
                    s.apic_base = a.base;
                }
                UserOutPtr::<Sregs>::from(arg).write(s)?;
                Ok(0)
            }
            ioc::SET_SREGS => {
                let s: Sregs = UserInPtr::<Sregs>::from(arg).read()?;
                if self.vm.lapic_in_kernel() {
                    let mut a = self.apic.lock();
                    a.set_base(s.apic_base);
                    a.write(lapic::reg::TPR, ((s.cr8 & 0xf) << 4) as u32, now_ns());
                }
                self.with(|st| {
                    st.hw.set_sregs(&s);
                    Ok(0)
                })
            }
            ioc::SET_CPUID2 => {
                let e = read_cpuid2(arg)?;
                self.with(|st| {
                    st.hw.set_cpuid(&e);
                    Ok(0)
                })
            }
            ioc::GET_CPUID2 => {
                let e = self.with(|st| Ok(st.hw.cpuid().to_vec()))?;
                write_cpuid2(arg, &e)
            }
            ioc::INTERRUPT => {
                let irq: u32 = UserInPtr::<u32>::from(arg).read()?;
                if irq > 255 {
                    return Err(LxError::EINVAL);
                }
                let split = self.vm.lapic_in_kernel();
                // The PIC is here: user space has no vector to give.
                if self.vm.full() {
                    return Err(LxError::ENXIO);
                }
                self.with(|st| {
                    if split {
                        // The PIC's vector: in when LINT0 lets it.
                        if st.ext.is_some() {
                            return Err(LxError::EEXIST);
                        }
                        st.ext = Some(irq as u8);
                        Ok(0)
                    } else if st.hw.queue_interrupt(irq as u8) {
                        Ok(0)
                    } else {
                        Err(LxError::EEXIST)
                    }
                })
            }
            ioc::GET_XSAVE => {
                let area = self.with(|st| Ok(st.hw.fpu_area().to_vec()))?;
                UserOutPtr::<u8>::from(arg).write_array(&area)?;
                Ok(0)
            }
            ioc::SET_XSAVE => {
                let area = UserInPtr::<u8>::from(arg).read_array(4096)?;
                self.with(|st| {
                    if st.hw.set_fpu_area(&area) {
                        Ok(0)
                    } else {
                        Err(LxError::EINVAL)
                    }
                })
            }
            ioc::GET_FPU => {
                let area = self.with(|st| Ok(st.hw.fpu_area().to_vec()))?;
                UserOutPtr::<u8>::from(arg).write_array(&state::fpu_from_fxsave(&area))?;
                Ok(0)
            }
            ioc::SET_FPU => {
                let fpu = UserInPtr::<u8>::from(arg).read_array(state::KVM_FPU_SIZE)?;
                self.with(|st| {
                    let mut area = st.hw.fpu_area().to_vec();
                    state::fpu_into_fxsave(&fpu, &mut area, st.hw.xsave_mask() != 0);
                    if st.hw.set_fpu_area(&area) {
                        Ok(0)
                    } else {
                        Err(LxError::EINVAL)
                    }
                })
            }
            ioc::GET_XCRS => {
                let x = self.with(|st| Ok(st.hw.xcr0()))?;
                UserOutPtr::<u8>::from(arg).write_array(&state::xcrs(x))?;
                Ok(0)
            }
            ioc::SET_XCRS => {
                let b = UserInPtr::<u8>::from(arg).read_array(state::KVM_XCRS_SIZE)?;
                let list = state::parse_xcrs(&b).ok_or(LxError::EINVAL)?;
                self.with(|st| {
                    for (xcr, v) in list {
                        if xcr != 0 || !st.hw.set_xcr0(v) {
                            return Err(LxError::EINVAL);
                        }
                    }
                    Ok(0)
                })
            }
            ioc::GET_VCPU_EVENTS => {
                let e = self.with(|st| {
                    Ok(state::events(
                        st.hw.pending_interrupt(),
                        st.hw.interrupt_shadow(),
                    ))
                })?;
                UserOutPtr::<u8>::from(arg).write_array(&e)?;
                Ok(0)
            }
            ioc::SET_VCPU_EVENTS => {
                let b = UserInPtr::<u8>::from(arg).read_array(state::KVM_EVENTS_SIZE)?;
                let ev = state::parse_events(&b);
                self.with(|st| {
                    if let Some(shadow) = ev.shadow {
                        st.hw.set_interrupt_shadow(shadow);
                    }
                    if let Some(v) = ev.interrupt {
                        st.hw.queue_interrupt(v);
                    }
                    Ok(0)
                })
            }
            // Without an in-kernel APIC every vCPU is RUNNABLE; user space
            // keeps halted / INIT-received itself.
            ioc::GET_MP_STATE => {
                let st = if self.vm.lapic_in_kernel() {
                    self.apic.lock().mp_state
                } else {
                    lapic::mp::RUNNABLE
                };
                UserOutPtr::<u32>::from(arg).write(st)?;
                Ok(0)
            }
            ioc::SET_MP_STATE => {
                let st: u32 = UserInPtr::<u32>::from(arg).read()?;
                if st > lapic::mp::SIPI_RECEIVED {
                    return Err(LxError::EINVAL);
                }
                if self.vm.lapic_in_kernel() {
                    self.apic.lock().mp_state = st;
                    self.kick_me();
                }
                Ok(0)
            }
            // QEMU's TPR patching for old Windows guests (`kvmvapic`): the
            // address is accepted; the TPR is not mirrored there, and TPR
            // accesses are not reported (QEMU then leaves the guest's code
            // alone).
            ioc::SET_VAPIC_ADDR => {
                let _: u64 = UserInPtr::<u64>::from(arg).read()?;
                if !self.vm.lapic_in_kernel() {
                    return Err(LxError::ENXIO);
                }
                Ok(0)
            }
            ioc::TPR_ACCESS_REPORTING => {
                let _: u32 = UserInPtr::<u32>::from(arg).read()?;
                if !self.vm.lapic_in_kernel() {
                    return Err(LxError::ENXIO);
                }
                Ok(0)
            }
            ioc::GET_LAPIC => {
                if !self.vm.lapic_in_kernel() {
                    return Err(LxError::ENXIO);
                }
                let st = self.apic.lock().state(now_ns());
                UserOutPtr::<u8>::from(arg).write_array(&st)?;
                Ok(0)
            }
            ioc::SET_LAPIC => {
                if !self.vm.lapic_in_kernel() {
                    return Err(LxError::ENXIO);
                }
                let b = UserInPtr::<u8>::from(arg).read_array(lapic::STATE_SIZE)?;
                let mut st = [0u8; lapic::STATE_SIZE];
                st.copy_from_slice(&b);
                {
                    let mut a = self.apic.lock();
                    a.set_state(&st, now_ns());
                    self.arm_timer(&a);
                }
                self.kick_me();
                Ok(0)
            }
            ioc::NMI => {
                if self.vm.lapic_in_kernel() {
                    self.apic.lock().queue_nmi();
                    self.kick_me();
                    Ok(0)
                } else {
                    self.with(|st| {
                        if st.hw.inject_nmi() {
                            Ok(0)
                        } else {
                            Err(LxError::EBUSY)
                        }
                    })
                }
            }
            ioc::ENABLE_CAP => {
                // `struct kvm_enable_cap { u32 cap; u32 flags; ... }`:
                // the SynIC (SYNIC2: its pages are not zeroed when the guest
                // turns them on).
                let a: [u32; 2] = UserInPtr::<[u32; 2]>::from(arg).read()?;
                match a[0] {
                    123 | 148 if a[1] == 0 => {
                        let mut h = self.hv.lock();
                        h.active = true;
                        h.synic2 = a[0] == 148;
                        Ok(0)
                    }
                    _ => Err(LxError::EINVAL),
                }
            }
            ioc::GET_SUPPORTED_HV_CPUID => write_cpuid2(arg, &hv_cpuid()),
            ioc::GET_MSRS => self.msrs(arg, false),
            ioc::SET_MSRS => self.msrs(arg, true),
            ioc::SET_SIGNAL_MASK => {
                // `struct kvm_signal_mask { u32 len; u8 sigset[]; }`; NULL
                // clears it.
                if arg == 0 {
                    *self.run_sigmask.lock() = None;
                    return Ok(0);
                }
                let len: u32 = UserInPtr::<u32>::from(arg).read()?;
                if len != 8 {
                    return Err(LxError::EINVAL);
                }
                let b: [u8; 8] = UserInPtr::<[u8; 8]>::from(arg + 4).read()?;
                *self.run_sigmask.lock() = Some(u64::from_le_bytes(b));
                Ok(0)
            }
            // The guest's TSC is the host's (no offset or scaling yet).
            ioc::GET_TSC_KHZ => Ok((kernel_hal::cpu::tsc_hz() / 1000) as usize),
            ioc::GET_DEBUGREGS => {
                let (dr, dr7) = self.with(|st| Ok(st.hw.debug_regs()))?;
                let mut r = [0u64; 16];
                r[..4].copy_from_slice(&dr.db);
                r[4] = dr.dr6;
                r[5] = dr7;
                UserOutPtr::<[u64; 16]>::from(arg).write(r)?;
                Ok(0)
            }
            ioc::SET_DEBUGREGS => {
                let r: [u64; 16] = UserInPtr::<[u64; 16]>::from(arg).read()?;
                // flags must be 0; DR6 and DR7 have no bits above 31.
                if r[6] != 0 || r[4] >> 32 != 0 || r[5] >> 32 != 0 {
                    return Err(LxError::EINVAL);
                }
                let dr = GuestDr {
                    db: [r[0], r[1], r[2], r[3]],
                    dr6: r[4],
                };
                self.with(|st| {
                    st.hw.set_debug_regs(dr, r[5]);
                    Ok(0)
                })
            }
            ioc::X86_SETUP_MCE => {
                let cap: u64 = UserInPtr::<u64>::from(arg).read()?;
                if !tables::mce_cap_ok(cap) {
                    return Err(LxError::EINVAL);
                }
                self.with(|st| {
                    st.hw.set_msr(MSR_MCG_CAP, cap);
                    if cap & (1 << 8) != 0 {
                        st.hw.set_msr(MSR_MCG_CAP + 2, u64::MAX); // MCG_CTL
                    }
                    Ok(0)
                })
            }
            _ => Err(LxError::ENOTTY),
        }
    }

    /// `struct kvm_msrs { u32 nmsrs; u32 pad; struct kvm_msr_entry { u32
    /// index; u32 reserved; u64 data; } entries[]; }`: returns how many it
    /// did, stopping at the first one it cannot, as KVM does.
    fn msrs(&self, arg: usize, set: bool) -> LxResult<usize> {
        let n: u32 = UserInPtr::<u32>::from(arg).read()?;
        if n > 1024 {
            return Err(LxError::E2BIG);
        }
        let mut entries: Vec<[u64; 2]> =
            UserInPtr::<[u64; 2]>::from(arg + 8).read_array(n as usize)?;
        let done = self.with(|st| {
            let mut done = 0;
            for e in entries.iter_mut() {
                let index = e[0] as u32;
                if hv::hv_msr(index) {
                    self.tsc_off.store(st.hw.tsc_offset(), Ordering::Relaxed);
                    let mut part = self.vm.hv.lock();
                    let mut env = self.hv_env(part.scale, false);
                    let mut h = self.hv.lock();
                    if set {
                        if h.set_msr(&mut part, index, e[1], true, &mut env).is_none() {
                            break;
                        }
                        self.hv_vp.store(h.vp_index, Ordering::Relaxed);
                    } else {
                        match h.get_msr(&part, index, true, &env) {
                            Some(v) => e[1] = v,
                            None => break,
                        }
                    }
                } else if set {
                    if index == 0x10 {
                        let host = unsafe { core::arch::x86_64::_rdtsc() };
                        let hz = kernel_hal::cpu::tsc_hz().max(1);
                        let mut sync = self.vm.tsc_sync.lock();
                        let off = match *sync {
                            Some((v, at, off)) if v == e[1] && host.wrapping_sub(at) < hz => off,
                            _ => e[1].wrapping_sub(host),
                        };
                        *sync = Some((e[1], host, off));
                        st.hw.set_tsc_offset(off);
                    } else if !st.hw.set_msr_from_host(index, e[1]) {
                        break;
                    }
                } else {
                    match st.hw.get_msr(index) {
                        Some(v) => e[1] = v,
                        None => break,
                    }
                }
                done += 1;
            }
            Ok(done)
        })?;
        if !set {
            UserOutPtr::<[u64; 2]>::from(arg + 8).write_array(&entries[..done])?;
        }
        Ok(done)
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
anon_file!(VcpuFd, "anon_inode:kvm-vcpu", vcpu_ioctl, {
    /// The `kvm_run` page and the I/O page (`mmap` of the vCPU fd).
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
