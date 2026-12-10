//! `ualsa.lean`: fewer trips to a served PCM's server for each block of
//! sound (the server's side is `udrivers::alsa::lean`).
//!
//! alsa-lib cannot map a served PCM's status and control (the server says
//! `ENODEV`), so its `hw` plugin reads the pointers with `SYNC_PTR`: after
//! its `avail_update` and after every `WRITEI_FRAMES`, a `SYNC_PTR` that
//! only reads them (flags `APPL | AVAIL_MIN`). PulseAudio's sink made two of
//! those, one more with `HWSYNC`, and the write in two trips (the request,
//! then the samples the server asked for) for each block it wrote: five
//! trips to `udrv-hda`, with a wake of each side for each.
//!
//! On by default (`ualsa.lean=0` on the boot line goes back), two of them
//! go:
//!
//! * The server keeps its PCM's state and pointers in a page and gives it
//!   as an `mmap` of [`LEAN_OFFSET`] of the open. A `SYNC_PTR` that only
//!   reads is answered here from it, as Linux answers it from the runtime
//!   (`snd_pcm_sync_ptr` asks the hardware only for `HWSYNC`). The server
//!   writes the page before each answer and each time it follows the
//!   stream, under a sequence count ([`read_page`]), so it says what the
//!   server would have said; a page that is being written, says another
//!   open, or is of a server that went is not used, and the call goes to
//!   the server as before. A server that maps no such page (`ENODEV`) is
//!   not asked again until the next one.
//! * A `WRITEI_FRAMES` on an open that does not wait goes as one trip: the
//!   samples go with the request, as the ranges the server's `fetch` asks
//!   for ([`ServedOpen::writei_one_trip`]).

use super::*;
use core::convert::TryInto;

/// Where the server maps the page: `udrivers::alsa::lean::LEAN_OFFSET`.
pub(super) const LEAN_OFFSET: usize = 0xec00_0000;
/// `udrivers::alsa::lean::LEAN_MAGIC`.
const LEAN_MAGIC: u32 = 0x4e41_454c;
/// The page's words (`udrivers::alsa::lean::W_*`).
const W_SEQ: usize = 0;
const W_OPEN: usize = 1;
const W_STATE: usize = 2;
const W_HW_PTR: usize = 3;
const W_APPL_PTR: usize = 4;
const W_AVAIL_MIN: usize = 5;
const W_TSTAMP: usize = 6;
const WORDS: usize = 8;

/// `SNDRV_PCM_IOCTL_SYNC_PTR`: `_IOWR('A', 0x23, struct snd_pcm_sync_ptr)`,
/// 136 bytes on 64 bits.
const SYNC_PTR: u32 = 0xc088_4123;
const SYNC_PTR_LEN: usize = 136;
/// Its flags: `HWSYNC`, `APPL` (give the kernel's `appl_ptr` back),
/// `AVAIL_MIN` (the same for `avail_min`).
const SYNC_PTR_HWSYNC: u32 = 1;
const SYNC_PTR_APPL: u32 = 2;
const SYNC_PTR_AVAIL_MIN: u32 = 4;
/// Where its fields are: `flags`, then `status` (`state`, `hw_ptr`,
/// `tstamp`, `suspended_state`, ...) in a 64-byte union, then `control`
/// (`appl_ptr`, `avail_min`).
const SP_STATE: usize = 8;
const SP_HW_PTR: usize = 16;
const SP_TSTAMP: usize = 24;
const SP_SUSPENDED: usize = 40;
const SP_APPL_PTR: usize = 72;
const SP_AVAIL_MIN: usize = 80;

/// `ualsa.lean`, once read: 0 not yet, 1 on, 2 off.
static LEAN: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);

/// Whether the boot line leaves it on: on unless `ualsa.lean=0` (or
/// `off`, `false`, `no`).
pub(super) fn lean() -> bool {
    match LEAN.load(Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => {
            let on = !kernel_hal::cmdline::is_off(&kernel_hal::boot::cmdline(), "ualsa.lean");
            LEAN.store(if on { 1 } else { 2 }, Ordering::Relaxed);
            on
        }
    }
}

/// Whether `name` is a served PCM's node (`snd/pcmC<card>D<dev>p`).
fn is_pcm(name: &str) -> bool {
    name.starts_with("snd/pcmC") && name.ends_with('p')
}

/// What an open knows of its server's page.
#[derive(Clone, Default)]
pub(super) enum Page {
    /// Not asked yet.
    #[default]
    Unknown,
    /// The server of turn `0` maps none.
    None(u64),
    /// The server of turn `0` gave this VMO, the page at `1` in it.
    At(u64, Arc<VmObject>, usize),
}

/// The page's words, when they were not being written and stayed the same
/// while read: the count first, then the rest, then the count again.
pub(super) fn read_page(vmo: &VmObject, at: usize) -> Option<[u64; WORDS]> {
    let word = |i: usize| -> Option<u64> {
        let mut b = [0u8; 8];
        vmo.read(at + i * 8, &mut b).ok()?;
        Some(u64::from_ne_bytes(b))
    };
    let seq = word(W_SEQ)?;
    if seq & 1 != 0 {
        return None;
    }
    core::sync::atomic::fence(Ordering::Acquire);
    let mut bytes = [0u8; WORDS * 8];
    vmo.read(at, &mut bytes).ok()?;
    core::sync::atomic::fence(Ordering::Acquire);
    if word(W_SEQ)? != seq {
        return None;
    }
    let mut w = [0u64; WORDS];
    for (i, c) in bytes.as_chunks::<8>().0.iter().enumerate() {
        w[i] = u64::from_ne_bytes(*c);
    }
    Some(w)
}

/// A `SYNC_PTR` that only reads (`sp`, as the program gave it), answered
/// from the page's `words` for open `fh`: `None` when the page is not this
/// open's.
pub(super) fn answer_sync_ptr(sp: &[u8], words: &[u64; WORDS], fh: u32) -> Option<Vec<u8>> {
    if sp.len() < SYNC_PTR_LEN {
        return None;
    }
    let open = words[W_OPEN];
    if open as u32 != LEAN_MAGIC || (open >> 32) as u32 != fh || fh == 0 {
        return None;
    }
    let mut out = sp[..SYNC_PTR_LEN].to_vec();
    let mut put = |at: usize, bytes: &[u8]| out[at..at + bytes.len()].copy_from_slice(bytes);
    let state = words[W_STATE] as u32 as i32;
    let ns = words[W_TSTAMP];
    put(SP_STATE, &state.to_ne_bytes());
    put(SP_HW_PTR, &words[W_HW_PTR].to_ne_bytes());
    put(SP_TSTAMP, &((ns / 1_000_000_000) as i64).to_ne_bytes());
    put(SP_TSTAMP + 8, &((ns % 1_000_000_000) as i64).to_ne_bytes());
    put(SP_SUSPENDED, &state.to_ne_bytes());
    put(SP_APPL_PTR, &words[W_APPL_PTR].to_ne_bytes());
    put(SP_AVAIL_MIN, &words[W_AVAIL_MIN].to_ne_bytes());
    Some(out)
}

/// Whether `data`, a `SYNC_PTR`'s argument, only reads.
fn only_reads(data: &[u8]) -> bool {
    let Some(flags) = data.get(..4) else {
        return false;
    };
    let flags = u32::from_ne_bytes([flags[0], flags[1], flags[2], flags[3]]);
    flags == SYNC_PTR_APPL | SYNC_PTR_AVAIL_MIN && flags & SYNC_PTR_HWSYNC == 0
}

impl ServedOpen {
    /// What `ualsa.lean` answers of `ioctl(cmd, arg)` without its server,
    /// or sends in fewer trips: `None` for every other call, which goes as
    /// before.
    pub(super) fn ioctl_lean(&self, cmd: u32, arg: usize, waits: bool) -> Option<LxResult<usize>> {
        if !lean() || !is_pcm(&self.node.name) {
            return None;
        }
        if cmd == SYNC_PTR {
            return self.sync_ptr_from_page(arg).map(Ok);
        }
        if !waits && cmd & 0xffff == 0x4150 && wire::ioctl_carries(cmd).0 == 24 {
            return self.writei_one_trip(cmd, arg);
        }
        None
    }

    /// A `SYNC_PTR` that only reads, from the page: `None` when it does
    /// more, or the page cannot say.
    fn sync_ptr_from_page(&self, arg: usize) -> Option<usize> {
        let sp = kernel_hal::user::UserInPtr::<u8>::from(arg)
            .read_array(SYNC_PTR_LEN)
            .ok()?;
        if !only_reads(&sp) {
            return None;
        }
        let (vmo, at) = self.page()?;
        let words = read_page(&vmo, at)?;
        let back = answer_sync_ptr(&sp, &words, self.open.fh.load(Ordering::Acquire))?;
        kernel_hal::user::UserOutPtr::<u8>::from(arg)
            .write_array(&back)
            .ok()?;
        Some(0)
    }

    /// The server's page, asked for once a server ([`Page`]).
    fn page(&self) -> Option<(Arc<VmObject>, usize)> {
        let turn = self.open.turn.load(Ordering::Acquire);
        if turn != self.node.turn.load(Ordering::Acquire) {
            // Not opened again on the next server yet.
            return None;
        }
        if self.open.lost.load(Ordering::Acquire) || self.node.link().is_dead() {
            // The server is gone, and its page with it: the turn moves only
            // when the next one takes over, up to a grace later, and until
            // then the page said RUNNING with the pointers where they
            // stopped. Asked, the call waits for the next server, as every
            // other call does.
            return None;
        }
        let known = self.open.lean.lock().clone();
        match known {
            Page::At(t, vmo, at) if t == turn => return Some((vmo, at)),
            Page::None(t) if t == turn => return None,
            _ => {}
        }
        let found = self.map(LEAN_OFFSET, 8 * WORDS, false, false).ok();
        *self.open.lean.lock() = match &found {
            Some((vmo, at, _)) => Page::At(turn, vmo.clone(), *at),
            None => Page::None(turn),
        };
        found.map(|(vmo, at, _)| (vmo, at))
    }

    /// A `WRITEI_FRAMES` that does not wait, the samples sent with it: what
    /// the server's `fetch` asks for, without asking (`udrivers::alsa`
    /// `PcmNode::fetch`: the frames, and the 8 bytes of `result`). `None`
    /// when the frame size is not known or there are no frames: the call
    /// goes as before.
    fn writei_one_trip(&self, cmd: u32, arg: usize) -> Option<LxResult<usize>> {
        let frame = super::super::snd::served_frame_bytes(&self.node.name)?;
        let x = kernel_hal::user::UserInPtr::<u8>::from(arg)
            .read_array(24)
            .ok()?;
        let u64_at = |i: usize| u64::from_ne_bytes(x[i..i + 8].try_into().unwrap_or([0; 8]));
        let (buf, frames) = (u64_at(8), u64_at(16));
        if frames == 0 {
            return None;
        }
        // What fits the slot after the ranges, in whole frames.
        let room = (SLOT_LEN - wire::Iov::len_of(1, 1)) / frame;
        let take = frames.min(room as u64) as usize * frame;
        let iov = wire::Iov {
            ins: vec![(buf, take as u64)],
            outs: vec![(arg as u64, 8)],
        };
        Some(self.ioctl_iov_now(cmd, arg, iov))
    }

    /// An `ioctl` sent straight as its ranges ([`OP_IOCTL_IOV`]): what the
    /// server answers, its bytes written back to the ranges `iov` writes.
    fn ioctl_iov_now(&self, cmd: u32, arg: usize, iov: wire::Iov) -> LxResult<usize> {
        let mut req = iov.encode();
        for &(addr, len) in &iov.ins {
            let bytes = kernel_hal::user::UserInPtr::<u8>::from(addr as usize)
                .read_array(len as usize)
                .map_err(|_| LxError::EFAULT)?;
            req.extend_from_slice(&bytes);
        }
        let asker = current_vmar();
        let answer = self
            .ask(|link, fh, _| {
                link.call_for(
                    asker.clone(),
                    OP_IOCTL_IOV,
                    fh,
                    0,
                    cmd as u64,
                    arg as u64,
                    &req,
                )
            })
            .map_err(lx_of)?;
        if answer.a == wire::IOCTL_FETCH {
            // A server that wants more than was sent: not one that this
            // shortcut knows. The call fails rather than half done.
            return Err(LxError::EIO);
        }
        let total = iov.outs.iter().map(|(_, l)| *l as usize).sum::<usize>();
        let mut back = vec![0u8; answer.len.min(total)];
        answer.data(&mut back).map_err(lx_of)?;
        let mut at = 0;
        for &(addr, len) in &iov.outs {
            let n = (len as usize).min(back.len() - at);
            if n == 0 {
                break;
            }
            kernel_hal::user::UserOutPtr::<u8>::from(addr as usize)
                .write_array(&back[at..at + n])
                .map_err(|_| LxError::EFAULT)?;
            at += n;
        }
        Ok(answer.count)
    }
}
