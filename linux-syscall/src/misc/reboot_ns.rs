//! `reboot(2)` from inside a child PID namespace (`reboot_pid_ns`): it is
//! the namespace that "reboots", not the machine. Its init dies as though
//! of `SIGHUP` (a restart) or `SIGINT` (a power-off or halt), which is what
//! its parent's `wait` reports, every other command is `EINVAL`, and the
//! caller does not come back. It powered the whole machine off instead:
//! stress-ng `reboot` clones a child with `CLONE_NEWPID` that asks for a
//! power-off, and the run ended there.

use super::*;
use linux_object::process::exit_code_killed_by;
use linux_object::signal::Signal;
use linux_object::thread::CurrentThreadExt;

/// The signal `reboot_pid_ns` makes the namespace's init die of for `cmd`;
/// `None` for a command a namespace cannot carry out.
pub(super) fn reboot_signal(cmd: u32) -> Option<Signal> {
    match cmd {
        // LINUX_REBOOT_CMD_RESTART, RESTART2
        0x0123_4567 | 0xa1b2_c3d4 => Some(Signal::SIGHUP),
        // LINUX_REBOOT_CMD_POWER_OFF, HALT
        0x4321_fedc | 0xcdef_0123 => Some(Signal::SIGINT),
        _ => None,
    }
}

impl Syscall<'_> {
    /// `None` in the machine's own namespace, which `reboot` goes on to
    /// serve; the answer otherwise.
    pub(super) fn reboot_pid_ns(&self, cmd: u32) -> Option<SysResult> {
        let ns = self.linux_process().pid_ns().clone();
        if ns.is_initial() {
            return None;
        }
        let Some(sig) = reboot_signal(cmd) else {
            return Some(Err(LxError::EINVAL));
        };
        warn!("reboot: PID namespace {:?} goes down ({:?})", ns, sig);
        if let Some(init) = ns.init().and_then(linux_object::process::find_task) {
            // The rest of the namespace dies with its init.
            init.exit(exit_code_killed_by(sig as u8));
        }
        // `do_exit(0)`.
        self.thread.exit_linux(0);
        Some(Ok(0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_namespace_restarts_on_sighup_and_powers_off_on_sigint() {
        assert_eq!(reboot_signal(0x0123_4567), Some(Signal::SIGHUP));
        assert_eq!(reboot_signal(0xa1b2_c3d4), Some(Signal::SIGHUP));
        assert_eq!(reboot_signal(0x4321_fedc), Some(Signal::SIGINT));
        assert_eq!(reboot_signal(0xcdef_0123), Some(Signal::SIGINT));
        // CAD on/off, suspend, kexec: nothing a namespace can do.
        for cmd in [0x89ab_cdef, 0, 0xd000_fce2, 0x4558_4543] {
            assert_eq!(reboot_signal(cmd), None);
        }
    }
}
