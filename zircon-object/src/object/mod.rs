//! Kernel object basis.
//!
//! # Create new kernel object
//!
//! - Create a new struct.
//! - Make sure it has a field named `base` with type [`KObjectBase`].
//! - Implement [`KernelObject`] trait with [`impl_kobject`] macro.
//!
//! ## Example
//! ```
//! use zircon_object::object::*;
//! extern crate alloc;
//!
//! pub struct SampleObject {
//!    base: KObjectBase,
//! }
//! impl_kobject!(SampleObject);
//! ```
//!
//! # Implement methods for kernel object
//!
//! ## Constructor
//!
//! Each kernel object should have a constructor returns `Arc<Self>`
//! (or a pair of them, e.g. [`Channel`]).
//!
//! Don't return `Self` since it must be created on heap.
//!
//! ### Example
//! ```
//! use zircon_object::object::*;
//! use std::sync::Arc;
//!
//! pub struct SampleObject {
//!     base: KObjectBase,
//! }
//! impl SampleObject {
//!     pub fn new() -> Arc<Self> {
//!         Arc::new(SampleObject {
//!             base: KObjectBase::new(),
//!         })
//!     }
//! }
//! ```
//!
//! ## Interior mutability
//!
//! All kernel objects use the [interior mutability pattern] :
//! each method takes either `&self` or `&Arc<Self>` as the first argument.
//!
//! To handle mutable variable, create another **inner structure**,
//! and put it into the object with a lock wrapped.
//!
//! ### Example
//! ```
//! use zircon_object::object::*;
//! use std::sync::Arc;
//! use kernel_hal::sync::Mutex;
//!
//! pub struct SampleObject {
//!     base: KObjectBase,
//!     inner: Mutex<SampleObjectInner>,
//! }
//! struct SampleObjectInner {
//!     x: usize,
//! }
//!
//! impl SampleObject {
//!     pub fn set_x(&self, x: usize) {
//!         let mut inner = self.inner.lock();
//!         inner.x = x;
//!     }
//! }
//! ```
//!
//! # Downcast trait to concrete type
//!
//! [`KernelObject`] inherit [`downcast_rs::DowncastSync`] trait.
//! You can use `downcast_arc` method to downcast `Arc<dyn KernelObject>` to `Arc<T: KernelObject>`.
//!
//! ## Example
//! ```
//! use zircon_object::object::*;
//! use std::sync::Arc;
//!
//! let object: Arc<dyn KernelObject> = DummyObject::new();
//! let concrete = object.downcast_arc::<DummyObject>().unwrap();
//! ```
//!
//! [`Channel`]: crate::ipc::Channel
//! [`KObjectBase`]: KObjectBase
//! [`KernelObject`]: KernelObject
//! [`impl_kobject`]: impl_kobject
//! [`downcast_rs::DowncastSync`]: downcast_rs::DowncastSync
//! [interior mutability pattern]: https://doc.rust-lang.org/reference/interior-mutability.html

use {
    crate::signal::*,
    alloc::{boxed::Box, string::String, sync::Arc, vec::Vec},
    core::{
        fmt::Debug,
        future::Future,
        pin::Pin,
        sync::atomic::*,
        task::{Context, Poll},
    },
    downcast_rs::{impl_downcast, DowncastSync},
    futures::channel::oneshot::{self, Receiver as OneshotReceiver, Sender as OneshotSender},
    kernel_hal::sync::{HeldByCurrentCpu, Mutex},
};

pub use {super::*, charge::*, clock::*, counter::*, handle::*, kick::*, rights::*, signal::*};

mod charge;
mod clock;
mod counter;
mod handle;
mod kick;
mod rights;
#[allow(hidden_glob_reexports)]
mod signal;

/// Common interface of a kernel object.
///
/// Implemented by [`impl_kobject`] macro.
///
/// [`impl_kobject`]: impl_kobject
pub trait KernelObject: DowncastSync + Debug {
    /// Get object's KoID.
    fn id(&self) -> KoID;
    /// Get the name of the type of the kernel object.
    fn type_name(&self) -> &str;
    /// Get object's name.
    fn name(&self) -> alloc::string::String;
    /// Get object's name without blocking on the object lock (`None` when
    /// it is held); see [`KObjectBase::try_name`].
    ///
    /// The default answers `None` rather than falling back to `name()`: an
    /// implementation that does not go through `impl_kobject!` would
    /// otherwise silently reintroduce the self-deadlock this method exists
    /// to prevent (a diagnostic run from inside a signal callback waiting on
    /// the lock its own CPU holds). Losing a name in a trace is the cheaper
    /// failure; override this to provide one.
    fn try_name(&self) -> Option<alloc::string::String> {
        None
    }
    /// Set object's name.
    fn set_name(&self, name: &str);
    /// Get the signal status.
    fn signal(&self) -> Signal;
    /// Assert `signal`.
    fn signal_set(&self, signal: Signal);
    /// Deassert `signal`.
    fn signal_clear(&self, signal: Signal);
    /// Change signal status: first `clear` then `set` indicated bits.
    ///
    /// All signal callbacks will be called.
    fn signal_change(&self, clear: Signal, set: Signal);
    /// Add `callback` for signal status changes.
    ///
    /// The `callback` is a function of `Fn(Signal) -> bool`.
    /// It returns a bool indicating whether the handle process is over.
    /// If true, the function will never be called again.
    fn add_signal_callback(&self, callback: SignalHandler);
    /// Put the waiter of a [`wait_signal`](Self::wait_signal) for `signal`
    /// on the list of who is told of a change. An object made with
    /// `impl_kobject!` keeps it as it is; one that is not is given it as
    /// the callback it amounts to.
    #[doc(hidden)]
    fn add_signal_waiter(&self, signal: Signal, waiter: &Arc<SignalWaiter>) {
        let waiter = Arc::downgrade(waiter);
        self.add_signal_callback(Box::new(move |now| {
            SignalWaiter::told(&waiter, signal, now)
        }));
    }
    /// Attempt to find a child of the object with given KoID.
    ///
    /// If the object is a *Process*, the *Threads* it contains may be obtained.
    ///
    /// If the object is a *Job*, its (immediate) child *Jobs* and the *Processes*
    /// it contains may be obtained.
    ///
    /// If the object is a *Resource*, its (immediate) child *Resources* may be obtained.
    fn get_child(&self, _id: KoID) -> ZxResult<Arc<dyn KernelObject>> {
        Err(ZxError::WRONG_TYPE)
    }
    /// Attempt to get the object's peer.
    ///
    /// An object peer is the opposite endpoint of a `Channel`, `Socket`, `Fifo`, or `EventPair`.
    fn peer(&self) -> ZxResult<Arc<dyn KernelObject>> {
        Err(ZxError::NOT_SUPPORTED)
    }
    /// If the object is related to another (such as the other end of a channel, or the parent of
    /// a job), returns the KoID of that object, otherwise returns zero.
    fn related_koid(&self) -> KoID {
        0
    }
    /// Get object's allowed signals.
    fn allowed_signals(&self) -> Signal {
        Signal::USER_ALL
    }
    /// One more [`Handle`] now refers to this object.
    ///
    /// Called by `Handle`'s constructor and its `Clone`, never by hand: the
    /// census counts live `Handle` values, not handle-table entries, so a
    /// handle in flight inside a channel message still counts.
    fn handle_opened(&self) {}
    /// One fewer [`Handle`] refers to this object, because one was dropped.
    ///
    /// Called by `Handle`'s `Drop`, never by hand. Reaching zero fires every
    /// token [`Self::on_handle_lost`] handed out.
    fn handle_closed(&self) {}
    /// A handle to this object has been delivered into a handle table it did
    /// not come from. Called by the handle table, never by hand.
    fn handle_rehomed(&self) {}
    /// A token that fires when the handle a wait was made on is gone for good:
    /// see [`KObjectBase::on_handle_lost`].
    ///
    /// `None` means this object keeps no census -- only an implementation that
    /// does not go through [`impl_kobject`] -- and a wait holding such a token
    /// is simply never cancelled this way.
    ///
    /// [`impl_kobject`]: impl_kobject
    fn on_handle_lost(&self) -> Option<OneshotReceiver<()>> {
        None
    }
    /// How many live [`Handle`]s refer to this object. `0` from an object
    /// with no census; for tests and diagnostics.
    fn handle_count(&self) -> usize {
        0
    }
}

impl_downcast!(sync KernelObject);

/// The base struct of a kernel object.
pub struct KObjectBase {
    /// The object's KoID.
    pub id: KoID,
    /// Whether `id` was drawn from the recycling PID pool (processes/threads
    /// only) and must be returned to it on drop. `with_id` and plain-object
    /// constructors never set this, so fixed ids (init=1, shells 101..) and
    /// high monotonic ids are never fed back into the pool.
    pooled: AtomicBool,
    inner: Mutex<KObjectBaseInner>,
    /// `inner.signal`, readable without the lock: stored under it at every
    /// change, before anybody is told. A wait looks at the signals far more
    /// often than they change -- a served disk's reply FIFO is looked at
    /// half a dozen times a request -- and each look was a lock.
    signal_now: AtomicU32,
    /// How many live [`Handle`]s refer to this object, and who asked to be
    /// told when that reaches zero. Its own lock, never taken with `inner`
    /// held: the senders go off after it is let go.
    handles: Mutex<HandleCensus>,
}

/// The handle census of one object: see [`KObjectBase::on_handle_lost`].
#[derive(Default)]
struct HandleCensus {
    count: usize,
    on_lost: Vec<OneshotSender<()>>,
    /// The length of `on_lost` at which [`KObjectBase::on_handle_lost`] next
    /// sweeps out the senders whose receiver is gone: twice what the last
    /// sweep kept, so a sweep costs O(1) a token. 0 is
    /// [`FIRST_ON_LOST_SWEEP`].
    sweep_at: usize,
}

/// The length of an `on_lost` list at which its first sweep happens.
const FIRST_ON_LOST_SWEEP: usize = 32;

/// Allocator for the ids userspace sees as Linux pids/tids.
///
/// Only `Process` and `Thread` draw from here (via
/// [`KObjectBase::with_name_pooled`]); every other kernel object takes a
/// monotonic id ≥ 2^32 from [`KObjectBase::new_koid`], so object churn (VMOs,
/// handles, channels — hundreds per spawn) no longer inflates the pid space.
/// Ids live in `[FLOOR, CEIL)`; `CEIL` matches the `pid_max` procfs announces,
/// so a pid is always a valid Linux `pid_t` and never crosses the i32 border
/// no matter the uptime.
///
/// An id returns to the pool when its `KObjectBase` drops — and a parent holds
/// an `Arc` of each child until it is reaped, so a pid cannot be reused while
/// a zombie still wears it: Linux's rule, enforced by lifetime instead of
/// bookkeeping.
///
/// The ids go round as Linux's do (`alloc_pid`, cyclic): each new one is the
/// next above the last given that nobody wears, and only past `CEIL` does the
/// count start again at `FLOOR`. A number that was just let go is so the last
/// to come back. It used to be the first: the pool handed out what had been
/// freed before anything fresh, so at boot, with a handful of short-lived
/// children behind it, a new process got the pid one of them had a moment
/// ago. Whoever still held that number took the new process for the old one:
/// PID 1 counted the death of a helper it had reaped earlier as the death of
/// the network service that had since been given its pid, and started a second
/// one beside the first; a `kill` of a pid read from a file a moment too late
/// landed on a stranger.
mod pid_pool {
    use alloc::collections::BTreeMap;
    use lock::Mutex;

    /// First pooled pid. Everything below is reserved for fixed ids
    /// (`with_id`: init=1, per-tty shells 101..106).
    pub(super) const FLOOR: u64 = 1024;
    /// One past the highest pooled pid; equals Linux's PID_MAX_LIMIT and the
    /// value `/proc/sys/kernel/pid_max` reports.
    pub(super) const CEIL: u64 = 4_194_304;

    /// Who keeps one number from being handed out again: the task that
    /// wears it, and the process groups and sessions it names.
    ///
    /// Linux frees a pid (`free_pid`) once no task is attached to it under
    /// any type: `PIDTYPE_PID`, but also `PIDTYPE_PGID` and `PIDTYPE_SID`.
    /// A group leader that has been reaped leaves its number to the members
    /// still in its group, so a new process can never be given the number of
    /// a live group and find itself leading strangers (or `setsid` refused).
    #[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
    pub(super) struct Holds {
        /// The task wears it (its object, until reaped or dropped).
        task: bool,
        /// How many other tasks have it as their pgid or sid.
        groups: u32,
    }

    pub(super) struct Pool {
        /// The ids somebody holds.
        live: BTreeMap<u32, Holds>,
        /// Where the search for the next one starts: one past the last given
        /// (`pid_ns->idr`'s cursor, which `ns_last_pid` sets).
        next: u32,
        floor: u32,
        ceil: u32,
    }

    impl Pool {
        pub(super) const fn new(floor: u32, ceil: u32) -> Pool {
            Pool {
                live: BTreeMap::new(),
                next: floor,
                floor,
                ceil,
            }
        }

        /// The next id round the circle that nobody holds, or `None` when
        /// every one is held.
        pub(super) fn alloc(&mut self) -> Option<u32> {
            // The first gap at or after `next`: the held ids from there on
            // are in order, so the gap is where they stop being consecutive.
            let start = self.next.clamp(self.floor, self.ceil);
            let mut id = start;
            for worn in self.live.range(start..).map(|(k, _)| k) {
                if *worn != id {
                    break;
                }
                id += 1;
            }
            if id >= self.ceil {
                // Round: the same from the floor.
                id = self.floor;
                for worn in self.live.keys() {
                    if *worn != id {
                        break;
                    }
                    id += 1;
                }
                // Every id under the ceiling is worn. Ids above it (worn
                // since before `pid_max` was lowered) do not count as room.
                if id >= self.ceil {
                    return None;
                }
            }
            self.live.insert(
                id,
                Holds {
                    task: true,
                    groups: 0,
                },
            );
            self.next = if id + 1 >= self.ceil {
                self.floor
            } else {
                id + 1
            };
            Some(id)
        }

        /// The task that wore `id` lets it go: free unless a group or a
        /// session still has it.
        pub(super) fn release(&mut self, id: u32) {
            if let Some(h) = self.live.get_mut(&id) {
                h.task = false;
                if h.groups == 0 {
                    self.live.remove(&id);
                }
            }
        }

        /// Take `id` itself, if nobody holds it (`set_tid`).
        pub(super) fn claim(&mut self, id: u32) -> bool {
            if !(self.floor..self.ceil).contains(&id) || self.live.contains_key(&id) {
                return false;
            }
            self.live.insert(
                id,
                Holds {
                    task: true,
                    groups: 0,
                },
            );
            true
        }

        /// One more task has `id` as its pgid or sid. Only a number somebody
        /// already holds can be: a group is named after a task that exists.
        pub(super) fn hold_group(&mut self, id: u32) -> bool {
            match self.live.get_mut(&id) {
                Some(h) => {
                    h.groups = h.groups.saturating_add(1);
                    true
                }
                None => false,
            }
        }

        /// A task that had `id` as its pgid or sid no longer does.
        pub(super) fn unhold_group(&mut self, id: u32) {
            if let Some(h) = self.live.get_mut(&id) {
                h.groups = h.groups.saturating_sub(1);
                if h.groups == 0 && !h.task {
                    self.live.remove(&id);
                }
            }
        }

        /// The last id handed out round the circle (`ns_last_pid`): one
        /// below the cursor.
        pub(super) fn last(&self) -> u32 {
            if self.next == self.floor {
                // The cursor came round (or never moved): what was last given
                // is the top of the circle, or nothing yet.
                if self.live.keys().next_back() == Some(&(self.ceil - 1)) {
                    return self.ceil - 1;
                }
                return self.floor - 1;
            }
            self.next - 1
        }

        /// Make `last` the one the next search starts after (a write of
        /// `ns_last_pid`: `idr_set_cursor(&ns->idr, last + 1)`). A number
        /// below the pool starts the search at its floor; one at or past its
        /// top, round at the floor again.
        pub(super) fn set_last(&mut self, last: u32) {
            let next = last.saturating_add(1);
            self.next = if next < self.floor || next >= self.ceil {
                self.floor
            } else {
                next
            };
        }

        #[cfg(test)]
        pub(super) fn holds(&self, id: u32) -> Option<Holds> {
            self.live.get(&id).copied()
        }

        /// Move the ceiling (`kernel.pid_max`). Ids already worn above it
        /// stay worn until they are let go; new ones come from under it.
        pub(super) fn set_ceil(&mut self, ceil: u32) {
            self.ceil = ceil.max(self.floor + 1);
            if self.next >= self.ceil {
                self.next = self.floor;
            }
        }
    }

    static POOL: Mutex<Pool> = Mutex::new(Pool::new(FLOOR as u32, CEIL as u32));

    /// What `kernel.pid_max` was last set to (`CEIL` until then).
    static PID_MAX: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(CEIL as u32);

    /// `kernel.pid_max`.
    pub fn pid_max() -> u32 {
        PID_MAX.load(core::sync::atomic::Ordering::Relaxed)
    }

    /// Set `kernel.pid_max` to `max`, which must be in Linux's range
    /// (`RESERVED_PIDS + 1` = 301 to `PID_MAX_LIMIT` = 4194304, `false`
    /// otherwise). The pooled ids start at [`FLOOR`], below which the fixed
    /// ids live, so the pool keeps at least [`MIN_POOLED`] numbers however
    /// low the ceiling is set: a `pid_max` of 301 is read back as written,
    /// and processes keep starting.
    pub fn set_pid_max(max: u32) -> bool {
        if !(301..=CEIL as u32).contains(&max) {
            return false;
        }
        PID_MAX.store(max, core::sync::atomic::Ordering::Relaxed);
        POOL.lock().set_ceil(max.max(FLOOR as u32 + MIN_POOLED));
        true
    }

    /// The fewest numbers the pool keeps for itself whatever `pid_max` says.
    pub(super) const MIN_POOLED: u32 = 1024;

    /// A pooled pid, or `None` when over 4M processes/threads are alive at
    /// once (the caller falls back to a high monotonic id rather than fail).
    pub(super) fn alloc() -> Option<u64> {
        POOL.lock().alloc().map(u64::from)
    }

    pub(super) fn claim(id: u64) -> bool {
        id < CEIL && POOL.lock().claim(id as u32)
    }

    pub(super) fn release(id: u64) {
        debug_assert!((FLOOR..CEIL).contains(&id));
        POOL.lock().release(id as u32);
    }

    pub(super) fn hold_group(id: u64) -> bool {
        (FLOOR..CEIL).contains(&id) && POOL.lock().hold_group(id as u32)
    }

    pub(super) fn unhold_group(id: u64) {
        if (FLOOR..CEIL).contains(&id) {
            POOL.lock().unhold_group(id as u32);
        }
    }

    pub(super) fn is_held(id: u64) -> bool {
        id < CEIL && POOL.lock().live.contains_key(&(id as u32))
    }

    pub(super) fn last() -> u64 {
        POOL.lock().last().into()
    }

    pub(super) fn set_last(last: u64) {
        POOL.lock().set_last(last.min(u32::MAX as u64) as u32);
    }
}

/// The pids of the machine's PID namespace, as Linux's pid table sees them.
///
/// A process's pid is its KoID, drawn from the pool ([`KObjectBase::with_name_pooled`]),
/// and the number goes back to the pool when Linux's `release_task()` would
/// free it -- when the process is reaped, and has left its job -- rather
/// than when the last `Arc` of its object drops: a pidfd, an open
/// `/proc/<pid>` or anything else that keeps the dead object does not keep
/// its number ([`KObjectBase::release_pooled_id`]).
pub mod pid_numbers {
    use super::{pid_pool, KoID};

    /// `/proc/sys/kernel/ns_last_pid` of the machine's namespace: the last
    /// pid handed out.
    pub fn last() -> KoID {
        pid_pool::last()
    }

    /// Writing `/proc/sys/kernel/ns_last_pid`: the next pid is the first one
    /// free after `last`.
    pub fn set_last(last: KoID) {
        pid_pool::set_last(last)
    }

    /// One more process has `pid` as its process group or session
    /// (`attach_pid(PIDTYPE_PGID)`): the number stays out of the pool until
    /// [`unhold_group`]. `false`, and nothing kept, for a number that is not
    /// the pool's or that nobody holds.
    pub fn hold_group(pid: KoID) -> bool {
        pid_pool::hold_group(pid)
    }

    /// The other half of a [`hold_group`] that answered `true`.
    pub fn unhold_group(pid: KoID) {
        pid_pool::unhold_group(pid)
    }

    /// Whether `pid` is somebody's now (a task's, a group's or a session's).
    pub fn is_held(pid: KoID) -> bool {
        pid_pool::is_held(pid)
    }
}

pub use pid_pool::{pid_max, set_pid_max};

impl Drop for KObjectBase {
    fn drop(&mut self) {
        if *self.pooled.get_mut() {
            pid_pool::release(self.id);
        }
    }
}

/// Live signal callbacks one object may hold before a new one is refused.
///
/// Zircon has no such limit, and a program can legitimately park thousands of
/// waiters on one object: `RseqTest.ManyConcurrent` blocks 2048 threads in
/// `zx_object_wait_one` on a single event, and at 1024 the 1025th was
/// "refused -- whoever registered it will never be woken", so the test hung
/// for the whole harness timeout. The dead ones are swept before the count
/// is believed (see `add_signal_callback`), so this only bounds LIVE
/// waiters, and a boxed closure is a few dozen bytes: 65536 of them is a
/// couple of megabytes on an object that is clearly being leaned on.
const MAX_SIGNAL_CALLBACKS: usize = 1 << 16;

/// The mutable part of `KObjectBase`.
#[derive(Default)]
struct KObjectBaseInner {
    name: String,
    signal: Signal,
    signal_callbacks: Vec<Observer>,
    /// The length of `signal_callbacks` at which `add_observer` next sweeps
    /// out the dead: twice what was left alive by the last sweep, so the
    /// sweeps cost O(1) a registration and the dead never outnumber the
    /// living by much. 0 is [`FIRST_CALLBACK_SWEEP`].
    sweep_at: usize,
}

/// The length of a callback list at which its first sweep happens.
const FIRST_CALLBACK_SWEEP: usize = 64;

/// What an object tells of a change of its signals: a callback somebody
/// boxed, or the waiter of one [`wait_signal`](KernelObject::wait_signal).
///
/// The waiter has a variant of its own because it is what nearly every
/// entry is: each sleep of a thread on a channel, a port or a card is one,
/// and as a boxed closure it was a second allocation, and a second free,
/// for every one of them.
enum Observer {
    Callback(SignalHandler),
    Waiter(Signal, alloc::sync::Weak<SignalWaiter>),
}

impl Observer {
    /// Tell it the signals are `signal` now: whether it is done with, and
    /// never to be told again.
    fn told(&self, signal: Signal) -> bool {
        match self {
            Observer::Callback(callback) => callback(signal),
            Observer::Waiter(wanted, waiter) => SignalWaiter::told(waiter, *wanted, signal),
        }
    }
}

/// The cell one [`wait_signal`](KernelObject::wait_signal) shares with the
/// object it waits on: the waker of whoever waits, and whether the object
/// has it on its list.
pub struct SignalWaiter {
    registered: AtomicBool,
    waker: Mutex<Option<core::task::Waker>>,
}

/// Waiters let go of whole, kept to be taken again: every sleep of a
/// thread on a FIFO, a channel or a port takes one, and with the two sides
/// of a served disk's request sleeping once each, two allocations and two
/// frees a request were these. Few slots: the sleeps in a row on one CPU
/// are what they are for.
static SPARE_WAITERS: [AtomicPtr<SignalWaiter>; 4] =
    [const { AtomicPtr::new(core::ptr::null_mut()) }; 4];

impl SignalWaiter {
    #[allow(unsafe_code)]
    fn new() -> Arc<Self> {
        for slot in &SPARE_WAITERS {
            if slot.load(Ordering::Relaxed).is_null() {
                continue;
            }
            let kept = slot.swap(core::ptr::null_mut(), Ordering::Acquire);
            if !kept.is_null() {
                // SAFETY: put there by `keep` from `Arc::into_raw`, and
                // taken out once, by this swap.
                return unsafe { Arc::from_raw(kept) };
            }
        }
        Arc::new(SignalWaiter {
            registered: AtomicBool::new(false),
            waker: Mutex::new(None),
        })
    }

    /// The wait that held `this` is over: keep it for the next one if
    /// nothing else can still reach it. An object's list holds only `Weak`s,
    /// and none can be made again without a strong one, so with this the
    /// only `Arc` and no `Weak` left, nobody will ever tell it anything.
    #[allow(unsafe_code)]
    fn keep(mut this: Arc<Self>) {
        // Only ours: exactly the case where nothing can reach it, and its
        // lock need not be taken to empty it.
        let Some(waiter) = Arc::get_mut(&mut this) else {
            return;
        };
        *waiter.registered.get_mut() = false;
        drop(waiter.waker.get_mut().take());
        let raw = Arc::into_raw(this) as *mut SignalWaiter;
        for slot in &SPARE_WAITERS {
            if slot
                .compare_exchange(
                    core::ptr::null_mut(),
                    raw,
                    Ordering::Release,
                    Ordering::Relaxed,
                )
                .is_ok()
            {
                return;
            }
        }
        // SAFETY: `raw` is the `into_raw` above, given to no slot.
        drop(unsafe { Arc::from_raw(raw) });
    }

    /// What an object does with the waiter on its list when its signals
    /// become `now`: `true` when the entry is done with, because the wait
    /// is gone or because it was woken for one of `wanted`.
    fn told(waiter: &alloc::sync::Weak<SignalWaiter>, wanted: Signal, now: Signal) -> bool {
        let Some(waiter) = waiter.upgrade() else {
            return true;
        };
        if (now & wanted).is_empty() {
            return false;
        }
        // A competing waiter/cancel may consume the signal before the next
        // poll. Allow that poll to rearm.
        waiter.registered.store(false, Ordering::Release);
        if let Some(waker) = waiter.waker.lock().take() {
            waker.wake();
        }
        true
    }
}

impl Default for KObjectBase {
    fn default() -> Self {
        KObjectBase {
            id: Self::new_koid(),
            pooled: AtomicBool::new(false),
            inner: Default::default(),
            signal_now: AtomicU32::new(0),
            handles: Default::default(),
        }
    }
}

impl KObjectBase {
    /// Create a new kernel object base.
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a kernel object base with initial `signal`.
    pub fn with_signal(signal: Signal) -> Self {
        KObjectBase::with(Default::default(), signal)
    }

    /// Create a kernel object base with `name`.
    pub fn with_name(name: &str) -> Self {
        KObjectBase::with(name, Default::default())
    }

    /// Create a kernel object base with both signal and name
    pub fn with(name: &str, signal: Signal) -> Self {
        let base = KObjectBase {
            id: Self::new_koid(),
            pooled: AtomicBool::new(false),
            inner: Mutex::new(KObjectBaseInner {
                name: String::from(name),
                signal,
                ..Default::default()
            }),
            signal_now: AtomicU32::new(signal.bits()),
            handles: Default::default(),
        };
        watch_name_if_requested(&base.inner.lock().name);
        base
    }

    /// Create a kernel object with a fixed KoID (e.g. Linux PID 1 for init).
    pub fn with_id(id: KoID, name: &str, signal: Signal) -> Self {
        KObjectBase {
            id,
            pooled: AtomicBool::new(false),
            inner: Mutex::new(KObjectBaseInner {
                name: String::from(name),
                signal,
                ..Default::default()
            }),
            signal_now: AtomicU32::new(signal.bits()),
            handles: Default::default(),
        }
    }

    /// Create a kernel object base whose id is a Linux pid/tid, of the pool.
    ///
    /// Only `Process` and `Thread` use this: their ids are the pids/tids
    /// userspace sees, so they must stay small (< `pid_max`) and be reused
    /// once the count has come round — Linux semantics. Every other object keeps a monotonic
    /// id ≥ 2^32 that can never collide with a pid.
    pub fn with_name_pooled(name: &str) -> Self {
        if let Some(id) = pid_pool::alloc() {
            let base = KObjectBase {
                id,
                pooled: AtomicBool::new(true),
                inner: Mutex::new(KObjectBaseInner {
                    name: String::from(name),
                    ..Default::default()
                }),
                signal_now: AtomicU32::new(0),
                handles: Default::default(),
            };
            watch_name_if_requested(&base.inner.lock().name);
            return base;
        }
        // Over 4M live processes/threads — practically unreachable, but a
        // process with a big (non-pid_t) id beats failing the spawn.
        log::error!("[pid] pool exhausted (>4M live tasks); falling back to a high monotonic id");
        Self::with_name(name)
    }

    /// Give the pooled id back now rather than when this object drops
    /// (Linux's `release_task()` freeing the pid of a reaped process while
    /// pidfds and open `/proc/<pid>` directories still keep the task). Once:
    /// the drop then gives nothing back, so a number handed out again in
    /// between is never freed from under its new owner. Nothing for an id
    /// that is not the pool's.
    pub fn release_pooled_id(&self) {
        if self.pooled.swap(false, Ordering::AcqRel) {
            pid_pool::release(self.id);
        }
    }

    /// Whether this object's id is still its own in the pid pool: `false`
    /// for a fixed or plain id, and once [`Self::release_pooled_id`] ran.
    pub fn wears_pooled_id(&self) -> bool {
        self.pooled.load(Ordering::Acquire)
    }

    /// [`Self::with_name_pooled`] for the pid `id` itself, as `clone3`'s
    /// `set_tid` asks: `None` when somebody wears it. One below the pool
    /// (the fixed ids' range) is not the pool's to give, and is given as a
    /// fixed id: the caller has made sure nobody wears it.
    pub fn with_name_pooled_at(name: &str, id: KoID) -> Option<Self> {
        if id < pid_pool::FLOOR {
            return Some(Self::with_id(id, name, Signal::empty()));
        }
        if !pid_pool::claim(id) {
            return None;
        }
        let base = KObjectBase {
            id,
            pooled: AtomicBool::new(true),
            inner: Mutex::new(KObjectBaseInner {
                name: String::from(name),
                ..Default::default()
            }),
            signal_now: AtomicU32::new(0),
            handles: Default::default(),
        };
        watch_name_if_requested(&base.inner.lock().name);
        Some(base)
    }

    /// Generate a new KoID.
    ///
    /// Starts at 2^32: ids of plain kernel objects (VMOs, handles, channels,
    /// timers — allocated by the hundreds per process spawn) live strictly
    /// above the pid space, so object churn can never push a value that
    /// userspace treats as a `pid_t` past any limit. At 2^32..2^64 there is
    /// headroom for millions of years of allocation.
    ///
    /// Public for what needs a number from the same space without being a
    /// kernel object: a pipe's inode number, which sits next to the ids that
    /// sockets and the other anonymous descriptors report as theirs.
    pub fn new_koid() -> KoID {
        static KOID: AtomicU64 = AtomicU64::new(1 << 32);
        KOID.fetch_add(1, Ordering::SeqCst)
    }

    /// Get object's name.
    ///
    /// Never blocks on a lock this CPU already holds. `signal_change` keeps
    /// `inner` locked while it invokes the callbacks, so a callback — or
    /// anything it reaches, such as file teardown on `PROCESS_TERMINATED` —
    /// that asks this same object for its name would spin forever with
    /// interrupts off. The detector named it with holder and waiter on the
    /// same line:
    ///
    /// ```text
    /// cpu=3 at zircon-object/src/object/mod.rs:387
    /// HOLDER cpu=3 at zircon-object/src/object/mod.rs:387
    /// ```
    ///
    /// [`Self::try_name`] exists for callers that can handle the absence, and
    /// the known call sites use it. This is the backstop for the ones that
    /// cannot: a placeholder in a diagnostic is a blemish, a wedged CPU is the
    /// machine.
    pub fn name(&self) -> String {
        if self.inner.held_by_current_cpu() {
            return String::from("<name: object lock held by this CPU>");
        }
        self.inner.lock().name.clone()
    }

    /// Get object's name without waiting for the object lock: `None` when
    /// it is held. For diagnostics that may run INSIDE a signal callback:
    /// `signal_change` keeps `inner` locked while it invokes the callbacks,
    /// so a callback (or anything it calls, such as file teardown on
    /// PROCESS_TERMINATED) that asks this same object for its `name()`
    /// spins on a lock its own CPU holds. Observed as the process-exit path
    /// deadlocking in the `[signal] SIGHUP` trace of a pty master dropped by
    /// the exiting process's own termination callback.
    pub fn try_name(&self) -> Option<String> {
        self.inner.try_lock().map(|inner| inner.name.clone())
    }

    /// Set object's name.
    pub fn set_name(&self, name: &str) {
        let mut inner = self.inner.lock();
        inner.name = String::from(name);
        watch_name_if_requested(&inner.name);
    }

    /// Get the signal status.
    pub fn signal(&self) -> Signal {
        Signal::from_bits_truncate(self.signal_now.load(Ordering::Acquire))
    }

    /// Count one more live [`Handle`] to this object.
    pub fn handle_opened(&self) {
        self.handles.lock().count += 1;
    }

    /// Count one fewer live [`Handle`], and, if that was the last one, tell
    /// everybody who asked.
    ///
    /// The senders go off **after** the census lock is let go: sending on a
    /// `oneshot` wakes the waiting task, and waking runs the executor's own
    /// code, which has no business running under one of this object's locks.
    pub fn handle_closed(&self) {
        let waiters = {
            let mut census = self.handles.lock();
            census.count = census.count.saturating_sub(1);
            if census.count == 0 {
                core::mem::take(&mut census.on_lost)
            } else {
                Vec::new()
            }
        };
        for sender in waiters {
            let _ = sender.send(());
        }
    }

    /// A handle to this object has been put into a handle table it did not
    /// come from: it was transferred and has now been delivered.
    ///
    /// The count does not change -- a handle in flight was always live -- but
    /// the handle a parked call was made on is now somebody else's handle
    /// value, so the call can never be completed by the caller that made it,
    /// and the tokens go off.
    pub fn handle_rehomed(&self) {
        let waiters = core::mem::take(&mut self.handles.lock().on_lost);
        for sender in waiters {
            let _ = sender.send(());
        }
    }

    /// A token that fires when the handle a wait was made on is gone for good:
    /// when the last [`Handle`] to this object is closed, or when a
    /// transferred handle is delivered into another handle table.
    ///
    /// The first half is Zircon's `Dispatcher::on_zero_handles`, and it is
    /// what `zx_channel_call` documents: the call ends with `ZX_ERR_CANCELED`
    /// when the channel it was made on is closed.
    ///
    /// The second half is this kernel's answer to a case Zircon leaves
    /// **undefined** (`TODO(ZX-4233)`: transferring a channel with a pending
    /// call "does not interrupt the pending calls"). Cancelling on the
    /// `zx_channel_write` that takes the handle away makes the thread's state
    /// right after that write a race -- measured as a coin flip inside one
    /// millisecond -- so the cancel waits for the delivery instead. Between
    /// the write and the read the call is still parked, which is what
    /// `ChannelInternalTest.TransferChannelWithPendingCall` looks at, and the
    /// delivery is what releases it: that test never closes the handle it
    /// transfers, so a close is not available to end it.
    ///
    /// A census that is already at zero answers a token that has fired, so a
    /// caller that looks the object up and then asks cannot be left waiting
    /// on a count that will never move again.
    pub fn on_handle_lost(&self) -> OneshotReceiver<()> {
        let (sender, receiver) = oneshot::channel();
        let mut census = self.handles.lock();
        if census.count == 0 {
            drop(census);
            let _ = sender.send(());
        } else {
            // Every `zx_channel_call` asks for a token and most calls end
            // long before the handle does, dropping the receiver: without
            // this sweep a long-lived channel kept one dead sender per call
            // it ever made, for as long as it had a handle.
            if census.on_lost.len() >= census.sweep_at.max(FIRST_ON_LOST_SWEEP) {
                census.on_lost.retain(|sender| !sender.is_canceled());
                census.sweep_at = (2 * census.on_lost.len()).max(FIRST_ON_LOST_SWEEP);
            }
            census.on_lost.push(sender);
        }
        receiver
    }

    /// How many live [`Handle`]s refer to this object. For tests and
    /// diagnostics.
    pub fn handle_count(&self) -> usize {
        self.handles.lock().count
    }

    /// How many `on_handle_lost` senders the census holds. For tests.
    #[cfg(test)]
    pub(crate) fn on_lost_len(&self) -> usize {
        self.handles.lock().on_lost.len()
    }

    /// Change signal status: first `clear` then `set` indicated bits.
    ///
    /// All signal callbacks will be called.
    pub fn signal_change(&self, clear: Signal, set: Signal) {
        self.signal_change_unless(clear, set, Signal::empty())
    }

    /// Change signal status, unless any bit of `unless` is asserted right now.
    ///
    /// The look and the change are one step, under one hold of the lock. A
    /// caller that reads [`Self::signal`], decides, and then calls
    /// [`Self::signal_change`] has taken the lock twice, and another thread
    /// can change the very bit the decision rested on in between -- which is
    /// how `Socket::read` came to re-assert `WRITABLE` on an endpoint whose
    /// write had just been shut down.
    ///
    /// All signal callbacks will be called, unless nothing changed.
    pub fn signal_change_unless(&self, clear: Signal, set: Signal, unless: Signal) {
        // A change that changes nothing, as most are (a FIFO written to
        // that was already readable): no lock. Taking it would order this
        // after a change under way, which is an order the two could have
        // come in anyway.
        let now = self.signal();
        if now.intersects(unless) || (now - clear) | set == now {
            return;
        }
        let mut inner = self.inner.lock();
        if inner.signal.intersects(unless) {
            return;
        }
        let old_signal = inner.signal;
        inner.signal.remove(clear);
        inner.signal.insert(set);
        let new_signal = inner.signal;
        if new_signal == old_signal {
            return;
        }
        self.signal_now.store(new_signal.bits(), Ordering::Release);
        // Zircon visits the most recently registered observers first.
        inner.signal_callbacks.reverse();
        inner.signal_callbacks.retain(|f| !f.told(new_signal));
        inner.signal_callbacks.reverse();
    }

    /// Assert `signal`.
    pub fn signal_set(&self, signal: Signal) {
        self.signal_change(Signal::empty(), signal);
    }

    /// Deassert `signal`.
    pub fn signal_clear(&self, signal: Signal) {
        self.signal_change(signal, Signal::empty());
    }

    /// Add `callback` for signal status changes.
    ///
    /// The `callback` is a function of `Fn(Signal) -> bool`.
    /// It returns a bool indicating whether the handle process is over.
    /// If true, the function will never be called again.
    pub fn add_signal_callback(&self, callback: SignalHandler) {
        self.add_observer(Observer::Callback(callback));
    }

    /// [`KernelObject::add_signal_waiter`]: the waiter itself goes on the
    /// list, with nothing boxed around it.
    pub fn add_signal_waiter(&self, signal: Signal, waiter: &Arc<SignalWaiter>) {
        self.add_observer(Observer::Waiter(signal, Arc::downgrade(waiter)));
    }

    fn add_observer(&self, callback: Observer) {
        let mut inner = self.inner.lock();
        // Check the callback immediately, in case that a signal arrives just before the call of
        // `add_signal_callback` (since lock is acquired inside it) and the callback is not triggered
        // in time.
        if !callback.told(inner.signal) {
            // The dead pile up on an object whose signals never change: a
            // cancelled `zx_object_wait_async`, the losers of every
            // `wait_signal_many`. They used to stay until the list reached
            // `MAX_SIGNAL_CALLBACKS`, megabytes of them, swept in one O(n)
            // pass with interrupts off. Sweeping each time the list doubles
            // costs the same per registration and keeps it near its live size.
            if inner.signal_callbacks.len() >= inner.sweep_at.max(FIRST_CALLBACK_SWEEP) {
                let signal = inner.signal;
                inner.signal_callbacks.retain(|f| !f.told(signal));
                inner.sweep_at = inner.signal_callbacks.len() * 2;
            }
            if inner.signal_callbacks.len() >= MAX_SIGNAL_CALLBACKS {
                // Full — but most of it is probably dead. A callback is only
                // ever retired when it is *called*, which happens on a signal
                // change, and an object can go its whole life without one
                // while waits come and go on it: `wait_signal_many` leaves a
                // callback behind on every target that did not fire, a
                // cancelled `zx_object_wait_async` leaves one behind, and a
                // dropped `wait_signal` leaves one behind. Silently refusing
                // the new one wedges whoever registered it — for a
                // `wait_signal` permanently, since its future has already
                // latched "registered" and will never ask again — so make
                // room first.
                //
                // Evaluating the list at the current signal is exactly what
                // the last `signal_change` did, and no callback in the tree
                // acts twice for the same signal, so a live one answers
                // `false` again and only the dead drop out: a dropped
                // waiter, a finished wait, a cancelled observer, a closed
                // handle, a dead port.
                let signal = inner.signal;
                inner.signal_callbacks.retain(|f| !f.told(signal));
                if inner.signal_callbacks.len() >= MAX_SIGNAL_CALLBACKS {
                    warn!(
                        "[kobject] \"{}\" holds {} live signal callbacks; refusing one more — \
                         whoever registered it will never be woken",
                        inner.name, MAX_SIGNAL_CALLBACKS
                    );
                    return;
                }
            }
            inner.signal_callbacks.push(callback);
        }
    }
}

impl dyn KernelObject {
    /// Asynchronous wait for one of `signal`.
    pub fn wait_signal(self: &Arc<Self>, signal: Signal) -> impl Future<Output = Signal> {
        #[must_use = "wait_signal does nothing unless polled/`await`-ed"]
        struct SignalFuture {
            object: Arc<dyn KernelObject>,
            signal: Signal,
            /// Made at the first poll that has to wait: a wait whose signal
            /// is there already, as a served disk's reply often is by the
            /// time its client looks, allocates nothing.
            waiter: Option<Arc<SignalWaiter>>,
        }

        impl Future for SignalFuture {
            type Output = Signal;

            fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
                let this = self.get_mut();
                let current_signal = this.object.signal();
                if !(current_signal & this.signal).is_empty() {
                    return Poll::Ready(current_signal);
                }
                let waiter = this.waiter.get_or_insert_with(SignalWaiter::new);
                *waiter.waker.lock() = Some(cx.waker().clone());
                if !waiter.registered.swap(true, Ordering::AcqRel) {
                    this.object.add_signal_waiter(this.signal, waiter);
                }
                Poll::Pending
            }
        }

        impl Drop for SignalFuture {
            fn drop(&mut self) {
                if let Some(waiter) = self.waiter.take() {
                    SignalWaiter::keep(waiter);
                }
            }
        }

        SignalFuture {
            object: self.clone(),
            signal,
            waiter: None,
        }
    }

    /// Once one of the `signal` asserted, push a packet with `key` into the `port`,
    ///
    /// It's used to implement `sys_object_wait_async`.
    #[allow(unsafe_code)]
    pub fn send_signal_to_port_async(self: &Arc<Self>, signal: Signal, port: &Arc<Port>, key: u64) {
        // The only refusal is a port watching itself, and this is never called
        // with the port as its own object.
        let _ = port.wait_async(self, (0, 0), key, signal, WaitAsyncOptions::empty(), None);
    }
}

/// Asynchronous wait signal for multiple objects.
pub fn wait_signal_many(
    targets: &[(Arc<dyn KernelObject>, Signal)],
) -> impl Future<Output = Vec<Signal>> {
    /// Shared between the future and the callbacks it leaves on its targets.
    ///
    /// Those callbacks outlive the poll that registered them and, on every
    /// target whose signal never arrives, the whole wait: a callback is only
    /// retired when it is called, and an object may have no further signal
    /// change. So neither the waker nor the answer to "am I still wanted"
    /// can live inside a callback. A waker cloned once is stale as soon as
    /// the executor hands the future a different one, and a finished wait
    /// whose callbacks keep waking a task that is gone goes on filling the
    /// object's callback list until it reaches `MAX_SIGNAL_CALLBACKS` and
    /// the object stops accepting waits from anyone.
    struct ManyWaiter {
        waker: Mutex<Option<core::task::Waker>>,
        /// Set when the wait is over but the future is still alive, so the
        /// callbacks left on the targets retire themselves. A wait that was
        /// simply dropped needs no flag: the `Weak` they hold stops
        /// upgrading the moment the future goes.
        done: AtomicBool,
    }

    #[must_use = "wait_signal_many does nothing unless polled/`await`-ed"]
    struct SignalManyFuture {
        targets: Vec<(Arc<dyn KernelObject>, Signal)>,
        waiter: Arc<ManyWaiter>,
        registered: bool,
    }

    impl SignalManyFuture {
        fn happened(&self, current_signals: &[Signal]) -> bool {
            self.targets
                .iter()
                .zip(current_signals)
                .any(|(&(_, desired), &current)| !(current & desired).is_empty())
        }
    }

    impl Future for SignalManyFuture {
        type Output = Vec<Signal>;

        fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            let current_signals: Vec<_> =
                self.targets.iter().map(|(obj, _)| obj.signal()).collect();
            if self.happened(&current_signals) {
                self.waiter.done.store(true, Ordering::Release);
                return Poll::Ready(current_signals);
            }
            // On every poll, not only the first: a later poll may carry a
            // different waker (a `select!` arm re-armed, a task moved), and
            // the callbacks below are the only thing that will ever wake
            // this future again.
            *self.waiter.waker.lock() = Some(cx.waker().clone());
            if !self.registered {
                for (object, signal) in self.targets.iter() {
                    object.add_signal_callback(Box::new({
                        let signal = *signal;
                        let waiter = Arc::downgrade(&self.waiter);
                        move |s| {
                            let Some(waiter) = waiter.upgrade() else {
                                return true;
                            };
                            if waiter.done.load(Ordering::Acquire) {
                                return true;
                            }
                            if (s & signal).is_empty() {
                                return false;
                            }
                            if let Some(waker) = waiter.waker.lock().take() {
                                waker.wake();
                            }
                            // Stay registered: the signal may be consumed
                            // again before the poll this just asked for, and
                            // this is the only callback the wait has on this
                            // target — retiring it here would leave the
                            // target mute for the rest of the wait.
                            false
                        }
                    }));
                }
                self.registered = true;
            }
            Poll::Pending
        }
    }

    SignalManyFuture {
        targets: Vec::from(targets),
        waiter: Arc::new(ManyWaiter {
            waker: Mutex::new(None),
            done: AtomicBool::new(false),
        }),
        registered: false,
    }
}

/// Macro to auto implement `KernelObject` trait.
#[macro_export]
macro_rules! impl_kobject {
    ($class:ident $( $fn:tt )*) => {
        impl $crate::object::KernelObject for $class {
            fn id(&self) -> KoID {
                self.base.id
            }
            fn type_name(&self) -> &str {
                stringify!($class)
            }
            fn name(&self) -> alloc::string::String {
                self.base.name()
            }
            fn try_name(&self) -> Option<alloc::string::String> {
                self.base.try_name()
            }
            fn set_name(&self, name: &str){
                self.base.set_name(name)
            }
            fn signal(&self) -> Signal {
                self.base.signal()
            }
            fn signal_set(&self, signal: Signal) {
                self.base.signal_set(signal);
            }
            fn signal_clear(&self, signal: Signal) {
                self.base.signal_clear(signal);
            }
            fn signal_change(&self, clear: Signal, set: Signal) {
                self.base.signal_change(clear, set);
            }
            fn add_signal_callback(&self, callback: $crate::object::SignalHandler) {
                self.base.add_signal_callback(callback);
            }
            fn add_signal_waiter(
                &self,
                signal: $crate::object::Signal,
                waiter: &alloc::sync::Arc<$crate::object::SignalWaiter>,
            ) {
                self.base.add_signal_waiter(signal, waiter);
            }
            fn handle_opened(&self) {
                self.base.handle_opened();
            }
            fn handle_closed(&self) {
                self.base.handle_closed();
            }
            fn handle_rehomed(&self) {
                self.base.handle_rehomed();
            }
            fn on_handle_lost(
                &self,
            ) -> Option<futures::channel::oneshot::Receiver<()>> {
                Some(self.base.on_handle_lost())
            }
            fn handle_count(&self) -> usize {
                self.base.handle_count()
            }
            $( $fn )*
        }
        impl core::fmt::Debug for $class {
            fn fmt(
                &self,
                f: &mut core::fmt::Formatter<'_>,
            ) -> core::result::Result<(), core::fmt::Error> {
                use $crate::object::KernelObject;
                f.debug_tuple(&stringify!($class))
                    .field(&self.id())
                    .field(&self.name())
                    .finish()
            }
        }
    };
}

/// Define a pair of kcounter (create, destroy),
/// and a helper struct `CountHelper` which increases the counter on construction and drop.
#[macro_export]
macro_rules! define_count_helper {
    ($class:ident) => {
        struct CountHelper(());
        impl CountHelper {
            fn new() -> Self {
                $crate::kcounter!(CREATE_COUNT, concat!(stringify!($class), ".create"));
                CREATE_COUNT.add(1);
                CountHelper(())
            }
        }
        impl Drop for CountHelper {
            fn drop(&mut self) {
                $crate::kcounter!(DESTROY_COUNT, concat!(stringify!($class), ".destroy"));
                DESTROY_COUNT.add(1);
            }
        }
    };
}

/// The type of kernel object ID.
pub type KoID = u64;

/// The type of kernel object signal handler.
pub type SignalHandler = Box<dyn Fn(Signal) -> bool + Send>;

/// Empty kernel object. Just for test.
pub struct DummyObject {
    base: KObjectBase,
}

impl_kobject!(DummyObject);

impl DummyObject {
    /// Create a new `DummyObject`.
    pub fn new() -> Arc<Self> {
        Arc::new(DummyObject {
            base: KObjectBase::new(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_std::sync::Barrier;
    use std::time::Duration;

    /// A waker that only counts. The waits in this module are measured by
    /// hand rather than `await`-ed: a test that `await`s the wake it is
    /// checking for hangs when the wake goes missing, which is the one
    /// answer a test must never give.
    struct Counter(AtomicUsize);

    impl Counter {
        fn new() -> Arc<Self> {
            Arc::new(Counter(AtomicUsize::new(0)))
        }

        fn count(&self) -> usize {
            self.0.load(Ordering::SeqCst)
        }
    }

    impl futures::task::ArcWake for Counter {
        fn wake_by_ref(arc_self: &Arc<Self>) {
            arc_self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// How many signal callbacks the object is still holding.
    fn callbacks(object: &DummyObject) -> usize {
        object.base.inner.lock().signal_callbacks.len()
    }

    fn two_dummies() -> (Arc<DummyObject>, Arc<DummyObject>) {
        (DummyObject::new(), DummyObject::new())
    }

    #[test]
    /// A caller that reads the signal word, decides, and then changes it has
    /// taken the lock twice, and the bit it decided on can move in between.
    /// `signal_change_unless` folds the two into one hold.
    fn a_conditional_signal_change_looks_and_changes_under_one_lock() {
        let object = DummyObject::new();
        let seen = Arc::new(AtomicUsize::new(0));
        let counted = seen.clone();
        let watched: Arc<dyn KernelObject> = object.clone();
        watched.add_signal_callback(Box::new(move |_| {
            counted.fetch_add(1, Ordering::SeqCst);
            false
        }));
        // `add_signal_callback` calls the callback once on the way in.
        let baseline = seen.load(Ordering::SeqCst);

        // The forbidding bit is absent, so this is an ordinary change.
        object
            .base
            .signal_change_unless(Signal::empty(), Signal::READABLE, Signal::WRITABLE);
        assert!(object.base.signal().contains(Signal::READABLE));
        assert_eq!(seen.load(Ordering::SeqCst), baseline + 1);

        // Assert the bit that forbids it, and the same call does nothing at
        // all -- not the change, and not the callbacks either.
        object.base.signal_set(Signal::WRITABLE);
        object.base.signal_clear(Signal::READABLE);
        let before = seen.load(Ordering::SeqCst);
        object
            .base
            .signal_change_unless(Signal::empty(), Signal::READABLE, Signal::WRITABLE);
        assert!(!object.base.signal().contains(Signal::READABLE));
        assert_eq!(seen.load(Ordering::SeqCst), before, "no callback ran");
    }

    fn targets(a: &Arc<DummyObject>, b: &Arc<DummyObject>) -> [(Arc<dyn KernelObject>, Signal); 2] {
        [
            (a.clone() as Arc<dyn KernelObject>, Signal::READABLE),
            (b.clone() as Arc<dyn KernelObject>, Signal::WRITABLE),
        ]
    }

    #[test]
    fn a_name_asked_for_while_the_object_lock_is_held_does_not_wait_for_it() {
        let base = KObjectBase::with_name("lockholder");
        let held = base.inner.lock();
        // `signal_change` keeps `inner` locked while it runs the callbacks,
        // so a callback that asks this object for its name arrives here with
        // the lock already held by its own CPU. `try_name` is the answer for
        // the callers that can do without one.
        assert_eq!(base.try_name(), None);
        drop(held);
        assert_eq!(base.try_name().as_deref(), Some("lockholder"));
        assert_eq!(base.name(), "lockholder");
        // `name()`'s own backstop — the `<name: ...>` placeholder for when
        // `held_by_current_cpu()` says this CPU is the holder — cannot be
        // reached from here: a hosted build has no "this CPU", so
        // `kernel_sync::HeldByCurrentCpu` is a constant `false` there and
        // asking for the name under the guard above spins forever instead
        // of answering. That half is covered on bare metal only.
    }

    #[test]
    fn the_default_try_name_gives_up_rather_than_reach_for_the_lock() {
        struct Handrolled(KObjectBase);

        impl core::fmt::Debug for Handrolled {
            fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                f.write_str("Handrolled")
            }
        }

        impl KernelObject for Handrolled {
            fn id(&self) -> KoID {
                self.0.id
            }
            fn type_name(&self) -> &str {
                "Handrolled"
            }
            fn name(&self) -> String {
                self.0.name()
            }
            fn set_name(&self, name: &str) {
                self.0.set_name(name)
            }
            fn signal(&self) -> Signal {
                self.0.signal()
            }
            fn signal_set(&self, signal: Signal) {
                self.0.signal_set(signal)
            }
            fn signal_clear(&self, signal: Signal) {
                self.0.signal_clear(signal)
            }
            fn signal_change(&self, clear: Signal, set: Signal) {
                self.0.signal_change(clear, set)
            }
            fn add_signal_callback(&self, callback: SignalHandler) {
                self.0.add_signal_callback(callback)
            }
        }

        let object = Handrolled(KObjectBase::with_name("handrolled"));
        assert_eq!(object.name(), "handrolled");
        // Not the name: an object that did not go through `impl_kobject!`
        // has not said its `name()` is safe to call from inside a signal
        // callback, and falling back to it would put the self-deadlock
        // `try_name` exists to avoid right back on that path.
        assert_eq!(object.try_name(), None);

        // And a wait on it goes by the callback every object takes: it has
        // no list of its own for the waiter of a `wait_signal`.
        let object = Arc::new(object);
        let waiter = object.clone() as Arc<dyn KernelObject>;
        let counter = Counter::new();
        let waker = futures::task::waker(counter.clone());
        let mut cx = Context::from_waker(&waker);
        let future = waiter.wait_signal(Signal::READABLE);
        futures::pin_mut!(future);
        assert!(future.as_mut().poll(&mut cx).is_pending());
        assert_eq!(object.0.inner.lock().signal_callbacks.len(), 1);
        object.signal_set(Signal::WRITABLE);
        assert_eq!(counter.count(), 0, "not the signal it waits for");
        object.signal_set(Signal::READABLE);
        assert_eq!(counter.count(), 1);
        assert_eq!(object.0.inner.lock().signal_callbacks.len(), 0);
        assert!(future.as_mut().poll(&mut cx).is_ready());
    }

    /// The waiter of a `wait_signal` is on the object's list as itself:
    /// woken once for the signal it waits for, taken off the list by that,
    /// and put back by a poll that finds the signal gone again.
    #[test]
    fn a_wait_is_woken_once_and_can_wait_again() {
        let object = DummyObject::new();
        let waiter = object.clone() as Arc<dyn KernelObject>;
        let counter = Counter::new();
        let waker = futures::task::waker(counter.clone());
        let mut cx = Context::from_waker(&waker);
        let future = waiter.wait_signal(Signal::READABLE);
        futures::pin_mut!(future);
        assert!(future.as_mut().poll(&mut cx).is_pending());
        assert!(future.as_mut().poll(&mut cx).is_pending());
        assert_eq!(callbacks(&object), 1, "polled twice, listed once");

        object.signal_set(Signal::WRITABLE);
        assert_eq!(counter.count(), 0);
        assert_eq!(callbacks(&object), 1);
        object.signal_set(Signal::READABLE);
        assert_eq!(counter.count(), 1);
        assert_eq!(callbacks(&object), 0);

        // Somebody else took it before this wait was polled.
        object.signal_clear(Signal::READABLE);
        assert!(future.as_mut().poll(&mut cx).is_pending());
        assert_eq!(callbacks(&object), 1);
        object.signal_set(Signal::READABLE);
        assert_eq!(counter.count(), 2);
        assert!(future.as_mut().poll(&mut cx).is_ready());
    }

    #[test]
    fn a_signal_change_that_nets_to_nothing_calls_nobody() {
        let object = DummyObject::new();
        let calls = Arc::new(AtomicUsize::new(0));
        object.signal_set(Signal::READABLE);
        object.add_signal_callback(Box::new({
            let calls = calls.clone();
            move |_| {
                calls.fetch_add(1, Ordering::SeqCst);
                false
            }
        }));
        // Registering evaluates it once, against the signal as it stands.
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        object.signal_set(Signal::READABLE);
        object.signal_clear(Signal::WRITABLE);
        // Cleared and set again in the one call: the bit never left, so
        // there is no edge to report.
        object.signal_change(Signal::READABLE, Signal::READABLE);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        object.signal_set(Signal::WRITABLE);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_signal_change_clears_before_it_sets() {
        let object = DummyObject::new();
        object.signal_set(Signal::READABLE | Signal::USER_SIGNAL_0);
        // WRITABLE is named on both sides of the same call: the set wins,
        // and a bit named on neither side is left alone.
        object.signal_change(Signal::READABLE | Signal::WRITABLE, Signal::WRITABLE);
        assert_eq!(object.signal(), Signal::WRITABLE | Signal::USER_SIGNAL_0);
    }

    #[test]
    fn callbacks_are_visited_newest_first_and_keep_their_order() {
        let object = DummyObject::new();
        let order = Arc::new(Mutex::new(Vec::new()));
        for i in 0..3 {
            object.add_signal_callback(Box::new({
                let order = order.clone();
                move |_| {
                    order.lock().push(i);
                    false
                }
            }));
        }
        order.lock().clear();
        object.signal_set(Signal::READABLE);
        // Zircon visits the most recently registered observer first.
        assert_eq!(*order.lock(), [2, 1, 0]);
        order.lock().clear();
        // And the list is put back the way it was, so the next change is not
        // served in the opposite order.
        object.signal_set(Signal::WRITABLE);
        assert_eq!(*order.lock(), [2, 1, 0]);
    }

    #[test]
    fn a_callback_satisfied_at_once_is_never_stored() {
        let object = DummyObject::new();
        object.signal_set(Signal::READABLE);
        let calls = Arc::new(AtomicUsize::new(0));
        object.add_signal_callback(Box::new({
            let calls = calls.clone();
            move |s| {
                calls.fetch_add(1, Ordering::SeqCst);
                s.contains(Signal::READABLE)
            }
        }));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(callbacks(&object), 0);
        object.signal_set(Signal::WRITABLE);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_wait_that_is_dropped_retires_its_callback() {
        let object = DummyObject::new();
        let waiter = object.clone() as Arc<dyn KernelObject>;
        let counter = Counter::new();
        let waker = futures::task::waker(counter.clone());
        let mut cx = Context::from_waker(&waker);
        {
            let future = waiter.wait_signal(Signal::READABLE);
            futures::pin_mut!(future);
            assert!(future.as_mut().poll(&mut cx).is_pending());
            assert_eq!(callbacks(&object), 1);
        }
        object.signal_set(Signal::READABLE);
        assert_eq!(counter.count(), 0);
        assert_eq!(callbacks(&object), 0);
    }

    /// A callback is retired only when it is *called*, and an object can go
    /// a long time without a signal change while waits come and go on it.
    /// Refusing a new one because the list is full of waits that are long
    /// over wedges whoever asked, and for a `wait_signal` it wedges them for
    /// good: the future has already latched "registered" and never asks
    /// again, even once the list drains.
    #[test]
    fn a_full_callback_list_makes_room_by_dropping_the_dead() {
        let object = DummyObject::new();
        let waiter = object.clone() as Arc<dyn KernelObject>;
        let counter = Counter::new();
        let waker = futures::task::waker(counter.clone());
        let mut cx = Context::from_waker(&waker);

        for _ in 0..MAX_SIGNAL_CALLBACKS {
            let future = waiter.wait_signal(Signal::READABLE);
            futures::pin_mut!(future);
            assert!(future.as_mut().poll(&mut cx).is_pending());
        }
        // The dead are swept each time the list doubles, so it never gets
        // anywhere near the cap: it used to hold all 65536 of them.
        assert!(
            callbacks(&object) <= FIRST_CALLBACK_SWEEP,
            "{} dead callbacks kept on an object whose signals never changed",
            callbacks(&object)
        );
        assert_eq!(counter.count(), 0);

        let future = waiter.wait_signal(Signal::READABLE);
        futures::pin_mut!(future);
        assert!(future.as_mut().poll(&mut cx).is_pending());
        assert!(callbacks(&object) <= FIRST_CALLBACK_SWEEP);
        object.signal_set(Signal::READABLE);
        assert_eq!(
            counter.count(),
            1,
            "the wait past the cap was dropped on the floor"
        );
        assert_eq!(future.as_mut().poll(&mut cx), Poll::Ready(Signal::READABLE));
    }

    /// And when the room is not there, the cap holds.
    ///
    /// The list is pruned before the cap is re-tested, so the second test is
    /// the one that actually refuses: a thousand callbacks that are all still
    /// live survive the prune, and the next one is dropped rather than pushing
    /// the list past its limit. Letting exactly one more through at the
    /// boundary is how a cap stops being a cap.
    #[test]
    fn a_list_of_callbacks_that_are_all_alive_takes_no_more() {
        let object = DummyObject::new();
        for _ in 0..MAX_SIGNAL_CALLBACKS {
            // Never retires: answering `false` is a callback saying it is not
            // done with this object yet.
            object.base.add_signal_callback(Box::new(|_| false));
        }
        assert_eq!(callbacks(&object), MAX_SIGNAL_CALLBACKS);

        object.base.add_signal_callback(Box::new(|_| false));
        assert_eq!(
            callbacks(&object),
            MAX_SIGNAL_CALLBACKS,
            "a callback got in past the cap once the prune found nothing to drop"
        );
    }

    #[test]
    fn a_wait_wakes_the_waker_of_its_latest_poll() {
        let object = DummyObject::new();
        let waiter = object.clone() as Arc<dyn KernelObject>;
        let stale = Counter::new();
        let stale_waker = futures::task::waker(stale.clone());
        let fresh = Counter::new();
        let fresh_waker = futures::task::waker(fresh.clone());

        let future = waiter.wait_signal(Signal::READABLE);
        futures::pin_mut!(future);
        assert!(future
            .as_mut()
            .poll(&mut Context::from_waker(&stale_waker))
            .is_pending());
        assert!(future
            .as_mut()
            .poll(&mut Context::from_waker(&fresh_waker))
            .is_pending());
        assert_eq!(callbacks(&object), 1);

        object.signal_set(Signal::READABLE);
        assert_eq!(stale.count(), 0, "woke the waker of an earlier poll");
        assert_eq!(fresh.count(), 1);
    }

    #[test]
    fn a_many_wait_wakes_the_waker_of_its_latest_poll() {
        let (a, b) = two_dummies();
        let targets = targets(&a, &b);
        let stale = Counter::new();
        let stale_waker = futures::task::waker(stale.clone());
        let fresh = Counter::new();
        let fresh_waker = futures::task::waker(fresh.clone());

        let future = wait_signal_many(&targets);
        futures::pin_mut!(future);
        assert!(future
            .as_mut()
            .poll(&mut Context::from_waker(&stale_waker))
            .is_pending());
        // A later poll carries the waker the executor holds now.
        assert!(future
            .as_mut()
            .poll(&mut Context::from_waker(&fresh_waker))
            .is_pending());

        assert_eq!(
            (callbacks(&a), callbacks(&b)),
            (1, 1),
            "the second poll registered a second callback"
        );

        b.signal_set(Signal::WRITABLE);
        assert_eq!(stale.count(), 0, "woke the waker of an earlier poll");
        assert_eq!(fresh.count(), 1);
        assert_eq!(
            future.as_mut().poll(&mut Context::from_waker(&fresh_waker)),
            Poll::Ready(vec![Signal::empty(), Signal::WRITABLE])
        );
    }

    #[test]
    fn a_many_wait_rearms_when_the_signal_is_consumed_before_the_poll() {
        let (a, b) = two_dummies();
        let targets = targets(&a, &b);
        let counter = Counter::new();
        let waker = futures::task::waker(counter.clone());
        let mut cx = Context::from_waker(&waker);

        let future = wait_signal_many(&targets);
        futures::pin_mut!(future);
        assert!(future.as_mut().poll(&mut cx).is_pending());
        a.signal_set(Signal::READABLE);
        assert_eq!(counter.count(), 1);
        // Taken by a competing waiter before this one got to look.
        a.signal_clear(Signal::READABLE);
        assert!(future.as_mut().poll(&mut cx).is_pending());
        a.signal_set(Signal::READABLE);
        assert_eq!(
            counter.count(),
            2,
            "the target went mute after waking the wait once"
        );
    }

    #[test]
    fn a_finished_many_wait_leaves_nothing_on_the_targets_that_did_not_fire() {
        let (a, b) = two_dummies();
        let targets = targets(&a, &b);
        let counter = Counter::new();
        let waker = futures::task::waker(counter.clone());
        let mut cx = Context::from_waker(&waker);

        let future = wait_signal_many(&targets);
        futures::pin_mut!(future);
        assert!(future.as_mut().poll(&mut cx).is_pending());
        a.signal_set(Signal::READABLE);
        assert_eq!(
            future.as_mut().poll(&mut cx),
            Poll::Ready(vec![Signal::READABLE, Signal::empty()])
        );
        assert_eq!(counter.count(), 1);

        // `b` never fired. Its callback must not outlive the wait, waking a
        // task that has moved on and taking a slot on `b` for good.
        b.signal_set(Signal::WRITABLE);
        assert_eq!(counter.count(), 1, "woke a wait that was already over");
        assert_eq!(callbacks(&b), 0);
    }

    #[test]
    fn a_many_wait_that_is_dropped_retires_its_callbacks() {
        let (a, b) = two_dummies();
        let targets = targets(&a, &b);
        let counter = Counter::new();
        let waker = futures::task::waker(counter.clone());
        let mut cx = Context::from_waker(&waker);
        {
            let future = wait_signal_many(&targets);
            futures::pin_mut!(future);
            assert!(future.as_mut().poll(&mut cx).is_pending());
            assert_eq!((callbacks(&a), callbacks(&b)), (1, 1));
        }
        a.signal_set(Signal::READABLE);
        b.signal_set(Signal::WRITABLE);
        assert_eq!(counter.count(), 0);
        assert_eq!((callbacks(&a), callbacks(&b)), (0, 0));
    }

    #[test]
    fn a_many_wait_already_satisfied_registers_nothing() {
        let (a, b) = two_dummies();
        let targets = targets(&a, &b);
        let counter = Counter::new();
        let waker = futures::task::waker(counter.clone());
        let mut cx = Context::from_waker(&waker);

        a.signal_set(Signal::READABLE);
        let future = wait_signal_many(&targets);
        futures::pin_mut!(future);
        assert_eq!(
            future.as_mut().poll(&mut cx),
            Poll::Ready(vec![Signal::READABLE, Signal::empty()])
        );
        assert_eq!((callbacks(&a), callbacks(&b)), (0, 0));
    }

    #[test]
    fn a_lowered_pid_max_wraps_new_pids_under_it() {
        // `echo 32768 > /proc/sys/kernel/pid_max` with pids above it worn
        // (LTP fork13): the next ones come from under the new ceiling, and
        // the worn ones above it are not counted as room.
        let mut pool = pid_pool::Pool::new(100, 120);
        for id in 100..110 {
            assert_eq!(pool.alloc(), Some(id));
        }
        pool.set_ceil(104);
        for id in 100..104 {
            pool.release(id);
        }
        assert_eq!(pool.alloc(), Some(100), "the search went round under 104");
        for id in 101..104 {
            assert_eq!(pool.alloc(), Some(id));
        }
        assert_eq!(pool.alloc(), None, "105..109 are worn but past pid_max");
        pool.release(102);
        assert_eq!(pool.alloc(), Some(102));
        // Raised again: the room above comes back.
        pool.set_ceil(120);
        assert_eq!(pool.alloc(), Some(110));
    }

    #[test]
    fn pid_max_takes_linux_range_only() {
        assert!(!pid_pool::set_pid_max(300));
        assert!(!pid_pool::set_pid_max(4_194_305));
        assert_eq!(pid_pool::pid_max(), 4_194_304);
    }

    #[test]
    fn a_pid_let_go_is_the_last_to_come_back() {
        // A pool of eight: 100..108.
        let mut pool = pid_pool::Pool::new(100, 108);
        assert_eq!(pool.alloc(), Some(100));
        assert_eq!(pool.alloc(), Some(101));
        // The one a child just had is not the next child's: whoever still
        // has the number written down does not find a stranger under it.
        pool.release(100);
        assert_eq!(pool.alloc(), Some(102));
        pool.release(102);
        assert_eq!(pool.alloc(), Some(103));
        // Round the circle, past the ones still worn, and only then the
        // ones that were let go, the oldest first.
        for id in 104..108 {
            assert_eq!(pool.alloc(), Some(id));
        }
        assert_eq!(pool.alloc(), Some(100));
        assert_eq!(pool.alloc(), Some(102));
        // All eight are worn.
        assert_eq!(pool.alloc(), None);
        pool.release(105);
        assert_eq!(pool.alloc(), Some(105));
        assert_eq!(pool.alloc(), None);
        // The search goes on from the last given, over the top and round.
        pool.release(104);
        pool.release(107);
        assert_eq!(pool.alloc(), Some(107));
        assert_eq!(pool.alloc(), Some(104));
    }

    #[test]
    fn a_pid_can_never_collide_with_a_plain_object_id() {
        let task = KObjectBase::with_name_pooled("task");
        assert!(
            (pid_pool::FLOOR..pid_pool::CEIL).contains(&task.id),
            "a pid must be a valid pid_t and stay under pid_max, got {}",
            task.id
        );
        for base in [
            KObjectBase::new(),
            KObjectBase::with_name("vmo"),
            KObjectBase::with_signal(Signal::WRITABLE),
            KObjectBase::with("channel", Signal::READABLE),
        ] {
            assert!(
                base.id >= 1 << 32,
                "object churn must live above the pid space, got {}",
                base.id
            );
        }
    }

    #[test]
    fn a_number_a_group_still_has_is_not_given_again() {
        let mut pool = pid_pool::Pool::new(100, 104);
        let leader = pool.alloc().unwrap();
        assert!(pool.hold_group(leader), "a member joins the leader's group");
        assert!(!pool.hold_group(103), "nobody holds 103: no group of it");
        pool.release(leader);
        assert_eq!(
            pool.holds(leader).map(|_| ()),
            Some(()),
            "the reaped leader's number is its group's"
        );
        for _ in 0..3 {
            assert_ne!(pool.alloc(), Some(leader));
        }
        assert_eq!(pool.alloc(), None, "the group's number is not free");
        pool.unhold_group(leader);
        assert_eq!(pool.holds(leader), None);
        assert_eq!(pool.alloc(), Some(leader));
    }

    #[test]
    fn ns_last_pid_moves_where_the_next_search_starts() {
        let mut pool = pid_pool::Pool::new(100, 108);
        for want in 100..104 {
            assert_eq!(pool.alloc(), Some(want));
        }
        assert_eq!(pool.last(), 103);
        pool.release(101);
        // LTP pidfd_send_signal03: write `pid - 1`, fork, get `pid`.
        pool.set_last(100);
        assert_eq!(pool.last(), 100);
        assert_eq!(pool.alloc(), Some(101));
        // A number below the pool starts at its floor; past its top, round.
        pool.set_last(5);
        assert_eq!(pool.alloc(), Some(104));
        pool.set_last(500);
        assert_eq!(pool.alloc(), Some(105));
    }

    #[test]
    fn a_pid_given_back_early_is_not_given_back_again_by_the_drop() {
        let first = KObjectBase::with_name_pooled("first");
        let id = first.id;
        first.release_pooled_id();
        assert!(!first.wears_pooled_id());
        // Somebody else gets the number while the old object lives on.
        assert!(pid_pool::claim(id));
        drop(first);
        assert!(!pid_pool::claim(id), "the new owner still has it");
        pid_pool::release(id);
    }

    #[test]
    fn a_pid_asked_for_is_given_once_and_comes_back_when_freed() {
        let mut pool = pid_pool::Pool::new(100, 108);
        assert!(pool.claim(105));
        assert!(!pool.claim(105), "worn");
        assert!(!pool.claim(99) && !pool.claim(108), "outside the pool");
        let given: alloc::vec::Vec<u32> = (0..7).filter_map(|_| pool.alloc()).collect();
        assert!(!given.contains(&105));
        pool.release(105);
        assert!(pool.claim(105));
    }

    #[test]
    fn a_fixed_id_is_never_fed_back_into_the_pid_pool() {
        // init and the per-terminal shells get their ids by hand. Handing
        // one back to the pool would give PID 1 to an ordinary task later;
        // the pool's range assertion turns that into a panic right here.
        for (id, name) in [(1u64, "init"), (101, "shell")] {
            let base = KObjectBase::with_id(id, name, Signal::empty());
            assert_eq!(base.id, id);
            assert_eq!(base.name(), name);
            drop(base);
        }
    }

    #[test]
    fn a_name_watch_refuses_a_prefix_it_cannot_pack() {
        // The prefix is packed into 8 bytes and read back up to its first
        // NUL, so an empty one would match every object and an embedded NUL
        // would silently shorten the match to whatever came before it.
        assert!(!watch_process_name(""));
        assert!(!watch_process_name("ni\0ente"));
        assert!(watch_process_name("zzprobe"));
        unwatch_process_name();
    }

    #[test]
    fn wait_rearms_after_signal_is_consumed() {
        use futures::task::{waker, ArcWake};
        struct WakeCounter(AtomicUsize);
        impl ArcWake for WakeCounter {
            fn wake_by_ref(arc: &Arc<Self>) {
                arc.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        let counter = Arc::new(WakeCounter(AtomicUsize::new(0)));
        let waker = waker(counter.clone());
        let mut cx = Context::from_waker(&waker);
        let object = DummyObject::new() as Arc<dyn KernelObject>;
        let future = object.wait_signal(Signal::READABLE);
        futures::pin_mut!(future);
        assert!(future.as_mut().poll(&mut cx).is_pending());
        object.signal_set(Signal::READABLE);
        object.signal_clear(Signal::READABLE);
        assert_eq!(counter.0.load(Ordering::Relaxed), 1);
        assert!(future.as_mut().poll(&mut cx).is_pending());
        object.signal_set(Signal::READABLE);
        assert_eq!(counter.0.load(Ordering::Relaxed), 2);
        assert_eq!(future.as_mut().poll(&mut cx), Poll::Ready(Signal::READABLE));
    }

    #[test]
    fn a_waiter_kept_from_a_wait_that_ended_serves_the_next_and_hears_only_it() {
        use futures::task::{waker, ArcWake};
        struct WakeCounter(AtomicUsize);
        impl ArcWake for WakeCounter {
            fn wake_by_ref(arc: &Arc<Self>) {
                arc.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        let first = Arc::new(WakeCounter(AtomicUsize::new(0)));
        let second = Arc::new(WakeCounter(AtomicUsize::new(0)));
        let (w1, w2) = (waker(first.clone()), waker(second.clone()));
        let a = DummyObject::new() as Arc<dyn KernelObject>;
        let b = DummyObject::new() as Arc<dyn KernelObject>;
        {
            let wait = a.wait_signal(Signal::READABLE);
            futures::pin_mut!(wait);
            assert!(wait
                .as_mut()
                .poll(&mut Context::from_waker(&w1))
                .is_pending());
            a.signal_set(Signal::READABLE);
            assert_eq!(
                wait.as_mut().poll(&mut Context::from_waker(&w1)),
                Poll::Ready(Signal::READABLE)
            );
        }
        // A wait dropped while still on an object's list is not kept: that
        // object could still reach it.
        {
            let wait = b.wait_signal(Signal::WRITABLE);
            futures::pin_mut!(wait);
            assert!(wait
                .as_mut()
                .poll(&mut Context::from_waker(&w1))
                .is_pending());
        }
        let wait = b.wait_signal(Signal::READABLE);
        futures::pin_mut!(wait);
        assert!(wait
            .as_mut()
            .poll(&mut Context::from_waker(&w2))
            .is_pending());
        // What the first wait waited on, again: the waiter that came back
        // is nobody's on `a`.
        a.signal_clear(Signal::READABLE);
        a.signal_set(Signal::READABLE);
        b.signal_set(Signal::WRITABLE);
        assert_eq!(first.0.load(Ordering::Relaxed), 1);
        assert_eq!(second.0.load(Ordering::Relaxed), 0);
        b.signal_set(Signal::READABLE);
        assert_eq!(second.0.load(Ordering::Relaxed), 1);
        assert!(wait.as_mut().poll(&mut Context::from_waker(&w2)).is_ready());
    }

    #[test]
    fn the_signals_read_without_the_lock_are_the_last_change() {
        let base = KObjectBase::with_signal(Signal::WRITABLE);
        assert_eq!(base.signal(), Signal::WRITABLE);
        base.signal_change(Signal::WRITABLE, Signal::READABLE | Signal::USER_SIGNAL_7);
        assert_eq!(base.signal(), Signal::READABLE | Signal::USER_SIGNAL_7);
        assert_eq!(base.inner.lock().signal, base.signal());
        // A change that changes nothing tells nobody.
        let told = Arc::new(AtomicUsize::new(0));
        base.add_signal_callback(Box::new({
            let told = told.clone();
            move |_| {
                told.fetch_add(1, Ordering::SeqCst);
                false
            }
        }));
        let before = told.load(Ordering::SeqCst);
        base.signal_set(Signal::READABLE);
        base.signal_clear(Signal::PEER_CLOSED);
        assert_eq!(told.load(Ordering::SeqCst), before);
        base.signal_clear(Signal::READABLE);
        assert_eq!(told.load(Ordering::SeqCst), before + 1);
        assert_eq!(base.signal(), Signal::USER_SIGNAL_7);
        assert_eq!(KObjectBase::with_name_pooled("p").signal(), Signal::empty());
    }

    #[async_std::test]
    async fn wait() {
        let object = DummyObject::new();
        let barrier = Arc::new(Barrier::new(2));
        async_std::task::spawn({
            let object = object.clone();
            let barrier = barrier.clone();
            async move {
                async_std::task::sleep(Duration::from_millis(20)).await;

                // Assert an irrelevant signal to test the `false` branch of the callback for `READABLE`.
                object.signal_set(Signal::USER_SIGNAL_0);
                object.signal_clear(Signal::USER_SIGNAL_0);
                object.signal_set(Signal::READABLE);
                barrier.wait().await;

                object.signal_set(Signal::WRITABLE);
            }
        });
        let object: Arc<dyn KernelObject> = object;

        let signal = object.wait_signal(Signal::READABLE).await;
        assert_eq!(signal, Signal::READABLE);
        barrier.wait().await;

        let signal = object.wait_signal(Signal::WRITABLE).await;
        assert_eq!(signal, Signal::READABLE | Signal::WRITABLE);
    }

    #[async_std::test]
    async fn wait_many() {
        let objs = [DummyObject::new(), DummyObject::new()];
        let barrier = Arc::new(Barrier::new(2));
        async_std::task::spawn({
            let objs = objs.clone();
            let barrier = barrier.clone();
            async move {
                async_std::task::sleep(Duration::from_millis(20)).await;

                objs[0].signal_set(Signal::READABLE);
                barrier.wait().await;

                objs[1].signal_set(Signal::WRITABLE);
            }
        });
        let obj0: Arc<dyn KernelObject> = objs[0].clone();
        let obj1: Arc<dyn KernelObject> = objs[1].clone();

        let signals = wait_signal_many(&[
            (obj0.clone(), Signal::READABLE),
            (obj1.clone(), Signal::READABLE),
        ])
        .await;
        assert_eq!(signals, [Signal::READABLE, Signal::empty()]);
        barrier.wait().await;

        let signals = wait_signal_many(&[
            (obj0.clone(), Signal::WRITABLE),
            (obj1.clone(), Signal::WRITABLE),
        ])
        .await;
        assert_eq!(signals, [Signal::READABLE, Signal::WRITABLE]);
    }

    #[test]
    fn test_trait_with_dummy() {
        let dummy = DummyObject::new();
        assert_eq!(dummy.name(), String::from(""));
        dummy.set_name("test");
        assert_eq!(dummy.name(), String::from("test"));
        dummy.signal_set(Signal::WRITABLE);
        assert_eq!(dummy.signal(), Signal::WRITABLE);
        dummy.signal_change(Signal::WRITABLE, Signal::READABLE);
        assert_eq!(dummy.signal(), Signal::READABLE);

        assert_eq!(dummy.get_child(0).unwrap_err(), ZxError::WRONG_TYPE);
        assert_eq!(dummy.peer().unwrap_err(), ZxError::NOT_SUPPORTED);
        assert_eq!(dummy.related_koid(), 0);
        assert_eq!(dummy.allowed_signals(), Signal::USER_ALL);

        assert_eq!(
            format!("{:?}", dummy),
            format!("DummyObject({}, \"test\")", dummy.id())
        );
    }

    /// The pool hands out ids round a circle, and the number one past the top
    /// of the circle is not one of them: a pid outside the pool is a pid the
    /// pool will never take back, and `/proc/sys/kernel/pid_max` says it
    /// cannot exist.
    #[test]
    fn the_id_pool_comes_round_instead_of_handing_out_the_number_past_its_top() {
        let mut pool = pid_pool::Pool::new(10, 14);
        for want in 10..14 {
            assert_eq!(pool.alloc(), Some(want), "ids are handed out in order");
        }
        assert_eq!(pool.alloc(), None, "every id in the pool is worn");
        // Let the lowest go and take it again, so the search starts just past
        // it with the whole top of the circle worn.
        pool.release(10);
        assert_eq!(pool.alloc(), Some(10), "the freed id comes back");
        pool.release(10);
        assert_eq!(
            pool.alloc(),
            Some(10),
            "the search walked to the top of the circle and had to come round"
        );
    }

    /// A name SHORTER than the prefix asked for cannot start with it, and
    /// there is nothing to compare: comparing anyway reads past the end of
    /// the name, on the object-naming path, for a diagnostic nobody armed.
    #[test]
    fn a_name_shorter_than_the_prefix_asked_for_is_not_compared_with_it() {
        // "qzqz", packed little-endian and NUL-padded: a four-byte prefix no
        // object in this binary is named after.
        let packed = u64::from_le_bytes(*b"qzqz\0\0\0\0");
        WATCH_NAME.store(packed, Ordering::Relaxed);
        watch_name_if_requested("qz");
        watch_name_if_requested("");
        watch_name_if_requested("qzq");
        assert_eq!(
            WATCH_NAME.load(Ordering::Relaxed),
            packed,
            "a name that cannot match consumed the request"
        );
        WATCH_NAME.store(0, Ordering::Relaxed);
    }
}

// ── [diag] Wild-write hunt: watch a process name's buffer ────────────────────
//
// A page-fault report that names the running process as `"l\u{fffd}"` says the
// name `String`'s heap buffer was overwritten: names are UTF-8 by construction
// and are written once, then only read. That makes the buffer an ideal target
// for a hardware write-watch — silent under normal operation, so the first
// trap it takes belongs to the corruptor described in
// `docs/README-crash-repro.md`, with its RIP in the trap frame.
//
// Arming is opt-in and one-shot: call `watch_process_name("lunarbar")`, and
// the next kernel object whose name starts with that prefix gets DR0 pointed
// at its name buffer on every CPU.

/// Requested name prefix, packed little-endian into 8 bytes (0 = no request).
/// An atomic rather than a `Mutex<String>`: this is read on the object-naming
/// path, which already holds the object lock and must not allocate.
static WATCH_NAME: AtomicU64 = AtomicU64::new(0);

/// Ask for the next kernel object whose name starts with `prefix` to have its
/// name buffer covered by a hardware write watchpoint. The prefix is capped at
/// 8 bytes (enough for a comm-style name); returns false if it is empty or
/// contains a NUL, which would truncate the packing.
pub fn watch_process_name(prefix: &str) -> bool {
    let b = prefix.as_bytes();
    if b.is_empty() || b.contains(&0) {
        return false;
    }
    let mut packed = [0u8; 8];
    let n = b.len().min(8);
    packed[..n].copy_from_slice(&b[..n]);
    WATCH_NAME.store(u64::from_le_bytes(packed), Ordering::Relaxed);
    true
}

/// Stop looking for a name to watch, and disarm any watchpoint already set.
pub fn unwatch_process_name() {
    WATCH_NAME.store(0, Ordering::Relaxed);
    kernel_hal::watchpoint::clear_watch();
}

/// If `name` matches the requested prefix, point the watchpoint at its buffer
/// and consume the request (one-shot: re-arming on every later object would
/// keep moving the watch off the buffer we want observed).
fn watch_name_if_requested(name: &str) {
    let packed = WATCH_NAME.load(Ordering::Relaxed);
    if packed == 0 {
        return;
    }
    let bytes = packed.to_le_bytes();
    let len = bytes.iter().position(|&c| c == 0).unwrap_or(8);
    if name.len() < len || name.as_bytes()[..len] != bytes[..len] {
        return;
    }
    // Watch an 8-byte window, so a String shorter than that is skipped: its
    // window would overlap neighbouring allocations and make hits ambiguous.
    // x86 ignores a misaligned watchpoint rather than reporting an error, so
    // an unaligned buffer is skipped too — the next matching object is likely
    // to be better placed.
    let addr = name.as_ptr() as usize;
    if name.len() < 8 || !addr.is_multiple_of(8) {
        return;
    }
    if kernel_hal::watchpoint::watch_write(addr, 8) {
        WATCH_NAME.store(0, Ordering::Relaxed);
        warn!(
            "[watchpoint] armed on 8B at {:#x} — name buffer of \"{}\"",
            addr, name
        );
    }
}
