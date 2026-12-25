//! AHCI (Advanced Host Controller Interface) Driver for Eclipse OS 2
//!
//! Adapted from the previous Eclipse OS AHCI driver to work with the new
//! zCore-based driver architecture.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::hint::spin_loop;
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{fence, Ordering};

use crate::builder::IoMapper;
use crate::bus::pci_drivers::PciDriver;
use crate::bus::{drivers_dma_alloc, drivers_timer_now_as_micros, phys_to_virt, virt_to_phys};
use crate::scheme::{BlockScheme, Scheme};
use crate::{Device, DeviceError, DeviceResult};
use alloc::sync::Arc;
use pci::{PCIDevice, BAR};

use lock::Mutex;

// --- HBA global register offsets ---
const HBA_CAP: usize = 0x00; // HBA Capabilities (bit 31 = S64A: 64-bit addressing)
const HBA_GHC: usize = 0x04;
const HBA_PI: usize = 0x0C;
const HBA_BOHC: usize = 0x28; // BIOS/OS Handoff Control and Status

const GHC_AE: u32 = 1 << 31;
const GHC_HR: u32 = 1 << 0;

// BOHC bits (AHCI spec §10.6)
const BOHC_BOS: u32 = 1 << 0; // BIOS Owns Semaphore
const BOHC_OOS: u32 = 1 << 1; // OS Owns Semaphore
const BOHC_BB: u32 = 1 << 4; // BIOS Busy

// --- Per-port register offsets ---
const PORT_CLB: usize = 0x00;
const PORT_CLBU: usize = 0x04;
const PORT_FB: usize = 0x08;
const PORT_FBU: usize = 0x0C;
const PORT_IS: usize = 0x10;
const PORT_IE: usize = 0x14;
const PORT_CMD: usize = 0x18;
const PORT_TFD: usize = 0x20;
const PORT_SIG: usize = 0x24;
const PORT_SSTS: usize = 0x28;
const PORT_SCTL: usize = 0x2C;
const PORT_SERR: usize = 0x30;
const PORT_CI: usize = 0x38;

// PxIS fatal/error bits that mean the command did not transfer data correctly,
// mirroring what Linux's libata treats as errors requiring a port reset:
//   bit 30 TFES — Task File Error Status (device reported an error in the FIS)
//   bit 29 HBFS — Host Bus Fatal Error (split/transaction error on the bus)
//   bit 28 HBDS — Host Bus Data Error  (DMA data transfer error)
//   bit 27 IFS  — Interface Fatal Error (SATA link/transport fatal error)
// The old code only checked TFES, so a host-bus / interface data error on a
// large multi-command transfer could complete with CI cleared and slip through
// as a silent success. Catch all four.
const PXIS_TFES: u32 = 1 << 30;

/// Who failed a command (see `AhciPort::exec_cmd_failure`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CmdFailure {
    /// The device answered with its status ERR bit: TFES in `PxIS`, or ERR
    /// in `PxTFD`. Linux's `AC_ERR_DEV`.
    Device,
    /// A timeout, or an interface or host-bus error: the command, or its
    /// answer, did not make it.
    Transport,
}

/// Whether the device itself reported the error, from `PxIS` and `PxTFD`.
fn self_reported(is: u32, tfd: u32) -> bool {
    is & PXIS_TFES != 0 || tfd & ATA_DEV_ERR as u32 != 0
}
const PXIS_ERR_MASK: u32 = (1 << 30) | (1 << 29) | (1 << 28) | (1 << 27);

const CMD_ST: u32 = 1 << 0;
const CMD_SUD: u32 = 1 << 1;
const CMD_POD: u32 = 1 << 2;
const CMD_FRE: u32 = 1 << 4;
const CMD_FR: u32 = 1 << 14;
const CMD_CR: u32 = 1 << 15;

const ATA_DEV_BUSY: u8 = 0x80;
const ATA_DEV_DRQ: u8 = 0x08;
// PxTFD status byte ERR bit. After a command completes, a device that failed
// leaves ERR set in the task-file status even in the (rare) case the latched
// PxIS.TFES interrupt bit was not observed. LK checks this directly; we add it
// as a belt-and-suspenders completion check alongside the PxIS error mask.
const ATA_DEV_ERR: u8 = 0x01;

const HBA_SIG_ATA: u32 = 0x0000_0101;
const FIS_TYPE_REG_H2D: u8 = 0x27;

const ATA_CMD_READ_DMA_EXT: u8 = 0x25;
const ATA_CMD_WRITE_DMA_EXT: u8 = 0x35;
const ATA_CMD_READ_DMA: u8 = 0xC8;
const ATA_CMD_WRITE_DMA: u8 = 0xCA;
const ATA_CMD_IDENTIFY: u8 = 0xEC;
const ATA_CMD_FLUSH_CACHE: u8 = 0xE7;
const ATA_CMD_FLUSH_CACHE_EXT: u8 = 0xEA;

const SECTOR_SIZE: usize = 512;

// AHCI spec §4.2.2: each Command Header is 32 bytes; the Command List base
// address must be 1 KiB-aligned (provided by drivers_dma_alloc → 4 KiB page).
#[repr(C)]
struct CommandHeader {
    cfl: u8,
    pm: u8,
    prdtl: u16,
    prdbc: u32,
    ctba: u32,
    ctbau: u32,
    reserved: [u32; 4],
}

#[repr(C)]
struct PrdEntry {
    dba: u32,
    dbau: u32,
    _rsvd: u32,
    dbc_ioc: u32,
}

// The PRDT starts at offset 0x80 of the command table (AHCI spec §4.2.3).
// 56 entries × 16 B fill the table exactly to its 1 KiB stride, allowing one
// command to cover up to 56 non-contiguous pages (224 KiB) without growing
// the per-port DMA footprint.
const PRDT_MAX: usize = 56;

/// A PRD's Data Byte Count is 22 bits wide and holds `len - 1`, so one entry
/// can describe at most 4 MiB (AHCI spec §4.2.3.3).
const PRD_MAX_BYTES: usize = 1 << 22;

#[repr(C, align(1024))]
struct CommandTable {
    cfis: [u8; 64],
    acmd: [u8; 16],
    _rsvd: [u8; 48],
    prdt: [PrdEntry; PRDT_MAX],
}

const _: () = {
    assert!(core::mem::size_of::<CommandHeader>() == 32);
    assert!(core::mem::size_of::<PrdEntry>() == 16);
    assert!(core::mem::size_of::<CommandTable>() == 1024);
};

const CMD_SLOTS: usize = 32;
const CMD_TABLE_STRIDE: usize = 1024; // 1024-aligned to support strict controllers

// DMA memory layout (9 pages = 36 864 bytes):
//   [0..1024)      command list  : CMD_SLOTS × sizeof(CommandHeader) = 32 × 32 = 1024 B
//   [1024..1280)   FIS recv area : 256 B  (256-byte aligned ✓)
//   [4096..36864)  command tables: CMD_SLOTS × CMD_TABLE_STRIDE = 32 × 1024 = 32 768 B
const DMA_PAGES: usize = 9;

// AHCI spec §10.4.2: COMRESET must be asserted for at least 1 ms.
const COMRESET_US: u64 = 1_000;
// AHCI spec §10.4.2: device reinitialization after COMRESET must complete within
// 10 seconds; we give it 1 second.
const PHY_LINK_TIMEOUT_US: u64 = 1_000_000;
// Timeout for HBA global reset to self-clear (spec: 1 second).
const HBA_RESET_TIMEOUT_US: u64 = 1_000_000;
// Timeout for stop_engine: CR and FR must clear within 500 ms (AHCI spec).
const ENGINE_STOP_TIMEOUT_US: u64 = 500_000;
// Timeout for exec_cmd: 10 seconds covers slow spinning disks.
const CMD_TIMEOUT_US: u64 = 10_000_000;
// A data command that fails (task-file error / timeout) is retried at the
// driver level after a short settle. The port is already reset by exec_cmd on
// failure, and exec_cmd's own timeout bounds each attempt, so this only adds a
// recovery path: a *single* transient SATA hiccup over the ~2000 commands a
// 130 MiB file needs no longer aborts the whole operation with EIO.
const RW_RETRIES: u32 = 8;
// Base settle time after a port reset before re-issuing the command. The actual
// wait grows exponentially per attempt (see rw_block) so a link that needs more
// than a few ms to recover from a sustained-throughput hiccup still gets there
// without burning the whole budget on the first retry.
const RW_RETRY_SETTLE_US: u64 = 50_000;
// Cap for the exponential retry backoff.
const RW_RETRY_SETTLE_MAX_US: u64 = 1_000_000;
// Shorter timeout for ATA IDENTIFY during init — 5 seconds is enough.
const IDENTIFY_TIMEOUT_US: u64 = 5_000_000;
// Timeout for port TFD-busy before issuing a command: 2 seconds.
const TFD_TIMEOUT_US: u64 = 2_000_000;
// FLUSH CACHE may need to drain a large write cache on spinning disks.
const FLUSH_TIMEOUT_US: u64 = 30_000_000;

// Pages for the bounce buffer used with non-page-aligned caller buffers.
// 32 pages = 128 KiB = 256 sectors per command (vs. 1 sector previously).
const BOUNCE_PAGES: usize = 32;
// Upper bound for a direct (zero-copy) transfer: one page per PRD entry.
const DIRECT_MAX_BYTES: usize = PRDT_MAX * 4096;
// 28-bit DMA commands carry an 8-bit sector count (0 means 256; we stay at 255).
const LBA28_MAX_SECTORS: usize = 255;

/// What the disk is doing right now, for whoever is looking at a wedged
/// machine.
///
/// A command issued from under the filesystem's lock runs with interrupts off
/// and can legitimately take ten seconds ([`CMD_TIMEOUT_US`]), eight times
/// over ([`RW_RETRIES`]). That looks exactly like a software deadlock from the
/// outside -- the deadlock banner fires after eight seconds either way -- and
/// nothing on the screen said which it was. These three words do: a command in
/// flight, and for how long.
pub mod inflight {
    use core::sync::atomic::{AtomicU64, Ordering};

    /// Packed `(start_us << 16) | (port << 8) | kind`, or 0 for "nothing in
    /// flight". One word so the reader -- which runs from inside a stuck
    /// machine, possibly from an NMI -- takes no lock and sees no torn pair.
    static CURRENT: AtomicU64 = AtomicU64::new(0);
    /// Commands that burned their whole timeout, and retries issued, since
    /// boot. A disk that is merely slow and one that is failing look the same
    /// in a single snapshot; these tell them apart.
    static TIMEOUTS: AtomicU64 = AtomicU64::new(0);
    static RETRIES: AtomicU64 = AtomicU64::new(0);

    /// What the command is, for the one word there is room for on screen.
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub enum Kind {
        Read = 1,
        Write = 2,
        Flush = 3,
        Other = 4,
    }

    impl Kind {
        pub fn as_str(self) -> &'static str {
            match self {
                Kind::Read => "READ",
                Kind::Write => "WRITE",
                Kind::Flush => "FLUSH",
                Kind::Other => "cmd",
            }
        }

        fn from_code(c: u8) -> Kind {
            match c {
                1 => Kind::Read,
                2 => Kind::Write,
                3 => Kind::Flush,
                _ => Kind::Other,
            }
        }
    }

    /// A command is in flight on `port`, since `start_us`.
    ///
    /// `start_us` is truncated to 48 bits, which is 8.9 years of microseconds:
    /// the subtraction against a full-width `now` is done by the reader, so
    /// the only cost of the truncation is a wrong answer on a machine that has
    /// been up that long.
    pub fn begin(port: u8, kind: Kind, start_us: u64) {
        let packed = (start_us << 16) | ((port as u64) << 8) | kind as u64;
        // Never 0: that is the "nothing in flight" value, and a command issued
        // in the first microsecond of the first port would otherwise vanish.
        CURRENT.store(packed | 1 << 63, Ordering::Relaxed);
    }

    /// The command finished, one way or another, at `now_us`.
    ///
    /// The time it took is added to the ring, so a reader that arrives later
    /// can say how much of the last few seconds the disk was actually working
    /// -- which the single instant [`current`] reports cannot.
    pub fn end(now_us: u64, timed_out: bool) {
        let started = current().map(|(_, _, since)| since);
        CURRENT.store(0, Ordering::Relaxed);
        if let Some(start) = started {
            add_span(start, now_us);
        }
        if timed_out {
            TIMEOUTS.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// A command is being re-issued after a failure.
    pub fn note_retry() {
        RETRIES.fetch_add(1, Ordering::Relaxed);
    }

    /// The command in flight as `(port, kind, start_us)`, if there is one.
    pub fn current() -> Option<(u8, Kind, u64)> {
        let v = CURRENT.load(Ordering::Relaxed);
        if v == 0 {
            return None;
        }
        let v = v & !(1 << 63);
        Some((
            (v >> 8) as u8,
            Kind::from_code(v as u8),
            (v >> 16) & ((1 << 48) - 1),
        ))
    }

    /// Commands that timed out, and retries issued, since boot.
    pub fn counters() -> (u64, u64) {
        (
            TIMEOUTS.load(Ordering::Relaxed),
            RETRIES.load(Ordering::Relaxed),
        )
    }

    /// Microseconds since boot by the same clock [`begin`] is given, for a
    /// reader that has no other way to ask the driver's timer.
    pub fn now_us() -> u64 {
        unsafe { crate::bus::drivers_timer_now_as_micros() }
    }

    /// How many whole seconds of history the ring keeps. Two more than the
    /// eight the deadlock detector waits, so the banner's window is never
    /// clipped by the second that is still being filled.
    pub const RING_SECS: u64 = 16;

    /// Microseconds the disk spent working, and commands completed, in each
    /// of the last [`RING_SECS`] seconds. Each word is `(second << 32) |
    /// value`, so a slot that belongs to an older lap of the ring reads as
    /// stale instead of as a huge number, and no reader needs a lock.
    static BUSY_US: [AtomicU64; RING_SECS as usize] =
        [const { AtomicU64::new(0) }; RING_SECS as usize];
    static DONE: [AtomicU64; RING_SECS as usize] =
        [const { AtomicU64::new(0) }; RING_SECS as usize];

    fn bump(table: &[AtomicU64; RING_SECS as usize], sec: u64, amount: u64) {
        let slot = &table[(sec % RING_SECS) as usize];
        let v = slot.load(Ordering::Relaxed);
        let carried = if v >> 32 == sec { v & 0xFFFF_FFFF } else { 0 };
        slot.store(
            (sec << 32) | (carried + amount).min(0xFFFF_FFFF),
            Ordering::Relaxed,
        );
    }

    /// Record that the disk was busy from `start_us` to `end_us`.
    ///
    /// The time is split across the seconds it spans rather than dumped on
    /// the one it ended in: a single ten-second command would otherwise make
    /// one second of the ring claim ten seconds of work.
    pub fn add_span(start_us: u64, end_us: u64) {
        let end = end_us.max(start_us);
        let last = end / 1_000_000;
        // A span older than the ring can only overwrite its own earlier
        // seconds; keep the tail that still fits.
        let first = (start_us / 1_000_000).max(last.saturating_sub(RING_SECS - 1));
        for sec in first..=last {
            let lo = (sec * 1_000_000).max(start_us);
            let hi = ((sec + 1) * 1_000_000).min(end);
            bump(&BUSY_US, sec, hi.saturating_sub(lo));
        }
        bump(&DONE, last, 1);
    }

    /// Microseconds the disk was busy, and commands it completed, over the
    /// `secs` seconds ending at `now_us`. Clamped to the ring's length.
    pub fn busy_over_last(secs: u64, now_us: u64) -> (u64, u64) {
        let now_sec = now_us / 1_000_000;
        let oldest = now_sec.saturating_sub(secs.clamp(1, RING_SECS) - 1);
        let mut busy = 0;
        let mut done = 0;
        for sec in oldest..=now_sec {
            let i = (sec % RING_SECS) as usize;
            let b = BUSY_US[i].load(Ordering::Relaxed);
            if b >> 32 == sec {
                busy += b & 0xFFFF_FFFF;
            }
            let d = DONE[i].load(Ordering::Relaxed);
            if d >> 32 == sec {
                done += d & 0xFFFF_FFFF;
            }
        }
        (busy, done)
    }
}

/// Busy-wait for `us` microseconds using the TSC-based driver timer.
#[inline]
fn udelay(us: u64) {
    let t0 = unsafe { drivers_timer_now_as_micros() };
    // Hard spin guard: prevents infinite loop if TSC-based timer does not advance
    // (e.g. cpu_frequency() returned a wrong value, or early-boot timer quirk).
    // At ~1 GHz effective spin rate, 10 M iterations ≈ 10 ms; at 4 GHz ≈ 2.5 ms.
    // This fires only when the timer is genuinely broken; normally the timer-based
    // condition exits first.
    const MAX_SPINS: u64 = 10_000_000;
    let mut spins = 0u64;
    while unsafe { drivers_timer_now_as_micros() }.wrapping_sub(t0) < us {
        spin_loop();
        spins = spins.wrapping_add(1);
        if spins >= MAX_SPINS {
            warn!(
                "[AHCI] udelay fallback hit ({}us requested — timer did not advance)",
                us
            );
            break;
        }
    }
}

/// Busy-wait until `pred()` returns true or `timeout_us` elapses.
/// Returns true if the condition was met, false on timeout.
/// Includes a hard spin-count cap so the function always terminates even
/// if `drivers_timer_now_as_micros()` returns a constant (broken timer).
#[inline]
fn wait_until<F: Fn() -> bool>(timeout_us: u64, pred: F) -> bool {
    let t0 = unsafe { drivers_timer_now_as_micros() };
    // Maximum iterations: 500 M is ~500 ms at 1 GHz, ~125 ms at 4 GHz.
    // We scale by the requested timeout to keep proportional coverage.
    // At worst this adds a 500 ms hard cap per call, which is acceptable
    // for a boot path but ensures we never hang the system indefinitely.
    let max_spins: u64 = 500_000_000u64.max(timeout_us.saturating_mul(500));
    let mut spins = 0u64;
    loop {
        if pred() {
            return true;
        }
        spin_loop();
        spins = spins.wrapping_add(1);
        if unsafe { drivers_timer_now_as_micros() }.wrapping_sub(t0) >= timeout_us {
            return false;
        }
        if spins >= max_spins {
            warn!(
                "[AHCI] wait_until fallback: timer stuck, forcing timeout after {} spins",
                spins
            );
            return false;
        }
    }
}

extern "C" {
    fn drivers_dma_dealloc(paddr: usize, pages: usize) -> i32;
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn clflush_range(vaddr: usize, len: usize) {
    use core::arch::x86_64::{_mm_clflush, _mm_mfence};
    unsafe {
        _mm_mfence();
    }
    let mut addr = vaddr & !63;
    let end = vaddr + len;
    while addr < end {
        unsafe {
            _mm_clflush(addr as *const u8);
        }
        addr += 64;
    }
    unsafe {
        _mm_mfence();
    }
}

#[cfg(not(target_arch = "x86_64"))]
#[inline(always)]
fn clflush_range(_vaddr: usize, _len: usize) {}

struct AhciPort {
    base: usize,
    port_idx: u32,
    cl_phys: u64,
    cl_virt: usize,
    fb_phys: u64,
    _fb_virt: usize,
    ct_phys: u64,
    ct_virt: usize,
    /// Device supports the 48-bit LBA feature set (IDENTIFY word 83 bit 10).
    lba48: bool,
    /// Size in bytes of one device logical sector, from IDENTIFY word 106
    /// (and words 117-118 when it says the sector is longer than 256 words).
    /// 512 for every 512n and 512e disk; 4096 on a 4Kn one. This is the unit
    /// the count field of a READ/WRITE DMA command is expressed in, so it
    /// must not be confused with `SECTOR_SIZE`, the 512-byte unit the
    /// `BlockScheme` API uses.
    sector_bytes: usize,
    /// HBA supports 64-bit DMA addressing (CAP.S64A). When false, any DMA
    /// physical address that reaches >= 4 GiB is truncated by the controller
    /// to its low 32 bits, silently reading/writing the wrong memory. On a
    /// machine with > 4 GiB RAM (real hardware; never QEMU's 1 GiB) buffers
    /// can land above 4 GiB, so we must reject such a transfer loudly instead
    /// of corrupting data with no error — the failure mode behind the
    /// real-hardware-only "failed to extract libLLVM.so: I/O error".
    supports_64bit: bool,
}

/// First physical address that does not fit in 32 bits.
const DMA_4G: u64 = 1u64 << 32;

/// Whether an HBA that may only do 32-bit DMA can address every byte of
/// `pages` starting at `paddr`.
///
/// Exclusive end on purpose: a block that finishes exactly at 4 GiB has its
/// last byte at `DMA_4G - 1`, which is reachable.
fn hba_reachable(paddr: usize, pages: usize, supports_64bit: bool) -> bool {
    supports_64bit || (paddr as u64).saturating_add((pages * 4096) as u64) <= DMA_4G
}

/// Take `pages` of DMA this HBA can actually reach, or nothing.
///
/// Three places in this file asked the kernel for DMA and **one** of them
/// checked what came back. `drivers_dma_alloc` answers the physical address
/// `0` when it has no contiguous run of pages, and the two that did not check
/// then handed that `0` to the controller:
///
/// * the port's command list, received-FIS area and command table were placed
///   at physical 0, 1024 and 4096 and the HBA was programmed to DMA there for
///   the life of the port -- and the 4 GiB test right below the allocation
///   *passed*, because `0 + 9 pages` is nowhere near 4 GiB;
/// * `identify` zeroed 512 bytes through `phys_to_virt(0)` and then put `0` in
///   the PRDT, so the drive's IDENTIFY response was DMA'd over low memory.
///
/// `identify` also never applied the 4 GiB test at all, though it fills the
/// PRDT's high half (`dbau`) like everything else here does.
///
/// Returns `(virtual, physical)`.
fn hba_dma(pages: usize, supports_64bit: bool, what: &str) -> Option<(usize, usize)> {
    let paddr = unsafe { drivers_dma_alloc(pages) };
    if paddr == 0 {
        crate::klog_err!("[AHCI] no DMA left for {}", what);
        return None;
    }
    if paddr & 0xfff != 0 {
        // The command list needs 1 KiB alignment, the FIS area 256 bytes and
        // the command table 128; a page satisfies all three, which is what
        // `CommandHeader` says it relies on. Check it rather than assume it.
        crate::klog_err!("[AHCI] {} came back unaligned at {:#x}", what, paddr);
        unsafe { drivers_dma_dealloc(paddr, pages) };
        return None;
    }
    if !hba_reachable(paddr, pages, supports_64bit) {
        crate::klog_err!(
            "[AHCI] {} at {:#x} is above 4 GiB on a 32-bit-only HBA",
            what,
            paddr
        );
        unsafe { drivers_dma_dealloc(paddr, pages) };
        return None;
    }
    Some((phys_to_virt(paddr), paddr))
}

impl AhciPort {
    fn read_reg(&self, offset: usize) -> u32 {
        unsafe { read_volatile((self.base + offset) as *const u32) }
    }

    fn write_reg(&self, offset: usize, val: u32) {
        unsafe { write_volatile((self.base + offset) as *mut u32, val) }
        // El registro queda escrito ANTES de que el controlador lo vea, que es
        // el orden que tiene en el hardware. Bajo test el que lo ve es el HBA
        // falso, y es lo único que necesita una costura: un `PxCI` que nadie
        // baja es un comando que nunca acaba.
        #[cfg(test)]
        ahci_fake::on_write(self.base, offset, val);
    }

    fn stop_engine(&self) {
        // AHCI spec §10.1.2 ("Port Idle"): clear PxCMD.ST, wait for PxCMD.CR to
        // clear (500 ms), and only THEN clear PxCMD.FRE and wait for PxCMD.FR.
        // Clearing FRE while CR is still set is explicitly disallowed — the
        // spec leaves HBA behaviour undefined. The old code cleared both in one
        // go and waited for them together; QEMU drops CR immediately so it never
        // showed there, but on real hardware a port stopped mid-command (which
        // is exactly what `reset_port` does after an error) could be left with
        // the engine half-running.
        self.write_reg(PORT_CMD, self.read_reg(PORT_CMD) & !CMD_ST);
        if !wait_until(ENGINE_STOP_TIMEOUT_US, || {
            self.read_reg(PORT_CMD) & CMD_CR == 0
        }) {
            warn!(
                "[AHCI] Port {} stop_engine timeout (CR stuck)",
                self.port_idx
            );
        }
        if self.read_reg(PORT_CMD) & CMD_FRE != 0 {
            self.write_reg(PORT_CMD, self.read_reg(PORT_CMD) & !CMD_FRE);
            if !wait_until(ENGINE_STOP_TIMEOUT_US, || {
                self.read_reg(PORT_CMD) & CMD_FR == 0
            }) {
                warn!(
                    "[AHCI] Port {} stop_engine timeout (FR stuck)",
                    self.port_idx
                );
            }
        }
    }

    /// Stop the command engine only: clear PxCMD.ST and wait for CR, leaving
    /// FIS reception running. That is all an error recovery or a COMRESET
    /// needs (AHCI 1.3.1 section 6.2.2.2, and Linux `ahci_stop_engine`, which
    /// touches ST alone); FRE has to come down only before PxFB is
    /// reprogrammed, which is `init`'s business and not a reset's.
    fn stop_command_engine(&self) {
        self.write_reg(PORT_CMD, self.read_reg(PORT_CMD) & !CMD_ST);
        if !wait_until(ENGINE_STOP_TIMEOUT_US, || {
            self.read_reg(PORT_CMD) & CMD_CR == 0
        }) {
            warn!(
                "[AHCI] Port {} stop_command_engine timeout (CR stuck)",
                self.port_idx
            );
        }
    }

    fn start_engine(&self) {
        // AHCI spec: wait for CR to clear before setting ST.
        if !wait_until(ENGINE_STOP_TIMEOUT_US, || {
            self.read_reg(PORT_CMD) & CMD_CR == 0
        }) {
            warn!(
                "[AHCI] Port {} start_engine timeout (CR stuck)",
                self.port_idx
            );
        }
        // PxCMD.ST "shall only be set to '1' by software after PxCMD.FRE has
        // been set to '1'" (AHCI 1.3.1 section 3.3.7). Both used to go in one
        // write, which is what `reset_port` did after `stop_engine` had taken
        // FRE down: the HBA was told to fetch commands before it was receiving
        // FISes, and how it reacts to that is not defined.
        if self.read_reg(PORT_CMD) & CMD_FRE == 0 {
            self.write_reg(PORT_CMD, self.read_reg(PORT_CMD) | CMD_FRE);
            if !wait_until(ENGINE_STOP_TIMEOUT_US, || {
                self.read_reg(PORT_CMD) & CMD_FR != 0
            }) {
                warn!(
                    "[AHCI] Port {} start_engine timeout (FR not set)",
                    self.port_idx
                );
            }
        }
        self.write_reg(PORT_CMD, self.read_reg(PORT_CMD) | CMD_ST);
    }

    fn init(&self) -> bool {
        self.stop_engine();

        // Configure command list
        unsafe {
            let headers = self.cl_virt as *mut CommandHeader;
            core::ptr::write_bytes(
                headers as *mut u8,
                0,
                CMD_SLOTS * core::mem::size_of::<CommandHeader>(),
            );
            for i in 0..CMD_SLOTS {
                let h = &mut *headers.add(i);
                let ct_phys = self.ct_phys + (i * CMD_TABLE_STRIDE) as u64;
                h.ctba = ct_phys as u32;
                h.ctbau = (ct_phys >> 32) as u32;
            }
            // Zero the FIS receive area (size 256 bytes, located at cl_virt + 1024)
            core::ptr::write_bytes((self.cl_virt + 1024) as *mut u8, 0, 256);
        }
        clflush_range(
            self.cl_virt,
            CMD_SLOTS * core::mem::size_of::<CommandHeader>(),
        );
        clflush_range(self.cl_virt + 1024, 256);

        self.write_reg(PORT_CLB, self.cl_phys as u32);
        self.write_reg(PORT_CLBU, (self.cl_phys >> 32) as u32);
        self.write_reg(PORT_FB, self.fb_phys as u32);
        self.write_reg(PORT_FBU, (self.fb_phys >> 32) as u32);

        self.write_reg(PORT_IS, 0xFFFF_FFFF);
        self.write_reg(PORT_SERR, 0xFFFF_FFFF);
        self.write_reg(PORT_IE, 0);

        self.write_reg(
            PORT_CMD,
            self.read_reg(PORT_CMD) | CMD_POD | CMD_SUD | CMD_FRE,
        );

        // COMRESET: assert DET=1 for at least 1 ms, then release
        self.write_reg(PORT_SCTL, (self.read_reg(PORT_SCTL) & !0xF) | 1);
        udelay(COMRESET_US);
        self.write_reg(PORT_SCTL, self.read_reg(PORT_SCTL) & !0xF);

        // Wait for PHY to show some sign of device presence (DET != 0), max 50 ms.
        // This avoids waiting the full 1 second timeout on empty ports.
        if !wait_until(50_000, || self.read_reg(PORT_SSTS) & 0xF != 0) {
            return false;
        }

        // Wait for PHY to establish link (DET=3), max 1 second
        if !wait_until(PHY_LINK_TIMEOUT_US, || self.read_reg(PORT_SSTS) & 0xF == 3) {
            crate::klog_warn!("[AHCI] port {} PHY link timeout", self.port_idx);
            return false;
        }

        self.write_reg(PORT_SERR, 0xFFFF_FFFF);
        self.start_engine();
        true
    }

    fn reset_port(&self) {
        // ST down is what takes the port out of a fatal error (AHCI 1.3.1
        // section 6.2.2.1); FIS reception stays on, as Linux keeps it across
        // `ahci_do_hardreset`.
        self.stop_command_engine();
        // COMRESET: set DET=1, wait ≥1 ms (AHCI spec §10.4.2), then clear DET
        self.write_reg(PORT_SCTL, (self.read_reg(PORT_SCTL) & !0xF) | 1);
        udelay(COMRESET_US);
        self.write_reg(PORT_SCTL, self.read_reg(PORT_SCTL) & !0xF);
        // Wait for PHY to re-establish link (DET=3), max 1 second
        if !wait_until(PHY_LINK_TIMEOUT_US, || self.read_reg(PORT_SSTS) & 0xF == 3) {
            warn!("[AHCI] Port {} reset_port: PHY link timeout", self.port_idx);
        }
        self.write_reg(PORT_SERR, 0xFFFF_FFFF);
        self.write_reg(PORT_IS, 0xFFFF_FFFF);
        self.start_engine();
    }

    fn exec_cmd_with_timeout(&self, slot: u32, timeout_us: u64) -> DeviceResult {
        self.exec_cmd_kind(slot, timeout_us, inflight::Kind::Other)
    }

    /// `kind` is only ever read off a wedged machine's screen; it does not
    /// change what is issued.
    fn exec_cmd_kind(&self, slot: u32, timeout_us: u64, kind: inflight::Kind) -> DeviceResult {
        self.exec_cmd_failure(slot, timeout_us, kind)
            .map_err(|_| DeviceError::IoError)
    }

    /// [`exec_cmd_kind`](Self::exec_cmd_kind), saying who failed the
    /// command when it failed: the device itself ([`CmdFailure::Device`])
    /// or the way to it ([`CmdFailure::Transport`]). Only the flush tells
    /// them apart (see [`flush_cache`](Self::flush_cache)).
    fn exec_cmd_failure(
        &self,
        slot: u32,
        timeout_us: u64,
        kind: inflight::Kind,
    ) -> Result<(), CmdFailure> {
        fence(Ordering::SeqCst);
        self.write_reg(PORT_IS, 0xFFFF_FFFF);
        inflight::begin(self.port_idx as u8, kind, inflight::now_us());
        self.write_reg(PORT_CI, 1 << slot);

        if !wait_until(timeout_us, || {
            // Stop early on any fatal error bit, not just TFES, so an interface
            // or host-bus data error doesn't burn the whole timeout.
            if self.read_reg(PORT_IS) & PXIS_ERR_MASK != 0 {
                return true;
            }
            if self.read_reg(PORT_CI) & (1 << slot) == 0 {
                return true;
            }
            false
        }) {
            let tfd = self.read_reg(PORT_TFD);
            let ssts = self.read_reg(PORT_SSTS);
            let serr = self.read_reg(PORT_SERR);
            let is = self.read_reg(PORT_IS);
            let ci = self.read_reg(PORT_CI);
            crate::klog_err!(
                "[AHCI] port {} command timeout ({} ms), TFD={:#x}, SSTS={:#x}, SERR={:#x}, IS={:#x}, CI={:#x}",
                self.port_idx,
                timeout_us / 1000,
                tfd, ssts, serr, is, ci
            );
            inflight::end(inflight::now_us(), true);
            self.reset_port();
            // An error bit cut the wait short, or nothing answered at all.
            return Err(if self_reported(is, tfd) {
                CmdFailure::Device
            } else {
                CmdFailure::Transport
            });
        }
        inflight::end(inflight::now_us(), false);

        let is_now = self.read_reg(PORT_IS);
        let tfd_err = self.read_reg(PORT_TFD) & ATA_DEV_ERR as u32 != 0;
        if is_now & PXIS_ERR_MASK != 0 || tfd_err {
            let tfd = self.read_reg(PORT_TFD);
            let ssts = self.read_reg(PORT_SSTS);
            let serr = self.read_reg(PORT_SERR);
            let ci = self.read_reg(PORT_CI);
            let kind = if is_now & PXIS_TFES != 0 {
                "task file error"
            } else if tfd_err {
                "task-file ERR (TFD.ERR set, no PxIS latch)"
            } else {
                "host-bus/interface error"
            };
            crate::klog_err!(
                "[AHCI] port {} {}, TFD={:#x}, SSTS={:#x}, SERR={:#x}, IS={:#x}, CI={:#x}",
                self.port_idx,
                kind,
                tfd,
                ssts,
                serr,
                is_now,
                ci
            );
            self.reset_port();
            return Err(if self_reported(is_now, tfd) {
                CmdFailure::Device
            } else {
                CmdFailure::Transport
            });
        }

        Ok(())
    }

    /// Issue one DMA read/write command covering `prds` (physical ranges,
    /// each a multiple of 512 bytes) starting at sector `lba`.
    fn rw_block(&self, lba: u64, prds: &[(u64, usize)], write: bool) -> DeviceResult {
        let slot = 0u32;
        let buf_len: usize = prds.iter().map(|p| p.1).sum();
        let count = validate_rw(prds, buf_len, self.sector_bytes, lba, self.lba48)?;

        // Guard against a DMA descriptor the controller cannot address. On a
        // 32-bit-only HBA (CAP.S64A == 0) a physical address >= 4 GiB is
        // truncated to its low 32 bits, so the transfer would silently hit the
        // wrong memory and "succeed" with no error bit — the real-hardware-only
        // corruption we are chasing. Fail loudly instead.
        if !self.supports_64bit {
            if let Some((phys, len)) = first_prd_above_4g(prds) {
                crate::klog_err!(
                    "[AHCI] port {} {} at lba {:#x}: PRD {:#x}+{} exceeds 4 GiB on a 32-bit-only HBA",
                    self.port_idx,
                    if write { "write" } else { "read" },
                    lba,
                    phys,
                    len,
                );
                return Err(DeviceError::IoError);
            }
        }

        // Wait for port to become ready (TFD BUSY/DRQ clear), max 2 seconds
        if !wait_until(TFD_TIMEOUT_US, || {
            self.read_reg(PORT_TFD) & ((ATA_DEV_BUSY | ATA_DEV_DRQ) as u32) == 0
        }) {
            crate::klog_err!(
                "[AHCI] port {} TFD busy timeout before command",
                self.port_idx
            );
            self.reset_port();
            return Err(DeviceError::IoError);
        }

        unsafe {
            let cmd_table = self.ct_virt as *mut CommandTable;
            core::ptr::write_bytes(
                cmd_table as *mut u8,
                0,
                core::mem::size_of::<CommandTable>(),
            );

            encode_rw_fis(&mut (*cmd_table).cfis, lba, count, write, self.lba48);

            encode_prdt(&mut (*cmd_table).prdt, prds);

            let header = self.cl_virt as *mut CommandHeader;
            (*header).cfl = 5 | (if write { 1 << 6 } else { 0 });
            (*header).pm = 0; // Do NOT clear busy upon R_OK (c = 0) for data commands
            (*header).prdtl = prds.len() as u16;
            (*header).prdbc = 0;
        }
        clflush_range(self.ct_virt, core::mem::size_of::<CommandTable>());
        clflush_range(self.cl_virt, core::mem::size_of::<CommandHeader>());
        for &(phys, len) in prds {
            clflush_range(phys_to_virt(phys as usize), len);
        }

        let kind = if write {
            inflight::Kind::Write
        } else {
            inflight::Kind::Read
        };
        let mut res = self.exec_cmd_kind(slot, CMD_TIMEOUT_US, kind);
        let mut attempt = 1u32;
        while res.is_err() && attempt < RW_RETRIES {
            attempt += 1;
            // exec_cmd already reset the port on failure. Let the link settle,
            // re-wait for the device to be ready, re-arm the (still-resident)
            // command table and re-issue. Re-issuing the same LBA/buffer is
            // idempotent, and exec_cmd's own timeout+reset bounds each attempt
            // so a buggy device can never wedge us here.
            // Exponential backoff: 50ms, 100ms, 200ms, ... capped. A single
            // hiccup recovers on the first short wait; a link that is genuinely
            // struggling under load gets progressively more time to settle.
            let settle = (RW_RETRY_SETTLE_US << (attempt - 2).min(20)).min(RW_RETRY_SETTLE_MAX_US);
            udelay(settle);
            if !wait_until(TFD_TIMEOUT_US, || {
                self.read_reg(PORT_TFD) & ((ATA_DEV_BUSY | ATA_DEV_DRQ) as u32) == 0
            }) {
                self.reset_port();
                continue;
            }
            unsafe {
                // The device may have written PRDBC; clear it before re-issue.
                (*(self.cl_virt as *mut CommandHeader)).prdbc = 0;
            }
            clflush_range(self.ct_virt, core::mem::size_of::<CommandTable>());
            clflush_range(self.cl_virt, core::mem::size_of::<CommandHeader>());
            for &(phys, len) in prds {
                clflush_range(phys_to_virt(phys as usize), len);
            }
            crate::klog_err!(
                "[AHCI] port {} retrying {} command (attempt {}/{}) at lba {:#x}",
                self.port_idx,
                if write { "write" } else { "read" },
                attempt,
                RW_RETRIES,
                lba,
            );
            inflight::note_retry();
            res = self.exec_cmd_kind(slot, CMD_TIMEOUT_US, kind);
        }
        // Verify the byte count the HBA actually transferred (CommandHeader
        // PRDBC), like libata does. A command can clear CI with no error bit yet
        // move fewer bytes than requested — a silent short transfer that would
        // otherwise corrupt a large file with no log at all. Only treat a
        // *non-zero* shortfall as a fault: some controllers/emulators leave
        // PRDBC at 0 instead of populating it, and we must not fail every write
        // on those (the no-error CI-clear is then authoritative).
        if res.is_ok() {
            let prdbc = unsafe {
                clflush_range(self.cl_virt, core::mem::size_of::<CommandHeader>());
                (*(self.cl_virt as *const CommandHeader)).prdbc as usize
            };
            if prdbc != 0 && prdbc < buf_len {
                crate::klog_err!(
                    "[AHCI] port {} short {} transfer at lba {:#x}: PRDBC={} of {} bytes",
                    self.port_idx,
                    if write { "write" } else { "read" },
                    lba,
                    prdbc,
                    buf_len,
                );
                res = Err(DeviceError::IoError);
            }
        }
        if res.is_ok() && !write {
            for &(phys, len) in prds {
                clflush_range(phys_to_virt(phys as usize), len);
            }
            core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
        }
        res
    }

    /// ATA FLUSH CACHE — force the device write cache to non-volatile media.
    ///
    /// Retried on a transient failure of the way to the device: a timeout,
    /// a busy task file, an interface or host-bus error. NOT retried when
    /// the device itself answered with an error (TFES, or ERR in `PxTFD`):
    /// that is the drive saying it could not write a sector out of its
    /// cache, the sector is lost, and a second FLUSH that succeeds only
    /// flushes what is left (ACS-3 FLUSH CACHE EXT: on an unrecoverable
    /// error the command ends, and a later one "continues the process of
    /// flushing the cache"). Linux does the same in
    /// `ata_eh_maybe_retry_flush` (drivers/ata/libata-eh.c): "If @dev
    /// failed FLUSH, it needs to be reported upper layer immediately as it
    /// means that @dev failed to remap and already lost at least a sector
    /// and further FLUSH retrials won't make any difference to the lost
    /// sector. However, if FLUSH failed for other reasons, for example
    /// transmission error, FLUSH needs to be retried." `libahci` charges
    /// `PORT_IRQ_TF_ERR` as `AC_ERR_DEV`. An earlier version retried both,
    /// which turned a lost write into an `fsync` that returned 0.
    ///
    /// Why the transport retry is here at all:
    /// `apk` issues an `fsync()` after extracting each file; the ~130 MiB
    /// `libLLVM.so` leaves a large device write-back cache, so its flush is by
    /// far the most likely to hit a transient link or timeout hiccup — and a
    /// single un-retried one here aborted the whole extraction with EIO
    /// ("failed to extract …: I/O error") while every small package, whose
    /// flush completes instantly, installed fine. Re-issuing a FLUSH CACHE
    /// that never reached the device, or whose answer was lost, is
    /// idempotent; re-issuing one the device failed is not a repair.
    fn flush_cache(&self) -> DeviceResult {
        let mut attempt = 0u32;
        loop {
            attempt += 1;
            if !wait_until(TFD_TIMEOUT_US, || {
                self.read_reg(PORT_TFD) & ((ATA_DEV_BUSY | ATA_DEV_DRQ) as u32) == 0
            }) {
                crate::klog_err!(
                    "[AHCI] port {} TFD busy timeout before flush (attempt {}/{})",
                    self.port_idx,
                    attempt,
                    RW_RETRIES,
                );
                self.reset_port();
                if attempt < RW_RETRIES {
                    udelay(RW_RETRY_SETTLE_US);
                    continue;
                }
                return Err(DeviceError::IoError);
            }

            unsafe {
                let cmd_table = self.ct_virt as *mut CommandTable;
                core::ptr::write_bytes(
                    cmd_table as *mut u8,
                    0,
                    core::mem::size_of::<CommandTable>(),
                );
                let fis = (*cmd_table).cfis.as_mut_ptr();
                *fis.add(0) = FIS_TYPE_REG_H2D;
                *fis.add(1) = 0x80;
                *fis.add(2) = if self.lba48 {
                    ATA_CMD_FLUSH_CACHE_EXT
                } else {
                    ATA_CMD_FLUSH_CACHE
                };

                let header = self.cl_virt as *mut CommandHeader;
                (*header).cfl = 5;
                (*header).pm = 0;
                (*header).prdtl = 0;
                (*header).prdbc = 0;
            }
            clflush_range(self.ct_virt, core::mem::size_of::<CommandTable>());
            clflush_range(self.cl_virt, core::mem::size_of::<CommandHeader>());

            match self.exec_cmd_failure(0, FLUSH_TIMEOUT_US, inflight::Kind::Flush) {
                Ok(()) => return Ok(()),
                Err(CmdFailure::Device) => {
                    crate::klog_err!(
                        "[AHCI] port {} flush failed by the device: data lost, not retried",
                        self.port_idx,
                    );
                    return Err(DeviceError::IoError);
                }
                Err(CmdFailure::Transport) => {
                    // exec_cmd already reset the port on failure. Re-issuing the
                    // same (idempotent) FLUSH after a short settle recovers a
                    // single transient SATA hiccup instead of failing the fsync.
                    if attempt < RW_RETRIES {
                        inflight::note_retry();
                        crate::klog_err!(
                            "[AHCI] port {} retrying flush (attempt {}/{})",
                            self.port_idx,
                            attempt + 1,
                            RW_RETRIES,
                        );
                        udelay(RW_RETRY_SETTLE_US);
                        continue;
                    }
                    return Err(DeviceError::IoError);
                }
            }
        }
    }

    /// Returns `(sectors, lba48_supported, sector_bytes)` from ATA IDENTIFY
    /// data. `sectors` is in *device* sectors of `sector_bytes` each, not in
    /// the 512-byte units the `BlockScheme` API uses.
    fn identify(&self) -> Option<(u64, bool, usize)> {
        // Wait for port to become ready (TFD BUSY/DRQ clear), max 2 seconds
        if !wait_until(TFD_TIMEOUT_US, || {
            self.read_reg(PORT_TFD) & ((ATA_DEV_BUSY | ATA_DEV_DRQ) as u32) == 0
        }) {
            warn!(
                "[AHCI] Port {} TFD busy timeout before IDENTIFY",
                self.port_idx
            );
            self.reset_port();
            return None;
        }

        let slot = 0u32;
        // The drive DMAs its IDENTIFY response into this page and the PRDT
        // below carries its address, high half included, so it is subject to
        // the same two questions as every other block here.
        let (vaddr, paddr) = hba_dma(1, self.supports_64bit, "the IDENTIFY buffer")?;

        unsafe {
            let cmd_table = self.ct_virt as *mut CommandTable;
            core::ptr::write_bytes(
                cmd_table as *mut u8,
                0,
                core::mem::size_of::<CommandTable>(),
            );
            core::ptr::write_bytes(vaddr as *mut u8, 0, 512);

            let fis = (*cmd_table).cfis.as_mut_ptr();
            *fis.add(0) = FIS_TYPE_REG_H2D;
            *fis.add(1) = 0x80;
            *fis.add(2) = ATA_CMD_IDENTIFY;
            *fis.add(7) = 0xA0; // Device (0xA0 is for master)

            (*cmd_table).prdt[0].dba = paddr as u32;
            (*cmd_table).prdt[0].dbau = (paddr >> 32) as u32;
            (*cmd_table).prdt[0].dbc_ioc = 511 | (1 << 31);

            let header = self.cl_virt as *mut CommandHeader;
            (*header).cfl = 5;
            (*header).pm = 0; // Do NOT clear busy upon R_OK (c = 0) for data commands
            (*header).prdtl = 1;
            (*header).prdbc = 0;
        }
        clflush_range(self.ct_virt, core::mem::size_of::<CommandTable>());
        clflush_range(self.cl_virt, core::mem::size_of::<CommandHeader>());
        clflush_range(vaddr, 512);

        if self
            .exec_cmd_with_timeout(slot, IDENTIFY_TIMEOUT_US)
            .is_err()
        {
            unsafe {
                drivers_dma_dealloc(paddr, 1);
            }
            return None;
        }

        clflush_range(vaddr, 512);
        core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);

        let id_ptr = vaddr as *const u16;
        let read_id = |idx: usize| -> u16 { unsafe { read_volatile(id_ptr.add(idx)) } };

        let lba48 = (read_id(100) as u64)
            | ((read_id(101) as u64) << 16)
            | ((read_id(102) as u64) << 32)
            | ((read_id(103) as u64) << 48);
        let lba28 = (read_id(60) as u64) | ((read_id(61) as u64) << 16);
        let lba48_supported = (read_id(83) & (1 << 10)) != 0;

        let sector_bytes = match identify_sector_bytes(read_id(106), read_id(117), read_id(118)) {
            Some(Ok(bytes)) => bytes,
            Some(Err(words)) => {
                crate::klog_warn!(
                    "[AHCI] port {} IDENTIFY reports {} bytes per logical sector \
                     (words 117-118 = {}); ignoring and assuming {}",
                    self.port_idx,
                    words.saturating_mul(2),
                    words,
                    SECTOR_SIZE
                );
                SECTOR_SIZE
            }
            None => SECTOR_SIZE,
        };
        let sectors = if (lba48_supported || lba48 > lba28) && lba48 != 0 {
            lba48
        } else {
            lba28
        };

        crate::klog_warn!(
            "[AHCI] identify: lba48_supported={}, lba28={}, lba48={}, sectors={}, id[83]={:#x}, id[60]={:#x}, id[61]={:#x}, id[100]={:#x}",
            lba48_supported,
            lba28,
            lba48,
            sectors,
            read_id(83),
            read_id(60),
            read_id(61),
            read_id(100)
        );

        unsafe {
            drivers_dma_dealloc(paddr, 1);
        }

        if sector_bytes != SECTOR_SIZE {
            crate::klog_warn!(
                "[AHCI] port {} is a 4Kn-style disk: {} bytes per logical sector",
                self.port_idx,
                sector_bytes
            );
        }

        Some((sectors, lba48_supported, sector_bytes))
    }
}

/// The largest LBA a 48-bit command FIS can carry. Bytes 4-6 and 8-10 hold
/// six bytes of address and nothing else does: an LBA above this is written
/// truncated, and the drive then reads or writes a completely different
/// sector and reports success. Same idea for the 28-bit form, whose top
/// nibble shares byte 7 with the device select bits.
const LBA48_MAX: u64 = 1 << 48;
const LBA28_MAX: u64 = 1 << 28;

/// Check a transfer against everything the command FIS and the PRDT can
/// actually express, and return its length in *device* sectors.
///
/// The count field is in device sectors, which is not 512 bytes on a 4Kn
/// disk; getting it wrong asks the drive for eight times the data it should
/// and walks off the end of the PRDT.
fn validate_rw(
    prds: &[(u64, usize)],
    buf_len: usize,
    sector_bytes: usize,
    lba: u64,
    lba48: bool,
) -> DeviceResult<usize> {
    if prds.is_empty()
        || prds.len() > PRDT_MAX
        || buf_len == 0
        || sector_bytes == 0
        || !buf_len.is_multiple_of(sector_bytes)
    {
        return Err(DeviceError::InvalidParam);
    }
    // A PRD's byte count is a 22-bit field holding `len - 1`, so no single
    // entry may carry more than 4 MiB, and bit 0 must be 1 -- an odd length
    // is not expressible at all.
    if prds
        .iter()
        .any(|&(_, len)| len == 0 || len > PRD_MAX_BYTES || !len.is_multiple_of(2))
    {
        return Err(DeviceError::InvalidParam);
    }
    let count = buf_len / sector_bytes;
    if lba48 {
        if count > 65536 || lba >= LBA48_MAX || lba + count as u64 > LBA48_MAX {
            return Err(DeviceError::InvalidParam);
        }
    } else if count > LBA28_MAX_SECTORS || lba + count as u64 > LBA28_MAX {
        return Err(DeviceError::InvalidParam);
    }
    Ok(count)
}

/// Lay out a Register Host-to-Device FIS for a read or a write.
///
/// The LBA is split across two runs of bytes with the device-select byte
/// wedged between them, and the two addressing modes disagree about what
/// that byte holds: LBA48 sets only the LBA-mode bit, while LBA28 has to
/// carry the top nibble of the address in it as well.
fn encode_rw_fis(fis: &mut [u8; 64], lba: u64, count: usize, write: bool, lba48: bool) {
    fis[0] = FIS_TYPE_REG_H2D;
    fis[1] = 0x80; // C: this is a command, not a control update
    fis[2] = match (write, lba48) {
        (true, true) => ATA_CMD_WRITE_DMA_EXT,
        (true, false) => ATA_CMD_WRITE_DMA,
        (false, true) => ATA_CMD_READ_DMA_EXT,
        (false, false) => ATA_CMD_READ_DMA,
    };
    fis[4] = lba as u8;
    fis[5] = (lba >> 8) as u8;
    fis[6] = (lba >> 16) as u8;
    if lba48 {
        fis[7] = 0x40; // LBA mode; the address does not reach into this byte
        fis[8] = (lba >> 24) as u8;
        fis[9] = (lba >> 32) as u8;
        fis[10] = (lba >> 40) as u8;
        // A count of 65536 is encoded as zero, which is what truncating to
        // two bytes already does.
        fis[12] = count as u8;
        fis[13] = (count >> 8) as u8;
    } else {
        fis[7] = 0xE0 | ((lba >> 24) & 0x0F) as u8;
        fis[12] = count as u8;
        fis[13] = 0;
    }
}

/// Fill the PRDT from a scatter list.
///
/// The byte count is stored as `len - 1` (a zero-length PRD is not
/// representable), and the interrupt-on-completion bit goes on the last
/// entry only -- put it on every entry and the controller raises an
/// interrupt per descriptor instead of per command.
fn encode_prdt(prdt: &mut [PrdEntry], prds: &[(u64, usize)]) {
    for (i, &(phys, len)) in prds.iter().enumerate() {
        let e = &mut prdt[i];
        e.dba = phys as u32;
        e.dbau = (phys >> 32) as u32;
        let ioc = if i == prds.len() - 1 { 1u32 << 31 } else { 0 };
        e.dbc_ioc = ((len as u32) - 1) | ioc;
    }
}

/// The first PRD a 32-bit-only HBA (CAP.S64A == 0) cannot reach, if any.
/// Such a controller truncates a physical address to its low 32 bits, so the
/// transfer lands on the wrong memory and still reports success.
fn first_prd_above_4g(prds: &[(u64, usize)]) -> Option<(u64, usize)> {
    prds.iter()
        .copied()
        .find(|&(phys, len)| phys + len as u64 > DMA_4G)
}

/// Decode the logical sector size out of IDENTIFY words 106 and 117-118.
///
/// ATA/ATAPI-7 word 106, "Physical/Logical Sector Size": bit 14 set and bit
/// 15 clear mark the word as valid; bit 12 then says the logical sector is
/// longer than the traditional 256 words, in which case words 117-118 hold
/// its size in words. Everything else is a 512-byte disk.
///
/// Only a power-of-two size in [512, 4096] is believed: a drive reporting
/// anything else is likelier to be reporting garbage than to be a sector
/// size worth supporting, and guessing wrong here mis-addresses every single
/// transfer. `None` means "not stated, assume 512"; `Some(Err(words))` means
/// the drive stated something unusable, which is worth a line in the log.
#[allow(clippy::result_unit_err)]
fn identify_sector_bytes(word106: u16, word117: u16, word118: u16) -> Option<Result<usize, usize>> {
    if word106 & (1 << 14) == 0 || word106 & (1 << 15) != 0 || word106 & (1 << 12) == 0 {
        return None;
    }
    let words = (word117 as usize) | ((word118 as usize) << 16);
    let bytes = words.saturating_mul(2);
    if (SECTOR_SIZE..=4096).contains(&bytes) && bytes.is_power_of_two() {
        Some(Ok(bytes))
    } else {
        Some(Err(words))
    }
}

/// Round `len` down to a whole number of device sectors. Every command's byte
/// count has to land on a sector boundary; callers clamp by bounce-buffer size
/// and by the LBA28 sector cap, neither of which is a multiple of a 4Kn
/// sector by construction.
fn whole_sectors(len: usize, sector_bytes: usize) -> usize {
    len - len % sector_bytes
}

/// Translate a virtually contiguous kernel buffer into physical ranges
/// suitable for a PRDT, coalescing physically adjacent pages. Returns the
/// number of ranges, or `None` if a page fails to translate or the buffer
/// would need more than `PRDT_MAX` entries (callers then fall back to the
/// bounce buffer).
fn build_prds(vaddr: usize, len: usize, prds: &mut [(u64, usize); PRDT_MAX]) -> Option<usize> {
    build_prds_with(vaddr, len, prds, |va| virt_to_phys(va) as u64)
}

/// The body of [`build_prds`], with the page-table lookup passed in so the
/// splitting can be exercised against a mapping chosen by the caller.
fn build_prds_with<F: Fn(usize) -> u64>(
    vaddr: usize,
    len: usize,
    prds: &mut [(u64, usize); PRDT_MAX],
    translate: F,
) -> Option<usize> {
    let mut n = 0usize;
    let mut va = vaddr;
    let end = vaddr + len;
    while va < end {
        let page_rem = 4096 - (va & 4095);
        let piece = page_rem.min(end - va);
        let pa = translate(va);
        if pa == 0 {
            return None;
        }
        if n > 0 && prds[n - 1].0 + prds[n - 1].1 as u64 == pa {
            prds[n - 1].1 += piece;
        } else {
            if n == PRDT_MAX {
                return None;
            }
            prds[n] = (pa, piece);
            n += 1;
        }
        va += piece;
    }
    Some(n)
}

pub struct AhciInterface {
    /// What it has transferred, for `/proc/diskstats`.
    io: crate::scheme::IoStats,
    name: String,
    port: Mutex<AhciPort>,
    /// Capacity in 512-byte sectors (the `BlockScheme` unit), not in device
    /// sectors — the two differ on a 4Kn disk.
    capacity: u64,
    /// Device logical sector size in bytes; see `AhciPort::sector_bytes`.
    sector_bytes: usize,
    /// Page-aligned DMA bounce buffer for callers whose buffers are not
    /// page-aligned (`BOUNCE_PAGES` contiguous pages).
    bounce_phys: usize,
    bounce_virt: usize,
    bounce_len: usize,
}

impl AhciInterface {
    /// Reset the HBA once and enumerate **every** port that has a disk,
    /// returning one [`AhciInterface`] per attached SATA device. (The old
    /// `new` returned only the first disk, so Eclipse could never use a
    /// second SATA drive on the same controller.)
    pub fn new_all(base: usize, _irq: usize) -> DeviceResult<Vec<Self>> {
        unsafe {
            // AHCI spec §10.6: BIOS/OS Handoff.
            // On real hardware the BIOS may still own the HBA (BOHC.BOS=1).
            // Request ownership and wait for the BIOS to release before resetting.
            let bohc = read_volatile((base + HBA_BOHC) as *const u32);
            if bohc & BOHC_BOS != 0 {
                crate::klog_info!(
                    "[AHCI] BIOS owns HBA (BOHC={:#x}), requesting handoff",
                    bohc
                );
                write_volatile((base + HBA_BOHC) as *mut u32, bohc | BOHC_OOS);
                // Wait up to 25 ms for BIOS to clear BOS
                wait_until(25_000, || {
                    read_volatile((base + HBA_BOHC) as *const u32) & BOHC_BOS == 0
                });
                // If BIOS is still busy (BB=1) wait up to 2 s more
                if read_volatile((base + HBA_BOHC) as *const u32) & BOHC_BB != 0 {
                    wait_until(2_000_000, || {
                        read_volatile((base + HBA_BOHC) as *const u32) & BOHC_BB == 0
                    });
                }
                crate::klog_info!(
                    "[AHCI] BOHC after handoff: {:#x}",
                    read_volatile((base + HBA_BOHC) as *const u32)
                );
            }

            // Global HBA reset
            write_volatile((base + HBA_GHC) as *mut u32, GHC_AE);
            write_volatile((base + HBA_GHC) as *mut u32, GHC_AE | GHC_HR);
            // Wait for HBA Global Reset to self-clear (spec: ≤1 second)
            if !wait_until(HBA_RESET_TIMEOUT_US, || {
                read_volatile((base + HBA_GHC) as *const u32) & GHC_HR == 0
            }) {
                crate::klog_err!("[AHCI] HBA reset timeout — controller may not be functional");
            }
            // Re-enable AHCI mode (do NOT set GHC_IE — polling mode only)
            write_volatile((base + HBA_GHC) as *mut u32, GHC_AE);
            // Let the HBA and PHY layers stabilise (~1 ms)
            udelay(1_000);
        }

        let cap = unsafe { read_volatile((base + HBA_CAP) as *const u32) };
        let supports_64bit = cap & (1 << 31) != 0;
        let ncq = cap & (1 << 30) != 0;
        crate::klog_info!(
            "[AHCI] CAP={:#010x} S64A(64-bit DMA)={} SNCQ={} slots={}",
            cap,
            supports_64bit,
            ncq,
            ((cap >> 8) & 0x1f) + 1,
        );
        if !supports_64bit {
            crate::klog_warn!(
                "[AHCI] controller does NOT support 64-bit DMA; all DMA buffers must stay below 4 GiB"
            );
        }

        let pi = unsafe { read_volatile((base + HBA_PI) as *const u32) };

        // After a global HBA reset the SATA link can take up to 2 seconds to
        // re-establish.  Wait until at least one implemented port shows DET≠0
        // before scanning individual ports, so we don't skip them prematurely.
        let _ = wait_until(2_000_000, || {
            for i in 0..32u32 {
                if pi & (1 << i) == 0 {
                    continue;
                }
                let pbase = base + 0x100 + (i as usize * 0x80);
                let det = unsafe { read_volatile((pbase + PORT_SSTS) as *const u32) } & 0xF;
                if det != 0 {
                    return true;
                }
            }
            false
        });

        let mut disks: Vec<Self> = Vec::new();
        for i in 0..32 {
            if pi & (1 << i) != 0 {
                let pbase = base + 0x100 + (i * 0x80);
                // The command list, the received-FIS area and the command
                // table all live in this block, and the HBA is programmed with
                // its address for the life of the port.
                let Some((dma_vaddr, dma_paddr)) =
                    hba_dma(DMA_PAGES, supports_64bit, "the port's DMA structures")
                else {
                    continue;
                };

                let mut port = AhciPort {
                    base: pbase,
                    port_idx: i as u32,
                    cl_phys: dma_paddr as u64,
                    cl_virt: dma_vaddr,
                    fb_phys: (dma_paddr + 1024) as u64,
                    _fb_virt: dma_vaddr + 1024,
                    ct_phys: (dma_paddr + 4096) as u64,
                    ct_virt: dma_vaddr + 4096,
                    // Assume LBA48 until IDENTIFY says otherwise; READ/WRITE DMA
                    // EXT is mandatory on every SATA device.
                    lba48: true,
                    // Corrected by IDENTIFY below; 512 is right for all but
                    // 4Kn disks and is the safe assumption until we have read
                    // word 106.
                    sector_bytes: SECTOR_SIZE,
                    supports_64bit,
                };

                // Skip ports that are explicitly disabled (DET=4).
                // Do NOT skip DET=0, because link negotiation might not have
                // completed yet or requires a COMRESET to start.
                let det = port.read_reg(PORT_SSTS) & 0xF;
                if det == 4 {
                    unsafe {
                        drivers_dma_dealloc(dma_paddr, DMA_PAGES);
                    }
                    continue;
                }

                if !port.init() {
                    unsafe {
                        drivers_dma_dealloc(dma_paddr, DMA_PAGES);
                    }
                    continue;
                }

                // Wait up to 1 second for PORT_SIG to become valid.
                let mut sig = 0;
                for _ in 0..100 {
                    sig = port.read_reg(PORT_SIG);
                    if sig != 0 && sig != 0xFFFF_FFFF {
                        break;
                    }
                    udelay(10_000); // 10 ms between polls
                }

                // Accept known ATA signature or any non-zero SIG when DET=3
                // (device present, PHY comms up). Some real controllers populate
                // SIG asynchronously and may show 0 even after link-up; IDENTIFY
                // will confirm whether a disk is actually there.
                let is_ata =
                    sig == HBA_SIG_ATA || (sig == 0 && port.read_reg(PORT_SSTS) & 0xF == 3);
                if is_ata {
                    if let Some((sectors, lba48, sector_bytes)) = port.identify() {
                        port.lba48 = lba48;
                        port.sector_bytes = sector_bytes;
                        // `capacity` is in the 512-byte units the BlockScheme
                        // API speaks, so a 4Kn disk's device sectors have to be
                        // scaled up or the upper half of the disk disappears.
                        let capacity_512 =
                            sectors.saturating_mul((sector_bytes / SECTOR_SIZE) as u64);
                        if sectors == 0 {
                            crate::klog_warn!(
                                "[AHCI] port {} reported 0 sectors after IDENTIFY; skipping device",
                                i
                            );
                            unsafe {
                                drivers_dma_dealloc(dma_paddr, DMA_PAGES);
                            }
                            continue;
                        }
                        if capacity_512 >= 2097152 {
                            warn!(
                                "ahci{}: SATA disk attached, {} sectors of {}B ({} GiB)",
                                i,
                                sectors,
                                sector_bytes,
                                capacity_512 / 2097152
                            );
                        } else {
                            warn!(
                                "ahci{}: SATA disk attached, {} sectors of {}B ({} MiB)",
                                i,
                                sectors,
                                sector_bytes,
                                capacity_512 / 2048
                            );
                        }
                        // Every data transfer DMAs through this bounce buffer
                        // (the zero-copy path is disabled), so a buffer the HBA
                        // cannot reach corrupts every read and write silently.
                        // This is the one site that always asked both questions;
                        // now all three ask them in the same place.
                        let Some((bounce_virt, bounce_phys)) =
                            hba_dma(BOUNCE_PAGES, supports_64bit, "the bounce buffer")
                        else {
                            unsafe { drivers_dma_dealloc(dma_paddr, DMA_PAGES) };
                            continue;
                        };
                        crate::klog_info!(
                            "[AHCI] port {} bounce buffer at {:#x}..{:#x} ({}-bit DMA)",
                            i,
                            bounce_phys,
                            bounce_phys + BOUNCE_PAGES * 4096,
                            if supports_64bit { 64 } else { 32 },
                        );
                        disks.push(Self {
                            io: crate::scheme::IoStats::new(),
                            name: format!("ahci-{}", i),
                            port: Mutex::new(port),
                            capacity: capacity_512,
                            sector_bytes,
                            bounce_phys,
                            bounce_virt,
                            bounce_len: BOUNCE_PAGES * 4096,
                        });
                        continue;
                    } else {
                        crate::klog_warn!("[AHCI] port {} IDENTIFY failed", i);
                        unsafe {
                            drivers_dma_dealloc(dma_paddr, DMA_PAGES);
                        }
                    }
                } else {
                    crate::klog_warn!("[AHCI] port {} signature is not ATA: {:#x}", i, sig);
                    unsafe {
                        drivers_dma_dealloc(dma_paddr, DMA_PAGES);
                    }
                }
            }
        }

        if disks.is_empty() {
            Err(DeviceError::NoResources)
        } else {
            Ok(disks)
        }
    }
}

impl AhciInterface {
    /// Validate a request and return the sector count, or `InvalidParam`.
    fn check_request(&self, block_id: usize, len: usize) -> DeviceResult<usize> {
        check_request(block_id, len, self.capacity)
    }

    fn max_chunk(&self, lba48: bool, path_max: usize) -> usize {
        max_chunk(lba48, path_max, self.sector_bytes)
    }
}

/// Validate a `BlockScheme` request against the disk and return its length in
/// 512-byte blocks, which is the unit that API speaks whatever the drive's
/// own sector size is.
fn check_request(block_id: usize, len: usize, capacity: u64) -> DeviceResult<usize> {
    if len == 0 || !len.is_multiple_of(SECTOR_SIZE) {
        return Err(DeviceError::InvalidParam);
    }
    let nsectors = len / SECTOR_SIZE;
    match block_id.checked_add(nsectors) {
        Some(end) if end as u64 <= capacity => Ok(nsectors),
        _ => Err(DeviceError::InvalidParam),
    }
}

/// Largest chunk a single command may move on this device, in bytes and
/// always a whole number of *device* sectors. The LBA28 cap is a sector
/// count, so on a 4Kn disk it is worth eight times as many bytes.
///
/// This must never come out zero: the transfer loops advance by exactly this
/// much and would otherwise spin for ever.
fn max_chunk(lba48: bool, path_max: usize, sector_bytes: usize) -> usize {
    let cap = if lba48 {
        path_max
    } else {
        path_max.min(LBA28_MAX_SECTORS * sector_bytes)
    };
    cap - cap % sector_bytes
}

impl AhciInterface {
    // The transfers themselves; the trait's methods count them ([`crate::scheme::IoStats`]).
    fn read_uncounted(&self, block_id: usize, read_buf: &mut [u8]) -> DeviceResult {
        self.check_request(block_id, read_buf.len())?;
        let port = self.port.lock();
        let sector_bytes = self.sector_bytes;
        let mut byte_addr = block_id * SECTOR_SIZE;
        let mut done = 0usize;
        while done < read_buf.len() {
            let remaining = read_buf.len() - done;
            let lba = (byte_addr / sector_bytes) as u64;
            let off = byte_addr % sector_bytes;

            if off != 0 || remaining < sector_bytes {
                // Partial device sector: pull the whole sector in and copy out
                // the slice the caller asked for.
                let take = remaining.min(sector_bytes - off);
                port.rw_block(lba, &[(self.bounce_phys as u64, sector_bytes)], false)?;
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        (self.bounce_virt + off) as *const u8,
                        read_buf.as_mut_ptr().add(done),
                        take,
                    );
                }
                done += take;
                byte_addr += take;
                continue;
            }

            let ptr = unsafe { read_buf.as_ptr().add(done) } as usize;
            let mut prds = [(0u64, 0usize); PRDT_MAX];
            let mut chunk = 0usize;
            // Zero-copy DMA straight into the caller's buffer is unvalidated (no
            // coherence/pinning audit against real hardware) -- keep it off until
            // it has been proven safe. A `master`-only commit, 1b1d289b, briefly
            // re-enabled this with no such audit; never merged into this branch,
            // but don't flip this back on via a future merge without one.
            if ptr.is_multiple_of(4096) && false {
                // Zero-copy: DMA straight into the caller's buffer, page by page.
                let want = whole_sectors(
                    remaining.min(self.max_chunk(port.lba48, DIRECT_MAX_BYTES)),
                    sector_bytes,
                );
                if let Some(n) = build_prds(ptr, want, &mut prds) {
                    port.rw_block(lba, &prds[..n], false)?;
                    chunk = want;
                }
            }
            if chunk == 0 {
                chunk = whole_sectors(
                    remaining.min(self.max_chunk(port.lba48, self.bounce_len)),
                    sector_bytes,
                );
                port.rw_block(lba, &[(self.bounce_phys as u64, chunk)], false)?;
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        self.bounce_virt as *const u8,
                        read_buf.as_mut_ptr().add(done),
                        chunk,
                    );
                }
            }
            done += chunk;
            byte_addr += chunk;
        }
        Ok(())
    }

    fn write_uncounted(&self, block_id: usize, write_buf: &[u8]) -> DeviceResult {
        self.check_request(block_id, write_buf.len())?;
        let port = self.port.lock();
        let sector_bytes = self.sector_bytes;
        let mut byte_addr = block_id * SECTOR_SIZE;
        let mut done = 0usize;
        while done < write_buf.len() {
            let remaining = write_buf.len() - done;
            let lba = (byte_addr / sector_bytes) as u64;
            let off = byte_addr % sector_bytes;

            if off != 0 || remaining < sector_bytes {
                // Partial device-sector update: read-modify-write. Writing the
                // sector without reading it first would zero the bytes either
                // side of the caller's range.
                let take = remaining.min(sector_bytes - off);
                port.rw_block(lba, &[(self.bounce_phys as u64, sector_bytes)], false)?;
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        write_buf.as_ptr().add(done),
                        (self.bounce_virt + off) as *mut u8,
                        take,
                    );
                }
                port.rw_block(lba, &[(self.bounce_phys as u64, sector_bytes)], true)?;
                done += take;
                byte_addr += take;
                continue;
            }

            let ptr = unsafe { write_buf.as_ptr().add(done) } as usize;
            let mut prds = [(0u64, 0usize); PRDT_MAX];
            let mut chunk = 0usize;
            // See read_block above: zero-copy DMA is unvalidated, kept off deliberately.
            if ptr.is_multiple_of(4096) && false {
                let want = whole_sectors(
                    remaining.min(self.max_chunk(port.lba48, DIRECT_MAX_BYTES)),
                    sector_bytes,
                );
                if let Some(n) = build_prds(ptr, want, &mut prds) {
                    port.rw_block(lba, &prds[..n], true)?;
                    chunk = want;
                }
            }
            if chunk == 0 {
                chunk = whole_sectors(
                    remaining.min(self.max_chunk(port.lba48, self.bounce_len)),
                    sector_bytes,
                );
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        write_buf.as_ptr().add(done),
                        self.bounce_virt as *mut u8,
                        chunk,
                    );
                }
                port.rw_block(lba, &[(self.bounce_phys as u64, chunk)], true)?;
            }
            done += chunk;
            byte_addr += chunk;
        }
        Ok(())
    }
}

impl BlockScheme for AhciInterface {
    // `block_id` indexes 512-byte sectors; `buf.len()` may be any multiple of
    // 512 and is transferred in as few commands as possible. A 4Kn disk cannot
    // address anything smaller than its own 4096-byte sector, so a request
    // that begins or ends inside one is completed by read-modify-write through
    // the bounce buffer, exactly as the NVMe driver does for a large LBA.
    fn read_block(&self, block_id: usize, read_buf: &mut [u8]) -> DeviceResult {
        let r = self.read_uncounted(block_id, read_buf);
        self.io.note_read(&r, read_buf.len());
        r
    }

    fn write_block(&self, block_id: usize, write_buf: &[u8]) -> DeviceResult {
        let r = self.write_uncounted(block_id, write_buf);
        self.io.note_write(&r, write_buf.len());
        r
    }

    fn io_stats(&self) -> Option<crate::scheme::IoSnapshot> {
        Some(self.io.snapshot())
    }

    fn flush(&self) -> DeviceResult {
        self.port.lock().flush_cache()
    }

    fn block_count(&self) -> usize {
        self.capacity as usize
    }

    // The sector size the drive itself addresses, from IDENTIFY word 106.
    // Reads and writes above translate the 512-byte `block_id` onto it; the
    // partition tables on the disk are laid out in *these* units.
    fn logical_block_size(&self) -> usize {
        self.sector_bytes
    }
}

impl Scheme for AhciInterface {
    fn name(&self) -> &str {
        &self.name
    }

    fn handle_irq(&self, _irq: usize) {}
}

pub struct AhciDriverPci;

impl PciDriver for AhciDriverPci {
    fn name(&self) -> &str {
        "ahci"
    }

    fn matched(&self, _vendor_id: u16, _device_id: u16) -> bool {
        false
    }

    fn matched_dev(&self, dev: &PCIDevice) -> bool {
        // Match standard AHCI (SATA, IDE, or RAID subclass in AHCI mode):
        // class=0x01 (mass storage), prog_if=0x01 (AHCI)
        dev.id.class == 0x01
            && dev.id.prog_if == 0x01
            && (dev.id.subclass == 0x06 || dev.id.subclass == 0x01 || dev.id.subclass == 0x04)
    }

    fn init(
        &self,
        dev: &PCIDevice,
        mapper: &Option<Arc<dyn IoMapper>>,
        irq: Option<usize>,
    ) -> DeviceResult<Device> {
        // AHCI ABAR lives in BAR5 (config offset 0x24). Some firmware/VMs (e.g.
        // VirtualBox) leave `dev.bars[5]` empty even though the register is valid.
        let (addr, len) = if let Some(BAR::Memory(a, l, _, _)) = dev.bars[5] {
            (a as usize, l as usize)
        } else {
            #[cfg(target_arch = "x86_64")]
            {
                use crate::bus::pci::{read_bar_addr, PortOpsImpl, BAR5_REG, PCI_ACCESS};
                let a =
                    unsafe { read_bar_addr(&PortOpsImpl, PCI_ACCESS, dev.loc, BAR5_REG) as usize };
                if a == 0 {
                    return Err(DeviceError::NotSupported);
                }
                (a, 4096 * 8)
            }
            #[cfg(not(target_arch = "x86_64"))]
            {
                return Err(DeviceError::NotSupported);
            }
        };

        if addr == 0 {
            return Err(DeviceError::NotSupported);
        }

        let map_len = len.max(4096 * 8);

        // Through the base the mapper returns: see `bus::resolve_window`.
        let mapped_vaddr = crate::bus::resolve_window(mapper, addr, map_len, 0);

        #[cfg(any(target_arch = "x86_64", target_arch = "riscv64"))]
        unsafe {
            let ops = &crate::bus::pci::PortOpsImpl;
            let am = crate::bus::pci::PCI_ACCESS;
            let pci_command = am.read16(ops, dev.loc, 0x04);
            crate::bus::pci::cfgwrite::cfg_write16(
                ops,
                am,
                dev.loc,
                0x04,
                pci_command | 0x0004 | 0x0002 | 0x0001,
            );
        }

        // `udriver=ahci@N`: the controller, with every disk on it, is a
        // userspace driver's (`tools/eclipse-udrivers`), and the kernel
        // does not so much as reset it until that driver dies. Counted
        // either way, so `@N` names the same controller whatever the
        // command line says. After the command register above: the driver
        // needs the controller's memory decoding and its bus mastering.
        if crate::user::reserve_if(
            crate::user::AHCI,
            true,
            crate::user::Transport::Pci,
            addr,
            map_len,
            || crate::user::Wiring {
                // The MSI that `bus::pci` armed; x86 MSI numbers sit 32
                // below their vectors, which is what the APIC takes.
                irq: irq.map(|irq| {
                    if cfg!(target_arch = "x86_64") {
                        irq + 32
                    } else {
                        irq
                    }
                }),
                vaddr: Some(mapped_vaddr),
            },
        ) {
            return Err(DeviceError::NotSupported);
        }

        let vaddr = mapped_vaddr;
        let vector = irq.map(|idx| idx + 32).unwrap_or(33);
        let mut disks = AhciInterface::new_all(vaddr, vector)?;
        // The PCI probe framework returns a single `Device` per function, but
        // one AHCI controller can host several disks. Return the first here and
        // stash the rest; `pci::init` drains them after the bus scan so each
        // SATA disk is registered as its own block device.
        let first = disks.remove(0);
        for extra in disks {
            EXTRA_DISKS.lock().push(Device::Block(Arc::new(extra)));
        }
        Ok(Device::Block(Arc::new(first)))
    }
}

/// Additional SATA disks found on AHCI controllers beyond the first one on each
/// controller. The PCI probe returns a single `Device` per function, so the
/// extra disks are parked here and drained by `pci::init` after the bus scan.
static EXTRA_DISKS: Mutex<Vec<Device>> = Mutex::new(Vec::new());

/// Take (and clear) the AHCI disks discovered beyond the first per controller.
pub fn take_extra_disks() -> Vec<Device> {
    core::mem::take(&mut *EXTRA_DISKS.lock())
}

/// Un HBA de AHCI falso en memoria del anfitrión, para los caminos que
/// hablan con el controlador.
#[cfg(test)]
mod ahci_fake;

/// El motor: enumerar el puerto, el IDENTIFY, y mover un bloque.
#[cfg(test)]
mod engine_tests;

#[cfg(test)]
mod command_tests {
    //! Host tests for the parts of the AHCI driver a real controller reads
    //! and QEMU does not.
    //!
    //! Every byte below goes straight onto the wire: the command FIS the
    //! drive decodes, and the PRDT the HBA walks to find the data. Get one
    //! field wrong and the drive happily reads or writes a *different* part
    //! of the disk, or DMAs into memory that belongs to something else, and
    //! the command still completes with no error bit set. There is no log
    //! line for that -- the first sign is a corrupt filesystem.
    //!
    //! None of this is reachable from CI: eclipse boots in QEMU from an
    //! image in RAM, so the AHCI path never runs a single line there. On a
    //! real machine it is the root filesystem.

    use super::*;

    fn fis_for(lba: u64, count: usize, write: bool, lba48: bool) -> [u8; 64] {
        let mut fis = [0u8; 64];
        encode_rw_fis(&mut fis, lba, count, write, lba48);
        fis
    }

    fn prdt(n: usize) -> Vec<PrdEntry> {
        (0..n)
            .map(|_| PrdEntry {
                dba: 0,
                dbau: 0,
                _rsvd: 0,
                dbc_ioc: 0,
            })
            .collect()
    }

    // --- the command FIS ---

    #[test]
    fn a_read_command_names_itself_as_one() {
        // Byte 0 is the FIS type and byte 1's top bit is the C flag, which is
        // what distinguishes "run this command" from "update the control
        // register". Without C the drive takes the FIS as a device-control
        // write and never transfers anything, and the command times out.
        let fis = fis_for(0, 1, false, true);
        assert_eq!(fis[0], FIS_TYPE_REG_H2D);
        assert_eq!(fis[1] & 0x80, 0x80, "the C bit is not set");
        assert_eq!(fis[2], ATA_CMD_READ_DMA_EXT);
    }

    #[test]
    fn each_direction_and_addressing_mode_has_its_own_opcode() {
        // Sending the 28-bit opcode with a 48-bit address is the classic way
        // to write to the wrong half of a large disk.
        assert_eq!(fis_for(0, 1, false, true)[2], ATA_CMD_READ_DMA_EXT);
        assert_eq!(fis_for(0, 1, true, true)[2], ATA_CMD_WRITE_DMA_EXT);
        assert_eq!(fis_for(0, 1, false, false)[2], ATA_CMD_READ_DMA);
        assert_eq!(fis_for(0, 1, true, false)[2], ATA_CMD_WRITE_DMA);
    }

    #[test]
    fn a_48_bit_lba_is_split_across_the_two_runs_of_address_bytes() {
        // Bytes 4-6 hold the low three, bytes 8-10 the high three, and the
        // device-select byte sits between them. Every byte here is distinct
        // so a swapped or dropped one cannot hide.
        let fis = fis_for(0x0605_0403_0201, 1, false, true);
        assert_eq!(
            [fis[4], fis[5], fis[6], fis[8], fis[9], fis[10]],
            [0x01, 0x02, 0x03, 0x04, 0x05, 0x06]
        );
        assert_eq!(fis[7], 0x40, "LBA mode, and no address in this byte");
    }

    #[test]
    fn a_28_bit_lba_carries_its_top_nibble_in_the_device_byte() {
        // The 28-bit form has nowhere else to put bits 24-27: they share byte
        // 7 with the 0xE0 select bits. Dropping them addresses somewhere in
        // the first 8 GiB of the disk instead.
        let fis = fis_for(0x0FED_CBA9, 1, false, false);
        assert_eq!([fis[4], fis[5], fis[6]], [0xA9, 0xCB, 0xED]);
        assert_eq!(fis[7], 0xE0 | 0x0F);
        assert_eq!(fis[8], 0, "the 48-bit address bytes stay clear");
    }

    #[test]
    fn the_largest_48_bit_transfer_encodes_its_count_as_zero() {
        // 65536 sectors is the maximum and the spec spells it as a count of
        // 0; 65535 is spelled normally. Rejecting the larger one instead
        // would cap every transfer at 32 MiB.
        let fis = fis_for(0, 65536, false, true);
        assert_eq!((fis[12], fis[13]), (0, 0));
        let fis = fis_for(0, 65535, false, true);
        assert_eq!((fis[12], fis[13]), (0xFF, 0xFF));
        let fis = fis_for(0, 256, false, true);
        assert_eq!((fis[12], fis[13]), (0x00, 0x01));
    }

    #[test]
    fn a_28_bit_command_leaves_the_high_count_byte_clear() {
        // Its count is one byte wide; byte 13 belongs to the 48-bit form
        // only. `validate_rw` caps a 28-bit transfer at 255 sectors, so
        // today the two spellings happen to agree -- but the encoder is what
        // decides what goes on the wire, and it has to be right on its own
        // for the day that cap moves.
        let fis = fis_for(0, 255, false, false);
        assert_eq!((fis[12], fis[13]), (255, 0));
        let fis = fis_for(0, 0x1FF, false, false);
        assert_eq!(fis[13], 0, "byte 13 is not part of a 28-bit command");
    }

    // --- the PRDT ---

    #[test]
    fn a_prd_stores_one_less_than_its_byte_count() {
        // The field cannot express zero, so it holds len - 1. Storing len
        // itself makes the controller move one byte too many into the next
        // buffer.
        let mut t = prdt(1);
        encode_prdt(&mut t, &[(0x1000, 4096)]);
        assert_eq!(t[0].dbc_ioc & 0x003F_FFFF, 4095);
    }

    #[test]
    fn only_the_last_prd_asks_for_an_interrupt() {
        // The bit means "interrupt when this descriptor is done". On every
        // entry it is one interrupt per page instead of one per command.
        let mut t = prdt(3);
        encode_prdt(&mut t, &[(0x1000, 4096), (0x9000, 4096), (0x2000, 512)]);
        assert_eq!(t[0].dbc_ioc & (1 << 31), 0);
        assert_eq!(t[1].dbc_ioc & (1 << 31), 0);
        assert_eq!(t[2].dbc_ioc & (1 << 31), 1 << 31);
    }

    #[test]
    fn a_prd_address_above_4_gib_keeps_its_high_half() {
        // The address is two separate 32-bit words. Dropping the upper one
        // silently aims the transfer at the same offset in the first 4 GiB
        // of RAM, which on a machine with plenty of memory is somebody
        // else's page.
        let mut t = prdt(1);
        encode_prdt(&mut t, &[(0x0000_0007_ABCD_E000, 4096)]);
        assert_eq!(t[0].dba, 0xABCD_E000);
        assert_eq!(t[0].dbau, 7);
    }

    #[test]
    fn a_single_entry_list_still_gets_the_interrupt_bit() {
        let mut t = prdt(1);
        encode_prdt(&mut t, &[(0x1000, 512)]);
        assert_eq!(t[0].dbc_ioc, 511 | (1 << 31));
    }

    // --- what never reaches the wire ---

    #[test]
    fn the_sector_count_is_in_device_sectors_not_in_512_byte_blocks() {
        // This is the whole 4Kn hazard: 4096 bytes is eight blocks to the
        // filesystem and one sector to the drive. Asking for eight would
        // fetch 32 KiB and run off the end of the PRDT.
        assert_eq!(
            validate_rw(&[(0x1000, 4096)], 4096, 4096, 0, true).unwrap(),
            1
        );
        assert_eq!(
            validate_rw(&[(0x1000, 4096)], 4096, 512, 0, true).unwrap(),
            8
        );
    }

    #[test]
    fn a_transfer_that_is_not_a_whole_number_of_device_sectors_is_refused() {
        // A 4Kn drive cannot address half a sector; the caller has to do
        // read-modify-write instead.
        assert!(validate_rw(&[(0x1000, 512)], 512, 4096, 0, true).is_err());
        assert!(validate_rw(&[(0x1000, 512)], 512, 512, 0, true).is_ok());
    }

    #[test]
    fn an_empty_or_oversized_scatter_list_is_refused() {
        assert!(validate_rw(&[], 0, 512, 0, true).is_err());
        let many: Vec<(u64, usize)> = (0..PRDT_MAX + 1)
            .map(|i| ((i as u64 + 1) * 0x2000, 512))
            .collect();
        let total = many.iter().map(|p| p.1).sum();
        assert!(
            validate_rw(&many, total, 512, 0, true).is_err(),
            "the table only has {} entries",
            PRDT_MAX
        );
        let fits = &many[..PRDT_MAX];
        let total = fits.iter().map(|p| p.1).sum();
        assert!(validate_rw(fits, total, 512, 0, true).is_ok());
    }

    #[test]
    fn an_lba_the_command_cannot_express_is_refused_rather_than_truncated() {
        // The FIS has six bytes of address and no more. An LBA above that is
        // written truncated and the drive reads a completely different
        // sector, successfully. The capacity this is bounded against comes
        // from the drive's own IDENTIFY words, so a drive that misreports
        // its size is all it takes to get here.
        assert!(validate_rw(&[(0x1000, 512)], 512, 512, LBA48_MAX, true).is_err());
        assert!(validate_rw(&[(0x1000, 512)], 512, 512, LBA48_MAX - 1, true).is_ok());
        // ...and the last sector of the address space is still addressable,
        // but a transfer running one past the end is not.
        assert!(validate_rw(&[(0x1000, 1024)], 1024, 512, LBA48_MAX - 1, true).is_err());
    }

    #[test]
    fn a_28_bit_transfer_running_past_the_28_bit_limit_is_refused() {
        assert!(validate_rw(&[(0x1000, 512)], 512, 512, LBA28_MAX - 1, false).is_ok());
        assert!(validate_rw(&[(0x1000, 1024)], 1024, 512, LBA28_MAX - 1, false).is_err());
        assert!(validate_rw(&[(0x1000, 512)], 512, 512, LBA28_MAX, false).is_err());
    }

    #[test]
    fn the_two_addressing_modes_have_different_sector_count_limits() {
        // LBA28 tops out at 255 sectors per command and LBA48 at 65536.
        let ok28 = LBA28_MAX_SECTORS * 512;
        assert!(validate_rw(&[(0x1000, ok28)], ok28, 512, 0, false).is_ok());
        let too28 = ok28 + 512;
        assert!(validate_rw(&[(0x1000, too28)], too28, 512, 0, false).is_err());
        // The same byte count is fine in 48-bit mode.
        assert!(validate_rw(&[(0x1000, too28)], too28, 512, 0, true).is_ok());

        // And 48-bit mode has a cap of its own: the sector count field is 16
        // bits with zero meaning 65536, so that is the most one command can
        // carry. One sector more wraps the field, and the drive transfers
        // either nothing or 65536 sectors' worth over the caller's buffer --
        // 32 MiB of it, from a command that looked accepted.
        let whole = 65_536 * 512;
        let prd = PRD_MAX_BYTES;
        let full: alloc::vec::Vec<(u64, usize)> = (0..whole / prd)
            .map(|i| (0x1000 + (i * prd) as u64, prd))
            .collect();
        assert_eq!(full.iter().map(|&(_, n)| n).sum::<usize>(), whole);
        assert!(validate_rw(&full, whole, 512, 0, true).is_ok());
        let mut over = full.clone();
        over.push((0x1000 + whole as u64, 512));
        assert!(validate_rw(&over, whole + 512, 512, 0, true).is_err());
    }

    #[test]
    fn a_scatter_entry_longer_than_one_prd_can_describe_is_refused() {
        // The byte count field is 22 bits. A longer entry spills into the
        // reserved bits and the controller moves the wrong amount.
        let big = PRD_MAX_BYTES;
        assert!(validate_rw(&[(0x1000, big)], big, 512, 0, true).is_ok());
        let over = PRD_MAX_BYTES + 512;
        assert!(validate_rw(&[(0x1000, over)], over, 512, 0, true).is_err());
    }

    #[test]
    fn an_odd_length_scatter_entry_is_refused() {
        // Bit 0 of the byte count must read back as 1, which only happens
        // when the length is even. An odd one is not expressible at all.
        assert!(validate_rw(&[(0x1000, 511), (0x2000, 1)], 512, 512, 0, true).is_err());
        assert!(validate_rw(&[(0x1000, 510), (0x2000, 2)], 512, 512, 0, true).is_ok());
    }

    #[test]
    fn a_zero_length_scatter_entry_is_refused() {
        // It would encode as `0 - 1`, which reads back as a 4 MiB transfer.
        assert!(validate_rw(&[(0x1000, 512), (0x2000, 0)], 512, 512, 0, true).is_err());
    }

    #[test]
    fn a_prd_beyond_4_gib_is_spotted_on_a_32_bit_only_controller() {
        assert!(first_prd_above_4g(&[(0x1000, 4096), (0x9000, 4096)]).is_none());
        // The last byte of the 4 GiB boundary is still reachable; one past it
        // is not.
        assert!(first_prd_above_4g(&[(DMA_4G - 4096, 4096)]).is_none());
        assert_eq!(
            first_prd_above_4g(&[(0x1000, 4096), (DMA_4G - 512, 4096)]),
            Some((DMA_4G - 512, 4096)),
            "a descriptor straddling the boundary is just as unreachable"
        );
    }

    // --- the scatter list itself ---

    fn empty_prds() -> [(u64, usize); PRDT_MAX] {
        [(0u64, 0usize); PRDT_MAX]
    }

    /// A mapping that scatters page `n` of the test buffer to physical page
    /// `2n + 1`, so no two consecutive pages are adjacent and nothing can
    /// coalesce by accident.
    fn scattered(va: usize) -> u64 {
        let page = (va - 0x10_0000) / 4096;
        ((2 * page as u64 + 1) * 4096) + (va & 4095) as u64
    }

    #[test]
    fn a_scattered_buffer_needs_one_entry_per_page() {
        // A kernel buffer is contiguous in virtual memory and almost never in
        // physical memory. Assuming otherwise DMAs into whatever happens to
        // follow the first page.
        let mut prds = empty_prds();
        let n = build_prds_with(0x10_0000, 4 * 4096, &mut prds, scattered).unwrap();
        assert_eq!(n, 4);
        assert_eq!(prds[0], (4096, 4096));
        assert_eq!(prds[1], (3 * 4096, 4096));
        assert_eq!(prds[2], (5 * 4096, 4096));
        assert_eq!(prds[3], (7 * 4096, 4096));
    }

    #[test]
    fn physically_adjacent_pages_are_merged_into_one_entry() {
        // The table has 56 slots; without merging, a 224 KiB request that is
        // physically contiguous would still need all of them and anything
        // larger would fall back to the bounce buffer for nothing.
        let mut prds = empty_prds();
        let n = build_prds_with(0x10_0000, 8 * 4096, &mut prds, |va| va as u64).unwrap();
        assert_eq!(n, 1, "one contiguous run is one descriptor");
        assert_eq!(prds[0], (0x10_0000, 8 * 4096));
    }

    #[test]
    fn a_buffer_that_starts_mid_page_splits_at_the_page_boundary() {
        // Only the first piece is short. Splitting every piece at 4096 from
        // the start instead would run each descriptor over a page boundary
        // it has no translation for.
        let mut prds = empty_prds();
        let n = build_prds_with(0x10_0000 + 4000, 4096 + 200, &mut prds, scattered).unwrap();
        assert_eq!(n, 3, "96 bytes, then a whole page, then the tail");
        assert_eq!(prds[0].1, 96, "only up to the end of the first page");
        assert_eq!(prds[1].1, 4096);
        assert_eq!(prds[2].1, 4296 - 96 - 4096);
    }

    #[test]
    fn a_buffer_needing_more_entries_than_the_table_holds_is_refused() {
        // Refusing is how the caller knows to fall back to the bounce
        // buffer. Writing past the end of a fixed-size table would be the
        // alternative.
        let mut prds = empty_prds();
        assert_eq!(
            build_prds_with(0x10_0000, PRDT_MAX * 4096, &mut prds, scattered),
            Some(PRDT_MAX)
        );
        assert_eq!(
            build_prds_with(0x10_0000, (PRDT_MAX + 1) * 4096, &mut prds, scattered),
            None
        );
    }

    #[test]
    fn a_page_with_no_translation_aborts_the_whole_list() {
        // Half a scatter list is worse than none: the command would transfer
        // the pages that did translate and leave the rest of the buffer
        // untouched, with no error.
        let mut prds = empty_prds();
        let hole = |va: usize| if va >= 0x10_2000 { 0 } else { scattered(va) };
        assert_eq!(build_prds_with(0x10_0000, 4 * 4096, &mut prds, hole), None);
    }

    #[test]
    fn the_pieces_always_add_up_to_the_whole_buffer() {
        // Whatever the geometry, a descriptor list that covers fewer bytes
        // than the caller asked for is a short read nobody reports.
        for &start in &[0usize, 1, 7, 512, 4095, 4096, 4097, 8191] {
            for &len in &[2usize, 512, 4096, 4608, 3 * 4096, 5 * 4096 + 8] {
                let mut prds = empty_prds();
                let base = 0x10_0000 + start;
                let n = build_prds_with(base, len, &mut prds, scattered)
                    .unwrap_or_else(|| panic!("start {} len {} was refused", start, len));
                let total: usize = prds[..n].iter().map(|p| p.1).sum();
                assert_eq!(total, len, "start {} len {}", start, len);
                for (i, p) in prds[..n].iter().enumerate() {
                    assert_ne!(p.1, 0, "empty descriptor {} at start {}", i, start);
                }
            }
        }
    }

    #[test]
    fn an_empty_request_produces_no_descriptors() {
        let mut prds = empty_prds();
        assert_eq!(build_prds_with(0x10_0000, 0, &mut prds, scattered), Some(0));
    }

    // --- what IDENTIFY says about the sector size ---

    /// Word 106 with the validity bits set and bit 12 saying "longer than
    /// 256 words".
    const W106_LONG_SECTOR: u16 = (1 << 14) | (1 << 12);

    #[test]
    fn a_plain_512_byte_disk_does_not_state_a_sector_size() {
        assert_eq!(identify_sector_bytes(1 << 14, 0, 0), None);
        assert_eq!(identify_sector_bytes(0, 2048, 0), None);
    }

    #[test]
    fn a_4kn_disk_is_believed() {
        // 2048 words is 4096 bytes. This is the whole point of the word.
        assert_eq!(
            identify_sector_bytes(W106_LONG_SECTOR, 2048, 0),
            Some(Ok(4096))
        );
        assert_eq!(
            identify_sector_bytes(W106_LONG_SECTOR, 512, 0),
            Some(Ok(1024))
        );
    }

    #[test]
    fn a_word_106_that_is_not_marked_valid_is_ignored() {
        // Bit 14 set and bit 15 clear is what marks the word as meaningful.
        // An unimplemented word reads as all-ones or all-zeroes, and taking
        // either at face value mis-addresses every transfer on the disk.
        assert_eq!(identify_sector_bytes(0xFFFF, 2048, 0), None);
        assert_eq!(identify_sector_bytes(0x0000, 2048, 0), None);
        assert_eq!(
            identify_sector_bytes(W106_LONG_SECTOR | (1 << 15), 2048, 0),
            None
        );
        // And bit 14 CLEAR on its own, with everything else saying there is a
        // long sector. All-zeroes and all-ones are each caught twice over, so
        // on their own they do not say that bit 14 is looked at at all -- and
        // this is the shape a drive that merely does not fill the word in
        // comes back with.
        assert_eq!(
            identify_sector_bytes(W106_LONG_SECTOR & !(1 << 14), 2048, 0),
            None
        );
    }

    #[test]
    fn a_sector_size_that_is_not_believable_is_reported_and_dropped() {
        // Out of range either way, and not a power of two. Each of these
        // falls back to 512 with a line in the log rather than being used.
        assert_eq!(
            identify_sector_bytes(W106_LONG_SECTOR, 128, 0),
            Some(Err(128))
        );
        assert_eq!(
            identify_sector_bytes(W106_LONG_SECTOR, 4096, 0),
            Some(Err(4096)),
            "8192 bytes is past what we support"
        );
        assert_eq!(
            identify_sector_bytes(W106_LONG_SECTOR, 1500, 0),
            Some(Err(1500)),
            "3000 bytes is not a power of two"
        );
        assert_eq!(identify_sector_bytes(W106_LONG_SECTOR, 0, 0), Some(Err(0)));
        assert_eq!(
            identify_sector_bytes(W106_LONG_SECTOR, 0xFFFF, 0xFFFF),
            Some(Err(0xFFFF_FFFF))
        );
    }

    // --- the chunking the transfer loops depend on ---

    #[test]
    fn a_chunk_is_always_a_whole_number_of_device_sectors() {
        // The caps it is built from (the bounce buffer, the LBA28 sector
        // count) are not multiples of a 4Kn sector by construction.
        for &sector in &[512usize, 1024, 2048, 4096] {
            for &path_max in &[4096usize, 32 * 4096, 56 * 4096, 100_000] {
                for &lba48 in &[true, false] {
                    let c = max_chunk(lba48, path_max, sector);
                    assert_eq!(c % sector, 0, "sector {} path_max {}", sector, path_max);
                    assert!(c <= path_max);
                }
            }
        }
    }

    #[test]
    fn a_chunk_is_never_zero_or_the_transfer_loop_would_spin_for_ever() {
        // read_block and write_block advance by exactly this much; a zero
        // chunk hangs the kernel on the first read of the root filesystem.
        for &sector in &[512usize, 1024, 2048, 4096] {
            for &lba48 in &[true, false] {
                assert_ne!(max_chunk(lba48, 32 * 4096, sector), 0);
                assert_ne!(max_chunk(lba48, sector, sector), 0);
            }
        }
    }

    #[test]
    fn the_28_bit_cap_is_a_sector_count_so_a_4kn_disk_moves_more_bytes() {
        // 255 sectors is 127 KiB on a 512-byte disk and 1020 KiB on a 4Kn
        // one. Capping by bytes instead would throttle the 4Kn disk to an
        // eighth of what it can do per command.
        let huge = 8 * 1024 * 1024;
        assert_eq!(max_chunk(false, huge, 512), 255 * 512);
        assert_eq!(max_chunk(false, huge, 4096), 255 * 4096);
        // In 48-bit mode only the path's own limit applies.
        assert_eq!(max_chunk(true, huge, 512), huge);
    }

    #[test]
    fn whole_sectors_rounds_down_and_never_up() {
        assert_eq!(whole_sectors(4096 + 512, 4096), 4096);
        assert_eq!(whole_sectors(4096, 4096), 4096);
        assert_eq!(whole_sectors(512, 4096), 0);
        assert_eq!(whole_sectors(1536, 512), 1536);
    }

    // --- the request the filesystem hands us ---

    #[test]
    fn a_request_past_the_end_of_the_disk_is_refused() {
        // 1000 blocks of 512 bytes.
        assert_eq!(check_request(0, 512, 1000).unwrap(), 1);
        assert_eq!(check_request(999, 512, 1000).unwrap(), 1);
        assert!(check_request(1000, 512, 1000).is_err());
        assert!(check_request(999, 1024, 1000).is_err());
    }

    #[test]
    fn a_request_whose_length_is_not_a_whole_block_is_refused() {
        assert!(check_request(0, 0, 1000).is_err());
        assert!(check_request(0, 511, 1000).is_err());
        assert!(check_request(0, 513, 1000).is_err());
    }

    #[test]
    fn a_request_that_would_wrap_round_is_refused_rather_than_accepted() {
        // `block_id + len/512` overflowing would come out small and pass a
        // naive bounds check, and the transfer would then be aimed at the
        // start of the disk.
        assert!(check_request(usize::MAX, 512, u64::MAX).is_err());
        assert!(check_request(usize::MAX - 1, 4096, u64::MAX).is_err());
    }
}

#[cfg(test)]
mod dma_tests {
    //! The memory the HBA is pointed at.
    //!
    //! Three blocks are taken here -- the port's command structures, the
    //! IDENTIFY buffer and the bounce buffer every transfer goes through -- and
    //! the controller is programmed with the physical address of each. Two
    //! questions decide whether that address is usable, and until now only one
    //! of the three sites asked both.

    use super::*;
    use crate::utils::host_hooks as shim;
    use core::sync::atomic::Ordering;

    /// One turnstile for every module in the crate, next to the counters it
    /// guards: see `host_hooks::alone_with_the_allocator`. A copy per module --
    /// which is what this was -- is three different locks over one set of
    /// process-wide counters, so none of them guards anything.
    use shim::alone_with_the_allocator;

    // ── what a 32-bit HBA can reach ─────────────────────────────────────────

    #[test]
    fn a_block_that_ends_exactly_at_four_gib_is_reachable() {
        // Its last byte is at `DMA_4G - 1`. Refusing this one would throw away
        // a perfectly good block on the boundary.
        let last_page = (DMA_4G - 4096) as usize;
        assert!(hba_reachable(last_page, 1, false));
        assert!(!hba_reachable(last_page, 2, false), "one page too far");
        assert!(!hba_reachable(DMA_4G as usize, 1, false));
    }

    #[test]
    fn a_sixty_four_bit_hba_reaches_anything() {
        assert!(hba_reachable(DMA_4G as usize, BOUNCE_PAGES, true));
        assert!(hba_reachable(usize::MAX - 4096, 1, true));
    }

    #[test]
    fn an_address_that_would_overflow_is_refused_rather_than_wrapping() {
        // Wrapping would make a block near the top of memory look like one at
        // the bottom, which is the one answer that must never come out of here.
        assert!(!hba_reachable(usize::MAX, BOUNCE_PAGES, false));
    }

    #[test]
    fn the_four_gib_test_cannot_tell_that_an_address_is_the_failure_value() {
        // This is what the bug was. The port's structures had the 4 GiB test
        // and not the zero test, and for the address the allocator returns when
        // it has nothing, the 4 GiB test says yes: nine pages from zero are
        // nowhere near 4 GiB. One guard cannot stand in for the other.
        assert!(hba_reachable(0, DMA_PAGES, false));
        assert!(hba_reachable(0, BOUNCE_PAGES, false));
    }

    // ── taking a block ──────────────────────────────────────────────────────

    #[test]
    fn a_block_comes_back_page_aligned_with_both_of_its_addresses() {
        alone_with_the_allocator(|| {
            let (va, pa) = hba_dma(DMA_PAGES, true, "test").expect("memory is available");
            assert_ne!(pa, 0);
            assert_eq!(pa & 0xfff, 0, "the command list relies on this");
            assert_eq!(va, phys_to_virt(pa));
            assert_eq!(shim::ALLOC_PAGES.load(Ordering::SeqCst), DMA_PAGES);
        });
    }

    #[test]
    fn an_allocator_with_nothing_left_yields_no_block_at_all() {
        alone_with_the_allocator(|| {
            // The physical address 0 is how the kernel says "no contiguous run
            // of pages". `phys_to_virt(0)` used to make a pointer out of it,
            // and the controller was then told to DMA there.
            shim::FAIL_ALLOC.store(true, Ordering::SeqCst);
            assert!(hba_dma(DMA_PAGES, true, "test").is_none());
            assert_eq!(
                shim::DEALLOC_CALLS.load(Ordering::SeqCst),
                0,
                "nothing was taken"
            );
        });
    }

    #[test]
    fn a_misaligned_block_is_refused_and_given_back() {
        alone_with_the_allocator(|| {
            // `CommandHeader` says it depends on the 1 KiB alignment a page
            // provides. That was an assumption, not a check.
            shim::MISALIGN_ALLOC.store(true, Ordering::SeqCst);
            assert!(hba_dma(DMA_PAGES, true, "test").is_none());
            assert_eq!(
                shim::DEALLOC_CALLS.load(Ordering::SeqCst),
                1,
                "refusing it is not the same as leaking it"
            );
            assert_eq!(shim::DEALLOC_PAGES.load(Ordering::SeqCst), DMA_PAGES);
        });
    }

    #[test]
    fn a_block_a_32_bit_hba_cannot_reach_is_refused_and_given_back() {
        alone_with_the_allocator(|| {
            // Where the host allocator lands is not ours to choose, so ask it
            // once and then assert the RELATIONSHIP: whether a 32-bit-only HBA
            // may have a block is exactly `hba_reachable`'s answer about it,
            // and a refusal hands the block back rather than dropping it.
            let (_, probe) = hba_dma(1, true, "probe").expect("memory is available");
            let reachable = hba_reachable(probe, 1, false);
            shim::reset();
            match hba_dma(1, false, "test") {
                Some((_, pa)) => assert!(
                    reachable && hba_reachable(pa, 1, false),
                    "accepted a block a 32-bit HBA cannot address"
                ),
                None => {
                    assert!(!reachable, "refused a block that was reachable");
                    assert_eq!(
                        shim::DEALLOC_CALLS.load(Ordering::SeqCst),
                        1,
                        "refused, not leaked"
                    );
                }
            }
        });
    }

    #[test]
    fn every_block_this_driver_takes_asks_for_the_size_it_uses() {
        alone_with_the_allocator(|| {
            // 9 pages for the command list plus FIS plus command table, 32 for
            // the bounce buffer, 1 for IDENTIFY. A block short of what the
            // driver then indexes is a DMA past the end of the allocation.
            for pages in [1, DMA_PAGES, BOUNCE_PAGES] {
                shim::reset();
                hba_dma(pages, true, "test").expect("memory is available");
                assert_eq!(shim::ALLOC_PAGES.load(Ordering::SeqCst), pages);
            }
        });
    }
}
#[cfg(test)]
mod header_layout_tests {
    //! The two structures the controller reads out of memory by itself.
    //!
    //! A Command Header and its PRD entries are not messages this driver
    //! sends anywhere; they are memory the HBA fetches by DMA at offsets the
    //! spec fixes. Nothing in this kernel can disagree with itself about
    //! them, because every read and write goes through the field name, so
    //! swapping two same-typed neighbours compiles clean and leaves the
    //! controller reading a byte count where a physical address belongs.
    //! Measured over the whole `zcore-drivers` suite, all six swaps the two
    //! allow survived its 1515 tests.
    //!
    //! Both sizes are load-bearing arithmetic a few lines above: the command
    //! list strides 32 bytes per slot, and `PRDT_MAX` is 56 because 56 times
    //! 16 fills the command table to its 1 KiB stride exactly.
    //!
    //! Against the AHCI 1.3.1 spec, 4.2.2 for the header and 4.2.3 for the
    //! PRDT.

    use super::*;
    use core::mem::{align_of, offset_of, size_of};

    #[test]
    fn the_command_header_is_the_thirty_two_bytes_of_section_4_2_2() {
        assert_eq!(size_of::<CommandHeader>(), 32);
        assert_eq!(align_of::<CommandHeader>(), 4);
        // DW0: the FIS length in the low byte, the port-multiplier and flag
        // byte next, then the PRDT length as a half-word.
        assert_eq!(offset_of!(CommandHeader, cfl), 0);
        assert_eq!(offset_of!(CommandHeader, pm), 1);
        assert_eq!(offset_of!(CommandHeader, prdtl), 2);
        // DW1 is the byte count the controller writes back.
        assert_eq!(offset_of!(CommandHeader, prdbc), 4);
        // DW2 and DW3 are the command table's address, low half first.
        assert_eq!(offset_of!(CommandHeader, ctba), 8);
        assert_eq!(offset_of!(CommandHeader, ctbau), 12);
        // DW4 to DW7 are reserved, and they are what fills the header out to
        // the 32-byte stride the command list is indexed with.
        assert_eq!(offset_of!(CommandHeader, reserved), 16);
        assert_eq!(offset_of!(CommandHeader, reserved) + 4 * 4, 32);
    }

    #[test]
    fn the_prd_entry_is_the_sixteen_bytes_of_section_4_2_3() {
        assert_eq!(size_of::<PrdEntry>(), 16);
        assert_eq!(align_of::<PrdEntry>(), 4);
        // The data base address, low half first, exactly as for the command
        // table above.
        assert_eq!(offset_of!(PrdEntry, dba), 0);
        assert_eq!(offset_of!(PrdEntry, dbau), 4);
        assert_eq!(offset_of!(PrdEntry, _rsvd), 8);
        // And the byte count with the interrupt-on-completion bit, which is
        // the one word the controller reads to know how far to go.
        assert_eq!(offset_of!(PrdEntry, dbc_ioc), 12);
        assert_eq!(offset_of!(PrdEntry, dbc_ioc) + 4, 16);
    }

    /// And the arithmetic the two sizes hold up, which is what would break
    /// silently if either grew: a port's command list is 32 slots of header,
    /// and its command table ends on a 1 KiB boundary with the PRDT filling
    /// the rest.
    #[test]
    fn the_table_strides_are_the_two_sizes_times_their_counts() {
        assert_eq!(size_of::<CommandHeader>() * 32, 1024);
        assert_eq!(0x80 + PRDT_MAX * size_of::<PrdEntry>(), 1024);
    }
}

#[cfg(test)]
mod inflight_tests {
    use super::inflight::{self, Kind};

    /// One test, not four: the record is a global, so two of them running at
    /// once would read each other's command and the failure would land on
    /// whichever got there second.
    #[test]
    fn the_record_of_the_command_in_flight() {
        // The record and the ring are globals, and the engine tests next door
        // run commands through `exec_cmd`, which writes to both. Without the
        // crate's test lock the counter deltas and the ring slots this test
        // asserts on came back with another module's commands mixed in, and
        // which run it happened on depended on the thread interleaving.
        let _lock = crate::test_globals::LOCK.lock();
        // Everything is packed into one word, so the three fields have to come
        // back out as they went in -- a port read off a wedged machine's
        // screen is only useful if it is the right port.
        inflight::begin(3, Kind::Write, 1_234_567);
        assert_eq!(inflight::current(), Some((3, Kind::Write, 1_234_567)));
        inflight::begin(31, Kind::Flush, 0);
        assert_eq!(inflight::current(), Some((31, Kind::Flush, 0)));

        // Zero means "nothing in flight", so the first command of the first
        // port in the first microsecond of the boot must not read as nothing.
        inflight::begin(0, Kind::Read, 0);
        assert_eq!(inflight::current(), Some((0, Kind::Read, 0)));
        inflight::end(1, false);
        assert_eq!(inflight::current(), None);

        // The counters separate a disk that is slow from one that is failing,
        // so only a command that burned its whole timeout counts as a timeout.
        let (t0, r0) = inflight::counters();
        inflight::begin(0, Kind::Read, 10);
        inflight::end(20, false);
        assert_eq!(inflight::counters(), (t0, r0));
        inflight::begin(0, Kind::Read, 20);
        inflight::end(30, true);
        inflight::note_retry();
        assert_eq!(inflight::counters(), (t0 + 1, r0 + 1));

        // The ring. Seconds far from everything the assertions above touched,
        // so one lap of the ring cannot carry another test's microseconds in.
        let s = 1_000 * inflight::RING_SECS; // a whole number of laps
        let us = |sec: u64, off: u64| sec * 1_000_000 + off;

        // Two commands inside one second add up, and the second they belong
        // to is the one the reader asks for.
        inflight::add_span(us(s, 10), us(s, 1_010));
        inflight::add_span(us(s, 2_000), us(s, 5_000));
        assert_eq!(inflight::busy_over_last(1, us(s, 999_999)), (4_000, 2));

        // A command that straddles a second is split, not charged whole to
        // the second it ended in: a ten-second command must never make one
        // second of the ring claim ten seconds of work.
        inflight::add_span(us(s + 1, 900_000), us(s + 3, 400_000));
        assert_eq!(
            inflight::busy_over_last(1, us(s + 1, 999_999)),
            (100_000, 0)
        );
        assert_eq!(
            inflight::busy_over_last(1, us(s + 2, 999_999)),
            (1_000_000, 0)
        );
        assert_eq!(
            inflight::busy_over_last(1, us(s + 3, 500_000)),
            (400_000, 1)
        );
        // And summed over the window the banner uses, it is back to its real
        // length, plus the 4 ms of the second before it.
        assert_eq!(
            inflight::busy_over_last(8, us(s + 3, 500_000)),
            (1_504_000, 3)
        );

        // A slot from an older lap is stale, not a huge number: one full lap
        // later the same slots must read as empty.
        assert_eq!(
            inflight::busy_over_last(8, us(s + 3 + inflight::RING_SECS, 500_000)),
            (0, 0)
        );
    }
}
