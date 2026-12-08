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

use super::x86_irqchip::{Ioapic, Pic, Pit};
use super::x86_lapic::{self as lapic, Effect, Lapic, Message};
use super::*;
use crate::sync::{Event, EventBus};
use alloc::collections::BTreeMap;
use alloc::sync::Weak;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use kernel_hal::user::{UserInPtr, UserOutPtr};
use kernel_hal::vcpu::{CpuidEntry, Exit, GuestDr, Regs, Sregs, Vcpu};
use kernel_hal::MMUFlags;
use lock::Mutex;
use zircon_object::hypervisor::Guest;
use zircon_object::object::*;
use zircon_object::vm::{VmObject, PAGE_SIZE};
use zircon_object::ZxError;

mod emulate;
mod state;
use emulate::Pending;

/// The ioctl numbers (`KVMIO` = 0xAE).
pub mod ioc {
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
}

/// `KVM_API_VERSION`.
pub const API_VERSION: usize = 12;

/// The bytes of the vCPU mapping: `struct kvm_run` in the first page, the
/// data of port I/O in the second (KVM's `KVM_PIO_PAGE_OFFSET`).
pub const VCPU_MMAP_SIZE: usize = 2 * PAGE_SIZE;
const PIO_OFFSET: usize = PAGE_SIZE;

/// The most vCPUs one VM may have (`KVM_CAP_NR_VCPUS`/`MAX_VCPUS`).
pub const MAX_VCPUS: usize = 64;
/// The most memory slots (`KVM_CAP_NR_MEMSLOTS`).
pub const MAX_SLOTS: u32 = 509;

/// `KVM_CAP_*` this kernel answers yes to (and with what).
///
/// Both in-kernel irqchips are there: the full one (`KVM_CREATE_IRQCHIP`,
/// QEMU's default `kernel-irqchip=on`: local APICs ([`lapic`]), PICs,
/// IOAPIC and PIT here, [`super::x86_irqchip`]) and the split one
/// (`KVM_ENABLE_CAP(KVM_CAP_SPLIT_IRQCHIP)`, `kernel-irqchip=split`: only
/// the local APICs here). QEMU's `kernel-irqchip=off` is refused by QEMU
/// itself ("KVM does not support userspace APIC").
fn check_extension(cap: usize) -> usize {
    match cap {
        0 => 1,                   // IRQCHIP
        3 => 1,                   // USER_MEMORY
        4 => 1,                   // SET_TSS_ADDR
        7 => 1,                   // EXT_CPUID
        9 => MAX_VCPUS,           // NR_VCPUS
        10 => MAX_SLOTS as usize, // NR_MEMSLOTS
        14 => 1,                  // MP_STATE
        21 => 1,                  // DESTROY_MEMORY_REGION_WORKS
        25 => MAX_ROUTES,         // IRQ_ROUTING (how many GSIs)
        32 => 1,                  // IRQFD
        33 => 1,                  // PIT2
        35 => 1,                  // PIT_STATE2
        24 => 1,                  // REINJECT_CONTROL
        30 => 1,                  // JOIN_MEMORY_REGIONS_WORKS
        31 => MCE_BANKS as usize, // MCE
        36 => 1,                  // IOEVENTFD
        37 => 1,                  // SET_IDENTITY_MAP_ADDR
        39 => 1,                  // ADJUST_CLOCK
        40 => 1,                  // INTERNAL_ERROR_DATA
        41 => 1,                  // VCPU_EVENTS
        50 => 1,                  // DEBUGREGS
        51 => 1,                  // X86_ROBUST_SINGLESTEP
        55 => 1,                  // XSAVE
        56 => 1,                  // XCRS
        61 => 1,                  // GET_TSC_KHZ
        66 => MAX_VCPUS,          // MAX_VCPUS
        77 => 1,                  // SIGNAL_MSI
        81 => 1,                  // READONLY_MEM
        121 => 1,                 // SPLIT_IRQCHIP
        122 => 1,                 // IOEVENTFD_ANY_LENGTH
        _ => 0,
    }
}

/// The bytes of `struct kvm_irqchip`.
const IRQCHIP_SIZE: usize = 520;

/// GSIs a routing table may name (`KVM_MAX_IRQ_ROUTES`).
const MAX_ROUTES: usize = 4096;

/// Machine-check banks a guest may have (`KVM_MAX_MCE_BANKS`).
const MCE_BANKS: u64 = 32;
/// `MCG_CTL_P | MCG_SER_P`: what `KVM_X86_SETUP_MCE` accepts beyond the
/// bank count, as KVM.
const MCE_CAP_SUPPORTED: u64 = (1 << 8) | (1 << 24);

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
        ioc::CHECK_EXTENSION => Ok(check_extension(arg)),
        ioc::GET_VCPU_MMAP_SIZE => Ok(VCPU_MMAP_SIZE),
        ioc::GET_SUPPORTED_CPUID => write_cpuid2(arg, &supported_cpuid()),
        ioc::GET_MSR_INDEX_LIST => write_msr_list(arg, SAVED_MSRS),
        ioc::X86_GET_MCE_CAP_SUPPORTED => {
            UserOutPtr::<u64>::from(arg).write(MCE_CAP_SUPPORTED | MCE_BANKS)?;
            Ok(0)
        }
        _ => Err(LxError::ENOTTY),
    }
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
/// does not virtualize (VMX/SVM, MONITOR, x2APIC and the TSC deadline timer
/// until there is an in-kernel APIC) and with the hypervisor bit.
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
    for e in out.iter_mut() {
        match e.function {
            1 => {
                // VMX(5) SMX(6) MONITOR(3) x2APIC(21) TSC_DEADLINE(24) off;
                // HYPERVISOR(31) on.
                e.ecx &= !((1 << 3) | (1 << 5) | (1 << 6) | (1 << 21) | (1 << 24));
                e.ecx |= 1 << 31;
            }
            0x8000_0001 => e.ecx &= !(1 << 2), // SVM
            // No virtual PMU: its counters are not saved or switched.
            0xa => {
                (e.eax, e.ebx, e.ecx, e.edx) = (0, 0, 0, 0);
            }
            _ => {}
        }
    }
    // Leaf 0xd sub-leaves that describe nothing are dropped.
    out.retain(|e| !(e.function == 0xd && e.index >= 2 && e.eax == 0));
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
        eax: (1 << 0) | (1 << 1) | (1 << 3) | (1 << 24),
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

/// One memory slot: guest-physical start and size.
#[derive(Debug, Clone, Copy)]
struct Slot {
    gpa: usize,
    size: usize,
}

/// `struct kvm_userspace_memory_region`.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
struct MemoryRegion {
    slot: u32,
    flags: u32,
    guest_phys_addr: u64,
    memory_size: u64,
    userspace_addr: u64,
}

/// `KVM_MEM_LOG_DIRTY_PAGES`: accepted, and every page of the slot is
/// reported dirty (no write tracking yet): right for QEMU's display, which
/// then redraws all of it, and for anything else only slower.
const MEM_LOG_DIRTY_PAGES: u32 = 1 << 0;
/// `KVM_MEM_READONLY`.
const MEM_READONLY: u32 = 1 << 1;

/// `struct kvm_ioeventfd`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct IoEventFdArgs {
    pub datamatch: u64,
    pub addr: u64,
    pub len: u32,
    pub fd: i32,
    pub flags: u32,
    pub pad: [u8; 36],
}

impl Default for IoEventFdArgs {
    fn default() -> Self {
        IoEventFdArgs {
            datamatch: 0,
            addr: 0,
            len: 0,
            fd: -1,
            flags: 0,
            pad: [0; 36],
        }
    }
}

/// `KVM_IOEVENTFD_FLAG_*`.
const IOEVENTFD_DATAMATCH: u32 = 1 << 0;
const IOEVENTFD_PIO: u32 = 1 << 1;
const IOEVENTFD_DEASSIGN: u32 = 1 << 2;

/// A guest write that signals an eventfd instead of stopping the vCPU
/// (`KVM_IOEVENTFD`): how QEMU's virtio devices hear a queue notification
/// on their own thread.
struct IoEvent {
    pio: bool,
    addr: u64,
    /// 0: any length.
    len: u32,
    datamatch: Option<u64>,
    efd: Arc<crate::fs::eventfd::EventFd>,
}

impl IoEvent {
    fn matches(&self, pio: bool, addr: u64, len: u32, value: u64) -> bool {
        let mask = if len >= 8 {
            u64::MAX
        } else {
            (1u64 << (len * 8)) - 1
        };
        self.pio == pio
            && self.addr == addr
            && (self.len == 0 || self.len == len)
            && self.datamatch.is_none_or(|d| d & mask == value & mask)
    }
}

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
    /// `KVM_IRQFD`s: eventfd, GSI, and the hook on the eventfd.
    irqfds: Mutex<Vec<(Arc<crate::fs::eventfd::EventFd>, u32, u64)>>,
    me: Weak<VmFd>,
}

impl_kobject!(VmFd);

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

/// One destination of a GSI (`struct kvm_irq_routing_entry`).
#[derive(Clone, Copy)]
enum Route {
    /// `KVM_IRQ_ROUTING_MSI`: address, data.
    Msi(u64, u32),
    /// `KVM_IRQ_ROUTING_IRQCHIP` to a PIC pin (0-15).
    Pic(u8),
    /// `KVM_IRQ_ROUTING_IRQCHIP` to an IOAPIC pin.
    Ioapic(u8),
}

/// Who drives a chip pin (each pin is the OR of its sources).
const SRC_USER: u32 = 1 << 0;
const SRC_PIT: u32 = 1 << 1;
const SRC_IRQFD: u32 = 1 << 2;

/// KVM's routing after `KVM_CREATE_IRQCHIP`: GSI n to PIC pin n (below 16)
/// and to IOAPIC pin n.
fn default_routes() -> BTreeMap<u32, Vec<Route>> {
    (0..super::x86_irqchip::IOAPIC_PINS as u32)
        .map(|g| {
            let mut r = Vec::new();
            if g < 16 {
                r.push(Route::Pic(g as u8));
            }
            r.push(Route::Ioapic(g as u8));
            (g, r)
        })
        .collect()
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
            split: AtomicBool::new(false),
            chips: Mutex::new(None),
            full: AtomicBool::new(false),
            pit: Mutex::new(None),
            pit_timer: Mutex::new(None),
            ioapic_pins: AtomicU32::new(0),
            vcpu_fds: Mutex::new(Vec::new()),
            routes: Mutex::new(BTreeMap::new()),
            irqfds: Mutex::new(Vec::new()),
            me: me.clone(),
        }))
    }

    pub fn guest(&self) -> &Arc<Guest> {
        &self.guest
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
            })),
            run,
            run_sigmask: Mutex::new(None),
            apic: Mutex::new(Lapic::new(id as u32)),
            wake: EventBus::new(),
            kick,
            timer: Mutex::new(None),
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
                    _ => {}
                }
            }
        }
        if pic_up {
            self.kick_pic();
        }
        self.send(msgs)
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
        self.routes.lock().range(..pins).any(|(_, r)| {
            r.iter().any(|r| match *r {
                Route::Msi(_, d) => d & (1 << 15) != 0 && d as u8 == vector,
                _ => false,
            })
        })
    }

    /// `KVM_IRQFD`, with the eventfd its `fd` names already looked up.
    pub fn irqfd(
        &self,
        gsi: u32,
        flags: u32,
        efd: Option<Arc<crate::fs::eventfd::EventFd>>,
    ) -> LxResult<usize> {
        const DEASSIGN: u32 = 1;
        if flags & !DEASSIGN != 0 || !self.lapic_in_kernel() || gsi as usize >= MAX_ROUTES {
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
                    vm.set_gsi(gsi, SRC_IRQFD, true);
                    vm.set_gsi(gsi, SRC_IRQFD, false);
                }
            }
        });
        // Pushed before the hook can run for a count already there.
        let id = efd.add_hook(hook);
        list.push((efd, gsi, id));
        Ok(0)
    }

    /// `KVM_SET_USER_MEMORY_REGION`: map `[userspace_addr, +memory_size)`
    /// of the calling process at `guest_phys_addr`; size 0 deletes the slot.
    pub fn set_memory_region(
        &self,
        vmar: &Arc<zircon_object::vm::VmAddressRegion>,
        arg: usize,
    ) -> LxResult<usize> {
        let r: MemoryRegion = UserInPtr::<MemoryRegion>::from(arg).read()?;
        let (gpa, size, uaddr) = (
            r.guest_phys_addr as usize,
            r.memory_size as usize,
            r.userspace_addr as usize,
        );
        if (r.slot & 0xffff) >= MAX_SLOTS
            || r.flags & !(MEM_READONLY | MEM_LOG_DIRTY_PAGES) != 0
            || !gpa.is_multiple_of(PAGE_SIZE)
            || !size.is_multiple_of(PAGE_SIZE)
            || !uaddr.is_multiple_of(PAGE_SIZE)
        {
            return Err(LxError::EINVAL);
        }
        let gvmar = self.guest.vmar();
        let mut slots = self.slots.lock();
        if let Some(old) = slots.remove(&r.slot) {
            gvmar.unmap(old.gpa, old.size)?;
        }
        if size == 0 {
            return Ok(0);
        }
        if slots
            .values()
            .any(|s| gpa < s.gpa + s.size && s.gpa < gpa + size)
        {
            return Err(LxError::EEXIST);
        }
        let perms = if r.flags & MEM_READONLY != 0 {
            MMUFlags::READ | MMUFlags::EXECUTE
        } else {
            MMUFlags::READ | MMUFlags::WRITE | MMUFlags::EXECUTE
        };
        // One guest mapping per process mapping the range crosses.
        let mut done = 0;
        while done < size {
            let at = uaddr + done;
            let (vmo, off, left) = vmar
                .find_mapping(at)
                .and_then(|m| m.vmo_span(at))
                .ok_or(LxError::EFAULT)?;
            let len = left.min(size - done);
            if let Err(e) = gvmar.map_ext(
                Some(gpa + done),
                vmo,
                off,
                len,
                MMUFlags::RXW,
                perms,
                false,
                false,
                false,
            ) {
                // Undo what this call mapped.
                if done > 0 {
                    let _ = gvmar.unmap(gpa, done);
                }
                return Err(e.into());
            }
            done += len;
        }
        slots.insert(r.slot, Slot { gpa, size });
        Ok(0)
    }

    /// `KVM_IOEVENTFD`, with the eventfd its `fd` names already looked up
    /// (`None` when that is not an eventfd).
    pub fn ioeventfd(
        &self,
        a: &IoEventFdArgs,
        efd: Option<Arc<crate::fs::eventfd::EventFd>>,
    ) -> LxResult<usize> {
        let pio = a.flags & IOEVENTFD_PIO != 0;
        if a.flags & !(IOEVENTFD_DATAMATCH | IOEVENTFD_PIO | IOEVENTFD_DEASSIGN) != 0
            || !matches!(a.len, 0 | 1 | 2 | 4 | 8)
            // Any length cannot match data, and port I/O has a length.
            || (a.len == 0 && (pio || a.flags & IOEVENTFD_DATAMATCH != 0))
            || (pio && a.addr > 0xffff)
            || a.addr.checked_add(a.len as u64).is_none()
        {
            return Err(LxError::EINVAL);
        }
        let efd = efd.ok_or(LxError::EBADF)?;
        let datamatch = (a.flags & IOEVENTFD_DATAMATCH != 0).then_some(a.datamatch);
        let mut list = self.ioevents.lock();
        let same = |e: &IoEvent| {
            e.pio == pio
                && e.addr == a.addr
                && e.len == a.len
                && e.datamatch == datamatch
                && Arc::ptr_eq(&e.efd, &efd)
        };
        if a.flags & IOEVENTFD_DEASSIGN != 0 {
            let before = list.len();
            list.retain(|e| !same(e));
            return if list.len() < before {
                Ok(0)
            } else {
                Err(LxError::ENOENT)
            };
        }
        // Two registrations that one write could both match are refused,
        // as in KVM.
        if list.iter().any(|e| {
            e.pio == pio
                && e.addr == a.addr
                && (e.len == 0 || a.len == 0 || e.len == a.len)
                && (e.datamatch.is_none() || datamatch.is_none() || e.datamatch == datamatch)
        }) {
            return Err(LxError::EEXIST);
        }
        if list.len() >= 1000 {
            return Err(LxError::ENOSPC);
        }
        list.push(IoEvent {
            pio,
            addr: a.addr,
            len: a.len,
            datamatch,
            efd,
        });
        Ok(0)
    }

    /// Signal the eventfd a guest write is registered for: `true` when
    /// one took it, and the vCPU goes on without user space.
    fn ioevent(&self, pio: bool, addr: u64, len: u32, value: u64) -> bool {
        let list = self.ioevents.lock();
        match list.iter().find(|e| e.matches(pio, addr, len, value)) {
            Some(e) => {
                e.efd.signal(1);
                true
            }
            None => false,
        }
    }

    /// `KVM_GET_DIRTY_LOG`: `struct kvm_dirty_log { u32 slot; u32 pad;
    /// u64 dirty_bitmap; }`. Every page reads as dirty (see
    /// [`MEM_LOG_DIRTY_PAGES`]).
    fn dirty_log(&self, arg: usize) -> LxResult<usize> {
        let a: [u64; 2] = UserInPtr::<[u64; 2]>::from(arg).read()?;
        let slot = a[0] as u32;
        let size = self
            .slots
            .lock()
            .get(&slot)
            .map(|s| s.size)
            .ok_or(LxError::ENOENT)?;
        let pages = size / PAGE_SIZE;
        let words = pages.div_ceil(64);
        let mut bits: Vec<u64> = Vec::new();
        bits.try_reserve_exact(words).map_err(|_| LxError::ENOMEM)?;
        bits.resize(words, u64::MAX);
        if !pages.is_multiple_of(64) {
            bits[words - 1] = (1u64 << (pages % 64)) - 1;
        }
        UserOutPtr::<u64>::from(a[1] as usize).write_array(&bits)?;
        Ok(0)
    }

    /// The VM ioctls that need no fd table.
    fn vm_ioctl(&self, cmd: u32, arg: usize) -> LxResult<usize> {
        match cmd {
            ioc::CHECK_EXTENSION => Ok(check_extension(arg)),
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
                let full = self.full();
                let mut routes: BTreeMap<u32, Vec<Route>> = BTreeMap::new();
                for e in words.chunks(12) {
                    let (gsi, ty) = (e[0], e[1]);
                    if gsi as usize >= MAX_ROUTES {
                        return Err(LxError::EINVAL);
                    }
                    let route = match ty {
                        // KVM_IRQ_ROUTING_IRQCHIP: irqchip (0 master PIC,
                        // 1 slave, 2 IOAPIC), pin. With a split irqchip
                        // those chips are user space's: nothing to do here.
                        1 if !full => continue,
                        1 => match (e[4], e[5]) {
                            (0, p) if p < 8 => Route::Pic(p as u8),
                            (1, p) if p < 8 => Route::Pic(p as u8 + 8),
                            (2, p) if (p as usize) < super::x86_irqchip::IOAPIC_PINS => {
                                Route::Ioapic(p as u8)
                            }
                            _ => return Err(LxError::EINVAL),
                        },
                        // KVM_IRQ_ROUTING_MSI: address_lo, address_hi, data.
                        2 => Route::Msi(e[4] as u64 | (e[5] as u64) << 32, e[6]),
                        _ => return Err(LxError::EINVAL),
                    };
                    routes.entry(gsi).or_default().push(route);
                }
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
}

/// Let go of a reference a timer callback took, in interrupt context.
///
/// The VM or vCPU can be closed while its timer fires: then the callback's
/// reference is the last one, and its drop would run the object's whole
/// teardown -- cancelling the timer that is calling, freeing the guest's
/// memory and its page tables -- with interrupts off, inside the timer
/// interrupt. The last reference is handed to a task instead, which drops
/// it in task context like any other close.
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
    /// The host timer of the APIC timer.
    timer: Mutex<Option<kernel_hal::deadline::TimerId>>,
    me: Weak<VcpuFd>,
}

impl_kobject!(VcpuFd);

impl Drop for VcpuFd {
    fn drop(&mut self) {
        if let Some(id) = self.timer.get_mut().take() {
            kernel_hal::timer::timer_cancel(id);
        }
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
                    a.nmi = true;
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
        self.vm.guest.tlb().kick_running();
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
        if let Some((gpa, data, len)) = self.finish_pending(st, &guest)? {
            // The write half of a read-modify-write, before going back in.
            self.put_mmio(gpa, data, len, true)?;
            self.fill_common(st)?;
            return Ok(0);
        }
        st.user_window = self.get8(run::REQUEST_INTERRUPT_WINDOW)? != 0;
        st.hw.set_window_request(st.user_window);
        let split = self.vm.lapic_in_kernel();
        loop {
            if self.get8(run::IMMEDIATE_EXIT)? != 0 {
                self.put32(run::EXIT_REASON, run::EXIT_INTR)?;
                return Err(LxError::EINTR);
            }
            if let Err(e) = crate::process::check_signals() {
                self.put32(run::EXIT_REASON, run::EXIT_INTR)?;
                return Err(e);
            }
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
                    continue;
                }
            }
            let exit = st.hw.run(guest.root(), guest.tlb());
            match self.step(st, &guest, exit)? {
                Step::Exit => {
                    self.fill_common(st)?;
                    return Ok(0);
                }
                Step::Again => {}
                Step::Yield => kernel_hal::thread::yield_now().await,
            }
        }
    }

    /// What the previous exit left: the data of an `in`, an MMIO read or
    /// an INS, now that user space has put it in `kvm_run`. A
    /// read-modify-write of MMIO returns the write user space must do next
    /// (address, data, length).
    fn finish_pending(
        &self,
        st: &mut VcpuState,
        guest: &Guest,
    ) -> LxResult<Option<(u64, u64, u8)>> {
        match core::mem::replace(&mut st.pending, Pending::None) {
            Pending::None => {}
            Pending::IoIn(size) => {
                let mut b = [0u8; 4];
                self.run.read(PIO_OFFSET, &mut b[..size as usize])?;
                st.hw.complete_in(u32::from_le_bytes(b));
            }
            p @ (Pending::MmioRead { .. } | Pending::MmioAlu { .. }) => {
                let mut b = [0u8; 8];
                self.run.read(run::U + 8, &mut b)?;
                emulate::finish_mmio_read(&mut st.hw, p, u64::from_le_bytes(b));
            }
            p @ Pending::MmioRmw { gpa, size, .. } => {
                let mut b = [0u8; 8];
                self.run.read(run::U + 8, &mut b)?;
                if let Some(w) = emulate::finish_mmio_read(&mut st.hw, p, u64::from_le_bytes(b)) {
                    if !self.vm.ioevent(false, gpa, size as u32, w) {
                        return Ok(Some((gpa, w, size)));
                    }
                }
            }
            Pending::StringIn { lin, bytes } => {
                let mut data = alloc::vec![0u8; bytes];
                self.run.read(PIO_OFFSET, &mut data)?;
                let s = st.hw.get_sregs();
                if !emulate::write_linear(guest, &s, lin, &data) {
                    warn!("[kvm] vcpu {}: INS to unmapped {:#x}", self.id, lin);
                }
            }
        }
        Ok(None)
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
        let mut a = self.apic.lock();
        if let Some(b) = st.hw.get_msr(MSR_APIC_BASE) {
            a.base = b;
        }
        if a.init {
            a.init = false;
            a.nmi = false;
            let id = a.id();
            a.reset(id);
            a.mp_state = lapic::mp::INIT_RECEIVED;
            st.ext = None;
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
                let iflag = st.hw.get_regs().rflags & (1 << 9) != 0;
                if !(a.nmi || (iflag && (ext || a.deliverable().is_some()))) {
                    return Prep::Wait;
                }
                a.mp_state = lapic::mp::RUNNABLE;
            }
            _ => {}
        }
        if a.nmi && st.hw.inject_nmi() {
            a.nmi = false;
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
        let waiting = st.hw.pending_interrupt().is_none()
            && ((ext_up && a.accepts_pic()) || a.deliverable().is_some());
        // User space's window only when its interrupt could go in then:
        // with one of its own still waiting, or LINT0 shut, the window exit
        // would only bounce off user space and back (KVM's
        // `kvm_cpu_accept_dm_intr`).
        let user = st.user_window && st.ext.is_none() && a.accepts_pic();
        st.hw.set_window_request(user || waiting);
        Prep::Run
    }

    /// The guest touched its local APIC's page.
    fn apic_mmio(&self, st: &mut VcpuState, guest: &Guest, gpa: u64) -> LxResult<Step> {
        let off = (gpa & 0xfff) as usize;
        let data = match emulate::mmio(guest, &mut st.hw, gpa) {
            None => {
                let rip = st.hw.get_regs().rip;
                warn!(
                    "[kvm] vcpu {}: cannot emulate the APIC access at {:#x} (rip {:#x})",
                    self.id, gpa, rip
                );
                return self.emulation_failure(gpa, MMUFlags::READ);
            }
            Some(emulate::Mmio::Read { pending, .. }) => {
                let v = self.apic.lock().read(off & !3, now_ns()) as u64;
                // A read-modify-write goes on to write.
                match emulate::finish_mmio_read(&mut st.hw, pending, v >> ((off & 3) * 8)) {
                    Some(w) => w,
                    None => return Ok(Step::Again),
                }
            }
            Some(emulate::Mmio::Write { data, .. }) => data,
        };
        Ok({
            let effect = {
                let mut a = self.apic.lock();
                let e = a.write(off, data as u32, now_ns());
                if e == Effect::Timer {
                    self.arm_timer(&a);
                }
                e
            };
            match effect {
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
                    // The IOAPIC in user space re-checks its level pins.
                    self.put32(run::EXIT_REASON, run::EXIT_IOAPIC_EOI)?;
                    self.run.write(run::U, &[vector])?;
                    Step::Exit
                }
                _ => Step::Again,
            }
        })
    }

    /// The guest touched the IOAPIC's window (full irqchip).
    fn ioapic_mmio(&self, st: &mut VcpuState, guest: &Guest, gpa: u64) -> LxResult<Step> {
        let base = self.vm.chips.lock().as_ref().map_or(0, |c| c.ioapic.base);
        let off = gpa.wrapping_sub(base);
        let data = match emulate::mmio(guest, &mut st.hw, gpa) {
            None => {
                let rip = st.hw.get_regs().rip;
                warn!(
                    "[kvm] vcpu {}: cannot emulate the IOAPIC access at {:#x} (rip {:#x})",
                    self.id, gpa, rip
                );
                return self.emulation_failure(gpa, MMUFlags::READ);
            }
            Some(emulate::Mmio::Read { pending, .. }) => {
                let v = self
                    .vm
                    .chips
                    .lock()
                    .as_ref()
                    .map_or(0, |c| c.ioapic.read(off & !3)) as u64;
                match emulate::finish_mmio_read(&mut st.hw, pending, v >> ((off & 3) * 8)) {
                    Some(w) => w,
                    None => return Ok(Step::Again),
                }
            }
            Some(emulate::Mmio::Write { data, .. }) => data,
        };
        Ok({
            let sent = self
                .vm
                .chips
                .lock()
                .as_mut()
                .and_then(|c| c.ioapic.write(off & !3, data as u32));
            if let Some((p, m)) = sent {
                self.vm.send(alloc::vec![(Some(p), m)]);
            }
            Step::Again
        })
    }

    fn step(&self, st: &mut VcpuState, guest: &Guest, exit: Exit) -> LxResult<Step> {
        if self.vm.lapic_in_kernel() {
            match exit {
                Exit::Fault { gpa, .. } => {
                    let page = {
                        let a = self.apic.lock();
                        a.hw_enabled().then(|| a.mmio_base())
                    };
                    if page == Some(gpa & !0xfff) {
                        return self.apic_mmio(st, guest, gpa);
                    }
                    if self.vm.full() && self.vm.ioapic_at(gpa) {
                        return self.ioapic_mmio(st, guest, gpa);
                    }
                }
                Exit::Hlt => {
                    self.apic.lock().mp_state = lapic::mp::HALTED;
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
                Err(_) => match emulate::mmio(guest, &mut st.hw, gpa) {
                    None => {
                        let rip = st.hw.get_regs().rip;
                        warn!(
                            "[kvm] vcpu {}: cannot emulate the MMIO access at {:#x} (rip {:#x})",
                            self.id, gpa, rip
                        );
                        return self.emulation_failure(gpa, access);
                    }
                    Some(emulate::Mmio::Write { data, len }) => {
                        if self.vm.ioevent(false, gpa, len as u32, data) {
                            return Ok(Step::Again);
                        }
                        self.put_mmio(gpa, data, len, true)?;
                        Step::Exit
                    }
                    Some(emulate::Mmio::Read { len, pending }) => {
                        st.pending = pending;
                        self.put_mmio(gpa, 0, len, false)?;
                        Step::Exit
                    }
                },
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
            // Wall clock: the wall time when the guest's clock read 0.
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
                let tsc = unsafe { core::arch::x86_64::_rdtsc() };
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
                    a.base = s.apic_base;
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
                    self.apic.lock().nmi = true;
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
                let banks = cap & 0xff;
                if banks == 0 || banks > MCE_BANKS || cap & !(MCE_CAP_SUPPORTED | 0xff) != 0 {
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
                if set {
                    if !st.hw.set_msr(index, e[1]) {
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
