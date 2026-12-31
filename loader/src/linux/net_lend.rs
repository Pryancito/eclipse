//! [`ECLIPSE_NET_BORROW`](super::ECLIPSE_NET_BORROW) and
//! [`ECLIPSE_NET_LENT_TURN`](super::ECLIPSE_NET_LENT_TURN): a network card
//! the kernel drives, lent to a process that is the machine's network
//! stack.
//!
//! The kernel keeps the driver -- the registers, the rings, the interrupt
//! -- and the stack is the process's (`tools/eclipse-netstack`), which has
//! no driver of its own for such a card. The driver gives its frames to
//! the loan (`kernel_hal::drivers::net::lent`) and the card leaves the kernel's list
//! of interfaces: the frames it receives are kept here, a [`LentCard`],
//! until the process takes them.
//!
//! The messages are `op, slot, len, off` ([`net_wire`](super::net_wire)), over a
//! window cut into slots of [`SLOT`] bytes, receive slots first. Two things
//! differ, and both because the other end is the kernel and not a process:
//!
//! - The window is the borrower's own memory. The kernel copies a frame
//!   into a receive slot, or out of a transmit slot, during the borrower's
//!   call, where that memory is at hand. The window is checked once a
//!   call, not once a frame, and a frame to send goes from its slot to the
//!   card with no copy of its own when nothing waits before it.
//! - There is no FIFO and nobody to wake for a frame to send. One call is a
//!   turn: it gives the kernel its messages -- `OP_RX`, a receive slot the
//!   borrower has read; `OP_TX`, a frame to send, which goes to the card
//!   there and then -- and takes the kernel's: `OP_TX`, the card has that
//!   frame and the slot is free; `OP_RX`, a frame is in that receive slot
//!   (or ends there, after the `OP_RX_PART`s of the slots it began in, for
//!   one longer than a slot, which only a TUN card brings).
//!
//! A frame the card has no room for waits here and goes out when the card
//! says it is through with something (an interrupt), or at the next look at
//! it ([`LOOK`]); its slot comes back only then, so the borrower cannot
//! have more waiting than it has transmit slots.
//!
//! The loan ends with the handle: a borrower that closes it, or dies, gives
//! the card back to the kernel's list as it was.
//!
//! What this trusts: as with a served card, the borrower is the system's
//! own stack. It sees and makes every frame of the card; it cannot make the
//! kernel read or write outside its own memory, and a frame that names a
//! place outside its slot is not sent (its slot still comes back, as for a
//! frame the card refuses).

use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::future::Future;
use core::pin::Pin;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use core::task::{Context, Poll};
use core::time::Duration;
use kernel_hal::drivers::net::lent::FrameTaker;
use kernel_hal::drivers::net::lent::{frame_len_ok, MAX_FRAME};
use kernel_hal::drivers::prelude::{Device, DeviceError};
use kernel_hal::drivers::scheme::NetScheme;
use kernel_hal::user::{UserInPtr, UserOutPtr};
use zircon_object::impl_kobject;
use zircon_object::object::*;
use zircon_object::task::Process;
use zircon_object::{ZxError, ZxResult};

use super::net_wire::{
    decode, encode, MAX_LONG_FRAME, MAX_TX_SLOTS, NET_MSG, OP_RX, OP_RX_GRO, OP_RX_PART, OP_TX,
    SLOT,
};

/// [`ECLIPSE_NET_LENT_TURN`](super::ECLIPSE_NET_LENT_TURN) flag: sleep
/// until there is a message to answer with.
pub(super) const LENT_WAIT: usize = super::ECLIPSE_LENT_WAIT;
/// [`ECLIPSE_NET_LENT_TURN`](super::ECLIPSE_NET_LENT_TURN) flag: answer
/// with the frames that arrived too, not only with transmit slots.
pub(super) const LENT_FRAMES: usize = super::ECLIPSE_LENT_FRAMES;
/// [`ECLIPSE_NET_LENT_TURN`](super::ECLIPSE_NET_LENT_TURN): the bits of
/// the flags from this one up are the longest a sleep ([`LENT_WAIT`])
/// lasts, in microseconds, and 0 is no limit. A sleep that ends there
/// answers with no message.
pub(super) const LENT_LIMIT_SHIFT: usize = 8;

/// The messages a turn's answer has room for before it grows: more than
/// a turn brings unless the card is in the middle of a burst.
const BURST_ROOM: usize = 32;

/// Where [`LentCard::given`] finds the frames to send: the borrower's window
/// ([`UserWindow`]), or a kernel buffer standing for it in the tests.
pub(super) trait Window {
    /// Copy `out.len()` bytes from `start` into the window into `out`:
    /// `false` when they are not all there.
    fn copy(&self, start: usize, out: &mut [u8]) -> bool;
}

impl Window for [u8] {
    fn copy(&self, start: usize, out: &mut [u8]) -> bool {
        match start
            .checked_add(out.len())
            .and_then(|end| self.get(start..end))
        {
            Some(from) => {
                out.copy_from_slice(from);
                true
            }
            None => false,
        }
    }
}

impl Window for Vec<u8> {
    fn copy(&self, start: usize, out: &mut [u8]) -> bool {
        self.as_slice().copy(start, out)
    }
}

/// The borrower's window, `len` bytes at `base` in its memory, checked
/// (mapped, and allowing the access) once a call as before.
///
/// It used to be taken as a `'static` slice of that memory, read and written
/// in place for the rest of the call: a sibling thread that unmapped it in
/// between made the next frame copy a kernel page fault. The check is kept,
/// so a window that is not there still sends nothing, and each frame is then
/// copied with `kernel_hal::uaccess`, whose fault is a frame not had (a
/// `false` here) rather than a fault the kernel cannot take.
pub(super) struct UserWindow {
    base: usize,
    len: usize,
}

impl UserWindow {
    /// The window, when all `len` bytes of it may be read (`write` false)
    /// or written (`write` true) now.
    fn checked(base: usize, len: usize, write: bool) -> Option<Self> {
        let ok = if write {
            kernel_hal::user::user_range_ok_to_write(base, len)
        } else {
            kernel_hal::user::user_range_ok(base, len)
        };
        (ok && base != 0).then_some(Self { base, len })
    }

    /// Copy `from` into the window at `start`: `false` when it does not
    /// fit or the page went away.
    fn put(&self, start: usize, from: &[u8]) -> bool {
        match start.checked_add(from.len()) {
            Some(end) if end <= self.len => {
                kernel_hal::uaccess::copy_to_user(self.base + start, from).is_ok()
            }
            _ => false,
        }
    }
}

impl Window for UserWindow {
    fn copy(&self, start: usize, out: &mut [u8]) -> bool {
        match start.checked_add(out.len()) {
            Some(end) if end <= self.len => {
                kernel_hal::uaccess::copy_from_user(out, self.base + start).is_ok()
            }
            _ => false,
        }
    }
}

/// The most receive slots a window is taken with, as the stack's port has
/// it.
const MAX_RX_SLOTS: usize = 1024;
/// The most received frames kept for the borrower; past it the newest is
/// dropped, as a card with a full ring drops.
const RX_BACKLOG: usize = 256;
/// How often a lent card is looked at without an interrupt: what the
/// kernel's periodic poll of its interfaces did for it while it was in the
/// list -- the driver's own watch on its link and on an interrupt that was
/// lost -- and the second chance of a frame that waits for room.
const LOOK: Duration = Duration::from_millis(100);

struct State {
    /// Frames the card received, for the borrower to take.
    incoming: VecDeque<Vec<u8>>,
    /// With each of `incoming`, the GSO size of its segments when it is a
    /// GRO packet (a TUN card's `gso_size`), else 0.
    gros: VecDeque<u16>,
    /// The GSO size of the frame [`LentCard::next`] last handed.
    handed_gro: u16,
    /// The receive slots the borrower is not reading: free for a frame.
    rx_free: Vec<u32>,
    /// Per receive slot, whether the borrower has a frame there.
    rx_held: Vec<bool>,
    /// Frames to send that the card had no room for, with their slots.
    tx_waiting: VecDeque<(u32, Vec<u8>)>,
    /// Transmit slots whose frame the card has taken, to tell the borrower.
    tx_done: VecDeque<u32>,
    /// One bit per transmit slot the kernel has: its frame waits, or the
    /// borrower has not been told yet that it went.
    tx_busy: u32,
    /// Frames lost here: no room in the backlog.
    dropped: u64,
    /// Frames handed to the borrower, and how many of them it was done
    /// with when it last came for more (a borrower's turn carries what it
    /// was given before it asks again).
    handed: u64,
    done_with: u64,
}

/// What a loan needs of the card that is lent.
pub(super) trait Card: Send + Sync {
    /// Put a frame on the wire: `NotReady` when the card has no room now.
    fn send(&self, frame: &[u8]) -> Result<(), DeviceError>;
    /// Look at the card as an interrupt would make its driver look.
    fn look(&self);
    /// The loan is over.
    fn give_back(&self);
    /// The card is gone from the machine (a TUN or TAP interface taken
    /// away): the borrower's turns say so (`PEER_CLOSED`).
    fn gone(&self) -> bool {
        false
    }
    /// The longest frame it sends: a TUN or TAP card whose MTU is more
    /// than Ethernet's takes what its program is to read that long.
    fn longest(&self) -> usize {
        MAX_FRAME
    }
}

/// How many of the kernel's cards are lent now: no more than the boot
/// lends (`user_stack::boot::may_borrow`).
static LOANS: AtomicUsize = AtomicUsize::new(0);

/// A card the kernel drives.
struct KernelCard(Arc<dyn NetScheme>);

impl Card for KernelCard {
    fn send(&self, frame: &[u8]) -> Result<(), DeviceError> {
        self.0.send(frame).map(|_| ())
    }

    fn longest(&self) -> usize {
        if self.0.is_virtual() {
            MAX_FRAME.max(self.0.get_mtu().saturating_add(14))
        } else {
            MAX_FRAME
        }
    }

    fn gone(&self) -> bool {
        if !self.0.is_virtual() {
            return false;
        }
        let name = self.0.get_ifname();
        !kernel_hal::drivers::all_net()
            .as_vec()
            .iter()
            .any(|card| card.is_virtual() && card.get_ifname() == name)
    }

    fn look(&self) {
        // The driver hands over what it finds and says it is through
        // (`Taker::done`), as it does on an interrupt.
        let _ = self.0.poll();
    }

    fn give_back(&self) {
        // The driver feeds the kernel's stack again and the card is back
        // among the kernel's interfaces.
        let _ = self.0.lend(None);
        // A card that interrupted for the borrower is masked until looked
        // at: this look is the kernel's, and unmasks it.
        let _ = self.0.poll();
        // A made card never left the list, and counted for no loan.
        if self.0.is_virtual() {
            return;
        }
        let name = self.0.get_ifname();
        if kernel_hal::drivers::hotplug::add(Device::Net(self.0.clone())) {
            info!("lent card: {name} is the kernel's again");
        }
        kernel_hal::net::wake_net_rx_waiters_now();
        LOANS.fetch_sub(1, Ordering::AcqRel);
    }
}

/// What a turn answers with.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Answer {
    /// The card has the frame of this transmit slot.
    Sent(u32),
    /// A frame for this receive slot.
    Frame(u32, Vec<u8>),
    /// A frame longer than a slot, for these receive slots in order.
    Parts(Vec<u32>, Vec<u8>),
}

/// How many receive slots a frame of `len` bytes takes: one for any a card
/// brings, and one per [`MAX_FRAME`] bytes for the longer ones a TUN card
/// has from its program; `None` for one no borrower is given.
fn parts_of(len: usize) -> Option<usize> {
    if frame_len_ok(len) {
        Some(1)
    } else {
        (len <= MAX_LONG_FRAME).then(|| len.div_ceil(MAX_FRAME))
    }
}

/// A card of the kernel's that a process has borrowed.
pub(super) struct LentCard {
    base: KObjectBase,
    card: Arc<dyn Card>,
    /// Where the borrower's window is, in its memory.
    window: usize,
    rx_slots: usize,
    tx_slots: usize,
    state: lock::Mutex<State>,
    /// One sender to the card at a time, without a lock held across it.
    sending: AtomicBool,
    /// The card interrupted and nobody has looked at it since: it is
    /// masked until someone does ([`FrameTaker::interrupted`]).
    owed: AtomicBool,
}

impl_kobject!(LentCard);

impl LentCard {
    /// `card`, to be lent over a window at `window` with these slots.
    /// `None` when a window cannot have that many.
    pub(super) fn new(
        card: Arc<dyn Card>,
        window: usize,
        rx_slots: usize,
        tx_slots: usize,
    ) -> Option<Arc<Self>> {
        if !(1..=MAX_RX_SLOTS).contains(&rx_slots) || !(1..=MAX_TX_SLOTS).contains(&tx_slots) {
            return None;
        }
        Some(Arc::new(Self {
            base: KObjectBase::new(),
            card,
            window,
            rx_slots,
            tx_slots,
            state: lock::Mutex::new(State {
                incoming: VecDeque::new(),
                gros: VecDeque::new(),
                handed_gro: 0,
                // The lowest slot first.
                rx_free: (0..rx_slots as u32).rev().collect(),
                rx_held: alloc::vec![false; rx_slots],
                tx_waiting: VecDeque::new(),
                tx_done: VecDeque::new(),
                tx_busy: 0,
                dropped: 0,
                handed: 0,
                done_with: 0,
            }),
            sending: AtomicBool::new(false),
            owed: AtomicBool::new(false),
        }))
    }

    /// How many messages a turn can carry each way: every slot once.
    pub(super) fn slots(&self) -> usize {
        self.rx_slots + self.tx_slots
    }

    /// A frame from the card.
    fn arrived(&self, frame: Vec<u8>) {
        self.arrived_gro(frame, 0);
    }

    /// A frame from the card that joins segments of `gro` bytes each (0:
    /// an ordinary frame).
    fn arrived_gro(&self, frame: Vec<u8>, gro: u16) {
        let mut state = self.state.lock();
        let fits = parts_of(frame.len()).is_some_and(|n| n <= self.rx_slots);
        if fits && state.incoming.len() < RX_BACKLOG {
            state.incoming.push_back(frame);
            state.gros.push_back(gro);
        } else {
            state.dropped += 1;
        }
    }

    /// A message from the borrower. The frame of an `OP_TX` is in
    /// `window`, the borrower's, when it could be had: `len` bytes from
    /// `off` into the transmit slot, which is past the receive slots. It
    /// goes to the card now when nothing waits before it
    /// ([`send_now`](Self::send_now)), and waits, copied, when it cannot. A
    /// message that means nothing is dropped.
    pub(super) fn given<W: Window + ?Sized>(
        &self,
        (op, slot, len, off): (u32, u32, u32, u32),
        window: Option<&W>,
    ) {
        let at = slot as usize;
        match op {
            OP_RX => {
                let mut state = self.state.lock();
                if at < self.rx_slots && state.rx_held[at] {
                    state.rx_held[at] = false;
                    state.rx_free.push(slot);
                } else {
                    warn!("lent card: receive slot {slot} given back and not held");
                }
            }
            OP_TX => {
                let (len, off) = (len as usize, off as usize);
                if at >= self.tx_slots {
                    warn!("lent card: a frame to send in no slot ({slot})");
                    return;
                }
                {
                    let mut state = self.state.lock();
                    if state.tx_busy & (1 << at) != 0 {
                        warn!("lent card: transmit slot {slot} given twice");
                        return;
                    }
                    state.tx_busy |= 1 << at;
                    let long = len > MAX_FRAME && len <= self.card.longest();
                    if !(frame_len_ok(len) || long) || off > SLOT || len > SLOT - off {
                        // Nothing is sent, and the slot goes back, as for a
                        // frame the card refuses: the borrower reuses a slot
                        // only once `OP_TX` comes back for it, so keeping it
                        // cost one of its slots for good per such frame.
                        warn!("lent card: a frame to send outside its slot ({slot}, {len}+{off})");
                        state.tx_done.push_back(slot);
                        return;
                    }
                }
                let start = (self.rx_slots + at) * SLOT + off;
                // Copied out of the window first: the window is the
                // borrower's memory, which a sibling thread can unmap while
                // the card reads the frame. One slot at most (checked above).
                let mut here = [0u8; SLOT];
                let frame = &mut here[..len];
                if !window.is_some_and(|window| window.copy(start, frame)) {
                    // Nothing could be read there, so nothing is sent: the
                    // slot goes back all the same.
                    self.state.lock().tx_done.push_back(slot);
                    return;
                }
                let frame = &*frame;
                if !self.send_now(slot, frame) {
                    self.state
                        .lock()
                        .tx_waiting
                        .push_back((slot, frame.to_vec()));
                }
            }
            _ => warn!("lent card: a message that means nothing ({op}, {slot})"),
        }
    }

    /// Give the card `frame`, of `slot`, straight from where it is: whether
    /// it is done with, sent or refused for good. Not when another is
    /// sending or a frame waits, which would go after it, nor when the card
    /// has no room: then it is the caller's to keep.
    fn send_now(&self, slot: u32, frame: &[u8]) -> bool {
        if self.sending.swap(true, Ordering::AcqRel) {
            return false;
        }
        let done = self.state.lock().tx_waiting.is_empty()
            && match self.card.send(frame) {
                Ok(_) => true,
                Err(DeviceError::NotReady) => false,
                // As in `flush`: a frame the card will never take is lost.
                Err(e) => {
                    warn!("lent card: a frame the card refused ({e:?})");
                    true
                }
            };
        if done {
            self.state.lock().tx_done.push_back(slot);
        }
        self.sending.store(false, Ordering::Release);
        done
    }

    /// Send what waits, in order, as far as the card takes it.
    pub(super) fn flush(&self) {
        loop {
            if self.sending.swap(true, Ordering::AcqRel) {
                // Whoever is sending looks again when it is through.
                return;
            }
            let mut full = false;
            loop {
                let Some((slot, frame)) = self.state.lock().tx_waiting.pop_front() else {
                    break;
                };
                match self.card.send(&frame) {
                    Ok(_) => self.state.lock().tx_done.push_back(slot),
                    Err(DeviceError::NotReady) => {
                        self.state.lock().tx_waiting.push_front((slot, frame));
                        full = true;
                        break;
                    }
                    // A frame the card will never take is lost, as a wire
                    // loses one.
                    Err(e) => {
                        warn!("lent card: a frame the card refused ({e:?})");
                        self.state.lock().tx_done.push_back(slot);
                    }
                }
            }
            self.sending.store(false, Ordering::Release);
            // What another put there meanwhile, having found this one
            // sending, is this one's to send.
            if full || self.state.lock().tx_waiting.is_empty() {
                return;
            }
        }
    }

    /// The next thing to tell the borrower: a transmit slot that is free
    /// again, or with `frames` a frame for a receive slot.
    pub(super) fn next(&self, frames: bool, room: usize) -> Option<Answer> {
        let mut state = self.state.lock();
        if let Some(slot) = state.tx_done.pop_front() {
            state.tx_busy &= !(1 << slot);
            return Some(Answer::Sent(slot));
        }
        let parts = state
            .incoming
            .front()
            .and_then(|f| parts_of(f.len()))
            .unwrap_or(1);
        // A GRO packet says so first ([`OP_RX_GRO`]), in the same turn.
        let gro = state.gros.front().copied().unwrap_or(0);
        let says = parts + (gro != 0) as usize;
        if frames && says > room && !state.incoming.is_empty() {
            return None;
        }
        state.handed_gro = 0;
        if frames && parts > 1 {
            // All its slots at once, and all its messages in this turn; or it
            // waits for a turn with them.
            if state.rx_free.len() < parts {
                return None;
            }
            let at = state.rx_free.len() - parts;
            let slots: Vec<u32> = state.rx_free.drain(at..).rev().collect();
            for &slot in &slots {
                state.rx_held[slot as usize] = true;
            }
            let frame = state.incoming.pop_front().expect("not empty");
            state.handed_gro = state.gros.pop_front().unwrap_or(0);
            state.handed += 1;
            return Some(Answer::Parts(slots, frame));
        }
        if frames && !state.incoming.is_empty() {
            if let Some(slot) = state.rx_free.pop() {
                state.rx_held[slot as usize] = true;
                let frame = state.incoming.pop_front().expect("not empty");
                state.handed_gro = state.gros.pop_front().unwrap_or(0);
                state.handed += 1;
                return Some(Answer::Frame(slot, frame));
            }
        }
        None
    }

    /// The GSO size of the frame [`next`](Self::next) last handed, 0 for
    /// an ordinary frame.
    pub(super) fn handed_gro(&self) -> u16 {
        self.state.lock().handed_gro
    }

    /// The borrower could not be given the frame of `slot`: the slot is
    /// free again and the frame is lost.
    fn unheld(&self, slot: u32) {
        let mut state = self.state.lock();
        state.rx_held[slot as usize] = false;
        state.rx_free.push(slot);
        state.dropped += 1;
    }

    /// Say, to whoever sleeps on this card, whether [`next`](Self::next)
    /// has something for a turn that takes frames.
    pub(super) fn tell(&self) {
        // With the lock held: two tellers must not cross, the one that saw
        // nothing speaking after the one that saw a frame.
        let state = self.state.lock();
        // A look owed is something too: the interrupt that owes it may have
        // come between that turn's look and this.
        let ready = !state.tx_done.is_empty()
            || state
                .incoming
                .front()
                .is_some_and(|f| state.rx_free.len() >= parts_of(f.len()).unwrap_or(1))
            || self.owed.load(Ordering::Acquire);
        if ready {
            self.base.signal_set(Signal::READABLE);
        } else {
            self.base.signal_clear(Signal::READABLE);
        }
    }

    /// The card interrupted: wake whoever sleeps on it, to look. From the
    /// interrupt, so it only says so.
    fn interrupted(&self) {
        self.owed.store(true, Ordering::Release);
        self.base.signal_set(Signal::READABLE);
    }

    /// Look at the card if it interrupted since it was last looked at: the
    /// borrower's turn does what the driver's bottom half would have done,
    /// in the borrower's time, so frames do not wait for the kernel to be
    /// idle.
    fn look_if_owed(&self) {
        if self.owed.swap(false, Ordering::AcqRel) {
            self.card.look();
        }
    }

    /// Frames lost for want of room, so far.
    #[cfg(test)]
    fn dropped(&self) -> u64 {
        self.state.lock().dropped
    }
}

impl Drop for LentCard {
    fn drop(&mut self) {
        self.card.give_back();
    }
}

/// The driver's side of a loan. It does not keep the card lent: when the
/// borrower's handle goes, so does the [`LentCard`], and what the driver
/// still gives meanwhile is dropped.
struct Taker(Arc<lock::Mutex<Weak<LentCard>>>);

impl Taker {
    fn lent(&self) -> Option<Arc<LentCard>> {
        self.0.lock().upgrade()
    }
}

impl FrameTaker for Taker {
    fn take(&self, frame: Vec<u8>) {
        if let Some(lent) = self.lent() {
            lent.arrived(frame);
        }
    }

    fn take_gro(&self, frame: Vec<u8>, gso: u16) {
        if let Some(lent) = self.lent() {
            lent.arrived_gro(frame, gso);
        }
    }

    fn done(&self) {
        if let Some(lent) = self.lent() {
            lent.flush();
            lent.tell();
        }
    }

    fn interrupted(&self) {
        if let Some(lent) = self.lent() {
            lent.interrupted();
        }
    }

    fn idle(&self) -> bool {
        self.lent().is_none_or(|lent| {
            let state = lent.state.lock();
            state.incoming.is_empty() && state.done_with == state.handed
        })
    }
}

/// The `index`th card the kernel drives in the network namespace `ns`
/// (`NetScheme::netns`), the loopback not counted.
fn kernel_card(index: usize, ns: u64) -> Option<Arc<dyn NetScheme>> {
    kernel_hal::drivers::all_net()
        .as_vec()
        .iter()
        .filter(|card| !card.is_loopback() && card.netns() == ns)
        .nth(index)
        .cloned()
}

/// [`ECLIPSE_NET_BORROW`](super::ECLIPSE_NET_BORROW). Answers the name
/// the card had in the kernel's list.
pub(super) fn net_borrow(proc: &Arc<Process>, args: &[usize; 6]) -> ZxResult<String> {
    let (index, window, rx_slots, tx_slots) = (args[0], args[1], args[2], args[3]);
    let mut out = UserOutPtr::<u64>::from(args[4]);
    // The cards of the namespace whose stack it is: the one it was
    // started for, or the caller's.
    let ns = linux_object::net::netns::served_by(proc.id() as usize)
        .unwrap_or_else(linux_object::net::netns::current)
        .card_id();
    let card = kernel_card(index, ns);
    // A card a program made (TUN, TAP) is lent whenever it is up, and
    // counts for none of what the boot lends.
    let made = card.as_ref().is_some_and(|c| c.is_virtual());
    // Only the cards the boot lends (`user_stack::boot::lends_cards`,
    // counted below): a boot that lends none keeps its cards for the
    // kernel's stack whoever asks, whatever card is named (there being
    // one or not).
    if !made && !linux_object::net::user_stack::boot::lends_some() {
        return Err(ZxError::ACCESS_DENIED);
    }
    // Look before taking anything: a bad pointer must not cost the card.
    out.write_array(&[0; 2])
        .map_err(|_| ZxError::INVALID_ARGS)?;
    let card = card.ok_or(ZxError::NOT_FOUND)?;
    if !(1..=MAX_RX_SLOTS).contains(&rx_slots) || !(1..=MAX_TX_SLOTS).contains(&tx_slots) {
        return Err(ZxError::OUT_OF_RANGE);
    }
    // One of the cards the boot lends, and no more of them than it lends:
    // counted before it is taken, so that two borrowers cannot both have
    // the last.
    if made && !card.is_up() {
        return Err(ZxError::ACCESS_DENIED);
    }
    let loans = if made {
        0
    } else {
        LOANS.fetch_add(1, Ordering::AcqRel)
    };
    let unasked = card.lends_unasked();
    if !made && !linux_object::net::user_stack::boot::may_borrow(loans, unasked) {
        LOANS.fetch_sub(1, Ordering::AcqRel);
        return Err(ZxError::ACCESS_DENIED);
    }
    // Lent first, to a taker with nobody behind it yet: a card that cannot
    // be lent, or is lent, is left as it is.
    let behind: Arc<lock::Mutex<Weak<LentCard>>> = Arc::new(lock::Mutex::new(Weak::new()));
    card.lend(Some(Arc::new(Taker(behind.clone()))))
        .map_err(|e| {
            if !made {
                LOANS.fetch_sub(1, Ordering::AcqRel);
            }
            match e {
                DeviceError::AlreadyExists => ZxError::ALREADY_BOUND,
                _ => ZxError::NOT_SUPPORTED,
            }
        })?;
    // From here on dropping `lent` undoes all of it.
    let lent = LentCard::new(
        Arc::new(KernelCard(card.clone())),
        window,
        rx_slots,
        tx_slots,
    )
    .expect("checked above");
    *behind.lock() = Arc::downgrade(&lent);
    let name = card.get_ifname();
    let mac = card.get_mac().0;
    // What the stack's card is shown as, when it says this one.
    linux_object::net::user_stack::cards::note_lent(mac, &name);
    // Out of the kernel's list: the machine's interfaces are the stack's
    // to show now.
    // A made card stays: its name, index and flags are the kernel's.
    if !made && !kernel_hal::drivers::hotplug::remove(&Device::Net(card.clone())) {
        warn!("lent card: {name} was not among the kernel's interfaces");
    }
    let handle = proc.add_handle(Handle::new(
        lent.clone(),
        Rights::BASIC | Rights::READ | Rights::WRITE,
    ))?;
    // The top bit past the six bytes: a card a program made, which asks
    // no server for an address.
    let mac = mac
        .iter()
        .enumerate()
        .fold(0u64, |word, (i, byte)| word | (*byte as u64) << (8 * i))
        | (made as u64) << 63;
    if out.write_array(&[handle as u64, mac]).is_err() {
        let _ = proc.remove_handle(handle);
        return Err(ZxError::INVALID_ARGS);
    }
    info!("lent card: {name} is lent to process {}", proc.id());
    // What it has taken in until now is the kernel's stack's, not the
    // borrower's: the first look starts from what arrives after.
    let weak = Arc::downgrade(&lent);
    drop(lent);
    kernel_hal::thread::spawn(async move {
        loop {
            kernel_hal::thread::sleep_until(kernel_hal::timer::timer_now() + LOOK).await;
            let Some(lent) = weak.upgrade() else {
                return;
            };
            lent.card.look();
        }
    });
    Ok(name)
}

/// A turn whose messages are given: what is left is the answer, and the
/// wait for one.
pub(super) struct Turn {
    card: Arc<LentCard>,
    /// The caller's buffer, and how many messages of it may be filled.
    msgs: usize,
    room: usize,
    flags: usize,
    /// Where the count of the answer goes.
    actual: usize,
}

/// [`ECLIPSE_NET_LENT_TURN`](super::ECLIPSE_NET_LENT_TURN) up to the wait:
/// the borrower's messages taken, and its frames given to the card.
pub(super) fn give_then(proc: &Arc<Process>, args: &[usize; 6]) -> ZxResult<Turn> {
    let card =
        proc.get_object_with_rights::<LentCard>(args[0] as u32, Rights::READ | Rights::WRITE)?;
    let (msgs, give, room, flags, actual) = (args[1], args[2], args[3], args[4], args[5]);
    if give > card.slots() || room > card.slots() {
        return Err(ZxError::OUT_OF_RANGE);
    }
    UserOutPtr::<usize>::from(actual)
        .write(0)
        .map_err(|_| ZxError::INVALID_ARGS)?;
    if give != 0 {
        // Copied before they are believed, as ever; the few of an ordinary
        // turn onto the stack, where a `Vec` was an allocation a turn.
        let mut here = [0u8; OUT_HERE * NET_MSG];
        let more;
        let bytes: &[u8] = if give <= OUT_HERE {
            let said = &mut here[..give * NET_MSG];
            UserInPtr::<u8>::from(msgs)
                .read_into(said)
                .map_err(|_| ZxError::INVALID_ARGS)?;
            said
        } else {
            more = UserInPtr::<u8>::from(msgs)
                .read_array(give * NET_MSG)
                .map_err(|_| ZxError::INVALID_ARGS)?;
            &more
        };
        // The whole window, looked at once for the call. A window that is
        // not all there sends nothing, and every slot comes back.
        let window = UserWindow::checked(card.window, card.slots() * SLOT, false);
        for m in bytes.as_chunks::<NET_MSG>().0 {
            card.given(decode(m), window.as_ref());
        }
        card.flush();
        card.tell();
    }
    Ok(Turn {
        card,
        msgs,
        room,
        flags,
        actual,
    })
}

/// Over when either of two is: a wait and its limit.
struct Either<A, B> {
    one: Pin<A>,
    other: Pin<B>,
}

impl<A, B> Future for Either<A, B>
where
    A: core::ops::DerefMut<Target: Future> + Unpin,
    B: core::ops::DerefMut<Target: Future> + Unpin,
{
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let this = &mut *self;
        if this.one.as_mut().poll(cx).is_ready() || this.other.as_mut().poll(cx).is_ready() {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
}

/// How many messages a turn's answer holds in place.
const OUT_HERE: usize = 8;

/// What a turn answers, a message after another. The few messages of an
/// ordinary turn (a frame, a slot that is free again) are kept in place:
/// in a `Vec` they were an allocation and a free for every turn that had
/// anything to say. A burst goes to the heap, with room for all of it at
/// once.
struct Out {
    here: [u8; OUT_HERE * NET_MSG],
    len: usize,
    more: Vec<u8>,
    /// How many messages a burst is given room for.
    burst: usize,
}

impl Out {
    fn new(burst: usize) -> Self {
        Out {
            here: [0; OUT_HERE * NET_MSG],
            len: 0,
            more: Vec::new(),
            burst,
        }
    }

    fn push(&mut self, message: [u8; NET_MSG]) {
        if self.more.is_empty() && self.len + NET_MSG <= self.here.len() {
            self.here[self.len..self.len + NET_MSG].copy_from_slice(&message);
        } else {
            if self.more.is_empty() {
                self.more
                    .reserve_exact(self.burst.max(OUT_HERE + 1) * NET_MSG);
                self.more.extend_from_slice(&self.here[..self.len]);
            }
            self.more.extend_from_slice(&message);
        }
        self.len += NET_MSG;
    }

    /// The bytes of the messages so far.
    fn len(&self) -> usize {
        self.len
    }

    fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn said(&self) -> &[u8] {
        if self.more.is_empty() {
            &self.here[..self.len]
        } else {
            &self.more
        }
    }
}

impl Turn {
    /// The answer: what there is to say now, or with [`LENT_WAIT`] what
    /// there is once there is something.
    pub(super) async fn wait_then_answer(self) -> ZxResult {
        let frames = self.flags & LENT_FRAMES != 0;
        {
            let mut state = self.card.state.lock();
            state.done_with = state.handed;
        }
        // The borrower keeps what it has to send a moment, for a program's
        // answer to go with it: it sleeps no longer than that.
        let until = match (self.flags >> LENT_LIMIT_SHIFT) as u64 {
            0 => None,
            limit => Some(kernel_hal::timer::timer_now() + Duration::from_micros(limit)),
        };
        let mut out = Out::new(self.room.min(BURST_ROOM));
        loop {
            if self.card.card.gone() {
                return Err(ZxError::PEER_CLOSED);
            }
            // Only a turn that takes frames looks: one that does not would
            // leave them for the one that does, which then waits for this
            // one's thread to be done with the CPU.
            if frames {
                self.card.look_if_owed();
            }
            // The receive slots, looked at once for what this pass puts in
            // them, and only when it may put a frame there.
            let mut slots = None;
            if frames {
                slots = UserWindow::checked(self.card.window, self.card.rx_slots * SLOT, true);
            }
            while out.len() < self.room * NET_MSG {
                let room = self.room - out.len() / NET_MSG;
                match self.card.next(frames, room) {
                    Some(Answer::Sent(slot)) => out.push(encode(OP_TX, slot, 0, 0)),
                    Some(Answer::Frame(slot, frame)) => {
                        let gro = self.card.handed_gro();
                        if gro != 0 {
                            out.push(encode(OP_RX_GRO, 0, gro.into(), 0));
                        }
                        let at = slot as usize * SLOT;
                        let put = slots.as_ref().is_some_and(|slots| slots.put(at, &frame));
                        if !put {
                            self.card.unheld(slot);
                            self.card.tell();
                            return Err(ZxError::INVALID_ARGS);
                        }
                        out.push(encode(OP_RX, slot, frame.len() as u32, 0));
                    }
                    Some(Answer::Parts(parts, frame)) => {
                        let gro = self.card.handed_gro();
                        if gro != 0 {
                            out.push(encode(OP_RX_GRO, 0, gro.into(), 0));
                        }
                        let mut put = true;
                        let last = parts.len() - 1;
                        for (i, (&slot, piece)) in
                            parts.iter().zip(frame.chunks(MAX_FRAME)).enumerate()
                        {
                            let at = slot as usize * SLOT;
                            put &= slots.as_ref().is_some_and(|slots| slots.put(at, piece));
                            let op = if i == last { OP_RX } else { OP_RX_PART };
                            out.push(encode(op, slot, piece.len() as u32, 0));
                        }
                        if !put {
                            for &slot in &parts {
                                self.card.unheld(slot);
                            }
                            self.card.tell();
                            return Err(ZxError::INVALID_ARGS);
                        }
                    }
                    None => break,
                }
            }
            self.card.tell();
            if !out.is_empty() || self.flags & LENT_WAIT == 0 || self.room == 0 {
                break;
            }
            let object: Arc<dyn KernelObject> = self.card.clone();
            match until {
                None => {
                    object.wait_signal(Signal::READABLE).await;
                }
                Some(until) if kernel_hal::timer::timer_now() >= until => break,
                Some(until) => {
                    Either {
                        one: core::pin::pin!(object.wait_signal(Signal::READABLE)),
                        other: core::pin::pin!(kernel_hal::thread::sleep_until(until)),
                    }
                    .await
                }
            }
        }
        if !out.is_empty() {
            UserOutPtr::<u8>::from(self.msgs)
                .write_array(out.said())
                .map_err(|_| ZxError::INVALID_ARGS)?;
        }
        UserOutPtr::<usize>::from(self.actual)
            .write(out.len() / NET_MSG)
            .map_err(|_| ZxError::INVALID_ARGS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A turn's answer is the same bytes whether it stayed in place or
    /// went to the heap.
    #[test]
    fn an_answer_is_the_same_in_place_and_on_the_heap() {
        for count in [0usize, 1, OUT_HERE, OUT_HERE + 1, 40] {
            let mut out = Out::new(BURST_ROOM);
            let mut want = Vec::new();
            for slot in 0..count as u32 {
                let message = encode(OP_RX, slot, 60 + slot, 0);
                out.push(message);
                want.extend_from_slice(&message);
            }
            assert_eq!(out.len(), count * NET_MSG);
            assert_eq!(out.is_empty(), count == 0);
            assert_eq!(out.said(), &want[..], "{count} messages");
            assert_eq!(out.more.is_empty(), count <= OUT_HERE);
        }
    }

    /// A card that keeps what it is sent and can be full.
    #[derive(Default)]
    struct Wire {
        sent: lock::Mutex<Vec<Vec<u8>>>,
        /// How many more frames it takes before it is full.
        room: lock::Mutex<usize>,
        /// How many times it was given back.
        back: lock::Mutex<usize>,
        /// How many times it was looked at.
        looks: lock::Mutex<usize>,
        /// The longest frame it sends, when more than Ethernet's.
        longest: usize,
    }

    impl Wire {
        fn with_room(room: usize) -> Arc<Self> {
            let wire = Arc::new(Wire::default());
            *wire.room.lock() = room;
            wire
        }
    }

    impl Card for Wire {
        fn send(&self, frame: &[u8]) -> Result<(), DeviceError> {
            let mut room = self.room.lock();
            if *room == 0 {
                return Err(DeviceError::NotReady);
            }
            *room -= 1;
            self.sent.lock().push(frame.to_vec());
            Ok(())
        }
        fn look(&self) {
            *self.looks.lock() += 1;
        }
        fn give_back(&self) {
            *self.back.lock() += 1;
        }
        fn longest(&self) -> usize {
            self.longest.max(MAX_FRAME)
        }
    }

    fn lent(wire: &Arc<Wire>, rx: usize, tx: usize) -> Arc<LentCard> {
        LentCard::new(wire.clone(), 0, rx, tx).expect("slots a window can have")
    }

    fn ready(card: &LentCard) -> bool {
        card.tell();
        card.base.signal().contains(Signal::READABLE)
    }

    /// A frame of `len` bytes that says which it is.
    fn frame(mark: u8, len: usize) -> Vec<u8> {
        alloc::vec![mark; len]
    }

    /// A borrower's window for `card`, zero but for these frames to send:
    /// each `(slot, mark, len)` at the place a message `(OP_TX, slot, len,
    /// 16)` names.
    fn window(card: &LentCard, frames: &[(u32, u8, usize)]) -> Vec<u8> {
        let mut window = alloc::vec![0; card.slots() * SLOT];
        for &(slot, mark, len) in frames {
            put(card, &mut window, slot, mark, len);
        }
        window
    }

    fn put(card: &LentCard, window: &mut [u8], slot: u32, mark: u8, len: usize) {
        let at = (card.rx_slots + slot as usize) * SLOT + 16;
        window[at..at + len].copy_from_slice(&frame(mark, len));
    }

    #[test]
    fn an_interrupt_wakes_the_borrower_to_look_once() {
        let wire = Wire::with_room(0);
        let card = lent(&wire, 2, 1);
        assert!(!ready(&card));
        // Nothing owed: no look.
        card.look_if_owed();
        assert_eq!(*wire.looks.lock(), 0);
        card.interrupted();
        assert!(card.base.signal().contains(Signal::READABLE));
        // A turn that finds nothing else to say does not put it to sleep.
        assert!(ready(&card));
        card.look_if_owed();
        card.look_if_owed();
        assert_eq!(*wire.looks.lock(), 1);
        assert!(!ready(&card));
    }

    #[test]
    fn a_window_has_some_slots_on_each_side_and_not_too_many() {
        let wire = Wire::with_room(0);
        assert!(LentCard::new(wire.clone(), 0, 1, 1).is_some());
        assert!(LentCard::new(wire.clone(), 0, MAX_RX_SLOTS, MAX_TX_SLOTS).is_some());
        assert!(LentCard::new(wire.clone(), 0, 0, 1).is_none());
        assert!(LentCard::new(wire.clone(), 0, 1, 0).is_none());
        assert!(LentCard::new(wire.clone(), 0, MAX_RX_SLOTS + 1, 1).is_none());
        assert!(LentCard::new(wire, 0, 1, MAX_TX_SLOTS + 1).is_none());
    }

    #[test]
    fn frames_that_arrive_go_to_free_receive_slots_in_order() {
        let wire = Wire::with_room(0);
        let card = lent(&wire, 2, 1);
        assert!(!ready(&card));
        assert_eq!(card.next(true, usize::MAX), None);
        for mark in 1..=3 {
            card.arrived(frame(mark, 60));
        }
        assert!(ready(&card));
        // A turn that takes no frames is told of none.
        assert_eq!(card.next(false, usize::MAX), None);
        assert_eq!(
            card.next(true, usize::MAX),
            Some(Answer::Frame(0, frame(1, 60)))
        );
        assert_eq!(
            card.next(true, usize::MAX),
            Some(Answer::Frame(1, frame(2, 60)))
        );
        // Both slots are with the borrower: the third frame waits, and
        // nobody is called for it.
        assert_eq!(card.next(true, usize::MAX), None);
        assert!(!ready(&card));
        // A slot given back is where it goes.
        //
        // The window is named even where there is none: `given` is generic
        // over it and three types implement `Window`, so a bare `None` is
        // `E0283: type annotations needed`. It compiles with the default
        // features, where this module is not built at all, and breaks the
        // `Unit Test` job, where feature unification turns
        // `zircon-gateway` on and with it this file.
        card.given((OP_RX, 1, 0, 0), None::<&[u8]>);
        assert!(ready(&card));
        assert_eq!(
            card.next(true, usize::MAX),
            Some(Answer::Frame(1, frame(3, 60)))
        );
        assert!(!ready(&card));
    }

    #[test]
    fn a_frame_longer_than_a_slot_takes_all_its_slots_at_once() {
        let wire = Wire::with_room(0);
        let card = lent(&wire, 3, 1);
        let big = frame(7, 2 * MAX_FRAME + 100);
        card.arrived(big.clone());
        card.arrived(frame(8, 60));
        // Not in a turn with room for fewer messages than its parts.
        assert_eq!(card.next(true, 2), None);
        assert_eq!(
            card.next(true, 3),
            Some(Answer::Parts(alloc::vec![0, 1, 2], big))
        );
        assert_eq!(card.next(true, usize::MAX), None);
        card.given((OP_RX, 1, 0, 0), None::<&[u8]>);
        assert_eq!(
            card.next(true, usize::MAX),
            Some(Answer::Frame(1, frame(8, 60)))
        );
        // One longer than all the slots never comes.
        card.arrived(frame(9, 3 * MAX_FRAME + 1));
        assert!(!ready(&card));
        assert_eq!(card.dropped(), 1);
    }

    #[test]
    fn a_receive_slot_comes_back_once_and_only_if_it_was_held() {
        let wire = Wire::with_room(0);
        let card = lent(&wire, 2, 1);
        // Never held, and no such slot.
        card.given((OP_RX, 0, 0, 0), None::<&[u8]>);
        card.given((OP_RX, 9, 0, 0), None::<&[u8]>);
        card.arrived(frame(1, 60));
        card.arrived(frame(2, 60));
        card.arrived(frame(3, 60));
        assert_eq!(
            card.next(true, usize::MAX),
            Some(Answer::Frame(0, frame(1, 60)))
        );
        assert_eq!(
            card.next(true, usize::MAX),
            Some(Answer::Frame(1, frame(2, 60)))
        );
        // Given back twice: one frame goes there, not two.
        card.given((OP_RX, 0, 0, 0), None::<&[u8]>);
        card.given((OP_RX, 0, 0, 0), None::<&[u8]>);
        assert_eq!(
            card.next(true, usize::MAX),
            Some(Answer::Frame(0, frame(3, 60)))
        );
        card.arrived(frame(4, 60));
        assert_eq!(card.next(true, usize::MAX), None);
    }

    #[test]
    fn a_frame_to_send_goes_to_the_card_at_once_and_its_slot_comes_back() {
        let wire = Wire::with_room(8);
        let card = lent(&wire, 2, 4);
        // The frame is read where the message says: past the receive
        // slots, in its own, after the headroom. It is on the card before
        // anything is flushed.
        let mut window = window(&card, &[(3, 7, 100)]);
        card.given((OP_TX, 3, 100, 16), Some(&window));
        assert_eq!(*wire.sent.lock(), [frame(7, 100)]);
        assert!(ready(&card));
        // A turn that takes no frames is still told of its slots.
        assert_eq!(card.next(false, usize::MAX), Some(Answer::Sent(3)));
        assert_eq!(card.next(false, usize::MAX), None);
        assert!(!ready(&card));
        // And the slot can be used again.
        put(&card, &mut window, 3, 8, 60);
        card.given((OP_TX, 3, 60, 16), Some(&window));
        assert_eq!(*wire.sent.lock(), [frame(7, 100), frame(8, 60)]);
    }

    #[test]
    fn frames_the_card_has_no_room_for_wait_and_go_in_order() {
        let wire = Wire::with_room(1);
        let card = lent(&wire, 1, 4);
        let mut window = window(&card, &[(0, 0, 60), (1, 1, 60), (2, 2, 60)]);
        card.given((OP_TX, 0, 60, 16), Some(&window));
        card.given((OP_TX, 1, 60, 16), Some(&window));
        card.flush();
        // One went; the other waits, and its slot is not free.
        assert_eq!(*wire.sent.lock(), [frame(0, 60)]);
        assert_eq!(card.next(false, usize::MAX), Some(Answer::Sent(0)));
        assert_eq!(card.next(false, usize::MAX), None);
        // What waits was copied: the borrower may write over its slot.
        put(&card, &mut window, 1, 0xee, 60);
        // A slot whose frame waits cannot be given again.
        card.given((OP_TX, 1, 60, 16), Some(&window));
        // The card has room again, and a frame that comes now does not go
        // before the one that waits.
        *wire.room.lock() = 8;
        card.given((OP_TX, 2, 60, 16), Some(&window));
        assert_eq!(*wire.sent.lock(), [frame(0, 60)]);
        // The card is through with something: the rest go, in order.
        card.flush();
        assert_eq!(
            *wire.sent.lock(),
            [frame(0, 60), frame(1, 60), frame(2, 60)]
        );
        assert_eq!(card.next(false, usize::MAX), Some(Answer::Sent(1)));
        assert_eq!(card.next(false, usize::MAX), Some(Answer::Sent(2)));
        assert_eq!(card.next(false, usize::MAX), None);
    }

    #[test]
    fn a_frame_to_send_outside_its_slot_is_dropped() {
        let wire = Wire::with_room(8);
        let card = lent(&wire, 1, 2);
        let window = window(&card, &[(0, 1, 60), (1, 1, 60)]);
        let at = Some(&window[..]);
        // A slot the kernel does not have, and a message that means nothing:
        // there is no slot to give back.
        card.given((OP_TX, 2, 60, 16), at);
        card.given((7, 0, 60, 16), at);
        card.flush();
        assert!(wire.sent.lock().is_empty());
        assert_eq!(card.next(false, usize::MAX), None);
        // A slot the kernel has, with a length or a place that does not fit
        // in it: nothing is sent, and the slot comes back each time, as for
        // a frame the card refuses. The borrower reuses a slot only once
        // `OP_TX` comes back for it, so keeping it cost one of its slots for
        // good per such frame (an 802.1Q-tagged 1518 is one).
        for (len, off) in [(0, 16), (1515, 16), (1514, 600), (60, u32::MAX)] {
            card.given((OP_TX, 0, len, off), at);
            card.flush();
            assert!(wire.sent.lock().is_empty());
            assert_eq!(
                card.next(false, usize::MAX),
                Some(Answer::Sent(0)),
                "slot 0 kept for {len}+{off}"
            );
            assert_eq!(card.next(false, usize::MAX), None);
        }
        // And it is free: a good frame in it goes.
        card.given((OP_TX, 0, 60, 16), at);
        assert_eq!(*wire.sent.lock(), [frame(1, 60)]);
        assert_eq!(card.next(false, usize::MAX), Some(Answer::Sent(0)));
        wire.sent.lock().clear();
        // A frame that cannot be read is not sent, and its slot comes back:
        // no window, or one too short for the slot.
        card.given((OP_TX, 1, 60, 16), None::<&[u8]>);
        card.given((OP_TX, 0, 60, 16), Some(&window[..SLOT + 40]));
        card.flush();
        assert!(wire.sent.lock().is_empty());
        assert_eq!(card.next(false, usize::MAX), Some(Answer::Sent(1)));
        assert_eq!(card.next(false, usize::MAX), Some(Answer::Sent(0)));
    }

    /// A card that sends longer frames than Ethernet's (a TUN card with a
    /// bigger MTU) is given them, up to its longest; one longer still is
    /// dropped and its slot comes back.
    #[test]
    fn a_card_with_a_bigger_mtu_sends_frames_that_long() {
        let wire = Arc::new(Wire {
            room: lock::Mutex::new(8),
            longest: 1534,
            ..Wire::default()
        });
        let card = lent(&wire, 1, 2);
        let window = window(&card, &[(0, 1, 1534), (1, 2, 1535)]);
        card.given((OP_TX, 0, 1534, 16), Some(&window[..]));
        card.given((OP_TX, 1, 1535, 16), Some(&window[..]));
        card.flush();
        assert_eq!(*wire.sent.lock(), [frame(1, 1534)]);
        assert_eq!(card.next(false, usize::MAX), Some(Answer::Sent(0)));
        assert_eq!(card.next(false, usize::MAX), Some(Answer::Sent(1)));
    }

    /// A GRO packet goes with its GSO size, which takes a message of its
    /// own in the same turn: it waits for a turn with room for both.
    #[test]
    fn a_gro_frame_goes_with_its_segment_size() {
        let wire = Wire::with_room(0);
        let card = lent(&wire, 2, 1);
        card.arrived_gro(frame(1, 60), 1000);
        card.arrived(frame(2, 60));
        assert_eq!(card.next(true, 1), None);
        assert_eq!(card.next(true, 2), Some(Answer::Frame(0, frame(1, 60))));
        assert_eq!(card.handed_gro(), 1000);
        assert_eq!(card.next(true, 1), Some(Answer::Frame(1, frame(2, 60))));
        assert_eq!(card.handed_gro(), 0);
    }

    #[test]
    fn a_backlog_that_is_full_drops_the_newest() {
        let wire = Wire::with_room(0);
        let card = lent(&wire, 1, 1);
        for i in 0..RX_BACKLOG + 5 {
            card.arrived(frame(i as u8, 60));
        }
        assert_eq!(card.dropped(), 5);
        // A frame no card delivers is not kept either.
        card.arrived(Vec::new());
        card.arrived(frame(0, 1515));
        assert_eq!(card.dropped(), 7);
        assert_eq!(
            card.next(true, usize::MAX),
            Some(Answer::Frame(0, frame(0, 60)))
        );
    }

    #[test]
    fn the_driver_gives_frames_while_the_loan_lasts_and_the_card_goes_back_after() {
        let wire = Wire::with_room(1);
        let card = lent(&wire, 2, 2);
        let taker = Taker(Arc::new(lock::Mutex::new(Arc::downgrade(&card))));
        // A frame waits for room on the card.
        let window = window(&card, &[(0, 1, 60), (1, 2, 60)]);
        card.given((OP_TX, 0, 60, 16), Some(&window));
        card.given((OP_TX, 1, 60, 16), Some(&window));
        card.flush();
        assert_eq!(wire.sent.lock().len(), 1);
        // The driver's word that it is through sends it, and calls the
        // borrower for the frame that came.
        *wire.room.lock() = 1;
        taker.take(frame(9, 60));
        assert!(!card.base.signal().contains(Signal::READABLE));
        taker.done();
        assert_eq!(wire.sent.lock().len(), 2);
        assert!(card.base.signal().contains(Signal::READABLE));
        assert_eq!(*wire.back.lock(), 0);
        // The loan ends with the last handle: the card is given back, once,
        // and what the driver still gives goes nowhere.
        drop(card);
        assert_eq!(*wire.back.lock(), 1);
        taker.take(frame(9, 60));
        taker.done();
        assert_eq!(*wire.back.lock(), 1);
    }
}
