//! `ualsa.lean`: fewer trips between a program and the PCM, and fewer
//! wakes of the driver, for each block of sound.
//!
//! PulseAudio's sink (`tsched=0 mmap=0`) writes a block every time a client
//! sends it one, and each of those writes was some five requests to this
//! process: a `SYNC_PTR` that asks for the hardware's position, two more
//! that only read back the pointers alsa-lib cannot map here (its
//! `query_status_and_control_data`, after its `avail_update` and after every
//! `WRITEI_FRAMES`), and the write itself in two trips (the request, then
//! the samples it asked for). Meanwhile the thread that follows the stream
//! woke every 5 ms whatever the stream did. In QEMU with PulseAudio 16.1
//! playing, that was some 850 requests and 160 wakes a second of this
//! driver for one stream; on real hardware, two such sinks, 2,300 turns a
//! second.
//!
//! With the word on the boot line:
//!
//! * The PCM's pointers and state are kept in a page ([`LeanPage`]) the
//!   kernel can read, given to it as an `mmap` of [`LEAN_OFFSET`]. The kernel
//!   answers a `SYNC_PTR` that only reads (flags `APPL | AVAIL_MIN`, no
//!   `HWSYNC`) from it, as Linux answers it from the runtime without asking
//!   the hardware: the page is written after every request and every time
//!   the stream is followed, so it says what this process would have said.
//!   A `SYNC_PTR` with `HWSYNC`, or one that sets a pointer, still comes
//!   here.
//! * A `WRITEI_FRAMES` on an open that does not wait comes as one trip, the
//!   samples with it (the kernel sends the ranges [`super::PcmNode`]'s
//!   `fetch` would have asked for).
//! * The stream is followed when something can happen
//!   ([`Pcm::next_event_ns`]): the room a waiting writer or a poller needs
//!   is there, a drain ends, an underrun comes. A request that brings that
//!   moment closer wakes the follower early.
//!
//! The page is this process's: a driver that dies takes it with it, and the
//! kernel asks the next one for its own (it keeps the page by the server's
//! turn). A kernel without the word never maps it; one with it and an older
//! driver gets `ENODEV` for the `mmap`, and asks every `SYNC_PTR` here as
//! before.

use core::sync::atomic::{fence, AtomicU64, Ordering};

use super::{Output, Pcm, Stream, BYTES_PER_FRAME, STATE_DRAINING, STATE_RUNNING};

/// Where the kernel maps the page: past Linux's own `mmap` offsets of a PCM
/// (`SNDRV_PCM_MMAP_OFFSET_DATA` 0, `STATUS` 0x8000_0000, `CONTROL`
/// 0x8100_0000 and their `_NEW` 0x8200_0000, 0x8300_0000), so no program's
/// `mmap` of the PCM ever lands on it by asking Linux's.
pub const LEAN_OFFSET: u64 = 0xec00_0000;

/// What the page says first: written once, so the kernel knows it is one.
pub const LEAN_MAGIC: u32 = 0x4e41_454c; // "LEAN"

/// The page's words, as the kernel reads them (`u64` each, native order).
/// [`W_SEQ`] is odd while the rest is being written.
pub const W_SEQ: usize = 0;
/// [`LEAN_MAGIC`] in the low half, the open's `fh` in the high half (0: no
/// open).
pub const W_OPEN: usize = 1;
/// The PCM's state (`SNDRV_PCM_STATE_*`).
pub const W_STATE: usize = 2;
pub const W_HW_PTR: usize = 3;
pub const W_APPL_PTR: usize = 4;
pub const W_AVAIL_MIN: usize = 5;
/// When it was written, monotonic ns: the `tstamp` a `SYNC_PTR` gives.
pub const W_TSTAMP: usize = 6;
pub const WORDS: usize = 8;

/// Whether the boot line asks for it: `ualsa.lean` present and not spelled
/// off (`0`, `off`, `false`, `no`). Off when absent: the way until it has
/// won on the machines it is for.
pub fn lean(cmdline: &str) -> bool {
    let value = cmdline
        .split([':', ' ', '\t', '\n'])
        .filter_map(|w| {
            let mut kv = w.splitn(2, '=');
            Some((kv.next()?.trim(), kv.next().unwrap_or("").trim()))
        })
        .find(|(k, _)| k.eq_ignore_ascii_case("ualsa.lean"))
        .map(|(_, v)| v.to_ascii_lowercase());
    match value.as_deref() {
        None => false,
        Some("0" | "off" | "false" | "no") => false,
        Some(_) => true,
    }
}

/// The page the PCM's pointers go to: [`WORDS`] words of memory the kernel
/// shares, and the handle it is given it by.
pub struct LeanPage {
    words: &'static [AtomicU64; WORDS],
    /// What the kernel's `mmap` of [`LEAN_OFFSET`] is answered with.
    pub handle: u32,
}

impl LeanPage {
    /// The page at `words`, given as `handle`.
    pub fn new(words: &'static [AtomicU64; WORDS], handle: u32) -> LeanPage {
        LeanPage { words, handle }
    }

    /// Write the fields, `seq` odd meanwhile, as one change: the kernel
    /// reads `seq`, the fields, `seq` again, and takes them only when the
    /// two are the same even number.
    pub fn write(&self, fields: &[(usize, u64)]) {
        let w = self.words;
        let seq = w[W_SEQ].load(Ordering::Relaxed);
        w[W_SEQ].store(seq | 1, Ordering::Relaxed);
        fence(Ordering::Release);
        for &(at, v) in fields {
            w[at].store(v, Ordering::Relaxed);
        }
        fence(Ordering::Release);
        w[W_SEQ].store((seq | 1) + 1, Ordering::Release);
    }

    /// One word, as the page holds it now.
    pub fn word(&self, at: usize) -> u64 {
        self.words[at].load(Ordering::Acquire)
    }
}

/// The follower is not woken sooner than this after a stream is followed,
/// the old fixed tick: an event due sooner waits for it, as before.
pub const MIN_NS: u64 = 5_000_000;
/// Nor later than this, even with nothing due: an open whose program does
/// not ask is still followed a few times a second.
pub const MAX_NS: u64 = 100_000_000;
/// Past the moment the sum says, for the controller to have reported it:
/// its position moves in DMA-sized steps.
pub const SLACK_NS: u64 = 1_000_000;

impl Pcm {
    /// The answer to open `fh`'s `mmap` of `offset`: the page's handle, from
    /// its start, for the kernel's map of [`LEAN_OFFSET`]; `ENODEV` for
    /// anything else, as before.
    pub fn lean_map(&self, fh: u32, offset: u64) -> Result<(u32, u64), i32> {
        match &self.page {
            Some(page) if offset == LEAN_OFFSET && self.open == Some(fh) => Ok((page.handle, 0)),
            _ => Err(crate::served::ENODEV),
        }
    }

    /// Write the stream's pointers and state to the page, when there is one
    /// ([`super::Pcm::page`]). After every request and every follow.
    pub fn publish<O: Output>(&mut self, s: &mut Stream<O>) {
        if self.page.is_none() {
            return;
        }
        s.follow();
        self.note_underrun(s);
        let fh = self.open.unwrap_or(0) as u64;
        let fields = [
            (W_OPEN, LEAN_MAGIC as u64 | fh << 32),
            (W_STATE, self.state as u32 as u64),
            (W_HW_PTR, self.hw_ptr(s)),
            (W_APPL_PTR, self.appl_ptr),
            (W_AVAIL_MIN, self.avail_min),
            (W_TSTAMP, self.now()),
        ];
        if let Some(page) = &self.page {
            page.write(&fields);
        }
    }

    /// How long from now the follower may sleep: until the soonest of the
    /// moments something is to be done for this stream, each a sum of the
    /// frames that are to play first, at its rate, plus [`SLACK_NS`]; at
    /// least [`MIN_NS`] and at most [`MAX_NS`].
    ///
    /// The moments: the room a poller is told of (`avail_min`, at least a
    /// period, as [`Pcm::readiness`] says it) or a waiting writer wants is
    /// there; a drain's last frame has played, or its time is up; a stream
    /// that stops when starved has run dry ([`Pcm::note_underrun`]). A
    /// stream that does not run, or that only plays on (free-running, with
    /// the room told already), has none.
    pub fn next_event_ns<O: Output>(&self, s: &Stream<O>) -> u64 {
        if !matches!(self.state, STATE_RUNNING | STATE_DRAINING) || !s.running() {
            return MAX_NS;
        }
        let rate = self.rate.max(1) as u64;
        let ns_of = |frames: u64| frames.saturating_mul(1_000_000_000) / rate;
        let writable = self.writable(s);
        let mut soonest = MAX_NS;
        let mut until_room = |need: u64| {
            if writable < need {
                soonest = soonest.min(ns_of(need - writable));
            }
        };
        until_room(self.avail_min.max(self.period_size).min(self.buffer_size));
        if let Some(wants) = self.wants {
            until_room(wants);
        }
        // Everything still to play, the silence ahead of it included.
        let queued = s.queued() as u64 / BYTES_PER_FRAME;
        if self.state == STATE_DRAINING {
            soonest = soonest.min(ns_of(queued));
            soonest = soonest.min(self.drain_until.saturating_sub(self.now()));
        }
        if self.stop_threshold < self.boundary {
            // `note_underrun`: avail reaches the stop threshold.
            let avail = self.avail(s);
            soonest = soonest.min(ns_of(self.stop_threshold.saturating_sub(avail)));
        }
        soonest.saturating_add(SLACK_NS).clamp(MIN_NS, MAX_NS)
    }
}
