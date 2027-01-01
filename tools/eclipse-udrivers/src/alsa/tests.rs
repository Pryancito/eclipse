use std::sync::atomic::{AtomicU64, Ordering};

use super::*;
use crate::hda::LEAD;
use crate::oss::Dsp;
use crate::stream::tests::Fake;

static NOW: AtomicU64 = AtomicU64::new(1_000_000_000);

fn clock() -> u64 {
    NOW.load(Ordering::Relaxed)
}

/// A request that asks nothing: alsa-lib's `snd_pcm_hw_params_any`.
fn any() -> SndPcmHwParams {
    let mut p: SndPcmHwParams = zeroed();
    for m in p.masks.iter_mut() {
        m.bits = [!0; 8];
    }
    for iv in p.intervals.iter_mut() {
        iv.min = 0;
        iv.max = u32::MAX;
    }
    p.rmask = !0;
    p
}

fn pin(p: &mut SndPcmHwParams, idx: usize, v: u32) {
    p.intervals[idx] = SndInterval {
        min: v,
        max: v,
        flags: 0,
    };
}

fn iv(p: &SndPcmHwParams, idx: usize) -> (u32, u32) {
    (p.intervals[idx].min, p.intervals[idx].max)
}

/// The command `nr` of type `'A'` or `'U'`, carrying `T` both ways.
fn cmd<T>(ty: u8, nr: u32) -> u32 {
    (3 << 30) | ((core::mem::size_of::<T>() as u32) << 16) | ((ty as u32) << 8) | nr
}

struct Card {
    s: Stream<Fake>,
    pcm: Pcm,
}

impl Card {
    fn new() -> Card {
        let mut c = Card {
            s: Stream::new(Fake::new()),
            pcm: Pcm::new(clock),
        };
        c.pcm.open(&mut c.s).unwrap();
        c
    }

    fn call<T: Copy>(&mut self, nr: u32, v: &T) -> Result<T, i32> {
        let mut b = vec![0u8; core::mem::size_of::<T>()];
        put(&mut b, v).unwrap();
        self.pcm
            .control(&mut self.s, cmd::<T>(b'A', nr), &mut b, false)?;
        get(&b)
    }

    fn bare(&mut self, nr: u32) -> Result<(), i32> {
        self.pcm
            .control(&mut self.s, ((b'A' as u32) << 8) | nr, &mut [], false)
            .map(|_| ())
    }

    /// `hw_params` of 48 kHz with what else `f` pins, then `PREPARE`.
    fn setup(&mut self, f: impl Fn(&mut SndPcmHwParams)) -> SndPcmHwParams {
        let mut p = any();
        pin(&mut p, IV_RATE, 48000);
        f(&mut p);
        let p = self.call(0x11, &p).unwrap();
        self.bare(0x40).unwrap();
        p
    }

    /// `WRITEI_FRAMES` of `frames` frames of `v`, as the kernel makes it:
    /// the frames the node asks for, then the call with them.
    fn writei(&mut self, frames: u64, v: i16, waits: bool) -> Result<u64, i32> {
        self.pcm.admit(&mut self.s)?;
        let take = self.pcm.take(&mut self.s, frames, waits)?;
        let data: Vec<u8> = (0..take * 2).flat_map(|_| v.to_le_bytes()).collect();
        let room = self.pcm.writable(&self.s);
        let n = (take.min(room) * 4) as usize;
        self.pcm.put(&mut self.s, &data[..n])
    }

    fn sync(&mut self, flags: u32, appl: u64) -> SndPcmSyncPtr {
        let mut sp: SndPcmSyncPtr = zeroed();
        sp.flags = flags;
        sp.control.appl_ptr = appl;
        self.call(0x23, &sp).unwrap()
    }

    /// The controller played on to `bytes` into the ring.
    fn play_to(&mut self, bytes: usize) {
        self.s.out.pos = bytes % crate::hda::RING_LEN;
        self.pcm.tick(&mut self.s, None);
    }
}

#[test]
fn the_format_is_s16le_stereo_and_anything_else_is_refused() {
    let mut p = any();
    assert!(refine(&mut p));
    assert_eq!(iv(&p, IV_SAMPLE_BITS), (16, 16));
    assert_eq!(iv(&p, IV_CHANNELS), (2, 2));
    assert_eq!(p.masks[PAR_FORMAT].bits[0], 1 << FORMAT_S16_LE);
    assert_eq!(p.masks[PAR_ACCESS].bits[0], 1 << ACCESS_RW_INTERLEAVED);
    for bad in [
        |p: &mut SndPcmHwParams| pin(p, IV_CHANNELS, 1),
        |p: &mut SndPcmHwParams| pin(p, IV_SAMPLE_BITS, 24),
        |p: &mut SndPcmHwParams| p.masks[PAR_FORMAT].bits[0] = 1 << 10,
        |p: &mut SndPcmHwParams| p.masks[PAR_ACCESS].bits[0] = 1,
    ] {
        let mut p = any();
        bad(&mut p);
        assert!(!refine(&mut p));
        let mut p = any();
        bad(&mut p);
        assert_eq!(
            choose(&mut p),
            Err(EINVAL),
            "no recovery makes it another format"
        );
    }
}

#[test]
fn the_rate_snaps_to_the_set_the_controller_plays() {
    for &rate in RATES.iter() {
        let mut p = any();
        pin(&mut p, IV_RATE, rate);
        assert!(refine(&mut p), "{rate} Hz");
    }
    let mut p = any();
    p.intervals[IV_RATE] = SndInterval {
        min: 44101,
        max: 47999,
        flags: 0,
    };
    assert!(!refine(&mut p));
}

#[test]
fn the_requests_the_kernel_learned_to_take_are_taken() {
    // mpg123: half a second at 44.1 kHz, periods of 125 ms.
    let mut p = any();
    pin(&mut p, IV_RATE, 44_100);
    pin(&mut p, IV_BUFFER_SIZE, 22_050);
    pin(&mut p, IV_PERIOD_TIME, 125_000);
    assert!(refine(&mut p));
    // Two periods and the smallest buffer.
    let mut p = any();
    pin(&mut p, IV_PERIODS, 2);
    pin(&mut p, IV_BUFFER_SIZE, 512);
    assert!(refine(&mut p));
    let (lo, hi) = iv(&p, IV_PERIOD_SIZE);
    assert!(lo <= 256 && 256 <= hi);
    // Half a second at 11.025 kHz by its time.
    let mut p = any();
    pin(&mut p, IV_RATE, 11_025);
    pin(&mut p, IV_BUFFER_TIME, 500_000);
    assert!(refine(&mut p));
    // A period whose size and time disagree is recovered, keeping the size.
    let mut p = any();
    pin(&mut p, IV_RATE, 48_000);
    pin(&mut p, IV_PERIOD_SIZE, 1024);
    pin(&mut p, IV_PERIOD_TIME, 10_000);
    assert!(!refine(&mut p.clone()));
    let c = choose(&mut p).unwrap();
    assert_eq!(c.period, 1024);
    assert_eq!(iv(&p, IV_PERIOD_SIZE), (1024, 1024));
}

#[test]
fn hw_params_hands_back_one_coherent_value_each_and_wipes_the_ring() {
    let mut c = Card::new();
    let p = c.setup(|p| {
        pin(p, IV_PERIOD_SIZE, 1024);
        pin(p, IV_PERIODS, 4);
    });
    assert_eq!(iv(&p, IV_BUFFER_SIZE), (4096, 4096));
    assert_eq!(iv(&p, IV_PERIOD_BYTES), (4096, 4096));
    assert_eq!(iv(&p, IV_PERIOD_TIME), (21333, 21333));
    assert_eq!(
        (c.pcm.buffer_size, c.pcm.period_size, c.s.rate),
        (4096, 1024, 48000)
    );
    assert_eq!(c.pcm.state, STATE_PREPARED);
    // Left open, the buffer is the deepest the ring holds.
    let mut c = Card::new();
    c.setup(|_| {});
    assert!(c.pcm.buffer_size <= RING_FRAMES && c.pcm.buffer_size > RING_FRAMES / 2);
}

#[test]
fn a_write_starts_the_stream_at_the_start_threshold_and_the_pointers_follow_it() {
    let mut c = Card::new();
    c.setup(|p| pin(p, IV_PERIOD_SIZE, 1024));
    let mut sw: SndPcmSwParams = zeroed();
    sw.avail_min = 1024;
    sw.start_threshold = 2048;
    sw.stop_threshold = c.pcm.buffer_size;
    let sw = c.call(0x13, &sw).unwrap();
    assert_eq!(sw.boundary, c.pcm.boundary);
    assert_eq!(c.writei(1024, 100, false), Ok(1024));
    assert!(!c.s.running(), "below the threshold it waits");
    assert_eq!(c.writei(1024, 100, false), Ok(1024));
    assert!(c.s.running());
    assert_eq!(c.pcm.state, STATE_RUNNING);
    // alsa-lib learns the pointer the write moved, and the hardware's.
    let sp = c.sync(SYNC_PTR_APPL | SYNC_PTR_AVAIL_MIN, 0);
    assert_eq!(sp.control.appl_ptr, 2048);
    assert_eq!(sp.status.hw_ptr, 0);
    c.play_to(LEAD + 1000 * 4);
    let sp = c.sync(SYNC_PTR_APPL | SYNC_PTR_AVAIL_MIN, 0);
    assert_eq!(sp.status.hw_ptr, 1000);
    assert_eq!(sp.status.state, STATE_RUNNING);
    let st: SndPcmStatus = c.call(0x20, &zeroed()).unwrap();
    assert_eq!(st.avail, c.pcm.buffer_size - 1048);
    assert_eq!(st.delay, 1048);
    // And the samples are in the ring as they were written.
    assert_eq!(&c.s.out.mem[LEAD + 4000..LEAD + 4004], &[100, 0, 100, 0]);
}

#[test]
fn a_full_buffer_takes_some_from_one_that_does_not_wait_and_all_or_none_from_one_that_does() {
    // As with `ualsa.full_write=off`: one round, all or nothing.
    let mut c = Card::new();
    c.pcm.wake_at_avail_min = false;
    c.setup(|p| {
        pin(p, IV_PERIOD_SIZE, 1024);
        pin(p, IV_PERIODS, 4);
    });
    assert_eq!(c.writei(3000, 1, false), Ok(3000));
    assert_eq!(c.writei(3000, 1, false), Ok(1096), "what fits");
    assert_eq!(c.writei(1, 1, false), Err(EAGAIN));
    c.play_to(LEAD + 2000 * 4);
    // 2000 free: a waiting write of 3000 waits for all of them.
    assert_eq!(c.writei(3000, 1, true), Err(EAGAIN));
    assert_eq!(c.pcm.wants, Some(3000));
    c.play_to(LEAD + 2900 * 4);
    assert_eq!(c.pcm.wants, Some(3000), "not yet");
    c.play_to(LEAD + 3100 * 4);
    assert_eq!(c.pcm.wants, None, "told: the kernel asks again");
    assert_eq!(c.writei(3000, 1, true), Ok(3000));
    // One longer than the buffer goes a buffer at a time.
    c.bare(0x43).unwrap();
    c.bare(0x40).unwrap();
    assert_eq!(c.writei(10_000, 1, true), Ok(4096));
}

#[test]
fn waiting_write_is_ready_at_avail_min_not_full_buffer() {
    let mut c = Card::new();
    c.setup(|p| {
        pin(p, IV_PERIOD_SIZE, 1024);
        pin(p, IV_PERIODS, 8);
    });
    assert_eq!(c.pcm.buffer_size, 8192);
    assert_eq!(c.pcm.avail_min, 1024);
    // A writer of whole buffers: the first goes in whole.
    assert_eq!(c.writei(8192, 1, true), Ok(8192));
    assert_eq!(c.writei(8192, 1, true), Err(EAGAIN));
    // Linux's `wait_for_avail` wakes it at `min(size, avail_min)`.
    assert_eq!(c.pcm.wants, Some(1024));
    c.play_to(LEAD + 1000 * 4);
    assert_eq!(c.pcm.wants, Some(1024), "not yet");
    c.play_to(LEAD + 2000 * 4);
    assert_eq!(c.pcm.wants, None, "told: the kernel asks again");
    // 2000 free: it takes them, and the kernel asks again for the rest.
    assert_eq!(c.writei(8192, 1, true), Ok(2000));
    // What is left of a write shorter than `avail_min` is all it waits for.
    assert_eq!(c.writei(500, 1, true), Err(EAGAIN));
    assert_eq!(c.pcm.wants, Some(500));
}

#[test]
fn an_avail_min_past_the_buffer_waits_for_a_buffer_at_most() {
    let mut c = Card::new();
    c.setup(|p| {
        pin(p, IV_PERIOD_SIZE, 1024);
        pin(p, IV_PERIODS, 4);
    });
    c.pcm.avail_min = 1 << 20;
    assert_eq!(c.writei(10_000, 1, true), Ok(4096));
    assert_eq!(c.writei(10_000, 1, true), Err(EAGAIN));
    assert_eq!(c.pcm.wants, Some(4096));
}

#[test]
fn the_boot_line_turns_the_full_write_off_and_only_off() {
    assert!(full_write(""));
    assert!(full_write("LOG=error:ROOT=/dev/sda2\n"));
    assert!(full_write("ualsa.full_write=on"));
    assert!(full_write("ualsa.full_write"));
    assert!(full_write("ualsa.full_write=banana"));
    assert!(!full_write("LOG=error:ualsa.full_write=off:TERM=xterm\n"));
    assert!(!full_write("ualsa.full_write=0"));
    assert!(!full_write("ualsa.full_write=OFF ROOT=/dev/sda2"));
    // The first of a key counts, as the kernel reads it.
    assert!(full_write("ualsa.full_write=1:ualsa.full_write=0"));
    // Another key that merely contains it is not it.
    assert!(full_write("xualsa.full_write=0"));
    // And a fresh open keeps what the boot said.
    let mut c = Card::new();
    c.pcm.wake_at_avail_min = false;
    c.pcm.release(&mut c.s, 1);
    c.pcm.open(&mut c.s).unwrap();
    assert!(!c.pcm.wake_at_avail_min);
}

#[test]
fn a_stream_that_runs_dry_is_an_underrun_that_prepare_recovers() {
    let mut c = Card::new();
    c.setup(|p| pin(p, IV_PERIOD_SIZE, 1024));
    c.writei(1024, 5, false).unwrap();
    assert_eq!(c.pcm.state, STATE_RUNNING);
    c.play_to(LEAD + 1024 * 4);
    assert_eq!(c.pcm.state, STATE_XRUN);
    assert!(!c.s.running());
    assert_eq!(c.writei(64, 5, false), Err(EPIPE));
    assert_eq!(c.pcm.readiness(&mut c.s), POLLOUT | POLLERR);
    let mut d = [0u8; 8];
    assert_eq!(
        c.pcm
            .control(&mut c.s, cmd::<i64>(b'A', 0x21), &mut d, false),
        Err(EPIPE)
    );
    c.bare(0x40).unwrap();
    assert_eq!(c.writei(64, 5, false), Ok(64));
    assert_eq!(c.pcm.state, STATE_RUNNING);
}

#[test]
fn a_free_running_stream_plays_silence_when_starved() {
    let mut c = Card::new();
    c.setup(|p| pin(p, IV_PERIOD_SIZE, 1024));
    let mut sw: SndPcmSwParams = zeroed();
    sw.avail_min = 1;
    sw.start_threshold = c.pcm.boundary;
    sw.stop_threshold = c.pcm.boundary;
    c.call(0x13, &sw).unwrap();
    // Pulse's sink: START with nothing queued is taken.
    c.bare(0x42).unwrap();
    assert_eq!(c.pcm.state, STATE_RUNNING);
    c.play_to(LEAD + 8000);
    assert_eq!(c.pcm.state, STATE_RUNNING);
    assert_eq!(c.writei(256, 3, false), Ok(256));
}

#[test]
fn a_drain_waits_until_what_is_queued_has_played() {
    let mut c = Card::new();
    c.setup(|p| pin(p, IV_PERIOD_SIZE, 1024));
    c.writei(2048, 7, false).unwrap();
    let mut none = [0u8; 0];
    let drain = cmd::<()>(b'A', 0x44) & !(3 << 30);
    assert_eq!(c.pcm.control(&mut c.s, drain, &mut none, true), Err(EAGAIN));
    assert_eq!(c.pcm.state, STATE_DRAINING);
    c.play_to(LEAD + 1000 * 4);
    assert_eq!(c.pcm.control(&mut c.s, drain, &mut none, true), Err(EAGAIN));
    c.play_to(LEAD + 2048 * 4);
    assert_eq!(c.pcm.state, STATE_SETUP, "done once played, by the tick");
    assert!(!c.pcm.drain_waits, "and the waiting open told");
    assert_eq!(c.pcm.control(&mut c.s, drain, &mut none, true), Ok((0, 0)));
    // A drain with nothing playing is done at once.
    c.bare(0x40).unwrap();
    assert_eq!(c.pcm.control(&mut c.s, drain, &mut none, false), Ok((0, 0)));
}

#[test]
fn a_pause_keeps_the_stream_where_it_was() {
    let mut c = Card::new();
    c.setup(|p| pin(p, IV_PERIOD_SIZE, 1024));
    c.writei(2048, 1, false).unwrap();
    c.play_to(LEAD + 400);
    assert_eq!(c.call(0x45, &1i32), Ok(1));
    assert_eq!(c.pcm.state, STATE_PAUSED);
    assert!(c.s.paused());
    assert_eq!(c.writei(64, 1, false), Ok(64), "a paused stream takes data");
    assert_eq!(c.call(0x45, &0i32), Ok(0));
    assert_eq!(
        (c.pcm.state, c.s.out.runs, c.s.out.resumes),
        (STATE_RUNNING, 1, 1)
    );
    assert_eq!(c.call(0x45, &0i32), Err(EBADFD));
}

#[test]
fn the_states_linux_refuses_are_refused() {
    let mut c = Card::new();
    assert_eq!(c.writei(64, 1, false), Err(EBADFD), "no hw_params yet");
    assert_eq!(c.bare(0x40), Err(EBADFD));
    assert_eq!(
        c.call(0x13, &zeroed::<SndPcmSwParams>()).err(),
        Some(EBADFD)
    );
    c.setup(|_| {});
    assert_eq!(c.bare(0x42), Err(EPIPE), "nothing to start");
    c.writei(64, 1, false).unwrap();
    assert_eq!(c.bare(0x40), Err(EBUSY), "running");
    assert_eq!(c.call(0x11, &any()).err(), Some(EBADFD));
    c.bare(0x43).unwrap();
    assert_eq!(c.pcm.state, STATE_SETUP);
    assert!(!c.s.running());
}

#[test]
fn one_open_plays_of_the_pcm_and_dsp() {
    let mut c = Card::new();
    let mut dsp = Dsp::new(clock);
    assert_eq!(dsp.open(&mut c.s), Err(EBUSY));
    assert_eq!(c.pcm.open(&mut c.s), Err(EBUSY));
    c.setup(|_| {});
    c.writei(64, 1, false).unwrap();
    c.pcm.release(&mut c.s, 1);
    assert!(!c.s.running(), "closing drops it");
    assert!(dsp.open(&mut c.s).is_ok());
    assert_eq!(c.pcm.open(&mut c.s), Err(EBUSY));
}

#[test]
fn the_control_lists_its_two_elements_and_sets_the_cards_volume() {
    let mut s = Stream::new(Fake::new());
    let mut ctl = Ctl::default();
    let mut b = vec![0u8; 376];
    ctl.control(&mut s, cmd::<SndCtlCardInfo>(b'U', 0x01), &mut b)
        .unwrap();
    let info: SndCtlCardInfo = get(&b).unwrap();
    assert_eq!(&info.driver[..11], b"eclipse-hda");
    // The list: how many, then where they go.
    let mut list: SndCtlElemList = zeroed();
    let mut b = vec![0u8; 80];
    put(&mut b, &list).unwrap();
    ctl.control(&mut s, cmd::<SndCtlElemList>(b'U', 0x10), &mut b)
        .unwrap();
    assert_eq!(get::<SndCtlElemList>(&b).unwrap().count, 2);
    list.space = 8;
    list.pids = 0x5000;
    put(&mut b, &list).unwrap();
    let iov = ctl.list_fetch(0x9000, &b).unwrap().unwrap();
    assert_eq!(iov.outs, vec![(0x9000, 80), (0x5000, 128)]);
    let mut out = vec![0u8; 80 + 128];
    assert_eq!(ctl.list(&b, &mut out), Ok((0, 208)));
    let back: SndCtlElemList = get(&out).unwrap();
    assert_eq!((back.used, back.count), (2, 2));
    let second: SndCtlElemId = get(&out[80 + 64..]).unwrap();
    assert_eq!(&second.name[..22], b"Master Playback Switch");
    // The volume is the stream's.
    let mut val: SndCtlElemValue = zeroed();
    val.id = elem_id(Elem::Volume);
    val.values = [40, 60];
    let mut b = vec![0u8; core::mem::size_of::<SndCtlElemValue>()];
    put(&mut b, &val).unwrap();
    ctl.control(&mut s, cmd::<SndCtlElemValue>(b'U', 0x13), &mut b)
        .unwrap();
    assert_eq!((s.gain.left, s.gain.right), (40, 60));
    val.id = elem_id(Elem::Switch);
    val.values = [0, 1];
    put(&mut b, &val).unwrap();
    ctl.control(&mut s, cmd::<SndCtlElemValue>(b'U', 0x13), &mut b)
        .unwrap();
    assert!(s.gain.mute_left && !s.gain.mute_right);
    ctl.control(&mut s, cmd::<SndCtlElemValue>(b'U', 0x12), &mut b)
        .unwrap();
    assert_eq!(get::<SndCtlElemValue>(&b).unwrap().values, [0, 1]);
    // No capture.
    let mut pi: SndPcmInfo = zeroed();
    pi.stream = 1;
    let mut b = vec![0u8; 288];
    put(&mut b, &pi).unwrap();
    assert_eq!(
        ctl.control(&mut s, cmd::<SndPcmInfo>(b'U', 0x31), &mut b),
        Err(ENOENT)
    );
    // No device 1, nor a stream that is neither way.
    for (device, stream, e) in [(1, 0, ENXIO), (0, 2, EINVAL)] {
        pi.device = device;
        pi.stream = stream;
        put(&mut b, &pi).unwrap();
        assert_eq!(
            ctl.control(&mut s, cmd::<SndPcmInfo>(b'U', 0x31), &mut b),
            Err(e)
        );
    }
    // Playback, named as the card is.
    ctl.name = NAME_NVIDIA_HDMI;
    let pi: SndPcmInfo = zeroed();
    put(&mut b, &pi).unwrap();
    ctl.control(&mut s, cmd::<SndPcmInfo>(b'U', 0x31), &mut b)
        .unwrap();
    let got: SndPcmInfo = get(&b).unwrap();
    assert!(got.name.starts_with(NAME_NVIDIA_HDMI.as_bytes()));
}

/// The setup the kernel keeps of an open, as it keeps it
/// (`linux-object`'s `Open::keep`): the latest of each command the node
/// [`pcm_keeps`], last, with what came back of it.
#[derive(Default)]
struct Kept(Vec<(u32, Vec<u8>)>);

impl Kept {
    fn call(&mut self, c: &mut Card, cmd: u32, mut b: Vec<u8>) -> Result<Vec<u8>, i32> {
        c.pcm.control(&mut c.s, cmd, &mut b, false)?;
        if pcm_keeps(cmd) {
            self.0.retain(|(k, _)| *k != cmd);
            self.0.push((cmd, b.clone()));
        }
        Ok(b)
    }

    /// What the kernel tells the next driver's open.
    fn replay(&self, c: &mut Card) {
        for (cmd, b) in &self.0 {
            let mut b = b.clone();
            c.pcm.control(&mut c.s, *cmd, &mut b, false).unwrap();
        }
    }
}

fn bytes<T: Copy>(v: &T) -> Vec<u8> {
    let mut b = vec![0u8; core::mem::size_of::<T>()];
    put(&mut b, v).unwrap();
    b
}

#[test]
fn the_next_driver_told_the_kept_setup_has_the_stream_set_up_and_prepared() {
    let mut k = Kept::default();
    let mut c = Card::new();
    let bare = |nr: u32| ((b'A' as u32) << 8) | nr;
    k.call(&mut c, bare(0x04), vec![]).unwrap();
    let mut p = any();
    pin(&mut p, IV_RATE, 44100);
    pin(&mut p, IV_PERIOD_SIZE, 1024);
    k.call(&mut c, cmd::<SndPcmHwParams>(b'A', 0x11), bytes(&p))
        .unwrap();
    let mut sw: SndPcmSwParams = zeroed();
    sw.avail_min = 1024;
    sw.start_threshold = 2048;
    sw.stop_threshold = c.pcm.buffer_size;
    k.call(&mut c, cmd::<SndPcmSwParams>(b'A', 0x13), bytes(&sw))
        .unwrap();
    k.call(&mut c, bare(0x40), vec![]).unwrap();
    // It ran, was dropped and prepared again: what is kept is the latest
    // prepare, after the drop.
    assert_eq!(c.writei(4096, 7, false), Ok(4096));
    assert_eq!(c.pcm.state, STATE_RUNNING);
    k.call(&mut c, bare(0x43), vec![]).unwrap();
    k.call(&mut c, bare(0x40), vec![]).unwrap();
    // Asked, not set up: not kept.
    k.call(
        &mut c,
        cmd::<SndPcmStatus>(b'A', 0x20),
        bytes(&zeroed::<SndPcmStatus>()),
    )
    .unwrap();
    let kept: Vec<u32> = k.0.iter().map(|(cmd, _)| cmd & 0xff).collect();
    assert_eq!(kept, [0x04, 0x11, 0x13, 0x43, 0x40]);
    let (buffer, period, rate) = (c.pcm.buffer_size, c.pcm.period_size, c.pcm.rate);

    // The driver dies; the next one is told what was kept.
    let mut next = Card::new();
    k.replay(&mut next);
    assert_eq!(next.pcm.state, STATE_PREPARED);
    assert_eq!(
        (next.pcm.buffer_size, next.pcm.period_size, next.pcm.rate),
        (buffer, period, rate)
    );
    // The program writes on, and the stream starts at its threshold.
    assert_eq!(next.writei(1024, 7, false), Ok(1024));
    assert!(!next.s.running());
    assert_eq!(next.writei(1024, 7, false), Ok(1024));
    assert_eq!(next.pcm.state, STATE_RUNNING);
}

/// PulseAudio's sink: free-running, started by its first write.
fn pulse_like(c: &mut Card) {
    c.setup(|p| pin(p, IV_PERIOD_SIZE, 1024));
    let mut sw: SndPcmSwParams = zeroed();
    sw.avail_min = 1;
    sw.start_threshold = 1;
    sw.stop_threshold = c.pcm.boundary;
    c.call(0x13, &sw).unwrap();
}

#[test]
fn a_free_running_stream_that_ran_dry_catches_up_with_the_clock() {
    let mut c = Card::new();
    pulse_like(&mut c);
    assert_eq!(c.writei(1024, 1, false), Ok(1024));
    assert_eq!(c.pcm.state, STATE_RUNNING);
    // All of it played, and 1000 frames of silence after it.
    c.play_to(LEAD + 1024 * 4 + 1000 * 4);
    assert_eq!(c.pcm.state, STATE_RUNNING);
    // The writer comes late: the first 1000 frames it gives are the time
    // it lost, taken and not played; the rest play, a LEAD after the
    // controller, which the next write makes up for.
    assert_eq!(c.writei(2000, 2, false), Ok(2000));
    assert_eq!(c.s.queued_samples(), 1000 * 4);
    let lead = LEAD as u64 / 4;
    assert_eq!(
        c.pcm.stats,
        Stats {
            dry_runs: 1,
            dry_frames: 1000 + lead,
            skipped_frames: 1000,
            ..Stats::default()
        }
    );
    assert_eq!(c.pcm.hw_ptr(&c.s), 3024 - 1000);
    assert_eq!(c.writei(600, 3, false), Ok(600));
    assert_eq!(c.s.queued_samples(), (1000 + 600 - lead as usize) * 4);
    assert_eq!(c.pcm.stats.skipped_frames, 1000 + lead);
    // Played in time from here on: nothing more is taken.
    assert_eq!(c.writei(64, 4, false), Ok(64));
    assert_eq!(c.pcm.stats.skipped_frames, 1000 + lead);
}

#[test]
fn without_catchup_a_dry_stream_plays_everything_late() {
    let mut c = Card::new();
    c.pcm.catch_up = false;
    pulse_like(&mut c);
    c.writei(1024, 1, false).unwrap();
    c.play_to(LEAD + 1024 * 4 + 1000 * 4);
    assert_eq!(c.writei(2000, 2, false), Ok(2000));
    assert_eq!(c.s.queued_samples(), 2000 * 4);
    assert_eq!(c.pcm.stats, Stats::default());
}

#[test]
fn a_stream_with_a_stop_threshold_does_not_skip() {
    let mut c = Card::new();
    c.setup(|p| pin(p, IV_PERIOD_SIZE, 1024));
    c.writei(1024, 1, false).unwrap();
    // Ran dry: an underrun, as before, and nothing skipped after PREPARE.
    c.play_to(LEAD + 1024 * 4 + 1000 * 4);
    assert_eq!(c.pcm.state, STATE_XRUN);
    c.bare(0x40).unwrap();
    assert_eq!(c.writei(512, 2, false), Ok(512));
    assert_eq!(c.s.queued_samples(), 512 * 4);
    assert_eq!(c.pcm.stats.skipped_frames, 0);
}

#[test]
fn the_pointers_are_where_the_controller_is_not_where_the_last_tick_saw_it() {
    let mut c = Card::new();
    pulse_like(&mut c);
    c.writei(2048, 1, false).unwrap();
    // The controller played 1000 frames and no tick has looked.
    c.s.out.pos = LEAD + 1000 * 4;
    let sp = c.sync(SYNC_PTR_APPL, 0);
    assert_eq!(sp.status.hw_ptr, 1000);
    let st = c.call(0x20, &zeroed::<SndPcmStatus>()).unwrap();
    assert_eq!(st.hw_ptr, 1000);
}

#[test]
fn a_rewind_leaves_what_the_controller_may_have_fetched() {
    let mut c = Card::new();
    pulse_like(&mut c);
    c.writei(2048, 1, false).unwrap();
    c.s.out.pos = LEAD + 1000 * 4;
    // A tick behind, PulseAudio asks for everything it wrote back.
    let back = c.call(0x46, &2048u64).unwrap();
    let lead = LEAD as u64 / 4;
    assert_eq!(
        back,
        2048 - 1000 - lead,
        "not what played, nor the LEAD past it"
    );
    assert_eq!(c.pcm.appl_ptr, 1000 + lead);
    assert_eq!(c.pcm.hw_ptr(&c.s), 1000);
    assert_eq!(
        (
            c.pcm.stats.rewinds,
            c.pcm.stats.rewind_asked,
            c.pcm.stats.rewound
        ),
        (1, 2048, back)
    );
}

#[test]
fn a_forward_moves_the_application_pointer_and_keeps_what_is_queued() {
    let mut c = Card::new();
    c.setup(|p| {
        pin(p, IV_PERIOD_SIZE, 1024);
        pin(p, IV_BUFFER_SIZE, 4096);
    });
    c.writei(1000, 7, false).unwrap();
    assert_eq!(c.pcm.appl_ptr, 1000);
    let moved = c.call(0x49, &100_000u64).unwrap();
    assert_eq!(moved, 4096 - 1000, "no further than the room");
    assert_eq!(c.pcm.appl_ptr, 4096);
    assert_eq!(c.pcm.hw_ptr(&c.s), 0);
    // The samples written still play, the silence after them.
    let at = LEAD;
    assert_eq!(&c.s.out.mem[at..at + 2], &7i16.to_le_bytes());
    assert_eq!(
        &c.s.out.mem[at + 999 * 4..at + 999 * 4 + 2],
        &7i16.to_le_bytes()
    );
    assert!(c.s.out.mem[at + 1000 * 4..at + 4096 * 4]
        .iter()
        .all(|b| *b == 0));
    assert_eq!(
        c.call(0x49, &1u64).unwrap(),
        0,
        "a full buffer moves nowhere"
    );
    c.bare(0x43).unwrap();
    assert_eq!(c.call(0x49, &1u64), Err(EBADFD));
}

#[test]
fn a_drain_of_a_paused_stream_resumes_it_and_plays_what_is_queued() {
    let mut c = Card::new();
    c.setup(|p| {
        pin(p, IV_PERIOD_SIZE, 1024);
        pin(p, IV_BUFFER_SIZE, 4096);
    });
    c.writei(1000, 7, false).unwrap();
    c.call(0x45, &1i32).unwrap();
    assert_eq!(c.pcm.state, STATE_PAUSED);
    assert_eq!(c.bare(0x44), Err(EAGAIN));
    assert_eq!(c.pcm.state, STATE_DRAINING);
    assert!(c.s.running());
    assert_eq!(c.s.queued_samples(), 4000, "nothing was thrown away");
    c.play_to(LEAD + 4000);
    assert_eq!(c.pcm.state, STATE_SETUP);
}

#[test]
fn a_rewind_of_any_count_takes_back_what_there_is() {
    let mut c = Card::new();
    c.setup(|p| {
        pin(p, IV_PERIOD_SIZE, 1024);
        pin(p, IV_BUFFER_SIZE, 4096);
    });
    c.writei(1000, 7, false).unwrap();
    c.call(0x45, &1i32).unwrap();
    // 2^62 + 5 frames: four bytes a frame wrapped to 20 bytes, 5 frames.
    let back = c.call(0x46, &((1u64 << 62) + 5)).unwrap();
    assert_eq!(back, 1000);
    assert_eq!(c.pcm.appl_ptr, 0);
}

#[test]
fn a_paused_stream_with_no_room_is_not_an_underrun() {
    let mut c = Card::new();
    c.setup(|p| {
        pin(p, IV_PERIOD_SIZE, 1024);
        pin(p, IV_BUFFER_SIZE, 4096);
    });
    assert_eq!(c.writei(4096, 7, false), Ok(4096));
    c.call(0x45, &1i32).unwrap();
    // Paused far longer than a buffer, writing all along.
    for _ in 0..20 {
        assert_eq!(c.writei(1024, 7, false), Err(EAGAIN));
        NOW.fetch_add(100_000_000, Ordering::Relaxed);
    }
    assert_eq!(c.writei(1024, 7, false), Err(EAGAIN));
    assert_eq!(c.pcm.state, STATE_PAUSED);
    c.call(0x45, &0i32).unwrap();
    assert_eq!(c.pcm.state, STATE_RUNNING);
    assert_eq!(c.s.queued_samples(), 4096 * 4, "what was queued plays");
}

#[test]
fn the_boot_line_turns_the_catchup_off_and_only_off() {
    assert!(catch_up(""));
    assert!(catch_up("ualsa.catchup=1"));
    assert!(!catch_up("quiet ualsa.catchup=off"));
    assert!(!catch_up("ualsa.catchup=0:LOG=warn"));
}

#[test]
fn the_boot_line_turns_lean_off_and_only_off() {
    assert!(lean::lean(""));
    assert!(lean::lean("ualsa.lean=banana"));
    assert!(lean::lean("ualsa.lean"));
    assert!(lean::lean("LOG=warn:ualsa.lean=1"));
    assert!(lean::lean("quiet ualsa.lean=on"));
    assert!(!lean::lean("ualsa.lean=off"));
    assert!(!lean::lean("ualsa.lean=0:ualsa.lean=1"));
}

/// A page in plain memory, as the kernel would read it.
fn lean_page() -> (&'static [AtomicU64; lean::WORDS], lean::LeanPage) {
    let words: &'static [AtomicU64; lean::WORDS] =
        Box::leak(Box::new(core::array::from_fn(|_| AtomicU64::new(0))));
    (words, lean::LeanPage::new(words, 77))
}

#[test]
fn the_page_says_what_a_sync_ptr_would_say_and_is_whole_between_writes() {
    let mut c = Card::new();
    let (words, page) = lean_page();
    c.pcm.page = Some(page);
    pulse_like(&mut c);
    c.writei(2048, 1, false).unwrap();
    c.s.out.pos = LEAD + 1000 * 4;
    c.pcm.publish(&mut c.s);
    let w = |i: usize| words[i].load(Ordering::Relaxed);
    let sp = c.sync(SYNC_PTR_APPL | SYNC_PTR_AVAIL_MIN, 0);
    assert_eq!(w(lean::W_SEQ) % 2, 0, "even: not being written");
    assert!(w(lean::W_SEQ) > 0);
    assert_eq!(w(lean::W_OPEN) as u32, lean::LEAN_MAGIC);
    assert_eq!((w(lean::W_OPEN) >> 32) as u32, c.pcm.open.unwrap());
    assert_eq!(w(lean::W_STATE) as i32, sp.status.state);
    assert_eq!(w(lean::W_HW_PTR), sp.status.hw_ptr);
    assert_eq!(w(lean::W_HW_PTR), 1000);
    assert_eq!(w(lean::W_APPL_PTR), sp.control.appl_ptr);
    assert_eq!(w(lean::W_AVAIL_MIN), sp.control.avail_min);
    assert_eq!(w(lean::W_TSTAMP), clock());
    // A new open keeps the page: it is the driver's, not the open's.
    let fh = c.pcm.open.unwrap();
    c.pcm.release(&mut c.s, fh);
    assert!(c.pcm.page.is_some());
    c.pcm.publish(&mut c.s);
    assert_eq!(w(lean::W_OPEN) >> 32, 0, "no open: the kernel asks");
}

#[test]
fn the_mmap_gives_the_page_to_its_open_only() {
    let mut c = Card::new();
    let fh = c.pcm.open.unwrap();
    let asked = |c: &mut Card, fh: u32, offset: u64| c.pcm.lean_map(fh, offset);
    assert_eq!(
        asked(&mut c, fh, lean::LEAN_OFFSET),
        Err(crate::served::ENODEV)
    );
    c.pcm.page = Some(lean_page().1);
    assert_eq!(asked(&mut c, fh, lean::LEAN_OFFSET), Ok((77, 0)));
    assert_eq!(
        asked(&mut c, fh + 1, lean::LEAN_OFFSET),
        Err(crate::served::ENODEV)
    );
    // Linux's own offsets (status, control) stay unmapped: alsa-lib reads
    // the pointers with SYNC_PTR, which the kernel answers.
    assert_eq!(asked(&mut c, fh, 0x8000_0000), Err(crate::served::ENODEV));
}

#[test]
fn the_follower_sleeps_until_the_room_a_poller_waits_for_is_there() {
    let mut c = Card::new();
    // Pulse's sink: periods of 3000 frames, avail_min 1.
    c.setup(|p| {
        pin(p, IV_PERIOD_SIZE, 3000);
        pin(p, IV_PERIODS, 4);
    });
    let mut sw: SndPcmSwParams = zeroed();
    sw.avail_min = 1;
    sw.start_threshold = 1;
    sw.stop_threshold = c.pcm.boundary;
    c.call(0x13, &sw).unwrap();
    // Not running: nothing is due.
    assert_eq!(c.pcm.next_event_ns(&c.s), lean::MAX_NS);
    // A full buffer: room for a period in 3000 frames' time, 62.5 ms.
    assert_eq!(c.writei(12000, 1, false), Ok(12000));
    assert_eq!(c.pcm.next_event_ns(&c.s), 62_500_000 + lean::SLACK_NS);
    // 2000 frames played: 1000 to go.
    c.play_to(LEAD + 2000 * 4);
    assert_eq!(c.pcm.next_event_ns(&c.s), 20_833_333 + lean::SLACK_NS);
    // The room is there and was told: free-running, nothing more is due.
    c.play_to(LEAD + 3100 * 4);
    assert_eq!(c.pcm.next_event_ns(&c.s), lean::MAX_NS);
    // Never sooner than the old tick.
    c.writei(105, 1, false).unwrap();
    assert_eq!(c.pcm.next_event_ns(&c.s), lean::MIN_NS);
}

#[test]
fn a_stream_that_stops_when_starved_is_followed_to_its_underrun() {
    let mut c = Card::new();
    c.setup(|p| pin(p, IV_PERIOD_SIZE, 1024));
    // Linux's default stop threshold, the buffer: the room a poller is
    // told of (a period, 1024 frames) comes first, then the underrun.
    c.writei(4800, 1, false).unwrap();
    assert_eq!(c.pcm.state, STATE_RUNNING);
    let room_at = c.pcm.next_event_ns(&c.s);
    c.play_to(LEAD + 4000 * 4);
    // 800 frames left, the room told: the underrun is next, at 800 frames.
    assert_eq!(c.pcm.next_event_ns(&c.s), 16_666_666 + lean::SLACK_NS);
    assert!(room_at <= 100_000_000);
}

/// The follower's tick writes the page before it tells the program there
/// is room: the program's read-only `SYNC_PTR` is answered from the page,
/// and a page a tick old said there was none.
#[test]
fn a_tick_publishes_the_room_it_tells_of() {
    let mut c = Card::new();
    let (words, page) = lean_page();
    c.pcm.page = Some(page);
    pulse_like(&mut c);
    while c.pcm.writable(&c.s) > 0 {
        c.writei(c.pcm.writable(&c.s), 1, false).unwrap();
    }
    assert_eq!(c.pcm.readiness(&mut c.s), 0, "full: nothing to tell");
    let w = |i: usize| words[i].load(Ordering::Relaxed);
    let before = w(lean::W_SEQ);
    // The controller plays 3000 frames: room for a period and more.
    c.s.out.pos = LEAD + 3000 * 4;
    c.pcm.tick(&mut c.s, None);
    assert_eq!(c.pcm.readiness(&mut c.s), POLLOUT);
    assert!(w(lean::W_SEQ) > before, "the tick wrote the page");
    assert_eq!(w(lean::W_HW_PTR), 3000, "with where the controller is now");
    assert_eq!(w(lean::W_HW_PTR), c.pcm.hw_ptr(&c.s));
}

/// HWSYNC and XRUN answer by state as Linux's `do_pcm_hwsync` and
/// `snd_pcm_xrun` do: HWSYNC refuses a stream with no parameters and says
/// an underrun; XRUN takes a running stream there, is a no-op on one
/// already there, and refuses the rest.
#[test]
fn hwsync_and_xrun_answer_by_state_as_linux_does() {
    let mut c = Card::new();
    assert_eq!(c.bare(0x22), Err(EBADFD), "HWSYNC with no hw_params");
    assert_eq!(c.bare(0x48), Err(EBADFD), "XRUN with no hw_params");
    c.setup(|p| pin(p, IV_PERIOD_SIZE, 1024));
    assert_eq!(c.bare(0x22), Ok(()), "HWSYNC of a prepared stream");
    assert_eq!(c.bare(0x48), Err(EBADFD), "XRUN of a prepared stream");
    c.writei(1024, 5, false).unwrap();
    assert_eq!(c.pcm.state, STATE_RUNNING);
    assert_eq!(c.bare(0x22), Ok(()), "HWSYNC of a running stream");
    assert_eq!(c.bare(0x48), Ok(()));
    assert_eq!(c.pcm.state, STATE_XRUN);
    assert_eq!(c.bare(0x48), Ok(()), "already there");
    assert_eq!(c.pcm.state, STATE_XRUN);
    assert_eq!(c.bare(0x22), Err(EPIPE), "HWSYNC says the underrun");
}

/// PCM_NEXT_DEVICE walks the card's PCMs as Linux's
/// `snd_pcm_control_ioctl` does: from -1 the first (device 0), from a
/// device the next one past it, and -1 past the last. This card has one.
#[test]
fn the_next_pcm_device_of_the_card_is_0_and_then_none() {
    let mut s = Stream::new(Fake::new());
    let mut ctl = Ctl::default();
    let mut next = |from: i32| {
        let mut b = vec![0u8; 4];
        put(&mut b, &from).unwrap();
        ctl.control(&mut s, cmd::<i32>(b'U', 0x30), &mut b).unwrap();
        get::<i32>(&b).unwrap()
    };
    assert_eq!(next(-1), 0, "the first");
    assert_eq!(next(0), -1, "none after device 0");
    assert_eq!(next(5), -1);
}
