//! What Linux's `exec_update_lock` is for: a caller that checked its right
//! to reach into a process -- `process_vm_readv`/`writev`, `pidfd_getfd` --
//! must not use that check against the image an `execve` puts in its place.
//!
//! `execve` keeps the root VMAR and loads the new image into it, so the
//! VMAR alone cannot tell the image the caller was allowed into from a
//! set-user-ID one that replaced it while a slow buffer of the caller's was
//! being read. A caller reads [`ExecGate::seq`] before its permission check
//! and then reaches into the process only through [`ExecGate::enter`], one
//! page at a time; `execve` calls [`ExecGate::begin_exec`] before it tears
//! the old image down or commits new credentials, and that waits for every
//! page already in flight. So a page is copied to or from the old image, or
//! not at all.
//!
//! No lock is held across the copy of a page: the copy may have to read the
//! page in from a disk, and the process's `aspace_lock` is an IRQ-off
//! spinlock.

use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering::SeqCst};

/// See the module doc.
#[derive(Default)]
pub struct ExecGate {
    /// How many `execve`s the process has begun.
    seq: AtomicU64,
    /// How many remote accesses are inside [`ExecGate::enter`] now.
    inside: AtomicUsize,
}

/// One remote access to the image a permission check was made for; the
/// image is not replaced while it lives.
pub struct Inside<'a>(&'a ExecGate);

impl Drop for Inside<'_> {
    fn drop(&mut self) {
        self.0.inside.fetch_sub(1, SeqCst);
    }
}

impl ExecGate {
    /// How many `execve`s the process has begun. Read it before a permission
    /// check against the process.
    pub fn seq(&self) -> u64 {
        self.seq.load(SeqCst)
    }

    /// Reach into the image `seen` (a [`Self::seq`] read before the
    /// permission check) names, or `None` once the process has begun
    /// replacing it. Hold what comes back for no longer than one page.
    pub fn enter(&self, seen: u64) -> Option<Inside<'_>> {
        // Dekker's order against `begin_exec`: announce, then look. Either
        // this sees the new count, or `begin_exec` sees this inside.
        self.inside.fetch_add(1, SeqCst);
        let inside = Inside(self);
        (self.seq.load(SeqCst) == seen).then_some(inside)
    }

    /// Mark the start of an `execve`'s image swap. Once it has returned
    /// nobody is inside the old image, and nobody gets in again.
    pub async fn begin_exec(&self) {
        self.seq.fetch_add(1, SeqCst);
        while self.inside.load(SeqCst) != 0 {
            kernel_hal::thread::yield_now().await;
        }
    }
}

#[cfg(test)]
mod tests;
