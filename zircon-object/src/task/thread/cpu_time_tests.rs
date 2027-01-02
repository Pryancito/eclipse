//! The CPU time a process reports is its threads': the ones running and the
//! ones gone, user and kernel, and none of it twice or never.
//!
//! The poll that finishes a thread is the one that took it off its process's
//! list (`CurrentThread::drop` runs inside it), so what that poll measured in
//! the kernel used to be credited to a thread nobody added up any more: a
//! process whose life was one poll, the `fork`/`exec`/`exit` of most of what
//! a shell runs, had used no kernel time at all.

extern crate std;

use super::*;
use crate::object::KernelObject;
use crate::task::Job;

#[test]
fn a_process_counts_its_running_threads_and_its_gone_ones() {
    let proc = Process::create(&Job::root(), "cpu").unwrap();
    let (running, gone) = (
        Thread::create(&proc, "running").unwrap(),
        Thread::create(&proc, "gone").unwrap(),
    );
    running.time_add(5_000);
    running.sys_time_add(1_000);
    gone.time_add(7_000);
    gone.sys_time_add(2_000);

    assert_eq!(proc.cpu_time_ns(), (12_000, 3_000));
    gone.terminate_abandoned();
    assert_eq!(
        proc.cpu_time_ns(),
        (12_000, 3_000),
        "a thread's time moved when it left"
    );
    running.terminate_abandoned();
    assert_eq!(proc.cpu_time_ns(), (12_000, 3_000));
}

/// ... for a Linux process (one with an extension): its `getrusage` is not
/// held to a frozen figure once the status is on file.
#[test]
fn the_poll_that_ends_a_thread_counts_for_its_process() {
    struct LinuxExt;
    let proc = Process::create_with_ext(&Job::root(), "cpu", LinuxExt).unwrap();
    let thread = Thread::create(&proc, "last").unwrap();
    let current = CurrentThread(thread.clone());
    let mut switch = ThreadSwitchFuture::new(
        thread,
        Box::pin(async move {
            let start = std::time::Instant::now();
            while start.elapsed() < Duration::from_millis(2) {}
            drop(current);
        }),
    );

    // One poll, inside a task: the host's current thread is a task-local.
    let polled = async_std::task::block_on(core::future::poll_fn(|cx| {
        Poll::Ready(Pin::new(&mut switch).poll(cx))
    }));

    assert!(polled.is_ready());
    let (_, kernel) = proc.cpu_time_ns();
    assert!(
        kernel >= 2_000_000,
        "the last poll's {} ns of kernel time went to a thread that had left",
        kernel
    );
}

/// A Zircon process is terminated in the poll that ends its last thread,
/// and ZX_INFO_TASK_RUNTIME is frozen from then on: the kernel time of that
/// poll is not added behind the signal's back (`ProcessTest.GetInfoRuntimeV1`
/// read two different figures from a terminated process, 1 boot of 12).
#[test]
fn the_poll_that_ends_a_zircon_process_leaves_its_runtime_where_the_signal_found_it() {
    let proc = Process::create(&Job::root(), "cpu").unwrap();
    let thread = Thread::create(&proc, "last").unwrap();
    thread.time_add(7_000);
    thread.sys_time_add(500);
    let current = CurrentThread(thread.clone());
    let mut switch = ThreadSwitchFuture::new(
        thread,
        Box::pin(async move {
            let start = std::time::Instant::now();
            while start.elapsed() < Duration::from_millis(2) {}
            drop(current);
        }),
    );
    let polled = async_std::task::block_on(core::future::poll_fn(|cx| {
        Poll::Ready(Pin::new(&mut switch).poll(cx))
    }));
    assert!(polled.is_ready());
    assert!(proc.signal().contains(Signal::PROCESS_TERMINATED));
    assert_eq!(
        proc.cpu_time_ns(),
        (7_000, 500),
        "the last poll's kernel time moved a terminated process's runtime"
    );
}

/// ... and only that poll: a worker that leaves siblings behind ends in a
/// ready poll too, and its kernel time is the process's like any other
/// thread's. Dropped, a Zircon process of short-lived workers reported no
/// kernel time at all.
#[test]
fn the_poll_that_ends_a_worker_still_counts_for_its_zircon_process() {
    let proc = Process::create(&Job::root(), "cpu").unwrap();
    let main = Thread::create(&proc, "main").unwrap();
    let worker = Thread::create(&proc, "worker").unwrap();
    let current = CurrentThread(worker.clone());
    let mut switch = ThreadSwitchFuture::new(
        worker,
        Box::pin(async move {
            let start = std::time::Instant::now();
            while start.elapsed() < Duration::from_millis(2) {}
            drop(current);
        }),
    );
    let polled = async_std::task::block_on(core::future::poll_fn(|cx| {
        Poll::Ready(Pin::new(&mut switch).poll(cx))
    }));
    assert!(polled.is_ready());
    assert!(!proc.signal().contains(Signal::PROCESS_TERMINATED));
    let (_, kernel) = proc.cpu_time_ns();
    assert!(
        kernel >= 2_000_000,
        "the worker's last poll's {} ns of kernel time went nowhere",
        kernel
    );
    main.terminate_abandoned();
    assert!(proc.signal().contains(Signal::PROCESS_TERMINATED));
    assert_eq!(proc.cpu_time_ns().1, kernel, "moved after termination");
}

/// A thread put down in the middle of its poll -- it waits for a driver in
/// another process -- did not run while it waited: the poll that spans the
/// wait counts what ran around it, and not the wait. A program that draws
/// through a served GPU read as a full CPU of kernel time, most of it spent
/// waiting for the driver's answers.
#[test]
fn what_a_thread_waits_put_down_inside_a_poll_is_not_its_cpu_time() {
    struct LinuxExt;
    let proc = Process::create_with_ext(&Job::root(), "cpu", LinuxExt).unwrap();
    let thread = Thread::create(&proc, "waits").unwrap();
    let waiter = thread.clone();
    let current = CurrentThread(thread.clone());
    let mut switch = ThreadSwitchFuture::new(
        thread,
        Box::pin(async move {
            let start = std::time::Instant::now();
            while start.elapsed() < Duration::from_millis(2) {}
            // Put down for 60 ms, as `SyncWait` reports it when it ends.
            let down = std::time::Instant::now();
            std::thread::sleep(Duration::from_millis(60));
            waiter.resume_on_this_cpu(down.elapsed());
            drop(current);
        }),
    );
    let polled = async_std::task::block_on(core::future::poll_fn(|cx| {
        Poll::Ready(Pin::new(&mut switch).poll(cx))
    }));
    assert!(polled.is_ready());
    let (_, kernel) = proc.cpu_time_ns();
    assert!(
        kernel >= 2_000_000,
        "what ran around the wait is still counted: {} ns",
        kernel
    );
    assert!(
        kernel < 40_000_000,
        "the 60 ms the thread waited put down were counted as its kernel time: {} ns",
        kernel
    );
}

/// A poll's CPU time is counted when a wait puts its thread down, not when
/// the poll ends, which for a thread waiting on a driver in another process
/// can be seconds of waits later. Counted only at the end, a writer
/// throttled by a served disk left its CPU reading idle for seconds and then
/// gave it more system time than the clock had in one sample: `lunarmon`
/// drew that CPU at 100 % with the CPU asleep (2027-01-02).
#[test]
fn a_poll_put_down_in_a_wait_counts_its_time_then() {
    let proc = Process::create(&Job::root(), "put-down").unwrap();
    let thread = Thread::create(&proc, "writer").unwrap();
    let now = kernel_hal::timer::timer_now().as_nanos() as u64;
    // The poll began 50 ms ago and 10 ms of it were in user mode.
    thread.poll_mark(now - 50_000_000);
    thread.time_add(10_000_000);
    thread.charge_poll_so_far();
    let sys = thread.get_sys_time();
    assert!(
        (40_000_000..40_000_000 + 500_000_000).contains(&sys),
        "the kernel time so far is counted at the wait: {} ns",
        sys
    );
}

/// ... and the wait itself is not: the poll goes on counting from the
/// moment the thread is taken up again.
#[test]
fn the_wait_a_thread_was_put_down_for_is_not_its_cpu_time() {
    let proc = Process::create(&Job::root(), "away").unwrap();
    let thread = Thread::create(&proc, "waiter").unwrap();
    thread.poll_mark(kernel_hal::timer::timer_now().as_nanos() as u64);
    thread.charge_poll_so_far();
    let before = thread.get_sys_time();
    std::thread::sleep(core::time::Duration::from_millis(200));
    thread.resume_on_this_cpu(core::time::Duration::from_millis(200));
    let now = kernel_hal::timer::timer_now().as_nanos() as u64;
    let (user, sys) = thread.poll_since_mark(now);
    assert_eq!(user, 0);
    assert!(sys < 100_000_000, "the 200 ms away counted as {} ns", sys);
    let added = thread.get_sys_time() - before;
    assert!(
        added < 50_000_000,
        "the wait was counted at the taking up: {} ns",
        added
    );
}

/// User time is timed inside the span it belongs to: never more of it than
/// the span, and the rest is kernel time.
#[test]
fn a_stretch_of_a_poll_splits_into_user_and_kernel_time() {
    assert_eq!(poll_split(100, 30), (30, 70));
    assert_eq!(poll_split(100, 0), (0, 100));
    assert_eq!(
        poll_split(100, 130),
        (100, 0),
        "clock skew is not kernel time"
    );
}
