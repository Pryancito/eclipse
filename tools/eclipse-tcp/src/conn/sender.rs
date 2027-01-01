//! The sending side's book of what is in flight, as Linux keeps it: each
//! segment sent and not yet acknowledged, whether the peer SACKed it,
//! whether it is taken as lost, whether it went again; the states of
//! `tcp_fastretrans_alert` (Open, Disorder, CWR, Recovery, Loss); RACK
//! (`net/ipv4/tcp_recovery.c`) and dupACK counting to find losses;
//! proportional rate reduction (`tcp_cwnd_reduction`) in recovery; the
//! tail loss probe (`tcp_schedule_loss_probe`, `tcp_send_loss_probe`);
//! and the retransmission timeout as `tcp_enter_loss` has it.

use super::*;
use crate::cc::Sock;

/// `icsk_ca_state`, as Linux numbers them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Ca {
    Open = 0,
    Disorder = 1,
    Cwr = 2,
    Recovery = 3,
    Loss = 4,
}

/// What the one timer of a connection is for (`icsk_pending`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Timer {
    Rto,
    Reo,
    Tlp,
}

/// One segment sent (`struct sk_buff` of the retransmit queue).
#[derive(Clone, Debug)]
pub(super) struct Skb {
    pub seq: Seq,
    /// Past the last byte, and the FIN if it has one.
    pub end: Seq,
    pub fin: bool,
    pub psh: bool,
    /// When it last went.
    pub sent: Instant,
    pub sacked: bool,
    pub lost: bool,
    /// Sent again and that copy still thought in flight
    /// (`TCPCB_SACKED_RETRANS`).
    pub retrans: bool,
    /// Ever sent again (`TCPCB_EVER_RETRANS`).
    pub ever_retrans: bool,
    /// The GSO packet it went in, when that had more than it (0 for
    /// none): Linux's skb, which goes again whole.
    pub chunk: u32,
}

/// `tp->rack`.
#[derive(Clone, Debug, Default)]
pub(super) struct Rack {
    /// When the most recently sent of the segments delivered went.
    pub mstamp: Option<Instant>,
    pub end_seq: Seq,
    /// Its round trip.
    pub rtt_us: u64,
    pub advanced: bool,
}

/// What an ACK did (`FLAG_*`).
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Flags {
    pub data_acked: bool,
    pub syn_acked: bool,
    pub una_advanced: bool,
    pub win_update: bool,
    pub data_sacked: bool,
    pub dsack: bool,
    pub retrans_data_acked: bool,
    pub set_xmit_timer: bool,
    pub lost_retrans: bool,
    /// Data in the segment that carried the ACK (`FLAG_DATA`).
    pub data: bool,
    /// `FLAG_ECE`: the peer saw congestion.
    pub ece: bool,
}

impl Flags {
    fn not_dup(&self) -> bool {
        self.data || self.win_update || self.data_acked || self.syn_acked
    }

    fn forward_progress(&self) -> bool {
        self.data_acked || self.data_sacked
    }
}

/// `TCP_TIMEOUT_MIN`: two jiffies.
const TIMEOUT_MIN: Duration = Duration::from_millis(2);
/// `INT_MAX / (USEC_PER_SEC / TCP_TS_HZ)`: the oldest timestamp echo
/// `tcp_rtt_tsopt_us` takes as a round trip, in milliseconds.
const TS_RTT_MAX_MS: u32 = i32::MAX as u32 / 1000;

/// The sender's book, kept in the connection.
#[derive(Clone, Debug)]
pub(super) struct Book {
    pub skbs: VecDeque<Skb>,
    /// The last number given a GSO packet ([`Skb::chunk`]).
    pub chunks: u32,
    /// How many of Linux's skbs `skbs` is: its GSO packets.
    pub heads: u32,
    pub sacked_out: u32,
    pub lost_out: u32,
    pub retrans_out: u32,
    pub ca: Ca,
    pub high_seq: Seq,
    pub prior_cwnd: u32,
    pub prr_delivered: u32,
    pub prr_out: u32,
    pub reordering: u32,
    pub reord_seen: u32,
    pub rack: Rack,
    /// The end of the highest segment SACKed (`tcp_highest_sack_seq`).
    pub fack: Option<Seq>,
    pub timer: Timer,
    pub tlp_high_seq: Option<Seq>,
    pub tlp_retrans: bool,
    pub max_packets_out: u32,
    pub cwnd_usage_seq: Seq,
    pub is_cwnd_limited: bool,
    /// Lost segments are to go again at the next output
    /// (`tcp_xmit_recovery`).
    pub rexmit: bool,
    /// `tp->delivered`.
    pub delivered: u32,
    /// `tp->lost`: segments ever taken as lost.
    pub lost: u32,
    /// The least round trip, microseconds (`tcp_min_rtt`).
    pub min_rtt_us: u64,
}

impl Book {
    pub fn new(iss: Seq) -> Book {
        Book {
            chunks: 0,
            heads: 0,
            skbs: VecDeque::new(),
            sacked_out: 0,
            lost_out: 0,
            retrans_out: 0,
            ca: Ca::Open,
            high_seq: iss,
            prior_cwnd: 0,
            prr_delivered: 0,
            prr_out: 0,
            reordering: 3,
            reord_seen: 0,
            rack: Rack::default(),
            fack: None,
            timer: Timer::Rto,
            tlp_high_seq: None,
            tlp_retrans: false,
            max_packets_out: 0,
            cwnd_usage_seq: iss,
            is_cwnd_limited: false,
            rexmit: false,
            delivered: 0,
            lost: 0,
            min_rtt_us: 0,
        }
    }

    pub fn packets_out(&self) -> u32 {
        self.skbs.len() as u32
    }

    /// `tcp_packets_in_flight`.
    pub fn in_flight(&self) -> u32 {
        (self.packets_out() + self.retrans_out).saturating_sub(self.sacked_out + self.lost_out)
    }

    /// `tcp_in_cwnd_reduction`.
    pub fn in_reduction(&self) -> bool {
        matches!(self.ca, Ca::Cwr | Ca::Recovery)
    }

    /// The `run` segments up to the one at `seq` went in one GSO packet.
    pub(super) fn mark_run(&mut self, seq: Seq, run: usize) {
        let Some(end) = self.skbs.iter().rposition(|s| s.seq == seq) else {
            return;
        };
        self.chunks = self.chunks.wrapping_add(1).max(1);
        let chunk = self.chunks;
        let from = end + 1 - run.min(end + 1);
        let before = Self::heads_of(self.skbs.range(from..=end));
        for s in self.skbs.range_mut(from..=end) {
            s.chunk = chunk;
        }
        self.heads = self.heads + 1 - before.min(self.heads + 1);
    }

    /// How many GSO packets `skbs` are.
    fn heads_of<'a>(skbs: impl Iterator<Item = &'a Skb>) -> u32 {
        let mut n = 0;
        let mut last = None;
        for s in skbs {
            if s.chunk == 0 || last != Some(s.chunk) {
                n += 1;
            }
            last = Some(s.chunk);
        }
        n
    }

    /// [`heads`](Self::heads) worked out again.
    pub fn recount_heads(&mut self) {
        self.heads = Self::heads_of(self.skbs.iter());
    }

    /// Whether the segment `i`, sent again at `now`, ends a GSO packet of
    /// more than it: what went with it at first and goes again with it
    /// (`tcp_retransmit_skb` of a whole skb, which `__tcp_transmit_skb`
    /// sends with PSH).
    fn ends_resent_chunk(&self, i: usize, now: Instant) -> bool {
        let s = &self.skbs[i];
        if s.chunk == 0 || i == 0 {
            return false;
        }
        let p = &self.skbs[i - 1];
        if p.chunk != s.chunk || p.sent != now || !p.retrans {
            return false;
        }
        let next_goes = self
            .skbs
            .get(i + 1)
            .is_some_and(|n| n.chunk == s.chunk && n.lost && !n.retrans && !n.sacked);
        !next_goes
    }

    pub(super) fn mark_lost(&mut self, i: usize) {
        let s = &mut self.skbs[i];
        if s.sacked {
            return;
        }
        if s.lost {
            if s.retrans {
                // A copy sent again is lost too.
                s.retrans = false;
                self.retrans_out -= 1;
            }
        } else {
            s.lost = true;
            self.lost_out += 1;
            self.lost += 1;
        }
    }
}

/// `tcp_rack_sent_after`.
fn sent_after(t1: Instant, t2: Instant, seq1: Seq, seq2: Seq) -> bool {
    t1 > t2 || (t1 == t2 && seq1.after(seq2))
}

impl Conn {
    fn is_sack(&self) -> bool {
        self.sack_ok
    }

    /// The segments the peer has but did not SACK, for a peer without
    /// SACK: counted from duplicate ACKs (`tcp_add_reno_sack`).
    fn add_reno_sack(&mut self, dupacks: u32) {
        if dupacks == 0 {
            return;
        }
        let b = &mut self.book;
        let prior = b.sacked_out;
        b.sacked_out += dupacks;
        self.check_reno_reordering(0);
        let b = &mut self.book;
        if b.sacked_out > prior {
            b.delivered += b.sacked_out - prior;
        }
    }

    /// `tcp_check_reno_reordering`.
    fn check_reno_reordering(&mut self, addend: u32) {
        let b = &mut self.book;
        let holes = b.packets_out().saturating_sub(b.lost_out).max(1);
        if b.sacked_out + 1 > holes {
            // More duplicates than segments: they were reordered.
            b.sacked_out = holes.saturating_sub(1).min(b.sacked_out);
            let r = (b.packets_out() + addend).min(300);
            if r > b.reordering {
                b.reordering = r;
                b.reord_seen += 1;
            }
        }
        let b = &mut self.book;
        b.sacked_out = b.sacked_out.min(b.packets_out().saturating_sub(b.lost_out));
    }

    /// `tcp_remove_reno_sacks`.
    fn remove_reno_sacks(&mut self, acked: u32) {
        let b = &mut self.book;
        if acked > 0 {
            b.delivered += acked.saturating_sub(b.sacked_out).max(1);
            if acked > b.sacked_out {
                b.sacked_out = 0;
            } else {
                b.sacked_out -= acked - 1;
            }
        }
        self.check_reno_reordering(acked);
    }

    /// `tcp_rack_advance`.
    fn rack_advance(&mut self, ever_retrans: bool, end: Seq, sent: Instant, now: Instant) {
        let rtt = (now - sent).micros();
        let b = &mut self.book;
        if ever_retrans && rtt < b.min_rtt_us {
            // A copy sent again was SACKed too soon to be that copy's.
            return;
        }
        b.rack.advanced = true;
        b.rack.rtt_us = rtt;
        let newer = match b.rack.mstamp {
            None => true,
            Some(m) => sent_after(sent, m, end, b.rack.end_seq),
        };
        if newer {
            b.rack.mstamp = Some(sent);
            b.rack.end_seq = end;
        }
    }

    /// `tcp_rack_reo_wnd`, microseconds.
    fn rack_reo_wnd(&self) -> u64 {
        let b = &self.book;
        if b.reord_seen == 0 {
            if b.ca >= Ca::Recovery {
                return 0;
            }
            if b.sacked_out >= b.reordering {
                return 0;
            }
        }
        (b.min_rtt_us >> 2).min(self.rtt.srtt8 >> 3)
    }

    /// `tcp_rack_detect_loss`: what is lost now, and how long until the
    /// next that might be (microseconds, 0 for none).
    fn rack_detect_loss(&mut self, now: Instant) -> u64 {
        let reo_wnd = self.rack_reo_wnd();
        let mut wait = 0u64;
        let Some(mstamp) = self.book.rack.mstamp else {
            return 0;
        };
        let (rack_end, rack_rtt) = (self.book.rack.end_seq, self.book.rack.rtt_us);
        // In the order they went (`tsorted_sent_queue`), SACKed ones out.
        let mut order: Vec<usize> = (0..self.book.skbs.len())
            .filter(|&i| !self.book.skbs[i].sacked)
            .collect();
        order.sort_by_key(|&i| {
            (
                self.book.skbs[i].sent,
                self.book.skbs[i].seq.0.wrapping_sub(self.iss.0),
            )
        });
        for i in order {
            let s = &self.book.skbs[i];
            if s.lost && !s.retrans {
                continue;
            }
            if !sent_after(mstamp, s.sent, rack_end, s.end) {
                break;
            }
            let elapsed = (now - s.sent).micros() as i64;
            let remaining = rack_rtt as i64 + reo_wnd as i64 - elapsed;
            if remaining <= 0 {
                self.book.mark_lost(i);
            } else {
                wait = wait.max(remaining as u64);
            }
        }
        wait
    }

    /// `tcp_rack_mark_lost`: whether the reordering timer was set.
    fn rack_mark_lost(&mut self, now: Instant) -> bool {
        if !self.book.rack.advanced {
            return false;
        }
        self.book.rack.advanced = false;
        let wait = self.rack_detect_loss(now);
        if wait > 0 {
            let at = now + Duration::from_micros(wait.div_ceil(1000) * 1000) + TIMEOUT_MIN;
            self.set_timer(Timer::Reo, at);
            return true;
        }
        false
    }

    fn set_timer(&mut self, t: Timer, at: Instant) {
        self.book.timer = t;
        self.rto_at = Some(at);
    }

    /// `tcp_newreno_mark_lost`.
    fn newreno_mark_lost(&mut self, una_advanced: bool) {
        let b = &self.book;
        let due = (b.ca < Ca::Recovery && b.sacked_out >= b.reordering)
            || (b.ca == Ca::Recovery && una_advanced);
        if due && b.skbs.front().is_some_and(|s| !s.lost) {
            self.book.mark_lost(0);
        }
    }

    /// `tcp_identify_packet_loss`.
    fn identify_loss(&mut self, flag: &mut Flags, now: Instant) {
        if self.book.skbs.is_empty() {
            return;
        }
        if !self.is_sack() {
            self.newreno_mark_lost(flag.una_advanced);
        } else {
            let prior_retrans = self.book.retrans_out;
            if self.rack_mark_lost(now) {
                flag.set_xmit_timer = false;
            }
            if prior_retrans > self.book.retrans_out {
                flag.lost_retrans = true;
            }
        }
    }

    /// `tcp_init_cwnd_reduction`.
    fn init_cwnd_reduction(&mut self) {
        let b = &mut self.book;
        b.high_seq = self.snd_nxt;
        b.tlp_high_seq = None;
        self.cc.cwnd_cnt = 0;
        b.prior_cwnd = self.cwnd;
        b.prr_delivered = 0;
        b.prr_out = 0;
        self.ssthresh = self.cc.ssthresh(self.cwnd);
        self.ecn_queue_cwr();
    }

    /// `tcp_enter_cwr`.
    fn enter_cwr(&mut self) {
        if self.book.ca < Ca::Cwr {
            self.init_cwnd_reduction();
            self.book.ca = Ca::Cwr;
        }
    }

    /// `tcp_cwnd_reduction`: PRR, with the slow start reduction bound
    /// (`ssrb`) when what was sent again is acknowledged and none of it
    /// was lost again, else the conservative one (Linux before 5.12,
    /// what packetdrill's scripts hold to).
    fn cwnd_reduction(&mut self, newly_acked_sacked: u32, newly_lost: u32, ssrb: bool) {
        let b = &mut self.book;
        if newly_acked_sacked == 0 || b.prior_cwnd == 0 {
            return;
        }
        let in_flight = b.in_flight() as i64;
        let delta = self.ssthresh.min(i32::MAX as u32) as i64 - in_flight;
        b.prr_delivered += newly_acked_sacked;
        let mut sndcnt: i64 = if delta < 0 {
            let dividend = self.ssthresh as u64 * b.prr_delivered as u64 + b.prior_cwnd as u64 - 1;
            (dividend / b.prior_cwnd as u64) as i64 - b.prr_out as i64
        } else if ssrb {
            let n = (b.prr_delivered as i64 - b.prr_out as i64).max(newly_acked_sacked as i64);
            (n + 1).min(delta)
        } else {
            (newly_acked_sacked as i64).min(delta)
        };
        let _ = newly_lost;
        // A fast retransmit goes as recovery starts.
        sndcnt = sndcnt.max(if b.prr_out > 0 { 0 } else { 1 });
        self.cwnd = (in_flight + sndcnt).max(1) as u32;
    }

    /// `tcp_end_cwnd_reduction`.
    fn end_cwnd_reduction(&mut self) {
        if self.ssthresh < u32::MAX && self.book.in_reduction() {
            self.cwnd = self.ssthresh;
        }
    }

    /// `tcp_enter_recovery`.
    fn enter_recovery(&mut self) {
        if !self.book.in_reduction() {
            self.init_cwnd_reduction();
        }
        self.book.ca = Ca::Recovery;
    }

    /// `tcp_any_retrans_done`.
    fn any_retrans_done(&self) -> bool {
        self.book.retrans_out > 0 || self.book.skbs.front().is_some_and(|s| s.ever_retrans)
    }

    /// `tcp_try_keep_open`.
    fn try_keep_open(&mut self) {
        let left_out = self.book.sacked_out + self.book.lost_out;
        let state = if left_out > 0 || self.any_retrans_done() {
            Ca::Disorder
        } else {
            Ca::Open
        };
        if self.book.ca != state {
            self.book.ca = state;
            self.book.high_seq = self.snd_nxt;
        }
    }

    /// `tcp_try_to_open`.
    fn try_to_open(&mut self, ece: bool) {
        if ece {
            self.enter_cwr();
        }
        if self.book.ca != Ca::Cwr {
            self.try_keep_open();
        }
    }

    /// `tcp_time_to_recover`.
    fn time_to_recover(&self) -> bool {
        self.book.lost_out > 0
    }

    /// `tcp_try_undo_recovery` without undo: whether to hold the state.
    fn recovery_over(&mut self) -> bool {
        if self.snd_una == self.book.high_seq && !self.is_sack() {
            // Reno holds it until something above is acknowledged.
            return true;
        }
        self.book.ca = Ca::Open;
        false
    }

    /// `tcp_fastretrans_alert`.
    fn fastretrans_alert(&mut self, dupacks: u32, flag: &mut Flags, now: Instant) {
        if self.book.skbs.is_empty() {
            self.book.sacked_out = 0;
        }
        // State exits, once high_seq is acknowledged.
        if self.book.ca != Ca::Open && !self.snd_una.before(self.book.high_seq) {
            match self.book.ca {
                Ca::Cwr => {
                    if self.snd_una != self.book.high_seq {
                        self.end_cwnd_reduction();
                        self.book.ca = Ca::Open;
                    }
                }
                Ca::Recovery => {
                    if !self.is_sack() {
                        self.book.sacked_out = 0;
                    }
                    if self.recovery_over() {
                        return;
                    }
                    self.book.ca = Ca::Recovery;
                    self.end_cwnd_reduction();
                    self.book.ca = Ca::Open;
                }
                _ => {}
            }
        }
        match self.book.ca {
            Ca::Recovery => {
                if !flag.una_advanced && !self.is_sack() {
                    self.add_reno_sack(dupacks);
                }
                self.identify_loss(flag, now);
                self.book.rexmit = true;
                return;
            }
            Ca::Loss => {
                let recovered = !self.snd_una.before(self.book.high_seq);
                if recovered {
                    self.recovery_over();
                    if self.book.ca == Ca::Loss {
                        return;
                    }
                } else {
                    if !self.is_sack() {
                        if flag.una_advanced {
                            self.book.sacked_out = 0;
                        } else {
                            self.add_reno_sack(dupacks);
                        }
                    }
                    self.identify_loss(flag, now);
                    self.book.rexmit = true;
                    if !flag.lost_retrans {
                        return;
                    }
                }
            }
            _ => {}
        }
        // Open, Disorder, CWR.
        if !self.is_sack() {
            if flag.una_advanced {
                self.book.sacked_out = 0;
            }
            self.add_reno_sack(dupacks);
        }
        self.identify_loss(flag, now);
        if !self.time_to_recover() {
            self.try_to_open(flag.ece);
            return;
        }
        self.enter_recovery();
        self.book.rexmit = true;
    }

    /// `tcp_highest_sack_seq`.
    fn highest_sack_seq(&self, una: Seq) -> Seq {
        if self.book.sacked_out == 0 {
            return una;
        }
        self.book.fack.unwrap_or(self.snd_nxt)
    }

    /// `tcp_check_sack_reordering`.
    fn check_sack_reordering(&mut self, low_seq: Seq) {
        let mss = self.send_mss();
        let b = &mut self.book;
        let fack = b.fack.unwrap_or(self.snd_una);
        if !low_seq.before(fack) {
            return;
        }
        let metric = fack - low_seq;
        if metric > b.reordering * mss && mss > 0 {
            b.reordering = metric.div_ceil(mss).min(300);
        }
        b.reord_seen += 1;
    }

    /// `tcp_sacktag_write_queue`: the blocks of an ACK of `ack`.
    /// Answers the segments newly SACKed and the time the first and last
    /// of those never sent again went.
    fn sacktag(
        &mut self,
        blocks: &[(Seq, Seq)],
        ack: Seq,
        flag: &mut Flags,
        now: Instant,
    ) -> (u32, Option<(Instant, Instant)>) {
        if blocks.is_empty() || !self.is_sack() {
            return (0, None);
        }
        // `tcp_check_dsack`.
        let mut first = 0;
        let (s0, e0) = blocks[0];
        if s0.before(ack) || (blocks.len() > 1 && !e0.after(blocks[1].1) && !s0.before(blocks[1].0))
        {
            flag.dsack = true;
            first = 1;
            // A copy sent again that the peer says came twice is not in
            // flight any more.
            for s in self.book.skbs.iter_mut() {
                if s.retrans && !s.seq.before(s0) && !s.end.after(e0) {
                    s.retrans = false;
                    self.book.retrans_out -= 1;
                }
            }
        }
        let mut sorted: Vec<(Seq, Seq)> = blocks[first..]
            .iter()
            .copied()
            .filter(|&(s, e)| s.before(e) && !e.after(self.snd_max) && e.after(self.snd_una))
            .collect();
        sorted.sort_by_key(|&(s, _)| s.0.wrapping_sub(self.snd_una.0));
        let prior_fack = self.highest_sack_seq(self.snd_una);
        let mut reord: Option<Seq> = None;
        let mut newly = 0;
        let mut times: Option<(Instant, Instant)> = None;
        for (start, end) in sorted {
            for i in 0..self.book.skbs.len() {
                let s = &self.book.skbs[i];
                if s.end.after(end) {
                    break;
                }
                if s.seq.before(start) || s.sacked || !s.end.after(self.snd_una) {
                    continue;
                }
                let (seq, send, sent, ever) = (s.seq, s.end, s.sent, s.ever_retrans);
                self.rack_advance(ever, send, sent, now);
                let b = &mut self.book;
                let s = &mut b.skbs[i];
                if s.retrans {
                    if s.lost {
                        s.lost = false;
                        s.retrans = false;
                        b.lost_out -= 1;
                        b.retrans_out -= 1;
                    }
                } else {
                    if !s.ever_retrans {
                        let highest = if b.sacked_out == 0 {
                            self.snd_una
                        } else {
                            b.fack.unwrap_or(self.snd_nxt)
                        };
                        if seq.before(highest) && reord.is_none_or(|r| seq.before(r)) {
                            reord = Some(seq);
                        }
                        times = Some(match times {
                            None => (sent, sent),
                            Some((f, _)) => (f, sent),
                        });
                    }
                    if s.lost {
                        s.lost = false;
                        b.lost_out -= 1;
                    }
                }
                s.sacked = true;
                b.sacked_out += 1;
                newly += 1;
                flag.data_sacked = true;
                if b.fack.is_none_or(|f| send.after(f)) {
                    b.fack = Some(send);
                }
            }
        }
        if let Some(r) = reord {
            if r.before(prior_fack) {
                self.check_sack_reordering(r);
            }
        }
        self.book.delivered += newly;
        (newly, times)
    }

    /// `tcp_clean_rtx_queue`: what `ack` takes off the book. Answers the
    /// segments it acknowledged and the RTT samples (seq, ca).
    fn clean_rtx(
        &mut self,
        ack: Seq,
        prior_fack: Seq,
        flag: &mut Flags,
        now: Instant,
    ) -> (u32, Option<(Instant, Instant)>) {
        let mut acked = 0;
        let mut ackt: Option<(Instant, Instant)> = None;
        let mut reord: Option<Seq> = None;
        while let Some(s) = self.book.skbs.front() {
            if s.end.after(ack) {
                // Partly acknowledged: the rest stays.
                if s.seq.before(ack) {
                    let s = &mut self.book.skbs[0];
                    s.seq = ack;
                }
                break;
            }
            let s = self.book.skbs.pop_front().unwrap();
            let b = &mut self.book;
            if s.chunk == 0 || b.skbs.front().is_none_or(|f| f.chunk != s.chunk) {
                b.heads = b.heads.saturating_sub(1);
            }
            if s.ever_retrans {
                if s.retrans {
                    b.retrans_out -= 1;
                }
                flag.retrans_data_acked = true;
            } else if !s.sacked {
                ackt = Some(match ackt {
                    None => (s.sent, s.sent),
                    Some((f, _)) => (f, s.sent),
                });
                if reord.is_none_or(|r| s.seq.before(r)) {
                    reord = Some(s.seq);
                }
            }
            if s.sacked {
                b.sacked_out -= 1;
            } else if self.sack_ok {
                b.delivered += 1;
                if !(s.ever_retrans && (now - s.sent).micros() < b.min_rtt_us) {
                    self.rack_advance(s.ever_retrans, s.end, s.sent, now);
                }
            }
            let b = &mut self.book;
            if s.lost {
                b.lost_out -= 1;
            }
            acked += 1;
            flag.data_acked = true;
        }
        if self.book.fack.is_some_and(|f| !f.after(ack)) {
            self.book.fack = None;
        }
        if flag.data_acked {
            flag.set_xmit_timer = true;
            if !self.sack_ok {
                self.remove_reno_sacks(acked);
            } else if let Some(r) = reord {
                if r.before(prior_fack) {
                    self.check_sack_reordering(r);
                }
            }
        }
        let samples = if flag.retrans_data_acked { None } else { ackt };
        (acked, samples)
    }

    /// `tcp_ack_update_rtt`: the sample the congestion control is given.
    fn update_rtt(
        &mut self,
        seq: Option<(Instant, Instant)>,
        sack: Option<(Instant, Instant)>,
        tsecr: Option<u32>,
        flag: &Flags,
        now: Instant,
    ) -> Option<u64> {
        let mut seq_rtt = seq.map(|(f, _)| (now - f).micros());
        let mut ca_rtt = seq.map(|(_, l)| (now - l).micros());
        if let Some((f, l)) = sack {
            if seq_rtt.is_none() {
                seq_rtt = Some((now - f).micros());
            }
            ca_rtt = Some((now - l).micros());
        }
        if seq_rtt.is_none() && flag.data_acked {
            if let Some(ecr) = tsecr.filter(|&e| e != 0) {
                let sent = ecr.wrapping_sub(self.cfg.ts_offset);
                let ms = (now.millis() as u32).wrapping_sub(sent);
                // `tcp_rtt_tsopt_us`: an echo older than INT_MAX
                // microseconds (35 minutes) is no sample -- a peer's
                // made-up TSecr must not say the path takes days.
                if ms < TS_RTT_MAX_MS {
                    let us = (ms.max(1) as u64) * 1000;
                    seq_rtt = Some(us);
                    ca_rtt = Some(us);
                }
            }
        }
        let rtt = seq_rtt?;
        if let Some(ca) = ca_rtt {
            let b = &mut self.book;
            if b.min_rtt_us == 0 || ca < b.min_rtt_us {
                b.min_rtt_us = ca.max(1);
            }
        }
        self.rtt.sample(Duration::from_micros(rtt.max(1)));
        self.rto = self.rtt.rto();
        self.backoff = 0;
        ca_rtt
    }

    /// The sending side of an ACK (`tcp_ack`), from where its window was
    /// taken: `prior_una` was `snd_una` before it.
    pub(super) fn ack_sender(
        &mut self,
        seg: &Segment,
        prior_una: Seq,
        mut flag: Flags,
        now: Instant,
    ) {
        let ack = seg.ack;
        let old = ack.before(prior_una);
        self.space_check |= ack.after(prior_una);
        self.acked_push |= ack.after(prior_una);
        let prior_in_flight = self.book.in_flight();
        let prior_delivered = self.book.delivered;
        let prior_lost = self.book.lost;
        let prior_fack = self.highest_sack_seq(prior_una);
        flag.ece = self.ecn_echo(seg);
        let (_, sack_t) = self.sacktag(&seg.options.sack, ack, &mut flag, now);
        if old {
            // An old ACK: only its SACKs count.
            if flag.data_sacked {
                self.fastretrans_alert(0, &mut flag, now);
            }
            return;
        }
        let (_, seq_t) = self.clean_rtx(ack, prior_fack, &mut flag, now);
        self.mtup_acked(ack);
        let tsecr = seg.options.timestamp.filter(|_| self.ts_ok).map(|t| t.1);
        let mut rtt = None;
        if seq_t.is_some() || sack_t.is_some() || flag.data_acked {
            rtt = self.update_rtt(seq_t, sack_t, tsecr, &flag, now);
        }
        // A SACK RTT that says the head's timer is behind sets it again.
        if !flag.data_acked {
            if let (Some((f, _)), Some(head)) = (sack_t, self.book.skbs.front()) {
                if (now - f) > (now - head.sent) {
                    flag.set_xmit_timer = true;
                }
            }
        }
        if self.book.tlp_high_seq.is_some() {
            self.process_tlp_ack(ack, &flag);
        }
        let dubious = !flag.not_dup()
            || flag.data_sacked
            || flag.dsack
            || flag.ece
            || self.book.ca != Ca::Open;
        if dubious {
            let dupacks = if !(flag.una_advanced || flag.not_dup() || flag.dsack) {
                1
            } else {
                0
            };
            self.fastretrans_alert(dupacks, &mut flag, now);
        }
        if flag.set_xmit_timer {
            self.set_xmit_timer(now);
        }
        let delivered = self.book.delivered - prior_delivered;
        let lost = self.book.lost - prior_lost;
        {
            let (cwnd_limited, pacing) = (self.cwnd_limited(), self.pacing_rate());
            let mut s = Sock {
                cwnd: &mut self.cwnd,
                ssthresh: &mut self.ssthresh,
                snd_nxt: self.snd_nxt,
                snd_una: self.snd_una,
                now,
                cwnd_limited,
                pacing_rate: pacing,
                paced: self.pacing,
            };
            if flag.data_acked || flag.data_sacked {
                self.cc
                    .pkts_acked(&mut s, rtt.map(|r| r.min(u32::MAX as u64) as u32));
            }
        }
        // `tcp_cong_control`.
        if self.book.in_reduction() {
            self.cwnd_reduction(
                delivered,
                lost,
                flag.retrans_data_acked && !flag.lost_retrans,
            );
        } else if self.may_raise_cwnd(&flag) {
            let (cwnd_limited, pacing) = (self.cwnd_limited(), self.pacing_rate());
            let mut s = Sock {
                cwnd: &mut self.cwnd,
                ssthresh: &mut self.ssthresh,
                snd_nxt: self.snd_nxt,
                snd_una: self.snd_una,
                now,
                cwnd_limited,
                pacing_rate: pacing,
                paced: self.pacing,
            };
            self.cc.cong_avoid(&mut s, delivered);
        }
        let _ = prior_in_flight;
    }

    /// `tcp_may_raise_cwnd`.
    fn may_raise_cwnd(&self, flag: &Flags) -> bool {
        if self.book.reordering > 3 {
            flag.forward_progress()
        } else {
            flag.data_acked
        }
    }

    /// `tcp_is_cwnd_limited`.
    fn cwnd_limited(&self) -> bool {
        if self.book.is_cwnd_limited {
            return true;
        }
        if self.cwnd < self.ssthresh {
            return self.cwnd < 2 * self.book.max_packets_out;
        }
        false
    }

    /// `tcp_update_pacing_rate`, bytes a second.
    pub(super) fn pacing_rate(&self) -> u64 {
        self.pacing_rate_at(self.book.packets_out())
    }

    /// [`pacing_rate`](Self::pacing_rate) with `packets_out` segments out.
    fn pacing_rate_at(&self, packets_out: u32) -> u64 {
        let srtt = self.rtt.srtt8 >> 3;
        if srtt == 0 {
            return 0;
        }
        let ratio = if self.cwnd < self.ssthresh / 2 {
            200
        } else {
            120
        };
        let mss = self.send_mss() as u64;
        mss * self.cwnd.max(packets_out) as u64 * 1_000_000 * ratio / 100 / srtt
    }

    /// How many segments the next GSO packet of new data may carry
    /// (`tcp_cwnd_test` and `tcp_tso_autosize`): what Linux would hand
    /// the device as one packet, and mark PSH on.
    /// It is worked out with `in_flight` segments in flight and
    /// `packets_out` out: as they were before the segments sent since.
    pub(super) fn gso_cap_at(&self, in_flight: u32, packets_out: u32) -> usize {
        let quota = (self.cwnd >> 1)
            .max(1)
            .min(self.cwnd.saturating_sub(in_flight))
            .max(1);
        // `sk_gso_max_size`: the device's 64 KiB less `MAX_TCP_HEADER`.
        const GSO_MAX: u64 = 65536 - 321;
        let mut bytes = self.pacing_rate_at(packets_out) >> 10;
        let r = self.book.min_rtt_us >> 9;
        if r < 32 {
            bytes += GSO_MAX >> r;
        }
        let bytes = bytes.min(GSO_MAX);
        let tso = ((bytes / self.send_mss() as u64) as u32).max(self.cfg.min_tso_segs.max(1));
        // An skb holds no more than the size goal (half the largest
        // window): no GSO packet is longer.
        let goal = self.size_goal() / self.send_mss();
        quota.min(tso).min(goal.max(1)) as usize
    }

    /// `tcp_slow_start_after_idle_check` with `tcp_cwnd_restart`, for
    /// new data about to go with nothing in flight: a window that was
    /// idle for longer than an RTO is not trusted any more.
    pub(super) fn idle_restart_check(&mut self, now: Instant) {
        if !self.cfg.slow_start_after_idle || self.book.packets_out() > 0 {
            return;
        }
        if !matches!(self.state, State::Established | State::CloseWait) {
            return;
        }
        let unsent_end = self.data_start() + self.tx.len() as u32;
        if !self.snd_nxt.before(unsent_end) {
            return;
        }
        let mut delta = now - self.lsndtime;
        if delta <= self.rto {
            return;
        }
        // `tcp_current_ssthresh`.
        if !matches!(self.book.ca, Ca::Cwr | Ca::Recovery) {
            self.ssthresh = self.ssthresh.max((self.cwnd >> 1) + (self.cwnd >> 2));
        }
        let restart = self.cfg.init_cwnd.max(1).min(self.cwnd);
        let mut cwnd = self.cwnd;
        loop {
            if delta <= self.rto {
                break;
            }
            delta = delta - self.rto;
            if delta == Duration::ZERO || cwnd <= restart {
                break;
            }
            cwnd >>= 1;
        }
        self.cwnd = cwnd.max(restart);
    }

    /// `tcp_cwnd_validate`, after a send: whether the window held it back.
    pub(super) fn cwnd_validate(&mut self, limited: bool, now: Instant) {
        let b = &mut self.book;
        if !self.snd_una.before(b.cwnd_usage_seq) || limited || b.packets_out() > b.max_packets_out
        {
            b.is_cwnd_limited = limited;
            b.max_packets_out = b.packets_out();
            b.cwnd_usage_seq = self.snd_nxt;
        }
        if !self.cwnd_limited() {
            self.sndbuf_starved(now);
        }
    }

    /// `tcp_set_xmit_timer`: the loss probe, else the RTO.
    fn set_xmit_timer(&mut self, now: Instant) {
        if !self.schedule_loss_probe(now, true) {
            self.rearm_rto(now);
        }
    }

    /// `tcp_rearm_rto`.
    pub(super) fn rearm_rto(&mut self, now: Instant) {
        if self.book.skbs.is_empty() {
            if self.book.timer != Timer::Rto || !self.tx_waits_on_window() {
                self.rto_at = None;
            }
            self.book.timer = Timer::Rto;
            return;
        }
        let rto = self.backed_off_rto();
        let at = if matches!(self.book.timer, Timer::Reo | Timer::Tlp) && self.rto_at.is_some() {
            // From when the head went (`tcp_rto_delta_us`).
            let head = self.book.skbs.front().unwrap().sent;
            (head + rto).max(now + Duration::from_micros(1))
        } else {
            now + rto
        };
        self.set_timer(Timer::Rto, at);
    }

    /// Whether unsent bytes wait on a shut window (the persist timer).
    fn tx_waits_on_window(&self) -> bool {
        self.snd_wnd == 0 && self.rto_at.is_some()
    }

    pub(super) fn backed_off_rto(&self) -> Duration {
        self.rto
            .saturating_mul(1 << self.backoff.min(16))
            .min(RTO_MAX)
    }

    /// `tcp_schedule_loss_probe`.
    pub(super) fn schedule_loss_probe(&mut self, now: Instant, advancing_rto: bool) -> bool {
        let b = &self.book;
        if !self.cfg.tlp
            || b.skbs.is_empty()
            || !self.is_sack()
            || !matches!(b.ca, Ca::Open | Ca::Disorder)
        {
            return false;
        }
        let srtt = self.rtt.srtt8 >> 3;
        let mut timeout = if srtt > 0 {
            let mut t = Duration::from_micros(2 * srtt);
            t = Duration::from_millis(t.micros().div_ceil(1000));
            if b.packets_out() == 1 {
                t + RTO_MIN
            } else {
                t + TIMEOUT_MIN
            }
        } else {
            RTO_INIT
        };
        let rto_delta = if advancing_rto {
            Some(self.rto)
        } else if self.book.timer == Timer::Rto {
            self.rto_at.map(|t| t - now)
        } else {
            let head = b.skbs.front().unwrap().sent;
            Some((head + self.backed_off_rto()) - now)
        };
        if let Some(d) = rto_delta.filter(|d| d.micros() > 0) {
            timeout = timeout.min(d);
        }
        self.set_timer(Timer::Tlp, now + timeout);
        true
    }

    /// `tcp_process_tlp_ack`.
    fn process_tlp_ack(&mut self, ack: Seq, flag: &Flags) {
        let Some(high) = self.book.tlp_high_seq else {
            return;
        };
        if ack.before(high) {
            return;
        }
        if !self.book.tlp_retrans || flag.dsack {
            self.book.tlp_high_seq = None;
        } else if ack.after(high) {
            // The probe repaired a loss: the window comes down.
            self.init_cwnd_reduction();
            self.book.ca = Ca::Cwr;
            self.end_cwnd_reduction();
            self.try_keep_open();
        } else if !(flag.una_advanced || flag.not_dup() || flag.data_sacked) {
            self.book.tlp_high_seq = None;
        }
    }

    /// The reordering timer went off (`tcp_rack_reo_timeout`).
    pub(super) fn rack_reo_timeout(&mut self, now: Instant) {
        let prior_inflight = self.book.in_flight();
        let prior_lost = self.book.lost;
        self.rack_detect_loss(now);
        if prior_inflight != self.book.in_flight() {
            if self.book.ca != Ca::Recovery {
                self.enter_recovery();
                let lost = self.book.lost - prior_lost;
                self.cwnd_reduction(1, lost, false);
            }
            self.book.rexmit = true;
        }
        self.book.timer = Timer::Rto;
        self.rto_at = None;
        self.rearm_rto(now);
    }

    /// The loss probe timer went off (`tcp_send_loss_probe`): new data if
    /// the window has room, else the last segment again.
    pub(super) fn loss_probe_due(&mut self, now: Instant) {
        self.book.timer = Timer::Rto;
        self.rto_at = None;
        if self.book.tlp_high_seq.is_some() {
            self.rearm_rto(now);
            return;
        }
        self.book.tlp_retrans = false;
        self.probe_pending = true;
    }

    /// The probe, once the output asks for it.
    pub(super) fn loss_probe_out(&mut self, now: Instant) -> Option<Out> {
        self.probe_pending = false;
        let before = self.book.packets_out();
        if let Some(out) = self.new_data_out(now, true, false) {
            if self.book.packets_out() > before {
                self.book.tlp_high_seq = Some(self.snd_nxt);
                self.rearm_probe(now);
                return Some(out);
            }
        }
        let last = self.book.skbs.len().checked_sub(1);
        let Some(i) = last else {
            self.rearm_rto(now);
            return None;
        };
        let out = self.retransmit_skb(i, now);
        self.book.skbs[i].ever_retrans = true;
        self.book.tlp_retrans = true;
        self.book.tlp_high_seq = Some(self.snd_nxt);
        self.rearm_probe(now);
        Some(out)
    }

    fn rearm_probe(&mut self, now: Instant) {
        self.book.timer = Timer::Rto;
        self.rto_at = None;
        self.rearm_rto(now);
    }

    /// `tcp_enter_loss` and `tcp_timeout_mark_lost`, at an RTO.
    pub(super) fn enter_loss(&mut self, now: Instant) {
        let reneg = self.book.skbs.front().is_some_and(|s| s.sacked);
        if reneg || !self.is_sack() {
            // The peer forgot what it SACKed, or there were only
            // duplicate ACKs.
            self.book.sacked_out = 0;
        }
        for i in 0..self.book.skbs.len() {
            if reneg {
                self.book.skbs[i].sacked = false;
            } else if i > 0 {
                let s = &self.book.skbs[i];
                let rtt = self.book.rack.rtt_us as i64;
                if rtt - ((now - s.sent).micros() as i64) > 0 {
                    // Sent too recently to be lost yet.
                    continue;
                }
            }
            self.book.mark_lost(i);
        }
        let b = &self.book;
        if b.ca <= Ca::Disorder
            || !b.high_seq.after(self.snd_una)
            || (b.ca == Ca::Loss && self.retries <= 1)
        {
            self.book.prior_cwnd = self.cwnd;
            self.ssthresh = self.cc.ssthresh(self.cwnd);
        }
        self.cwnd = self.book.in_flight() + 1;
        self.cc.cwnd_cnt = 0;
        if self.book.ca <= Ca::Disorder && self.book.sacked_out >= 3 {
            self.book.reordering = self.book.reordering.min(3);
        }
        self.book.ca = Ca::Loss;
        self.ecn_queue_cwr();
        self.cc.on_loss(self.snd_nxt, now);
        self.book.high_seq = self.snd_nxt;
        self.book.tlp_high_seq = None;
        self.book.rexmit = true;
        self.head_due = true;
    }

    /// The segment `i` of the book again, as it was cut.
    pub(super) fn retransmit_skb(&mut self, i: usize, now: Instant) -> Out {
        let s = self.book.skbs[i].clone();
        let base = self.data_start();
        let off = (s.seq - base) as usize;
        let len = (s.end - s.seq - s.fin as u32) as usize;
        let len = len.min(self.tx.len().saturating_sub(off));
        let (payload, data) = self.payload(off, len);
        let mut flags = 0;
        if s.psh || self.book.ends_resent_chunk(i, now) {
            flags |= PSH;
        }
        if s.fin {
            flags |= FIN;
        }
        let sk = &mut self.book.skbs[i];
        sk.sent = now;
        if self.book.in_reduction() {
            self.book.prr_out += 1;
        }
        let mut out = self.ack_out(now, s.seq, flags, payload);
        out.data = data;
        out
    }

    /// The next lost segment to go again, if the window has room
    /// (`tcp_xmit_retransmit_queue`).
    pub(super) fn retransmit_out(&mut self, now: Instant) -> Option<Out> {
        if self.head_due {
            // The RTO's: the head goes whatever the window.
            self.head_due = false;
            if !self.book.skbs.is_empty() {
                return Some(self.retransmit_lost(0, now));
            }
        }
        if !self.book.rexmit {
            return None;
        }
        let b = &self.book;
        if b.in_flight() >= self.cwnd || b.retrans_out >= b.lost_out {
            self.book.rexmit = false;
            return None;
        }
        let wnd_end = self.wnd_end();
        let i = b
            .skbs
            .iter()
            .position(|s| s.lost && !s.retrans && !s.sacked && s.seq.before(wnd_end));
        let Some(i) = i else {
            self.book.rexmit = false;
            return None;
        };
        Some(self.retransmit_lost(i, now))
    }

    fn retransmit_lost(&mut self, i: usize, now: Instant) -> Out {
        let out = self.retransmit_skb(i, now);
        let s = &mut self.book.skbs[i];
        s.ever_retrans = true;
        if s.lost && !s.retrans {
            s.retrans = true;
            self.book.retrans_out += 1;
        }
        if i == 0 && self.book.timer != Timer::Reo {
            let at = now + self.backed_off_rto();
            self.set_timer(Timer::Rto, at);
        }
        out
    }

    /// The segment just recorded went before: lost, and this copy its
    /// retransmission.
    pub(super) fn resent_last(&mut self) {
        let b = &mut self.book;
        let Some(s) = b.skbs.back_mut() else {
            return;
        };
        s.lost = true;
        s.retrans = true;
        s.ever_retrans = true;
        b.lost_out += 1;
        b.lost += 1;
        b.retrans_out += 1;
    }

    /// A segment of new data went: it goes in the book.
    pub(super) fn record_sent(&mut self, seq: Seq, end: Seq, fin: bool, psh: bool, now: Instant) {
        self.book.heads += 1;
        self.book.skbs.push_back(Skb {
            seq,
            end,
            fin,
            psh,
            sent: now,
            sacked: false,
            lost: false,
            retrans: false,
            ever_retrans: false,
            chunk: 0,
        });
        if self.book.in_reduction() {
            self.book.prr_out += 1;
        }
    }
}
