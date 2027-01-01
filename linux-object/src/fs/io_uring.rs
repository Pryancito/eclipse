//! io_uring: the rings a process and the kernel share (`io_uring/io_uring.c`).
//!
//! What lives here is the object behind an io_uring descriptor: the two
//! regions the process maps (the rings, at `IORING_OFF_SQ_RING` and
//! `IORING_OFF_CQ_RING`, which are one region as `IORING_FEAT_SINGLE_MMAP`
//! promises, and the submission entries at `IORING_OFF_SQES`), the kernel's
//! side of both rings, what was registered on the ring, and the requests
//! that are still running. Reading a submission and carrying it out is
//! `linux-syscall`'s `file/io_uring.rs`.
//!
//! The regions are pages committed and pinned when the ring is made, so the
//! kernel reaches them through the direct map, with the same atomic loads and
//! stores the process does on its side: the head and tail words are the
//! whole protocol between the two, as in Linux.

use super::*;
use alloc::collections::{BTreeMap, VecDeque};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::any::Any;
use core::future::Future;
use core::pin::Pin;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use core::task::{Context, Poll, Waker};
use kernel_hal::PhysAddr;
use zircon_object::object::*;

/// The constants and layouts of `include/uapi/linux/io_uring.h`.
pub mod uapi {
    pub const IORING_SETUP_IOPOLL: u32 = 1 << 0;
    pub const IORING_SETUP_SQPOLL: u32 = 1 << 1;
    pub const IORING_SETUP_SQ_AFF: u32 = 1 << 2;
    pub const IORING_SETUP_CQSIZE: u32 = 1 << 3;
    pub const IORING_SETUP_CLAMP: u32 = 1 << 4;
    pub const IORING_SETUP_ATTACH_WQ: u32 = 1 << 5;
    pub const IORING_SETUP_R_DISABLED: u32 = 1 << 6;
    pub const IORING_SETUP_SUBMIT_ALL: u32 = 1 << 7;
    pub const IORING_SETUP_COOP_TASKRUN: u32 = 1 << 8;
    pub const IORING_SETUP_TASKRUN_FLAG: u32 = 1 << 9;
    pub const IORING_SETUP_SQE128: u32 = 1 << 10;
    pub const IORING_SETUP_CQE32: u32 = 1 << 11;
    pub const IORING_SETUP_SINGLE_ISSUER: u32 = 1 << 12;
    pub const IORING_SETUP_DEFER_TASKRUN: u32 = 1 << 13;
    pub const IORING_SETUP_NO_MMAP: u32 = 1 << 14;
    pub const IORING_SETUP_REGISTERED_FD_ONLY: u32 = 1 << 15;
    pub const IORING_SETUP_NO_SQARRAY: u32 = 1 << 16;
    /// With `IOPOLL`: a sleep before the polls of a request
    /// (`IORING_SETUP_HYBRID_IOPOLL`). Completions here never need a poll,
    /// so it changes nothing but what `io_uring_setup` takes.
    pub const IORING_SETUP_HYBRID_IOPOLL: u32 = 1 << 17;
    /// 16-byte CQEs, with 32-byte ones (`IORING_CQE_F_32`) where a request
    /// has more to say.
    pub const IORING_SETUP_CQE_MIXED: u32 = 1 << 18;
    /// 64-byte SQEs, with 128-byte ops (`NOP128`, `URING_CMD128`) taking
    /// two slots.
    pub const IORING_SETUP_SQE_MIXED: u32 = 1 << 19;
    /// Each submission takes its SQEs from slot 0, head and tail unused
    /// (`NO_SQARRAY` only, not with SQPOLL).
    pub const IORING_SETUP_SQ_REWIND: u32 = 1 << 20;
    /// The setup flags this kernel takes: the others are refused with
    /// `EINVAL`, as a kernel older than them refuses them.
    pub const SETUP_FLAGS: u32 = IORING_SETUP_IOPOLL
        | IORING_SETUP_SQPOLL
        | IORING_SETUP_SQ_AFF
        | IORING_SETUP_CQSIZE
        | IORING_SETUP_CLAMP
        | IORING_SETUP_ATTACH_WQ
        | IORING_SETUP_R_DISABLED
        | IORING_SETUP_SUBMIT_ALL
        | IORING_SETUP_COOP_TASKRUN
        | IORING_SETUP_TASKRUN_FLAG
        | IORING_SETUP_SQE128
        | IORING_SETUP_CQE32
        | IORING_SETUP_SINGLE_ISSUER
        | IORING_SETUP_DEFER_TASKRUN
        | IORING_SETUP_REGISTERED_FD_ONLY
        | IORING_SETUP_NO_SQARRAY
        | IORING_SETUP_HYBRID_IOPOLL
        | IORING_SETUP_NO_MMAP
        | IORING_SETUP_CQE_MIXED
        | IORING_SETUP_SQE_MIXED
        | IORING_SETUP_SQ_REWIND;

    pub const IORING_FEAT_SINGLE_MMAP: u32 = 1 << 0;
    pub const IORING_FEAT_NODROP: u32 = 1 << 1;
    pub const IORING_FEAT_SUBMIT_STABLE: u32 = 1 << 2;
    pub const IORING_FEAT_RW_CUR_POS: u32 = 1 << 3;
    pub const IORING_FEAT_CUR_PERSONALITY: u32 = 1 << 4;
    pub const IORING_FEAT_FAST_POLL: u32 = 1 << 5;
    pub const IORING_FEAT_POLL_32BITS: u32 = 1 << 6;
    pub const IORING_FEAT_SQPOLL_NONFIXED: u32 = 1 << 7;
    pub const IORING_FEAT_EXT_ARG: u32 = 1 << 8;
    pub const IORING_FEAT_NATIVE_WORKERS: u32 = 1 << 9;
    pub const IORING_FEAT_RSRC_TAGS: u32 = 1 << 10;
    pub const IORING_FEAT_CQE_SKIP: u32 = 1 << 11;
    pub const IORING_FEAT_LINKED_FILE: u32 = 1 << 12;
    pub const IORING_FEAT_REG_REG_RING: u32 = 1 << 13;
    pub const IORING_FEAT_RECVSEND_BUNDLE: u32 = 1 << 14;
    pub const IORING_FEAT_MIN_TIMEOUT: u32 = 1 << 15;
    pub const IORING_FEAT_NO_IOWAIT: u32 = 1 << 17;
    /// What `io_uring_setup` reports in `features`.
    pub const FEATURES: u32 = IORING_FEAT_SINGLE_MMAP
        | IORING_FEAT_NODROP
        | IORING_FEAT_SUBMIT_STABLE
        | IORING_FEAT_RW_CUR_POS
        | IORING_FEAT_CUR_PERSONALITY
        | IORING_FEAT_FAST_POLL
        | IORING_FEAT_POLL_32BITS
        | IORING_FEAT_SQPOLL_NONFIXED
        | IORING_FEAT_EXT_ARG
        | IORING_FEAT_NATIVE_WORKERS
        | IORING_FEAT_RSRC_TAGS
        | IORING_FEAT_CQE_SKIP
        | IORING_FEAT_LINKED_FILE
        | IORING_FEAT_REG_REG_RING
        | IORING_FEAT_RECVSEND_BUNDLE
        | IORING_FEAT_MIN_TIMEOUT
        | IORING_FEAT_NO_IOWAIT;

    pub const IORING_SQ_NEED_WAKEUP: u32 = 1 << 0;
    pub const IORING_SQ_CQ_OVERFLOW: u32 = 1 << 1;
    pub const IORING_SQ_TASKRUN: u32 = 1 << 2;
    pub const IORING_CQ_EVENTFD_DISABLED: u32 = 1 << 0;

    pub const IORING_OFF_SQ_RING: u64 = 0;
    pub const IORING_OFF_CQ_RING: u64 = 0x800_0000;
    pub const IORING_OFF_SQES: u64 = 0x1000_0000;
    pub const IORING_OFF_PBUF_RING: u64 = 0x8000_0000;
    pub const IORING_OFF_PBUF_SHIFT: u64 = 16;
    pub const IORING_OFF_MMAP_MASK: u64 = 0xf800_0000;

    pub const IORING_MAX_ENTRIES: u32 = 32768;
    pub const IORING_MAX_CQ_ENTRIES: u32 = 2 * IORING_MAX_ENTRIES;

    pub const IOSQE_FIXED_FILE: u8 = 1 << 0;
    pub const IOSQE_IO_DRAIN: u8 = 1 << 1;
    pub const IOSQE_IO_LINK: u8 = 1 << 2;
    pub const IOSQE_IO_HARDLINK: u8 = 1 << 3;
    pub const IOSQE_ASYNC: u8 = 1 << 4;
    pub const IOSQE_BUFFER_SELECT: u8 = 1 << 5;
    pub const IOSQE_CQE_SKIP_SUCCESS: u8 = 1 << 6;
    pub const IOSQE_ALL: u8 = 0x7f;

    pub const IORING_CQE_F_BUFFER: u32 = 1 << 0;
    pub const IORING_CQE_F_MORE: u32 = 1 << 1;
    pub const IORING_CQE_F_SOCK_NONEMPTY: u32 = 1 << 2;
    pub const IORING_CQE_F_BUF_MORE: u32 = 1 << 4;
    /// A slot the reader steps over: what pads a 32-byte entry of a
    /// `CQE_MIXED` ring that would wrap to the ring's start.
    pub const IORING_CQE_F_SKIP: u32 = 1 << 5;
    /// A 32-byte entry of a `CQE_MIXED` ring: two slots.
    pub const IORING_CQE_F_32: u32 = 1 << 15;
    pub const IORING_CQE_BUFFER_SHIFT: u32 = 16;
}

use uapi::*;

/// `struct io_sqring_offsets` / `struct io_cqring_offsets`: ten 32-bit
/// words and a 64-bit one, 40 bytes.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct RingOffsets {
    pub head: u32,
    pub tail: u32,
    pub ring_mask: u32,
    pub ring_entries: u32,
    /// `flags` of the SQ ring; `overflow` of the CQ ring.
    pub a: u32,
    /// `dropped` of the SQ ring; `cqes` of the CQ ring.
    pub b: u32,
    /// `array` of the SQ ring; `flags` of the CQ ring.
    pub c: u32,
    pub resv1: u32,
    pub user_addr: u64,
}

/// `struct io_uring_params`, 120 bytes.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct IoUringParams {
    pub sq_entries: u32,
    pub cq_entries: u32,
    pub flags: u32,
    pub sq_thread_cpu: u32,
    pub sq_thread_idle: u32,
    pub features: u32,
    pub wq_fd: u32,
    pub resv: [u32; 3],
    pub sq_off: RingOffsets,
    pub cq_off: RingOffsets,
}

/// Where everything is in the rings region: the layout of Linux's
/// `struct io_rings` (each index on a cache line of its own), the CQEs from
/// byte 320, and the SQ index array after them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    pub sq_entries: u32,
    pub cq_entries: u32,
    pub sqe_size: usize,
    pub cqe_size: usize,
    /// `None` with `IORING_SETUP_NO_SQARRAY`: entry `i` is SQE `i`.
    pub sq_array: Option<usize>,
    pub rings_len: usize,
    pub sqes_len: usize,
}

pub const SQ_HEAD: usize = 0;
pub const SQ_TAIL: usize = 64;
pub const CQ_HEAD: usize = 128;
pub const CQ_TAIL: usize = 192;
pub const SQ_MASK: usize = 256;
pub const CQ_MASK: usize = 260;
pub const SQ_ENTRIES: usize = 264;
pub const CQ_ENTRIES: usize = 268;
pub const SQ_DROPPED: usize = 272;
pub const SQ_FLAGS: usize = 276;
pub const CQ_FLAGS: usize = 280;
pub const CQ_OVERFLOW: usize = 284;
pub const CQES: usize = 320;

impl Layout {
    /// The layout for rings of these sizes and these setup flags.
    pub fn new(sq_entries: u32, cq_entries: u32, flags: u32) -> Self {
        let sqe_size = if flags & IORING_SETUP_SQE128 != 0 {
            128
        } else {
            64
        };
        let cqe_size = if flags & IORING_SETUP_CQE32 != 0 {
            32
        } else {
            16
        };
        let cqes_end = CQES + cq_entries as usize * cqe_size;
        let (sq_array, rings_len) = if flags & IORING_SETUP_NO_SQARRAY != 0 {
            (None, cqes_end)
        } else {
            let at = (cqes_end + 63) & !63;
            (Some(at), at + sq_entries as usize * 4)
        };
        Layout {
            sq_entries,
            cq_entries,
            sqe_size,
            cqe_size,
            sq_array,
            rings_len,
            sqes_len: sq_entries as usize * sqe_size,
        }
    }

    /// The offsets `io_uring_setup` hands back.
    pub fn offsets(&self) -> (RingOffsets, RingOffsets) {
        let sq = RingOffsets {
            head: SQ_HEAD as u32,
            tail: SQ_TAIL as u32,
            ring_mask: SQ_MASK as u32,
            ring_entries: SQ_ENTRIES as u32,
            a: SQ_FLAGS as u32,
            b: SQ_DROPPED as u32,
            c: self.sq_array.unwrap_or(0) as u32,
            resv1: 0,
            user_addr: 0,
        };
        let cq = RingOffsets {
            head: CQ_HEAD as u32,
            tail: CQ_TAIL as u32,
            ring_mask: CQ_MASK as u32,
            ring_entries: CQ_ENTRIES as u32,
            a: CQ_OVERFLOW as u32,
            b: CQES as u32,
            c: CQ_FLAGS as u32,
            resv1: 0,
            user_addr: 0,
        };
        (sq, cq)
    }
}

/// Pages committed and pinned for as long as the ring lives, reached by the
/// kernel through the direct map and by the process through a mapping of
/// [`vmo`](Self::vmo).
pub struct RingMem {
    vmo: Option<Arc<VmObject>>,
    /// The process's own pages (`IORING_SETUP_NO_MMAP`), each pinned in its
    /// object at an offset.
    pins: Vec<(Arc<VmObject>, usize)>,
    pages: Vec<PhysAddr>,
    len: usize,
}

const PAGE: usize = 4096;

impl RingMem {
    /// `len` zero bytes. `ENOMEM` when the pages are not there.
    pub fn new(len: usize) -> LxResult<Self> {
        let n = len.div_ceil(PAGE).max(1);
        let vmo = VmObject::new_paged(n);
        vmo.commit(0, n * PAGE).map_err(|_| LxError::ENOMEM)?;
        vmo.pin(0, n * PAGE).map_err(|_| LxError::ENOMEM)?;
        let mut pages = Vec::new();
        pages.try_reserve_exact(n).map_err(|_| LxError::ENOMEM)?;
        for i in 0..n {
            match vmo.committed_paddr(i) {
                Some(p) => pages.push(p),
                None => {
                    let _ = vmo.unpin(0, n * PAGE);
                    return Err(LxError::ENOMEM);
                }
            }
        }
        vmo.set_share_on_fork();
        Ok(RingMem {
            vmo: Some(vmo),
            pins: Vec::new(),
            pages,
            len,
        })
    }

    /// `len` bytes of the process's memory at `addr`, page-aligned, its
    /// pages committed and pinned for as long as the region lives
    /// (`io_pin_pages`, for `IORING_SETUP_NO_MMAP` and the regions a
    /// process hands in). `EFAULT` for memory that is not mapped writable.
    pub fn from_user(
        vmar: &Arc<zircon_object::vm::VmAddressRegion>,
        addr: usize,
        len: usize,
    ) -> LxResult<Self> {
        if !addr.is_multiple_of(PAGE) {
            return Err(LxError::EINVAL);
        }
        if addr == 0 || len == 0 {
            return Err(LxError::EFAULT);
        }
        let n = len.div_ceil(PAGE);
        let mut mem = RingMem {
            vmo: None,
            pins: Vec::new(),
            pages: Vec::new(),
            len,
        };
        mem.pins.try_reserve_exact(n).map_err(|_| LxError::ENOMEM)?;
        mem.pages
            .try_reserve_exact(n)
            .map_err(|_| LxError::ENOMEM)?;
        for i in 0..n {
            let at = addr.checked_add(i * PAGE).ok_or(LxError::EFAULT)?;
            let (vmo, off, _, ceiling) = vmar
                .find_mapping(at)
                .and_then(|m| m.vmo_span(at))
                .ok_or(LxError::EFAULT)?;
            if !ceiling.contains(kernel_hal::MMUFlags::WRITE) {
                return Err(LxError::EFAULT);
            }
            let off = off & !(PAGE - 1);
            vmo.commit(off, PAGE).map_err(|_| LxError::ENOMEM)?;
            vmo.pin(off, PAGE).map_err(|_| LxError::ENOMEM)?;
            mem.pins.push((vmo.clone(), off));
            let pa = vmo.committed_paddr(off / PAGE).ok_or(LxError::EFAULT)?;
            mem.pages.push(pa);
        }
        Ok(mem)
    }

    /// The object a mapping of this region maps; `None` for the process's
    /// own memory, which is not mapped again.
    pub fn vmo(&self) -> Option<&Arc<VmObject>> {
        self.vmo.as_ref()
    }

    /// Bytes in the region (what a mapping may cover, rounded up to pages).
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether the region holds no bytes.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn ptr(&self, off: usize) -> *mut u8 {
        let va = kernel_hal::mem::phys_to_virt(self.pages[off / PAGE]);
        (va + off % PAGE) as *mut u8
    }

    /// The 32-bit word at `off`, which must be 4-aligned and in the region.
    pub fn word(&self, off: usize) -> &AtomicU32 {
        assert!(off.is_multiple_of(4) && off + 4 <= self.pages.len() * PAGE);
        // SAFETY: the page is pinned for the life of `self`, the word is
        // aligned and inside one page, and every access to it is atomic.
        unsafe { &*(self.ptr(off) as *const AtomicU32) }
    }

    /// Copy `buf.len()` bytes out from `off`.
    pub fn read(&self, mut off: usize, buf: &mut [u8]) {
        let mut done = 0;
        while done < buf.len() {
            let n = (PAGE - off % PAGE).min(buf.len() - done);
            // SAFETY: inside one pinned page of this region.
            unsafe { core::ptr::copy_nonoverlapping(self.ptr(off), buf[done..].as_mut_ptr(), n) };
            done += n;
            off += n;
        }
    }

    /// Copy `buf` in at `off`.
    pub fn write(&self, mut off: usize, buf: &[u8]) {
        let mut done = 0;
        while done < buf.len() {
            let n = (PAGE - off % PAGE).min(buf.len() - done);
            // SAFETY: inside one pinned page of this region.
            unsafe { core::ptr::copy_nonoverlapping(buf[done..].as_ptr(), self.ptr(off), n) };
            done += n;
            off += n;
        }
    }
}

impl Drop for RingMem {
    fn drop(&mut self) {
        if let Some(vmo) = &self.vmo {
            let _ = vmo.unpin(0, self.pages.len() * PAGE);
        }
        for (vmo, off) in self.pins.drain(..) {
            let _ = vmo.unpin(off, PAGE);
        }
    }
}

/// A generation counter tasks can wait on: every [`notify`](Self::notify)
/// moves it and wakes whoever waits for it to move.
#[derive(Default)]
pub struct Notify {
    gen: AtomicU64,
    wakers: Mutex<Vec<Waker>>,
}

impl Notify {
    pub fn gen(&self) -> u64 {
        self.gen.load(Ordering::Acquire)
    }

    pub fn notify(&self) {
        self.gen.fetch_add(1, Ordering::AcqRel);
        let wakers = core::mem::take(&mut *self.wakers.lock());
        for w in wakers {
            w.wake();
        }
    }

    /// Park `waker` for the next notify. Returns whether one came since
    /// `seen` (and then nothing is parked).
    pub fn register(&self, seen: u64, waker: &Waker) -> bool {
        if self.gen() != seen {
            return true;
        }
        {
            let mut ws = self.wakers.lock();
            if !ws.iter().any(|w| w.will_wake(waker)) {
                ws.push(waker.clone());
            }
        }
        self.gen() != seen
    }

    /// Resolves once the counter is past `seen`.
    pub fn changed(&self, seen: u64) -> NotifyFuture<'_> {
        NotifyFuture { n: self, seen }
    }
}

pub struct NotifyFuture<'a> {
    n: &'a Notify,
    seen: u64,
}

impl Future for NotifyFuture<'_> {
    type Output = ();
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.n.register(self.seen, cx.waker()) {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
}

/// One completion: `struct io_uring_cqe`, and the 16 more bytes of a
/// `CQE32` ring.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Cqe {
    pub user_data: u64,
    pub res: i32,
    pub flags: u32,
    pub big: [u64; 2],
}

/// A submission entry as the process wrote it, copied out of the ring
/// (`IORING_FEAT_SUBMIT_STABLE`). The accessors name the union members of
/// `struct io_uring_sqe` by the offsets they live at.
#[derive(Clone, Copy)]
pub struct Sqe(pub [u8; 128]);

/// The 128-byte ops (`io_issue_def.is_128`): `IORING_OP_NOP128` and
/// `IORING_OP_URING_CMD128`.
pub fn is_128_op(opcode: u8) -> bool {
    matches!(opcode, 63 | 64)
}

impl core::fmt::Debug for Sqe {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "Sqe{{op={} flags={:#x} fd={} off={:#x} addr={:#x} len={} opf={:#x} ud={:#x}}}",
            self.opcode(),
            self.flags(),
            self.fd(),
            self.off(),
            self.addr(),
            self.len(),
            self.op_flags(),
            self.user_data()
        )
    }
}

impl Sqe {
    fn u16_at(&self, at: usize) -> u16 {
        u16::from_le_bytes([self.0[at], self.0[at + 1]])
    }
    fn u32_at(&self, at: usize) -> u32 {
        u32::from_le_bytes(<[u8; 4]>::try_from(&self.0[at..at + 4]).unwrap())
    }
    fn u64_at(&self, at: usize) -> u64 {
        u64::from_le_bytes(<[u8; 8]>::try_from(&self.0[at..at + 8]).unwrap())
    }
    pub fn opcode(&self) -> u8 {
        self.0[0]
    }
    pub fn flags(&self) -> u8 {
        self.0[1]
    }
    pub fn ioprio(&self) -> u16 {
        self.u16_at(2)
    }
    pub fn fd(&self) -> i32 {
        self.u32_at(4) as i32
    }
    /// `off` / `addr2` / `cmd_op`.
    pub fn off(&self) -> u64 {
        self.u64_at(8)
    }
    /// `addr` / `splice_off_in`.
    pub fn addr(&self) -> u64 {
        self.u64_at(16)
    }
    pub fn len(&self) -> u32 {
        self.u32_at(24)
    }
    /// Whether `len` is 0.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// `rw_flags`, `fsync_flags`, `poll32_events`, `timeout_flags`, ...
    pub fn op_flags(&self) -> u32 {
        self.u32_at(28)
    }
    pub fn user_data(&self) -> u64 {
        self.u64_at(32)
    }
    /// `buf_index` / `buf_group`.
    pub fn buf_index(&self) -> u16 {
        self.u16_at(40)
    }
    pub fn personality(&self) -> u16 {
        self.u16_at(42)
    }
    /// `splice_fd_in` / `file_index` / `optlen` / (`addr_len`, pad).
    pub fn splice_fd_in(&self) -> i32 {
        self.u32_at(44) as i32
    }
    pub fn file_index(&self) -> u32 {
        self.u32_at(44)
    }
    pub fn addr_len(&self) -> u16 {
        self.u16_at(44)
    }
    pub fn addr3(&self) -> u64 {
        self.u64_at(48)
    }
    pub fn pad2(&self) -> u64 {
        self.u64_at(56)
    }
    /// The `cmd` area of a 128-byte entry, or `addr3`/`pad2` of a short one.
    pub fn tail(&self) -> &[u8] {
        &self.0[48..]
    }
}

/// A request that is still running, as `IORING_OP_ASYNC_CANCEL`,
/// `IORING_OP_POLL_REMOVE` and `IORING_OP_TIMEOUT_REMOVE` find it.
pub struct Inflight {
    pub user_data: AtomicU64,
    pub opcode: u8,
    /// Its descriptor, `-1` for none; `fixed` when it is a registered one.
    pub fd: i32,
    pub fixed: bool,
    /// What the request completes with once cancelled (`0` while it is not):
    /// `-ECANCELED`, or [`SILENT`] for a request a poll or timeout update
    /// replaced, which posts nothing.
    pub cancelled: AtomicI32,
    /// Fires when the request is cancelled or updated.
    pub notify: Notify,
    /// A pending update: new values for a poll (`events`, `user_data`) or a
    /// timeout (`timespec` words and flags).
    pub update: Mutex<Option<[u64; 4]>>,
    /// The order it was submitted in, for `IOSQE_IO_DRAIN`.
    pub seq: u64,
    /// The worker has started it, or it is over: see [`Inflight::arm`].
    pub armed: AtomicBool,
    /// It is being carried out on a worker and cannot be taken off a queue
    /// (a copy under way): a cancel asks it to stop and answers `-EALREADY`.
    pub running: AtomicBool,
    /// The process that submitted it.
    pub owner: u64,
    /// It was sent to the workers by `IOSQE_ASYNC` (Linux's io-wq), and not
    /// waiting on a poll: a cancel of it is not immediate.
    pub forced_async: bool,
    /// A plain TIMEOUT's deadline (nanoseconds of the kernel clock), 0 for
    /// anything else: it still fires once its process is gone.
    pub deadline: AtomicU64,
}

/// [`Inflight::cancelled`] for a request that ends without a completion.
pub const SILENT: i32 = i32::MIN;
/// [`Inflight::cancelled`] for a request whose completion something else
/// already posted (a poll of a ring, completed where that ring posted).
pub const POSTED: i32 = i32::MIN + 1;

/// What runs each time a ring posts a completion: a poll of that ring's
/// descriptor, which completes in the poster's context, as Linux's
/// `io_poll_wake` does. It answers whether it is done.
pub type Watcher = Arc<dyn Fn() -> bool + Send + Sync>;

/// What a deferred multishot poll completion reports when it reaches the CQ:
/// the file's readiness then (`io_poll_check_events` runs `vfs_poll` in the
/// task work), 0 for nothing to report.
pub type Refresh = Arc<dyn Fn() -> u32 + Send + Sync>;

/// Per CPU: how deep it is in a ring's wakeup of what waits on it (its
/// eventfd, its watchers). What that wakes, directly or through an epoll,
/// knows the ring woke it (`EPOLL_URING_WAKE`). The wakeups run with no
/// await in between, so nothing else runs on that CPU meanwhile.
static URING_WAKING: [AtomicU32; 64] = [const { AtomicU32::new(0) }; 64];

struct Waking(usize);

impl Waking {
    fn enter() -> Self {
        let cpu = kernel_hal::cpu::cpu_id() as usize % URING_WAKING.len();
        URING_WAKING[cpu].fetch_add(1, Ordering::AcqRel);
        Waking(cpu)
    }
}

impl Drop for Waking {
    fn drop(&mut self) {
        URING_WAKING[self.0].fetch_sub(1, Ordering::AcqRel);
    }
}

/// Whether this CPU is inside a ring's wakeup (`EPOLL_URING_WAKE` in the
/// key of the wakeup being handled).
pub fn uring_waking() -> bool {
    URING_WAKING[kernel_hal::cpu::cpu_id() as usize % URING_WAKING.len()].load(Ordering::Acquire)
        != 0
}

impl Inflight {
    /// What a request that must be in place when its submission returns (a
    /// futex wait, which checks the word then) waits for on the submitter.
    pub fn arm(&self) {
        if !self.armed.swap(true, Ordering::AcqRel) {
            self.notify.notify();
        }
    }
    pub fn cancel(&self, res: i32) -> bool {
        let won = self
            .cancelled
            .compare_exchange(0, res, Ordering::AcqRel, Ordering::Acquire)
            .is_ok();
        self.notify.notify();
        won
    }
    pub fn is_cancelled(&self) -> Option<i32> {
        match self.cancelled.load(Ordering::Acquire) {
            0 => None,
            r => Some(r),
        }
    }
}

/// What a worker of one process runs, in the order it was handed over.
/// Opaque here: the request type is `linux-syscall`'s.
pub type Job = Box<dyn Any + Send>;

/// The worker a process has on a ring (`io-wq`): a thread of that process
/// that carries out the requests which have to wait.
#[derive(Default)]
pub struct Worker {
    pub queue: Mutex<VecDeque<Job>>,
    pub notify: Notify,
    /// Whether its thread is alive; a worker that finds nothing to do for a
    /// while ends, and the next request that needs one starts another.
    pub alive: AtomicBool,
    /// The id of its thread, for tests and `/proc`.
    pub tid: AtomicU64,
    /// Submissions of several requests in progress: the worker takes what
    /// they hand over only once each is done, so that the requests of one
    /// `io_uring_enter` start together and in order, as Linux's task work
    /// runs them.
    pub hold: AtomicU32,
}

/// A registered buffer (`IORING_REGISTER_BUFFERS`): a range of the process's
/// memory the `*_FIXED` operations must stay inside.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FixedBuf {
    pub addr: u64,
    pub len: u64,
}

/// Where a buffer ring (`IORING_REGISTER_PBUF_RING`) lives: pages the
/// kernel made for the process to map (`IOU_PBUF_RING_MMAP`), or the
/// process's own memory at an address.
pub enum BufMem {
    Kernel(RingMem),
    User(u64),
}

/// A ring of provided buffers: `entries` `struct io_uring_buf` the process
/// fills, the tail it moves in the `resv` of the first, and the head the
/// kernel moves as it takes them.
pub struct BufRing {
    pub entries: u32,
    pub head: u16,
    /// `IOU_PBUF_RING_INC`: a buffer is used up a piece at a time.
    pub inc: bool,
    /// With `inc`: a use takes its length rounded up to this, and a rest
    /// shorter than `min_left` is let go.
    pub inc_align: u32,
    pub min_left: u32,
    pub mem: BufMem,
}

impl BufRing {
    fn at(&self, off: usize, n: usize) -> LxResult<[u8; 16]> {
        let mut b = [0u8; 16];
        match &self.mem {
            BufMem::Kernel(m) => m.read(off, &mut b[..n]),
            BufMem::User(a) => {
                let v = kernel_hal::user::UserInPtr::<u8>::from(*a as usize + off)
                    .read_array(n)
                    .map_err(|_| LxError::EFAULT)?;
                b[..n].copy_from_slice(&v);
            }
        }
        Ok(b)
    }

    /// The tail the process published.
    pub fn tail(&self) -> LxResult<u16> {
        let b = self.at(14, 2)?;
        Ok(u16::from_ne_bytes([b[0], b[1]]))
    }

    /// Entry `idx` (taken modulo the size): address, length and buffer id.
    pub fn get(&self, idx: u16) -> LxResult<(u64, u32, u16)> {
        let off = (idx as u32 & (self.entries - 1)) as usize * 16;
        let b = self.at(off, 16)?;
        let addr = u64::from_ne_bytes(<[u8; 8]>::try_from(&b[0..8]).unwrap());
        let len = u32::from_ne_bytes(<[u8; 4]>::try_from(&b[8..12]).unwrap());
        let bid = u16::from_ne_bytes([b[12], b[13]]);
        Ok((addr, len, bid))
    }

    /// Write back what is left of entry `idx` (`IOU_PBUF_RING_INC`).
    pub fn set(&self, idx: u16, addr: u64, len: u32) -> LxResult<()> {
        let off = (idx as u32 & (self.entries - 1)) as usize * 16;
        let mut b = [0u8; 12];
        b[0..8].copy_from_slice(&addr.to_ne_bytes());
        b[8..12].copy_from_slice(&len.to_ne_bytes());
        match &self.mem {
            BufMem::Kernel(m) => m.write(off, &b),
            BufMem::User(a) => kernel_hal::user::UserOutPtr::<u8>::from(*a as usize + off)
                .write_array(&b)
                .map_err(|_| LxError::EFAULT)?,
        }
        Ok(())
    }
}

/// One buffer handed to the kernel with `IORING_OP_PROVIDE_BUFFERS`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProvidedBuf {
    pub addr: u64,
    pub len: u32,
    pub bid: u16,
}

/// `IORING_REGISTER_RESTRICTIONS`: what a disabled ring will allow once it
/// is enabled.
#[derive(Debug, Clone)]
pub struct Restrictions {
    pub register_op: [bool; 256],
    pub sqe_op: [bool; 256],
    pub sqe_flags_allowed: u8,
    pub sqe_flags_required: u8,
    /// SQEs are restricted (`IO_RING_F_OP_RESTRICTED`).
    pub op_registered: bool,
    /// Registrations are (`IO_RING_F_REG_RESTRICTED`).
    pub reg_registered: bool,
    /// From the task (`IO_RING_F_RESTRICT_INHERITED`): they hold while the
    /// ring is still disabled too.
    pub inherited: bool,
    /// `IORING_REGISTER_BPF_FILTER`: the filters of each opcode; empty
    /// until one is registered. A copy shares the programs, and what is
    /// added to one copy (a child's, a ring's) is not in the others
    /// (`io_bpf_filter_cow`).
    pub bpf: Vec<OpFilter>,
}

/// The classic-BPF filters of one opcode, newest first, and whether
/// `IO_URING_BPF_FILTER_DENY_REST` closed it (`dummy_filter`), which still
/// denies after any filter put on it later.
#[derive(Debug, Clone, Default)]
pub struct OpFilter {
    pub progs: Vec<Arc<[crate::seccomp::Insn]>>,
    pub deny: bool,
}

impl Default for Restrictions {
    fn default() -> Self {
        Restrictions {
            register_op: [false; 256],
            sqe_op: [false; 256],
            sqe_flags_allowed: 0,
            sqe_flags_required: 0,
            op_registered: false,
            reg_registered: false,
            inherited: false,
            bpf: Vec::new(),
        }
    }
}

/// The kernel's side of the completion ring.
#[derive(Default)]
struct CqState {
    /// Where the next CQE goes: the kernel owns the tail.
    tail: u32,
    /// What did not fit (`IORING_FEAT_NODROP`), in order.
    overflow: VecDeque<Cqe>,
}

/// One io_uring.
/// Most completions a ring keeps past a full CQ (`IORING_FEAT_NODROP`).
/// Linux keeps them while its allocations succeed; here a program that
/// never reaps cannot take the kernel heap with it: past this many the
/// rest are counted in the CQ's overflow word, as a failed allocation is.
pub const OVERFLOW_MAX: usize = 1 << 16;

/// A registered resource's tag (`io_rsrc_node`): its completion is posted
/// when the last holder lets go, the table slot or a request that runs on
/// the resource.
pub struct RsrcTag {
    ring: alloc::sync::Weak<Ring>,
    tag: u64,
}

impl Drop for RsrcTag {
    fn drop(&mut self) {
        if let Some(r) = self.ring.upgrade() {
            if r.closed.load(Ordering::Acquire) {
                return;
            }
            let cqe = Cqe {
                user_data: self.tag,
                res: 0,
                flags: 0,
                big: [0; 2],
            };
            r.post(cqe, false, false);
        }
    }
}

/// The tags of a table, by slot.
pub type Tags = Mutex<Vec<Option<Arc<RsrcTag>>>>;

/// A ring's shared memory: the rings and the SQEs, and their layout.
pub struct Regions {
    pub layout: Layout,
    pub rings: RingMem,
    pub sqes: RingMem,
}

impl Regions {
    fn new(layout: Layout, rings: RingMem, sqes: RingMem) -> Self {
        rings
            .word(SQ_MASK)
            .store(layout.sq_entries - 1, Ordering::Relaxed);
        rings
            .word(CQ_MASK)
            .store(layout.cq_entries - 1, Ordering::Relaxed);
        rings
            .word(SQ_ENTRIES)
            .store(layout.sq_entries, Ordering::Relaxed);
        rings
            .word(CQ_ENTRIES)
            .store(layout.cq_entries, Ordering::Relaxed);
        Regions {
            layout,
            rings,
            sqes,
        }
    }
}

/// A word of the regions in use, which keeps them while it is looked at.
pub struct Word {
    regs: Arc<Regions>,
    off: usize,
}

impl core::ops::Deref for Word {
    type Target = AtomicU32;
    fn deref(&self) -> &AtomicU32 {
        self.regs.rings.word(self.off)
    }
}

pub struct Ring {
    /// The setup flags.
    pub flags: u32,
    pub sq_thread_idle_ms: u32,
    /// The regions in use: `IORING_REGISTER_RESIZE_RINGS` moves to new
    /// ones, and the old go once nobody looks at them (a process that
    /// still maps them keeps their pages through its mapping). Kept for
    /// as long as the ring, a resize in a loop pinned pages without end.
    regs: Mutex<Arc<Regions>>,
    /// The kernel's copy of the SQ head: the next entry to take.
    sq_head: Mutex<u32>,
    cq: Mutex<CqState>,
    /// CQEs posted by anything but a timeout (Linux's `cached_cq_tail -
    /// cq_timeouts`), which an `IORING_OP_TIMEOUT` with a count waits on.
    pub completions: AtomicU64,
    /// Timeout requests that fired, which end a wait for completions.
    pub cq_timeouts: AtomicU64,
    /// Every completion posted, and every request that ends.
    pub posted: Notify,
    /// The SQ side moved: an SQPOLL thread to wake, a submitter waiting for
    /// room (`IORING_ENTER_SQ_WAIT`).
    pub sq_moved: Notify,
    /// The SQPOLL thread is submitting what it took (`IORING_REGISTER_RESIZE_RINGS`
    /// waits for it, as Linux parks that thread).
    pub sq_busy: AtomicBool,
    pub eventfd: Mutex<Option<(Arc<EventFd>, bool)>>,
    pub files: Mutex<Vec<Option<Arc<dyn FileLike>>>>,
    /// `IORING_REGISTER_FILE_ALLOC_RANGE`: where `IORING_FILE_INDEX_ALLOC`
    /// looks for a free slot.
    pub file_alloc: Mutex<(u32, u32)>,
    pub buffers: Mutex<Vec<FixedBuf>>,
    /// The tags of the registered files and buffers, by slot (0: none): a
    /// tagged resource posts a completion with its tag once it leaves its
    /// slot (`io_rsrc_node` tags).
    pub file_tags: Tags,
    /// `IORING_SETUP_DEFER_TASKRUN`: completions of work that finished away
    /// from the submitter, which reach the CQ only when the submitter asks
    /// for completions (`io_run_local_work`), with whether each is a
    /// TIMEOUT's.
    /// A poll's is [`Refresh`]ed when it reaches the CQ.
    pub deferred: Mutex<VecDeque<(Cqe, bool, Option<Refresh>)>>,
    /// A [`post_quiet`](Self::post_quiet) is owed its eventfd signal.
    pub quiet_pending: AtomicBool,
    pub quiet_signal: AtomicBool,
    signaling: AtomicBool,
    pub buf_tags: Tags,
    pub provided: Mutex<BTreeMap<u16, VecDeque<ProvidedBuf>>>,
    /// The buffer rings, by group.
    pub buf_rings: Mutex<BTreeMap<u16, BufRing>>,
    pub personalities: Mutex<BTreeMap<u16, crate::process::SavedCreds>>,
    pub restrictions: Mutex<Option<Restrictions>>,
    /// The parameter region (`IORING_REGISTER_MEM_REGION`), in the process's
    /// memory: its address and size, and whether it holds the registered
    /// wait arguments (`IORING_MEM_REGION_REG_WAIT_ARG`).
    pub param_region: Mutex<Option<(usize, usize, bool)>>,
    pub enabled: AtomicBool,
    /// `IORING_SETUP_SINGLE_ISSUER`: the one thread that may submit
    /// (`submitter_task`), 0 until it is known.
    pub submitter: AtomicU64,
    pub next_seq: AtomicU64,
    pub inflight: Mutex<BTreeMap<u64, Arc<Inflight>>>,
    /// Requests deferred behind an `IOSQE_IO_DRAIN` one, oldest first.
    pub drain: Mutex<VecDeque<Job>>,
    /// The files a hashed request (`io_wq_hash_work`: a copy into a regular
    /// file) is running on: one at a time for each, the rest queued, and
    /// `hash_free` told when one ends.
    pub hashed: Mutex<alloc::collections::BTreeSet<usize>>,
    pub hash_free: Notify,
    /// A drain inside a link drains the request after that link too.
    pub drain_next: AtomicBool,
    pub workers: Mutex<BTreeMap<u64, Arc<Worker>>>,
    pub iowq_max: Mutex<[u32; 2]>,
    /// `IORING_REGISTER_IOWQ_AFF`: the CPUs its workers run on (0: any).
    pub iowq_aff: AtomicU64,
    /// `IORING_SETUP_SQ_AFF`: the SQPOLL thread's CPUs (0: any).
    pub sq_aff: AtomicU64,
    /// The SQPOLL thread's: whether it is alive and the id of its process.
    pub sqpoll: Mutex<Option<u64>>,
    pub closed: AtomicBool,
    watchers: Mutex<Vec<(u64, Watcher)>>,
    watching: AtomicBool,
    watch_again: AtomicBool,
    next_watch: AtomicU64,
}

impl Ring {
    /// A ring with `layout`, its regions zeroed and its constant words in.
    pub fn new(layout: Layout, flags: u32, sq_thread_idle_ms: u32) -> LxResult<Arc<Self>> {
        Self::new_in(layout, flags, sq_thread_idle_ms, None)
    }

    /// [`new`](Self::new), the rings and the SQEs in the process's own
    /// memory at `user` (`(rings, sqes)` addresses) for
    /// `IORING_SETUP_NO_MMAP`.
    pub fn new_in(
        layout: Layout,
        flags: u32,
        sq_thread_idle_ms: u32,
        user: Option<(&Arc<zircon_object::vm::VmAddressRegion>, usize, usize)>,
    ) -> LxResult<Arc<Self>> {
        let (rings, sqes) = match user {
            Some((vmar, r, q)) => {
                let rings = RingMem::from_user(vmar, r, layout.rings_len)?;
                let sqes = RingMem::from_user(vmar, q, layout.sqes_len)?;
                // The kernel's words start from zero, as in its own pages.
                rings.write(0, &alloc::vec![0u8; CQES]);
                (rings, sqes)
            }
            None => (
                RingMem::new(layout.rings_len)?,
                RingMem::new(layout.sqes_len)?,
            ),
        };
        let first = Arc::new(Regions::new(layout, rings, sqes));
        Ok(Arc::new(Ring {
            flags,
            sq_thread_idle_ms,
            regs: Mutex::new(first),
            sq_head: Mutex::new(0),
            cq: Mutex::new(CqState::default()),
            completions: AtomicU64::new(0),
            cq_timeouts: AtomicU64::new(0),
            posted: Notify::default(),
            sq_moved: Notify::default(),
            sq_busy: AtomicBool::new(false),
            eventfd: Mutex::new(None),
            files: Mutex::new(Vec::new()),
            file_alloc: Mutex::new((0, 0)),
            buffers: Mutex::new(Vec::new()),
            file_tags: Mutex::new(Vec::new()),
            deferred: Mutex::new(VecDeque::new()),
            quiet_pending: AtomicBool::new(false),
            quiet_signal: AtomicBool::new(false),
            signaling: AtomicBool::new(false),
            buf_tags: Mutex::new(Vec::new()),
            provided: Mutex::new(BTreeMap::new()),
            buf_rings: Mutex::new(BTreeMap::new()),
            personalities: Mutex::new(BTreeMap::new()),
            restrictions: Mutex::new(None),
            param_region: Mutex::new(None),
            enabled: AtomicBool::new(flags & IORING_SETUP_R_DISABLED == 0),
            submitter: AtomicU64::new(0),
            next_seq: AtomicU64::new(1),
            inflight: Mutex::new(BTreeMap::new()),
            drain: Mutex::new(VecDeque::new()),
            hashed: Mutex::new(alloc::collections::BTreeSet::new()),
            hash_free: Notify::default(),
            drain_next: AtomicBool::new(false),
            workers: Mutex::new(BTreeMap::new()),
            iowq_max: Mutex::new([0, 0]),
            iowq_aff: AtomicU64::new(0),
            sq_aff: AtomicU64::new(0),
            sqpoll: Mutex::new(None),
            closed: AtomicBool::new(false),
            watchers: Mutex::new(Vec::new()),
            watching: AtomicBool::new(false),
            watch_again: AtomicBool::new(false),
            next_watch: AtomicU64::new(1),
        }))
    }

    pub fn word(&self, off: usize) -> Word {
        Word {
            regs: self.regs(),
            off,
        }
    }

    /// The regions in use.
    pub fn regs(&self) -> Arc<Regions> {
        self.regs.lock().clone()
    }

    /// How many regions the ring holds alive, the ones in use included
    /// (for the tests: old ones go with the last look at them).
    pub fn regions_alive(&self) -> usize {
        Arc::strong_count(&self.regs.lock())
    }

    /// The layout in use.
    pub fn layout(&self) -> Layout {
        self.regs().layout
    }

    /// `IORING_REGISTER_RESIZE_RINGS`: new regions with `layout`, the
    /// entries waiting in the SQ and the CQ copied over, and the ring's
    /// words; `EOVERFLOW` when they do not fit (`io_register_resize_rings`).
    pub fn resize(&self, layout: Layout) -> LxResult<()> {
        let new = Regions::new(
            layout,
            RingMem::new(layout.rings_len)?,
            RingMem::new(layout.sqes_len)?,
        );
        let head = self.sq_head.lock();
        let cq = self.cq.lock();
        let old = self.regs();
        let ol = old.layout;
        let sq_tail = old.rings.word(SQ_TAIL).load(Ordering::Acquire);
        if sq_tail.wrapping_sub(*head) > layout.sq_entries {
            return Err(LxError::EOVERFLOW);
        }
        let cq_head = old.rings.word(CQ_HEAD).load(Ordering::Acquire);
        if cq.tail.wrapping_sub(cq_head) > layout.cq_entries {
            return Err(LxError::EOVERFLOW);
        }
        let mut sqe = [0u8; 128];
        let mut i = *head;
        while i != sq_tail {
            let slot = i & (ol.sq_entries - 1);
            let idx = match ol.sq_array {
                Some(arr) => old
                    .rings
                    .word(arr + slot as usize * 4)
                    .load(Ordering::Relaxed),
                None => slot,
            };
            let to = i & (layout.sq_entries - 1);
            if idx < ol.sq_entries {
                old.sqes
                    .read(idx as usize * ol.sqe_size, &mut sqe[..ol.sqe_size]);
                new.sqes
                    .write(to as usize * layout.sqe_size, &sqe[..ol.sqe_size]);
            }
            if let Some(arr) = layout.sq_array {
                new.rings
                    .word(arr + to as usize * 4)
                    .store(to, Ordering::Relaxed);
            }
            i = i.wrapping_add(1);
        }
        let mut cqe = [0u8; 32];
        let mut i = cq_head;
        while i != cq.tail {
            let from = CQES + (i & (ol.cq_entries - 1)) as usize * ol.cqe_size;
            let to = CQES + (i & (layout.cq_entries - 1)) as usize * layout.cqe_size;
            old.rings.read(from, &mut cqe[..ol.cqe_size]);
            new.rings.write(to, &cqe[..ol.cqe_size]);
            i = i.wrapping_add(1);
        }
        for w in [SQ_DROPPED, SQ_FLAGS, CQ_FLAGS, CQ_OVERFLOW] {
            new.rings
                .word(w)
                .store(old.rings.word(w).load(Ordering::Acquire), Ordering::Release);
        }
        new.rings.word(SQ_HEAD).store(*head, Ordering::Release);
        new.rings.word(SQ_TAIL).store(sq_tail, Ordering::Release);
        new.rings.word(CQ_HEAD).store(cq_head, Ordering::Release);
        new.rings.word(CQ_TAIL).store(cq.tail, Ordering::Release);
        let old_regs = core::mem::replace(&mut *self.regs.lock(), Arc::new(new));
        drop(cq);
        drop(head);
        // Dropped with no lock held: the last look at the old regions may
        // be this one, and its pages are unpinned.
        drop(old);
        drop(old_regs);
        Ok(())
    }

    /// Set or clear bits of the SQ ring's `flags` word.
    pub fn sq_flags(&self, set: u32, clear: u32) {
        let w = self.word(SQ_FLAGS);
        if set != 0 {
            w.fetch_or(set, Ordering::AcqRel);
        }
        if clear != 0 {
            w.fetch_and(!clear, Ordering::AcqRel);
        }
    }

    /// Entries the process has put in the SQ and the kernel not taken yet.
    pub fn sq_pending(&self) -> u32 {
        let tail = self.word(SQ_TAIL).load(Ordering::Acquire);
        tail.wrapping_sub(*self.sq_head.lock())
    }

    /// Take up to `max` submissions off the SQ, in order. An index past the
    /// SQ array is dropped and counted in `dropped`, as Linux does.
    pub fn take_sqes(&self, max: u32) -> Vec<Sqe> {
        self.take_sqes_at(max).into_iter().map(|(_, s)| s).collect()
    }

    /// [`take_sqes`](Self::take_sqes), each entry with the SQ head just past
    /// it, for [`rewind_sq`](Self::rewind_sq).
    pub fn take_sqes_at(&self, max: u32) -> Vec<(u32, Sqe)> {
        let mut head = self.sq_head.lock();
        let g = self.regs();
        let rewind = self.flags & IORING_SETUP_SQ_REWIND != 0;
        if rewind {
            *head = 0;
        }
        let n = if rewind {
            max.min(g.layout.sq_entries)
        } else {
            let tail = self.word(SQ_TAIL).load(Ordering::Acquire);
            tail.wrapping_sub(*head).min(max).min(g.layout.sq_entries)
        };
        let mut out = Vec::with_capacity(n as usize);
        let mask = g.layout.sq_entries - 1;
        let mut taken = 0;
        while taken < n {
            taken += 1;
            let slot = *head & mask;
            let idx = match g.layout.sq_array {
                Some(arr) => g
                    .rings
                    .word(arr + slot as usize * 4)
                    .load(Ordering::Relaxed),
                None => slot,
            };
            *head = head.wrapping_add(1);
            if idx >= g.layout.sq_entries {
                self.word(SQ_DROPPED).fetch_add(1, Ordering::AcqRel);
                continue;
            }
            let mut sqe = Sqe([0; 128]);
            let size = g.layout.sqe_size;
            g.sqes.read(idx as usize * size, &mut sqe.0[..size]);
            if size == 64 && is_128_op(sqe.opcode()) {
                // `io_init_req`: two slots in a row, and two entries of the
                // submission. One that cannot have them fails with
                // `-EINVAL` (an opcode no kernel has) and takes one entry.
                if self.flags & IORING_SETUP_SQE_MIXED == 0
                    || idx >= g.layout.sq_entries - 1
                    || taken >= n
                {
                    sqe.0[0] = u8::MAX;
                } else {
                    g.sqes.read((idx as usize + 1) * size, &mut sqe.0[64..]);
                    *head = head.wrapping_add(1);
                    taken += 1;
                }
            }
            out.push((*head, sqe));
        }
        if rewind {
            *head = 0;
        } else {
            self.word(SQ_HEAD).store(*head, Ordering::Release);
        }
        drop(head);
        if n > 0 {
            self.sq_moved.notify();
        }
        out
    }

    /// A submission stopped early: the entries past `to` stay in the SQ
    /// for the next one (`io_submit_sqes` consumes only what it
    /// submitted), unless another submission took entries meanwhile.
    pub fn rewind_sq(&self, from: u32, to: u32) {
        let mut head = self.sq_head.lock();
        if *head == from && from != to {
            *head = to;
            self.word(SQ_HEAD).store(to, Ordering::Release);
            self.sq_moved.notify();
        }
    }

    /// CQEs the process has not reaped, overflowed ones included.
    pub fn cq_ready(&self) -> u32 {
        let cq = self.cq.lock();
        let head = self.word(CQ_HEAD).load(Ordering::Acquire);
        cq.tail.wrapping_sub(head) + cq.overflow.len() as u32
    }

    fn write_cqe(&self, cq: &mut CqState, cqe: &Cqe) -> bool {
        let head = self.word(CQ_HEAD).load(Ordering::Acquire);
        let g = self.regs();
        let n = g.layout.cq_entries;
        if self.flags & IORING_SETUP_CQE_MIXED != 0 && cqe.flags & IORING_CQE_F_32 != 0 {
            // Two slots, never split by the ring's end: a last slot is
            // padded with a skipped entry first (`io_get_cqe_overflow`).
            // The pad goes in whenever its slot is free, even if the entry
            // itself then overflows: the next one starts at slot 0.
            if cq.tail & (n - 1) == n - 1 && cq.tail.wrapping_sub(head) < n {
                let at = CQES + (cq.tail & (n - 1)) as usize * 16;
                let mut raw = [0u8; 16];
                raw[12..16].copy_from_slice(&IORING_CQE_F_SKIP.to_le_bytes());
                g.rings.write(at, &raw);
                cq.tail = cq.tail.wrapping_add(1);
                self.word(CQ_TAIL).store(cq.tail, Ordering::Release);
            }
            if cq.tail & (n - 1) == n - 1 || cq.tail.wrapping_sub(head) + 2 > n {
                return false;
            }
            let at = CQES + (cq.tail & (n - 1)) as usize * 16;
            let mut raw = [0u8; 32];
            raw[0..8].copy_from_slice(&cqe.user_data.to_le_bytes());
            raw[8..12].copy_from_slice(&cqe.res.to_le_bytes());
            raw[12..16].copy_from_slice(&cqe.flags.to_le_bytes());
            raw[16..24].copy_from_slice(&cqe.big[0].to_le_bytes());
            raw[24..32].copy_from_slice(&cqe.big[1].to_le_bytes());
            g.rings.write(at, &raw);
            cq.tail = cq.tail.wrapping_add(2);
            self.word(CQ_TAIL).store(cq.tail, Ordering::Release);
            return true;
        }
        if cq.tail.wrapping_sub(head) >= n {
            return false;
        }
        let at = CQES + (cq.tail & (g.layout.cq_entries - 1)) as usize * g.layout.cqe_size;
        let mut raw = [0u8; 32];
        raw[0..8].copy_from_slice(&cqe.user_data.to_le_bytes());
        raw[8..12].copy_from_slice(&cqe.res.to_le_bytes());
        raw[12..16].copy_from_slice(&cqe.flags.to_le_bytes());
        raw[16..24].copy_from_slice(&cqe.big[0].to_le_bytes());
        raw[24..32].copy_from_slice(&cqe.big[1].to_le_bytes());
        g.rings.write(at, &raw[..g.layout.cqe_size]);
        cq.tail = cq.tail.wrapping_add(1);
        self.word(CQ_TAIL).store(cq.tail, Ordering::Release);
        true
    }

    /// Move what overflowed into the CQ, as much as fits now. Returns
    /// whether anything moved.
    pub fn flush_overflow(&self) -> bool {
        let mut cq = self.cq.lock();
        let mut moved = false;
        while let Some(c) = cq.overflow.front().copied() {
            if !self.write_cqe(&mut cq, &c) {
                break;
            }
            cq.overflow.pop_front();
            moved = true;
        }
        if cq.overflow.is_empty() {
            self.sq_flags(0, IORING_SQ_CQ_OVERFLOW);
        }
        moved
    }

    /// Post one completion. `timeout` for a timeout's own, which a counting
    /// timeout does not count; `async_` for one that did not complete inline
    /// (what `IORING_REGISTER_EVENTFD_ASYNC` signals for).
    /// A resource left slot `slot` of `tags`: its tag is posted once no
    /// request holds it either.
    pub fn release_tag(&self, tags: &Tags, slot: usize) {
        let t = tags.lock().get_mut(slot).and_then(Option::take);
        drop(t);
    }

    /// Every resource of `tags` left.
    pub fn release_all_tags(&self, tags: &Tags) {
        let all = core::mem::take(&mut *tags.lock());
        drop(all);
    }

    /// Tag slot `slot` of `tags` with `tag` (0: none).
    pub fn set_tag(self: &Arc<Self>, tags: &Tags, slot: usize, tag: u64) {
        let node = self.tag_node(tag);
        let old = tags
            .lock()
            .get_mut(slot)
            .map(|t| core::mem::replace(t, node));
        drop(old);
    }

    /// A whole table's tags, `n` slots, from `tags` (none: all 0).
    pub fn set_tags(self: &Arc<Self>, which: &Tags, n: usize, tags: Option<&[u64]>) {
        let v = (0..n)
            .map(|i| self.tag_node(tags.map_or(0, |t| t[i])))
            .collect();
        let old = core::mem::replace(&mut *which.lock(), v);
        drop(old);
    }

    fn tag_node(self: &Arc<Self>, tag: u64) -> Option<Arc<RsrcTag>> {
        (tag != 0).then(|| {
            Arc::new(RsrcTag {
                ring: Arc::downgrade(self),
                tag,
            })
        })
    }

    /// A hold on slot `slot`'s tag, for a request that uses the resource.
    pub fn hold_tag(&self, tags: &Tags, slot: usize) -> Option<Arc<RsrcTag>> {
        tags.lock().get(slot).and_then(|t| t.clone())
    }

    pub fn post(&self, cqe: Cqe, timeout: bool, async_: bool) {
        self.post_inner(cqe, timeout, async_, true);
    }

    /// Post one of a multishot request's completions only if the CQ has
    /// room for it: `false` when it has none, and then the request ends
    /// with a last completion instead (`io_req_post_cqe`, which does not
    /// overflow).
    pub fn post_more(&self, cqe: Cqe) -> bool {
        self.post_inner(cqe, false, true, false)
    }

    /// A multishot poll's [`post_more`](Self::post_more). On a
    /// `DEFER_TASKRUN` ring the wakeups until the submitter runs its work
    /// are one task work (`poll_refs`): one completion, with what the file
    /// is ready for then.
    pub fn post_poll_more(&self, cqe: Cqe, refresh: Refresh) -> bool {
        if self.flags & IORING_SETUP_DEFER_TASKRUN == 0 {
            return self.post_more(cqe);
        }
        {
            let mut d = self.deferred.lock();
            if d.iter()
                .any(|(c, _, r)| r.is_some() && c.user_data == cqe.user_data)
            {
                return true;
            }
            d.push_back((cqe, false, Some(refresh)));
        }
        if self.flags & IORING_SETUP_TASKRUN_FLAG != 0 {
            self.sq_flags(IORING_SQ_TASKRUN, 0);
        }
        self.signal_eventfd(true);
        self.posted.notify();
        self.run_watchers();
        true
    }

    fn post_inner(&self, cqe: Cqe, timeout: bool, async_: bool, overflow: bool) -> bool {
        if async_ && self.flags & IORING_SETUP_DEFER_TASKRUN != 0 {
            // `io_req_local_work_add`: queued for the submitter, which the
            // eventfd and any waiter hear of now.
            self.deferred.lock().push_back((cqe, timeout, None));
            if self.flags & IORING_SETUP_TASKRUN_FLAG != 0 {
                self.sq_flags(IORING_SQ_TASKRUN, 0);
            }
            self.signal_eventfd(true);
            self.posted.notify();
            self.run_watchers();
            return true;
        }
        self.commit(cqe, timeout, async_, overflow, true)
    }

    /// `io_run_local_work`: move the deferred completions to the CQ.
    /// Returns how many there were.
    pub fn run_deferred(&self) -> usize {
        let mut n = 0;
        loop {
            let Some((mut cqe, timeout, refresh)) = self.deferred.lock().pop_front() else {
                if n > 0 && self.flags & IORING_SETUP_TASKRUN_FLAG != 0 {
                    self.sq_flags(0, IORING_SQ_TASKRUN);
                }
                return n;
            };
            if let Some(f) = refresh {
                match f() {
                    0 => continue,
                    m => cqe.res = m as i32,
                }
            }
            self.commit(cqe, timeout, true, true, false);
            n += 1;
        }
    }

    pub fn has_deferred(&self) -> bool {
        !self.deferred.lock().is_empty()
    }

    fn signal_eventfd(&self, async_: bool) {
        let efd = self.eventfd.lock().clone();
        if let Some((efd, only_async)) = efd {
            let disabled =
                self.word(CQ_FLAGS).load(Ordering::Acquire) & IORING_CQ_EVENTFD_DISABLED != 0;
            if !disabled && (!only_async || async_) {
                // What this signal wakes knows it came from the ring
                // (`EPOLL_URING_WAKE`).
                self.signaling.store(true, Ordering::Release);
                let w = Waking::enter();
                efd.signal(1);
                drop(w);
                self.signaling.store(false, Ordering::Release);
            }
        }
    }

    /// The ring is signalling its eventfd right now: a wakeup of that
    /// eventfd comes from the ring itself (`EPOLL_URING_WAKE`).
    pub fn uring_wake(&self) -> bool {
        self.signaling.load(Ordering::Acquire)
    }

    fn commit(&self, cqe: Cqe, timeout: bool, async_: bool, overflow: bool, signal: bool) -> bool {
        self.commit_inner(cqe, timeout, async_, overflow, signal, true)
    }

    fn commit_inner(
        &self,
        cqe: Cqe,
        timeout: bool,
        async_: bool,
        overflow: bool,
        signal: bool,
        watchers: bool,
    ) -> bool {
        {
            let mut cq = self.cq.lock();
            let fits = cq.overflow.is_empty() && self.write_cqe(&mut cq, &cqe);
            if !fits {
                if !overflow {
                    return false;
                }
                if cq.overflow.len() < OVERFLOW_MAX && cq.overflow.try_reserve(1).is_ok() {
                    cq.overflow.push_back(cqe);
                } else {
                    self.word(CQ_OVERFLOW).fetch_add(1, Ordering::AcqRel);
                }
                self.sq_flags(IORING_SQ_CQ_OVERFLOW, 0);
            }
        }
        if !timeout {
            self.completions.fetch_add(1, Ordering::AcqRel);
        } else {
            self.cq_timeouts.fetch_add(1, Ordering::AcqRel);
        }
        if signal {
            self.signal_eventfd(async_);
        }
        self.posted.notify();
        if watchers {
            self.run_watchers();
        }
        true
    }

    /// Post a completion from inside another file's event (a poll's
    /// [`FileLike::listen_events`] listener, run under that file's lock):
    /// only the CQ is touched. The eventfd and the rings that watch this one
    /// hear of it at [`flush_quiet`](Self::flush_quiet), which the request's
    /// own task runs. Without `overflow`, `false` when the CQ is full.
    /// `signal`: whether the eventfd is to hear of it.
    pub fn post_quiet(&self, cqe: Cqe, overflow: bool, signal: bool) -> bool {
        let ok = if self.flags & IORING_SETUP_DEFER_TASKRUN != 0 {
            self.deferred.lock().push_back((cqe, false, None));
            if self.flags & IORING_SETUP_TASKRUN_FLAG != 0 {
                self.sq_flags(IORING_SQ_TASKRUN, 0);
            }
            self.posted.notify();
            true
        } else {
            self.commit_inner(cqe, false, true, overflow, false, false)
        };
        if ok {
            if signal {
                self.quiet_signal.store(true, Ordering::Release);
            }
            self.quiet_pending.store(true, Ordering::Release);
        }
        ok
    }

    /// What [`post_quiet`](Self::post_quiet) left undone.
    pub fn flush_quiet(&self) {
        if self.quiet_pending.swap(false, Ordering::AcqRel) {
            if self.quiet_signal.swap(false, Ordering::AcqRel) {
                self.signal_eventfd(true);
            }
            self.run_watchers();
        }
    }

    /// Run `w` after every completion this ring posts, until it answers
    /// that it is done or [`unwatch`](Self::unwatch) takes it away.
    pub fn watch(&self, w: Watcher) -> u64 {
        let id = self.next_watch.fetch_add(1, Ordering::Relaxed);
        self.watchers.lock().push((id, w));
        id
    }

    pub fn unwatch(&self, id: u64) {
        self.watchers.lock().retain(|(i, _)| *i != id);
    }

    /// Run the watchers once per completion. Not reentrant: a watcher that
    /// posts on this same ring (a ring polling itself) or another CPU's post
    /// meanwhile asks for one more round instead of a nested one, so a
    /// thousand polls of a ring on itself do not nest a thousand frames.
    fn run_watchers(&self) {
        if self.watchers.lock().is_empty() {
            return;
        }
        let _w = Waking::enter();
        loop {
            if self.watching.swap(true, Ordering::AcqRel) {
                self.watch_again.store(true, Ordering::Release);
                return;
            }
            loop {
                self.watch_again.store(false, Ordering::Release);
                let ws: Vec<(u64, Watcher)> = self.watchers.lock().clone();
                for (id, w) in ws {
                    if w() {
                        self.unwatch(id);
                    }
                }
                if !self.watch_again.load(Ordering::Acquire) {
                    break;
                }
            }
            self.watching.store(false, Ordering::Release);
            if !self.watch_again.load(Ordering::Acquire) {
                return;
            }
        }
    }

    /// A number for the next request, in submission order.
    pub fn seq(&self) -> u64 {
        self.next_seq.fetch_add(1, Ordering::AcqRel)
    }

    pub fn add_inflight(&self, seq: u64, i: Arc<Inflight>) {
        self.inflight.lock().insert(seq, i);
    }

    pub fn remove_inflight(&self, seq: u64) {
        self.inflight.lock().remove(&seq);
        self.posted.notify();
    }

    /// Whether a request submitted before `seq` is still running.
    pub fn older_inflight(&self, seq: u64) -> bool {
        self.inflight.lock().range(..seq).next().is_some()
    }

    /// The worker of process `pid`, made if there is none.
    pub fn worker(&self, pid: u64) -> Arc<Worker> {
        self.workers.lock().entry(pid).or_default().clone()
    }

    /// The ring is gone: cancel what runs, wake every worker so it ends.
    pub fn shut_down(&self) {
        self.closed.store(true, Ordering::Release);
        let all: Vec<Arc<Inflight>> = self.inflight.lock().values().cloned().collect();
        for i in all {
            i.cancel(SILENT);
        }
        let workers: Vec<Arc<Worker>> = self.workers.lock().values().cloned().collect();
        for w in workers {
            w.queue.lock().clear();
            w.notify.notify();
        }
        self.drain.lock().clear();
        self.watchers.lock().clear();
        self.files.lock().clear();
        self.deferred.lock().clear();
        self.provided.lock().clear();
        self.buf_rings.lock().clear();
        *self.eventfd.lock() = None;
        self.sq_moved.notify();
        self.posted.notify();
    }
}

/// An io_uring descriptor.
pub struct IoUring {
    base: KObjectBase,
    pub ring: Arc<Ring>,
}

impl_kobject!(IoUring);

impl IoUring {
    pub fn new(ring: Arc<Ring>) -> Arc<Self> {
        Arc::new(IoUring {
            base: KObjectBase::new(),
            ring,
        })
    }

    /// The region a mapping at `offset` of `len` bytes maps: `EINVAL` for an
    /// offset that names none and for a length past the region
    /// (`io_uring_validate_mmap_request`).
    fn region(&self, offset: usize, len: usize) -> LxResult<Arc<VmObject>> {
        let fits = |mem: &RingMem| {
            if len > mem.len().div_ceil(PAGE) * PAGE {
                Err(LxError::EINVAL)
            } else {
                mem.vmo().cloned().ok_or(LxError::EINVAL)
            }
        };
        let off = offset as u64;
        match off {
            IORING_OFF_SQ_RING | IORING_OFF_CQ_RING => fits(&self.ring.regs().rings),
            IORING_OFF_SQES => fits(&self.ring.regs().sqes),
            _ if off & IORING_OFF_MMAP_MASK == IORING_OFF_PBUF_RING => {
                // A buffer ring the kernel made (`IOU_PBUF_RING_MMAP`).
                let bgid = ((off & !IORING_OFF_MMAP_MASK) >> IORING_OFF_PBUF_SHIFT) as u16;
                let rings = self.ring.buf_rings.lock();
                match rings.get(&bgid).map(|b| &b.mem) {
                    Some(BufMem::Kernel(m)) => fits(m),
                    _ => Err(LxError::EINVAL),
                }
            }
            _ => Err(LxError::EINVAL),
        }
    }
}

impl Drop for IoUring {
    fn drop(&mut self) {
        self.ring.shut_down();
    }
}

#[async_trait]
impl FileLike for IoUring {
    fn flags(&self) -> OpenFlags {
        OpenFlags::RDWR
    }

    fn link_name(&self) -> String {
        String::from("anon_inode:[io_uring]")
    }

    fn fdinfo(&self) -> String {
        let r = &self.ring;
        alloc::format!(
            "SqMask:\t{:#x}\nSqHead:\t{}\nSqTail:\t{}\nCqMask:\t{:#x}\nCqHead:\t{}\nCqTail:\t{}\n",
            r.layout().sq_entries - 1,
            r.word(SQ_HEAD).load(Ordering::Relaxed),
            r.word(SQ_TAIL).load(Ordering::Relaxed),
            r.layout().cq_entries - 1,
            r.word(CQ_HEAD).load(Ordering::Relaxed),
            r.word(CQ_TAIL).load(Ordering::Relaxed),
        )
    }

    fn set_flags(&self, _f: OpenFlags) -> LxResult {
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

    /// `io_uring_poll`: readable while the CQ holds something, writable
    /// while the SQ has room.
    fn poll(&self, _events: PollEvents) -> LxResult<PollStatus> {
        let r = &self.ring;
        Ok(PollStatus {
            read: r.cq_ready() > 0 || r.has_deferred(),
            write: r.sq_pending() < r.layout().sq_entries,
            error: false,
            hangup: false,
        })
    }

    async fn async_poll(&self, events: PollEvents) -> LxResult<PollStatus> {
        loop {
            let seen = self.ring.posted.gen();
            let st = self.poll(events)?;
            if (events.wants_read() && st.read) || (events.wants_write() && st.write) {
                return Ok(st);
            }
            crate::process::interruptible(self.ring.posted.changed(seen)).await?;
        }
    }

    /// A completion tells `l` the ring is readable, where it is posted (an
    /// epoll of the ring forwards it so). Only readability: the SQ side has
    /// no event to publish.
    fn listen_events(
        &self,
        events: PollEvents,
        l: crate::sync::Listener,
    ) -> Option<crate::sync::ReadinessSub> {
        if !events.wants_read() {
            return None;
        }
        let weak = Arc::downgrade(&self.ring);
        let w: Watcher = Arc::new(move || {
            let Some(r) = weak.upgrade() else {
                return true;
            };
            if r.cq_ready() == 0 && !r.has_deferred() {
                return false;
            }
            l(crate::sync::Event::READABLE, crate::sync::Event::READABLE)
        });
        let id = self.ring.watch(w);
        let weak = Arc::downgrade(&self.ring);
        crate::sync::ReadinessSub::try_new(move || {
            if let Some(r) = weak.upgrade() {
                r.unwatch(id);
            }
        })
    }

    fn subscribe_readiness(
        &self,
        events: PollEvents,
        waker: &Waker,
    ) -> Option<crate::sync::ReadinessSub> {
        let seen = self.ring.posted.gen();
        if let Ok(st) = self.poll(events) {
            if (events.wants_read() && st.read) || (events.wants_write() && st.write) {
                waker.wake_by_ref();
                return Some(crate::sync::ReadinessSub::noop());
            }
        }
        if self.ring.posted.register(seen, waker) {
            waker.wake_by_ref();
        }
        Some(crate::sync::ReadinessSub::noop())
    }

    fn get_vmo(&self, offset: usize, len: usize) -> LxResult<Arc<VmObject>> {
        self.region(offset, len)
    }

    fn get_vmo_shared(&self, offset: usize, len: usize) -> LxResult<(Arc<VmObject>, usize)> {
        Ok((self.region(offset, len)?, 0))
    }
}

/// `IORING_REGISTER_RING_FDS`: io_uring descriptors a process reaches by
/// index (`IORING_ENTER_REGISTERED_RING`), held whether or not their numbers
/// stay open. Linux keeps them per task; here they are per process, which
/// differs only for a ring registered by one thread and used by another.
#[derive(Default)]
pub struct RegisteredRings(Mutex<BTreeMap<u32, Arc<IoUring>>>);

/// `IO_RINGFD_REG_MAX`.
pub const RINGFD_REG_MAX: u32 = 16;

impl RegisteredRings {
    pub fn get(&self, idx: u32) -> Option<Arc<IoUring>> {
        self.0.lock().get(&idx).cloned()
    }
    /// Put `ring` at `idx`, or at the first free index when `idx` is `None`.
    pub fn insert(&self, idx: Option<u32>, ring: Arc<IoUring>) -> LxResult<u32> {
        let mut m = self.0.lock();
        let at = match idx {
            Some(i) if i < RINGFD_REG_MAX => {
                if m.contains_key(&i) {
                    return Err(LxError::EBUSY);
                }
                i
            }
            Some(_) => return Err(LxError::EINVAL),
            None => (0..RINGFD_REG_MAX)
                .find(|i| !m.contains_key(i))
                .ok_or(LxError::EBUSY)?,
        };
        m.insert(at, ring);
        Ok(at)
    }
    pub fn remove(&self, idx: u32) -> Option<Arc<IoUring>> {
        self.0.lock().remove(&idx)
    }
    pub fn clear(&self) {
        let old = core::mem::take(&mut *self.0.lock());
        drop(old);
    }
}

/// Registered files used by descriptor number: while an operation on a
/// registered file runs through the ordinary syscall code, which looks files
/// up by number, the file is reachable under a number of its own from
/// [`FIXED_FD_BASE`] up, for the process that runs it and for no other.
pub const FIXED_FD_BASE: i32 = 0x7f00_0000;

struct Alias {
    proc: usize,
    file: Arc<dyn FileLike>,
}

lazy_static! {
    static ref ALIASES: Mutex<BTreeMap<i32, Alias>> = Mutex::new(BTreeMap::new());
}

static NEXT_ALIAS: AtomicU32 = AtomicU32::new(0);

/// Whether a number is one of the [`FIXED_FD_BASE`] ones.
#[inline]
pub fn is_alias(fd: FileDesc) -> bool {
    i32::from(fd) >= FIXED_FD_BASE
}

/// The file under alias `fd` for the process at `proc`.
pub fn alias_lookup(proc: usize, fd: FileDesc) -> Option<Arc<dyn FileLike>> {
    let a = ALIASES.lock();
    a.get(&i32::from(fd))
        .filter(|a| a.proc == proc)
        .map(|a| a.file.clone())
}

/// A number for `file` in process `proc` until the guard goes.
pub struct AliasGuard(i32);

impl AliasGuard {
    pub fn new(proc: usize, file: Arc<dyn FileLike>) -> Self {
        let mut a = ALIASES.lock();
        loop {
            let n =
                FIXED_FD_BASE + (NEXT_ALIAS.fetch_add(1, Ordering::Relaxed) & 0x00ff_ffff) as i32;
            if let alloc::collections::btree_map::Entry::Vacant(e) = a.entry(n) {
                e.insert(Alias { proc, file });
                return AliasGuard(n);
            }
        }
    }
    pub fn fd(&self) -> FileDesc {
        FileDesc::from(self.0)
    }
}

impl Drop for AliasGuard {
    fn drop(&mut self) {
        ALIASES.lock().remove(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_uapi_structs_have_their_sizes() {
        assert_eq!(core::mem::size_of::<RingOffsets>(), 40);
        assert_eq!(core::mem::size_of::<IoUringParams>(), 120);
    }

    #[test]
    fn the_layout_puts_the_array_after_the_cqes() {
        let l = Layout::new(8, 16, 0);
        assert_eq!(l.sq_array, Some(CQES + 16 * 16));
        assert_eq!(l.rings_len, CQES + 16 * 16 + 8 * 4);
        assert_eq!(l.sqes_len, 8 * 64);
        let l = Layout::new(
            8,
            16,
            IORING_SETUP_SQE128 | IORING_SETUP_CQE32 | IORING_SETUP_NO_SQARRAY,
        );
        assert_eq!(l.sq_array, None);
        assert_eq!(l.rings_len, CQES + 16 * 32);
        assert_eq!(l.sqes_len, 8 * 128);
    }

    #[test]
    fn a_notify_wakes_only_after_it_moves() {
        let n = Notify::default();
        let seen = n.gen();
        let w = futures::task::noop_waker();
        assert!(!n.register(seen, &w));
        n.notify();
        assert!(n.register(seen, &w));
    }

    #[test]
    fn a_resize_lets_the_old_regions_go() {
        let ring = Ring::new(Layout::new(8, 16, 0), 0, 0).unwrap();
        for i in 0..64u32 {
            let cq = if i % 2 == 0 { 32 } else { 16 };
            ring.resize(Layout::new(8, cq, 0)).unwrap();
        }
        // Sixty-four resizes, one set of regions alive: the one in use.
        assert_eq!(ring.regions_alive(), 1);
        assert_eq!(ring.layout().cq_entries, 16);
        // A word looked at across a resize keeps its regions until it is
        // let go, and then they go too.
        let word = ring.word(CQ_TAIL);
        word.store(7, Ordering::Relaxed);
        ring.resize(Layout::new(8, 32, 0)).unwrap();
        assert_eq!(word.load(Ordering::Relaxed), 7);
        drop(word);
        assert_eq!(ring.regions_alive(), 1);
    }
}
