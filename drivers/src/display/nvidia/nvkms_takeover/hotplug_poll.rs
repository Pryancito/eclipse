//! When the output poll probes an nvkms card again, and when a hotplug counts
//! as handled. Out of `nvkms_takeover.rs` so it can be tested without a card.
//!
//! The defect it answers: the poll used to take the new hotplug count and the
//! RM's connected mask as seen BEFORE probing, so a probe that failed (the
//! card kept its old `info`) had already consumed the event. The next pass saw
//! nothing new and the connectors kept the old state until another monitor
//! came or went. Here an event is acknowledged only by a probe that answered;
//! a failed one leaves it pending, retried on the next RM detection pass (or
//! at once on a new nvkms event), and never notified until a probe succeeds.

/// The RM detection pass runs every this many output-poll passes: 10 s at
/// the DRM layer's 2 s, Linux's `DRM_OUTPUT_POLL_PERIOD`. nvkms's own
/// hotplug events are looked at on every pass.
pub(super) const RM_DETECT_EVERY: u32 = 5;

/// What the output poll remembers about one card between passes.
#[derive(Debug, Default)]
pub(super) struct HotplugPoll {
    /// Passes so far.
    passes: u32,
    /// The nvkms hotplug count the last probe was asked for.
    hotplugs: u32,
    /// The RM's connected mask the last good probe saw (or the first one the
    /// RM gave, as the baseline).
    rm_connected: Option<u32>,
    /// A probe was asked for and did not answer: the card's `info` is older
    /// than the hardware.
    pending: bool,
}

/// One probe the poll asked for, handed back to [`HotplugPoll::finish`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Probe {
    rm_mask: Option<u32>,
}

impl HotplugPoll {
    /// The state right after nvkms took the card: `hotplugs` is the count the
    /// load probe was taken at, `probed` whether that probe answered.
    pub(super) fn new(hotplugs: u32, probed: bool) -> Self {
        Self {
            hotplugs,
            pending: !probed,
            ..Self::default()
        }
    }

    /// Whether a probe is still owed to the card.
    pub(super) fn pending(&self) -> bool {
        self.pending
    }

    /// One pass: `hotplugs` is nvkms's count now; `rm_mask` reads the RM's
    /// connected mask, and is called only on a detection pass. `Some` when the
    /// card has to be probed; hand it to [`Self::finish`] with the result.
    pub(super) fn begin(
        &mut self,
        hotplugs: u32,
        rm_mask: impl FnOnce() -> Option<u32>,
    ) -> Option<Probe> {
        self.passes = self.passes.wrapping_add(1);
        let detect = self.passes.is_multiple_of(RM_DETECT_EVERY);
        let mask = if detect { rm_mask() } else { None };
        let event = hotplugs != self.hotplugs;
        // Each nvkms event is asked about once; if the probe fails, `pending`
        // carries it instead of a count that differs on every pass (which
        // would re-probe every 2 s while the card does not answer).
        self.hotplugs = hotplugs;
        let mut rm_changed = false;
        if let Some(m) = mask {
            match self.rm_connected {
                None => self.rm_connected = Some(m),
                Some(was) => rm_changed = was != m,
            }
        }
        let retry = self.pending && detect;
        if event || rm_changed || retry {
            Some(Probe { rm_mask: mask })
        } else {
            None
        }
    }

    /// The probe [`Self::begin`] asked for answered (`ok`) or not. Only an
    /// answer moves the RM mask on; a failure leaves the change pending.
    pub(super) fn finish(&mut self, probe: Probe, ok: bool) {
        if !ok {
            self.pending = true;
            return;
        }
        self.pending = false;
        if let Some(m) = probe.rm_mask {
            self.rm_connected = Some(m);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Run passes until the next RM detection pass, with no nvkms event and
    /// no change of mask, and say whether any pass asked for a probe.
    fn quiet_until_detect(p: &mut HotplugPoll, count: u32, mask: u32) -> Option<Probe> {
        for _ in 0..RM_DETECT_EVERY {
            if let Some(pr) = p.begin(count, || Some(mask)) {
                return Some(pr);
            }
        }
        None
    }

    #[test]
    fn nothing_new_asks_for_no_probe() {
        let mut p = HotplugPoll::new(3, true);
        for _ in 0..(RM_DETECT_EVERY * 4) {
            assert_eq!(p.begin(3, || Some(0b1)), None);
        }
    }

    #[test]
    fn an_nvkms_event_asks_for_one_probe() {
        let mut p = HotplugPoll::new(3, true);
        let pr = p.begin(4, || None).expect("event probes");
        p.finish(pr, true);
        assert!(!p.pending());
        assert_eq!(p.begin(4, || None), None, "handled once");
    }

    /// The bug: a failed probe used to consume the event for good.
    #[test]
    fn a_failed_probe_keeps_the_event_pending_until_a_probe_answers() {
        let mut p = HotplugPoll::new(3, true);
        let pr = p.begin(4, || None).expect("event probes");
        p.finish(pr, false);
        assert!(p.pending());
        // Retried on the next detection pass (pass 5), not on every pass.
        for pass in 2..RM_DETECT_EVERY {
            assert_eq!(p.begin(4, || Some(0b1)), None, "pass {}", pass);
        }
        let pr = p
            .begin(4, || Some(0b1))
            .expect("retried on the detection pass");
        p.finish(pr, false);
        assert!(p.pending(), "still owed while probes fail");
        let pr = quiet_until_detect(&mut p, 4, 0b1).expect("retried again");
        p.finish(pr, true);
        assert!(!p.pending());
        assert_eq!(quiet_until_detect(&mut p, 4, 0b1), None, "and then quiet");
    }

    #[test]
    fn a_new_event_while_pending_probes_at_once() {
        let mut p = HotplugPoll::new(0, true);
        let pr = p.begin(1, || None).unwrap();
        p.finish(pr, false);
        // Not a detection pass (pass 2), but a fresh event.
        assert!(p.begin(2, || None).is_some());
    }

    #[test]
    fn a_change_of_rm_mask_is_kept_until_a_probe_answers() {
        let mut p = HotplugPoll::new(0, true);
        assert_eq!(
            quiet_until_detect(&mut p, 0, 0b01),
            None,
            "first mask is the baseline"
        );
        let pr = quiet_until_detect(&mut p, 0, 0b11).expect("mask change probes");
        p.finish(pr, false);
        // The acked mask is still the old one: the change is asked about again.
        let pr = quiet_until_detect(&mut p, 0, 0b11).expect("asked again");
        p.finish(pr, true);
        assert_eq!(quiet_until_detect(&mut p, 0, 0b11), None);
        // And back.
        let pr = quiet_until_detect(&mut p, 0, 0b01).expect("unplug probes");
        p.finish(pr, true);
        assert_eq!(quiet_until_detect(&mut p, 0, 0b01), None);
    }

    #[test]
    fn a_load_probe_that_failed_is_retried() {
        let mut p = HotplugPoll::new(5, false);
        assert!(p.pending());
        let pr = quiet_until_detect(&mut p, 5, 0).expect("load probe retried");
        p.finish(pr, true);
        assert_eq!(quiet_until_detect(&mut p, 5, 0), None);
    }

    /// The RM mask is read only on a detection pass.
    #[test]
    fn the_rm_is_asked_only_every_detection_pass() {
        let mut p = HotplugPoll::new(0, true);
        let mut reads = 0;
        for _ in 0..(RM_DETECT_EVERY * 3) {
            let _ = p.begin(0, || {
                reads += 1;
                Some(0)
            });
        }
        assert_eq!(reads, 3);
    }

    /// Cards poll on their own state: one failing does not hold the other.
    #[test]
    fn two_cards_keep_their_own_pending_state() {
        let mut a = HotplugPoll::new(0, true);
        let mut b = HotplugPoll::new(0, true);
        // The nvkms count is global: both see the event.
        let pa = a.begin(1, || None).unwrap();
        let pb = b.begin(1, || None).unwrap();
        a.finish(pa, false);
        b.finish(pb, true);
        assert!(a.pending());
        assert!(!b.pending());
        assert_eq!(quiet_until_detect(&mut b, 1, 0), None);
        assert!(quiet_until_detect(&mut a, 1, 0).is_some());
    }
}
