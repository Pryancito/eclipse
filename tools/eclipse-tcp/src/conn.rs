//! One connection: RFC 9293's state machine, with Linux's choices where
//! the RFCs leave one.
//!
//! The owner gives it what arrives ([`Conn::input`]) and what the
//! program writes ([`Conn::send`]), asks it for what to send
//! ([`Conn::output`]) until it has nothing, and wakes it when
//! [`Conn::poll_at`] says. It says what happened in [`Event`]s.
//!
//! What follows Linux and where:
//! - the options of a SYN and a SYN-ACK and their order (`tcp_syn_options`,
//!   `tcp_synack_options`, written by `wire`);
//! - the window scale from the largest receive buffer
//!   (`tcp_select_initial_window`), the first window of 65535 at most;
//! - the retransmission timer: 1 s to start, 200 ms at least, srtt plus
//!   rttvar as `tcp_set_rto` has it, doubled at each timeout, 120 s at
//!   most; SYNs retried `tcp_syn_retries` times;
//! - ACKs: at once while in quick-ACK mode (the first segments of a
//!   connection, `tcp_incr_quickack`), for every second full segment,
//!   and otherwise after the delayed-ACK timer (40 ms to 200 ms);
//! - Nagle's rule as `tcp_nagle_check` has it; an initial congestion
//!   window of ten segments; CUBIC (or Reno) as `crate::cc` has it;
//! - SACK both ways, losses found by RACK (or by duplicate ACKs from a
//!   peer without SACK), proportional rate reduction in recovery, the
//!   tail loss probe and the RTO's `tcp_enter_loss` (`sender`);
//! - GSO packets as large as `tcp_tso_autosize` makes them, each saying
//!   PSH.

use alloc::collections::{BTreeMap, VecDeque};
use alloc::vec::Vec;

use crate::seq::Seq;
use crate::time::{Duration, Instant};
use crate::wire::{Options, Segment, ACK, FIN, PSH, RST, SYN};
use chrono::{Chrono, Chronos};

mod chrono;
mod ecn;
mod fastopen;
mod lowat;
mod mtup;
mod pacing;
mod pmtu;
mod probe;
mod rxsack;
mod sender;
mod sndbuf;
mod urgent;
pub use fastopen::SynAck;
pub use mtup::RouteMetrics;
use sender::{Book, Flags, Timer};

use crate::cc::{Algo, Cc, CubicParams};

/// `TCP_TIMEOUT_INIT`.
pub const RTO_INIT: Duration = Duration::from_secs(1);
/// `TCP_RTO_MIN`.
pub const RTO_MIN: Duration = Duration::from_millis(200);
/// `TCP_RTO_MAX`.
pub const RTO_MAX: Duration = Duration::from_secs(120);
/// `TCP_DELACK_MIN` and `TCP_DELACK_MAX`.
pub const DELACK_MIN: Duration = Duration::from_millis(40);
pub const DELACK_MAX: Duration = Duration::from_millis(200);
/// `TCP_TIMEWAIT_LEN`.
pub const TIME_WAIT: Duration = Duration::from_secs(60);
/// `TCP_MAX_QUICKACKS`.
const QUICKACKS_MAX: u32 = 16;
/// The MSS a peer that says none is taken to have (`TCP_MSS_DEFAULT`).
const MSS_DEFAULT: u16 = 536;
/// The bytes of the timestamp option in a segment that is not a SYN.
const TS_LEN: u16 = 12;

/// The settings a connection is made with: the machine's, as
/// `/proc/sys/net/ipv4` has them, and the socket's.
#[derive(Clone, Debug)]
pub struct Config {
    /// Ours: the route's MTU less the IP and TCP headers.
    pub mss: u16,
    pub timestamps: bool,
    pub sack: bool,
    pub window_scaling: bool,
    /// `tcp_rmem`: least, default, most.
    pub rmem: [u32; 3],
    /// `tcp_wmem`.
    pub wmem: [u32; 3],
    pub syn_retries: u32,
    pub synack_retries: u32,
    /// `tcp_retries2`: retransmissions of data before giving up.
    pub retries2: u32,
    /// `TCP_INIT_CWND`, in segments.
    pub init_cwnd: u32,
    /// `TCP_NODELAY`.
    pub nodelay: bool,
    /// The most the receive buffer holds for the peer: the window opens
    /// up to it.
    pub rcv_space: u32,
    /// What timestamps of this connection start from (Linux makes it up
    /// per connection, `secure_tcp_ts_off`).
    pub ts_offset: u32,
    /// `tcp_congestion_control`, and CUBIC's parameters.
    pub cc: Algo,
    pub cubic: CubicParams,
    /// `tcp_early_retrans` 3 or 4: tail loss probes.
    pub tlp: bool,
    /// `tcp_dsack`.
    pub dsack: bool,
    /// `tcp_reordering`.
    pub reordering: u32,
    /// `tcp_min_tso_segs`.
    pub min_tso_segs: u32,
    /// `tcp_slow_start_after_idle`: a window idle for longer than an RTO
    /// starts again from the initial one, halved for each RTO idle.
    pub slow_start_after_idle: bool,
    /// `tcp_ecn`: 1 asks for ECN and agrees to it, 2 only agrees, 0
    /// neither.
    pub ecn: u8,
    /// `tcp_notsent_lowat`: `u32::MAX` for none.
    pub notsent_lowat: u32,
    /// The MTU the route to the peer says (`ip route ... mtu`): 0 for a
    /// route that says none, whose connections keep [`mss`](Self::mss).
    pub path_mtu: u32,
    /// The IP header's bytes: 20, or 40 for IPv6.
    pub net_header: u32,
    /// `tcp_mtu_probing`, `tcp_base_mss`, `tcp_probe_threshold`.
    pub mtu_probing: u8,
    pub base_mss: u32,
    pub probe_threshold: u32,
    /// `TCP_MAXSEG`: 0 for none.
    pub user_mss: u16,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            mss: 1460,
            timestamps: true,
            sack: true,
            window_scaling: true,
            rmem: [4096, 131072, 6291456],
            wmem: [4096, 16384, 4194304],
            syn_retries: 6,
            synack_retries: 5,
            retries2: 15,
            init_cwnd: 10,
            nodelay: false,
            rcv_space: 256 * 1024,
            ts_offset: 0,
            cc: Algo::Cubic,
            cubic: CubicParams::default(),
            tlp: true,
            dsack: true,
            reordering: 3,
            min_tso_segs: 2,
            notsent_lowat: u32::MAX,
            slow_start_after_idle: true,
            ecn: 2,
            path_mtu: 0,
            net_header: 20,
            mtu_probing: 0,
            base_mss: 1024,
            probe_threshold: 8,
            user_mss: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Closed,
    SynSent,
    SynReceived,
    Established,
    FinWait1,
    FinWait2,
    CloseWait,
    Closing,
    LastAck,
    TimeWait,
}

/// What a call made happen, for the owner to tell the program.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// The handshake is done.
    Connected,
    /// The peer refused the connection (a RST to our SYN).
    Refused,
    /// The peer reset the connection.
    Reset,
    /// Nobody answered, as many times as we asked.
    TimedOut,
    /// Bytes arrived to be read ([`Conn::recv`]).
    Readable,
    /// The peer acknowledged this many bytes of what was sent: room for
    /// more.
    Acked(u32),
    /// The peer will send no more.
    Eof,
    /// The connection is over and can be forgotten.
    Closed,
}

/// A segment to send: the header's fields and options, and its bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Out {
    pub seq: Seq,
    pub ack: Seq,
    pub flags: u16,
    pub window: u16,
    pub options: Options,
    pub payload: Vec<u8>,
    /// Of a connection that sends by reference
    /// ([`set_payload_by_reference`](Conn::set_payload_by_reference)):
    /// where in what was written the payload is, `payload` left empty.
    /// Good until the connection is next told anything.
    pub data: Option<(usize, usize)>,
    /// The ECN field of its IP header ([`ecn::ECT0`] or not ECT).
    pub ecn: u8,
}

impl Out {
    /// The bytes of data it carries.
    pub fn len(&self) -> usize {
        self.data.map_or(self.payload.len(), |(_, n)| n)
    }

    /// As a [`Segment`] between these ports.
    pub fn segment(&self, src_port: u16, dst_port: u16) -> Segment<'_> {
        Segment {
            src_port,
            dst_port,
            seq: self.seq,
            ack: self.ack,
            flags: self.flags,
            window: self.window,
            urgent: 0,
            options: self.options.clone(),
            payload: &self.payload,
        }
    }
}

/// The round-trip estimate, as `tcp_rtt_estimator` keeps it (in
/// microseconds, srtt times 8 and mdev times 4 as there).
#[derive(Clone, Debug, Default)]
struct Rtt {
    /// The least sample, in microseconds (`tcp_min_rtt`, never aged here).
    min: u64,
    srtt8: u64,
    mdev4: u64,
    mdev_max4: u64,
    rttvar4: u64,
}

impl Rtt {
    fn sample(&mut self, m: Duration) {
        let mut m = m.micros().max(1);
        if self.min == 0 || m < self.min {
            self.min = m;
        }
        if self.srtt8 != 0 {
            // `tcp_rtt_estimator`.
            let srtt = self.srtt8 as i64;
            let mut mi = m as i64 - (srtt >> 3);
            self.srtt8 = (srtt + mi) as u64;
            if mi < 0 {
                mi = -mi;
                mi -= (self.mdev4 >> 2) as i64;
                if mi > 0 {
                    mi >>= 3;
                }
            } else {
                mi -= (self.mdev4 >> 2) as i64;
            }
            self.mdev4 = (self.mdev4 as i64 + mi).max(0) as u64;
            if self.mdev4 > self.mdev_max4 {
                self.mdev_max4 = self.mdev4;
                if self.mdev_max4 > self.rttvar4 {
                    self.rttvar4 = self.mdev_max4;
                }
            }
        } else {
            self.srtt8 = m << 3;
            self.mdev4 = m << 1;
            m = self.mdev4.max(RTO_MIN.micros());
            self.mdev_max4 = m;
            self.rttvar4 = m;
        }
    }

    /// `__tcp_set_rto`: srtt plus rttvar, rttvar never under the least.
    fn rto(&self) -> Duration {
        if self.srtt8 == 0 {
            return RTO_INIT;
        }
        let rto = (self.srtt8 >> 3) + self.rttvar4.max(RTO_MIN.micros());
        Duration(rto).min(RTO_MAX)
    }
}

pub struct Conn {
    cfg: Config,
    state: State,
    // What we send.
    iss: Seq,
    snd_una: Seq,
    snd_nxt: Seq,
    /// The furthest sent, which a timeout sends again up to.
    snd_max: Seq,
    snd_wnd: u32,
    /// The largest window the peer offered (`max_window`).
    max_window: u32,
    /// Where the last skb of what was written begins (the write queue's
    /// tail, `tcp_write_queue_tail`).
    tail_at: Seq,
    /// `TCP_NOTSENT_LOWAT`, when the socket has its own.
    lowat: Option<u32>,
    snd_wl1: Seq,
    snd_wl2: Seq,
    snd_wscale: u8,
    /// What the program wrote that the peer has not acknowledged, from
    /// `snd_una` (the SYN's place not counted).
    tx: VecDeque<u8>,
    /// Where each write of the program ended: a segment that ends there
    /// says PSH (`tcp_mark_push`, kept by the second part of a split).
    push_at: VecDeque<Seq>,
    /// `pushed_seq`: the end of the last write marked to push.
    pushed_seq: Seq,
    /// Where a send with `MSG_EOR` ended: no segment goes past one
    /// (`TCP_SKB_CB(skb)->eor`, so nothing is added to its skb).
    eor_at: VecDeque<Seq>,
    /// `TCP_CORK`: a segment shorter than the MSS waits for more.
    cork: bool,
    /// The program closed the socket (`RCV_SHUTDOWN` of `tcp_close`):
    /// new data is answered with a reset.
    orphan: bool,
    /// `MSG_MORE` of the sends under way: as the cork, and no PSH.
    more: bool,
    /// An ACK came: what is pending goes with the socket's own Nagle,
    /// not the `MSG_MORE` of the write (`tcp_data_snd_check`).
    acked_push: bool,
    /// The peer's last urgent byte, and a mark not said yet.
    urg_seq: Option<Seq>,
    urg_said: Option<u32>,
    /// What a push takes out whatever the cork (`TCP_NAGLE_PUSH`): the
    /// bytes written before it.
    push_through: Option<Seq>,
    /// The program will write no more: a FIN goes after `tx`.
    fin_queued: bool,
    /// The program wrote since the last output.
    entailed: bool,
    /// `tcp_info`'s chronographs.
    chronos: Chronos,
    peer_mss: u16,
    /// The MSS the way carries, as ICMP said ([`Conn::path_mss`]).
    pmtu_mss: u16,
    cwnd: u32,
    ssthresh: u32,
    /// The end of the last short segment sent (Minshall's Nagle, as
    /// `tcp_minshall_check`).
    snd_sml: Seq,
    // What we receive.
    irs: Seq,
    rcv_nxt: Seq,
    rcv_wscale: u8,
    /// What the program can still take (the owner says it).
    rcv_space: u32,
    /// How far the window may open yet: it starts small and grows with
    /// the segments that arrive (`tcp_grow_window`).
    rcv_ssthresh: u32,
    /// The right edge last advertised: never moved back.
    rcv_adv: Seq,
    rx: VecDeque<u8>,
    /// Segments that arrived past `rcv_nxt`, by where they start.
    ooo: BTreeMap<u32, Vec<u8>>,
    fin_received: bool,
    // Options agreed.
    ts_ok: bool,
    sack_ok: bool,
    ws_ok: bool,
    ts_recent: u32,
    // Timers.
    rtt: Rtt,
    rto: Duration,
    /// When the retransmission timer goes off.
    rto_at: Option<Instant>,
    backoff: u32,
    retries: u32,
    /// `TCP_USER_TIMEOUT`.
    user_timeout: Option<Duration>,
    /// Probes sent (or tried) with nothing answered, and since when
    /// (`icsk_probes_out`, `icsk_probes_tstamp`).
    probes_out: u32,
    probes_stamp: Option<Instant>,
    /// The device drops all it is given ([`set_device_drops`]).
    dev_drops: bool,
    /// The device paces what is sent (`sk_pacing_status`).
    pacing: bool,
    /// `tcp_wstamp_ns`: when the next segment may leave, if paced.
    wstamp: Instant,
    /// A send waits for [`wstamp`](Self::wstamp) (`pacing_timer`).
    pace_at: Option<Instant>,
    /// The next segment may join the GSO packet being made.
    run_open: bool,
    /// `sk_sndbuf`, and whether `SO_SNDBUF` set it (`SOCK_SNDBUF_LOCK`).
    sndbuf: u32,
    sndbuf_locked: bool,
    sndbuf_floor: u32,
    /// `SOCK_NOSPACE`: a write found no room.
    nospace: bool,
    /// An ACK took bytes off the queues: [`check_space`] after sending.
    space_check: bool,
    /// The segment timed for an RTT sample when there are no timestamps:
    /// its end, and when it was sent.
    timed: Option<(Seq, Instant)>,
    /// ACKs owed, and when the delayed one is due.
    ack_now: bool,
    /// [`set_payload_by_reference`](Self::set_payload_by_reference).
    by_ref: bool,
    delack_at: Option<Instant>,
    ato: Duration,
    quickacks: u32,
    /// Full segments received since the last ACK.
    unacked_segs: u32,
    /// The receive MSS as `tcp_measure_rcv_mss` guesses it.
    rcv_mss: u16,
    /// The GSO segment size of the segment being taken in, when it is a
    /// GRO packet ([`input_gro`](Self::input_gro)); 0 otherwise.
    rx_gso: u16,
    pingpong: bool,
    /// When data last arrived (`icsk_ack.lrcvtime`).
    lrcvtime: Option<Instant>,
    /// `rcv_nxt` as the last ACK we sent said it.
    last_ack_sent: Seq,
    last_sent: Instant,
    time_wait_at: Option<Instant>,
    events: Vec<Event>,
    stats: Stats,
    /// A SYN-ACK's options: the peer's SYN asked for them.
    syn_opts: Options,
    /// A RST to send, then nothing more.
    rst: Option<Out>,
    /// What was sent and is not acknowledged, and the recovery state.
    book: Book,
    cc: Cc,
    /// The loss probe is to go at the next output.
    probe_pending: bool,
    /// The RTO's retransmission of the head is to go.
    head_due: bool,
    /// A zero-window probe is to go.
    probe0_due: bool,
    /// When data last went (`lsndtime`).
    lsndtime: Instant,
    /// The SACK blocks said to the peer, newest first, and a D-SACK.
    rx_sacks: Vec<(Seq, Seq)>,
    /// The route's MTU, and probing for a larger one ([`mtup`]).
    mtup: mtup::Mtup,
    rx_dsack: Option<(Seq, Seq)>,
    ecn: ecn::Ecn,
    /// Fast Open, of either side ([`fastopen`]).
    fo: fastopen::Fo,
}

impl Conn {
    fn new(cfg: Config, iss: Seq, now: Instant) -> Conn {
        let rcv_wscale = if cfg.window_scaling {
            initial_wscale(cfg.rmem[2])
        } else {
            0
        };
        let space = initial_window(&cfg);
        let rcv_space = cfg.rcv_space.max(space);
        // `tcp_select_initial_window`: the first window is what 16 bits
        // say at most, and grows from there (`tcp_grow_window`).
        let rcv_ssthresh = space.min(u16::MAX as u32);
        Conn {
            iss,
            snd_una: iss,
            snd_nxt: iss,
            snd_max: iss,
            snd_wnd: 0,
            max_window: 0,
            tail_at: iss,
            lowat: None,
            snd_wl1: Seq(0),
            snd_wl2: Seq(0),
            snd_wscale: 0,
            tx: VecDeque::new(),
            push_at: VecDeque::new(),
            pushed_seq: iss,
            eor_at: VecDeque::new(),
            cork: false,
            orphan: false,
            more: false,
            push_through: None,
            fin_queued: false,
            entailed: false,
            chronos: Chronos::default(),
            peer_mss: MSS_DEFAULT,
            pmtu_mss: u16::MAX,
            cwnd: cfg.init_cwnd,
            ssthresh: u32::MAX,
            snd_sml: iss,
            irs: Seq(0),
            rcv_nxt: Seq(0),
            rcv_wscale,
            rcv_space,
            rcv_ssthresh,
            rcv_adv: Seq(0),
            rx: VecDeque::new(),
            ooo: BTreeMap::new(),
            fin_received: false,
            ts_ok: false,
            sack_ok: false,
            ws_ok: false,
            ts_recent: 0,
            rtt: Rtt::default(),
            rto: RTO_INIT,
            rto_at: None,
            backoff: 0,
            retries: 0,
            user_timeout: None,
            probes_out: 0,
            probes_stamp: None,
            dev_drops: false,
            pacing: false,
            wstamp: Instant::from_millis(0),
            pace_at: None,
            acked_push: false,
            urg_seq: None,
            urg_said: None,
            run_open: false,
            sndbuf: cfg.wmem[1],
            sndbuf_locked: false,
            sndbuf_floor: 0,
            nospace: false,
            space_check: false,
            timed: None,
            ack_now: false,
            by_ref: false,
            delack_at: None,
            ato: DELACK_MIN,
            quickacks: QUICKACKS_MAX,
            unacked_segs: 0,
            rcv_mss: MSS_DEFAULT.min(cfg.mss),
            rx_gso: 0,
            pingpong: false,
            lrcvtime: None,
            last_ack_sent: Seq(0),
            last_sent: now,
            time_wait_at: None,
            events: Vec::new(),
            stats: Stats::default(),
            syn_opts: Options::default(),
            rst: None,
            fo: fastopen::Fo::default(),
            state: State::Closed,
            book: {
                let mut b = Book::new(iss);
                b.reordering = cfg.reordering.max(1);
                b
            },
            cc: {
                let mut c = Cc::new(cfg.cc, cfg.cubic);
                c.init(iss, now);
                c
            },
            probe_pending: false,
            head_due: false,
            probe0_due: false,
            lsndtime: now,
            rx_sacks: Vec::new(),
            mtup: Default::default(),
            rx_dsack: None,
            ecn: ecn::Ecn::default(),
            cfg,
        }
    }

    /// An active open: the SYN goes at the next [`output`](Self::output).
    pub fn connect(cfg: Config, iss: Seq, now: Instant) -> Conn {
        let mut c = Conn::new(cfg, iss, now);
        c.state = State::SynSent;
        c.syn_opts = c.our_syn_options(None, now);
        c
    }

    /// A passive open, from the SYN that arrived on a listener: the
    /// SYN-ACK goes at the next [`output`](Self::output).
    pub fn accept(cfg: Config, iss: Seq, syn: &Segment, now: Instant) -> Conn {
        let mut c = Conn::new(cfg, iss, now);
        c.state = State::SynReceived;
        c.take_syn(syn);
        c.ecn_syn_in(syn);
        c.syn_opts = c.our_syn_options(Some(&syn.options), now);
        c
    }

    pub fn state(&self) -> State {
        self.state
    }

    /// What happened since the last call, oldest first.
    pub fn take_events(&mut self) -> Vec<Event> {
        core::mem::take(&mut self.events)
    }

    /// The MSS segments go out with: the peer's and ours, less the
    /// timestamps when they go in every segment (`tcp_current_mss`).
    pub fn send_mss(&self) -> u32 {
        let mss = match self.mtup.mss_cache {
            0 => self.peer_mss.min(self.cfg.mss),
            cache => cache,
        }
        .min(self.pmtu_mss);
        let opts = if self.ts_ok { TS_LEN } else { 0 };
        mss.saturating_sub(opts).max(1) as u32
    }

    /// The bytes the program wrote that are not acknowledged yet.
    pub fn send_queue(&self) -> usize {
        self.tx.len()
    }

    /// The bytes that arrived and were not read.
    pub fn recv_queue(&self) -> usize {
        self.rx.len()
    }

    /// Take what the program writes, as much as `room` says it may hold
    /// (the owner keeps the socket's buffer). Answers what was taken.
    pub fn send(&mut self, bytes: &[u8]) -> usize {
        if self.fin_queued || !self.may_send() {
            return 0;
        }
        self.note_written(bytes.len() as u32);
        self.tx.extend(bytes);
        self.acked_push = false;
        // `tcp_skb_entail` asks whether the window was idle: at the next
        // output, which has the time.
        self.entailed |= !bytes.is_empty();
        // `tcp_push`: a send with `MSG_MORE` is not marked to push.
        if !bytes.is_empty() && !self.more {
            let end = self.data_start() + self.tx.len() as u32;
            self.push_at.push_back(end);
            self.pushed_seq = end;
        }
        bytes.len()
    }

    /// Where the first byte of `tx` goes: after the SYN.
    /// Of the bytes written and not acknowledged, how many were sent.
    pub fn sent_ahead(&self) -> usize {
        let start = self.data_start();
        if self.snd_max.after(start) {
            ((self.snd_max - start) as usize).min(self.tx.len())
        } else {
            0
        }
    }

    fn data_start(&self) -> Seq {
        self.snd_una + (self.snd_una == self.iss) as u32
    }

    /// `MSG_EOR`: what was written so far ends a record, which no later
    /// write joins in a segment.
    pub fn mark_eor(&mut self) {
        if self.tx.is_empty() {
            return;
        }
        let end = self.data_start() + self.tx.len() as u32;
        if self.eor_at.back() != Some(&end) {
            self.eor_at.push_back(end);
        }
    }

    /// How much of the unsent may go in a segment that starts at
    /// `snd_nxt` before the end of a record.
    fn to_eor(&self) -> usize {
        self.eor_at
            .iter()
            .find(|&&b| b.after(self.snd_nxt))
            .map_or(usize::MAX, |&b| (b - self.snd_nxt) as usize)
    }

    /// Whether a segment of data that ends at `end` says PSH.
    fn pushes(&self, end: Seq) -> bool {
        self.push_at.contains(&end)
    }

    /// Everything there is to send at `now`, as [`output`](Self::output)
    /// gives it, with PSH where Linux says it: a run of segments that
    /// Linux would have sent as one GSO packet says it on its last
    /// (`__tcp_transmit_skb` sets it on every GSO packet), so that whoever
    /// sees the run as one packet sees what Linux's says.
    pub fn output_all(&mut self, now: Instant) -> Vec<Out> {
        let mut outs: Vec<Out> = Vec::new();
        self.output_each(now, |_, o| outs.push(o.clone()));
        outs
    }

    /// Whether `next` goes in the same GSO packet as `held`, which a
    /// run of `run` segments and `bytes` bytes ends.
    fn joins(held: &Out, next: &Out, mss: usize, run: usize, cap: usize, bytes: usize) -> bool {
        held.len() != 0
            && held.len() == mss
            && next.len() != 0
            && next.seq == held.seq + held.len() as u32
            && held.flags & (FIN | RST | SYN) == 0
            && bytes + next.len() <= 65535
            && run < cap
    }

    /// [`output_all`](Self::output_all), each segment given to `f` as it
    /// is made (with the connection, for [`payload_of`](Self::payload_of))
    /// instead of all of them in a vector: one segment held back to know
    /// whether it ends a run, which gets the PSH. A run is as long as
    /// Linux's GSO packet would be ([`gso_cap_at`](Self::gso_cap_at)).
    pub fn output_each(&mut self, now: Instant, mut f: impl FnMut(&Conn, &Out)) {
        self.mtup_refresh();
        let mss = self.send_mss() as usize;
        let mut pending: Option<Out> = None;
        let (mut run, mut bytes, mut made, mut cap) = (0usize, 0usize, 0usize, 1usize);
        let mut held_fresh = false;
        loop {
            // What the cap of a run that begins with the next segment is:
            // worked out only when one does.
            let before = (self.book.in_flight(), self.book.packets_out());
            let max_before = self.snd_max;
            // A segment that may go in the GSO packet of the one held is
            // not paced apart from it: Linux paces packets.
            self.run_open = pending.as_ref().is_some_and(|h| {
                held_fresh
                    && h.len() == mss
                    && h.flags & (FIN | RST | SYN) == 0
                    && run < cap
                    && bytes + mss <= 65535
            });
            let out = self.output(now);
            self.run_open = false;
            let Some(out) = out else { break };
            self.mtup_sent();
            // Only new data goes in GSO packets that say PSH: a segment
            // sent again says what it said (`tcp_retransmit_skb`).
            let fresh = !out.seq.before(max_before);
            made += 1;
            match pending.take() {
                Some(mut held) => {
                    if fresh && held_fresh && Self::joins(&held, &out, mss, run, cap, bytes) {
                        run += 1;
                        bytes += out.len();
                    } else {
                        if run > 1 {
                            held.flags |= PSH;
                            self.book.mark_run(held.seq, run);
                        }
                        run = 1;
                        bytes = out.len();
                        cap = self.gso_cap_at(before.0, before.1);
                    }
                    f(self, &held);
                }
                None => {
                    run = 1;
                    bytes = out.len();
                    cap = self.gso_cap_at(before.0, before.1);
                }
            }
            pending = Some(out);
            held_fresh = fresh;
            if made > 4096 {
                break;
            }
        }
        if let Some(mut held) = pending {
            if run > 1 {
                held.flags |= PSH;
                self.book.mark_run(held.seq, run);
            }
            f(self, &held);
        }
        if core::mem::take(&mut self.space_check) {
            self.check_space(now);
        }
        self.acked_push = false;
    }

    /// Whether the program may still write.
    pub fn may_send(&self) -> bool {
        matches!(
            self.state,
            State::SynSent | State::SynReceived | State::Established | State::CloseWait
        ) && !self.fin_queued
    }

    /// Read up to `buf.len()` bytes that arrived.
    pub fn recv(&mut self, buf: &mut [u8]) -> usize {
        let n = buf.len().min(self.rx.len());
        let (front, back) = self.rx.as_slices();
        let a = n.min(front.len());
        buf[..a].copy_from_slice(&front[..a]);
        buf[a..n].copy_from_slice(&back[..n - a]);
        self.rx.drain(..n);
        self.cleanup_rbuf();
        n
    }

    /// Segments of data carry where their bytes are in what was written
    /// ([`Out::data`], read with [`payload_of`](Self::payload_of))
    /// instead of a copy of them.
    pub fn set_payload_by_reference(&mut self, on: bool) {
        self.by_ref = on;
    }

    /// The bytes of `out`'s data, in at most two pieces.
    pub fn payload_of<'a>(&'a self, out: &'a Out) -> (&'a [u8], &'a [u8]) {
        let Some((off, len)) = out.data else {
            return (&out.payload, &[]);
        };
        let (front, back) = self.tx.as_slices();
        let end = off + len;
        if end <= front.len() {
            (&front[off..end], &[])
        } else if off >= front.len() {
            (&back[off - front.len()..end - front.len()], &[])
        } else {
            (&front[off..], &back[..end - front.len()])
        }
    }

    fn payload(&self, off: usize, len: usize) -> (Vec<u8>, Option<(usize, usize)>) {
        if self.by_ref && len > 0 {
            (Vec::new(), Some((off, len)))
        } else {
            (copy_out(&self.tx, off, len), None)
        }
    }

    /// Read up to `max` bytes that arrived onto the end of `out`.
    pub fn recv_append(&mut self, out: &mut Vec<u8>, max: usize) -> usize {
        let n = max.min(self.rx.len());
        let (front, back) = self.rx.as_slices();
        let a = n.min(front.len());
        out.extend_from_slice(&front[..a]);
        out.extend_from_slice(&back[..n - a]);
        self.rx.drain(..n);
        self.cleanup_rbuf();
        n
    }

    /// Take everything that arrived.
    pub fn recv_all(&mut self) -> Vec<u8> {
        let mut all = Vec::with_capacity(self.rx.len());
        let (front, back) = self.rx.as_slices();
        all.extend_from_slice(front);
        all.extend_from_slice(back);
        self.rx.clear();
        self.cleanup_rbuf();
        all
    }

    /// `tcp_cleanup_rbuf`: once the program read, a window that can now
    /// be twice what the peer was last told (and at least two segments)
    /// is said at once. Without it a sender that filled the window waits
    /// for its persist timer.
    fn cleanup_rbuf(&mut self) {
        if !matches!(
            self.state,
            State::Established | State::FinWait1 | State::FinWait2
        ) {
            return;
        }
        let told = if self.rcv_nxt.after(self.rcv_adv) {
            0
        } else {
            self.rcv_adv - self.rcv_nxt
        };
        // `__tcp_select_window`: no more than the field can say.
        let most = 65535u32 << self.rcv_wscale;
        let now = self.window_now().min(most);
        let mss = self.rcv_mss as u32;
        if now >= 2 * mss && now >= 2 * told {
            self.ack_now = true;
        }
    }

    /// How much more the program can take, which the window says. A
    /// window that opens by a lot is said at once (`tcp_cleanup_rbuf`).
    pub fn set_rcv_space(&mut self, space: u32) {
        let most = 65535u32 << self.rcv_wscale;
        let before = self.window_now().min(most);
        self.rcv_space = space;
        let after = self.window_now().min(most);
        let mss = self.rcv_mss as u32;
        if self.state == State::Established && after >= 2 * mss && after >= 2 * before.max(1) {
            self.ack_now = true;
        }
    }

    /// `TCP_NODELAY`: short segments go at once, Nagle or not.
    pub fn set_nodelay(&mut self, on: bool) {
        self.cfg.nodelay = on;
        // `TCP_NAGLE_PUSH`: what waits goes now, corked or not.
        if on {
            self.push_now();
        }
    }

    /// `TCP_SYNCNT`: how often the SYN goes again.
    pub fn set_syn_retries(&mut self, n: u32) {
        self.cfg.syn_retries = n;
    }

    /// `TCP_CORK`: on, a segment shorter than the MSS waits for more;
    /// off, what waited goes (`tcp_push_pending_frames`).
    pub fn set_cork(&mut self, on: bool) {
        self.cork = on;
        if !on && self.cfg.nodelay {
            self.push_now();
        }
    }

    /// `MSG_MORE` of the sends that follow, until one without it.
    pub fn set_more(&mut self, on: bool) {
        self.more = on;
    }

    /// Everything written so far goes, short segments too.
    fn push_now(&mut self) {
        if !self.tx.is_empty() {
            self.push_through = Some(self.data_start() + self.tx.len() as u32);
        }
    }

    /// The program closed the socket, not only its sending side
    /// (`tcp_close`): the FIN goes, and data that still arrives resets.
    pub fn close_orphan(&mut self) {
        self.orphan = true;
        self.close();
    }

    /// The program closed its end: a FIN goes once what it wrote has.
    pub fn close(&mut self) {
        match self.state {
            State::SynSent | State::Closed => {
                self.state = State::Closed;
                self.events.push(Event::Closed);
            }
            State::SynReceived | State::Established => {
                self.fin_queued = true;
                self.state = State::FinWait1;
            }
            State::CloseWait => {
                self.fin_queued = true;
                self.state = State::LastAck;
            }
            _ => {}
        }
    }

    /// Give up on the connection without a word to the peer (`tcp_done`):
    /// what an ICMP error does to a Fast Open child not yet acknowledged.
    pub fn done(&mut self) {
        if self.state != State::Closed {
            self.state = State::Closed;
            self.events.push(Event::Closed);
        }
    }

    /// Reset the connection (`SO_LINGER` 0, or a close with unread bytes
    /// as `tcp_close` has it).
    pub fn abort(&mut self, now: Instant) {
        if matches!(
            self.state,
            State::SynReceived
                | State::Established
                | State::FinWait1
                | State::FinWait2
                | State::CloseWait
        ) {
            // `tcp_send_active_reset` goes through `tcp_transmit_skb`: with
            // the connection's timestamps (`reset_tsval.pkt`).
            let mut options = Options::default();
            if self.ts_ok {
                options.timestamp = Some((self.tsval(now), self.ts_recent));
            }
            self.rst = Some(Out {
                seq: self.snd_nxt,
                ack: self.rcv_nxt,
                flags: RST | ACK,
                window: 0,
                options,
                payload: Vec::new(),
                data: None,
                ecn: 0,
            });
        }
        self.state = State::Closed;
        self.events.push(Event::Closed);
    }

    fn our_syn_options(&self, theirs: Option<&Options>, now: Instant) -> Options {
        // A SYN-ACK says only what the SYN asked for (`tcp_synack_options`).
        let ts = self.cfg.timestamps && theirs.map_or(true, |o| o.timestamp.is_some());
        let sack = self.cfg.sack && theirs.map_or(true, |o| o.sack_perm);
        let ws = self.cfg.window_scaling && theirs.map_or(true, |o| o.wscale.is_some());
        Options {
            mss: Some(self.cfg.mss),
            wscale: ws.then_some(self.rcv_wscale),
            sack_perm: sack,
            timestamp: ts.then(|| {
                (
                    self.tsval(now),
                    theirs.and_then(|o| o.timestamp).map_or(0, |t| t.0),
                )
            }),
            ..Options::default()
        }
    }

    fn tsval(&self, now: Instant) -> u32 {
        (now.millis() as u32).wrapping_add(self.cfg.ts_offset)
    }

    /// The peer's SYN: its sequence and what it offered.
    fn take_syn(&mut self, syn: &Segment) {
        self.irs = syn.seq;
        self.rcv_nxt = syn.seq + 1;
        self.peer_mss = syn.options.mss.unwrap_or(MSS_DEFAULT).max(88);
        self.rcv_mss = self
            .rcv_mss
            .min(self.peer_mss)
            .max(MSS_DEFAULT.min(self.peer_mss));
        self.ts_ok = self.cfg.timestamps && syn.options.timestamp.is_some();
        if let Some((v, _)) = syn.options.timestamp {
            self.ts_recent = v;
        }
        self.sack_ok = self.cfg.sack && syn.options.sack_perm;
        self.ws_ok = self.cfg.window_scaling && syn.options.wscale.is_some();
        if self.ws_ok {
            self.snd_wscale = syn.options.wscale.unwrap_or(0);
        } else {
            self.rcv_wscale = 0;
        }
        // The window of a SYN is never scaled.
        self.snd_wnd = syn.window as u32;
        self.saw_window();
        self.snd_wl1 = syn.seq;
    }

    /// When [`poll`](Self::poll) is next due, if ever.
    pub fn poll_at(&self) -> Option<Instant> {
        [self.rto_at, self.delack_at, self.time_wait_at, self.pace_at]
            .into_iter()
            .flatten()
            .min()
    }

    /// Run the timers that are due at `now`.
    pub fn poll(&mut self, now: Instant) {
        if self.pace_at.is_some_and(|t| t <= now) {
            self.pace_at = None;
        }
        if self.time_wait_at.is_some_and(|t| t <= now) {
            self.time_wait_at = None;
            self.state = State::Closed;
            self.events.push(Event::Closed);
            return;
        }
        if self.delack_at.is_some_and(|t| t <= now) {
            self.delack_at = None;
            self.ack_now = true;
            // `tcp_delack_timer_handler`: a timer that had to fire leaves
            // ping-pong mode and lengthens the next wait.
            if self.pingpong {
                self.pingpong = false;
                self.ato = DELACK_MIN;
            } else {
                self.ato = (self.ato + self.ato).min(self.rto.min(DELACK_MAX));
            }
        }
        if self.rto_at.is_some_and(|t| t <= now) {
            self.rto_at = None;
            match self.book.timer {
                Timer::Rto => self.on_timeout(now),
                Timer::Reo => self.rack_reo_timeout(now),
                Timer::Tlp => self.loss_probe_due(now),
            }
        }
    }

    fn on_timeout(&mut self, now: Instant) {
        let open = matches!(
            self.state,
            State::Established
                | State::CloseWait
                | State::FinWait1
                | State::Closing
                | State::LastAck
        );
        if open && self.book.skbs.is_empty() && (self.send_queue() > 0 || self.fin_queued) {
            // Nothing in flight: the window is shut, or the device took
            // nothing; a probe asks (`tcp_probe_timer`).
            self.probe_timer(now);
            return;
        }
        let limit = match self.state {
            State::SynSent => self.cfg.syn_retries,
            State::SynReceived => self.cfg.synack_retries,
            _ => self.cfg.retries2,
        };
        if self.retries >= limit {
            self.state = State::Closed;
            self.events.push(Event::TimedOut);
            self.events.push(Event::Closed);
            return;
        }
        self.retries += 1;
        self.timed = None;
        if matches!(self.state, State::SynSent | State::SynReceived) && self.snd_una == self.iss {
            // The SYN (or SYN-ACK) again.
            self.stats.total_rto += 1;
            self.backoff += 1;
            self.snd_nxt = self.snd_una;
            return;
        }
        if self.book.skbs.is_empty() {
            return;
        }
        // `tcp_retransmit_timer`.
        self.stats.total_rto += 1;
        self.mtup_timed_out();
        self.enter_loss(now);
        self.backoff += 1;
        self.arm_rto(now);
    }

    fn arm_rto(&mut self, now: Instant) {
        self.book.timer = Timer::Rto;
        self.rto_at = Some(now + self.backed_off_rto());
    }

    /// A GRO packet of segments of `gso` bytes (the `gso_size` the card
    /// said; 0 for an ordinary segment) arrived at `now`: taken in as one
    /// segment, whose MSS is the size of the ones it joined.
    pub fn input_gro(&mut self, seg: &Segment, gso: u16, now: Instant) {
        self.rx_gso = gso;
        self.input(seg, now);
        self.rx_gso = 0;
    }

    /// A segment for this connection arrived at `now`.
    pub fn input(&mut self, seg: &Segment, now: Instant) {
        let (nxt, una) = (self.rcv_nxt, self.snd_una);
        self.stats.segs_in += 1;
        if !seg.payload.is_empty() {
            self.stats.data_segs_in += 1;
            self.stats.last_data_recv = now;
            self.lrcvtime = Some(now);
        }
        if seg.has(ACK) {
            self.stats.last_ack_recv = now;
        }
        let opening = self.state == State::SynSent;
        self.input_state(seg, now);
        if self.rcv_nxt.after(nxt) && self.state != State::SynReceived && nxt != Seq(0) {
            self.stats.bytes_received += (self.rcv_nxt - nxt) as u64;
        }
        if self.snd_una.after(una) {
            let acked = (self.snd_una - una) as u64;
            self.stats.bytes_acked += acked;
            // `tcp_clean_rtx_queue`: nothing left in flight.
            if self.book.skbs.is_empty() {
                self.chrono_stop(Chrono::Busy, now);
            }
            // The SYN is one, with its data or not: `tcp_rcv_fastopen_synack`
            // takes back the second that SYN-data counts as.
            self.stats.delivered += if opening {
                1
            } else {
                acked.div_ceil(self.send_mss() as u64).max(1) as u32
            };
        }
    }

    fn input_state(&mut self, seg: &Segment, now: Instant) {
        match self.state {
            State::Closed => {}
            State::SynSent => self.input_syn_sent(seg, now),
            _ => self.input_synchronized(seg, now),
        }
    }

    fn input_syn_sent(&mut self, seg: &Segment, now: Instant) {
        if seg.has(ACK) && (!seg.ack.after(self.iss) || seg.ack.after(self.snd_max)) {
            if !seg.has(RST) {
                self.send_rst_for(seg);
            }
            return;
        }
        // `tcp_rcv_synsent_state_process`: an echo of a time we never
        // said is a reset (RFC 7323 section 4.3).
        if let (true, Some((_, ecr)), Some(stamp)) =
            (seg.has(ACK), seg.options.timestamp, self.fo.retrans_stamp)
        {
            let now_ts = self.tsval(now);
            if ecr != 0 && ecr.wrapping_sub(stamp) > now_ts.wrapping_sub(stamp) {
                if !seg.has(RST) {
                    self.send_rst_for(seg);
                }
                return;
            }
        }
        let retried = self.retries > 0;
        if seg.has(RST) {
            if seg.has(ACK) {
                self.state = State::Closed;
                self.events.push(Event::Refused);
                self.events.push(Event::Closed);
            }
            return;
        }
        if !seg.has(SYN) {
            return;
        }
        self.take_syn(seg);
        if seg.has(ACK) {
            // `tcp_rcv_synsent_state_process`: `lrcvtime` starts with the
            // SYN-ACK, which `tcpi_last_data_recv` counts from.
            self.stats.last_data_recv = now;
            self.ecn_synack_in(seg);
            // What the SYN carried and the peer took.
            let took = ((seg.ack - self.iss) as usize)
                .saturating_sub(1)
                .min(self.tx.len());
            if took > 0 {
                self.tx.drain(..took);
                while self.push_at.front().is_some_and(|&p| !p.after(seg.ack)) {
                    self.push_at.pop_front();
                }
                self.events.push(Event::Acked(took as u32));
            }
            self.snd_una = seg.ack;
            // The data of a SYN sent again without it (`synack-data.pkt`)
            // can be taken all the same: it was sent.
            if self.snd_una.after(self.snd_nxt) {
                self.snd_nxt = self.snd_una;
            }
            self.rto_at = None;
            self.backoff = 0;
            self.retries = 0;
            if let Some((_, sent)) = self.timed.take() {
                self.syn_rtt(now - sent);
            } else if let Some((_, ecr)) = seg.options.timestamp.filter(|_| self.ts_ok) {
                self.sample_ts(ecr, now);
            }
            self.state = State::Established;
            self.mtup_made(true);
            self.sndbuf_expand();
            self.snd_wl2 = seg.ack;
            // `tcp_finish_connect` takes the SYN-ACK as the last that
            // arrived. A writer that waited for the connection
            // (`sk_write_pending`: data queued past what the SYN took)
            // puts the connection in quick-ACK mode, which starts the ACK
            // timeout: the data that then goes at once is an answer, and
            // the connection interactive. Without one the timeout is not
            // started until data arrives, and nothing is an answer yet.
            let ever_sent = ((self.snd_max - self.iss) as usize).saturating_sub(1);
            let pending = core::mem::take(&mut self.fo.write_pending);
            let unsent = self.tx.len() > ever_sent.saturating_sub(took);
            if pending || unsent {
                self.lrcvtime = Some(now);
            }
            self.lsndtime = now;
            self.fastopen_synack(seg, retried);
            self.events.push(Event::Connected);
            // `tcp_rcv_synsent_state_process`: the third packet of the
            // handshake goes at once, but for a writer that waits: its
            // data takes the ACK, which waits for it as long as the
            // longest delayed ACK. One whose data all went in the SYN has
            // none to take it (`blocking-sendto.pkt`), and the kernel says
            // it waits only when it has more (`cookie-less-sendto.pkt`).
            if pending || unsent {
                self.delack_at = Some(now + DELACK_MAX);
            } else {
                self.ack_now = true;
            }
            self.after_data(seg, now);
        } else {
            // A simultaneous open.
            self.state = State::SynReceived;
            self.snd_nxt = self.iss;
            self.syn_opts = self.our_syn_options(Some(&seg.options), now);
        }
    }

    fn sample_ts(&mut self, ecr: u32, now: Instant) {
        let sent = ecr.wrapping_sub(self.cfg.ts_offset);
        let ms = (now.millis() as u32).wrapping_sub(sent);
        if ms < 0x8000_0000 {
            self.rtt
                .sample(Duration::from_millis(ms as u64).max(Duration::from_micros(1)));
            self.rto = self.rtt.rto();
        }
    }

    /// Whether `seg` is in the window (RFC 9293 section 3.10.7.4).
    fn acceptable(&self, seg: &Segment) -> bool {
        let wnd = self.rcv_wnd();
        let len = seg.seq_len();
        let start = seg.seq;
        let end = seg.seq + len.saturating_sub(1);
        let lo = self.rcv_nxt;
        let hi = self.rcv_nxt + wnd.max(1);
        // A FIN with no bytes where the window starts needs no room: a
        // closed window takes it (`tcp_sequence`, `tcp_data_queue`: "accept
        // bare FIN packets"), or the end waits for the peer's backed-off
        // retransmission while the reader is slow.
        let bare_fin = seg.has(FIN) && !seg.has(SYN) && seg.payload.is_empty();
        match (len, wnd) {
            (0, 0) => start == lo,
            (0, _) => start.within(lo, hi),
            (1, 0) if bare_fin => start == lo,
            (_, 0) => false,
            _ => start.within(lo, hi) || end.within(lo, hi),
        }
    }

    fn input_synchronized(&mut self, seg: &Segment, now: Instant) {
        // PAWS (RFC 7323 section 5): an old timestamp is a duplicate.
        if self.ts_ok && !seg.has(RST) {
            if let Some((v, _)) = seg.options.timestamp {
                if (v.wrapping_sub(self.ts_recent) as i32) < 0 && !seg.has(SYN) {
                    self.ack_now = true;
                    return;
                }
            }
        }
        // `tcp_validate_incoming`: of a simultaneous open, the peer's
        // SYN-ACK of all we sent is taken as the ACK that ends the
        // handshake, its SYN D-SACKed as a duplicate.
        if self.state == State::SynReceived
            && seg.has(SYN)
            && seg.has(ACK)
            && !seg.has(RST)
            && seg.seq + 1 == self.rcv_nxt
            && seg.ack == self.snd_max
            && seg.ack.after(self.snd_una)
        {
            self.dsack_set(seg.seq, seg.seq + 1);
            let mut ack_only = seg.clone();
            ack_only.flags &= !SYN;
            ack_only.seq = self.rcv_nxt;
            ack_only.payload = &[];
            self.input_synchronized(&ack_only, now);
            self.ack_now = true;
            return;
        }
        if !self.acceptable(seg) {
            if !seg.has(RST) {
                // RFC 9293: an unacceptable segment is answered with an
                // ACK, and dropped; what came again is D-SACKed
                // (`tcp_send_dupack`).
                self.ack_now = true;
                let end = seg.seq + seg.seq_len();
                if seg.seq_len() > 0 && seg.seq.before(self.rcv_nxt) {
                    self.dsack_set(seg.seq, end.min(self.rcv_nxt));
                }
            }
            return;
        }
        if seg.has(RST) {
            // RFC 5961 section 3.2: only an exact RST resets; another in
            // the window gets a challenge ACK.
            if seg.seq == self.rcv_nxt {
                let was = self.state;
                self.state = State::Closed;
                self.events
                    .push(if was == State::SynReceived && !self.fo.child {
                        Event::Refused
                    } else {
                        Event::Reset
                    });
                self.events.push(Event::Closed);
            } else {
                self.ack_now = true;
            }
            return;
        }
        if seg.has(SYN) {
            // RFC 5961 section 4.2: a SYN in a synchronized state gets a
            // challenge ACK.
            if self.state == State::SynReceived && seg.seq + 1 == self.rcv_nxt {
                // The SYN again: the SYN-ACK goes again.
                self.snd_nxt = self.iss;
                return;
            }
            self.ack_now = true;
            return;
        }
        if !seg.has(ACK) {
            return;
        }
        // `tcp_ack`: an ACK of what was never sent drops the segment, its
        // timestamp, data and FIN with it (`TCP_ACK_UNSENT_DATA`).
        if self.state != State::SynReceived && seg.ack.after(self.snd_max) {
            return;
        }
        if let Some((v, _)) = seg.options.timestamp.filter(|_| self.ts_ok) {
            if !seg.seq.after(self.rcv_nxt) {
                self.ts_recent = v;
            }
        }
        if self.state == State::SynReceived {
            if !seg.ack.after(self.snd_una) || seg.ack.after(self.snd_max) {
                self.send_rst_for(seg);
                return;
            }
            self.state = State::Established;
            self.mtup_made(false);
            self.sndbuf_expand();
            // `tcp_rcv_state_process`: the time of the last send starts
            // with the connection.
            self.lsndtime = now;
            self.snd_wnd = (seg.window as u32) << self.snd_wscale;
            self.saw_window();
            self.snd_wl1 = seg.seq;
            self.snd_wl2 = seg.ack;
            self.events.push(Event::Connected);
        }
        self.take_ack(seg, now);
        if self.state == State::Closed {
            return;
        }
        self.after_data(seg, now);
    }

    /// The ACK of `seg`: what it acknowledges, the window it opens, and
    /// what that does to the state.
    fn take_ack(&mut self, seg: &Segment, now: Instant) {
        let ack = seg.ack;
        if ack.after(self.snd_max) {
            // An ACK of what was never sent: acknowledged, and dropped.
            self.ack_now = true;
            return;
        }
        let prior_una = self.snd_una;
        let mut flag = Flags {
            data: !seg.payload.is_empty(),
            ..Flags::default()
        };
        if ack.before(prior_una) {
            self.ack_sender(seg, prior_una, flag, now);
            return;
        }
        // `tcp_ack_update_window`.
        let wnd = (seg.window as u32) << self.snd_wscale;
        if ack.after(self.snd_una)
            || seg.seq.after(self.snd_wl1)
            || (seg.seq == self.snd_wl1 && (wnd > self.snd_wnd || wnd == 0))
        {
            flag.win_update = true;
            if wnd != self.snd_wnd {
                self.snd_wnd = wnd;
                self.saw_window();
                // A window that opens after a long wait is a window idle.
                self.idle_restart_check(now);
            }
            self.snd_wl1 = seg.seq;
            self.snd_wl2 = ack;
        }
        if ack.after(self.snd_una) {
            flag.una_advanced = true;
            let mut acked = ack - self.snd_una;
            // The SYN's place.
            if self.snd_una == self.iss {
                acked -= 1;
                flag.syn_acked = true;
                if let Some((end, sent)) = self.timed {
                    if !end.after(ack) && self.retries == 0 {
                        self.timed = None;
                        self.syn_rtt(now - sent);
                    }
                }
            }
            let fin_acked = self.fin_queued && ack == self.fin_seq() + 1;
            let data = (acked as usize).min(self.tx.len());
            self.tx.drain(..data);
            self.snd_una = ack;
            while self.eor_at.front().is_some_and(|&p| !p.after(ack)) {
                self.eor_at.pop_front();
            }
            while self.push_at.front().is_some_and(|&p| !p.after(ack)) {
                self.push_at.pop_front();
            }
            if self.snd_nxt.before(ack) {
                self.snd_nxt = ack;
            }
            self.retries = 0;
            self.probe0_due = false;
            self.probes_answered();
            if data > 0 {
                self.events.push(Event::Acked(data as u32));
            }
            self.ack_sender(seg, prior_una, flag, now);
            if self.book.skbs.is_empty() && self.snd_una == self.snd_max {
                self.backoff = 0;
                self.rto_at = None;
                self.book.timer = Timer::Rto;
            } else if self.rto_at.is_none() {
                self.rearm_rto(now);
            }
            if fin_acked {
                match self.state {
                    State::FinWait1 => self.state = State::FinWait2,
                    State::Closing => self.enter_time_wait(now),
                    State::LastAck => {
                        self.state = State::Closed;
                        self.events.push(Event::Closed);
                    }
                    _ => {}
                }
            }
        } else if self.snd_max.after(self.snd_una) || !self.book.skbs.is_empty() {
            self.ack_sender(seg, prior_una, flag, now);
        }
    }

    /// The round trip of the handshake (`tcp_synack_rtt_meas`).
    fn syn_rtt(&mut self, d: Duration) {
        self.rtt.sample(d);
        self.rto = self.rtt.rto();
        let us = d.micros().max(1);
        if self.book.min_rtt_us == 0 || us < self.book.min_rtt_us {
            self.book.min_rtt_us = us;
        }
    }

    /// The bytes and the FIN of `seg`, once its ACK was taken.
    fn after_data(&mut self, seg: &Segment, now: Instant) {
        // `tcp_rcv_state_process`, FIN-WAIT: new data for a socket the
        // program closed is aborted on (`TCPAbortOnData`) with a reset.
        if self.orphan
            && matches!(self.state, State::FinWait1 | State::FinWait2)
            && !seg.payload.is_empty()
            && (seg.seq + seg.payload.len() as u32).after(self.rcv_nxt)
        {
            self.send_rst_for(seg);
            self.state = State::Closed;
            self.events.push(Event::Reset);
            self.events.push(Event::Closed);
            return;
        }
        if !matches!(
            self.state,
            State::Established | State::FinWait1 | State::FinWait2
        ) {
            // CLOSE-WAIT and later take no more data.
            if seg.seq_len() > seg.has(SYN) as u32 {
                self.ack_now = true;
            }
            return;
        }
        self.urgent_in(seg);
        let mut payload = seg.payload;
        let mut seq = seg.seq;
        if seg.has(SYN) {
            seq = seq + 1;
        }
        if !payload.is_empty() {
            self.ecn_data_in(seg);
        }
        if !payload.is_empty() {
            // What was already had is cut off the front.
            if seq.before(self.rcv_nxt) {
                let had = (seq + payload.len() as u32).min(self.rcv_nxt);
                self.dsack_set(seq, had);
                let skip = (self.rcv_nxt - seq) as usize;
                if skip >= payload.len() {
                    payload = &[];
                } else {
                    payload = &payload[skip..];
                }
                seq = self.rcv_nxt;
            }
            let wnd = self.rcv_wnd() as usize;
            if payload.len() > wnd {
                payload = &payload[..wnd];
            }
        }
        // Where the FIN is, if the segment has one.
        let fin_at = seg
            .has(FIN)
            .then(|| seg.seq + seg.has(SYN) as u32 + seg.payload.len() as u32);
        if seq == self.rcv_nxt {
            if !payload.is_empty() {
                let holes = !self.ooo.is_empty();
                self.measure_rcv_mss(payload.len());
                self.rx.extend(payload);
                self.rcv_nxt = self.rcv_nxt + payload.len() as u32;
                // What waited behind it.
                while let Some((&at, _)) = self.ooo.iter().next() {
                    let at = Seq(at);
                    if at.after(self.rcv_nxt) {
                        break;
                    }
                    let bytes = self.ooo.remove(&at.0).unwrap_or_default();
                    let skip = (self.rcv_nxt - at) as usize;
                    if skip < bytes.len() {
                        self.rx.extend(&bytes[skip..]);
                        self.rcv_nxt = self.rcv_nxt + (bytes.len() - skip) as u32;
                    }
                }
                self.sack_remove();
                self.events.push(Event::Readable);
                self.data_arrived(payload.len(), now);
                if holes {
                    // RFC 5681 4.2: a filled hole is acknowledged at once.
                    self.ack_now = true;
                }
            }
            if fin_at == Some(self.rcv_nxt) && !self.fin_received {
                self.fin_received = true;
                self.rcv_nxt = self.rcv_nxt + 1;
                self.ack_now = true;
                self.events.push(Event::Eof);
                match self.state {
                    State::Established => self.state = State::CloseWait,
                    State::FinWait1 => {
                        // Our FIN not acknowledged yet.
                        self.state = State::Closing;
                    }
                    State::FinWait2 => self.enter_time_wait(now),
                    _ => {}
                }
            }
        } else if seq.after(self.rcv_nxt) && !payload.is_empty() {
            // Out of order: kept, and a duplicate ACK at once (RFC 5681).
            let end = seq + payload.len() as u32;
            let had = self.ooo.iter().any(|(&at, b)| {
                let at = Seq(at);
                !at.after(seq) && !(at + b.len() as u32).before(end)
            });
            if had {
                self.dsack_set(seq, end);
            } else {
                let longer = self
                    .ooo
                    .get(&seq.0)
                    .map_or(true, |b| b.len() < payload.len());
                if longer {
                    self.ooo.insert(seq.0, payload.to_vec());
                }
            }
            self.sack_new_ofo(seq, end);
            self.ack_now = true;
        } else if seg.seq_len() > 0 {
            // All of it had already arrived: an ACK says so.
            if !payload.is_empty() {
                self.dsack_set(seg.seq, seg.seq + seg.payload.len() as u32);
            }
            self.ack_now = true;
        }
    }

    /// `tcp_measure_rcv_mss`.
    fn measure_rcv_mss(&mut self, len: usize) {
        // `skb_shinfo(skb)->gso_size ?: skb->len`.
        let len = match self.rx_gso {
            0 => len.min(u16::MAX as usize) as u16,
            gso => gso,
        };
        if len >= self.rcv_mss {
            self.rcv_mss = len.min(self.cfg.mss.max(len));
        }
    }

    /// Data arrived in order: an ACK now, or later (`__tcp_ack_snd_check`).
    fn data_arrived(&mut self, len: usize, now: Instant) {
        // `tcp_grow_window`: a segment of some size opens the window by
        // two of them, up to the buffer.
        if len >= 128 {
            let grow = 2 * self.rcv_mss as u32;
            self.rcv_ssthresh = (self.rcv_ssthresh + grow).min(self.rcv_space);
        }
        self.unacked_segs += 1;
        let full = self.rx_since_ack_full();
        if self.quickacks > 0 && !self.pingpong {
            self.quickacks -= 1;
            self.ack_now = true;
        } else if full || !self.ooo.is_empty() {
            self.ack_now = true;
        } else if self.delack_at.is_none() {
            self.delack_at = Some(now + self.ato);
        }
    }

    /// More than one full segment arrived since the last ACK.
    fn rx_since_ack_full(&self) -> bool {
        self.rcv_nxt - self.last_ack_sent > self.rcv_mss as u32
    }

    fn enter_time_wait(&mut self, now: Instant) {
        self.state = State::TimeWait;
        self.rto_at = None;
        self.time_wait_at = Some(now + TIME_WAIT);
    }

    /// Where our FIN goes: after every byte the program wrote.
    fn fin_seq(&self) -> Seq {
        self.snd_una + self.tx.len() as u32 + (self.snd_una == self.iss) as u32
    }

    /// The window as it would be said now, before scaling.
    fn window_now(&self) -> u32 {
        self.rcv_space
            .saturating_sub(self.rx.len() as u32)
            .min(self.rcv_ssthresh)
    }

    /// `RCV.WND`: what the peer may send from `rcv_nxt` on, which is the
    /// right edge it was last told (`tcp_receive_window`) when that is
    /// further than the room there is now. The field said rounded up to
    /// the scale, and an edge is never taken back, so the edge can be a
    /// little past the room: the bytes sent up to it are taken, as Linux
    /// takes them, not dropped to be sent again.
    fn rcv_wnd(&self) -> u32 {
        let told = if self.rcv_adv.after(self.rcv_nxt) {
            self.rcv_adv - self.rcv_nxt
        } else {
            0
        };
        told.max(self.window_now())
    }

    /// The window field of a segment sent now: never shrinking the right
    /// edge already said (`tcp_select_window`).
    fn window_field(&mut self, syn: bool) -> u16 {
        if syn {
            return self.window_now().min(65535) as u16;
        }
        let mut wnd = self.window_now();
        let shift = self.rcv_wscale as u32;
        let free = self.rcv_space.saturating_sub(self.rx.len() as u32);
        if shift > 0 && free >= self.rcv_space / 2 {
            // `__tcp_select_window`: enough that the scale does not take
            // it away, rounded up.
            wnd = wnd.next_multiple_of(1 << shift);
        }
        let edge = self.rcv_nxt + wnd;
        if self.rcv_adv.after(edge) {
            wnd = self.rcv_adv - self.rcv_nxt;
        }
        // Rounded down to what the scale can say.
        let field = (wnd >> shift).min(65535);
        self.rcv_adv = self.rcv_adv.max(self.rcv_nxt + (field << shift));
        field as u16
    }

    fn send_rst_for(&mut self, seg: &Segment) {
        self.rst = Some(rst_for(seg).0);
    }

    /// The next segment to send at `now`, if any. Call until `None`.
    pub fn output(&mut self, now: Instant) -> Option<Out> {
        let max = self.snd_max;
        if core::mem::take(&mut self.entailed) {
            self.idle_restart_check(now);
        }
        let out = self.output_inner(now)?;
        let st = &mut self.stats;
        st.segs_out += 1;
        let len = out.len() as u64;
        if len > 0 {
            st.data_segs_out += 1;
            st.last_data_sent = now;
            // What is sent again is what starts before the furthest sent.
            if out.seq.before(max) {
                let again = ((max - out.seq) as u64).min(len);
                st.bytes_retrans += again;
                st.total_retrans += 1;
                st.bytes_sent += len - again;
            } else {
                st.bytes_sent += len;
            }
            let segs = st.data_segs_out;
            self.paced_send(len, segs, now);
        }
        Some(out)
    }

    fn output_inner(&mut self, now: Instant) -> Option<Out> {
        if let Some(rst) = self.rst.take() {
            return Some(rst);
        }
        match self.state {
            State::Closed => return None,
            State::SynSent | State::SynReceived if self.snd_nxt == self.iss => {
                return Some(self.syn_out(now));
            }
            _ => {}
        }
        if let Some(out) = self.data_out(now) {
            return Some(out);
        }
        if self.ack_now {
            return Some(self.ack_out(now, self.snd_nxt, 0, Vec::new()));
        }
        None
    }

    fn syn_out(&mut self, now: Instant) -> Out {
        let synack = self.state == State::SynReceived;
        let mut options = self.syn_opts.clone();
        if let Some((_, ecr)) = options.timestamp {
            options.timestamp = Some((self.tsval(now), if synack { self.ts_recent } else { ecr }));
            if !synack && self.fo.retrans_stamp.is_none() {
                self.fo.retrans_stamp = Some(self.tsval(now));
            }
        }
        // The Fast Open cookie goes in the first only, and so do the
        // bytes of a SYN with data: one sent again is a plain SYN (the
        // `fastopen_req` is gone by then), and so is a SYN-ACK.
        self.syn_opts.fastopen = None;
        let data = core::mem::take(&mut self.fo.syn_len);
        let window = self.window_field(true);
        self.snd_nxt = self.iss + 1 + data as u32;
        if self.snd_max.before(self.snd_nxt) {
            self.snd_max = self.snd_nxt;
        }
        if let Some(last) = self.book.skbs.back() {
            // A Fast Open child's data stays where it went.
            self.snd_nxt = self.snd_nxt.max(last.end);
        }
        if self.backoff == 0 && self.timed.is_none() {
            self.timed = Some((self.iss + 1, now));
        }
        self.arm_rto(now);
        self.last_sent = now;
        if synack {
            self.rcv_adv = self.rcv_nxt + window as u32;
            self.last_ack_sent = self.rcv_nxt;
        }
        let (payload, data) = self.payload(0, data);
        let ecn_flags = self.ecn_syn_flags(synack);
        Out {
            seq: self.iss,
            ack: if synack { self.rcv_nxt } else { Seq(0) },
            flags: (if synack { SYN | ACK } else { SYN }) | ecn_flags,
            window,
            options,
            payload,
            data,
            ecn: 0,
        }
    }

    fn ack_out(&mut self, now: Instant, seq: Seq, flags: u16, payload: Vec<u8>) -> Out {
        let mut options = Options::default();
        if self.ts_ok {
            options.timestamp = Some((self.tsval(now), self.ts_recent));
        }
        options.sack = self.sack_blocks();
        let window = self.window_field(false);
        self.ack_now = false;
        self.delack_at = None;
        self.unacked_segs = 0;
        self.last_ack_sent = self.rcv_nxt;
        self.last_sent = now;
        let mut out = Out {
            seq,
            ack: self.rcv_nxt,
            flags: flags | ACK,
            window,
            options,
            payload,
            data: None,
            ecn: 0,
        };
        self.ecn_out(&mut out, false);
        out
    }

    /// The next segment of data (or the FIN): a lost one again, else a
    /// new one, as much as the windows and Nagle allow.
    fn data_out(&mut self, now: Instant) -> Option<Out> {
        // A Fast Open child sends before the handshake is done, once its
        // SYN-ACK went (`tcp_passive_fastopen`).
        let child = self.state == State::SynReceived && self.fo.child && self.snd_nxt != self.iss;
        if !child
            && !matches!(
                self.state,
                State::Established
                    | State::CloseWait
                    | State::FinWait1
                    | State::Closing
                    | State::LastAck
            )
        {
            return None;
        }
        if self.dev_drops {
            // Nothing the device takes: what would go waits for the
            // probe timer.
            self.check_probe_timer(now);
            return None;
        }
        if self.pacing_check(now) {
            return self.probe0_out(now);
        }
        if let Some(out) = self.retransmit_out(now) {
            return Some(out);
        }
        if self.probe_pending {
            if let Some(out) = self.loss_probe_out(now) {
                return Some(out);
            }
        }
        match self.mtu_probe_out(now) {
            mtup::Probe::Sent(out) => return Some(out),
            mtup::Probe::Wait => return self.probe0_out(now),
            mtup::Probe::None => {}
        }
        if let Some(out) = self.new_data_out(now, false, false) {
            return Some(out);
        }
        self.probe0_out(now)
    }

    /// The zero window probe, when due.
    fn probe0_out(&mut self, now: Instant) -> Option<Out> {
        if !self.probe0_due {
            return None;
        }
        self.probe0_due = false;
        // `tcp_write_wakeup`: what of the next segment the window
        // takes, else (`tcp_xmit_probe_skb`) an old sequence, which
        // the peer answers with its window.
        if let Some(out) = self.new_data_out(now, true, true) {
            return Some(out);
        }
        Some(self.ack_out(now, self.snd_una - 1, 0, Vec::new()))
    }

    /// The next segment of new data (or the FIN). A `probe` goes
    /// whatever the congestion window and Nagle say, and a `partial` one
    /// with what of a segment the peer's window takes.
    fn new_data_out(&mut self, now: Instant, probe: bool, partial: bool) -> Option<Out> {
        let mss = self.send_mss();
        // Where in `tx` the next byte to send is.
        let base = self.data_start();
        let off = if self.snd_nxt.before(base) {
            0
        } else {
            (self.snd_nxt - base) as usize
        };
        let unsent = self.tx.len().saturating_sub(off);
        let fin_due = self.fin_queued && self.snd_nxt == self.fin_seq();
        if unsent == 0 && !fin_due {
            self.chrono_stop(Chrono::RwndLimited, now);
            return None;
        }
        // `tcp_add_write_queue_tail`: data to send keeps it busy.
        self.chrono_start(Chrono::Busy, now);
        // `tcp_cwnd_test`: not strict about the window for the final FIN.
        let lone_fin = unsent == 0;
        if !probe && !lone_fin && self.book.in_flight() >= self.cwnd {
            self.book.is_cwnd_limited = true;
            self.chrono_stop(Chrono::RwndLimited, now);
            return None;
        }
        let wnd_end = self.wnd_end();
        let room = if wnd_end.after(self.snd_nxt) {
            (wnd_end - self.snd_nxt) as usize
        } else {
            0
        };
        let mut len = unsent.min(self.mtup.probe_len.unwrap_or(mss as usize));
        if !self.eor_at.is_empty() {
            len = len.min(self.to_eor());
        }
        // The data of a SYN the peer did not take goes again as it was.
        let resent_syn_data = match self.fo.resend_to {
            Some(end) if self.snd_nxt.before(end) => {
                len = len.min((end - self.snd_nxt) as usize);
                true
            }
            Some(_) => {
                self.fo.resend_to = None;
                false
            }
            None => false,
        };
        if len > room {
            // `tcp_snd_wnd_test`: a segment goes whole into the window or
            // waits; a probe takes what fits.
            if !partial || room == 0 {
                self.chrono_start(Chrono::RwndLimited, now);
                if self.book.skbs.is_empty() && self.rto_at.is_none() {
                    // Nothing in flight to bring an ACK: the persist
                    // timer (`tcp_check_probe_timer`).
                    self.arm_rto(now);
                }
                return None;
            }
            len = room;
        }
        self.chrono_stop(Chrono::RwndLimited, now);
        let in_flight = self.snd_nxt - self.snd_una;
        // `TCP_NAGLE_CORK` (`TCP_CORK`, `MSG_MORE`): a short segment
        // waits for more, unless pushed or the FIN follows it.
        // (Only a short segment asks: a full one goes whatever.)
        let short = !probe && len < mss as usize && len == unsent && !self.fin_queued;
        let pushed = short
            && self
                .push_through
                .is_some_and(|p| !p.before(self.snd_nxt + len as u32));
        if short && (self.cork || (self.more && !self.acked_push)) && !pushed {
            // Held with nothing in flight: the probe timer lets it go
            // (`tcp_push` -> `tcp_check_probe_timer`, `tcp_write_wakeup`).
            self.check_probe_timer(now);
            return None;
        }
        // Nagle (`tcp_nagle_check` with Minshall's rule): a short
        // segment waits while another short one is unacknowledged, unless
        // it is the last before the FIN or NODELAY.
        if short
            && !self.cfg.nodelay
            && !pushed
            && in_flight > 0
            && self.snd_sml.after(self.snd_una)
        {
            return None;
        }
        let (payload, data) = self.payload(off, len);
        let seq = self.snd_nxt;
        let last = len == unsent;
        let mut flags = 0;
        // Its skb's PSH, on the segment that ends it.
        let syn_data_end = resent_syn_data && self.fo.resend_to == Some(seq + len as u32);
        // `tcp_write_wakeup` sends what it sends with PSH.
        let wakeup = probe && partial;
        if len > 0 && (syn_data_end || wakeup || self.pushes(seq + len as u32)) {
            flags |= PSH;
        }
        let with_fin = self.fin_queued && last && (seq + len as u32) == self.fin_seq();
        if with_fin {
            flags |= FIN;
        }
        let end = seq + len as u32 + with_fin as u32;
        // `tcp_minshall_update` is of new data: not of a retransmission.
        if len < mss as usize && !resent_syn_data {
            self.snd_sml = end;
        }
        let was_empty = self.book.skbs.is_empty();
        if self.book.in_flight() == 0 {
            let idle = (now - self.lsndtime).millis() as u32;
            self.cc.tx_start(idle, now);
        }
        self.record_sent(seq, end, with_fin, flags & PSH != 0, now);
        if seq.before(self.snd_max) {
            // What a SYN carried and the SYN-ACK did not take, sent again:
            // in Linux's queue it was lost and this is its retransmission
            // (`tcp_rcv_fastopen_synack`, `tcp_non_congestion_loss_retransmit`).
            self.resent_last();
        }
        self.lsndtime = now;
        self.snd_nxt = end;
        if self.snd_max.before(end) {
            self.snd_max = end;
        }
        // `tcp_event_new_data_sent`, then the loss probe.
        if was_empty || self.rto_at.is_none() || self.book.timer == Timer::Tlp {
            self.rearm_rto(now);
        }
        if !probe {
            self.schedule_loss_probe(now, false);
            let limited = self.book.in_flight() >= self.cwnd;
            self.cwnd_validate(limited, now);
        }
        // `tcp_event_data_sent`: new data within the ACK timeout of the
        // last that arrived is an answer, and the connection interactive
        // (`tcp_pingpong_thresh` 1): its ACKs wait to go with the next
        // answer instead of each going alone.
        let answers = self.lrcvtime.is_some_and(|t| now - t < self.ato);
        if len > 0 && !self.pingpong && answers {
            self.pingpong = true;
        }
        let mut out = self.ack_out(now, seq, flags, payload);
        out.data = data;
        if len > 0 {
            self.ecn_out(&mut out, true);
        }
        Some(out)
    }
}

/// What a connection counted, for `TCP_INFO`.
#[derive(Clone, Debug, Default)]
struct Stats {
    segs_out: u32,
    segs_in: u32,
    data_segs_out: u32,
    data_segs_in: u32,
    bytes_sent: u64,
    bytes_retrans: u64,
    bytes_acked: u64,
    bytes_received: u64,
    total_retrans: u32,
    total_rto: u32,
    delivered: u32,
    last_data_sent: Instant,
    last_data_recv: Instant,
    last_ack_recv: Instant,
}

/// `struct tcp_info` as Linux fills it (`tcp_get_info`): what of it this
/// TCP has. Times are in microseconds where Linux says them so, and the
/// `last_*` in milliseconds since.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Info {
    /// `TCP_ESTABLISHED` (1) and the rest, as Linux numbers them.
    pub state: u8,
    pub ca_state: u8,
    pub retransmits: u8,
    /// `tcpi_probes`.
    pub probes: u8,
    pub backoff: u8,
    /// `TCPI_OPT_TIMESTAMPS` 1, `SACK` 2, `WSCALE` 4.
    pub options: u8,
    pub snd_wscale: u8,
    pub rcv_wscale: u8,
    pub rto: u32,
    pub ato: u32,
    pub snd_mss: u32,
    pub rcv_mss: u32,
    pub unacked: u32,
    pub sacked: u32,
    pub lost: u32,
    pub retrans: u32,
    pub reord_seen: u32,
    pub last_data_sent: u32,
    pub last_data_recv: u32,
    pub last_ack_recv: u32,
    pub pmtu: u32,
    pub rcv_ssthresh: u32,
    pub rtt: u32,
    pub rttvar: u32,
    pub snd_ssthresh: u32,
    pub snd_cwnd: u32,
    pub advmss: u32,
    pub reordering: u32,
    pub rcv_space: u32,
    pub total_retrans: u32,
    pub bytes_acked: u64,
    pub bytes_received: u64,
    pub segs_out: u32,
    pub segs_in: u32,
    pub notsent_bytes: u32,
    pub min_rtt: u32,
    pub data_segs_in: u32,
    pub data_segs_out: u32,
    pub delivered: u32,
    /// `tcpi_busy_time`, `tcpi_rwnd_limited`, `tcpi_sndbuf_limited`, µs.
    pub busy_time: u64,
    pub rwnd_limited: u64,
    pub sndbuf_limited: u64,
    pub bytes_sent: u64,
    pub bytes_retrans: u64,
    pub snd_wnd: u32,
    pub rcv_wnd: u32,
    pub total_rto: u16,
}

impl Conn {
    /// `TCP_INFO` at `now`.
    pub fn info(&self, now: Instant) -> Info {
        let since = |t: Instant| (now - t).millis().min(u32::MAX as u64) as u32;
        let chrono = self.chronos.stats(now);
        let state = match self.state {
            State::Established => 1,
            State::SynSent => 2,
            State::SynReceived => 3,
            State::FinWait1 => 4,
            State::FinWait2 => 5,
            State::TimeWait => 6,
            State::Closed => 7,
            State::CloseWait => 8,
            State::LastAck => 9,
            State::Closing => 11,
        };
        let options = (self.ts_ok as u8)
            | (self.sack_ok as u8) << 1
            | (self.ws_ok as u8) << 2
            | (self.ecn.ok as u8) << 3
            | (self.ecn.seen as u8) << 4
            | (self.fo.syn_data_acked as u8) << 5;
        let in_flight = self.book.packets_out();
        let notsent = {
            let base = self.data_start();
            let off = if self.snd_nxt.before(base) {
                0
            } else {
                (self.snd_nxt - base) as usize
            };
            self.tx.len().saturating_sub(off) as u32
        };
        let st = &self.stats;
        Info {
            state,
            ca_state: self.book.ca as u8,
            retransmits: self.retries.min(255) as u8,
            probes: self.probes().min(255) as u8,
            backoff: self.backoff.min(255) as u8,
            options,
            snd_wscale: if self.ws_ok { self.snd_wscale } else { 0 },
            rcv_wscale: if self.ws_ok { self.rcv_wscale } else { 0 },
            rto: self
                .rto
                .saturating_mul(1 << self.backoff.min(16))
                .min(RTO_MAX)
                .micros() as u32,
            ato: if self.pingpong || self.quickacks == 0 {
                self.ato.micros() as u32
            } else {
                0
            },
            snd_mss: self.send_mss(),
            rcv_mss: self.rcv_mss as u32,
            unacked: in_flight,
            sacked: self.book.sacked_out,
            lost: self.book.lost_out,
            retrans: self.book.retrans_out,
            reord_seen: self.book.reord_seen,
            last_data_sent: since(st.last_data_sent),
            last_data_recv: since(st.last_data_recv),
            last_ack_recv: since(st.last_ack_recv),
            pmtu: self
                .mtup_pmtu()
                .unwrap_or(self.cfg.mss.min(self.pmtu_mss) as u32 + 40),
            rcv_ssthresh: self.rcv_ssthresh,
            rtt: (self.rtt.srtt8 >> 3) as u32,
            rttvar: (self.rtt.mdev4 >> 2) as u32,
            snd_ssthresh: self.ssthresh.min(0x7fff_ffff),
            snd_cwnd: self.cwnd,
            advmss: self.cfg.mss as u32 - if self.ts_ok { TS_LEN as u32 } else { 0 },
            reordering: self.book.reordering,
            rcv_space: self.rcv_space.min(initial_window(&self.cfg)),
            total_retrans: st.total_retrans,
            bytes_acked: st.bytes_acked,
            bytes_received: st.bytes_received,
            segs_out: st.segs_out,
            segs_in: st.segs_in,
            notsent_bytes: notsent,
            min_rtt: if self.rtt.min == 0 {
                u32::MAX
            } else {
                self.rtt.min as u32
            },
            data_segs_in: st.data_segs_in,
            data_segs_out: st.data_segs_out,
            delivered: st.delivered,
            busy_time: chrono[0],
            rwnd_limited: chrono[1],
            sndbuf_limited: chrono[2],
            bytes_sent: st.bytes_sent,
            bytes_retrans: st.bytes_retrans,
            snd_wnd: self.snd_wnd,
            rcv_wnd: self.rcv_adv - self.rcv_nxt,
            total_rto: st.total_rto.min(u16::MAX as u32) as u16,
        }
    }
}

/// The length of the `struct tcp_info` [`Info::bytes`] gives.
pub const INFO_LEN: usize = 280;

impl Info {
    /// The bytes of a `struct tcp_info`, as far as the accurate-ECN
    /// counters after `total_rto_time` (280, net-next's, which
    /// packetdrill asks for whole), in this machine's order.
    pub fn bytes(&self) -> Vec<u8> {
        let mut b = Vec::with_capacity(INFO_LEN);
        b.extend_from_slice(&[
            self.state,
            self.ca_state,
            self.retransmits,
            self.probes,
            self.backoff,
            self.options,
            (self.snd_wscale & 15) | (self.rcv_wscale & 15) << 4,
            0,
        ]);
        let u32s = |b: &mut Vec<u8>, xs: &[u32]| {
            for x in xs {
                b.extend_from_slice(&x.to_ne_bytes());
            }
        };
        u32s(
            &mut b,
            &[
                self.rto,
                self.ato,
                self.snd_mss,
                self.rcv_mss,
                self.unacked,
                self.sacked,
                self.lost,
                self.retrans,
                0,
                self.last_data_sent,
                0,
                self.last_data_recv,
                self.last_ack_recv,
                self.pmtu,
                self.rcv_ssthresh,
                self.rtt,
                self.rttvar,
                self.snd_ssthresh,
                self.snd_cwnd,
                self.advmss,
                self.reordering,
                0,
                self.rcv_space,
                self.total_retrans,
            ],
        );
        let u64s = |b: &mut Vec<u8>, xs: &[u64]| {
            for x in xs {
                b.extend_from_slice(&x.to_ne_bytes());
            }
        };
        // pacing_rate, max_pacing_rate: none, and no limit (~0).
        u64s(
            &mut b,
            &[0, u64::MAX, self.bytes_acked, self.bytes_received],
        );
        u32s(
            &mut b,
            &[
                self.segs_out,
                self.segs_in,
                self.notsent_bytes,
                self.min_rtt,
                self.data_segs_in,
                self.data_segs_out,
            ],
        );
        // delivery_rate: none yet.
        u64s(
            &mut b,
            &[0, self.busy_time, self.rwnd_limited, self.sndbuf_limited],
        );
        u32s(&mut b, &[self.delivered, 0]);
        u64s(&mut b, &[self.bytes_sent, self.bytes_retrans]);
        // dsack_dups, reord_seen, rcv_ooopack.
        u32s(
            &mut b,
            &[0, self.reord_seen, 0, self.snd_wnd, self.rcv_wnd, 0],
        );
        b.extend_from_slice(&self.total_rto.to_ne_bytes());
        b.extend_from_slice(&0u16.to_ne_bytes());
        u32s(&mut b, &[0]);
        // received_ce, the six accurate-ECN byte counters, and the ECN
        // mode bits: no ECN yet.
        u32s(&mut b, &[0; 8]);
        debug_assert_eq!(b.len(), INFO_LEN);
        b
    }
}

/// The RST that answers `seg`, which nothing is listening for (RFC 9293
/// section 3.10.7.1), and that it is one to send at all.
pub fn rst_for(seg: &Segment) -> (Out, bool) {
    let send = !seg.has(RST);
    let out = if seg.has(ACK) {
        Out {
            seq: seg.ack,
            ack: Seq(0),
            flags: RST,
            window: 0,
            options: Options::default(),
            payload: Vec::new(),
            data: None,
            ecn: 0,
        }
    } else {
        Out {
            seq: Seq(0),
            ack: seg.seq + seg.seq_len(),
            flags: RST | ACK,
            window: 0,
            options: Options::default(),
            payload: Vec::new(),
            data: None,
            ecn: 0,
        }
    };
    (out, send)
}

/// `tcp_select_initial_window`'s scale: enough to say the largest buffer.
pub fn initial_wscale(space: u32) -> u8 {
    let space = space.max(1);
    let log = 31 - space.leading_zeros();
    log.saturating_sub(15).min(14) as u8
}

/// The window a connection starts with: the default buffer, as much of
/// it as the window can say (`tcp_full_space` with `tcp_adv_win_scale`
/// 1: half of it is the application's).
fn initial_window(cfg: &Config) -> u32 {
    let space = cfg.rmem[1] / 2;
    let mss = cfg.mss as u32;
    // Rounded to whole segments, as `tcp_select_initial_window` does.
    if space > mss {
        space / mss * mss
    } else {
        space
    }
}

/// `len` bytes of `q` from `off`, a copy of slices, not byte by byte.
fn copy_out(q: &VecDeque<u8>, off: usize, len: usize) -> Vec<u8> {
    let mut v = Vec::with_capacity(len);
    let (front, back) = q.as_slices();
    let end = off + len;
    if off < front.len() {
        v.extend_from_slice(&front[off..end.min(front.len())]);
    }
    if end > front.len() {
        let from = off.saturating_sub(front.len());
        v.extend_from_slice(&back[from..end - front.len()]);
    }
    v
}

#[cfg(test)]
mod fuzz_tests;
/// PSH on a segment sent again (packetdrill fast_recovery).
#[cfg(test)]
mod psh_resend_tests;
#[cfg(test)]
mod tests;
