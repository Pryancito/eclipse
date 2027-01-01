//! What the kernel tells an ALSA client about the ring it is writing into:
//! where the hardware pointer is, when the ring has run dry, how long a
//! write that finds no room waits before it calls it an underrun, and what
//! a `DRAIN` waits for.

use super::*;
use zcore_drivers::DeviceResult;

/// A card whose ring the test drives by hand: it takes bytes up to its
/// capacity, plays out what the test says it plays out, and reports the
/// driver's silence-ahead zone as part of its delay, as a real one does.
struct Sink {
    cap: usize,
    queued: Mutex<usize>,
    hold: Mutex<bool>,
    /// Bytes of silence the driver keeps queued ahead of the client's own,
    /// which `delay_bytes` counts and `queued_bytes` does not.
    silence: usize,
    /// Whether every open gets a stream of its own: a card that mixes.
    mixing: bool,
    resumed: Mutex<bool>,
}

impl Sink {
    fn new(frames: usize) -> Arc<Self> {
        Arc::new(Self {
            cap: frames * BYTES_PER_FRAME as usize,
            queued: Mutex::new(0),
            hold: Mutex::new(false),
            silence: 0,
            mixing: false,
            resumed: Mutex::new(false),
        })
    }

    /// One that mixes: every open gets a stream of its own, so two
    /// clients of the same card share nothing but the timer's view.
    fn mixing(frames: usize) -> Arc<Self> {
        Arc::new(Self {
            cap: frames * BYTES_PER_FRAME as usize,
            queued: Mutex::new(0),
            hold: Mutex::new(false),
            silence: 0,
            mixing: true,
            resumed: Mutex::new(false),
        })
    }

    /// One that keeps `silence` frames of its own ahead of the client's.
    fn with_silence(frames: usize, silence: usize) -> Arc<Self> {
        let mut sink = Self {
            cap: frames * BYTES_PER_FRAME as usize,
            queued: Mutex::new(0),
            hold: Mutex::new(false),
            silence: silence * BYTES_PER_FRAME as usize,
            mixing: false,
            resumed: Mutex::new(false),
        };
        sink.silence = silence * BYTES_PER_FRAME as usize;
        Arc::new(sink)
    }

    /// Say that `frames` are queued, whatever the capacity: a second
    /// writer on the same card does exactly this.
    fn queue(&self, frames: u64) {
        *self.queued.lock() = frames as usize * BYTES_PER_FRAME as usize;
    }

    fn queued_frames(&self) -> u64 {
        *self.queued.lock() as u64 / BYTES_PER_FRAME
    }
}

impl zcore_drivers::scheme::Scheme for Sink {
    fn name(&self) -> &str {
        "test-sink"
    }
}

impl AudioScheme for Sink {
    fn open_stream(&self) -> DeviceResult<Option<Arc<dyn AudioScheme>>> {
        Ok(self
            .mixing
            .then(|| Sink::new(self.cap / BYTES_PER_FRAME as usize) as Arc<dyn AudioScheme>))
    }

    fn set_params(&self, rate: u32, channels: u8) -> DeviceResult<(u32, u8)> {
        Ok((rate, channels))
    }

    fn params(&self) -> (u32, u8) {
        (48_000, 2)
    }

    fn write(&self, pcm: &[u8]) -> DeviceResult<usize> {
        let mut queued = self.queued.lock();
        let n = self.cap.saturating_sub(*queued).min(pcm.len());
        *queued += n;
        Ok(n)
    }

    fn free_bytes(&self) -> usize {
        self.cap.saturating_sub(*self.queued.lock())
    }

    fn buffer_bytes(&self) -> usize {
        self.cap
    }

    fn buffer_bytes_at(&self, _rate: u32) -> usize {
        self.cap
    }

    fn queued_bytes(&self) -> usize {
        *self.queued.lock()
    }

    fn delay_bytes(&self) -> usize {
        *self.queued.lock() + self.silence
    }

    fn is_playing(&self) -> bool {
        self.queued_bytes() > 0 && !*self.hold.lock()
    }

    fn reset(&self) -> DeviceResult {
        *self.queued.lock() = 0;
        Ok(())
    }

    fn set_start_hold(&self, hold: bool) -> DeviceResult {
        *self.hold.lock() = hold;
        Ok(())
    }

    fn resume(&self) -> DeviceResult {
        *self.resumed.lock() = true;
        Ok(())
    }
}

/// A stream of `frames` of ring, set up as `HW_PARAMS` leaves one.
fn stream(frames: u64) -> (Arc<Sink>, PcmDev) {
    let sink = Sink::new(frames as usize);
    let pcm = PcmDev::new(sink.clone(), 0);
    {
        let mut st = pcm.st.lock();
        st.state = STATE_SETUP;
        st.rate = 48_000;
        st.buffer_size = frames;
        st.period_size = frames / 4;
        st.avail_min = frames / 4;
        st.boundary = frames * 16;
        st.stop_threshold = frames;
        st.start_threshold = 1;
    }
    (sink, pcm)
}

/// `hw_ptr` is `appl_ptr` less what is still queued, counted around the
/// boundary: a client that has written 10 frames and has 100 still queued
/// has a hardware pointer 90 frames BEHIND zero, which on the ring is 90
/// below the boundary. Subtracting without the boundary takes it below
/// zero, and alsa-lib's `avail` (`hw_ptr + buffer - appl_ptr`, modulo the
/// boundary) then wraps to about a boundary's worth of room the ring has
/// not got.
#[test]
fn the_hardware_pointer_is_counted_backwards_around_the_boundary() {
    let (sink, pcm) = stream(128);
    sink.queue(100);
    let mut st = pcm.st.lock();
    st.appl_ptr = 10;
    let boundary = st.boundary;
    assert_eq!(pcm.hw_ptr(&st), boundary - 90);
    // And where nothing is queued it IS the client's own pointer.
    drop(st);
    sink.queue(0);
    let st = pcm.st.lock();
    assert_eq!(pcm.hw_ptr(&st), 10);
}

/// What another writer on the same card has queued is not this stream's:
/// `queued_bytes` is the device's, so a second PCM open can push it past
/// this stream's negotiated buffer. Counted whole it puts `hw_ptr` behind
/// `appl_ptr - buffer_size` and promises room that is not there --- the
/// EAGAIN right after `snd_pcm_avail()` that aborted PulseAudio.
#[test]
fn another_writers_bytes_do_not_shrink_this_streams_pointer_past_its_buffer() {
    let (sink, pcm) = stream(128);
    sink.queue(400); // 128 of this stream's, the rest somebody else's
    let mut st = pcm.st.lock();
    st.appl_ptr = 128;
    assert_eq!(pcm.queued_capped(&st), 128, "never past the buffer");
    assert_eq!(pcm.avail(&st), 0, "and never a frame of room");
    assert_eq!(pcm.hw_ptr(&st), 0, "appl_ptr less one whole buffer");
    st.appl_ptr = 0;
    assert_eq!(pcm.hw_ptr(&st), st.boundary - 128, "and never below zero");
}

/// A RUNNING stream whose ring has run dry is an XRUN, and the ring is
/// wiped as it goes: the engine is left looping nothing, so a client that
/// re-prepares starts from silence and not from the tail of what it wrote.
#[test]
fn a_ring_that_ran_dry_is_an_underrun_and_the_ring_is_wiped() {
    let (sink, pcm) = stream(128);
    // A client that asked to be told at half a ring, with a quarter of it
    // left: past its threshold, and the ring is NOT empty.
    sink.queue(32);
    let mut st = pcm.st.lock();
    st.state = STATE_RUNNING;
    st.stop_threshold = 64;
    st.appl_ptr = 128;
    pcm.note_underrun(&mut st);
    assert_eq!(st.state, STATE_XRUN);
    drop(st);
    assert_eq!(
        sink.queued_frames(),
        0,
        "the ring is wiped, so a re-prepared stream starts from silence"
    );

    // With frames still to play it is not one.
    let (sink, pcm) = stream(128);
    sink.queue(128);
    let mut st = pcm.st.lock();
    st.state = STATE_RUNNING;
    pcm.note_underrun(&mut st);
    assert_eq!(st.state, STATE_RUNNING);
}

/// A stream whose stop threshold is at or past the boundary never
/// underruns: that is Linux's free-running mode, where the engine loops
/// silence when starved and the next write joins it seamlessly. A client
/// that asked for that does not want `EPIPE`.
#[test]
fn a_free_running_stream_does_not_underrun() {
    let (sink, pcm) = stream(128);
    sink.queue(0);
    let mut st = pcm.st.lock();
    st.state = STATE_RUNNING;
    // A ring whose boundary IS its buffer, so that "the whole ring is
    // free" and "the stop threshold" are the same number and only the
    // free-running rule itself can tell them apart.
    st.boundary = st.buffer_size;
    st.stop_threshold = st.boundary;
    assert_eq!(pcm.avail(&st), st.stop_threshold, "dry to the last frame");
    pcm.note_underrun(&mut st);
    assert_eq!(st.state, STATE_RUNNING, "free-running: starved, not broken");
    drop(st);
    assert!(!*sink.hold.lock(), "and the engine is left alone");
}

/// Starting a stream clears the stall stamp: the clock on "the ring has
/// stopped draining" starts when the stream starts, not when it was last
/// set up, or a stream that waited to be started is an underrun on its
/// first full ring.
#[test]
fn starting_a_stream_forgets_how_long_it_had_been_idle() {
    let (_sink, pcm) = stream(128);
    let mut st = pcm.st.lock();
    st.state = STATE_PREPARED;
    st.stalled_since = Some(core::time::Duration::from_secs(1));
    pcm.start_running(&mut st);
    assert_eq!(st.state, STATE_RUNNING);
    assert_eq!(st.stalled_since, None);
    assert_ne!(st.trigger_tstamp.sec, 0, "and stamps when it started");
}

/// A write that finds no room answers `EAGAIN` while the ring may still
/// drain, and `EPIPE` only once a whole buffer's worth of time has gone by
/// with no progress at all: a client acts on `EAGAIN` by polling again,
/// which is the right answer only if the room is going to appear.
#[test]
fn a_stalled_write_says_eagain_until_a_whole_buffer_of_time_has_passed() {
    // 96000 frames at 48 kHz: two seconds of ring.
    let (sink, pcm) = stream(96_000);
    sink.queue(96_000);
    let now = kernel_hal::timer::timer_now();
    {
        let mut st = pcm.st.lock();
        st.state = STATE_RUNNING;
    }

    // Stalled for a second: not yet.
    pcm.st.lock().stalled_since = Some(now - core::time::Duration::from_secs(1));
    assert_eq!(pcm.no_room(4).err(), Some(FsError::Again));
    assert_eq!(pcm.st.lock().state, STATE_RUNNING, "still running");

    // Stalled for three: the ring has clearly stopped draining.
    pcm.st.lock().stalled_since = Some(now - core::time::Duration::from_secs(3));
    assert_eq!(pcm.no_room(4).err(), Some(FsError::Broken), "EPIPE");
    assert_eq!(pcm.st.lock().state, STATE_XRUN, "so the client re-prepares");
}

/// And a ring so short that a buffer's worth of time is nothing at all
/// still gets the floor: a scheduling hiccup is not an underrun.
#[test]
fn a_tiny_ring_still_gets_the_stall_floor() {
    // Four frames at 48 kHz is 83 microseconds.
    let (sink, pcm) = stream(4);
    sink.queue(4);
    let now = kernel_hal::timer::timer_now();
    pcm.st.lock().state = STATE_RUNNING;
    pcm.st.lock().stalled_since = Some(now - core::time::Duration::from_millis(100));
    assert_eq!(
        pcm.no_room(4).err(),
        Some(FsError::Again),
        "under the floor"
    );
    pcm.st.lock().stalled_since = Some(now - core::time::Duration::from_millis(300));
    assert_eq!(pcm.no_room(4).err(), Some(FsError::Broken), "past it");
}

/// The client's own pointer counts frames, not bytes, and goes round the
/// boundary: past it, every pointer the client reads back is wrong and
/// alsa-lib's `avail` arithmetic is modulo the same boundary.
#[test]
fn the_clients_pointer_counts_frames_and_goes_round_the_boundary() {
    let (_sink, pcm) = stream(128);
    pcm.st.lock().state = STATE_RUNNING;
    let boundary = pcm.st.lock().boundary;
    pcm.st.lock().appl_ptr = boundary - 2;
    pcm.commit_write_progress(4 * BYTES_PER_FRAME as usize);
    assert_eq!(pcm.st.lock().appl_ptr, 2, "two past the boundary is two");
}

/// How long a blocking write waits for room: the frames the client still
/// has to place, but never more than the refill it asked for with
/// `avail_min`. Waiting out the whole remainder sleeps through the room
/// appearing, and a client that asked to be woken every period is woken
/// once a buffer instead.
#[test]
fn a_write_waits_for_the_refill_it_asked_for_and_no_longer() {
    let (_sink, pcm) = stream(128);
    pcm.st.lock().avail_min = 32;
    let remaining = 128 * BYTES_PER_FRAME as usize;
    assert_eq!(pcm.refill_wait(remaining), refill_wait_for(32, 48_000));
    // And where what is left is less than that, it is what is left.
    assert_eq!(
        pcm.refill_wait(8 * BYTES_PER_FRAME as usize),
        refill_wait_for(8, 48_000)
    );
}

/// A `DRAIN` of a stream that holds data but was never started plays it
/// out: Linux starts a PREPARED stream before draining it, whatever its
/// start threshold. Without that, a player that wrote a tail and closed
/// (and PulseAudio draining a corked sink on the way out) loses it.
#[test]
fn a_drain_starts_a_prepared_stream_that_holds_data() {
    let (sink, pcm) = stream(128);
    pcm.st.lock().state = STATE_PREPARED;
    let _ = sink.set_start_hold(true);
    sink.queue(64);
    let begun = pcm.drain_begin();
    assert!(begun.is_some(), "there is something to wait for");
    assert_eq!(pcm.st.lock().state, STATE_DRAINING);
    assert_eq!(sink.queued_frames(), 64, "and the tail is still there");
}

/// A `DRAIN` waits as long as the queue needs and two seconds more, and
/// never longer than ten: a bogus queue figure must not park a closing
/// client forever.
#[test]
fn a_drain_waits_for_the_queue_and_gives_up_at_ten_seconds() {
    let (sink, pcm) = stream(48_000);
    // A second of audio: a second to play it out, plus the two of slack.
    sink.queue(48_000);
    pcm.st.lock().state = STATE_RUNNING;
    let now = kernel_hal::timer::timer_now();
    let (deadline, rate) = pcm.drain_begin().expect("draining");
    assert_eq!(rate, 48_000);
    let waits = deadline - now;
    assert!(
        waits >= core::time::Duration::from_secs(3) && waits <= core::time::Duration::from_secs(4),
        "a second of audio and two of slack, not {:?}",
        waits
    );

    // Twenty seconds of audio is capped at ten.
    let (sink, pcm) = stream(48_000 * 20);
    sink.queue(48_000 * 20);
    pcm.st.lock().state = STATE_RUNNING;
    let now = kernel_hal::timer::timer_now();
    let (deadline, _) = pcm.drain_begin().expect("draining");
    let waits = deadline - now;
    assert!(
        waits <= core::time::Duration::from_millis(10_100),
        "capped at ten seconds, not {:?}",
        waits
    );
}

/// A `DRAIN` stops waiting when the engine stops, whatever is left in the
/// ring: a ring that was reset under us, or ran dry, is never going to
/// play the rest out, and the client is waiting to close.
#[test]
fn a_drain_stops_waiting_once_the_engine_has_stopped() {
    let (sink, pcm) = stream(128);
    sink.queue(64);
    pcm.st.lock().state = STATE_DRAINING;
    let deadline = kernel_hal::timer::timer_now() + core::time::Duration::from_secs(5);
    assert!(pcm.drain_pending(deadline), "playing, with frames to go");
    let _ = sink.set_start_hold(true);
    assert!(!pcm.drain_pending(deadline), "the engine stopped");
    // A deadline already past ends it too.
    let _ = sink.set_start_hold(false);
    assert!(!pcm.drain_pending(kernel_hal::timer::timer_now()));
    // And so does an empty queue.
    sink.queue(0);
    assert!(!pcm.drain_pending(deadline));
}

/// And when it is done the ring is wiped: what is left of a drained stream
/// cannot be allowed to loop, which is what PulseAudio's end-of-stream
/// path (a `DRAIN` and nothing else) would otherwise leave behind.
#[test]
fn a_finished_drain_wipes_the_ring() {
    let (sink, pcm) = stream(128);
    sink.queue(64);
    pcm.st.lock().state = STATE_DRAINING;
    pcm.st.lock().appl_ptr = 64;
    pcm.drain_finish();
    assert_eq!(sink.queued_frames(), 0);
    let st = pcm.st.lock();
    assert_eq!(st.state, STATE_SETUP);
    assert_eq!(st.appl_ptr, 0);
}

/// `SYNC_PTR` with the client's pointer coming the other way: a pointer
/// the client hands over is taken modulo the boundary, and one it asks for
/// is this stream's. The flag says which way round it goes.
#[test]
fn a_pointer_handed_over_is_taken_round_the_boundary() {
    let (_sink, pcm) = stream(128);
    let boundary = pcm.st.lock().boundary;
    pcm.st.lock().state = STATE_RUNNING;
    let mut sp: SndPcmSyncPtr = unsafe { core::mem::zeroed() };

    sp.control.appl_ptr = boundary + 5;
    pcm.sync_ptr(&mut sp);
    assert_eq!(pcm.st.lock().appl_ptr, 5, "round the boundary");

    // With the flag, the kernel answers instead of listening.
    pcm.st.lock().appl_ptr = 7;
    sp.flags = SYNC_PTR_APPL;
    sp.control.appl_ptr = 999;
    pcm.sync_ptr(&mut sp);
    assert_eq!(sp.control.appl_ptr, 7);
    assert_eq!(pcm.st.lock().appl_ptr, 7, "and does not take it");
}

/// A client that sends a zero `avail_min` is not asking for one: zero
/// frames of refill is no wake-up condition at all, and taking it leaves
/// every wait returning at once.
#[test]
fn a_zero_refill_request_does_not_replace_the_one_in_force() {
    let (_sink, pcm) = stream(128);
    pcm.st.lock().state = STATE_RUNNING;
    pcm.st.lock().avail_min = 32;
    let mut sp: SndPcmSyncPtr = unsafe { core::mem::zeroed() };
    sp.control.avail_min = 0;
    pcm.sync_ptr(&mut sp);
    assert_eq!(pcm.st.lock().avail_min, 32, "kept");
    sp.control.avail_min = 16;
    pcm.sync_ptr(&mut sp);
    assert_eq!(pcm.st.lock().avail_min, 16, "and a real one is taken");
}

/// Both of the calls a client asks the stream's state with --- `SYNC_PTR`
/// and `STATUS` --- judge the underrun first: a client that learns of an
/// XRUN only from a write is a client whose `poll()` says the stream is
/// fine while the ring sits empty.
#[test]
fn asking_for_the_state_judges_the_underrun_first() {
    let (sink, pcm) = stream(128);
    sink.queue(0);
    pcm.st.lock().state = STATE_RUNNING;
    pcm.st.lock().appl_ptr = 128;
    let mut sp: SndPcmSyncPtr = unsafe { core::mem::zeroed() };
    sp.flags = SYNC_PTR_APPL;
    pcm.sync_ptr(&mut sp);
    assert_eq!(sp.status.state, STATE_XRUN);
    assert_eq!(pcm.st.lock().state, STATE_XRUN);

    let (sink, pcm) = stream(128);
    sink.queue(0);
    pcm.st.lock().state = STATE_RUNNING;
    pcm.st.lock().appl_ptr = 128;
    let mut s: SndPcmStatus = unsafe { core::mem::zeroed() };
    pcm.fill_status(&mut s);
    assert_eq!(s.state, STATE_XRUN);
}

/// What `STATUS` says: the room left in the ring and not the whole of it,
/// the delay the driver reports (the client's queue AND the silence it
/// keeps ahead of it, the same figure `DELAY` gives), the stamp of when
/// the stream started, and nothing at all in the fields it does not fill.
#[test]
fn status_says_the_room_the_delay_and_the_start_of_the_stream() {
    let sink = Sink::with_silence(128, 16);
    let pcm = PcmDev::new(sink.clone(), 0);
    {
        let mut st = pcm.st.lock();
        st.state = STATE_RUNNING;
        st.rate = 48_000;
        st.buffer_size = 128;
        st.boundary = 128 * 16;
        st.stop_threshold = 128;
        st.appl_ptr = 64;
        st.trigger_tstamp = Timespec { sec: 7, nsec: 11 };
    }
    sink.queue(64);

    // Every byte of the caller's is written, so a field the kernel does
    // not fill comes back zero and not whatever was there before.
    let mut s: SndPcmStatus = unsafe { core::mem::zeroed() };
    unsafe {
        core::ptr::write_bytes(
            &mut s as *mut SndPcmStatus as *mut u8,
            0xff,
            core::mem::size_of::<SndPcmStatus>(),
        )
    };
    pcm.fill_status(&mut s);

    assert_eq!(s.state, STATE_RUNNING);
    assert_eq!(s.appl_ptr, 64);
    assert_eq!(s.avail, 64, "the room left, not the whole ring");
    assert_eq!(s.avail_max, 128, "which is what the whole ring is");
    assert_eq!(s.delay, 80, "64 queued and 16 of silence ahead of them");
    assert_eq!(s.trigger_tstamp.sec, 7);
    assert_eq!(s.trigger_tstamp.nsec, 11);
    assert_eq!(s.overrange, 0, "wiped, not the caller's old bytes");
    assert_eq!(s.reserved, [0u8; 20]);
}

/// The timer follows a client, so what it is given has to be a client that
/// is still there: a stream the kernel holds no `Arc` of (a device with one
/// ring and no mixer, whose state the owning process keeps) would leave the
/// timer following a weak pointer to nothing and reading zeroes.
#[test]
fn a_stream_nobody_holds_is_not_given_the_timers_focus() {
    let (_sink, pcm) = stream(128);
    assert_eq!(pcm.self_weak.strong_count(), 0, "nobody holds this one");
    pcm.publish_timer_focus();
    assert!(
        pcm.timer_focus.lock().is_none(),
        "the timer is left following nothing at all"
    );
}

/// And a client that stops only takes the focus away if the focus was its
/// own: on a card that mixes, one player closing would otherwise blind the
/// timer to the one still playing.
#[test]
fn a_client_that_stops_does_not_take_another_clients_focus() {
    let sink = Sink::mixing(128);
    let card = PcmDev::new(sink, 0);
    let first = card.open_client().expect("one client");
    let second = card.open_client().expect("and another");
    let first = first
        .downcast_ref::<PcmDev>()
        .expect("a pcm")
        .self_weak
        .clone();
    let second: &PcmDev = second.downcast_ref().expect("a pcm");

    *card.timer_focus.lock() = Some(first.clone());
    second.clear_timer_focus();
    assert!(
        card.timer_focus
            .lock()
            .as_ref()
            .is_some_and(|w| w.ptr_eq(&first)),
        "the one still playing keeps it"
    );

    second.publish_timer_focus();
    second.clear_timer_focus();
    assert!(card.timer_focus.lock().is_none(), "and its own it drops");
}

/// HWSYNC (`_IO('A', 0x22)`) and XRUN (`_IO('A', 0x48)`) answer by state as
/// Linux's `do_pcm_hwsync` and `snd_pcm_xrun` do: HWSYNC refuses a stream
/// with no parameters and says an underrun; XRUN takes a running stream
/// there, is a no-op on one already there, and refuses the rest.
#[test]
fn hwsync_and_xrun_answer_by_state_as_linux_does() {
    const HWSYNC: u32 = (b'A' as u32) << 8 | 0x22;
    const XRUN: u32 = (b'A' as u32) << 8 | 0x48;
    let (sink, pcm) = stream(128);
    pcm.st.lock().state = STATE_OPEN;
    assert!(pcm.io_control(HWSYNC, 0).is_err(), "no hw_params");
    assert!(pcm.io_control(XRUN, 0).is_err(), "no hw_params");
    pcm.st.lock().state = STATE_PREPARED;
    assert_eq!(pcm.io_control(HWSYNC, 0), Ok(0));
    assert!(pcm.io_control(XRUN, 0).is_err(), "not running");
    sink.queue(128);
    pcm.st.lock().state = STATE_RUNNING;
    pcm.st.lock().appl_ptr = 128;
    assert_eq!(pcm.io_control(HWSYNC, 0), Ok(0));
    assert_eq!(pcm.io_control(XRUN, 0), Ok(0));
    assert_eq!(pcm.st.lock().state, STATE_XRUN);
    assert_eq!(pcm.io_control(XRUN, 0), Ok(0), "already there");
    assert_eq!(pcm.st.lock().state, STATE_XRUN);
    assert!(
        pcm.io_control(HWSYNC, 0).is_err(),
        "HWSYNC says the underrun"
    );
}
