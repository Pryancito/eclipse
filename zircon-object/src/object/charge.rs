//! What a process leaves queued in Zircon IPC objects, charged to an account
//! the personality that runs it keeps.
//!
//! A channel message, a socket's bytes and a port's user packet are kernel
//! heap that a process makes the kernel hold for as long as nobody reads it.
//! A Linux process reaches these objects through the Zircon gateway, and the
//! heap it parks in them has to come out of the same per-process quota its
//! unix sockets and pipes are charged to (`linux_object::kmem`), or a process
//! that fills a few hundred channels nobody reads takes the heap to its
//! ceiling -- and with it the machine, since a failed kernel allocation
//! panics.
//!
//! This crate cannot see that quota: `linux-object` depends on it, not the
//! other way round. So the personality installs a hook,
//! [`set_queue_account_hook`], that answers a process's [`QueueAccount`],
//! and the syscall layer looks it up once per call. A process with no such
//! account (a Zircon process) is charged nothing and pays one function
//! call that answers `None`.
//!
//! The bytes are charged to the process that **wrote** them and given back
//! when they are read or the queue holding them is freed, by whoever does
//! that, which is why a charge holds its account by `Arc`.

use {
    super::*,
    crate::task::Process,
    alloc::{collections::VecDeque, sync::Arc},
};

/// An account the bytes a process queues in kernel objects are charged to.
pub trait QueueAccount: Send + Sync {
    /// Charge `n` bytes, or refuse them and charge nothing.
    fn try_charge(&self, n: usize) -> bool;
    /// Give back `n` bytes charged earlier.
    fn uncharge(&self, n: usize);
}

/// Answers the account a process's queued bytes are charged to, if any.
pub type QueueAccountHook = fn(&Process) -> Option<Arc<dyn QueueAccount>>;

static QUEUE_ACCOUNT_HOOK: spin::Once<QueueAccountHook> = spin::Once::new();

/// Install the hook that answers a process's [`QueueAccount`]. The first
/// one installed stays.
pub fn set_queue_account_hook(f: QueueAccountHook) {
    QUEUE_ACCOUNT_HOOK.call_once(|| f);
}

/// The account the bytes `proc` queues are charged to; `None` when it has
/// none (a Zircon process, or no personality installed a hook).
pub fn queue_account(proc: &Process) -> Option<Arc<dyn QueueAccount>> {
    (QUEUE_ACCOUNT_HOOK.get()?)(proc)
}

/// One object a process made the kernel keep -- a queued port packet --
/// charged to its account, and given back when this is dropped.
#[derive(Default)]
pub struct QueueCharge {
    to: Option<Arc<dyn QueueAccount>>,
    bytes: usize,
}

impl core::fmt::Debug for QueueCharge {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("QueueCharge")
            .field("charged", &self.to.is_some())
            .field("bytes", &self.bytes)
            .finish()
    }
}

impl QueueCharge {
    /// Nothing charged to anybody.
    pub const fn none() -> Self {
        QueueCharge { to: None, bytes: 0 }
    }

    /// Charge `n` bytes to `to` (`None`: nothing charged), or `NO_MEMORY`.
    pub fn try_new(to: Option<Arc<dyn QueueAccount>>, n: usize) -> ZxResult<Self> {
        match to {
            Some(to) if n != 0 => {
                if !to.try_charge(n) {
                    return Err(ZxError::NO_MEMORY);
                }
                Ok(QueueCharge {
                    to: Some(to),
                    bytes: n,
                })
            }
            _ => Ok(Self::none()),
        }
    }
}

impl Drop for QueueCharge {
    fn drop(&mut self) {
        if let Some(to) = &self.to {
            to.uncharge(self.bytes);
        }
    }
}

/// The charges of a FIFO queue (a channel endpoint's messages, a socket's
/// bytes), in the queue's order: what goes in at the back is charged to its
/// writer, what comes out of the front is given back to whoever it was
/// charged to.
///
/// Consecutive bytes of one writer -- or of writers with no account -- are
/// one run, so the common queue, with one writer, holds one run and a write
/// or a read costs an add to it and the account's own atomic. Uncharged
/// bytes ahead of every run are only counted (`lead`), so a queue nobody
/// with an account writes to -- every Zircon process's -- costs an add and
/// a subtract and never touches the run queue. Dropping it gives everything
/// back, which is what a queue freed with bytes still in it needs.
#[derive(Default)]
pub struct ChargedRuns {
    /// Uncharged bytes at the front, ahead of `runs`.
    lead: usize,
    runs: VecDeque<(Option<Arc<dyn QueueAccount>>, usize)>,
}

fn same(a: &Option<Arc<dyn QueueAccount>>, b: &Option<Arc<dyn QueueAccount>>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => {
            core::ptr::eq(Arc::as_ptr(a) as *const u8, Arc::as_ptr(b) as *const u8)
        }
        _ => false,
    }
}

impl ChargedRuns {
    /// No runs.
    pub const fn new() -> Self {
        ChargedRuns {
            lead: 0,
            runs: VecDeque::new(),
        }
    }

    /// Charge `n` bytes about to go in at the back to `to`, or `NO_MEMORY`
    /// and charge nothing.
    #[inline(always)]
    pub fn charge(&mut self, to: Option<Arc<dyn QueueAccount>>, n: usize) -> ZxResult {
        if to.is_none() && self.runs.is_empty() {
            self.lead += n;
            return Ok(());
        }
        self.charge_run(to, n)
    }

    #[inline(never)]
    fn charge_run(&mut self, to: Option<Arc<dyn QueueAccount>>, n: usize) -> ZxResult {
        if n == 0 {
            return Ok(());
        }
        if let Some(to) = &to {
            if !to.try_charge(n) {
                return Err(ZxError::NO_MEMORY);
            }
        }
        match self.runs.back_mut() {
            Some((back, bytes)) if same(back, &to) => *bytes += n,
            // Nobody's bytes are a run too, so that what comes out of the
            // front is given back to the right account.
            _ => self.runs.push_back((to, n)),
        }
        Ok(())
    }

    /// `n` bytes have come out of the front: give back their charges.
    #[inline(always)]
    pub fn release(&mut self, n: usize) {
        if n <= self.lead {
            self.lead -= n;
            return;
        }
        self.release_runs(n);
    }

    #[inline(never)]
    fn release_runs(&mut self, mut n: usize) {
        let k = n.min(self.lead);
        self.lead -= k;
        n -= k;
        while n > 0 {
            let Some((to, bytes)) = self.runs.front_mut() else {
                return;
            };
            let k = n.min(*bytes);
            if let Some(to) = to {
                to.uncharge(k);
            }
            *bytes -= k;
            n -= k;
            if *bytes == 0 {
                self.runs.pop_front();
            }
        }
    }

    /// Give back everything: the queue was emptied at once.
    pub fn clear(&mut self) {
        self.lead = 0;
        for (to, bytes) in self.runs.drain(..) {
            if let Some(to) = to {
                to.uncharge(bytes);
            }
        }
    }
}

impl Drop for ChargedRuns {
    fn drop(&mut self) {
        self.clear();
    }
}

#[cfg(test)]
pub(crate) mod test_account {
    use super::*;
    use core::sync::atomic::{AtomicUsize, Ordering};

    /// An account with a limit, for tests.
    #[derive(Default)]
    pub(crate) struct TestAccount {
        pub charged: AtomicUsize,
        pub limit: usize,
    }

    impl TestAccount {
        pub(crate) fn with_limit(limit: usize) -> Arc<Self> {
            Arc::new(TestAccount {
                charged: AtomicUsize::new(0),
                limit,
            })
        }
        pub(crate) fn charged(&self) -> usize {
            self.charged.load(Ordering::Relaxed)
        }
    }

    impl QueueAccount for TestAccount {
        fn try_charge(&self, n: usize) -> bool {
            let after = self.charged.fetch_add(n, Ordering::Relaxed) + n;
            if after > self.limit {
                self.charged.fetch_sub(n, Ordering::Relaxed);
                return false;
            }
            true
        }
        fn uncharge(&self, n: usize) {
            self.charged.fetch_sub(n, Ordering::Relaxed);
        }
    }

    #[test]
    fn runs_give_back_in_order_and_everything_on_drop() {
        let a = TestAccount::with_limit(100);
        let b = TestAccount::with_limit(100);
        let mut runs = ChargedRuns::new();
        runs.charge(Some(a.clone()), 10).unwrap();
        runs.charge(None, 5).unwrap();
        runs.charge(Some(b.clone()), 20).unwrap();
        runs.charge(Some(b.clone()), 20).unwrap();
        assert_eq!(
            runs.runs.len(),
            3,
            "one writer's bytes in a row are one run"
        );
        assert_eq!(runs.lead, 0);
        assert_eq!((a.charged(), b.charged()), (10, 40));
        runs.release(12);
        assert_eq!((a.charged(), b.charged()), (0, 40));
        runs.release(3);
        assert_eq!(b.charged(), 40, "nobody's bytes give nothing back");
        runs.release(1);
        assert_eq!(b.charged(), 39);
        assert_eq!(
            runs.charge(Some(b.clone()), 62),
            Err(ZxError::NO_MEMORY),
            "over the limit"
        );
        assert_eq!(b.charged(), 39, "a refused charge charges nothing");
        drop(runs);
        assert_eq!((a.charged(), b.charged()), (0, 0));
    }

    #[test]
    fn uncharged_bytes_ahead_of_every_run_are_only_counted() {
        let a = TestAccount::with_limit(100);
        let mut runs = ChargedRuns::new();
        runs.charge(None, 7).unwrap();
        runs.charge(None, 3).unwrap();
        assert!(runs.runs.is_empty(), "no run for nobody's bytes up front");
        runs.charge(Some(a.clone()), 20).unwrap();
        runs.charge(None, 5).unwrap();
        runs.release(12);
        assert_eq!(a.charged(), 18, "the lead goes first");
        runs.release(18);
        assert_eq!(a.charged(), 0);
        runs.release(5);
        assert!(runs.runs.is_empty());
        runs.charge(None, 4).unwrap();
        assert_eq!((runs.lead, runs.runs.len()), (4, 0));
    }

    #[test]
    fn a_charge_is_given_back_when_dropped() {
        let a = TestAccount::with_limit(10);
        let c = QueueCharge::try_new(Some(a.clone()), 8).unwrap();
        assert_eq!(a.charged(), 8);
        assert_eq!(
            QueueCharge::try_new(Some(a.clone()), 8).err(),
            Some(ZxError::NO_MEMORY)
        );
        drop(c);
        assert_eq!(a.charged(), 0);
        assert!(QueueCharge::try_new(None, 8).is_ok());
    }
}
