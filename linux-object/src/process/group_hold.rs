//! The process group and the session a process is in keep their numbers
//! out of the pid pool.
//!
//! Linux frees a pid (`free_pid`) only once no task is attached to it under
//! any type -- its own `PIDTYPE_PID`, but also `PIDTYPE_PGID` and
//! `PIDTYPE_SID`. The leader of a group can be reaped while its members go
//! on, and its number then stays theirs: a new process is never given the
//! number of a live group, so it never finds itself leading strangers, a
//! `kill(-pgid)` never reaches it by mistake, and its `setsid` is not
//! refused for a group it never made.
//!
//! Here a process's pid is its KoID, which goes back to the pool when the
//! process is reaped ([`zircon_object::task::Process::release_pid_once_reaped`]).
//! [`GroupHold`] is what each process holds on the numbers of its group and
//! its session, from the `fork` that put it there (or the `setpgid` or
//! `setsid` that moved it) to its own reaping.

use lock::Mutex;
use zircon_object::object::{pid_numbers, KoID};

/// The group and session numbers one process holds (`0`: none).
#[derive(Default)]
pub(crate) struct GroupHold(Mutex<[KoID; 2]>);

impl GroupHold {
    /// The process is in group `pgid` and session `sid` now (raw values:
    /// `0` is "its own pid", which its own object holds already).
    pub(crate) fn set(&self, pgid: KoID, sid: KoID) {
        let mut held = self.0.lock();
        // One hold a slot: a leader of its own session (pgid == sid) holds
        // its number twice, as Linux attaches it twice.
        let mut left = *held;
        let mut now = [0; 2];
        for (slot, n) in [pgid, sid].iter().copied().enumerate() {
            if n == 0 {
                continue;
            }
            if let Some(i) = left.iter().position(|&o| o == n) {
                left[i] = 0;
                now[slot] = n;
            } else if pid_numbers::hold_group(n) {
                // A number the pool does not hold (a fixed id like init's)
                // is not the pool's to keep.
                now[slot] = n;
            }
        }
        for n in left.iter().copied().filter(|&n| n != 0) {
            pid_numbers::unhold_group(n);
        }
        *held = now;
    }

    /// Reaped: neither number is this process's to keep any more.
    pub(crate) fn release(&self) {
        let old = core::mem::take(&mut *self.0.lock());
        for n in old.iter().filter(|&&n| n != 0) {
            pid_numbers::unhold_group(*n);
        }
    }

    #[cfg(test)]
    pub(crate) fn held(&self) -> [KoID; 2] {
        *self.0.lock()
    }
}

impl Drop for GroupHold {
    /// A process nobody reaped (it never had a Linux parent, or its `fork`
    /// failed half way) lets its holds go with its object.
    fn drop(&mut self) {
        self.release();
    }
}

#[cfg(test)]
mod tests;
