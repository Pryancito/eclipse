//! A blocking `SNDRV_PCM_IOCTL_WRITEI_FRAMES` on a served PCM: every frame
//! goes in before the call returns.
//!
//! Linux's `snd_pcm_lib_write` (`__snd_pcm_lib_xfer`, sound/core/pcm_lib.c)
//! on a stream that blocks loops until all `frames` are in: between rounds
//! it sleeps in `wait_for_avail` until `avail >= min(avail_min, size)`,
//! and it returns early only on a signal (`-ERESTARTSYS`), an XRUN
//! (`-EPIPE`) or a stall (`-EIO`), with the frames that went in when any
//! did (`return xfer > 0 ? xfer : err`). alsa-lib's `snd_pcm_writei` says
//! it: "the returned number of frames can be less only if a signal or
//! underrun occurred". The kernel's own PCM does it so
//! (`snd::PcmDev::writei_sleeping`).
//!
//! A served PCM's server never waits ([`super`]): it takes what fits of
//! one round, at most a slot's worth (`udrv-hda` takes some 16K frames),
//! or answers `EAGAIN` until `avail_min` frames fit. So the loop is here,
//! in the kernel, and each round is one ordinary served `ioctl` that says
//! where it starts: a `struct snd_xferi` of the kernel's own,
//! `{0, buf + done * frame, frames - done}`, goes over in place of the
//! program's, and the server writes how many frames it took to the
//! program's `result` (the range it asked to write, `[(arg, 8)]`), where
//! it is read back. The program's `buf` and `frames` are never touched; its
//! `result` is the whole count at the end.
//!
//! The stride is the card's frame size, from the HW_PARAMS it settled on
//! (`snd::served_frame_bytes`). Not known, the write is one round, as it
//! was; and so it is with `ualsa.full_write=off` on the boot line, which
//! also has `udrv-hda` wait for all of a round again (`alsa::Pcm::take`).
//!
//! Nothing is held across rounds: each is its own request on the same open,
//! and a server that dies between two is the node's to handle, as for any
//! request ([`Core::asking`]).

use super::*;

/// `ualsa.full_write`, once read: 0 not yet, 1 on, 2 off.
static FULL_WRITE: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);

/// Whether the boot line leaves the blocking write whole: on unless it
/// says `ualsa.full_write=off` (or `0`).
fn full_write() -> bool {
    match FULL_WRITE.load(Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => {
            let off = kernel_hal::cmdline::is_off(&kernel_hal::boot::cmdline(), "ualsa.full_write");
            FULL_WRITE.store(if off { 2 } else { 1 }, Ordering::Relaxed);
            !off
        }
    }
}

/// `struct snd_xferi` on 64 bits: `{snd_pcm_sframes_t result; void *buf;
/// snd_pcm_uframes_t frames}`.
const XFERI_LEN: usize = 24;

/// Whether `cmd` is `SNDRV_PCM_IOCTL_WRITEI_FRAMES` (`_IOW('A', 0x50,
/// struct snd_xferi)`), of the 64-bit size this loop reads.
fn is_writei(cmd: u32) -> bool {
    cmd & 0xffff == 0x4150 && wire::ioctl_carries(cmd).0 == XFERI_LEN
}

impl ServedOpen {
    /// An `ioctl` on an open that waits, as the program's blocking call
    /// makes it: `WRITEI_FRAMES` round after round until every frame is in
    /// ([`ServedOpen::writei_waiting`]), anything else as
    /// [`ServedOpen::ioctl_waiting`] asks it.
    pub async fn ioctl_blocking(&self, cmd: u32, arg: usize) -> LxResult<usize> {
        if cmd & 0xffff == 0x4150 {
            self.writei_waiting(cmd, arg).await
        } else {
            self.ioctl_waiting(cmd, arg).await
        }
    }

    /// [`ServedOpen::ioctl_waiting`] for a blocking `WRITEI_FRAMES`: round
    /// after round until every frame is in, when the card's frame size is
    /// known and the boot line leaves it on; one round otherwise.
    pub async fn writei_waiting(&self, cmd: u32, arg: usize) -> LxResult<usize> {
        let frame = if is_writei(cmd) && full_write() {
            super::super::snd::served_frame_bytes(&self.node.name)
        } else {
            None
        };
        let Some(frame) = frame else {
            return self.ioctl_waiting(cmd, arg).await;
        };
        self.writei_rounds(cmd, arg, frame, |bus, seen| {
            crate::process::interruptible(SaidSince {
                bus,
                seen,
                sub: None,
            })
        })
        .await
    }

    /// The rounds of a blocking `WRITEI_FRAMES` of `frame`-byte frames,
    /// with `wait(bus, seen)` the wait for the server to say something of
    /// the open after an `EAGAIN` (`Err` for a signal).
    pub(super) async fn writei_rounds<W, F>(
        &self,
        cmd: u32,
        arg: usize,
        frame: usize,
        mut wait: W,
    ) -> LxResult<usize>
    where
        W: FnMut(Arc<Mutex<EventBus>>, u64) -> F,
        F: Future<Output = LxResult<()>>,
    {
        let x = kernel_hal::user::UserInPtr::<u8>::from(arg)
            .read_array(XFERI_LEN)
            .map_err(|_| LxError::EFAULT)?;
        let u64_at = |i: usize| {
            let mut b = [0u8; 8];
            b.copy_from_slice(&x[i..i + 8]);
            u64::from_ne_bytes(b)
        };
        let (buf, frames) = (u64_at(8), u64_at(16));
        if frames == 0 {
            // Nothing to loop over: the server answers it as it is.
            return self.ioctl_with(cmd, arg, true, x);
        }
        let mut done: u64 = 0;
        let end = loop {
            let mut round = Vec::with_capacity(XFERI_LEN);
            round.extend_from_slice(&0i64.to_ne_bytes());
            round.extend_from_slice(&buf.wrapping_add(done * frame as u64).to_ne_bytes());
            round.extend_from_slice(&(frames - done).to_ne_bytes());
            // Zero first, as Linux's `snd_pcm_xferi_frames_ioctl` does: a
            // round the server answers without writing it took nothing,
            // not what the round before took.
            kernel_hal::user::UserOutPtr::<i64>::from(arg)
                .write(0)
                .map_err(|_| LxError::EFAULT)?;
            // Read before the call: what the server says on its way to the
            // answer, or right after it, counts.
            let seen = self.open.bus.lock().seq();
            match self.ioctl_with(cmd, arg, true, round) {
                Ok(_) => {
                    let took = kernel_hal::user::UserInPtr::<i64>::from(arg)
                        .read()
                        .map_err(|_| LxError::EFAULT)?;
                    // A server that says it took more than was left took
                    // what was left; one that took nothing and said no
                    // error is not asked again, rather than asked forever.
                    let took = (took.max(0) as u64).min(frames - done);
                    done += took;
                    if took == 0 || done == frames {
                        break Ok(());
                    }
                }
                Err(LxError::EAGAIN) => {
                    let bus = self.open.bus.clone();
                    if let Err(e) = wait(bus, seen).await {
                        break Err(e);
                    }
                }
                // EPIPE (an underrun), EBADFD, the server gone...
                Err(e) => break Err(e),
            }
        };
        match end {
            Err(e) if done == 0 => Err(e),
            _ => {
                kernel_hal::user::UserOutPtr::<i64>::from(arg)
                    .write(done as i64)
                    .map_err(|_| LxError::EFAULT)?;
                Ok(0)
            }
        }
    }
}
