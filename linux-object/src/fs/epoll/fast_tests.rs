//! The quick first look of `epoll_wait` (see `fast`): what it may pass, and
//! that it is never the only look a wait takes before it sleeps.

use super::*;
use crate::sync::{Event, EventBus};
use core::future::Future;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use core::task::{Context, Poll, Waker};

const IN: u32 = PollEvents::IN.bits() as u32;
const ADD: i32 = 1;

struct Nop;

impl alloc::task::Wake for Nop {
    fn wake(self: Arc<Self>) {}
}

/// A file whose readiness the test sets, with a bus it publishes on only
/// when asked, and a count of its polls.
struct Probe {
    base: KObjectBase,
    bus: Arc<lock::Mutex<EventBus>>,
    ready: AtomicBool,
    polls: AtomicUsize,
}
impl_kobject!(Probe);

#[async_trait]
impl FileLike for Probe {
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
        self.polls.fetch_add(1, Ordering::Relaxed);
        Ok(PollStatus {
            read: self.ready.load(Ordering::Relaxed),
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
        waker: &Waker,
    ) -> Option<crate::sync::ReadinessSub> {
        let mask = super::super::poll_events_to_bus_mask(events);
        Some(crate::sync::subscribe_readiness_on(&self.bus, mask, waker))
    }
}

fn probe() -> Arc<Probe> {
    Arc::new(Probe {
        base: KObjectBase::new(),
        bus: Arc::new(lock::Mutex::new(EventBus::default())),
        ready: AtomicBool::new(false),
        polls: AtomicUsize::new(0),
    })
}

fn watching(file: &Arc<Probe>) -> Arc<Epoll> {
    let ep = Epoll::new(OpenFlags::empty());
    ep.ctl(
        ADD,
        FileDesc::from(5),
        EpollEvent {
            events: IN,
            data: 7,
        },
        Some(file.clone() as Arc<dyn FileLike>),
    )
    .unwrap();
    ep
}

/// One poll of `epoll_wait(ep, events, 16, timeout)`: what it returned, or
/// `None` while it waits.
fn wait_once(ep: &Epoll, timeout: isize) -> Option<Vec<(u32, u64)>> {
    let waker = Waker::from(Arc::new(Nop));
    let mut cx = Context::from_waker(&waker);
    let mut fut = alloc::boxed::Box::pin(ep.wait(16, timeout));
    match fut.as_mut().poll(&mut cx) {
        Poll::Ready(r) => Some(r.unwrap().iter().map(|e| (e.events, e.data)).collect()),
        Poll::Pending => None,
    }
}

/// The next wait's first look is a quick one, however slow the test runs.
fn next_look_quick(ep: &Epoll) {
    ep.last_full_look.store(u64::MAX, Ordering::Relaxed);
}

#[test]
fn a_quiet_entry_is_passed_until_its_file_publishes() {
    let file = probe();
    let ep = watching(&file);
    assert_eq!(
        wait_once(&ep, 0),
        Some(alloc::vec![]),
        "a full look, which arms it"
    );
    assert_eq!(file.polls.load(Ordering::Relaxed), 1);
    next_look_quick(&ep);
    assert_eq!(wait_once(&ep, 0), Some(alloc::vec![]));
    assert_eq!(
        file.polls.load(Ordering::Relaxed),
        1,
        "the quick look polled a quiet entry"
    );
    file.ready.store(true, Ordering::Relaxed);
    file.bus.lock().set(Event::READABLE);
    assert_eq!(
        wait_once(&ep, 0),
        Some(alloc::vec![(IN, 7)]),
        "what it published"
    );
    assert_eq!(
        wait_once(&ep, 0),
        Some(alloc::vec![(IN, 7)]),
        "and while it stays ready"
    );
}

/// A file that became ready without saying so is passed by the quick look,
/// and found by the full one a wait takes before it would sleep.
#[test]
fn a_wait_looks_at_every_entry_before_it_sleeps() {
    let file = probe();
    let ep = watching(&file);
    assert_eq!(wait_once(&ep, 0), Some(alloc::vec![]));
    file.ready.store(true, Ordering::Relaxed);
    next_look_quick(&ep);
    assert_eq!(
        wait_once(&ep, 0),
        Some(alloc::vec![]),
        "nothing published, nothing seen"
    );
    next_look_quick(&ep);
    assert_eq!(wait_once(&ep, -1), Some(alloc::vec![(IN, 7)]));
}

/// A changed mask is a new entry: it is polled, not passed for what the old
/// one was told.
#[test]
fn a_modified_entry_is_looked_at_again() {
    let file = probe();
    let ep = watching(&file);
    assert_eq!(wait_once(&ep, 0), Some(alloc::vec![]));
    file.ready.store(true, Ordering::Relaxed);
    ep.ctl(
        3, // EPOLL_CTL_MOD
        FileDesc::from(5),
        EpollEvent {
            events: IN,
            data: 8,
        },
        Some(file.clone() as Arc<dyn FileLike>),
    )
    .unwrap();
    next_look_quick(&ep);
    assert_eq!(wait_once(&ep, 0), Some(alloc::vec![(IN, 8)]));
}

#[test]
fn an_empty_pipe_stays_quiet_after_a_full_look() {
    use crate::fs::pipe::Pipe;
    use crate::fs::File;
    let (r, _w) = Pipe::create_pair();
    let read_end: Arc<dyn FileLike> = File::new(
        Arc::new(r),
        OpenFlags::RDONLY,
        alloc::string::String::from("pipe"),
    );
    let ep = Epoll::new(OpenFlags::empty());
    ep.ctl(
        ADD,
        FileDesc::from(5),
        EpollEvent {
            events: IN,
            data: 7,
        },
        Some(read_end),
    )
    .unwrap();
    assert_eq!(wait_once(&ep, 0), Some(alloc::vec![]));
    let inner = ep.inner.lock();
    let armed = inner.armed.get(&FileDesc::from(5)).expect("armed");
    assert!(!armed.fired(), "fired at once");
    assert!(armed.quiet());
}

/// A full look that finds an entry ready has to REMEMBER that it is ready.
/// The quick look passes what was quiet, and a ready entry is not quiet --
/// whatever its file publishes. Forgetting it made the wait after a quick
/// look answer "nothing" with the fd ready, and an event loop whose files
/// publish nothing (the case the quick look exists for) sat out a whole
/// `FULL_LOOK_NS` window on every other call.
#[test]
fn an_entry_a_full_look_found_ready_is_not_passed_by_the_next_quick_look() {
    let file = probe();
    let ep = watching(&file);
    assert_eq!(wait_once(&ep, 0), Some(alloc::vec![]), "arms it");
    // Ready without a word about it: the quick look cannot know.
    file.ready.store(true, Ordering::Relaxed);
    next_look_quick(&ep);
    assert_eq!(
        wait_once(&ep, -1),
        Some(alloc::vec![(IN, 7)]),
        "the full look a wait takes before it sleeps finds it"
    );
    next_look_quick(&ep);
    assert_eq!(
        wait_once(&ep, 0),
        Some(alloc::vec![(IN, 7)]),
        "and the quick look after it does not pass an entry known to be ready"
    );
}

/// A wait works with the lists of the one before it: once they have grown,
/// one that finds nothing asks the heap for nothing, and one that finds
/// something only for its answer.
#[test]
fn a_wait_asks_the_heap_only_for_its_answer() {
    use crate::heap_requests::requests;
    let file = probe();
    let ep = watching(&file);
    assert_eq!(wait_once(&ep, 0), Some(alloc::vec![]));
    let look = || {
        next_look_quick(&ep);
        let mut wait = alloc::boxed::Box::pin(ep.wait(8, 0));
        let mut cx = core::task::Context::from_waker(core::task::Waker::noop());
        requests(|| core::future::Future::poll(wait.as_mut(), &mut cx).map(|r| r.unwrap().len()))
    };
    assert_eq!(look(), (0, core::task::Poll::Ready(0)));
    file.ready.store(true, Ordering::Relaxed);
    file.bus.lock().set(Event::READABLE);
    let _ = look();
    assert_eq!(look(), (1, core::task::Poll::Ready(1)));
}

/// The lists kept between waits hold no file, so a descriptor closed after
/// the wait is the last of its file.
#[test]
fn the_kept_lists_hold_no_file() {
    let file = probe();
    let ep = watching(&file);
    file.ready.store(true, Ordering::Relaxed);
    assert_eq!(wait_once(&ep, 0), Some(alloc::vec![(IN, 7)]));
    let kept = ep.spare.lock();
    let lists = kept.as_ref().expect("the wait gave its lists back");
    assert!(lists.watched.capacity() > 0);
    assert!(lists.watched.is_empty() && lists.delivered.is_empty() && lists.subs.is_empty());
}
