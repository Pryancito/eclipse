//! The host tests' hooks into the NVIDIA driver (`nvidia.rs`).

use core::sync::atomic::AtomicUsize;
use lock::Mutex;

/// What the host tests run on every [`super::gpu_spin`]: the fake GPU's PBDMA,
/// for a wait that is only satisfied by a ring the driver does not drive.
pub(in crate::display) static GPU_SPIN_HOOK: Mutex<Option<alloc::boxed::Box<dyn Fn() + Send>>> =
    Mutex::new(None);
/// How many `CHANNEL_ALLOC`s are waiting on a context-0 teardown right now
/// (`wait_for_ctx0_reset`); the harness models the respawn with it.
pub(in crate::display) static CTX0_RESET_WAITERS: AtomicUsize = AtomicUsize::new(0);
/// Runs inside a client context's teardown, between its removal from the pid
/// registry and the RM's `ctx_free`: the harness lands a newcomer there.
pub(in crate::display) static CTX_TEARDOWN_HOOK: Mutex<Option<alloc::boxed::Box<dyn Fn() + Send>>> =
    Mutex::new(None);
/// Run a harness hook once. It is taken out for the call, so a hook that
/// reaches the same point itself does not re-enter, and put back after.
pub(super) fn run_test_hook(slot: &Mutex<Option<alloc::boxed::Box<dyn Fn() + Send>>>) {
    let hook = slot.lock().take();
    if let Some(hook) = hook {
        hook();
        *slot.lock() = Some(hook);
    }
}
