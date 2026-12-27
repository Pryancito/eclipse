//! `/dev/nvidia-uvm-tools`: a profiler's queue and counters, fed by managed
//! memory that really moves between a [`FakeRm`]'s memories.

use super::events::{tools_cmd as tc, INIT_SIZE, INIT_STATUS};
use super::managed::MIGRATE_SIZE;
use super::mapping_tests::*;
use super::tests::*;
use super::*;
use crate::fs::devfs::nvidia::PinnedObject;
use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

const CPU: Uuid = [0; 16];
/// Two whole blocks of managed memory.
const BASE: u64 = 0x7f00_0020_0000;
const BLOCK: u64 = 0x20_0000;
const LENGTH: u64 = 2 * BLOCK;
/// Where the profiler's memory is: a page for the control data or the
/// counters, and the queue after it.
const CONTROL: u64 = 0x1000_0000;
const QUEUE: u64 = CONTROL + PAGE_4K;
const UVM_FD: i32 = 9;

const MIGRATION: u64 = 1 << 2;
const CPU_FAULT: u64 = 1 << 1;

/// A program with managed memory on GPU 0, and a profiler's open with
/// memory of its own.
struct Profiled {
    process: Process,
    memory: Arc<VmObject>,
    tools: ToolsOpen,
    /// What is at [`CONTROL`].
    shared: Arc<VmObject>,
}

impl Profiled {
    fn new() -> Profiled {
        let process = Process::new();
        assert_eq!(process.register_gpu_va_space(&GPU0), NV_OK);
        let memory = process.uvm.get_vmo(BASE as usize, LENGTH as usize);
        let shared = VmObject::new_paged(4);
        shared.commit(0, 4 * PAGE_4K as usize).unwrap();
        Profiled {
            memory: memory.unwrap(),
            process,
            tools: ToolsOpen::new(1),
            shared,
        }
    }

    fn call(&self, cmd: u32, params: &mut [u8], at: usize) -> u32 {
        let uvm: Arc<dyn INode> = self.process.uvm.clone();
        let fresh: Arc<dyn INode> = uvm_on(&self.process.rm);
        let fds = |fd: i32| match fd {
            UVM_FD => Some(uvm.clone()),
            10 => Some(fresh.clone()),
            11 => Some(Arc::new(UvmDev::new()) as Arc<dyn INode>),
            _ => None,
        };
        // The profiler's own memory, and the program's managed memory.
        let pin = |va: usize, count: usize, write: bool| {
            assert!(write);
            let va = va as u64;
            let (object, first) = match va {
                BASE => (&self.memory, 0),
                CONTROL.. if va < CONTROL + 4 * PAGE_4K => {
                    (&self.shared, ((va - CONTROL) / PAGE_4K) as usize)
                }
                _ => return Err(LxError::EFAULT),
            };
            let page = PAGE_4K as usize;
            object.pin(0, (first + count) * page)?;
            let keep = PinnedObject::new(object.clone(), (first + count) * page);
            let phys = (first..first + count)
                .map(|i| object.committed_paddr(i).unwrap() as u64)
                .collect();
            // As `runs_of` knows it only when it starts the object.
            let keep: Box<dyn Any + Send> = Box::new(Arc::new(keep));
            Ok(nvctl::UserPages {
                va: va as usize,
                phys,
                writable: true,
                keep,
            })
        };
        let caller = NvCaller {
            pin_user_pages: &pin,
            ..with_fds(&fds)
        };
        self.tools.call(cmd, params, &caller);
        status_at(params, at)
    }

    fn init(
        &self,
        cmd: u32,
        queue: u64,
        entries: u64,
        control: u64,
        of: Option<Uuid>,
        fd: i32,
    ) -> u32 {
        let mut params = [0u8; INIT_SIZE];
        params[..8].copy_from_slice(&queue.to_le_bytes());
        params[8..16].copy_from_slice(&entries.to_le_bytes());
        params[16..24].copy_from_slice(&control.to_le_bytes());
        params[24..40].copy_from_slice(&of.unwrap_or(CPU));
        params[40..44].copy_from_slice(&(of.is_none() as u32).to_le_bytes());
        params[44..48].copy_from_slice(&fd.to_le_bytes());
        self.call(cmd, &mut params, INIT_STATUS)
    }

    fn queue(&self, cmd: u32, entries: u64) -> u32 {
        self.init(cmd, QUEUE, entries, CONTROL, None, UVM_FD)
    }

    fn flags(&self, cmd: u32, flags: u64) -> u32 {
        let mut params = [0u8; 16];
        params[..8].copy_from_slice(&flags.to_le_bytes());
        self.call(cmd, &mut params, 8)
    }

    fn threshold(&self, entries: u32) -> u32 {
        let mut params = [0u8; 8];
        params[..4].copy_from_slice(&entries.to_le_bytes());
        self.call(tc::SET_NOTIFICATION_THRESHOLD, &mut params, 4)
    }

    fn prefetch(&self, base: u64, length: u64, to: &Uuid) {
        let mut params = vec![0u8; MIGRATE_SIZE];
        params[..8].copy_from_slice(&base.to_le_bytes());
        params[8..16].copy_from_slice(&length.to_le_bytes());
        params[16..32].copy_from_slice(to);
        assert_eq!(self.process.call(cmd::MIGRATE, &mut params), NV_OK);
    }

    /// A touch of the CPU's, as a fault makes it.
    fn fault(&self, addr: u64, write: bool) {
        let access = if write {
            MMUFlags::READ | MMUFlags::WRITE
        } else {
            MMUFlags::READ
        };
        let page = ((addr - BASE) / PAGE_4K) as usize;
        self.memory.commit_page(page, access).unwrap();
    }

    fn bytes(&self, at: u64, len: usize) -> Vec<u8> {
        let mut bytes = vec![0u8; len];
        self.shared
            .read((at - CONTROL) as usize, &mut bytes)
            .unwrap();
        bytes
    }

    fn word(&self, at: usize) -> u32 {
        u32_at(&self.bytes(CONTROL, 4096), at)
    }

    fn long(&self, at: usize) -> u64 {
        u64_at(&self.bytes(CONTROL, 4096), at)
    }

    fn readable(&self) -> bool {
        self.tools.poll().unwrap().read
    }
}

/// A move each way and the fault behind the second, as the first version of
/// the queue has them: `UvmEventMigrationInfo` and `UvmEventCpuFaultInfo`.
#[test]
fn the_first_queue_hears_moves_and_the_fault_behind_one() {
    let p = Profiled::new();
    assert_eq!(p.queue(tc::INIT_EVENT_TRACKER, 16), NV_OK);
    // Nothing is told before it is asked for.
    p.prefetch(BASE, PAGE_4K, &GPU0);
    p.prefetch(BASE, PAGE_4K, &CPU);
    assert_eq!(p.word(12), 0);

    let both = MIGRATION | CPU_FAULT;
    assert_eq!(p.flags(tc::EVENT_QUEUE_ENABLE_EVENTS, both), NV_OK);
    let before = events::now();
    p.prefetch(BASE + BLOCK, PAGE_4K, &GPU0);
    p.fault(BASE + BLOCK + 3 * PAGE_4K, true);
    // At home now: no fault to tell.
    p.fault(BASE + BLOCK, false);
    p.prefetch(BASE, PAGE_4K, &GPU0);
    p.prefetch(BASE, PAGE_4K, &CPU);
    // put_ahead and put_behind; the other end is the profiler's.
    assert_eq!((p.word(8), p.word(12)), (5, 5));
    assert_eq!((p.word(0), p.word(4)), (0, 0));

    let entry = |i: u64| p.bytes(QUEUE + i * 64, 64);
    // (cause, source, destination, address) of each move.
    let moves = [
        (0, [2, 1, 0, 1], BASE + BLOCK),
        (2, [2, 2, 1, 0], BASE + BLOCK),
        (3, [2, 1, 0, 1], BASE),
        (4, [2, 1, 1, 0], BASE),
    ];
    for (i, head, address) in moves {
        let e = entry(i);
        assert_eq!(e[..4], head, "{}", i);
        assert_eq!((u64_at(&e, 8), u64_at(&e, 16)), (address, BLOCK), "{}", i);
        let (began, ended) = (u64_at(&e, 24), u64_at(&e, 32));
        assert!(before <= began && began <= ended, "{}", i);
        // No range group, and no time stamps of the GPU's.
        assert_eq!(e[40..], [0u8; 24], "{}", i);
    }
    let fault = entry(1);
    assert_eq!(fault[..2], [1, 2]);
    assert_eq!(u64_at(&fault, 8), BASE + BLOCK + 3 * PAGE_4K);
    assert!(u64_at(&fault, 16) >= before);

    assert_eq!(p.flags(tc::EVENT_QUEUE_DISABLE_EVENTS, MIGRATION), NV_OK);
    p.prefetch(BASE, PAGE_4K, &GPU0);
    p.fault(BASE, false);
    assert_eq!(p.word(12), 6);
    assert_eq!(entry(5)[..2], [1, 1]);
}

/// The second version's entries are longer, and GPU 1 is the ninth
/// processor there: each GPU has eight ids.
#[test]
fn the_second_queue_has_its_own_layout() {
    let p = Profiled::new();
    assert_eq!(p.process.unregister_gpu_va_space(&GPU0), NV_OK);
    assert_eq!(p.process.register_gpu_va_space(&GPU1), NV_OK);
    assert_eq!(p.queue(tc::INIT_EVENT_TRACKER_V2, 8), NV_OK);
    assert_eq!(p.flags(tc::EVENT_QUEUE_ENABLE_EVENTS, MIGRATION), NV_OK);
    // Both blocks in a range group, which its moves name.
    let mut made = [0u8; 16];
    assert_eq!(p.process.call(cmd::CREATE_RANGE_GROUP, &mut made), NV_OK);
    let group = u64_at(&made, 0);
    assert_ne!(group, 0);
    let mut params = [0u8; 32];
    params[..8].copy_from_slice(&group.to_le_bytes());
    params[8..16].copy_from_slice(&BASE.to_le_bytes());
    params[16..24].copy_from_slice(&LENGTH.to_le_bytes());
    assert_eq!(p.process.call(cmd::SET_RANGE_GROUP, &mut params), NV_OK);
    p.prefetch(BASE, LENGTH, &GPU1);
    p.prefetch(BASE, PAGE_4K, &CPU);
    assert_eq!(p.word(12), 3);
    let there = p.bytes(QUEUE + 72, 72);
    assert_eq!(there[..8], [2, 1, 0, 0, 0, 0, 9, 0]);
    assert_eq!(there[8..16], [0, 0, 0, 0, 0xff, 0xff, 0xff, 0xff]);
    assert_eq!(
        (u64_at(&there, 16), u64_at(&there, 24)),
        (BASE + BLOCK, BLOCK)
    );
    assert_eq!(u64_at(&there, 48), group);
    let back = p.bytes(QUEUE + 2 * 72, 72);
    assert_eq!(back[..8], [2, 1, 0, 0, 9, 0, 0, 0]);
    assert_eq!(back[8..16], [0xff, 0xff, 0xff, 0xff, 0, 0, 0, 0]);
}

/// A queue with one free entry is full: what comes then is counted by type
/// in `dropped`, and once the profiler moves its end there is room again,
/// from the start of the buffer.
#[test]
fn a_full_queue_drops_and_counts() {
    let p = Profiled::new();
    assert_eq!(p.queue(tc::INIT_EVENT_TRACKER, 4), NV_OK);
    assert_eq!(p.flags(tc::EVENT_QUEUE_ENABLE_EVENTS, MIGRATION), NV_OK);
    for _ in 0..3 {
        p.prefetch(BASE, PAGE_4K, &GPU0);
        p.prefetch(BASE, PAGE_4K, &CPU);
    }
    assert_eq!(p.word(12), 3);
    assert_eq!(p.long(16 + 2 * 8), 3);
    // get_ahead and get_behind; whatever they say above the mask is ignored.
    p.shared.write(0, &[2, 0, 0, 0, 2, 0, 0, 0x80]).unwrap();
    p.prefetch(BASE, LENGTH, &GPU0);
    assert_eq!(p.word(12), 1);
    assert_eq!(p.long(16 + 2 * 8), 3);
    assert_eq!(u64_at(&p.bytes(QUEUE, 64), 8), BASE + BLOCK);
}

/// Readable from half full on, or from the threshold asked for, and not once
/// the profiler has read what there was.
#[test]
fn a_queue_is_readable_from_its_threshold() {
    let p = Profiled::new();
    let poll = p.tools.poll().unwrap();
    assert!(poll.error && !poll.read);
    assert_eq!(p.queue(tc::INIT_EVENT_TRACKER, 8), NV_OK);
    assert_eq!(p.flags(tc::EVENT_QUEUE_ENABLE_EVENTS, MIGRATION), NV_OK);
    p.prefetch(BASE, LENGTH, &GPU0);
    p.prefetch(BASE, PAGE_4K, &CPU);
    assert!(!p.readable());
    assert_eq!(p.threshold(3), NV_OK);
    assert!(p.readable());
    p.shared.write(0, &[1, 0, 0, 0, 1, 0, 0, 0]).unwrap();
    assert!(!p.readable());
    p.prefetch(BASE, PAGE_4K, &GPU0);
    assert!(p.readable());
}

/// A sleeper is woken by the event that fills the queue to its threshold.
#[test]
fn a_poller_is_woken() {
    struct Count(core::sync::atomic::AtomicUsize);
    impl alloc::task::Wake for Count {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    let p = Profiled::new();
    assert_eq!(p.queue(tc::INIT_EVENT_TRACKER, 4), NV_OK);
    assert_eq!(p.flags(tc::EVENT_QUEUE_ENABLE_EVENTS, MIGRATION), NV_OK);
    let count = Arc::new(Count(Default::default()));
    let waker = core::task::Waker::from(count.clone());
    assert!(!p.readable());
    let events = crate::fs::PollEvents::IN;
    let sleeping = p.tools.subscribe_readiness(events, &waker);
    p.prefetch(BASE, PAGE_4K, &GPU0);
    assert_eq!(count.0.load(Ordering::SeqCst), 0);
    p.prefetch(BASE, PAGE_4K, &CPU);
    assert_eq!(count.0.load(Ordering::SeqCst), 1);
    drop(sleeping);
}

/// The counters: bytes each way for the GPU they went to or came from, and
/// CPU faults, for the CPU and for where the memory would rather be. Over
/// all processors a fault is one.
#[test]
fn counters_add_up_by_processor() {
    // (of whom, bytes to the GPU, bytes from it, CPU faults).
    let cases = [
        (None, 2 * BLOCK, BLOCK, 1),
        (Some(GPU0), 2 * BLOCK, BLOCK, 1),
        (Some(GPU1), 0, 0, 0),
        (Some(CPU), 0, 0, 1),
    ];
    for (of, to, from, faults) in cases {
        let p = Profiled::new();
        let init = tc::INIT_EVENT_TRACKER;
        assert_eq!(p.init(init, 0, 0, CONTROL, of, UVM_FD), NV_OK);
        // Every bit, those of no counter too.
        assert_eq!(p.flags(tc::ENABLE_COUNTERS, u64::MAX), NV_OK);
        let mut params = [0u8; 40];
        params[..8].copy_from_slice(&BASE.to_le_bytes());
        params[8..16].copy_from_slice(&LENGTH.to_le_bytes());
        params[16..32].copy_from_slice(&GPU0);
        let preferred = p.process.call(cmd::SET_PREFERRED_LOCATION, &mut params);
        assert_eq!(preferred, NV_OK);
        p.prefetch(BASE, LENGTH, &GPU0);
        p.fault(BASE, false);
        let counted = (p.long(0), p.long(8), p.long(16));
        assert_eq!(counted, (to, from, faults), "{:?}", of);
        assert_eq!(p.bytes(CONTROL + 24, 7 * 8), vec![0u8; 56]);
        assert_eq!(p.flags(tc::DISABLE_COUNTERS, 1), NV_OK);
        p.prefetch(BASE, LENGTH, &GPU0);
        assert_eq!(p.long(0), to, "{:?}", of);
    }
}

/// What the module refuses, and with what.
#[test]
fn what_is_no_listener_is_refused() {
    let p = Profiled::new();
    let init = tc::INIT_EVENT_TRACKER;
    // Before there is one, and of the other kind after.
    for cmd in [
        tc::EVENT_QUEUE_ENABLE_EVENTS,
        tc::EVENT_QUEUE_DISABLE_EVENTS,
        tc::ENABLE_COUNTERS,
        tc::DISABLE_COUNTERS,
    ] {
        assert_eq!(p.flags(cmd, 0), NV_ERR_INVALID_ARGUMENT, "{}", cmd);
    }
    assert_eq!(p.threshold(1), NV_ERR_INVALID_ARGUMENT);
    // No fd, one of something else, and one that is no VA space yet.
    let to = |fd: i32| p.init(init, QUEUE, 4, CONTROL, None, fd);
    assert_eq!((to(3), to(11), to(10)), (0x1B, 0x1B, NV_ERR_ILLEGAL_ACTION));
    for entries in [1, 3, 1 << 32] {
        assert_eq!(p.queue(init, entries), NV_ERR_INVALID_ARGUMENT);
    }
    let at = |queue: u64, control: u64| p.init(init, queue, 4, control, None, UVM_FD);
    assert_eq!(at(QUEUE + 8, CONTROL), NV_ERR_INVALID_ADDRESS);
    assert_eq!(at(QUEUE, 0), NV_ERR_INVALID_ADDRESS);
    assert_eq!(at(0x5000_0000, CONTROL), NV_ERR_INVALID_ARGUMENT);
    // Managed memory of the VA space's own, which can still move after.
    assert_eq!(at(QUEUE, BASE), NV_ERR_INVALID_ARGUMENT);
    p.prefetch(BASE, PAGE_4K, &GPU0);
    assert_eq!(p.process.rm.state().video.len(), 1);

    assert_eq!(p.queue(init, 4), NV_OK);
    assert_eq!(p.queue(init, 4), NV_ERR_INVALID_ARGUMENT);
    assert_eq!(p.flags(tc::ENABLE_COUNTERS, 1), NV_ERR_INVALID_ARGUMENT);
    // No type 0, and none past the last.
    for flags in [1, 1 << 15, 1 << 62] {
        let enabled = p.flags(tc::EVENT_QUEUE_ENABLE_EVENTS, flags);
        assert_eq!(enabled, NV_ERR_INVALID_ARGUMENT);
    }
    assert_eq!(p.flags(tc::EVENT_QUEUE_ENABLE_EVENTS, 0x7ffe), NV_OK);
    assert_eq!(p.flags(tc::EVENT_QUEUE_DISABLE_EVENTS, u64::MAX), NV_OK);
    assert_eq!(p.tools.ioctl(62, 0, &plain()), Err(LxError::EINVAL));
}

/// The profiler's close ends it, and until then the VA space it listens to
/// stays open.
#[test]
fn a_close_lets_go_of_both() {
    let p = Profiled::new();
    assert_eq!(p.queue(tc::INIT_EVENT_TRACKER, 4), NV_OK);
    assert_eq!(p.flags(tc::EVENT_QUEUE_ENABLE_EVENTS, MIGRATION), NV_OK);
    let Profiled {
        process,
        tools,
        memory,
        shared,
    } = p;
    let uvm = Arc::downgrade(&process.uvm);
    drop((process, memory));
    assert!(uvm.upgrade().is_some());
    drop(tools);
    assert!(uvm.upgrade().is_none());
    let mut put = [0u8; 4];
    shared.read(12, &mut put).unwrap();
    assert_eq!(put, [0; 4]);
}

#[test]
fn the_tools_node_is_the_second_minor() {
    let dev = UvmToolsDev::new();
    let meta = dev.metadata().unwrap();
    assert_eq!((meta.mode, meta.rdev), (0o666, make_rdev(MAJOR, 1)));
    let open = dev.open_client();
    assert_eq!(open.metadata().unwrap().rdev, make_rdev(MAJOR, 1));
    assert!(open.downcast_ref::<ToolsOpen>().is_some());
}
