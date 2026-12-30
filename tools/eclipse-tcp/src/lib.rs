//! Eclipse OS's TCP: an engine that behaves as Linux's TCP does, for the
//! network stack process (`tools/eclipse-netstack`), which replaces
//! smoltcp's TCP with it.
//!
//! The engine does no I/O and keeps no clock: the stack gives it each
//! segment that arrives, with the time, and takes the segments it has to
//! send. That is what the tests drive, packet by packet, as packetdrill
//! drives a kernel.
//!
//! Where Linux's behaviour is a choice and not a rule of the RFCs (which
//! options a SYN carries and in what order, the initial window and the
//! window scale, the retransmission timer's bounds, when an ACK is
//! delayed), the engine makes Linux's choice, and says which function of
//! Linux it follows.

#![no_std]
extern crate alloc;
#[cfg(test)]
extern crate std;

pub mod cc;
pub mod conn;
pub mod fastopen;
pub mod seq;
pub mod time;
pub mod wire;
