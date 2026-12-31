//! What a write may hand the connection: `tcp_sendmsg_locked`'s walk of
//! the write queue with `TCP_NOTSENT_LOWAT`. A write fills the last
//! unsent skb up to the size goal whatever is waiting; a new skb is
//! begun only while fewer bytes than the mark wait unsent
//! (`tcp_stream_memory_free`); a full skb at the head of what is unsent
//! goes at once (`tcp_push_one`), as much of it as the window allows, and
//! what is left of it is the skb the write goes on filling.

use super::{Conn, Seq};

/// Where a walk of the write queue got to.
struct Walk {
    /// `write_seq`.
    w: Seq,
    /// `snd_nxt`, with what the walk sent.
    s: Seq,
    /// Where the last skb begins.
    t: Seq,
    /// Segments in flight, with what the walk sent.
    in_flight: u32,
    packets_out: u32,
    taken: u32,
}

impl Conn {
    /// `tcp_xmit_size_goal`: how much an skb of new data holds, the most
    /// the device takes in one packet bound to half the largest window
    /// the peer offered (`tcp_bound_to_half_wnd`).
    pub(super) fn size_goal(&self) -> u32 {
        let mss = self.send_mss();
        // `sk_gso_max_size - 1 - MAX_TCP_HEADER`.
        let mut goal = 65536 - 1 - 320;
        let cutoff = if self.max_window > super::MSS_DEFAULT as u32 {
            self.max_window >> 1
        } else {
            self.max_window
        };
        if cutoff > 0 && goal > cutoff {
            goal = cutoff.max(68);
        }
        (goal / mss).max(1) * mss
    }

    /// `tcp_wnd_end`: where the peer's window ends. A child that sends
    /// before its SYN-ACK is acknowledged (Fast Open) counts it from
    /// after the SYN, as Linux's child starts with `snd_una` there.
    pub(super) fn wnd_end(&self) -> Seq {
        self.data_start() + self.snd_wnd
    }

    /// The largest window the peer offered (`tp->max_window`).
    pub(super) fn saw_window(&mut self) {
        self.max_window = self.max_window.max(self.snd_wnd);
    }

    /// `TCP_NOTSENT_LOWAT`: `None` for the machine's.
    pub fn set_notsent_lowat(&mut self, mark: Option<u32>) {
        self.lowat = mark;
    }

    /// The mark in force (`tcp_notsent_lowat`): `u32::MAX` for none.
    pub fn notsent_lowat(&self) -> u32 {
        self.lowat.unwrap_or(self.cfg.notsent_lowat)
    }

    /// What a write may hand over now, at most `most`, and whether a
    /// `poll` says the socket is writable (`tcp_poll`: fewer than half
    /// the mark wait unsent).
    pub fn write_room(&self, most: u32) -> (u32, bool) {
        let mark = self.notsent_lowat();
        let walk = self.walk(most, mark);
        let unsent = self.unsent_bytes();
        (walk.taken, (unsent as u64) << 1 < mark as u64)
    }

    /// The bytes written that were not sent yet.
    pub(super) fn unsent_bytes(&self) -> u32 {
        let end = self.data_start() + self.tx.len() as u32;
        if end.after(self.snd_nxt) {
            end - self.snd_nxt
        } else {
            0
        }
    }

    /// Where the skbs of `len` bytes written now end up: what
    /// [`write_room`](Self::write_room) walks, kept for the next write.
    pub(super) fn note_written(&mut self, len: u32) {
        let walk = self.walk(len, u32::MAX);
        self.tail_at = walk.t;
    }

    fn walk(&self, most: u32, mark: u32) -> Walk {
        let mss = self.send_mss();
        let goal = self.size_goal();
        let w = self.data_start() + self.tx.len() as u32;
        let s = if self.snd_nxt.after(w) {
            w
        } else {
            self.snd_nxt
        };
        let mut k = Walk {
            w,
            s,
            t: self.tail_at,
            in_flight: self.book.in_flight(),
            packets_out: self.book.packets_out(),
            taken: 0,
        };
        let wnd_end = self.wnd_end();
        let start = |k: &Walk| if k.t.after(k.s) { k.t } else { k.s };
        // Bounded: each turn takes bytes or ends.
        while k.taken < most {
            let unsent = k.w - k.s;
            let tail = if unsent > 0 { k.w - start(&k) } else { 0 };
            if unsent > 0 && tail < goal {
                let add = (goal - tail).min(most - k.taken);
                k.w = k.w + add;
                k.taken += add;
            } else {
                if unsent >= mark {
                    break;
                }
                k.t = k.w;
                let add = goal.min(most - k.taken);
                k.w = k.w + add;
                k.taken += add;
            }
            let tail = k.w - start(&k);
            // A full skb at the head of what is unsent goes now.
            if tail < goal || k.t.after(k.s) {
                continue;
            }
            if k.in_flight >= self.cwnd {
                continue;
            }
            let segs = self.gso_cap_at(k.in_flight, k.packets_out) as u32;
            let room = if wnd_end.after(k.s) { wnd_end - k.s } else { 0 };
            let mut bytes = (segs * mss).min(tail).min(room);
            if bytes < tail {
                bytes -= bytes % mss;
            }
            if bytes == 0 {
                continue;
            }
            let n = bytes.div_ceil(mss);
            k.s = k.s + bytes;
            k.in_flight += n;
            k.packets_out += n;
        }
        k
    }
}
