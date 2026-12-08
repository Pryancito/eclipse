//! What a vCPU exit needs the kernel to do with guest memory before user
//! space sees it: the MMIO access of a `mov` (decoded by
//! [`crate::fs::x86_insn`]) and string port I/O (INS/OUTS, REP or not).
//!
//! Guest memory is read through the guest's VMAR, by guest-physical
//! address; a guest-virtual address is translated by walking the guest's own
//! page tables (32-bit, PAE, 4- and 5-level), as KVM's emulator does.

use super::*;
use crate::fs::x86_insn::{self, AluKind, Extend, Mode, Op, RegId, Src};

/// What the last exit left for the next `KVM_RUN` to finish.
#[derive(Debug, Clone, Copy)]
pub(super) enum Pending {
    None,
    /// An `in` of this many bytes: its data is in the I/O page.
    IoIn(u8),
    /// A `mov` from MMIO: user space put the data in `kvm_run.mmio.data`.
    MmioRead {
        dst: RegId,
        dst_size: u8,
        size: u8,
        extend: Extend,
    },
    /// A read-modify-write of MMIO at `gpa`: combine the data with `src`,
    /// set the flags, and write the result back.
    MmioRmw {
        gpa: u64,
        size: u8,
        kind: AluKind,
        src: u64,
    },
    /// An ALU instruction reading MMIO: combine the data with `reg`.
    MmioAlu {
        reg: RegId,
        size: u8,
        kind: AluKind,
        mem_first: bool,
    },
    /// An INS: `bytes` of the I/O page go to guest-linear `lin`.
    StringIn {
        lin: u64,
        bytes: usize,
    },
}

const CR0_PG: u64 = 1 << 31;
const CR4_PSE: u64 = 1 << 4;
const CR4_PAE: u64 = 1 << 5;
const CR4_LA57: u64 = 1 << 12;
const EFER_LMA: u64 = 1 << 10;
const PTE_P: u64 = 1;
const PTE_PS: u64 = 1 << 7;
const ADDR_MASK: u64 = 0x000f_ffff_ffff_f000;

pub(super) fn long_code(s: &Sregs) -> bool {
    s.efer & EFER_LMA != 0 && s.cs.l != 0
}

pub(super) fn mode(s: &Sregs) -> Mode {
    Mode {
        long: long_code(s),
        db: s.cs.db != 0,
    }
}

pub(super) fn gprs(r: &Regs) -> [u64; 16] {
    [
        r.rax, r.rcx, r.rdx, r.rbx, r.rsp, r.rbp, r.rsi, r.rdi, r.r8, r.r9, r.r10, r.r11, r.r12,
        r.r13, r.r14, r.r15,
    ]
}

pub(super) fn set_gprs(r: &mut Regs, g: &[u64; 16]) {
    r.rax = g[0];
    r.rcx = g[1];
    r.rdx = g[2];
    r.rbx = g[3];
    r.rsp = g[4];
    r.rbp = g[5];
    r.rsi = g[6];
    r.rdi = g[7];
    r.r8 = g[8];
    r.r9 = g[9];
    r.r10 = g[10];
    r.r11 = g[11];
    r.r12 = g[12];
    r.r13 = g[13];
    r.r14 = g[14];
    r.r15 = g[15];
}

/// RIP after an instruction of `len` bytes, wrapped as the mode wraps it.
pub(super) fn advance(s: &Sregs, rip: u64, len: u64) -> u64 {
    let next = rip.wrapping_add(len);
    if long_code(s) {
        next
    } else if s.cs.db != 0 {
        next & 0xffff_ffff
    } else {
        next & 0xffff
    }
}

fn read_u64(guest: &Guest, gpa: u64) -> Option<u64> {
    let mut b = [0u8; 8];
    guest.vmar().read_memory(gpa as usize, &mut b).ok()?;
    Some(u64::from_le_bytes(b))
}

fn read_u32(guest: &Guest, gpa: u64) -> Option<u64> {
    let mut b = [0u8; 4];
    guest.vmar().read_memory(gpa as usize, &mut b).ok()?;
    Some(u32::from_le_bytes(b) as u64)
}

/// Guest-linear `lin` to guest-physical, through the guest's page tables.
pub(super) fn translate(guest: &Guest, s: &Sregs, lin: u64) -> Option<u64> {
    if s.cr0 & CR0_PG == 0 {
        return Some(lin & 0xffff_ffff);
    }
    if s.efer & EFER_LMA != 0 {
        let levels = if s.cr4 & CR4_LA57 != 0 { 5 } else { 4 };
        let mut table = s.cr3 & ADDR_MASK;
        for level in (1..=levels).rev() {
            let shift = 12 + 9 * (level - 1);
            let e = read_u64(guest, table + ((lin >> shift) & 0x1ff) * 8)?;
            if e & PTE_P == 0 {
                return None;
            }
            if (level == 2 || level == 3) && e & PTE_PS != 0 {
                let size = 1u64 << shift;
                return Some((e & ADDR_MASK & !(size - 1)) | (lin & (size - 1)));
            }
            table = e & ADDR_MASK;
        }
        return Some(table | (lin & 0xfff));
    }
    let lin = lin & 0xffff_ffff;
    if s.cr4 & CR4_PAE != 0 {
        let pdpte = read_u64(guest, (s.cr3 & 0xffff_ffe0) + ((lin >> 30) & 3) * 8)?;
        if pdpte & PTE_P == 0 {
            return None;
        }
        let pde = read_u64(guest, (pdpte & ADDR_MASK) + ((lin >> 21) & 0x1ff) * 8)?;
        if pde & PTE_P == 0 {
            return None;
        }
        if pde & PTE_PS != 0 {
            return Some((pde & ADDR_MASK & !0x1f_ffff) | (lin & 0x1f_ffff));
        }
        let pte = read_u64(guest, (pde & ADDR_MASK) + ((lin >> 12) & 0x1ff) * 8)?;
        if pte & PTE_P == 0 {
            return None;
        }
        return Some((pte & ADDR_MASK) | (lin & 0xfff));
    }
    let pde = read_u32(guest, (s.cr3 & 0xffff_f000) + ((lin >> 22) & 0x3ff) * 4)?;
    if pde & PTE_P == 0 {
        return None;
    }
    if pde & PTE_PS != 0 && s.cr4 & CR4_PSE != 0 {
        return Some((pde & 0xffc0_0000) | (lin & 0x3f_ffff));
    }
    let pte = read_u32(guest, (pde & 0xffff_f000) + ((lin >> 12) & 0x3ff) * 4)?;
    if pte & PTE_P == 0 {
        return None;
    }
    Some((pte & 0xffff_f000) | (lin & 0xfff))
}

/// Read guest-linear memory; how many bytes could be read (an instruction
/// fetch near an unmapped page reads what there is).
pub(super) fn read_linear(guest: &Guest, s: &Sregs, lin: u64, buf: &mut [u8]) -> usize {
    let mut done = 0;
    while done < buf.len() {
        let at = lin.wrapping_add(done as u64);
        let n = (PAGE_SIZE - (at as usize & (PAGE_SIZE - 1))).min(buf.len() - done);
        let Some(gpa) = translate(guest, s, at) else {
            break;
        };
        if guest
            .vmar()
            .read_memory(gpa as usize, &mut buf[done..done + n])
            .is_err()
        {
            break;
        }
        done += n;
    }
    done
}

pub(super) fn write_linear(guest: &Guest, s: &Sregs, lin: u64, buf: &[u8]) -> bool {
    let mut done = 0;
    while done < buf.len() {
        let at = lin.wrapping_add(done as u64);
        let n = (PAGE_SIZE - (at as usize & (PAGE_SIZE - 1))).min(buf.len() - done);
        let Some(gpa) = translate(guest, s, at) else {
            return false;
        };
        if guest
            .vmar()
            .write_memory(gpa as usize, &buf[done..done + n])
            .is_err()
        {
            return false;
        }
        done += n;
    }
    true
}

/// What an MMIO access turned into.
pub(super) enum Mmio {
    /// Write `len` bytes of `data` at the fault's address.
    Write { data: u64, len: u8 },
    /// Read `len` bytes; [`Pending::MmioRead`] finishes it.
    Read { len: u8, pending: Pending },
}

/// Decode the instruction at the guest's RIP that touched MMIO at `gpa`,
/// move RIP past it, and say what user space must do. `None` when it is
/// not one the decoder knows (the caller reports an emulation failure).
pub(super) fn mmio(guest: &Guest, hw: &mut Vcpu, gpa: u64) -> Option<Mmio> {
    let mut regs = hw.get_regs();
    let s = hw.get_sregs();
    let m = mode(&s);
    let lin = if m.long {
        regs.rip
    } else {
        s.cs.base.wrapping_add(regs.rip) & 0xffff_ffff
    };
    let mut bytes = [0u8; 15];
    let n = read_linear(guest, &s, lin, &mut bytes);
    let insn = x86_insn::decode(&bytes[..n], m)?;
    let g = gprs(&regs);
    let r = match insn.op {
        Op::Store { size, src } => Mmio::Write {
            data: match src {
                Src::Reg(r) => x86_insn::read_reg(&g, r, size),
                Src::Imm(v) => v,
            },
            len: size,
        },
        Op::Load {
            size,
            dst,
            dst_size,
            extend,
        } => Mmio::Read {
            len: size,
            pending: Pending::MmioRead {
                dst,
                dst_size,
                size,
                extend,
            },
        },
        Op::Alu {
            size,
            reg,
            kind,
            mem_first,
        } => Mmio::Read {
            len: size,
            pending: Pending::MmioAlu {
                reg,
                size,
                kind,
                mem_first,
            },
        },
        Op::Rmw { size, kind, src } => Mmio::Read {
            len: size,
            pending: Pending::MmioRmw {
                gpa,
                size,
                kind,
                src: match src {
                    Src::Reg(r) => x86_insn::read_reg(&g, r, size),
                    Src::Imm(v) => v,
                },
            },
        },
    };
    regs.rip = advance(&s, regs.rip, insn.len as u64);
    hw.set_regs(&regs);
    hw.set_interrupt_shadow(0);
    Some(r)
}

/// Finish an MMIO read with the `data` user space supplied. A
/// read-modify-write returns what to write back (to the same address, at
/// the same size).
pub(super) fn finish_mmio_read(hw: &mut Vcpu, p: Pending, data: u64) -> Option<u64> {
    match p {
        Pending::MmioRead {
            dst,
            dst_size,
            size,
            extend,
        } => {
            let mut regs = hw.get_regs();
            let mut g = gprs(&regs);
            x86_insn::write_load(&mut g, dst, dst_size, size, extend, data);
            set_gprs(&mut regs, &g);
            hw.set_regs(&regs);
        }
        Pending::MmioAlu {
            reg,
            size,
            kind,
            mem_first,
        } => {
            let mut regs = hw.get_regs();
            let mut g = gprs(&regs);
            let r = x86_insn::read_reg(&g, reg, size);
            let (a, b) = if mem_first { (data, r) } else { (r, data) };
            let (result, flags) = x86_insn::alu(kind, a, b, size);
            if kind.writes() {
                x86_insn::write_load(&mut g, reg, size, size, Extend::None, result);
                set_gprs(&mut regs, &g);
            }
            regs.rflags = (regs.rflags & !x86_insn::ALU_FLAGS) | flags;
            hw.set_regs(&regs);
        }
        Pending::MmioRmw {
            size, kind, src, ..
        } => {
            let mut regs = hw.get_regs();
            let (result, flags) = x86_insn::alu(kind, data, src, size);
            regs.rflags = (regs.rflags & !x86_insn::ALU_FLAGS) | flags;
            hw.set_regs(&regs);
            return kind.writes().then_some(result);
        }
        _ => {}
    }
    None
}

/// One chunk of INS / OUTS.
pub(super) struct StringChunk {
    /// Elements this exit moves (`kvm_run.io.count`).
    pub count: u32,
    /// OUTS: the data for the I/O page.
    pub out_data: Vec<u8>,
    /// INS: what the next `KVM_RUN` writes back.
    pub pending: Pending,
}

/// Do the guest-memory side of an INS/OUTS exit, at most a page of data at
/// a time: OUTS reads its source now, INS leaves where to write for the
/// next `KVM_RUN`. RSI/RDI and RCX move as the hardware would; RIP moves
/// past the instruction once REP has nothing left (otherwise the guest runs
/// it again, for the next chunk). `None` when the source cannot be read.
#[allow(clippy::too_many_arguments)]
pub(super) fn string_io(
    guest: &Guest,
    hw: &mut Vcpu,
    size: u8,
    out: bool,
    rep: bool,
    addr_size: u8,
    seg: u8,
    len: u8,
) -> Option<StringChunk> {
    let mut regs = hw.get_regs();
    let s = hw.get_sregs();
    let amask: u64 = match addr_size {
        2 => 0xffff,
        4 => 0xffff_ffff,
        _ => u64::MAX,
    };
    let total = if rep { regs.rcx & amask } else { 1 };
    if total == 0 {
        regs.rip = advance(&s, regs.rip, len as u64);
        hw.set_regs(&regs);
        return Some(StringChunk {
            count: 0,
            out_data: Vec::new(),
            pending: Pending::None,
        });
    }
    let down = regs.rflags & (1 << 10) != 0;
    let mut count = total.min((PAGE_SIZE / size as usize) as u64);
    if down {
        count = 1;
    }
    let bytes = (count * size as u64) as usize;
    let long = long_code(&s);
    let segs = [s.es, s.cs, s.ss, s.ds, s.fs, s.gs];
    let base = |i: u8| {
        let i = (i as usize).min(5);
        if long && i < 4 {
            0
        } else {
            segs[i].base
        }
    };
    let step = |reg: u64| {
        let moved = if down {
            (reg & amask).wrapping_sub(bytes as u64)
        } else {
            (reg & amask).wrapping_add(bytes as u64)
        };
        (reg & !amask) | (moved & amask)
    };
    let mut chunk = StringChunk {
        count: count as u32,
        out_data: Vec::new(),
        pending: Pending::None,
    };
    if out {
        let lin = base(seg).wrapping_add(regs.rsi & amask);
        let mut data = alloc::vec![0u8; bytes];
        if read_linear(guest, &s, lin, &mut data) != bytes {
            return None;
        }
        chunk.out_data = data;
        regs.rsi = step(regs.rsi);
    } else {
        let lin = base(0).wrapping_add(regs.rdi & amask);
        chunk.pending = Pending::StringIn { lin, bytes };
        regs.rdi = step(regs.rdi);
    }
    let left = total - count;
    if rep {
        regs.rcx = (regs.rcx & !amask) | (left & amask);
    }
    if left == 0 {
        regs.rip = advance(&s, regs.rip, len as u64);
    }
    hw.set_regs(&regs);
    if left == 0 {
        hw.set_interrupt_shadow(0);
    }
    Some(chunk)
}
