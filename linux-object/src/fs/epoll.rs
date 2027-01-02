use super::*;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::sync::Arc;
use lock::Mutex;
use zircon_object::object::*;

/// How callers are actually using `epoll_wait(2)`, counted system-wide.
///
/// A box can be spending nearly all of its syscalls inside `epoll_pwait` for
/// two completely different reasons, and the aggregate tables in
/// `/proc/perf` cannot tell them apart: either userspace is passing a zero
/// timeout in a loop (a poll-spin the application chose), or this kernel is
/// handing back events that the caller does not consume and it comes
/// straight back in (a readiness bug here). The counters below record the
/// two inputs that separate those cases -- the timeout the caller asked for,
/// and whether the return carried any events -- because neither is
/// recoverable after the fact from a count of calls and an average duration.
///
/// Relaxed ordering throughout: these are diagnostic tallies, nothing
/// branches on them, and a lost increment under contention costs a count out
/// of hundreds of millions.
pub mod stats {
    use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

    /// Calls that asked for no wait at all (`timeout == 0`).
    static CALLS_NONBLOCK: AtomicU64 = AtomicU64::new(0);
    /// Calls that asked for a finite wait (`timeout > 0`).
    static CALLS_TIMED: AtomicU64 = AtomicU64::new(0);
    /// Calls that asked to wait indefinitely (`timeout < 0`).
    static CALLS_FOREVER: AtomicU64 = AtomicU64::new(0);
    /// Returns that carried no events, by timeout class.
    static EMPTY_NONBLOCK: AtomicU64 = AtomicU64::new(0);
    /// See [`EMPTY_NONBLOCK`].
    static EMPTY_TIMED: AtomicU64 = AtomicU64::new(0);
    /// Events delivered, summed over every return.
    static EVENTS_DELIVERED: AtomicU64 = AtomicU64::new(0);
    /// Ready bits an `EPOLLET` entry held back because nothing had moved
    /// since it last reported them. Each one is an `epoll_wait` return --
    /// and the syscall behind it -- that did not happen.
    static EDGE_SUPPRESSED: AtomicU64 = AtomicU64::new(0);
    /// Returns that carried an ERROR rather than events: `EINTR` for a
    /// deliverable signal, or a watched file whose `poll` failed.
    ///
    /// Counted because its absence hid a livelock for good. Every other exit
    /// from [`super::Epoll::wait`] was tallied and this one was not, so a
    /// process whose every `epoll_pwait` came back `EINTR` showed up in
    /// `/proc/perf` as millions of calls against a handful of delivered
    /// events, and the only way to see it was to subtract. On a hung Firefox
    /// (12-oct) that subtraction came to 3.056.442 calls of 3.130.607.
    static ERROR_RETURNS: AtomicU64 = AtomicU64::new(0);

    /// Classify one entry into `Epoll::wait` by the timeout it was given.
    pub(super) fn entered(timeout_msecs: isize) {
        match timeout_msecs {
            0 => &CALLS_NONBLOCK,
            n if n > 0 => &CALLS_TIMED,
            _ => &CALLS_FOREVER,
        }
        .fetch_add(1, Relaxed);
    }

    /// Record one return of `Epoll::wait` carrying `events` events.
    pub(super) fn returned(timeout_msecs: isize, events: usize) {
        if events == 0 {
            match timeout_msecs {
                0 => EMPTY_NONBLOCK.fetch_add(1, Relaxed),
                n if n > 0 => EMPTY_TIMED.fetch_add(1, Relaxed),
                // A `timeout < 0` wait only returns empty on an error path,
                // which does not come through here.
                _ => 0,
            };
        } else {
            EVENTS_DELIVERED.fetch_add(events as u64, Relaxed);
        }
    }

    /// Record one scan of an `EPOLLET` entry that was ready by level and
    /// reported nothing. See [`EDGE_SUPPRESSED`].
    pub(super) fn edge_suppressed() {
        EDGE_SUPPRESSED.fetch_add(1, Relaxed);
    }

    /// See [`EDGE_SUPPRESSED`]. Read on its own rather than through
    /// [`snapshot`] so the tuple every caller destructures keeps its arity.
    pub fn edge_suppressed_total() -> u64 {
        EDGE_SUPPRESSED.load(Relaxed)
    }

    /// Record one return of `Epoll::wait` that carried an error. See
    /// [`ERROR_RETURNS`].
    pub(super) fn returned_error() {
        ERROR_RETURNS.fetch_add(1, Relaxed);
    }

    /// See [`ERROR_RETURNS`]. Read on its own, as [`edge_suppressed_total`].
    pub fn error_returns_total() -> u64 {
        ERROR_RETURNS.load(Relaxed)
    }

    /// `(nonblock, timed, forever, empty_nonblock, empty_timed, events)`,
    /// for `/proc/perf/kernel`.
    pub fn snapshot() -> (u64, u64, u64, u64, u64, u64) {
        (
            CALLS_NONBLOCK.load(Relaxed),
            CALLS_TIMED.load(Relaxed),
            CALLS_FOREVER.load(Relaxed),
            EMPTY_NONBLOCK.load(Relaxed),
            EMPTY_TIMED.load(Relaxed),
            EVENTS_DELIVERED.load(Relaxed),
        )
    }
}

/// Max nesting depth for one epoll watching another (mirrors Linux's
/// `EP_MAX_NESTS`). Also bounds the cycle-detection walk in
/// `Epoll::contains_epoll` itself, so a bug elsewhere that let a cycle slip
/// past this check couldn't make the check's own recursion unbounded either.
const EPOLL_MAX_NEST_DEPTH: usize = 4;

/// What `Epoll::poll` can report: an epoll fd is readable or nothing.
const EPOLL_READABLE: PollEvents = PollEvents::IN.union(PollEvents::RDNORM);

/// `epoll_ctl(2)` operations.
const EPOLL_CTL_ADD: i32 = 1;
/// See [`EPOLL_CTL_ADD`].
const EPOLL_CTL_DEL: i32 = 2;
/// See [`EPOLL_CTL_ADD`].
const EPOLL_CTL_MOD: i32 = 3;

/// The four `epoll_ctl(2)` event bits that live above the 16 bits a
/// [`PollEvents`] can hold.
///
/// `EpollEvent::events` is a `u32` because Linux's `struct epoll_event` is,
/// but every reader in this file used to narrow it with `event.events as u16`
/// before handing it to `PollEvents::from_bits_truncate`. That cast dropped
/// all four on the floor, and the one that matters is `EPOLLONESHOT`: a
/// thread pool arms an fd with it precisely so that **one** worker is handed
/// the event and the rest are not, and re-arms with `EPOLL_CTL_MOD` when it
/// is done. Losing the bit turned that guarantee into its opposite -- the fd
/// stayed armed and every waiter got it, which is the race the flag exists to
/// prevent.
const EPOLLEXCLUSIVE: u32 = 1 << 28;
/// See [`EPOLLEXCLUSIVE`]. Keeps the system awake while the event is pending;
/// this kernel has no suspend, so it is accepted and does nothing.
const EPOLLWAKEUP: u32 = 1 << 29;
/// See [`EPOLLEXCLUSIVE`]. Report the fd once, then disable the entry until
/// an `EPOLL_CTL_MOD` re-arms it.
const EPOLLONESHOT: u32 = 1 << 30;
/// See [`EPOLLEXCLUSIVE`]. Edge-triggered: see [`edge_step`]. Honoured for
/// every file, measured against its publication counter
/// (`FileLike::readiness_seq`: eventfd, unix sockets, pipes) where there is
/// one and against the level alone where there is not -- see
/// [`UNCOUNTED_SEQ`].
const EPOLLET: u32 = 1 << 31;

/// The publication counter [`edge_step`] measures an `EPOLLET` entry against
/// when its file keeps none (`FileLike::readiness_seq` answered `None`):
/// a constant, so the only edge left is the one in the level itself -- a bit
/// that was low at the previous scan and is high now.
///
/// Reporting such an entry by level instead is the spin `EPOLLET` exists to
/// stop, and it is not hypothetical: the eventfd case alone cost Firefox's
/// parent process 31 million `epoll_wait` calls in five minutes (01-oct),
/// which is why eventfd, pipes and unix sockets got counters. Every other fd
/// class kept the spin -- a TCP or netlink socket, a signalfd, an inotify fd,
/// a timerfd, a nested epoll, a syncobj. `mio`, and so every `tokio` program,
/// registers every one of its sources with `EPOLLET`, and an idle connected
/// socket's `EPOLLOUT` is up for ever: reported by level, that is one
/// `epoll_pwait` per loop turn at full speed, with the `futex` traffic of
/// whatever the loop wakes on each turn behind it.
///
/// What the constant costs is the edge this kernel cannot see: a level that
/// rises without the file publishing anything and without a scan catching it
/// low in between. [`EDGE_REARM`] is the insurance for exactly that -- the
/// entry is reported again anyway after it, so such a program is late by
/// 250 ms rather than deaf for good. Linux, which sees every edge, would stay
/// quiet indefinitely; being *more* talkative than Linux is a cost an
/// edge-triggered program absorbs by construction, since it must tolerate a
/// spurious wakeup anyway.
const UNCOUNTED_SEQ: u64 = 0;

/// How long an edge-triggered entry stays quiet about a level that has not
/// moved, before it is reported again anyway.
///
/// Linux would stay quiet for ever. This is the insurance for an edge this
/// kernel does not see: a file whose level can rise without its producer
/// publishing anything. A program waiting on such an edge is late by this
/// much instead of asleep for good; one that is not waiting gets a spurious
/// event, which edge-triggered programs are written to absorb.
const EDGE_REARM: core::time::Duration = core::time::Duration::from_millis(250);

/// Where an edge-triggered entry stands: the file's publication counter when
/// the entry was last scanned, the bits it has already reported and has not
/// seen fall since, and when it last reported.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct EdgeState {
    seq: u64,
    quiet: u32,
    since: core::time::Duration,
}

/// One scan of an edge-triggered entry: whether it reports `ready` now, and
/// its state afterwards.
///
/// An edge is a publication (`seq` moved: data arrived, room freed, a write to
/// an eventfd that was readable already) or a bit that was low the last time
/// and is high now. Without one, a bit that was already reported stays quiet
/// however long it stays high -- which is the whole point. `mio`, under every
/// `tokio` program, never reads its eventfd waker: it registers it with
/// `EPOLLET` and lets each `write` be the edge. Reported by level, an eventfd
/// woken once is readable for ever and its event loop spins on `epoll_wait`.
/// Firefox's parent process did 31 million of them in five minutes (01-oct).
///
/// When it reports, it reports every ready bit, as `ep_item_poll` does.
///
/// The scans call [`edge_step_rearm`], which is this with the rearm chosen
/// by the file.
#[cfg(test)]
fn edge_step(
    prev: Option<EdgeState>,
    seq: u64,
    ready: u32,
    now: core::time::Duration,
) -> (bool, EdgeState) {
    edge_step_rearm(prev, seq, ready, now, true)
}

/// [`edge_step`], with [`EDGE_REARM`] applied only when `rearm` is set: a
/// file whose counter sees every edge it has (`FileLike::edge_rearm` answers
/// `false`) stays quiet as long as Linux would.
fn edge_step_rearm(
    prev: Option<EdgeState>,
    seq: u64,
    ready: u32,
    now: core::time::Duration,
    rearm: bool,
) -> (bool, EdgeState) {
    // A file whose counter sees every edge it has (`rearm` off) has had
    // none while the counter stands, whatever its level does now: a bit
    // that rose without a publication rose on no wait queue the entry is
    // on (a `/dev/fuse` file attached to its connection after the entry
    // was taken, which Linux's entry never hears of).
    if !rearm {
        if let Some(p) = prev {
            if p.seq == seq {
                return (
                    false,
                    EdgeState {
                        seq,
                        quiet: p.quiet & ready,
                        since: p.since,
                    },
                );
            }
        }
    }
    let quiet = match prev {
        Some(p) if p.seq == seq && (!rearm || now.saturating_sub(p.since) < EDGE_REARM) => {
            p.quiet & ready
        }
        _ => 0,
    };
    if ready & !quiet != 0 {
        let next = EdgeState {
            seq,
            quiet: ready,
            since: now,
        };
        (true, next)
    } else {
        let since = prev.map_or(now, |p| p.since);
        (false, EdgeState { seq, quiet, since })
    }
}

/// The bits `EPOLLEXCLUSIVE` may be combined with (Linux's
/// `EPOLLEXCLUSIVE_OK_BITS`): the two readiness bits, the two that are always
/// reported, and the three flags that do not change who gets woken.
const EPOLLEXCLUSIVE_OK_BITS: u32 = PollEvents::IN.bits() as u32
    | PollEvents::OUT.bits() as u32
    | PollEvents::ERR.bits() as u32
    | PollEvents::HUP.bits() as u32
    | EPOLLWAKEUP
    | EPOLLET
    | EPOLLEXCLUSIVE;

/// The events one interest-list entry reports for a readiness status.
///
/// The stored mask decides all four bits, `EPOLLERR`/`EPOLLHUP` included.
/// Those two are reported whether or not the caller asked for them, which is
/// why [`epoll_ctl_events`] puts them into every mask it stores -- so that the
/// one mask that reports nothing at all is the empty one, which only an
/// `EPOLLONESHOT` delivery can produce. `ep_item_poll` is the same `&`.
fn ready_events(events: u32, status: &PollStatus) -> u32 {
    let interest = PollEvents::from_bits_truncate(events as u16);
    (PollEvents::ready(status) & interest).bits() as u32
}

/// The event mask `epoll_ctl` stores for one interest-list entry, or the
/// error Linux reports for the request.
///
/// `EPOLLEXCLUSIVE` is the only bit `do_epoll_ctl` validates, and it validates
/// it three ways: it cannot be added by `EPOLL_CTL_MOD`, it cannot be put on a
/// nested epoll, and it cannot be mixed with a bit outside
/// [`EPOLLEXCLUSIVE_OK_BITS`]. All three exist because the flag changes *who*
/// is woken, and a request whose wake-up set is ambiguous is refused rather
/// than guessed at.
///
/// `EPOLLERR` and `EPOLLHUP` are forced in, as `do_epoll_ctl` does, so that
/// the stored mask alone says what the entry reports. That is what lets an
/// `EPOLLONESHOT` entry be disabled by zeroing its mask, the way
/// `ep_send_events` does it, instead of carrying a second flag that every
/// reader would have to remember to consult.
fn epoll_ctl_events(op: i32, events: u32, target_is_epoll: bool) -> LxResult<u32> {
    if events & EPOLLEXCLUSIVE != 0 {
        if op == EPOLL_CTL_MOD {
            return Err(LxError::EINVAL);
        }
        if target_is_epoll || events & !EPOLLEXCLUSIVE_OK_BITS != 0 {
            return Err(LxError::EINVAL);
        }
    }
    Ok(events | PollEvents::ERR.bits() as u32 | PollEvents::HUP.bits() as u32)
}

/// The two refusals `do_epoll_ctl` makes of the target file before it
/// looks at the op or the mask, in its order: a file with no poll
/// operation (`!file_can_poll`, `EPERM`), then the epoll itself
/// (`f.file == tf.file`, `EINVAL`).
///
/// A regular file was accepted and reported always ready, so an event
/// loop handed one (a log written by another process, a config file)
/// spun at full speed where Linux tells it `EPERM` and it falls back to
/// inotify or a timer. And adding an epoll to itself was `ELOOP`, the
/// answer for a cycle through other epolls, not the `EINVAL` Linux gives
/// the direct case.
fn epoll_target_verdict(target_can_epoll: bool, target_is_self: bool) -> LxResult<()> {
    if !target_can_epoll {
        return Err(LxError::EPERM);
    }
    if target_is_self {
        return Err(LxError::EINVAL);
    }
    Ok(())
}

lazy_static::lazy_static! {
    /// Serializes EPOLL_CTL_ADD of a nested epoll (one epoll fd watching
    /// another) so the cycle/depth check and the insert happen as one atomic
    /// step. Without this, two concurrent adds in opposite directions
    /// (thread 1: add B to A; thread 2: add A to B) could each pass
    /// `contains_epoll` before either inserts, still creating a cycle.
    /// Mirrors Linux's global `epmutex`, used for the same reason.
    static ref EPOLL_NEST_LOCK: Mutex<()> = Mutex::new(());
}

/// epoll implementation
pub struct Epoll {
    base: KObjectBase,
    inner: Mutex<EpollInner>,
    flags: Mutex<OpenFlags>,
    /// Published (`READABLE`) after every successful `epoll_ctl`. A wait
    /// parked on a snapshot of the interest list subscribes an edge on it, so
    /// an fd added already ready, or a one-shot entry re-armed, wakes it to
    /// take a fresh snapshot -- as `ep_insert`/`ep_modify` wake `ep->wq` --
    /// instead of leaving it asleep until the covered backstop.
    changes: Arc<Mutex<crate::sync::EventBus>>,
    /// When a look of a wait last polled every entry: the timer in ns, `0`
    /// for never (see `fast`).
    last_full_look: core::sync::atomic::AtomicU64,
    /// The fd the last wait cut its answer off after (`maxevents` reached),
    /// as an `i32`, or `-1`. The next look starts after it and comes round:
    /// see `wait`.
    rotate_after: core::sync::atomic::AtomicI32,
    /// The lists of the last wait, empty, for the next one.
    spare: Mutex<Option<Lists>>,
    /// Whether `spare` may hold any, so that a wait on an epoll that never
    /// needed a list does not take the lock to find none.
    has_spare: core::sync::atomic::AtomicBool,
}

/// The lists one wait works with. Every look of every wait asked the heap
/// for each of them, five or six requests for an event loop that watches one
/// socket; they are the same size from one wait to the next.
#[derive(Default)]
struct Lists {
    /// The snapshot of the interest list.
    watched: Vec<Watched>,
    delivered: Vec<(FileDesc, Arc<dyn FileLike>)>,
    edges: Vec<(FileDesc, Arc<dyn FileLike>, EdgeState, bool)>,
    /// Only the entries whose subscription changes: a wait on fds that stay
    /// as they were puts nothing in it.
    levels: Vec<Scanned>,
    subs: Vec<crate::sync::ReadinessSub>,
}

/// The longest lists kept between waits: a server's epoll of thousands of
/// descriptors gives the memory back when its wait returns.
const LISTS_KEPT: usize = 64;

impl Lists {
    /// Let go of everything the lists hold, keeping their memory.
    fn clear(&mut self) {
        self.subs.clear();
        self.watched.clear();
        self.delivered.clear();
        self.edges.clear();
        self.levels.clear();
    }
}

/// The [`Lists`] of one wait: the epoll's spare ones unless another wait on
/// it has them, and the spare ones again once it returns, or is dropped
/// half way.
struct Borrowed<'a> {
    of: &'a Epoll,
    lists: Lists,
}

impl<'a> Borrowed<'a> {
    fn new(of: &'a Epoll) -> Self {
        let lists = if of.has_spare.load(core::sync::atomic::Ordering::Relaxed) {
            of.spare.lock().take().unwrap_or_default()
        } else {
            Lists::default()
        };
        Self { of, lists }
    }
}

impl Drop for Borrowed<'_> {
    fn drop(&mut self) {
        if self.lists.watched.capacity() == 0 {
            return;
        }
        let mut lists = core::mem::take(&mut self.lists);
        // Before the lock: a file whose last handle this is closes here.
        lists.clear();
        if lists.watched.capacity() <= LISTS_KEPT {
            let unkept = self.of.spare.lock().replace(lists);
            drop(unkept);
            self.of
                .has_spare
                .store(true, core::sync::atomic::Ordering::Relaxed);
        }
    }
}

struct EpollInner {
    /// Each watched fd maps to its requested event mask plus a handle to the
    /// underlying file. The file handle lets `Epoll::poll()` report readiness
    /// of the watched fds *without* a process context — which is what makes a
    /// nested epoll (an epoll fd added to another epoll's interest list) work.
    /// wlroots/labwc relies on exactly this: it adds `libinput_get_fd()` (an
    /// epoll fd) to its `wl_event_loop` epoll, so the outer epoll must surface
    /// the inner epoll's readiness or input events are never dispatched.
    interest_list: BTreeMap<FileDesc, (EpollEvent, Arc<dyn FileLike>)>,
    /// [`EdgeState`] of the `EPOLLET` entries that have been scanned. Any
    /// `EPOLL_CTL_*` on the fd starts it over, as `ep_modify` re-reports a
    /// level that is already up.
    edge: BTreeMap<FileDesc, EdgeState>,
    /// Every entry of `interest_list` again, as (description, number): the
    /// order Linux keeps its own interest tree in, since `ep_cmp_ffd`
    /// compares the file first and the number second. The entries that watch
    /// one description sit together, so [`Epoll::forget_closed`] finds them
    /// without walking the rest. Linux finds them through `file->f_ep`, and
    /// either way a close costs about the same however many other files the
    /// epoll watches: 0.68 us with 256, 0.78 us with eight thousand. It was a
    /// `retain` over the whole interest list: 23 us for each close in an
    /// event loop holding eight thousand connections, and `n` squared to
    /// close all `n` (`close_watched_and_rewatch_of_*` in
    /// `benches/process.rs`). The second tree has a price: with only the one
    /// file watched, a close and re-add costs 0.49 us where it cost 0.44.
    ///
    /// The description is its address as a number, as the process's
    /// `holders` keeps it, and for the same reason it is a safe key: the
    /// interest list holds a strong reference to every description named
    /// here, so no address is reused while it is in the set. The invariant is
    /// exact: these are exactly the pairs of `interest_list`. Only
    /// [`EpollInner::watch`], [`EpollInner::unwatch`] and
    /// [`EpollInner::forget_one`] add or remove an entry of either.
    by_file: BTreeSet<(usize, FileDesc)>,
    /// The subscriptions of the level-triggered entries the first look of a
    /// wait may pass (see `fast`). A subset of `interest_list`'s numbers;
    /// [`EpollInner::watch`], [`EpollInner::unwatch`] and
    /// [`EpollInner::forget_one`] drop an entry's, so a change of the mask or
    /// the file is armed again from nothing.
    armed: BTreeMap<FileDesc, fast::Armed>,
    /// The process every entry of `interest_list` is charged to,
    /// [`EPITEM_COST`] each: the one that made this epoll. Linux charges an
    /// `epitem` to whoever calls `epoll_ctl` (`GFP_KERNEL_ACCOUNT`), which
    /// is the maker unless the epoll was passed to another process; charging
    /// the maker needs no record per entry. An event loop of a few thousand
    /// connections is a few hundred KiB, and without a charge a process
    /// with `n` epolls of `RLIMIT_NOFILE` entries each held `n` times that.
    account: Option<Arc<crate::kmem::KmemAccount>>,
}

/// What one entry of an interest list costs the kernel, as charged: its
/// share of the three trees that hold it.
pub const EPITEM_COST: usize = core::mem::size_of::<(FileDesc, (EpollEvent, Arc<dyn FileLike>))>()
    + core::mem::size_of::<(usize, FileDesc)>()
    + core::mem::size_of::<(FileDesc, EdgeState)>();

impl Drop for EpollInner {
    fn drop(&mut self) {
        if let Some(acct) = &self.account {
            acct.uncharge(self.interest_list.len() * EPITEM_COST);
        }
    }
}

impl EpollInner {
    /// The address of an open file description, as the process's own
    /// `description_key` takes it: the thin half of the `dyn` pointer.
    fn description_key(file: &Arc<dyn FileLike>) -> usize {
        Arc::as_ptr(file) as *const () as usize
    }

    /// Watch `file` under `fd` with `event`, in place of whatever `fd`
    /// watched before.
    /// Says whether it replaced an entry.
    fn watch(&mut self, fd: FileDesc, event: EpollEvent, file: Arc<dyn FileLike>) -> bool {
        // The entry it replaces leaves (see `forget_one`).
        let _change = crate::net::unix::gc::EdgeChange::begin();
        let key = Self::description_key(&file);
        self.armed.remove(&fd);
        let old = self.interest_list.insert(fd, (event, file));
        if let Some((_, old)) = &old {
            // Out before the new pair goes in: an `EPOLL_CTL_MOD` of the same
            // file has the same pair, and taking it out afterwards would
            // leave that entry with none.
            self.by_file.remove(&(Self::description_key(old), fd));
        }
        self.by_file.insert((key, fd));
        old.is_some()
    }

    /// Stop watching `fd`, and hand back what it watched.
    fn unwatch(&mut self, fd: FileDesc) -> Option<(EpollEvent, Arc<dyn FileLike>)> {
        let _change = crate::net::unix::gc::EdgeChange::begin();
        let entry = self.interest_list.remove(&fd)?;
        self.armed.remove(&fd);
        self.by_file.remove(&(Self::description_key(&entry.1), fd));
        self.uncharge_one();
        Some(entry)
    }

    /// Charge the entry `EPOLL_CTL_ADD` is about to make, or refuse it
    /// (`ENOMEM`, which epoll_ctl(2) lists).
    fn charge_one(&self) -> LxResult<()> {
        if let Some(acct) = &self.account {
            acct.try_charge(EPITEM_COST)?;
        }
        Ok(())
    }

    /// An entry left `interest_list`: give its charge back.
    fn uncharge_one(&self) {
        if let Some(acct) = &self.account {
            acct.uncharge(EPITEM_COST);
        }
    }

    /// Drop one entry that watches the description at `key`, and say
    /// whether there was one. The pair leaves the index first, so a loop on
    /// this ends even if the two had come apart.
    ///
    /// An entry is a reference the unix socket collector counts as this
    /// epoll's (an epoll sent in flight that watches the socket it rides
    /// in is a cycle), so taking one out is an `EdgeChange`.
    fn forget_one(&mut self, key: usize) -> bool {
        let _change = crate::net::unix::gc::EdgeChange::begin();
        let Some(&(_, fd)) = self
            .by_file
            .range((key, FileDesc(i32::MIN))..=(key, FileDesc(i32::MAX)))
            .next()
        else {
            return false;
        };
        self.by_file.remove(&(key, fd));
        if self.interest_list.remove(&fd).is_some() {
            self.uncharge_one();
        }
        self.edge.remove(&fd);
        self.armed.remove(&fd);
        true
    }
}

/// epoll event
#[repr(C)]
#[cfg_attr(target_arch = "x86_64", repr(packed))]
#[derive(Clone, Copy, Debug)]
pub struct EpollEvent {
    /// events
    pub events: u32,
    /// data
    pub data: u64,
}

impl_kobject!(Epoll);

impl Epoll {
    /// create an epoll instance
    pub fn new(flags: OpenFlags) -> Arc<Self> {
        Arc::new(Epoll {
            base: KObjectBase::new(),
            inner: Mutex::new(EpollInner {
                interest_list: BTreeMap::new(),
                edge: BTreeMap::new(),
                by_file: BTreeSet::new(),
                armed: BTreeMap::new(),
                account: crate::kmem::current(),
            }),
            flags: Mutex::new(flags),
            changes: crate::sync::EventBus::new(),
            last_full_look: core::sync::atomic::AtomicU64::new(0),
            rotate_after: core::sync::atomic::AtomicI32::new(-1),
            spare: Mutex::new(None),
            has_spare: core::sync::atomic::AtomicBool::new(false),
        })
    }

    /// Where [`Self::changes`] stands, read BEFORE the interest list is
    /// snapshotted: a `ctl` after the read moves it, and the edge
    /// subscription taken with it then fires at once.
    fn change_seq(&self) -> u64 {
        self.changes.lock().seq_for(crate::sync::Event::READABLE)
    }

    /// Wake a wait parked on a snapshot older than `seen`.
    fn subscribe_change(&self, waker: &core::task::Waker, seen: u64) -> crate::sync::ReadinessSub {
        crate::sync::subscribe_edge_on(&self.changes, crate::sync::Event::READABLE, waker, seen)
    }

    /// add, modify, or remove a file descriptor from the interest list. `file`
    /// is the resolved handle for `fd` (required for ADD/MOD; ignored for DEL).
    pub fn ctl(
        &self,
        op: i32,
        fd: FileDesc,
        event: EpollEvent,
        file: Option<Arc<dyn FileLike>>,
    ) -> LxResult<usize> {
        // The target is judged first, for every op, as `do_epoll_ctl` does
        // it: a file that cannot be polled is EPERM and this epoll itself is
        // EINVAL, before the op, the mask or the interest list.
        if let Some(target) = file.as_ref() {
            let target_is_self = core::ptr::eq(
                Arc::as_ptr(target) as *const u8,
                self as *const Self as *const u8,
            );
            epoll_target_verdict(target.can_epoll(), target_is_self)?;
        }
        // The mask is settled before the interest list is touched, as
        // `do_epoll_ctl` does it: a request this kernel will not honour is
        // EINVAL whether or not the fd happens to be watched already, and the
        // stored mask is the one the readiness scan will be held to.
        let event = if op == EPOLL_CTL_ADD || op == EPOLL_CTL_MOD {
            let target = file.as_ref().ok_or(LxError::EBADF)?;
            let target_is_epoll = target.clone().downcast_arc::<Epoll>().is_ok();
            EpollEvent {
                events: epoll_ctl_events(op, event.events, target_is_epoll)?,
                data: event.data,
            }
        } else {
            event
        };
        let mut inner = self.inner.lock();
        inner.edge.remove(&fd);
        match op {
            EPOLL_CTL_ADD => {
                let file = file.ok_or(LxError::EBADF)?;
                // Linux keys the interest list by (file, fd), so `EEXIST` is
                // for the SAME description under the same number. An entry
                // whose description is no longer the one at `fd` is a number
                // that was closed and handed out again: the caller cannot
                // reach the old description through `fd` any more, and it
                // cannot `EPOLL_CTL_DEL` a file it has no descriptor for.
                if let Some((_, watched)) = inner.interest_list.get(&fd) {
                    if Arc::ptr_eq(watched, &file) {
                        return Err(LxError::EEXIST);
                    }
                    inner.unwatch(fd);
                }
                // If the target is itself an epoll, reject a self-add or any
                // nesting that would create a cycle or exceed
                // EPOLL_MAX_NEST_DEPTH. any_ready()'s recursion through
                // file.poll() has no other terminating condition -- a cycle
                // recurses forever, and even an acyclic chain deep enough can
                // overflow a coroutine's guard-page-less stack (the same bug
                // class root-caused once already for unbounded path
                // recursion, commit b448c77e).
                if let Ok(target) = file.clone().downcast_arc::<Epoll>() {
                    // Serialize against a concurrent nested add elsewhere so
                    // the check and the insert are atomic as a unit (see
                    // EPOLL_NEST_LOCK's doc comment) -- drop our own lock
                    // first since contains_epoll never needs to re-lock
                    // `self` (it returns as soon as it reaches `self` by
                    // pointer, before locking that node), but a *different*
                    // epoll's `ctl` could still be walking through us.
                    drop(inner);
                    let _nest_guard = EPOLL_NEST_LOCK.lock();
                    if target.contains_epoll(self, 0) {
                        return Err(LxError::ELOOP);
                    }
                    inner = self.inner.lock();
                    if let Some((_, watched)) = inner.interest_list.get(&fd) {
                        if Arc::ptr_eq(watched, &file) {
                            return Err(LxError::EEXIST);
                        }
                    }
                }
                inner.charge_one()?;
                // A number another thread filled while the lock was down
                // for the nesting check is replaced: one entry, one charge.
                if inner.watch(fd, event, file) {
                    inner.uncharge_one();
                }
            }
            EPOLL_CTL_DEL => {
                inner.unwatch(fd).ok_or(LxError::ENOENT)?;
            }
            EPOLL_CTL_MOD => {
                let file = file.ok_or(LxError::EBADF)?;
                if !inner.interest_list.contains_key(&fd) {
                    return Err(LxError::ENOENT);
                }
                inner.watch(fd, event, file);
            }
            _ => return Err(LxError::EINVAL),
        }
        drop(inner);
        self.changes.lock().set(crate::sync::Event::READABLE);
        Ok(0)
    }

    /// Disable the entries an `EPOLLONESHOT` delivery has just used up.
    ///
    /// `ep_send_events` clears the event bits of a one-shot entry as it hands
    /// the event out, leaving the entry in the interest list reporting nothing
    /// until an `EPOLL_CTL_MOD` puts a mask back. Zeroing the mask is the
    /// whole mechanism, which is why `epoll_ctl` forces `EPOLLERR`/`EPOLLHUP`
    /// in: an armed entry can never have an empty mask by accident.
    ///
    /// The scan runs on a snapshot taken without the lock, so the file handle
    /// is compared by pointer before anything is written: between the scan and
    /// here, another thread may have dropped this fd and handed the number to
    /// a different file, and that one was never delivered anything.
    fn disarm_oneshot(&self, delivered: &[(FileDesc, Arc<dyn FileLike>)]) {
        if delivered.is_empty() {
            return;
        }
        let mut inner = self.inner.lock();
        for (fd, file) in delivered {
            if let Some((event, current)) = inner.interest_list.get_mut(fd) {
                if event.events & EPOLLONESHOT != 0 && Arc::ptr_eq(current, file) {
                    event.events = 0;
                }
            }
        }
    }

    /// Drop every entry that watches `file`: a descriptor of it was closed,
    /// and it was the last one in its table holding that description.
    ///
    /// This is `eventpoll_release`, which `__fput` runs when the last
    /// reference to an open file description goes away, and it is what
    /// epoll(7) promises under "Will closing a file descriptor cause it to be
    /// removed from all epoll interest lists?". Nothing here did it, so a
    /// process that closed a watched descriptor without an `EPOLL_CTL_DEL`
    /// first (most of them: the manual says close is enough) kept it in three
    /// ways at once. The interest list held the description alive, so the
    /// peer of a closed socket or pipe never saw EOF or `EPIPE` while the
    /// event loop lived. `epoll_wait` kept returning the dead entry with its
    /// old `data`, and the `read` the program then did on that number was
    /// `EBADF`, forever, at full speed. And when the number came back from
    /// `accept` or `open`, `EPOLL_CTL_ADD` on it was `EEXIST`.
    ///
    /// Matched by description, not by number: the entry is keyed by the
    /// number it was added under, and the descriptor whose close ended the
    /// description may be a `dup` under another one. Compared by pointer, as
    /// `disarm_oneshot` does, because a number that was closed and reopened
    /// may already watch its new description. Returns how many entries went.
    ///
    /// The entries are found through [`EpollInner::by_file`], as Linux finds
    /// them through `file->f_ep`, not by walking the interest list.
    pub fn forget_closed(&self, file: &Arc<dyn FileLike>) -> usize {
        let key = EpollInner::description_key(file);
        let mut inner = self.inner.lock();
        let mut gone = 0;
        while inner.forget_one(key) {
            gone += 1;
        }
        gone
    }

    /// A reference to each watched file `keep` accepts, one per entry: what
    /// the unix socket collector follows through an epoll
    /// (`crate::net::unix::gc`).
    pub(crate) fn watched_files_where(
        &self,
        keep: impl Fn(&Arc<dyn FileLike>) -> bool,
    ) -> Vec<Arc<dyn FileLike>> {
        let inner = self.inner.lock();
        inner
            .interest_list
            .values()
            .map(|(_, file)| file)
            .filter(|file| keep(file))
            .cloned()
            .collect()
    }

    /// The file watched under `fd`, as `kcmp(KCMP_EPOLL_TFD)` asks for it:
    /// the `toff`-th entry added under that number (`ep_find_tfd`). Linux
    /// keys its list by file and number, so a number closed and handed out
    /// again while its first file stayed open elsewhere can have several;
    /// here the new entry takes the old one's place, and there is only ever
    /// a first.
    pub fn watched(&self, fd: FileDesc, toff: u32) -> Option<Arc<dyn FileLike>> {
        if toff != 0 {
            return None;
        }
        let inner = self.inner.lock();
        inner.interest_list.get(&fd).map(|(_, file)| file.clone())
    }

    /// Store the [`EdgeState`]s a scan computed, for the entries that still
    /// watch the file the scan looked at.
    fn store_edges(&self, scanned: &[(FileDesc, Arc<dyn FileLike>, EdgeState, bool)]) {
        if scanned.is_empty() {
            return;
        }
        let mut inner = self.inner.lock();
        for (fd, file, state, _counted) in scanned {
            let current = match inner.interest_list.get(fd) {
                Some((event, current)) => event.events & EPOLLET != 0 && Arc::ptr_eq(current, file),
                None => false,
            };
            if current {
                inner.edge.insert(*fd, *state);
            }
        }
    }

    /// Keep what a look learnt about the level-triggered entries it polled:
    /// a subscription taken for one, and whether it was ready. Only for an
    /// entry that still watches the file the look polled, with a mask that
    /// is still level-triggered.
    fn store_armed(&self, scanned: &mut Vec<Scanned>) {
        if scanned.is_empty() {
            return;
        }
        let mut inner = self.inner.lock();
        for (fd, file, armed, ready) in scanned.drain(..) {
            let current = match inner.interest_list.get(&fd) {
                Some((event, current)) => {
                    event.events & EPOLLET == 0 && Arc::ptr_eq(current, &file)
                }
                None => false,
            };
            if !current {
                continue;
            }
            match armed {
                Some(mut armed) => {
                    armed.ready = ready;
                    inner.armed.insert(fd, armed);
                }
                None => {
                    if let Some(kept) = inner.armed.get_mut(&fd) {
                        kept.ready = ready;
                    }
                }
            }
        }
    }

    /// Whether `needle` (some other epoll, compared by identity) is
    /// reachable by walking outward from `self` through nested epolls --
    /// i.e. whether `self` already (transitively) watches `needle`. Used by
    /// `ctl`'s ADD path to reject a nesting that would create a cycle.
    /// `depth >= EPOLL_MAX_NEST_DEPTH` conservatively answers "yes" (refuse
    /// rather than risk missing a cycle further down) rather than growing
    /// unbounded itself.
    fn contains_epoll(&self, needle: *const Epoll, depth: usize) -> bool {
        if core::ptr::eq(self, needle) {
            return true;
        }
        if depth >= EPOLL_MAX_NEST_DEPTH {
            return true;
        }
        // Snapshot then drop the lock before recursing, same reasoning as
        // any_ready(): a watched fd can itself be an epoll that re-enters.
        let entries: Vec<Arc<dyn FileLike>> = self
            .inner
            .lock()
            .interest_list
            .values()
            .map(|(_, f)| f.clone())
            .collect();
        for f in entries {
            if let Ok(child) = f.downcast_arc::<Epoll>() {
                if child.contains_epoll(needle, depth + 1) {
                    return true;
                }
            }
        }
        false
    }

    /// Returns whether any watched fd is currently ready for its requested
    /// events. Shared by `poll`/`async_poll` so a nested epoll surfaces its
    /// inner readiness to an outer epoll/poll.
    ///
    /// Nested epolls (libinput's fd inside wlroots) are walked **iteratively**
    /// with an explicit heap stack — recursive `file.poll() → any_ready()`
    /// stacked a fresh interest-list snapshot frame per nest level on the
    /// coroutine stack during labwc bring-up.
    fn any_ready(&self) -> bool {
        // Each entry carries the edge state its own epoll keeps for it: an
        // `EPOLLET` entry is ready only if a wait on that epoll would report
        // it now (`ep_eventpoll_poll` looks at the ready list, which holds an
        // edge-triggered item only between its wakeup and the `epoll_wait`
        // that hands it out).
        type Item = (EpollEvent, Arc<dyn FileLike>, usize, Option<EdgeState>);
        fn entries(inner: &EpollInner, depth: usize) -> Vec<Item> {
            inner
                .interest_list
                .iter()
                .map(|(fd, (e, f))| (*e, f.clone(), depth, inner.edge.get(fd).copied()))
                .collect()
        }
        let mut stack: Vec<Item> = entries(&self.inner.lock(), 0);
        while let Some((event, file, depth, edge)) = stack.pop() {
            if let Ok(child) = file.clone().downcast_arc::<Epoll>() {
                if depth >= EPOLL_MAX_NEST_DEPTH {
                    continue;
                }
                let nested = entries(&child.inner.lock(), depth + 1);
                stack.extend(nested);
                continue;
            }
            let interest = PollEvents::from_bits_truncate(event.events as u16);
            let Ok(status) = file.poll(interest) else {
                continue;
            };
            let ready = ready_events(event.events, &status);
            if ready == 0 {
                continue;
            }
            // Level-triggered, or edge-triggered and never handed out by a
            // wait yet: ready, as Linux's ready list would hold it.
            let Some(edge) = edge.filter(|_| event.events & EPOLLET != 0) else {
                return true;
            };
            // Read, never stored: only a wait hands the edge out. Without
            // this an `EPOLLIN | EPOLLET` entry on an always-readable file
            // kept the epoll fd readable for ever, and a `poll()` on it never
            // slept: libmount's monitor (an epoll holding
            // `/proc/self/mountinfo` edge-triggered, polled by GLib) spun
            // udisksd, gvfs-udisks2-volume-monitor and gvfsd-trash at 100 %
            // of a CPU each. The counter is read after the level here, not
            // before as a wait does: a publication in between shows as a
            // moved counter, which reports -- a spurious wakeup at worst.
            let seq = file.readiness_seq(interest).unwrap_or(UNCOUNTED_SEQ);
            let (report, _) = edge_step_rearm(
                Some(edge),
                seq,
                ready,
                kernel_hal::timer::timer_now(),
                file.edge_rearm(),
            );
            if report {
                return true;
            }
        }
        false
    }
}

#[async_trait]
impl FileLike for Epoll {
    fn flags(&self) -> OpenFlags {
        *self.flags.lock()
    }

    /// `epoll_create1`: `anon_inode_getfile("[eventpoll]", ...)`.
    fn link_name(&self) -> String {
        String::from("anon_inode:[eventpoll]")
    }

    fn set_flags(&self, f: OpenFlags) -> LxResult {
        // Same trap as eventfd/signalfd/timerfd before `take_settable`: a
        // no-op `Ok(())` made `fcntl(F_SETFL, O_NONBLOCK)` "succeed" while
        // `F_GETFL` never changed.
        self.flags.lock().take_settable(f);
        Ok(())
    }

    // Linux `eventpoll_fops` has no `.read`/`.write` — vfs returns `-EINVAL`,
    // not `-ENOSYS` (which means "syscall missing"). Probes that treat those
    // differently must see the Linux errno.
    async fn read(&self, _buf: &mut [u8]) -> LxResult<usize> {
        Err(LxError::EINVAL)
    }

    fn write(&self, _buf: &[u8]) -> LxResult<usize> {
        Err(LxError::EINVAL)
    }

    async fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> LxResult<usize> {
        Err(LxError::EINVAL)
    }

    fn write_at(&self, _offset: u64, _buf: &[u8]) -> LxResult<usize> {
        Err(LxError::EINVAL)
    }

    /// A nested epoll parks the waker on everything it watches, so the
    /// outer wait can stretch its backstop like it does for any other
    /// covered fd.
    ///
    /// It used to answer `None`, and a single nested epoll in a set kept the
    /// whole set on the 4 ms re-scan tick. That is the shape of every
    /// Wayland compositor's main loop (`libinput_get_fd` is an epoll fd), so
    /// an idle desktop woke its compositor 250 times a second to find
    /// nothing.
    ///
    /// Answers `None`, and leaves the caller on the short tick, whenever one
    /// entry anywhere below cannot be covered: the child cannot subscribe,
    /// the entry is edge-triggered (a level subscription would fire at once
    /// on a level the child is suppressing, and spin), or the nesting goes
    /// past [`EPOLL_MAX_NEST_DEPTH`]. An entry with an empty mask (a used-up
    /// `EPOLLONESHOT`) can never become ready and needs nothing.
    ///
    /// Taken only after the caller's scan found the epoll not ready, so no
    /// level entry below is up: a level subscription parks instead of firing.
    /// Walked iteratively, like [`Self::any_ready`].
    fn subscribe_readiness(
        &self,
        events: PollEvents,
        waker: &core::task::Waker,
    ) -> Option<crate::sync::ReadinessSub> {
        // An epoll fd is only ever readable. Asked for anything else it can
        // never become ready, and parking on its children would fire on a
        // readable one at once and spin the caller.
        if !events.intersects(EPOLL_READABLE) {
            return Some(crate::sync::ReadinessSub::noop());
        }
        let mut stack: Vec<(EpollEvent, Arc<dyn FileLike>, usize)> = Vec::new();
        let mut subs: Vec<crate::sync::ReadinessSub> = Vec::new();
        subs.try_reserve(1).ok()?;
        let seen = self.change_seq();
        {
            let inner = self.inner.lock();
            stack.try_reserve_exact(inner.interest_list.len()).ok()?;
            for (event, file) in inner.interest_list.values() {
                stack.push((*event, file.clone(), 0));
            }
        }
        subs.push(self.subscribe_change(waker, seen));
        while let Some((event, file, depth)) = stack.pop() {
            if event.events & EPOLLET != 0 {
                return None;
            }
            let interest = PollEvents::from_bits_truncate(event.events as u16);
            if interest.is_empty() {
                continue;
            }
            if let Ok(child) = file.clone().downcast_arc::<Epoll>() {
                // Same rule one level down: an entry that does not ask for
                // the child to be readable cannot be made ready by it.
                if !interest.intersects(EPOLL_READABLE) {
                    continue;
                }
                if depth >= EPOLL_MAX_NEST_DEPTH {
                    return None;
                }
                subs.try_reserve(1).ok()?;
                let seen = child.change_seq();
                {
                    let inner = child.inner.lock();
                    stack.try_reserve(inner.interest_list.len()).ok()?;
                    for (event, file) in inner.interest_list.values() {
                        stack.push((*event, file.clone(), depth + 1));
                    }
                }
                subs.push(child.subscribe_change(waker, seen));
                continue;
            }
            subs.try_reserve(1).ok()?;
            subs.push(file.subscribe_readiness(interest, waker)?);
        }
        crate::sync::ReadinessSub::try_new(move || drop(subs))
    }

    /// What a watched file publishes, while its entry asks for it, tells `l`
    /// the epoll is readable, in the publisher's context: an io_uring poll of
    /// an epoll then completes where the event happens (`ep_poll_callback`
    /// waking the epoll's own waiters). `None` when an entry cannot be
    /// covered so (edge-triggered, or a file with no listeners): the caller
    /// waits the ordinary way instead.
    fn listen_events(
        &self,
        events: PollEvents,
        l: crate::sync::Listener,
    ) -> Option<crate::sync::ReadinessSub> {
        if !events.intersects(EPOLL_READABLE) {
            return None;
        }
        let entries: Vec<(EpollEvent, Arc<dyn FileLike>)> =
            self.inner.lock().interest_list.values().cloned().collect();
        let mut subs: Vec<crate::sync::ReadinessSub> = Vec::new();
        subs.try_reserve_exact(entries.len()).ok()?;
        for (event, file) in entries {
            if event.events & EPOLLET != 0 {
                return None;
            }
            let interest = PollEvents::from_bits_truncate(event.events as u16);
            if interest.is_empty() {
                continue;
            }
            let mask = super::poll_events_to_bus_mask(interest)
                | crate::sync::Event::ERROR
                | crate::sync::Event::CLOSED;
            let l = l.clone();
            let fwd: crate::sync::Listener = Arc::new(move |set, _new| {
                if set.intersects(mask) {
                    l(crate::sync::Event::READABLE, crate::sync::Event::READABLE)
                } else {
                    false
                }
            });
            subs.push(file.listen_events(interest, fwd)?);
        }
        crate::sync::ReadinessSub::try_new(move || drop(subs))
    }

    /// An epoll fd counts as an input device when anything it watches is one.
    ///
    /// `libinput_get_fd` returns libinput's own epoll fd, and that is what a
    /// compositor puts in its event loop -- so the evdev nodes are never in
    /// the outer wait's interest list, only one level down. Without this walk
    /// the one wait that most needs the input waker list (labwc's) would not
    /// register on it, and the mouse would keep being found by the re-scan
    /// tick instead of by its own interrupt.
    ///
    /// Walked iteratively and depth-bounded for the same reason `any_ready`
    /// is: a recursive walk stacked a snapshot per nest level on the
    /// coroutine stack during desktop bring-up.
    fn is_input_device(&self) -> bool {
        let mut stack: Vec<(Arc<dyn FileLike>, usize)> = self
            .inner
            .lock()
            .interest_list
            .values()
            .map(|(_, f)| (f.clone(), 0usize))
            .collect();
        while let Some((file, depth)) = stack.pop() {
            if let Ok(child) = file.clone().downcast_arc::<Epoll>() {
                if depth >= EPOLL_MAX_NEST_DEPTH {
                    continue;
                }
                let nested: Vec<(Arc<dyn FileLike>, usize)> = child
                    .inner
                    .lock()
                    .interest_list
                    .values()
                    .map(|(_, f)| (f.clone(), depth + 1))
                    .collect();
                stack.extend(nested);
                continue;
            }
            if file.is_input_device() {
                return true;
            }
        }
        false
    }

    fn poll(&self, _events: PollEvents) -> LxResult<PollStatus> {
        // An epoll fd is readable iff any watched fd is ready. Surfacing this is
        // what lets a nested epoll (e.g. libinput's fd inside wlroots' event
        // loop) wake an outer epoll/poll.
        Ok(PollStatus {
            read: self.any_ready(),
            write: false,
            error: false,
            hangup: false,
        })
    }

    async fn async_poll(&self, _events: PollEvents) -> LxResult<PollStatus> {
        Ok(PollStatus {
            read: self.any_ready(),
            write: false,
            error: false,
            hangup: false,
        })
    }
}

/// One interest-list entry as a scan sees it: the fd, its mask, its file,
/// and what the quick look keeps for it (see [`Kept`]).
type Watched = (FileDesc, EpollEvent, Arc<dyn FileLike>, Kept);

/// A level entry whose quick-look state a scan changed: the fd, the file it
/// polled, the subscription it took (if any), and whether it was ready.
type Scanned = (FileDesc, Arc<dyn FileLike>, Option<fast::Armed>, bool);

/// What a scan knows of an entry's [`fast::Armed`] before it polls it.
#[derive(Clone, Copy)]
struct Kept {
    /// Whether to take a new subscription if the poll finds the entry quiet:
    /// a level entry with no subscription, or one that has fired.
    arm: bool,
    /// The `ready` its subscription holds, when it has one: a poll that
    /// agrees with it and takes no new one leaves nothing to store.
    ready: Option<bool>,
    /// The stored [`EdgeState`] of an edge-triggered entry, taken with the
    /// snapshot: copying the one entry, not the whole `edge` map per look.
    edge: Option<EdgeState>,
}

impl Epoll {
    /// wait for events on the interest list
    pub async fn wait(&self, maxevents: usize, timeout_msecs: isize) -> LxResult<Vec<EpollEvent>> {
        let begin_time = kernel_hal::timer::timer_now();
        // Counted on entry, not per re-scan: one syscall is one wait, however
        // many times the loop below goes round. See [`stats`].
        stats::entered(timeout_msecs);
        // The place this wait has on its thread to be woken by a signal,
        // kept for the whole call and given back when it returns.
        let mut signal = crate::sync::SignalWake::new();
        // The first look of the call may pass the quiet entries (see
        // `fast`); every look after a sleep is a full one, as is the one a
        // wait takes before it sleeps.
        let mut quick = {
            let now = begin_time.as_nanos() as u64;
            let last = self
                .last_full_look
                .load(core::sync::atomic::Ordering::Relaxed);
            last != 0 && now.saturating_sub(last) < fast::FULL_LOOK_NS
        };
        let mut borrowed = Borrowed::new(self);
        let lists = &mut borrowed.lists;
        loop {
            lists.clear();
            let Lists {
                watched: interest_list,
                delivered,
                edges: scanned_edges,
                levels: scanned_levels,
                subs,
            } = &mut *lists;
            // Snapshot the interest list, keeping each watched file's OWN
            // `Arc<dyn FileLike>`. Two reasons this is the handle to poll,
            // rather than re-resolving the fd number through the process:
            //  * Correctness — epoll watches the open file *description*, not
            //    the fd. If userspace closes the fd and reuses the number for
            //    something else, Linux keeps reporting the original
            //    description until EPOLL_CTL_DEL; re-resolving by number
            //    watched the wrong file.
            //  * Lifetime — polling the stored Arc means this future holds NO
            //    `&LinuxProcess` borrow across its `.await` points. The borrow
            //    reached the process through the thread, and a stale
            //    net/timer waker re-polling a parked epoll after the owning
            //    thread had torn down dereferenced freed process memory
            //    (a use-after-free #GP with the free-poison pattern in the
            //    faulting register). The Arc keeps exactly what we touch
            //    alive for as long as we touch it.
            let changes_seen = self.change_seq();
            if !quick {
                self.last_full_look.store(
                    kernel_hal::timer::timer_now().as_nanos() as u64,
                    core::sync::atomic::Ordering::Relaxed,
                );
            }
            // Asked of the FILE and not of the fd number: a socket on a low
            // descriptor (see `LinuxProcess::add_socket`) is still a socket,
            // and a wait that misses it never pumps the network stack. Asked
            // of every entry, the ones a quick look passes too: a quiet
            // socket only wakes once the stack is pumped.
            let (watch_net, watch_interactive, watch_input) = {
                let inner = self.inner.lock();
                let n = inner.interest_list.len();
                // Fallible: a multi-GB download that densified the heap used
                // to panic on the next `collect` / `grow_one` inside this wait.
                if interest_list.try_reserve_exact(n).is_err() {
                    stats::returned_error();
                    return Err(LxError::ENOMEM);
                }
                let (mut net, mut interactive, mut input) = (false, false, false);
                let mut armed = inner.armed.iter().peekable();
                let mut stored_edges = inner.edge.iter().peekable();
                for (fd, (event, file)) in &inner.interest_list {
                    if file.is_socket() {
                        net = true;
                    } else {
                        interactive = true;
                        // A terminal or an input node: what the xHCI poll
                        // of the wait's tick is for (`net::polls_input`).
                        // An eventfd or a pipe is neither.
                        input = input || file.is_char_device() || file.is_input_device();
                    }
                    while armed.peek().is_some_and(|(k, _)| *k < fd) {
                        armed.next();
                    }
                    let entry = armed.peek().filter(|(k, _)| *k == fd).map(|(_, a)| *a);
                    let level = event.events & EPOLLET == 0;
                    if quick && level && (event.events == 0 || entry.is_some_and(|a| a.quiet())) {
                        continue;
                    }
                    // Both maps are in fd order: walk them with a cursor.
                    let edge = if level {
                        None
                    } else {
                        while stored_edges.peek().is_some_and(|(k, _)| *k < fd) {
                            stored_edges.next();
                        }
                        stored_edges
                            .peek()
                            .filter(|(k, _)| *k == fd)
                            .map(|(_, e)| **e)
                    };
                    let kept = Kept {
                        arm: level && event.events != 0 && entry.is_none_or(|a| a.fired()),
                        ready: entry.map(|a| a.ready),
                        edge,
                    };
                    interest_list.push((*fd, *event, file.clone(), kept));
                }
                (net, interactive, input)
            };
            // (`watch_hid`, below, is asked only once the scan found nothing
            // and the wait is about to sleep: a call that returns at once has
            // no wait to choose a wake source for.)
            // An evdev node carries no EventBus, so `subscribe_readiness`
            // answers `None` for it and this wait would learn about a key or a
            // mouse frame only on the next re-scan — the one device class
            // whose interrupt did not wake the task waiting for it. Register
            // on the input waker list instead. `is_input_device` walks a
            // nested epoll, which is what a compositor actually watches:
            // `libinput_get_fd` hands out libinput's own epoll fd.
            // Read BEFORE the scan below: a frame that lands between the scan
            // and the registration inside `IoMultiplexWait` drains a list this
            // task is not in yet, and would cost it the fallback tick. The
            // wait compares this after registering and re-scans if it moved.
            let hid_seq = crate::fs::devfs::input::wait::input_seq();
            crate::net::io_wait_tick(watch_net, watch_input);
            // Sync readiness scan. Do NOT call `async_poll` here: each scan used
            // to Box::pin+poll+drop a future per watched fd (libinput epoll in
            // labwc touches dozens). The futures never stayed parked across
            // the await below anyway (Dropped before IoMultiplexWait), but
            // constructing them blew the guard-page-less coroutine stack → #DF
            // in `__from_user` at session start. Wakeups come from the 4 ms
            // IoMultiplexWait tick (and HID/NET IRQ registration there).
            //
            // The answer's own list, asked for once something is ready: most
            // looks find nothing.
            let mut events = Vec::new();
            if delivered
                .try_reserve(maxevents.min(interest_list.len()))
                .is_err()
                || scanned_edges.try_reserve(interest_list.len()).is_err()
            {
                stats::returned_error();
                return Err(LxError::ENOMEM);
            }
            let now = kernel_hal::timer::timer_now();
            // From the entry after the one the last answer was cut off at,
            // coming round to the start. Linux moves each level-triggered
            // entry it reports to the tail of its ready list, so entries that
            // stay ready take turns when more are ready than `maxevents`.
            // Always from the lowest fd, the first `maxevents` of them were
            // the answer every time and the rest were never reported (LTP
            // `epoll_wait14`: of 13 ready pipes and `maxevents` 3, fd 0 was
            // reported 18 times out of 52 and fds 3-12 never).
            let after = self
                .rotate_after
                .load(core::sync::atomic::Ordering::Relaxed);
            let first = interest_list.partition_point(|(fd, ..)| i32::from(*fd) <= after);
            let (tail, head) = interest_list.split_at(first);
            for (fd, event, file, kept) in head.iter().chain(tail.iter()) {
                let interest = PollEvents::from_bits_truncate(event.events as u16);
                // The publication counter of an edge-triggered entry, for
                // the files that keep one. Read BEFORE the level: a
                // publication after this line moves it past what is stored,
                // and the next scan (or the edge subscription below) sees it.
                let edge_triggered = event.events & EPOLLET != 0;
                let seq = if edge_triggered {
                    file.readiness_seq(interest)
                } else {
                    None
                };
                let status = match file.poll(interest) {
                    Ok(status) => status,
                    Err(err) => {
                        stats::returned_error();
                        return Err(err);
                    }
                };
                let mut ready = ready_events(event.events, &status);
                if event.events & PollEvents::RDHUP.bits() as u32 != 0 && file.read_hangup() {
                    ready |= PollEvents::RDHUP.bits() as u32;
                }
                // Urgent data, a pty packet's status, a changed cgroup file
                // or mount table (`mounts_poll`): asked for by name only.
                if event.events & PollEvents::PRI.bits() as u32 != 0 && file.urgent() {
                    ready |= PollEvents::PRI.bits() as u32;
                }
                if !edge_triggered {
                    // Armed only when the poll found nothing, since only a
                    // quiet entry is ever passed, and AFTER the poll: the bus
                    // latches its flags and fires a subscription taken on one
                    // already up at once (see `FileLike::subscribe_readiness`),
                    // so a change between the poll and this line leaves the
                    // entry fired, not quiet. A ready entry is polled on every
                    // look anyway, and arming it would cost a subscription per
                    // call to an fd that is always ready.
                    let armed = if kept.arm && ready == 0 {
                        fast::Armed::arm(&**file, interest)
                    } else {
                        None
                    };
                    let changed = match kept.ready {
                        Some(was) => armed.is_some() || was != (ready != 0),
                        None => armed.is_some(),
                    };
                    if changed {
                        if scanned_levels.try_reserve(1).is_err() {
                            stats::returned_error();
                            return Err(LxError::ENOMEM);
                        }
                        scanned_levels.push((*fd, file.clone(), armed, ready != 0));
                    }
                }
                if edge_triggered {
                    // A file that keeps no counter is measured against
                    // `UNCOUNTED_SEQ`, leaving `edge_step` the level alone to
                    // go on. See it for why that beats reporting the entry by
                    // level.
                    let (report, state) = edge_step_rearm(
                        kept.edge,
                        seq.unwrap_or(UNCOUNTED_SEQ),
                        ready,
                        now,
                        file.edge_rearm(),
                    );
                    scanned_edges.push((*fd, file.clone(), state, seq.is_some()));
                    if !report {
                        if ready != 0 {
                            stats::edge_suppressed();
                        }
                        ready = 0;
                    }
                }
                if ready != 0 {
                    if events.is_empty()
                        && events
                            .try_reserve_exact(maxevents.min(interest_list.len()))
                            .is_err()
                    {
                        stats::returned_error();
                        return Err(LxError::ENOMEM);
                    }
                    events.push(EpollEvent {
                        events: ready,
                        data: event.data,
                    });
                    // Which of these is an `EPOLLONESHOT` entry is decided in
                    // `disarm_oneshot`, under the lock: this snapshot was
                    // taken without it, and a mask read from it can already
                    // be stale.
                    delivered.push((*fd, file.clone()));
                    if events.len() >= maxevents {
                        self.rotate_after
                            .store(i32::from(*fd), core::sync::atomic::Ordering::Relaxed);
                        break;
                    }
                }
            }

            self.store_edges(scanned_edges);
            self.store_armed(scanned_levels);
            if !events.is_empty() {
                self.disarm_oneshot(delivered);
                stats::returned(timeout_msecs, events.len());
                return Ok(events);
            }

            if timeout_msecs >= 0 {
                let deadline = begin_time + core::time::Duration::from_millis(timeout_msecs as u64);
                if kernel_hal::timer::timer_now() >= deadline {
                    stats::returned(timeout_msecs, 0);
                    return Ok(Vec::new());
                }
            }
            // A quick look that found nothing is not enough to sleep on: look
            // at every entry first, as every look did before there was a
            // quick one.
            if quick {
                quick = false;
                continue;
            }

            // A blocking wait may be interrupted by a deliverable signal, but a
            // signal must not hide events that are already ready, nor turn a
            // non-blocking/expired wait into `EINTR`.
            //
            // The waker is left with the thread before the look
            // (`SignalWake::check`), so a signal queued after it wakes this
            // wait when it arrives and not on the next tick.
            let waker =
                core::future::poll_fn(|cx| core::task::Poll::Ready(cx.waker().clone())).await;
            let (interrupted, parked) = signal.check(&waker);
            if let Err(err) = interrupted {
                stats::returned_error();
                return Err(err);
            }

            // Park a readiness waker on every watched fd that can carry one, so
            // a pipe write / unix-socket send / timerfd expiry wakes this task
            // the moment it happens instead of on the next re-scan tick. The
            // subscriptions are flat, synchronous registrations (see
            // `FileLike::subscribe_readiness` — NOT nested async_poll futures,
            // which overflowed the coroutine stack at desktop start). They are
            // taken AFTER the scan above found nothing: an event racing in
            // between is caught by the EventBus's latched flags, which fire the
            // waker at subscribe time.
            //
            // When every fd subscribed, the fallback re-scan stretches from
            // 4 ms to the covered tick — that alone removes ~96 % of the idle
            // wakeups of a parked desktop process. Any fd without an event
            // source (evdev nodes, signalfd, nested epolls) keeps the short
            // tick for its whole set, preserving the old behavior exactly.
            //
            // An edge-triggered entry parks on its file's next publication
            // instead: a level subscription fires at once on a flag that is
            // already up, and the level of a quiet entry is up by definition.
            if subs.try_reserve_exact(interest_list.len() + 1).is_err() {
                stats::returned_error();
                return Err(LxError::ENOMEM);
            }
            let mut covered = !interest_list.is_empty();
            // An `epoll_ctl` from another thread changes what this wait
            // should be watching: re-snapshot when it happens.
            subs.push(self.subscribe_change(&waker, changes_seen));
            // `scanned_edges` was filled in `interest_list`'s (fd) order:
            // walk it with a cursor instead of searching it per entry.
            let mut scanned_cursor = scanned_edges.iter().peekable();
            for (fd, event, file, _) in interest_list.iter() {
                let interest = PollEvents::from_bits_truncate(event.events as u16);
                while scanned_cursor.peek().is_some_and(|(f, _, _, _)| f < fd) {
                    scanned_cursor.next();
                }
                let edge = scanned_cursor
                    .peek()
                    .filter(|(f, _, _, _)| f == fd)
                    .map(|(_, _, state, counted)| (*state, *counted));
                let sub = match edge {
                    // Counted: park on the file's next publication, which is
                    // the edge itself.
                    Some((state, true)) => file.subscribe_edge(interest, &waker, state.seq),
                    // Uncounted, and the scan is suppressing a level it has
                    // already reported. A level subscription fires the
                    // instant it is taken -- the flag is up, that is why it
                    // is suppressed -- so taking one here would spin this
                    // loop inside the kernel instead of in userspace. There
                    // is nothing useful to park on: leave the set on its
                    // short backstop tick, which is what it was already on
                    // before this entry had an edge state at all.
                    Some((state, false)) if state.quiet != 0 => None,
                    _ => file.subscribe_readiness(interest, &waker),
                };
                match sub {
                    Some(sub) => subs.push(sub),
                    None => covered = false,
                }
            }
            let watch_hid = interest_list.iter().any(|(_, _, f, _)| f.is_input_device());
            let tick_ms = if covered {
                crate::net::wait::covered_tick_ms(parked)
            } else {
                crate::net::wait::IO_WAIT_TICK_MS
            };
            if let Err(e) = crate::net::wait::IoMultiplexWait::with_tick_hid(
                timeout_msecs,
                watch_net,
                watch_interactive,
                watch_hid,
                hid_seq,
                tick_ms,
            )
            .await
            {
                stats::returned_error();
                return Err(e);
            }
            subs.clear();
        }
    }
}

#[cfg(test)]
mod stats_tests {
    //! The classification [`stats`] applies, which is the whole of what the
    //! counters mean. The tallies themselves are process-global statics, so
    //! these assert on deltas rather than absolute values -- the test binary
    //! may run them in any order, and alongside the `Epoll::wait` tests.

    use super::stats;

    fn snap() -> (u64, u64, u64, u64, u64, u64) {
        stats::snapshot()
    }

    /// `timeout == 0`, `> 0` and `< 0` are three different questions, and
    /// which one a caller asked is the thing `/proc/perf` cannot recover
    /// afterwards. Every negative value means "for ever", not just `-1`.
    #[test]
    fn an_entry_is_counted_against_its_timeout_class() {
        let before = snap();
        stats::entered(0);
        stats::entered(5);
        stats::entered(-1);
        stats::entered(-2);
        let after = snap();
        assert_eq!(after.0 - before.0, 1, "nonblock");
        assert_eq!(after.1 - before.1, 1, "timed");
        assert_eq!(after.2 - before.2, 2, "forever");
    }

    /// An empty return is counted under the class that asked for it, and a
    /// non-empty one adds to the delivered total instead -- the ratio of
    /// those two is what says whether a caller is being handed readiness it
    /// never consumes.
    #[test]
    fn a_return_is_counted_as_empty_or_as_events_delivered() {
        let before = snap();
        stats::returned(0, 0);
        stats::returned(5, 0);
        stats::returned(0, 3);
        stats::returned(-1, 2);
        let after = snap();
        assert_eq!(after.3 - before.3, 1, "empty nonblock");
        assert_eq!(after.4 - before.4, 1, "empty timed");
        assert_eq!(after.5 - before.5, 5, "events delivered");
    }

    /// A `timeout < 0` wait cannot return empty through this path -- it only
    /// leaves `Epoll::wait` with events or with an error -- so nothing is
    /// counted for one, rather than being charged to the timed bucket.
    #[test]
    fn an_empty_forever_wait_lands_in_neither_empty_bucket() {
        let before = snap();
        stats::returned(-1, 0);
        let after = snap();
        assert_eq!(after.3, before.3);
        assert_eq!(after.4, before.4);
        assert_eq!(after.5, before.5);
    }
}

#[cfg(all(test, target_arch = "x86_64"))]
mod abi_tests {
    use super::*;
    use core::mem::size_of;

    #[test]
    fn epoll_event_matches_linux_uapi() {
        assert_eq!(size_of::<EpollEvent>(), 12);
    }
}

#[cfg(test)]
mod tests {
    //! Host tests for `EPOLL_CTL_*` and the readiness walk.
    //!
    //! `Epoll::wait` needs a process and the timer, but everything a
    //! regression would break first does not: the interest list bookkeeping,
    //! and `any_ready`, which is what makes a **nested** epoll surface its
    //! inner readiness. wlroots/labwc depends on that exact behaviour — it
    //! puts `libinput_get_fd()` (an epoll fd) inside its own event loop, so
    //! losing it means input events are silently never dispatched.
    //!
    //! The watched files are real `EventFd`s: they are `FileLike`, they need
    //! no process context, and a `write` makes one readable.

    use super::*;
    use crate::fs::eventfd::EventFd;

    fn epoll() -> Arc<Epoll> {
        Epoll::new(OpenFlags::empty())
    }

    /// `read`/`write` on an epoll fd must be `-EINVAL`, not `-ENOSYS`:
    /// Linux has no fops for them, and glibc probes treat the two differently.
    #[test]
    fn read_write_on_epoll_are_einval_not_enosys() {
        use async_std::task::block_on;
        let ep = epoll();
        let mut buf = [0u8; 8];
        assert_eq!(block_on(ep.read(&mut buf)), Err(LxError::EINVAL));
        assert_eq!(ep.write(&[0u8; 8]), Err(LxError::EINVAL));
        assert_eq!(block_on(ep.read_at(0, &mut buf)), Err(LxError::EINVAL));
        assert_eq!(ep.write_at(0, &[0u8; 8]), Err(LxError::EINVAL));
    }

    /// `fcntl(F_SETFL, O_NONBLOCK)` on an epoll fd used to return success
    /// while leaving the bit clear — the same silent no-op eventfd had
    /// before `take_settable`.
    #[test]
    fn set_flags_turns_a_blocking_epoll_non_blocking() {
        let ep = epoll();
        assert!(!ep.flags().non_block());
        ep.set_flags(OpenFlags::NON_BLOCK).unwrap();
        assert!(ep.flags().non_block());
        ep.set_flags(OpenFlags::empty()).unwrap();
        assert!(!ep.flags().non_block());
        // F_SETFL goes through `after_setfl`, which keeps CLOEXEC; the ioctl
        // path mutates a copy of the current flags the same way.
        let with_cloexec = Epoll::new(OpenFlags::CLOEXEC);
        let mut f = with_cloexec.flags();
        f.set(OpenFlags::NON_BLOCK, true);
        with_cloexec.set_flags(f).unwrap();
        assert!(with_cloexec.flags().non_block() && with_cloexec.flags().close_on_exec());
    }

    /// An eventfd, readable iff `ready`.
    fn evfd(ready: bool) -> Arc<dyn FileLike> {
        let fd = EventFd::new(0, OpenFlags::empty());
        if ready {
            fd.write(&1u64.to_ne_bytes()).unwrap();
        }
        fd
    }

    const ADD: i32 = 1;
    const DEL: i32 = 2;
    const MOD: i32 = 3;

    fn ev(mask: PollEvents, data: u64) -> EpollEvent {
        EpollEvent {
            events: mask.bits() as u32,
            data,
        }
    }

    fn readable(e: &Epoll) -> bool {
        e.poll(PollEvents::IN).unwrap().read
    }

    #[test]
    fn ctl_add_del_mod_report_the_linux_errors() {
        let ep = epoll();
        let fd = FileDesc::from(5);
        let f = evfd(false);
        // MOD and DEL before the fd is in the interest list.
        assert_eq!(
            ep.ctl(MOD, fd, ev(PollEvents::IN, 0), Some(f.clone())),
            Err(LxError::ENOENT)
        );
        assert_eq!(
            ep.ctl(DEL, fd, ev(PollEvents::IN, 0), None),
            Err(LxError::ENOENT)
        );
        // ADD needs the resolved handle.
        assert_eq!(
            ep.ctl(ADD, fd, ev(PollEvents::IN, 0), None),
            Err(LxError::EBADF)
        );
        assert_eq!(
            ep.ctl(ADD, fd, ev(PollEvents::IN, 0), Some(f.clone())),
            Ok(0)
        );
        // A second ADD of the same fd is EEXIST, not a silent replace.
        assert_eq!(
            ep.ctl(ADD, fd, ev(PollEvents::IN, 0), Some(f.clone())),
            Err(LxError::EEXIST)
        );
        // An unknown op is EINVAL.
        assert_eq!(
            ep.ctl(9, fd, ev(PollEvents::IN, 0), Some(f)),
            Err(LxError::EINVAL)
        );
        // DEL removes it, and is ENOENT the second time.
        assert_eq!(ep.ctl(DEL, fd, ev(PollEvents::IN, 0), None), Ok(0));
        assert_eq!(
            ep.ctl(DEL, fd, ev(PollEvents::IN, 0), None),
            Err(LxError::ENOENT)
        );
    }

    #[test]
    fn readiness_follows_the_requested_mask() {
        let ep = epoll();
        let fd = FileDesc::from(3);
        let quiet = evfd(false);
        ep.ctl(ADD, fd, ev(PollEvents::IN, 7), Some(quiet.clone()))
            .unwrap();
        assert!(!readable(&ep));
        // An eventfd is always writable, so watching it for OUT is ready now.
        ep.ctl(MOD, fd, ev(PollEvents::OUT, 7), Some(quiet.clone()))
            .unwrap();
        assert!(readable(&ep));
        // Back to IN, and make the eventfd actually readable.
        ep.ctl(MOD, fd, ev(PollEvents::IN, 7), Some(quiet.clone()))
            .unwrap();
        assert!(!readable(&ep));
        quiet.write(&1u64.to_ne_bytes()).unwrap();
        assert!(readable(&ep));
        // Removing the only watched fd makes it quiet again.
        ep.ctl(DEL, fd, ev(PollEvents::IN, 7), None).unwrap();
        assert!(!readable(&ep));
    }

    #[test]
    fn an_empty_interest_list_is_never_ready() {
        assert!(!readable(&epoll()));
    }

    #[test]
    fn a_nested_epoll_surfaces_its_inner_readiness() {
        // The wlroots shape: inner watches a device fd, outer watches inner.
        let inner = epoll();
        let outer = epoll();
        let dev = evfd(false);
        inner
            .ctl(
                ADD,
                FileDesc::from(4),
                ev(PollEvents::IN, 1),
                Some(dev.clone()),
            )
            .unwrap();
        outer
            .ctl(
                ADD,
                FileDesc::from(5),
                ev(PollEvents::IN, 2),
                Some(inner.clone()),
            )
            .unwrap();
        assert!(!readable(&outer));
        // An event on the device must reach the outer epoll.
        dev.write(&1u64.to_ne_bytes()).unwrap();
        assert!(readable(&inner));
        assert!(readable(&outer));
    }

    /// A file with no poll operation, the way a regular file on ext4 is.
    struct Unpollable {
        base: KObjectBase,
    }

    impl_kobject!(Unpollable);

    #[async_trait]
    impl FileLike for Unpollable {
        fn flags(&self) -> OpenFlags {
            OpenFlags::empty()
        }
        fn set_flags(&self, _f: OpenFlags) -> LxResult {
            Ok(())
        }
        async fn read(&self, _buf: &mut [u8]) -> LxResult<usize> {
            Err(LxError::ENOSYS)
        }
        fn write(&self, _buf: &[u8]) -> LxResult<usize> {
            Err(LxError::ENOSYS)
        }
        async fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> LxResult<usize> {
            Err(LxError::ENOSYS)
        }
        fn can_epoll(&self) -> bool {
            false
        }
        fn poll(&self, _events: PollEvents) -> LxResult<PollStatus> {
            Ok(PollStatus {
                read: true,
                write: true,
                error: false,
                hangup: false,
            })
        }
        async fn async_poll(&self, events: PollEvents) -> LxResult<PollStatus> {
            self.poll(events)
        }
    }

    /// `do_epoll_ctl`: a target with no poll operation is `EPERM` for
    /// every op, judged before the op, the mask and the interest list; and
    /// it is never added, so `poll(2)` on the epoll stays quiet.
    #[test]
    fn a_file_that_cannot_be_polled_is_eperm_for_every_op() {
        let ep = epoll();
        let plain: Arc<dyn FileLike> = Arc::new(Unpollable {
            base: KObjectBase::new(),
        });
        for op in [ADD, MOD, DEL, 9] {
            assert_eq!(
                ep.ctl(
                    op,
                    FileDesc::from(7),
                    ev(PollEvents::IN, 0),
                    Some(plain.clone())
                ),
                Err(LxError::EPERM),
                "op {op}"
            );
        }
        // EPERM comes before the mask is looked at.
        assert_eq!(
            ep.ctl(
                MOD,
                FileDesc::from(7),
                EpollEvent {
                    events: EPOLLEXCLUSIVE,
                    data: 0
                },
                Some(plain)
            ),
            Err(LxError::EPERM)
        );
        assert!(!readable(&ep), "a refused file was watched anyway");
        assert_eq!(epoll_target_verdict(true, false), Ok(()));
        assert_eq!(epoll_target_verdict(false, true), Err(LxError::EPERM));
    }

    #[test]
    fn an_epoll_cannot_watch_itself_or_close_a_cycle() {
        let a = epoll();
        // The direct case is `f.file == tf.file`, EINVAL; a cycle through
        // another epoll is `ep_loop_check`, ELOOP.
        assert_eq!(
            a.ctl(
                ADD,
                FileDesc::from(1),
                ev(PollEvents::IN, 0),
                Some(a.clone())
            ),
            Err(LxError::EINVAL)
        );
        assert_eq!(
            a.ctl(
                DEL,
                FileDesc::from(1),
                ev(PollEvents::IN, 0),
                Some(a.clone())
            ),
            Err(LxError::EINVAL),
            "for DEL too: the target is judged before the op"
        );
        let b = epoll();
        // a watches b is fine...
        a.ctl(
            ADD,
            FileDesc::from(2),
            ev(PollEvents::IN, 0),
            Some(b.clone()),
        )
        .unwrap();
        // ...but b watching a would close the loop, and `any_ready` would
        // then walk it forever.
        assert_eq!(
            b.ctl(
                ADD,
                FileDesc::from(3),
                ev(PollEvents::IN, 0),
                Some(a.clone())
            ),
            Err(LxError::ELOOP)
        );
    }

    #[test]
    fn nesting_deeper_than_ep_max_nests_is_refused() {
        // A chain a0 -> a1 -> ... -> a4, five levels deep.
        let chain: Vec<Arc<Epoll>> = (0..=EPOLL_MAX_NEST_DEPTH).map(|_| epoll()).collect();
        for i in 0..EPOLL_MAX_NEST_DEPTH {
            chain[i]
                .ctl(
                    ADD,
                    FileDesc::from(i as i32),
                    ev(PollEvents::IN, 0),
                    Some(chain[i + 1].clone()),
                )
                .unwrap();
        }
        // Hanging that whole chain off one more epoll exceeds the limit, and
        // is refused conservatively rather than walked.
        let root = epoll();
        assert_eq!(
            root.ctl(
                ADD,
                FileDesc::from(99),
                ev(PollEvents::IN, 0),
                Some(chain[0].clone())
            ),
            Err(LxError::ELOOP)
        );
        // The chain itself still works: readiness at the bottom reaches the top.
        let dev = evfd(true);
        chain[EPOLL_MAX_NEST_DEPTH]
            .ctl(ADD, FileDesc::from(50), ev(PollEvents::IN, 0), Some(dev))
            .unwrap();
        assert!(readable(&chain[0]));
    }

    /// `dup(epfd)` gives a second descriptor for the SAME `struct eventpoll`
    /// (`fs/eventpoll.c` never copies one), so `epoll_ctl` through either fd
    /// is visible through the other. The fd table hands out this very `Arc`
    /// for a dup, which is what makes that true here.
    #[test]
    fn a_dup_of_an_epoll_fd_watches_the_same_interest_list() {
        let ep = epoll();
        let dev = evfd(true);
        ep.ctl(ADD, FileDesc::from(6), ev(PollEvents::IN, 0), Some(dev))
            .unwrap();
        let copy: Arc<dyn FileLike> = ep.clone();
        assert!(copy.poll(PollEvents::IN).unwrap().read);
        ep.ctl(DEL, FileDesc::from(6), ev(PollEvents::IN, 0), None)
            .unwrap();
        assert!(!readable(&ep));
        assert!(
            !copy.poll(PollEvents::IN).unwrap().read,
            "a watch dropped through one fd is dropped for both"
        );
    }
}

#[cfg(test)]
mod flag_tests {
    //! The four `epoll_ctl(2)` bits that live above the sixteen a
    //! [`PollEvents`] holds, and what `EPOLLONESHOT` owes the caller once its
    //! event has been handed out.
    //!
    //! `Epoll::wait` needs a process and the timer, so the decisions it makes
    //! are tested where they live: [`epoll_ctl_events`] for what a request
    //! stores, [`ready_events`] for what an entry reports, and
    //! `disarm_oneshot` for what a delivery uses up.

    use super::*;
    use crate::fs::eventfd::EventFd;

    const ADD: i32 = EPOLL_CTL_ADD;
    const DEL: i32 = EPOLL_CTL_DEL;
    const MOD: i32 = EPOLL_CTL_MOD;

    const IN: u32 = PollEvents::IN.bits() as u32;
    const OUT: u32 = PollEvents::OUT.bits() as u32;
    const ERR: u32 = PollEvents::ERR.bits() as u32;
    const HUP: u32 = PollEvents::HUP.bits() as u32;

    fn epoll() -> Arc<Epoll> {
        Epoll::new(OpenFlags::empty())
    }

    /// An eventfd, readable iff `ready`. Always writable.
    fn evfd(ready: bool) -> Arc<dyn FileLike> {
        let fd = EventFd::new(0, OpenFlags::empty());
        if ready {
            fd.write(&1u64.to_ne_bytes()).unwrap();
        }
        fd
    }

    fn ev(events: u32) -> EpollEvent {
        EpollEvent { events, data: 0 }
    }

    /// The mask `ep` currently holds for `fd`, or `None` if it holds none.
    fn stored(ep: &Epoll, fd: FileDesc) -> Option<u32> {
        ep.inner
            .lock()
            .interest_list
            .get(&fd)
            .map(|(event, _)| event.events)
    }

    fn status(read: bool, write: bool, error: bool, hangup: bool) -> PollStatus {
        PollStatus {
            read,
            write,
            error,
            hangup,
        }
    }

    /// A `FileLike` whose readiness is whatever the test says it is. An
    /// `EventFd` can be made readable, but nothing in the host tests can be
    /// made to report `POLLERR`/`POLLHUP` -- which is exactly what an entry's
    /// stored mask now decides.
    struct Fixed {
        base: KObjectBase,
        status: PollStatus,
    }

    impl_kobject!(Fixed);

    impl Fixed {
        fn new(status: PollStatus) -> Arc<Self> {
            Arc::new(Fixed {
                base: KObjectBase::new(),
                status,
            })
        }
    }

    #[async_trait]
    impl FileLike for Fixed {
        fn flags(&self) -> OpenFlags {
            OpenFlags::empty()
        }
        fn set_flags(&self, _f: OpenFlags) -> LxResult {
            Ok(())
        }
        async fn read(&self, _buf: &mut [u8]) -> LxResult<usize> {
            Err(LxError::ENOSYS)
        }
        fn write(&self, _buf: &[u8]) -> LxResult<usize> {
            Err(LxError::ENOSYS)
        }
        async fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> LxResult<usize> {
            Err(LxError::ENOSYS)
        }
        fn poll(&self, _events: PollEvents) -> LxResult<PollStatus> {
            Ok(status(
                self.status.read,
                self.status.write,
                self.status.error,
                self.status.hangup,
            ))
        }
        async fn async_poll(&self, events: PollEvents) -> LxResult<PollStatus> {
            self.poll(events)
        }
    }

    /// A file that answers `is_input_device`, which is the one thing an evdev
    /// node does that nothing else in the host tests does.
    struct Evdev {
        base: KObjectBase,
    }

    impl_kobject!(Evdev);

    #[async_trait]
    impl FileLike for Evdev {
        fn flags(&self) -> OpenFlags {
            OpenFlags::empty()
        }
        fn set_flags(&self, _f: OpenFlags) -> LxResult {
            Ok(())
        }
        async fn read(&self, _buf: &mut [u8]) -> LxResult<usize> {
            Err(LxError::ENOSYS)
        }
        fn write(&self, _buf: &[u8]) -> LxResult<usize> {
            Err(LxError::ENOSYS)
        }
        async fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> LxResult<usize> {
            Err(LxError::ENOSYS)
        }
        fn poll(&self, _events: PollEvents) -> LxResult<PollStatus> {
            Ok(status(false, false, false, false))
        }
        async fn async_poll(&self, events: PollEvents) -> LxResult<PollStatus> {
            self.poll(events)
        }
        fn is_input_device(&self) -> bool {
            true
        }
    }

    fn evdev() -> Arc<dyn FileLike> {
        Arc::new(Evdev {
            base: KObjectBase::new(),
        })
    }

    /// An epoll of ordinary fds is not an input device, so a wait on it must
    /// not register on the input waker list -- a 1 kHz mouse would wake it
    /// for events it is not watching.
    #[test]
    fn an_epoll_without_an_input_device_is_not_one() {
        let ep = epoll();
        ep.ctl(ADD, FileDesc::from(3), ev(IN), Some(evfd(false)))
            .unwrap();
        assert!(!ep.is_input_device());
    }

    /// `libinput_get_fd` hands out libinput's own epoll fd, so a compositor's
    /// event loop never sees the evdev node: it is one level down. The walk
    /// through the nested epoll is what makes that wait register on the input
    /// waker list at all -- without it the mouse is found by the re-scan tick
    /// and nothing else, which is what libinput reports as "event processing
    /// lagging behind".
    #[test]
    fn an_epoll_watching_an_evdev_node_is_an_input_device_through_the_nesting() {
        let inner = epoll();
        inner
            .ctl(ADD, FileDesc::from(7), ev(IN), Some(evdev()))
            .unwrap();
        assert!(inner.is_input_device(), "the fd is directly in this one");

        let outer = epoll();
        outer
            .ctl(ADD, FileDesc::from(3), ev(IN), Some(evfd(false)))
            .unwrap();
        outer
            .ctl(ADD, FileDesc::from(4), ev(IN), Some(inner))
            .unwrap();
        assert!(outer.is_input_device(), "and one level down from this one");
    }

    /// `epoll_ctl` refuses to build a chain deeper than `EPOLL_MAX_NEST_DEPTH`
    /// (ELOOP), so the depth bound in the walk is belt-and-braces: what has to
    /// work is every nesting a process can actually create. Build the deepest
    /// legal one and look through all of it.
    #[test]
    fn the_walk_reaches_through_the_deepest_nesting_epoll_ctl_allows() {
        let deep = epoll();
        deep.ctl(ADD, FileDesc::from(9), ev(IN), Some(evdev()))
            .unwrap();
        let mut cur: Arc<dyn FileLike> = deep;
        let mut levels = 0;
        loop {
            let up = epoll();
            if up
                .ctl(ADD, FileDesc::from(3), ev(IN), Some(cur.clone()))
                .is_err()
            {
                break; // ELOOP: this is as deep as a process can go
            }
            cur = up;
            levels += 1;
        }
        assert!(levels > 0, "at least one level of nesting must be legal");
        let top = cur.downcast_arc::<Epoll>().ok().unwrap();
        assert!(top.is_input_device());
    }

    /// Their `uapi` values, and the reason they went missing: `events` is a
    /// `u32` and every reader narrowed it to a `u16` first.
    #[test]
    fn the_four_flags_above_sixteen_bits_have_their_linux_values() {
        assert_eq!(EPOLLEXCLUSIVE, 0x1000_0000);
        assert_eq!(EPOLLWAKEUP, 0x2000_0000);
        assert_eq!(EPOLLONESHOT, 0x4000_0000);
        assert_eq!(EPOLLET, 0x8000_0000);
        for flag in [EPOLLEXCLUSIVE, EPOLLWAKEUP, EPOLLONESHOT, EPOLLET] {
            assert_eq!(flag as u16, 0, "a u16 cannot carry {flag:#x}");
        }
    }

    /// A stored mask always reports `EPOLLERR`/`EPOLLHUP`, so the one mask
    /// that reports nothing is the empty one -- which is what makes zeroing a
    /// used-up `EPOLLONESHOT` entry mean "disabled" and nothing else.
    #[test]
    fn epoll_ctl_forces_err_and_hup_into_every_stored_mask() {
        assert_eq!(epoll_ctl_events(ADD, IN, false), Ok(IN | ERR | HUP));
        assert_eq!(epoll_ctl_events(ADD, 0, false), Ok(ERR | HUP));
        assert_eq!(epoll_ctl_events(MOD, OUT, false), Ok(OUT | ERR | HUP));
    }

    /// The bits a `PollEvents` cannot hold reach the interest list intact.
    #[test]
    fn oneshot_and_edge_trigger_survive_the_trip_through_epoll_ctl() {
        let ep = epoll();
        let fd = FileDesc::from(3);
        ep.ctl(ADD, fd, ev(IN | EPOLLONESHOT | EPOLLET), Some(evfd(false)))
            .unwrap();
        let mask = stored(&ep, fd).unwrap();
        assert_eq!(mask & EPOLLONESHOT, EPOLLONESHOT);
        assert_eq!(mask & EPOLLET, EPOLLET);
        assert_eq!(mask, IN | EPOLLONESHOT | EPOLLET | ERR | HUP);
        // A MOD is held to the same mask as an ADD: it replaces the entry
        // outright, so anything it forgets is forgotten for good.
        ep.ctl(MOD, fd, ev(OUT | EPOLLET), Some(evfd(false)))
            .unwrap();
        assert_eq!(stored(&ep, fd), Some(OUT | EPOLLET | ERR | HUP));
    }

    /// `EPOLLEXCLUSIVE` changes *who* is woken, so Linux refuses every request
    /// whose wake-up set would be ambiguous instead of guessing.
    #[test]
    fn exclusive_is_refused_by_mod_by_a_nested_epoll_and_by_a_bit_it_cannot_share() {
        assert_eq!(
            epoll_ctl_events(MOD, IN | EPOLLEXCLUSIVE, false),
            Err(LxError::EINVAL)
        );
        assert_eq!(
            epoll_ctl_events(ADD, IN | EPOLLEXCLUSIVE, true),
            Err(LxError::EINVAL)
        );
        assert_eq!(
            epoll_ctl_events(ADD, IN | EPOLLEXCLUSIVE | EPOLLONESHOT, false),
            Err(LxError::EINVAL)
        );
    }

    /// ...and accepts the ones it can share a wake-up with.
    #[test]
    fn exclusive_is_accepted_with_the_bits_linux_allows_beside_it() {
        assert_eq!(
            epoll_ctl_events(
                ADD,
                IN | OUT | EPOLLEXCLUSIVE | EPOLLET | EPOLLWAKEUP,
                false
            ),
            Ok(IN | OUT | EPOLLEXCLUSIVE | EPOLLET | EPOLLWAKEUP | ERR | HUP)
        );
        // And the refusal reaches userspace through `ctl`, not just the helper.
        let ep = epoll();
        assert_eq!(
            ep.ctl(
                ADD,
                FileDesc::from(4),
                ev(IN | EPOLLEXCLUSIVE),
                Some(epoll())
            ),
            Err(LxError::EINVAL)
        );
    }

    /// An entry reports only what its mask asks for -- `EPOLLERR`/`EPOLLHUP`
    /// included, which is what lets an empty mask mean "report nothing".
    #[test]
    fn an_entry_reports_the_readiness_its_mask_asked_for() {
        let loud = status(true, true, true, true);
        assert_eq!(ready_events(IN | ERR | HUP, &loud), IN | ERR | HUP);
        assert_eq!(ready_events(OUT | ERR | HUP, &loud), OUT | ERR | HUP);
        assert_eq!(ready_events(0, &loud), 0);
        // The high flags are not readiness and are never reported back.
        assert_eq!(
            ready_events(IN | ERR | HUP | EPOLLONESHOT | EPOLLET, &loud),
            IN | ERR | HUP
        );
        // Nothing ready is nothing reported, however wide the mask.
        assert_eq!(
            ready_events(IN | OUT | ERR | HUP, &status(false, false, false, false)),
            0
        );
        // And each of the four stands on its own: a peer that hung up without
        // leaving anything to read is still a hangup, which is the whole
        // reason `poll(2)` has a bit for it.
        let mask = IN | OUT | ERR | HUP;
        assert_eq!(ready_events(mask, &status(false, false, false, true)), HUP);
        assert_eq!(ready_events(mask, &status(false, false, true, false)), ERR);
        assert_eq!(ready_events(mask, &status(false, true, false, false)), OUT);
        assert_eq!(ready_events(mask, &status(true, false, false, false)), IN);
    }

    /// `EPOLLRDNORM` and `EPOLLWRNORM` are `EPOLLIN` and `EPOLLOUT` under
    /// their streams names, and Linux reports each pair together. An entry
    /// armed with `EPOLLRDNORM` alone used to be one `epoll_wait` never
    /// returned.
    #[test]
    fn rdnorm_and_wrnorm_are_in_and_out_under_another_name() {
        const RDNORM: u32 = PollEvents::RDNORM.bits() as u32;
        const WRNORM: u32 = PollEvents::WRNORM.bits() as u32;
        let readable = status(true, false, false, false);
        let writable = status(false, true, false, false);
        assert_eq!(ready_events(RDNORM, &readable), RDNORM);
        assert_eq!(ready_events(IN | RDNORM, &readable), IN | RDNORM);
        assert_eq!(ready_events(RDNORM, &writable), 0);
        assert_eq!(ready_events(WRNORM, &writable), WRNORM);
        assert_eq!(ready_events(OUT | WRNORM, &writable), OUT | WRNORM);
        assert_eq!(ready_events(WRNORM, &readable), 0);
    }

    /// The point of the flag: one delivery, then the entry is off until the
    /// caller re-arms it. Losing the bit meant every waiter kept being handed
    /// the same fd, which is the race `EPOLLONESHOT` exists to prevent.
    #[test]
    fn a_oneshot_entry_stops_reporting_once_its_event_has_been_handed_out() {
        let ep = epoll();
        let fd = FileDesc::from(7);
        let file = evfd(true);
        ep.ctl(ADD, fd, ev(IN | EPOLLONESHOT), Some(file.clone()))
            .unwrap();
        assert!(ep.poll(PollEvents::IN).unwrap().read);

        ep.disarm_oneshot(&[(fd, file.clone())]);
        assert_eq!(stored(&ep, fd), Some(0), "disabled, not removed");
        assert!(
            !ep.poll(PollEvents::IN).unwrap().read,
            "the fd is still readable; the entry is the thing that is spent"
        );

        // A re-arm through EPOLL_CTL_MOD brings it back, which is the whole
        // handshake a thread pool relies on.
        ep.ctl(MOD, fd, ev(IN | EPOLLONESHOT), Some(file)).unwrap();
        assert!(ep.poll(PollEvents::IN).unwrap().read);
    }

    /// A spent entry is silent about everything, errors and hangups included.
    #[test]
    fn a_spent_oneshot_entry_reports_neither_error_nor_hangup() {
        let ep = epoll();
        let fd = FileDesc::from(8);
        let file: Arc<dyn FileLike> = Fixed::new(status(false, false, true, true));
        ep.ctl(ADD, fd, ev(IN | EPOLLONESHOT), Some(file.clone()))
            .unwrap();
        assert!(
            ep.poll(PollEvents::IN).unwrap().read,
            "an error is reported even though only EPOLLIN was asked for"
        );
        ep.disarm_oneshot(&[(fd, file)]);
        assert!(!ep.poll(PollEvents::IN).unwrap().read);
    }

    /// Everything else keeps firing for as long as it is ready.
    #[test]
    fn an_entry_that_did_not_ask_for_oneshot_is_never_disabled() {
        let ep = epoll();
        let fd = FileDesc::from(9);
        let file = evfd(true);
        ep.ctl(ADD, fd, ev(IN), Some(file.clone())).unwrap();
        ep.disarm_oneshot(&[(fd, file)]);
        assert_eq!(stored(&ep, fd), Some(IN | ERR | HUP));
        assert!(ep.poll(PollEvents::IN).unwrap().read);
    }

    /// The scan runs on a snapshot taken without the lock, so between the
    /// delivery and the disarm the fd number can have been dropped and reused
    /// for another file -- one that was never handed anything.
    #[test]
    fn disarming_leaves_alone_an_fd_that_now_holds_a_different_file() {
        let ep = epoll();
        let fd = FileDesc::from(10);
        let old = evfd(true);
        ep.ctl(ADD, fd, ev(IN | EPOLLONESHOT), Some(old.clone()))
            .unwrap();
        let new = evfd(true);
        ep.ctl(DEL, fd, ev(0), None).unwrap();
        ep.ctl(ADD, fd, ev(IN | EPOLLONESHOT), Some(new)).unwrap();

        ep.disarm_oneshot(&[(fd, old)]);
        assert_eq!(
            stored(&ep, fd),
            Some(IN | EPOLLONESHOT | ERR | HUP),
            "the replacement entry keeps its mask"
        );
        assert!(ep.poll(PollEvents::IN).unwrap().read);
    }
}

mod fast;

#[cfg(test)]
mod fast_tests;

#[cfg(test)]
mod by_file_tests;

/// Closing a watched descriptor is what removes it from the interest list,
/// as epoll(7) promises; nothing here did it.
#[cfg(test)]
mod close_forgets_tests {
    use super::*;
    use crate::fs::eventfd::EventFd;
    use crate::process::LinuxProcess;
    use rcore_fs_ramfs::RamFS;

    const ADD: i32 = 1;
    const DEL: i32 = 2;

    fn ev(data: u64) -> EpollEvent {
        EpollEvent {
            events: PollEvents::IN.bits() as u32,
            data,
        }
    }

    fn ready_eventfd() -> Arc<dyn FileLike> {
        let fd = EventFd::new(0, OpenFlags::empty());
        fd.write(&1u64.to_ne_bytes()).unwrap();
        fd
    }

    /// A process with an epoll at `epfd` watching a readable eventfd at `fd`.
    fn watching() -> (LinuxProcess, Arc<Epoll>, FileDesc, Arc<dyn FileLike>) {
        let proc = LinuxProcess::new(RamFS::new(), 0);
        let ep = Epoll::new(OpenFlags::empty());
        proc.add_file(ep.clone()).unwrap();
        let file = ready_eventfd();
        let fd = proc.add_file(file.clone()).unwrap();
        ep.ctl(ADD, fd, ev(7), Some(file.clone())).unwrap();
        assert!(ep.poll(PollEvents::IN).unwrap().read);
        (proc, ep, fd, file)
    }

    fn watches(ep: &Epoll, fd: FileDesc) -> bool {
        ep.inner.lock().interest_list.contains_key(&fd)
    }

    #[test]
    fn closing_the_watched_descriptor_removes_it_from_the_interest_list() {
        let (proc, ep, fd, file) = watching();
        // The table and the interest list hold it, besides this test.
        assert_eq!(Arc::strong_count(&file), 3);
        proc.close_file(fd).unwrap();
        assert!(
            !watches(&ep, fd),
            "close is enough, no EPOLL_CTL_DEL needed"
        );
        assert!(!ep.poll(PollEvents::IN).unwrap().read);
        assert_eq!(ep.ctl(DEL, fd, ev(0), None), Err(LxError::ENOENT));
        // And the interest list no longer keeps the description alive: this
        // is what lets the other end of a closed socket or pipe see EOF.
        assert_eq!(Arc::strong_count(&file), 1);
    }

    #[test]
    fn a_dup_keeps_the_entry_until_the_last_descriptor_of_the_description_closes() {
        let (proc, ep, fd, file) = watching();
        let dup = proc.add_file_cloexec(file.clone(), false).unwrap();
        assert_ne!(dup, fd);
        proc.close_file(fd).unwrap();
        assert!(
            watches(&ep, fd),
            "the description is still open through the dup, as in Linux"
        );
        assert!(ep.poll(PollEvents::IN).unwrap().read);
        proc.close_file(dup).unwrap();
        assert!(!watches(&ep, fd));
        assert_eq!(Arc::strong_count(&file), 1);
    }

    #[test]
    fn the_number_can_be_watched_again_once_it_names_a_new_file() {
        let (proc, ep, fd, _old) = watching();
        proc.close_file(fd).unwrap();
        let new = ready_eventfd();
        // The lowest free number is the one just closed.
        assert_eq!(proc.add_file(new.clone()).unwrap(), fd);
        assert_eq!(ep.ctl(ADD, fd, ev(8), Some(new.clone())), Ok(0));
        // The same description under the same number is still EEXIST.
        assert_eq!(ep.ctl(ADD, fd, ev(8), Some(new)), Err(LxError::EEXIST));
    }

    /// The interest list is keyed by (file, fd) in Linux, so a stale entry
    /// under a reused number never stops `EPOLL_CTL_ADD` of the new file,
    /// whichever path let the entry survive.
    #[test]
    fn add_replaces_an_entry_whose_file_is_no_longer_the_one_at_that_number() {
        let ep = Epoll::new(OpenFlags::empty());
        let fd = FileDesc::from(5);
        let old = ready_eventfd();
        ep.ctl(ADD, fd, ev(1), Some(old.clone())).unwrap();
        let new: Arc<dyn FileLike> = EventFd::new(0, OpenFlags::empty());
        assert_eq!(ep.ctl(ADD, fd, ev(2), Some(new.clone())), Ok(0));
        let (event, watched) = ep.inner.lock().interest_list[&fd].clone();
        let data = event.data;
        assert_eq!(data, 2);
        assert!(Arc::ptr_eq(&watched, &new));
        assert!(!ep.poll(PollEvents::IN).unwrap().read, "old is not watched");
        assert_eq!(ep.ctl(ADD, fd, ev(3), Some(new)), Err(LxError::EEXIST));
    }

    /// The nested-epoll path re-checks after taking the nesting lock; it
    /// answers the same two ways as the plain one.
    #[test]
    fn a_nested_epoll_is_eexist_twice_under_its_number_and_replaces_a_stale_one() {
        let outer = Epoll::new(OpenFlags::empty());
        let fd = FileDesc::from(6);
        let stale = ready_eventfd();
        outer.ctl(ADD, fd, ev(1), Some(stale)).unwrap();
        let inner: Arc<dyn FileLike> = Epoll::new(OpenFlags::empty());
        assert_eq!(outer.ctl(ADD, fd, ev(2), Some(inner.clone())), Ok(0));
        assert!(!outer.poll(PollEvents::IN).unwrap().read, "stale is gone");
        assert_eq!(outer.ctl(ADD, fd, ev(3), Some(inner)), Err(LxError::EEXIST));
    }

    #[test]
    fn dup2_over_a_watched_descriptor_closes_it_for_the_epoll_too() {
        let (proc, ep, fd, file) = watching();
        let other = EventFd::new(0, OpenFlags::empty());
        let old = proc.replace_file(fd, other, false).unwrap().unwrap();
        assert!(Arc::ptr_eq(&old, &file));
        drop(old);
        assert!(!watches(&ep, fd));
        assert_eq!(Arc::strong_count(&file), 1);
    }

    #[test]
    fn dup2_of_a_descriptor_onto_itself_changes_nothing() {
        let (proc, ep, fd, file) = watching();
        proc.replace_file(fd, file.clone(), false).unwrap();
        assert!(watches(&ep, fd));
    }

    #[test]
    fn close_range_and_the_exec_sweep_forget_what_they_close() {
        let (proc, ep, fd, file) = watching();
        proc.close_range(fd, fd);
        assert!(!watches(&ep, fd));
        assert_eq!(Arc::strong_count(&file), 1);

        let (proc, ep, fd, file) = watching();
        proc.set_fd_cloexec(fd, true).unwrap();
        proc.remove_cloexec_files();
        assert!(!watches(&ep, fd));
        assert_eq!(Arc::strong_count(&file), 1);
    }

    #[test]
    fn every_entry_of_the_description_goes_whatever_number_it_was_added_under() {
        let (proc, ep, fd, file) = watching();
        let dup = proc.add_file_cloexec(file.clone(), false).unwrap();
        ep.ctl(ADD, dup, ev(9), Some(file.clone())).unwrap();
        proc.close_file(dup).unwrap();
        assert!(
            watches(&ep, fd) && watches(&ep, dup),
            "still open through fd"
        );
        proc.close_file(fd).unwrap();
        assert!(!watches(&ep, fd) && !watches(&ep, dup));
        assert_eq!(Arc::strong_count(&file), 1);
    }

    /// An epoll that is itself closed takes its list with it; one that lives
    /// on in a dup keeps watching.
    #[test]
    fn closing_the_epoll_itself_is_not_a_watched_descriptor_going_away() {
        let (proc, ep, fd, _file) = watching();
        let epfd = proc.add_file_cloexec(ep.clone(), false).unwrap();
        proc.close_file(epfd).unwrap();
        assert!(watches(&ep, fd));
    }
}

/// `EPOLLET`: an edge-triggered entry is reported once per edge, not once per
/// `epoll_wait`. Reported by level, `mio`'s eventfd waker (which nobody ever
/// reads) made every `epoll_wait` of its loop return at once, for ever.
#[cfg(test)]
mod edge_trigger_tests {
    use super::*;
    use crate::fs::eventfd::EventFd;
    use alloc::sync::Arc;
    use alloc::task::Wake;
    use core::future::Future;
    use core::sync::atomic::{AtomicUsize, Ordering};
    use core::task::{Context, Poll, Waker};
    use core::time::Duration;

    const ADD: i32 = 1;
    const MOD: i32 = 3;
    const IN: u32 = PollEvents::IN.bits() as u32;
    const OUT: u32 = PollEvents::OUT.bits() as u32;

    struct Count(AtomicUsize);
    impl Wake for Count {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn counting_waker() -> (Arc<Count>, Waker) {
        let count = Arc::new(Count(AtomicUsize::new(0)));
        (count.clone(), Waker::from(count))
    }

    /// One `epoll_wait(ep, events, 16, 0)`: the events it returns.
    fn wait_now(ep: &Epoll) -> Vec<(u32, u64)> {
        let (_, waker) = counting_waker();
        let mut cx = Context::from_waker(&waker);
        let mut fut = alloc::boxed::Box::pin(ep.wait(16, 0));
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(Ok(v)) => v.iter().map(|e| (e.events, e.data)).collect(),
            other => panic!(
                "a zero-timeout wait finishes at once: {:?}",
                other.is_ready()
            ),
        }
    }

    fn ev(events: u32, data: u64) -> EpollEvent {
        EpollEvent { events, data }
    }

    fn mio_waker() -> (Arc<EventFd>, Arc<Epoll>) {
        let efd = EventFd::new(0, OpenFlags::empty());
        let ep = Epoll::new(OpenFlags::empty());
        ep.ctl(
            ADD,
            FileDesc::from(5),
            ev(IN | EPOLLET, 9),
            Some(efd.clone()),
        )
        .unwrap();
        (efd, ep)
    }

    fn wake(efd: &EventFd) {
        efd.write(&1u64.to_ne_bytes()).unwrap();
    }

    #[test]
    fn an_eventfd_nobody_reads_is_reported_once_per_write() {
        let (efd, ep) = mio_waker();
        assert_eq!(wait_now(&ep), Vec::new(), "nothing written yet");
        wake(&efd);
        assert_eq!(wait_now(&ep), alloc::vec![(IN, 9)]);
        // Still readable -- mio never reads it -- and nothing new happened.
        assert_eq!(wait_now(&ep), Vec::new());
        assert_eq!(wait_now(&ep), Vec::new());
        // A second write to a file that is already readable is an edge.
        wake(&efd);
        assert_eq!(wait_now(&ep), alloc::vec![(IN, 9)]);
        assert_eq!(wait_now(&ep), Vec::new());
    }

    #[test]
    fn without_epollet_the_same_eventfd_is_reported_on_every_wait() {
        let efd = EventFd::new(0, OpenFlags::empty());
        let ep = Epoll::new(OpenFlags::empty());
        ep.ctl(ADD, FileDesc::from(5), ev(IN, 9), Some(efd.clone()))
            .unwrap();
        wake(&efd);
        for _ in 0..3 {
            assert_eq!(wait_now(&ep), alloc::vec![(IN, 9)]);
        }
    }

    #[test]
    fn epoll_ctl_mod_reports_a_level_that_is_already_up() {
        let (efd, ep) = mio_waker();
        wake(&efd);
        assert_eq!(wait_now(&ep), alloc::vec![(IN, 9)]);
        assert_eq!(wait_now(&ep), Vec::new());
        ep.ctl(
            MOD,
            FileDesc::from(5),
            ev(IN | EPOLLET, 10),
            Some(efd.clone()),
        )
        .unwrap();
        assert_eq!(wait_now(&ep), alloc::vec![(IN, 10)]);
        assert_eq!(wait_now(&ep), Vec::new());
    }

    #[test]
    fn a_quiet_entry_parks_and_the_next_write_wakes_it() {
        let (efd, ep) = mio_waker();
        wake(&efd);
        assert_eq!(wait_now(&ep), alloc::vec![(IN, 9)]);
        // A blocking wait on the quiet entry must sleep. Parked with a level
        // subscription, the latched READABLE fired the waker at once, and the
        // wait went round again: the same spin, inside the kernel.
        let (count, waker) = counting_waker();
        let mut cx = Context::from_waker(&waker);
        let mut fut = alloc::boxed::Box::pin(ep.wait(16, -1));
        assert!(fut.as_mut().poll(&mut cx).is_pending());
        assert_eq!(count.0.load(Ordering::SeqCst), 0, "woken with nothing new");
        wake(&efd);
        assert!(count.0.load(Ordering::SeqCst) >= 1, "the write is the edge");
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(Ok(v)) => assert_eq!(v.len(), 1),
            _ => panic!("the woken wait reports the write"),
        }
    }

    #[test]
    fn a_publication_between_the_scan_and_the_park_still_wakes_the_wait() {
        // The counter is read before the level: a write that lands after the
        // scan moved it past what the subscription is told it has seen.
        let mut bus = crate::sync::EventBus::default();
        let seen = bus.seq_for(crate::sync::Event::READABLE);
        bus.set(crate::sync::Event::READABLE);
        let (count, waker) = counting_waker();
        assert_eq!(
            bus.subscribe_edge(crate::sync::Event::READABLE, &waker, seen),
            None
        );
        assert_eq!(count.0.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn the_bus_counts_every_publication_and_wakes_edge_waiters_on_the_next() {
        use crate::sync::{Event, EventBus};
        let mut bus = EventBus::default();
        bus.set(Event::READABLE);
        let s1 = bus.seq();
        // Already set: no change of the flags, still a publication.
        bus.set(Event::READABLE);
        assert_eq!(bus.seq(), s1 + 1);
        // Clearing publishes nothing.
        bus.clear(Event::READABLE);
        assert_eq!(bus.seq(), s1 + 1);
        bus.set(Event::READABLE);
        // `seen` is the counter for the mask the subscription asks about, not
        // the whole bus: a `WRITABLE` publication below must leave it alone.
        let seen = bus.seq_for(Event::READABLE);
        let (count, waker) = counting_waker();
        // A latched flag does not fire an edge subscription...
        let id = bus.subscribe_edge(Event::READABLE, &waker, seen);
        assert!(id.is_some());
        assert_eq!(count.0.load(Ordering::SeqCst), 0);
        // ...nor does a publication of something it did not ask for...
        bus.set(Event::WRITABLE);
        assert_eq!(count.0.load(Ordering::SeqCst), 0);
        // ...and the next one it did ask for fires it, once.
        bus.set(Event::READABLE);
        assert_eq!(count.0.load(Ordering::SeqCst), 1);
        bus.set(Event::READABLE);
        assert_eq!(count.0.load(Ordering::SeqCst), 1, "one-shot");
        // Unsubscribing removes a parked edge waiter.
        let seen = bus.seq_for(Event::READABLE);
        let id = bus.subscribe_edge(Event::READABLE, &waker, seen).unwrap();
        assert_eq!(bus.get_callback_len(), 1);
        bus.unsubscribe(id);
        assert_eq!(bus.get_callback_len(), 0);
        bus.set(Event::READABLE);
        assert_eq!(count.0.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_unix_socket_with_unread_data_is_reported_once_per_message() {
        use crate::net::unix::UnixSocketState;
        let a = UnixSocketState::new();
        let b = UnixSocketState::new();
        UnixSocketState::connect_pair(&a, &b);
        let ep = Epoll::new(OpenFlags::empty());
        ep.ctl(ADD, FileDesc::from(5), ev(IN | EPOLLET, 1), Some(a.clone()))
            .unwrap();
        assert_eq!(wait_now(&ep), Vec::new());
        FileLike::write(&*b, b"one").unwrap();
        assert_eq!(wait_now(&ep), alloc::vec![(IN, 1)]);
        // Unread, and nothing new: tokio leaves it there under backpressure.
        assert_eq!(wait_now(&ep), Vec::new());
        FileLike::write(&*b, b"two").unwrap();
        assert_eq!(wait_now(&ep), alloc::vec![(IN, 1)]);
        assert_eq!(wait_now(&ep), Vec::new());
    }

    #[test]
    fn a_pipe_with_unread_data_is_reported_once_per_write() {
        use crate::fs::pipe::Pipe;
        use crate::fs::File;
        use rcore_fs::vfs::INode;
        let (r, w) = Pipe::create_pair();
        let w = Arc::new(w);
        let read_end: Arc<dyn FileLike> = File::new(
            Arc::new(r),
            OpenFlags::RDONLY,
            alloc::string::String::from("pipe"),
        );
        let ep = Epoll::new(OpenFlags::empty());
        ep.ctl(ADD, FileDesc::from(5), ev(IN | EPOLLET, 2), Some(read_end))
            .unwrap();
        assert_eq!(wait_now(&ep), Vec::new());
        w.write_at(0, b"one").unwrap();
        assert_eq!(wait_now(&ep), alloc::vec![(IN, 2)]);
        assert_eq!(wait_now(&ep), Vec::new());
        w.write_at(0, b"two").unwrap();
        assert_eq!(wait_now(&ep), alloc::vec![(IN, 2)]);
        assert_eq!(wait_now(&ep), Vec::new());
    }

    /// Always readable, and keeps no publication counter.
    struct Uncounted {
        base: KObjectBase,
    }
    impl_kobject!(Uncounted);
    #[async_trait]
    impl FileLike for Uncounted {
        fn flags(&self) -> OpenFlags {
            OpenFlags::empty()
        }
        fn set_flags(&self, _f: OpenFlags) -> LxResult {
            Ok(())
        }
        async fn read(&self, _buf: &mut [u8]) -> LxResult<usize> {
            Ok(0)
        }
        fn write(&self, _buf: &[u8]) -> LxResult<usize> {
            Ok(0)
        }
        async fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> LxResult<usize> {
            Ok(0)
        }
        fn poll(&self, _events: PollEvents) -> LxResult<PollStatus> {
            Ok(PollStatus {
                read: true,
                write: false,
                error: false,
                hangup: false,
            })
        }
        async fn async_poll(&self, events: PollEvents) -> LxResult<PollStatus> {
            self.poll(events)
        }
    }

    #[test]
    fn a_file_that_counts_nothing_is_reported_once_not_on_every_scan() {
        // The level is the only edge this kernel can see on such a file, so
        // it is the one it uses: reported the first time the bit is up, then
        // quiet until it falls and rises again -- or until `EDGE_REARM`. The
        // old answer, reporting it on every scan, is one `epoll_pwait` per
        // loop turn at full speed for every `mio` source that is not an
        // eventfd, a pipe or a unix socket. See `UNCOUNTED_SEQ`.
        let ep = Epoll::new(OpenFlags::empty());
        let file: Arc<dyn FileLike> = Arc::new(Uncounted {
            base: KObjectBase::new(),
        });
        ep.ctl(ADD, FileDesc::from(5), ev(IN | EPOLLET, 3), Some(file))
            .unwrap();
        assert_eq!(wait_now(&ep), alloc::vec![(IN, 3)]);
        assert_eq!(wait_now(&ep), Vec::new());
        assert_eq!(wait_now(&ep), Vec::new());
    }

    #[test]
    fn a_file_that_counts_nothing_is_still_reported_by_level_without_epollet() {
        // The level report is what a caller that did NOT ask for an edge
        // gets, every time, however long the bit stays up.
        let ep = Epoll::new(OpenFlags::empty());
        let file: Arc<dyn FileLike> = Arc::new(Uncounted {
            base: KObjectBase::new(),
        });
        ep.ctl(ADD, FileDesc::from(5), ev(IN, 3), Some(file))
            .unwrap();
        for _ in 0..3 {
            assert_eq!(wait_now(&ep), alloc::vec![(IN, 3)]);
        }
    }

    #[test]
    fn a_suppressing_uncounted_entry_is_not_level_subscribed() {
        // A timerfd, a signalfd, a DRM device: a bus to park on, but no
        // publication counter. With a level that is up and already reported,
        // a LEVEL subscription fires the instant it is taken -- the latched
        // flag is what it waits for -- so the wait would go straight round
        // again. That is the same spin as before, moved inside the kernel.
        use crate::sync::{Event, EventBus};
        struct Bussed {
            base: KObjectBase,
            bus: Arc<lock::Mutex<EventBus>>,
        }
        impl_kobject!(Bussed);
        #[async_trait]
        impl FileLike for Bussed {
            fn flags(&self) -> OpenFlags {
                OpenFlags::empty()
            }
            fn set_flags(&self, _f: OpenFlags) -> LxResult {
                Ok(())
            }
            async fn read(&self, _buf: &mut [u8]) -> LxResult<usize> {
                Ok(0)
            }
            fn write(&self, _buf: &[u8]) -> LxResult<usize> {
                Ok(0)
            }
            async fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> LxResult<usize> {
                Ok(0)
            }
            fn poll(&self, _events: PollEvents) -> LxResult<PollStatus> {
                Ok(PollStatus {
                    read: true,
                    write: false,
                    error: false,
                    hangup: false,
                })
            }
            async fn async_poll(&self, events: PollEvents) -> LxResult<PollStatus> {
                self.poll(events)
            }
            fn subscribe_readiness(
                &self,
                events: PollEvents,
                waker: &core::task::Waker,
            ) -> Option<crate::sync::ReadinessSub> {
                let mask = super::poll_events_to_bus_mask(events);
                Some(crate::sync::subscribe_readiness_on(&self.bus, mask, waker))
            }
        }
        let bus = Arc::new(lock::Mutex::new(EventBus::default()));
        bus.lock().set(Event::READABLE);
        let file = Arc::new(Bussed {
            base: KObjectBase::new(),
            bus: bus.clone(),
        });
        let ep = Epoll::new(OpenFlags::empty());
        ep.ctl(
            ADD,
            FileDesc::from(5),
            ev(IN | EPOLLET, 11),
            Some(file as Arc<dyn FileLike>),
        )
        .unwrap();
        // First time: the bit is up and new, so it is reported.
        assert_eq!(wait_now(&ep), alloc::vec![(IN, 11)]);
        // Now it is suppressed. A blocking wait has to sleep.
        let (count, waker) = counting_waker();
        let mut cx = Context::from_waker(&waker);
        let mut fut = alloc::boxed::Box::pin(ep.wait(16, -1));
        assert!(fut.as_mut().poll(&mut cx).is_pending());
        assert_eq!(
            count.0.load(Ordering::SeqCst),
            0,
            "a level subscription on an already-up flag wakes the wait at once"
        );
    }

    #[test]
    fn an_uncounted_entry_reports_again_when_its_level_falls_and_rises() {
        // The edge this kernel CAN see on a file with no counter, and the
        // reason the level is worth measuring against at all.
        use core::sync::atomic::{AtomicBool, Ordering};
        struct Switch {
            base: KObjectBase,
            on: AtomicBool,
        }
        impl_kobject!(Switch);
        #[async_trait]
        impl FileLike for Switch {
            fn flags(&self) -> OpenFlags {
                OpenFlags::empty()
            }
            fn set_flags(&self, _f: OpenFlags) -> LxResult {
                Ok(())
            }
            async fn read(&self, _buf: &mut [u8]) -> LxResult<usize> {
                Ok(0)
            }
            fn write(&self, _buf: &[u8]) -> LxResult<usize> {
                Ok(0)
            }
            async fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> LxResult<usize> {
                Ok(0)
            }
            fn poll(&self, _events: PollEvents) -> LxResult<PollStatus> {
                Ok(PollStatus {
                    read: self.on.load(Ordering::Relaxed),
                    write: false,
                    error: false,
                    hangup: false,
                })
            }
            async fn async_poll(&self, events: PollEvents) -> LxResult<PollStatus> {
                self.poll(events)
            }
        }
        let sw = Arc::new(Switch {
            base: KObjectBase::new(),
            on: AtomicBool::new(true),
        });
        let ep = Epoll::new(OpenFlags::empty());
        ep.ctl(
            ADD,
            FileDesc::from(5),
            ev(IN | EPOLLET, 9),
            Some(sw.clone() as Arc<dyn FileLike>),
        )
        .unwrap();
        assert_eq!(wait_now(&ep), alloc::vec![(IN, 9)]);
        assert_eq!(wait_now(&ep), Vec::new());
        // Drained: the scan sees the bit low and forgets it reported it.
        sw.on.store(false, Ordering::Relaxed);
        assert_eq!(wait_now(&ep), Vec::new());
        sw.on.store(true, Ordering::Relaxed);
        assert_eq!(
            wait_now(&ep),
            alloc::vec![(IN, 9)],
            "low then high is an edge, counter or no counter"
        );
    }

    const T0: Duration = Duration::from_secs(10);

    #[test]
    fn edge_step_reports_new_bits_and_every_ready_bit_with_them() {
        let (report, st) = edge_step(None, 4, IN, T0);
        assert!(report);
        assert_eq!(st.quiet, IN);
        // OUT rises with no publication: new, and IN rides along.
        let (report, st) = edge_step(Some(st), 4, IN | OUT, T0);
        assert!(report);
        assert_eq!(st.quiet, IN | OUT);
        let (report, _) = edge_step(Some(st), 4, IN | OUT, T0);
        assert!(!report);
    }

    #[test]
    fn edge_step_rearms_a_bit_it_has_seen_fall() {
        let (_, st) = edge_step(None, 4, IN, T0);
        // IN fell (the program drained it) with no publication to see.
        let (report, st) = edge_step(Some(st), 4, 0, T0);
        assert!(!report);
        assert_eq!(st.quiet, 0);
        let (report, _) = edge_step(Some(st), 4, IN, T0);
        assert!(report, "low then high is an edge");
    }

    #[test]
    fn edge_step_follows_the_counter_even_when_nothing_is_ready() {
        let (_, st) = edge_step(None, 4, IN, T0);
        let (report, st) = edge_step(Some(st), 7, 0, T0);
        assert!(!report);
        // The stored counter is the one just read: a park after this scan
        // must not be woken by the publications this scan already saw.
        assert_eq!(st.seq, 7);
        let (report, _) = edge_step(Some(st), 7, 0, T0);
        assert!(!report);
    }

    #[test]
    fn edge_step_reports_a_quiet_level_again_after_the_rearm_delay() {
        let (_, st) = edge_step(None, 4, IN, T0);
        let (report, st2) = edge_step(Some(st), 4, IN, T0 + EDGE_REARM / 2);
        assert!(!report);
        assert_eq!(st2.since, T0, "quiet scans do not push the deadline");
        let (report, st3) = edge_step(Some(st2), 4, IN, T0 + EDGE_REARM);
        assert!(report);
        assert_eq!(st3.since, T0 + EDGE_REARM);
    }

    #[test]
    fn edge_step_without_rearm_stays_quiet_until_the_counter_moves() {
        let (_, st) = edge_step_rearm(None, 4, IN, T0, false);
        let (report, st) = edge_step_rearm(Some(st), 4, IN, T0 + EDGE_REARM * 40, false);
        assert!(!report, "a counter that sees every edge needs no insurance");
        let (report, _) = edge_step_rearm(Some(st), 5, IN, T0 + EDGE_REARM * 40, false);
        assert!(report);
        // With the counter standing, a bit that rises is no edge either.
        let err = PollEvents::ERR.bits() as u32;
        let (_, st) = edge_step_rearm(None, 4, err, T0, false);
        let (report, _) = edge_step_rearm(Some(st), 4, err | IN, T0, false);
        assert!(!report);
        let (report, _) = edge_step_rearm(Some(st), 5, IN, T0, false);
        assert!(report);
    }

    fn epoll_readable(ep: &Epoll) -> bool {
        ep.poll(PollEvents::IN).unwrap().read
    }

    #[test]
    fn a_drained_edge_entry_does_not_keep_its_epoll_readable() {
        // libmount's monitor: an epoll holding `/proc/self/mountinfo` (always
        // readable) as `EPOLLIN | EPOLLET`, drained once with
        // `epoll_wait(.., 0)` and then handed to GLib, which `poll()`s the
        // epoll fd for `POLLIN`. On Linux it is readable only after a mount
        // change. Readable by level, the `poll` never slept and udisksd,
        // gvfs-udisks2-volume-monitor and gvfsd-trash ran at 100 %.
        let inner = Epoll::new(OpenFlags::empty());
        let file: Arc<dyn FileLike> = Arc::new(Uncounted {
            base: KObjectBase::new(),
        });
        inner
            .ctl(ADD, FileDesc::from(5), ev(IN | EPOLLET, 3), Some(file))
            .unwrap();
        assert!(epoll_readable(&inner), "the first edge is there to take");
        assert_eq!(wait_now(&inner), alloc::vec![(IN, 3)]);
        assert!(!epoll_readable(&inner), "taken: nothing left to report");
        assert_eq!(wait_now(&inner), Vec::new());

        // One level up, as GLib's own epoll (or poll) would see it.
        let outer = Epoll::new(OpenFlags::empty());
        let nested: Arc<dyn FileLike> = inner.clone();
        outer
            .ctl(ADD, FileDesc::from(7), ev(IN, 1), Some(nested))
            .unwrap();
        assert!(!epoll_readable(&outer));
        assert_eq!(wait_now(&outer), Vec::new());
    }

    #[test]
    fn a_level_entry_still_keeps_its_epoll_readable() {
        let ep = Epoll::new(OpenFlags::empty());
        let file: Arc<dyn FileLike> = Arc::new(Uncounted {
            base: KObjectBase::new(),
        });
        ep.ctl(ADD, FileDesc::from(5), ev(IN, 3), Some(file))
            .unwrap();
        assert_eq!(wait_now(&ep), alloc::vec![(IN, 3)]);
        assert!(epoll_readable(&ep));
    }
}

#[cfg(test)]
mod wait_batch_tests {
    //! What one `epoll_wait` hands back, and what it leaves for the next one.
    //!
    //! The whole of `Epoll::wait` had been exercised through one shape:
    //! `epoll_wait(ep, events, 16, 0)` on a single watched fd. The two things
    //! it does with a set of several -- stop at `maxevents`, and give up on a
    //! file whose `poll` fails -- had no test, and both are where userspace
    //! either loses an event or is told a wrong number of them.

    use super::*;
    use crate::fs::eventfd::EventFd;
    use core::future::Future;
    use core::sync::atomic::{AtomicUsize, Ordering};
    use core::task::{Context, Poll, Waker};

    const IN: u32 = PollEvents::IN.bits() as u32;
    const ADD: i32 = 1;

    struct Nop;

    impl alloc::task::Wake for Nop {
        fn wake(self: Arc<Self>) {}
    }

    /// `epoll_wait(ep, events, maxevents, 0)`: the `(events, data)` pairs it
    /// returns, or the error it fails with.
    fn wait_now(ep: &Epoll, maxevents: usize) -> LxResult<Vec<(u32, u64)>> {
        let waker = Waker::from(Arc::new(Nop));
        let mut cx = Context::from_waker(&waker);
        let mut fut = alloc::boxed::Box::pin(ep.wait(maxevents, 0));
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(r) => r.map(|v| v.iter().map(|e| (e.events, e.data)).collect()),
            Poll::Pending => panic!("a zero-timeout wait finishes at once"),
        }
    }

    /// Three readable eventfds under three numbers, each with its own `data`.
    ///
    /// `extra` goes into every stored mask, so the caller can make the
    /// entries one-shot and have each delivery consume its own.
    fn three_ready(extra: u32) -> Arc<Epoll> {
        let ep = Epoll::new(OpenFlags::empty());
        for n in 0..3u64 {
            let efd = EventFd::new(0, OpenFlags::empty());
            efd.write(&1u64.to_ne_bytes()).unwrap();
            ep.ctl(
                ADD,
                FileDesc::from(n as i32 + 3),
                EpollEvent {
                    events: IN | extra,
                    data: n,
                },
                Some(efd),
            )
            .unwrap();
        }
        ep
    }

    /// `maxevents` is the size of the caller's array, so returning more than
    /// it asked for is a write past the end of it. One event means one, and
    /// the fds that did not fit are still ready for the next call -- a batch
    /// that dropped them would lose the event for good, which is the bug
    /// `maxevents` exists to prevent rather than cause.
    ///
    /// The entries are `EPOLLONESHOT` so that each delivery consumes its own
    /// and nothing else: on level-triggered entries nothing is consumed
    /// either way, and a `wait` that scanned every entry and only truncated
    /// the batch it returns would pass just the same while disarming the
    /// one-shots it never handed out -- userspace would never see those
    /// events, which is exactly what `maxevents` must not cost. So the
    /// second call is asked for an exact set, not a count that happens to
    /// match.
    #[test]
    fn a_batch_stops_at_maxevents_and_the_rest_wait_for_the_next_call() {
        for ask in 1..=3usize {
            let ep = three_ready(EPOLLONESHOT);
            let first = wait_now(&ep, ask).unwrap();
            assert_eq!(first.len(), ask, "asked for {}", ask);
            // Exactly the entries the first batch did not reach, and they are
            // still armed: a scan that went past `ask` would have spent them.
            let rest = wait_now(&ep, 16).unwrap();
            assert_eq!(rest.len(), 3 - ask, "left over after asking {}", ask);
            let mut seen: Vec<u64> = first
                .iter()
                .chain(rest.iter())
                .map(|(_, data)| *data)
                .collect();
            seen.sort_unstable();
            assert_eq!(seen, alloc::vec![0, 1, 2], "after asking {}", ask);
            // And now every one of them is spent, none twice.
            assert_eq!(wait_now(&ep, 16).unwrap(), Vec::new());
        }
    }

    /// More level-triggered entries ready than `maxevents`, kept ready: they
    /// take turns, as Linux's ready list rotates (LTP `epoll_wait14`, 13 fds
    /// and `maxevents` 3: each one 4 times in 52). It always answered the
    /// lowest three, and the others were never reported.
    #[test]
    fn entries_that_stay_ready_take_turns_past_maxevents() {
        const READY: u64 = 13;
        let ep = Epoll::new(OpenFlags::empty());
        for n in 0..READY {
            let efd = EventFd::new(0, OpenFlags::empty());
            efd.write(&1u64.to_ne_bytes()).unwrap();
            let event = EpollEvent {
                events: IN,
                data: n,
            };
            ep.ctl(ADD, FileDesc::from(n as i32 + 3), event, Some(efd))
                .unwrap();
        }
        let mut count = [0usize; READY as usize];
        let mut seen = 0;
        while seen < 4 * READY as usize {
            let batch = wait_now(&ep, 3).unwrap();
            assert_eq!(batch.len(), 3, "every call fills the array");
            for (_, data) in batch.into_iter().take(4 * READY as usize - seen) {
                count[data as usize] += 1;
                seen += 1;
            }
        }
        assert_eq!(
            count, [4; READY as usize],
            "each one as often as the others"
        );
    }

    /// Asking for more than are ready returns what there is, not a short
    /// batch padded or a wait.
    #[test]
    fn asking_for_more_than_are_ready_returns_what_there_is() {
        let ep = three_ready(0);
        let got = wait_now(&ep, 16).unwrap();
        assert_eq!(got.len(), 3);
        let mut data: Vec<u64> = got.iter().map(|(_, d)| *d).collect();
        data.sort_unstable();
        assert_eq!(data, alloc::vec![0, 1, 2]);
    }

    /// A file whose `poll` fails, the way a device node whose driver has gone
    /// away does.
    struct Broken {
        base: KObjectBase,
        polled: AtomicUsize,
    }

    impl_kobject!(Broken);

    #[async_trait]
    impl FileLike for Broken {
        fn flags(&self) -> OpenFlags {
            OpenFlags::empty()
        }
        fn set_flags(&self, _f: OpenFlags) -> LxResult {
            Ok(())
        }
        async fn read(&self, _buf: &mut [u8]) -> LxResult<usize> {
            Err(LxError::EIO)
        }
        fn write(&self, _buf: &[u8]) -> LxResult<usize> {
            Err(LxError::EIO)
        }
        async fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> LxResult<usize> {
            Err(LxError::EIO)
        }
        fn poll(&self, _events: PollEvents) -> LxResult<PollStatus> {
            self.polled.fetch_add(1, Ordering::SeqCst);
            Err(LxError::ENODEV)
        }
        async fn async_poll(&self, events: PollEvents) -> LxResult<PollStatus> {
            self.poll(events)
        }
    }

    fn broken() -> Arc<Broken> {
        Arc::new(Broken {
            base: KObjectBase::new(),
            polled: AtomicUsize::new(0),
        })
    }

    /// The scan gives up on the whole wait with that error. The alternative
    /// -- skip the fd and report the others -- is what makes a broken fd
    /// invisible: an event loop that never learns the fd is gone keeps it in
    /// the interest list and is scanned for it on every pass for ever.
    #[test]
    fn a_file_whose_poll_fails_fails_the_whole_wait() {
        let ep = Epoll::new(OpenFlags::empty());
        let bad = broken();
        ep.ctl(
            ADD,
            FileDesc::from(4),
            EpollEvent {
                events: IN,
                data: 1,
            },
            Some(bad.clone()),
        )
        .unwrap();
        assert_eq!(wait_now(&ep, 16), Err(LxError::ENODEV));
        assert_eq!(bad.polled.load(Ordering::SeqCst), 1);
    }

    /// And it does so whatever else is in the set: the error is the answer
    /// even when another fd is ready, and the ready fd is still ready once
    /// the broken one is gone. The ready one must not have been counted as
    /// delivered -- an `EPOLLONESHOT` entry disarmed by a wait that returned
    /// an error would have been spent without userspace ever seeing it.
    #[test]
    fn a_ready_fd_beside_a_broken_one_is_not_spent_by_the_failed_wait() {
        let ep = Epoll::new(OpenFlags::empty());
        let efd = EventFd::new(0, OpenFlags::empty());
        efd.write(&1u64.to_ne_bytes()).unwrap();
        ep.ctl(
            ADD,
            FileDesc::from(3),
            EpollEvent {
                events: IN | EPOLLONESHOT,
                data: 7,
            },
            Some(efd),
        )
        .unwrap();
        let bad = broken();
        ep.ctl(
            ADD,
            FileDesc::from(4),
            EpollEvent {
                events: IN,
                data: 9,
            },
            Some(bad),
        )
        .unwrap();
        assert_eq!(wait_now(&ep, 16), Err(LxError::ENODEV));
        // Drop the broken fd the way `EPOLL_CTL_DEL` would, and the one-shot
        // entry is still armed.
        ep.ctl(
            2,
            FileDesc::from(4),
            EpollEvent { events: 0, data: 0 },
            None,
        )
        .unwrap();
        assert_eq!(wait_now(&ep, 16).unwrap(), alloc::vec![(IN, 7)]);
        assert_eq!(wait_now(&ep, 16).unwrap(), Vec::new(), "now it is spent");
    }
}

#[cfg(test)]
mod edge_bookkeeping_tests {
    //! The two places the edge-trigger state is pruned, neither of which any
    //! test named.
    //!
    //! The state is what keeps an edge-triggered entry quiet about a level
    //! that has not moved. Left behind on an entry that is no longer the one
    //! it was computed for, it silences the wrong fd -- and a silenced fd is
    //! an event loop that never wakes, which is the whole failure mode
    //! `EPOLLET` support exists to get right (`mio`, under every `tokio`
    //! program, registers its eventfd waker this way).

    use super::*;
    use crate::fs::eventfd::EventFd;

    const ADD: i32 = 1;
    const DEL: i32 = 2;
    const MOD: i32 = 3;
    const IN: u32 = PollEvents::IN.bits() as u32;

    fn evfd() -> Arc<dyn FileLike> {
        let fd = EventFd::new(0, OpenFlags::empty());
        fd.write(&1u64.to_ne_bytes()).unwrap();
        fd
    }

    fn state() -> EdgeState {
        EdgeState {
            seq: 11,
            quiet: IN,
            since: core::time::Duration::from_millis(5),
        }
    }

    fn stored_edge(ep: &Epoll, fd: FileDesc) -> Option<EdgeState> {
        ep.inner.lock().edge.get(&fd).copied()
    }

    fn add(ep: &Epoll, fd: FileDesc, events: u32, file: Arc<dyn FileLike>) {
        ep.ctl(ADD, fd, EpollEvent { events, data: 0 }, Some(file))
            .unwrap();
    }

    /// The entry the scan looked at is still there, still edge-triggered and
    /// still the same file: its state is what the next scan must compare
    /// against.
    #[test]
    fn a_scan_of_a_live_edge_entry_stores_what_it_computed() {
        let ep = Epoll::new(OpenFlags::empty());
        let fd = FileDesc::from(4);
        let f = evfd();
        add(&ep, fd, IN | EPOLLET, f.clone());
        assert_eq!(stored_edge(&ep, fd), None, "nothing scanned yet");
        ep.store_edges(&[(fd, f, state(), true)]);
        assert_eq!(stored_edge(&ep, fd), Some(state()));
    }

    /// `EPOLL_CTL_MOD` that drops `EPOLLET` puts the entry back on level
    /// reporting, and a level-reported entry has no quiet state to honour.
    /// Storing one anyway would hand the next `MOD` back to `EPOLLET` a
    /// counter and a `quiet` mask from before the entry was re-armed, and
    /// `edge_step` would hold the entry quiet on a level it had never
    /// reported under this mask.
    #[test]
    fn a_scan_stores_nothing_for_an_entry_that_is_no_longer_edge_triggered() {
        let ep = Epoll::new(OpenFlags::empty());
        let fd = FileDesc::from(4);
        let f = evfd();
        add(&ep, fd, IN | EPOLLET, f.clone());
        ep.ctl(
            MOD,
            fd,
            EpollEvent {
                events: IN,
                data: 0,
            },
            Some(f.clone()),
        )
        .unwrap();
        ep.store_edges(&[(fd, f, state(), true)]);
        assert_eq!(stored_edge(&ep, fd), None);
    }

    /// The scan runs on a snapshot taken without the lock, so by the time it
    /// writes back, the number may have been closed and handed to another
    /// file -- one this scan never looked at. Its state belongs to the file
    /// that is gone, and the new one must start from nothing. Same reasoning
    /// as `disarm_oneshot`, and the same pointer comparison.
    #[test]
    fn a_scan_stores_nothing_for_a_number_that_now_holds_a_different_file() {
        let ep = Epoll::new(OpenFlags::empty());
        let fd = FileDesc::from(4);
        let scanned = evfd();
        add(&ep, fd, IN | EPOLLET, scanned.clone());
        ep.ctl(DEL, fd, EpollEvent { events: 0, data: 0 }, None)
            .unwrap();
        let reused = evfd();
        add(&ep, fd, IN | EPOLLET, reused);
        ep.store_edges(&[(fd, scanned, state(), true)]);
        assert_eq!(stored_edge(&ep, fd), None);
    }

    /// And nothing at all for a number that is no longer watched.
    #[test]
    fn a_scan_stores_nothing_for_an_entry_that_has_been_removed() {
        let ep = Epoll::new(OpenFlags::empty());
        let fd = FileDesc::from(4);
        let f = evfd();
        add(&ep, fd, IN | EPOLLET, f.clone());
        ep.ctl(DEL, fd, EpollEvent { events: 0, data: 0 }, None)
            .unwrap();
        ep.store_edges(&[(fd, f, state(), true)]);
        assert_eq!(stored_edge(&ep, fd), None);
        assert!(ep.inner.lock().interest_list.is_empty());
    }

    /// `forget_closed` answers how many entries it dropped: `eventpoll_release`
    /// runs for every epoll in the system when a description dies, and the
    /// count is how its caller knows which ones held it.
    #[test]
    fn forget_closed_counts_the_entries_of_that_description_and_no_others() {
        let ep = Epoll::new(OpenFlags::empty());
        let closing = evfd();
        let other = evfd();
        // The same description under two numbers, as a `dup` leaves it.
        add(&ep, FileDesc::from(4), IN, closing.clone());
        add(&ep, FileDesc::from(9), IN, closing.clone());
        add(&ep, FileDesc::from(5), IN, other);
        assert_eq!(ep.forget_closed(&closing), 2);
        assert_eq!(ep.forget_closed(&closing), 0, "already gone");
        assert_eq!(ep.inner.lock().interest_list.len(), 1);
    }

    /// The edge state of a dropped entry goes with it. Kept, it would silence
    /// the number as soon as it was watched again: `epoll_ctl` clears the
    /// state on ADD, but only the state under the number being added -- an
    /// entry under a *different* number, never re-added, would carry a
    /// counter belonging to a file that no longer exists for as long as the
    /// epoll lived.
    #[test]
    fn forget_closed_takes_the_edge_state_of_what_it_dropped() {
        let ep = Epoll::new(OpenFlags::empty());
        let closing = evfd();
        let other = evfd();
        let gone = FileDesc::from(4);
        let staying = FileDesc::from(5);
        add(&ep, gone, IN | EPOLLET, closing.clone());
        add(&ep, staying, IN | EPOLLET, other.clone());
        ep.store_edges(&[
            (gone, closing.clone(), state(), true),
            (staying, other, state(), true),
        ]);
        assert_eq!(stored_edge(&ep, gone), Some(state()));
        assert_eq!(ep.forget_closed(&closing), 1);
        assert_eq!(stored_edge(&ep, gone), None, "state of a dropped entry");
        assert_eq!(
            stored_edge(&ep, staying),
            Some(state()),
            "the entry that stayed must keep what its own scan computed"
        );
    }
}

#[cfg(test)]
mod nested_cover_tests {
    //! A nested epoll answers `subscribe_readiness` for the whole subtree it
    //! watches, so the outer wait can take the long backstop. Until it did, a
    //! compositor's main loop (libinput's epoll sits in it) re-scanned every
    //! 4 ms on an idle desktop.

    use super::*;
    use crate::fs::eventfd::EventFd;
    use alloc::sync::Arc;
    use alloc::task::Wake;
    use core::future::Future;
    use core::sync::atomic::{AtomicUsize, Ordering};
    use core::task::{Context, Waker};

    const ADD: i32 = 1;
    const IN: u32 = PollEvents::IN.bits() as u32;

    struct Count(AtomicUsize);
    impl Wake for Count {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn counting_waker() -> (Arc<Count>, Waker) {
        let count = Arc::new(Count(AtomicUsize::new(0)));
        (count.clone(), Waker::from(count))
    }

    fn ev(events: u32) -> EpollEvent {
        EpollEvent { events, data: 0 }
    }

    fn add(ep: &Epoll, fd: usize, events: u32, file: Arc<dyn FileLike>) {
        ep.ctl(ADD, FileDesc::from(fd), ev(events), Some(file))
            .unwrap();
    }

    /// `outer -> inner -> eventfd`, all level-triggered.
    fn nested() -> (Arc<EventFd>, Arc<Epoll>) {
        let efd = EventFd::new(0, OpenFlags::empty());
        let inner = Epoll::new(OpenFlags::empty());
        add(&inner, 5, IN, efd.clone());
        let outer = Epoll::new(OpenFlags::empty());
        add(&outer, 6, IN, inner);
        (efd, outer)
    }

    #[test]
    fn a_nested_epoll_of_subscribable_files_is_covered() {
        let (efd, outer) = nested();
        let (count, waker) = counting_waker();
        let sub = outer.subscribe_readiness(PollEvents::IN, &waker);
        assert!(sub.is_some(), "a nested eventfd can carry the waker");
        efd.write(&1u64.to_ne_bytes()).unwrap();
        assert_eq!(count.0.load(Ordering::SeqCst), 1);
        drop(sub);
    }

    #[test]
    fn dropping_the_subscription_unparks_every_child() {
        let (efd, outer) = nested();
        let (count, waker) = counting_waker();
        drop(outer.subscribe_readiness(PollEvents::IN, &waker));
        efd.write(&1u64.to_ne_bytes()).unwrap();
        assert_eq!(count.0.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_blocking_wait_on_a_nested_epoll_is_woken_by_the_inner_write() {
        let (efd, outer) = nested();
        let (count, waker) = counting_waker();
        let mut cx = Context::from_waker(&waker);
        let mut fut = alloc::boxed::Box::pin(outer.wait(16, -1));
        assert!(fut.as_mut().poll(&mut cx).is_pending());
        efd.write(&1u64.to_ne_bytes()).unwrap();
        assert!(
            count.0.load(Ordering::SeqCst) >= 1,
            "the write waits for the re-scan tick instead of waking the wait"
        );
    }

    #[test]
    fn asked_for_anything_but_readable_it_parks_on_nothing() {
        // An epoll fd is never writable: a `POLLOUT` waiter must not be
        // fired by a readable child, or the wait spins.
        let (efd, outer) = nested();
        let (count, waker) = counting_waker();
        let sub = outer.subscribe_readiness(PollEvents::OUT, &waker);
        assert!(sub.is_some(), "it can never become ready, so it is covered");
        efd.write(&1u64.to_ne_bytes()).unwrap();
        assert_eq!(count.0.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_ctl_on_a_nested_epoll_wakes_its_subscriber() {
        // A ready fd added after the snapshot was taken: the waiter has to
        // re-snapshot, not sleep to the backstop.
        let inner = Epoll::new(OpenFlags::empty());
        let outer = Epoll::new(OpenFlags::empty());
        add(&outer, 6, IN, inner.clone());
        let (count, waker) = counting_waker();
        let sub = outer.subscribe_readiness(PollEvents::IN, &waker);
        assert!(sub.is_some());
        assert_eq!(count.0.load(Ordering::SeqCst), 0);
        let efd = EventFd::new(0, OpenFlags::empty());
        efd.write(&1u64.to_ne_bytes()).unwrap();
        add(&inner, 5, IN, efd);
        assert_eq!(count.0.load(Ordering::SeqCst), 1);
        drop(sub);
    }

    #[test]
    fn a_ctl_wakes_a_blocking_wait_on_the_same_epoll() {
        let ep = Epoll::new(OpenFlags::empty());
        let idle = EventFd::new(0, OpenFlags::empty());
        add(&ep, 4, IN, idle);
        let (count, waker) = counting_waker();
        let mut cx = Context::from_waker(&waker);
        let mut fut = alloc::boxed::Box::pin(ep.wait(16, -1));
        assert!(fut.as_mut().poll(&mut cx).is_pending());
        let efd = EventFd::new(0, OpenFlags::empty());
        efd.write(&1u64.to_ne_bytes()).unwrap();
        add(&ep, 5, IN, efd);
        assert!(count.0.load(Ordering::SeqCst) >= 1);
    }

    #[test]
    fn an_edge_triggered_entry_below_keeps_the_short_tick() {
        let efd = EventFd::new(0, OpenFlags::empty());
        let inner = Epoll::new(OpenFlags::empty());
        add(&inner, 5, IN | EPOLLET, efd);
        let (_, waker) = counting_waker();
        assert!(inner.subscribe_readiness(PollEvents::IN, &waker).is_none());
    }

    #[test]
    fn an_unsubscribable_entry_below_keeps_the_short_tick() {
        // The default `subscribe_readiness` answers `None`.
        struct Plain {
            base: KObjectBase,
        }
        impl_kobject!(Plain);
        #[async_trait]
        impl FileLike for Plain {
            fn flags(&self) -> OpenFlags {
                OpenFlags::empty()
            }
            fn set_flags(&self, _f: OpenFlags) -> LxResult {
                Ok(())
            }
            async fn read(&self, _buf: &mut [u8]) -> LxResult<usize> {
                Ok(0)
            }
            fn write(&self, _buf: &[u8]) -> LxResult<usize> {
                Ok(0)
            }
            async fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> LxResult<usize> {
                Ok(0)
            }
            fn poll(&self, _events: PollEvents) -> LxResult<PollStatus> {
                Ok(PollStatus {
                    read: false,
                    write: false,
                    error: false,
                    hangup: false,
                })
            }
            async fn async_poll(&self, events: PollEvents) -> LxResult<PollStatus> {
                self.poll(events)
            }
        }
        let efd = EventFd::new(0, OpenFlags::empty());
        let inner = Epoll::new(OpenFlags::empty());
        add(&inner, 5, IN, efd.clone());
        add(
            &inner,
            7,
            IN,
            Arc::new(Plain {
                base: KObjectBase::new(),
            }),
        );
        let (count, waker) = counting_waker();
        assert!(inner.subscribe_readiness(PollEvents::IN, &waker).is_none());
        // What was parked before the refusal is unparked with it.
        efd.write(&1u64.to_ne_bytes()).unwrap();
        assert_eq!(count.0.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_used_up_oneshot_entry_needs_no_subscription() {
        let efd = EventFd::new(0, OpenFlags::empty());
        let inner = Epoll::new(OpenFlags::empty());
        // What a delivered `EPOLLONESHOT` entry is left with.
        add(&inner, 5, EPOLLONESHOT, efd);
        inner
            .inner
            .lock()
            .interest_list
            .get_mut(&FileDesc::from(5))
            .unwrap()
            .0
            .events = EPOLLONESHOT;
        let (_, waker) = counting_waker();
        assert!(inner.subscribe_readiness(PollEvents::IN, &waker).is_some());
    }

    #[test]
    fn nesting_past_the_limit_is_not_covered() {
        let efd = EventFd::new(0, OpenFlags::empty());
        let mut top = Epoll::new(OpenFlags::empty());
        add(&top, 5, IN, efd);
        for i in 0..=EPOLL_MAX_NEST_DEPTH {
            let up = Epoll::new(OpenFlags::empty());
            // Built bottom-up, so `ctl`'s own depth check never sees the
            // whole chain; insert directly.
            up.inner.lock().watch(
                FileDesc::from(10 + i),
                ev(IN),
                top.clone() as Arc<dyn FileLike>,
            );
            top = up;
        }
        let (_, waker) = counting_waker();
        assert!(top.subscribe_readiness(PollEvents::IN, &waker).is_none());
    }
}

#[cfg(test)]
mod rdhup_tests {
    //! `EPOLLRDHUP`, as nginx asks for it.
    use super::*;
    use crate::net::UnixSocketState;
    use core::future::Future;
    use core::task::{Context, Poll, Waker};

    struct Nop;

    impl alloc::task::Wake for Nop {
        fn wake(self: Arc<Self>) {}
    }

    fn wait_now(ep: &Epoll) -> Vec<u32> {
        let waker = Waker::from(Arc::new(Nop));
        let mut cx = Context::from_waker(&waker);
        let mut fut = alloc::boxed::Box::pin(ep.wait(4, 0));
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(r) => r.unwrap().iter().map(|e| e.events).collect(),
            Poll::Pending => panic!("a zero-timeout wait finishes at once"),
        }
    }

    const ET_IN_RDHUP: u32 =
        EPOLLET | PollEvents::IN.bits() as u32 | PollEvents::RDHUP.bits() as u32;

    #[test]
    fn the_end_of_a_socketpair_whose_other_end_closed_says_rdhup() {
        // `ngx_epoll_test_rdhup`, step by step. Without `EPOLLRDHUP` in
        // the answer nginx falls back to reading every connection until
        // `EAGAIN`, and a keepalive connection whose next request is
        // already there is served again and again while the others wait.
        let a = UnixSocketState::new();
        let b = UnixSocketState::new();
        UnixSocketState::connect_pair(&a, &b);
        let ep = Epoll::new(OpenFlags::empty());
        let file: Arc<dyn FileLike> = a.clone();
        ep.ctl(
            EPOLL_CTL_ADD,
            FileDesc::from(5),
            EpollEvent {
                events: ET_IN_RDHUP,
                data: 0,
            },
            Some(file),
        )
        .unwrap();
        assert!(wait_now(&ep).is_empty(), "nothing has happened yet");
        drop(b);
        let got = wait_now(&ep);
        assert_eq!(got.len(), 1);
        assert_ne!(got[0] & PollEvents::RDHUP.bits() as u32, 0, "{:#x}", got[0]);
        assert_ne!(got[0] & PollEvents::IN.bits() as u32, 0, "{:#x}", got[0]);
    }

    #[test]
    fn rdhup_is_reported_only_to_who_asks_and_only_at_the_end() {
        let a = UnixSocketState::new();
        let b = UnixSocketState::new();
        UnixSocketState::connect_pair(&a, &b);
        let ep = Epoll::new(OpenFlags::empty());
        let in_only = PollEvents::IN.bits() as u32;
        let fa: Arc<dyn FileLike> = a.clone();
        ep.ctl(
            EPOLL_CTL_ADD,
            FileDesc::from(5),
            EpollEvent {
                events: in_only,
                data: 0,
            },
            Some(fa),
        )
        .unwrap();
        // Bytes are not the end.
        crate::net::Socket::write(&*b, b"hola", None).unwrap();
        let got = wait_now(&ep);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0] & PollEvents::RDHUP.bits() as u32, 0);
        // The end, to an entry that did not ask: no RDHUP.
        crate::net::Socket::shutdown(&*b, 1).unwrap();
        assert!(FileLike::read_hangup(&*a));
        let got = wait_now(&ep);
        assert_eq!(got[0] & PollEvents::RDHUP.bits() as u32, 0);
    }
}
