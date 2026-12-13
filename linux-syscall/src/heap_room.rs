//! Waiting for the OOM killer to make room in the kernel heap, as Linux's
//! allocator does, instead of failing the system call with `ENOMEM`.
//!
//! A shell script that is a service (`hunterd`, init's respawns) exits when
//! its `fork` fails, and a `write` to a pipe that fails takes the script's
//! output with it. Under a heap filler in QEMU both still happened after
//! `fork` waited for the 16 KiB of its thread: the copy of the address space
//! costs a kilobyte of heap per mapping, and the charge of the thread came
//! after it, into the reserve. Linux does not fail either there: the
//! allocation waits for the killer. A per-process quota (`crate::kmem`)
//! still fails at once, as a memcg limit does.

use super::*;
use core::future::Future;
use linux_object::error::LxError;

impl Syscall<'_> {
    /// Whether this process may map into the kernel heap's reserve: init
    /// and the servers at `oom_score_adj` -1000, whom the killer never
    /// picks. Under a heap filler in QEMU init's `mmap` was refused, its
    /// `malloc` answered NULL, and init died of it.
    pub(crate) fn heap_reserve_is_ours(&self) -> bool {
        linux_object::process::oom_unkillable(
            self.zircon_process().id(),
            self.linux_process().oom_adj().adj,
        )
    }

    /// Wait while `n` more bytes would take the kernel heap into its
    /// reserve and the OOM killer frees it (`heap_out_of_memory`), up to
    /// about four seconds. Answers at once when there is room, which is every
    /// time but under pressure.
    ///
    /// `mmap` asks for its mapping, and a `fork` or `clone` for the thread
    /// it charges (`THREAD_KMEM_COST`): that charge reached the reserve
    /// before any `mmap` did, and under a heap filler in QEMU every fork
    /// failed with `ENOMEM` for the half second before the first kill --
    /// init's respawns, and the shell scripts init runs as services, which
    /// exit when their `fork` fails. Init and the -1000 servers do not
    /// wait: their mappings and threads may go into the reserve.
    pub(crate) async fn wait_for_heap_room(&self, n: usize) {
        use linux_object::process::{heap_out_of_memory, is_oom_victim, FaultOom};
        let pid = self.zircon_process().id();
        // Theirs is the reserve, and nobody is killed to make room for them.
        if self.heap_reserve_is_ours() {
            return;
        }
        let mut attempt = 0;
        let mut waited_for_caches = 0;
        while !linux_object::kmem::heap_has_room(n) {
            // The caches first, as Linux's allocator reclaims before it
            // kills: while they hold the room, ask the reclaim worker for it
            // and wait for its passes instead of killing a process for
            // memory nobody needed to lose.
            if waited_for_caches < CACHE_WAITS && kernel_hal::shrinker::reclaimable_hint() > n {
                waited_for_caches += 1;
                kernel_hal::shrinker::request(n.max(CACHE_ASK));
            } else {
                if heap_out_of_memory(attempt) == FaultOom::GiveUp {
                    return;
                }
                attempt += 1;
            }
            kernel_hal::thread::sleep_until(
                kernel_hal::timer::timer_now() + core::time::Duration::from_millis(20),
            )
            .await;
            // This process was the one chosen, or is in the group killed
            // with it: its SIGKILL ends it on the way out of the call.
            if is_oom_victim(pid) || self.killed() {
                return;
            }
        }
    }

    /// Whether this thread is on its way out: a SIGKILL from the killer (the
    /// victim's group gets one too) or an exit of the process.
    fn killed(&self) -> bool {
        linux_object::process::fatal_signal_pending(&self.thread.inner())
    }

    /// What a `fork` of this process takes from the kernel heap: its thread,
    /// about [`MAPPING_HEAP_BYTES`] for each mapping it copies, and page
    /// tables the size of the parent's.
    ///
    /// [`MAPPING_HEAP_BYTES`]: linux_object::process::MAPPING_HEAP_BYTES
    pub(crate) fn fork_heap_cost(&self) -> usize {
        let vmar = self.zircon_process().vmar();
        let per_mapping = linux_object::process::MAPPING_HEAP_BYTES as usize;
        linux_object::thread::THREAD_KMEM_COST
            .saturating_add(vmar.map_count().saturating_mul(per_mapping))
            .saturating_add(vmar.page_table_bytes())
    }

    /// Run `call` and, while it fails with `ENOMEM` because the kernel heap
    /// is short of `need()` bytes, wait for the killer and run it again.
    ///
    /// Only for calls that do nothing when they fail with `ENOMEM` (a `fork`,
    /// a `write` that wrote nothing), so running one again is not doing it
    /// twice. An `ENOMEM` with the heap not short is a quota's, and stands;
    /// so does one for init and the -1000 servers, who may use the reserve
    /// and whose failure is not for want of it, and one for a thread on its
    /// way out.
    pub(crate) async fn after_heap_oom<N, F, Fut>(&self, need: N, mut call: F) -> SysResult
    where
        N: Fn() -> usize,
        F: FnMut() -> Fut,
        Fut: Future<Output = SysResult>,
    {
        let mut tries = 0;
        loop {
            let ret = call().await;
            // Asked again each time: a fork's cost moves with what its
            // other threads map meanwhile.
            let mut now = 0;
            if !heap_short_retry(&ret, tries, || {
                now = need();
                !self.heap_reserve_is_ours()
                    && !self.killed()
                    && !linux_object::kmem::heap_has_room(now)
            }) {
                return ret;
            }
            tries += 1;
            self.wait_for_heap_room(now).await;
        }
    }
}

/// How many 20 ms waits a call gives the reclaim worker (one pass every
/// 200 ms, 20 ms while the heap is short) to take the room back from the
/// caches before the OOM killer is asked: two passes.
const CACHE_WAITS: u32 = 20;

/// The least asked of the caches for one wait: a growth of the heap.
const CACHE_ASK: usize = 32 << 20;

/// How many times [`Syscall::after_heap_oom`] runs a call again. Each wait
/// is up to four seconds and ends with a kill; three kills that did not make
/// room are an answer.
const HEAP_OOM_CALL_RETRIES: u32 = 3;

/// Whether a call that answered `ret` on try `tries` goes again: an `ENOMEM`,
/// tries left, and `short` (the heap is short and the caller may wait).
fn heap_short_retry(ret: &SysResult, tries: u32, short: impl FnOnce() -> bool) -> bool {
    matches!(ret, Err(LxError::ENOMEM)) && tries < HEAP_OOM_CALL_RETRIES && short()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_enomem_with_the_heap_short_goes_again() {
        let short = || true;
        assert!(heap_short_retry(&Err(LxError::ENOMEM), 0, short));
        assert!(
            !heap_short_retry(&Err(LxError::ENOMEM), 0, || false),
            "a quota's ENOMEM stands"
        );
        assert!(!heap_short_retry(&Err(LxError::EAGAIN), 0, short));
        assert!(!heap_short_retry(&Ok(3), 0, short));
    }

    #[test]
    fn the_retries_end() {
        assert!(heap_short_retry(
            &Err(LxError::ENOMEM),
            HEAP_OOM_CALL_RETRIES - 1,
            || true
        ));
        assert!(!heap_short_retry(
            &Err(LxError::ENOMEM),
            HEAP_OOM_CALL_RETRIES,
            || true
        ));
    }

    #[test]
    fn the_heap_is_not_asked_for_what_is_not_an_enomem() {
        let asked = core::cell::Cell::new(false);
        heap_short_retry(&Ok(0), 0, || {
            asked.set(true);
            true
        });
        assert!(!asked.get());
    }
}
