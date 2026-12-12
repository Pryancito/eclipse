use alloc::{sync::Arc, vec::Vec};
use core::mem::size_of;

use futures::channel::oneshot;
use kernel_hal::context::{TrapReason, UserContext};
use kernel_hal::sync::Mutex;

use super::{Job, Task, Thread};
use crate::ipc::{Channel, MessagePacket};
use crate::object::{Handle, KObjectBase, KernelObject, KoID, Rights, Signal};
use crate::{impl_kobject, ZxError, ZxResult};

/// Kernel-owned exception channel endpoint.
pub struct Exceptionate {
    type_: ExceptionChannelType,
    inner: Mutex<ExceptionateInner>,
}

enum ExceptionateInner {
    Init,
    Bind {
        channel: Arc<Channel>,
        rights: Rights,
    },
    Shutdown,
}

impl Exceptionate {
    /// Create an `Exceptionate`.
    pub(super) fn new(type_: ExceptionChannelType) -> Arc<Self> {
        Arc::new(Exceptionate {
            type_,
            inner: Mutex::new(ExceptionateInner::Init),
        })
    }

    /// Shutdown the exceptionate.
    pub(super) fn shutdown(&self) {
        *self.inner.lock() = ExceptionateInner::Shutdown;
    }

    /// Create an exception channel endpoint for user.
    pub fn create_channel(&self, rights: Rights) -> ZxResult<Arc<Channel>> {
        let mut inner = self.inner.lock();
        match &*inner {
            ExceptionateInner::Shutdown => return Err(ZxError::BAD_STATE),
            ExceptionateInner::Bind { channel, .. } if channel.peer().is_ok() => {
                // already has a valid channel
                return Err(ZxError::ALREADY_BOUND);
            }
            _ => {}
        }
        let (channel, user_channel) = Channel::create();
        *inner = ExceptionateInner::Bind { channel, rights };
        Ok(user_channel)
    }

    /// Whether the user-owned channel endpoint is alive.
    pub(super) fn has_channel(&self) -> bool {
        let inner = self.inner.lock();
        matches!(&*inner, ExceptionateInner::Bind { channel, .. } if channel.peer().is_ok())
    }

    /// Send exception to the user-owned endpoint.
    ///
    /// Private on purpose: everything outside this module goes through
    /// [`Exception::send_to`], which is what keeps the exception's channel
    /// kind true before the packet becomes readable.
    fn send_exception(&self, exception: &Arc<Exception>) -> ZxResult<oneshot::Receiver<()>> {
        debug!(
            "Exception: {:?} ,try send to {:?}",
            exception.type_, self.type_
        );
        let mut inner = self.inner.lock();
        let (channel, rights) = match &*inner {
            ExceptionateInner::Bind { channel, rights } => (channel, *rights),
            _ => return Err(ZxError::NEXT),
        };
        let info = ExceptionInfo {
            pid: exception.thread.proc().id(),
            tid: exception.thread.id(),
            type_: exception.type_,
            padding: Default::default(),
        };
        let (object, closed) = ExceptionObject::create(exception.clone(), rights);
        let msg = MessagePacket {
            data: info.pack(),
            handles: alloc::vec![Handle::new(object, Rights::DEFAULT_EXCEPTION)],
        };
        channel.write(msg).map_err(|err| {
            if err == ZxError::PEER_CLOSED {
                *inner = ExceptionateInner::Init;
                return ZxError::NEXT;
            }
            err
        })?;
        Ok(closed)
    }
}

#[repr(C)]
#[derive(Debug)]
struct ExceptionInfo {
    pid: KoID,
    tid: KoID,
    type_: ExceptionType,
    padding: u32,
}

impl ExceptionInfo {
    #[allow(unsafe_code)]
    fn pack(&self) -> Vec<u8> {
        let buf: [u8; size_of::<ExceptionInfo>()] = unsafe { core::mem::transmute_copy(self) };
        Vec::from(buf)
    }
}

/// The common header of all exception reports.
#[repr(C)]
#[derive(Debug, Clone)]
struct ExceptionHeader {
    /// The actual size, in bytes, of the report (including this field).
    size: u32,
    /// The type of the exception.
    type_: ExceptionType,
}

/// Data associated with an exception (siginfo in linux parlance)
/// Things available from regsets (e.g., pc) are not included here.
/// For an example list of things one might add, see linux siginfo.
#[repr(C)]
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct ExceptionContext {
    arch: ExceptionContextInner,
    synth_code: u32,
    synth_data: u32,
}

cfg_if::cfg_if! {
    if #[cfg(target_arch = "x86_64")] {
        #[repr(C)]
        #[derive(Debug, Default, Clone, PartialEq, Eq)]
        struct ExceptionContextInner {
            vector: u64,
            err_code: u64,
            cr2: u64,
        }
    } else if #[cfg(target_arch = "aarch64")] {
        #[repr(C)]
        #[derive(Debug, Default, Clone, PartialEq, Eq)]
        struct ExceptionContextInner {
            esr: u32,
            _padding1: u32,
            far: u64,
            _padding2: u64,
        }
    } else if #[cfg(target_arch = "riscv64")] {
        #[repr(C)]
        #[derive(Debug, Default, Clone, PartialEq, Eq)]
        struct ExceptionContextInner {
            scause: u64,
            stval: u64,
            _padding: u64,
        }
    }
}

/// The size of a `zx_exception_context_t`.
///
/// `zx_thread_raise_exception` takes one, and the caller's whole struct has to
/// be readable before any of it is read.
pub const EXCEPTION_CONTEXT_SIZE: usize = core::mem::size_of::<ExceptionContext>();

/// Where `synth_code` starts inside a `zx_exception_context_t`, with
/// `synth_data` in the word right after it.
///
/// The syscall layer reads those two words and nothing else, but the layout of
/// that struct lives in this file -- and differs by architecture -- so the
/// offset is published from here instead of being spelled out again there.
pub const EXCEPTION_CONTEXT_SYNTH_OFFSET: usize =
    core::mem::offset_of!(ExceptionContext, synth_code);

impl ExceptionContext {
    fn from_user_context(ctx: &UserContext) -> Self {
        let fault_vaddr = if let TrapReason::PageFault(vaddr, _) = ctx.trap_reason() {
            vaddr as u64
        } else {
            return Default::default();
        };
        #[cfg(target_arch = "x86_64")]
        let arch = ExceptionContextInner {
            vector: ctx.raw_trap_reason() as _,
            err_code: ctx.error_code() as _,
            cr2: fault_vaddr,
        };
        #[cfg(target_arch = "aarch64")]
        let arch = ExceptionContextInner {
            esr: ctx.raw_trap_reason() as _,
            far: fault_vaddr,
            ..Default::default()
        };
        #[cfg(target_arch = "riscv64")]
        let arch = ExceptionContextInner {
            scause: ctx.raw_trap_reason() as _,
            stval: fault_vaddr,
            ..Default::default()
        };
        Self {
            arch,
            synth_code: ZxError::ACCESS_DENIED as i32 as u32,
            ..Default::default()
        }
    }
}

/// Version 1 exception report, without synthetic exception data.
#[repr(C)]
#[derive(Debug, Clone)]
pub struct ExceptionReportV1 {
    header: ExceptionHeader,
    context: ExceptionContextInner,
}

/// Data reported to an exception handler for most exceptions.
#[repr(C)]
#[derive(Debug, Clone)]
pub struct ExceptionReport {
    /// The common header of all exception reports.
    header: ExceptionHeader,
    /// Exception-specific data.
    context: ExceptionContext,
}

impl ExceptionReport {
    fn new(type_: ExceptionType, cx: Option<&UserContext>) -> Self {
        ExceptionReport {
            header: ExceptionHeader {
                type_,
                size: core::mem::size_of::<ExceptionReport>() as u32,
            },
            context: cx
                .map(ExceptionContext::from_user_context)
                .unwrap_or_default(),
        }
    }

    /// A report for an exception the kernel or the thread raised, rather than
    /// the hardware.
    ///
    /// There is no trap frame behind it, so the architectural half stays zero
    /// and the two synthetic words are the caller's.
    fn new_synth(type_: ExceptionType, synth_code: u32, synth_data: u32) -> Self {
        ExceptionReport {
            header: ExceptionHeader {
                type_,
                size: core::mem::size_of::<ExceptionReport>() as u32,
            },
            context: ExceptionContext {
                arch: Default::default(),
                synth_code,
                synth_data,
            },
        }
    }

    pub(super) fn as_v1(&self) -> ExceptionReportV1 {
        ExceptionReportV1 {
            header: ExceptionHeader {
                type_: self.header.type_,
                size: core::mem::size_of::<ExceptionReportV1>() as u32,
            },
            context: self.context.arch.clone(),
        }
    }
}

/// Type of exception
#[allow(missing_docs)]
#[repr(u32)]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ExceptionType {
    General = 0x008,
    FatalPageFault = 0x108,
    UndefinedInstruction = 0x208,
    SoftwareBreakpoint = 0x308,
    HardwareBreakpoint = 0x408,
    UnalignedAccess = 0x508,
    // exceptions generated by kernel instead of the hardware
    Synth = 0x8000,
    ThreadStarting = 0x8008,
    ThreadExiting = 0x8108,
    PolicyError = 0x8208,
    ProcessStarting = 0x8308,
    /// `ZX_EXCP_USER`: raised by the thread itself through
    /// `zx_thread_raise_exception`, not by anything that went wrong. It is the
    /// only type that call accepts, and the only one whose `synth_code` and
    /// `synth_data` come from user space instead of from a trap frame.
    User = 0x8309,
}

impl ExceptionType {
    /// Is the exception type generated by kernel instead of the hardware.
    pub fn is_synth(self) -> bool {
        (self as u32) & (ExceptionType::Synth as u32) != 0
    }

    /// Does an exception of this type that no handler takes kill the
    /// process?
    ///
    /// The hardware ones do, and so does a policy error: Zircon sends both
    /// down the same `dispatch_user_exception` and kills with
    /// `ZX_TASK_RETCODE_EXCEPTION_KILL` when it comes back unhandled --
    /// `ChannelTest.ChannelFullException` writes until exactly that happens
    /// and then waits for the process to be gone. The other synthetic ones
    /// are the kernel telling a debugger that something happened (a thread
    /// started, a thread exited, a process is starting, a thread raised one
    /// itself), and nobody is obliged to listen.
    pub fn kills_when_unhandled(self) -> bool {
        !self.is_synth() || self == ExceptionType::PolicyError
    }
}

/// Type of the exception channel
#[repr(u32)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) enum ExceptionChannelType {
    None = 0,
    Debugger = 1,
    Thread = 2,
    Process = 3,
    Job = 4,
    JobDebugger = 5,
}

/// The exception object received from the exception channel.
///
/// This will be transmitted to registered exception handlers in userspace
/// and provides them with exception state and control functionality.
/// We do not send exception directly since it's hard to figure out
/// when will the handle close.
pub struct ExceptionObject {
    base: KObjectBase,
    exception: Arc<Exception>,
    /// Task rights copied from `Exceptionate`.
    rights: Rights,
    close_signal: Option<oneshot::Sender<()>>,
}

impl_kobject!(ExceptionObject);

impl ExceptionObject {
    /// Create an kernel object of `Exception`.
    ///
    /// Return the object and a `Receiver` of the object dropped event.
    fn create(exception: Arc<Exception>, rights: Rights) -> (Arc<Self>, oneshot::Receiver<()>) {
        let (sender, receiver) = oneshot::channel();
        let object = Arc::new(ExceptionObject {
            base: KObjectBase::new(),
            exception,
            rights,
            close_signal: Some(sender),
        });
        (object, receiver)
    }

    /// Create a handle for the exception's thread.
    pub fn get_thread_handle(&self) -> Handle {
        Handle::new(
            self.exception.thread.clone(),
            self.rights & Rights::DEFAULT_THREAD,
        )
    }

    /// Create a handle for the exception's process.
    pub fn get_process_handle(&self) -> ZxResult<Handle> {
        if self.exception.current_channel_type() == ExceptionChannelType::Thread {
            return Err(ZxError::ACCESS_DENIED);
        }
        Ok(Handle::new(
            self.exception.thread.proc().clone(),
            self.rights & Rights::DEFAULT_PROCESS,
        ))
    }

    /// Get what closing the exception handle will do, as a
    /// `ZX_EXCEPTION_STATE_*` value.
    pub fn state(&self) -> u32 {
        self.exception.inner.lock().state as u32
    }

    /// Set what closing the exception handle will do, from a
    /// `ZX_EXCEPTION_STATE_*` value.
    pub fn set_state(&self, state: u32) -> ZxResult {
        self.exception.inner.lock().state = ExceptionState::parse(state)?;
        Ok(())
    }

    /// Get whether the debugger gets a 'second chance' at handling the exception
    /// if the process-level handler fails to do so.
    pub fn strategy(&self) -> u32 {
        self.exception.inner.lock().second_chance as u32
    }

    /// Set whether the debugger gets a 'second chance' at handling the exception
    /// if the process-level handler fails to do so.
    pub fn set_strategy(&self, strategy: u32) -> ZxResult {
        if strategy > 1 {
            return Err(ZxError::INVALID_ARGS);
        }
        let mut inner = self.exception.inner.lock();
        match inner.current_channel_type {
            ExceptionChannelType::Debugger | ExceptionChannelType::JobDebugger => {
                inner.second_chance = strategy == 1;
                Ok(())
            }
            _ => Err(ZxError::BAD_STATE),
        }
    }
}

impl Drop for ExceptionObject {
    fn drop(&mut self) {
        self.close_signal.take().unwrap().send(()).ok();
    }
}

/// An Exception represents a single currently-active exception.
pub(super) struct Exception {
    thread: Arc<Thread>,
    type_: ExceptionType,
    report: ExceptionReport,
    inner: Mutex<ExceptionInner>,
}

struct ExceptionInner {
    current_channel_type: ExceptionChannelType,
    state: ExceptionState,
    second_chance: bool,
}

/// What closing the exception handle does: the `ZX_EXCEPTION_STATE_*` values.
///
/// This is three states and not a `handled` boolean because the state a
/// handler sets is not only "did I deal with it". `ThreadExit` deals with it
/// too, and asks for the opposite of a resume: there are faults that cannot be
/// resumed from at all, and a handler that can only say `Handled` would put
/// the thread back on the instruction that just faulted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ExceptionState {
    /// `ZX_EXCEPTION_STATE_TRY_NEXT`: this handler declines; the exception
    /// goes on to the next channel in the chain.
    TryNext = 0,
    /// `ZX_EXCEPTION_STATE_HANDLED`: the exception is resolved and the thread
    /// resumes where it was.
    Handled = 1,
    /// `ZX_EXCEPTION_STATE_THREAD_EXIT`: the exception is resolved and the
    /// thread exits instead of resuming.
    ThreadExit = 2,
}

impl ExceptionState {
    /// Read a `ZX_EXCEPTION_STATE_*` word, or `INVALID_ARGS`.
    fn parse(state: u32) -> ZxResult<Self> {
        match state {
            0 => Ok(Self::TryNext),
            1 => Ok(Self::Handled),
            2 => Ok(Self::ThreadExit),
            _ => Err(ZxError::INVALID_ARGS),
        }
    }
}

impl Exception {
    /// Create an `Exception`.
    pub fn new(thread: &Arc<Thread>, type_: ExceptionType, cx: Option<&UserContext>) -> Arc<Self> {
        Arc::new(Exception {
            thread: thread.clone(),
            type_,
            report: ExceptionReport::new(type_, cx),
            inner: Mutex::new(ExceptionInner {
                current_channel_type: ExceptionChannelType::None,
                state: ExceptionState::TryNext,
                second_chance: false,
            }),
        })
    }

    /// Create an `Exception` that nothing trapped for: the kernel raised it
    /// (`PolicyError`) or the thread raised it on itself (`User`).
    ///
    /// `synth_code` and `synth_data` are the two `zx_exception_context_t`
    /// words, passed through untouched; nothing else about the thread is read,
    /// because there is no trap frame to read.
    pub(super) fn new_synth(
        thread: &Arc<Thread>,
        type_: ExceptionType,
        synth_code: u32,
        synth_data: u32,
    ) -> Arc<Self> {
        Arc::new(Exception {
            thread: thread.clone(),
            type_,
            report: ExceptionReport::new_synth(type_, synth_code, synth_data),
            inner: Mutex::new(ExceptionInner {
                current_channel_type: ExceptionChannelType::None,
                state: ExceptionState::TryNext,
                second_chance: false,
            }),
        })
    }

    /// Handle the exception.
    ///
    /// Note that it's possible that this may returns before exception was send to any exception channel.
    /// This happens only when the thread is killed before we send the exception.
    pub async fn handle(self: &Arc<Self>) {
        let result = match self.type_ {
            ExceptionType::ProcessStarting => {
                self.handle_with(JobDebuggerIterator::new(self.thread.proc().job()), true)
                    .await
            }
            ExceptionType::ThreadStarting | ExceptionType::ThreadExiting => {
                self.handle_with(Some(self.thread.proc().debug_exceptionate()), false)
                    .await
            }
            // A user-raised exception goes up the job debugger chain and stops
            // at the first debugger that takes it, the same shape as
            // `ProcessStarting`. It never reaches the process or thread
            // channels: `zx_thread_raise_exception` only names the job
            // debugger as a target.
            ExceptionType::User => {
                self.handle_with(JobDebuggerIterator::new(self.thread.proc().job()), true)
                    .await
            }
            _ => {
                self.handle_with(ExceptionateIterator::new(self), false)
                    .await
            }
        };
        match result {
            // A handler asked for `ZX_EXCEPTION_STATE_THREAD_EXIT`: the
            // exception is resolved, but the thread must not go back to the
            // instruction that raised it. Making it dying is what the kill
            // path already does, so `run_user` leaves the loop on its next
            // turn and runs the `ThreadExiting` exception as usual.
            Ok(ExceptionState::ThreadExit) => self.thread.exit_from_exception(),
            Err(ZxError::NEXT) if self.type_.kills_when_unhandled() => {
                // Nobody handled the exception, kill myself. With the
                // exception's own code, not `zx_task_kill`'s: Zircon's
                // `dispatch_user_exception` kills with
                // `ZX_TASK_RETCODE_EXCEPTION_KILL`, and that is how a runner
                // reading `return_code` tells a crash from a kill.
                self.thread.proc().exit(super::TASK_RETCODE_EXCEPTION_KILL);
            }
            _ => {}
        }
    }

    /// Whether any handler [`handle`](Self::handle) would offer this
    /// exception to has a channel bound right now: the same walk, without
    /// sending anything.
    pub fn may_be_handled(self: &Arc<Self>) -> bool {
        match self.type_ {
            ExceptionType::ProcessStarting | ExceptionType::User => {
                JobDebuggerIterator::new(self.thread.proc().job()).any(|e| e.has_channel())
            }
            ExceptionType::ThreadStarting | ExceptionType::ThreadExiting => {
                self.thread.proc().debug_exceptionate().has_channel()
            }
            _ => ExceptionateIterator::new(self).any(|e| e.has_channel()),
        }
    }

    /// Hand this exception to one handler, saying which kind of channel it is
    /// going out on **before** the packet can be read.
    ///
    /// The order matters, and that is why the two live in one function. The
    /// moment `send_exception` returns, the packet is sitting readable on the
    /// handler's end of the channel, and a handler on another CPU can already
    /// be holding the exception handle that came with it. Both
    /// `zx_exception_get_process` and `zx_exception_set_strategy` answer from
    /// `current_channel_type`, so publishing it *after* the send left a window
    /// in which it still read `None`: a **thread**-level handler was handed a
    /// process handle the API says it may never have, and a debugger asking
    /// for its second chance got `BAD_STATE` instead.
    ///
    /// A handler that declines gives the exception back, so the next one in
    /// the chain does not inherit its kind.
    pub(super) fn send_to(
        self: &Arc<Self>,
        exceptionate: &Arc<Exceptionate>,
    ) -> ZxResult<oneshot::Receiver<()>> {
        self.inner.lock().current_channel_type = exceptionate.type_;
        exceptionate.send_exception(self).inspect_err(|_| {
            self.inner.lock().current_channel_type = ExceptionChannelType::None;
        })
    }

    /// Handle the exception with a customized iterator.
    ///
    /// If `first_only` is true, this will only send exception to the first one that received the exception
    /// even when the exception is not handled.
    async fn handle_with(
        self: &Arc<Self>,
        exceptionates: impl IntoIterator<Item = Arc<Exceptionate>>,
        first_only: bool,
    ) -> ZxResult<ExceptionState> {
        for exceptionate in exceptionates.into_iter() {
            let closed = match self.send_to(&exceptionate) {
                // This channel is not available now!
                Err(ZxError::NEXT) => continue,
                res => res?,
            };
            // If this error, the sender is dropped, and the handle should also be closed.
            closed.await.ok();
            let state = {
                let mut inner = self.inner.lock();
                inner.current_channel_type = ExceptionChannelType::None;
                inner.state
            };
            // Anything but `TryNext` ends the chain: the handler resolved the
            // exception, whether by resuming the thread or by ending it.
            if state != ExceptionState::TryNext || first_only {
                return Ok(state);
            }
        }
        Err(ZxError::NEXT)
    }

    /// Get the exception's channel type.
    pub fn current_channel_type(&self) -> ExceptionChannelType {
        self.inner.lock().current_channel_type
    }

    /// Get a report of the exception.
    pub fn report(&self) -> ExceptionReport {
        self.report.clone()
    }
}

/// An iterator used to find Exceptionates used while handling the exception
/// This is only used to handle normal exceptions (Architectural & Policy)
/// We can use rust generator instead here but that is somehow not stable
/// Exception handlers are tried in the following order:
/// - process debugger
/// - thread
/// - process
/// - process debugger (in dealing with a second-chance exception)
/// - job (first owning job, then its parent job, and so on up to root job)
struct ExceptionateIterator<'a> {
    exception: &'a Exception,
    state: ExceptionateIteratorState,
}

/// The state used in ExceptionateIterator.
/// Name of options is what to consider next
enum ExceptionateIteratorState {
    Debug(bool),
    Thread,
    Process,
    Job(Arc<Job>),
    Finished,
}

impl<'a> ExceptionateIterator<'a> {
    fn new(exception: &'a Exception) -> Self {
        ExceptionateIterator {
            exception,
            state: ExceptionateIteratorState::Debug(false),
        }
    }
}

impl<'a> Iterator for ExceptionateIterator<'a> {
    type Item = Arc<Exceptionate>;
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            match &self.state {
                ExceptionateIteratorState::Debug(second_chance) => {
                    if *second_chance && !self.exception.inner.lock().second_chance {
                        self.state =
                            ExceptionateIteratorState::Job(self.exception.thread.proc().job());
                        continue;
                    }
                    let proc = self.exception.thread.proc();
                    self.state = if *second_chance {
                        ExceptionateIteratorState::Job(self.exception.thread.proc().job())
                    } else {
                        ExceptionateIteratorState::Thread
                    };
                    return Some(proc.debug_exceptionate());
                }
                ExceptionateIteratorState::Thread => {
                    self.state = ExceptionateIteratorState::Process;
                    return Some(self.exception.thread.exceptionate());
                }
                ExceptionateIteratorState::Process => {
                    let proc = self.exception.thread.proc();
                    self.state = ExceptionateIteratorState::Debug(true);
                    return Some(proc.exceptionate());
                }
                ExceptionateIteratorState::Job(job) => {
                    let parent = job.parent();
                    let result = job.exceptionate();
                    self.state = parent.map_or(
                        ExceptionateIteratorState::Finished,
                        ExceptionateIteratorState::Job,
                    );
                    return Some(result);
                }
                ExceptionateIteratorState::Finished => return None,
            }
        }
    }
}

/// Walks the job debugger exceptionates: the process's own job first, then
/// its parent, and so on up to the root job.
///
/// Used by `ProcessStarting` and by `User` (`zx_thread_raise_exception`), the
/// two types whose only handler is a job debugger. Both pass `first_only =
/// true`, so delivery stops at the nearest job that has a debugger attached;
/// jobs without one are skipped rather than ending the walk.
struct JobDebuggerIterator {
    job: Option<Arc<Job>>,
}

impl JobDebuggerIterator {
    /// Create a new JobDebuggerIterator
    fn new(job: Arc<Job>) -> Self {
        JobDebuggerIterator { job: Some(job) }
    }
}

impl Iterator for JobDebuggerIterator {
    type Item = Arc<Exceptionate>;
    fn next(&mut self) -> Option<Self::Item> {
        let result = self.job.as_ref().map(|job| job.debug_exceptionate());
        self.job = self.job.as_ref().and_then(|job| job.parent());
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task::*;
    use alloc::boxed::Box;
    use core::convert::TryInto;

    #[test]
    fn exceptionate_iterator() {
        let parent_job = Job::root();
        let job = parent_job.create_child().unwrap();
        let proc = Process::create(&job, "proc").unwrap();
        let thread = Thread::create(&proc, "thread").unwrap();

        let exception = Exception::new(&thread, ExceptionType::Synth, None);
        let actual: Vec<_> = ExceptionateIterator::new(&exception).collect();
        let expected = [
            proc.debug_exceptionate(),
            thread.exceptionate(),
            proc.exceptionate(),
            job.exceptionate(),
            parent_job.exceptionate(),
        ];
        assert_eq!(actual.len(), expected.len());
        for (actual, expected) in actual.iter().zip(expected.iter()) {
            assert!(Arc::ptr_eq(&actual, expected));
        }
    }

    #[test]
    fn exceptionate_iterator_second_chance() {
        let parent_job = Job::root();
        let job = parent_job.create_child().unwrap();
        let proc = Process::create(&job, "proc").unwrap();
        let thread = Thread::create(&proc, "thread").unwrap();

        let exception = Exception::new(&thread, ExceptionType::Synth, None);
        exception.inner.lock().second_chance = true;
        let actual: Vec<_> = ExceptionateIterator::new(&exception).collect();
        let expected = [
            proc.debug_exceptionate(),
            thread.exceptionate(),
            proc.exceptionate(),
            proc.debug_exceptionate(),
            job.exceptionate(),
            parent_job.exceptionate(),
        ];
        assert_eq!(actual.len(), expected.len());
        for (actual, expected) in actual.iter().zip(expected.iter()) {
            assert!(Arc::ptr_eq(&actual, expected));
        }
    }

    /// `ZX_EXCP_USER` is `ZX_EXCP_SYNTH_BASE | 0x309`, and getting that number
    /// wrong is invisible from inside the kernel: the call would just reject
    /// every request as `INVALID_ARGS`, which looks exactly like a caller
    /// passing the wrong type.
    #[test]
    fn the_user_exception_type_is_the_number_zircon_publishes() {
        assert_eq!(ExceptionType::User as u32, 0x309 | 0x8000);
    }

    /// And it has to read as synthetic, because that is the single bit that
    /// decides a user-raised exception nobody listens to does not kill the
    /// process.
    #[test]
    fn a_user_exception_is_synthetic_and_an_architectural_one_is_not() {
        assert!(ExceptionType::User.is_synth());
        assert!(!ExceptionType::FatalPageFault.is_synth());
    }

    /// The caller's two words reach the report untouched, and the
    /// architectural half stays zero: there was no trap, so there is nothing
    /// to put there. Reporting a stale or borrowed trap frame here would hand
    /// a debugger a fault address for something that never faulted.
    #[test]
    fn a_user_report_carries_the_callers_words_and_no_trap_frame() {
        let report = ExceptionReport::new_synth(ExceptionType::User, 0x1234_5678, 0x9abc_def0);
        assert_eq!(report.header.type_, ExceptionType::User);
        assert_eq!(report.context.synth_code, 0x1234_5678);
        assert_eq!(report.context.synth_data, 0x9abc_def0);
        assert_eq!(report.context.arch, Default::default());
    }

    /// The syscall layer reads those two words by offset, out of a struct
    /// whose layout lives here and differs by architecture. If the offset ever
    /// stops pointing at `synth_code`, the call silently reports whatever word
    /// is there instead, so it is pinned to the struct itself rather than to a
    /// number.
    ///
    /// `exception_context_layout_tests` next door pins the same offsets to
    /// their x86_64 values; this one pins the two *published* constants to the
    /// struct on every architecture, which is what the reader of them needs.
    #[test]
    fn the_published_offset_points_at_the_two_synthetic_words() {
        assert_eq!(
            EXCEPTION_CONTEXT_SYNTH_OFFSET,
            core::mem::size_of::<ExceptionContextInner>()
        );
        assert_eq!(
            EXCEPTION_CONTEXT_SIZE,
            EXCEPTION_CONTEXT_SYNTH_OFFSET + 2 * core::mem::size_of::<u32>()
        );
        assert_eq!(
            core::mem::offset_of!(ExceptionContext, synth_data),
            EXCEPTION_CONTEXT_SYNTH_OFFSET + core::mem::size_of::<u32>()
        );
    }

    /// Nobody listening is success. A `zx_thread_raise_exception` with no
    /// debugger anywhere up the job tree returns `ZX_OK` and leaves the
    /// process alone: the C runtime reports a failed assertion this way and
    /// then decides for itself whether to die, so killing it here would turn
    /// a diagnostic into a crash.
    ///
    /// The control for this one is
    /// [`only_an_unhandled_hardware_fault_kills_the_process`], which fails if
    /// `handle()` ever stops killing anything at all.
    #[async_std::test]
    async fn a_user_exception_nobody_listens_to_leaves_the_process_alone() {
        let thread = a_thread();
        let proc = thread.proc().clone();

        Exception::new_synth(&thread, ExceptionType::User, 1, 2)
            .handle()
            .await;

        // Not exited at all, rather than "not exited with one particular
        // code": a wrong kill with any other code passed the old check.
        assert!(
            !matches!(proc.status(), Status::Exited(_)),
            "a user-raised exception nobody listened to killed the process: {:?}",
            proc.status()
        );
    }

    #[test]
    fn job_debugger_iterator() {
        let parent_job = Job::root();
        let job = parent_job.create_child().unwrap();
        let child_job = job.create_child().unwrap();
        let _grandson_job = child_job.create_child().unwrap();

        let actual: Vec<_> = JobDebuggerIterator::new(child_job.clone()).collect();
        let expected = [
            child_job.debug_exceptionate(),
            job.debug_exceptionate(),
            parent_job.debug_exceptionate(),
        ];
        assert_eq!(actual.len(), expected.len());
        for (actual, expected) in actual.iter().zip(expected.iter()) {
            assert!(Arc::ptr_eq(&actual, expected));
        }
    }

    #[async_std::test]
    async fn exception_handling() {
        let parent_job = Job::root();
        let job = parent_job.create_child().unwrap();
        let proc = Process::create(&job, "proc").unwrap();
        let thread = Thread::create(&proc, "thread").unwrap();

        let exception = Exception::new(&thread, ExceptionType::Synth, None);

        // This is used to verify that exceptions are handled in a specific order
        let handled_order = Arc::new(Mutex::new(Vec::<usize>::new()));

        let create_handler = |exceptionate: &Arc<Exceptionate>,
                              should_receive: bool,
                              should_handle: bool,
                              order: usize| {
            let channel = exceptionate
                .create_channel(Rights::DEFAULT_THREAD | Rights::DEFAULT_PROCESS)
                .unwrap();
            let handled_order = handled_order.clone();

            async_std::task::spawn(async move {
                // wait for the channel is ready
                let channel_object: Arc<dyn KernelObject> = channel.clone();
                channel_object
                    .wait_signal(Signal::READABLE | Signal::PEER_CLOSED)
                    .await;

                if !should_receive {
                    // channel should be closed without message
                    assert_eq!(channel.read().err(), Some(ZxError::PEER_CLOSED));
                    return;
                }

                // we should get the exception here
                let data = channel.read().unwrap();
                assert_eq!(data.handles.len(), 1);
                let exception = data.handles[0]
                    .object
                    .clone()
                    .downcast_arc::<ExceptionObject>()
                    .unwrap();
                if should_handle {
                    exception.set_state(1).unwrap();
                }
                // record the order of the handler used
                handled_order.lock().push(order);
            })
        };

        // proc debug should get the exception first
        create_handler(&proc.debug_exceptionate(), true, false, 0);
        // thread should get the exception next
        create_handler(&thread.exceptionate(), true, false, 1);
        // here we omit proc to test that we can handle the case that there is none handler
        // job should get the exception and handle it next
        create_handler(&job.exceptionate(), true, true, 3);
        // since exception is handled we should not get it from parent job
        create_handler(&parent_job.exceptionate(), false, false, 4);

        exception.handle().await;

        // terminate handlers by shutdown the related exceptionates
        thread.exceptionate().shutdown();
        proc.debug_exceptionate().shutdown();
        job.exceptionate().shutdown();
        parent_job.exceptionate().shutdown();

        // test for the order: proc debug -> thread -> job
        assert_eq!(handled_order.lock().clone(), vec![0, 1, 3]);
    }

    /// A thread of its own job and process, so nothing here shares an
    /// exceptionate with anything else.
    fn a_thread() -> Arc<Thread> {
        let job = Job::root().create_child().unwrap();
        let proc = Process::create(&job, "proc").unwrap();
        Thread::create(&proc, "thread").unwrap()
    }

    fn page_fault(thread: &Arc<Thread>) -> Arc<Exception> {
        Exception::new(thread, ExceptionType::FatalPageFault, None)
    }

    #[test]
    /// `zx_task_create_exception_channel` gives out one endpoint at a time, and
    /// the seat opens again when the handler lets go of its end -- a debugger
    /// that crashed must not lock the task out of ever being debugged again.
    fn a_task_has_one_exception_channel_at_a_time() {
        let e = Exceptionate::new(ExceptionChannelType::Thread);
        let handler = e.create_channel(Rights::DEFAULT_THREAD).unwrap();
        assert!(e.has_channel());
        assert_eq!(
            e.create_channel(Rights::DEFAULT_THREAD).err(),
            Some(ZxError::ALREADY_BOUND),
        );

        drop(handler);
        assert!(!e.has_channel(), "the seat is free once the handler goes");
        let _second = e.create_channel(Rights::DEFAULT_THREAD).unwrap();
        assert!(e.has_channel());
    }

    #[test]
    /// Shutdown is how a dying task stops accepting handlers, and it is final:
    /// it is not the same state as "nobody has asked yet".
    fn a_shut_down_exceptionate_takes_no_more_handlers() {
        let e = Exceptionate::new(ExceptionChannelType::Thread);
        let _handler = e.create_channel(Rights::DEFAULT_THREAD).unwrap();
        e.shutdown();
        assert!(!e.has_channel());
        assert_eq!(
            e.create_channel(Rights::DEFAULT_THREAD).err(),
            Some(ZxError::BAD_STATE),
        );

        let thread = a_thread();
        assert_eq!(
            e.send_exception(&page_fault(&thread)).err(),
            Some(ZxError::NEXT),
            "a shut down handler is skipped, not an error the thread sees",
        );
    }

    #[test]
    /// `NEXT` is how one link in the handler chain says "not me": nobody
    /// listening, and a handler that has closed its end, both mean the same
    /// thing to `handle_with`, which is to try the next one.
    fn an_exceptionate_nobody_is_listening_to_says_next() {
        let thread = a_thread();
        let exception = page_fault(&thread);
        let e = Exceptionate::new(ExceptionChannelType::Thread);
        assert_eq!(e.send_exception(&exception).err(), Some(ZxError::NEXT));

        let handler = e.create_channel(Rights::DEFAULT_THREAD).unwrap();
        assert!(e.send_exception(&exception).is_ok());
        drop(handler);
        assert_eq!(e.send_exception(&exception).err(), Some(ZxError::NEXT));

        // And the seat is given up on the way out, so the next handler to ask
        // for it gets it rather than `ALREADY_BOUND` for a channel that is
        // never going to answer.
        assert!(!e.has_channel());
        assert!(e.create_channel(Rights::DEFAULT_THREAD).is_ok());
    }

    #[test]
    /// What the handler reads off the channel is `zx_exception_info_t`, laid
    /// out for a program that is not this kernel: two koids, the type, and the
    /// padding that makes it 24 bytes. Plus one handle, the exception object.
    fn the_packet_names_the_process_and_the_thread_that_faulted() {
        let thread = a_thread();
        let e = Exceptionate::new(ExceptionChannelType::Thread);
        let handler = e.create_channel(Rights::DEFAULT_THREAD).unwrap();
        // Kept, so the exception object in the packet stays unsignalled.
        let _closed = e.send_exception(&page_fault(&thread)).unwrap();

        let packet = handler.read().unwrap();
        assert_eq!(packet.data.len(), 24);
        let word = |at: usize| u64::from_ne_bytes(packet.data[at..at + 8].try_into().unwrap());
        let half = |at: usize| u32::from_ne_bytes(packet.data[at..at + 4].try_into().unwrap());
        assert_eq!(word(0), thread.proc().id(), "pid");
        assert_eq!(word(8), thread.id(), "tid");
        assert_eq!(half(16), ExceptionType::FatalPageFault as u32, "type");
        assert_eq!(half(20), 0, "padding");

        assert_eq!(packet.handles.len(), 1);
        let object = packet.handles[0]
            .object
            .clone()
            .downcast_arc::<ExceptionObject>()
            .unwrap();
        assert_eq!(object.state(), 0, "not handled until the handler says so");
    }

    #[test]
    /// The report a debugger reads carries its own length, and the v1 form is
    /// the same report without the synthetic tail. Both numbers are the ABI,
    /// so they are worth pinning: a field added to `ExceptionContext` without
    /// a matching change on the other side reads as garbage.
    fn an_exception_report_is_the_size_it_says_it_is() {
        let report = ExceptionReport::new(ExceptionType::FatalPageFault, None);
        assert_eq!(report.header.size as usize, size_of::<ExceptionReport>());
        assert_eq!(report.header.type_, ExceptionType::FatalPageFault);

        let v1 = report.as_v1();
        assert_eq!(v1.header.size as usize, size_of::<ExceptionReportV1>());
        assert_eq!(v1.header.type_, report.header.type_);
        assert!(
            size_of::<ExceptionReportV1>() < size_of::<ExceptionReport>(),
            "v1 is the report without the synthetic fields",
        );
        assert_eq!(
            size_of::<ExceptionReportV1>(),
            size_of::<ExceptionHeader>() + size_of::<ExceptionContextInner>(),
        );
        assert_eq!(size_of::<ExceptionInfo>(), 24);
        assert_eq!(size_of::<ExceptionHeader>(), 8);
    }

    #[test]
    /// `zx_exception_set_state` takes the three `ZX_EXCEPTION_STATE_*` words
    /// and nothing else, and `zx_exception_set_strategy` really is a boolean.
    /// Anything outside each set is an error rather than a truncation to some
    /// bit of it.
    ///
    /// The state used to be a boolean too, and `2` --
    /// `ZX_EXCEPTION_STATE_THREAD_EXIT` -- was refused. That is the value
    /// `Property.RegisterFsNonuser` sets on a fault it cannot resume from, so
    /// the refusal left the exception unresolved and the whole core-tests
    /// process was killed in the middle of the suite.
    fn the_state_takes_the_three_zircon_words_and_the_strategy_a_boolean() {
        let thread = a_thread();
        let exception = page_fault(&thread);
        exception.inner.lock().current_channel_type = ExceptionChannelType::Debugger;
        let (object, _closed) = ExceptionObject::create(exception, Rights::DEFAULT_THREAD);

        assert_eq!(object.state(), 0);
        for state in [1, 2, 0] {
            object.set_state(state).unwrap();
            assert_eq!(object.state(), state);
        }
        for refused in [3, 4, u32::MAX] {
            assert_eq!(
                object.set_state(refused).err(),
                Some(ZxError::INVALID_ARGS),
                "{}",
                refused
            );
            assert_eq!(object.state(), 0, "a refused set changes nothing");
        }

        assert_eq!(object.strategy(), 0);
        assert_eq!(object.set_strategy(2).err(), Some(ZxError::INVALID_ARGS));
        assert_eq!(object.strategy(), 0);
        object.set_strategy(1).unwrap();
        assert_eq!(object.strategy(), 1);
    }

    #[test]
    /// Only a debugger can ask for a second chance, because the second chance
    /// *is* the debugger being tried again after the process handler passed.
    /// Everyone else gets `BAD_STATE`, and the flag stays where it was.
    fn only_a_debugger_gets_a_second_chance() {
        let thread = a_thread();
        let exception = page_fault(&thread);
        let (object, _closed) = ExceptionObject::create(exception.clone(), Rights::DEFAULT_THREAD);

        for kind in [
            ExceptionChannelType::None,
            ExceptionChannelType::Thread,
            ExceptionChannelType::Process,
            ExceptionChannelType::Job,
        ] {
            exception.inner.lock().current_channel_type = kind;
            assert_eq!(
                object.set_strategy(1).err(),
                Some(ZxError::BAD_STATE),
                "{:?} asked for a second chance",
                kind,
            );
            assert_eq!(object.strategy(), 0);
        }

        for kind in [
            ExceptionChannelType::Debugger,
            ExceptionChannelType::JobDebugger,
        ] {
            exception.inner.lock().current_channel_type = kind;
            object.set_strategy(1).unwrap();
            assert_eq!(object.strategy(), 1);
            object.set_strategy(0).unwrap();
        }
    }

    #[test]
    /// A thread-level handler is given the faulting thread and nothing above
    /// it; the process handle is the debugger's. And both handles carry the
    /// rights the exceptionate was opened with, narrowed to what the kind of
    /// object allows -- never more.
    fn a_thread_handler_does_not_get_a_handle_to_the_process() {
        let thread = a_thread();
        let exception = page_fault(&thread);
        // A job's exceptionate opens with a job's rights, which is what tells
        // the two masks below apart: `ENUMERATE` survives into a process
        // handle and not into a thread handle.
        let (object, _closed) = ExceptionObject::create(exception.clone(), Rights::DEFAULT_JOB);

        exception.inner.lock().current_channel_type = ExceptionChannelType::Thread;
        assert_eq!(
            object.get_process_handle().err(),
            Some(ZxError::ACCESS_DENIED),
        );

        exception.inner.lock().current_channel_type = ExceptionChannelType::Debugger;
        let process = object.get_process_handle().unwrap();
        assert!(Arc::ptr_eq(
            &process.object.clone().downcast_arc::<Process>().unwrap(),
            thread.proc(),
        ));
        assert_eq!(
            process.rights,
            Rights::DEFAULT_JOB & Rights::DEFAULT_PROCESS
        );
        assert!(process.rights.contains(Rights::ENUMERATE));
        assert!(!process.rights.contains(Rights::MANAGE_JOB), "and no more");

        let handle = object.get_thread_handle();
        assert!(Arc::ptr_eq(
            &handle.object.clone().downcast_arc::<Thread>().unwrap(),
            &thread,
        ));
        assert_eq!(handle.rights, Rights::DEFAULT_JOB & Rights::DEFAULT_THREAD);
        assert!(
            !handle.rights.contains(Rights::ENUMERATE),
            "a thread is not something you enumerate the children of",
        );

        // A handler opened with less than the default keeps less.
        let (thin, _closed) = ExceptionObject::create(exception, Rights::INSPECT);
        assert_eq!(thin.get_thread_handle().rights, Rights::INSPECT);
    }

    #[test]
    /// The thread that faulted is waiting on the exception object going away,
    /// so letting go of the last handle is what resumes it. That signal is the
    /// whole reason the object exists rather than the exception being sent.
    fn letting_go_of_the_exception_object_is_what_wakes_the_thread() {
        let thread = a_thread();
        let (object, mut closed) = ExceptionObject::create(page_fault(&thread), Rights::INSPECT);
        assert_eq!(closed.try_recv(), Ok(None), "still held, still waiting");

        let second = object.clone();
        drop(object);
        assert_eq!(
            closed.try_recv(),
            Ok(None),
            "one of two handles is not enough"
        );
        drop(second);
        assert_eq!(closed.try_recv(), Ok(Some(())), "the last one wakes it");
    }

    #[test]
    /// An exception that is not a fault has no fault to report, and the early
    /// return in `from_user_context` is the only thing standing between it and
    /// the architecture's fault-syndrome registers -- which, at this point in
    /// the exception's life, hold whatever the last real fault put there.
    /// (On aarch64 that read was `unimplemented!()` until this batch, so the
    /// guard was also the only thing keeping the kernel up.)
    fn an_exception_that_is_not_a_fault_reports_no_fault() {
        let quiet = UserContext::new();
        let with_context = ExceptionReport::new(ExceptionType::ThreadStarting, Some(&quiet));
        let without = ExceptionReport::new(ExceptionType::ThreadStarting, None);
        assert_eq!(with_context.context, without.context);
        assert_eq!(with_context.context, ExceptionContext::default());
    }

    #[test]
    /// A handler can read the packet the instant the send returns, so which
    /// kind of channel the exception went out on has to be true by then:
    /// `zx_exception_get_process` and `zx_exception_set_strategy` both answer
    /// from it, and a thread-level handler reaching the process is the one the
    /// API forbids outright.
    fn the_channel_kind_is_true_before_the_packet_can_be_read() {
        let thread = a_thread();
        let exception = page_fault(&thread);
        let e = Exceptionate::new(ExceptionChannelType::Thread);
        let handler = e.create_channel(Rights::DEFAULT_THREAD).unwrap();
        // Kept, so the exception object in the packet stays alive.
        let _closed = exception.send_to(&e).unwrap();
        assert_eq!(
            exception.current_channel_type(),
            ExceptionChannelType::Thread,
        );

        let packet = handler.read().unwrap();
        let object = packet.handles[0]
            .object
            .clone()
            .downcast_arc::<ExceptionObject>()
            .unwrap();
        assert_eq!(
            object.get_process_handle().err(),
            Some(ZxError::ACCESS_DENIED),
            "a thread handler must not reach the process",
        );
        assert_eq!(
            object.set_strategy(1).err(),
            Some(ZxError::BAD_STATE),
            "and it is not a debugger either",
        );
    }

    #[test]
    /// And "by then" means exactly this: `Channel::write` raises `READABLE` on
    /// the handler's end from inside the send, and the signal callbacks run
    /// there and then. That is the earliest instant a handler on another CPU
    /// could have the packet, so it is the instant the kind has to be right --
    /// which is why the publish and the send live in one function instead of
    /// being two statements of the caller's loop.
    fn the_kind_is_already_right_where_a_handler_could_first_look() {
        let thread = a_thread();
        let exception = page_fault(&thread);
        let e = Exceptionate::new(ExceptionChannelType::Thread);
        let handler = e.create_channel(Rights::DEFAULT_THREAD).unwrap();

        let seen = Arc::new(Mutex::new(None));
        let watched = exception.clone();
        let out = seen.clone();
        let readable: Arc<dyn KernelObject> = handler.clone();
        readable.add_signal_callback(Box::new(move |s| {
            if s.contains(Signal::READABLE) {
                *out.lock() = Some(watched.current_channel_type());
            }
            false
        }));

        let _closed = exception.send_to(&e).unwrap();
        assert_eq!(
            *seen.lock(),
            Some(ExceptionChannelType::Thread),
            "the packet was readable before the exception knew whose it was",
        );
    }

    #[test]
    /// The other half: a handler that declines hands the exception back, so
    /// the next link in the chain does not inherit a kind it never had.
    fn a_handler_that_declines_does_not_leave_its_kind_behind() {
        let thread = a_thread();
        let exception = page_fault(&thread);
        let nobody_home = Exceptionate::new(ExceptionChannelType::Debugger);
        assert_eq!(exception.send_to(&nobody_home).err(), Some(ZxError::NEXT));
        assert_eq!(exception.current_channel_type(), ExceptionChannelType::None,);

        let (object, _closed) = ExceptionObject::create(exception, Rights::DEFAULT_JOB);
        assert_eq!(
            object.set_strategy(1).err(),
            Some(ZxError::BAD_STATE),
            "nobody is holding this exception, so nobody sets its strategy",
        );
    }

    #[test]
    /// The numbers are `zx_excp_type_t` and a debugger reads them off the
    /// wire, so they are fixed. `is_synth` is the bit that says whether the
    /// kernel made this one up, which is what decides that there is no
    /// register context to report and that nobody being home is not fatal.
    fn the_kernel_made_exceptions_are_the_ones_with_the_synth_bit() {
        let architectural = [
            (ExceptionType::General, 0x008),
            (ExceptionType::FatalPageFault, 0x108),
            (ExceptionType::UndefinedInstruction, 0x208),
            (ExceptionType::SoftwareBreakpoint, 0x308),
            (ExceptionType::HardwareBreakpoint, 0x408),
            (ExceptionType::UnalignedAccess, 0x508),
        ];
        let synthetic = [
            (ExceptionType::Synth, 0x8000),
            (ExceptionType::ThreadStarting, 0x8008),
            (ExceptionType::ThreadExiting, 0x8108),
            (ExceptionType::PolicyError, 0x8208),
            (ExceptionType::ProcessStarting, 0x8308),
        ];
        for (type_, number) in architectural {
            assert_eq!(type_ as u32, number, "{:?}", type_);
            assert!(!type_.is_synth(), "{:?}", type_);
        }
        for (type_, number) in synthetic {
            assert_eq!(type_ as u32, number, "{:?}", type_);
            assert!(type_.is_synth(), "{:?}", type_);
        }
    }
    /// A handler that spawns, reads one exception, optionally marks it
    /// handled, and records that it was reached at all.
    ///
    /// The flag is read only after the task has been joined, so what these
    /// tests assert does not depend on when the executor gets round to it.
    /// The test this idiom replaces asserted straight after `handle()`
    /// returned, and a handler that was wrongly reached had usually not run
    /// yet -- which is why sending the exception on after it was handled
    /// passed green.
    fn a_handler(
        exceptionate: &Arc<Exceptionate>,
        state: u32,
        reached: Arc<Mutex<bool>>,
    ) -> async_std::task::JoinHandle<()> {
        let channel = exceptionate
            .create_channel(Rights::DEFAULT_THREAD | Rights::DEFAULT_PROCESS)
            .unwrap();
        async_std::task::spawn(async move {
            let channel_object: Arc<dyn KernelObject> = channel.clone();
            channel_object
                .wait_signal(Signal::READABLE | Signal::PEER_CLOSED)
                .await;
            let data = match channel.read() {
                Ok(data) => data,
                // The exceptionate was shut down without ever sending: this
                // handler was never reached, which is what the flag says.
                Err(_) => return,
            };
            *reached.lock() = true;
            let exception = data.handles[0]
                .object
                .clone()
                .downcast_arc::<ExceptionObject>()
                .unwrap();
            // `TryNext` is the state an exception already carries, so a
            // handler that declines sets nothing.
            if state != 0 {
                exception.set_state(state).unwrap();
            }
        })
    }

    /// Once a handler says it handled the exception, the chain is over. The
    /// next link getting it anyway is a second debugger resuming a thread the
    /// first one already dealt with, and on the last link it is the process
    /// being killed for an exception somebody handled.
    ///
    /// `handled | first_only` is what ends the chain, and `handled` is the
    /// half that carries it for every ordinary fault, where `first_only` is
    /// false: with `&` in its place the chain ran to the end and every test
    /// stayed green.
    #[async_std::test]
    async fn a_handler_that_handles_the_exception_ends_the_chain() {
        let job = Job::root().create_child().unwrap();
        let proc = Process::create(&job, "proc").unwrap();
        let thread = Thread::create(&proc, "thread").unwrap();
        let exception = Exception::new(&thread, ExceptionType::Synth, None);

        // The chain is: process debugger, thread, process, job, ... The
        // debugger is left unbound, so the thread is the first link with
        // anyone listening, and it handles it.
        let thread_reached = Arc::new(Mutex::new(false));
        let after_reached = Arc::new(Mutex::new(false));
        let first = a_handler(&thread.exceptionate(), 1, thread_reached.clone());
        let second = a_handler(&proc.exceptionate(), 0, after_reached.clone());

        exception.handle().await;

        thread.exceptionate().shutdown();
        proc.exceptionate().shutdown();
        first.await;
        second.await;

        assert!(*thread_reached.lock(), "the thread handler never got it");
        assert!(
            !*after_reached.lock(),
            "the process handler got an exception the thread handler had already handled"
        );
    }

    /// An exception nobody handled kills the process -- if it came from the
    /// hardware, or is a policy error, which Zircon treats the same way. The
    /// other synthetic ones are the kernel telling a debugger something
    /// happened (a thread started, a thread exited), and nobody is obliged
    /// to listen.
    ///
    /// All three matter: with the guard dropped, a thread starting under no
    /// debugger kills the process it is starting in; with it reading only
    /// `is_synth`, a page fault nobody handles resumes and faults again, and
    /// a process that fills a channel with nobody reading is never killed,
    /// which is what `ChannelTest.ChannelFullException` waits for.
    #[async_std::test]
    async fn only_an_unhandled_hardware_fault_kills_the_process() {
        let full = a_thread();
        let full_proc = full.proc().clone();
        Exception::new_synth(&full, ExceptionType::PolicyError, 16, 0)
            .handle()
            .await;
        assert_eq!(
            full_proc.status(),
            Status::Exited(TASK_RETCODE_EXCEPTION_KILL),
            "a policy error nobody handled left the process running"
        );

        let quiet = a_thread();
        let quiet_proc = quiet.proc().clone();
        Exception::new(&quiet, ExceptionType::ThreadStarting, None)
            .handle()
            .await;
        // Not exited at all, rather than "not exited with one particular
        // code": a wrong kill with any other code passed the old check.
        assert!(
            !matches!(quiet_proc.status(), Status::Exited(_)),
            "a thread starting with no debugger listening killed its process: {:?}",
            quiet_proc.status()
        );

        let faulted = a_thread();
        let faulted_proc = faulted.proc().clone();
        page_fault(&faulted).handle().await;
        assert_eq!(
            faulted_proc.status(),
            Status::Exited(TASK_RETCODE_EXCEPTION_KILL),
            "a page fault nobody handled left the process running"
        );
    }

    /// `ZX_EXCEPTION_STATE_THREAD_EXIT` resolves the exception the other way:
    /// the thread ends rather than going back to the instruction that
    /// faulted, and the process it lives in carries on.
    ///
    /// Both halves of that are what `Property.RegisterFsNonuser` needs.
    /// Faulting on a `FS`-relative access to a kernel address is not
    /// resumable -- `Handled` would put the thread straight back on the same
    /// instruction -- and the test's own thread, which is in the same
    /// process, has to live to read the result.
    #[async_std::test]
    async fn the_thread_exit_state_ends_the_thread_and_not_the_process() {
        let thread = a_thread();
        // A thread in an exception is a started one: the exit the handler
        // asks for leaves it dying, with its body to die through.
        thread.mark_started_for_test();
        let proc = thread.proc().clone();

        let reached = Arc::new(Mutex::new(false));
        let after_reached = Arc::new(Mutex::new(false));
        let first = a_handler(&thread.exceptionate(), 2, reached.clone());
        let second = a_handler(&proc.exceptionate(), 0, after_reached.clone());

        page_fault(&thread).handle().await;

        thread.exceptionate().shutdown();
        proc.exceptionate().shutdown();
        first.await;
        second.await;

        assert!(*reached.lock(), "the thread handler never got it");
        assert!(
            !*after_reached.lock(),
            "a handler asked for the thread to exit and the exception went on anyway"
        );
        // Not exited at all, rather than "not exited with one particular
        // code": a wrong kill with any other code passed the old check.
        assert!(
            !matches!(proc.status(), Status::Exited(_)),
            "the thread was asked to exit and the whole process was killed: {:?}",
            proc.status()
        );
        assert_eq!(
            thread.state(),
            ThreadState::Dying,
            "the thread was asked to exit and stayed runnable"
        );
    }

    /// The kind of channel the exception is on is only true while it is out
    /// with a handler. `zx_exception_get_process` and
    /// `zx_exception_set_strategy` both answer from it, so a stale kind left
    /// behind after the handler let go says a thread-level handler is still
    /// holding an exception that has already moved on.
    ///
    /// There is a test for the kind not being left behind when a handler
    /// *declines*; the path where one actually takes it had none.
    #[async_std::test]
    async fn the_channel_kind_goes_back_to_none_once_the_handler_lets_go() {
        let job = Job::root().create_child().unwrap();
        let proc = Process::create(&job, "proc").unwrap();
        let thread = Thread::create(&proc, "thread").unwrap();
        let exception = Exception::new(&thread, ExceptionType::Synth, None);
        assert_eq!(exception.current_channel_type(), ExceptionChannelType::None);

        let reached = Arc::new(Mutex::new(false));
        let handler = a_handler(&thread.exceptionate(), 1, reached.clone());
        exception.handle().await;
        thread.exceptionate().shutdown();
        handler.await;

        assert!(*reached.lock(), "the handler never got it");
        assert_eq!(
            exception.current_channel_type(),
            ExceptionChannelType::None,
            "the exception still names the channel the handler has let go of"
        );
    }

    /// A process starting goes to one job debugger, the nearest one, and
    /// stops there whether or not it was handled. That is what `first_only`
    /// is for, and `ZX_EXCP_PROCESS_STARTING` is the only caller that passes
    /// it: every job above the first would otherwise be told about a process
    /// starting somewhere it does not debug.
    ///
    /// Nothing caught it because `first_only` only shows up when the first
    /// handler *declines*, and every other test here has the first handler
    /// take the exception.
    /// A user-raised exception is for whoever is debugging the job, and for
    /// nobody else. Sending it down the ordinary chain instead would hand a
    /// process- or thread-level handler an exception it never registered to
    /// see, and in Zircon those handlers can resume or discard a thread.
    #[async_std::test]
    async fn a_user_exception_goes_to_the_job_debugger_and_nowhere_else() {
        let job = Job::root().create_child().unwrap();
        let proc = Process::create(&job, "proc").unwrap();
        let thread = Thread::create(&proc, "thread").unwrap();

        let debugger = Arc::new(Mutex::new(false));
        let by_process = Arc::new(Mutex::new(false));
        let by_thread = Arc::new(Mutex::new(false));
        // None of the three handles it, so every one of them that is offered
        // the exception at all records that it was.
        let first = a_handler(&job.debug_exceptionate(), 0, debugger.clone());
        let second = a_handler(&proc.exceptionate(), 0, by_process.clone());
        let third = a_handler(&thread.exceptionate(), 0, by_thread.clone());

        Exception::new_synth(&thread, ExceptionType::User, 1, 2)
            .handle()
            .await;

        job.debug_exceptionate().shutdown();
        proc.exceptionate().shutdown();
        thread.exceptionate().shutdown();
        first.await;
        second.await;
        third.await;

        assert!(*debugger.lock(), "the job debugger never got it");
        assert!(!*by_process.lock(), "a process handler was offered it");
        assert!(!*by_thread.lock(), "a thread handler was offered it");
    }

    #[async_std::test]
    async fn only_the_nearest_job_debugger_hears_a_process_starting() {
        let parent_job = Job::root().create_child().unwrap();
        let job = parent_job.create_child().unwrap();
        let proc = Process::create(&job, "proc").unwrap();
        let thread = Thread::create(&proc, "thread").unwrap();
        let exception = Exception::new(&thread, ExceptionType::ProcessStarting, None);

        let near = Arc::new(Mutex::new(false));
        let far = Arc::new(Mutex::new(false));
        // The nearest debugger takes it and does NOT handle it, which is the
        // only way the difference shows.
        let first = a_handler(&job.debug_exceptionate(), 0, near.clone());
        let second = a_handler(&parent_job.debug_exceptionate(), 0, far.clone());

        exception.handle().await;

        job.debug_exceptionate().shutdown();
        parent_job.debug_exceptionate().shutdown();
        first.await;
        second.await;

        assert!(*near.lock(), "the nearest job debugger never got it");
        assert!(
            !*far.lock(),
            "a job above the first was told about a process starting under it"
        );
    }
}

/// The layout of the exception context, which only exists for the host
/// architecture: `ExceptionContextInner` is written out once per architecture
/// behind a `cfg_if`, so a mutant of the aarch64 or riscv64 form cannot be
/// measured from here and a test of it could not be validated. x86_64 is the
/// one this module pins.
#[cfg(all(test, target_arch = "x86_64"))]
mod exception_context_layout_tests {
    use super::*;
    use core::mem::{align_of, offset_of, size_of};

    /// `vector`, `err_code` and `cr2` are three `u64` in a row, so any two of
    /// them trade places without a word of complaint: a page fault would
    /// report the faulting address as the error code. The size test next door
    /// cannot see it, because it only checks that the report agrees with
    /// itself: `size_of::<ExceptionReportV1>()` against
    /// `size_of::<ExceptionHeader>() + size_of::<ExceptionContextInner>()`
    /// holds for any layout, since a field added to the inner struct changes
    /// both sides of it.
    #[test]
    fn the_x86_64_data_is_vector_then_error_code_then_cr2() {
        assert_eq!(size_of::<ExceptionContextInner>(), 24);
        assert_eq!(offset_of!(ExceptionContextInner, vector), 0);
        assert_eq!(offset_of!(ExceptionContextInner, err_code), 8);
        assert_eq!(offset_of!(ExceptionContextInner, cr2), 16);
    }

    /// The synthetic pair is what a policy exception carries, and the two are
    /// adjacent `u32`s: swapping them hands a debugger the data as the code,
    /// so the `ZX_EXCP_POLICY_CODE_` value it reads is whatever the kernel
    /// meant as the extra word.
    #[test]
    fn the_synthetic_code_comes_before_the_synthetic_data() {
        assert_eq!(size_of::<ExceptionContext>(), 32);
        assert_eq!(align_of::<ExceptionContext>(), 8);
        assert_eq!(offset_of!(ExceptionContext, arch), 0);
        assert_eq!(offset_of!(ExceptionContext, synth_code), 24);
        assert_eq!(offset_of!(ExceptionContext, synth_data), 28);
    }
}

/// The layout of the exception info: the twenty-four bytes a debugger reads
/// off the exception channel ahead of the report itself.
#[cfg(test)]
mod exception_info_layout_tests {
    use super::*;
    use core::mem::{align_of, offset_of, size_of};

    /// `pid` and `tid` are two `KoID` in a row, so they trade places without
    /// a word of complaint and a debugger attaches to the process whose koid
    /// is really the thread's. The size assertion next door cannot see it:
    /// twenty-four bytes is twenty-four bytes in whichever order they come.
    #[test]
    fn the_info_is_the_process_then_the_thread_then_the_type() {
        assert_eq!(size_of::<ExceptionInfo>(), 24);
        assert_eq!(align_of::<ExceptionInfo>(), 8);
        assert_eq!(offset_of!(ExceptionInfo, pid), 0);
        assert_eq!(offset_of!(ExceptionInfo, tid), 8);
        assert_eq!(offset_of!(ExceptionInfo, type_), 16);
        assert_eq!(offset_of!(ExceptionInfo, padding), 20);
    }

    /// What reaches the channel is `pack`'s `transmute_copy`, so the bytes are
    /// worth reading back rather than inferring from the offsets: this holds
    /// the little-endian width of each field as well as its place, pins the
    /// wire value of the type, and is the one assertion here that would notice
    /// the `repr(C)` going missing.
    #[test]
    fn pack_writes_the_fields_little_endian_in_that_order() {
        let info = ExceptionInfo {
            pid: 0x1122_3344_5566_7788,
            tid: 0x99aa_bbcc_ddee_ff00,
            type_: ExceptionType::FatalPageFault,
            padding: Default::default(),
        };
        assert_eq!(
            info.pack(),
            alloc::vec![
                0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, // pid
                0x00, 0xff, 0xee, 0xdd, 0xcc, 0xbb, 0xaa, 0x99, // tid
                0x08, 0x01, 0x00, 0x00, // ZX_EXCP_FATAL_PAGE_FAULT
                0x00, 0x00, 0x00, 0x00, // padding
            ],
        );
    }
}
