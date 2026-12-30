//! The verifier: whether a program may be loaded.
//!
//! Three passes, as Linux's:
//!
//! 1. Every instruction is one this kernel knows, with its reserved fields
//!    zero ([`check_encoding`]).
//! 2. The control flow: jumps land on instructions, nothing falls off the
//!    end, nothing is unreachable, and there is no back edge (no loop), so
//!    every run ends within `len` instructions ([`check_cfg`]).
//! 3. Every path is walked with what is known about each register
//!    ([`state`], [`crate::scalar`]): memory is touched only inside what a
//!    pointer was given, registers are read only once written, pointers do
//!    not leak to a caller who may not see them, and every ring buffer
//!    record is given back. A path that reaches a state already seen at a
//!    join is cut (exact equality, so it is always sound).
//!
//! The rules follow Linux's where Linux has one, including which caller
//! gets which: `capable` is `bpf_capable()` (`CAP_BPF` or `CAP_SYS_ADMIN`),
//! `leaks` is `bpf_allow_ptr_leaks()` (`CAP_PERFMON`), which also stands in
//! for Linux's Spectre bypass: an unprivileged program's pointer arithmetic
//! must stay inside its object at every step, not just at the access.

pub mod state;

use crate::ctx::{self, Access};
use crate::helpers::{self, Arg, Ret};
use crate::insn::*;
use crate::map::{self, Map};
use crate::scalar::Scalar;
use crate::{map_type, prog_type, Error, Result};
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use state::{Kind, Ptr, Reg, Slot, State};

/// `BPF_MAXINSNS`: the longest program an unprivileged caller may load.
pub const MAX_INSNS_UNPRIV: usize = 4096;
/// `BPF_COMPLEXITY_LIMIT_INSNS`: the longest program, and the most
/// instructions the walk may visit.
pub const MAX_INSNS: usize = 1_000_000;
/// The most paths waiting to be walked (`BPF_COMPLEXITY_LIMIT_JMP_SEQ`).
pub const MAX_PENDING: usize = 8192;
/// States kept at join points to cut paths, in all and per instruction.
const MAX_SEEN: usize = 16384;
const MAX_SEEN_PER_INSN: usize = 16;
/// The farthest a pointer may be moved: `BPF_MAX_VAR_OFF`.
const MAX_OFF: i64 = 1 << 29;

/// Who loads the program, and as what.
#[derive(Clone, Copy, Debug)]
pub struct Options {
    pub prog_type: u32,
    /// `bpf_capable()`.
    pub capable: bool,
    /// `bpf_allow_ptr_leaks()` (and `bypass_spec_v1`).
    pub leaks: bool,
}

/// A program that passed: its instructions with the map fds replaced by
/// indexes into `maps` (`imm` of the first half of a `LD_IMM64`).
#[derive(Debug)]
pub struct Program {
    pub prog_type: u32,
    pub insns: Vec<Insn>,
    pub maps: Vec<Arc<Map>>,
}

/// The verifier's log, as much as fits in `cap` bytes.
pub struct Log {
    pub text: String,
    cap: usize,
}

impl Log {
    pub fn new(cap: usize) -> Log {
        Log {
            text: String::new(),
            cap,
        }
    }

    pub fn line(&mut self, s: &str) {
        let room = self.cap.saturating_sub(self.text.len());
        if room == 0 {
            return;
        }
        let mut take = s.len().min(room.saturating_sub(1));
        while !s.is_char_boundary(take) {
            take -= 1;
        }
        self.text.push_str(&s[..take]);
        if self.text.len() < self.cap {
            self.text.push('\n');
        }
    }
}

/// Check `insns` and resolve its maps with `map_of(fd)`.
pub fn verify(
    insns: &[Insn],
    opts: &Options,
    map_of: &mut dyn FnMut(i32) -> Option<Arc<Map>>,
    log: &mut Log,
) -> Result<Program> {
    let limit = if opts.capable {
        MAX_INSNS
    } else {
        MAX_INSNS_UNPRIV
    };
    if insns.is_empty() || insns.len() > limit {
        return Err(Error::TooBig);
    }
    match opts.prog_type {
        prog_type::SOCKET_FILTER => {}
        prog_type::KPROBE | prog_type::TRACEPOINT if opts.capable => {}
        prog_type::KPROBE | prog_type::TRACEPOINT => return Err(Error::Perm),
        _ => return Err(Error::Inval),
    }
    let mut prog = Vec::new();
    prog.try_reserve_exact(insns.len())
        .map_err(|_| Error::NoMem)?;
    prog.extend_from_slice(insns);
    let mut maps: Vec<Arc<Map>> = Vec::new();
    let second = check_encoding(&mut prog, opts, &mut maps, map_of, log)?;
    check_cfg(&prog, &second, log)?;
    let mut v = Walk {
        insns: &prog,
        maps: &maps,
        opts,
        log,
        next_id: 1,
    };
    v.walk(&second)?;
    Ok(Program {
        prog_type: opts.prog_type,
        insns: prog,
        maps,
    })
}

fn fail(log: &mut Log, pc: usize, err: Error, msg: String) -> Error {
    log.line(&format!("{pc}: {msg}"));
    err
}

/// Pass 1. Answers which instructions are second halves of a `LD_IMM64`.
fn check_encoding(
    prog: &mut [Insn],
    opts: &Options,
    maps: &mut Vec<Arc<Map>>,
    map_of: &mut dyn FnMut(i32) -> Option<Arc<Map>>,
    log: &mut Log,
) -> Result<Vec<bool>> {
    let n = prog.len();
    let mut second = vec![false; n];
    let mut pc = 0;
    let bad = |log: &mut Log, pc: usize, i: &Insn| {
        fail(
            log,
            pc,
            Error::Inval,
            format!(
                "invalid insn code {:#04x} (reserved fields or unknown opcode)",
                i.code
            ),
        )
    };
    while pc < n {
        let i = prog[pc];
        if i.dst as usize >= NREGS || i.src as usize >= NREGS {
            return Err(fail(
                log,
                pc,
                Error::Inval,
                format!("invalid register r{}", i.dst.max(i.src)),
            ));
        }
        let ok = match i.class() {
            ALU | ALU64 => {
                let wide = i.class() == ALU64;
                match i.op() {
                    MOV => {
                        let offs: &[i16] = if wide { &[0, 8, 16, 32] } else { &[0, 8, 16] };
                        if i.src_x() {
                            i.imm == 0 && offs.contains(&i.off)
                        } else {
                            i.src == 0 && i.off == 0
                        }
                    }
                    NEG => !i.src_x() && i.src == 0 && i.imm == 0 && i.off == 0,
                    END => {
                        (!wide || !i.src_x())
                            && i.src == 0
                            && i.off == 0
                            && matches!(i.imm, 16 | 32 | 64)
                    }
                    ADD | SUB | MUL | DIV | OR | AND | LSH | RSH | MOD | XOR | ARSH => {
                        let off_ok = i.off == 0 || (matches!(i.op(), DIV | MOD) && i.off == 1);
                        let reg_ok = if i.src_x() { i.imm == 0 } else { i.src == 0 };
                        if off_ok && reg_ok && !i.src_x() {
                            let width = if wide { 64 } else { 32 };
                            if matches!(i.op(), LSH | RSH | ARSH) && !(0..width).contains(&i.imm) {
                                return Err(fail(
                                    log,
                                    pc,
                                    Error::Inval,
                                    format!("invalid shift {}", i.imm),
                                ));
                            }
                            if matches!(i.op(), DIV | MOD) && i.imm == 0 {
                                return Err(fail(log, pc, Error::Inval, "div by zero".into()));
                            }
                        }
                        off_ok && reg_ok
                    }
                    _ => false,
                }
            }
            JMP | JMP32 => match i.op() {
                JA if i.class() == JMP => i.src == 0 && i.dst == 0 && i.imm == 0 && !i.src_x(),
                JA => i.src == 0 && i.dst == 0 && i.off == 0 && !i.src_x(),
                CALL => {
                    if i.class() != JMP || i.src_x() || i.dst != 0 || i.off != 0 {
                        false
                    } else if i.src == PSEUDO_CALL {
                        return Err(fail(
                            log,
                            pc,
                            Error::Inval,
                            "bpf-to-bpf calls are not supported".into(),
                        ));
                    } else if i.src != 0 {
                        return Err(fail(
                            log,
                            pc,
                            Error::Inval,
                            "kernel function calls are not supported".into(),
                        ));
                    } else {
                        true
                    }
                }
                EXIT => {
                    i.class() == JMP
                        && !i.src_x()
                        && i.src == 0
                        && i.dst == 0
                        && i.off == 0
                        && i.imm == 0
                }
                JEQ | JGT | JGE | JSET | JNE | JSGT | JSGE | JLT | JLE | JSLT | JSLE => {
                    if i.src_x() {
                        i.imm == 0
                    } else {
                        i.src == 0
                    }
                }
                _ => false,
            },
            LDX => {
                let sx_ok = i.mode() == MEMSX && i.size_bytes() < 8;
                (i.mode() == MEM || sx_ok) && i.imm == 0
            }
            ST => i.mode() == MEM && i.src == 0,
            STX => match i.mode() {
                MEM => i.imm == 0,
                ATOMIC => {
                    let ops = [ADD as i32, OR as i32, AND as i32, XOR as i32];
                    matches!(i.size_bytes(), 4 | 8)
                        && (ops.contains(&(i.imm & !FETCH)) || i.imm == XCHG || i.imm == CMPXCHG)
                }
                _ => false,
            },
            LD => match i.mode() {
                IMM if i.size_bytes() == 8 => {
                    if pc + 1 >= n {
                        return Err(fail(
                            log,
                            pc,
                            Error::Inval,
                            "invalid bpf_ld_imm64 insn".into(),
                        ));
                    }
                    let hi = prog[pc + 1];
                    if hi.code != 0 || hi.dst != 0 || hi.src != 0 || hi.off != 0 || i.off != 0 {
                        return Err(fail(
                            log,
                            pc,
                            Error::Inval,
                            "invalid bpf_ld_imm64 insn".into(),
                        ));
                    }
                    match i.src {
                        0 => {}
                        PSEUDO_MAP_FD | PSEUDO_MAP_VALUE => {
                            let Some(m) = map_of(i.imm) else {
                                return Err(fail(
                                    log,
                                    pc,
                                    Error::BadFd,
                                    format!("fd {} is not pointing to valid bpf_map", i.imm),
                                ));
                            };
                            if i.src == PSEUDO_MAP_FD && hi.imm != 0 {
                                return Err(bad(log, pc, &i));
                            }
                            if i.src == PSEUDO_MAP_VALUE {
                                let direct =
                                    m.def.map_type == map_type::ARRAY && m.def.max_entries == 1;
                                if !direct || hi.imm < 0 || hi.imm as u32 >= m.def.value_size {
                                    return Err(fail(
                                        log,
                                        pc,
                                        Error::Inval,
                                        "invalid access to map value pointer".into(),
                                    ));
                                }
                            }
                            let idx = match maps.iter().position(|x| Arc::ptr_eq(x, &m)) {
                                Some(k) => k,
                                None => {
                                    if maps.len() >= 64 {
                                        return Err(fail(
                                            log,
                                            pc,
                                            Error::TooBig,
                                            "too many maps".into(),
                                        ));
                                    }
                                    maps.push(m);
                                    maps.len() - 1
                                }
                            };
                            prog[pc].imm = idx as i32;
                        }
                        _ => return Err(bad(log, pc, &i)),
                    }
                    second[pc + 1] = true;
                    pc += 2;
                    continue;
                }
                ABS | IND => {
                    if opts.prog_type != prog_type::SOCKET_FILTER {
                        return Err(fail(
                            log,
                            pc,
                            Error::Inval,
                            "BPF_LD_[ABS|IND] instructions not allowed for this program type"
                                .into(),
                        ));
                    }
                    i.size_bytes() < 8
                        && i.dst == 0
                        && i.off == 0
                        && (i.mode() == IND || i.src == 0)
                }
                _ => false,
            },
            _ => false,
        };
        if !ok {
            return Err(bad(log, pc, &i));
        }
        pc += 1;
    }
    Ok(second)
}

/// Where control goes after instruction `pc`.
fn successors(prog: &[Insn], pc: usize) -> ([Option<i64>; 2], usize) {
    let i = &prog[pc];
    let next = pc as i64 + 1;
    match i.class() {
        JMP | JMP32 => match i.op() {
            EXIT => ([None, None], 0),
            CALL => ([Some(next), None], 1),
            JA => {
                let off = if i.class() == JMP {
                    i.off as i64
                } else {
                    i.imm as i64
                };
                ([Some(next + off), None], 1)
            }
            _ => ([Some(next), Some(next + i.off as i64)], 2),
        },
        LD if i.is_ld_imm64() => ([Some(next + 1), None], 1),
        _ => ([Some(next), None], 1),
    }
}

/// Pass 2.
fn check_cfg(prog: &[Insn], second: &[bool], log: &mut Log) -> Result<()> {
    let n = prog.len();
    // 0 unseen, 1 on the DFS path, 2 done.
    let mut color = vec![0u8; n];
    let mut stack: Vec<(usize, usize)> = Vec::new();
    stack
        .try_reserve(n.min(MAX_PENDING * 2))
        .map_err(|_| Error::NoMem)?;
    color[0] = 1;
    stack.push((0, 0));
    while let Some(&(pc, k)) = stack.last() {
        let (succ, count) = successors(prog, pc);
        if k >= count {
            color[pc] = 2;
            stack.pop();
            continue;
        }
        stack.last_mut().unwrap().1 += 1;
        let t = succ[k].unwrap();
        if t < 0 || t as usize >= n || second[t as usize] {
            return Err(fail(
                log,
                pc,
                Error::Inval,
                format!("jump out of range from insn {pc} to {t}"),
            ));
        }
        let t = t as usize;
        match color[t] {
            0 => {
                color[t] = 1;
                stack.push((t, 0));
            }
            1 => {
                return Err(fail(
                    log,
                    pc,
                    Error::Inval,
                    format!("back-edge from insn {pc} to {t}"),
                ));
            }
            _ => {}
        }
    }
    for (pc, &c) in color.iter().enumerate() {
        if c == 0 && !second[pc] {
            return Err(fail(
                log,
                pc,
                Error::Inval,
                format!("unreachable insn {pc}"),
            ));
        }
    }
    Ok(())
}

struct Walk<'a> {
    insns: &'a [Insn],
    maps: &'a [Arc<Map>],
    opts: &'a Options,
    log: &'a mut Log,
    next_id: u32,
}

/// What a helper call has learnt from its arguments so far.
#[derive(Default)]
struct Meta {
    map: Option<u16>,
    /// The register of a memory argument whose size comes next.
    mem: Option<(usize, bool)>,
    alloc_size: Option<u64>,
    release: Option<u32>,
}

/// How a memory access goes through a pointer.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Way {
    Read,
    Write,
}

impl Walk<'_> {
    fn err(&mut self, pc: usize, e: Error, msg: String) -> Error {
        fail(
            self.log,
            pc,
            e,
            format!("{}: {}", describe(&self.insns[pc]), msg),
        )
    }

    fn new_id(&mut self) -> u32 {
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.next_id
    }

    fn walk(&mut self, second: &[bool]) -> Result<()> {
        let n = self.insns.len();
        // Join points: targets of jumps (where paths meet).
        let mut join = vec![false; n];
        for pc in 0..n {
            if second[pc] {
                continue;
            }
            let (succ, count) = successors(self.insns, pc);
            let i = &self.insns[pc];
            let ja = matches!(i.class(), JMP | JMP32) && i.op() == JA;
            if count == 2 || ja {
                for t in succ.iter().flatten() {
                    join[*t as usize] = true;
                }
            }
        }
        let mut seen: Vec<Vec<State>> = Vec::new();
        seen.try_reserve_exact(n).map_err(|_| Error::NoMem)?;
        seen.resize_with(n, Vec::new);
        let mut seen_total = 0usize;
        let mut pending: Vec<(usize, State)> = Vec::new();
        pending.push((0, State::entry()));
        let mut visited = 0usize;
        while let Some((mut pc, mut st)) = pending.pop() {
            loop {
                visited += 1;
                if visited > MAX_INSNS {
                    return Err(fail(
                        self.log,
                        pc,
                        Error::TooBig,
                        format!("BPF program is too large. Processed {visited} insn"),
                    ));
                }
                if join[pc] {
                    if seen[pc].contains(&st) {
                        break;
                    }
                    if seen_total < MAX_SEEN && seen[pc].len() < MAX_SEEN_PER_INSN {
                        seen[pc].push(st.clone());
                        seen_total += 1;
                    }
                }
                match self.step(pc, &mut st)? {
                    Next::Exit => break,
                    Next::Go(t) => pc = t,
                    Next::Both(t, other) => {
                        if pending.len() >= MAX_PENDING {
                            return Err(fail(
                                self.log,
                                pc,
                                Error::TooBig,
                                format!("The sequence of {} jumps is too complex.", pending.len()),
                            ));
                        }
                        pending.try_reserve(1).map_err(|_| Error::NoMem)?;
                        pending.push((t, *other));
                        pc += 1;
                    }
                }
            }
        }
        Ok(())
    }

    fn read_reg(&mut self, pc: usize, st: &State, r: u8) -> Result<Reg> {
        let v = st.regs[r as usize];
        if v == Reg::NotInit {
            return Err(self.err(pc, Error::Acces, format!("R{r} !read_ok")));
        }
        Ok(v)
    }

    fn write_reg(&mut self, pc: usize, st: &mut State, r: u8, v: Reg) -> Result<()> {
        if r == FP {
            return Err(self.err(pc, Error::Acces, "frame pointer is read only".into()));
        }
        st.regs[r as usize] = v;
        Ok(())
    }

    fn step(&mut self, pc: usize, st: &mut State) -> Result<Next> {
        let i = self.insns[pc];
        match i.class() {
            ALU | ALU64 => {
                self.alu(pc, st, &i)?;
                Ok(Next::Go(pc + 1))
            }
            LDX => {
                let p = self.read_reg(pc, st, i.src)?;
                let v = self.mem(pc, st, p, i.src, i.off, i.size_bytes(), Way::Read, None)?;
                let v = if i.mode() == MEMSX {
                    match v {
                        Reg::Scalar(_) => Reg::Scalar(sign_range(i.size_bytes())),
                        other => other,
                    }
                } else {
                    v
                };
                self.write_reg(pc, st, i.dst, v)?;
                Ok(Next::Go(pc + 1))
            }
            ST | STX => {
                let p = self.read_reg(pc, st, i.dst)?;
                if i.class() == STX && i.mode() == ATOMIC {
                    self.atomic(pc, st, &i, p)?;
                    return Ok(Next::Go(pc + 1));
                }
                let v = if i.class() == ST {
                    Reg::konst(i.imm as i64 as u64)
                } else {
                    self.read_reg(pc, st, i.src)?
                };
                self.mem(pc, st, p, i.dst, i.off, i.size_bytes(), Way::Write, Some(v))?;
                Ok(Next::Go(pc + 1))
            }
            LD => {
                if i.is_ld_imm64() {
                    let hi = self.insns[pc + 1].imm as u32 as u64;
                    let v = match i.src {
                        0 => Reg::konst((i.imm as u32 as u64) | (hi << 32)),
                        PSEUDO_MAP_FD => Reg::Ptr(Ptr {
                            kind: Kind::MapPtr(i.imm as u16),
                            off: Scalar::konst(0),
                            id: 0,
                            ref_id: 0,
                            null: false,
                        }),
                        _ => Reg::Ptr(Ptr {
                            kind: Kind::MapValue(i.imm as u16),
                            off: Scalar::konst(hi),
                            id: 0,
                            ref_id: 0,
                            null: false,
                        }),
                    };
                    self.write_reg(pc, st, i.dst, v)?;
                    return Ok(Next::Go(pc + 2));
                }
                // LD_ABS / LD_IND: r6 is the context, and a packet load that
                // falls outside the packet ends the program, with 0.
                match st.regs[6] {
                    Reg::Ptr(Ptr {
                        kind: Kind::Ctx,
                        off,
                        ..
                    }) if off.as_const() == Some(0) => {}
                    _ => {
                        return Err(self.err(
                            pc,
                            Error::Acces,
                            "at the time of BPF_LD_ABS|IND R6 != pointer to skb".into(),
                        ))
                    }
                }
                if !st.refs.is_empty() {
                    return Err(self.err(
                        pc,
                        Error::Acces,
                        "BPF_LD_[ABS|IND] cannot be mixed with references held".into(),
                    ));
                }
                if i.mode() == IND {
                    match self.read_reg(pc, st, i.src)? {
                        Reg::Scalar(_) => {}
                        _ => {
                            return Err(self.err(
                                pc,
                                Error::Acces,
                                format!("R{} pointer as packet offset", i.src),
                            ))
                        }
                    }
                }
                st.regs[1..=5].fill(Reg::NotInit);
                st.regs[0] = Reg::Scalar(Scalar::width(i.size_bytes()));
                Ok(Next::Go(pc + 1))
            }
            _ => self.jump(pc, st, &i),
        }
    }

    /// An ALU instruction.
    fn alu(&mut self, pc: usize, st: &mut State, i: &Insn) -> Result<()> {
        let wide = i.class() == ALU64;
        let op = i.op();
        if i.dst == FP {
            return Err(self.err(pc, Error::Acces, "frame pointer is read only".into()));
        }
        let src = if op == END {
            // `BPF_TO_BE` sets the source bit, but there is no source.
            Reg::konst(i.imm as u64)
        } else if i.src_x() {
            self.read_reg(pc, st, i.src)?
        } else if wide {
            Reg::konst(i.imm as i64 as u64)
        } else {
            Reg::konst(i.imm as u32 as u64)
        };
        if op == MOV {
            let v = match src {
                Reg::Scalar(s) => Reg::Scalar(self.fold(op, i, s, s, wide)),
                Reg::Ptr(_) if wide && i.off == 0 => src,
                Reg::Ptr(_) if self.opts.leaks => Reg::unknown(),
                Reg::Ptr(_) => {
                    return Err(self.err(
                        pc,
                        Error::Acces,
                        format!("R{} partial copy of pointer", i.src),
                    ));
                }
                Reg::NotInit => unreachable!(),
            };
            st.regs[i.dst as usize] = v;
            return Ok(());
        }
        let dst = self.read_reg(pc, st, i.dst)?;
        let out = match (dst, src) {
            (Reg::Scalar(a), Reg::Scalar(b)) => Reg::Scalar(self.fold(op, i, a, b, wide)),
            (Reg::Ptr(p), Reg::Scalar(b)) if wide && matches!(op, ADD | SUB) => {
                Reg::Ptr(self.ptr_arith(pc, p, b, op == SUB)?)
            }
            (Reg::Scalar(a), Reg::Ptr(p)) if wide && op == ADD => {
                Reg::Ptr(self.ptr_arith(pc, p, a, false)?)
            }
            (Reg::Ptr(_), Reg::Ptr(_)) if wide && op == SUB && self.opts.leaks => Reg::unknown(),
            (Reg::Ptr(p), _) | (_, Reg::Ptr(p)) => {
                let what = if !wide {
                    "32-bit pointer arithmetic prohibited".into()
                } else {
                    format!(
                        "pointer arithmetic with this operator on {} prohibited",
                        p.name()
                    )
                };
                return Err(self.err(pc, Error::Acces, what));
            }
            _ => unreachable!(),
        };
        st.regs[i.dst as usize] = out;
        Ok(())
    }

    /// The scalar result of `op`: exact when both sides are known.
    fn fold(&self, op: u8, i: &Insn, a: Scalar, b: Scalar, wide: bool) -> Scalar {
        if op == END {
            let width = i.imm as u32;
            if let Some(x) = a.as_const() {
                let r = if wide {
                    crate::alu::bswap(x, width)
                } else {
                    crate::alu::endian(x, width, i.src_x())
                };
                return Scalar::konst(r);
            }
            // `BPF_TO_LE` of 64 bits on a little-endian machine leaves the
            // value as it was; everything else is any value of the width.
            if !wide && width == 64 && !i.src_x() {
                return a;
            }
            return Scalar::width(width as usize / 8);
        }
        let b = if op == NEG { a } else { b };
        if let (Some(x), Some(y)) = (a.as_const(), b.as_const()) {
            let r = if wide {
                crate::alu::alu64(op, i.off, x, y)
            } else {
                crate::alu::alu32(op, i.off, x, y, false)
            };
            return Scalar::konst(r);
        }
        if wide {
            a.alu64(op, i.off, b)
        } else {
            a.alu32(op, i.off, b)
        }
    }

    /// `ptr += s` (or `-=`).
    fn ptr_arith(&mut self, pc: usize, p: Ptr, s: Scalar, sub: bool) -> Result<Ptr> {
        if p.null {
            return Err(self.err(
                pc,
                Error::Acces,
                format!(
                    "pointer arithmetic on {} prohibited, null-check it first",
                    p.name()
                ),
            ));
        }
        if let Kind::MapPtr(_) = p.kind {
            return Err(self.err(
                pc,
                Error::Acces,
                "pointer arithmetic on map_ptr prohibited".into(),
            ));
        }
        if s.smin < -MAX_OFF || s.smax > MAX_OFF {
            return Err(self.err(
                pc,
                Error::Acces,
                format!("math between {} pointer and register with unbounded min/max value is not allowed", p.name()),
            ));
        }
        if matches!(p.kind, Kind::Stack | Kind::Ctx) && s.as_const().is_none() {
            return Err(self.err(
                pc,
                Error::Acces,
                format!("variable {} access prohibited", p.name()),
            ));
        }
        let s = if sub {
            Scalar::srange(-s.smax, -s.smin)
        } else {
            Scalar::srange(s.smin, s.smax)
        };
        let off = match (
            p.off.smin.checked_add(s.smin),
            p.off.smax.checked_add(s.smax),
        ) {
            (Some(lo), Some(hi)) if lo >= -MAX_OFF && hi <= MAX_OFF => Scalar::srange(lo, hi),
            _ => {
                return Err(self.err(
                    pc,
                    Error::Acces,
                    format!("{} pointer offset out of range", p.name()),
                ));
            }
        };
        if !self.opts.leaks {
            // No speculation past the object: every step stays inside.
            let (lo, hi) = match p.kind {
                Kind::Stack => (-(STACK_SIZE as i64), 0),
                Kind::MapValue(m) => (0, self.maps[m as usize].def.value_size as i64),
                Kind::Alloc(size) => (0, size as i64),
                _ => (i64::MIN, i64::MAX),
            };
            if off.smin < lo || off.smax > hi {
                return Err(self.err(
                    pc,
                    Error::Acces,
                    format!(
                        "pointer arithmetic of {} goes out of range, prohibited for !root",
                        p.name()
                    ),
                ));
            }
        }
        Ok(Ptr { off, id: 0, ..p })
    }

    /// A load (`Way::Read`, answering the loaded register) or a store of
    /// `value` through `p` (register `r`) at `off`.
    #[allow(clippy::too_many_arguments)]
    fn mem(
        &mut self,
        pc: usize,
        st: &mut State,
        p: Reg,
        r: u8,
        off: i16,
        size: usize,
        way: Way,
        value: Option<Reg>,
    ) -> Result<Reg> {
        let p = match p {
            Reg::Ptr(p) if !p.null => p,
            Reg::Ptr(p) => {
                return Err(self.err(
                    pc,
                    Error::Acces,
                    format!("R{r} invalid mem access '{}'", p.name()),
                ));
            }
            _ => {
                return Err(self.err(
                    pc,
                    Error::Acces,
                    format!("R{r} invalid mem access 'scalar'"),
                ))
            }
        };
        let leaks = self.opts.leaks;
        if let Some(Reg::Ptr(_)) = value {
            let into_stack = p.kind == Kind::Stack && size == 8;
            if !into_stack && !leaks {
                return Err(self.err(
                    pc,
                    Error::Acces,
                    format!("R{} leaks addr into mem", self.insns[pc].src),
                ));
            }
            if p.kind == Kind::Ctx {
                return Err(self.err(pc, Error::Acces, "pointer stored into ctx".into()));
            }
        }
        match p.kind {
            Kind::Stack => {
                let base = p.fixed_off().unwrap();
                let at = base + off as i64;
                if at < -(STACK_SIZE as i64) || at + size as i64 > 0 {
                    return Err(self.err(
                        pc,
                        Error::Acces,
                        format!("invalid stack off={at} size={size}"),
                    ));
                }
                if at % size as i64 != 0 {
                    return Err(self.err(
                        pc,
                        Error::Acces,
                        format!("misaligned stack access off {at} size {size}"),
                    ));
                }
                self.stack_access(pc, st, at, size, way, value)
            }
            Kind::Ctx => {
                let at = p.fixed_off().unwrap() + off as i64;
                let acc = if way == Way::Read {
                    Access::Read
                } else {
                    Access::Write
                };
                if !ctx::valid(self.opts.prog_type, at, size, acc) {
                    return Err(self.err(
                        pc,
                        Error::Acces,
                        format!("invalid bpf_context access off={at} size={size}"),
                    ));
                }
                Ok(Reg::Scalar(Scalar::width(size)))
            }
            Kind::MapPtr(_) => Err(self.err(
                pc,
                Error::Acces,
                format!("R{r} invalid mem access 'map_ptr'"),
            )),
            Kind::MapValue(m) => {
                let def = self.maps[m as usize].def;
                if way == Way::Write && def.flags & map::F_RDONLY_PROG != 0 {
                    return Err(self.err(pc, Error::Acces, "write into map forbidden".into()));
                }
                if way == Way::Read && def.flags & map::F_WRONLY_PROG != 0 {
                    return Err(self.err(pc, Error::Acces, "read from map forbidden".into()));
                }
                self.range(pc, p, off, size, def.value_size as i64, "map value")?;
                Ok(Reg::Scalar(Scalar::width(size)))
            }
            Kind::Alloc(len) => {
                self.range(pc, p, off, size, len as i64, "alloc mem")?;
                Ok(Reg::Scalar(Scalar::width(size)))
            }
        }
    }

    /// `[p.off + off, p.off + off + size)` inside `[0, len)`.
    fn range(
        &mut self,
        pc: usize,
        p: Ptr,
        off: i16,
        size: usize,
        len: i64,
        what: &str,
    ) -> Result<()> {
        let lo = p.off.smin + off as i64;
        let hi = p.off.smax + off as i64 + size as i64;
        if lo < 0 || hi > len {
            return Err(self.err(
                pc,
                Error::Acces,
                format!(
                    "invalid access to {what}, size={len} off=[{lo}, {}] access_size={size}",
                    hi - size as i64
                ),
            ));
        }
        Ok(())
    }

    fn stack_access(
        &mut self,
        pc: usize,
        st: &mut State,
        at: i64,
        size: usize,
        way: Way,
        value: Option<Reg>,
    ) -> Result<Reg> {
        let slot_i = ((-at - 1) / 8) as usize;
        let slot_lo = -(slot_i as i64 + 1) * 8;
        let first = (at - slot_lo) as u32;
        let bits = (((1u32 << size) - 1) << first) as u8;
        let slot = st.slot(slot_i);
        let leaks = self.opts.leaks;
        match way {
            Way::Write => {
                let v = value.unwrap();
                if size == 8 {
                    st.set_slot(slot_i, Slot::Spill(v));
                    return Ok(Reg::NotInit);
                }
                if let Slot::Spill(Reg::Ptr(_)) = slot {
                    if !leaks {
                        return Err(self.err(
                            pc,
                            Error::Acces,
                            "attempt to corrupt spilled pointer on stack".into(),
                        ));
                    }
                }
                let new = match slot {
                    Slot::Spill(_) => 0xff,
                    Slot::Bytes(m) => m | bits,
                };
                st.set_slot(slot_i, Slot::Bytes(new));
                Ok(Reg::NotInit)
            }
            Way::Read => match slot {
                Slot::Spill(r) if size == 8 => Ok(r),
                Slot::Spill(Reg::Scalar(_)) => Ok(Reg::Scalar(Scalar::width(size))),
                Slot::Spill(Reg::Ptr(_)) if leaks => Ok(Reg::Scalar(Scalar::width(size))),
                Slot::Spill(_) => Err(self.err(
                    pc,
                    Error::Acces,
                    format!("invalid size of register fill off={at}"),
                )),
                Slot::Bytes(m) if m & bits == bits => Ok(Reg::Scalar(Scalar::width(size))),
                Slot::Bytes(_) => Err(self.err(
                    pc,
                    Error::Acces,
                    format!("invalid read from stack off {at}+0 size {size}"),
                )),
            },
        }
    }

    fn atomic(&mut self, pc: usize, st: &mut State, i: &Insn, p: Reg) -> Result<()> {
        let size = i.size_bytes();
        let v = self.read_reg(pc, st, i.src)?;
        if v.is_ptr() {
            return Err(self.err(pc, Error::Acces, format!("R{} leaks addr into mem", i.src)));
        }
        if i.imm == CMPXCHG {
            match self.read_reg(pc, st, 0)? {
                Reg::Scalar(_) => {}
                _ => return Err(self.err(pc, Error::Acces, "R0 leaks addr into mem".into())),
            }
        }
        let fixed = match p {
            Reg::Ptr(q)
                if !q.null
                    && matches!(q.kind, Kind::Stack | Kind::MapValue(_) | Kind::Alloc(_)) =>
            {
                q.fixed_off()
            }
            _ => None,
        };
        let Some(base) = fixed else {
            return Err(self.err(
                pc,
                Error::Acces,
                "BPF_ATOMIC needs a stack, map value or alloc mem pointer at a fixed offset".into(),
            ));
        };
        if (base + i.off as i64) % size as i64 != 0 {
            return Err(self.err(pc, Error::Acces, "misaligned atomic access".into()));
        }
        // It reads, then writes.
        self.mem(pc, st, p, i.dst, i.off, size, Way::Read, None)?;
        self.mem(
            pc,
            st,
            p,
            i.dst,
            i.off,
            size,
            Way::Write,
            Some(Reg::unknown()),
        )?;
        if i.imm & FETCH != 0 {
            let r = if i.imm == CMPXCHG { 0 } else { i.src };
            st.regs[r as usize] = Reg::Scalar(Scalar::width(size));
        }
        Ok(())
    }

    fn jump(&mut self, pc: usize, st: &mut State, i: &Insn) -> Result<Next> {
        let wide = i.class() == JMP;
        match i.op() {
            JA => {
                let off = if wide { i.off as i64 } else { i.imm as i64 };
                return Ok(Next::Go((pc as i64 + 1 + off) as usize));
            }
            EXIT => {
                match self.read_reg(pc, st, 0)? {
                    Reg::Scalar(_) => {}
                    _ => {
                        return Err(self.err(
                            pc,
                            Error::Acces,
                            "R0 leaks addr as return value".into(),
                        ))
                    }
                }
                if let Some(r) = st.refs.first() {
                    return Err(self.err(pc, Error::Acces, format!("Unreleased reference id={r}")));
                }
                return Ok(Next::Exit);
            }
            CALL => {
                self.call(pc, st, i.imm)?;
                return Ok(Next::Go(pc + 1));
            }
            _ => {}
        }
        let target = (pc as i64 + 1 + i.off as i64) as usize;
        let op = i.op();
        let a = self.read_reg(pc, st, i.dst)?;
        let b = if i.src_x() {
            self.read_reg(pc, st, i.src)?
        } else if wide {
            Reg::konst(i.imm as i64 as u64)
        } else {
            Reg::konst(i.imm as u32 as u64)
        };
        match (a, b) {
            (Reg::Scalar(x), Reg::Scalar(y)) => {
                let fits = |s: &Scalar| s.umax <= u32::MAX as u64;
                let unsigned = matches!(op, JEQ | JNE | JGT | JGE | JLT | JLE | JSET);
                let as_wide = wide || (unsigned && fits(&x) && fits(&y));
                if !as_wide {
                    // 32-bit compare of values we can't see as 32-bit
                    // numbers: decide only when both are known.
                    if let (Some(u), Some(v)) = (x.as_const(), y.as_const()) {
                        let t = crate::alu::jump_taken(op, u, v, false);
                        return Ok(Next::Go(if t { target } else { pc + 1 }));
                    }
                    let other = st.clone();
                    return Ok(Next::Both(target, alloc::boxed::Box::new(other)));
                }
                match x.compare(op, &y) {
                    Some(true) => Ok(Next::Go(target)),
                    Some(false) => Ok(Next::Go(pc + 1)),
                    None => {
                        let taken = x.refine(op, y, true);
                        let not = x.refine(op, y, false);
                        let apply = |st: &mut State, (nx, ny): (Scalar, Scalar)| {
                            st.regs[i.dst as usize] = Reg::Scalar(nx);
                            if i.src_x() {
                                st.regs[i.src as usize] = Reg::Scalar(ny);
                            }
                        };
                        match (taken, not) {
                            (Some(t), Some(f)) => {
                                let mut other = st.clone();
                                apply(&mut other, t);
                                apply(st, f);
                                Ok(Next::Both(target, alloc::boxed::Box::new(other)))
                            }
                            (Some(t), None) => {
                                apply(st, t);
                                Ok(Next::Go(target))
                            }
                            (None, Some(f)) => {
                                apply(st, f);
                                Ok(Next::Go(pc + 1))
                            }
                            // Neither: the path itself cannot happen.
                            (None, None) => Ok(Next::Exit),
                        }
                    }
                }
            }
            (Reg::Ptr(p), Reg::Scalar(y)) | (Reg::Scalar(y), Reg::Ptr(p))
                if wide && matches!(op, JEQ | JNE) && y.as_const() == Some(0) =>
            {
                // `if (p == NULL)`: settles a maybe-NULL pointer.
                let eq_taken = op == JEQ;
                if p.null {
                    let mut other = st.clone();
                    // The taken branch of JEQ is the NULL one.
                    other.mark_null(p.id, eq_taken);
                    st.mark_null(p.id, !eq_taken);
                    Ok(Next::Both(target, alloc::boxed::Box::new(other)))
                } else {
                    // Never NULL: `==` never taken, `!=` always.
                    Ok(Next::Go(if eq_taken { pc + 1 } else { target }))
                }
            }
            _ if self.opts.leaks => {
                let other = st.clone();
                Ok(Next::Both(target, alloc::boxed::Box::new(other)))
            }
            _ => Err(self.err(
                pc,
                Error::Acces,
                format!("R{} pointer comparison prohibited", i.dst),
            )),
        }
    }

    fn call(&mut self, pc: usize, st: &mut State, id: i32) -> Result<()> {
        let Some(proto) = helpers::proto(id, self.opts.prog_type, self.opts.capable) else {
            return Err(self.err(pc, Error::Inval, format!("invalid func unknown#{id}")));
        };
        let mut meta = Meta::default();
        for (k, arg) in proto.args.iter().enumerate() {
            let r = (k + 1) as u8;
            if *arg == Arg::None {
                continue;
            }
            let v = self.read_reg(pc, st, r)?;
            match *arg {
                Arg::None => {}
                Arg::Map { ring } => match v {
                    Reg::Ptr(Ptr {
                        kind: Kind::MapPtr(m),
                        ..
                    }) => {
                        if self.maps[m as usize].is_ring() != ring {
                            return Err(self.err(
                                pc,
                                Error::Acces,
                                format!(
                                    "cannot pass map_type {} into func#{id}",
                                    self.maps[m as usize].def.map_type
                                ),
                            ));
                        }
                        if matches!(id, helpers::MAP_UPDATE_ELEM | helpers::MAP_DELETE_ELEM)
                            && self.maps[m as usize].def.flags & map::F_RDONLY_PROG != 0
                        {
                            return Err(self.err(
                                pc,
                                Error::Acces,
                                "write into map forbidden".into(),
                            ));
                        }
                        meta.map = Some(m);
                    }
                    _ => {
                        return Err(self.err(
                            pc,
                            Error::Acces,
                            format!("R{r} type={:?} expected=map_ptr", kind_of(&v)),
                        ))
                    }
                },
                Arg::Key | Arg::Value => {
                    let m = &self.maps[meta.map.unwrap() as usize];
                    let size = if *arg == Arg::Key {
                        m.def.key_size
                    } else {
                        m.def.value_size
                    } as u64;
                    self.helper_mem(pc, st, r, v, Scalar::konst(size), Way::Read)?;
                }
                Arg::Mem => meta.mem = Some((r as usize, false)),
                Arg::UninitMem => meta.mem = Some((r as usize, true)),
                Arg::Size => {
                    let s = match v {
                        Reg::Scalar(s) => s,
                        _ => {
                            return Err(self.err(
                                pc,
                                Error::Acces,
                                format!("R{r} is not a scalar size"),
                            ))
                        }
                    };
                    if s.umin == 0 {
                        return Err(self.err(
                            pc,
                            Error::Acces,
                            format!("R{r} invalid zero-sized read"),
                        ));
                    }
                    if s.umax > MAX_OFF as u64 {
                        return Err(self.err(
                            pc,
                            Error::Acces,
                            format!("R{r} unbounded memory access"),
                        ));
                    }
                    let (mr, write) = meta.mem.take().unwrap();
                    let way = if write { Way::Write } else { Way::Read };
                    let p = st.regs[mr];
                    self.helper_mem(pc, st, mr as u8, p, s, way)?;
                }
                Arg::ConstAllocSize => match v {
                    Reg::Scalar(s) if s.as_const().is_some() => {
                        let c = s.as_const().unwrap();
                        if c > (u32::MAX / 4) as u64 {
                            return Err(self.err(pc, Error::Acces, format!("R{r} record too big")));
                        }
                        meta.alloc_size = Some(c);
                    }
                    _ => {
                        return Err(self.err(
                            pc,
                            Error::Acces,
                            format!("R{r} is not a known constant"),
                        ))
                    }
                },
                Arg::Release => match v {
                    Reg::Ptr(p) if matches!(p.kind, Kind::Alloc(_)) && !p.null && p.ref_id != 0 => {
                        if p.fixed_off() != Some(0) {
                            return Err(self.err(
                                pc,
                                Error::Acces,
                                format!("R{r} must have zero offset when passed to release func"),
                            ));
                        }
                        if !st.refs.contains(&p.ref_id) {
                            return Err(self.err(
                                pc,
                                Error::Acces,
                                format!("R{r} is an unacquired reference"),
                            ));
                        }
                        meta.release = Some(p.ref_id);
                    }
                    _ => {
                        return Err(self.err(
                            pc,
                            Error::Acces,
                            format!(
                                "R{r} type={:?} expected=alloc_mem (a ring buffer record)",
                                kind_of(&v)
                            ),
                        ))
                    }
                },
                Arg::Ctx => match v {
                    Reg::Ptr(Ptr {
                        kind: Kind::Ctx,
                        off,
                        ..
                    }) if off.as_const() == Some(0) => {}
                    _ => {
                        return Err(self.err(
                            pc,
                            Error::Acces,
                            format!("R{r} type={:?} expected=ctx", kind_of(&v)),
                        ))
                    }
                },
                Arg::Anything => {
                    if v.is_ptr() && !self.opts.leaks {
                        return Err(self.err(
                            pc,
                            Error::Acces,
                            format!("R{r} leaks addr into helper function"),
                        ));
                    }
                }
            }
        }
        if let Some(rid) = meta.release {
            st.release(rid);
        }
        st.regs[1..=5].fill(Reg::NotInit);
        st.regs[0] = match proto.ret {
            Ret::Integer => Reg::Scalar(match id {
                helpers::GET_PRANDOM_U32 | helpers::GET_SMP_PROCESSOR_ID => Scalar::width(4),
                _ => Scalar::UNKNOWN,
            }),
            Ret::Void => Reg::NotInit,
            Ret::MapValueOrNull => Reg::Ptr(Ptr {
                kind: Kind::MapValue(meta.map.unwrap()),
                off: Scalar::konst(0),
                id: self.new_id(),
                ref_id: 0,
                null: true,
            }),
            Ret::AllocOrNull => {
                let id = self.new_id();
                st.refs.try_reserve(1).map_err(|_| Error::NoMem)?;
                st.refs.push(id);
                Reg::Ptr(Ptr {
                    kind: Kind::Alloc(meta.alloc_size.unwrap() as u32),
                    off: Scalar::konst(0),
                    id,
                    ref_id: id,
                    null: true,
                })
            }
        };
        Ok(())
    }

    /// A helper reads (or fills) `size` bytes at the pointer in `r`.
    fn helper_mem(
        &mut self,
        pc: usize,
        st: &mut State,
        r: u8,
        v: Reg,
        size: Scalar,
        way: Way,
    ) -> Result<()> {
        let p = match v {
            Reg::Ptr(p) if !p.null => p,
            _ => {
                return Err(self.err(
                    pc,
                    Error::Acces,
                    format!("R{r} type={:?} expected=fp, map_value", kind_of(&v)),
                ));
            }
        };
        let n = size.umax as i64;
        match p.kind {
            Kind::Stack => {
                let at = p.fixed_off().unwrap();
                if at < -(STACK_SIZE as i64) || at + n > 0 {
                    return Err(self.err(
                        pc,
                        Error::Acces,
                        format!("invalid indirect access to stack R{r} off={at} size={n}"),
                    ));
                }
                for b in at..at + n {
                    let slot_i = ((-b - 1) / 8) as usize;
                    let byte = (b - (-(slot_i as i64 + 1) * 8)) as u32;
                    let slot = st.slot(slot_i);
                    match way {
                        Way::Read => {
                            let ok = match slot {
                                Slot::Spill(Reg::Scalar(_)) => true,
                                Slot::Spill(_) => self.opts.leaks,
                                Slot::Bytes(m) => m & (1 << byte) != 0,
                            };
                            if !ok {
                                return Err(self.err(
                                    pc,
                                    Error::Acces,
                                    format!("invalid indirect read from stack R{r} off {at}+{} size {n}", b - at),
                                ));
                            }
                        }
                        Way::Write => {
                            let m = match slot {
                                Slot::Spill(_) => 0xff,
                                Slot::Bytes(m) => m | (1 << byte),
                            };
                            st.set_slot(slot_i, Slot::Bytes(m));
                        }
                    }
                }
                Ok(())
            }
            Kind::MapValue(m) => {
                let def = self.maps[m as usize].def;
                if way == Way::Write && def.flags & map::F_RDONLY_PROG != 0 {
                    return Err(self.err(pc, Error::Acces, "write into map forbidden".into()));
                }
                let lo = p.off.smin;
                if lo < 0 || p.off.smax + n > def.value_size as i64 {
                    return Err(self.err(
                        pc,
                        Error::Acces,
                        format!("invalid access to map value R{r} size={n}"),
                    ));
                }
                Ok(())
            }
            Kind::Alloc(len) => {
                if p.off.smin < 0 || p.off.smax + n > len as i64 {
                    return Err(self.err(
                        pc,
                        Error::Acces,
                        format!("invalid access to alloc mem R{r} size={n}"),
                    ));
                }
                Ok(())
            }
            _ => Err(self.err(
                pc,
                Error::Acces,
                format!("R{r} type={} expected=fp, map_value", p.name()),
            )),
        }
    }
}

fn kind_of(r: &Reg) -> &'static str {
    match r {
        Reg::NotInit => "not_init",
        Reg::Scalar(_) => "scalar",
        Reg::Ptr(p) => p.name(),
    }
}

/// The range of a sign-extending load of `size` bytes.
fn sign_range(size: usize) -> Scalar {
    let bits = size * 8;
    let half = 1i64 << (bits - 1);
    Scalar::srange(-half, half - 1)
}

enum Next {
    Exit,
    Go(usize),
    /// Go on at the next instruction; walk this state from `.0` later.
    Both(usize, alloc::boxed::Box<State>),
}
