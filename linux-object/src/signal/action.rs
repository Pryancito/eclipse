use crate::signal::Signal;
use _core::convert::TryFrom;
use bitflags::*;

pub const SIG_ERR: usize = usize::MAX - 1;
pub const SIG_DFL: usize = 0;
pub const SIG_IGN: usize = 1;

/// Linux struct sigset_t
///
/// yet there's a bug because of mismatching bits: <https://sourceware.org/bugzilla/show_bug.cgi?id=25657>
/// just support 64bits size sigset
#[derive(Default, Clone, Copy, Debug)]
#[repr(C)]
pub struct Sigset(u64);

impl Sigset {
    pub fn new(val: u64) -> Self {
        Sigset(val)
    }
    pub fn empty() -> Self {
        Sigset(0)
    }
    pub fn val(&self) -> u64 {
        self.0
    }
    pub fn contains(&self, sig: Signal) -> bool {
        (self.0 & sig.as_bit()) != 0
    }
    pub fn insert(&mut self, sig: Signal) {
        self.0 |= sig.as_bit()
    }
    pub fn insert_set(&mut self, sigset: &Sigset) {
        self.0 |= sigset.0;
    }
    pub fn remove(&mut self, sig: Signal) {
        self.0 ^= self.0 & sig.as_bit();
    }
    pub fn remove_set(&mut self, sigset: &Sigset) {
        self.0 ^= self.0 & sigset.0;
    }
    pub fn mask_with(&self, mask: &Sigset) -> Sigset {
        Sigset(self.0 & (!mask.0))
    }
    pub fn find_first_signal(&self) -> Option<Signal> {
        let tz = self.0.trailing_zeros() as u8;
        if tz >= 64 {
            None
        } else {
            Some(Signal::try_from(tz + 1).unwrap())
        }
    }
    /// The part of this set a thread is allowed to block.
    ///
    /// `sigprocmask(2)`: "It is not possible to block SIGKILL or SIGSTOP.
    /// Attempts to do so are silently ignored." Linux enforces it by clearing
    /// those two bits from every set that arrives from userspace, and there
    /// are more doors than the field suggests:
    ///
    /// 1. `sigprocmask`, 2. `sigsuspend`, 3. `ppoll`/`pselect`'s temporary
    ///    mask, 4. `sigreturn`'s restored one -- the blocked set proper, and a
    ///    process through any of them can no longer be stopped;
    /// 5. a `sigaction`'s `sa_mask` ([`SignalAction::stored`]), which *becomes*
    ///    the blocked set on every delivery of that signal;
    /// 6. `rt_sigtimedwait`'s wait set, and
    /// 7. a `signalfd`'s accepted set (`SignalFd::accepted`) -- the two that
    ///    do not block a signal but **consume** it, which is worse: the bit
    ///    leaves the pending set and nobody delivers it at all.
    ///
    /// Two of the first four checked it here and two did not, which is why
    /// this is a method and not another pair of `remove` calls. The seventh
    /// door was open until somebody counted them.
    pub fn blockable(&self) -> Sigset {
        let mut out = *self;
        out.remove(Signal::SIGKILL);
        out.remove(Signal::SIGSTOP);
        out
    }

    pub fn is_empty(&self) -> bool {
        self.0 == 0
    }
    pub fn is_not_empty(&self) -> bool {
        self.0 != 0
    }
}

/// Linux struct sigaction
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct SignalAction {
    pub handler: usize, // this field may be an union
    pub flags: SignalActionFlags,
    pub restorer: usize,
    pub mask: Sigset,
}

impl SignalAction {
    /// What `do_sigaction` actually stores, which is not quite what userspace
    /// handed over: `sa_mask` loses the two signals nothing may block.
    ///
    /// This is the FIFTH door into that rule -- [`Sigset::blockable`] names
    /// the other four -- and the one with the longest reach, because a
    /// `sa_mask` is not a mask for one call: it becomes the thread's blocked
    /// set every single time the handler runs. It is also read back:
    /// `sigaction(sig, NULL, &old)` is how a program learns what it actually
    /// got, so the filtering has to happen on the way IN, not on each use.
    ///
    /// `sa_flags` is cut to the bits Linux knows (`do_sigaction`:
    /// `sa_flags &= UAPI_SA_FLAGS`), so a program that sets a flag and reads
    /// it back can tell whether the kernel supports it: that is what
    /// `SA_UNSUPPORTED` (0x400) exists for, and a kernel that kept every bit
    /// claimed to support all of them.
    pub fn stored(mut self) -> Self {
        self.mask = self.mask.blockable();
        self.flags = SignalActionFlags::from_bits_truncate(self.flags.bits());
        self
    }

    /// The set of signals blocked while this action's handler runs
    /// (`signal_delivered`, `kernel/signal.c`): what the thread already had
    /// blocked, plus the `sa_mask` the action asked for, plus the signal
    /// itself unless `SA_NODEFER` said not to.
    ///
    /// `sa_mask` is the whole reason a handler can touch data the signal also
    /// touches: it names the signals that must be held off for the duration.
    /// It arrived from userspace, was stored, and was read by nobody.
    pub fn handler_mask(&self, blocked: Sigset, signal: Signal) -> Sigset {
        let mut out = blocked;
        out.insert_set(&self.mask);
        if !self.flags.contains(SignalActionFlags::NODEFER) {
            out.insert(signal);
        }
        out.blockable()
    }

    /// Whether arranging this delivery puts the disposition back to `SIG_DFL`
    /// first.
    ///
    /// `SA_RESETHAND` (`SA_ONESHOT`) is how a one-shot handler is asked for,
    /// and the reset happens BEFORE the handler runs, not after it returns --
    /// so a handler that wants to stay installed re-installs itself, and one
    /// that does not is gone by the time a second signal arrives. Unread, the
    /// handler stayed installed for good.
    pub fn resets_to_default(&self) -> bool {
        self.flags.contains(SignalActionFlags::RESETHAND)
    }

    /// Whether a syscall this action's signal cut short is made again when
    /// the handler returns (`SA_RESTART`), for the syscalls Linux restarts at
    /// all: `linux_syscall::restarts_after_handler` says which.
    pub fn restarts_syscalls(&self) -> bool {
        self.flags.contains(SignalActionFlags::RESTART)
    }
}

/// The `_sifields` union of `siginfo_t`.
///
/// `align(8)` is the layout: the union holds a pointer (`si_addr`), so in the
/// kernel's `struct siginfo` and in glibc's `siginfo_t` it starts at byte 16
/// on a 64-bit machine, after `si_signo`, `si_errno`, `si_code` and four
/// bytes of padding, and the whole thing is 128 bytes. As a plain byte array
/// it started at byte 12: every field the kernel wrote landed four bytes
/// before where userspace reads it, so `waitid` handed back the child's uid
/// as `si_pid` and its status as `si_uid`.
#[repr(C, align(8))]
#[derive(Copy, Clone, Eq, PartialEq)]
pub struct SiginfoFields {
    pad: [u8; Self::PAD_SIZE],
}

impl SiginfoFields {
    /// 128 bytes in all, minus the three `int`s and the padding that brings
    /// the union to pointer alignment.
    pub(crate) const PAD_SIZE: usize = 128 - 2 * core::mem::size_of::<usize>();

    /// The union's bytes exactly as given.
    ///
    /// The one caller is [`super::siginfo32::SigInfo::from_i386_bytes`],
    /// which has already widened each member of the live layout and so holds
    /// the native bytes; it cannot use the `write_*` helpers above, because
    /// which of them applies is what `siginfo_layout` decides and the answer
    /// is a table, not a branch per call site.
    pub(crate) fn from_raw(pad: [u8; Self::PAD_SIZE]) -> Self {
        SiginfoFields { pad }
    }
}

impl Default for SiginfoFields {
    fn default() -> Self {
        SiginfoFields {
            pad: [0; Self::PAD_SIZE],
        }
    }
}

impl SiginfoFields {
    /// `_kill`: `si_pid` and `si_uid` of the sender, which is what a
    /// `kill(2)`, `tkill(2)` or `sigqueue(3)` leaves for the handler.
    fn write_kill(&mut self, pid: i32, uid: u32) {
        self.pad[..4].copy_from_slice(&pid.to_ne_bytes());
        self.pad[4..8].copy_from_slice(&uid.to_ne_bytes());
    }

    /// `_rt`: `si_pid`, `si_uid` and `si_value`, what `sigqueue(3)` fills
    /// in (`si_value` follows the two `int`s, at byte 8 of the union).
    fn write_rt(&mut self, pid: i32, uid: u32, value: usize) {
        self.write_kill(pid, uid);
        self.pad[8..8 + core::mem::size_of::<usize>()].copy_from_slice(&value.to_ne_bytes());
    }

    /// `_sigpoll`: `si_band`, a `long`, and `si_fd` after it, what
    /// `send_sigio_to_task` fills in for an `F_SETSIG` signal.
    fn write_sigpoll(&mut self, band: isize, fd: i32) {
        let long = core::mem::size_of::<isize>();
        self.pad[..long].copy_from_slice(&band.to_ne_bytes());
        self.pad[long..long + 4].copy_from_slice(&fd.to_ne_bytes());
    }

    /// `_sigfault`: `si_addr`, the address the fault was at.
    fn write_fault(&mut self, addr: usize) {
        self.pad[..core::mem::size_of::<usize>()].copy_from_slice(&addr.to_ne_bytes());
    }

    /// `_sigsys`: `si_call_addr`, `si_syscall` and `si_arch`.
    fn write_sigsys(&mut self, call_addr: usize, nr: i32, arch: u32) {
        let ptr = core::mem::size_of::<usize>();
        self.pad[..ptr].copy_from_slice(&call_addr.to_ne_bytes());
        self.pad[ptr..ptr + 4].copy_from_slice(&nr.to_ne_bytes());
        self.pad[ptr + 4..ptr + 8].copy_from_slice(&arch.to_ne_bytes());
    }

    /// `si_addr` back out again. Only meaningful on fields [`write_fault`]
    /// wrote; on anything else these are the bytes of another member of the
    /// union, which is why the only caller is [`SigInfo::fault_addr`].
    fn read_fault(&self) -> usize {
        let mut bytes = [0u8; core::mem::size_of::<usize>()];
        bytes.copy_from_slice(&self.pad[..core::mem::size_of::<usize>()]);
        usize::from_ne_bytes(bytes)
    }

    /// `_sigchld`: `si_pid`, `si_uid` (the child's REAL uid, `task_uid`),
    /// `si_status`.
    fn write_sigchld(&mut self, pid: i32, uid: u32, status: i32) {
        #[repr(C)]
        struct Fields {
            pid: i32,
            uid: u32,
            status: i32,
        }
        let fields = Fields { pid, uid, status };
        let bytes = unsafe {
            core::slice::from_raw_parts(
                &fields as *const Fields as *const u8,
                core::mem::size_of::<Fields>(),
            )
        };
        self.pad[..bytes.len()].copy_from_slice(bytes);
    }
}

#[repr(C)]
#[derive(Copy, Clone, Eq, PartialEq)]
pub struct SigInfo {
    pub signo: i32,
    pub errno: i32,
    pub code: SignalCode,
    /// The four bytes between `si_code` and the union, named rather than left
    /// to the compiler.
    ///
    /// `SiginfoFields` is `align(8)`, so `repr(C)` puts four bytes of padding
    /// here, and padding is not initialised by a struct literal -- not even
    /// one that writes every named field. [`SigInfo::as_bytes`] then reads
    /// the whole struct as bytes and hands all 128 of them to userspace, so
    /// those four were four bytes of **whatever the kernel stack happened to
    /// hold**, copied into the caller's `siginfo_t` at the offset where the
    /// real `siginfo_t` keeps its own padding. Reading uninitialised memory
    /// is also undefined behaviour, which is why
    /// `nothing_found_zeroes_infop_and_leaves_rusage_alone` passed on a
    /// quiet machine and failed on a busy one: the assertion that a
    /// `SigInfo::default()` is all zeroes was reading the stack.
    ///
    /// Naming the field is what fixes it: every constructor here builds on
    /// `..Self::default()`, so one zero in one place covers all of them, and
    /// the layout does not change (`size_of::<SigInfo>()` is still 128).
    _pad: u32,
    pub field: SiginfoFields,
}

impl Default for SigInfo {
    fn default() -> Self {
        Self {
            signo: 0,
            errno: 0,
            code: SignalCode::USER,
            _pad: 0,
            field: Default::default(),
        }
    }
}

impl SigInfo {
    /// `siginfo_t` for a child state change, from the `wait` status word.
    ///
    /// `waitid(2)` promises `si_code` and `si_status` as two SEPARATE
    /// answers -- WHAT happened and the number that goes with it -- which is
    /// the whole reason it exists next to `wait4`. Both used to be built as
    /// "exited with `status >> 8`", so every child was `CLD_EXITED` however
    /// it had finished, and the number was the second byte of a word that,
    /// for a killed child, does not keep anything there.
    pub fn child_state_change(pid: i32, uid: u32, status: i32) -> Self {
        let (code, si_status) = child_si_code_and_status(status);
        let mut info = SigInfo {
            signo: Signal::SIGCHLD as i32,
            errno: 0,
            code,
            ..Self::default()
        };
        info.field.write_sigchld(pid, uid, si_status);
        info
    }

    /// `siginfo_t` for a signal one process sent another: `si_pid` and
    /// `si_uid` are the SENDER's (`kill(2)` leaves its real uid there), and
    /// `code` says how it was sent (`SI_USER` for `kill`, `SI_TKILL` for
    /// `tkill`/`tgkill`, `SI_QUEUE` for `sigqueue`).
    pub fn from_user(signal: Signal, pid: i32, uid: u32, code: SignalCode) -> Self {
        let mut info = SigInfo {
            signo: signal as i32,
            errno: 0,
            code,
            ..Self::default()
        };
        info.field.write_kill(pid, uid);
        info
    }

    /// The pid of the process that sent it, when a process did
    /// (`kill`, `tkill`, `sigqueue`: `si_code` of `SI_USER`, `SI_TKILL`
    /// or `SI_QUEUE`, which leave `si_pid`); none for what the kernel
    /// raised itself.
    pub fn sender(&self) -> Option<i32> {
        let from_user = [SignalCode::USER, SignalCode::TKILL, SignalCode::QUEUE];
        if !from_user.contains(&self.code) {
            return None;
        }
        let mut pid = [0; 4];
        pid.copy_from_slice(&self.field.pad[..4]);
        // The kernel's own, sent as if by nobody, say pid 0.
        Some(i32::from_ne_bytes(pid)).filter(|pid| *pid > 0)
    }

    /// The `siginfo_t` glibc's `sigqueue(3)` hands to `rt_sigqueueinfo(2)`:
    /// `SI_QUEUE`, the sender's pid and real uid, and the `sigval` that is
    /// the whole point of the call.
    pub fn queued(signal: Signal, pid: i32, uid: u32, value: usize) -> Self {
        let mut info = SigInfo {
            signo: signal as i32,
            errno: 0,
            code: SignalCode::QUEUE,
            ..Self::default()
        };
        info.field.write_rt(pid, uid, value);
        info
    }

    /// The `siginfo_t` of an expired POSIX timer (`timer_create(2)`):
    /// `SI_TIMER`, then `si_timerid`, `si_overrun` and the `sigev_value` the
    /// timer was created with (`_timer` shares the union's layout with
    /// `_rt`: two `int`s, then the `sigval`). glibc's `SIGEV_THREAD` helper
    /// only acts on a signal whose code is `SI_TIMER` and whose `si_ptr` is
    /// the timer it registered.
    pub fn timer(signal: Signal, timerid: i32, overrun: i32, value: usize) -> Self {
        let mut info = SigInfo {
            signo: signal as i32,
            errno: 0,
            code: SignalCode::TIMER,
            ..Self::default()
        };
        info.field.write_rt(timerid, overrun as u32, value);
        info
    }

    /// The `siginfo_t` of a signal an `O_ASYNC` file sends its owner in place
    /// of `SIGIO` (`F_SETSIG`, `send_sigio_to_task` in `fs/fcntl.c`): one of
    /// the `POLL_*` codes for what happened, the `poll` bits it stands for in
    /// `si_band`, and the descriptor in `si_fd`. `si_errno` is 0 and there is
    /// no sender, as in Linux.
    pub fn sigpoll(signal: Signal, code: SignalCode, band: isize, fd: i32) -> Self {
        let mut info = SigInfo {
            signo: signal as i32,
            errno: 0,
            code,
            ..Self::default()
        };
        info.field.write_sigpoll(band, fd);
        info
    }

    /// The timer an `SI_TIMER` signal is an expiry of (`si_timerid`), and
    /// `None` for any other signal.
    pub fn timer_id(&self) -> Option<i32> {
        let p = &self.field.pad;
        (self.code == SignalCode::TIMER).then(|| i32::from_ne_bytes([p[0], p[1], p[2], p[3]]))
    }

    /// `si_overrun` of an `SI_TIMER` signal: the expiries it stands for
    /// besides its own.
    pub fn timer_overrun(&self) -> u32 {
        let p = &self.field.pad;
        u32::from_ne_bytes([p[4], p[5], p[6], p[7]])
    }

    /// Make the `si_overrun` of an `SI_TIMER` signal `overrun`.
    pub fn set_timer_overrun(&mut self, overrun: u32) {
        self.field.pad[4..8].copy_from_slice(&overrun.to_ne_bytes());
    }

    /// The `siginfo_t` of a signal the kernel itself sends with no sender
    /// behind it (`SEND_SIG_PRIV`): `SI_KERNEL`, pid and uid 0. What an
    /// interval timer's `SIGALRM` (`it_real_fn`) carries.
    pub fn from_kernel(signal: Signal) -> Self {
        SigInfo {
            signo: signal as i32,
            errno: 0,
            code: SignalCode::KERNEL,
            ..Self::default()
        }
    }

    /// `siginfo_t` for a fault the CPU raised (`force_sig_fault`): `code`
    /// says which kind (`SEGV_MAPERR`, `SEGV_ACCERR`, `BUS_ADRALN`,
    /// `ILL_ILLOPC`, `FPE_INTDIV`) and `addr` is `si_addr`, the address it
    /// happened at. A wasm engine or a garbage collector that traps on a
    /// guard page reads `si_addr` to know whether the fault was its own.
    pub fn fault(signal: Signal, code: SignalCode, addr: usize) -> Self {
        let mut info = SigInfo {
            signo: signal as i32,
            errno: 0,
            code,
            ..Self::default()
        };
        info.field.write_fault(addr);
        info
    }

    /// The `SIGSYS` of a system call a seccomp filter trapped
    /// (`force_sig_seccomp`): `SYS_SECCOMP`, the filter's 16 bits in
    /// `si_errno`, and in `_sigsys` the address past the call
    /// (`si_call_addr`), its number (`si_syscall`) and whose table that is
    /// from (`si_arch`). A handler that makes the call some other way reads
    /// all three.
    pub fn seccomp(data: u16, call_addr: usize, nr: i32, arch: u32) -> Self {
        let mut info = SigInfo {
            signo: Signal::SIGSYS as i32,
            errno: data as i32,
            code: SignalCode::SYS_SECCOMP,
            ..Self::default()
        };
        info.field.write_sigsys(call_addr, nr, arch);
        info
    }

    /// The `SIGSYS` of a system call Syscall User Dispatch sent back
    /// (`trigger_sigsys`): `SYS_USER_DISPATCH`, `si_errno` 0, and the same
    /// `_sigsys` as [`Self::seccomp`]'s.
    pub fn user_dispatch(call_addr: usize, nr: i32, arch: u32) -> Self {
        let mut info = Self::seccomp(0, call_addr, nr, arch);
        info.code = SignalCode::SYS_USER_DISPATCH;
        info
    }

    /// The address a fault signal carries (`si_addr`), for the kernel's own
    /// report of a process it is about to kill.
    ///
    /// It is the one thing that says WHERE, and the signal that reaches
    /// userspace is no use when there is no userspace left to read it: a
    /// process with no handler is terminated by the kernel and the `siginfo`
    /// is never written anywhere. Only call it on a `SigInfo` built by
    /// [`SigInfo::fault`] -- the fields are a union.
    pub fn fault_addr(&self) -> usize {
        self.field.read_fault()
    }

    /// What a signal sent with no information carries: its number, and
    /// `SI_USER` from nobody (`SEND_SIG_NOINFO`).
    pub fn bare(signal: Signal) -> Self {
        SigInfo {
            signo: signal as i32,
            ..Self::default()
        }
    }

    /// The bytes of this `siginfo_t` as userspace will read them.
    /// A `siginfo_t` from its three leading `int`s and the raw bytes of the
    /// union.
    ///
    /// For [`super::siginfo32::SigInfo::from_i386_bytes`], which is the only
    /// place that has a whole union in hand rather than the arguments of one
    /// of its members. Going through here rather than a struct literal is
    /// what keeps `_pad` zero: see the field's own note on why those four
    /// bytes used to be whatever the kernel stack held.
    pub(crate) fn from_parts(
        signo: i32,
        errno: i32,
        code: SignalCode,
        field: SiginfoFields,
    ) -> Self {
        Self {
            signo,
            errno,
            code,
            _pad: 0,
            field,
        }
    }

    pub fn as_bytes(&self) -> &[u8] {
        // SAFETY: `SigInfo` is `repr(C)` and has no implicit padding -- the
        // four bytes before the union are the named `_pad` field, which
        // `Default` zeroes and every constructor inherits -- so every byte
        // read here has been written. It is read only.
        unsafe {
            core::slice::from_raw_parts(
                self as *const Self as *const u8,
                core::mem::size_of::<Self>(),
            )
        }
    }
}

/// Take a `wait(2)` status word apart into the two things `waitid(2)`
/// reports separately: `si_code`, which says HOW the child's state changed,
/// and `si_status`, the number that goes with THAT answer.
///
/// The four shapes are read apart exactly as `sys/wait.h` reads them, and in
/// its order. `0xffff` is the continued marker and its low SEVEN bits are
/// `0x7f` -- which is where `WIFSIGNALED` looks -- so a continue asked about
/// last would come back as a child killed by signal 127.
pub fn child_si_code_and_status(status: i32) -> (SignalCode, i32) {
    const CONTINUED: i32 = 0xffff;
    if status == CONTINUED {
        // `WIFCONTINUED` carries no number of its own; Linux reports the
        // signal that did it, which is the only one that can.
        return (SignalCode::CLD_CONTINUED, Signal::SIGCONT as i32);
    }
    if status & 0xff == 0x7f {
        // `WIFSTOPPED` / `WSTOPSIG`.
        return (SignalCode::CLD_STOPPED, (status >> 8) & 0xff);
    }
    match status & 0x7f {
        // `WIFEXITED` / `WEXITSTATUS`.
        0 => (SignalCode::CLD_EXITED, (status >> 8) & 0xff),
        // `WIFSIGNALED` / `WTERMSIG`. The status word keeps NOTHING in its
        // second byte here, which is why reporting `status >> 8` for every
        // child made a killed one look like `exit(0)` -- a success.
        sig => (SignalCode::CLD_KILLED, sig),
    }
}

/// `si_code`: why the signal was sent.
///
/// A plain number and not an enum, because the uAPI reuses the positive
/// values per signal: `SEGV_MAPERR`, `BUS_ADRALN`, `ILL_ILLOPC`, `FPE_INTDIV`
/// and `CLD_EXITED` are all `1`. The negative ones (`SI_USER` and below) are
/// shared by every signal.
#[repr(transparent)]
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub struct SignalCode(pub i32);

#[allow(non_upper_case_globals)]
impl SignalCode {
    pub const ASYNCNL: SignalCode = SignalCode(-60);
    pub const TKILL: SignalCode = SignalCode(-6);
    pub const SIGIO: SignalCode = SignalCode(-5);
    pub const ASYNCIO: SignalCode = SignalCode(-4);
    pub const MESGQ: SignalCode = SignalCode(-3);
    pub const TIMER: SignalCode = SignalCode(-2);
    pub const QUEUE: SignalCode = SignalCode(-1);
    /// from user
    pub const USER: SignalCode = SignalCode(0);
    /// from kernel
    pub const KERNEL: SignalCode = SignalCode(128);
    /// `SIGSYS`: a seccomp filter trapped a system call.
    pub const SYS_SECCOMP: SignalCode = SignalCode(1);
    /// `SIGSYS`: a system call Syscall User Dispatch sent back to the
    /// thread ([`crate::sud`]).
    pub const SYS_USER_DISPATCH: SignalCode = SignalCode(2);
    /// `SIGIO`/`SIGPOLL`, or an `F_SETSIG` signal: data to read.
    pub const POLL_IN: SignalCode = SignalCode(1);
    /// ... room to write.
    pub const POLL_OUT: SignalCode = SignalCode(2);
    /// ... an input message.
    pub const POLL_MSG: SignalCode = SignalCode(3);
    /// ... an I/O error.
    pub const POLL_ERR: SignalCode = SignalCode(4);
    /// ... high-priority input.
    pub const POLL_PRI: SignalCode = SignalCode(5);
    /// ... the device was disconnected.
    pub const POLL_HUP: SignalCode = SignalCode(6);
    /// `SIGCHLD`: child called `_exit`
    pub const CLD_EXITED: SignalCode = SignalCode(1);
    /// `SIGCHLD`: child killed by a signal.
    pub const CLD_KILLED: SignalCode = SignalCode(2);
    /// `SIGCHLD`: child killed by a signal AND dumped core. Never produced
    /// here -- this kernel writes no cores -- but named so the numbering is
    /// the uAPI's and not a count of what happens to be implemented.
    pub const CLD_DUMPED: SignalCode = SignalCode(3);
    /// `SIGCHLD`: traced child has trapped.
    pub const CLD_TRAPPED: SignalCode = SignalCode(4);
    /// `SIGCHLD`: child has stopped.
    pub const CLD_STOPPED: SignalCode = SignalCode(5);
    /// `SIGCHLD`: stopped child has continued.
    pub const CLD_CONTINUED: SignalCode = SignalCode(6);
    /// `SIGSEGV`: address not mapped to object.
    pub const SEGV_MAPERR: SignalCode = SignalCode(1);
    /// `SIGSEGV`: invalid permissions for mapped object.
    pub const SEGV_ACCERR: SignalCode = SignalCode(2);
    /// `SIGBUS`: invalid address alignment.
    pub const BUS_ADRALN: SignalCode = SignalCode(1);
    /// `SIGBUS`: nonexistent physical address -- a page of a mapping past
    /// the end of the object behind it (a file truncated under its mapping).
    pub const BUS_ADRERR: SignalCode = SignalCode(2);
    /// `SIGILL`: illegal opcode.
    pub const ILL_ILLOPC: SignalCode = SignalCode(1);
    /// `SIGFPE`: integer divide by zero.
    pub const FPE_INTDIV: SignalCode = SignalCode(1);
    /// `SIGTRAP`: process breakpoint.
    pub const TRAP_BRKPT: SignalCode = SignalCode(1);

    /// Whether this code says a PROCESS sent the signal (`SI_FROMUSER`):
    /// `si_pid`/`si_uid` are then the sender's.
    pub fn from_a_process(self) -> bool {
        self.0 <= 0
    }
}

bitflags! {
    #[derive(Default)]
    pub struct SignalActionFlags : usize {
        const NOCLDSTOP = 1;
        const NOCLDWAIT = 2;
        const SIGINFO = 4;
        const ONSTACK = 0x08000000;
        const RESTART = 0x10000000;
        const NODEFER = 0x40000000;
        const RESETHAND = 0x80000000;
        const RESTORER = 0x04000000;
    }
}

#[cfg(test)]
mod sigset_tests {
    //! `Sigset` is the bitmap every signal in the system passes through: the
    //! pending set of a thread, the blocked mask, the mask a `sigaction`
    //! installs, and the set `signalfd` accepts are all this type. Its bit
    //! numbering is the one userspace uses, so an off-by-one here does not
    //! fail loudly -- it delivers the wrong signal.

    use super::*;
    use crate::signal::Signal;

    #[test]
    fn a_signal_owns_the_bit_one_below_its_number() {
        // `sigset_t` bit 0 is signal 1. Userspace builds masks with
        // `sigaddset`, which does `1 << (sig - 1)`, and hands the raw word to
        // the kernel: get this wrong by one and `sigprocmask({SIGINT})` blocks
        // SIGQUIT instead, which is the kind of bug that looks like a flaky
        // Ctrl-C.
        assert_eq!(Signal::SIGHUP.as_bit(), 1 << 0);
        assert_eq!(Signal::SIGINT.as_bit(), 1 << 1);
        assert_eq!(Signal::SIGKILL.as_bit(), 1 << 8);
        assert_eq!(Signal::SIGSTOP.as_bit(), 1 << 18);
        assert_eq!(Signal::SIGRT64.as_bit(), 1 << 63);
    }

    #[test]
    fn insert_contains_and_remove_agree_for_every_signal() {
        for n in 1..=64u8 {
            let sig = Signal::try_from(n).unwrap();
            let mut set = Sigset::empty();
            assert!(!set.contains(sig), "{:?} was in an empty set", sig);
            set.insert(sig);
            assert!(set.contains(sig), "{:?} did not go in", sig);
            // And nothing else went in with it.
            for m in 1..=64u8 {
                if m != n {
                    let other = Signal::try_from(m).unwrap();
                    assert!(
                        !set.contains(other),
                        "inserting {:?} also set {:?}",
                        sig,
                        other
                    );
                }
            }
            set.remove(sig);
            assert!(set.is_empty(), "removing {:?} left something behind", sig);
        }
    }

    #[test]
    fn removing_a_signal_that_is_not_there_changes_nothing() {
        // `remove` is `^= self & bit`, which is only equal to a clear because
        // of that `& self`. Written as a plain `^=` it would SET the bit of a
        // signal that was not pending -- inventing a signal out of an attempt
        // to drop one.
        let mut set = Sigset::empty();
        set.insert(Signal::SIGTERM);
        set.remove(Signal::SIGINT);
        assert!(set.contains(Signal::SIGTERM));
        assert!(!set.contains(Signal::SIGINT));
        assert_eq!(set.val(), Signal::SIGTERM.as_bit());
    }

    #[test]
    fn the_first_signal_is_the_lowest_numbered_one() {
        // Delivery order. Linux hands out the lowest-numbered pending signal
        // first, and the code leans on it: SIGKILL (9) must win over a pending
        // SIGWINCH (28) rather than queue behind it.
        let mut set = Sigset::empty();
        set.insert(Signal::SIGWINCH);
        set.insert(Signal::SIGKILL);
        set.insert(Signal::SIGTERM);
        assert_eq!(set.find_first_signal(), Some(Signal::SIGKILL));
        set.remove(Signal::SIGKILL);
        assert_eq!(set.find_first_signal(), Some(Signal::SIGTERM));
        set.remove(Signal::SIGTERM);
        assert_eq!(set.find_first_signal(), Some(Signal::SIGWINCH));
    }

    #[test]
    fn an_empty_set_has_no_first_signal() {
        // `trailing_zeros()` of zero is 64, one past the last signal. Reading
        // that as a signal number would hand out `Signal::try_from(65)`, which
        // panics -- a kernel panic on the ordinary "nothing is pending" path.
        assert_eq!(Sigset::empty().find_first_signal(), None);
        assert!(Sigset::empty().is_empty());
        assert!(!Sigset::empty().is_not_empty());
    }

    #[test]
    fn the_highest_signal_is_still_found() {
        let mut set = Sigset::empty();
        set.insert(Signal::SIGRT64);
        assert_eq!(set.find_first_signal(), Some(Signal::SIGRT64));
        assert!(set.is_not_empty());
    }

    #[test]
    fn masking_leaves_what_is_deliverable() {
        // `mask_with` is "pending AND NOT blocked" -- the whole of delivery
        // gating. Inverted, every blocked signal is delivered and every
        // unblocked one is dropped.
        let mut pending = Sigset::empty();
        pending.insert(Signal::SIGINT);
        pending.insert(Signal::SIGTERM);
        let mut blocked = Sigset::empty();
        blocked.insert(Signal::SIGINT);

        let deliverable = pending.mask_with(&blocked);
        assert!(
            deliverable.contains(Signal::SIGTERM),
            "SIGTERM was not blocked"
        );
        assert!(!deliverable.contains(Signal::SIGINT), "SIGINT was blocked");
        // And the pending set itself is untouched: a blocked signal stays
        // pending until it is unblocked.
        assert!(pending.contains(Signal::SIGINT));
    }

    #[test]
    fn set_operations_are_unions_and_differences() {
        let mut a = Sigset::empty();
        a.insert(Signal::SIGINT);
        let mut b = Sigset::empty();
        b.insert(Signal::SIGTERM);
        b.insert(Signal::SIGINT);

        let mut union = a;
        union.insert_set(&b);
        assert!(union.contains(Signal::SIGINT) && union.contains(Signal::SIGTERM));

        let mut diff = b;
        diff.remove_set(&a);
        assert!(!diff.contains(Signal::SIGINT), "the common signal stayed");
        assert!(diff.contains(Signal::SIGTERM), "the uncommon one went too");
    }

    #[test]
    fn removing_a_set_cannot_add_what_was_not_there() {
        // `remove_set` is `^= self & other`, and the `& self` is what makes it
        // a difference rather than a symmetric one. A plain `^= other` gives
        // the same answer whenever `other` is a subset -- which is the usual
        // case, and why this needs a set that is not. `sigprocmask(SIG_UNBLOCK,
        // {SIGINT, SIGTERM})` on a thread blocking only SIGINT is exactly
        // that shape, and the plain version would come back BLOCKING SIGTERM.
        let mut blocked = Sigset::empty();
        blocked.insert(Signal::SIGINT);
        let mut unblocking = Sigset::empty();
        unblocking.insert(Signal::SIGINT);
        unblocking.insert(Signal::SIGTERM);

        blocked.remove_set(&unblocking);
        assert!(!blocked.contains(Signal::SIGINT), "the blocked one stayed");
        assert!(
            !blocked.contains(Signal::SIGTERM),
            "unblocking a signal that was not blocked blocked it"
        );
        assert!(blocked.is_empty());
    }

    #[test]
    fn sigkill_and_sigstop_cannot_be_blocked() {
        // `sigprocmask(2)`: attempts to block these two are silently ignored.
        // Every other signal in the set must survive the filter -- a version
        // that cleared too much would quietly unblock signals the process
        // deliberately masked.
        let mut wanted = Sigset::empty();
        for sig in [
            Signal::SIGKILL,
            Signal::SIGSTOP,
            Signal::SIGINT,
            Signal::SIGTERM,
            Signal::SIGCHLD,
            Signal::SIGRT64,
        ] {
            wanted.insert(sig);
        }
        let allowed = wanted.blockable();
        assert!(
            !allowed.contains(Signal::SIGKILL),
            "SIGKILL became blockable"
        );
        assert!(
            !allowed.contains(Signal::SIGSTOP),
            "SIGSTOP became blockable"
        );
        for sig in [
            Signal::SIGINT,
            Signal::SIGTERM,
            Signal::SIGCHLD,
            Signal::SIGRT64,
        ] {
            assert!(allowed.contains(sig), "{:?} was dropped by the filter", sig);
        }
        // Filtering a set that never had them is the identity.
        let mut plain = Sigset::empty();
        plain.insert(Signal::SIGUSR1);
        assert_eq!(plain.blockable().val(), plain.val());
    }

    #[test]
    fn the_real_time_signals_start_at_thirty_two() {
        // `is_standard` decides queueing behaviour, so the boundary matters.
        assert!(
            Signal::SIGSYS.is_standard(),
            "31 is the last standard signal"
        );
        assert!(
            !Signal::SIGRT32.is_standard(),
            "32 is the first real-time one"
        );
        assert_eq!(Signal::RTMIN, 32);
        assert_eq!(Signal::RTMAX, 64);
    }

    #[test]
    fn every_number_from_one_to_sixty_four_is_a_signal_and_no_others_are() {
        // `Signal::try_from` guards every signal number that arrives from
        // userspace (`kill`, `sigaction`, `tkill`). A gap in the enum would
        // make a valid signal number an EINVAL; an extra one would let a
        // number through that `find_first_signal` could never produce.
        for n in 1..=64u8 {
            let sig = Signal::try_from(n).unwrap_or_else(|_| panic!("{} is not a signal", n));
            assert_eq!(sig as u8, n, "{} round-tripped to something else", n);
        }
        assert!(Signal::try_from(0u8).is_err(), "0 is not a signal");
        assert!(
            Signal::try_from(65u8).is_err(),
            "65 is past the last signal"
        );
    }

    #[test]
    fn a_full_set_round_trips_through_its_raw_word() {
        // The raw `u64` is what crosses to userspace and what `signalfd`
        // stores, so `new`/`val` must be exact inverses.
        let raw = 0xDEAD_BEEF_1234_5678u64;
        assert_eq!(Sigset::new(raw).val(), raw);
        let mut built = Sigset::empty();
        for n in 1..=64u8 {
            built.insert(Signal::try_from(n).unwrap());
        }
        assert_eq!(
            built.val(),
            u64::MAX,
            "the 64 signals fill the word exactly"
        );
    }
}

#[cfg(test)]
mod sigaction_tests {
    //! What `sigaction(2)` stores, and what a handler runs under.
    //!
    //! `sa_mask` and the `SA_*` flags come straight from userspace and decide
    //! control flow: which signals a handler can be interrupted by, and
    //! whether it is still installed when the next one arrives. Every one of
    //! them was stored and read by nobody.

    use super::*;
    use crate::signal::Signal;

    fn act(flags: SignalActionFlags, mask: Sigset) -> SignalAction {
        SignalAction {
            handler: 0x1000,
            flags,
            restorer: 0x2000,
            mask,
        }
    }

    fn set(sigs: &[Signal]) -> Sigset {
        let mut s = Sigset::empty();
        for sig in sigs {
            s.insert(*sig);
        }
        s
    }

    /// `SA_UNSUPPORTED` and any other bit Linux has no name for are dropped
    /// on the way in, and every known flag survives.
    #[test]
    fn unknown_sa_flags_are_cleared_and_known_ones_kept() {
        const SA_UNSUPPORTED: usize = 0x400;
        let all = SignalActionFlags::all();
        let asked =
            unsafe { SignalActionFlags::from_bits_unchecked(all.bits() | SA_UNSUPPORTED | 0x100) };
        assert_eq!(act(asked, Sigset::empty()).stored().flags, all);
    }

    /// The numbers are UABI: userspace ORs them into `sa_flags` itself, and a
    /// constant with the wrong value here is not a compile error anywhere --
    /// it is a flag that quietly means another one.
    #[test]
    fn the_action_flags_carry_the_numbers_userspace_sends() {
        for (flag, value) in [
            (SignalActionFlags::NOCLDSTOP, 0x0000_0001),
            (SignalActionFlags::NOCLDWAIT, 0x0000_0002),
            (SignalActionFlags::SIGINFO, 0x0000_0004),
            (SignalActionFlags::RESTORER, 0x0400_0000),
            (SignalActionFlags::ONSTACK, 0x0800_0000),
            (SignalActionFlags::RESTART, 0x1000_0000),
            (SignalActionFlags::NODEFER, 0x4000_0000),
            (SignalActionFlags::RESETHAND, 0x8000_0000),
        ] {
            assert_eq!(flag.bits(), value, "{flag:?}");
        }
    }

    /// The fifth door into [`Sigset::blockable`]. A `sa_mask` is not a mask
    /// for one call: it becomes a thread's blocked set on every delivery, so
    /// an unfiltered one holds off SIGKILL for as long as the handler runs.
    #[test]
    fn a_stored_sa_mask_cannot_hold_the_two_unblockable_signals() {
        let asked = set(&[Signal::SIGKILL, Signal::SIGSTOP, Signal::SIGTERM]);
        let stored = act(SignalActionFlags::empty(), asked).stored();
        assert!(!stored.mask.contains(Signal::SIGKILL));
        assert!(!stored.mask.contains(Signal::SIGSTOP));
        // And nothing else is lost on the way in.
        assert!(stored.mask.contains(Signal::SIGTERM));
    }

    /// Storing changes the mask and nothing else about the action.
    #[test]
    fn storing_an_action_leaves_the_rest_of_it_alone() {
        let a = act(SignalActionFlags::SIGINFO, set(&[Signal::SIGUSR1]));
        let stored = a.stored();
        assert_eq!(stored.handler, a.handler);
        assert_eq!(stored.restorer, a.restorer);
        assert_eq!(stored.flags, a.flags);
        assert_eq!(stored.mask.val(), a.mask.val());
    }

    #[test]
    fn a_handler_runs_with_what_was_blocked_plus_what_it_asked_for() {
        let blocked = set(&[Signal::SIGHUP]);
        let a = act(SignalActionFlags::empty(), set(&[Signal::SIGTERM]));
        let during = a.handler_mask(blocked, Signal::SIGALRM);
        // What was already blocked stays blocked.
        assert!(during.contains(Signal::SIGHUP));
        // What the action asked for is added.
        assert!(during.contains(Signal::SIGTERM));
        // And nothing else is.
        assert!(!during.contains(Signal::SIGUSR1));
    }

    /// The default is that a signal does not interrupt its own handler; that
    /// is exactly what `SA_NODEFER` turns off.
    #[test]
    fn a_handler_blocks_its_own_signal_unless_nodefer_says_otherwise() {
        let plain = act(SignalActionFlags::empty(), Sigset::empty());
        assert!(plain
            .handler_mask(Sigset::empty(), Signal::SIGALRM)
            .contains(Signal::SIGALRM));

        let nodefer = act(SignalActionFlags::NODEFER, Sigset::empty());
        assert!(!nodefer
            .handler_mask(Sigset::empty(), Signal::SIGALRM)
            .contains(Signal::SIGALRM));
    }

    /// `SA_NODEFER` unblocks only the signal being delivered; it does not
    /// throw away `sa_mask` or what was already blocked.
    #[test]
    fn nodefer_drops_one_signal_and_not_the_rest_of_the_set() {
        let a = act(SignalActionFlags::NODEFER, set(&[Signal::SIGTERM]));
        let during = a.handler_mask(set(&[Signal::SIGHUP]), Signal::SIGALRM);
        assert!(during.contains(Signal::SIGHUP));
        assert!(during.contains(Signal::SIGTERM));
        assert!(!during.contains(Signal::SIGALRM));
    }

    /// Belt and braces: even reached with a mask that was never stored, the
    /// set a handler runs under is still one a thread may hold.
    #[test]
    fn the_mask_a_handler_runs_under_is_still_one_a_thread_may_hold() {
        let a = act(
            SignalActionFlags::empty(),
            set(&[Signal::SIGKILL, Signal::SIGSTOP]),
        );
        let during = a.handler_mask(Sigset::empty(), Signal::SIGSTOP);
        assert!(!during.contains(Signal::SIGKILL));
        assert!(!during.contains(Signal::SIGSTOP));
    }

    #[test]
    fn resethand_is_the_flag_that_makes_a_handler_one_shot() {
        assert!(act(SignalActionFlags::RESETHAND, Sigset::empty()).resets_to_default());
        // And it is that one flag, not any of the others.
        for flags in [
            SignalActionFlags::empty(),
            SignalActionFlags::NODEFER,
            SignalActionFlags::RESTART,
            SignalActionFlags::SIGINFO | SignalActionFlags::ONSTACK,
        ] {
            assert!(
                !act(flags, Sigset::empty()).resets_to_default(),
                "{:?}",
                flags
            );
        }
    }

    /// The two flags are independent: a one-shot handler may also ask not to
    /// have its own signal blocked.
    #[test]
    fn a_one_shot_handler_may_also_ask_for_nodefer() {
        let a = act(
            SignalActionFlags::RESETHAND | SignalActionFlags::NODEFER,
            Sigset::empty(),
        );
        assert!(a.resets_to_default());
        assert!(!a
            .handler_mask(Sigset::empty(), Signal::SIGSEGV)
            .contains(Signal::SIGSEGV));
    }

    #[test]
    fn restart_is_the_flag_that_makes_a_cut_short_syscall_go_again() {
        // What BSD-style `signal()` installs: glibc's and musl's both.
        assert!(act(
            SignalActionFlags::RESTART | SignalActionFlags::SIGINFO,
            Sigset::empty()
        )
        .restarts_syscalls());
        for flags in [
            SignalActionFlags::empty(),
            SignalActionFlags::RESETHAND | SignalActionFlags::NODEFER,
            SignalActionFlags::SIGINFO | SignalActionFlags::ONSTACK,
        ] {
            assert!(
                !act(flags, Sigset::empty()).restarts_syscalls(),
                "{:?}",
                flags
            );
        }
    }
}

#[cfg(test)]
mod child_siginfo_tests {
    //! What `waitid(2)` puts in `siginfo_t`.
    //!
    //! `wait4` hands back one packed int and leaves userspace to take it
    //! apart with the `sys/wait.h` macros. `waitid` exists because it does
    //! that work in the kernel and answers the two questions separately:
    //! `si_code` says WHICH of the four things happened, and `si_status`
    //! carries the number that belongs to that answer. This kernel built
    //! both as "exited, with `status >> 8`", so every child came back as
    //! `CLD_EXITED` -- and a killed child, whose status word keeps nothing
    //! in its second byte, came back as `CLD_EXITED` with status 0, which
    //! reads as a clean success.

    use super::*;
    use crate::signal::Signal;

    /// The status words as the kernel builds them, spelled here the way
    /// `sys/wait.h` spells them, so a change to either encoding has to
    /// disagree with this file to pass.
    fn exited(code: i32) -> i32 {
        (code & 0xff) << 8
    }
    fn killed_by(sig: Signal) -> i32 {
        sig as i32 & 0x7f
    }
    fn stopped_by(sig: Signal) -> i32 {
        ((sig as i32) << 8) | 0x7f
    }
    const CONTINUED: i32 = 0xffff;

    #[test]
    fn an_exit_reports_its_code() {
        for code in [0, 1, 42, 255] {
            assert_eq!(
                child_si_code_and_status(exited(code)),
                (SignalCode::CLD_EXITED, code)
            );
        }
    }

    /// The core-dump bit (`WCOREDUMP`, `0x80`) rides on top of a
    /// death-by-signal word, and `WIFSTOPPED` is `(status & 0xff) == 0x7f`
    /// -- the whole low BYTE, not the low seven bits. With the dump bit set
    /// a child killed by signal 127 is `0xff`, whose low seven bits are
    /// `0x7f` as well: read seven bits wide it comes back as a child that
    /// STOPPED, which is a child the parent then waits for for ever instead
    /// of reaping. This kernel writes no cores today, so nothing here sets
    /// the bit -- and the shape is still one of the four this function
    /// exists to tell apart, so it is read as `sys/wait.h` reads it.
    #[test]
    fn the_core_dump_bit_does_not_turn_a_kill_into_a_stop() {
        const CORE: i32 = 0x80;
        for sig in [Signal::SIGQUIT, Signal::SIGSEGV, Signal::SIGABRT] {
            assert_eq!(
                child_si_code_and_status(killed_by(sig) | CORE),
                (SignalCode::CLD_KILLED, sig as i32),
                "{:?} with a core dump",
                sig
            );
        }
        // Signal 127 is where the two readings meet: its word with the dump
        // bit is `0xff`, and a stop is `0x7f` in the low byte and nothing in
        // the second.
        assert_eq!(
            child_si_code_and_status(0xff),
            (SignalCode::CLD_KILLED, 0x7f)
        );
        assert_eq!(
            child_si_code_and_status(stopped_by(Signal::SIGSTOP)),
            (SignalCode::CLD_STOPPED, Signal::SIGSTOP as i32)
        );
    }

    #[test]
    fn a_death_by_signal_reports_the_signal_and_says_it_was_a_kill() {
        for sig in [
            Signal::SIGHUP,
            Signal::SIGINT,
            Signal::SIGKILL,
            Signal::SIGSEGV,
            Signal::SIGTERM,
        ] {
            assert_eq!(
                child_si_code_and_status(killed_by(sig)),
                (SignalCode::CLD_KILLED, sig as i32),
                "{:?}",
                sig
            );
        }
    }

    /// The shape that made a killed child unreadable: `status >> 8` of a
    /// death-by-signal word is zero, so `waitid` reported it as a child that
    /// exited successfully.
    #[test]
    fn a_killed_child_is_not_a_child_that_exited_with_zero() {
        let killed = child_si_code_and_status(killed_by(Signal::SIGKILL));
        let clean = child_si_code_and_status(exited(0));
        assert_ne!(killed, clean);
        assert_eq!(killed.0, SignalCode::CLD_KILLED);
        assert_ne!(killed.1, 0, "si_status must name the signal, not be empty");
    }

    #[test]
    fn a_stop_reports_the_signal_that_stopped_it() {
        for sig in [
            Signal::SIGSTOP,
            Signal::SIGTSTP,
            Signal::SIGTTIN,
            Signal::SIGTTOU,
        ] {
            assert_eq!(
                child_si_code_and_status(stopped_by(sig)),
                (SignalCode::CLD_STOPPED, sig as i32),
                "{:?}",
                sig
            );
        }
    }

    /// `0xffff` has `0x7f` in its low seven bits, which is exactly what
    /// `WIFSIGNALED` looks at, so the continue has to be read FIRST: asked
    /// about last, every resumed child comes back as one killed by signal
    /// 127, and a parent in `waitid(WCONTINUED)` is told the job it just
    /// resumed is dead.
    #[test]
    fn a_continue_is_read_before_the_shape_it_would_pass_for() {
        // Not a stop: `WIFSTOPPED` reads the whole low byte and finds 0xff.
        assert_ne!(CONTINUED & 0xff, 0x7f);
        // But `WIFSIGNALED` reads seven bits, and there it is a signal.
        assert_eq!(CONTINUED & 0x7f, 0x7f, "it really would pass for a kill");
        assert_eq!(
            child_si_code_and_status(CONTINUED),
            (SignalCode::CLD_CONTINUED, Signal::SIGCONT as i32)
        );
    }

    /// The numbers are the uAPI's (`include/uapi/asm-generic/siginfo.h`),
    /// not a count of what this kernel happens to produce: userspace
    /// compares against its own headers.
    #[test]
    fn the_codes_are_the_ones_userspace_has_in_its_headers() {
        assert_eq!(SignalCode::CLD_EXITED.0, 1);
        assert_eq!(SignalCode::CLD_KILLED.0, 2);
        assert_eq!(SignalCode::CLD_DUMPED.0, 3);
        assert_eq!(SignalCode::CLD_TRAPPED.0, 4);
        assert_eq!(SignalCode::CLD_STOPPED.0, 5);
        assert_eq!(SignalCode::CLD_CONTINUED.0, 6);
    }

    /// And `si_signo` is SIGCHLD whatever happened, because that is the
    /// signal this `siginfo_t` describes.
    #[test]
    fn every_child_state_change_is_a_sigchld() {
        for status in [
            exited(3),
            killed_by(Signal::SIGKILL),
            stopped_by(Signal::SIGTSTP),
            CONTINUED,
        ] {
            let info = SigInfo::child_state_change(4242, 0, status);
            assert_eq!(info.signo, Signal::SIGCHLD as i32);
        }
    }
}

#[cfg(test)]
mod fault_info_tests {
    //! What a handler for a CPU fault is told about it.

    use super::*;
    use core::convert::TryInto;

    #[test]
    fn a_fault_carries_its_address_where_si_addr_is() {
        // glibc: si_addr at byte 16, a pointer.
        let info = SigInfo::fault(Signal::SIGSEGV, SignalCode::SEGV_MAPERR, 0xdead_beef_0000);
        let b = info.as_bytes();
        let addr = usize::from_ne_bytes(b[16..24].try_into().unwrap());
        assert_eq!(addr, 0xdead_beef_0000);
        assert_eq!(info.code, SignalCode::SEGV_MAPERR);
        assert_eq!(info.signo, Signal::SIGSEGV as i32);
    }

    /// The kernel's own report of a fault it is killing a process for reads
    /// the address back out of the same `SigInfo` it would have delivered,
    /// so the number it prints has to be the one it wrote.
    ///
    /// A process with no handler never sees its `siginfo`: it is terminated
    /// and the struct goes nowhere. `fault_addr` is how the address survives
    /// that, into the log line that is the only evidence left.
    #[test]
    fn the_address_a_fault_carries_reads_back_out_for_the_kernels_own_report() {
        for addr in [0usize, 0x1000, 0xdead_beef_0000, usize::MAX] {
            let info = SigInfo::fault(Signal::SIGSEGV, SignalCode::SEGV_MAPERR, addr);
            assert_eq!(
                info.fault_addr(),
                addr,
                "si_addr did not read back as it was written"
            );
            // And it is the SAME bytes userspace would have been handed.
            let b = info.as_bytes();
            assert_eq!(
                info.fault_addr(),
                usize::from_ne_bytes(b[16..24].try_into().unwrap()),
                "the kernel's reader and si_addr disagree"
            );
        }
    }

    #[test]
    fn the_codes_the_uapi_reuses_are_the_same_number() {
        for code in [
            SignalCode::SEGV_MAPERR,
            SignalCode::BUS_ADRALN,
            SignalCode::ILL_ILLOPC,
            SignalCode::FPE_INTDIV,
            SignalCode::CLD_EXITED,
        ] {
            assert_eq!(code.0, 1);
            assert!(!code.from_a_process());
        }
        assert_eq!(SignalCode::SEGV_ACCERR.0, 2);
        assert!(SignalCode::USER.from_a_process());
        assert!(SignalCode::TKILL.from_a_process());
    }
}

#[cfg(test)]
mod layout_tests {
    //! `siginfo_t` is an ABI: userspace reads it by offset. The kernel's
    //! `struct siginfo` on a 64-bit machine is 128 bytes with `_sifields` at
    //! byte 16; this struct was 124 bytes with the fields at byte 12, so
    //! everything `waitid` wrote was read four bytes off.

    use super::*;

    #[test]
    fn siginfo_is_128_bytes_with_the_union_at_byte_16() {
        assert_eq!(core::mem::size_of::<SigInfo>(), 128);
        assert_eq!(core::mem::offset_of!(SigInfo, field), 16);
    }

    #[test]
    fn a_child_state_change_puts_pid_uid_and_status_where_glibc_reads_them() {
        // glibc: si_pid at 16, si_uid at 20, si_status at 24.
        let info = SigInfo::child_state_change(4242, 1000, 7 << 8);
        let b = info.as_bytes();
        let word = |at: usize| i32::from_ne_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]);
        assert_eq!(word(0), Signal::SIGCHLD as i32, "si_signo");
        assert_eq!(word(8), SignalCode::CLD_EXITED.0, "si_code");
        assert_eq!(word(16), 4242, "si_pid");
        assert_eq!(word(20), 1000, "si_uid");
        assert_eq!(word(24), 7, "si_status");
    }
}

#[cfg(test)]
mod siginfo_layout_tests {
    //! The layout `as_bytes` promises userspace, and the padding that used to
    //! be uninitialised inside it.

    use super::*;

    #[test]
    fn a_siginfo_is_the_128_bytes_userspace_reads() {
        assert_eq!(core::mem::size_of::<SigInfo>(), 128);
        assert_eq!(core::mem::align_of::<SigInfo>(), 8);
    }

    #[test]
    fn the_union_starts_at_byte_16_where_glibc_reads_it() {
        let info = SigInfo::default();
        let base = &info as *const SigInfo as usize;
        let field = &info.field as *const SiginfoFields as usize;
        assert_eq!(field - base, 16, "si_pid lands four bytes off otherwise");
    }

    /// The bug the named `_pad` field fixes: `SigInfo` has no **implicit**
    /// padding left, so every byte `as_bytes` hands out has been written by
    /// a field.
    ///
    /// Proved by arithmetic rather than by inspecting an instance, because an
    /// instance cannot prove it: padding bytes take whatever was in the
    /// memory the struct was built in, so a struct WITH uninitialised padding
    /// reads as all-zero whenever that memory happened to be zero -- which is
    /// most of the time on a quiet machine, and is exactly why this went
    /// unnoticed. The sum of the field sizes equalling the struct's size is
    /// the property itself.
    ///
    /// Every term is `size_of_val` of the field it names, never a type
    /// written out by hand. That is what makes the test a guard rather than
    /// a restatement: with `size_of::<u32>()` spelled out for `_pad`, taking
    /// the field away would leave the sum at 128 and the struct back at 128
    /// through implicit alignment, so the test would pass over the very leak
    /// it exists to catch. Named this way, taking the field away does not
    /// compile.
    #[test]
    fn a_siginfo_has_no_implicit_padding() {
        use core::mem::{size_of, size_of_val};
        let info = SigInfo::default();
        let fields = size_of_val(&info.signo)
            + size_of_val(&info.errno)
            + size_of_val(&info.code)
            + size_of_val(&info._pad)
            + size_of_val(&info.field);
        assert_eq!(
            fields,
            size_of::<SigInfo>(),
            "the difference is implicit padding, and `as_bytes` copies it to userspace"
        );
    }

    /// `SignalCode` is the `int` of `si_code` and not something wider, which
    /// is what makes the four bytes above the right amount.
    #[test]
    fn si_code_is_an_int() {
        assert_eq!(core::mem::size_of::<SignalCode>(), 4);
    }

    /// A default `siginfo_t` is all zeroes, which is how `waitid(2)` says it
    /// found nothing (`si_pid == 0`). This is the assertion that was reading
    /// the stack before `_pad` existed.
    #[test]
    fn a_default_siginfo_is_all_zeroes() {
        assert!(SigInfo::default().as_bytes().iter().all(|&b| b == 0));
    }
}
