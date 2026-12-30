//! The SACK blocks a receiver says (`tcp_sack_new_ofo_skb`,
//! `tcp_sack_remove`, `tcp_dsack_set`): the most recent first, four at
//! most, and a D-SACK in front of them for what came twice.

use super::*;

/// `TCP_NUM_SACKS`.
const NUM_SACKS: usize = 4;

/// `tcp_sack_extend`.
fn extend(b: &mut (Seq, Seq), seq: Seq, end: Seq) -> bool {
    if !seq.after(b.1) && !b.0.after(end) {
        if seq.before(b.0) {
            b.0 = seq;
        }
        if end.after(b.1) {
            b.1 = end;
        }
        return true;
    }
    false
}

impl Conn {
    /// Bytes `seq..end` arrived out of order.
    pub(super) fn sack_new_ofo(&mut self, seq: Seq, end: Seq) {
        if !self.sack_ok {
            return;
        }
        let sacks = &mut self.rx_sacks;
        for i in 0..sacks.len() {
            if extend(&mut sacks[i], seq, end) {
                // To the front, and what it now meets joins it
                // (`tcp_sack_maybe_coalesce`).
                let b = sacks.remove(i);
                sacks.insert(0, b);
                let mut j = 1;
                while j < sacks.len() {
                    let other = sacks[j];
                    if extend(&mut sacks[0], other.0, other.1) {
                        sacks.remove(j);
                    } else {
                        j += 1;
                    }
                }
                return;
            }
        }
        if sacks.len() >= NUM_SACKS {
            sacks.pop();
        }
        sacks.insert(0, (seq, end));
    }

    /// `rcv_nxt` moved: blocks it covers go.
    pub(super) fn sack_remove(&mut self) {
        let nxt = self.rcv_nxt;
        self.rx_sacks.retain(|&(s, _)| s.after(nxt));
    }

    /// Bytes `seq..end` came again (`tcp_dsack_set`).
    pub(super) fn dsack_set(&mut self, seq: Seq, end: Seq) {
        if self.sack_ok && self.cfg.dsack && seq.before(end) {
            self.rx_dsack = Some((seq, end));
        }
    }

    /// The blocks of the next ACK, as many as the options have room for
    /// (`tcp_established_options`); the D-SACK is said once.
    pub(super) fn sack_blocks(&mut self) -> Vec<(Seq, Seq)> {
        if !self.sack_ok {
            return Vec::new();
        }
        let room = if self.ts_ok { 3 } else { 4 };
        let mut out = Vec::new();
        if let Some(d) = self.rx_dsack.take() {
            out.push(d);
        }
        out.extend(self.rx_sacks.iter().copied());
        out.truncate(room);
        out
    }
}
