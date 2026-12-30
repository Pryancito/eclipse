//! Process file descriptor (`pidfd_open`).

use super::*;
use crate::sync::{Event, EventBus};
use alloc::sync::Arc;
use lock::Mutex;
use zircon_object::object::*;
use zircon_object::task::{Process, Status, Thread, ThreadState};

/// Linux `PIDFD_THREAD`: a pidfd of one thread rather than of its process.
///
/// The kernel spells it `O_EXCL`, so it is `1 << 7`, not 2. It stays in the
/// descriptor's flags, where `F_GETFL` shows it and `pidfd_send_signal` reads
/// it, as Linux keeps it in `f_flags`.
pub const PIDFD_THREAD: u32 = OpenFlags::EXCLUSIVE.bits() as u32;

/// `PIDFD_GET_INFO`, the one ioctl a pidfd answers: `_IOWR(0xff, 11, struct
/// pidfd_info)`, where the 72-byte struct makes the size field `0x48`.
///
/// It is an EXTENSIBLE ioctl: the size field is the caller's idea of the
/// struct, not part of the command's identity. Linux 6.18 checks
/// `extensible_ioctl_valid(cmd, PIDFD_GET_INFO, PIDFD_INFO_SIZE_VER0)` --
/// same direction, type and number, and a size of at least 64 -- and
/// `pidfd_info` answers with `copy_struct_to_user` for whatever size that
/// is. A size below 64 is `ENOTTY` (a 24-byte `0xc018ff0b` was when
/// measured there), as is any other command. Only `0xc048ff0b` used to be
/// accepted, so a caller built against the 6.13/6.14 headers, whose struct
/// was the 64-byte first version (`0xc040ff0b`), got `ENOTTY`; see
/// [`PidFd::ioctl`].
///
/// A `u32`, matched against `request as u32`: the Linux ioctl command is a
/// 32-bit `unsigned int`, and bit 31 is set here (direction `_IOC_READ |
/// _IOC_WRITE`). musl types `ioctl`'s request `int`, so the command
/// sign-extends to `0xffff_ffff_c048_ff0b` on the way in, while glibc's
/// `unsigned long` keeps it clean; Linux truncates to 32 bits and sees both
/// as the same command, so matching the low 32 bits is what lets a musl
/// caller reach this ioctl at all (the DRM dispatch in `sys_ioctl` masks the
/// same way for the same reason).
const PIDFD_GET_INFO: u32 = 0xc048_ff0b;

/// `PIDFD_INFO_SIZE_VER0`: the struct `PIDFD_GET_INFO` shipped with in 6.13,
/// up to `exit_code`. The smallest size the ioctl takes.
const PIDFD_INFO_SIZE_VER0: usize = 64;

/// `_IOC_SIZE`: bits 16-29 of an ioctl command.
fn ioc_size(cmd: u32) -> usize {
    ((cmd >> 16) & 0x3fff) as usize
}

/// `extensible_ioctl_valid(cmd, PIDFD_GET_INFO, PIDFD_INFO_SIZE_VER0)`:
/// direction (bits 30-31), type (8-15) and number (0-7) are those of
/// `PIDFD_GET_INFO`, and the size is at least the first version's.
fn is_pidfd_get_info(cmd: u32) -> bool {
    const NOT_SIZE: u32 = !(0x3fff << 16);
    cmd & NOT_SIZE == PIDFD_GET_INFO & NOT_SIZE && ioc_size(cmd) >= PIDFD_INFO_SIZE_VER0
}

/// The `mask` bits of `struct pidfd_info`, the groups of fields a reply
/// fills. `PIDFD_INFO_CGROUPID` (`1 << 2`) is never set: Eclipse has no
/// cgroups.
const PIDFD_INFO_PID: u64 = 1 << 0;
const PIDFD_INFO_CREDS: u64 = 1 << 1;
const PIDFD_INFO_EXIT: u64 = 1 << 3;
const PIDFD_INFO_COREDUMP: u64 = 1 << 4;
const PIDFD_INFO_SUPPORTED_MASK: u64 = 1 << 5;
const PIDFD_INFO_COREDUMP_SIGNAL: u64 = 1 << 6;
const PIDFD_INFO_COREDUMP_CODE: u64 = 1 << 7;
/// `PIDFD_INFO_SUPPORTED`, less the cgroup id.
const PIDFD_INFO_SUPPORTED: u64 = PIDFD_INFO_PID
    | PIDFD_INFO_CREDS
    | PIDFD_INFO_EXIT
    | PIDFD_INFO_COREDUMP
    | PIDFD_INFO_SUPPORTED_MASK
    | PIDFD_INFO_COREDUMP_SIGNAL
    | PIDFD_INFO_COREDUMP_CODE;
/// `offsetofend(coredump_signal)`, `offsetofend(coredump_pad)` and the
/// whole struct.
const PIDFD_INFO_SIZE_VER1: usize = 72;
const PIDFD_INFO_SIZE_VER2: usize = 80;
const PIDFD_INFO_SIZE_VER3: usize = 88;

/// Linux's `struct pidfd_info` (88 bytes), the layout `PIDFD_GET_INFO`
/// fills. `#[repr(C)]` so each field lands where userspace reads it.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct PidfdInfo {
    mask: u64,
    cgroupid: u64,
    pid: u32,
    tgid: u32,
    ppid: u32,
    ruid: u32,
    rgid: u32,
    euid: u32,
    egid: u32,
    suid: u32,
    sgid: u32,
    fsuid: u32,
    fsgid: u32,
    exit_code: i32,
    coredump_mask: u32,
    coredump_signal: u32,
    coredump_code: u32,
    coredump_pad: u32,
    supported_mask: u64,
}

/// Anonymous fd referring to a live or zombie process, or to one of its
/// threads (pollable on exit).
pub struct PidFd {
    base: KObjectBase,
    process: Arc<Process>,
    /// What a `PIDFD_THREAD` pidfd of a thread that is not its process's
    /// leader follows instead of the process: that thread, gone once it has
    /// exited, since nothing waits for it. A leader's is followed as its
    /// process is (`delay_group_leader`), so it has none here.
    thread: Option<Arc<Thread>>,
    open_flags: Mutex<OpenFlags>,
    eventbus: Arc<Mutex<EventBus>>,
    /// Whether the exit of what it follows is hooked to publish `READABLE`
    /// on `eventbus`: done once, by the first readiness subscription.
    exit_hooked: core::sync::atomic::AtomicBool,
}

impl_kobject!(PidFd);

impl PidFd {
    /// Create a pidfd for `process`. `open_flags` may include `O_NONBLOCK` /
    /// `O_CLOEXEC`, and `PIDFD_THREAD` for a pidfd of its leader.
    pub fn new(process: Arc<Process>, open_flags: OpenFlags) -> Arc<Self> {
        Self::of(process, None, open_flags)
    }

    /// A `PIDFD_THREAD` pidfd of `thread`, a thread of `process` that is not
    /// its leader.
    pub fn of_thread(
        process: Arc<Process>,
        thread: Arc<Thread>,
        open_flags: OpenFlags,
    ) -> Arc<Self> {
        let thread = (thread.id() != process.id()).then_some(thread);
        Self::of(process, thread, open_flags | OpenFlags::EXCLUSIVE)
    }

    fn of(process: Arc<Process>, thread: Option<Arc<Thread>>, open_flags: OpenFlags) -> Arc<Self> {
        let this = Self {
            base: KObjectBase::new(),
            process,
            thread,
            open_flags: Mutex::new(open_flags),
            eventbus: EventBus::new(),
            exit_hooked: core::sync::atomic::AtomicBool::new(false),
        };
        if this.exited() {
            this.eventbus.lock().set(Event::READABLE);
        }
        Arc::new(this)
    }

    /// Resolve a pidfd from the caller's fd table. Any other descriptor is
    /// `EBADF`, as `pidfd_pid()` answers.
    pub fn from_file_like(file: Arc<dyn FileLike>) -> LxResult<Arc<Self>> {
        file.downcast_arc::<Self>().map_err(|_| LxError::EBADF)
    }

    /// Target process.
    pub fn target(&self) -> &Arc<Process> {
        &self.process
    }

    /// The thread a `PIDFD_THREAD` pidfd of a thread that is not the leader
    /// follows.
    pub fn thread(&self) -> Option<&Arc<Thread>> {
        self.thread.as_ref()
    }

    /// Whether this is a `PIDFD_THREAD` pidfd, of the leader or of another
    /// thread: what it says by itself is the thread's, not the process's.
    pub fn is_thread(&self) -> bool {
        self.flags().contains(OpenFlags::EXCLUSIVE)
    }

    /// The pid this pidfd names: its thread's, or its process's.
    pub fn task_id(&self) -> KoID {
        self.thread.as_ref().map_or(self.process.id(), |t| t.id())
    }

    /// The task its pid names, while that runs: its thread, or its process's
    /// leader (`get_pid_task(pid, PIDTYPE_PID)`). `None` once that one has
    /// exited, even with other threads of the process still running.
    pub fn task(&self) -> Option<Arc<Thread>> {
        let thread = match &self.thread {
            Some(thread) => thread.clone(),
            None => self
                .process
                .get_child(self.process.id())
                .ok()?
                .downcast_arc::<Thread>()
                .ok()?,
        };
        (thread.state() != ThreadState::Dead).then_some(thread)
    }

    /// Have the exit of what it follows publish `READABLE` on the bus, so a
    /// readiness subscription wakes on it. Once per pidfd; the callback holds
    /// the bus weakly and is dropped by the object once it has fired (the
    /// object checks it at once too, so an exit already past fires now).
    fn hook_exit(&self) {
        use core::sync::atomic::Ordering;
        if self.exit_hooked.swap(true, Ordering::AcqRel) {
            return;
        }
        let bus = Arc::downgrade(&self.eventbus);
        // A Linux process is waited for from its handover, not its status.
        if self.thread.is_none() {
            use crate::process::ProcessExt;
            if let Some(lp) = self.process.try_linux() {
                if !lp.watch_exit_handover(bus) {
                    self.eventbus.lock().set(Event::READABLE);
                }
                return;
            }
        }
        let (obj, signal): (Arc<dyn KernelObject>, Signal) = match &self.thread {
            Some(thread) => (thread.clone(), Signal::THREAD_TERMINATED),
            None => (self.process.clone(), Signal::PROCESS_TERMINATED),
        };
        obj.add_signal_callback(alloc::boxed::Box::new(move |now| {
            if !now.contains(signal) {
                // Nobody left to tell: let the object drop the callback.
                return bus.strong_count() == 0;
            }
            if let Some(bus) = bus.upgrade() {
                bus.lock().set(Event::READABLE);
            }
            true
        }));
    }

    /// Whether what it follows has exited: its thread, or its whole
    /// process -- a zombie a `wait*` may collect (`pidfd_poll`'s
    /// `exit_state`), not merely a status that says `Exited`, which comes
    /// before its teardown has handed it over (`exit_handover`).
    pub(crate) fn exited(&self) -> bool {
        match &self.thread {
            Some(thread) => thread.state() == ThreadState::Dead,
            None => {
                use crate::process::ProcessExt;
                matches!(self.process.status(), Status::Exited(_))
                    && self
                        .process
                        .try_linux()
                        .is_none_or(|l| l.exit_handed_over())
            }
        }
    }

    /// Whether the pid it names is gone: a thread that is not a leader once
    /// it has exited, a process once it is reaped. `pidfd_poll` says
    /// `POLLHUP` from then on, and `fdinfo` says -1.
    pub fn gone(&self) -> bool {
        match &self.thread {
            Some(_) => self.exited(),
            None => {
                use crate::process::ProcessExt;
                self.process.try_linux().is_some_and(|l| l.is_reaped())
            }
        }
    }

    /// `PIDFD_GET_INFO` (`pidfd_info`): the pid/tgid/ppid the pidfd names,
    /// the target's credentials, and on request how it exited and whether
    /// it dumped core, written into the `struct pidfd_info` at `arg`.
    ///
    /// The caller's `mask` asks for the fields that are "only returned if
    /// requested": `PIDFD_INFO_EXIT` (there once the process is reaped,
    /// `pidfs_exit` running in `release_task`), `PIDFD_INFO_COREDUMP` (how
    /// it was or would be dumped) and `PIDFD_INFO_SUPPORTED_MASK`. A pid
    /// that is gone is `ESRCH`, unless the exit was asked for: then only
    /// that is reported. Bits for fields the caller's struct cannot hold are
    /// taken out of the reply's mask, and `copy_struct_to_user` writes the
    /// first `min(usize, 88)` bytes and zeroes the rest of a larger struct.
    fn get_info(&self, arg: usize, usize: usize) -> LxResult<usize> {
        use crate::process::ProcessExt;
        // `pidfd_info`: no struct at all is a bad argument (LTP
        // ioctl_pidfd05), not a fault.
        if arg == 0 {
            return Err(LxError::EINVAL);
        }
        let mask = kernel_hal::user::UserInPtr::<u64>::from(arg)
            .read()
            .map_err(|_| LxError::EFAULT)?;
        let linux = self.process.try_linux().ok_or(LxError::ESRCH)?;
        // The caller's PID namespace: a process with no number there is not
        // one it can be told about, live or reaped (`pid_in_current_pidns`,
        // `ESRCH` before 6.19; LTP ioctl_pidfd06). The numbers it gets are
        // the ones it would see (`task_pid_vnr`).
        let ns = crate::cgroup::current_process()
            .and_then(|p| p.try_linux().map(|l| l.pid_ns().clone()));
        let vnr = |koid: KoID| match &ns {
            Some(ns) => ns.number_of(koid),
            None => u32::try_from(koid).ok(),
        };
        if vnr(self.process.id()).is_none() {
            return Err(LxError::ESRCH);
        }
        let mut info = PidfdInfo::default();
        if mask & PIDFD_INFO_EXIT != 0 && self.thread.is_none() && linux.is_reaped() {
            if let Status::Exited(code) = self.process.status() {
                info.mask |= PIDFD_INFO_EXIT;
                info.exit_code = crate::process::wait_status_exited(code);
            }
        }
        let dumped = linux.core.dumped();
        if mask & PIDFD_INFO_COREDUMP != 0 {
            if let Some(d) = dumped {
                info.mask |=
                    PIDFD_INFO_COREDUMP | PIDFD_INFO_COREDUMP_SIGNAL | PIDFD_INFO_COREDUMP_CODE;
                info.coredump_mask = d.mask;
                info.coredump_signal = d.signal;
                info.coredump_code = d.code as u32;
            }
        }
        if self.gone() {
            if mask & PIDFD_INFO_EXIT == 0 {
                return Err(LxError::ESRCH);
            }
        } else {
            if mask & PIDFD_INFO_COREDUMP != 0 && info.coredump_mask == 0 {
                info.coredump_mask = crate::coredump::coredump_mask_of(linux.dumpable());
                info.mask |= PIDFD_INFO_COREDUMP;
            }
            let c = linux.credentials();
            info.ruid = c.ruid;
            info.rgid = c.rgid;
            info.euid = c.euid;
            info.egid = c.egid;
            info.suid = c.suid;
            info.sgid = c.sgid;
            info.fsuid = c.fsuid;
            info.fsgid = c.fsgid;
            info.ppid = linux.parent().and_then(|p| vnr(p.id())).unwrap_or(0);
            info.tgid = vnr(self.process.id()).unwrap_or(0);
            info.pid = vnr(self.task_id()).unwrap_or(0);
            info.mask |= PIDFD_INFO_PID | PIDFD_INFO_CREDS;
        }
        if mask & PIDFD_INFO_SUPPORTED_MASK != 0 {
            info.mask |= PIDFD_INFO_SUPPORTED_MASK;
            info.supported_mask = PIDFD_INFO_SUPPORTED;
        }
        if usize < PIDFD_INFO_SIZE_VER1 {
            info.mask &= !(PIDFD_INFO_COREDUMP | PIDFD_INFO_COREDUMP_SIGNAL);
        }
        if usize < PIDFD_INFO_SIZE_VER2 {
            info.mask &= !PIDFD_INFO_COREDUMP_CODE;
        }
        if usize < PIDFD_INFO_SIZE_VER3 {
            info.mask &= !PIDFD_INFO_SUPPORTED_MASK;
        }
        // SAFETY: `PidfdInfo` is `#[repr(C)]`, all `u32`/`u64`/`i32` with no
        // padding (88 bytes, 8-aligned), so its bytes are all initialised.
        let known = unsafe {
            core::slice::from_raw_parts(
                &info as *const PidfdInfo as *const u8,
                core::mem::size_of::<PidfdInfo>(),
            )
        };
        let mut reply = alloc::vec![0u8; usize];
        let n = usize.min(known.len());
        reply[..n].copy_from_slice(&known[..n]);
        kernel_hal::user::UserOutPtr::<u8>::from(arg)
            .write_array(&reply)
            .map_err(|_| LxError::EFAULT)?;
        Ok(0)
    }
}

#[async_trait]
impl FileLike for PidFd {
    fn flags(&self) -> OpenFlags {
        *self.open_flags.lock()
    }

    /// With `PIDFD_THREAD`, which is `O_EXCL` and stays in a pidfd's
    /// `f_flags` (`pidfs_alloc_file`): Linux 6.18 says 0o202 to `F_GETFL`.
    fn status_flags(&self) -> OpenFlags {
        let flags = self.flags();
        flags.status() | (flags & OpenFlags::EXCLUSIVE)
    }

    /// pidfs keeps the name pidfds had as anonymous inodes (`pidfs_dname`).
    fn link_name(&self) -> String {
        String::from("anon_inode:[pidfd]")
    }

    /// `pidfd_show_fdinfo`: the pid, a zombie's included, and -1 once a
    /// `wait` has reaped it and the pid names nothing.
    fn fdinfo(&self) -> String {
        let pid = if self.gone() {
            -1
        } else {
            self.task_id() as i64
        };
        alloc::format!("Pid:\t{pid}\nNSpid:\t{pid}\n")
    }

    fn set_flags(&self, f: OpenFlags) -> LxResult {
        // Same trap as eventfd/epoll before `take_settable`: copying only
        // NON_BLOCK/CLOEXEC made `fcntl(F_SETFL, O_ASYNC)` "succeed" while
        // `F_GETFL` never showed the bit.
        self.open_flags.lock().take_settable(f);
        Ok(())
    }

    async fn read(&self, _buf: &mut [u8]) -> LxResult<usize> {
        Err(LxError::EINVAL)
    }

    fn write(&self, _buf: &[u8]) -> LxResult<usize> {
        Err(LxError::EINVAL)
    }

    async fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> LxResult<usize> {
        // pidfd is not seekable; pread must be ESPIPE (write stays EINVAL).
        Err(LxError::ESPIPE)
    }

    fn write_at(&self, _offset: u64, _buf: &[u8]) -> LxResult<usize> {
        Err(LxError::EINVAL)
    }

    /// `pidfd_poll`: readable once what it follows has exited, and hung up
    /// too once its pid is gone, asked for or not.
    fn poll(&self, events: PollEvents) -> LxResult<PollStatus> {
        let exited = self.exited();
        Ok(PollStatus {
            read: exited && events.wants_read(),
            write: false,
            error: false,
            hangup: self.gone(),
        })
    }

    async fn async_poll(&self, events: PollEvents) -> LxResult<PollStatus> {
        if self.exited() {
            return self.poll(events);
        }
        if self.open_flags.lock().non_block() {
            return Ok(PollStatus::default());
        }
        match &self.thread {
            Some(thread) => {
                let thread: Arc<dyn KernelObject> = thread.clone();
                thread.wait_signal(Signal::THREAD_TERMINATED).await;
            }
            None => {
                let process: Arc<dyn KernelObject> = self.process.clone();
                process.wait_signal(Signal::PROCESS_TERMINATED).await;
                // Terminated, and its teardown about to hand it over.
                if !self.exited() {
                    self.hook_exit();
                    crate::sync::wait_for_event(self.eventbus.clone(), Event::READABLE).await?;
                }
            }
        }
        self.eventbus.lock().set(Event::READABLE);
        self.poll(events)
    }

    /// A readiness subscription on the bus, which the exit of the process
    /// (or thread) now publishes to (`hook_exit`). Without one, a pidfd in a
    /// `poll`/`epoll_wait` set -- systemd, a supervisor waiting on children
    /// -- kept the whole set on the 4 ms re-scan tick.
    fn subscribe_readiness(
        &self,
        events: PollEvents,
        waker: &core::task::Waker,
    ) -> Option<crate::sync::ReadinessSub> {
        self.hook_exit();
        let mask = super::poll_events_to_bus_mask(events);
        Some(crate::sync::subscribe_readiness_on(
            &self.eventbus,
            mask,
            waker,
        ))
    }

    /// A pidfd answers exactly one ioctl, `PIDFD_GET_INFO`, with a struct of
    /// any size from its first version up (see [`PIDFD_GET_INFO`]). Anything
    /// else — another request, or a struct smaller than 64 bytes — is unknown
    /// to a pidfd and is `ENOTTY`, as Linux answers it (`-ENOIOCTLCMD`, which
    /// the vfs turns into `-ENOTTY`).
    ///
    /// Matched on the low 32 bits (`request as u32`): the command is a 32-bit
    /// value that a musl caller sign-extends to 64 bits, so the full `request`
    /// would miss it (see [`PIDFD_GET_INFO`]).
    fn ioctl(&self, request: usize, arg1: usize, _arg2: usize, _arg3: usize) -> LxResult<usize> {
        let cmd = request as u32;
        if is_pidfd_get_info(cmd) {
            self.get_info(arg1, ioc_size(cmd))
        } else {
            Err(LxError::ENOTTY)
        }
    }
}

#[cfg(test)]
mod set_flags_tests {
    use super::*;
    use zircon_object::task::Job;

    #[test]
    fn set_flags_keeps_o_async_on_a_pidfd() {
        let proc = Process::create(&Job::root(), "pidfd-flags").unwrap();
        let fd = PidFd::new(proc, OpenFlags::empty());
        assert!(!fd.flags().contains(OpenFlags::ASYNC));
        let mut f = fd.flags();
        f.set(OpenFlags::ASYNC, true);
        f.set(OpenFlags::NON_BLOCK, true);
        fd.set_flags(f).unwrap();
        assert!(fd.flags().contains(OpenFlags::ASYNC));
        assert!(fd.flags().non_block());
    }

    /// The exit of the process wakes a readiness subscription on its pidfd,
    /// so a `poll`/`epoll_wait` set holding it sleeps on the event and not
    /// on the 4 ms re-scan tick. There was no subscription at all before.
    #[test]
    fn the_exit_of_the_process_wakes_a_readiness_subscription() {
        use core::sync::atomic::{AtomicUsize, Ordering};
        struct Count(AtomicUsize);
        impl alloc::task::Wake for Count {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let count = Arc::new(Count(AtomicUsize::new(0)));
        let waker = core::task::Waker::from(count.clone());
        let proc = Process::create(&Job::root(), "pidfd-sub").unwrap();
        let fd = PidFd::new(proc.clone(), OpenFlags::empty());
        let sub = fd.subscribe_readiness(PollEvents::IN, &waker);
        assert!(sub.is_some());
        assert_eq!(count.0.load(Ordering::SeqCst), 0);
        proc.exit(0);
        assert!(count.0.load(Ordering::SeqCst) > 0);
        assert!(fd.poll(PollEvents::IN).unwrap().read);
        drop(sub);
    }

    #[test]
    fn pread_is_espipe_and_pwrite_is_einval() {
        use async_std::task::block_on;
        let proc = Process::create(&Job::root(), "pidfd-seek").unwrap();
        let fd = PidFd::new(proc, OpenFlags::empty());
        let mut buf = [0u8; 8];
        assert_eq!(block_on(fd.read_at(0, &mut buf)), Err(LxError::ESPIPE));
        assert_eq!(fd.write_at(0, &[0u8; 8]), Err(LxError::EINVAL));
    }
}
