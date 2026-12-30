//! The kernel's taint word, as `/proc/sys/kernel/tainted` shows it.
//!
//! Linux sets a bit of it when something happened that makes the kernel
//! less trustworthy from then on (`add_taint`), and test suites read it
//! before and after a test to catch a kernel warning or a contained oops
//! the test itself could not see: LTP's `tst_taint_check`, for one, fails a
//! test whose run set `TAINT_W` or `TAINT_D`. A word that always read 0 made
//! every such check pass whatever happened, so the bits here are set where
//! the event happens: [`DIE`] by `zcore::oops` for each fault it contains,
//! [`WARN`] by whoever finds a broken invariant it can survive.
//!
//! Lock-free and allocation-free: the fault path calls [`add`].

use core::sync::atomic::{AtomicU64, Ordering};

/// `TAINT_DIE` (`D`): the kernel died in a task (an oops) and went on.
pub const DIE: u32 = 7;
/// `TAINT_WARN` (`W`): a kernel warning was hit.
pub const WARN: u32 = 9;

static TAINT: AtomicU64 = AtomicU64::new(0);

/// Set bit `flag` of the word. A bit past the word is ignored.
pub fn add(flag: u32) {
    if flag < 64 {
        TAINT.fetch_or(1 << flag, Ordering::SeqCst);
    }
}

/// The word, as `/proc/sys/kernel/tainted` prints it.
pub fn get() -> u64 {
    TAINT.load(Ordering::SeqCst)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bit_once_set_stays_and_the_others_do_not_move() {
        let before = get();
        add(WARN);
        add(WARN);
        assert_eq!(get() & (1 << WARN), 1 << WARN);
        assert_eq!(get() & !(1 << WARN), before & !(1 << WARN));
        add(64);
        assert_eq!(get() & !(1 << WARN), before & !(1 << WARN));
    }
}
