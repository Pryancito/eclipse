//! Hardware Abstraction Layer

#![cfg_attr(not(feature = "libos"), no_std)]
// Only the test harness needs this now: `utils::test_frames` keys its frame
// accounting on the host thread id to tell one `#[test]` from another.
// `libos::cpu` used to want it too, for a `cpu_id()` that was the host thread
// id cast to `u8` -- which is why that gate was unconditional, and why it is
// not any more.
#![cfg_attr(all(feature = "libos", test), feature(thread_id_value))]
// The native `#[bench]` harness, asked for only in a test build: the rows live
// in `#[cfg(test)] mod benches` next to the code they measure, because
// `mod common` is private and a `benches/` target would not see a single one
// of these helpers. See `docs/README-benchmarks.md`.
#![cfg_attr(test, feature(test))]
#![feature(doc_cfg)]
// `Arc::try_new` for fallible timer-waker cells (OOM → bool, not panic).
#![feature(allocator_api)]
// #![feature(core_intrinsics)]
#![allow(clippy::uninit_vec)]
#![deny(warnings)]
// Kani's own `assert!` ends in a `;`, which `const _: () = assert!(..)` turns
// into this warning; only under `cargo kani` (docs/README-kani.md).
#![cfg_attr(kani, allow(semicolon_in_expressions_from_non_local_macros))]
#![allow(unsafe_code)]
// JUST FOR DEBUG
#![allow(dead_code)]

extern crate alloc;
#[cfg(test)]
extern crate test;
#[macro_use]
extern crate log;
/// Under Kani, `trace!` and `debug!` compile to nothing. The verifier does
/// not know the run-time log level is off, so it would follow the
/// formatting of every traced value bit by bit (a `Debug` of `MMUFlags`
/// alone is a walk over its flag names), and a page-table proof ran out of
/// memory doing that. Logging changes nothing a proof checks.
// zCore's per-CPU frame lists are compiled into this crate under Kani
// (`utils/pcp_kani.rs`), and they name this crate as zCore does.
#[cfg(all(kani, feature = "libos"))]
extern crate self as kernel_hal;

#[cfg(kani)]
macro_rules! trace {
    ($($arg:tt)*) => {};
}
#[cfg(kani)]
macro_rules! debug {
    ($($arg:tt)*) => {};
}
#[macro_use]
extern crate cfg_if;
#[macro_use]
extern crate lazy_static;

#[macro_use]
mod macros;

mod common;
pub mod config;
mod hal_fn;
mod kernel_handler;
mod utils;

pub mod drivers;

/// Interrupt-safe synchronization primitives shared by kernel subsystems.
pub mod sync {
    pub use zcore_drivers::sync::*;
}

cfg_if! {
    if #[cfg(feature = "libos")] {
        #[path = "libos/mod.rs"]
        mod imp;
    } else {
        #[path = "bare/mod.rs"]
        mod imp;
    }
}

/// The per-CPU block, pulled into the host build for its tests alone.
///
/// `bare/` is `not(feature = "libos")`, and the host suite is a `libos` build,
/// so nothing outside a kernel build had ever compiled this module — while the
/// emulator, which does, boots one or two cores and never exercises what it
/// decides. The module carries its own seams for the two things it cannot have
/// on a host (the per-CPU register and the hardware CPU id); everything else it
/// runs here is the code the machine runs.
#[cfg(all(test, feature = "libos"))]
#[path = "bare/percpu.rs"]
mod bare_percpu;

/// The coroutine stacks' guard bands, the same way. The split of a huge
/// mapping they test is the path riscv64 takes on every stack (aarch64 never
/// splits a live block: see `SPLITS_LIVE_BLOCKS` there), and
/// the x86_64 emulator never does.
#[cfg(all(test, feature = "libos", target_arch = "x86_64"))]
#[path = "bare/stack_guard.rs"]
mod bare_stack_guard;
#[cfg(all(test, feature = "libos", target_arch = "x86_64"))]
#[path = "bare/vmalloc.rs"]
mod bare_vmalloc;
/// The two x86_64 windows of scattered frames -- coroutine stacks and large
/// heap blocks -- pulled into the host build for their tests, the same way:
/// they run on [`utils::page_table`] with the x86 entry format, and only the
/// loaded root is a test seam. Their failure paths (a window that cannot be
/// built, a stack that gets half its frames, a full window) are exactly what
/// an emulator boot never reaches and what real hardware did.
#[cfg(all(test, feature = "libos", target_arch = "x86_64"))]
#[path = "bare/vmap_stack.rs"]
mod bare_vmap_stack;

pub(crate) use config::KCONFIG;
pub(crate) use kernel_handler::KHANDLER;

/// Whether this HAL runs guest user code natively inside a host process
/// (`libos`) instead of on the machine itself.
///
/// The two differ in what a user context can actually carry: the libos
/// trap path, for one, saves and restores only the user `fsbase` and
/// discards `gsbase` outright (`push 0  # ignore gs_base` in
/// `syscall_fn_entry`), because the host runtime owns `gs`. Callers that
/// would otherwise promise user code something the HAL cannot deliver ask
/// here first.
pub const LIBOS: bool = cfg!(feature = "libos");

#[cfg(feature = "graphic")]
pub use common::boot_logo;
pub use common::{
    addr, affinity_walk, amdvi, boot_marks, cache_maint, cache_stat, cmdline, console, context,
    cpu_topology, cpu_trace, deadline, defs::*, dma_pin, dma_quarantine, fault_diag, fault_slots,
    getcpu, hart_walk, hwvirt, iommu, ioport, ipi::*, irq_inflight, kaddr, kstats, ksyms, ktop,
    local_count, nohz, oops_log, panic_lock, phys_watch, shrinker, stage2, stop_screen, taint,
    timer_waker, timer_why, uaccess, user, user_path, vpmu, vtd, watchpoint,
};
pub use config::KernelConfig;
pub use imp::{
    boot::{primary_init, primary_init_early, secondary_init},
    *,
};
pub use kernel_handler::KernelHandler;
pub use utils::{deferred_job, lazy_init::LazyInit, mpsc_queue::MpscQueue};
