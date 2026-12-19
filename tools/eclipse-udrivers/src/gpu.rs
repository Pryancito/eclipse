//! A virtio GPU (virtio 1.1 §5.7; QEMU `virtio-gpu-device`) that the boot
//! left to userspace, as a 2D scanout of the display the kernel lends it
//! (`eclipse_display_lend`): one resource whose backing is the kernel's
//! framebuffer, on the first enabled scanout, sent to the host each time
//! the kernel asks.
//! `udrv-virtio-gpu` drives it.
//!
//! Every command waits for its answer on `controlq`; `cursorq` is set up
//! and never used.

use crate::claim::{self, Dma};
use crate::queue::{Answers, Desc, Offers, Queue, DESC_F_NEXT, DESC_F_WRITE};
use crate::virtio::{self, Device, Setup};
use crate::zx::{self, nr, Handle, Status};
use crate::PAGE;

/// The queues, by index.
const CONTROLQ: usize = 0;
const CURSORQ: usize = 1;
/// Descriptors per queue: a command and its answer take two.
pub const QUEUE_SIZE: u16 = 16;
/// The DMA memory: each queue's two pages, then a page for a command (its
/// first half) and its answer (the second).
const QUEUE_PAGES: usize = 2;
const COMMAND: usize = 2 * QUEUE_PAGES * PAGE;
const ANSWER: usize = COMMAND + PAGE / 2;
const DMA_SIZE: usize = COMMAND + PAGE;

/// Commands and answers (§5.7.6.7).
pub const GET_DISPLAY_INFO: u32 = 0x0100;
pub const RESOURCE_CREATE_2D: u32 = 0x0101;
pub const SET_SCANOUT: u32 = 0x0103;
pub const RESOURCE_FLUSH: u32 = 0x0104;
pub const TRANSFER_TO_HOST_2D: u32 = 0x0105;
pub const RESOURCE_ATTACH_BACKING: u32 = 0x0106;
pub const OK_NODATA: u32 = 0x1100;
pub const OK_DISPLAY_INFO: u32 = 0x1101;
/// Blue, green, red, then a byte nobody reads: the kernel's ARGB8888 as it
/// lies in memory.
pub const FORMAT_B8G8R8X8: u32 = 2;
/// The one resource.
pub const RESOURCE: u32 = 1;
/// What a header takes: type, flags, fence, context, ring and padding.
pub const HEADER: usize = 24;
/// The scanouts a display-info answer lists.
pub const MAX_SCANOUTS: usize = 16;
/// The mode when the device names none.
pub const FALLBACK_MODE: (u32, u32) = (1280, 800);

/// A command's bytes: its header, then `words` as little-endian `u32`s.
pub fn command(kind: u32, words: &[u32]) -> Vec<u8> {
    let mut b = Vec::with_capacity(HEADER + 4 * words.len());
    b.extend_from_slice(&kind.to_le_bytes());
    b.resize(HEADER, 0);
    for w in words {
        b.extend_from_slice(&w.to_le_bytes());
    }
    b
}

/// A rectangle's four words.
fn rect(width: u32, height: u32) -> [u32; 4] {
    [0, 0, width, height]
}

pub fn create_2d(width: u32, height: u32) -> Vec<u8> {
    command(
        RESOURCE_CREATE_2D,
        &[RESOURCE, FORMAT_B8G8R8X8, width, height],
    )
}

/// One entry of backing: `len` bytes at `daddr`.
pub fn attach_backing(daddr: u64, len: u32) -> Vec<u8> {
    command(
        RESOURCE_ATTACH_BACKING,
        &[RESOURCE, 1, daddr as u32, (daddr >> 32) as u32, len, 0],
    )
}

pub fn set_scanout(scanout: u32, width: u32, height: u32) -> Vec<u8> {
    let [x, y, w, h] = rect(width, height);
    command(SET_SCANOUT, &[x, y, w, h, scanout, RESOURCE])
}

pub fn transfer(width: u32, height: u32) -> Vec<u8> {
    let [x, y, w, h] = rect(width, height);
    // Then the offset in the backing (64 bits), the resource, padding.
    command(TRANSFER_TO_HOST_2D, &[x, y, w, h, 0, 0, RESOURCE, 0])
}

pub fn flush(width: u32, height: u32) -> Vec<u8> {
    let [x, y, w, h] = rect(width, height);
    command(RESOURCE_FLUSH, &[x, y, w, h, RESOURCE, 0])
}

/// The answer's type.
pub fn answer_kind(answer: &[u8]) -> u32 {
    u32::from_le_bytes(answer[..4].try_into().unwrap())
}

/// The first enabled scanout's id and size in a display-info answer, if any.
pub fn first_mode(answer: &[u8]) -> Option<(u32, u32, u32)> {
    let word = |off: usize| u32::from_le_bytes(answer[off..off + 4].try_into().unwrap());
    (0..MAX_SCANOUTS)
        .map(|i| (i, HEADER + i * 24))
        .take_while(|&(_, at)| at + 24 <= answer.len())
        .find(|&(_, at)| word(at + 16) != 0 && word(at + 8) != 0 && word(at + 12) != 0)
        .map(|(i, at)| (i as u32, word(at + 8), word(at + 12)))
}

/// `eclipse_display_lend`: the kernel's display at `width` × `height`, its
/// memory (contiguous) and the interrupt the kernel fires to have it shown.
pub fn lend(width: u32, height: u32) -> Result<(Handle, Handle), Status> {
    let mut out = [0u32; 2];
    // SAFETY: the kernel writes two handles into `out`.
    unsafe {
        zx::call(
            nr::ECLIPSE_DISPLAY_LEND,
            [
                width as usize,
                height as usize,
                out.as_mut_ptr() as usize,
                0,
                0,
                0,
            ],
        )
    }?;
    Ok((out[0], out[1]))
}

/// A virtio GPU claimed and running, the commands' memory with it.
pub struct Gpu {
    pub device: Device,
    offers: Offers,
    answers: Answers,
    dma: Dma,
    pub bti: Handle,
}

// SAFETY: the queue and its memory are this one's alone.
unsafe impl Send for Gpu {}

/// Why [`drive`] has no device.
#[derive(Debug)]
pub enum NoDevice {
    /// The Zircon gateway is off.
    NoGateway,
    Other(String),
}

/// Claim virtio GPU `index` and start it.
pub fn drive(index: usize) -> Result<Gpu, NoDevice> {
    let other = |e: String| NoDevice::Other(e);
    let claim = match claim::claim(claim::KIND_VIRTIO_GPU, index, 300) {
        Ok(claim) => claim,
        Err(Status::NO_GATEWAY) => return Err(NoDevice::NoGateway),
        Err(e) => {
            return Err(other(format!(
                "claim (boot with udriver=virtio-gpu@N and a GPU there): {e}"
            )))
        }
    };
    let Some(transport) = claim.transport else {
        return Err(other("unknown transport".into()));
    };
    let regs = claim.map_regs().map_err(other)?;
    let dma = Dma::new(claim.bti, DMA_SIZE, None).map_err(other)?;
    // SAFETY: `regs` is the claimed device's window, mapped for good.
    let mut device = unsafe { Device::new(regs, transport) };
    let queue_at = |q: usize| q * QUEUE_PAGES * PAGE;
    device
        .bring_up(&Setup {
            device_id: virtio::ID_GPU,
            want: 0,
            need: 0,
            queue_size: QUEUE_SIZE,
            queues: &[
                (dma.daddr + queue_at(CONTROLQ) as u64, false),
                (dma.daddr + queue_at(CURSORQ) as u64, false),
            ],
        })
        .map_err(other)?;
    // SAFETY: the control queue's two pages of the DMA memory, zeroed,
    // mapped for good and nobody else's.
    let (offers, answers) =
        unsafe { Queue::new(dma.ptr.add(queue_at(CONTROLQ)), QUEUE_SIZE) }.split();
    device.driver_ok();
    Ok(Gpu {
        device,
        offers,
        answers,
        dma,
        bti: claim.bti,
    })
}

impl Gpu {
    /// Send `cmd` and wait for its answer: its bytes (at most half a page).
    pub fn call(&mut self, cmd: &[u8]) -> Result<Vec<u8>, String> {
        assert!(cmd.len() <= PAGE / 2);
        // SAFETY: the command half of the DMA memory, which the device does
        // not hold while no command is out.
        unsafe {
            core::ptr::copy_nonoverlapping(cmd.as_ptr(), self.dma.ptr.add(COMMAND), cmd.len())
        };
        self.offers.set_desc(
            0,
            Desc {
                addr: self.dma.daddr + COMMAND as u64,
                len: cmd.len() as u32,
                flags: DESC_F_NEXT,
                next: 1,
            },
        );
        self.offers.set_desc(
            1,
            Desc {
                addr: self.dma.daddr + ANSWER as u64,
                len: (PAGE / 2) as u32,
                flags: DESC_F_WRITE,
                next: 0,
            },
        );
        self.offers.offer(0, 0);
        self.offers.publish(1);
        self.device.notify(CONTROLQ);
        let start = std::time::Instant::now();
        let len = loop {
            if let Some((_, len)) = self.answers.take_used() {
                break (len as usize).min(PAGE / 2);
            }
            if start.elapsed() > std::time::Duration::from_secs(2) {
                return Err(format!("command {:#x}: no answer in 2 s", answer_kind(cmd)));
            }
            std::thread::yield_now();
        };
        let mut answer = vec![0u8; len.max(HEADER)];
        // SAFETY: the answer half, which the device has written and let go.
        unsafe {
            core::ptr::copy_nonoverlapping(self.dma.ptr.add(ANSWER), answer.as_mut_ptr(), len)
        };
        Ok(answer)
    }

    /// [`call`](Self::call), with `OK_NODATA` the only good answer.
    pub fn order(&mut self, cmd: &[u8]) -> Result<(), String> {
        let answer = self.call(cmd)?;
        match answer_kind(&answer) {
            OK_NODATA => Ok(()),
            k => Err(format!("command {:#x}: answered {k:#x}", answer_kind(cmd))),
        }
    }

    /// The first enabled scanout's id and size, else scanout 0 at [`FALLBACK_MODE`].
    pub fn mode(&mut self) -> Result<(u32, u32, u32), String> {
        let answer = self.call(&command(GET_DISPLAY_INFO, &[]))?;
        if answer_kind(&answer) != OK_DISPLAY_INFO {
            return Err(format!(
                "display info: answered {:#x}",
                answer_kind(&answer)
            ));
        }
        Ok(first_mode(&answer).unwrap_or((0, FALLBACK_MODE.0, FALLBACK_MODE.1)))
    }

    /// The display shown: `len` bytes at `daddr` are its framebuffer.
    pub fn scan_out(
        &mut self,
        scanout: u32,
        width: u32,
        height: u32,
        daddr: u64,
        len: u32,
    ) -> Result<(), String> {
        self.order(&create_2d(width, height))?;
        self.order(&attach_backing(daddr, len))?;
        self.order(&set_scanout(scanout, width, height))?;
        self.show(width, height)
    }

    /// What the framebuffer holds now, sent and shown.
    pub fn show(&mut self, width: u32, height: u32) -> Result<(), String> {
        self.order(&transfer(width, height))?;
        self.order(&flush(width, height))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_commands_are_laid_out_as_the_spec_says() {
        let c = create_2d(1280, 800);
        assert_eq!(c.len(), 40);
        assert_eq!(answer_kind(&c), RESOURCE_CREATE_2D);
        assert_eq!(&c[24..28], &RESOURCE.to_le_bytes());
        assert_eq!(&c[28..32], &FORMAT_B8G8R8X8.to_le_bytes());
        let a = attach_backing(0x1_2345_6000, 4096);
        assert_eq!(a.len(), 48);
        assert_eq!(&a[32..40], &0x1_2345_6000u64.to_le_bytes());
        assert_eq!(&a[40..44], &4096u32.to_le_bytes());
        let s = set_scanout(3, 8, 4);
        assert_eq!(s.len(), 48);
        assert_eq!(&s[40..44], &3u32.to_le_bytes());
        assert_eq!(flush(8, 4).len(), 48);
        let t = transfer(8, 4);
        assert_eq!(t.len(), 56);
        assert_eq!(&t[48..52], &RESOURCE.to_le_bytes());
    }

    #[test]
    fn the_mode_is_the_first_enabled_scanouts() {
        let mut a = command(OK_DISPLAY_INFO, &[0; MAX_SCANOUTS * 6]);
        assert_eq!(first_mode(&a), None);
        let at = HEADER + 24;
        a[at + 8..at + 12].copy_from_slice(&1024u32.to_le_bytes());
        a[at + 12..at + 16].copy_from_slice(&768u32.to_le_bytes());
        assert_eq!(first_mode(&a), None, "not enabled");
        a[at + 16..at + 20].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(first_mode(&a), Some((1, 1024, 768)));
    }
}
