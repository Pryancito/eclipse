use {
    crate::object::*,
    alloc::collections::VecDeque,
    alloc::sync::{Arc, Weak},
    bitflags::bitflags,
    core::sync::atomic::{AtomicUsize, Ordering},
    kernel_hal::sync::Mutex,
};

/// Bidirectional streaming IPC transport.
///
/// # SYNOPSIS
///
/// Sockets are a bidirectional stream transport.
/// Unlike channels, sockets only move data (not handles).
pub struct Socket {
    base: KObjectBase,
    peer: Weak<Socket>,
    flags: SocketFlags, // constant value
    inner: Mutex<SocketInner>,
    /// Outside `inner`: it is looked at under the PEER's `inner`, which is
    /// where the room it is compared with lives, and one socket lock at a
    /// time is the rule (see `write`).
    write_threshold: AtomicUsize,
}

#[derive(Default)]
struct SocketInner {
    data: VecDeque<u8>,
    datagram_len: VecDeque<usize>,
    read_threshold: usize,
    read_disabled: bool,
    /// Who the bytes in `data` are charged to, in order: see
    /// [`Socket::write_charged`].
    charges: ChargedRuns,
}

const SOCKET_SIZE: usize = 128 * 2048;

impl_kobject!(Socket
    fn peer(&self) -> ZxResult<Arc<dyn KernelObject>> {
        let peer = self.peer.upgrade().ok_or(ZxError::PEER_CLOSED)?;
        Ok(peer)
    }
    fn related_koid(&self) -> KoID {
        self.peer.upgrade().map(|p| p.id()).unwrap_or(0)
    }
);

bitflags! {
    /// Signals that waitable kernel objects expose to applications.
    #[derive(Default)]
    pub struct SocketFlags: u32 {
        #[allow(clippy::identity_op)]
        // These options can be passed to socket_shutdown().
        /// Via this option to `socket_shutdown()`, one end of the socket can be closed for writing.
        const SHUTDOWN_WRITE                = 1;
        /// Via this option to `socket_shutdown()`, one end of the socket can be closed for reading.
        const SHUTDOWN_READ                 = 1 << 1;
        /// Valid flags of `socket_shutdown()`.
        const SHUTDOWN_MASK                 = Self::SHUTDOWN_WRITE.bits | Self::SHUTDOWN_READ.bits;

        // These can be passed to socket_create().
        // const STREAM                     = 0; // Don't use contains
        /// Create a datagram socket. See [`read`] and [`write`] for details.
        ///
        /// [`read`]: struct.Socket.html#method.read
        /// [`write`]: struct.Socket.html#method.write
        const DATAGRAM                      = 1;
        /// Valid flags of `socket_create()`.
        const CREATE_MASK                   = Self::DATAGRAM.bits;

        // These can be passed to socket_read().
        /// Leave the message in the socket.
        const SOCKET_PEEK                   = 1 << 3;
    }
}

impl Socket {
    /// Create a socket.
    #[allow(unsafe_code)]
    pub fn create(flags: u32) -> ZxResult<(Arc<Self>, Arc<Self>)> {
        let flags = SocketFlags::from_bits(flags).ok_or(ZxError::INVALID_ARGS)?;
        if !(flags - SocketFlags::CREATE_MASK).is_empty() {
            return Err(ZxError::INVALID_ARGS);
        }
        let starting_signals: Signal = Signal::WRITABLE;
        let end0 = Arc::new(Socket {
            base: KObjectBase::with_signal(starting_signals),
            peer: Weak::default(),
            flags,
            inner: Default::default(),
            write_threshold: AtomicUsize::new(0),
        });
        let end1 = Arc::new(Socket {
            base: KObjectBase::with_signal(starting_signals),
            peer: Arc::downgrade(&end0),
            flags,
            inner: Default::default(),
            write_threshold: AtomicUsize::new(0),
        });
        // no other reference of `end0`
        unsafe { &mut *(Arc::as_ptr(&end0) as *mut Socket) }.peer = Arc::downgrade(&end1);
        Ok((end0, end1))
    }

    /// Write data to the socket. If successful, the number of bytes actually written are returned.
    ///
    /// A **SOCKET_STREAM**(default) socket write can be short if the socket does not have
    /// enough space for all of *data*.
    /// Otherwise, if the socket was already full, the call returns **ZxError::SHOULD_WAIT**.
    ///
    ///
    /// A **SOCKET_DATAGRAM** socket write is never short. If the socket has
    /// insufficient space for *data*, it writes nothing and returns
    /// **ZxError::SHOULD_WAIT**. Attempting to write a packet larger than the datagram socket's
    /// capacity will fail with **ZxError::OUT_OF_RANGE**.
    pub fn write(&self, data: &[u8]) -> ZxResult<usize> {
        self.write_charged(data, None)
    }

    /// [`write`](Self::write), with the bytes written charged to `to` while
    /// they are in the peer's buffer (see [`QueueAccount`]): `NO_MEMORY`,
    /// and nothing written, when it refuses them. They are given back as
    /// they are read, and all at once when the buffer is freed.
    pub fn write_charged(&self, data: &[u8], to: Option<Arc<dyn QueueAccount>>) -> ZxResult<usize> {
        if self.base.signal().contains(Signal::SOCKET_WRITE_DISABLED) {
            return Err(ZxError::BAD_STATE);
        }
        let peer = self.peer.upgrade().ok_or(ZxError::PEER_CLOSED)?;
        // One socket lock at a time, and the same goes for `read` and
        // `get_info`. This used to hold the PEER's `inner` and then take its
        // own, while `read` took its own and then the peer's: an endpoint
        // being written by one thread and read by another (or the two ends
        // used at the same time) left each thread holding the lock the other
        // was waiting for. These are spin locks taken with interrupts off, so
        // that is not a slow path, it is a CPU that never comes back.
        //
        // The signals of BOTH ends that this write changes are changed under
        // the peer's lock, the one that decided them: see `write_data`.
        peer.write_data(data, Some(self), to)
    }

    /// Return the number of bytes a write would consume from the user buffer.
    pub fn write_size(&self, count: usize) -> ZxResult<usize> {
        if count > u32::MAX as usize {
            return Err(ZxError::INVALID_ARGS);
        }
        if self.base.signal().contains(Signal::SOCKET_WRITE_DISABLED) {
            return Err(ZxError::BAD_STATE);
        }
        let peer = self.peer.upgrade().ok_or(ZxError::PEER_CLOSED)?;
        // A zero-length write needs no room (Fuchsia allows `buffer_size == 0`).
        // Checking capacity first made a full peer answer SHOULD_WAIT for 0 bytes.
        if count == 0 {
            return Ok(0);
        }
        let rest_size = SOCKET_SIZE - peer.inner.lock().data.len();
        if rest_size == 0 {
            return Err(ZxError::SHOULD_WAIT);
        }
        if self.flags.contains(SocketFlags::DATAGRAM) {
            if count > SOCKET_SIZE {
                return Err(ZxError::OUT_OF_RANGE);
            }
            if count > rest_size {
                return Err(ZxError::SHOULD_WAIT);
            }
            Ok(count)
        } else {
            Ok(count.min(rest_size))
        }
    }

    /// Measure the free room and fill it under **one** hold of the lock.
    ///
    /// These were two: the room was measured, the lock let go, and the push
    /// took it again. Two writers on the same endpoint both measured the same
    /// room and both wrote it, so `data` went past `SOCKET_SIZE` -- and from
    /// then on every `SOCKET_SIZE - data.len()` in `write`, `read` and
    /// `write_size` underflows, so the socket reports room for the rest of the
    /// address space and grows until the kernel heap is gone.
    ///
    /// The signals the write changes -- this end's `READABLE` and
    /// `SOCKET_READ_THRESHOLD`, and the `writer`'s `WRITABLE` and
    /// `SOCKET_WRITE_THRESHOLD` -- are changed under the same hold, as
    /// [`Fifo`](super::Fifo) does. They used to be changed after it was let
    /// go, from values measured then: a `read` that made room in between and
    /// set the writer's `WRITABLE` was overwritten by the late clear, and a
    /// writer parked on `WRITABLE` slept for ever on a socket with room.
    fn write_data(
        &self,
        data: &[u8],
        writer: Option<&Socket>,
        to: Option<Arc<dyn QueueAccount>>,
    ) -> ZxResult<usize> {
        {
            let mut inner = self.inner.lock();
            // Writes into this buffer are disabled exactly when this end will
            // read no more -- either it shut down its own read, or its peer
            // shut down its write -- and that is the flag kept beside the
            // buffer. `write` tests the writer's `SOCKET_WRITE_DISABLED`
            // signal, which lives under a different lock, so a `shutdown`
            // landing after that test still let the bytes through: they
            // arrived after `zx_socket_shutdown` had returned, into a socket
            // whose reader may already have seen the end of the stream.
            if inner.read_disabled {
                return Err(ZxError::BAD_STATE);
            }
            // Zero bytes never need capacity — a full peer used to return
            // SHOULD_WAIT (stream) or INVALID_ARGS (datagram) for an empty write.
            if data.is_empty() {
                return Ok(0);
            }
            let curr_size = inner.data.len();
            let was_empty = curr_size == 0;
            let rest_size = SOCKET_SIZE - curr_size;
            if rest_size == 0 {
                return Err(ZxError::SHOULD_WAIT);
            }
            let write_size = data.len().min(rest_size);
            if self.flags.contains(SocketFlags::DATAGRAM) {
                if data.len() > SOCKET_SIZE {
                    return Err(ZxError::OUT_OF_RANGE);
                }
                if data.len() > rest_size {
                    return Err(ZxError::SHOULD_WAIT);
                }
            }
            // Charged before anything goes in, so a refusal writes nothing.
            inner.charges.charge(to, write_size)?;
            let actual_count = if self.flags.contains(SocketFlags::DATAGRAM) {
                Self::write_datagram(&mut inner, &data[..write_size])?
            } else {
                Self::write_stream(&mut inner, &data[..write_size])
            };
            if actual_count > 0 {
                let size = inner.data.len();
                let mut set = Signal::empty();
                if was_empty {
                    set |= Signal::READABLE;
                }
                if inner.read_threshold > 0 && size >= inner.read_threshold {
                    set |= Signal::SOCKET_READ_THRESHOLD;
                }
                self.base.signal_set(set);
                if let Some(writer) = writer {
                    let rest_size = SOCKET_SIZE - size;
                    let write_threshold = writer.write_threshold.load(Ordering::Relaxed);
                    let mut clear = Signal::empty();
                    if rest_size == 0 {
                        clear |= Signal::WRITABLE;
                    }
                    if write_threshold > 0 && rest_size < write_threshold {
                        clear |= Signal::SOCKET_WRITE_THRESHOLD;
                    }
                    writer.base.signal_clear(clear);
                }
            }
            Ok(actual_count)
        }
    }

    /// Takes the guard its caller already holds: the measure and the push are
    /// one step, see [`Socket::write_data`].
    fn write_datagram(inner: &mut SocketInner, data: &[u8]) -> ZxResult<usize> {
        // Empty writes are handled in `write_data` before capacity checks.
        let actual_count = data.len();
        inner.data.extend(data);
        inner.datagram_len.push_back(actual_count);
        Ok(actual_count)
    }

    /// Takes the guard its caller already holds; see [`Socket::write_data`].
    fn write_stream(inner: &mut SocketInner, data: &[u8]) -> usize {
        inner.data.extend(data);
        data.len()
    }

    /// The buffer a read of `count` bytes needs, which is never more than the
    /// socket can hold.
    ///
    /// A socket holds at most `SOCKET_SIZE` bytes and a datagram is bounded
    /// by the same size, so bytes past it can never be filled. The syscall
    /// layer sizes its buffer with this rather than with `count`, because
    /// `count` arrives raw from userspace and `vec![0; count]` cannot fail:
    /// without the bound a caller that maps a gigabyte of its own can ask the
    /// kernel for a gigabyte too, and panic it.
    ///
    /// Clamping cannot change what a read returns, which is why it is a clamp
    /// and not an error.
    pub const fn read_buffer_len(count: usize) -> usize {
        if count > SOCKET_SIZE {
            SOCKET_SIZE
        } else {
            count
        }
    }

    /// Read data from the socket. If successful, the number of bytes actually read are returned.
    ///
    /// If the socket was created with **SOCKET_DATAGRAM**, this method reads
    /// only the first available datagram in the socket (if one is present).
    /// If *data* is too small for the datagram, then the read will be
    /// truncated, and any remaining bytes in the datagram will be discarded.
    ///
    /// If `peek` is true, leave the message in the socket. Otherwise consume the message.
    pub fn read(&self, peek: bool, data: &mut [u8]) -> ZxResult<usize> {
        // The look and the take are one step, under one hold of the lock.
        // They used to be two: this decided the socket was not empty, let go,
        // and the take below took the lock again. Two threads reading the same
        // endpoint -- two threads of one process, or two processes sharing the
        // handle -- both got past the check, and on a datagram socket the
        // second one reached `datagram_len.pop_front().unwrap()` with the
        // queue already drained, **which panics the kernel**. On a stream
        // socket it was quieter and still wrong: the read of an empty buffer
        // answered `Ok(0)` where the contract says `SHOULD_WAIT`, and a
        // userspace loop reads that as the end of the stream.
        //
        // The signals the read changes are changed under that same hold too,
        // for the reason given at `write_data`: a `READABLE` cleared after
        // the lock was let go wiped out the one a write had just set, and a
        // reader parked on it slept for ever on a socket with data.
        {
            let mut inner = self.inner.lock();
            if inner.data.is_empty() {
                // `PEER_CLOSED` first, as before: a peer that is gone is the
                // reason the buffer is never going to fill.
                if self.peer.upgrade().is_none() {
                    return Err(ZxError::PEER_CLOSED);
                }
                if inner.read_disabled {
                    return Err(ZxError::BAD_STATE);
                }
                return Err(ZxError::SHOULD_WAIT);
            }
            let was_full = inner.data.len() == SOCKET_SIZE;
            let actual_count = if self.flags.contains(SocketFlags::DATAGRAM) {
                Self::read_datagram(&mut inner, data, peek)
            } else {
                Self::read_stream(&mut inner, data, peek)
            };
            if !peek && actual_count > 0 {
                let self_size = inner.data.len();
                let mut clear = Signal::empty();
                if inner.read_threshold > 0 && self_size < inner.read_threshold {
                    clear |= Signal::SOCKET_READ_THRESHOLD;
                }
                if self_size == 0 {
                    clear |= Signal::READABLE;
                }
                self.base.signal_clear(clear);
                Self::made_room(self_size, was_full, self.peer.upgrade());
            }
            Ok(actual_count)
        }
    }

    /// What a read that left `self_size` bytes here tells the `peer` that
    /// writes into this end. Called with this end's `inner` held.
    fn made_room(self_size: usize, was_full: bool, peer: Option<Arc<Socket>>) {
        let Some(peer) = peer else {
            return;
        };
        let peer_write_threshold = peer.write_threshold.load(Ordering::Relaxed);
        let mut set = Signal::empty();
        if peer_write_threshold > 0 && SOCKET_SIZE - self_size >= peer_write_threshold {
            set |= Signal::SOCKET_WRITE_THRESHOLD;
        }
        peer.base.signal_set(set);
        // Draining a full socket makes room, but room is not
        // permission: once writing on that end is shut down,
        // `WRITABLE` never comes back. This is the only place it is
        // ever re-asserted, and it used to re-assert it regardless, so
        // a peer parked on `WRITABLE` was woken to a `write` that can
        // only answer `BAD_STATE`, over and over.
        //
        // The test belongs to the same hold of the signal lock as the
        // change: reading the word, deciding, and then setting the bit
        // is two holds, and a `shutdown` landing in between put
        // `WRITABLE` back on an endpoint that had just lost it.
        if was_full {
            peer.base.signal_change_unless(
                Signal::empty(),
                Signal::WRITABLE,
                Signal::SOCKET_WRITE_DISABLED,
            );
        }
    }

    /// Takes the guard its caller already holds, which is what makes the two
    /// `datagram_len` reads below safe; see [`Socket::read`].
    fn read_datagram(inner: &mut SocketInner, data: &mut [u8], peek: bool) -> usize {
        if data.is_empty() {
            return 0;
        }
        // The caller has established, under this same guard, that `data` is
        // not empty, and every byte in it belongs to a datagram whose length
        // is in this queue.
        let datagram_len = if peek {
            match inner.datagram_len.front() {
                Some(len) => *len,
                None => return 0,
            }
        } else {
            match inner.datagram_len.pop_front() {
                Some(len) => len,
                None => return 0,
            }
        };
        let read_size = data.len().min(datagram_len);
        if !peek {
            // The whole datagram goes, however much of it fits.
            inner.charges.release(datagram_len);
        }
        if peek {
            for (i, x) in inner.data.iter().take(read_size).enumerate() {
                data[i] = *x;
            }
        } else {
            for (i, x) in inner.data.drain(..datagram_len).take(read_size).enumerate() {
                data[i] = x;
            }
        };
        read_size
    }

    /// Takes the guard its caller already holds; see [`Socket::read`].
    fn read_stream(inner: &mut SocketInner, data: &mut [u8], peek: bool) -> usize {
        let read_size = data.len().min(inner.data.len());
        if !peek {
            inner.charges.release(read_size);
        }
        if peek {
            for (i, x) in inner.data.iter().take(read_size).enumerate() {
                data[i] = *x;
            }
        } else {
            for (i, x) in inner.data.drain(..read_size).enumerate() {
                data[i] = x;
            }
        };
        read_size
    }

    /// Get information of the socket.
    pub fn get_info(&self) -> SocketInfo {
        // One lock at a time: see the note in `write`.
        let (self_size, rx_buf_available) = {
            let inner = self.inner.lock();
            let self_size = inner.data.len();
            let available = if self.flags.contains(SocketFlags::DATAGRAM) {
                *inner.datagram_len.front().unwrap_or(&0)
            } else {
                self_size
            };
            (self_size, available)
        };
        let mut info = SocketInfo {
            options: self.flags.bits() as _,
            padding1: 0,
            rx_buf_max: SOCKET_SIZE as _,
            rx_buf_size: self_size as _,
            rx_buf_available: rx_buf_available as _,
            tx_buf_max: 0,
            tx_buf_size: 0,
        };
        if let Some(peer) = self.peer.upgrade() {
            info.tx_buf_size = peer.inner.lock().data.len() as u64;
            info.tx_buf_max = SOCKET_SIZE as u64;
        };
        info
    }

    /// Prevent reading or writing.
    ///
    /// The two directions **cross** at the peer: nothing more can arrive here
    /// once this end stops reading, so the peer stops writing, and the peer
    /// stops reading once this end stops writing. Negating them instead --
    /// which is what this used to do -- happens to look right whenever exactly
    /// one direction is named, and is wrong in both the other cases:
    ///
    /// - `shutdown(read, write)` with both named told the peer **nothing**, so
    ///   a peer blocked writing was never woken and never saw
    ///   `SOCKET_WRITE_DISABLED` or `SOCKET_PEER_WRITE_DISABLED`; and
    /// - `shutdown` with neither named -- which `zx_socket_shutdown(s, 0)`
    ///   reaches -- shut the peer down in **both** directions, so a call that
    ///   asks for nothing killed the other end.
    pub fn shutdown(&self, read: bool, write: bool) -> ZxResult {
        self.shutdown_self(read, write)?;
        if let Some(peer) = self.peer.upgrade() {
            peer.shutdown_self(write, read)?;
        }
        Ok(())
    }

    /// Change the write disposition of this endpoint and/or its peer.
    /// `Some(true)` disables writes, `Some(false)` enables them, and `None`
    /// leaves that endpoint unchanged.
    pub fn set_disposition(
        &self,
        disposition: Option<bool>,
        peer_disposition: Option<bool>,
    ) -> ZxResult {
        let peer = self.peer.upgrade();

        // Validate both changes before applying either one.
        if disposition == Some(false) {
            if let Some(peer) = &peer {
                if peer
                    .base
                    .signal()
                    .contains(Signal::SOCKET_PEER_WRITE_DISABLED)
                    && !peer.inner.lock().data.is_empty()
                {
                    return Err(ZxError::BAD_STATE);
                }
            }
        }
        if peer_disposition == Some(false)
            && self
                .base
                .signal()
                .contains(Signal::SOCKET_PEER_WRITE_DISABLED)
            && !self.inner.lock().data.is_empty()
        {
            return Err(ZxError::BAD_STATE);
        }

        if let Some(disabled) = disposition {
            if disabled {
                self.base
                    .signal_change(Signal::WRITABLE, Signal::SOCKET_WRITE_DISABLED);
            } else {
                self.base
                    .signal_change(Signal::SOCKET_WRITE_DISABLED, Signal::WRITABLE);
            }
            if let Some(peer) = &peer {
                peer.inner.lock().read_disabled = disabled;
                if disabled {
                    peer.base.signal_set(Signal::SOCKET_PEER_WRITE_DISABLED);
                } else {
                    peer.base.signal_clear(Signal::SOCKET_PEER_WRITE_DISABLED);
                }
            }
        }

        if let Some(disabled) = peer_disposition {
            self.inner.lock().read_disabled = disabled;
            if let Some(peer) = &peer {
                if disabled {
                    peer.base
                        .signal_change(Signal::WRITABLE, Signal::SOCKET_WRITE_DISABLED);
                    self.base.signal_set(Signal::SOCKET_PEER_WRITE_DISABLED);
                } else {
                    peer.base
                        .signal_change(Signal::SOCKET_WRITE_DISABLED, Signal::WRITABLE);
                    self.base.signal_clear(Signal::SOCKET_PEER_WRITE_DISABLED);
                }
            }
        }
        Ok(())
    }

    fn shutdown_self(&self, read: bool, write: bool) -> ZxResult {
        let mut set = Signal::empty();
        let mut clear = Signal::empty();
        {
            let mut inner = self.inner.lock();
            if read {
                inner.read_disabled = true;
                set |= Signal::SOCKET_PEER_WRITE_DISABLED;
            }
        }
        if write {
            clear |= Signal::WRITABLE;
            set |= Signal::SOCKET_WRITE_DISABLED;
        }
        // Outside the lock, as in `read` and `write_data`.
        self.base.signal_change(clear, set);
        Ok(())
    }

    /// Set the read threshold of the socket.
    ///
    /// When the bytes queued on the socket (available for reading) is equal to
    /// or greater than this value, the **SOCKET_READ_THRESHOLD** signal is asserted.
    /// Read threshold signalling is disabled by default (and when set, writing
    /// a value of 0 for this property disables it).
    pub fn set_read_threshold(&self, threshold: usize) -> ZxResult {
        if threshold > SOCKET_SIZE {
            return Err(ZxError::INVALID_ARGS);
        }
        // Under the lock, as in `read` and `write_data`.
        let mut inner = self.inner.lock();
        inner.read_threshold = threshold;
        if threshold > 0 && inner.data.len() >= threshold {
            self.base.signal_set(Signal::SOCKET_READ_THRESHOLD);
        } else {
            self.base.signal_clear(Signal::SOCKET_READ_THRESHOLD);
        }
        Ok(())
    }

    /// Set the write threshold of the socket.
    ///
    /// When the space available for writing on the socket is equal to or
    /// greater than this value, the **SOCKET_WRITE_THRESHOLD** signal is asserted.
    /// Write threshold signalling is disabled by default (and when set, writing a
    /// value of 0 for this property disables it).
    pub fn set_write_threshold(&self, threshold: usize) -> ZxResult {
        let peer = self.peer.upgrade().ok_or(ZxError::PEER_CLOSED)?;
        if threshold > SOCKET_SIZE {
            return Err(ZxError::INVALID_ARGS);
        }
        // Decided and changed under the peer's lock, where the room is and
        // where `read` and `write_data` change this signal.
        let peer_inner = peer.inner.lock();
        self.write_threshold.store(threshold, Ordering::Relaxed);
        if threshold == 0 {
            self.base.signal_clear(Signal::SOCKET_WRITE_THRESHOLD);
        } else if SOCKET_SIZE - peer_inner.data.len() >= threshold {
            self.base.signal_set(Signal::SOCKET_WRITE_THRESHOLD);
        } else {
            self.base.signal_clear(Signal::SOCKET_WRITE_THRESHOLD);
        }
        Ok(())
    }

    /// Get the read and write thresholds of the socket.
    pub fn get_rx_tx_threshold(&self) -> (usize, usize) {
        let read_threshold = self.inner.lock().read_threshold;
        (read_threshold, self.write_threshold.load(Ordering::Relaxed))
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        if let Some(peer) = self.peer.upgrade() {
            peer.signal_change(Signal::WRITABLE, Signal::PEER_CLOSED);
        }
    }
}

/// The information of a socket
#[repr(C)]
#[derive(Debug, Eq, PartialEq)]
pub struct SocketInfo {
    options: u32,
    padding1: u32,
    rx_buf_max: u64,
    rx_buf_size: u64,
    rx_buf_available: u64,
    tx_buf_max: u64,
    tx_buf_size: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;
    use core::sync::atomic::{AtomicBool, Ordering};

    /// Both ends of a socket used at once must not wedge. A socket is
    /// bidirectional, so each side writes its own endpoint and reads it: that
    /// is the ordinary duplex pattern, one thread per end.
    ///
    /// `write` held the PEER's `inner` and then took its own, while `read` and
    /// `get_info` took their own and then the peer's. So `end0.write` wanted
    /// (end1, end0) and `end1.write` wanted (end0, end1) -- the same two spin
    /// locks in opposite orders, and neither thread ever let go. They are
    /// taken with interrupts off, so it is not a slow path, it is two CPUs
    /// that never come back.
    ///
    /// The watchdog is the point: with the orders crossed this test **hangs**,
    /// and a hang says nothing. The timeout turns it into a failure with a
    /// name on it.
    #[test]
    fn both_ends_of_a_socket_used_at_once_do_not_wedge() {
        use std::sync::mpsc;
        use std::time::Duration;

        // The crossed orders wedge on the first round that takes both
        // branches, so the count is only margin. It was 50_000 with a 30 s
        // budget, which is the shape that reddened master on a loaded machine.
        const ROUNDS: usize = 5_000;
        let (end0, end1) = Socket::create(0).unwrap();
        // Thresholds on both ends, so every round takes the branches that
        // used to want the other endpoint's lock.
        for end in [&end0, &end1] {
            end.set_read_threshold(1).unwrap();
            end.set_write_threshold(1).unwrap();
        }

        let (done, finished) = mpsc::channel();
        let ends = [end0, end1].map(|end| {
            let done = done.clone();
            std::thread::spawn(move || {
                let mut buf = [0u8; 8];
                for _ in 0..ROUNDS {
                    let _ = end.write(b"xyz");
                    let _ = end.read(false, &mut buf);
                    let _ = end.get_info();
                }
                let _ = done.send(());
            })
        });

        for _ in 0..2 {
            finished
                .recv_timeout(Duration::from_secs(300))
                .expect("the two ends of one socket deadlocked");
        }
        for end in ends {
            end.join().unwrap();
        }
    }

    /// The buffer the syscall layer allocates for a read is bounded by the
    /// socket and not by what the caller asked for. The bug: `sys_socket_read`
    /// sized it with `count` straight from userspace, an allocation that cannot
    /// fail, so a caller with a large mapping of its own could ask the kernel
    /// for that much and panic it.
    #[test]
    fn a_read_buffer_is_never_larger_than_the_socket_itself() {
        assert_eq!(Socket::read_buffer_len(0), 0);
        assert_eq!(Socket::read_buffer_len(1), 1);
        assert_eq!(Socket::read_buffer_len(SOCKET_SIZE), SOCKET_SIZE);
        for count in [SOCKET_SIZE + 1, 1 << 30, usize::MAX] {
            assert_eq!(
                Socket::read_buffer_len(count),
                SOCKET_SIZE,
                "a count of {:#x} was not bounded by the socket",
                count
            );
        }
    }

    /// The clamp is sound only because a read can never hand back more than the
    /// socket holds: a write of twice the capacity keeps exactly the capacity,
    /// so nothing past it was ever there to read.
    #[test]
    fn the_socket_never_holds_more_than_the_clamp_allows() {
        let (end0, end1) = Socket::create(0).unwrap();
        assert_eq!(end0.write(&[7u8; SOCKET_SIZE * 2]).unwrap(), SOCKET_SIZE);
        let mut buf = vec![0u8; Socket::read_buffer_len(usize::MAX)];
        assert_eq!(end1.read(false, &mut buf).unwrap(), SOCKET_SIZE);
        assert_eq!(
            end1.read(false, &mut buf).unwrap_err(),
            ZxError::SHOULD_WAIT
        );
    }

    /// What a write would take off the user's buffer, asked at each of the
    /// three lines that answer it: the largest count there is, the socket's
    /// own size, and the room left in the peer. A stream takes what fits and
    /// says so; a datagram is all or nothing, and its two refusals are not
    /// the same answer to a caller -- `OUT_OF_RANGE` is a buffer that will
    /// never fit, `SHOULD_WAIT` is one that would fit in an empty socket.
    #[test]
    fn what_a_write_would_take_is_measured_at_each_of_its_three_lines() {
        let (end0, _end1) = Socket::create(0).unwrap();
        // The count is a `u32` to the caller: the largest one there is still
        // names a write -- of as much of it as fits -- and one more names
        // nothing at all.
        assert_eq!(end0.write_size(u32::MAX as usize), Ok(SOCKET_SIZE));
        assert_eq!(
            end0.write_size(u32::MAX as usize + 1),
            Err(ZxError::INVALID_ARGS)
        );
        assert_eq!(end0.write(&[7u8; 1024]), Ok(1024));
        let rest = SOCKET_SIZE - 1024;
        assert_eq!(end0.write_size(rest), Ok(rest), "exactly the room left");
        assert_eq!(
            end0.write_size(rest + 1),
            Ok(rest),
            "a stream takes the room there is and leaves the rest"
        );

        let (end0, _end1) = Socket::create(1).unwrap();
        assert_eq!(end0.write_size(SOCKET_SIZE), Ok(SOCKET_SIZE));
        assert_eq!(
            end0.write_size(SOCKET_SIZE + 1),
            Err(ZxError::OUT_OF_RANGE),
            "a datagram longer than the socket will never fit"
        );
        assert_eq!(end0.write(&[7u8; 1024]), Ok(1024));
        let rest = SOCKET_SIZE - 1024;
        assert_eq!(end0.write_size(rest), Ok(rest), "exactly the room left");
        assert_eq!(
            end0.write_size(rest + 1),
            Err(ZxError::SHOULD_WAIT),
            "a datagram is all or nothing"
        );
    }

    /// A write takes the room there is: a stream fills it and says how much
    /// it took, a datagram that does not fit takes nothing at all and leaves
    /// the socket exactly as it was. Both are measured with room left over --
    /// a FULL socket is refused one line earlier, where the clamp and the
    /// refusal cannot be told apart.
    #[test]
    fn a_write_takes_the_room_there_is_and_a_datagram_that_does_not_fit_takes_none() {
        let (end0, end1) = Socket::create(0).unwrap();
        end0.write(&[1u8; SOCKET_SIZE - 1024]).unwrap();
        assert_eq!(
            end0.write(&[2u8; 2048]),
            Ok(1024),
            "a stream takes the room there is"
        );
        assert_eq!(end1.get_info().rx_buf_size as usize, SOCKET_SIZE);
        assert_eq!(end1.get_info().rx_buf_available as usize, SOCKET_SIZE);

        let (end0, end1) = Socket::create(1).unwrap();
        end0.write(&[1u8; SOCKET_SIZE - 1024]).unwrap();
        assert_eq!(
            end0.write(&[2u8; 2048]),
            Err(ZxError::SHOULD_WAIT),
            "a datagram that does not fit must wait, not be cut short"
        );
        assert_eq!(
            end1.get_info().rx_buf_size as usize,
            SOCKET_SIZE - 1024,
            "a refused datagram left bytes behind"
        );
        // And the one that fits exactly goes in.
        assert_eq!(end0.write(&[3u8; 1024]), Ok(1024));
        assert_eq!(end1.get_info().rx_buf_size as usize, SOCKET_SIZE);
    }

    /// A threshold signal says "at least this much": it goes away when the
    /// count falls BELOW the threshold, not when it reaches it. The tests
    /// above cross each threshold in one step from above to below, where
    /// reaching it and passing it are the same write and the same read.
    #[test]
    fn a_threshold_signal_stands_while_the_count_is_still_at_the_threshold() {
        let (end0, _end1) = Socket::create(0).unwrap();
        end0.set_write_threshold(10).unwrap();
        assert!(end0.signal().contains(Signal::SOCKET_WRITE_THRESHOLD));
        // Room of exactly ten is still room for ten.
        end0.write(&[0; SOCKET_SIZE - 10]).unwrap();
        assert!(
            end0.signal().contains(Signal::SOCKET_WRITE_THRESHOLD),
            "ten bytes of room stopped being room for ten"
        );
        end0.write(&[0; 1]).unwrap();
        assert!(!end0.signal().contains(Signal::SOCKET_WRITE_THRESHOLD));

        let (end0, end1) = Socket::create(0).unwrap();
        end1.set_read_threshold(10).unwrap();
        end0.write(&[0; 11]).unwrap();
        assert!(end1.signal().contains(Signal::SOCKET_READ_THRESHOLD));
        // Ten bytes left to read are still ten bytes to read.
        assert_eq!(end1.read(false, &mut [0; 1]), Ok(1));
        assert!(
            end1.signal().contains(Signal::SOCKET_READ_THRESHOLD),
            "ten bytes to read stopped being ten to read"
        );
        assert_eq!(end1.read(false, &mut [0; 1]), Ok(1));
        assert!(!end1.signal().contains(Signal::SOCKET_READ_THRESHOLD));

        // And a threshold SET to exactly the room there is asserts at once:
        // "equal to or greater than this value" is what the property says.
        let (end0, _end1) = Socket::create(0).unwrap();
        end0.write(&[0; SOCKET_SIZE - 10]).unwrap();
        end0.set_write_threshold(10).unwrap();
        assert!(
            end0.signal().contains(Signal::SOCKET_WRITE_THRESHOLD),
            "room for exactly ten is room for ten"
        );
        end0.write(&[0; 1]).unwrap();
        end0.set_write_threshold(10).unwrap();
        assert!(!end0.signal().contains(Signal::SOCKET_WRITE_THRESHOLD));
    }

    #[test]
    fn test_basics() {
        assert_eq!(Socket::create(1 << 10).unwrap_err(), ZxError::INVALID_ARGS);
        assert_eq!(
            Socket::create(SocketFlags::SOCKET_PEEK.bits).unwrap_err(),
            ZxError::INVALID_ARGS
        );
        let (end0, end1) = Socket::create(1).unwrap();
        assert!(Arc::ptr_eq(
            &end0.peer().unwrap().downcast_arc().unwrap(),
            &end1
        ));
        assert_eq!(end0.related_koid(), end1.id());

        drop(end1);
        assert_eq!(end0.peer().unwrap_err(), ZxError::PEER_CLOSED);
        assert_eq!(end0.related_koid(), 0);
    }

    #[test]
    fn test_stream() {
        let (end0, end1) = Socket::create(0).unwrap();

        // empty read & write
        assert_eq!(
            end0.read(false, &mut [0; 10]).unwrap_err(),
            ZxError::SHOULD_WAIT
        );
        assert_eq!(end0.write(&[]).unwrap(), 0);

        assert_eq!(end0.write(&[1, 2, 3]), Ok(3));
        let mut buf = [0u8; 4];
        assert_eq!(end1.read(true, &mut buf).unwrap(), 3);
        assert_eq!(buf, [1, 2, 3, 0]);
        buf = [0; 4];
        // can read again
        assert_eq!(end1.read(true, &mut buf).unwrap(), 3);
        assert_eq!(buf, [1, 2, 3, 0]);
        assert_eq!(
            end0.get_info(),
            SocketInfo {
                options: 0,
                padding1: 0,
                rx_buf_max: SOCKET_SIZE as _,
                rx_buf_size: 0,
                rx_buf_available: 0,
                tx_buf_max: SOCKET_SIZE as _,
                tx_buf_size: 3,
            }
        );

        // use a small buffer now
        let mut buf = [0u8; 2];
        assert_eq!(end1.read(true, &mut buf).unwrap(), 2);
        assert_eq!(buf, [1, 2]);
        // consume
        assert_eq!(end1.read(false, &mut buf).unwrap(), 2);
        assert_eq!(buf, [1, 2]);
        assert_eq!(end1.read(false, &mut buf).unwrap(), 1);
        assert_eq!(buf, [3, 2]);

        end1.write(&[111, 233, 222]).unwrap();
        assert_eq!(
            end0.get_info(),
            SocketInfo {
                options: 0,
                padding1: 0,
                rx_buf_max: SOCKET_SIZE as _,
                rx_buf_size: 3,
                rx_buf_available: 3,
                tx_buf_max: SOCKET_SIZE as _,
                tx_buf_size: 0,
            }
        );

        // write much data
        assert_eq!(end0.write(&[0; SOCKET_SIZE * 2]).unwrap(), SOCKET_SIZE);
        assert_eq!(end0.write(&[0; 1]).unwrap_err(), ZxError::SHOULD_WAIT);
        // A zero-length write still succeeds when the peer is full.
        assert_eq!(end0.write(&[]).unwrap(), 0);
        assert_eq!(end0.write_size(0).unwrap(), 0);
        assert!(!end0.signal().contains(Signal::WRITABLE));
        end1.read(false, &mut [0; 1]).unwrap();
        assert!(end0.signal().contains(Signal::WRITABLE));
    }

    #[test]
    fn test_datagram() {
        let (end0, end1) = Socket::create(1).unwrap();

        // empty read & write
        assert_eq!(
            end0.read(false, &mut [0; 10]).unwrap_err(),
            ZxError::SHOULD_WAIT
        );
        // Zero-length write is Ok(0), even for datagram (Fuchsia allows size 0).
        assert_eq!(end0.write(&[]).unwrap(), 0);

        assert_eq!(end0.write(&[1, 2, 3]), Ok(3));
        assert_eq!(end0.write(&[4, 5, 6, 7]), Ok(4));

        let mut buf = [0u8; 4];
        assert_eq!(end1.read(true, &mut []).unwrap(), 0);
        assert_eq!(end1.read(true, &mut buf).unwrap(), 3);
        assert_eq!(buf, [1, 2, 3, 0]);
        buf = [0; 4];
        // can read again
        assert_eq!(end1.read(true, &mut buf).unwrap(), 3);
        assert_eq!(buf, [1, 2, 3, 0]);
        assert_eq!(
            end0.get_info(),
            SocketInfo {
                options: SocketFlags::DATAGRAM.bits,
                padding1: 0,
                rx_buf_max: SOCKET_SIZE as _,
                rx_buf_size: 0,
                rx_buf_available: 0,
                tx_buf_max: SOCKET_SIZE as _,
                tx_buf_size: 7,
            }
        );
        assert_eq!(
            end1.get_info(),
            SocketInfo {
                options: SocketFlags::DATAGRAM.bits,
                padding1: 0,
                rx_buf_max: SOCKET_SIZE as _,
                rx_buf_size: 7,
                rx_buf_available: 3,
                tx_buf_max: SOCKET_SIZE as _,
                tx_buf_size: 0,
            }
        );

        // use a small buffer now
        let mut buf = [0u8; 2];
        assert_eq!(end1.read(true, &mut buf).unwrap(), 2);
        assert_eq!(buf, [1, 2]);
        // consume
        assert_eq!(end1.read(false, &mut buf).unwrap(), 2);
        assert_eq!(buf, [1, 2]);
        assert_eq!(end1.read(false, &mut buf).unwrap(), 2);
        assert_eq!(buf, [4, 5]);

        // write much data
        let (end0, end1) = Socket::create(1).unwrap();
        assert_eq!(
            end0.write(&[0; SOCKET_SIZE * 2]).unwrap_err(),
            ZxError::OUT_OF_RANGE
        );
        assert_eq!(end0.write(&[0; SOCKET_SIZE]).unwrap(), SOCKET_SIZE);
        assert!(!end0.signal().contains(Signal::WRITABLE));
        end1.read(false, &mut [0; 1]).unwrap();
        assert!(end0.signal().contains(Signal::WRITABLE));
    }

    #[test]
    fn test_threshold() {
        let (end0, end1) = Socket::create(0).unwrap();
        assert_eq!(end0.get_rx_tx_threshold(), (0, 0));

        // write
        assert_eq!(
            end0.set_write_threshold(SOCKET_SIZE * 2).unwrap_err(),
            ZxError::INVALID_ARGS
        );
        // have space when setting threshold
        assert!(end0.set_write_threshold(10).is_ok());
        assert!(end0.signal().contains(Signal::SOCKET_WRITE_THRESHOLD));
        assert_eq!(end0.get_rx_tx_threshold(), (0, 10));
        end0.write(&[0; SOCKET_SIZE - 9]).unwrap();
        assert!(!end0.signal().contains(Signal::SOCKET_WRITE_THRESHOLD));
        // no space when setting threshold
        assert!(end0.set_write_threshold(20).is_ok());
        assert!(!end0.signal().contains(Signal::SOCKET_WRITE_THRESHOLD));
        end1.read(false, &mut [0; 10]).unwrap();
        assert!(!end0.signal().contains(Signal::SOCKET_WRITE_THRESHOLD));
        end1.read(false, &mut [0; 1]).unwrap();
        assert!(end0.signal().contains(Signal::SOCKET_WRITE_THRESHOLD));
        // disable threshold
        assert!(end0.set_write_threshold(0).is_ok());
        assert!(!end0.signal().contains(Signal::SOCKET_WRITE_THRESHOLD));

        // read
        assert_eq!(
            end0.set_read_threshold(SOCKET_SIZE * 2).unwrap_err(),
            ZxError::INVALID_ARGS
        );
        // have data when setting threshold
        end1.write(&[0; 10]).unwrap();
        assert!(end0.set_read_threshold(10).is_ok());
        assert!(end0.signal().contains(Signal::SOCKET_READ_THRESHOLD));
        assert_eq!(end0.get_rx_tx_threshold(), (10, 0));
        end0.read(false, &mut [0; 1]).unwrap();
        assert!(!end0.signal().contains(Signal::SOCKET_READ_THRESHOLD));
        // no data when setting threshold
        end0.read(false, &mut [0; 10]).unwrap();
        assert!(end0.set_read_threshold(20).is_ok());
        assert!(!end0.signal().contains(Signal::SOCKET_WRITE_THRESHOLD));
        end1.write(&[0; 10]).unwrap();
        assert!(!end0.signal().contains(Signal::SOCKET_READ_THRESHOLD));
        end1.write(&[0; 10]).unwrap();
        assert!(end0.signal().contains(Signal::SOCKET_READ_THRESHOLD));
        // disable threshold
        assert!(end0.set_read_threshold(0).is_ok());
        assert!(!end0.signal().contains(Signal::SOCKET_READ_THRESHOLD));
    }

    #[test]
    fn test_shutdown() {
        let (end0, end1) = Socket::create(0).unwrap();
        end0.write(&[0; 10]).unwrap();

        assert!(end1.shutdown(true, false).is_ok());
        assert_eq!(end0.write(&[0; 1]).unwrap_err(), ZxError::BAD_STATE);
        assert!(!end0.signal().contains(Signal::WRITABLE));
        // buffered data can be read
        assert!(end1.signal().contains(Signal::READABLE));
        assert_eq!(end1.read(false, &mut [0; 20]).unwrap(), 10);
        // no more data
        assert!(!end1.signal().contains(Signal::READABLE));
        assert_eq!(
            end1.read(false, &mut [0; 20]).unwrap_err(),
            ZxError::BAD_STATE
        );
        // the opposite direction is still okay
        assert_eq!(end1.write(&[0; 1]).unwrap(), 1);
        assert_eq!(end0.read(false, &mut [0; 10]).unwrap(), 1);
    }

    #[test]
    /// Shutting both directions down has to reach the peer, and it used to
    /// reach nothing: the two flags were negated instead of crossed, so
    /// `(true, true)` became `(false, false)` at the peer. A peer parked in a
    /// write then had nothing to wake it and no signal to tell it why.
    fn shutting_down_both_directions_tells_the_peer_too() {
        let (end0, end1) = Socket::create(0).unwrap();
        end1.write(&[0; 10]).unwrap();

        end0.shutdown(true, true).unwrap();

        assert!(!end0.signal().contains(Signal::WRITABLE));
        assert!(end0.signal().contains(Signal::SOCKET_WRITE_DISABLED));
        assert!(end0.signal().contains(Signal::SOCKET_PEER_WRITE_DISABLED));

        assert!(
            !end1.signal().contains(Signal::WRITABLE),
            "the peer must not still look writable",
        );
        assert!(
            end1.signal().contains(Signal::SOCKET_WRITE_DISABLED),
            "nothing this end writes can be read any more",
        );
        assert!(
            end1.signal().contains(Signal::SOCKET_PEER_WRITE_DISABLED),
            "and nothing more is coming from the other one",
        );
        assert_eq!(end1.write(&[0; 1]).unwrap_err(), ZxError::BAD_STATE);

        // What was already buffered is still readable, as after a one-sided
        // shutdown, and the end of it is `BAD_STATE` rather than a wait.
        assert_eq!(end0.read(false, &mut [0; 20]).unwrap(), 10);
        assert_eq!(
            end0.read(false, &mut [0; 20]).unwrap_err(),
            ZxError::BAD_STATE,
        );
    }

    #[test]
    /// And the other end of the same mistake: asking for neither direction
    /// negated to "both" at the peer, so `zx_socket_shutdown(s, 0)` -- which
    /// the syscall let through -- shut the other end down completely.
    fn a_shutdown_of_neither_direction_shuts_nothing_down() {
        let (end0, end1) = Socket::create(0).unwrap();
        end0.shutdown(false, false).unwrap();

        for (name, end) in [("end0", &end0), ("end1", &end1)] {
            assert!(end.signal().contains(Signal::WRITABLE), "{}", name);
            assert!(
                !end.signal().contains(Signal::SOCKET_WRITE_DISABLED),
                "{}",
                name,
            );
            assert!(
                !end.signal().contains(Signal::SOCKET_PEER_WRITE_DISABLED),
                "{}",
                name,
            );
        }
        assert_eq!(end0.write(&[0; 4]).unwrap(), 4);
        assert_eq!(end1.read(false, &mut [0; 4]).unwrap(), 4);
        assert_eq!(end1.write(&[0; 4]).unwrap(), 4);
        assert_eq!(end0.read(false, &mut [0; 4]).unwrap(), 4);
    }

    #[test]
    /// Draining a full socket makes room, and room is not permission: the
    /// only place `WRITABLE` is ever re-asserted is the read that empties a
    /// full socket, and it did so even for an end whose writes had been shut
    /// down. A peer parked on `WRITABLE` was then woken to a `write` that can
    /// only answer `BAD_STATE`.
    fn a_read_that_makes_room_does_not_make_a_shut_down_end_writable() {
        let (end0, end1) = Socket::create(0).unwrap();

        // Fill it from end0, so end1 holds a full buffer.
        let full = vec![0u8; SOCKET_SIZE];
        assert_eq!(end0.write(&full).unwrap(), SOCKET_SIZE);
        assert!(!end0.signal().contains(Signal::WRITABLE), "no room left");

        // Then shut writing down on end0, and drain from end1.
        end0.shutdown(false, true).unwrap();
        assert!(end0.signal().contains(Signal::SOCKET_WRITE_DISABLED));
        assert_eq!(
            end1.read(false, &mut vec![0u8; SOCKET_SIZE]).unwrap(),
            SOCKET_SIZE
        );

        assert!(
            !end0.signal().contains(Signal::WRITABLE),
            "there is room again, but this end may not write",
        );
        assert_eq!(end0.write(&[0; 1]).unwrap_err(), ZxError::BAD_STATE);
    }

    #[test]
    /// `write` reads the writer's `SOCKET_WRITE_DISABLED` signal and only then
    /// pushes into the peer's buffer, and those are two different locks. A
    /// `shutdown` landing in between used to let that write through, so bytes
    /// entered the socket after `zx_socket_shutdown` had already returned.
    ///
    /// This is the state such a writer arrives in: the shutdown is complete,
    /// and the push itself has to be the one to refuse.
    fn a_write_that_outlived_a_shutdown_is_refused_by_the_buffer_itself() {
        let (end0, end1) = Socket::create(0).unwrap();
        end0.shutdown(false, true).unwrap();

        // What `end0.write` reaches once the shutdown is done, whatever it saw
        // of the signal word on its way here.
        assert_eq!(
            end1.write_data(b"x", None, None).unwrap_err(),
            ZxError::BAD_STATE
        );
        assert_eq!(
            end1.read(false, &mut [0u8; 8]).unwrap_err(),
            ZxError::BAD_STATE,
            "nothing arrived, and this end reads no more",
        );

        // And the reader's own shutdown closes the same door.
        let (end0, end1) = Socket::create(0).unwrap();
        end1.shutdown(true, false).unwrap();
        assert_eq!(
            end1.write_data(b"x", None, None).unwrap_err(),
            ZxError::BAD_STATE
        );
        drop(end0);
    }

    /// Runs `body` on its own thread and turns a wedge or a panicked
    /// participant into a named failure: a test that hangs says nothing, and
    /// these put two threads inside one endpoint on purpose.
    ///
    /// The limit is deliberately far longer than the work: it is here to give a
    /// wedge a name, not to measure anything. It was 30 s, which on this
    /// machine left the round counts below an eightfold margin -- and the unit
    /// test thread hit it on master, deterministically, twice, on a machine
    /// running other suites at the same time. A clock threshold a green run can
    /// approach is a test that fails for being on a busy machine.
    fn with_watchdog(what: &str, body: impl FnOnce() + Send + 'static) {
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            body();
            let _ = done.send(());
        });
        if finished
            .recv_timeout(core::time::Duration::from_secs(300))
            .is_err()
        {
            panic!("{}", what);
        }
    }

    #[test]
    /// Two threads reading one endpoint, kept on the boundary: the writer only
    /// sends the next datagram once the socket is empty again, so the readers
    /// are nearly always racing over the last one. The look and the take used
    /// to be two separate holds of the lock, so both got past "the socket is
    /// not empty" and the loser popped a `datagram_len` queue the winner had
    /// already drained -- an `unwrap` on `None`, which **panics the kernel**.
    fn two_threads_reading_one_datagram_socket_do_not_panic() {
        with_watchdog("a reader panicked the kernel or wedged", || {
            // Measured on a loaded machine with these numbers: 2049 of the
            // 20_000 writes in 34,8 s, which is 1,9 times the worst detection
            // seen there (1060) -- so the cap is what sets the margin now, and
            // 45 s rather than 30 is the difference between two times and three
            // on a machine busier still. The check is every 64 rounds because
            // at 59 rounds a second every 256 was four seconds of slack over
            // the cap.
            //
            // Rounds are opportunities for the race and the clock is the cap,
            // because the two are not the same thing here: the readers spin on
            // this socket's lock without ever yielding, so the writer's rate
            // depends on the machine. It gets the lock hundreds of thousands of
            // times a second on an idle one and 40-70 times a second on a
            // loaded one, where 20_000 rounds took over five minutes and blew
            // even a 300 s watchdog. So keep the count -- with the locks split
            // again the reader dies around write 200 to 5000, and 3_000 rounds
            // were not enough here -- and stop early on time instead.
            //
            // Yielding in the readers is not the answer: it takes them out of
            // `read` at the same time and the race stops happening at all.
            use std::time::{Duration, Instant};
            const ROUNDS: usize = 20_000;
            const CAP: Duration = Duration::from_secs(45);
            let (writer, reader) = Socket::create(SocketFlags::DATAGRAM.bits()).unwrap();
            let stop = Arc::new(AtomicBool::new(false));

            let readers: Vec<_> = (0..2)
                .map(|_| {
                    let reader = reader.clone();
                    let stop = stop.clone();
                    std::thread::spawn(move || {
                        let mut buf = [0u8; 4];
                        while !stop.load(Ordering::Relaxed) {
                            let _ = reader.read(false, &mut buf);
                        }
                    })
                })
                .collect();

            // No throttle: the readers drain faster than one writer fills,
            // so the queue sits at nought or one datagram and every read is at
            // the boundary.
            let started = Instant::now();
            for round in 0..ROUNDS {
                let _ = writer.write(&[1, 2, 3, 4]);
                if round % 64 == 0 && started.elapsed() > CAP {
                    break;
                }
            }
            stop.store(true, Ordering::Relaxed);
            for (i, r) in readers.into_iter().enumerate() {
                assert!(r.join().is_ok(), "reader {} panicked the kernel", i);
            }
        });
    }

    #[test]
    /// And the same two steps on the way in, on the same boundary: the socket
    /// is held with room for about one chunk while two writers write one each.
    /// Both used to measure the free room, let go, and write it, so the buffer
    /// went past `SOCKET_SIZE` -- after which every `SOCKET_SIZE -
    /// data.len()` underflows and the socket reports room for the rest of the
    /// address space.
    fn two_threads_writing_one_socket_do_not_overrun_it() {
        with_watchdog("a writer overran the socket or wedged", || {
            // Rounds for the opportunities, the clock for the cap: see the
            // note on the reading test above, the two writers here spin on the
            // same lock this loop needs.
            use std::time::{Duration, Instant};
            const ROUNDS: usize = 20_000;
            const CAP: Duration = Duration::from_secs(45);
            const CHUNK: usize = 1024;
            let (writer, reader) = Socket::create(0).unwrap();
            let stop = Arc::new(AtomicBool::new(false));

            // Filled so that only about one chunk of room is ever free.
            assert_eq!(
                writer.write(&vec![0u8; SOCKET_SIZE - CHUNK]).unwrap(),
                SOCKET_SIZE - CHUNK,
            );

            let writers: Vec<_> = (0..2)
                .map(|_| {
                    let writer = writer.clone();
                    let stop = stop.clone();
                    std::thread::spawn(move || {
                        let chunk = vec![0u8; CHUNK];
                        while !stop.load(Ordering::Relaxed) {
                            let _ = writer.write(&chunk);
                        }
                    })
                })
                .collect();

            let mut drain = vec![0u8; CHUNK];
            let started = Instant::now();
            for round in 0..ROUNDS {
                if round % 64 == 0 && started.elapsed() > CAP {
                    break;
                }
                let held = reader.get_info().rx_buf_size as usize;
                assert!(
                    held <= SOCKET_SIZE,
                    "{} bytes in a socket that holds {}",
                    held,
                    SOCKET_SIZE,
                );
                if held > SOCKET_SIZE - CHUNK {
                    let _ = reader.read(false, &mut drain);
                }
            }
            stop.store(true, Ordering::Relaxed);
            for (i, w) in writers.into_iter().enumerate() {
                assert!(w.join().is_ok(), "writer {} overran the socket", i);
            }
        });
    }

    /// One writer that waits for `WRITABLE`, one reader that waits for
    /// `READABLE`, each only ever woken by the other. `write` used to clear
    /// the writer's `WRITABLE` after letting go of the lock that measured the
    /// room, and `read` to clear `READABLE` after letting go of the one that
    /// saw the buffer empty: a read (or a write) landing in between set the
    /// signal, the late clear took it back, and each side then waited for a
    /// signal that never came -- with room, or data, right there.
    fn signals_follow_a_concurrent_reader_and_writer(prefill: usize, chunk: usize, read: usize) {
        use std::time::{Duration, Instant};
        // Racy by nature: on master this fails most runs at 100k.
        const ROUNDS: usize = 400_000;
        const STALL: Duration = Duration::from_secs(20);
        let (writer, reader) = Socket::create(0).unwrap();
        writer.write(&vec![0u8; prefill]).unwrap();
        fn wait(socket: &Socket, signal: Signal, what: &str) {
            let since = Instant::now();
            while !socket.signal().contains(signal) {
                if since.elapsed() > STALL {
                    panic!("{}", what);
                }
                std::thread::yield_now();
            }
        }
        let w = std::thread::spawn(move || {
            let data = vec![0u8; chunk];
            for _ in 0..ROUNDS {
                wait(
                    &writer,
                    Signal::WRITABLE,
                    "WRITABLE was lost with room in the socket",
                );
                writer.write(&data).unwrap();
            }
            writer
        });
        let mut buf = vec![0u8; read];
        let mut total = 0;
        while total < ROUNDS * chunk {
            wait(
                &reader,
                Signal::READABLE,
                "READABLE was lost with data in the socket",
            );
            total += reader.read(false, &mut buf).unwrap();
        }
        drop(w.join().expect("the writer"));
    }

    #[test]
    fn a_write_that_fills_the_socket_does_not_take_back_writable_from_a_read() {
        with_watchdog("the socket's signals wedged", || {
            // Kept full: every write fills it, every read makes room.
            signals_follow_a_concurrent_reader_and_writer(SOCKET_SIZE - 64, 64, 64)
        });
    }

    #[test]
    fn a_read_that_empties_the_socket_does_not_take_back_readable_from_a_write() {
        with_watchdog("the socket's signals wedged", || {
            // Kept empty: every read drains it, every write fills one byte.
            signals_follow_a_concurrent_reader_and_writer(0, 1, 4096)
        });
    }

    /// Bytes charged to their writer's account are held while they are in
    /// the buffer: `NO_MEMORY` and nothing written past the limit, given
    /// back as they are read (a datagram whole, however much of it fits),
    /// and given back with the buffer when its endpoint dies.
    #[test]
    fn charged_bytes_are_given_back_on_read_and_on_the_endpoints_death() {
        use crate::object::test_account::TestAccount;
        let account = TestAccount::with_limit(100);
        let to = || Some(account.clone() as Arc<dyn QueueAccount>);
        let (writer, reader) = Socket::create(0).unwrap();
        assert_eq!(writer.write_charged(&[1; 60], to()), Ok(60));
        assert_eq!(
            writer.write_charged(&[2; 60], to()),
            Err(ZxError::NO_MEMORY)
        );
        assert_eq!(reader.get_info().rx_buf_size, 60, "nothing was written");
        writer.write(&[3; 10]).unwrap();
        let mut buf = [0u8; 50];
        assert_eq!(reader.read(true, &mut buf), Ok(50));
        assert_eq!(account.charged(), 60, "a peek gives nothing back");
        assert_eq!(reader.read(false, &mut buf), Ok(50));
        assert_eq!(account.charged(), 10, "a read gives back what it took");
        assert_eq!(reader.read(false, &mut buf), Ok(20));
        assert_eq!(account.charged(), 0);
        writer.write_charged(&[4; 30], to()).unwrap();
        drop(reader);
        assert_eq!(account.charged(), 0, "the endpoint's death gives back");

        let (writer, reader) = Socket::create(SocketFlags::DATAGRAM.bits()).unwrap();
        writer.write_charged(&[5; 40], to()).unwrap();
        let mut small = [0u8; 4];
        assert_eq!(reader.read(false, &mut small), Ok(4));
        assert_eq!(account.charged(), 0, "a datagram goes whole");
    }

    #[test]
    fn test_drop() {
        let (end0, end1) = Socket::create(0).unwrap();
        end0.write(&[0; 10]).unwrap();

        drop(end0);
        assert!(!end1.signal().contains(Signal::WRITABLE));
        assert!(end1.signal().contains(Signal::PEER_CLOSED));
        assert_eq!(end1.write(&[0; 1]).unwrap_err(), ZxError::PEER_CLOSED);
        // buffered data can be read
        assert!(end1.signal().contains(Signal::READABLE));
        assert_eq!(end1.read(false, &mut [0; 20]).unwrap(), 10);
        // no more data
        assert!(!end1.signal().contains(Signal::READABLE));
        assert_eq!(
            end1.read(false, &mut [0; 20]).unwrap_err(),
            ZxError::PEER_CLOSED
        );
    }

    /// `zx_socket_set_disposition` disabling THIS end's writes: the bytes it
    /// has already sent stay readable, but nothing more goes in, and both
    /// ends have to hear about it -- the writer through
    /// `SOCKET_WRITE_DISABLED`, the reader through
    /// `SOCKET_PEER_WRITE_DISABLED`.
    #[test]
    fn disabling_this_ends_writes_stops_them_and_tells_both_ends() {
        let (end0, end1) = Socket::create(0).unwrap();
        end0.write(&[7; 4]).unwrap();

        end0.set_disposition(Some(true), None).unwrap();

        assert!(end0.signal().contains(Signal::SOCKET_WRITE_DISABLED));
        assert!(!end0.signal().contains(Signal::WRITABLE));
        assert!(end1.signal().contains(Signal::SOCKET_PEER_WRITE_DISABLED));
        assert_eq!(end0.write(&[7; 1]).unwrap_err(), ZxError::BAD_STATE);

        // The peer's own direction is untouched, and what was already sent
        // is still there to be read.
        assert!(end1.signal().contains(Signal::WRITABLE));
        assert_eq!(end1.write(&[9; 2]).unwrap(), 2);
        assert_eq!(end1.read(false, &mut [0; 8]).unwrap(), 4);
    }

    /// The `peer_disposition` argument is the other direction, and it is the
    /// PEER's writes it stops -- not this end's. The two must not be mixed
    /// up: a caller that asks to silence the other side and finds its own
    /// side silenced has lost the socket.
    #[test]
    fn disabling_the_peers_writes_stops_the_peer_and_not_this_end() {
        let (end0, end1) = Socket::create(0).unwrap();
        end1.write(&[1; 3]).unwrap();

        end0.set_disposition(None, Some(true)).unwrap();

        assert!(end1.signal().contains(Signal::SOCKET_WRITE_DISABLED));
        assert!(!end1.signal().contains(Signal::WRITABLE));
        assert!(end0.signal().contains(Signal::SOCKET_PEER_WRITE_DISABLED));
        assert_eq!(end1.write(&[1; 1]).unwrap_err(), ZxError::BAD_STATE);

        // This end still writes, and the peer still reads it.
        assert!(!end0.signal().contains(Signal::SOCKET_WRITE_DISABLED));
        assert_eq!(end0.write(&[2; 5]).unwrap(), 5);
        assert_eq!(end1.read(false, &mut [0; 8]).unwrap(), 5);
    }

    /// Writes that were disabled can be enabled again, and the endpoint has
    /// to come all the way back: `WRITABLE` again, no `SOCKET_WRITE_DISABLED`,
    /// and -- the part the signals alone do not cover -- the `read_disabled`
    /// flag the PEER's buffer keeps, which is what actually refuses the
    /// bytes. A socket whose signals say "writable" and whose buffer still
    /// answers `BAD_STATE` is the worst of both.
    #[test]
    fn re_enabling_writes_brings_the_endpoint_all_the_way_back() {
        let (end0, end1) = Socket::create(0).unwrap();
        end0.set_disposition(Some(true), None).unwrap();
        assert_eq!(end0.write(&[0; 1]).unwrap_err(), ZxError::BAD_STATE);

        end0.set_disposition(Some(false), None).unwrap();

        assert!(!end0.signal().contains(Signal::SOCKET_WRITE_DISABLED));
        assert!(end0.signal().contains(Signal::WRITABLE));
        assert!(!end1.signal().contains(Signal::SOCKET_PEER_WRITE_DISABLED));
        assert_eq!(end0.write(&[3; 6]).unwrap(), 6);
        assert_eq!(end1.read(false, &mut [0; 8]).unwrap(), 6);
    }

    /// Re-enabling writes while the reader still holds bytes from before is
    /// `BAD_STATE`: the reader has been told the stream ended, and letting
    /// new bytes queue up behind the old ones would splice two streams into
    /// one. Nothing may change when it is refused.
    #[test]
    fn re_enabling_writes_over_unread_bytes_is_refused_and_changes_nothing() {
        let (end0, end1) = Socket::create(0).unwrap();
        end0.write(&[4; 5]).unwrap();
        end0.set_disposition(Some(true), None).unwrap();

        assert_eq!(
            end0.set_disposition(Some(false), None).unwrap_err(),
            ZxError::BAD_STATE,
        );
        assert!(end0.signal().contains(Signal::SOCKET_WRITE_DISABLED));
        assert!(end1.signal().contains(Signal::SOCKET_PEER_WRITE_DISABLED));
        assert_eq!(end0.write(&[4; 1]).unwrap_err(), ZxError::BAD_STATE);

        // Once the reader has drained them, the same call goes through.
        assert_eq!(end1.read(false, &mut [0; 8]).unwrap(), 5);
        end0.set_disposition(Some(false), None).unwrap();
        assert_eq!(end0.write(&[4; 1]).unwrap(), 1);
    }

    /// Both changes are validated before either is applied. With the two
    /// checks interleaved with the two changes, a call whose SECOND half is
    /// refused still carried out its first half -- so a caller that got
    /// `BAD_STATE` and left the socket alone had in fact had one direction
    /// re-opened behind its back.
    #[test]
    fn a_refused_half_leaves_the_other_half_unapplied() {
        let (end0, end1) = Socket::create(0).unwrap();
        // end0 holds unread bytes; end1's buffer is empty.
        end1.write(&[8; 7]).unwrap();
        end0.set_disposition(Some(true), Some(true)).unwrap();

        // Re-enabling this end's writes is fine (end1 holds nothing), but
        // re-enabling the peer's is not (end0 still holds seven bytes).
        assert_eq!(
            end0.set_disposition(Some(false), Some(false)).unwrap_err(),
            ZxError::BAD_STATE,
        );

        assert!(
            end0.signal().contains(Signal::SOCKET_WRITE_DISABLED),
            "the valid half must not have been applied",
        );
        assert_eq!(end0.write(&[8; 1]).unwrap_err(), ZxError::BAD_STATE);
        assert!(end1.signal().contains(Signal::SOCKET_WRITE_DISABLED));
        assert_eq!(end1.write(&[8; 1]).unwrap_err(), ZxError::BAD_STATE);
    }

    /// `set_disposition(None, None)` is a no-op, and a socket with no peer
    /// still answers for its own half.
    #[test]
    fn set_disposition_of_neither_direction_changes_nothing() {
        let (end0, end1) = Socket::create(0).unwrap();
        end0.set_disposition(None, None).unwrap();
        assert_eq!(end0.write(&[0; 2]).unwrap(), 2);
        assert_eq!(end1.write(&[0; 2]).unwrap(), 2);
        assert!(!end0.signal().contains(Signal::SOCKET_WRITE_DISABLED));
        assert!(!end1.signal().contains(Signal::SOCKET_WRITE_DISABLED));

        drop(end1);
        end0.set_disposition(Some(true), None).unwrap();
        assert!(end0.signal().contains(Signal::SOCKET_WRITE_DISABLED));
    }
}
