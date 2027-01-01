//! [`ECLIPSE_BLOCK_SERVE`](super::ECLIPSE_BLOCK_SERVE): a disk that a process
//! drives, given to the kernel as a block device of its own.
//!
//! The process (a userspace driver such as `tools/zx-virtio-blk`) keeps one
//! end of a FIFO of 32-byte block messages and hands the kernel the other,
//! with a data window: a VMO both sides reach, which the driver's device
//! reads and writes directly. The kernel sees a [`BlockScheme`] like any
//! other and puts it under `/dev` through the hot-plug path, so everything
//! above it -- the page cache, the filesystems, `pread` on the node -- works
//! unchanged.
//!
//! A request is one message out and the same message back with its status:
//! the data is copied between the caller's buffer and the window on this
//! side, and the driver never sees kernel memory.
//!
//! [`BlockScheme`] is synchronous and bare metal has no `block_on`, so the
//! wait for the reply parks the calling executor between looks, as the NFS
//! transport does (a [`SyncWait`], which gives the thread its address space
//! back when the wait is over), and opens a window for interrupts each time
//! (see `between_looks`).
//!
//! The window is cut into slots, one request in flight on each, up to the
//! driver's FIFO depth: the callers of the moment -- several threads, or one
//! read longer than a slot -- each take the slots they need and put their
//! messages on the FIFO together, so the driver sees them in one read and
//! puts them on its device at once. Whoever waits reads the replies, all of
//! them, and marks each slot answered; a reply's slot is in its `reqid`.
//!
//! `pread` on the node does not wait like that: it takes
//! [`read_block_async`](BlockScheme::read_block_async), and its task sleeps
//! on the FIFO until the reply comes. Keeping the CPU in a loop that yields
//! costs a fresh executor each time the task gives the CPU back mid-poll --
//! its stack, guard pages and TLB shootdown -- which with sixteen readers was
//! most of the machine's time.
//!
//! What this trusts: the driver is a process the system started for the
//! purpose. It can answer wrongly (the data is whatever it put in the window)
//! or slowly (a request gives up after [`REPLY_TIMEOUT_MS`]); it cannot make
//! the kernel read or write anything but the window.

use super::net_wire::Seat;
use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::convert::TryInto;
use core::future::Future;
use core::pin::Pin;
use core::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU8, Ordering};
use core::task::{Context, Poll, Waker};
use core::time::Duration;
use kernel_hal::drivers::prelude::{Device, DeviceError, DeviceResult};
use kernel_hal::drivers::scheme::{
    BlockReadFuture, BlockScheme, IoSnapshot, IoStats, NvmeAnswer, NvmeCommand, NvmeFuture, Scheme,
};
use kernel_hal::thread::{KickSlot, SyncWait};
use zircon_object::ipc::Fifo;
use zircon_object::object::{KernelObject, KickOn, Rights, Signal};
use zircon_object::task::Process;
use zircon_object::vm::VmObject;
use zircon_object::{ZxError, ZxResult};

/// One FIFO element: `op, reqid, sectors, buf_off` (u32 each), `sector`
/// (u64), `status` (i64, the driver's answer). The driver's own layout.
pub(super) const BLOCK_MSG: usize = 32;
const OP_READ: u32 = 1;
const OP_WRITE: u32 = 2;
/// Have the device put what it was given on stable storage: no sectors, no
/// data. (3 is the driver's own, for its tests.)
const OP_FLUSH: u32 = 4;
/// An NVMe command passed through ([`Link::nvme_async`]), for a driver that
/// said it takes them: `sectors` is the length of its data in bytes,
/// `buf_off` where its run of slots starts, `sector` bit 0 the admin queue.
/// The run holds the 64-byte entry at its start and the data a page in;
/// the driver puts the completion's dwords 0 and 1 where the entry was. The
/// reply's status is 0, the completion's status (positive), or a negative
/// `zx_status_t` for a command that never reached the controller.
const OP_NVME: u32 = 5;
/// Where an NVMe command's data starts in its run: a page in, so that the
/// driver points the controller at whole pages.
const NVME_DATA_AT: usize = 4096;
const SECTOR: usize = 512;
/// How long a request waits for its reply before it is an I/O error.
pub(super) const REPLY_TIMEOUT_MS: u64 = 30_000;
/// How often a link wakes the requests asleep on it, to look at their
/// deadlines: so late, at most, a request gives up.
const WATCH_EVERY: Duration = Duration::from_secs(1);
/// How long a driver may say nothing while a request waits on it -- that
/// one or any other -- before it is taken for hung and killed: init starts
/// the next, and what was waiting is made again with it, as when a driver
/// dies. Well under [`REPLY_TIMEOUT_MS`], so a hung driver costs the
/// request a wait and not an error; well over what a disk that answers
/// takes, a hard disk spinning up from standby (up to ten seconds or so) or
/// a cache flush included: every answer, to any request, starts the count
/// again.
const HUNG_AFTER_MS: u64 = 20_000;
/// The smallest slot worth serving through: one page.
const MIN_SLOT: usize = 4096;
/// The most slots, and so the most requests in flight: the driver's FIFO
/// depth. A power of two: a `reqid`'s low bits are its slot.
const SLOTS: usize = 16;
const SLOT_BITS: u32 = SLOTS.trailing_zeros();

/// How long a lone request looks for its reply before it sleeps: a sleep and
/// the wake behind it cost more than a driver on another CPU takes to answer.
const LOOK_US: u64 = 300;
/// The most sleeps in a row after looks that found nothing.
const LOOK_SKIP_MAX: u32 = 64;

/// What follows a look: how many of the next waits sleep at once, and the
/// run of them after the next miss. A look that pays keeps every wait
/// looking; one that does not (one CPU: the driver cannot run meanwhile; a
/// slow device) doubles the sleeps before the next try, up to
/// [`LOOK_SKIP_MAX`].
pub(super) fn after_look(hit: bool, backoff: u32) -> (u32, u32) {
    if hit {
        (0, 1)
    } else {
        let run = backoff.clamp(1, LOOK_SKIP_MAX);
        (run, (run * 2).min(LOOK_SKIP_MAX))
    }
}

/// A slot's answer, as [`Link::answers`] holds it.
const PENDING: u8 = 0;
const ANSWERED: u8 = 1;
const FAILED: u8 = 2;

/// One driver's end of a served disk: its FIFO, its window, and what is in
/// flight between the two.
struct Link {
    fifo: Arc<Fifo>,
    window: Arc<VmObject>,
    /// How many slots the window has, at most [`SLOTS`].
    slots: usize,
    /// Bytes of the window each slot owns, a whole number of sectors.
    slot_len: usize,
    sectors: u64,
    /// The slots no request holds, one bit each.
    free: AtomicU32,
    /// The slots whose request gave up before its answer came, one bit each:
    /// taken until that answer does, and then free ([`Link::release`]).
    abandoned: AtomicU32,
    /// The `reqid` each slot waits for, and what came back for it: its
    /// state, and the status the driver sent.
    expect: [AtomicU32; SLOTS],
    answers: [AtomicU8; SLOTS],
    statuses: [AtomicI64; SLOTS],
    /// The other slots of an NVMe command's run, by its first slot: taken
    /// and given back with it, a late answer included.
    tails: [AtomicU32; SLOTS],
    /// The NVMe namespace the driver passes commands through to, or 0 for
    /// a driver that takes no [`OP_NVME`].
    nsid: u32,
    /// The task asleep on each slot's answer, if any.
    wakers: [lock::Mutex<Option<Waker>>; SLOTS],
    /// And where the thread that waits for it without sleeping is parked
    /// ([`Link::wait_yielding`]), for the one that reads the answer in its
    /// place.
    parked: [KickSlot; SLOTS],
    /// The driver closed its end: nothing will be answered again.
    dead: AtomicBool,
    next_id: AtomicU32,
    /// How many answers have come back, ever: all a request pays for the
    /// watch on hangs ([`Link::watch`]), which reads no clock of its own on
    /// the way of a request.
    answers_seen: AtomicU32,
    /// What the watch saw the last time it looked.
    quiet: lock::Mutex<Quiet>,
    /// What ends the driver when it hangs ([`Link::killed_with`]).
    kill: lock::Mutex<Option<Kill>>,
    /// Waits left to sleep through before the next look, and the run after
    /// the next miss: see [`after_look`]. Racy on purpose: a lost update
    /// costs a look or saves one.
    look_skip: AtomicU32,
    look_backoff: AtomicU32,
}

/// What ends a driver that hangs.
type Kill = Box<dyn Fn() + Send + Sync>;

/// What a link's watch knows of its server's silence: how many answers it
/// had seen, and since when (`now_ms`) a request has waited with no answer
/// coming, to it or any other. A served disk's driver here; the network
/// stack's process in `netstack_serve`.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) struct Quiet {
    answers: u32,
    since: Option<u64>,
    /// How long a silence while a request waits is a hang.
    after_ms: u64,
}

impl Quiet {
    pub(super) const fn new(after_ms: u64) -> Self {
        Self {
            answers: 0,
            since: None,
            after_ms,
        }
    }

    /// The look at `now`: `waiting` whether a request waits for an answer,
    /// `answers` how many have come back so far. The silence is counted from
    /// the first look that found a request waiting and nothing answered since
    /// the look before, so a second late at most. Whether the driver is
    /// hung: silent for `after_ms` while a request waited.
    pub(super) fn look(&mut self, now: u64, waiting: bool, answers: u32) -> bool {
        if !waiting || answers != self.answers {
            self.answers = answers;
            self.since = waiting.then_some(now);
            return false;
        }
        let since = *self.since.get_or_insert(now);
        now > since + self.after_ms
    }
}

/// A message, as bytes.
pub(super) fn encode(
    op: u32,
    reqid: u32,
    sectors: u32,
    buf_off: u32,
    sector: u64,
) -> [u8; BLOCK_MSG] {
    let mut m = [0u8; BLOCK_MSG];
    m[0..4].copy_from_slice(&op.to_ne_bytes());
    m[4..8].copy_from_slice(&reqid.to_ne_bytes());
    m[8..12].copy_from_slice(&sectors.to_ne_bytes());
    m[12..16].copy_from_slice(&buf_off.to_ne_bytes());
    m[16..24].copy_from_slice(&sector.to_ne_bytes());
    m
}

/// How a window of `len` bytes is cut: `(slots, bytes per slot)`, or `None`
/// when not even one slot fits.
pub(super) fn cut_window(len: usize) -> Option<(usize, usize)> {
    let slots = (len / MIN_SLOT).min(SLOTS);
    if slots == 0 {
        return None;
    }
    Some((slots, len / slots / SECTOR * SECTOR))
}

/// Up to `want` of the slots in `free`, lowest first.
pub(super) fn pick_slots(free: u32, want: usize) -> u32 {
    let mut left = free;
    let mut take = 0;
    for _ in 0..want {
        if left == 0 {
            break;
        }
        let low = left.isolate_lowest_one();
        take |= low;
        left &= !low;
    }
    take
}

/// `n` free slots in a row of the `slots` in `free`, the lowest such run:
/// its bits.
pub(super) fn pick_run(free: u32, slots: usize, n: usize) -> Option<u32> {
    if n == 0 || n > slots {
        return None;
    }
    let mask = ((1u64 << n) - 1) as u32;
    (0..=slots - n)
        .map(|at| mask << at)
        .find(|&run| free & run == run)
}

/// The reply's `(reqid, status)`.
pub(super) fn decode(m: &[u8; BLOCK_MSG]) -> (u32, i64) {
    let reqid = u32::from_ne_bytes(m[4..8].try_into().unwrap());
    let status = i64::from_ne_bytes(m[24..32].try_into().unwrap());
    (reqid, status)
}

/// Whether `len` bytes at `sector` are a request this disk can take: whole
/// sectors, at least one, and inside the disk.
pub(super) fn in_range(sector: u64, len: usize, sectors: u64) -> bool {
    let n = (len / SECTOR) as u64;
    len.is_multiple_of(SECTOR) && n != 0 && sector <= sectors && n <= sectors - sector
}

/// What a request does while it waits: let the CPU go, and let it take
/// interrupts.
///
/// Kernel tasks run with interrupts masked. While this loop has the CPU, the
/// interrupt that would wake the driver -- its device's -- has nowhere to
/// land on this CPU, and the driver sleeps through the request until the
/// deadline. So each look opens a window, the same one the idle loop's poll
/// opens, and closes it again: the caller's state is what it was.
///
/// `wait` is the whole wait these looks are turns of: the thread that waits
/// is put down at the first and taken up when the wait is over (see
/// [`SyncWait`]), so nothing between two looks may touch user memory.
fn between_looks(wait: &mut SyncWait) {
    open_interrupt_window();
    wait.yield_now();
}

/// [`between_looks`] for the wait for an answer, whose arrival kicks this
/// CPU (a `KickOn` on the FIFO, and each slot's [`KickSlot`]): with nothing
/// else to run the CPU halts until then, where `between_looks` has it turn
/// in the scheduler. The caller looks after both are armed and before each
/// call (see [`SyncWait::wait_kick`]).
fn until_kicked(wait: &mut SyncWait) {
    open_interrupt_window();
    wait.wait_kick();
}

/// The interrupt half of [`between_looks`], for a spin that keeps the CPU.
fn open_interrupt_window() {
    use kernel_hal::interrupt::{intr_get, intr_off, intr_on};
    if !intr_get() {
        intr_on();
        core::hint::spin_loop();
        intr_off();
        // And a TLB shootdown another CPU is waiting on: what every spin
        // with interrupts off does.
        kernel_hal::tlb_shootdown_pump();
    } else {
        core::hint::spin_loop();
    }
}

pub(super) fn now_ms() -> u64 {
    kernel_hal::timer::timer_now().as_millis() as u64
}

/// One chunk of a request: its slot, where in the caller's buffer it
/// starts, and its length.
#[derive(Clone, Copy, Default)]
struct Part {
    slot: usize,
    at: usize,
    len: usize,
}

impl Link {
    fn new(fifo: Arc<Fifo>, window: Arc<VmObject>, sectors: u64, nsid: u32) -> ZxResult<Self> {
        let (slots, slot_len) = cut_window(window.len()).ok_or(ZxError::INVALID_ARGS)?;
        if sectors == 0 {
            return Err(ZxError::INVALID_ARGS);
        }
        // The FIFO must carry the driver's messages, or every write fails.
        fifo.read_buffer_elems(BLOCK_MSG, 1)?;
        Ok(Self {
            fifo,
            window,
            slots,
            slot_len,
            sectors,
            free: AtomicU32::new(((1u64 << slots) - 1) as u32),
            abandoned: AtomicU32::new(0),
            expect: [const { AtomicU32::new(0) }; SLOTS],
            answers: [const { AtomicU8::new(PENDING) }; SLOTS],
            statuses: [const { AtomicI64::new(0) }; SLOTS],
            tails: [const { AtomicU32::new(0) }; SLOTS],
            nsid,
            wakers: [const { lock::Mutex::new(None) }; SLOTS],
            parked: [const { KickSlot::new() }; SLOTS],
            dead: AtomicBool::new(false),
            next_id: AtomicU32::new(0),
            answers_seen: AtomicU32::new(0),
            quiet: lock::Mutex::new(Quiet::new(HUNG_AFTER_MS)),
            kill: lock::Mutex::new(None),
            look_skip: AtomicU32::new(0),
            look_backoff: AtomicU32::new(1),
        })
    }

    /// Read whatever replies have come back and mark their slots. Returns
    /// how many there were.
    fn pump(&self) -> usize {
        // Nothing to read, as on most looks: no lock, and no buffer to
        // clear. Every caller that is told 0 looks again or sleeps on
        // these same signals, so a reply landing just after is not lost.
        if !self
            .fifo
            .signal()
            .intersects(Signal::READABLE | Signal::PEER_CLOSED)
        {
            return 0;
        }
        let mut back = [0u8; BLOCK_MSG * SLOTS];
        let n = match self.fifo.read(BLOCK_MSG, &mut back, SLOTS) {
            Ok(n) => n,
            Err(ZxError::SHOULD_WAIT) => return 0,
            Err(e) => {
                if !self.dead.swap(true, Ordering::AcqRel) {
                    warn!("served disk: the driver is gone ({e:?})");
                }
                return 0;
            }
        };
        if n > 0 {
            self.answers_seen.fetch_add(n as u32, Ordering::Relaxed);
        }
        for m in back.as_chunks::<BLOCK_MSG>().0.iter().take(n) {
            let (id, status) = decode(m);
            let slot = (id as usize) & (SLOTS - 1);
            // In the order the request is not written in: a slot seen
            // waiting has its own id already.
            let mine = slot < self.slots
                && self.answers[slot].load(Ordering::Acquire) == PENDING
                && self.expect[slot].load(Ordering::Acquire) == id;
            if !mine {
                // A reply to nothing in flight: a driver answering twice, or
                // late, after its request gave up and left the slot.
                warn!("served disk: an answer to no request ({id}, status {status})");
                continue;
            }
            let answer = if status == 0 { ANSWERED } else { FAILED };
            self.statuses[slot].store(status, Ordering::Release);
            // SeqCst, and then whoever is parked for it: the thread this
            // answers may not be the one that read it (see `KickSlot`).
            self.answers[slot].store(answer, Ordering::SeqCst);
            // The late answer to a request that gave up: nobody waits for it,
            // and the driver is done with the slot, so it is free again. The
            // bit is cleared by whichever of this and `release` gets there
            // first, and only that one frees it.
            let bit = 1 << slot;
            if self.abandoned.load(Ordering::SeqCst) & bit != 0
                && self.abandoned.fetch_and(!bit, Ordering::SeqCst) & bit != 0
            {
                let tail = self.tails[slot].swap(0, Ordering::AcqRel);
                self.free.fetch_or(bit | tail, Ordering::AcqRel);
                continue;
            }
            self.parked[slot].kick();
            let asleep = self.wakers[slot].lock().take();
            if let Some(w) = asleep {
                w.wake();
            }
        }
        n
    }

    /// Up to `want` free slots, waiting for one while there are none.
    fn claim(&self, want: usize, deadline: u64) -> Option<u32> {
        let mut away = SyncWait::new();
        loop {
            let free = self.free.load(Ordering::Acquire);
            let take = pick_slots(free, want);
            if take != 0 {
                if self
                    .free
                    .compare_exchange(free, free & !take, Ordering::AcqRel, Ordering::Relaxed)
                    .is_ok()
                {
                    return Some(take);
                }
                continue;
            }
            if self.dead.load(Ordering::Acquire) || now_ms() > deadline {
                return None;
            }
            // The holders may be parked: their replies are read by whoever
            // is here.
            if self.pump() == 0 {
                between_looks(&mut away);
            }
        }
    }

    /// Put `n` messages on the FIFO, all of them. On failure, how many
    /// went out before it: the first ones, in order.
    fn send(&self, msgs: &[u8], n: usize, deadline: u64) -> Result<(), usize> {
        let mut sent = 0;
        let mut away = SyncWait::new();
        while sent < n {
            match self
                .fifo
                .write(BLOCK_MSG, &msgs[sent * BLOCK_MSG..n * BLOCK_MSG], n - sent)
            {
                Ok(k) => sent += k,
                Err(ZxError::SHOULD_WAIT) => {}
                Err(e) => {
                    self.dead.store(true, Ordering::Release);
                    warn!("served disk: sending a request: {e:?}");
                    return Err(sent);
                }
            }
            if sent < n {
                if now_ms() > deadline {
                    warn!("served disk: a request could not be sent in time");
                    return Err(sent);
                }
                between_looks(&mut away);
            }
        }
        Ok(())
    }

    /// Wait until every one of `parts` is answered: `Ok` only if all of them
    /// went right.
    fn wait(&self, parts: &[Part], deadline: u64) -> DeviceResult {
        // A look first, as the sleeping wait does: each turn of the loop
        // below gives the CPU away, and getting it back costs more than a
        // driver on another CPU takes to answer.
        if let Some(r) = self.look(parts) {
            return r;
        }
        self.wait_yielding(parts, deadline)
    }

    /// [`Link::wait`] without the look, for what is known to take
    /// long: a look that finds nothing makes the next waits sleep at once.
    fn wait_yielding(&self, parts: &[Part], deadline: u64) -> DeviceResult {
        let mut away = SyncWait::new();
        // From the first turn given away, a reply's arrival has this CPU
        // take the wait up again: see `KickOn`.
        let mut kick = None;
        loop {
            let mut pending = false;
            let mut failed = false;
            for p in parts {
                match self.answers[p.slot].load(Ordering::Acquire) {
                    PENDING => pending = true,
                    FAILED => failed = true,
                    _ => {}
                }
            }
            if !pending {
                return if failed {
                    Err(DeviceError::IoError)
                } else {
                    Ok(())
                };
            }
            if self.dead.load(Ordering::Acquire) {
                return Err(DeviceError::IoError);
            }
            if now_ms() > deadline {
                warn!("served disk: a request was not answered in time");
                return Err(DeviceError::IoError);
            }
            if self.pump() == 0 {
                if kick.is_none() {
                    kick = Some(KickOn::new(
                        &*self.fifo,
                        Signal::READABLE | Signal::PEER_CLOSED,
                    ));
                    // What came before the callback was there raised
                    // nothing.
                    continue;
                }
                // Parked from here until kicked: by the FIFO when
                // something comes, by whoever reads one of these answers
                // when it is another thread. The CPU may halt meanwhile,
                // so the answers are looked at once more with their slots
                // saying where to kick.
                for p in parts {
                    self.parked[p.slot].park_here();
                }
                if parts
                    .iter()
                    .any(|p| self.answers[p.slot].load(Ordering::SeqCst) == PENDING)
                {
                    until_kicked(&mut away);
                }
                for p in parts {
                    self.parked[p.slot].leave();
                }
            }
        }
    }

    /// Give back the slots of `parts` that were answered. One still waiting
    /// stays taken until its answer comes, for the driver may yet write into
    /// it; `pump` frees it then. Kept for good, as it once was, a driver slow
    /// but alive -- answering other requests, so never taken for hung --
    /// lost a slot per timeout, and after [`SLOTS`] of them every request
    /// failed at `claim` until its deadline.
    fn release(&self, parts: &[Part]) {
        let mut back = 0;
        for p in parts {
            let bit = 1 << p.slot;
            if self.answers[p.slot].load(Ordering::Acquire) != PENDING {
                back |= bit | self.tails[p.slot].swap(0, Ordering::AcqRel);
                continue;
            }
            // Say it is given up, then look again: an answer `pump` put down
            // in between found no mark, and is freed here.
            self.abandoned.fetch_or(bit, Ordering::SeqCst);
            if self.answers[p.slot].load(Ordering::SeqCst) != PENDING
                && self.abandoned.fetch_and(!bit, Ordering::SeqCst) & bit != 0
            {
                back |= bit | self.tails[p.slot].swap(0, Ordering::AcqRel);
            }
        }
        self.free.fetch_or(back, Ordering::AcqRel);
    }

    /// `parts` could not all be sent: the first `sent` went out. Those that
    /// did not will never be answered, and are free again at once; those
    /// that did may yet be, and are given up as a wait that times out gives
    /// them up ([`Link::release`]): free once their answer comes. Kept
    /// taken, each failed send lost its slots for good.
    fn unsend(&self, parts: &[Part], sent: usize) {
        for p in &parts[sent.min(parts.len())..] {
            self.answers[p.slot].store(FAILED, Ordering::Release);
        }
        self.release(parts);
    }

    /// The next piece of a `len`-byte request at `block_id`, `*done` bytes
    /// in: as many slots as are free, filled by `before` (a write) and sent.
    /// Returns the parts in flight; `*done` moves past them.
    fn submit(
        &self,
        op: u32,
        block_id: usize,
        len: usize,
        done: &mut usize,
        deadline: u64,
        before: &mut impl FnMut(usize, usize, usize) -> DeviceResult,
    ) -> Result<([Part; SLOTS], usize), DeviceError> {
        let chunks = (len - *done).div_ceil(self.slot_len).min(self.slots);
        let mut taken = self.claim(chunks, deadline).ok_or(DeviceError::IoError)?;
        let mut parts = [Part::default(); SLOTS];
        let mut msgs = [0u8; BLOCK_MSG * SLOTS];
        let mut k = 0;
        let mut r = Ok(());
        while taken != 0 {
            let slot = taken.trailing_zeros() as usize;
            taken &= taken - 1;
            let part = Part {
                slot,
                at: *done,
                len: (len - *done).min(self.slot_len),
            };
            let off = slot * self.slot_len;
            if r.is_ok() {
                r = before(off, part.at, part.len);
            }
            let seq = self.next_id.fetch_add(1, Ordering::Relaxed);
            let id = (seq << SLOT_BITS) | slot as u32;
            // The id first: while the slot still waits under the id before,
            // a late second answer to that one would pass for this one's.
            self.expect[slot].store(id, Ordering::Release);
            self.answers[slot].store(PENDING, Ordering::Release);
            let sector = block_id as u64 + (part.at / SECTOR) as u64;
            let m = encode(op, id, (part.len / SECTOR) as u32, off as u32, sector);
            msgs[k * BLOCK_MSG..(k + 1) * BLOCK_MSG].copy_from_slice(&m);
            parts[k] = part;
            k += 1;
            *done += part.len;
        }
        if let Err(e) = r {
            // Nothing went out: every slot is free again.
            for p in &parts[..k] {
                self.answers[p.slot].store(FAILED, Ordering::Release);
            }
            self.release(&parts[..k]);
            return Err(e);
        }
        if let Err(sent) = self.send(&msgs, k, deadline) {
            self.unsend(&parts[..k], sent);
            return Err(DeviceError::IoError);
        }
        Ok((parts, k))
    }

    /// Ask the driver to flush the device: the slot the answer comes to,
    /// and until when to wait for it.
    fn send_flush(&self) -> Result<([Part; 1], u64), DeviceError> {
        let deadline = now_ms() + REPLY_TIMEOUT_MS;
        let taken = self.claim(1, deadline).ok_or(DeviceError::IoError)?;
        let slot = taken.trailing_zeros() as usize;
        let part = [Part {
            slot,
            at: 0,
            len: 0,
        }];
        let seq = self.next_id.fetch_add(1, Ordering::Relaxed);
        let id = (seq << SLOT_BITS) | slot as u32;
        // The id first: while the slot still waits under the id before,
        // a late second answer to that one would pass for this one's.
        self.expect[slot].store(id, Ordering::Release);
        self.answers[slot].store(PENDING, Ordering::Release);
        if let Err(sent) = self.send(&encode(OP_FLUSH, id, 0, 0, 0), 1, deadline) {
            self.unsend(&part, sent);
            return Err(DeviceError::IoError);
        }
        Ok((part, deadline))
    }

    /// `n` free slots in a row, waiting for them while there are none: an
    /// NVMe command's run. The bits of the run.
    ///
    /// The wait gives the task's turn away and does not keep its thread:
    /// the slots it waits for may be held by requests of the same thread --
    /// an io_uring worker's, with a ring's worth of commands out at once --
    /// which free them only when they run. A wait that kept the thread
    /// waited for them until its deadline.
    async fn claim_run(&self, n: usize, deadline: u64) -> Option<u32> {
        let mut turns = 0u32;
        loop {
            let free = self.free.load(Ordering::Acquire);
            if let Some(take) = pick_run(free, self.slots, n) {
                if self
                    .free
                    .compare_exchange(free, free & !take, Ordering::AcqRel, Ordering::Relaxed)
                    .is_ok()
                {
                    return Some(take);
                }
                continue;
            }
            if self.dead.load(Ordering::Acquire) || now_ms() > deadline {
                return None;
            }
            if self.pump() == 0 {
                turns = turns.saturating_add(1);
                if turns < 64 {
                    kernel_hal::thread::yield_now().await;
                } else {
                    let soon = kernel_hal::timer::timer_now() + Duration::from_micros(500);
                    kernel_hal::thread::sleep_until(soon).await;
                }
            }
        }
    }

    /// The most data an NVMe command carries on this link.
    fn nvme_max_data(&self) -> usize {
        (self.slots * self.slot_len).saturating_sub(NVME_DATA_AT)
    }

    /// Pass `cmd` through to the driver's controller, `data` going to it
    /// and coming back as its opcode says, the task asleep meanwhile.
    async fn nvme_async(&self, cmd: NvmeCommand, data: &mut [u8]) -> DeviceResult<NvmeAnswer> {
        if self.nsid == 0 {
            return Err(DeviceError::NotSupported);
        }
        if data.len() > self.nvme_max_data() {
            return Err(DeviceError::InvalidParam);
        }
        let n = (NVME_DATA_AT + data.len()).div_ceil(self.slot_len);
        let deadline = now_ms() + REPLY_TIMEOUT_MS;
        let run = self
            .claim_run(n, deadline)
            .await
            .ok_or(DeviceError::IoError)?;
        let slot = run.trailing_zeros() as usize;
        self.tails[slot].store(run & !(1 << slot), Ordering::Release);
        let part = [Part {
            slot,
            at: 0,
            len: 0,
        }];
        let off = slot * self.slot_len;
        let mut entry = [0u8; 64];
        for (i, w) in cmd.dw.iter().enumerate() {
            entry[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
        }
        let mut staged = self.window.write(off, &entry);
        if staged.is_ok() && cmd.data_out() && !data.is_empty() {
            staged = self.window.write(off + NVME_DATA_AT, data);
        }
        if let Err(e) = staged {
            warn!("served disk: writing the window: {e:?}");
            self.answers[slot].store(FAILED, Ordering::Release);
            self.release(&part);
            return Err(DeviceError::IoError);
        }
        let seq = self.next_id.fetch_add(1, Ordering::Relaxed);
        let id = (seq << SLOT_BITS) | slot as u32;
        self.expect[slot].store(id, Ordering::Release);
        self.statuses[slot].store(0, Ordering::Release);
        self.answers[slot].store(PENDING, Ordering::Release);
        let m = encode(OP_NVME, id, data.len() as u32, off as u32, cmd.admin as u64);
        if let Err(sent) = self.send(&m, 1, deadline) {
            self.unsend(&part, sent);
            return Err(DeviceError::IoError);
        }
        let answered = self.sleep_on(&part, deadline).await;
        let status = self.statuses[slot].load(Ordering::Acquire);
        let r = match answered {
            Ok(()) => Ok(0u16),
            Err(_) if self.answers[slot].load(Ordering::Acquire) != FAILED => {
                Err(DeviceError::IoError)
            }
            Err(_) if status > 0 => Ok(status as u16),
            Err(_) if status == ZxError::NOT_SUPPORTED as i64 => Err(DeviceError::NotSupported),
            Err(_)
                if status == ZxError::INVALID_ARGS as i64
                    || status == ZxError::OUT_OF_RANGE as i64 =>
            {
                Err(DeviceError::InvalidParam)
            }
            Err(_) => Err(DeviceError::IoError),
        };
        let r = r.and_then(|status| {
            let mut back = [0u8; 8];
            self.window
                .read(off, &mut back)
                .map_err(|_| DeviceError::IoError)?;
            if cmd.data_in() && !data.is_empty() {
                self.window
                    .read(off + NVME_DATA_AT, data)
                    .map_err(|_| DeviceError::IoError)?;
            }
            Ok(NvmeAnswer {
                status,
                result: u64::from_le_bytes(back),
            })
        });
        self.release(&part);
        r
    }

    /// Ask the driver to flush the device, and wait until it has.
    fn flush_device(&self) -> DeviceResult {
        let (part, deadline) = self.send_flush()?;
        let answered = self.wait_yielding(&part, deadline);
        self.release(&part);
        answered
    }

    /// Empty the answered parts with `after` (a read) and give their slots
    /// back.
    fn finish(
        &self,
        parts: &[Part],
        answered: DeviceResult,
        after: &mut impl FnMut(usize, usize, usize) -> DeviceResult,
    ) -> DeviceResult {
        let mut r = answered;
        if r.is_ok() {
            for p in parts {
                r = after(p.slot * self.slot_len, p.at, p.len);
                if r.is_err() {
                    break;
                }
            }
        }
        self.release(parts);
        r
    }

    /// `len` bytes at `block_id`, in as many slots at once as are free,
    /// waiting with the CPU kept. `before` fills a slot's part of the window
    /// (a write), `after` empties it (a read): `(window offset, offset in the
    /// caller's buffer, length)`.
    fn transfer(
        &self,
        op: u32,
        block_id: usize,
        len: usize,
        mut before: impl FnMut(usize, usize, usize) -> DeviceResult,
        mut after: impl FnMut(usize, usize, usize) -> DeviceResult,
    ) -> DeviceResult {
        if !in_range(block_id as u64, len, self.sectors) {
            debug!("served disk: {len} bytes at sector {block_id} refused");
            return Err(DeviceError::InvalidParam);
        }
        let deadline = now_ms() + REPLY_TIMEOUT_MS;
        let mut done = 0;
        while done < len {
            let (parts, k) = self.submit(op, block_id, len, &mut done, deadline, &mut before)?;
            let parts = &parts[..k];
            let answered = self.wait(parts, deadline);
            self.finish(parts, answered, &mut after)?;
        }
        Ok(())
    }

    /// A read, the task asleep while the driver works: what `pread` on the
    /// node awaits.
    async fn read_async(&self, block_id: usize, buf: &mut [u8]) -> DeviceResult {
        let len = buf.len();
        if !in_range(block_id as u64, len, self.sectors) {
            debug!("served disk: {len} bytes at sector {block_id} refused");
            return Err(DeviceError::InvalidParam);
        }
        let window = &self.window;
        let mut after = |off: usize, at: usize, n: usize| {
            window.read(off, &mut buf[at..at + n]).map_err(|e| {
                warn!("served disk: reading the window: {e:?}");
                DeviceError::IoError
            })
        };
        let deadline = now_ms() + REPLY_TIMEOUT_MS;
        let mut done = 0;
        while done < len {
            let (parts, k) = self.submit(
                OP_READ,
                block_id,
                len,
                &mut done,
                deadline,
                &mut |_, _, _| Ok(()),
            )?;
            let parts = &parts[..k];
            let answered = self.wait_async(parts, deadline).await;
            self.finish(parts, answered, &mut after)?;
        }
        Ok(())
    }

    /// A write, the task asleep while the driver works: [`read_async`]'s
    /// other half.
    ///
    /// [`read_async`]: Self::read_async
    async fn write_async(&self, block_id: usize, buf: &[u8]) -> DeviceResult {
        let len = buf.len();
        if !in_range(block_id as u64, len, self.sectors) {
            debug!("served disk: {len} bytes at sector {block_id} refused");
            return Err(DeviceError::InvalidParam);
        }
        let window = &self.window;
        let mut before = |off: usize, at: usize, n: usize| {
            window.write(off, &buf[at..at + n]).map_err(|e| {
                warn!("served disk: writing the window: {e:?}");
                DeviceError::IoError
            })
        };
        let deadline = now_ms() + REPLY_TIMEOUT_MS;
        let mut done = 0;
        while done < len {
            let (parts, k) =
                self.submit(OP_WRITE, block_id, len, &mut done, deadline, &mut before)?;
            let parts = &parts[..k];
            let answered = self.wait_async(parts, deadline).await;
            self.finish(parts, answered, &mut |_, _, _| Ok(()))?;
        }
        Ok(())
    }

    /// [`flush_device`](Self::flush_device), the task asleep until the
    /// device has: a flush takes as long as the disk under it, which is no
    /// time to keep a CPU looking.
    async fn flush_async(&self) -> DeviceResult {
        let (part, deadline) = self.send_flush()?;
        let answered = self.sleep_on(&part, deadline).await;
        self.release(&part);
        answered
    }

    /// What `parts` came back as: `None` while any is still out.
    fn verdict(&self, parts: &[Part]) -> Option<DeviceResult> {
        let mut failed = false;
        for p in parts {
            match self.answers[p.slot].load(Ordering::Acquire) {
                PENDING => return None,
                FAILED => failed = true,
                _ => {}
            }
        }
        Some(if failed {
            Err(DeviceError::IoError)
        } else {
            Ok(())
        })
    }

    /// The start of a wait: for [`LOOK_US`], keep reading replies instead of
    /// sleeping. Only while these are the only requests out (with more, one
    /// wake brings a batch, and the CPU is better spent on the others), and
    /// only when the last looks paid: see [`after_look`]. `None` when the
    /// answer is still out.
    fn look(&self, parts: &[Part]) -> Option<DeviceResult> {
        let skip = self.look_skip.load(Ordering::Relaxed);
        if skip > 0 {
            self.look_skip.store(skip - 1, Ordering::Relaxed);
            return None;
        }
        let all = ((1u64 << self.slots) - 1) as u32;
        let until = kernel_hal::timer::timer_now() + Duration::from_micros(LOOK_US);
        let found = loop {
            if let Some(r) = self.verdict(parts) {
                break Some(r);
            }
            if self.pump() > 0 {
                continue;
            }
            let out = (!self.free.load(Ordering::Relaxed) & all).count_ones() as usize;
            if out > parts.len() {
                // Not a miss: nothing was learnt about the driver.
                return None;
            }
            if self.dead.load(Ordering::Acquire) || kernel_hal::timer::timer_now() > until {
                break None;
            }
            open_interrupt_window();
        };
        let (skip, backoff) =
            after_look(found.is_some(), self.look_backoff.load(Ordering::Relaxed));
        self.look_skip.store(skip, Ordering::Relaxed);
        self.look_backoff.store(backoff, Ordering::Relaxed);
        found
    }

    /// [`Link::wait`], asleep: on the FIFO's replies, and on whichever
    /// other waiter reads ours first.
    async fn wait_async(&self, parts: &[Part], deadline: u64) -> DeviceResult {
        if let Some(r) = self.look(parts) {
            return r;
        }
        self.sleep_on(parts, deadline).await
    }

    /// [`wait_async`](Self::wait_async) without the look, for what is
    /// known to take long.
    async fn sleep_on(&self, parts: &[Part], deadline: u64) -> DeviceResult {
        let fifo: Arc<dyn KernelObject> = self.fifo.clone();
        loop {
            if let Some(r) = self.verdict(parts) {
                return r;
            }
            if self.pump() > 0 {
                continue;
            }
            if self.dead.load(Ordering::Acquire) {
                return Err(DeviceError::IoError);
            }
            if now_ms() > deadline {
                warn!("served disk: a request was not answered in time");
                return Err(DeviceError::IoError);
            }
            // Pinned here, in this future, not boxed: two allocations and two
            // frees fewer for every sleep of every request. No timer of its
            // own for the deadline: the link's watch wakes whoever sleeps
            // every [`WATCH_EVERY`], and the look above it says when it is
            // past.
            let replies = core::pin::pin!(fifo.wait_signal(Signal::READABLE | Signal::PEER_CLOSED));
            Asleep {
                disk: self,
                parts,
                replies,
            }
            .await;
        }
    }
}

/// One sleep of [`Link::wait_async`]: over when a reply is there to
/// read, when another waiter has read one of ours, or when the link's
/// watch looks in.
struct Asleep<'a, 'f, R> {
    disk: &'a Link,
    parts: &'a [Part],
    replies: Pin<&'f mut R>,
}

impl<R: Future> Future for Asleep<'_, '_, R> {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        // Waker first, then the look: a reply read by another waiter between
        // the two is seen here, and one read after wakes this task.
        for p in self.parts {
            *self.disk.wakers[p.slot].lock() = Some(cx.waker().clone());
        }
        if self.disk.verdict(self.parts).is_some() {
            return Poll::Ready(());
        }
        // And whether the link was closed. `close` sets `dead` and then takes
        // the wakers, so a close before the wakers above were put is seen
        // here, and one after wakes this task. Without this look a close that
        // came between `sleep_on`'s look at `dead` and this first poll found
        // no waker to wake, and nothing else would: the watch that wakes
        // sleepers stops at the close, and a hung driver's end of the FIFO is
        // still open. The request slept for good instead of going to the next
        // driver.
        if self.disk.is_dead() {
            return Poll::Ready(());
        }
        if self.replies.as_mut().poll(cx).is_ready() {
            return Poll::Ready(());
        }
        Poll::Pending
    }
}

impl Link {
    /// Nothing will be answered on this link again: its driver is gone.
    fn is_dead(&self) -> bool {
        self.dead.load(Ordering::Acquire)
    }

    /// Wake whoever sleeps on an answer, to look at its deadline.
    fn wake_sleepers(&self) {
        let free = self.free.load(Ordering::Relaxed);
        for (slot, waker) in self.wakers[..self.slots].iter().enumerate() {
            if free & (1 << slot) != 0 {
                continue;
            }
            if let Some(w) = waker.lock().as_ref() {
                w.wake_by_ref();
            }
        }
    }

    /// The process that answers on this link, and how it is ended when it
    /// hangs.
    fn killed_with(&self, kill: Kill) {
        *self.kill.lock() = Some(kill);
    }

    /// Whether a request is waiting for its answer.
    fn waiting(&self) -> bool {
        let free = self.free.load(Ordering::Acquire);
        (0..self.slots).any(|slot| {
            free & (1 << slot) == 0 && self.answers[slot].load(Ordering::Acquire) == PENDING
        })
    }

    /// The link's look every [`WATCH_EVERY`], at `now`: a driver that has
    /// said nothing for [`HUNG_AFTER_MS`] while a request waits is hung. It
    /// is killed and the link closed, so that what waits on it is made
    /// again with the next driver, which init starts. Whether it was.
    fn watch(&self, now: u64) -> bool {
        if self.is_dead() {
            return false;
        }
        // An answer still in the FIFO is an answer: the driver is not
        // silent. It is left there for the request to read: a reply this
        // read would leave a request that waits on the FIFO's signal asleep
        // until something else wakes it (a 4k read took twice as long in
        // half the runs when the watch read the replies itself).
        let unread = self.fifo.signal().contains(Signal::READABLE);
        let answers = self.answers_seen.load(Ordering::Relaxed);
        let waiting = self.waiting() && !unread;
        if !self.quiet.lock().look(now, waiting, answers) {
            return false;
        }
        warn!(
            "served disk: the driver has answered nothing for {} s while a request waits: \
             it is killed, and what waits goes to the next",
            HUNG_AFTER_MS / 1000
        );
        let kill = self.kill.lock().take();
        if let Some(kill) = kill {
            kill();
        }
        self.close();
        true
    }

    /// The driver is gone: say so to whoever sleeps on an answer.
    fn close(&self) {
        self.dead.store(true, Ordering::SeqCst);
        // A wait that keeps the CPU is parked until kicked (`wait_yielding`),
        // and a hung driver's FIFO raises nothing: kick it, or it looks at
        // `dead` only when its CPU next comes out of a halt.
        for parked in &self.parked[..self.slots] {
            parked.kick();
        }
        for waker in &self.wakers[..self.slots] {
            let asleep = waker.lock().take();
            if let Some(w) = asleep {
                w.wake();
            }
        }
    }

    fn read(&self, block_id: usize, buf: &mut [u8]) -> DeviceResult {
        let window = &self.window;
        self.transfer(
            OP_READ,
            block_id,
            buf.len(),
            |_, _, _| Ok(()),
            |off, at, n| {
                window.read(off, &mut buf[at..at + n]).map_err(|e| {
                    warn!("served disk: reading the window: {e:?}");
                    DeviceError::IoError
                })
            },
        )
    }

    fn write(&self, block_id: usize, buf: &[u8]) -> DeviceResult {
        let window = &self.window;
        self.transfer(
            OP_WRITE,
            block_id,
            buf.len(),
            |off, at, n| {
                window.write(off, &buf[at..at + n]).map_err(|e| {
                    warn!("served disk: writing the window: {e:?}");
                    DeviceError::IoError
                })
            },
            |_, _, _| Ok(()),
        )
    }
}

/// How long a disk whose driver died waits for the next one before it
/// starts refusing requests. The same as a served network card's wait, for
/// the same reason: longer than the longest pause `eclipse-init` puts
/// between two starts of a service that keeps dying (8 s).
const DRIVER_GRACE: Duration = Duration::from_secs(10);

/// The link of the moment, and whose turn it is.
struct Driven {
    link: Arc<Link>,
    seat: Seat<Link>,
}

/// A disk behind a FIFO: a [`Link`] at a time, one per driver.
///
/// When its driver dies the disk stays, with the device node and whatever
/// is mounted on it: a request that was out with the dead driver, and any
/// that comes while there is none, waits for the next driver and is made
/// again from the start with it. Reading twice is reading; a write made
/// twice writes the same bytes to the same sectors, and none after it was
/// acknowledged in between, because the first never was. Only when no driver
/// comes within [`DRIVER_GRACE`] do requests fail, as they did at once
/// before -- and a driver that comes later still finds the disk.
/// The longest `maker\0model` a driver can hand over, in bytes. Eight and
/// sixteen characters is what a SCSI INQUIRY carries, and an ATA or NVMe
/// IDENTIFY is not much longer; the cap is there so that a driver cannot ask
/// the kernel to copy in a megabyte.
const MAKER_MODEL_MAX: usize = 128;

pub(super) struct ServedDisk {
    sectors: u64,
    /// What the node is called after: `virtio-blk-served` (a `vdX`) or
    /// `nvme-served` (an `nvmeNn1`), by the kind of the device behind it.
    name: &'static str,
    driven: lock::Mutex<Driven>,
    /// No driver, and none came in time: requests fail instead of waiting.
    gone: AtomicBool,
    stats: IoStats,
    /// A request has already been reported for waiting with kernel locks
    /// held (see [`ServedDisk::note_held_locks`]): once is enough.
    held_told: AtomicBool,
    /// What the driver said the disk is (its maker and its model), for
    /// `/sys/block/<disk>/device/{vendor,model}`. The kernel never asked the
    /// device: the driver that holds it did, and said so when it served it.
    maker_model: lock::Mutex<Option<(String, String)>>,
    /// The disk itself is gone, not just its driver: no later driver takes
    /// this node over, because there is nothing behind it to take over.
    /// Written and read under `driven`, so that a driver cannot sit down in
    /// the moment between the decision to retire the disk and the node
    /// going away.
    retired: AtomicBool,
}

impl ServedDisk {
    fn new(
        link: Arc<Link>,
        name: &'static str,
        maker_model: Option<(String, String)>,
    ) -> (Self, usize) {
        let mut seat = Seat::new();
        let turn = seat.sit(link.clone()).unwrap_or(0);
        let disk = Self {
            sectors: link.sectors,
            name,
            driven: lock::Mutex::new(Driven { link, seat }),
            gone: AtomicBool::new(false),
            stats: IoStats::new(),
            held_told: AtomicBool::new(false),
            maker_model: lock::Mutex::new(maker_model),
            retired: AtomicBool::new(false),
        };
        (disk, turn)
    }

    /// What a driver that took the disk over says it is. A driver that says
    /// nothing leaves what the one before it said: the disk did not change,
    /// and a name is better than no name.
    fn say_what_it_is(&self, what: Option<(String, String)>) {
        if let Some(what) = what {
            *self.maker_model.lock() = Some(what);
        }
    }

    fn link(&self) -> Arc<Link> {
        self.driven.lock().link.clone()
    }

    /// The next driver's link takes over. Its turn, or why not: the disk
    /// has a driver, or this is another disk.
    fn drive(&self, link: Arc<Link>) -> ZxResult<usize> {
        let mut driven = self.driven.lock();
        // Its node is on its way off the kernel's list: whoever comes now
        // comes for the disk plugged in after it, which is a disk of its
        // own.
        if self.retired.load(Ordering::Acquire) {
            return Err(ZxError::BAD_STATE);
        }
        if link.sectors != self.sectors {
            return Err(ZxError::INVALID_ARGS);
        }
        // Its end of the FIFO may have closed a moment ago, with nothing
        // on this side having looked yet.
        driven.link.pump();
        if driven.link.is_dead() {
            let last = driven.link.clone();
            driven.seat.leave(&last);
        }
        let turn = driven
            .seat
            .sit(link.clone())
            .ok_or(ZxError::ALREADY_BOUND)?;
        driven.link = link;
        self.gone.store(false, Ordering::Release);
        Ok(turn)
    }

    /// The driver behind `link` is gone.
    fn undrive(&self, link: &Arc<Link>) {
        link.close();
        self.driven.lock().seat.leave(link);
    }

    /// Nobody took the disk since the driver of turn `turn` went: stop
    /// making requests wait.
    ///
    /// `disk_went` says that what ended is the disk and not its driver, and
    /// then the disk is retired too: there is nothing behind the node, so no
    /// later driver can take it over. With `false` the node stays, which is
    /// what a driver that died and is being restarted finds when it comes
    /// back, late or not.
    ///
    /// Whether this call is the one that retired it, which is what says who
    /// takes the node off the kernel's list (see [`forget`]).
    fn give_up(&self, turn: usize, disk_went: bool) -> bool {
        let driven = self.driven.lock();
        if !driven.seat.empty_since(turn) {
            return false;
        }
        self.gone.store(true, Ordering::Release);
        disk_went && !self.retired.swap(true, Ordering::AcqRel)
    }

    /// Retire the disk if no driver holds it, for a disk that is in the way
    /// of another: a different disk plugged into the same place.
    ///
    /// Whether this call retired it. A disk with a live driver is not
    /// retired: two drivers of one place at once is a mistake of theirs,
    /// and the one already serving keeps it.
    fn retire_if_idle(&self) -> bool {
        let driven = self.driven.lock();
        // Its end of the FIFO may have closed a moment ago, with nothing on
        // this side having looked yet.
        driven.link.pump();
        if !driven.link.is_dead() {
            return false;
        }
        self.gone.store(true, Ordering::Release);
        !self.retired.swap(true, Ordering::AcqRel)
    }

    /// The link that took over from `old`, if one has; `Err` when none
    /// will, `Ok(None)` while that is not known.
    fn after(&self, old: &Arc<Link>) -> Result<Option<Arc<Link>>, DeviceError> {
        let link = self.link();
        if !Arc::ptr_eq(&link, old) {
            return Ok(Some(link));
        }
        if self.gone.load(Ordering::Acquire) {
            return Err(DeviceError::IoError);
        }
        Ok(None)
    }

    /// `request` on the driver of the moment, and again on the next one
    /// each time the driver dies under it.
    fn retried<T>(
        &self,
        mut request: impl FnMut(&Link) -> Result<T, DeviceError>,
    ) -> Result<T, DeviceError> {
        self.note_held_locks();
        let mut link = self.link();
        loop {
            let r = request(&link);
            if r.is_ok() || !link.is_dead() {
                return r;
            }
            link = {
                let mut away = SyncWait::new();
                loop {
                    match self.after(&link)? {
                        Some(next) => break next,
                        None => between_looks(&mut away),
                    }
                }
            };
        }
    }
}

/// The lock depth every task runs at, with no lock of its own: 0, on every
/// CPU. It was measured as 1 once, on the boot CPU, which held a DRM list
/// read guard that `primary_main` never dropped; the other CPUs were at 0
/// all along, so a request there with one lock held went unreported.
const TASK_LOCK_DEPTH: i32 = 0;

/// How many callers [`ServedDisk::note_held_locks`] names: enough to get
/// past the block layer to whoever holds the lock.
const HELD_CALLERS: usize = 12;

/// The return addresses of this call's callers, nearest first, by the frame
/// pointers (x86_64 keeps them: `frame-pointer` in its target). How many.
///
/// The chain is this thread's own, live below this frame, so each step only
/// has to be a kernel stack word a little above the last: a frame further
/// than 64 KiB on is not one, and the walk stops rather than read it.
#[cfg(all(target_os = "none", target_arch = "x86_64"))]
fn callers_here(out: &mut [u64]) -> usize {
    use kernel_hal::kaddr::{is_kernel_stack_qword, is_kernel_text};
    let mut rbp: u64;
    // SAFETY: reads the frame pointer register.
    unsafe { core::arch::asm!("mov {}, rbp", out(reg) rbp, options(nomem, nostack)) };
    let mut n = 0;
    while n < out.len() && is_kernel_stack_qword(rbp) {
        // SAFETY: a frame record of this thread's live stack, checked above
        // and by the bound below.
        let (next, ret) = unsafe {
            (
                core::ptr::read_volatile(rbp as *const u64),
                core::ptr::read_volatile((rbp + 8) as *const u64),
            )
        };
        if !is_kernel_text(ret) {
            break;
        }
        out[n] = ret;
        n += 1;
        if next <= rbp || next - rbp > 64 * 1024 {
            break;
        }
        rbp = next;
    }
    n
}

/// Elsewhere there is no frame chain to walk: the warning names no callers.
#[cfg(not(all(target_os = "none", target_arch = "x86_64")))]
fn callers_here(_out: &mut [u64]) -> usize {
    0
}

impl ServedDisk {
    /// Say, once for the disk, that a request came with kernel locks held.
    ///
    /// The request gives the CPU away until its driver answers, since only
    /// then does the driver's process run; a task that then spins on one of
    /// the caller's locks -- a kernel filesystem's periodic commit, a second
    /// writer -- never gives it back, and the CPU hangs with nothing on the
    /// console but "spinlock stuck" much later. This names the disk and the
    /// depth at the moment the hazard starts. Nothing changes for the
    /// request.
    fn note_held_locks(&self) {
        let depth = lock::lock_depth() - TASK_LOCK_DEPTH;
        if depth > 0 && !self.held_told.swap(true, Ordering::AcqRel) {
            let mut callers = [0u64; HELD_CALLERS];
            let n = callers_here(&mut callers);
            let mut chain = alloc::string::String::new();
            for &ret in &callers[..n] {
                use core::fmt::Write;
                let _ = write!(chain, "\n  from {}", kernel_hal::ksyms::Addr(ret));
            }
            // Error, not warn: the boot's log level is `error`, and this is
            // what to read when the machine hangs later.
            error!(
                "served disk ({}): a request waits for its driver with {depth} kernel lock(s) \
                 held; a task that spins on one of them meanwhile hangs this CPU, as the \
                 driver's process never runs{chain}",
                self.name
            );
        }
    }

    /// The driver died under a request that sleeps: asleep until the next
    /// one, or until it is known that none comes.
    async fn next_driver(&self, old: &Arc<Link>) -> Result<Arc<Link>, DeviceError> {
        loop {
            if let Some(next) = self.after(old)? {
                return Ok(next);
            }
            let soon = kernel_hal::timer::timer_now() + NEXT_DRIVER_STEP;
            kernel_hal::thread::sleep_until(soon).await;
        }
    }
}

impl Scheme for ServedDisk {
    fn name(&self) -> &str {
        // The family of the device behind it, so the node is what the
        // kernel's own driver would have made: a `vdX` for a virtio disk,
        // an `nvmeNn1` for an NVMe one.
        self.name
    }
}

impl BlockScheme for ServedDisk {
    fn maker_model(&self) -> Option<(String, String)> {
        self.maker_model.lock().clone()
    }

    fn read_block(&self, block_id: usize, buf: &mut [u8]) -> DeviceResult {
        let len = buf.len();
        let r = self.retried(|link| link.read(block_id, buf));
        self.stats.note_read(&r, len);
        r
    }

    fn write_block(&self, block_id: usize, buf: &[u8]) -> DeviceResult {
        let r = self.retried(|link| link.write(block_id, buf));
        self.stats.note_write(&r, buf.len());
        r
    }

    fn read_block_async<'a>(
        &'a self,
        block_id: usize,
        buf: &'a mut [u8],
    ) -> Option<BlockReadFuture<'a>> {
        Some(Box::pin(async move {
            let len = buf.len();
            let mut link = self.link();
            let r = loop {
                let r = link.read_async(block_id, buf).await;
                if r.is_ok() || !link.is_dead() {
                    break r;
                }
                link = match self.next_driver(&link).await {
                    Ok(next) => next,
                    Err(e) => break Err(e),
                };
            };
            self.stats.note_read(&r, len);
            r
        }))
    }

    fn write_block_async<'a>(
        &'a self,
        block_id: usize,
        buf: &'a [u8],
    ) -> Option<BlockReadFuture<'a>> {
        Some(Box::pin(async move {
            let mut link = self.link();
            let r = loop {
                let r = link.write_async(block_id, buf).await;
                if r.is_ok() || !link.is_dead() {
                    break r;
                }
                link = match self.next_driver(&link).await {
                    Ok(next) => next,
                    Err(e) => break Err(e),
                };
            };
            self.stats.note_write(&r, buf.len());
            r
        }))
    }

    fn flush_async(&self) -> Option<BlockReadFuture<'_>> {
        Some(Box::pin(async move {
            let mut link = self.link();
            loop {
                let r = link.flush_async().await;
                if r.is_ok() || !link.is_dead() {
                    return r;
                }
                link = self.next_driver(&link).await?;
            }
        }))
    }

    /// The whole window: a request that long goes out on every slot at
    /// once.
    fn max_transfer(&self) -> Option<usize> {
        let link = self.link();
        Some(link.slots * link.slot_len)
    }

    fn nvme_nsid(&self) -> Option<u32> {
        let nsid = self.link().nsid;
        (nsid != 0).then_some(nsid)
    }

    fn nvme_max_data(&self) -> usize {
        self.link().nvme_max_data()
    }

    /// Not made again with the next driver when this one dies under it, as
    /// a read or a write is: a command may not be one to make twice.
    fn nvme_passthru<'a>(&'a self, cmd: NvmeCommand, data: &'a mut [u8]) -> Option<NvmeFuture<'a>> {
        self.nvme_nsid()?;
        Some(Box::pin(async move {
            let link = self.link();
            link.nvme_async(cmd, data).await
        }))
    }

    fn flush(&self) -> DeviceResult {
        // The driver answers a write once the device has taken it, which
        // with a write cache is before it is on the disk: this is what puts
        // it there. A driver whose device has no cache answers at once. One
        // that died took its device's cache with it only as far as the
        // reset: what it had acknowledged, the device had.
        self.retried(|link| link.flush_device())
    }

    fn block_count(&self) -> usize {
        self.sectors as usize
    }

    fn io_stats(&self) -> Option<IoSnapshot> {
        Some(self.stats.snapshot())
    }
}

/// How often a sleeping read looks for the next driver.
const NEXT_DRIVER_STEP: Duration = Duration::from_millis(5);

/// The disks that have been served from a device the kernel left to
/// userspace, by that device's kind, its place among the reserved devices
/// of that kind, and which of its disks it is (the port of an AHCI
/// controller; 0 for a device with one): what a second driver of the same
/// device is given instead of a new disk.
static DISKS: lock::Mutex<Vec<(ReservedPlace, Arc<ServedDisk>)>> = lock::Mutex::new(Vec::new());

/// A reserved device's kind, its place among the reserved devices of that
/// kind, and which of its disks.
type ReservedPlace = (&'static str, usize, usize);

/// The kinds of reserved device a process can serve as a disk, with the
/// name each one's node is made after.
const DISK_KINDS: [(&str, &str); 4] = [
    (kernel_hal::drivers::user::VIRTIO_BLK, "virtio-blk-served"),
    (kernel_hal::drivers::user::NVME, "nvme-served"),
    // Not `nvme` nor `virtio`: an `sdX`, as a SATA disk is named.
    (kernel_hal::drivers::user::AHCI, "ahci-served"),
    // A USB disk on an xHCI controller (its root port says which): an
    // `sdX` too, as the kernel's own USB disks are.
    (kernel_hal::drivers::user::XHCI, "usbdisk-served"),
];

/// Take a retired disk off the kernel: its node goes, and the place it held
/// is free for the next disk plugged into it.
///
/// Only whoever retired the disk comes here (the one call of
/// [`ServedDisk::give_up`] or [`ServedDisk::retire_if_idle`] that returned
/// `true`), so a node is taken away once.
///
/// Nothing did this before, and a pendrive pulled out stayed in
/// `/sys/block` and `/dev` for as long as the machine was up: whoever
/// listed the disks (`lsblk`, a window that grabs images to sticks) was
/// shown one that is not there, and the place stayed taken, so the next
/// stick in that port could not be served at all unless it happened to
/// measure the same.
fn forget(key: Option<ReservedPlace>, disk: &Arc<ServedDisk>) {
    if let Some(key) = key {
        let mut disks = DISKS.lock();
        if let Some(at) = disks
            .iter()
            .position(|(k, d)| *k == key && Arc::ptr_eq(d, disk))
        {
            disks.remove(at);
        }
    }
    if kernel_hal::drivers::hotplug::remove(&Device::Block(disk.clone())) {
        warn!("served disk: it is gone; its node goes with it");
    }
}

/// `disk` takes the place `key`, and any retired disk of that place leaves
/// it.
///
/// Whoever retires a disk takes it off the list itself ([`forget`]), but it
/// is on its way there and the stick for the place may already be plugged
/// in: a stale entry left in front of this one would hide it from the next
/// driver, because a place is looked up by its key and nothing else.
fn take_place(key: ReservedPlace, disk: &Arc<ServedDisk>) {
    let mut disks = DISKS.lock();
    disks.retain(|(k, d)| *k != key || !d.retired.load(Ordering::Acquire));
    disks.push((key, disk.clone()));
}

/// How long a disk whose FIFO just closed waits for another driver, given
/// whether what ended is the disk itself (its driver is still running).
///
/// A driver that is still there did not die: what closed is the disk, which
/// on a USB controller is a stick pulled out of it. Waiting
/// [`DRIVER_GRACE`] for a driver that is already running only keeps a node
/// nobody can read around for ten seconds longer.
fn grace_for(disk_went: bool) -> Duration {
    if disk_went {
        Duration::ZERO
    } else {
        DRIVER_GRACE
    }
}

/// `maker\0model` as the driver wrote it, or `None` when it said nothing.
///
/// Read with [`UserInPtr`](kernel_hal::user::UserInPtr) and never
/// dereferenced: an address of a process that is not mapped takes the
/// machine down here, where userspace only meant to pass a bad pointer.
fn read_maker_model(at: usize, len: usize) -> ZxResult<Option<(String, String)>> {
    if at == 0 || len == 0 {
        return Ok(None);
    }
    if len > MAKER_MODEL_MAX {
        return Err(ZxError::INVALID_ARGS);
    }
    let raw = kernel_hal::user::UserInPtr::<u8>::from(at)
        .read_array(len)
        .map_err(|_| ZxError::INVALID_ARGS)?;
    let text = core::str::from_utf8(&raw).map_err(|_| ZxError::INVALID_ARGS)?;
    parse_maker_model(text)
}

/// The two halves of what [`read_maker_model`] copied in, which is the part
/// of it that does not need a process to read from.
fn parse_maker_model(text: &str) -> ZxResult<Option<(String, String)>> {
    let mut parts = text.split('\0');
    let (Some(maker), Some(model), None) = (parts.next(), parts.next(), parts.next()) else {
        return Err(ZxError::INVALID_ARGS);
    };
    let (maker, model) = (maker.trim(), model.trim());
    if maker.is_empty() && model.is_empty() {
        return Ok(None);
    }
    Ok(Some((maker.into(), model.into())))
}

/// [`ECLIPSE_BLOCK_SERVE`](super::ECLIPSE_BLOCK_SERVE): `args[0]` the FIFO end
/// the kernel keeps, `args[1]` the data window, `args[2]` the disk's size in
/// sectors, `args[3]` which of the device's disks it is (an AHCI port; 0
/// for a device with one disk). Both handles are the kernel's from here on,
/// whatever the answer.
///
/// A process that holds a reserved disk (`udriver=virtio-blk@N`, claimed)
/// serves that disk: the first time it becomes a device node, and every
/// driver after the first takes the node over, with what is mounted on it.
/// A disk served by a process that holds none has no next driver.
pub(super) fn block_serve(proc: &Arc<Process>, args: &[usize; 6]) -> ZxResult {
    let fifo = proc.get_object_with_rights::<Fifo>(args[0] as u32, Rights::READ | Rights::WRITE);
    let window =
        proc.get_object_with_rights::<VmObject>(args[1] as u32, Rights::READ | Rights::WRITE);
    // The handles go before either lookup's answer is looked at: "both are
    // the kernel's whatever the answer", as `fs_serve` and `dev_serve` do. A
    // `?` first handed them back on a refused lookup but not on a refused
    // `Link::new`, so the same call kept or took them depending on which check
    // failed.
    let _ = proc.remove_handle(args[0] as u32);
    let _ = proc.remove_handle(args[1] as u32);
    let (fifo, window) = (fifo?, window?);
    // `args[3]`: which of the device's disks this is in its low half, and in
    // its high half the NVMe namespace the driver passes commands through
    // to (0 for a driver that does not).
    let nsid = (args[3] as u64 >> 32) as u32;
    let link = Arc::new(Link::new(fifo.clone(), window, args[2] as u64, nsid)?);
    // Who serves it, to tell a disk pulled out from a driver that died: the
    // first leaves the driver running, and then nothing is coming back for
    // this disk.
    let server = Arc::downgrade(proc);
    let pid = proc.id() as usize;
    let hung = Arc::downgrade(proc);
    // What it holds must not wait for a disk to come back: it may be this
    // one.
    linux_object::swap_reclaim::keep_resident(proc.id());
    link.killed_with(Box::new(move || {
        if let Err(e) = linux_object::process::kill_hung_server(&hung, "served disk") {
            warn!("served disk: the hung driver {pid} was not killed: {e:?}");
        }
    }));
    // `args[4]`/`args[5]`: what the driver says the disk is, as
    // `maker\0model` in UTF-8, and how long it is. Zero is a driver that
    // does not say (every driver did until this existed), and the disk is
    // served all the same: it has a name, not an identity.
    let maker_model = read_maker_model(args[4], args[5])?;
    let unit = args[3] & 0xffff_ffff;
    let device = DISK_KINDS.iter().find_map(|(kind, _)| {
        super::device_claim::held_by(proc, kind).map(|index| (*kind, index, unit))
    });
    let name = device
        .and_then(|(kind, _, _)| DISK_KINDS.iter().find(|(k, _)| *k == kind))
        .map_or(DISK_KINDS[0].1, |(_, name)| *name);
    let known = device.and_then(|key| {
        let disks = DISKS.lock();
        disks
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, d)| d.clone())
    });
    // A disk that is known at this place but is not this disk -- another
    // stick in the same port, of another size -- gives the place up, if
    // nothing is driving it any more: what is plugged in now is a disk of
    // its own, with its own node. Before this it was an `INVALID_ARGS` and
    // the stick was simply not served.
    let known = match known {
        Some(disk) => match disk.drive(link.clone()) {
            Ok(turn) => Some((disk, turn)),
            // Its node is already on its way out: this is the next disk.
            Err(ZxError::BAD_STATE) => None,
            Err(ZxError::INVALID_ARGS) if disk.retire_if_idle() => {
                forget(device, &disk);
                None
            }
            Err(e) => return Err(e),
        },
        None => None,
    };
    let (disk, turn) = match known {
        Some((disk, turn)) => {
            disk.say_what_it_is(maker_model);
            info!("served disk: it has a driver again");
            (disk, turn)
        }
        None => {
            let (disk, turn) = ServedDisk::new(link.clone(), name, maker_model);
            let disk = Arc::new(disk);
            if !kernel_hal::drivers::hotplug::add(Device::Block(disk.clone())) {
                return Err(ZxError::NOT_SUPPORTED);
            }
            if let Some(key) = device {
                take_place(key, &disk);
            }
            (disk, turn)
        }
    };
    // Nothing reads the FIFO while no request is out, so nothing would
    // notice the driver going: this does, and starts the wait for the next.
    // It is also the link's watch: every [`WATCH_EVERY`] it wakes the
    // requests asleep on an answer, so that one past its deadline gives up
    // without a timer of its own.
    kernel_hal::thread::spawn(async move {
        let wire: Arc<dyn KernelObject> = fifo;
        let mut closed = core::pin::pin!(wire.wait_signal(Signal::PEER_CLOSED));
        let hung = loop {
            let mut tick = core::pin::pin!(kernel_hal::thread::sleep_until(
                kernel_hal::timer::timer_now() + WATCH_EVERY
            ));
            let gone = core::future::poll_fn(|cx| {
                if closed.as_mut().poll(cx).is_ready() {
                    Poll::Ready(true)
                } else if tick.as_mut().poll(cx).is_ready() {
                    Poll::Ready(false)
                } else {
                    Poll::Pending
                }
            })
            .await;
            if gone {
                break false;
            }
            if link.watch(now_ms()) {
                // The driver is being killed for not answering: a driver
                // problem, so the disk waits for the next one.
                break true;
            }
            link.wake_sleepers();
        };
        disk.undrive(&link);
        drop(link);
        // The driver still running is what tells a disk pulled out from a
        // driver that died: only the second is worth waiting for. A driver
        // the kernel is killing as hung has not died yet, so it is asked
        // about separately: `hung` is this watch's own doing.
        let disk_went = !hung && server.upgrade().is_some_and(|proc| !proc.has_exited());
        let grace = grace_for(disk_went);
        if device.is_some() && !grace.is_zero() {
            warn!("served disk: the driver is gone; waiting for the next");
            kernel_hal::thread::sleep_until(kernel_hal::timer::timer_now() + grace).await;
        }
        if disk.give_up(turn, disk_went) {
            forget(device, &disk);
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

    #[test]
    fn una_orden_nvme_toma_huecos_seguidos_y_los_mas_bajos() {
        assert_eq!(pick_run(0b1111, 4, 2), Some(0b0011));
        assert_eq!(pick_run(0b1101, 4, 2), Some(0b1100));
        assert_eq!(pick_run(0b0101, 4, 2), None, "libres, pero no seguidos");
        assert_eq!(pick_run(0b1111, 4, 4), Some(0b1111));
        assert_eq!(pick_run(0xffff, 16, 16), Some(0xffff));
        assert_eq!(pick_run(0b1111, 4, 5), None, "más que la ventana");
        assert_eq!(pick_run(0b1111, 4, 0), None);
        // Un hueco libre más allá de los que tiene la ventana no cuenta.
        assert_eq!(pick_run(0b1_1000, 4, 2), None);
    }

    #[test]
    fn el_nombre_que_da_el_driver_son_dos_mitades_y_nada_mas() {
        let got = parse_maker_model("SanDisk\0Ultra").unwrap().unwrap();
        assert_eq!(got, ("SanDisk".into(), "Ultra".into()));
        // El relleno de SCSI ya viene quitado, pero no se fia.
        let got = parse_maker_model("  SanDisk \0 Ultra  ").unwrap().unwrap();
        assert_eq!(got, ("SanDisk".into(), "Ultra".into()));
        // Un aparato que no dice marca si dice modelo, y al reves.
        assert_eq!(
            parse_maker_model("\0Ultra").unwrap(),
            Some(("".into(), "Ultra".into()))
        );
        // Dos vacias no son un nombre: el disco se sirve sin el.
        assert_eq!(parse_maker_model("\0").unwrap(), None);
        // Y lo que no son dos mitades no se acepta a medias: una sola, o
        // tres, es un driver que no habla este protocolo.
        assert!(parse_maker_model("SanDisk").is_err());
        assert!(parse_maker_model("a\0b\0c").is_err());
    }

    #[test]
    fn un_driver_que_no_dice_nada_sirve_el_disco_igual() {
        assert_eq!(read_maker_model(0, 16).unwrap(), None);
        assert_eq!(read_maker_model(0x1000, 0).unwrap(), None);
        // Y uno que pide copiar mas de lo que cabe un nombre, no.
        assert!(read_maker_model(0x1000, MAKER_MODEL_MAX + 1).is_err());
    }

    /// Lo que dijo el driver de antes se queda cuando el siguiente no dice
    /// nada: el disco es el mismo, y un nombre es mejor que ninguno.
    #[test]
    fn el_nombre_sobrevive_al_relevo_del_driver() {
        let (first, _d1) = link(64);
        let (disk, _) = ServedDisk::new(
            first,
            DISK_KINDS[0].1,
            Some(("SanDisk".into(), "Ultra".into())),
        );
        assert_eq!(disk.maker_model(), Some(("SanDisk".into(), "Ultra".into())));
        disk.say_what_it_is(None);
        assert_eq!(
            disk.maker_model(),
            Some(("SanDisk".into(), "Ultra".into())),
            "el relevo callado borro el nombre"
        );
        // Y el que si lo dice, manda: puede ser otro pendrive en el puerto.
        disk.say_what_it_is(Some(("Kingston".into(), "DataTraveler".into())));
        assert_eq!(
            disk.maker_model(),
            Some(("Kingston".into(), "DataTraveler".into()))
        );
    }

    /// A link with its driver's end of the FIFO, for a disk of `sectors`.
    fn link(sectors: u64) -> (Arc<Link>, Arc<Fifo>) {
        let (ours, drivers) = Fifo::create(SLOTS, BLOCK_MSG);
        let window = VmObject::new_paged(SLOTS);
        (
            Arc::new(Link::new(ours, window, sectors, 0).unwrap()),
            drivers,
        )
    }

    #[test]
    fn a_disk_takes_its_whole_window_in_one_go() {
        // What DevAdapter cuts a long transfer into: one request on every
        // slot, not two slots' worth waiting for each other.
        let (first, _end) = link(64);
        let (disk, _) = ServedDisk::new(first, DISK_KINDS[0].1, None);
        assert_eq!(disk.max_transfer(), Some(SLOTS * 4096));
    }

    #[test]
    fn a_disk_has_one_driver_at_a_time_and_the_next_takes_it_over() {
        let (first, first_end) = link(64);
        let (disk, turn) = ServedDisk::new(first.clone(), DISK_KINDS[0].1, None);
        assert_eq!(turn, 1);
        // While the first driver lives, nobody else gets the disk, and a
        // request has nowhere else to go.
        let (second, _second_end) = link(64);
        assert_eq!(
            disk.drive(second.clone()).err(),
            Some(ZxError::ALREADY_BOUND)
        );
        assert!(matches!(disk.after(&first), Ok(None)));
        // It dies, with nothing having looked at the FIFO since: the next
        // one is let in all the same, and requests are sent its way.
        drop(first_end);
        assert_eq!(disk.drive(second.clone()), Ok(2));
        let next = disk
            .after(&first)
            .unwrap()
            .expect("no link after the dead one");
        assert!(Arc::ptr_eq(&next, &second));
        assert!(first.is_dead());
    }

    #[test]
    fn a_driver_is_hung_only_after_its_silence_while_a_request_waits() {
        let mut q = Quiet::new(HUNG_AFTER_MS);
        // Nothing waits: no silence is a hang, however long.
        assert!(!q.look(0, false, 0));
        assert!(!q.look(1_000_000, false, 0));
        // A request waits: the count runs from the first look that saw it.
        assert!(!q.look(1_000_000 + 1000, true, 0));
        assert!(!q.look(1_000_000 + 1000 + HUNG_AFTER_MS, true, 0));
        assert!(q.look(1_000_000 + 1001 + HUNG_AFTER_MS, true, 0));
        // An answer, to that request or another, starts it again.
        let t = 2_000_000;
        assert!(!q.look(t, true, 1));
        assert!(!q.look(t + HUNG_AFTER_MS, true, 1));
        assert!(!q.look(t + HUNG_AFTER_MS + 1, true, 2));
        // Nothing waiting between two looks forgets the silence.
        assert!(!q.look(t + 2 * HUNG_AFTER_MS, false, 2));
        assert!(!q.look(t + 3 * HUNG_AFTER_MS, true, 2));
        assert!(q.look(t + 4 * HUNG_AFTER_MS + 1, true, 2));
        // And all of it well before a request gives up by itself.
        assert!(HUNG_AFTER_MS + WATCH_EVERY.as_millis() as u64 * 2 < REPLY_TIMEOUT_MS);
    }

    #[test]
    fn a_hung_driver_is_killed_and_what_waits_goes_to_the_next() {
        use core::sync::atomic::AtomicUsize;
        let (first, first_end) = link(64);
        let (disk, _) = ServedDisk::new(first.clone(), DISK_KINDS[0].1, None);
        let disk = Arc::new(disk);
        let killed = Arc::new(AtomicUsize::new(0));
        let k = killed.clone();
        first.killed_with(Box::new(move || {
            k.fetch_add(1, Ordering::Relaxed);
        }));
        // A read goes out and waits, and the driver takes it and says
        // nothing: hung, not dead, its end of the FIFO still open.
        let reader = a_read_on_its_own(&disk, 3);
        the_driver_takes_one(&first_end);
        let sent = 1_000;
        assert!(!first.watch(sent));
        assert!(!first.watch(sent + HUNG_AFTER_MS));
        assert!(!first.is_dead());
        assert!(first.watch(sent + HUNG_AFTER_MS + 1));
        assert_eq!(killed.load(Ordering::Relaxed), 1);
        assert!(first.is_dead());
        // Looked at again, it is not killed twice.
        assert!(!first.watch(sent + 2 * HUNG_AFTER_MS));
        assert_eq!(killed.load(Ordering::Relaxed), 1);
        // The read that waited on it is made again with the next driver,
        // which init starts: what the link's watch does once it is closed.
        disk.undrive(&first);
        the_next_driver_answers_it(disk, reader, 3);
        drop(first_end);
    }

    #[test]
    fn a_driver_that_answers_is_not_hung() {
        let (first, first_end) = link(64);
        first.killed_with(Box::new(|| panic!("killed a driver that answers")));
        let (parts, _) = first
            .submit(OP_READ, 0, SECTOR, &mut 0, u64::MAX, &mut |_, _, _| Ok(()))
            .unwrap();
        let sent = 1_000;
        assert!(!first.watch(sent));
        // The driver answers it, late but before the watch looks.
        let mut m = [0u8; BLOCK_MSG];
        first_end.read(BLOCK_MSG, &mut m, 1).unwrap();
        first_end.write(BLOCK_MSG, &m, 1).unwrap();
        assert!(!first.watch(sent + HUNG_AFTER_MS + 1));
        assert!(!first.is_dead());
        // The answer is left for the request to read: one that sleeps on
        // the FIFO's signal is woken by it.
        assert_eq!(first.verdict(&parts[..1]), None);
        first.pump();
        assert_eq!(first.verdict(&parts[..1]), Some(Ok(())));
    }

    /// A request that gave up on its answer leaves its slot taken, for the
    /// driver may yet write into it; once that late answer comes the slot is
    /// free again. Kept for good, a driver slow but alive -- answering other
    /// requests, so never taken for hung -- lost a slot per timeout, and
    /// after `SLOTS` of them every request failed at `claim` until its
    /// deadline: EIO for good, with no restart to end it.
    #[test]
    fn a_slot_given_up_on_comes_back_when_its_late_answer_does() {
        let (first, first_end) = link(64);
        let all = ((1u64 << first.slots) - 1) as u32;
        for _ in 0..2 * SLOTS {
            let (parts, k) = first
                .submit(OP_READ, 0, SECTOR, &mut 0, u64::MAX, &mut |_, _, _| Ok(()))
                .unwrap();
            // Its deadline is past: the wait gives up and leaves the slot.
            let answered = first.wait_yielding(&parts[..k], 0);
            assert_eq!(answered, Err(DeviceError::IoError));
            assert_eq!(
                first.finish(&parts[..k], answered, &mut |_, _, _| Ok(())),
                Err(DeviceError::IoError)
            );
            assert_ne!(first.free.load(Ordering::Acquire) & all, all);
            // The answer comes late, and the slot with it.
            let mut m = [0u8; BLOCK_MSG];
            first_end.read(BLOCK_MSG, &mut m, 1).unwrap();
            first_end.write(BLOCK_MSG, &m, 1).unwrap();
            assert_eq!(first.pump(), 1);
            assert_eq!(
                first.free.load(Ordering::Acquire) & all,
                all,
                "the late answer did not give the slot back"
            );
        }
        assert!(!first.waiting());
    }

    /// A send that runs out of time halfway: the parts not sent are free
    /// again at once, and those sent come back with their late answers.
    /// Both stayed taken for good, and `SLOTS` such sends left none.
    #[test]
    fn a_send_cut_short_gives_its_slots_back() {
        let (first, first_end) = link(64);
        let all = ((1u64 << first.slots) - 1) as u32;
        // The FIFO with room for two messages only.
        let filler = [0u8; BLOCK_MSG * SLOTS];
        assert_eq!(
            first
                .fifo
                .write(BLOCK_MSG, &filler[..(SLOTS - 2) * BLOCK_MSG], SLOTS - 2),
            Ok(SLOTS - 2)
        );
        while now_ms() == 0 {
            core::hint::spin_loop();
        }
        let len = 4 * first.slot_len;
        let mut done = 0;
        let r = first.submit(OP_READ, 0, len, &mut done, 0, &mut |_, _, _| Ok(()));
        assert_eq!(r.err(), Some(DeviceError::IoError));
        let free = first.free.load(Ordering::Acquire) & all;
        assert_eq!(free.count_ones(), first.slots as u32 - 2, "the unsent two");
        // The driver reads the filler, and answers the two that went out.
        let mut m = [0u8; BLOCK_MSG * SLOTS];
        assert_eq!(first_end.read(BLOCK_MSG, &mut m, SLOTS), Ok(SLOTS));
        let sent = &m[(SLOTS - 2) * BLOCK_MSG..];
        first_end.write(BLOCK_MSG, sent, 2).unwrap();
        assert_eq!(first.pump(), 2);
        assert_eq!(first.free.load(Ordering::Acquire) & all, all);
        assert!(!first.waiting());
    }

    /// Un pendrive desenchufado: su FIFO se cierra, pero el driver (que
    /// lleva el controlador entero) sigue vivo, asi que no hay siguiente
    /// driver que esperar y el nodo se retira.
    #[test]
    fn un_pendrive_desenchufado_retira_su_nodo() {
        let (first, first_end) = link(64);
        let (disk, turn) = ServedDisk::new(first.clone(), DISK_KINDS[3].1, None);
        drop(first_end);
        disk.undrive(&first);
        // Lo retira quien lo da por ido, y una sola vez.
        assert!(disk.give_up(turn, true));
        assert!(disk.gone.load(Ordering::Acquire));
        assert!(!disk.give_up(turn, true), "el nodo se quita una vez");
        // Y nadie lo toma de relevo: lo que se enchufe ahora es otro disco.
        let (late, _late_end) = link(64);
        assert_eq!(disk.drive(late).err(), Some(ZxError::BAD_STATE));
    }

    /// El mismo cierre de FIFO cuando el que se murio es el DRIVER deja el
    /// nodo donde estaba: el disco sigue ahi y el driver que lo releva, por
    /// tarde que llegue, se lo encuentra.
    #[test]
    fn un_driver_muerto_no_se_lleva_el_nodo() {
        let (first, first_end) = link(64);
        let (disk, turn) = ServedDisk::new(first.clone(), DISK_KINDS[3].1, None);
        drop(first_end);
        disk.undrive(&first);
        assert!(!disk.give_up(turn, false), "nada que retirar");
        assert!(disk.gone.load(Ordering::Acquire), "pero deja de esperar");
        let (late, _late_end) = link(64);
        assert_eq!(disk.drive(late), Ok(2));
    }

    /// Y por eso la espera depende de cual de los dos se fue.
    #[test]
    fn solo_se_espera_al_driver() {
        assert_eq!(grace_for(true), Duration::ZERO);
        assert_eq!(grace_for(false), DRIVER_GRACE);
    }

    /// Otro pendrive en el mismo puerto, de otro tamano: antes el
    /// `block_serve` entero fallaba con `INVALID_ARGS` y el pendrive no se
    /// servia. Ahora el viejo, que ya no tiene driver, suelta la plaza.
    #[test]
    fn otro_pendrive_en_el_mismo_puerto_suelta_la_plaza() {
        let (first, first_end) = link(64);
        let (disk, _) = ServedDisk::new(first.clone(), DISK_KINDS[3].1, None);
        // Con driver vivo no se retira nada: dos drivers de una plaza a la
        // vez es un error suyo, y manda el que ya sirve.
        assert!(!disk.retire_if_idle());
        drop(first_end);
        disk.undrive(&first);
        assert!(disk.retire_if_idle());
        assert!(!disk.retire_if_idle(), "la plaza se suelta una vez");
        let (other, _end) = link(128);
        assert_eq!(disk.drive(other).err(), Some(ZxError::BAD_STATE));
    }

    /// Y el disco retirado que todavia no ha salido de la lista no tapa al
    /// que ocupa su plaza ahora.
    #[test]
    fn el_disco_nuevo_de_una_plaza_echa_al_retirado() {
        let place: ReservedPlace = ("prueba-de-plazas", 7, 4);
        let (old_link, old_end) = link(64);
        let (old, turn) = ServedDisk::new(old_link.clone(), DISK_KINDS[3].1, None);
        let old = Arc::new(old);
        take_place(place, &old);
        drop(old_end);
        old.undrive(&old_link);
        assert!(old.give_up(turn, true));
        // Sin haber llamado a `forget` todavia: llega el pendrive siguiente.
        let (new_link, _new_end) = link(128);
        let (new, _) = ServedDisk::new(new_link, DISK_KINDS[3].1, None);
        let new = Arc::new(new);
        take_place(place, &new);
        let disks = DISKS.lock();
        let found: Vec<_> = disks.iter().filter(|(k, _)| *k == place).collect();
        assert_eq!(found.len(), 1, "una plaza, un disco");
        assert!(Arc::ptr_eq(&found[0].1, &new));
        drop(disks);
        // Y la limpieza, que llega tarde, no se lleva al nuevo por delante.
        forget(Some(place), &old);
        assert!(DISKS
            .lock()
            .iter()
            .any(|(k, d)| *k == place && Arc::ptr_eq(d, &new)));
        forget(Some(place), &new);
    }

    /// `forget` saca el disco de la lista de plazas, que es lo que deja
    /// sitio al siguiente pendrive de ese puerto.
    #[test]
    fn el_disco_retirado_sale_de_la_lista_de_plazas() {
        let (first, _end) = link(64);
        let (disk, _) = ServedDisk::new(first, DISK_KINDS[3].1, None);
        let disk = Arc::new(disk);
        let place: ReservedPlace = ("prueba-de-plazas", 7, 3);
        DISKS.lock().push((place, disk.clone()));
        forget(Some(place), &disk);
        assert!(
            !DISKS.lock().iter().any(|(k, _)| *k == place),
            "la plaza queda libre"
        );
        // Y una segunda vez no se lleva por delante nada de nadie.
        forget(Some(place), &disk);
    }

    #[test]
    fn another_disk_is_not_let_in() {
        let (first, first_end) = link(64);
        let (disk, _) = ServedDisk::new(first.clone(), DISK_KINDS[0].1, None);
        drop(first_end);
        disk.undrive(&first);
        let (other, _end) = link(128);
        assert_eq!(disk.drive(other).err(), Some(ZxError::INVALID_ARGS));
    }

    #[test]
    fn requests_wait_for_the_next_driver_only_until_the_disk_gives_up() {
        let (first, first_end) = link(64);
        let (disk, turn) = ServedDisk::new(first.clone(), DISK_KINDS[0].1, None);
        drop(first_end);
        disk.undrive(&first);
        // Within the grace: not known yet.
        assert!(matches!(disk.after(&first), Ok(None)));
        // Nobody came: requests fail from here on.
        disk.give_up(turn, false);
        assert!(disk.after(&first).is_err());
        assert_eq!(
            disk.retried(|link| link.read(0, &mut [0u8; SECTOR])),
            Err(DeviceError::IoError)
        );
        // A driver that comes late still finds the disk, and it works again.
        let (late, _late_end) = link(64);
        assert_eq!(disk.drive(late.clone()), Ok(2));
        assert!(Arc::ptr_eq(&disk.after(&first).unwrap().unwrap(), &late));
        // And the wait that ended for the first driver does not end it for
        // this one.
        disk.give_up(turn, false);
        assert!(matches!(disk.after(&late), Ok(None)));
    }

    #[test]
    fn a_driver_that_came_in_time_is_not_given_up_on() {
        let (first, first_end) = link(64);
        let (disk, turn) = ServedDisk::new(first.clone(), DISK_KINDS[0].1, None);
        drop(first_end);
        disk.undrive(&first);
        let (second, _second_end) = link(64);
        disk.drive(second).unwrap();
        disk.give_up(turn, false);
        assert!(!disk.gone.load(Ordering::Acquire));
    }

    #[test]
    fn a_request_the_driver_died_under_is_made_again_with_the_next() {
        let (first, first_end) = link(64);
        let (disk, _) = ServedDisk::new(first.clone(), DISK_KINDS[0].1, None);
        let disk = Arc::new(disk);
        // The read reaches the driver, and the driver dies with it: its end
        // of the FIFO closes, which the waiting read sees for itself.
        let reader = a_read_on_its_own(&disk, 3);
        the_driver_takes_one(&first_end);
        drop(first_end);
        disk.undrive(&first);
        the_next_driver_answers_it(disk, reader, 3);
    }

    /// The same, for a read that waits asleep (what `pread` on the node
    /// awaits): the close wakes it, and it goes to the next driver.
    #[test]
    fn a_read_asleep_on_a_hung_driver_goes_to_the_next() {
        let (first, first_end) = link(64);
        let (disk, _) = ServedDisk::new(first.clone(), DISK_KINDS[0].1, None);
        let disk = Arc::new(disk);
        first.killed_with(Box::new(|| {}));
        let reader = {
            let disk = disk.clone();
            std::thread::spawn(move || {
                let t = std::time::Instant::now();
                let mut buf = [0u8; SECTOR];
                let r = async_std::task::block_on(disk.read_block_async(3, &mut buf).unwrap());
                (r, buf, t.elapsed())
            })
        };
        the_driver_takes_one(&first_end);
        assert!(!first.watch(1_000));
        assert!(first.watch(1_001 + HUNG_AFTER_MS));
        disk.undrive(&first);
        the_next_driver_answers_it(disk, reader, 3);
        drop(first_end);
    }

    /// A sleep that starts after the link was closed -- the close came
    /// between the sleeping wait's look at `dead` and the sleep's first
    /// poll, with no waker there yet to wake -- is over at once. Nothing
    /// else would end it: the watch that wakes sleepers to look at their
    /// deadline stops at the close, and a hung driver's end of the FIFO is
    /// still open, so the request slept for good.
    #[test]
    fn a_sleep_that_starts_after_the_close_is_over_at_once() {
        let (first, _first_end) = link(64);
        let (parts, _) = first
            .submit(OP_READ, 0, SECTOR, &mut 0, u64::MAX, &mut |_, _, _| Ok(()))
            .unwrap();
        first.close();
        let fifo: Arc<dyn KernelObject> = first.fifo.clone();
        let replies = core::pin::pin!(fifo.wait_signal(Signal::READABLE | Signal::PEER_CLOSED));
        let mut asleep = core::pin::pin!(Asleep {
            disk: &first,
            parts: &parts[..1],
            replies,
        });
        let mut cx = Context::from_waker(Waker::noop());
        assert_eq!(
            asleep.as_mut().poll(&mut cx),
            Poll::Ready(()),
            "asleep on a closed link"
        );
    }

    /// What a read on a thread of its own returns: its answer, the sector,
    /// and how long it took.
    type Reader = std::thread::JoinHandle<(DeviceResult, [u8; SECTOR], std::time::Duration)>;

    /// A one-sector read of `sector` on a thread of its own, waiting with
    /// the CPU kept (`read_block`).
    fn a_read_on_its_own(disk: &Arc<ServedDisk>, sector: usize) -> Reader {
        let disk = disk.clone();
        std::thread::spawn(move || {
            let t = std::time::Instant::now();
            let mut buf = [0u8; SECTOR];
            let r = disk.read_block(sector, &mut buf);
            (r, buf, t.elapsed())
        })
    }

    /// The driver at `end` takes one request off its FIFO and keeps it: the
    /// request is out, and waits.
    fn the_driver_takes_one(end: &Arc<Fifo>) {
        let t = std::time::Instant::now();
        let mut m = [0u8; BLOCK_MSG];
        while end.read(BLOCK_MSG, &mut m, 1).is_err() {
            assert!(t.elapsed().as_secs() < 10, "the request never went out");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    /// A second driver takes `disk` over with its own disk, where `sector`
    /// holds 0x5A: the read `reader` waits on comes back with that, once
    /// and well before a request gives up by itself.
    fn the_next_driver_answers_it(disk: Arc<ServedDisk>, reader: Reader, sector: usize) {
        let (second, second_end) = link(64);
        let mut contents = alloc::vec![0u8; 64 * SECTOR];
        contents[sector * SECTOR..(sector + 1) * SECTOR].fill(0x5A);
        let served = driver_with(second.window.clone(), second_end, contents);
        disk.drive(second.clone()).unwrap();
        let (r, buf, took) = reader.join().unwrap();
        assert_eq!(r, Ok(()), "the read was not made again");
        assert_eq!(buf, [0x5A; SECTOR], "not the next driver's sector");
        assert!(
            took < std::time::Duration::from_millis(REPLY_TIMEOUT_MS / 3),
            "the read waited for its deadline: {:?}",
            took
        );
        // Its FIFO closes with the disk: the driver says what it was asked.
        drop(second);
        drop(disk);
        let (asked, _) = served.join().unwrap();
        assert_eq!(asked, [OP_READ], "asked other than once");
    }

    /// A driver on a thread of its own: it keeps a disk in memory, takes
    /// each message off its end of the FIFO, and answers it. Returns what
    /// it was asked (the ops) and the disk, once its FIFO is closed.
    fn driver(
        window: Arc<VmObject>,
        end: Arc<Fifo>,
        sectors: usize,
    ) -> std::thread::JoinHandle<(Vec<u32>, Vec<u8>)> {
        driver_with(window, end, alloc::vec![0u8; sectors * SECTOR])
    }

    /// [`driver`], with a disk that starts as `disk`.
    fn driver_with(
        window: Arc<VmObject>,
        end: Arc<Fifo>,
        mut disk: Vec<u8>,
    ) -> std::thread::JoinHandle<(Vec<u32>, Vec<u8>)> {
        std::thread::spawn(move || {
            let mut asked = Vec::new();
            loop {
                let mut m = [0u8; BLOCK_MSG];
                match end.read(BLOCK_MSG, &mut m, 1) {
                    Ok(_) => {}
                    Err(ZxError::SHOULD_WAIT) => {
                        std::thread::sleep(std::time::Duration::from_millis(1));
                        continue;
                    }
                    Err(_) => return (asked, disk),
                }
                let op = u32::from_ne_bytes(m[0..4].try_into().unwrap());
                let n = u32::from_ne_bytes(m[8..12].try_into().unwrap()) as usize * SECTOR;
                let off = u32::from_ne_bytes(m[12..16].try_into().unwrap()) as usize;
                let at = u64::from_ne_bytes(m[16..24].try_into().unwrap()) as usize * SECTOR;
                asked.push(op);
                if op == OP_WRITE {
                    window.read(off, &mut disk[at..at + n]).unwrap();
                } else if op == OP_READ {
                    window.write(off, &disk[at..at + n]).unwrap();
                }
                m[24..32].copy_from_slice(&0i64.to_ne_bytes());
                if end.write(BLOCK_MSG, &m, 1).is_err() {
                    return (asked, disk);
                }
            }
        })
    }

    #[async_std::test]
    async fn a_write_asleep_goes_through_the_window_in_slots() {
        let (first, end) = link(64);
        let (disk, _) = ServedDisk::new(first.clone(), DISK_KINDS[0].1, None);
        let served = driver(first.window.clone(), end, 64);
        // Two slots and a sector more, from sector 5.
        let data: Vec<u8> = (0..2 * 4096 + SECTOR).map(|i| (i % 251) as u8).collect();
        let write = disk.write_block_async(5, &data).expect("a served disk");
        assert_eq!(write.await, Ok(()));
        // It is read back as written, and a flush comes after as one message.
        let mut back = alloc::vec![0u8; data.len()];
        let read = disk.read_block_async(5, &mut back).expect("a served disk");
        assert_eq!(read.await, Ok(()));
        assert_eq!(back, data);
        assert_eq!(disk.flush_async().expect("a served disk").await, Ok(()));
        // Every slot is free again.
        let all = ((1u64 << first.slots) - 1) as u32;
        assert_eq!(first.free.load(Ordering::Acquire) & all, all);
        drop(disk);
        drop(first);
        let (asked, on_disk) = served.join().unwrap();
        assert_eq!(&on_disk[5 * SECTOR..5 * SECTOR + data.len()], &data[..]);
        assert_eq!(asked.iter().filter(|&&op| op == OP_WRITE).count(), 3);
        assert_eq!(asked.last(), Some(&OP_FLUSH));
    }

    #[async_std::test]
    async fn a_write_asleep_past_the_end_is_refused_and_asks_nothing() {
        let (first, end) = link(64);
        let (disk, _) = ServedDisk::new(first.clone(), DISK_KINDS[0].1, None);
        let write = disk.write_block_async(64, &[0u8; SECTOR]).unwrap();
        assert_eq!(write.await, Err(DeviceError::InvalidParam));
        let mut m = [0u8; BLOCK_MSG];
        assert_eq!(end.read(BLOCK_MSG, &mut m, 1), Err(ZxError::SHOULD_WAIT));
    }

    #[async_std::test]
    async fn a_write_and_a_flush_asleep_fail_when_no_driver_is_left() {
        let (first, end) = link(64);
        let (disk, turn) = ServedDisk::new(first.clone(), DISK_KINDS[0].1, None);
        drop(end);
        disk.undrive(&first);
        disk.give_up(turn, false);
        let write = disk.write_block_async(0, &[0u8; SECTOR]).unwrap();
        assert_eq!(write.await, Err(DeviceError::IoError));
        assert_eq!(disk.flush_async().unwrap().await, Err(DeviceError::IoError));
    }

    #[test]
    fn a_look_that_pays_keeps_every_wait_looking() {
        assert_eq!(after_look(true, 1), (0, 1));
        assert_eq!(after_look(true, LOOK_SKIP_MAX), (0, 1));
    }

    #[test]
    fn misses_in_a_row_double_the_sleeps_up_to_the_cap() {
        let (mut skip, mut backoff) = after_look(false, 1);
        assert_eq!((skip, backoff), (1, 2));
        let mut runs = alloc::vec![skip];
        for _ in 0..10 {
            (skip, backoff) = after_look(false, backoff);
            runs.push(skip);
        }
        assert_eq!(&runs[..7], &[1, 2, 4, 8, 16, 32, 64]);
        assert!(runs[7..].iter().all(|&r| r == LOOK_SKIP_MAX));
        // And a backoff nobody set still sleeps at least once.
        assert_eq!(after_look(false, 0).0, 1);
    }

    #[test]
    fn a_message_is_the_drivers_layout() {
        let m = encode(OP_READ, 7, 8, 0, 0x1_0000_0002);
        assert_eq!(u32::from_ne_bytes(m[0..4].try_into().unwrap()), OP_READ);
        assert_eq!(u32::from_ne_bytes(m[8..12].try_into().unwrap()), 8);
        assert_eq!(u32::from_ne_bytes(m[12..16].try_into().unwrap()), 0);
        assert_eq!(
            u64::from_ne_bytes(m[16..24].try_into().unwrap()),
            0x1_0000_0002
        );
        let mut back = m;
        back[24..32].copy_from_slice(&(-40i64).to_ne_bytes());
        assert_eq!(decode(&back), (7, -40));
    }

    #[test]
    fn a_message_carries_its_place_in_the_window() {
        let m = encode(OP_WRITE, 0x31, 8, 3 * 4096, 9);
        assert_eq!(u32::from_ne_bytes(m[12..16].try_into().unwrap()), 3 * 4096);
        assert_eq!(
            decode(&m).0 as usize & (SLOTS - 1),
            1,
            "the slot is in the id"
        );
    }

    #[test]
    fn the_window_is_cut_into_whole_page_slots() {
        assert_eq!(cut_window(64 * 1024), Some((16, 4096)));
        assert_eq!(
            cut_window(1024 * 1024),
            Some((16, 65536)),
            "no more than the FIFO holds"
        );
        assert_eq!(cut_window(3 * 4096 + 100), Some((3, 4096)));
        assert_eq!(cut_window(4096), Some((1, 4096)));
        assert_eq!(cut_window(4095), None);
    }

    #[test]
    fn slots_are_taken_lowest_first_and_only_free_ones() {
        assert_eq!(pick_slots(0b1011_0100, 2), 0b0001_0100);
        assert_eq!(pick_slots(0b1011_0100, 9), 0b1011_0100);
        assert_eq!(pick_slots(0, 3), 0);
        assert_eq!(pick_slots(0b1, 0), 0);
    }

    #[test]
    fn a_request_is_whole_sectors_inside_the_disk() {
        assert!(in_range(0, 512, 1));
        assert!(in_range(8, 4096, 16));
        assert!(!in_range(9, 4096, 16), "one sector past the end");
        assert!(!in_range(0, 0, 16), "nothing to transfer");
        assert!(!in_range(0, 100, 16), "part of a sector");
        assert!(!in_range(17, 512, 16), "starts past the end");
        assert!(!in_range(u64::MAX, 512, 16), "and does not wrap");
    }
}
