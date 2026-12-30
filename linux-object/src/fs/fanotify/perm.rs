//! A permission event's wait for its answer (`fanotify_get_response`).

use super::*;
use crate::sync::{Event as BusEvent, EventBus};
use alloc::sync::{Arc, Weak};
use core::sync::atomic::{AtomicI32, Ordering};
use lock::Mutex;

/// `FAN_EVENT_*`: where a permission event is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// Queued, not read yet.
    Init,
    /// Read, waiting for the answer.
    Reported,
    /// Answered with this response.
    Answered(u32),
    /// The access gave up (it was killed) after it was read.
    Canceled,
}

/// One permission event.
pub struct Perm {
    pub target: Target,
    /// The range a pre-content event is about: offset and count.
    pub range: Option<(u64, u64)>,
    state: Mutex<State>,
    /// The descriptor it was read with: what the answer names it by.
    fd: AtomicI32,
    bus: Arc<Mutex<EventBus>>,
}

impl Perm {
    pub fn new(target: Target, range: Option<(u64, u64)>) -> Arc<Self> {
        Arc::new(Perm {
            target,
            range,
            state: Mutex::new(State::Init),
            fd: AtomicI32::new(-1),
            bus: EventBus::new(),
        })
    }

    pub fn fd(&self) -> i32 {
        self.fd.load(Ordering::Relaxed)
    }

    pub(crate) fn set_fd(&self, fd: i32) {
        self.fd.store(fd, Ordering::Relaxed);
    }

    /// A read took it.
    pub(crate) fn reported(&self) {
        let mut st = self.state.lock();
        if *st == State::Init {
            *st = State::Reported;
        }
    }

    /// `finish_permission_event`.
    pub(crate) fn answer(&self, response: u32) {
        {
            let mut st = self.state.lock();
            if *st == State::Canceled {
                return;
            }
            *st = State::Answered(response);
        }
        self.bus.lock().set(BusEvent::READABLE);
    }

    fn answered(&self) -> Option<u32> {
        match *self.state.lock() {
            State::Answered(r) => Some(r),
            _ => None,
        }
    }

    /// Waits, killably, for the answer; what the access then does.
    pub(crate) async fn wait(self: &Arc<Self>, group: &Weak<Fanotify>) -> LxResult<()> {
        let me = self.clone();
        let answer = async move {
            loop {
                if let Some(r) = me.answered() {
                    return r;
                }
                let bus = me.bus.clone();
                // A signal does not end this wait: only a fatal one does,
                // below.
                let _ = crate::sync::wait_for_event(bus, BusEvent::READABLE).await;
                if me.answered().is_none() {
                    me.bus.lock().clear(BusEvent::READABLE);
                }
            }
        };
        let thread = kernel_hal::thread::get_current_thread()
            .and_then(|t| t.downcast::<zircon_object::task::Thread>().ok());
        let response = match thread {
            Some(t) => crate::process::killable_on(&t, answer).await,
            None => Some(answer.await),
        };
        let Some(response) = response else {
            // Killed: an event still queued goes; one read is left for
            // its answer to find, and forget.
            let mut st = self.state.lock();
            match *st {
                State::Reported => *st = State::Canceled,
                State::Init => {
                    drop(st);
                    if let Some(group) = group.upgrade() {
                        let mut inner = group.inner.lock();
                        inner
                            .queue
                            .retain(|e| e.perm().is_none_or(|p| !Arc::ptr_eq(p, self)));
                    }
                }
                _ => {}
            }
            return Err(LxError::EINTR);
        };
        match response & (FAN_ALLOW | FAN_DENY) {
            FAN_ALLOW => Ok(()),
            _ => {
                let errno = (response >> 24) & 0xff;
                if errno != 0 {
                    Err(LxError::from_errno(errno as i32))
                } else {
                    Err(LxError::EPERM)
                }
            }
        }
    }
}
