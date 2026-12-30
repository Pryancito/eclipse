//! seccomp: the system calls a thread has given up (seccomp(2)).
//!
//! A thread is in one of three modes ([`Seccomp`]). In strict mode it may
//! `read`, `write`, `exit` and `sigreturn`, and anything else kills it. In
//! filter mode every system call runs through a chain of classic-BPF
//! programs the thread installed, over a [`Data`] that describes the call,
//! and the strictest answer wins ([`Filter::run`]).
//!
//! This file is the machine: what a program may contain ([`check`]), how it
//! runs, what the answers mean ([`Verdict`]) and how a chain grows. The
//! system calls that install one are in `linux-syscall`'s `task/seccomp.rs`,
//! and the loader asks [`crate::thread::LinuxThreadExt::seccomp_verdict`]
//! before anything else looks at a system call.
//!
//! What makes it a sandbox rather than a suggestion:
//!
//! * It only tightens. There is no call that removes a filter, and a new one
//!   can only lower the answer of those before it.
//! * It is inherited: by a forked child, by a new thread, across `execve`.
//! * It is asked about the number and arguments in the registers, before
//!   hunter, the redirect to a userspace server and the Zircon gateway: a
//!   call none of those would run in the kernel is still a call.
//! * A program cannot loop (jumps only go forward), cannot read outside
//!   [`Data`], cannot read scratch memory it did not write, and cannot end
//!   without an answer. [`check`] refuses one that might.
//!
//! A filter can also hand the call to a supervisor in userspace
//! (`SECCOMP_RET_USER_NOTIF`): see [`notify`]. With no listener, or with the
//! listener closed, that is `ENOSYS`, as `SECCOMP_RET_TRACE` is with no
//! tracer that asked for it.

use crate::error::{LxError, LxResult};
use crate::kmem::Charge;
use alloc::sync::Arc;
use alloc::vec::Vec;

pub mod notify;
use notify::Notifier;

/// `prctl(PR_GET_SECCOMP)`: no seccomp.
pub const MODE_DISABLED: usize = 0;
/// `SECCOMP_MODE_STRICT`.
pub const MODE_STRICT: usize = 1;
/// `SECCOMP_MODE_FILTER`.
pub const MODE_FILTER: usize = 2;

/// `SECCOMP_RET_KILL_PROCESS`.
pub const RET_KILL_PROCESS: u32 = 0x8000_0000;
/// `SECCOMP_RET_KILL_THREAD`, the strictest but one.
pub const RET_KILL_THREAD: u32 = 0x0000_0000;
/// `SECCOMP_RET_TRAP`: `SIGSYS`.
pub const RET_TRAP: u32 = 0x0003_0000;
/// `SECCOMP_RET_ERRNO`: the low 16 bits are the error.
pub const RET_ERRNO: u32 = 0x0005_0000;
/// `SECCOMP_RET_USER_NOTIF`.
pub const RET_USER_NOTIF: u32 = 0x7fc0_0000;
/// `SECCOMP_RET_TRACE`.
pub const RET_TRACE: u32 = 0x7ff0_0000;
/// `SECCOMP_RET_LOG`: allowed, and written down.
pub const RET_LOG: u32 = 0x7ffc_0000;
/// `SECCOMP_RET_ALLOW`.
pub const RET_ALLOW: u32 = 0x7fff_0000;
/// The part of an answer that says what to do.
const RET_ACTION: u32 = 0xffff_0000;
/// And the part that goes with it.
const RET_DATA: u32 = 0x0000_ffff;

/// `MAX_ERRNO`: the largest error a system call can answer.
const MAX_ERRNO: u16 = 4095;

/// `BPF_MAXINSNS`: the longest program.
pub const MAX_INSNS: usize = 4096;
/// `MAX_INSNS_PER_PATH`: the most a thread's whole chain may hold, each
/// program counting [`INSNS_PER_FILTER`] more than its length.
pub const MAX_INSNS_PER_PATH: usize = (1 << 18) / core::mem::size_of::<Insn>();
/// What a filter costs besides its instructions, in instructions.
const INSNS_PER_FILTER: usize = 4;

/// `AUDIT_ARCH_I386`.
pub const ARCH_I386: u32 = 0x4000_0003;
/// `AUDIT_ARCH_*` of the machine this kernel is built for.
#[cfg(target_arch = "x86_64")]
pub const ARCH_NATIVE: u32 = 0xc000_003e;
/// `AUDIT_ARCH_*` of the machine this kernel is built for.
#[cfg(target_arch = "aarch64")]
pub const ARCH_NATIVE: u32 = 0xc000_00b7;
/// `AUDIT_ARCH_*` of the machine this kernel is built for.
#[cfg(target_arch = "riscv64")]
pub const ARCH_NATIVE: u32 = 0xc000_00f3;
/// A FreeBSD process's: none of Linux's. Its numbers mean other calls, so a
/// filter written for Linux must not recognise them, and every filter that
/// checks `arch`, as seccomp(2) tells them to, refuses.
pub const ARCH_FREEBSD: u32 = 0;

/// The one size of [`Data`], which programs can ask for (`BPF_LEN`).
const DATA_LEN: u32 = 64;
/// [`Data`] as the 32-bit words a program reads it by.
const DATA_WORDS: usize = DATA_LEN as usize / 4;
/// `BPF_MEMWORDS`: a program's scratch memory.
const MEM_WORDS: usize = 16;

/// `struct seccomp_data`: what a filter knows about a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Data {
    /// The call's number.
    pub nr: u32,
    /// Which table the number is from ([`ARCH_NATIVE`], [`ARCH_I386`]).
    pub arch: u32,
    /// The address past the instruction that made it.
    pub ip: u64,
    /// Its arguments.
    pub args: [u64; 6],
}

impl Data {
    /// The struct's bytes as 32-bit words. Every architecture this kernel
    /// runs on is little-endian, so the low half of a 64-bit field is first.
    fn words(&self) -> [u32; DATA_WORDS] {
        let mut w = [0; DATA_WORDS];
        w[0] = self.nr;
        w[1] = self.arch;
        w[2] = self.ip as u32;
        w[3] = (self.ip >> 32) as u32;
        for (i, a) in self.args.iter().enumerate() {
            w[4 + 2 * i] = *a as u32;
            w[5 + 2 * i] = (*a >> 32) as u32;
        }
        w
    }

    /// `struct seccomp_data` as the bytes userspace reads it in
    /// (`SECCOMP_IOCTL_NOTIF_RECV`).
    pub fn to_bytes(&self) -> [u8; DATA_LEN as usize] {
        let mut b = [0u8; DATA_LEN as usize];
        for (i, w) in self.words().iter().enumerate() {
            b[4 * i..4 * i + 4].copy_from_slice(&w.to_ne_bytes());
        }
        b
    }
}

/// `struct sock_filter`: one classic-BPF instruction.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Insn {
    /// What it does.
    pub code: u16,
    /// Instructions to skip when a comparison holds.
    pub jt: u8,
    /// And when it does not.
    pub jf: u8,
    /// Its constant.
    pub k: u32,
}

impl Insn {
    /// One from the eight bytes userspace keeps it in.
    pub fn from_bytes(b: &[u8; 8]) -> Self {
        Insn {
            code: u16::from_ne_bytes([b[0], b[1]]),
            jt: b[2],
            jf: b[3],
            k: u32::from_ne_bytes([b[4], b[5], b[6], b[7]]),
        }
    }

    /// `struct sock_filter` as user memory holds it.
    pub fn to_bytes(&self) -> [u8; 8] {
        let mut b = [0u8; 8];
        b[..2].copy_from_slice(&self.code.to_ne_bytes());
        b[2] = self.jt;
        b[3] = self.jf;
        b[4..].copy_from_slice(&self.k.to_ne_bytes());
        b
    }
}

/// The instructions `seccomp_check_filter` lets through, by their code
/// (`linux/bpf_common.h`, `linux/filter.h`).
pub mod op {
    /// `A = data[k]`, a 32-bit word.
    pub const LD_W_ABS: u16 = 0x20;
    /// `A = sizeof(struct seccomp_data)`.
    pub const LD_W_LEN: u16 = 0x80;
    /// `X = sizeof(struct seccomp_data)`.
    pub const LDX_W_LEN: u16 = 0x81;
    /// `A = k`.
    pub const LD_IMM: u16 = 0x00;
    /// `X = k`.
    pub const LDX_IMM: u16 = 0x01;
    /// `A = mem[k]`.
    pub const LD_MEM: u16 = 0x60;
    /// `X = mem[k]`.
    pub const LDX_MEM: u16 = 0x61;
    /// `mem[k] = A`.
    pub const ST: u16 = 0x02;
    /// `mem[k] = X`.
    pub const STX: u16 = 0x03;
    /// Answer `k`.
    pub const RET_K: u16 = 0x06;
    /// Answer `A`.
    pub const RET_A: u16 = 0x16;
    /// `X = A`.
    pub const TAX: u16 = 0x07;
    /// `A = X`.
    pub const TXA: u16 = 0x87;
    /// `A = -A`.
    pub const NEG: u16 = 0x84;
    /// `A += k`.
    pub const ADD_K: u16 = 0x04;
    /// `A -= k`.
    pub const SUB_K: u16 = 0x14;
    /// `A *= k`.
    pub const MUL_K: u16 = 0x24;
    /// `A /= k`.
    pub const DIV_K: u16 = 0x34;
    /// `A |= k`.
    pub const OR_K: u16 = 0x44;
    /// `A &= k`.
    pub const AND_K: u16 = 0x54;
    /// `A <<= k`.
    pub const LSH_K: u16 = 0x64;
    /// `A >>= k`.
    pub const RSH_K: u16 = 0x74;
    /// `A ^= k`.
    pub const XOR_K: u16 = 0xa4;
    /// `A += X`.
    pub const ADD_X: u16 = 0x0c;
    /// `A -= X`.
    pub const SUB_X: u16 = 0x1c;
    /// `A *= X`.
    pub const MUL_X: u16 = 0x2c;
    /// `A /= X`; dividing by 0 ends the program with the answer 0.
    pub const DIV_X: u16 = 0x3c;
    /// `A |= X`.
    pub const OR_X: u16 = 0x4c;
    /// `A &= X`.
    pub const AND_X: u16 = 0x5c;
    /// `A <<= X`.
    pub const LSH_X: u16 = 0x6c;
    /// `A >>= X`.
    pub const RSH_X: u16 = 0x7c;
    /// `A ^= X`.
    pub const XOR_X: u16 = 0xac;
    /// Skip `k`.
    pub const JA: u16 = 0x05;
    /// `A == k`.
    pub const JEQ_K: u16 = 0x15;
    /// `A > k`.
    pub const JGT_K: u16 = 0x25;
    /// `A >= k`.
    pub const JGE_K: u16 = 0x35;
    /// `A & k`.
    pub const JSET_K: u16 = 0x45;
    /// `A == X`.
    pub const JEQ_X: u16 = 0x1d;
    /// `A > X`.
    pub const JGT_X: u16 = 0x2d;
    /// `A >= X`.
    pub const JGE_X: u16 = 0x3d;
    /// `A & X`.
    pub const JSET_X: u16 = 0x4d;
}

/// Whether `prog` may be installed: Linux's `bpf_check_classic` and
/// `seccomp_check_filter`. What passes always ends, in at most its own
/// length, with an answer, having read nothing but [`Data`], its registers
/// and scratch words it wrote.
pub fn check(prog: &[Insn]) -> LxResult {
    check_ctx(prog, DATA_LEN)
}

/// [`check`] for a program that reads a context of `ctx_len` bytes instead
/// of a `struct seccomp_data`: io_uring's `struct io_uring_bpf_ctx`
/// (`io_uring_check_cbpf_filter` allows the same instructions).
pub fn check_ctx(prog: &[Insn], ctx_len: u32) -> LxResult {
    let len = prog.len();
    if len == 0 || len > MAX_INSNS {
        return Err(LxError::EINVAL);
    }
    let target = |pc: usize, skip: usize| pc + 1 + skip < len;
    for (pc, i) in prog.iter().enumerate() {
        let ok = match i.code {
            op::LD_W_ABS => i.k < ctx_len && i.k % 4 == 0,
            op::LD_MEM | op::LDX_MEM | op::ST | op::STX => (i.k as usize) < MEM_WORDS,
            op::DIV_K => i.k != 0,
            op::LSH_K | op::RSH_K => i.k < 32,
            op::JA => target(pc, i.k as usize),
            op::JEQ_K
            | op::JGT_K
            | op::JGE_K
            | op::JSET_K
            | op::JEQ_X
            | op::JGT_X
            | op::JGE_X
            | op::JSET_X => target(pc, i.jt as usize) && target(pc, i.jf as usize),
            op::LD_W_LEN
            | op::LDX_W_LEN
            | op::LD_IMM
            | op::LDX_IMM
            | op::RET_K
            | op::RET_A
            | op::TAX
            | op::TXA
            | op::NEG
            | op::ADD_K
            | op::SUB_K
            | op::MUL_K
            | op::OR_K
            | op::AND_K
            | op::XOR_K
            | op::ADD_X
            | op::SUB_X
            | op::MUL_X
            | op::DIV_X
            | op::OR_X
            | op::AND_X
            | op::LSH_X
            | op::RSH_X
            | op::XOR_X => true,
            _ => false,
        };
        if !ok {
            return Err(LxError::EINVAL);
        }
    }
    if !matches!(prog[len - 1].code, op::RET_K | op::RET_A) {
        return Err(LxError::EINVAL);
    }
    check_scratch(prog)
}

/// `check_load_and_stores`: no path reads a scratch word before writing it.
///
/// Jumps only go forward, so one pass sees every way into an instruction
/// before the instruction: `ways[pc]` is the words written on all of those
/// seen so far, all of them until there is one.
fn check_scratch(prog: &[Insn]) -> LxResult {
    let mut ways = Vec::new();
    ways.try_reserve_exact(prog.len())
        .map_err(|_| LxError::ENOMEM)?;
    ways.resize(prog.len(), u16::MAX);
    let mut written: u16 = 0;
    for (pc, i) in prog.iter().enumerate() {
        written &= ways[pc];
        match i.code {
            op::ST | op::STX => written |= 1 << i.k,
            op::LD_MEM | op::LDX_MEM if written & (1 << i.k) == 0 => {
                return Err(LxError::EINVAL);
            }
            op::JA => {
                ways[pc + 1 + i.k as usize] &= written;
                written = u16::MAX;
            }
            op::JEQ_K
            | op::JGT_K
            | op::JGE_K
            | op::JSET_K
            | op::JEQ_X
            | op::JGT_X
            | op::JGE_X
            | op::JSET_X => {
                ways[pc + 1 + i.jt as usize] &= written;
                ways[pc + 1 + i.jf as usize] &= written;
                written = u16::MAX;
            }
            // Nothing falls through a `ret`: the next instruction is only
            // reached by the jumps already counted in `ways`. Linux leaves
            // `written` as it is here, which refuses a few programs that
            // could not go wrong; the same ones are refused.
            _ => {}
        }
    }
    Ok(())
}

/// Run a program [`check`] accepted. Anything that could not happen in one
/// is answered with the strictest answer, never with a panic.
fn execute(prog: &[Insn], data: &[u32]) -> u32 {
    let data_len = (data.len() * 4) as u32;
    let (mut a, mut x) = (0u32, 0u32);
    let mut mem = [0u32; MEM_WORDS];
    let mut pc = 0usize;
    while let Some(i) = prog.get(pc) {
        pc += 1;
        let k = i.k;
        let branch = |holds: bool| if holds { i.jt as usize } else { i.jf as usize };
        match i.code {
            op::LD_W_ABS => match data.get(k as usize / 4) {
                Some(w) => a = *w,
                None => return RET_KILL_PROCESS,
            },
            op::LD_W_LEN => a = data_len,
            op::LDX_W_LEN => x = data_len,
            op::LD_IMM => a = k,
            op::LDX_IMM => x = k,
            op::LD_MEM => a = mem[k as usize % MEM_WORDS],
            op::LDX_MEM => x = mem[k as usize % MEM_WORDS],
            op::ST => mem[k as usize % MEM_WORDS] = a,
            op::STX => mem[k as usize % MEM_WORDS] = x,
            op::RET_K => return k,
            op::RET_A => return a,
            op::TAX => x = a,
            op::TXA => a = x,
            op::NEG => a = a.wrapping_neg(),
            op::ADD_K => a = a.wrapping_add(k),
            op::SUB_K => a = a.wrapping_sub(k),
            op::MUL_K => a = a.wrapping_mul(k),
            op::DIV_K => a = a.checked_div(k).unwrap_or(0),
            op::OR_K => a |= k,
            op::AND_K => a &= k,
            op::LSH_K => a = a.wrapping_shl(k),
            op::RSH_K => a = a.wrapping_shr(k),
            op::XOR_K => a ^= k,
            op::ADD_X => a = a.wrapping_add(x),
            op::SUB_X => a = a.wrapping_sub(x),
            op::MUL_X => a = a.wrapping_mul(x),
            op::DIV_X => match a.checked_div(x) {
                Some(q) => a = q,
                None => return 0,
            },
            op::OR_X => a |= x,
            op::AND_X => a &= x,
            // A 32-bit shift takes its count modulo 32, as the eBPF a
            // classic program is translated to does.
            op::LSH_X => a = a.wrapping_shl(x),
            op::RSH_X => a = a.wrapping_shr(x),
            op::XOR_X => a ^= x,
            op::JA => pc += k as usize,
            op::JEQ_K => pc += branch(a == k),
            op::JGT_K => pc += branch(a > k),
            op::JGE_K => pc += branch(a >= k),
            op::JSET_K => pc += branch(a & k != 0),
            op::JEQ_X => pc += branch(a == x),
            op::JGT_X => pc += branch(a > x),
            op::JGE_X => pc += branch(a >= x),
            op::JSET_X => pc += branch(a & x != 0),
            _ => return RET_KILL_PROCESS,
        }
    }
    RET_KILL_PROCESS
}

/// Run a program [`check_ctx`] accepted over the words of its context.
pub fn run_ctx(prog: &[Insn], ctx: &[u32]) -> u32 {
    execute(prog, ctx)
}

/// What the kernel does with a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Make it.
    Allow,
    /// Make it, and write it down.
    Log,
    /// Do not; answer this error, or 0 for 0.
    Errno(u16),
    /// Do not; `SIGSYS`, with this in `si_errno`.
    Trap(u16),
    /// Ask the tracer (`SECCOMP_RET_TRACE`), with this in the event's
    /// message: a `PTRACE_EVENT_SECCOMP` stop if it asked for them, else
    /// `ENOSYS`.
    Trace(u16),
    /// Ask the supervisor listening to the filter that answered it
    /// ([`Seccomp::listener_for`]); `ENOSYS` when there is none.
    UserNotif,
    /// The thread dies of `SIGSYS`, and the process if it was the last.
    KillThread,
    /// The process dies of `SIGSYS`.
    KillProcess,
    /// Strict mode: the thread dies of `SIGKILL`.
    KillStrict,
}

impl Verdict {
    /// What an answer of a filter means. One Linux does not define kills
    /// the process, as there.
    fn of(answer: u32) -> Self {
        let data = (answer & RET_DATA) as u16;
        match answer & RET_ACTION {
            RET_ALLOW => Verdict::Allow,
            RET_LOG => Verdict::Log,
            RET_ERRNO => Verdict::Errno(data.min(MAX_ERRNO)),
            RET_TRAP => Verdict::Trap(data),
            RET_TRACE => Verdict::Trace(data),
            RET_USER_NOTIF => Verdict::UserNotif,
            RET_KILL_THREAD => Verdict::KillThread,
            _ => Verdict::KillProcess,
        }
    }
}

/// `SECCOMP_GET_ACTION_AVAIL`: whether a filter that answers `action` gets
/// what it asks for.
pub fn action_available(action: u32) -> bool {
    matches!(
        action,
        RET_KILL_PROCESS
            | RET_KILL_THREAD
            | RET_TRAP
            | RET_ERRNO
            | RET_USER_NOTIF
            | RET_TRACE
            | RET_LOG
            | RET_ALLOW
    )
}

/// `/proc/sys/kernel/seccomp/actions_avail`: [`action_available`] by name,
/// strictest first.
pub const ACTIONS_AVAIL: &str = "kill_process kill_thread trap errno user_notif trace log allow";

/// A filter a thread installed, and those it had before.
///
/// Shared by every thread that inherited it: a chain is a list whose tails
/// many heads can share, and it never changes once built.
pub struct Filter {
    prog: Vec<Insn>,
    /// The one before it.
    prev: Option<Arc<Filter>>,
    /// The whole chain's cost, by [`MAX_INSNS_PER_PATH`]'s account.
    insns: usize,
    /// How many filters the chain has.
    count: usize,
    /// Installed with `SECCOMP_FILTER_FLAG_LOG` (`PTRACE_SECCOMP_GET_METADATA`).
    log: bool,
    /// Its listener's notifications (`SECCOMP_FILTER_FLAG_NEW_LISTENER`).
    notifier: Option<Arc<Notifier>>,
    /// The program's bytes, charged to the process that installed it.
    _charge: Charge,
}

impl Filter {
    /// `prog` in front of `prev`. `EINVAL` for a program [`check`] refuses,
    /// `ENOMEM` for a chain that would be too long.
    pub fn new(prog: Vec<Insn>, prev: Option<Arc<Filter>>, charge: Charge) -> LxResult<Arc<Self>> {
        Self::with_notifier(prog, prev, charge, None)
    }

    /// [`Self::new`] for a filter with a listener. `EBUSY` when the chain
    /// already has one: a call could not say which to ask.
    pub fn with_notifier(
        prog: Vec<Insn>,
        prev: Option<Arc<Filter>>,
        charge: Charge,
        notifier: Option<Arc<Notifier>>,
    ) -> LxResult<Arc<Self>> {
        Self::with_options(prog, prev, charge, notifier, false)
    }

    /// [`Self::with_notifier`], of a filter installed with
    /// `SECCOMP_FILTER_FLAG_LOG` when `log`.
    pub fn with_options(
        prog: Vec<Insn>,
        prev: Option<Arc<Filter>>,
        charge: Charge,
        notifier: Option<Arc<Notifier>>,
        log: bool,
    ) -> LxResult<Arc<Self>> {
        check(&prog)?;
        if notifier.is_some() && prev.as_ref().is_some_and(|p| p.has_listener()) {
            return Err(LxError::EBUSY);
        }
        let (insns, count) = prev.as_ref().map_or((0, 0), |p| (p.insns, p.count));
        let insns = insns + prog.len() + if count == 0 { 0 } else { INSNS_PER_FILTER };
        if insns > MAX_INSNS_PER_PATH {
            return Err(LxError::ENOMEM);
        }
        Ok(Arc::new(Filter {
            prog,
            prev,
            insns,
            count: count + 1,
            log,
            notifier,
            _charge: charge,
        }))
    }

    /// Whether a filter of the chain has a listener, still open: one that
    /// was closed is gone, as Linux frees `filter->notif` then.
    pub fn has_listener(&self) -> bool {
        self.chain()
            .any(|f| f.notifier.as_ref().is_some_and(|n| n.is_attached()))
    }

    /// Every filter of the chain, the newest first.
    fn chain(&self) -> impl Iterator<Item = &Filter> {
        core::iter::successors(Some(self), |f| f.prev.as_deref())
    }

    /// Ask every filter about `data`; the strictest answer wins, and among
    /// equals the newest filter's.
    ///
    /// Strictness is the action as a SIGNED number, which is how
    /// `KILL_PROCESS`, the only one with the top bit, is below
    /// `KILL_THREAD`, which is 0.
    pub fn run(&self, data: &Data) -> Verdict {
        Verdict::of(self.run_matched(data).0)
    }

    /// [`Self::run`]'s answer, and the filter that gave it.
    fn run_matched(&self, data: &Data) -> (u32, &Filter) {
        let words = data.words();
        let rank = |answer: u32| (answer & RET_ACTION) as i32;
        let mut strictest = RET_ALLOW;
        let mut matched = self;
        for f in self.chain() {
            let answer = execute(&f.prog, &words);
            if rank(answer) < rank(strictest) {
                strictest = answer;
                matched = f;
            }
        }
        (strictest, matched)
    }

    /// The `off`-th filter of the chain, counted from the oldest
    /// (`get_nth_filter`): `None` past the newest.
    pub fn nth_from_oldest(&self, off: u64) -> Option<&Filter> {
        let back = (self.count as u64).checked_sub(off)?.checked_sub(1)?;
        self.chain().nth(back as usize)
    }

    /// Installed with `SECCOMP_FILTER_FLAG_LOG`.
    pub fn logs(&self) -> bool {
        self.log
    }

    /// The program, as it was installed (`PTRACE_SECCOMP_GET_FILTER`).
    pub fn program(&self) -> &[Insn] {
        &self.prog
    }

    /// Whether `older` is this filter or one of those it was put in front of.
    fn descends_from(&self, older: &Filter) -> bool {
        self.chain().any(|f| core::ptr::eq(f, older))
    }
}

impl Drop for Filter {
    /// Take the chain apart one by one. Left to the fields' own drops, each
    /// filter would be freed from inside the drop of the one before it, and
    /// a chain of a few thousand one-instruction filters, which any process
    /// can build, would run off the end of the kernel stack. `into_inner`
    /// and not `try_unwrap`: of two threads that let go of the same filter
    /// at once, exactly one gets it.
    fn drop(&mut self) {
        // The last thread that could post to its listener is gone
        // (`seccomp_filter_release`): the supervisor hears `POLLHUP`.
        if let Some(n) = &self.notifier {
            n.orphan();
        }
        let mut next = self.prev.take();
        while let Some(mut f) = next.and_then(Arc::into_inner) {
            next = f.prev.take();
        }
    }
}

/// A thread's seccomp mode. Never loosened: see [`Self::may_enter_strict`]
/// and the install path.
#[derive(Clone, Default)]
pub enum Seccomp {
    /// Every call is made.
    #[default]
    Disabled,
    /// `read`, `write`, `exit` and `sigreturn`.
    Strict,
    /// What the filters say.
    Filter(Arc<Filter>),
}

impl Seccomp {
    /// `prctl(PR_GET_SECCOMP)`'s answer and `/proc/<pid>/status`' line.
    pub fn mode(&self) -> usize {
        match self {
            Seccomp::Disabled => MODE_DISABLED,
            Seccomp::Strict => MODE_STRICT,
            Seccomp::Filter(_) => MODE_FILTER,
        }
    }

    /// The filter chain of filter mode.
    pub fn chain(&self) -> Option<&Arc<Filter>> {
        match self {
            Seccomp::Filter(f) => Some(f),
            _ => None,
        }
    }

    /// How many filters there are (`Seccomp_filters:`).
    pub fn filters(&self) -> usize {
        match self {
            Seccomp::Filter(f) => f.count,
            _ => 0,
        }
    }

    /// Whether a system call has to be asked about.
    pub fn is_on(&self) -> bool {
        !matches!(self, Seccomp::Disabled)
    }

    /// `seccomp_may_assign_mode`: a mode, once taken, is not left for
    /// another.
    pub fn may_enter_strict(&self) -> bool {
        !matches!(self, Seccomp::Filter(_))
    }

    /// The filter a new one goes in front of. `EINVAL` in strict mode.
    pub fn filter_to_extend(&self) -> LxResult<Option<Arc<Filter>>> {
        match self {
            Seccomp::Disabled => Ok(None),
            Seccomp::Strict => Err(LxError::EINVAL),
            Seccomp::Filter(f) => Ok(Some(f.clone())),
        }
    }

    /// `seccomp_can_sync_threads` for one sibling: whether a thread in this
    /// mode loses nothing by taking `caller`'s in its place -- it has no
    /// filter, or only ones the caller has too.
    pub fn may_be_replaced_by(&self, caller: &Seccomp) -> bool {
        match (self, caller) {
            (Seccomp::Disabled, _) => true,
            (Seccomp::Filter(mine), Seccomp::Filter(theirs)) => theirs.descends_from(mine),
            _ => false,
        }
    }

    /// Who to ask about the call `data` describes, which the filters
    /// answered [`Verdict::UserNotif`]: the listener of the filter that
    /// answered it, if it has one.
    pub fn listener_for(&self, data: &Data) -> Option<Arc<Notifier>> {
        match self {
            Seccomp::Filter(f) => {
                let (answer, matched) = f.run_matched(data);
                (answer & RET_ACTION == RET_USER_NOTIF)
                    .then(|| matched.notifier.clone())
                    .flatten()
            }
            _ => None,
        }
    }

    /// What to do with the call `data` describes.
    pub fn verdict(&self, data: &Data) -> Verdict {
        match self {
            Seccomp::Disabled => Verdict::Allow,
            Seccomp::Strict if strict_allows(data.arch, data.nr) => Verdict::Allow,
            Seccomp::Strict => Verdict::KillStrict,
            Seccomp::Filter(f) => f.run(data),
        }
    }
}

/// `mode1_syscalls`: `read`, `write`, `exit` and the `sigreturn` of the
/// table `arch` names.
fn strict_allows(arch: u32, nr: u32) -> bool {
    let calls: [u32; 4] = match arch {
        ARCH_I386 => [3, 4, 1, 119],
        #[cfg(target_arch = "x86_64")]
        ARCH_NATIVE => [0, 1, 60, 15],
        #[cfg(not(target_arch = "x86_64"))]
        ARCH_NATIVE => [63, 64, 93, 139],
        _ => return false,
    };
    calls.contains(&nr)
}

#[cfg(test)]
mod tests;
