//! Event handler and device tree.

pub mod bounded_drain;
pub mod deferred_job;
mod event_listener;
pub mod fat_ptr;
pub mod gic_banked;
mod id_allocator;
mod irq_manager;

#[cfg(feature = "graphic")]
mod graphic_console;
#[cfg(feature = "graphic")]
mod shadow_fb;

pub mod devicetree;
pub mod dma;
pub mod dma_provider;
pub mod dma_sync;
/// The kernel hooks, doubled for the host test build -- one definition for the
/// whole crate, because `#[no_mangle]` allows exactly one.
#[cfg(test)]
pub mod host_hooks;

pub(super) use id_allocator::IdAllocator;
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
pub(super) use irq_manager::run_irq_handler_ref;
pub(super) use irq_manager::{run_irq_handler, IrqManager};

pub use bounded_drain::{bounded_drain, DRAIN_BURST};
pub use event_listener::{EventHandler, EventListener};
pub use fat_ptr::{
    dyn_fat_ptr_live, heap_smash_suspected, note_heap_smash_suspected, set_vtable_max,
};

#[cfg(feature = "graphic")]
pub use graphic_console::{dead_display_skips, note_panicking, GraphicConsole};
#[cfg(feature = "graphic")]
pub use shadow_fb::ShadowFramebuffer;
