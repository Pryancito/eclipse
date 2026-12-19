use crate::user_memory::{validate_optional_user_range, validate_user_range};
use handle_table::Refusal;
use {
    super::*,
    alloc::vec::Vec,
    kernel_hal::MMUFlags,
    zircon_object::{
        ipc::{Channel, MessagePacket, MAX_PENDING_MESSAGE_COUNT},
        object::{obj_type, HandleInfo},
        task::{ExceptionType, Process, ThreadState},
    },
};

/// `ZX_EXCP_POLICY_CODE_CHANNEL_FULL_WRITE`: the `synth_code` of the policy
/// exception a thread gets for writing past [`MAX_PENDING_MESSAGE_COUNT`].
pub const POLICY_CODE_CHANNEL_FULL_WRITE: u32 = 16;

impl Syscall<'_> {
    /// What a write that left `pending` messages unread on the peer owes the
    /// writer: nothing, unless it went past the limit, in which case the
    /// policy exception. The message is already queued and the write still
    /// answers `ZX_OK` when the exception is handled and the thread resumed;
    /// unhandled, it kills the process and the answer never arrives.
    async fn report_channel_full(&self, pending: usize) {
        if pending > MAX_PENDING_MESSAGE_COUNT {
            warn!(
                "channel: {} messages pending on the peer ({}): raising the policy exception",
                pending,
                self.thread.proc().name()
            );
            self.thread
                .raise_synth_exception(
                    ExceptionType::PolicyError,
                    POLICY_CODE_CHANNEL_FULL_WRITE,
                    0,
                )
                .await;
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// Read/Receive a message from a channel.
    pub fn sys_channel_read(
        &self,
        handle_value: HandleValue,
        options: u32,
        mut bytes: UserOutPtr<u8>,
        handles: usize,
        num_bytes: u32,
        num_handles: u32,
        mut actual_bytes: UserOutPtr<u32>,
        mut actual_handles: UserOutPtr<u32>,
        is_etc: bool,
    ) -> ZxResult {
        info!(
            "channel.read: handle={:#x?}, options={:?}, bytes=({:#x?}; {:#x?}), handles=({:#x?}; {:#x?})",
            handle_value, options, bytes, num_bytes, handles, num_handles,
        );
        let proc = self.thread.proc();
        let channel = proc.get_object_with_rights::<Channel>(handle_value, Rights::READ)?;
        let never_discard = channel_read_options(options)?;

        let msg = if never_discard {
            channel.check_and_read(|front_msg| {
                validate_optional_user_range(
                    proc,
                    actual_bytes.as_addr(),
                    core::mem::size_of::<u32>(),
                    MMUFlags::WRITE,
                )?;
                validate_optional_user_range(
                    proc,
                    actual_handles.as_addr(),
                    core::mem::size_of::<u32>(),
                    MMUFlags::WRITE,
                )?;
                // Only the sizes decide whether the message stays on the
                // channel: a buffer too small leaves it there to be read
                // again. Whether the buffers can actually be written to is
                // found out below, with the message already taken -- as
                // Zircon does, where a copy-out that faults loses the message
                // and closes its handles (`ChannelTest.ReadFaultDoesNotLeakHandles`
                // reads 263K messages into a bad pointer and expects each one
                // gone: checking the pointers first kept every one of them
                // queued, and the writer was told about a full channel).
                if num_bytes < front_msg.data.len() as u32
                    || num_handles < front_msg.handles.len() as u32
                {
                    actual_bytes.write_if_not_null(front_msg.data.len() as u32)?;
                    actual_handles.write_if_not_null(front_msg.handles.len() as u32)?;
                    Err(ZxError::BUFFER_TOO_SMALL)
                } else {
                    Ok(())
                }
            })?
        } else {
            channel.read()?
        };

        validate_optional_user_range(
            proc,
            actual_bytes.as_addr(),
            core::mem::size_of::<u32>(),
            MMUFlags::WRITE,
        )?;
        validate_optional_user_range(
            proc,
            actual_handles.as_addr(),
            core::mem::size_of::<u32>(),
            MMUFlags::WRITE,
        )?;
        actual_bytes.write_if_not_null(msg.data.len() as u32)?;
        actual_handles.write_if_not_null(msg.handles.len() as u32)?;
        if num_bytes < msg.data.len() as u32 || num_handles < msg.handles.len() as u32 {
            return Err(ZxError::BUFFER_TOO_SMALL);
        }
        validate_user_range(proc, bytes.as_addr(), msg.data.len(), MMUFlags::WRITE)?;
        let handle_size = if is_etc {
            core::mem::size_of::<HandleInfo>()
        } else {
            core::mem::size_of::<HandleValue>()
        };
        validate_user_range(
            proc,
            handles,
            msg.handles
                .len()
                .checked_mul(handle_size)
                .ok_or(ZxError::INVALID_ARGS)?,
            MMUFlags::WRITE,
        )?;
        bytes.write_array(msg.data.as_slice())?;
        write_received_handles(proc, handles, msg.handles, is_etc)?;
        Ok(())
    }
    /// Write a message to a channel.
    pub async fn sys_channel_write(
        &self,
        handle_value: HandleValue,
        options: u32,
        user_bytes: UserInPtr<u8>,
        num_bytes: u32,
        user_handles: UserInPtr<HandleValue>,
        num_handles: u32,
    ) -> ZxResult {
        let proc = self.thread.proc();
        let (channel, message) = prepare_message(
            proc,
            handle_value,
            options,
            user_bytes,
            num_bytes,
            HandleBuffer::Values(user_handles.as_addr()),
            num_handles,
            false,
        )?;
        let pending = channel.write_charged(message, queue_account(proc))?;
        self.report_channel_full(pending).await;
        Ok(())
    }
    /// Create a new channel.
    pub fn sys_channel_create(
        &self,
        options: u32,
        mut out0: UserOutPtr<HandleValue>,
        mut out1: UserOutPtr<HandleValue>,
    ) -> ZxResult {
        info!("channel.create: options={:#x}", options);
        if options != 0u32 {
            return Err(ZxError::INVALID_ARGS);
        }
        let proc = self.thread.proc();
        let (end0, end1) = Channel::create();
        install_handle_pair(
            proc,
            (
                Handle::new(end0, Rights::DEFAULT_CHANNEL),
                Handle::new(end1, Rights::DEFAULT_CHANNEL),
            ),
            (&mut out0, &mut out1),
        )
    }

    pub async fn sys_channel_call_noretry(
        &self,
        handle_value: HandleValue,
        options: u32,
        deadline: Deadline,
        user_args: UserInPtr<ChannelCallArgs>,
        actual_bytes: UserOutPtr<u32>,
        actual_handles: UserOutPtr<u32>,
    ) -> ZxResult {
        let proc = self.thread.proc();
        validate_user_range(
            proc,
            user_args.as_addr(),
            core::mem::size_of::<ChannelCallArgs>(),
            MMUFlags::READ,
        )?;
        let args = user_args.read()?;
        let (channel, message) = prepare_message(
            proc,
            handle_value,
            options,
            args.wr_bytes,
            args.wr_num_bytes,
            HandleBuffer::Values(args.wr_handles.as_addr()),
            args.wr_num_handles,
            true,
        )?;
        // What ends a parked call is the channel running out of handles, not
        // the handle value it was made on going away: that is Zircon's
        // `ChannelDispatcher::on_zero_handles`, and it is the difference the
        // whole of `ChannelInternalTest.TransferChannelWithPendingCall` turns
        // on. The test **moves** the endpoint it is calling on into another
        // channel, and then asks that the calling thread still be in
        // `BLOCKED_CHANNEL` -- a moved handle is still a live handle, and
        // Zircon leaves the pending call alone (`TODO(ZX-4233)`). The call
        // ends later, when the handle the test read back out is closed and
        // the census reaches zero.
        //
        // Waiting on the per-handle-value token instead (what
        // `zx_object_wait_one` rightly uses) cancelled the call on the move as
        // well as on the close, which made the test a coin flip decided by
        // which of the two happened within the millisecond.
        let cancel_token = channel.on_handle_lost();
        let (pending, future) = channel.call_charged(message, queue_account(proc))?;
        // The request is on the peer's queue before the wait, so the one
        // that went past the limit owes the exception now, as a write would.
        self.report_channel_full(pending).await;
        pin_mut!(future);
        let reply = self
            .thread
            .blocking_run(
                future,
                ThreadState::BlockedChannel,
                deadline.into(),
                cancel_token,
            )
            .await?;
        // Receive pointers are checked after sending the request and awaiting
        // its reply, as required by channel-call semantics.
        ReplyBuffer {
            bytes: args.rd_bytes,
            handles: args.rd_handles.as_addr(),
            num_bytes: args.rd_num_bytes,
            num_handles: args.rd_num_handles,
            is_etc: false,
        }
        .write(proc, reply, actual_bytes, actual_handles)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn sys_channel_call_etc_noretry(
        &self,
        handle_value: HandleValue,
        options: u32,
        deadline: Deadline,
        user_args: UserInPtr<ChannelCallEtcArgs>,
        actual_bytes: UserOutPtr<u32>,
        actual_handles: UserOutPtr<u32>,
    ) -> ZxResult {
        let proc = self.thread.proc();
        validate_user_range(
            proc,
            user_args.as_addr(),
            core::mem::size_of::<ChannelCallEtcArgs>(),
            MMUFlags::READ,
        )?;
        let args = user_args.read()?;
        let (channel, message) = prepare_message(
            proc,
            handle_value,
            options,
            args.wr_bytes,
            args.wr_num_bytes,
            HandleBuffer::Dispositions(args.wr_handles.as_addr()),
            args.wr_num_handles,
            true,
        )?;
        // What ends a parked call is the channel running out of handles, not
        // the handle value it was made on going away: that is Zircon's
        // `ChannelDispatcher::on_zero_handles`, and it is the difference the
        // whole of `ChannelInternalTest.TransferChannelWithPendingCall` turns
        // on. The test **moves** the endpoint it is calling on into another
        // channel, and then asks that the calling thread still be in
        // `BLOCKED_CHANNEL` -- a moved handle is still a live handle, and
        // Zircon leaves the pending call alone (`TODO(ZX-4233)`). The call
        // ends later, when the handle the test read back out is closed and
        // the census reaches zero.
        //
        // Waiting on the per-handle-value token instead (what
        // `zx_object_wait_one` rightly uses) cancelled the call on the move as
        // well as on the close, which made the test a coin flip decided by
        // which of the two happened within the millisecond.
        let cancel_token = channel.on_handle_lost();
        let (pending, future) = channel.call_charged(message, queue_account(proc))?;
        // The request is on the peer's queue before the wait, so the one
        // that went past the limit owes the exception now, as a write would.
        self.report_channel_full(pending).await;
        pin_mut!(future);
        let reply = self
            .thread
            .blocking_run(
                future,
                ThreadState::BlockedChannel,
                deadline.into(),
                cancel_token,
            )
            .await?;
        // Receive pointers are checked after sending the request and awaiting
        // its reply, as required by channel-call semantics.
        ReplyBuffer {
            bytes: args.rd_bytes,
            handles: args.rd_handles.as_addr(),
            num_bytes: args.rd_num_bytes,
            num_handles: args.rd_num_handles,
            is_etc: true,
        }
        .write(proc, reply, actual_bytes, actual_handles)
    }

    pub fn sys_channel_call_finish(
        &self,
        deadline: Deadline,
        user_args: UserInPtr<ChannelCallArgs>,
        _actual_bytes: UserOutPtr<u32>,
        _actual_handles: UserOutPtr<u32>,
    ) -> ZxResult {
        let args = user_args.read()?;
        info!(
            "channel.call_finish: deadline={:?}, args={:#x?}",
            deadline, args
        );
        let thread_state = self.thread.state();
        if thread_state == ThreadState::BlockedChannel {
            // Finish of an interrupted channel_call is not wired yet; panic
            // used to take down the kernel. Report NOT_SUPPORTED until the
            // reply path is completed.
            Err(ZxError::NOT_SUPPORTED)
        } else {
            Err(ZxError::BAD_STATE)
        }
    }
    /// Finish the call `zx_channel_call_etc` left interrupted.
    ///
    /// Same answers as [`Self::sys_channel_call_finish`], and the same gap
    /// behind them. It had no arm in the dispatcher at all, so it fell
    /// through to the fallback and answered `ZX_ERR_NOT_SUPPORTED` where the
    /// non-etc call answers `ZX_ERR_BAD_STATE`: a caller that never made a
    /// call cannot tell "you called this wrong" from "this kernel does not
    /// have it".
    pub fn sys_channel_call_etc_finish(
        &self,
        deadline: Deadline,
        user_args: UserInPtr<ChannelCallEtcArgs>,
        _actual_bytes: UserOutPtr<u32>,
        _actual_handles: UserOutPtr<u32>,
    ) -> ZxResult {
        let args = user_args.read()?;
        info!(
            "channel.call_etc_finish: deadline={:?}, args={:#x?}",
            deadline, args
        );
        if self.thread.state() == ThreadState::BlockedChannel {
            // As in the non-etc finish: the reply path of an interrupted call
            // is not wired yet.
            Err(ZxError::NOT_SUPPORTED)
        } else {
            Err(ZxError::BAD_STATE)
        }
    }

    /// Write a message to a channel.
    pub async fn sys_channel_write_etc(
        &self,
        handle: HandleValue,
        options: u32,
        user_bytes: UserInPtr<u8>,
        num_bytes: u32,
        user_handles: UserInOutPtr<HandleDisposition>,
        num_handles: u32,
    ) -> ZxResult {
        let proc = self.thread.proc();
        let (channel, message) = prepare_message(
            proc,
            handle,
            options,
            user_bytes,
            num_bytes,
            HandleBuffer::Dispositions(user_handles.as_addr()),
            num_handles,
            false,
        )?;
        let pending = channel.write_charged(message, queue_account(proc))?;
        self.report_channel_full(pending).await;
        Ok(())
    }
}

const USE_IOVEC: u32 = 2;
const MAX_MESSAGE_BYTES: usize = 65536;
const MAX_MESSAGE_HANDLES: u32 = 64;

/// Both send ABIs use the same transfer pipeline. Normalize ordinary handle
/// values to MOVE dispositions so validation and failure cleanup cannot drift.
#[derive(Clone, Copy)]
enum HandleBuffer {
    Values(usize),
    Dispositions(usize),
}

impl HandleBuffer {
    fn read_chunk(
        self,
        proc: &Process,
        offset: usize,
        count: usize,
    ) -> ZxResult<Vec<HandleDisposition>> {
        let (addr, size) = match self {
            Self::Values(addr) => (addr, core::mem::size_of::<HandleValue>()),
            Self::Dispositions(addr) => (addr, core::mem::size_of::<HandleDisposition>()),
        };
        let addr = offset
            .checked_mul(size)
            .and_then(|offset| addr.checked_add(offset))
            .ok_or(ZxError::INVALID_ARGS)?;
        validate_user_range(proc, addr, count * size, MMUFlags::READ)?;
        match self {
            Self::Values(_) => Ok(UserInPtr::<HandleValue>::from(addr)
                .read_array(count)?
                .into_iter()
                .map(|handle| HandleDisposition {
                    op: ZX_HANDLE_OP_MOVE,
                    handle,
                    type_: 0,
                    rights: Rights::SAME_RIGHTS.bits(),
                    result: 0,
                })
                .collect()),
            Self::Dispositions(_) => {
                Ok(UserInPtr::<HandleDisposition>::from(addr).read_array(count)?)
            }
        }
    }

    fn take(self, proc: &Process, count: u32) -> ZxResult<TakenHandles> {
        if count > MAX_MESSAGE_HANDLES {
            // Reject without allocating a user-sized array. The handle-release
            // ABI still requires closing MOVE handles on an oversized request.
            for offset in (0..count as usize).step_by(MAX_MESSAGE_HANDLES as usize) {
                let len = (count as usize - offset).min(MAX_MESSAGE_HANDLES as usize);
                let Ok(chunk) = self.read_chunk(proc, offset, len) else {
                    break;
                };
                for disposition in chunk {
                    if disposition.op != ZX_HANDLE_OP_DUP {
                        let _ = proc.remove_handle(disposition.handle);
                    }
                }
            }
            return Err(ZxError::OUT_OF_RANGE);
        }
        let dispositions = self.read_chunk(proc, 0, count as usize)?;
        let handles = dispositions
            .iter()
            .map(|disposition| {
                if disposition.op == ZX_HANDLE_OP_DUP {
                    proc.get_dyn_object_and_rights(disposition.handle)
                        .map(|(object, rights)| Handle::new(object, rights))
                } else {
                    // Take ownership before validation. Dropping the batch closes
                    // every MOVE handle on any subsequent error, including errors
                    // in another disposition, options, bytes or the channel itself.
                    proc.remove_handle(disposition.handle)
                }
            })
            .collect();
        Ok(TakenHandles {
            buffer: self,
            dispositions,
            handles,
        })
    }
}

struct TakenHandles {
    buffer: HandleBuffer,
    dispositions: Vec<HandleDisposition>,
    handles: Vec<ZxResult<Handle>>,
}

impl TakenHandles {
    fn finish(
        mut self,
        proc: &Process,
        channel: HandleValue,
        object: &Channel,
    ) -> ZxResult<Vec<Handle>> {
        // The endpoint written and the one the message lands on, by koid:
        // see `travel`. Not looked up for a message without handles.
        let endpoints = if self.handles.is_empty() {
            (0, 0)
        } else {
            (object.id(), object.related_koid())
        };
        // Every disposition gets its own answer, so the sender can see which
        // handles were refused; then the message takes all of them or none.
        // In place: the batch already holds one result per disposition.
        for (disposition, slot) in self.dispositions.iter_mut().zip(self.handles.iter_mut()) {
            let taken = core::mem::replace(slot, Err(ZxError::BAD_STATE));
            *slot = taken.and_then(|handle| travel(disposition, handle, channel, endpoints));
            if let Err(error) = *slot {
                disposition.result = error as i32;
            }
        }
        let error = match handle_table::all_or_none(self.handles) {
            Ok(handles) => return Ok(handles),
            // Every handle taken for the message is closed on the way here.
            Err(error) => error,
        };
        if let HandleBuffer::Dispositions(addr) = self.buffer {
            validate_user_range(
                proc,
                addr,
                self.dispositions.len() * core::mem::size_of::<HandleDisposition>(),
                MMUFlags::WRITE,
            )?;
            UserOutPtr::<HandleDisposition>::from(addr).write_array(&self.dispositions)?;
        }
        Err(error)
    }
}

#[allow(clippy::too_many_arguments)]
fn prepare_message(
    proc: &Process,
    channel: HandleValue,
    options: u32,
    bytes: UserInPtr<u8>,
    num_bytes: u32,
    handle_buffer: HandleBuffer,
    num_handles: u32,
    is_call: bool,
) -> ZxResult<(Arc<Channel>, MessagePacket)> {
    let rights = if is_call {
        Rights::READ | Rights::WRITE
    } else {
        Rights::WRITE
    };
    // Resolve the channel before consuming a possible self-transfer handle.
    let object = proc.get_object_with_rights::<Channel>(channel, rights);
    let handles = handle_buffer.take(proc, num_handles)?;
    // Channel error before options: bad options used to hide BAD_HANDLE.
    let object = object?;
    if options & !USE_IOVEC != 0 {
        return Err(ZxError::INVALID_ARGS);
    }
    let data = if options & USE_IOVEC != 0 {
        read_channel_iovecs(proc, bytes, num_bytes)?
    } else {
        if num_bytes as usize > MAX_MESSAGE_BYTES {
            return Err(ZxError::OUT_OF_RANGE);
        }
        validate_user_range(proc, bytes.as_addr(), num_bytes as usize, MMUFlags::READ)?;
        bytes.read_array(num_bytes as usize)?
    };
    if is_call && data.len() < core::mem::size_of::<u32>() {
        return Err(ZxError::INVALID_ARGS);
    }
    let handles = handles.finish(proc, channel, &object)?;
    Ok((object, MessagePacket { data, handles }))
}

struct ReplyBuffer {
    bytes: UserOutPtr<u8>,
    handles: usize,
    num_bytes: u32,
    num_handles: u32,
    is_etc: bool,
}

impl ReplyBuffer {
    fn write(
        mut self,
        proc: &Process,
        reply: MessagePacket,
        mut actual_bytes: UserOutPtr<u32>,
        mut actual_handles: UserOutPtr<u32>,
    ) -> ZxResult {
        let handle_size = if self.is_etc {
            core::mem::size_of::<HandleInfo>()
        } else {
            core::mem::size_of::<HandleValue>()
        };
        validate_user_range(
            proc,
            self.bytes.as_addr(),
            self.num_bytes as usize,
            MMUFlags::WRITE,
        )?;
        validate_user_range(
            proc,
            self.handles,
            self.num_handles as usize * handle_size,
            MMUFlags::WRITE,
        )?;
        validate_user_range(
            proc,
            actual_bytes.as_addr(),
            core::mem::size_of::<u32>(),
            MMUFlags::WRITE,
        )?;
        validate_user_range(
            proc,
            actual_handles.as_addr(),
            core::mem::size_of::<u32>(),
            MMUFlags::WRITE,
        )?;
        actual_bytes.write(reply.data.len() as u32)?;
        actual_handles.write(reply.handles.len() as u32)?;
        if (self.num_bytes as usize) < reply.data.len()
            || (self.num_handles as usize) < reply.handles.len()
        {
            return Err(ZxError::BUFFER_TOO_SMALL);
        }
        self.bytes.write_array(&reply.data)?;
        write_received_handles(proc, self.handles, reply.handles, self.is_etc)
    }
}

fn write_received_handles(
    proc: &Process,
    addr: usize,
    handles: Vec<Handle>,
    is_etc: bool,
) -> ZxResult {
    // The `HandleInfo`s have to be read off the handles before the table takes
    // them, so they are built first and filled in with the values after.
    let infos: Option<Vec<HandleInfo>> =
        is_etc.then(|| handles.iter().map(Handle::get_handle_info).collect());
    let values = proc.add_handles(handles)?;
    crate::user_memory::hand_out_handles(
        &values,
        |values| {
            match infos {
                Some(mut infos) => {
                    for (info, &value) in infos.iter_mut().zip(values) {
                        info.handle = value;
                    }
                    UserOutPtr::<HandleInfo>::from(addr).write_array(&infos)
                }
                None => UserOutPtr::<HandleValue>::from(addr).write_array(values),
            }
            .map_err(ZxError::from)
        },
        |values| {
            proc.remove_handles(values).ok();
        },
    )
}

/// The handle as it travels in the message, or why it may not:
/// `handle_table::transfer_rights`, proved never to let a handle travel
/// without `TRANSFER`, with more rights than it had, as a duplicate without
/// `DUPLICATE`, or into its own channel.
///
/// `endpoints` are the koids of the channel endpoint written and of its peer
/// (0 when the peer is gone).
///
/// A handle to either is `NOT_SUPPORTED`, compared by object and not only by
/// handle value. A second handle to the written endpoint (a duplicate, or
/// `ZX_HANDLE_OP_DUP`) went through, and so did its peer: written into this
/// endpoint, the peer's handle lands in the peer's own queue, where only a
/// read of the peer -- through that very handle -- could ever take it out.
/// Close the other end and the peer, every message on it and every VMO and
/// channel in them, are held by nothing but themselves, for good: not even
/// the death of the process frees them. Zircon refuses the written endpoint
/// by dispatcher; the peer is refused here too for the cycle it makes.
fn travel(
    disposition: &HandleDisposition,
    mut handle: Handle,
    handle_value: HandleValue,
    endpoints: (KoID, KoID),
) -> ZxResult<Handle> {
    let koid = handle.object.id();
    let names_endpoint = disposition.handle == handle_value
        || koid == endpoints.0
        || (endpoints.1 != 0 && koid == endpoints.1);
    let type_ok = disposition.type_ == 0 || disposition.type_ == obj_type(&handle.object);
    let rights = handle_table::transfer_rights(
        handle.rights.bits(),
        disposition.op,
        disposition.rights,
        names_endpoint,
        type_ok,
    )
    .map_err(|refusal| match refusal {
        Refusal::AccessDenied => ZxError::ACCESS_DENIED,
        Refusal::NotSupported => ZxError::NOT_SUPPORTED,
        Refusal::WrongType => ZxError::WRONG_TYPE,
        Refusal::InvalidArgs => ZxError::INVALID_ARGS,
    })?;
    // Proved no more than the handle's own rights, so every bit is a right.
    handle.rights = Rights::from_bits_truncate(rights);
    Ok(handle)
}

const ZX_HANDLE_OP_MOVE: u32 = handle_table::OP_MOVE;
const ZX_HANDLE_OP_DUP: u32 = handle_table::OP_DUP;

#[repr(C)]
struct ChannelIoVec {
    buffer: UserInPtr<u8>,
    capacity: u32,
    reserved: u32,
}

fn read_channel_iovecs(proc: &Process, ptr: UserInPtr<u8>, count: u32) -> ZxResult<Vec<u8>> {
    const MAX_IOVECS: u32 = 8192;
    if count > MAX_IOVECS {
        return Err(ZxError::OUT_OF_RANGE);
    }
    validate_user_range(
        proc,
        ptr.as_addr(),
        (count as usize)
            .checked_mul(core::mem::size_of::<ChannelIoVec>())
            .ok_or(ZxError::INVALID_ARGS)?,
        MMUFlags::READ,
    )?;
    let iovecs = UserInPtr::<ChannelIoVec>::from(ptr.as_addr()).read_array(count as usize)?;
    let mut data = Vec::new();
    for iovec in iovecs {
        if iovec.reserved != 0 {
            return Err(ZxError::INVALID_ARGS);
        }
        let new_len = data
            .len()
            .checked_add(iovec.capacity as usize)
            .ok_or(ZxError::OUT_OF_RANGE)?;
        if new_len > MAX_MESSAGE_BYTES {
            return Err(ZxError::OUT_OF_RANGE);
        }
        validate_user_range(
            proc,
            iovec.buffer.as_addr(),
            iovec.capacity as usize,
            MMUFlags::READ,
        )?;
        let at = data.len();
        data.resize(new_len, 0);
        iovec.buffer.read_into(&mut data[at..])?;
    }
    Ok(data)
}

/// `zx_channel_read` options: only `ZX_CHANNEL_READ_MAY_DISCARD` (bit 0).
///
/// Unknown bits are `NOT_SUPPORTED`, which is what Zircon's `sys_channel_read`
/// answers (`if (options & ~ZX_CHANNEL_READ_MAY_DISCARD) return
/// ZX_ERR_NOT_SUPPORTED`) and what `ChannelTest.ReadInvalidOptionsReturnsNotSupported`
/// asserts. Write and call answer `INVALID_ARGS` for theirs; the read is the
/// odd one out, and it used to be made to match them, which failed the test.
fn channel_read_options(options: u32) -> ZxResult<bool> {
    const MAY_DISCARD: u32 = 1;
    if options & !MAY_DISCARD != 0 {
        return Err(ZxError::NOT_SUPPORTED);
    }
    Ok(options & MAY_DISCARD == 0)
}

#[repr(C)]
#[derive(Debug)]
pub struct ChannelCallArgs {
    wr_bytes: UserInPtr<u8>,
    wr_handles: UserInPtr<HandleValue>,
    rd_bytes: UserOutPtr<u8>,
    rd_handles: UserOutPtr<HandleValue>,
    wr_num_bytes: u32,
    wr_num_handles: u32,
    rd_num_bytes: u32,
    rd_num_handles: u32,
}

#[repr(C)]
#[derive(Debug)]
pub struct ChannelCallEtcArgs {
    wr_bytes: UserInPtr<u8>,
    wr_handles: UserInOutPtr<HandleDisposition>,
    rd_bytes: UserOutPtr<u8>,
    rd_handles: UserOutPtr<HandleInfo>,
    wr_num_bytes: u32,
    wr_num_handles: u32,
    rd_num_bytes: u32,
    rd_num_handles: u32,
}

#[repr(C)]
#[derive(Debug)]
pub struct HandleDisposition {
    op: u32,
    handle: HandleValue,
    type_: u32,
    rights: u32,
    result: i32,
}

#[cfg(test)]
mod channel_read_options_tests {
    use super::*;

    #[test]
    fn only_may_discard_is_accepted() {
        assert_eq!(channel_read_options(0), Ok(true));
        assert_eq!(channel_read_options(1), Ok(false));
        assert_eq!(
            channel_read_options(2),
            Err(ZxError::NOT_SUPPORTED),
            "unknown bits are NOT_SUPPORTED on a read, as in Zircon; INVALID_ARGS is write's answer"
        );
        assert_eq!(
            channel_read_options(1 | (1 << 8)),
            Err(ZxError::NOT_SUPPORTED)
        );
    }
}
