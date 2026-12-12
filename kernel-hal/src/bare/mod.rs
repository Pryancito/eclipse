cfg_if! {
    if #[cfg(target_arch = "x86_64")] {
        #[path = "arch/x86_64/mod.rs"]
        mod arch;
        pub use self::arch::{special as x86_64, timer_interrupt_vector, vcpu, virt};
    } else if #[cfg(any(target_arch = "riscv32", target_arch = "riscv64"))] {
        #[path = "arch/riscv/mod.rs"]
        pub mod arch;
        pub use self::arch::{sbi, timer_interrupt_vector, vcpu, virt};
    } else if #[cfg(target_arch = "aarch64")] {
        #[path = "arch/aarch64/mod.rs"]
        pub mod arch;
        pub use self::arch::{timer_interrupt_vector, vcpu, virt};
    }
}

/// The cache counters' arch half, for `crate::cache_stat`.
pub(crate) use self::arch::pmu;

// Every per-CPU array indexed by the dense logical cpu id (`lock::CPUS`, the
// scheduler's `GLOBAL_RUNTIME`, our `percpu`) must cover `config::MAX_CORE_NUM`.
const _: () = assert!(crate::config::MAX_CORE_NUM <= lock::MAX_CORE_NUM);
#[cfg(feature = "qemu-debug-console")]
pub(crate) mod debug_console;

pub mod boot;
pub mod input_poll;
pub mod mem;
pub mod net;
pub mod percpu;
pub mod stack_guard;
pub mod thread;
pub mod timer;
pub(crate) mod uaccess;
#[cfg(target_arch = "x86_64")]
pub mod vmalloc;
#[cfg(target_arch = "x86_64")]
pub mod vmap_stack;

pub use self::arch::{config, cpu, interrupt, vm};
pub use super::hal_fn::{rand, vdso};

hal_fn_impl_default!(rand, vdso);
