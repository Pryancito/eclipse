//! `SO_TIMESTAMPING` of what a TCP socket sends: the last byte of each
//! write is stamped when it is handed to the device (`SCM_TSTAMP_SCHED`,
//! `SCM_TSTAMP_SND`) and when the peer acknowledges it
//! (`SCM_TSTAMP_ACK`); each stamp waits on the error queue.

use alloc::vec::Vec;

use crate::time::TimeSpec;

/// `SO_TIMESTAMPING_OLD` and `SO_TIMESTAMPING_NEW`, which are also their
/// control messages (`SCM_TIMESTAMPING`).
pub(super) const SO_TIMESTAMPING_OLD: usize = 37;
pub(super) const SO_TIMESTAMPING_NEW: usize = 65;

const TX_SOFTWARE: u32 = 1 << 1;
const SOFTWARE: u32 = 1 << 4;
const OPT_ID: u32 = 1 << 7;
const TX_SCHED: u32 = 1 << 8;
const TX_ACK: u32 = 1 << 9;
const OPT_TSONLY: u32 = 1 << 11;
const OPT_ID_TCP: u32 = 1 << 16;
/// `SOF_TIMESTAMPING_MASK` of Linux 6.18.
const MASK: u32 = (1 << 18) - 1;

/// What the socket was asked to stamp.
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct Stamping {
    pub flags: u32,
    /// `SO_TIMESTAMPING_NEW`: the control message is said so.
    pub new: bool,
    /// `sk_tskey`: the byte written the keys count from.
    pub key_base: u64,
}

/// One entry of a TCP socket's error queue.
#[derive(Debug, Clone)]
pub(super) enum ErrItem {
    /// `MSG_ZEROCOPY` sends the peer has, a range of their numbers.
    Zerocopy(u32, u32),
    /// A stamp: its key, `SCM_TSTAMP_*`, and when.
    Stamp { key: u32, kind: u32, at: TimeSpec },
}

impl Stamping {
    /// `sock_set_timestamping` with `flags`, `written` bytes written and
    /// `acked` of them acknowledged; `None` for `EINVAL`. `open`: the
    /// connection is under way or made (not closed or listening).
    pub fn set(
        &mut self,
        flags: u32,
        new: bool,
        written: u64,
        acked: u64,
        open: bool,
    ) -> Option<()> {
        if flags & !MASK != 0 {
            return None;
        }
        if flags & OPT_ID != 0 && self.flags & OPT_ID == 0 {
            if !open {
                return None;
            }
            self.key_base = if flags & OPT_ID_TCP != 0 {
                written
            } else {
                acked
            };
        }
        self.flags = flags;
        self.new = new;
        Some(())
    }

    /// The stamps the last byte of a write gets, for the stack: bit 0
    /// `SCHED`, 1 `SND`, 2 `ACK`; and its key, `written` bytes written
    /// with it.
    pub fn of_write(&self, written: u64) -> Option<(u32, u32)> {
        let f = self.flags;
        let bits = (f & TX_SCHED != 0) as u32
            | ((f & TX_SOFTWARE != 0) as u32) << 1
            | ((f & TX_ACK != 0) as u32) << 2;
        if bits == 0 || written == 0 {
            return None;
        }
        let key = if f & OPT_ID != 0 {
            written.wrapping_sub(1).wrapping_sub(self.key_base) as u32
        } else {
            0
        };
        Some((bits, key))
    }

    /// The control messages of `stamp` (`SCM_TIMESTAMPING` and the
    /// `sock_extended_err`), and whether the packet it came with was cut
    /// (no `SOF_TIMESTAMPING_OPT_TSONLY`: `MSG_TRUNC`).
    pub fn messages(
        &self,
        key: u32,
        kind: u32,
        at: TimeSpec,
        v6: bool,
    ) -> (Vec<(i32, i32, Vec<u8>)>, bool) {
        const ENOMSG: u32 = 42;
        const SO_EE_ORIGIN_TIMESTAMPING: u8 = 4;
        let mut ts = Vec::with_capacity(48);
        let (sec, nsec) = if self.flags & SOFTWARE != 0 {
            (at.sec as i64, at.nsec as i64)
        } else {
            (0, 0)
        };
        ts.extend_from_slice(&sec.to_ne_bytes());
        ts.extend_from_slice(&nsec.to_ne_bytes());
        ts.resize(48, 0);
        let scm = if self.new {
            SO_TIMESTAMPING_NEW
        } else {
            SO_TIMESTAMPING_OLD
        };
        let mut serr = Vec::with_capacity(16 + 28);
        serr.extend_from_slice(&ENOMSG.to_ne_bytes());
        serr.extend_from_slice(&[SO_EE_ORIGIN_TIMESTAMPING, 0, 0, 0]);
        serr.extend_from_slice(&kind.to_ne_bytes());
        serr.extend_from_slice(&key.to_ne_bytes());
        serr.resize(16 + if v6 { 28 } else { 16 }, 0);
        let err = if v6 { (41, 25, serr) } else { (0, 11, serr) };
        (
            alloc::vec![(1, scm as i32, ts), err],
            self.flags & OPT_TSONLY == 0,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_key_counts_from_the_byte_written_when_opt_id_was_set() {
        // timestamping/client-only-last-byte.pkt: set after the handshake,
        // 11000 written: the last byte's key is 10999.
        let mut s = Stamping::default();
        let flags = TX_SCHED | TX_SOFTWARE | TX_ACK | SOFTWARE | OPT_ID;
        assert_eq!(s.set(flags, false, 0, 0, false), None, "not connected");
        assert_eq!(s.set(flags, false, 0, 0, true), Some(()));
        assert_eq!(s.of_write(11000), Some((0b111, 10999)));
        let (m, cut) = s.messages(10999, 2, TimeSpec { sec: 1, nsec: 2 }, false);
        assert!(cut);
        assert_eq!((m[0].0, m[0].1, m[0].2.len()), (1, 37, 48));
        assert_eq!(
            &m[0].2[..16],
            &[1, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0]
        );
        let e = &m[1].2;
        assert_eq!((m[1].0, m[1].1), (0, 11));
        assert_eq!(u32::from_ne_bytes([e[0], e[1], e[2], e[3]]), 42);
        assert_eq!(e[4], 4);
        assert_eq!(u32::from_ne_bytes([e[8], e[9], e[10], e[11]]), 2);
        assert_eq!(u32::from_ne_bytes([e[12], e[13], e[14], e[15]]), 10999);
        // No stamp asked of sends: nothing for the stack.
        let mut rx = Stamping::default();
        rx.set(SOFTWARE, false, 0, 0, true);
        assert_eq!(rx.of_write(10), None);
    }
}
