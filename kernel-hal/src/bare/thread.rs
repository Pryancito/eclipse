//! Thread spawning.

use alloc::sync::Arc;
use core::{any::Any, future::Future};

use super::percpu;

hal_fn_impl! {
    impl mod crate::hal_fn::thread {
        fn spawn(future: impl Future<Output = ()> + Send + 'static) {
            executor::spawn(future);
        }

        fn spawn_with_affinity(
            future: impl Future<Output = ()> + Send + 'static,
            affinity: Arc<core::sync::atomic::AtomicU64>,
        ) {
            executor::spawn_with_affinity(future, affinity);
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

        fn runnable_task_count() -> usize {
            executor::runnable_task_count()
        }
    }
}
