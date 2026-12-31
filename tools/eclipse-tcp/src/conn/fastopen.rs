//! Fast Open of a connection (RFC 7413), as Linux does it: the SYN of an
//! active open with a cookie (or asking for one) and data, the SYN-ACK
//! that says how it went (`tcp_rcv_fastopen_synack`), and the child of a
//! listener that takes the data of a SYN at once
//! (`tcp_fastopen_create_child`). The cookies and the cache of them are
//! the owner's: [`crate::fastopen`].

use alloc::vec::Vec;

use super::sender::Ca;
use super::{Config, Conn, Event, State};
use crate::seq::Seq;
use crate::time::Instant;
use crate::wire::Segment;

/// What a connection keeps of Fast Open.
#[derive(Clone, Debug, Default)]
pub(super) struct Fo {
    /// A writer waits for the connection (`sk_write_pending`): the
    /// SYN-ACK is not answered at once, its ACK goes with the data.
    pub write_pending: bool,
    /// The bytes at the front of what was written that the first SYN
    /// carries.
    pub(super) syn_len: usize,
    /// The first SYN said the option (`syn_fastopen`), in the old form
    /// (`syn_fastopen_exp`).
    syn_fastopen: bool,
    syn_fastopen_exp: bool,
    /// The first SYN carried data (`syn_data`), and the peer took all of
    /// it (`syn_data_acked`, which `TCPI_OPT_SYN_DATA` says).
    syn_data: bool,
    pub(super) syn_data_acked: bool,
    /// What the SYN-ACK said, for the owner's cache.
    said: Option<SynAck>,
    /// A passive child: it sends and is accepted before the handshake is
    /// done, and a RST then resets it, not refuses it.
    pub(super) child: bool,
    /// The timestamp the first SYN said (`retrans_stamp`): a SYN-ACK
    /// that echoes one before it, or after now, is not for this SYN.
    pub(super) retrans_stamp: Option<u32>,
    /// Where the data of a SYN the peer did not take ends: it goes again
    /// as the one segment it was (its own skb in Linux's queue, marked
    /// lost), before what was written after it.
    pub(super) resend_to: Option<Seq>,
}

/// What the SYN-ACK of a Fast Open said, as `tcp_fastopen_cache_set` is
/// told it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SynAck {
    /// The peer's MSS, as its SYN-ACK said it.
    pub mss: u16,
    /// The cookie it gave, and whether in the old option.
    pub cookie: Option<(Vec<u8>, bool)>,
    /// The SYN was sent again and the SYN-ACK neither gave a cookie nor
    /// took the data: the SYN with data was likely lost.
    pub syn_drop: bool,
    /// It said no cookie to a request: 1 to ask in the old option next
    /// time, 2 to go back to the new.
    pub try_exp: u8,
}

impl Conn {
    /// An active open with Fast Open: its SYN says `option` (a cookie,
    /// with `true` for the old form; none asks for one) and carries
    /// `data`, which is what was written first. No option at all is a
    /// SYN with data and no cookie (`TFO_CLIENT_NO_COOKIE`).
    pub fn connect_fastopen(
        cfg: Config,
        iss: Seq,
        now: Instant,
        option: Option<(Vec<u8>, bool)>,
        data: &[u8],
    ) -> Conn {
        let mut c = Conn::connect(cfg, iss, now);
        if let Some((cookie, exp)) = option {
            c.syn_opts.fastopen = Some(cookie);
            c.syn_opts.fastopen_exp = exp;
            c.fo.syn_fastopen = true;
            c.fo.syn_fastopen_exp = exp;
        }
        if !data.is_empty() {
            c.send(data);
            c.fo.syn_len = data.len();
            c.fo.syn_data = true;
        }
        c
    }

    /// The send that opens the connection waits for it
    /// (`sk_write_pending`).
    pub fn set_write_pending(&mut self, waits: bool) {
        self.fo.write_pending = waits;
    }

    /// A child of a listener that takes the data of its SYN at once:
    /// readable, and said to be accepted, before the handshake is done.
    pub fn take_syn_data(&mut self, syn: &Segment) {
        self.fo.child = true;
        if !syn.payload.is_empty() {
            self.rx.extend(syn.payload);
            self.rcv_nxt = self.rcv_nxt + syn.payload.len() as u32;
            self.fo.syn_data_acked = true;
            self.stats.bytes_received += syn.payload.len() as u64;
            self.events.push(Event::Readable);
        }
        self.events.push(Event::Connected);
    }

    /// The cookie the SYN-ACK says, if any (`tcp_try_fastopen` decided).
    pub fn set_synack_cookie(&mut self, cookie: Option<(Vec<u8>, bool)>) {
        let (cookie, exp) = match cookie {
            Some((c, exp)) => (Some(c), exp),
            None => (None, false),
        };
        self.syn_opts.fastopen = cookie;
        self.syn_opts.fastopen_exp = exp;
    }

    /// What the SYN-ACK of a Fast Open said, once: for the owner's cache.
    pub fn take_fastopen_said(&mut self) -> Option<SynAck> {
        self.fo.said.take()
    }

    /// The first SYN carried data and the peer took it all.
    pub fn syn_data_acked(&self) -> bool {
        self.fo.syn_data_acked
    }

    /// `tcp_rcv_fastopen_synack`, once the SYN-ACK's ACK was taken: what
    /// it says goes to the owner's cache, and what the SYN carried that
    /// it did not take goes again at once, ahead of the rest.
    pub(super) fn fastopen_synack(&mut self, seg: &Segment, retried: bool) {
        if !(self.fo.syn_fastopen || self.fo.syn_data) {
            return;
        }
        // `tcp_parse_fastopen_option`: a cookie of the lengths there are,
        // else none.
        let cookie_len: i32 = match &seg.options.fastopen {
            Some(c) if c.is_empty() => 0,
            Some(c) => c.len() as i32,
            None => -1,
        };
        let mut try_exp = 0;
        let mut syn_drop = false;
        let data_left = self.fo.syn_data && self.snd_una != self.snd_max;
        let mut cookie = None;
        if !self.fo.syn_fastopen {
            // An unsolicited cookie is not kept.
        } else if retried {
            syn_drop = cookie_len < 0 && data_left;
        } else if cookie_len < 0 && !self.fo.syn_data {
            try_exp = if self.fo.syn_fastopen_exp { 2 } else { 1 };
        }
        if self.fo.syn_fastopen && cookie_len > 0 {
            cookie = seg
                .options
                .fastopen
                .clone()
                .map(|c| (c, seg.options.fastopen_exp));
        }
        self.fo.said = Some(SynAck {
            mss: seg.options.mss.unwrap_or(self.cfg.mss),
            cookie,
            syn_drop,
            try_exp,
        });
        if data_left {
            // `tcp_non_congestion_loss_retransmit`.
            self.fo.resend_to = Some(self.snd_max);
            self.snd_nxt = self.snd_una;
            if self.book.ca != Ca::Loss {
                self.book.high_seq = self.snd_max;
                self.ssthresh = self.ssthresh.max((self.cwnd >> 1) + (self.cwnd >> 2));
                self.book.ca = Ca::Loss;
            }
            self.fo.syn_data_acked = false;
        } else {
            self.fo.syn_data_acked = self.fo.syn_data;
        }
        debug_assert!(self.state == State::Established);
    }
}

#[cfg(test)]
mod tests;
