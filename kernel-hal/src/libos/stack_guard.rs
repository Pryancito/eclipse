//! Hosted (libos) stub of the bare-metal coroutine stack guard.
//!
//! Hosted builds run on the host's threads and page tables — there is no
//! kernel physmap through which a physical-memory write could alias a live
//! executor stack — so the alias probe is trivially false. This keeps callers
//! (e.g. the physical-VMO diagnostics in `zircon-object`) building unchanged
//! on both substrates.

/// See `bare::stack_guard::paddr_aliases_stack`; never true on hosted builds.
pub fn paddr_aliases_stack(_paddr: usize, _len: usize) -> bool {
    false
}

// A hosted build has no DMA, no frame pool and no quarantine, so there is
// nothing for a pin to hold a free against: these stay no-ops rather than
// driving `crate::dma_pin`, whose entries nothing here would ever release.
pub fn dma_pin_user(_paddr: usize, _pages: usize) -> crate::HalResult {
    Ok(())
}
pub fn dma_unpin_user(_paddr: usize, _pages: usize) {}
pub fn dma_user_pinned(_paddr: usize, _pages: usize) -> bool {
    false
}
pub fn dma_hold_if_pinned(_paddr: usize, _pages: usize) -> bool {
    false
}
