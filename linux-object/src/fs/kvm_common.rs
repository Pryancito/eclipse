//! What `/dev/kvm` does the same way on every architecture: memory slots
//! (`KVM_SET_USER_MEMORY_REGION`), `KVM_IOEVENTFD` and the dirty log.
//!
//! A memory slot maps the VMOs behind the caller's address range into the
//! guest's VMAR, lazily: guest RAM and the process's mapping of it are the
//! same pages, as with Linux's KVM. What the process maps at that address
//! later does not follow (Linux would follow it through the MMU notifier);
//! QEMU does not remap guest RAM behind a slot.

use super::*;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use kernel_hal::user::{UserInPtr, UserOutPtr};
use kernel_hal::MMUFlags;
use lock::Mutex;
use zircon_object::hypervisor::Guest;
use zircon_object::vm::PAGE_SIZE;

/// The most memory slots (`KVM_CAP_NR_MEMSLOTS`).
pub const MAX_SLOTS: u32 = 509;

/// One memory slot: guest-physical start and size.
#[derive(Debug, Clone, Copy)]
pub struct Slot {
    pub gpa: usize,
    pub size: usize,
}

/// `struct kvm_userspace_memory_region`.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct MemoryRegion {
    slot: u32,
    flags: u32,
    guest_phys_addr: u64,
    memory_size: u64,
    userspace_addr: u64,
}

/// `KVM_MEM_LOG_DIRTY_PAGES`: accepted, and every page of the slot is
/// reported dirty (no write tracking yet): right for QEMU's display, which
/// then redraws all of it, and for anything else only slower.
pub const MEM_LOG_DIRTY_PAGES: u32 = 1 << 0;
/// `KVM_MEM_READONLY`.
pub const MEM_READONLY: u32 = 1 << 1;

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
pub struct IoEvent {
    pio: bool,
    addr: u64,
    /// 0: any length.
    len: u32,
    datamatch: Option<u64>,
    efd: Arc<crate::fs::eventfd::EventFd>,
}

impl IoEvent {
    pub fn matches(&self, pio: bool, addr: u64, len: u32, value: u64) -> bool {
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

/// `KVM_SET_USER_MEMORY_REGION`: map `[userspace_addr, +memory_size)`
/// of the calling process at `guest_phys_addr`; size 0 deletes the slot.
pub fn set_memory_region(
    guest: &Guest,
    slots: &Mutex<BTreeMap<u32, Slot>>,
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
    let end = gpa.checked_add(size).ok_or(LxError::EINVAL)?;
    let gvmar = guest.vmar();
    let mut slots = slots.lock();
    // Refused before the old slot goes, which a failed call keeps.
    if size != 0
        && slots
            .iter()
            .any(|(&n, s)| n != r.slot && gpa < s.gpa + s.size && s.gpa < end)
    {
        return Err(LxError::EEXIST);
    }
    if let Some(old) = slots.remove(&r.slot) {
        gvmar.unmap(old.gpa, old.size)?;
    }
    if size == 0 {
        return Ok(0);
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
        let (vmo, off, left, ceiling) = vmar
            .find_mapping(at)
            .and_then(|m| m.vmo_span(at))
            .ok_or(LxError::EFAULT)?;
        let len = left.min(size - done);
        // Never more writable than the process's own mapping may ever be: a
        // slot over a read-only `MAP_SHARED` file, a write-sealed memfd or a
        // `SHM_RDONLY` segment would otherwise let the guest write the page
        // cache, the sealed memory or the segment. KVM asks the same of the
        // VMA (`hva_to_pfn` maps such a page read-only). The guest still
        // executes from it: KVM does not ask the host mapping about that.
        let piece = if ceiling.contains(MMUFlags::WRITE) {
            perms
        } else {
            perms - MMUFlags::WRITE
        };
        if let Err(e) = gvmar.map_ext(
            Some(gpa + done),
            vmo,
            off,
            len,
            MMUFlags::RXW,
            piece,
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
    ioevents: &Mutex<Vec<IoEvent>>,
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
    let mut list = ioevents.lock();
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
pub fn ioevent(ioevents: &Mutex<Vec<IoEvent>>, pio: bool, addr: u64, len: u32, value: u64) -> bool {
    let list = ioevents.lock();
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
pub fn dirty_log(slots: &Mutex<BTreeMap<u32, Slot>>, arg: usize) -> LxResult<usize> {
    let a: [u64; 2] = UserInPtr::<[u64; 2]>::from(arg).read()?;
    let slot = a[0] as u32;
    let size = slots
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
