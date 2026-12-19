//! `udrv-virtio-gpu [N]`: the driver of virtio GPU `N` (default 0) that the
//! kernel left to userspace (`virtio-gpu@N` in `/proc/udrivers`;
//! `uvgpu=kernel` keeps it in the kernel). It scans out the kernel's
//! display: the kernel lends it a framebuffer it draws in
//! (`eclipse_display_lend`), and fires an interrupt each time it wants what
//! it drew shown, which this sends to the device.
//!
//! When this process goes the screen keeps its last picture; the kernel
//! resets the device, and the next driver is lent the same framebuffer.
//!
//! Exit status: 2 when the Zircon gateway is off, 1 on any other error.

use std::process::exit;

use udrivers::claim;
use udrivers::gpu::{self, NoDevice};
use udrivers::status;
use udrivers::PAGE;

const NAME: &str = "udrv-virtio-gpu";

fn die(what: impl std::fmt::Display) -> ! {
    println!("{NAME}: {what}");
    exit(1);
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let index: usize = match args.get(1).map(|a| a.parse()) {
        None => 0,
        Some(Ok(index)) => index,
        Some(Err(_)) => die("usage: udrv-virtio-gpu [N]"),
    };
    let mut g = match gpu::drive(index) {
        Ok(g) => g,
        Err(NoDevice::NoGateway) => {
            println!("{NAME}: the gateway is off (zircon.gateway=0 on the command line?)");
            exit(2);
        }
        Err(NoDevice::Other(e)) => die(e),
    };
    let (scanout, width, height) = g.mode().unwrap_or_else(|e| die(e));
    let (memory, irq) = gpu::lend(width, height)
        .unwrap_or_else(|e| die(format_args!("eclipse_display_lend {width}x{height}: {e}")));
    let len = (width as usize * height as usize * 4).next_multiple_of(PAGE);
    let daddr = claim::pin_contiguous(g.bti, memory, len).unwrap_or_else(|e| die(e));
    g.scan_out(scanout, width, height, daddr, len as u32)
        .unwrap_or_else(|e| die(e));
    let place = format!("virtio-gpu@{index}");
    let mode = format!("{width}x{height}");
    status::publish(
        &format!("driver.{place}"),
        &[("program", NAME), ("device", &place), ("mode", &mode)],
    );
    println!("{NAME}: {place} shows the kernel's display, {mode}");
    loop {
        if let Err(e) = claim::interrupt_wait(irq) {
            die(format_args!("interrupt_wait: {e}"));
        }
        if let Err(e) = g.show(width, height) {
            die(e);
        }
    }
}
