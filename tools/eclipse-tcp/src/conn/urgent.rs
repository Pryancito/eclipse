//! Urgent data: where the peer's urgent pointer says its urgent byte is
//! (`tcp_check_urg`), for the reader to stop at and step over.

use super::Conn;
use crate::wire::{Segment, URG};

impl Conn {
    /// A segment with `URG`: its pointer, one past the urgent byte
    /// (`tcp_stdurg` off), names a new mark unless it is one already
    /// had or one behind what arrived.
    pub(super) fn urgent_in(&mut self, seg: &Segment) {
        if !seg.has(URG) {
            return;
        }
        let ptr = seg.seq + (seg.urgent as u32).saturating_sub(1);
        if ptr.before(self.rcv_nxt) {
            return;
        }
        if self.urg_seq.is_some_and(|u| !ptr.after(u)) {
            return;
        }
        self.urg_seq = Some(ptr);
        self.urg_said = Some(ptr - (self.irs + 1));
    }

    /// A new urgent mark: how many bytes of the stream come before the
    /// urgent byte.
    pub fn take_urgent(&mut self) -> Option<u32> {
        self.urg_said.take()
    }
}
