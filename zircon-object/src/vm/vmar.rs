use super::page_flags::PageFlags;
#[path = "vmar/discard.rs"]
mod discard;
#[path = "vmar/free_area.rs"]
mod free_area;
#[path = "vmar/mapping_query.rs"]
mod mapping_query;
#[path = "vmar/top_down.rs"]
mod top_down;
#[path = "vmar_vm_size.rs"]
mod vmar_vm_size;
use vmar_vm_size::VmSizeMeter;
pub use vmar_vm_size::MAX_MAP_COUNT;
use {
    super::*,
    crate::object::*,
    alloc::{collections::BTreeMap, sync::Arc, vec, vec::Vec},
    bitflags::bitflags,
    core::sync::atomic::{AtomicBool, AtomicU64, Ordering},
    kernel_hal::vm::{
        GenericPageTable, IgnoreNotMappedErr, Page, PageSize, PageTable, PagingError, PagingResult,
        BASE_PAGE_SIZE,
    },
    lock::Mutex,
};

/// Master switch for copy-on-write `fork` — on by default, disabled with
/// `FORKCOW=0` on the kernel command line.
///
/// On, `fork` hands the child a Zircon snapshot clone of each mapping's VMO
/// instead of copying every resident frame. Measured under QEMU against the
/// eager path: forking with 16 MiB resident went from 69.9 ms to 22.8 ms, and
/// the cost per resident MiB from 4.19x a `memcpy` of that MiB down to 0.59x
/// (Linux: 0.15x). `eclipse-bench`'s `fork memory isolation` check — parent and
/// child each verify the other's writes did not reach them — passes.
///
/// History. It was first shipped off because repeated `fork` of a process with
/// a pre-faulted anonymous region wedged the machine — a re-entrant self-deadlock
/// in `Drop for VmObject` that copy-on-write made reachable, since fixed. It was
/// then rolled back a SECOND time for a distinct defect: user-memory corruption
/// with a deterministic reproducer,
///
///   dd if=/dev/zero of=/tmp/z bs=4096 count=64 && md5sum /tmp/z
///   -> "malloc(): invalid next size (unsorted)", SIGABRT, every time.
///
/// glibc read a heap chunk header it never wrote: two processes writing one page
/// that should have been copied. That is now root-caused and fixed. The cause was
/// a stale WRITABLE TLB entry, not the COW logic: `protect_for_cow` write-protects
/// the parent's pages and the shootdown must invalidate every other CPU's TLB, but
/// a CPU spinning in a ticket lock has IRQs off and could not service the
/// shootdown IPI, while the initiator burned its ack budget and gave up. The
/// spinning CPU kept a writable TLB entry onto a frame the child now shared, and a
/// write through it landed on the child's page — exactly the corruption. This
/// session's shootdown spin-pump (`tlb_shootdown_pump`, drained every 512 spins in
/// the ticket-lock loop; see `kernel-hal`/`kernel-sync`) makes a spinning CPU
/// flush its own queue, so no writable entry survives the write-protect.
///
/// Re-validated on this build under `FORKCOW=1`, 4 vCPU: the exact reproducer and
/// heavier variants (20x serial md5, a 2 MiB random-file loop, 40-way PARALLEL
/// md5 — the SMP path most likely to expose the race) all return one identical
/// checksum; `fork memory isolation` PASSes; the login shell survives.
/// Measured win vs the eager path and vs Linux (same QEMU/TCG): see
/// docs/README-performance.md.
///
/// OFF BY DEFAULT AGAIN — third strike, and this time with the reproducer in
/// the tree (`tools/fork-hammer`). Its P7 pattern (fork storm while sibling
/// threads hot-write pages and churn the address space, the labwc/llvmpipe
/// shape) intermittently hands a fork child a page whose content is the
/// ORIGINAL mmap fill from thousands of writer passes earlier — verified
/// byte-exact against the computed pattern. Physically that frame can only be
/// the one a create_child captured before the writer's first store, served
/// later by the hidden-node snapshot tree instead of the current frame: a
/// resurrection somewhere in the collapse/merge machinery (`remove_child` /
/// `replace_child`), which survived both the process-wide mmap_lock and the
/// shootdown-ack watermark fix. Zircon-style hidden-node trees are exactly
/// the machinery Linux does not have — Linux forks with flat per-page COW and
/// refcounts, no tree, no collapse, nothing to resurrect. Until this VMO
/// layer is rebuilt that way, fork takes the EAGER path: `fork_copy` copies
/// only committed pages (file mappings stay lazy through `source`/`cache`),
/// no VMO ever gains a parent, and the entire fossil class is structurally
/// unreachable. `FORKCOW=1` re-enables the snapshot tree for experiments.
static COW_FORK: AtomicBool = AtomicBool::new(false);

/// Enable/disable copy-on-write `fork`. Called once at boot from the command
/// line.
pub fn set_cow_fork(enabled: bool) {
    COW_FORK.store(enabled, Ordering::Relaxed);
}

/// Whether copy-on-write `fork` is enabled.
pub fn cow_fork_enabled() -> bool {
    COW_FORK.load(Ordering::Relaxed)
}

/// Flat copy-on-write `fork` (`FORKCOW=flat`): the frames are shared and
/// counted, with no tree (`vmo/paged/flat_cow.rs`). Off by default until it
/// has run on real machines. Never on in libos, which has no page faults to
/// copy a page on.
static FLAT_COW_FORK: AtomicBool = AtomicBool::new(false);

/// Turn flat copy-on-write `fork` on or off. Called once at boot.
pub fn set_flat_cow_fork(enabled: bool) {
    FLAT_COW_FORK.store(enabled && !cfg!(feature = "libos"), Ordering::Relaxed);
}

/// Whether flat copy-on-write `fork` is on.
pub fn flat_cow_fork_enabled() -> bool {
    FLAT_COW_FORK.load(Ordering::Relaxed)
}

/// Master switch for batching a fork's cross-CPU TLB shootdowns into one,
/// settable from the kernel command line (`FORKGATHER=0`). Off, every mapping
/// pays its own shootdown exactly as before — so the two behaviours can be
/// compared on one build, on one machine, by rebooting.
///
/// Only ever consulted for a single-threaded parent; see
/// [`VmAddressRegion::fork_from`] for why that condition is the whole basis of
/// the batching being sound.
static FORK_GATHER: AtomicBool = AtomicBool::new(true);

/// Enable/disable batching of a fork's TLB shootdowns.
pub fn set_fork_gather(enabled: bool) {
    FORK_GATHER.store(enabled, Ordering::Relaxed);
}

/// Whether a fork batches its TLB shootdowns into one.
pub fn fork_gather_enabled() -> bool {
    FORK_GATHER.load(Ordering::Relaxed)
}

// ---------------------------------------------------------------------------
// Fork phase accounting
// ---------------------------------------------------------------------------
//
// Time spent inside each step of cloning one mapping, so the cost of a fork can
// be attributed without a profiler. See `VmMapping::try_cow_child_timed` for
// what these were added to answer.
static FORK_NS_TOTAL: AtomicU64 = AtomicU64::new(0);
static FORK_NS_CREATE_CHILD: AtomicU64 = AtomicU64::new(0);
static FORK_NS_PROTECT: AtomicU64 = AtomicU64::new(0);
static FORK_NS_MAP_COMMITTED: AtomicU64 = AtomicU64::new(0);
static FORK_MAPPINGS: AtomicU64 = AtomicU64::new(0);
/// Heap allocations charged to `clone_map`, counted by sampling the global
/// allocation counter around it.
///
/// Attribution by sampling a global counter is only as good as the assumption
/// that nothing else allocates in between. A `fork` runs with the forking thread
/// blocked in the syscall and, in the measurements this exists for, the other
/// CPUs idle — so the error is whatever an interrupt handler allocates, which is
/// noise against the tens of allocations a single mapping costs. It buys a
/// per-caller allocation count with no plumbing through the allocator.
static FORK_ALLOCS: AtomicU64 = AtomicU64::new(0);
/// Mappings that could NOT be shared copy-on-write and were copied eagerly,
/// and the bytes those copies moved. One such mapping in a fork is enough to
/// dominate it: the copy is O(resident bytes) while everything else is O(1) per
/// mapping, so an average spread over hundreds of cheap mappings hides it.
static FORK_EAGER_MAPPINGS: AtomicU64 = AtomicU64::new(0);
static FORK_EAGER_BYTES: AtomicU64 = AtomicU64::new(0);
static FORK_NS_EAGER: AtomicU64 = AtomicU64::new(0);

/// Charges the whole of `clone_map` to `FORK_NS_TOTAL`, so the phases below can
/// be compared against it and whatever is left over is named.
struct ForkPhase {
    ns: u64,
    allocs: u64,
}

impl ForkPhase {
    fn start() -> Self {
        FORK_MAPPINGS.fetch_add(1, Ordering::Relaxed);
        ForkPhase {
            ns: kernel_hal::timer::timer_now().as_nanos() as u64,
            allocs: kernel_hal::kstats::heap_alloc_calls(),
        }
    }
}

impl Drop for ForkPhase {
    fn drop(&mut self) {
        let now = kernel_hal::timer::timer_now().as_nanos() as u64;
        FORK_NS_TOTAL.fetch_add(now.saturating_sub(self.ns), Ordering::Relaxed);
        FORK_ALLOCS.fetch_add(
            kernel_hal::kstats::heap_alloc_calls().saturating_sub(self.allocs),
            Ordering::Relaxed,
        );
    }
}

/// Per-mapping fork cost broken into phases, in nanoseconds:
/// `(mappings cloned, total, create_child, protect_for_cow, map_committed,
/// allocations)`.
///
/// `total` covers all of `clone_map` plus the `map_committed` that follows it,
/// so it is the whole per-mapping cost of a fork; the difference between it and
/// the three phases is the eager-copy fallback plus bookkeeping.
pub fn fork_phase_stats() -> (u64, u64, u64, u64, u64, u64) {
    (
        FORK_MAPPINGS.load(Ordering::Relaxed),
        FORK_NS_TOTAL.load(Ordering::Relaxed),
        FORK_NS_CREATE_CHILD.load(Ordering::Relaxed),
        FORK_NS_PROTECT.load(Ordering::Relaxed),
        FORK_NS_MAP_COMMITTED.load(Ordering::Relaxed),
        FORK_ALLOCS.load(Ordering::Relaxed),
    )
}

/// Mappings a fork had to copy eagerly rather than share:
/// `(count, bytes, nanoseconds)`.
pub fn fork_eager_stats() -> (u64, u64, u64) {
    (
        FORK_EAGER_MAPPINGS.load(Ordering::Relaxed),
        FORK_EAGER_BYTES.load(Ordering::Relaxed),
        FORK_NS_EAGER.load(Ordering::Relaxed),
    )
}

/// Charge `ns` to the `map_committed` phase. Called from `fork_from`, which is
/// where that step happens.
///
/// It goes into `FORK_NS_TOTAL` too. `ForkPhase` only spans `clone_map`, and
/// `map_committed` runs on `clone_map`'s *result*, after it has returned — so
/// without this the per-mapping total left out a whole phase while the report
/// next to it printed that phase as part of the breakdown, and the parts came
/// to more than the whole.
fn note_map_committed(ns: u64) {
    FORK_NS_MAP_COMMITTED.fetch_add(ns, Ordering::Relaxed);
    FORK_NS_TOTAL.fetch_add(ns, Ordering::Relaxed);
}

/// Charges the eager-copy fallback, however it exits.
struct EagerPhase(u64);

impl Drop for EagerPhase {
    fn drop(&mut self) {
        let now = kernel_hal::timer::timer_now().as_nanos() as u64;
        FORK_NS_EAGER.fetch_add(now.saturating_sub(self.0), Ordering::Relaxed);
    }
}

bitflags! {
    /// Creation flags for VmAddressRegion.
    pub struct VmarFlags: u32 {
        #[allow(clippy::identity_op)]
        /// When randomly allocating subregions, reduce sprawl by placing allocations
        /// near each other.
        const COMPACT               = 1 << 0;
        /// Request that the new region be at the specified offset in its parent region.
        const SPECIFIC              = 1 << 1;
        /// Like SPECIFIC, but permits overwriting existing mappings.  This
        /// flag will not overwrite through a subregion.
        const SPECIFIC_OVERWRITE    = 1 << 2;
        /// Allow VmMappings to be created inside the new region with the SPECIFIC or
        /// OFFSET_IS_UPPER_LIMIT flag.
        const CAN_MAP_SPECIFIC      = 1 << 3;
        /// Allow VmMappings to be created inside the region with read permissions.
        const CAN_MAP_READ          = 1 << 4;
        /// Allow VmMappings to be created inside the region with write permissions.
        const CAN_MAP_WRITE         = 1 << 5;
        /// Allow VmMappings to be created inside the region with execute permissions.
        const CAN_MAP_EXECUTE       = 1 << 6;
        /// Require that VMO backing the mapping is non-resizable.
        const REQUIRE_NON_RESIZABLE = 1 << 7;
        /// Treat the offset as an upper limit when allocating a VMO or child VMAR.
        const ALLOW_FAULTS          = 1 << 8;

        /// Allow VmMappings to be created inside the region with read, write and execute permissions.
        const CAN_MAP_RXW           = Self::CAN_MAP_READ.bits | Self::CAN_MAP_EXECUTE.bits | Self::CAN_MAP_WRITE.bits;
        /// Creation flags for root VmAddressRegion
        const ROOT_FLAGS            = Self::CAN_MAP_RXW.bits | Self::CAN_MAP_SPECIFIC.bits;
    }
}

/// Virtual Memory Address Regions
pub struct VmAddressRegion {
    flags: VmarFlags,
    base: KObjectBase,
    _counter: CountHelper,
    addr: VirtAddr,
    size: usize,
    parent: Option<Arc<VmAddressRegion>>,
    page_table: Arc<Mutex<dyn GenericPageTable>>,
    /// How many more levels of sub-regions may hang under this one.
    max_height: u32,
    /// If inner is None, this region is destroyed, all operations are invalid.
    inner: Mutex<Option<VmarInner>>,
    /// `[start, end)` of the vDSO's code in this address space, once it is
    /// mapped executable. Shared by the whole tree under a root, since the
    /// mapping lands in whichever sub-region userboot or the loader picked.
    /// See [`VmAddressRegion::syscall_may_come_from`].
    vdso_code: Arc<Mutex<Option<(usize, usize)>>>,
}

/// How deep sub-regions nest under a root VMAR.
///
/// A child may be as large as its parent, so nothing else bounds the depth,
/// and `destroy`, `unmap` and `protect` walk the tree one stack frame per
/// level: a tower as tall as userspace cared to build was a kernel stack
/// overflow on its first `zx_vmar_destroy`, or at process exit.
pub const ROOT_VMAR_MAX_HEIGHT: u32 = 32;

impl_kobject!(VmAddressRegion);
define_count_helper!(VmAddressRegion);

/// The mutable part of `VmAddressRegion`.
#[derive(Default)]
struct VmarInner {
    children: Vec<Arc<VmAddressRegion>>,
    /// Live mappings of this region, keyed by their start address.
    ///
    /// Was a `Vec` scanned linearly by every consumer — `test_map`,
    /// `find_mapping`, `handle_page_fault`, `determine_offset` — which turned
    /// each `mmap` into an O(n) walk and a process that maps thousands of
    /// anonymous regions (Mesa under labwc) into O(n²). Mappings never overlap,
    /// so their start address is a total order consistent with their ranges:
    /// keyed this way, "which mapping contains `vaddr`" and "does `[a, b)`
    /// overlap anything" are O(log n) range queries, and — because the highest
    /// start is also the highest end — "where does the next mapping go" is the
    /// map's last entry. The move-to-front hack the linear scans grew is gone;
    /// the tree subsumes it.
    mappings: BTreeMap<VirtAddr, Arc<VmMapping>>,
    /// Where the next bottom-up search may start (`free_area::FreeHint`).
    free_hint: core::cell::Cell<free_area::FreeHint>,
    /// Ring buffer of the most recent ranges removed from this VMAR, for the
    /// open "userspace faults on memory mmap successfully installed" bug.
    ///
    /// Established by experiment: on a crashing boot neither [mmap-lost] nor
    /// [vmar-corrupt] fires, so mmap DID install the range and the mappings are
    /// structurally sound — the region is created correctly and then destroyed
    /// while userspace still believes it owns it. This records who destroyed
    /// what, so the fault dump can name the unmap that removed the address
    /// instead of only showing that it is gone.
    ///
    /// `(addr, len, reason)`; 16 entries, oldest overwritten. A FIXED ARRAY,
    /// deliberately not a `Vec`: this is written under the VMAR's spinlock with
    /// interrupts off, on the unmap path, and a `Vec` push can call the global
    /// allocator there — allocating under an IRQ-off spinlock in a hot kernel
    /// path is exactly the kind of thing that turns a diagnostic into a bug.
    recent_unmaps: [(VirtAddr, usize, &'static str); UNMAP_HISTORY],
    /// Next slot to write in `recent_unmaps` (wraps).
    unmap_head: usize,
    /// This address space's mapped-size meter — live `VmSize` and high-water
    /// `VmPeak:`. Shared by `Arc` across the whole VMAR tree (a root gets a
    /// fresh one from `Default`; `allocate` hands each child the parent's), so
    /// it spans the executable and vDSO the loader puts in child VMARs. Kept in
    /// step with `mappings` by `insert_mapping` / `remove_mapping` /
    /// `take_mappings` so it never walks the tree.
    vm_size: Arc<VmSizeMeter>,
}

impl VmarInner {
    /// Record that the address space grew by `delta` bytes. The insert path and
    /// mremap's grow-in-place (which stretches a mapping already in the map)
    /// both go through here.
    fn note_grown(&mut self, delta: usize) {
        self.vm_size.grew(delta);
    }

    /// Insert a mapping, adding its size to the `vm_size` meter. Every site
    /// that adds a mapping goes through here so the total cannot drift.
    fn insert_mapping(&mut self, mapping: Arc<VmMapping>) {
        self.note_grown(mapping.size());
        self.vm_size.mapped(1);
        self.mappings.insert(mapping.addr(), mapping);
    }

    /// Remove the mapping at `key`, subtracting its size from the live total.
    /// The peak is deliberately left where it is.
    fn remove_mapping(&mut self, key: VirtAddr) -> Option<Arc<VmMapping>> {
        let mapping = self.mappings.remove(&key)?;
        self.vm_size.shrank(mapping.size());
        self.vm_size.unmapped(1);
        Some(mapping)
    }

    /// Take every mapping out, subtracting their total from the live `VmSize`.
    /// Region teardown and `execve`'s `vmar.clear()` use this, never a user
    /// `munmap` (which goes through [`remove_mapping`](Self::remove_mapping)).
    /// It never touches the peak: a child torn down leaves the process's
    /// high-water standing, and `execve` resets the peak in
    /// [`clear`](VmAddressRegion::clear) once the whole tree is emptied.
    fn take_mappings(&mut self) -> BTreeMap<VirtAddr, Arc<VmMapping>> {
        let taken = core::mem::take(&mut self.mappings);
        self.free_hint.take();
        let freed: usize = taken.values().map(|m| m.size()).sum();
        self.vm_size.shrank(freed);
        self.vm_size.unmapped(taken.len());
        taken
    }
}

/// How many recent unmaps each VMAR remembers (see `VmarInner::recent_unmaps`).
const UNMAP_HISTORY: usize = 16;

/// The hosted per-process address-space windows, when `aspace-separate` is on.
///
/// Darwin reserves the low multi-gigabyte range for its shared cache and Apple
/// Silicon rejects mappings at 64 GiB. Keep hosted guest address spaces between
/// those regions and use a smaller per-process window than on hosts with a
/// conventional 48-bit VA.
#[cfg(feature = "aspace-separate")]
mod aspace_window {
    use {alloc::vec::Vec, lock::Mutex};

    #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
    pub const BASE: usize = 0x4_0000_0000;
    #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
    pub const SIZE: usize = 0x1_0000_0000;
    #[cfg(not(all(target_arch = "aarch64", target_os = "macos")))]
    pub const BASE: usize = 0x2_0000_0000;
    /// 64 GiB apiece. It was a TiB, which left only 127 windows, and the test
    /// suites had crept to within one process of that wall: one more test
    /// holding a process alive took `linux-object` from green to 75 failures,
    /// every one of them the assert below. A hosted process maps a few
    /// megabytes near the bottom of its window, never a terabyte.
    #[cfg(not(all(target_arch = "aarch64", target_os = "macos")))]
    pub const SIZE: usize = 0x10_0000_0000;

    /// The first window index whose base the host would refuse.
    ///
    /// A 47-bit user address space tops out at 128 TiB, and the windows are a
    /// TiB apiece on a conventional host, so there are only about 127 of them.
    /// Handing out the 128th used to be silent: `BASE + SIZE * i` walked past
    /// the top of userspace and every `mmap` into that window came back
    /// `ENOMEM`, from inside a page fault, in whatever unrelated code ran next.
    pub const WINDOWS: usize = (USER_ASPACE_TOP - BASE) / SIZE;

    /// Where the windows stop. Below the host's own code on purpose.
    ///
    /// A 47-bit user address space tops out at 128 TiB, but a hosted guest
    /// must not share an address range with the kernel it runs inside of:
    /// the libos fault bridge tells a guest's `syscall` instruction from the
    /// kernel's own by the instruction pointer alone (a seccomp filter on the
    /// address, see `kernel_hal::libos::fault_bridge::trap_guest_syscalls`),
    /// so every address a guest can execute from has to be one the kernel
    /// never executes from. On Linux x86_64 a PIE kernel is loaded at
    /// `0x5555_5555_4000` plus the ASLR offset, its shared libraries and
    /// stacks sit near `0x7fff_...`, and a non-PIE one at `0x40_0000`, below
    /// [`BASE`]: 64 TiB leaves 1023 windows of 64 GiB, every one of them
    /// below all of that.
    #[cfg(not(all(target_arch = "aarch64", target_os = "macos")))]
    const USER_ASPACE_TOP: usize = 0x4000_0000_0000;
    /// The macOS window is far below the host's code either way.
    #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
    const USER_ASPACE_TOP: usize = 0x8000_0000_0000;

    /// Every address a hosted guest can be given, as one range: from the
    /// first window's base to the top of the last. What the host-side trap
    /// on guest `syscall` instructions is keyed on.
    pub const fn range() -> core::ops::Range<usize> {
        BASE..BASE + SIZE * WINDOWS
    }

    /// Windows handed out and given back. **The counter alone is a leak**: a
    /// system that creates processes over its life must reuse the windows of
    /// the ones that are gone, or it stops being able to create any.
    static FREE: Mutex<Vec<usize>> = Mutex::new(Vec::new());
    static NEXT: Mutex<usize> = Mutex::new(0);

    /// Take a window, reusing a released one if there is one.
    pub fn take() -> usize {
        if let Some(i) = FREE.lock().pop() {
            return i;
        }
        let mut next = NEXT.lock();
        let i = *next;
        assert!(
            i < WINDOWS,
            "out of hosted address-space windows: {} taken, and only {} fit under {:#x}",
            i,
            WINDOWS,
            USER_ASPACE_TOP
        );
        *next = i + 1;
        i
    }

    /// Give a window back. `addr` is a root VMAR's base; anything that is not
    /// one of our windows is ignored.
    pub fn give_back(addr: usize, size: usize) {
        if size != SIZE || addr < BASE || !(addr - BASE).is_multiple_of(SIZE) {
            return;
        }
        let i = (addr - BASE) / SIZE;
        if i < WINDOWS {
            FREE.lock().push(i);
        }
    }
}

#[cfg(feature = "aspace-separate")]
impl Drop for VmAddressRegion {
    fn drop(&mut self) {
        // Only a root owns a window, and only the windows `new_root` hands out
        // are ours to take back (`new_root_at` is also called with addresses
        // that have nothing to do with them).
        if self.parent.is_none() {
            // Drop glue would drop `inner` -- the children and mappings --
            // only after this returns, and each mapping unmaps its range from
            // the one host address space as it goes. A window given back
            // first can be taken by a new root on another thread, map its
            // first page, and lose it to that late unmap. So tear the tree
            // down first, and give the window back only when nothing else can
            // unmap from it: every mapping holds the page table, and one that
            // outlives its root (somebody kept its `Arc`) keeps the window.
            // A window kept that way is never reused, which is safe.
            let inner = self.inner.lock().take();
            drop(inner);
            if Arc::strong_count(&self.page_table) == 1 {
                aspace_window::give_back(self.addr, self.size);
            }
        }
    }
}

impl VmAddressRegion {
    /// Create a new root VMAR ([`Self::try_new_root`]: `NO_MEMORY`, no panic).
    pub fn new_root() -> Arc<Self> {
        Self::try_new_root().expect("failed to alloc frame")
    }
    pub fn try_new_root() -> ZxResult<Arc<Self>> {
        #[cfg(feature = "aspace-separate")]
        let (addr, size) = {
            let i = aspace_window::take();
            (
                aspace_window::BASE + aspace_window::SIZE * i,
                aspace_window::SIZE,
            )
        };
        #[cfg(not(feature = "aspace-separate"))]
        let (addr, size) = (USER_ASPACE_BASE as usize, USER_ASPACE_SIZE as usize);
        Self::try_new_root_at(addr, size)
    }

    /// The range every hosted (`aspace-separate`) root VMAR is carved from:
    /// an address outside it is never a guest's, and an address inside it is
    /// never the kernel's own code. The libos fault bridge keys its trap on
    /// guest `syscall` instructions on exactly this.
    #[cfg(feature = "aspace-separate")]
    pub const fn hosted_windows() -> core::ops::Range<usize> {
        aspace_window::range()
    }

    /// Create a new root VMAR for a Zircon process.
    ///
    /// The Linux personality needs [`USER_ASPACE_BASE`] to be zero so that a
    /// non-PIE image can be mapped at the absolute vaddrs baked into its code.
    /// Zircon user code assumes the opposite: Scudo's Fuchsia backend checks
    /// `ZX_INFO_VMAR.base != 0` on the root VMAR outright, and a static PIE
    /// loaded at bias zero gives `elfldltl::Self<>::Memory()` an image span
    /// whose data pointer is null, which fails every relative relocation. So
    /// Zircon address spaces start where Zircon's own `USER_ASPACE_BASE` does.
    pub fn new_root_zircon() -> Arc<Self> {
        // With `aspace-separate` each process already gets its own non-zero
        // window out of the host address space.
        #[cfg(feature = "aspace-separate")]
        return Self::new_root();
        #[cfg(not(feature = "aspace-separate"))]
        Self::try_new_root_at(
            ZIRCON_USER_ASPACE_BASE as usize,
            (USER_ASPACE_SIZE - ZIRCON_USER_ASPACE_BASE) as usize,
        )
        .expect("failed to alloc frame")
    }

    fn try_new_root_at(addr: usize, size: usize) -> ZxResult<Arc<Self>> {
        let pt = PageTable::from_current().try_clone_kernel();
        let page_table = pt.ok_or(ZxError::NO_MEMORY)?;
        Ok(Arc::new(VmAddressRegion {
            flags: VmarFlags::ROOT_FLAGS,
            base: KObjectBase::new(),
            _counter: CountHelper::new(),
            addr,
            size,
            parent: None,
            vdso_code: Arc::new(Mutex::new(None)),
            max_height: ROOT_VMAR_MAX_HEIGHT,
            page_table: Arc::new(Mutex::new(page_table)), //hal PageTable
            inner: Mutex::new(Some(VmarInner::default())),
        }))
    }

    /// Create a kernel root VMAR.
    pub fn new_kernel() -> Arc<Self> {
        let kernel_vmar_base = KERNEL_ASPACE_BASE as usize; // Sorry i hard code because i'm lazy
        let kernel_vmar_size = KERNEL_ASPACE_SIZE as usize;
        Arc::new(VmAddressRegion {
            flags: VmarFlags::ROOT_FLAGS,
            base: KObjectBase::new(),
            _counter: CountHelper::new(),
            addr: kernel_vmar_base,
            size: kernel_vmar_size,
            parent: None,
            vdso_code: Arc::new(Mutex::new(None)),
            max_height: ROOT_VMAR_MAX_HEIGHT,
            page_table: Arc::new(Mutex::new(PageTable::from_current().clone_kernel())),
            inner: Mutex::new(Some(VmarInner::default())),
        })
    }

    /// Create a VMAR for a guest's physical memory, `[0, size)`, whose page
    /// table is the second-stage `table` (`crate::hypervisor::Guest`).
    #[cfg(not(feature = "libos"))]
    pub fn new_guest(table: kernel_hal::stage2::GuestPageTable, size: usize) -> Arc<Self> {
        Arc::new(VmAddressRegion {
            flags: VmarFlags::ROOT_FLAGS,
            base: KObjectBase::new(),
            _counter: CountHelper::new(),
            addr: 0,
            size,
            parent: None,
            vdso_code: Arc::new(Mutex::new(None)),
            max_height: ROOT_VMAR_MAX_HEIGHT,
            page_table: Arc::new(Mutex::new(table)),
            inner: Mutex::new(Some(VmarInner::default())),
        })
    }

    /// Create a child VMAR at the `offset`.
    pub fn allocate_at(
        self: &Arc<Self>,
        offset: usize,
        len: usize,
        flags: VmarFlags,
        align: usize,
    ) -> ZxResult<Arc<Self>> {
        self.allocate(Some(offset), len, flags, align)
    }

    /// Create a child VMAR with optional `offset`.
    pub fn allocate(
        self: &Arc<Self>,
        offset: Option<usize>,
        len: usize,
        flags: VmarFlags,
        align: usize,
    ) -> ZxResult<Arc<Self>> {
        if self.max_height == 0 {
            return Err(ZxError::OUT_OF_RANGE);
        }
        let mut guard = self.inner.lock();
        let inner = guard.as_mut().ok_or(ZxError::BAD_STATE)?;
        // No floor: the ELF loader's app sub-VMAR must land at offset 0 for
        // non-PIE binaries (see determine_offset).
        let offset = self.determine_offset(inner, offset, len, align, 0, self.size)?;
        // Share the parent's meter so this child's mappings count toward the one
        // `VmSize`/`VmPeak:` of the whole tree (the loader maps the vDSO here).
        let child_inner = VmarInner {
            vm_size: inner.vm_size.clone(),
            ..Default::default()
        };
        let child = Arc::new(VmAddressRegion {
            flags,
            base: KObjectBase::new(),
            _counter: CountHelper::new(),
            addr: self.addr + offset,
            size: len,
            parent: Some(self.clone()),
            vdso_code: self.vdso_code.clone(),
            page_table: self.page_table.clone(),
            max_height: self.max_height - 1,
            inner: Mutex::new(Some(child_inner)),
        });
        inner.children.push(child.clone());
        Ok(child)
    }

    /// Record where the vDSO's code was mapped in this address space, if
    /// nothing did yet: the first executable mapping of a vDSO VMO is the
    /// one the process makes its syscalls from.
    pub fn set_vdso_code(&self, start: usize, len: usize) {
        let mut code = self.vdso_code.lock();
        if code.is_none() {
            *code = Some((start, start + len));
        }
    }

    /// Whether this address space already has its vDSO code mapped: Zircon
    /// allows one executable mapping of the vDSO per process, and refuses
    /// the second with `ACCESS_DENIED` before mapping anything.
    pub fn has_vdso_code(&self) -> bool {
        self.vdso_code.lock().is_some()
    }

    /// Whether `[begin, end)` touches the vDSO's code mapping. Nothing is
    /// allowed to unmap, protect or map over that range (`ACCESS_DENIED`, as
    /// Zircon's `VmAddressRegion` answers): [`syscall_may_come_from`] trusts
    /// the recorded range, so what is mapped there has to stay the vDSO.
    ///
    /// [`syscall_may_come_from`]: VmAddressRegion::syscall_may_come_from
    fn touches_vdso_code(&self, begin: usize, end: usize) -> bool {
        match *self.vdso_code.lock() {
            Some((start, stop)) => begin < stop && start < end,
            None => false,
        }
    }

    /// Whether a syscall whose instruction sits at `pc` -- the address the
    /// trap saved, just past it -- is one the vDSO issued.
    ///
    /// Zircon lets only the vDSO make syscalls: a `syscall` instruction
    /// anywhere else is a policy violation, `ZX_EXCP_POLICY_CODE_BAD_SYSCALL`
    /// with the number as data, and is never dispatched
    /// (`Threads.BadSyscallCaller`). The check is by the mapping of the
    /// vDSO's code, which is why [`set_vdso_code`] exists. An address space
    /// with no vDSO mapped yet takes syscalls from anywhere, which is what
    /// the loader-built first process needs before its mapping is recorded.
    ///
    /// [`set_vdso_code`]: VmAddressRegion::set_vdso_code
    pub fn syscall_may_come_from(&self, pc: usize) -> bool {
        match *self.vdso_code.lock() {
            Some((start, end)) => (start..=end).contains(&pc),
            None => true,
        }
    }

    /// Map the `vmo` into this VMAR at given `offset`.
    pub fn map_at(
        &self,
        vmar_offset: usize,
        vmo: Arc<VmObject>,
        vmo_offset: usize,
        len: usize,
        flags: MMUFlags,
    ) -> ZxResult<VirtAddr> {
        self.map(Some(vmar_offset), vmo, vmo_offset, len, flags)
    }

    /// Map the `vmo` into this VMAR.
    pub fn map(
        &self,
        vmar_offset: Option<usize>,
        vmo: Arc<VmObject>,
        vmo_offset: usize,
        len: usize,
        flags: MMUFlags,
    ) -> ZxResult<VirtAddr> {
        self.map_ext(
            vmar_offset,
            vmo,
            vmo_offset,
            len,
            MMUFlags::RXW,
            flags,
            false,
            true,
            false,
        )
    }

    /// Map the `vmo` into this VMAR.
    #[allow(clippy::too_many_arguments)]
    pub fn map_ext(
        &self,
        vmar_offset: Option<usize>,
        vmo: Arc<VmObject>,
        vmo_offset: usize,
        len: usize,
        permissions: MMUFlags,
        flags: MMUFlags,
        overwrite: bool,
        map_range: bool,
        allow_faults: bool,
    ) -> ZxResult<VirtAddr> {
        self.map_ext_min(
            vmar_offset,
            vmo,
            vmo_offset,
            len,
            permissions,
            flags,
            overwrite,
            map_range,
            allow_faults,
            0,
        )
    }

    /// Like [`map_ext`](Self::map_ext), with a `min_offset` floor for
    /// kernel-chosen placement. The Linux mmap path passes `mmap_min_addr`
    /// (64 KiB) here so a non-FIXED `mmap(NULL, ...)` can never be placed at
    /// address 0: userspace treats the returned 0 as a valid pointer, then
    /// every syscall null-check rejects it with EFAULT (observed as
    /// `dd bs=4096` failing "Bad address" — its freshly mmap'd I/O buffer was
    /// at 0x0). The floor also restores NULL-dereference protection.
    /// Explicit placements (`vmar_offset = Some(..)`, e.g. MAP_FIXED) are
    /// unaffected.
    #[allow(clippy::too_many_arguments)]
    pub fn map_ext_min(
        &self,
        vmar_offset: Option<usize>,
        vmo: Arc<VmObject>,
        vmo_offset: usize,
        len: usize,
        permissions: MMUFlags,
        flags: MMUFlags,
        overwrite: bool,
        map_range: bool,
        allow_faults: bool,
        min_offset: usize,
    ) -> ZxResult<VirtAddr> {
        self.map_ext_within(
            vmar_offset,
            vmo,
            vmo_offset,
            len,
            permissions,
            flags,
            overwrite,
            map_range,
            allow_faults,
            min_offset,
            self.size,
        )
    }

    /// [`map_ext_min`](Self::map_ext_min) with a **ceiling** as well as a
    /// floor: the mapping has to end at or below `max_offset`, whether the
    /// caller chose the address or the kernel did.
    ///
    /// This is what a 32-bit process needs. Its `mmap` returns an address in
    /// a 32-bit register, so a mapping placed above 4 GiB is one the process
    /// cannot name: the register holds the low half and the pointer is
    /// somebody else's memory. Worse, the top of that range is the errno
    /// band --- every libc reads a return in `[-4096, -1]`, which is
    /// `[0xfffff000, 0xffffffff]`, as a failure --- so a mapping placed there
    /// is a success the ABI cannot express. Measured on this container's
    /// Linux from a 32-bit task: `MAP_FIXED` at `0xffffd000` is accepted and
    /// at `0xffffe000` and `0xfffff000` answers `ENOMEM`, so a compat task's
    /// address space ends at `0xffffe000` (Linux's `IA32_PAGE_OFFSET`).
    ///
    /// `max_offset` is an offset into this region, like `min_offset`, and is
    /// clamped to the region's own size, so passing `self.size` means "no
    /// ceiling" and is exactly what [`map_ext_min`](Self::map_ext_min) does.
    #[allow(clippy::too_many_arguments)]
    pub fn map_ext_within(
        &self,
        vmar_offset: Option<usize>,
        vmo: Arc<VmObject>,
        vmo_offset: usize,
        len: usize,
        permissions: MMUFlags,
        flags: MMUFlags,
        overwrite: bool,
        map_range: bool,
        allow_faults: bool,
        min_offset: usize,
        max_offset: usize,
    ) -> ZxResult<VirtAddr> {
        // `len == 0` must be rejected, not just for Linux/Zircon semantics: the
        // mappings tree is keyed by start address, and inserting a zero-length
        // mapping at an explicit offset equal to an existing mapping's start
        // would REPLACE that live mapping in the BTreeMap (its Drop unmaps its
        // pages) — a zero-size interval overlaps nothing, so `test_map` cannot
        // catch it. No current caller passes 0 (sys_mmap/mremap reject it,
        // loader/vDSO sizes are fixed nonzero); this keeps it that way.
        if len == 0
            || !page_aligned(vmo_offset)
            || !page_aligned(len)
            || vmo_offset.overflowing_add(len).1
        {
            return Err(ZxError::INVALID_ARGS);
        }
        if !permissions.contains(flags & MMUFlags::RXW) {
            return Err(ZxError::ACCESS_DENIED);
        }
        // A window that reaches past the object's end is a valid mapping, with
        // or without `ALLOW_FAULTS`: Zircon only refuses an offset+len that
        // overflows (checked above) and lets the pages beyond the end fault
        // when touched. `VmoTestCase.Commit` maps a 4-page VMO at offsets
        // page_size and 2*size with len=size and expects both to succeed;
        // answering INVALID_ARGS left it dereferencing a null address, which
        // killed the whole core-test process. The pages past the end are
        // simply left unmapped (see `VmMapping::map`).
        let _allow_faults = allow_faults;
        let mut guard = self.inner.lock();
        let inner = guard.as_mut().ok_or(ZxError::BAD_STATE)?;
        // `vm.max_map_count` as `do_mmap` asks it, before anything changes; a
        // hole `overwrite` punches is `unmap_inner_why`'s check, before any cut.
        inner.vm_size.room_for_mmap()?;
        // `determine_offset` refuses an explicit offset whose range is not FREE
        // (`test_map`) and reports INVALID_ARGS. That made `overwrite` dead code
        // for explicit placement: the range being occupied is precisely the case
        // `overwrite` exists for, yet the request never survived long enough to
        // reach the overwrite branch below. Observed as every MAP_FIXED segment
        // of every shared library failing —
        //   Error loading shared library libX11.so.6: Invalid argument
        // — because musl's ldso reserves the image with one PROT_NONE mapping
        // and then MAP_FIXEDs each segment over it.
        //
        // So for `Some(offset) + overwrite`, validate only what still applies
        // (alignment and bounds); occupancy is handled a few lines down by
        // `unmap_inner_why`, which carves the hole under this same lock right
        // before the replacement is inserted.
        let offset = match vmar_offset {
            Some(offset) if overwrite => {
                // The ceiling applies to an explicit placement as well, and
                // with `ENOMEM`: that is the errno Linux answers a 32-bit
                // `MAP_FIXED` above its address space, measured at
                // `0xffffe000` (see this function's documentation). The
                // alignment and in-region failures stay `INVALID_ARGS`,
                // because those are `EINVAL` in Linux and a caller probing
                // for a usable address has to be able to tell the two apart.
                if !check_aligned(offset, PAGE_SIZE) || !check_aligned(len, PAGE_SIZE) {
                    return Err(ZxError::INVALID_ARGS);
                }
                match offset.checked_add(len) {
                    Some(end) if end <= max_offset.min(self.size) => {}
                    Some(end) if end <= self.size => return Err(ZxError::NO_MEMORY),
                    _ => return Err(ZxError::INVALID_ARGS),
                }
                offset
            }
            _ => {
                self.determine_offset(inner, vmar_offset, len, PAGE_SIZE, min_offset, max_offset)?
            }
        };
        let addr = self.addr + offset;
        let mut flags = flags;
        // if vmo != 0
        {
            flags |= MMUFlags::from_bits_truncate(vmo.cache_policy() as usize);
        }
        // A physical VMO is a window onto a device, not memory the process
        // holds: Linux's `remap_pfn_range` maps it `pte_special`, and RSS
        // leaves it out. The walk behind `VmRSS:` already does (it commits
        // nothing), and the page table's count has to agree.
        if vmo.is_physical() {
            flags |= MMUFlags::SPECIAL;
        }
        // align = 1K? 2K? 4K? 8K? ...
        if !self.test_map(inner, offset, len, PAGE_SIZE) {
            if overwrite {
                self.unmap_inner_why(addr, len, inner, "map_ext(overwrite)")?;
            } else {
                return Err(ZxError::NO_MEMORY);
            }
        }
        // Respect the caller's `map_range`. The historical upstream-zCore
        // workaround here (`map_range || vmo.name() != ""`) force-committed
        // every NAMED vmo at map time — and since every file-backed VMO is
        // named with its path (fs/file.rs `set_name`), it silently disabled
        // demand paging for every executable and library mapping: an mmap of a
        // 30 MiB .so performed ~7700 synchronous 4 KiB reads inside the
        // syscall, under the IRQ-off VMAR lock. Callers that genuinely need
        // eager mapping (kernel aspace loads via `map()`, the vDSO) already
        // pass `map_range = true` explicitly; faults on file pages resolve
        // through `FrameFiller::fill_page` exactly as the eager path did.
        let mapping = VmMapping::new(
            addr,
            len,
            vmo,
            vmo_offset,
            permissions,
            flags,
            self.page_table.clone(),
        );
        // ... but libos has no demand paging at all, so there the caller's
        // `false` is not an option. `kernel-hal`'s libos `PageTable` is a thin
        // wrapper over mmap/munmap/mprotect in the HOST address space, and
        // nothing turns the resulting SIGSEGV back into a page fault -- there
        // is no handler. An uncommitted page is simply absent from the host
        // process, so the first user access kills the whole kernel with
        // SIGSEGV. That is what both libos jobs were dying of: `Linux Libc
        // Test Libos` failed all 302 cases the instant ld-musl touched its
        // lazily mapped stack (`loader/mod.rs` maps it with `map_range=false`
        // on purpose), and `Zircon Core Test Libos (x86_64 Linux)` exited -11
        // right after userboot finished mapping the test binary.
        if map_range || cfg!(feature = "libos") {
            mapping.map()?;
        }
        inner.insert_mapping(mapping);
        Ok(addr)
    }

    /// Unmaps all VMO mappings and destroys all sub-regions within the absolute range
    /// including `addr` and ending before exclusively at `addr + len`.
    /// Any sub-region that is in the range must be fully in the range
    /// (i.e. partial overlaps are an error).
    /// If a mapping is only partially in the range, the mapping is split and the requested
    /// portion is unmapped.
    pub fn unmap(&self, addr: VirtAddr, len: usize) -> ZxResult {
        self.unmap_why(addr, len, "unmap")
    }

    /// `unmap` with a caller tag recorded in the unmap history, so a later
    /// fault dump names WHICH operation removed an address rather than a
    /// generic "unmap" (see `VmarInner::recent_unmaps`).
    pub fn unmap_why(&self, addr: VirtAddr, len: usize, why: &'static str) -> ZxResult {
        if !page_aligned(addr) || !page_aligned(len) || len == 0 {
            return Err(ZxError::INVALID_ARGS);
        }
        let mut guard = self.inner.lock();
        let inner = guard.as_mut().ok_or(ZxError::BAD_STATE)?;
        self.unmap_inner_why(addr, len, inner, why)
    }

    /// Must hold self.inner.lock() before calling.
    /// `unmap_inner` plus a tag recorded in the unmap history, so a later fault
    /// dump can say WHICH operation removed the address (see
    /// `VmarInner::recent_unmaps`).
    fn unmap_inner_why(
        &self,
        addr: VirtAddr,
        len: usize,
        inner: &mut VmarInner,
        why: &'static str,
    ) -> ZxResult {
        if !page_aligned(addr) || !page_aligned(len) || len == 0 {
            return Err(ZxError::INVALID_ARGS);
        }
        // A range that wraps the address space names nothing; a wrapped end
        // would also pass the vDSO check below and misplace the cut.
        let end = addr.checked_add(len).ok_or(ZxError::INVALID_ARGS)?;
        if self.touches_vdso_code(addr, end) {
            return Err(ZxError::ACCESS_DENIED);
        }
        // Allocation-free ring write (see `VmarInner::recent_unmaps`).
        free_area::hole_at(inner, addr);
        inner.recent_unmaps[inner.unmap_head] = (addr, len, why);
        inner.unmap_head = (inner.unmap_head + 1) % UNMAP_HISTORY;

        let begin = addr;
        // check partial overlapped sub-regions
        for vmar in inner.children.iter() {
            if vmar.partial_overlap(begin, end) {
                return Err(ZxError::INVALID_ARGS);
            }
        }
        // Touch only the mappings that actually overlap [begin, end) — an
        // O(k + log n) range query — instead of taking and rebuilding the whole
        // list on every unmap. Each overlapping mapping is removed first, then
        // `cut`; `cut`'s prefix case moves the start address, so the survivor is
        // reinserted under its (possibly new) key, and any split-off tail is
        // inserted at its own start. Non-overlap of the result guarantees no key
        // collision: at most one mapping straddles `end`, so at most one
        // reinsertion lands at `end`.
        // A hole in a mapping's middle leaves two: the split's `map_count >=
        // max`, before any cut. A trimmed edge Linux never refuses, past it too.
        let keys = Self::overlapping_keys(inner, begin, end);
        let hole = |k: &usize| *k < begin && inner.mappings[k].end_addr() > end;
        if keys.iter().any(hole) {
            inner.vm_size.room_for(1)?;
        }
        let mut new_maps = Vec::new();
        let mut windows = Vec::with_capacity(keys.len());
        for key in keys {
            let map = inner
                .remove_mapping(key)
                .expect("overlapping key must be present");
            windows.extend(map.cut_window(begin, end));
            match map.cut(begin, end) {
                Ok(Some(new)) => new_maps.push(new),
                Ok(None) => {}
                Err(err) => {
                    // Rollback of the `remove_mapping` above: the same map goes
                    // back under its original key (`cut` only fails on the split
                    // allocation, leaving `map` untouched). The size restored is
                    // one just subtracted, so the live total returns to a value
                    // it already held (at or below the peak) and the peak stays.
                    inner.note_grown(map.size());
                    inner.vm_size.mapped(1);
                    inner.mappings.insert(key, map);
                    return Err(err);
                }
            }
            if map.size() > 0 {
                inner.insert_mapping(map);
            }
        }
        for new in new_maps {
            inner.insert_mapping(new);
        }
        discard::release_cut_windows(windows);
        for vmar in core::mem::take(&mut inner.children) {
            if vmar.within(begin, end) {
                vmar.destroy_internal()?;
            } else {
                inner.children.push(vmar);
            }
        }
        Ok(())
    }

    /// Change protections on a subset of the region of memory in the containing
    /// address space.
    ///
    /// Zircon-style VMARs historically rejected ranges that overlap subregions,
    /// but Linux `mprotect()` routinely targets ranges that may span multiple
    /// mapped segments/sub-VMARs (e.g. PIE + vDSO layouts). So we treat a VMAR
    /// hierarchy as a single address space: protect any overlapping mappings
    /// in this VMAR and recurse into overlapping children.
    pub fn protect(&self, addr: usize, len: usize, flags: MMUFlags) -> ZxResult {
        if !page_aligned(addr) || !page_aligned(len) || len == 0 {
            return Err(ZxError::INVALID_ARGS);
        }
        let end_addr = addr.checked_add(len).ok_or(ZxError::INVALID_ARGS)?;
        if self.touches_vdso_code(addr, end_addr) {
            return Err(ZxError::ACCESS_DENIED);
        }

        // Collect work items under the VMAR lock, then apply without holding it.
        let (children, mappings) = {
            let mut guard = self.inner.lock();
            let inner = guard.as_mut().ok_or(ZxError::BAD_STATE)?;

            let children: Vec<_> = inner
                .children
                .iter()
                .filter(|child| child.end_addr() > addr && child.addr() < end_addr)
                .cloned()
                .collect();

            let mappings: Vec<_> = Self::mappings_in(inner, addr, end_addr).cloned().collect();

            // Ensure the range is fully covered by mappings and/or children.
            let covered_by_mappings: usize = mappings
                .iter()
                .map(|map| end_addr.min(map.end_addr()) - addr.max(map.addr()))
                .sum();
            let covered_by_children: usize = children
                .iter()
                .map(|child| end_addr.min(child.end_addr()) - addr.max(child.addr()))
                .sum();
            if covered_by_mappings + covered_by_children != len {
                return Err(ZxError::NOT_FOUND);
            }

            // Validate flags against mapping permissions (children validate themselves).
            if mappings
                .iter()
                .any(|map| !map.is_valid_mapping_flags(flags))
            {
                return Err(ZxError::ACCESS_DENIED);
            }

            (children, mappings)
        };

        // Apply to children first.
        for child in children {
            let begin = addr.max(child.addr());
            let end = end_addr.min(child.end_addr());
            if begin < end {
                child.protect(begin, end - begin, flags)?;
            }
        }

        // Apply to our own mappings.
        for map in mappings {
            let begin = addr.max(map.addr());
            let end = end_addr.min(map.end_addr());
            if begin < end {
                let start_index = pages(begin - map.addr());
                let end_index = pages(end - map.addr());
                map.protect(flags, start_index, end_index);
            }
        }

        Ok(())
    }

    /// `madvise(MADV_DONTNEED)` — discard the committed pages in `[addr, addr+len)`
    /// so the next access reads back as zero (anonymous) / re-reads from source
    /// (file-backed private).
    ///
    /// Page-table-walk zeroing is NOT enough: apk's mimalloc decommits an arena
    /// region (its PTEs get dropped / turned PROT_NONE) and reuses it later; the
    /// frame is still owned by the VMO, so the reuse fault hands that STALE frame
    /// back and mimalloc reads old bytes where it assumes fresh OS zeros, aborting
    /// with "corrupted free list entry". The fix is to zero those frames THROUGH
    /// THE VMO (`committed_paddr`), which reaches them regardless of PTE state,
    /// while leaving the mapping intact.
    pub fn madv_dontneed(&self, addr: VirtAddr, len: usize) {
        if !page_aligned(addr) || len == 0 {
            return;
        }
        let end = addr + len;
        let (mappings, children) = {
            let guard = self.inner.lock();
            let inner = match guard.as_ref() {
                Some(i) => i,
                None => return,
            };
            let m: Vec<_> = Self::mappings_in(inner, addr, end).cloned().collect();
            let c: Vec<_> = inner
                .children
                .iter()
                .filter(|ch| ch.end_addr() > addr && ch.addr() < end)
                .cloned()
                .collect();
            (m, c)
        };
        for map in mappings {
            map.dontneed(addr.max(map.addr()), end.min(map.end_addr()));
        }
        for child in children {
            let cb = addr.max(child.addr());
            let ce = end.min(child.end_addr());
            child.madv_dontneed(cb, ce - cb);
        }
    }

    /// Linux `mremap(2)`: resize the mapping containing `[old_addr, old_addr+old_len)`,
    /// moving it when necessary (and permitted via `may_move`) or to the exact
    /// address requested with `fixed` (MREMAP_FIXED). Returns the new base address.
    ///
    /// The whole old range must lie inside ONE existing mapping (Linux demands a
    /// single VMA and answers EFAULT otherwise → `ZxError::NOT_FOUND` here).
    /// Contents are preserved without copying in every path: the moved range is
    /// re-mapped from the SAME VmObject window (frames travel with the VMO), and
    /// growth beyond the VMO's tail is satisfied by an adjacent fresh anonymous
    /// demand-paged mapping that reads back as zero — exactly what mremap
    /// guarantees for grown anonymous memory. Keeping the VMO also keeps
    /// MAP_SHARED semantics: other mappers of the object still see the stores.
    ///
    /// All decisions and mutations happen under one take of the VMAR lock, so a
    /// concurrent mmap/munmap cannot claim the chosen target range in between
    /// (the userspace-visible atomicity mremap has on Linux via mmap_lock).
    pub fn remap(
        &self,
        old_addr: VirtAddr,
        old_len: usize,
        new_len: usize,
        may_move: bool,
        fixed: Option<VirtAddr>,
    ) -> ZxResult<VirtAddr> {
        self.remap_within(old_addr, old_len, new_len, may_move, fixed, 0, self.size)
    }

    /// [`remap`](Self::remap) with the same ceiling
    /// [`map_ext_within`](Self::map_ext_within) takes, for the same reason: a
    /// `mremap` that MAY MOVE picks a new address exactly the way `mmap`
    /// does, so without the ceiling it is the second way a 32-bit process
    /// ends up holding an address it cannot name. The floor (`min_offset`,
    /// `mmap_min_addr`) likewise: without it a move could land at 0.
    #[allow(clippy::too_many_arguments)]
    pub fn remap_within(
        &self,
        old_addr: VirtAddr,
        old_len: usize,
        new_len: usize,
        may_move: bool,
        fixed: Option<VirtAddr>,
        min_offset: usize,
        max_offset: usize,
    ) -> ZxResult<VirtAddr> {
        if !page_aligned(old_addr)
            || !page_aligned(old_len)
            || !page_aligned(new_len)
            || old_len == 0
            || new_len == 0
        {
            return Err(ZxError::INVALID_ARGS);
        }
        let old_end = old_addr.checked_add(old_len).ok_or(ZxError::INVALID_ARGS)?;
        if let Some(new_addr) = fixed {
            // MREMAP_FIXED: target must be aligned and must not overlap the old
            // range (Linux returns EINVAL for both).
            let new_end = new_addr.checked_add(new_len).ok_or(ZxError::INVALID_ARGS)?;
            if !page_aligned(new_addr) || new_addr < self.addr || new_end > self.end_addr() {
                return Err(ZxError::INVALID_ARGS);
            }
            // And under the caller's ceiling, with `ENOMEM` rather than
            // `EINVAL`: see [`map_ext_within`](Self::map_ext_within). The
            // in-region test above has already passed, so this is the case of
            // a target that exists but is out of the caller's reach.
            if new_end > self.addr + max_offset.min(self.size) {
                return Err(ZxError::NO_MEMORY);
            }
            if new_addr < old_end && old_addr < new_end {
                return Err(ZxError::INVALID_ARGS);
            }
        }

        let mut guard = self.inner.lock();
        let inner = guard.as_mut().ok_or(ZxError::BAD_STATE)?;

        // The old range must be fully covered by a single mapping at this level.
        let mapping = Self::mapping_containing(inner, old_addr).ok_or(ZxError::NOT_FOUND)?;
        let (map_addr, map_size, map_vmo_offset, moved_flags) = {
            let m = mapping.inner.lock();
            if old_end > m.end_addr() {
                return Err(ZxError::NOT_FOUND);
            }
            // Per-page flags of the moved window, so protection state applied by
            // an earlier mprotect over a sub-range survives the move.
            let first = (old_addr - m.addr) / PAGE_SIZE;
            let flags = m.flags.slice(first..first + pages(old_len));
            (m.addr, m.size, m.vmo_offset, flags)
        };
        let vmo = mapping.vmo.clone();
        let permissions = mapping.permissions;
        let vmo_off_old = map_vmo_offset + (old_addr - map_addr);
        let tail_flag = *moved_flags.last().unwrap();

        // How much of the new length the existing VMO can back from the old
        // window onward. For anonymous mappings the VMO ends with the mapping
        // (window == old_len); a shared file VMO may extend further, in which
        // case the grown part keeps showing file content like Linux does.
        // Saturating: a mapping may reach past its object's end (and a VMO
        // may shrink under one), and then the object backs none of it.
        let vmo_window = vmo.len().saturating_sub(vmo_off_old).min(new_len);

        if fixed.is_none() {
            // Shrink (or no-op): drop the tail in place. Linux never moves here.
            if new_len <= old_len {
                if new_len < old_len {
                    self.unmap_inner_why(
                        old_addr + new_len,
                        old_len - new_len,
                        inner,
                        "mremap_shrink",
                    )?;
                }
                return Ok(old_addr);
            }

            // Grow in place when the old range is the tail of its mapping and
            // the address space right after it is free.
            let delta = new_len - old_len;
            // The ceiling bounds the growth as well. Growing in place is the
            // third way a mapping ends up above what the caller can address:
            // a mapping that ends just under the ceiling would otherwise be
            // stretched straight through it without any address being chosen.
            // Linux bounds this the same way, in `vma_to_resize`.
            let in_place_ok = old_end == map_addr + map_size
                && old_end + delta <= self.end_addr()
                && old_end + delta <= self.addr + max_offset.min(self.size)
                && self.test_map(inner, old_end - self.addr, delta, PAGE_SIZE);
            if in_place_ok {
                if vmo_window < new_len {
                    inner.vm_size.room_for(1)?;
                }
                if vmo_window >= new_len {
                    // The VMO already covers the extension: stretch the mapping.
                    {
                        let mut m = mapping.inner.lock();
                        m.size += delta;
                        m.flags.extend_repeat(tail_flag, pages(delta));
                    }
                    // The mapping stayed in the map, so neither `insert_mapping`
                    // nor `remove_mapping` saw this growth: account for it here.
                    inner.note_grown(delta);
                } else {
                    // Anonymous tail, demand-paged: zero on first touch.
                    let tail_vmo = discard::paged_like(&mapping.vmo, pages(delta));
                    let tail = VmMapping::new(
                        old_end,
                        delta,
                        tail_vmo,
                        0,
                        permissions,
                        tail_flag,
                        self.page_table.clone(),
                    );
                    inner.insert_mapping(tail);
                }
                return Ok(old_addr);
            }

            if !may_move {
                return Err(ZxError::NO_MEMORY);
            }
        }

        // Move: reserve the target range, re-map the same VMO window there, add
        // an anonymous tail for growth past the VMO, then drop the old range.
        // Room for all three first, as `mremap` asks `map_count` for 3.
        inner.vm_size.room_for(3)?;
        let target_offset = match fixed {
            Some(new_addr) => {
                // MREMAP_FIXED unmaps whatever occupied the target, like MAP_FIXED.
                self.unmap_inner_why(new_addr, new_len, inner, "mremap_fixed_target")?;
                let offset = new_addr
                    .checked_sub(self.addr)
                    .ok_or(ZxError::INVALID_ARGS)?;
                if !self.test_map(inner, offset, new_len, PAGE_SIZE) {
                    return Err(ZxError::NO_MEMORY);
                }
                offset
            }
            None => {
                self.determine_offset(inner, None, new_len, PAGE_SIZE, min_offset, max_offset)?
            }
        };
        let new_addr = self.addr + target_offset;

        let moved = VmMapping::new(
            new_addr,
            vmo_window,
            vmo,
            vmo_off_old,
            permissions,
            tail_flag,
            self.page_table.clone(),
        );
        {
            // Preserve the per-page protection state of the moved window; pages
            // the VMO backs beyond the old window (file growth) take the tail's.
            // A FIXED shrink moves FEWER pages than the old range had, so the
            // vector is first cut down to the window before padding it out.
            let mut m = moved.inner.lock();
            let window_pages = pages(vmo_window);
            let extra = window_pages.saturating_sub(moved_flags.len());
            m.flags = moved_flags;
            m.flags.truncate(window_pages);
            m.flags.extend_repeat(tail_flag, extra);
        }
        // Install PTEs for the frames that already exist so the caller's
        // immediately-following accesses (memcpy into a realloc'd buffer) do not
        // pay one page fault each; untouched pages keep demand-faulting exactly
        // like they did at the old address. Same approach as the fork path.
        moved.map_committed()?;
        let source = moved.vmo.clone();
        // An empty window is no mapping: inserted, the tail below would
        // replace it under the same key and the map count keep both.
        if vmo_window > 0 {
            inner.insert_mapping(moved);
        }
        if vmo_window < new_len {
            let tail_vmo = discard::paged_like(&source, pages(new_len - vmo_window));
            let tail = VmMapping::new(
                new_addr + vmo_window,
                new_len - vmo_window,
                tail_vmo,
                0,
                permissions,
                tail_flag,
                self.page_table.clone(),
            );
            inner.insert_mapping(tail);
        }
        self.unmap_inner_why(old_addr, old_len, inner, "mremap_move_old")?;
        Ok(new_addr)
    }

    /// Snapshot every live mapping in this VMAR tree, sorted by start address —
    /// the data `/proc/<pid>/maps` renders. For the kernel's own callers; what
    /// a process asks for goes through [`try_mappings_dump`](Self::try_mappings_dump).
    pub fn mappings_dump(&self) -> Vec<MappingDump> {
        self.try_mappings_dump()
            .expect("mappings_dump: kernel heap full")
    }

    /// [`mappings_dump`](Self::mappings_dump), `None` when the heap cannot hold
    /// it. A process picks the row count (its mappings) and the name lengths
    /// (file paths): 100k maps of a 4000-byte path were ~800 MiB asked
    /// infallibly by one read of `/proc/self/maps`, a kernel panic.
    pub fn try_mappings_dump(&self) -> Option<Vec<MappingDump>> {
        let mut out = Vec::new();
        self.collect_mappings(&mut out).ok()?;
        out.sort_by_key(|m| m.start);
        Some(out)
    }

    fn collect_mappings(&self, out: &mut Vec<MappingDump>) -> Result<(), ()> {
        let children: Vec<_> = {
            let guard = self.inner.lock();
            let inner = match guard.as_ref() {
                Some(i) => i,
                None => return Ok(()),
            };
            for map in inner.mappings.values() {
                let m = map.inner.lock();
                if m.size == 0 {
                    continue;
                }
                // ONE ROW PER RUN OF UNIFORM PROTECTION -- a Linux VMA. This
                // kernel keeps per-page flags inside a single mapping, and the
                // dump used to report the whole mapping with the flags of its
                // FIRST page. That is wrong for every mapping a partial
                // `mprotect` has touched, and musl builds each thread stack
                // exactly that way: one `mmap(PROT_NONE)`, then `mprotect` to
                // read-write of everything above the guard page at the bottom.
                // So a thread stack read as NOT WRITABLE, and the signal-frame
                // check in the loader refused to deliver a signal to any
                // thread but the first -- `seteuid` in a threaded musl program
                // (musl stops every other thread with SIGRT34 to do it) killed
                // the process with a forced SIGSEGV. `/proc/<pid>/maps` was
                // reporting the same wrong permissions.
                let file_base = m.vmo_offset + map.vmo.file_offset();
                // `MAP_SHARED`, which is what the `s` of the perms column
                // says in Linux (`VM_MAYSHARE`). It was "more than one
                // mapper", so a shared mapping read `p` until the process
                // forked, and a private one that an `munmap` cut in two
                // (two mappings of one object) read `s`.
                let shared = map.vmo.is_share_on_fork();
                let vmo_id = map.vmo.id();
                let name = map.vmo.name();
                for (page, pages, flags) in m.flags.runs() {
                    let offset = page * PAGE_SIZE;
                    let start = m.addr + offset;
                    out.try_reserve(1).map_err(drop)?;
                    let mut row_name = alloc::string::String::new();
                    row_name.try_reserve_exact(name.len()).map_err(drop)?;
                    row_name.push_str(&name);
                    out.push(MappingDump {
                        start,
                        end: start + pages * PAGE_SIZE,
                        flags,
                        vmo_offset: m.vmo_offset + offset,
                        file_offset: file_base + offset,
                        shared,
                        vmo_id,
                        name: row_name,
                    });
                }
            }
            inner.children.to_vec()
        };
        for child in children {
            child.collect_mappings(out)?;
        }
        Ok(())
    }

    /// Unmap all mappings within the VMAR, and destroy all sub-regions of the region.
    pub fn destroy(self: &Arc<Self>) -> ZxResult {
        self.forget_top_down();
        self.destroy_internal()?;
        // remove from parent
        if let Some(parent) = &self.parent {
            let mut guard = parent.inner.lock();
            let inner = guard.as_mut().unwrap();
            inner.children.retain(|vmar| !Arc::ptr_eq(self, vmar));
            free_area::hole_at(inner, self.addr);
        }
        Ok(())
    }

    /// Destroy but do not remove self from parent.
    fn destroy_internal(&self) -> ZxResult {
        let (children, mappings) = {
            let mut guard = self.inner.lock();
            let inner = guard.as_mut().ok_or(ZxError::BAD_STATE)?;
            let children: Vec<_> = core::mem::take(&mut inner.children);
            let mappings = inner.take_mappings();
            *guard = None;
            (children, mappings)
        };
        self.destroy_taken_subtree(children, mappings);
        Ok(())
    }

    /// Unmap all mappings and destroy all sub-regions of VMAR.
    ///
    /// The VMAR spinlock is an IRQ-off ticket lock. Holding it across
    /// `mappings.clear()` used to run every `VmMapping::drop` → `unmap_cont` →
    /// synchronous TLB shootdown with interrupts disabled — the exact convoy
    /// that panics on glxgears window-close (`DIAG: shootdown starvation`).
    /// Drain the tree under the lock, then unmap with a single gathered
    /// shootdown after the lock is gone.
    ///
    /// This is `execve`'s path on the reused address space (the root is kept
    /// alive — [`destroy`](Self::destroy) is the permanent teardown), so once
    /// the subtree is empty the `VmPeak:` high-water resets to the live total:
    /// Linux's new image gets a fresh `mm` whose peak starts over.
    pub fn clear(&self) -> ZxResult {
        let (children, mappings) = {
            let mut guard = self.inner.lock();
            let inner = guard.as_mut().ok_or(ZxError::BAD_STATE)?;
            let children: Vec<_> = core::mem::take(&mut inner.children);
            let mappings = inner.take_mappings();
            (children, mappings)
        };
        self.destroy_taken_subtree(children, mappings);
        // Tree emptied; reset the peaks to the live totals for the next image.
        if let Some(inner) = self.inner.lock().as_ref() {
            inner.vm_size.reset_peak_to_live();
        }
        self.page_table.lock().restart_resident_peak();
        Ok(())
    }

    fn destroy_taken_subtree(
        &self,
        children: Vec<Arc<VmAddressRegion>>,
        mappings: BTreeMap<VirtAddr, Arc<VmMapping>>,
    ) {
        for vmar in children {
            let _ = vmar.destroy_internal();
        }
        self.unmap_taken_mappings(mappings);
    }

    /// Unmap `mappings` with one gathered remote TLB flush, without holding
    /// the VMAR lock. Marks each mapping size=0 so `Drop` does not shoot down
    /// again. The flush itself runs with no IRQ-off lock held.
    fn unmap_taken_mappings(&self, mappings: BTreeMap<VirtAddr, Arc<VmMapping>>) {
        if mappings.is_empty() {
            return;
        }
        let ranges: Vec<(VirtAddr, usize)> = mappings
            .values()
            .map(|m| {
                let inner = m.inner.lock();
                (inner.addr, inner.size)
            })
            .filter(|(_, size)| *size != 0)
            .collect();
        let owed = if !ranges.is_empty() {
            let mut pt = self.page_table.lock();
            pt.set_gather(true);
            for (addr, size) in ranges {
                let _ = pt.unmap_cont(addr, size);
            }
            pt.set_gather(false)
        } else {
            false
        };
        if owed {
            // `table_phys` takes the lock only to read the root; the ack-wait
            // below must not run under it (or the VMAR lock).
            let root = self.page_table.lock().table_phys();
            kernel_hal::remote_flush_tlb_aspace(None, Some(root));
        }
        for m in mappings.values() {
            let mut inner = m.inner.lock();
            inner.size = 0;
        }
        drop(mappings);
    }

    /// Give back the page-table pages of this address space's user half.
    ///
    /// For the final teardown only, after [`clear`](Self::clear) has unmapped
    /// everything: the tables would otherwise stay until the page table itself
    /// is dropped, which is when the process is reaped -- so a zombie kept them
    /// for as long as its parent did not wait. The frames are dropped only
    /// after the shootdown, so no CPU can still walk into a table that has
    /// been handed to someone else. A later mapping (nothing makes one in a
    /// dead address space, but nothing forbids it) builds fresh tables.
    pub fn release_page_tables(&self) {
        let (tables, root) = {
            let mut pt = self.page_table.lock();
            (pt.take_user_tables(), pt.table_phys())
        };
        if tables.is_empty() {
            return;
        }
        // Not under the page-table lock, for the reason `unmap_taken_mappings`
        // gives: the ack-wait must not run with an IRQ-off lock held.
        // Table pages are freed next, so an idle CPU that keeps this table
        // loaded is interrupted too, not left to flush when it wakes.
        kernel_hal::remote_flush_tlb_aspace_tables_freed(None, Some(root));
        drop(tables);
    }

    /// Get physical address of the underlying page table.
    pub fn table_phys(&self) -> PhysAddr {
        self.page_table.lock().table_phys()
    }

    /// The underlying page table itself, for a CPU that keeps it loaded
    /// and must keep it from being freed meanwhile (see
    /// `kernel_hal::vm::pin_user_root`).
    #[cfg(target_os = "none")]
    pub(crate) fn page_table(&self) -> Arc<Mutex<dyn GenericPageTable>> {
        self.page_table.clone()
    }

    /// Get start address of this VMAR.
    pub fn addr(&self) -> usize {
        self.addr
    }

    /// Whether this VMAR is dead.
    pub fn is_dead(&self) -> bool {
        self.inner.lock().is_none()
    }

    /// Whether this VMAR is alive.
    pub fn is_alive(&self) -> bool {
        !self.is_dead()
    }

    /// Get flags of vaddr
    pub fn get_vaddr_flags(&self, vaddr: usize) -> PagingResult<MMUFlags> {
        let guard = self.inner.lock();
        let inner = guard.as_ref().ok_or(PagingError::NotMapped)?;
        if !self.contains(vaddr) {
            return Err(PagingError::NotMapped);
        }
        if let Some(child) = inner.children.iter().find(|ch| ch.contains(vaddr)) {
            return child.get_vaddr_flags(vaddr);
        }
        if let Some(mapping) = Self::mapping_containing(inner, vaddr) {
            return mapping.query_vaddr(vaddr).map(|(_, flags, _)| flags);
        }
        Err(PagingError::NoMemory)
    }

    /// The mapping in THIS region that contains `vaddr`, in O(log n).
    ///
    /// Mappings are keyed by start address and never overlap, so the only
    /// candidate is the one with the greatest start `<= vaddr`; it contains
    /// `vaddr` iff its end is above `vaddr`. Children are not consulted here —
    /// callers walk the child tree separately.
    fn mapping_containing(inner: &VmarInner, vaddr: VirtAddr) -> Option<Arc<VmMapping>> {
        inner
            .mappings
            .range(..=vaddr)
            .next_back()
            .filter(|(_, m)| m.contains(vaddr))
            .map(|(_, m)| m.clone())
    }

    /// Whether any mapping in THIS region overlaps `[begin, end)`, in O(log n)
    /// plus the (tiny) number of mappings that actually straddle the range.
    ///
    /// Because mappings are non-overlapping, the only one that can start at or
    /// before `begin` yet reach into the range is the entry at-or-before
    /// `begin`; every other overlapper starts within `[begin, end)`. Walk from
    /// that lower bound and stop at the first true overlap.
    fn any_mapping_overlaps(inner: &VmarInner, begin: VirtAddr, end: VirtAddr) -> bool {
        let lower = inner
            .mappings
            .range(..=begin)
            .next_back()
            .map(|(k, _)| *k)
            .unwrap_or(begin);
        inner
            .mappings
            .range(lower..end)
            .any(|(_, m)| m.end_addr() > begin)
    }

    /// Start-address keys of every mapping in THIS region overlapping
    /// `[begin, end)` (same reasoning as [`any_mapping_overlaps`]). Returned as
    /// keys, not clones, because the caller removes them from the map before
    /// cutting — `cut` can change a mapping's start address, which would leave a
    /// stale key behind if it were not removed first.
    fn overlapping_keys(inner: &VmarInner, begin: VirtAddr, end: VirtAddr) -> Vec<VirtAddr> {
        let lower = inner
            .mappings
            .range(..=begin)
            .next_back()
            .map(|(k, _)| *k)
            .unwrap_or(begin);
        inner
            .mappings
            .range(lower..end)
            .filter(|(_, m)| m.end_addr() > begin)
            .map(|(k, _)| *k)
            .collect()
    }

    /// Get the requested flags of the mapping containing `vaddr`.
    ///
    /// Unlike `get_vaddr_flags`, this does not require a lazily committed page
    /// to have reached the hardware page table already.
    pub fn get_mapping_flags(&self, vaddr: usize) -> PagingResult<MMUFlags> {
        let guard = self.inner.lock();
        let inner = guard.as_ref().ok_or(PagingError::NotMapped)?;
        if !self.contains(vaddr) {
            return Err(PagingError::NotMapped);
        }
        if let Some(child) = inner.children.iter().find(|child| child.contains(vaddr)) {
            return child.get_mapping_flags(vaddr);
        }
        if let Some(mapping) = Self::mapping_containing(inner, vaddr) {
            let mapping_inner = mapping.inner.lock();
            let page = (vaddr - mapping_inner.addr) / PAGE_SIZE;
            return mapping_inner
                .flags
                .get(page)
                .copied()
                .ok_or(PagingError::NotMapped);
        }
        Err(PagingError::NoMemory)
    }

    /// Whether a user mapping covers `[addr, addr + len)` from end to end.
    ///
    /// **Both ends being mapped does not mean the range is.** The obvious
    /// two-lookup check -- `find_mapping(addr)` and `find_mapping(end)` -- says
    /// yes for a range whose two halves sit in different mappings with an
    /// unmapped hole between them, and a process's address space is full of
    /// exactly that shape: every library, heap and stack with a gap after it. A
    /// syscall whose buffer spans such a gap then gets a green light, and the
    /// kernel takes a page fault it has no fixup for, which is the machine.
    ///
    /// So this walks **mappings**, not pages: one lookup per mapping the range
    /// touches, which for the overwhelmingly common single-mapping buffer is
    /// one lookup -- cheaper than the two-lookup version it replaces.
    ///
    /// It is about MAPPINGS and not about present pages, so demand paging keeps
    /// working: a mapped-but-uncommitted range answers `true` and faults in as
    /// usual. It says nothing about permissions either; for that ask
    /// [`Self::check_user_range`].
    pub fn range_is_mapped(&self, addr: usize, len: usize) -> bool {
        if len == 0 {
            // No byte is touched, so no mapping is needed. This is what a
            // zero-length `read`/`write` relies on.
            return true;
        }
        // A length that wraps the address space names no range at all. Refusing
        // is the only safe answer: this is a bounds check, and an overflow that
        // answers "fine" is the one failure mode it must not have.
        let Some(end) = addr.checked_add(len - 1) else {
            return false;
        };
        let mut at = addr;
        loop {
            let Some(mapping) = self.find_mapping(at) else {
                return false;
            };
            let mapping_end = mapping.inner.lock().end_addr();
            if mapping_end > end {
                return true;
            }
            if mapping_end <= at {
                // A mapping that does not contain the address it was found for
                // would make this loop spin for ever. It cannot happen, and a
                // refusal is the right answer if it ever does.
                return false;
            }
            // Continue from the first byte the mapping does not cover: the next
            // mapping must start exactly there, or there is a hole.
            at = mapping_end;
        }
    }

    /// [`Self::range_is_mapped`], and every page of the range allows `access`
    /// the way a fault on it would be asked: `VmMapping::handle_page_fault`
    /// refuses a page whose flags do not grant the access ([`fault_grants`]:
    /// a writable page may be read), so this does too.
    ///
    /// For a copy to or from user memory, which faults like the user would
    /// and has no fixup when the mapping refuses: a `PROT_NONE` page read, or
    /// a `PROT_READ` one written, was a kernel page fault, and with a lock
    /// held, the machine. Walked by mapping and then by run of uniform flags,
    /// so a buffer in one mapping with one protection is one lookup and one
    /// run, as for [`Self::range_is_mapped`]. Like it, it asks about
    /// mappings and not about present pages: an uncommitted page of a
    /// writable mapping, or one shared copy-on-write, answers `true` and
    /// faults in as usual.
    pub fn range_allows(&self, addr: usize, len: usize, access: MMUFlags) -> bool {
        if len == 0 {
            return true;
        }
        let Some(end) = addr.checked_add(len - 1) else {
            return false;
        };
        if let Some(answer) = self.range_allows_in_one(addr, end, access) {
            return answer;
        }
        let mut at = addr;
        loop {
            let Some(mapping) = self.find_mapping(at) else {
                return false;
            };
            let inner = mapping.inner.lock();
            let mapping_end = inner.end_addr();
            if mapping_end <= at || at < inner.addr {
                // Not the mapping it was found for: refuse, as above.
                return false;
            }
            let first = (at - inner.addr) / PAGE_SIZE;
            let last = (end.min(mapping_end - 1) - inner.addr) / PAGE_SIZE;
            if Self::runs_refuse(&inner, first, last, access) {
                return false;
            }
            if mapping_end > end {
                return true;
            }
            at = mapping_end;
        }
    }

    /// Does any page from `first` to `last` of this mapping refuse `access`?
    ///
    /// Every run of flags that meets those pages is looked at. The runs come
    /// in order, so none after the last page is.
    fn runs_refuse(inner: &VmMappingInner, first: usize, last: usize, access: MMUFlags) -> bool {
        inner
            .flags
            .runs()
            .take_while(|&(start, _, _)| start <= last)
            .any(|(start, count, flags)| {
                first < start + count && !fault_grants(flags).contains(access)
            })
    }

    /// [`Self::range_allows`] for the range a copy to or from a program
    /// nearly always names: `addr..=end` inside one mapping of this very
    /// region. `None` when it is anything else (a child region, a hole, two
    /// mappings), which the walk in `range_allows` answers.
    ///
    /// The walk takes this region's lock to find the mapping, the mapping's
    /// to ask whether it holds the address, and the mapping's again to read
    /// its end and flags, and it clones the mapping's `Arc` to carry it from
    /// one to the next. Every system call that reads or writes user memory
    /// pays that, several times over for a call with several pointers. Here
    /// each lock is taken once and nothing is cloned. The order (region,
    /// then mapping) is the one `mapping_containing` already takes them in.
    fn range_allows_in_one(&self, addr: usize, end: usize, access: MMUFlags) -> Option<bool> {
        let guard = self.inner.lock();
        let inner = guard.as_ref()?;
        let (_, mapping) = inner.mappings.range(..=addr).next_back()?;
        let mapping = mapping.inner.lock();
        if mapping.addr > addr || end >= mapping.end_addr() {
            return None;
        }
        let first = (addr - mapping.addr) / PAGE_SIZE;
        let last = (end - mapping.addr) / PAGE_SIZE;
        Some(!Self::runs_refuse(&mapping, first, last, access))
    }

    /// Validate that a complete user address range is mapped with `access` permissions.
    pub fn check_user_range(&self, addr: usize, len: usize, access: MMUFlags) -> ZxResult {
        if len == 0 {
            return Ok(());
        }
        let end = addr.checked_add(len - 1).ok_or(ZxError::NOT_FOUND)?;
        let mut page = addr & !(PAGE_SIZE - 1);
        let end_page = end & !(PAGE_SIZE - 1);
        loop {
            let flags = self
                .get_mapping_flags(page.max(addr))
                .map_err(|_| ZxError::NOT_FOUND)?;
            if !flags.contains(MMUFlags::USER) {
                return Err(ZxError::NOT_FOUND);
            }
            if !flags.contains(access) {
                return Err(ZxError::ACCESS_DENIED);
            }
            if page >= end_page {
                break;
            }
            page = page.checked_add(PAGE_SIZE).ok_or(ZxError::NOT_FOUND)?;
        }
        Ok(())
    }

    /// Determine final address with given input `offset` and `len`.
    /// `min_offset` floors kernel-chosen (non-fixed) placement only; explicit
    /// `offset` requests are unaffected. See the comment in the else-branch.
    fn determine_offset(
        &self,
        inner: &VmarInner,
        offset: Option<usize>,
        len: usize,
        align: usize,
        min_offset: usize,
        max_offset: usize,
    ) -> ZxResult<VirtAddr> {
        // The alignment is the BASE's, not the length's: `zx_vmar_allocate`
        // with `ZX_VM_ALIGN_1MB` asks for a region that starts on a megabyte,
        // and says nothing about how long it is. Requiring the length to be a
        // multiple of it too refused every such request whose size was not,
        // and the length is only ever page-aligned by the callers below. It is
        // not used as an alignment anywhere in the search: `find_free_area`
        // aligns candidate bases and measures `len` in bytes.
        if !page_aligned(len) {
            Err(ZxError::INVALID_ARGS)
        } else if let Some(offset) = offset {
            // The ceiling first, and with its own errno: a placement that is
            // aligned and free but ABOVE what the caller may address is
            // `ENOMEM` in Linux, not `EINVAL`. See
            // [`map_ext_within`](Self::map_ext_within).
            if offset
                .checked_add(len)
                .is_none_or(|end| end > max_offset.min(self.size))
                && offset.checked_add(len).is_some_and(|end| end <= self.size)
            {
                return Err(ZxError::NO_MEMORY);
            }
            if check_aligned(offset, align) && self.test_map(inner, offset, len, align) {
                Ok(offset)
            } else {
                Err(ZxError::INVALID_ARGS)
            }
        } else if len > self.size {
            Err(ZxError::INVALID_ARGS)
        } else {
            // `min_offset` is a floor for kernel-chosen placement, used by the
            // Linux mmap path to enforce `mmap_min_addr` (see `map_ext`). It
            // MUST stay 0 for every other caller: the ELF loader's app
            // sub-VMAR (`allocate(None, ...)`) relies on landing at offset 0 —
            // a non-PIE binary's segments carry absolute vaddrs (0x400000+),
            // and floor-shifting that sub-VMAR shifts the whole image and
            // SIGSEGVs every process (observed when the floor was mistakenly
            // applied here globally).
            let floor = min_offset.next_multiple_of(align.max(1));
            top_down::place(self, inner, floor, len, align, max_offset)
                .or_else(|| self.find_free_area(inner, floor, len, align, max_offset))
                .ok_or(ZxError::NO_MEMORY)
        }
    }

    /// Whether every page of `[addr, addr + len)` is free of mappings and of
    /// sub-regions.
    ///
    /// `MAP_FIXED_NOREPLACE` is the caller that needs this: it asks for a
    /// mapping at exactly one address, and must answer `EEXIST` rather than
    /// replace what is there or quietly land somewhere else.
    /// [`Vmar::map_ext_min`] already refuses an occupied explicit offset, but
    /// it reports `INVALID_ARGS` for that and for a misaligned or
    /// out-of-bounds one alike, and those are three different answers to
    /// userspace.
    ///
    /// A range outside this VMAR, or one that is empty or not page-aligned,
    /// is not free: there is no address there to give out.
    pub fn range_is_free(&self, addr: VirtAddr, len: usize) -> bool {
        if len == 0 || !page_aligned(addr) || !page_aligned(len) {
            return false;
        }
        let Some(offset) = addr.checked_sub(self.addr) else {
            return false;
        };
        if offset.checked_add(len).is_none_or(|end| end > self.size) {
            return false;
        }
        let guard = self.inner.lock();
        let Some(inner) = guard.as_ref() else {
            return false; // destroyed
        };
        self.test_map(inner, offset, len, PAGE_SIZE)
    }

    /// Test if can create a new mapping at `offset` with `len`.
    fn test_map(&self, inner: &VmarInner, offset: usize, len: usize, align: usize) -> bool {
        debug_assert!(check_aligned(offset, align));
        debug_assert!(page_aligned(len));
        // Checked: `offset` and `len` come from userspace (a MAP_FIXED or
        // shmat address minus the VMAR base), and a wrapped `end` below
        // `begin` used to reach `BTreeMap::range` and panic the kernel.
        // Found by tools/sysfuzz: `shmat(id, 0xfffffffffffffff5, SHM_RND)`.
        let Some(rel_end) = offset.checked_add(len).filter(|&e| e <= self.size) else {
            return false;
        };
        let begin = self.addr + offset;
        let end = self.addr + rel_end;
        // Children are few (the ELF loader creates a handful of sub-VMARs), so a
        // linear scan of them is fine; the mapping check that used to dominate is
        // now an O(log n) range probe.
        if inner.children.iter().any(|vmar| vmar.overlap(begin, end)) {
            return false;
        }
        if Self::any_mapping_overlaps(inner, begin, end) {
            return false;
        }
        true
    }

    /// Get the end address (base + size) of this VMAR.
    pub fn end_addr(&self) -> VirtAddr {
        self.addr + self.size
    }

    /// The first address a thread of this address space may never run at:
    /// the smallest power of two at or past the region's end.
    ///
    /// Zircon bounds a thread's instruction pointer by the canonical user
    /// half of the address space; the core tests compute that bound from the
    /// root VMAR as `bit_ceil(base + len)` (`X86LowestNonCanonicalAddr`),
    /// which is the same number there. On this kernel a hosted process gets
    /// a window out of the host's address space, whose end is no power of
    /// two, so the bound is drawn the way the tests draw it: a thread set to
    /// run just below it faults when it gets there, and that is Zircon's
    /// behaviour too for the pages of the user half nobody mapped.
    pub fn user_limit(&self) -> VirtAddr {
        self.end_addr().next_power_of_two()
    }

    fn overlap(&self, begin: VirtAddr, end: VirtAddr) -> bool {
        !(self.addr >= end || self.end_addr() <= begin)
    }

    fn within(&self, begin: VirtAddr, end: VirtAddr) -> bool {
        begin <= self.addr && self.end_addr() <= end
    }

    fn partial_overlap(&self, begin: VirtAddr, end: VirtAddr) -> bool {
        self.overlap(begin, end) && !self.within(begin, end)
    }

    /// return true if vmar contains vaddr, or return false.
    pub fn contains(&self, vaddr: VirtAddr) -> bool {
        self.addr <= vaddr && vaddr < self.end_addr()
    }

    /// Get information of this VmAddressRegion
    pub fn get_info(&self) -> VmarInfo {
        // pub fn get_info(&self, va: usize) -> VmarInfo {
        // let _r = self.page_table.lock().query(va);
        VmarInfo {
            base: self.addr(),
            len: self.size,
            // pg_token: self.page_table.lock().table_phys(),
        }
    }

    /// Get VmarFlags of this VMAR.
    pub fn get_flags(&self) -> VmarFlags {
        self.flags
    }

    /// Get base address of vdso.
    pub fn vdso_base_addr(&self) -> Option<usize> {
        let guard = self.inner.lock();
        let inner = guard.as_ref()?;
        for map in inner.mappings.values() {
            if map.vmo.name().starts_with("vdso") && map.inner.lock().vmo_offset == 0x7000 {
                return Some(map.addr());
            }
        }
        for vmar in inner.children.iter() {
            if let Some(addr) = vmar.vdso_base_addr() {
                return Some(addr);
            }
        }
        None
    }

    /// Handle page fault happened on this VMAR.
    ///
    /// The fault virtual address is `vaddr` and the reason is in `flags`.
    pub fn handle_page_fault(&self, vaddr: VirtAddr, flags: MMUFlags) -> ZxResult {
        // Resolve the owning child sub-VMAR / mapping UNDER the lock, then
        // release the lock BEFORE doing the actual fault work.
        //
        // `self.inner` is an IRQ-disabling spinlock. `mapping.handle_page_fault`
        // demand-pages from disk (commit_page -> FrameFiller -> block device),
        // and with fault-around it commits up to 16 pages per fault. Holding
        // this lock across all of that keeps interrupts OFF for the entire
        // multi-page (polled) disk-read window — starving the timer, scheduler
        // and input for as long as the paging takes. On a real polled-AHCI disk
        // a compositor's clients (swaybg/foot) paging in tens of MiB of
        // libraries then presents as a full-machine hang. Dropping the lock
        // first bounds the interrupts-off window to a single page read, with
        // the CPU able to service interrupts between reads.
        //
        // The child/mapping are reference-counted (`Arc`); cloning them keeps
        // them alive if a concurrent VMAR edit removes them from the list, and
        // the actual page-table update is serialized by the mapping's own
        // page-table lock, so releasing the VMAR lock here is safe.
        //
        // Prefer a child sub-VMAR that owns this address — but if the child can
        // NOT resolve the fault (no mapping there), fall through to this VMAR's
        // own mappings instead of returning the child's NOT_FOUND. A mapping
        // placed in the parent must not be shadowed into a spurious SIGSEGV just
        // because some child sub-region's address *range* happens to cover
        // `vaddr` while owning no mapping for it.
        let (child, mapping) = {
            let guard = self.inner.lock();
            let inner = guard.as_ref().ok_or(ZxError::NOT_FOUND)?; // Destroyed: maps nothing.
            if !self.contains(vaddr) {
                return Err(ZxError::NOT_FOUND);
            }
            let child = inner.children.iter().find(|ch| ch.contains(vaddr)).cloned();
            // O(log n) point lookup. The old linear scan grew a move-to-front
            // hit cache to stay fast under a desktop's hundreds of mappings; the
            // tree makes the repeat fault O(log n) with no cache and no mutation.
            let mapping = Self::mapping_containing(inner, vaddr);
            (child, mapping)
        };
        if let Some(child) = child {
            match child.handle_page_fault(vaddr, flags) {
                Err(ZxError::NOT_FOUND) => {}
                res => return res,
            }
        }
        if let Some(mapping) = mapping {
            return mapping.handle_page_fault(vaddr, flags);
        }
        Err(ZxError::NOT_FOUND)
    }

    /// Log every mapping whose range comes within `window` bytes of `vaddr`.
    ///
    /// Diagnostic for the open "malloc returned unmapped memory" bug: a
    /// user fault answered NOT_FOUND proves no VmMapping covers the address,
    /// but not WHY. The neighbours discriminate the two candidates outright:
    ///   * a mapping that ENDS just below `vaddr` (or starts just above)
    ///     means a region was created too short, or was cut back;
    ///   * no mapping anywhere near means the address was never mapped at
    ///     all, i.e. mmap handed back a range it did not install.
    pub fn dump_near(&self, vaddr: VirtAddr, window: usize) {
        // Integrity sweep first. Several kernel objects have been found with
        // their type identity overwritten (a Process ext that will not
        // downcast; an Arc<Thread> in Process::threads whose downcast_arc
        // unwrap panics), so the VmMapping list is a prime candidate for the
        // same damage -- and a corrupted addr/size is exactly how a live
        // region would stop covering an address userspace still holds. Report
        // any mapping that breaks an invariant it cannot legally break.
        let mut bad = 0usize;
        let mut total = 0usize;
        self.for_each_mapping(&mut |map| {
            let inner = map.inner.lock();
            total += 1;
            let unaligned = !page_aligned(inner.addr) || !page_aligned(inner.size);
            let empty = inner.size == 0;
            // User mappings must live below the kernel half.
            let kernel_range = inner.addr as u64 >= KERNEL_ASPACE_BASE;
            let overflows = inner.addr.checked_add(inner.size).is_none();
            // flags is per page: its length must match the size.
            let flags_mismatch = !empty && inner.flags.len() != pages(inner.size);
            if unaligned || empty || kernel_range || overflows || flags_mismatch {
                bad += 1;
                error!(
                    "[vmar-corrupt] mapping [{:#x}, +{:#x}) vmo_offset={:#x} flags_len={} \
                     pages={} -- unaligned={} empty={} kernel_range={} overflows={} \
                     flags_mismatch={}",
                    inner.addr,
                    inner.size,
                    inner.vmo_offset,
                    inner.flags.len(),
                    pages(inner.size),
                    unaligned,
                    empty,
                    kernel_range,
                    overflows,
                    flags_mismatch,
                );
            }
        });
        if bad > 0 {
            error!(
                "[vmar-corrupt] {} of {} mappings are structurally invalid -- the VMAR \
                 itself is damaged, not just this address",
                bad, total
            );
        }

        // Who removed this address? Neither [mmap-lost] nor [vmar-corrupt]
        // fires on the crashing boot, so the range WAS installed correctly and
        // the mappings are sound -- something unmapped it afterwards. Print any
        // recorded unmap that covered the faulting address, newest last.
        {
            let guard = self.inner.lock();
            if let Some(inner) = guard.as_ref() {
                let mut hit = false;
                let mut used = 0usize;
                for (a, l, why) in inner.recent_unmaps.iter() {
                    // Unwritten slots are the (0, 0, "") default; skip them.
                    if *l == 0 {
                        continue;
                    }
                    used += 1;
                    if vaddr >= *a && vaddr < a + l {
                        error!(
                            "[vmar-unmapped-by] {:#x}: removed by {} of [{:#x}, {:#x})",
                            vaddr,
                            why,
                            a,
                            a + l
                        );
                        hit = true;
                    }
                }
                if !hit && used > 0 {
                    let prev =
                        inner.recent_unmaps[(inner.unmap_head + UNMAP_HISTORY - 1) % UNMAP_HISTORY];
                    error!(
                        "[vmar-unmapped-by] {:#x}: NOT covered by any of the last {} unmaps \
                         (most recent: [{:#x}, +{:#x}) by {})",
                        vaddr, used, prev.0, prev.1, prev.2,
                    );
                }
            }
        }

        let lo = vaddr.saturating_sub(window);
        let hi = vaddr.saturating_add(window);
        let mut n = 0usize;
        self.for_each_mapping(&mut |map| {
            let inner = map.inner.lock();
            if inner.end_addr() > lo && inner.addr < hi {
                error!(
                    "[vmar-near] {:#x}: mapping [{:#x}, {:#x}) size={:#x} vmo_offset={:#x} vmo_len={:#x}",
                    vaddr,
                    inner.addr,
                    inner.end_addr(),
                    inner.size,
                    inner.vmo_offset,
                    map.vmo.len(),
                );
                n += 1;
            }
        });
        if n == 0 {
            error!(
                "[vmar-near] {:#x}: NO mapping within {:#x} bytes -- the address was never mapped",
                vaddr, window
            );
        }
    }

    fn for_each_mapping(&self, f: &mut impl FnMut(&Arc<VmMapping>)) {
        let guard = self.inner.lock();
        let Some(inner) = guard.as_ref() else { return };
        for map in inner.mappings.values() {
            f(map);
        }
        for child in inner.children.iter() {
            child.for_each_mapping(f);
        }
    }

    /// Clone the entire address space and VMOs from source VMAR. (For Linux fork)
    /// Fork `src`'s address space into this one.
    ///
    /// `gather_shootdowns` batches the cross-CPU TLB shootdowns of the whole
    /// fork into one. Copy-on-write write-protects every mapping of the parent,
    /// and each mapping costs *two* full shootdowns — one inside
    /// `VmObject::create_child`, one in `VmMapping::protect_for_cow` — each an
    /// IPI round trip to every other CPU with an ack spin-wait. That fixed
    /// per-mapping price is what made COW `fork` of a *small* process 3x more
    /// expensive than the eager copy it replaced, while still being far cheaper
    /// for a large one: the saving is per page, the cost is per mapping.
    ///
    /// It is the caller's job to pass `true` only when no other thread can be
    /// executing in `src`'s address space. Between write-protecting a page and
    /// flushing, another CPU can write through a stale writable TLB entry onto a
    /// frame the child already shares; ungathered that window is a few
    /// instructions, gathered it is the whole fork. A single-threaded parent has
    /// no such CPU — its one thread is the one blocked here, and every path that
    /// stops running a thread loads another page-table root, which on x86_64
    /// without PCID flushes every non-global entry.
    pub fn fork_from(&self, src: &Arc<Self>, gather_shootdowns: bool) -> ZxResult {
        // Snapshot the source tree's mappings under its lock, then do the
        // actual copy with NO VMAR lock held.
        //
        // `clone_map` eagerly copies every page of every mapping; for
        // demand-paged file mappings each page can be a (polled) disk read.
        // The VMAR `inner` locks are IRQ-disabling spinlocks — the previous
        // code held BOTH this VMAR's and the source's lock across the entire
        // walk, keeping interrupts off for the whole multi-second copy of a
        // large process (a Wayland compositor maps 100+ MiB of libraries).
        // The machine appeared dead the moment the compositor forked its
        // autostart shell. A point-in-time snapshot is sound: the forking
        // parent is blocked inside the fork syscall, and the mapping Arcs
        // keep the objects alive regardless of concurrent VMAR edits.
        let mut src_mappings = Vec::new();
        Self::collect_mappings_for_fork(src, &mut src_mappings);

        // Copy each mapping with no VMAR lock held. Physical VMOs are Arc-shared
        // (instant); paged VMOs copy-on-write. `map_committed` installs PTEs only
        // for already-committed pages, leaving the rest to demand-fault — so a
        // large compositor fork no longer stalls eagerly populating page tables.
        //
        // The gather window is opened on the PARENT's page table, which is where
        // the write-protection happens; the child's is untouched by it (and
        // needs no shootdown at all — no CPU has ever had it loaded).
        let gather_shootdowns = gather_shootdowns && FORK_GATHER.load(Ordering::Relaxed);
        if gather_shootdowns {
            src.page_table.lock().set_gather(true);
        }
        let mut new_mappings = Vec::with_capacity(src_mappings.len());
        let mut result = Ok(());
        // COW-child dedup, keyed by source VMO koid. An mprotect or a
        // hole-punching munmap splits a mapping while keeping the SAME VMO Arc
        // (see `cut`: the tail is `vmo: self.vmo.clone()`), so a process can
        // have many mappings over one VMO. Cloning each independently calls
        // `create_child` once per mapping, and `create_child` write-protects
        // EVERY mapper of the VMO (paged.rs:1343) — so M mappings over one VMO
        // cost O(M²) and stack M redundant hidden nodes. Snapshot each unique
        // VMO once and map every sibling into that single child: the first
        // `create_child` already write-protected all the siblings' PTEs in its
        // mapper walk, so the rest need only a fresh `VmMapping` into the shared
        // child. Aliased siblings (same offset) now correctly share their COW
        // child too, instead of diverging into separate snapshots.
        let mut cow_cache: BTreeMap<u64, Arc<VmObject>> = BTreeMap::new();
        for map in src_mappings.into_iter() {
            match map
                .clone_map(self.page_table.clone(), &mut cow_cache)
                .and_then(|mapping| {
                    let t0 = kernel_hal::timer::timer_now().as_nanos() as u64;
                    let r = mapping.map_committed();
                    let t1 = kernel_hal::timer::timer_now().as_nanos() as u64;
                    note_map_committed(t1 - t0);
                    r.map(|_| mapping)
                }) {
                Ok(mapping) => new_mappings.push(mapping),
                Err(e) => {
                    result = Err(e);
                    break;
                }
            }
        }
        // Close the window and pay the debt exactly once — on the error path
        // too. Leaving a window open would silently suppress every later
        // shootdown on this address space, and leaving the parent with stale
        // writable entries onto frames the partially-built child already shares
        // is the corruption this whole dance exists to prevent.
        if gather_shootdowns {
            let (owed, root) = {
                let mut pg_table = src.page_table.lock();
                let owed = pg_table.set_gather(false);
                (owed, pg_table.table_phys())
            };
            if owed {
                // Do not hold the page-table lock across the ack-wait.
                kernel_hal::remote_flush_tlb_aspace(None, Some(root));
            }
        }
        result?;

        let mut guard = self.inner.lock();
        let inner = guard.as_mut().ok_or(ZxError::BAD_STATE)?;
        // The snapshot flattened the source's whole tree (parent + children);
        // every mapping in it is pairwise non-overlapping, so their start
        // addresses are distinct keys.
        for mapping in new_mappings {
            inner.insert_mapping(mapping);
        }
        Ok(())
    }

    /// Collect (a snapshot of) every mapping in `vmar`'s tree for `fork_from`,
    /// children first — the same flattening order the fork used when it walked
    /// the tree directly.
    fn collect_mappings_for_fork(vmar: &Arc<Self>, out: &mut Vec<Arc<VmMapping>>) {
        let guard = vmar.inner.lock();
        if let Some(inner) = guard.as_ref() {
            for child in inner.children.iter() {
                Self::collect_mappings_for_fork(child, out);
            }
            out.extend(inner.mappings.values().cloned());
        }
    }

    /// Dump VMAR tree (for debugging).
    pub fn dump(&self) {
        // The walk takes every node's spinlock even though its only output is
        // `info!` lines; skip it entirely when nothing would be emitted (the
        // vfork path calls this twice per vfork on a many-hundred-mapping
        // address space).
        if log::log_enabled!(log::Level::Info) {
            self.dump_impl(0);
        }
    }

    fn dump_impl(&self, depth: usize) {
        let guard = self.inner.lock();
        if let Some(inner) = guard.as_ref() {
            info!(
                "VMAR depth {}: {:#x} - {:#x} (size={:#x})",
                depth,
                self.addr,
                self.addr + self.size,
                self.size
            );
            for map in inner.mappings.values() {
                info!(
                    "  Map depth {}: {:#x} - {:#x} (size={:#x}) VMO: {}",
                    depth,
                    map.addr(),
                    map.addr() + map.size(),
                    map.size(),
                    map.vmo.name()
                );
            }
            for child in inner.children.iter() {
                child.dump_impl(depth + 1);
            }
        }
    }

    /// Bytes mapped in `[start, end)`, each mapping counted for the part of it
    /// inside the range whether its pages are committed or not. Over the
    /// whole space it is the `VmSize` of `/proc/<pid>/status`, without the
    /// committed-page walk [`Self::get_task_stats`] does for the rest.
    pub fn mapped_bytes_in(&self, start: usize, end: usize) -> usize {
        let mut bytes = 0;
        self.for_each_mapping(&mut |map| {
            let m = map.inner.lock();
            let from = m.addr.max(start);
            let to = (m.addr + m.size).min(end);
            bytes += to.saturating_sub(from);
        });
        bytes
    }

    /// Bytes of page tables this address space holds (`VmPTE`).
    pub fn page_table_bytes(&self) -> usize {
        self.page_table.lock().table_bytes()
    }

    /// Bytes of ordinary memory the address space maps, counted by its page
    /// table as entries come and go: Linux's RSS. Device windows and the zero
    /// frame are left out. One table serves the whole VMAR tree, so any
    /// region of it answers for all of it.
    pub fn resident_bytes(&self) -> usize {
        self.page_table.lock().resident_bytes()
    }

    /// The most [`Self::resident_bytes`] has been: Linux's `hiwater_rss`,
    /// the `VmHWM:` of `/proc/<pid>/status`. Started over by [`Self::clear`].
    pub fn resident_peak_bytes(&self) -> usize {
        self.page_table.lock().resident_peak_bytes()
    }

    /// Returns statistics about memory used by a task.
    pub fn get_task_stats(&self) -> TaskStatsInfo {
        let mut task_stats = TaskStatsInfo::default();
        self.for_each_mapping(&mut |map| map.fill_in_task_status(&mut task_stats));
        task_stats
    }

    /// High-water mark of the address space's mapped bytes — Linux's `VmPeak:`
    /// (`hiwater_vm`), the largest `VmSize` it has ever had. Maintained
    /// incrementally, never a walk; the meter is shared across the VMAR tree,
    /// so a read on the root spans the executable and vDSO the loader places in
    /// child regions. A destroyed region reports 0.
    pub fn peak_mapped_bytes(&self) -> u64 {
        self.inner
            .lock()
            .as_ref()
            .map_or(0, |inner| inner.vm_size.peak() as u64)
    }

    /// Read from address space.
    ///
    /// Return the actual number of bytes read. `NOT_FOUND` where nothing is
    /// mapped, as `zx_process_read_memory` answers
    /// (`ProcessDebugTest.ReadMemoryAtInvalidOffsetReturnsErrorNotFound`).
    pub fn read_memory(&self, vaddr: usize, buf: &mut [u8]) -> ZxResult<usize> {
        // TODO: support multiple VMOs
        let map = self.find_mapping(vaddr).ok_or(ZxError::NOT_FOUND)?;
        let map_inner = map.inner.lock();
        let vmo_offset = vaddr - map_inner.addr + map_inner.vmo_offset;
        let size_limit = map_inner.addr + map_inner.size - vaddr;
        let actual_size = buf.len().min(size_limit);
        map.vmo.read(vmo_offset, &mut buf[0..actual_size])?;
        Ok(actual_size)
    }

    /// Write to address space.
    ///
    /// Return the actual number of bytes written. `NOT_FOUND` where nothing
    /// is mapped, and `ACCESS_DENIED` on a mapping of the vDSO, as Zircon
    /// answers (`ProcessDebugVDSO.WriteToVdsoAddressReturnsAccessDenied`):
    /// the write goes to the VMO, which every process maps, so a byte put
    /// into `zx_channel_write` broke the syscall for the whole machine, and
    /// the core tests hung right there.
    pub fn write_memory(&self, vaddr: usize, buf: &[u8]) -> ZxResult<usize> {
        // TODO: support multiple VMOs
        let map = self.find_mapping(vaddr).ok_or(ZxError::NOT_FOUND)?;
        if crate::task::is_vdso_vmo(map.vmo.id()) {
            return Err(ZxError::ACCESS_DENIED);
        }
        // The mapping's lock is let go of before the write: a write that
        // copies a shared page unmaps the old one from every mapping of the
        // object, this one included, and takes this lock to do it.
        let (vmo_offset, actual_size) = {
            let map_inner = map.inner.lock();
            let size_limit = map_inner.addr + map_inner.size - vaddr;
            (
                vaddr - map_inner.addr + map_inner.vmo_offset,
                buf.len().min(size_limit),
            )
        };
        map.vmo.write(vmo_offset, &buf[0..actual_size])?;
        Ok(actual_size)
    }

    /// Find mapping of vaddr
    pub fn find_mapping(&self, vaddr: usize) -> Option<Arc<VmMapping>> {
        let guard = self.inner.lock();
        let inner = guard.as_ref()?;
        // O(log n) point lookup (replaces the linear scan + move-to-front hit
        // cache that `read_memory` / `write_memory` relied on).
        if let Some(mapping) = Self::mapping_containing(inner, vaddr) {
            return Some(mapping);
        }
        if let Some(child) = inner.children.iter().find(|ch| ch.contains(vaddr)) {
            return child.find_mapping(vaddr);
        }
        None
    }

    /// Describe the mapping that contains `vaddr`, for a crash dump: the
    /// mapping's start address, the byte offset of `vaddr` within its backing
    /// file (VMO), and the backing object's name (a file path for a file
    /// mapping, empty for anonymous memory).
    ///
    /// This is what turns a bare userspace fault `pc=0x7f…` into
    /// `libwlroots.so.13 + 0x1234`, so a dynamically-linked crash (labwc and
    /// its libraries) can be symbolised offline with `addr2line`/`objdump`
    /// against the on-disk library, instead of leaving only a `Done(139)`.
    pub fn describe_addr(&self, vaddr: usize) -> Option<(VirtAddr, usize, alloc::string::String)> {
        let map = self.find_mapping(vaddr)?;
        let inner = map.inner.lock();
        // File offset of `vaddr`: the VMO offset the mapping starts at plus how
        // far `vaddr` is into the mapping.
        let file_off = inner.vmo_offset + vaddr.saturating_sub(inner.addr);
        Some((inner.addr, file_off, map.vmo.name()))
    }

    #[cfg(test)]
    fn count(&self) -> usize {
        let mut guard = self.inner.lock();
        let inner = guard.as_mut().unwrap();
        inner.mappings.len() + inner.children.len()
    }

    #[cfg(test)]
    fn used_size(&self) -> usize {
        let mut guard = self.inner.lock();
        let inner = guard.as_mut().unwrap();
        let map_size: usize = inner.mappings.values().map(|map| map.size()).sum();
        let vmar_size: usize = inner.children.iter().map(|vmar| vmar.size).sum();
        map_size + vmar_size
    }
}

/// Information of a VmAddressRegion.
#[repr(C)]
#[derive(Debug)]
pub struct VmarInfo {
    base: usize,
    len: usize,
    // pg_token: usize,
}

/// One row of a `/proc/<pid>/maps`-style mapping listing
/// (see [`VmAddressRegion::mappings_dump`]).
#[derive(Debug, Clone)]
pub struct MappingDump {
    /// First mapped address.
    pub start: VirtAddr,
    /// One past the last mapped address.
    pub end: VirtAddr,
    /// MMU flags of this row. Every row has uniform protection, like a Linux
    /// VMA: a mapping whose pages differ (a partial `mprotect`, or a musl
    /// thread stack with its guard page) is reported as several rows.
    pub flags: MMUFlags,
    /// Byte offset into the backing VMO.
    pub vmo_offset: usize,
    /// Byte offset into the backing FILE of the first mapped byte: the
    /// `offset` column of `/proc/<pid>/maps`, and what makes `name+offset`
    /// in a crash report a file offset `addr2line` understands. A private
    /// file mapping keeps its `mmap` offset in the VMO rather than in
    /// `vmo_offset` (see `VmObject::file_offset`), so the two differ there.
    /// Equal to `vmo_offset` for anonymous memory.
    pub file_offset: usize,
    /// Whether the mapping is `MAP_SHARED`: the backing VMO is shared with
    /// every child rather than copied.
    pub shared: bool,
    /// Koid of the backing VMO.
    pub vmo_id: u64,
    /// Kernel-object name of the backing VMO; empty for plain anonymous memory.
    pub name: alloc::string::String,
}

/// Virtual Memory Mapping
pub struct VmMapping {
    /// The permission limitation of the vmar
    permissions: MMUFlags,
    vmo: Arc<VmObject>,
    page_table: Arc<Mutex<dyn GenericPageTable>>,
    inner: Mutex<VmMappingInner>,
}

/// Pages `VmMapping::map_committed` asks the object for, and installs, at
/// a time: 128 is 5 KiB of kernel stack for the two arrays.
const FORK_MAP_BATCH: usize = 128;

#[derive(Debug, Clone)]
struct VmMappingInner {
    /// The actual flags used in the mapping of each page, run-length encoded
    /// (see `page_flags.rs`: a per-page `Vec` cost 8 bytes of heap per 4 KiB
    /// of address space and was the OOM in #1135).
    flags: PageFlags,
    addr: VirtAddr,
    size: usize,
    vmo_offset: usize,
}

fn apply_range_change_locked(
    map: &VmMapping,
    inner: &VmMappingInner,
    offset: usize,
    len: usize,
    op: RangeChangeOp,
) {
    let vmo_page = inner.vmo_offset / PAGE_SIZE;
    let start = offset.max(vmo_page);
    let end = (vmo_page + inner.size / PAGE_SIZE).min(offset + len);
    if !(start..end).is_empty() {
        let mut pg_table = map.page_table.lock();
        // Gate the shootdown on an actual PTE change. `MADV_DONTNEED` already
        // unmapped+flushed in `dontneed` before `decommit` reaches here via
        // `unmap_released`; a second unconditional `remote_flush_all` was a
        // free synchronous IPI on every mozjemalloc purge.
        let mut any = false;
        for i in (start - vmo_page)..(end - vmo_page) {
            match op {
                RangeChangeOp::RemoveWrite => {
                    let mut new_flag = inner.flags[i];
                    new_flag.remove(MMUFlags::WRITE);
                    if pg_table
                        .update_no_shootdown(inner.addr + i * PAGE_SIZE, None, Some(new_flag))
                        .is_ok()
                    {
                        any = true;
                    }
                }
                RangeChangeOp::Unmap => {
                    if pg_table
                        .unmap_no_shootdown(inner.addr + i * PAGE_SIZE)
                        .is_ok()
                    {
                        any = true;
                    }
                }
            };
        }
        if any {
            pg_table.remote_flush_all();
        }
    }
}

/// Statistics about resources (e.g., memory) used by a task.
#[repr(C)]
#[derive(Default)]
pub struct TaskStatsInfo {
    pub mapped_bytes: u64,
    pub private_bytes: u64,
    pub shared_bytes: u64,
    pub scaled_shared_bytes: u64,
    pub fractional_scaled_shared_bytes: u64,
}

impl TaskStatsInfo {
    /// Total mapped bytes — the `VmSize` of `/proc/<pid>/status`.
    pub fn mapped_bytes(&self) -> u64 {
        self.mapped_bytes
    }

    /// Committed bytes private to this task.
    pub fn private_bytes(&self) -> u64 {
        self.private_bytes
    }

    /// Committed bytes shared with other mappers.
    pub fn shared_bytes(&self) -> u64 {
        self.shared_bytes
    }
}

impl core::fmt::Debug for VmMapping {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let inner = self.inner.lock();
        f.debug_struct("VmMapping")
            .field("addr", &inner.addr)
            .field("size", &inner.size)
            .field("permissions", &self.permissions)
            // .field("flags", &inner.flags)
            .field("vmo_id", &self.vmo.id())
            .field("vmo_offset", &inner.vmo_offset)
            .finish()
    }
}

/// Test seam fired inside `handle_page_fault`, in the one window this file
/// cannot otherwise be stopped in: after `commit_page` has handed back a
/// physical frame and before the mapping lock is retaken to publish it. A
/// `decommit` racing exactly there is what issue #1263 is about, and it is
/// unreachable from a test otherwise -- every other way of stalling the fault
/// holds a lock that `decommit`'s own unmap pass needs, so the two serialize
/// and the window never opens. Compiled only for this crate's tests; the
/// non-test build has an empty inlined body.
#[cfg(test)]
fn fault_publish_hook(vaddr: VirtAddr) {
    let hook = tests::FAULT_PUBLISH_HOOK.lock().clone();
    if let Some(hook) = hook {
        hook(vaddr);
    }
}

#[cfg(not(test))]
#[inline(always)]
fn fault_publish_hook(_vaddr: VirtAddr) {}

/// What a page whose mapping records `flags` may be touched with: the flags,
/// and `READ` wherever there is `WRITE`.
///
/// Write implies read, as Linux has it on x86_64, aarch64 and riscv64: none
/// of their page tables can say "written and not read" (riscv64 reserves the
/// encoding), and their fault handlers take a read of a `PROT_WRITE` page
/// (`access_error`, arm64's `do_page_fault`). So a program reads such a page,
/// and `write(2)` copies from it. The mapping keeps the flags it was given,
/// which is what `/proc/self/maps` shows (`-w-p`).
///
/// [`VmMapping::handle_page_fault`] and [`VmAddressRegion::range_allows`]
/// both ask this, so the check before a copy and the fault the copy takes
/// cannot disagree.
fn fault_grants(flags: MMUFlags) -> MMUFlags {
    if flags.contains(MMUFlags::WRITE) {
        flags | MMUFlags::READ
    } else {
        flags
    }
}

/// The flags a leaf for `paddr` is mapped with: the shared zero frame a read
/// of untouched memory maps is SPECIAL, as Linux's zero page is
/// (`do_anonymous_page` maps it `pte_mkspecial`), so reading a heap does not
/// make it resident. The walk behind `VmRSS:` does not count it either: no
/// page is committed there.
fn leaf_flags(paddr: PhysAddr, flags: MMUFlags) -> MMUFlags {
    if paddr == kernel_hal::mem::ZERO_FRAME.paddr() {
        flags | MMUFlags::SPECIAL
    } else {
        flags
    }
}

/// Pages a fault makes resident and maps, including the faulting one: the
/// window `VmMapping::handle_page_fault` prefills with one source read and
/// `fault_around` then maps read-only (Linux's default `fault_around_bytes`
/// is 64 KiB — the same 16 pages).
const FAULT_AROUND_PAGES: usize = 16;

impl VmMapping {
    fn paging_error_as_zx(err: PagingError) -> ZxError {
        match err {
            PagingError::NoMemory => ZxError::NO_MEMORY,
            PagingError::NotMapped => ZxError::NOT_FOUND,
            PagingError::AlreadyMapped => ZxError::BAD_STATE,
        }
    }

    fn new(
        addr: VirtAddr,
        size: usize,
        vmo: Arc<VmObject>,
        vmo_offset: usize,
        permissions: MMUFlags,
        flags: MMUFlags,
        page_table: Arc<Mutex<dyn GenericPageTable>>,
    ) -> Arc<Self> {
        let mapping = Arc::new(VmMapping {
            inner: Mutex::new(VmMappingInner {
                flags: PageFlags::uniform(flags, pages(size)),
                addr,
                size,
                vmo_offset,
            }),
            permissions,
            page_table,
            vmo: vmo.clone(),
        });
        info!(
            "VmMapping::new: addr={:#x}, size={:#x}, vmo_id={}",
            addr,
            size,
            vmo.id()
        );
        vmo.append_mapping(Arc::downgrade(&mapping));
        mapping
    }

    /// Map range and commit.
    /// Commit pages to vmo, and map those to frames in page_table.
    /// Temporarily used for development. A standard procedure for
    /// vmo is: create_vmo, op_range(commit), map
    /// Lazy map for fork: install PTEs ONLY for pages the VMO already has
    /// committed; untouched pages stay unmapped and demand-fault in the child
    /// exactly like they would have in the parent (zero-fill or backing-source
    /// fill on first touch).
    ///
    /// This replaces `map()` on the fork path. `map()` COMMITS every page of
    /// the vmo up front, which on hardware turned a 107 MiB mapping the parent
    /// had barely touched (copy=0 — nothing committed to duplicate) into 6.4s
    /// of per-page content creation (~240us/page: disk fill / zero-fill +
    /// allocation) for pages the child may never read. Multiplied across
    /// labwc's 596-mapping address space and two client spawns, that was the
    /// minutes-long "frozen" fork. Physical windows (framebuffer/dumb buffers)
    /// report every page committed, so they still map fully and eagerly.
    fn map_committed(self: &Arc<Self>) -> ZxResult {
        // A page table that cannot take the page answers NO_MEMORY, as
        // `zx_vmar_map` does in Zircon. In libos that is the host refusing
        // one more mapping (`vm.max_map_count`, 65530 by default): a kernel
        // panic there took the whole core-test down in
        // `RseqTest.ManyConcurrent` (2048 threads, one host VMA per page).
        //
        // In batches of [`FORK_MAP_BATCH`]: the object is asked once per batch
        // for its committed pages, and the page table installs them with one
        // walk per leaf table and one TLB flush (`map_pages`), where a page
        // at a time took the object's lock, walked from the root and flushed
        // for each: 3.5 us a page, a quarter of a fork.
        let inner = self.inner.lock();
        let mut page_table = self.page_table.lock();
        let page_num = inner.size / PAGE_SIZE;
        let vmo_offset = inner.vmo_offset / PAGE_SIZE;
        let end = vmo_offset + page_num;
        let mut found = [(0usize, 0 as PhysAddr, false); FORK_MAP_BATCH];
        let mut batch = [(0 as VirtAddr, 0 as PhysAddr, MMUFlags::empty()); FORK_MAP_BATCH];
        let mut at = vmo_offset;
        while at < end {
            let (n, next) = self.vmo.committed_paddrs(at, end, &mut found);
            for (slot, &(page, paddr, shared)) in batch.iter_mut().zip(&found[..n]) {
                let i = page - vmo_offset;
                let mut flags = inner.flags[i];
                // A frame shared copy-on-write: the first write faults and
                // copies it (`vmo/paged/flat_cow.rs`).
                if shared {
                    flags.remove(MMUFlags::WRITE);
                }
                *slot = (inner.addr + i * PAGE_SIZE, paddr, flags);
            }
            page_table
                .map_pages(&batch[..n])
                .map_err(|_| ZxError::NO_MEMORY)?;
            if next <= at {
                // Nothing to go on from (an object that answers so is
                // wrong): what is left faults in when touched.
                break;
            }
            at = next;
        }
        Ok(())
    }

    /// Re-install the PTEs that committing the pages tore down.
    ///
    /// `commit_page` on a copy-on-write page tells every mapping of that VMO
    /// node to drop its PTE, and those notifications are applied only after the
    /// commit loop has returned. A mapping that is being built is already on
    /// that list, so it commits a page, maps it, and then unmaps it again on
    /// its own behalf. On hardware that is merely wasted work -- the next
    /// access faults the page straight back in -- but libos has no page-fault
    /// path at all, so the page just stayed missing.
    ///
    /// That is what killed `Zircon Core Test Libos`: userboot maps two pages of
    /// a `SNAPSHOT_AT_LEAST_ON_WRITE` clone of `ld.so.1`, and only the single
    /// page it had already written to (and so had already committed) survived
    /// the mapping call. The guest took SIGSEGV on the other one before the
    /// test binary said a word.
    #[cfg(feature = "libos")]
    fn remap_pages_dropped_by_commit(self: &Arc<Self>) -> ZxResult {
        let inner = self.inner.lock();
        let mut page_table = self.page_table.lock();
        let page_num = inner.size / PAGE_SIZE;
        let vmo_offset = inner.vmo_offset / PAGE_SIZE;
        for i in 0..page_num {
            if !inner.flags[i].intersects(MMUFlags::RXW) {
                continue;
            }
            let vaddr = inner.addr + i * PAGE_SIZE;
            if page_table.query(vaddr).is_ok() {
                continue;
            }
            if let Some(paddr) = self.vmo.committed_paddr(vmo_offset + i) {
                page_table
                    .map(
                        Page::new_aligned(vaddr, BASE_PAGE_SIZE),
                        paddr,
                        inner.flags[i],
                    )
                    .map_err(|_| ZxError::NO_MEMORY)?;
            }
        }
        Ok(())
    }

    fn map(self: &Arc<Self>) -> ZxResult {
        // Read before `commit_pages_with` takes the object's lock: `len()`
        // takes it too.
        let vmo_pages = self.vmo.len() / PAGE_SIZE;
        self.vmo.commit_pages_with(&mut |commit| {
            let inner = self.inner.lock();
            let mut page_table = self.page_table.lock();
            let page_num = inner.size / PAGE_SIZE;
            let vmo_offset = inner.vmo_offset / PAGE_SIZE;
            for i in 0..page_num {
                // The window may extend past the object's end (`map_ext_within`
                // allows it, as Zircon does). There is nothing to commit there:
                // the page stays unmapped and a touch faults, which is what a
                // non-resizable VMO answers in Zircon too. Asking `commit` for
                // it would fail the whole mapping with OUT_OF_RANGE.
                if vmo_offset + i >= vmo_pages {
                    continue;
                }
                // A page with no access bits cannot be touched, so it needs no
                // PTE and no frame. Skipping it is what makes a large PROT_NONE
                // reservation affordable: libos maps eagerly (it has no page
                // fault path) and one host mmap per page, so the ~4 GiB region
                // a Zircon guest reserves took a million host VMAs and died in
                // the middle with ENOMEM. An `mprotect` that later grants
                // access maps the pages then — see `protect`.
                if !inner.flags[i].intersects(MMUFlags::RXW) {
                    continue;
                }
                let paddr = commit(vmo_offset + i, inner.flags[i])?;
                page_table
                    .map(
                        Page::new_aligned(inner.addr + i * PAGE_SIZE, BASE_PAGE_SIZE),
                        paddr,
                        leaf_flags(paddr, inner.flags[i]),
                    )
                    .map_err(|_| ZxError::NO_MEMORY)?;
            }
            Ok(())
        })?;
        #[cfg(feature = "libos")]
        self.remap_pages_dropped_by_commit()?;
        Ok(())
    }

    fn unmap(&self) -> ZxResult {
        let (addr, size) = {
            let inner = self.inner.lock();
            (inner.addr, inner.size)
        };
        if size == 0 {
            return Ok(());
        }
        // Gather so `unmap_cont` does not ack-wait while we hold the page-table
        // spinlock (IRQ off). Flush after the lock is dropped.
        let (owed, result) = {
            let mut pt = self.page_table.lock();
            pt.set_gather(true);
            let r = pt.unmap_cont(addr, size).map_err(Self::paging_error_as_zx);
            let owed = pt.set_gather(false);
            (owed, r)
        };
        // Flush even if `unmap_cont` failed mid-range: `set_gather(false)`
        // already took `gather_pending`, and skipping the shootdown would
        // leave remote TLBs pointing at pages we did unmap.
        if owed {
            let root = self.page_table.lock().table_phys();
            kernel_hal::remote_flush_tlb_aspace(None, Some(root));
        }
        result
    }

    fn fill_in_task_status(&self, task_stats: &mut TaskStatsInfo) {
        let (start_idx, end_idx, mapped_bytes) = {
            let inner = self.inner.lock();
            let start_idx = inner.vmo_offset / PAGE_SIZE;
            (
                start_idx,
                start_idx + inner.size / PAGE_SIZE,
                inner.size as u64,
            )
        };
        task_stats.mapped_bytes += mapped_bytes;
        let vmo_pages = self.vmo.len() / PAGE_SIZE;
        let start_idx = start_idx.min(vmo_pages);
        let end_idx = end_idx.min(vmo_pages);
        // A mapping window lying entirely past the VMO's end has nothing
        // committed to count. Skipping it also keeps this out of
        // `committed_pages_in_range`'s `start_idx < pages || start_idx == 0`
        // assertion, which a clamped `start_idx == vmo_pages` would trip —
        // turning a `/proc/<pid>/status` read into a kernel panic.
        if start_idx >= end_idx {
            return;
        }
        let committed_pages = self.vmo.committed_pages_in_range(start_idx, end_idx);
        let share_count = self.vmo.share_count();
        if share_count == 1 {
            task_stats.private_bytes += (committed_pages * PAGE_SIZE) as u64;
        } else {
            task_stats.shared_bytes += (committed_pages * PAGE_SIZE) as u64;
            task_stats.scaled_shared_bytes += (committed_pages * PAGE_SIZE / share_count) as u64;
        }
    }

    /// Cut and unmap regions in `[begin, end)`.
    ///
    /// If it will be split, return another one.
    fn cut(&self, begin: VirtAddr, end: VirtAddr) -> ZxResult<Option<Arc<Self>>> {
        if !self.overlap(begin, end) {
            return Ok(None);
        }
        // A superset cut splits this mapping in two and needs a fresh
        // `VmMapping`. Build it BEFORE taking `inner` + `page_table`: that
        // allocation is the one thing in here that can fail, and failing
        // under both locks is a panic that halts this CPU with them held.
        // That is what the "deadlock" in #1136 was -- cpu0 at this site
        // holding `page_table`, cpu3 waiting for it in `table_phys()`, in a
        // run whose heap was exhausted (#1135); every `page_table` site in
        // this file takes `inner` first or nothing, so there is no ordering
        // cycle to fix. The spare starts with `size = 0`, which makes its
        // `Drop` a no-op if it is not adopted; the flags come over into
        // pre-reserved capacity, so nothing allocates under the locks.
        let spare = {
            let inner = self.inner.lock();
            if inner.addr < begin && inner.end_addr() > end {
                Some(Arc::new(VmMapping {
                    permissions: self.permissions,
                    vmo: self.vmo.clone(),
                    page_table: self.page_table.clone(),
                    inner: Mutex::new(VmMappingInner {
                        flags: PageFlags::with_run_capacity(inner.flags.run_count() + 1),
                        addr: end,
                        size: 0,
                        vmo_offset: 0,
                    }),
                }))
            } else {
                None
            }
        };
        // The split below is a SECOND mapping of the same VMO, and only
        // `VmMapping::new` tells the VMO about one -- this one is built by
        // hand, so it was never counted while its `Drop` counts it out. Told
        // here and not in the branch that uses it, because the error paths in
        // between drop the spare unused and have to be symmetric.
        if let Some(spare) = &spare {
            self.vmo.append_mapping(Arc::downgrade(spare));
        }
        let mut inner = self.inner.lock();
        let mut page_table = self.page_table.lock();
        if inner.addr >= begin && inner.end_addr() <= end {
            // subset: [xxxxxxxxxx]
            page_table
                .unmap_cont(inner.addr, inner.size)
                .map_err(Self::paging_error_as_zx)?;
            inner.size = 0;
            inner.flags.clear();
            Ok(None)
        } else if inner.addr >= begin && inner.addr < end {
            // prefix: [xxxx------]
            let cut_len = end - inner.addr;
            page_table
                .unmap_cont(inner.addr, cut_len)
                .map_err(Self::paging_error_as_zx)?;
            inner.addr = end;
            inner.size -= cut_len;
            inner.vmo_offset += cut_len;
            inner.flags.drain_front(pages(cut_len));
            Ok(None)
        } else if inner.end_addr() <= end && inner.end_addr() > begin {
            // postfix: [------xxxx]
            let cut_len = inner.end_addr() - begin;
            let new_len = begin - inner.addr;
            page_table
                .unmap_cont(begin, cut_len)
                .map_err(Self::paging_error_as_zx)?;
            inner.size = new_len;
            inner.flags.truncate(pages(new_len));
            Ok(None)
        } else {
            // superset: [---xxxx---]
            let cut_len = end - begin;
            let new_len1 = begin - inner.addr;
            let new_len2 = inner.end_addr() - end;
            page_table
                .unmap_cont(begin, cut_len)
                .map_err(Self::paging_error_as_zx)?;
            // Only this method changes a mapping's geometry and its callers
            // hold the VMAR lock, so the spare built above is for exactly
            // this split; a miss is a bug, not a race to retry.
            let new_mapping = spare.ok_or(ZxError::BAD_STATE)?;
            {
                let mut new_inner = new_mapping.inner.lock();
                let at = pages(inner.size) - pages(new_len2);
                inner.flags.split_off_into(at, &mut new_inner.flags);
                new_inner.vmo_offset = inner.vmo_offset + (end - inner.addr);
                new_inner.size = new_len2;
            }
            inner.size = new_len1;
            inner.flags.truncate(pages(new_len1));
            Ok(Some(new_mapping))
        }
    }

    fn overlap(&self, begin: VirtAddr, end: VirtAddr) -> bool {
        let inner = self.inner.lock();
        !(inner.addr >= end || inner.end_addr() <= begin)
    }

    fn contains(&self, vaddr: VirtAddr) -> bool {
        let inner = self.inner.lock();
        inner.addr <= vaddr && vaddr < inner.end_addr()
    }

    fn is_valid_mapping_flags(&self, flags: MMUFlags) -> bool {
        self.permissions.contains(flags & MMUFlags::RXW)
    }

    fn protect(&self, flags: MMUFlags, start_index: usize, end_index: usize) {
        // The run-list rebuild below happens under both locks; give it its
        // scratch NOW, with no lock held, so it cannot fail there. The old
        // list comes back in `scratch` and is dropped after the guards.
        let mut scratch = {
            let cap = self.inner.lock().flags.scratch_capacity();
            (Vec::with_capacity(cap), Vec::with_capacity(cap))
        };
        // Pages whose PTE we drop below, for the builds that have to put them
        // straight back (see `recommit_dropped`). Stays empty everywhere else.
        let mut dropped: Vec<usize> = Vec::new();
        let mut inner = self.inner.lock();
        let mut pg_table = self.page_table.lock();
        // mmu-gather: defer the cross-CPU shootdown to one flush after the
        // loop; a synchronous shootdown per page livelocks large mprotects
        // whenever a peer CPU can't ack promptly.
        // Copy USER as well as RXW. `protect` used to take only RXW, so a
        // PROT_NONE page (no USER stored — or USER-only from mmap) that
        // was later mprotect'd to RW ended up READ|WRITE without USER.
        // User-mode #PF error codes include USER, and
        // `handle_page_fault` requires `flags.contains(access_flags)`,
        // which then ACCESS_DENIED'd the first store into the raised
        // slice (musl mallocng / pthread stacks / ld.so).
        //
        // One run-list rebuild for the whole range, not a write per page.
        let user = self.permissions.contains(MMUFlags::USER);
        inner.flags.update_range_in(
            start_index..end_index,
            |old| {
                let mut new_flags = old;
                new_flags.remove(MMUFlags::RXW);
                new_flags.insert(flags & (MMUFlags::RXW | MMUFlags::USER));
                if user {
                    new_flags.insert(MMUFlags::USER);
                }
                new_flags
            },
            &mut scratch,
        );
        let mut i = start_index;
        while i < end_index {
            let new_flags = inner.flags[i];
            let va = inner.addr + i * PAGE_SIZE;
            // A never-faulted stretch has no PTE to change: skip its whole
            // absent table at once (musl maps every thread stack PROT_NONE
            // and raises megabytes of it), as `unmap_cont` does. libos has a
            // 4 KiB span and keeps its per-page `dropped` bookkeeping below.
            let leaf = pg_table.query(va);
            if !cfg!(feature = "libos") && leaf.is_err() {
                i += pages(pg_table.unmapped_span(va)).clamp(1, end_index - i);
                continue;
            }
            // A frame this VMO does not OWN at this index must never be made
            // writable in place. Two kinds of PTE point at such frames:
            //
            // * the global ZERO_FRAME (a read-fault on demand-zero memory maps
            //   it, and no per-page frame is tracked). Raising WRITE in place
            //   let a store land in the shared zero page with no copy-on-write,
            //   poisoning every future demand-zero fault — the source of
            //   mimalloc's "corrupted free list entry" abort;
            //
            // * a page-cache frame borrowed by a MAP_PRIVATE file mapping (the
            //   read fault maps the cache VMO's own frame read-only). Raising
            //   WRITE in place would let this process scribble on the shared
            //   page cache — every other process mapping the library would read
            //   the corruption. This is the ld.so pattern (`mprotect` text to
            //   RW for DT_TEXTREL/GNU_RELRO), so it is hit in practice.
            //
            // Both are the same rule: if the VMO's committed frame for this
            // index is not the frame in the PTE, drop the PTE instead of
            // updating it. The next write re-faults into `commit_page(WRITE)`,
            // which performs the copy the read-only PTE existed to force.
            // Never-faulted leaves are left untouched (`query` -> NotMapped),
            // so a huge PROT_NONE reservation stays cheap.
            let vmo_page_idx = (inner.vmo_offset + i * PAGE_SIZE) / PAGE_SIZE;
            let unowned_frame = match leaf {
                Ok((paddr, _, _)) => self.vmo.committed_paddr(vmo_page_idx) != Some(paddr),
                Err(_) => false,
            };
            if unowned_frame && new_flags.contains(MMUFlags::WRITE) {
                pg_table.unmap_no_shootdown(va).ignore().unwrap();
                if cfg!(feature = "libos") {
                    dropped.push(i);
                }
            } else {
                let updated = pg_table.update_no_shootdown(va, None, Some(new_flags));
                // Nothing was mapped here (a page that was never faulted in, or
                // one `map` skipped because it had no access bits). On hardware
                // the next access faults it in; libos has no fault path, so it
                // has to be mapped now that it may be touched.
                if cfg!(feature = "libos")
                    && matches!(updated, Err(PagingError::NotMapped))
                    && new_flags.intersects(MMUFlags::RXW)
                {
                    dropped.push(i);
                }
                updated.ignore().unwrap();
            }
            i += 1;
        }
        if start_index < end_index {
            pg_table.remote_flush_all();
        }
        drop(pg_table);
        drop(inner);
        if !dropped.is_empty() {
            self.recommit_dropped(&dropped);
        }
    }

    /// Re-map the pages [`protect`](Self::protect) had to drop, for a build
    /// with no demand paging.
    ///
    /// On hardware the dropped PTE IS the mechanism: the next store faults and
    /// `commit_page(WRITE)` performs the copy the read-only PTE existed to
    /// force. libos has no page-fault path at all — its `PageTable` is a thin
    /// wrapper over the HOST's mmap/munmap/mprotect and nothing turns the
    /// resulting SIGSEGV back into a fault — so an absent page kills the whole
    /// kernel at the first access. The copy has to happen here instead, at the
    /// same moment, with the new flags already stored in `inner.flags`.
    fn recommit_dropped(&self, indices: &[usize]) {
        let _ = self.vmo.commit_pages_with(&mut |commit| {
            let inner = self.inner.lock();
            let mut page_table = self.page_table.lock();
            let page_num = inner.size / PAGE_SIZE;
            let vmo_offset = inner.vmo_offset / PAGE_SIZE;
            for &i in indices {
                if i >= page_num {
                    continue;
                }
                let paddr = commit(vmo_offset + i, inner.flags[i])?;
                page_table
                    .map(
                        Page::new_aligned(inner.addr + i * PAGE_SIZE, BASE_PAGE_SIZE),
                        paddr,
                        leaf_flags(paddr, inner.flags[i]),
                    )
                    .map_err(|_| ZxError::NO_MEMORY)?;
            }
            Ok(())
        });
    }

    /// `madvise(MADV_DONTNEED)` for the sub-range `[begin, end)` of this mapping:
    /// make every committed page read back as zero.
    ///
    /// We zero the frame IN PLACE through the VMO's `committed_paddr` (a physmap
    /// write), NOT by walking the current page table. That is the whole point:
    /// a page whose frame the VMO still owns but whose PTE was dropped or turned
    /// PROT_NONE is invisible to a page-table walk, so the earlier PTE-based
    /// zeroing skipped it — and mimalloc, reusing exactly such a page, found
    /// stale bytes where it assumes fresh OS zeros and aborted ("corrupted free
    /// list entry"). Zeroing in place also leaves the mapping and its frame
    /// intact, so a subsequent access neither faults through a now-stale
    /// per-page flag nor races a freed frame (the unmap+decommit variant did,
    /// turning the abort into a SIGSEGV).
    fn dontneed(&self, begin: VirtAddr, end: VirtAddr) {
        // Snapshot geometry under a brief lock; do NOT hold the mapping lock
        // across the VMO calls below (the borrow/mutex discipline forbids the
        // mapping->VMO lock nesting that would otherwise deadlock a concurrent
        // range_change).
        let (map_addr, vmo_offset_pages) = {
            let inner = self.inner.lock();
            (inner.addr, inner.vmo_offset / PAGE_SIZE)
        };
        // Never zero a shared object (MAP_SHARED / wl_shm): that is another
        // process's live data, not this caller's private scratch.
        // What DONTNEED may discard depends on who else can see the pages:
        //
        // * a shared object (a file/memfd page cache, or anonymous memory
        //   shared across fork) is other mappers' data and the file's own
        //   contents: only this mapping's PTEs go, the pages stay (Linux
        //   drops the PTEs of a shared file mapping and re-faults the page
        //   cache). Zeroing it in place wiped a memfd for every mapper as
        //   soon as one mapping said DONTNEED (`firefox-probe`);
        // * a MAP_PRIVATE file mapping (a borrower, or a private snapshot)
        //   drops its private copies and re-reads the file on the next fault;
        // * only private anonymous memory is zeroed in place, which is what
        //   mimalloc / mozjemalloc rely on (see `sys_madvise`).
        //
        // `share_count` is kept as a second guard for objects mapped more
        // than once; it only ever grows, so it errs towards "shared".
        let shared = self.vmo.is_shared_object() || self.vmo.share_count() > 1;
        let discard = !shared && (self.vmo.is_borrower() || self.vmo.is_file_backed());
        let start = round_down_pages(begin.max(map_addr));
        let end = round_down_pages(end);
        if start >= end {
            return;
        }
        // (1) Drop the PTEs for the whole range — but NOT the frames — with ONE
        //     cross-CPU shootdown at the end (mmu-gather), exactly as
        //     `unmap_cont` does.
        //
        //     This loop used to call `GenericPageTable::unmap`, the *shooting*
        //     variant, once per 4 KiB page, and to take the page-table lock
        //     once per page as well. `unmap`'s own doc-comment says what that
        //     costs: "Range operations use `unmap_no_shootdown` in a loop plus
        //     one `remote_flush_all` instead — a synchronous shootdown per page
        //     is O(pages x ack-wait) and livelocks when a peer can't ack." Each
        //     shootdown is an IPI to every CPU running this address space plus
        //     a spin-wait for every one of their acks, so the cost is
        //     O(pages x CPUs): invisible next to QEMU's handful of vCPUs and
        //     brutal on a real desktop. mozjemalloc purges with
        //     `MADV_DONTNEED` continuously, so a browser pays it continuously.
        //
        //     The PTEs go first, and the frames are only touched in (2), after
        //     the flush. That ordering is also what makes the `discard` branch
        //     below safe to batch: a frame handed back to the allocator can no
        //     longer be reached through a stale TLB entry on another CPU,
        //     because there are none left by then. (The old code decommitted a
        //     page *before* unmapping it, so it had that window open per page.)
        //
        //     Dropping the PTE rather than only zeroing is the fix for the
        //     original abort: the page table could still map this VA to a frame
        //     the VMO no longer tracks (`committed_paddr == None`), so zeroing
        //     through the VMO missed it and the old bytes kept being served.
        //     Unmapping forces the next touch to re-resolve through the VMO.
        {
            let mut pg = self.page_table.lock();
            let mut va = start;
            let mut any_unmapped = false;
            while va < end {
                va += match pg.unmap_no_shootdown(va) {
                    Ok(_) => {
                        any_unmapped = true;
                        PAGE_SIZE
                    }
                    // An absent table: none of it is mapped (`unmap_cont`).
                    Err(PagingError::NotMapped) => pg.unmapped_span(va).clamp(PAGE_SIZE, end - va),
                    Err(_) => PAGE_SIZE,
                };
            }
            if any_unmapped {
                pg.remote_flush_all();
            }
        }
        // (2) Now make the pages read back as zero. This reaches a committed
        //     page whose PTE was dropped / turned PROT_NONE, which a page-table
        //     walk cannot see. We deliberately do NOT free frames outside the
        //     `discard` branch (the decommit-everything variant did, and
        //     freeing one the allocator still used turned the abort into a
        //     SIGSEGV).
        let first_vmo_page = vmo_offset_pages + (start - map_addr) / PAGE_SIZE;
        if discard {
            // ONE call for the whole range, not one per page. `decommit` runs
            // its own `RangeChangeOp::Unmap` pass over every mapping of the
            // VMO and ends it with a single `remote_flush_all`
            // (`apply_range_change_locked`), so a per-page call meant a
            // per-page cross-CPU shootdown by a second route. The range is
            // contiguous in the VMO by construction — `vmo_page` advanced by
            // exactly one per page — so this covers the same pages.
            //
            // Clamped to the object: a mapping outlives the pages it covers
            // (`zx_vmo_set_size` shrinks under it, `ZX_VM_ALLOW_FAULTS` maps
            // past the end from the start), and `decommit` refuses a range
            // that leaves the object rather than silently doing part of it --
            // which would drop the pages that ARE there along with the ones
            // that are not.
            let vmo_pages = self.vmo.len() / PAGE_SIZE;
            let first = first_vmo_page.min(vmo_pages);
            let last = (first_vmo_page + (end - start) / PAGE_SIZE).min(vmo_pages);
            if last > first {
                let _ = self
                    .vmo
                    .decommit(first * PAGE_SIZE, (last - first) * PAGE_SIZE);
            }
        } else {
            // Private anonymous: the frames go back (`vmar/discard.rs`).
            self.dontneed_private(first_vmo_page, first_vmo_page + (end - start) / PAGE_SIZE);
        }
    }

    fn size(&self) -> usize {
        self.inner.lock().size
    }

    fn addr(&self) -> VirtAddr {
        self.inner.lock().addr
    }

    fn end_addr(&self) -> VirtAddr {
        self.inner.lock().end_addr()
    }

    /// Get MMUFlags of this VmMapping.
    pub fn get_flags(&self, vaddr: usize) -> ZxResult<MMUFlags> {
        if self.contains(vaddr) {
            let page_id = (vaddr - self.addr()) / PAGE_SIZE;
            Ok(self.inner.lock().flags[page_id])
        } else {
            Err(ZxError::NO_MEMORY)
        }
    }

    /// The backing object and the byte offset inside it that `vaddr` names,
    /// or `None` when `vaddr` lies outside this mapping.
    ///
    /// This is the pair Linux calls "inode + offset", and it is what a futex
    /// shared between processes has to be keyed by: two processes mapping the
    /// same object at different addresses must land on the same kernel-side
    /// queue. See `linux_object::sync::shared_futex`.
    pub fn vmo_and_offset(&self, vaddr: VirtAddr) -> Option<(Arc<VmObject>, usize)> {
        let inner = self.inner.lock();
        if vaddr < inner.addr || vaddr >= inner.addr + inner.size {
            return None;
        }
        Some((self.vmo.clone(), inner.vmo_offset + (vaddr - inner.addr)))
    }

    /// [`vmo_and_offset`](Self::vmo_and_offset) plus how many bytes of this
    /// mapping lie from `vaddr` to its end: what a guest's memory slot (KVM's
    /// `SET_USER_MEMORY_REGION`) maps, one mapping at a time.
    pub fn vmo_span(&self, vaddr: VirtAddr) -> Option<(Arc<VmObject>, usize, usize)> {
        let inner = self.inner.lock();
        if vaddr < inner.addr || vaddr >= inner.addr + inner.size {
            return None;
        }
        let off = vaddr - inner.addr;
        Some((self.vmo.clone(), inner.vmo_offset + off, inner.size - off))
    }

    /// query vaddr's PhysAddr, PhysAddr, PageSize.
    pub fn query_vaddr(&self, vaddr: usize) -> PagingResult<(PhysAddr, MMUFlags, PageSize)> {
        self.page_table.lock().query(vaddr)
    }

    /// Write `buf` through this mapping if `vaddr..vaddr+buf.len()` lies fully
    /// inside it; returns `Ok(false)` (without writing) when it does not, so a
    /// caller holding a cached mapping can fall back to a fresh lookup. Lets
    /// hot writers (ELF relocation applies thousands of 8-byte writes to the
    /// same GOT/PLT mapping) skip the per-write VMAR-tree scan.
    pub fn write_memory_if_contains(&self, vaddr: usize, buf: &[u8]) -> ZxResult<bool> {
        let vmo_offset = {
            let inner = self.inner.lock();
            if vaddr < inner.addr || vaddr + buf.len() > inner.addr + inner.size {
                return Ok(false);
            }
            vaddr - inner.addr + inner.vmo_offset
        };
        self.vmo.write(vmo_offset, buf)?;
        Ok(true)
    }

    /// Update or unmap this mapping's PTEs for a VMO range, waiting for the
    /// mapping lock instead of skipping a contended mapper.
    pub(super) fn range_change_blocking(&self, offset: usize, len: usize, op: RangeChangeOp) {
        let inner = self.inner.lock();
        apply_range_change_locked(self, &inner, offset, len, op);
    }

    /// Handle page fault happened on this VmMapping.
    pub(crate) fn handle_page_fault(&self, vaddr: VirtAddr, access_flags: MMUFlags) -> ZxResult {
        let vaddr = round_down_pages(vaddr);
        let cow_fault_seq = if access_flags.contains(MMUFlags::WRITE) {
            self.vmo.cow_fault_seq()
        } else {
            0
        };
        // Snapshot the decommit generation BEFORE committing. `cow_fault_seq`
        // guards write faults against fork; this guards faults of EITHER kind
        // against a `decommit` landing between the `commit_page` below and the
        // PTE install further down. Three callers reach it: `dontneed`
        // (madvise(MADV_DONTNEED) over a file mapping, which mozjemalloc and
        // mimalloc issue continuously), `cache_truncate` (truncate(2) on a
        // mapped file, which decommits the shared page cache out from under
        // every borrower), and ZX_VMO_OP_DECOMMIT. Decommit frees
        // the frames and then unmaps every PTE that points at them -- which
        // cannot reach this fault's PTE, since it does not exist yet -- so
        // without this the fault publishes a mapping onto a frame the
        // allocator has already given to somebody else.
        let decommit_seq = self.vmo.decommit_snapshot();
        // Resolved BEFORE taking `self.inner`: it acquires the VMO family lock,
        // and the established discipline is to never hold the mapping lock
        // while taking a VMO lock.
        let (vmo_offset, mut flags) = {
            let inner = self.inner.lock();
            // Same coverage check as the post-`commit_page` re-validation
            // below. `cut()` can zero `size` / shrink `flags` while another
            // CPU is in this fault; indexing first was a TOCTOU panic
            // (page_idx OOB, or `vaddr - addr` wrapping).
            if inner.size == 0 || vaddr < inner.addr || vaddr >= inner.end_addr() {
                return Ok(());
            }
            let offset = vaddr - inner.addr;
            let page_idx = offset / PAGE_SIZE;
            if page_idx >= inner.flags.len() {
                return Ok(());
            }
            (offset + inner.vmo_offset, inner.flags[page_idx])
        };
        // What the mapping recorded for this page, kept to re-check below.
        let recorded_flags = flags;
        // User mappings always carry USER, even if a PROT_NONE mmap stored
        // empty flags and a later mprotect only copied RXW. The hardware
        // #PF error code for a ring-3 access includes USER, and the check
        // below is a subset test of the whole mask.
        if self.permissions.contains(MMUFlags::USER) {
            flags.insert(MMUFlags::USER);
        }
        // Into the flags the page is mapped with, not only into the check: a
        // read of a `PROT_WRITE` page drops `WRITE` below, and without `READ`
        // it would be mapped granting nothing and fault again for ever.
        flags = fault_grants(flags);
        // error!("page fault: addr = {:x}, access_flag = {:?}, flags = {:?}", vaddr, access_flags, flags);
        if !flags.contains(access_flags) {
            return Err(ZxError::ACCESS_DENIED);
        }
        // 当 PF 发生的时候，如果只要求读权限，则即便可写也现只给读权限。
        // 这是由于 COW 会去掉写权限来在写的时候触发 PF，如果直接把 flags 放进去，会导致 COW 的这个操作失效。
        if !access_flags.contains(MMUFlags::WRITE) {
            flags.remove(MMUFlags::WRITE);
        }
        // A fault on a file mapping is about to read one page and then
        // `fault_around` the next fifteen, each read on its own: sixteen
        // filesystem walks, and on the polled disk drivers two 4 KiB device
        // commands before the block cache's read-ahead even starts, plus the
        // read-ahead itself. Make the whole window resident with ONE source
        // read first, so the commits below are hits. Best effort and
        // map-nothing: it only fills the object (a borrower: its page cache),
        // and a page it could not fill is read by `commit_page` as before.
        // Write faults get it too: relocations walk a library's data pages
        // one write fault each, and each of those was a 4 KiB command.
        if self.vmo.is_file_backed_or_borrower() {
            self.vmo.prefill(vmo_offset / PAGE_SIZE, FAULT_AROUND_PAGES);
        }
        let paddr = self.vmo.commit_page(vmo_offset / PAGE_SIZE, access_flags)?;
        let flags = leaf_flags(paddr, flags);
        // error!("paddr = {:x}", paddr);
        fault_publish_hook(vaddr);
        {
            // RE-CHECK under the mapping lock that this mapping still covers
            // `vaddr`, and covers it at the same VMO offset, before installing
            // the PTE.
            //
            // The window is real and was observed live: the mapping lock is
            // released above, and `Vmar::handle_page_fault` deliberately drops
            // the VMAR lock too (it only clones the Arc), so a concurrent
            // munmap / MAP_FIXED / mremap / execve can run `cut()` on this very
            // mapping while `commit_page` is off doing a (polled, multi-ms)
            // disk read. `cut()` unmaps the range and then narrows or zeroes
            // addr/size -- and we would come back and map the page ANYWAY,
            // leaving a live writable PTE with no VmMapping behind it.
            //
            // That orphan is not theoretical: an xfsettingsd fault dump showed
            // 0x507e490 resolving to pa=0xc249000 with READ|WRITE|USER while
            // the VMAR held nothing between 0x506a000 and 0x5080000, and the
            // surviving neighbour [0x5080000,0x5082000) carried vmo_offset=0x2000
            // over a vmo_len=0x4000 -- the signature of exactly this prefix cut.
            // Userspace then writes through the orphan PTE into a frame the
            // kernel considers free, and dies at the first page past it.
            //
            // Lock order is inner -> page_table, matching `cut()`; never the
            // reverse. Returning Ok simply retries the faulting instruction:
            // if a mapping still covers the address the retry resolves it, and
            // if none does, Vmar::handle_page_fault answers NOT_FOUND and the
            // process takes an honest SIGSEGV.
            let inner = self.inner.lock();
            if inner.size == 0
                || vaddr < inner.addr
                || vaddr >= inner.end_addr()
                || (vaddr - inner.addr) + inner.vmo_offset != vmo_offset
            {
                return Ok(());
            }
            // The protection, too: an `mprotect` that ran while the page was
            // being committed found no PTE to change, so installing with the
            // flags read before it would hand back the access it just took
            // away (a WRITE onto a page made read-only: a GC write barrier or
            // a JIT's W^X flip missing its fault). The retry sees the new
            // flags.
            if inner.flags[(vaddr - inner.addr) / PAGE_SIZE] != recorded_flags {
                return Ok(());
            }
            if access_flags.contains(MMUFlags::WRITE) {
                let seq_after = self.vmo.cow_fault_seq();
                if seq_after != cow_fault_seq || (seq_after & 1) != 0 {
                    return Ok(());
                }
            }
            // `paddr` may belong to a decommitted range by now. Checked under
            // the mapping lock so the two orderings are both covered: a
            // decommit that already ran shows up as a changed generation, and
            // one that starts after this check blocks on this very lock in its
            // unmap pass (`range_change_blocking`) and so tears the PTE down
            // again as soon as it is installed.
            if !self.vmo.decommit_seq_intact(decommit_seq) {
                return Ok(());
            }
            let mut pg_table = self.page_table.lock();
            let mut res = pg_table.map(Page::new_aligned(vaddr, PageSize::Size4K), paddr, flags);
            if let Err(PagingError::AlreadyMapped) = res {
                res = pg_table.update(vaddr, Some(paddr), Some(flags)).map(|_| ());
            }
            // No frame for a page-table page is a shortage like no frame for
            // the page itself: the fault is retried after the OOM killer, not
            // answered with SIGSEGV for the thread that happened to touch it.
            res.map_err(|e| match e {
                PagingError::NoMemory => ZxError::NO_MEMORY,
                _ => ZxError::ACCESS_DENIED,
            })?;
        }
        // Fault-around: a non-write fault on a demand-paged region is almost
        // always the first of a run (code executing forward through a just-
        // mapped library, a reader walking a file mapping), and each miss costs
        // a full user trap + VMAR walk + commit + PTE install. Pre-commit and
        // pre-map the next few pages read-only so the run takes 1 trap per
        // 16 pages instead of per page. Best-effort: any error just stops it.
        if !access_flags.contains(MMUFlags::WRITE) {
            self.fault_around(vaddr);
        }
        Ok(())
    }

    /// Opportunistically commit + map the pages after `vaddr` (which the
    /// caller just resolved) with their WRITE bit removed, mirroring the
    /// CoW-preserving trick of the read-fault path: a later write still
    /// faults and goes through `commit_page(WRITE)` for its copy.
    ///
    /// Lock discipline matches `handle_page_fault`: candidates are gathered
    /// under the mapping lock, commits run with NO mapping lock held (they
    /// take the VMO family lock), and the PTE installs re-validate the
    /// mapping under the lock before touching the page table — a concurrent
    /// `cut()` makes this a silent no-op. Pages already mapped are SKIPPED
    /// (never downgraded: an existing PTE may carry a write-upgrade).
    fn fault_around(&self, vaddr: VirtAddr) {
        let mut targets = [(0usize, 0usize, MMUFlags::empty()); FAULT_AROUND_PAGES - 1];
        let mut n = 0;
        // Same window as the primary page, same guard: these commits also run
        // with no mapping lock held.
        let decommit_seq = self.vmo.decommit_snapshot();
        let (snap_addr, snap_vmo_offset) = {
            let inner = self.inner.lock();
            if inner.size == 0 || vaddr < inner.addr || vaddr >= inner.end_addr() {
                return;
            }
            for i in 1..FAULT_AROUND_PAGES {
                let va = vaddr + i * PAGE_SIZE;
                if va >= inner.end_addr() {
                    break;
                }
                let page_idx = (va - inner.addr) / PAGE_SIZE;
                let flags = inner.flags[page_idx];
                if !flags.contains(MMUFlags::READ) {
                    break; // PROT_NONE tail: nothing mappable further on
                }
                targets[n] = (va, (va - inner.addr + inner.vmo_offset) / PAGE_SIZE, flags);
                n += 1;
            }
            (inner.addr, inner.vmo_offset)
        };
        if n == 0 {
            return;
        }
        // Commit with READ access only: on a CoW clone this reads through to
        // the parent without forcing a copy, exactly like a read fault.
        let mut committed = [(0usize, 0usize, MMUFlags::empty()); FAULT_AROUND_PAGES - 1];
        let mut m = 0;
        for &(va, vmo_page, flags) in &targets[..n] {
            match self.vmo.commit_page(vmo_page, MMUFlags::READ) {
                Ok(paddr) => {
                    committed[m] = (va, paddr, flags);
                    m += 1;
                }
                Err(_) => break,
            }
        }
        if m == 0 {
            return;
        }
        // The same window as the primary page's, named by the first page.
        fault_publish_hook(vaddr + PAGE_SIZE);
        let inner = self.inner.lock();
        // Same re-validation as the primary page: a concurrent unmap /
        // MAP_FIXED may have cut or moved this mapping while we committed.
        if inner.size == 0 || inner.addr != snap_addr || inner.vmo_offset != snap_vmo_offset {
            return;
        }
        if !self.vmo.decommit_seq_intact(decommit_seq) {
            return;
        }
        let mut pg_table = self.page_table.lock();
        for &(va, paddr, flags) in &committed[..m] {
            if va >= inner.end_addr() {
                break;
            }
            // A page `mprotect` changed meanwhile is left to fault: it may
            // have become PROT_NONE (a guard page) while it was committed.
            if inner.flags[(va - inner.addr) / PAGE_SIZE] != flags {
                continue;
            }
            // Fresh installs only; AlreadyMapped (or any other error) is left
            // exactly as it was.
            let _ = pg_table.map(
                Page::new_aligned(va, PageSize::Size4K),
                paddr,
                leaf_flags(paddr, flags - MMUFlags::WRITE),
            );
        }
    }

    /// Clone VMO and map it to a new page table. (For Linux fork)
    ///
    /// Independent copy — NOT copy-on-write. The Zircon-style hidden-node COW
    /// tree mis-replicated the address space for a process that *runs* (rather
    /// than immediately `execve`s) after `fork`: openrc-init and its forked
    /// children faulted with SIGSEGV on writes to pages that fork should have
    /// provided (NULL / unmapped heap-BSS writes, and writes to pages whose COW
    /// copy never happened), while busybox — which always fork+exec's — never
    /// exercised it. We give the child a straight, independent copy of the
    /// parent VMO's current contents instead. It costs more memory and copy time
    /// than COW, but it is correct, and it leaves the PARENT completely untouched
    /// (no COW write-protect of its pages), so the forking process keeps writing
    /// to its own frames without faulting.
    ///
    /// "Current contents" only requires copying pages the parent has actually
    /// committed: an untouched page reads back exactly as it will re-fault in
    /// the child (file bytes for a demand-paged mapping, zeros for anonymous
    /// memory), so `fork_copy` skips it and keeps it lazy. Only when the VMO
    /// can't guarantee that (slices, pinned/contiguous, clone trees) do we fall
    /// back to the eager full read-copy.
    /// Try to give `fork` a copy-on-write snapshot of this mapping's VMO
    /// instead of a copy of its pages. `None` means the caller must fall back
    /// to the eager path.
    ///
    /// `fork_copy`, the previous behaviour, walks every resident frame,
    /// allocates a new one and `pmem_copy`s 4 KiB into it — `fork` is O(resident
    /// memory), so a process holding 100 MiB pays a 100 MiB copy every time it
    /// forks. Measured against Linux under the same emulator, forking with
    /// 16 MiB resident cost 70 ms here against 9.4 ms there, and the cost per
    /// resident MiB was 4.2x what a `memcpy` of that MiB costs on the same
    /// machine (the copy, plus a frame allocation per page, plus the page-table
    /// build). See docs/README-performance.md.
    ///
    /// `VmObject::create_child` is the Zircon snapshot clone: it moves this
    /// VMO's frames into a hidden shared parent, points both this VMO and the
    /// new child at it, and write-protects every existing mapping so the first
    /// write on either side faults and copies just that page.
    ///
    /// Two cases deliberately keep the old eager path:
    ///
    /// * **A VMO with more than one mapper.** `create_child` write-protects
    ///   *every* mapping of the object, which for a genuinely shared mapping
    ///   would silently convert another process's shared writes into private
    ///   copy-on-write ones. Forking a shared mapping is already wrong here
    ///   (the child gets a private copy either way); this keeps it exactly as
    ///   wrong as it was rather than adding a new way to break it.
    /// * **Anything `create_child` rejects** — contiguous, pinned or
    ///   non-cached objects — which it reports as an error.
    ///
    /// [`try_cow_child`](Self::try_cow_child) with its two halves timed
    /// separately.
    ///
    /// A copy-on-write fork of a process with 256 small mappings costs 4.9 ms on
    /// its FIRST fork -- the same order as Linux -- and 27 to 110 ms on every
    /// one after, resetting when the process is replaced by `exec`. The census
    /// in `/proc/perf/kernel` rules out the obvious explanations: the hidden
    /// nodes all collapse (0 live), no VMO leaks, and every fork takes the
    /// copy-on-write path rather than falling back to the eager copy. So the
    /// cost is inside one of these steps and grows for reasons the object graph
    /// does not show. These timers say which step, which is the one fact that
    /// cannot be deduced from the structure.
    fn try_cow_child_timed(&self) -> Option<Arc<VmObject>> {
        if !COW_FORK.load(Ordering::Relaxed) {
            return None;
        }
        if self.vmo.share_count() > 1 {
            return None;
        }
        let t0 = kernel_hal::timer::timer_now().as_nanos() as u64;
        let child = self.vmo.create_child(false, 0, self.vmo.len());
        let t1 = kernel_hal::timer::timer_now().as_nanos() as u64;
        FORK_NS_CREATE_CHILD.fetch_add(t1 - t0, Ordering::Relaxed);
        let child = child.ok()?;
        self.protect_for_cow();
        let t2 = kernel_hal::timer::timer_now().as_nanos() as u64;
        FORK_NS_PROTECT.fetch_add(t2 - t1, Ordering::Relaxed);
        Some(child)
    }

    #[allow(dead_code)]
    fn try_cow_child(&self) -> Option<Arc<VmObject>> {
        if !COW_FORK.load(Ordering::Relaxed) {
            return None;
        }
        if self.vmo.share_count() > 1 {
            return None;
        }
        let child = self.vmo.create_child(false, 0, self.vmo.len()).ok()?;
        // `create_child` now marks the VMO's fork write-protect window in a
        // sequence counter before it drops WRITE from every alias mapping and
        // publishes the hidden-node reshape. Any concurrent write fault that
        // races that window rechecks the sequence after `commit_page(WRITE)` and
        // retries instead of installing a writable PTE onto a now-shared frame.
        // Re-apply the local protect here anyway: `clone_map` holds neither this
        // mapping's `inner` nor the page table, so the pass cannot deadlock, and
        // keeping it preserves the old belt-and-suspenders guarantee for the
        // exact mapping the fork is cloning.
        self.protect_for_cow();
        Some(child)
    }

    /// Drop WRITE from every PTE of this mapping, taking the lock rather than
    /// skipping on contention. See [`VmMapping::try_cow_child`].
    fn protect_for_cow(&self) {
        let inner = self.inner.lock();
        let mut pg_table = self.page_table.lock();
        // `flags.len()` — which is `pages(size)`, rounded UP (see the
        // `VmMapping` constructor) — NOT `size / PAGE_SIZE`, which rounds down.
        // On a mapping whose size is not a whole number of pages the two differ
        // by one, and the page they differ by is the last one: rounding down
        // would leave it writable in the parent while the child already shares
        // its frame, which is precisely the corruption this function exists to
        // prevent. (`map_committed` has the same rounding-down habit; that is
        // pre-existing and left alone here.)
        let pages = inner.flags.len();
        // Deliberately unconditional. `create_child` has normally just done
        // this for every alias of the VMO, but keeping this explicit pass on
        // the mapping being forked preserves the local guarantee that no page
        // stays writable in the parent while the child shares its frame.
        //
        // Skipping pages whose PTE already reads non-writable (querying first)
        // was tried and reverted: it did not clearly pay for itself, and the one
        // pass that has to be exhaustive is a bad place to trade certainty for
        // a second read of the same state.
        for i in 0..pages {
            let mut flags = inner.flags[i];
            if !flags.contains(MMUFlags::WRITE) {
                continue; // mapping is not writable at all
            }
            flags.remove(MMUFlags::WRITE);
            pg_table
                .update_no_shootdown(inner.addr + i * PAGE_SIZE, None, Some(flags))
                .ignore()
                .unwrap();
        }
        // mmu-gather: one cross-CPU shootdown for the whole mapping, never one
        // per page (see `protect`).
        if pages > 0 {
            pg_table.remote_flush_all();
        }
    }

    fn clone_map(
        &self,
        page_table: Arc<Mutex<dyn GenericPageTable>>,
        cow_cache: &mut BTreeMap<u64, Arc<VmObject>>,
    ) -> ZxResult<Arc<Self>> {
        let _phase = ForkPhase::start();
        // Fast path: copy only the pages the parent has actually committed.
        // Untouched pages of a file-backed mapping stay lazy in the child and
        // fault in from the same file later; untouched anonymous pages stay
        // demand-zero. Without this, forking a process with large demand-paged
        // libraries (a Wayland compositor maps 100+ MiB of wlroots/Mesa) read
        // EVERY byte of EVERY mapped file from disk 4 KiB at a time — minutes
        // of wall-clock on polled AHCI — only for the child to execve() and
        // throw the copy away.
        // Lazy fast path: copy only the pages the parent has actually
        // committed; untouched pages of a file-backed mapping stay lazy in the
        // child and fault in from the same file later. Without this, forking a
        // compositor eagerly reads its ENTIRE mapped set (251 MiB across ~600
        // mappings observed on real hardware) from the polled disk, 4 KiB at a
        // time — many minutes per fork, unusable.
        //
        // History: this fast path was previously reverted because forks raced
        // the COW machinery with a "RefCell already mutably borrowed" panic in
        // vmo/paged.rs. The actual root cause was a drop-order bug in
        // get_inner/get_inner_mut: every call site destructures the returned
        // (borrow, guard) tuple, and pattern bindings drop in REVERSE order,
        // so the family mutex was released a few instructions BEFORE the
        // RefCell borrow died — any concurrent vmo op could then panic. That
        // is now fixed at the source (guard first, borrow second — see
        // paged.rs get_inner), making this fast path sound again.
        let new_vmo = if self.vmo.is_physical() || self.vmo.is_share_on_fork() {
            // A physical/device window (dumb buffer, dma-buf, or framebuffer
            // mapped via `new_physical`) is NOT per-process memory: it is a view
            // onto a fixed physical range. `fork` must SHARE it — both processes
            // see the same pixels — so hand the child a mapping over the SAME
            // VMObject. Copying it was doubly wrong: the child got a private
            // stale snapshot, and the eager fallback below read the range page-
            // by-page with `pmem_read`, which on a BAR/device range is
            // catastrophically slow and wedged the machine mid-fork (observed:
            // labwc's fork of swaybg/foot froze copying a mapping in the middle
            // of its 596-mapping address space).
            //
            // `is_share_on_fork` is the same rule for Linux MAP_SHARED memory —
            // anonymous MAP_SHARED, shared file mappings, SysV shm: the child
            // must see the parent's stores and vice versa. Copying these was a
            // silent ABI break (both SMP fairness probes read zero progress
            // from their hogs because the counters lived in a "shared" page
            // the fork had quietly privatized).
            self.vmo.clone()
        } else if let Some(existing) = cow_cache.get(&self.vmo.id()) {
            // A sibling mapping already produced the child for this source VMO
            // (a COW snapshot, or an eager copy when `create_child` is refused —
            // e.g. `share_count > 1`, which is exactly the many-mappings-one-VMO
            // case an mprotect/munmap split creates). Doing it per mapping is
            // what made fork O(M²): M full copies of one VMO, or M redundant
            // `create_child` mapper-walks. Reusing the one child collapses that
            // to O(M), and siblings sharing it also preserves the aliasing the
            // mappings had in the parent.
            existing.clone()
        } else {
            let child = if let Some(cow) = self.try_cow_child_timed() {
                cow
            } else {
                self.fork_eager_copy()?
            };
            // The same memory under the same name: a fork child's
            // `/proc/<pid>/maps` showed every private row as anonymous, its
            // executable and libraries included, and at offset 0.
            child.set_name(&self.vmo.name());
            child.set_file_offset(self.vmo.file_offset());
            cow_cache.insert(self.vmo.id(), child.clone());
            child
        };
        let mapping = Arc::new(VmMapping {
            inner: Mutex::new(self.inner.lock().clone()),
            permissions: self.permissions,
            page_table,
            vmo: new_vmo.clone(),
        });
        new_vmo.append_mapping(Arc::downgrade(&mapping));
        Ok(mapping)
    }

    /// Eager fork fallback: a private copy of this mapping's VMO, used when
    /// `create_child` is refused (contiguous, pinned, page-cache borrower, or a
    /// VMO with more than one mapper). Factored out of `clone_map` so the
    /// per-VMO dedup cache can wrap it — the many-mappings-over-one-VMO case
    /// lands here, and copying the whole VMO once per mapping is O(M²).
    fn fork_eager_copy(&self) -> ZxResult<Arc<VmObject>> {
        let eager_t0 = kernel_hal::timer::timer_now().as_nanos() as u64;
        FORK_EAGER_MAPPINGS.fetch_add(1, Ordering::Relaxed);
        FORK_EAGER_BYTES.fetch_add(self.vmo.len() as u64, Ordering::Relaxed);
        let _eager = EagerPhase(eager_t0);
        let forked = if FLAT_COW_FORK.load(Ordering::Relaxed) {
            self.vmo.fork_share()
        } else {
            self.vmo.fork_copy()
        };
        Ok(match forked {
            Ok(vmo) => vmo,
            // No frame (or no heap) for it: the full copy below would need
            // more of both.
            Err(ZxError::NO_MEMORY) => return Err(ZxError::NO_MEMORY),
            Err(_) => {
                // Eager full copy fallback (slices, contiguous, clone trees,
                // pinned or non-Origin vmos). `read` commits / fills from the
                // backing source as needed; `write` commits the fresh child
                // frames.
                warn!(
                    "fork: eager fallback copy of vmo len={:#x} (fork_copy unsupported)",
                    self.vmo.len()
                );
                let len = self.vmo.len();
                // `pages()` (round UP), not `len / PAGE_SIZE`: integer
                // division silently drops the final partial page, handing
                // the child a VMO one page SHORTER than the mapping that
                // will point at it. The child's mapping keeps the parent's
                // `size`, so its last page has no backing store and faults
                // as unmapped memory the moment it is touched -- a
                // heap/library region that simply ends early in the child.
                let new_vmo = discard::paged_like(&self.vmo, pages(len));
                let mut buf = vec![0u8; PAGE_SIZE];
                let mut off = 0;
                while off < len {
                    // The final chunk may be short; clamp so the read stays
                    // inside the source VMO and the write inside the new one.
                    let n = PAGE_SIZE.min(len - off);
                    self.vmo.read(off, &mut buf[..n])?;
                    new_vmo.write(off, &buf[..n])?;
                    off += PAGE_SIZE;
                }
                new_vmo
            }
        })
    }
}

impl VmMappingInner {
    fn end_addr(&self) -> VirtAddr {
        self.addr + self.size
    }
}

impl Drop for VmMapping {
    fn drop(&mut self) {
        // Before the `size == 0` return below: the VMO counts mappings, not
        // mapped bytes, and `unmap`/`clear` zero the size before letting the
        // mapping go, so after that return the count never comes down at all.
        // See `VmObject::forget_mapping`.
        self.vmo.forget_mapping();
        let (addr, size) = {
            let inner = self.inner.lock();
            (inner.addr, inner.size)
        };
        // `vmar.clear` / `destroy_internal` already unmapped and zeroed `size`
        // so the batched shootdown is not repeated here under an IRQ-off lock.
        if size == 0 {
            return;
        }
        trace!("VmMapping::drop: addr={:#x}, size={:#x}", addr, size);
        if let Err(err) = self.unmap() {
            error!(
                "VmMapping::drop: unmap failed for addr={:#x}, size={:#x}: {:?}",
                addr, size, err
            );
        }
    }
}

/// The base of kernel address space
/// In x86 fuchsia this is 0xffff_ff80_0000_0000 instead
#[cfg(all(target_os = "none", not(target_arch = "riscv64")))]
pub const KERNEL_ASPACE_BASE: u64 = 0xffff_ff02_0000_0000;
/// RISC-V runs Sv39, whose canonical upper half starts at
/// `0xffff_ffc0_0000_0000` — the `0xffff_ff02_0000_0000` the others use is in
/// the hole below it and cannot be represented in a page table at all. The
/// Linux ELF loader maps the executable's VMO into this aspace to read it
/// (`loader/mod.rs`), so the very first byte it read faulted:
/// `[KERNEL PAGE FAULT] vaddr=0xffffff0200000001 flags=READ rip=0x0`, then
/// `[KERNEL BUG] halting`, on every case of
/// `Linux Other Test Baremetal (riscv64)`.
///
/// This is the last-but-one 1 GiB of the address space, top-level entry 510.
/// `zCore/src/platform/riscv/boot_page_table.rs` installs a shared level-1
/// table there at boot and must keep agreeing with this constant; see its
/// `KERNEL_ASPACE_TABLE` for why an already-present entry is the whole point.
/// Entry 511 is deliberately left out so `base + size` cannot wrap to 0.
#[cfg(all(target_os = "none", target_arch = "riscv64"))]
pub const KERNEL_ASPACE_BASE: u64 = 0xffff_ffff_8000_0000;
/// Hosted (libos) builds run in a normal user process: keep the "kernel"
/// aspace inside the host's mappable range, above the mock PMEM window.
#[cfg(not(target_os = "none"))]
pub const KERNEL_ASPACE_BASE: u64 = 0x0000_0010_0000_0000;
/// The size of kernel address space
#[cfg(all(target_os = "none", not(target_arch = "riscv64")))]
pub const KERNEL_ASPACE_SIZE: u64 = 0x0000_0080_0000_0000;
/// The single 1 GiB covered by the shared level-1 table the boot page table
/// installs. The 512 GiB the other architectures use does not exist here —
/// Sv39's whole upper half is 256 GiB — and a gigabyte is far more than the
/// loader's temporary mappings need.
#[cfg(all(target_os = "none", target_arch = "riscv64"))]
pub const KERNEL_ASPACE_SIZE: u64 = 0x0000_0000_4000_0000;
/// Hosted (libos) kernel aspace size.
#[cfg(not(target_os = "none"))]
pub const KERNEL_ASPACE_SIZE: u64 = 0x0000_0010_0000_0000;
/// The base of user address space.
///
/// This MUST stay 0 (upstream moved it to 0x20_0000). The Linux ELF loader
/// places a program's image sub-VMAR with `allocate(None, ..)`, which lands at
/// the root VMAR's base, and then maps every PT_LOAD segment at its own
/// `p_vaddr` relative to that sub-VMAR. A non-PIE (ET_EXEC) binary such as the
/// static busybox carries absolute vaddrs (0x400000+), so a non-zero base
/// shifts the whole image while the addresses baked into its code do not
/// move: every shell died with a SIGSEGV on its first `.data`/`.bss` write
/// (`page fault @ 0x7d0a00 ... pc=0x750c5d`). The null-page/low-address
/// protection upstream wanted from a non-zero base is provided here by the
/// loader's PIE guard sub-VMAR (`PIE_LOAD_BASE`) and by `mmap_min_addr`
/// (`MMAP_MIN_ADDR` in linux-syscall) instead.
pub const USER_ASPACE_BASE: u64 = 0;
/// The base of a Zircon process's user address space.
///
/// This is Zircon's own `USER_ASPACE_BASE`. See [`VmAddressRegion::new_root_zircon`]
/// for why the Zircon personality cannot share the Linux personality's zero base.
pub const ZIRCON_USER_ASPACE_BASE: u64 = 0x0100_0000;
/// The size of user address space
#[cfg(target_arch = "riscv64")]
pub const USER_ASPACE_SIZE: u64 = (1u64 << 38) - USER_ASPACE_BASE;
#[cfg(not(target_arch = "riscv64"))]
pub const USER_ASPACE_SIZE: u64 = (1u64 << 47) - 4096 - USER_ASPACE_BASE;
/// The number of pages in a new process's main stack: 2048, i.e. 8 MiB.
///
/// This is Linux's `_STK_LIM`, and it is the number `RLIMIT_STACK` reports to
/// userspace (`linux_object::process::USER_STACK_SIZE`, which a `const` assert
/// in the ELF loader keeps equal to this). The two have to agree, because a C
/// library and a compiler both believe `RLIMIT_STACK`: it is what decides how
/// much stack a thread may use, and `-fstack-clash-protection` probes every
/// page of a large frame on the way down expecting all of it to be there.
///
/// It was 128 pages (512 KiB) and that is a sixteenth of what was advertised,
/// so an ordinary desktop program died on an ordinary frame. `halloy` (an IRC
/// client) took a `SIGSEGV` on real hardware inside `libvulkan.so.1` with
/// 453 KiB of stack already live and a 90 KiB frame to claim: its probe loop
/// (`orq $0,0xff8(%rsp)` / `cmp %rdx,%rsp` / `jne`) wrote at
/// `0x7ffffff7e028`, one page below the bottom of a 512 KiB stack, and the
/// guard page there turned the overflow into an undeliverable `SIGSEGV`
/// instead of growing the stack. 544 KiB of stack is nothing; a program is
/// entitled to the 8 MiB it was promised.
///
/// The mapping costs no memory: the loader maps it with `map_range=false` and
/// a paged VMO keeps its frames in a `BTreeMap`, so only the pages a process
/// actually touches are ever committed. What it costs is 8 MiB of the top of
/// a 128 TiB address space.
pub const USER_STACK_PAGES: usize = 2048;

#[cfg(test)]
#[path = "vmar_peak_tests.rs"]
mod vmar_peak_tests;

#[cfg(test)]
#[path = "vmar_placement_tests.rs"]
mod vmar_placement_tests;

#[cfg(test)]
mod tests {
    use super::*;

    /// `new_root` handed out its hosted window with a counter that only ever
    /// went up: `BASE + SIZE * i`, a TiB apiece, never reusing the window of a
    /// process that had gone. Only about 127 of them fit under the top of a
    /// 47-bit user address space, so the 128th root VMAR of the system's life
    /// got a base the host will not map -- and it failed *silently* there, with
    /// every later `mmap` into that window coming back `ENOMEM` from inside a
    /// page fault, in whatever unrelated code happened to run next. Caught by a
    /// test that creates two thousand processes: the failure landed on an ELF
    /// loader test hundreds of lines away.
    #[test]
    #[cfg(feature = "aspace-separate")]
    fn the_hosted_address_space_windows_are_reused() {
        // Each root is dropped before the next one is made, so one window would
        // be enough for all of these. With the counter, the run dies partway.
        for round in 0..aspace_window::WINDOWS + 8 {
            let vmar = VmAddressRegion::new_root();
            assert!(
                vmar.addr() + vmar.size <= VmAddressRegion::hosted_windows().end,
                "round {} got a window at {:#x}, past the top of the hosted range",
                round,
                vmar.addr()
            );
            let vmo = VmObject::new_paged(1);
            let flags = MMUFlags::READ | MMUFlags::WRITE | MMUFlags::USER;
            vmar.map_at(0, vmo, 0, 0x1000, flags)
                .expect("a reused window has to still be mappable");
        }
    }

    /// The hosted range is where guests live and nowhere the kernel runs:
    /// the libos fault bridge turns a `syscall` instruction into a guest
    /// trap by its address alone, so this process's own code -- the test
    /// binary, its libc, its stack -- must all lie outside the range, or a
    /// kernel syscall would be dressed up as a guest's and the kernel would
    /// hang on its own futex.
    #[test]
    #[cfg(feature = "aspace-separate")]
    fn the_hosted_windows_never_overlap_the_kernel_s_own_code() {
        let range = VmAddressRegion::hosted_windows();
        assert_eq!(range.start, aspace_window::BASE);
        assert_eq!(
            range.end,
            aspace_window::BASE + aspace_window::SIZE * aspace_window::WINDOWS
        );
        let here =
            the_hosted_windows_never_overlap_the_kernel_s_own_code as fn() as *const () as usize;
        assert!(
            !range.contains(&here),
            "this binary at {:#x} is inside {:#x?}",
            here,
            range
        );
        let on_the_stack = &range as *const _ as usize;
        assert!(
            !range.contains(&on_the_stack),
            "the stack at {:#x} is inside {:#x?}",
            on_the_stack,
            range
        );
        let in_libc = libc_address();
        assert!(
            !range.contains(&in_libc),
            "libc at {:#x} is inside {:#x?}",
            in_libc,
            range
        );
    }

    /// An address inside the host's C library, which is where the kernel's
    /// own syscalls come from.
    #[cfg(feature = "aspace-separate")]
    fn libc_address() -> usize {
        extern "C" {
            fn getpid() -> i32;
        }
        getpid as unsafe extern "C" fn() -> i32 as *const () as usize
    }

    /// Lets go of a thread this test parked, however the test ends.
    ///
    /// Four tests here block a scoped thread on a channel and release it at
    /// the end. But `std::thread::scope` joins on the way out, so an
    /// assertion that fails before the release never reaches it and the
    /// scope waits for a thread that will never wake: the test **hangs**
    /// instead of failing, and the whole binary hangs with it under
    /// `--test-threads=1`. A job the CI has to time out says a great deal
    /// less than a failing assertion with a test name on it. Releasing from
    /// a `Drop` runs on the unwinding path too.
    pub(super) struct Release(pub(super) std::sync::mpsc::Sender<()>);

    impl Drop for Release {
        fn drop(&mut self) {
            // The parked thread may have gone already, so this may fail.
            let _ = self.0.send(());
        }
    }

    /// Set by a test to stop a page fault in the window between `commit_page`
    /// and the PTE install; see `fault_publish_hook`. Global, and the test
    /// binary runs its tests in parallel threads, so every hook here filters
    /// on the faulting address — other tests' VMARs live elsewhere and pass
    /// straight through.
    #[allow(clippy::type_complexity)]
    pub(super) static FAULT_PUBLISH_HOOK: Mutex<Option<Arc<dyn Fn(VirtAddr) + Send + Sync>>> =
        Mutex::new(None);

    /// Clears [`FAULT_PUBLISH_HOOK`] however the test ends, panic included.
    pub(super) struct FaultPublishHookGuard;

    /// Only one test at a time may own [`FAULT_PUBLISH_HOOK`]: it is a single
    /// global and three tests install their own closure into it. The CI runs
    /// with `--test-threads=1`, which is exactly why a collision here would
    /// only ever show up on a developer's machine.
    pub(super) fn hook_turn() -> std::sync::MutexGuard<'static, ()> {
        static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());
        TURN.lock().unwrap_or_else(|e| e.into_inner())
    }

    impl Drop for FaultPublishHookGuard {
        fn drop(&mut self) {
            *FAULT_PUBLISH_HOOK.lock() = None;
        }
    }

    /// `range_is_mapped`: what a syscall asks before it dereferences a user
    /// pointer, and the question the obvious two-lookup version gets wrong.
    mod range_is_mapped {
        use super::*;

        /// A root VMAR with `[base, base+0x1000)` and `[base+0x2000, base+0x3000)`
        /// mapped and the page between them left unmapped -- the shape of any
        /// address space with two libraries and a gap.
        fn vmar_with_a_hole() -> (Arc<VmAddressRegion>, usize) {
            let vmar = VmAddressRegion::new_root();
            let base = vmar.addr();
            let vmo = VmObject::new_paged(1);
            let flags = MMUFlags::READ | MMUFlags::WRITE | MMUFlags::USER;
            vmar.map_at(0, vmo.clone(), 0, 0x1000, flags).unwrap();
            vmar.map_at(0x2000, vmo, 0, 0x1000, flags).unwrap();
            (vmar, base)
        }

        #[test]
        fn a_range_inside_one_mapping_is_mapped() {
            let (vmar, base) = vmar_with_a_hole();
            assert!(vmar.range_is_mapped(base, 1));
            assert!(vmar.range_is_mapped(base, 0x1000));
            assert!(vmar.range_is_mapped(base + 0xfff, 1));
        }

        /// The bug. The two ends both resolve, so `find_mapping(addr).is_some()
        /// && find_mapping(end).is_some()` answered yes -- and the page in
        /// between is not mapped at all. A syscall buffer of this shape used to
        /// get a green light and then take a kernel page fault with no fixup
        /// behind it, which is a kernel DoS reachable from any syscall.
        #[test]
        fn a_range_that_spans_a_hole_is_not_mapped() {
            let (vmar, base) = vmar_with_a_hole();
            let end = base + 0x2000;
            assert!(vmar.find_mapping(base).is_some(), "the first end resolves");
            assert!(vmar.find_mapping(end).is_some(), "so does the last");
            assert!(
                vmar.find_mapping(base + 0x1000).is_none(),
                "and the page between them is not mapped"
            );
            assert!(
                !vmar.range_is_mapped(base, 0x2001),
                "a range with an unmapped page in the middle is not mapped"
            );
        }

        /// ...but two mappings that abut must still be crossable, or a buffer
        /// straddling two adjacent `mmap`s gets a spurious EFAULT.
        #[test]
        fn a_range_that_spans_two_touching_mappings_is_mapped() {
            let vmar = VmAddressRegion::new_root();
            let base = vmar.addr();
            let vmo = VmObject::new_paged(1);
            let flags = MMUFlags::READ | MMUFlags::WRITE | MMUFlags::USER;
            vmar.map_at(0, vmo.clone(), 0, 0x1000, flags).unwrap();
            vmar.map_at(0x1000, vmo, 0, 0x1000, flags).unwrap();
            assert!(vmar.range_is_mapped(base, 0x2000));
            assert!(vmar.range_is_mapped(base + 0xfff, 2), "across the seam");
        }

        #[test]
        fn a_range_that_starts_or_ends_outside_any_mapping_is_not_mapped() {
            let (vmar, base) = vmar_with_a_hole();
            assert!(
                !vmar.range_is_mapped(base + 0x1000, 1),
                "starts in the hole"
            );
            assert!(!vmar.range_is_mapped(base, 0x1001), "runs into the hole");
            assert!(
                !vmar.range_is_mapped(base + 0x2fff, 2),
                "runs off the end of the last mapping"
            );
        }

        /// No byte is touched, so no mapping is needed -- what a zero-length
        /// `read` or `write` relies on.
        #[test]
        fn a_zero_length_range_needs_no_mapping_at_all() {
            let (vmar, base) = vmar_with_a_hole();
            assert!(vmar.range_is_mapped(base, 0));
            assert!(vmar.range_is_mapped(base + 0x1000, 0), "even in the hole");
            assert!(vmar.range_is_mapped(usize::MAX, 0));
        }

        /// A bounds check whose arithmetic overflows must refuse, not accept.
        /// The version this replaces answered `true` here.
        #[test]
        fn a_length_that_wraps_the_address_space_is_refused() {
            let (vmar, base) = vmar_with_a_hole();
            assert!(!vmar.range_is_mapped(usize::MAX, 2));
            assert!(!vmar.range_is_mapped(base, usize::MAX));
        }
    }

    #[test]
    fn create_child() {
        let root_vmar = VmAddressRegion::new_root();
        let child = root_vmar
            .allocate_at(0, 0x2000, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
            .expect("failed to create child VMAR");

        // test invalid argument
        assert_eq!(
            root_vmar
                .allocate_at(0x2001, 0x1000, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
                .err(),
            Some(ZxError::INVALID_ARGS)
        );
        assert_eq!(
            root_vmar
                .allocate_at(0x2000, 1, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
                .err(),
            Some(ZxError::INVALID_ARGS)
        );
        assert_eq!(
            root_vmar
                .allocate_at(0, 0x1000, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
                .err(),
            Some(ZxError::INVALID_ARGS)
        );
        assert_eq!(
            child
                .allocate_at(0x1000, 0x2000, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
                .err(),
            Some(ZxError::INVALID_ARGS)
        );
    }

    /// A valid virtual address base to mmap.
    const MAGIC: usize = 0xdead_beaf;

    #[test]
    #[allow(unsafe_code)]
    fn map() {
        let vmar = VmAddressRegion::new_root();
        let vmo = VmObject::new_paged(4);
        let flags = MMUFlags::READ | MMUFlags::WRITE;

        // A window past the end of the VMO is valid (Zircon maps it and lets
        // it fault); see `past_end_tests`. Misalignment is not.
        assert_eq!(
            vmar.map_at(0, vmo.clone(), 0x1000, 1, flags),
            Err(ZxError::INVALID_ARGS)
        );
        assert_eq!(
            vmar.map_at(0, vmo.clone(), 1, 0x1000, flags),
            Err(ZxError::INVALID_ARGS)
        );

        vmar.map_at(0, vmo.clone(), 0, 0x4000, flags).unwrap();
        vmar.map_at(0x12000, vmo.clone(), 0x2000, 0x1000, flags)
            .unwrap();

        unsafe {
            ((vmar.addr() + 0x2000) as *mut usize).write(MAGIC);
            assert_eq!(((vmar.addr() + 0x12000) as *const usize).read(), MAGIC);
        }
    }

    /// ```text
    /// +--------+--------+--------+--------+
    /// |           root              ....  |
    /// +--------+--------+--------+--------+
    /// |      child1     | child2 |
    /// +--------+--------+--------+
    /// | g-son1 | g-son2 |
    /// +--------+--------+
    /// ```
    struct Sample {
        root: Arc<VmAddressRegion>,
        child1: Arc<VmAddressRegion>,
        child2: Arc<VmAddressRegion>,
        grandson1: Arc<VmAddressRegion>,
        grandson2: Arc<VmAddressRegion>,
    }

    impl Sample {
        fn new() -> Self {
            let root = VmAddressRegion::new_root();
            let child1 = root
                .allocate_at(0, 0x2000, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
                .unwrap();
            let child2 = root
                .allocate_at(0x2000, 0x1000, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
                .unwrap();
            let grandson1 = child1
                .allocate_at(0, 0x1000, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
                .unwrap();
            let grandson2 = child1
                .allocate_at(0x1000, 0x1000, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
                .unwrap();
            Sample {
                root,
                child1,
                child2,
                grandson1,
                grandson2,
            }
        }
    }

    #[test]
    fn unmap_vmar() {
        let s = Sample::new();
        let base = s.root.addr();
        s.child1.unmap(base, 0x1000).unwrap();
        assert!(s.grandson1.is_dead());
        assert!(s.grandson2.is_alive());

        // partial overlap sub-region should fail.
        let s = Sample::new();
        let base = s.root.addr();
        assert_eq!(
            s.root.unmap(base + 0x1000, 0x2000),
            Err(ZxError::INVALID_ARGS)
        );

        // unmap nothing should success.
        let s = Sample::new();
        let base = s.root.addr();
        s.child1.unmap(base + 0x8000, 0x1000).unwrap();
    }

    /// A child may be as large as its parent, so sub-regions nested without
    /// limit, and `destroy` walks them one frame per level. The tower stops
    /// `ROOT_VMAR_MAX_HEIGHT` levels under the root with `OUT_OF_RANGE`.
    #[test]
    fn sub_regions_stop_at_the_root_max_height() {
        let root = VmAddressRegion::new_root();
        let mut vmar = root.clone();
        for level in 1..=ROOT_VMAR_MAX_HEIGHT {
            vmar = vmar
                .allocate_at(0, 0x1000, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
                .unwrap_or_else(|e| panic!("level {} refused: {:?}", level, e));
        }
        assert_eq!(
            vmar.allocate_at(0, 0x1000, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
                .err(),
            Some(ZxError::OUT_OF_RANGE)
        );
        root.destroy().unwrap();
        assert!(vmar.is_dead());
    }

    #[test]
    fn destroy() {
        let s = Sample::new();
        s.child1.destroy().unwrap();
        assert!(s.child1.is_dead());
        assert!(s.grandson1.is_dead());
        assert!(s.grandson2.is_dead());
        assert!(s.child2.is_alive());
        // address space should be released
        assert!(s
            .root
            .allocate_at(0, 0x1000, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
            .is_ok());
    }

    #[test]
    fn clear_destroys_children_and_keeps_root_alive() {
        // Sample only allocates sub-VMARs (no VMO mmap), so this is sandbox-safe.
        let s = Sample::new();
        s.root.clear().unwrap();
        assert!(s.child1.is_dead());
        assert!(s.grandson1.is_dead());
        assert!(s.grandson2.is_dead());
        assert!(s.child2.is_dead());
        assert!(s.root.is_alive());
        assert_eq!(s.root.count(), 0);
        assert_eq!(s.root.used_size(), 0);
        // Process-exit `clear` keeps the VMAR, unlike `destroy`.
        assert!(s
            .root
            .allocate_at(0, 0x1000, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
            .is_ok());
        assert_eq!(s.root.count(), 1);
    }

    #[test]
    fn unmap_mapping() {
        //   +--------+--------+--------+--------+--------+
        // 1 [--------------------------|xxxxxxxx|--------]
        // 2 [xxxxxxxx|-----------------]
        // 3          [--------|xxxxxxxx]
        // 4          [xxxxxxxx]
        let vmar = VmAddressRegion::new_root();
        let base = vmar.addr();
        let vmo = VmObject::new_paged(5);
        let flags = MMUFlags::READ | MMUFlags::WRITE;
        vmar.map_at(0, vmo, 0, 0x5000, flags).unwrap();
        assert_eq!(vmar.count(), 1);
        assert_eq!(vmar.used_size(), 0x5000);

        // 0. unmap none.
        vmar.unmap(base + 0x5000, 0x1000).unwrap();
        assert_eq!(vmar.count(), 1);
        assert_eq!(vmar.used_size(), 0x5000);

        // 1. unmap middle.
        vmar.unmap(base + 0x3000, 0x1000).unwrap();
        assert_eq!(vmar.count(), 2);
        assert_eq!(vmar.used_size(), 0x4000);

        // 2. unmap prefix.
        vmar.unmap(base, 0x1000).unwrap();
        assert_eq!(vmar.count(), 2);
        assert_eq!(vmar.used_size(), 0x3000);

        // 3. unmap postfix.
        vmar.unmap(base + 0x2000, 0x1000).unwrap();
        assert_eq!(vmar.count(), 2);
        assert_eq!(vmar.used_size(), 0x2000);

        // 4. unmap all.
        vmar.unmap(base + 0x1000, 0x1000).unwrap();
        assert_eq!(vmar.count(), 1);
        assert_eq!(vmar.used_size(), 0x1000);
    }

    #[test]
    #[allow(unsafe_code)]
    fn copy_on_write_update_mapping() {
        let vmar = VmAddressRegion::new_root();
        let vmo = VmObject::new_paged(1);
        vmo.test_write(0, 1);
        vmar.map_at(0, vmo.clone(), 0, PAGE_SIZE, MMUFlags::RXW)
            .unwrap();
        let child_vmo = vmo.create_child(false, 0, 1 * PAGE_SIZE).unwrap();
        // The clone was created after the map, so the two vmo share pages.
        assert_eq!(
            vmo.commit_page(0, MMUFlags::READ),
            child_vmo.commit_page(0, MMUFlags::READ)
        );
        assert_eq!(vmo.test_read(0), 1);
        assert_eq!(child_vmo.test_read(0), 1);
        unsafe {
            assert_eq!((vmar.addr() as *const u8).read(), 1);
        }
        vmo.test_write(0, 2);
        // Here, since the page was copied on write, the actual page used in the vmo should be changed.
        assert_ne!(
            vmo.commit_page(0, MMUFlags::READ),
            child_vmo.commit_page(0, MMUFlags::READ)
        );
        assert_eq!(vmo.test_read(0), 2);
        assert_eq!(child_vmo.test_read(0), 1);
        // The mapping should update to reflect this change.
        // Since we do not have page fault handler in the libOS,
        // so manually simulate the page fault before read to it
        vmar.handle_page_fault(vmar.addr(), MMUFlags::READ).unwrap();
        unsafe {
            assert_eq!((vmar.addr() as *const u8).read(), 2);
        }
    }

    #[test]
    fn create_child_blocks_on_locked_alias_mapping() {
        use std::{sync::mpsc, time::Duration};

        let vmar = VmAddressRegion::new_root_zircon();
        let vmo = VmObject::new_paged(1);
        vmo.test_write(0, 1);
        vmar.map_at(0, vmo.clone(), 0, PAGE_SIZE, MMUFlags::RXW)
            .unwrap();
        vmar.map_at(PAGE_SIZE, vmo.clone(), 0, PAGE_SIZE, MMUFlags::RXW)
            .unwrap();
        let base = vmar.addr();
        let alias = vmar.find_mapping(base + PAGE_SIZE).unwrap();

        let (locked_tx, locked_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release = Release(release_tx);
        let (done_tx, done_rx) = mpsc::channel();
        let mut child_vmo = None;
        std::thread::scope(|s| {
            let alias = alias.clone();
            s.spawn(move || {
                let _guard = alias.inner.lock();
                locked_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            });
            locked_rx.recv().unwrap();
            let vmo = vmo.clone();
            s.spawn(move || {
                done_tx.send(vmo.create_child(false, 0, PAGE_SIZE)).unwrap();
            });
            assert!(
                done_rx.recv_timeout(Duration::from_millis(50)).is_err(),
                "create_child must wait for the contended alias mapping before dropping WRITE"
            );
            drop(release);
            child_vmo = Some(
                done_rx
                    .recv_timeout(Duration::from_secs(1))
                    .unwrap()
                    .unwrap(),
            );
        });

        let child_vmo = child_vmo.unwrap();
        assert_eq!(child_vmo.test_read(0), 1);
        vmo.test_write(0, 2);
        assert_eq!(vmo.test_read(0), 2);
        assert_eq!(child_vmo.test_read(0), 1);
    }

    #[test]
    fn create_child_serializes_publish_window() {
        use std::{sync::mpsc, time::Duration};

        let vmar = VmAddressRegion::new_root_zircon();
        let vmo = VmObject::new_paged(1);
        vmo.test_write(0, 1);
        vmar.map_at(0, vmo.clone(), 0, PAGE_SIZE, MMUFlags::RXW)
            .unwrap();
        vmar.map_at(PAGE_SIZE, vmo.clone(), 0, PAGE_SIZE, MMUFlags::RXW)
            .unwrap();
        let alias = vmar.find_mapping(vmar.addr() + PAGE_SIZE).unwrap();

        let (locked_tx, locked_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release = Release(release_tx);
        let (first_tx, first_rx) = mpsc::channel();
        let (second_tx, second_rx) = mpsc::channel();
        let mut first_child = None;
        let mut second_child = None;
        std::thread::scope(|s| {
            let alias = alias.clone();
            s.spawn(move || {
                let _guard = alias.inner.lock();
                locked_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            });
            locked_rx.recv().unwrap();

            let first_vmo = vmo.clone();
            s.spawn(move || {
                first_tx
                    .send(first_vmo.create_child(false, 0, PAGE_SIZE))
                    .unwrap();
            });
            assert!(
                first_rx.recv_timeout(Duration::from_millis(50)).is_err(),
                "first create_child should be waiting for the contended alias mapping"
            );

            let second_vmo = vmo.clone();
            s.spawn(move || {
                second_tx
                    .send(second_vmo.create_child(false, 0, PAGE_SIZE))
                    .unwrap();
            });
            assert!(
                second_rx.recv_timeout(Duration::from_millis(50)).is_err(),
                "second create_child should wait behind the in-progress publish window"
            );

            drop(release);
            first_child = Some(
                first_rx
                    .recv_timeout(Duration::from_secs(1))
                    .unwrap()
                    .unwrap(),
            );
            second_child = Some(
                second_rx
                    .recv_timeout(Duration::from_secs(1))
                    .unwrap()
                    .unwrap(),
            );
        });

        let first_child = first_child.unwrap();
        let second_child = second_child.unwrap();
        assert_eq!(first_child.test_read(0), 1);
        assert_eq!(second_child.test_read(0), 1);
        vmo.test_write(0, 2);
        assert_eq!(vmo.test_read(0), 2);
        assert_eq!(first_child.test_read(0), 1);
        assert_eq!(second_child.test_read(0), 1);
    }

    /// A decommitted page is gone for every mapper: the object's own mapping
    /// and a borrower's both re-fault into a fresh zero page afterwards (the
    /// libOS page table cannot be queried, so the effect is observed through
    /// the mappings themselves, the way `copy_on_write_update_mapping` does).
    #[test]
    fn decommit_unmaps_every_mapping() {
        let vmar = VmAddressRegion::new_root_zircon();
        let vmo = VmObject::new_paged(2);
        vmo.test_write(1, 7);
        vmar.map_at(0, vmo.clone(), 0, 2 * PAGE_SIZE, MMUFlags::READ)
            .unwrap();
        let addr = vmar.addr() + PAGE_SIZE;
        vmar.handle_page_fault(addr, MMUFlags::READ).unwrap();
        unsafe {
            assert_eq!((addr as *const u8).read(), 7);
        }
        // A borrower over the same object, mapped and faulted too.
        let borrower = VmObject::new_paged_borrowing(2, vmo.clone(), 0);
        vmar.map_at(
            4 * PAGE_SIZE,
            borrower.clone(),
            0,
            2 * PAGE_SIZE,
            MMUFlags::READ,
        )
        .unwrap();
        let baddr = vmar.addr() + 5 * PAGE_SIZE;
        vmar.handle_page_fault(baddr, MMUFlags::READ).unwrap();
        unsafe {
            assert_eq!(
                (baddr as *const u8).read(),
                7,
                "the borrower reads the cache's frame"
            );
        }

        vmo.decommit(PAGE_SIZE, PAGE_SIZE).unwrap();
        assert!(vmo.committed_paddr(1).is_none());
        // Both mappings were told to drop the page; a new fault brings a
        // fresh zero page, not the freed frame's bytes.
        vmar.handle_page_fault(addr, MMUFlags::READ).unwrap();
        unsafe {
            assert_eq!(
                (addr as *const u8).read(),
                0,
                "own mapping still saw the freed frame"
            );
        }
        vmar.handle_page_fault(baddr, MMUFlags::READ).unwrap();
        unsafe {
            assert_eq!(
                (baddr as *const u8).read(),
                0,
                "borrower still saw the freed frame"
            );
        }
        assert_eq!(vmo.test_read(1), 0);
    }

    /// Regression test for issue #1263.
    ///
    /// A fault resolves its frame with `commit_page` and publishes it later,
    /// with no VMO lock held in between. `decommit` frees the frames and then
    /// unmaps every PTE that points at them — every PTE that *exists*, which
    /// does not include the one this fault is still carrying. Before the
    /// decommit generation, the fault came back and mapped the freed frame
    /// anyway, leaving userspace writing into memory the allocator had already
    /// handed to somebody else.
    ///
    /// The window is only reachable through `fault_publish_hook`: anything
    /// else that could stall the fault holds a lock `decommit`'s unmap pass
    /// needs, so the two would serialize and the race would never happen.
    #[test]
    fn page_fault_never_publishes_a_decommitted_frame() {
        use std::{
            sync::{mpsc, Mutex as StdMutex},
            time::Duration,
        };

        let vmar = VmAddressRegion::new_root_zircon();
        let vmo = VmObject::new_paged(1);
        vmo.test_write(0, 7);
        vmar.map_at(0, vmo.clone(), 0, PAGE_SIZE, MMUFlags::READ)
            .unwrap();
        let addr = vmar.addr();
        let mapping = vmar.find_mapping(addr).unwrap();

        let _turn = hook_turn();
        let (reached_tx, reached_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release = Release(release_tx);
        let reached_tx = StdMutex::new(reached_tx);
        let release_rx = StdMutex::new(release_rx);
        let fired = AtomicBool::new(false);
        *FAULT_PUBLISH_HOOK.lock() = Some(Arc::new(move |va: VirtAddr| {
            // Once, and only for this test's mapping.
            if va != addr || fired.swap(true, Ordering::SeqCst) {
                return;
            }
            reached_tx.lock().unwrap().send(()).unwrap();
            release_rx.lock().unwrap().recv().unwrap();
        }));
        let _hook_guard = FaultPublishHookGuard;

        std::thread::scope(|s| {
            let vmar = vmar.clone();
            s.spawn(move || {
                vmar.handle_page_fault(addr, MMUFlags::READ).unwrap();
            });
            // The fault now holds a frame it has not published yet.
            reached_rx.recv_timeout(Duration::from_secs(60)).unwrap();
            vmo.decommit(0, PAGE_SIZE).unwrap();
            assert!(vmo.committed_paddr(0).is_none());
            drop(release);
        });

        // The libOS page table cannot be queried, but `update` reports a page
        // with no host mapping as `NotMapped`, which answers the only question
        // here: did the fault install a PTE after all?
        let published = mapping
            .page_table
            .lock()
            .update(addr, None, Some(MMUFlags::READ))
            .is_ok();
        assert!(
            !published,
            "the fault published a PTE onto a frame `decommit` had already freed"
        );
    }

    /// The same window, reached through the other two operations that free
    /// frames.
    ///
    /// `decommit` has had the guard since issue #1263. `zx_vmo_set_size` down
    /// and `zx_vmo_op_range(ZX_VMO_OP_ZERO)` over a whole page free frames
    /// just as surely, and a fault that is between `commit_page` and its PTE
    /// install cannot be reached by their unmap pass either -- its PTE does
    /// not exist yet. Without the window the fault came back and published a
    /// frame that was already in the allocator's hands.
    ///
    /// `op` is the operation under test; it must leave page 0 of `vmo`
    /// uncommitted.
    fn fault_never_publishes_a_freed_frame(resizable: bool, op: fn(&Arc<VmObject>)) {
        use std::{
            sync::{mpsc, Mutex as StdMutex},
            time::Duration,
        };

        let _turn = hook_turn();
        let vmar = VmAddressRegion::new_root_zircon();
        let vmo = VmObject::new_paged_with_resizable(resizable, 1);
        vmo.test_write(0, 7);
        vmar.map_at(0, vmo.clone(), 0, PAGE_SIZE, MMUFlags::READ)
            .unwrap();
        let addr = vmar.addr();
        let mapping = vmar.find_mapping(addr).unwrap();

        let (reached_tx, reached_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release = Release(release_tx);
        let reached_tx = StdMutex::new(reached_tx);
        let release_rx = StdMutex::new(release_rx);
        let fired = AtomicBool::new(false);
        *FAULT_PUBLISH_HOOK.lock() = Some(Arc::new(move |va: VirtAddr| {
            if va != addr || fired.swap(true, Ordering::SeqCst) {
                return;
            }
            reached_tx.lock().unwrap().send(()).unwrap();
            release_rx.lock().unwrap().recv().unwrap();
        }));
        let _hook_guard = FaultPublishHookGuard;

        std::thread::scope(|s| {
            let vmar = vmar.clone();
            s.spawn(move || {
                // Whatever the fault decides, it must not be a published PTE.
                let _ = vmar.handle_page_fault(addr, MMUFlags::READ);
            });
            // A generous deadline, because it only decides how long we wait
            // before calling a live run a hang: the fault is parked in the
            // hook and nothing else here can take longer.
            reached_rx.recv_timeout(Duration::from_secs(60)).unwrap();
            op(&vmo);
            assert!(
                vmo.committed_paddr(0).is_none(),
                "the operation under test did not free the frame"
            );
            drop(release);
        });

        let published = mapping
            .page_table
            .lock()
            .update(addr, None, Some(MMUFlags::READ))
            .is_ok();
        assert!(
            !published,
            "the fault published a PTE onto a frame that had already been freed"
        );
    }

    #[test]
    fn page_fault_never_publishes_a_frame_a_shrink_freed() {
        fault_never_publishes_a_freed_frame(true, |vmo| vmo.set_len(0).unwrap());
    }

    #[test]
    fn page_fault_never_publishes_a_frame_a_zero_freed() {
        fault_never_publishes_a_freed_frame(false, |vmo| vmo.zero(0, PAGE_SIZE).unwrap());
    }

    /// The decommit window stays open until the last stale PTE is gone, not
    /// just until the frames are released: a fault that starts while the unmap
    /// pass is still running must not trust its snapshot either.
    #[test]
    fn decommit_window_stays_open_through_the_unmap_pass() {
        use std::{sync::mpsc, time::Duration, time::Instant};

        let vmar = VmAddressRegion::new_root_zircon();
        let vmo = VmObject::new_paged(1);
        vmo.test_write(0, 7);
        vmar.map_at(0, vmo.clone(), 0, PAGE_SIZE, MMUFlags::READ)
            .unwrap();
        let mapping = vmar.find_mapping(vmar.addr()).unwrap();
        assert!(vmo.decommit_snapshot().is_some(), "quiescent to start with");

        let (locked_tx, locked_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release = Release(release_tx);
        let (done_tx, done_rx) = mpsc::channel();
        std::thread::scope(|s| {
            let mapping = mapping.clone();
            s.spawn(move || {
                let _guard = mapping.inner.lock();
                locked_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            });
            locked_rx.recv().unwrap();

            let decommitter = vmo.clone();
            s.spawn(move || {
                done_tx.send(decommitter.decommit(0, PAGE_SIZE)).unwrap();
            });
            let deadline = Instant::now() + Duration::from_secs(5);
            while vmo.decommit_snapshot().is_some() {
                assert!(Instant::now() < deadline, "decommit never opened a window");
                std::thread::yield_now();
            }
            // Blocked in the unmap pass on the mapping lock above, so the
            // window is open with the frames already gone.
            assert!(
                done_rx.recv_timeout(Duration::from_millis(50)).is_err(),
                "decommit should be waiting for the contended mapping"
            );
            assert!(vmo.decommit_snapshot().is_none());
            drop(release);
            done_rx
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .unwrap();
        });
        assert!(
            vmo.decommit_snapshot().is_some(),
            "the window must close once the unmap pass is done"
        );
    }

    /// A borrower's faults publish the page cache's frames, so a decommit on
    /// the cache has to invalidate them — the borrower's own counters never
    /// move.
    #[test]
    fn borrower_watches_the_cache_decommit_generation() {
        let cache = VmObject::new_paged(1);
        cache.test_write(0, 7);
        let borrower = VmObject::new_paged_borrowing(1, cache.clone(), 0);
        let snapshot = borrower.decommit_snapshot();
        assert!(borrower.decommit_seq_intact(snapshot));
        cache.decommit(0, PAGE_SIZE).unwrap();
        assert!(
            !borrower.decommit_seq_intact(snapshot),
            "a decommit on the page cache left a borrower's in-flight fault believing its frame"
        );
    }

    #[test]
    fn remap_shrink_in_place() {
        let vmar = VmAddressRegion::new_root();
        let base = vmar.addr();
        let vmo = VmObject::new_paged(4);
        let flags = MMUFlags::READ | MMUFlags::WRITE;
        vmar.map_at(0, vmo, 0, 0x4000, flags).unwrap();

        let ret = vmar.remap(base, 0x4000, 0x2000, false, None).unwrap();
        assert_eq!(ret, base);
        assert_eq!(vmar.used_size(), 0x2000);
        // Same-size call is a no-op.
        let ret = vmar.remap(base, 0x2000, 0x2000, false, None).unwrap();
        assert_eq!(ret, base);
        assert_eq!(vmar.used_size(), 0x2000);
    }

    #[test]
    fn remap_grow_in_place() {
        let vmar = VmAddressRegion::new_root();
        let base = vmar.addr();
        let vmo = VmObject::new_paged(2);
        let flags = MMUFlags::READ | MMUFlags::WRITE;
        vmar.map_at(0, vmo, 0, 0x2000, flags).unwrap();

        // Nothing after the mapping: growth extends without moving, even
        // without MAYMOVE, by attaching an anonymous demand-paged tail.
        let ret = vmar.remap(base, 0x2000, 0x4000, false, None).unwrap();
        assert_eq!(ret, base);
        assert_eq!(vmar.used_size(), 0x4000);
    }

    #[test]
    #[allow(unsafe_code)]
    fn remap_move_preserves_content() {
        let vmar = VmAddressRegion::new_root();
        let base = vmar.addr();
        let vmo = VmObject::new_paged(2);
        vmo.test_write(0, 42);
        let flags = MMUFlags::READ | MMUFlags::WRITE;
        vmar.map_at(0, vmo, 0, 0x2000, flags).unwrap();
        // Block the address right after so in-place growth is impossible.
        let blocker = VmObject::new_paged(1);
        vmar.map_at(0x2000, blocker, 0, 0x1000, flags).unwrap();

        // Without MAYMOVE the grow must fail...
        assert_eq!(
            vmar.remap(base, 0x2000, 0x4000, false, None),
            Err(ZxError::NO_MEMORY)
        );
        // ...with MAYMOVE it relocates, keeping the bytes (same VmObject).
        let new_addr = vmar.remap(base, 0x2000, 0x4000, true, None).unwrap();
        assert_ne!(new_addr, base);
        unsafe {
            assert_eq!((new_addr as *const u8).read(), 42);
        }
        // The old range is gone: remapping it again reports no mapping.
        assert_eq!(
            vmar.remap(base, 0x2000, 0x2000, true, None),
            Err(ZxError::NOT_FOUND)
        );
    }

    #[test]
    #[allow(unsafe_code)]
    fn remap_fixed_target() {
        let vmar = VmAddressRegion::new_root();
        let base = vmar.addr();
        let vmo = VmObject::new_paged(1);
        vmo.test_write(0, 7);
        let flags = MMUFlags::READ | MMUFlags::WRITE;
        vmar.map_at(0, vmo, 0, 0x1000, flags).unwrap();

        // Target overlapping the old range is invalid.
        assert_eq!(
            vmar.remap(base, 0x1000, 0x1000, true, Some(base)),
            Err(ZxError::INVALID_ARGS)
        );
        let target = base + 0x8000;
        let ret = vmar
            .remap(base, 0x1000, 0x2000, true, Some(target))
            .unwrap();
        assert_eq!(ret, target);
        unsafe {
            assert_eq!((target as *const u8).read(), 7);
        }
    }

    /// A musl thread stack: ONE `mmap(PROT_NONE)`, then `mprotect` to
    /// read-write of everything above the guard page at the bottom. The dump
    /// used to hand the whole mapping the flags of its first page -- the
    /// guard -- so a thread stack read as not writable. The loader's
    /// signal-frame check believed it and refused to deliver a signal to any
    /// thread but the first, which is `seteuid` in a threaded musl program
    /// (musl stops every other thread with SIGRT34) dying on a forced
    /// SIGSEGV, and gzdoom never getting past its version banner.
    #[test]
    fn a_thread_stacks_guard_page_does_not_make_the_stack_unwritable() {
        let vmar = VmAddressRegion::new_root();
        let base = vmar.addr();
        let pages = 4;
        let rw = MMUFlags::READ | MMUFlags::WRITE;
        vmar.map_at(
            0,
            VmObject::new_paged(pages),
            0,
            pages * PAGE_SIZE,
            MMUFlags::empty(),
        )
        .unwrap();
        vmar.protect(base + PAGE_SIZE, (pages - 1) * PAGE_SIZE, rw)
            .unwrap();

        let rows = vmar.mappings_dump();
        assert_eq!(rows.len(), 2, "guard and stack are separate VMAs: {rows:?}");
        assert_eq!((rows[0].start, rows[0].end), (base, base + PAGE_SIZE));
        assert!(
            !rows[0].flags.contains(MMUFlags::WRITE),
            "the guard page stays unwritable"
        );
        assert_eq!(
            (rows[1].start, rows[1].end),
            (base + PAGE_SIZE, base + pages * PAGE_SIZE)
        );
        assert!(
            rows[1].flags.contains(MMUFlags::WRITE),
            "the stack itself is writable, whatever the guard below it says"
        );
        assert_eq!(rows[1].vmo_offset, PAGE_SIZE, "the row carries its offset");
    }

    #[test]
    fn mappings_dump_lists_sorted_rows() {
        let vmar = VmAddressRegion::new_root();
        let base = vmar.addr();
        let rw = MMUFlags::READ | MMUFlags::WRITE;
        let ro = MMUFlags::READ;
        // Map out of order to check the dump sorts by start address.
        vmar.map_at(0x3000, VmObject::new_paged(1), 0, 0x1000, ro)
            .unwrap();
        vmar.map_at(0, VmObject::new_paged(2), 0, 0x2000, rw)
            .unwrap();

        let rows = vmar.mappings_dump();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].start, base);
        assert_eq!(rows[0].end, base + 0x2000);
        assert!(rows[0].flags.contains(MMUFlags::WRITE));
        assert!(!rows[0].shared);
        assert_eq!(rows[1].start, base + 0x3000);
        assert!(!rows[1].flags.contains(MMUFlags::WRITE));

        // `MAP_SHARED` flips the shared bit; a second mapper of a private
        // object (what an `munmap` of its middle makes) does not.
        let vmo = VmObject::new_paged(1);
        vmar.map_at(0x5000, vmo.clone(), 0, 0x1000, rw).unwrap();
        vmar.map_at(0x7000, vmo, 0, 0x1000, rw).unwrap();
        let shared = VmObject::new_paged(1);
        shared.set_share_on_fork();
        vmar.map_at(0x9000, shared, 0, 0x1000, rw).unwrap();
        let rows = vmar.mappings_dump();
        assert_eq!(rows.len(), 5);
        assert!(!rows[2].shared && !rows[3].shared);
        assert!(rows[4].shared);
    }

    #[test]
    fn remap_rejects_bad_args() {
        let vmar = VmAddressRegion::new_root();
        let base = vmar.addr();
        let vmo = VmObject::new_paged(2);
        let flags = MMUFlags::READ | MMUFlags::WRITE;
        vmar.map_at(0, vmo, 0, 0x2000, flags).unwrap();

        // Unaligned old address / zero sizes.
        assert_eq!(
            vmar.remap(base + 1, 0x1000, 0x1000, true, None),
            Err(ZxError::INVALID_ARGS)
        );
        assert_eq!(
            vmar.remap(base, 0, 0x1000, true, None),
            Err(ZxError::INVALID_ARGS)
        );
        assert_eq!(
            vmar.remap(base, 0x1000, 0, true, None),
            Err(ZxError::INVALID_ARGS)
        );
        // Old range spanning past its mapping: no single covering mapping.
        assert_eq!(
            vmar.remap(base, 0x3000, 0x3000, true, None),
            Err(ZxError::NOT_FOUND)
        );
    }

    /// Kernel-chosen placement (`map(None, ..)`) packs upward with no overlap,
    /// and every placed page resolves through `find_mapping`. This is the fast
    /// path — each mapping lands just above the previous one — and the
    /// `debug_assert!(test_map(..))` inside `find_free_area` fires if a returned
    /// slot is ever occupied.
    #[test]
    fn auto_placement_packs_upward() {
        let vmar = VmAddressRegion::new_root();
        let base = vmar.addr();
        let flags = MMUFlags::READ | MMUFlags::WRITE;
        let mut addrs = Vec::new();
        for _ in 0..64 {
            let a = vmar
                .map(None, VmObject::new_paged(1), 0, 0x1000, flags)
                .unwrap();
            assert!(
                !addrs.contains(&a),
                "auto-placement returned an occupied slot"
            );
            addrs.push(a);
        }
        addrs.sort_unstable();
        assert_eq!(addrs[0], base);
        for w in addrs.windows(2) {
            assert_eq!(w[1] - w[0], 0x1000);
        }
        assert_eq!(vmar.count(), 64);
        for &a in &addrs {
            assert!(vmar.find_mapping(a).is_some());
        }
        assert!(vmar.find_mapping(base + 64 * 0x1000).is_none());
    }

    /// When the space above the top mapping is exhausted, placement falls back
    /// to first-fit and reuses a hole left by `unmap`. A small child arena makes
    /// "exhausted" reachable in a test.
    #[test]
    fn auto_placement_reuses_holes_when_full() {
        let root = VmAddressRegion::new_root();
        let arena = root
            .allocate_at(0, 0x10000, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
            .unwrap();
        let base = arena.addr();
        let flags = MMUFlags::READ | MMUFlags::WRITE;

        for _ in 0..16 {
            arena
                .map(None, VmObject::new_paged(1), 0, 0x1000, flags)
                .unwrap();
        }
        // Arena full: the top is exhausted and there is no hole.
        assert_eq!(
            arena.map(None, VmObject::new_paged(1), 0, 0x1000, flags),
            Err(ZxError::NO_MEMORY)
        );

        // Open a hole in the middle; the next placement must reuse exactly it.
        let hole = base + 0x8000;
        arena.unmap(hole, 0x1000).unwrap();
        let reused = arena
            .map(None, VmObject::new_paged(1), 0, 0x1000, flags)
            .unwrap();
        assert_eq!(reused, hole);
    }

    /// First-fit must step over a child sub-VMAR, never place across it.
    #[test]
    fn auto_placement_skips_children() {
        let root = VmAddressRegion::new_root();
        let base = root.addr();
        let flags = MMUFlags::READ | MMUFlags::WRITE;
        let _child = root
            .allocate_at(0x2000, 0x2000, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
            .unwrap();
        // A 4-page region cannot start at 0 (it would cross the child at
        // 0x2000), so it must be placed at or above the child's end.
        let a = root
            .map(None, VmObject::new_paged(4), 0, 0x4000, flags)
            .unwrap();
        assert!(a >= base + 0x4000);
    }

    /// Cutting the FRONT of a mapping moves its start address — its BTreeMap key
    /// — so `unmap` must reinsert the survivor under the new key or later
    /// lookups miss a live region.
    #[test]
    fn unmap_prefix_reinserts_under_new_key() {
        let vmar = VmAddressRegion::new_root();
        let base = vmar.addr();
        let flags = MMUFlags::READ | MMUFlags::WRITE;
        vmar.map_at(0, VmObject::new_paged(4), 0, 0x4000, flags)
            .unwrap();
        // Remove the first two pages: the mapping now starts at base+0x2000.
        vmar.unmap(base, 0x2000).unwrap();
        assert!(vmar.find_mapping(base).is_none());
        assert!(vmar.find_mapping(base + 0x1000).is_none());
        assert!(vmar.find_mapping(base + 0x2000).is_some());
        assert!(vmar.find_mapping(base + 0x3000).is_some());
        let rows = vmar.mappings_dump();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].start, base + 0x2000);
        assert_eq!(rows[0].end, base + 0x4000);
    }

    /// `shmat` mapped with `RXW` and no `USER` -- the one caller of `map` that
    /// did -- and every attached MIT-SHM image SIGSEGV'd at its first byte
    /// once shm ids were global enough for the attach to land on the right
    /// segment. `map` fixes the permission ceiling at `RXW`, so nothing puts
    /// `USER` back for the fault check; it has to arrive in the flags.
    #[test]
    fn a_mapping_created_without_user_denies_a_user_write() {
        let vmar = VmAddressRegion::new_root();
        let vmo = VmObject::new_paged(1);
        let addr = vmar.map(None, vmo, 0, PAGE_SIZE, MMUFlags::RXW).unwrap();
        assert_eq!(
            vmar.handle_page_fault(addr, MMUFlags::WRITE | MMUFlags::USER),
            Err(ZxError::ACCESS_DENIED),
            "the pre-fix shmat shape: RXW recorded, USER never inserted"
        );
        let vmo = VmObject::new_paged(1);
        let addr = vmar
            .map(None, vmo, 0, PAGE_SIZE, MMUFlags::RXW | MMUFlags::USER)
            .unwrap();
        vmar.handle_page_fault(addr, MMUFlags::WRITE | MMUFlags::USER)
            .expect("with USER in the flags the same store is accepted");
    }

    /// musl mallocng / pthread_create / ld.so: `mmap(PROT_NONE)` then
    /// `mprotect` a slice to RW. The first user store is WRITE|USER; if
    /// USER was dropped when raising RXW, that store SIGSEGVs.
    #[test]
    fn mprotect_after_prot_none_allows_user_write() {
        let vmar = VmAddressRegion::new_root();
        let base = vmar.addr();
        let vmo = VmObject::new_paged(2);
        // Empty flags = the pre-fix PROT_NONE encoding. `protect` must
        // still put USER back from the incoming mask / permission ceiling.
        vmar.map_ext(
            Some(0),
            vmo,
            0,
            0x2000,
            MMUFlags::RXW | MMUFlags::USER,
            MMUFlags::empty(),
            false,
            false,
            false,
        )
        .unwrap();
        vmar.protect(
            base + 0x1000,
            0x1000,
            MMUFlags::READ | MMUFlags::WRITE | MMUFlags::USER,
        )
        .unwrap();
        assert_eq!(
            vmar.handle_page_fault(base, MMUFlags::WRITE | MMUFlags::USER),
            Err(ZxError::ACCESS_DENIED),
            "the still-PROT_NONE guard page must deny WRITE|USER"
        );
        vmar.handle_page_fault(base + 0x1000, MMUFlags::WRITE | MMUFlags::USER)
            .expect("mprotect(RW) slice must accept a user write fault");
    }
}

#[cfg(test)]
mod released_frames_tests;

#[cfg(test)]
mod fault_protect_race_tests;

#[cfg(all(test, feature = "aspace-separate"))]
mod window_reuse_tests;

#[cfg(test)]
mod range_is_free_tests;

#[cfg(test)]
mod ceiling_tests;

#[cfg(test)]
mod mapping_count_tests;

#[cfg(test)]
mod mapped_bytes_tests;

#[cfg(test)]
mod resident_tests;

#[cfg(test)]
mod fork_name_tests;

#[cfg(test)]
mod range_allows_tests;

#[cfg(test)]
mod range_allows_benches;

#[cfg(test)]
mod past_end_tests;

#[cfg(test)]
mod vdso_code_mapping_tests;

#[cfg(test)]
mod process_memory_tests;

#[cfg(test)]
mod user_limit_tests {
    use super::*;

    /// The core tests' `X86LowestNonCanonicalAddr` is `bit_ceil(base + len)`
    /// of the root VMAR, and they expect the address just below it to be a
    /// legal instruction pointer. A window whose end is not a power of two
    /// must not refuse that address.
    #[test]
    fn the_user_limit_is_the_power_of_two_at_or_past_the_root_vmar_end() {
        let root = VmAddressRegion::new_root();
        let end = root.end_addr();
        let limit = root.user_limit();
        assert!(limit.is_power_of_two());
        assert!(limit >= end);
        assert!(limit / 2 < end);
    }
}
