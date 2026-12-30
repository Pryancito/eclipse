//! Explicit Congestion Notification (RFC 3168) as Linux's TCP does it
//! (`tcp_ecn_*` in `tcp_input.c` and `tcp_output.c`).
//!
//! - The handshake: an active open with `tcp_ecn` 1 asks with ECE and
//!   CWR in its first SYN (not in one sent again, `tcp_ecn_clear_syn`);
//!   a SYN-ACK with ECE and no CWR agrees. A listener with `tcp_ecn` 1
//!   or 2 agrees to a SYN that asks, with ECE in its SYN-ACK.
//! - Sending: new data of a connection that agreed goes as ECT(0), and
//!   the first after a reduction of the window carries CWR; what goes
//!   again, the SYNs and pure ACKs go as not ECT.
//! - Receiving: data that arrived marked CE has every segment carry ECE
//!   until one with CWR arrives, and is acknowledged at once.
//! - An ACK with ECE enters CWR (`tcp_enter_cwr`) from Open or
//!   Disorder, and the window comes down as PRR has it.

use super::{Conn, Out};
use crate::wire::{Segment, CWR, ECE, SYN};

/// The ECN field of an IP header.
pub const NOT_ECT: u8 = 0;
#[allow(dead_code)]
pub const ECT1: u8 = 1;
pub const ECT0: u8 = 2;
pub const CE: u8 = 3;

/// `tp->ecn_flags`.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Ecn {
    /// `TCP_ECN_OK`: both ends agreed.
    pub ok: bool,
    /// `TCP_ECN_QUEUE_CWR`: the next new data says CWR.
    pub queue_cwr: bool,
    /// `TCP_ECN_DEMAND_CWR`: every segment says ECE until CWR arrives.
    pub demand_cwr: bool,
    /// `TCP_ECN_SEEN`: an ECT or CE codepoint arrived.
    pub seen: bool,
    /// The ECN field of the segment being taken.
    pub arrived: u8,
}

impl Conn {
    /// The ECN field of the IP header of the segment that the next
    /// [`input`](Conn::input) is given.
    pub fn set_arrival_ecn(&mut self, field: u8) {
        self.ecn.arrived = field & 3;
    }

    /// The flags of a SYN (`tcp_ecn_send_syn`) or SYN-ACK
    /// (`tcp_ecn_make_synack`).
    pub(super) fn ecn_syn_flags(&mut self, synack: bool) -> u16 {
        if synack {
            return if self.ecn.ok { ECE } else { 0 };
        }
        if self.retries == 0 && self.cfg.ecn == 1 {
            self.ecn.ok = true;
            ECE | CWR
        } else {
            self.ecn.ok = false;
            0
        }
    }

    /// `tcp_ecn_rcv_synack`.
    pub(super) fn ecn_synack_in(&mut self, seg: &Segment) {
        if self.ecn.ok && (!seg.has(ECE) || seg.has(CWR)) {
            self.ecn.ok = false;
        }
    }

    /// `tcp_ecn_create_request`: a SYN that asks with ECE and CWR, and
    /// is not itself ECT, agrees when `tcp_ecn` is not 0.
    pub(super) fn ecn_syn_in(&mut self, seg: &Segment) {
        self.ecn.ok =
            self.cfg.ecn != 0 && seg.has(ECE) && seg.has(CWR) && self.ecn.arrived == NOT_ECT;
    }

    /// `tcp_ecn_accept_cwr` and `tcp_ecn_check_ce`, of a segment with
    /// data.
    pub(super) fn ecn_data_in(&mut self, seg: &Segment) {
        if !self.ecn.ok {
            return;
        }
        if seg.has(CWR) {
            self.ecn.demand_cwr = false;
            self.ack_now = true;
        }
        match self.ecn.arrived {
            NOT_ECT => {}
            CE => {
                if !self.ecn.demand_cwr {
                    // `tcp_enter_quickack_mode`.
                    self.ack_now = true;
                    self.ecn.demand_cwr = true;
                }
                self.ecn.seen = true;
            }
            _ => self.ecn.seen = true,
        }
    }

    /// `tcp_ecn_rcv_ecn_echo`: the ACK says the peer saw CE.
    pub(super) fn ecn_echo(&self, seg: &Segment) -> bool {
        self.ecn.ok && seg.has(ECE) && !seg.has(SYN)
    }

    /// `tcp_ecn_queue_cwr`.
    pub(super) fn ecn_queue_cwr(&mut self) {
        if self.ecn.ok {
            self.ecn.queue_cwr = true;
        }
    }

    /// `tcp_ecn_send`: what a segment that is no SYN says of ECN.
    /// `new_data` for one of data not sent before.
    pub(super) fn ecn_out(&mut self, out: &mut Out, new_data: bool) {
        if !self.ecn.ok {
            return;
        }
        if new_data {
            out.ecn = ECT0;
            if self.ecn.queue_cwr {
                self.ecn.queue_cwr = false;
                out.flags |= CWR;
            }
        } else {
            out.ecn = NOT_ECT;
        }
        if self.ecn.demand_cwr {
            out.flags |= ECE;
        }
    }
}
