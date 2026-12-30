//! A guest's local APIC, as KVM keeps it in the kernel (`kernel-irqchip=
//! split`: the local APICs here, the PIC and the IOAPIC in user space).
//!
//! Pure state and rules, no locks and no clock: the caller passes the time
//! (nanoseconds of the host's monotonic clock) and acts on what a write
//! asks for ([`Effect`]). The register page is kept as the hardware lays it
//! out, which is also `struct kvm_lapic_state` (the first KiB), so
//! `KVM_GET_LAPIC` / `KVM_SET_LAPIC` copy it.
//!
//! The timer counts at 1 GHz before the divider, as KVM's
//! (`APIC_BUS_CYCLE_NS` = 1). xAPIC only: x2APIC and the TSC-deadline mode
//! are not offered in CPUID.

/// Register offsets (bytes).
pub mod reg {
    pub const ID: usize = 0x20;
    pub const VERSION: usize = 0x30;
    pub const TPR: usize = 0x80;
    pub const APR: usize = 0x90;
    pub const PPR: usize = 0xa0;
    pub const EOI: usize = 0xb0;
    pub const RRD: usize = 0xc0;
    pub const LDR: usize = 0xd0;
    pub const DFR: usize = 0xe0;
    pub const SVR: usize = 0xf0;
    pub const ISR: usize = 0x100;
    pub const TMR: usize = 0x180;
    pub const IRR: usize = 0x200;
    pub const ESR: usize = 0x280;
    pub const LVT_CMCI: usize = 0x2f0;
    pub const ICR: usize = 0x300;
    pub const ICR2: usize = 0x310;
    pub const LVT_TIMER: usize = 0x320;
    pub const LVT_THERMAL: usize = 0x330;
    pub const LVT_PERF: usize = 0x340;
    pub const LVT_LINT0: usize = 0x350;
    pub const LVT_LINT1: usize = 0x360;
    pub const LVT_ERROR: usize = 0x370;
    pub const TMICT: usize = 0x380;
    pub const TMCCT: usize = 0x390;
    pub const TDCR: usize = 0x3e0;
}

/// The bytes of `struct kvm_lapic_state`.
pub const STATE_SIZE: usize = 1024;

/// `IA32_APIC_BASE` bits.
pub const BASE_BSP: u64 = 1 << 8;
pub const BASE_X2APIC: u64 = 1 << 10;
pub const BASE_ENABLE: u64 = 1 << 11;
/// The default base address.
pub const DEFAULT_BASE: u64 = 0xfee0_0000;

const LVT_MASKED: u32 = 1 << 16;
const SVR_ENABLED: u32 = 1 << 8;
/// Version 0x14 (integrated), 6 LVT entries (max LVT index 5), as KVM.
const VERSION: u32 = 0x14 | (5 << 16);

/// Delivery modes (ICR, MSI data and LVT bits 8-10).
pub mod mode {
    pub const FIXED: u8 = 0;
    pub const LOWEST: u8 = 1;
    pub const SMI: u8 = 2;
    pub const NMI: u8 = 4;
    pub const INIT: u8 = 5;
    pub const SIPI: u8 = 6;
    pub const EXTINT: u8 = 7;
}

/// `kvm_mp_state` values.
pub mod mp {
    pub const RUNNABLE: u32 = 0;
    pub const UNINITIALIZED: u32 = 1;
    pub const INIT_RECEIVED: u32 = 2;
    pub const HALTED: u32 = 3;
    pub const SIPI_RECEIVED: u32 = 4;
}

/// An interrupt message on the way to one or more local APICs: an IPI from
/// an ICR write, or an MSI (from a device, or the IOAPIC in user space).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Message {
    pub vector: u8,
    pub mode: u8,
    /// Logical (not physical) destination.
    pub logical: bool,
    /// Level-triggered (sets the TMR bit, and its EOI goes to the IOAPIC).
    pub level: bool,
    /// ICR bits 18-19: 0 the destination field, 1 self, 2 all, 3 all but
    /// self.
    pub shorthand: u8,
    pub dest: u32,
    /// INIT level de-assert (ICR level bit clear with trigger level): an
    /// old synchronisation message that does nothing now.
    pub deassert: bool,
}

impl Message {
    /// An MSI: address and data as the device wrote them.
    pub fn msi(address: u64, data: u32) -> Self {
        Message {
            vector: data as u8,
            mode: ((data >> 8) & 7) as u8,
            logical: address & (1 << 2) != 0,
            level: data & (1 << 15) != 0,
            shorthand: 0,
            dest: ((address >> 12) & 0xff) as u32,
            deassert: false,
        }
    }
}

/// What a register write asks the caller to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effect {
    None,
    /// An EOI ended `vector` (`level`: its TMR bit was set).
    Eoi {
        vector: u8,
        level: bool,
    },
    /// Send this IPI.
    Ipi(Message),
    /// The timer was programmed: re-arm it ([`Lapic::timer_deadline`]).
    Timer,
}

/// The shortest period a periodic APIC timer gets (KVM's default
/// `min_timer_period_us`, 200 us).
const MIN_PERIODIC_NS: u64 = 200_000;

/// One local APIC.
#[derive(Clone)]
pub struct Lapic {
    regs: [u32; STATE_SIZE / 4],
    /// `IA32_APIC_BASE`.
    pub base: u64,
    /// The timer: when it started counting and how long one round lasts
    /// (ns); `None` when stopped.
    timer: Option<(u64, u64)>,
    /// Bumped whenever the timer is re-programmed, so a host timer set for
    /// an older programming can tell it is stale.
    pub timer_gen: u64,
    pub mp_state: u32,
    pub sipi_vector: u8,
    /// NMIs to inject: at most two wait, as in KVM (`process_nmi`): one
    /// to go in and one latched behind it; more are lost.
    pub nmi: u8,
    /// An INIT to act on (reset the vCPU to wait for a SIPI).
    pub init: bool,
    /// A SIPI (to `sipi_vector`) to act on once the vCPU is waiting for
    /// one: it may arrive before the vCPU has acted on the INIT before it.
    pub sipi: bool,
    /// The vCPU's own ID: what the APIC ID goes back to when the APIC is
    /// enabled again, or enters x2APIC mode (as KVM does).
    vcpu_id: u32,
    /// Vectors taken without going in service (Hyper-V SynIC auto-EOI
    /// SINTs): the guest writes no EOI for them.
    pub auto_eoi: [u64; 4],
}

fn r(off: usize) -> usize {
    off / 4
}

impl Lapic {
    /// The state at power-on of the vCPU with APIC id `id` (0: the BSP).
    pub fn new(id: u32) -> Self {
        let mut l = Lapic {
            regs: [0; STATE_SIZE / 4],
            base: DEFAULT_BASE | BASE_ENABLE | if id == 0 { BASE_BSP } else { 0 },
            timer: None,
            timer_gen: 0,
            mp_state: if id == 0 {
                mp::RUNNABLE
            } else {
                mp::UNINITIALIZED
            },
            sipi_vector: 0,
            vcpu_id: id,
            nmi: 0,
            init: false,
            sipi: false,
            auto_eoi: [0; 4],
        };
        l.reset(id);
        l
    }

    /// The register reset (INIT or power-on); `IA32_APIC_BASE` stays.
    pub fn reset(&mut self, id: u32) {
        self.regs = [0; STATE_SIZE / 4];
        self.regs[r(reg::ID)] = id << 24;
        if self.x2apic_mode() {
            self.set_x2apic_id(id);
        }
        self.regs[r(reg::VERSION)] = VERSION;
        self.regs[r(reg::DFR)] = 0xffff_ffff;
        self.regs[r(reg::SVR)] = 0xff;
        for off in [
            reg::LVT_TIMER,
            reg::LVT_THERMAL,
            reg::LVT_PERF,
            reg::LVT_LINT0,
            reg::LVT_LINT1,
            reg::LVT_ERROR,
        ] {
            self.regs[r(off)] = LVT_MASKED;
        }
        // KVM's LINT0_REENABLED quirk: the BSP takes the PIC's interrupts
        // through LINT0 (ExtINT) from reset, as a BIOS would set it.
        if self.base & BASE_BSP != 0 {
            self.regs[r(reg::LVT_LINT0)] = (mode::EXTINT as u32) << 8;
        }
        self.timer = None;
        self.timer_gen += 1;
    }

    pub fn id(&self) -> u32 {
        if self.x2apic_mode() {
            return self.regs[r(reg::ID)];
        }
        self.regs[r(reg::ID)] >> 24
    }

    /// Enabled in `IA32_APIC_BASE` (the "hardware" enable).
    pub fn hw_enabled(&self) -> bool {
        self.base & BASE_ENABLE != 0
    }

    /// Enabled in the SVR too (the "software" enable).
    pub fn sw_enabled(&self) -> bool {
        self.regs[r(reg::SVR)] & SVR_ENABLED != 0
    }

    /// Where the register page is in guest-physical memory.
    pub fn mmio_base(&self) -> u64 {
        self.base & 0xf_ffff_f000
    }

    fn bit(&self, base: usize, v: u8) -> bool {
        self.regs[r(base) + (v as usize / 32) * 4] & (1 << (v % 32)) != 0
    }

    fn set_bit(&mut self, base: usize, v: u8, on: bool) {
        let w = &mut self.regs[r(base) + (v as usize / 32) * 4];
        if on {
            *w |= 1 << (v % 32);
        } else {
            *w &= !(1 << (v % 32));
        }
    }

    /// The highest vector set in a 256-bit register (IRR, ISR, TMR).
    fn highest(&self, base: usize) -> Option<u8> {
        (0..8).rev().find_map(|i| {
            let w = self.regs[r(base) + i * 4];
            (w != 0).then(|| (i * 32 + 31 - w.leading_zeros() as usize) as u8)
        })
    }

    fn update_ppr(&mut self) {
        let tpr = self.regs[r(reg::TPR)] & 0xff;
        let isrv = self.highest(reg::ISR).map_or(0, |v| v as u32);
        let ppr = if (tpr & 0xf0) >= (isrv & 0xf0) {
            tpr
        } else {
            isrv & 0xf0
        };
        self.regs[r(reg::PPR)] = ppr;
    }

    /// Accept a fixed interrupt: `false` when this APIC is disabled (it is
    /// dropped, as the hardware drops it). Vectors 0-15 are illegal and
    /// only set the error status.
    pub fn set_irq(&mut self, vector: u8, level: bool) -> bool {
        if !self.hw_enabled() {
            return false;
        }
        if vector < 16 {
            self.regs[r(reg::ESR)] |= 1 << 6; // received illegal vector
            return false;
        }
        self.set_bit(reg::IRR, vector, true);
        self.set_bit(reg::TMR, vector, level);
        true
    }

    /// The vector to inject next, if one may interrupt what is in service
    /// now (its priority class above the PPR's).
    pub fn deliverable(&self) -> Option<u8> {
        if !self.hw_enabled() {
            return None;
        }
        let v = self.highest(reg::IRR)?;
        ((v as u32 & 0xf0) > (self.regs[r(reg::PPR)] & 0xf0)).then_some(v)
    }

    /// The guest is taking `vector`: from requested to in service.
    pub fn ack(&mut self, vector: u8) {
        self.set_bit(reg::IRR, vector, false);
        if self.auto_eoi[vector as usize / 64] & (1 << (vector % 64)) == 0 {
            self.set_bit(reg::ISR, vector, true);
        }
        self.update_ppr();
    }

    /// Whether the PIC's interrupt (ExtINT through LINT0) gets in, as
    /// KVM's `kvm_apic_accept_pic_intr`.
    pub fn accepts_pic(&self) -> bool {
        let lint0 = self.regs[r(reg::LVT_LINT0)];
        !self.hw_enabled() || (lint0 & LVT_MASKED == 0 && ((lint0 >> 8) & 7) as u8 == mode::EXTINT)
    }

    /// Whether a message for `dest` reaches this APIC (the destination
    /// field only; the shorthand is the sender's business).
    pub fn matches(&self, dest: u32, logical: bool) -> bool {
        if !self.hw_enabled() {
            return false;
        }
        if self.x2apic_mode() {
            // 32-bit destinations; an xAPIC-format broadcast (0xff, from
            // the IOAPIC or an MSI) still reaches everyone (`kvm_apic_mda`).
            if dest == 0xffff_ffff || dest == 0xff {
                return true;
            }
            if !logical {
                return dest == self.id();
            }
            let ldr = self.regs[r(reg::LDR)];
            return (dest >> 16) == (ldr >> 16) && (dest & ldr & 0xffff) != 0;
        }
        if !logical {
            return dest == 0xff || dest == self.id();
        }
        let ldr = self.regs[r(reg::LDR)] >> 24;
        if dest == 0xff {
            return true;
        }
        match self.regs[r(reg::DFR)] >> 28 {
            // Flat: one bit per APIC.
            0xf => ldr & dest != 0,
            // Cluster: high nibble is the cluster, low the APICs in it.
            0x0 => (ldr >> 4) == (dest >> 4) && (ldr & dest & 0xf) != 0,
            _ => false,
        }
    }

    /// x2APIC mode: enabled with EXTD (`IA32_APIC_BASE` bit 10).
    pub fn x2apic_mode(&self) -> bool {
        self.hw_enabled() && self.base & BASE_X2APIC != 0
    }

    /// The ID and LDR an APIC has in x2APIC mode, both fixed by its id
    /// (`kvm_apic_set_x2apic_id`): cluster `id / 16`, bit `id % 16`.
    fn set_x2apic_id(&mut self, id: u32) {
        self.regs[r(reg::ID)] = id;
        self.regs[r(reg::LDR)] = ((id >> 4) << 16) | (1 << (id & 0xf));
    }

    /// `IA32_APIC_BASE` changed to `base` (already checked): entering
    /// x2APIC mode moves the ID to its 32-bit form and fixes the LDR.
    /// A performance counter overflowed (the virtual PMU's PMI): deliver
    /// LVTPC as fixed or NMI, unless masked. On delivery the mask bit is
    /// set, as Intel's hardware does (KVM's `kvm_apic_local_deliver`): the
    /// guest's handler unmasks it. `true`: something to inject.
    pub fn perf_irq(&mut self) -> bool {
        let lvt = self.regs[r(reg::LVT_PERF)];
        if !self.hw_enabled() || lvt & (1 << 16) != 0 {
            return false;
        }
        let raised = match ((lvt >> 8) & 7) as u8 {
            mode::FIXED => self.set_irq(lvt as u8, false),
            mode::NMI => {
                self.queue_nmi();
                true
            }
            _ => false,
        };
        self.regs[r(reg::LVT_PERF)] |= 1 << 16;
        raised
    }

    /// Another NMI arrived.
    pub fn queue_nmi(&mut self) {
        self.nmi = (self.nmi + 1).min(2);
    }

    /// The register page reads as all ones and drops writes: the APIC is
    /// disabled or in x2APIC mode (KVM's LAPIC_MMIO_HOLE quirk).
    pub fn mmio_hole(&self) -> bool {
        !self.hw_enabled() || self.x2apic_mode()
    }

    pub fn set_base(&mut self, base: u64) {
        let was_x2 = self.x2apic_mode();
        let was_on = self.hw_enabled();
        self.base = base;
        if self.x2apic_mode() && !was_x2 {
            self.set_x2apic_id(self.vcpu_id);
        } else if self.hw_enabled() && (!was_on || was_x2) {
            // Enabled again (or back from x2APIC through disabled): the
            // xAPIC ID is the vCPU's again (`kvm_lapic_set_base`).
            self.regs[r(reg::ID)] = self.vcpu_id << 24;
            if was_x2 {
                self.regs[r(reg::LDR)] = 0;
            }
        }
    }

    /// RDMSR of x2APIC register `msr`: `None` is a #GP (not in x2APIC
    /// mode, or a register x2APIC does not have or that is write-only).
    pub fn x2apic_read(&self, msr: u32, now: u64) -> Option<u64> {
        if !self.x2apic_mode() {
            return None;
        }
        let off = ((msr - 0x800) as usize) << 4;
        let readable = matches!(
            off,
            reg::ID
                | reg::VERSION
                | reg::TPR
                | reg::PPR
                | reg::LDR
                | reg::SVR
                | reg::ESR
                | reg::ICR
                | reg::LVT_TIMER..=reg::TMCCT | reg::TDCR
        ) || (reg::ISR..reg::ESR).contains(&off);
        if !readable {
            return None;
        }
        if off == reg::ICR {
            return Some(self.regs[r(reg::ICR)] as u64 | (self.regs[r(reg::ICR2)] as u64) << 32);
        }
        Some(self.read(off, now) as u64)
    }

    /// WRMSR of x2APIC register `msr`: `None` is a #GP (not in x2APIC
    /// mode, read-only, reserved bits, or a nonzero EOI / ESR write).
    pub fn x2apic_write(&mut self, msr: u32, val: u64, now: u64) -> Option<Effect> {
        if !self.x2apic_mode() {
            return None;
        }
        let off = ((msr - 0x800) as usize) << 4;
        match off {
            reg::ICR => {
                self.regs[r(reg::ICR2)] = (val >> 32) as u32;
                match self.write(reg::ICR, val as u32, now) {
                    Effect::Ipi(mut m) => {
                        m.dest = (val >> 32) as u32;
                        Some(Effect::Ipi(m))
                    }
                    e => Some(e),
                }
            }
            // SELF IPI: a fixed interrupt to this APIC; bits 63:8 are
            // reserved (#GP).
            0x3f0 if val >> 8 != 0 => None,
            0x3f0 => Some(Effect::Ipi(Message {
                vector: val as u8,
                mode: mode::FIXED,
                logical: false,
                level: false,
                shorthand: 1,
                dest: 0,
                deassert: false,
            })),
            _ if val >> 32 != 0 => None,
            reg::EOI | reg::ESR if val != 0 => None,
            reg::TPR | reg::EOI | reg::SVR | reg::ESR | reg::LVT_TIMER..=reg::TMICT | reg::TDCR => {
                Some(self.write(off, val as u32, now))
            }
            _ => None,
        }
    }

    /// The timer's divider: TDCR bits 0, 1 and 3.
    fn divide(&self) -> u64 {
        let d = self.regs[r(reg::TDCR)];
        let v = (d & 3) | ((d & 8) >> 1);
        1 << ((v + 1) & 7)
    }

    fn timer_mode(&self) -> u32 {
        (self.regs[r(reg::LVT_TIMER)] >> 17) & 3
    }

    /// When the timer next fires (host ns), if it is counting.
    pub fn timer_deadline(&self, now: u64) -> Option<u64> {
        let (start, period) = self.timer?;
        if self.timer_mode() == 1 && now >= start {
            // Periodic: the end of the round in progress.
            let rounds = (now - start) / period + 1;
            Some(start + rounds * period)
        } else {
            Some(start + period)
        }
    }

    /// The host timer for generation `gen` ran at `now`: raise the timer
    /// interrupt if it is due. Returns whether an interrupt was raised.
    pub fn timer_fire(&mut self, gen: u64, now: u64) -> bool {
        if gen != self.timer_gen {
            return false;
        }
        let Some((start, period)) = self.timer else {
            return false;
        };
        if now < start + period {
            return false;
        }
        if self.timer_mode() == 1 {
            // Next round from the deadline, not from now, so the period does
            // not drift; rounds missed while the host was busy are dropped.
            // A one-shot count turned periodic gets the periodic floor.
            let rounds = (now - start) / period;
            let next = start + rounds * period;
            self.timer = Some((next, period.max(MIN_PERIODIC_NS)));
        } else {
            self.timer = None;
        }
        let lvt = self.regs[r(reg::LVT_TIMER)];
        if lvt & LVT_MASKED != 0 {
            return false;
        }
        self.set_irq(lvt as u8, false)
    }

    fn start_timer(&mut self, now: u64) {
        self.timer_gen += 1;
        let count = self.regs[r(reg::TMICT)] as u64;
        self.timer = if count == 0 || self.timer_mode() == 2 {
            None
        } else {
            // At least 1 us, and a periodic timer at least 200 us: KVM's
            // floors (`min_timer_period_us`) against a guest that programs
            // a period it cannot be given. Without the periodic one a
            // 1-us timer storms the vCPU, and a guest takes more than one
            // interrupt where it expects one (kvm-unit-tests svm
            // reg_corruption counts them up to exactly 10000).
            let ns = count * self.divide();
            let floor = if self.timer_mode() == 1 {
                MIN_PERIODIC_NS
            } else {
                1000
            };
            Some((now, ns.max(floor)))
        };
    }

    /// TMCCT: what is left of the round in progress, in timer ticks.
    fn current_count(&self, now: u64) -> u32 {
        let Some((start, period)) = self.timer else {
            return 0;
        };
        let elapsed = now.saturating_sub(start);
        let left = if self.timer_mode() == 1 {
            period - elapsed % period
        } else if elapsed >= period {
            return 0;
        } else {
            period - elapsed
        };
        (left / self.divide()).min(u32::MAX as u64) as u32
    }

    /// A guest read of the register at `off` (4-byte aligned, below 4 KiB).
    pub fn read(&self, off: usize, now: u64) -> u32 {
        if off >= STATE_SIZE {
            return 0;
        }
        match off & !0xf {
            reg::TMCCT => self.current_count(now),
            reg::EOI => 0,
            o => self.regs[r(o)],
        }
    }

    /// A guest write of `val` to the register at `off`.
    pub fn write(&mut self, off: usize, val: u32, now: u64) -> Effect {
        let off = off & !0xf;
        let lvt_mask = if self.sw_enabled() { 0 } else { LVT_MASKED };
        match off {
            reg::ID => self.regs[r(off)] = val & 0xff00_0000,
            reg::TPR => {
                self.regs[r(off)] = val & 0xff;
                self.update_ppr();
            }
            reg::EOI => {
                if let Some(v) = self.highest(reg::ISR) {
                    self.set_bit(reg::ISR, v, false);
                    let level = self.bit(reg::TMR, v);
                    self.update_ppr();
                    return Effect::Eoi { vector: v, level };
                }
            }
            reg::LDR => self.regs[r(off)] = val & 0xff00_0000,
            reg::DFR => self.regs[r(off)] = val | 0x0fff_ffff,
            reg::SVR => {
                self.regs[r(off)] = val & 0x13ff;
                if val & SVR_ENABLED == 0 {
                    // Software-disabled: every LVT entry masks.
                    for o in [
                        reg::LVT_TIMER,
                        reg::LVT_THERMAL,
                        reg::LVT_PERF,
                        reg::LVT_LINT0,
                        reg::LVT_LINT1,
                        reg::LVT_ERROR,
                    ] {
                        self.regs[r(o)] |= LVT_MASKED;
                    }
                }
            }
            reg::ESR => self.regs[r(off)] = 0,
            reg::ICR => {
                self.regs[r(off)] = val & !(1 << 12); // delivery status: idle
                let dest = self.regs[r(reg::ICR2)] >> 24;
                let mode = ((val >> 8) & 7) as u8;
                let level_trig = val & (1 << 15) != 0;
                return Effect::Ipi(Message {
                    vector: val as u8,
                    mode,
                    logical: val & (1 << 11) != 0,
                    level: false,
                    shorthand: ((val >> 18) & 3) as u8,
                    dest,
                    deassert: mode == mode::INIT && level_trig && val & (1 << 14) == 0,
                });
            }
            reg::ICR2 => self.regs[r(off)] = val & 0xff00_0000,
            reg::LVT_TIMER => {
                let was_deadline = self.timer_mode() == 2;
                self.regs[r(off)] = (val & 0x700ff) | lvt_mask;
                // Only a move into or out of TSC-deadline mode stops the
                // count (and zeroes TMICT), as `apic_update_lvtt`: between
                // one-shot and periodic it goes on, and a periodic timer
                // reloads from TMICT at the end of the round in progress
                // (kvm-unit-tests apic "TMCCT should be reset to the
                // initial-count").
                if (self.timer_mode() == 2) != was_deadline {
                    self.timer = None;
                    self.timer_gen += 1;
                    self.regs[r(reg::TMICT)] = 0;
                }
                return Effect::Timer;
            }
            reg::LVT_THERMAL | reg::LVT_PERF => self.regs[r(off)] = (val & 0x107ff) | lvt_mask,
            // No CMCI here (MCG_CAP.CMCI_P is never offered): the version
            // register counts 6 LVT entries, and KVM drops this one.
            reg::LVT_CMCI => {}
            reg::LVT_LINT0 | reg::LVT_LINT1 => self.regs[r(off)] = (val & 0x1a7ff) | lvt_mask,
            reg::LVT_ERROR => self.regs[r(off)] = (val & 0x100ff) | lvt_mask,
            reg::TMICT => {
                self.regs[r(off)] = val;
                self.start_timer(now);
                return Effect::Timer;
            }
            reg::TDCR => {
                self.regs[r(off)] = val & 0xb;
                return Effect::Timer;
            }
            // Read-only, or reserved.
            _ => {}
        }
        Effect::None
    }

    /// `KVM_GET_LAPIC`: the register page, TMCCT as of `now`.
    pub fn state(&self, now: u64) -> [u8; STATE_SIZE] {
        let mut out = [0u8; STATE_SIZE];
        for (i, w) in self.regs.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
        }
        out[reg::TMCCT..reg::TMCCT + 4].copy_from_slice(&self.current_count(now).to_le_bytes());
        // Without KVM_CAP_X2APIC_API the page keeps the xAPIC form of the
        // ID in x2APIC mode too (`kvm_apic_state_fixup`).
        if self.x2apic_mode() {
            out[reg::ID..reg::ID + 4].copy_from_slice(&(self.regs[r(reg::ID)] << 24).to_le_bytes());
        }
        out
    }

    /// `KVM_SET_LAPIC`: take the register page, restart the timer from
    /// TMICT (as KVM does).
    pub fn set_state(&mut self, s: &[u8; STATE_SIZE], now: u64) {
        for (i, w) in self.regs.iter_mut().enumerate() {
            *w = u32::from_le_bytes([s[i * 4], s[i * 4 + 1], s[i * 4 + 2], s[i * 4 + 3]]);
        }
        self.regs[r(reg::VERSION)] = VERSION;
        self.regs[r(reg::TMCCT)] = 0;
        if self.x2apic_mode() {
            let id = self.regs[r(reg::ID)] >> 24;
            self.set_x2apic_id(id);
        }
        self.update_ppr();
        self.start_timer(now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::convert::TryInto;

    fn enabled(id: u32) -> Lapic {
        let mut l = Lapic::new(id);
        l.write(reg::SVR, 0x1ff, 0);
        l
    }

    #[test]
    fn reset_values() {
        let l = Lapic::new(0);
        assert_eq!(l.read(reg::ID, 0), 0);
        assert_eq!(l.read(reg::VERSION, 0) & 0xff, 0x14);
        assert_eq!(l.read(reg::DFR, 0), 0xffff_ffff);
        assert_eq!(l.read(reg::SVR, 0), 0xff);
        assert_eq!(l.read(reg::LVT_TIMER, 0), LVT_MASKED);
        // The BSP's LINT0 is ExtINT, unmasked; an AP's is masked.
        assert!(l.accepts_pic());
        assert!(!Lapic::new(1).accepts_pic());
        assert_eq!(Lapic::new(1).read(reg::ID, 0), 1 << 24);
        assert_eq!(Lapic::new(1).mp_state, mp::UNINITIALIZED);
        assert_eq!(l.mp_state, mp::RUNNABLE);
    }

    #[test]
    fn priority_and_eoi() {
        let mut l = enabled(0);
        assert!(l.set_irq(0x31, false));
        assert!(l.set_irq(0x52, true));
        assert_eq!(l.deliverable(), Some(0x52));
        l.ack(0x52);
        assert_eq!(l.read(reg::PPR, 0), 0x50);
        // 0x31 is a lower class than the one in service: it waits.
        assert_eq!(l.deliverable(), None);
        assert_eq!(
            l.write(reg::EOI, 0, 0),
            Effect::Eoi {
                vector: 0x52,
                level: true
            }
        );
        assert_eq!(l.deliverable(), Some(0x31));
        // TPR holds back classes at or below it.
        l.write(reg::TPR, 0x30, 0);
        assert_eq!(l.deliverable(), None);
        l.write(reg::TPR, 0x20, 0);
        assert_eq!(l.deliverable(), Some(0x31));
        l.ack(0x31);
        assert_eq!(
            l.write(reg::EOI, 0, 0),
            Effect::Eoi {
                vector: 0x31,
                level: false
            }
        );
        // An EOI with nothing in service does nothing.
        assert_eq!(l.write(reg::EOI, 0, 0), Effect::None);
    }

    #[test]
    fn illegal_vector_and_disabled() {
        let mut l = enabled(0);
        assert!(!l.set_irq(3, false));
        assert_ne!(l.read(reg::ESR, 0), 0);
        l.base &= !BASE_ENABLE;
        assert!(!l.set_irq(0x40, false));
        assert_eq!(l.deliverable(), None);
        // A hardware-disabled APIC lets the PIC straight in.
        assert!(l.accepts_pic());
    }

    #[test]
    fn destinations() {
        let mut l = enabled(3);
        assert!(l.matches(3, false));
        assert!(l.matches(0xff, false));
        assert!(!l.matches(2, false));
        // Flat logical.
        l.write(reg::LDR, 0x0400_0000, 0);
        assert!(l.matches(0x04, true));
        assert!(l.matches(0x06, true));
        assert!(!l.matches(0x01, true));
        // Cluster logical.
        l.write(reg::DFR, 0x0fff_ffff, 0);
        l.write(reg::LDR, 0x2100_0000, 0);
        assert!(l.matches(0x23, true));
        assert!(!l.matches(0x13, true));
    }

    #[test]
    fn msi_decode() {
        let m = Message::msi(0xfee0_3008, 0x8031);
        assert_eq!(m.dest, 3);
        assert!(!m.logical);
        assert!(m.level);
        assert_eq!(m.vector, 0x31);
        assert_eq!(m.mode, mode::FIXED);
        let m = Message::msi(0xfee0_1004, 0x0400);
        assert!(m.logical);
        assert_eq!(m.mode, mode::NMI);
    }

    #[test]
    fn icr_sends() {
        let mut l = enabled(0);
        l.write(reg::ICR2, 0x0200_0000, 0);
        match l.write(reg::ICR, 0x0000_4630, 0) {
            Effect::Ipi(m) => {
                assert_eq!(m.dest, 2);
                assert_eq!(m.mode, mode::SIPI);
                assert_eq!(m.vector, 0x30);
                assert_eq!(m.shorthand, 0);
            }
            e => panic!("{:?}", e),
        }
        // INIT level de-assert.
        match l.write(reg::ICR, 0x0000_8500, 0) {
            Effect::Ipi(m) => assert!(m.deassert),
            e => panic!("{:?}", e),
        }
        // All but self.
        match l.write(reg::ICR, 0x000c_0040, 0) {
            Effect::Ipi(m) => assert_eq!(m.shorthand, 3),
            e => panic!("{:?}", e),
        }
        assert_eq!(l.read(reg::ICR, 0) & (1 << 12), 0);
    }

    #[test]
    fn one_shot_timer() {
        let mut l = enabled(0);
        l.write(reg::TDCR, 0xb, 0); // divide by 1
        l.write(reg::LVT_TIMER, 0xec, 0);
        assert_eq!(l.write(reg::TMICT, 10_000, 100), Effect::Timer);
        assert_eq!(l.timer_deadline(100), Some(10_100));
        assert_eq!(l.read(reg::TMCCT, 5_100), 5_000);
        let gen = l.timer_gen;
        assert!(!l.timer_fire(gen, 9_000));
        assert!(!l.timer_fire(gen - 1, 20_000));
        assert!(l.timer_fire(gen, 10_100));
        assert_eq!(l.deliverable(), Some(0xec));
        assert_eq!(l.timer_deadline(20_000), None);
        assert_eq!(l.read(reg::TMCCT, 20_000), 0);
    }

    #[test]
    fn periodic_timer_and_divider() {
        let mut l = enabled(0);
        l.write(reg::TDCR, 0x3, 0); // divide by 16
        l.write(reg::LVT_TIMER, (1 << 17) | 0xef, 0);
        l.write(reg::TMICT, 100_000, 0); // 1.6 ms
        assert_eq!(l.timer_deadline(0), Some(1_600_000));
        assert_eq!(l.read(reg::TMCCT, 800_000), 50_000);
        let gen = l.timer_gen;
        assert!(l.timer_fire(gen, 1_650_000));
        assert_eq!(l.timer_deadline(1_650_000), Some(3_200_000));
        assert_eq!(l.read(reg::TMCCT, 2_400_000), 50_000);
        // A masked timer still counts but raises nothing.
        l.write(reg::LVT_TIMER, (1 << 17) | LVT_MASKED | 0xef, 0);
        l.ack(0xef);
        l.write(reg::EOI, 0, 0);
        assert!(!l.timer_fire(gen, 3_200_000));
        assert_eq!(l.deliverable(), None);
        // Writing 0 to TMICT stops it.
        l.write(reg::TMICT, 0, 4_000_000);
        assert_eq!(l.timer_deadline(4_000_000), None);
    }

    #[test]
    fn x2apic_has_no_cmci_and_a_byte_wide_self_ipi() {
        let mut l = enabled(0);
        l.set_base(DEFAULT_BASE | BASE_ENABLE | BASE_X2APIC);
        assert_eq!(l.x2apic_read(0x82f, 0), None);
        assert!(l.x2apic_write(0x82f, 0, 0).is_none());
        for v in [0x100, 0xff00, 0xff00_0000, u64::MAX] {
            assert!(l.x2apic_write(0x83f, v, 0).is_none(), "{:#x}", v);
        }
        assert!(l.x2apic_write(0x83f, 0xff, 0).is_some());
        assert_eq!(l.read(reg::LVT_CMCI, 0), 0);
    }

    #[test]
    fn a_periodic_timer_runs_no_faster_than_200_us() {
        let mut l = enabled(0);
        l.write(reg::TDCR, 0xb, 0); // divide by 1
        l.write(reg::LVT_TIMER, (1 << 17) | 0xef, 0);
        l.write(reg::TMICT, 1000, 0); // 1 us asked
        assert_eq!(l.timer_deadline(0), Some(MIN_PERIODIC_NS));
        // A one-shot keeps its short count (1 us floor only).
        l.write(reg::LVT_TIMER, 0xef, 0);
        l.write(reg::TMICT, 10, 0);
        assert_eq!(l.timer_deadline(0), Some(1000));
        // Turned periodic, its next round takes the floor.
        l.write(reg::LVT_TIMER, (1 << 17) | 0xef, 0);
        let gen = l.timer_gen;
        assert!(l.timer_fire(gen, 1000));
        assert_eq!(l.timer_deadline(1000), Some(1000 + MIN_PERIODIC_NS));
    }

    #[test]
    fn a_mode_change_between_one_shot_and_periodic_keeps_counting() {
        let mut l = enabled(0);
        l.write(reg::TDCR, 0xb, 0); // divide by 1
        l.write(reg::LVT_TIMER, 0x20, 0); // one-shot, vector 0x20
        l.write(reg::TMICT, 1_000_000, 0);
        // Into periodic mid-round: still counting from the same start.
        l.write(reg::LVT_TIMER, 0x20 | (1 << 17), 500_000);
        assert_eq!(l.read(reg::TMCCT, 500_000), 500_000);
        assert_eq!(l.read(reg::TMICT, 500_000), 1_000_000);
        // Into TSC-deadline: stopped, TMICT cleared.
        l.write(reg::LVT_TIMER, 0x20 | (2 << 17), 600_000);
        assert_eq!(l.read(reg::TMCCT, 600_000), 0);
        assert_eq!(l.read(reg::TMICT, 600_000), 0);
    }

    #[test]
    fn at_most_two_nmis_wait() {
        let mut l = enabled(0);
        for _ in 0..5 {
            l.queue_nmi();
        }
        assert_eq!(l.nmi, 2);
    }

    #[test]
    fn perf_irq_delivers_lvtpc_once_then_masks_it() {
        let mut l = enabled(0);
        // Masked at reset: nothing.
        assert!(!l.perf_irq());
        l.write(reg::LVT_PERF, 0x33, 0);
        assert!(l.perf_irq());
        assert_eq!(l.deliverable(), Some(0x33));
        assert_ne!(l.read(reg::LVT_PERF, 0) & (1 << 16), 0, "masked after");
        assert!(!l.perf_irq());
        // NMI mode.
        l.write(reg::LVT_PERF, (mode::NMI as u32) << 8, 0);
        assert!(l.perf_irq());
        assert_eq!(l.nmi, 1);
    }

    #[test]
    fn re_enabling_the_apic_gives_back_the_vcpu_id() {
        let mut l = enabled(2);
        l.write(reg::ID, 5 << 24, 0);
        assert_eq!(l.id(), 5, "the xAPIC ID is writable");
        l.set_base(DEFAULT_BASE);
        l.set_base(DEFAULT_BASE | BASE_ENABLE);
        assert_eq!(l.id(), 2);
        l.write(reg::ID, 5 << 24, 0);
        l.set_base(DEFAULT_BASE | BASE_ENABLE | BASE_X2APIC);
        assert_eq!(l.x2apic_read(0x802, 0), Some(2), "x2APIC ID = vCPU ID");
        assert!(l.mmio_hole(), "x2APIC: the page is a hole");
        l.set_base(DEFAULT_BASE);
        assert!(l.mmio_hole(), "disabled: a hole too");
        l.set_base(DEFAULT_BASE | BASE_ENABLE);
        assert!(!l.mmio_hole());
    }

    #[test]
    fn x2apic_mode_answers_its_msrs_and_32_bit_destinations() {
        let mut l = enabled(3);
        // Not in x2APIC mode: every x2APIC MSR is a #GP.
        assert_eq!(l.x2apic_read(0x802, 0), None);
        l.set_base(DEFAULT_BASE | BASE_ENABLE | BASE_X2APIC);
        assert!(l.x2apic_mode());
        assert_eq!(l.x2apic_read(0x802, 0), Some(3), "ID, 32-bit");
        assert_eq!(
            l.x2apic_read(0x80d, 0),
            Some(1 << 3),
            "LDR: cluster 0, bit 3"
        );
        assert_eq!(l.x2apic_read(0x80e, 0), None, "no DFR");
        assert_eq!(l.x2apic_read(0x831, 0), None, "no ICR2");
        assert_eq!(l.x2apic_write(0x802, 7, 0), None, "ID is read-only");
        assert_eq!(l.x2apic_write(0x80b, 1, 0), None, "EOI takes only 0");
        assert_eq!(l.x2apic_write(0x808, 0x20, 0), Some(Effect::None));
        assert_eq!(l.x2apic_read(0x808, 0), Some(0x20), "TPR");
        // A 64-bit ICR: the destination is the high half, whole.
        match l.x2apic_write(0x830, (0x1_0005u64 << 32) | 0x41, 0) {
            Some(Effect::Ipi(m)) => {
                assert_eq!((m.vector, m.dest, m.shorthand), (0x41, 0x1_0005, 0));
            }
            e => panic!("{:?}", e),
        }
        // SELF IPI.
        match l.x2apic_write(0x83f, 0x55, 0) {
            Some(Effect::Ipi(m)) => assert_eq!((m.vector, m.shorthand), (0x55, 1)),
            e => panic!("{:?}", e),
        }
        assert!(l.matches(3, false));
        assert!(!l.matches(3 << 24, false));
        assert!(l.matches(0x0000_0008, true), "cluster 0, bit 3");
        assert!(!l.matches(0x0001_0008, true), "cluster 1");
        assert!(l.matches(0xffff_ffff, false));
        // The state page keeps the xAPIC form of the ID.
        let s = l.state(0);
        assert_eq!(
            u32::from_le_bytes(s[reg::ID..reg::ID + 4].try_into().unwrap()),
            3 << 24
        );
        // Out of x2APIC mode (disabled): back to the 8-bit ID.
        l.set_base(DEFAULT_BASE);
        l.set_base(DEFAULT_BASE | BASE_ENABLE);
        assert_eq!(l.id(), 3);
        assert_eq!(l.read(reg::ID, 0), 3 << 24);
    }

    #[test]
    fn software_disable_masks_lvts() {
        let mut l = enabled(0);
        l.write(reg::LVT_TIMER, 0x40, 0);
        assert_eq!(l.read(reg::LVT_TIMER, 0) & LVT_MASKED, 0);
        l.write(reg::SVR, 0xff, 0);
        assert_ne!(l.read(reg::LVT_TIMER, 0) & LVT_MASKED, 0);
        // And they cannot be unmasked while it is.
        l.write(reg::LVT_TIMER, 0x40, 0);
        assert_ne!(l.read(reg::LVT_TIMER, 0) & LVT_MASKED, 0);
    }

    #[test]
    fn state_round_trip() {
        let mut l = enabled(2);
        l.write(reg::TPR, 0x20, 0);
        l.set_irq(0x41, false);
        l.write(reg::LVT_TIMER, 0x30, 0);
        l.write(reg::TMICT, 5000, 0);
        let s = l.state(1000);
        assert_eq!(
            u32::from_le_bytes(s[0x390..0x394].try_into().unwrap()),
            4500
        );
        let mut m = Lapic::new(2);
        m.set_state(&s, 1000);
        assert_eq!(m.read(reg::TPR, 0), 0x20);
        assert_eq!(m.deliverable(), Some(0x41));
        assert_eq!(m.id(), 2);
        assert_eq!(m.timer_deadline(1000), Some(5000 * 2 + 1000));
    }
}
