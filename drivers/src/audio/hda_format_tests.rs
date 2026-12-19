//! The arithmetic this driver does between the client's PCM and the
//! controller's own counters. None of it touches MMIO, and all of it is
//! the kind that fails quietly: a wrong bit in the stream format plays
//! the track at the wrong speed, a byte count that is not a whole number
//! of frames swaps the channels for the rest of the stream, and a
//! position that runs backwards is what the intermittent dropouts were.

use super::{nearest_rate, stream_format, sub_nodes};
use crate::audio::pipeline::host::{
    accept_client_frames, client_buffer_bytes, client_counts, client_to_link_bytes,
    link_to_client_bytes, CLIENT_RATE_MAX, CLIENT_RATE_MIN, LINK_RATE, SRC_SLACK_FRAMES,
};
use crate::audio::pipeline::src::Resampler;

/// `client_counts(..).1` on its own, for the tests below.
fn client_queued_bytes(
    buffer_link: usize,
    queued_link: usize,
    fin: u32,
    fout: u32,
    frame: usize,
) -> usize {
    client_counts(buffer_link, queued_link, Some((fin, fout)), frame).1
}

/// Rates a desktop actually plays, paired against the fixed link.
const CLIENT_RATES: [u32; 9] = [
    8000, 11025, 16000, 22050, 32000, 44100, 48000, 96000, 192_000,
];

/// The invariant the whole fixed-rate sink rests on: whatever the ring
/// has free, the client frames `accept_client_frames` sizes never
/// convert into more link frames than that. If they did, `write` would
/// copy past the ring. Checked against what a warmed-up converter really
/// produces, its phase carried from call to call, for every rate and
/// every small free count, then a walk up to a full ring. It used to be
/// checked against `out_frames_hint`, which is closed-form in the take
/// and fits by algebra whatever the converter does.
#[test]
fn an_accepted_write_always_fits_after_conversion() {
    for &fin in &CLIENT_RATES {
        if fin == LINK_RATE {
            continue;
        }
        let mut r = Resampler::new(fin, LINK_RATE, 2);
        let mut converted = alloc::vec::Vec::new();
        r.process(&alloc::vec![0i16; 2 * 1024], &mut converted);
        let frees = (0..=160usize)
            .chain((161..=4096).step_by(131))
            .chain([16384]);
        for free in frees {
            let take = accept_client_frames(free, fin, LINK_RATE);
            converted.clear();
            r.process(&alloc::vec![1000i16; take * 2], &mut converted);
            let out = converted.len() / 2;
            assert!(
                take == 0 || out <= free,
                "{} Hz: {} free link frames, took {} client frames -> {} link frames",
                fin,
                free,
                take,
                out
            );
        }
    }
}

/// The converter's real output, not just its hint, fits too: run the
/// sized take through it, chunk after chunk, with the ring "draining"
/// between writes, and never see more come out than was free.
#[test]
fn the_real_converted_output_fits_the_free_space() {
    for &fin in &CLIENT_RATES {
        if fin == LINK_RATE {
            continue;
        }
        let mut r = Resampler::new(fin, LINK_RATE, 2);
        let mut out = alloc::vec::Vec::new();
        for free in [5usize, 6, 7, 10, 33, 100, 1024, 4096, 16000] {
            let take = accept_client_frames(free, fin, LINK_RATE);
            let input = alloc::vec![1000i16; take * 2];
            out.clear();
            r.process(&input, &mut out);
            let got = out.len() / 2;
            assert!(
                got <= free,
                "{} Hz: {} free, took {} -> {} out",
                fin,
                free,
                take,
                got
            );
        }
    }
}

#[test]
fn nothing_is_accepted_without_room_for_the_slack() {
    for &fin in &CLIENT_RATES {
        for free in 0..SRC_SLACK_FRAMES {
            assert_eq!(accept_client_frames(free, fin, LINK_RATE), 0);
        }
    }
    assert_eq!(accept_client_frames(1000, 0, LINK_RATE), 0);
    assert_eq!(accept_client_frames(1000, 44100, 0), 0);
}

#[test]
fn a_client_at_the_link_rate_gets_the_free_space_minus_slack_only() {
    // 48k -> 48k is not resampled in practice (no converter), but the
    // arithmetic must still be the identity apart from the slack.
    assert_eq!(
        accept_client_frames(1000, LINK_RATE, LINK_RATE),
        1000 - SRC_SLACK_FRAMES
    );
}

#[test]
fn link_to_client_scales_the_frame_count_and_floors_to_a_frame() {
    // 480 link frames at 48k are 441 client frames at 44.1k.
    assert_eq!(link_to_client_bytes(480 * 4, 44100, 48000, 4), 441 * 4);
    // 48k -> 96k client: twice as many client frames.
    assert_eq!(link_to_client_bytes(100 * 4, 96000, 48000, 4), 200 * 4);
    // A dangling byte in the link count is dropped, never rounded up
    // into a phantom frame.
    assert_eq!(link_to_client_bytes(480 * 4 + 3, 44100, 48000, 4), 441 * 4);
    assert_eq!(link_to_client_bytes(1000, 44100, 48000, 0), 0);
    assert_eq!(link_to_client_bytes(1000, 44100, 0, 4), 0);
}

#[test]
fn client_to_link_is_the_inverse_direction() {
    assert_eq!(client_to_link_bytes(441 * 4, 44100, 48000, 4), 480 * 4);
    assert_eq!(client_to_link_bytes(200 * 4, 96000, 48000, 4), 100 * 4);
    assert_eq!(client_to_link_bytes(1000, 0, 48000, 4), 0);
}

/// Under-reporting is the safe direction for what is queued: a client
/// must never be told more of ITS frames are waiting than it wrote.
/// Converting `n` client frames to link and back never exceeds `n`.
#[test]
fn a_round_trip_through_the_link_never_gains_frames() {
    for &fin in &CLIENT_RATES {
        for n in [1usize, 7, 100, 441, 1023, 4096] {
            let link = client_to_link_bytes(n * 4, fin, LINK_RATE, 4);
            let back = link_to_client_bytes(link, fin, LINK_RATE, 4);
            assert!(back <= n * 4, "{} Hz: {} -> {} -> {}", fin, n, link, back);
            // And it is not wildly lossy either. Each floor can drop
            // under one LINK frame, which is `fin / fout` client frames
            // when the client is the faster side (one link frame at 48k
            // is four client frames at 192k), so that is the bound.
            let slop = (fin as usize).div_ceil(LINK_RATE as usize);
            assert!(
                back + 4 * slop >= n * 4,
                "{} Hz: {} -> {} (allowed loss {} frames)",
                fin,
                n,
                back,
                slop
            );
        }
    }
}

/// The identity PulseAudio's life depends on: at EVERY fill level of the
/// ring, `buffer - queued` (what the ALSA node computes as avail and
/// offers) equals what `write` will accept. A single frame of daylight
/// between them is a write answered with 0 right after avail said there
/// was room, and alsa-sink's `try_recover` aborts the daemon on that.
/// Checked with no pad, which is the only state a full ring can be in.
#[test]
fn avail_equals_what_write_accepts_at_every_fill_level() {
    let frame = 4usize;
    let buffer_link = 16384 * frame;
    for &fin in &CLIENT_RATES {
        let buffer = link_to_client_bytes(buffer_link, fin, LINK_RATE, frame);
        for exposed_frames in 0..=16384usize {
            let exposed = exposed_frames * frame;
            let queued = client_queued_bytes(buffer_link, exposed, fin, LINK_RATE, frame);
            let avail = buffer - queued;
            let free_link = buffer_link - exposed;
            let accept = accept_client_frames(free_link / frame, fin, LINK_RATE) * frame;
            assert_eq!(
                avail, accept,
                "{} Hz, {} link frames queued: avail {} vs accept {}",
                fin, exposed_frames, avail, accept
            );
        }
    }
}

/// And the converted-occupancy formula this replaced really did break
/// it: for a 44.1 kHz client there are fill levels where it leaves avail
/// positive while `write` accepts nothing. This pins the bug so the
/// derivation cannot quietly drift back to it.
#[test]
fn converting_the_occupancy_on_its_own_left_avail_positive_with_nothing_accepted() {
    let frame = 4usize;
    let buffer_link = 16384 * frame;
    let fin = 44100;
    let buffer = link_to_client_bytes(buffer_link, fin, LINK_RATE, frame);
    let mut broken_levels = 0;
    for exposed_frames in 0..=16384usize {
        let exposed = exposed_frames * frame;
        let old_queued = link_to_client_bytes(exposed, fin, LINK_RATE, frame);
        let old_avail = buffer.saturating_sub(old_queued);
        let accept = accept_client_frames((buffer_link - exposed) / frame, fin, LINK_RATE) * frame;
        if old_avail > 0 && accept == 0 {
            broken_levels += 1;
        }
    }
    assert!(
        broken_levels > 0,
        "the old formula should have had a zero-accept level with avail > 0"
    );
}

/// The identity holds through a silence pad, with and without a
/// converter: the two counts come from the one occupancy figure, so
/// `buffer - queued` is exactly what `write` accepts whatever share of
/// the ring is the driver's own silence.
#[test]
fn avail_equals_what_write_accepts_through_a_silence_pad() {
    let frame = 4usize;
    let buffer_link = 12288 * frame;
    for src in [None, Some((44_100, LINK_RATE)), Some((96_000, LINK_RATE))] {
        let buffer = match src {
            Some((fin, fout)) => link_to_client_bytes(buffer_link, fin, fout, frame),
            None => buffer_link,
        };
        for pad_frames in [0usize, 1, 5, 2048, 9000, 12288] {
            for exposed_frames in (0..=12288usize).step_by(7) {
                let occupied = ((pad_frames + exposed_frames) * frame).min(buffer_link);
                let (free, queued) = client_counts(buffer_link, occupied, src, frame);
                // What `write` accepts for that physical room.
                let accept = match src {
                    Some((fin, fout)) => {
                        accept_client_frames((buffer_link - occupied) / frame, fin, fout) * frame
                    }
                    None => buffer_link - occupied,
                };
                assert_eq!(
                    free, accept,
                    "{:?} pad {} exposed {}",
                    src, pad_frames, exposed_frames
                );
                assert_eq!(
                    buffer - queued,
                    accept,
                    "{:?} pad {} exposed {}: avail {} accept {}",
                    src,
                    pad_frames,
                    exposed_frames,
                    buffer - queued,
                    accept
                );
            }
        }
    }
}

/// The formula this replaces: `queued` from the occupancy LESS the pad
/// (so the hardware pointer never stepped back) while `write` was bound
/// by the whole occupancy. With a pad ahead of the playhead and the ring
/// full, `avail` promised the pad's worth and `write` took nothing --
/// PulseAudio's abort after every underrun on QEMU (a 9000-frame pad
/// is what its stalled position reads produce).
#[test]
fn leaving_the_pad_out_of_queued_promised_room_the_write_refused() {
    let frame = 4usize;
    let buffer_link = 12288 * frame;
    for src in [None, Some((44_100, LINK_RATE))] {
        let pad = 9000 * frame;
        let exposed = buffer_link - pad; // the ring is physically full
        let (accept, _) = client_counts(buffer_link, exposed + pad, src, frame);
        let (_, old_queued) = client_counts(buffer_link, exposed, src, frame);
        let buffer = match src {
            Some((fin, fout)) => link_to_client_bytes(buffer_link, fin, fout, frame),
            None => buffer_link,
        };
        let old_avail = buffer - old_queued;
        assert_eq!(accept, 0, "{:?}: the ring is full", src);
        assert!(
            old_avail >= 8000 * frame,
            "{:?}: the old avail promised {} B with nothing accepted",
            src,
            old_avail
        );
    }
}

/// Queued as the client sees it never runs backwards as the ring fills,
/// and never exceeds the buffer (avail would wrap to ~boundary).
#[test]
fn client_queued_is_monotonic_and_bounded_by_the_buffer() {
    let frame = 4usize;
    let buffer_link = 16384 * frame;
    for &fin in &CLIENT_RATES {
        let buffer = link_to_client_bytes(buffer_link, fin, LINK_RATE, frame);
        let mut last = 0usize;
        for exposed_frames in 0..=16384usize {
            let q = client_queued_bytes(buffer_link, exposed_frames * frame, fin, LINK_RATE, frame);
            assert!(q >= last, "{} Hz: queued went {} -> {}", fin, last, q);
            assert!(q <= buffer, "{} Hz: queued {} > buffer {}", fin, q, buffer);
            last = q;
        }
        // An empty ring is reported as (nearly) empty: only the slack.
        let empty = client_queued_bytes(buffer_link, 0, fin, LINK_RATE, frame);
        assert!(
            empty <= (SRC_SLACK_FRAMES + 2) * frame * 4,
            "{} Hz: empty ring queued {}",
            fin,
            empty
        );
    }
}

/// The buffer a front end sizes for a rate BEFORE applying it is the
/// buffer the device reports AFTER: the ALSA node bounds `buffer_size`
/// with the device's capacity while negotiating, then calls
/// `set_params`, and on a fixed-rate ring the capacity in client frames
/// changes with that call. Bounding a 44.1 kHz buffer with the previous
/// (48 kHz) stream's figure left the node 999 frames it did not have:
/// `avail` stayed positive with the ring full, `write` took nothing,
/// and PulseAudio's `try_recover` asserted on the EAGAIN.
#[test]
fn the_capacity_promised_for_a_rate_is_the_capacity_after_it_is_set() {
    let frame = 4usize;
    let link_buffer = 12288 * frame;
    for &rate in &CLIENT_RATES {
        let before = client_buffer_bytes(link_buffer, rate, frame);
        // What `buffer_bytes` computes once `client_rate == rate`.
        let after = if rate == LINK_RATE {
            link_buffer
        } else {
            link_to_client_bytes(link_buffer, rate, LINK_RATE, frame)
        };
        assert_eq!(before, after, "{} Hz", rate);
        assert_eq!(before % frame, 0, "{} Hz: whole frames", rate);
    }
    // The exact figures for the two rates that matter in practice.
    assert_eq!(client_buffer_bytes(link_buffer, 48_000, frame), 49152);
    assert_eq!(
        client_buffer_bytes(link_buffer, 44_100, frame),
        11289 * frame
    );
    // The same clamp as `set_params`: a rate the device would refuse is
    // sized as the rate it will actually get.
    assert_eq!(
        client_buffer_bytes(link_buffer, 4_000, frame),
        client_buffer_bytes(link_buffer, CLIENT_RATE_MIN, frame)
    );
    assert_eq!(
        client_buffer_bytes(link_buffer, 1_000_000, frame),
        client_buffer_bytes(link_buffer, CLIENT_RATE_MAX, frame)
    );
}

/// Decode an HDA stream format word the way the controller does
/// (Intel HDA §3.7.1): base rate bit, multiplier, divisor, sample size,
/// channel count.
fn decode(fmt: u16) -> (u32, u32, u32, u32, u32) {
    let base = if fmt & (1 << 14) != 0 { 44100 } else { 48000 };
    let mult = ((fmt >> 11) & 0b111) as u32 + 1;
    let div = ((fmt >> 8) & 0b111) as u32 + 1;
    let bits = (fmt >> 4) & 0b111;
    let chans = (fmt & 0xf) as u32 + 1;
    (base, mult, div, bits as u32, chans)
}

#[test]
fn every_supported_rate_decodes_back_to_itself() {
    // The whole point of the table: `base * mult / div` is what the
    // codec will actually clock the samples out at. One wrong nibble and
    // the track plays fast or slow, with no error anywhere.
    for rate in [
        8000u32, 11025, 16000, 22050, 32000, 44100, 48000, 88200, 96000, 176400, 192000,
    ] {
        let (base, mult, div, _, _) = decode(stream_format(rate, 2));
        assert_eq!(
            base * mult / div,
            rate,
            "{} Hz encoded as base {} x{} /{}",
            rate,
            base,
            mult,
            div
        );
    }
}

#[test]
fn the_base_rate_bit_follows_the_family_not_the_magnitude() {
    // 44.1k and 48k families are not interchangeable: asking for 88200 on
    // the 48k base gives 96000, which is a 9% pitch error.
    for rate in [11025u32, 22050, 44100, 88200, 176400] {
        assert_eq!(decode(stream_format(rate, 2)).0, 44100, "{} Hz", rate);
    }
    for rate in [8000u32, 16000, 32000, 48000, 96000, 192000] {
        assert_eq!(decode(stream_format(rate, 2)).0, 48000, "{} Hz", rate);
    }
}

#[test]
fn an_unknown_rate_falls_back_to_48k_exactly() {
    // The `_ =>` arm claims 48000; it has to actually encode as 48000
    // and not as whatever the previous arm left behind.
    let (base, mult, div, _, _) = decode(stream_format(1234, 2));
    assert_eq!((base, mult, div), (48000, 1, 1));
    assert_eq!(base * mult / div, 48000);
}

#[test]
fn the_sample_size_is_always_sixteen_bits() {
    // The ring, `frame_bytes` and the volume stage are all S16LE. A
    // format word that says anything else desynchronises every one of
    // them from the controller.
    for rate in [8000u32, 44100, 48000, 192000, 999] {
        assert_eq!(decode(stream_format(rate, 2)).3, 0b001, "{} Hz", rate);
    }
}

#[test]
fn the_channel_count_is_encoded_base_zero() {
    assert_eq!(decode(stream_format(48000, 1)).4, 1);
    assert_eq!(decode(stream_format(48000, 2)).4, 2);
    assert_eq!(decode(stream_format(48000, 8)).4, 8);
    // The field is four bits wide, so it reaches sixteen. Eight and below
    // all fit in three of them and say nothing about the fourth; `set_params`
    // pins this to stereo today, and the whole point of these tests is to be
    // the record of what the encoder can say when that line is lifted.
    assert_eq!(decode(stream_format(48000, 9)).4, 9);
    assert_eq!(decode(stream_format(48000, 16)).4, 16);
}

#[test]
fn a_zero_channel_count_does_not_underflow_into_sixteen_channels() {
    // `channels - 1` on zero is a panic in debug and `0xFFFF & 0xf` == 15
    // in release, i.e. sixteen channels. Every sibling that touches this
    // field uses `.max(1)`; this one now does too.
    assert_eq!(decode(stream_format(48000, 0)).4, 1);
}

#[test]
fn the_rate_snapping_picks_the_nearest_supported_rate() {
    assert_eq!(nearest_rate(48000), 48000, "an exact rate is left alone");
    assert_eq!(nearest_rate(44100), 44100);
    assert_eq!(nearest_rate(47999), 48000);
    assert_eq!(nearest_rate(44000), 44100);
    assert_eq!(
        nearest_rate(0),
        8000,
        "below the table clamps to the lowest"
    );
    assert_eq!(
        nearest_rate(u32::MAX),
        192000,
        "above the table clamps to the highest"
    );
}

#[test]
fn the_snapped_rate_is_always_one_the_format_table_knows() {
    // The contract between the two functions: `stream_format`'s `_ =>`
    // arm silently means 48000, so anything `nearest_rate` returns must
    // have its own arm, or a 44.1k-family request lands on 48k.
    for raw in [
        0u32,
        1,
        7999,
        8000,
        30000,
        44099,
        44100,
        60000,
        100000,
        1 << 30,
        u32::MAX,
    ] {
        let rate = nearest_rate(raw);
        let (base, mult, div, _, _) = decode(stream_format(rate, 2));
        assert_eq!(
            base * mult / div,
            rate,
            "nearest_rate({}) = {} has no entry in the format table",
            raw,
            rate
        );
    }
}

#[test]
fn the_subnode_response_splits_into_start_and_count() {
    // GET_PARAMETER(SUB_NODE_COUNT): start node in 23:16, count in 7:0.
    // Reading the two the wrong way round walks a node list that does not
    // exist, and the codec enumerates as having no widgets at all.
    assert_eq!(sub_nodes(0x0002_0005), (2, 5));
    assert_eq!(sub_nodes(0), (0, 0));
    assert_eq!(sub_nodes(0x00FF_00FF), (0xFF, 0xFF));
    assert_eq!(
        sub_nodes(0xFF00_FF00),
        (0, 0),
        "the bits outside the two fields are not part of either"
    );
}
