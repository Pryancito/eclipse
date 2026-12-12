//! Second-stage (guest-physical) page tables and the guest TLB they need.
//!
//! A [`Stage2Table`] is an ordinary [`PageTableImpl`] in one of the
//! [`stage2`](crate::utils::pte::stage2) entry formats, so a VMAR can own it
//! exactly as it owns a process's table: a guest's physical memory is a VMAR
//! whose mappings are the VMOs QEMU also maps, and its faults, `munmap`,
//! copy-on-write and decommits all go through the same code as a process's.
//!
//! What differs is the TLB. The host's flushes do not reach what a CPU cached
//! while running a guest (tagged by VPID/ASID/VMID, or EPTP), so every change
//! that can take a page away (unmap, a narrower permission, a new frame)
//! goes through [`GuestTlb::invalidate`] before the frame may be reused:
//!
//! - A generation number counts the changes. A CPU about to enter the guest
//!   compares it with the generation it last flushed for this table and
//!   flushes the guest's TLB (INVEPT, a VMCB flush, HFENCE.GVMA,
//!   TLBI VMALLS12E1) when they differ. A table is new to every CPU, so the
//!   first entry anywhere flushes.
//! - A CPU in guest mode cannot look at the generation, so `invalidate` sends
//!   it an IPI ([`IpiReason::GuestKick`]): the interrupt makes it leave the
//!   guest, and `invalidate` waits until it has, or has entered again with
//!   the new generation. Only then is the frame free to go.
//!
//! This is Linux's `kvm_flush_remote_tlbs` with `KVM_REQ_TLB_FLUSH` handled on
//! entry, with a generation instead of a request bit so that a CPU never
//! flushes twice for one change.

use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use crate::common::ipi::IpiReason;
use crate::common::vm::{GenericPageTable, Page, PageSize, PagingResult};
use crate::mem::PhysFrame;
use crate::utils::page_table::{GenericPTE, PageTableImpl, PageTableLevel};
use crate::{MMUFlags, PhysAddr, VirtAddr};

/// The masks below are `u64`: CPUs 64 and up cannot run a guest.
pub const MAX_GUEST_CPUS: usize = 64;

/// The root of the second-stage table each CPU entered a guest with last.
static LAST_ROOT: [AtomicUsize; MAX_GUEST_CPUS] = [const { AtomicUsize::new(0) }; MAX_GUEST_CPUS];

/// The vCPU (its [`vcpu_tag`]) each CPU ran last; 0: none, or forgotten.
static LAST_VCPU: [AtomicU64; MAX_GUEST_CPUS] = [const { AtomicU64::new(0) }; MAX_GUEST_CPUS];

/// The vCPU each CPU entered a guest with last (its [`vcpu_tag`], whatever
/// `flush_on_switch` said), for [`GuestTlb::kick_vcpu`]; 0: none yet.
static ON_CPU: [AtomicU64; MAX_GUEST_CPUS] = [const { AtomicU64::new(0) }; MAX_GUEST_CPUS];

/// A tag no other vCPU ever had, for [`GuestTlb::enter`]. 0 is never given.
pub fn vcpu_tag() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// The guest TLB state of one second-stage table, shared by every vCPU of the
/// guest.
pub struct GuestTlb {
    /// Bumped by every [`invalidate`](Self::invalidate).
    gen: AtomicU64,
    /// CPUs between [`enter`](Self::enter) and [`exit`](Self::exit).
    running: AtomicU64,
    /// The generation each CPU last flushed this table for; `u64::MAX`: never.
    flushed: [AtomicU64; MAX_GUEST_CPUS],
}

impl Default for GuestTlb {
    fn default() -> Self {
        Self::new()
    }
}

impl GuestTlb {
    pub const fn new() -> Self {
        Self {
            gen: AtomicU64::new(0),
            running: AtomicU64::new(0),
            flushed: [const { AtomicU64::new(u64::MAX) }; MAX_GUEST_CPUS],
        }
    }

    /// CPU `cpu` is about to enter the guest of the table whose root is
    /// `root`, with interrupts off: returns whether it must flush the guest's
    /// TLB first. The caller calls [`exit`](Self::exit) as soon as the guest
    /// has left, before it takes any interrupt.
    ///
    /// A CPU that last ran another table flushes too: every guest uses the
    /// same tag for now (ASID / VMID 1), so what the CPU cached for the other
    /// guest would read as this one's. (Intel tags by EPTP and would not need
    /// it; one flush per switch is the price of keeping one rule.)
    ///
    /// So does a CPU that last ran another vCPU (`vcpu`, a [`vcpu_tag`]) of
    /// the same guest, as Linux's `kvm_arch_vcpu_load` does with
    /// `last_vcpu_ran`: the vCPUs of a guest share the tag too, and what one
    /// cached here (its stage-1 translations, which it may since have
    /// invalidated with a local TLBI on another CPU) would be the next one's.
    /// Measured: a 2-vCPU Linux arm64 guest on 2 host CPUs hung in
    /// `clear_page` on vCPU 1 within its first seconds; on 1 host CPU, or
    /// with this flush, it boots. `flush_on_switch` false leaves that flush
    /// to the caller (VT-x without VPIDs flushes on every trip; RISC-V
    /// flushes only the VS stage), and `vcpu` then only names who runs here
    /// for [`kick_vcpu`](Self::kick_vcpu).
    pub fn enter(&self, cpu: usize, root: PhysAddr, vcpu: u64, flush_on_switch: bool) -> bool {
        assert!(cpu < MAX_GUEST_CPUS);
        // Before `running` is set (SeqCst below): a `kick_vcpu` that sees
        // this CPU running sees who runs on it.
        ON_CPU[cpu].store(vcpu, Ordering::SeqCst);
        let last = if flush_on_switch { vcpu } else { 0 };
        let switched = (LAST_ROOT[cpu].swap(root, Ordering::Relaxed) != root)
            | (LAST_VCPU[cpu].swap(last, Ordering::Relaxed) != last);
        // Published before the generation is read, and `invalidate` bumps the
        // generation before it reads `running`: one of the two always sees
        // the other (both sides SeqCst).
        self.running.fetch_or(1 << cpu, Ordering::SeqCst);
        let gen = self.gen.load(Ordering::SeqCst);
        (self.flushed[cpu].swap(gen, Ordering::SeqCst) != gen) | switched
    }

    /// CPU `cpu` has left the guest.
    pub fn exit(&self, cpu: usize) {
        self.running.fetch_and(!(1 << cpu), Ordering::SeqCst);
    }

    /// CPU `cpu` called [`enter`](Self::enter) and then did NOT go into the
    /// guest (a kick or a reschedule came first): leave, and forget that it
    /// flushed. `enter` records the flush as done when it says one is due,
    /// so an entry given up there must not keep that record, or the next
    /// entry is told no flush is due and the guest runs on translations
    /// that an `invalidate` in between took away (frames already free).
    pub fn abort(&self, cpu: usize) {
        self.flushed[cpu].store(u64::MAX, Ordering::SeqCst);
        LAST_ROOT[cpu].store(0, Ordering::Relaxed);
        LAST_VCPU[cpu].store(0, Ordering::Relaxed);
        self.exit(cpu);
    }

    /// Make every CPU drop what it cached of this table before its next guest
    /// instruction, and return once no CPU can still use an old entry.
    pub fn invalidate(&self) {
        self.invalidate_with(|cpu| {
            let _ = crate::interrupt::send_ipi(cpu, IpiReason::GuestKick.into());
        });
    }

    /// Make every CPU that is in this guest now leave it (an IPI each): how
    /// a vCPU that was given an interrupt is made to look at it.
    pub fn kick_running(&self) {
        let mut bits = self.running.load(Ordering::SeqCst);
        while bits != 0 {
            let cpu = bits.trailing_zeros() as usize;
            bits &= bits - 1;
            let _ = crate::interrupt::send_ipi(cpu, IpiReason::GuestKick.into());
        }
    }

    /// Make vCPU `vcpu` (a [`vcpu_tag`]) leave this guest if it is in it now:
    /// one IPI, to the CPU it runs on, instead of one to every CPU in the
    /// guest ([`kick_running`](Self::kick_running)), as Linux's
    /// `kvm_vcpu_kick` does. The caller sets the vCPU's kick flag first
    /// (SeqCst) and the vCPU reads it after [`enter`](Self::enter): either
    /// this sees the CPU running with `vcpu` on it, or the vCPU sees the flag.
    pub fn kick_vcpu(&self, vcpu: u64) {
        self.kick_vcpu_with(vcpu, |cpu| {
            let _ = crate::interrupt::send_ipi(cpu, IpiReason::GuestKick.into());
        });
    }

    /// [`kick_vcpu`](Self::kick_vcpu) with the IPI supplied, for the tests.
    pub(crate) fn kick_vcpu_with(&self, vcpu: u64, mut kick: impl FnMut(usize)) {
        let mut bits = self.running.load(Ordering::SeqCst);
        while bits != 0 {
            let cpu = bits.trailing_zeros() as usize;
            bits &= bits - 1;
            if ON_CPU[cpu].load(Ordering::SeqCst) == vcpu {
                kick(cpu);
            }
        }
    }

    /// [`invalidate`](Self::invalidate) with the IPI supplied, for the tests.
    pub(crate) fn invalidate_with(&self, mut kick: impl FnMut(usize)) {
        let gen = self.gen.fetch_add(1, Ordering::SeqCst) + 1;
        let mut waiting = self.running.load(Ordering::SeqCst);
        let mut bits = waiting;
        while bits != 0 {
            let cpu = bits.trailing_zeros() as usize;
            bits &= bits - 1;
            kick(cpu);
        }
        while waiting != 0 {
            let running = self.running.load(Ordering::SeqCst);
            let mut bits = waiting;
            while bits != 0 {
                let cpu = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                let left = running & (1 << cpu) == 0;
                // Entered again since: it saw this generation (or a later one)
                // and flushed before running a guest instruction.
                let fresh = self.flushed[cpu].load(Ordering::SeqCst).wrapping_sub(gen) < 1 << 63;
                if left || fresh {
                    waiting &= !(1 << cpu);
                }
            }
            core::hint::spin_loop();
        }
    }

    /// The current generation, for a test.
    pub fn generation(&self) -> u64 {
        self.gen.load(Ordering::SeqCst)
    }
}

/// A second-stage page table: a [`PageTableImpl`] whose changes invalidate
/// the guest's TLB instead of the host's.
pub(crate) struct Stage2Table<L: PageTableLevel, P: GenericPTE> {
    inner: PageTableImpl<L, P>,
    tlb: Arc<GuestTlb>,
    /// Some change since the last invalidation was made without one.
    pending: bool,
    /// The root's frames when the format wants a root of more than one
    /// (RISC-V's x4 modes: 16 KiB). Dropped after `inner`.
    _root: Vec<PhysFrame>,
}

impl<L: PageTableLevel, P: GenericPTE> Stage2Table<L, P> {
    /// A table with a one-frame root.
    pub(crate) fn try_new() -> Option<Self> {
        Self::try_new_root(1, 0)
    }

    /// A table whose root is `frames` contiguous zeroed frames aligned to
    /// `2^align_log2` frames.
    pub(crate) fn try_new_root(frames: usize, align_log2: usize) -> Option<Self> {
        let root = PhysFrame::new_contiguous(frames, align_log2);
        if root.len() != frames {
            return None;
        }
        let mut root = root;
        for f in &mut root {
            f.zero();
        }
        // SAFETY: `root[0]` is a zeroed frame that `_root` keeps alive for
        // as long as `inner`, and nothing else points at it.
        let inner = unsafe { PageTableImpl::from_root(root[0].paddr()) };
        Some(Self {
            inner,
            tlb: Arc::new(GuestTlb::new()),
            pending: false,
            _root: root,
        })
    }

    /// The guest TLB of this table, for the vCPUs that run on it.
    pub(crate) fn tlb(&self) -> Arc<GuestTlb> {
        self.tlb.clone()
    }

    fn invalidate(&mut self) {
        self.pending = false;
        self.tlb.invalidate();
    }
}

impl<L: PageTableLevel, P: GenericPTE> GenericPageTable for Stage2Table<L, P> {
    fn table_phys(&self) -> PhysAddr {
        self.inner.table_phys()
    }

    // An entry that was not present cannot be cached, so filling one needs
    // no invalidation.
    fn map(&mut self, page: Page, paddr: PhysAddr, flags: MMUFlags) -> PagingResult {
        self.inner.map(page, paddr, flags)
    }

    fn map_pages(&mut self, pages: &[(VirtAddr, PhysAddr, MMUFlags)]) -> PagingResult {
        self.inner.map_pages(pages)
    }

    fn unmap(&mut self, vaddr: VirtAddr) -> PagingResult<(PhysAddr, PageSize)> {
        let r = self.inner.unmap_no_shootdown(vaddr)?;
        self.invalidate();
        Ok(r)
    }

    fn update(
        &mut self,
        vaddr: VirtAddr,
        paddr: Option<PhysAddr>,
        flags: Option<MMUFlags>,
    ) -> PagingResult<PageSize> {
        let r = self.inner.update_no_shootdown(vaddr, paddr, flags)?;
        self.invalidate();
        Ok(r)
    }

    fn query(&self, vaddr: VirtAddr) -> PagingResult<(PhysAddr, MMUFlags, PageSize)> {
        self.inner.query(vaddr)
    }

    fn unmap_no_shootdown(&mut self, vaddr: VirtAddr) -> PagingResult<(PhysAddr, PageSize)> {
        let r = self.inner.unmap_no_shootdown(vaddr)?;
        self.pending = true;
        Ok(r)
    }

    fn update_no_shootdown(
        &mut self,
        vaddr: VirtAddr,
        paddr: Option<PhysAddr>,
        flags: Option<MMUFlags>,
    ) -> PagingResult<PageSize> {
        let r = self.inner.update_no_shootdown(vaddr, paddr, flags)?;
        self.pending = true;
        Ok(r)
    }

    fn unmapped_span(&self, vaddr: VirtAddr) -> usize {
        self.inner.unmapped_span(vaddr)
    }

    fn remote_flush_all(&self) {
        // `&self`: the pending mark cannot be cleared here, so this always
        // invalidates. A guest VMAR is never forked, so there is no gather
        // window (`set_gather` keeps the default) and no flush to save.
        self.tlb.invalidate();
    }

    fn table_bytes(&self) -> usize {
        self.inner.table_bytes()
    }

    fn resident_bytes(&self) -> usize {
        self.inner.resident_bytes()
    }

    fn resident_peak_bytes(&self) -> usize {
        self.inner.resident_peak_bytes()
    }

    fn restart_resident_peak(&mut self) {
        self.inner.restart_resident_peak()
    }

    fn take_user_tables(&mut self) -> Vec<PhysFrame> {
        // The caller flushes with `remote_flush_all` before dropping them.
        self.pending = true;
        self.inner.take_user_tables()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::Cell;

    // `LAST_ROOT` is global and the tests run in parallel: each test uses
    // CPUs no other test uses, and one root.
    const ROOT: PhysAddr = 0x1000;

    #[test]
    fn first_entry_on_each_cpu_flushes_once() {
        let t = GuestTlb::new();
        assert!(t.enter(10, ROOT, 1, true));
        t.exit(10);
        assert!(!t.enter(10, ROOT, 1, true));
        t.exit(10);
        assert!(
            t.enter(15, ROOT, 1, true),
            "a CPU that never ran this table flushes"
        );
        t.exit(15);
    }

    #[test]
    fn invalidate_makes_every_cpu_flush_again() {
        let t = GuestTlb::new();
        for cpu in [20, 23] {
            t.enter(cpu, ROOT, 1, true);
            t.exit(cpu);
        }
        t.invalidate_with(|_| panic!("no CPU is in the guest"));
        assert!(t.enter(20, ROOT, 1, true));
        t.exit(20);
        assert!(t.enter(23, ROOT, 1, true));
        t.exit(23);
        assert!(!t.enter(23, ROOT, 1, true));
        t.exit(23);
    }

    #[test]
    fn invalidate_kicks_a_running_cpu_and_waits_for_it() {
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;
        let t = Arc::new(GuestTlb::new());
        t.enter(32, ROOT, 1, true);
        let kicked = Cell::new(0u64);
        let left = Arc::new(AtomicBool::new(false));
        // The "IPI" makes the CPU leave the guest a while later, on its own
        // thread, as the hardware does: the wait has to see it go.
        let cpu32 = {
            let (t, left) = (t.clone(), left.clone());
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(50));
                left.store(true, Ordering::SeqCst);
                t.exit(32);
            })
        };
        t.invalidate_with(|cpu| kicked.set(kicked.get() | 1 << cpu));
        assert!(
            left.load(Ordering::SeqCst),
            "invalidate returned while the CPU was still in the guest"
        );
        cpu32.join().unwrap();
        assert_eq!(kicked.get(), 1 << 32);
        assert!(t.enter(32, ROOT, 1, true), "it flushes on the way back in");
        t.exit(32);
    }

    #[test]
    fn an_entry_given_up_after_enter_still_flushes_next_time() {
        let t = GuestTlb::new();
        assert!(t.enter(36, ROOT, 1, true));
        t.exit(36);
        t.invalidate_with(|_| panic!("no CPU is in the guest"));
        // `enter` says a flush is due; the vCPU is kicked before it goes in.
        assert!(t.enter(36, ROOT, 1, true));
        t.abort(36);
        assert_eq!(t.running.load(Ordering::SeqCst) & 1 << 36, 0, "it left");
        assert!(
            t.enter(36, ROOT, 1, true),
            "the flush that was not done is still due on the real entry"
        );
        t.exit(36);
        assert!(!t.enter(36, ROOT, 1, true));
        t.exit(36);
    }

    #[test]
    fn a_cpu_that_reentered_with_the_new_generation_counts_as_done() {
        let t = GuestTlb::new();
        t.enter(41, ROOT, 1, true);
        // It leaves on the kick and is back in before the waiter looks.
        t.invalidate_with(|cpu| {
            t.exit(cpu);
            assert!(t.enter(cpu, ROOT, 1, true));
        });
        assert_ne!(t.running.load(Ordering::SeqCst), 0);
        t.exit(41);
    }

    #[test]
    fn a_vcpu_kick_reaches_only_the_cpu_it_runs_on() {
        let t = GuestTlb::new();
        t.enter(56, ROOT, 70, true);
        t.enter(57, ROOT, 71, false);
        let kicked = core::cell::Cell::new(0u64);
        t.kick_vcpu_with(71, |cpu| kicked.set(kicked.get() | 1 << cpu));
        assert_eq!(
            kicked.get(),
            1 << 57,
            "flush_on_switch false still names it"
        );
        t.exit(57);
        kicked.set(0);
        t.kick_vcpu_with(71, |cpu| kicked.set(kicked.get() | 1 << cpu));
        assert_eq!(kicked.get(), 0, "out of the guest: nothing to kick");
        t.exit(56);
    }

    #[test]
    fn switching_vcpus_of_one_guest_on_a_cpu_flushes() {
        let t = GuestTlb::new();
        assert!(t.enter(55, ROOT, 7, true));
        t.exit(55);
        assert!(!t.enter(55, ROOT, 7, true));
        t.exit(55);
        assert!(t.enter(55, ROOT, 8, true), "another vCPU ran here last");
        t.exit(55);
        assert!(t.enter(55, ROOT, 7, true), "and back");
        t.exit(55);
    }

    #[test]
    fn switching_tables_on_a_cpu_flushes() {
        let a = GuestTlb::new();
        let b = GuestTlb::new();
        assert!(a.enter(50, 0x5000, 1, true));
        a.exit(50);
        assert!(b.enter(50, 0x6000, 1, true));
        b.exit(50);
        assert!(a.enter(50, 0x5000, 1, true), "b ran here in between");
        a.exit(50);
    }
}

/// The second-stage format a CPU walks. The architecture's `virt` module says
/// which one this machine has (`virt::stage2_format`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage2Format {
    /// Intel EPT, 4 levels (48-bit guest-physical).
    Ept4,
    /// AMD nested paging, 4 levels.
    Npt4,
    /// RISC-V Sv39x4: 3 levels, a 16 KiB root. Only the first 512 GiB are
    /// used, so the walker sees an ordinary Sv39 table in the root's first
    /// frame and the other three stay empty.
    Sv39x4,
    /// Arm stage-2, 4 KiB granule, starting at level 1 (39-bit IPA,
    /// `VTCR_EL2.T0SZ = 25`, `SL0 = 1`).
    ArmL1,
}

impl Stage2Format {
    /// Guest-physical addresses below this are mapped.
    pub const fn limit(self) -> usize {
        match self {
            Self::Ept4 | Self::Npt4 => 1 << 48,
            Self::Sv39x4 | Self::ArmL1 => 1 << 39,
        }
    }
}

use crate::utils::page_table::{PageTableLevel3, PageTableLevel4};
use crate::utils::pte::stage2::{EptPTE, GStagePTE, NptPTE, S2PTE};

enum Formats {
    Ept(Stage2Table<PageTableLevel4, EptPTE>),
    Npt(Stage2Table<PageTableLevel4, NptPTE>),
    GStage(Stage2Table<PageTableLevel3, GStagePTE>),
    S2(Stage2Table<PageTableLevel3, S2PTE>),
}

/// A guest's physical address space: a second-stage table of this machine's
/// format, to hand to a VMAR. See the module documentation.
pub struct GuestPageTable {
    table: Formats,
    format: Stage2Format,
}

macro_rules! each {
    ($self:expr, $t:ident => $e:expr) => {
        match $self {
            Formats::Ept($t) => $e,
            Formats::Npt($t) => $e,
            Formats::GStage($t) => $e,
            Formats::S2($t) => $e,
        }
    };
}

impl GuestPageTable {
    /// An empty table, or `None` without memory for its root.
    pub fn new(format: Stage2Format) -> Option<Self> {
        let table = match format {
            Stage2Format::Ept4 => Formats::Ept(Stage2Table::try_new()?),
            Stage2Format::Npt4 => Formats::Npt(Stage2Table::try_new()?),
            Stage2Format::Sv39x4 => Formats::GStage(Stage2Table::try_new_root(4, 2)?),
            Stage2Format::ArmL1 => Formats::S2(Stage2Table::try_new()?),
        };
        Some(Self { table, format })
    }

    /// A frame just mapped: on Arm, where a guest may run with its caches
    /// off, push it to the point of coherency first.
    fn synced(&self, _paddr: PhysAddr, _len: usize) {
        #[cfg(all(target_arch = "aarch64", not(feature = "libos")))]
        if matches!(self.table, Formats::S2(_)) {
            crate::virt::sync_guest_page(_paddr, _len);
        }
    }

    pub fn format(&self) -> Stage2Format {
        self.format
    }

    /// The guest TLB the vCPUs running on this table enter and leave by.
    pub fn tlb(&self) -> Arc<GuestTlb> {
        each!(&self.table, t => t.tlb())
    }
}

impl GenericPageTable for GuestPageTable {
    fn table_phys(&self) -> PhysAddr {
        each!(&self.table, t => t.table_phys())
    }
    fn map(&mut self, page: Page, paddr: PhysAddr, flags: MMUFlags) -> PagingResult {
        each!(&mut self.table, t => t.map(page, paddr, flags))?;
        self.synced(paddr, page.size as usize);
        Ok(())
    }
    fn map_pages(&mut self, pages: &[(VirtAddr, PhysAddr, MMUFlags)]) -> PagingResult {
        let r = each!(&mut self.table, t => t.map_pages(pages));
        for &(_, paddr, _) in pages {
            self.synced(paddr, PageSize::Size4K as usize);
        }
        r
    }
    fn unmap(&mut self, vaddr: VirtAddr) -> PagingResult<(PhysAddr, PageSize)> {
        each!(&mut self.table, t => t.unmap(vaddr))
    }
    fn update(
        &mut self,
        vaddr: VirtAddr,
        paddr: Option<PhysAddr>,
        flags: Option<MMUFlags>,
    ) -> PagingResult<PageSize> {
        let size = each!(&mut self.table, t => t.update(vaddr, paddr, flags))?;
        if let Some(paddr) = paddr {
            self.synced(paddr, size as usize);
        }
        Ok(size)
    }
    fn query(&self, vaddr: VirtAddr) -> PagingResult<(PhysAddr, MMUFlags, PageSize)> {
        each!(&self.table, t => t.query(vaddr))
    }
    fn unmap_no_shootdown(&mut self, vaddr: VirtAddr) -> PagingResult<(PhysAddr, PageSize)> {
        each!(&mut self.table, t => t.unmap_no_shootdown(vaddr))
    }
    fn update_no_shootdown(
        &mut self,
        vaddr: VirtAddr,
        paddr: Option<PhysAddr>,
        flags: Option<MMUFlags>,
    ) -> PagingResult<PageSize> {
        let size = each!(&mut self.table, t => t.update_no_shootdown(vaddr, paddr, flags))?;
        if let Some(paddr) = paddr {
            self.synced(paddr, size as usize);
        }
        Ok(size)
    }
    fn unmapped_span(&self, vaddr: VirtAddr) -> usize {
        each!(&self.table, t => t.unmapped_span(vaddr))
    }
    fn remote_flush_all(&self) {
        each!(&self.table, t => t.remote_flush_all())
    }
    fn table_bytes(&self) -> usize {
        each!(&self.table, t => t.table_bytes())
    }
    fn resident_bytes(&self) -> usize {
        each!(&self.table, t => t.resident_bytes())
    }
    fn resident_peak_bytes(&self) -> usize {
        each!(&self.table, t => t.resident_peak_bytes())
    }
    fn restart_resident_peak(&mut self) {
        each!(&mut self.table, t => t.restart_resident_peak())
    }
    fn take_user_tables(&mut self) -> Vec<PhysFrame> {
        each!(&mut self.table, t => t.take_user_tables())
    }
}

/// Why the memory test guest did not finish.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuestRunError {
    /// A second-stage fault the VMAR could not resolve, at this address.
    Unmapped(usize),
    /// The guest kept exiting without finishing.
    TooManyExits,
    /// It left another way: the architecture's exit code and one more word.
    Exit(u64, u64),
    /// No memory for the vCPU's own pages.
    NoMemory,
    /// No hardware virtualization here (or `kvm=off`).
    Unsupported,
    /// The hardware refused a step (named), with its error code.
    Hw(&'static str, u64),
}

/// One exit of the memory test guest, as the architecture decodes it.
#[derive(Debug, Clone, Copy)]
pub(crate) enum TestExit {
    /// It stopped with this result.
    Done(u64),
    /// A second-stage fault.
    Fault(usize, MMUFlags),
    /// A host interrupt: take it and go back in.
    Interrupt,
    Other(u64, u64),
}

/// At most this many exits for one test run: a guest that faults forever on
/// a page the VMAR keeps "mapping" fails instead of hanging the boot.
pub(crate) const MAX_TEST_EXITS: usize = 64;

/// Let the host interrupt that ended a guest trip in, when the caller runs
/// with interrupts off (`kvm.selftest` at boot): it stays pending otherwise,
/// and every later entry exits on it at once. Seen on CI runners, where a
/// timer interrupt lands during the test (slow TCG, nested KVM).
pub(crate) fn take_pending_interrupt() {
    crate::interrupt::intr_on();
    core::hint::spin_loop();
    crate::interrupt::intr_off();
}

/// The run loop every architecture's test guest shares: enter with
/// interrupts off (`enter(flush)` runs the guest until its next exit),
/// let a pending interrupt in, hand second-stage faults to `on_fault`.
/// The [`vcpu_tag`] the boot self-test guests run as: not one a real vCPU
/// is given (those count up from 1).
const TEST_VCPU: u64 = u64::MAX;

pub(crate) fn run_test_loop(
    root: PhysAddr,
    tlb: &GuestTlb,
    on_fault: &mut dyn FnMut(usize, MMUFlags) -> bool,
    mut enter: impl FnMut(bool) -> Result<TestExit, GuestRunError>,
) -> Result<u64, GuestRunError> {
    for _ in 0..MAX_TEST_EXITS {
        let was_on = crate::interrupt::intr_get();
        crate::interrupt::intr_off();
        let cpu = crate::cpu::cpu_id() as usize;
        let flush = tlb.enter(cpu, root, TEST_VCPU, true);
        let exit = enter(flush);
        tlb.exit(cpu);
        if was_on {
            crate::interrupt::intr_on();
        }
        match exit? {
            TestExit::Done(v) => return Ok(v),
            TestExit::Interrupt => {
                if !was_on {
                    take_pending_interrupt();
                }
            }
            TestExit::Fault(gpa, access) => {
                if !on_fault(gpa, access) {
                    return Err(GuestRunError::Unmapped(gpa));
                }
            }
            TestExit::Other(a, b) => return Err(GuestRunError::Exit(a, b)),
        }
    }
    Err(GuestRunError::TooManyExits)
}
