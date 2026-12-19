use {
    super::*,
    bitflags::bitflags,
    kernel_hal::MMUFlags,
    zircon_object::{task::Process, vm::*},
};

fn read_iovecs<P: kernel_hal::user::Policy>(
    proc: &Process,
    vector: UserInPtr<kernel_hal::user::IoVec<P>>,
    vector_size: usize,
) -> ZxResult<kernel_hal::user::IoVecs<P>> {
    crate::user_memory::validate_user_range(
        proc,
        vector.as_addr(),
        vector_size
            .checked_mul(core::mem::size_of::<kernel_hal::user::IoVec<P>>())
            .ok_or(ZxError::INVALID_ARGS)?,
        MMUFlags::READ,
    )?;
    Ok(vector.read_iovecs(vector_size)?)
}

fn validate_iovec_buffers<P: kernel_hal::user::Policy>(
    proc: &Process,
    iovecs: &kernel_hal::user::IoVecs<P>,
    access: MMUFlags,
) -> ZxResult {
    for iovec in iovecs.iter() {
        iovec
            .addr()
            .checked_add(iovec.len())
            .ok_or(ZxError::NOT_FOUND)?;
        proc.vmar()
            .check_user_range(iovec.addr(), iovec.len(), access)
            .map_err(|_| ZxError::NOT_FOUND)?;
    }
    Ok(())
}

/// What a gather does with a write the VMO refused for lack of room once
/// earlier iovecs went in: nothing, since `zx_stream_writev` answers the
/// bytes it wrote and a caller retries from there. It used to answer
/// `OUT_OF_RANGE` for the whole call after the VMO filled part-way through
/// the vector, so the bytes already written were reported as not written.
/// A refusal before anything went in, or for any other reason, is still the
/// caller's error.
fn stream_full(error: ZxError, written: usize) -> ZxResult {
    if error == ZxError::OUT_OF_RANGE && written > 0 {
        Ok(())
    } else {
        Err(error)
    }
}

/// Feed the iovecs of a gather to `write` one by one and answer the bytes
/// that went in. A write the VMO cut short (it ran out of room part-way
/// through an iovec) ends the gather there, with what was written so far:
/// the bytes after it have no room either, and `writev_at` used to advance
/// its offset by the iovec's full length past such a cut, so the next iovec
/// would have started beyond the bytes actually written. A refusal is
/// `stream_full`'s to judge.
///
/// `write` gets each iovec's bytes and the bytes written before it, which is
/// the distance from the gather's starting offset.
fn write_gather<B: AsRef<[u8]>>(
    iovecs: impl Iterator<Item = ZxResult<B>>,
    mut write: impl FnMut(&[u8], usize) -> ZxResult<usize>,
) -> ZxResult<usize> {
    let mut written = 0;
    for data in iovecs {
        let data = data?;
        let data = data.as_ref();
        let count = match write(data, written) {
            Ok(count) => count,
            Err(error) => {
                stream_full(error, written)?;
                break;
            }
        };
        written = written.checked_add(count).ok_or(ZxError::OUT_OF_RANGE)?;
        if count < data.len() {
            break;
        }
    }
    Ok(written)
}

/// Feed the buffers of a scatter to `read` one by one and answer the bytes
/// that came out. A read the stream cut short (the content ended inside the
/// buffer) ends the scatter there: there is nothing left for the buffers
/// after it.
///
/// The running total is added with `checked_add` too: every part of it is a
/// length the caller chose, and nothing here is in a position to know that the
/// VMAR bounds their sum.
///
/// `read` gets each buffer and the bytes read before it, which is the
/// distance from the scatter's starting offset. `readv_at` used to advance
/// its offset by each buffer's full length instead, whether the read filled
/// it or not, and it added without checking. The drift by itself was quiet --
/// `Stream::read_at` answers 0 past the content, so the buffers after a short
/// read came back empty rather than wrong -- but the sum is `offset` plus a
/// length, both the caller's, so an offset near the top of the address space
/// wrapped: a panic where the build has overflow checks, and elsewhere a
/// scatter whose later buffers were served from wherever the wrap landed.
#[cfg(test)]
fn read_gather<'a>(
    buffers: impl Iterator<Item = ZxResult<&'a mut [u8]>>,
    read: impl FnMut(&mut [u8], usize) -> ZxResult<usize>,
) -> ZxResult<usize> {
    read_gather_into(buffers, read, |_, _| Ok(()))
}

/// [`read_gather`] that hands each buffer, with the bytes `read` put in it,
/// to `commit` before moving on: the scatter of a syscall reads into a
/// kernel bounce buffer and `commit` copies it out to the caller.
fn read_gather_into<B: AsMut<[u8]>>(
    buffers: impl Iterator<Item = ZxResult<B>>,
    mut read: impl FnMut(&mut [u8], usize) -> ZxResult<usize>,
    mut commit: impl FnMut(B, usize) -> ZxResult,
) -> ZxResult<usize> {
    let mut done = 0;
    for buffer in buffers {
        let mut buffer = buffer?;
        let want = buffer.as_mut().len();
        let count = read(buffer.as_mut(), done)?;
        commit(buffer, count)?;
        done = done.checked_add(count).ok_or(ZxError::OUT_OF_RANGE)?;
        if count < want {
            break;
        }
    }
    Ok(done)
}

/// Bytes a gather or scatter moves through kernel memory at a time.
const BOUNCE: usize = 64 * 1024;

/// The user ranges of `data`, in order, cut into pieces of at most
/// [`BOUNCE`] bytes.
///
/// The gather and the scatter used to hand the stream `'static` slices of
/// the caller's memory (`IoVec::as_slice`), checked once before the loop and
/// read or written in place: a sibling thread that unmapped a buffer in
/// between made the copy a kernel page fault. They now go through kernel
/// pieces copied with `uaccess` (a fault is `INVALID_ARGS`), and the pieces
/// keep that copy bounded whatever length the caller named. Cutting an iovec
/// changes nothing a gather answers: a write or read cut short ends the
/// whole gather at that point either way, and the offset `write`/`read` get
/// is the running total, which is the same.
fn pieces<P: kernel_hal::user::Policy>(
    data: &kernel_hal::user::IoVecs<P>,
) -> impl Iterator<Item = (usize, usize)> + '_ {
    data.iter().flat_map(|v| {
        let (addr, len) = (v.addr(), v.len());
        (0..len.div_ceil(BOUNCE)).map(move |i| {
            let at = i * BOUNCE;
            (addr.wrapping_add(at), (len - at).min(BOUNCE))
        })
    })
}

/// One piece of a gather, copied in.
fn gather_piece((addr, len): (usize, usize)) -> ZxResult<alloc::vec::Vec<u8>> {
    UserInPtr::<u8>::from(addr)
        .read_array(len)
        .map_err(ZxError::from)
}

/// One piece of a scatter: a kernel buffer to read into, and where it goes.
struct Bounce {
    buf: alloc::vec::Vec<u8>,
    to: usize,
}

impl AsMut<[u8]> for Bounce {
    fn as_mut(&mut self) -> &mut [u8] {
        &mut self.buf
    }
}

fn scatter_piece((addr, len): (usize, usize)) -> ZxResult<Bounce> {
    let mut buf = alloc::vec::Vec::new();
    buf.try_reserve_exact(len).map_err(|_| ZxError::NO_MEMORY)?;
    buf.resize(len, 0);
    Ok(Bounce { buf, to: addr })
}

fn scatter_commit(piece: Bounce, count: usize) -> ZxResult {
    let count = count.min(piece.buf.len());
    UserOutPtr::<u8>::from(piece.to)
        .write_array(&piece.buf[..count])
        .map_err(ZxError::from)
}

/// Where the next buffer of a positioned scatter starts: the scatter's
/// `offset` plus the bytes read so far. Both are the caller's, so the sum is
/// checked; it used to be a bare `+`, which panics with overflow checks and
/// wraps without them.
fn scatter_offset(offset: usize, done: usize) -> ZxResult<usize> {
    offset.checked_add(done).ok_or(ZxError::OUT_OF_RANGE)
}

impl Syscall<'_> {
    /// Create a stream from a VMO.
    ///   
    /// Stream for reads and writes the data in an underlying VMO.  
    pub fn sys_stream_create(
        &self,
        options: u32,
        vmo_handle: HandleValue,
        seek: usize,
        mut out: UserOutPtr<HandleValue>,
    ) -> ZxResult {
        info!(
            "stream.create: options={:#x?}, vmo_handle={:#x?}, seek={:#x?}",
            options, vmo_handle, seek
        );
        let proc = self.thread.proc();
        let (vmo, available) = proc.get_object_and_rights::<VmObject>(vmo_handle)?;
        // Handle first: bad options used to hide BAD_HANDLE / WRONG_TYPE.
        let options = StreamOptions::from_bits(options).ok_or(ZxError::INVALID_ARGS)?;
        // No mode at all, or append alone, is a stream with the default
        // rights and neither READ nor WRITE: what the 2026 core tests ask for
        // (`StreamTestCase.Create`: `create(0, vmo, 0)` is OK, and
        // `create(ZX_STREAM_MODE_APPEND, vmo, 0)` carries no READ/WRITE).
        // Refusing it with INVALID_ARGS, as this did, failed every stream
        // test that starts from `create(0, ...)`: `Seek`, `ReadV`, `WriteV`.
        let mut rights = Rights::DEFAULT_STREAM;
        let mut need = Rights::empty();
        if options.contains(StreamOptions::MODE_READ) {
            rights |= Rights::READ;
            need |= Rights::READ;
        }
        if options.contains(StreamOptions::MODE_WRITE) {
            rights |= Rights::WRITE;
            need |= Rights::WRITE;
        }
        if !available.contains(need) {
            return Err(ZxError::ACCESS_DENIED);
        }
        let stream = Stream::create(vmo, seek, options.bits());
        install_handle(proc, Handle::new(stream, rights), &mut out)
    }

    /// Write data to a stream at the current seek offset.   
    pub fn sys_stream_writev(
        &self,
        handle_value: HandleValue,
        options: u32,
        vector: UserInPtr<IoVecIn>,
        vector_size: usize,
        mut actual_count_ptr: UserOutPtr<usize>,
    ) -> ZxResult {
        info!(
            "stream.write: stream={:#x?}, options={:#x?}, vector=({:#x?}; {:#x?})",
            handle_value, options, vector, vector_size,
        );
        bitflags! {
            struct WriteOptions: u32 {
                const APPEND = 1;
            }
        }
        let proc = self.thread.proc();
        let stream = proc.get_object_with_rights::<Stream>(handle_value, Rights::WRITE)?;
        let options = WriteOptions::from_bits(options).ok_or(ZxError::INVALID_ARGS)?;
        let data = read_iovecs(proc, vector, vector_size)?;
        stream.check_write_size(
            data.total_len(),
            options.contains(WriteOptions::APPEND),
            None,
        )?;
        validate_iovec_buffers(proc, &data, MMUFlags::READ)?;
        let append = options.contains(WriteOptions::APPEND);
        let actual_count = write_gather(pieces(&data).map(gather_piece), |bytes, _| {
            stream.write(bytes, append)
        })?;
        actual_count_ptr.write_if_not_null(actual_count)?;
        Ok(())
    }

    /// Write data to a stream at the given offset.   
    pub fn sys_stream_writev_at(
        &self,
        handle_value: HandleValue,
        options: u32,
        offset: usize,
        vector: UserInPtr<IoVecIn>,
        vector_size: usize,
        mut actual_count_ptr: UserOutPtr<usize>,
    ) -> ZxResult {
        info!(
            "stream.write_at: stream={:#x?}, options={:#x?}, offset={:#x?}, vector=({:#x?}; {:#x?})",
            handle_value, options, offset, vector, vector_size,
        );
        let proc = self.thread.proc();
        let stream = proc.get_object_with_rights::<Stream>(handle_value, Rights::WRITE)?;
        if options != 0 {
            return Err(ZxError::INVALID_ARGS);
        }
        let data = read_iovecs(proc, vector, vector_size)?;
        stream.check_write_size(data.total_len(), false, Some(offset))?;
        validate_iovec_buffers(proc, &data, MMUFlags::READ)?;
        // Each iovec goes right after the bytes written before it, not after
        // the bytes asked for: they differ once the VMO cut a write short.
        let actual_count = write_gather(pieces(&data).map(gather_piece), |bytes, written| {
            stream.write_at(bytes, offset + written)
        })?;
        actual_count_ptr.write_if_not_null(actual_count)?;
        Ok(())
    }

    /// Read data from a stream at the current seek offset.   
    pub fn sys_stream_readv(
        &self,
        handle_value: HandleValue,
        options: u32,
        vector: UserInPtr<IoVecOut>,
        vector_size: usize,
        mut actual_count_ptr: UserOutPtr<usize>,
    ) -> ZxResult {
        info!(
            "stream.read: stream={:#x?}, options={:#x?}, vector=({:#x?}; {:#x?})",
            handle_value, options, vector, vector_size,
        );
        let proc = self.thread.proc();
        let stream = proc.get_object_with_rights::<Stream>(handle_value, Rights::READ)?;
        if options != 0 {
            return Err(ZxError::INVALID_ARGS);
        }
        let data = read_iovecs(proc, vector, vector_size)?;
        validate_iovec_buffers(proc, &data, MMUFlags::WRITE)?;
        // The stream carries the offset from one buffer to the next itself.
        let actual_count = read_gather_into(
            pieces(&data).map(scatter_piece),
            |buffer, _| stream.read(buffer),
            scatter_commit,
        )?;
        actual_count_ptr.write_if_not_null(actual_count)?;
        Ok(())
    }

    /// Read data from a stream at the given offset.   
    pub fn sys_stream_readv_at(
        &self,
        handle_value: HandleValue,
        options: u32,
        offset: usize,
        vector: UserInPtr<IoVecOut>,
        vector_size: usize,
        mut actual_count_ptr: UserOutPtr<usize>,
    ) -> ZxResult {
        info!(
            "stream.read_at: stream={:#x?}, options={:#x?}, offset={:#x?}, vector=({:#x?}; {:#x?})",
            handle_value, options, offset, vector, vector_size,
        );
        let proc = self.thread.proc();
        let stream = proc.get_object_with_rights::<Stream>(handle_value, Rights::READ)?;
        if options != 0 {
            return Err(ZxError::INVALID_ARGS);
        }
        let data = read_iovecs(proc, vector, vector_size)?;
        validate_iovec_buffers(proc, &data, MMUFlags::WRITE)?;
        // Each buffer is served right after the bytes read into the ones
        // before it, not after the bytes they asked for: they differ as soon
        // as the content ends inside a buffer.
        let actual_count = read_gather_into(
            pieces(&data).map(scatter_piece),
            |buffer, done| stream.read_at(buffer, scatter_offset(offset, done)?),
            scatter_commit,
        )?;
        actual_count_ptr.write_if_not_null(actual_count)?;
        Ok(())
    }

    /// Modify the seek offset.  
    ///   
    /// Sets the seek offset of the stream to `offset` relative to `whence`.  
    pub fn sys_stream_seek(
        &self,
        handle_value: HandleValue,
        whence: usize,
        offset: isize,
        mut out_seek: UserOutPtr<usize>,
    ) -> ZxResult {
        info!(
            "stream.seek: stream={:#x?}, whence={:#x?}, offset={:#x?}",
            handle_value, whence, offset,
        );
        let proc = self.thread.proc();
        let (stream, rights) = proc.get_object_and_rights::<Stream>(handle_value)?;
        if !rights.contains(Rights::READ) && !rights.contains(Rights::WRITE) {
            return Err(ZxError::ACCESS_DENIED);
        }
        let whence = SeekOrigin::try_from(whence).map_err(|_| ZxError::INVALID_ARGS)?;
        let new_seek = stream.seek(whence, offset)?;
        out_seek.write_if_not_null(new_seek)?;
        Ok(())
    }
}

#[cfg(test)]
mod write_gather_tests {
    //! `zx_stream_writev_at` advanced its offset by each iovec's full length,
    //! not by what the VMO took: after a write the VMO cut short, the next
    //! iovec would have been placed past the cut. Both gathers share one
    //! loop now, and it stops at the first short write.

    use super::*;
    use alloc::vec::Vec;

    fn iovecs<'a>(parts: &'a [&'a [u8]]) -> impl Iterator<Item = ZxResult<&'a [u8]>> {
        parts.iter().map(|part| Ok(*part))
    }

    /// A VMO of `room` bytes: each write takes what fits after `written`
    /// and refuses with `OUT_OF_RANGE` once nothing does. Records where
    /// each write was asked to go and how much went in, a refused one as
    /// 0 bytes.
    fn vmo_of(
        room: usize,
        placed: &mut Vec<(usize, usize)>,
    ) -> impl FnMut(&[u8], usize) -> ZxResult<usize> + '_ {
        move |bytes, written| {
            let count = bytes.len().min(room.saturating_sub(written));
            placed.push((written, count));
            if count == 0 {
                return Err(ZxError::OUT_OF_RANGE);
            }
            Ok(count)
        }
    }

    #[test]
    fn every_iovec_goes_right_after_the_bytes_the_one_before_it_wrote() {
        let mut placed = Vec::new();
        let got = write_gather(
            iovecs(&[&[1; 30], &[2; 30], &[3; 30]]),
            vmo_of(100, &mut placed),
        );
        assert_eq!(got, Ok(90));
        assert_eq!(placed, [(0, 30), (30, 30), (60, 30)]);
    }

    #[test]
    fn a_write_the_vmo_cut_short_ends_the_gather_with_what_went_in() {
        let mut placed = Vec::new();
        let got = write_gather(
            iovecs(&[&[1; 30], &[2; 30], &[3; 30]]),
            vmo_of(45, &mut placed),
        );
        assert_eq!(got, Ok(45));
        // The third iovec is never offered to the VMO: it would have been
        // asked to go at 60, past the 45 bytes that exist.
        assert_eq!(placed, [(0, 30), (30, 15)]);
    }

    #[test]
    fn a_refusal_after_some_bytes_is_a_short_answer_and_before_any_an_error() {
        let mut placed = Vec::new();
        let got = write_gather(iovecs(&[&[1; 30], &[2; 30]]), vmo_of(30, &mut placed));
        assert_eq!(got, Ok(30));
        assert_eq!(placed, [(0, 30), (30, 0)]);
        let got = write_gather(iovecs(&[&[1; 30]]), vmo_of(0, &mut placed));
        assert_eq!(got, Err(ZxError::OUT_OF_RANGE));
        let got = write_gather(iovecs(&[&[1; 30]]), |_, _| Err(ZxError::BAD_STATE));
        assert_eq!(got, Err(ZxError::BAD_STATE));
    }

    #[test]
    fn an_iovec_that_cannot_be_read_is_the_caller_s_error() {
        let parts: Vec<ZxResult<&[u8]>> = alloc::vec![Ok(&[1; 4]), Err(ZxError::INVALID_ARGS)];
        let got = write_gather(parts.into_iter(), |bytes, _| Ok(bytes.len()));
        assert_eq!(got, Err(ZxError::INVALID_ARGS));
    }
}

#[cfg(test)]
mod read_gather_tests {
    //! `zx_stream_readv_at` advanced its offset by each buffer's full length,
    //! not by what the stream read into it: after the content ended inside a
    //! buffer, the next one was served from past the end -- and the sum was
    //! unchecked, so an offset near the top of the address space wrapped.

    use super::*;
    use alloc::vec::Vec;

    /// A stream of `content` bytes: each read fills what is left after `done`
    /// and records where it was asked to start and how much it gave.
    fn stream_of(
        content: usize,
        served: &mut Vec<(usize, usize)>,
    ) -> impl FnMut(&mut [u8], usize) -> ZxResult<usize> + '_ {
        move |buffer, done| {
            let count = buffer.len().min(content.saturating_sub(done));
            served.push((done, count));
            Ok(count)
        }
    }

    #[test]
    fn every_buffer_is_served_right_after_the_bytes_the_one_before_it_took() {
        let mut served = Vec::new();
        let mut buffers = [[0u8; 30], [0u8; 30], [0u8; 30]];
        let got = read_gather(
            buffers.iter_mut().map(|b| Ok(&mut b[..])),
            stream_of(100, &mut served),
        );
        assert_eq!(got, Ok(90));
        assert_eq!(served, [(0, 30), (30, 30), (60, 30)]);
    }

    #[test]
    fn a_read_the_stream_cut_short_ends_the_scatter_with_what_came_out() {
        let mut served = Vec::new();
        let mut buffers = [[0u8; 30], [0u8; 30], [0u8; 30]];
        let got = read_gather(
            buffers.iter_mut().map(|b| Ok(&mut b[..])),
            stream_of(45, &mut served),
        );
        assert_eq!(got, Ok(45));
        // The third buffer is never offered to the stream: it would have been
        // served at 60, past the 45 bytes that exist.
        assert_eq!(served, [(0, 30), (30, 15)]);
    }

    /// The offset `sys_stream_readv_at` hands the stream, through the same
    /// function it calls. Through the syscall itself the wrap cannot be
    /// reached: a real stream answers 0 bytes at any offset past its content,
    /// which ends the scatter before a second offset is ever computed
    /// (`tests/regressions.rs` checks that). So the check is tested here, on
    /// the production function and not on a copy of it.
    #[test]
    fn an_offset_that_would_wrap_is_an_error_and_not_a_wrapped_read() {
        let offset = usize::MAX - 4;
        assert_eq!(scatter_offset(offset, 4), Ok(usize::MAX));
        assert_eq!(scatter_offset(offset, 5), Err(ZxError::OUT_OF_RANGE));
        let mut asked = Vec::new();
        let mut buffers = [[0u8; 8], [0u8; 8]];
        let got = read_gather(
            buffers.iter_mut().map(|b| Ok(&mut b[..])),
            |buffer, done| {
                asked.push(scatter_offset(offset, done)?);
                Ok(buffer.len())
            },
        );
        assert_eq!(got, Err(ZxError::OUT_OF_RANGE));
        assert_eq!(asked, [offset]);
    }

    #[test]
    fn a_buffer_that_cannot_be_written_is_the_caller_s_error() {
        let mut first = [0u8; 4];
        let parts: Vec<ZxResult<&mut [u8]>> =
            alloc::vec![Ok(&mut first[..]), Err(ZxError::INVALID_ARGS)];
        let got = read_gather(parts.into_iter(), |buffer, _| Ok(buffer.len()));
        assert_eq!(got, Err(ZxError::INVALID_ARGS));
    }
}
