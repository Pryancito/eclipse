//! The scheduler's per-program profile slot of a process (card 4 of
//! `SCHED=eclipse`, measurement only). `Process::prog_slot` holds the slot in
//! its low byte and how many polls ago it was looked up in the rest.

use core::sync::atomic::Ordering;

use super::Process;

impl Process {
    /// The scheduler's per-program profile slot of this process (card 4 of
    /// `SCHED=eclipse`, measurement only). Looked up by name on the first
    /// poll and again every 64 polls, so a process that `execve`s is counted
    /// under its new name within 64 polls. `None` while the name cannot be
    /// read without waiting for its lock.
    pub fn prog_slot(&self) -> Option<u8> {
        let v = self.prog_slot.load(Ordering::Relaxed);
        if v & !0xff != 0 && !(v >> 8).is_multiple_of(64) {
            self.prog_slot
                .store(v.wrapping_add(0x100), Ordering::Relaxed);
            return Some(v as u8);
        }
        let name = self.base.try_name()?;
        let slot = kernel_hal::kstats::prog_slot(&name);
        self.prog_slot.store(0x100 | slot as u32, Ordering::Relaxed);
        Some(slot)
    }
}
