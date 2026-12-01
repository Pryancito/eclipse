//! Objects for IPC.

mod channel;
mod fifo;
mod socket;

pub(crate) use self::channel::handle_dropped;
pub use self::{channel::*, fifo::*, socket::*};
