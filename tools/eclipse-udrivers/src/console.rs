//! A virtio console (virtio 1.1 §5.3; QEMU `virtconsole` on a
//! `virtio-serial-device`) that the boot left to userspace: its first port,
//! the only one without `VIRTIO_CONSOLE_F_MULTIPORT`, as a stream of bytes
//! each way. `udrv-virtio-console` serves it as `/dev/hvc0`.
//!
//! Two queues: `receiveq`, whose buffers are all the device's but those it
//! has filled and this has not read yet ([`Input`]), and `transmitq`, whose
//! buffers are this side's but those on their way out ([`Output`]).

use crate::claim::{self, Dma};
use crate::queue::{Answers, Desc, Offers, Queue, DESC_F_WRITE};
use crate::virtio::{self, Device, Setup};
use crate::zx::{Handle, Status};
use crate::PAGE;

/// The queues, by index.
const RECEIVEQ: usize = 0;
const TRANSMITQ: usize = 1;
/// Descriptors per queue, each a buffer.
pub const QUEUE_SIZE: u16 = 32;
/// The bytes of a buffer.
pub const BUF_LEN: usize = 128;
/// The DMA memory: each queue's two pages, then the buffers of the
/// receive queue and those of the transmit queue.
const QUEUE_PAGES: usize = 2;
const BUFFERS: usize = 2 * QUEUE_PAGES * PAGE;
const TX_BUFFERS: usize = BUFFERS + QUEUE_SIZE as usize * BUF_LEN;
const DMA_SIZE: usize = TX_BUFFERS + QUEUE_SIZE as usize * BUF_LEN;
const _: () = assert!(DMA_SIZE.is_multiple_of(PAGE));

/// The receive queue.
pub struct Input {
    offers: Offers,
    answers: Answers,
    buffers: *mut u8,
}

// SAFETY: the queue and its buffers are this one's alone (`drive`).
unsafe impl Send for Input {}

impl Input {
    /// # Safety
    /// `queue` and the `QUEUE_SIZE` buffers at `buffers` (the device sees
    /// them at `daddr`) are this one's alone, mapped for good.
    unsafe fn new(queue: Queue, buffers: *mut u8, daddr: u64) -> Input {
        let (mut offers, answers) = queue.split();
        for i in 0..QUEUE_SIZE {
            offers.set_desc(
                i,
                Desc {
                    addr: daddr + (i as usize * BUF_LEN) as u64,
                    len: BUF_LEN as u32,
                    flags: DESC_F_WRITE,
                    next: 0,
                },
            );
            offers.offer(i, i);
        }
        offers.publish(QUEUE_SIZE);
        Input {
            offers,
            answers,
            buffers,
        }
    }

    /// Every byte the device has sent since the last call, onto `out`, and
    /// its buffers given back. How many.
    pub fn drain(&mut self, device: &Device, out: &mut Vec<u8>) -> usize {
        let (mut n, before) = (0u16, out.len());
        while let Some((id, len)) = self.answers.take_used() {
            let id = (id as u16) % QUEUE_SIZE;
            let len = (len as usize).min(BUF_LEN);
            // SAFETY: buffer `id`, which the device has filled and handed
            // back.
            let b = unsafe {
                core::slice::from_raw_parts(self.buffers.add(id as usize * BUF_LEN), len)
            };
            out.extend_from_slice(b);
            self.offers.offer(n, id);
            n += 1;
        }
        if n > 0 {
            self.offers.publish(n);
            device.notify(RECEIVEQ);
        }
        out.len() - before
    }
}

/// The transmit queue.
pub struct Output {
    offers: Offers,
    answers: Answers,
    buffers: *mut u8,
    free: Vec<u16>,
}

// SAFETY: as [`Input`].
unsafe impl Send for Output {}

impl Output {
    /// # Safety
    /// As [`Input::new`].
    unsafe fn new(queue: Queue, buffers: *mut u8, daddr: u64) -> Output {
        let (mut offers, answers) = queue.split();
        for i in 0..QUEUE_SIZE {
            offers.set_desc(
                i,
                Desc {
                    addr: daddr + (i as usize * BUF_LEN) as u64,
                    len: BUF_LEN as u32,
                    flags: 0,
                    next: 0,
                },
            );
        }
        Output {
            offers,
            answers,
            buffers,
            free: (0..QUEUE_SIZE).rev().collect(),
        }
    }

    /// Give the device as much of `data` as there are free buffers for:
    /// how many bytes went. The rest waits for buffers to come back.
    pub fn send(&mut self, device: &Device, data: &[u8]) -> usize {
        while let Some((id, _)) = self.answers.take_used() {
            self.free.push(id as u16 % QUEUE_SIZE);
        }
        let (mut n, mut sent) = (0u16, 0);
        for chunk in data.chunks(BUF_LEN) {
            let Some(id) = self.free.pop() else { break };
            // SAFETY: buffer `id`, which the device does not hold.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    chunk.as_ptr(),
                    self.buffers.add(id as usize * BUF_LEN),
                    chunk.len(),
                )
            };
            self.offers.set_desc(
                id,
                Desc {
                    addr: self.offers.desc(id).addr,
                    len: chunk.len() as u32,
                    flags: 0,
                    next: 0,
                },
            );
            self.offers.offer(n, id);
            n += 1;
            sent += chunk.len();
        }
        if n > 0 {
            self.offers.publish(n);
            device.notify(TRANSMITQ);
        }
        sent
    }

    /// Whether every buffer is back.
    pub fn idle(&mut self) -> bool {
        while let Some((id, _)) = self.answers.take_used() {
            self.free.push(id as u16 % QUEUE_SIZE);
        }
        self.free.len() == QUEUE_SIZE as usize
    }
}

/// A console claimed and running.
pub struct Driven {
    pub device: Device,
    pub input: Input,
    pub output: Output,
    /// Its interrupt, `None` when there is none: then the queue is looked
    /// at every few milliseconds.
    pub interrupt: Option<Handle>,
    pub dma: Dma,
}

/// Why [`drive`] has no device.
#[derive(Debug)]
pub enum NoDevice {
    /// The Zircon gateway is off.
    NoGateway,
    Other(String),
}

/// Claim virtio console `index` and start it, with every receive buffer
/// given to it.
pub fn drive(index: usize) -> Result<Driven, NoDevice> {
    let other = |e: String| NoDevice::Other(e);
    let claim = match claim::claim(claim::KIND_VIRTIO_CONSOLE, index, 300) {
        Ok(claim) => claim,
        Err(Status::NO_GATEWAY) => return Err(NoDevice::NoGateway),
        Err(e) => {
            return Err(other(format!(
                "claim (boot with udriver=virtio-console@N and a console there): {e}"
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
    let irq = claim.interrupt.is_some();
    let queue_at = |q: usize| q * QUEUE_PAGES * PAGE;
    let up = device
        .bring_up(&Setup {
            device_id: virtio::ID_CONSOLE,
            want: 0,
            need: 0,
            queue_size: QUEUE_SIZE,
            queues: &[
                (dma.daddr + queue_at(RECEIVEQ) as u64, irq),
                (dma.daddr + queue_at(TRANSMITQ) as u64, irq),
            ],
        })
        .map_err(other)?;
    // SAFETY: each queue's two pages and buffers of the DMA memory, zeroed,
    // mapped for good and nobody else's.
    let (input, output) = unsafe {
        (
            Input::new(
                Queue::new(dma.ptr.add(queue_at(RECEIVEQ)), QUEUE_SIZE),
                dma.ptr.add(BUFFERS),
                dma.daddr + BUFFERS as u64,
            ),
            Output::new(
                Queue::new(dma.ptr.add(queue_at(TRANSMITQ)), QUEUE_SIZE),
                dma.ptr.add(TX_BUFFERS),
                dma.daddr + TX_BUFFERS as u64,
            ),
        )
    };
    device.driver_ok();
    device.notify(RECEIVEQ);
    Ok(Driven {
        device,
        input,
        output,
        interrupt: if up.irq_refused {
            None
        } else {
            claim.interrupt
        },
        dma,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::tests::Pages;

    #[test]
    fn every_receive_buffer_is_the_devices_from_the_start() {
        let mut mem = Pages::new(3);
        let ptr = mem.ptr();
        // SAFETY: three zeroed pages: the queue's two, then the buffers.
        let input =
            unsafe { Input::new(Queue::new(ptr, QUEUE_SIZE), ptr.add(2 * PAGE), 0x10_0000) };
        assert_eq!(input.offers.avail_idx(), QUEUE_SIZE);
        let d = input.offers.desc(3);
        assert_eq!(
            (d.addr, d.len, d.flags),
            (0x10_0000 + 3 * BUF_LEN as u64, BUF_LEN as u32, DESC_F_WRITE)
        );
    }
}
