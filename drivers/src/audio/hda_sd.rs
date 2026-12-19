//! The SRST and RUN handshakes of an HDA stream descriptor (HDA 1.0a
//! §3.3.35), each one confirmed by the controller or reported as a fault
//! (DEV-AUD-02): a wait that ran out is never taken as a reset done, a
//! stream stopped or a stream started.

use super::{mmio_r32, mmio_w32, timer_now_as_micros, HdaInner, SD_CTL};
use crate::{DeviceError, DeviceResult};

pub(super) const SD_CTL_SRST: u32 = 1 << 0;
pub(super) const SD_CTL_RUN: u32 = 1 << 1;
/// How long a stream descriptor gets to show each half of the SRST
/// handshake (entering and leaving reset).
pub(super) const SD_RESET_TIMEOUT_US: u64 = 100_000;
/// How long it gets to show a cleared RUN bit before the driver forces a
/// stream reset (HDMI controllers fetch on for a few frames).
pub(super) const SD_STOP_TIMEOUT_US: u64 = 10_000;
/// How long the emergency SRST of a stuck engine gets, each half.
pub(super) const SD_FORCE_RESET_TIMEOUT_US: u64 = 1_000;
/// How long a freshly written RUN bit gets to read back set.
pub(super) const SD_RUN_TIMEOUT_US: u64 = 1_000;
/// Least time between two attempts to recover a stream descriptor that did
/// not confirm a reset or a stop. Each attempt can spin for the timeouts
/// above under the device lock (IRQs off), so a wedged controller is not
/// retried on every write.
pub(super) const SD_RECOVER_BACKOFF_US: u64 = 1_000_000;

/// A stream-descriptor handshake the controller did not confirm in time
/// (DEV-AUD-02). None of these is a stopped or started stream: the driver
/// keeps the fault until a full reset handshake succeeds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SdFault {
    /// SRST written as 1 never read back 1: the descriptor may not be in
    /// reset, and its DMA may still be running.
    ResetNotEntered,
    /// SRST written back to 0 kept reading 1: the descriptor is held in
    /// reset (its DMA halted) and cannot be programmed.
    ResetNotLeft,
    /// RUN written as 1 never read back 1.
    RunNotSet,
}

/// Wait up to `timeout_us` for `SD_CTL & mask` of the descriptor at `sd` to
/// read `want`: whether it did. Nothing else decides a handshake.
pub(super) fn sd_wait(bar: usize, sd: usize, mask: u32, want: u32, timeout_us: u64) -> bool {
    let t = timer_now_as_micros();
    loop {
        if mmio_r32(bar, sd + SD_CTL) & mask == want {
            return true;
        }
        if timer_now_as_micros().wrapping_sub(t) > timeout_us {
            // One last look: the deadline may have passed while the read
            // that would have seen it was in flight.
            return mmio_r32(bar, sd + SD_CTL) & mask == want;
        }
        core::hint::spin_loop();
    }
}

/// The SRST handshake of HDA 1.0a §3.3.35 on the descriptor at `sd`, RUN
/// already clear: SRST to 1 and seen 1, then to 0 and seen 0. Each half is
/// checked; a timeout is an error, never a reset taken as done.
pub(super) fn sd_reset(bar: usize, sd: usize, timeout_us: u64) -> Result<(), SdFault> {
    let ctl = mmio_r32(bar, sd + SD_CTL);
    mmio_w32(bar, sd + SD_CTL, (ctl & !SD_CTL_RUN) | SD_CTL_SRST);
    if !sd_wait(bar, sd, SD_CTL_SRST, SD_CTL_SRST, timeout_us) {
        return Err(SdFault::ResetNotEntered);
    }
    // In reset the engine is halted: leaving it is the second half.
    mmio_w32(bar, sd + SD_CTL, 0);
    if !sd_wait(bar, sd, SD_CTL_SRST, 0, timeout_us) {
        return Err(SdFault::ResetNotLeft);
    }
    Ok(())
}

/// How a stop of the descriptor's DMA ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SdStop {
    /// RUN read back clear in time.
    Stopped,
    /// RUN stayed set; a forced stream reset was confirmed in both halves,
    /// so the engine is halted and the descriptor is clean.
    Reset,
    /// RUN stayed set and the forced reset was not confirmed: the engine
    /// may still be fetching from the ring ([`SdFault::ResetNotEntered`])
    /// or is held in reset ([`SdFault::ResetNotLeft`]).
    Wedged(SdFault),
}

/// Clear RUN on the descriptor at `sd` and make sure its DMA stopped: wait
/// for RUN to read clear, and if it does not, force a stream reset and check
/// both halves of it.
pub(super) fn sd_stop(bar: usize, sd: usize) -> SdStop {
    let ctl = mmio_r32(bar, sd + SD_CTL);
    mmio_w32(bar, sd + SD_CTL, ctl & !SD_CTL_RUN);
    // HDMI controllers keep fetching for a few frames after the bit clears.
    if sd_wait(bar, sd, SD_CTL_RUN, 0, SD_STOP_TIMEOUT_US) {
        return SdStop::Stopped;
    }
    // Force a stream reset (SRST) to halt the DMA bus-mastering engine.
    match sd_reset(bar, sd, SD_FORCE_RESET_TIMEOUT_US) {
        Ok(()) => SdStop::Reset,
        Err(f) => SdStop::Wedged(f),
    }
}

impl HdaInner {
    /// Book a handshake the controller did not confirm.
    pub(super) fn note_sd_fault(&mut self, fault: SdFault, during: &str) {
        self.stat_sd_faults += 1;
        self.sd_fault = Some(fault);
        self.sd_fault_retry_us = timer_now_as_micros();
        crate::klog_warn!(
            "[hda] stream {}: controller did not confirm {:?}, CTL {:#x}; stream held until a reset is confirmed",
            during,
            fault,
            mmio_r32(self.bar, self.sd_base + SD_CTL)
        );
    }

    /// Bring a faulted descriptor back: stop it ([`sd_stop`], which forces a
    /// reset if RUN will not drop) and, unless that already did, run the
    /// full SRST handshake. Only a confirmed handshake clears the fault. At
    /// most once per [`SD_RECOVER_BACKOFF_US`]; in between, and on failure,
    /// the answer is an error and nothing is touched.
    pub(super) fn recover_stream(&mut self) -> DeviceResult {
        let now = timer_now_as_micros();
        if now.wrapping_sub(self.sd_fault_retry_us) < SD_RECOVER_BACKOFF_US {
            return Err(DeviceError::NotReady);
        }
        self.sd_fault_retry_us = now;
        let done = match sd_stop(self.bar, self.sd_base) {
            SdStop::Reset => Ok(()),
            SdStop::Stopped => sd_reset(self.bar, self.sd_base, SD_RESET_TIMEOUT_US),
            SdStop::Wedged(f) => Err(f),
        };
        match done {
            Ok(()) => {
                crate::klog_warn!("[hda] stream recovered: reset confirmed");
                self.sd_fault = None;
                Ok(())
            }
            Err(f) => {
                self.stat_sd_faults += 1;
                self.sd_fault = Some(f);
                Err(DeviceError::IoError)
            }
        }
    }
}
