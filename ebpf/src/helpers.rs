//! The helper functions a program may call, and what each takes and gives.

use crate::prog_type;

pub const MAP_LOOKUP_ELEM: i32 = 1;
pub const MAP_UPDATE_ELEM: i32 = 2;
pub const MAP_DELETE_ELEM: i32 = 3;
pub const KTIME_GET_NS: i32 = 5;
pub const GET_PRANDOM_U32: i32 = 7;
pub const GET_SMP_PROCESSOR_ID: i32 = 8;
pub const GET_CURRENT_PID_TGID: i32 = 14;
pub const GET_CURRENT_UID_GID: i32 = 15;
pub const SKB_LOAD_BYTES: i32 = 26;
pub const GET_SOCKET_COOKIE: i32 = 46;
pub const GET_SOCKET_UID: i32 = 47;
pub const KTIME_GET_BOOT_NS: i32 = 125;
pub const RINGBUF_OUTPUT: i32 = 130;
pub const RINGBUF_RESERVE: i32 = 131;
pub const RINGBUF_SUBMIT: i32 = 132;
pub const RINGBUF_DISCARD: i32 = 133;
pub const RINGBUF_QUERY: i32 = 134;
pub const KTIME_GET_COARSE_NS: i32 = 160;

/// What an argument register must hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arg {
    /// Not used: left as it is.
    None,
    /// A map (`BPF_LD_MAP_FD`); `ring` says whether it must be a ring buffer.
    Map { ring: bool },
    /// Readable memory of the map's `key_size` bytes (stack or map value).
    Key,
    /// Readable memory of the map's `value_size` bytes.
    Value,
    /// Readable memory, its size in the next argument ([`Arg::Size`]).
    Mem,
    /// Writable memory (the helper fills it), its size in the next
    /// argument. Stack only; marked as written by the call.
    UninitMem,
    /// The size of the memory in the argument before: a bounded scalar,
    /// not zero.
    Size,
    /// A known constant, the size of what a ring buffer reserves.
    ConstAllocSize,
    /// A ring buffer record from `bpf_ringbuf_reserve`, unmoved; the call
    /// releases it.
    Release,
    /// The program's context.
    Ctx,
    /// Any initialized value (a pointer only where leaking one is allowed).
    Anything,
}

/// What `r0` holds after the call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ret {
    /// A number.
    Integer,
    /// Nothing (`r0` is unreadable).
    Void,
    /// A pointer to the map's value, or NULL.
    MapValueOrNull,
    /// A ring buffer record of the constant size in r2, or NULL; a
    /// reference the program must give back.
    AllocOrNull,
}

#[derive(Clone, Copy, Debug)]
pub struct Proto {
    pub args: [Arg; 5],
    pub ret: Ret,
}

const fn p(args: [Arg; 5], ret: Ret) -> Proto {
    Proto { args, ret }
}

use Arg::*;

/// The prototype of helper `id` for a program of `prog_type`, loaded by a
/// caller that is `capable` (`CAP_BPF`) or not. `None`: not this program's
/// to call.
pub fn proto(id: i32, prog: u32, capable: bool) -> Option<Proto> {
    // `bpf_base_func_proto` without `CAP_BPF`: the map helpers, the
    // clocks, the random number, the CPU, and the ring buffer.
    let base = match id {
        MAP_LOOKUP_ELEM => Some(p(
            [Map { ring: false }, Key, None, None, None],
            Ret::MapValueOrNull,
        )),
        MAP_UPDATE_ELEM => Some(p(
            [Map { ring: false }, Key, Value, Anything, None],
            Ret::Integer,
        )),
        MAP_DELETE_ELEM => Some(p(
            [Map { ring: false }, Key, None, None, None],
            Ret::Integer,
        )),
        KTIME_GET_NS | KTIME_GET_BOOT_NS | KTIME_GET_COARSE_NS | GET_PRANDOM_U32
        | GET_SMP_PROCESSOR_ID => Some(p([None; 5], Ret::Integer)),
        RINGBUF_OUTPUT => Some(p(
            [Map { ring: true }, Mem, Size, Anything, None],
            Ret::Integer,
        )),
        RINGBUF_RESERVE => Some(p(
            [Map { ring: true }, ConstAllocSize, Anything, None, None],
            Ret::AllocOrNull,
        )),
        RINGBUF_SUBMIT | RINGBUF_DISCARD => {
            Some(p([Release, Anything, None, None, None], Ret::Void))
        }
        RINGBUF_QUERY => Some(p(
            [Map { ring: true }, Anything, None, None, None],
            Ret::Integer,
        )),
        _ => Option::None,
    };
    if base.is_some() {
        return base;
    }
    match prog {
        prog_type::SOCKET_FILTER => match id {
            // `sk_filter_func_proto`.
            SKB_LOAD_BYTES => Some(p([Ctx, Anything, UninitMem, Size, None], Ret::Integer)),
            GET_SOCKET_COOKIE | GET_SOCKET_UID => {
                Some(p([Ctx, None, None, None, None], Ret::Integer))
            }
            _ => Option::None,
        },
        // Tracing programs need `CAP_BPF` (or `CAP_SYS_ADMIN`) to load at
        // all, and `CAP_PERFMON` in Linux for the current-task helpers.
        prog_type::KPROBE | prog_type::TRACEPOINT if capable => match id {
            GET_CURRENT_PID_TGID | GET_CURRENT_UID_GID => Some(p([None; 5], Ret::Integer)),
            _ => Option::None,
        },
        _ => Option::None,
    }
}

/// What a helper asks of the kernel around the run.
pub trait Env {
    /// `CLOCK_MONOTONIC` in nanoseconds.
    fn ktime_ns(&self) -> u64;
    /// `CLOCK_BOOTTIME` in nanoseconds.
    fn boot_ns(&self) -> u64 {
        self.ktime_ns()
    }
    fn prandom_u32(&self) -> u32;
    fn cpu(&self) -> u32;
    /// `tgid << 32 | pid` of the current task.
    fn pid_tgid(&self) -> u64 {
        0
    }
    /// `gid << 32 | uid` of the current task.
    fn uid_gid(&self) -> u64 {
        0
    }
    /// The socket's cookie and owner uid, for a socket filter.
    fn socket_cookie(&self) -> u64 {
        0
    }
    fn socket_uid(&self) -> u32 {
        65534
    }
}
