use super::*;

/// A controller that plays where it is told to be.
pub struct Fake {
    pub mem: Vec<u8>,
    pub running: bool,
    pub rate: u32,
    pub runs: u32,
    pub resumes: u32,
    pub pos: usize,
    /// Its clock, when the test gives it one ([`Output::now_ns`]).
    pub now: Option<u64>,
    /// A stop the controller does not confirm (the engine may still fetch).
    pub wedged: bool,
    /// A resume the controller does not take.
    pub resume_fails: bool,
}

impl Fake {
    pub fn new() -> Fake {
        Fake {
            mem: vec![0; RING_LEN],
            running: false,
            rate: 0,
            runs: 0,
            resumes: 0,
            pos: 0,
            now: None,
            wedged: false,
            resume_fails: false,
        }
    }
}

impl Output for Fake {
    fn ring(&mut self) -> &mut [u8] {
        &mut self.mem
    }
    fn running(&self) -> bool {
        self.running
    }
    fn run(&mut self, rate: u32) -> Result<(), String> {
        self.running = true;
        self.rate = rate;
        self.runs += 1;
        self.pos = 0;
        Ok(())
    }
    fn stop(&mut self) -> bool {
        self.running = false;
        !self.wedged
    }
    fn resume(&mut self) -> Result<(), String> {
        if self.resume_fails {
            return Err("RUN not taken".into());
        }
        self.running = true;
        self.resumes += 1;
        Ok(())
    }
    fn position(&self) -> usize {
        self.pos
    }
    fn now_ns(&self) -> Option<u64> {
        self.now
    }
}

fn frames(samples: &[i16]) -> Vec<u8> {
    samples.iter().flat_map(|s| s.to_le_bytes()).collect()
}

#[test]
fn the_samples_queued_leave_out_the_lead_ahead_of_them() {
    let mut s = Stream::new(Fake::new());
    assert_eq!(s.write(&frames(&[1, 1, 2, 2])), 8);
    assert_eq!(s.queued(), LEAD + 8);
    assert_eq!(s.queued_samples(), 8);
    s.start().unwrap();
    s.out.pos = LEAD + 4;
    s.follow();
    assert_eq!((s.queued(), s.queued_samples()), (4, 4));
}

#[test]
fn the_volume_scales_and_mutes_each_side() {
    let mut s = Stream::new(Fake::new());
    s.gain = Gain {
        left: 50,
        right: 100,
        mute_left: false,
        mute_right: true,
    };
    s.write(&frames(&[1000, 1000, -2000, -2000]));
    assert_eq!(&s.out.mem[LEAD..LEAD + 8], &frames(&[500, 0, -1000, 0])[..]);
}

#[test]
fn a_pause_keeps_the_place_and_what_is_queued() {
    let mut s = Stream::new(Fake::new());
    s.write(&frames(&[7; 64]));
    s.start().unwrap();
    s.out.pos = LEAD + 32;
    s.follow();
    s.pause();
    assert!(!s.running() && s.paused());
    assert_eq!(s.queued_samples(), 96);
    s.start().unwrap();
    assert_eq!((s.out.runs, s.out.resumes), (1, 1));
    assert_eq!(s.queued_samples(), 96);
}

#[test]
fn a_rewind_takes_back_the_last_written() {
    let mut s = Stream::new(Fake::new());
    s.write(&frames(&[5; 32]));
    assert_eq!(s.rewind(16), 16);
    assert_eq!(s.queued_samples(), 48);
    assert!(s.out.mem[LEAD + 48..LEAD + 64].iter().all(|b| *b == 0));
}

#[test]
fn another_rate_drops_what_was_queued() {
    let mut s = Stream::new(Fake::new());
    s.set_rate(48000);
    s.write(&frames(&[3; 8]));
    s.set_rate(48000);
    assert_eq!(s.queued_samples(), 16);
    s.set_rate(44100);
    assert_eq!(s.queued(), 0);
    assert!(s.out.mem.iter().all(|b| *b == 0));
}

/// 48 kHz stereo 16-bit: bytes the controller plays in `ms`.
fn bytes_in_ms(ms: u64) -> usize {
    (48 * 4 * ms) as usize
}

/// A stream at 48 kHz with a clock, started at `t0` with `queued` bytes of
/// samples (1, 1, ...) written.
fn clocked(queued: usize) -> Stream<Fake> {
    let mut s = Stream::new(Fake::new());
    s.set_rate(48000);
    s.out.now = Some(1_000_000_000);
    let data: Vec<u8> = (0..queued / 2).flat_map(|_| 1i16.to_le_bytes()).collect();
    assert_eq!(s.write(&data), queued);
    s.start().unwrap();
    s.follow();
    s
}

#[test]
fn a_position_read_behind_the_last_is_not_taken_for_a_lap() {
    let q = bytes_in_ms(300);
    let mut s = clocked(q);
    s.out.now = Some(1_010_000_000);
    s.out.pos = bytes_in_ms(10);
    assert_eq!(s.follow(), bytes_in_ms(10));
    let queued = s.queued();
    // 1 ms later the controller reads 4 bytes behind where it was: as it
    // stood that was a lap less 4 bytes played, the queue zeroed.
    s.out.now = Some(1_011_000_000);
    s.out.pos = bytes_in_ms(10) - 4;
    assert_eq!(s.follow(), 0, "a read behind is not believed");
    assert_eq!(s.queued(), queued, "nothing taken as played");
    assert_eq!(s.doubted, 1);
    let at = (LEAD + bytes_in_ms(100)) % RING_LEN;
    assert!(
        s.out.mem[at..at + 4].iter().any(|b| *b != 0),
        "the queue is still there"
    );
    // The next good read counts from the last position believed.
    s.out.now = Some(1_020_000_000);
    s.out.pos = bytes_in_ms(20);
    assert_eq!(s.follow(), bytes_in_ms(10));
}

#[test]
fn a_follow_that_came_a_lap_late_counts_the_lap() {
    let mut s = clocked(bytes_in_ms(300));
    // 700 ms later (a lap is 682.7 ms at 48 kHz): the position says only
    // the 17.3 ms past the lap.
    let played = bytes_in_ms(700);
    s.out.now = Some(1_700_000_000);
    s.out.pos = played % RING_LEN;
    assert_eq!(s.follow(), played);
    assert_eq!(s.laps, 1);
    assert_eq!(s.ring.played, played as u64);
    assert_eq!(s.queued(), 0, "all of it played, none of it plays again");
    assert!(s.out.mem.iter().all(|b| *b == 0), "the ring is silence");
}

#[test]
fn ordinary_positions_go_as_they_are_read() {
    let mut s = clocked(bytes_in_ms(600));
    let mut t = 1_000_000_000u64;
    let mut pos = 0usize;
    // Follows from 1 to 120 ms apart, a little ahead of or behind the
    // clock (DMA-sized steps), across the end of the ring.
    for (i, gap_ms) in [1u64, 5, 20, 100, 120, 7, 64, 3, 90, 110]
        .iter()
        .enumerate()
    {
        t += gap_ms * 1_000_000;
        let step = bytes_in_ms(*gap_ms) + if i % 2 == 0 { 1024 } else { 0 };
        pos += step / 4 * 4;
        s.out.now = Some(t);
        s.out.pos = pos % RING_LEN;
        assert_eq!(s.follow(), step / 4 * 4, "follow {i}");
    }
    assert_eq!((s.doubted, s.laps), (0, 0));
}

#[test]
fn without_a_clock_every_position_is_taken_as_read() {
    let mut s = Stream::new(Fake::new());
    s.write(&[1; 4096]);
    s.start().unwrap();
    s.out.pos = 100;
    s.follow();
    s.out.pos = 96;
    assert_eq!(s.follow(), RING_LEN - 4);
}

#[test]
fn a_restart_does_not_count_the_time_it_was_stopped() {
    let mut s = clocked(bytes_in_ms(100));
    s.pause();
    // Ten seconds paused: no 14 laps when it goes on.
    s.out.now = Some(11_000_000_000);
    s.start().unwrap();
    s.out.pos = bytes_in_ms(1);
    assert_eq!(s.follow(), bytes_in_ms(1));
    assert_eq!(s.laps, 0);
}

/// DEV-AUD-02: a stop the controller does not confirm leaves the ring
/// alone (the engine may still be fetching from it), and the stream is not
/// running either way.
#[test]
fn a_reset_over_an_unconfirmed_stop_does_not_wipe_the_ring() {
    let mut s = Stream::new(Fake::new());
    s.write(&frames(&[1000; 512]));
    s.start().unwrap();
    s.out.wedged = true;
    s.reset();
    assert!(!s.running());
    assert!(
        s.out.mem.iter().any(|&b| b != 0),
        "the ring is not written under an engine that may still fetch"
    );
    // Once a stop is confirmed again, a reset does wipe it.
    s.out.wedged = false;
    s.write(&frames(&[1000; 512]));
    s.start().unwrap();
    s.reset();
    assert!(s.out.mem.iter().all(|&b| b == 0));
}

/// A resume the controller does not take is an error to the caller, and
/// the stream stays paused rather than counted as playing.
#[test]
fn a_resume_that_does_not_take_is_an_error_and_stays_paused() {
    let mut s = Stream::new(Fake::new());
    s.write(&frames(&[1000; 512]));
    s.start().unwrap();
    s.pause();
    s.out.resume_fails = true;
    assert_eq!(s.start(), Err(EIO));
    assert!(s.paused());
    assert!(!s.running());
    s.out.resume_fails = false;
    s.start().unwrap();
    assert!(!s.paused());
    assert!(s.running());
}
