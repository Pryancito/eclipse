//! Which family locks a cpu holds, for the re-entry tripwire.

pub(super) const REENTRY_DEPTH: usize = 16;
/// The locks this cpu holds: the first `len` of `locks`. The count is what
/// keeps the tripwire cheap: a cpu holds none or one nearly always, and every
/// acquisition used to look through all sixteen places three times.
pub(super) struct Held {
    pub(super) len: usize,
    locks: [usize; REENTRY_DEPTH],
}

impl Held {
    pub(super) const fn new() -> Self {
        Held {
            len: 0,
            locks: [0; REENTRY_DEPTH],
        }
    }

    #[inline]
    pub(super) fn contains(&self, lock_ptr: usize) -> bool {
        self.locks[..self.len.min(REENTRY_DEPTH)].contains(&lock_ptr)
    }

    /// Past [`REENTRY_DEPTH`] a lock is not kept, only missed by the tripwire.
    #[inline]
    pub(super) fn push(&mut self, lock_ptr: usize) {
        if let Some(slot) = self.locks.get_mut(self.len) {
            *slot = lock_ptr;
            self.len += 1;
        }
    }

    /// Takes the last `lock_ptr` out, wherever it is: guards need not go in
    /// the order they came.
    #[inline]
    pub(super) fn pop(&mut self, lock_ptr: usize) {
        let len = self.len.min(REENTRY_DEPTH);
        if let Some(at) = self.locks[..len].iter().rposition(|p| *p == lock_ptr) {
            self.locks.copy_within(at + 1..len, at);
            self.len = len - 1;
        }
    }
}
