//! eBPF: what `bpf(2)` loads, checks and runs.
//!
//! A program is checked once, when it is loaded ([`verifier::verify`]), and
//! run as often as its hook fires ([`interp::run`]). The verifier is what
//! Linux's is for: it refuses a program that might read or write memory it
//! was not given, leak a kernel pointer to an unprivileged user, use a
//! register it never set, loop, or leave a ring buffer record held. The
//! interpreter then checks every load and store AGAIN, against the regions
//! the run was handed ([`interp`]): a pointer here is a region number and an
//! offset, never a kernel address, so a hole in the verifier makes a program
//! stop with `0` rather than touch kernel memory. A faulty program must
//! never bring the kernel down; this is the second wall that keeps it so.
//!
//! What it does not have (and refuses at load time rather than pretending):
//! bpf-to-bpf calls, kfuncs, tail calls, BTF, loops (a back edge is refused,
//! as a kernel without bounded-loop support did), JIT.

#![cfg_attr(not(test), no_std)]
#![deny(unsafe_code)]

extern crate alloc;

// Map values, the stack and the context are little-endian byte arrays
// (`mem`); a big-endian port would have to say what a narrow load means.
#[cfg(target_endian = "big")]
compile_error!("ebpf: little-endian machines only");

pub mod alu;
pub mod ctx;
pub mod helpers;
pub mod insn;
pub mod interp;
pub mod map;
pub mod mem;
pub mod scalar;
pub mod verifier;

#[cfg(test)]
mod tests;

/// The errors `bpf(2)` answers with, by their Linux numbers' names; the
/// kernel side maps them to its own error type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// `EINVAL`: a malformed request or program.
    Inval,
    /// `EACCES`: the verifier found the program unsafe.
    Acces,
    /// `EPERM`: not allowed to this caller.
    Perm,
    /// `E2BIG`: too large (a program, a map, a verifier search).
    TooBig,
    /// `ENOMEM`.
    NoMem,
    /// `ENOENT`: no such element.
    NoEnt,
    /// `EEXIST`: the element is there already.
    Exist,
    /// `EFAULT`.
    Fault,
    /// `ENOTSUPP` (524): an operation this map type has not got.
    NotSupp,
    /// `EBUSY`.
    Busy,
    /// `EBADF`: an fd in the program is not a map.
    BadFd,
}

pub type Result<T> = core::result::Result<T, Error>;

/// `BPF_PROG_TYPE_*` this kernel loads.
pub mod prog_type {
    pub const SOCKET_FILTER: u32 = 1;
    pub const KPROBE: u32 = 2;
    pub const TRACEPOINT: u32 = 5;
}

/// `BPF_MAP_TYPE_*` this kernel makes.
pub mod map_type {
    pub const HASH: u32 = 1;
    pub const ARRAY: u32 = 2;
    pub const RINGBUF: u32 = 27;
}
