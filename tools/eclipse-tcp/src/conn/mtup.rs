//! What the route says of the way (`ip route ... mtu ... advmss ...`),
//! and Packetization Layer Path MTU Discovery (`tcp_mtu_probing` 2): a
//! segment larger than the MSS goes now and then, and once it arrives the
//! MSS grows to it (`tcp_mtup_init`, `tcp_sync_mss`, `tcp_current_mss`,
//! `tcp_mtu_probe`, `tcp_mtup_probe_success`).
//!
//! Only a connection made with a route MTU ([`Config::path_mtu`]) works
//! this way: every other keeps its MSS as [`Config::mss`] says.
//!
//! Sizes here are of segments without the timestamp option (Linux's
//! `tcp_mtu_to_mss` less it), as [`Conn::send_mss`] takes them.

use super::sender::Ca;
use super::{Config, Conn, Instant, Out, Seq, TS_LEN};

/// What a route says of the way to a network, each 0 when it says
/// nothing (`RTA_METRICS`: `RTAX_MTU`, `RTAX_LOCK`, `RTAX_ADVMSS`,
/// `RTAX_INITCWND`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RouteMetrics {
    pub mtu: u32,
    pub mtu_locked: bool,
    pub advmss: u32,
    pub initcwnd: u32,
}

impl RouteMetrics {
    /// `cfg` for a connection that goes by this route.
    pub fn apply(&self, cfg: &mut Config) {
        if self.advmss != 0 {
            cfg.mss = cfg.mss.min(self.advmss.min(u16::MAX as u32) as u16);
        }
        if self.mtu != 0 {
            cfg.path_mtu = self.mtu;
        }
        if self.initcwnd != 0 {
            cfg.init_cwnd = self.initcwnd;
        }
    }
}

/// `icsk_mtup`, `icsk_pmtu_cookie` and `mss_cache`.
#[derive(Clone, Debug, Default)]
pub(super) struct Mtup {
    enabled: bool,
    search_high: u32,
    search_low: u32,
    /// The MTU of the probe in flight: 0 while none is.
    probe_size: u32,
    probe_end: Seq,
    /// The route MTU the MSS was last worked out for.
    cookie: u32,
    /// The MTU the route the segments take says now.
    dst_mtu: u32,
    /// A route changed since: taken with the next segment that goes
    /// (`__sk_dst_check` in `ip_queue_xmit`).
    next_mtu: Option<u32>,
    /// The MSS (0 until the connection is made).
    pub(super) mss_cache: u16,
    /// The length of the probe being made.
    pub(super) probe_len: Option<usize>,
}

/// What [`Conn::mtu_probe_out`] did.
pub(super) enum Probe {
    /// No probe: new data goes as ever.
    None,
    /// A probe is due and waits for room: nothing new goes now.
    Wait,
    Sent(Out),
}

impl Conn {
    fn mtup_on(&self) -> bool {
        self.cfg.path_mtu != 0
    }

    fn ts_len(&self) -> u32 {
        if self.ts_ok {
            TS_LEN as u32
        } else {
            0
        }
    }

    /// `__tcp_mtu_to_mss`: the MSS of a way that carries `pmtu`, before
    /// the timestamps.
    fn mtu_to_mss(&self, pmtu: u32) -> u32 {
        let mut clamp = self.peer_mss as u32;
        if self.cfg.user_mss != 0 {
            clamp = clamp.min(self.cfg.user_mss as u32);
        }
        let mss = pmtu.saturating_sub(self.cfg.net_header + 20).min(clamp);
        mss.max(48)
    }

    /// `tcp_mss_to_mtu`, of a segment of `mss` bytes of data.
    fn mss_to_mtu(&self, mss: u32) -> u32 {
        mss + self.ts_len() + 20 + self.cfg.net_header
    }

    /// `tcp_sync_mss`.
    fn sync_mss(&mut self, pmtu: u32) {
        let m = &mut self.mtup;
        if m.search_high > pmtu {
            m.search_high = pmtu;
        }
        let mut mss = self.mtu_to_mss(pmtu);
        self.mtup.cookie = pmtu;
        if self.mtup.enabled {
            mss = mss.min(self.mtu_to_mss(self.mtup.search_low));
        }
        self.mtup.mss_cache = mss.min(u16::MAX as u32) as u16;
    }

    /// The connection is made: its MSS is the route's, and probing starts
    /// (`tcp_sync_mss` then `tcp_mtup_init`, in `tcp_v4_syn_recv_sock` and
    /// `tcp_init_transfer`). An active open probed since its SYN
    /// (`tcp_connect_init`), so its MSS starts no larger than the search's
    /// floor; a passive one's child only starts now.
    pub(super) fn mtup_made(&mut self, active: bool) {
        if !self.mtup_on() {
            return;
        }
        self.mtup.dst_mtu = self.mtup.next_mtu.take().unwrap_or(self.cfg.path_mtu);
        if active {
            self.mtup_init();
        }
        self.sync_mss(self.mtup.dst_mtu);
        self.mtup_init();
    }

    /// `tcp_mtup_init`.
    fn mtup_init(&mut self) {
        let mut clamp = self.peer_mss as u32;
        if self.cfg.user_mss != 0 {
            clamp = clamp.min(self.cfg.user_mss as u32);
        }
        let header = 20 + self.cfg.net_header;
        self.mtup.enabled = self.cfg.mtu_probing > 1;
        self.mtup.search_high = clamp + header;
        self.mtup.search_low = self.mss_to_mtu(self.cfg.base_mss);
        self.mtup.probe_size = 0;
    }

    /// The route to the peer says its way carries `mtu` now: segments
    /// after the next take it.
    pub fn set_route_mtu(&mut self, mtu: u32) {
        if self.mtup_on() && mtu != 0 {
            self.mtup.next_mtu = Some(mtu);
        }
    }

    /// A segment went: by the route there is now.
    pub(super) fn mtup_sent(&mut self) {
        if let Some(mtu) = self.mtup.next_mtu.take() {
            self.mtup.dst_mtu = mtu;
        }
    }

    /// `tcp_current_mss`: before what goes, the MSS of the route the
    /// connection has.
    pub(super) fn mtup_refresh(&mut self) {
        if self.mtup_on() && self.mtup.mss_cache != 0 && self.mtup.dst_mtu != self.mtup.cookie {
            self.sync_mss(self.mtup.dst_mtu);
        }
    }

    /// The route MTU for `tcp_info`: `None` for a connection without one.
    pub(super) fn mtup_pmtu(&self) -> Option<u32> {
        (self.mtup_on() && self.mtup.cookie != 0).then_some(self.mtup.cookie)
    }

    /// `tcp_mtu_probe`: a segment of the size between what is known to
    /// arrive and what might, when enough is waiting to go after it.
    pub(super) fn mtu_probe_out(&mut self, now: Instant) -> Probe {
        let m = &self.mtup;
        if !self.mtup_on()
            || !m.enabled
            || m.probe_size != 0
            || m.mss_cache == 0
            || self.book.ca != Ca::Open
            || self.cwnd < 11
            || !self.rx_sacks.is_empty()
            || self.rx_dsack.is_some()
            || self.snd_nxt != self.snd_max
        {
            return Probe::None;
        }
        let ts = self.ts_len() as i64;
        let (high, low) = (m.search_high as i64, m.search_low as i64);
        let mss = self.send_mss() as i64;
        let probe = self.mtu_to_mss(((high + low) >> 1) as u32) as i64 - ts;
        let needed = probe + (self.book.reordering as i64 + 1) * mss;
        let interval = high - low;
        if probe > self.mtu_to_mss(high.max(0) as u32) as i64 - ts
            || interval < self.cfg.probe_threshold as i64
        {
            return Probe::None;
        }
        let base = self.data_start();
        let off = (self.snd_nxt - base) as usize;
        let unsent = self.tx.len().saturating_sub(off) as i64;
        if unsent < needed || (self.snd_wnd as i64) < needed {
            return Probe::None;
        }
        // `tcp_can_coalesce_send_queue_head`: a record's end is not
        // crossed.
        if !self.eor_at.is_empty() && (self.to_eor() as i64) < probe {
            return Probe::None;
        }
        if (self.snd_nxt + needed as u32).after(self.wnd_end()) {
            return Probe::Wait;
        }
        let in_flight = self.book.in_flight();
        if in_flight + 2 > self.cwnd {
            return if in_flight == 0 {
                Probe::None
            } else {
                Probe::Wait
            };
        }
        self.mtup.probe_len = Some(probe as usize);
        let out = self.new_data_out(now, false, false);
        self.mtup.probe_len = None;
        let Some(out) = out else {
            return Probe::None;
        };
        self.cwnd -= 1;
        self.mtup.probe_size = self.mss_to_mtu(out.len() as u32);
        self.mtup.probe_end = out.seq + out.len() as u32;
        Probe::Sent(out)
    }

    /// `snd_una` is `ack` now: the probe arrived (`tcp_mtup_probe_success`).
    pub(super) fn mtup_acked(&mut self, ack: Seq) {
        if self.mtup.probe_size == 0 || self.mtup.probe_end.after(ack) {
            return;
        }
        let mss = self.mss_to_mtu(self.send_mss()) as u64;
        let cwnd = self.cwnd as u64 * mss / self.mtup.probe_size as u64;
        self.cwnd = (cwnd as u32).max(1);
        self.ssthresh = self.current_ssthresh();
        self.mtup.search_low = self.mtup.probe_size;
        self.mtup.probe_size = 0;
        self.sync_mss(self.mtup.cookie);
    }

    /// A retransmission timeout with the probe in flight: it is no news
    /// of the way, and the next probe may go.
    pub(super) fn mtup_timed_out(&mut self) {
        self.mtup.probe_size = 0;
    }

    /// `tcp_current_ssthresh`.
    fn current_ssthresh(&self) -> u32 {
        if matches!(self.book.ca, Ca::Cwr | Ca::Recovery) {
            self.ssthresh
        } else {
            self.ssthresh.max((self.cwnd >> 1) + (self.cwnd >> 2))
        }
    }
}
