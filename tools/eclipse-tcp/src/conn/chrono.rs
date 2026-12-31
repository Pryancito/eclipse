//! `tcp_info`'s chronographs: how long the connection had data to send
//! (`tcpi_busy_time`), and of that how long the peer's window held it
//! (`tcpi_rwnd_limited`) or the send buffer did (`tcpi_sndbuf_limited`).
//! The one of highest number that holds runs (`tcp_chrono_start`,
//! `tcp_chrono_stop`, `tcp_chrono_set`).

use super::{Conn, Instant};

/// What a chronograph counts; the highest that holds wins.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Default)]
pub(super) enum Chrono {
    #[default]
    Unspec,
    Busy,
    RwndLimited,
    SndbufLimited,
}

/// The chronographs of a connection.
#[derive(Clone, Debug, Default)]
pub(super) struct Chronos {
    kind: Chrono,
    start: Option<Instant>,
    /// Microseconds counted, by [`Chrono`] less one.
    stat: [u64; 3],
}

impl Chronos {
    fn set(&mut self, new: Chrono, now: Instant) {
        if self.kind > Chrono::Unspec {
            if let Some(start) = self.start {
                self.stat[self.kind as usize - 1] += (now - start).micros();
            }
        }
        self.start = Some(now);
        self.kind = new;
    }

    /// Busy, limited by the peer's window, limited by the send buffer:
    /// what each counted until `now`, in microseconds
    /// (`tcp_get_info_chrono_stats`: the busy time is all of them).
    pub(super) fn stats(&self, now: Instant) -> [u64; 3] {
        let mut s = self.stat;
        if self.kind > Chrono::Unspec {
            if let Some(start) = self.start {
                s[self.kind as usize - 1] += (now - start).micros();
            }
        }
        // Linux counts in jiffies: whole milliseconds.
        let s = s.map(|us| us / 1000 * 1000);
        [s[0] + s[1] + s[2], s[1], s[2]]
    }
}

impl Conn {
    pub(super) fn chrono_start(&mut self, kind: Chrono, now: Instant) {
        if kind > self.chronos.kind {
            self.chronos.set(kind, now);
        }
    }

    pub(super) fn chrono_stop(&mut self, kind: Chrono, now: Instant) {
        if self.tx.is_empty() && self.book.skbs.is_empty() {
            if self.chronos.kind != Chrono::Unspec {
                self.chronos.set(Chrono::Unspec, now);
            }
        } else if kind == self.chronos.kind {
            self.chronos.set(Chrono::Busy, now);
        }
    }
}
