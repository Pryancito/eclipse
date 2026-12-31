//! What an ICMP "too big for the way" does to a connection: the MSS falls
//! to what the way carries and what went out bigger goes again, cut to it
//! (`tcp_v4_mtu_reduced`, `tcp_sync_mss`, `tcp_simple_retransmit`).

use super::sender::Ca;
use super::{Conn, Instant, Seq, State};

impl Conn {
    /// Whether an ICMP message that quotes a segment starting at `seq`
    /// is about what is in flight (`tcp_v4_err`'s `between(seq, snd_una,
    /// snd_nxt)`); one that is not is ignored. Of a connection still
    /// half made only its SYN-ACK's own number is (`tcp_req_err`).
    pub fn icmp_in_window(&self, seq: u32) -> bool {
        let seq = Seq(seq);
        if self.state == State::SynReceived {
            return seq == self.iss;
        }
        !seq.before(self.snd_una) && !seq.after(self.snd_nxt)
    }

    /// The way carries segments of `mss` bytes at most (the path MTU less
    /// the IP and TCP headers). Only ever lower: a larger one is no news.
    pub fn path_mss(&mut self, mss: u16, now: Instant) {
        let mss = mss.max(48);
        if mss >= self.pmtu_mss {
            return;
        }
        self.pmtu_mss = mss;
        match self.state {
            State::SynSent if self.snd_una == self.iss => {
                // A SYN sent again says the MSS of the way
                // (`tcp_advertise_mss`), and a SYN that carried data
                // goes again plain: its data goes after the handshake
                // (`tcp_simple_retransmit` of a SYN with data).
                if let Some(ours) = self.syn_opts.mss.as_mut() {
                    *ours = (*ours).min(mss);
                }
                if self.snd_nxt != self.iss {
                    self.fo.syn_len = 0;
                    self.snd_nxt = self.iss;
                    self.timed = None;
                }
                let _ = now;
            }
            State::Closed | State::SynSent | State::SynReceived => {}
            _ => self.simple_retransmit(now),
        }
    }

    /// `tcp_simple_retransmit`: every segment in flight longer than the
    /// MSS now is lost, cut to it, and goes again.
    fn simple_retransmit(&mut self, now: Instant) {
        let mss = self.send_mss();
        let mut i = 0;
        let mut any = false;
        while i < self.book.skbs.len() {
            let s = &self.book.skbs[i];
            let len = s.end - s.seq - s.fin as u32;
            if s.sacked || len <= mss {
                i += 1;
                continue;
            }
            // `tcp_fragment`: the head keeps `mss` bytes, the rest is a
            // segment of its own with the FIN and the PSH.
            let mut tail = s.clone();
            tail.seq = s.seq + mss;
            let head = &mut self.book.skbs[i];
            head.end = head.seq + mss;
            head.fin = false;
            head.psh = false;
            if head.lost {
                self.book.lost_out += 1;
            }
            if head.retrans {
                self.book.retrans_out += 1;
            }
            self.book.skbs.insert(i + 1, tail);
        }
        self.book.recount_heads();
        for i in 0..self.book.skbs.len() {
            if !self.book.skbs[i].sacked {
                self.book.mark_lost(i);
                any = true;
            }
        }
        if !any {
            return;
        }
        if self.book.ca != Ca::Loss {
            self.book.high_seq = self.snd_nxt;
            self.ssthresh = self.ssthresh.max(self.cwnd - (self.cwnd >> 2));
            self.book.ca = Ca::Loss;
        }
        self.book.rexmit = true;
        let _ = now;
    }
}
