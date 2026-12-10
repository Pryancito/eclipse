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

/// `kvm.eptprobe` (temporary, CI diagnosis of the VT-x stale-EPT failure):
/// for each flush mode, run the guest, then swap its data page four times,
/// each time writing a marker into the frame that was just unmapped, and
/// print what the guest read.
#[cfg(target_arch = "x86_64")]
pub fn ept_probe_at_boot() {
    use core::sync::atomic::Ordering::Relaxed;
    use kernel_hal::virt as v;
    warn!("[kvm] eptprobe: ept_cap={:#x}", v::probe_ept_cap());
    for mode in 0..7u8 {
        v::PROBE_MODE.store(mode, Relaxed);
        if let Err(e) = ept_probe_mode(mode) {
            warn!("[kvm] eptprobe mode={} error {:?}", mode, e);
        }
    }
    v::PROBE_MODE.store(0, Relaxed);
}

#[cfg(target_arch = "x86_64")]
fn ept_probe_mode(mode: u8) -> Result<(), SelftestError> {
    use core::sync::atomic::Ordering::Relaxed;
    use kernel_hal::virt as v;
    let stats = || {
        (
            v::PROBE_ENTRIES.swap(0, Relaxed),
            v::PROBE_FLUSHES.swap(0, Relaxed),
            v::PROBE_INVEPTS.swap(0, Relaxed),
            v::PROBE_INVEPT_FAILS.swap(0, Relaxed),
        )
    };
    let t = v::TEST_GUEST;
    let guest = Guest::new()?;
    let vmar = guest.vmar();
    let rwx = MMUFlags::READ | MMUFlags::WRITE | MMUFlags::EXECUTE;
    let span = t.data_gpa + PAGE_SIZE;
    let ram = VmObject::new_paged(span / PAGE_SIZE);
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
    stats();
    let run = |n: &mut usize| {
        let mut log = alloc::string::String::new();
        let r = kernel_hal::virt::run_test_guest(guest.root(), guest.tlb(), &mut |gpa, access| {
            *n += 1;
            log += &alloc::format!(" {:#x}/{:?}", gpa, access);
            guest.handle_fault(gpa, access).is_ok()
        })
        .map_err(SelftestError::Run);
        if !log.is_empty() {
            warn!("[kvm] eptprobe mode={} faults:{}", mode, log);
        }
        r
    };
    let mut faults = 0;
    let first = run(&mut faults)?;
    let (e, f, i, x) = stats();
    warn!(
        "[kvm] eptprobe mode={} first read={:#x} faults={} entries={} flushes={} invept={} invept_fail={} gen={}",
        mode, first, faults, e, f, i, x, guest.tlb().generation()
    );
    // (vmo, offset in it of the data page)
    let mut old: (Arc<VmObject>, usize) = (ram.clone(), t.data_gpa);
    let mut keep = alloc::vec::Vec::new();
    for cycle in 0..4u32 {
        if mode == 5 {
            // Read the data page through a linear address this guest never
            // used: PDE n+1 maps 4 MiB more onto guest-physical 0, so a
            // stale TLB entry for linear 0x3000 cannot answer.
            let pde = (cycle as usize + 1) * 4;
            ram.write(0x2000 + pde, &[0x83, 0, 0, 0])?;
            let lin = ((cycle + 1) << 22) | 0x3000;
            let mut code = [0xa1u8, 0, 0, 0, 0, 0xf4];
            code[1..5].copy_from_slice(&lin.to_le_bytes());
            ram.write(t.code_gpa, &code)?;
        }
        let want = 0x5eed_0010 + cycle;
        let marker = 0xdead_0000 + cycle;
        let gen0 = guest.tlb().generation();
        vmar.unmap(t.data_gpa, PAGE_SIZE)?;
        let gen1 = guest.tlb().generation();
        old.0.write(old.1, &marker.to_le_bytes())?;
        let next = VmObject::new_paged(1);
        lazy(
            t.data_gpa,
            next.clone(),
            PAGE_SIZE,
            MMUFlags::READ | MMUFlags::WRITE,
        )?;
        next.write(0, &want.to_le_bytes())?;
        let mut refaults = 0;
        let got = run(&mut refaults)?;
        let (e, f, i, x) = stats();
        let verdict = if got as u32 == want {
            "ok"
        } else if got as u32 == marker {
            "STALE(old frame)"
        } else {
            "WRONG"
        };
        warn!(
            "[kvm] eptprobe mode={} cycle={} read={:#x} want={:#x} {} refaults={} entries={} flushes={} invept={} invept_fail={} gen {}->{} vpid={}",
            mode, cycle, got, want, verdict, refaults, e, f, i, x, gen0, gen1,
            v::PROBE_VPID_ON.load(Relaxed)
        );
        keep.push(old.0.clone());
        old = (next, 0);
    }
    drop(keep);
    Ok(())
}
