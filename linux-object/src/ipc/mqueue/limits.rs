//! The five knobs of `/proc/sys/fs/mqueue` (`ipc/mq_sysctl.c`), which root
//! may change at run time. They were constants, and the directory was not
//! there: kselftest `mqueue/mq_open_tests` stopped at "Failed to open
//! msg_max", and nothing could raise the ten-message ceiling a program
//! without `CAP_SYS_RESOURCE` is held to.

use core::sync::atomic::{AtomicUsize, Ordering};

/// `MIN_MSGMAX`: the least `msg_max` and `msg_default` take.
pub const MIN_MSGMAX: usize = 1;
/// `MIN_MSGSIZEMAX`: the least `msgsize_max` and `msgsize_default` take.
pub const MIN_MSGSIZEMAX: usize = 128;

/// One `/proc/sys/fs/mqueue` file: its value, and the range a write must
/// fall in (`proc_dointvec_minmax`; `queues_max` is a plain `proc_dointvec`,
/// any non-negative `int`).
pub struct MqLimit {
    value: AtomicUsize,
    min: usize,
    max: usize,
}

impl MqLimit {
    pub(crate) const fn new(value: usize, min: usize, max: usize) -> Self {
        MqLimit {
            value: AtomicUsize::new(value),
            min,
            max,
        }
    }

    /// The value now.
    pub fn get(&self) -> usize {
        self.value.load(Ordering::Relaxed)
    }

    /// A write of `text`: one decimal number, blanks around it allowed.
    /// `false` (`EINVAL`) for anything else or a number out of range, which
    /// leaves the value as it was.
    pub fn set(&self, text: &str) -> bool {
        match text.trim().parse::<i64>() {
            Ok(v) if v >= self.min as i64 && v <= self.max as i64 => {
                self.value.store(v as usize, Ordering::Relaxed);
                true
            }
            _ => false,
        }
    }
}

/// `msg_max`: the most `maxmsg` without `CAP_SYS_RESOURCE`.
pub static MSG_MAX: MqLimit = MqLimit::new(10, MIN_MSGMAX, super::HARD_MSGMAX);
/// `msgsize_max`: the largest `msgsize` without `CAP_SYS_RESOURCE`.
pub static MSGSIZE_MAX: MqLimit = MqLimit::new(8192, MIN_MSGSIZEMAX, super::HARD_MSGSIZEMAX);
/// `msg_default`: `maxmsg` of a queue made without attributes, no more
/// than `msg_max` at the time.
pub static MSG_DEFAULT: MqLimit = MqLimit::new(10, MIN_MSGMAX, super::HARD_MSGMAX);
/// `msgsize_default`: its `msgsize`, no more than `msgsize_max`.
pub static MSGSIZE_DEFAULT: MqLimit =
    MqLimit::new(8192, MIN_MSGSIZEMAX, super::HARD_MSGSIZEMAX);
/// `queues_max`: how many queues may exist at once without
/// `CAP_SYS_RESOURCE`.
pub static QUEUES_MAX: MqLimit = MqLimit::new(256, 0, i32::MAX as usize);

/// The shape of a queue made without attributes (`mqueue_get_inode`): the
/// defaults, each held to its ceiling as it is now.
pub fn default_shape() -> (usize, usize) {
    (
        MSG_DEFAULT.get().min(MSG_MAX.get()),
        MSGSIZE_DEFAULT.get().min(MSGSIZE_MAX.get()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_limit_takes_a_number_in_its_range_and_nothing_else() {
        let l = MqLimit::new(10, MIN_MSGMAX, 65536);
        assert!(!l.set("0"));
        assert!(!l.set("65537"));
        assert!(!l.set("-1"));
        assert!(!l.set("ten"));
        assert_eq!(l.get(), 10);
        assert!(l.set("  65536\n"));
        assert_eq!(l.get(), 65536);
        assert!(l.set("1"));
        assert_eq!(l.get(), 1);
    }
}
