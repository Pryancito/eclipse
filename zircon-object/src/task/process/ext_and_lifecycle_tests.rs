use super::*;
use crate::object::KernelObject;
use crate::signal::Event;
use crate::task::*;

fn proc() -> Arc<Process> {
    Process::create(&Job::root(), "proc").expect("failed to create process")
}

// ------------------------------------------------------- the ext guards

/// The guard is an 8-byte pattern a human reads out of a crash dump, so
/// what it has to be is legible: `EXTCANRY` in ASCII. A guard that is just
/// "some constant" cannot be recognised in a hex window, which is the only
/// place it is ever seen.
#[test]
fn the_guard_pattern_is_the_word_a_dump_can_be_read_for() {
    assert_eq!(&EXT_CANARY.to_be_bytes(), b"EXTCANRY");
}

/// Both guards come up intact, and both are the pattern. This is the
/// baseline every sighting has been measured against: the guards have
/// always come back whole, which is what says the writer addresses `ext`
/// exactly rather than overrunning into it.
#[test]
fn a_fresh_process_has_both_guards_whole() {
    let proc = proc();
    assert_eq!(proc.ext_canaries(), (true, true));
    assert_eq!(proc.ext_canary_values(), (EXT_CANARY, EXT_CANARY));
}

/// The snapshot is taken at construction and nothing has run since, so the
/// field must still read exactly as it was recorded. A verdict of anything
/// but `Intact` here would mean the snapshot and the reader disagree about
/// the field, and every later report would be measured against a lie.
#[test]
fn a_fresh_process_has_not_drifted() {
    let proc = proc();
    assert_eq!(proc.ext_fat(), proc.ext_born());
    assert_eq!(proc.ext_drift(), ExtDrift::Intact);
    assert!(!proc.ext_drift().moved());
}

/// Which word is which. `ext_fat` answers `(data, vtable)` in that order,
/// and the whole diagnostic turns on it: the data word is the one a
/// successful `downcast_ref` hands back and nothing checks, so asking
/// about the wrong half would clear exactly the case that must be caught.
/// The data pointer is taken the other way round here -- casting the fat
/// pointer to a thin one -- so this does not merely repeat the line it
/// pins.
#[test]
fn the_first_word_of_the_pair_is_the_data_pointer() {
    let proc = proc();
    let data = &*proc.ext as *const (dyn Any + Send + Sync) as *const u8 as usize;
    let (fat_data, fat_vtable) = proc.ext_fat();
    assert_eq!(fat_data, data, "the first word is not the data pointer");
    assert_ne!(
        fat_vtable, data,
        "the second word is the vtable, not the data again"
    );
    assert_eq!(proc.ext_born().0, data, "and the snapshot keeps that order");
}

/// Each process's `ext` has storage of its own, which is what makes a
/// comparison of data words mean anything: the word is an address nobody
/// else was given, so finding another one there is a write that happened.
///
/// It takes a real payload to see that. `Process::create` installs `()`,
/// and a zero-sized `Box` allocates nothing: every such process carries
/// the same data word, so the only `ext` whose address says anything is
/// one a `create_with_ext` actually put something in -- which is what the
/// kernel does, with a `LinuxProcess`.
#[test]
fn each_process_has_its_ext_at_an_address_of_its_own() {
    let job = Job::root();
    let one = Process::create_with_ext(&job, "one", 0x1111_2222_3333_4444u64).unwrap();
    let two = Process::create_with_ext(&job, "two", 0x5555_6666_7777_8888u64).unwrap();

    assert_ne!(
        one.ext_fat().0,
        two.ext_fat().0,
        "two processes were handed the same ext address"
    );
    assert_eq!(one.ext_drift(), ExtDrift::Intact);
    assert_eq!(two.ext_drift(), ExtDrift::Intact);
    // And the snapshot is per process, not a static.
    assert_ne!(one.ext_born().0, two.ext_born().0);
}

/// `vtable_info` dereferences what it is given, so the two guards in front
/// of it are the whole safety of the function: it runs on a panic path,
/// where a second fault means the report is never printed. Everything that
/// could not be a kernel vtable has to be refused BEFORE the read -- a
/// null, a small integer, a userspace address, and anything not
/// word-aligned.
#[test]
fn a_pointer_that_could_not_be_a_vtable_is_refused_before_it_is_read() {
    for bogus in [0usize, 8, 0x1000, 0x7fff_ffff_ffff_fff8] {
        assert_eq!(vtable_info(bogus), None, "{:#x} was not refused", bogus);
    }
    // Kernel-half but misaligned: the other guard, on its own.
    for odd in [1usize, 2, 4, 7] {
        let addr = 0xffff_8000_0000_0000usize + odd;
        assert_eq!(vtable_info(addr), None, "{:#x} was not refused", addr);
    }
}

// --------------------------------------------------------- the lifecycle

/// A process that has exited is never set running again. `exit` on a
/// process with no threads runs the whole teardown at once -- address
/// space cleared, termination latched, out of its job -- and a forked
/// child is published to its job BEFORE it has a thread, so a concurrent
/// kill can land exactly there. Stamping `Running` over that gave a
/// process both running and terminated: in no job, invisible to the
/// reaper, with its address space already gone.
#[test]
fn a_process_that_has_exited_is_never_set_running_again() {
    let proc = proc();
    assert!(proc.set_status_running(), "a fresh process starts");
    proc.exit(5);

    assert!(
        !proc.set_status_running(),
        "the caller was not told the child is already dead"
    );
    let info = proc.get_info();
    assert!(info.has_exited, "{:?}", proc.status());
    assert_eq!(info.return_code, 5, "the exit code was overwritten");
    assert_eq!(proc.exit_code(), Some(5));
    assert!(proc.has_exited());
}

/// The first exit code is the one on file. A second `exit` -- the
/// teardown racing a kill, or a kill that arrives after the program has
/// said what it was exiting with -- must not replace it, or the parent's
/// `wait4` reads a status the child never asked for.
#[test]
fn the_first_exit_code_is_the_one_the_parent_reads() {
    let proc = proc();
    proc.exit(5);
    proc.exit(7);
    assert_eq!(proc.exit_code(), Some(5));
    assert!(proc.has_exited());
    assert_eq!(proc.get_info().return_code, 5);
}

/// When the last thread leaves a process nobody called `exit` on, the
/// process exits with the code that thread said it was exiting with, or 0
/// if none did. Two threads calling `_exit` at once can each see the other
/// still there, so neither calls `exit`, and this is the only place the
/// code gets on file.
#[test]
fn the_last_thread_out_leaves_the_hinted_code_or_zero() {
    let quiet = proc();
    Thread::create(&quiet, "only")
        .expect("failed to create thread")
        .terminate_abandoned();
    assert_eq!(quiet.exit_code(), Some(0), "nothing was hinted");

    let hinted = proc();
    let first = Thread::create(&hinted, "first").expect("failed to create thread");
    let last = Thread::create(&hinted, "last").expect("failed to create thread");
    hinted.hint_exit_code(3);
    first.terminate_abandoned();
    assert_eq!(hinted.exit_code(), None, "a thread is still in it");
    assert!(
        !hinted.has_exited(),
        "the lock-free flag agrees with the status"
    );
    last.terminate_abandoned();
    assert_eq!(hinted.exit_code(), Some(3));
    assert!(hinted.has_exited(), "set where the status becomes Exited");
}

/// The first thread's first argument is the handle `zx_process_start` gave
/// the process, so that handle has to be in the process when the thread
/// runs. A start that fails runs nothing that could ever close it, so there
/// it is taken back out.
#[async_std::test]
async fn the_first_handle_is_kept_by_a_start_and_taken_back_by_a_failed_one() {
    async fn body(thread: CurrentThread) {
        let cx = thread.wait_for_run().await;
        thread.put_context(cx);
    }
    async fn terminated(thread: &Arc<Thread>) {
        let object: Arc<dyn KernelObject> = thread.clone();
        async_std::future::timeout(
            core::time::Duration::from_secs(3),
            object.wait_signal(Signal::THREAD_TERMINATED),
        )
        .await
        .expect("the thread never terminated");
    }

    let started = proc();
    let thread = Thread::create(&started, "first").expect("failed to create thread");
    let arg = Event::new();
    // Suspended, so the body cannot run to the end -- the process exiting
    // and closing its handles -- before they are counted.
    thread.suspend();
    started
        .start(
            &thread,
            1,
            4,
            Some(Handle::new(arg.clone(), Rights::DEFAULT_EVENT)),
            0,
            |thread| Box::pin(body(thread)),
        )
        .expect("failed to start the process");
    assert_eq!(
        started.count_handles_to(arg.id()),
        1,
        "the first argument names a handle the process does not have"
    );
    thread.resume();
    terminated(&thread).await;

    // A thread that has already started is the one way to make the start
    // fail after the handle went in.
    let refused = proc();
    let thread = Thread::create(&refused, "first").expect("failed to create thread");
    thread.suspend();
    thread.start(|thread| Box::pin(body(thread))).unwrap();
    let arg = Event::new();
    let res = refused.start(
        &thread,
        1,
        4,
        Some(Handle::new(arg.clone(), Rights::DEFAULT_EVENT)),
        0,
        |thread| Box::pin(body(thread)),
    );
    assert_eq!(res.err(), Some(ZxError::BAD_STATE));
    assert_eq!(
        refused.count_handles_to(arg.id()),
        0,
        "a failed start left its handle behind"
    );
    thread.resume();
    terminated(&thread).await;
}

/// Termination is published when the status is, not when the last thread
/// finally dies: a thread parked in a blocking syscall never observes
/// `Dying`, and with the signal deferred the parent slept for ever on a
/// child whose status was already on file.
#[test]
fn exiting_publishes_termination_at_once() {
    let proc = proc();
    assert!(!proc.signal().contains(Signal::PROCESS_TERMINATED));
    proc.exit(0);
    assert!(
        proc.signal().contains(Signal::PROCESS_TERMINATED),
        "the parent's wait4 has nothing to wake on"
    );
}

/// ... for a Linux process, which is the one whose threads can sit in a
/// blocking syscall: with a thread still alive the signal is up as soon
/// as the status is.
#[test]
fn a_linux_process_publishes_termination_before_its_threads_are_gone() {
    struct LinuxExt;
    let root = Job::root();
    let proc = Process::create_with_ext(&root, "linux", LinuxExt).expect("process");
    let _thread = Thread::create(&proc, "t").expect("thread");
    proc.exit(0);
    assert!(proc.signal().contains(Signal::PROCESS_TERMINATED));
}

/// Termination work runs once the signal is up, with the object's lock
/// let go: work that touches the process's own object (here, adding a
/// signal callback, which takes that lock) would wait for ever on its
/// own CPU if it ran under it, as a signal callback does.
#[test]
fn termination_work_runs_after_the_signal_and_outside_the_lock() {
    use core::sync::atomic::AtomicUsize;
    struct LinuxExt;
    let root = Job::root();
    let proc = Process::create_with_ext(&root, "linux", LinuxExt).expect("process");
    let _thread = Thread::create(&proc, "t").expect("thread");
    static RAN: AtomicUsize = AtomicUsize::new(0);
    let weak = Arc::downgrade(&proc);
    proc.add_termination_work(Box::new(move || {
        let proc = weak.upgrade().expect("alive while it terminates");
        assert!(proc.signal().contains(Signal::PROCESS_TERMINATED));
        proc.add_signal_callback(Box::new(|_| true));
        RAN.fetch_add(1, Ordering::SeqCst);
    }));
    assert_eq!(RAN.load(Ordering::SeqCst), 0, "not before the exit");
    proc.exit(0);
    assert_eq!(RAN.load(Ordering::SeqCst), 1);
    proc.exit(0);
    assert_eq!(RAN.load(Ordering::SeqCst), 1, "once");
    // Asked for after the termination: at once.
    proc.add_termination_work(Box::new(|| {
        RAN.fetch_add(10, Ordering::SeqCst);
    }));
    assert_eq!(RAN.load(Ordering::SeqCst), 11);
}

/// A Zircon process is terminated when its last thread is gone, and its
/// tests read the kernel by that: `ProcessTest.GetInfoRuntime` waits for
/// ZX_PROCESS_TERMINATED and then expects ZX_INFO_TASK_RUNTIME to be
/// stable, which it is not while a killed thread is still running down.
#[test]
fn a_zircon_process_publishes_termination_when_its_last_thread_is_gone() {
    extern crate std;
    let root = Job::root();
    let proc = Process::create(&root, "zircon").expect("process");
    let thread = Thread::create(&proc, "t").expect("thread");
    // A running thread, parked in the kernel until released: the kill
    // marks it dying but it only leaves when its body does. (A thread's
    // body is a plain `fn`, so the receiver travels through a static.)
    static PARKED: Mutex<Option<Receiver<()>>> = Mutex::new(None);
    fn parked_body(
        current: CurrentThread,
    ) -> core::pin::Pin<Box<dyn core::future::Future<Output = ()> + Send + 'static>> {
        Box::pin(async move {
            if let Some(parked) = PARKED.lock().take() {
                let _ = parked.await;
            }
            drop(current);
        })
    }
    let (release, parked) = oneshot::channel::<()>();
    *PARKED.lock() = Some(parked);
    proc.start(&thread, 1, 4, None, 2, parked_body)
        .expect("start");
    proc.exit(0);
    assert!(
        !proc.signal().contains(Signal::PROCESS_TERMINATED),
        "terminated with a thread still alive"
    );
    release.send(()).expect("the body is parked on this");
    let start = std::time::Instant::now();
    while !proc.signal().contains(Signal::PROCESS_TERMINATED)
        && start.elapsed() < core::time::Duration::from_secs(5)
    {
        std::thread::sleep(core::time::Duration::from_millis(5));
    }
    assert!(proc.signal().contains(Signal::PROCESS_TERMINATED));
    assert_eq!(thread.state(), ThreadState::Dead);
}

/// A Zircon thread that was created but never started has no body to
/// leave the process through. Killed, it goes at once, so the process it
/// was the last member of terminates; and starting it afterwards is
/// BAD_STATE, as in Zircon, never a body for a thread that is gone. (A
/// Linux one stays `Dying` and leaves through the body `clone` gives it
/// a few steps later: `a_linux_thread_killed_before_it_starts_never_reaches_user_mode`.)
#[test]
fn killing_a_process_terminates_the_threads_it_never_started() {
    let root = Job::root();
    let proc = Process::create(&root, "zircon").expect("process");
    let thread = Thread::create(&proc, "unstarted").expect("thread");
    proc.exit(0);
    assert!(
        proc.signal().contains(Signal::PROCESS_TERMINATED),
        "a thread that never ran kept the process alive"
    );
    assert_eq!(thread.state(), ThreadState::Dead);
    assert_eq!(
        thread.start(|current| Box::pin(async move { drop(current) })),
        Err(ZxError::BAD_STATE)
    );
}

// ------------------------------------------------------- the handle table

/// Every id the mask admits still fits in a handle value. The value is the
/// id shifted up two with the low bits set, so a mask one bit wider would
/// shift its top bit off the end of the `u32` and hand out a value that
/// belongs to another id -- which is the wrap bug all over again, with no
/// counter to blame.
#[test]
fn every_id_the_mask_admits_still_fits_in_a_handle_value() {
    assert!(
        HANDLE_ID_MASK <= u32::MAX >> 2,
        "an id of {:#x} loses its top bits in the shift",
        HANDLE_ID_MASK
    );
    assert_eq!(
        (HANDLE_ID_MASK << 2) | 0x3,
        u32::MAX,
        "and the widest id is the widest value"
    );
}

/// Closing a handle wakes whoever was waiting on it. `zx_object_wait_one`
/// parks with a cancel token taken from the table, and the send on the way
/// out is what turns a closed handle into a cancelled wait instead of a
/// wait that never ends.
#[test]
fn closing_a_handle_fires_the_cancel_token_taken_from_it() {
    let proc = proc();
    let value = proc
        .add_handle(Handle::new(Event::new(), Rights::DEFAULT_EVENT))
        .unwrap();
    let mut token = proc.get_cancel_token(value).unwrap();
    assert_eq!(token.try_recv(), Ok(None), "nothing has happened yet");

    proc.remove_handle(value).unwrap();

    assert_eq!(
        token.try_recv(),
        Ok(Some(())),
        "the wait parked on that handle was never told"
    );
}

/// A token whose wait is over leaves the handle's queue instead of
/// staying there until the handle closes: a long-lived handle waited on
/// in a loop used to keep every sender ever taken (4.2 million of them
/// by the time the x86_64 core-tests boot ran out of heap).
#[test]
fn finished_waits_do_not_pile_up_on_their_handle() {
    let proc = proc();
    let value = proc
        .add_handle(Handle::new(Event::new(), Rights::DEFAULT_EVENT))
        .unwrap();
    for _ in 0..10_000 {
        drop(proc.get_cancel_token(value).unwrap());
    }
    let pending = proc.inner.lock().pending_cancel_tokens(value);
    assert!(
        pending <= 2 * super::PRUNE_CANCEL_TOKENS_AT,
        "{} senders kept for waits that are over",
        pending
    );
}

/// With many live waits on one handle, finished tokens still cost
/// constant time each: the sweep is scheduled by what the last one kept,
/// not by the queue's length, which with 4095 live waits sat at a power
/// of two after every push and was scanned whole on every call.
#[test]
fn live_waits_do_not_make_every_new_token_a_sweep() {
    let proc = proc();
    let value = proc
        .add_handle(Handle::new(Event::new(), Rights::DEFAULT_EVENT))
        .unwrap();
    let live: Vec<_> = (0..4095)
        .map(|_| proc.get_cancel_token(value).unwrap())
        .collect();
    for _ in 0..10_000 {
        drop(proc.get_cancel_token(value).unwrap());
    }
    let inner = proc.inner.lock();
    let sweeps = inner.cancel_token_sweeps(value);
    assert!(sweeps <= 12, "{} sweeps for 14095 tokens", sweeps);
    assert!(
        inner.pending_cancel_tokens(value) < 4095 * 3,
        "{} senders kept for {} live waits",
        inner.pending_cancel_tokens(value),
        live.len()
    );
}

/// The sweep only takes what is finished: a token whose wait is still
/// parked is still told when its handle closes.
#[test]
fn a_live_wait_survives_the_sweep_and_is_still_cancelled() {
    let proc = proc();
    let value = proc
        .add_handle(Handle::new(Event::new(), Rights::DEFAULT_EVENT))
        .unwrap();
    let mut live = proc.get_cancel_token(value).unwrap();
    for _ in 0..10_000 {
        drop(proc.get_cancel_token(value).unwrap());
    }
    assert_eq!(live.try_recv(), Ok(None));
    proc.remove_handle(value).unwrap();
    assert_eq!(
        live.try_recv(),
        Ok(Some(())),
        "the sweep took a wait that was still parked"
    );
}

/// A handle written into a channel is still a live handle, and the wait
/// parked on it goes on: it ends when the handle is read out into a
/// table again (Zircon makes a new handle there and destroys the one
/// the wait was on), or when the message carrying it is thrown away.
/// `HandleTransferTest.CancelsWait` checks the waiter is still blocked
/// after the write and cancelled by the read.
#[test]
fn a_handle_in_transit_keeps_its_wait_until_it_arrives_or_dies() {
    let writer = proc();
    let reader = proc();
    let value = writer
        .add_handle(Handle::new(Event::new(), Rights::DEFAULT_EVENT))
        .unwrap();
    let mut token = writer.get_cancel_token(value).unwrap();
    let in_transit = writer.remove_handle(value).unwrap();
    assert_eq!(
        token.try_recv(),
        Ok(None),
        "written into a channel: still waiting"
    );

    reader.add_handle(in_transit).unwrap();
    assert_eq!(token.try_recv(), Ok(Some(())), "read out: the wait is over");

    let value = writer
        .add_handle(Handle::new(Event::new(), Rights::DEFAULT_EVENT))
        .unwrap();
    let mut token = writer.get_cancel_token(value).unwrap();
    let in_transit = writer.remove_handle(value).unwrap();
    assert_eq!(token.try_recv(), Ok(None));
    drop(in_transit);
    assert_eq!(
        token.try_recv(),
        Ok(Some(())),
        "the message was thrown away: over too"
    );
}

/// A value that names nothing answers `BAD_HANDLE`, like every other way
/// of asking the table about a value. `zx_object_wait_one` takes its cancel
/// token before it parks, so this is the error a program gets for waiting
/// on a handle it already closed, and it has to be the same one
/// `zx_object_get_info` would have given it.
#[test]
fn a_cancel_token_for_a_value_that_names_nothing_is_a_bad_handle() {
    let proc = proc();
    let value = proc
        .add_handle(Handle::new(Event::new(), Rights::DEFAULT_EVENT))
        .unwrap();
    assert_eq!(
        proc.get_cancel_token(value + 4).err(),
        Some(ZxError::BAD_HANDLE)
    );
    proc.remove_handle(value).unwrap();
    assert_eq!(
        proc.get_cancel_token(value).err(),
        Some(ZxError::BAD_HANDLE)
    );
}

/// `ZX_INFO_HANDLE_COUNT` counts the handles to ONE object, and the table
/// holds handles to others.
#[test]
fn the_handle_count_is_the_handles_to_that_object_and_no_others() {
    let proc = proc();
    let counted = Event::new();
    let other = Event::new();
    assert_eq!(proc.count_handles_to(counted.id()), 0);
    proc.add_handle(Handle::new(counted.clone(), Rights::DEFAULT_EVENT))
        .unwrap();
    proc.add_handle(Handle::new(other, Rights::DEFAULT_EVENT))
        .unwrap();
    let second = proc
        .add_handle(Handle::new(counted.clone(), Rights::DEFAULT_EVENT))
        .unwrap();

    assert_eq!(proc.count_handles_to(counted.id()), 2);

    proc.remove_handle(second).unwrap();
    assert_eq!(proc.count_handles_to(counted.id()), 1);
}

// --------------------------------------------------------- the informers

/// `debugger_attached` is about the DEBUG exceptionate. A process's own
/// exception channel is what a crash handler takes; the debugger's is the
/// one `zx_object_get_info` reports, and a debugger seen where there is
/// none sends a tool looking for a channel nobody is holding.
#[test]
fn the_debugger_flag_reads_the_debug_channel_and_not_the_other_one() {
    let proc = proc();
    assert!(!proc.get_info().debugger_attached);

    let _ordinary = proc
        .exceptionate()
        .create_channel(Rights::DEFAULT_CHANNEL)
        .unwrap();
    assert!(
        !proc.get_info().debugger_attached,
        "an exception channel is not a debugger"
    );

    let _debug = proc
        .debug_exceptionate()
        .create_channel(Rights::DEFAULT_CHANNEL)
        .unwrap();
    assert!(proc.get_info().debugger_attached);
}

/// The CPU time of the threads that have already gone ADDS UP. It is
/// credited one thread at a time as each exits, so a store rather than an
/// add would leave the process reporting only its last dead thread --
/// and the figure is what `ZX_INFO_TASK_RUNTIME` and `times()` are built
/// out of.
#[test]
fn the_time_of_dead_threads_adds_up_instead_of_replacing() {
    let proc = proc();
    assert_eq!(
        (proc.dead_threads_time(), proc.dead_threads_sys_time()),
        (0, 0)
    );

    proc.dead_threads_time_add(100);
    proc.dead_threads_time_add(40);
    proc.dead_threads_sys_time_add(7);
    proc.dead_threads_sys_time_add(3);

    assert_eq!(
        proc.dead_threads_time(),
        140,
        "a thread's time went missing"
    );
    assert_eq!(proc.dead_threads_sys_time(), 10);
}

/// And the two counters are not the same counter: kernel time is a part of
/// the total, reported separately, so one reading the other would make
/// every process look like it spent all its time in the kernel.
#[test]
fn user_and_kernel_time_are_two_counters() {
    let proc = proc();
    proc.dead_threads_time_add(100);
    assert_eq!(proc.dead_threads_sys_time(), 0, "they are the same counter");
    proc.dead_threads_sys_time_add(7);
    assert_eq!(proc.dead_threads_time(), 100);
    assert_eq!(proc.dead_threads_sys_time(), 7);
}
