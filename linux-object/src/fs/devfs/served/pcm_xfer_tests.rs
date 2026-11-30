//! A blocking `WRITEI_FRAMES` on a served PCM goes on, round after round,
//! until every frame is in ([`super::pcm_xfer`]), against a server that is
//! a thread and takes at most 100 frames a round, as `udrv-hda` takes at
//! most a slot's worth or the room it has.

extern crate std;

use super::wire::{Iov, Msg, IOCTL_FETCH, MSG, OP_IOCTL_IOV, SLOTS, SLOT_LEN};
use super::*;
use alloc::collections::VecDeque;
use alloc::vec;
use core::convert::TryInto;
use std::sync::Mutex as StdMutex;
use std::thread;
use zircon_object::ZxError;

/// `SNDRV_PCM_IOCTL_WRITEI_FRAMES`: `_IOW('A', 0x50, struct snd_xferi)`.
const WRITEI: u32 = 0x4018_4150;
/// The most a round takes, when the script says nothing.
const CAP: u64 = 100;
/// Bytes of a frame: S16_LE stereo, what `udrv-hda` plays.
const FB: usize = 4;
/// The card the node is: one no other test sets a frame size for.
const CARD: usize = 7;

/// What the server does with the next round.
#[derive(Clone, Copy)]
enum Round {
    /// Take at most this many frames.
    Take(u64),
    /// `EAGAIN`: no room.
    Again,
    /// Take at most [`CAP`], and say this many went in.
    Say(i64),
}

/// What the server saw of a round it took: the frames asked for, the
/// first frame's sample (frame `i` holds `i`), and whether the open waits.
type Seen = (u64, u32, bool);

struct Server {
    node: Arc<ServedNode>,
    seen: Arc<StdMutex<Vec<Seen>>>,
    thread: Option<thread::JoinHandle<ZxError>>,
}

fn send(fifo: &Fifo, m: Msg) {
    fifo.write(MSG, &m.encode(), 1).unwrap();
}

fn server(script: &[Round]) -> Server {
    let (ours, theirs) = Fifo::create(SLOTS * 2, MSG);
    let window = VmObject::new_paged((SLOTS * SLOT_LEN).div_ceil(4096));
    let link = Arc::new(Link::new(ours, window.clone()).unwrap());
    let mut script: VecDeque<Round> = script.iter().copied().collect();
    let seen = Arc::new(StdMutex::new(Vec::new()));
    let log = seen.clone();
    let thread = thread::spawn(move || {
        // What the round being fetched says went in.
        let mut say: Option<i64> = None;
        loop {
            let mut m = [0u8; MSG];
            match theirs.read(MSG, &mut m, 1) {
                Ok(_) => {}
                Err(ZxError::SHOULD_WAIT) => {
                    thread::yield_now();
                    continue;
                }
                Err(e) => return e,
            }
            let req = Msg::decode(&m);
            let slot = (req.reqid as usize & (SLOTS - 1)) * SLOT_LEN;
            let mut reply = Msg {
                op: req.op,
                reqid: req.reqid,
                fh: req.fh,
                ..Msg::default()
            };
            let status: i64 = match req.op {
                OP_OPEN => {
                    reply.fh = 9;
                    reply.a = POLLOUT;
                    0
                }
                OP_RELEASE => continue,
                OP_IOCTL if req.a as u32 == WRITEI => {
                    let mut x = [0u8; 24];
                    window.read(slot, &mut x).unwrap();
                    let buf = u64::from_ne_bytes(x[8..16].try_into().unwrap());
                    let frames = u64::from_ne_bytes(x[16..24].try_into().unwrap());
                    let take = match script.pop_front().unwrap_or(Round::Take(CAP)) {
                        Round::Again => {
                            reply.b = (-11i64) as u64;
                            send(&theirs, reply);
                            continue;
                        }
                        Round::Take(n) => {
                            say = None;
                            n
                        }
                        Round::Say(n) => {
                            say = Some(n);
                            CAP
                        }
                    };
                    let take = take.min(frames);
                    let iov = Iov {
                        ins: vec![(buf, take * FB as u64)],
                        outs: vec![(req.b, 8)],
                    }
                    .encode();
                    window.write(slot, &iov).unwrap();
                    reply.len = iov.len() as u32;
                    reply.a = IOCTL_FETCH;
                    let waits = req.a & wire::IOCTL_WAITS != 0;
                    log.lock().unwrap().push((frames, u32::MAX, waits));
                    0
                }
                OP_IOCTL_IOV if req.a as u32 == WRITEI => {
                    let mut got = vec![0u8; req.len as usize];
                    window.read(slot, &mut got).unwrap();
                    let iov = Iov::decode(&got).unwrap();
                    let at = Iov::len_of(1, 1);
                    let first = u32::from_ne_bytes(got[at..at + 4].try_into().unwrap());
                    if let Some(last) = log.lock().unwrap().last_mut() {
                        last.1 = first;
                    }
                    let n = say.unwrap_or((iov.ins[0].1 / FB as u64) as i64);
                    window.write(slot, &n.to_ne_bytes()).unwrap();
                    reply.len = 8;
                    0
                }
                _ => -22,
            };
            reply.b = status as u64;
            send(&theirs, reply);
        }
    });
    let node = ServedNode::new(
        link,
        &alloc::format!("snd/pcmC{CARD}D0p"),
        rcore_fs::vfs::make_rdev(116, 16),
        0o660,
    );
    Server {
        node,
        seen,
        thread: Some(thread),
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.node.server_left();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// `frames` frames of samples, frame `i` holding `i`.
fn samples(frames: usize) -> Vec<u8> {
    (0..frames as u32).flat_map(|i| i.to_ne_bytes()).collect()
}

/// A `struct snd_xferi` over `buf`: `{result, buf, frames}`.
fn xferi(buf: &[u8]) -> [u64; 3] {
    [0, buf.as_ptr() as u64, (buf.len() / FB) as u64]
}

/// The program's blocking write of `x`, with a wait that answers `wait`
/// each time the server had no room. How many times it waited.
fn write_blocking(
    open: &ServedOpen,
    x: &mut [u64; 3],
    wait: LxResult<()>,
) -> (LxResult<usize>, usize) {
    let waits = core::cell::Cell::new(0);
    let r = async_std::task::block_on(open.writei_rounds(
        WRITEI,
        x.as_mut_ptr() as usize,
        FB,
        |_, _| {
            waits.set(waits.get() + 1);
            core::future::ready(wait)
        },
    ));
    (r, waits.get())
}

#[test]
fn blocking_writei_transfers_every_frame() {
    let srv = server(&[]);
    let open = srv.node.open_client(2).unwrap();
    let open = open.downcast_ref::<ServedOpen>().unwrap();
    let data = samples(250);
    let mut x = xferi(&data);
    let before = x;
    let (r, waited) = write_blocking(open, &mut x, Ok(()));
    assert_eq!(r, Ok(0));
    assert_eq!(waited, 0);
    assert_eq!(x[0] as i64, 250, "every frame went in");
    assert_eq!(
        &x[1..],
        &before[1..],
        "the program's buf and frames are its own"
    );
    // Three rounds, each where the last stopped, each said to wait.
    assert_eq!(
        *srv.seen.lock().unwrap(),
        vec![(250, 0, true), (150, 100, true), (50, 200, true)]
    );
}

#[test]
fn blocking_writei_waits_for_room_and_goes_on() {
    let srv = server(&[Round::Take(CAP), Round::Again, Round::Again]);
    let open = srv.node.open_client(2).unwrap();
    let open = open.downcast_ref::<ServedOpen>().unwrap();
    let data = samples(250);
    let mut x = xferi(&data);
    let (r, waited) = write_blocking(open, &mut x, Ok(()));
    assert_eq!((r, waited), (Ok(0), 2));
    assert_eq!(x[0] as i64, 250);
}

#[test]
fn blocking_writei_signal_after_partial_returns_count() {
    let srv = server(&[Round::Take(CAP), Round::Again]);
    let open = srv.node.open_client(2).unwrap();
    let open = open.downcast_ref::<ServedOpen>().unwrap();
    let data = samples(250);
    let mut x = xferi(&data);
    // Linux's `__snd_pcm_lib_xfer`: `xfer > 0 ? xfer : err`.
    let (r, waited) = write_blocking(open, &mut x, Err(LxError::EINTR));
    assert_eq!((r, waited), (Ok(0), 1));
    assert_eq!(x[0] as i64, 100);
}

#[test]
fn blocking_writei_signal_before_any_frame_is_eintr() {
    let srv = server(&[Round::Again]);
    let open = srv.node.open_client(2).unwrap();
    let open = open.downcast_ref::<ServedOpen>().unwrap();
    let data = samples(250);
    let mut x = xferi(&data);
    let (r, _) = write_blocking(open, &mut x, Err(LxError::EINTR));
    assert_eq!(r, Err(LxError::EINTR));
    assert_eq!(x[0], 0);
}

#[test]
fn a_server_that_says_more_than_was_left_is_held_to_it_and_zero_stops() {
    // 100, then "500" of the 150 left, which counts as all of them.
    let srv = server(&[Round::Take(CAP), Round::Say(500)]);
    let open = srv.node.open_client(2).unwrap();
    let open = open.downcast_ref::<ServedOpen>().unwrap();
    let data = samples(250);
    let mut x = xferi(&data);
    assert_eq!(write_blocking(open, &mut x, Ok(())).0, Ok(0));
    assert_eq!(x[0] as i64, 250);
    assert_eq!(srv.seen.lock().unwrap().len(), 2);
    drop(srv);
    // A round that took nothing and said no error is not asked again.
    let srv = server(&[Round::Take(CAP), Round::Say(0)]);
    let open = srv.node.open_client(2).unwrap();
    let open = open.downcast_ref::<ServedOpen>().unwrap();
    let mut x = xferi(&data);
    assert_eq!(write_blocking(open, &mut x, Ok(())).0, Ok(0));
    assert_eq!(x[0] as i64, 100);
    assert_eq!(srv.seen.lock().unwrap().len(), 2);
}

#[test]
fn nonblocking_writei_stays_partial() {
    let srv = server(&[]);
    let open = srv.node.open_client(2).unwrap();
    let open = open.downcast_ref::<ServedOpen>().unwrap();
    let data = samples(250);
    let mut x = xferi(&data);
    assert_eq!(open.ioctl(WRITEI, x.as_mut_ptr() as usize), Ok(0));
    assert_eq!(x[0] as i64, 100);
    assert_eq!(*srv.seen.lock().unwrap(), vec![(250, 0, false)]);
}

#[test]
fn a_frame_size_not_known_is_one_round_as_before() {
    super::super::snd::SERVED_FRAME_BYTES[CARD].store(0, Ordering::Relaxed);
    let srv = server(&[]);
    let open = srv.node.open_client(2).unwrap();
    let open = open.downcast_ref::<ServedOpen>().unwrap();
    let data = samples(250);
    let mut x = xferi(&data);
    let r = async_std::task::block_on(open.writei_waiting(WRITEI, x.as_mut_ptr() as usize));
    assert_eq!(r, Ok(0));
    assert_eq!(x[0] as i64, 100);
    assert_eq!(srv.seen.lock().unwrap().len(), 1);
}

#[test]
fn hw_params_says_the_frame_size_of_a_served_card() {
    // A card of its own: [`CARD`]'s frame size is the other tests'.
    let card = CARD - 1;
    let name = alloc::format!("snd/pcmC{card}D0p");
    // `struct snd_pcm_hw_params`: flags, 3 masks and 5 reserved ones of 32
    // bytes, then the intervals of 12 bytes from SAMPLE_BITS on.
    let frame_bits = 4 + 8 * 32 + 12;
    let mut p = vec![0u8; 608];
    p[frame_bits..frame_bits + 4].copy_from_slice(&32u32.to_ne_bytes());
    p[frame_bits + 4..frame_bits + 8].copy_from_slice(&32u32.to_ne_bytes());
    super::super::snd::note_served_hw_params(&name, &p);
    assert_eq!(super::super::snd::served_frame_bytes(&name), Some(4));
    // Not one value: not known.
    p[frame_bits..frame_bits + 4].copy_from_slice(&16u32.to_ne_bytes());
    super::super::snd::note_served_hw_params(&name, &p);
    assert_eq!(super::super::snd::served_frame_bytes(&name), None);
    super::super::snd::SERVED_FRAME_BYTES[card].store(0, Ordering::Relaxed);
}
