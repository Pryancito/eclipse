//! `signalfd(2)` — accept signals through a readable file descriptor instead of
//! a handler. libwayland's `wl_event_loop_add_signal` blocks a signal and reads
//! it here, so a Wayland compositor (labwc) handles SIGINT/SIGTERM/SIGCHLD from
//! its event loop. Without it, the blocked signal sits pending forever and
//! Ctrl-C does nothing.

use super::*;
// `crate::signal::Signal` (the Linux signal enum) would shadow
// `zircon_object::object::Signal` (the KObject signal bits used by
// `impl_kobject!`), so alias it.
use crate::process::ProcessExt;
use crate::signal::{SigInfo, Signal as LinuxSignal, Sigset};
use crate::thread::ThreadExt;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicU64, Ordering::SeqCst};
use lock::Mutex;
use zircon_object::object::*;
use zircon_object::task::Thread;

/// `sizeof(struct signalfd_siginfo)`.
const SIGINFO_SIZE: usize = 128;

/// signalfd implementation. The set of accepted signals is mutable
/// (`signalfd4` with an existing fd updates it).
pub struct SignalFd {
    base: KObjectBase,
    mask: Arc<AtomicU64>,
    /// Behind a lock so `fcntl(F_SETFL)` can change it after creation.
    flags: Mutex<OpenFlags>,
}

impl_kobject!(SignalFd);

impl SignalFd {
    /// The signals a signalfd is allowed to accept.
    ///
    /// `do_signalfd4` filters the set the caller handed over before it is
    /// stored:
    ///
    /// ```c
    /// sigdelsetmask(&sigmask, sigmask(SIGKILL) | sigmask(SIGSTOP));
    /// ```
    ///
    /// The same two signals every mask in this kernel loses, for a reason of
    /// its own and a worse one: a signalfd does not merely *defer* what it
    /// accepts, it **consumes** it -- [`SignalFd::consume_one`] takes the bit
    /// out of the thread's pending set. So a mask naming SIGKILL is a process
    /// eating its own death: `pthread_kill(t, SIGKILL)` and any `tgkill` make
    /// the signal pending, a `read` on the fd removes it, and the delivery
    /// path never sees it. One naming SIGSTOP swallows every `kill -STOP`.
    ///
    /// Filtered here rather than in the syscall because the mask has two
    /// doors -- a new fd and a replacement on an existing one -- and both
    /// lead here ([`Sigset::blockable`] names the rest of the family).
    fn accepted(mask: u64) -> u64 {
        Sigset::new(mask).blockable().val()
    }

    /// Create a signalfd watching the signals in `mask`.
    pub fn new(mask: u64, flags: OpenFlags) -> Arc<Self> {
        Arc::new(SignalFd {
            base: KObjectBase::new(),
            mask: Arc::new(AtomicU64::new(Self::accepted(mask))),
            flags: Mutex::new(flags),
        })
    }

    /// Replace the accepted-signal mask (`signalfd4` on an existing fd).
    pub fn set_mask(&self, mask: u64) {
        self.mask.store(Self::accepted(mask), SeqCst);
    }

    /// The calling thread, when it is a Linux thread.
    fn current_thread() -> Option<Arc<Thread>> {
        kernel_hal::thread::get_current_thread()?
            .downcast::<Thread>()
            .ok()
    }

    /// The calling thread's pending signals that this fd accepts.
    fn pending_matched(&self) -> Sigset {
        let mask = self.mask.load(SeqCst);
        if let Some(thread) = Self::current_thread() {
            let shared = thread
                .proc()
                .try_linux()
                .map_or(0, |lp| lp.shared_pending().val());
            let tl = thread.lock_linux();
            return Sigset::new((tl.signals.val() | shared) & mask);
        }
        Sigset::empty()
    }

    /// A blocking `read` with nothing to take yet: park the calling thread
    /// until a signal is queued to it, or until one outside the mask
    /// interrupts (`signalfd_dequeue` -> `wait_event_interruptible`, so
    /// `EINTR`). While it waits the thread announces the mask as its
    /// `sigwait` set, the way `rt_sigtimedwait` does: the signals a
    /// signalfd takes are blocked, and a process-directed one has to reach
    /// the thread reading the fd rather than whichever thread comes first
    /// (Linux reads them off the shared pending set; here, see
    /// `LinuxThread::wants_signal`). Without that, a program with a
    /// dedicated signal thread and every other thread blocking the signal
    /// never had its `read` return.
    ///
    /// This used to be a 20 ms sleep in a loop: a daemon parked in the read
    /// woke fifty times a second for nothing, and took up to 20 ms to see
    /// the signal.
    async fn wait_for_one(&self, buf: &mut [u8], thread: &Arc<Thread>) -> LxResult<usize> {
        use crate::process::{check_signals_of, SignalPark};
        thread.lock_linux().sigwait = Sigset::new(self.mask.load(SeqCst));
        let mut park = SignalPark::new(thread);
        let outcome = loop {
            park.prepare();
            if let Some(info) = self.consume_one() {
                buf[..SIGINFO_SIZE].copy_from_slice(&signalfd_record(&info));
                break Ok(SIGINFO_SIZE);
            }
            if let Err(e) = check_signals_of(thread) {
                break Err(e);
            }
            park.park(None).await;
        };
        thread.lock_linux().sigwait = Sigset::empty();
        outcome
    }

    /// `signalfd_read()` once the first record of `buf` is in, `done` bytes
    /// of it: every further whole record the buffer holds takes another
    /// pending signal, without waiting, and the read returns what it got.
    ///
    /// It returned one record whatever the buffer, so the three entries a
    /// real-time signal queued took three reads where Linux hands them out in
    /// one.
    fn read_more(&self, buf: &mut [u8], mut done: usize) -> usize {
        while buf.len() - done >= SIGINFO_SIZE {
            let Some(info) = self.consume_one() else {
                break;
            };
            buf[done..done + SIGINFO_SIZE].copy_from_slice(&signalfd_record(&info));
            done += SIGINFO_SIZE;
        }
        done
    }

    /// Consume and return the lowest-numbered accepted pending signal, removing
    /// it from the calling thread's pending set, with the `siginfo_t` that
    /// came with it.
    fn consume_one(&self) -> Option<SigInfo> {
        let mask = self.mask.load(SeqCst);
        let thread = Self::current_thread()?;
        let mut tl = thread.lock_linux();
        if let Some(lp) = thread.proc().try_linux() {
            // The fd's signals are blocked (that is how a signalfd is used),
            // so `wants_signal` alone would leave a process-directed one on
            // the shared set; the fd takes them as `sigwait` does.
            let waiting = tl.sigwait;
            tl.sigwait = Sigset::new(waiting.val() | mask);
            lp.pull_shared_pending_locked(&mut tl);
            tl.sigwait = waiting;
        }
        let sig = Sigset::new(tl.signals.val() & mask).find_first_signal()?;
        Some(tl.take_siginfo(sig))
    }
}

/// Which of `siginfo_t`'s unions a signal is carrying, as Linux's
/// `siginfo_layout` decides it from the signal number and `si_code`. The
/// answer says which fields of `struct signalfd_siginfo` may be filled, and
/// filling the wrong ones is worse than filling none: userspace reads the
/// field, not the layout.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum SiginfoLayout {
    /// `_kill`: a sender and nothing else (`SI_USER`, `SI_KERNEL`).
    Kill,
    /// `_timer`: which timer expired, how many expiries were missed, and the
    /// `sigev_value` it was armed with (`SI_TIMER`).
    Timer,
    /// `_rt`: a sender and the `sigval` they queued (`SI_QUEUE` and the rest
    /// of the negative codes).
    Rt,
    /// `_sigchld`: the child, its real uid and its `wait` status.
    Chld,
    /// `_sigfault`: the address the fault happened at.
    Fault,
}

/// `siginfo_layout(sig, si_code)`.
///
/// A code the kernel itself stamped (strictly between `SI_USER` and
/// `SI_KERNEL`) means the union belongs to the signal: `SIGCHLD` carries a
/// child and the faults carry an address. Everything else goes by the code
/// alone.
///
/// `SIL_POLL` and `SIL_SYS` are folded into `Kill` rather than named: nothing
/// in this kernel stamps a `SIGPOLL` or a `SIGSYS` with one of their codes, so
/// a case for them would be a guess about bytes nobody writes.
fn siginfo_layout(signo: i32, code: i32) -> SiginfoLayout {
    /// `SI_KERNEL`, the top of the range the kernel stamps.
    const SI_KERNEL: i32 = 0x80;
    /// `SI_TIMER`, the one negative code with a union of its own.
    const SI_TIMER: i32 = -2;
    if code > 0 && code < SI_KERNEL {
        return if signo == LinuxSignal::SIGCHLD as i32 {
            SiginfoLayout::Chld
        } else if signo == LinuxSignal::SIGSEGV as i32
            || signo == LinuxSignal::SIGBUS as i32
            || signo == LinuxSignal::SIGILL as i32
            || signo == LinuxSignal::SIGFPE as i32
            || signo == LinuxSignal::SIGTRAP as i32
        {
            SiginfoLayout::Fault
        } else {
            SiginfoLayout::Kill
        };
    }
    if code == SI_TIMER {
        SiginfoLayout::Timer
    } else if code < 0 {
        SiginfoLayout::Rt
    } else {
        SiginfoLayout::Kill
    }
}

/// `struct signalfd_siginfo` for one consumed signal: `signalfd_copyinfo`.
///
/// The layout is the uAPI's, not `siginfo_t`'s: `ssi_signo` (0), `ssi_errno`
/// (4), `ssi_code` (8), `ssi_pid` (12), `ssi_uid` (16), `ssi_tid` (24),
/// `ssi_overrun` (32), `ssi_status` (40), `ssi_int` (44), `ssi_ptr` (48),
/// `ssi_addr` (72). Which of them are filled is [`siginfo_layout`]'s answer,
/// as in the kernel's own `switch (siginfo_layout(...))`.
///
/// This used to ask two questions instead -- "did a process send it" and "is
/// it a `SIGCHLD` the kernel stamped" -- and write `si_pid`/`si_uid` whenever
/// the first was true. `si_code <= 0` is true of `SI_TIMER` as well, so a
/// POSIX timer's expiry came out with the timer id in `ssi_pid` and the
/// overrun count in `ssi_uid`: an event loop read a signal from a process
/// that does not exist. And the `sigval` was dropped in both the cases that
/// carry one, so a `sigqueue(pid, sig, value)` arrived with the value zeroed
/// and a `timer_create` expiry with no way to tell which timer it was --
/// glibc's `SIGEV_THREAD` helper acts only on an `SI_TIMER` whose `si_ptr` is
/// the timer it registered, so it ignored every expiry it read here. A fault
/// read off a signalfd carried no address at all.
fn signalfd_record(info: &SigInfo) -> [u8; SIGINFO_SIZE] {
    // The `_sifields` union starts at byte 16 of `siginfo_t`; `_kill`,
    // `_rt`, `_timer` and `_sigchld` all open with two 32-bit fields, and
    // `_rt`/`_timer` carry the `sigval` in the 8 bytes behind them.
    let src = info.as_bytes();
    let first = &src[16..20];
    let second = &src[20..24];
    let value = &src[24..32];
    let mut out = [0u8; SIGINFO_SIZE];
    out[..4].copy_from_slice(&(info.signo as u32).to_ne_bytes());
    out[4..8].copy_from_slice(&info.errno.to_ne_bytes());
    out[8..12].copy_from_slice(&info.code.0.to_ne_bytes());
    match siginfo_layout(info.signo, info.code.0) {
        SiginfoLayout::Kill => {
            out[12..16].copy_from_slice(first); // ssi_pid
            out[16..20].copy_from_slice(second); // ssi_uid
        }
        SiginfoLayout::Rt => {
            out[12..16].copy_from_slice(first); // ssi_pid
            out[16..20].copy_from_slice(second); // ssi_uid
            out[44..48].copy_from_slice(&value[..4]); // ssi_int
            out[48..56].copy_from_slice(value); // ssi_ptr
        }
        SiginfoLayout::Timer => {
            out[24..28].copy_from_slice(first); // ssi_tid = si_timerid
            out[32..36].copy_from_slice(second); // ssi_overrun
            out[44..48].copy_from_slice(&value[..4]); // ssi_int
            out[48..56].copy_from_slice(value); // ssi_ptr
        }
        SiginfoLayout::Chld => {
            out[12..16].copy_from_slice(first); // ssi_pid
            out[16..20].copy_from_slice(second); // ssi_uid
            out[40..44].copy_from_slice(&value[..4]); // ssi_status
        }
        SiginfoLayout::Fault => out[72..80].copy_from_slice(&src[16..24]), // ssi_addr
    }
    out
}

#[async_trait]
impl FileLike for SignalFd {
    fn flags(&self) -> OpenFlags {
        *self.flags.lock()
    }

    /// `signalfd4`: `anon_inode_getfile("[signalfd]", ...)`.
    fn link_name(&self) -> String {
        String::from("anon_inode:[signalfd]")
    }

    /// `signalfd_show_fdinfo`: the signals it accepts, as `render_sigset_t`
    /// writes a set (bit `sig - 1`, 16 hex digits).
    fn fdinfo(&self) -> String {
        alloc::format!("sigmask:\t{:016x}\n", self.mask.load(SeqCst))
    }

    fn set_flags(&self, f: OpenFlags) -> LxResult {
        self.flags.lock().take_settable(f);
        Ok(())
    }

    async fn read(&self, buf: &mut [u8]) -> LxResult<usize> {
        if buf.len() < SIGINFO_SIZE {
            return Err(LxError::EINVAL);
        }
        let first = if let Some(info) = self.consume_one() {
            buf[..SIGINFO_SIZE].copy_from_slice(&signalfd_record(&info));
            SIGINFO_SIZE
        } else if self.flags().non_block() {
            return Err(LxError::EAGAIN);
        } else {
            match Self::current_thread() {
                Some(thread) => self.wait_for_one(buf, &thread).await?,
                // No Linux thread behind the call: nothing can ever be
                // queued to it, so there is nothing to wait for.
                None => return Err(LxError::EAGAIN),
            }
        };
        Ok(self.read_more(buf, first))
    }

    fn write(&self, _buf: &[u8]) -> LxResult<usize> {
        Err(LxError::EINVAL)
    }

    fn write_at(&self, _offset: u64, _buf: &[u8]) -> LxResult<usize> {
        // signalfd is not seekable; pwrite must be ESPIPE (write stays EINVAL).
        Err(LxError::ESPIPE)
    }

    async fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> LxResult<usize> {
        // signalfd is not seekable; pread must be ESPIPE.
        Err(LxError::ESPIPE)
    }

    fn poll(&self, _events: PollEvents) -> LxResult<PollStatus> {
        Ok(PollStatus {
            read: self.pending_matched().is_not_empty(),
            write: false,
            error: false,
            hangup: false,
        })
    }

    async fn async_poll(&self, _events: PollEvents) -> LxResult<PollStatus> {
        // Signals don't fire an EventBus, so this future resolves only once a
        // matching signal is already pending; callers (epoll/select) re-poll on
        // their own timer tick, which bounds the latency.
        let status = self.poll(_events)?;
        Ok(status)
    }
}

#[cfg(test)]
mod tests {
    //! Host tests for `signalfd(2)`.
    //!
    //! Everything that *delivers* a signal here goes through the calling
    //! thread's pending set, and a host unit test has no such thread — so what
    //! is covered is the part a regression would break first and that needs no
    //! thread: the accepted-signal mask, the `dup` that shares it, and the
    //! read/write contract. With no thread context `pending_matched` is empty,
    //! which is also the state a real signalfd sits in almost all the time.

    use super::*;
    use async_std::task::block_on;

    /// A `sigset_t` the way userspace builds one, which is also the way the
    /// rest of the kernel reads one: `sigaddset` sets bit `sig - 1`, so
    /// signal 1 is bit 0. This used to shift by the signal number itself,
    /// which is a set one bit too high all the way along -- harmless while
    /// these tests only pass the value around, and a mask naming the wrong
    /// signals the moment one of them compares it against a pending set.
    fn mask_of(signals: &[LinuxSignal]) -> u64 {
        signals.iter().fold(0u64, |m, s| m | s.as_bit())
    }

    #[test]
    fn the_mask_is_in_the_same_numbering_as_every_other_signal_set() {
        // `pending_matched` ANDs this mask with the thread's pending `Sigset`,
        // so the two have to agree on which bit is which signal or a signalfd
        // watching SIGINT wakes on SIGQUIT.
        let mask = mask_of(&[LinuxSignal::SIGINT]);
        let mut pending = Sigset::empty();
        pending.insert(LinuxSignal::SIGINT);
        assert_eq!(mask, pending.val());
        assert_eq!(mask, 1 << 1, "SIGINT is signal 2, so it is bit 1");
    }

    fn sfd(mask: u64, flags: OpenFlags) -> Arc<SignalFd> {
        SignalFd::new(mask, flags)
    }

    /// `fcntl(F_SETFL, O_NONBLOCK)` on a signalfd made without `SFD_NONBLOCK`
    /// used to change nothing, so a read with no matching signal pending
    /// slept in 20 ms ticks for good instead of answering EAGAIN. If this
    /// test hangs, that is the bug back.
    #[test]
    fn set_flags_turns_a_blocking_signalfd_non_blocking() {
        let fd = sfd(mask_of(&[LinuxSignal::SIGINT]), OpenFlags::empty());
        assert!(!fd.flags().non_block());
        fd.set_flags(OpenFlags::NON_BLOCK).unwrap();
        assert!(fd.flags().non_block());
        let mut buf = [0u8; SIGINFO_SIZE];
        assert_eq!(block_on(fd.read(&mut buf)), Err(LxError::EAGAIN));
    }

    /// The one a signalfd must never be allowed to take.
    ///
    /// `SignalFd` does not defer what it accepts, it **consumes** it: a read
    /// takes the bit out of the thread's pending set, and nothing delivers it
    /// afterwards. So a mask naming SIGKILL is a process eating its own
    /// death -- `pthread_kill(t, SIGKILL)` is a `tgkill`, which makes the
    /// signal pending like any other -- and one naming SIGSTOP swallows every
    /// `kill -STOP`. `do_signalfd4` deletes both before it stores the set.
    #[test]
    fn a_signalfd_cannot_accept_the_two_signals_nothing_may_keep() {
        let fd = sfd(
            mask_of(&[
                LinuxSignal::SIGKILL,
                LinuxSignal::SIGSTOP,
                LinuxSignal::SIGINT,
            ]),
            OpenFlags::NON_BLOCK,
        );
        let got = Sigset::new(fd.mask.load(SeqCst));
        assert!(
            !got.contains(LinuxSignal::SIGKILL),
            "it could eat its own kill"
        );
        assert!(
            !got.contains(LinuxSignal::SIGSTOP),
            "it could eat its own stop"
        );
        assert!(
            got.contains(LinuxSignal::SIGINT),
            "and lost what it asked for"
        );
    }

    /// The set has two doors -- a new fd and a replacement on an existing
    /// one -- so the filter lives where both arrive rather than at the
    /// syscall.
    #[test]
    fn replacing_the_mask_goes_through_the_same_filter() {
        let fd = sfd(mask_of(&[LinuxSignal::SIGINT]), OpenFlags::NON_BLOCK);
        fd.set_mask(u64::MAX);
        let got = Sigset::new(fd.mask.load(SeqCst));
        assert!(!got.contains(LinuxSignal::SIGKILL));
        assert!(!got.contains(LinuxSignal::SIGSTOP));
        // Everything else a `sigfillset` asked for is still there.
        assert!(got.contains(LinuxSignal::SIGTERM));
        assert!(got.contains(LinuxSignal::SIGTSTP));
    }

    /// The filter takes those two and nothing else: a signalfd that quietly
    /// lost SIGTSTP would be a shell that cannot see Ctrl-Z.
    #[test]
    fn the_filter_takes_exactly_two_signals() {
        let fd = sfd(u64::MAX, OpenFlags::NON_BLOCK);
        let want = Sigset::new(u64::MAX).blockable().val();
        assert_eq!(fd.mask.load(SeqCst), want);
        assert_eq!(
            (u64::MAX ^ fd.mask.load(SeqCst)).count_ones(),
            2,
            "exactly SIGKILL and SIGSTOP"
        );
    }

    #[test]
    fn the_accepted_mask_is_what_it_was_created_with_and_can_be_replaced() {
        // Neither of these is filtered, so the stored set is the whole ask.
        let wanted = mask_of(&[LinuxSignal::SIGINT, LinuxSignal::SIGTERM]);
        let fd = sfd(wanted, OpenFlags::NON_BLOCK);
        assert_eq!(fd.mask.load(SeqCst), wanted);
        // `signalfd4` on an existing fd replaces the set rather than making a
        // new fd, so an event loop that narrows what it accepts keeps the same
        // descriptor registered with epoll.
        let narrowed = mask_of(&[LinuxSignal::SIGCHLD]);
        fd.set_mask(narrowed);
        assert_eq!(fd.mask.load(SeqCst), narrowed);
    }

    #[test]
    fn a_dup_shares_the_mask_so_updating_one_updates_both() {
        let fd = sfd(mask_of(&[LinuxSignal::SIGINT]), OpenFlags::NON_BLOCK);
        let dup = fd.clone();
        let wider = mask_of(&[LinuxSignal::SIGINT, LinuxSignal::SIGTERM]);
        fd.set_mask(wider);
        assert_eq!(dup.mask.load(SeqCst), wider);
        assert_eq!(dup.flags(), fd.flags());
    }

    #[test]
    fn a_read_must_have_room_for_a_whole_siginfo() {
        // `struct signalfd_siginfo` is 128 bytes and glibc reads exactly that
        // much; a short read has to be refused rather than half-filled.
        assert_eq!(SIGINFO_SIZE, 128);
        let fd = sfd(mask_of(&[LinuxSignal::SIGINT]), OpenFlags::NON_BLOCK);
        let mut short = [0u8; 127];
        assert_eq!(block_on(fd.read(&mut short)), Err(LxError::EINVAL));
    }

    #[test]
    fn a_signalfd_is_read_only_and_quiet_when_nothing_is_pending() {
        let fd = sfd(mask_of(&[LinuxSignal::SIGINT]), OpenFlags::NON_BLOCK);
        assert_eq!(fd.write(&[0u8; SIGINFO_SIZE]), Err(LxError::EINVAL));
        let s = fd.poll(PollEvents::IN | PollEvents::OUT).unwrap();
        // No error and no hangup: an event loop seeing either would drop the
        // fd and stop handling Ctrl-C for the rest of the session.
        assert!(!s.read && !s.write && !s.error && !s.hangup);
        let mut buf = [0u8; SIGINFO_SIZE];
        assert_eq!(block_on(fd.read(&mut buf)), Err(LxError::EAGAIN));
        // `async_poll` answers from the same state instead of parking, which
        // is what lets epoll fall back to its own re-poll tick.
        let s = block_on(fd.async_poll(PollEvents::IN)).unwrap();
        assert!(!s.read);
    }

    #[test]
    fn an_empty_mask_accepts_nothing() {
        let fd = sfd(0, OpenFlags::NON_BLOCK);
        assert!(fd.pending_matched().is_empty());
        assert!(!fd.poll(PollEvents::IN).unwrap().read);
        assert!(fd.consume_one().is_none());
    }

    #[test]
    fn pread_is_espipe() {
        let fd = sfd(mask_of(&[LinuxSignal::SIGINT]), OpenFlags::NON_BLOCK);
        let mut buf = [0u8; SIGINFO_SIZE];
        assert_eq!(block_on(fd.read_at(0, &mut buf)), Err(LxError::ESPIPE));
        assert_eq!(fd.write_at(0, b"x"), Err(LxError::ESPIPE));
    }
}

#[cfg(test)]
mod record_tests {
    //! What a `read` on a signalfd hands over besides the number. It was
    //! `ssi_signo` and 124 zero bytes, so a compositor reaping its children
    //! through a signalfd read `ssi_pid == 0` for every `SIGCHLD`.

    use super::*;
    use crate::process::wait_status_exited;
    use crate::signal::SignalCode;

    fn word(b: &[u8], at: usize) -> i32 {
        i32::from_ne_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
    }

    #[test]
    fn a_sigchld_read_off_a_signalfd_names_the_child_its_uid_and_its_status() {
        let info = SigInfo::child_state_change(4242, 1000, wait_status_exited(3));
        let r = signalfd_record(&info);
        assert_eq!(word(&r, 0), LinuxSignal::SIGCHLD as i32, "ssi_signo");
        assert_eq!(word(&r, 8), SignalCode::CLD_EXITED.0, "ssi_code");
        assert_eq!(word(&r, 12), 4242, "ssi_pid");
        assert_eq!(word(&r, 16), 1000, "ssi_uid");
        assert_eq!(word(&r, 40), 3, "ssi_status");
    }

    #[test]
    fn a_kill_read_off_a_signalfd_names_its_sender() {
        let info = SigInfo::from_user(LinuxSignal::SIGTERM, 77, 1000, SignalCode::USER);
        let r = signalfd_record(&info);
        assert_eq!(word(&r, 0), LinuxSignal::SIGTERM as i32);
        assert_eq!(word(&r, 8), SignalCode::USER.0);
        assert_eq!((word(&r, 12), word(&r, 16)), (77, 1000));
        assert_eq!(word(&r, 40), 0, "no status on a kill");
    }

    /// `ssi_errno` is a field of the uAPI and the record is the only thing
    /// that writes it: nothing in this kernel stamps a `si_errno` yet, so
    /// dropping it on the floor reads as "correct" everywhere else.
    #[test]
    fn the_errno_of_a_siginfo_reaches_the_record() {
        let mut info = SigInfo::from_user(LinuxSignal::SIGTERM, 77, 1000, SignalCode::USER);
        assert_eq!(word(&signalfd_record(&info), 4), 0, "none by default");
        info.errno = 42;
        assert_eq!(word(&signalfd_record(&info), 4), 42, "ssi_errno");
    }

    fn dword(b: &[u8], at: usize) -> u64 {
        let mut w = [0u8; 8];
        w.copy_from_slice(&b[at..at + 8]);
        u64::from_ne_bytes(w)
    }

    /// `sigqueue(pid, sig, value)`: the value IS the call. It was dropped, so
    /// a program that passes a pointer or a tag through a signal read zero.
    #[test]
    fn a_queued_signal_carries_the_value_that_was_queued_with_it() {
        let info = SigInfo::queued(LinuxSignal::SIGUSR1, 77, 1000, 0xdead_beef_0bad_f00d);
        let r = signalfd_record(&info);
        assert_eq!(word(&r, 8), SignalCode::QUEUE.0, "ssi_code");
        assert_eq!((word(&r, 12), word(&r, 16)), (77, 1000), "still a sender");
        assert_eq!(dword(&r, 48), 0xdead_beef_0bad_f00d, "ssi_ptr");
        assert_eq!(word(&r, 44), 0x0bad_f00d_u32 as i32, "ssi_int");
    }

    /// A timer expiry is not a signal from a process, and `si_code <= 0` said
    /// it was: the timer id came out as `ssi_pid` and the overrun count as
    /// `ssi_uid`, so an event loop read a sender that does not exist.
    #[test]
    fn a_timer_expiry_names_the_timer_and_not_a_sender() {
        let info = SigInfo::timer(LinuxSignal::SIGALRM, 9, 3, 0x4000);
        let r = signalfd_record(&info);
        assert_eq!(word(&r, 8), SignalCode::TIMER.0, "ssi_code");
        assert_eq!((word(&r, 12), word(&r, 16)), (0, 0), "nobody sent it");
        assert_eq!(word(&r, 24), 9, "ssi_tid is the timer");
        assert_eq!(word(&r, 32), 3, "ssi_overrun");
        // glibc's SIGEV_THREAD helper acts only on an SI_TIMER whose si_ptr is
        // the timer it registered, so a zero here is every expiry ignored.
        assert_eq!(dword(&r, 48), 0x4000, "ssi_ptr");
    }

    /// A fault read off a signalfd had no address, which is the only field
    /// worth reading on one.
    #[test]
    fn a_fault_read_off_a_signalfd_carries_the_address() {
        let info = SigInfo::fault(LinuxSignal::SIGSEGV, SignalCode::SEGV_MAPERR, 0x1234_5000);
        let r = signalfd_record(&info);
        assert_eq!(word(&r, 8), SignalCode::SEGV_MAPERR.0, "ssi_code");
        assert_eq!(dword(&r, 72), 0x1234_5000, "ssi_addr");
        assert_eq!((word(&r, 12), word(&r, 16)), (0, 0), "not a sender");
    }

    /// The layout is the signal's only for a code the KERNEL stamped: a
    /// `kill -SEGV` or a `kill -CHLD` is a sender like any other.
    #[test]
    fn a_signal_a_process_sent_is_a_sender_whatever_its_number() {
        for signal in [LinuxSignal::SIGSEGV, LinuxSignal::SIGCHLD] {
            let info = SigInfo::from_user(signal, 5, 1000, SignalCode::USER);
            let r = signalfd_record(&info);
            assert_eq!((word(&r, 12), word(&r, 16)), (5, 1000), "{signal:?}");
            assert_eq!(dword(&r, 72), 0, "no address on a kill: {signal:?}");
        }
    }

    #[test]
    fn a_bare_signal_is_its_number_and_nothing_else() {
        let r = signalfd_record(&SigInfo::bare(LinuxSignal::SIGINT));
        assert_eq!(word(&r, 0), LinuxSignal::SIGINT as i32);
        assert!(r[4..].iter().all(|&b| b == 0), "{:?}", &r[4..48]);
    }
}

#[cfg(test)]
mod blocking_read_tests {
    //! A blocking `read` slept 20 ms at a time and looked only at the
    //! calling thread; a program whose other threads all blocked the signal
    //! never had the read return, because the signal went to the first
    //! thread of the process.
    extern crate std;

    use super::*;
    use crate::process::ProcessExt;
    use crate::process::{send_signal_to_process, LinuxProcess};
    use crate::signal::{SignalAction, SignalActionFlags};
    use alloc::vec::Vec;
    use core::convert::TryInto;
    use core::time::Duration;
    use rcore_fs_ramfs::RamFS;
    use std::sync::mpsc;
    use zircon_object::object::KoID;
    use zircon_object::task::{Process, ROOT_JOB};

    fn bit(signal: LinuxSignal) -> u64 {
        1 << (signal as u64 - 1)
    }

    /// A process of two threads, both blocking SIGUSR1; the second one is
    /// the reader.
    fn program(pid: KoID) -> (Arc<Process>, Arc<Thread>, Arc<Thread>) {
        let proc = Process::create_with_fixed_id_ext(
            &ROOT_JOB,
            pid,
            "sfd",
            LinuxProcess::new(RamFS::new(), 0),
        )
        .unwrap();
        let main = Thread::create_linux(&proc).unwrap();
        let reader = Thread::create_linux(&proc).unwrap();
        main.lock_linux()
            .set_signal_mask(Sigset::new(bit(LinuxSignal::SIGUSR1)));
        reader
            .lock_linux()
            .set_signal_mask(Sigset::new(bit(LinuxSignal::SIGUSR1)));
        (proc, main, reader)
    }

    fn later(pid: KoID, signal: LinuxSignal, after: Duration) {
        std::thread::spawn(move || {
            std::thread::sleep(after);
            let _ = send_signal_to_process(pid as usize, signal);
        });
    }

    /// `read` on `fd` as `thread`, on a host thread of its own so a read
    /// that never returns fails the test instead of hanging it.
    fn read_as(
        fd: Arc<SignalFd>,
        thread: Arc<Thread>,
    ) -> (LxResult<usize>, [u8; SIGINFO_SIZE], Duration) {
        let (tx, rx) = mpsc::channel();
        let start = std::time::Instant::now();
        std::thread::spawn(move || {
            let mut buf = [0u8; SIGINFO_SIZE];
            let r = async_std::task::block_on(async {
                kernel_hal::thread::set_current_thread(Some(thread.clone()));
                fd.read(&mut buf).await
            });
            let _ = tx.send((r, buf));
        });
        let (r, buf) = rx
            .recv_timeout(Duration::from_secs(3))
            .expect("the read never returned");
        (r, buf, start.elapsed())
    }

    #[test]
    fn a_blocking_read_returns_the_signal_the_moment_it_arrives() {
        let (proc, _main, reader) = program(43_801);
        let fd = SignalFd::new(bit(LinuxSignal::SIGUSR1), OpenFlags::empty());
        later(proc.id(), LinuxSignal::SIGUSR1, Duration::from_millis(50));
        let (r, buf, took) = read_as(fd, reader.clone());
        assert_eq!(r, Ok(SIGINFO_SIZE));
        let signo = u32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]);
        assert_eq!(signo, LinuxSignal::SIGUSR1 as u32);
        assert!(took < Duration::from_secs(1), "returned after {:?}", took);
        assert_eq!(
            reader.lock_linux().sigwait.val(),
            0,
            "the wait set must be cleared once the read returns"
        );
    }

    /// `read` of a `records`-record buffer as `thread`, which has its
    /// signals pending already: what came back, and the `ssi_int` of each
    /// record.
    fn read_records(
        fd: &SignalFd,
        thread: Arc<Thread>,
        records: usize,
    ) -> (LxResult<usize>, Vec<i32>) {
        let mut buf = alloc::vec![0u8; records * SIGINFO_SIZE];
        let r = async_std::task::block_on(async {
            kernel_hal::thread::set_current_thread(Some(thread));
            fd.read(&mut buf).await
        });
        let got = *r.as_ref().unwrap_or(&0) / SIGINFO_SIZE;
        let ints = (0..got)
            .map(|i| i32::from_ne_bytes(buf[i * SIGINFO_SIZE + 44..][..4].try_into().unwrap()))
            .collect();
        (r, ints)
    }

    /// `signalfd_read()` fills the buffer: every whole record of it takes
    /// one more pending entry, without waiting for more. A read returned one
    /// record whatever the buffer, so three `sigqueue`s of one signal took
    /// three reads.
    #[test]
    fn one_read_takes_as_many_entries_as_the_buffer_holds() {
        let (_proc, _main, reader) = program(51_121);
        let rt = LinuxSignal::SIGRT34;
        reader.lock_linux().set_signal_mask(Sigset::new(bit(rt)));
        let queue = |v: usize| {
            let info = SigInfo::queued(rt, 1, 0, v);
            reader.lock_linux().queue_signal(rt, Some(info));
        };
        (1..=3).for_each(queue);
        let fd = SignalFd::new(bit(rt), OpenFlags::NON_BLOCK);
        let (r, ints) = read_records(&fd, reader.clone(), 4);
        assert_eq!(r, Ok(3 * SIGINFO_SIZE));
        assert_eq!(ints, [1, 2, 3]);
        assert_eq!(read_records(&fd, reader.clone(), 4).0, Err(LxError::EAGAIN));
        // A buffer of exactly two takes two.
        (5..=6).for_each(queue);
        assert_eq!(read_records(&fd, reader.clone(), 2).1, [5, 6]);
        // A buffer of one record takes the first, and leaves the second.
        (8..=9).for_each(queue);
        assert_eq!(read_records(&fd, reader.clone(), 1).1, [8]);
        assert_eq!(read_records(&fd, reader, 1).1, [9]);
    }

    #[test]
    fn the_thread_reading_the_fd_is_the_one_a_process_signal_reaches() {
        // Every thread blocks SIGUSR1 (as signalfd asks); the signal must go
        // to the reader, not to the first thread of the process.
        let (proc, main, reader) = program(43_802);
        let fd = SignalFd::new(bit(LinuxSignal::SIGUSR1), OpenFlags::empty());
        later(proc.id(), LinuxSignal::SIGUSR1, Duration::from_millis(50));
        let (r, _buf, _took) = read_as(fd, reader);
        assert_eq!(r, Ok(SIGINFO_SIZE), "the signal went elsewhere");
        assert!(
            !main.lock_linux().signals.contains(LinuxSignal::SIGUSR1),
            "the signal was queued to the first thread"
        );
    }

    /// A NON-BLOCKING signalfd (the epoll/poll pattern of wayland-server,
    /// systemd, sd-event): a process-directed signal every thread blocks
    /// sits on the shared pending set, and poll/read must see it there.
    #[test]
    fn a_nonblocking_signalfd_sees_a_process_directed_signal() {
        let (proc, _main, reader) = program(43_804);
        send_signal_to_process(proc.id() as usize, LinuxSignal::SIGUSR1).unwrap();
        let fd = SignalFd::new(bit(LinuxSignal::SIGUSR1), OpenFlags::NON_BLOCK);
        let (ready, r) = async_std::task::block_on(async {
            kernel_hal::thread::set_current_thread(Some(reader.clone()));
            let ready = fd.poll(PollEvents::IN).unwrap().read;
            let mut buf = [0u8; SIGINFO_SIZE];
            (ready, fd.read(&mut buf).await)
        });
        assert!(ready, "poll says the signalfd is not readable");
        assert_eq!(r, Ok(SIGINFO_SIZE), "non-blocking read missed the signal");
    }

    #[test]
    fn a_caught_signal_outside_the_mask_interrupts_the_read() {
        let (proc, main, reader) = program(43_803);
        // Aimed at the reader: the main thread blocks SIGUSR2 as well.
        let mut both = Sigset::new(bit(LinuxSignal::SIGUSR1));
        both.insert(LinuxSignal::SIGUSR2);
        main.lock_linux().set_signal_mask(both);
        proc.linux().set_signal_action(
            LinuxSignal::SIGUSR2,
            SignalAction {
                handler: 0x1000,
                flags: SignalActionFlags::empty(),
                restorer: 0,
                mask: Sigset::default(),
            },
        );
        let fd = SignalFd::new(bit(LinuxSignal::SIGUSR1), OpenFlags::empty());
        later(proc.id(), LinuxSignal::SIGUSR2, Duration::from_millis(50));
        let (r, _buf, took) = read_as(fd, reader.clone());
        assert_eq!(r, Err(LxError::EINTR));
        assert!(
            took < Duration::from_secs(1),
            "interrupted after {:?}",
            took
        );
        assert_eq!(reader.lock_linux().sigwait.val(), 0);
    }
}

#[cfg(test)]
mod siginfo_layout_tests {
    //! Which arm of the `siginfo_t` union a signal carries, which is what
    //! decides the fields `signalfd_record` is allowed to fill. The three
    //! boundaries of `si_code` are the whole decision, and the records the
    //! suite builds only ever land well inside the range.

    use super::*;

    /// `si_code` **strictly** between `SI_USER` (0) and `SI_KERNEL` (0x80)
    /// means the kernel stamped it, and only then does the union belong to
    /// the signal. The range is open at both ends, as it is in Linux's own
    /// `siginfo_layout`: a `SIGCHLD` that came from `kill(2)` carries a
    /// sender and not a child, and one stamped `SI_KERNEL` itself carries
    /// neither. Read a sender's `SIGCHLD` as a `_sigchld` and `ssi_status`
    /// comes out of bytes nobody wrote, which a shell reads as an exit code.
    #[test]
    fn the_range_the_kernel_stamps_is_open_at_both_ends() {
        let chld = LinuxSignal::SIGCHLD as i32;
        assert_eq!(
            siginfo_layout(chld, 1),
            SiginfoLayout::Chld,
            "CLD_EXITED is the bottom of the range"
        );
        assert_eq!(
            siginfo_layout(chld, 0x7f),
            SiginfoLayout::Chld,
            "one below SI_KERNEL is still inside"
        );
        assert_eq!(
            siginfo_layout(chld, 0),
            SiginfoLayout::Kill,
            "SI_USER is a sender, not a child"
        );
        assert_eq!(
            siginfo_layout(chld, 0x80),
            SiginfoLayout::Kill,
            "SI_KERNEL is the first code outside the range"
        );
    }

    /// The five signals whose union is `_sigfault`: userspace reads
    /// `ssi_addr` for those and for nothing else. A `SIGQUIT` or a `SIGABRT`
    /// is a plain kill however the kernel stamped it, and filling `ssi_addr`
    /// for one of them hands an event loop a fault address it invented.
    #[test]
    fn five_signals_carry_an_address_and_no_others_do() {
        for sig in [
            LinuxSignal::SIGSEGV,
            LinuxSignal::SIGBUS,
            LinuxSignal::SIGILL,
            LinuxSignal::SIGFPE,
            LinuxSignal::SIGTRAP,
        ] {
            assert_eq!(
                siginfo_layout(sig as i32, 1),
                SiginfoLayout::Fault,
                "{:?} faults at an address",
                sig
            );
        }
        for sig in [
            LinuxSignal::SIGQUIT,
            LinuxSignal::SIGABRT,
            LinuxSignal::SIGINT,
            LinuxSignal::SIGUSR1,
            LinuxSignal::SIGALRM,
            LinuxSignal::SIGPIPE,
        ] {
            assert_eq!(
                siginfo_layout(sig as i32, 1),
                SiginfoLayout::Kill,
                "{:?} carries no address",
                sig
            );
        }
    }

    /// `SI_TIMER` is the one negative code with a union of its own: a POSIX
    /// timer's expiry carries the timer id and the overrun count. Every other
    /// negative code is `_rt`, a sender and the `sigval` they queued, and
    /// `SI_USER` is not negative at all. Reading a `_timer` as an `_rt` is
    /// the bug this file already had: the timer id came out as `ssi_pid`, so
    /// an event loop read a signal from a process that does not exist.
    #[test]
    fn a_timer_is_the_only_negative_code_with_a_union_of_its_own() {
        let alrm = LinuxSignal::SIGALRM as i32;
        assert_eq!(siginfo_layout(alrm, -2), SiginfoLayout::Timer, "SI_TIMER");
        assert_eq!(siginfo_layout(alrm, -1), SiginfoLayout::Rt, "SI_QUEUE");
        assert_eq!(siginfo_layout(alrm, -3), SiginfoLayout::Rt, "SI_MESGQ");
        assert_eq!(siginfo_layout(alrm, -4), SiginfoLayout::Rt, "SI_ASYNCIO");
        assert_eq!(siginfo_layout(alrm, -6), SiginfoLayout::Rt, "SI_TKILL");
        assert_eq!(
            siginfo_layout(alrm, 0),
            SiginfoLayout::Kill,
            "SI_USER queued no value: it is not negative"
        );
    }

    /// The signal number alone never decides the union, and the code is
    /// asked first. The same `SIGSEGV` is a fault report from the kernel, a
    /// plain kill from `kill(2)`, a queued value from `sigqueue(3)` and a
    /// timer expiry from a timer armed with it.
    #[test]
    fn the_signal_number_alone_never_decides_the_union() {
        let segv = LinuxSignal::SIGSEGV as i32;
        assert_eq!(siginfo_layout(segv, 1), SiginfoLayout::Fault, "SEGV_MAPERR");
        assert_eq!(siginfo_layout(segv, 0), SiginfoLayout::Kill, "kill(2)");
        assert_eq!(siginfo_layout(segv, -1), SiginfoLayout::Rt, "sigqueue(3)");
        assert_eq!(siginfo_layout(segv, -2), SiginfoLayout::Timer, "a timer");
        let chld = LinuxSignal::SIGCHLD as i32;
        assert_eq!(
            siginfo_layout(chld, -1),
            SiginfoLayout::Rt,
            "a queued SIGCHLD is the sender's value, not a child"
        );
    }
}
