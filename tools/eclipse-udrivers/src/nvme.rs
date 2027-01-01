//! An NVMe controller, served to the kernel as a disk.
//!
//! The kernel leaves every NVMe controller to userspace, having no driver
//! of its own for one (`udriver=nvme@N` names it); it neither brings it up nor so much as resets it until the
//! process that claimed it dies (`zcore_drivers::user`, which clears
//! `CC.EN` then). What the kernel sees is what a virtio disk served from
//! userspace gives it: the same messages on the same FIFO and a window of
//! the driver's DMA memory that the controller reads and writes directly
//! ([`crate::blk`]). Its node is an `nvmeNn1`.
//!
//! One namespace (the first), one I/O queue pair, 512-byte blocks: QEMU's
//! `nvme` and most disks as they come. Everything one read of the FIFO
//! brought goes on the queue at once, with one doorbell, as the virtio
//! disk does; a request longer than the controller takes in one command
//! (`MDTS`) is cut in several.
//!
//! The admin queue is only used while bringing the controller up, and is
//! polled. The I/O completion queue raises interrupt vector 0 when the
//! claim gives an interrupt; without one, it is polled too.

use core::ptr;

use crate::blk::{Backend, Io, Msg, DATA_MAX, NVME_DATA_AT, SECTOR};
use crate::claim;
use crate::hybrid::Hybrid;
use crate::zx::{Handle, Status};
use crate::{now_ns, PAGE};

// Controller registers, by byte offset (NVMe 1.4 §3.1).
const CAP: usize = 0x00;
const INTMS: usize = 0x0c;
const CC: usize = 0x14;
const CSTS: usize = 0x1c;
const AQA: usize = 0x24;
const ASQ: usize = 0x28;
const ACQ: usize = 0x30;
const DOORBELLS: usize = 0x1000;

const CC_EN: u32 = 1;
/// `CC.CSS` 110b: every I/O command set the controller has (`CAP.CSS` bit
/// 6 says it can), so that a zoned namespace answers its own commands --
/// with the NVM set alone it is an ordinary one that has no zones. What
/// Linux selects whenever it can (`NVME_CC_CSS_CSI`).
const CC_CSS_CSI: u32 = 6 << 4;
const CAP_CSS_CSI: u64 = 1 << 43;
/// `IOSQES` 6 (64-byte entries) and `IOCQES` 4 (16-byte entries).
const CC_ENTRY_SIZES: u32 = (6 << 16) | (4 << 20);
const CSTS_RDY: u32 = 1;
const CSTS_CFS: u32 = 2;

// Admin commands (§5).
const ADMIN_CREATE_SQ: u8 = 0x01;
const ADMIN_CREATE_CQ: u8 = 0x05;
const ADMIN_IDENTIFY: u8 = 0x06;
// NVM commands (§6).
const NVM_FLUSH: u8 = 0x00;
const NVM_WRITE: u8 = 0x01;
const NVM_READ: u8 = 0x02;

/// Entries of the admin queues, and of the I/O ones.
const ADMIN_DEPTH: u16 = 16;
const IO_DEPTH: u16 = 64;
/// Commands on the I/O queue at once: fewer than its entries, so it is
/// never full.
pub const MAX_CMDS: usize = 32;
const SQE: usize = 64;
const CQE: usize = 16;
/// The namespace served, the only one.
pub const NSID: u32 = 1;

/// The DMA area, one contiguous VMO: the four queues a page each, a page
/// for what Identify answers, a page of PRP list per command, then the
/// data window ([`DATA_MAX`] bytes) the kernel reads and writes.
pub const DMA_ASQ: usize = 0;
pub const DMA_ACQ: usize = PAGE;
pub const DMA_IOSQ: usize = 2 * PAGE;
pub const DMA_IOCQ: usize = 3 * PAGE;
pub const DMA_IDENTIFY: usize = 4 * PAGE;
pub const DMA_PRP: usize = 5 * PAGE;
pub const DMA_DATA: usize = DMA_PRP + MAX_CMDS * PAGE;
/// After the window, the driver's own buffer for the data of a command
/// passed through, so that the controller is never pointed at the window,
/// where the other requests' data is.
pub const DMA_PASS: usize = DMA_DATA + DATA_MAX;
/// A page nothing reads, and a page of PRP entries that all point at it:
/// where a command passed through finds its data pointers past the end of
/// what the program gave. The command says how much the controller moves,
/// and a controller that moves more than it was given -- a command that lies
/// about its length -- moves it there, never to address 0 or to an
/// address the program wrote in its data.
pub const DMA_SINK: usize = DMA_PASS + DATA_MAX;
pub const DMA_SINK_LIST: usize = DMA_SINK + PAGE;
pub const DMA_SIZE: usize = DMA_SINK_LIST + PAGE;
const _: () = assert!(ADMIN_DEPTH as usize * SQE <= PAGE);
const _: () = assert!(IO_DEPTH as usize * SQE <= PAGE);
const _: () = assert!(MAX_CMDS < IO_DEPTH as usize);
const _: () = assert!(DMA_IDENTIFY < DMA_PRP);

/// How long a wait looks at the completion queue before it sleeps on the
/// interrupt (see [`Hybrid`]).
const DEVICE_LOOK_NS: u64 = 200_000;
/// How long the controller has to become ready, or stop being so, at
/// least: `CAP.TO` may say longer ([`ready_ns`]).
const READY_NS: u64 = 5_000_000_000;
/// How long a batch of commands may go unanswered before the controller is
/// taken for hung: Linux's default (`nvme_core.io_timeout`). The driver
/// then stops serving and exits; the kernel resets the controller and
/// keeps the requests that were out for the next driver, which `init`
/// starts and which brings the controller up from scratch.
pub const IO_TIMEOUT_NS: u64 = 30_000_000_000;
/// How long a sleep on the interrupt lasts at most before a look at
/// `CSTS`: a controller that failed (`CFS`) or left the bus is told within
/// this much, not at the end of [`IO_TIMEOUT_NS`].
const HEALTH_LOOK_NS: u64 = 1_000_000_000;
/// Spins between two looks at the clock in a polled wait.
const SPINS_PER_CLOCK: u32 = 4096;

/// How long to wait for `CSTS.RDY` to follow `CC.EN`: what `CAP.TO` says
/// (in units of 500 ms), but never less than [`READY_NS`].
pub fn ready_ns(cap: u64) -> u64 {
    (((cap >> 24) & 0xff) * 500_000_000).max(READY_NS)
}

/// What is wrong with a controller whose `CSTS` reads `csts`, if anything
/// that no wait will cure: all ones is a read from a function no longer
/// on the bus (surprise removal, a link down), `CFS` a controller that
/// says it has failed.
pub fn broken(csts: u32) -> Option<&'static str> {
    if csts == u32::MAX {
        Some("is gone from the bus (CSTS reads all ones)")
    } else if csts & CSTS_CFS != 0 {
        Some("has failed (CSTS.CFS)")
    } else {
        None
    }
}

/// Bytes one command moves at most, for a controller whose Identify says
/// `mdts` (a power of two in 4 KiB pages, 0 for no limit): never more than
/// the window. A shift as large as the word, or one that moves every bit
/// off its top, was a cap of 0 bytes, and the first request divided by it.
pub fn max_xfer(mdts: u8) -> usize {
    match mdts {
        0 => DATA_MAX,
        m => PAGE
            .checked_shl(m as u32)
            .filter(|&n| n >= PAGE)
            .map_or(DATA_MAX, |n| n.min(DATA_MAX)),
    }
}

/// One submission queue entry, as the controller reads it (§4.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Command {
    pub opcode: u8,
    pub cid: u16,
    pub nsid: u32,
    /// Command dwords 2 and 3.
    pub cdw23: [u32; 2],
    pub prp1: u64,
    pub prp2: u64,
    /// Command dwords 10 to 15.
    pub cdw: [u32; 6],
}

impl Command {
    /// The 64 bytes of the entry.
    pub fn encode(&self) -> [u32; 16] {
        let mut d = [0u32; 16];
        d[0] = self.opcode as u32 | (self.cid as u32) << 16;
        d[1] = self.nsid;
        d[2] = self.cdw23[0];
        d[3] = self.cdw23[1];
        d[6] = self.prp1 as u32;
        d[7] = (self.prp1 >> 32) as u32;
        d[8] = self.prp2 as u32;
        d[9] = (self.prp2 >> 32) as u32;
        d[10..16].copy_from_slice(&self.cdw);
        d
    }

    /// A read or a write of `blocks` 512-byte blocks from `lba`.
    pub fn rw(write: bool, lba: u64, blocks: u32, prp: (u64, u64)) -> Command {
        Command {
            opcode: if write { NVM_WRITE } else { NVM_READ },
            nsid: NSID,
            prp1: prp.0,
            prp2: prp.1,
            cdw: [lba as u32, (lba >> 32) as u32, blocks - 1, 0, 0, 0],
            ..Command::default()
        }
    }
}

/// One completion queue entry (§4.6): the command it answers, whether it
/// went well, and the phase bit that says the entry is new.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Completion {
    pub cid: u16,
    pub sq_head: u16,
    pub phase: bool,
    /// Status code and type; 0 is success.
    pub status: u16,
    /// Dwords 0 and 1: what the command answers, for those that do.
    pub result: u64,
}

impl Completion {
    pub fn decode(d: [u32; 4]) -> Completion {
        Completion {
            result: d[0] as u64 | (d[1] as u64) << 32,
            sq_head: d[2] as u16,
            cid: d[3] as u16,
            phase: d[3] & (1 << 16) != 0,
            status: ((d[3] >> 17) & 0x7fff) as u16,
        }
    }
}

/// The PRP entries of a transfer of `len` bytes at device address `addr`
/// (§4.3): the first, which may start anywhere in its page, and then
/// either nothing, the second page, or the address of `list` -- filled
/// here, at device address `list_addr` -- with every page after the first.
/// `None` when it does not fit one list page.
pub fn prps(addr: u64, len: usize, list: &mut [u64], list_addr: u64) -> Option<(u64, u64)> {
    let page = PAGE as u64;
    let first_end = (addr / page + 1) * page;
    let end = addr + len as u64;
    if end <= first_end {
        return Some((addr, 0));
    }
    let more = (end - first_end).div_ceil(page) as usize;
    if more == 1 {
        return Some((addr, first_end));
    }
    if more > list.len() {
        return None;
    }
    for (i, entry) in list[..more].iter_mut().enumerate() {
        *entry = first_end + i as u64 * page;
    }
    Some((addr, list_addr))
}

/// A request cut in what one command can move: `(sector, bytes, offset)`
/// of each piece, in order.
pub fn pieces(io: &Io, max: usize) -> impl Iterator<Item = (u64, usize, usize)> + '_ {
    let n = if io.is_flush() {
        1
    } else {
        io.len().div_ceil(max)
    };
    (0..n).map(move |k| {
        let at = k * max;
        let len = io.len().saturating_sub(at).min(max);
        (io.sector() + (at / SECTOR) as u64, len, io.off() + at)
    })
}

/// The controller's registers.
struct Regs(*mut u8);

impl Regs {
    fn read32(&self, reg: usize) -> u32 {
        // SAFETY: a register inside the claimed BAR, mapped for good.
        unsafe { ptr::read_volatile(self.0.add(reg).cast::<u32>()) }
    }

    fn write32(&self, reg: usize, v: u32) {
        // SAFETY: as above.
        unsafe { ptr::write_volatile(self.0.add(reg).cast::<u32>(), v) }
    }

    fn read64(&self, reg: usize) -> u64 {
        self.read32(reg) as u64 | (self.read32(reg + 4) as u64) << 32
    }

    fn write64(&self, reg: usize, v: u64) {
        self.write32(reg, v as u32);
        self.write32(reg + 4, (v >> 32) as u32);
    }
}

/// One queue pair: a submission queue and the completion queue it
/// answers on.
struct Pair {
    sq: *mut u8,
    cq: *mut u8,
    depth: u16,
    tail: u16,
    head: u16,
    phase: bool,
    sq_bell: usize,
    cq_bell: usize,
}

impl Pair {
    fn new(sq: *mut u8, cq: *mut u8, depth: u16, qid: usize, stride: usize) -> Pair {
        Pair {
            sq,
            cq,
            depth,
            tail: 0,
            head: 0,
            phase: true,
            sq_bell: DOORBELLS + 2 * qid * stride,
            cq_bell: DOORBELLS + (2 * qid + 1) * stride,
        }
    }

    /// Put `cmd` in the next entry. Nothing is the controller's until
    /// [`ring`](Self::ring).
    fn push(&mut self, cmd: &Command) {
        let d = cmd.encode();
        // SAFETY: entry `tail` of the queue's page.
        unsafe {
            let e = self.sq.add(self.tail as usize * SQE).cast::<u32>();
            for (i, w) in d.iter().enumerate() {
                ptr::write_volatile(e.add(i), *w);
            }
        }
        self.tail = (self.tail + 1) % self.depth;
    }

    fn ring(&self, regs: &Regs) {
        core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
        regs.write32(self.sq_bell, self.tail as u32);
    }

    /// The next completion, if the controller has posted one.
    fn peek(&self) -> Option<Completion> {
        // SAFETY: entry `head` of the completion queue's page.
        let d = unsafe {
            let e = self.cq.add(self.head as usize * CQE).cast::<u32>();
            [0, 1, 2, 3].map(|i| ptr::read_volatile(e.add(i)))
        };
        let c = Completion::decode(d);
        (c.phase == self.phase).then_some(c)
    }

    fn pop(&mut self) {
        self.head += 1;
        if self.head == self.depth {
            self.head = 0;
            self.phase = !self.phase;
        }
    }

    /// Tell the controller the completions taken so far are free.
    fn release(&self, regs: &Regs) {
        regs.write32(self.cq_bell, self.head as u32);
    }
}

/// The disk: the controller, its I/O queues and its DMA memory.
pub struct Nvme {
    regs: Regs,
    /// The admin queues, polled: for the commands passed through to them.
    admin: Pair,
    io: Pair,
    dma: *mut u8,
    daddr: u64,
    interrupt: Option<Handle>,
    look: Hybrid,
    /// Bytes one command moves at most.
    max_xfer: usize,
    capacity: u64,
    has_flush: bool,
}

fn wait_until(what: &str, limit: u64, mut ok: impl FnMut() -> bool) -> Result<(), String> {
    let start = now_ns();
    while !ok() {
        if now_ns() - start > limit {
            return Err(format!("the controller never {what}"));
        }
        std::thread::yield_now();
    }
    Ok(())
}

impl Nvme {
    /// Bring the controller up: a reset, the admin queues, what it is and
    /// what its first namespace is, and the one I/O queue pair.
    ///
    /// # Safety
    /// `regs` is the claimed BAR, mapped for good; `dma` is [`DMA_SIZE`]
    /// bytes of DMA memory the controller sees at `daddr`, zeroed, mapped
    /// for as long as the `Nvme` lives and touched by nobody else but the
    /// controller and, in the data window, the kernel.
    pub unsafe fn new(
        regs: *mut u8,
        dma: *mut u8,
        daddr: u64,
        interrupt: Option<Handle>,
    ) -> Result<Nvme, String> {
        let regs = Regs(regs);
        let cap = regs.read64(CAP);
        let stride = 4usize << ((cap >> 32) & 0xf);
        let ready = ready_ns(cap);
        let mpsmin = (cap >> 48) & 0xf;
        if mpsmin != 0 {
            return Err(format!(
                "the controller's smallest page is 2^{} bytes",
                12 + mpsmin
            ));
        }
        let mqes = (cap & 0xffff) as u16 + 1;
        if mqes < IO_DEPTH {
            return Err(format!(
                "the controller's queues hold {mqes} entries at most"
            ));
        }
        // Whatever the firmware or a driver before this one left running.
        regs.write32(CC, regs.read32(CC) & !CC_EN);
        wait_until("stopped", ready, || regs.read32(CSTS) & CSTS_RDY == 0)?;
        let aqa = (ADMIN_DEPTH as u32 - 1) << 16 | (ADMIN_DEPTH as u32 - 1);
        regs.write32(AQA, aqa);
        regs.write64(ASQ, daddr + DMA_ASQ as u64);
        regs.write64(ACQ, daddr + DMA_ACQ as u64);
        // Pin-based and single-message MSI interrupts can be masked: none
        // while the admin queue is polled.
        regs.write32(INTMS, u32::MAX);
        let css = if cap & CAP_CSS_CSI != 0 { CC_CSS_CSI } else { 0 };
        regs.write32(CC, CC_ENTRY_SIZES | css | CC_EN);
        wait_until("became ready", ready, || {
            regs.read32(CSTS) & (CSTS_RDY | CSTS_CFS) != 0
        })?;
        if regs.read32(CSTS) & CSTS_CFS != 0 {
            return Err("the controller failed as it started (CSTS.CFS)".into());
        }
        let mut admin = Pair::new(dma.add(DMA_ASQ), dma.add(DMA_ACQ), ADMIN_DEPTH, 0, stride);
        let identify = daddr + DMA_IDENTIFY as u64;
        let ident = |admin: &mut Pair, cns: u32, nsid: u32| -> Result<[u8; PAGE], String> {
            let cmd = Command {
                opcode: ADMIN_IDENTIFY,
                nsid,
                prp1: identify,
                cdw: [cns, 0, 0, 0, 0, 0],
                ..Command::default()
            };
            admin_call(&regs, admin, &cmd)?;
            let mut page = [0u8; PAGE];
            ptr::copy_nonoverlapping(dma.add(DMA_IDENTIFY), page.as_mut_ptr(), PAGE);
            Ok(page)
        };
        let ctrl = ident(&mut admin, 1, 0)?;
        let mdts = ctrl[77];
        let has_flush = ctrl[525] & 1 != 0;
        let namespaces = u32::from_le_bytes(ctrl[516..520].try_into().unwrap());
        if namespaces < NSID {
            return Err("the controller has no namespace".into());
        }
        let ns = ident(&mut admin, 0, NSID)?;
        let blocks = u64::from_le_bytes(ns[0..8].try_into().unwrap());
        let format = (ns[26] & 0xf) as usize;
        let lbaf = u32::from_le_bytes(ns[128 + 4 * format..132 + 4 * format].try_into().unwrap());
        let lbads = (lbaf >> 16) & 0xff;
        if lbads != 9 {
            return Err(format!(
                "namespace {NSID} has blocks of 2^{lbads} bytes; this driver serves 512"
            ));
        }
        let max_xfer = max_xfer(mdts);
        // The I/O completion queue, with vector 0 when there is an
        // interrupt to sleep on; then its submission queue.
        let ien = interrupt.is_some() as u32;
        let qsize = (IO_DEPTH as u32 - 1) << 16;
        admin_call(
            &regs,
            &mut admin,
            &Command {
                opcode: ADMIN_CREATE_CQ,
                prp1: daddr + DMA_IOCQ as u64,
                cdw: [qsize | 1, (ien << 1) | 1, 0, 0, 0, 0],
                ..Command::default()
            },
        )?;
        admin_call(
            &regs,
            &mut admin,
            &Command {
                opcode: ADMIN_CREATE_SQ,
                prp1: daddr + DMA_IOSQ as u64,
                cdw: [qsize | 1, 1 << 16 | 1, 0, 0, 0, 0],
                ..Command::default()
            },
        )?;
        if interrupt.is_some() {
            // Vector 0, the only one: INTMC.
            regs.write32(INTMS + 4, 1);
        }
        Ok(Nvme {
            io: Pair::new(dma.add(DMA_IOSQ), dma.add(DMA_IOCQ), IO_DEPTH, 1, stride),
            admin,
            regs,
            dma,
            daddr,
            interrupt,
            look: Hybrid::new(true),
            max_xfer,
            capacity: blocks,
            has_flush,
        })
    }

    /// Bytes one command moves at most.
    pub fn max_xfer(&self) -> usize {
        self.max_xfer
    }

    /// The command for one piece of a request, its PRP list (if it needs
    /// one) in the page of command `slot`.
    fn command(&mut self, io: &Io, piece: (u64, usize, usize), slot: usize) -> Command {
        if io.is_flush() {
            return Command {
                opcode: NVM_FLUSH,
                nsid: NSID,
                ..Command::default()
            };
        }
        let (sector, len, off) = piece;
        let list_off = DMA_PRP + slot * PAGE;
        // SAFETY: the command's own page of the PRP lists.
        let list = unsafe {
            core::slice::from_raw_parts_mut(self.dma.add(list_off).cast::<u64>(), PAGE / 8)
        };
        let addr = self.daddr + (DMA_DATA + off) as u64;
        let prp = prps(addr, len, list, self.daddr + list_off as u64)
            .expect("a piece is at most DATA_MAX, which one list page holds");
        Command::rw(!io.is_read(), sector, (len / SECTOR) as u32, prp)
    }

    /// Whether the controller can still answer: `IO`, said on the
    /// console, when it cannot ([`broken`]).
    fn healthy(&self) -> Result<(), Status> {
        match broken(self.regs.read32(CSTS)) {
            None => Ok(()),
            Some(why) => {
                println!("udrv-nvme: the controller {why}; giving it up");
                Err(Status::IO)
            }
        }
    }

    /// Nothing answered `want` commands in [`IO_TIMEOUT_NS`]: `TIMED_OUT`,
    /// said on the console.
    fn hung(&self, want: usize) -> Status {
        if self.healthy().is_err() {
            return Status::IO;
        }
        println!(
            "udrv-nvme: {want} command(s) unanswered after {} s (CSTS {:#x}); giving the controller up",
            IO_TIMEOUT_NS / 1_000_000_000,
            self.regs.read32(CSTS)
        );
        Status::TIMED_OUT
    }

    /// Wait for `want` completions, a look first when looks have been
    /// paying, then asleep on the interrupt; `on` is told each one. A
    /// controller that answers none of them in [`IO_TIMEOUT_NS`], fails or
    /// leaves the bus ends the wait with an error, and the serving with it.
    fn reap(&mut self, mut want: usize, mut on: impl FnMut(Completion)) -> Result<(), Status> {
        let started = now_ns();
        let deadline = started + IO_TIMEOUT_NS;
        let mut looking = self.interrupt.is_none() || self.look.try_look();
        let mut turns = 1u32;
        // Completions taken since the head doorbell was last written.
        let mut unreleased = false;
        while want > 0 {
            while let Some(c) = self.io.peek() {
                self.io.pop();
                unreleased = true;
                on(c);
                want -= 1;
                if want == 0 {
                    break;
                }
            }
            if want == 0 {
                break;
            }
            match self.interrupt {
                Some(irq) if !looking => {
                    // The entries taken so far go back before the sleep. With
                    // pin-based or single-message MSI interrupts the
                    // controller holds the vector asserted while any entry is
                    // unacknowledged, and sends no new message for the
                    // completions still to come until the head doorbell
                    // clears it (NVMe 1.4 §7.5.1.1): a batch answered in two
                    // goes slept through to the health look, a second later.
                    // A level line stayed up and woke the wait at once, over
                    // and over.
                    if unreleased {
                        self.io.release(&self.regs);
                        unreleased = false;
                    }
                    let now = now_ns();
                    if now >= deadline {
                        return Err(self.hung(want));
                    }
                    match claim::interrupt_wait_for(irq, (deadline - now).min(HEALTH_LOOK_NS)) {
                        Ok(()) => {}
                        // A second without a word, or a signal: is it
                        // still there?
                        Err(Status::TIMED_OUT) | Err(Status::INTERNAL_INTR_RETRY) => {
                            self.healthy()?
                        }
                        Err(e) => return Err(e),
                    }
                }
                _ => {
                    if turns.is_multiple_of(SPINS_PER_CLOCK) {
                        let now = now_ns();
                        if looking && self.interrupt.is_some() && now - started >= DEVICE_LOOK_NS {
                            self.look.done(false);
                            looking = false;
                        } else if now >= deadline {
                            return Err(self.hung(want));
                        }
                    }
                    turns = turns.wrapping_add(1);
                    core::hint::spin_loop();
                }
            }
        }
        if looking && self.interrupt.is_some() {
            self.look.done(true);
        }
        if unreleased {
            self.io.release(&self.regs);
        }
        Ok(())
    }
}

/// One admin command, polled until it is answered or `limit` ns are gone:
/// its completion.
fn admin_answer(regs: &Regs, admin: &mut Pair, cmd: &Command, limit: u64) -> Option<Completion> {
    admin.push(cmd);
    admin.ring(regs);
    let start = now_ns();
    let mut turns = 0u32;
    let c = loop {
        if let Some(c) = admin.peek() {
            break c;
        }
        turns = turns.wrapping_add(1);
        if turns.is_multiple_of(SPINS_PER_CLOCK) {
            if now_ns() - start > limit {
                return None;
            }
            // Long ones (a format, a sanitize) give the CPU away meanwhile.
            if now_ns() - start > DEVICE_LOOK_NS {
                std::thread::yield_now();
            }
        }
        core::hint::spin_loop();
    };
    admin.pop();
    admin.release(regs);
    Some(c)
}

/// One admin command, polled until it is answered.
fn admin_call(regs: &Regs, admin: &mut Pair, cmd: &Command) -> Result<(), String> {
    let Some(c) = admin_answer(regs, admin, cmd, READY_NS) else {
        return Err(format!(
            "admin command {:#x} was never answered",
            cmd.opcode
        ));
    };
    if c.status != 0 {
        return Err(format!(
            "admin command {:#x} failed: status {:#x}",
            cmd.opcode, c.status
        ));
    }
    Ok(())
}

/// Admin commands a program may not pass through: those that make, take
/// away or wait on the driver's own queues, which it would lose track of.
pub fn admin_refused(opcode: u8) -> bool {
    // Delete and create I/O SQ, delete and create I/O CQ, abort,
    // asynchronous event request, doorbell buffer config.
    matches!(opcode, 0x00 | 0x01 | 0x04 | 0x05 | 0x08 | 0x0c | 0x7c)
}

/// Where an [`blk::OP_NVME`](crate::blk::OP_NVME) message's entry and data
/// are: `(window offset of the entry, data bytes)`, or the status that
/// refuses it.
/// The bytes a command moves, when its opcode is one whose length this
/// driver can tell from the command (NVMe 2.0 NVM and ZNS command sets, on
/// 512-byte blocks): read, write, compare and zone append count blocks in
/// `CDW12`, dataset management 16-byte ranges in `CDW10`, zone management
/// receive dwords in `CDW12`; a zone management send carries data only to
/// set a zone's extension, which this driver does not offer.
pub fn io_length(d: &[u32; 16]) -> Option<usize> {
    let blocks = || ((d[12] & 0xffff) as usize + 1) * SECTOR;
    match d[0] as u8 {
        0x01 | 0x02 | 0x05 | 0x7d => Some(blocks()),
        0x09 => Some(((d[10] & 0xff) as usize + 1) * 16),
        0x7a => Some((d[12] as usize + 1) * 4),
        0x79 if d[13] & 0xff != 0x10 => Some(0),
        // Flush, write zeroes, verify: no data.
        0x00 | 0x08 | 0x0c => Some(0),
        _ => None,
    }
}

pub fn passthru_place(m: &Msg, max_xfer: usize) -> Result<(usize, usize), Status> {
    let (off, len) = (m.buf_off as usize, m.sectors as usize);
    let room = DATA_MAX
        .checked_sub(off)
        .and_then(|r| r.checked_sub(NVME_DATA_AT));
    if m.sector & !1 != 0 || !off.is_multiple_of(PAGE) || room.is_none_or(|r| len > r) {
        return Err(Status::OUT_OF_RANGE);
    }
    if len > max_xfer {
        return Err(Status::INVALID_ARGS);
    }
    Ok((off, len))
}

impl Nvme {
    /// The command a program asked for, as the controller gets it: its
    /// opcode, namespace and command dwords, with this driver's data
    /// pointers to the first `len` bytes of [`DMA_PASS`] (its list in the
    /// page of command 0) and to [`DMA_SINK`] past them, no metadata
    /// pointer, and PRPs, not SGLs (`PSDT` and `FUSE` cleared).
    fn passthru_command(&mut self, d: &[u32; 16], len: usize) -> Command {
        let mut cmd = Command {
            opcode: d[0] as u8,
            nsid: d[1],
            cdw23: [d[2], d[3]],
            ..Command::default()
        };
        cmd.cdw.copy_from_slice(&d[10..16]);
        let sink = self.daddr + DMA_SINK as u64;
        let sink_list = self.daddr + DMA_SINK_LIST as u64;
        // SAFETY: the page of command 0's PRP list, and the sink's.
        let (list, sinks) = unsafe {
            (
                core::slice::from_raw_parts_mut(self.dma.add(DMA_PRP).cast::<u64>(), PAGE / 8),
                core::slice::from_raw_parts_mut(self.dma.add(DMA_SINK_LIST).cast::<u64>(), PAGE / 8),
            )
        };
        // Rewritten each time: a controller that took the sink list for a
        // data page wrote over it.
        sinks.fill(sink);
        list.fill(sink);
        if len == 0 {
            cmd.prp1 = sink;
            cmd.prp2 = sink_list;
            return cmd;
        }
        let addr = self.daddr + DMA_PASS as u64;
        let prp = prps(addr, len, list, self.daddr + DMA_PRP as u64)
            .expect("the data is at most DATA_MAX, which one list page holds");
        cmd.prp1 = prp.0;
        cmd.prp2 = if prp.1 == 0 { sink_list } else { prp.1 };
        cmd
    }
}

impl Backend for Nvme {
    fn capacity(&self) -> u64 {
        self.capacity
    }

    fn has_flush(&self) -> bool {
        self.has_flush
    }

    /// Between two batches, so the I/O queue is empty: the command goes
    /// on it alone, as command 0, or on the admin queue.
    fn passthru(&mut self, m: &mut Msg) -> Result<(), Status> {
        let (off, len) = match passthru_place(m, self.max_xfer) {
            Ok(place) => place,
            Err(status) => {
                m.status = status.0 as i64;
                return Ok(());
            }
        };
        // SAFETY: the entry's 64 bytes, inside the data window (checked).
        let entry = unsafe { self.dma.add(DMA_DATA + off).cast::<u32>() };
        // SAFETY: as above.
        let d: [u32; 16] = core::array::from_fn(|i| unsafe { ptr::read_volatile(entry.add(i)) });
        let admin = m.sector & 1 != 0;
        if admin && admin_refused(d[0] as u8) {
            m.status = Status::NOT_SUPPORTED.0 as i64;
            return Ok(());
        }
        // A command that says it moves other than what it was given goes
        // no further: the controller goes by what it says.
        if !admin && io_length(&d).is_some_and(|n| n != len) {
            m.status = Status::INVALID_ARGS.0 as i64;
            return Ok(());
        }
        let cmd = self.passthru_command(&d, len);
        // SAFETY: the window's data of this command (checked), and the
        // driver's own buffer, `max_xfer` long at least: neither is the
        // controller's while no command is out.
        unsafe {
            let data = self.dma.add(DMA_DATA + off + NVME_DATA_AT);
            let pass = self.dma.add(DMA_PASS);
            ptr::copy_nonoverlapping(data, pass, len);
        }
        let c = if admin {
            match admin_answer(&self.regs, &mut self.admin, &cmd, IO_TIMEOUT_NS) {
                Some(c) => c,
                None => return Err(self.hung(1)),
            }
        } else {
            self.io.push(&cmd);
            self.io.ring(&self.regs);
            let mut got = None;
            self.reap(1, |c| got = Some(c))?;
            got.expect("reap took one")
        };
        // SAFETY: as above.
        unsafe {
            ptr::copy_nonoverlapping(
                self.dma.add(DMA_PASS),
                self.dma.add(DMA_DATA + off + NVME_DATA_AT),
                len,
            );
            ptr::write_volatile(entry, c.result as u32);
            ptr::write_volatile(entry.add(1), (c.result >> 32) as u32);
        }
        m.status = c.status as i64;
        Ok(())
    }

    fn run(&mut self, ios: &[Io], done: &mut [bool]) -> Result<(), Status> {
        done.iter_mut().for_each(|d| *d = true);
        // Every piece of every request, `MAX_CMDS` at a time: the request
        // each command is a piece of, by its command id.
        let mut of = [0usize; MAX_CMDS];
        let mut n = 0;
        let max = self.max_xfer;
        let send = |nvme: &mut Nvme, of: &[usize], done: &mut [bool]| -> Result<(), Status> {
            nvme.io.ring(&nvme.regs);
            nvme.reap(of.len(), |c| {
                if c.status != 0 {
                    if let Some(&i) = of.get(c.cid as usize) {
                        done[i] = false;
                    }
                }
            })
        };
        for (i, io) in ios.iter().enumerate() {
            for piece in pieces(io, max) {
                if n == MAX_CMDS {
                    send(self, &of[..n], done)?;
                    n = 0;
                }
                let mut cmd = self.command(io, piece, n);
                cmd.cid = n as u16;
                self.io.push(&cmd);
                of[n] = i;
                n += 1;
            }
        }
        if n > 0 {
            send(self, &of[..n], done)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blk::{check, Msg, OP_FLUSH, OP_READ, OP_WRITE};

    const P: u64 = PAGE as u64;

    #[test]
    fn a_command_is_the_sixty_four_bytes_the_controller_reads() {
        let c = Command::rw(true, 0x1_0000_0002, 8, (0x5000, 0x6000));
        let d = Command { cid: 7, ..c }.encode();
        assert_eq!(d[0], NVM_WRITE as u32 | 7 << 16);
        assert_eq!(d[1], NSID);
        assert_eq!((d[6], d[7], d[8], d[9]), (0x5000, 0, 0x6000, 0));
        assert_eq!((d[10], d[11]), (2, 1), "the LBA, low then high");
        assert_eq!(d[12], 7, "the count is zero-based");
        assert_eq!(Command::rw(false, 0, 1, (0, 0)).opcode, NVM_READ);
    }

    #[test]
    fn a_completion_says_which_command_how_it_went_and_whether_it_is_new() {
        let c = Completion::decode([0, 0, 0x0001_0005, 0x0003_0009]);
        assert_eq!((c.cid, c.sq_head, c.phase, c.status), (9, 5, true, 1));
        let c = Completion::decode([0, 0, 0, 0x0000_0004]);
        assert_eq!((c.cid, c.phase, c.status), (4, false, 0));
    }

    #[test]
    fn a_transfer_in_one_page_needs_one_pointer_and_in_two_the_second_page() {
        let mut list = [0u64; 512];
        assert_eq!(
            prps(0x10_0000, 4096, &mut list, 0x9000),
            Some((0x10_0000, 0))
        );
        assert_eq!(
            prps(0x10_0200, 512, &mut list, 0x9000),
            Some((0x10_0200, 0))
        );
        // Off the start of its page: its end is in the next one.
        assert_eq!(
            prps(0x10_0200, 4096, &mut list, 0x9000),
            Some((0x10_0200, 0x10_1000))
        );
        assert_eq!(
            prps(0x10_0000, 8192, &mut list, 0x9000),
            Some((0x10_0000, 0x10_1000))
        );
        assert_eq!(list[0], 0, "no list for two pages");
    }

    #[test]
    fn a_longer_transfer_has_every_page_after_the_first_in_a_list() {
        let mut list = [0u64; 512];
        assert_eq!(
            prps(0x10_0000, 64 * 1024, &mut list, 0x9000),
            Some((0x10_0000, 0x9000))
        );
        assert_eq!(
            &list[..15],
            &(1..16).map(|i| 0x10_0000 + i * P).collect::<Vec<_>>()[..]
        );
        assert_eq!(list[15], 0);
        // A megabyte, which is the window: one list page holds it.
        assert!(prps(0x10_0000, DATA_MAX, &mut list, 0x9000).is_some());
        let mut short = [0u64; 3];
        assert_eq!(prps(0x10_0000, 5 * PAGE, &mut short, 0x9000), None);
    }

    fn io(op: u32, sector: u64, sectors: u32, off: u32) -> Io {
        let m = Msg {
            op,
            sectors,
            sector,
            buf_off: off,
            ..Msg::default()
        };
        check(&m, 1 << 20).unwrap()
    }

    #[test]
    fn a_request_longer_than_one_command_is_cut_in_pieces() {
        let big = io(OP_WRITE, 100, 256, 4096); // 128 KiB
        let p: Vec<_> = pieces(&big, 64 * 1024).collect();
        assert_eq!(p, [(100, 65536, 4096), (228, 65536, 4096 + 65536)]);
        let odd = io(OP_READ, 0, 130, 0); // 65 KiB
        let p: Vec<_> = pieces(&odd, 64 * 1024).collect();
        assert_eq!(p, [(0, 65536, 0), (128, 1024, 65536)]);
        let small = io(OP_READ, 9, 8, 0);
        assert_eq!(pieces(&small, 64 * 1024).count(), 1);
        let flush = io(OP_FLUSH, 0, 0, 0);
        assert_eq!(
            pieces(&flush, 64 * 1024).count(),
            1,
            "a flush is one command"
        );
    }

    #[test]
    fn mdts_is_pages_as_a_power_of_two_capped_at_the_window() {
        assert_eq!(max_xfer(0), DATA_MAX, "no limit");
        assert_eq!(max_xfer(1), 2 * PAGE);
        assert_eq!(max_xfer(5), 128 * 1024);
        assert_eq!(max_xfer(8), DATA_MAX);
        assert_eq!(max_xfer(9), DATA_MAX);
        // Shifts that would take every bit off the top, or the whole word.
        for m in [52, 53, 63, 64, 200, 255] {
            assert_eq!(max_xfer(m), DATA_MAX, "mdts {m}");
        }
    }

    #[test]
    fn the_ready_wait_is_what_cap_to_says_but_never_under_five_seconds() {
        assert_eq!(ready_ns(0), READY_NS);
        assert_eq!(ready_ns(4 << 24), READY_NS, "2 s is under the floor");
        assert_eq!(ready_ns(0x3c << 24 | 0xffff), 30_000_000_000);
        assert_eq!(ready_ns(0xff << 24), 127_500_000_000);
    }

    #[test]
    fn a_controller_that_failed_or_left_the_bus_is_told_apart_from_a_slow_one() {
        assert_eq!(broken(CSTS_RDY), None, "ready and well");
        assert_eq!(broken(0), None, "not ready is not broken");
        assert!(broken(CSTS_RDY | CSTS_CFS).unwrap().contains("CFS"));
        assert!(broken(u32::MAX).unwrap().contains("bus"));
    }

    fn nvme_msg(buf_off: u32, bytes: u32, admin: bool) -> Msg {
        Msg {
            op: crate::blk::OP_NVME,
            sectors: bytes,
            buf_off,
            sector: admin as u64,
            ..Msg::default()
        }
    }

    #[test]
    fn a_passed_through_command_has_its_entry_and_data_inside_the_window() {
        let max = 512 * 1024;
        assert_eq!(passthru_place(&nvme_msg(0, 4096, false), max), Ok((0, 4096)));
        assert_eq!(passthru_place(&nvme_msg(65536, 0, true), max), Ok((65536, 0)));
        let last = (DATA_MAX - NVME_DATA_AT - PAGE) as u32;
        assert!(passthru_place(&nvme_msg(last, PAGE as u32, false), max).is_ok());
        // Past the window, off a page, flags nobody defined.
        let out = Err(Status::OUT_OF_RANGE);
        assert_eq!(passthru_place(&nvme_msg(last, PAGE as u32 + 1, false), max), out);
        assert_eq!(passthru_place(&nvme_msg(DATA_MAX as u32, 0, false), max), out);
        assert_eq!(passthru_place(&nvme_msg(100, 512, false), max), out);
        assert_eq!(passthru_place(&nvme_msg(u32::MAX & !4095, 0, false), max), out);
        let mut m = nvme_msg(0, 512, false);
        m.sector = 2;
        assert_eq!(passthru_place(&m, max), out);
        // More than one command moves: the controller would refuse it.
        assert_eq!(
            passthru_place(&nvme_msg(0, max as u32 + 512, false), max),
            Err(Status::INVALID_ARGS)
        );
    }

    #[test]
    fn the_length_a_command_moves_is_told_from_its_dwords() {
        let mut d = [0u32; 16];
        d[0] = 0x02;
        d[12] = 15;
        assert_eq!(io_length(&d), Some(8192), "16 blocks of 512");
        d[12] = 0x4000_000f; // the flags above the count do not count
        assert_eq!(io_length(&d), Some(8192));
        d[0] = 0x7a;
        d[12] = 1023;
        assert_eq!(io_length(&d), Some(4096), "1024 dwords");
        d[0] = 0x79;
        d[13] = 0x104;
        assert_eq!(io_length(&d), Some(0), "reset all: no data");
        d[13] = 0x10;
        assert_eq!(io_length(&d), None, "an extension: not told");
        d[0] = 0x09;
        d[10] = 1;
        assert_eq!(io_length(&d), Some(32), "two ranges");
        d[0] = 0x92;
        assert_eq!(io_length(&d), None, "vendor specific");
    }

    #[test]
    fn a_program_cannot_take_the_driver_s_queues_away() {
        for op in [0x00, 0x01, 0x04, 0x05, 0x08, 0x0c, 0x7c] {
            assert!(admin_refused(op), "{op:#x}");
        }
        // Identify, get log page, get/set features, format.
        for op in [0x06, 0x02, 0x0a, 0x09, 0x80] {
            assert!(!admin_refused(op), "{op:#x}");
        }
    }

    /// An `Nvme` over a DMA area in memory, for what builds commands and
    /// touches no register.
    fn over(mem: &mut [u8], daddr: u64) -> Nvme {
        let dma = mem.as_mut_ptr();
        // SAFETY: the pointers are inside `mem`; nothing here rings a
        // doorbell or reads a register.
        unsafe {
            Nvme {
                regs: Regs(core::ptr::null_mut()),
                admin: Pair::new(dma.add(DMA_ASQ), dma.add(DMA_ACQ), ADMIN_DEPTH, 0, 4),
                io: Pair::new(dma.add(DMA_IOSQ), dma.add(DMA_IOCQ), IO_DEPTH, 1, 4),
                dma,
                daddr,
                interrupt: None,
                look: Hybrid::new(true),
                max_xfer: DATA_MAX,
                capacity: 0,
                has_flush: false,
            }
        }
    }

    /// What a program passes through reaches the controller as it asked,
    /// opcode, namespace, dwords 2-3 and 10-15, and nothing of it that
    /// would make the controller read or write where the driver does not
    /// say: its CID, FUSE and PSDT bits, metadata pointer and PRPs are the
    /// program's numbers, not the driver's memory.
    #[test]
    fn a_passed_through_command_keeps_the_programs_dwords_and_the_drivers_pointers() {
        let daddr = 0x4000_0000u64;
        let mut mem = vec![0u8; DMA_SIZE];
        let mut nvme = over(&mut mem, daddr);
        let mut d = [0u32; 16];
        // Read, FUSE 3, PSDT 2 (SGL), CID 0xabcd.
        d[0] = 0x02 | 3 << 8 | 2 << 14 | 0xabcd << 16;
        d[1] = 5;
        d[2] = 0x11;
        d[3] = 0x22;
        // Metadata pointer and PRPs of the program's own address space.
        d[4..10].copy_from_slice(&[0xdead_0000, 0xdead, 0xbeef_0000, 0xbeef, 0xcafe_0000, 0xcafe]);
        d[10..16].copy_from_slice(&[10, 11, 12, 13, 14, 15]);
        let sink = daddr + DMA_SINK as u64;
        let sink_list = daddr + DMA_SINK_LIST as u64;
        let pass = daddr + DMA_PASS as u64;

        let e = nvme.passthru_command(&d, 0).encode();
        assert_eq!(e[0], 0x02, "opcode only: no CID, FUSE or PSDT");
        assert_eq!(&e[1..4], &[5, 0x11, 0x22]);
        assert_eq!((e[4], e[5]), (0, 0), "no metadata pointer");
        assert_eq!(&e[10..16], &[10, 11, 12, 13, 14, 15]);
        // No data: whatever the controller moves goes to the sink.
        let prp = |e: &[u32; 16]| (e[6] as u64 | (e[7] as u64) << 32, e[8] as u64 | (e[9] as u64) << 32);
        assert_eq!(prp(&e), (sink, sink_list));

        // One page, two, and three (a list in command 0's page).
        let e = nvme.passthru_command(&d, 512).encode();
        assert_eq!(prp(&e), (pass, sink_list));
        let e = nvme.passthru_command(&d, 2 * PAGE).encode();
        assert_eq!(prp(&e), (pass, pass + P));
        let e = nvme.passthru_command(&d, 3 * PAGE).encode();
        assert_eq!(prp(&e), (pass, daddr + DMA_PRP as u64));
        let list = |i: usize| {
            let at = DMA_PRP + 8 * i;
            u64::from_le_bytes(mem[at..at + 8].try_into().unwrap())
        };
        drop(nvme);
        assert_eq!((list(0), list(1)), (pass + P, pass + 2 * P));
        assert_eq!(list(2), sink, "past the data, the list points at the sink");
        let sinks = |i: usize| {
            let at = DMA_SINK_LIST + 8 * i;
            u64::from_le_bytes(mem[at..at + 8].try_into().unwrap())
        };
        assert!((0..PAGE / 8).all(|i| sinks(i) == sink), "the sink list is all sink");
    }

    /// A flush names the namespace (an NSID of 0 is refused, and
    /// `FFFFFFFFh` would flush every one), and a write piece is the write
    /// of its sectors from its place in the window.
    #[test]
    fn the_driver_s_own_commands_name_namespace_1_and_the_window() {
        let daddr = 0x4000_0000u64;
        let mut mem = vec![0u8; DMA_SIZE];
        let mut nvme = over(&mut mem, daddr);
        let flush = io(OP_FLUSH, 0, 0, 0);
        let e = nvme.command(&flush, (0, 0, 0), 0).encode();
        assert_eq!((e[0], e[1]), (NVM_FLUSH as u32, 1));
        assert_eq!(&e[6..10], &[0, 0, 0, 0], "a flush moves no data");
        let w = io(OP_WRITE, 0x1_0002, 8, 4096);
        let e = nvme.command(&w, (0x1_0002, 4096, 4096), 3).encode();
        assert_eq!((e[0] as u8, e[1]), (NVM_WRITE, 1));
        assert_eq!((e[10], e[11], e[12]), (0x1_0002, 0, 7));
        let at = daddr + (DMA_DATA + 4096) as u64;
        assert_eq!((e[6] as u64 | (e[7] as u64) << 32, e[8]), (at, 0));
    }

    #[test]
    fn a_completion_carries_its_two_result_dwords() {
        let c = Completion::decode([0x1234_5678, 0x9abc_def0, 0, 0x0001_0000]);
        assert_eq!(c.result, 0x9abc_def0_1234_5678);
        let d = Command {
            cdw23: [7, 8],
            ..Command::default()
        }
        .encode();
        assert_eq!((d[2], d[3]), (7, 8));
    }

    #[test]
    fn the_dma_area_has_room_for_every_command_s_list() {
        assert_eq!(DMA_DATA % PAGE, 0);
        assert_eq!(DMA_PASS, DMA_DATA + DATA_MAX);
        assert_eq!(DMA_SINK, DMA_PASS + DATA_MAX);
        assert_eq!(DMA_SIZE, DMA_SINK_LIST + PAGE);
        assert!(max_xfer(0) <= DATA_MAX, "the passthrough buffer holds any command");
    }
}
