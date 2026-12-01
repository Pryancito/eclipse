//! External interrupt request and handle.

/// El bloque de configuracion de interrupciones del RP1 de la Raspberry Pi 5.
///
/// Sin `cfg` de arquitectura a proposito: no tiene nada de aarch64 -- son
/// accesos `u32` volatiles a una ventana de PCIe -- asi que un buffer del host
/// lo contesta igual que la placa, y sus tests corren donde corren los demas.
pub mod rp1;

/// El reparto de MSI del puente del BCM2712 de la Raspberry Pi 5: el otro
/// extremo del cable del que [`rp1`] es el lado del dispositivo.
///
/// Sin `cfg` de arquitectura por la misma razon que `rp1`: son accesos `u32`
/// volatiles a una ventana de registros, que un buffer del host contesta igual
/// que la placa.
pub mod bcm2712_mip;

/// Interrupt remapping: the remappable form of an MSI or a redirection
/// entry, when an IOMMU remaps interrupts.
pub mod remap;

/// Which CPUs a shared device interrupt goes to (`irq_routing=`).
pub mod routing;

/// Who is told about each interrupt a controller dispatches, for the per-CPU
/// counts in `/proc/interrupts`.
pub mod observe;

cfg_if::cfg_if! {
    if #[cfg(any(target_arch = "riscv32", target_arch = "riscv64"))] {
        mod riscv_intc;
        mod riscv_plic;

        /// Implementation of risc-v interrupt controller.
        #[doc(cfg(any(target_arch = "riscv32", target_arch = "riscv64")))]
        pub mod riscv {
            pub use super::riscv_intc::{Intc, ScauseIntCode};
            pub use super::riscv_plic::Plic;
        }
    } else if #[cfg(any(target_arch = "x86", target_arch = "x86_64"))] {
        mod x86_apic;
        /// Implementation of x86 Advanced Programmable Interrupt Controller.
        #[doc(cfg(any(target_arch = "x86", target_arch = "x86_64")))]
        pub mod x86 {
            pub use super::x86_apic::Apic;
        }
    } else if #[cfg(target_arch = "aarch64")] {
        pub mod gic_400;
    }
}

/// The GICv2 driver, pulled into the host build for its tests alone.
///
/// It is `cfg`-ed to aarch64 above, so no job that runs tests ever compiled a
/// line of it -- and what it gets wrong is per-core register banking, which is
/// exactly the sort of thing that needs a test rather than a boot. Nothing in
/// it is architecture-specific: the distributor and CPU interface are reached
/// through volatile `u32` accesses, which a host buffer answers as well as a
/// board does.
///
/// `dead_code` is allowed on this copy alone: nothing outside the module's own
/// tests calls into it here, while the real aarch64 build keeps every warning
/// it had.
#[cfg(all(test, not(target_arch = "aarch64")))]
#[path = "gic_400.rs"]
#[allow(dead_code)]
mod gic_400_host_tests;

/// The RISC-V PLIC, pulled into the host build for its tests alone.
///
/// Same arrangement, and same reason, as the GIC above: it is `cfg`-ed to
/// riscv, so no job that runs tests ever compiled a line of it. What it gets
/// wrong is per-hart register *addresses* and a number it reads out of a device
/// register, both of which a host buffer answers for exactly as a board does --
/// the only thing it cannot answer is `tp`, so `cpu_id` has a host path that a
/// test sets (see `riscv_plic.rs`).
#[cfg(all(test, not(any(target_arch = "riscv32", target_arch = "riscv64"))))]
#[path = "riscv_plic.rs"]
#[allow(dead_code)]
mod riscv_plic_host_tests;

/// The RISC-V per-hart interrupt controller, pulled into the host build for its
/// tests alone.
///
/// Third of the three, and the one with the least architecture in it: the only
/// riscv-specific thing it touches is the `sie` CSR, which `riscv_intc.rs`
/// doubles for the host. What that one import hid is a `.unwrap()` in
/// `handle_irq` -- a kernel panic reached from the trap handler by any interrupt
/// cause the file does not know -- and a handler called with the lock that
/// registering one takes still held.
#[cfg(all(test, not(any(target_arch = "riscv32", target_arch = "riscv64"))))]
#[path = "riscv_intc.rs"]
#[allow(dead_code)]
mod riscv_intc_host_tests;
