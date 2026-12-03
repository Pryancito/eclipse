//! The readiness edges an `O_ASYNC` file's owner is signalled on.
//!
//! Linux sends `SIGIO` from each driver that has a `->fasync`: the pipe
//! calls `kill_fasync(&pipe->fasync_readers, SIGIO, POLL_IN)` on every write
//! and `POLL_OUT` to the writers on every read, a socket from
//! `sk_wake_async`, eventfd from its wake-up, a tty from the line discipline
//! when input arrives (`n_tty`) and from `tty_wakeup` when there is room.
//! Each of those is one *publication* of readiness, whether or not the file
//! was ready already, and that is what [`FileLike::readiness_seq`] counts and
//! [`FileLike::subscribe_edge`] waits for: the same edge `EPOLLET` is
//! measured against. So the owner's watcher (`linux-syscall`'s `fown`) asks
//! these two and nothing else.
//!
//! What they cover is every file that offers the edge to `epoll`: pipes and
//! FIFOs, unix, TCP, UDP, ICMP and raw sockets, eventfd, mqueues and the
//! uevent socket. Terminals are added here and only here: a pty's master and
//! slave and a VT (`/dev/ttyN`, `/dev/tty0`, `/dev/console`) all keep an
//! event bus and publish `READABLE` on it for every byte that arrives, but
//! they do not answer `FileLike::readiness_seq`, so an `EPOLLET` entry on
//! them is reported by level. Giving `epoll` the edge as well would change
//! what every terminal emulator's event loop sees, for nothing `SIGIO`
//! needs; so the terminal edges stay private to this module.
//!
//! What is not covered sends nothing, as a Linux file with no `->fasync`
//! does: regular files and directories, served nodes (whose readiness the
//! server reports), input devices, DRM, timerfd, signalfd, inotify, the
//! serial ports (`/dev/ttyS*`) and the old `devfs` pty.

use super::{File, FileLike, PollEvents};
use crate::sync::ReadinessSub;
use core::task::Waker;

/// A terminal behind `file`, by the bus its edge is read from.
enum Terminal<'a> {
    Pty(&'a alloc::sync::Arc<lock::Mutex<crate::sync::EventBus>>),
    Vt(&'a super::stdio::Stdin),
}

/// Runs `with` on the terminal `file` is open on, if it is one this module
/// gives an edge to.
fn terminal<R>(file: &dyn FileLike, with: impl FnOnce(Terminal<'_>) -> R) -> Option<R> {
    let file = file.downcast_ref::<File>()?;
    let inode = file.inode();
    if let Some(master) = inode.downcast_ref::<super::pty::PtyMaster>() {
        return Some(with(Terminal::Pty(master.bus())));
    }
    if let Some(slave) = inode.downcast_ref::<super::pty::PtySlave>() {
        return Some(with(Terminal::Pty(slave.bus())));
    }
    // `CurrentVtTty::as_any_ref` hands out its inner `Stdin`, so this one
    // arm is `/dev/ttyN`, `/dev/tty0` and `/dev/console` alike, as it is in
    // `File::subscribe_readiness`.
    if let Some(stdin) = inode.downcast_ref::<super::stdio::Stdin>() {
        return Some(with(Terminal::Vt(stdin)));
    }
    None
}

/// How many times `file` has published readiness in the directions `events`
/// names: [`FileLike::readiness_seq`], or a terminal's own counter. `None`
/// for a file with no edge, which an `O_ASYNC` owner is never signalled for.
pub fn readiness_seq(file: &dyn FileLike, events: PollEvents) -> Option<u64> {
    if let Some(seq) = file.readiness_seq(events) {
        return Some(seq);
    }
    terminal(file, |t| match t {
        Terminal::Pty(bus) => bus.lock().seq_for(super::poll_events_to_bus_mask(events)),
        Terminal::Vt(stdin) => stdin.readiness_seq(events),
    })
}

/// Park `waker` until `file` next publishes readiness in `events`, or wake
/// it at once if [`readiness_seq`] has moved past `seen`:
/// [`FileLike::subscribe_edge`], or a terminal's own. `None` for a file with
/// no edge.
pub fn subscribe_edge(
    file: &dyn FileLike,
    events: PollEvents,
    waker: &Waker,
    seen: u64,
) -> Option<ReadinessSub> {
    if let Some(sub) = file.subscribe_edge(events, waker, seen) {
        return Some(sub);
    }
    terminal(file, |t| match t {
        Terminal::Pty(bus) => {
            let mask = super::poll_events_to_bus_mask(events);
            crate::sync::subscribe_edge_on(bus, mask, waker, seen)
        }
        Terminal::Vt(stdin) => stdin.subscribe_edge(events, waker, seen),
    })
}

#[cfg(test)]
mod tests;
