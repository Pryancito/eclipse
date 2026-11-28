//! `udrv-virtio-console [N]`: the driver of virtio console `N` (default 0)
//! that the kernel left to userspace (`virtio-console@N` in
//! `/proc/udrivers`; `uconsole=kernel` keeps it in the kernel), served as
//! `/dev/hvc0`: what is written to the node goes out of the console, and
//! what comes in is read from it, by whichever open reads first.
//!
//! The node is a stream of bytes: no line discipline, no echo (a program
//! that wants a terminal there sets one up over it). When this process goes
//! the node goes with it; the kernel resets the device, and the next driver
//! serves it again.
//!
//! Exit status: 2 when the Zircon gateway is off, 1 on any other error and
//! when the kernel lets go of the node.

use std::collections::BTreeSet;
use std::process::exit;
use std::sync::Mutex;
use std::time::Duration;

use udrivers::claim;
use udrivers::console::{self, Input, NoDevice, Output};
use udrivers::served::{self, Device, Node, EAGAIN, POLLIN, POLLOUT};
use udrivers::status;
use udrivers::virtio;

const NAME: &str = "udrv-virtio-console";
/// Linux's numbers for `/dev/hvc0`.
const HVC_MAJOR: u32 = 229;
/// What is kept of what came in and nobody has read: older bytes go.
const KEPT: usize = 64 * 1024;

fn die(what: impl std::fmt::Display) -> ! {
    println!("{NAME}: {what}");
    exit(1);
}

struct Console {
    device: virtio::Device,
    output: Output,
    /// What came in and nobody has read.
    pending: Vec<u8>,
    opens: BTreeSet<u32>,
    next: u32,
}

impl Console {
    /// Tell every open what it can do now.
    fn tell(&self, node: &Node) {
        let mask = if self.pending.is_empty() {
            POLLOUT
        } else {
            POLLIN | POLLOUT
        };
        for &fh in &self.opens {
            node.ready(fh, mask);
        }
    }

    /// What came in, kept for the readers.
    fn took(&mut self, node: &Node, input: &mut Input) {
        let was_empty = self.pending.is_empty();
        if input.drain(&self.device, &mut self.pending) > 0 {
            if self.pending.len() > KEPT {
                let over = self.pending.len() - KEPT;
                self.pending.drain(..over);
            }
            if was_empty {
                self.tell(node);
            }
        }
    }
}

impl Device for Console {
    fn open(&mut self, _flags: u64) -> Result<(u32, u64), i32> {
        self.next += 1;
        self.opens.insert(self.next);
        let mask = if self.pending.is_empty() {
            POLLOUT
        } else {
            POLLIN | POLLOUT
        };
        Ok((self.next, mask))
    }

    fn release(&mut self, fh: u32) {
        self.opens.remove(&fh);
    }

    fn read(&mut self, node: &Node, _fh: u32, _off: u64, buf: &mut [u8]) -> Result<usize, i32> {
        if self.pending.is_empty() {
            return Err(EAGAIN);
        }
        let n = self.pending.len().min(buf.len());
        buf[..n].copy_from_slice(&self.pending[..n]);
        self.pending.drain(..n);
        if self.pending.is_empty() {
            self.tell(node);
        }
        Ok(n)
    }

    fn write(&mut self, _node: &Node, _fh: u32, _off: u64, data: &[u8]) -> Result<usize, i32> {
        // A write is all sent before it is answered: the buffers come back
        // as the device takes them, which it does at once.
        let mut sent = 0;
        let mut waits = 0;
        while sent < data.len() {
            let n = self.output.send(&self.device, &data[sent..]);
            sent += n;
            if n == 0 {
                waits += 1;
                if waits > 2000 {
                    break;
                }
                std::thread::sleep(Duration::from_micros(500));
            }
        }
        if sent == 0 && !data.is_empty() {
            return Err(EAGAIN);
        }
        Ok(sent)
    }

    fn ioctl(
        &mut self,
        _node: &Node,
        _fh: u32,
        _cmd: u32,
        _arg: u64,
        _data: &mut [u8],
    ) -> Result<(i64, usize), i32> {
        Err(served::ENOTTY)
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let index: usize = match args.get(1).map(|a| a.parse()) {
        None => 0,
        Some(Ok(index)) => index,
        Some(Err(_)) => die("usage: udrv-virtio-console [N]"),
    };
    let console::Driven {
        device,
        mut input,
        output,
        interrupt,
        dma: _dma,
    } = match console::drive(index) {
        Ok(driven) => driven,
        Err(NoDevice::NoGateway) => {
            println!("{NAME}: the gateway is off (zircon.gateway=0 on the command line?)");
            exit(2);
        }
        Err(NoDevice::Other(e)) => die(e),
    };
    if interrupt.is_none() {
        println!("{NAME}: no interrupt from the device; polling");
    }
    let name = format!("hvc{index}");
    let node = Node::serve(&name, HVC_MAJOR, index as u32, 0o620).unwrap_or_else(|e| die(e));
    let place = format!("virtio-console@{index}");
    status::publish(
        &format!("driver.{place}"),
        &[
            ("program", NAME),
            ("device", &place),
            ("serves", &format!("/dev/{name}")),
        ],
    );
    println!("{NAME}: {place} is /dev/{name}");

    let console = Mutex::new(Console {
        device,
        output,
        pending: Vec::new(),
        opens: BTreeSet::new(),
        next: 0,
    });
    let (node, console) = (&node, &console);
    std::thread::scope(|s| {
        // What comes in, as it comes.
        s.spawn(move || loop {
            match interrupt {
                Some(irq) => {
                    if let Err(e) = claim::interrupt_wait(irq) {
                        die(format_args!("interrupt_wait: {e}"));
                    }
                }
                None => std::thread::sleep(Duration::from_millis(5)),
            }
            let mut c = console.lock().unwrap_or_else(|p| p.into_inner());
            c.device.ack();
            c.took(node, &mut input);
        });
        die(format_args!(
            "the kernel let go of /dev/{name}: {}",
            node.run(console)
        ));
    })
}
