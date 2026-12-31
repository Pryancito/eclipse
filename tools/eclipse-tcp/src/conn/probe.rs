//! When nothing can go out: the probe timer (`tcp_probe_timer`,
//! `tcp_send_probe0`), a device that drops what it is given (a full queue,
//! `pfifo limit 0`: `NET_XMIT_DROP`), and `TCP_USER_TIMEOUT`, which ends
//! the connection that went unanswered that long.

use super::*;

/// `TCP_RESOURCE_PROBE_INTERVAL`: how soon a probe that the machine
/// could not send is tried again.
pub(super) const RESOURCE_PROBE_INTERVAL: Duration = Duration::from_millis(500);

impl Conn {
    /// `TCP_USER_TIMEOUT`: how long what was sent may go unanswered
    /// (`None`: the retries decide).
    pub fn set_user_timeout(&mut self, timeout: Option<Duration>) {
        self.user_timeout = timeout;
    }

    /// Whether the device drops every segment it is given now (its queue
    /// holds none): what is sent fails, as `tcp_transmit_skb` does when
    /// the queueing discipline says `NET_XMIT_DROP`.
    pub fn set_device_drops(&mut self, drops: bool) {
        self.dev_drops = drops;
    }

    /// `tcpi_probes`.
    pub(super) fn probes(&self) -> u32 {
        self.probes_out
    }

    /// Something waits to go and nothing is in flight, the device having
    /// taken none of it: the probe timer is armed if no timer is
    /// (`tcp_check_probe_timer`, at `tcp_probe0_base`).
    pub(super) fn check_probe_timer(&mut self, now: Instant) {
        let waiting =
            self.unsent_bytes() > 0 || (self.fin_queued && self.snd_nxt == self.fin_seq());
        if self.book.skbs.is_empty() && waiting && self.rto_at.is_none() {
            self.book.timer = Timer::Rto;
            self.rto_at = Some(now + self.rto.max(RTO_MIN));
        }
    }

    /// An ACK moved `snd_una`, or what was sent got out: no probes are
    /// out (`icsk_probes_out`, `icsk_probes_tstamp`).
    pub(super) fn probes_answered(&mut self) {
        self.probes_out = 0;
        self.probes_stamp = None;
    }

    /// The timer went off with nothing in flight and something to send
    /// (`tcp_probe_timer`): the connection ends when probes went
    /// unanswered for the user timeout or too often; else one goes
    /// (`tcp_send_probe0`). Whether it ended.
    pub(super) fn probe_timer(&mut self, now: Instant) -> bool {
        match self.probes_stamp {
            None => self.probes_stamp = Some(now),
            Some(since) => {
                if self.user_timeout.is_some_and(|t| now - since >= t) {
                    self.give_up();
                    return true;
                }
            }
        }
        if self.probes_out >= self.cfg.retries2 {
            self.give_up();
            return true;
        }
        self.probes_out += 1;
        if self.dev_drops {
            // `tcp_write_wakeup` could not send: tried again soon, with
            // no backoff, and not past the user timeout.
            let mut wait = RESOURCE_PROBE_INTERVAL;
            if let (Some(t), Some(since)) = (self.user_timeout, self.probes_stamp) {
                let spent = now - since;
                let left = if t.micros() > spent.micros() {
                    Duration::from_micros(t.micros() - spent.micros())
                } else {
                    Duration::from_millis(1)
                };
                wait = wait.min(left);
            }
            self.book.timer = Timer::Rto;
            self.rto_at = Some(now + wait);
            return false;
        }
        self.probe0_due = true;
        self.backoff += 1;
        self.arm_rto(now);
        false
    }

    /// `tcp_write_err` of a timeout.
    pub(super) fn give_up(&mut self) {
        self.state = State::Closed;
        self.events.push(Event::TimedOut);
        self.events.push(Event::Closed);
    }
}
