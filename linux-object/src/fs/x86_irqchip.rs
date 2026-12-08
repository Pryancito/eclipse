//! The legacy interrupt chips of a guest PC as KVM keeps them in the kernel
//! (`KVM_CREATE_IRQCHIP`, QEMU's default `kernel-irqchip=on`): the two
//! 8259 PICs, the IOAPIC and the 8254 PIT.
//!
//! Pure state and rules, as [`super::x86_lapic`]: no locks, no clock (the
//! caller passes the host's monotonic time in ns) and no delivery (an
//! IOAPIC interrupt comes back as a [`Message`] for the caller to send).
//! The state structs keep the fields of `struct kvm_pic_state`,
//! `struct kvm_ioapic_state` and `struct kvm_pit_channel_state`, so
//! `KVM_GET/SET_IRQCHIP` and `KVM_GET/SET_PIT2` copy them.
//!
//! The rules follow the 8259A, 82093AA and 8254 data sheets the way KVM's
//! `i8259.c`, `ioapic.c` and `i8254.c` read them; every pin is the OR of
//! its sources (user space, the PIT, ...), each source a bit.

use super::x86_lapic::Message;
use core::convert::TryInto;

// ------------------------------------------------------------------ PIC

/// The bytes of `struct kvm_pic_state`.
pub const PIC_STATE_SIZE: usize = 16;

/// One 8259A.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PicChip {
    /// The pin levels the edge detector last saw.
    pub last_irr: u8,
    pub irr: u8,
    pub imr: u8,
    pub isr: u8,
    /// The lowest-priority rotation: pin `priority_add` has the highest.
    pub priority_add: u8,
    /// ICW2: the vector of pin 0.
    pub irq_base: u8,
    /// OCW3: an even-port read gives ISR (1) or IRR (0).
    pub read_reg_select: u8,
    pub poll: u8,
    pub special_mask: u8,
    /// 0 ready (OCW1 on the odd port), 1-3 waiting for ICW2-ICW4.
    pub init_state: u8,
    pub auto_eoi: u8,
    pub rotate_on_auto_eoi: u8,
    pub special_fully_nested_mode: u8,
    pub init4: u8,
    /// The edge/level control register (ports 0x4d0 / 0x4d1).
    pub elcr: u8,
    pub elcr_mask: u8,
}

impl PicChip {
    /// As `struct kvm_pic_state`.
    pub fn state(&self) -> [u8; PIC_STATE_SIZE] {
        [
            self.last_irr,
            self.irr,
            self.imr,
            self.isr,
            self.priority_add,
            self.irq_base,
            self.read_reg_select,
            self.poll,
            self.special_mask,
            self.init_state,
            self.auto_eoi,
            self.rotate_on_auto_eoi,
            self.special_fully_nested_mode,
            self.init4,
            self.elcr,
            self.elcr_mask,
        ]
    }

    pub fn set_state(&mut self, s: &[u8; PIC_STATE_SIZE]) {
        *self = PicChip {
            last_irr: s[0],
            irr: s[1],
            imr: s[2],
            isr: s[3],
            priority_add: s[4] & 7,
            irq_base: s[5],
            read_reg_select: s[6],
            poll: s[7],
            special_mask: s[8],
            init_state: s[9],
            auto_eoi: s[10],
            rotate_on_auto_eoi: s[11],
            special_fully_nested_mode: s[12],
            init4: s[13],
            elcr: s[14],
            elcr_mask: s[15],
        };
    }

    /// A pin's level changed. Edge pins latch a rising edge in IRR; level
    /// pins follow the line.
    fn set_irq(&mut self, irq: u8, level: bool) {
        let mask = 1u8 << irq;
        if self.elcr & mask != 0 {
            if level {
                self.irr |= mask;
                self.last_irr |= mask;
            } else {
                self.irr &= !mask;
                self.last_irr &= !mask;
            }
        } else if level {
            if self.last_irr & mask == 0 {
                self.irr |= mask;
            }
            self.last_irr |= mask;
        } else {
            self.last_irr &= !mask;
        }
    }

    /// The priority (0 highest, 8 none) of the best pin in `mask`.
    fn priority(&self, mask: u8) -> u8 {
        if mask == 0 {
            return 8;
        }
        let mut p = 0;
        while mask & (1 << ((p + self.priority_add) & 7)) == 0 {
            p += 1;
        }
        p
    }

    /// The pin this chip would interrupt with now, if any. `master`: the
    /// slave's pin (2) does not block itself in special fully nested mode.
    fn get_irq(&self, master: bool) -> Option<u8> {
        let p = self.priority(self.irr & !self.imr);
        if p == 8 {
            return None;
        }
        let mut in_service = self.isr;
        if self.special_mask != 0 {
            in_service &= !self.imr;
        }
        if master && self.special_fully_nested_mode != 0 {
            in_service &= !(1 << 2);
        }
        let cur = self.priority(in_service);
        (p < cur).then_some((p + self.priority_add) & 7)
    }

    /// The CPU took pin `irq` (INTA).
    fn intack(&mut self, irq: u8) {
        let mask = 1u8 << irq;
        if self.auto_eoi != 0 {
            if self.rotate_on_auto_eoi != 0 {
                self.priority_add = (irq + 1) & 7;
            }
        } else {
            self.isr |= mask;
        }
        // A level pin stays requested while its line is high.
        if self.elcr & mask == 0 {
            self.irr &= !mask;
        }
    }

    fn reset(&mut self) {
        self.last_irr = 0;
        self.irr &= self.elcr;
        self.imr = 0;
        self.priority_add = 0;
        self.special_mask = 0;
        self.read_reg_select = 0;
        self.poll = 0;
    }
}

/// The two cascaded 8259As: master pins 0-7 (ports 0x20/0x21), slave pins
/// 8-15 (0xa0/0xa1) on master pin 2.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pic {
    pub chips: [PicChip; 2],
    /// Per pin, the sources holding it high.
    lines: [u32; 16],
}

impl Default for Pic {
    fn default() -> Self {
        Self::new()
    }
}

impl Pic {
    pub fn new() -> Self {
        let mut p = Pic {
            chips: [PicChip::default(); 2],
            lines: [0; 16],
        };
        // Pins 0-2 of the master and 8 and 13 can only be edge-triggered.
        p.chips[0].elcr_mask = 0xf8;
        p.chips[1].elcr_mask = 0xde;
        p
    }

    /// The ports the PICs answer: the chips and their ELCRs.
    pub fn handles(port: u16) -> bool {
        matches!(port, 0x20 | 0x21 | 0xa0 | 0xa1 | 0x4d0 | 0x4d1)
    }

    /// Cascade: the slave's request drives master pin 2.
    fn update(&mut self) {
        let slave = self.chips[1].get_irq(false).is_some();
        self.chips[0].set_irq(2, slave);
    }

    /// The master's INTR line: an interrupt is waiting for the CPU.
    pub fn output(&self) -> bool {
        self.chips[0].get_irq(true).is_some()
    }

    /// `source` drives pin `irq` (0-15) to `level`. Returns the INTR line
    /// after it.
    pub fn set_irq(&mut self, irq: u8, source: u32, level: bool) -> bool {
        let irq = irq & 15;
        let l = &mut self.lines[irq as usize];
        if level {
            *l |= source;
        } else {
            *l &= !source;
        }
        let up = *l != 0;
        self.chips[(irq >> 3) as usize].set_irq(irq & 7, up);
        self.update();
        self.output()
    }

    /// INTA: the vector the CPU gets now (a spurious IRQ 7 / 15 if nothing
    /// is there any more).
    pub fn ack(&mut self) -> u8 {
        let vector = match self.chips[0].get_irq(true) {
            Some(irq) => {
                self.chips[0].intack(irq);
                if irq == 2 {
                    let irq2 = match self.chips[1].get_irq(false) {
                        Some(i) => {
                            self.chips[1].intack(i);
                            i
                        }
                        None => 7,
                    };
                    self.chips[1].irq_base.wrapping_add(irq2)
                } else {
                    self.chips[0].irq_base.wrapping_add(irq)
                }
            }
            None => self.chips[0].irq_base.wrapping_add(7),
        };
        self.update();
        vector
    }

    /// The poll command's answer.
    fn poll_read(&mut self, slave: bool) -> u8 {
        let c = slave as usize;
        match self.chips[c].get_irq(!slave) {
            Some(irq) => {
                if slave {
                    self.chips[0].isr &= !(1 << 2);
                    self.chips[0].irr &= !(1 << 2);
                }
                self.chips[c].irr &= !(1 << irq);
                self.chips[c].isr &= !(1 << irq);
                self.update();
                irq | 0x80
            }
            None => {
                self.update();
                7
            }
        }
    }

    pub fn read(&mut self, port: u16) -> u8 {
        match port {
            0x4d0 | 0x4d1 => self.chips[(port & 1) as usize].elcr,
            _ => {
                let slave = port & 0x80 != 0;
                let c = &mut self.chips[slave as usize];
                if c.poll != 0 {
                    c.poll = 0;
                    return self.poll_read(slave);
                }
                if port & 1 == 0 {
                    if c.read_reg_select != 0 {
                        c.isr
                    } else {
                        c.irr
                    }
                } else {
                    c.imr
                }
            }
        }
    }

    /// A guest write. Returns the INTR line after it.
    pub fn write(&mut self, port: u16, val: u8) -> bool {
        match port {
            0x4d0 | 0x4d1 => {
                let c = &mut self.chips[(port & 1) as usize];
                c.elcr = val & c.elcr_mask;
            }
            _ => {
                let c = &mut self.chips[(port >> 7 & 1) as usize];
                if port & 1 == 0 {
                    if val & 0x10 != 0 {
                        // ICW1.
                        c.reset();
                        c.init4 = val & 1;
                        if c.init4 == 0 {
                            c.special_fully_nested_mode = 0;
                            c.auto_eoi = 0;
                        }
                        c.init_state = 1;
                    } else if val & 0x08 != 0 {
                        // OCW3.
                        if val & 0x04 != 0 {
                            c.poll = 1;
                        }
                        if val & 0x02 != 0 {
                            c.read_reg_select = val & 1;
                        }
                        if val & 0x40 != 0 {
                            c.special_mask = (val >> 5) & 1;
                        }
                    } else {
                        // OCW2.
                        let cmd = val >> 5;
                        match cmd {
                            0 | 4 => c.rotate_on_auto_eoi = cmd >> 2,
                            1 | 5 => {
                                let p = c.priority(c.isr);
                                if p != 8 {
                                    let irq = (p + c.priority_add) & 7;
                                    c.isr &= !(1 << irq);
                                    if cmd == 5 {
                                        c.priority_add = (irq + 1) & 7;
                                    }
                                }
                            }
                            3 => c.isr &= !(1 << (val & 7)),
                            6 => c.priority_add = (val + 1) & 7,
                            7 => {
                                let irq = val & 7;
                                c.isr &= !(1 << irq);
                                c.priority_add = (irq + 1) & 7;
                            }
                            _ => {}
                        }
                    }
                } else {
                    match c.init_state {
                        0 => c.imr = val,
                        1 => {
                            c.irq_base = val & 0xf8;
                            c.init_state = 2;
                        }
                        2 => c.init_state = if c.init4 != 0 { 3 } else { 0 },
                        _ => {
                            c.special_fully_nested_mode = (val >> 4) & 1;
                            c.auto_eoi = (val >> 1) & 1;
                            c.init_state = 0;
                        }
                    }
                }
            }
        }
        self.update();
        self.output()
    }

    /// `KVM_SET_IRQCHIP` of chip 0 or 1.
    pub fn set_chip_state(&mut self, chip: usize, s: &[u8; PIC_STATE_SIZE]) -> bool {
        self.chips[chip & 1].set_state(s);
        self.update();
        self.output()
    }
}

// --------------------------------------------------------------- IOAPIC

pub const IOAPIC_PINS: usize = 24;
/// The bytes of `struct kvm_ioapic_state`.
pub const IOAPIC_STATE_SIZE: usize = 216;
pub const IOAPIC_DEFAULT_BASE: u64 = 0xfec0_0000;
/// The MMIO window: IOREGSEL at 0, IOWIN at 0x10.
pub const IOAPIC_MMIO_SIZE: u64 = 0x100;
/// Version 0x11 (no EOI register: EOIs come from the local APICs'
/// broadcast), 24 entries.
const IOAPIC_VERSION: u32 = 0x11 | ((IOAPIC_PINS as u32 - 1) << 16);

mod redir {
    pub const DEST_LOGICAL: u64 = 1 << 11;
    pub const DELIVERY_STATUS: u64 = 1 << 12;
    pub const REMOTE_IRR: u64 = 1 << 14;
    pub const LEVEL: u64 = 1 << 15;
    pub const MASKED: u64 = 1 << 16;
}

/// The IOAPIC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ioapic {
    pub base: u64,
    sel: u32,
    id: u32,
    /// Pins whose line is high.
    irr: u32,
    redir: [u64; IOAPIC_PINS],
    lines: [u32; IOAPIC_PINS],
}

impl Default for Ioapic {
    fn default() -> Self {
        Self::new()
    }
}

impl Ioapic {
    pub fn new() -> Self {
        Ioapic {
            base: IOAPIC_DEFAULT_BASE,
            sel: 0,
            id: 0,
            irr: 0,
            redir: [redir::MASKED; IOAPIC_PINS],
            lines: [0; IOAPIC_PINS],
        }
    }

    pub fn handles(&self, gpa: u64) -> bool {
        gpa.wrapping_sub(self.base) < IOAPIC_MMIO_SIZE
    }

    /// Pin `pin`'s interrupt, if its entry lets it out now; a level pin is
    /// marked sent (Remote IRR). An edge pin keeps its IRR bit until the
    /// line goes low, so holding it high sends nothing more. If no
    /// local APIC takes it, call [`Ioapic::undelivered`].
    fn service(&mut self, pin: usize) -> Option<Message> {
        let e = self.redir[pin];
        let level = e & redir::LEVEL != 0;
        if e & redir::MASKED != 0 || (level && e & redir::REMOTE_IRR != 0) {
            return None;
        }
        if level {
            self.redir[pin] |= redir::REMOTE_IRR;
        }
        Some(Message {
            vector: e as u8,
            mode: ((e >> 8) & 7) as u8,
            logical: e & redir::DEST_LOGICAL != 0,
            level,
            shorthand: 0,
            dest: (e >> 56) as u32,
            deassert: false,
        })
    }

    /// The message [`Ioapic::service`] gave for `pin` reached no one: a
    /// level pin must not wait for an EOI that will never come.
    pub fn undelivered(&mut self, pin: usize) {
        if let Some(e) = self.redir.get_mut(pin) {
            *e &= !redir::REMOTE_IRR;
        }
    }

    /// `source` drives `pin` to `level`: the interrupt to send, if any,
    /// with its pin.
    pub fn set_irq(&mut self, pin: usize, source: u32, level: bool) -> Option<(usize, Message)> {
        if pin >= IOAPIC_PINS {
            return None;
        }
        let l = &mut self.lines[pin];
        if level {
            *l |= source;
        } else {
            *l &= !source;
        }
        let mask = 1u32 << pin;
        if *l == 0 {
            self.irr &= !mask;
            return None;
        }
        let old = self.irr;
        self.irr |= mask;
        let edge = self.redir[pin] & redir::LEVEL == 0;
        // An edge needs the pin to have been low (coalesced otherwise).
        if edge && old & mask != 0 {
            return None;
        }
        self.service(pin).map(|m| (pin, m))
    }

    /// A local APIC ended a level-triggered `vector`: free its pins, and
    /// send again those still high.
    pub fn eoi(&mut self, vector: u8) -> alloc::vec::Vec<(usize, Message)> {
        let mut again = alloc::vec::Vec::new();
        for pin in 0..IOAPIC_PINS {
            let e = self.redir[pin];
            if e as u8 != vector || e & redir::LEVEL == 0 {
                continue;
            }
            self.redir[pin] &= !redir::REMOTE_IRR;
            if self.irr & (1 << pin) != 0 {
                if let Some(m) = self.service(pin) {
                    again.push((pin, m));
                }
            }
        }
        again
    }

    pub fn read(&self, off: u64) -> u32 {
        match off {
            0x00 => self.sel,
            0x10 => match self.sel {
                0 => self.id << 24,
                1 => IOAPIC_VERSION,
                2 => self.id << 24,
                s @ 0x10..=0x3f => {
                    let e = self.redir[((s - 0x10) >> 1) as usize];
                    if s & 1 != 0 {
                        (e >> 32) as u32
                    } else {
                        e as u32
                    }
                }
                _ => 0,
            },
            _ => 0,
        }
    }

    /// A guest write: an interrupt an unmasked, still-high level pin now
    /// sends, if any.
    pub fn write(&mut self, off: u64, val: u32) -> Option<(usize, Message)> {
        match off {
            0x00 => self.sel = val & 0xff,
            0x10 => match self.sel {
                0 => self.id = (val >> 24) & 0xf,
                s @ 0x10..=0x3f => {
                    let pin = ((s - 0x10) >> 1) as usize;
                    let old = self.redir[pin];
                    let mut e = if s & 1 != 0 {
                        (old & 0xffff_ffff) | (val as u64) << 32
                    } else {
                        (old & !0xffff_ffff) | val as u64
                    };
                    let ro = redir::REMOTE_IRR | redir::DELIVERY_STATUS;
                    e = (e & !ro) | (old & ro);
                    // Linux expects Remote IRR cleared when an entry turns
                    // edge-triggered.
                    if e & redir::LEVEL == 0 {
                        e &= !redir::REMOTE_IRR;
                    }
                    self.redir[pin] = e;
                    if e & redir::LEVEL != 0 && self.irr & (1 << pin) != 0 {
                        return self.service(pin).map(|m| (pin, m));
                    }
                }
                _ => {}
            },
            _ => {}
        }
        None
    }

    /// As `struct kvm_ioapic_state`.
    pub fn state(&self) -> [u8; IOAPIC_STATE_SIZE] {
        let mut s = [0u8; IOAPIC_STATE_SIZE];
        s[0..8].copy_from_slice(&self.base.to_le_bytes());
        s[8..12].copy_from_slice(&self.sel.to_le_bytes());
        s[12..16].copy_from_slice(&self.id.to_le_bytes());
        s[16..20].copy_from_slice(&self.irr.to_le_bytes());
        for (i, e) in self.redir.iter().enumerate() {
            s[24 + i * 8..32 + i * 8].copy_from_slice(&e.to_le_bytes());
        }
        s
    }

    /// `KVM_SET_IRQCHIP` of chip 2: the interrupts it lets out.
    pub fn set_state(&mut self, s: &[u8; IOAPIC_STATE_SIZE]) -> alloc::vec::Vec<(usize, Message)> {
        let u64_at = |o: usize| u64::from_le_bytes(s[o..o + 8].try_into().unwrap());
        let u32_at = |o: usize| u32::from_le_bytes(s[o..o + 4].try_into().unwrap());
        self.base = u64_at(0);
        self.sel = u32_at(8);
        self.id = u32_at(12);
        self.irr = u32_at(16) & ((1 << IOAPIC_PINS) - 1);
        for (i, e) in self.redir.iter_mut().enumerate() {
            *e = u64_at(24 + i * 8);
        }
        let irr = self.irr;
        (0..IOAPIC_PINS)
            .filter(|&p| irr & (1 << p) != 0)
            .filter_map(|p| self.service(p).map(|m| (p, m)))
            .collect()
    }
}

// ------------------------------------------------------------------ PIT

/// The 8254's input clock.
pub const PIT_HZ: u64 = 1_193_182;
const NS: u64 = 1_000_000_000;
/// The bytes of `struct kvm_pit_state2`.
pub const PIT_STATE_SIZE: usize = 112;
/// `kvm_pit_state2.flags`: the HPET took over IRQ 0 (channel 0 silent).
pub const PIT_FLAGS_HPET_LEGACY: u32 = 1;

/// The shortest periodic interval channel 0 may fire at.
const MIN_PERIOD_NS: u64 = 200_000;

const RW_LSB: u8 = 1;
const RW_MSB: u8 = 2;
const RW_WORD0: u8 = 3;
const RW_WORD1: u8 = 4;

/// One counter, as `struct kvm_pit_channel_state`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PitChannel {
    /// The initial count (1-0x10000).
    pub count: u32,
    pub latched_count: u16,
    pub count_latched: u8,
    pub status_latched: u8,
    pub status: u8,
    pub read_state: u8,
    pub write_state: u8,
    pub write_latch: u8,
    pub rw_mode: u8,
    pub mode: u8,
    pub bcd: u8,
    pub gate: u8,
    /// When `count` was loaded (host monotonic ns).
    pub count_load_time: i64,
}

impl PitChannel {
    /// Input clock ticks since the load.
    fn ticks(&self, now: u64) -> u64 {
        let d = (now as i64).saturating_sub(self.count_load_time).max(0) as u128;
        (d * PIT_HZ as u128 / NS as u128) as u64
    }

    fn count(&self, now: u64) -> u16 {
        let d = self.ticks(now);
        let c = self.count.max(1) as u64;
        (match self.mode {
            0 | 1 | 4 | 5 => c.wrapping_sub(d) & 0xffff,
            3 => c - ((2 * d) % c),
            _ => c - (d % c),
        }) as u16
    }

    fn out(&self, now: u64) -> bool {
        let d = self.ticks(now);
        let c = self.count.max(1) as u64;
        match self.mode {
            0 => d >= c,
            1 => d < c,
            2 => d.is_multiple_of(c) && d != 0,
            3 => d % c < c.div_ceil(2),
            4 | 5 => d == c,
            _ => false,
        }
    }

    fn load(&mut self, val: u32, now: u64) {
        self.count = if val == 0 { 0x10000 } else { val };
        self.count_load_time = now as i64;
    }

    fn latch_count(&mut self, now: u64) {
        if self.count_latched == 0 {
            self.latched_count = self.count(now);
            self.count_latched = self.rw_mode;
        }
    }

    fn latch_status(&mut self, now: u64) {
        if self.status_latched == 0 {
            self.status =
                (self.out(now) as u8) << 7 | (self.rw_mode << 4) | (self.mode << 1) | self.bcd;
            self.status_latched = 1;
        }
    }

    fn state(&self) -> [u8; 24] {
        let mut s = [0u8; 24];
        s[0..4].copy_from_slice(&self.count.to_le_bytes());
        s[4..6].copy_from_slice(&self.latched_count.to_le_bytes());
        s[6..16].copy_from_slice(&[
            self.count_latched,
            self.status_latched,
            self.status,
            self.read_state,
            self.write_state,
            self.write_latch,
            self.rw_mode,
            self.mode,
            self.bcd,
            self.gate,
        ]);
        s[16..24].copy_from_slice(&self.count_load_time.to_le_bytes());
        s
    }

    fn set_state(&mut self, s: &[u8]) {
        *self = PitChannel {
            count: u32::from_le_bytes(s[0..4].try_into().unwrap()),
            latched_count: u16::from_le_bytes(s[4..6].try_into().unwrap()),
            count_latched: s[6],
            status_latched: s[7],
            status: s[8],
            read_state: s[9],
            write_state: s[10],
            write_latch: s[11],
            rw_mode: s[12],
            mode: s[13],
            bcd: s[14],
            gate: s[15],
            count_load_time: i64::from_le_bytes(s[16..24].try_into().unwrap()),
        };
    }
}

/// The 8254 (ports 0x40-0x43); channel 0 drives IRQ 0. Port 0x61 (the
/// speaker gate of channel 2) stays in user space, which changes the gate
/// through `KVM_SET_PIT2`, as with KVM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pit {
    pub channels: [PitChannel; 3],
    pub flags: u32,
    /// Bumped whenever channel 0 is re-programmed, so a host timer set for
    /// an older programming can tell it is stale.
    pub gen: u64,
    /// Channel 0 counts: a count was loaded after the last control word
    /// (and, in a one-shot mode, it has not fired yet).
    armed: bool,
}

impl Pit {
    pub fn new(now: u64) -> Self {
        let mut p = Pit {
            channels: [PitChannel::default(); 3],
            flags: 0,
            gen: 0,
            armed: false,
        };
        for (i, c) in p.channels.iter_mut().enumerate() {
            c.mode = 0xff;
            c.gate = (i != 2) as u8;
            c.load(0, now);
        }
        p
    }

    pub fn handles(port: u16) -> bool {
        (0x40..=0x43).contains(&port)
    }

    /// Channel 0 changed: stale timers must not fire.
    fn reprogrammed(&mut self, armed: bool) {
        self.gen += 1;
        self.armed = armed;
    }

    /// When channel 0 next raises IRQ 0, after `now`: `None` if it will
    /// not (stopped, fired one-shot, or the HPET has the pin).
    pub fn deadline(&self, now: u64) -> Option<u64> {
        let c = &self.channels[0];
        if self.flags & PIT_FLAGS_HPET_LEGACY != 0 || !self.armed {
            return None;
        }
        let period = (c.count as u128 * NS as u128 / PIT_HZ as u128).max(1) as u64;
        let start = c.count_load_time.max(0) as u64;
        match c.mode {
            0 | 1 | 4 => Some(start + period),
            2 | 3 => {
                // Not faster than KVM's `min_timer_period_us` (200 us).
                let period = period.max(MIN_PERIOD_NS);
                let k = now.saturating_sub(start) / period + 1;
                Some(start + k * period)
            }
            _ => None,
        }
    }

    /// The host timer set for generation `gen` went off: whether IRQ 0
    /// goes up now.
    pub fn fire(&mut self, gen: u64) -> bool {
        if gen != self.gen || self.flags & PIT_FLAGS_HPET_LEGACY != 0 || !self.armed {
            return false;
        }
        match self.channels[0].mode {
            0 | 1 | 4 => {
                self.armed = false;
                true
            }
            2 | 3 => true,
            _ => false,
        }
    }

    pub fn read(&mut self, port: u16, now: u64) -> u8 {
        let ch = (port & 3) as usize;
        if ch == 3 {
            return 0xff;
        }
        let c = &mut self.channels[ch];
        if c.status_latched != 0 {
            c.status_latched = 0;
            return c.status;
        }
        if c.count_latched != 0 {
            let v = c.latched_count;
            return match c.count_latched {
                RW_MSB => {
                    c.count_latched = 0;
                    (v >> 8) as u8
                }
                RW_WORD0 => {
                    c.count_latched = RW_MSB;
                    v as u8
                }
                _ => {
                    c.count_latched = 0;
                    v as u8
                }
            };
        }
        let v = c.count(now);
        match c.read_state {
            RW_MSB => (v >> 8) as u8,
            RW_WORD0 => {
                c.read_state = RW_WORD1;
                v as u8
            }
            RW_WORD1 => {
                c.read_state = RW_WORD0;
                (v >> 8) as u8
            }
            _ => v as u8,
        }
    }

    /// A guest write. Returns whether channel 0's timer must be re-armed.
    pub fn write(&mut self, port: u16, val: u8, now: u64) -> bool {
        let ch = (port & 3) as usize;
        if ch == 3 {
            let sel = (val >> 6) as usize;
            if sel == 3 {
                // Read-back.
                for (i, c) in self.channels.iter_mut().enumerate() {
                    if val & (2 << i) != 0 {
                        if val & 0x20 == 0 {
                            c.latch_count(now);
                        }
                        if val & 0x10 == 0 {
                            c.latch_status(now);
                        }
                    }
                }
                return false;
            }
            let c = &mut self.channels[sel];
            let access = (val >> 4) & 3;
            if access == 0 {
                c.latch_count(now);
                return false;
            }
            c.rw_mode = access;
            c.read_state = access;
            c.write_state = access;
            c.mode = (val >> 1) & 7;
            if c.mode > 5 {
                c.mode -= 4;
            }
            c.bcd = val & 1;
            // A control word stops the counter until a count is loaded.
            if sel == 0 {
                self.reprogrammed(false);
                return true;
            }
            return false;
        }
        let c = &mut self.channels[ch];
        let loaded = match c.write_state {
            RW_LSB => {
                c.load(val as u32, now);
                true
            }
            RW_MSB => {
                c.load((val as u32) << 8, now);
                true
            }
            RW_WORD0 => {
                c.write_latch = val;
                c.write_state = RW_WORD1;
                false
            }
            _ => {
                let v = c.write_latch as u32 | (val as u32) << 8;
                c.load(v, now);
                c.write_state = RW_WORD0;
                true
            }
        };
        if loaded && ch == 0 {
            self.reprogrammed(true);
            return true;
        }
        false
    }

    /// As `struct kvm_pit_state2`.
    pub fn state(&self) -> [u8; PIT_STATE_SIZE] {
        let mut s = [0u8; PIT_STATE_SIZE];
        for (i, c) in self.channels.iter().enumerate() {
            s[i * 24..i * 24 + 24].copy_from_slice(&c.state());
        }
        s[72..76].copy_from_slice(&self.flags.to_le_bytes());
        s
    }

    /// `KVM_SET_PIT2`. As KVM, every count is loaded again at `now`.
    pub fn set_state(&mut self, s: &[u8; PIT_STATE_SIZE], now: u64) {
        for (i, c) in self.channels.iter_mut().enumerate() {
            c.set_state(&s[i * 24..i * 24 + 24]);
            let count = c.count;
            c.load(count & 0xffff, now);
        }
        self.flags = u32::from_le_bytes(s[72..76].try_into().unwrap());
        let mode = self.channels[0].mode;
        self.reprogrammed(mode <= 5);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Linux's `init_8259A`: ICW1-4 on both chips, vectors 0x30 / 0x38.
    fn linux_init(p: &mut Pic) {
        p.write(0x21, 0xff);
        p.write(0x20, 0x11);
        p.write(0x21, 0x30);
        p.write(0x21, 1 << 2);
        p.write(0x21, 0x01);
        p.write(0xa0, 0x11);
        p.write(0xa1, 0x38);
        p.write(0xa1, 2);
        p.write(0xa1, 0x01);
        p.write(0x21, 0);
        p.write(0xa1, 0);
    }

    #[test]
    fn pic_edge_irq_acked_and_eoied() {
        let mut p = Pic::new();
        linux_init(&mut p);
        assert!(!p.output());
        assert!(p.set_irq(1, 1, true));
        assert_eq!(p.ack(), 0x31);
        // In service: no second interrupt from the same edge.
        assert!(!p.output());
        p.set_irq(1, 1, false);
        assert!(!p.set_irq(1, 1, true));
        // Non-specific EOI frees it; the new edge comes through.
        assert!(p.write(0x20, 0x20));
        assert_eq!(p.ack(), 0x31);
    }

    #[test]
    fn pic_slave_cascades_through_pin_2() {
        let mut p = Pic::new();
        linux_init(&mut p);
        assert!(p.set_irq(12, 1, true));
        assert_eq!(p.ack(), 0x38 + 4);
        assert_eq!(p.chips[0].isr, 1 << 2);
        assert_eq!(p.chips[1].isr, 1 << 4);
    }

    #[test]
    fn pic_mask_and_priority() {
        let mut p = Pic::new();
        linux_init(&mut p);
        p.write(0x21, 1 << 3);
        assert!(!p.set_irq(3, 1, true));
        assert!(p.set_irq(4, 1, true));
        // Unmasking 3: it has the higher priority.
        p.write(0x21, 0);
        assert_eq!(p.ack(), 0x33);
        // 4 waits for 3's EOI (lower priority).
        assert!(!p.output());
        p.write(0x20, 0x20);
        assert_eq!(p.ack(), 0x34);
    }

    #[test]
    fn pic_level_pin_stays_requested_while_high() {
        let mut p = Pic::new();
        linux_init(&mut p);
        p.write(0x4d1, 0xff);
        assert_eq!(p.read(0x4d1), 0xde);
        assert!(p.set_irq(9, 1, true));
        assert_eq!(p.ack(), 0x39);
        p.write(0xa0, 0x20);
        p.write(0x20, 0x20);
        // Still high: requested again.
        assert!(p.output());
        // Dropped before the CPU took it: a spurious IRQ 15, as hardware.
        p.set_irq(9, 1, false);
        assert_eq!(p.ack(), 0x3f);
        assert!(!p.output());
    }

    #[test]
    fn pic_sources_or_together() {
        let mut p = Pic::new();
        linux_init(&mut p);
        p.write(0x4d0, 1 << 5);
        p.set_irq(5, 1, true);
        p.set_irq(5, 2, true);
        p.set_irq(5, 1, false);
        assert!(p.output(), "source 2 still holds the level pin");
        p.set_irq(5, 2, false);
        assert!(!p.output());
    }

    #[test]
    fn pic_reads_irr_isr_and_poll() {
        let mut p = Pic::new();
        linux_init(&mut p);
        p.set_irq(6, 1, true);
        assert_eq!(p.read(0x20), 1 << 6);
        p.write(0x20, 0x0b);
        assert_eq!(p.read(0x20), 0);
        p.write(0x20, 0x0c);
        assert_eq!(p.read(0x20), 0x86);
        assert!(!p.output());
    }

    #[test]
    fn pic_state_round_trips() {
        let mut p = Pic::new();
        linux_init(&mut p);
        p.set_irq(1, 1, true);
        let s = p.chips[0].state();
        let mut q = Pic::new();
        assert!(q.set_chip_state(0, &s));
        assert_eq!(q.chips[0], p.chips[0]);
    }

    fn route(io: &mut Ioapic, pin: u32, lo: u32, hi: u32) -> Option<(usize, Message)> {
        io.write(0, 0x10 + 2 * pin + 1);
        io.write(0x10, hi);
        io.write(0, 0x10 + 2 * pin);
        io.write(0x10, lo)
    }

    #[test]
    fn ioapic_edge_pin() {
        let mut io = Ioapic::new();
        assert_eq!(io.set_irq(2, 1, true), None, "masked at reset");
        io.set_irq(2, 1, false);
        route(&mut io, 2, 0x30, 1 << 24);
        let (pin, m) = io.set_irq(2, 1, true).unwrap();
        assert_eq!((pin, m.vector, m.dest, m.level), (2, 0x30, 1, false));
        // Held high: no new edge.
        assert_eq!(io.set_irq(2, 1, true), None);
        io.set_irq(2, 1, false);
        assert!(io.set_irq(2, 1, true).is_some());
    }

    #[test]
    fn ioapic_level_pin_waits_for_eoi() {
        let mut io = Ioapic::new();
        route(&mut io, 11, 0x41 | 1 << 15, 0);
        assert!(io.set_irq(11, 1, true).is_some());
        assert_eq!(io.set_irq(11, 2, true), None, "remote IRR set");
        // The EOI while still high sends again.
        let again = io.eoi(0x41);
        assert_eq!(again.len(), 1);
        io.set_irq(11, 1, false);
        io.set_irq(11, 2, false);
        assert!(io.eoi(0x41).is_empty());
        assert_eq!(io.read(0x10) & (1 << 14), 0);
    }

    #[test]
    fn ioapic_unmask_of_high_level_pin_sends() {
        let mut io = Ioapic::new();
        route(&mut io, 5, 0x50 | 1 << 15 | 1 << 16, 0);
        assert_eq!(io.set_irq(5, 1, true), None);
        assert!(route(&mut io, 5, 0x50 | 1 << 15, 0).is_some());
    }

    #[test]
    fn ioapic_registers_and_state() {
        let mut io = Ioapic::new();
        io.write(0, 1);
        assert_eq!(io.read(0x10), 0x0017_0011);
        io.write(0, 0);
        io.write(0x10, 2 << 24);
        assert_eq!(io.read(0x10), 2 << 24);
        route(&mut io, 3, 0x33, 0);
        let s = io.state();
        let mut j = Ioapic::new();
        assert!(j.set_state(&s).is_empty());
        assert_eq!(j.state(), s);
        assert!(io.handles(0xfec0_0010) && !io.handles(0xfec0_1000));
    }

    const MS: u64 = 1_000_000;

    #[test]
    fn pit_periodic_channel_0() {
        let mut p = Pit::new(0);
        assert_eq!(p.deadline(0), None);
        // Linux's periodic mode: mode 2, LATCH = 1193182 / 1000 (1 ms).
        assert!(p.write(0x43, 0x34, 0));
        assert!(!p.write(0x40, (1193 & 0xff) as u8, 0));
        assert!(p.write(0x40, (1193 >> 8) as u8, 10 * MS));
        let d = p.deadline(10 * MS).unwrap();
        assert!(d > 10 * MS && d < 11 * MS + 1000, "{}", d);
        let gen = p.gen;
        assert!(p.fire(gen) && p.fire(gen));
        assert!(!p.fire(gen - 1));
        // The next one is a period after the last.
        let d2 = p.deadline(d).unwrap();
        assert!(d2 > d && d2 - d < MS + 1000);
    }

    #[test]
    fn pit_one_shot_fires_once() {
        let mut p = Pit::new(0);
        p.write(0x43, 0x30, 0);
        p.write(0x40, 0xff, 0);
        p.write(0x40, 0xff, 0);
        let gen = p.gen;
        assert!(p.deadline(0).is_some());
        assert!(p.fire(gen));
        assert!(!p.fire(gen));
        assert_eq!(p.deadline(0), None);
    }

    #[test]
    fn pit_counts_down_and_latches() {
        let mut p = Pit::new(0);
        p.write(0x43, 0x34, 0);
        p.write(0x40, 0, 0);
        p.write(0x40, 0, 0);
        // 10 ms later: 0x10000 - 11932 ticks.
        let now = 10 * MS;
        p.write(0x43, 0x00, now);
        let lo = p.read(0x40, now + 5 * MS) as u16;
        let hi = p.read(0x40, now + 5 * MS) as u16;
        assert_eq!(lo | hi << 8, (0x10000u32 - 11931) as u16);
        // Status read-back: mode 2, LSB/MSB.
        p.write(0x43, 0xe2, now);
        assert_eq!(p.read(0x40, now) & 0x3f, 0x34);
    }

    #[test]
    fn pit_channel_2_gate_and_output() {
        // Linux's `pit_calibrate_tsc`: mode 0 on channel 2, poll OUT.
        let mut p = Pit::new(0);
        p.write(0x43, 0xb0, 0);
        p.write(0x42, 0xff, 0);
        p.write(0x42, 0xff, 0);
        assert!(!p.channels[2].out(MS));
        assert!(p.channels[2].out(60 * MS));
    }

    #[test]
    fn pit_state_round_trips_and_hpet_silences() {
        let mut p = Pit::new(0);
        p.write(0x43, 0x34, 0);
        p.write(0x40, 0x9c, 0);
        p.write(0x40, 0x2e, 0);
        let mut s = p.state();
        let mut q = Pit::new(0);
        q.set_state(&s, 5 * MS);
        assert_eq!(q.channels[0].count, p.channels[0].count);
        assert_eq!(q.channels[0].count_load_time, (5 * MS) as i64);
        assert!(q.deadline(5 * MS).is_some());
        s[72] = PIT_FLAGS_HPET_LEGACY as u8;
        q.set_state(&s, 5 * MS);
        assert_eq!(q.deadline(5 * MS), None);
        assert!(!q.fire(q.gen));
    }
}
