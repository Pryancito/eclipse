//! The send buffer as Linux counts it (`sk_sndbuf`, `sk_wmem_queued`):
//! every skb of the write and retransmit queues costs its bytes and the
//! head of an skb (`SKB_TRUESIZE` of `MAX_TCP_HEADER`). A write begins a
//! new skb only while less than the buffer is queued; a buffer nobody set
//! grows with the window (`tcp_sndbuf_expand`).

use super::chrono::Chrono;
use super::{Conn, Instant, State};

/// What an skb costs past its bytes: `SKB_TRUESIZE(320)`, an sk_buff and
/// its shared info, as `tcp_stream_alloc_skb` charges it.
pub(super) const SKB_HEAD: u32 = 896;
/// `SOCK_MIN_SNDBUF`.
const MIN_SNDBUF: u32 = 4608;

impl Conn {
    /// `SO_SNDBUF` as the socket keeps it (doubled), or `None` for the
    /// machine's (`tcp_wmem`), which grows.
    pub fn set_sndbuf(&mut self, bytes: Option<u32>) {
        self.sndbuf_locked = bytes.is_some();
        self.sndbuf = match bytes {
            Some(b) => b.max(MIN_SNDBUF),
            None => self.cfg.wmem[1].max(self.sndbuf),
        };
    }

    /// `sk_sndbuf`.
    pub fn sndbuf(&self) -> u32 {
        self.sndbuf
    }

    /// The least a buffer nobody set holds, whatever Linux's would: the
    /// owner's own default.
    pub fn set_sndbuf_floor(&mut self, bytes: u32) {
        self.sndbuf_floor = bytes;
    }

    /// The buffer writes are counted against: `sk_sndbuf`, at least the
    /// floor when `SO_SNDBUF` did not set it.
    pub(super) fn sndbuf_in_force(&self) -> u32 {
        if self.sndbuf_locked {
            self.sndbuf
        } else {
            self.sndbuf.max(self.sndbuf_floor)
        }
    }

    /// A write found the buffer full, or waits for it (`SOCK_NOSPACE`).
    pub fn set_nospace(&mut self) {
        self.nospace = true;
    }

    /// `sk_wmem_queued`: the skbs sent and not acknowledged (Linux's are
    /// the GSO packets they went in), and those not sent.
    pub(super) fn wmem_queued(&self) -> u64 {
        let mut mem = self.book.heads as u64 * SKB_HEAD as u64;
        if let Some(last) = self.book.skbs.back() {
            if last.end.after(self.snd_una) {
                mem += (last.end - self.snd_una) as u64;
            }
        }
        let unsent = self.unsent_bytes();
        if unsent > 0 {
            // Whole skbs of the size goal up to the last, which the
            // writes go on filling.
            let goal = self.size_goal().max(1);
            let head = if self.tail_at.after(self.snd_nxt) {
                (self.tail_at - self.snd_nxt).div_ceil(goal)
            } else {
                0
            };
            mem += unsent as u64 + (head as u64 + 1) * SKB_HEAD as u64;
        }
        mem
    }

    /// `__sk_stream_is_writeable(sk, 1)`: a third of the buffer is free
    /// (`sk_stream_wspace >= sk_stream_min_wspace`), there is room for an
    /// skb, and fewer than half the not-sent mark wait.
    pub(super) fn stream_writeable(&self, queued: u64) -> bool {
        let buf = self.sndbuf_in_force() as u64;
        let free = buf.saturating_sub(queued);
        free >= queued >> 1
            && queued < buf
            && ((self.unsent_bytes() as u64) << 1) < self.notsent_lowat() as u64
    }

    /// `tcp_sndbuf_expand`: room for two windows of full skbs.
    pub(super) fn sndbuf_expand(&mut self) {
        if self.sndbuf_locked {
            return;
        }
        let mss = (self.peer_mss.min(self.cfg.mss) as u32).max(self.send_mss());
        // `MAX_TCP_HEADER` and the shared info, a power of two, and the
        // sk_buff.
        let per_mss = (mss + 320 + 320).next_power_of_two() + 256;
        let segs = self.cwnd.max(10).max(self.cfg.reordering + 1);
        let mem = 2u64 * segs as u64 * per_mss as u64;
        if (self.sndbuf as u64) < mem {
            self.sndbuf = mem.min(self.cfg.wmem[2] as u64) as u32;
        }
    }

    /// `tcp_check_space`, after what an ACK let go was sent: a writer
    /// that found the buffer full may grow it (`tcp_new_space`) and is
    /// woken when a third of it is free (`sk_stream_write_space`).
    pub(super) fn check_space(&mut self, now: Instant) {
        if !self.nospace {
            return;
        }
        if self.book.in_flight() < self.cwnd {
            self.sndbuf_expand();
        }
        if self.stream_writeable(self.wmem_queued()) {
            self.nospace = false;
            self.chrono_stop(Chrono::SndbufLimited, now);
        }
    }

    /// `tcp_cwnd_validate`'s test of a sender starved by its buffer: it
    /// just sent, not held back by the window, nothing more to send, and
    /// the program waits for room.
    pub(super) fn sndbuf_starved(&mut self, now: Instant) {
        if self.nospace
            && self.unsent_bytes() == 0
            && matches!(self.state, State::Established | State::CloseWait)
        {
            self.chrono_start(Chrono::SndbufLimited, now);
        }
    }
}
