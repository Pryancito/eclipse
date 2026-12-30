//! Linux native AIO (`io_setup`, `io_submit`, `io_getevents`, ...): the
//! contexts a process holds and the completions queued in each.
//!
//! Every request is carried out when it is submitted (as Linux does for a
//! buffered file), so a context is only a queue of finished events; the
//! syscalls are in `linux-syscall`'s `file/aio.rs`.

use alloc::collections::{BTreeMap, VecDeque};
use alloc::sync::Arc;
use lock::Mutex;

/// `struct io_event`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IoEvent {
    pub data: u64,
    pub obj: u64,
    pub res: i64,
    pub res2: i64,
}

/// One context: room for `max` completions not yet reaped, and the user
/// range its id names (`len` bytes at the id), unmapped by `io_destroy`.
pub struct AioCtx {
    pub max: usize,
    pub len: usize,
    pub events: Mutex<VecDeque<IoEvent>>,
}

/// The contexts of one process, by id. A child of `fork` has none
/// (`mm` is new) and `execve` takes them away.
#[derive(Default)]
pub struct AioContexts(Mutex<BTreeMap<usize, Arc<AioCtx>>>);

impl AioContexts {
    pub fn insert(&self, id: usize, ctx: Arc<AioCtx>) {
        self.0.lock().insert(id, ctx);
    }
    pub fn get(&self, id: usize) -> Option<Arc<AioCtx>> {
        self.0.lock().get(&id).cloned()
    }
    pub fn remove(&self, id: usize) -> Option<Arc<AioCtx>> {
        self.0.lock().remove(&id)
    }
    pub fn clear(&self) {
        self.0.lock().clear();
    }
    /// How many contexts, for `aio-nr`.
    pub fn len(&self) -> usize {
        self.0.lock().len()
    }
    /// Whether there are none.
    pub fn is_empty(&self) -> bool {
        self.0.lock().is_empty()
    }
}
