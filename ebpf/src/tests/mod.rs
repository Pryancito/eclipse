//! Tests: the LTP programs, the verifier's refusals, and two soundness
//! checks on random input (ranges against concrete values; random programs
//! that pass the verifier must never trip the interpreter's own checks).

mod asm;
mod fuzz;
mod ltp;
mod refuse;
mod scalar;

use crate::helpers::Env;
use crate::map::{Def, Map};
use crate::verifier::{verify, Log, Options, Program};
use crate::{map_type, prog_type, Error};
use alloc::sync::Arc;
use asm::*;

pub struct TestEnv;

impl Env for TestEnv {
    fn ktime_ns(&self) -> u64 {
        1_000
    }
    fn prandom_u32(&self) -> u32 {
        4
    }
    fn cpu(&self) -> u32 {
        0
    }
}

pub fn array(value_size: u32, n: u32) -> Arc<Map> {
    Map::new(Def {
        map_type: map_type::ARRAY,
        key_size: 4,
        value_size,
        max_entries: n,
        ..Def::default()
    })
    .unwrap()
}

pub fn ring(size: u32) -> Arc<Map> {
    Map::new(Def {
        map_type: map_type::RINGBUF,
        max_entries: size,
        ..Def::default()
    })
    .unwrap()
}

pub const ROOT: Options = Options {
    prog_type: prog_type::SOCKET_FILTER,
    capable: true,
    leaks: true,
};
/// LTP's `TST_CAP_DROP` of `CAP_SYS_ADMIN` and `CAP_BPF`.
pub const USER: Options = Options {
    prog_type: prog_type::SOCKET_FILTER,
    capable: false,
    leaks: false,
};

/// Load `prog` with `maps` reachable as fds 0, 1, ...
pub fn load(
    prog: &[crate::insn::Insn],
    maps: &[Arc<Map>],
    opts: Options,
) -> Result<Program, (Error, alloc::string::String)> {
    let mut log = Log::new(1 << 16);
    let mut of = |fd: i32| maps.get(fd as usize).cloned();
    verify(prog, &opts, &mut of, &mut log).map_err(|e| (e, log.text))
}

pub fn run(p: &Program) -> crate::interp::Outcome {
    let mut ctx = crate::ctx::SkBuff {
        len: 6,
        ..Default::default()
    }
    .to_bytes();
    crate::interp::run(p, &mut ctx, b"Ahoj!\0", &TestEnv)
}

pub fn get(m: &Map, k: u32) -> u64 {
    let mut out = [0u8; 8];
    m.lookup_copy(&k.to_ne_bytes(), &mut out).unwrap();
    u64::from_ne_bytes(out)
}

#[test]
fn insn_bytes_round_trip() {
    let i = crate::insn::Insn {
        code: 0x18,
        dst: 3,
        src: 1,
        off: -2,
        imm: -77,
    };
    assert_eq!(crate::insn::Insn::from_bytes(&i.to_bytes()), i);
}

#[test]
fn exit_zero_runs() {
    let p = load(&[mov64_imm(0, 7), exit()], &[], USER).unwrap();
    assert_eq!(run(&p).ret, 7);
}
