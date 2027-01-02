//! Thread spawning.

use alloc::sync::Arc;
use core::{
    any::Any,
    future::Future,
    pin::Pin,
    task::{Context, Poll},
};

use super::percpu;

hal_fn_impl! {
    impl mod crate::hal_fn::thread {
        fn spawn(future: impl Future<Output = ()> + Send + 'static) {
            executor::spawn(KernelTask(future));
        }

        fn spawn_with_affinity(
            future: impl Future<Output = ()> + Send + 'static,
            affinity: Arc<core::sync::atomic::AtomicU64>,
        ) {
            executor::spawn_with_affinity(future, affinity);
        }

        fn spawn_ranked(
            future: impl Future<Output = ()> + Send + 'static,
            affinity: Arc<core::sync::atomic::AtomicU64>,
            rank: Arc<core::sync::atomic::AtomicU8>,
        ) {
            executor::spawn_ranked(future, affinity, rank);
        }

        fn set_sched_rank(cell: &core::sync::atomic::AtomicU8, rank: u8) {
            executor::set_rank(cell, rank);
        }

        fn woken_rank_above(own: u8) -> bool {
            executor::woken_rank_above(own)
        }

        fn rt_tick(now_ns: u64) -> bool {
            executor::rt_tick(now_ns)
        }

        fn affinity_changed(mask: u64) {
            executor::affinity_changed(mask);
        }

        fn set_current_thread(thread: Option<Arc<dyn Any + Send + Sync>>) {
            *percpu::current().current_thread.get_mut() = thread;
        }

        fn get_current_thread() -> Option<Arc<dyn Any + Send + Sync>> {
            percpu::current().current_thread.get().as_ref().cloned()
        }

        fn entering_user() {
            executor::note_cpu_entering_user()
        }

        fn left_user() {
            executor::note_cpu_left_user()
        }

        fn take_need_resched() -> bool {
            executor::take_need_resched()
        }

        fn need_resched_pending() -> bool {
            executor::need_resched_pending()
        }

        fn turn_owed_here() -> bool {
            executor::turn_owed_here()
        }

        fn runnable_task_count() -> usize {
            executor::runnable_task_count()
        }
    }
}

/// A kernel task (a future spawned with no thread of its own: the display
/// flush, `reclaimd`, the hotplug watchers...), whose polls are charged to
/// the system column of the CPU that ran them.
///
/// A thread's polls charge themselves (`ThreadSwitchFuture::poll`); these
/// were charged to nobody, and since the idle column of `/proc/stat` is now
/// the time nobody claimed (`kstats::cpu_times_ns`), they would have read as
/// idle. On Linux they are kworkers, and their time is system time.
struct KernelTask<F>(F);

impl<F: Future<Output = ()>> Future for KernelTask<F> {
    type Output = ();
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let start = crate::hal_fn::timer::timer_now();
        let parked_before = executor::current_poll_parked_ns();
        // SAFETY: structural pinning; the inner future is never moved out.
        let ret = unsafe { self.map_unchecked_mut(|t| &mut t.0) }.poll(cx);
        let span = crate::hal_fn::timer::timer_now()
            .checked_sub(start)
            .unwrap_or_default()
            .as_nanos() as u64;
        // A task that waits in the middle of its poll (a `SyncWait` for a
        // served disk: the EclipseFS committer's writeback) is parked for
        // the wait, and its CPU runs others or halts meanwhile and counts
        // that. Only the rest of the span is this task's.
        let parked = executor::current_poll_parked_ns().wrapping_sub(parked_before);
        crate::kstats::note_sys_time(
            crate::cpu::cpu_id() as usize,
            crate::kstats::poll_cpu_ns(span, parked),
        );
        ret
    }
}
