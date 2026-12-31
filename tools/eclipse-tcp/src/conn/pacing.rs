//! Pacing (`tcp_pacing_check`, `tcp_update_skb_after_send`): when the
//! device paces, as `fq` does, segments leave no faster than the pacing
//! rate. Waiting for the pace is not being held back by the window.

use super::*;

impl Conn {
    /// Whether the device paces what is sent: `fq` (`SK_PACING_FQ`).
    pub fn set_pacing(&mut self, pacing: bool) {
        self.pacing = pacing;
        if !pacing {
            self.pace_at = None;
        }
    }

    /// `tcp_pacing_check`: the next segment waits for its time.
    pub(super) fn pacing_check(&mut self, now: Instant) -> bool {
        if !self.pacing || self.run_open || self.wstamp <= now {
            return false;
        }
        if self.pace_at.is_none() {
            self.pace_at = Some(self.wstamp);
        }
        true
    }

    /// `tcp_update_skb_after_send`: a segment of `len` bytes went, the
    /// `segs`th of data: the next waits as long as the rate takes to
    /// send it. The first ten are not paced, as `fq` did not.
    pub(super) fn paced_send(&mut self, len: u64, segs: u32, now: Instant) {
        if !self.pacing {
            return;
        }
        let prior = self.wstamp;
        if self.wstamp < now {
            self.wstamp = now;
        }
        let rate = self.pacing_rate();
        if rate == 0 || segs < 10 {
            return;
        }
        let mut len_us = len * 1_000_000 / rate;
        let credit = (self.wstamp - prior).micros();
        len_us -= (len_us / 2).min(credit);
        self.wstamp = self.wstamp + Duration::from_micros(len_us);
    }
}
