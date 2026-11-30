//! A syscall made in a host test the way the loader makes it: from inside a
//! started thread's own future, with that thread as `Syscall::thread`.
//!
//! `Syscall` borrows a `CurrentThread`, and the only way to get one is
//! `Thread::start_with`, which hands it to a `ThreadFn`. That is a plain
//! `fn`, so the call to make reaches it through a table keyed by the
//! thread's id.

extern crate std;

use super::*;
use alloc::boxed::Box;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::future::Future;
use core::pin::Pin;
use core::time::Duration;
use linux_object::process::ProcessExt;
use linux_object::thread::ThreadExt;
use std::collections::HashMap;
use std::sync::{mpsc, Mutex, Once};
use std::thread::ThreadId;
use zircon_object::task::Thread;

type Call = Box<
    dyn for<'a> FnOnce(&'a Syscall<'a>) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> + Send,
>;

/// Each call, keyed by the thread to make it on, with whom to tell once that
/// thread has left its process's thread list.
static CALLS: Mutex<Vec<(KoID, Call, mpsc::Sender<()>)>> = Mutex::new(Vec::new());

/// The thread's `CurrentThread`, which takes the thread off its process's
/// list when it drops, and the word that it has: sent only after the drop,
/// on every way out of the thread's future -- the call returning, the call
/// panicking, or the future being dropped unfinished.
struct Leaving {
    current: Option<CurrentThread>,
    left: mpsc::Sender<()>,
}

impl Drop for Leaving {
    fn drop(&mut self) {
        drop(self.current.take());
        let _ = self.left.send(());
    }
}

/// What the last panic on each host thread said.
///
/// A panic inside the call used to reach the test as `the call never came
/// back: Disconnected`, which names neither the failing assertion nor its
/// file: `async_std::task::spawn` drops the `JoinHandle`, so the executor
/// catches the unwind and throws the payload away, and libtest's output
/// capture is inherited by the executor's worker threads from whichever test
/// first spawned one -- so the printed message lands in that test's captured
/// output and is discarded when it passes. The hook below keeps the message
/// where the unwinding task can pick it up and send it on.
static PANICS: Mutex<Option<HashMap<ThreadId, String>>> = Mutex::new(None);

/// Keep what every panic says, on top of whatever the harness already does
/// with it.
fn remember_panics() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if let Ok(mut panics) = PANICS.lock() {
                panics
                    .get_or_insert_with(HashMap::new)
                    .insert(std::thread::current().id(), info.to_string());
            }
            previous(info);
        }));
    });
}

/// What the panic that is unwinding this thread said, taken out of the map.
fn panic_of(id: ThreadId) -> Option<String> {
    PANICS.lock().ok()?.as_mut()?.remove(&id)
}

fn run_call(current: CurrentThread) -> Pin<Box<dyn Future<Output = ()> + Send>> {
    Box::pin(async move {
        // A thread the call itself started -- a `fork`'s child, a `clone`'s
        // thread -- has nothing to run here, and ends as if it had exited:
        // at once, or when the test lets go of its parent's children.
        let registered = {
            let mut calls = CALLS.lock().unwrap();
            calls
                .iter()
                .position(|(id, _, _)| *id == current.id())
                .map(|at| calls.swap_remove(at))
        };
        let Some((_, call, left)) = registered else {
            if let Some(release) = hold_of(&current) {
                let _ = release.recv().await;
            }
            if let Some(ended) = watch_of(&current) {
                // Late on purpose: a parent that came back without waiting
                // for this child finds no mark, every time, rather than
                // only when it happens to be quicker.
                async_std::task::sleep(Duration::from_millis(20)).await;
                ended.lock().unwrap().push(current.proc().id());
            }
            return;
        };
        let leaving = Leaving {
            current: Some(current),
            left,
        };
        let syscall = Syscall {
            thread: leaving.current.as_ref().unwrap(),
            thread_fn: run_call,
            syscall_entry: 0,
        };
        call(&syscall).await;
    })
}

/// Parents whose forked children do not end until the test lets them, each
/// with the channel that says so: it closes when the [`HeldChildren`] drops.
static HELD: Mutex<Vec<(KoID, async_std::channel::Receiver<()>)>> = Mutex::new(Vec::new());

/// What a child thread with nothing to run waits on before it ends, if its
/// process's parent is held.
fn hold_of(current: &CurrentThread) -> Option<async_std::channel::Receiver<()>> {
    let parent = parent_of(current)?;
    let held = HELD.lock().unwrap();
    held.iter()
        .find(|(id, _)| *id == parent)
        .map(|(_, release)| release.clone())
}

/// The pid of the parent of the process `current` belongs to.
fn parent_of(current: &CurrentThread) -> Option<KoID> {
    Some(current.proc().try_linux()?.parent()?.id())
}

/// Parents whose forked children leave a mark as the last thing they do
/// before ending, each with where the marks go. See [`watch_children_of`].
static WATCHED: Mutex<Vec<(KoID, Arc<Mutex<Vec<KoID>>>)>> = Mutex::new(Vec::new());

/// Where a child thread with nothing to run leaves its mark, if its
/// process's parent is watched.
fn watch_of(current: &CurrentThread) -> Option<Arc<Mutex<Vec<KoID>>>> {
    let parent = parent_of(current)?;
    let watched = WATCHED.lock().unwrap();
    watched
        .iter()
        .find(|(id, _)| *id == parent)
        .map(|(_, ended)| ended.clone())
}

/// The marks the children of a watched process left. See
/// [`watch_children_of`].
pub(crate) struct WatchedChildren {
    parent: KoID,
    ended: Arc<Mutex<Vec<KoID>>>,
}

impl WatchedChildren {
    /// Whether child `pid` has finished its body -- the last thing it does
    /// before its thread ends -- taking the mark, so that a later child
    /// given the same pid back has to leave its own.
    pub(crate) fn take_ended(&self, pid: KoID) -> bool {
        let mut ended = self.ended.lock().unwrap();
        match ended.iter().position(|&p| p == pid) {
            Some(at) => {
                ended.swap_remove(at);
                true
            }
            None => false,
        }
    }
}

impl Drop for WatchedChildren {
    fn drop(&mut self) {
        WATCHED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(id, _)| *id != self.parent);
    }
}

/// Have every child `proc` forks from now on, until the returned value
/// drops, mark that it is ending, as the last thing it does before its
/// thread leaves its process: what a `vfork` parent may rely on having
/// happened by the time the call comes back. The mark comes some
/// milliseconds after the child starts, so a parent that does not wait
/// misses it deterministically.
pub(crate) fn watch_children_of(proc: &Arc<Process>) -> WatchedChildren {
    let ended = Arc::new(Mutex::new(Vec::new()));
    WATCHED.lock().unwrap().push((proc.id(), ended.clone()));
    WatchedChildren {
        parent: proc.id(),
        ended,
    }
}

/// Children of a held process, kept alive. See [`hold_children_of`].
pub(crate) struct HeldChildren {
    parent: KoID,
    _release: async_std::channel::Sender<()>,
}

impl Drop for HeldChildren {
    fn drop(&mut self) {
        HELD.lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(id, _)| *id != self.parent);
        // `_release` drops after this, closing the channel the held children
        // wait on: they end then, and so do any forked after this point.
    }
}

/// Keep every child `proc` forks from now on running -- in its process's
/// list, its process in the job -- until the returned value drops.
///
/// A forked child has no call registered here, so it ends as soon as it is
/// started, concurrently with the call that forked it: a test that asks
/// about the CHILD after the fork answered (its name, its credentials)
/// races that ending, and loses it now and then with the child already
/// gone. Not for a `vfork`: its parent waits for the child to end, which a
/// held child does not do while held.
pub(crate) fn hold_children_of(proc: &Arc<Process>) -> HeldChildren {
    let (release, wait) = async_std::channel::bounded(1);
    HELD.lock().unwrap().push((proc.id(), wait));
    HeldChildren {
        parent: proc.id(),
        _release: release,
    }
}

static LOW_USER_PAGES: Mutex<()> = Mutex::new(());

std::thread_local! {
    static HOLDS_LOW_USER_PAGES: core::cell::RefCell<Option<std::sync::MutexGuard<'static, ()>>> =
        const { core::cell::RefCell::new(None) };
}

/// Claim the fixed user addresses a test maps its process's pages at
/// (`map_at(0x2x00_0000, ..)`), until the test's thread ends.
///
/// On the host every process's pages are the test binary's own address
/// space: two tests that map the same address replace each other's page,
/// and the first to exit unmaps the other's, which then faults (SIGSEGV
/// for the whole run). Several files share a base, and every test of a
/// file shares its file's, so whoever maps one holds this. Calling it again
/// on the same thread is a no-op; a test that panicked does not keep it.
pub(crate) fn claim_low_user_pages() {
    HOLDS_LOW_USER_PAGES.with(|held| {
        let mut held = held.borrow_mut();
        if held.is_none() {
            *held = Some(LOW_USER_PAGES.lock().unwrap_or_else(|e| e.into_inner()));
        }
    });
}

/// Make `call` from a new thread of `proc` and return what it returns.
///
/// The thread exits when the call returns, and with it the process if it
/// was its only one: a test that needs the process afterwards makes every
/// call it needs inside the one `call`.
///
/// And it has exited by the time this returns. The answer is sent from
/// inside the thread's future, but the thread leaves its process's list
/// only when that future ends and drops its `CurrentThread`, which is a
/// moment later on another host thread. Returning on the answer alone let
/// a test read the process in between: a thread that had called `exit`
/// still counted, and a process whose last thread had gone had not ended.
pub(crate) fn on_a_thread<R: Send + 'static>(
    proc: &Arc<Process>,
    call: impl for<'a> FnOnce(&'a Syscall<'a>) -> Pin<Box<dyn Future<Output = R> + Send + 'a>>
        + Send
        + 'static,
) -> R {
    remember_panics();
    let thread = Thread::create_linux(proc).unwrap();
    let (tx, rx) = mpsc::channel();
    let call: Call = Box::new(move |syscall| {
        Box::pin(async move {
            // A panic inside the call unwinds this future and drops the
            // sender with it, leaving the receiver a closed channel and
            // nothing else. Send what the panic said on the way out.
            struct Unwound<R> {
                tx: mpsc::Sender<Result<R, String>>,
                answered: bool,
            }
            impl<R> Drop for Unwound<R> {
                fn drop(&mut self) {
                    if !self.answered {
                        let said = panic_of(std::thread::current().id())
                            .unwrap_or_else(|| String::from("the task was dropped"));
                        let _ = self.tx.send(Err(said));
                    }
                }
            }
            let mut unwound = Unwound {
                tx: tx.clone(),
                answered: false,
            };
            let got = call(syscall).await;
            unwound.answered = true;
            let _ = tx.send(Ok(got));
        })
    });
    let (left_tx, left_rx) = mpsc::channel();
    CALLS.lock().unwrap().push((thread.id(), call, left_tx));
    thread.start_with(|_| {}, run_call).unwrap();
    let got = match rx.recv_timeout(Duration::from_secs(20)) {
        Ok(Ok(got)) => got,
        // Where the panic the executor swallowed reaches the test.
        Ok(Err(said)) => panic!("the call panicked: {}", said),
        Err(e) => panic!("the call never came back: {:?}", e),
    };
    if let Err(e) = left_rx.recv_timeout(Duration::from_secs(20)) {
        panic!("the call came back but its thread never left: {:?}", e);
    }
    got
}

/// The machine-wide `utsname` names, held for the duration of one test.
///
/// `sethostname` and `setdomainname` write a global that every test in this
/// binary shares, and `cargo test` runs tests in parallel: two tests that
/// each set a name and then read it back can read each other's. Every test
/// that writes either name takes this first, and puts the names back before
/// it lets go.
///
/// Poisoning is ignored on purpose. A test that panicked holding this has
/// already failed and said why; the tests that follow should go on to say
/// what THEY found, so each of them sets the name it is about rather than
/// trusting the one it inherited.
pub(crate) fn the_machine_names() -> std::sync::MutexGuard<'static, ()> {
    static NAMES: Mutex<()> = Mutex::new(());
    NAMES.lock().unwrap_or_else(|held| held.into_inner())
}
