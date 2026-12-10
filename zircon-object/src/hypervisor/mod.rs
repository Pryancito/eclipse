//! Virtual machines: phase 2 of `/dev/kvm` ("Plan: KVM en Eclipse OS").
//!
//! A [`Guest`] is a guest's physical address space and nothing else yet: a
//! VMAR whose page table is a second-stage table
//! ([`kernel_hal::stage2::GuestPageTable`]), into which the VMOs that back
//! the guest's RAM are mapped -- the same VMOs QEMU maps into its own address
//! space, which is what `KVM_SET_USER_MEMORY_REGION` will do in phase 3. So a
//! guest's memory is ordinary process memory:
//!
//! - its pages are committed on demand, when the guest first touches them
//!   (a second-stage fault, [`Guest::handle_fault`]), and charged to the VMO
//!   like any other page;
//! - whatever takes a page away from a VMO -- `munmap` of the guest's range,
//!   copy-on-write, decommit, the OOM killer tearing QEMU down -- unmaps it
//!   from every mapping of the VMO, the guest's included, through the VMAR
//!   code every process already uses; and the table invalidates the guest's
//!   TLB on every CPU before the frame can go (`kernel_hal::stage2`).
//!
//! The vCPU objects come with the `/dev/kvm` API (phase 3). Until then the
//! memory is exercised by [`selftest`] (`kvm.selftest` on the command line),
//! with a test guest each architecture provides.

mod guest;

pub use guest::Guest;

use crate::vm::{VmObject, PAGE_SIZE};
use crate::ZxError;
use alloc::sync::Arc;
use kernel_hal::stage2::GuestRunError;
use kernel_hal::MMUFlags;

/// What [`selftest`] saw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelftestReport {
    /// Second-stage faults in the first run, all served from the VMO.
    pub faults: usize,
    /// Faults in the second run, after the data page was swapped: at least
    /// one, or the unmap did not reach the second-stage table.
    pub refaults: usize,
}

/// Why [`selftest`] failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelftestError {
    /// A kernel object call failed.
    Object(ZxError),
    /// The guest did not run to its end.
    Run(GuestRunError),
    /// It ran, and read the wrong word (expected, read).
    WrongValue(u64, u64),
    /// The swapped data page came back without a fault: the old translation
    /// was still in the second-stage table.
    NoRefault(usize),
    /// After the swap the guest still read the old page's word, without a
    /// fault: something below this kernel kept the old translation although
    /// the table no longer has it and the guest's TLB was flushed. Seen only
    /// under nested KVM whose own host is Hyper-V with enlightened VMCS
    /// (CI's Intel runners), where every flush the VMX spec offers
    /// (INVEPT single and all-context, VPID + INVVPID) leaves it stale;
    /// bare-metal VT-x and every other nested host fault as they must.
    StaleAfterUnmap,
}

impl From<ZxError> for SelftestError {
    fn from(e: ZxError) -> Self {
        Self::Object(e)
    }
}

const FIRST: u32 = 0x5eed_0001;
const SECOND: u32 = 0x5eed_0002;

/// Run the architecture's test guest on memory from VMOs, twice:
///
/// 1. A VMO is mapped lazily as the guest's first pages, so nothing is in
///    the second-stage table, and the code and a data word are written into
///    the VMO. The guest must fault its way
///    in (fetch, data, and on x86 its page directory) and read [`FIRST`].
/// 2. The data page is unmapped from the guest and another VMO holding
///    [`SECOND`] is mapped in its place. The guest must fault again and read
///    [`SECOND`]: had the unmap not reached the table or the guest's TLB, it
///    would read [`FIRST`] from the old frame.
pub fn selftest() -> Result<SelftestReport, SelftestError> {
    let t = kernel_hal::virt::TEST_GUEST;
    let guest = Guest::new()?;
    let vmar = guest.vmar();
    let rwx = MMUFlags::READ | MMUFlags::WRITE | MMUFlags::EXECUTE;
    let span = t.data_gpa + PAGE_SIZE;
    let ram = VmObject::new_paged(span / PAGE_SIZE);
    // `map_at` maps eagerly; a guest's memory, like a process's, is mapped
    // on demand.
    let lazy = |gpa: usize, vmo: Arc<VmObject>, len: usize, flags: MMUFlags| {
        vmar.map_ext(
            Some(gpa),
            vmo,
            0,
            len,
            MMUFlags::RXW,
            flags,
            false,
            false,
            false,
        )
    };
    lazy(0, ram.clone(), span, rwx)?;
    ram.write(t.code_gpa, t.code)?;
    if let Some((gpa, bytes)) = t.aux {
        ram.write(gpa, bytes)?;
    }
    ram.write(t.data_gpa, &FIRST.to_le_bytes())?;

    let mut faults = 0;
    let first = kernel_hal::virt::run_test_guest(guest.root(), guest.tlb(), &mut |gpa, access| {
        faults += 1;
        guest.handle_fault(gpa, access).is_ok()
    })
    .map_err(SelftestError::Run)?;
    if first as u32 != FIRST {
        return Err(SelftestError::WrongValue(FIRST as u64, first));
    }

    // This run must fault to show that the old translation is gone.
    let other = VmObject::new_paged(1);
    vmar.unmap(t.data_gpa, PAGE_SIZE)?;
    lazy(
        t.data_gpa,
        other.clone(),
        PAGE_SIZE,
        MMUFlags::READ | MMUFlags::WRITE,
    )?;
    other.write(0, &SECOND.to_le_bytes())?;
    let mut refaults = 0;
    let second = kernel_hal::virt::run_test_guest(guest.root(), guest.tlb(), &mut |gpa, access| {
        refaults += 1;
        guest.handle_fault(gpa, access).is_ok()
    })
    .map_err(SelftestError::Run)?;
    if second as u32 == FIRST && refaults == 0 {
        return Err(SelftestError::StaleAfterUnmap);
    }
    if second as u32 != SECOND {
        return Err(SelftestError::WrongValue(SECOND as u64, second));
    }
    if refaults == 0 {
        return Err(SelftestError::NoRefault(faults));
    }
    drop(ram);
    Ok(SelftestReport { faults, refaults })
}

/// `kvm.selftest`: run [`selftest`] and print the outcome. Called by the boot
/// once the architecture's own self-test has run.
pub fn selftest_at_boot() {
    match selftest() {
        Ok(r) => warn!(
            "[kvm] memory selftest: guest memory from VMOs, {} faults, {} after unmap: PASS",
            r.faults, r.refaults
        ),
        Err(SelftestError::Run(GuestRunError::Unsupported))
        | Err(SelftestError::Object(ZxError::NOT_SUPPORTED)) => {}
        Err(e) => warn!("[kvm] memory selftest: FAIL {:?}", e),
    }
}
