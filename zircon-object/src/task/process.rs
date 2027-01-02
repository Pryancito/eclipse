use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::{
    any::Any,
    sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicU32, AtomicU64, AtomicUsize, Ordering},
};

use futures::channel::oneshot::{self, Receiver, Sender};
use kernel_hal::sync::Mutex;

use super::exception::{ExceptionChannelType, Exceptionate};
use super::job_policy::{JobPolicy, PolicyAction, PolicyCondition};
use super::{Job, Task, Thread, ThreadFn, ThreadState};
use crate::object::{Handle, HandleBasicInfo, HandleValue, INVALID_HANDLE};
use crate::object::{KObjectBase, KernelObject, KoID, Rights, Signal};
use crate::{define_count_helper, impl_kobject};
use crate::{
    signal::{Futex, FutexTable},
    vm::VmAddressRegion,
    ZxError, ZxResult,
};

/// The koid every init process is born with.
///
/// PID 1 is not a label: `getppid` answering 1 is how a daemon knows it was
/// reparented after its parent died, `kill(1, ...)` is how a shutdown is
/// asked for, and `/proc/1` is what every process manager reads first. The
/// Linux personality's own loader names the same number when it starts init
/// (`loader/src/linux.rs::run_init_if_present`), and the two have to agree:
/// a process created here with another koid is an init that nothing can
/// address and whose children's `getppid` answers a pid that does not exist.
///
/// It lived inside `create_init_with_vmar`'s body, where nothing could name
/// it from a test. It is public because this is the crate that *creates* the
/// process with that koid, so it is the one number the rest of the tree has
/// to agree with: `linux_object::process::INIT_PID` is this constant, and
/// `loader` reads it from there. There used to be four separate `= 1` in
/// three crates, and only one of the four had a test.
pub const INIT_PID: KoID = 1;

/// A callback run once per process teardown, for per-pid resources owned by
/// crates this one cannot depend on.
pub type ProcessExitHook = fn(KoID);

static PROCESS_EXIT_HOOK: Mutex<Option<ProcessExitHook>> = Mutex::new(None);

/// Register the process-teardown callback. Called once, at boot, by
/// `linux-object` (see `Process::terminate` for what it is for).
pub fn set_process_exit_hook(f: ProcessExitHook) {
    *PROCESS_EXIT_HOOK.lock() = Some(f);
}

/// Process abstraction
///
/// ## SYNOPSIS
///
/// A zircon process is an instance of a program in the traditional
/// sense: a set of instructions which will be executed by one or more
/// threads, along with a collection of resources.
///
/// ## DESCRIPTION
///
/// The process object is a container of the following resources:
///
/// + [Handles](crate::object::Handle)
/// + [Virtual Memory Address Regions](crate::vm::VmAddressRegion)
/// + [Threads](crate::task::Thread)
///
/// In general, it is associated with code which it is executing until it is
/// forcefully terminated or the program exits.
///
/// Processes are owned by [jobs](job.html) and allow an application that is
/// composed by more than one process to be treated as a single entity, from the
/// perspective of resource and permission limits, as well as lifetime control.
///
/// ### Lifetime
/// A process is created via [`Process::create()`] and its execution begins with
/// [`Process::start()`].
///
/// The process stops execution when:
/// - the last thread is terminated or exits
/// - the process calls [`Process::exit()`]
/// - the parent job terminates the process
/// - the parent job is destroyed
///
/// The call to [`Process::start()`] cannot be issued twice. New threads cannot
/// be added to a process that was started and then its last thread has exited.
///
/// [`Process::create()`]: Process::create
/// [`Process::start()`]: Process::start
/// [`Process::exit()`]: Process::exit
static EXIT_RECORDER: spin::Once<fn(&Process, i64)> = spin::Once::new();

/// Have `record` called once for each process that exits, with its exit
/// code, before its threads are killed and before its parent can be woken:
/// with no lock of the process held. The first call wins.
pub fn set_exit_recorder(record: fn(&Process, i64)) {
    EXIT_RECORDER.call_once(|| record);
}

/// What a process runs when it terminates ([`Process::add_termination_work`]).
pub type TerminationWork = Box<dyn FnOnce() + Send + Sync>;

/// The next [`Process::birth`].
static NEXT_BIRTH: AtomicU64 = AtomicU64::new(1);

/// [`Process::pid_release`]: Linux has reaped the process.
const PID_REAPED: u8 = 1;
/// [`Process::pid_release`]: the process has left its job.
const PID_LEFT_JOB: u8 = 2;

#[allow(dead_code)]
pub struct Process {
    base: KObjectBase,
    _counter: CountHelper,
    /// The program this process counts cache hits under in `/proc/perf/cpu`
    /// (`kernel_hal::cache_stat::program_slot`): set at `execve`, copied by
    /// `fork`; 0 until then.
    cache_prog: core::sync::atomic::AtomicU16,
    job: Arc<Job>,
    policy: JobPolicy,
    /// Which of the two things that let its pid go have happened: Linux has
    /// reaped it ([`PID_REAPED`]), and it has left its job ([`PID_LEFT_JOB`]).
    /// See [`Process::release_pid_once_reaped`].
    pid_release: core::sync::atomic::AtomicU8,
    /// Which process this is among all ever made ([`Process::birth`]).
    birth: u64,
    /// [`Process::leave_job`] has run (or is running).
    left_job: AtomicBool,
    /// The address space, and this process's hold on it. See [`Space`].
    space: Mutex<Space>,
    /// Guard word immediately BEFORE `ext`. See [`EXT_CANARY`].
    canary_lo: u64,
    ext: Box<dyn Any + Send + Sync>,
    /// Guard word immediately AFTER `ext`. See [`EXT_CANARY`].
    canary_hi: u64,
    /// The two words of the `ext` fat pointer as they were at construction.
    /// See [`Process::record_ext_birth`].
    ext_born: [AtomicUsize; 2],
    /// The type `ext` was made with. See `ext_type.rs`.
    pub(super) ext_type: core::any::TypeId,
    exceptionate: Arc<Exceptionate>,
    debug_exceptionate: Arc<Exceptionate>,
    /// Work to run once the process is terminated, with no lock held: see
    /// [`Process::add_termination_work`]. `None` once it has run.
    termination_work: Mutex<Option<Vec<TerminationWork>>>,
    /// CPU nanoseconds accumulated by threads that have already exited.
    /// Kept at process level so `getrusage`/`times` (and a parent reaping this
    /// process) still see the time of joined/terminated threads — Linux keeps
    /// counting exited threads in the process totals.
    dead_threads_time: AtomicU64,
    /// Kernel-mode counterpart of `dead_threads_time` (see `Thread::sys_time_ns`).
    dead_threads_sys_time: AtomicU64,
    /// The context switches of threads that have already exited.
    dead_threads_switches: super::thread::ContextSwitches,
    /// The minor page faults of threads that have already exited.
    dead_threads_faults: super::thread::MinorFaults,
    /// The peak resident size, in bytes, of the address spaces this process
    /// has left: the one an `execve` emptied or gave back, and the one it ran
    /// in when it exited. Linux's `signal->maxrss`, which `exec_mmap()` and
    /// `do_exit()` fold the old `mm`'s `hiwater_rss` into. See
    /// [`Process::peak_resident_bytes`].
    left_spaces_peak: AtomicUsize,
    /// What the leader had for the scheduler when it left the thread list.
    /// See [`Process::leader_sched`].
    leader_sched: Mutex<Option<SchedSnapshot>>,
    /// See [`Process::prog_slot`].
    pub(super) prog_slot: AtomicU32,
    /// Exit code a thread asked to publish when it becomes the last one.
    ///
    /// `i64::MIN` means unset. Two concurrent `_exit` calls can both see
    /// `thread_count() == 2` and neither call [`Process::exit`]; without this
    /// hint `terminate` invents `Exited(0)`. Written before the thread leaves
    /// the list; consumed when the list empties.
    exit_code_hint: AtomicI64,
    /// Whether `inner.status` has reached `Exited`, readable without `inner`.
    ///
    /// The run loop of every thread asks "has my process exited?" before and
    /// after each trip to user mode (`thread_should_stop`), so through
    /// [`Process::exit_code`] every syscall of every thread took this
    /// process's big IRQ-off spin lock two or three times. One thread does
    /// not notice; twenty threads of one process making syscalls at once
    /// queue on that one lock, and eclipse-bench's `getpid/s x20` came out
    /// LOWER than `x1` on a 20-CPU machine (0.95 against 2.52 Mops/s, Linux
    /// 7.0 on the same machine 123 Mops/s). `Exited` is terminal, so a flag
    /// set under the lock, at each place the status becomes `Exited`, is the
    /// whole answer: [`Process::has_exited`].
    exited: AtomicBool,
    /// The process's futex objects, keyed by the address of their word.
    ///
    /// Outside `inner` ON PURPOSE, for the same reason as `LinuxProcess`'s
    /// `itimers`: every futex wait and every futex wake looks a futex up here,
    /// and `inner` is the process's big lock -- the handle table and the thread
    /// list, which the whole of `zx_object_*`, thread creation and thread exit
    /// go through. These locks are IRQ-off spin locks, so a thread blocking on
    /// a contended `pthread_mutex` used to burn another CPU's cycles waiting
    /// for an unrelated handle operation to finish, and vice versa. Nothing
    /// correlates the two tables, so nothing wanted them under one lock.
    futexes: Mutex<FutexTable>,
    inner: Mutex<ProcessInner>,
}

/// An address space, and the duty to unmap it: whoever lets go of its last
/// `Arc` does. A process holds one for as long as it runs in it, and that is
/// usually the only one. But a `vfork` child runs in its parent's until its
/// `execve` or its exit -- Linux shares the `mm` -- and neither of the two
/// may unmap it from under the other. glibc's `posix_spawn` and busybox's
/// `spawn()` hear about a failed `exec` through a word the child writes in
/// that memory, so the child has to write the parent's; a parent killed
/// while it waits leaves the child running there; and the child's `_exit`
/// leaves the parent the memory it is still running in.
struct AddressSpace(Arc<VmAddressRegion>);

impl Drop for AddressSpace {
    fn drop(&mut self) {
        let _ = self.0.clear();
        // Nobody runs in it any more, so its page tables go now too, rather
        // than when the process object is reaped.
        self.0.release_page_tables();
    }
}

/// What [`Process::vmar`] answers, and the hold that keeps it mapped: `None`
/// once the process has terminated.
struct Space {
    vmar: Arc<VmAddressRegion>,
    hold: Option<Arc<AddressSpace>>,
}

impl Space {
    /// An address space of the process's own.
    fn own(vmar: Arc<VmAddressRegion>) -> Self {
        Space {
            hold: Some(Arc::new(AddressSpace(vmar.clone()))),
            vmar,
        }
    }

    /// Whether some other process runs in it too.
    fn is_shared(&self) -> bool {
        self.hold
            .as_ref()
            .is_some_and(|hold| Arc::strong_count(hold) > 1)
    }
}

impl_kobject!(Process
    fn get_child(&self, id: KoID) -> ZxResult<Arc<dyn KernelObject>> {
        let inner = self.inner.lock();
        let thread = inner.threads.iter().find(|o| o.id() == id).ok_or(ZxError::NOT_FOUND)?;
        Ok(thread.clone())
    }
    fn related_koid(&self) -> KoID {
        self.job.id()
    }
);
define_count_helper!(Process);

/// Guard value written either side of `Process::ext`.
///
/// `ext` is provably immutable after construction, yet it keeps being found
/// holding a valid-but-wrong trait object. Across every sighting the DATA word
/// stayed page-aligned and plausible while the VTABLE word landed in a narrow
/// band of .rodata (0xa62668 / 0xa648c8 / 0xa655e8) -- real vtables of other
/// types, not garbage. That points at a precise 8-byte store rather than a
/// spray. Bracketing the field settles which: intact guards mean the writer
/// addressed `ext` exactly; broken guards mean a wider overrun, and the side
/// that broke gives its direction.
pub(super) const EXT_CANARY: u64 = 0x4558_5443_414e_5259; // "EXTCANRY"

/// Lowest address a live kernel object can sit at. Everything under the first
/// page is a null pointer with a field offset on it, never an allocation.
const MIN_OBJECT_ADDR: usize = 0x1000;

/// Alignment of the allocation an `Arc<T>` points at: the two reference
/// counts come first, so it is `T`'s alignment or a word, whichever is
/// coarser.
const fn arc_alloc_align<T>() -> usize {
    let a = core::mem::align_of::<T>();
    let w = core::mem::align_of::<usize>();
    if a > w {
        a
    } else {
        w
    }
}

/// The raw word a thread-list slot holds: the `Arc`'s own pointer value, read
/// as an integer.
///
/// `Arc::as_ptr` is the obvious way to get at this and the wrong one here: it
/// does pointer arithmetic on the `Arc`'s inner pointer to reach the payload,
/// and arithmetic on a pointer into no allocation is undefined behaviour even
/// when nothing is dereferenced. The whole point of the check below is to be
/// sound on a value that is already nonsense, so it reads the slot's own bytes
/// instead and never builds a pointer out of them.
///
/// `Arc<T>` for a sized `T` is one pointer wide, asserted here so that an
/// `Arc` that ever stopped being one would fail to compile rather than quietly
/// report half of itself. That word is the address of the allocation whose
/// FIRST field is the strong count -- which is to say, exactly the word a
/// clone writes to, so what this returns is the `vaddr=` of the page fault the
/// clone would have taken.
fn thread_entry_word(t: &Arc<Thread>) -> usize {
    const _: () = assert!(core::mem::size_of::<Arc<Thread>>() == core::mem::size_of::<usize>());
    // SAFETY: reads the bytes of the slot itself, which is live memory behind
    // a live reference. Nothing is formed into a pointer, nothing is
    // dereferenced, and the value is only ever compared against integers.
    unsafe { *(t as *const Arc<Thread> as *const usize) }
}

/// More threads than any process will ever have. A `cap` past this is a
/// number that was never a capacity.
const MAX_PLAUSIBLE_THREADS: usize = 1 << 20;

/// Whether a `Vec` header can still describe a real buffer -- decided from its
/// three numbers alone, WITHOUT reading the buffer.
///
/// The entry check below is no use if the `Vec` itself is the thing that was
/// smashed: walking it to look at the entries reads through that pointer, and
/// letting the `Vec` go frees `cap` elements at that address, which is a wild
/// write into the allocator's own bookkeeping rather than a page fault with a
/// report attached. Both happen before any entry is ever examined.
///
/// `elem_align` is the alignment of the element type. An empty `Vec` owns no
/// buffer and carries a dangling aligned pointer, which is why `cap == 0` is
/// answered on its own instead of failing the address test.
fn vec_header_looks_live(ptr: usize, len: usize, cap: usize, elem_align: usize) -> bool {
    if cap == 0 {
        return len == 0;
    }
    len <= cap
        && cap <= MAX_PLAUSIBLE_THREADS
        && ptr >= MIN_OBJECT_ADDR
        && ptr.is_multiple_of(elem_align)
}

/// What a sweep of the thread list found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SweepVerdict {
    /// Every entry could be a live object.
    Intact,
    /// This many entries could not, and were taken out.
    Entries(usize),
    /// The `Vec` header itself is not describing a buffer, so no entry could
    /// be looked at and the whole list was abandoned.
    WholeList,
}

/// Whether a thread-list entry can possibly still be a live `Arc<Thread>`.
///
/// [`Process::exit`] clones the list, and cloning an `Arc` is a `lock incq` on
/// its strong count: an unconditional WRITE through whatever word the `Vec`
/// holds, before anything has looked at it. The capture of 2026-10-12 is
/// exactly that instruction --
///
/// ```text
/// KERNEL NULL-RANGE PAGE FAULT cpu=4 vaddr=0x71 flags=WRITE
/// rip=<zircon_object::task::process::Process>::exit+0xb9
/// ```
///
/// -- `exit+0xb9` being `lock incq (%rdx)` with `%rdx` loaded from the thread
/// list one instruction earlier. An entry holding `0x71` is not a pointer at
/// all, and no amount of care inside `exit` makes dereferencing it safe: the
/// only thing to do is to see it coming.
///
/// Two properties, both free: the allocation lives at a real address, and it
/// is aligned for what it holds (64 bytes here, since `ThreadInner` is
/// cache-line aligned). `0x71` fails both.
///
/// This cannot certify a pointer -- a stale-but-plausible address passes --
/// and it is not meant to. It catches the shape the smashes have actually had.
fn thread_entry_looks_live(t: &Arc<Thread>) -> bool {
    let word = thread_entry_word(t);
    word >= MIN_OBJECT_ADDR && word.is_multiple_of(arc_alloc_align::<Thread>())
}

/// Read the header of a Rust trait-object vtable: `(drop_in_place, size, align)`.
///
/// Naming the type behind an unexpected vtable by matching its ADDRESS means
/// comparing against a symbol table from an identical build — which we do not
/// have when the report comes from someone else's kernel. The vtable's own
/// header does not need one: `size` and `align` are properties of the concrete
/// type, so they identify it across builds, and `drop_in_place` at least tells
/// whether the type has a destructor.
///
/// Returns `None` for a pointer that could not be a vtable, so a genuinely
/// sprayed field cannot turn the report itself into a second fault. The layout
/// (drop / size / align, then methods) is not a stability guarantee, but it has
/// held for every Rust release and this is diagnostic output.
pub fn vtable_info(vtable: usize) -> Option<(usize, usize, usize)> {
    // Kernel-half, word-aligned, and not obviously a small integer.
    if vtable < 0xffff_0000_0000_0000 || !vtable.is_multiple_of(core::mem::align_of::<usize>()) {
        return None;
    }
    let words = vtable as *const usize;
    // SAFETY: the pointer is word-aligned and in the kernel half; the caller
    // reaches here only from a panic path, where the alternative is reporting
    // nothing at all.
    unsafe { Some((*words, *words.add(1), *words.add(2))) }
}

/// Which word of an `ext` fat pointer has moved since the snapshot the
/// constructor took ([`Process::ext_born`]).
///
/// The verdict exists on its own because the two words fail in different ways,
/// and only one of them is visible to a `downcast_ref`. The type identity a
/// downcast checks lives in the VTABLE word, so a vtable that moved makes the
/// downcast fail and lands in the corruption report. A DATA word that moved
/// leaves the vtable -- and therefore the `TypeId` -- correct: the downcast
/// SUCCEEDS and hands back a `&LinuxProcess` built on whatever address was
/// written over the field. Nothing then checks it, and the first field access
/// through it faults at that address plus an offset, which is how a
/// `TicketMutex::lock` was seen writing to `0x10`. So the data word has to be
/// asked about separately, before the reference is handed out.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum ExtDrift {
    /// Both words still read as they did at construction.
    Intact,
    /// The data word moved and the vtable did not: one 8-byte store. The
    /// downcast still succeeds, so this is the case that must be caught here.
    DataOnly,
    /// The vtable word moved and the data did not: one 8-byte store, caught by
    /// the failing downcast.
    VtableOnly,
    /// Both words moved: a whole fat pointer was assigned over the field.
    Both,
}

impl ExtDrift {
    /// Whether anything moved at all.
    pub fn moved(self) -> bool {
        self != ExtDrift::Intact
    }

    /// Whether the data word is the one that moved, i.e. whether a successful
    /// downcast would hand back a reference to an address nobody wrote the
    /// object at.
    pub fn data_moved(self) -> bool {
        matches!(self, ExtDrift::DataOnly | ExtDrift::Both)
    }

    /// The sentence a crash report prints for this verdict.
    pub fn describe(self) -> &'static str {
        match self {
            ExtDrift::Intact => {
                "UNCHANGED: the ext was never the expected type -- not corruption, \
                 a construction path installs the wrong type"
            }
            ExtDrift::VtableOnly => {
                "VTABLE ONLY: one 8-byte store over the vtable word, data untouched"
            }
            ExtDrift::DataOnly => {
                "DATA ONLY: one 8-byte store over the data word, vtable untouched"
            }
            ExtDrift::Both => "BOTH words replaced: a whole fat pointer was assigned over ext",
        }
    }
}

/// Compare an `ext` fat pointer against the one recorded at construction.
pub fn ext_drift(now: (usize, usize), born: (usize, usize)) -> ExtDrift {
    match (now.0 == born.0, now.1 == born.1) {
        (true, true) => ExtDrift::Intact,
        (false, true) => ExtDrift::DataOnly,
        (true, false) => ExtDrift::VtableOnly,
        (false, false) => ExtDrift::Both,
    }
}

impl Process {
    /// The `kernel_hal::cache_stat` program slot of this process.
    pub fn cache_prog(&self) -> u16 {
        self.cache_prog.load(Ordering::Relaxed)
    }

    /// Set at `execve` (to the new image's name) and by `fork` (the parent's).
    pub fn set_cache_prog(&self, slot: u16) {
        self.cache_prog.store(slot, Ordering::Relaxed);
    }

    /// State of the guards around `ext`, as `(lo_ok, hi_ok)`.
    pub fn ext_canaries(&self) -> (bool, bool) {
        (self.canary_lo == EXT_CANARY, self.canary_hi == EXT_CANARY)
    }

    /// Raw guard values, so a report can show WHAT overwrote them.
    pub fn ext_canary_values(&self) -> (u64, u64) {
        (self.canary_lo, self.canary_hi)
    }

    /// The `ext` fat pointer as it currently reads, as `(data, vtable)`.
    ///
    /// `dyn Any + Send + Sync` and `dyn Any` share a vtable (auto traits carry
    /// no vtable entries), so this is directly comparable with what a
    /// `downcast_ref` failure reports.
    #[inline]
    pub fn ext_fat(&self) -> (usize, usize) {
        let fat: [usize; 2] =
            unsafe { core::mem::transmute::<&dyn Any, [usize; 2]>(&*self.ext as &dyn Any) };
        (fat[0], fat[1])
    }

    /// Snapshot the `ext` fat pointer, called once immediately after the
    /// `Arc<Process>` is built and BEFORE the process is published to its job —
    /// so nothing else can have touched the field yet.
    ///
    /// The guards around `ext` have come back intact on every sighting, which
    /// says the field is hit exactly rather than overrun. What they cannot say
    /// is WHICH of the two words moved, or what the original was. Comparing
    /// against this snapshot answers both: an unchanged `data` with a changed
    /// `vtable` is a single 8-byte store, both changed is a whole fat pointer
    /// being assigned, and neither changed would mean the process genuinely
    /// never carried a `LinuxProcess` (falsifying the corruption theory
    /// outright).
    fn record_ext_birth(&self) {
        let (data, vtable) = self.ext_fat();
        self.ext_born[0].store(data, Ordering::Relaxed);
        self.ext_born[1].store(vtable, Ordering::Relaxed);
    }

    /// The snapshot taken by [`Process::record_ext_birth`], as `(data, vtable)`.
    #[inline]
    pub fn ext_born(&self) -> (usize, usize) {
        (
            self.ext_born[0].load(Ordering::Relaxed),
            self.ext_born[1].load(Ordering::Relaxed),
        )
    }

    /// How the `ext` fat pointer now compares with the snapshot taken at
    /// construction. [`ExtDrift::data_moved`] is the question a caller must ask
    /// BEFORE dereferencing a reference a successful `downcast_ref` gave it.
    pub fn ext_drift(&self) -> ExtDrift {
        ext_drift(self.ext_fat(), self.ext_born())
    }
}

/// The queue length at which [`ProcessInner::get_cancel_token`] first sweeps
/// out the senders whose waits are over; after that at every power of two.
const PRUNE_CANCEL_TOKENS_AT: usize = 16;

/// The cancel tokens parked on one handle value: a `oneshot::Sender` per
/// `zx_object_wait_one`/`zx_object_wait_async` still waiting, fired when the
/// handle is closed or moved.
///
/// A token's sender stays here until then, but the wait that took it is
/// usually long over: every wait on a long-lived handle pushed one and
/// nothing ever took one out, and the x86_64 core-tests boot died of it 458
/// cases in -- a kernel OOM with 4.2 million 72-byte senders live (~288 MiB)
/// and the queue's own buffer at 64 MiB, from `grow_one` in `take`. A sender
/// whose receiver is gone has nothing left to tell, so it is swept out.
///
/// The sweep runs when the queue has grown to `sweep_at`, and the next one
/// is set at twice what that sweep kept: as many new tokens again as there
/// are live waits, so each token costs amortised constant time whatever the
/// queue holds. Sweeping at every power of two of the live length did not:
/// with 4095 live waits every push took the length to 4096 and the next
/// call scanned them all again, under the process lock.
#[derive(Default)]
struct CancelQueue {
    senders: Vec<Sender<()>>,
    sweep_at: usize,
    #[cfg(test)]
    sweeps: usize,
}

impl CancelQueue {
    fn take(&mut self) -> Receiver<()> {
        if self.senders.len() >= self.sweep_at.max(PRUNE_CANCEL_TOKENS_AT) {
            self.senders.retain(|sender| !sender.is_canceled());
            self.sweep_at = (2 * self.senders.len()).max(PRUNE_CANCEL_TOKENS_AT);
            #[cfg(test)]
            {
                self.sweeps += 1;
            }
        }
        let (sender, receiver) = oneshot::channel();
        self.senders.push(sender);
        receiver
    }
}

#[derive(Default)]
struct ProcessInner {
    status: Status,
    max_handle_id: u32,
    handles: HandleMap,
    threads: Vec<Arc<Thread>>,

    // special info
    debug_addr: usize,
    dyn_break_on_load: usize,
    critical_to_job: Option<(Arc<Job>, bool)>,
}

/// The KoIDs of the vDSO VMOs, once the loader has made them; zero while
/// unset. Zircon has one base vDSO and a few variants (`vdso/test1`,
/// `vdso/test2`), all of which count as the vDSO for the syscall policy.
static VDSO_VMO_KOIDS: [AtomicU64; 4] = [
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
];

/// Name a VMO that holds a vDSO, so that mapping it executable into a
/// process records the vDSO code range of that process
/// ([`Process::set_vdso_code`]). Every process maps one of them: userboot
/// hands the handle down and `zx_vmar_map`s it, as Zircon's `VDso` does.
/// Only the first four distinct VMOs are remembered.
pub fn register_vdso_vmo(koid: KoID) {
    for slot in VDSO_VMO_KOIDS.iter() {
        let seen = slot.load(Ordering::Acquire);
        if seen == koid {
            return;
        }
        if seen == 0
            && slot
                .compare_exchange(0, koid, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            return;
        }
    }
}

/// Whether `koid` is a vDSO VMO's. See [`register_vdso_vmo`].
pub fn is_vdso_vmo(koid: KoID) -> bool {
    koid != 0
        && VDSO_VMO_KOIDS
            .iter()
            .any(|slot| slot.load(Ordering::Acquire) == koid)
}

/// Status of a process.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Default)]
pub enum Status {
    /// Initial state, no thread present in process.
    #[default]
    Init,
    /// First thread has started and is running.
    Running,
    /// Process has exited with the code.
    Exited(i64),
}

impl Process {
    /// Create a new process in the `job`.
    pub fn create(job: &Arc<Job>, name: &str) -> ZxResult<Arc<Self>> {
        Self::create_with_ext(job, name, ())
    }

    /// Create a new process with extension info.
    pub fn create_with_ext(
        job: &Arc<Job>,
        name: &str,
        ext: impl Any + Send + Sync,
    ) -> ZxResult<Arc<Self>> {
        Self::create_with_vmar(job, name, VmAddressRegion::try_new_root()?, ext)
    }

    /// Create the initial userspace process with KoID 1 (Linux `init` / PID 1).
    pub fn create_init_with_ext(
        job: &Arc<Job>,
        name: &str,
        ext: impl Any + Send + Sync,
    ) -> ZxResult<Arc<Self>> {
        Self::create_init_with_vmar(job, name, VmAddressRegion::try_new_root()?, ext)
    }

    fn create_init_with_vmar(
        job: &Arc<Job>,
        name: &str,
        vmar: Arc<VmAddressRegion>,
        ext: impl Any + Send + Sync,
    ) -> ZxResult<Arc<Self>> {
        let space = Space::own(vmar);
        let proc = Arc::new(Process {
            base: KObjectBase::with_id(INIT_PID, name, Signal::default()),
            _counter: CountHelper::new(),
            cache_prog: core::sync::atomic::AtomicU16::new(0),
            job: job.clone(),
            policy: job.policy(),
            pid_release: core::sync::atomic::AtomicU8::new(0),
            birth: NEXT_BIRTH.fetch_add(1, Ordering::Relaxed),
            left_job: AtomicBool::new(false),
            space: Mutex::new(space),
            canary_lo: EXT_CANARY,
            ext_type: core::any::Any::type_id(&ext),
            ext: Box::new(ext),
            canary_hi: EXT_CANARY,
            ext_born: [AtomicUsize::new(0), AtomicUsize::new(0)],
            exceptionate: Exceptionate::new(ExceptionChannelType::Process),
            debug_exceptionate: Exceptionate::new(ExceptionChannelType::Debugger),
            dead_threads_time: AtomicU64::new(0),
            dead_threads_sys_time: AtomicU64::new(0),
            dead_threads_switches: Default::default(),
            dead_threads_faults: Default::default(),
            left_spaces_peak: AtomicUsize::new(0),
            leader_sched: Mutex::new(None),
            prog_slot: AtomicU32::new(0),
            exit_code_hint: AtomicI64::new(i64::MIN),
            exited: AtomicBool::new(false),
            futexes: Mutex::new(FutexTable::default()),
            termination_work: Mutex::new(Some(Vec::new())),
            inner: Mutex::new(ProcessInner::default()),
        });
        proc.record_ext_birth();
        job.add_process(proc.clone())?;
        Ok(proc)
    }

    /// Create a process with a fixed KoID (Linux PID). Used for PID 1 (init)
    /// and the reserved per-terminal shell range (101..). The caller is
    /// responsible for keeping these IDs unique and out of the `new_koid`
    /// range (which starts well above them).
    pub fn create_with_fixed_id_ext(
        job: &Arc<Job>,
        id: KoID,
        name: &str,
        ext: impl Any + Send + Sync,
    ) -> ZxResult<Arc<Self>> {
        let proc = Arc::new(Process {
            base: KObjectBase::with_id(id, name, Signal::default()),
            _counter: CountHelper::new(),
            cache_prog: core::sync::atomic::AtomicU16::new(0),
            job: job.clone(),
            policy: job.policy(),
            pid_release: core::sync::atomic::AtomicU8::new(0),
            birth: NEXT_BIRTH.fetch_add(1, Ordering::Relaxed),
            left_job: AtomicBool::new(false),
            space: Mutex::new(Space::own(VmAddressRegion::try_new_root()?)),
            canary_lo: EXT_CANARY,
            ext_type: core::any::Any::type_id(&ext),
            ext: Box::new(ext),
            canary_hi: EXT_CANARY,
            ext_born: [AtomicUsize::new(0), AtomicUsize::new(0)],
            exceptionate: Exceptionate::new(ExceptionChannelType::Process),
            debug_exceptionate: Exceptionate::new(ExceptionChannelType::Debugger),
            dead_threads_time: AtomicU64::new(0),
            dead_threads_sys_time: AtomicU64::new(0),
            dead_threads_switches: Default::default(),
            dead_threads_faults: Default::default(),
            left_spaces_peak: AtomicUsize::new(0),
            leader_sched: Mutex::new(None),
            prog_slot: AtomicU32::new(0),
            exit_code_hint: AtomicI64::new(i64::MIN),
            exited: AtomicBool::new(false),
            futexes: Mutex::new(FutexTable::default()),
            termination_work: Mutex::new(Some(Vec::new())),
            inner: Mutex::new(ProcessInner::default()),
        });
        proc.record_ext_birth();
        job.add_process(proc.clone())?;
        Ok(proc)
    }

    /// Create a new process with extension info and vmar.
    pub fn create_with_vmar(
        job: &Arc<Job>,
        name: &str,
        vmar: Arc<VmAddressRegion>,
        ext: impl Any + Send + Sync,
    ) -> ZxResult<Arc<Self>> {
        Self::create_in(job, name, Space::own(vmar), ext, None)
    }

    /// [`Self::create_with_ext`] with the pid `id` (`clone3`'s `set_tid`):
    /// `ALREADY_EXISTS` when somebody wears it.
    pub fn create_with_ext_at(
        job: &Arc<Job>,
        name: &str,
        ext: impl Any + Send + Sync,
        id: Option<KoID>,
    ) -> ZxResult<Arc<Self>> {
        let vmar = VmAddressRegion::try_new_root()?;
        Self::create_in(job, name, Space::own(vmar), ext, id)
    }

    /// Create a new process that runs in `lender`'s address space until it
    /// takes one of its own with [`Process::own_address_space`]: a `vfork`
    /// child (`CLONE_VM | CLONE_VFORK`). Neither one's end unmaps it while
    /// the other still runs in it. `BAD_STATE` once `lender` has terminated:
    /// it has nothing left to lend.
    pub fn create_sharing_address_space(
        job: &Arc<Job>,
        name: &str,
        lender: &Process,
        ext: impl Any + Send + Sync,
    ) -> ZxResult<Arc<Self>> {
        Self::create_sharing_address_space_at(job, name, lender, ext, None)
    }

    /// [`Self::create_sharing_address_space`] with the pid `id`.
    pub fn create_sharing_address_space_at(
        job: &Arc<Job>,
        name: &str,
        lender: &Process,
        ext: impl Any + Send + Sync,
        id: Option<KoID>,
    ) -> ZxResult<Arc<Self>> {
        let space = {
            let lent = lender.space.lock();
            Space {
                vmar: lent.vmar.clone(),
                hold: Some(lent.hold.clone().ok_or(ZxError::BAD_STATE)?),
            }
        };
        Self::create_in(job, name, space, ext, id)
    }

    fn create_in(
        job: &Arc<Job>,
        name: &str,
        space: Space,
        ext: impl Any + Send + Sync,
        id: Option<KoID>,
    ) -> ZxResult<Arc<Self>> {
        let base = match id {
            Some(id) => {
                KObjectBase::with_name_pooled_at(name, id).ok_or(ZxError::ALREADY_EXISTS)?
            }
            None => KObjectBase::with_name_pooled(name),
        };
        let proc = Arc::new(Process {
            base,
            _counter: CountHelper::new(),
            cache_prog: core::sync::atomic::AtomicU16::new(0),
            job: job.clone(),
            policy: job.policy(),
            pid_release: core::sync::atomic::AtomicU8::new(0),
            birth: NEXT_BIRTH.fetch_add(1, Ordering::Relaxed),
            left_job: AtomicBool::new(false),
            space: Mutex::new(space),
            canary_lo: EXT_CANARY,
            ext_type: core::any::Any::type_id(&ext),
            ext: Box::new(ext),
            canary_hi: EXT_CANARY,
            ext_born: [AtomicUsize::new(0), AtomicUsize::new(0)],
            exceptionate: Exceptionate::new(ExceptionChannelType::Process),
            debug_exceptionate: Exceptionate::new(ExceptionChannelType::Debugger),
            dead_threads_time: AtomicU64::new(0),
            dead_threads_sys_time: AtomicU64::new(0),
            dead_threads_switches: Default::default(),
            dead_threads_faults: Default::default(),
            left_spaces_peak: AtomicUsize::new(0),
            leader_sched: Mutex::new(None),
            prog_slot: AtomicU32::new(0),
            exit_code_hint: AtomicI64::new(i64::MIN),
            exited: AtomicBool::new(false),
            futexes: Mutex::new(FutexTable::default()),
            termination_work: Mutex::new(Some(Vec::new())),
            inner: Mutex::new(ProcessInner::default()),
        });
        proc.record_ext_birth();
        job.add_process(proc.clone())?;
        Ok(proc)
    }

    /// Start the first thread in the process.
    ///
    /// This causes a thread to begin execution at the program
    /// counter specified by `entry` and with the stack pointer set to `stack`.
    /// The arguments `arg1` and `arg2` are arranged to be in the architecture
    /// specific registers used for the first two arguments of a function call
    /// before the thread is started. All other registers are zero upon start.
    ///
    /// # Example
    /// ```
    /// # use std::sync::Arc;
    /// # use zircon_object::task::*;
    /// # use zircon_object::object::*;
    /// # kernel_hal::init();
    /// # async_std::task::block_on(async {
    /// let job = Job::root();
    /// let proc = Process::create(&job, "proc").unwrap();
    /// let thread = Thread::create(&proc, "thread").unwrap();
    /// let handle = Handle::new(proc.clone(), Rights::DEFAULT_PROCESS);
    ///
    /// // start the new thread
    /// proc.start(&thread, 1, 4, Some(handle), 2, |thread| Box::pin(async move {
    ///     let cx = thread.wait_for_run().await;
    ///     assert_eq!(cx.general().rip, 1);  // entry
    ///     assert_eq!(cx.general().rsp, 4);  // stack_top
    ///     assert_eq!(cx.general().rdi, 3);  // arg0 (handle)
    ///     assert_eq!(cx.general().rsi, 2);  // arg1
    ///     thread.put_context(cx);
    /// })).unwrap();
    ///
    /// # let object: Arc<dyn KernelObject> = thread.clone();
    /// # object.wait_signal(Signal::THREAD_TERMINATED).await;
    /// # });
    /// ```
    pub fn start(
        &self,
        thread: &Arc<Thread>,
        entry: usize,
        stack: usize,
        arg1: Option<Handle>,
        arg2: usize,
        thread_fn: ThreadFn,
    ) -> ZxResult {
        let handle_value;
        {
            let mut inner = self.inner.lock();
            if !inner.contains_thread(thread) {
                return Err(ZxError::ACCESS_DENIED);
            }
            if inner.status != Status::Init {
                return Err(ZxError::BAD_STATE);
            }
            // A process not yet started holds next to no handles; the cap
            // is checked all the same, before anything changes.
            handle_value = match arg1.map(|handle| inner.add_handle(handle)) {
                None => INVALID_HANDLE,
                Some(Ok(value)) => value,
                Some(Err(handle)) => {
                    drop(inner);
                    drop(handle);
                    return Err(ZxError::NO_RESOURCES);
                }
            };
            inner.status = Status::Running;
        }
        thread.set_first_thread();
        let res = thread.start_with(
            |ctx| {
                ctx.setup_uspace(entry, stack, &[handle_value as usize, arg2, 0]);
                // AArch64 bare-metal enables extended state on the first hardware
                // access trap. Hosted execution cannot trap it lazily, while the
                // current RISC-V and x86-64 Fuchsia images require it at startup.
                #[cfg(not(all(target_arch = "aarch64", not(feature = "libos"))))]
                ctx.enable_extended_state();
            },
            thread_fn,
        );
        if res.is_err() && handle_value != INVALID_HANDLE {
            self.inner.lock().remove_handle(handle_value).ok();
        }
        res
    }

    /// Start `thread`, one of this process's, by `zx_thread_start`.
    ///
    /// A thread started this way in a process nothing has started yet is
    /// the process's initial thread, and the process is running from then
    /// on (`Threads.ThreadStartOnInitialThread`): `zx_process_start` is
    /// `BAD_STATE` afterwards (`ProcessStartOnSecondThread`). It used to be
    /// the other way round, the thread refused with `BAD_STATE` until
    /// `zx_process_start` had run. A process that exited starts nothing.
    pub fn start_thread(
        &self,
        thread: &Arc<Thread>,
        setup: impl FnOnce(&mut kernel_hal::context::UserContext),
        thread_fn: ThreadFn,
    ) -> ZxResult {
        let became_running = {
            let mut inner = self.inner.lock();
            // An exited process answers BAD_STATE before the membership
            // check: the kill took its never-started threads off the list.
            if matches!(inner.status, Status::Exited(_)) {
                return Err(ZxError::BAD_STATE);
            }
            if !inner.contains_thread(thread) {
                return Err(ZxError::ACCESS_DENIED);
            }
            match inner.status {
                Status::Init => {
                    inner.status = Status::Running;
                    true
                }
                Status::Running | Status::Exited(_) => false,
            }
        };
        if became_running {
            thread.set_first_thread();
        }
        let res = thread.start_with(setup, thread_fn);
        // Two starts of the same new thread at once: the one that moved the
        // process to `Running` may be the one `start_with` refuses, because
        // the other got there first. Its transition stands then, since the
        // thread IS running; what goes back to `Init` is only a transition
        // nothing came of. And the start that won re-asserts `Running`, in
        // case the loser's roll-back slipped in between.
        match &res {
            Ok(()) => {
                let mut inner = self.inner.lock();
                if inner.status == Status::Init {
                    inner.status = Status::Running;
                }
            }
            Err(_) if became_running => {
                let mut inner = self.inner.lock();
                if inner.status == Status::Running && thread.state() == ThreadState::New {
                    inner.status = Status::Init;
                }
            }
            Err(_) => {}
        }
        res
    }

    /// Set process status to Running.
    pub fn set_status_running(&self) -> bool {
        let mut inner = self.inner.lock();
        // NEVER resurrect a process that has already exited. `Process::exit()`
        // on a process with no threads yet (process.rs, the `threads.is_empty()`
        // branch) runs the FULL teardown immediately: vmar.clear(),
        // PROCESS_TERMINATED latched, removed from its Job, hunter::task_exit.
        // A forked child is published into ROOT_JOB by create_with_ext BEFORE
        // its address space is copied and before it has any thread, so a
        // concurrent SIGKILL (or `kill -9 -1`, or Job::kill) can do exactly
        // that mid-fork. Unconditionally stamping Running afterwards produced a
        // process that is simultaneously "running with threads" and "already
        // terminated": in no job, invisible to the reaper, with a torn-down
        // address space and its termination callback already fired. Report the
        // refusal so the caller can abandon the half-built child instead.
        if let Status::Exited(_) = inner.status {
            return false;
        }
        inner.status = Status::Running;
        true
    }

    /// Exit current process with `retcode`.
    /// The process do not terminate immediately when exited.
    /// It will terminate after all its child threads are terminated.
    pub fn exit(&self, retcode: i64) {
        self.exit_inner(retcode, None)
    }

    /// [`Self::exit`] by `caller`, one of this process's threads, on its way
    /// out: `exit_group`, or a signal or fault that kills the process.
    ///
    /// When `caller` is the only thread left, a Linux process becomes
    /// waitable when that thread is gone, as a Zircon one does, and not at
    /// once: the waiter then finds the address space unmapped and its memory
    /// back, as Linux's `do_exit` gives it (`exit_mm` before `exit_notify`).
    /// A parent that reaped a child which filled memory and forked the next
    /// one found the RAM still in use for the seconds the unmap took (LTP
    /// `min_free_kbytes`). A thread that calls this is not one parked in a
    /// blocking call, so it does finish dying, which is what the early
    /// signal of [`Self::exit`] is there for.
    pub fn exit_from(&self, caller: KoID, retcode: i64) {
        self.exit_inner(retcode, Some(caller))
    }

    fn exit_inner(&self, retcode: i64, caller: Option<KoID>) {
        // The two things this does to the world -- killing the threads and
        // closing the handles -- both happen with `inner` let go.
        //
        // `thread.kill()` takes that thread's `inner`, and a thread that
        // terminates takes its own `inner` and then this process's, through
        // `remove_thread`. Holding `inner` across the kill made this path
        // process -> thread against that path's thread -> process: the same
        // pair of spin locks in two orders, taken with interrupts off, which is
        // two CPUs that never come back. And closing a handle runs the object's
        // own `Drop` -- `SuspendToken` resumes its task, `EventPair` signals
        // its peer, and a `Drop` that comes back to this table asks for the
        // very lock it is being run under.
        let (threads, handles, first) = {
            let mut inner = self.inner.lock();
            let already_exited = matches!(inner.status, Status::Exited(_));
            if !already_exited {
                inner.status = Status::Exited(retcode);
                self.exited.store(true, Ordering::Release);
            }
            // BEFORE the clone, which is a `lock incq` through every entry:
            // see `thread_entry_looks_live` for the capture that made this
            // the machine's last instruction.
            inner.sweep_corrupt_threads(self.base.id, "Process::exit");
            (
                inner.threads.clone(),
                if already_exited {
                    Default::default()
                } else {
                    core::mem::take(&mut inner.handles)
                },
                !already_exited,
            )
        };
        // The exit is on file and nobody has been told yet: the moment the
        // layer above records it (`acct`), so that a parent woken by the
        // death finds the record already written.
        if first && self.has_ext() {
            if let Some(record) = EXIT_RECORDER.get() {
                record(self, retcode);
            }
        }
        if threads.is_empty() {
            drop(handles);
            self.terminate();
            return;
        }
        for thread in threads.iter() {
            thread.kill();
        }
        drop(handles);
        // Linux wait semantics: a process becomes waitable the moment its
        // exit status is published (a zombie), NOT when its last thread has
        // finished dying. Signal termination NOW: `Thread::kill` is a no-op
        // for threads parked inside blocking Linux syscalls (only futex's
        // `blocking_run` arms the killer; poll/epoll/read never observe
        // `Dying`), so e.g. a GTK helper thread parked in poll(-1) keeps the
        // process in Exited-but-not-terminated limbo forever. With the
        // signal deferred to `terminate()`, the parent's wait4 slept forever
        // on a child whose status was already on file — observed as shell
        // wrappers wedged on children that ps no longer showed. Setting the
        // signal here wakes wait_child/wait_child_any and fires the
        // fork-time SIGCHLD callback exactly once (signal_set on an
        // already-set bit does not refire when `terminate()` runs later).
        //
        // Linux processes only. A Zircon process is terminated when its last
        // thread is gone, and its tests hold the kernel to that: with the
        // signal published here, `ProcessTest.GetInfoRuntime` saw
        // ZX_PROCESS_TERMINATED while the killed thread was still running
        // down, and two reads of ZX_INFO_TASK_RUNTIME straddling its death
        // disagreed (1568900 then 4881500 ns, 2 boots of 12 here). A Zircon
        // thread's kill always lands, so nothing waits for ever on
        // `terminate()`.
        let only_caller = caller.is_some_and(|c| {
            threads
                .iter()
                .all(|t| t.id() == c || t.state() == ThreadState::Dead)
        });
        if self.has_ext() && !only_caller {
            self.base.signal_set(Signal::PROCESS_TERMINATED);
            self.run_termination_work();
        }
    }

    /// Run `work` once this process is terminated (at once if it already
    /// is), on the CPU that terminates it, after `PROCESS_TERMINATED` is set
    /// and with no lock of this process or its object held.
    ///
    /// For teardown that is too big for a signal callback. A callback runs
    /// inside `signal_change`, under the object's spin lock, with interrupts
    /// off; the Linux layer's teardown of a dead process (closing every file,
    /// a QEMU's VM and vCPU fds with 12 GiB of guest memory among them,
    /// detaching shared memory, reparenting, signalling the parent) ran
    /// there, while the process's other threads were still alive on other
    /// CPUs. Any of them, or anyone else, that sent this CPU an IPI and
    /// waited for its answer (a TLB shootdown) waited for all of that.
    pub fn add_termination_work(&self, work: TerminationWork) {
        let mut slot = self.termination_work.lock();
        match slot.as_mut() {
            Some(list) => list.push(work),
            None => {
                drop(slot);
                work();
            }
        }
    }

    /// The termination work, once: taken under its lock, run without it.
    fn run_termination_work(&self) {
        let list = self.termination_work.lock().take();
        for work in list.into_iter().flatten() {
            work();
        }
    }

    /// Whether this process carries an extension (a Linux process does; a
    /// Zircon one is created with `()`). The two differ on when termination
    /// is published: see [`exit`](Self::exit).
    pub(crate) fn has_ext(&self) -> bool {
        !self.ext.is::<()>()
    }

    /// The process finally terminates.
    fn terminate(&self) {
        let mut inner = self.inner.lock();
        let retcode = match inner.status {
            Status::Exited(retcode) => retcode,
            _ => {
                inner.status = Status::Exited(0);
                self.exited.store(true, Ordering::Release);
                0
            }
        };
        // Take the table out and let it go with ITS OWN lock released, for the
        // same reason as the handle table in `exit`: dropping the last
        // `Arc<Futex>` drops its waiter queue and its owner, and that runs code
        // this module does not own -- a `Waker`'s vtable, the oneshot send in
        // `ExceptionObject::drop`, and a `Thread` whose `proc` field is a
        // strong `Arc` back to this very process. `clear()` ran all of it under
        // the lock. No test pins this one: the chain has no acquire of the
        // futex lock in it today, so the shape is a hazard rather than a
        // reproducible wedge, and a test that only checked the table came out
        // empty would pass with the bug in place.
        drop(inner);
        let futexes = core::mem::take(&mut *self.futexes.lock());
        drop(futexes);

        // Keep the exited process object around for wait/status, but release
        // userspace mappings as soon as the last thread is gone.
        //
        // `vmar.clear` must not run while a GPU client is still mapped AND
        // holding an IRQ-off lock: that was the glxgears-window-close panic
        // (HOLDER waits TLB ack for 8s). The clear path itself now drops the
        // VMAR lock before the shootdown; this call is just the CPU-side unmap
        // so GEM teardown below cannot free frames still in the page tables.
        //
        // Through the hold, and let go of with the lock released: the clear
        // runs here when this was the last process in the address space, and
        // waits for the last one when a `vfork` child or its parent is still
        // running in it.
        //
        // Its peak first, which the clear starts over: `do_exit()`'s
        // `setmax_mm_hiwater_rss(&tsk->signal->maxrss, mm)`, so the reaper's
        // rusage still has it.
        self.keep_resident_peak(&self.vmar());
        let hold = self.space.lock().hold.take();
        drop(hold);

        self.base.signal_set(Signal::PROCESS_TERMINATED);
        self.run_termination_work();
        self.exceptionate.shutdown();
        self.debug_exceptionate.shutdown();

        // Out of the job, and past what is kept by pid.
        self.leave_job();
        // If we are critical to a job, we need to take action.
        //
        // Copied out and the lock DROPPED before the kill, for the same reason
        // as the hook just above. `Job::kill` walks the whole job tree and
        // tears down every process in it, each one doing its own
        // `vmar.clear()` and teardown hook -- tens or hundreds of milliseconds
        // apiece. Holding this lock means holding an IRQ-off spin lock for all
        // of it, and a CPU with interrupts off cannot ack a TLB shootdown, so a
        // peer in `vmar.clear` spins until the 8 s deadlock detector kills the
        // machine. That is the glxgears-window-close panic the comment above
        // describes, and the shape is the same one.
        let critical = self.inner.lock().critical_to_job.clone();
        if let Some((job, retcode_nonzero)) = critical {
            if !retcode_nonzero || retcode != 0 {
                job.kill();
            }
        }
    }

    /// Leave the job and let go of everything kept by this pid (the
    /// security state, the buffers of the layers above), once, with every
    /// thread gone: from here the pid a reap gives back
    /// ([`Self::release_pid_once_reaped`]) names nothing any more.
    fn leave_job(&self) {
        if self.left_job.swap(true, Ordering::AcqRel) {
            return;
        }
        self.job.remove_process(self.base.id);
        // hunter: central teardown hook — releases this process's security
        // state (syscall whitelist, anomaly counters, W^X region history) on
        // EVERY exit path (normal, exit_group, signal-kill, exception), so a
        // recycled pid can never inherit stale policy or pre-charged counters.
        hunter::task_exit(self.base.id);
        // Same idea, for resources this crate cannot name. `linux-object` owns
        // the DRM/GEM buffer pool, which is keyed by pid and has no other
        // release path: Linux frees a file's GEM objects from the DRM fd's
        // release handler, and without an equivalent a dumb buffer outlived its
        // creator forever. Registered once at boot; a `fn` pointer read under a
        // short lock, and no hook at all in the libos/test builds.
        //
        // Copy the fn out and DROP the lock before calling it. `if let Some(h)
        // = *PROCESS_EXIT_HOOK.lock() { h(...) }` keeps the IRQ-off guard
        // alive for the whole body — so nouveau_release_process (RM ctx_free,
        // gem_free, tens/hundreds of ms) ran with interrupts disabled. That
        // CPU could not ack TLB shootdowns; a peer in vmar.clear (or the
        // compositor's next mmap) spun until the 8s deadlock detector killed
        // the machine. Observed: close glxgears window → Mesa X error → panic
        // a few seconds later.
        let hook = *PROCESS_EXIT_HOOK.lock();
        if let Some(hook) = hook {
            hook(self.base.id);
        }
        // Out of the job and past every teardown keyed by pid: if Linux has
        // already reaped it, the number may be somebody else's from here.
        self.pid_release_step(PID_LEFT_JOB);
    }

    /// A number no other process has had since boot: what tells this one
    /// from a later one given the same pid (a `/proc/<pid>` inode number).
    pub fn birth(&self) -> u64 {
        self.birth
    }

    /// Linux has reaped this process (`release_task()`): its pid goes back
    /// to the pool, even while pidfds, open `/proc/<pid>` directories or
    /// anything else still keep the object. Not before it has also left its
    /// job, whose table is keyed by KoID and whose teardown hooks speak of
    /// the pid: a process collected by a `wait*` while its last thread is
    /// still dying gives the number back when it is out.
    pub fn release_pid_once_reaped(&self) {
        self.pid_release_step(PID_REAPED);
    }

    fn pid_release_step(&self, step: u8) {
        let before = self.pid_release.fetch_or(step, Ordering::AcqRel);
        if before & step == 0 && (before | step) == PID_REAPED | PID_LEFT_JOB {
            self.base.release_pooled_id();
        }
    }

    /// Check whether `condition` is allowed in the parent job's policy.
    ///
    /// All five actions a job may set are answered here. Three of them used to
    /// fall into an `unimplemented!()`, and a job can set any of them through
    /// `zx_job_set_policy`: reaching the condition afterwards panicked the
    /// kernel from an ordinary syscall.
    pub fn check_policy(&self, condition: PolicyCondition) -> ZxResult {
        match self
            .policy
            .get_action(condition)
            .unwrap_or(PolicyAction::Allow)
        {
            PolicyAction::Allow => Ok(()),
            PolicyAction::Deny => Err(ZxError::ACCESS_DENIED),
            // Zircon raises a debug exception first and then allows or denies.
            // There is no exception port wired up here, so the decision is all
            // that is carried out, and the missing half is said out loud
            // rather than panicked over.
            PolicyAction::AllowException => {
                warn!("job policy: {:?} allowed, exception not raised", condition);
                Ok(())
            }
            PolicyAction::DenyException => {
                warn!("job policy: {:?} denied, exception not raised", condition);
                Err(ZxError::ACCESS_DENIED)
            }
            // Zircon terminates the process. Denying is the safe half of that,
            // and the process at least cannot proceed as if it were allowed.
            PolicyAction::Kill => {
                warn!(
                    "job policy: {:?} denied; the kill action is not implemented",
                    condition
                );
                Err(ZxError::ACCESS_DENIED)
            }
        }
    }

    /// Set a process as critical to the job.
    ///
    /// When process terminates, job will be terminated as if `task_kill()` was
    /// called on it. The return code used will be `ZX_TASK_RETCODE_CRITICAL_PROCESS_KILL`.
    ///
    /// The job specified must be the parent of process, or an ancestor.
    ///
    /// If `retcode_nonzero` is true, then job will only be terminated if process
    /// has a non-zero return code.
    pub fn set_critical_at_job(
        &self,
        critical_to_job: &Arc<Job>,
        retcode_nonzero: bool,
    ) -> ZxResult {
        let mut inner = self.inner.lock();
        if inner.critical_to_job.is_some() {
            return Err(ZxError::ALREADY_BOUND);
        }

        let mut job = self.job.clone();
        loop {
            if job.id() == critical_to_job.id() {
                inner.critical_to_job = Some((job, retcode_nonzero));
                return Ok(());
            }
            if let Some(p) = job.parent() {
                job = p;
            } else {
                break;
            }
        }
        Err(ZxError::INVALID_ARGS)
    }

    /// Get process status.
    pub fn status(&self) -> Status {
        self.inner.lock().status
    }

    /// Whether the process has exited: [`exit_code`](Self::exit_code)`.is_some()`
    /// without taking the process lock. See the `exited` field.
    #[inline]
    pub fn has_exited(&self) -> bool {
        self.exited.load(Ordering::Acquire)
    }

    /// Get process exit code if it exited, else returns `None`.
    pub fn exit_code(&self) -> Option<i64> {
        if let Status::Exited(code) = self.status() {
            Some(code)
        } else {
            None
        }
    }

    /// Get the extension.
    #[inline]
    pub fn ext(&self) -> &Box<dyn Any + Send + Sync> {
        &self.ext
    }

    /// Get the `VmAddressRegion` of the process.
    pub fn vmar(&self) -> Arc<VmAddressRegion> {
        self.space.lock().vmar.clone()
    }

    /// Whether another process runs in this one's address space too: a
    /// `vfork` child that has not exec'd, or the parent it borrowed it from.
    pub fn shares_address_space(&self) -> bool {
        self.space.lock().is_shared()
    }

    /// The root of [`vmar`](Self::vmar)'s page table, which every poll of
    /// one of this process's threads loads: without the `Arc` clone and
    /// drop, two atomics on a line every thread of the process writes.
    pub(super) fn user_table(&self) -> kernel_hal::PhysAddr {
        self.space.lock().vmar.table_phys()
    }

    /// [`user_table`](Self::user_table), and the page table it is the root
    /// of, which the caller keeps alive while a CPU may have it loaded.
    #[cfg(target_os = "none")]
    pub(super) fn user_table_pinned(
        &self,
    ) -> (
        kernel_hal::PhysAddr,
        Arc<lock::Mutex<dyn kernel_hal::vm::GenericPageTable>>,
    ) {
        let space = self.space.lock();
        (space.vmar.table_phys(), space.vmar.page_table())
    }

    /// The address space an `execve` loads its new image into: this
    /// process's own, as it is. One it shares -- a `vfork` child's, or the
    /// parent's while that child has not exec'd -- is left to the other and
    /// swapped for a new, empty one, which is what Linux's `exec_mmap()`
    /// does with a shared `mm`. Clearing a shared one instead would unmap
    /// the parent's program from under it. Either way the old image's peak
    /// resident size stays the process's ([`peak_resident_bytes`]).
    ///
    /// [`peak_resident_bytes`]: Self::peak_resident_bytes
    ///
    /// Called by a thread of this process, which goes back to user mode in
    /// the new one: this CPU is switched to it here.
    pub fn own_address_space(&self) -> Arc<VmAddressRegion> {
        self.try_own_address_space().expect("failed to alloc frame")
    }

    /// [`Self::own_address_space`], or `NO_MEMORY` when a shared space has
    /// to be left and there is no frame for the new one's page table: what
    /// `execve` from a `vfork` child answers with every frame taken (a fork
    /// bomb of shells, QEMU 2 GiB, 2026-11-23), where it was a kernel panic.
    pub fn try_own_address_space(&self) -> ZxResult<Arc<VmAddressRegion>> {
        let fresh = if self.space.lock().is_shared() {
            Some(VmAddressRegion::try_new_root()?)
        } else {
            None
        };
        // The image being replaced leaves its peak with the process, as
        // `exec_mmap()` folds the old `mm`'s into `signal->maxrss`: the
        // caller empties this space next, or it goes back to the process
        // that lent it, and either way it is not this process's any more.
        self.keep_resident_peak(&self.vmar());
        let vmar = match fresh {
            Some(vmar) => vmar,
            None => return Ok(self.vmar()),
        };
        let lent = {
            let mut space = self.space.lock();
            space.vmar = vmar.clone();
            space.hold.replace(Arc::new(AddressSpace(vmar.clone())))
        };
        // The last hold unmaps, so let go with the lock released.
        drop(lent);
        super::thread::activate_user_paging(vmar.table_phys());
        Ok(vmar)
    }

    /// Get the job of the process.
    pub fn job(&self) -> Arc<Job> {
        self.job.clone()
    }

    /// Add a handle to the process.
    ///
    /// `BAD_STATE` once the process has exited, and the handle is closed.
    /// [`exit`](Self::exit) takes the table out exactly once, while the
    /// process's other threads may still be running towards their kill; a
    /// handle one of them installed after that stayed in a table nobody would
    /// ever empty again, and keeping its object alive for as long as the
    /// process object lived. A handle to one of the process's own threads
    /// made that a cycle -- thread to process to table to thread -- that
    /// nothing broke. The status is read under the same hold of `inner` that
    /// `exit` sets it and takes the table under, so no handle slips between.
    pub fn add_handle(&self, handle: Handle) -> ZxResult<HandleValue> {
        let mut inner = self.inner.lock();
        if inner.has_exited() {
            // Closed with the lock let go: see `remove_handles`.
            drop(inner);
            drop(handle);
            return Err(ZxError::BAD_STATE);
        }
        inner.add_handle(handle).map_err(|handle| {
            drop(inner);
            drop(handle);
            ZxError::NO_RESOURCES
        })
    }

    /// Add all handles to the process, or none of them: `BAD_STATE`, and
    /// every one closed, once it has exited (see [`add_handle`](Self::add_handle)).
    pub fn add_handles(&self, handles: Vec<Handle>) -> ZxResult<Vec<HandleValue>> {
        let mut inner = self.inner.lock();
        if inner.has_exited() {
            drop(inner);
            drop(handles);
            return Err(ZxError::BAD_STATE);
        }
        let table = &mut *inner;
        match handle_table::add_all(&mut table.handles, &mut table.max_handle_id, handles) {
            Ok(values) => Ok(values),
            Err(handles) => {
                drop(inner);
                drop(handles);
                Err(ZxError::NO_RESOURCES)
            }
        }
    }

    /// Remove a handle from the process
    pub fn remove_handle(&self, handle_value: HandleValue) -> ZxResult<Handle> {
        self.inner.lock().remove_handle(handle_value)
    }

    /// Remove all the named handles from the process, answering them, or one of
    /// the errors if any of the values named nothing.
    ///
    /// Every value is tried whatever the ones before it did, because the callers
    /// -- `install_handle_pair` and the handles `zx_channel_read` had installed
    /// -- are taking back handles the caller will never learn the values of: one
    /// left in the table can never be named again, so it holds its object alive
    /// for as long as the process lives.
    ///
    /// And the handles come out of the lock before they are dropped. Dropping
    /// one runs the object's own `Drop`, which is code this module knows nothing
    /// about: `SuspendToken` resumes its task, `EventPair` signals its peer --
    /// and `signal_change` runs the observers' callbacks under its own lock.
    /// Holding `inner` across that is how a re-entrant acquire of a spin lock
    /// taken with interrupts off happens, and that is a CPU that never comes
    /// back. `Drop` reaching back into this same table (a handle closed on the
    /// way out) is the shortest version of it.
    pub fn remove_handles(&self, handle_values: &[HandleValue]) -> ZxResult<Vec<Handle>> {
        // A `collect()` into a `ZxResult<Vec<_>>` stopped at the first error and
        // left everything behind it installed, which is the opposite of what
        // the contract above promises. `take_all` is proved to try them all.
        let (removed, all_named) = {
            let mut inner = self.inner.lock();
            handle_table::take_all(&mut inner.handles, handle_values)
        };
        if all_named {
            Ok(removed)
        } else {
            // `removed` is dropped here, on the way out, with the lock let go.
            Err(ZxError::BAD_HANDLE)
        }
    }

    /// Remove a handle referring to a kernel object of the given type from the
    /// process.
    ///
    /// The type is settled while the handle is still in the table. It used to
    /// be removed first and downcast after, so a value naming an object of
    /// another kind answered `WRONG_TYPE` **and closed it**: `zx_pmt_unpin`,
    /// the one caller, took away a handle it had just refused to act on, and
    /// if that was the last handle to the object the object went with it. A
    /// syscall that refuses must leave the caller's capabilities as it found
    /// them.
    ///
    /// The peek clones the `Arc` only to ask its type; the clone is dropped
    /// with the table's own reference still there, so no object's `Drop` runs
    /// under the lock -- see [`Process::remove_handles`] for why that matters.
    pub fn remove_object<T: KernelObject>(&self, handle_value: HandleValue) -> ZxResult<Arc<T>> {
        let mut inner = self.inner.lock();
        let (handle, _) = inner
            .handles
            .get(&handle_value)
            .ok_or(ZxError::BAD_HANDLE)?;
        if handle.object.clone().downcast_arc::<T>().is_err() {
            return Err(ZxError::WRONG_TYPE);
        }
        let handle = inner.remove_handle(handle_value)?;
        drop(inner);
        // `.clone()` and not a move: a `Handle` counts in its object's handle
        // census and so cannot be taken apart; the one here goes out of scope
        // on the next line, which is the close the caller asked for.
        handle
            .object
            .clone()
            .downcast_arc::<T>()
            .map_err(|_| ZxError::WRONG_TYPE)
    }

    /// Get a handle from the process
    fn get_handle(&self, handle_value: HandleValue) -> ZxResult<Handle> {
        self.inner.lock().get_handle(handle_value)
    }

    /// Every object it holds a handle to, once each: for a report on a
    /// process (what a hung server was waiting on), not for anything that
    /// acts on them.
    pub fn objects(&self) -> Vec<Arc<dyn KernelObject>> {
        let inner = self.inner.lock();
        let mut seen: Vec<Arc<dyn KernelObject>> = Vec::new();
        for (h, _) in inner.handles.values() {
            if !seen.iter().any(|o| o.id() == h.object.id()) {
                seen.push(h.object.clone());
            }
        }
        seen
    }

    /// How many handles in this process refer to the object with `koid`.
    ///
    /// Used by `ZX_INFO_HANDLE_COUNT`. The Zircon figure is global; without a
    /// cross-process registry this answers for the caller's table — still the
    /// number of *handles*, not `Arc::strong_count` (which also counted every
    /// kernel-held `Arc`).
    pub fn count_handles_to(&self, koid: KoID) -> u32 {
        let inner = self.inner.lock();
        inner
            .handles
            .values()
            .filter(|(h, _)| h.object.id() == koid)
            .count() as u32
    }

    /// Get a futex from the process
    pub fn get_futex(&self, addr: &'static AtomicI32) -> Arc<Futex> {
        self.get_futex_at(addr as *const AtomicI32 as usize)
    }

    /// [`get_futex`](Self::get_futex) for a user word known by its address
    /// (see [`Futex::new_at`]): what the futex syscalls pass, so that no
    /// `&'static` reference is ever made to user memory.
    pub fn get_futex_at(&self, addr: usize) -> Arc<Futex> {
        // The table's sweep hands its victims out rather than dropping them, so
        // they go with the futex lock released: see `FutexTable::get_or_create`.
        let mut swept = Vec::new();
        let futex = self
            .futexes
            .lock()
            .get_or_create(addr, || Futex::new_at(addr), &mut swept);
        drop(swept);
        futex
    }

    /// Duplicate a handle with new `rights`, return the new handle value.
    ///
    /// The handle must have `Rights::DUPLICATE`.
    /// To duplicate the handle with the same rights use `Rights::SAME_RIGHTS`.
    /// If different rights are desired they must be strictly lesser than of the source handle,
    /// or an `ZxError::ACCESS_DENIED` will be raised.
    pub fn dup_handle_operating_rights(
        &self,
        handle_value: HandleValue,
        operation: impl FnOnce(Rights) -> ZxResult<Rights>,
    ) -> ZxResult<HandleValue> {
        let mut inner = self.inner.lock();
        // No exit check needed: `exit` takes the table under this lock in the
        // same hold that sets the status, so after it there is no source to
        // duplicate and this is `BAD_HANDLE`.
        let rights = match inner.handles.get(&handle_value) {
            Some((h, _)) => operation(h.rights)?,
            None => return Err(ZxError::BAD_HANDLE),
        };
        let table = &mut *inner;
        match handle_table::duplicate(
            &mut table.handles,
            &mut table.max_handle_id,
            handle_value,
            rights.bits(),
        ) {
            Ok(value) => Ok(value),
            Err(Refused::BadHandle) => Err(ZxError::BAD_HANDLE),
            Err(Refused::Full(handle)) => {
                // The duplicate goes with the lock let go: see `remove_handles`.
                drop(inner);
                drop(handle);
                Err(ZxError::NO_RESOURCES)
            }
        }
    }

    /// Replace a handle with a new one to the same object, its rights the
    /// answer of `operation` on the old one's, and answer the new value.
    ///
    /// The old value goes and the new one comes under **one** hold of the
    /// table's lock. `zx_handle_replace` used to duplicate and then remove
    /// in two: a sibling thread that closed the old value in between made
    /// the remove answer `BAD_HANDLE`, and the duplicate stayed installed
    /// under a value the caller was never told -- a handle, and the object
    /// behind it, that nothing could ever close before the process died.
    ///
    /// `operation` refusing leaves the table as it was. The old handle is
    /// closed after the lock is let go (see [`Process::remove_handles`]).
    pub fn replace_handle_operating_rights(
        &self,
        handle_value: HandleValue,
        operation: impl FnOnce(Rights) -> ZxResult<Rights>,
    ) -> ZxResult<HandleValue> {
        let (new_value, old) = {
            let mut inner = self.inner.lock();
            let rights = match inner.handles.get(&handle_value) {
                Some((h, _)) => h.rights,
                None => return Err(ZxError::BAD_HANDLE),
            };
            let rights = operation(rights)?;
            let table = &mut *inner;
            // The old one goes out and the new one in, so there is room.
            handle_table::replace(
                &mut table.handles,
                &mut table.max_handle_id,
                handle_value,
                rights.bits(),
            )
            .ok_or(ZxError::BAD_HANDLE)?
        };
        drop(old);
        Ok(new_value)
    }

    /// Get the kernel object corresponding to this `handle_value`,
    /// after checking that this handle has the `desired_rights`.
    pub fn get_object_with_rights<T: KernelObject>(
        &self,
        handle_value: HandleValue,
        desired_rights: Rights,
    ) -> ZxResult<Arc<T>> {
        let (object, rights) = self.get_dyn_object_and_rights(handle_value)?;
        let object = object
            .downcast_arc::<T>()
            .map_err(|_| ZxError::WRONG_TYPE)?;
        if !handle_table::has_rights(rights.bits(), desired_rights.bits()) {
            return Err(ZxError::ACCESS_DENIED);
        }
        Ok(object)
    }

    /// Get the kernel object corresponding to this `handle_value` and this handle's rights.
    pub fn get_object_and_rights<T: KernelObject>(
        &self,
        handle_value: HandleValue,
    ) -> ZxResult<(Arc<T>, Rights)> {
        let (object, rights) = self.get_dyn_object_and_rights(handle_value)?;
        let object = object
            .downcast_arc::<T>()
            .map_err(|_| ZxError::WRONG_TYPE)?;
        Ok((object, rights))
    }

    /// Get the kernel object corresponding to this `handle_value`,
    /// after checking that this handle has the `desired_rights`.
    pub fn get_dyn_object_with_rights(
        &self,
        handle_value: HandleValue,
        desired_rights: Rights,
    ) -> ZxResult<Arc<dyn KernelObject>> {
        let (object, rights) = self.get_dyn_object_and_rights(handle_value)?;
        // check type before rights
        if !handle_table::has_rights(rights.bits(), desired_rights.bits()) {
            return Err(ZxError::ACCESS_DENIED);
        }
        Ok(object)
    }

    /// Get the kernel object corresponding to this `handle_value` and this handle's rights.
    pub fn get_dyn_object_and_rights(
        &self,
        handle_value: HandleValue,
    ) -> ZxResult<(Arc<dyn KernelObject>, Rights)> {
        // The object and the rights, not a `Handle`: a clone of the handle
        // is a handle more for the object to count, and one less when it
        // goes a moment later, each under the object's census lock. Every
        // call on a handle (a driver's every FIFO turn) came through here.
        let inner = self.inner.lock();
        let (handle, _) = inner
            .handles
            .get(&handle_value)
            .ok_or(ZxError::BAD_HANDLE)?;
        Ok((handle.object.clone(), handle.rights))
    }

    /// Get the kernel object corresponding to this `handle_value`
    pub fn get_object<T: KernelObject>(&self, handle_value: HandleValue) -> ZxResult<Arc<T>> {
        let (object, _) = self.get_dyn_object_and_rights(handle_value)?;
        object.downcast_arc::<T>().map_err(|_| ZxError::WRONG_TYPE)
    }

    /// Get the handle's information corresponding to `handle_value`.
    pub fn get_handle_info(&self, handle_value: HandleValue) -> ZxResult<HandleBasicInfo> {
        let handle = self.get_handle(handle_value)?;
        Ok(handle.get_info())
    }

    /// Add a thread to the process.
    pub(super) fn add_thread(&self, thread: Arc<Thread>) -> ZxResult {
        let mut inner = self.inner.lock();
        if let Status::Exited(_) = inner.status {
            return Err(ZxError::BAD_STATE);
        }
        inner.threads.push(thread);
        Ok(())
    }

    /// Remove a thread from the process.
    ///
    /// If no more threads left, exit the process.
    /// Credit `ns` nanoseconds of CPU time from a thread that is exiting.
    pub(super) fn dead_threads_time_add(&self, ns: u64) {
        self.dead_threads_time.fetch_add(ns, Ordering::Relaxed);
    }

    /// CPU nanoseconds of this process's already-exited threads.
    pub fn dead_threads_time(&self) -> u64 {
        self.dead_threads_time.load(Ordering::Relaxed)
    }

    /// Credit `ns` nanoseconds of kernel-mode CPU time from a thread that is
    /// exiting. See `Thread::sys_time_ns`.
    pub(super) fn dead_threads_sys_time_add(&self, ns: u64) {
        self.dead_threads_sys_time.fetch_add(ns, Ordering::Relaxed);
    }

    /// Kernel-mode CPU nanoseconds of this process's already-exited threads.
    pub fn dead_threads_sys_time(&self) -> u64 {
        self.dead_threads_sys_time.load(Ordering::Relaxed)
    }

    /// The CPU time this process has used, `(user, kernel)` nanoseconds: its
    /// exited threads' and its live threads' so far, read under the one hold
    /// of the lock that [`remove_thread`](Self::remove_thread) moves a
    /// thread's clocks under. What `getrusage(RUSAGE_SELF)`, `times(2)`, the
    /// process CPU clocks and a parent's `wait4` report.
    pub fn cpu_time_ns(&self) -> (u64, u64) {
        let inner = self.inner.lock();
        let (mut user, mut sys) = (self.dead_threads_time(), self.dead_threads_sys_time());
        for t in inner.threads.iter() {
            user += t.get_time();
            sys += t.get_sys_time();
        }
        (user, sys)
    }

    /// The context switches of this process's threads, `(voluntary,
    /// nonvoluntary)`: the exited threads' and the live threads' so far, read
    /// the way [`cpu_time_ns`](Self::cpu_time_ns) reads the clocks. What
    /// `getrusage(RUSAGE_SELF)` and a parent's `wait4` report.
    pub fn context_switches(&self) -> (u64, u64) {
        let inner = self.inner.lock();
        let (mut voluntary, mut involuntary) = self.dead_threads_switches.get();
        for t in inner.threads.iter() {
            let (v, i) = t.context_switches();
            voluntary += v;
            involuntary += i;
        }
        (voluntary, involuntary)
    }

    /// The minor page faults of this process's threads, the exited ones'
    /// and the live ones' so far, read the way
    /// [`context_switches`](Self::context_switches) reads its counts. What
    /// `getrusage(RUSAGE_SELF)`, `/proc/<pid>/stat` and a parent's `wait4`
    /// report.
    pub fn minor_faults(&self) -> u64 {
        let inner = self.inner.lock();
        let gone = self.dead_threads_faults.get();
        gone + inner.threads.iter().map(|t| t.minor_faults()).sum::<u64>()
    }

    /// The most memory this process has had resident, in bytes: what
    /// `getrusage(2)` reports as `ru_maxrss` for the process and for each of
    /// its threads, and its reaper's rusage once it has exited. Linux's
    /// `max(signal->maxrss, mm->hiwater_rss)`: the peak of the address space
    /// it runs in now and of the ones it has left, so the memory a program
    /// used before it `execve`d stays the process's, the way `time(1)` over
    /// a shell that execs its command counts it.
    ///
    /// The address space counts only while this process holds it, and it is
    /// read under the lock the exit lets go of it under. The exit keeps the
    /// space's peak before it lets go, so a read finds the peak in the space
    /// or in what was kept, never in neither. And once this process has
    /// exited, a space that another process still runs in cannot raise its
    /// peak: a `vfork` child that exits without an `execve` leaves its
    /// parent's space behind, and the parent goes on growing it before it
    /// reaps the child. Linux reads only a zombie's `signal->maxrss`, since
    /// the zombie has no `mm` any more.
    pub fn peak_resident_bytes(&self) -> usize {
        let now = {
            let space = self.space.lock();
            match space.hold {
                Some(_) => space.vmar.resident_peak_bytes(),
                None => 0,
            }
        };
        now.max(self.left_spaces_peak.load(Ordering::Acquire))
    }

    /// Keep the peak of `vmar`, the address space this process is leaving.
    fn keep_resident_peak(&self, vmar: &VmAddressRegion) {
        self.left_spaces_peak
            .fetch_max(vmar.resident_peak_bytes(), Ordering::Release);
    }

    pub(super) fn remove_thread(&self, tid: KoID) {
        let mut inner = self.inner.lock();
        // `retain` asks every entry for its id, which is a load through it,
        // and then DROPS the ones it rejects, which is a write to their strong
        // count. The same two hazards as the clone in `Process::exit`, on the
        // other teardown path.
        inner.sweep_corrupt_threads(self.base.id, "Process::remove_thread");
        // The thread's two clocks move to the process under the same hold
        // that takes it off the list, so `cpu_time_ns` sees them in exactly
        // one of the two places: credited outside it, a reader in between
        // counted them twice, and its next reading went backwards.
        let mut leader = None;
        inner.threads.retain(|t| {
            if t.id() != tid {
                return true;
            }
            self.dead_threads_time_add(t.get_time());
            self.dead_threads_sys_time_add(t.get_sys_time());
            self.dead_threads_switches.add(t.context_switches());
            self.dead_threads_faults.add(t.minor_faults());
            if tid == self.base.id {
                leader = Some(SchedSnapshot::of(t));
            }
            false
        });
        if leader.is_some() {
            *self.leader_sched.lock() = leader;
        }
        if inner.threads.is_empty() {
            if !matches!(inner.status, Status::Exited(_)) {
                let hint = self.exit_code_hint.load(Ordering::Acquire);
                inner.status = Status::Exited(if hint == i64::MIN { 0 } else { hint });
                self.exited.store(true, Ordering::Release);
            }
            drop(inner);
            self.terminate();
        }
    }

    /// Record the exit code the process ends with if no thread sets one
    /// itself, for whichever thread empties the list.
    ///
    /// Must be called before the thread leaves the process list. Linux's
    /// answer to a group whose threads all `exit` one by one is the code of
    /// the last thread out (`synchronize_group_exit` records it as the
    /// group's exit code), so the Linux layer hints with every thread's code
    /// and the last one filed is kept.
    pub fn hint_exit_code(&self, retcode: i64) {
        self.exit_code_hint.store(retcode, Ordering::Release);
    }

    /// The code [`Self::hint_exit_code`] last recorded, if any.
    pub fn exit_code_hinted(&self) -> Option<i64> {
        match self.exit_code_hint.load(Ordering::Acquire) {
            i64::MIN => None,
            code => Some(code),
        }
    }

    /// Get information of this process.
    pub fn get_info(&self) -> ProcessInfo {
        let mut info = ProcessInfo {
            debugger_attached: self.debug_exceptionate.has_channel(),
            ..Default::default()
        };
        match self.inner.lock().status {
            Status::Init => {
                info.started = false;
                info.has_exited = false;
            }
            Status::Running => {
                info.started = true;
                info.has_exited = false;
            }
            Status::Exited(ret) => {
                info.return_code = ret;
                info.has_exited = true;
                info.started = true;
            }
        }
        info
    }

    /// Record where the vDSO's code was mapped in this process, if nothing
    /// did yet. See [`VmAddressRegion::set_vdso_code`].
    pub fn set_vdso_code(&self, start: usize, len: usize) {
        self.vmar().set_vdso_code(start, len);
    }

    /// Whether a syscall whose instruction sits at `pc` is one the vDSO
    /// issued. See [`VmAddressRegion::syscall_may_come_from`].
    pub fn syscall_may_come_from(&self, pc: usize) -> bool {
        self.vmar().syscall_may_come_from(pc)
    }

    /// Set the debug address.
    pub fn set_debug_addr(&self, addr: usize) {
        self.inner.lock().debug_addr = addr;
    }

    /// Get the debug address.
    pub fn get_debug_addr(&self) -> usize {
        self.inner.lock().debug_addr
    }

    /// Set the address where the dynamic loader will issue a debug trap on every load of a
    /// shared library to. Setting this property to
    /// zero will disable it.
    pub fn set_dyn_break_on_load(&self, addr: usize) {
        self.inner.lock().dyn_break_on_load = addr;
    }

    /// Get the address where the dynamic loader will issue a debug trap on every load of a
    /// shared library to.
    pub fn get_dyn_break_on_load(&self) -> usize {
        self.inner.lock().dyn_break_on_load
    }

    /// Get an one-shot `Receiver` for receiving cancel message of the given handle.
    pub fn get_cancel_token(&self, handle_value: HandleValue) -> ZxResult<Receiver<()>> {
        self.inner.lock().get_cancel_token(handle_value)
    }

    /// How many threads this process has.
    ///
    /// Cheaper than `thread_ids().len()`, which allocates — and this is read on
    /// the `fork` path to decide whether the parent's address space can have a
    /// live user of it on another CPU.
    pub fn thread_count(&self) -> usize {
        self.inner.lock().threads.len()
    }

    /// Whether thread `id` is still one of this process's threads, asked
    /// without building [`thread_ids`](Self::thread_ids)'s `Vec`: a caller
    /// that spins on the answer (`execve` waiting for a sibling to leave)
    /// would otherwise allocate once per spin.
    pub fn has_thread(&self, id: KoID) -> bool {
        self.inner.lock().threads.iter().any(|t| t.id() == id)
    }

    /// The process's thread when it has exactly one, without
    /// [`threads`](Self::threads)'s `Vec`: what a signal sent to a
    /// single-threaded process (an interval timer's, every period) needs.
    pub fn sole_thread(&self) -> Option<Arc<Thread>> {
        match self.inner.lock().threads.as_slice() {
            [only] => Some(only.clone()),
            _ => None,
        }
    }

    /// Get KoIDs of Threads.
    pub fn thread_ids(&self) -> Vec<KoID> {
        self.inner.lock().threads.iter().map(|t| t.id()).collect()
    }

    /// The Threads themselves, under ONE lock.
    ///
    /// [`thread_ids`](Self::thread_ids) followed by `get_child` per id is the
    /// same answer for a quadratic price: `get_child` scans `threads`
    /// linearly and takes the lock again for each one, so walking a process
    /// with `t` threads costs `t` locks and `t^2/2` comparisons. Anything
    /// that wants every thread -- choosing which one a signal goes to, adding
    /// up the process's CPU time, killing the siblings on `exit_group`, the
    /// `/proc` files -- wants this.
    pub fn threads(&self) -> Vec<Arc<Thread>> {
        self.inner.lock().threads.clone()
    }

    /// `ZX_INFO_TASK_RUNTIME` for this process: the CPU time of its exited
    /// threads and of its live ones, read the way
    /// [`cpu_time_ns`](Self::cpu_time_ns) reads it.
    ///
    /// It used to sum the live threads only. A thread that has exited hands
    /// its clocks to the process and leaves the list, so a process read
    /// after its last thread died reported `cpu_time == 0`: that is what
    /// `ProcessTest.GetInfoRuntimeV1` saw, in 1 boot of 3 here and in CI,
    /// when the killed child's thread had already gone by the time the test
    /// asked.
    pub fn get_runtime_info(&self) -> crate::task::TaskRuntimeInfo {
        let (user, sys) = self.cpu_time_ns();
        crate::task::TaskRuntimeInfo::from_cpu_time(user.saturating_add(sys))
    }

    /// Wait for process exit and get return code.
    pub async fn wait_for_exit(self: &Arc<Self>) -> i64 {
        let object: Arc<dyn KernelObject> = self.clone();
        object.wait_signal(Signal::PROCESS_TERMINATED).await;
        let code = self.exit_code().expect("process not exited!");
        info!(
            "process {:?}({}) exited with code {:?}",
            self.name(),
            self.id(),
            code
        );
        code
    }
}

impl Task for Process {
    fn kill(&self) {
        self.exit(super::TASK_RETCODE_SYSCALL_KILL);
    }

    fn suspend(&self) {
        let inner = self.inner.lock();
        for thread in inner.threads.iter() {
            thread.suspend();
        }
    }

    fn resume(&self) {
        let inner = self.inner.lock();
        for thread in inner.threads.iter() {
            thread.resume();
        }
    }

    fn exceptionate(&self) -> Arc<Exceptionate> {
        self.exceptionate.clone()
    }

    fn debug_exceptionate(&self) -> Arc<Exceptionate> {
        self.debug_exceptionate.clone()
    }
}

/// Handle ids are 30 bits: a value is `(id << 2) | 3` (`handle_table::fresh`).
#[cfg(test)]
const HANDLE_ID_MASK: u32 = handle_table::ID_MASK;

/// The most handles one process's table holds: Zircon's `kMaxHandleCount`
/// (256 Ki). Past it an install answers `NO_RESOURCES`, so a process that
/// duplicates handles in a loop runs out of handles before the kernel runs
/// out of heap.
pub const MAX_HANDLE_COUNT: usize = handle_table::MAX_COUNT;

impl ProcessInner {
    /// Take out of the thread list every entry that cannot be a live object,
    /// and say so, loudly, for each one.
    ///
    /// Three things about the removal. The `Vec` header is judged FIRST, from
    /// its own three numbers: if the list's own pointer is what was smashed,
    /// then walking it to look at the entries reads through that pointer and
    /// letting it go frees `cap` elements at that address -- both before any
    /// entry has been examined. In that case nothing is read and the whole
    /// buffer is leaked.
    ///
    /// A corrupt entry is **leaked on purpose** too: `Arc`'s own `Drop`
    /// decrements the very word a clone increments, so dropping it takes the
    /// same page fault one instruction later, and `Vec::retain` would do
    /// exactly that. And the list is rebuilt rather than filtered in place for
    /// the same reason -- the entries that survive are moved, never dropped.
    ///
    /// The report names the buffer as well as the entry: one bad word among
    /// good ones is a write that landed on this `Vec`, while a header that is
    /// not a header is a `Vec` whose own pointer is stale. Nothing can tell
    /// those apart later, and the numbers are gone the moment the machine is
    /// rebooted.
    fn sweep_corrupt_threads(&mut self, pid: KoID, whence: &str) -> SweepVerdict {
        let ptr = self.threads.as_ptr() as usize;
        let (len, cap) = (self.threads.len(), self.threads.capacity());
        if !vec_header_looks_live(ptr, len, cap, core::mem::align_of::<Arc<Thread>>()) {
            // Nothing above read the buffer and nothing below will: the old
            // `Vec` is forgotten rather than dropped, which leaks it and keeps
            // the allocator away from that address.
            core::mem::forget(core::mem::take(&mut self.threads));
            let report = alloc::format!(
                "[thread-list] pid={} {}: the thread list's own Vec header is not a \
                 header (ptr={:#x} len={} cap={}). No entry was read and the whole \
                 buffer is leaked: walking it would read through that pointer, and \
                 freeing it would hand the allocator that address. The process still \
                 exits, with its threads abandoned.",
                pid,
                whence,
                ptr,
                len,
                cap,
            );
            error!("{}", report);
            kernel_hal::klog_err!("{}\n", report);
            return SweepVerdict::WholeList;
        }
        if self.threads.iter().all(thread_entry_looks_live) {
            return SweepVerdict::Intact;
        }
        let taken = core::mem::take(&mut self.threads);
        let mut kept = Vec::with_capacity(taken.len());
        let mut dropped = 0usize;
        for (i, thread) in taken.into_iter().enumerate() {
            if thread_entry_looks_live(&thread) {
                kept.push(thread);
                continue;
            }
            dropped += 1;
            let word = thread_entry_word(&thread);
            // Never dropped: see the note above.
            core::mem::forget(thread);
            let report = alloc::format!(
                "[thread-list] pid={} {}: entry {}/{} is not a live Arc<Thread> \
                 ({:#x} -- a clone of this entry is a WRITE to that very address, \
                 which is the #PF this check exists to see coming); buffer ptr={:#x} \
                 len={} cap={}. Entry skipped and leaked; the process still exits. \
                 One bad entry among good ones is a write that landed on this \
                 buffer.",
                pid,
                whence,
                i,
                len,
                word,
                ptr,
                len,
                cap,
            );
            error!("{}", report);
            kernel_hal::klog_err!("{}\n", report);
        }
        self.threads = kept;
        SweepVerdict::Entries(dropped)
    }

    /// Whether the process has exited, which is when its table stops taking
    /// handles: see [`Process::add_handle`].
    fn has_exited(&self) -> bool {
        matches!(self.status, Status::Exited(_))
    }

    /// Add a handle to the process, or hand it back when the table holds
    /// [`MAX_HANDLE_COUNT`] already -- for the caller to drop once the lock
    /// is let go (see [`Process::remove_handles`]).
    fn add_handle(&mut self, handle: Handle) -> Result<HandleValue, Handle> {
        // A handle value is a 30-bit id shifted up two, with the low bits
        // set so no value is 0 (`INVALID_HANDLE`). The id used to be a
        // counter that was never masked: after `2^30` handles in a process's
        // life the shift dropped its top bits and the next value was `3`
        // again, and `insert` silently replaced the handle still holding
        // it. Now the id wraps and skips the values still in use, and
        // `handle_table::add` is proved to answer a value no handle has.
        let key = handle_table::add(&mut self.handles, &mut self.max_handle_id, handle)?;
        info!("add handle: {:#x}", key);
        Ok(key)
    }

    /// Whether `thread` is in this process.
    fn contains_thread(&self, thread: &Arc<Thread>) -> bool {
        self.threads.iter().any(|t| Arc::ptr_eq(t, thread))
    }

    fn remove_handle(&mut self, handle_value: HandleValue) -> ZxResult<Handle> {
        // See `HandleMap::take` for what happens to the handle on the way out.
        self.handles.take(handle_value).ok_or(ZxError::BAD_HANDLE)
    }

    fn get_cancel_token(&mut self, handle_value: HandleValue) -> ZxResult<Receiver<()>> {
        let (_, queue) = self
            .handles
            .get_mut(&handle_value)
            .ok_or(ZxError::BAD_HANDLE)?;
        Ok(queue.take())
    }

    #[cfg(test)]
    fn pending_cancel_tokens(&self, handle_value: HandleValue) -> usize {
        self.handles[&handle_value].1.senders.len()
    }

    #[cfg(test)]
    fn cancel_token_sweeps(&self, handle_value: HandleValue) -> usize {
        self.handles[&handle_value].1.sweeps
    }

    fn get_handle(&mut self, handle_value: HandleValue) -> ZxResult<Handle> {
        let (handle, _) = self.handles.get(&handle_value).ok_or(ZxError::BAD_HANDLE)?;
        Ok(handle.clone())
    }
}

/// Information of a process.
#[allow(missing_docs)]
#[repr(C)]
#[derive(Default)]
pub struct ProcessInfo {
    pub return_code: i64,
    pub started: bool,
    pub has_exited: bool,
    pub debugger_attached: bool,
    pub padding1: [u8; 5],
}

mod handle_map;
mod leader_sched;
mod prog_slot;
use self::handle_map::HandleMap;
pub use self::leader_sched::SchedSnapshot;
use handle_table::{Refused, Slots};

#[cfg(test)]
mod shared_space_tests;

#[cfg(test)]
mod peak_rss_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::KernelObject;
    use crate::signal::Event;
    use crate::task::*;
    use alloc::sync::Weak;

    /// The four verdicts, and which of them a `downcast_ref` can see.
    ///
    /// Only the vtable word carries the type identity, so a downcast reports
    /// exactly the two cases that moved it. `DataOnly` is invisible to it --
    /// that is why the data word has to be asked about separately.
    #[test]
    fn a_downcast_can_only_see_the_two_verdicts_that_moved_the_vtable() {
        let born = (0x1000, 0x2000);
        assert_eq!(ext_drift(born, born), ExtDrift::Intact);
        assert_eq!(ext_drift((0, 0x2000), born), ExtDrift::DataOnly);
        assert_eq!(ext_drift((0x1000, 0x9999), born), ExtDrift::VtableOnly);
        assert_eq!(ext_drift((0, 0x9999), born), ExtDrift::Both);

        for seen_by_downcast in [ExtDrift::VtableOnly, ExtDrift::Both] {
            assert!(seen_by_downcast.moved());
        }
        assert!(
            ExtDrift::DataOnly.moved(),
            "the field did move; nothing about the downcast says otherwise"
        );
    }

    /// The question the guard actually asks: would a SUCCESSFUL downcast hand
    /// back a reference to an address nobody built the object at?
    #[test]
    fn the_data_word_is_what_decides_whether_a_reference_may_escape() {
        assert!(!ExtDrift::Intact.data_moved());
        assert!(!ExtDrift::VtableOnly.data_moved());
        assert!(ExtDrift::DataOnly.data_moved());
        assert!(ExtDrift::Both.data_moved());
    }

    /// A data word of zero is the shape seen on hardware: the fault address
    /// was the overwritten pointer plus the offset of the first field touched.
    #[test]
    fn a_zeroed_data_word_reads_as_the_overwrite_it_is() {
        let born = (0xffff_ff00_1234_5000, 0xffff_ff00_00a6_55e8);
        let now = (0, born.1);
        let drift = ext_drift(now, born);
        assert_eq!(drift, ExtDrift::DataOnly);
        assert!(drift.data_moved());
        assert!(
            drift.describe().contains("DATA ONLY"),
            "{}",
            drift.describe()
        );
    }

    /// An object whose `Drop` closes another handle of the same process, which
    /// is what any number of real `Drop`s amount to: code that reaches back
    /// into the table, or into a lock some other path takes with `inner` held.
    struct DropProbe {
        base: KObjectBase,
        proc: Weak<Process>,
        also_close: HandleValue,
    }
    impl_kobject!(DropProbe);

    impl Drop for DropProbe {
        fn drop(&mut self) {
            if let Some(proc) = self.proc.upgrade() {
                let _ = proc.remove_handle(self.also_close);
            }
        }
    }

    /// Exiting closes every handle the process held, and that runs each
    /// object's own `Drop`. It used to do it with `inner` held
    /// (`inner.handles.clear()` before the `drop(inner)`), so an object whose
    /// `Drop` comes back to this process asked for the lock it was already
    /// being run under: a spin lock taken with interrupts off, so a CPU that
    /// never comes back.
    ///
    /// The watchdog is the point: before the fix this test **hung**.
    #[test]
    fn exiting_closes_the_handles_with_the_table_unlocked() {
        use std::sync::mpsc;
        use std::time::Duration;

        let root_job = Job::root();
        let proc = Process::create(&root_job, "proc").expect("failed to create process");
        let victim = proc
            .add_handle(Handle::new(Event::new(), Rights::DEFAULT_EVENT))
            .unwrap();
        let probe = Arc::new(DropProbe {
            base: KObjectBase::default(),
            proc: Arc::downgrade(&proc),
            also_close: victim,
        });
        proc.add_handle(Handle::new(probe, Rights::DEFAULT_EVENT))
            .unwrap();

        let (done, finished) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            proc.exit(0);
            let _ = done.send(proc);
        });
        let proc = finished
            .recv_timeout(Duration::from_secs(300))
            .expect("exiting a process holding a handle whose Drop closes another wedged it");
        worker.join().unwrap();
        // The `Drop` ran, and the whole table is gone either way.
        assert_eq!(proc.remove_handle(victim).err(), Some(ZxError::BAD_HANDLE));
    }

    /// A handle installed after `exit` took the table used to stay there for
    /// good: the table is taken once, and a thread of the process that had
    /// not yet been killed could still put one in. Nothing emptied it again,
    /// and a handle to one of the process's own threads made a cycle --
    /// thread, process, table, thread -- that kept all of them alive. Now the
    /// table refuses it with `BAD_STATE` and closes it, with the lock let go
    /// (the probe's `Drop` comes back to this table, and hung under it).
    #[test]
    fn an_exited_process_takes_no_more_handles() {
        use std::sync::mpsc;
        use std::time::Duration;

        let root_job = Job::root();
        let proc = Process::create(&root_job, "proc").expect("failed to create process");
        let kept = proc
            .add_handle(Handle::new(Event::new(), Rights::DEFAULT_EVENT))
            .unwrap();
        proc.exit(0);

        let one = Event::new();
        let (two, three) = (Event::new(), Event::new());
        let (gone, gone_too) = (Arc::downgrade(&one), Arc::downgrade(&two));
        let probe = Arc::new(DropProbe {
            base: KObjectBase::default(),
            proc: Arc::downgrade(&proc),
            also_close: kept,
        });
        let (done, finished) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let answers = (
                proc.add_handle(Handle::new(one, Rights::DEFAULT_EVENT)),
                proc.add_handles(vec![
                    Handle::new(two, Rights::DEFAULT_EVENT),
                    Handle::new(three, Rights::DEFAULT_EVENT),
                ]),
                proc.add_handle(Handle::new(probe, Rights::DEFAULT_EVENT)),
            );
            let _ = done.send((proc, answers));
        });
        let (proc, (one, both, probe)) = finished
            .recv_timeout(Duration::from_secs(300))
            .expect("closing a refused handle whose Drop comes back to the table wedged");
        worker.join().unwrap();
        assert_eq!(one, Err(ZxError::BAD_STATE));
        assert_eq!(both, Err(ZxError::BAD_STATE));
        assert_eq!(probe, Err(ZxError::BAD_STATE));
        // Closed, not parked somewhere: nothing holds the objects any more.
        assert!(gone.upgrade().is_none());
        assert!(gone_too.upgrade().is_none());
        assert!(proc.inner.lock().handles.is_empty());
    }

    /// A process exiting on one CPU while one of its threads terminates on
    /// another. `Process::exit` held its own `inner` across `thread.kill()`,
    /// which takes the thread's, and `Thread::terminate` holds the thread's
    /// across `remove_thread`, which takes the process's: the same pair of
    /// locks in two orders. They are spin locks taken with interrupts off and
    /// they do not time out, so the two CPUs stay there.
    #[test]
    fn a_process_exiting_while_its_thread_terminates_does_not_wedge() {
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        // One round is enough to lose the race sometimes; the cap is what keeps
        // a loaded machine from spending minutes on it (see the socket tests).
        const ROUNDS: usize = 2_000;
        const CAP: Duration = Duration::from_secs(45);

        let (done, finished) = mpsc::channel();
        let rounds = std::thread::spawn(move || {
            let root_job = Job::root();
            let started = Instant::now();
            for round in 0..ROUNDS {
                if round % 64 == 0 && started.elapsed() > CAP {
                    break;
                }
                let proc = Process::create(&root_job, "proc").expect("failed to create process");
                let thread = Thread::create(&proc, "thread").expect("failed to create thread");
                let exiting = {
                    let proc = proc.clone();
                    std::thread::spawn(move || proc.exit(0))
                };
                thread.terminate_abandoned();
                exiting.join().unwrap();
            }
            let _ = done.send(());
        });
        finished
            .recv_timeout(Duration::from_secs(300))
            .expect("a process exiting and a thread terminating wedged each other");
        rounds.join().unwrap();
    }

    /// `remove_handles` is how `install_handle_pair` and `zx_channel_read` take
    /// back handles whose values the caller never got, so a value left in the
    /// table can never be named again. It used to `collect()` into a
    /// `ZxResult<Vec<_>>`, which stops at the first error: everything after a
    /// value that named nothing stayed installed.
    #[test]
    fn a_value_that_names_nothing_does_not_leave_the_rest_installed() {
        let root_job = Job::root();
        let proc = Process::create(&root_job, "proc").expect("failed to create process");
        let first = proc
            .add_handle(Handle::new(Event::new(), Rights::DEFAULT_EVENT))
            .unwrap();
        let last = proc
            .add_handle(Handle::new(Event::new(), Rights::DEFAULT_EVENT))
            .unwrap();
        let missing = first.max(last).saturating_add(1);

        assert_eq!(
            proc.remove_handles(&[first, missing, last]).err(),
            Some(ZxError::BAD_HANDLE),
        );
        for value in [first, last] {
            assert_eq!(
                proc.remove_handle(value).err(),
                Some(ZxError::BAD_HANDLE),
                "handle {} was still installed after the whole set was taken back",
                value,
            );
        }
    }

    /// And the handles it takes out are dropped with the table unlocked. They
    /// used to be dropped inside the lock -- on the error path, where the
    /// collected ones are thrown away -- so an object whose `Drop` comes back to
    /// this process asked for `inner` from inside the critical section that
    /// already held it. These are spin locks taken with interrupts off and they
    /// do not nest.
    ///
    /// The watchdog is the point: before the fix this test **hung**, and a hang
    /// says nothing.
    #[test]
    fn the_handles_taken_back_are_dropped_with_the_table_unlocked() {
        use std::sync::mpsc;
        use std::time::Duration;

        let root_job = Job::root();
        let proc = Process::create(&root_job, "proc").expect("failed to create process");
        let victim = proc
            .add_handle(Handle::new(Event::new(), Rights::DEFAULT_EVENT))
            .unwrap();
        let probe = Arc::new(DropProbe {
            base: KObjectBase::default(),
            proc: Arc::downgrade(&proc),
            also_close: victim,
        });
        let probe_value = proc
            .add_handle(Handle::new(probe, Rights::DEFAULT_EVENT))
            .unwrap();
        let missing = probe_value.max(victim).saturating_add(1);

        let (done, finished) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            // The error path: the probe's handle is taken out and thrown away.
            let err = proc.remove_handles(&[probe_value, missing]).err();
            let _ = done.send((err, proc));
        });
        let (err, proc) = finished
            .recv_timeout(Duration::from_secs(300))
            .expect("closing a handle whose Drop closes another wedged the process table");
        worker.join().unwrap();
        assert_eq!(err, Some(ZxError::BAD_HANDLE));
        // And the `Drop` really did run and really did reach the table.
        assert_eq!(proc.remove_handle(victim).err(), Some(ZxError::BAD_HANDLE));
    }

    #[test]
    fn create() {
        let root_job = Job::root();
        let proc = Process::create(&root_job, "proc").expect("failed to create process");

        assert_eq!(proc.related_koid(), root_job.id());
        assert!(Arc::ptr_eq(&root_job, &proc.job()));
    }

    /// A table holds at most `MAX_HANDLE_COUNT` handles, whichever way they
    /// arrive: past it every install is `NO_RESOURCES` and the handle that
    /// did not fit is closed, not left anywhere. It had no limit at all, so
    /// `zx_handle_duplicate` in a loop took the kernel heap.
    #[test]
    fn a_handle_table_holds_at_most_max_handle_count() {
        let proc = Process::create(&Job::root(), "proc").unwrap();
        let event = Event::new();
        let first = proc
            .add_handle(Handle::new(event.clone(), Rights::DEFAULT_EVENT))
            .unwrap();
        let rest: Vec<Handle> = (1..MAX_HANDLE_COUNT - 1)
            .map(|_| Handle::new(event.clone(), Rights::DEFAULT_EVENT))
            .collect();
        proc.add_handles(rest).unwrap();
        // One slot left: a pair does not fit, and neither half goes in.
        let pair = alloc::vec![
            Handle::new(event.clone(), Rights::DEFAULT_EVENT),
            Handle::new(event.clone(), Rights::DEFAULT_EVENT),
        ];
        assert_eq!(proc.add_handles(pair).err(), Some(ZxError::NO_RESOURCES));
        assert_eq!(event.handle_count(), MAX_HANDLE_COUNT - 1);
        // The last slot, then nothing more by any way in.
        let last = proc
            .dup_handle_operating_rights(first, Ok)
            .expect("the last slot");
        assert_eq!(
            proc.add_handle(Handle::new(event.clone(), Rights::DEFAULT_EVENT))
                .err(),
            Some(ZxError::NO_RESOURCES)
        );
        assert_eq!(
            proc.dup_handle_operating_rights(first, Ok).err(),
            Some(ZxError::NO_RESOURCES)
        );
        assert_eq!(
            event.handle_count(),
            MAX_HANDLE_COUNT,
            "the refused handles were closed"
        );
        // A replace needs no room: it frees the slot it fills.
        proc.replace_handle_operating_rights(last, Ok).unwrap();
        // And a close makes room again.
        proc.remove_handle(first).unwrap();
        proc.add_handle(Handle::new(event.clone(), Rights::DEFAULT_EVENT))
            .unwrap();
    }

    /// After `2^30` handles the value counter wrapped through the shift and
    /// the next handle took value `3` from whatever still held it. The
    /// counter now wraps and skips the values in use.
    #[test]
    fn a_handle_value_never_lands_on_one_still_in_use() {
        let proc = Process::create(&Job::root(), "proc").unwrap();
        let first = Event::new();
        let first_value = proc
            .add_handle(Handle::new(first.clone(), Rights::DEFAULT_EVENT))
            .unwrap();
        assert_eq!(first_value, 3);
        proc.inner.lock().max_handle_id = HANDLE_ID_MASK;
        let last_value = proc
            .add_handle(Handle::new(Event::new(), Rights::DEFAULT_EVENT))
            .unwrap();
        assert_eq!(last_value, u32::MAX, "the last id before the wrap");
        assert_eq!(
            proc.inner.lock().max_handle_id,
            0,
            "the id counter stays within its 30 bits"
        );
        let wrapped = Event::new();
        let wrapped_value = proc
            .add_handle(Handle::new(wrapped.clone(), Rights::DEFAULT_EVENT))
            .unwrap();
        assert_eq!(wrapped_value, 7, "value 3 is taken, so the wrap skips it");
        assert!(Arc::ptr_eq(
            &proc.get_object::<Event>(first_value).unwrap(),
            &first
        ));
        assert!(Arc::ptr_eq(
            &proc.get_object::<Event>(wrapped_value).unwrap(),
            &wrapped
        ));
        proc.remove_handle(first_value).unwrap();
        assert_eq!(
            proc.add_handle(Handle::new(Event::new(), Rights::DEFAULT_EVENT))
                .unwrap(),
            11,
            "a freed value is not reused until the counter comes round again"
        );
    }

    #[test]
    fn handle() {
        let root_job = Job::root();
        let proc = Process::create(&root_job, "proc").expect("failed to create process");
        let handle = Handle::new(proc.clone(), Rights::DEFAULT_PROCESS);

        let handle_value = proc.add_handle(handle).unwrap();
        let _info = proc.get_handle_info(handle_value).unwrap();

        // getting object should success
        let object: Arc<Process> = proc
            .get_object_with_rights(handle_value, Rights::DEFAULT_PROCESS)
            .expect("failed to get object");
        assert!(Arc::ptr_eq(&object, &proc));

        let (object, rights) = proc
            .get_object_and_rights::<Process>(handle_value)
            .expect("failed to get object");
        assert!(Arc::ptr_eq(&object, &proc));
        assert_eq!(rights, Rights::DEFAULT_PROCESS);

        // getting object with an extra rights should fail.
        assert_eq!(
            proc.get_object_with_rights::<Process>(handle_value, Rights::MANAGE_JOB)
                .err(),
            Some(ZxError::ACCESS_DENIED)
        );

        // getting object with invalid type should fail.
        assert_eq!(
            proc.get_object_with_rights::<Job>(handle_value, Rights::DEFAULT_PROCESS)
                .err(),
            Some(ZxError::WRONG_TYPE)
        );

        proc.remove_handle(handle_value).unwrap();

        // getting object with invalid handle should fail.
        assert_eq!(
            proc.get_object_with_rights::<Process>(handle_value, Rights::DEFAULT_PROCESS)
                .err(),
            Some(ZxError::BAD_HANDLE)
        );

        let handle1 = Handle::new(proc.clone(), Rights::DEFAULT_PROCESS);
        let handle2 = Handle::new(proc.clone(), Rights::DEFAULT_PROCESS);

        let handle_values = proc.add_handles(vec![handle1, handle2]).unwrap();
        let object1: Arc<Process> = proc
            .get_object_with_rights(handle_values[0], Rights::DEFAULT_PROCESS)
            .expect("failed to get object");
        assert!(Arc::ptr_eq(&object1, &proc));

        proc.remove_handles(&handle_values).unwrap();
        assert_eq!(
            proc.get_object_with_rights::<Process>(handle_values[0], Rights::DEFAULT_PROCESS)
                .err(),
            Some(ZxError::BAD_HANDLE)
        );
    }

    /// A handle taken out of the table and put back into it is a RE-HOME, and
    /// that is what ends a `zx_channel_call` parked on the value it used to
    /// have. The three cases, in one test, because what matters is that they
    /// are told apart:
    ///
    ///   * a freshly created handle being installed is **not** a re-home,
    ///   * taking one out does not fire the token (it may be on its way into
    ///     a channel message, and
    ///     `ChannelInternalTest.TransferChannelWithPendingCall` asks for the
    ///     call to still be parked right there),
    ///   * putting it back somewhere does.
    #[test]
    fn a_handle_put_back_into_a_table_ends_a_call_parked_on_its_old_value() {
        let root_job = Job::root();
        let proc = Process::create(&root_job, "proc").expect("failed to create process");
        let channel = crate::ipc::Channel::create().0;

        let value = proc
            .add_handle(Handle::new(channel.clone(), Rights::DEFAULT_CHANNEL))
            .unwrap();
        let mut token = channel.on_handle_lost().unwrap();
        assert_eq!(
            token.try_recv(),
            Ok(None),
            "installing a fresh handle is not a re-home"
        );

        let handle = proc.remove_handle(value).unwrap();
        assert_eq!(channel.handle_count(), 1, "the handle is still live");
        assert_eq!(
            token.try_recv(),
            Ok(None),
            "a handle on its way into a message has not been lost yet"
        );

        let delivered = proc.add_handle(handle).unwrap();
        assert_ne!(delivered, value, "a different handle value");
        assert_eq!(token.try_recv(), Ok(Some(())), "that is the re-home");

        // And the close still counts, for a handle that was never moved.
        let other = crate::ipc::Channel::create().0;
        let value = proc
            .add_handle(Handle::new(other.clone(), Rights::DEFAULT_CHANNEL))
            .unwrap();
        let mut token = other.on_handle_lost().unwrap();
        proc.remove_handle(value).unwrap();
        assert_eq!(token.try_recv(), Ok(Some(())));
        assert_eq!(other.handle_count(), 0);
        let _ = delivered;
    }

    #[test]
    fn handle_duplicate() {
        let root_job = Job::root();
        let proc = Process::create(&root_job, "proc").expect("failed to create process");

        // duplicate non-exist handle should fail.
        assert_eq!(
            proc.dup_handle_operating_rights(0, |_| Ok(Rights::empty())),
            Err(ZxError::BAD_HANDLE)
        );

        // duplicate handle with the same rights.
        let rights = Rights::DUPLICATE;
        let handle_value = proc.add_handle(Handle::new(proc.clone(), rights)).unwrap();
        let new_handle_value = proc
            .dup_handle_operating_rights(handle_value, |old_rights| Ok(old_rights))
            .unwrap();
        assert_eq!(proc.get_handle(new_handle_value).unwrap().rights, rights);

        // duplicate handle with subset rights.
        let new_handle_value = proc
            .dup_handle_operating_rights(handle_value, |_| Ok(Rights::empty()))
            .unwrap();
        assert_eq!(
            proc.get_handle(new_handle_value).unwrap().rights,
            Rights::empty()
        );

        // duplicate handle which does not have `Rights::DUPLICATE` should fail.
        let handle_value = proc
            .add_handle(Handle::new(proc.clone(), Rights::empty()))
            .unwrap();
        assert_eq!(
            proc.dup_handle_operating_rights(handle_value, |handle_rights| {
                if !handle_rights.contains(Rights::DUPLICATE) {
                    return Err(ZxError::ACCESS_DENIED);
                }
                Ok(handle_rights)
            }),
            Err(ZxError::ACCESS_DENIED)
        );
    }

    #[test]
    fn get_child() {
        let root_job = Job::root();
        let proc = Process::create(&root_job, "proc").expect("failed to create process");
        let thread = Thread::create(&proc, "thread").expect("failed to create thread");

        assert_eq!(proc.get_child(thread.id()).unwrap().id(), thread.id());
        assert_eq!(proc.get_child(proc.id()).err(), Some(ZxError::NOT_FOUND));

        let thread1 = Thread::create(&proc, "thread1").expect("failed to create thread");
        assert_eq!(proc.thread_ids(), vec![thread.id(), thread1.id()]);
        assert!(proc.has_thread(thread.id()) && proc.has_thread(thread1.id()));
        assert!(
            !proc.has_thread(proc.id()),
            "a process is not its own thread"
        );
    }

    #[test]
    fn properties() {
        let root_job = Job::root();
        let proc = Process::create(&root_job, "proc").expect("failed to create process");

        proc.set_debug_addr(123);
        assert_eq!(proc.get_debug_addr(), 123);

        proc.set_dyn_break_on_load(2);
        assert_eq!(proc.get_dyn_break_on_load(), 2);
    }

    #[test]
    fn exit() {
        let root_job = Job::root();
        let proc = Process::create(&root_job, "proc").expect("failed to create process");
        let thread = Thread::create(&proc, "thread").expect("failed to create thread");

        let info = proc.get_info();
        assert!(!info.has_exited && !info.started && info.return_code == 0);

        proc.exit(666);
        let info = proc.get_info();
        assert!(info.has_exited && info.started && info.return_code == 666);
        // Never started, so there is no body to die through: the kill is
        // its death.
        assert_eq!(thread.state(), ThreadState::Dead);

        assert_eq!(
            Thread::create(&proc, "thread1").err(),
            Some(ZxError::BAD_STATE)
        );
    }

    #[test]
    fn contains_thread() {
        let root_job = Job::root();
        let proc = Process::create(&root_job, "proc").expect("failed to create process");
        let thread = Thread::create(&proc, "thread").expect("failed to create thread");

        let proc1 = Process::create(&root_job, "proc1").expect("failed to create process");
        let thread1 = Thread::create(&proc1, "thread1").expect("failed to create thread");

        let inner = proc.inner.lock();
        assert!(inner.contains_thread(&thread) && !inner.contains_thread(&thread1));
    }

    /// A job may set any of the five actions through `zx_job_set_policy`.
    /// Three of them fell into an `unimplemented!()`, so reaching the
    /// condition afterwards panicked the kernel from an ordinary syscall.
    #[test]
    fn every_policy_action_has_an_answer() {
        let expected = [
            (PolicyAction::Allow, None),
            (PolicyAction::Deny, Some(ZxError::ACCESS_DENIED)),
            (PolicyAction::AllowException, None),
            (PolicyAction::DenyException, Some(ZxError::ACCESS_DENIED)),
            (PolicyAction::Kill, Some(ZxError::ACCESS_DENIED)),
        ];
        for (action, answer) in expected {
            let job = Job::root();
            job.set_policy_basic(
                SetPolicyOptions::Relative,
                &[BasicPolicy {
                    condition: PolicyCondition::NewChannel as u32,
                    action: action as u32,
                }],
            )
            .expect("failed to set policy");
            let proc = Process::create(&job, "proc").expect("failed to create process");
            assert_eq!(
                proc.check_policy(PolicyCondition::NewChannel).err(),
                answer,
                "{:?}",
                action
            );
        }
    }

    #[test]
    fn check_policy() {
        let root_job = Job::root();
        let policy1 = BasicPolicy {
            condition: PolicyCondition::BadHandle as u32,
            action: PolicyAction::Allow as u32,
        };
        let policy2 = BasicPolicy {
            condition: PolicyCondition::NewChannel as u32,
            action: PolicyAction::Deny as u32,
        };

        assert!(root_job
            .set_policy_basic(SetPolicyOptions::Absolute, &[policy1, policy2])
            .is_ok());
        let proc = Process::create(&root_job, "proc").expect("failed to create process");

        assert!(proc.check_policy(PolicyCondition::BadHandle).is_ok());
        assert!(proc.check_policy(PolicyCondition::NewProcess).is_ok());
        assert_eq!(
            proc.check_policy(PolicyCondition::NewChannel).err(),
            Some(ZxError::ACCESS_DENIED)
        );

        let _job = root_job.create_child().unwrap();
        assert_eq!(
            root_job
                .set_policy_basic(SetPolicyOptions::Absolute, &[policy1, policy2])
                .err(),
            Some(ZxError::BAD_STATE)
        );
    }

    /// A handle opens an object only when it carries **every** right the caller
    /// asked for. Settling for one of them is the whole handle-rights model
    /// gone: a read-only handle would answer a request for write.
    #[test]
    fn a_handle_one_right_short_opens_nothing() {
        let root_job = Job::root();
        let proc = Process::create(&root_job, "proc").expect("failed to create process");
        let handle = proc
            .add_handle(Handle::new(Event::new(), Rights::READ | Rights::INSPECT))
            .unwrap();

        assert!(proc
            .get_dyn_object_with_rights(handle, Rights::READ | Rights::INSPECT)
            .is_ok());
        assert_eq!(
            proc.get_dyn_object_with_rights(handle, Rights::READ | Rights::WRITE)
                .err(),
            Some(ZxError::ACCESS_DENIED),
            "tener uno de los dos derechos no es tener los dos"
        );
        assert_eq!(
            proc.get_object_with_rights::<Event>(handle, Rights::READ | Rights::WRITE)
                .err(),
            Some(ZxError::ACCESS_DENIED)
        );
    }

    /// `zx_handle_duplicate` is how a process hands a capability on with LESS
    /// of it, and the reduction is the only thing keeping the copy from being
    /// as good as the original. A duplicate that kept the rights it came from
    /// would hand a child the parent's full authority.
    #[test]
    fn a_duplicate_carries_the_rights_it_was_given_and_not_the_ones_it_came_from() {
        let root_job = Job::root();
        let proc = Process::create(&root_job, "proc").expect("failed to create process");
        let original = proc
            .add_handle(Handle::new(Event::new(), Rights::DEFAULT_EVENT))
            .unwrap();

        let reduced = proc
            .dup_handle_operating_rights(original, |_| Ok(Rights::TRANSFER | Rights::INSPECT))
            .unwrap();
        assert_ne!(reduced, original, "es otro valor de handle");

        assert!(proc
            .get_dyn_object_with_rights(reduced, Rights::TRANSFER | Rights::INSPECT)
            .is_ok());
        assert_eq!(
            proc.get_dyn_object_with_rights(reduced, Rights::SIGNAL)
                .err(),
            Some(ZxError::ACCESS_DENIED),
            "el derecho que no se le dio, no lo tiene"
        );
        // And the original keeps everything it had.
        assert!(proc
            .get_dyn_object_with_rights(original, Rights::DEFAULT_EVENT)
            .is_ok());

        // An operation that refuses installs nothing at all.
        assert_eq!(
            proc.dup_handle_operating_rights(original, |_| Err(ZxError::INVALID_ARGS))
                .err(),
            Some(ZxError::INVALID_ARGS)
        );
    }

    /// The three errors a handle lookup can give are three different answers,
    /// and userspace acts on the difference: `BAD_HANDLE` says the value names
    /// nothing, `WRONG_TYPE` says it names something else, `ACCESS_DENIED`
    /// says it names the right thing without the right to use it. Collapsing
    /// `WRONG_TYPE` into `BAD_HANDLE` tells a program its own live handle is
    /// closed.
    #[test]
    fn naming_the_wrong_kind_of_object_is_not_naming_nothing() {
        let root_job = Job::root();
        let proc = Process::create(&root_job, "proc").expect("failed to create process");
        let event = proc
            .add_handle(Handle::new(Event::new(), Rights::DEFAULT_EVENT))
            .unwrap();

        assert_eq!(
            proc.get_object::<Process>(event).err(),
            Some(ZxError::WRONG_TYPE)
        );
        assert_eq!(
            proc.get_object::<Event>(0xdead_beef).err(),
            Some(ZxError::BAD_HANDLE)
        );

        // And the type is settled BEFORE the rights, so a handle that is both
        // the wrong kind and short of rights says which of the two it is.
        assert_eq!(
            proc.get_object_with_rights::<Process>(event, Rights::MANAGE_PROCESS)
                .err(),
            Some(ZxError::WRONG_TYPE),
            "el tipo primero: ACCESS_DENIED mandaria a pedir derechos que no \
             le valdrian de nada"
        );

        // `remove_object` answers the same way, and a refusal must not eat the
        // handle on the way out.
        assert_eq!(
            proc.remove_object::<Process>(event).err(),
            Some(ZxError::WRONG_TYPE)
        );
        assert!(
            proc.get_object::<Event>(event).is_ok(),
            "y la negativa no se lleva por delante el handle que rechazo"
        );
    }

    /// The values come back in the order the handles went in: the caller reads
    /// them positionally -- `zx_channel_read` hands userspace an array of
    /// handle values that lines up with the message it just read -- so a
    /// reversed answer gives every handle to the wrong slot.
    #[test]
    fn the_values_come_back_in_the_order_the_handles_went_in() {
        let root_job = Job::root();
        let proc = Process::create(&root_job, "proc").expect("failed to create process");

        let objects: Vec<Arc<Event>> = (0..3).map(|_| Event::new()).collect();
        let values = proc
            .add_handles(
                objects
                    .iter()
                    .map(|o| Handle::new(o.clone(), Rights::DEFAULT_EVENT))
                    .collect(),
            )
            .unwrap();

        assert_eq!(values.len(), 3);
        for (value, object) in values.iter().zip(objects.iter()) {
            let got = proc.get_object::<Event>(*value).unwrap();
            assert_eq!(
                got.id(),
                object.id(),
                "el handle {} no es el objeto que se instalo en su sitio",
                value
            );
        }
    }

    /// The check has to say yes to the only thing the list ever legitimately
    /// holds, or `Process::exit` would start throwing live threads away --
    /// a far worse bug than the one it is here to survive.
    #[test]
    fn a_thread_the_list_really_holds_passes_the_check() {
        let root_job = Job::root();
        let proc = Process::create(&root_job, "proc").expect("failed to create process");
        let thread = Thread::create(&proc, "thread").expect("failed to create thread");
        assert!(
            thread_entry_looks_live(&thread),
            "un Arc<Thread> vivo tiene que pasar: payload={:#x}, align={}",
            Arc::as_ptr(&thread) as usize,
            core::mem::align_of::<Thread>(),
        );
        // A process and its threads hold each other, so a test that just lets
        // them go leaks one hosted address-space window -- and the pool is a
        // process-wide 127 for the whole binary, which this suite already
        // sits right at the edge of.
        release(&proc, &[&thread]);
    }

    /// And no to the word that actually killed the machine.
    #[test]
    fn the_word_that_killed_the_machine_does_not_pass() {
        // SAFETY: never dereferenced and never dropped -- `forget` below. This
        // is the value the stop screen of 2026-10-12 reported as `vaddr=0x71`.
        let bogus: Arc<Thread> = unsafe { core::mem::transmute(0x71usize) };
        let passes = thread_entry_looks_live(&bogus);
        core::mem::forget(bogus);
        assert!(
            !passes,
            "0x71 no es un objeto: ni esta alineado ni es una direccion"
        );

        // And the other half of the check on its own: an address big enough to
        // be a real one, off by a byte. A single stray byte written over the
        // low end of a live pointer leaves exactly this.
        //
        // SAFETY: as above -- never dereferenced, never dropped.
        let skewed: Arc<Thread> = unsafe { core::mem::transmute(0xffff_8000_1234_5679usize) };
        let passes = thread_entry_looks_live(&skewed);
        core::mem::forget(skewed);
        assert!(
            !passes,
            "un puntero desalineado para Thread (align={}) no puede pasar",
            core::mem::align_of::<Thread>(),
        );

        // And the first half on its own: a small word that happens to be
        // aligned -- a count, a length, a flag word -- is still not an object.
        //
        // SAFETY: as above -- never dereferenced, never dropped.
        let small: Arc<Thread> = unsafe { core::mem::transmute(0x40usize) };
        let passes = thread_entry_looks_live(&small);
        core::mem::forget(small);
        assert!(
            !passes,
            "0x40 esta alineado y aun asi no es una direccion de objeto"
        );
    }

    /// The address the report prints must be the one on the screen, or the
    /// next capture cannot be matched against this one.
    #[test]
    fn the_report_names_the_same_address_the_page_fault_did() {
        // SAFETY: never dereferenced, never dropped -- `forget` below.
        let bogus: Arc<Thread> = unsafe { core::mem::transmute(0x71usize) };
        let word = thread_entry_word(&bogus);
        core::mem::forget(bogus);
        assert_eq!(
            word, 0x71,
            "el informe imprime {:#x} donde la pantalla dijo 0x71",
            word,
        );
    }

    /// And it has to be the same word for a live entry too: the strong count
    /// sits at the front of the allocation, so what a clone writes to is the
    /// address stored in the slot, not the payload.
    #[test]
    fn the_word_of_a_live_entry_is_its_allocation() {
        let root_job = Job::root();
        let proc = Process::create(&root_job, "proc").expect("failed to create process");
        let thread = Thread::create(&proc, "thread").expect("failed to create thread");

        let word = thread_entry_word(&thread);
        let payload = Arc::as_ptr(&thread) as usize;
        assert!(
            word <= payload && payload - word < 4096,
            "la palabra guardada ({:#x}) es la asignacion, justo antes del payload ({:#x})",
            word,
            payload,
        );
        assert!(word.is_multiple_of(arc_alloc_align::<Thread>()));
        release(&proc, &[&thread]);
    }

    /// A `Vec` whose own header is nonsense must never be walked and never be
    /// freed: reading it goes through that pointer, and dropping it hands the
    /// allocator `cap` elements at that address. If the sweep gets this wrong
    /// the test faults instead of failing, which is itself the answer.
    #[test]
    fn a_vec_header_that_is_not_a_header_is_abandoned_whole() {
        let mut inner = ProcessInner::default();
        // SAFETY: never read, never freed -- the sweep must `forget` it. The
        // numbers are a smashed header: a buffer at 0x71 holding three
        // elements.
        inner.threads = unsafe { Vec::from_raw_parts(0x71 as *mut Arc<Thread>, 3, 3) };

        let verdict = inner.sweep_corrupt_threads(7, "test");

        assert_eq!(verdict, SweepVerdict::WholeList);
        assert!(inner.threads.is_empty(), "la lista queda vacia, no rota");
    }

    /// The three numbers on their own, since the test above cannot tell a
    /// check that reads them from one that answers `false` to everything.
    #[test]
    fn a_vec_header_is_judged_by_its_three_numbers() {
        // What an empty `Vec` really looks like: no buffer, a dangling
        // aligned pointer well under the first page.
        assert!(vec_header_looks_live(8, 0, 0, 8));
        assert!(!vec_header_looks_live(8, 1, 0, 8), "len sin cap");
        // An ordinary live one.
        assert!(vec_header_looks_live(0xffff_8000_0040_0000, 2, 4, 8));
        assert!(
            !vec_header_looks_live(0xffff_8000_0040_0000, 5, 4, 8),
            "len por encima de cap"
        );
        assert!(
            !vec_header_looks_live(0xffff_8000_0040_0001, 1, 4, 8),
            "puntero desalineado"
        );
        assert!(!vec_header_looks_live(0x71, 3, 3, 8), "puntero imposible");
        // A full one, which is every thread list at 4, 8, 16... threads: a
        // `Vec` that grew by pushes doubles its capacity only when it is full.
        assert!(
            vec_header_looks_live(0xffff_8000_0040_0000, 4, 4, 8),
            "un Vec lleno es un Vec vivo"
        );
        assert!(
            !vec_header_looks_live(0xffff_8000_0040_0000, 1, usize::MAX, 8),
            "una capacidad que nunca fue una capacidad"
        );
    }

    /// The sweep keeps every live entry, drops the smashed one, and -- the
    /// part that matters -- gets there without dereferencing it. A `retain`
    /// would have dropped it, and `Arc::drop` writes to the same word a clone
    /// does.
    #[test]
    fn the_sweep_keeps_the_live_threads_and_leaks_the_smashed_one() {
        let root_job = Job::root();
        let proc = Process::create(&root_job, "proc").expect("failed to create process");
        let first = Thread::create(&proc, "first").expect("failed to create thread");
        let second = Thread::create(&proc, "second").expect("failed to create thread");

        let mut inner = ProcessInner::default();
        inner.threads.push(first.clone());
        // SAFETY: the sweep must `forget` this, never drop or deref it. If it
        // does either, this test faults instead of failing -- which is itself
        // the answer.
        inner
            .threads
            .push(unsafe { core::mem::transmute::<usize, Arc<Thread>>(0x71usize) });
        inner.threads.push(second.clone());

        let verdict = inner.sweep_corrupt_threads(proc.id(), "test");

        assert_eq!(
            verdict,
            SweepVerdict::Entries(1),
            "solo el de en medio estaba roto"
        );
        assert_eq!(
            inner.threads.iter().map(|t| t.id()).collect::<Vec<_>>(),
            alloc::vec![first.id(), second.id()],
            "los vivos siguen ahi y en su orden",
        );
        drop(inner);
        release(&proc, &[&first, &second]);
    }

    /// An untouched list costs nothing and is left exactly as it was: the
    /// sweep runs on every exit, so a rebuild of the `Vec` on the ordinary
    /// path would be a tax on every process that ever dies.
    #[test]
    fn an_intact_list_is_not_rebuilt() {
        let root_job = Job::root();
        let proc = Process::create(&root_job, "proc").expect("failed to create process");
        let thread = Thread::create(&proc, "thread").expect("failed to create thread");

        let mut inner = ProcessInner::default();
        inner.threads.push(thread.clone());
        let before = inner.threads.as_ptr();

        assert_eq!(
            inner.sweep_corrupt_threads(proc.id(), "test"),
            SweepVerdict::Intact
        );
        assert_eq!(
            inner.threads.as_ptr(),
            before,
            "la lista sana no se reconstruye"
        );
        drop(inner);
        release(&proc, &[&thread]);
    }

    /// Break the `Process` <-> `Thread` cycle so the process is actually
    /// dropped and its hosted address-space window goes back to the pool.
    fn release(proc: &Arc<Process>, threads: &[&Arc<Thread>]) {
        for t in threads {
            proc.remove_thread(t.id());
        }
    }
}

/// The machinery that reports a corrupted `ext`, and the parts of the process
/// the handle-table and lifecycle tests above do not reach.
///
/// The `ext` diagnostics came out of a live corruption on real hardware, and
/// the report they produce is the only evidence that reaches us from the
/// machine it happens on. Nothing tested that the report says the right thing:
/// of the nine deliberate mutations aimed at this code, all nine survived.
#[cfg(test)]
mod ext_and_lifecycle_tests;

#[cfg(test)]
mod process_info_layout_tests;

#[cfg(test)]
mod init_pid_tests;

/// Asking a process for its threads, which eight walks in the two Linux
/// crates do on paths a program hits constantly.
///
/// Those eight -- choosing which thread a signal goes to, marking a signal
/// pending on all of them, waking the sleepers, clearing a siginfo on
/// `sigaction`, adding up the process's CPU time for `times(2)`, killing the
/// siblings on `execve`, and two `/proc` files -- all asked for the thread
/// IDS and then looked each one up, which is a linear scan of the very list
/// the ids came from plus a lock per thread. [`Process::threads`] is that
/// answer under one lock; what these tests pin is that it IS the same answer.
///
/// The order is part of it, and not decoration: the signal path walks the
/// threads in order and delivers to the first one that has the signal
/// unblocked, so a different order is a different thread taking the signal.
#[cfg(test)]
mod threads_walk_tests {
    use super::*;
    use crate::object::KernelObject;

    fn a_process_with(n: usize) -> (Arc<Process>, Vec<Arc<Thread>>) {
        let proc = Process::create(&Job::root(), "walk").unwrap();
        let threads = (0..n)
            .map(|_| Thread::create(&proc, "walk").unwrap())
            .collect();
        (proc, threads)
    }

    /// Break the `Process` <-> `Thread` reference cycle so the process (and
    /// with it its root VMAR) is actually freed when the test ends.
    ///
    /// Without this the process outlives the test and keeps its hosted
    /// address-space window, and this binary has exactly as many windows as
    /// it has room for: one test that leaks one process makes an unrelated
    /// `vmar` test fail with "out of hosted address-space windows". So every
    /// test here ends by letting go, and a test that takes a process apart on
    /// purpose says so by calling this itself.
    fn release(proc: &Arc<Process>) {
        for t in proc.threads() {
            proc.remove_thread(t.id());
        }
    }

    /// The same list, in the same order, as the id-then-lookup walk.
    #[test]
    fn it_is_the_same_threads_in_the_same_order_as_looking_each_id_up() {
        let (proc, _keep) = a_process_with(8);
        let by_id: Vec<KoID> = proc
            .thread_ids()
            .into_iter()
            .filter_map(|id| proc.get_child(id).ok())
            .map(|obj| obj.id())
            .collect();
        let direct: Vec<KoID> = proc.threads().iter().map(|t| t.id()).collect();
        release(&proc);
        assert_eq!(direct, by_id);
        assert_eq!(direct.len(), 8);
    }

    /// And that order is the order they were created in.
    #[test]
    fn the_order_is_the_order_they_were_made_in() {
        let (proc, made) = a_process_with(4);
        let want: Vec<KoID> = made.iter().map(|t| t.id()).collect();
        let got: Vec<KoID> = proc.threads().iter().map(|t| t.id()).collect();
        release(&proc);
        assert_eq!(got, want);
    }

    #[test]
    fn a_process_with_no_threads_has_an_empty_list() {
        let proc = Process::create(&Job::root(), "walk").unwrap();
        assert!(proc.threads().is_empty());
    }

    /// A thread taken out of the process is out of both answers.
    #[test]
    fn a_removed_thread_is_in_neither_answer() {
        let (proc, made) = a_process_with(3);
        let gone = made[1].id();
        proc.remove_thread(gone);
        let left: Vec<KoID> = proc.threads().iter().map(|t| t.id()).collect();
        let by_id = proc.thread_ids();
        release(&proc);
        assert_eq!(left, vec![made[0].id(), made[2].id()]);
        assert_eq!(by_id, left);
    }

    /// The one way the two answers are NOT the same, and it is the point:
    /// this one hands out strong references, so every thread it listed is
    /// still there to be used. The id-then-lookup walk could be overtaken
    /// between the two steps -- a thread that died in the gap was silently
    /// dropped from the walk, and one born in it was never in the ids -- so
    /// what it returned was not a snapshot of anything.
    #[test]
    fn the_threads_it_lists_stay_usable_even_once_the_process_has_let_go() {
        let (proc, made) = a_process_with(2);
        let listed = proc.threads();
        for t in &made {
            proc.remove_thread(t.id());
        }
        assert!(proc.thread_ids().is_empty(), "the process has let go");
        assert!(
            proc.get_child(made[0].id()).is_err(),
            "and the lookup can no longer find them"
        );
        assert_eq!(
            listed.iter().map(|t| t.id()).collect::<Vec<_>>(),
            made.iter().map(|t| t.id()).collect::<Vec<_>>(),
            "the list taken before is still whole and still usable"
        );
    }

    /// The three numbers of a `Vec` header, at each of their limits. Every
    /// one of them is a bound a smash has to cross, and a bound that answers
    /// one value too soon throws away a list that was never smashed: the
    /// whole thread list of a process, at the moment it is exiting, on the
    /// word of a check that was meant to be free.
    #[test]
    fn a_vec_header_is_plausible_right_up_to_each_of_its_limits() {
        let align = arc_alloc_align::<Thread>();
        let addr = MIN_OBJECT_ADDR.next_multiple_of(align);
        // A capacity of exactly the largest plausible one is still plausible;
        // one more is not.
        assert!(
            vec_header_looks_live(addr, 0, MAX_PLAUSIBLE_THREADS, align),
            "a capacity of exactly the largest plausible one"
        );
        assert!(
            !vec_header_looks_live(addr, 0, MAX_PLAUSIBLE_THREADS + 1, align),
            "a capacity past the largest plausible one"
        );
        // A buffer at exactly the lowest address an object can have is still
        // an object; a page below it is not.
        assert!(
            vec_header_looks_live(MIN_OBJECT_ADDR, 1, 1, 1),
            "a buffer at exactly the lowest object address"
        );
        assert!(
            !vec_header_looks_live(MIN_OBJECT_ADDR - 1, 1, 1, 1),
            "a buffer below the lowest object address"
        );
        // And the other three answers, so the boundaries above are not the
        // only thing holding the check up: as many entries as the capacity is
        // fine, one more is not, and an empty header owns no buffer at all.
        assert!(vec_header_looks_live(addr, 4, 4, align));
        assert!(!vec_header_looks_live(addr, 5, 4, align));
        assert!(vec_header_looks_live(0x71, 0, 0, align), "an empty header");
        assert!(!vec_header_looks_live(0x71, 1, 0, align));
        assert!(
            !vec_header_looks_live(addr + 1, 1, 1, align),
            "a buffer that is not aligned for what it holds"
        );
    }

    /// A process's CPU time is user plus system, and the two halves together
    /// can reach the end of the clock: a machine that has been up for
    /// hundreds of years, or one whose clock started at a number a dead
    /// battery chose. A sum that wraps there reports a process that has
    /// barely run, and `ZX_INFO_TASK_RUNTIME` is what a scheduler and
    /// `getrusage` read.
    #[test]
    fn the_cpu_time_of_a_process_saturates_instead_of_wrapping() {
        let (proc, threads) = a_process_with(1);
        let half = 1u64 << 63;
        threads[0].time_add(u128::from(half));
        threads[0].sys_time_add(half);
        assert_eq!(
            proc.get_runtime_info().cpu_time,
            u64::MAX,
            "user and system time together ran past the end of the clock"
        );
        release(&proc);
    }
}

#[cfg(test)]
mod start_thread_tests {
    use super::*;

    fn thread_fn(
        thread: super::super::CurrentThread,
    ) -> core::pin::Pin<Box<dyn core::future::Future<Output = ()> + Send + 'static>> {
        // Never finishes, and keeps the `CurrentThread`: dropping it is the
        // thread's exit, and the process's with its last thread, before the
        // test looked.
        Box::pin(async move {
            let _running = thread;
            futures::future::pending::<()>().await
        })
    }

    #[test]
    fn zx_thread_start_on_an_unstarted_process_makes_it_run() {
        let root_job = Job::root();
        let proc = Process::create(&root_job, "proc").unwrap();
        let thread = Thread::create(&proc, "thread").unwrap();
        assert_eq!(proc.status(), Status::Init);
        proc.start_thread(&thread, |_| {}, thread_fn).unwrap();
        assert_eq!(proc.status(), Status::Running);
        assert!(thread.is_first_thread());
        // Not twice, through either door.
        assert_eq!(
            proc.start_thread(&thread, |_| {}, thread_fn),
            Err(ZxError::BAD_STATE)
        );
        let second = Thread::create(&proc, "second").unwrap();
        assert_eq!(
            proc.start(&second, 1, 1, None, 1, thread_fn),
            Err(ZxError::BAD_STATE)
        );
        // But a second thread of a running process starts, as before.
        proc.start_thread(&second, |_| {}, thread_fn).unwrap();
        assert!(!second.is_first_thread());
    }

    #[test]
    fn a_thread_of_another_process_or_an_exited_process_is_refused() {
        let root_job = Job::root();
        let proc = Process::create(&root_job, "proc").unwrap();
        let other = Process::create(&root_job, "other").unwrap();
        let stranger = Thread::create(&other, "stranger").unwrap();
        assert_eq!(
            proc.start_thread(&stranger, |_| {}, thread_fn),
            Err(ZxError::ACCESS_DENIED)
        );
        let thread = Thread::create(&proc, "thread").unwrap();
        proc.exit(0);
        assert_eq!(
            proc.start_thread(&thread, |_| {}, thread_fn),
            Err(ZxError::BAD_STATE)
        );
    }
}

#[cfg(test)]
mod vdso_code_tests;
