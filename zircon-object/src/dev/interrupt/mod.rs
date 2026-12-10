use {
    self::event_interrupt::*,
    self::pci_interrupt::*,
    self::virtual_interrupt::*,
    crate::dev::pci::IPciNode,
    crate::object::*,
    crate::signal::*,
    alloc::{boxed::Box, sync::Arc},
    bitflags::bitflags,
    kernel_hal::sync::Mutex,
};

mod event_interrupt;
mod pci_interrupt;
mod virtual_interrupt;

trait InterruptTrait: Sync + Send {
    /// Mask the interrupt.
    fn mask(&self);
    /// Unmask the interrupt.
    fn unmask(&self);
    /// Register the interrupt to the given handler.
    fn register_handler(&self, handler: Box<dyn Fn() + Send + Sync>) -> ZxResult;
    /// Unregister the interrupt to the given handler.
    fn unregister_handler(&self) -> ZxResult;
    /// Send the interrupt to CPU `cpu` from now on (`IRQFOLLOW`); `false`
    /// where it cannot be moved.
    fn follow(&self, _cpu: usize) -> bool {
        false
    }
}

/// An interrupt line some other code owns, for [`Interrupt::new_line`]:
/// the controller of a device handed to a userspace driver, say. The
/// handler runs in interrupt context.
pub trait IrqLine: Sync + Send {
    /// Stop the line from interrupting.
    fn mask(&self);
    /// Let it interrupt again.
    fn unmask(&self);
    /// Run `handler` on every interrupt of the line, from now on.
    fn register_handler(&self, handler: Box<dyn Fn() + Send + Sync>) -> ZxResult;
    /// Stop running it.
    fn unregister_handler(&self) -> ZxResult;
    /// Send the line to CPU `cpu` from now on; `false` where the
    /// controller cannot.
    fn follow(&self, _cpu: usize) -> bool {
        false
    }
}

struct LineInterrupt(Box<dyn IrqLine>);

impl InterruptTrait for LineInterrupt {
    fn mask(&self) {
        self.0.mask()
    }
    fn unmask(&self) {
        self.0.unmask()
    }
    fn register_handler(&self, handler: Box<dyn Fn() + Send + Sync>) -> ZxResult {
        self.0.register_handler(handler)
    }
    fn unregister_handler(&self) -> ZxResult {
        self.0.unregister_handler()
    }
    fn follow(&self, cpu: usize) -> bool {
        self.0.follow(cpu)
    }
}

impl_kobject!(Interrupt);

// ── IRQFOLLOW: an interrupt goes to the CPU of the thread that waits for it ──
//
// Every device interrupt is armed at boot to the boot CPU. A served
// driver's thread lives on some other CPU, so each interrupt woke CPU 0,
// which then had to send a wake IPI to the driver's CPU (and on a 20-CPU
// machine CPUs 0-3 carried 19-25 % of the load and the rest 5-9 %). Now
// (on by default; `IRQFOLLOW=0` turns it off) an interrupt whose waiter is seen on the same CPU for
// [`FOLLOW_AFTER`] waits in a row is moved there: the interrupt itself then
// wakes the right CPU, and the wake is local.

static IRQ_FOLLOW: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static FOLLOW_MOVED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static FOLLOW_REFUSED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Waits in a row on one CPU before the interrupt moves there: a driver
/// thread that wanders does not drag its interrupt along each time.
pub const FOLLOW_AFTER: u32 = 4;

/// Turn interrupt following on or off (`IRQFOLLOW=0` at boot: off).
pub fn set_irq_follow(on: bool) {
    IRQ_FOLLOW.store(on, core::sync::atomic::Ordering::Relaxed);
}

/// `(moved, refused)`: interrupts moved to their waiter's CPU, and ones
/// whose controller could not move them (they stay where they were).
pub fn irq_follow_stats() -> (u64, u64) {
    use core::sync::atomic::Ordering::Relaxed;
    (FOLLOW_MOVED.load(Relaxed), FOLLOW_REFUSED.load(Relaxed))
}

/// The target byte of a follow word that means "never again": the
/// controller said no.
const FOLLOW_REFUSED_MARK: u32 = 0xff;

/// One wait seen on CPU `cpu`, in the follow word `word` (target + 1 in
/// bits 0-7, 0 = where boot put it; candidate + 1 in 8-15; how many waits in
/// a row on the candidate in 16-23). The new word, and whether to move the
/// interrupt to `cpu` now.
pub fn follow_step(word: u32, cpu: u8) -> (u32, bool) {
    let target = word & 0xff;
    if target == FOLLOW_REFUSED_MARK || cpu >= 0xfe {
        return (word, false);
    }
    let me = cpu as u32 + 1;
    if target == me {
        return (target, false);
    }
    let cand = (word >> 8) & 0xff;
    let count = if cand == me {
        ((word >> 16) & 0xff) + 1
    } else {
        1
    };
    if count >= FOLLOW_AFTER {
        return (me, true);
    }
    (target | me << 8 | count << 16, false)
}

/// Interrupts - Usermode I/O interrupt delivery.
///
/// ## SYNOPSIS
///
/// Interrupt objects allow userspace to create, signal, and wait on hardware interrupts.
pub struct Interrupt {
    base: KObjectBase,
    has_vcpu: bool,
    flags: InterruptFlags,
    inner: Mutex<InterruptInner>,
    trait_: Box<dyn InterruptTrait>,
    /// How many times its handler ran, and when last (ns since boot): for
    /// [`Interrupt::describe`], what a hung driver's kill reports.
    fires: core::sync::atomic::AtomicU64,
    last_fire_ns: core::sync::atomic::AtomicU64,
    /// `IRQFOLLOW`'s word ([`follow_step`]).
    follow: core::sync::atomic::AtomicU32,
}

#[derive(Default)]
struct InterruptInner {
    state: InterruptState,
    port: Option<Arc<Port>>,
    key: u64,
    timestamp: i64,
    defer_unmask: bool,
    packet_id: u64,
}

/// Puts a wait that was dropped half way back to
/// [`InterruptState::Idle`] (see [`Interrupt::wait`]).
struct GivenUp<'a>(&'a Mutex<InterruptInner>);

impl Drop for GivenUp<'_> {
    fn drop(&mut self) {
        let mut inner = self.0.lock();
        if inner.state == InterruptState::Waiting {
            inner.state = InterruptState::Idle;
        }
    }
}

impl Drop for Interrupt {
    fn drop(&mut self) {
        // Closing a handle has nobody to report to, and `destroy` has two
        // ordinary ways to answer with an error: `NOT_FOUND`, when the
        // interrupt's packet has already been taken out of the port -- which is
        // what happens every single time the program actually received the
        // interrupt it was waiting for -- and whatever `unregister_handler`
        // answers. An `unwrap` here made closing such a handle a kernel panic,
        // and `zx_interrupt_create(ZX_INTERRUPT_VIRTUAL)` asks for no resource
        // at all, so any process could reach it.
        if let Err(err) = self.destroy() {
            debug!("interrupt dropped: destroy answered {:?}", err);
        }
    }
}

impl Interrupt {
    /// Create a new virtual interrupt.
    pub fn new_virtual() -> Arc<Self> {
        Arc::new(Interrupt {
            base: KObjectBase::new(),
            has_vcpu: false,
            flags: InterruptFlags::VIRTUAL,
            inner: Default::default(),
            trait_: VirtualInterrupt::new(),
            fires: Default::default(),
            last_fire_ns: Default::default(),
            follow: Default::default(),
        })
    }

    /// Create a new physical interrupt.
    pub fn new_physical(vector: usize, options: InterruptOptions) -> ZxResult<Arc<Self>> {
        let mode = options.to_mode();
        if mode != InterruptOptions::MODE_DEFAULT && mode != InterruptOptions::MODE_EDGE_HIGH {
            // Only the edge-high line is wired up here. The rest are real modes
            // a driver may ask for -- level-high is what legacy PCI INTx uses --
            // so this is a supported syscall answering about an unsupported
            // option, not a place for `unimplemented!()`.
            warn!("interrupt mode {:?} is not supported", mode);
            return Err(ZxError::NOT_SUPPORTED);
        }
        if options.contains(InterruptOptions::REMAP_IRQ) {
            warn!("Skip Interrupt.Remap");
        }
        let interrupt = Arc::new(Interrupt {
            base: KObjectBase::new(),
            has_vcpu: false,
            flags: InterruptFlags::empty(),
            inner: Default::default(),
            trait_: EventInterrupt::new(vector),
            fires: Default::default(),
            last_fire_ns: Default::default(),
            follow: Default::default(),
        });
        let interrupt_clone = interrupt.clone();
        interrupt
            .trait_
            .register_handler(Box::new(move || interrupt_clone.handle_interrupt()))?;
        interrupt.trait_.unmask();
        Ok(interrupt)
    }

    /// An interrupt object over a line another driver owns ([`IrqLine`]).
    ///
    /// A `level` line stays asserted until the device is serviced, which
    /// here happens in userspace, long after the handler has returned: so
    /// the handler masks it (`MASK_POSTWAIT`) and the next wait or ack
    /// unmasks it (`UNMASK_PREWAIT`), once the driver has had its chance to
    /// quiet the device. Without that the line would interrupt again the
    /// moment the handler returned, forever. An edge line (an MSI) is left
    /// unmasked throughout.
    pub fn new_line(line: Box<dyn IrqLine>, level: bool) -> ZxResult<Arc<Self>> {
        let flags = if level {
            InterruptFlags::MASK_POSTWAIT | InterruptFlags::UNMASK_PREWAIT
        } else {
            InterruptFlags::empty()
        };
        let interrupt = Arc::new(Interrupt {
            base: KObjectBase::new(),
            has_vcpu: false,
            flags,
            inner: Default::default(),
            trait_: Box::new(LineInterrupt(line)),
            fires: Default::default(),
            last_fire_ns: Default::default(),
            follow: Default::default(),
        });
        let interrupt_clone = interrupt.clone();
        interrupt
            .trait_
            .register_handler(Box::new(move || interrupt_clone.handle_interrupt()))?;
        interrupt.trait_.unmask();
        Ok(interrupt)
    }

    /// Create a new PCI interrupt.
    pub fn new_pci(device: Arc<dyn IPciNode>, vector: u32, maskable: bool) -> ZxResult<Arc<Self>> {
        let interrupt = Arc::new(Interrupt {
            base: KObjectBase::new(),
            has_vcpu: false,
            flags: InterruptFlags::UNMASK_PREWAIT_UNLOCKED,
            inner: Default::default(),
            trait_: PciInterrupt::new(device, vector, maskable),
            fires: Default::default(),
            last_fire_ns: Default::default(),
            follow: Default::default(),
        });
        let interrupt_clone = interrupt.clone();
        interrupt
            .trait_
            .register_handler(Box::new(move || interrupt_clone.handle_interrupt()))?;
        interrupt.trait_.unmask();
        Ok(interrupt)
    }

    /// Bind the interrupt object to a port.
    pub fn bind(&self, port: &Arc<Port>, key: u64) -> ZxResult {
        let mut inner = self.inner.lock();
        match inner.state {
            InterruptState::Destroy => return Err(ZxError::CANCELED),
            InterruptState::Waiting => return Err(ZxError::BAD_STATE),
            _ => (),
        }
        if inner.port.is_some() || self.has_vcpu {
            return Err(ZxError::ALREADY_BOUND);
        }
        if self
            .flags
            .contains(InterruptFlags::UNMASK_PREWAIT_UNLOCKED | InterruptFlags::MASK_POSTWAIT)
        {
            return Err(ZxError::INVALID_ARGS);
        }
        inner.port = Some(port.clone());
        inner.key = key;
        if inner.state == InterruptState::Triggered {
            inner.packet_id = port.as_ref().push_interrupt(inner.timestamp, inner.key);
            // Spent: the latched timestamp belonged to this delivery. Leaving
            // it set made the next `ack` queue the very same timestamp a
            // second time -- `ack` queues whatever is latched -- and the
            // trigger that had arrived in between was dropped on the way in,
            // because a trigger only latches when nothing is latched already.
            // The other two places that deliver a latched timestamp
            // (`trigger` itself, and the interrupt handler) both clear it.
            inner.timestamp = 0;
            inner.state = InterruptState::NeedAck;
        }
        Ok(())
    }

    /// Unbind the interrupt object from a port.
    ///
    /// Unbinding the port removes previously queued packets to the port.
    pub fn unbind(&self, port: &Arc<Port>) -> ZxResult {
        let mut inner = self.inner.lock();
        if inner.port.is_none() || inner.port.as_ref().unwrap().id() != port.id() {
            return Err(ZxError::NOT_FOUND);
        }
        if inner.state == InterruptState::Destroy {
            return Err(ZxError::CANCELED);
        }
        port.remove_interrupt(inner.packet_id);
        inner.port = None;
        inner.key = 0;
        Ok(())
    }

    /// Triggers a virtual interrupt object.
    pub fn trigger(&self, timestamp: i64) -> ZxResult {
        if !self.flags.contains(InterruptFlags::VIRTUAL) {
            return Err(ZxError::BAD_STATE);
        }
        let mut inner = self.inner.lock();
        if inner.timestamp == 0 {
            inner.timestamp = timestamp;
        }
        if inner.state == InterruptState::Destroy {
            return Err(ZxError::CANCELED);
        }
        if inner.state == InterruptState::NeedAck && inner.port.is_some() {
            return Ok(());
        }
        if let Some(port) = &inner.port {
            // TODO: use a function to send the package
            inner.packet_id = port.push_interrupt(timestamp, inner.key);
            if self.flags.contains(InterruptFlags::MASK_POSTWAIT) {
                self.trait_.mask();
            }
            inner.timestamp = 0;
            inner.state = InterruptState::NeedAck;
        } else {
            inner.state = InterruptState::Triggered;
            self.base.signal_set(Signal::INTERRUPT_SIGNAL);
        }
        Ok(())
    }

    /// Acknowledge the interrupt and re-arm it.
    pub fn ack(&self) -> ZxResult {
        let mut inner = self.inner.lock();
        if inner.port.is_none() {
            return Err(ZxError::BAD_STATE);
        }
        if inner.state == InterruptState::Destroy {
            return Err(ZxError::CANCELED);
        }
        if inner.state == InterruptState::NeedAck {
            if self.flags.contains(InterruptFlags::UNMASK_PREWAIT) {
                self.trait_.unmask();
            } else if self.flags.contains(InterruptFlags::UNMASK_PREWAIT_UNLOCKED) {
                inner.defer_unmask = true;
            }
            if inner.timestamp > 0 {
                // TODO: use a function to send the package
                inner.packet_id = inner
                    .port
                    .as_ref()
                    .unwrap()
                    .as_ref()
                    .push_interrupt(inner.timestamp, inner.key);
                if self.flags.contains(InterruptFlags::MASK_POSTWAIT) {
                    self.trait_.mask();
                }
                inner.timestamp = 0;
            } else {
                inner.state = InterruptState::Idle;
            }
        }
        if inner.defer_unmask {
            self.trait_.unmask();
        }
        Ok(())
    }

    /// Destroy the interrupt.
    pub fn destroy(&self) -> ZxResult {
        self.trait_.mask();
        self.trait_.unregister_handler()?;
        let mut inner = self.inner.lock();
        if let Some(port) = &inner.port {
            let in_queue = port.remove_interrupt(inner.packet_id);
            match inner.state {
                InterruptState::NeedAck => {
                    inner.state = InterruptState::Destroy;
                    if !in_queue {
                        Err(ZxError::NOT_FOUND)
                    } else {
                        Ok(())
                    }
                }
                InterruptState::Idle => {
                    inner.state = InterruptState::Destroy;
                    Ok(())
                }
                _ => Ok(()),
            }
        } else {
            inner.state = InterruptState::Destroy;
            self.base.signal_set(Signal::INTERRUPT_SIGNAL);
            Ok(())
        }
    }

    /// Wait until the interrupt is triggered.
    ///
    /// A wait given up before the interrupt came -- its future dropped, by
    /// a deadline (`eclipse_interrupt_wait_for`) or a signal that sends the
    /// thread back to userspace -- leaves the interrupt as if nobody had
    /// waited ([`InterruptState::Idle`]), not [`InterruptState::Waiting`],
    /// which only a wait in progress may be in: the next wait would answer
    /// `BAD_STATE` and the driver behind it would never sleep on its
    /// device again.
    pub async fn wait(self: &Arc<Self>) -> ZxResult<i64> {
        self.follow_waiter();
        let mut defer_unmask = false;
        let object = self.clone() as Arc<dyn KernelObject>;
        let _given_up = GivenUp(&self.inner);
        loop {
            {
                let mut inner = self.inner.lock();
                if inner.port.is_some() || self.has_vcpu {
                    return Err(ZxError::BAD_STATE);
                }
                match inner.state {
                    InterruptState::Destroy => return Err(ZxError::CANCELED),
                    InterruptState::Triggered => {
                        inner.state = InterruptState::NeedAck;
                        let timestamp = inner.timestamp;
                        inner.timestamp = 0;
                        self.base.signal_clear(Signal::INTERRUPT_SIGNAL);
                        return Ok(timestamp);
                    }
                    InterruptState::NeedAck => {
                        if self.flags.contains(InterruptFlags::UNMASK_PREWAIT) {
                            self.trait_.unmask();
                        } else if self.flags.contains(InterruptFlags::UNMASK_PREWAIT_UNLOCKED) {
                            defer_unmask = true;
                        }
                    }
                    InterruptState::Idle => (),
                    _ => return Err(ZxError::BAD_STATE),
                }
                inner.state = InterruptState::Waiting;
            }
            if defer_unmask {
                self.trait_.unmask();
            }
            object.wait_signal(Signal::INTERRUPT_SIGNAL).await;
        }
    }

    /// `IRQFOLLOW`: count this wait on the CPU it runs on, and move the
    /// interrupt there once [`follow_step`] says so.
    fn follow_waiter(&self) {
        use core::sync::atomic::Ordering::Relaxed;
        if !IRQ_FOLLOW.load(Relaxed) {
            return;
        }
        let cpu = kernel_hal::cpu::cpu_id();
        let (word, go) = follow_step(self.follow.load(Relaxed), cpu);
        if !go {
            self.follow.store(word, Relaxed);
            return;
        }
        if self.trait_.follow(cpu as usize) {
            FOLLOW_MOVED.fetch_add(1, Relaxed);
            self.follow.store(word, Relaxed);
        } else {
            FOLLOW_REFUSED.fetch_add(1, Relaxed);
            self.follow.store(FOLLOW_REFUSED_MARK, Relaxed);
        }
    }

    /// One line on where it stands, for a hung driver's report: its
    /// state, whether its signal is up, and how often and how long ago its
    /// handler last ran. A wait that sleeps while the handler kept firing
    /// is a lost wakeup; one whose handler went quiet is a lost interrupt.
    pub fn describe(&self) -> alloc::string::String {
        use core::sync::atomic::Ordering::Relaxed;
        let state = self.inner.try_lock().map_or_else(
            || alloc::string::String::from("locked"),
            |i| alloc::format!("{:?}", i.state),
        );
        let last = self.last_fire_ns.load(Relaxed);
        let ago_ms = if last == 0 {
            alloc::string::String::from("never")
        } else {
            let now = kernel_hal::timer::timer_now().as_nanos() as u64;
            alloc::format!("{} ms ago", now.saturating_sub(last) / 1_000_000)
        };
        alloc::format!(
            "interrupt {}: {}, signal {}, fired {} times, last {}",
            self.id(),
            state,
            if self.base.signal().contains(Signal::INTERRUPT_SIGNAL) {
                "up"
            } else {
                "down"
            },
            self.fires.load(Relaxed),
            ago_ms,
        )
    }

    fn handle_interrupt(&self) {
        use core::sync::atomic::Ordering::Relaxed;
        self.fires.fetch_add(1, Relaxed);
        self.last_fire_ns
            .store(kernel_hal::timer::timer_now().as_nanos() as u64, Relaxed);
        let mut inner = self.inner.lock();
        if self.flags.contains(InterruptFlags::MASK_POSTWAIT) {
            self.trait_.mask();
        }
        if inner.timestamp == 0 {
            // Not sure ZX_CLOCK_MONOTONIC or ZX_CLOCK_UTC
            inner.timestamp = kernel_hal::timer::timer_now().as_nanos() as i64;
        }
        match &inner.port {
            Some(port) => {
                if inner.state != InterruptState::NeedAck {
                    // TODO: use a function to send the package
                    inner.packet_id = port.as_ref().push_interrupt(inner.timestamp, inner.key);
                    if self.flags.contains(InterruptFlags::MASK_POSTWAIT) {
                        self.trait_.mask();
                    }
                    inner.timestamp = 0;

                    inner.state = InterruptState::NeedAck;
                }
            }
            None => {
                self.base.signal_set(Signal::INTERRUPT_SIGNAL);
                inner.state = InterruptState::Triggered;
            }
        }
    }
}

#[derive(PartialEq, Debug, Default)]
enum InterruptState {
    Waiting = 0,
    Destroy = 1,
    Triggered = 2,
    NeedAck = 3,
    #[default]
    Idle = 4,
}

bitflags! {
    /// Bits for Interrupt.flags.
    pub struct InterruptFlags: u32 {
        #[allow(clippy::identity_op)]
        /// The interrupt is virtual.
        const VIRTUAL                  = 1 << 0;
        /// The interrupt should be unmasked before waiting on the event.
        const UNMASK_PREWAIT           = 1 << 1;
        /// The same as **INTERRUPT_UNMASK_PREWAIT** except release the dispatcher
        /// spinlock before waiting.
        const UNMASK_PREWAIT_UNLOCKED  = 1 << 2;
        /// The interrupt should be masked following waiting.
        const MASK_POSTWAIT            = 1 << 4;
    }
}

bitflags! {
    /// Interrupt bind flags.
    pub struct InterruptOptions: u32 {
        #[allow(clippy::identity_op)]
        /// Remap interrupt request(IRQ).
        const REMAP_IRQ = 0x1;
        /// Default mode.
        const MODE_DEFAULT = 0 << 1;
        /// Falling edge triggered.
        const MODE_EDGE_LOW = 1 << 1;
        /// Rising edge triggered.
        const MODE_EDGE_HIGH = 2 << 1;
        /// Low level triggered.
        const MODE_LEVEL_LOW = 3 << 1;
        /// High level triggered.
        const MODE_LEVEL_HIGH = 4 << 1;
        /// Falling/rising edge triggered.
        const MODE_EDGE_BOTH = 5 << 1;
        /// Virtual interrupt.
        const VIRTUAL = 0x10;
    }
}

impl InterruptOptions {
    /// Extract the mode bits.
    pub fn to_mode(self) -> Self {
        InterruptOptions::from_bits_truncate(0xe) & self
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn an_interrupt_follows_its_waiter_after_four_waits_in_a_row() {
        let mut w = 0;
        for _ in 0..FOLLOW_AFTER - 1 {
            let (n, go) = follow_step(w, 5);
            assert!(!go);
            w = n;
        }
        // One wait elsewhere starts the count again.
        let (n, go) = follow_step(w, 7);
        assert!(!go);
        let mut w = n;
        for i in 0..FOLLOW_AFTER {
            let (n, go) = follow_step(w, 5);
            assert_eq!(go, i == FOLLOW_AFTER - 1);
            w = n;
        }
        assert_eq!(w, 6);
        // On its CPU already: nothing moves.
        assert_eq!(follow_step(w, 5), (6, false));
        // A controller that said no is never asked again.
        assert_eq!(
            follow_step(FOLLOW_REFUSED_MARK, 3),
            (FOLLOW_REFUSED_MARK, false)
        );
    }

    use super::*;
    use alloc::{vec, vec::Vec};

    #[async_std::test]
    async fn bind() {
        let interrupt = Interrupt::new_virtual();
        let port = Port::new(1).unwrap();
        assert_eq!(interrupt.unbind(&port).unwrap_err(), ZxError::NOT_FOUND);
        assert!(interrupt.bind(&port, 1).is_ok());

        assert!(interrupt.destroy().is_ok());
        assert_eq!(interrupt.unbind(&port).unwrap_err(), ZxError::CANCELED);

        let interrupt = Interrupt::new_virtual();
        assert_eq!(interrupt.unbind(&port).unwrap_err(), ZxError::NOT_FOUND);
        assert!(interrupt.bind(&port, 1).is_ok());

        assert!(interrupt.trigger(1234).is_ok());
        let packet = port.wait().await;
        assert_eq!(
            packet.decode().unwrap(),
            PortPacketRepr {
                key: 1,
                status: ZxError::OK as i32,
                data: PayloadRepr::Interrupt(PacketInterrupt {
                    timestamp: 1234,
                    _reserved0: 0,
                    _reserved1: 0,
                    _reserved2: 0,
                }),
            }
        );
        assert!(interrupt.unbind(&port).is_ok());
    }

    /// The key of the sentinel interrupt `drain` queues behind everything else.
    const SENTINEL: u64 = u64::MAX;

    /// Bind a fresh virtual interrupt to a fresh port and hand both back.
    fn bound() -> (Arc<Interrupt>, Arc<Port>) {
        let interrupt = Interrupt::new_virtual();
        let port = Port::new(1).unwrap();
        interrupt.bind(&port, 42).unwrap();
        (interrupt, port)
    }

    /// Every interrupt packet waiting on `port` right now, as `(key,
    /// timestamp)` in the order they come out.
    ///
    /// The sentinel queued behind them is what makes this terminate: a `wait`
    /// on an empty port blocks for ever, so a test whose packet was never
    /// queued would hang the whole suite instead of failing with a name. The
    /// timeout is the second half of the same guard, for when the sentinel
    /// itself does not come back recognisable.
    async fn drain(port: &Arc<Port>) -> Vec<(u64, i64)> {
        let sentinel = Interrupt::new_virtual();
        sentinel.bind(port, SENTINEL).unwrap();
        sentinel.trigger(1).unwrap();
        let mut out = Vec::new();
        loop {
            let packet = answers("the port, with a sentinel queued on it", port.wait()).await;
            let repr = packet.decode().unwrap();
            let timestamp = match repr.data {
                PayloadRepr::Interrupt(i) => i.timestamp,
                other => panic!("not an interrupt packet: {:?}", other),
            };
            if repr.key == SENTINEL {
                return out;
            }
            out.push((repr.key, timestamp));
        }
    }

    /// `f`, or a panic if it is still not finished after a second. The waits
    /// under test either answer at once or never, so a second is generous and
    /// a timeout is a failure, not a slow machine.
    async fn answers<T>(what: &str, f: impl core::future::Future<Output = T>) -> T {
        match async_std::future::timeout(core::time::Duration::from_secs(1), f).await {
            Ok(value) => value,
            Err(_) => panic!("{} never answered", what),
        }
    }

    #[async_std::test]
    /// The ordinary life of an interrupt: bind it to a port, trigger it, read
    /// the packet, close the handle. Reading the packet takes it out of the
    /// port, so the `destroy` that runs on drop answers `NOT_FOUND` -- and
    /// `unwrap`ping that answer was a kernel panic on the last step, reachable
    /// from any process, since a virtual interrupt asks for no resource.
    async fn closing_a_handle_after_the_packet_arrived_is_not_a_panic() {
        let (interrupt, port) = bound();
        interrupt.trigger(1234).unwrap();
        assert_eq!(drain(&port).await, vec![(42, 1234)]);
        drop(interrupt);
    }

    #[async_std::test]
    /// `zx_interrupt_destroy` still reports it, though: the error is how the
    /// caller learns the packet was already consumed. Only closing the handle
    /// has nobody to tell.
    async fn destroy_still_reports_that_the_packet_was_already_taken() {
        let (interrupt, port) = bound();
        interrupt.trigger(1234).unwrap();
        assert_eq!(drain(&port).await, vec![(42, 1234)]);
        assert_eq!(interrupt.destroy(), Err(ZxError::NOT_FOUND));
        // And the second destroy, the one on drop, is quiet.
        drop(interrupt);
    }

    #[async_std::test]
    /// Closing a handle takes the interrupt's own packet out of the port.
    /// Otherwise the program would be handed an interrupt from an object it no
    /// longer has, and the line would stay unmasked.
    async fn closing_a_handle_takes_its_pending_packet_with_it() {
        let port = Port::new(1).unwrap();
        let going = Interrupt::new_virtual();
        let staying = Interrupt::new_virtual();
        going.bind(&port, 1).unwrap();
        staying.bind(&port, 2).unwrap();
        going.trigger(1000).unwrap();
        staying.trigger(2000).unwrap();

        drop(going);
        assert_eq!(drain(&port).await, vec![(2, 2000)]);
    }

    #[async_std::test]
    /// An interrupt never bound, and one destroyed by hand first: neither is an
    /// error on the way out either.
    async fn the_other_ways_of_closing_a_handle_are_quiet_too() {
        drop(Interrupt::new_virtual());

        let (interrupt, port) = bound();
        interrupt.destroy().unwrap();
        drop(interrupt);
        assert_eq!(drain(&port).await, vec![]);
    }

    #[test]
    /// Every interrupt mode but the one wired up answers `NOT_SUPPORTED`.
    /// Level-high is what legacy PCI INTx asks for, so this is not an exotic
    /// option, and it used to panic the kernel from `zx_interrupt_create`.
    fn a_mode_this_kernel_does_not_wire_up_is_an_error_not_a_panic() {
        for mode in [
            InterruptOptions::MODE_EDGE_LOW,
            InterruptOptions::MODE_LEVEL_LOW,
            InterruptOptions::MODE_LEVEL_HIGH,
            InterruptOptions::MODE_EDGE_BOTH,
        ] {
            assert_eq!(
                Interrupt::new_physical(33, mode).err(),
                Some(ZxError::NOT_SUPPORTED),
                "{:?}",
                mode,
            );
            // The rest of the options word does not change the answer.
            assert_eq!(
                Interrupt::new_physical(33, mode | InterruptOptions::REMAP_IRQ).err(),
                Some(ZxError::NOT_SUPPORTED),
                "{:?}",
                mode,
            );
        }
    }

    #[test]
    /// `to_mode` reads the mode bits and nothing else, whatever else the
    /// options word carries. This is what decides which of the arms above a
    /// `zx_interrupt_create` lands in.
    fn the_mode_bits_are_the_only_thing_to_mode_reads() {
        let noise = InterruptOptions::REMAP_IRQ | InterruptOptions::VIRTUAL;
        for mode in [
            InterruptOptions::MODE_DEFAULT,
            InterruptOptions::MODE_EDGE_LOW,
            InterruptOptions::MODE_EDGE_HIGH,
            InterruptOptions::MODE_LEVEL_LOW,
            InterruptOptions::MODE_LEVEL_HIGH,
            InterruptOptions::MODE_EDGE_BOTH,
        ] {
            assert_eq!((mode | noise).to_mode(), mode, "{:?}", mode);
            assert_eq!(mode.to_mode(), mode, "{:?}", mode);
        }
        // And the bits it reads are exactly the three the modes live in.
        assert_eq!(noise.to_mode(), InterruptOptions::MODE_DEFAULT);
    }

    #[async_std::test]
    /// An interrupt that fires again before the last one was acknowledged is
    /// remembered, not queued twice: nothing more arrives until the `ack`, and
    /// what arrives then is the timestamp that was waiting.
    async fn a_second_trigger_is_remembered_until_it_is_acknowledged() {
        let (interrupt, port) = bound();
        interrupt.trigger(1000).unwrap();
        assert_eq!(drain(&port).await, vec![(42, 1000)]);

        interrupt.trigger(2000).unwrap();
        interrupt.trigger(3000).unwrap();
        assert_eq!(
            drain(&port).await,
            vec![],
            "a trigger before the ack queues nothing",
        );

        interrupt.ack().unwrap();
        assert_eq!(drain(&port).await, vec![(42, 2000)]);
        // That left it needing another ack, and nothing is pending now.
        interrupt.ack().unwrap();
        assert_eq!(drain(&port).await, vec![]);
    }

    #[async_std::test]
    /// Binding is once, to one port, and only while the interrupt is alive.
    async fn binding_answers_for_every_way_of_getting_it_wrong() {
        let interrupt = Interrupt::new_virtual();
        let port = Port::new(1).unwrap();
        let other = Port::new(1).unwrap();

        assert_eq!(interrupt.unbind(&port), Err(ZxError::NOT_FOUND));
        interrupt.bind(&port, 42).unwrap();
        assert_eq!(interrupt.bind(&port, 42), Err(ZxError::ALREADY_BOUND));
        assert_eq!(interrupt.bind(&other, 42), Err(ZxError::ALREADY_BOUND));
        assert_eq!(interrupt.unbind(&other), Err(ZxError::NOT_FOUND));
        interrupt.unbind(&port).unwrap();
        // Unbound again, it can be bound somewhere else.
        interrupt.bind(&other, 7).unwrap();

        interrupt.destroy().unwrap();
        assert_eq!(interrupt.bind(&port, 42), Err(ZxError::CANCELED));
        assert_eq!(interrupt.unbind(&other), Err(ZxError::CANCELED));
    }

    #[async_std::test]
    /// A destroyed interrupt answers `CANCELED` and stops queueing packets.
    async fn a_destroyed_interrupt_stops_answering() {
        let (interrupt, port) = bound();
        interrupt.destroy().unwrap();
        assert_eq!(interrupt.trigger(1234), Err(ZxError::CANCELED));
        assert_eq!(interrupt.ack(), Err(ZxError::CANCELED));
        assert_eq!(drain(&port).await, vec![]);

        // Unbound, `wait` is the one that answers. Bound, it answers
        // `BAD_STATE` first -- the port is how a bound interrupt is read, and
        // that is true whether or not it has been destroyed.
        let alone = Interrupt::new_virtual();
        alone.destroy().unwrap();
        assert_eq!(
            answers("wait on a destroyed interrupt", alone.wait()).await,
            Err(ZxError::CANCELED),
        );
        assert_eq!(
            answers("wait on a bound interrupt", interrupt.wait()).await,
            Err(ZxError::BAD_STATE),
        );
    }

    #[async_std::test]
    /// Waiting and a port are the two ways of receiving an interrupt, and they
    /// are exclusive: a bound interrupt is read through its port.
    async fn an_interrupt_bound_to_a_port_is_not_waited_on() {
        let (interrupt, _port) = bound();
        assert_eq!(
            answers("wait on a bound interrupt", interrupt.wait()).await,
            Err(ZxError::BAD_STATE),
        );
        // Acknowledging is the other way round: it needs the port.
        let alone = Interrupt::new_virtual();
        assert_eq!(alone.ack(), Err(ZxError::BAD_STATE));
    }

    #[async_std::test]
    /// Without a port, the trigger raises the signal and `wait` hands back the
    /// timestamp it was given and clears the signal behind it.
    async fn waiting_hands_back_the_timestamp_and_clears_the_signal() {
        let interrupt = Interrupt::new_virtual();
        assert!(!interrupt.signal().contains(Signal::INTERRUPT_SIGNAL));
        interrupt.trigger(777).unwrap();
        assert!(interrupt.signal().contains(Signal::INTERRUPT_SIGNAL));
        assert_eq!(
            answers("wait after a trigger", interrupt.wait()).await,
            Ok(777),
        );
        assert!(!interrupt.signal().contains(Signal::INTERRUPT_SIGNAL));
    }

    #[async_std::test]
    /// A trigger before the port is bound is not lost: binding queues it.
    async fn an_interrupt_that_fired_before_the_bind_is_delivered_by_it() {
        let interrupt = Interrupt::new_virtual();
        interrupt.trigger(555).unwrap();
        let port = Port::new(1).unwrap();
        interrupt.bind(&port, 9).unwrap();
        assert_eq!(drain(&port).await, vec![(9, 555)]);
    }

    #[test]
    /// The numbers the ABI carries: the bits of `zx_interrupt_create`'s
    /// options word, and the object's own flags. The gap at bit 3 of the
    /// flags is deliberate -- the post-wait mask is 0x10 in `object.h` -- and
    /// filling it would make two flags share a bit.
    fn the_flag_and_option_bits_are_the_numbers_the_abi_names() {
        assert_eq!(InterruptFlags::VIRTUAL.bits(), 0x1);
        assert_eq!(InterruptFlags::UNMASK_PREWAIT.bits(), 0x2);
        assert_eq!(InterruptFlags::UNMASK_PREWAIT_UNLOCKED.bits(), 0x4);
        assert_eq!(InterruptFlags::MASK_POSTWAIT.bits(), 0x10);
        assert_eq!(InterruptOptions::REMAP_IRQ.bits(), 0x1);
        for (mode, value) in [
            (InterruptOptions::MODE_DEFAULT, 0x0),
            (InterruptOptions::MODE_EDGE_LOW, 0x2),
            (InterruptOptions::MODE_EDGE_HIGH, 0x4),
            (InterruptOptions::MODE_LEVEL_LOW, 0x6),
            (InterruptOptions::MODE_LEVEL_HIGH, 0x8),
            (InterruptOptions::MODE_EDGE_BOTH, 0xa),
        ] {
            assert_eq!(mode.bits(), value, "{:?}", mode);
            // Every mode fits in the three bits `to_mode` reads.
            assert_eq!(mode.to_mode(), mode, "{:?} is not all mode", mode);
        }
        // And asking for a virtual interrupt is not asking for a mode: its
        // bit is outside the ones the mode lives in.
        assert_eq!(InterruptOptions::VIRTUAL.bits(), 0x10);
        assert_eq!(
            InterruptOptions::VIRTUAL.to_mode(),
            InterruptOptions::MODE_DEFAULT
        );
    }

    #[async_std::test]
    /// A line that fires twice before anybody reads it reports when it first
    /// fired, not when it last did: the first timestamp is latched and the
    /// second trigger finds it there. Reading it spends it, so the one after
    /// that is its own again.
    async fn a_second_trigger_before_the_first_was_read_keeps_the_first_timestamp() {
        let interrupt = Interrupt::new_virtual();
        interrupt.trigger(1000).unwrap();
        interrupt.trigger(2000).unwrap();
        assert_eq!(
            answers("wait after two triggers", interrupt.wait()).await,
            Ok(1000),
        );

        interrupt.trigger(3000).unwrap();
        assert_eq!(
            answers("wait after the read", interrupt.wait()).await,
            Ok(3000),
            "the read did not spend the timestamp it handed back",
        );
    }

    #[async_std::test]
    /// Acknowledging an interrupt with a trigger waiting behind it queues
    /// that trigger and leaves the interrupt still needing an ack: the packet
    /// it has just queued has not been read yet, so the next one to arrive is
    /// latched rather than queued behind it.
    async fn an_ack_that_queues_a_packet_still_needs_its_own_ack() {
        let (interrupt, port) = bound();
        interrupt.trigger(1000).unwrap();
        assert_eq!(drain(&port).await, vec![(42, 1000)]);

        interrupt.trigger(2000).unwrap();
        interrupt.ack().unwrap();
        assert_eq!(drain(&port).await, vec![(42, 2000)]);

        interrupt.trigger(3000).unwrap();
        assert_eq!(
            drain(&port).await,
            vec![],
            "the ack re-armed the interrupt before its own packet was read",
        );
        interrupt.ack().unwrap();
        assert_eq!(drain(&port).await, vec![(42, 3000)]);
        // Nothing pending now, so this ack is the one that re-arms it.
        interrupt.ack().unwrap();
        assert_eq!(drain(&port).await, vec![]);
    }

    #[async_std::test]
    /// Unbinding takes the interrupt's queued packet out of the port with it,
    /// as closing the handle does. A packet left behind would be handed to
    /// the program as an interrupt from an object that is no longer bound to
    /// the port it arrived on.
    async fn unbinding_takes_its_pending_packet_with_it() {
        let port = Port::new(1).unwrap();
        let going = Interrupt::new_virtual();
        let staying = Interrupt::new_virtual();
        going.bind(&port, 1).unwrap();
        staying.bind(&port, 2).unwrap();
        going.trigger(1000).unwrap();
        staying.trigger(2000).unwrap();

        going.unbind(&port).unwrap();
        assert_eq!(drain(&port).await, vec![(2, 2000)]);
    }

    #[async_std::test]
    /// `zx_interrupt_destroy` on an interrupt whose packet is still in the
    /// port cancels it like any other: the packet goes, and the object
    /// answers CANCELED from then on rather than queueing another.
    async fn destroying_an_interrupt_with_a_packet_still_queued_cancels_it() {
        let (interrupt, port) = bound();
        interrupt.trigger(1000).unwrap();

        assert_eq!(interrupt.destroy(), Ok(()));
        assert_eq!(drain(&port).await, vec![]);
        assert_eq!(interrupt.trigger(2000), Err(ZxError::CANCELED));
        assert_eq!(interrupt.ack(), Err(ZxError::CANCELED));
        // And destroying it again is not an error: there is nothing left to
        // do, which is also what the destroy on drop finds.
        assert_eq!(interrupt.destroy(), Ok(()));
    }

    #[async_std::test]
    /// Destroying an interrupt somebody is already waiting on wakes them with
    /// CANCELED. It is the only way out of a wait on a line that never fires,
    /// so the signal the destroy raises is what the waiter is parked on.
    async fn destroying_an_interrupt_wakes_the_waiter() {
        let interrupt = Interrupt::new_virtual();
        let waiting = interrupt.clone();
        let waiter = async_std::task::spawn(async move { waiting.wait().await });
        // Long enough for the wait to park on the signal; destroying it
        // before that is the easy case, which the test above covers.
        async_std::task::sleep(core::time::Duration::from_millis(10)).await;

        interrupt.destroy().unwrap();

        assert_eq!(
            answers("the parked waiter", waiter).await,
            Err(ZxError::CANCELED),
        );
    }

    #[async_std::test]
    /// A trigger that arrives before the port is bound is delivered by the
    /// bind, and that spends its timestamp like any other delivery. It used
    /// to stay latched: the next ack queued the same timestamp a second time,
    /// and the trigger that had arrived behind it was lost.
    async fn the_bind_that_delivers_a_pending_trigger_spends_its_timestamp() {
        let interrupt = Interrupt::new_virtual();
        interrupt.trigger(555).unwrap();
        let port = Port::new(1).unwrap();
        interrupt.bind(&port, 9).unwrap();
        assert_eq!(drain(&port).await, vec![(9, 555)]);

        // It is waiting for an ack now, so the next trigger is latched.
        interrupt.trigger(666).unwrap();
        assert_eq!(drain(&port).await, vec![]);
        // And what the ack hands over is that trigger, not the delivered one
        // over again.
        interrupt.ack().unwrap();
        assert_eq!(drain(&port).await, vec![(9, 666)]);
        interrupt.ack().unwrap();
        assert_eq!(drain(&port).await, vec![]);
    }

    #[async_std::test]
    /// Waiting is one at a time: the second caller of `zx_interrupt_wait` on
    /// the same interrupt is told BAD_STATE rather than parked beside the
    /// first, because only one of them could be handed the timestamp and the
    /// other would be left parked on a signal that has already been cleared.
    async fn a_second_waiter_on_the_same_interrupt_is_refused() {
        let interrupt = Interrupt::new_virtual();
        let waiting = interrupt.clone();
        let first = async_std::task::spawn(async move { waiting.wait().await });

        // Wait for the precondition itself rather than for a length of time:
        // `bind` is refused with BAD_STATE exactly when the interrupt is in the
        // waiting state, so this says "the first waiter has parked" instead of
        // guessing how long parking takes. Until it has, the interrupt is still
        // idle and a second wait would park beside it, which is what the
        // assertion below has to be able to tell apart.
        let port = Port::new(1).unwrap();
        let mut parked = false;
        for _ in 0..1000 {
            if interrupt.bind(&port, 1) == Err(ZxError::BAD_STATE) {
                parked = true;
                break;
            }
            // It bound, so the waiter was not there yet. Put it back as it was
            // -- the waiter is parked on the signal, which binding does not
            // touch -- and look again.
            interrupt.unbind(&port).unwrap();
            async_std::task::sleep(core::time::Duration::from_millis(1)).await;
        }
        assert!(parked, "the spawned waiter never parked");

        assert_eq!(
            answers("the second waiter", interrupt.wait()).await,
            Err(ZxError::BAD_STATE),
        );

        // And the first one is still there, and still gets its interrupt.
        interrupt.trigger(4242).unwrap();
        assert_eq!(answers("the first waiter", first).await, Ok(4242));
    }

    /// A line that records what was done to it, and fires on demand.
    #[derive(Default)]
    struct FakeLine {
        masked: core::sync::atomic::AtomicBool,
        handler: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    }

    impl IrqLine for Arc<FakeLine> {
        fn mask(&self) {
            self.masked
                .store(true, core::sync::atomic::Ordering::SeqCst);
        }
        fn unmask(&self) {
            self.masked
                .store(false, core::sync::atomic::Ordering::SeqCst);
        }
        fn register_handler(&self, handler: Box<dyn Fn() + Send + Sync>) -> ZxResult {
            *self.handler.lock() = Some(handler);
            Ok(())
        }
        fn unregister_handler(&self) -> ZxResult {
            self.handler
                .lock()
                .take()
                .map(|_| ())
                .ok_or(ZxError::NOT_FOUND)
        }
    }

    impl FakeLine {
        fn fire(&self) {
            (self.handler.lock().as_ref().unwrap())();
        }
        fn is_masked(&self) -> bool {
            self.masked.load(core::sync::atomic::Ordering::SeqCst)
        }
    }

    #[async_std::test]
    async fn a_level_line_is_masked_when_it_fires_and_unmasked_by_the_next_wait() {
        let line = Arc::new(FakeLine::default());
        let interrupt = Interrupt::new_line(Box::new(line.clone()), true).unwrap();
        assert!(!line.is_masked(), "taken unmasked");
        line.fire();
        assert!(
            line.is_masked(),
            "masked until the driver has quieted the device"
        );
        assert!(answers("a fired line", interrupt.wait()).await.is_ok());
        assert!(
            line.is_masked(),
            "a wait that returns at once does not unmask"
        );
        // The next wait unmasks before it sleeps.
        let waiter = {
            let interrupt = interrupt.clone();
            async_std::task::spawn(async move { interrupt.wait().await })
        };
        while line.is_masked() {
            async_std::task::yield_now().await;
        }
        line.fire();
        assert!(answers("the second interrupt", waiter).await.is_ok());
        interrupt.destroy().unwrap();
        assert!(line.handler.lock().is_none(), "destroy gives the line back");
    }

    #[async_std::test]
    async fn an_edge_line_is_never_masked() {
        let line = Arc::new(FakeLine::default());
        let interrupt = Interrupt::new_line(Box::new(line.clone()), false).unwrap();
        line.fire();
        assert!(!line.is_masked());
        assert!(answers("a fired line", interrupt.wait()).await.is_ok());
        assert!(!line.is_masked());
    }
    #[async_std::test]
    /// A wait given up before the interrupt came (a deadline, a signal)
    /// leaves the interrupt waitable: the next wait sleeps until the next
    /// trigger instead of answering `BAD_STATE` at once.
    async fn a_wait_given_up_half_way_does_not_spoil_the_next() {
        let interrupt = Interrupt::new_virtual();
        let short = || core::time::Duration::from_millis(20);
        for round in 0..2 {
            // Twice: from Idle, then from NeedAck after an answer.
            for _ in 0..2 {
                assert!(
                    async_std::future::timeout(short(), interrupt.wait())
                        .await
                        .is_err(),
                    "round {}: a wait with nothing to answer slept",
                    round
                );
            }
            interrupt.trigger(40 + round).unwrap();
            assert_eq!(
                answers("a wait after some given up", interrupt.wait()).await,
                Ok(40 + round)
            );
        }
    }
}
