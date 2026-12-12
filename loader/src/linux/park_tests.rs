//! The one place in the kernel that knows a thread has stopped running:
//! the poll of the syscall future answering `Pending`. `MarkBlocked` wraps
//! it, so both the reported thread state and the timeslice hang off these
//! two transitions, and nothing drove the future itself.

use super::*;
use core::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
use zircon_object::task::{Job, ThreadFn};

fn noop_waker() -> Waker {
    unsafe fn clone(_: *const ()) -> RawWaker {
        RawWaker::new(core::ptr::null(), &VTABLE)
    }
    unsafe fn noop(_: *const ()) {}
    static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, noop, noop, noop);
    unsafe { Waker::from_raw(RawWaker::new(core::ptr::null(), &VTABLE)) }
}

/// A thread that has not been `start`ed, so it is `New` and the generic
/// blocked marker will not take on it.
///
/// That is not a corner the tests have to dodge, it is the case that
/// matters: `set_blocked` defers to whatever owns the state, so it also
/// answers false for a thread parked in a futex, a channel or a port wait
/// -- the commonest parks there are. The slice accounting has to see those
/// too, which is why it rides its own flag instead of `marked`.
fn a_thread() -> Arc<Thread> {
    let root = Job::root();
    let proc = Process::create(&root, "proc").expect("un proceso");
    Thread::create(&proc, "thread").expect("un hilo")
}

/// A syscall that parks `pending` times before it answers.
struct ParksThenAnswers {
    pending: usize,
}

impl Future for ParksThenAnswers {
    type Output = usize;
    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<usize> {
        if self.pending == 0 {
            return Poll::Ready(42);
        }
        self.pending -= 1;
        Poll::Pending
    }
}

fn poll_once<F: Future>(fut: Pin<&mut F>) -> Poll<F::Output> {
    let waker = noop_waker();
    fut.poll(&mut Context::from_waker(&waker))
}

#[test]
fn a_syscall_that_answers_at_once_never_looks_like_a_park() {
    let t = a_thread();
    // The common case by a wide margin: `getpid`, a `read` off a warm page
    // cache, a `write` to a pipe with room. It must cost nothing, and above
    // all it must not earn the thread a fresh slice -- a loop of them would
    // then never be preempted.
    let mut fut = MarkBlocked::new(&t, ParksThenAnswers { pending: 0 });
    let fut = unsafe { Pin::new_unchecked(&mut fut) };
    assert_eq!(poll_once(fut), Poll::Ready(42));
    assert!(
        !t.sched_is_parked(),
        "un syscall que contesta a la primera queda marcado como aparcado"
    );
}

#[test]
fn a_syscall_that_parks_says_so_even_when_the_blocked_marker_does_not_take() {
    let t = a_thread();
    let mut fut = MarkBlocked::new(&t, ParksThenAnswers { pending: 1 });
    let mut fut = unsafe { Pin::new_unchecked(&mut fut) };

    assert_eq!(poll_once(fut.as_mut()), Poll::Pending);
    assert_ne!(
        t.state(),
        ThreadState::Blocked,
        "este hilo tenia que ser de los que el marcador generico no coge"
    );
    assert!(
        t.sched_is_parked(),
        "el hilo se duerme sin que la contabilidad del slice se entere"
    );

    assert_eq!(poll_once(fut.as_mut()), Poll::Ready(42));
    assert!(
        !t.sched_is_parked(),
        "el hilo despierta y sigue contando como aparcado, asi que el \
         siguiente poll se regalaria otro slice"
    );
}

#[test]
fn the_thread_gets_a_fresh_slice_the_moment_it_is_polled_again() {
    let t = a_thread();
    // Deja el slice corriendo, como el hilo que estaba en la CPU.
    t.tick_should_preempt();
    let mut fut = MarkBlocked::new(&t, ParksThenAnswers { pending: 1 });
    let mut fut = unsafe { Pin::new_unchecked(&mut fut) };

    assert_eq!(poll_once(fut.as_mut()), Poll::Pending);
    // Aqui el hilo duerme lo que sea: un `read` de disco, un futex, un
    // `nanosleep`. Vuelve con la fecha limite de antes de dormirse, y lo
    // que la suelta es este segundo poll.
    assert_eq!(poll_once(fut.as_mut()), Poll::Ready(42));
    assert!(
        !t.tick_should_preempt(),
        "el primer tick tras despertar le quita la CPU"
    );
}

#[test]
fn a_wait_cancelled_while_parked_does_not_leave_the_flag_behind() {
    let t = a_thread();
    {
        let mut fut = MarkBlocked::new(&t, ParksThenAnswers { pending: 1 });
        let mut fut = unsafe { Pin::new_unchecked(&mut fut) };
        assert_eq!(poll_once(fut.as_mut()), Poll::Pending);
        assert!(t.sched_is_parked());
    }
    // El hilo muere en mitad de la espera, o la llamada se cancela. El flag
    // vive en el hilo y sobrevive al future: si se queda puesto, el proximo
    // syscall que aparque se lo encuentra ya a true y nadie lo empareja.
    assert!(
        !t.sched_is_parked(),
        "una espera cancelada deja el hilo marcado como aparcado para siempre"
    );
}

#[test]
fn parking_twice_is_forgiven_twice() {
    let t = a_thread();
    let mut fut = MarkBlocked::new(&t, ParksThenAnswers { pending: 2 });
    let mut fut = unsafe { Pin::new_unchecked(&mut fut) };

    for _ in 0..2 {
        assert_eq!(poll_once(fut.as_mut()), Poll::Pending);
        assert!(t.sched_is_parked());
    }
    assert_eq!(poll_once(fut.as_mut()), Poll::Ready(42));
    assert!(
        !t.sched_is_parked(),
        "dos aparcadas seguidas dejan la marca puesta"
    );
    assert!(!t.tick_should_preempt());
}

// ---- and the other half: the state on the THREAD ---------------------
//
// Everything above drives `MarkBlocked` over a `New` thread, which is how
// the `parked` flag gets tested on its own: `set_blocked` refuses to move
// anything but `Running`, so the generic mark never takes and only the
// slice bookkeeping is left to look at. The cost is that nothing reached
// the other half of the same `poll` -- `ThreadState::Blocked`, the field
// `/proc/<pid>/status` and `ZX_INFO_THREAD` read. Mutation says so: the
// unmark on resume and the unmark in `Drop` can each be deleted whole and
// the four tests above stay green.

type Body = Pin<Box<dyn Future<Output = ()> + Send>>;

/// Run `body` on a thread that has been `start`ed, so it is `Running` and
/// the generic blocked marker DOES take on it.
///
/// `start` stamps the thread `Running` and then calls `body`
/// SYNCHRONOUSLY, before the future it returns is spawned -- so the
/// assertions go inside `body`, where a panic is the test failing.
fn on_a_running_thread(body: ThreadFn) {
    let proc = Process::create(&Job::root(), "proc").expect("un proceso");
    Thread::create(&proc, "thread")
        .expect("un hilo")
        .start(body)
        .expect("un hilo recien creado arranca");
}

/// Hand the `CurrentThread` back. Dropping one terminates its thread, so
/// it is kept alive until the body's own future runs.
fn gone(ct: CurrentThread) -> Body {
    Box::pin(async move { drop(ct) })
}

/// A syscall that parks has to say so on the thread, and the poll that
/// answers has to take it back.
///
/// Clearing only the local bool would leave the thread reading `Blocked`
/// while it is on the CPU: `S (sleeping)` in `/proc/<pid>/status` for a
/// task that is running, which is the exact confusion `set_blocked` was
/// added to end.
#[test]
fn a_thread_that_wakes_up_is_running_again_on_the_thread_itself() {
    fn body(ct: CurrentThread) -> Body {
        let t = ct.inner();
        assert_eq!(t.state(), ThreadState::Running, "un hilo arrancado corre");

        let mut fut = MarkBlocked::new(&t, ParksThenAnswers { pending: 1 });
        let mut fut = unsafe { Pin::new_unchecked(&mut fut) };
        assert_eq!(poll_once(fut.as_mut()), Poll::Pending);
        assert_eq!(
            t.state(),
            ThreadState::Blocked,
            "el hilo duerme en un syscall y sigue diciendo que corre"
        );

        assert_eq!(poll_once(fut.as_mut()), Poll::Ready(42));
        assert_eq!(
            t.state(),
            ThreadState::Running,
            "el hilo despierta y se queda bloqueado para siempre"
        );
        gone(ct)
    }
    on_a_running_thread(body);
}

/// The same unmark, owed by a syscall that never gets its second poll.
///
/// A cancelled wait -- a `read` the thread is killed out of -- drops the
/// future while the mark is on the thread. The mark lives in the thread
/// and outlives the future, so `Drop` is the only thing that can give it
/// back, and a thread stuck at `Blocked` is one nothing will ever report
/// as running again.
#[test]
fn a_wait_cancelled_while_marked_gives_the_state_back() {
    fn body(ct: CurrentThread) -> Body {
        let t = ct.inner();
        {
            let mut fut = MarkBlocked::new(&t, ParksThenAnswers { pending: 1 });
            let mut fut = unsafe { Pin::new_unchecked(&mut fut) };
            assert_eq!(poll_once(fut.as_mut()), Poll::Pending);
            assert_eq!(t.state(), ThreadState::Blocked);
        }
        assert_eq!(
            t.state(),
            ThreadState::Running,
            "una espera cancelada deja el hilo bloqueado para siempre"
        );
        gone(ct)
    }
    on_a_running_thread(body);
}

/// Deferring is only half the contract: the marker must also not hand
/// back a state it never took.
///
/// `set_blocked` answers whether it moved anything, and that answer is
/// what `marked` carries; a marker that assumes it took will unmark on the
/// way out and hand the thread to `Running` while whoever really owns the
/// wait is still in it.
///
/// The owner is stood in for here by a bare `set_blocked(true)`, because
/// `Blocked` is the only state an unmark can actually move: a
/// `BlockedFutex` or `BlockedChannel` wait leaves a state `set_blocked`
/// refuses in both directions, so there the two guards hide each other.
/// What such a wait would lose is the `assert_eq!(inner.state, state)` on
/// the way out of `blocking_run`.
#[test]
fn a_marker_that_did_not_take_the_state_does_not_hand_it_back() {
    fn body(ct: CurrentThread) -> Body {
        let t = ct.inner();
        // Somebody else is already waiting on this thread's behalf.
        assert!(t.set_blocked(true), "el hilo corria, asi que la marca coge");

        {
            let mut fut = MarkBlocked::new(&t, ParksThenAnswers { pending: 1 });
            let mut fut = unsafe { Pin::new_unchecked(&mut fut) };
            assert_eq!(poll_once(fut.as_mut()), Poll::Pending);
            assert_eq!(poll_once(fut.as_mut()), Poll::Ready(42));
            assert_eq!(
                t.state(),
                ThreadState::Blocked,
                "el marcador generico devuelve un estado que no cogio"
            );
        }
        assert_eq!(
            t.state(),
            ThreadState::Blocked,
            "y su Drop lo devuelve igual"
        );
        gone(ct)
    }
    on_a_running_thread(body);
}
