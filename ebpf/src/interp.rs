//! The interpreter: runs a verified program, checking every access again.
//!
//! A pointer in a register is never a kernel address. It is a region number
//! and an offset ([`ptr`]): region 0 is the stack, 1 the context, then one
//! handle per map, then each map value or ring buffer record the run was
//! handed. Every load, store, atomic and helper argument goes through
//! [`Mem::bytes`], which looks the region up and checks the span against its
//! length. The verifier already proved those checks pass; they are here so
//! that a hole in the verifier makes the run stop (with `0`, the answer of a
//! socket filter that drops the packet) instead of touching memory it was
//! not given. [`Outcome::faulted`] says when that happened.

use crate::ctx;
use crate::helpers::{self, Env};
use crate::insn::*;
use crate::map::Value;
use crate::verifier::Program;
use alloc::vec::Vec;

const REGION_SHIFT: u32 = 40;
const BIAS: i64 = 1 << 39;
const OFF_MASK: u64 = (1 << REGION_SHIFT) - 1;

const STACK: usize = 0;
const CTX: usize = 1;
const MAPS: usize = 2;
/// The most regions one run may be handed (each lookup is one).
const MAX_REGIONS: usize = 1 << 16;

/// The value of a pointer to `off` in `region`.
pub fn ptr(region: usize, off: i64) -> u64 {
    (((region as u64) + 1) << REGION_SHIFT) | ((off + BIAS) as u64 & OFF_MASK)
}

/// The region and offset of a pointer value; `None` for a number that is
/// not one (NULL included).
pub fn unptr(v: u64) -> Option<(usize, i64)> {
    let r = v >> REGION_SHIFT;
    if r == 0 {
        return None;
    }
    Some(((r - 1) as usize, (v & OFF_MASK) as i64 - BIAS))
}

/// How a run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Outcome {
    /// r0 at `exit`.
    pub ret: u64,
    /// The run was stopped: an access outside its regions (a verifier bug),
    /// or a packet load past the end (`LD_ABS`, which Linux ends with 0 too).
    pub faulted: bool,
}

enum Dyn {
    Value(Value),
    /// A ring buffer record of map `.1`, live until submitted or discarded.
    Record(Value, usize),
    /// A record given back: no longer to be touched.
    Released,
}

struct Mem<'a> {
    stack: [u8; STACK_SIZE],
    ctx: &'a mut [u8],
    prog_type: u32,
    nmaps: usize,
    dyns: Vec<Dyn>,
}

enum Span<'s> {
    Local(&'s mut [u8]),
    Shared(&'s Value, usize),
}

impl Mem<'_> {
    /// The `n` bytes at pointer `p`, if the run was given them. A store
    /// into the context is allowed only where the program type allows it.
    fn bytes(&mut self, p: u64, n: usize, write: bool) -> Option<Span<'_>> {
        let (region, off) = unptr(p)?;
        if off < 0 {
            return None;
        }
        let off = off as usize;
        let end = off.checked_add(n)?;
        match region {
            STACK => self.stack.get_mut(off..end).map(Span::Local),
            CTX => {
                let acc = if write {
                    ctx::Access::Write
                } else {
                    ctx::Access::Read
                };
                if !ctx::valid(self.prog_type, off as i64, n, acc) {
                    return None;
                }
                self.ctx.get_mut(off..end).map(Span::Local)
            }
            r if r < MAPS + self.nmaps => None,
            r => match self.dyns.get(r - MAPS - self.nmaps)? {
                Dyn::Value(v) | Dyn::Record(v, _) if end <= v.len() => Some(Span::Shared(v, off)),
                _ => None,
            },
        }
    }

    fn load(&mut self, p: u64, size: usize) -> Option<u64> {
        match self.bytes(p, size, false)? {
            Span::Local(b) => Some(crate::mem::from_ne(b)),
            Span::Shared(v, off) => v.load(off, size),
        }
    }

    fn store(&mut self, p: u64, size: usize, val: u64) -> Option<()> {
        match self.bytes(p, size, true)? {
            Span::Local(b) => {
                b.copy_from_slice(&crate::mem::to_ne(val)[..size]);
                Some(())
            }
            Span::Shared(v, off) => v.store(off, size, val).then_some(()),
        }
    }

    fn read(&mut self, p: u64, out: &mut [u8]) -> Option<()> {
        match self.bytes(p, out.len(), false)? {
            Span::Local(b) => {
                out.copy_from_slice(b);
                Some(())
            }
            Span::Shared(v, off) => v.read(off, out).then_some(()),
        }
    }

    fn write(&mut self, p: u64, data: &[u8]) -> Option<()> {
        match self.bytes(p, data.len(), true)? {
            Span::Local(b) => {
                b.copy_from_slice(data);
                Some(())
            }
            Span::Shared(v, off) => v.write(off, data).then_some(()),
        }
    }

    fn atomic(&mut self, p: u64, size: usize, f: impl Fn(u64) -> Option<u64>) -> Option<u64> {
        let (_, off) = unptr(p)?;
        if off % size as i64 != 0 {
            return None;
        }
        match self.bytes(p, size, true)? {
            Span::Local(b) => {
                let old = crate::mem::from_ne(b);
                if let Some(new) = f(old) {
                    b.copy_from_slice(&crate::mem::to_ne(new)[..size]);
                }
                Some(old)
            }
            Span::Shared(v, off) => v.atomic(off, size, f),
        }
    }

    fn map_of(&self, p: u64) -> Option<usize> {
        let (region, off) = unptr(p)?;
        (off == 0 && (MAPS..MAPS + self.nmaps).contains(&region)).then(|| region - MAPS)
    }

    fn hand(&mut self, d: Dyn) -> Option<u64> {
        if self.dyns.len() >= MAX_REGIONS || self.dyns.try_reserve(1).is_err() {
            return None;
        }
        self.dyns.push(d);
        Some(ptr(MAPS + self.nmaps + self.dyns.len() - 1, 0))
    }
}

/// The errno a helper hands back, negative, as a register value.
fn errno(e: crate::Error) -> u64 {
    use crate::Error::*;
    let n: i64 = match e {
        Inval => 22,
        Acces => 13,
        Perm => 1,
        TooBig => 7,
        NoMem => 12,
        NoEnt => 2,
        Exist => 17,
        Fault => 14,
        NotSupp => 524,
        Busy => 16,
        BadFd => 9,
    };
    (-n) as u64
}

/// Run `prog` over the context bytes `ctx` (of [`ctx::size`] bytes) and,
/// for a socket filter, the packet bytes `packet`.
pub fn run(prog: &Program, ctx: &mut [u8], packet: &[u8], env: &dyn Env) -> Outcome {
    let mut mem = Mem {
        stack: [0; STACK_SIZE],
        ctx,
        prog_type: prog.prog_type,
        nmaps: prog.maps.len(),
        dyns: Vec::new(),
    };
    let mut r = [0u64; NREGS];
    r[1] = ptr(CTX, 0);
    r[FP as usize] = ptr(STACK, STACK_SIZE as i64);
    let insns = &prog.insns;
    let stop = |ret| Outcome { ret, faulted: true };
    let mut pc = 0usize;
    // No back edges: every instruction runs at most once.
    let mut budget = insns.len() + 1;
    loop {
        if budget == 0 {
            return stop(0);
        }
        budget -= 1;
        let Some(&i) = insns.get(pc) else {
            return stop(0);
        };
        let d = i.dst as usize;
        let s = i.src as usize;
        match i.class() {
            ALU | ALU64 => {
                let wide = i.class() == ALU64;
                let src = if i.op() == END || !i.src_x() {
                    if wide {
                        i.imm as i64 as u64
                    } else {
                        i.imm as u32 as u64
                    }
                } else {
                    r[s]
                };
                r[d] = if wide {
                    crate::alu::alu64(i.op(), i.off, r[d], src)
                } else {
                    crate::alu::alu32(i.op(), i.off, r[d], src, i.src_x())
                };
                pc += 1;
            }
            LDX => {
                let size = i.size_bytes();
                let Some(v) = mem.load(r[s].wrapping_add(i.off as i64 as u64), size) else {
                    return stop(0);
                };
                r[d] = if i.mode() == MEMSX {
                    let sh = 64 - size * 8;
                    (((v << sh) as i64) >> sh) as u64
                } else {
                    v
                };
                pc += 1;
            }
            ST | STX => {
                let at = r[d].wrapping_add(i.off as i64 as u64);
                let size = i.size_bytes();
                if i.class() == STX && i.mode() == ATOMIC {
                    let v = r[s];
                    let op = i.imm;
                    let narrow = |x: u64| if size == 4 { x as u32 as u64 } else { x };
                    let old = match op {
                        XCHG => mem.atomic(at, size, |_| Some(v)),
                        CMPXCHG => {
                            let want = narrow(r[0]);
                            mem.atomic(at, size, |old| (old == want).then_some(v))
                        }
                        _ => mem.atomic(at, size, |old| {
                            Some(match (op & !FETCH) as u8 {
                                ADD => old.wrapping_add(v),
                                OR => old | v,
                                AND => old & v,
                                _ => old ^ v,
                            })
                        }),
                    };
                    let Some(old) = old else {
                        return stop(0);
                    };
                    if op == CMPXCHG {
                        r[0] = narrow(old);
                    } else if op & FETCH != 0 {
                        r[s] = narrow(old);
                    }
                } else {
                    let v = if i.class() == ST {
                        i.imm as i64 as u64
                    } else {
                        r[s]
                    };
                    if mem.store(at, size, v).is_none() {
                        return stop(0);
                    }
                }
                pc += 1;
            }
            LD => {
                if i.is_ld_imm64() {
                    let hi = insns.get(pc + 1).map_or(0, |h| h.imm as u32 as u64);
                    r[d] = match i.src {
                        0 => (i.imm as u32 as u64) | (hi << 32),
                        PSEUDO_MAP_FD => ptr(MAPS + i.imm as usize, 0),
                        _ => {
                            let Some(m) = prog.maps.get(i.imm as usize) else {
                                return stop(0);
                            };
                            let Some(v) = m.lookup(&0u32.to_ne_bytes()) else {
                                return stop(0);
                            };
                            let Some(p) = mem.hand(Dyn::Value(v)) else {
                                return stop(0);
                            };
                            p.wrapping_add(hi)
                        }
                    };
                    pc += 2;
                    continue;
                }
                // LD_ABS / LD_IND: big-endian packet loads.
                let size = i.size_bytes();
                let mut off = i.imm as i64;
                if i.mode() == IND {
                    off += r[s] as i32 as i64;
                }
                let v = (off >= 0)
                    .then(|| packet.get(off as usize..(off as usize).checked_add(size)?))
                    .flatten();
                let Some(b) = v else {
                    // Out of the packet: the program ends, answering 0.
                    return Outcome {
                        ret: 0,
                        faulted: false,
                    };
                };
                let mut w = [0u8; 8];
                w[8 - size..].copy_from_slice(b);
                r[0] = u64::from_be_bytes(w);
                for x in r.iter_mut().take(6).skip(1) {
                    *x = 0;
                }
                pc += 1;
            }
            _ => {
                let wide = i.class() == JMP;
                match i.op() {
                    JA => {
                        let off = if wide { i.off as i64 } else { i.imm as i64 };
                        pc = (pc as i64 + 1 + off) as usize;
                    }
                    EXIT => {
                        return Outcome {
                            ret: r[0],
                            faulted: false,
                        }
                    }
                    CALL => {
                        let Some(v) = call(&mut mem, prog, i.imm, &r, packet, env) else {
                            return stop(0);
                        };
                        r[0] = v;
                        pc += 1;
                    }
                    op => {
                        let src = if i.src_x() {
                            r[s]
                        } else if wide {
                            i.imm as i64 as u64
                        } else {
                            i.imm as u32 as u64
                        };
                        pc = if crate::alu::jump_taken(op, r[d], src, wide) {
                            (pc as i64 + 1 + i.off as i64) as usize
                        } else {
                            pc + 1
                        };
                    }
                }
            }
        }
    }
}

/// One helper call. `None` stops the run.
fn call(
    mem: &mut Mem,
    prog: &Program,
    id: i32,
    r: &[u64; NREGS],
    packet: &[u8],
    env: &dyn Env,
) -> Option<u64> {
    use helpers::*;
    let key = |mem: &mut Mem, m: usize, p: u64| -> Option<Vec<u8>> {
        let n = prog.maps[m].def.key_size as usize;
        let mut k = Vec::new();
        k.try_reserve_exact(n).ok()?;
        k.resize(n, 0);
        mem.read(p, &mut k)?;
        Some(k)
    };
    Some(match id {
        MAP_LOOKUP_ELEM => {
            let m = mem.map_of(r[1])?;
            let k = key(mem, m, r[2])?;
            match prog.maps[m].lookup(&k) {
                Some(v) => mem.hand(Dyn::Value(v))?,
                None => 0,
            }
        }
        MAP_UPDATE_ELEM => {
            let m = mem.map_of(r[1])?;
            let k = key(mem, m, r[2])?;
            let n = prog.maps[m].def.value_size as usize;
            let mut v = Vec::new();
            if v.try_reserve_exact(n).is_err() {
                return Some(errno(crate::Error::NoMem));
            }
            v.resize(n, 0);
            mem.read(r[3], &mut v)?;
            match prog.maps[m].update(&k, &v, r[4]) {
                Ok(()) => 0,
                Err(e) => errno(e),
            }
        }
        MAP_DELETE_ELEM => {
            let m = mem.map_of(r[1])?;
            let k = key(mem, m, r[2])?;
            match prog.maps[m].delete(&k) {
                Ok(()) => 0,
                Err(e) => errno(e),
            }
        }
        KTIME_GET_NS | KTIME_GET_COARSE_NS => env.ktime_ns(),
        KTIME_GET_BOOT_NS => env.boot_ns(),
        GET_PRANDOM_U32 => env.prandom_u32() as u64,
        GET_SMP_PROCESSOR_ID => env.cpu() as u64,
        GET_CURRENT_PID_TGID => env.pid_tgid(),
        GET_CURRENT_UID_GID => env.uid_gid(),
        GET_SOCKET_COOKIE => env.socket_cookie(),
        GET_SOCKET_UID => env.socket_uid() as u64,
        SKB_LOAD_BYTES => {
            let off = r[2] as u32 as usize;
            let len = r[4] as usize;
            match off.checked_add(len).and_then(|e| packet.get(off..e)) {
                Some(b) => {
                    mem.write(r[3], b)?;
                    0
                }
                None => {
                    // `bpf_skb_load_bytes` zeroes the buffer it could not fill.
                    let zeros = [0u8; 64];
                    let mut done = 0;
                    while done < len {
                        let k = (len - done).min(64);
                        mem.write(r[3].wrapping_add(done as u64), &zeros[..k])?;
                        done += k;
                    }
                    errno(crate::Error::Fault)
                }
            }
        }
        RINGBUF_RESERVE => {
            let m = mem.map_of(r[1])?;
            if r[3] != 0 {
                return Some(0);
            }
            match prog.maps[m].ring_reserve(r[2]) {
                Some(v) => mem.hand(Dyn::Record(v, m))?,
                None => 0,
            }
        }
        RINGBUF_SUBMIT | RINGBUF_DISCARD => {
            let (region, off) = unptr(r[1])?;
            if off != 0 {
                return None;
            }
            let k = region.checked_sub(MAPS + mem.nmaps)?;
            let slot = mem.dyns.get_mut(k)?;
            let Dyn::Record(v, m) = core::mem::replace(slot, Dyn::Released) else {
                return None;
            };
            prog.maps[m].ring_commit(&v, id == RINGBUF_DISCARD);
            0
        }
        RINGBUF_OUTPUT => {
            let m = mem.map_of(r[1])?;
            let n = r[3] as usize;
            let mut data = Vec::new();
            if data.try_reserve_exact(n).is_err() {
                return Some(errno(crate::Error::NoMem));
            }
            data.resize(n, 0);
            mem.read(r[2], &mut data)?;
            if prog.maps[m].ring_output(&data) {
                0
            } else {
                (-11i64) as u64
            }
        }
        RINGBUF_QUERY => {
            let m = mem.map_of(r[1])?;
            prog.maps[m].ring_query(r[2])
        }
        _ => return None,
    })
}
