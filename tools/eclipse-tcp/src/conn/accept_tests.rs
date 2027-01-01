//! Which segments a synchronized connection takes, as RFC 9293 (section
//! 3.10.7.4), RFC 7323 (PAWS) and RFC 5961 say and Linux's
//! `tcp_validate_incoming`, `tcp_sequence` and `tcp_data_queue` do: the
//! checks a peer that lies, or a network that duplicates, reorders and
//! delays, goes through first. The expected answers are the RFCs'.

use super::*;

/// The peer sends `bytes` at `seq` (relative to its ISN 0), acknowledging
/// all we sent.
fn data(c: &mut Conn, seq: u32, bytes: &[u8], at: u64) -> Vec<Out> {
    c.input(
        &seg(seq, ACK, ISS + 1, 257, Options::default(), bytes),
        t(at),
    );
    outs(c, t(at))
}

/// The peer sends until nothing more is taken, without us reading: the
/// sequence number where the window is now shut, every byte it was told
/// it could send taken.
fn shut_window(c: &mut Conn) -> u32 {
    let mut at = 100;
    loop {
        let before = c.rcv_nxt;
        data(c, before.0, &[7u8; 1000], at);
        at += 1;
        if c.rcv_nxt == before {
            break;
        }
    }
    assert_eq!(c.rcv_wnd(), 0);
    c.take_events();
    c.rcv_nxt.0
}

/// A shut window takes no bytes, not even at `RCV.NXT`: the segment is
/// answered with an ACK that says the window is still shut, and its
/// bytes are not there to read. A FIN with no bytes is taken
/// (`tcp_data_queue`, "accept bare FIN packets"), a FIN with one is not.
#[test]
fn a_shut_window_takes_no_bytes_but_a_bare_fin() {
    let mut c = established(false);
    let edge = shut_window(&mut c);
    let queued = c.recv_queue();
    for bytes in [&[1u8][..], &[1u8; 500][..]] {
        let o = data(&mut c, edge, bytes, 200);
        assert_eq!(o.len(), 1, "an ACK");
        assert_eq!((o[0].ack, o[0].window), (Seq(edge), 0));
        assert_eq!(c.recv_queue(), queued, "and nothing taken");
        assert!(c.take_events().is_empty());
    }
    // One byte and a FIN: a byte no room holds; the FIN waits for it.
    c.input(
        &seg(edge, FIN | ACK, ISS + 1, 257, Options::default(), &[1]),
        t(210),
    );
    assert_eq!(c.state(), State::Established);
    // The FIN alone.
    c.input(
        &seg(edge, FIN | ACK, ISS + 1, 257, Options::default(), &[]),
        t(220),
    );
    assert_eq!(c.take_events(), [Event::Eof]);
    assert_eq!(c.state(), State::CloseWait);
    assert_eq!(outs(&mut c, t(220))[0].ack, Seq(edge + 1));
}

/// A segment that starts before `RCV.NXT` and ends after it (part sent
/// again, part new) is acceptable: its new bytes are taken, once.
#[test]
fn a_segment_across_the_left_edge_gives_its_new_bytes_once() {
    let mut c = established(false);
    data(&mut c, 1, &[1u8; 100], 100);
    let mut both = [1u8; 150];
    both[100..].fill(2);
    let o = data(&mut c, 1, &both, 110);
    assert_eq!(o.last().unwrap().ack, Seq(151));
    let got = c.recv_all();
    assert_eq!(got.len(), 150);
    assert!(got[..100].iter().all(|&b| b == 1));
    assert!(got[100..].iter().all(|&b| b == 2));
}

/// Bytes wholly before `RCV.NXT`, come again, are answered with an ACK
/// and taken no second time; bytes past the window's right edge are
/// answered the same and dropped.
#[test]
fn bytes_outside_the_window_are_answered_and_dropped() {
    let mut c = established(false);
    data(&mut c, 1, &[1u8; 100], 100);
    assert_eq!(c.recv_all().len(), 100);
    let o = data(&mut c, 1, &[1u8; 100], 110);
    assert_eq!(o.len(), 1);
    assert_eq!(o[0].ack, Seq(101));
    assert_eq!(c.recv_queue(), 0, "not taken again");
    // Far past the right edge.
    let far = 101 + 10 * 1024 * 1024;
    let o = data(&mut c, far, &[3u8; 100], 120);
    assert_eq!(o.len(), 1);
    assert_eq!(o[0].ack, Seq(101));
    assert!(o[0].options.sack.is_empty(), "nothing out of order kept");
    // The hole is still where it was: bytes at 101 are the next.
    data(&mut c, 101, &[4u8; 10], 130);
    assert_eq!(c.recv_all(), [4u8; 10]);
}

/// PAWS (RFC 7323 section 5): a segment whose timestamp is older than
/// the last one taken is a duplicate from long ago: answered with an ACK
/// and its bytes dropped, though its sequence numbers are in the window.
/// A RST is not held to it (`tcp_validate_incoming`: "Reset is accepted
/// even if it did not pass PAWS").
#[test]
fn paws_drops_an_old_timestamp_but_not_a_reset() {
    let mut c = established(true);
    let ts = |v: u32| Options {
        timestamp: Some((v, 0)),
        ..Options::default()
    };
    c.input(&seg(1, ACK, ISS + 1, 257, ts(200), &[1u8; 10]), t(100));
    outs(&mut c, t(100));
    assert_eq!(c.recv_all().len(), 10);
    c.take_events();
    // Older than 200, at RCV.NXT.
    c.input(&seg(11, ACK, ISS + 1, 257, ts(150), &[2u8; 10]), t(110));
    let o = outs(&mut c, t(110));
    assert_eq!(o.len(), 1, "a duplicate ACK");
    assert_eq!(o[0].ack, Seq(11));
    assert_eq!(c.recv_queue(), 0, "its bytes dropped");
    assert_eq!(
        o[0].options.timestamp.unwrap().1,
        200,
        "200 is still echoed"
    );
    // A RST as old, exactly at RCV.NXT, still resets.
    c.input(&seg(11, RST, 0, 0, ts(150), &[]), t(120));
    assert_eq!(c.take_events(), [Event::Reset, Event::Closed]);
}

/// The timestamp echoed is the one of the segment at the left edge
/// (RFC 7323 section 4.3: `TS.Recent` changes only when `SEG.SEQ <=
/// Last.ACK.sent`): one out of order, later, does not replace it.
#[test]
fn an_out_of_order_segment_does_not_set_the_timestamp_echoed() {
    let mut c = established(true);
    let ts = |v: u32| Options {
        timestamp: Some((v, 0)),
        ..Options::default()
    };
    c.input(&seg(1, ACK, ISS + 1, 257, ts(200), &[1u8; 10]), t(100));
    outs(&mut c, t(100));
    // A hole at 11: this one is past it.
    c.input(&seg(21, ACK, ISS + 1, 257, ts(300), &[2u8; 10]), t(110));
    let o = outs(&mut c, t(110));
    assert_eq!(o[0].ack, Seq(11));
    assert_eq!(o[0].options.timestamp.unwrap().1, 200);
    // The hole filled: its timestamp is the one.
    c.input(&seg(11, ACK, ISS + 1, 257, ts(250), &[3u8; 10]), t(120));
    let o = outs(&mut c, t(120));
    assert_eq!(o.last().unwrap().ack, Seq(31));
    assert_eq!(o.last().unwrap().options.timestamp.unwrap().1, 250);
}

/// A segment that acknowledges what was never sent is dropped, its bytes
/// and FIN with it (`tcp_ack`, `TCP_ACK_UNSENT_DATA`).
#[test]
fn an_ack_of_what_was_never_sent_drops_the_segment() {
    let mut c = established(false);
    c.input(
        &seg(
            1,
            FIN | ACK,
            ISS + 1000,
            257,
            Options::default(),
            &[5u8; 10],
        ),
        t(100),
    );
    assert_eq!(c.recv_queue(), 0);
    assert_eq!(c.state(), State::Established);
    assert!(c.take_events().is_empty());
}

/// A SYN on a synchronized connection is answered with a challenge ACK
/// (RFC 5961 section 4.2), and the connection goes on as it was.
#[test]
fn a_syn_on_an_open_connection_gets_a_challenge_ack() {
    let mut c = established(false);
    c.input(&seg(500, SYN, 0, 257, Options::default(), &[]), t(100));
    let o = outs(&mut c, t(100));
    assert_eq!(o.len(), 1);
    assert_eq!(
        (o[0].flags, o[0].seq, o[0].ack),
        (ACK, Seq(ISS + 1), Seq(1))
    );
    assert_eq!(c.state(), State::Established);
    assert!(c.take_events().is_empty());
    data(&mut c, 1, b"still", 110);
    assert_eq!(c.recv_all(), b"still");
}

/// Every byte up to the right edge the connection said is taken, even
/// when the edge is a little past the room left: the window field is
/// said rounded up to the scale, and an edge said is never taken back
/// (`tcp_select_window`), so the room can be short of it by a few
/// hundred bytes. Those were dropped, to be sent again once the reader
/// made room: a peer that sends as far as it is allowed lost the end of
/// every window the reader was slow on.
#[test]
fn the_bytes_up_to_the_edge_said_are_all_taken() {
    let mut c = established(false);
    let mut seq = 1u32;
    let mut at = 100;
    let mut edge: u32 = 1 + 65535;
    while edge > seq {
        let n = (edge - seq).min(1000);
        for o in data(&mut c, seq, &[7u8; 1000][..n as usize], at) {
            edge = edge.max(o.ack.0 + ((o.window as u32) << 8));
        }
        seq += n;
        at += 1;
        assert_eq!(c.rcv_nxt, Seq(seq), "bytes dropped below the edge {edge}");
    }
    assert_eq!(c.recv_queue() as u32, seq - 1);
}
