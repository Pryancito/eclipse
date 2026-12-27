//! `/dev/nvidia-uvm-tools`: what a profiler (CUPTI, Nsight Systems) opens to
//! hear what UVM does with a program's managed memory, from uvm_tools.c.
//!
//! An open watches one VA space, the `/dev/nvidia-uvm` open its first call
//! names, in one of two ways: a queue of events, or a table of counters. Both
//! live in memory of the profiler's own, which it pins here and this file
//! writes with no call of the profiler's in between: it reads the queue, and
//! moves its own end of it, on its own, and polls the open to sleep until the
//! queue fills up to a threshold.
//!
//! The events told are the ones that happen here, with managed memory moving
//! only when a prefetch asks and when the CPU touches what moved (see
//! [`super::blocks`]):
//!
//! - UvmEventTypeMigration, a block moved either way, and its bytes in the
//!   BytesXferHtD and BytesXferDtH counters. The GPU's own time stamps of the
//!   copy are zero, as the RM makes the copy and does not say.
//! - UvmEventTypeCpuFault, a touch of the CPU that found its block in video
//!   memory, and CpuPageFaultCount. The first touch of memory that never
//!   moved is not one, as its pages are there from the mmap. `pc` is zero:
//!   the object that is told of the fault is not told who made it.
//!
//! Any other can be asked for, as on Linux, and never comes: they are the
//! GPU's faults, thrashing, eviction and read duplication, none of which
//! there is here.

use super::*;
use crate::fs::devfs::nvidia::runs_of;
use crate::sync::{subscribe_readiness_on, Event, EventBus, ReadinessSub};
use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize};
use kernel_hal::mem::{phys_to_virt, pmem_write};
use zircon_object::object::KernelObject;
use zircon_object::task::Thread;

/// `NVIDIA_UVM_TOOLS_MINOR_NUMBER`.
const MINOR: usize = 1;

/// The commands, from uvm_ioctl.h.
pub(super) mod tools_cmd {
    pub const INIT_EVENT_TRACKER: u32 = 56;
    pub const SET_NOTIFICATION_THRESHOLD: u32 = 57;
    pub const EVENT_QUEUE_ENABLE_EVENTS: u32 = 58;
    pub const EVENT_QUEUE_DISABLE_EVENTS: u32 = 59;
    pub const ENABLE_COUNTERS: u32 = 60;
    pub const DISABLE_COUNTERS: u32 = 61;
    pub const INIT_EVENT_TRACKER_V2: u32 = 76;
}

/// `UVM_TOOLS_INIT_EVENT_TRACKER_PARAMS` and its V2: `NvU64 queueBuffer`,
/// `NvU64 queueBufferSize`, `NvU64 controlBuffer`, `NvProcessorUuid
/// processor`, `NvU32 allProcessors`, `NvU32 uvmFd`, `NV_STATUS rmStatus`.
pub(super) const INIT_SIZE: usize = 56;
pub(super) const INIT_STATUS: usize = 48;
const INIT_CONTROL: usize = 16;
const INIT_PROCESSOR: usize = 24;
const INIT_ALL_PROCESSORS: usize = 40;
const INIT_UVM_FD: usize = 44;
/// `UVM_TOOLS_SET_NOTIFICATION_THRESHOLD_PARAMS`: `NvU32
/// notificationThreshold`, `NV_STATUS rmStatus`.
const THRESHOLD_SIZE: usize = 8;
const THRESHOLD_STATUS: usize = 4;
/// The other four's: `NvU64` of flags, one per event or counter, and
/// `NV_STATUS rmStatus`.
const FLAGS_SIZE: usize = 16;
const FLAGS_STATUS: usize = 8;

/// `sizeof(UvmEventEntry)` and `sizeof(UvmEventEntry_V2)`.
const ENTRY_V1: usize = 64;
const ENTRY_V2: usize = 72;
/// `UvmToolsEventControlData`: `get_ahead`, `get_behind`, `put_ahead` and
/// `put_behind`, `NvU32`s, and then `NvU64 dropped[UvmEventNumTypesAll]`.
const CONTROL_SIZE: usize = 528;
const GET_AHEAD: usize = 0;
const GET_BEHIND: usize = 4;
const PUT_AHEAD: usize = 8;
const PUT_BEHIND: usize = 12;
const DROPPED: usize = 16;

/// `UvmEventType`: the ones told here, and the first that is none.
const EVENT_CPU_FAULT: u8 = 1;
const EVENT_MIGRATION: u8 = 2;
const EVENT_TYPES: u32 = 15;
/// `UvmCounterName`: the ones counted here, and how many there are.
const BYTES_HTD: usize = 0;
const BYTES_DTH: usize = 1;
const CPU_FAULTS: usize = 2;
const COUNTERS: usize = 10;
/// `UvmEventMemoryAccessType`.
const ACCESS_READ: u8 = 1;
const ACCESS_WRITE: u8 = 2;
/// The CPU's index, and what a GPU's is made of (`tools::PROCESSORS_V2`).
const CPU_INDEX: u16 = 0;
/// `NUMA_NO_NODE`, a GPU whose memory is no node of the system's.
const NO_NODE: i32 = -1;

const NV_ERR_INSUFFICIENT_PERMISSIONS: u32 = 0x1B;
const CPU: Uuid = [0; nvctl::GPU_UUID_LEN];

/// A GPU, as events and counters name it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Gpu {
    pub(super) uuid: Uuid,
    /// The RM's instance.
    pub(super) instance: u32,
}

/// `UvmEventMigrationCause`, of the causes there are here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Cause {
    /// A prefetch.
    User = 1,
    /// Somebody else had to reach the bytes.
    Coherence = 2,
}

/// A block that moved.
pub(super) struct Migration {
    pub(super) gpu: Gpu,
    pub(super) to_gpu: bool,
    pub(super) cause: Cause,
    pub(super) address: u64,
    pub(super) bytes: u64,
    /// When the move began ([`now`]).
    pub(super) began: u64,
    pub(super) range_group: u64,
}

/// `NV_GETTIME`: nanoseconds, of the clock every time stamp here is of.
pub(super) fn now() -> u64 {
    kernel_hal::timer::timer_now().as_nanos() as u64
}

/// Bytes of the profiler's, pinned, as `map_user_pages` maps them.
struct Shared {
    pages: nvctl::UserPages,
}

impl Shared {
    /// `size` bytes at `at` of the caller's, whole pages from a page's start.
    /// Memory of the VA space watched is refused, as Linux refuses any of
    /// UVM's: pinning managed memory would keep it from ever moving.
    fn pin(
        at: u64,
        size: u64,
        watched: &UvmOpen,
        caller: &NvCaller,
    ) -> core::result::Result<Shared, u32> {
        let length = size.div_ceil(PAGE_4K) * PAGE_4K;
        range_end(at, length).ok_or(NV_ERR_INVALID_ADDRESS)?;
        let pages = (caller.pin_user_pages)(at as usize, (length / PAGE_4K) as usize, true)
            .map_err(|refused| match refused {
                LxError::ENOMEM => NV_ERR_NO_MEMORY,
                _ => NV_ERR_INVALID_ARGUMENT,
            })?;
        let of_uvm = runs_of(&pages).is_some_and(|runs| {
            let va_space = watched.va_space.lock();
            runs.iter()
                .any(|(object, _, _)| va_space.maps_for_the_cpu(object))
        });
        if of_uvm {
            return Err(NV_ERR_INVALID_ARGUMENT);
        }
        Ok(Shared { pages })
    }

    /// The `NvU32` at byte `at`, which is aligned to it.
    fn word(&self, at: usize) -> &AtomicU32 {
        // SAFETY: inside a page pinned for as long as `self` lives, which
        // the kernel maps; aligned, and any bits are a value of it.
        unsafe { &*(self.address(at) as *const AtomicU32) }
    }

    /// The `NvU64` at byte `at`, which is aligned to it.
    fn long(&self, at: usize) -> &AtomicU64 {
        // SAFETY: as `word`.
        unsafe { &*(self.address(at) as *const AtomicU64) }
    }

    fn address(&self, at: usize) -> usize {
        let page = self.pages.phys[at / PAGE_4K as usize];
        phys_to_virt(page as usize) + at % PAGE_4K as usize
    }

    /// `bytes` written from byte `at`, across pages when they are not in one.
    fn write(&self, mut at: usize, mut bytes: &[u8]) {
        let page = PAGE_4K as usize;
        while !bytes.is_empty() {
            let now = bytes.len().min(page - at % page);
            pmem_write(
                self.pages.phys[at / page] as usize + at % page,
                &bytes[..now],
            );
            bytes = &bytes[now..];
            at += now;
        }
    }
}

/// `uvm_tools_queue_t`.
struct Queue {
    buffer: Shared,
    control: Shared,
    /// Entries, a power of two.
    count: u32,
    entry: usize,
    threshold: u32,
    /// The `get_ahead` the pollers were last woken for: not again until it
    /// moves, or somebody polls.
    woken_for: Option<u32>,
}

impl Queue {
    /// `queue_needs_wakeup`. The profiler writes both ends, and any value of
    /// them is an answer.
    fn full_enough(&self) -> bool {
        let put_behind = self.control.word(PUT_BEHIND).load(Ordering::SeqCst);
        let get_ahead = self.control.word(GET_AHEAD).load(Ordering::SeqCst);
        put_behind.wrapping_sub(get_ahead) & (self.count - 1) >= self.threshold
    }

    /// `enqueue_event`: whether the pollers must be woken.
    fn put(&mut self, kind: u8, entry: &[u8]) -> bool {
        let mask = self.count - 1;
        let get_behind = self.control.word(GET_BEHIND).load(Ordering::SeqCst) & mask;
        let put_behind = self.control.word(PUT_BEHIND).load(Ordering::SeqCst) & mask;
        let next = (put_behind + 1) & mask;
        // One free entry is a full queue.
        if next == get_behind {
            let dropped = self.control.long(DROPPED + kind as usize * 8);
            dropped.fetch_add(1, Ordering::SeqCst);
            return false;
        }
        self.buffer.write(put_behind as usize * self.entry, entry);
        self.control.word(PUT_AHEAD).store(next, Ordering::SeqCst);
        self.control.word(PUT_BEHIND).store(next, Ordering::SeqCst);
        let get_ahead = self.control.word(GET_AHEAD).load(Ordering::SeqCst);
        if !self.full_enough() || self.woken_for == Some(get_ahead) {
            return false;
        }
        self.woken_for = Some(get_ahead);
        true
    }
}

/// `uvm_tools_counter_t`.
struct Counters {
    table: Shared,
    /// The one processor they are of; every one's when `None`.
    processor: Option<Uuid>,
}

enum Kind {
    Queue(Queue),
    Counters(Counters),
}

/// What an open listens with (`uvm_tools_event_tracker_t`). It holds
/// nothing of the VA space's, so it can be let go of from inside one.
pub(super) struct Listener {
    /// A leaf: nothing is asked of anybody while it is held.
    kind: Mutex<Kind>,
    /// What it wants to hear, a bit for each event or counter.
    wants: AtomicU64,
    bus: Arc<Mutex<EventBus>>,
}

impl Listener {
    fn wants(&self, what: usize) -> bool {
        self.wants.load(Ordering::SeqCst) & (1 << what) != 0
    }

    /// An event of `kind`, laid out as `v1` for a queue of the first version
    /// and as `v2` for one of the second.
    fn tell(&self, kind: u8, v1: &[u8; ENTRY_V1], v2: &[u8; ENTRY_V2]) {
        let mut listener = self.kind.lock();
        let Kind::Queue(queue) = &mut *listener else {
            return;
        };
        if !self.wants(kind as usize) {
            return;
        }
        let entry: &[u8] = if queue.entry == ENTRY_V1 { v1 } else { v2 };
        if queue.put(kind, entry) {
            self.bus.lock().set(Event::READABLE);
        }
    }

    /// `uvm_tools_inc_counter`: `amount` more of `counter` on `processor`.
    fn count(&self, counter: usize, amount: u64, processor: &Uuid) {
        let listener = self.kind.lock();
        let Kind::Counters(counters) = &*listener else {
            return;
        };
        let ours = match &counters.processor {
            Some(one) => one == processor,
            // A CPU fault is counted for the CPU and for where the memory
            // would rather be: of all processors it is one fault.
            None => counter != CPU_FAULTS || *processor == CPU,
        };
        if ours && self.wants(counter) {
            let table = counters.table.long(counter * 8);
            table.fetch_add(amount, Ordering::SeqCst);
        }
    }

    /// `uvm_tools_poll`: readable once the queue is as full as was asked.
    fn poll(&self) -> Option<bool> {
        let mut listener = self.kind.lock();
        let Kind::Queue(queue) = &mut *listener else {
            return None;
        };
        queue.woken_for = None;
        let ready = queue.full_enough();
        // Left on, it would wake a poller for nothing over and over.
        let mut bus = self.bus.lock();
        if ready {
            bus.set(Event::READABLE);
        } else {
            bus.clear(Event::READABLE);
        }
        Some(ready)
    }
}

/// Who listens to a VA space (`va_space->tools`).
#[derive(Default)]
pub(super) struct Listeners {
    list: Mutex<Vec<Weak<Listener>>>,
    /// How many there are, for a program nobody profiles to ask nothing else.
    some: AtomicUsize,
}

impl Listeners {
    fn add(&self, listener: &Arc<Listener>) {
        let mut list = self.list.lock();
        list.retain(|listener| listener.strong_count() != 0);
        list.push(Arc::downgrade(listener));
        self.some.store(list.len(), Ordering::SeqCst);
    }

    fn all(&self) -> Vec<Arc<Listener>> {
        if self.some.load(Ordering::SeqCst) == 0 {
            return Vec::new();
        }
        self.list.lock().iter().filter_map(Weak::upgrade).collect()
    }

    /// `uvm_tools_record_migration`, the move over.
    pub(super) fn migrated(&self, m: &Migration) {
        let listeners = self.all();
        if listeners.is_empty() {
            return;
        }
        let gpu = |ids_per_gpu: u32| (1 + m.gpu.instance * ids_per_gpu) as u16;
        let ends = |gpu: u16| match m.to_gpu {
            true => (CPU_INDEX, gpu),
            false => (gpu, CPU_INDEX),
        };
        let rest = [m.address, m.bytes, m.began, now(), m.range_group];
        // `UvmEventMigrationInfo`.
        let mut v1 = [0u8; ENTRY_V1];
        let (from, to) = ends(gpu(1));
        v1[..4].copy_from_slice(&[EVENT_MIGRATION, m.cause as u8, from as u8, to as u8]);
        longs(&mut v1[8..], &rest);
        // `UvmEventMigrationInfo_V2`.
        let mut v2 = [0u8; ENTRY_V2];
        let (from, to) = ends(gpu(tools::IDS_PER_GPU as u32));
        let (from_node, to_node) = match m.to_gpu {
            true => (0, NO_NODE),
            false => (NO_NODE, 0),
        };
        v2[..2].copy_from_slice(&[EVENT_MIGRATION, m.cause as u8]);
        v2[4..6].copy_from_slice(&from.to_le_bytes());
        v2[6..8].copy_from_slice(&to.to_le_bytes());
        v2[8..12].copy_from_slice(&from_node.to_le_bytes());
        v2[12..16].copy_from_slice(&to_node.to_le_bytes());
        longs(&mut v2[16..], &rest);
        let counter = if m.to_gpu { BYTES_HTD } else { BYTES_DTH };
        for listener in listeners {
            listener.tell(EVENT_MIGRATION, &v1, &v2);
            listener.count(counter, m.bytes, &m.gpu.uuid);
        }
    }

    /// Whether somebody may want to hear of a CPU fault.
    pub(super) fn any(&self) -> bool {
        self.some.load(Ordering::SeqCst) != 0
    }

    /// `uvm_tools_record_fault` of the CPU's at `address`, in memory whose
    /// preferred location is `preferred`.
    pub(super) fn cpu_faulted(&self, address: u64, write: bool, preferred: Option<Uuid>) {
        let listeners = self.all();
        if listeners.is_empty() {
            return;
        }
        let (pid, tid) = current_ids();
        let mut v1 = [0u8; ENTRY_V1];
        v1[0] = EVENT_CPU_FAULT;
        v1[1] = if write { ACCESS_WRITE } else { ACCESS_READ };
        let cpu = kernel_hal::cpu::cpu_id() as u32;
        v1[4..8].copy_from_slice(&cpu.to_le_bytes());
        longs(&mut v1[8..], &[address, now()]);
        v1[24..28].copy_from_slice(&pid.to_le_bytes());
        v1[28..32].copy_from_slice(&tid.to_le_bytes());
        // `UvmEventCpuFaultInfo` is the same in both.
        let mut v2 = [0u8; ENTRY_V2];
        v2[..ENTRY_V1].copy_from_slice(&v1);
        for listener in listeners {
            listener.tell(EVENT_CPU_FAULT, &v1, &v2);
            listener.count(CPU_FAULTS, 1, &CPU);
            if let Some(gpu) = preferred.filter(|preferred| *preferred != CPU) {
                listener.count(CPU_FAULTS, 1, &gpu);
            }
        }
    }
}

/// `values`, one after another from the start of `at`.
fn longs(at: &mut [u8], values: &[u64]) {
    for (at, value) in at.as_chunks_mut::<8>().0.iter_mut().zip(values) {
        *at = value.to_le_bytes();
    }
}

/// The pid and the tid of the thread on this CPU; zeros for the kernel.
fn current_ids() -> (u32, u32) {
    kernel_hal::thread::get_current_thread()
        .and_then(|thread| thread.downcast::<Thread>().ok())
        .map_or((0, 0), |thread| {
            (thread.proc().id() as u32, thread.id() as u32)
        })
}

/// `/dev/nvidia-uvm-tools` in the device filesystem.
pub struct UvmToolsDev {
    inode_id: usize,
}

impl UvmToolsDev {
    pub(super) fn new() -> UvmToolsDev {
        UvmToolsDev {
            inode_id: DevFS::new_inode_id(),
        }
    }

    /// `uvm_tools_open`: every open listens on its own.
    pub fn open_client(&self) -> Arc<dyn INode> {
        Arc::new(ToolsOpen::new(self.inode_id))
    }
}

fn tools_metadata(inode_id: usize) -> Metadata {
    Metadata {
        rdev: make_rdev(MAJOR, MINOR),
        ..metadata(inode_id)
    }
}

impl INode for UvmToolsDev {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Err(FsError::InvalidParam)
    }

    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::InvalidParam)
    }

    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus::default())
    }

    fn metadata(&self) -> Result<Metadata> {
        Ok(tools_metadata(self.inode_id))
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }
}

/// What an open listens with, and the `/dev/nvidia-uvm` open it listens to.
type Tracker = (Arc<Listener>, Arc<dyn INode>);

/// One open of `/dev/nvidia-uvm-tools`.
pub struct ToolsOpen {
    inode_id: usize,
    /// What it listens with, and the open it listens to, which it keeps from
    /// closing (`uvm_file`). Set once.
    tracker: Mutex<Option<Tracker>>,
}

impl ToolsOpen {
    pub(super) fn new(inode_id: usize) -> ToolsOpen {
        ToolsOpen {
            inode_id,
            tracker: Mutex::new(None),
        }
    }

    /// `uvm_tools_unlocked_ioctl`.
    pub fn ioctl(&self, cmd: u32, arg: usize, caller: &NvCaller) -> LxResult<usize> {
        let (size, _) = tools_layout(cmd).ok_or(LxError::EINVAL)?;
        let mut params = UserInPtr::<u8>::from(arg)
            .read_array(size)
            .map_err(|_| LxError::EFAULT)?;
        self.call(cmd, &mut params, caller);
        UserOutPtr::<u8>::from(arg)
            .write_array(&params)
            .map_err(|_| LxError::EFAULT)?;
        Ok(0)
    }

    /// A command on the kernel's copy of its params.
    pub(super) fn call(&self, cmd: u32, params: &mut [u8], caller: &NvCaller) {
        use tools_cmd::*;
        let status = match cmd {
            INIT_EVENT_TRACKER => self.listen(params, ENTRY_V1, caller),
            INIT_EVENT_TRACKER_V2 => self.listen(params, ENTRY_V2, caller),
            SET_NOTIFICATION_THRESHOLD => self.set_threshold(u32_at(params, 0)),
            EVENT_QUEUE_ENABLE_EVENTS => self.want(true, true, u64_at(params, 0)),
            EVENT_QUEUE_DISABLE_EVENTS => self.want(true, false, u64_at(params, 0)),
            ENABLE_COUNTERS => self.want(false, true, u64_at(params, 0)),
            _ => self.want(false, false, u64_at(params, 0)),
        };
        if let Some((_, at)) = tools_layout(cmd) {
            params[at..at + 4].copy_from_slice(&status.to_le_bytes());
        }
    }

    /// `create_event_tracker`, with entries of `entry` bytes.
    fn listen(&self, params: &[u8], entry: usize, caller: &NvCaller) -> u32 {
        let fd = i32_at(params, INIT_UVM_FD);
        let Some(inode) = (caller.open_of_fd)(fd) else {
            return NV_ERR_INSUFFICIENT_PERMISSIONS;
        };
        let Some(uvm) = inode.downcast_ref::<UvmOpen>() else {
            return NV_ERR_INSUFFICIENT_PERMISSIONS;
        };
        if !uvm.is_va_space() {
            return NV_ERR_ILLEGAL_ACTION;
        }
        let kind = match listener_kind(params, entry, uvm, caller) {
            Ok(kind) => kind,
            Err(status) => return status,
        };
        let listener = Arc::new(Listener {
            kind: Mutex::new(kind),
            wants: AtomicU64::new(0),
            bus: Arc::default(),
        });
        {
            let mut tracker = self.tracker.lock();
            if tracker.is_some() {
                // `listener` goes after the lock does.
                drop(tracker);
                return NV_ERR_INVALID_ARGUMENT;
            }
            *tracker = Some((listener.clone(), inode.clone()));
        }
        uvm.listeners.add(&listener);
        first_time(
            &FIRST_LISTENER,
            "/dev/nvidia-uvm-tools: the first profiler listening to a VA space",
        );
        NV_OK
    }

    fn listener(&self) -> Option<Arc<Listener>> {
        let tracker = self.tracker.lock();
        tracker.as_ref().map(|(listener, _)| listener.clone())
    }

    /// `uvm_api_tools_set_notification_threshold`.
    fn set_threshold(&self, threshold: u32) -> u32 {
        let Some(listener) = self.listener() else {
            return NV_ERR_INVALID_ARGUMENT;
        };
        let mut kind = listener.kind.lock();
        let Kind::Queue(queue) = &mut *kind else {
            return NV_ERR_INVALID_ARGUMENT;
        };
        queue.threshold = threshold;
        if queue.full_enough() {
            listener.bus.lock().set(Event::READABLE);
        }
        NV_OK
    }

    /// The four calls that say which events, of a queue, or which counters
    /// are wanted from now on. An event that is none cannot be asked for; it
    /// can be asked to stop, and a counter that is none is ignored.
    fn want(&self, events: bool, on: bool, flags: u64) -> u32 {
        let Some(listener) = self.listener() else {
            return NV_ERR_INVALID_ARGUMENT;
        };
        let is_queue = matches!(*listener.kind.lock(), Kind::Queue(_));
        if is_queue != events {
            return NV_ERR_INVALID_ARGUMENT;
        }
        // Every type but 0, UvmEventTypeInvalid.
        let known: u64 = (1 << EVENT_TYPES) - 2;
        if events && on && flags & !known != 0 {
            return NV_ERR_INVALID_ARGUMENT;
        }
        if on {
            listener.wants.fetch_or(flags, Ordering::SeqCst);
        } else {
            listener.wants.fetch_and(!flags, Ordering::SeqCst);
        }
        NV_OK
    }

    /// Park a poller until the queue is as full as was asked.
    pub fn subscribe_readiness(
        &self,
        events: crate::fs::PollEvents,
        waker: &core::task::Waker,
    ) -> ReadinessSub {
        match self.listener() {
            Some(listener) => {
                let mask = crate::fs::poll_events_to_bus_mask(events);
                subscribe_readiness_on(&listener.bus, mask, waker)
            }
            None => ReadinessSub::noop(),
        }
    }
}

/// The queue, or the counters when there is no queue, INIT_EVENT_TRACKER
/// describes.
fn listener_kind(
    params: &[u8],
    entry: usize,
    uvm: &UvmOpen,
    caller: &NvCaller,
) -> core::result::Result<Kind, u32> {
    let control = u64_at(params, INIT_CONTROL);
    let count = u64_at(params, 8);
    if count == 0 {
        let all = u32_at(params, INIT_ALL_PROCESSORS) != 0;
        return Ok(Kind::Counters(Counters {
            table: Shared::pin(control, COUNTERS as u64 * 8, uvm, caller)?,
            processor: (!all).then(|| uuid_at(params, INIT_PROCESSOR)),
        }));
    }
    if count > u32::MAX as u64 || !count.is_power_of_two() || count < 2 {
        return Err(NV_ERR_INVALID_ARGUMENT);
    }
    Ok(Kind::Queue(Queue {
        buffer: Shared::pin(u64_at(params, 0), count * entry as u64, uvm, caller)?,
        control: Shared::pin(control, CONTROL_SIZE as u64, uvm, caller)?,
        count: count as u32,
        entry,
        threshold: count as u32 / 2,
        woken_for: None,
    }))
}

/// The size of a command's params and where their `rmStatus` is; `None` for
/// one this file does not take.
fn tools_layout(cmd: u32) -> Option<(usize, usize)> {
    use tools_cmd::*;
    match cmd {
        INIT_EVENT_TRACKER | INIT_EVENT_TRACKER_V2 => Some((INIT_SIZE, INIT_STATUS)),
        SET_NOTIFICATION_THRESHOLD => Some((THRESHOLD_SIZE, THRESHOLD_STATUS)),
        EVENT_QUEUE_ENABLE_EVENTS
        | EVENT_QUEUE_DISABLE_EVENTS
        | ENABLE_COUNTERS
        | DISABLE_COUNTERS => Some((FLAGS_SIZE, FLAGS_STATUS)),
        _ => None,
    }
}

impl INode for ToolsOpen {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Err(FsError::InvalidParam)
    }

    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::InvalidParam)
    }

    /// POLLERR for an open with no queue.
    fn poll(&self) -> Result<PollStatus> {
        let ready = self.listener().and_then(|listener| listener.poll());
        Ok(PollStatus {
            read: ready == Some(true),
            error: ready.is_none(),
            ..PollStatus::default()
        })
    }

    fn metadata(&self) -> Result<Metadata> {
        Ok(tools_metadata(self.inode_id))
    }

    /// Never reached: `sys_ioctl` calls [`ToolsOpen::ioctl`], as for
    /// [`UvmOpen`].
    fn io_control(&self, _cmd: u32, _data: usize) -> Result<usize> {
        Err(FsError::NotSupported)
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }
}

static FIRST_LISTENER: AtomicBool = AtomicBool::new(false);
