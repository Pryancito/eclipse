//! The kernel's io threads of a ring: the worker that runs what waits
//! (io-wq) and the SQPOLL thread.

use super::*;

/// The requests process `pid` left running on `ring` as it died: each
/// completes with `-ECANCELED` (`io_uring_cancel_generic`), but a plain
/// TIMEOUT, which no task holds, fires as it would have
/// (`io_timeout_fn` runs off a timer).
pub(super) fn orphan_requests(ring: &Arc<Ring>, pid: u64) {
    let mine: Vec<(u64, Arc<Inflight>)> = ring
        .inflight
        .lock()
        .iter()
        .filter(|(_, i)| i.owner == pid)
        .map(|(s, i)| (*s, i.clone()))
        .collect();
    for (seq, inf) in mine {
        ring.remove_inflight(seq);
        inf.arm();
        let user_data = inf.user_data.load(Ordering::Acquire);
        let cancelled = inf.is_cancelled();
        if matches!(cancelled, Some(SILENT) | Some(POSTED)) {
            continue;
        }
        let deadline = inf.deadline.load(Ordering::Acquire);
        if cancelled.is_none() && inf.opcode == op::TIMEOUT && deadline != 0 {
            let ring = ring.clone();
            kernel_hal::thread::spawn(async move {
                kernel_hal::thread::sleep_until(Duration::from_nanos(deadline)).await;
                if ring.closed.load(Ordering::Acquire) {
                    return;
                }
                let cqe = Cqe {
                    user_data,
                    res: neg(LxError::ETIME),
                    flags: 0,
                    big: [0; 2],
                };
                ring.post(cqe, true, true);
            });
            continue;
        }
        let cqe = Cqe {
            user_data,
            res: cancelled.unwrap_or(neg(LxError::ECANCELED)),
            flags: 0,
            big: [0; 2],
        };
        ring.post(cqe, false, true);
    }
}

/// The body of a worker thread.
pub(super) fn worker_main(
    thread: CurrentThread,
) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>> {
    Box::pin(async move {
        kernel_hal::thread::set_current_thread(Some(thread.inner()));
        let start = STARTS.lock().remove(&thread.id());
        if let Some(s) = start {
            if s.sqpoll {
                sqpoll_loop(&thread, s).await;
            } else {
                worker_loop(&thread, s).await;
            }
        }
        WORKER_COUNT.fetch_sub(1, Ordering::Relaxed);
        IO_THREADS.lock().remove(&thread.id());
        thread.release_robust_locks();
        kernel_hal::thread::set_current_thread(None);
    })
}

/// Whether the thread is to stop: it is dying, or every other thread of its
/// process has gone (a worker does not keep a process alive).
pub(super) fn worker_should_stop(thread: &CurrentThread, ring: &Ring) -> bool {
    use zircon_object::task::ThreadState;
    if matches!(thread.state(), ThreadState::Dying | ThreadState::Dead)
        || thread.proc().has_exited()
        || ring.closed.load(Ordering::Acquire)
    {
        return true;
    }
    let me = thread.id();
    let tids = thread.proc().thread_ids();
    let io = IO_THREADS.lock();
    tids.iter().all(|t| *t == me || io.contains(t))
}

/// Whether thread `koid` is one of the kernel's io threads (an io_uring
/// worker or SQPOLL thread).
pub(crate) fn is_io_thread(koid: KoID) -> bool {
    IO_THREADS.lock().contains(&koid)
}

/// Whether an io thread has a stop to make: a `SIGSTOP` queued to it (its
/// mask blocks everything, so no ordinary wait gives way to it) or a stop
/// its tracer asked for.
pub(super) fn io_stop_pending(thread: &Arc<Thread>) -> bool {
    linux_object::process::ptrace::interrupt_owed(thread)
        || thread
            .try_lock_linux()
            .is_some_and(|lt| lt.signals.contains(linux_object::signal::Signal::SIGSTOP))
}

/// An io thread's interruptible wait: like `interruptible_on`, and it also
/// gives way to a stop the thread owes ([`io_stop_pending`]). `Err` means
/// the caller is to look at its signals with [`io_signals`].
pub(super) async fn io_wait<F: Future>(thread: &CurrentThread, future: F) -> Result<F::Output, ()> {
    let inner = thread.inner();
    futures::pin_mut!(future);
    let interrupted = async {
        let mut park = linux_object::process::SignalPark::new(&inner);
        loop {
            park.prepare();
            if linux_object::process::check_signals_of(&inner).is_err() || io_stop_pending(&inner) {
                return;
            }
            park.park(None).await;
        }
    };
    futures::pin_mut!(interrupted);
    match select(future, interrupted).await {
        Either::Left((out, _)) => Ok(out),
        Either::Right(_) => Err(()),
    }
}

/// An io thread's wait was cut short: make the stop it owes (Linux's io
/// threads take `SIGSTOP` in `get_signal`, and so stop for their tracer).
/// `true` when the thread is to end.
pub(super) async fn io_signals(thread: &CurrentThread) -> bool {
    use linux_object::process::ptrace::{self, StopKind};
    use zircon_object::task::ThreadState;
    let inner = thread.inner();
    if matches!(inner.state(), ThreadState::Dying | ThreadState::Dead)
        || inner.proc().has_exited()
        || inner
            .try_lock_linux()
            .is_none_or(|lt| lt.signals.contains(linux_object::signal::Signal::SIGKILL))
    {
        return true;
    }
    let stop = {
        let mut lt = inner.lock_linux();
        let s = lt.signals.contains(linux_object::signal::Signal::SIGSTOP);
        lt.signals.remove(linux_object::signal::Signal::SIGSTOP);
        s
    };
    let Some(t) = ptrace::tracee_of(&inner) else {
        // Not traced: a stop is the process's job stop, which its other
        // threads make; an interrupt with no tracer is nothing to wait on.
        return false;
    };
    let kind = if stop {
        let info = linux_object::signal::SigInfo::from_user(
            linux_object::signal::Signal::SIGSTOP,
            0,
            0,
            linux_object::signal::SignalCode::USER,
        );
        t.state().siginfo = Some(info);
        Some(StopKind::Signal(
            linux_object::signal::Signal::SIGSTOP as u8,
        ))
    } else {
        ptrace::owed_interrupt(&t)
    };
    if let Some(kind) = kind {
        let _ = ptrace::stop(&inner, &t, kind).await;
    } else {
        // An interrupt that is no longer owed: do not spin on it.
        t.state().interrupt = false;
    }
    false
}

pub(super) async fn worker_loop(thread: &CurrentThread, s: Start) {
    let ring = s.ring;
    let w = s.worker;
    let mut running: FuturesUnordered<Pin<Box<dyn Future<Output = ()> + Send + '_>>> =
        FuturesUnordered::new();
    let mut idle_since = kernel_hal::timer::timer_now();
    // Its process is going: what it ran is done for.
    let mut stopping = false;
    loop {
        let seen = w.notify.gen();
        let jobs: Vec<Job> = if w.hold.load(Ordering::Acquire) == 0 {
            w.queue.lock().drain(..).collect()
        } else {
            Vec::new()
        };
        for job in jobs {
            let Ok(work) = job.downcast::<Work>() else {
                continue;
            };
            let ring = ring.clone();
            let w2 = w.clone();
            let thread_fn = s.thread_fn;
            let entry = s.syscall_entry;
            running.push(Box::pin(async move {
                let mut sc = Syscall {
                    thread,
                    thread_fn,
                    syscall_entry: entry,
                };
                match *work {
                    Work::Chain(c) => sc.run_chain_async(&ring, c).await,
                    Work::Drain => drain_pump(&ring, &w2).await,
                }
            }));
        }
        if worker_should_stop(thread, &ring) {
            stopping = true;
            break;
        }
        let now = kernel_hal::timer::timer_now();
        if running.is_empty() {
            if now >= idle_since + WORKER_IDLE {
                let q = w.queue.lock();
                if q.is_empty() {
                    w.alive.store(false, Ordering::Release);
                    drop(q);
                    break;
                }
                // Work held by a submission in progress: wait for it below.
                if w.hold.load(Ordering::Acquire) == 0 {
                    continue;
                }
            }
        } else {
            idle_since = now;
        }
        let tick = kernel_hal::thread::sleep_until(now + WORKER_IDLE);
        futures::pin_mut!(tick);
        let wake = select(w.notify.changed(seen), tick);
        // An empty FuturesUnordered is ready at once (None): waiting on it
        // would spin, and each turn arms another timer.
        let r = if running.is_empty() {
            io_wait(thread, wake).await.map(|_| ())
        } else {
            let next = running.next();
            io_wait(thread, select(next, wake)).await.map(|_| ())
        };
        if r.is_err() && io_signals(thread).await {
            stopping = true;
            break;
        }
        if running.is_empty() {
            idle_since = kernel_hal::timer::timer_now();
        }
    }
    drop(running);
    if stopping && !ring.closed.load(Ordering::Acquire) {
        orphan_requests(&ring, thread.proc().id());
    }
    if w.alive.swap(false, Ordering::AcqRel) {
        // Died with work queued: it fails.
        let jobs: Vec<Job> = w.queue.lock().drain(..).collect();
        for j in jobs {
            if let Ok(work) = j.downcast::<Work>() {
                if let Work::Chain(c) = *work {
                    fail_chain(&ring, c, neg(LxError::ECANCELED));
                }
            }
        }
    }
}

/// Start what waits behind a drain once everything submitted before it has
/// completed, in order (`io_queue_deferred`).
pub(super) async fn drain_pump(ring: &Arc<Ring>, w: &Arc<Worker>) {
    static PUMPING: AtomicBool = AtomicBool::new(false);
    let _ = &PUMPING;
    loop {
        let seen = ring.posted.gen();
        let next = {
            let mut d = ring.drain.lock();
            let Some(front) = d.front() else {
                return;
            };
            let ready = match front.downcast_ref::<Work>() {
                Some(Work::Chain(c)) => !c.drains() || !ring.older_inflight(c.first_seq()),
                _ => true,
            };
            if ready {
                d.pop_front()
            } else {
                None
            }
        };
        match next {
            Some(job) => {
                w.queue.lock().push_back(job);
                w.notify.notify();
            }
            None => {
                if ring.closed.load(Ordering::Acquire) {
                    return;
                }
                ring.posted.changed(seen).await;
            }
        }
    }
}

/// The SQPOLL thread: submits what the process puts in the SQ without a
/// syscall, and sleeps with `IORING_SQ_NEED_WAKEUP` set after `sq_thread_idle`
/// with nothing to do.
pub(super) async fn sqpoll_loop(thread: &CurrentThread, s: Start) {
    let ring = s.ring;
    let mut sc = Syscall {
        thread,
        thread_fn: s.thread_fn,
        syscall_entry: s.syscall_entry,
    };
    let idle = Duration::from_millis(s_idle(&ring));
    let mut last_work = kernel_hal::timer::timer_now();
    loop {
        use zircon_object::task::ThreadState;
        if matches!(thread.state(), ThreadState::Dying | ThreadState::Dead)
            || thread.proc().has_exited()
            || ring.closed.load(Ordering::Acquire)
            || worker_should_stop(thread, &ring)
        {
            break;
        }
        let seen = ring.sq_moved.gen();
        if ring.enabled.load(Ordering::Acquire) && ring.sq_pending() > 0 {
            let n = ring.sq_pending();
            ring.sq_busy.store(true, Ordering::Release);
            sc.submit(&ring, n).await;
            ring.sq_busy.store(false, Ordering::Release);
            ring.sq_moved.notify();
            last_work = kernel_hal::timer::timer_now();
            continue;
        }
        let now = kernel_hal::timer::timer_now();
        if now < last_work + idle {
            // Spin briefly, as the SQPOLL thread polls: a short sleep.
            let sleep = kernel_hal::thread::sleep_until(now + Duration::from_micros(200));
            futures::pin_mut!(sleep);
            let r = io_wait(thread, select(ring.sq_moved.changed(seen), sleep)).await;
            if r.is_err() && io_signals(thread).await {
                break;
            }
            continue;
        }
        ring.sq_flags(IORING_SQ_NEED_WAKEUP, 0);
        if ring.sq_pending() > 0 {
            ring.sq_flags(0, IORING_SQ_NEED_WAKEUP);
            continue;
        }
        let tick = kernel_hal::thread::sleep_until(now + Duration::from_millis(1000));
        futures::pin_mut!(tick);
        let r = io_wait(thread, select(ring.sq_moved.changed(seen), tick)).await;
        ring.sq_flags(0, IORING_SQ_NEED_WAKEUP);
        if r.is_err() && io_signals(thread).await {
            break;
        }
        last_work = kernel_hal::timer::timer_now();
    }
    *ring.sqpoll.lock() = None;
    ring.posted.notify();
}

pub(super) fn s_idle(ring: &Ring) -> u64 {
    ring.sq_thread_idle_ms as u64
}
