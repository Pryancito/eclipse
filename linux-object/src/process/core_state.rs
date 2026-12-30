//! A process's core dump while it is being written (`mm->core_state`), and
//! what it left for a pidfd to report (`pidfs_coredump`).
//!
//! The thread that dumps claims the dump ([`CoreState::claim`]) and kills
//! its siblings; each sibling, on its way out of the run loop, parks here
//! with its registers ([`CoreState::park`]) until the dump is done, as
//! `coredump_wait` holds the threads of a dumping process. The dumper reads
//! their registers for the per-thread notes, and `/proc/<pid>/stat` reads
//! their stack pointers off them meanwhile (`kstkesp`).

use crate::coredump::Dumped;
use alloc::{sync::Arc, vec::Vec};
use kernel_hal::context::UserContext;
use lock::Mutex;
use zircon_object::{
    object::{KernelObject, KoID, Signal},
    signal::Event,
};

/// Set each time a sibling parks.
const PARKED: Signal = Signal::USER_SIGNAL_0;
/// Set once the dump is over: the parked siblings go on dying.
const DONE: Signal = Signal::USER_SIGNAL_1;

#[derive(Default)]
struct Inner {
    /// The thread that claimed the dump.
    dumper: Option<KoID>,
    /// The registers of every thread held for the dump, the dumper's first.
    threads: Vec<(KoID, UserContext)>,
    done: bool,
    dumped: Option<Dumped>,
}

/// A process's dump: see the module.
pub struct CoreState {
    inner: Mutex<Inner>,
    event: Arc<Event>,
}

impl Default for CoreState {
    fn default() -> Self {
        CoreState {
            inner: Mutex::new(Inner::default()),
            event: Event::new(),
        }
    }
}

impl CoreState {
    /// Make `tid` the dumper, with its registers. `false` when another
    /// thread already dumps (`zap_threads` finding the group exiting).
    pub fn claim(&self, tid: KoID, ctx: &UserContext) -> bool {
        let mut inner = self.inner.lock();
        if inner.dumper.is_some() {
            return false;
        }
        inner.dumper = Some(tid);
        inner.threads.push((tid, *ctx));
        true
    }

    /// Whether a dump is being written now.
    pub fn is_dumping(&self) -> bool {
        let inner = self.inner.lock();
        inner.dumper.is_some() && !inner.done
    }

    /// A dying sibling: hold it, with its registers, until the dump is done.
    /// At once when nothing is being dumped.
    pub async fn park(&self, tid: KoID, ctx: Option<UserContext>) {
        {
            let mut inner = self.inner.lock();
            if inner.dumper.is_none() || inner.done || inner.dumper == Some(tid) {
                return;
            }
            if !inner.threads.iter().any(|(t, _)| *t == tid) {
                inner.threads.push((tid, ctx.unwrap_or_default()));
            }
        }
        self.event.signal_set(PARKED);
        let obj: Arc<dyn KernelObject> = self.event.clone();
        obj.wait_signal(DONE).await;
    }

    /// Whether `tid` has parked (or is the dumper).
    pub fn holds(&self, tid: KoID) -> bool {
        self.inner.lock().threads.iter().any(|(t, _)| *t == tid)
    }

    /// Wait for the next sibling to park, or for `deadline`.
    pub async fn wait_parked(&self, deadline: core::time::Duration) {
        self.event.signal_clear(PARKED);
        let obj: Arc<dyn KernelObject> = self.event.clone();
        let parked = obj.wait_signal(PARKED);
        let timeout = kernel_hal::thread::sleep_until(deadline);
        futures::pin_mut!(parked, timeout);
        futures::future::select(parked, timeout).await;
    }

    /// The registers of every thread held, the dumper's first.
    pub fn threads(&self) -> Vec<(KoID, UserContext)> {
        self.inner.lock().threads.clone()
    }

    /// Where `tid`'s registers say it is, while it is held for a dump:
    /// `(stack pointer, instruction pointer)` (`KSTK_ESP`, `KSTK_EIP`).
    pub fn stack_of(&self, tid: KoID) -> Option<(usize, usize)> {
        use kernel_hal::context::UserContextField as F;
        let inner = self.inner.lock();
        if inner.done {
            return None;
        }
        let mut ctx = inner.threads.iter().find(|(t, _)| *t == tid)?.1;
        Some((
            ctx.get_field(F::StackPointer),
            ctx.get_field(F::InstrPointer),
        ))
    }

    /// Note what a pidfd says of the dump (`pidfs_coredump`): set before
    /// the dump goes to a helper or a socket, so that they already see it.
    pub fn note_dumped(&self, dumped: Dumped) {
        self.inner.lock().dumped = Some(dumped);
    }

    /// The dump is over: let the siblings go.
    pub fn finish(&self) {
        {
            let mut inner = self.inner.lock();
            inner.done = true;
            inner.threads.clear();
        }
        self.event.signal_set(DONE);
    }

    /// What the dump left, if it went to a helper or a socket.
    pub fn dumped(&self) -> Option<Dumped> {
        self.inner.lock().dumped
    }
}
