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
