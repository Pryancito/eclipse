//! A FIFO of fixed-size messages between a driver and whoever it serves:
//! the kernel, or another process.

use core::marker::PhantomData;
use core::mem::size_of;

use crate::zx::{self, nr, Handle, Status};

/// A message that can go through a FIFO as its bytes.
///
/// # Safety
/// The type is `#[repr(C)]`, has no padding, and every bit pattern is a
/// value of it: the kernel fills messages in from the other end's bytes.
pub unsafe trait Message: Copy {}

/// One end of a FIFO of `M`s.
pub struct Fifo<M: Message> {
    handle: Handle,
    _messages: PhantomData<M>,
}

impl<M: Message> Fifo<M> {
    /// A new FIFO holding up to `depth` messages each way: this end, and
    /// the handle of the other, to give away.
    pub fn create(depth: usize) -> Result<(Fifo<M>, Handle), Status> {
        let mut ends: [Handle; 2] = [0; 2];
        // SAFETY: the kernel writes a handle into each of `ends`.
        unsafe {
            zx::call(
                nr::FIFO_CREATE,
                [
                    depth,
                    size_of::<M>(),
                    0,
                    &mut ends[0] as *mut Handle as usize,
                    &mut ends[1] as *mut Handle as usize,
                    0,
                ],
            )?;
        }
        Ok((
            Fifo {
                handle: ends[0],
                _messages: PhantomData,
            },
            ends[1],
        ))
    }

    /// The handle of this end.
    pub fn handle(&self) -> Handle {
        self.handle
    }

    /// The end `handle` names: one that came from somewhere else, such as
    /// the end a driver gave away.
    pub fn from_handle(handle: Handle) -> Fifo<M> {
        Fifo {
            handle,
            _messages: PhantomData,
        }
    }

    /// Read what is waiting, up to `buf.len()` messages, without waiting:
    /// `SHOULD_WAIT` when there is nothing. How many were read.
    pub fn read(&self, buf: &mut [M]) -> Result<usize, Status> {
        let mut got: usize = 0;
        // SAFETY: the kernel writes at most `buf.len()` messages into `buf`
        // (any bytes are an `M`) and the count into `got`.
        unsafe {
            zx::call(
                nr::FIFO_READ,
                [
                    self.handle as usize,
                    size_of::<M>(),
                    buf.as_mut_ptr() as usize,
                    buf.len(),
                    &mut got as *mut usize as usize,
                    0,
                ],
            )?;
        }
        Ok(got)
    }

    /// Write `msgs`, as many as fit. How many went.
    pub fn write(&self, msgs: &[M]) -> Result<usize, Status> {
        let mut put: usize = 0;
        // SAFETY: the kernel reads `msgs` and writes the count into `put`.
        unsafe {
            zx::call(
                nr::FIFO_WRITE,
                [
                    self.handle as usize,
                    size_of::<M>(),
                    msgs.as_ptr() as usize,
                    msgs.len(),
                    &mut put as *mut usize as usize,
                    0,
                ],
            )?;
        }
        Ok(put)
    }

    /// Sleep until there is something to read. `PEER_CLOSED` when the
    /// other end is gone and left nothing.
    pub fn wait_readable(&self) -> Result<(), Status> {
        let observed = zx::wait_one(self.handle, zx::READABLE | zx::PEER_CLOSED)?;
        if observed & zx::READABLE == 0 {
            return Err(Status::PEER_CLOSED);
        }
        Ok(())
    }

    /// Sleep until there is something to read, for `ns` nanoseconds at
    /// most: whether there is. `PEER_CLOSED` when the other end is gone
    /// and left nothing.
    pub fn wait_readable_for(&self, ns: u64) -> Result<bool, Status> {
        let deadline = crate::now_ns().saturating_add(ns).min(i64::MAX as u64 - 1) as i64;
        match zx::wait_one_until(self.handle, zx::READABLE | zx::PEER_CLOSED, deadline) {
            Ok(observed) if observed & zx::READABLE != 0 => Ok(true),
            Ok(_) => Err(Status::PEER_CLOSED),
            // A signal cut the wait short: as good as the time being up.
            Err(Status::TIMED_OUT) | Err(Status::INTERNAL_INTR_RETRY) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// A whole turn in one call (`eclipse_fifo_reply_wait`): the first
    /// `replies` messages of `buf` go out, then the call sleeps until there
    /// is something to read and reads up to `buf.len()` messages into
    /// `buf`. How many were read. With the Zircon calls alone that is a
    /// write, a read that finds nothing, a wait and a read.
    pub fn reply_wait(&self, buf: &mut [M], mut replies: usize) -> Result<usize, Status> {
        loop {
            match self.reply_wait_once(buf, replies) {
                // A signal cut the wait short. The replies went before it.
                Err(Status::INTERNAL_INTR_RETRY) => replies = 0,
                done => return done,
            }
        }
    }

    /// [`reply_wait`](Self::reply_wait) that a signal ends, as
    /// `INTERNAL_INTR_RETRY`: for whoever has something to do when one
    /// comes (a timer's). The replies went before it.
    pub fn reply_wait_once(&self, buf: &mut [M], replies: usize) -> Result<usize, Status> {
        self.reply_wait_counted(buf, replies).map_err(|(e, _)| e)
    }

    /// [`reply_wait_once`](Self::reply_wait_once) that says, on an error,
    /// how many of the replies went: on `SHOULD_WAIT` (the other side's
    /// queue had no room for all of them) the first that many are in the
    /// FIFO and the rest are the caller's to send again.
    pub fn reply_wait_counted(
        &self,
        buf: &mut [M],
        replies: usize,
    ) -> Result<usize, (Status, usize)> {
        assert!(replies <= buf.len());
        let mut got: usize = 0;
        // SAFETY: the kernel reads `replies` messages of `buf`, then
        // writes at most `buf.len()` into it and the count into `got`.
        unsafe {
            zx::call(
                nr::ECLIPSE_FIFO_REPLY_WAIT,
                [
                    self.handle as usize,
                    size_of::<M>(),
                    buf.as_mut_ptr() as usize,
                    replies,
                    buf.len(),
                    &mut got as *mut usize as usize,
                ],
            )
        }
        .map(|_| got)
        .map_err(|e| (e, if e == Status::SHOULD_WAIT { got } else { 0 }))
    }
}

impl<M: Message> Drop for Fifo<M> {
    /// The other end sees this one gone, which is how each side learns
    /// that the other has died.
    fn drop(&mut self) {
        zx::close(self.handle);
    }
}
