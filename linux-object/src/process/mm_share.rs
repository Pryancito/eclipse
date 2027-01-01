//! What `CLONE_VM` shares besides the page table: Linux's `mm_struct`.
//!
//! The address space itself is the object layer's ([`Process::vmar`]): a
//! `vfork` child, and now any `clone(CLONE_VM)` child, runs in its lender's,
//! counted so that neither one's end unmaps it while the other still runs
//! there (`Process::create_sharing_address_space`). But three things this
//! layer keeps belong to the MEMORY, not to the process, and were kept per
//! process:
//!
//! * the `mmap_lock` ([`Mm::aspace_lock`]). Two processes in one address
//!   space each with a lock of its own serialize nothing: a `fork` of one
//!   copies a layout the other is reshaping.
//! * the private futexes ([`Mm::futexes`]), keyed by the ADDRESS of their
//!   word. Two processes in one memory waiting and waking on one word must
//!   find one futex: with a table each, the `CLONE_CHILD_CLEARTID` wake of a
//!   `clone(CLONE_VM)` child never reached a parent waiting on that word.
//! * the program break ([`Mm::brk`]). Kept per process, a child that moved
//!   it left the other's behind, and the other's next `brk` mapped its heap
//!   over pages already in use.
//!
//! [`LinuxProcess::mm`] is the one way to them. An `execve` that leaves a
//! shared address space leaves its `Mm` too ([`LinuxProcess::unshare_mm`]);
//! the process's end lets go of its share ([`LinuxProcess::release_mm`]),
//! and the last share takes the futexes with it.

use super::*;

/// One address space's bookkeeping: see the module.
pub(crate) struct Mm {
    /// This kernel's `mmap_lock`: serializes every MUTATION of the address
    /// space's LAYOUT (mmap / munmap / mprotect / mremap / brk / shmat /
    /// shmdt / execve's teardown) against `fork`.
    ///
    /// Why it exists: `VmAddressRegion::fork_from` snapshots the mapping list
    /// ONCE and then clones each mapping with no VMAR lock held (deliberately
    /// — the copy of a big process takes tens of ms and the inner locks are
    /// IRQ-off spinlocks). Its "a point-in-time snapshot is sound" argument
    /// holds only for the forking THREAD; any OTHER thread of a multithreaded
    /// parent -- or any thread of another process sharing the memory --
    /// could still mmap/mprotect/munmap DURING the copy loop, and the child
    /// then materialized an address space that never existed: split-off
    /// pieces missing (SIGSEGV on a mapping fork should have provided — the
    /// historical openrc-init mis-replication), stale geometry from `cut()`,
    /// or content torn across the loop. labwc is exactly that parent: llvmpipe
    /// JIT threads mprotect/mmap continuously (the hunter W^X storm) while
    /// wlroots forks its Xwayland server — whose child died in musl mallocng
    /// on reshaped heap mappings before ever reaching execve, so Xwayland
    /// never came up. Linux forbids the race wholesale with `mmap_lock`; this
    /// is the same rule.
    ///
    /// Lock ORDER: `aspace_lock` is taken BEFORE `inner` everywhere (fork
    /// takes it first thing; syscall paths take it before any `get_file_like`
    /// / inner access). Page FAULTS do not touch it — they never change the
    /// layout — so a fault on another thread cannot deadlock against a fork
    /// holding this.
    ///
    /// A waiter spins a little and then gives its CPU away
    /// ([`crate::fs::yielding`]): the holder may be parked on this very CPU,
    /// waiting for a server -- an `mmap` of a served device asks its driver
    /// process with this lock held. A waiter that spun on it with
    /// interrupts off kept the CPU from the parked holder for ever: Firefox
    /// threads in `mprotect` and `munmap` stopped four CPUs of a real
    /// machine ("DEADLOCK ... HOLDER cpu7 IS THE CPU PRINTING THIS").
    pub(crate) aspace_lock: crate::fs::yielding::YieldingMutex<()>,
    /// The private futex objects, keyed by the address of their word.
    ///
    /// Outside `inner` ON PURPOSE. `inner` is a process's big lock: the
    /// file-descriptor table, the credentials, the job-control state and the
    /// child list all live under it, and every descriptor lookup takes it.
    /// The futex table is on an entirely different hot path -- every
    /// contended `pthread_mutex_lock`, every `pthread_cond_wait` and every
    /// `pthread_cond_signal` of a threaded program looks one up here -- and
    /// nothing correlates the two. These are IRQ-off spin locks, so sharing
    /// one made each path burn another CPU's cycles waiting on the other.
    ///
    /// A `fork` starts an empty table: the objects are keyed by address in
    /// *this* address space and hold *its* waiters. The child's memory is a
    /// copy -- same addresses, different pages, nobody waiting -- so handing
    /// it the parent's objects would let a `futex_wake` in the child reach
    /// threads of the parent waiting on their own memory. A `CLONE_VM`
    /// child is in the same memory, so it is handed the same table.
    pub(crate) futexes: Mutex<FutexTable>,
    /// Futexes of shared-kind operations on private memory: see
    /// [`LinuxProcess::get_shared_kind_futex`].
    pub(crate) shared_kind_futexes: Mutex<FutexTable>,
    /// `(brk, mapped_brk)`: the program break and the upper bound of the
    /// range actually mapped to back the heap (`sys_brk` reserves in
    /// `BRK_CHUNK` strides, so the second typically trails ahead; 0 means
    /// "matches `brk`").
    brk: spin::Mutex<(usize, usize)>,
    /// Which program image this memory holds, a number no other image on
    /// the machine ever had: a new one with every `execve`
    /// ([`LinuxProcess::unshare_mm`]). A `/proc/<pid>/mem` opened before an
    /// exec reaches only the image it was opened on, as Linux's holds the
    /// old `mm` (the set-user-ID program that inherits it as its stderr
    /// must not write its own code with its error messages).
    image: core::sync::atomic::AtomicU64,
}

/// The last [`Mm::image`] handed out.
static LAST_IMAGE: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

fn next_image() -> u64 {
    LAST_IMAGE.fetch_add(1, core::sync::atomic::Ordering::Relaxed) + 1
}

impl Mm {
    fn new(brk: (usize, usize)) -> Arc<Self> {
        Arc::new(Mm {
            aspace_lock: crate::fs::yielding::YieldingMutex::new(()),
            futexes: Default::default(),
            shared_kind_futexes: Default::default(),
            brk: spin::Mutex::new(brk),
            image: core::sync::atomic::AtomicU64::new(next_image()),
        })
    }
}

/// [`LinuxProcess::mm`]'s slot: `None` once the process has ended.
///
/// A bare spin lock, held only for an `Arc` clone or a few words: `brk`,
/// every futex call and every `mmap` go through it, and an
/// interrupt-saving lock here cost `brk` 10 %.
pub(crate) struct MmSlot(spin::Mutex<Option<Arc<Mm>>>);

impl Default for MmSlot {
    fn default() -> Self {
        MmSlot(spin::Mutex::new(Some(Mm::new((0, 0)))))
    }
}

impl MmSlot {
    /// A `fork` child's: a memory of its own, with the break where the
    /// parent's is, or the parent's own for a child that runs in the
    /// parent's memory. The copied heap is there in a forked child, and a
    /// break starting from zero could not move at all (`sys_brk` answers the
    /// old break below the heap base): a child that never execs -- a
    /// subshell, a zygote -- had its allocator pushed onto mmap for life.
    pub(crate) fn forked(parent: &LinuxProcess, shared: bool) -> Self {
        if shared {
            if let Some(mm) = parent.mm.0.lock().clone() {
                return MmSlot(spin::Mutex::new(Some(mm)));
            }
        }
        MmSlot(spin::Mutex::new(Some(Mm::new(parent.brk_pair()))))
    }
}

impl LinuxProcess {
    /// This process's share of its memory's bookkeeping: see [`mm_share`].
    ///
    /// An ended process answers an empty one nobody waits in, so the few
    /// readers left (`/proc` of a zombie, a `brk` racing the end) do not
    /// keep another process's futexes alive.
    pub(crate) fn mm(&self) -> Arc<Mm> {
        self.mm.0.lock().clone().unwrap_or_else(|| Mm::new((0, 0)))
    }

    /// [`Self::mm`] while the process has not ended.
    pub(crate) fn live_mm(&self) -> Option<Arc<Mm>> {
        self.mm.0.lock().clone()
    }

    /// The memory's `mmap_lock` (see [`Mm::aspace_lock`]): hold the answer
    /// and lock it, `let mm = proc.aspace_lock(); let _g = mm.lock();`.
    pub fn aspace_lock(&self) -> AspaceLock {
        AspaceLock(self.mm())
    }

    /// Whether `other` runs in this process's memory too.
    pub fn shares_mm_with(&self, other: &LinuxProcess) -> bool {
        match (&*self.mm.0.lock(), &*other.mm.0.lock()) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }

    /// `exec_mmap()`: an `execve` that leaves a shared address space for one
    /// of its own leaves its bookkeeping too. The break is the new image's,
    /// set by the caller.
    ///
    /// Either way the memory holds a new image from now on ([`Mm::image`]).
    pub fn unshare_mm(&self) {
        let mut slot = self.mm.0.lock();
        if slot.as_ref().is_some_and(|mm| Arc::strong_count(mm) > 1) {
            let old = slot.replace(Mm::new((0, 0)));
            drop(slot);
            drop(old);
        } else if let Some(mm) = slot.as_ref() {
            mm.image
                .store(next_image(), core::sync::atomic::Ordering::Release);
        }
    }

    /// The image this process's memory holds ([`Mm::image`]), `None` once
    /// the process has ended.
    pub(crate) fn mem_image(&self) -> Option<u64> {
        self.mm
            .0
            .lock()
            .as_ref()
            .map(|mm| mm.image.load(core::sync::atomic::Ordering::Acquire))
    }

    /// The end of the process: its share of the memory goes, to be dropped
    /// by the caller with every lock released (the last one takes the
    /// futexes, whose owners are threads holding processes).
    pub(crate) fn release_mm(&self) -> Option<Arc<Mm>> {
        self.mm.0.lock().take()
    }

    /// The break pair, read in place: `brk` is on every allocator's path,
    /// and cloning the `Arc` out of the slot for it cost the call 17 %.
    fn with_brk<R>(&self, f: impl FnOnce(&mut (usize, usize)) -> R) -> R {
        let slot = self.mm.0.lock();
        match slot.as_ref() {
            Some(mm) => f(&mut mm.brk.lock()),
            None => f(&mut (0, 0)),
        }
    }

    fn brk_pair(&self) -> (usize, usize) {
        self.with_brk(|b| *b)
    }

    /// Get the current program break (top of heap).
    pub fn brk(&self) -> usize {
        self.brk_pair().0
    }

    /// Set the current program break.
    pub fn set_brk(&self, brk: usize) {
        self.with_brk(|b| b.0 = brk);
    }

    /// Get the heap address actually mapped by `sys_brk` (>= the user-visible
    /// `brk` whenever the heap has been grown in chunks). Zero before the
    /// first `sys_brk`.
    pub fn mapped_brk(&self) -> usize {
        self.brk_pair().1
    }

    /// Record the new upper bound of the heap's actual mapping.
    pub fn set_mapped_brk(&self, mapped_brk: usize) {
        self.with_brk(|b| b.1 = mapped_brk);
    }
}

/// [`LinuxProcess::aspace_lock`]'s answer: the memory's `mmap_lock`, kept
/// alive for as long as its guard is held.
pub struct AspaceLock(Arc<Mm>);

impl AspaceLock {
    /// Take the lock.
    pub fn lock(&self) -> crate::fs::yielding::MutexGuard<'_, ()> {
        self.0.aspace_lock.lock()
    }
}
