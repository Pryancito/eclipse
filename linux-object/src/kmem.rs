//! Per-process kernel memory quota: what a process may leave in the kernel's
//! heap, and the part of that heap no process may touch at all.
//!
//! A kernel heap allocation that fails calls `alloc_error`, which panics, and
//! the panic is contained only when nothing in the kernel is left holding a
//! lock -- which on an allocation path is rarely the case. So the only kernel
//! OOM that does not end the machine is the one that never happens. Most of
//! the heap a process can take is bytes it parks in a queue the kernel keeps
//! for it: a unix socket holds up to [`UNIX_STREAM_BUF_MAX`] per end, and a
//! process can open thousands of them. Before this module every one of those
//! bytes was an infallible `VecDeque::extend`, and a process that filled a
//! few hundred socket pairs without reading them took the heap to its
//! ceiling and the machine with it.
//!
//! Two limits, both checked when such a byte is queued, never when the
//! kernel allocates for itself:
//!
//! * **The quota.** A process may hold at most [`KmemAccount::limit`] bytes,
//!   by default a [`DEFAULT_SHARE_DIV`]th of the most the heap can reach, so
//!   that one runaway process leaves the heap to everybody else.
//!   `/proc/<pid>/kmem_limit` sets it; a fork inherits it.
//! * **The reserve.** No charged allocation may take the heap's last
//!   [`RESERVE_DIV`]th, whoever asks: that part is for the kernel's own,
//!   infallible allocations, the ones that would panic.
//!
//! What goes over either is `ENOMEM` to the process that asked, which is what
//! Linux answers when `__GFP_ACCOUNT` memory is over its memory cgroup's
//! limit. The bytes are charged to the process that **wrote** them, as
//! Linux charges a socket's queued bytes to its sender (`sk_wmem_alloc`) and
//! a pipe's pages to the writer's cgroup, and given back when they are read
//! or the queue is freed -- by whoever reads them, even after the writer has
//! exited, which is why a charge holds its account by `Arc`.
//!
//! [`UNIX_STREAM_BUF_MAX`]: crate::net::UNIX_STREAM_BUF_MAX

use alloc::{collections::VecDeque, sync::Arc};
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use crate::process::ProcessExt as _;

/// A process may hold this share of the most the heap can reach unless its
/// limit says otherwise: a quarter, so that it takes four runaway processes
/// at once to reach the reserve.
pub const DEFAULT_SHARE_DIV: usize = 4;

/// The share of the most the heap can reach that no charged allocation may
/// take: an eighth, left to the kernel's own allocations.
pub const RESERVE_DIV: usize = 8;

/// Why a charge was refused. Both are `ENOMEM` to the process; they are told
/// apart in `/proc/<pid>/status` and in the log, because they point at
/// different culprits: the process itself, or the whole machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The process would go over its own limit.
    Quota,
    /// The heap would go into the kernel's reserve.
    Reserve,
}

impl From<Refusal> for crate::error::LxError {
    fn from(_: Refusal) -> Self {
        crate::error::LxError::ENOMEM
    }
}

impl From<Refusal> for rcore_fs::vfs::FsError {
    fn from(_: Refusal) -> Self {
        rcore_fs::vfs::FsError::NoMemory
    }
}

/// The heap's figures one decision is made on, in bytes. `reach` is asked
/// only on the slow path: on x86_64 it sums a per-CPU counter.
struct Heap<R: FnOnce() -> usize> {
    used: usize,
    total: usize,
    reach: R,
}

/// Whether `n` more bytes, which would bring a process to `after`, may be
/// charged under its limit `own` (`0`: the default share).
///
/// The fast path decides from the heap's size now, which the most it can
/// reach is never below: under a quarter of it, and with the heap out of its
/// reserve even then, nothing further can refuse. Only near either edge is
/// the reach asked for. A `total` of `0` is a heap of unknown size (the host
/// build): only an explicit limit applies.
fn admit<R: FnOnce() -> usize>(
    after: usize,
    n: usize,
    own: usize,
    heap: Heap<R>,
) -> Result<(), Refusal> {
    let Heap { used, total, reach } = heap;
    if total == 0 {
        return if own != 0 && after > own {
            Err(Refusal::Quota)
        } else {
            Ok(())
        };
    }
    let quota_fast = if own != 0 {
        own
    } else {
        total / DEFAULT_SHARE_DIV
    };
    let floor_fast = total - total / RESERVE_DIV;
    if after <= quota_fast && used.saturating_add(n) <= floor_fast {
        return Ok(());
    }
    let reach = reach().max(total);
    let quota = if own != 0 {
        own
    } else {
        reach / DEFAULT_SHARE_DIV
    };
    if after > quota {
        return Err(Refusal::Quota);
    }
    if used.saturating_add(n) > reach - reach / RESERVE_DIV {
        return Err(Refusal::Reserve);
    }
    Ok(())
}

/// One process's kernel memory: what it holds now, the most it has held, its
/// limit, and how often it was refused.
///
/// One per process, shared by its threads, outside every lock: a charge is
/// two atomic adds and, near the edges, a read of the heap's figures.
#[derive(Debug, Default)]
pub struct KmemAccount {
    charged: AtomicUsize,
    peak: AtomicUsize,
    /// `0`: the default share of the heap, computed when it is asked.
    limit: AtomicUsize,
    refused_quota: AtomicU64,
    refused_reserve: AtomicU64,
    /// Descriptors this process has sent over unix sockets that nobody has
    /// received yet: see [`InFlight`].
    inflight: AtomicUsize,
    /// inotify watches this process holds over all its instances.
    inotify_watches: AtomicUsize,
}

impl KmemAccount {
    /// A new account with its limit (`0`: the default share).
    pub fn with_limit(limit: usize) -> Arc<Self> {
        Arc::new(KmemAccount {
            limit: AtomicUsize::new(limit),
            ..Default::default()
        })
    }

    /// The account a fork's child starts with: nothing charged, the parent's
    /// limit. What the parent holds stays the parent's.
    pub fn forked(&self) -> Arc<Self> {
        Self::with_limit(self.limit_setting())
    }

    /// Charge `n` bytes, or refuse them and charge nothing.
    ///
    /// Into the heap's reserve only for the process that owns both this
    /// account and the reserve ([`caller_owns_reserve`]), asked only once the
    /// heap refused. Before, the network stack (-1000) had its answer to the
    /// kernel's `PING` refused there under a heap filler in QEMU, and the
    /// watch that sent it killed it as hung ten seconds later.
    pub fn try_charge(&self, n: usize) -> Result<(), Refusal> {
        // The cheap reading: a check on every queued byte must not sum a
        // counter over every CPU, and a few batches of slack on a reserve
        // of an eighth of the heap change nothing.
        let (used, total) = kernel_hal::mem::kernel_heap_usage_approx();
        let heap = Heap {
            used,
            total,
            reach: kernel_hal::mem::kernel_heap_limit,
        };
        self.try_charge_on(n, heap, || self.is_callers_with_reserve())
    }

    /// Whether this is the calling process's own account and that process
    /// may use the heap's reserve: not a process charged for what another,
    /// unkillable one does.
    fn is_callers_with_reserve(&self) -> bool {
        with_current(|lp| core::ptr::eq(Arc::as_ptr(lp.kmem()), self)).unwrap_or(false)
            && caller_owns_reserve()
    }

    /// [`Self::try_charge`] that may go into the heap's reserve: only the
    /// limit applies. For what init and the servers at -1000 charge, whom
    /// the OOM killer never picks, so that no kill can make room for them
    /// (see [`caller_owns_reserve`]).
    pub fn try_charge_in_reserve(&self, n: usize) -> Result<(), Refusal> {
        self.charge_by(n, in_reserve)
    }

    /// [`Self::try_charge`] on given figures; `reserve` is asked only once
    /// the heap refused.
    fn try_charge_on<R: FnOnce() -> usize>(
        &self,
        n: usize,
        heap: Heap<R>,
        reserve: impl FnOnce() -> bool,
    ) -> Result<(), Refusal> {
        self.charge_by(n, |after, own| match admit(after, n, own, heap) {
            // `admit` answers `Reserve` only once the quota let the bytes
            // in, so nothing is left to ask: no second reading of the heap.
            Err(Refusal::Reserve) if reserve() => Ok(()),
            decided => decided,
        })
    }

    /// Charge `n` bytes if `decide(after, limit)` lets them in, where
    /// `after` is what the account would hold and `limit` its own setting
    /// (`0`: the default share); otherwise count the refusal and charge
    /// nothing.
    fn charge_by(
        &self,
        n: usize,
        decide: impl FnOnce(usize, usize) -> Result<(), Refusal>,
    ) -> Result<(), Refusal> {
        if n == 0 {
            return Ok(());
        }
        let after = self
            .charged
            .fetch_add(n, Ordering::Relaxed)
            .saturating_add(n);
        match decide(after, self.limit.load(Ordering::Relaxed)) {
            Ok(()) => {
                // A load first: the peak moves rarely, and a `fetch_max` is
                // a locked read-modify-write on every queued byte otherwise.
                if after > self.peak.load(Ordering::Relaxed) {
                    self.peak.fetch_max(after, Ordering::Relaxed);
                }
                Ok(())
            }
            Err(why) => {
                self.charged.fetch_sub(n, Ordering::Relaxed);
                let counter = match why {
                    Refusal::Quota => &self.refused_quota,
                    Refusal::Reserve => &self.refused_reserve,
                };
                counter.fetch_add(1, Ordering::Relaxed);
                REFUSED.fetch_add(1, Ordering::Relaxed);
                Err(why)
            }
        }
    }

    /// Give back `n` bytes charged earlier.
    pub fn uncharge(&self, n: usize) {
        let prev = self.charged.fetch_sub(n, Ordering::Relaxed);
        debug_assert!(prev >= n, "kmem: uncharged {} of {} charged", n, prev);
    }

    /// Bytes charged now.
    pub fn charged(&self) -> usize {
        self.charged.load(Ordering::Relaxed)
    }

    /// The most ever charged at once.
    pub fn peak(&self) -> usize {
        self.peak.load(Ordering::Relaxed)
    }

    /// The limit as set: `0` is the default share.
    pub fn limit_setting(&self) -> usize {
        self.limit.load(Ordering::Relaxed)
    }

    /// The limit in force now, in bytes; `0` when the heap's size is unknown
    /// and none was set.
    pub fn limit(&self) -> usize {
        match self.limit_setting() {
            0 => default_limit(),
            own => own,
        }
    }

    /// Set the limit (`0`: back to the default share). A limit below what
    /// is charged takes nothing back; it refuses the next charge.
    pub fn set_limit(&self, limit: usize) {
        self.limit.store(limit, Ordering::Relaxed);
    }

    /// Descriptors sent over unix sockets and not received yet.
    pub fn inflight(&self) -> usize {
        self.inflight.load(Ordering::Relaxed)
    }

    /// Take one of at most `limit` inotify watches, or refuse it (`ENOSPC`,
    /// as `inotify_add_watch` answers past `max_user_watches`).
    pub fn inotify_watches_get(&self, limit: usize) -> Result<(), crate::error::LxError> {
        if self.inotify_watches.fetch_add(1, Ordering::Relaxed) >= limit {
            self.inotify_watches.fetch_sub(1, Ordering::Relaxed);
            return Err(crate::error::LxError::ENOSPC);
        }
        Ok(())
    }

    /// Give back `n` inotify watches.
    pub fn inotify_watches_put(&self, n: usize) {
        self.inotify_watches.fetch_sub(n, Ordering::Relaxed);
    }

    /// inotify watches held now.
    pub fn inotify_watches(&self) -> usize {
        self.inotify_watches.load(Ordering::Relaxed)
    }

    /// Charges refused by the limit, and by the reserve.
    pub fn refused(&self) -> (u64, u64) {
        (
            self.refused_quota.load(Ordering::Relaxed),
            self.refused_reserve.load(Ordering::Relaxed),
        )
    }
}

/// The default share now: a [`DEFAULT_SHARE_DIV`]th of the most the heap can
/// reach, `0` when that is unknown.
pub fn default_limit() -> usize {
    let (_, total) = kernel_hal::mem::kernel_heap_usage();
    kernel_hal::mem::kernel_heap_limit().max(total) / DEFAULT_SHARE_DIV
}

/// Whether the heap may take `n` more bytes for work that is not charged to
/// any account, such as a new mapping (a `VmMapping` and its VMO): only the
/// kernel's reserve applies, the [`RESERVE_DIV`]th every charge stays out of.
///
/// Without it, a program that maps without end (a thousand processes of
/// 65 000 one-page mappings each, all under `vm.max_map_count`) filled the
/// heap past its reserve and the kernel panicked on its next allocation.
/// Linux fails that `mmap` with `ENOMEM` once the slab it needs is not there;
/// this refuses it while the kernel still has its reserve to run on.
pub fn admit_heap(n: usize) -> Result<(), Refusal> {
    if !heap_has_room(n) {
        REFUSED.fetch_add(1, Ordering::Relaxed);
        return Err(Refusal::Reserve);
    }
    Ok(())
}

/// What [`admit_heap`] would answer, without counting a refusal: asked by
/// whoever waits for the OOM killer to make room before it asks for real.
pub fn heap_has_room(n: usize) -> bool {
    let (used, total) = kernel_hal::mem::kernel_heap_usage_approx();
    heap_admits(n, used, total, kernel_hal::mem::kernel_heap_limit)
}

/// [`admit_heap`] on given figures. `reach` is asked only near the edge.
fn heap_admits(n: usize, used: usize, total: usize, reach: impl FnOnce() -> usize) -> bool {
    if total == 0 {
        return true;
    }
    let after = used.saturating_add(n);
    if after <= total - total / RESERVE_DIV {
        return true;
    }
    let reach = reach().max(total);
    after <= reach - reach / RESERVE_DIV
}

/// Charges refused since boot, all processes and both reasons.
static REFUSED: AtomicU64 = AtomicU64::new(0);

/// Charges refused since boot, for `/proc/meminfo`.
pub fn refused_total() -> u64 {
    REFUSED.load(Ordering::Relaxed)
}

/// The account of the process making the call; `None` for the kernel's own
/// work, which is never charged.
pub fn current() -> Option<Arc<KmemAccount>> {
    with_current(|lp| lp.kmem().clone())
}

/// Whether the process making the call may use the heap's reserve: init,
/// or a server at `OOM_SCORE_ADJ_MIN`, the processes the OOM killer never
/// picks. The heap in its reserve is a wait for the killer for everybody
/// else; for them there is nobody to wait for. Under a heap filler in QEMU
/// init's forks failed with `ENOMEM` and it could not restart a service.
pub fn caller_owns_reserve() -> bool {
    let Some(arc) = kernel_hal::thread::get_current_thread() else {
        return false;
    };
    let Ok(thread) = arc.downcast::<zircon_object::task::Thread>() else {
        return false;
    };
    let proc = thread.proc();
    proc.try_linux().is_some_and(|lp| {
        use zircon_object::object::KernelObject as _;
        crate::process::oom_unkillable(proc.id(), lp.oom_adj().adj)
    })
}

/// `f` of the Linux process making the call; `None` for the kernel's own
/// work.
fn with_current<R>(f: impl FnOnce(&crate::process::LinuxProcess) -> R) -> Option<R> {
    let arc = kernel_hal::thread::get_current_thread()?;
    let thread = arc.downcast::<zircon_object::task::Thread>().ok()?;
    let proc = thread.proc();
    Some(f(proc.try_linux()?))
}

/// The decision on a charge that may go into the heap's reserve: only the
/// account's limit, or the default one, stands in its way.
fn in_reserve(after: usize, own: usize) -> Result<(), Refusal> {
    let quota = if own != 0 { own } else { default_limit() };
    if quota != 0 && after > quota {
        Err(Refusal::Quota)
    } else {
        Ok(())
    }
}

/// A run of queued bytes and who they are charged to.
#[derive(Debug)]
struct Run {
    bytes: usize,
    to: Option<Arc<KmemAccount>>,
}

/// What one run costs besides its bytes, charged with its first byte: a
/// writer that alternated with another one byte at a time would otherwise
/// fill a queue's bookkeeping with runs nobody is charged for.
const RUN_COST: usize = core::mem::size_of::<Run>();

/// The charges of a byte queue (a socket's or a pipe's), in the queue's
/// order: bytes go in at the back charged to their writer and come out of
/// the front uncharged from whoever they were charged to.
///
/// Consecutive bytes of one writer are one run, so the common queue -- one
/// writer -- has one. Dropping it gives everything back, which is what a
/// queue freed with bytes still in it needs.
#[derive(Debug, Default)]
pub struct ChargedBytes {
    runs: VecDeque<Run>,
}

impl ChargedBytes {
    /// No bytes, no charges.
    pub const fn new() -> Self {
        ChargedBytes {
            runs: VecDeque::new(),
        }
    }

    /// Charge `n` bytes about to go in at the back to the calling process.
    pub fn charge(&mut self, n: usize) -> Result<(), Refusal> {
        self.charge_to(current(), n)
    }

    /// Charge `n` bytes about to go in at the back to `to` (`None`: the
    /// kernel's own, uncharged). All or nothing.
    pub fn charge_to(&mut self, to: Option<Arc<KmemAccount>>, n: usize) -> Result<(), Refusal> {
        if n == 0 {
            return Ok(());
        }
        let same = match (self.runs.back(), &to) {
            (Some(back), Some(to)) => back.to.as_ref().is_some_and(|b| Arc::ptr_eq(b, to)),
            (Some(back), None) => back.to.is_none(),
            (None, _) => false,
        };
        if same {
            if let Some(to) = &to {
                to.try_charge(n)?;
            }
            self.runs.back_mut().unwrap().bytes += n;
            return Ok(());
        }
        let cost = if to.is_some() { n + RUN_COST } else { n };
        if let Some(to) = &to {
            to.try_charge(cost)?;
        }
        if self.runs.try_reserve(1).is_err() {
            if let Some(to) = &to {
                to.uncharge(cost);
            }
            return Err(Refusal::Reserve);
        }
        self.runs.push_back(Run {
            bytes: if to.is_some() { n + RUN_COST } else { n },
            to,
        });
        // The run's own cost rides on its byte count and goes back with
        // its last byte: see `release`.
        Ok(())
    }

    /// `n` bytes have come out of the front: give back their charges.
    pub fn release(&mut self, mut n: usize) {
        while n > 0 {
            let Some(front) = self.runs.front_mut() else {
                return;
            };
            let overhead = if front.to.is_some() { RUN_COST } else { 0 };
            let held = front.bytes - overhead;
            if n < held {
                front.bytes -= n;
                if let Some(to) = &front.to {
                    to.uncharge(n);
                }
                return;
            }
            n -= held;
            // The last run stays, emptied, with its bookkeeping still
            // charged: a queue its one writer fills and its reader drains
            // on every call (every pipe and socket in a request/response
            // loop) would otherwise charge, push, pop and uncharge a run
            // per message. Its writer's next bytes join it; anybody else's
            // start a new run behind it, and the empty one goes at the next
            // release. Dropping the queue gives its bookkeeping back.
            if self.runs.len() == 1 {
                let front = self.runs.front_mut().unwrap();
                if let Some(to) = &front.to {
                    to.uncharge(held);
                }
                front.bytes = overhead;
                return;
            }
            let run = self.runs.pop_front().unwrap();
            if let Some(to) = &run.to {
                to.uncharge(run.bytes);
            }
        }
    }

    /// Bytes charged to anybody, bookkeeping included.
    pub fn charged(&self) -> usize {
        self.runs
            .iter()
            .filter(|r| r.to.is_some())
            .map(|r| r.bytes)
            .sum()
    }
}

impl Drop for ChargedBytes {
    fn drop(&mut self) {
        for run in self.runs.drain(..) {
            if let Some(to) = &run.to {
                to.uncharge(run.bytes);
            }
        }
    }
}

/// A charge for one kernel object a process made the kernel keep -- a
/// queued message, a watch, a timer -- given back when it is dropped, by
/// whoever drops it.
///
/// [`ChargedBytes`] is for a byte queue, where bytes of many writers come
/// and go in order; this is for an object that is made and freed whole. It
/// is the size of a pointer and a length, and the kernel's own work (no
/// calling process) costs nothing: no account, nothing charged.
#[derive(Debug, Default)]
pub struct Charge {
    to: Option<Arc<KmemAccount>>,
    bytes: usize,
}

impl Charge {
    /// Nothing charged to anybody.
    pub const fn none() -> Self {
        Charge { to: None, bytes: 0 }
    }

    /// Charge `n` bytes to the calling process, or refuse them.
    pub fn try_new(n: usize) -> Result<Self, Refusal> {
        Self::try_to(current(), n)
    }

    /// Charge `n` bytes to `to` (`None`: the kernel's own, uncharged), or
    /// refuse them.
    pub fn try_to(to: Option<Arc<KmemAccount>>, n: usize) -> Result<Self, Refusal> {
        Self::try_to_with(to, n, false)
    }

    /// [`Self::try_to`], into the heap's reserve when `in_reserve`
    /// ([`KmemAccount::try_charge_in_reserve`]).
    pub fn try_to_with(
        to: Option<Arc<KmemAccount>>,
        n: usize,
        in_reserve: bool,
    ) -> Result<Self, Refusal> {
        match to {
            Some(acct) if n != 0 => {
                if in_reserve {
                    acct.try_charge_in_reserve(n)?;
                } else {
                    acct.try_charge(n)?;
                }
                Ok(Charge {
                    to: Some(acct),
                    bytes: n,
                })
            }
            _ => Ok(Self::none()),
        }
    }

    /// Bytes this charge holds.
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// The account the bytes are charged to.
    pub fn account(&self) -> Option<&Arc<KmemAccount>> {
        self.to.as_ref()
    }
}

impl Drop for Charge {
    fn drop(&mut self) {
        if let Some(to) = &self.to {
            to.uncharge(self.bytes);
        }
    }
}

/// What one descriptor in flight costs the kernel: its slot in the batch
/// and the open file description it keeps alive, which its sender may have
/// closed. A unix socket end held only by a queue measured 760 bytes of
/// heap in QEMU (root, which no `RLIMIT_NOFILE` stops, took the heap to its
/// ceiling with 16 bytes a descriptor charged); a kibibyte covers the
/// common descriptions. What the file holds besides itself -- bytes queued
/// on it -- is charged to whoever queued them.
pub const INFLIGHT_FD_COST: usize = 1024;

/// What a batch of descriptors in flight costs besides its slots: the
/// batch's own entry in its queue.
pub const INFLIGHT_BATCH_COST: usize = 64;

/// A batch of descriptors one process sent over a unix socket
/// (`SCM_RIGHTS`) and nobody has received yet, counted and charged to the
/// sender until they are received or the socket that holds them goes.
///
/// A descriptor in flight is an open file the kernel keeps for nobody: the
/// sender may close its own copy, and a socket sent into its own queue and
/// closed is held by nothing but itself. Linux bounds them per user at the
/// sender's `RLIMIT_NOFILE` (`too_many_unix_fds`, `ETOOMANYREFS` past it,
/// unless `CAP_SYS_RESOURCE` or `CAP_SYS_ADMIN`); here the bound is per
/// process, which every process's own descriptor limit is too, and the
/// batch's bytes are charged as well.
#[derive(Debug, Default)]
pub struct InFlight {
    to: Option<Arc<KmemAccount>>,
    fds: usize,
}

impl InFlight {
    /// Count and charge `n` descriptors the calling process is sending.
    pub fn try_new(n: usize) -> Result<Self, crate::error::LxError> {
        use crate::process::{CAP_SYS_ADMIN, CAP_SYS_RESOURCE};
        let Some((acct, limit)) = with_current(|lp| {
            let unbounded = lp.capable(CAP_SYS_RESOURCE) || lp.capable(CAP_SYS_ADMIN);
            (
                lp.kmem().clone(),
                if unbounded {
                    usize::MAX
                } else {
                    lp.nofile_limit()
                },
            )
        }) else {
            return Ok(Self::default());
        };
        Self::try_to(Some(acct), n, limit)
    }

    /// Count and charge `n` descriptors to `to` (`None`: the kernel's own,
    /// neither), which may have at most `limit` in flight.
    pub fn try_to(
        to: Option<Arc<KmemAccount>>,
        n: usize,
        limit: usize,
    ) -> Result<Self, crate::error::LxError> {
        let Some(acct) = to else {
            return Ok(Self::default());
        };
        if n == 0 {
            return Ok(Self::default());
        }
        // Linux refuses the send that starts while the count is already
        // over the limit (`unix_inflight > rlimit`), so a single batch may
        // overshoot by up to `SCM_MAX_FD`; the same here.
        let before = acct.inflight.fetch_add(n, Ordering::Relaxed);
        if before > limit {
            acct.inflight.fetch_sub(n, Ordering::Relaxed);
            return Err(crate::error::LxError::ETOOMANYREFS);
        }
        if let Err(why) = acct.try_charge(n * INFLIGHT_FD_COST + INFLIGHT_BATCH_COST) {
            acct.inflight.fetch_sub(n, Ordering::Relaxed);
            return Err(why.into());
        }
        Ok(InFlight {
            to: Some(acct),
            fds: n,
        })
    }

    /// `k` of the batch's descriptors were received: give them back. The
    /// rest, and the batch's own cost, stay until the batch goes.
    pub fn received(&mut self, k: usize) {
        let k = k.min(self.fds);
        if let Some(acct) = &self.to {
            acct.inflight.fetch_sub(k, Ordering::Relaxed);
            acct.uncharge(k * INFLIGHT_FD_COST);
        }
        self.fds -= k;
    }

    /// Descriptors of the batch still in flight.
    pub fn fds(&self) -> usize {
        self.fds
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        if let Some(acct) = &self.to {
            acct.inflight.fetch_sub(self.fds, Ordering::Relaxed);
            acct.uncharge(self.fds * INFLIGHT_FD_COST + INFLIGHT_BATCH_COST);
        }
    }
}

#[cfg(test)]
#[path = "kmem_tests.rs"]
mod kmem_tests;
