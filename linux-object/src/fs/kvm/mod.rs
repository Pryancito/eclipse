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

use super::*;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use kernel_hal::user::{UserInPtr, UserOutPtr};
use kernel_hal::vcpu::{CpuidEntry, Exit, Regs, Sregs, Vcpu};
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
fn check_extension(cap: usize) -> usize {
    match cap {
        3 => 1,                   // USER_MEMORY
        9 => MAX_VCPUS,           // NR_VCPUS
        10 => MAX_SLOTS as usize, // NR_MEMSLOTS
        19 => 1,                  // SET_TSS_ADDR
        29 => 1,                  // EXT_CPUID
        41 => 1,                  // VCPU_EVENTS
        55 => 1,                  // XSAVE
        56 => 1,                  // XCRS
        66 => MAX_VCPUS,          // MAX_VCPUS
        _ => 0,
    }
}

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
            _ => {}
        }
    }
    // Leaf 0xd sub-leaves that describe nothing are dropped.
    out.retain(|e| !(e.function == 0xd && e.index >= 2 && e.eax == 0));
    out
}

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

/// `KVM_MEM_READONLY`.
const MEM_READONLY: u32 = 1 << 1;

/// A VM's descriptor.
pub struct VmFd {
    base: KObjectBase,
    flags: Mutex<OpenFlags>,
    guest: Arc<Guest>,
    slots: Mutex<BTreeMap<u32, Slot>>,
    vcpus: Mutex<Vec<u32>>,
}

impl_kobject!(VmFd);

impl VmFd {
    /// `KVM_CREATE_VM` with machine type 0.
    pub fn new() -> LxResult<Arc<Self>> {
        let guest = Guest::new().map_err(|e| match e {
            ZxError::NOT_SUPPORTED => LxError::ENODEV,
            _ => LxError::ENOMEM,
        })?;
        Ok(Arc::new(VmFd {
            base: KObjectBase::new(),
            flags: Mutex::new(OpenFlags::RDWR | OpenFlags::CLOEXEC),
            guest,
            slots: Mutex::new(BTreeMap::new()),
            vcpus: Mutex::new(Vec::new()),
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
        let run = VmObject::new_paged(VCPU_MMAP_SIZE / PAGE_SIZE);
        ids.push(id as u32);
        Ok(Arc::new(VcpuFd {
            base: KObjectBase::new(),
            flags: Mutex::new(OpenFlags::RDWR | OpenFlags::CLOEXEC),
            vm: self.clone(),
            id: id as u32,
            state: Mutex::new(Some(VcpuState {
                hw,
                pending: Pending::None,
            })),
            run,
        }))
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
            || r.flags & !MEM_READONLY != 0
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

    /// The VM ioctls that need no fd table.
    fn vm_ioctl(&self, cmd: u32, arg: usize) -> LxResult<usize> {
        match cmd {
            ioc::CHECK_EXTENSION => Ok(check_extension(arg)),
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
}

impl_kobject!(VcpuFd);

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

impl VcpuFd {
    pub fn id(&self) -> u32 {
        self.id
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
        self.finish_pending(st, &guest)?;
        st.hw
            .set_window_request(self.get8(run::REQUEST_INTERRUPT_WINDOW)? != 0);
        loop {
            if self.get8(run::IMMEDIATE_EXIT)? != 0 {
                self.put32(run::EXIT_REASON, run::EXIT_INTR)?;
                return Err(LxError::EINTR);
            }
            if let Err(e) = crate::process::check_signals() {
                self.put32(run::EXIT_REASON, run::EXIT_INTR)?;
                return Err(e);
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
    /// an INS, now that user space has put it in `kvm_run`.
    fn finish_pending(&self, st: &mut VcpuState, guest: &Guest) -> LxResult {
        match core::mem::replace(&mut st.pending, Pending::None) {
            Pending::None => {}
            Pending::IoIn(size) => {
                let mut b = [0u8; 4];
                self.run.read(PIO_OFFSET, &mut b[..size as usize])?;
                st.hw.complete_in(u32::from_le_bytes(b));
            }
            p @ Pending::MmioRead { .. } => {
                let mut b = [0u8; 8];
                self.run.read(run::U + 8, &mut b)?;
                emulate::finish_mmio_read(&mut st.hw, p, u64::from_le_bytes(b));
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

    fn step(&self, st: &mut VcpuState, guest: &Guest, exit: Exit) -> LxResult<Step> {
        Ok(match exit {
            Exit::Fault { gpa, access } => match guest.handle_fault(gpa as usize, access) {
                Ok(()) => Step::Again,
                // Nothing mapped there (MMIO), or a write to a read-only
                // slot: emulate the access for user space.
                Err(_) => match emulate::mmio(guest, &mut st.hw) {
                    None => {
                        let rip = st.hw.get_regs().rip;
                        warn!(
                            "[kvm] vcpu {}: cannot emulate the MMIO access at {:#x} (rip {:#x})",
                            self.id, gpa, rip
                        );
                        return self.emulation_failure(gpa, access);
                    }
                    Some(emulate::Mmio::Write { data, len }) => {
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
            Exit::Shutdown => {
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
        self.run.write(
            run::READY_FOR_INTERRUPT_INJECTION,
            &[st.hw.ready_for_interrupt() as u8],
        )?;
        self.put64(run::CR8, sregs.cr8)?;
        self.put64(run::APIC_BASE, sregs.apic_base)?;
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
                let s = self.with(|st| Ok(st.hw.get_sregs()))?;
                UserOutPtr::<Sregs>::from(arg).write(s)?;
                Ok(0)
            }
            ioc::SET_SREGS => {
                let s: Sregs = UserInPtr::<Sregs>::from(arg).read()?;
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
                self.with(|st| {
                    if st.hw.queue_interrupt(irq as u8) {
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
                UserOutPtr::<u32>::from(arg).write(0)?;
                Ok(0)
            }
            ioc::SET_MP_STATE => {
                let _: u32 = UserInPtr::<u32>::from(arg).read()?;
                Ok(0)
            }
            ioc::GET_MSRS => self.msrs(arg, false),
            ioc::SET_MSRS => self.msrs(arg, true),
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
