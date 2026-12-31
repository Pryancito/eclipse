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
/// `SOCKOPT` of the stack's own, at `SOL_TCP`: a write found no room
/// for all it had (`SOCK_NOSPACE`), which the stack answers with
/// `EV_ROOM`s until a third of the send buffer is free.
pub const SOCKOPT_NOSPACE: u32 = 0x7e04;
/// `SOCKOPT` of the stack's own, at `SOL_TCP`, or'd with the stamps
/// (bit 0 `SCHED`, 1 `SND`, 2 `ACK`): the last byte written so far is
/// stamped (`SO_TIMESTAMPING`) with the key that is the value, which the
/// stack says (`EV_TSTAMP`) when it is sent and when it is acknowledged.
pub const SOCKOPT_TSTAMP: u32 = 0x7e10;

/// A stamp of `SO_TIMESTAMPING`: `number` is its key, `0 u8` its
/// `SCM_TSTAMP_*`.
pub const EV_TSTAMP: u16 = 15;
/// Urgent data: `number` stream bytes come before the urgent byte.
pub const EV_URG: u16 = 16;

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
    /// `TCP_NOTSENT_LOWAT` is in force (`8 u8` bit 1): a write since says
    /// not writable until the stack says again. Without it, the send
    /// buffer alone: writable while room is left.
    pub strict: bool,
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
            writable: bytes[8] & 1 != 0,
            strict: bytes[8] & 2 != 0,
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
        room.is_none_or(|r| {
            r.writable
                && (r.at == written
                    || (!r.strict && (r.take as u64) > written.saturating_sub(r.at)))
        })
    }
}

/// `QUEUE` (the header's socket is the card): what the card's root
/// queueing discipline does to the frames that leave, `16 u32 most
/// packets (u32::MAX: no such limit)  20 u8 fq pacing` ([`queue_message`]).
pub const OP_QUEUE: u32 = 47;

/// `QUEUE` of the card `card`.
pub fn queue_message(card: u64, queue: zcore_drivers::scheme::Queue) -> alloc::vec::Vec<u8> {
    let mut m = super::header(OP_QUEUE, card, 8);
    m.extend_from_slice(&queue.limit.unwrap_or(u32::MAX).to_le_bytes());
    m.extend_from_slice(&[queue.fair as u8, 0, 0, 0]);
    m
}

/// `ROUTE_METRICS` (the header's socket is the card): what the route to
/// a network says of the way, `16 u8 family (4 or 6)  17 u8 prefix
/// 18 [u8; 16] address  34 u32 mtu  38 u8 mtu locked  39 u32 advmss
/// 43 u32 initcwnd` ([`route_message`]), each 0 when it says nothing.
pub const OP_ROUTE_METRICS: u32 = 48;

/// `ROUTE_METRICS` of the card `card`.
pub fn route_message(
    card: u64,
    dst: zcore_drivers::wire::IpCidr,
    m: zcore_drivers::scheme::RouteMetrics,
) -> alloc::vec::Vec<u8> {
    use zcore_drivers::wire::IpCidr;
    let mut m_ = super::header(OP_ROUTE_METRICS, card, 31);
    let mut addr = [0u8; 16];
    let family = match dst {
        IpCidr::Ipv4(c) => {
            addr[..4].copy_from_slice(c.address().as_bytes());
            4
        }
        IpCidr::Ipv6(c) => {
            addr.copy_from_slice(c.address().as_bytes());
            6
        }
        #[allow(unreachable_patterns)]
        _ => 0,
    };
    m_.extend_from_slice(&[family, dst.prefix_len()]);
    m_.extend_from_slice(&addr);
    m_.extend_from_slice(&m.mtu.to_le_bytes());
    m_.push(m.mtu_locked as u8);
    m_.extend_from_slice(&m.advmss.to_le_bytes());
    m_.extend_from_slice(&m.initcwnd.to_le_bytes());
    m_
}

/// `CARD_MTU` (the header's socket is the card): the card carries IP
/// packets of up to `16 u32` bytes now ([`mtu_message`]).
pub const OP_CARD_MTU: u32 = 49;

/// `CARD_MTU` of the card `card`.
pub fn mtu_message(card: u64, mtu: usize) -> alloc::vec::Vec<u8> {
    let mut m = super::header(OP_CARD_MTU, card, 4);
    m.extend_from_slice(&(mtu.min(u32::MAX as usize) as u32).to_le_bytes());
    m
}

/// The states of a [`Listed`](super::Listed).
pub const TCP_ESTABLISHED: u8 = 1;
pub const TCP_SYN_SENT: u8 = 2;
pub const TCP_FIN_WAIT2: u8 = 5;
pub const TCP_CLOSE: u8 = 7;
pub const TCP_CLOSE_WAIT: u8 = 8;
pub const TCP_LAST_ACK: u8 = 9;
pub const TCP_LISTEN: u8 = 10;
