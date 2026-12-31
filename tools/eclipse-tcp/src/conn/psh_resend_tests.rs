//! PSH on a segment sent again, as Linux's skb has it:
//! `__tcp_transmit_skb` sets PSH on the clone of a GSO packet it sends,
//! not on the skb kept in the retransmit queue. A segment that ended a
//! GSO packet the first time and goes again alone says no PSH; it says
//! PSH again when its own write pushed it.

use super::tests::{established, seg, ISS};
use super::*;
use crate::wire::Options;
use alloc::vec;

const MSS: u32 = 1460;

/// The ACK of the first segment of the flight, with `blocks` above it
/// SACKed (sequence numbers relative to `ISS + 1`).
fn sack_above_first(blocks: (u32, u32)) -> crate::wire::Segment<'static> {
    let opts = Options {
        sack: vec![(Seq(ISS + 1 + blocks.0), Seq(ISS + 1 + blocks.1))],
        ..Options::default()
    };
    seg(1, ACK, ISS + 1 + MSS, 257, opts, &[])
}

#[test]
fn a_segment_that_ended_a_gso_packet_goes_again_alone_without_psh() {
    let mut c = established(false);
    c.send(&[0u8; 20000]);
    let first = c.output_all(Instant::from_millis(100));
    assert_eq!(first.len(), 10);
    // GSO packets of two segments: the second, 1460:2920, says PSH.
    assert_ne!(first[1].flags & PSH, 0);
    // It is lost; three SACKs above it send it again, alone.
    for i in 3..=5 {
        c.input(
            &sack_above_first((2 * MSS, i * MSS)),
            Instant::from_millis(150),
        );
    }
    let again = c.output_all(Instant::from_millis(150));
    let resent = again
        .iter()
        .find(|o| o.seq == Seq(ISS + 1 + MSS))
        .expect("the hole goes again");
    assert_eq!(resent.payload.len(), MSS as usize);
    assert_eq!(resent.flags & PSH, 0, "the skb kept has no PSH");
}

#[test]
fn the_end_of_a_write_says_psh_when_it_goes_again() {
    let mut c = established(false);
    // No loss probe before the timeout.
    c.cfg.tlp = false;
    c.send(&[0u8; 100]);
    let first = c.output_all(Instant::from_millis(100));
    assert_eq!(first[0].flags & PSH, PSH);
    let at = c.poll_at().expect("a timer for the segment");
    c.poll(at);
    let again = c.output_all(at);
    assert_eq!(again.len(), 1);
    assert_eq!(again[0].seq, Seq(ISS + 1));
    assert_eq!(again[0].flags & PSH, PSH, "its own write pushed it");
}
