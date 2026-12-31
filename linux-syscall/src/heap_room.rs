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
        use linux_object::process::{heap_out_of_memory, is_oom_victim};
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
            if ask_the_caches(
                waited_for_caches,
                kernel_hal::shrinker::reclaimable_hint(),
                n,
            ) {
                waited_for_caches += 1;
                kernel_hal::shrinker::request(n.max(CACHE_ASK));
            } else {
                if the_killer_gave_up(heap_out_of_memory(attempt)) {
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
            if on_the_way_out(is_oom_victim(pid), self.killed()) {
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
            if heap_short_retry(&ret, tries, || {
                now = need();
                may_wait_for_the_killer(
                    self.heap_reserve_is_ours(),
                    self.killed(),
                    linux_object::kmem::heap_has_room(now),
                )
            }) {
                tries += 1;
                self.wait_for_heap_room(now).await;
                continue;
            }
            // The heap had room, but RAM may not have: a user frame refused
            // to keep the reserve (`frame_alloc_user`) is an `ENOMEM` too. A
            // page fault that meets it waits for the OOM killer; a `fork`
            // that met it failed at once, so while one program ate the RAM
            // every other one's `fork` failed and the shells running them
            // exited, and the program that ate it lived on.
            //
            // Init and the -1000 servers wait here too: the reserve that is
            // theirs is the HEAP's, and `frame_alloc_user` keeps the RAM
            // reserve from them as from everyone. LTP's oom01 runs its own
            // process at -1000, and its `fork` after each kill failed.
            if heap_short_retry(&ret, tries, || {
                may_wait_for_the_killer(false, self.killed(), !ram_short_now())
            }) {
                tries += 1;
                if !self.wait_for_ram().await {
                    return ret;
                }
                continue;
            }
            return ret;
        }
    }

    /// Wait while free RAM is down to the reserve user pages may not take
    /// and the OOM killer frees some, as a page fault does
    /// (`pagefault_out_of_memory`), up to about four seconds. False when the
    /// killer has nothing left to kill or this thread is on its way out:
    /// the call's answer then stands.
    async fn wait_for_ram(&self) -> bool {
        use linux_object::process::{is_oom_victim, pagefault_out_of_memory};
        let pid = self.zircon_process().id();
        let mut attempt = 0;
        while ram_short_now() {
            if the_killer_gave_up(pagefault_out_of_memory(attempt)) {
                return false;
            }
            attempt += 1;
            kernel_hal::thread::sleep_until(
                kernel_hal::timer::timer_now() + core::time::Duration::from_millis(20),
            )
            .await;
            if on_the_way_out(is_oom_victim(pid), self.killed()) {
                return false;
            }
        }
        true
    }
}

/// [`ram_short`] for this machine, now.
fn ram_short_now() -> bool {
    let (used, total) = kernel_hal::mem::memory_usage();
    ram_short(used, total, kernel_hal::mem::memory_reserve())
}

/// Whether `used` of `total` bytes of RAM leaves free no more than twice the
/// `reserve` user pages may not take: the level at which `frame_alloc_user`
/// starts weighing every frame and refuses once it is down to the reserve.
/// An allocator that has not said how big it is (`total` 0) is never short.
fn ram_short(used: usize, total: usize, reserve: usize) -> bool {
    total != 0 && total.saturating_sub(used) <= reserve.saturating_mul(2)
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

/// Whether a call short of `n` bytes asks the caches for them rather than
/// the OOM killer: while it has waits of its own left **and** the published
/// figure promises more than it needs. Killing a process for memory the
/// caches were holding is the thing this avoids, and asking for ever is the
/// thing [`CACHE_WAITS`] avoids --- a hint that never comes true (a figure
/// published by a shrinker that then frees nothing) must not keep a `fork`
/// waiting, so the two are `&&` and not `||`.
///
/// `>` and not `>=`: a hint of exactly `n` is the room this call needs and
/// nothing over, so a pass that gives all of it back leaves the heap with
/// no more than it had promised, and a second caller waiting on the same
/// figure gets nothing. Linux's own `shrink_node` asks while there is
/// `more` than the watermark, not as much as it.
fn ask_the_caches(waited_for_caches: u32, reclaimable: usize, n: usize) -> bool {
    waited_for_caches < CACHE_WAITS && reclaimable > n
}

/// Whether the wait ends because the killer has nothing left to free.
/// [`FaultOom::Retry`] is the other answer and means the opposite: a victim
/// is on its way out, so there is room coming.
fn the_killer_gave_up(fault: linux_object::process::FaultOom) -> bool {
    fault == linux_object::process::FaultOom::GiveUp
}

/// Whether the thread waiting for room is itself on its way out: it was the
/// one the killer chose, **or** it holds a fatal signal for any other reason
/// (the group killed with a victim, an `exit_group` of its own). Either one
/// alone ends the wait --- a victim that has not been signalled yet is still
/// a victim, and a thread killed by something else has no reason to wait for
/// a kill.
fn on_the_way_out(is_victim: bool, killed: bool) -> bool {
    is_victim || killed
}

/// Whether an `ENOMEM` the heap was short of may wait for the killer and be
/// made again: not for init and the -1000 servers, whose failure is not for
/// want of the reserve they are allowed; not for a thread on its way out,
/// which must not be held in the kernel; and not when the heap has the room,
/// because then the `ENOMEM` is a quota's and stands.
///
/// All three are reasons to answer at once, so this is `&&` of their
/// negations: any one of them on its own stops the retry.
fn may_wait_for_the_killer(reserve_is_ours: bool, killed: bool, has_room: bool) -> bool {
    !reserve_is_ours && !killed && !has_room
}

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

    /// The caches are asked while there are waits left and the figure
    /// promises MORE than the call needs. Both halves measured on their own:
    /// the last wait is still a wait, the one after it is not, and a hint of
    /// exactly `n` is not more than `n`.
    #[test]
    fn the_caches_are_asked_while_the_waits_last_and_the_hint_is_bigger() {
        let n = 4096;
        assert!(ask_the_caches(0, n + 1, n));
        assert!(
            ask_the_caches(CACHE_WAITS - 1, n + 1, n),
            "the last wait is a wait"
        );
        assert!(
            !ask_the_caches(CACHE_WAITS, n + 1, n),
            "and the one after it is not"
        );
        assert!(!ask_the_caches(0, n, n), "as much as it needs is not more");
        assert!(!ask_the_caches(0, n - 1, n));
        // Neither half carries the other: with no waits left a huge hint
        // does not ask, and with every wait left a useless hint does not
        // either. An `||` here would ask on each of these.
        assert!(!ask_the_caches(CACHE_WAITS, usize::MAX, n));
        assert!(!ask_the_caches(0, 0, n));
    }

    /// RAM is short from twice the reserve down, the level at which
    /// `frame_alloc_user` starts refusing, and never on an allocator that has
    /// not said how big it is.
    #[test]
    fn ram_is_short_from_twice_the_reserve_down() {
        const MIB: usize = 1 << 20;
        let (total, reserve) = (1536 * MIB, 24 * MIB);
        assert!(
            !ram_short(total - 49 * MIB, total, reserve),
            "49 MiB free of a 24 MiB reserve"
        );
        assert!(
            ram_short(total - 48 * MIB, total, reserve),
            "twice the reserve is short"
        );
        assert!(ram_short(total - 10 * MIB, total, reserve));
        assert!(ram_short(total, total, reserve), "nothing free");
        assert!(
            ram_short(total + MIB, total, reserve),
            "used past total does not wrap"
        );
        assert!(!ram_short(0, 0, reserve), "no size given: never short");
        assert!(
            !ram_short(total - MIB, total, 0),
            "no reserve: short only with nothing free"
        );
    }

    /// The wait ends on `GiveUp` and goes on on `Retry`.
    #[test]
    fn only_a_killer_with_nothing_left_ends_the_wait() {
        use linux_object::process::FaultOom;
        assert!(the_killer_gave_up(FaultOom::GiveUp));
        assert!(!the_killer_gave_up(FaultOom::Retry));
    }

    /// Being the victim and holding a fatal signal each end the wait alone.
    #[test]
    fn either_reason_takes_the_waiting_thread_out() {
        assert!(on_the_way_out(true, false), "the chosen one");
        assert!(on_the_way_out(false, true), "killed with the group");
        assert!(on_the_way_out(true, true));
        assert!(!on_the_way_out(false, false), "and otherwise it waits");
    }

    /// Any one of the three reasons stops the retry on its own, which is
    /// what tells an `&&` of the negations from an `||` of them.
    #[test]
    fn each_reason_on_its_own_stops_the_retry() {
        assert!(
            may_wait_for_the_killer(false, false, false),
            "a short heap, an ordinary process, a live thread"
        );
        assert!(
            !may_wait_for_the_killer(true, false, false),
            "the reserve is theirs"
        );
        assert!(
            !may_wait_for_the_killer(false, true, false),
            "on its way out"
        );
        assert!(
            !may_wait_for_the_killer(false, false, true),
            "room, so the ENOMEM is a quota's"
        );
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
