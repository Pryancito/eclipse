//! The stack's own `SOCKOPT`s at `SOL_TCP`, of what Linux keeps in the
//! socket itself (`MSG_EOR`, `MSG_MORE`, `MSG_ZEROCOPY`), and the event
//! that answers the last.

/// `SOCKOPT` of the stack's own, at `SOL_TCP`: the bytes written so far
/// end a record (`MSG_EOR`), which no later write joins in a segment.
pub const SOCKOPT_EOR: u32 = 0x7e01;
/// `SOCKOPT` of the stack's own, at `SOL_TCP`: `MSG_MORE` of the sends
/// that follow, until one says otherwise.
pub const SOCKOPT_MORE: u32 = 0x7e02;
/// `SOCKOPT` of the stack's own, at `SOL_TCP`: the bytes written so far
/// end the `MSG_ZEROCOPY` send whose number is the value, which the stack
/// says (`EV_ZEROCOPY`) once the peer has them all.
pub const SOCKOPT_ZEROCOPY: u32 = 0x7e03;

/// The peer has every byte of the `MSG_ZEROCOPY` send `number`.
pub const EV_ZEROCOPY: u16 = 12;

/// `TCP_NOTSENT_LOWAT`: what a write may take now (`number`), as of the
/// byte written `0 u64`, and whether `poll` says writable (`8 u8`); a
/// `number` of `u32::MAX` says there is no mark any more.
pub const EV_ROOM: u16 = 13;

/// The stack's counters of `/proc/net/netstat` and `/proc/net/snmp`
/// (socket 0): see [`crate::net::mib::heard`].
pub const EV_MIB: u16 = 14;

/// What the stack last said of a mark ([`EV_ROOM`]): as of which byte
/// written, what a write may take, whether it is writable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Room {
    pub at: u64,
    pub take: u32,
    pub writable: bool,
}

impl Room {
    /// The [`EV_ROOM`] of `number` and `bytes`: `None` when the mark is
    /// gone.
    pub fn of(number: u32, bytes: &[u8]) -> Option<Room> {
        if number == u32::MAX || bytes.len() < 9 {
            return None;
        }
        let at = u64::from_le_bytes(core::convert::TryInto::try_into(&bytes[..8]).ok()?);
        Some(Room {
            at,
            take: number,
            writable: bytes[8] != 0,
        })
    }

    /// Of `credit`, what a write takes once `written` bytes went: less
    /// what was written since the stack said.
    pub fn bound(room: Option<Room>, credit: usize, written: u64) -> usize {
        match room {
            Some(r) => {
                let since = written.saturating_sub(r.at);
                credit.min((r.take as u64).saturating_sub(since) as usize)
            }
            None => credit,
        }
    }

    /// Whether `poll` says writable: as the stack said, of what it has
    /// seen written; a write since says no until it says again.
    pub fn writable(room: Option<Room>, written: u64) -> bool {
        room.is_none_or(|r| r.writable && r.at == written)
    }
}
