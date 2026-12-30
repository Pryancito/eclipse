use super::*;
use crate::sync::{Event, EventBus};
use alloc::sync::Arc;
use core::convert::TryInto;
use core::sync::atomic::{AtomicU64, Ordering};
use lock::Mutex;
use zircon_object::object::*;

/// `EFD_SEMAPHORE`. It is bit 0 of the `eventfd2(2)` flags word, which
/// `sys_eventfd2` funnels through `OpenFlags::from_bits_truncate` — where bit 0
/// spells `WRONLY`. [`EventFd::new`] takes it out of the open flags, so the
/// two meanings never meet in `F_GETFL` or in the mode of the fd's link.
const EFD_SEMAPHORE: usize = 1;

/// eventfd implementation
pub struct EventFd {
    base: KObjectBase,
    counter: Arc<AtomicU64>,
    eventbus: Arc<Mutex<EventBus>>,
    /// Where a blocked writer whose value does not fit sleeps; see
    /// [`EventFd::wait_for_room`]. Not `eventbus`: its `WRITABLE` is
    /// `poll`'s, set whenever the counter is below the ceiling, which says
    /// nothing about a large value fitting.
    room: Arc<Mutex<EventBus>>,
    /// Behind a lock so `fcntl(F_SETFL)` can change it after creation.
    flags: Mutex<OpenFlags>,
    semaphore: bool,
    /// Kernel consumers of the count (`KVM_IRQFD`): called, outside every
    /// lock of this eventfd, whenever the counter is left above zero.
    hooks: Mutex<Vec<(u64, Hook)>>,
}

/// What [`EventFd::add_hook`] runs.
pub type Hook = Arc<dyn Fn() + Send + Sync>;

impl_kobject!(EventFd);

impl EventFd {
    /// Create an eventfd from the `eventfd2` flags word. Its `EFD_SEMAPHORE`
    /// is the counter's, not the file's: the file is open for reading and
    /// writing, as `eventfd2` opens it, whatever the word says. Bit 0 used to
    /// stay in the open flags, so `F_GETFL` of a semaphore eventfd said
    /// `O_WRONLY`, and of any other `O_RDONLY`.
    pub fn new(initval: u32, flags: OpenFlags) -> Arc<Self> {
        let semaphore = flags.bits() & EFD_SEMAPHORE != 0;
        let flags = OpenFlags::from_bits_truncate(flags.bits() & !EFD_SEMAPHORE) | OpenFlags::RDWR;
        let fd = EventFd {
            base: KObjectBase::new(),
            counter: Arc::new(AtomicU64::new(initval as u64)),
            eventbus: EventBus::new(),
            room: EventBus::new(),
            flags: Mutex::new(flags),
            semaphore,
            hooks: Mutex::new(Vec::new()),
        };
        // A non-zero initial value is already an event to deliver.
        fd.publish_readiness();
        Arc::new(fd)
    }

    fn semaphore(&self) -> bool {
        self.semaphore
    }

    /// Publish readiness from the counter.
    ///
    /// READABLE must never be set while the counter is zero (see below).
    /// WRITABLE is cleared only when the counter sits at `u64::MAX - 1`, the
    /// ceiling that refuses any further non-zero add — a blocking writer then
    /// waits on that bit the same way a pipe waits for room.
    ///
    /// The READABLE bit must never say ready while the counter is zero. A
    /// blocking `read` loops "check the counter, then `wait_for_event(READABLE)`",
    /// and `wait_for_event` returns immediately when the bit is already set —
    /// so a set bit over a zero counter is not a spurious wakeup, it is a spin
    /// at 100 % CPU that never makes progress. `write` used to set the bit for
    /// every accepted write, and `write(0)` is legal and adds nothing, which
    /// reached that state on purpose; a reader that drained between a writer's
    /// compare-exchange and its `set` reached it by accident.
    ///
    /// Taking the bus lock *before* reading the counter is what makes this
    /// safe against a concurrent reader or writer: every change to the counter
    /// is followed by this call, so whichever of them publishes last read the
    /// counter after the other's change.
    fn publish_readiness(&self) {
        let counter = {
            let mut bus = self.eventbus.lock();
            let counter = self.counter.load(Ordering::SeqCst);
            if counter > 0 {
                bus.set(Event::READABLE);
            } else {
                bus.clear(Event::READABLE);
            }
            if counter < u64::MAX - 1 {
                bus.set(Event::WRITABLE);
            } else {
                bus.clear(Event::WRITABLE);
            }
            counter
        };
        if counter > 0 {
            let hooks: Vec<Hook> = self.hooks.lock().iter().map(|(_, h)| h.clone()).collect();
            for h in hooks {
                h();
            }
        }
    }

    /// Run `hook` whenever the counter goes above zero (and now, if it
    /// already is); it usually [`take`](Self::take)s the count. Returns
    /// the id [`remove_hook`](Self::remove_hook) takes.
    pub fn add_hook(&self, hook: Hook) -> u64 {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        self.hooks.lock().push((id, hook.clone()));
        if self.counter.load(Ordering::SeqCst) > 0 {
            hook();
        }
        id
    }

    pub fn remove_hook(&self, id: u64) {
        self.hooks.lock().retain(|(i, _)| *i != id);
    }

    /// Read the counter down to zero from inside the kernel, as a reader
    /// would, and return what it was.
    pub fn take(&self) -> u64 {
        let v = self.counter.swap(0, Ordering::SeqCst);
        if v != 0 {
            self.publish_readiness();
            // A writer blocked on the ceiling has room now.
            self.room.lock().set(Event::WRITABLE);
        }
        v
    }
}

impl EventFd {
    /// Add `n` to the counter from inside the kernel, as Linux's
    /// `eventfd_signal`: never blocks; what would pass the ceiling is
    /// dropped (the counter is already far from zero, so a reader still
    /// wakes).
    pub fn signal(&self, n: u64) {
        let mut c = self.counter.load(Ordering::SeqCst);
        loop {
            let new = c.saturating_add(n).min(u64::MAX - 1);
            match self
                .counter
                .compare_exchange(c, new, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => break,
                Err(now) => c = now,
            }
        }
        self.publish_readiness();
    }

    /// Sleep until a read has lowered the counter since the last `write`
    /// that found no room, or a signal ends the wait.
    ///
    /// What a blocking writer waits on after `EAGAIN`. `async_poll(OUT)` is
    /// the wrong wait for it: POLLOUT is "the counter is below the ceiling",
    /// true for any counter but `u64::MAX - 1`, so a value too big for the
    /// room left saw it ready at once, wrote, got `EAGAIN` and asked again,
    /// for ever, in the kernel and deaf to signals (`tools/sysfuzz`: a
    /// `write` that `SIGALRM` never ended, the task at 100 % CPU).
    pub async fn wait_for_room(&self) -> LxResult<()> {
        crate::sync::wait_for_event(self.room.clone(), Event::WRITABLE).await?;
        Ok(())
    }
}

/// What a blocking writer that got `EAGAIN` waits on: room for its write.
/// That is POLLOUT for everything but an eventfd, whose POLLOUT does not say
/// whether the value being written fits ([`EventFd::wait_for_room`]).
pub async fn wait_for_write_room(file_like: &Arc<dyn FileLike>) -> LxResult<()> {
    if let Some(efd) = file_like.downcast_ref::<EventFd>() {
        return efd.wait_for_room().await;
    }
    // A pty master's `async_poll` waits for something to read.
    if super::pty::master_inode(&**file_like).is_some() {
        return super::pty::wait_master_writable(&**file_like).await;
    }
    file_like.async_poll(PollEvents::OUT).await.map(|_| ())
}

#[async_trait]
impl FileLike for EventFd {
    fn flags(&self) -> OpenFlags {
        *self.flags.lock()
    }

    /// `eventfd2`: `anon_inode_getfile("[eventfd]", ...)`.
    fn link_name(&self) -> String {
        String::from("anon_inode:[eventfd]")
    }

    /// `eventfd_show_fdinfo`: the count in hex, right-aligned in 16 columns,
    /// the eventfd's id and whether it is a semaphore.
    fn fdinfo(&self) -> String {
        alloc::format!(
            "eventfd-count: {:16x}\neventfd-id: {}\neventfd-semaphore: {}\n",
            self.counter.load(Ordering::SeqCst),
            self.id(),
            self.semaphore as u8
        )
    }

    fn set_flags(&self, f: OpenFlags) -> LxResult {
        self.flags.lock().take_settable(f);
        Ok(())
    }

    async fn read(&self, buf: &mut [u8]) -> LxResult<usize> {
        if buf.len() < 8 {
            return Err(LxError::EINVAL);
        }
        loop {
            let counter = self.counter.load(Ordering::SeqCst);
            if counter > 0 {
                let res = if self.semaphore() {
                    if self
                        .counter
                        .compare_exchange(counter, counter - 1, Ordering::SeqCst, Ordering::SeqCst)
                        .is_ok()
                    {
                        1
                    } else {
                        continue;
                    }
                } else {
                    if self
                        .counter
                        .compare_exchange(counter, 0, Ordering::SeqCst, Ordering::SeqCst)
                        .is_ok()
                    {
                        counter
                    } else {
                        continue;
                    }
                };
                buf[..8].copy_from_slice(&res.to_ne_bytes());
                self.publish_readiness();
                // After the counter fell: see `write`'s side of this.
                self.room.lock().set(Event::WRITABLE);
                return Ok(8);
            }
            if self.flags().non_block() {
                return Err(LxError::EAGAIN);
            }
            self.async_poll(PollEvents::IN).await?;
        }
    }

    fn write(&self, buf: &[u8]) -> LxResult<usize> {
        if buf.len() < 8 {
            return Err(LxError::EINVAL);
        }
        let val = u64::from_ne_bytes(buf[..8].try_into().unwrap());
        if val == u64::MAX {
            return Err(LxError::EINVAL);
        }
        loop {
            let counter = self.counter.load(Ordering::SeqCst);
            if u64::MAX - counter > val {
                if self
                    .counter
                    .compare_exchange(counter, counter + val, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
                {
                    self.publish_readiness();
                    return Ok(8);
                }
            } else {
                // No room for THIS value. Clear the room bit first and then
                // look again: a read that lowers the counter after that look
                // sets the bit after this clear, so `wait_for_room` cannot
                // sleep through it.
                self.room.lock().clear(Event::WRITABLE);
                if u64::MAX - self.counter.load(Ordering::SeqCst) > val {
                    continue;
                }
                // Full: non-blocking writers get EAGAIN; blocking ones also
                // return EAGAIN here so `sys_write`'s `waits_for_room` path
                // can `async_poll(OUT)` until a read frees the ceiling — the
                // same shape as a full pipe. Returning EAGAIN to userspace for
                // a blocking fd was the bug the TODO below named.
                return Err(LxError::EAGAIN);
            }
        }
    }

    async fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> LxResult<usize> {
        // eventfd is not seekable; pread must be ESPIPE (not a silent read).
        Err(LxError::ESPIPE)
    }

    fn poll(&self, _events: PollEvents) -> LxResult<PollStatus> {
        let counter = self.counter.load(Ordering::SeqCst);
        Ok(PollStatus {
            read: counter > 0,
            write: counter < u64::MAX - 1,
            error: false,
            hangup: false,
        })
    }

    async fn async_poll(&self, _events: PollEvents) -> LxResult<PollStatus> {
        loop {
            let status = self.poll(_events)?;
            let want_read = _events.wants_read();
            let want_write = _events.wants_write();
            let ready = (want_read && status.read)
                || (want_write && status.write)
                || (!want_read && !want_write);
            if ready {
                return Ok(status);
            }
            // Wait only for the bits the caller asked for. Waiting for
            // READABLE|WRITABLE always spun when the counter was full (readable
            // but not writable): READABLE was already set, so wait_for_event
            // returned at once and the loop never yielded.
            let mut mask = Event::empty();
            if want_read {
                mask |= Event::READABLE;
            }
            if want_write {
                mask |= Event::WRITABLE;
            }
            if mask.is_empty() {
                mask = Event::READABLE | Event::WRITABLE;
            }
            let bus = self.eventbus.clone();
            crate::sync::wait_for_event(bus, mask).await?;
        }
    }

    fn subscribe_readiness(
        &self,
        events: PollEvents,
        waker: &core::task::Waker,
    ) -> Option<crate::sync::ReadinessSub> {
        let mask = super::poll_events_to_bus_mask(events);
        Some(crate::sync::subscribe_readiness_on(
            &self.eventbus,
            mask,
            waker,
        ))
    }

    fn readiness_seq(&self, events: PollEvents) -> Option<u64> {
        let mask = super::poll_events_to_bus_mask(events);
        Some(self.eventbus.lock().seq_for(mask))
    }

    fn listen_events(
        &self,
        events: PollEvents,
        l: crate::sync::Listener,
    ) -> Option<crate::sync::ReadinessSub> {
        let mask = super::poll_events_to_bus_mask(events);
        let id = self.eventbus.lock().listen(mask, l)?;
        Some(crate::sync::ReadinessSub::on_bus(self.eventbus.clone(), id))
    }

    fn subscribe_edge(
        &self,
        events: PollEvents,
        waker: &core::task::Waker,
        seen: u64,
    ) -> Option<crate::sync::ReadinessSub> {
        let mask = super::poll_events_to_bus_mask(events);
        Some(crate::sync::subscribe_edge_on(
            &self.eventbus,
            mask,
            waker,
            seen,
        ))
    }
}

#[cfg(test)]
mod tests {
    //! Host tests for `eventfd(2)`.
    //!
    //! An eventfd is the wakeup primitive under every event loop in userspace
    //! (glib, libuv, libwayland) — it is how one thread tells another's
    //! `poll()` to return. The failures that matter are not "the counter is
    //! wrong": they are the readiness bit disagreeing with the counter, which
    //! is either a wakeup that never comes or a reader spinning at 100 % CPU.
    //!
    //! `async_std` drives the futures; `block_on` is safe here only because
    //! every blocking path in these tests has something that completes it.

    use super::*;
    use async_std::task::block_on;
    use core::sync::atomic::AtomicBool;
    use core::task::{RawWaker, RawWakerVTable, Waker};

    fn efd(initval: u32, flags: OpenFlags) -> Arc<EventFd> {
        EventFd::new(initval, flags)
    }

    fn nonblock() -> OpenFlags {
        OpenFlags::NON_BLOCK
    }

    /// `fcntl(F_SETFL, O_NONBLOCK)` on an eventfd made without `EFD_NONBLOCK`
    /// used to change nothing (`set_flags` ignored its argument), so the
    /// caller's next read with a zero counter parked for good instead of
    /// answering EAGAIN. If this test hangs, that is the bug back.
    #[test]
    fn set_flags_turns_a_blocking_eventfd_non_blocking() {
        let fd = efd(0, OpenFlags::empty());
        assert!(!fd.flags().non_block());
        fd.set_flags(nonblock()).unwrap();
        assert!(fd.flags().non_block());
        assert_eq!(read8(&fd), Err(LxError::EAGAIN));
        // And back: the bit is settable both ways, not sticky.
        fd.set_flags(OpenFlags::empty()).unwrap();
        assert!(!fd.flags().non_block());
    }

    /// The status flags live in the open file description, so a dup shares
    /// them: `fcntl(F_SETFL, O_NONBLOCK)` through one descriptor is in force
    /// on the other. What a dup does NOT share is `FD_CLOEXEC`, which is a
    /// property of the descriptor and lives in the fd table
    /// ([`crate::process::opened_cloexec`]) -- never here.
    #[test]
    fn a_dup_shares_the_status_flags() {
        let fd = efd(0, nonblock() | OpenFlags::CLOEXEC);
        let copy: Arc<dyn FileLike> = fd.clone();
        copy.set_flags(OpenFlags::empty()).unwrap();
        assert!(
            !fd.flags().non_block(),
            "clearing O_NONBLOCK through one fd clears it for both"
        );
    }

    fn read8(fd: &EventFd) -> LxResult<u64> {
        let mut buf = [0u8; 8];
        let n = block_on(fd.read(&mut buf))?;
        assert_eq!(n, 8);
        Ok(u64::from_ne_bytes(buf))
    }

    fn write8(fd: &EventFd, v: u64) -> LxResult<usize> {
        fd.write(&v.to_ne_bytes())
    }

    /// A waker that records whether it was woken, plus a reader for the flag.
    ///
    /// Tests here drive futures by hand instead of handing them to an
    /// executor: what has to be proved is that a future parks and that a
    /// specific call wakes it, and a real executor hides both behind a
    /// scheduler that may or may not have a thread free.
    fn flag_waker() -> (Waker, impl Fn() -> bool) {
        let flag = Arc::new(AtomicBool::new(false));
        let data = Arc::into_raw(flag.clone()) as *const ();

        unsafe fn clone(p: *const ()) -> RawWaker {
            Arc::increment_strong_count(p as *const AtomicBool);
            RawWaker::new(p, &VTABLE)
        }
        unsafe fn wake(p: *const ()) {
            let arc = Arc::from_raw(p as *const AtomicBool);
            arc.store(true, Ordering::SeqCst);
        }
        unsafe fn wake_by_ref(p: *const ()) {
            (*(p as *const AtomicBool)).store(true, Ordering::SeqCst);
        }
        unsafe fn drop_it(p: *const ()) {
            drop(Arc::from_raw(p as *const AtomicBool));
        }
        static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, wake, wake_by_ref, drop_it);

        let waker = unsafe { Waker::from_raw(RawWaker::new(data, &VTABLE)) };
        (waker, move || flag.load(Ordering::SeqCst))
    }

    /// The readiness bit as a parked poller would observe it, which is not the
    /// same thing as `poll()` recomputing it from the counter.
    fn bit_says_readable(fd: &EventFd) -> bool {
        fd.eventbus.lock().events().contains(Event::READABLE)
    }

    #[test]
    fn writes_accumulate_and_one_read_drains_the_lot() {
        let fd = efd(0, nonblock());
        assert_eq!(write8(&fd, 3).unwrap(), 8);
        assert_eq!(write8(&fd, 4).unwrap(), 8);
        // Not a queue of messages: a counter, drained in one go.
        assert_eq!(read8(&fd).unwrap(), 7);
        assert_eq!(read8(&fd), Err(LxError::EAGAIN));
    }

    #[test]
    fn semaphore_mode_hands_the_count_out_one_at_a_time() {
        let fd = efd(0, nonblock() | OpenFlags::from_bits_truncate(EFD_SEMAPHORE));
        write8(&fd, 3).unwrap();
        assert_eq!(read8(&fd).unwrap(), 1);
        assert_eq!(read8(&fd).unwrap(), 1);
        assert!(fd.poll(PollEvents::IN).unwrap().read, "one left");
        assert_eq!(read8(&fd).unwrap(), 1);
        assert_eq!(read8(&fd), Err(LxError::EAGAIN));
        assert!(!bit_says_readable(&fd));
    }

    #[test]
    fn writing_zero_is_accepted_and_leaves_the_fd_unreadable() {
        // `write(0)` is legal and adds nothing. Setting READABLE for it anyway
        // is not a harmless spurious wakeup: a blocking `read` re-checks the
        // counter, finds nothing, and waits on a bit that is already set, so
        // `wait_for_event` returns at once and the loop spins forever without
        // ever yielding. This assertion is the one that catches it — `poll()`
        // recomputes from the counter and looks fine either way.
        let fd = efd(0, nonblock());
        assert_eq!(write8(&fd, 0).unwrap(), 8);
        assert_eq!(fd.counter.load(Ordering::SeqCst), 0);
        assert!(!fd.poll(PollEvents::IN).unwrap().read);
        assert!(
            !bit_says_readable(&fd),
            "a zero counter must never be advertised as readable"
        );
        assert_eq!(read8(&fd), Err(LxError::EAGAIN));
    }

    #[test]
    fn the_readable_bit_tracks_the_counter_through_a_whole_cycle() {
        let fd = efd(0, nonblock());
        assert!(!bit_says_readable(&fd));
        write8(&fd, 1).unwrap();
        assert!(bit_says_readable(&fd));
        // Writing zero on top of a pending count must not clear it either.
        write8(&fd, 0).unwrap();
        assert!(bit_says_readable(&fd));
        read8(&fd).unwrap();
        assert!(!bit_says_readable(&fd));
    }

    #[test]
    fn an_initial_value_is_an_event_that_is_already_pending() {
        let fd = efd(5, nonblock());
        assert!(fd.poll(PollEvents::IN).unwrap().read);
        assert!(
            bit_says_readable(&fd),
            "a poller parked before the first write would never be woken"
        );
        assert_eq!(read8(&fd).unwrap(), 5);
    }

    #[test]
    fn a_read_or_write_shorter_than_the_counter_is_einval() {
        let fd = efd(1, nonblock());
        let mut small = [0u8; 7];
        assert_eq!(block_on(fd.read(&mut small)), Err(LxError::EINVAL));
        assert_eq!(fd.write(&[0u8; 7]), Err(LxError::EINVAL));
        // The failed read consumed nothing.
        assert_eq!(read8(&fd).unwrap(), 1);
    }

    #[test]
    fn the_counter_stops_one_short_of_u64_max() {
        let fd = efd(0, nonblock());
        // u64::MAX is the reserved "would overflow" value and is never a
        // legal write, whatever the counter holds.
        assert_eq!(fd.write(&u64::MAX.to_ne_bytes()), Err(LxError::EINVAL));
        // The ceiling is u64::MAX - 1, so this is the largest single write.
        assert_eq!(write8(&fd, u64::MAX - 1).unwrap(), 8);
        // One more would cross it: refused rather than wrapped to nothing.
        assert_eq!(write8(&fd, 1), Err(LxError::EAGAIN));
        assert_eq!(fd.counter.load(Ordering::SeqCst), u64::MAX - 1);
        // Adding zero at the ceiling is still fine.
        assert_eq!(write8(&fd, 0).unwrap(), 8);
        assert_eq!(read8(&fd).unwrap(), u64::MAX - 1);
    }

    #[test]
    fn poll_says_writable_until_the_counter_is_full() {
        let fd = efd(0, nonblock());
        let s = fd.poll(PollEvents::IN | PollEvents::OUT).unwrap();
        assert!(!s.read && s.write && !s.error && !s.hangup);
        write8(&fd, u64::MAX - 1).unwrap();
        let s = fd.poll(PollEvents::IN | PollEvents::OUT).unwrap();
        assert!(s.read, "the count is pending");
        assert!(
            !s.write,
            "a writer would block, so it must not be advertised"
        );
    }

    #[test]
    fn a_dup_shares_the_counter_and_the_readiness() {
        let fd = efd(0, nonblock());
        let dup = fd.clone();
        write8(&fd, 2).unwrap();
        // Same object underneath: the dup sees the count and draining through
        // it clears the original's readiness too.
        assert!(dup.poll(PollEvents::IN).unwrap().read);
        assert!(bit_says_readable(&dup));
        assert_eq!(read8(&dup).unwrap(), 2);
        assert!(!bit_says_readable(&fd));
        assert!(!fd.poll(PollEvents::IN).unwrap().read);
    }

    #[test]
    fn the_semaphore_flag_is_the_low_bit_of_the_open_flags() {
        // `sys_eventfd2` runs the eventfd2 flags word through
        // `OpenFlags::from_bits_truncate`, where EFD_SEMAPHORE (1) lands on
        // WRONLY and EFD_NONBLOCK (0o4000) on NON_BLOCK. That overlap is load
        // bearing; pin it here so a renumbering of `OpenFlags` cannot quietly
        // turn semaphore mode on or off.
        assert_eq!(EFD_SEMAPHORE, OpenFlags::WRONLY.bits());
        assert_eq!(0o4000, OpenFlags::NON_BLOCK.bits());
        assert!(efd(0, OpenFlags::from_bits_truncate(0o4000 | 1)).semaphore());
        assert!(!efd(0, OpenFlags::from_bits_truncate(0o4000)).semaphore());
    }

    #[test]
    fn a_blocking_read_parks_and_is_woken_by_the_writer() {
        use core::task::{Context, Poll};

        // Driven by hand rather than by an executor: this has to prove the
        // read PARKS (one poll, still pending, no wakeup) and that the write
        // is what releases it. A spawned writer and a sleep would prove
        // neither, and would depend on a worker thread being free.
        let fd = efd(0, OpenFlags::empty());
        let (waker, woke) = flag_waker();
        let mut cx = Context::from_waker(&waker);
        let mut buf = [0u8; 8];
        {
            let mut fut = fd.read(&mut buf);
            assert!(
                fut.as_mut().poll(&mut cx).is_pending(),
                "a blocking read with nothing pending must park"
            );
            assert!(!woke(), "nothing has happened yet");

            assert_eq!(fd.write(&9u64.to_ne_bytes()).unwrap(), 8);
            assert!(woke(), "the parked reader was never woken by the write");

            match fut.as_mut().poll(&mut cx) {
                Poll::Ready(r) => assert_eq!(r.unwrap(), 8),
                Poll::Pending => panic!("the count was there and the read parked again"),
            }
        }
        assert_eq!(u64::from_ne_bytes(buf), 9);
        assert!(!bit_says_readable(&fd));
    }

    #[test]
    fn a_blocking_write_parks_on_a_full_counter_and_is_woken_by_a_read() {
        use core::task::{Context, Poll};

        // Fill to the ceiling so the next non-zero write would overflow.
        let fd = efd(0, OpenFlags::empty());
        assert_eq!(fd.write(&(u64::MAX - 1).to_ne_bytes()).unwrap(), 8);
        assert!(
            !fd.poll(PollEvents::OUT).unwrap().write,
            "full counter must not advertise WRITABLE"
        );

        let (waker, woke) = flag_waker();
        let mut cx = Context::from_waker(&waker);
        {
            let mut fut = fd.async_poll(PollEvents::OUT);
            assert!(
                fut.as_mut().poll(&mut cx).is_pending(),
                "a blocking wait for room on a full eventfd must park"
            );
            assert!(!woke(), "nothing has drained yet");

            // Drain: frees the ceiling and must publish WRITABLE.
            let mut buf = [0u8; 8];
            assert_eq!(block_on(fd.read(&mut buf)).unwrap(), 8);
            assert!(woke(), "the parked writer was never woken by the read");

            match fut.as_mut().poll(&mut cx) {
                Poll::Ready(Ok(s)) => assert!(s.write, "room must be advertised after the drain"),
                Poll::Ready(Err(e)) => panic!("async_poll failed: {:?}", e),
                Poll::Pending => panic!("room was there and the wait parked again"),
            }
        }
        assert_eq!(fd.write(&1u64.to_ne_bytes()).unwrap(), 8);
    }

    /// A value too big for the room left, while POLLOUT is still true: the
    /// writer must sleep until a read, not see "writable" at once and spin.
    /// `tools/sysfuzz` found the spin as a `write` no signal could end.
    #[test]
    fn a_write_too_big_for_the_room_left_sleeps_until_a_read() {
        use core::future::Future;
        use core::task::{Context, Poll};

        let fd = efd(0x3e32_33f9, OpenFlags::empty());
        let big = u64::MAX - 0x1000;
        assert_eq!(write8(&fd, big), Err(LxError::EAGAIN));
        assert!(
            fd.poll(PollEvents::OUT).unwrap().write,
            "POLLOUT is still true: the counter is far from the ceiling"
        );
        let (waker, woke) = flag_waker();
        let mut cx = Context::from_waker(&waker);
        let mut fut = Box::pin(fd.wait_for_room());
        assert!(
            fut.as_mut().poll(&mut cx).is_pending(),
            "the writer must sleep, not be told there is room"
        );
        assert_eq!(read8(&fd), Ok(0x3e32_33f9));
        assert!(woke(), "the read never woke the writer");
        assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Ready(Ok(()))));
        drop(fut);
        assert_eq!(write8(&fd, big), Ok(8));
    }

    #[test]
    fn async_poll_returns_at_once_when_the_count_is_already_there() {
        let fd = efd(1, OpenFlags::empty());
        let s = block_on(fd.async_poll(PollEvents::IN)).unwrap();
        assert!(s.read);
        // Asking only about writability is answered from the counter too,
        // without waiting for a reader to make room.
        let s = block_on(fd.async_poll(PollEvents::OUT)).unwrap();
        assert!(s.write);
    }

    #[test]
    fn a_subscriber_is_woken_when_the_count_arrives() {
        let fd = efd(0, nonblock());
        let (waker, woke) = flag_waker();
        let sub = fd.subscribe_readiness(PollEvents::IN, &waker);
        assert!(sub.is_some(), "epoll relies on this being wired up");
        assert!(!woke());

        write8(&fd, 1).unwrap();
        assert!(woke(), "a parked epoll waiter was never told");
    }

    /// eventfd is not seekable: `pread` must be `ESPIPE`, not a silent read
    /// of the counter (which used to ignore the offset entirely).
    #[test]
    fn pread_is_espipe() {
        let fd = efd(1, nonblock());
        let mut buf = [0u8; 8];
        assert_eq!(block_on(fd.read_at(0, &mut buf)), Err(LxError::ESPIPE));
        // Ordinary read still drains the counter.
        assert_eq!(read8(&fd).unwrap(), 1);
    }
}
