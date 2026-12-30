//! The x86 instruction emulator of `/dev/kvm`, in the spirit of Linux's
//! `arch/x86/kvm/emulate.c`: one guest instruction run on a copy of the
//! vCPU's state, against guest memory.
//!
//! It is what a second-stage fault on memory that is not RAM (MMIO) turns
//! into: the instruction at RIP is decoded and run here, and every access
//! it makes to that memory goes out to whoever owns it (user space through
//! `KVM_EXIT_MMIO`, or a device in the kernel). An instruction may make
//! several such accesses (`movs` from MMIO to MMIO, `push [mmio]`, `xchg`,
//! a 16-byte SSE move in 8-byte pieces, a read across a page): each run of
//! the emulator replays the accesses already done, from a log, and stops at
//! the first one that is not, so the caller can do it and run the
//! instruction again. Its writes to RAM are held back until it finishes, so
//! a run that stops leaves nothing behind.
//!
//! Pure: no `kernel_hal`, guest memory through [`Bus`], so the host tests
//! drive it.

use alloc::vec::Vec;
use core::convert::TryInto;

pub const ES: usize = 0;
pub const CS: usize = 1;
pub const SS: usize = 2;
pub const DS: usize = 3;
pub const FS: usize = 4;
pub const GS: usize = 5;

/// A segment register, cached part included.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Seg {
    pub base: u64,
    pub limit: u32,
    pub sel: u16,
    /// Type (4 bits).
    pub ty: u8,
    /// Code/data (not system).
    pub s: bool,
    pub dpl: u8,
    pub p: bool,
    pub db: bool,
    pub l: bool,
    pub g: bool,
    pub avl: bool,
    pub unusable: bool,
}

/// What the guest's CPUID offers that changes what an instruction does.
#[derive(Debug, Clone, Copy, Default)]
pub struct Features {
    pub movbe: bool,
    pub umip: bool,
    /// MAXPHYADDR: bits above it in a page-table entry are reserved.
    pub maxphyaddr: u8,
    /// IA32_PAT-less page tables reserve nothing more; PKU (CR4.PKE) keys.
    pub pku: bool,
}

/// The vCPU state an instruction reads and writes.
#[derive(Debug, Clone)]
pub struct Cpu {
    /// RAX..R15.
    pub gpr: [u64; 16],
    pub rip: u64,
    pub rflags: u64,
    /// ES CS SS DS FS GS.
    pub seg: [Seg; 6],
    pub tr: Seg,
    pub ldt: Seg,
    /// GDTR / IDTR: base, limit.
    pub gdt: (u64, u16),
    pub idt: (u64, u16),
    pub cr0: u64,
    pub cr2: u64,
    pub cr3: u64,
    pub cr4: u64,
    pub cr8: u64,
    pub efer: u64,
    pub dr: [u64; 4],
    pub dr6: u64,
    pub dr7: u64,
    /// PKRU, for protection keys.
    pub pkru: u32,
    /// The FXSAVE image (legacy half of the XSAVE area): FCW at 0, FSW at
    /// 2, abridged FTW at 4, MXCSR at 24, ST/MM at 32 (16 bytes each), XMM
    /// at 160.
    pub fx: [u8; 512],
    pub feat: Features,
}

impl Default for Cpu {
    fn default() -> Self {
        Cpu {
            gpr: [0; 16],
            rip: 0,
            rflags: 2,
            seg: [Seg::default(); 6],
            tr: Seg::default(),
            ldt: Seg::default(),
            gdt: (0, 0),
            idt: (0, 0),
            cr0: 0,
            cr2: 0,
            cr3: 0,
            cr4: 0,
            cr8: 0,
            efer: 0,
            dr: [0; 4],
            dr6: 0xffff_0ff0,
            dr7: 0x400,
            pkru: 0,
            fx: [0; 512],
            feat: Features {
                maxphyaddr: 52,
                ..Features::default()
            },
        }
    }
}

impl Cpu {
    pub fn cpl(&self) -> u8 {
        if self.cr0 & CR0_PE == 0 {
            0
        } else if self.rflags & FL_VM != 0 {
            3
        } else {
            self.seg[CS].dpl & 3
        }
    }

    fn long_mode(&self) -> bool {
        self.efer & EFER_LMA != 0
    }

    /// 64-bit code.
    pub fn long_code(&self) -> bool {
        self.long_mode() && self.seg[CS].l
    }
}

/// Guest-physical memory.
pub trait Bus {
    /// Read guest RAM; `false` when `gpa` is not RAM (MMIO).
    fn ram_read(&mut self, gpa: u64, buf: &mut [u8]) -> bool;
    /// Write guest RAM; `false` when `gpa` is not RAM (or is read-only).
    fn ram_write(&mut self, gpa: u64, buf: &[u8]) -> bool;
    /// Whether a write at `gpa` goes to RAM (not MMIO, not a read-only
    /// slot).
    fn ram_writable(&mut self, gpa: u64) -> bool {
        let mut b = [0u8; 1];
        self.ram_read(gpa, &mut b)
    }
}

/// One access to memory that is not RAM, at most 8 bytes, inside a page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MmioRec {
    pub gpa: u64,
    pub len: u8,
    pub write: bool,
    /// The data written, or (once done) the data read.
    pub data: u64,
}

/// What the instruction did besides registers and memory.
#[derive(Debug, Clone, Copy, Default)]
pub struct Effects {
    /// Interrupt shadow after it: 1 STI, 2 MOV SS / POP SS.
    pub shadow: u8,
    /// The FXSAVE image changed.
    pub fx: bool,
    /// Debug registers changed.
    pub dr: bool,
    /// Control registers or descriptor tables changed (set all sregs).
    pub sregs: bool,
    /// HLT.
    pub hlt: bool,
    /// A REP string instruction has iterations left (RIP still at it).
    pub rep_more: bool,
    /// The guest was single-stepping: it gets a #DB (DR6.BS) after it.
    pub single_step: bool,
    /// INVLPG of this guest-linear address.
    pub invlpg: Option<u64>,
    /// A control or debug register it read or wrote (for a nested
    /// hypervisor's intercepts): DR?, number, write, how.
    pub ctl: Option<(bool, u8, bool, kernel_hal::hwvirt::CtlKind)>,
}

#[derive(Debug, Clone)]
pub enum Outcome {
    /// Done: the new state, RAM written.
    Done(alloc::boxed::Box<Cpu>, Effects),
    /// This access must be done before the instruction can go on: a write
    /// (data set) or a read (data to fill). Append it, done, to the log and
    /// run the instruction again.
    Mmio(MmioRec),
    /// The instruction raises this exception (CR2 for a #PF); nothing was
    /// changed.
    Exception {
        vector: u8,
        error: Option<u32>,
        cr2: Option<u64>,
    },
    /// A #DB (fault-like: a code breakpoint on the instruction, DR7.GD)
    /// with this DR6; nothing else was changed.
    Debug { dr6: u64, dr7: u64 },
    /// Not an instruction this emulator knows.
    Unhandled,
}

const CR0_PE: u64 = 1;
const CR0_EM: u64 = 1 << 2;
const CR0_TS: u64 = 1 << 3;
const CR0_WP: u64 = 1 << 16;
const CR0_AM: u64 = 1 << 18;
const CR0_PG: u64 = 1 << 31;
const CR4_PSE: u64 = 1 << 4;
const CR4_PAE: u64 = 1 << 5;
const CR4_OSFXSR: u64 = 1 << 9;
const CR4_UMIP: u64 = 1 << 11;
const CR4_LA57: u64 = 1 << 12;
const CR4_SMEP: u64 = 1 << 20;
const CR4_SMAP: u64 = 1 << 21;
const CR4_PKE: u64 = 1 << 22;
const EFER_NXE: u64 = 1 << 11;
const EFER_LMA: u64 = 1 << 10;

pub const FL_CF: u64 = 1;
pub const FL_PF: u64 = 1 << 2;
pub const FL_AF: u64 = 1 << 4;
pub const FL_ZF: u64 = 1 << 6;
pub const FL_SF: u64 = 1 << 7;
pub const FL_TF: u64 = 1 << 8;
pub const FL_IF: u64 = 1 << 9;
pub const FL_DF: u64 = 1 << 10;
pub const FL_OF: u64 = 1 << 11;
const FL_IOPL: u64 = 3 << 12;
const FL_NT: u64 = 1 << 14;
const FL_RF: u64 = 1 << 16;
const FL_VM: u64 = 1 << 17;
const FL_AC: u64 = 1 << 18;
const FL_ID: u64 = 1 << 21;
const FL_ARITH: u64 = FL_CF | FL_PF | FL_AF | FL_ZF | FL_SF | FL_OF;

pub const DE: u8 = 0;
pub const DB: u8 = 1;
pub const UD: u8 = 6;
pub const NM: u8 = 7;
pub const TS_V: u8 = 10;
pub const NP: u8 = 11;
pub const SS_V: u8 = 12;
pub const GP: u8 = 13;
pub const PF: u8 = 14;
pub const MF: u8 = 16;
pub const AC: u8 = 17;

/// The force-emulation prefix of KVM's test mode: `ud2; .ascii "kvm"`.
pub const FEP: [u8; 5] = [0x0f, 0x0b, 0x6b, 0x76, 0x6d];

enum Stop {
    Mmio(MmioRec),
    Exc(u8, Option<u32>, Option<u64>),
    Unhandled,
}

type R<T> = Result<T, Stop>;

fn gp0<T>() -> R<T> {
    Err(Stop::Exc(GP, Some(0), None))
}

fn ud<T>() -> R<T> {
    Err(Stop::Exc(UD, None, None))
}

#[derive(Debug, Clone, Copy)]
enum Opnd {
    Reg(u8),
    /// Segment, offset (already masked to the address size), RIP-relative.
    Mem(usize, u64, bool),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Acc {
    Read,
    Write,
    Fetch,
}

struct E<'a> {
    c: Cpu,
    bus: &'a mut dyn Bus,
    log: &'a [MmioRec],
    li: usize,
    /// RAM writes held back until the instruction finishes.
    held: Vec<(u64, Vec<u8>)>,
    eff: Effects,
    // The instruction.
    code: [u8; 15],
    ncode: usize,
    fetch_fault: Option<u64>,
    pos: usize,
    long: bool,
    osz: u8,
    asz: u8,
    rex: u8,
    lock: bool,
    rep: u8,
    p66: bool,
    segov: Option<usize>,
    /// Accesses are the supervisor's whatever the CPL (descriptor tables).
    implicit_sup: bool,
}

/// Run the instruction at the vCPU's RIP (after `skip` bytes, the
/// force-emulation prefix) once.
pub fn emulate(cpu: &Cpu, bus: &mut dyn Bus, log: &[MmioRec], skip: usize) -> Outcome {
    let mut e = E {
        c: cpu.clone(),
        bus,
        log,
        li: 0,
        held: Vec::new(),
        eff: Effects::default(),
        code: [0; 15],
        ncode: 0,
        fetch_fault: None,
        pos: 0,
        long: cpu.long_code(),
        osz: 4,
        asz: 4,
        rex: 0,
        lock: false,
        rep: 0,
        p66: false,
        segov: None,
        implicit_sup: false,
    };
    let tf = cpu.rflags & FL_TF != 0;
    let r = e
        .fetch_code(skip)
        .and_then(|()| e.code_breakpoint())
        .and_then(|()| e.step());
    match r {
        Ok(()) => {
            if e.li != e.log.len() {
                // The replay went another way than the run that logged it.
                return Outcome::Unhandled;
            }
            for (gpa, data) in core::mem::take(&mut e.held) {
                if !e.bus.ram_write(gpa, &data) {
                    return Outcome::Unhandled;
                }
            }
            if !e.eff.rep_more {
                e.c.rflags &= !FL_RF;
            }
            e.eff.single_step = tf && !e.eff.rep_more;
            Outcome::Done(alloc::boxed::Box::new(e.c), e.eff)
        }
        Err(Stop::Mmio(m)) => Outcome::Mmio(m),
        Err(Stop::Exc(DB, None, None)) if e.eff.dr => Outcome::Debug {
            dr6: e.c.dr6,
            dr7: e.c.dr7,
        },
        Err(Stop::Exc(vector, error, cr2)) => Outcome::Exception { vector, error, cr2 },
        Err(Stop::Unhandled) => Outcome::Unhandled,
    }
}

/// Whether the bytes at the guest's RIP start with the force-emulation
/// prefix.
pub fn is_fep(code: &[u8]) -> bool {
    code.len() >= 5 && code[..5] == FEP
}

fn mask(size: u8) -> u64 {
    if size >= 8 {
        u64::MAX
    } else {
        (1u64 << (8 * size as u32)) - 1
    }
}

fn sext(v: u64, size: u8) -> u64 {
    match size {
        1 => v as u8 as i8 as i64 as u64,
        2 => v as u16 as i16 as i64 as u64,
        4 => v as u32 as i32 as i64 as u64,
        _ => v,
    }
}

fn canonical(lin: u64, la57: bool) -> bool {
    let bits = if la57 { 57 } else { 48 };
    let s = 64 - bits;
    ((lin << s) as i64 >> s) as u64 == lin
}

fn parity(v: u64) -> bool {
    (v as u8).count_ones().is_multiple_of(2)
}

impl E<'_> {
    /// An enabled execute breakpoint (DR0-3, R/W 00) on the instruction
    /// about to run, RF clear: a fault-like #DB before it (KVM's
    /// `kvm_vcpu_check_code_breakpoint`).
    #[allow(clippy::needless_range_loop)]
    fn code_breakpoint(&mut self) -> R<()> {
        if self.c.rflags & FL_RF != 0 {
            return Ok(());
        }
        let base = if self.long { 0 } else { self.c.seg[CS].base };
        let lin = self.lin_wrap(base.wrapping_add(self.c.rip));
        let dr7 = self.c.dr7;
        let mut hit = 0u64;
        for n in 0..4 {
            let enabled = (dr7 >> (2 * n)) & 3 != 0;
            let rw = (dr7 >> (16 + 4 * n)) & 3;
            if enabled && rw == 0 && self.c.dr[n] == lin {
                hit |= 1 << n;
            }
        }
        if hit == 0 {
            return Ok(());
        }
        self.c.dr6 = (self.c.dr6 & !0xf) | hit | 0xffff_0ff0;
        self.eff.dr = true;
        Err(Stop::Exc(DB, None, None))
    }

    // ----- fetching -----

    fn fetch_code(&mut self, skip: usize) -> R<()> {
        let base = if self.long { 0 } else { self.c.seg[CS].base };
        let start = base.wrapping_add(self.c.rip);
        let mut buf = [0u8; 20];
        let want = (skip + 15).min(20);
        let mut done = 0;
        while done < want {
            let lin = self.lin_wrap(start.wrapping_add(done as u64));
            let n = (4096 - (lin as usize & 4095)).min(want - done);
            match self.translate(lin, Acc::Fetch) {
                Ok(gpa) => {
                    if !self.bus.ram_read(gpa, &mut buf[done..done + n]) {
                        break;
                    }
                }
                Err(_) => break,
            }
            done += n;
        }
        if done < want {
            self.fetch_fault = Some(self.lin_wrap(start.wrapping_add(done as u64)));
        }
        if done < skip {
            return Err(Stop::Unhandled);
        }
        let n = (done - skip).min(15);
        self.code[..n].copy_from_slice(&buf[skip..skip + n]);
        self.ncode = n;
        self.c.rip = self.c.rip.wrapping_add(skip as u64);
        Ok(())
    }

    fn lin_wrap(&self, lin: u64) -> u64 {
        if self.c.long_mode() {
            lin
        } else {
            lin & 0xffff_ffff
        }
    }

    fn byte(&mut self) -> R<u8> {
        if self.pos >= 15 {
            return gp0();
        }
        if self.pos >= self.ncode {
            return match self.fetch_fault {
                Some(lin) => {
                    let acc = Acc::Fetch;
                    // The walk again, now for its error code.
                    self.translate(lin, acc)?;
                    Err(Stop::Unhandled)
                }
                None => Err(Stop::Unhandled),
            };
        }
        let b = self.code[self.pos];
        self.pos += 1;
        Ok(b)
    }

    fn imm(&mut self, size: u8) -> R<u64> {
        let mut v = 0u64;
        for k in 0..size {
            v |= (self.byte()? as u64) << (8 * k);
        }
        Ok(v)
    }

    /// An immediate of the operand size, sign-extended (imm32 at 8 bytes).
    fn imm_z(&mut self, size: u8) -> R<u64> {
        let n = size.min(4);
        Ok(sext(self.imm(n)?, n) & mask(size))
    }

    fn imm8s(&mut self) -> R<u64> {
        Ok(sext(self.imm(1)?, 1))
    }

    fn next_rip(&self) -> u64 {
        self.ip_wrap(self.c.rip.wrapping_add(self.pos as u64))
    }

    fn ip_wrap(&self, v: u64) -> u64 {
        if self.long {
            v
        } else if self.c.seg[CS].db {
            v & 0xffff_ffff
        } else {
            v & 0xffff
        }
    }

    // ----- registers -----

    fn reg(&self, n: u8, size: u8) -> u64 {
        if size == 1 && self.rex == 0 && (4..8).contains(&n) {
            return (self.c.gpr[(n - 4) as usize] >> 8) & 0xff;
        }
        self.c.gpr[n as usize] & mask(size)
    }

    fn set_reg(&mut self, n: u8, size: u8, v: u64) {
        if size == 1 && self.rex == 0 && (4..8).contains(&n) {
            let r = &mut self.c.gpr[(n - 4) as usize];
            *r = (*r & !0xff00) | ((v & 0xff) << 8);
            return;
        }
        let r = &mut self.c.gpr[n as usize];
        *r = match size {
            1 => (*r & !0xff) | (v & 0xff),
            2 => (*r & !0xffff) | (v & 0xffff),
            4 => v & 0xffff_ffff,
            _ => v,
        };
    }

    fn areg(&self, n: usize) -> u64 {
        self.c.gpr[n] & mask(self.asz)
    }

    fn set_areg(&mut self, n: usize, v: u64) {
        let m = mask(self.asz);
        self.c.gpr[n] = (self.c.gpr[n] & !m) | (v & m);
    }

    // ----- decoding -----

    fn prefixes(&mut self) -> R<u8> {
        let mut opsz = false;
        let mut adsz = false;
        loop {
            let b = self.byte()?;
            match b {
                0x66 => {
                    opsz = true;
                    self.p66 = true;
                }
                0x67 => adsz = true,
                0xf0 => self.lock = true,
                0xf2 | 0xf3 => self.rep = b,
                0x26 => self.segov = Some(ES),
                0x2e => self.segov = Some(CS),
                0x36 => self.segov = Some(SS),
                0x3e => self.segov = Some(DS),
                0x64 => self.segov = Some(FS),
                0x65 => self.segov = Some(GS),
                0x40..=0x4f if self.long => {
                    self.rex = b;
                    let n = self.byte()?;
                    if (0x40..=0x4f).contains(&n) {
                        // Only the last REX counts.
                        self.pos -= 1;
                        continue;
                    }
                    if matches!(
                        n,
                        0x66 | 0x67 | 0xf0 | 0xf2 | 0xf3 | 0x26 | 0x2e | 0x36 | 0x3e | 0x64 | 0x65
                    ) {
                        // A legacy prefix after REX: the REX is ignored.
                        self.rex = 0;
                        self.pos -= 1;
                        continue;
                    }
                    self.set_sizes(opsz, adsz);
                    return Ok(n);
                }
                _ => {
                    self.set_sizes(opsz, adsz);
                    return Ok(b);
                }
            }
        }
    }

    fn set_sizes(&mut self, opsz: bool, adsz: bool) {
        if self.long {
            self.osz = if self.rex & 8 != 0 {
                8
            } else if opsz {
                2
            } else {
                4
            };
            self.asz = if adsz { 4 } else { 8 };
        } else {
            let d = self.c.seg[CS].db;
            self.osz = if d != opsz { 4 } else { 2 };
            self.asz = if d != adsz { 4 } else { 2 };
        }
    }

    fn rex_r(&self) -> u8 {
        (self.rex & 4) << 1
    }

    fn rex_b(&self) -> u8 {
        (self.rex & 1) << 3
    }

    /// ModRM (and SIB, displacement): the reg field (with REX.R) and the
    /// r/m operand.
    fn modrm(&mut self) -> R<(u8, Opnd)> {
        let m = self.byte()?;
        let (md, reg, rm) = (m >> 6, (m >> 3) & 7, m & 7);
        let reg = reg | self.rex_r();
        if md == 3 {
            return Ok((reg, Opnd::Reg(rm | self.rex_b())));
        }
        let mut seg = DS;
        let mut riprel = false;
        let off = if self.asz == 2 {
            let g = |n: usize, e: &Self| e.c.gpr[n] & 0xffff;
            let (b, bp) = match rm {
                0 => (g(3, self) + g(6, self), false),
                1 => (g(3, self) + g(7, self), false),
                2 => (g(5, self) + g(6, self), true),
                3 => (g(5, self) + g(7, self), true),
                4 => (g(6, self), false),
                5 => (g(7, self), false),
                6 => (g(5, self), true),
                _ => (g(3, self), false),
            };
            let disp = match (md, rm) {
                (0, 6) => {
                    let d = self.imm(2)?;
                    return Ok((reg, Opnd::Mem(self.segov.unwrap_or(DS), d & 0xffff, false)));
                }
                (0, _) => 0,
                (1, _) => self.imm8s()?,
                _ => sext(self.imm(2)?, 2),
            };
            if bp {
                seg = SS;
            }
            b.wrapping_add(disp) & 0xffff
        } else {
            let mut base: Option<u8> = Some(rm | self.rex_b());
            let mut index: Option<(u8, u8)> = None;
            if rm == 4 {
                let sib = self.byte()?;
                let (sc, ix, bs) = (sib >> 6, ((sib >> 3) & 7) | ((self.rex & 2) << 2), sib & 7);
                if ix != 4 {
                    index = Some((ix, sc));
                }
                base = Some(bs | self.rex_b());
                if bs == 5 && md == 0 {
                    base = None;
                }
            } else if rm == 5 && md == 0 {
                base = None;
                riprel = self.long;
            }
            let disp = match md {
                0 if base.is_none() => sext(self.imm(4)?, 4),
                0 => 0,
                1 => self.imm8s()?,
                _ => sext(self.imm(4)?, 4),
            };
            let mut a = disp;
            if let Some(b) = base {
                if b == 4 || b == 5 {
                    seg = SS;
                }
                a = a.wrapping_add(self.c.gpr[b as usize]);
            }
            if let Some((ix, sc)) = index {
                a = a.wrapping_add(self.c.gpr[ix as usize] << sc);
            }
            a & mask(self.asz)
        };
        Ok((reg, Opnd::Mem(self.segov.unwrap_or(seg), off, riprel)))
    }

    // ----- memory -----

    fn la57(&self) -> bool {
        self.c.cr4 & CR4_LA57 != 0
    }

    /// Guest-linear address of `seg:off` for `size` bytes.
    fn linear(&self, seg: usize, off: u64, size: u64, write: bool) -> R<u64> {
        let s = &self.c.seg[seg];
        if self.long {
            let base = if seg == FS || seg == GS { s.base } else { 0 };
            let lin = base.wrapping_add(off);
            if !canonical(lin, self.la57()) {
                let v = if seg == SS { SS_V } else { GP };
                return Err(Stop::Exc(v, Some(0), None));
            }
            return Ok(lin);
        }
        if self.c.cr0 & CR0_PE != 0 && self.c.rflags & FL_VM == 0 {
            let fault = || {
                let v = if seg == SS { SS_V } else { GP };
                Err(Stop::Exc(v, Some(0), None))
            };
            if s.unusable || (seg != CS && seg != SS && s.sel & !3 == 0 && !s.p) {
                return fault();
            }
            // Code segments are not writable; data ones need W.
            if write && (s.ty & 8 != 0 || s.ty & 2 == 0) {
                return fault();
            }
            let last = off.wrapping_add(size.max(1) - 1);
            let expand_down = s.ty & 8 == 0 && s.ty & 4 != 0;
            let limit = s.limit as u64;
            if expand_down {
                let top = if s.db { 0xffff_ffff } else { 0xffff };
                if off <= limit || last > top {
                    return fault();
                }
            } else if last > limit || last < off && size > 0 {
                return fault();
            }
        }
        Ok(s.base.wrapping_add(off) & 0xffff_ffff)
    }

    #[allow(clippy::needless_range_loop)]
    fn translate(&mut self, lin: u64, acc: Acc) -> R<u64> {
        let user = self.c.cpl() == 3 && !self.implicit_sup;
        if self.c.cr0 & CR0_PG == 0 {
            return Ok(lin
                & if self.c.long_mode() {
                    u64::MAX
                } else {
                    0xffff_ffff
                });
        }
        let write = acc == Acc::Write;
        let fetch = acc == Acc::Fetch;
        let pf = |e: &Self, present: bool, rsvd: bool, pk: bool| {
            let mut err = 0u32;
            if present {
                err |= 1;
            }
            if write {
                err |= 2;
            }
            if user {
                err |= 4;
            }
            if rsvd {
                err |= 8;
            }
            if fetch && (e.c.efer & EFER_NXE != 0 || e.c.cr4 & CR4_SMEP != 0) {
                err |= 16;
            }
            if pk {
                err |= 32;
            }
            Err(Stop::Exc(PF, Some(err), Some(lin)))
        };
        let nxe = self.c.efer & EFER_NXE != 0;
        let mpa = self.c.feat.maxphyaddr.clamp(32, 52) as u32;
        let phys_rsvd = if mpa >= 52 {
            0
        } else {
            ((1u64 << 52) - 1) & !((1u64 << mpa) - 1)
        };
        // (gpa of entry, entry, entry size)
        let mut walked: [(u64, u64, u8); 5] = [(0, 0, 0); 5];
        let mut nw = 0usize;
        let mut all_user = true;
        let mut all_write = true;
        let mut nx = false;
        let gpa;
        let pae64 = self.c.cr4 & CR4_PAE != 0;
        if pae64 {
            let long = self.c.long_mode();
            let levels: u32 = if long {
                if self.la57() {
                    5
                } else {
                    4
                }
            } else {
                3
            };
            let mut table = if long {
                self.c.cr3 & 0x000f_ffff_ffff_f000
            } else {
                self.c.cr3 & 0xffff_ffe0
            };
            let mut level = levels;
            loop {
                let shift = 12 + 9 * (level - 1);
                let idx = if !long && level == 3 {
                    (lin >> 30) & 3
                } else {
                    (lin >> shift) & 0x1ff
                };
                let at = table + idx * 8;
                let mut b = [0u8; 8];
                if !self.bus.ram_read(at, &mut b) {
                    return Err(Stop::Unhandled);
                }
                let e = u64::from_le_bytes(b);
                if e & 1 == 0 {
                    return pf(self, false, false, false);
                }
                let pdpte32 = !long && level == 3;
                let mut rsvd = e & phys_rsvd != 0;
                if !nxe && e & (1 << 63) != 0 {
                    rsvd = true;
                }
                if pdpte32 && e & 0x1e6 != 0 {
                    rsvd = true;
                }
                let large = !pdpte32 && (level == 2 || level == 3) && e & 0x80 != 0;
                if !pdpte32 && (level == 4 || level == 5) && e & 0x80 != 0 {
                    rsvd = true;
                }
                if large {
                    let lo = (1u64 << shift) - 1;
                    if e & lo & !0x1fff & 0x000f_ffff_ffff_f000 != 0 {
                        rsvd = true;
                    }
                }
                if rsvd {
                    return pf(self, true, true, false);
                }
                if !pdpte32 {
                    all_user &= e & 4 != 0;
                    all_write &= e & 2 != 0;
                    nx |= nxe && e & (1 << 63) != 0;
                    walked[nw] = (at, e, 8);
                    nw += 1;
                }
                if level == 1 || large {
                    let size = 1u64 << shift;
                    let addr = if large {
                        e & 0x000f_ffff_ffff_f000 & !(size - 1) & !0x1000
                    } else {
                        e & 0x000f_ffff_ffff_f000
                    };
                    gpa = (addr & !(size - 1)) | (lin & (size - 1));
                    break;
                }
                table = e & 0x000f_ffff_ffff_f000;
                level -= 1;
            }
        } else {
            let lin32 = lin & 0xffff_ffff;
            let at = (self.c.cr3 & 0xffff_f000) + ((lin32 >> 22) & 0x3ff) * 4;
            let mut b = [0u8; 4];
            if !self.bus.ram_read(at, &mut b) {
                return Err(Stop::Unhandled);
            }
            let pde = u32::from_le_bytes(b) as u64;
            if pde & 1 == 0 {
                return pf(self, false, false, false);
            }
            all_user &= pde & 4 != 0;
            all_write &= pde & 2 != 0;
            walked[nw] = (at, pde, 4);
            nw += 1;
            if pde & 0x80 != 0 && self.c.cr4 & CR4_PSE != 0 {
                let hi = ((pde >> 13) & 0xff) << 32;
                gpa = hi | (pde & 0xffc0_0000) | (lin32 & 0x3f_ffff);
            } else {
                let at = (pde & 0xffff_f000) + ((lin32 >> 12) & 0x3ff) * 4;
                if !self.bus.ram_read(at, &mut b) {
                    return Err(Stop::Unhandled);
                }
                let pte = u32::from_le_bytes(b) as u64;
                if pte & 1 == 0 {
                    return pf(self, false, false, false);
                }
                all_user &= pte & 4 != 0;
                all_write &= pte & 2 != 0;
                walked[nw] = (at, pte, 4);
                nw += 1;
                gpa = (pte & 0xffff_f000) | (lin32 & 0xfff);
            }
        }
        // Permissions.
        let wp = self.c.cr0 & CR0_WP != 0;
        if user {
            if !all_user || (write && !all_write) || (fetch && nx) {
                return pf(self, true, false, false);
            }
        } else {
            if write && !all_write && wp {
                return pf(self, true, false, false);
            }
            if fetch && nx {
                return pf(self, true, false, false);
            }
            if all_user {
                if fetch && self.c.cr4 & CR4_SMEP != 0 {
                    return pf(self, true, false, false);
                }
                let ac = self.c.rflags & FL_AC != 0 && !self.implicit_sup;
                if !fetch && self.c.cr4 & CR4_SMAP != 0 && (!ac || self.implicit_sup) {
                    return pf(self, true, false, false);
                }
            }
        }
        // Protection keys (data accesses to user pages, 4/5-level paging).
        if !fetch && all_user && self.c.long_mode() && self.c.cr4 & CR4_PKE != 0 && nw > 0 {
            let leaf = walked[nw - 1].1;
            let key = ((leaf >> 59) & 0xf) as u32;
            let ad = (self.c.pkru >> (2 * key)) & 1 != 0;
            let wd = (self.c.pkru >> (2 * key + 1)) & 1 != 0;
            if ad || (write && wd && (user || wp)) {
                return pf(self, true, false, true);
            }
        }
        // Accessed (and, for a write, dirty on the leaf).
        for k in 0..nw {
            let (at, e, sz) = walked[k];
            let mut ne = e | 0x20;
            if k == nw - 1 && write {
                ne |= 0x40;
            }
            if ne != e {
                if sz == 8 {
                    self.bus.ram_write(at, &ne.to_le_bytes());
                } else {
                    self.bus.ram_write(at, &(ne as u32).to_le_bytes());
                }
            }
        }
        Ok(gpa)
    }

    fn check_align(&self, lin: u64, size: u64) -> R<()> {
        if size > 1
            && self.c.cr0 & CR0_AM != 0
            && self.c.rflags & FL_AC != 0
            && self.c.cpl() == 3
            && lin & (size.min(8) - 1) != 0
        {
            return Err(Stop::Exc(AC, Some(0), None));
        }
        Ok(())
    }

    /// The pieces (gpa, length) of `size` bytes at guest-linear `lin`.
    fn pieces(&mut self, lin: u64, size: usize, acc: Acc) -> R<[(u64, usize); 2]> {
        let first = (4096 - (lin as usize & 4095)).min(size);
        let a = self.translate(lin, acc)?;
        let mut p = [(a, first), (0, 0)];
        if first < size {
            let b = self.translate(self.lin_wrap(lin.wrapping_add(first as u64)), acc)?;
            p[1] = (b, size - first);
        }
        Ok(p)
    }

    fn mmio(&mut self, gpa: u64, buf: &mut [u8], write: bool) -> R<()> {
        let mut done = 0;
        while done < buf.len() {
            let n = (buf.len() - done).min(8);
            let mut d = [0u8; 8];
            d[..n].copy_from_slice(&buf[done..done + n]);
            let data = u64::from_le_bytes(d);
            let rec = MmioRec {
                gpa: gpa + done as u64,
                len: n as u8,
                write,
                data: if write { data } else { 0 },
            };
            match self.log.get(self.li) {
                Some(l) if l.gpa == rec.gpa && l.len == rec.len && l.write == write => {
                    if !write {
                        buf[done..done + n].copy_from_slice(&l.data.to_le_bytes()[..n]);
                    }
                    self.li += 1;
                }
                Some(_) => return Err(Stop::Unhandled),
                None => return Err(Stop::Mmio(rec)),
            }
            done += n;
        }
        Ok(())
    }

    fn phys_read(&mut self, gpa: u64, buf: &mut [u8]) -> R<()> {
        if self.bus.ram_read(gpa, buf) {
            // What this instruction already wrote there.
            for (at, d) in &self.held {
                for (k, b) in buf.iter_mut().enumerate() {
                    let x = gpa + k as u64;
                    if x >= *at && x < at + d.len() as u64 {
                        *b = d[(x - at) as usize];
                    }
                }
            }
            return Ok(());
        }
        self.mmio(gpa, buf, false)
    }

    fn phys_write(&mut self, gpa: u64, buf: &[u8]) -> R<()> {
        if self.bus.ram_writable(gpa) {
            self.held.push((gpa, buf.to_vec()));
            return Ok(());
        }
        let mut b = buf.to_vec();
        self.mmio(gpa, &mut b, true)
    }

    fn read_lin(&mut self, lin: u64, buf: &mut [u8]) -> R<()> {
        let p = self.pieces(lin, buf.len(), Acc::Read)?;
        let (a, b) = buf.split_at_mut(p[0].1);
        self.phys_read(p[0].0, a)?;
        if p[1].1 > 0 {
            self.phys_read(p[1].0, b)?;
        }
        Ok(())
    }

    fn write_lin(&mut self, lin: u64, buf: &[u8]) -> R<()> {
        let p = self.pieces(lin, buf.len(), Acc::Write)?;
        self.phys_write(p[0].0, &buf[..p[0].1])?;
        if p[1].1 > 0 {
            self.phys_write(p[1].0, &buf[p[0].1..])?;
        }
        Ok(())
    }

    fn mem_lin(&self, o: Opnd, size: u64, write: bool) -> R<u64> {
        let Opnd::Mem(seg, off, riprel) = o else {
            return Err(Stop::Unhandled);
        };
        let off = if riprel {
            off.wrapping_add(self.next_rip()) & mask(self.asz)
        } else {
            off
        };
        self.linear(seg, off, size, write)
    }

    fn read_mem(&mut self, o: Opnd, buf: &mut [u8]) -> R<()> {
        let lin = self.mem_lin(o, buf.len() as u64, false)?;
        self.check_align(lin, buf.len() as u64)?;
        self.read_lin(lin, buf)
    }

    fn write_mem(&mut self, o: Opnd, buf: &[u8]) -> R<()> {
        let lin = self.mem_lin(o, buf.len() as u64, true)?;
        self.check_align(lin, buf.len() as u64)?;
        self.write_lin(lin, buf)
    }

    fn get(&mut self, o: Opnd, size: u8) -> R<u64> {
        match o {
            Opnd::Reg(n) => Ok(self.reg(n, size)),
            Opnd::Mem(..) => {
                let mut b = [0u8; 8];
                self.read_mem(o, &mut b[..size as usize])?;
                Ok(u64::from_le_bytes(b))
            }
        }
    }

    fn put(&mut self, o: Opnd, size: u8, v: u64) -> R<()> {
        match o {
            Opnd::Reg(n) => {
                self.set_reg(n, size, v);
                Ok(())
            }
            Opnd::Mem(..) => self.write_mem(o, &v.to_le_bytes()[..size as usize]),
        }
    }

    /// For a read-modify-write: a write to a page that cannot be written
    /// faults before the read is done.
    fn check_writable(&mut self, o: Opnd, size: u8) -> R<()> {
        if let Opnd::Mem(..) = o {
            let lin = self.mem_lin(o, size as u64, true)?;
            self.pieces(lin, size as usize, Acc::Write)?;
        }
        Ok(())
    }

    fn mem_offset(&self, o: Opnd) -> u64 {
        match o {
            Opnd::Mem(_, off, riprel) => {
                if riprel {
                    off.wrapping_add(self.next_rip()) & mask(self.asz)
                } else {
                    off
                }
            }
            Opnd::Reg(_) => 0,
        }
    }

    // ----- stack -----

    fn ssize(&self) -> u8 {
        if self.long {
            8
        } else if self.c.seg[SS].db {
            4
        } else {
            2
        }
    }

    fn sp_mask(&self) -> u64 {
        mask(self.ssize())
    }

    fn push(&mut self, v: u64, size: u8) -> R<()> {
        let m = self.sp_mask();
        let sp = self.c.gpr[4].wrapping_sub(size as u64) & m;
        let lin = self.linear(SS, sp, size as u64, true)?;
        self.check_align(lin, size as u64)?;
        self.write_lin(lin, &v.to_le_bytes()[..size as usize])?;
        self.c.gpr[4] = (self.c.gpr[4] & !m) | sp;
        Ok(())
    }

    fn pop(&mut self, size: u8) -> R<u64> {
        let m = self.sp_mask();
        let sp = self.c.gpr[4] & m;
        let lin = self.linear(SS, sp, size as u64, false)?;
        self.check_align(lin, size as u64)?;
        let mut b = [0u8; 8];
        self.read_lin(lin, &mut b[..size as usize])?;
        self.c.gpr[4] = (self.c.gpr[4] & !m) | (sp.wrapping_add(size as u64) & m);
        Ok(u64::from_le_bytes(b))
    }

    /// Operand size of PUSH/POP: 64 (or 16) in 64-bit code.
    fn stack_osz(&self) -> u8 {
        if self.long {
            if self.p66 {
                2
            } else {
                8
            }
        } else {
            self.osz
        }
    }

    // ----- flags -----

    fn set_flags(&mut self, f: u64) {
        self.c.rflags = (self.c.rflags & !FL_ARITH) | (f & FL_ARITH);
    }

    fn szp(r: u64, size: u8) -> u64 {
        let r = r & mask(size);
        let mut f = 0;
        if r == 0 {
            f |= FL_ZF;
        }
        if r >> (8 * size as u32 - 1) & 1 != 0 {
            f |= FL_SF;
        }
        if parity(r) {
            f |= FL_PF;
        }
        f
    }

    /// The eight ALU operations of opcodes 00-3F (add or adc sbb and sub
    /// xor cmp): result and flags.
    fn alu(&mut self, op: u8, a: u64, b: u64, size: u8) -> u64 {
        let m = mask(size);
        let sign = 1u64 << (8 * size as u32 - 1);
        let (a, b) = (a & m, b & m);
        let cin = self.c.rflags & FL_CF;
        let (r, cf, of, af) = match op {
            0 | 2 => {
                let c = if op == 2 { cin } else { 0 };
                let full = a as u128 + b as u128 + c as u128;
                let r = full as u64 & m;
                (
                    r,
                    full > m as u128,
                    (!(a ^ b) & (a ^ r) & sign) != 0,
                    (a ^ b ^ r) & 0x10 != 0,
                )
            }
            3 | 5 | 7 => {
                let c = if op == 3 { cin } else { 0 };
                let r = a.wrapping_sub(b).wrapping_sub(c) & m;
                (
                    r,
                    (a as u128) < b as u128 + c as u128,
                    ((a ^ b) & (a ^ r) & sign) != 0,
                    (a ^ b ^ r) & 0x10 != 0,
                )
            }
            1 => (a | b, false, false, false),
            4 => (a & b, false, false, false),
            _ => (a ^ b, false, false, false),
        };
        let mut f = Self::szp(r, size);
        if cf {
            f |= FL_CF;
        }
        if of {
            f |= FL_OF;
        }
        if af {
            f |= FL_AF;
        }
        self.set_flags(f);
        r
    }

    fn cond(&self, cc: u8) -> bool {
        let f = self.c.rflags;
        let cf = f & FL_CF != 0;
        let zf = f & FL_ZF != 0;
        let sf = f & FL_SF != 0;
        let of = f & FL_OF != 0;
        let pf = f & FL_PF != 0;
        let r = match cc >> 1 {
            0 => of,
            1 => cf,
            2 => zf,
            3 => cf || zf,
            4 => sf,
            5 => pf,
            6 => sf != of,
            _ => zf || sf != of,
        };
        r != (cc & 1 != 0)
    }

    fn shift(&mut self, kind: u8, v: u64, cnt: u64, size: u8) -> u64 {
        let bits = 8 * size as u32;
        let m = mask(size);
        let v = v & m;
        let cnt = (cnt & if size == 8 { 63 } else { 31 }) as u32;
        if cnt == 0 {
            return v;
        }
        let sign = |x: u64| (x >> (bits - 1)) & 1 != 0;
        let cf0 = self.c.rflags & FL_CF != 0;
        let mut f = self.c.rflags & FL_ARITH;
        let (r, cf, of);
        match kind {
            0 | 1 => {
                // rol / ror: count modulo the width.
                let n = cnt % bits;
                let r_ = if kind == 0 {
                    if n == 0 {
                        v
                    } else {
                        ((v << n) | (v >> (bits - n))) & m
                    }
                } else if n == 0 {
                    v
                } else {
                    ((v >> n) | (v << (bits - n))) & m
                };
                r = r_;
                if kind == 0 {
                    cf = r & 1 != 0;
                    of = sign(r) != cf;
                } else {
                    cf = sign(r);
                    of = sign(r) != ((r >> (bits - 2)) & 1 != 0);
                }
                f &= !(FL_CF | FL_OF);
                if cf {
                    f |= FL_CF;
                }
                if of {
                    f |= FL_OF;
                }
                self.set_flags(f);
                return r;
            }
            2 | 3 => {
                // rcl / rcr through CF: count modulo width + 1.
                let n = cnt % (bits + 1);
                let mut x = v as u128 | if cf0 { 1u128 << bits } else { 0 };
                let w = bits + 1;
                let wm = (1u128 << w) - 1;
                if n != 0 {
                    x = if kind == 2 {
                        ((x << n) | (x >> (w - n))) & wm
                    } else {
                        ((x >> n) | (x << (w - n))) & wm
                    };
                }
                r = x as u64 & m;
                cf = (x >> bits) & 1 != 0;
                of = if kind == 2 {
                    sign(r) != cf
                } else {
                    sign(r) != ((r >> (bits - 2)) & 1 != 0)
                };
                f &= !(FL_CF | FL_OF);
                if cf {
                    f |= FL_CF;
                }
                if of {
                    f |= FL_OF;
                }
                self.set_flags(f);
                return r;
            }
            4 | 6 => {
                r = if cnt >= 64 { 0 } else { (v << cnt) & m };
                cf = cnt <= bits && (v >> (bits - cnt)) & 1 != 0;
                of = sign(r) != cf;
            }
            5 => {
                r = if cnt >= 64 { 0 } else { v >> cnt };
                cf = (v >> (cnt - 1)) & 1 != 0;
                of = sign(v);
            }
            _ => {
                let sv = sext(v, size) as i64;
                r = (sv >> cnt.min(63)) as u64 & m;
                cf = (sv >> (cnt - 1).min(63)) & 1 != 0;
                of = false;
            }
        }
        let mut f = Self::szp(r, size);
        if cf {
            f |= FL_CF;
        }
        if of {
            f |= FL_OF;
        }
        self.set_flags(f);
        r
    }

    // ----- segments -----

    fn read_desc(&mut self, sel: u16) -> R<(u64, u64, u64)> {
        // (gpa-free) linear address of the descriptor, low and high words.
        let (base, limit) = if sel & 4 != 0 {
            (self.c.ldt.base, self.c.ldt.limit as u64)
        } else {
            (self.c.gdt.0, self.c.gdt.1 as u64)
        };
        let idx = (sel & !7) as u64;
        if idx + 7 > limit {
            return Err(Stop::Exc(GP, Some((sel & !3) as u32), None));
        }
        let lin = base.wrapping_add(idx);
        let mut b = [0u8; 8];
        self.implicit_sup = true;
        let r = self.read_lin(lin, &mut b);
        self.implicit_sup = false;
        r?;
        let lo = u64::from_le_bytes(b);
        Ok((lin, lo, 0))
    }

    fn desc_to_seg(sel: u16, d: u64, hi: u64) -> Seg {
        let mut limit = ((d & 0xffff) | ((d >> 32) & 0xf_0000)) as u32;
        let g = (d >> 55) & 1 != 0;
        if g {
            limit = (limit << 12) | 0xfff;
        }
        let base = ((d >> 16) & 0xff_ffff) | (((d >> 56) & 0xff) << 24) | (hi << 32);
        Seg {
            base,
            limit,
            sel,
            ty: ((d >> 40) & 0xf) as u8,
            s: (d >> 44) & 1 != 0,
            dpl: ((d >> 45) & 3) as u8,
            p: (d >> 47) & 1 != 0,
            avl: (d >> 52) & 1 != 0,
            l: (d >> 53) & 1 != 0,
            db: (d >> 54) & 1 != 0,
            g,
            unusable: false,
        }
    }

    /// Load a data/stack segment register from `sel` (MOV/POP to a segment
    /// register), as protected mode checks it.
    fn load_seg(&mut self, seg: usize, sel: u16) -> R<()> {
        if self.c.cr0 & CR0_PE == 0 || self.c.rflags & FL_VM != 0 {
            let s = &mut self.c.seg[seg];
            s.sel = sel;
            s.base = (sel as u64) << 4;
            if self.c.rflags & FL_VM != 0 {
                s.limit = 0xffff;
                s.ty = 3;
                s.s = true;
                s.p = true;
                s.dpl = 3;
                s.db = false;
                s.g = false;
            }
            s.unusable = false;
            return Ok(());
        }
        let cpl = self.c.cpl();
        let rpl = (sel & 3) as u8;
        let err = Some((sel & !3) as u32);
        if sel & !3 == 0 {
            // A null selector: SS only in 64-bit mode at CPL < 3 with
            // RPL == CPL.
            if seg == SS && (!self.long || cpl == 3 || rpl != cpl) {
                return Err(Stop::Exc(GP, Some(0), None));
            }
            let s = &mut self.c.seg[seg];
            *s = Seg {
                sel,
                unusable: true,
                dpl: if seg == SS { cpl } else { 0 },
                db: seg == SS && self.long,
                ..Seg::default()
            };
            return Ok(());
        }
        let (lin, d, _) = self.read_desc(sel)?;
        let mut hi = 0;
        let _ = &mut hi;
        let mut s = Self::desc_to_seg(sel, d, hi);
        let code = s.ty & 8 != 0;
        let readable = s.ty & 2 != 0;
        if !s.s {
            return Err(Stop::Exc(GP, err, None));
        }
        if seg == SS {
            if code || !readable || rpl != cpl || s.dpl != cpl {
                return Err(Stop::Exc(GP, err, None));
            }
            if !s.p {
                return Err(Stop::Exc(SS_V, err, None));
            }
        } else {
            if code && !readable {
                return Err(Stop::Exc(GP, err, None));
            }
            let conforming = code && s.ty & 4 != 0;
            if !conforming && (rpl > s.dpl || cpl > s.dpl) {
                return Err(Stop::Exc(GP, err, None));
            }
            if !s.p {
                return Err(Stop::Exc(NP, err, None));
            }
        }
        // Accessed.
        if s.ty & 1 == 0 {
            s.ty |= 1;
            let nd = d | (1 << 40);
            self.implicit_sup = true;
            let r = self.write_lin(lin, &nd.to_le_bytes());
            self.implicit_sup = false;
            r?;
        }
        self.c.seg[seg] = s;
        if seg == SS {
            self.eff.shadow = 2;
        }
        Ok(())
    }

    // ----- SSE / MMX -----

    fn sse_check(&self) -> R<()> {
        if self.c.cr0 & CR0_EM != 0 || self.c.cr4 & CR4_OSFXSR == 0 {
            return ud();
        }
        if self.c.cr0 & CR0_TS != 0 {
            return Err(Stop::Exc(NM, None, None));
        }
        Ok(())
    }

    fn mmx_check(&mut self) -> R<()> {
        if self.c.cr0 & CR0_EM != 0 {
            return ud();
        }
        if self.c.cr0 & CR0_TS != 0 {
            return Err(Stop::Exc(NM, None, None));
        }
        let fsw = u16::from_le_bytes([self.c.fx[2], self.c.fx[3]]);
        // A pending x87 exception: #MF (KVM's `flush_pending_x87_faults`
        // takes it whatever CR0.NE says).
        if fsw & 0x80 != 0 {
            return Err(Stop::Exc(MF, None, None));
        }
        // An MMX instruction: TOP = 0, every register valid.
        let fsw = fsw & !0x3800;
        self.c.fx[2..4].copy_from_slice(&fsw.to_le_bytes());
        self.c.fx[4] = 0xff;
        self.eff.fx = true;
        Ok(())
    }

    fn xmm(&self, n: u8) -> [u8; 16] {
        let o = 160 + 16 * n as usize;
        self.c.fx[o..o + 16].try_into().unwrap()
    }

    fn set_xmm(&mut self, n: u8, v: &[u8]) {
        let o = 160 + 16 * n as usize;
        self.c.fx[o..o + v.len()].copy_from_slice(v);
        self.eff.fx = true;
    }

    fn mm(&self, n: u8) -> u64 {
        let o = 32 + 16 * (n & 7) as usize;
        u64::from_le_bytes(self.c.fx[o..o + 8].try_into().unwrap())
    }

    fn set_mm(&mut self, n: u8, v: u64) {
        let o = 32 + 16 * (n & 7) as usize;
        self.c.fx[o..o + 8].copy_from_slice(&v.to_le_bytes());
        // The exponent/sign word of an MMX register is all ones.
        self.c.fx[o + 8] = 0xff;
        self.c.fx[o + 9] = 0xff;
        self.eff.fx = true;
    }

    // ----- the instruction -----

    fn step(&mut self) -> R<()> {
        let op = self.prefixes()?;
        let r = if op == 0x0f {
            let op2 = self.byte()?;
            self.two_byte(op2)
        } else {
            self.one_byte(op)
        };
        r?;
        if !self.eff.rep_more {
            self.c.rip = self.next_rip();
        }
        Ok(())
    }

    fn lock_ok(&self, o: Opnd) -> R<()> {
        if self.lock && !matches!(o, Opnd::Mem(..)) {
            return ud();
        }
        Ok(())
    }

    fn no_lock(&self) -> R<()> {
        if self.lock {
            return ud();
        }
        Ok(())
    }

    fn one_byte(&mut self, op: u8) -> R<()> {
        let osz = self.osz;
        match op {
            // ALU r/m,reg | reg,r/m | acc,imm
            0x00..=0x3f if op & 7 < 6 && !matches!(op, 0x26 | 0x2e | 0x36 | 0x3e) => {
                let kind = op >> 3;
                let size = if op & 1 == 0 { 1 } else { osz };
                match op & 7 {
                    0 | 1 => {
                        let (reg, rm) = self.modrm()?;
                        self.lock_ok(rm)?;
                        if kind != 7 {
                            self.check_writable(rm, size)?;
                        } else {
                            self.no_lock()?;
                        }
                        let a = self.get(rm, size)?;
                        let b = self.reg(reg, size);
                        let r = self.alu(kind, a, b, size);
                        if kind != 7 {
                            self.put(rm, size, r)?;
                        }
                    }
                    2 | 3 => {
                        self.no_lock()?;
                        let (reg, rm) = self.modrm()?;
                        let b = self.get(rm, size)?;
                        let a = self.reg(reg, size);
                        let r = self.alu(kind, a, b, size);
                        if kind != 7 {
                            self.set_reg(reg, size, r);
                        }
                    }
                    _ => {
                        self.no_lock()?;
                        let b = if size == 1 {
                            self.imm(1)?
                        } else {
                            self.imm_z(size)?
                        };
                        let a = self.reg(0, size);
                        let r = self.alu(kind, a, b, size);
                        if kind != 7 {
                            self.set_reg(0, size, r);
                        }
                    }
                }
            }
            0x06 | 0x0e | 0x16 | 0x1e if !self.long => {
                let seg = [ES, CS, SS, DS][((op >> 3) & 3) as usize];
                let v = self.c.seg[seg].sel as u64;
                self.push(v, self.osz)?;
            }
            0x07 | 0x17 | 0x1f if !self.long => {
                let seg = [ES, CS, SS, DS][((op >> 3) & 3) as usize];
                let v = self.pop(self.osz)?;
                self.load_seg(seg, v as u16)?;
            }
            0x40..=0x4f => {
                // inc/dec reg (not 64-bit code, where these are REX).
                let n = op & 7;
                let v = self.reg(n, osz);
                let cf = self.c.rflags & FL_CF;
                let r = self.alu(if op < 0x48 { 0 } else { 5 }, v, 1, osz);
                self.c.rflags = (self.c.rflags & !FL_CF) | cf;
                self.set_reg(n, osz, r);
            }
            0x50..=0x57 => {
                let n = (op & 7) | self.rex_b();
                let s = self.stack_osz();
                let v = self.reg(n, s);
                self.push(v, s)?;
            }
            0x58..=0x5f => {
                let n = (op & 7) | self.rex_b();
                let s = self.stack_osz();
                let v = self.pop(s)?;
                self.set_reg(n, s, v);
            }
            0x63 if self.long => {
                let (reg, rm) = self.modrm()?;
                let v = self.get(rm, 4)?;
                let v = if osz == 8 { sext(v, 4) } else { v };
                self.set_reg(reg, osz, v);
            }
            0x68 => {
                let s = self.stack_osz();
                let v = self.imm_z(s)?;
                self.push(v, s)?;
            }
            0x6a => {
                let s = self.stack_osz();
                let v = self.imm8s()? & mask(s);
                self.push(v, s)?;
            }
            0x69 | 0x6b => {
                let (reg, rm) = self.modrm()?;
                let b = if op == 0x6b {
                    self.imm8s()?
                } else {
                    sext(self.imm_z(osz)?, osz.min(4))
                };
                let a = self.get(rm, osz)?;
                let r = self.imul2(a, b, osz);
                self.set_reg(reg, osz, r);
            }
            0x70..=0x7f => {
                let d = self.imm8s()?;
                if self.cond(op & 0xf) {
                    self.jump_rel(d)?;
                }
            }
            0x80..=0x83 => {
                if op == 0x82 && self.long {
                    return ud();
                }
                let size = if op & 1 == 0 { 1 } else { osz };
                let (reg, rm) = self.modrm()?;
                let kind = reg & 7;
                let b = if op == 0x83 {
                    self.imm8s()? & mask(size)
                } else if size == 1 {
                    self.imm(1)?
                } else {
                    self.imm_z(size)?
                };
                self.lock_ok(rm)?;
                if kind == 7 {
                    self.no_lock()?;
                } else {
                    self.check_writable(rm, size)?;
                }
                let a = self.get(rm, size)?;
                let r = self.alu(kind, a, b, size);
                if kind != 7 {
                    self.put(rm, size, r)?;
                }
            }
            0x84 | 0x85 => {
                self.no_lock()?;
                let size = if op & 1 == 0 { 1 } else { osz };
                let (reg, rm) = self.modrm()?;
                let a = self.get(rm, size)?;
                let b = self.reg(reg, size);
                self.alu(4, a, b, size);
            }
            0x86 | 0x87 => {
                let size = if op & 1 == 0 { 1 } else { osz };
                let (reg, rm) = self.modrm()?;
                self.check_writable(rm, size)?;
                let a = self.get(rm, size)?;
                let b = self.reg(reg, size);
                self.put(rm, size, b)?;
                self.set_reg(reg, size, a);
            }
            0x88..=0x8b => {
                self.no_lock()?;
                let size = if op & 1 == 0 { 1 } else { osz };
                let (reg, rm) = self.modrm()?;
                if op < 0x8a {
                    let v = self.reg(reg, size);
                    self.put(rm, size, v)?;
                } else {
                    let v = self.get(rm, size)?;
                    self.set_reg(reg, size, v);
                }
            }
            0x8c => {
                self.no_lock()?;
                let (reg, rm) = self.modrm()?;
                let sr = (reg & 7) as usize;
                if sr > 5 {
                    return ud();
                }
                let v = self.c.seg[sr].sel as u64;
                match rm {
                    Opnd::Reg(_) => self.put(rm, osz, v)?,
                    Opnd::Mem(..) => self.put(rm, 2, v)?,
                }
            }
            0x8d => {
                self.no_lock()?;
                let (reg, rm) = self.modrm()?;
                if let Opnd::Reg(_) = rm {
                    return ud();
                }
                let off = self.mem_offset(rm);
                self.set_reg(reg, osz, off);
            }
            0x8e => {
                self.no_lock()?;
                let (reg, rm) = self.modrm()?;
                let sr = (reg & 7) as usize;
                if sr == CS || sr > 5 {
                    return ud();
                }
                let v = self.get(rm, 2)?;
                self.load_seg(sr, v as u16)?;
            }
            0x8f => {
                let (reg, rm) = self.modrm()?;
                if reg & 7 != 0 {
                    return Err(Stop::Unhandled);
                }
                let s = self.stack_osz();
                // POP r/m: an RSP-based address is computed after the pop.
                let old = self.c.gpr[4];
                let v = self.pop(s)?;
                let rm = match rm {
                    Opnd::Mem(seg, off, rr) => {
                        // Re-evaluate RSP-relative addresses with the new RSP.
                        let delta = self.c.gpr[4].wrapping_sub(old);
                        let uses_sp = self.modrm_uses_sp();
                        Opnd::Mem(
                            seg,
                            if uses_sp {
                                off.wrapping_add(delta) & mask(self.asz)
                            } else {
                                off
                            },
                            rr,
                        )
                    }
                    r => r,
                };
                if let Err(e) = self.put(rm, s, v) {
                    self.c.gpr[4] = old;
                    return Err(e);
                }
            }
            0x90 => {
                if self.rex & 1 != 0 {
                    let a = self.reg(0, osz);
                    let b = self.reg(8, osz);
                    self.set_reg(0, osz, b);
                    self.set_reg(8, osz, a);
                }
                // NOP / PAUSE.
            }
            0x91..=0x97 => {
                let n = (op & 7) | self.rex_b();
                let a = self.reg(0, osz);
                let b = self.reg(n, osz);
                self.set_reg(0, osz, b);
                self.set_reg(n, osz, a);
            }
            0x98 => {
                let half = osz / 2;
                let v = sext(self.reg(0, half), half);
                self.set_reg(0, osz, v);
            }
            0x99 => {
                let v = self.reg(0, osz);
                let hi = if (v >> (8 * osz as u32 - 1)) & 1 != 0 {
                    u64::MAX
                } else {
                    0
                };
                self.set_reg(2, osz, hi);
            }
            0x9c => {
                if self.c.rflags & FL_VM != 0 && self.c.rflags & FL_IOPL != FL_IOPL {
                    return gp0();
                }
                let s = self.stack_osz();
                let v = self.c.rflags & !(FL_VM | FL_RF);
                self.push(v & mask(s), s)?;
            }
            0x9d => {
                let s = self.stack_osz();
                let v = self.pop(s)?;
                self.popf(v, s);
            }
            0x9e => {
                let ah = (self.c.gpr[0] >> 8) & 0xd5;
                self.c.rflags = (self.c.rflags & !0xd5) | ah | 2;
            }
            0x9f => {
                let f = self.c.rflags & 0xd7 | 2;
                self.set_reg(4, 1, f);
                // AH without REX is register 4 at byte size.
            }
            0xa0..=0xa3 => {
                self.no_lock()?;
                let size = if op & 1 == 0 { 1 } else { osz };
                let off = self.imm(self.asz)? & mask(self.asz);
                let m = Opnd::Mem(self.segov.unwrap_or(DS), off, false);
                if op < 0xa2 {
                    let v = self.get(m, size)?;
                    self.set_reg(0, size, v);
                } else {
                    let v = self.reg(0, size);
                    self.put(m, size, v)?;
                }
            }
            0xa4..=0xa7 | 0xaa..=0xaf => self.string(op)?,
            0xa8 | 0xa9 => {
                let size = if op & 1 == 0 { 1 } else { osz };
                let b = if size == 1 {
                    self.imm(1)?
                } else {
                    self.imm_z(size)?
                };
                let a = self.reg(0, size);
                self.alu(4, a, b, size);
            }
            0xb0..=0xb7 => {
                let v = self.imm(1)?;
                self.set_reg((op & 7) | self.rex_b(), 1, v);
            }
            0xb8..=0xbf => {
                let v = if osz == 8 {
                    self.imm(8)?
                } else {
                    self.imm(osz)?
                };
                self.set_reg((op & 7) | self.rex_b(), osz, v);
            }
            0xc0 | 0xc1 | 0xd0..=0xd3 => {
                let size = if op & 1 == 0 { 1 } else { osz };
                let (reg, rm) = self.modrm()?;
                let cnt = match op {
                    0xc0 | 0xc1 => self.imm(1)?,
                    0xd0 | 0xd1 => 1,
                    _ => self.c.gpr[1] & 0xff,
                };
                self.no_lock()?;
                self.check_writable(rm, size)?;
                let v = self.get(rm, size)?;
                let r = self.shift(reg & 7, v, cnt, size);
                self.put(rm, size, r)?;
            }
            0xc2 | 0xc3 => {
                let n = if op == 0xc2 { self.imm(2)? } else { 0 };
                let s = self.stack_osz();
                let t = self.pop(s)?;
                self.check_target(t)?;
                let m = self.sp_mask();
                self.c.gpr[4] = (self.c.gpr[4] & !m) | (self.c.gpr[4].wrapping_add(n) & m);
                self.c.rip = t;
                self.pos = 0;
            }
            0xc6 | 0xc7 => {
                self.no_lock()?;
                let size = if op & 1 == 0 { 1 } else { osz };
                let (reg, rm) = self.modrm()?;
                if reg & 7 != 0 {
                    return Err(Stop::Unhandled);
                }
                let v = if size == 1 {
                    self.imm(1)?
                } else {
                    self.imm_z(size)?
                };
                self.put(rm, size, v)?;
            }
            0xc8 => {
                let frame = self.imm(2)?;
                let level = self.imm(1)? & 31;
                let s = self.stack_osz();
                let bp = self.reg(5, s);
                self.push(bp, s)?;
                let frame_ptr = self.c.gpr[4] & self.sp_mask();
                if level > 0 {
                    return Err(Stop::Unhandled);
                }
                self.set_reg(5, s, frame_ptr);
                let m = self.sp_mask();
                self.c.gpr[4] = (self.c.gpr[4] & !m) | (self.c.gpr[4].wrapping_sub(frame) & m);
            }
            0xc9 => {
                let m = self.sp_mask();
                self.c.gpr[4] = (self.c.gpr[4] & !m) | (self.c.gpr[5] & m);
                let s = self.stack_osz();
                let v = self.pop(s)?;
                self.set_reg(5, s, v);
            }
            0xe8 => {
                let d = if self.osz == 2 && !self.long {
                    sext(self.imm(2)?, 2)
                } else {
                    sext(self.imm(4)?, 4)
                };
                let ret = self.next_rip();
                let s = self.stack_osz();
                let t = self.ip_wrap(ret.wrapping_add(d));
                self.check_target(t)?;
                self.push(ret, s)?;
                self.c.rip = t;
                self.pos = 0;
            }
            0xe9 => {
                let d = if self.osz == 2 && !self.long {
                    sext(self.imm(2)?, 2)
                } else {
                    sext(self.imm(4)?, 4)
                };
                self.jump_rel(d)?;
            }
            0xeb => {
                let d = self.imm8s()?;
                self.jump_rel(d)?;
            }
            0xf4 => {
                if self.c.cpl() != 0 {
                    return gp0();
                }
                self.eff.hlt = true;
            }
            0xf5 => self.c.rflags ^= FL_CF,
            0xf6 | 0xf7 => {
                let size = if op & 1 == 0 { 1 } else { osz };
                let (reg, rm) = self.modrm()?;
                self.grp3(reg & 7, rm, size)?;
            }
            0xf8 => self.c.rflags &= !FL_CF,
            0xf9 => self.c.rflags |= FL_CF,
            0xfa => {
                self.iopl_check()?;
                self.c.rflags &= !FL_IF;
            }
            0xfb => {
                self.iopl_check()?;
                if self.c.rflags & FL_IF == 0 {
                    self.eff.shadow = 1;
                }
                self.c.rflags |= FL_IF;
            }
            0xfc => self.c.rflags &= !FL_DF,
            0xfd => self.c.rflags |= FL_DF,
            0xfe | 0xff => {
                let size = if op == 0xfe { 1 } else { osz };
                let (reg, rm) = self.modrm()?;
                match (op, reg & 7) {
                    (_, 0) | (_, 1) => {
                        self.lock_ok(rm)?;
                        self.check_writable(rm, size)?;
                        let v = self.get(rm, size)?;
                        let cf = self.c.rflags & FL_CF;
                        let r = self.alu(if reg & 7 == 0 { 0 } else { 5 }, v, 1, size);
                        self.c.rflags = (self.c.rflags & !FL_CF) | cf;
                        self.put(rm, size, r)?;
                    }
                    (0xff, 2) => {
                        let s = if self.long { 8 } else { osz };
                        let t = self.get(rm, s)?;
                        self.check_target(t)?;
                        let ret = self.next_rip();
                        self.push(ret, s)?;
                        self.c.rip = t;
                        self.pos = 0;
                    }
                    (0xff, 4) => {
                        let s = if self.long { 8 } else { osz };
                        let t = self.get(rm, s)?;
                        self.check_target(t)?;
                        self.c.rip = t;
                        self.pos = 0;
                    }
                    (0xff, 5) => self.far_jmp_mem(rm)?,
                    (0xff, 6) => {
                        let s = self.stack_osz();
                        let v = self.get(rm, s)?;
                        self.push(v, s)?;
                    }
                    _ => return Err(Stop::Unhandled),
                }
            }
            _ => return Err(Stop::Unhandled),
        }
        Ok(())
    }

    fn modrm_uses_sp(&self) -> bool {
        // Recover from the bytes: find the ModRM after the opcode 8F.
        let mut i = 0;
        while i < self.pos && self.code[i] != 0x8f {
            i += 1;
        }
        let m = self.code.get(i + 1).copied().unwrap_or(0);
        if m & 7 == 4 && m >> 6 != 3 {
            let sib = self.code.get(i + 2).copied().unwrap_or(0);
            return sib & 7 == 4 && self.rex & 1 == 0;
        }
        false
    }

    fn iopl_check(&self) -> R<()> {
        if self.c.cr0 & CR0_PE != 0 && ((self.c.rflags >> 12) & 3) < self.c.cpl() as u64 {
            return gp0();
        }
        Ok(())
    }

    fn popf(&mut self, v: u64, size: u8) {
        let cpl = self.c.cpl() as u64;
        let iopl = (self.c.rflags >> 12) & 3;
        let mut change = FL_ARITH | FL_TF | FL_DF | FL_NT | FL_AC | FL_ID;
        if self.c.cr0 & CR0_PE == 0 || cpl == 0 {
            change |= FL_IOPL | FL_IF;
        } else if cpl <= iopl {
            change |= FL_IF;
        }
        change &= mask(size);
        self.c.rflags = (self.c.rflags & !change) | (v & change) | 2;
    }

    fn check_target(&self, t: u64) -> R<()> {
        if self.long && !canonical(t, self.la57()) {
            return gp0();
        }
        if !self.long && self.c.cr0 & CR0_PE != 0 && t > self.c.seg[CS].limit as u64 {
            return gp0();
        }
        Ok(())
    }

    fn jump_rel(&mut self, d: u64) -> R<()> {
        let t = self.next_rip().wrapping_add(d);
        let t = if self.long {
            t
        } else if self.osz == 2 {
            t & 0xffff
        } else {
            t & 0xffff_ffff
        };
        self.check_target(t)?;
        self.c.rip = t;
        self.pos = 0;
        Ok(())
    }

    fn far_jmp_mem(&mut self, rm: Opnd) -> R<()> {
        let s = self.osz;
        let mut b = [0u8; 10];
        self.read_mem(rm, &mut b[..s as usize + 2])?;
        let mut o = [0u8; 8];
        o[..s as usize].copy_from_slice(&b[..s as usize]);
        let off = u64::from_le_bytes(o);
        let sel = u16::from_le_bytes([b[s as usize], b[s as usize + 1]]);
        if self.c.cr0 & CR0_PE == 0 || self.c.rflags & FL_VM != 0 {
            let cs = &mut self.c.seg[CS];
            cs.sel = sel;
            cs.base = (sel as u64) << 4;
            self.c.rip = off & mask(s);
            self.pos = 0;
            return Ok(());
        }
        if sel & !3 == 0 {
            return gp0();
        }
        let (_, d, _) = self.read_desc(sel)?;
        let seg = Self::desc_to_seg(sel, d, 0);
        let err = Some((sel & !3) as u32);
        if !seg.s || seg.ty & 8 == 0 {
            // Call gates / TSS: not done here.
            return Err(Stop::Unhandled);
        }
        let cpl = self.c.cpl();
        let conforming = seg.ty & 4 != 0;
        if (conforming && seg.dpl > cpl)
            || (!conforming && (seg.dpl != cpl || (sel & 3) as u8 > cpl))
        {
            return Err(Stop::Exc(GP, err, None));
        }
        if !seg.p {
            return Err(Stop::Exc(NP, err, None));
        }
        let long_target = self.c.long_mode() && seg.l;
        if long_target && !canonical(off, self.la57()) {
            return gp0();
        }
        let mut seg = seg;
        seg.sel = (sel & !3) | cpl as u16;
        self.c.seg[CS] = seg;
        self.c.rip = off & mask(s);
        self.long = self.c.long_code();
        self.pos = 0;
        self.eff.sregs = true;
        Ok(())
    }

    fn imul2(&mut self, a: u64, b: u64, size: u8) -> u64 {
        let a = sext(a, size) as i64 as i128;
        let b = sext(b, size) as i64 as i128;
        let full = a * b;
        let r = full as u64 & mask(size);
        let over = sext(r, size) as i64 as i128 != full;
        let mut f = self.c.rflags & FL_ARITH & !(FL_CF | FL_OF);
        f = (f & !(FL_ZF | FL_SF | FL_PF)) | Self::szp(r, size);
        if over {
            f |= FL_CF | FL_OF;
        }
        self.set_flags(f);
        r
    }

    fn grp3(&mut self, sub: u8, rm: Opnd, size: u8) -> R<()> {
        let m = mask(size);
        let bits = 8 * size as u32;
        match sub {
            0 | 1 => {
                self.no_lock()?;
                let b = if size == 1 {
                    self.imm(1)?
                } else {
                    self.imm_z(size)?
                };
                let a = self.get(rm, size)?;
                self.alu(4, a, b, size);
            }
            2 => {
                self.lock_ok(rm)?;
                self.check_writable(rm, size)?;
                let a = self.get(rm, size)?;
                self.put(rm, size, !a & m)?;
            }
            3 => {
                self.lock_ok(rm)?;
                self.check_writable(rm, size)?;
                let a = self.get(rm, size)?;
                let r = self.alu(5, 0, a, size);
                self.put(rm, size, r)?;
            }
            4 | 5 => {
                self.no_lock()?;
                let src = self.get(rm, size)?;
                let a = self.reg(0, size);
                let (lo, hi, over) = if sub == 4 {
                    let p = (a as u128) * (src as u128);
                    (p as u64 & m, (p >> bits) as u64 & m, (p >> bits) != 0)
                } else {
                    let p = (sext(a, size) as i64 as i128) * (sext(src, size) as i64 as i128);
                    let lo = p as u64 & m;
                    (
                        lo,
                        (p >> bits) as u64 & m,
                        sext(lo, size) as i64 as i128 != p,
                    )
                };
                if size == 1 {
                    self.set_reg(0, 2, lo | (hi << 8));
                } else {
                    self.set_reg(0, size, lo);
                    self.set_reg(2, size, hi);
                }
                let mut f = self.c.rflags & FL_ARITH & !(FL_CF | FL_OF);
                f = (f & !(FL_ZF | FL_SF | FL_PF)) | Self::szp(lo, size);
                if over {
                    f |= FL_CF | FL_OF;
                }
                self.set_flags(f);
            }
            _ => {
                self.no_lock()?;
                let d = self.get(rm, size)?;
                if d == 0 {
                    return Err(Stop::Exc(DE, None, None));
                }
                let (lo, hi) = if size == 1 {
                    (self.reg(0, 2) & 0xff, (self.reg(0, 2) >> 8) & 0xff)
                } else {
                    (self.reg(0, size), self.reg(2, size))
                };
                let n = ((hi as u128) << bits) | lo as u128;
                let (q, r) = if sub == 6 {
                    let q = n / d as u128;
                    if q > m as u128 {
                        return Err(Stop::Exc(DE, None, None));
                    }
                    (q as u64, (n % d as u128) as u64)
                } else {
                    let sh = 128 - 2 * bits;
                    let ni = ((n << sh) as i128) >> sh;
                    let di = sext(d, size) as i64 as i128;
                    if ni == i128::MIN && di == -1 {
                        return Err(Stop::Exc(DE, None, None));
                    }
                    let q = ni / di;
                    let half = 1i128 << (bits - 1);
                    if q >= half || q < -half {
                        return Err(Stop::Exc(DE, None, None));
                    }
                    (q as u64 & m, (ni % di) as u64 & m)
                };
                if size == 1 {
                    self.set_reg(0, 2, (q & 0xff) | ((r & 0xff) << 8));
                } else {
                    self.set_reg(0, size, q);
                    self.set_reg(2, size, r);
                }
            }
        }
        Ok(())
    }

    /// MOVS CMPS STOS LODS SCAS: one iteration (REP: RIP stays while RCX
    /// has more).
    fn string(&mut self, op: u8) -> R<()> {
        self.no_lock()?;
        let size = if op & 1 == 0 { 1 } else { self.osz };
        let rep = self.rep != 0;
        if rep && self.areg(1) == 0 {
            return Ok(());
        }
        let step = if self.c.rflags & FL_DF != 0 {
            (size as u64).wrapping_neg()
        } else {
            size as u64
        };
        let src_seg = self.segov.unwrap_or(DS);
        let si = self.areg(6);
        let di = self.areg(7);
        let src = Opnd::Mem(src_seg, si, false);
        let dst = Opnd::Mem(ES, di, false);
        let mut cmp_done = false;
        match op & !1 {
            0xa4 => {
                let v = self.get(src, size)?;
                self.put(dst, size, v)?;
                self.set_areg(6, si.wrapping_add(step));
                self.set_areg(7, di.wrapping_add(step));
            }
            0xa6 => {
                let a = self.get(src, size)?;
                let b = self.get(dst, size)?;
                self.alu(7, a, b, size);
                self.set_areg(6, si.wrapping_add(step));
                self.set_areg(7, di.wrapping_add(step));
                cmp_done = true;
            }
            0xaa => {
                let v = self.reg(0, size);
                self.put(dst, size, v)?;
                self.set_areg(7, di.wrapping_add(step));
            }
            0xac => {
                let v = self.get(src, size)?;
                self.set_reg(0, size, v);
                self.set_areg(6, si.wrapping_add(step));
            }
            _ => {
                let a = self.reg(0, size);
                let b = self.get(dst, size)?;
                self.alu(7, a, b, size);
                self.set_areg(7, di.wrapping_add(step));
                cmp_done = true;
            }
        }
        if rep {
            let c = self.areg(1).wrapping_sub(1);
            self.set_areg(1, c);
            let stop_cmp = cmp_done
                && ((self.rep == 0xf3 && self.c.rflags & FL_ZF == 0)
                    || (self.rep == 0xf2 && self.c.rflags & FL_ZF != 0));
            if c != 0 && !stop_cmp {
                self.eff.rep_more = true;
                self.c.rflags |= FL_RF;
            }
        }
        Ok(())
    }

    fn sys_check(&self) -> R<()> {
        if self.c.cpl() != 0 {
            return gp0();
        }
        Ok(())
    }

    fn two_byte(&mut self, op: u8) -> R<()> {
        let osz = self.osz;
        match op {
            0x00 => {
                let (reg, rm) = self.modrm()?;
                match reg & 7 {
                    0 | 1 => {
                        if self.c.cr0 & CR0_PE == 0 || self.c.rflags & FL_VM != 0 {
                            return ud();
                        }
                        if self.c.cr4 & CR4_UMIP != 0 && self.c.cpl() > 0 {
                            return gp0();
                        }
                        let v = if reg & 7 == 0 {
                            self.c.ldt.sel
                        } else {
                            self.c.tr.sel
                        } as u64;
                        match rm {
                            Opnd::Reg(_) => self.put(rm, osz, v)?,
                            _ => self.put(rm, 2, v)?,
                        }
                    }
                    2 | 3 => {
                        if self.c.cr0 & CR0_PE == 0 || self.c.rflags & FL_VM != 0 {
                            return ud();
                        }
                        self.sys_check()?;
                        let sel = self.get(rm, 2)? as u16;
                        if reg & 7 == 2 {
                            self.lldt(sel)?;
                        } else {
                            self.ltr(sel)?;
                        }
                        self.eff.sregs = true;
                    }
                    _ => return Err(Stop::Unhandled),
                }
            }
            0x01 => {
                let (reg, rm) = self.modrm()?;
                if let Opnd::Reg(_) = rm {
                    if reg & 7 == 4 {
                        // SMSW reg.
                        if self.c.cr4 & CR4_UMIP != 0 && self.c.cpl() > 0 {
                            return gp0();
                        }
                        self.eff.ctl = Some((false, 0, false, kernel_hal::hwvirt::CtlKind::Smsw));
                        let v = self.c.cr0;
                        self.put(rm, osz, v & mask(osz))?;
                        return Ok(());
                    }
                    if reg & 7 == 6 {
                        let v = self.get(rm, 2)?;
                        self.eff.ctl = Some((false, 0, true, kernel_hal::hwvirt::CtlKind::Lmsw));
                        return self.lmsw(v);
                    }
                    return Err(Stop::Unhandled);
                }
                match reg & 7 {
                    0 | 1 => {
                        if self.c.cr4 & CR4_UMIP != 0 && self.c.cpl() > 0 {
                            return gp0();
                        }
                        let (base, limit) = if reg & 7 == 0 { self.c.gdt } else { self.c.idt };
                        let n = if self.long { 8 } else { 4 };
                        let mut b = [0u8; 10];
                        b[..2].copy_from_slice(&limit.to_le_bytes());
                        let base = if self.long { base } else { base & 0xffff_ffff };
                        b[2..2 + n].copy_from_slice(&base.to_le_bytes()[..n]);
                        self.write_mem(rm, &b[..2 + n])?;
                    }
                    2 | 3 => {
                        self.sys_check()?;
                        let n = if self.long { 8 } else { 4 };
                        let mut b = [0u8; 10];
                        self.read_mem(rm, &mut b[..2 + n])?;
                        let limit = u16::from_le_bytes([b[0], b[1]]);
                        let mut bb = [0u8; 8];
                        bb[..n].copy_from_slice(&b[2..2 + n]);
                        let mut base = u64::from_le_bytes(bb);
                        if !self.long && osz == 2 {
                            base &= 0xff_ffff;
                        }
                        if self.long && !canonical(base, self.la57()) {
                            return gp0();
                        }
                        if reg & 7 == 2 {
                            self.c.gdt = (base, limit);
                        } else {
                            self.c.idt = (base, limit);
                        }
                        self.eff.sregs = true;
                    }
                    4 => {
                        if self.c.cr4 & CR4_UMIP != 0 && self.c.cpl() > 0 {
                            return gp0();
                        }
                        let v = self.c.cr0 & 0xffff;
                        self.eff.ctl = Some((false, 0, false, kernel_hal::hwvirt::CtlKind::Smsw));
                        self.put(rm, 2, v)?;
                    }
                    6 => {
                        let v = self.get(rm, 2)?;
                        self.eff.ctl = Some((false, 0, true, kernel_hal::hwvirt::CtlKind::Lmsw));
                        self.lmsw(v)?;
                    }
                    7 => {
                        self.sys_check()?;
                        // A non-canonical address is a no-op in 64-bit
                        // mode, not a fault (SDM INVLPG; kvm-unit-tests lam).
                        match self.mem_lin(rm, 1, false) {
                            Ok(lin) => self.eff.invlpg = Some(lin),
                            Err(Stop::Exc(..)) if self.long => {}
                            Err(e) => return Err(e),
                        }
                    }
                    _ => return Err(Stop::Unhandled),
                }
            }
            0x06 => {
                self.sys_check()?;
                self.eff.ctl = Some((false, 0, true, kernel_hal::hwvirt::CtlKind::Clts));
                self.c.cr0 &= !CR0_TS;
                self.eff.sregs = true;
            }
            0x0b => return ud(),
            0x0d | 0x18..=0x1f => {
                // Prefetch hints and the long NOPs.
                self.modrm()?;
            }
            0x10 | 0x11 => {
                self.sse_check()?;
                let (reg, rm) = self.modrm()?;
                let n = match self.rep {
                    0xf3 => 4,
                    0xf2 => 8,
                    _ => 16,
                };
                if op == 0x10 {
                    match rm {
                        Opnd::Reg(r) => {
                            let v = self.xmm(r);
                            self.set_xmm(reg, &v[..n]);
                        }
                        _ => {
                            let mut b = [0u8; 16];
                            self.read_mem(rm, &mut b[..n])?;
                            self.set_xmm(reg, &b);
                        }
                    }
                } else {
                    let v = self.xmm(reg);
                    match rm {
                        Opnd::Reg(r) => self.set_xmm(r, &v[..n]),
                        _ => self.write_mem(rm, &v[..n])?,
                    }
                }
            }
            0x20..=0x23 => {
                let (reg, rm) = self.modrm()?;
                let Opnd::Reg(g) = rm else {
                    return Err(Stop::Unhandled);
                };
                self.sys_check()?;
                let size = if self.long { 8 } else { 4 };
                let n = reg;
                self.eff.ctl = Some((
                    op & 1 != 0,
                    n,
                    op & 2 != 0,
                    kernel_hal::hwvirt::CtlKind::Mov,
                ));
                match op {
                    0x20 => {
                        let v = match n {
                            0 => self.c.cr0,
                            2 => self.c.cr2,
                            3 => self.c.cr3,
                            4 => self.c.cr4,
                            8 => self.c.cr8,
                            _ => return ud(),
                        };
                        self.c.gpr[g as usize] = v & mask(size);
                    }
                    0x21 => {
                        let v = self.read_dr(n & 7)?;
                        self.c.gpr[g as usize] = v & mask(size);
                    }
                    0x22 => {
                        let v = self.c.gpr[g as usize] & mask(size);
                        match n {
                            0 => {
                                if v >> 32 != 0 {
                                    return gp0();
                                }
                                self.c.cr0 = v;
                            }
                            2 => self.c.cr2 = v,
                            3 => self.c.cr3 = v,
                            4 => self.c.cr4 = v,
                            8 => self.c.cr8 = v & 0xf,
                            _ => return ud(),
                        }
                        self.eff.sregs = true;
                    }
                    _ => {
                        let v = self.c.gpr[g as usize] & mask(size);
                        self.write_dr(n & 7, v)?;
                    }
                }
            }
            0x28 | 0x29 | 0x2b => {
                self.sse_check()?;
                let (reg, rm) = self.modrm()?;
                if self.rep != 0 {
                    return Err(Stop::Unhandled);
                }
                self.sse_move(op == 0x28, reg, rm, true)?;
            }
            0x40..=0x4f => {
                let (reg, rm) = self.modrm()?;
                let v = self.get(rm, osz)?;
                if self.cond(op & 0xf) {
                    self.set_reg(reg, osz, v);
                } else if osz == 4 {
                    // A 32-bit CMOV clears the upper half either way.
                    let cur = self.reg(reg, 4);
                    self.set_reg(reg, 4, cur);
                }
            }
            0x6e | 0x7e => {
                let (reg, rm) = self.modrm()?;
                let size = if self.rex & 8 != 0 { 8 } else { 4 };
                if self.rep == 0xf3 && op == 0x7e {
                    // movq xmm, xmm/m64
                    self.sse_check()?;
                    let v = match rm {
                        Opnd::Reg(r) => u64::from_le_bytes(self.xmm(r)[..8].try_into().unwrap()),
                        _ => self.get(rm, 8)?,
                    };
                    let mut b = [0u8; 16];
                    b[..8].copy_from_slice(&v.to_le_bytes());
                    self.set_xmm(reg, &b);
                } else if self.p66 {
                    self.sse_check()?;
                    if op == 0x6e {
                        let v = self.get(rm, size)?;
                        let mut b = [0u8; 16];
                        b[..8].copy_from_slice(&v.to_le_bytes());
                        self.set_xmm(reg, &b);
                    } else {
                        let v = u64::from_le_bytes(self.xmm(reg)[..8].try_into().unwrap());
                        self.put(rm, size, v & mask(size))?;
                    }
                } else {
                    self.mmx_check()?;
                    if op == 0x6e {
                        let v = self.get(rm, size)?;
                        self.set_mm(reg, v);
                    } else {
                        let v = self.mm(reg);
                        self.put(rm, size, v & mask(size))?;
                    }
                }
            }
            0x6f | 0x7f => {
                let (reg, rm) = self.modrm()?;
                if self.p66 || self.rep == 0xf3 {
                    self.sse_check()?;
                    self.sse_move(op == 0x6f, reg, rm, self.p66)?;
                } else {
                    self.mmx_check()?;
                    if op == 0x6f {
                        let v = match rm {
                            Opnd::Reg(r) => self.mm(r),
                            _ => self.get(rm, 8)?,
                        };
                        self.set_mm(reg, v);
                    } else {
                        let v = self.mm(reg);
                        match rm {
                            Opnd::Reg(r) => self.set_mm(r, v),
                            _ => self.put(rm, 8, v)?,
                        }
                    }
                }
            }
            0x80..=0x8f => {
                let d = if self.osz == 2 && !self.long {
                    sext(self.imm(2)?, 2)
                } else {
                    sext(self.imm(4)?, 4)
                };
                if self.cond(op & 0xf) {
                    self.jump_rel(d)?;
                }
            }
            0x90..=0x9f => {
                let (_, rm) = self.modrm()?;
                let v = self.cond(op & 0xf) as u64;
                self.put(rm, 1, v)?;
            }
            0xa0 | 0xa8 => {
                let seg = if op == 0xa0 { FS } else { GS };
                let v = self.c.seg[seg].sel as u64;
                let s = self.stack_osz();
                self.push(v, s)?;
            }
            0xa1 | 0xa9 => {
                let seg = if op == 0xa1 { FS } else { GS };
                let s = self.stack_osz();
                let v = self.pop(s)?;
                self.load_seg(seg, v as u16)?;
                self.eff.shadow = 0;
            }
            0xa3 | 0xab | 0xb3 | 0xbb => {
                let (reg, rm) = self.modrm()?;
                let off = self.reg(reg, osz);
                self.bit_op((op >> 3) & 3, rm, off, true)?;
            }
            0xba => {
                let (reg, rm) = self.modrm()?;
                let off = self.imm(1)?;
                if reg & 7 < 4 {
                    return ud();
                }
                self.bit_op(reg & 3, rm, off, false)?;
            }
            0xa4 | 0xa5 | 0xac | 0xad => {
                let (reg, rm) = self.modrm()?;
                let cnt = if op & 1 == 0 {
                    self.imm(1)?
                } else {
                    self.c.gpr[1] & 0xff
                };
                self.check_writable(rm, osz)?;
                let d = self.get(rm, osz)?;
                let s = self.reg(reg, osz);
                let r = self.shld(op < 0xa8, d, s, cnt, osz);
                self.put(rm, osz, r)?;
            }
            0xaf => {
                let (reg, rm) = self.modrm()?;
                let b = self.get(rm, osz)?;
                let a = self.reg(reg, osz);
                let r = self.imul2(a, b, osz);
                self.set_reg(reg, osz, r);
            }
            0xb0 | 0xb1 => {
                let size = if op == 0xb0 { 1 } else { osz };
                let (reg, rm) = self.modrm()?;
                self.lock_ok(rm)?;
                self.check_writable(rm, size)?;
                let d = self.get(rm, size)?;
                let a = self.reg(0, size);
                self.alu(7, a, d, size);
                if a == d {
                    let s = self.reg(reg, size);
                    self.put(rm, size, s)?;
                } else {
                    // The destination is written either way.
                    self.put(rm, size, d)?;
                    self.set_reg(0, size, d);
                }
            }
            0xb6 | 0xb7 | 0xbe | 0xbf => {
                let (reg, rm) = self.modrm()?;
                let size = if op & 1 == 0 { 1 } else { 2 };
                let v = self.get(rm, size)?;
                let v = if op >= 0xbe { sext(v, size) } else { v };
                self.set_reg(reg, osz, v & mask(osz));
            }
            0xbc | 0xbd => {
                let (reg, rm) = self.modrm()?;
                let v = self.get(rm, osz)?;
                let mut f = self.c.rflags & FL_ARITH;
                if v == 0 {
                    f |= FL_ZF;
                } else {
                    f &= !FL_ZF;
                    let idx = if op == 0xbc {
                        v.trailing_zeros()
                    } else {
                        63 - v.leading_zeros()
                    };
                    self.set_reg(reg, osz, idx as u64);
                }
                self.set_flags(f);
            }
            0xc0 | 0xc1 => {
                let size = if op == 0xc0 { 1 } else { osz };
                let (reg, rm) = self.modrm()?;
                self.lock_ok(rm)?;
                self.check_writable(rm, size)?;
                let d = self.get(rm, size)?;
                let s = self.reg(reg, size);
                let r = self.alu(0, d, s, size);
                self.set_reg(reg, size, d);
                self.put(rm, size, r)?;
            }
            0xc3 => {
                let (reg, rm) = self.modrm()?;
                if let Opnd::Reg(_) = rm {
                    return ud();
                }
                let size = if osz == 8 { 8 } else { 4 };
                let v = self.reg(reg, size);
                self.put(rm, size, v)?;
            }
            0xc7 => {
                let (reg, rm) = self.modrm()?;
                if reg & 7 != 1 {
                    return Err(Stop::Unhandled);
                }
                let Opnd::Mem(..) = rm else {
                    return ud();
                };
                let n = if self.rex & 8 != 0 { 16 } else { 8 };
                if n == 16 {
                    let lin = self.mem_lin(rm, 16, true)?;
                    if lin & 15 != 0 {
                        return gp0();
                    }
                }
                self.check_writable(rm, n as u8)?;
                let mut b = [0u8; 16];
                self.read_mem(rm, &mut b[..n])?;
                let h = n / 2;
                let half = |k: usize| {
                    let mut x = [0u8; 8];
                    x[..h].copy_from_slice(&b[k * h..k * h + h]);
                    u64::from_le_bytes(x)
                };
                let (lo, hi) = (half(0), half(1));
                let hs = h as u8;
                let (a, d) = (self.reg(0, hs), self.reg(2, hs));
                if lo == a && hi == d {
                    let (bx, cx) = (self.reg(3, hs), self.reg(1, hs));
                    let mut w = [0u8; 16];
                    w[..h].copy_from_slice(&bx.to_le_bytes()[..h]);
                    w[h..n].copy_from_slice(&cx.to_le_bytes()[..h]);
                    self.write_mem(rm, &w[..n])?;
                    self.c.rflags |= FL_ZF;
                } else {
                    self.write_mem(rm, &b[..n])?;
                    self.set_reg(0, hs, lo);
                    self.set_reg(2, hs, hi);
                    self.c.rflags &= !FL_ZF;
                }
            }
            0xd6 if self.p66 => {
                self.sse_check()?;
                let (reg, rm) = self.modrm()?;
                let v = self.xmm(reg);
                match rm {
                    Opnd::Reg(r) => {
                        let mut b = [0u8; 16];
                        b[..8].copy_from_slice(&v[..8]);
                        self.set_xmm(r, &b);
                    }
                    _ => self.write_mem(rm, &v[..8])?,
                }
            }
            0xe7 => {
                let (reg, rm) = self.modrm()?;
                if let Opnd::Reg(_) = rm {
                    return ud();
                }
                if self.p66 {
                    self.sse_check()?;
                    self.sse_move(false, reg, rm, true)?;
                } else {
                    self.mmx_check()?;
                    let v = self.mm(reg);
                    self.put(rm, 8, v)?;
                }
            }
            0x38 => {
                let op3 = self.byte()?;
                if (op3 == 0xf0 || op3 == 0xf1) && self.rep == 0 {
                    if !self.c.feat.movbe {
                        return ud();
                    }
                    let (reg, rm) = self.modrm()?;
                    let Opnd::Mem(..) = rm else {
                        return ud();
                    };
                    let swap = |v: u64, s: u8| match s {
                        2 => (v as u16).swap_bytes() as u64,
                        4 => (v as u32).swap_bytes() as u64,
                        _ => v.swap_bytes(),
                    };
                    if op3 == 0xf0 {
                        let v = self.get(rm, osz)?;
                        let v = swap(v, osz);
                        if osz == 2 {
                            self.set_reg(reg, 2, v);
                        } else {
                            self.set_reg(reg, osz, v);
                        }
                    } else {
                        let v = swap(self.reg(reg, osz), osz);
                        self.put(rm, osz, v)?;
                    }
                } else {
                    return Err(Stop::Unhandled);
                }
            }
            _ => return Err(Stop::Unhandled),
        }
        Ok(())
    }

    fn read_dr(&mut self, n: u8) -> R<u64> {
        let de = self.c.cr4 & (1 << 3) != 0;
        if self.c.dr7 & (1 << 13) != 0 {
            // DR7.GD: a #DB before the access, DR6.BD.
            self.c.dr6 |= 1 << 13;
            self.c.dr7 &= !(1 << 13);
            self.eff.dr = true;
            return Err(Stop::Exc(DB, None, None));
        }
        Ok(match n {
            0..=3 => self.c.dr[n as usize],
            4 | 6 if !(de && n == 4) => self.c.dr6,
            5 | 7 if !(de && n == 5) => self.c.dr7,
            _ => return ud(),
        })
    }

    fn write_dr(&mut self, n: u8, v: u64) -> R<()> {
        let de = self.c.cr4 & (1 << 3) != 0;
        match n {
            0..=3 => self.c.dr[n as usize] = v,
            4 | 6 if !(de && n == 4) => {
                if v >> 32 != 0 {
                    return gp0();
                }
                self.c.dr6 = (v & 0x0001_e00f) | 0xffff_0ff0;
            }
            5 | 7 if !(de && n == 5) => {
                if v >> 32 != 0 {
                    return gp0();
                }
                self.c.dr7 = (v & 0xffff_2bff) | 0x400;
            }
            _ => return ud(),
        }
        self.eff.dr = true;
        Ok(())
    }

    fn lmsw(&mut self, v: u64) -> R<()> {
        self.sys_check()?;
        // Only PE MP EM TS; PE cannot be cleared.
        let keep_pe = self.c.cr0 & CR0_PE;
        self.c.cr0 = (self.c.cr0 & !0xe) | (v & 0xf) | keep_pe;
        self.eff.sregs = true;
        Ok(())
    }

    fn lldt(&mut self, sel: u16) -> R<()> {
        if sel & !3 == 0 {
            self.c.ldt = Seg {
                sel,
                unusable: true,
                ..Seg::default()
            };
            return Ok(());
        }
        let err = Some((sel & !3) as u32);
        if sel & 4 != 0 {
            return Err(Stop::Exc(GP, err, None));
        }
        let (lin, d, _) = self.read_desc(sel)?;
        let mut hi = 0u64;
        if self.c.long_mode() {
            let mut b = [0u8; 8];
            self.implicit_sup = true;
            let r = self.read_lin(lin.wrapping_add(8), &mut b);
            self.implicit_sup = false;
            r?;
            hi = u64::from_le_bytes(b) & 0xffff_ffff;
        }
        let s = Self::desc_to_seg(sel, d, hi);
        if s.s || s.ty != 2 {
            return Err(Stop::Exc(GP, err, None));
        }
        // A 64-bit base must be canonical (kvm-unit-tests la57).
        if self.c.long_mode() && !canonical(s.base, self.la57()) {
            return Err(Stop::Exc(GP, err, None));
        }
        if !s.p {
            return Err(Stop::Exc(NP, err, None));
        }
        self.c.ldt = s;
        Ok(())
    }

    fn ltr(&mut self, sel: u16) -> R<()> {
        let err = Some((sel & !3) as u32);
        if sel & !3 == 0 || sel & 4 != 0 {
            return Err(Stop::Exc(GP, err, None));
        }
        let (lin, d, _) = self.read_desc(sel)?;
        let mut hi = 0u64;
        if self.c.long_mode() {
            let mut b = [0u8; 8];
            self.implicit_sup = true;
            let r = self.read_lin(lin.wrapping_add(8), &mut b);
            self.implicit_sup = false;
            r?;
            hi = u64::from_le_bytes(b);
            if (hi >> 8) & 0x1f != 0 {
                return Err(Stop::Exc(GP, err, None));
            }
            hi &= 0xffff_ffff;
        }
        let s = Self::desc_to_seg(sel, d, hi);
        // An available TSS (32/64-bit: 9; 16-bit: 1, not in long mode).
        if s.s || !(s.ty == 9 || (s.ty == 1 && !self.c.long_mode())) {
            return Err(Stop::Exc(GP, err, None));
        }
        if self.c.long_mode() && !canonical(s.base, self.la57()) {
            return Err(Stop::Exc(GP, err, None));
        }
        if !s.p {
            return Err(Stop::Exc(NP, err, None));
        }
        // Busy.
        let nd = d | (2 << 40);
        self.implicit_sup = true;
        let r = self.write_lin(lin, &nd.to_le_bytes());
        self.implicit_sup = false;
        r?;
        let mut s = s;
        s.ty |= 2;
        self.c.tr = s;
        Ok(())
    }

    fn bit_op(&mut self, kind: u8, rm: Opnd, off: u64, reg_off: bool) -> R<()> {
        let size = self.osz;
        let bits = 8 * size as u64;
        let (rm, bit) = match rm {
            Opnd::Mem(seg, o, rr) if reg_off => {
                // A register offset reaches beyond the operand (signed).
                let so = sext(off, size) as i64;
                let words = so.div_euclid(bits as i64);
                let bit = so.rem_euclid(bits as i64) as u64;
                let o = o.wrapping_add((words * size as i64) as u64) & mask(self.asz);
                (Opnd::Mem(seg, o, rr), bit)
            }
            _ => (rm, off & (bits - 1)),
        };
        if kind == 0 {
            self.no_lock()?;
        } else {
            self.lock_ok(rm)?;
            self.check_writable(rm, size)?;
        }
        let v = self.get(rm, size)?;
        let cf = (v >> bit) & 1;
        self.c.rflags = (self.c.rflags & !FL_CF) | cf;
        let nv = match kind {
            1 => v | (1 << bit),
            2 => v & !(1 << bit),
            3 => v ^ (1 << bit),
            _ => return Ok(()),
        };
        self.put(rm, size, nv)
    }

    fn shld(&mut self, left: bool, d: u64, s: u64, cnt: u64, size: u8) -> u64 {
        let bits = 8 * size as u32;
        let cnt = (cnt & if size == 8 { 63 } else { 31 }) as u32;
        if cnt == 0 {
            return d;
        }
        let m = mask(size);
        let (r, cf) = if size == 2 && cnt > 16 {
            // Undefined; do what the hardware does for 16-bit over 16.
            let x = ((d as u128) << 32) | ((s as u128) << 16) | d as u128;
            if left {
                ((x << cnt >> 32) as u64 & m, (x >> (48 - cnt)) & 1 != 0)
            } else {
                ((x >> cnt) as u64 & m, (x >> (cnt - 1)) & 1 != 0)
            }
        } else if left {
            let x = ((d as u128) << bits) | s as u128;
            ((x >> (bits - cnt)) as u64 & m, (d >> (bits - cnt)) & 1 != 0)
        } else {
            let x = ((s as u128) << bits) | d as u128;
            ((x >> cnt) as u64 & m, (d >> (cnt - 1)) & 1 != 0)
        };
        let mut f = Self::szp(r, size);
        if cf {
            f |= FL_CF;
        }
        if ((r ^ d) >> (bits - 1)) & 1 != 0 {
            f |= FL_OF;
        }
        self.set_flags(f);
        r
    }

    /// MOVAPS/MOVUPS-style 16-byte moves; `aligned` faults (#GP) on a
    /// memory operand that is not 16-byte aligned.
    fn sse_move(&mut self, load: bool, reg: u8, rm: Opnd, aligned: bool) -> R<()> {
        match rm {
            Opnd::Reg(r) => {
                if load {
                    let v = self.xmm(r);
                    self.set_xmm(reg, &v);
                } else {
                    let v = self.xmm(reg);
                    self.set_xmm(r, &v);
                }
            }
            _ => {
                let lin = self.mem_lin(rm, 16, !load)?;
                if aligned && lin & 15 != 0 {
                    return gp0();
                }
                if load {
                    let mut b = [0u8; 16];
                    self.read_lin(lin, &mut b)?;
                    self.set_xmm(reg, &b);
                } else {
                    let v = self.xmm(reg);
                    self.write_lin(lin, &v)?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::collections::BTreeMap;

    /// RAM below 1 MiB... and 0x10_0000.. ; MMIO at 0xff00_0000 (one
    /// page), recorded.
    struct Mem {
        ram: BTreeMap<u64, u8>,
        ram_top: u64,
        mmio: BTreeMap<u64, u8>,
    }

    const IO: u64 = 0xff00_0000;

    impl Mem {
        fn new() -> Self {
            Mem {
                ram: BTreeMap::new(),
                ram_top: 0x40_0000,
                mmio: BTreeMap::new(),
            }
        }
        fn is_ram(&self, gpa: u64) -> bool {
            gpa < self.ram_top
        }
        fn put(&mut self, gpa: u64, b: &[u8]) {
            for (k, x) in b.iter().enumerate() {
                self.ram.insert(gpa + k as u64, *x);
            }
        }
    }

    impl Bus for Mem {
        fn ram_read(&mut self, gpa: u64, buf: &mut [u8]) -> bool {
            if !self.is_ram(gpa) {
                return false;
            }
            for (k, b) in buf.iter_mut().enumerate() {
                *b = *self.ram.get(&(gpa + k as u64)).unwrap_or(&0);
            }
            true
        }
        fn ram_write(&mut self, gpa: u64, buf: &[u8]) -> bool {
            if !self.is_ram(gpa) {
                return false;
            }
            self.put(gpa, buf);
            true
        }
    }

    /// Run the instruction to the end, doing its MMIO accesses on `m.mmio`.
    fn run(cpu: &Cpu, m: &mut Mem) -> Outcome {
        let mut log = Vec::new();
        loop {
            match emulate(cpu, m, &log, 0) {
                Outcome::Mmio(mut r) => {
                    if r.write {
                        for k in 0..r.len as u64 {
                            m.mmio.insert(r.gpa + k, (r.data >> (8 * k)) as u8);
                        }
                    } else {
                        let mut v = 0u64;
                        for k in 0..r.len as u64 {
                            v |= (*m.mmio.get(&(r.gpa + k)).unwrap_or(&0) as u64) << (8 * k);
                        }
                        r.data = v;
                    }
                    log.push(r);
                }
                o => return o,
            }
        }
    }

    /// 64-bit code at 0x1000, identity-mapped flat (paging off is not
    /// long mode, so: 4-level tables at 0x2000 mapping the first 4 GiB with
    /// 1 GiB pages).
    fn cpu64(m: &mut Mem) -> Cpu {
        let mut c = Cpu::default();
        c.cr0 = CR0_PE | CR0_PG | CR0_WP | (1 << 5) | 2;
        c.cr4 = CR4_PAE | CR4_OSFXSR;
        c.efer = EFER_LMA | (1 << 8) | EFER_NXE;
        c.cr3 = 0x2000;
        m.put(0x2000, &(0x3000u64 | 7).to_le_bytes());
        for g in 0..4u64 {
            m.put(0x3000 + 8 * g, &((g << 30) | 0x87).to_le_bytes());
        }
        c.seg[CS] = Seg {
            l: true,
            p: true,
            s: true,
            ty: 0xb,
            sel: 8,
            ..Seg::default()
        };
        for s in [ES, SS, DS, FS, GS] {
            c.seg[s] = Seg {
                p: true,
                s: true,
                ty: 3,
                sel: 0x10,
                limit: 0xffff_ffff,
                ..Seg::default()
            };
        }
        c.rip = 0x1000;
        c.gpr[4] = 0x8000;
        c
    }

    fn done(o: Outcome) -> (Cpu, Effects) {
        match o {
            Outcome::Done(c, e) => (*c, e),
            o => panic!("not done: {:?}", o),
        }
    }

    fn mmio64(m: &Mem, off: u64) -> u64 {
        let mut v = 0;
        for k in 0..8 {
            v |= (*m.mmio.get(&(IO + off + k)).unwrap_or(&0) as u64) << (8 * k);
        }
        v
    }

    fn set_mmio64(m: &mut Mem, off: u64, v: u64) {
        for k in 0..8 {
            m.mmio.insert(IO + off + k, (v >> (8 * k)) as u8);
        }
    }

    #[test]
    fn mov_store_and_load() {
        let mut m = Mem::new();
        let mut c = cpu64(&mut m);
        // mov [rax], rbx ; rax = IO
        m.put(0x1000, &[0x48, 0x89, 0x18]);
        c.gpr[0] = IO;
        c.gpr[3] = 0x1122_3344_5566_7788;
        let (c2, _) = done(run(&c, &mut m));
        assert_eq!(mmio64(&m, 0), 0x1122_3344_5566_7788);
        assert_eq!(c2.rip, 0x1003);
        // mov ecx, [rax+4]
        m.put(0x1000, &[0x8b, 0x48, 0x04]);
        c.gpr[1] = u64::MAX;
        let (c2, _) = done(run(&c, &mut m));
        assert_eq!(c2.gpr[1], 0x1122_3344);
    }

    #[test]
    fn adc_and_sbb_to_mmio() {
        let mut m = Mem::new();
        let mut c = cpu64(&mut m);
        set_mmio64(&mut m, 0, 0x8400);
        // adc dword [rax], 1 with CF=1
        m.put(0x1000, &[0x83, 0x10, 0x01]);
        c.gpr[0] = IO;
        c.rflags |= FL_CF;
        let (c2, _) = done(run(&c, &mut m));
        assert_eq!(mmio64(&m, 0) & 0xffff_ffff, 0x8402);
        assert_eq!(c2.rflags & FL_CF, 0);
        // sbb dword [rax], 1 with CF=1
        m.put(0x1000, &[0x83, 0x18, 0x01]);
        done(run(&c, &mut m));
        assert_eq!(mmio64(&m, 0) & 0xffff_ffff, 0x8400);
    }

    #[test]
    fn rep_movsb_mmio_iterates() {
        let mut m = Mem::new();
        let mut c = cpu64(&mut m);
        m.put(0x9000, b"abcd");
        // rep movsb ; rsi = 0x9000, rdi = IO, rcx = 4
        m.put(0x1000, &[0xf3, 0xa4]);
        c.gpr[6] = 0x9000;
        c.gpr[7] = IO;
        c.gpr[1] = 4;
        for _ in 0..4 {
            let (c2, e) = done(run(&c, &mut m));
            c = c2;
            if !e.rep_more {
                break;
            }
        }
        assert_eq!(c.gpr[1], 0);
        assert_eq!(c.rip, 0x1002);
        assert_eq!(
            mmio64(&m, 0) & 0xffff_ffff,
            u32::from_le_bytes(*b"abcd") as u64
        );
    }

    #[test]
    fn push_and_pop_mmio() {
        let mut m = Mem::new();
        let mut c = cpu64(&mut m);
        set_mmio64(&mut m, 8, 0xdead_beef_0bad_f00d);
        // push qword [rax+8]
        m.put(0x1000, &[0xff, 0x70, 0x08]);
        c.gpr[0] = IO;
        let (c2, _) = done(run(&c, &mut m));
        assert_eq!(c2.gpr[4], 0x7ff8);
        let mut b = [0u8; 8];
        m.ram_read(0x7ff8, &mut b);
        assert_eq!(u64::from_le_bytes(b), 0xdead_beef_0bad_f00d);
        // pop qword [rax+16]
        m.put(0x1000, &[0x8f, 0x40, 0x10]);
        let mut c2 = c2;
        c2.rip = 0x1000;
        let (c3, _) = done(run(&c2, &mut m));
        assert_eq!(c3.gpr[4], 0x8000);
        assert_eq!(mmio64(&m, 16), 0xdead_beef_0bad_f00d);
    }

    #[test]
    fn xchg_xadd_cmpxchg() {
        let mut m = Mem::new();
        let mut c = cpu64(&mut m);
        c.gpr[0] = 0xfedc_ba98_7654_3210;
        c.gpr[3] = IO;
        set_mmio64(&mut m, 0, 0x0123_4567_89ab_cdef);
        // xchg al, [rbx]
        m.put(0x1000, &[0x86, 0x03]);
        let (c2, _) = done(run(&c, &mut m));
        assert_eq!(c2.gpr[0], 0xfedc_ba98_7654_32ef);
        assert_eq!(mmio64(&m, 0), 0x0123_4567_89ab_cd10);
        // xadd [rbx], rax
        set_mmio64(&mut m, 0, 5);
        c.gpr[0] = 7;
        m.put(0x1000, &[0x48, 0x0f, 0xc1, 0x03]);
        let (c2, _) = done(run(&c, &mut m));
        assert_eq!(c2.gpr[0], 5);
        assert_eq!(mmio64(&m, 0), 12);
        // cmpxchg [rbx], rcx with rax = 12: equal
        c.gpr[0] = 12;
        c.gpr[1] = 99;
        m.put(0x1000, &[0x48, 0x0f, 0xb1, 0x0b]);
        let (c2, _) = done(run(&c, &mut m));
        assert_eq!(mmio64(&m, 0), 99);
        assert!(c2.rflags & FL_ZF != 0);
    }

    #[test]
    fn sse_moves_and_alignment() {
        let mut m = Mem::new();
        let mut c = cpu64(&mut m);
        c.gpr[0] = IO;
        for k in 0..16 {
            c.fx[160 + 16 + k] = k as u8 + 1;
        }
        // movups [rax], xmm1
        m.put(0x1000, &[0x0f, 0x11, 0x08]);
        let (_, e) = done(run(&c, &mut m));
        assert!(!e.fx);
        assert_eq!(mmio64(&m, 0), 0x0807_0605_0403_0201);
        assert_eq!(mmio64(&m, 8), 0x100f_0e0d_0c0b_0a09);
        // movaps xmm2, [rax+1]: #GP
        m.put(0x1000, &[0x0f, 0x28, 0x50, 0x01]);
        assert!(matches!(
            run(&c, &mut m),
            Outcome::Exception { vector: GP, .. }
        ));
        // movdqu xmm2, [rax]
        m.put(0x1000, &[0xf3, 0x0f, 0x6f, 0x10]);
        let (c2, e) = done(run(&c, &mut m));
        assert!(e.fx);
        assert_eq!(c2.fx[160 + 32..160 + 48], c.fx[160 + 16..160 + 32]);
    }

    #[test]
    fn mul_div_and_de() {
        let mut m = Mem::new();
        let mut c = cpu64(&mut m);
        c.gpr[3] = IO;
        set_mmio64(&mut m, 0, 0);
        // div qword [rbx] by 0: #DE
        m.put(0x1000, &[0x48, 0xf7, 0x33]);
        assert!(matches!(
            run(&c, &mut m),
            Outcome::Exception { vector: DE, .. }
        ));
        set_mmio64(&mut m, 0, 3);
        c.gpr[0] = 10;
        c.gpr[2] = 0;
        let (c2, _) = done(run(&c, &mut m));
        assert_eq!((c2.gpr[0], c2.gpr[2]), (3, 1));
        // mul byte [rbx] : al = 10 * 3
        m.put(0x1000, &[0xf6, 0x23]);
        let (c2, _) = done(run(&c, &mut m));
        assert_eq!(c2.gpr[0] & 0xffff, 30);
    }

    #[test]
    fn bit_ops_reach_past_the_operand() {
        let mut m = Mem::new();
        let mut c = cpu64(&mut m);
        c.gpr[3] = IO;
        c.gpr[1] = 64 + 3;
        // btc [rbx], ecx (bit 67 = dword 2 bit 3)
        m.put(0x1000, &[0x0f, 0xbb, 0x0b]);
        done(run(&c, &mut m));
        assert_eq!(mmio64(&m, 8), 8);
    }

    #[test]
    fn shld_and_cmov_upper_half() {
        let mut m = Mem::new();
        let mut c = cpu64(&mut m);
        c.gpr[3] = IO;
        set_mmio64(&mut m, 0, 0x1234_5678);
        c.gpr[2] = 0xa000_0000;
        c.gpr[1] = 3;
        // shld [rbx], edx, cl
        m.put(0x1000, &[0x0f, 0xa5, 0x13]);
        done(run(&c, &mut m));
        assert_eq!(
            mmio64(&m, 0) & 0xffff_ffff,
            (0x1234_5678 << 3 | 5) & 0xffff_ffff
        );
        // cmovne eax, [rbx] with ZF=1: upper half cleared, no move
        c.gpr[0] = 0x1234_5678_1234_5678;
        c.rflags |= FL_ZF;
        m.put(0x1000, &[0x0f, 0x45, 0x03]);
        let (c2, _) = done(run(&c, &mut m));
        assert_eq!(c2.gpr[0], 0x1234_5678);
    }

    #[test]
    fn invlpg_of_a_noncanonical_address_does_nothing() {
        let mut m = Mem::new();
        let mut c = cpu64(&mut m);
        c.gpr[0] = 0xaaaa_0000_0000_1000;
        // invlpg [rax]
        m.put(0x1000, &[0x0f, 0x01, 0x38]);
        let (c2, e) = done(run(&c, &mut m));
        assert_eq!(e.invlpg, None);
        assert_eq!(c2.rip, 0x1003);
        c.gpr[0] = 0x2000;
        let (_, e) = done(run(&c, &mut m));
        assert_eq!(e.invlpg, Some(0x2000));
    }

    #[test]
    fn noncanonical_jmp_through_mmio() {
        let mut m = Mem::new();
        let mut c = cpu64(&mut m);
        c.gpr[3] = IO;
        set_mmio64(&mut m, 0, 0x8000_0000_0000_0000);
        // jmp [rbx]
        m.put(0x1000, &[0xff, 0x23]);
        match run(&c, &mut m) {
            Outcome::Exception { vector, error, cr2 } => {
                assert_eq!((vector, error, cr2), (GP, Some(0), None));
            }
            o => panic!("{:?}", o),
        }
    }

    #[test]
    fn fep_is_skipped() {
        let mut m = Mem::new();
        let c = cpu64(&mut m);
        let mut code = FEP.to_vec();
        // mov rcx, imm64
        code.extend_from_slice(&[0x48, 0xb9, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90]);
        m.put(0x1000, &code);
        let mut b = [0u8; 15];
        m.ram_read(0x1000, &mut b);
        assert!(is_fep(&b));
        let (c2, _) = done(emulate(&c, &mut m, &[], 5));
        assert_eq!(c2.gpr[1], 0x9090_9090_9090_9090);
        assert_eq!(c2.rip, 0x1000 + 15);
    }

    #[test]
    fn page_fault_on_a_write_to_a_read_only_page() {
        let mut m = Mem::new();
        let mut c = cpu64(&mut m);
        // Map 0x4000_0000 as 4 KiB read-only through new tables.
        m.put(0x3008, &(0x5000u64 | 7).to_le_bytes());
        m.put(0x5000, &(0x6000u64 | 7).to_le_bytes());
        m.put(0x6000, &(0x9000u64 | 1).to_le_bytes());
        c.gpr[0] = 0x4000_0000;
        // mov [rax], ebx
        m.put(0x1000, &[0x89, 0x18]);
        match run(&c, &mut m) {
            Outcome::Exception { vector, error, cr2 } => {
                assert_eq!(vector, PF);
                assert_eq!(error, Some(3));
                assert_eq!(cr2, Some(0x4000_0000));
            }
            o => panic!("{:?}", o),
        }
    }
}
