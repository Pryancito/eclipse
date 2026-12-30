//! Random programs: whatever the verifier accepts must run without the
//! interpreter's own bounds checks ever firing. A failure here is a hole
//! in the verifier (the interpreter stops it in production; this finds it).

use super::scalar::Rng;
use super::*;
use crate::helpers::*;
use crate::insn::*;
use alloc::vec::Vec;

const ALU_OPS: [u8; 13] = [
    ADD, SUB, MUL, DIV, OR, AND, LSH, RSH, MOD, XOR, ARSH, MOV, NEG,
];
const JOPS: [u8; 11] = [JEQ, JNE, JGT, JGE, JLT, JLE, JSGT, JSGE, JSLT, JSLE, JSET];
const SIZES: [u8; 4] = [B, H, W, DW];

fn reg(rng: &mut Rng) -> u8 {
    rng.below(10) as u8
}

fn imm(rng: &mut Rng) -> i32 {
    match rng.below(4) {
        0 => rng.below(64) as i32,
        1 => -(rng.below(64) as i32),
        2 => rng.below(600) as i32 - 520,
        _ => rng.edgy() as i32,
    }
}

#[derive(Clone, Copy, PartialEq)]
enum K {
    Uninit,
    Scalar,
    /// A stack pointer at this offset from r10.
    Stack(i16),
    /// A map value of map 0 (64 bytes) or 1 (8 bytes), checked non-NULL.
    Value(u8),
    Ctx,
}

fn pick(rng: &mut Rng, kinds: &[K; 11], want: impl Fn(K) -> bool) -> u8 {
    // Mostly a register of the wanted kind, now and then any register (so
    // that refusals stay exercised too).
    let good: Vec<u8> = (0..11u8).filter(|&r| want(kinds[r as usize])).collect();
    if good.is_empty() || rng.below(16) == 0 {
        return rng.below(11) as u8;
    }
    good[rng.below(good.len() as u64) as usize]
}

/// One random program, built from pieces that often pass and sometimes
/// almost pass. `kinds` is a rough guess of what each register holds,
/// only there to steer the choices.
fn gen(rng: &mut Rng) -> Vec<Insn> {
    let mut p: Vec<Insn> = Vec::new();
    let mut kinds = [K::Uninit; 11];
    kinds[1] = K::Ctx;
    kinds[10] = K::Stack(0);
    // Some registers start with something.
    for r in 0..10u8 {
        match rng.below(6) {
            0 => {
                p.push(mov64_imm(r, imm(rng)));
                kinds[r as usize] = K::Scalar;
            }
            1 => {
                p.extend(ld_imm64(r, rng.edgy()));
                kinds[r as usize] = K::Scalar;
            }
            2 if r != 1 => {
                let o = -(8 * (1 + rng.below(63) as i16));
                p.push(mov64_reg(r, FP));
                p.push(alu64_imm(ADD, r, o as i32));
                kinds[r as usize] = K::Stack(o);
            }
            3 if r >= 6 => {
                // r = lookup(map, &key) with a NULL check (or without).
                let m = rng.below(2) as u8;
                p.push(st_mem(W, FP, -4, rng.below(3) as i32));
                p.extend(ld_map_fd(1, m as i32));
                p.push(mov64_reg(2, FP));
                p.push(alu64_imm(ADD, 2, -4));
                p.push(call(MAP_LOOKUP_ELEM));
                if rng.below(8) != 0 {
                    p.push(jmp_imm(JNE, 0, 0, 2));
                    p.push(mov64_imm(0, 0));
                    p.push(exit());
                }
                p.push(mov64_reg(r, 0));
                for k in 1..=5 {
                    kinds[k] = K::Uninit;
                }
                kinds[0] = K::Value(m);
                kinds[r as usize] = K::Value(m);
            }
            4 => {
                p.push(ldx_mem(W, r, 1, 4 * rng.below(18) as i16));
                kinds[r as usize] = K::Scalar;
            }
            _ => {}
        }
    }
    // Stack slots written, so that loads have something to read.
    for k in 0..rng.below(8) {
        p.push(st_mem(DW, FP, -8 * (k as i16 + 1), imm(rng)));
    }
    let is_scalar = |k: K| k == K::Scalar;
    let is_ptr = |k: K| matches!(k, K::Stack(_) | K::Value(_) | K::Ctx);
    let n = 3 + rng.below(30);
    for _ in 0..n {
        let size_i = rng.below(4) as usize;
        let size = SIZES[size_i];
        let bytes = [1i16, 2, 4, 8][size_i];
        match rng.below(14) {
            0..=3 => {
                let op = ALU_OPS[rng.below(ALU_OPS.len() as u64) as usize];
                let wide = rng.below(3) != 0;
                let cls = if wide { ALU64 } else { ALU };
                let ptr_math = wide && matches!(op, ADD | SUB) && rng.below(4) == 0;
                let d = if ptr_math {
                    pick(rng, &kinds, is_ptr)
                } else {
                    pick(rng, &kinds, is_scalar)
                };
                if d == FP {
                    continue;
                }
                if op == NEG {
                    p.push(ins(cls | NEG, d, 0, 0, 0));
                } else if rng.below(2) == 0 {
                    let s = pick(rng, &kinds, is_scalar);
                    p.push(ins(cls | op | X, d, s, 0, 0));
                    if op == MOV {
                        kinds[d as usize] = if wide { kinds[s as usize] } else { K::Scalar };
                    }
                } else {
                    let mut k = imm(rng);
                    if ptr_math {
                        k = rng.below(16) as i32 - 8;
                    }
                    if matches!(op, LSH | RSH | ARSH) {
                        k = (k as u32 % if wide { 64 } else { 32 }) as i32;
                    }
                    if matches!(op, DIV | MOD) && k == 0 {
                        k = 3;
                    }
                    p.push(ins(cls | op | K, d, 0, 0, k));
                    if op == MOV {
                        kinds[d as usize] = K::Scalar;
                    }
                }
                if !ptr_math && op != MOV {
                    kinds[d as usize] = K::Scalar;
                }
            }
            4..=8 => {
                let base = pick(rng, &kinds, is_ptr);
                let off = match kinds[base as usize] {
                    K::Stack(o) => {
                        let slots = (512 + o as i64) / 8;
                        let at = -8 * (1 + rng.below(slots.max(1) as u64) as i16)
                            + bytes * rng.below((8 / bytes) as u64) as i16;
                        if rng.below(8) == 0 {
                            at + 1
                        } else {
                            at - o
                        }
                    }
                    K::Value(m) => {
                        let len = if m == 0 { 64 } else { 8 };
                        bytes * rng.below((len / bytes + 1) as u64) as i16
                    }
                    K::Ctx => 4 * rng.below(20) as i16,
                    _ => rng.below(1100) as i16 - 550,
                };
                match rng.below(5) {
                    0 | 1 => {
                        let s = pick(rng, &kinds, is_scalar);
                        p.push(stx_mem(size, base, s, off));
                    }
                    2 => p.push(st_mem(size, base, off, imm(rng))),
                    _ => {
                        let d = pick(rng, &kinds, |k| k != K::Ctx);
                        if d == FP {
                            continue;
                        }
                        p.push(ldx_mem(size, d, base, off));
                        kinds[d as usize] = K::Scalar;
                    }
                }
            }
            9 | 10 => {
                let op = JOPS[rng.below(JOPS.len() as u64) as usize];
                let cls = if rng.below(4) == 0 { JMP32 } else { JMP };
                let jo = 1 + rng.below(6) as i16;
                let d = pick(rng, &kinds, is_scalar);
                if rng.below(2) == 0 {
                    let s = pick(rng, &kinds, is_scalar);
                    p.push(ins(cls | op | X, d, s, jo, 0));
                } else {
                    p.push(ins(cls | op | K, d, 0, jo, imm(rng)));
                }
            }
            11 => {
                let code = STX | ATOMIC | if rng.below(2) == 0 { W } else { DW };
                let ops = [ADD as i32, OR as i32, AND as i32, XOR as i32, XCHG, CMPXCHG];
                let mut op = ops[rng.below(6) as usize];
                if op < 0xe0 && rng.below(2) == 0 {
                    op |= FETCH;
                }
                let base = pick(rng, &kinds, |k| matches!(k, K::Stack(_) | K::Value(_)));
                let s = pick(rng, &kinds, is_scalar);
                let off = match kinds[base as usize] {
                    K::Stack(o) => -8 - o,
                    _ => 8 * rng.below(2) as i16,
                };
                p.push(ins(code, base, s, off, op));
                if op & FETCH != 0 {
                    kinds[s as usize] = K::Scalar;
                    kinds[0] = K::Scalar;
                }
            }
            12 => {
                // map_update(map, fp-4, fp-16, 0)
                p.push(st_mem(W, FP, -4, rng.below(3) as i32));
                p.push(st_mem(DW, FP, -16, imm(rng)));
                p.extend(ld_map_fd(1, 1));
                p.push(mov64_reg(2, FP));
                p.push(alu64_imm(ADD, 2, -4));
                p.push(mov64_reg(3, FP));
                p.push(alu64_imm(ADD, 3, -16));
                p.push(mov64_imm(4, 0));
                p.push(call(MAP_UPDATE_ELEM));
                for k in 1..=5 {
                    kinds[k] = K::Uninit;
                }
                kinds[0] = K::Scalar;
            }
            _ => {
                if kinds[6] != K::Ctx {
                    p.push(mov64_reg(6, 1));
                    kinds[6] = kinds[1];
                }
                let mode = if rng.below(2) == 0 { ABS } else { IND };
                let s = pick(rng, &kinds, is_scalar);
                p.push(ins(
                    LD | mode | SIZES[rng.below(3) as usize],
                    0,
                    if mode == IND { s } else { 0 },
                    0,
                    rng.below(90) as i32,
                ));
                for k in 1..=5 {
                    kinds[k] = K::Uninit;
                }
                kinds[0] = K::Scalar;
            }
        }
    }
    p.push(mov64_imm(0, imm(rng)));
    p.push(exit());
    // Keep jumps inside and off the second half of a LD_IMM64.
    let len = p.len();
    let mut second = alloc::vec![false; len];
    let mut i = 0;
    while i < len {
        if p[i].is_ld_imm64() && i + 1 < len {
            second[i + 1] = true;
            i += 2;
        } else {
            i += 1;
        }
    }
    for pc in 0..len {
        let c = p[pc].class();
        if second[pc] || !(c == JMP || c == JMP32) || matches!(p[pc].op(), CALL | EXIT) {
            continue;
        }
        let mut t = (pc as i64 + 1 + p[pc].off as i64).min(len as i64 - 2) as usize;
        if second[t] {
            t += 1;
        }
        p[pc].off = (t as i64 - pc as i64 - 1) as i16;
    }
    p
}

#[test]
fn accepted_random_programs_never_fault() {
    let mut rng = Rng(0xdead_beef_cafe_f00d);
    let maps = [array(64, 3), array(8, 2)];
    let mut accepted = 0;
    let mut runs = 0;
    for round in 0..200_000u32 {
        let p = gen(&mut rng);
        let opts = match round % 3 {
            0 => ROOT,
            _ => USER,
        };
        let Ok(prog) = load(&p, &maps, opts) else {
            continue;
        };
        accepted += 1;
        for _ in 0..3 {
            // Random map contents and context.
            for m in &maps {
                for k in 0..m.def.max_entries {
                    let mut v = alloc::vec![0u8; m.def.value_size as usize];
                    for b in v.iter_mut() {
                        *b = rng.next() as u8;
                    }
                    m.update(&k.to_ne_bytes(), &v, 0).unwrap();
                }
            }
            let mut ctx = crate::ctx::SkBuff {
                len: rng.below(2000) as u32,
                mark: rng.next() as u32,
                ..Default::default()
            }
            .to_bytes();
            let packet: Vec<u8> = (0..rng.below(80)).map(|_| rng.next() as u8).collect();
            let o = crate::interp::run(&prog, &mut ctx, &packet, &TestEnv);
            runs += 1;
            assert!(!o.faulted, "verified program faulted: {p:?}");
        }
    }
    // The generator must actually reach the interpreter.
    assert!(accepted > 3000, "only {accepted} programs accepted");
    std::println!("accepted {accepted} of 200000, {runs} runs");
}

#[test]
#[ignore]
fn why_refused() {
    let mut rng = Rng(0xdead_beef_cafe_f00d);
    let maps = [array(64, 3), array(8, 2)];
    let mut why: alloc::collections::BTreeMap<alloc::string::String, usize> = Default::default();
    for _ in 0..20_000u32 {
        let p = gen(&mut rng);
        if let Err((_, log)) = load(&p, &maps, USER) {
            let line = log.lines().last().unwrap_or("").to_string();
            let key: alloc::string::String = line
                .split(':')
                .skip(2)
                .collect::<alloc::vec::Vec<_>>()
                .join(":");
            let key: alloc::string::String = key.chars().filter(|c| !c.is_ascii_digit()).collect();
            *why.entry(key).or_default() += 1;
        }
    }
    let mut v: alloc::vec::Vec<_> = why.into_iter().collect();
    v.sort_by_key(|x| core::cmp::Reverse(x.1));
    for (k, n) in v.iter().take(25) {
        std::println!("{n:6} {k}");
    }
}

/// Programs one or two fields away from accepted ones: where a verifier
/// hole would most likely hide, at the edge of what it accepts.
#[test]
fn mutated_programs_never_fault() {
    let mut rng = Rng(0x0123_4567_89ab_cdef);
    let maps = [array(64, 3), array(8, 2)];
    let mut seeds = Vec::new();
    while seeds.len() < 1500 {
        let p = gen(&mut rng);
        if load(&p, &maps, USER).is_ok() {
            seeds.push(p);
        }
    }
    let mut accepted = 0;
    for seed in &seeds {
        for _ in 0..40 {
            let mut p = seed.clone();
            for _ in 0..1 + rng.below(2) {
                let k = rng.below(p.len() as u64) as usize;
                let i = &mut p[k];
                match rng.below(5) {
                    0 => i.off = i.off.wrapping_add(rng.below(17) as i16 - 8),
                    1 => {
                        i.imm = match rng.below(3) {
                            0 => i.imm.wrapping_add(rng.below(17) as i32 - 8),
                            1 => rng.edgy() as i32,
                            _ => i.imm.wrapping_neg(),
                        }
                    }
                    2 => i.dst = rng.below(11) as u8,
                    3 => i.src = rng.below(11) as u8,
                    _ => i.code ^= 1 << rng.below(8),
                }
            }
            let opts = if rng.below(2) == 0 { USER } else { ROOT };
            let Ok(prog) = load(&p, &maps, opts) else {
                continue;
            };
            accepted += 1;
            for _ in 0..2 {
                for m in &maps {
                    for k in 0..m.def.max_entries {
                        let v: Vec<u8> = (0..m.def.value_size).map(|_| rng.next() as u8).collect();
                        m.update(&k.to_ne_bytes(), &v, 0).unwrap();
                    }
                }
                let mut ctx = crate::ctx::SkBuff {
                    len: rng.below(3000) as u32,
                    ..Default::default()
                }
                .to_bytes();
                let packet: Vec<u8> = (0..rng.below(80)).map(|_| rng.next() as u8).collect();
                let o = crate::interp::run(&prog, &mut ctx, &packet, &TestEnv);
                assert!(!o.faulted, "mutated program faulted: {p:?}");
            }
        }
    }
    std::println!("mutants accepted {accepted}");
    assert!(accepted > 5000);
}
