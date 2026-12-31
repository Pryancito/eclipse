//! A card of the kernel's, lent to a network stack that is not the kernel's.
//!
//! The kernel's drivers each carry the kernel's own stack above their
//! registers: an interrupt ends in a poll of smoltcp, which reads the frames
//! off the card. A machine whose network is a stack that runs as a process
//! (`tools/eclipse-netstack`) has no use for that half, and until that stack
//! has drivers of its own for these cards it borrows them: the driver keeps
//! the registers, the rings and the interrupt, and hands every frame it
//! receives, whole, to a [`FrameTaker`] instead of to smoltcp. What the
//! borrower wants sent goes out through [`NetScheme::send`], which was
//! always a frame straight to the card.
//!
//! A driver that can be lent keeps a [`Lent`] and looks at it where it
//! would poll the kernel's stack ([`NetScheme::lend`] sets it). The other
//! half, the borrower and how a process reaches it, is in the loader
//! (`eclipse_net_borrow`); this half knows nothing about processes.
//!
//! [`NetScheme::send`]: crate::scheme::NetScheme::send
//! [`NetScheme::lend`]: crate::scheme::NetScheme::lend

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

use crate::sync::Mutex;
use crate::{DeviceError, DeviceResult};

/// The longest frame a card takes or gives: an Ethernet header and a
/// 1500-byte payload, without the checksum the card adds.
pub const MAX_FRAME: usize = 1514;

/// Whether `len` is the length of a frame that can be sent: not empty, and
/// no longer than [`MAX_FRAME`]. A longer one is refused, never clipped.
pub fn frame_len_ok(len: usize) -> bool {
    (1..=MAX_FRAME).contains(&len)
}

/// The most frames a driver hands over for one interrupt or poll: what it
/// leaves on the card brings it back.
pub const BURST: usize = 256;

/// Who takes the frames of a lent card.
pub trait FrameTaker: Send + Sync {
    /// A frame the card received: an Ethernet frame as the wire had it,
    /// without the checksum.
    fn take(&self, frame: Vec<u8>);
    /// A frame that joins segments of `gso` bytes each into one (a GRO
    /// packet: what a program wrote into a TUN card with a virtio header
    /// that says `gso_size`). A taker that does not tell takes it whole.
    fn take_gro(&self, frame: Vec<u8>, gso: u16) {
        let _ = gso;
        self.take(frame);
    }
    /// The driver is through with what brought it, an interrupt or a poll:
    /// the frames given since the last call are all there are for now, and
    /// a card that had no room for a frame to send may have it again.
    fn done(&self);
    /// The card interrupted while lent. A driver that says so has not
    /// looked: it masked the card and left the frames on it for the
    /// borrower, who looks at the card itself ([`NetScheme::poll`]) when it
    /// next can, in its own time, and so unmasks it. Said from the
    /// interrupt: wake whoever looks, and nothing more.
    ///
    /// [`NetScheme::poll`]: crate::scheme::NetScheme::poll
    fn interrupted(&self) {}
    /// Whether the borrower has done with every frame given: none waits
    /// for it, and it holds none it has not given back. A program that
    /// hands frames to a stack (packetdrill through TUN) waits for this
    /// as it would for a stack in the kernel.
    fn idle(&self) -> bool {
        true
    }
}

/// Where a driver keeps the taker of its card: empty while the card is the
/// kernel's own.
#[derive(Clone)]
pub struct Lent {
    taker: Arc<Mutex<Option<Arc<dyn FrameTaker>>>>,
    /// Whether there is a taker, without the lock: this is looked at on
    /// every interrupt of every card, lent or not.
    on: Arc<AtomicBool>,
}

impl Default for Lent {
    fn default() -> Self {
        Self {
            taker: Arc::new(Mutex::new(None)),
            on: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl Lent {
    /// Lend the card to `taker`, or take it back with `None`. A card has
    /// one borrower at a time: lending one that is lent is refused.
    pub fn set(&self, taker: Option<Arc<dyn FrameTaker>>) -> DeviceResult {
        let mut held = self.taker.lock();
        if taker.is_some() && held.is_some() {
            return Err(DeviceError::AlreadyExists);
        }
        self.on.store(taker.is_some(), Ordering::Release);
        *held = taker;
        Ok(())
    }

    /// Whether the card is lent, without the lock.
    pub fn is_on(&self) -> bool {
        self.on.load(Ordering::Acquire)
    }

    /// Who the card's frames go to, if it is lent.
    pub fn taker(&self) -> Option<Arc<dyn FrameTaker>> {
        if !self.on.load(Ordering::Acquire) {
            return None;
        }
        self.taker.lock().clone()
    }

    /// The card interrupted. `true` when it is lent and its borrower was
    /// told ([`FrameTaker::interrupted`]): the driver has masked the card,
    /// leaves it so, and queues nothing of its own, since the borrower
    /// looks at the card itself ([`hand_over`](Self::hand_over), from the
    /// driver's `poll`) and that is where it is unmasked. `false` when
    /// the card is the kernel's own, or was given back meanwhile: the
    /// driver does what it always did.
    pub fn interrupted(&self) -> bool {
        match self.taker() {
            Some(taker) => {
                taker.interrupted();
                true
            }
            None => false,
        }
    }

    /// The look at a lent card, in the place of the poll of the kernel's
    /// stack: the frames `receive` finds go to the borrower, whole and in
    /// order, at most [`BURST`] of them, and the borrower is told that is
    /// all for now. `false`, and nothing is read, when the card is not
    /// lent. `receive` takes the driver's own lock a frame at a time: the
    /// borrower sends through `NetScheme::send`, which takes it too.
    pub fn hand_over(&self, mut receive: impl FnMut() -> Option<Vec<u8>>) -> bool {
        let Some(taker) = self.taker() else {
            return false;
        };
        for _ in 0..BURST {
            match receive() {
                Some(frame) => taker.take(frame),
                None => break,
            }
        }
        taker.done();
        true
    }
}

/// What a card that is not lent does with what it receives. No stack is
/// above it in the kernel, so a frame is counted, shown to who listens on
/// the card (`AF_PACKET`), and gone: the ring is emptied, at most
/// [`BURST`] frames a call, and the card's interrupt has nothing left to
/// say.
pub fn tap_only(
    stats: &Mutex<crate::scheme::NetStats>,
    mut receive: impl FnMut() -> Option<Vec<u8>>,
) {
    for _ in 0..BURST {
        let Some(frame) = receive() else {
            break;
        };
        {
            let mut stats = stats.lock();
            stats.rx_packets += 1;
            stats.rx_bytes += frame.len() as u64;
        }
        super::net_dispatch_packet(&frame);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use alloc::vec;

    /// A taker that keeps what it is given.
    #[derive(Default)]
    pub(crate) struct Kept {
        pub frames: Mutex<Vec<Vec<u8>>>,
        pub dones: Mutex<usize>,
        pub interrupts: Mutex<usize>,
    }

    impl FrameTaker for Kept {
        fn take(&self, frame: Vec<u8>) {
            self.frames.lock().push(frame);
        }
        fn done(&self) {
            *self.dones.lock() += 1;
        }
        fn interrupted(&self) {
            *self.interrupts.lock() += 1;
        }
    }

    #[test]
    fn a_look_at_a_lent_card_hands_its_frames_to_the_borrower() {
        let lent = Lent::default();
        let mut ring: Vec<Vec<u8>> = vec![vec![3], vec![2], vec![1]];
        // The kernel's own card: nothing is read, nobody is told.
        assert!(!lent.hand_over(|| ring.pop()));
        assert!(!lent.interrupted());
        assert_eq!(ring.len(), 3);

        let kept = Arc::new(Kept::default());
        assert_eq!(lent.set(Some(kept.clone())), Ok(()));
        // An interrupt wakes the borrower and reads nothing.
        assert!(lent.interrupted());
        assert_eq!(*kept.interrupts.lock(), 1);
        assert!(kept.frames.lock().is_empty());
        // The look hands over what is there, in order, and says so once.
        assert!(lent.hand_over(|| ring.pop()));
        assert_eq!(*kept.frames.lock(), vec![vec![1], vec![2], vec![3]]);
        assert_eq!(*kept.dones.lock(), 1);
        // An empty card is still a look that ended.
        assert!(lent.hand_over(|| None));
        assert_eq!(*kept.dones.lock(), 2);

        // No more than a burst at a time: the rest brings the driver back.
        let mut left = BURST + 5;
        assert!(lent.hand_over(|| {
            left = left.checked_sub(1)?;
            Some(vec![0])
        }));
        assert_eq!(left, 5);
        assert_eq!(kept.frames.lock().len(), 3 + BURST);

        // Given back: the kernel's own again.
        assert_eq!(lent.set(None), Ok(()));
        assert!(!lent.interrupted());
        assert!(!lent.hand_over(|| Some(vec![9])));
        assert_eq!(*kept.interrupts.lock(), 1);
    }

    #[test]
    fn a_card_has_one_borrower_at_a_time() {
        let lent = Lent::default();
        assert!(lent.taker().is_none());
        let first: Arc<dyn FrameTaker> = Arc::new(Kept::default());
        assert_eq!(lent.set(Some(first.clone())), Ok(()));
        assert!(Arc::ptr_eq(&lent.taker().unwrap(), &first));
        // Another while it is lent: refused, and the first keeps it.
        let second: Arc<dyn FrameTaker> = Arc::new(Kept::default());
        assert_eq!(
            lent.set(Some(second.clone())),
            Err(DeviceError::AlreadyExists)
        );
        assert!(Arc::ptr_eq(&lent.taker().unwrap(), &first));
        // Taken back, twice over, and lent again.
        assert_eq!(lent.set(None), Ok(()));
        assert_eq!(lent.set(None), Ok(()));
        assert!(lent.taker().is_none());
        assert_eq!(lent.set(Some(second.clone())), Ok(()));
        assert!(Arc::ptr_eq(&lent.taker().unwrap(), &second));
        // A copy of the place is the same place: a driver's interrupt
        // half and its interface each have one.
        let copy = lent.clone();
        assert_eq!(copy.set(None), Ok(()));
        assert!(lent.taker().is_none());
    }
}
