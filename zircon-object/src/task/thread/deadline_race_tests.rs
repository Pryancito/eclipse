//! A wait whose future completes in the same instant its deadline fires.
//!
//! `blocking_run` races the future against the timer with `select_biased!`,
//! which polls the future first and the timer second. On SMP a `FUTEX_WAKE`
//! on another CPU can land between those two polls: `Waiter::wake` marks the
//! waiter woken and counts it, then the timer is found expired and the wait
//! ends `TIMED_OUT`. The wake is gone: the waker was told one thread got it,
//! and that thread reports that nobody came. Linux answers 0 there
//! (`futex_wait` returns success when `futex_unqueue` finds it already
//! woken), so a `pthread_mutex_unlock` racing a `pthread_mutex_timedlock`
//! timeout never strands the other waiters behind a free lock.
//!
//! The tests below put the wake exactly in that window: a wrapper future
//! polls the futex wait, and when it is still pending, wakes the futex itself
//! before handing back `Pending`, with a deadline already past.

use super::*;
use crate::signal::Futex;
use crate::task::Job;
use core::sync::atomic::AtomicI32;

/// Polls `inner`; the first time it answers `Pending`, runs `between` (the
/// other CPU) before answering `Pending` too.
struct WakeBetweenPolls<F, W> {
    inner: Pin<Box<F>>,
    between: Option<W>,
}

impl<F: Future, W: FnOnce() + Unpin> Future for WakeBetweenPolls<F, W> {
    type Output = F::Output;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
        match self.inner.as_mut().poll(cx) {
            Poll::Ready(out) => Poll::Ready(out),
            Poll::Pending => {
                if let Some(between) = self.between.take() {
                    between();
                }
                Poll::Pending
            }
        }
    }
}

fn futex_word() -> &'static AtomicI32 {
    Box::leak(Box::new(AtomicI32::new(0)))
}

#[async_std::test]
async fn a_wake_that_lands_as_the_deadline_fires_is_not_lost() {
    let proc = Process::create(&Job::root(), "proc").expect("a process");
    let thread = CurrentThread(Thread::create(&proc, "thread").expect("a thread"));
    let futex = Futex::new(futex_word());
    let woken = Arc::new(AtomicUsize::new(0));
    let future = WakeBetweenPolls {
        inner: Box::pin(futex.wait(0)),
        between: Some({
            let (futex, woken) = (futex.clone(), woken.clone());
            move || woken.store(futex.wake(1), Ordering::SeqCst)
        }),
    };
    // Already past: the timer is ready on the very first poll.
    let result: ZxResult = thread
        .blocking_run(future, ThreadState::BlockedFutex, Duration::ZERO, None)
        .await;
    assert_eq!(
        woken.load(Ordering::SeqCst),
        1,
        "the wake counted the waiter"
    );
    assert_eq!(
        result,
        Ok(()),
        "the wake counted this waiter as woken, so the wait must say it was: \
         TIMED_OUT here is a wake nobody received"
    );
    assert_eq!(thread.state(), ThreadState::New);
}

#[async_std::test]
async fn a_deadline_with_nobody_waking_still_times_out() {
    let proc = Process::create(&Job::root(), "proc").expect("a process");
    let thread = CurrentThread(Thread::create(&proc, "thread").expect("a thread"));
    let futex = Futex::new(futex_word());
    let result: ZxResult = thread
        .blocking_run(
            futex.wait(0),
            ThreadState::BlockedFutex,
            Duration::ZERO,
            None,
        )
        .await;
    assert_eq!(result, Err(ZxError::TIMED_OUT));
    assert!(futex.is_idle(), "the timed-out waiter left the queue");
    assert_eq!(futex.wake(1), 0, "and a later wake finds nobody");
}

/// A wait dropped before it ends -- what a caller racing it against
/// something else does when the other side wins -- leaves the thread as it
/// found it: in its old state, and with no killer left behind.
#[async_std::test]
async fn a_wait_dropped_mid_way_puts_the_thread_back() {
    let proc = Process::create(&Job::root(), "proc").expect("a process");
    let thread = CurrentThread(Thread::create(&proc, "thread").expect("a thread"));
    let futex = Futex::new(futex_word());
    {
        let wait = thread.blocking_run::<_, (), _>(
            futex.wait(0),
            ThreadState::BlockedFutex,
            kernel_hal::timer::timer_now() + Duration::from_secs(3600),
            None,
        );
        let mut wait = Box::pin(wait);
        assert!(futures::poll!(wait.as_mut()).is_pending());
        assert_eq!(thread.state(), ThreadState::BlockedFutex);
    }
    assert_eq!(
        thread.state(),
        ThreadState::New,
        "the dropped wait left the thread blocked"
    );
    assert!(
        thread.lock_inner().killers.is_empty(),
        "the dropped wait left its killer"
    );
}

/// Two waits at once on one thread -- what an io_uring worker does with two
/// futex waits -- each keep their own killer: the second does not end the
/// first with `STOP`, the first ending leaves the second waiting, and the
/// thread stays blocked until the last of them is over.
#[async_std::test]
async fn two_waits_at_once_on_one_thread_do_not_kill_each_other() {
    let proc = Process::create(&Job::root(), "proc").expect("a process");
    let thread = CurrentThread(Thread::create(&proc, "thread").expect("a thread"));
    let one = Futex::new(futex_word());
    let two = Futex::new(futex_word());
    let far = kernel_hal::timer::timer_now() + Duration::from_secs(3600);
    let mut a = Box::pin(thread.blocking_run::<_, (), _>(
        one.wait(0),
        ThreadState::BlockedFutex,
        far,
        None,
    ));
    assert!(futures::poll!(a.as_mut()).is_pending());
    let mut b = Box::pin(thread.blocking_run::<_, (), _>(
        two.wait(0),
        ThreadState::BlockedFutex,
        far,
        None,
    ));
    assert!(futures::poll!(b.as_mut()).is_pending());
    assert!(
        futures::poll!(a.as_mut()).is_pending(),
        "the second wait killed the first"
    );
    assert_eq!(one.wake(1), 1);
    assert_eq!(a.await, Ok(()));
    assert_eq!(thread.state(), ThreadState::BlockedFutex);
    assert!(
        futures::poll!(b.as_mut()).is_pending(),
        "the first wait ending killed the second"
    );
    assert_eq!(two.wake(1), 1);
    assert_eq!(b.await, Ok(()));
    assert_eq!(thread.state(), ThreadState::New);
    assert!(thread.lock_inner().killers.is_empty());
}
