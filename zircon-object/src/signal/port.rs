pub use self::port_packet::*;
use crate::object::*;
use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::sync::Arc;
use bitflags::bitflags;
use futures::channel::oneshot::Receiver;
use kernel_hal::sync::Mutex;

#[path = "port_packet.rs"]
mod port_packet;

const MAX_ALLOCATED_PACKET_COUNT: usize = 16 * 1024;
const MAX_ALLOCATED_PACKET_COUNT_PER_PORT: usize = MAX_ALLOCATED_PACKET_COUNT / 8;

/// Signaling and mailbox primitive
///
/// ## SYNOPSIS
///
/// Ports allow threads to wait for packets to be delivered from various
/// events. These events include explicit queueing on the port,
/// asynchronous waits on other handles bound to the port, and
/// asynchronous message delivery from IPC transports.
pub struct Port {
    base: KObjectBase,
    options: PortOptions,
    inner: Mutex<PortInner>,
}

impl_kobject!(Port);

/// How many observers one port may hold before the thread registering one
/// more is told about it: Zircon's `kernel.port.max-observers`, at its
/// default. The observer is still registered -- the call succeeds -- and the
/// thread gets a `ZX_EXCP_POLICY_ERROR` with
/// `ZX_EXCP_POLICY_CODE_PORT_TOO_MANY_OBSERVERS`, which kills the process
/// unless a handler lets it carry on; that is the syscall layer's job.
/// `PortTest.TooManyObservers` registers observers in a loop until exactly
/// that happens and then waits for the process to be gone: without it the
/// loop never ended.
pub const MAX_PORT_OBSERVERS: usize = 50_000;

#[derive(Default, Debug)]
struct PortInner {
    queue: VecDeque<QueuedPacket>,
    observers: BTreeMap<u64, Observer>,
    next_observer: u64,
    interrupt_queue: VecDeque<PortInterruptPacket>,
    interrupt_grave: BTreeSet<u64>,
    interrupt_pid: u64,
}

#[derive(Debug)]
struct QueuedPacket {
    packet: PortPacket,
    observer: Option<u64>,
    /// What a user packet costs its writer's account while it is queued:
    /// see [`Port::push_user_charged`]. Given back when it is dropped --
    /// read, cancelled, or freed with the port.
    _charge: QueueCharge,
}

#[derive(Debug)]
struct Observer {
    source: (KoID, HandleValue),
    key: u64,
    signals: Signal,
    options: WaitAsyncOptions,
    cancel: Option<Receiver<()>>,
    /// Whether an asserted signal may now queue this observer's packet.
    ///
    /// `WaitAsyncOptions::EDGE` asks for the packet on an inactive→active
    /// transition *after* the call, so an observer registered while its
    /// signals are already asserted starts unarmed and arms the first time
    /// they are seen inactive. Everything else is armed from the start.
    ///
    /// It lives here rather than as a "first call" latch in the callback.
    /// A latch only suppresses the very first evaluation, so the next
    /// change on the object — including a change to a signal this observer
    /// does not even watch — queued a packet for a signal that had never
    /// gone inactive. Keeping the state beside the observer also makes the
    /// callback a pure function of it and the signal it is handed, so
    /// evaluating it twice for one signal cannot invent an edge.
    edge_armed: bool,
}

impl Observer {
    fn handle_closed(&mut self) -> bool {
        self.cancel
            .as_mut()
            .is_some_and(|cancel| !matches!(cancel.try_recv(), Ok(None)))
    }
}

#[derive(Debug)]
struct PortInterruptPacket {
    timestamp: i64,
    key: u64,
    pid: u64,
}

impl From<PortInterruptPacket> for PacketInterrupt {
    fn from(packet: PortInterruptPacket) -> Self {
        PacketInterrupt {
            timestamp: packet.timestamp,
            _reserved0: 0,
            _reserved1: 0,
            _reserved2: 0,
        }
    }
}

impl Port {
    /// Create a new `Port`.
    pub fn new(options: u32) -> ZxResult<Arc<Self>> {
        Ok(Arc::new(Port {
            base: KObjectBase::default(),
            options: PortOptions::from_bits(options).ok_or(ZxError::INVALID_ARGS)?,
            inner: Mutex::default(),
        }))
    }

    /// Push a `packet` into the port.
    pub fn push(&self, packet: impl Into<PortPacket>) {
        self.inner.lock().queue.push_back(QueuedPacket {
            packet: packet.into(),
            observer: None,
            _charge: QueueCharge::none(),
        });
        // Asserted only once `inner` is released: see `announce`.
        self.announce();
    }

    /// Assert `READABLE` for a packet just queued, with `inner` released.
    ///
    /// `signal_change` runs the observers' callbacks synchronously, and an
    /// observer may be another port that watches this one. If that port
    /// watches back -- `A` waits on `B`, `B` waits on `A` -- the callback
    /// chain comes round to `signal_observer` on this port and asks for
    /// `inner` again. These are spin locks with interrupts off and they do
    /// not nest, so asserting while still holding it wedged the CPU on the
    /// first packet queued into the cycle. By the time the chain comes back
    /// here, `READABLE` is already set and `signal_change` returns without
    /// taking its own lock, so `inner` was the only lock that re-entered.
    ///
    /// Asserting late is safe against the clears in `wait` and `cancel`,
    /// which happen under `inner` and only when the queues are empty: the
    /// packet went in before this, so a clear that came after it saw the
    /// packet gone, and a clear that came before it is followed by this
    /// assertion. A packet is never left queued without `READABLE`. What can
    /// happen is `READABLE` asserted over queues a racing `wait` has already
    /// emptied; `wait` finds nothing, clears it under `inner`, and goes back
    /// to sleep.
    fn announce(&self) {
        self.base.signal_set(Signal::READABLE);
    }

    /// Push a `User` type `packet` into the port.
    pub fn push_user(&self, packet: impl Into<PortPacket>) -> ZxResult<()> {
        self.push_user_charged(packet, None)
    }

    /// [`push_user`](Self::push_user), with the packet charged to `to` while
    /// it is queued (see [`QueueAccount`]): `NO_MEMORY`, and nothing queued,
    /// when it refuses.
    pub fn push_user_charged(
        &self,
        packet: impl Into<PortPacket>,
        to: Option<Arc<dyn QueueAccount>>,
    ) -> ZxResult<()> {
        let mut packet = packet.into();
        // Zircon's `PortDispatcher::QueueUser` does the same: whatever type the
        // caller wrote, a queued packet is a user packet.
        packet.type_ = PacketType::User as u32;
        {
            let mut inner = self.inner.lock();
            if inner.queue.len() >= MAX_ALLOCATED_PACKET_COUNT_PER_PORT {
                return Err(ZxError::SHOULD_WAIT);
            }
            let charge = QueueCharge::try_new(to, core::mem::size_of::<QueuedPacket>())?;
            inner.queue.push_back(QueuedPacket {
                packet,
                observer: None,
                _charge: charge,
            });
        }
        self.announce();
        Ok(())
    }

    /// Register a one-shot signal wait, identified by its source handle and key.
    ///
    /// A port may not watch **itself**: `NOT_SUPPORTED`, as in Zircon. The
    /// packet it would queue says only that the port itself became readable,
    /// so there is nothing to lose by refusing.
    ///
    /// A **cycle** of ports each watching the next is allowed, as in Zircon.
    /// It used to wedge the CPU on the first packet queued into it, because
    /// `READABLE` was asserted with `inner` held and the observer chain came
    /// back round for `inner`; every path that queues now asserts it after
    /// releasing `inner` (see `announce`), so the chain finds it free.
    pub fn wait_async(
        self: &Arc<Self>,
        object: &Arc<dyn KernelObject>,
        source: (KoID, HandleValue),
        key: u64,
        signals: Signal,
        options: WaitAsyncOptions,
        cancel: Option<Receiver<()>>,
    ) -> ZxResult<usize> {
        if object.id() == self.base.id {
            return Err(ZxError::NOT_SUPPORTED);
        }
        let (id, observers) = {
            let mut inner = self.inner.lock();
            inner.next_observer += 1;
            let id = inner.next_observer;
            inner.observers.insert(
                id,
                Observer {
                    source,
                    key,
                    signals,
                    edge_armed: !options.contains(WaitAsyncOptions::EDGE),
                    options,
                    cancel,
                },
            );
            // An observer whose handle closed is only ever noticed when its
            // signal fires, so a port can carry thousands that are dead;
            // Zircon drops them at the close. They must not count against
            // `MAX_PORT_OBSERVERS`: `PortStressTest.CloseWaitRace` registers
            // waits on an event, closes it every hundred, and never fires
            // one, and was killed for too many observers that were all
            // dead. The sweep is O(n), so it runs only when the limit is
            // reached, which makes it amortised O(1) per registration.
            if inner.observers.len() > MAX_PORT_OBSERVERS {
                inner
                    .observers
                    .retain(|_, observer| !observer.handle_closed());
            }
            (id, inner.observers.len())
        };
        let port = Arc::downgrade(self);
        object.add_signal_callback(Box::new(move |observed| {
            let Some(port) = port.upgrade() else {
                return true;
            };
            port.signal_observer(id, observed)
        }));
        // How many the port holds with this one, counted while it was being
        // put in: the registration that went past `MAX_PORT_OBSERVERS` is
        // the one that owes its thread the policy exception, and a count
        // read afterwards could blame a registration that was within it.
        Ok(observers)
    }

    /// How many observers this port holds right now, [`MAX_PORT_OBSERVERS`]
    /// being the number past which a registration owes its thread the
    /// policy exception.
    pub fn observer_count(&self) -> usize {
        self.inner.lock().observers.len()
    }

    fn signal_observer(&self, id: u64, observed: Signal) -> bool {
        let mut inner = self.inner.lock();
        let Some(observer) = inner.observers.get_mut(&id) else {
            return true;
        };
        if observer.handle_closed() {
            inner.observers.remove(&id);
            return true;
        }
        if !observer.edge_armed {
            // Edge-triggered, and the signals were asserted when the wait
            // was registered: nothing queues until they have gone inactive.
            observer.edge_armed = !observed.intersects(observer.signals);
            return false;
        }
        if !observed.intersects(observer.signals) {
            return false;
        }
        let timestamp = if observer
            .options
            .intersects(WaitAsyncOptions::TIMESTAMP | WaitAsyncOptions::BOOT_TIMESTAMP)
        {
            kernel_hal::timer::timer_now().as_nanos() as u64
        } else {
            0
        };
        let packet = PortPacketRepr {
            key: observer.key,
            status: ZxError::OK as i32,
            data: PayloadRepr::Signal(PacketSignal {
                trigger: observer.signals,
                observed,
                count: 1,
                timestamp,
                _reserved1: 0,
            }),
        }
        .into();
        inner.queue.push_back(QueuedPacket {
            packet,
            observer: Some(id),
            _charge: QueueCharge::none(),
        });
        drop(inner);
        self.announce();
        true
    }

    /// Cancel pending waits and queued packets matching a key and optional source.
    pub fn cancel(&self, source: Option<(KoID, HandleValue)>, key: u64) -> ZxResult {
        let mut inner = self.inner.lock();
        let mut found = false;
        inner.observers.retain(|_, observer| {
            let matched = observer.key == key && source.is_none_or(|s| s == observer.source);
            found |= matched;
            !matched
        });
        let PortInner {
            queue, observers, ..
        } = &mut *inner;
        queue.retain(|queued| {
            let remove = match queued.observer {
                Some(id) => !observers.contains_key(&id),
                None => source.is_none() && queued.packet.key == key,
            };
            found |= remove;
            !remove
        });
        if inner.queue.is_empty() && inner.interrupt_queue.is_empty() {
            self.base.signal_clear(Signal::READABLE);
        }
        if found {
            Ok(())
        } else {
            Err(ZxError::NOT_FOUND)
        }
    }

    /// Push an `InterruptPacket` into the port.
    pub(crate) fn push_interrupt(&self, timestamp: i64, key: u64) -> u64 {
        let mut inner = self.inner.lock();
        inner.interrupt_pid += 1;
        let pid = inner.interrupt_pid;
        inner.interrupt_queue.push_back(PortInterruptPacket {
            timestamp,
            key,
            pid,
        });
        inner.interrupt_grave.insert(pid);
        drop(inner);
        self.announce();
        pid
    }

    /// Remove an `InterruptPacket` from the port.
    /// Return whether the packet is in the port
    pub(crate) fn remove_interrupt(&self, pid: u64) -> bool {
        let mut inner = self.inner.lock();
        inner.interrupt_grave.remove(&pid)
    }

    /// Asynchronous wait until at least one packet is available, then take out the earliest
    /// (in FIFO order) available packet.
    pub async fn wait(self: &Arc<Self>) -> PortPacket {
        let object = self.clone() as Arc<dyn KernelObject>;
        loop {
            object.wait_signal(Signal::READABLE).await;
            let mut inner = self.inner.lock();
            if self.can_bind_to_interrupt() {
                while let Some(packet) = inner.interrupt_queue.pop_front() {
                    let in_queue = inner.interrupt_grave.remove(&packet.pid);
                    if inner.queue.is_empty() && inner.interrupt_queue.is_empty() {
                        self.base.signal_clear(Signal::READABLE);
                    }
                    if !in_queue {
                        continue;
                    }
                    return PortPacketRepr {
                        key: packet.key,
                        status: ZxError::OK as i32,
                        data: PayloadRepr::Interrupt(packet.into()),
                    }
                    .into();
                }
            }
            while let Some(queued) = inner.queue.pop_front() {
                if inner.queue.is_empty()
                    && (inner.interrupt_queue.is_empty() || !self.can_bind_to_interrupt())
                {
                    self.base.signal_clear(Signal::READABLE);
                }
                if let Some(id) = queued.observer {
                    let Some(mut observer) = inner.observers.remove(&id) else {
                        continue;
                    };
                    if observer.handle_closed() {
                        continue;
                    }
                }
                return queued.packet;
            }
            // Nothing to take. Either the packets this wakeup was for went
            // to another waiter, or `READABLE` was asserted after a racing
            // `wait` had already emptied the queues (see `announce`). Left
            // asserted, `wait_signal` would return at once and this loop
            // would spin; the queues are empty under `inner`, so clearing it
            // here cannot hide a packet.
            if inner.queue.is_empty()
                && (inner.interrupt_queue.is_empty() || !self.can_bind_to_interrupt())
            {
                self.base.signal_clear(Signal::READABLE);
            }
        }
    }

    /// Get the number of packets in queue.
    #[allow(dead_code)]
    fn len(&self) -> usize {
        self.inner.lock().queue.len()
    }

    /// Check whether the port can be bound to an interrupt.
    pub fn can_bind_to_interrupt(&self) -> bool {
        self.options.contains(PortOptions::BIND_TO_INTERUPT)
    }
}

bitflags! {
    /// Options for one-shot asynchronous signal waits.
    pub struct WaitAsyncOptions: u32 {
        /// Include a monotonic timestamp in the signal packet.
        const TIMESTAMP = 1;
        /// Ignore the signal state at registration.
        const EDGE = 2;
        /// Include a boot timeline timestamp in the signal packet.
        const BOOT_TIMESTAMP = 4;
    }

    /// If you need this port to be bound to an interrupt, pass **BIND_TO_INTERRUPT** to *options*,
    /// otherwise it should be **0**.
    pub struct PortOptions: u32 {
        #[allow(clippy::identity_op)]
        /// Allow this port to be bound to an interrupt.
        const BIND_TO_INTERUPT         = 1 << 0;
    }
}

#[cfg(test)]
mod tests {
    /// A user packet charged to its writer's account holds it while queued:
    /// `NO_MEMORY` past the limit, given back when it is read, cancelled,
    /// or freed with the port.
    #[async_std::test]
    async fn a_charged_user_packet_is_given_back_when_it_goes() {
        use super::*;
        use crate::object::test_account::TestAccount;
        let cost = core::mem::size_of::<QueuedPacket>();
        let account = TestAccount::with_limit(2 * cost);
        let to = || Some(account.clone() as Arc<dyn QueueAccount>);
        let packet = |key| PortPacketRepr {
            key,
            status: 0,
            data: PayloadRepr::User([0; 32]),
        };
        let port = Port::new(0).unwrap();
        port.push_user_charged(packet(1), to()).unwrap();
        port.push_user_charged(packet(2), to()).unwrap();
        assert_eq!(
            port.push_user_charged(packet(3), to()),
            Err(ZxError::NO_MEMORY)
        );
        assert_eq!(account.charged(), 2 * cost);
        assert_eq!(port.wait().await.key, 1);
        assert_eq!(account.charged(), cost, "a read gives back");
        port.cancel(None, 2).unwrap();
        assert_eq!(account.charged(), 0, "a cancel gives back");
        port.push_user_charged(packet(4), to()).unwrap();
        drop(port);
        assert_eq!(account.charged(), 0, "the port's death gives back");
    }

    /// A port asked to watch itself used to be accepted, and then the first
    /// packet queued to it wedged the CPU for good: every path that queues
    /// held `inner` across the `signal_set` that tells the observers, and
    /// `signal_change` runs those callbacks under its own lock, so
    /// `signal_observer` asked for `inner` from inside the critical section
    /// already holding it. Spin locks with interrupts off do not nest.
    ///
    /// The watchdog is the point: before the refusal this test **hung**, and a
    /// hang says nothing.
    #[test]
    fn a_port_cannot_watch_itself() {
        use super::*;
        use std::sync::mpsc;
        use std::time::Duration;

        let port = Port::new(0).unwrap();
        let itself = port.clone() as Arc<dyn KernelObject>;
        assert_eq!(
            port.wait_async(
                &itself,
                (0, 0),
                42,
                Signal::READABLE,
                WaitAsyncOptions::empty(),
                None,
            ),
            Err(ZxError::NOT_SUPPORTED),
        );

        // And queueing to it still works, which is what used to wedge.
        let (done, finished) = mpsc::channel();
        let queued = std::thread::spawn(move || {
            let sent = port.push_user(PortPacketRepr {
                key: 1,
                status: 0,
                data: PayloadRepr::User([0; 32]),
            });
            let _ = done.send(sent);
        });
        finished
            .recv_timeout(Duration::from_secs(30))
            .expect("queueing a packet to a port that was asked to watch itself wedged")
            .unwrap();
        queued.join().unwrap();
    }

    use super::*;
    use std::time::Duration;

    /// Two ports watching each other, the way an event loop that nests
    /// another one's port in its own ends up. Queueing to one used to wedge
    /// the CPU: `READABLE` was asserted with `inner` held, the observer
    /// chain ran `B` and came back to `A`'s `signal_observer`, which asked
    /// for `A`'s `inner` again. Each port must instead end up with the
    /// packet saying the other became readable, and `A` with its own.
    ///
    /// The watchdog is the point: before the fix this test **hung**.
    #[test]
    fn ports_watching_each_other_do_not_wedge_on_a_queued_packet() {
        use futures::FutureExt;
        use std::sync::mpsc;

        let a = Port::new(0).unwrap();
        let b = Port::new(0).unwrap();
        let (a_obj, b_obj) = (
            a.clone() as Arc<dyn KernelObject>,
            b.clone() as Arc<dyn KernelObject>,
        );
        b.wait_async(
            &a_obj,
            (1, 1),
            10,
            Signal::READABLE,
            WaitAsyncOptions::empty(),
            None,
        )
        .unwrap();
        a.wait_async(
            &b_obj,
            (2, 2),
            20,
            Signal::READABLE,
            WaitAsyncOptions::empty(),
            None,
        )
        .unwrap();

        let (done, finished) = mpsc::channel();
        let queued = std::thread::spawn(move || {
            let sent = a.push_user(PortPacketRepr {
                key: 1,
                status: 0,
                data: PayloadRepr::User([0; 32]),
            });
            let _ = done.send((sent, a, b));
        });
        let (sent, a, b) = finished
            .recv_timeout(Duration::from_secs(30))
            .expect("queueing a packet into a cycle of ports wedged");
        sent.unwrap();
        queued.join().unwrap();

        // `A` holds the user packet, then the packet saying `B` became readable.
        assert_eq!(a.signal(), Signal::READABLE);
        assert_eq!(a.wait().now_or_never().unwrap().key, 1);
        assert_eq!(a.wait().now_or_never().unwrap().key, 20);
        assert_eq!(a.signal(), Signal::empty());
        // `B` holds the one saying `A` became readable.
        assert_eq!(b.signal(), Signal::READABLE);
        assert_eq!(b.wait().now_or_never().unwrap().key, 10);
        assert_eq!(b.signal(), Signal::empty());
    }

    /// `READABLE` is asserted after `inner` is released, so it can land on
    /// a queue another waiter has already emptied. `wait` must clear it and
    /// sleep rather than spin on a signal that has nothing behind it.
    #[test]
    fn a_stale_readable_over_an_empty_queue_does_not_make_wait_spin() {
        use futures::FutureExt;
        use std::sync::mpsc;

        let port = Port::new(0).unwrap();
        port.base.signal_set(Signal::READABLE);
        let (done, finished) = mpsc::channel();
        std::thread::spawn(move || {
            let polled = port.wait().now_or_never().is_none();
            let _ = done.send((polled, port.signal()));
        });
        let (pending, signal) = finished
            .recv_timeout(Duration::from_secs(30))
            .expect("wait spun on READABLE over an empty queue");
        assert!(pending, "wait returned a packet from an empty port");
        assert_eq!(signal, Signal::empty());
    }

    /// Past the limit, the observers whose handle has closed are swept
    /// before the count is read: they are not observers any more, only
    /// entries nobody has had a reason to remove.
    #[test]
    fn a_closed_handle_s_observers_do_not_count_against_the_limit() {
        use alloc::vec::Vec;
        use futures::channel::oneshot;
        let port = Port::new(0).unwrap();
        let object = DummyObject::new() as Arc<dyn KernelObject>;
        let mut closers = Vec::new();
        for n in 0..MAX_PORT_OBSERVERS {
            let (closer, closed) = oneshot::channel();
            closers.push(closer);
            port.wait_async(
                &object,
                (0, n as HandleValue),
                42,
                Signal::READABLE,
                WaitAsyncOptions::empty(),
                Some(closed),
            )
            .unwrap();
        }
        assert_eq!(port.observer_count(), MAX_PORT_OBSERVERS);
        // Close every handle but the first; nothing fires, so nothing
        // notices until the next registration pushes the port over.
        for closer in closers.drain(1..) {
            drop(closer);
        }
        assert_eq!(port.observer_count(), MAX_PORT_OBSERVERS);
        port.wait_async(
            &object,
            (0, 0),
            42,
            Signal::READABLE,
            WaitAsyncOptions::empty(),
            None,
        )
        .unwrap();
        assert_eq!(
            port.observer_count(),
            2,
            "the one still open and the one just registered"
        );
    }

    /// The count a registration is judged by is the port's, across every
    /// object it watches, and the one past `MAX_PORT_OBSERVERS` is still
    /// registered: the exception is the syscall's business, not a refusal.
    #[test]
    fn every_registration_counts_against_the_port_and_none_is_refused() {
        let port = Port::new(0).unwrap();
        let one = DummyObject::new() as Arc<dyn KernelObject>;
        let other = DummyObject::new() as Arc<dyn KernelObject>;
        assert_eq!(port.observer_count(), 0);
        for (n, object) in IntoIterator::into_iter([&one, &other, &one]).enumerate() {
            port.wait_async(
                object,
                (0, n as HandleValue),
                42,
                Signal::READABLE,
                WaitAsyncOptions::empty(),
                None,
            )
            .unwrap();
            assert_eq!(port.observer_count(), n + 1);
        }
        assert!(
            MAX_PORT_OBSERVERS > 3,
            "the limit is the kernel's, not this test's three"
        );
    }

    /// `ZX_WAIT_ASYNC_EDGE` asks for the packet on an inactive→active
    /// transition *after* the call, so a signal that was already asserted
    /// when the wait was registered has to go away before it can arrive.
    #[test]
    fn an_edge_wait_needs_its_signal_to_go_inactive_first() {
        use futures::FutureExt;
        let port = Port::new(0).unwrap();
        let object = DummyObject::new() as Arc<dyn KernelObject>;
        object.signal_set(Signal::READABLE);
        port.wait_async(
            &object,
            (1, 4),
            7,
            Signal::READABLE,
            WaitAsyncOptions::EDGE,
            None,
        )
        .unwrap();
        assert!(port.wait().now_or_never().is_none());
        // A change to a signal this wait does not even watch is not an edge
        // on the one it does.
        object.signal_set(Signal::USER_SIGNAL_0);
        assert!(port.wait().now_or_never().is_none());
        // Nor is the signal going away.
        object.signal_clear(Signal::READABLE);
        assert!(port.wait().now_or_never().is_none());
        // This is the transition it asked for.
        object.signal_set(Signal::READABLE);
        assert_eq!(port.wait().now_or_never().unwrap().key, 7);
    }

    #[test]
    fn an_edge_wait_on_an_idle_signal_fires_on_the_first_assertion() {
        use futures::FutureExt;
        let port = Port::new(0).unwrap();
        let object = DummyObject::new() as Arc<dyn KernelObject>;
        port.wait_async(
            &object,
            (1, 4),
            7,
            Signal::READABLE,
            WaitAsyncOptions::EDGE,
            None,
        )
        .unwrap();
        assert!(port.wait().now_or_never().is_none());
        object.signal_set(Signal::READABLE);
        assert_eq!(port.wait().now_or_never().unwrap().key, 7);
    }

    #[test]
    fn a_level_wait_fires_for_a_signal_that_is_already_asserted() {
        use futures::FutureExt;
        let port = Port::new(0).unwrap();
        let object = DummyObject::new() as Arc<dyn KernelObject>;
        object.signal_set(Signal::READABLE);
        port.wait_async(
            &object,
            (1, 4),
            7,
            Signal::READABLE,
            WaitAsyncOptions::empty(),
            None,
        )
        .unwrap();
        assert_eq!(port.wait().now_or_never().unwrap().key, 7);
    }

    /// Asking for a timestamp is the only reason `signal_observer` reads the
    /// clock; without it the packet carries a zero, which is what a reader
    /// checks to know whether the field means anything.
    #[test]
    fn only_a_timestamped_wait_stamps_its_packet() {
        use futures::FutureExt;
        for (options, stamped) in [
            (WaitAsyncOptions::empty(), false),
            (WaitAsyncOptions::TIMESTAMP, true),
            (WaitAsyncOptions::BOOT_TIMESTAMP, true),
        ] {
            let before = kernel_hal::timer::timer_now().as_nanos() as u64;
            let port = Port::new(0).unwrap();
            let object = DummyObject::new() as Arc<dyn KernelObject>;
            port.wait_async(&object, (1, 4), 7, Signal::READABLE, options, None)
                .unwrap();
            object.signal_set(Signal::READABLE);
            let packet = port.wait().now_or_never().unwrap().decode().unwrap();
            let PayloadRepr::Signal(signal) = packet.data else {
                panic!("a signal wait answers with a signal packet");
            };
            if stamped {
                assert!(signal.timestamp >= before, "options: {:?}", options);
            } else {
                assert_eq!(signal.timestamp, 0, "options: {:?}", options);
            }
        }
    }

    /// The cancel token is the handle the wait was registered against. When
    /// it closes the wait is off, and the observer goes with it there and
    /// then: a port that waited until the next `port.wait()` to notice would
    /// answer `cancel` as if the wait were still live.
    #[test]
    fn a_wait_whose_handle_closed_queues_nothing_and_is_forgotten() {
        use futures::FutureExt;
        let port = Port::new(0).unwrap();
        let object = DummyObject::new() as Arc<dyn KernelObject>;
        let (sender, receiver) = futures::channel::oneshot::channel();
        port.wait_async(
            &object,
            (1, 4),
            7,
            Signal::READABLE,
            WaitAsyncOptions::empty(),
            Some(receiver),
        )
        .unwrap();
        drop(sender);
        object.signal_set(Signal::READABLE);
        assert_eq!(port.cancel(None, 7), Err(ZxError::NOT_FOUND));
        assert!(port.wait().now_or_never().is_none());
    }

    /// And when the handle closes after the packet is already queued, the
    /// packet is dropped on the way out rather than reported to a wait
    /// nobody is on any more.
    #[test]
    fn a_queued_packet_whose_handle_closed_is_dropped_on_the_way_out() {
        use futures::FutureExt;
        let port = Port::new(0).unwrap();
        let object = DummyObject::new() as Arc<dyn KernelObject>;
        let (sender, receiver) = futures::channel::oneshot::channel();
        port.wait_async(
            &object,
            (1, 4),
            7,
            Signal::READABLE,
            WaitAsyncOptions::empty(),
            Some(receiver),
        )
        .unwrap();
        object.signal_set(Signal::READABLE);
        drop(sender);
        assert!(port.wait().now_or_never().is_none());
    }

    #[test]
    fn cancellation_distinguishes_source_handles_and_queued_packets() {
        use futures::FutureExt;
        let port = Port::new(0).unwrap();
        let object = DummyObject::new() as Arc<dyn KernelObject>;
        for source in [(1, 4), (1, 8)] {
            port.wait_async(
                &object,
                source,
                7,
                Signal::READABLE,
                WaitAsyncOptions::empty(),
                None,
            )
            .unwrap();
        }
        port.cancel(Some((1, 4)), 7).unwrap();
        object.signal_set(Signal::READABLE);
        assert_eq!(port.cancel(Some((1, 4)), 7), Err(ZxError::NOT_FOUND));
        assert_eq!(port.wait().now_or_never().unwrap().key, 7);
        assert_eq!(port.cancel(None, 7), Err(ZxError::NOT_FOUND));
        port.wait_async(
            &object,
            (1, 4),
            9,
            Signal::READABLE,
            WaitAsyncOptions::empty(),
            None,
        )
        .unwrap();
        port.cancel(None, 9).unwrap();
        assert!(port.wait().now_or_never().is_none());
    }

    /// `handle_closed` decides whether a wait still has anybody behind it,
    /// and **both of its answers matter**. The tests that already watch it go
    /// through `cancel`, which reaches the same `NOT_FOUND` by another road
    /// when the observer is still in place, so inverting the whole predicate
    /// passed green. Asking the queue directly is what tells the two apart.
    #[test]
    fn a_wait_queues_a_packet_only_while_its_handle_is_still_open() {
        // Still open: the signal queues, which is the half that an inverted
        // `handle_closed` throws away.
        let port = Port::new(0).unwrap();
        let object = DummyObject::new() as Arc<dyn KernelObject>;
        let (alive, receiver) = futures::channel::oneshot::channel();
        port.wait_async(
            &object,
            (1, 4),
            7,
            Signal::READABLE,
            WaitAsyncOptions::empty(),
            Some(receiver),
        )
        .unwrap();
        assert_eq!(port.len(), 0);
        object.signal_set(Signal::READABLE);
        assert_eq!(
            port.len(),
            1,
            "a wait whose handle is still open queued nothing"
        );
        drop(alive);

        // Closed before the signal: nothing queues at all.
        let port = Port::new(0).unwrap();
        let object = DummyObject::new() as Arc<dyn KernelObject>;
        let (sender, receiver) = futures::channel::oneshot::channel();
        port.wait_async(
            &object,
            (1, 4),
            7,
            Signal::READABLE,
            WaitAsyncOptions::empty(),
            Some(receiver),
        )
        .unwrap();
        drop(sender);
        object.signal_set(Signal::READABLE);
        assert_eq!(
            port.len(),
            0,
            "a wait whose handle is gone queued a packet for nobody"
        );
    }

    /// One port holds `MAX_ALLOCATED_PACKET_COUNT / 8` user packets, and the
    /// limit is **inclusive**: the one that reaches it is the last one in.
    /// Without a test, both the eighth of the budget and the off-by-one at
    /// the edge passed green -- and this is the cap that stops one process
    /// from putting the kernel heap into a port nobody drains.
    #[test]
    fn a_port_holds_an_eighth_of_the_packet_budget_and_not_one_more() {
        assert_eq!(
            MAX_ALLOCATED_PACKET_COUNT_PER_PORT,
            MAX_ALLOCATED_PACKET_COUNT / 8,
            "the per-port share is not an eighth any more"
        );

        let port = Port::new(0).unwrap();
        let packet = || PortPacketRepr {
            key: 1,
            status: 0,
            data: PayloadRepr::User([0; 32]),
        };
        for i in 0..MAX_ALLOCATED_PACKET_COUNT_PER_PORT {
            port.push_user(packet())
                .unwrap_or_else(|e| panic!("packet {} of the budget was refused: {:?}", i, e));
        }
        assert_eq!(port.len(), MAX_ALLOCATED_PACKET_COUNT_PER_PORT);
        assert_eq!(
            port.push_user(packet()).err(),
            Some(ZxError::SHOULD_WAIT),
            "the port took one past its own limit"
        );
        assert_eq!(port.len(), MAX_ALLOCATED_PACKET_COUNT_PER_PORT);
    }

    /// Cancelling a *handle*'s waits must not sweep up the user packets
    /// somebody else queued under the same key. Only `cancel(None, key)`
    /// reaches those, and with the source dropped from the test the two cases
    /// were indistinguishable.
    #[test]
    fn cancelling_one_handle_leaves_the_user_packets_alone() {
        let port = Port::new(0).unwrap();
        let object = DummyObject::new() as Arc<dyn KernelObject>;
        port.wait_async(
            &object,
            (1, 4),
            7,
            Signal::READABLE,
            WaitAsyncOptions::empty(),
            None,
        )
        .unwrap();
        port.push_user(PortPacketRepr {
            key: 7,
            status: 0,
            data: PayloadRepr::User([0; 32]),
        })
        .unwrap();
        assert_eq!(port.len(), 1);

        // Cancelling the handle's wait takes the wait and nothing else.
        port.cancel(Some((1, 4)), 7).unwrap();
        assert_eq!(
            port.len(),
            1,
            "cancelling a handle threw away a user packet that was not its own"
        );

        // Cancelling without a source is what reaches the user packet.
        port.cancel(None, 7).unwrap();
        assert_eq!(port.len(), 0);
    }

    /// A port created with `BIND_TO_INTERUPT` that is only carrying ordinary
    /// packets still has to drop `READABLE` when the last one leaves.
    ///
    /// The condition in `wait` reads "the queue is empty **and** either there
    /// are no interrupts waiting **or** this port would not deliver them
    /// anyway". Turning that `or` into an `and` leaves a bound port that has
    /// no interrupts pending asserting `READABLE` over an empty queue, and
    /// the next `wait` on it spins: `wait_signal(READABLE)` returns at once,
    /// finds nothing to pop, and goes round again. Every test here used an
    /// unbound port, where the second half of the `or` is true and hides it.
    #[test]
    fn a_port_bound_to_interrupts_goes_quiet_when_its_last_packet_leaves() {
        use futures::FutureExt;
        let port = Port::new(PortOptions::BIND_TO_INTERUPT.bits()).unwrap();
        assert!(port.can_bind_to_interrupt());

        port.push_user(PortPacketRepr {
            key: 3,
            status: 0,
            data: PayloadRepr::User([0; 32]),
        })
        .unwrap();
        assert_eq!(port.signal(), Signal::READABLE);

        assert_eq!(port.wait().now_or_never().unwrap().key, 3);
        assert_eq!(port.len(), 0);
        assert_eq!(
            port.signal(),
            Signal::empty(),
            "an empty port is still telling waiters it has something"
        );
    }

    #[test]
    fn observers_do_not_keep_ports_alive() {
        let object = DummyObject::new() as Arc<dyn KernelObject>;
        let port = Port::new(0).unwrap();
        let weak = Arc::downgrade(&port);
        port.wait_async(
            &object,
            (1, 4),
            7,
            Signal::READABLE,
            WaitAsyncOptions::empty(),
            None,
        )
        .unwrap();
        drop(port);
        assert!(weak.upgrade().is_none());
        object.signal_set(Signal::READABLE);
    }

    #[test]
    fn new() {
        assert!(Port::new(0).is_ok());
        assert!(Port::new(1).is_ok());
        assert_eq!(Port::new(2).unwrap_err(), ZxError::INVALID_ARGS);
    }

    #[async_std::test]
    async fn wait() {
        let port = Port::new(0).unwrap();
        let object = DummyObject::new() as Arc<dyn KernelObject>;
        object.send_signal_to_port_async(Signal::READABLE, &port, 1);

        let packet_repr2 = PortPacketRepr {
            key: 2,
            status: ZxError::OK as i32,
            data: PayloadRepr::Signal(PacketSignal {
                trigger: Signal::WRITABLE,
                observed: Signal::WRITABLE,
                count: 1,
                timestamp: 0,
                _reserved1: 0,
            }),
        };
        async_std::task::spawn({
            let port = port.clone();
            let object = object.clone();
            let packet2 = packet_repr2.clone();
            async move {
                // Assert an irrelevant signal to test the `false` branch of the callback for `READABLE`.
                object.signal_set(Signal::USER_SIGNAL_0);
                object.signal_clear(Signal::USER_SIGNAL_0);
                object.signal_set(Signal::READABLE);
                async_std::task::sleep(Duration::from_millis(1)).await;
                port.push(packet2);
            }
        });

        let packet = port.wait().await;
        let packet_repr = PortPacketRepr {
            key: 1,
            status: ZxError::OK as i32,
            data: PayloadRepr::Signal(PacketSignal {
                trigger: Signal::READABLE,
                observed: Signal::READABLE,
                count: 1,
                timestamp: 0,
                _reserved1: 0,
            }),
        };
        assert_eq!(packet.decode().unwrap(), packet_repr);

        let packet = port.wait().await;
        assert_eq!(packet.decode().unwrap(), packet_repr2);

        // Test asserting signal before `send_signal_to_port_async`.
        let port = Port::new(0).unwrap();
        let object = DummyObject::new() as Arc<dyn KernelObject>;
        object.signal_set(Signal::READABLE);
        object.send_signal_to_port_async(Signal::READABLE, &port, 1);
        let packet = port.wait().await;
        assert_eq!(packet.decode().unwrap(), packet_repr);
    }

    /// `push_user` gets the struct `sys_port_queue` read out of the caller's
    /// memory, so its type is whatever the process wrote. Zircon's
    /// `PortDispatcher::QueueUser` overwrites it and leaves the rest alone.
    #[async_std::test]
    async fn a_queued_packet_is_a_user_packet_whatever_the_caller_wrote() {
        #[allow(unsafe_code)]
        fn packet_from_bytes(type_: u32, status: i32) -> PortPacket {
            let mut bytes = [0u8; 48];
            bytes[0..8].copy_from_slice(&9u64.to_le_bytes());
            bytes[8..12].copy_from_slice(&type_.to_le_bytes());
            bytes[12..16].copy_from_slice(&status.to_le_bytes());
            bytes[16..48].copy_from_slice(&[0x5a; 32]);
            unsafe { core::ptr::read_unaligned(bytes.as_ptr() as *const PortPacket) }
        }

        // 9 is `ZX_PKT_TYPE_PAGE_REQUEST`, which has no payload and used to
        // panic the kernel on the way in; 8 is not a type at all.
        for type_ in [0u32, 6, 8, 9, u32::MAX] {
            let port = Port::new(0).unwrap();
            port.push_user(packet_from_bytes(type_, -77)).unwrap();
            let queued = port.wait().await;
            assert_eq!(queued.type_, PacketType::User as u32);
            assert_eq!(queued.status, -77, "the status is carried through");
            assert_eq!(queued.decode().unwrap().data, PayloadRepr::User([0x5a; 32]));
        }
    }
}
