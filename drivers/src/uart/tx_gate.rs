//! How long a UART's transmitter may keep one byte waiting.
//!
//! Shared by the 16550 (x86_64, riscv64) and the PL011 (aarch64): the console
//! of every architecture leaves through one of them, often under a
//! hypervisor, and they used to answer this question with the same count of
//! polls and no clock.

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

/// Most polls of the line status one byte may cost before it is dropped.
///
/// The old bound, and still the only one where no clock runs yet (early boot,
/// before the timer is calibrated, reads a clock that does not move).
const TX_MAX_POLLS: u32 = 1_000_000;

/// How long one byte may wait for the transmitter, in microseconds: what
/// Linux's 8250 gives a console character (`wait_for_xmitr`, 10 ms).
///
/// A count alone is not a time. On the bring-up box a poll is a port read of
/// a few hundred nanoseconds, so a million of them was well under a second.
/// Under a hypervisor every one of those reads is a VM exit to the user-space
/// emulator, ten microseconds or more: a million is ten seconds and more, for
/// ONE byte, with the port's lock held and interrupts off. A QEMU whose
/// serial back end stops taking bytes (a terminal that does not read, a pipe
/// nobody drains) holds the transmitter full for as long as that lasts, and
/// that is what stopped a guest on 2026-12-10: four CPUs queued behind the
/// 16550 console's lock for longer than the deadlock detector's eight seconds,
/// `drivers/src/uart/buffered.rs:89` and `uart_16550.rs:444` on the banner.
const TX_WAIT_US: u64 = 10_000;

/// Polls between two looks at the clock.
const TX_POLLS_PER_CLOCK: u32 = 64;

/// Transmit waits that ran out (bytes dropped because the port never had
/// room), since boot, every port.
static TX_TIMEOUTS: AtomicU32 = AtomicU32::new(0);

/// Bytes dropped at once, without a wait, because their port had already
/// run one out and had not had room since.
static TX_SKIPPED: AtomicU32 = AtomicU32::new(0);

/// `(timeouts, skipped)` of the transmit side since boot: see [`TxGate`].
pub fn tx_dropped() -> (u32, u32) {
    (
        TX_TIMEOUTS.load(Ordering::Relaxed),
        TX_SKIPPED.load(Ordering::Relaxed),
    )
}

/// The transmit side's memory of a port that stopped taking bytes.
///
/// One byte waits at most [`TX_WAIT_US`]. If it runs out, the port is
/// *stuck*: every later byte gets one look at the line status and is dropped
/// at once if there is no room, instead of waiting again. A line of a hundred
/// bytes to a port that stopped would otherwise cost a hundred waits -- a
/// second with the lock held -- and the next line another. The first byte
/// that finds room again clears it, so a port that comes back loses nothing
/// more.
///
/// Kept beside each port's driver and not in its register map: the 16550's
/// map is `#[repr(C)]` over the device itself, and its crash path
/// (`raw_send`) may not name it.
pub(crate) struct TxGate {
    stuck: AtomicBool,
}

impl TxGate {
    pub(crate) const fn new() -> Self {
        Self {
            stuck: AtomicBool::new(false),
        }
    }

    /// Wait for room in the transmitter, asking `ready`. `true`: there is
    /// room, send. `false`: drop the byte.
    pub(crate) fn wait(&self, mut ready: impl FnMut() -> bool) -> bool {
        if ready() {
            self.stuck.store(false, Ordering::Relaxed);
            return true;
        }
        if self.stuck.load(Ordering::Relaxed) {
            TX_SKIPPED.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        let start = crate::utils::dma_provider::timer_now_as_micros();
        for polls in 1..TX_MAX_POLLS {
            core::hint::spin_loop();
            if ready() {
                return true;
            }
            if polls % TX_POLLS_PER_CLOCK == 0
                && crate::utils::dma_provider::timer_now_as_micros().saturating_sub(start)
                    >= TX_WAIT_US
            {
                break;
            }
        }
        self.stuck.store(true, Ordering::Relaxed);
        TX_TIMEOUTS.fetch_add(1, Ordering::Relaxed);
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nvme::nvme_queue::test_clock;
    use core::cell::Cell;

    /// A transmitter with room goes straight out, on the first look.
    #[test]
    fn a_port_with_room_sends_on_the_first_look() {
        let gate = TxGate::new();
        let looks = Cell::new(0u32);
        assert!(gate.wait(|| {
            looks.set(looks.get() + 1);
            true
        }));
        assert_eq!(looks.get(), 1);
    }

    /// The bound is a time and not only a count: with a clock that moves,
    /// a port that never has room is given up on once `TX_WAIT_US` have
    /// passed, long before a million polls. Under a hypervisor each poll is
    /// a VM exit, and a million of them held four CPUs for over eight
    /// seconds behind the console's lock.
    #[test]
    fn a_full_transmitter_is_given_up_on_after_its_time_not_a_million_polls() {
        test_clock::set(0);
        // Every look at the clock moves it 1 ms.
        test_clock::set_auto_advance(1_000);
        let gate = TxGate::new();
        let looks = Cell::new(0u32);
        let sent = gate.wait(|| {
            looks.set(looks.get() + 1);
            false
        });
        test_clock::set_auto_advance(0);
        assert!(!sent, "a byte was sent to a port that never had room");
        // About TX_WAIT_US / 1 ms clock looks, TX_POLLS_PER_CLOCK polls each.
        let bound = (TX_WAIT_US / 1_000 + 2) as u32 * TX_POLLS_PER_CLOCK;
        assert!(
            looks.get() <= bound,
            "{} polls for one byte: the wait is not bounded by time",
            looks.get()
        );
    }

    /// Once a byte ran out of time, the next ones get one look each and are
    /// dropped at once: a line to a port that stopped must not cost one full
    /// wait per byte with the lock held.
    #[test]
    fn after_one_timeout_the_next_bytes_get_one_look_each() {
        let gate = TxGate::new();
        // No clock here: the poll count is the bound that runs out.
        test_clock::set_auto_advance(0);
        assert!(!gate.wait(|| false));
        let (_, skipped_before) = tx_dropped();
        for _ in 0..100 {
            let looks = Cell::new(0u32);
            assert!(!gate.wait(|| {
                looks.set(looks.get() + 1);
                false
            }));
            assert_eq!(looks.get(), 1, "a stuck port waited again");
        }
        let (_, skipped_after) = tx_dropped();
        assert!(skipped_after - skipped_before >= 100);
    }

    /// And a port that comes back loses nothing more: the first look that
    /// finds room sends, and clears the memory of the stall, so a later
    /// moment without room is waited for again.
    #[test]
    fn a_port_that_has_room_again_is_waited_for_again() {
        let gate = TxGate::new();
        test_clock::set_auto_advance(0);
        assert!(!gate.wait(|| false));
        assert!(gate.wait(|| true), "a port with room again was not sent to");
        // Not stuck any more: room after a few polls is waited for.
        let looks = Cell::new(0u32);
        assert!(gate.wait(|| {
            looks.set(looks.get() + 1);
            looks.get() > 3
        }));
        assert_eq!(looks.get(), 4);
    }
}
