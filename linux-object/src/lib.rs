//! Linux kernel objects

#![no_std]
// `#[bench]` and `test::Bencher` are libtest's, and still unstable. Most of
// this crate's rows live in the `benches/` targets, but the syscall-accounting
// ones cannot: `ProcPerf::record` is private to `perf`, which is the point of
// it -- so those rows sit in `#[cfg(test)]` modules beside the code, the way
// `linux-syscall` and `kernel-hal` do it. Gated on `test` so a kernel build
// never asks for the feature.
#![cfg_attr(test, feature(test))]
#![deny(warnings)]
// Kani's own `assert!` ends in a `;`, which `const _: () = assert!(..)` turns
// into this warning; only under `cargo kani` (docs/README-kani.md).
#![cfg_attr(kani, allow(semicolon_in_expressions_from_non_local_macros))]
// #![deny(missing_docs)] 形同虚设了
#![allow(clippy::upper_case_acronyms)]
#![allow(clippy::uninit_vec)]

#[macro_use]
extern crate alloc;
#[cfg(test)]
extern crate test;

#[macro_use]
extern crate log;

// layer 0
pub mod aio;
pub mod boot_trace;
pub mod bpf;
pub mod cgroup;
pub mod coredump;
pub mod error;

// layer 1
pub mod fs;
#[cfg(test)]
mod heap_requests;
pub mod hugetlb;

// layer 2
pub mod ipc;
pub mod kconfig;
pub mod kmem;
mod kmem_zircon;
pub mod kprobe;
pub mod landlock;
pub mod loadavg;
pub mod loader;
pub mod net;
pub mod perf;
pub mod process;
pub mod seccomp;
pub mod signal;
pub mod sud;
pub mod swap_reclaim;
pub mod sync;
pub mod syscall_stats;
pub mod sysctl;
pub mod thread;
pub mod time;
pub mod uname;
pub mod uprobe;
pub mod vdso;
pub mod vsyscall;
